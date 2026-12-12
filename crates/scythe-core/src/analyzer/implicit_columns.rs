//! Columns a dialect provides without declaring them: SQLite's `rowid`, the
//! PostgreSQL system columns.

use crate::catalog::Catalog;
use crate::dialect::{SqlDialect, is_postgresql_engine};

use super::types::ScopeColumn;

/// SQLite's aliases of the row id, an `INTEGER` that is never NULL.
const SQLITE_ROWID_ALIASES: [&str; 3] = ["rowid", "_rowid_", "oid"];

/// The PostgreSQL system columns as `(name, SQL type, neutral type)`. `tid`
/// has no numeric value, so it is text; the other types are unsigned 32-bit
/// integers, which only `int64` holds.
const POSTGRES_SYSTEM_COLUMNS: [(&str, &str, &str); 6] = [
    ("tableoid", "oid", "int64"),
    ("ctid", "tid", "string"),
    ("xmin", "xid", "int64"),
    ("xmax", "xid", "int64"),
    ("cmin", "cid", "int64"),
    ("cmax", "cid", "int64"),
];

/// The implicit columns of the base table `table_name` of `catalog`.
///
/// Empty for a relation the engine gives none (see
/// [`crate::catalog::Table::has_implicit_columns`]) and for engines that share
/// PostgreSQL's dialect but not its system columns (DuckDB, Redshift,
/// CockroachDB). PostgreSQL's `oid` is not provided: a table has one only with
/// the `WITH OIDS` option PostgreSQL 12 removed.
pub(super) fn implicit_columns_of(catalog: &Catalog, table_name: &str) -> Vec<ScopeColumn> {
    let Some(table) = catalog.get_table(table_name) else {
        return Vec::new();
    };
    if !table.has_implicit_columns {
        return Vec::new();
    }
    match catalog.dialect() {
        SqlDialect::SQLite => SQLITE_ROWID_ALIASES
            .iter()
            .map(|name| ScopeColumn::from_catalog(*name, "integer", "int64", false, false))
            .collect(),
        SqlDialect::PostgreSQL if catalog.engine().is_none_or(provides_system_columns) => POSTGRES_SYSTEM_COLUMNS
            .iter()
            .map(|(name, sql_type, neutral)| ScopeColumn::from_catalog(*name, *sql_type, *neutral, false, false))
            .collect(),
        _ => Vec::new(),
    }
}

fn provides_system_columns(engine: &str) -> bool {
    is_postgresql_engine(engine) && engine != "cockroachdb" && engine != "crdb"
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(catalog: &Catalog, table: &str) -> Vec<String> {
        implicit_columns_of(catalog, table)
            .into_iter()
            .map(|c| c.name)
            .collect()
    }

    #[test]
    fn sqlite_tables_have_the_rowid_aliases_unless_without_rowid() {
        let catalog = Catalog::from_ddl_with_dialect(
            &[
                "CREATE TABLE docs (v INTEGER);",
                "CREATE TABLE kv (k TEXT PRIMARY KEY, v TEXT) WITHOUT ROWID;",
                "CREATE VIEW doc_values AS SELECT v FROM docs;",
            ],
            &SqlDialect::SQLite,
        )
        .unwrap();
        assert_eq!(names(&catalog, "docs"), ["rowid", "_rowid_", "oid"]);
        assert!(names(&catalog, "kv").is_empty());
        assert!(names(&catalog, "doc_values").is_empty());
        assert!(names(&catalog, "missing").is_empty());
    }

    #[test]
    fn postgres_tables_have_the_system_columns_with_their_types() {
        let catalog = Catalog::from_ddl(&[
            "CREATE TABLE docs (v INTEGER);",
            "CREATE VIEW doc_values AS SELECT v FROM docs;",
        ])
        .unwrap();
        let columns: Vec<(String, String, String)> = implicit_columns_of(&catalog, "docs")
            .into_iter()
            .map(|c| (c.name, c.sql_type, c.neutral_type))
            .collect();
        let expected = [
            ("tableoid", "oid", "int64"),
            ("ctid", "tid", "string"),
            ("xmin", "xid", "int64"),
            ("xmax", "xid", "int64"),
            ("cmin", "cid", "int64"),
            ("cmax", "cid", "int64"),
        ]
        .map(|(name, sql_type, neutral)| (name.to_string(), sql_type.to_string(), neutral.to_string()));
        assert_eq!(columns, expected);
        assert!(names(&catalog, "doc_values").is_empty());
    }

    #[test]
    fn materialized_views_have_the_system_columns_and_plain_views_none() {
        let catalog = Catalog::from_ddl(&[
            "CREATE TABLE docs (v INTEGER);",
            "CREATE VIEW doc_values AS SELECT v FROM docs;",
            "CREATE MATERIALIZED VIEW doc_snapshot AS SELECT v FROM docs;",
        ])
        .unwrap();
        assert_eq!(
            names(&catalog, "doc_snapshot"),
            ["tableoid", "ctid", "xmin", "xmax", "cmin", "cmax"]
        );
        assert!(names(&catalog, "doc_values").is_empty());
    }

    #[test]
    fn engines_without_the_system_columns_and_other_dialects_have_none() {
        for engine in ["duckdb", "redshift", "cockroachdb"] {
            let catalog = Catalog::from_ddl(&["CREATE TABLE docs (v INTEGER);"])
                .unwrap()
                .with_engine(engine);
            assert!(names(&catalog, "docs").is_empty(), "{engine}");
        }
        for dialect in [
            SqlDialect::MySQL,
            SqlDialect::MsSql,
            SqlDialect::Oracle,
            SqlDialect::Snowflake,
        ] {
            let catalog = Catalog::from_ddl_with_dialect(&["CREATE TABLE docs (v INTEGER);"], &dialect).unwrap();
            assert!(names(&catalog, "docs").is_empty(), "{dialect:?}");
        }
    }
}

#[cfg(test)]
mod analysis_tests {
    use crate::analyzer::analyze;
    use crate::catalog::Catalog;
    use crate::dialect::SqlDialect;
    use crate::errors::{ErrorCode, ScytheError};
    use crate::parser::parse_query_with_dialect;

    const SQLITE_DDL: [&str; 5] = [
        "CREATE TABLE docs (v INTEGER);",
        "CREATE TABLE kv (k TEXT PRIMARY KEY, v TEXT) WITHOUT ROWID;",
        "CREATE TABLE labelled (rowid TEXT NOT NULL, v INTEGER);",
        "CREATE VIEW doc_values AS SELECT v FROM docs;",
        "CREATE TABLE other (v INTEGER);",
    ];
    const POSTGRES_DDL: [&str; 3] = [
        "CREATE TABLE docs (v INTEGER NOT NULL);",
        "CREATE VIEW doc_values AS SELECT v FROM docs;",
        "CREATE MATERIALIZED VIEW doc_snapshot AS SELECT v FROM docs;",
    ];

    /// `(name, neutral type, nullable)` of each output column.
    fn outputs(dialect: SqlDialect, ddl: &[&str], sql: &str) -> Result<Vec<(String, String, bool)>, ScytheError> {
        let catalog = Catalog::from_ddl_with_dialect(ddl, &dialect).unwrap();
        let query = parse_query_with_dialect(&format!("-- @name Q\n-- @returns :many\n{sql}"), &dialect).unwrap();
        analyze(&catalog, &query).map(|analyzed| {
            analyzed
                .columns
                .into_iter()
                .map(|c| (c.name, c.neutral_type, c.nullable))
                .collect()
        })
    }

    fn column(name: &str, neutral: &str) -> (String, String, bool) {
        (name.to_string(), neutral.to_string(), false)
    }

    fn nullable(name: &str, neutral: &str) -> (String, String, bool) {
        (name.to_string(), neutral.to_string(), true)
    }

    #[test]
    fn sqlite_rowid_aliases_resolve_as_non_null_integers() {
        let cases = [
            ("SELECT rowid FROM docs;", vec![column("rowid", "int64")]),
            ("SELECT _rowid_ FROM docs;", vec![column("_rowid_", "int64")]),
            ("SELECT oid FROM docs;", vec![column("oid", "int64")]),
            ("SELECT d.rowid FROM docs d;", vec![column("rowid", "int64")]),
            ("SELECT docs.rowid FROM docs;", vec![column("rowid", "int64")]),
            (
                "SELECT rowid, v FROM docs WHERE rowid > 3;",
                vec![column("rowid", "int64"), nullable("v", "int64")],
            ),
        ];
        for (sql, expected) in cases {
            assert_eq!(
                outputs(SqlDialect::SQLite, &SQLITE_DDL, sql).unwrap(),
                expected,
                "{sql}"
            );
        }
    }

    #[test]
    fn sqlite_rowid_resolves_in_update_and_delete() {
        for sql in [
            "UPDATE docs SET v = rowid;",
            "UPDATE docs SET v = 1 WHERE rowid = 3;",
            "DELETE FROM docs WHERE rowid = 3;",
        ] {
            outputs(SqlDialect::SQLite, &SQLITE_DDL, sql).unwrap_or_else(|err| panic!("{sql}: {err}"));
        }
    }

    #[test]
    fn select_star_never_expands_implicit_columns() {
        let sqlite = outputs(SqlDialect::SQLite, &SQLITE_DDL, "SELECT * FROM docs;").unwrap();
        assert_eq!(sqlite, vec![nullable("v", "int64")]);
        let postgres = outputs(SqlDialect::PostgreSQL, &POSTGRES_DDL, "SELECT * FROM docs;").unwrap();
        assert_eq!(postgres, vec![column("v", "int32")]);
    }

    #[test]
    fn sqlite_rowid_is_rejected_where_the_table_has_none() {
        for sql in [
            "SELECT rowid FROM kv;",
            "SELECT rowid FROM doc_values;",
            "SELECT rowid FROM (SELECT v FROM docs) sub;",
            "WITH c AS (SELECT v FROM docs) SELECT rowid FROM c;",
            "SELECT ctid FROM docs;",
        ] {
            let err = outputs(SqlDialect::SQLite, &SQLITE_DDL, sql).expect_err(sql);
            assert_eq!(err.code, ErrorCode::UnknownColumn, "{sql}: {err}");
        }
    }

    #[test]
    fn declared_column_is_never_shadowed_by_an_implicit_one() {
        let cases = [
            ("SELECT rowid FROM labelled;", "string"),
            (
                "SELECT labelled.rowid FROM labelled JOIN docs ON docs.v = labelled.v;",
                "string",
            ),
            (
                "SELECT docs.rowid FROM labelled JOIN docs ON docs.v = labelled.v;",
                "int64",
            ),
        ];
        for (sql, neutral) in cases {
            assert_eq!(
                outputs(SqlDialect::SQLite, &SQLITE_DDL, sql).unwrap(),
                vec![column("rowid", neutral)],
                "{sql}"
            );
        }
    }

    #[test]
    fn bare_name_declared_in_one_source_and_implicit_in_another_is_ambiguous() {
        let err = outputs(
            SqlDialect::SQLite,
            &SQLITE_DDL,
            "SELECT rowid FROM labelled JOIN docs ON docs.v = labelled.v;",
        )
        .expect_err("labelled declares rowid and docs provides it implicitly");
        assert_eq!(err.code, ErrorCode::AmbiguousColumn, "{err}");
    }

    #[test]
    fn sqlite_implicit_names_match_case_insensitively_even_when_quoted() {
        for sql in [
            "SELECT \"ROWID\" FROM docs;",
            "SELECT \"_RowId_\" FROM docs;",
            "SELECT d.\"Oid\" FROM docs d;",
            "SELECT RowId FROM docs;",
        ] {
            let types: Vec<(String, bool)> = outputs(SqlDialect::SQLite, &SQLITE_DDL, sql)
                .unwrap_or_else(|err| panic!("{sql}: {err}"))
                .into_iter()
                .map(|(_, neutral, nullable)| (neutral, nullable))
                .collect();
            assert_eq!(types, vec![("int64".to_string(), false)], "{sql}");
        }
    }

    #[test]
    fn unqualified_rowid_over_two_tables_is_ambiguous() {
        let err = outputs(
            SqlDialect::SQLite,
            &SQLITE_DDL,
            "SELECT rowid FROM docs JOIN other ON other.v = docs.v;",
        )
        .expect_err("two sources provide rowid");
        assert_eq!(err.code, ErrorCode::AmbiguousColumn, "{err}");
        assert_eq!(
            outputs(
                SqlDialect::SQLite,
                &SQLITE_DDL,
                "SELECT docs.rowid FROM docs JOIN other ON other.v = docs.v;"
            )
            .unwrap(),
            vec![column("rowid", "int64")],
        );
    }

    #[test]
    fn postgres_system_columns_resolve_with_their_types() {
        let cases = [
            ("SELECT ctid FROM docs;", vec![column("ctid", "string")]),
            ("SELECT xmin FROM docs;", vec![column("xmin", "int64")]),
            ("SELECT xmax FROM docs;", vec![column("xmax", "int64")]),
            ("SELECT cmin FROM docs;", vec![column("cmin", "int64")]),
            ("SELECT cmax FROM docs;", vec![column("cmax", "int64")]),
            ("SELECT tableoid FROM docs;", vec![column("tableoid", "int64")]),
            (
                "SELECT d.ctid, d.v FROM docs d;",
                vec![column("ctid", "string"), column("v", "int32")],
            ),
        ];
        for (sql, expected) in cases {
            assert_eq!(
                outputs(SqlDialect::PostgreSQL, &POSTGRES_DDL, sql).unwrap(),
                expected,
                "{sql}"
            );
        }
    }

    #[test]
    fn postgres_materialized_views_expose_the_system_columns() {
        let cases = [
            ("SELECT ctid FROM doc_snapshot;", column("ctid", "string")),
            ("SELECT xmin FROM doc_snapshot;", column("xmin", "int64")),
            ("SELECT tableoid FROM doc_snapshot;", column("tableoid", "int64")),
        ];
        for (sql, expected) in cases {
            assert_eq!(
                outputs(SqlDialect::PostgreSQL, &POSTGRES_DDL, sql).unwrap(),
                vec![expected],
                "{sql}"
            );
        }
    }

    #[test]
    fn postgres_system_column_names_are_case_sensitive_when_quoted() {
        let err = outputs(SqlDialect::PostgreSQL, &POSTGRES_DDL, "SELECT \"CTID\" FROM docs;")
            .expect_err("a quoted PostgreSQL identifier keeps its case");
        assert_eq!(err.code, ErrorCode::UnknownColumn, "{err}");
        assert_eq!(
            outputs(SqlDialect::PostgreSQL, &POSTGRES_DDL, "SELECT CTID FROM docs;").unwrap(),
            vec![column("ctid", "string")],
        );
    }

    #[test]
    fn postgres_system_columns_are_rejected_on_views_and_for_rowid() {
        for sql in [
            "SELECT ctid FROM doc_values;",
            "SELECT rowid FROM docs;",
            "SELECT oid FROM docs;",
        ] {
            let err = outputs(SqlDialect::PostgreSQL, &POSTGRES_DDL, sql).expect_err(sql);
            assert_eq!(err.code, ErrorCode::UnknownColumn, "{sql}: {err}");
        }
    }
}
