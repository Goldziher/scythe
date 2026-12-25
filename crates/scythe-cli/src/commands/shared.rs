use std::borrow::Cow;
use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::path::{Component, Path, PathBuf};

use scythe_core::analyzer::{AnalyzeOptions, AnalyzedQuery, ArrayElements};
use scythe_core::catalog::Catalog;
use scythe_core::dialect::SqlDialect;
use scythe_core::errors::ScytheError;
use scythe_core::fragments::{BlockSource, FragmentLibrary, SourceFile};
use scythe_core::migration::{
    SectionFormat, UpSection, read_up_section, without_byte_order_mark, without_down_section,
};
use scythe_core::parser::{Query, parse_sql_statement};
use scythe_core::variants::{self, uses_variants};
use scythe_lint::{LintContext, LintEngine, LintReport, QueryViolation, Severity, Violation, apply_allow_annotations};
use serde::Deserialize;

const EXECUTABLE_SCHEMA_ENGINES: &[&str] = &["sqlite", "sqlite3", "duckdb"];

/// The `[scythe]` keys that change how every query is analyzed.
#[derive(Debug, Clone, Copy, Default, Deserialize, PartialEq, Eq)]
pub struct AnalysisSettings {
    /// `array_elements = "nullable" | "non_null"`: whether array parameters
    /// take NULL elements unless `-- @nullable_elements` says otherwise.
    #[serde(default, deserialize_with = "deserialize_array_elements")]
    pub array_elements: ArrayElements,
}

impl AnalysisSettings {
    /// The options the analyzer runs under.
    pub fn options(self) -> AnalyzeOptions {
        AnalyzeOptions {
            array_elements: self.array_elements,
        }
    }
}

fn deserialize_array_elements<'de, D>(deserializer: D) -> Result<ArrayElements, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = String::deserialize(deserializer)?;
    value
        .parse()
        .map_err(|message| serde::de::Error::custom(format!("invalid [scythe] {message}")))
}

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

/// How the files matched by a `[[sql]]` block's `schema` globs are laid out
/// as migrations.
#[derive(Debug, Clone, Copy, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum MigrationFormat {
    /// Each file is an up-only migration, read as written.
    #[default]
    Plain,
    /// One file per migration with `-- migrate:up` / `-- migrate:down` sections.
    Dbmate,
    /// One file per migration with `-- +goose Up` / `-- +goose Down` sections.
    Goose,
    /// One file per migration with `-- Up Migration` / `-- Down Migration`
    /// sections, as node-pg-migrate reads them.
    #[serde(rename = "node-pg-migrate")]
    NodePgMigrate,
    /// Paired `*.up.sql` / `*.down.sql` files; only the up files are read.
    UpDown,
}

impl fmt::Display for MigrationFormat {
    /// The spelling `migration_format` takes in `scythe.toml`.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Plain => "plain",
            Self::Dbmate => "dbmate",
            Self::Goose => "goose",
            Self::NodePgMigrate => "node-pg-migrate",
            Self::UpDown => "updown",
        })
    }
}

impl MigrationFormat {
    /// Whether a file holds more than its up migration, so that it cannot be
    /// run as written.
    pub(crate) fn has_sections(self) -> bool {
        self.section_format().is_some()
    }

    // The single-file section layout to extract the up section of, if any.
    fn section_format(self) -> Option<SectionFormat> {
        match self {
            Self::Dbmate => Some(SectionFormat::Dbmate),
            Self::Goose => Some(SectionFormat::Goose),
            Self::NodePgMigrate => Some(SectionFormat::NodePgMigrate),
            Self::Plain | Self::UpDown => None,
        }
    }
}

/// Inputs shared by generate, check, lint, and configured audit catalog loading.
struct CatalogLoadRequest<'a> {
    pub command: &'static str,
    pub config_name: &'a str,
    pub engine: &'a str,
    pub dialect: SqlDialect,
    pub schema_files: &'a [String],
    /// Type-only files read as plain SQL before `schema_files`.
    pub external_files: &'a [String],
    pub source: SchemaSource,
    pub migration_format: MigrationFormat,
}

/// A catalog and the exact configured schema inputs that produced it.
pub struct LoadedCatalog {
    pub catalog: Catalog,
    /// The up content of each migration file, in `schema` order; the external
    /// files, which only feed the catalog, are not listed.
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

/// The schema inputs of one `[[sql]]` block, as configured.
pub struct SchemaBlock<'a> {
    pub command: &'static str,
    pub config_name: &'a str,
    pub engine: &'a str,
    pub dialect: SqlDialect,
    /// The block's `schema` globs.
    pub patterns: &'a [String],
    /// The block's `schema_external` globs: type-only files that join the
    /// catalog but are never migrations.
    pub external_patterns: &'a [String],
    /// The directory the globs are relative to.
    pub base_dir: &'a Path,
    pub source: SchemaSource,
    pub migration_format: MigrationFormat,
}

/// The migration files of a block, in replay order, and the catalog built
/// from its external files followed by those migrations.
pub struct ResolvedSchema {
    /// The files `schema` matched; the external files are not among them.
    pub files: Vec<String>,
    pub loaded: LoadedCatalog,
}

/// Resolve a block's `schema` globs in migration order and load the catalog
/// from them, reading each file as its `migration_format` says. Every command
/// that builds a catalog from the configured schema goes through here, so they
/// all read the same files in the same order. The `schema_external` files load
/// first, as plain SQL, and stay out of the returned `files`.
pub fn resolve_and_load_schema(block: &SchemaBlock<'_>) -> Result<ResolvedSchema, Box<dyn std::error::Error>> {
    let files = resolve_schema_globs(
        block.patterns,
        block.base_dir,
        &format!("[{}] schema", block.config_name),
        block.migration_format,
    )?;
    let external_files = resolve_external_globs(
        block.command,
        block.config_name,
        block.external_patterns,
        block.base_dir,
        &files,
    )?;
    let loaded = load_catalog(CatalogLoadRequest {
        command: block.command,
        config_name: block.config_name,
        engine: block.engine,
        dialect: block.dialect,
        schema_files: &files,
        external_files: &external_files,
        source: block.source,
        migration_format: block.migration_format,
    })?;
    Ok(ResolvedSchema { files, loaded })
}

/// Resolve a block's `schema_external` globs, rejecting a file that `schema`
/// also matched (`migrations`): it cannot be both a migration and a type-only
/// declaration.
pub(crate) fn resolve_external_globs(
    command: &str,
    config_name: &str,
    patterns: &[String],
    base_dir: &Path,
    migrations: &[String],
) -> Result<Vec<String>, Box<dyn std::error::Error>> {
    let external = resolve_globs(patterns, base_dir, &format!("[{config_name}] schema_external"))?;
    reject_shared_files(command, config_name, &external, migrations)?;
    Ok(external)
}

/// Reject a file that both `schema` (`migrations`) and a `schema_external`
/// pattern match. Unlike [`resolve_external_globs`], a pattern that matches
/// nothing, or reaches a path that cannot be read, is not an error: a command
/// that never reads external files has no use for them being present.
pub(crate) fn reject_external_overlap(
    command: &str,
    config_name: &str,
    patterns: &[String],
    base_dir: &Path,
    migrations: &[String],
) -> Result<(), Box<dyn std::error::Error>> {
    let mut external = Vec::new();
    for pattern in patterns {
        // A path the glob cannot read (a directory without permission) cannot be a migration
        // either, so it is skipped instead of failing a command that never reads these files.
        for path in glob::glob(&rebase_pattern(pattern, base_dir))?.flatten() {
            external.push(path.display().to_string());
        }
    }
    reject_shared_files(command, config_name, &external, migrations)
}

fn reject_shared_files(
    command: &str,
    config_name: &str,
    external: &[String],
    migrations: &[String],
) -> Result<(), Box<dyn std::error::Error>> {
    let migration_paths: HashSet<PathBuf> = migrations.iter().map(|file| canonical_or_given(file)).collect();
    match external
        .iter()
        .find(|file| migration_paths.contains(&canonical_or_given(file)))
    {
        Some(shared) => Err(format!(
            "{command} [{config_name}] file `{shared}` matches both `schema` and `schema_external`; a type-only \
             file must not also be a migration"
        )
        .into()),
        None => Ok(()),
    }
}

fn canonical_or_given(file: &str) -> PathBuf {
    std::fs::canonicalize(file).unwrap_or_else(|_| PathBuf::from(file))
}

/// Load one configured schema through the selected parse or execute path.
fn load_catalog(request: CatalogLoadRequest<'_>) -> Result<LoadedCatalog, Box<dyn std::error::Error>> {
    validate_schema_source(request.command, request.config_name, request.engine, request.source)?;
    if request.source == SchemaSource::Execute && request.migration_format.section_format().is_some() {
        return Err(format!(
            "{} [{}] migration_format={} cannot be combined with schema_source=execute: the embedded database \
             would run the down sections too",
            request.command, request.config_name, request.migration_format
        )
        .into());
    }

    let external_contents = request
        .external_files
        .iter()
        .map(|path| read_external_content(&request, path))
        .collect::<Result<Vec<_>, _>>()?;
    let schema_contents = request
        .schema_files
        .iter()
        .map(|path| read_up_content(&request, path, request.migration_format))
        .collect::<Result<Vec<_>, _>>()?;

    let catalog = match request.source {
        SchemaSource::Parse => {
            let schema_refs = external_contents
                .iter()
                .chain(&schema_contents)
                .map(String::as_str)
                .collect::<Vec<_>>();
            let built = match request.migration_format {
                MigrationFormat::Plain => Catalog::from_ddl_for_engine(&schema_refs, &request.dialect, request.engine),
                MigrationFormat::Dbmate
                | MigrationFormat::Goose
                | MigrationFormat::NodePgMigrate
                | MigrationFormat::UpDown => {
                    Catalog::from_up_ddl_for_engine(&schema_refs, &request.dialect, request.engine)
                }
            };
            let catalog = built.map_err(|error| {
                format!(
                    "{} [{}] schema_source=parse engine `{}` failed to parse configured schema: {}",
                    request.command, request.config_name, request.engine, error
                )
            })?;
            if request.engine.eq_ignore_ascii_case("redshift") {
                catalog.with_unenforced_primary_keys()
            } else {
                catalog
            }
        }
        SchemaSource::Execute => {
            let paths = request
                .external_files
                .iter()
                .chain(request.schema_files)
                .map(PathBuf::from)
                .collect::<Vec<_>>();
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

    // Without it the analyzer takes every engine of the PostgreSQL dialect for PostgreSQL itself.
    Ok(LoadedCatalog {
        catalog: catalog.with_engine(request.engine),
        schema_contents,
    })
}

// Read one `schema_external` file as the plain schema reader does, whatever the
// block's `migration_format`: cut at its first dbmate or goose down marker.
fn read_external_content(request: &CatalogLoadRequest<'_>, path: &str) -> Result<String, String> {
    let content = std::fs::read_to_string(path).map_err(|error| {
        format!(
            "{} [{}] schema_source={} engine `{}` failed to read schema_external file `{}`: {}",
            request.command, request.config_name, request.source, request.engine, path, error
        )
    })?;
    Ok(without_down_section(&content, &request.dialect).into_owned())
}

// Read one schema file and reduce it to the up part of its migration.
fn read_up_content(request: &CatalogLoadRequest<'_>, path: &str, format: MigrationFormat) -> Result<String, String> {
    let content = std::fs::read_to_string(path).map_err(|error| {
        format!(
            "{} [{}] schema_source={} engine `{}` failed to read schema file `{}`: {}",
            request.command, request.config_name, request.source, request.engine, path, error
        )
    })?;
    read_up_sql(&content, format, &request.dialect).map_err(|message| {
        format!(
            "{} [{}] migration_format={} schema file `{}`: {}",
            request.command, request.config_name, format, path, message
        )
    })
}

/// The up part of one migration file read as `format`: the whole file for a
/// layout without sections, else the file with everything outside the up
/// section blanked, so line numbers still point into the file.
pub fn read_up_sql(content: &str, format: MigrationFormat, dialect: &SqlDialect) -> Result<String, String> {
    read_up_migration(content, format, dialect).map(|section| section.sql)
}

/// [`read_up_sql`] together with whether the file's own markers (goose
/// `NO TRANSACTION`, dbmate `transaction:false`) ask for it to run outside a
/// transaction.
pub fn read_up_migration(content: &str, format: MigrationFormat, dialect: &SqlDialect) -> Result<UpSection, String> {
    match format.section_format() {
        None => Ok(UpSection {
            sql: without_byte_order_mark(content).into_owned(),
            no_transaction: false,
        }),
        Some(section) => read_up_section(content, section, dialect).map_err(|error| error.message),
    }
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
///
/// Findings the query's `-- @allow` annotations name are dropped, and a malformed or unused
/// `@allow` is reported (see [`scythe_lint::apply_allow_annotations`]). This is the one place
/// per-query findings are collected, so `check`, `lint` and `generate --strict` agree.
pub fn query_rule_violations(
    engine: &LintEngine,
    parsed: &Query,
    analyzed: &AnalyzedQuery,
    catalog: &Catalog,
    dialect: SqlDialect,
) -> Result<Vec<(Violation, Severity)>, ScytheError> {
    let found = unsuppressed_query_rule_violations(engine, parsed, analyzed, catalog, dialect)?;
    Ok(apply_allow_annotations(engine, &parsed.annotations, found))
}

fn unsuppressed_query_rule_violations(
    engine: &LintEngine,
    parsed: &Query,
    analyzed: &AnalyzedQuery,
    catalog: &Catalog,
    dialect: SqlDialect,
) -> Result<Vec<(Violation, Severity)>, ScytheError> {
    let run = |sql: &str, stmt: &sqlparser::ast::Statement| {
        engine.check_query(&LintContext::new(
            sql,
            stmt,
            analyzed,
            catalog,
            &parsed.annotations,
            dialect,
        ))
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

/// Describe where a connection string points -- its host, port, database and
/// user -- for an error message, a log line or a CI console. The connection
/// string itself is never printed: a password can be anywhere in it (the
/// userinfo of a URL, a `?password=` parameter, a `password=` keyword).
///
/// A string that does not parse is described as such; the parser's own message
/// is what `scythe_inspect::postgres::connect` reports for it.
pub fn describe_connection(connection: &str) -> String {
    let Ok(target) = scythe_inspect::postgres::parse_connection(connection) else {
        return "<unparsable connection string>".to_string();
    };
    let config = target.config;
    let hosts: Vec<String> = config.get_hosts().iter().map(host_name).collect();
    let ports: Vec<String> = config.get_ports().iter().map(u16::to_string).collect();
    let parts = [
        ("host", hosts.join(",")),
        ("port", ports.join(",")),
        ("dbname", config.get_dbname().unwrap_or_default().to_string()),
        ("user", config.get_user().unwrap_or_default().to_string()),
    ];
    let described: Vec<String> = parts
        .iter()
        .filter(|(_, value)| !value.is_empty())
        .map(|(key, value)| format!("{key}={value}"))
        .collect();
    if described.is_empty() {
        "<no connection details>".to_string()
    } else {
        described.join(" ")
    }
}

fn host_name(host: &tokio_postgres::config::Host) -> String {
    match host {
        tokio_postgres::config::Host::Tcp(name) => name.clone(),
        #[cfg(unix)]
        tokio_postgres::config::Host::Unix(path) => path.display().to_string(),
    }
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
/// `base_dir` unless `allow_escape` is set: lexically (see
/// [`output_escapes_base`]) or through a symlink (see [`ensure_contained_path`]).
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
    if allow_escape {
        return Ok(joined);
    }
    if output_escapes_base(Path::new(output)) {
        return Err(format!(
            "{label}: output '{output}' escapes the project root '{base}'; scythe refuses to create \
             directories or write files outside the project by default -- pass --allow-output-escape \
             if writing there is deliberate",
            base = base_dir.display(),
        ));
    }
    ensure_contained_path(base_dir, &joined, label, false)?;
    Ok(joined)
}

/// Whether `path`, with every symlink along it resolved, leaves `base_dir` (also resolved).
///
/// Only the longest existing prefix of each path can be resolved, so the part of
/// `path` that does not exist yet is taken as written. A symlink that points at
/// nothing counts as leaving: writing through it would create its target.
pub fn resolves_outside_base(base_dir: &Path, path: &Path) -> bool {
    let base = if base_dir.as_os_str().is_empty() {
        Path::new(".")
    } else {
        base_dir
    };
    match (resolve_through_symlinks(base), resolve_through_symlinks(path)) {
        (Some(base), Some(path)) => !path.starts_with(base),
        _ => true,
    }
}

/// Fail when `path` resolves outside `base_dir` (see [`resolves_outside_base`]),
/// unless `allow_escape` is set.
pub fn ensure_contained_path(base_dir: &Path, path: &Path, label: &str, allow_escape: bool) -> Result<(), String> {
    if allow_escape || !resolves_outside_base(base_dir, path) {
        return Ok(());
    }
    Err(format!(
        "{label}: '{path}' resolves outside the project root '{base}' (through a symlink or a dangling link); scythe \
         refuses to write or delete files outside the project by default -- pass --allow-output-escape if that is \
         deliberate",
        path = path.display(),
        base = base_dir.display(),
    ))
}

// `path` made absolute with the symlinks of its longest existing prefix resolved and the rest,
// which has no file system entry yet, appended as written. `None` when the path runs through a
// dangling symlink.
fn resolve_through_symlinks(path: &Path) -> Option<PathBuf> {
    let mut existing = std::path::absolute(path).ok()?;
    let mut missing: Vec<std::ffi::OsString> = Vec::new();
    loop {
        match existing.canonicalize() {
            Ok(canonical) => {
                return Some(
                    missing
                        .iter()
                        .rev()
                        .fold(canonical, |resolved, name| resolved.join(name)),
                );
            }
            Err(_) if existing.symlink_metadata().is_ok() => return None,
            Err(_) if existing.ends_with("..") => {
                // `name/..` where `name` does not exist: nothing to resolve, so it cancels out.
                existing.pop();
                existing.pop();
            }
            Err(_) => {
                missing.push(existing.file_name()?.to_os_string());
                existing.pop();
            }
        }
    }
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
        paths.extend(
            expand_pattern(pattern, base_dir, label)?
                .iter()
                .map(|path| path.display().to_string()),
        );
    }
    Ok(paths)
}

// Resolve the `schema` patterns of a `[[sql]]` block into the ordered list of
// migration files to read.
//
// The `schema` list is processed in list order. Each pattern is expanded and
// sorted on its own in natural order (see [`natural_path_cmp`]), so
// `2_init.sql` precedes `10_add.sql` and a list such as
// `["schema/external.sql", "migrations/*.sql", "schema/views.sql"]` reads the
// baseline, then the migrations, then the views. For
// [`MigrationFormat::UpDown`] the `*.down.sql` files are dropped, and a down
// file without its `*.up.sql` sibling is an error.
pub(crate) fn resolve_schema_globs(
    patterns: &[String],
    base_dir: &Path,
    label: &str,
    format: MigrationFormat,
) -> Result<Vec<String>, Box<dyn std::error::Error>> {
    let mut paths = Vec::new();
    for pattern in patterns {
        let mut matches = expand_pattern(pattern, base_dir, label)?;
        matches.sort_by(|left, right| natural_path_cmp(left, right));
        let selected = if format == MigrationFormat::UpDown {
            select_up_files(matches, pattern, label)?
        } else {
            matches
        };
        paths.extend(selected.iter().map(|path| path.display().to_string()));
    }
    Ok(paths)
}

// Expand one glob pattern, treating a pattern that matches nothing as a hard
// configuration error.
fn expand_pattern(pattern: &str, base_dir: &Path, label: &str) -> Result<Vec<PathBuf>, Box<dyn std::error::Error>> {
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
    Ok(matches)
}

pub(crate) const DOWN_SUFFIX: &str = ".down.sql";
pub(crate) const UP_SUFFIX: &str = ".up.sql";

// Drop the `*.down.sql` files of an up/down migration set, checking that each
// has its `*.up.sql` sibling. Files with neither suffix are not migrations of
// the pair layout and pass through.
fn select_up_files(
    matches: Vec<PathBuf>,
    pattern: &str,
    label: &str,
) -> Result<Vec<PathBuf>, Box<dyn std::error::Error>> {
    let mut up_files = Vec::new();
    let mut up_stems = HashMap::new();
    for path in matches {
        let file_name = path.file_name().map(|name| name.to_string_lossy().into_owned());
        let Some(stem) = file_name
            .as_deref()
            .and_then(|name| strip_suffix_ignore_case(name, DOWN_SUFFIX))
        else {
            up_files.push(path);
            continue;
        };
        if !has_up_sibling(&path, stem, &mut up_stems)? {
            return Err(format!(
                "{label} migration `{}` has no matching `{stem}{UP_SUFFIX}` file",
                path.display()
            )
            .into());
        }
    }
    if up_files.is_empty() {
        return Err(
            format!("{label} pattern '{pattern}' matched only `*{DOWN_SUFFIX}` files, no up migrations").into(),
        );
    }
    Ok(up_files)
}

// `name` without `suffix`, compared ignoring ASCII case.
pub(crate) fn strip_suffix_ignore_case<'a>(name: &'a str, suffix: &str) -> Option<&'a str> {
    let split = name.len().checked_sub(suffix.len())?;
    let (stem, tail) = (name.get(..split)?, name.get(split..)?);
    tail.eq_ignore_ascii_case(suffix).then_some(stem)
}

// Whether the directory of `down` holds `<stem>.up.sql`: the stem matches
// exactly, the suffix in any letter case. `up_stems` caches the stems found
// per directory, so each directory is read once.
fn has_up_sibling(
    down: &Path,
    stem: &str,
    up_stems: &mut HashMap<PathBuf, HashSet<String>>,
) -> Result<bool, Box<dyn std::error::Error>> {
    let directory = down.parent().unwrap_or_else(|| Path::new(".")).to_path_buf();
    if !up_stems.contains_key(&directory) {
        let stems = up_stems_in(&directory)?;
        up_stems.insert(directory.clone(), stems);
    }
    Ok(up_stems[&directory].contains(stem))
}

// The stems of the `*.up.sql` files in `directory`.
fn up_stems_in(directory: &Path) -> Result<HashSet<String>, Box<dyn std::error::Error>> {
    let read_error = |error: std::io::Error| format!("failed to read directory '{}': {error}", directory.display());
    let mut stems = HashSet::new();
    for entry in std::fs::read_dir(directory).map_err(read_error)? {
        let entry = entry.map_err(read_error)?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if let Some(stem) = strip_suffix_ignore_case(&name, UP_SUFFIX)
            && entry.path().is_file()
        {
            stems.insert(stem.to_string());
        }
    }
    Ok(stems)
}

// Order two paths component by component, so that within a component runs of
// digits compare by numeric value and everything else compares bytewise:
// `2_init.sql` before `10_add.sql`, and `20240102_b.sql` before
// `20240101120000_a.sql`. Components are the platform's own (`\` separates
// them on Windows only). Components that compare equal that way (`01_a.sql`
// and `1_a.sql`) fall back to plain string order, which keeps the order total
// and deterministic.
fn natural_path_cmp(left: &Path, right: &Path) -> Ordering {
    let name = |component: Component<'_>| component.as_os_str().to_string_lossy().into_owned();
    let mut right_components = right.components();
    for left_component in left.components() {
        let Some(right_component) = right_components.next() else {
            return Ordering::Greater;
        };
        match natural_cmp(&name(left_component), &name(right_component)) {
            Ordering::Equal => {}
            other => return other,
        }
    }
    if right_components.next().is_some() {
        return Ordering::Less;
    }
    left.cmp(right)
}

fn natural_cmp(left: &str, right: &str) -> Ordering {
    let (mut rest_left, mut rest_right) = (left.as_bytes(), right.as_bytes());
    loop {
        match (rest_left.first(), rest_right.first()) {
            (None, None) => return left.cmp(right),
            (None, Some(_)) => return Ordering::Less,
            (Some(_), None) => return Ordering::Greater,
            (Some(a), Some(b)) if a.is_ascii_digit() && b.is_ascii_digit() => {
                let (digits_left, after_left) = split_digit_run(rest_left);
                let (digits_right, after_right) = split_digit_run(rest_right);
                match compare_digit_runs(digits_left, digits_right) {
                    Ordering::Equal => (rest_left, rest_right) = (after_left, after_right),
                    other => return other,
                }
            }
            (Some(a), Some(b)) if a != b => return a.cmp(b),
            (Some(_), Some(_)) => (rest_left, rest_right) = (&rest_left[1..], &rest_right[1..]),
        }
    }
}

fn split_digit_run(bytes: &[u8]) -> (&[u8], &[u8]) {
    bytes.split_at(bytes.iter().take_while(|byte| byte.is_ascii_digit()).count())
}

fn compare_digit_runs(left: &[u8], right: &[u8]) -> Ordering {
    let (left, right) = (strip_leading_zeros(left), strip_leading_zeros(right));
    left.len().cmp(&right.len()).then_with(|| left.cmp(right))
}

fn strip_leading_zeros(digits: &[u8]) -> &[u8] {
    &digits[digits.iter().take_while(|byte| **byte == b'0').count()..]
}

/// Effective severity of `SC-PARSE01` (query fails to parse),
/// `SC-PARSE02` (query fails to analyze) and `SC-PARSE04` (audit kept a
/// maintenance statement as text), resolved once from
/// [`scythe_lint::parse_registry`] after applying `scythe.toml`'s `[lint]`
/// table.
///
/// These findings are produced outside the `LintRule::check_*` path -- a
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
    /// `SC-PARSE04`: a maintenance statement `scythe audit` kept as text.
    pub unanalysed: scythe_lint::types::Severity,
}

impl ParseSeverities {
    /// Resolve the parse severities against `registry`.
    pub fn from_registry(registry: &scythe_lint::RuleRegistry) -> Self {
        use scythe_lint::rules::parse;

        Self {
            unparseable: registry.effective_severity(&parse::UnparseableQuery),
            unanalyzable: registry.effective_severity(&parse::UnanalyzableQuery),
            unanalysed: registry.effective_severity(&parse::UnanalysedStatement),
        }
    }
}

/// Report the `[lint.rules]` ids of the config at `config_path` that name no rule on stderr, one
/// warning line each, prefixed `scythe <command>: warning:`. With `strict` they are an error
/// instead, so a mistyped id cannot leave a rule on without anyone noticing.
///
/// User-defined rule ids (`[[audit.rule]]` and the files of `[audit] extra_rules`) count as known,
/// whatever the command. An `extra_rules` file that does not load is named beside the unknown ids,
/// since its own ids are then among them. A missing or unparseable config reports nothing: the
/// command reports that itself.
pub(crate) fn report_unknown_lint_rule_ids(command: &str, config_path: &str, strict: bool) -> Result<(), String> {
    let Ok(text) = std::fs::read_to_string(config_path) else {
        return Ok(());
    };
    let Ok(parsed) = toml::from_str::<toml::Value>(&text) else {
        return Ok(());
    };
    let Some(Ok(lint)) = parsed
        .get("lint")
        .map(|lint| lint.clone().try_into::<scythe_lint::types::LintConfig>())
    else {
        return Ok(());
    };
    let (user_ids, load_errors) = user_rule_ids(&parsed, config_path);
    let unknown = scythe_lint::unknown_rule_ids(&lint, &user_ids);
    if unknown.is_empty() {
        return Ok(());
    }
    if strict {
        let lines: Vec<String> = unknown
            .iter()
            .map(|u| format!("  {u}"))
            .chain(
                load_errors
                    .iter()
                    .map(|error| format!("  [audit] extra_rules did not load: {error}")),
            )
            .collect();
        return Err(format!(
            "--strict: nothing was written; unknown id(s) in [lint.rules]:\n{}",
            lines.join("\n")
        ));
    }
    for entry in &unknown {
        eprintln!("scythe {command}: warning: [lint.rules] {entry}");
    }
    for error in &load_errors {
        eprintln!("scythe {command}: warning: [audit] extra_rules did not load: {error}");
    }
    Ok(())
}

/// Ids of the user-defined audit rules in `parsed` (`[[audit.rule]]` and the files of
/// `[audit] extra_rules`), and the load errors of those files. An id `scythe audit` would reject
/// ([`scythe_lint::RuleSpec::validate_user_rule`]) is left out.
fn user_rule_ids(parsed: &toml::Value, config_path: &str) -> (Vec<String>, Vec<String>) {
    let Some(audit) = parsed.get("audit") else {
        return Default::default();
    };
    // An inline table that is not a whole rule is `scythe audit`'s error to report.
    let mut specs: Vec<scythe_lint::RuleSpec> = audit
        .get("rule")
        .and_then(|rules| rules.as_array())
        .into_iter()
        .flatten()
        .filter_map(|rule| rule.clone().try_into().ok())
        .collect();
    let mut load_errors = Vec::new();
    let base_dir = config_dir(config_path);
    for rel_path in audit
        .get("extra_rules")
        .and_then(|extra| extra.as_array())
        .into_iter()
        .flatten()
        .filter_map(|path| path.as_str())
    {
        match scythe_lint::load_rules_from_file(&base_dir.join(rel_path)) {
            Ok(loaded) => specs.extend(loaded),
            Err(error) => load_errors.push(error.to_string()),
        }
    }
    let ids = specs
        .into_iter()
        .filter(|spec| spec.validate_user_rule().is_ok())
        .map(|spec| spec.id)
        .collect();
    (ids, load_errors)
}

/// `ignore` plus scythe's own migration history table, which `scythe migrate`
/// creates in the database and no DDL file declares; `check` and `snapshot` both leave it out. Only
/// the default table name is known here: `--table` is a flag of `migrate`, not part of the config, so
/// a differently named history table needs an `ignore_objects` glob.
pub(crate) fn ignoring_migration_history(ignore: &scythe_inspect::IgnoreObjects) -> scythe_inspect::IgnoreObjects {
    let history = scythe_inspect::IgnoreObjects::new(&[super::migrate_run::DEFAULT_TABLE])
        .expect("the default history table name is a valid glob");
    ignore.clone().merged(history)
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
            external_files: &[],
            source: SchemaSource::default(),
            migration_format: MigrationFormat::Plain,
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
                external_files: &[],
                source: SchemaSource::Execute,
                migration_format: MigrationFormat::Plain,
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
            external_files: &[],
            source: SchemaSource::Execute,
            migration_format: MigrationFormat::Plain,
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

    #[test]
    fn natural_order_compares_digit_runs_numerically() {
        let cases = [
            ("m/2_init.sql", "m/10_add.sql", Ordering::Less),
            ("m/10_add.sql", "m/2_init.sql", Ordering::Greater),
            ("m/20240102_b.sql", "m/20240101120000_a.sql", Ordering::Less),
            ("m/1_a.sql", "m/1_b.sql", Ordering::Less),
            ("m/a2.sql", "m/a10.sql", Ordering::Less),
            ("m/v1.9/x.sql", "m/v1.10/x.sql", Ordering::Less),
            ("m/001_a.sql", "m/2_a.sql", Ordering::Less),
            ("m/01_a.sql", "m/1_a.sql", Ordering::Less),
            ("m/1_a.sql", "m/01_a.sql", Ordering::Greater),
            ("m/a.sql", "m/a.sql", Ordering::Equal),
            ("m/a", "m/a.sql", Ordering::Less),
            ("m/B.sql", "m/a.sql", Ordering::Less),
            ("m/10_a.sql", "m/2/a.sql", Ordering::Greater),
            ("m/2/z.sql", "m/10_a.sql", Ordering::Less),
            ("m", "m/a.sql", Ordering::Less),
            ("m/a.sql", "m", Ordering::Greater),
            ("m/a.sql", "m//a.sql", Ordering::Equal),
        ];
        for (left, right, expected) in cases {
            assert_eq!(
                natural_path_cmp(Path::new(left), Path::new(right)),
                expected,
                "{left} vs {right}"
            );
        }
    }

    #[cfg(windows)]
    #[test]
    fn natural_order_treats_windows_separators_like_slashes() {
        assert_eq!(
            natural_path_cmp(Path::new("m\\2_a.sql"), Path::new("m/10_a.sql")),
            Ordering::Less
        );
        assert_eq!(
            natural_path_cmp(Path::new("m\\a.sql"), Path::new("m/a.sql")),
            Ordering::Equal
        );
    }

    #[cfg(not(windows))]
    #[test]
    fn natural_order_keeps_a_backslash_as_part_of_the_file_name_off_windows() {
        assert_eq!(
            natural_path_cmp(Path::new("m\\a.sql"), Path::new("m/a.sql")),
            Ordering::Greater
        );
    }

    fn write_files(directory: &Path, names: &[&str]) {
        for name in names {
            let path = directory.join(name);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, "SELECT 1;").unwrap();
        }
    }

    fn relative_names(paths: &[String], directory: &Path) -> Vec<String> {
        paths
            .iter()
            .map(|path| {
                Path::new(path)
                    .strip_prefix(directory)
                    .unwrap()
                    .to_string_lossy()
                    .replace('\\', "/")
            })
            .collect()
    }

    #[test]
    fn schema_globs_sort_each_pattern_naturally_and_keep_list_order() {
        let directory = tempfile::tempdir().unwrap();
        write_files(
            directory.path(),
            &[
                "migrations/10_add.sql",
                "migrations/2_init.sql",
                "migrations/1_base.sql",
                "schema/external.sql",
                "schema/views.sql",
            ],
        );
        let patterns = vec![
            "schema/external.sql".to_string(),
            "migrations/*.sql".to_string(),
            "schema/views.sql".to_string(),
        ];

        let resolved =
            resolve_schema_globs(&patterns, directory.path(), "[main] schema", MigrationFormat::Plain).unwrap();

        assert_eq!(
            relative_names(&resolved, directory.path()),
            vec![
                "schema/external.sql",
                "migrations/1_base.sql",
                "migrations/2_init.sql",
                "migrations/10_add.sql",
                "schema/views.sql",
            ]
        );
    }

    #[test]
    fn schema_globs_report_a_pattern_that_matches_nothing() {
        let directory = tempfile::tempdir().unwrap();
        let patterns = vec!["migrations/*.sql".to_string()];

        let error = resolve_schema_globs(&patterns, directory.path(), "[main] schema", MigrationFormat::Plain)
            .unwrap_err()
            .to_string();

        assert!(
            error.contains("[main] schema pattern 'migrations/*.sql' matched no files"),
            "{error}"
        );
    }

    #[test]
    fn updown_schema_globs_read_only_the_up_files() {
        let directory = tempfile::tempdir().unwrap();
        write_files(
            directory.path(),
            &[
                "migrations/2_init.up.sql",
                "migrations/2_init.down.sql",
                "migrations/10_add.up.sql",
                "migrations/10_add.down.sql",
            ],
        );
        let patterns = vec!["migrations/*.sql".to_string()];

        let resolved =
            resolve_schema_globs(&patterns, directory.path(), "[main] schema", MigrationFormat::UpDown).unwrap();

        assert_eq!(
            relative_names(&resolved, directory.path()),
            vec!["migrations/2_init.up.sql", "migrations/10_add.up.sql"]
        );
    }

    #[test]
    fn updown_schema_globs_match_the_suffixes_ignoring_case() {
        let directory = tempfile::tempdir().unwrap();
        write_files(
            directory.path(),
            &[
                "migrations/1_a.up.sql",
                "migrations/1_a.DOWN.SQL",
                "migrations/2_b.UP.SQL",
                "migrations/2_b.down.sql",
            ],
        );
        let patterns = vec!["migrations/*".to_string()];

        let resolved =
            resolve_schema_globs(&patterns, directory.path(), "[main] schema", MigrationFormat::UpDown).unwrap();

        assert_eq!(
            relative_names(&resolved, directory.path()),
            vec!["migrations/1_a.up.sql", "migrations/2_b.UP.SQL"]
        );
    }

    #[test]
    fn updown_schema_globs_reject_an_uppercase_down_file_without_its_up_file() {
        let directory = tempfile::tempdir().unwrap();
        write_files(directory.path(), &["migrations/1_a.up.sql", "migrations/2_b.DOWN.SQL"]);
        let patterns = vec!["migrations/*".to_string()];

        let error = resolve_schema_globs(&patterns, directory.path(), "[main] schema", MigrationFormat::UpDown)
            .unwrap_err()
            .to_string();

        assert!(error.contains("has no matching `2_b.up.sql` file"), "{error}");
    }

    #[test]
    fn updown_schema_globs_compare_the_stem_exactly_when_looking_for_the_up_file() {
        let directory = tempfile::tempdir().unwrap();
        write_files(directory.path(), &["migrations/1_A.up.sql", "migrations/1_a.down.sql"]);
        let patterns = vec!["migrations/*".to_string()];

        let error = resolve_schema_globs(&patterns, directory.path(), "[main] schema", MigrationFormat::UpDown)
            .unwrap_err()
            .to_string();

        assert!(error.contains("has no matching `1_a.up.sql` file"), "{error}");
    }

    #[test]
    fn updown_schema_globs_reject_a_down_file_without_its_up_file() {
        let directory = tempfile::tempdir().unwrap();
        write_files(directory.path(), &["migrations/1_a.up.sql", "migrations/2_b.down.sql"]);
        let patterns = vec!["migrations/*.sql".to_string()];

        let error = resolve_schema_globs(&patterns, directory.path(), "[main] schema", MigrationFormat::UpDown)
            .unwrap_err()
            .to_string();

        assert!(error.contains("has no matching `2_b.up.sql` file"), "{error}");
    }

    #[test]
    fn updown_schema_globs_reject_a_pattern_that_matches_only_down_files() {
        let directory = tempfile::tempdir().unwrap();
        write_files(directory.path(), &["migrations/1_a.up.sql", "migrations/1_a.down.sql"]);
        let patterns = vec!["migrations/*.down.sql".to_string()];

        let error = resolve_schema_globs(&patterns, directory.path(), "[main] schema", MigrationFormat::UpDown)
            .unwrap_err()
            .to_string();

        assert!(error.contains("matched only `*.down.sql` files"), "{error}");
    }

    #[test]
    fn migration_format_parses_every_documented_value_and_rejects_others() {
        #[derive(Debug, Deserialize)]
        struct FormatConfig {
            #[serde(default)]
            migration_format: MigrationFormat,
        }

        let cases = [
            ("", MigrationFormat::Plain),
            ("migration_format = \"plain\"", MigrationFormat::Plain),
            ("migration_format = \"dbmate\"", MigrationFormat::Dbmate),
            ("migration_format = \"goose\"", MigrationFormat::Goose),
            ("migration_format = \"node-pg-migrate\"", MigrationFormat::NodePgMigrate),
            ("migration_format = \"updown\"", MigrationFormat::UpDown),
        ];
        for (input, expected) in cases {
            let parsed: FormatConfig = toml::from_str(input).unwrap();
            assert_eq!(parsed.migration_format, expected, "{input}");
        }
        assert!(toml::from_str::<FormatConfig>("migration_format = \"flyway\"").is_err());
    }

    fn spaces(count: usize) -> String {
        " ".repeat(count)
    }

    fn block<'a>(
        directory: &'a Path,
        patterns: &'a [String],
        source: SchemaSource,
        format: MigrationFormat,
    ) -> SchemaBlock<'a> {
        SchemaBlock {
            command: "check",
            config_name: "main",
            engine: "postgresql",
            dialect: SqlDialect::PostgreSQL,
            patterns,
            external_patterns: &[],
            base_dir: directory,
            source,
            migration_format: format,
        }
    }

    #[test]
    fn single_file_formats_load_only_the_up_section_and_keep_every_line_in_place() {
        let directory = tempfile::tempdir().unwrap();
        let dbmate = directory.path().join("1_users.sql");
        let goose = directory.path().join("2_orders.sql");
        std::fs::write(
            &dbmate,
            "-- migrate:up\nCREATE TABLE users (id integer NOT NULL);\n-- migrate:down\nDROP TABLE users;\n",
        )
        .unwrap();
        std::fs::write(
            &goose,
            "-- +goose Up\nCREATE TABLE orders (id integer NOT NULL);\n-- +goose Down\nDROP TABLE orders;\n",
        )
        .unwrap();

        let cases = [
            (
                MigrationFormat::Dbmate,
                &dbmate,
                "users",
                format!(
                    "{}\nCREATE TABLE users (id integer NOT NULL);\n{}\n{}\n",
                    spaces(13),
                    spaces(15),
                    spaces(17)
                ),
            ),
            (
                MigrationFormat::Goose,
                &goose,
                "orders",
                format!(
                    "{}\nCREATE TABLE orders (id integer NOT NULL);\n{}\n{}\n",
                    spaces(12),
                    spaces(14),
                    spaces(18)
                ),
            ),
        ];
        for (format, file, table, expected) in cases {
            let schema_files = vec![file.display().to_string()];
            let loaded = load_catalog(CatalogLoadRequest {
                command: "generate",
                config_name: "main",
                engine: "postgresql",
                dialect: SqlDialect::PostgreSQL,
                schema_files: &schema_files,
                external_files: &[],
                source: SchemaSource::Parse,
                migration_format: format,
            })
            .unwrap();

            assert_eq!(loaded.schema_contents, vec![expected], "{format}");
            assert!(loaded.catalog.get_table(table).is_some(), "{format}");
        }
    }

    #[test]
    fn an_explicit_format_treats_the_markers_of_the_other_tool_as_comments() {
        let directory = tempfile::tempdir().unwrap();
        let schema_path = directory.path().join("1_init.sql");
        std::fs::write(
            &schema_path,
            "-- +goose Up\nCREATE TABLE users (id integer NOT NULL);\n-- migrate:down\n\
             CREATE TABLE orders (id integer NOT NULL);\n",
        )
        .unwrap();
        let patterns = vec!["1_init.sql".to_string()];

        let goose = resolve_and_load_schema(&block(
            directory.path(),
            &patterns,
            SchemaSource::Parse,
            MigrationFormat::Goose,
        ))
        .unwrap()
        .loaded
        .catalog;
        let plain = resolve_and_load_schema(&block(
            directory.path(),
            &patterns,
            SchemaSource::Parse,
            MigrationFormat::Plain,
        ))
        .unwrap()
        .loaded
        .catalog;

        assert!(goose.get_table("users").is_some() && goose.get_table("orders").is_some());
        assert!(plain.get_table("users").is_some() && plain.get_table("orders").is_none());
    }

    #[test]
    fn resolve_and_load_schema_orders_the_files_and_reads_them_by_format() {
        let directory = tempfile::tempdir().unwrap();
        for (name, up) in [
            ("10_orders.sql", "ALTER TABLE users ADD COLUMN age integer;"),
            ("2_users.sql", "CREATE TABLE users (id integer NOT NULL);"),
        ] {
            let body = format!("-- migrate:up\n{up}\n-- migrate:down\nDROP TABLE users;\n");
            std::fs::write(directory.path().join(name), body).unwrap();
        }
        let patterns = vec!["*.sql".to_string()];

        let resolved = resolve_and_load_schema(&block(
            directory.path(),
            &patterns,
            SchemaSource::Parse,
            MigrationFormat::Dbmate,
        ))
        .unwrap();

        assert_eq!(
            relative_names(&resolved.files, directory.path()),
            vec!["2_users.sql", "10_orders.sql"]
        );
        let users = resolved
            .loaded
            .catalog
            .get_table("users")
            .expect("users survives its down sections");
        assert!(users.columns.iter().any(|column| column.name == "age"));
    }

    #[test]
    fn resolve_and_load_schema_reads_only_the_up_files_of_updown_migrations() {
        let directory = tempfile::tempdir().unwrap();
        for (name, body) in [
            ("1_users.up.sql", "CREATE TABLE users (id integer NOT NULL);\n"),
            ("1_users.down.sql", "DROP TABLE users;\n"),
        ] {
            std::fs::write(directory.path().join(name), body).unwrap();
        }
        let patterns = vec!["*.sql".to_string()];

        let resolved = resolve_and_load_schema(&block(
            directory.path(),
            &patterns,
            SchemaSource::Parse,
            MigrationFormat::UpDown,
        ))
        .unwrap();

        assert_eq!(
            relative_names(&resolved.files, directory.path()),
            vec!["1_users.up.sql"]
        );
        assert!(resolved.loaded.catalog.get_table("users").is_some());
    }

    #[test]
    fn resolve_and_load_schema_blanks_the_byte_order_mark_of_an_up_file() {
        let directory = tempfile::tempdir().unwrap();
        let body = "\u{FEFF}CREATE TABLE users (id integer NOT NULL);\n";
        std::fs::write(directory.path().join("1_users.up.sql"), body).unwrap();
        let patterns = vec!["*.up.sql".to_string()];

        let resolved = resolve_and_load_schema(&block(
            directory.path(),
            &patterns,
            SchemaSource::Parse,
            MigrationFormat::UpDown,
        ))
        .unwrap();

        assert!(resolved.loaded.catalog.get_table("users").is_some());
        assert_eq!(
            resolved.loaded.schema_contents,
            vec!["   CREATE TABLE users (id integer NOT NULL);\n".to_string()]
        );
    }

    #[test]
    fn resolve_and_load_schema_reads_the_up_section_of_a_node_pg_migrate_file() {
        let directory = tempfile::tempdir().unwrap();
        std::fs::write(
            directory.path().join("1_users.sql"),
            "-- Up Migration\nCREATE TABLE users (id integer NOT NULL);\n-- Down Migration\nDROP TABLE users;\n",
        )
        .unwrap();
        let patterns = vec!["*.sql".to_string()];

        let resolved = resolve_and_load_schema(&block(
            directory.path(),
            &patterns,
            SchemaSource::Parse,
            MigrationFormat::NodePgMigrate,
        ))
        .unwrap();

        assert!(resolved.loaded.catalog.get_table("users").is_some());
    }

    #[test]
    fn external_files_join_the_catalog_but_not_the_migration_list() {
        let directory = tempfile::tempdir().unwrap();
        std::fs::write(
            directory.path().join("1_orders.sql"),
            "CREATE TABLE orders (id integer NOT NULL, job_id integer REFERENCES job_queue (id));\n",
        )
        .unwrap();
        std::fs::write(
            directory.path().join("external.sql"),
            "CREATE TABLE job_queue (id integer PRIMARY KEY);\n",
        )
        .unwrap();
        let patterns = vec!["1_*.sql".to_string()];
        let external = vec!["external.sql".to_string()];

        let resolved = resolve_and_load_schema(&SchemaBlock {
            external_patterns: &external,
            ..block(directory.path(), &patterns, SchemaSource::Parse, MigrationFormat::Plain)
        })
        .unwrap();

        assert_eq!(relative_names(&resolved.files, directory.path()), vec!["1_orders.sql"]);
        assert_eq!(resolved.loaded.schema_contents.len(), 1);
        assert!(resolved.loaded.catalog.get_table("job_queue").is_some());
        assert!(resolved.loaded.catalog.get_table("orders").is_some());
    }

    #[test]
    fn external_files_are_read_as_plain_sql_whatever_the_migration_format() {
        let directory = tempfile::tempdir().unwrap();
        std::fs::write(
            directory.path().join("1_users.sql"),
            "-- migrate:up\nCREATE TABLE users (id integer NOT NULL);\n-- migrate:down\nDROP TABLE users;\n",
        )
        .unwrap();
        std::fs::write(
            directory.path().join("external.sql"),
            "CREATE TABLE job_queue (id integer PRIMARY KEY);\n",
        )
        .unwrap();
        let patterns = vec!["1_*.sql".to_string()];
        let external = vec!["external.sql".to_string()];

        let resolved = resolve_and_load_schema(&SchemaBlock {
            external_patterns: &external,
            ..block(
                directory.path(),
                &patterns,
                SchemaSource::Parse,
                MigrationFormat::Dbmate,
            )
        })
        .unwrap();

        assert!(resolved.loaded.catalog.get_table("job_queue").is_some());
        assert!(resolved.loaded.catalog.get_table("users").is_some());
    }

    #[test]
    fn an_external_file_stops_at_its_down_marker_under_a_section_format() {
        let directory = tempfile::tempdir().unwrap();
        std::fs::write(
            directory.path().join("1_users.sql"),
            "-- migrate:up\nCREATE TABLE users (id integer NOT NULL);\n-- migrate:down\nDROP TABLE users;\n",
        )
        .unwrap();
        std::fs::write(
            directory.path().join("external.sql"),
            "CREATE TABLE job_queue (id integer PRIMARY KEY);\n-- migrate:down\nDROP TABLE job_queue;\n",
        )
        .unwrap();
        let patterns = vec!["1_*.sql".to_string()];
        let external = vec!["external.sql".to_string()];

        let resolved = resolve_and_load_schema(&SchemaBlock {
            external_patterns: &external,
            ..block(
                directory.path(),
                &patterns,
                SchemaSource::Parse,
                MigrationFormat::Dbmate,
            )
        })
        .unwrap();

        assert!(resolved.loaded.catalog.get_table("job_queue").is_some());
    }

    #[test]
    fn a_file_matched_by_schema_and_schema_external_is_rejected() {
        let directory = tempfile::tempdir().unwrap();
        std::fs::write(
            directory.path().join("1_users.sql"),
            "CREATE TABLE users (id integer);\n",
        )
        .unwrap();
        let patterns = vec!["*.sql".to_string()];
        let external = vec!["./1_users.sql".to_string()];

        let error = resolve_and_load_schema(&SchemaBlock {
            external_patterns: &external,
            ..block(directory.path(), &patterns, SchemaSource::Parse, MigrationFormat::Plain)
        })
        .err()
        .unwrap()
        .to_string();

        assert!(error.starts_with("check [main] file `"), "{error}");
        assert!(
            error.ends_with(
                "matches both `schema` and `schema_external`; a type-only file must not also be a migration"
            ),
            "{error}"
        );
    }

    #[test]
    fn updown_format_can_be_combined_with_execute_source() {
        let directory = tempfile::tempdir().unwrap();
        std::fs::write(
            directory.path().join("1_users.up.sql"),
            "CREATE TABLE users (id INTEGER NOT NULL);\n",
        )
        .unwrap();
        std::fs::write(directory.path().join("1_users.down.sql"), "DROP TABLE users;\n").unwrap();
        let patterns = vec!["*.sql".to_string()];

        let resolved = resolve_and_load_schema(&SchemaBlock {
            engine: "sqlite",
            dialect: SqlDialect::SQLite,
            ..block(
                directory.path(),
                &patterns,
                SchemaSource::Execute,
                MigrationFormat::UpDown,
            )
        })
        .unwrap();

        assert_eq!(
            relative_names(&resolved.files, directory.path()),
            vec!["1_users.up.sql"]
        );
        assert!(resolved.loaded.catalog.get_table("users").is_some());
    }

    #[test]
    fn single_file_format_cannot_be_combined_with_execute_source_for_node_pg_migrate() {
        let directory = tempfile::tempdir().unwrap();
        let schema_path = directory.path().join("1_users.sql");
        std::fs::write(&schema_path, "-- Up Migration\nCREATE TABLE users (id INTEGER);\n").unwrap();
        let schema_files = vec![schema_path.display().to_string()];

        let error = load_catalog(CatalogLoadRequest {
            command: "generate",
            config_name: "main",
            engine: "sqlite",
            dialect: SqlDialect::SQLite,
            schema_files: &schema_files,
            external_files: &[],
            source: SchemaSource::Execute,
            migration_format: MigrationFormat::NodePgMigrate,
        })
        .err()
        .expect("execute source with node-pg-migrate must fail")
        .to_string();

        assert!(
            error.contains("migration_format=node-pg-migrate cannot be combined with schema_source=execute"),
            "{error}"
        );
    }

    #[test]
    fn migration_format_displays_its_config_spelling() {
        let cases = [
            (MigrationFormat::Plain, "plain"),
            (MigrationFormat::Dbmate, "dbmate"),
            (MigrationFormat::Goose, "goose"),
            (MigrationFormat::NodePgMigrate, "node-pg-migrate"),
            (MigrationFormat::UpDown, "updown"),
        ];
        for (format, expected) in cases {
            assert_eq!(format.to_string(), expected);
        }
    }

    #[test]
    fn single_file_format_rejects_a_file_without_its_up_marker() {
        let directory = tempfile::tempdir().unwrap();
        let schema_path = directory.path().join("1_users.sql");
        std::fs::write(&schema_path, "CREATE TABLE users (id integer NOT NULL);\n").unwrap();
        let schema_files = vec![schema_path.display().to_string()];

        let error = load_catalog(CatalogLoadRequest {
            command: "check",
            config_name: "main",
            engine: "postgresql",
            dialect: SqlDialect::PostgreSQL,
            schema_files: &schema_files,
            external_files: &[],
            source: SchemaSource::Parse,
            migration_format: MigrationFormat::Dbmate,
        })
        .err()
        .expect("a dbmate file without an up marker must fail")
        .to_string();

        assert!(error.contains("check [main] migration_format=dbmate"), "{error}");
        assert!(error.contains(&schema_path.display().to_string()), "{error}");
        assert!(error.contains("no `-- migrate:up` marker"), "{error}");
    }

    #[test]
    fn single_file_format_cannot_be_combined_with_execute_source() {
        let directory = tempfile::tempdir().unwrap();
        let schema_path = directory.path().join("1_users.sql");
        std::fs::write(&schema_path, "-- +goose Up\nCREATE TABLE users (id INTEGER);\n").unwrap();
        let schema_files = vec![schema_path.display().to_string()];

        let error = load_catalog(CatalogLoadRequest {
            command: "generate",
            config_name: "main",
            engine: "sqlite",
            dialect: SqlDialect::SQLite,
            schema_files: &schema_files,
            external_files: &[],
            source: SchemaSource::Execute,
            migration_format: MigrationFormat::Goose,
        })
        .err()
        .expect("execute source with goose must fail")
        .to_string();

        assert!(
            error.contains("migration_format=goose cannot be combined with schema_source=execute"),
            "{error}"
        );
    }

    /// Unconfigured, `ParseSeverities` must reflect `parse_registry`'s own
    /// defaults (`Error`, `Error` and `Warn`) rather than a second, hand-written copy of
    /// them -- a change to either rule's `default_severity()` must show up
    /// here automatically.
    #[test]
    fn parse_severities_default_to_the_registry_defaults() {
        let severities = ParseSeverities::from_registry(&scythe_lint::parse_registry());
        assert_eq!(severities.unparseable, scythe_lint::types::Severity::Error);
        assert_eq!(severities.unanalyzable, scythe_lint::types::Severity::Error);
        assert_eq!(severities.unanalysed, scythe_lint::types::Severity::Warn);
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
        config
            .rules
            .insert("SC-PARSE04".to_string(), scythe_lint::types::Severity::Error);
        registry.apply_config(&config);

        let severities = ParseSeverities::from_registry(&registry);
        assert_eq!(severities.unparseable, scythe_lint::types::Severity::Warn);
        assert_eq!(severities.unanalyzable, scythe_lint::types::Severity::Off);
        assert_eq!(severities.unanalysed, scythe_lint::types::Severity::Error);
    }

    #[test]
    fn describe_connection_names_the_target_of_each_connection_form_without_the_password() {
        let cases = [
            (
                "postgres://scythe:hunter2@localhost:5432/mydb?sslmode=disable",
                "host=localhost port=5432 dbname=mydb user=scythe",
            ),
            (
                "host=localhost port=5432 dbname=mydb user=scythe password=hunter2",
                "host=localhost port=5432 dbname=mydb user=scythe",
            ),
            (
                "postgres://scythe@127.0.0.1:1/shop?password=hunter2",
                "host=127.0.0.1 port=1 dbname=shop user=scythe",
            ),
            ("postgres://localhost/mydb", "host=localhost port=5432 dbname=mydb"),
            (
                "postgres://scythe:hunter2@db.example.com/shop?sslmode=verify-full&sslrootcert=%2Fetc%2Fca.pem",
                "host=db.example.com port=5432 dbname=shop user=scythe",
            ),
            (
                "host=db.example.com dbname=shop user=scythe password='hunter2 x' sslmode=verify-ca sslrootcert=/etc/ca.pem",
                "host=db.example.com dbname=shop user=scythe",
            ),
        ];
        for (connection, expected) in cases {
            let described = describe_connection(connection);

            assert_eq!(described, expected, "{connection}");
            assert!(!described.contains("hunter2"), "{connection}");
        }
    }

    #[test]
    fn describe_connection_does_not_echo_a_string_it_cannot_parse() {
        assert_eq!(
            describe_connection("not a url at all"),
            "<unparsable connection string>"
        );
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

    #[cfg(unix)]
    mod symlink_containment {
        use std::os::unix::fs::symlink;

        use super::super::*;

        // A project directory and a sibling directory outside it.
        fn project_and_outside() -> (tempfile::TempDir, PathBuf, PathBuf) {
            let root = tempfile::tempdir().unwrap();
            let project = root.path().join("project");
            let outside = root.path().join("outside");
            std::fs::create_dir(&project).unwrap();
            std::fs::create_dir(&outside).unwrap();
            (root, project, outside)
        }

        #[test]
        fn resolve_contained_output_rejects_a_symlinked_output_directory() {
            let (_root, project, outside) = project_and_outside();
            symlink(&outside, project.join("gen")).unwrap();

            let err = resolve_contained_output(&project, "gen", "typescript-pg", false).unwrap_err();

            assert!(err.contains("typescript-pg"), "{err}");
            assert!(err.contains("resolves outside the project root"), "{err}");
            assert!(err.contains("--allow-output-escape"), "{err}");
        }

        #[test]
        fn resolve_contained_output_rejects_a_not_yet_created_directory_below_a_symlink() {
            let (_root, project, outside) = project_and_outside();
            symlink(&outside, project.join("gen")).unwrap();

            assert!(resolve_contained_output(&project, "gen/new/deeper", "rust-sqlx", false).is_err());
        }

        #[test]
        fn resolve_contained_output_allows_a_symlink_that_stays_inside_the_project() {
            let (_root, project, _outside) = project_and_outside();
            std::fs::create_dir(project.join("real")).unwrap();
            symlink(project.join("real"), project.join("gen")).unwrap();

            assert_eq!(
                resolve_contained_output(&project, "gen", "rust-sqlx", false).unwrap(),
                project.join("gen")
            );
        }

        #[test]
        fn resolve_contained_output_allows_a_symlinked_escape_with_the_opt_out() {
            let (_root, project, outside) = project_and_outside();
            symlink(&outside, project.join("gen")).unwrap();

            assert!(resolve_contained_output(&project, "gen", "rust-sqlx", true).is_ok());
        }

        #[test]
        fn resolve_contained_output_allows_a_balanced_parent_below_a_missing_directory() {
            let (_root, project, _outside) = project_and_outside();

            assert!(resolve_contained_output(&project, "sub/../thing", "rust-sqlx", false).is_ok());
        }

        #[test]
        fn ensure_contained_path_rejects_a_symlinked_subdirectory() {
            let (_root, project, outside) = project_and_outside();
            std::fs::create_dir(project.join("gen")).unwrap();
            symlink(&outside, project.join("gen/sub")).unwrap();

            let module = project.join("gen/sub/queries.ts");

            assert!(ensure_contained_path(&project, &module, "typescript-pg", false).is_err());
            assert!(ensure_contained_path(&project, &module, "typescript-pg", true).is_ok());
        }

        #[test]
        fn ensure_contained_path_rejects_a_symlinked_file_and_a_dangling_symlink() {
            let (_root, project, outside) = project_and_outside();
            std::fs::write(outside.join("victim.ts"), "x").unwrap();
            symlink(outside.join("victim.ts"), project.join("linked.ts")).unwrap();
            symlink(outside.join("not-yet.ts"), project.join("dangling.ts")).unwrap();

            assert!(ensure_contained_path(&project, &project.join("linked.ts"), "l", false).is_err());
            assert!(ensure_contained_path(&project, &project.join("dangling.ts"), "l", false).is_err());
        }

        #[test]
        fn ensure_contained_path_allows_a_plain_new_file_below_the_project() {
            let (_root, project, _outside) = project_and_outside();

            assert!(ensure_contained_path(&project, &project.join("gen/queries.ts"), "l", false).is_ok());
        }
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

    #[test]
    fn drift_ignores_scythes_migration_history_table_in_any_schema() {
        let ignore = ignoring_migration_history(&scythe_inspect::IgnoreObjects::default());
        assert!(ignore.matches("scythe_schema_migrations"));
        assert!(ignore.matches("public.scythe_schema_migrations"));
        assert!(ignore.matches("ops.scythe_schema_migrations"));
        assert!(!ignore.matches("users"));
        assert!(!ignore.matches("schema_migrations"));
    }

    #[test]
    fn drift_keeps_the_configured_ignore_objects_next_to_the_history_table() {
        let configured = scythe_inspect::IgnoreObjects::new(&["other_tool_*"]).unwrap();
        let ignore = ignoring_migration_history(&configured);
        assert!(ignore.matches("other_tool_jobs"));
        assert!(ignore.matches("scythe_schema_migrations"));
        assert!(!ignore.matches("users"));
    }
}
