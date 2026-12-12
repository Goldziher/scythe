pub(crate) mod csharp_microsoft_sqlite;
pub(crate) mod csharp_mysqlconnector;
pub(crate) mod csharp_npgsql;
pub(crate) mod csharp_oracle;
pub(crate) mod csharp_snowflake;
pub(crate) mod csharp_sqlclient;
pub(crate) mod elixir_common;
pub(crate) mod elixir_ecto;
pub(crate) mod elixir_exqlite;
pub(crate) mod elixir_jamdb;
pub(crate) mod elixir_myxql;
pub(crate) mod elixir_postgrex;
pub(crate) mod elixir_tds;
pub(crate) mod go_common;
pub(crate) mod go_database_sql;
pub(crate) mod go_godror;
pub(crate) mod go_gosnowflake;
pub(crate) mod go_pgx;
pub(crate) mod java_jdbc;
pub(crate) mod java_r2dbc;
pub(crate) mod jvm_common;
pub(crate) mod kotlin_exposed;
pub(crate) mod kotlin_jdbc;
pub(crate) mod kotlin_r2dbc;
pub(crate) mod php_amphp;
pub(crate) mod php_common;
pub(crate) mod php_pdo;
pub(crate) mod python_aiomysql;
pub(crate) mod python_aiosqlite;
pub(crate) mod python_asyncpg;
pub(crate) mod python_common;
pub(crate) mod python_duckdb;
pub(crate) mod python_oracledb;
pub(crate) mod python_psycopg3;
pub(crate) mod python_pyodbc;
pub(crate) mod python_snowflake;
pub(crate) mod ruby_mysql2;
pub(crate) mod ruby_oci8;
pub(crate) mod ruby_pg;
pub(crate) mod ruby_rbs;
pub(crate) mod ruby_sqlite3;
pub(crate) mod ruby_tiny_tds;
pub(crate) mod ruby_trilogy;
pub(crate) mod rust_sibyl;
pub(crate) mod rust_tiberius;
pub(crate) mod sqlx;
pub(crate) mod tokio_postgres;
pub(crate) mod typescript_better_sqlite3;
pub(crate) mod typescript_common;
pub(crate) mod typescript_duckdb;
pub(crate) mod typescript_kysely;
pub(crate) mod typescript_mssql;
pub(crate) mod typescript_mysql2;
pub(crate) mod typescript_node_sqlite;
pub(crate) mod typescript_oracledb;
pub(crate) mod typescript_pg;
pub(crate) mod typescript_postgres;
pub(crate) mod typescript_snowflake;
pub(crate) mod typescript_wasm_sqlite;

use scythe_backend::manifest::BackendManifest;
use scythe_backend::naming::NamingConfig;
use scythe_core::SqlDialect;
use scythe_core::analyzer::{AnalyzedParam, AnalyzedQuery};
use scythe_core::errors::{ErrorCode, ScytheError};
use scythe_core::sql_scan::{SqlSpanKind, tokenize_sql};
use scythe_core::variants::validate_spec;

use crate::backend_trait::{CodegenBackend, ResolvedParam};

/// Parse a backend's compiled-in manifest.
///
/// Manifest selection is a pure function of (backend, engine). There is
/// deliberately no filesystem lookup here: generated output must not depend
/// on the process working directory (#82).
pub(crate) fn parse_manifest(manifest_toml: &str) -> Result<BackendManifest, ScytheError> {
    toml::from_str(manifest_toml).map_err(|e| ScytheError::new(ErrorCode::InternalError, format!("manifest: {e}")))
}

/// Validate and apply the `field_case` backend option, writing it into a
/// backend's `NamingConfig`.
///
/// Shared by the five driver-level Java and Kotlin backends (`java-jdbc`,
/// `java-r2dbc`, `kotlin-jdbc`, `kotlin-r2dbc`, `kotlin-exposed`). Unlike the
/// TypeScript backends' `field_case` (see `typescript_common::TsFieldCase`),
/// none of these five need a companion runtime remap: every row they build
/// comes from an explicit `ResultSet`/`Row` getter call keyed by the raw SQL
/// column name (`ResolvedColumn::name`), with `ResolvedColumn::field_name`
/// used only as the emitted record/data-class property name -- see e.g.
/// `java_jdbc::col_rs_expr`, which reads `rs.getX(col.name)` and assigns it
/// positionally into a constructor whose declared parameter is `col.field_name`.
/// Renaming the property therefore never changes what key the driver is
/// asked to look up. `resolve::resolve_columns` is what performs the actual
/// rename (and rejects same-query collisions) once this sets
/// `NamingConfig.field_case`.
pub(crate) fn apply_field_case_option(
    naming: &mut NamingConfig,
    backend_name: &str,
    value: &str,
) -> Result<(), ScytheError> {
    match value {
        "snake_case" | "camelCase" => {
            naming.field_case = value.to_string();
            Ok(())
        }
        other => Err(ScytheError::new(
            ErrorCode::InvalidConfig,
            format!("{backend_name}: invalid field_case '{other}' (expected 'snake_case' or 'camelCase')"),
        )),
    }
}

/// Whether a backend built for `engine` may emit nested-aggregate structs.
///
/// The four opted-in backends (`rust-sqlx`, `rust-tokio-postgres`, `go-pgx`,
/// `python-psycopg3`) all also serve `redshift`, and `rust-sqlx` serves
/// MySQL/MariaDB/SQLite besides. `json_agg` and `row_to_json` are PostgreSQL
/// functions; Redshift has neither. The analyzer already declines to infer a
/// nested type for a Redshift catalog, but the backend cannot rely on that
/// alone — it also selects a *different manifest* per engine, and the
/// Redshift manifests deliberately do not declare the `json_nested`
/// container. Opting in there would resolve the column against a container
/// the manifest never defines.
///
/// Kept as one predicate so all four backends answer the question the same
/// way instead of each spelling out its own engine list.
pub(crate) fn engine_supports_nested_aggregates(engine: &str) -> bool {
    matches!(engine, "postgresql" | "postgres" | "pg")
}

/// The ADO.NET accessor a `csharp-*` backend must use for a column whose
/// neutral type its driver-specific accessor table does not name.
///
/// `DbDataReader.GetValue` is declared to return `object`, so a record field
/// the manifest declared as anything else -- `List<{T}>` for an `array`,
/// `byte[]` for `bytes`, a composite record, `{T}` for `json_typed` -- does
/// not bind to it. The compiler rejects the constructor call outright:
///
/// ```text
/// error CS1503: Argument 2: cannot convert from 'object' to
/// 'System.Collections.Generic.List<string>'
/// ```
///
/// `DbDataReader.GetFieldValue<T>` is the typed path every ADO.NET provider
/// inherits, and it returns `T` by signature. Naming the manifest's own
/// declared type as `T` therefore makes the reader agree with the declaration
/// by construction, rather than by a second hand-maintained table that can
/// drift away from the manifest -- which is precisely how this defect
/// (issue #155) survived in five backends at once.
///
/// The typed path is not merely a compile-time trick: verified against a live
/// PostgreSQL 17 server through Npgsql 8, `GetFieldValue<List<string>>` reads
/// a `text[]`, `GetFieldValue<TimeSpan>` an `interval`,
/// `GetFieldValue<System.Net.IPAddress>` an `inet` and
/// `GetFieldValue<byte[]>` a `bytea`. Degrading the *manifest* to whatever
/// `GetValue`/`GetString` happens to return would throw away types the driver
/// can genuinely produce.
pub(crate) fn csharp_typed_reader_method(lang_type: &str) -> String {
    format!("GetFieldValue<{lang_type}>")
}

/// Strip SQL comments, trailing semicolons, and excess whitespace, preserving
/// newlines; recognizes MySQL backtick identifiers/`#` comments and MSSQL
/// `[bracketed]` identifiers per `dialect`.
pub(crate) fn clean_sql_dialect(sql: &str, dialect: SqlDialect) -> String {
    clean_sql_lines(sql, dialect)
        .join("\n")
        .trim()
        .trim_end_matches(';')
        .trim()
        .to_string()
}

/// [`clean_sql_dialect`] with the lines joined by spaces, for languages that embed SQL inline.
pub(crate) fn clean_sql_oneline_dialect(sql: &str, dialect: SqlDialect) -> String {
    clean_sql_lines(sql, dialect)
        .join(" ")
        .trim()
        .trim_end_matches(';')
        .trim()
        .to_string()
}

/// Split `sql` into lines with every comment (`--` and `/* */`, string- and
/// dollar-quote-aware) removed, dropping any line whose content was entirely
/// a comment.
///
/// A line is dropped only when a comment is what emptied it -- a line that
/// was already blank in the source (no comment token touched it) is kept,
/// matching the previous behaviour of the naive `starts_with("--")` filter
/// for every case that filter got right. This is what lets a mid-line
/// trailing comment (board #148) be stripped without deleting the rest of the
/// query, while a `-- @name Foo` header line still disappears instead of
/// leaving a blank line behind (every generated fixture depends on that).
fn clean_sql_lines(sql: &str, dialect: SqlDialect) -> Vec<String> {
    let normalized = sql.replace("\r\n", "\n");
    let spans = tokenize_sql(&normalized, dialect);

    let mut lines: Vec<String> = vec![String::new()];
    let mut touched_by_comment: Vec<bool> = vec![false];

    for (kind, text) in &spans {
        let is_comment = matches!(kind, SqlSpanKind::LineComment | SqlSpanKind::BlockComment);
        for ch in text.chars() {
            if ch == '\n' {
                if is_comment {
                    *touched_by_comment.last_mut().expect("at least one line") = true;
                }
                lines.push(String::new());
                touched_by_comment.push(false);
            } else if is_comment {
                *touched_by_comment.last_mut().expect("at least one line") = true;
            } else {
                lines.last_mut().expect("at least one line").push(ch);
            }
        }
    }

    lines
        .into_iter()
        .zip(touched_by_comment)
        .filter(|(kept, touched)| !(*touched && kept.trim().is_empty()))
        .map(|(kept, _)| kept)
        .collect()
}

/// The `@optional` rewrite lives in `scythe-core` next to the analysis that
/// rejects an annotation it cannot apply, so both agree on which predicates
/// are rewritable (#319).
pub(crate) use scythe_core::analyzer::{rewrite_optional_params, rewrite_optional_params_pg};

/// Clean SQL under `dialect` and apply optional parameter rewriting.
///
/// The same `dialect` the analysis used (`catalog.dialect()`), so the cleaning
/// and the rewrite agree with it on backticks, brackets and `#` comments.
pub(crate) fn clean_sql_with_optional_dialect(
    sql: &str,
    dialect: SqlDialect,
    optional_params: &[String],
    params: &[AnalyzedParam],
) -> String {
    let cleaned = clean_sql_dialect(sql, dialect);
    rewrite_optional_params(&cleaned, dialect, optional_params, params)
}

/// PostgreSQL [`clean_sql_with_optional_dialect`]: types the placeholder it
/// introduces so `IS NULL` does not leave it untyped (#298).
pub(crate) fn clean_sql_with_optional_pg(sql: &str, optional_params: &[String], params: &[AnalyzedParam]) -> String {
    let cleaned = clean_sql_dialect(sql, SqlDialect::PostgreSQL);
    rewrite_optional_params_pg(&cleaned, optional_params, params)
}

/// [`clean_sql_with_optional_dialect`] with the lines joined by spaces, for
/// languages that embed SQL inline.
pub(crate) fn clean_sql_oneline_with_optional_dialect(
    sql: &str,
    dialect: SqlDialect,
    optional_params: &[String],
    params: &[AnalyzedParam],
) -> String {
    let cleaned = clean_sql_oneline_dialect(sql, dialect);
    rewrite_optional_params(&cleaned, dialect, optional_params, params)
}

/// Reject a query with `@optional` parameters on a backend that binds each
/// declared parameter once; see [`CodegenBackend::binds_each_placeholder_once`].
pub(crate) fn reject_unbindable_optional(
    analyzed: &AnalyzedQuery,
    backend: &dyn CodegenBackend,
) -> Result<(), ScytheError> {
    if analyzed.optional_params.is_empty() || !backend.binds_each_placeholder_once() {
        return Ok(());
    }
    let name = backend.name();
    let engine = backend.manifest().backend.engine.as_str();
    Err(ScytheError::invalid_annotation(format!(
        "@optional is not supported by backend '{name}' on engine '{engine}': it binds each parameter once, but the \
         rewrite writes the parameter's placeholder twice (`$1 IS NULL OR col = $1`), so the generated call would \
         pass too few values. Use a backend that binds every occurrence of a placeholder, or one whose engine \
         numbers or names its placeholders; the @optional section of the annotations guide lists them"
    ))
    .in_query(&analyzed.name))
}

/// Reject a query that declares `@variants` on a backend that cannot render
/// it (see [`CodegenBackend::supports_sql_variants`]), whose declarations the
/// parser would not accept, or whose variant argument would share a name with
/// another variant's or with a parameter's.
///
/// Declarations are validated again here, not trusted from the analysis, so an
/// [`AnalyzedQuery`] that was deserialized instead of parsed cannot carry
/// anything but plain SQL words into generated code.
pub(crate) fn reject_unsupported_variants(
    analyzed: &AnalyzedQuery,
    backend: &dyn CodegenBackend,
) -> Result<(), ScytheError> {
    if analyzed.variants.is_empty() {
        return Ok(());
    }
    if !backend.supports_sql_variants() {
        return Err(ScytheError::invalid_annotation(format!(
            "@variants is not supported by backend '{}': it has no way to select among SQL texts at run time. Use a \
             backend that supports it (the TypeScript and JavaScript backends over pg, mysql2, better-sqlite3, \
             node-sqlite, wasm sqlite, duckdb and snowflake; see the @variants section of the annotations guide), or \
             write one query per variant",
            backend.name()
        ))
        .in_query(&analyzed.name));
    }
    let naming = &backend.manifest().naming;
    let mut arguments: Vec<(String, &str)> = Vec::new();
    for spec in &analyzed.variants {
        validate_spec(spec).map_err(|error| error.in_query(&analyzed.name))?;
        let argument = scythe_backend::naming::param_name(&spec.name, naming);
        if let Some((_, other)) = arguments.iter().find(|(existing, _)| *existing == argument) {
            return Err(ScytheError::invalid_annotation(format!(
                "@variants {other} and @variants {} both become the argument `{argument}`; rename one of them",
                spec.name
            ))
            .in_query(&analyzed.name));
        }
        if analyzed
            .params
            .iter()
            .any(|param| scythe_backend::naming::param_name(&param.name, naming) == argument)
        {
            return Err(ScytheError::invalid_annotation(format!(
                "@variants {} becomes the argument `{argument}`, which a query parameter already uses; rename the \
                 variant (or the parameter with `-- @param $N name`)",
                spec.name
            ))
            .in_query(&analyzed.name));
        }
        arguments.push((argument, spec.name.as_str()));
    }
    Ok(())
}

/// Reject a set of queries written into one output file when two of their
/// variants would generate a module-level function of the same name, naming
/// both queries. Backends that do not render variants have nothing to check.
///
/// Call it once per output file with exactly the queries that file holds:
/// queries written to different files may reuse a name. The check compares the
/// selector names of the TypeScript backends, the only ones that render
/// variants.
pub fn reject_variant_selector_conflicts(
    analyzed_queries: &[AnalyzedQuery],
    backend: &dyn CodegenBackend,
) -> Result<(), ScytheError> {
    if !backend.supports_sql_variants() {
        return Ok(());
    }
    let mut seen: std::collections::HashMap<String, (&str, &str)> = std::collections::HashMap::new();
    for query in analyzed_queries {
        for spec in &query.variants {
            let selector = typescript_common::ts_variant_selector_name(&query.name, &spec.name);
            if let Some((other_query, other_variant)) =
                seen.insert(selector.clone(), (query.name.as_str(), spec.name.as_str()))
            {
                return Err(ScytheError::invalid_annotation(format!(
                    "@variants {other_variant} of query \"{other_query}\" and @variants {} of query \"{}\" both \
                     generate the function `{selector}` in one output file; rename a query or a variant so the names \
                     differ",
                    spec.name, query.name
                )));
            }
        }
    }
    Ok(())
}

/// Rewrite SQL placeholders (`$N` or `?`) to a target format, as
/// [`rewrite_placeholders_indexed`] does, discarding the occurrence list.
///
/// Skips placeholders inside strings, quoted identifiers, dollar-quoted spans
/// and comments, as `dialect` lexes them (see [`tokenize_sql`]). The
/// `formatter` closure receives the parameter number (1-based) and returns the
/// replacement.
pub(crate) fn rewrite_placeholders(sql: &str, dialect: SqlDialect, formatter: impl Fn(u32) -> String) -> String {
    rewrite_placeholders_indexed(sql, dialect, formatter).0
}

/// Whether a bare `?` can ever be a placeholder under `dialect`, decided from
/// the dialect alone, never from whether the query also contains a `$N`.
///
/// Verified against sqlparser 0.62's own tokenizer (`src/tokenizer.rs`,
/// the `'?' if self.dialect.supports_geometric_types()` arm, with the
/// source comment "Postgres uses ? for jsonb operators, not prepared
/// statements"): `PostgreSqlDialect` is the only builtin dialect that
/// overrides `supports_geometric_types()` to `true` (`dialect/postgresql.rs`),
/// so it is the only dialect whose tokenizer never emits `Token::Placeholder`
/// for a lone `?` -- it always emits `Token::Question` or one of the
/// JSONB/geometric operator tokens instead. A PostgreSQL query containing
/// `data ? 'active'` therefore never held a placeholder in the first place,
/// with or without another `$N` elsewhere in the query, and no
/// parameter-count heuristic is needed to tell the two apart. Every other
/// dialect this crate targets (MySQL, SQLite, MsSql, Oracle, Snowflake) uses
/// bare `?` as its native positional placeholder syntax and has no
/// JSONB-style operator that collides with it.
fn dialect_allows_bare_question_mark_placeholder(dialect: SqlDialect) -> bool {
    !matches!(dialect, SqlDialect::PostgreSQL)
}

/// Dialect-aware rewrite of SQL placeholders (`$N` or bare `?`), returning
/// both the rewritten SQL and, for each placeholder occurrence rewritten (in
/// textual order, including repeats), the `$N`/`?N` position number it
/// resolved to.
///
/// Whether a bare `?` is a placeholder is decided from `dialect` alone via
/// [`dialect_allows_bare_question_mark_placeholder`], never from whether the
/// query happens to also contain a `$N`.
///
/// The returned position list is what lets a caller bind per SQL-text
/// occurrence instead of per declared parameter (GH #149): `$2 ... $1`
/// binds out of declaration order, a repeated `$1` produces two occurrences
/// of position `1`, and an `@optional` rewrite (`($1 IS NULL OR col = $1)`)
/// likewise produces two occurrences of the same position -- all three need
/// one bind per occurrence, not one bind per unique parameter, or the
/// generated code either swaps arguments or throws a parameter-count
/// mismatch at runtime.
pub(crate) fn rewrite_placeholders_indexed(
    sql: &str,
    dialect: SqlDialect,
    formatter: impl Fn(u32) -> String,
) -> (String, Vec<u32>) {
    let spans = tokenize_sql(sql, dialect);
    let bare_question_is_placeholder = dialect_allows_bare_question_mark_placeholder(dialect);

    let mut result = String::with_capacity(sql.len());
    let mut positional_counter: u32 = 0;
    let mut occurrences: Vec<u32> = Vec::new();
    for (kind, text) in &spans {
        if *kind == SqlSpanKind::Code {
            rewrite_code_span_placeholders(
                text,
                bare_question_is_placeholder,
                &formatter,
                &mut positional_counter,
                &mut result,
                &mut occurrences,
            );
        } else {
            result.push_str(text);
        }
    }
    (result, occurrences)
}

/// Resolve the [`ResolvedParam`] that a [`rewrite_placeholders_indexed`]
/// occurrence position refers to.
///
/// `resolve::resolve_params` builds `resolved` from `analyzed_params` in the
/// same order (one output per input, positionally), so the index into one
/// slice is the index into the other; `analyzed_params[i].position` is the
/// actual `$N` the analyzer resolved parameter `i` to. This is what lets a
/// backend bind an occurrence's own position back to a concrete parameter
/// instead of assuming SQL-declaration order matches bind order (#149): a
/// repeated `$1`, an out-of-order `$2 ... $1`, and an `@optional` rewrite all
/// resolve correctly through this lookup because it is driven by the
/// occurrence's own position, never by loop index.
///
/// Panics if `position` is not among `analyzed_params` -- every position
/// [`rewrite_placeholders_indexed`] returns came from the same SQL text the
/// analyzer walked to build `analyzed_params`, so a miss here means the two
/// disagree about what that SQL contains, which is a scythe bug, not
/// something a caller can recover from.
pub(crate) fn resolved_param_for_position<'a>(
    analyzed_params: &[AnalyzedParam],
    resolved: &'a [ResolvedParam],
    position: u32,
) -> &'a ResolvedParam {
    let idx = analyzed_params
        .iter()
        .position(|p| p.position == i64::from(position))
        .unwrap_or_else(|| panic!("no analyzed parameter at position {position}; analyzed_params={analyzed_params:?}"));
    &resolved[idx]
}

/// Fail when the bare `?` placeholders the code generators rewrite in
/// `analyzed.sql` are not the positional parameters the analyzer numbered.
///
/// Every backend binds one argument per `?` it rewrites, taken from
/// `analyzed.params`; a count that differs would bind the wrong values or
/// read past the parameter list, so it is reported here once, before any
/// backend runs. A `?` counts under the rule [`rewrite_placeholders_indexed`]
/// applies for `dialect`: never in PostgreSQL, where every `?` is an operator.
/// A statement that also holds `$N` placeholders, and a query without
/// parameters, are not checked: the first mixes two numbering schemes, the
/// second has nothing to mis-bind.
pub(crate) fn check_positional_placeholder_count(
    analyzed: &AnalyzedQuery,
    dialect: SqlDialect,
) -> Result<(), ScytheError> {
    let rewritten = bare_question_placeholder_count(&analyzed.sql, dialect);
    if rewritten == 0 || analyzed.params.is_empty() || rewritten == analyzed.params.len() {
        return Ok(());
    }
    Err(ScytheError::new(
        ErrorCode::InternalError,
        format!(
            "query \"{}\": the generated code binds {rewritten} `?` placeholders but the analyzer numbered {} parameter(s); \
             the analyzer and the code generators disagree about the statement",
            analyzed.name,
            analyzed.params.len()
        ),
    ))
}

/// How many bare `?` placeholders [`rewrite_placeholders_indexed`] would
/// rewrite in `sql` under `dialect`, or 0 when it also rewrites a `$N`.
fn bare_question_placeholder_count(sql: &str, dialect: SqlDialect) -> usize {
    if !dialect_allows_bare_question_mark_placeholder(dialect) {
        return 0;
    }
    let mut questions: u32 = 0;
    let mut occurrences: Vec<u32> = Vec::new();
    let mut discarded = String::new();
    for (kind, text) in tokenize_sql(sql, dialect) {
        if kind == SqlSpanKind::Code {
            rewrite_code_span_placeholders(
                &text,
                true,
                &|_| String::new(),
                &mut questions,
                &mut discarded,
                &mut occurrences,
            );
        }
    }
    let questions = questions as usize;
    if occurrences.len() > questions { 0 } else { questions }
}

/// ~keep Rewrite live SQL placeholders and append PostgreSQL casts derived from their resolved types.
pub(crate) fn rewrite_pg_typed_placeholders(
    sql: &str,
    analyzed_params: &[AnalyzedParam],
    resolved_params: &[ResolvedParam],
    cast_enums: bool,
    formatter: impl Fn(u32) -> String,
) -> (String, Vec<u32>) {
    rewrite_placeholders_indexed(sql, SqlDialect::PostgreSQL, |position| {
        let mut placeholder = formatter(position);
        let param = resolved_param_for_position(analyzed_params, resolved_params, position);
        if cast_enums && let Some(enum_type) = param.neutral_type.strip_prefix("enum::") {
            placeholder.push_str("::");
            placeholder.push_str(enum_type);
        } else if let Some(composite_type) = param.neutral_type.strip_prefix("composite::") {
            placeholder.push_str("::text::");
            placeholder.push_str(composite_type);
        }
        placeholder
    })
}

/// Rewrite `$N` and (when `bare_question_is_placeholder` is true) bare `?`
/// placeholders within a single `Code` span, appending the result to `out`,
/// advancing `counter` for each `?` consumed, and recording each rewritten
/// occurrence's resolved position (in output order) into `occurrences`.
///
/// Called by [`rewrite_placeholders_indexed`], which computes
/// `bare_question_is_placeholder` from the dialect. Where it is false
/// (PostgreSQL) every `?` belongs to a JSONB or geometric operator (`?`, `?|`,
/// `?&`, `?-`, `?-|`, `?||`, `@?`) and is copied through. Where it is true
/// (MySQL, SQLite, MSSQL, Oracle, Snowflake) none of those operators exist, so
/// `?-1` and `?||'x'` are a placeholder followed by an operator.
///
/// A `?` followed by a digit (SQLite's numbered `?NNN`) is copied through: the
/// analyzer rejects it before any backend renders SQL, because it cannot
/// number it consistently with `$N`.
fn rewrite_code_span_placeholders(
    text: &str,
    bare_question_is_placeholder: bool,
    formatter: &impl Fn(u32) -> String,
    counter: &mut u32,
    out: &mut String,
    occurrences: &mut Vec<u32>,
) {
    let chars: Vec<char> = text.chars().collect();
    let len = chars.len();
    let mut i = 0;
    while i < len {
        let ch = chars[i];
        if ch == '$' && chars.get(i + 1).is_some_and(|c| c.is_ascii_digit()) {
            let mut j = i + 1;
            let mut num_str = String::new();
            while j < len && chars[j].is_ascii_digit() {
                num_str.push(chars[j]);
                j += 1;
            }
            let num: u32 = num_str.parse().unwrap_or(0);
            out.push_str(&formatter(num));
            occurrences.push(num);
            i = j;
        } else if ch == '?' && bare_question_is_placeholder && !chars.get(i + 1).is_some_and(|c| c.is_ascii_digit()) {
            *counter += 1;
            out.push_str(&formatter(*counter));
            occurrences.push(*counter);
            i += 1;
        } else {
            out.push(ch);
            i += 1;
        }
    }
}

/// Get a backend by name and database engine.
///
/// The `engine` parameter (e.g., "postgresql", "mysql", "sqlite") determines
/// which manifest is loaded for type mappings. PG-only backends reject non-PG engines.
pub fn get_backend(name: &str, engine: &str) -> Result<Box<dyn CodegenBackend>, ScytheError> {
    let canonical_engine = normalize_engine(engine);
    let backend: Box<dyn CodegenBackend> = match name {
        "rust-sqlx" | "sqlx" | "rust" => Box::new(sqlx::SqlxBackend::new(canonical_engine)?),
        "rust-tokio-postgres" | "tokio-postgres" => {
            Box::new(tokio_postgres::TokioPostgresBackend::new(canonical_engine)?)
        }
        "python-psycopg3" | "python" => Box::new(python_psycopg3::PythonPsycopg3Backend::new(canonical_engine)?),
        "python-asyncpg" => Box::new(python_asyncpg::PythonAsyncpgBackend::new(canonical_engine)?),
        "python-aiomysql" => Box::new(python_aiomysql::PythonAiomysqlBackend::new(canonical_engine)?),
        "python-aiosqlite" => Box::new(python_aiosqlite::PythonAiosqliteBackend::new(canonical_engine)?),
        "python-duckdb" => Box::new(python_duckdb::PythonDuckdbBackend::new(canonical_engine)?),
        "typescript-postgres" | "ts" | "typescript" => {
            Box::new(typescript_postgres::TypescriptPostgresBackend::new(canonical_engine)?)
        }
        "javascript-postgres" => Box::new(typescript_postgres::TypescriptPostgresBackend::new_js(
            canonical_engine,
        )?),
        "typescript-pg" => Box::new(typescript_pg::TypescriptPgBackend::new(canonical_engine)?),
        "javascript-pg" => Box::new(typescript_pg::TypescriptPgBackend::new_js(canonical_engine)?),
        "typescript-mysql2" => Box::new(typescript_mysql2::TypescriptMysql2Backend::new(canonical_engine)?),
        "javascript-mysql2" => Box::new(typescript_mysql2::TypescriptMysql2Backend::new_js(canonical_engine)?),
        "typescript-better-sqlite3" => Box::new(typescript_better_sqlite3::TypescriptBetterSqlite3Backend::new(
            canonical_engine,
        )?),
        "javascript-better-sqlite3" => Box::new(typescript_better_sqlite3::TypescriptBetterSqlite3Backend::new_js(
            canonical_engine,
        )?),
        "typescript-duckdb" => Box::new(typescript_duckdb::TypescriptDuckdbBackend::new(canonical_engine)?),
        "javascript-duckdb" => Box::new(typescript_duckdb::TypescriptDuckdbBackend::new_js(canonical_engine)?),
        "typescript-node-sqlite" => Box::new(typescript_node_sqlite::TypescriptNodeSqliteBackend::new(
            canonical_engine,
        )?),
        "javascript-node-sqlite" => Box::new(typescript_node_sqlite::TypescriptNodeSqliteBackend::new_js(
            canonical_engine,
        )?),
        "typescript-wasm-sqlite" => Box::new(typescript_wasm_sqlite::TypescriptWasmSqliteBackend::new(
            canonical_engine,
        )?),
        "javascript-wasm-sqlite" => Box::new(typescript_wasm_sqlite::TypescriptWasmSqliteBackend::new_js(
            canonical_engine,
        )?),
        "typescript-kysely" | "kysely" => Box::new(typescript_kysely::TypescriptKyselyBackend::new(canonical_engine)?),
        "go-database-sql" => Box::new(go_database_sql::GoDatabaseSqlBackend::new(canonical_engine)?),
        "go-pgx" | "go" => Box::new(go_pgx::GoPgxBackend::new(canonical_engine)?),
        "java-jdbc" | "java" => Box::new(java_jdbc::JavaJdbcBackend::new(canonical_engine)?),
        "java-r2dbc" | "r2dbc-java" => Box::new(java_r2dbc::JavaR2dbcBackend::new(canonical_engine)?),
        "kotlin-exposed" | "exposed" => Box::new(kotlin_exposed::KotlinExposedBackend::new(canonical_engine)?),
        "kotlin-jdbc" | "kotlin" | "kt" => Box::new(kotlin_jdbc::KotlinJdbcBackend::new(canonical_engine)?),
        "kotlin-r2dbc" | "r2dbc-kotlin" => Box::new(kotlin_r2dbc::KotlinR2dbcBackend::new(canonical_engine)?),
        "csharp-npgsql" | "csharp" | "c#" | "dotnet" => {
            Box::new(csharp_npgsql::CsharpNpgsqlBackend::new(canonical_engine)?)
        }
        "csharp-mysqlconnector" => Box::new(csharp_mysqlconnector::CsharpMysqlConnectorBackend::new(
            canonical_engine,
        )?),
        "csharp-microsoft-sqlite" => Box::new(csharp_microsoft_sqlite::CsharpMicrosoftSqliteBackend::new(
            canonical_engine,
        )?),
        "elixir-postgrex" | "elixir" | "ex" => Box::new(elixir_postgrex::ElixirPostgrexBackend::new(canonical_engine)?),
        "elixir-ecto" | "ecto" => Box::new(elixir_ecto::ElixirEctoBackend::new(canonical_engine)?),
        "elixir-myxql" => Box::new(elixir_myxql::ElixirMyxqlBackend::new(canonical_engine)?),
        "elixir-exqlite" => Box::new(elixir_exqlite::ElixirExqliteBackend::new(canonical_engine)?),
        "ruby-pg" | "ruby" | "rb" => Box::new(ruby_pg::RubyPgBackend::new(canonical_engine)?),
        "ruby-mysql2" => Box::new(ruby_mysql2::RubyMysql2Backend::new(canonical_engine)?),
        "ruby-sqlite3" => Box::new(ruby_sqlite3::RubySqlite3Backend::new(canonical_engine)?),
        "ruby-trilogy" | "trilogy" => Box::new(ruby_trilogy::RubyTrilogyBackend::new(canonical_engine)?),
        "php-pdo" | "php" => Box::new(php_pdo::PhpPdoBackend::new(canonical_engine)?),
        "php-amphp" | "amphp" => Box::new(php_amphp::PhpAmphpBackend::new(canonical_engine)?),
        "rust-tiberius" | "tiberius" => Box::new(rust_tiberius::RustTiberiusBackend::new(canonical_engine)?),
        "python-pyodbc" | "pyodbc" => Box::new(python_pyodbc::PythonPyodbcBackend::new(canonical_engine)?),
        "typescript-mssql" | "tedious" => Box::new(typescript_mssql::TypescriptMssqlBackend::new(canonical_engine)?),
        "javascript-mssql" => Box::new(typescript_mssql::TypescriptMssqlBackend::new_js(canonical_engine)?),
        "csharp-sqlclient" => Box::new(csharp_sqlclient::CsharpSqlClientBackend::new(canonical_engine)?),
        "ruby-tiny-tds" | "tiny-tds" | "tiny_tds" => {
            Box::new(ruby_tiny_tds::RubyTinyTdsBackend::new(canonical_engine)?)
        }
        "elixir-tds" | "tds" => Box::new(elixir_tds::ElixirTdsBackend::new(canonical_engine)?),
        "rust-sibyl" | "sibyl" => Box::new(rust_sibyl::RustSibylBackend::new(canonical_engine)?),
        "python-oracledb" | "oracledb" => Box::new(python_oracledb::PythonOracledbBackend::new(canonical_engine)?),
        "typescript-oracledb" => Box::new(typescript_oracledb::TypescriptOracledbBackend::new(canonical_engine)?),
        "javascript-oracledb" => Box::new(typescript_oracledb::TypescriptOracledbBackend::new_js(
            canonical_engine,
        )?),
        "go-godror" | "godror" => Box::new(go_godror::GoGodrorBackend::new(canonical_engine)?),
        "csharp-oracle" => Box::new(csharp_oracle::CsharpOracleBackend::new(canonical_engine)?),
        "ruby-oci8" | "oci8" => Box::new(ruby_oci8::RubyOci8Backend::new(canonical_engine)?),
        "elixir-jamdb" | "jamdb" => Box::new(elixir_jamdb::ElixirJamdbBackend::new(canonical_engine)?),
        "python-snowflake" => Box::new(python_snowflake::PythonSnowflakeBackend::new(canonical_engine)?),
        "typescript-snowflake" => Box::new(typescript_snowflake::TypescriptSnowflakeBackend::new(canonical_engine)?),
        "javascript-snowflake" => Box::new(typescript_snowflake::TypescriptSnowflakeBackend::new_js(
            canonical_engine,
        )?),
        "go-gosnowflake" | "gosnowflake" => Box::new(go_gosnowflake::GoGosnowflakeBackend::new(canonical_engine)?),
        "csharp-snowflake" => Box::new(csharp_snowflake::CsharpSnowflakeBackend::new(canonical_engine)?),
        _ => {
            return Err(ScytheError::new(
                ErrorCode::InvalidConfig,
                format!("unknown backend: {}", name),
            ));
        }
    };

    if !backend
        .supported_engines()
        .iter()
        .any(|e| normalize_engine(e) == canonical_engine)
    {
        return Err(ScytheError::new(
            ErrorCode::InvalidConfig,
            format!(
                "backend '{}' does not support engine '{}'. Supported: {:?}",
                name,
                engine,
                backend.supported_engines()
            ),
        ));
    }

    Ok(backend)
}

/// Normalize engine name to canonical form.
///
/// Public so callers outside this crate (e.g. `scythe-cli`) can classify a
/// `[[sql]]` block's configured engine without duplicating the alias table —
/// for example, to decide whether a block is PostgreSQL-wire-compatible
/// before attempting live-database verification.
pub fn normalize_engine(engine: &str) -> &str {
    match engine {
        name if scythe_core::dialect::is_postgresql_engine(name) => "postgresql",
        "mysql" => "mysql",
        "mariadb" => "mariadb",
        "sqlite" | "sqlite3" => "sqlite",
        "duckdb" => "duckdb",
        "mssql" | "sqlserver" | "tsql" => "mssql",
        "oracle" => "oracle",
        "snowflake" => "snowflake",
        "redshift" => "redshift",
        other => other,
    }
}

/// Exact-value characterization tests for `clean_sql_dialect`,
/// `clean_sql_oneline_dialect` and `rewrite_placeholders`, kept in their own
/// file so the pinned behaviour is readable as a specification.
#[cfg(test)]
mod sql_text_characterization_tests;

#[cfg(test)]
mod tests {
    use super::*;

    fn param(name: &str, position: i64) -> AnalyzedParam {
        AnalyzedParam {
            name: name.to_string(),
            neutral_type: "string".to_string(),
            nullable: true,
            position,
            source_relation: None,
        }
    }

    #[test]
    fn positional_placeholder_count_must_match_the_analyzed_params() {
        // (dialect, sql, params, whether the check passes)
        let cases = [
            (SqlDialect::MySQL, "SELECT id FROM t WHERE a = ? AND b = ?", 2_i64, true),
            (SqlDialect::MySQL, "SELECT id FROM t WHERE a = ? AND b = ?", 1, false),
            (SqlDialect::SQLite, "SELECT id FROM t WHERE a = ?", 2, false),
            (
                SqlDialect::MySQL,
                "SELECT id FROM t WHERE a = '?' /* ? */ AND b = ?",
                1,
                true,
            ),
            (SqlDialect::SQLite, "SELECT id FROM t WHERE a = $1 AND b = ?", 1, true),
            (
                SqlDialect::PostgreSQL,
                "SELECT id FROM t WHERE a = $1 AND b = $2",
                2,
                true,
            ),
            (
                SqlDialect::PostgreSQL,
                "SELECT id FROM t WHERE data ? 'k' AND a = $1",
                1,
                true,
            ),
        ];
        for (dialect, sql, param_count, passes) in cases {
            let analyzed = AnalyzedQuery::build(|q| {
                q.name = "FindT".to_string();
                q.sql = sql.to_string();
                q.params = (1..=param_count).map(|n| param(&format!("p{n}"), n)).collect();
            });
            let result = check_positional_placeholder_count(&analyzed, dialect);
            assert_eq!(
                result.is_ok(),
                passes,
                "{dialect:?} {sql} with {param_count} params: {result:?}"
            );
        }
    }

    #[test]
    fn positional_placeholder_count_mismatch_is_an_internal_error_naming_both_counts() {
        let analyzed = AnalyzedQuery::build(|q| {
            q.name = "FindT".to_string();
            q.sql = "SELECT id FROM t WHERE a = ? AND b = ?".to_string();
            q.params = vec![param("a", 1)];
        });
        let err =
            check_positional_placeholder_count(&analyzed, SqlDialect::MySQL).expect_err("2 `?` against 1 parameter");
        assert_eq!(err.code, ErrorCode::InternalError);
        assert!(
            err.message.contains(
                "query \"FindT\": the generated code binds 2 `?` placeholders but the analyzer numbered 1 parameter(s)"
            ),
            "{}",
            err.message
        );
    }

    fn resolved_param(name: &str, neutral_type: &str) -> ResolvedParam {
        ResolvedParam {
            name: name.to_string(),
            field_name: name.to_string(),
            lang_type: "String".to_string(),
            full_type: "String".to_string(),
            borrowed_type: "&str".to_string(),
            neutral_type: neutral_type.to_string(),
            nullable: false,
        }
    }

    #[test]
    fn typed_placeholder_casts_only_rewrite_live_tokens_and_keep_number_boundaries() {
        let analyzed: Vec<AnalyzedParam> = (1..=10)
            .map(|position| param(&format!("p{position}"), position))
            .collect();
        let resolved: Vec<ResolvedParam> = (1..=10)
            .map(|position| {
                let neutral_type = match position {
                    1 => "composite::address",
                    10 => "enum::status",
                    _ => "string",
                };
                resolved_param(&format!("p{position}"), neutral_type)
            })
            .collect();
        let sql = "SELECT $1, $10, '$1', \"$10\", $$ $1 $10 $$ -- $1\n/* $10 */ WHERE x = $2";

        let (rewritten, occurrences) =
            rewrite_pg_typed_placeholders(sql, &analyzed, &resolved, true, |position| format!("@p{position}"));

        assert_eq!(
            rewritten,
            "SELECT @p1::text::address, @p10::status, '$1', \"$10\", $$ $1 $10 $$ -- $1\n/* $10 */ WHERE x = @p2"
        );
        assert_eq!(occurrences, vec![1, 10, 2]);
    }

    /// Structural guard for #82: no source file under `src/backends` may
    /// reference a manifest path relative to the process working directory,
    /// however that reference is spelled. This catches a reintroduction of
    /// the filesystem-lookup pattern written differently from the original
    /// (different variable names, a helper function, etc.) that a simple
    /// function-name grep for the old `load_or_default_manifest` helper would
    /// miss.
    ///
    /// The forbidden needle is built at runtime, not written as a literal
    /// here, so this check does not trip over its own source describing what
    /// it looks for.
    #[test]
    fn test_no_backends_relative_manifest_path_literals() {
        let root = concat!(env!("CARGO_MANIFEST_DIR"), "/src/backends");
        let word: String = format!("backend{}", "s/");
        let needle: String = format!("{}{}", '"', word);

        let mut offenders = Vec::new();
        collect_rs_files(std::path::Path::new(root), &mut offenders);

        let offenders: Vec<_> = offenders
            .into_iter()
            .filter(|path| {
                let contents = std::fs::read_to_string(path).expect("failed to read source file");
                contents.contains(&needle)
            })
            .collect();

        assert!(
            offenders.is_empty(),
            "found a working-directory-relative manifest path literal in: {offenders:?} (#82 regression \
             -- manifest selection must be a pure function of (backend, engine), no filesystem lookup)"
        );
    }

    /// Recursively collect every `.rs` file path under `dir`.
    fn collect_rs_files(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
        let entries = std::fs::read_dir(dir).expect("failed to read backends dir");
        for entry in entries {
            let entry = entry.expect("failed to read dir entry");
            let path = entry.path();
            if path.is_dir() {
                collect_rs_files(&path, out);
            } else if path.extension().and_then(|e| e.to_str()) == Some("rs") {
                out.push(path);
            }
        }
    }

    /// Documents the engine-blind collision the deleted CWD-relative lookup
    /// would have caused: two backends sharing a backend-name-only manifest
    /// path (`backends/<name>/manifest.toml`) but supporting different
    /// engines would have silently shared one manifest file on disk. Pure
    /// `(backend, engine)` selection must not exhibit this collision.
    #[test]
    fn test_get_backend_rust_sqlx_mysql_has_no_postgresql_scalars() {
        let backend = get_backend("rust-sqlx", "mysql").expect("rust-sqlx should support mysql");
        let scalars = &backend.manifest().types.scalars;
        assert_ne!(
            scalars.get("uuid").map(String::as_str),
            Some("uuid::Uuid"),
            "rust-sqlx/mysql manifest should not carry the PostgreSQL-specific 'uuid' mapping"
        );
        assert_ne!(
            scalars.get("inet").map(String::as_str),
            Some("ipnetwork::IpNetwork"),
            "rust-sqlx/mysql manifest should not carry the PostgreSQL-specific 'inet' mapping"
        );
    }

    #[test]
    fn test_get_backend_java_jdbc_sqlite_has_no_postgresql_scalars() {
        let backend = get_backend("java-jdbc", "sqlite").expect("java-jdbc should support sqlite");
        let scalars = &backend.manifest().types.scalars;
        assert_ne!(
            scalars.get("uuid").map(String::as_str),
            Some("java.util.UUID"),
            "java-jdbc/sqlite manifest should not carry the PostgreSQL-specific 'uuid' mapping"
        );
        assert_ne!(
            scalars.get("decimal").map(String::as_str),
            Some("java.math.BigDecimal"),
            "java-jdbc/sqlite manifest should not carry the PostgreSQL-specific 'decimal' mapping"
        );
    }

    #[test]
    fn test_normalize_engine_cockroachdb() {
        assert_eq!(normalize_engine("cockroachdb"), "postgresql");
        assert_eq!(normalize_engine("crdb"), "postgresql");
    }

    #[test]
    fn test_get_backend_cockroachdb_with_pg_backends() {
        let pg_backends = [
            "rust-sqlx",
            "rust-tokio-postgres",
            "python-psycopg3",
            "python-asyncpg",
            "typescript-postgres",
            "typescript-pg",
            "typescript-kysely",
            "go-pgx",
            "ruby-pg",
            "elixir-postgrex",
            "csharp-npgsql",
            "php-pdo",
            "php-amphp",
        ];
        for backend_name in &pg_backends {
            let result = get_backend(backend_name, "cockroachdb");
            assert!(
                result.is_ok(),
                "backend '{}' should accept cockroachdb engine, got: {:?}",
                backend_name,
                result.err()
            );
        }
    }

    #[test]
    fn test_get_backend_crdb_alias() {
        let result = get_backend("rust-sqlx", "crdb");
        assert!(result.is_ok(), "rust-sqlx should accept 'crdb' engine alias");
    }

    #[test]
    fn test_normalize_engine_duckdb() {
        assert_eq!(normalize_engine("duckdb"), "duckdb");
    }

    #[test]
    fn test_get_backend_duckdb_with_compatible_backends() {
        let duckdb_backends = [
            "python-duckdb",
            "typescript-duckdb",
            "go-database-sql",
            "java-jdbc",
            "kotlin-jdbc",
        ];
        for backend_name in &duckdb_backends {
            let result = get_backend(backend_name, "duckdb");
            assert!(
                result.is_ok(),
                "backend '{}' should accept duckdb engine, got: {:?}",
                backend_name,
                result.err()
            );
        }
    }

    #[test]
    fn test_get_backend_duckdb_rejected_by_pg_only() {
        let result = get_backend("rust-sqlx", "duckdb");
        assert!(result.is_err(), "rust-sqlx should reject duckdb engine");
    }

    /// The rewrite itself is covered in `scythe-core`; this pins the cleaning
    /// step in front of it.
    #[test]
    fn test_clean_sql_with_optional_cleans_then_rewrites() {
        let sql = "-- @optional status\nSELECT * FROM users WHERE status = $1;";
        let params = vec![param("status", 1)];
        let optional = ["status".to_string()];
        for dialect in [SqlDialect::PostgreSQL, SqlDialect::MySQL, SqlDialect::MsSql] {
            assert_eq!(
                clean_sql_with_optional_dialect(sql, dialect, &optional, &params),
                "SELECT * FROM users WHERE ($1 IS NULL OR status = $1)",
                "{dialect:?}"
            );
            assert_eq!(
                clean_sql_oneline_with_optional_dialect(sql, dialect, &optional, &params),
                "SELECT * FROM users WHERE ($1 IS NULL OR status = $1)",
                "{dialect:?}"
            );
        }
        assert_eq!(
            clean_sql_with_optional_pg(sql, &optional, &params),
            "SELECT * FROM users WHERE ($1::text IS NULL OR status = $1)"
        );
    }

    /// The cleaning and the rewrite read the same dialect: a MySQL `#` comment is
    /// stripped and never rewritten, a backtick identifier holding `--` survives
    /// and is wrapped whole.
    #[test]
    fn test_clean_sql_with_optional_dialect_reads_mysql_comments_and_identifiers() {
        let params = vec![param("status", 1)];
        let optional = ["status".to_string()];
        let sql = "SELECT `a -- b` FROM users WHERE `status` = $1 # AND status = $1\n";
        assert_eq!(
            clean_sql_with_optional_dialect(sql, SqlDialect::MySQL, &optional, &params),
            "SELECT `a -- b` FROM users WHERE ($1 IS NULL OR `status` = $1)"
        );
    }

    #[test]
    fn test_normalize_engine_mariadb() {
        assert_eq!(normalize_engine("mariadb"), "mariadb");
    }

    #[test]
    fn test_get_backend_mariadb_with_mysql_backends() {
        let mariadb_backends = [
            "rust-sqlx",
            "python-aiomysql",
            "typescript-mysql2",
            "go-database-sql",
            "java-jdbc",
            "java-r2dbc",
            "kotlin-jdbc",
            "kotlin-r2dbc",
            "csharp-mysqlconnector",
            "elixir-myxql",
            "ruby-mysql2",
            "ruby-trilogy",
            "php-pdo",
            "php-amphp",
        ];
        for backend_name in &mariadb_backends {
            let result = get_backend(backend_name, "mariadb");
            assert!(
                result.is_ok(),
                "backend '{}' should accept mariadb engine, got: {:?}",
                backend_name,
                result.err()
            );
        }
    }

    // -----------------------------------------------------------------
    // SQL lexer / rewriting tests.
    //
    // These pin down the behaviour of `clean_sql_dialect`,
    // `clean_sql_oneline_dialect` and `rewrite_placeholders` against the
    // dialect-aware lexer.
    // -----------------------------------------------------------------

    #[test]
    fn test_clean_sql_oneline_strips_mid_line_comment_but_keeps_rest_of_query() {
        let sql = "SELECT id, name\nFROM users\nWHERE id > $1 -- skip low ids\n  AND name IS NOT NULL;";
        let result = clean_sql_oneline_dialect(sql, SqlDialect::PostgreSQL);
        assert!(
            result.contains("AND name IS NOT NULL"),
            "mid-line comment must not swallow the rest of the query, got: {result:?}"
        );
        assert!(
            !result.contains("--"),
            "comment marker must be stripped, got: {result:?}"
        );
    }

    #[test]
    fn test_clean_sql_strips_mid_line_comment_but_keeps_rest_of_query() {
        let sql = "SELECT id\nFROM users\nWHERE id > $1 -- skip low ids\nAND active = true;";
        let result = clean_sql_dialect(sql, SqlDialect::PostgreSQL);
        assert!(result.contains("AND active = true"), "got: {result:?}");
        assert!(!result.contains("--"), "got: {result:?}");
    }

    #[test]
    fn test_clean_sql_preserves_double_dash_inside_single_quoted_string() {
        let sql = "SELECT * FROM t WHERE label = 'a -- not a comment' AND id = $1;";
        let result = clean_sql_oneline_dialect(sql, SqlDialect::PostgreSQL);
        assert!(result.contains("'a -- not a comment'"), "got: {result:?}");
        assert!(result.contains("id = $1"), "got: {result:?}");
    }

    #[test]
    fn test_clean_sql_preserves_double_dash_inside_double_quoted_identifier() {
        let sql = "SELECT \"weird--col\" FROM t WHERE id = $1;";
        let result = clean_sql_oneline_dialect(sql, SqlDialect::PostgreSQL);
        assert!(result.contains("\"weird--col\""), "got: {result:?}");
    }

    #[test]
    fn test_clean_sql_preserves_double_dash_inside_dollar_quoted_string() {
        let sql = "SELECT $$has -- inside$$ AS x FROM t WHERE id = $1;";
        let result = clean_sql_oneline_dialect(sql, SqlDialect::PostgreSQL);
        assert!(result.contains("$$has -- inside$$"), "got: {result:?}");
    }

    #[test]
    fn test_clean_sql_strips_nested_block_comments() {
        let sql = "SELECT id /* outer /* inner */ still outer */ FROM t WHERE id = $1;";
        let result = clean_sql_oneline_dialect(sql, SqlDialect::PostgreSQL);
        assert!(!result.contains("outer"), "got: {result:?}");
        assert!(!result.contains("inner"), "got: {result:?}");
        assert!(result.contains("SELECT id"), "got: {result:?}");
        assert!(result.contains("FROM t WHERE id = $1"), "got: {result:?}");
    }

    #[test]
    fn test_clean_sql_unterminated_block_comment_consumes_to_end_without_panicking() {
        let sql = "SELECT id FROM t /* oops forgot to close";
        let result = clean_sql_oneline_dialect(sql, SqlDialect::PostgreSQL);
        assert_eq!(result, "SELECT id FROM t");
    }

    #[test]
    fn test_clean_sql_drops_lines_that_are_only_a_header_comment() {
        // Regression guard: header comment lines (`-- @name ...`) must be
        // deleted entirely, not replaced by a blank line -- every generated
        // fixture depends on this.
        let sql = "-- @name Foo\n-- @returns :many\nSELECT id FROM t WHERE id = $1;";
        let result = clean_sql_dialect(sql, SqlDialect::PostgreSQL);
        assert_eq!(result, "SELECT id FROM t WHERE id = $1");
    }

    #[test]
    fn test_rewrite_placeholders_preserves_dollar_quoted_body() {
        let sql =
            "SELECT id FROM t WHERE body = $$literal -- not comment, ' quote, $1 not a placeholder$$ AND id = $2;";
        let result = rewrite_placeholders(sql, SqlDialect::PostgreSQL, |n| format!("@p{n}"));
        assert!(
            result.contains("$$literal -- not comment, ' quote, $1 not a placeholder$$"),
            "dollar-quoted body must survive untouched, got: {result:?}"
        );
        assert!(result.contains("id = @p2"), "got: {result:?}");
    }

    #[test]
    fn test_rewrite_placeholders_handles_escaped_single_quotes() {
        let sql = "SELECT id FROM t WHERE label = 'it''s $1 not a placeholder' AND id = $2;";
        let result = rewrite_placeholders(sql, SqlDialect::PostgreSQL, |n| format!("@p{n}"));
        assert!(result.contains("'it''s $1 not a placeholder'"), "got: {result:?}");
        assert!(result.contains("id = @p2"), "got: {result:?}");
    }

    #[test]
    fn test_rewrite_placeholders_preserves_jsonb_operators() {
        let sql = "SELECT id FROM docs WHERE data ? 'mykey' AND tags ?| array['a','b'] AND tags ?& array['a','b'] AND id = $1;";
        let result = rewrite_placeholders(sql, SqlDialect::PostgreSQL, |n| format!("@p{n}"));
        assert!(result.contains("data ? 'mykey'"), "got: {result:?}");
        assert!(result.contains("tags ?| array"), "got: {result:?}");
        assert!(result.contains("tags ?& array"), "got: {result:?}");
        assert!(result.contains("id = @p1"), "got: {result:?}");
    }

    /// A JSONB query with *zero* `$N` placeholders: `?`, `?|` and `?&` all
    /// survive under PostgreSQL.
    #[test]
    fn test_rewrite_placeholders_preserves_jsonb_multi_char_operators_with_zero_dollar_placeholders() {
        let sql = "SELECT * FROM docs WHERE data ? 'active' AND tags ?| ARRAY['a'] AND meta ?& ARRAY['b']";
        let result = rewrite_placeholders(sql, SqlDialect::PostgreSQL, |n| format!("${n}"));
        assert_eq!(result, sql);
    }

    #[test]
    fn test_rewrite_placeholders_preserves_geometry_operators() {
        let sql = "SELECT id FROM shapes WHERE line1 ?- line2 AND line1 ?-| line2 AND line1 ?|| line2 AND id = $1;";
        let result = rewrite_placeholders(sql, SqlDialect::PostgreSQL, |n| format!("@p{n}"));
        assert!(result.contains("line1 ?- line2"), "got: {result:?}");
        assert!(result.contains("line1 ?-| line2"), "got: {result:?}");
        assert!(result.contains("line1 ?|| line2"), "got: {result:?}");
        assert!(result.contains("id = @p1"), "got: {result:?}");
    }

    #[test]
    fn test_rewrite_placeholders_preserves_operators_mixed_with_dollar_placeholder() {
        let sql = "SELECT id FROM docs WHERE tags ?| ARRAY['a'] AND doc @? '$.a' AND id = $1;";
        let result = rewrite_placeholders(sql, SqlDialect::PostgreSQL, |n| format!("@p{n}"));
        assert!(result.contains("tags ?| ARRAY['a']"), "got: {result:?}");
        assert!(result.contains("doc @? '$.a'"), "got: {result:?}");
        assert!(result.contains("id = @p1"), "got: {result:?}");
    }

    #[test]
    fn test_rewrite_placeholders_number_boundary() {
        let sql = "SELECT $1, $10, $1x";
        let result = rewrite_placeholders(sql, SqlDialect::PostgreSQL, |n| format!("P{n}"));
        assert_eq!(result, "SELECT P1, P10, P1x");
    }

    #[test]
    fn test_rewrite_placeholders_ignores_question_mark_inside_string_literal() {
        let sql = "SELECT id FROM t WHERE note = 'is this a question?' AND age > ?;";
        let result = rewrite_placeholders(sql, SqlDialect::SQLite, |n| format!("${n}"));
        assert!(result.contains("'is this a question?'"), "got: {result:?}");
        assert!(result.contains("age > $1"), "got: {result:?}");
    }

    #[test]
    fn test_clean_sql_handles_non_ascii_in_comment_and_string() {
        let sql = "SELECT name -- 名前を取得 comment\nFROM t WHERE label = 'héllo wörld' AND id = $1;";
        let result = clean_sql_oneline_dialect(sql, SqlDialect::PostgreSQL);
        assert!(!result.contains('名'), "got: {result:?}");
        assert!(result.contains("'héllo wörld'"), "got: {result:?}");
        assert!(result.contains("id = $1"), "got: {result:?}");
    }

    #[test]
    fn test_clean_sql_handles_crlf_line_endings() {
        let sql = "SELECT id\r\nFROM users\r\n-- a comment\r\nWHERE id = $1;";
        let result = clean_sql_dialect(sql, SqlDialect::PostgreSQL);
        assert!(!result.contains('\r'), "got: {result:?}");
        assert!(!result.contains("-- a comment"), "got: {result:?}");
        assert_eq!(result, "SELECT id\nFROM users\nWHERE id = $1");
    }

    // -----------------------------------------------------------------
    // Dialect-aware tokenizer / placeholder tests (board #148, GH #149).
    //
    // These exercise `rewrite_placeholders_indexed`, `clean_sql_dialect` and
    // `clean_sql_oneline_dialect` directly, the dialect-driven entry points
    // every backend uses.
    // -----------------------------------------------------------------

    /// Under `SqlDialect::PostgreSQL` a bare `?` is the JSONB key-existence
    /// operator, never a placeholder, even in a query with no `$N` at all: the
    /// text is left untouched and no occurrence is recorded.
    #[test]
    fn test_bare_question_mark_is_never_a_placeholder_under_postgresql_even_with_zero_dollar_placeholders() {
        let sql = "SELECT * FROM docs WHERE data ? 'active'";

        let (new_result, occurrences) = rewrite_placeholders_indexed(sql, SqlDialect::PostgreSQL, |n| format!("${n}"));
        assert_eq!(
            new_result, sql,
            "dialect-driven rewrite must leave the JSONB operator untouched"
        );
        assert!(
            occurrences.is_empty(),
            "no placeholder was ever present; got: {occurrences:?}"
        );
    }

    /// Same bare `?`, but under a dialect that genuinely uses it as a
    /// positional placeholder -- proving the decision is dialect-driven, not
    /// "always leave `?` alone now".
    #[test]
    fn test_bare_question_mark_is_a_placeholder_under_mysql() {
        let sql = "SELECT * FROM docs WHERE data ? 'active'";
        let (result, occurrences) = rewrite_placeholders_indexed(sql, SqlDialect::MySQL, |n| format!("${n}"));
        assert_eq!(result, "SELECT * FROM docs WHERE data $1 'active'");
        assert_eq!(occurrences, vec![1]);
    }

    const BARE_QUESTION_DIALECTS: [SqlDialect; 5] = [
        SqlDialect::MySQL,
        SqlDialect::SQLite,
        SqlDialect::MsSql,
        SqlDialect::Oracle,
        SqlDialect::Snowflake,
    ];

    /// Where bare `?` is the placeholder syntax, `?-1`, `?||'x'`, `?|`, `?&`
    /// and `LIMIT ?` are a placeholder next to an ordinary operator or
    /// keyword; the PostgreSQL operator reading does not exist there.
    #[test]
    fn test_question_mark_before_operator_characters_is_a_placeholder_where_bare_question_mark_is_one() {
        let cases = [
            ("SELECT id FROM t WHERE a = ?-1", "SELECT id FROM t WHERE a = $1-1"),
            (
                "SELECT id FROM t WHERE name = ?||'x'",
                "SELECT id FROM t WHERE name = $1||'x'",
            ),
            ("SELECT id FROM t WHERE a = ?| b", "SELECT id FROM t WHERE a = $1| b"),
            ("SELECT id FROM t WHERE a = ?& b", "SELECT id FROM t WHERE a = $1& b"),
            ("SELECT id FROM t LIMIT ?", "SELECT id FROM t LIMIT $1"),
        ];
        for dialect in BARE_QUESTION_DIALECTS {
            for (sql, expected) in cases {
                let (result, occurrences) = rewrite_placeholders_indexed(sql, dialect, |n| format!("${n}"));
                assert_eq!(result, expected, "{dialect:?}: {sql}");
                assert_eq!(occurrences, vec![1], "{dialect:?}: {sql}");
            }
        }
    }

    /// The same text under PostgreSQL is the JSONB/geometric operator, left
    /// byte-for-byte with no occurrence recorded.
    #[test]
    fn test_question_mark_operators_are_left_untouched_under_postgresql() {
        for sql in [
            "SELECT id FROM t WHERE a = ?-1",
            "SELECT id FROM t WHERE name = ?||'x'",
            "SELECT id FROM t WHERE a ?| b AND c ?& d AND e ?-| f AND g @? h",
        ] {
            let (result, occurrences) = rewrite_placeholders_indexed(sql, SqlDialect::PostgreSQL, |n| format!("${n}"));
            assert_eq!(result, sql);
            assert_eq!(occurrences, Vec::<u32>::new(), "{sql}");
        }
    }

    /// A numbered `?1` is not a bare placeholder: codegen cannot number it
    /// consistently with `$N`, so it is copied verbatim and every later `?`
    /// keeps its own count. The analyzer rejects such a query before any
    /// backend renders it (`analyzer::placeholders`).
    #[test]
    fn test_question_mark_with_a_digit_is_not_rewritten_as_a_bare_placeholder() {
        for dialect in BARE_QUESTION_DIALECTS {
            let (result, occurrences) =
                rewrite_placeholders_indexed("WHERE a = ?1 AND b = ?", dialect, |n| format!("${n}"));
            assert_eq!(result, "WHERE a = ?1 AND b = $1", "{dialect:?}");
            assert_eq!(occurrences, vec![1], "{dialect:?}");
        }
    }

    /// `/* a /* b */ SELECT 1`: PostgreSQL and MSSQL nest block comments, so
    /// the comment never closes; everywhere else it ends at the first `*/`
    /// and `SELECT 1` is live SQL.
    #[test]
    fn test_clean_sql_block_comment_nesting_follows_the_dialect() {
        let sql = "/* a /* b */ SELECT 1";
        for (dialect, expected) in [
            (SqlDialect::PostgreSQL, ""),
            (SqlDialect::MsSql, ""),
            (SqlDialect::MySQL, "SELECT 1"),
            (SqlDialect::SQLite, "SELECT 1"),
            (SqlDialect::Oracle, "SELECT 1"),
            (SqlDialect::Snowflake, "SELECT 1"),
        ] {
            assert_eq!(clean_sql_oneline_dialect(sql, dialect), expected, "{dialect:?}");
            assert_eq!(clean_sql_dialect(sql, dialect), expected, "{dialect:?}");
        }
    }

    /// GH #149: `$2` declared before `$1` in the SQL text must report its
    /// own position at each occurrence, in textual order -- this is what lets
    /// a backend bind per SQL-text occurrence instead of assuming declaration
    /// order.
    #[test]
    fn test_rewrite_placeholders_indexed_returns_positions_in_textual_order_out_of_order() {
        let (result, occurrences) =
            rewrite_placeholders_indexed("WHERE b = $2 AND a = $1", SqlDialect::PostgreSQL, |_| "?".to_string());
        assert_eq!(result, "WHERE b = ? AND a = ?");
        assert_eq!(occurrences, vec![2, 1]);
    }

    /// GH #149: a repeated `$1` must report position `1` twice, once per
    /// occurrence -- not collapse to a single entry the way a per-declared-
    /// parameter bind loop would.
    #[test]
    fn test_rewrite_placeholders_indexed_repeated_placeholder_reports_one_occurrence_per_use() {
        let (result, occurrences) =
            rewrite_placeholders_indexed("WHERE a = $1 OR b = $1", SqlDialect::PostgreSQL, |_| "?".to_string());
        assert_eq!(result, "WHERE a = ? OR b = ?");
        assert_eq!(occurrences, vec![1, 1]);
    }

    /// A MySQL backtick-quoted identifier containing a bare `?` must not have
    /// the `?` inside it rewritten, and the identifier's own characters must not
    /// desynchronize the *later* placeholder's number.
    #[test]
    fn test_mysql_backtick_identifier_is_not_corrupted_by_bare_question_mark() {
        let sql = "SELECT `a?b` FROM t WHERE c = ?";
        let (result, occurrences) = rewrite_placeholders_indexed(sql, SqlDialect::MySQL, |n| format!("[P{n}]"));
        assert_eq!(result, "SELECT `a?b` FROM t WHERE c = [P1]");
        assert_eq!(occurrences, vec![1]);
    }

    /// The same for an MSSQL `[bracketed]` identifier.
    #[test]
    fn test_mssql_bracket_identifier_is_not_corrupted_by_bare_question_mark() {
        let sql = "SELECT [a?b] FROM t WHERE c = ?";
        let (result, occurrences) = rewrite_placeholders_indexed(sql, SqlDialect::MsSql, |n| format!("[P{n}]"));
        assert_eq!(result, "SELECT [a?b] FROM t WHERE c = [P1]");
        assert_eq!(occurrences, vec![1]);
    }

    /// A MySQL backtick identifier containing `-- ` must not be read as opening
    /// a line comment.
    #[test]
    fn test_clean_sql_dialect_mysql_backtick_preserves_double_dash_inside() {
        let sql = "SELECT `a -- b` FROM t";
        assert_eq!(clean_sql_dialect(sql, SqlDialect::MySQL), sql);
    }

    /// The same for an MSSQL `[bracketed]` identifier.
    #[test]
    fn test_clean_sql_dialect_mssql_bracket_preserves_double_dash_inside() {
        let sql = "SELECT [a -- b] FROM t";
        assert_eq!(clean_sql_dialect(sql, SqlDialect::MsSql), sql);
    }

    /// Under `SqlDialect::MySQL` a `#` line comment is stripped like `--`.
    #[test]
    fn test_clean_sql_dialect_mysql_hash_comment_is_stripped() {
        let sql = "SELECT 1 # note\nFROM t";
        // Stripping a trailing comment keeps the space that preceded it.
        assert_eq!(clean_sql_dialect(sql, SqlDialect::MySQL), "SELECT 1 \nFROM t");
    }

    /// The oneline variant of the `#` test above.
    #[test]
    fn test_clean_sql_oneline_dialect_mysql_hash_comment_is_stripped() {
        let sql = "SELECT 1 # note\nFROM t";
        assert_eq!(clean_sql_oneline_dialect(sql, SqlDialect::MySQL), "SELECT 1  FROM t");
    }

    /// PostgreSQL's `#>`/`#>>` JSON operators survive untouched under
    /// `SqlDialect::PostgreSQL`, where `#` is not a comment.
    #[test]
    fn test_clean_sql_dialect_postgresql_hash_is_not_a_comment() {
        let sql = "SELECT data #> '{a,b}' AS x FROM t";
        assert_eq!(clean_sql_dialect(sql, SqlDialect::PostgreSQL), sql);
    }
}
