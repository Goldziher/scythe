//! Matcher `"column_type_disallowed"` — SC-MIG10 prefer-bigint-over-int,
//! SC-MIG11 prefer-text-over-varchar, SC-MIG12 prefer-timestamptz,
//! SC-MIG13 prefer-identity-over-serial.
//!
//! Reads `matcher_args.disallowed` (array of lowercase type strings) and
//! `matcher_args.suggested` (string). Fires when a column's type, after
//! lowercasing, either exactly matches a disallowed entry or starts with a
//! disallowed entry followed by `(` (for parameterised types such as
//! `varchar(n)`). A type qualified with the `pg_catalog` schema
//! (`pg_catalog.json`, `"pg_catalog"."json"`) is compared without it, and the
//! identifiers of a type name are compared as PostgreSQL folds them (a quoted
//! `"JSON"` is a different type from `json`); `actual_type` keeps the type as
//! written.
//!
//! Walks columns in:
//! - `Statement::CreateTable` — iterates `columns`.
//! - `Statement::AlterTable` — iterates `AddColumn` operations, and with
//!   `matcher_args.include_type_changes = true` the `ALTER COLUMN ... TYPE`
//!   operations too.
//!
//! With `matcher_args.include_array_elements = true` an array column is judged
//! by its element type as well (`json[]` against `json`); `actual_type` is the
//! column's type as written.
//!
//! Emits one hit per offending column with bindings `table`, `column`,
//! `actual_type`, and `suggested_type`.
//!
//! Migration-safety motivation: certain column type choices impose hidden
//! risks — 32-bit integer overflow, write-blocking length changes, naive
//! timestamp timezone shifts, and non-standard sequence shorthand. Each
//! SC-MIG10..13 rule passes a `disallowed` list targeting one risk class.

use sqlparser::ast::{
    AlterColumnOperation, AlterTableOperation, ArrayElemTypeDef, DataType, Ident, ObjectNamePart, Statement,
};

use crate::audit::registry::MatcherHit;
use crate::types::LintContext;

const INCLUDE_ARRAY_ELEMENTS: &str = "include_array_elements";
const INCLUDE_TYPE_CHANGES: &str = "include_type_changes";
const PG_CATALOG_SCHEMA: &str = "pg_catalog";

pub fn match_column_type_disallowed(ctx: &LintContext<'_>, args: &toml::Table) -> Vec<MatcherHit> {
    let disallowed = read_string_list(args, "disallowed");
    if disallowed.is_empty() {
        return Vec::new();
    }
    let suggested = args.get("suggested").and_then(|v| v.as_str()).unwrap_or("");
    let array_elements = read_flag(args, INCLUDE_ARRAY_ELEMENTS);
    let (table, columns) = declared_columns(ctx.stmt, read_flag(args, INCLUDE_TYPE_CHANGES));
    columns
        .into_iter()
        .filter_map(|(column, data_type)| {
            let actual = data_type.to_string().to_ascii_lowercase();
            let element = if array_elements { element_type(data_type) } else { None };
            let flagged = is_disallowed(&type_key(data_type), &disallowed)
                || element.is_some_and(|element| is_disallowed(&type_key(element), &disallowed));
            flagged.then(|| {
                let mut hit = MatcherHit::empty();
                hit.bindings.insert("table".to_string(), table.clone());
                hit.bindings.insert("column".to_string(), column.value.clone());
                hit.bindings.insert("actual_type".to_string(), actual);
                hit.bindings.insert("suggested_type".to_string(), suggested.to_string());
                hit
            })
        })
        .collect()
}

/// The table `stmt` declares columns of, and each column with its type.
fn declared_columns(stmt: &Statement, type_changes: bool) -> (String, Vec<(&Ident, &DataType)>) {
    match stmt {
        Statement::CreateTable(create) => (
            create.name.to_string(),
            create.columns.iter().map(|col| (&col.name, &col.data_type)).collect(),
        ),
        Statement::AlterTable(alter) => (
            alter.name.to_string(),
            alter
                .operations
                .iter()
                .filter_map(|operation| match operation {
                    AlterTableOperation::AddColumn { column_def, .. } => {
                        Some((&column_def.name, &column_def.data_type))
                    }
                    AlterTableOperation::AlterColumn {
                        column_name,
                        op: AlterColumnOperation::SetDataType { data_type, .. },
                    } if type_changes => Some((column_name, data_type)),
                    _ => None,
                })
                .collect(),
        ),
        _ => (String::new(), Vec::new()),
    }
}

/// The innermost element type of an array type (`json` of `json[][]`).
fn element_type(data_type: &DataType) -> Option<&DataType> {
    match data_type {
        DataType::Array(
            ArrayElemTypeDef::SquareBracket(inner, _)
            | ArrayElemTypeDef::AngleBracket(inner)
            | ArrayElemTypeDef::Parenthesis(inner)
            | ArrayElemTypeDef::ParenthesisNotNull(inner)
            | ArrayElemTypeDef::Qualified(inner, _),
        ) => Some(element_type(inner).unwrap_or(inner)),
        _ => None,
    }
}

fn read_flag(args: &toml::Table, key: &str) -> bool {
    args.get(key).and_then(toml::Value::as_bool).unwrap_or(false)
}

/// The name PostgreSQL resolves `data_type` to, for comparison with the
/// disallowed list: a user-named type has each identifier folded the way
/// PostgreSQL folds it (an unquoted one to lower case, a quoted one kept as
/// written) and a leading `pg_catalog` schema dropped, so `"pg_catalog"."json"`
/// is `json` and `"JSON"` is not. Any other type is its lowercased rendering.
fn type_key(data_type: &DataType) -> String {
    let DataType::Custom(name, modifiers) = data_type else {
        return data_type.to_string().to_ascii_lowercase();
    };
    let mut parts: Vec<String> = name
        .0
        .iter()
        .map(|part| match part {
            ObjectNamePart::Identifier(ident) if ident.quote_style.is_none() => ident.value.to_ascii_lowercase(),
            ObjectNamePart::Identifier(ident) => ident.value.clone(),
            other => other.to_string().to_ascii_lowercase(),
        })
        .collect();
    if parts.len() > 1 && parts[0] == PG_CATALOG_SCHEMA {
        parts.remove(0);
    }
    let name = parts.join(".");
    if modifiers.is_empty() {
        name
    } else {
        let modifiers: Vec<String> = modifiers.iter().map(ToString::to_string).collect();
        format!("{name}({})", modifiers.join(", "))
    }
}

/// Return `true` if `ty` exactly matches any disallowed entry, or starts with
/// a disallowed entry immediately followed by `(`.
///
/// Exact-match and prefix-before-`(` semantics are used so that `bigint` does
/// not fire when `int` is disallowed (a substring check would false-positive).
///
/// `ty` is a [`type_key`].
fn is_disallowed(ty: &str, disallowed: &[String]) -> bool {
    disallowed
        .iter()
        .any(|d| ty == d.as_str() || ty.starts_with(&format!("{d}(")))
}

fn read_string_list(args: &toml::Table, key: &str) -> Vec<String> {
    args.get(key)
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(|s| s.to_ascii_lowercase()))
                .collect()
        })
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use scythe_core::analyzer::AnalyzedQuery;
    use scythe_core::catalog::Catalog;
    use scythe_core::dialect::SqlDialect;
    use scythe_core::parser::{Annotations, QueryCommand};
    use sqlparser::dialect::PostgreSqlDialect;
    use sqlparser::parser::Parser;

    fn make_parts(sql: &str) -> (sqlparser::ast::Statement, AnalyzedQuery, Catalog, Annotations) {
        let stmt = Parser::parse_sql(&PostgreSqlDialect {}, sql).unwrap().remove(0);
        let analyzed = AnalyzedQuery::build(|aq| {
            aq.name = "q".to_string();
            aq.command = QueryCommand::Many;
            aq.sql = sql.to_string();
            aq.columns = vec![];
            aq.params = vec![];
            aq.deprecated = None;
            aq.source_table = None;
            aq.composites = vec![];
            aq.enums = vec![];
            aq.optional_params = vec![];
            aq.group_by = None;
            aq.custom = vec![];
        });
        let catalog = Catalog::from_ddl(&[]).unwrap();
        let annotations = Annotations {
            name: "q".to_string(),
            command: QueryCommand::Many,
            param_docs: vec![],
            nullable_overrides: vec![],
            nonnull_overrides: vec![],
            json_mappings: vec![],
            deprecated: None,
            optional_params: vec![],
            group_by: None,
            positional_param_docs: vec![],
            custom: vec![],
        };
        (stmt, analyzed, catalog, annotations)
    }

    fn make_ctx<'a>(
        sql: &'a str,
        stmt: &'a sqlparser::ast::Statement,
        analyzed: &'a AnalyzedQuery,
        catalog: &'a Catalog,
        annotations: &'a Annotations,
    ) -> LintContext<'a> {
        LintContext::new(sql, stmt, analyzed, catalog, annotations, SqlDialect::PostgreSQL)
    }

    fn make_args(disallowed: &[&str], suggested: &str) -> toml::Table {
        let mut t = toml::Table::new();
        let arr: toml::value::Array = disallowed
            .iter()
            .map(|s| toml::Value::String((*s).to_string()))
            .collect();
        t.insert("disallowed".to_string(), toml::Value::Array(arr));
        t.insert("suggested".to_string(), toml::Value::String(suggested.to_string()));
        t
    }

    #[test]
    fn fires_on_create_table_int() {
        let sql = "CREATE TABLE t (id int)";
        let (stmt, analyzed, catalog, annotations) = make_parts(sql);
        let ctx = make_ctx(sql, &stmt, &analyzed, &catalog, &annotations);
        let args = make_args(&["int", "integer", "int4", "smallint", "int2"], "bigint");
        let hits = match_column_type_disallowed(&ctx, &args);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].bindings.get("table").map(|s| s.as_str()), Some("t"));
        assert_eq!(hits[0].bindings.get("column").map(|s| s.as_str()), Some("id"));
        assert_eq!(hits[0].bindings.get("actual_type").map(|s| s.as_str()), Some("int"));
        assert_eq!(
            hits[0].bindings.get("suggested_type").map(|s| s.as_str()),
            Some("bigint")
        );
    }

    #[test]
    fn fires_on_alter_table_add_column_integer() {
        let sql = "ALTER TABLE users ADD COLUMN legacy_id integer";
        let (stmt, analyzed, catalog, annotations) = make_parts(sql);
        let ctx = make_ctx(sql, &stmt, &analyzed, &catalog, &annotations);
        let args = make_args(&["int", "integer", "int4", "smallint", "int2"], "bigint");
        let hits = match_column_type_disallowed(&ctx, &args);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].bindings.get("table").map(|s| s.as_str()), Some("users"));
        assert_eq!(hits[0].bindings.get("column").map(|s| s.as_str()), Some("legacy_id"));
    }

    #[test]
    fn no_false_positive_on_bigint() {
        let sql = "CREATE TABLE t (id bigint)";
        let (stmt, analyzed, catalog, annotations) = make_parts(sql);
        let ctx = make_ctx(sql, &stmt, &analyzed, &catalog, &annotations);
        let args = make_args(&["int", "integer", "int4", "smallint", "int2"], "bigint");
        let hits = match_column_type_disallowed(&ctx, &args);
        assert!(
            hits.is_empty(),
            "bigint must not fire when only int/integer/int4/smallint/int2 are disallowed"
        );
    }

    #[test]
    fn fires_on_varchar_parameterised() {
        let sql = "CREATE TABLE t (name varchar(255))";
        let (stmt, analyzed, catalog, annotations) = make_parts(sql);
        let ctx = make_ctx(sql, &stmt, &analyzed, &catalog, &annotations);
        let args = make_args(&["varchar", "character varying", "char"], "text");
        let hits = match_column_type_disallowed(&ctx, &args);
        assert_eq!(hits.len(), 1);
        assert_eq!(
            hits[0].bindings.get("actual_type").map(|s| s.as_str()),
            Some("varchar(255)")
        );
    }

    #[test]
    fn fires_on_character_varying_parameterised() {
        let sql = "CREATE TABLE t (name character varying(100))";
        let (stmt, analyzed, catalog, annotations) = make_parts(sql);
        let ctx = make_ctx(sql, &stmt, &analyzed, &catalog, &annotations);
        let args = make_args(&["varchar", "character varying", "char"], "text");
        let hits = match_column_type_disallowed(&ctx, &args);
        assert_eq!(hits.len(), 1);
        assert_eq!(
            hits[0].bindings.get("actual_type").map(|s| s.as_str()),
            Some("character varying(100)")
        );
    }

    #[test]
    fn fires_on_timestamp_without_time_zone() {
        let sql = "CREATE TABLE t (ts timestamp without time zone)";
        let (stmt, analyzed, catalog, annotations) = make_parts(sql);
        let ctx = make_ctx(sql, &stmt, &analyzed, &catalog, &annotations);
        let args = make_args(&["timestamp", "timestamp without time zone"], "timestamptz");
        let hits = match_column_type_disallowed(&ctx, &args);
        assert_eq!(hits.len(), 1);
    }

    #[test]
    fn fires_on_bare_timestamp() {
        let sql = "CREATE TABLE t (ts timestamp)";
        let (stmt, analyzed, catalog, annotations) = make_parts(sql);
        let ctx = make_ctx(sql, &stmt, &analyzed, &catalog, &annotations);
        let args = make_args(&["timestamp", "timestamp without time zone"], "timestamptz");
        let hits = match_column_type_disallowed(&ctx, &args);
        assert_eq!(hits.len(), 1);
        assert_eq!(
            hits[0].bindings.get("actual_type").map(|s| s.as_str()),
            Some("timestamp")
        );
    }

    #[test]
    fn no_match_on_timestamptz() {
        let sql = "CREATE TABLE t (ts timestamptz)";
        let (stmt, analyzed, catalog, annotations) = make_parts(sql);
        let ctx = make_ctx(sql, &stmt, &analyzed, &catalog, &annotations);
        let args = make_args(&["timestamp", "timestamp without time zone"], "timestamptz");
        let hits = match_column_type_disallowed(&ctx, &args);
        assert!(hits.is_empty(), "timestamptz must not fire");
    }

    #[test]
    fn fires_on_serial() {
        let sql = "CREATE TABLE t (id serial)";
        let (stmt, analyzed, catalog, annotations) = make_parts(sql);
        let ctx = make_ctx(sql, &stmt, &analyzed, &catalog, &annotations);
        let args = make_args(&["serial", "bigserial", "smallserial"], "identity");
        let hits = match_column_type_disallowed(&ctx, &args);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].bindings.get("actual_type").map(|s| s.as_str()), Some("serial"));
    }

    #[test]
    fn fires_on_bigserial() {
        let sql = "CREATE TABLE t (id bigserial)";
        let (stmt, analyzed, catalog, annotations) = make_parts(sql);
        let ctx = make_ctx(sql, &stmt, &analyzed, &catalog, &annotations);
        let args = make_args(&["serial", "bigserial", "smallserial"], "identity");
        let hits = match_column_type_disallowed(&ctx, &args);
        assert_eq!(hits.len(), 1);
        assert_eq!(
            hits[0].bindings.get("actual_type").map(|s| s.as_str()),
            Some("bigserial")
        );
    }

    #[test]
    fn no_match_on_rename_column() {
        let sql = "ALTER TABLE users RENAME COLUMN old_name TO new_name";
        let (stmt, analyzed, catalog, annotations) = make_parts(sql);
        let ctx = make_ctx(sql, &stmt, &analyzed, &catalog, &annotations);
        let args = make_args(&["int", "integer"], "bigint");
        let hits = match_column_type_disallowed(&ctx, &args);
        assert!(hits.is_empty());
    }

    #[test]
    fn no_match_on_select() {
        let sql = "SELECT 1";
        let (stmt, analyzed, catalog, annotations) = make_parts(sql);
        let ctx = make_ctx(sql, &stmt, &analyzed, &catalog, &annotations);
        let args = make_args(&["int", "integer"], "bigint");
        let hits = match_column_type_disallowed(&ctx, &args);
        assert!(hits.is_empty());
    }

    #[test]
    fn emitted_bindings_for_representative_case() {
        let sql = "CREATE TABLE orders (qty int)";
        let (stmt, analyzed, catalog, annotations) = make_parts(sql);
        let ctx = make_ctx(sql, &stmt, &analyzed, &catalog, &annotations);
        let args = make_args(&["int", "integer", "int4", "smallint", "int2"], "bigint");
        let hits = match_column_type_disallowed(&ctx, &args);
        assert_eq!(hits.len(), 1);
        let h = &hits[0];
        assert_eq!(h.bindings.get("table").map(|s| s.as_str()), Some("orders"));
        assert_eq!(h.bindings.get("column").map(|s| s.as_str()), Some("qty"));
        assert_eq!(h.bindings.get("actual_type").map(|s| s.as_str()), Some("int"));
        assert_eq!(h.bindings.get("suggested_type").map(|s| s.as_str()), Some("bigint"));
    }

    fn json_hits(sql: &str, array_elements: bool, type_changes: bool) -> Vec<(String, String, String)> {
        let (stmt, analyzed, catalog, annotations) = make_parts(sql);
        let ctx = make_ctx(sql, &stmt, &analyzed, &catalog, &annotations);
        let mut args = make_args(&["json"], "jsonb");
        args.insert(INCLUDE_ARRAY_ELEMENTS.to_string(), toml::Value::Boolean(array_elements));
        args.insert(INCLUDE_TYPE_CHANGES.to_string(), toml::Value::Boolean(type_changes));
        match_column_type_disallowed(&ctx, &args)
            .into_iter()
            .map(|hit| {
                (
                    hit.bindings["table"].clone(),
                    hit.bindings["column"].clone(),
                    hit.bindings["actual_type"].clone(),
                )
            })
            .collect()
    }

    #[test]
    fn fires_on_a_json_column_in_any_case() {
        let cases = [
            ("CREATE TABLE t (doc json)", "json"),
            ("CREATE TABLE t (doc JSON)", "json"),
            ("ALTER TABLE t ADD COLUMN doc Json", "json"),
        ];
        for (sql, actual) in cases {
            assert_eq!(
                json_hits(sql, true, true),
                [("t".to_string(), "doc".to_string(), actual.to_string())],
                "{sql}"
            );
        }
    }

    #[test]
    fn fires_on_a_json_type_qualified_with_pg_catalog() {
        let cases = [
            ("CREATE TABLE t (doc pg_catalog.json)", "pg_catalog.json"),
            ("CREATE TABLE t (doc PG_CATALOG.JSON)", "pg_catalog.json"),
            ("ALTER TABLE t ADD COLUMN doc pg_catalog.json", "pg_catalog.json"),
            ("ALTER TABLE t ALTER COLUMN doc TYPE pg_catalog.json", "pg_catalog.json"),
            ("CREATE TABLE t (doc pg_catalog.json[])", "pg_catalog.json[]"),
        ];
        for (sql, actual) in cases {
            assert_eq!(
                json_hits(sql, true, true),
                [("t".to_string(), "doc".to_string(), actual.to_string())],
                "{sql}"
            );
        }
    }

    #[test]
    fn fires_on_a_json_type_with_quoted_identifiers() {
        let cases = [
            ("CREATE TABLE t (doc \"json\")", "\"json\""),
            (
                "CREATE TABLE t (doc \"pg_catalog\".\"json\")",
                "\"pg_catalog\".\"json\"",
            ),
            ("CREATE TABLE t (doc pg_catalog.\"json\")", "pg_catalog.\"json\""),
            ("CREATE TABLE t (doc \"pg_catalog\".json)", "\"pg_catalog\".json"),
            (
                "ALTER TABLE t ADD COLUMN doc \"pg_catalog\".\"json\"",
                "\"pg_catalog\".\"json\"",
            ),
            (
                "CREATE TABLE t (doc \"pg_catalog\".\"json\"[])",
                "\"pg_catalog\".\"json\"[]",
            ),
        ];
        for (sql, actual) in cases {
            assert_eq!(
                json_hits(sql, true, true),
                [("t".to_string(), "doc".to_string(), actual.to_string())],
                "{sql}"
            );
        }
    }

    #[test]
    fn silent_on_a_quoted_identifier_that_folds_to_another_type() {
        for sql in [
            "CREATE TABLE t (doc \"JSON\")",
            "CREATE TABLE t (doc \"pg_catalog\".\"JSON\")",
            "CREATE TABLE t (doc \"PG_CATALOG\".json)",
        ] {
            assert!(json_hits(sql, true, true).is_empty(), "{sql}");
        }
    }

    #[test]
    fn silent_on_a_json_type_of_another_schema_or_a_qualified_jsonb() {
        for sql in [
            "CREATE TABLE t (doc pg_catalog.jsonb)",
            "CREATE TABLE t (doc other.json)",
        ] {
            assert!(json_hits(sql, true, true).is_empty(), "{sql}");
        }
    }

    #[test]
    fn fires_on_other_disallowed_types_qualified_with_pg_catalog() {
        let (sql, disallowed, suggested) = ("CREATE TABLE t (name pg_catalog.varchar(20))", &["varchar"], "text");
        let (stmt, analyzed, catalog, annotations) = make_parts(sql);
        let ctx = make_ctx(sql, &stmt, &analyzed, &catalog, &annotations);
        let hits = match_column_type_disallowed(&ctx, &make_args(disallowed, suggested));
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].bindings["actual_type"], "pg_catalog.varchar(20)");
    }

    #[test]
    fn silent_on_a_jsonb_column() {
        for sql in [
            "CREATE TABLE t (doc jsonb)",
            "CREATE TABLE t (doc JSONB)",
            "CREATE TABLE t (doc jsonb[])",
            "ALTER TABLE t ALTER COLUMN doc TYPE jsonb",
        ] {
            assert!(json_hits(sql, true, true).is_empty(), "{sql}");
        }
    }

    #[test]
    fn judges_an_array_column_by_its_element_type_only_when_asked() {
        let cases = [
            ("CREATE TABLE t (docs json[])", "json[]"),
            ("CREATE TABLE t (docs json[][])", "json[][]"),
        ];
        for (sql, actual) in cases {
            assert_eq!(
                json_hits(sql, true, false),
                [("t".to_string(), "docs".to_string(), actual.to_string())],
                "{sql}"
            );
            assert!(json_hits(sql, false, false).is_empty(), "{sql}");
        }
    }

    #[test]
    fn judges_an_alter_column_type_only_when_asked() {
        let cases = [
            "ALTER TABLE t ALTER COLUMN doc TYPE json",
            "ALTER TABLE t ALTER COLUMN doc SET DATA TYPE json USING doc::json",
        ];
        for sql in cases {
            assert_eq!(
                json_hits(sql, false, true),
                [("t".to_string(), "doc".to_string(), "json".to_string())],
                "{sql}"
            );
            assert!(json_hits(sql, false, false).is_empty(), "{sql}");
        }
        assert_eq!(
            json_hits("ALTER TABLE t ALTER COLUMN docs TYPE json[]", true, true).len(),
            1
        );
    }
}
