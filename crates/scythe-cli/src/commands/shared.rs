use std::borrow::Cow;
use std::fmt;
use std::path::{Path, PathBuf};

use scythe_core::analyzer::AnalyzedQuery;
use scythe_core::catalog::Catalog;
use scythe_core::dialect::SqlDialect;
use scythe_core::errors::ScytheError;
use scythe_core::fragments::{BlockSource, FragmentLibrary, SourceFile};
use scythe_core::parser::{Query, parse_sql_statement};
use scythe_core::variants::{self, uses_variants};
use scythe_lint::{LintContext, LintEngine, LintReport, QueryViolation, Severity, Violation};
use serde::Deserialize;

const EXECUTABLE_SCHEMA_ENGINES: &[&str] = &["sqlite", "sqlite3", "duckdb"];

/// How a configured schema becomes the catalog used by CLI commands.
#[derive(Debug, Clone, Copy, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum SchemaSource {
    /// Parse DDL without executing it. This preserves the historical behavior.
    #[default]
    Parse,
    /// Execute trusted DDL in a fresh embedded database and introspect it.
    Execute,
}

impl SchemaSource {
    /// Progress label that preserves the existing parse-mode output.
    pub fn progress_verb(self) -> &'static str {
        match self {
            Self::Parse => "Parsing",
            Self::Execute => "Executing",
        }
    }
}

impl fmt::Display for SchemaSource {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Parse => formatter.write_str("parse"),
            Self::Execute => formatter.write_str("execute"),
        }
    }
}

/// Inputs shared by generate, check, lint, and configured audit catalog loading.
pub struct CatalogLoadRequest<'a> {
    pub command: &'static str,
    pub config_name: &'a str,
    pub engine: &'a str,
    pub dialect: SqlDialect,
    pub schema_files: &'a [String],
    pub source: SchemaSource,
}

/// A catalog and the exact configured schema inputs that produced it.
pub struct LoadedCatalog {
    pub catalog: Catalog,
    pub schema_contents: Vec<String>,
}

/// Reject an executable source for engines without an embedded execution path.
pub fn validate_schema_source(
    command: &str,
    config_name: &str,
    engine: &str,
    source: SchemaSource,
) -> Result<(), String> {
    if source == SchemaSource::Parse || EXECUTABLE_SCHEMA_ENGINES.contains(&engine.to_ascii_lowercase().as_str()) {
        return Ok(());
    }

    Err(unsupported_schema_source(command, config_name, engine))
}

fn unsupported_schema_source(command: &str, config_name: &str, engine: &str) -> String {
    format!(
        "{command} [{config_name}] schema_source=execute is unsupported for engine `{engine}`; supported engines: {}",
        EXECUTABLE_SCHEMA_ENGINES.join(", ")
    )
}

/// Load one configured schema through the selected parse or execute path.
pub fn load_catalog(request: CatalogLoadRequest<'_>) -> Result<LoadedCatalog, Box<dyn std::error::Error>> {
    validate_schema_source(request.command, request.config_name, request.engine, request.source)?;

    let schema_contents = request
        .schema_files
        .iter()
        .map(|path| {
            std::fs::read_to_string(path).map_err(|error| {
                format!(
                    "{} [{}] schema_source={} engine `{}` failed to read schema file `{}`: {}",
                    request.command, request.config_name, request.source, request.engine, path, error
                )
            })
        })
        .collect::<Result<Vec<_>, _>>()?;

    let catalog = match request.source {
        SchemaSource::Parse => {
            let schema_refs = schema_contents.iter().map(String::as_str).collect::<Vec<_>>();
            Catalog::from_ddl_with_dialect(&schema_refs, &request.dialect).map_err(|error| {
                format!(
                    "{} [{}] schema_source=parse engine `{}` failed to parse configured schema: {}",
                    request.command, request.config_name, request.engine, error
                )
            })?
        }
        SchemaSource::Execute => {
            let paths = request.schema_files.iter().map(PathBuf::from).collect::<Vec<_>>();
            let result = match request.engine.to_ascii_lowercase().as_str() {
                "sqlite" | "sqlite3" => scythe_inspect::execute_sqlite_schema_files(&paths),
                "duckdb" => scythe_inspect::execute_duckdb_schema_files(&paths),
                _ => {
                    return Err(unsupported_schema_source(request.command, request.config_name, request.engine).into());
                }
            };
            result.map_err(|error| {
                format!(
                    "{} [{}] schema_source=execute engine `{}` failed: {}",
                    request.command, request.config_name, request.engine, error
                )
            })?
        }
    };

    Ok(LoadedCatalog {
        catalog,
        schema_contents,
    })
}

/// Splits a .sql file containing multiple queries separated by `-- name:` or
/// `-- @name` annotations into one `(first line, block)` pair per query block
/// (annotation + SQL); the 1-based first line lets an error raised while
/// expanding a block point into the original file. Content before the first
/// annotation is discarded -- see [`has_unannotated_sql`] for detecting when
/// that discard is silently dropping real SQL rather than an intentional
/// header comment.
pub fn split_query_blocks(content: &str) -> Vec<(usize, String)> {
    let mut blocks: Vec<(usize, String)> = Vec::new();
    let mut current_block: Option<(usize, String)> = None;

    for (index, line) in content.lines().enumerate() {
        let trimmed = line.trim_start();
        let is_annotation = trimmed.starts_with("-- name:") || trimmed.starts_with("-- @name");

        if is_annotation {
            if let Some(block) = current_block.take() {
                blocks.push(block);
            }
            current_block = Some((index + 1, String::from(line)));
        } else if let Some((_, ref mut block)) = current_block {
            block.push('\n');
            block.push_str(line);
        }
    }

    if let Some(block) = current_block {
        blocks.push(block);
    }

    blocks
}

/// One query file as the commands read it: its path and its text with every
/// `-- @fragment` definition blanked out (see [`FragmentLibrary::collect`]),
/// so splitting it into query blocks never sees a fragment's SQL.
#[derive(Debug)]
pub struct QueryFileText {
    pub path: String,
    pub content: String,
}

/// The query files of one `[[sql]]` block together with the fragments visible
/// to all of them.
#[derive(Debug)]
pub struct QuerySources {
    pub library: FragmentLibrary,
    pub files: Vec<QueryFileText>,
}

/// One query block after fragment expansion, with the file it came from and
/// the 1-based line of its first line there.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocatedBlock {
    pub path: String,
    pub line: usize,
    pub text: String,
    /// The dialect the block's text is lexed in.
    pub dialect: SqlDialect,
}

impl LocatedBlock {
    /// The line of the block's first line when the block uses `-- @variants`
    /// (a live declaration or a live `{{name}}` marker), `None` otherwise.
    ///
    /// Variant errors (a marker without a declaration, an option that is not
    /// plain SQL, combinations that disagree) concern the query as a whole, so
    /// they are reported at its start; every other error keeps the message it
    /// always had.
    pub fn variants_line(&self) -> Option<usize> {
        uses_variants(&self.text, self.dialect).then_some(self.line)
    }

    /// `path:line` for a block that uses `-- @variants`, `path` for any other.
    pub fn origin(&self) -> String {
        match self.variants_line() {
            Some(line) => format!("{}:{line}", self.path),
            None => self.path.clone(),
        }
    }

    /// `error` prefixed with [`LocatedBlock::origin`] when the block uses `-- @variants`.
    pub fn locate(&self, error: ScytheError) -> ScytheError {
        match self.variants_line() {
            Some(_) => ScytheError::new(error.code, format!("{}: {}", self.origin(), error.message)),
            None => error,
        }
    }
}

/// A fragment definition that cannot be used: a duplicate, a cycle, an unclosed
/// or empty body, a stray annotation, or a query declared in a file listed only
/// under `fragments`. The message starts with the `path:line:` of the fault.
///
/// Distinct from a read or glob failure so `check` can report it as a finding
/// and carry on, where every other command stops.
#[derive(Debug, PartialEq, Eq)]
pub struct FragmentDefinitionError(pub String);

impl fmt::Display for FragmentDefinitionError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl std::error::Error for FragmentDefinitionError {}

/// The files of one `[[sql]]` block, read: the resolved `queries` paths and the
/// fragments and query text they hold.
#[derive(Debug)]
pub struct BlockSources {
    pub query_files: Vec<String>,
    pub sources: QuerySources,
}

/// Resolve the `queries` and `fragments` globs of the `[[sql]]` block `name`
/// against `base_dir` and read them (see [`load_query_sources`]). The one place
/// that turns a block's globs into query text, so `generate`, `check`, `lint`
/// and `audit` cannot drift apart.
///
/// A fragment definition that cannot be used is a [`FragmentDefinitionError`].
pub fn load_block_sources(
    name: &str,
    queries: &[String],
    fragments: &[String],
    base_dir: &Path,
    dialect: SqlDialect,
) -> Result<BlockSources, Box<dyn std::error::Error>> {
    let query_files = resolve_globs(queries, base_dir, &format!("[{name}] queries"))?;
    let fragment_files = resolve_globs(fragments, base_dir, &format!("[{name}] fragments"))?;
    let sources = load_query_sources(&query_files, &fragment_files, dialect)?;
    Ok(BlockSources { query_files, sources })
}

/// Read the `queries` files and the `fragments` files of one `[[sql]]` block
/// and collect every fragment they define.
///
/// Fragments defined in any of the files are visible to every query file. A
/// file matched by both lists is read once, as a query file. A file that is
/// only listed under `fragments` may hold nothing but definitions: a query
/// block in it is an error naming the file and line, because it would
/// otherwise never be generated.
pub fn load_query_sources(
    query_files: &[String],
    fragment_files: &[String],
    dialect: SqlDialect,
) -> Result<QuerySources, Box<dyn std::error::Error>> {
    let fragment_only = fragment_only_files(query_files, fragment_files);
    let mut texts: Vec<(&String, String)> = Vec::new();
    for path in query_files {
        let text = std::fs::read_to_string(path).map_err(|e| format!("failed to read query file '{}': {}", path, e))?;
        texts.push((path, text));
    }
    for &path in &fragment_only {
        let text =
            std::fs::read_to_string(path).map_err(|e| format!("failed to read fragment file '{}': {}", path, e))?;
        texts.push((path, text));
    }
    let sources: Vec<SourceFile<'_>> = texts
        .iter()
        .map(|(path, text)| SourceFile {
            path: path.as_str(),
            text: text.as_str(),
        })
        .collect();
    let (library, mut stripped) =
        FragmentLibrary::collect(&sources, dialect).map_err(|error| FragmentDefinitionError(error.message))?;
    let fragment_stripped = stripped.split_off(query_files.len());
    for (path, content) in fragment_only.iter().zip(&fragment_stripped) {
        if let Some((line, block)) = split_query_blocks(content).first() {
            return Err(FragmentDefinitionError(format!(
                "{path}:{line}: a file listed under `fragments` may only hold `-- @fragment` definitions, but it \
                 declares the query `{}`; move the query to a `queries` file",
                block.lines().next().unwrap_or_default().trim()
            ))
            .into());
        }
    }
    let files = query_files
        .iter()
        .zip(stripped)
        .map(|(path, content)| QueryFileText {
            path: path.clone(),
            content,
        })
        .collect();
    Ok(QuerySources { library, files })
}

/// The fragments each of `files` sees, with the file's text stripped of its
/// fragment definitions, or the error that makes them unresolvable.
///
/// All the files share their fragments, which is what `scythe lint
/// queries.sql fragments.sql` needs. Two files may still define the same name
/// when they belong to different `[[sql]]` blocks, and only one of them is
/// linted per run of a hook; so when sharing everything fails, each query file
/// sees only the fragments of the files without queries plus its own, and a
/// name defined twice is an error for the files that would see both
/// definitions.
pub(crate) fn collect_explicit_fragments(
    files: &[String],
    texts: &[String],
    dialect: SqlDialect,
) -> Vec<Result<(FragmentLibrary, String), String>> {
    let source = |index: usize| SourceFile {
        path: files[index].as_str(),
        text: texts[index].as_str(),
    };
    let all: Vec<SourceFile<'_>> = (0..files.len()).map(source).collect();
    if let Ok((library, stripped)) = FragmentLibrary::collect(&all, dialect) {
        return stripped.into_iter().map(|text| Ok((library.clone(), text))).collect();
    }
    let shared: Vec<usize> = (0..files.len())
        .filter(|&index| split_query_blocks(&texts[index]).is_empty())
        .collect();
    (0..files.len())
        .map(|index| {
            let visible: Vec<SourceFile<'_>> = shared
                .iter()
                .copied()
                .chain((!shared.contains(&index)).then_some(index))
                .map(source)
                .collect();
            let position = visible.iter().position(|file| file.path == files[index]);
            FragmentLibrary::collect(&visible, dialect)
                .map(|(library, mut stripped)| {
                    let own = position.map_or_else(|| texts[index].clone(), |at| stripped.swap_remove(at));
                    (library, own)
                })
                .map_err(|error| error.message)
        })
        .collect()
}

// The `fragments` files that are not also query files, each once.
fn fragment_only_files<'a>(query_files: &[String], fragment_files: &'a [String]) -> Vec<&'a String> {
    let canonical = |path: &str| std::fs::canonicalize(path).unwrap_or_else(|_| PathBuf::from(path));
    let mut seen: Vec<PathBuf> = query_files.iter().map(|path| canonical(path)).collect();
    let mut only = Vec::new();
    for path in fragment_files {
        let resolved = canonical(path);
        if !seen.contains(&resolved) {
            seen.push(resolved);
            only.push(path);
        }
    }
    only
}

/// The blocks of one query file after fragment expansion, and the error of
/// every block whose expansion failed.
#[derive(Debug)]
pub struct ExpandedBlocks {
    pub blocks: Vec<LocatedBlock>,
    pub errors: Vec<ScytheError>,
}

/// Split `file` into query blocks and expand every `-- @include` in them,
/// collecting the failures instead of stopping at the first: `check` and
/// `lint` report a bad include as a finding on that query and go on with the
/// rest of the file.
pub fn expand_blocks_lenient(library: &FragmentLibrary, file: &QueryFileText, dialect: SqlDialect) -> ExpandedBlocks {
    let mut expanded = ExpandedBlocks {
        blocks: Vec::new(),
        errors: Vec::new(),
    };
    for (line, text) in split_query_blocks(&file.content) {
        let source = BlockSource {
            path: &file.path,
            line,
            text: &text,
        };
        match library.expand_block(&source, dialect) {
            Ok(text) => expanded.blocks.push(LocatedBlock {
                path: file.path.clone(),
                line,
                text,
                dialect,
            }),
            Err(error) => expanded.errors.push(error),
        }
    }
    expanded
}

/// Split `file` into query blocks and expand every `-- @include` in them,
/// failing with the first block that does not expand.
pub fn expanded_query_blocks(
    library: &FragmentLibrary,
    file: &QueryFileText,
    dialect: SqlDialect,
) -> Result<Vec<LocatedBlock>, ScytheError> {
    let ExpandedBlocks { blocks, errors } = expand_blocks_lenient(library, file, dialect);
    match errors.into_iter().next() {
        Some(error) => Err(error),
        None => Ok(blocks),
    }
}

/// The query rules' findings for one analyzed query, evaluated on every
/// combination of its `-- @variants` (each is a complete statement the generated
/// code can run) or on its one statement when it declares none.
///
/// A finding that every combination produces is reported once. One that only
/// some combinations produce is reported per combination, with the combination
/// named, so a rule that fires on a single option is neither lost nor
/// attributed to the whole query.
///
/// The combination count is already bounded by
/// [`scythe_core::variants::MAX_VARIANT_COMBINATIONS`] when the query is parsed.
pub fn query_rule_violations(
    engine: &LintEngine,
    parsed: &Query,
    analyzed: &AnalyzedQuery,
    catalog: &Catalog,
    dialect: SqlDialect,
) -> Result<Vec<(Violation, Severity)>, ScytheError> {
    let run = |sql: &str, stmt: &sqlparser::ast::Statement| {
        engine.check_query(&LintContext {
            sql,
            stmt,
            analyzed,
            catalog,
            annotations: &parsed.annotations,
            dialect,
        })
    };
    let Some(template) = &parsed.variants else {
        return Ok(run(&parsed.sql, &parsed.stmt));
    };
    let mut per_combination = Vec::new();
    for choice in variants::combinations(&template.specs) {
        let label = variants::describe(&template.specs, &choice);
        let raw = variants::expand(&template.raw_sql, template.dialect, &template.specs, &choice);
        let (sql, stmt) = parse_sql_statement(&raw, &template.dialect)
            .map_err(|error| ScytheError::new(error.code, format!("variant ({label}): {}", error.message)))
            .map_err(|error| error.in_query(&parsed.name))?;
        per_combination.push((label, run(&sql, &stmt)));
    }
    Ok(merge_combination_violations(per_combination))
}

// Fold per-combination findings: one finding that every combination produced
// is kept once, any other is kept per combination with ` (variant: <label>)`
// appended to its message.
fn merge_combination_violations(
    per_combination: Vec<(String, Vec<(Violation, Severity)>)>,
) -> Vec<(Violation, Severity)> {
    let in_every_combination = |violation: &Violation| {
        per_combination.iter().all(|(_, found)| {
            found
                .iter()
                .any(|(other, _)| other.rule_id == violation.rule_id && other.message == violation.message)
        })
    };
    let mut merged: Vec<(Violation, Severity)> = Vec::new();
    for (label, found) in &per_combination {
        for (violation, severity) in found {
            if in_every_combination(violation) {
                let already = merged
                    .iter()
                    .any(|(seen, _)| seen.rule_id == violation.rule_id && seen.message == violation.message);
                if !already {
                    merged.push((violation.clone(), *severity));
                }
            } else {
                let mut named = violation.clone();
                named.message = format!("{} (variant: {label})", violation.message);
                merged.push((named, *severity));
            }
        }
    }
    merged
}

/// The lint report of `queries` against `catalog`: [`LintEngine::build_report`]
/// with each query's rules evaluated per variant combination (see
/// [`query_rule_violations`]), the duplicate-name check over the queries (a
/// variant query is one name, not one per combination) and the catalog rules.
pub fn lint_report<'a>(
    engine: &LintEngine,
    queries: impl IntoIterator<Item = (&'a Query, &'a AnalyzedQuery)>,
    catalog: &Catalog,
    dialect: SqlDialect,
) -> Result<LintReport, ScytheError> {
    let mut report = engine.build_report(std::iter::empty(), catalog);
    let catalog_violations = std::mem::take(&mut report.violations);
    let mut names: Vec<&str> = Vec::new();
    for (parsed, analyzed) in queries {
        names.push(analyzed.name.as_str());
        for (violation, severity) in query_rule_violations(engine, parsed, analyzed, catalog, dialect)? {
            report.violations.push(QueryViolation {
                query_name: analyzed.name.clone(),
                rule_id: violation.rule_id,
                severity,
                message: violation.message,
            });
        }
    }
    report.queries_checked = names.len();
    report.violations.extend(engine.check_duplicate_query_names(names));
    report.violations.extend(catalog_violations);
    Ok(report)
}

/// Whether `content` has SQL text that [`split_query_blocks`] would silently
/// discard: a non-blank, non-`--`-comment line appearing before the first
/// `-- name:`/`-- @name` annotation, or -- when the file has no annotation
/// at all -- anywhere in the file.
///
/// A line counts as "content" only if it is non-blank and not an ordinary
/// `--` comment, so a file that opens with a license header or a plain
/// explanatory comment does not trip this check; only a file containing a
/// forgotten or mistyped annotation (or none at all) does. See issue #204:
/// `scythe generate`/`scythe check` used to report success on a query file
/// reduced to zero blocks, and `scythe audit` on the same file found real
/// findings the other commands never saw because they never looked at the
/// SQL at all.
pub fn has_unannotated_sql(content: &str) -> bool {
    let mut saw_content = false;
    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if trimmed.starts_with("-- name:") || trimmed.starts_with("-- @name") {
            return saw_content;
        }
        if !trimmed.starts_with("--") {
            saw_content = true;
        }
    }
    saw_content
}

/// Map scythe engine names to sqruff dialect names.
pub fn engine_to_sqruff_dialect(engine: &str) -> &str {
    match engine {
        "postgresql" | "postgres" | "pg" => "postgres",
        "mysql" | "mariadb" => "mysql",
        "sqlite" | "sqlite3" => "sqlite",
        "duckdb" => "duckdb",
        "mssql" | "sqlserver" | "tsql" => "tsql",
        "redshift" => "redshift",
        "snowflake" => "snowflake",
        "oracle" => "oracle",
        _ => "ansi",
    }
}

/// Every dialect name `sqruff_lib_core::dialects::init::DialectKind` accepts
/// (`DialectKind::name()`). scythe-cli does not depend on sqruff-lib
/// directly -- `scythe-lint` wraps it -- so this list is duplicated here
/// deliberately: it is what lets [`validate_dialect`] reject a bad
/// `--dialect` value *before* it reaches `FluffConfig::from_source`, which
/// resolves an unrecognized dialect string via `DialectKind::from_str(..).unwrap()`
/// and panics (exit 101) rather than returning an error. See issue #205.
const KNOWN_SQRUFF_DIALECTS: &[&str] = &[
    "ansi",
    "athena",
    "bigquery",
    "clickhouse",
    "databricks",
    "db2",
    "duckdb",
    "greenplum",
    "mysql",
    "oracle",
    "postgres",
    "redshift",
    "snowflake",
    "sparksql",
    "sqlite",
    "trino",
    "tsql",
];

/// scythe engine aliases [`engine_to_sqruff_dialect`] recognizes -- listed so
/// [`validate_dialect`] can tell "a recognized scythe engine alias" (which
/// must translate through [`engine_to_sqruff_dialect`], e.g. `postgresql` ->
/// `postgres`) apart from "unrecognized input" (which must be rejected, not
/// silently degraded to `ansi` the way [`engine_to_sqruff_dialect`]'s
/// catch-all does for config-derived engine values).
const KNOWN_ENGINE_ALIASES: &[&str] = &[
    "postgresql",
    "postgres",
    "pg",
    "mysql",
    "mariadb",
    "sqlite",
    "sqlite3",
    "duckdb",
    "mssql",
    "sqlserver",
    "tsql",
    "redshift",
    "snowflake",
    "oracle",
];

/// Validate and normalize a `--dialect` value supplied on the command line
/// (`fmt --dialect`, `lint --dialect`) into a sqruff dialect name sqruff-lib
/// is guaranteed to accept.
///
/// Accepts two kinds of input, case-insensitively:
/// - A sqruff-native dialect name (`postgres`, `bigquery`, `tsql`, ...).
/// - A scythe engine alias ([`engine_to_sqruff_dialect`]'s canonical
///   input set, e.g. `postgresql`, `pg`, `mariadb`), translated to its
///   sqruff equivalent.
///
/// Anything else -- a typo, an engine scythe has no sqruff dialect for, or
/// gibberish -- is rejected with a message listing every accepted value,
/// instead of being passed through to sqruff-lib where it panics (see
/// [`KNOWN_SQRUFF_DIALECTS`]'s doc comment).
pub fn validate_dialect(raw: &str) -> Result<String, String> {
    let lower = raw.to_ascii_lowercase();
    if KNOWN_SQRUFF_DIALECTS.contains(&lower.as_str()) {
        return Ok(lower);
    }
    if KNOWN_ENGINE_ALIASES.contains(&lower.as_str()) {
        return Ok(engine_to_sqruff_dialect(&lower).to_string());
    }
    Err(format!(
        "unknown SQL dialect '{raw}'; accepted values: {}",
        KNOWN_SQRUFF_DIALECTS.join(", ")
    ))
}

/// Try to read the SQL dialect from a scythe.toml config file.
///
/// Returns `Ok(None)` when the config file does not exist -- a legitimate,
/// common case in explicit-file mode (`scythe fmt`/`scythe lint` on a bare
/// file list, with no project config at all). Returns `Err` when the file
/// *does* exist but cannot be read or fails to parse as valid TOML, instead
/// of silently degrading to `Ok(None)` (which every caller then reads as "no
/// dialect configured" and defaults to `ansi`).
///
/// Before this distinction, `scythe lint --config broken.toml pg.sql`
/// swallowed a genuinely invalid `--config` and linted with the wrong
/// dialect with no error at all -- see issue #206, item 4.
pub fn dialect_from_config(config_path: &str) -> Result<Option<String>, String> {
    use serde::Deserialize;

    #[derive(Deserialize)]
    struct MinConfig {
        sql: Vec<MinSql>,
    }

    #[derive(Deserialize)]
    struct MinSql {
        #[serde(default)]
        engine: Option<String>,
    }

    let config_str = match std::fs::read_to_string(config_path) {
        Ok(s) => s,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("failed to read config '{config_path}': {e}")),
    };
    let config: MinConfig =
        toml::from_str(&config_str).map_err(|e| format!("failed to parse config '{config_path}': {e}"))?;
    Ok(config
        .sql
        .first()
        .and_then(|s| s.engine.as_deref())
        .map(|e| engine_to_sqruff_dialect(e).to_string()))
}

/// Redact the password component of a connection URL like
/// `postgres://user:secret@host:5432/db` before it is printed to stderr, a
/// log line, or a CI console — never the URL itself.
///
/// Only the password between `:` and `@` in the userinfo component is
/// replaced with `***`; the scheme, username, host, port, path, and query
/// string are left intact so the message stays useful for debugging. URLs
/// with no `user:password@` component (or non-URL strings) are returned
/// unchanged since there is nothing to redact.
pub fn redact_url_password(url: &str) -> String {
    let Ok(re) = regex::Regex::new(r"(?P<prefix>://[^:/?#@\s]+):[^@/?#\s]+@") else {
        return url.to_string();
    };
    re.replace(url, "${prefix}:***@").into_owned()
}

/// The directory a `scythe.toml` config file lives in. `schema`/`queries`
/// glob patterns and `output` directories in the config are resolved
/// relative to this directory, not the process's current working directory.
///
/// Falls back to `"."` when `config_path` has no parent component (e.g. a
/// bare filename like `"scythe.toml"`).
///
/// `Path::parent()` returns `Some(Path::new(""))` -- not `None` -- for a
/// single-component relative path like `"scythe.toml"`, so the `None`
/// fallback above never actually fires for the common case of running from
/// the project root with the default config name. Left unhandled, every
/// message that prints this directory (e.g. `resolve_globs`'s "config dir:"
/// line) rendered an empty string instead of the intended `.`. Both the
/// `None` and `Some("")` cases are normalized to `"."` here.
pub fn config_dir(config_path: &str) -> &Path {
    let parent = Path::new(config_path).parent().unwrap_or_else(|| Path::new("."));
    if parent.as_os_str().is_empty() {
        Path::new(".")
    } else {
        parent
    }
}

/// Returns `true` when `output` (a relative path from `[[sql.gen]]`'s
/// `output = "..."`) would, once joined onto the project root, resolve
/// outside it -- i.e. a leading run of `..` components that is never
/// balanced by a preceding normal component. Absolute paths (including
/// Windows-style rooted paths, via [`Path::has_root`]) always escape,
/// regardless of the base directory.
///
/// Purely lexical: it walks `output`'s own components and tracks a
/// directory-depth counter, going negative exactly when a `..` pops past
/// the join point. This is deliberately *not* implemented by canonicalizing
/// `base_dir.join(output)` and checking `starts_with` -- the output
/// directory frequently does not exist yet (that is what `scythe generate`
/// is about to create), and canonicalization requires the path to exist.
/// It is also not implemented by naively collapsing `..` against an
/// accumulator that silently drops unmatched leading `..` components (the
/// way e.g. `cargo_util::paths::normalize_path` does) -- that approach is
/// designed for cleaning up already-safe paths, not for a security
/// containment check, and would make `"../../ESCAPED"` normalize to
/// `"ESCAPED"` and pass. See issue #207.
pub fn output_escapes_base(output: &Path) -> bool {
    use std::path::Component;

    if output.is_absolute() || output.has_root() {
        return true;
    }

    let mut depth: i64 = 0;
    for component in output.components() {
        match component {
            Component::ParentDir => {
                depth -= 1;
                if depth < 0 {
                    return true;
                }
            }
            Component::Normal(_) => depth += 1,
            Component::CurDir => {}
            Component::RootDir | Component::Prefix(_) => return true,
        }
    }
    false
}

/// Join `output` onto `base_dir`, rejecting the result when it escapes
/// `base_dir` (see [`output_escapes_base`]) unless `allow_escape` is set.
///
/// `label` identifies the config entry in the error message (e.g. the
/// backend name) so a rejected path can be traced back to the `[[sql.gen]]`
/// entry that produced it.
pub fn resolve_contained_output(
    base_dir: &Path,
    output: &str,
    label: &str,
    allow_escape: bool,
) -> Result<PathBuf, String> {
    let joined = base_dir.join(output);
    if allow_escape || !output_escapes_base(Path::new(output)) {
        return Ok(joined);
    }
    Err(format!(
        "{label}: output '{output}' escapes the project root '{base}'; scythe refuses to create \
         directories or write files outside the project by default -- pass --allow-output-escape \
         if writing there is deliberate",
        base = base_dir.display(),
    ))
}

/// Rebase a single glob pattern onto `base_dir`, unless the pattern is
/// already absolute or `base_dir` carries no information.
///
/// Rules, in order:
/// 1. Absolute patterns (checked via [`Path::has_root`], not
///    [`Path::is_absolute`] — on Windows a Unix-style absolute pattern like
///    `/abs/x` is *not* `is_absolute()` but *is* `has_root()`) pass through
///    unchanged.
/// 2. An empty or `"."` `base_dir` (e.g. `config_dir("scythe.toml")`, or
///    `config_dir("./scythe.toml")`) is treated as identity: the pattern is
///    returned unchanged rather than joined, so `"./db/*.sql"` and
///    `"db/*.sql"` report matches under the same spelling the user wrote.
///    This keeps `FileViolation.file` / SARIF / JSON output byte-stable
///    across equivalent `--config` spellings.
/// 3. Otherwise the pattern is prefixed with `base_dir`, escaping `base_dir`
///    (not the pattern) via [`glob::Pattern::escape`] so directory names
///    containing glob metacharacters (`[`, `]`, `?`, `*`, ...) are treated as
///    literal path components rather than compiled as glob syntax. Plain
///    `format!` string concatenation is used instead of [`Path::join`]: glob
///    accepts `/` as a separator on every platform, and `join` would
///    re-parse the escaped string and could reintroduce a platform separator
///    that disturbs the escaping.
pub(crate) fn rebase_pattern<'a>(pattern: &'a str, base_dir: &Path) -> Cow<'a, str> {
    let p = Path::new(pattern);
    if p.is_absolute() || p.has_root() {
        return Cow::Borrowed(pattern);
    }

    if base_dir.as_os_str().is_empty() || base_dir == Path::new(".") {
        return Cow::Borrowed(pattern);
    }

    let escaped_base = glob::Pattern::escape(&base_dir.to_string_lossy());
    let escaped_base = escaped_base.trim_end_matches(['/', '\\']);
    Cow::Owned(format!("{escaped_base}/{pattern}"))
}

/// Resolve a list of glob patterns relative to `base_dir` (see
/// [`rebase_pattern`]) and return every matched path as a string.
///
/// `label` identifies the call site (e.g. `"[main] schema"`) for the error
/// message emitted when a pattern matches no files — matching nothing is
/// treated as a hard configuration error rather than a warning, since paths
/// in `scythe.toml` resolve relative to the config file's directory (not the
/// process's current working directory) as of 0.13.0, and an empty match is
/// the most common symptom of a stale CWD-relative pattern.
pub fn resolve_globs(
    patterns: &[String],
    base_dir: &Path,
    label: &str,
) -> Result<Vec<String>, Box<dyn std::error::Error>> {
    let mut paths = Vec::new();
    for pattern in patterns {
        let rebased = rebase_pattern(pattern, base_dir);
        let matches: Vec<_> = glob::glob(&rebased)?.collect::<Result<Vec<_>, _>>()?;
        if matches.is_empty() {
            return Err(format!(
                "{label} pattern '{pattern}' matched no files\n  \
                 config dir: {config_dir}\n  \
                 resolved:   {resolved}\n  \
                 note: paths in scythe.toml resolve relative to the config file's directory,\n        \
                 not the current working directory (changed in 0.13.0)",
                config_dir = base_dir.display(),
                resolved = rebased,
            )
            .into());
        }
        for path in matches {
            paths.push(path.display().to_string());
        }
    }
    Ok(paths)
}

/// Effective severity of `SC-PARSE01` (query fails to parse) and
/// `SC-PARSE02` (query fails to analyze), resolved once from
/// [`scythe_lint::parse_registry`] after applying `scythe.toml`'s `[lint]`
/// table.
///
/// Both findings are produced outside the `LintRule::check_*` path -- a
/// query that fails to parse never becomes an `AnalyzedQuery`, so there is
/// no `LintContext` to run a rule against -- so they cannot pick up their
/// severity by being iterated out of a [`scythe_lint::RuleRegistry`]'s
/// `active_rules`, the way a SQL rule does. Resolving them here through
/// [`scythe_lint::RuleRegistry::effective_severity`] -- the same call every
/// other rule's severity goes through -- is what keeps them configurable
/// anyway: `check`, `lint`, and `audit` each build this from their own
/// parsed `[lint]` table, so `[lint.rules] "SC-PARSE01" = "warn"` reaches
/// all three commands identically. Before this existed, each command
/// hardcoded `Severity::Error` at the point its own ad hoc finding was
/// constructed, so `[lint]` had no effect on either id anywhere.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ParseSeverities {
    pub unparseable: scythe_lint::types::Severity,
    pub unanalyzable: scythe_lint::types::Severity,
}

impl ParseSeverities {
    /// Resolve both parse-failure severities against `registry`.
    pub fn from_registry(registry: &scythe_lint::RuleRegistry) -> Self {
        use scythe_lint::rules::parse;

        Self {
            unparseable: registry.effective_severity(&parse::UnparseableQuery),
            unanalyzable: registry.effective_severity(&parse::UnanalyzableQuery),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug, Deserialize)]
    struct SourceConfig {
        #[serde(default)]
        schema_source: SchemaSource,
    }

    #[test]
    fn schema_source_defaults_to_parse_and_rejects_unknown_values() {
        let omitted: SourceConfig = toml::from_str("").unwrap();
        let explicit: SourceConfig = toml::from_str("schema_source = \"parse\"").unwrap();
        assert_eq!(omitted.schema_source, SchemaSource::Parse);
        assert_eq!(explicit.schema_source, SchemaSource::Parse);

        let error = toml::from_str::<SourceConfig>("schema_source = \"compile\"").unwrap_err();
        let rendered = error.to_string();
        assert!(rendered.contains("compile"));
        assert!(rendered.contains("parse"));
        assert!(rendered.contains("execute"));
    }

    #[test]
    fn execute_source_validation_accepts_supported_aliases_only() {
        for engine in ["sqlite", "sqlite3", "SQLITE", "duckdb", "DuckDB"] {
            assert_eq!(
                validate_schema_source("generate", "main", engine, SchemaSource::Execute),
                Ok(())
            );
        }
        assert_eq!(
            validate_schema_source("generate", "main", "postgresql", SchemaSource::Parse),
            Ok(())
        );

        let error = validate_schema_source("check", "warehouse", "postgresql", SchemaSource::Execute).unwrap_err();
        assert!(error.contains("check [warehouse]"));
        assert!(error.contains("postgresql"));
        assert!(error.contains("sqlite, sqlite3, duckdb"));
    }

    #[test]
    fn omitted_source_preserves_parse_catalog() {
        let directory = tempfile::tempdir().unwrap();
        let schema_path = directory.path().join("schema.sql");
        let schema = "CREATE TABLE users (id INTEGER PRIMARY KEY, name TEXT NOT NULL);";
        std::fs::write(&schema_path, schema).unwrap();
        let schema_files = vec![schema_path.display().to_string()];
        let expected = Catalog::from_ddl_with_dialect(&[schema], &SqlDialect::SQLite).unwrap();

        let loaded = load_catalog(CatalogLoadRequest {
            command: "generate",
            config_name: "main",
            engine: "sqlite",
            dialect: SqlDialect::SQLite,
            schema_files: &schema_files,
            source: SchemaSource::default(),
        })
        .unwrap();

        assert_eq!(loaded.schema_contents, vec![schema]);
        assert_eq!(loaded.catalog.fingerprint(), expected.fingerprint());
    }

    #[test]
    fn execute_source_loads_sqlite_and_duckdb_catalogs() {
        let directory = tempfile::tempdir().unwrap();
        let schema_path = directory.path().join("schema.sql");
        std::fs::write(
            &schema_path,
            "CREATE TABLE users (id INTEGER PRIMARY KEY, name VARCHAR NOT NULL);",
        )
        .unwrap();
        let schema_files = vec![schema_path.display().to_string()];

        for (engine, dialect, expected_table) in [
            ("sqlite3", SqlDialect::SQLite, "users"),
            ("duckdb", SqlDialect::PostgreSQL, "main.users"),
        ] {
            let loaded = load_catalog(CatalogLoadRequest {
                command: "lint",
                config_name: "main",
                engine,
                dialect,
                schema_files: &schema_files,
                source: SchemaSource::Execute,
            })
            .unwrap();
            assert_eq!(
                loaded.catalog.tables().cloned().collect::<Vec<_>>(),
                vec![expected_table.to_string()]
            );
        }
    }

    #[test]
    fn execute_failure_reports_command_config_engine_source_and_file() {
        let directory = tempfile::tempdir().unwrap();
        let schema_path = directory.path().join("broken.sql");
        std::fs::write(&schema_path, "CREATE TABL broken (id INTEGER);").unwrap();
        let schema_files = vec![schema_path.display().to_string()];

        let error = load_catalog(CatalogLoadRequest {
            command: "audit",
            config_name: "broken-schema",
            engine: "sqlite",
            dialect: SqlDialect::SQLite,
            schema_files: &schema_files,
            source: SchemaSource::Execute,
        })
        .err()
        .expect("invalid executable DDL must fail")
        .to_string();

        assert!(error.contains("audit [broken-schema]"));
        assert!(error.contains("schema_source=execute"));
        assert!(error.contains("sqlite"));
        assert!(error.contains(&schema_path.display().to_string()));
        assert!(error.contains("executing schema DDL"));
    }

    /// Unconfigured, `ParseSeverities` must reflect `parse_registry`'s own
    /// defaults (both `Error`) rather than a second, hand-written copy of
    /// them -- a change to either rule's `default_severity()` must show up
    /// here automatically.
    #[test]
    fn parse_severities_default_to_error() {
        let severities = ParseSeverities::from_registry(&scythe_lint::parse_registry());
        assert_eq!(severities.unparseable, scythe_lint::types::Severity::Error);
        assert_eq!(severities.unanalyzable, scythe_lint::types::Severity::Error);
    }

    /// The behaviour this struct exists for: `[lint.rules]` overrides
    /// applied to `parse_registry()` before `from_registry` runs must be
    /// visible in the resolved severities.
    #[test]
    fn parse_severities_follow_lint_config_overrides() {
        let mut registry = scythe_lint::parse_registry();
        let mut config = scythe_lint::types::LintConfig::default();
        config
            .rules
            .insert("SC-PARSE01".to_string(), scythe_lint::types::Severity::Warn);
        config
            .rules
            .insert("SC-PARSE02".to_string(), scythe_lint::types::Severity::Off);
        registry.apply_config(&config);

        let severities = ParseSeverities::from_registry(&registry);
        assert_eq!(severities.unparseable, scythe_lint::types::Severity::Warn);
        assert_eq!(severities.unanalyzable, scythe_lint::types::Severity::Off);
    }

    #[test]
    fn redact_url_password_masks_password_only() {
        let redacted = redact_url_password("postgres://scythe:hunter2@localhost:5432/mydb?sslmode=disable");
        assert_eq!(redacted, "postgres://scythe:***@localhost:5432/mydb?sslmode=disable");
        assert!(!redacted.contains("hunter2"), "password must not survive redaction");
    }

    #[test]
    fn redact_url_password_leaves_urls_without_password_unchanged() {
        assert_eq!(
            redact_url_password("postgres://localhost:5432/mydb"),
            "postgres://localhost:5432/mydb"
        );
        assert_eq!(
            redact_url_password("postgres://scythe@localhost:5432/mydb"),
            "postgres://scythe@localhost:5432/mydb"
        );
    }

    #[test]
    fn redact_url_password_leaves_non_url_strings_unchanged() {
        assert_eq!(redact_url_password("not a url at all"), "not a url at all");
        assert_eq!(redact_url_password(""), "");
    }

    /// Absolute patterns pass through untouched regardless of `base_dir`.
    ///
    /// `has_root()` (not `is_absolute()`) is what `rebase_pattern` checks,
    /// because a Unix-style absolute pattern like `/abs/x` is NOT
    /// `is_absolute()` on Windows but IS `has_root()` there — so this is the
    /// check that keeps such patterns passing through unchanged on every
    /// platform. A Windows drive-letter pattern (`C:\x`) is only meaningfully
    /// "absolute" under Windows path semantics, so that half of the
    /// assertion is compiled in for Windows only; `has_root()`/
    /// `is_absolute()` both report `false` for it on Unix, where it is just
    /// an ordinary (if unusual) relative filename.
    #[test]
    fn rebase_pattern_passes_absolute_through() {
        let base = Path::new("/some/base");
        assert_eq!(rebase_pattern("/abs/x", base), Cow::Borrowed("/abs/x"));

        #[cfg(windows)]
        {
            let win_base = Path::new(r"C:\some\base");
            assert_eq!(rebase_pattern(r"C:\x", win_base), Cow::Borrowed(r"C:\x"));
        }
    }

    /// An empty `base_dir` (from `config_dir("scythe.toml")`) and an
    /// explicit `"."` `base_dir` (from `config_dir("./scythe.toml")`) must
    /// both be treated as identity, so equivalent `--config` spellings
    /// report matched paths using the exact string the caller wrote instead
    /// of a `./`-prefixed variant.
    #[test]
    fn rebase_pattern_is_identity_for_empty_and_dot_base() {
        assert_eq!(rebase_pattern("db/*.sql", Path::new("")), Cow::Borrowed("db/*.sql"));
        assert_eq!(rebase_pattern("db/*.sql", Path::new(".")), Cow::Borrowed("db/*.sql"));
    }

    /// A base directory containing glob metacharacters (e.g. a project
    /// literally named `a[b]`) must be escaped via `glob::Pattern::escape`
    /// before being prefixed onto the pattern, or the bracket would be
    /// compiled as a character class and silently match nothing. Only the
    /// base is escaped — the user's own pattern passes through untouched.
    #[test]
    fn rebase_pattern_escapes_metacharacters_in_base() {
        let base = Path::new("a[b]");
        assert_eq!(
            rebase_pattern("x.sql", base),
            Cow::<str>::Owned("a[[]b[]]/x.sql".to_string())
        );
    }

    /// #204 regression: a file with real SQL and no annotation at all must
    /// be flagged, not treated the same as a comment-only stub.
    #[test]
    fn has_unannotated_sql_detects_a_file_with_no_annotation_at_all() {
        let content = "SELECT id, name FROM users WHERE id = $1;\nDELETE FROM users;\n";
        assert!(has_unannotated_sql(content));
    }

    /// A real statement sitting before the first annotation is exactly the
    /// case `split_query_blocks` silently discards.
    #[test]
    fn has_unannotated_sql_detects_content_before_first_annotation() {
        let content = "DELETE FROM users;\n-- name: GetUser :one\nSELECT * FROM users WHERE id = $1;\n";
        assert!(has_unannotated_sql(content));
    }

    /// A header comment (not an annotation) before the first real annotation
    /// is the normal, intentional case and must not be flagged.
    #[test]
    fn has_unannotated_sql_allows_a_leading_comment_header() {
        let content =
            "-- License: MIT\n-- Copyright 2024\n\n-- name: GetUser :one\nSELECT * FROM users WHERE id = $1;\n";
        assert!(!has_unannotated_sql(content));
    }

    /// A comment-only file (or an empty one) has nothing to silently drop.
    #[test]
    fn has_unannotated_sql_allows_comment_only_file() {
        assert!(!has_unannotated_sql("-- just a comment\n"));
        assert!(!has_unannotated_sql(""));
    }

    /// A well-formed file (annotation first, statement after) is never
    /// flagged regardless of how many blocks it has.
    #[test]
    fn has_unannotated_sql_allows_well_formed_file() {
        let content = "-- name: GetUser :one\nSELECT * FROM users WHERE id = $1;\n\n-- name: ListUsers :many\nSELECT * FROM users;\n";
        assert!(!has_unannotated_sql(content));
    }

    /// The exact canonical scythe engine name (`postgresql`) must validate,
    /// not just sqruff's own `postgres` spelling -- #205's headline
    /// reproduction is this alias panicking.
    #[test]
    fn validate_dialect_accepts_canonical_scythe_engine_aliases() {
        assert_eq!(validate_dialect("postgresql").unwrap(), "postgres");
        assert_eq!(validate_dialect("pg").unwrap(), "postgres");
        assert_eq!(validate_dialect("mariadb").unwrap(), "mysql");
        assert_eq!(validate_dialect("sqlite3").unwrap(), "sqlite");
    }

    /// sqruff-native dialect names not present in scythe's own engine alias
    /// table (e.g. `bigquery`) must still validate, case-insensitively.
    #[test]
    fn validate_dialect_accepts_native_sqruff_dialect_names() {
        assert_eq!(validate_dialect("bigquery").unwrap(), "bigquery");
        assert_eq!(validate_dialect("ANSI").unwrap(), "ansi");
        assert_eq!(validate_dialect("Postgres").unwrap(), "postgres");
    }

    /// Gibberish must be rejected with a message naming the accepted values,
    /// never passed through to sqruff-lib where `DialectKind::from_str(..).unwrap()`
    /// panics (exit 101).
    #[test]
    fn validate_dialect_rejects_unknown_values_with_accepted_list() {
        let err = validate_dialect("klingon").unwrap_err();
        assert!(err.contains("klingon"));
        assert!(err.contains("postgres"));
        assert!(err.contains("ansi"));
    }

    #[test]
    fn config_dir_normalizes_bare_filename_to_dot() {
        assert_eq!(config_dir("scythe.toml"), Path::new("."));
        assert_eq!(config_dir("./scythe.toml"), Path::new("."));
    }

    #[test]
    fn config_dir_keeps_a_real_parent() {
        assert_eq!(config_dir("project/scythe.toml"), Path::new("project"));
    }

    /// #207: an absolute `output` always escapes, regardless of `base_dir`.
    #[test]
    fn output_escapes_base_rejects_absolute_paths() {
        assert!(output_escapes_base(Path::new("/tmp/ABSOLUTE")));
    }

    /// #207: `../../ESCAPED` pops past the join point immediately.
    #[test]
    fn output_escapes_base_rejects_parent_traversal() {
        assert!(output_escapes_base(Path::new("../../ESCAPED")));
    }

    /// `..` that stays balanced by a preceding normal component (e.g.
    /// `sub/../thing`) never leaves the project root and must be allowed.
    #[test]
    fn output_escapes_base_allows_balanced_parent_traversal() {
        assert!(!output_escapes_base(Path::new("sub/../thing")));
        assert!(!output_escapes_base(Path::new("generated")));
        assert!(!output_escapes_base(Path::new("./generated")));
    }

    #[test]
    fn resolve_contained_output_rejects_escape_by_default() {
        let err = resolve_contained_output(Path::new("proj"), "../../ESCAPED", "python-psycopg3", false).unwrap_err();
        assert!(err.contains("python-psycopg3"));
        assert!(err.contains("../../ESCAPED"));
        assert!(err.contains("--allow-output-escape"));
    }

    #[test]
    fn resolve_contained_output_allows_escape_with_opt_out() {
        let result = resolve_contained_output(Path::new("proj"), "../../ESCAPED", "python-psycopg3", true);
        assert!(result.is_ok());
    }

    #[test]
    fn resolve_contained_output_allows_contained_paths() {
        let result = resolve_contained_output(Path::new("proj"), "generated", "rust-sqlx", false);
        assert_eq!(result.unwrap(), Path::new("proj/generated"));
    }

    fn located(text: &str) -> LocatedBlock {
        LocatedBlock {
            path: "q.sql".to_string(),
            line: 7,
            text: text.to_string(),
            dialect: SqlDialect::PostgreSQL,
        }
    }

    #[test]
    fn only_a_block_that_uses_variants_carries_its_line() {
        let cases = [
            ("-- @name A\n-- @variants o = a | b\nSELECT {{o}};", Some(7)),
            ("-- @name A\n--  @VARIANTS o = a | b\nSELECT {{o}};", Some(7)),
            ("-- @name A\nSELECT {{o}};", Some(7)),
            ("-- @name A\n-- @returns :one\nSELECT 1;", None),
            ("-- @name A\n-- @variantsx o\nSELECT 1;", None),
            ("-- @name A\nSELECT '{{o}}' AS text;", None),
            ("-- @name A\nSELECT 1 /*\n-- @variants o = a | b\n*/;", None),
        ];
        for (text, expected) in cases {
            let block = located(text);
            assert_eq!(block.variants_line(), expected, "{text:?}");
            let error = block.locate(ScytheError::invalid_annotation("boom"));
            let (origin, message) = match expected {
                Some(_) => ("q.sql:7", "q.sql:7: boom"),
                None => ("q.sql", "boom"),
            };
            assert_eq!(block.origin(), origin, "{text:?}");
            assert_eq!(error.message, message, "{text:?}");
        }
    }

    #[test]
    fn a_failed_expansion_is_collected_and_the_rest_of_the_file_is_kept() {
        let file = QueryFileText {
            path: "q.sql".to_string(),
            content: "-- @name A\n-- @returns :one\n-- @include missing\n;\n-- @name B\n-- @returns :one\nSELECT 1;\n"
                .to_string(),
        };
        let library = FragmentLibrary::default();

        let expanded = expand_blocks_lenient(&library, &file, SqlDialect::PostgreSQL);

        assert_eq!(
            expanded.blocks,
            vec![LocatedBlock {
                path: "q.sql".to_string(),
                line: 5,
                text: "-- @name B\n-- @returns :one\nSELECT 1;".to_string(),
                dialect: SqlDialect::PostgreSQL,
            }]
        );
        assert_eq!(expanded.errors.len(), 1);
        assert_eq!(
            expanded.errors[0].message,
            "q.sql:3: unknown fragment \"missing\" (no fragments are defined)"
        );
        let strict = expanded_query_blocks(&library, &file, SqlDialect::PostgreSQL).unwrap_err();
        assert_eq!(strict.message, expanded.errors[0].message);
    }

    #[test]
    fn a_file_listed_under_queries_and_fragments_is_read_once() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("queries.sql").display().to_string();
        std::fs::write(
            &path,
            "-- @fragment live\ndeleted_at IS NULL\n-- @end\n-- @name A\n-- @returns :one\nSELECT 1;\n",
        )
        .unwrap();

        let sources = load_query_sources(
            std::slice::from_ref(&path),
            std::slice::from_ref(&path),
            SqlDialect::PostgreSQL,
        )
        .expect("a file in both lists defines its fragments once");

        let block = BlockSource {
            path: "q.sql",
            line: 1,
            text: "-- @name B\n-- @returns :one\n-- @include live",
        };
        assert_eq!(
            sources.library.expand_block(&block, SqlDialect::PostgreSQL).unwrap(),
            "-- @name B\n-- @returns :one\ndeleted_at IS NULL"
        );
        assert_eq!(sources.files.len(), 1);
        assert_eq!(
            sources.files[0].content,
            "\n\n\n-- @name A\n-- @returns :one\nSELECT 1;"
        );
    }

    #[test]
    fn a_fragments_only_file_may_not_declare_a_query() {
        let directory = tempfile::tempdir().unwrap();
        let queries = directory.path().join("queries.sql").display().to_string();
        let fragments = directory.path().join("fragments.sql").display().to_string();
        std::fs::write(&queries, "-- @name A\n-- @returns :one\nSELECT 1;\n").unwrap();
        std::fs::write(
            &fragments,
            "-- @fragment live\ndeleted_at IS NULL\n-- @end\n-- @name Stray\n-- @returns :one\nSELECT 2;\n",
        )
        .unwrap();

        let error = load_query_sources(&[queries], std::slice::from_ref(&fragments), SqlDialect::PostgreSQL)
            .expect_err("a query in a fragments-only file is an error");

        assert_eq!(
            error.to_string(),
            format!(
                "{fragments}:4: a file listed under `fragments` may only hold `-- @fragment` definitions, but it \
                 declares the query `-- @name Stray`; move the query to a `queries` file"
            )
        );
    }

    fn finding(rule: &'static str, message: &str) -> (Violation, Severity) {
        (
            Violation {
                rule_id: Cow::Borrowed(rule),
                message: message.to_string(),
                fix: None,
            },
            Severity::Warn,
        )
    }

    fn rendered(violations: Vec<(Violation, Severity)>) -> Vec<(String, String)> {
        violations
            .into_iter()
            .map(|(violation, _)| (violation.rule_id.to_string(), violation.message))
            .collect()
    }

    #[test]
    fn a_finding_every_combination_produces_is_reported_once_and_unnamed() {
        let merged = merge_combination_violations(vec![
            ("order = a".to_string(), vec![finding("SC-X01", "same")]),
            ("order = b".to_string(), vec![finding("SC-X01", "same")]),
        ]);

        assert_eq!(rendered(merged), vec![("SC-X01".to_string(), "same".to_string())]);
    }

    #[test]
    fn a_finding_only_some_combinations_produce_is_named_per_combination() {
        let merged = merge_combination_violations(vec![
            ("order = a".to_string(), vec![finding("SC-X01", "same")]),
            (
                "order = b".to_string(),
                vec![finding("SC-X01", "same"), finding("SC-X02", "only b")],
            ),
            (
                "order = c".to_string(),
                vec![finding("SC-X01", "same"), finding("SC-X02", "only c")],
            ),
        ]);

        assert_eq!(
            rendered(merged),
            vec![
                ("SC-X01".to_string(), "same".to_string()),
                ("SC-X02".to_string(), "only b (variant: order = b)".to_string()),
                ("SC-X02".to_string(), "only c (variant: order = c)".to_string()),
            ]
        );
    }

    #[test]
    fn a_rule_message_that_differs_per_combination_is_never_merged() {
        let merged = merge_combination_violations(vec![
            ("o = a".to_string(), vec![finding("SC-X01", "table a")]),
            ("o = b".to_string(), vec![finding("SC-X01", "table b")]),
        ]);

        assert_eq!(
            rendered(merged),
            vec![
                ("SC-X01".to_string(), "table a (variant: o = a)".to_string()),
                ("SC-X01".to_string(), "table b (variant: o = b)".to_string()),
            ]
        );
    }

    #[test]
    fn no_findings_in_any_combination_stay_empty() {
        let merged = merge_combination_violations(vec![
            ("o = a".to_string(), Vec::new()),
            ("o = b".to_string(), Vec::new()),
        ]);

        assert!(merged.is_empty());
    }

    #[test]
    fn a_definition_error_is_distinguishable_from_a_read_failure() {
        let directory = tempfile::tempdir().unwrap();
        let queries = directory.path().join("queries.sql");
        std::fs::write(&queries, "-- @fragment f\nx = 1\n").unwrap();
        let patterns = vec!["queries.sql".to_string()];

        let error = load_block_sources("main", &patterns, &[], directory.path(), SqlDialect::PostgreSQL)
            .expect_err("an unclosed fragment is an error");

        assert_eq!(
            error.downcast_ref::<FragmentDefinitionError>(),
            Some(&FragmentDefinitionError(format!(
                "{}:1: fragment \"f\" is never closed; end it with `-- @end`",
                queries.display()
            )))
        );

        let missing = load_block_sources(
            "main",
            &["missing.sql".to_string()],
            &[],
            directory.path(),
            SqlDialect::PostgreSQL,
        )
        .expect_err("a glob that matches nothing is an error");
        assert!(missing.downcast_ref::<FragmentDefinitionError>().is_none());
    }

    #[test]
    fn load_block_sources_resolves_both_globs_relative_to_the_config_directory() {
        let directory = tempfile::tempdir().unwrap();
        std::fs::write(
            directory.path().join("queries.sql"),
            "-- @name A\n-- @returns :one\n-- @include live\n",
        )
        .unwrap();
        std::fs::write(
            directory.path().join("fragments.sql"),
            "-- @fragment live\ndeleted_at IS NULL\n-- @end\n",
        )
        .unwrap();

        let loaded = load_block_sources(
            "main",
            &["queries.sql".to_string()],
            &["fragments.sql".to_string()],
            directory.path(),
            SqlDialect::PostgreSQL,
        )
        .expect("both files load");

        assert_eq!(
            loaded.query_files,
            vec![directory.path().join("queries.sql").display().to_string()]
        );
        let block = BlockSource {
            path: "q.sql",
            line: 1,
            text: "-- @name B\n-- @returns :one\n-- @include live",
        };
        assert_eq!(
            loaded
                .sources
                .library
                .expand_block(&block, SqlDialect::PostgreSQL)
                .unwrap(),
            "-- @name B\n-- @returns :one\ndeleted_at IS NULL"
        );
    }
}
