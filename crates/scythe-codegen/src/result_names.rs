//! Aliases for the result columns a by-name backend would otherwise not find in the row.

use scythe_core::analyzer::{AnalyzedQuery, ResultColumn, alias_result_columns};
use scythe_core::dialect::SqlDialect;
use scythe_core::errors::ScytheError;

use crate::backend_trait::CodegenBackend;
use crate::backends::typescript_oracledb::oracle_row_key;

/// The backends whose generated code reads a column by its name. `rust-sqlx` does too, and aliases
/// its columns itself; every other backend reads by position.
const READ_BY_NAME: [&str; 12] = [
    "java-jdbc",
    "java-r2dbc",
    "kotlin-exposed",
    "kotlin-jdbc",
    "kotlin-r2dbc",
    "php-amphp",
    "php-pdo",
    "python-asyncpg",
    "python-snowflake",
    "ruby-mysql2",
    "ruby-pg",
    "ruby-tiny-tds",
];

fn reads_by_name(backend: &str) -> bool {
    READ_BY_NAME.contains(&backend)
        || backend.starts_with("typescript-")
        || backend.starts_with("javascript-")
        || matches!(backend, "rust-tiberius" | "rust-tokio-postgres")
}

/// `analyzed` with an alias on each result column the database would name otherwise than the
/// generated code reads it: an unnamed expression (`a || b` is `?column?` on PostgreSQL), or a
/// column sharing its name with another. `None` where the statement needs none.
pub(crate) fn with_named_result_columns(
    analyzed: &AnalyzedQuery,
    backend: &dyn CodegenBackend,
) -> Result<Option<AnalyzedQuery>, ScytheError> {
    if !reads_by_name(backend.name()) {
        return Ok(None);
    }
    let dialect = backend.sql_dialect();
    let engine = backend.manifest().backend.engine.as_str();
    // ~keep Oracle upper-cases an unquoted name, and the generated code reads it that way.
    let keys: Vec<String> = analyzed
        .columns
        .iter()
        .map(|column| match dialect {
            SqlDialect::Oracle => oracle_row_key(&column.name),
            _ => column.name.clone(),
        })
        .collect();
    let outputs: Vec<ResultColumn<'_>> = analyzed
        .columns
        .iter()
        .zip(&keys)
        .map(|(column, key)| ResultColumn {
            name: &column.name,
            alias: column.origin.renamed_from.is_some().then(|| key.clone()),
            unnamed_alias: Some(key.clone()),
            shadows_input: column.shadows_input,
            source_name: column.origin.renamed_from.as_deref().unwrap_or(&column.name),
            wildcard: column
                .origin
                .wildcard
                .as_ref()
                .map(|(item, source)| (*item, source.as_str())),
        })
        .collect();
    match alias_result_columns(
        &analyzed.sql,
        dialect,
        engine == "redshift",
        engine == "duckdb",
        &outputs,
    ) {
        Ok(sql) => Ok(sql.map(|sql| {
            let mut named = analyzed.clone();
            named.sql = sql;
            named
        })),
        Err(name) => Err(ScytheError::type_mismatch(format!(
            "query \"{}\": {} has to select column \"{name}\" under another name, and the statement refers to it \
             where the reference cannot be rewritten; repeat the expression there instead",
            analyzed.name,
            backend.name()
        ))),
    }
}

#[cfg(test)]
mod tests {
    use scythe_core::analyzer::analyze;
    use scythe_core::catalog::Catalog;
    use scythe_core::parser::parse_query_with_dialect;

    use super::*;
    use crate::{generate_with_backend, get_backend};

    /// A backend missing from the by-name list would read a key the row does not have.
    #[test]
    fn no_backend_left_out_of_the_list_reads_an_unnamed_column_by_name() {
        let engines = [
            "postgresql",
            "mysql",
            "sqlite",
            "duckdb",
            "mssql",
            "oracle",
            "snowflake",
        ];
        let mut checked = 0;
        for name in crate::tests::ALL_BACKEND_NAMES {
            for engine in engines {
                let Ok(backend) = get_backend(name, engine) else {
                    continue;
                };
                if reads_by_name(backend.name()) {
                    continue;
                }
                let dialect = backend.sql_dialect();
                let catalog = Catalog::from_ddl_with_dialect(&["CREATE TABLE t (v VARCHAR(10) NOT NULL);"], &dialect)
                    .expect("schema");
                let source = "-- @name Q\n-- @returns :many\nSELECT 1 FROM t;";
                let query = parse_query_with_dialect(source, &dialect).expect("query");
                let analyzed = analyze(&catalog, &query).expect("analyze");
                let code = generate_with_backend(&analyzed, &*backend).expect("generate");
                let function = code.query_fn.unwrap_or_default();
                checked += 1;
                for read in ["\"unknown\"", "'unknown'", "\"UNKNOWN\""] {
                    assert!(!function.contains(read), "{name} {engine}:\n{function}");
                }
            }
        }
        assert!(checked >= 20, "only {checked} combinations ran");
    }
}
