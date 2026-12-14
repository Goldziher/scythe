use sqlparser::ast::ObjectName;

use crate::dialect::SqlDialect;
use crate::errors::ScytheError;

use super::dependencies::Dependency;
use super::type_normalizer::{ident_to_lower, normalize_data_type, object_name_to_raw_name};
use super::{Catalog, Column, Table, ViewKind};

/// The analyzer's neutral-type vocabulary spellings that never appear as a
/// genuine catalog `sql_type` string (`normalize_data_type` always emits
/// PostgreSQL-flavored spellings: `"integer"`, `"numeric(10,2)"`, `"text"`,
/// never `"int32"`, `"decimal"`, `"string"`). A computed expression column
/// (an aggregate, an arithmetic expression, ...) whose type does not trace
/// back to a single real source column falls back to its neutral type name
/// (see `AnalyzedColumn::from_type_info`), so it must be translated back
/// into a real SQL type label before it is stored as a `Column::sql_type`
/// -- otherwise a view built on `SUM(numeric_col)` would register a column
/// typed the literal string `"decimal"`. Mirrors
/// `analyzer::helpers::neutral_to_sql_label`, which is `pub(super)` to the
/// analyzer module and not reachable from here. See issue #182.
fn neutral_label_to_sql_type(label: &str) -> &str {
    match label {
        "int16" => "smallint",
        "int32" => "integer",
        "int64" => "bigint",
        "float32" => "real",
        "float64" => "double precision",
        "decimal" => "numeric",
        "string" => "text",
        "bool" => "boolean",
        "bytes" => "bytea",
        "time_tz" => "timetz",
        "datetime" => "timestamp",
        "datetime_tz" => "timestamptz",
        other => other,
    }
}

impl Catalog {
    pub(super) fn process_create_view(
        &mut self,
        name: ObjectName,
        view_columns: Vec<sqlparser::ast::ViewColumnDef>,
        query: sqlparser::ast::Query,
        materialized: bool,
        temporary: bool,
        dialect: &SqlDialect,
    ) -> Result<(), ScytheError> {
        let view_key = self.relation_key(&name, temporary)?;
        let raw_name = object_name_to_raw_name(&name);
        let dependencies = self.query_dependencies(&query);

        // `CREATE VIEW v (a, b) AS SELECT ...` renames the body's projected
        // columns positionally; it does not redeclare their types. The body
        // must still go through the analyzer -- exactly like the
        // no-explicit-column-list path just below -- so that `sql_type` and
        // `nullable` come from a real analysis of the underlying query
        // (join nullability, aggregate return types, ...) rather than being
        // hardcoded here. A prior version of this branch skipped the
        // analyzer entirely: every declared column was forced `nullable:
        // true` and given `sql_type: "unknown"` unless the (rarely present)
        // `vc.data_type` supplied one, so `CREATE VIEW v (a, b) AS SELECT x,
        // y FROM t` and `CREATE VIEW v AS SELECT x, y FROM t` -- otherwise
        // identical views -- disagreed on every column's type and
        // nullability. Mirrors `apply_cte_alias_columns` in
        // `analyzer::statements`, which applies a `WITH t(a, b) AS ...`
        // alias list to an already-analyzed body the same way.
        if !view_columns.is_empty() {
            let analyzed_columns = self.resolve_select_columns(query)?;
            if view_columns.len() != analyzed_columns.len() {
                // PostgreSQL rejects this at CREATE VIEW time; matching a
                // shorter or longer alias list against the body positionally
                // would silently drop or misname columns instead.
                return Err(ScytheError::column_count_mismatch(
                    view_columns.len(),
                    analyzed_columns.len(),
                ));
            }
            let columns: Vec<Column> = view_columns
                .iter()
                .zip(analyzed_columns)
                .map(|(vc, analyzed)| {
                    // `vc.data_type` is essentially never present in real
                    // SQL (`CREATE VIEW` column lists take names only, no
                    // types) but sqlparser's grammar allows it; when a
                    // caller does supply one, honor it as an explicit
                    // override of the analyzed type rather than silently
                    // discarding it.
                    let sql_type = vc
                        .data_type
                        .as_ref()
                        .map(|dt| {
                            let (t, _) = normalize_data_type(dt, &self.domains, *dialect);
                            t
                        })
                        .unwrap_or(analyzed.sql_type);
                    Column {
                        name: ident_to_lower(&vc.name),
                        sql_type,
                        nullable: analyzed.nullable,
                        default: None,
                        primary_key: false,
                        quoted: vc.name.quote_style.is_some(),
                    }
                })
                .collect();
            self.register_view(
                view_key,
                Table::view(columns, raw_name, materialized),
                materialized,
                dependencies,
            );
            return Ok(());
        }

        let columns = self.resolve_select_columns(query)?;
        self.register_view(
            view_key,
            Table::view(columns, raw_name, materialized),
            materialized,
            dependencies,
        );
        Ok(())
    }

    /// Register a view with what it reads: the `dependencies` of its query and
    /// the enums, composites and domains its columns are typed with.
    fn register_view(&mut self, key: String, table: Table, materialized: bool, mut dependencies: Vec<Dependency>) {
        for column in &table.columns {
            if let Some(dependency) = self.column_type_dependency(&column.sql_type)
                && !dependencies.contains(&dependency)
            {
                dependencies.push(dependency);
            }
        }
        self.view_dependencies.insert(key.clone(), dependencies);
        let kind = if materialized {
            ViewKind::Materialized
        } else {
            ViewKind::Plain
        };
        self.views.insert(key.clone(), kind);
        self.tables.insert(key, table);
    }

    /// Resolve a raw `SELECT` query's projected output columns by
    /// delegating to the query analyzer -- the exact same code path used to
    /// resolve an ordinary annotated `-- name: Foo :many` query -- rather
    /// than re-deriving column metadata (join nullability, aggregate return
    /// types, `UNION` shapes, arbitrary expressions) with a second,
    /// disagreeing implementation. Shared by view resolution (issue #182)
    /// and `CREATE TABLE ... AS SELECT` (issue #183).
    pub(super) fn resolve_select_columns(&self, query: sqlparser::ast::Query) -> Result<Vec<Column>, ScytheError> {
        let wrapped = crate::parser::Query {
            name: String::new(),
            command: crate::parser::QueryCommand::Many,
            sql: String::new(),
            stmt: sqlparser::ast::Statement::Query(Box::new(query)),
            annotations: crate::parser::Annotations::default(),
            variants: None,
        };

        let analyzed = crate::analyzer::analyze(self, &wrapped)?;

        Ok(analyzed
            .columns
            .into_iter()
            .map(|c| Column {
                name: c.name,
                sql_type: neutral_label_to_sql_type(&c.sql_type).to_string(),
                nullable: c.nullable,
                default: None,
                primary_key: false,
                quoted: c.quoted,
            })
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use crate::catalog::Catalog;

    #[test]
    fn test_simple_view() {
        let catalog = Catalog::from_ddl(&[
            "CREATE TABLE users (id SERIAL PRIMARY KEY, name TEXT NOT NULL, status TEXT);",
            "CREATE VIEW active_users AS SELECT id, name FROM users WHERE status = 'active';",
        ])
        .unwrap();
        let view = catalog.get_table("active_users").expect("view should exist");
        assert_eq!(view.columns.len(), 2);
        assert_eq!(view.columns[0].name, "id");
        assert_eq!(view.columns[0].sql_type, "integer");
        assert_eq!(view.columns[1].name, "name");
        assert_eq!(view.columns[1].sql_type, "text");
    }

    #[test]
    fn test_view_with_join() {
        let catalog = Catalog::from_ddl(&[
            "CREATE TABLE users (id SERIAL PRIMARY KEY, name TEXT NOT NULL);",
            "CREATE TABLE orders (id SERIAL PRIMARY KEY, user_id INTEGER NOT NULL, total NUMERIC(10,2));",
            "CREATE VIEW user_orders AS SELECT u.id, u.name, o.total FROM users u JOIN orders o ON u.id = o.user_id;",
        ])
        .unwrap();
        let view = catalog.get_table("user_orders").expect("view should exist");
        assert_eq!(view.columns.len(), 3);
        assert_eq!(view.columns[0].name, "id");
        assert_eq!(view.columns[0].sql_type, "integer");
        assert_eq!(view.columns[1].name, "name");
        assert_eq!(view.columns[1].sql_type, "text");
        assert_eq!(view.columns[2].name, "total");
        assert_eq!(view.columns[2].sql_type, "numeric(10,2)");
    }

    #[test]
    fn test_view_with_alias() {
        let catalog = Catalog::from_ddl(&[
            "CREATE TABLE users (id SERIAL PRIMARY KEY, name TEXT NOT NULL);",
            "CREATE VIEW aliased AS SELECT id AS user_id FROM users;",
        ])
        .unwrap();
        let view = catalog.get_table("aliased").expect("view should exist");
        assert_eq!(view.columns.len(), 1);
        assert_eq!(view.columns[0].name, "user_id");
        assert_eq!(view.columns[0].sql_type, "integer");
    }

    #[test]
    fn test_view_with_star() {
        let catalog = Catalog::from_ddl(&[
            "CREATE TABLE users (id SERIAL PRIMARY KEY, name TEXT NOT NULL, email VARCHAR(255));",
            "CREATE VIEW all_users AS SELECT * FROM users;",
        ])
        .unwrap();
        let view = catalog.get_table("all_users").expect("view should exist");
        assert_eq!(view.columns.len(), 3);
        assert_eq!(view.columns[0].name, "id");
        assert_eq!(view.columns[1].name, "name");
        assert_eq!(view.columns[2].name, "email");
        assert_eq!(view.columns[2].sql_type, "varchar(255)");
    }

    #[test]
    fn test_materialized_view() {
        let catalog = Catalog::from_ddl(&[
            "CREATE TABLE users (id SERIAL PRIMARY KEY, name TEXT NOT NULL, status TEXT);",
            "CREATE MATERIALIZED VIEW mv AS SELECT id, name FROM users WHERE status = 'active';",
        ])
        .unwrap();
        let view = catalog.get_table("mv").expect("materialized view should exist");
        assert_eq!(view.columns.len(), 2);
        assert_eq!(view.columns[0].name, "id");
        assert_eq!(view.columns[1].name, "name");
    }

    #[test]
    fn test_view_from_view() {
        let catalog = Catalog::from_ddl(&[
            "CREATE TABLE users (id SERIAL PRIMARY KEY, name TEXT NOT NULL, status TEXT);",
            "CREATE VIEW active_users AS SELECT id, name FROM users WHERE status = 'active';",
            "CREATE VIEW active_names AS SELECT name FROM active_users;",
        ])
        .unwrap();
        let view = catalog.get_table("active_names").expect("view-from-view should exist");
        assert_eq!(view.columns.len(), 1);
        assert_eq!(view.columns[0].name, "name");
        assert_eq!(view.columns[0].sql_type, "text");
    }

    // -- #182: view resolver correctness --------------------------------

    #[test]
    fn test_left_join_widens_nullability_through_view() {
        let catalog = Catalog::from_ddl(&[
            "CREATE TABLE users (id SERIAL PRIMARY KEY, name TEXT NOT NULL);",
            "CREATE TABLE profiles (id SERIAL PRIMARY KEY, user_id INTEGER NOT NULL, bio TEXT NOT NULL);",
            "CREATE VIEW v AS SELECT u.id, p.bio FROM users u LEFT JOIN profiles p ON u.id = p.user_id;",
        ])
        .unwrap();
        let view = catalog.get_table("v").unwrap();
        let bio = view.columns.iter().find(|c| c.name == "bio").unwrap();
        assert!(
            bio.nullable,
            "a column from the outer side of a LEFT JOIN must be nullable through a view, exactly as it is in a direct query"
        );
    }

    #[test]
    fn test_view_aggregate_type_is_not_hardcoded() {
        let catalog = Catalog::from_ddl(&[
            "CREATE TABLE sales (amount NUMERIC(10,2) NOT NULL, weight DOUBLE PRECISION NOT NULL);",
            "CREATE VIEW v AS SELECT SUM(amount) AS total, SUM(weight) AS wtotal FROM sales;",
        ])
        .unwrap();
        let view = catalog.get_table("v").unwrap();
        let total = view.columns.iter().find(|c| c.name == "total").unwrap();
        let wtotal = view.columns.iter().find(|c| c.name == "wtotal").unwrap();
        assert_eq!(
            total.sql_type, "numeric",
            "SUM(numeric) must resolve to numeric, not the previously-hardcoded bigint"
        );
        assert_eq!(
            wtotal.sql_type, "double precision",
            "SUM(double precision) must resolve to double precision, not the previously-hardcoded bigint"
        );
    }

    #[test]
    fn test_union_view_resolves_columns() {
        let catalog = Catalog::from_ddl(&[
            "CREATE TABLE a (id INTEGER NOT NULL, v TEXT NOT NULL);",
            "CREATE TABLE b (id INTEGER NOT NULL, v TEXT NOT NULL);",
            "CREATE VIEW vu AS SELECT id, v FROM a UNION ALL SELECT id, v FROM b;",
        ])
        .unwrap();
        let view = catalog.get_table("vu").expect("UNION view must be registered");
        assert_eq!(
            view.columns.len(),
            2,
            "a UNION view must resolve its output columns, not zero"
        );
        assert_eq!(view.columns[0].name, "id");
        assert_eq!(view.columns[1].name, "v");
    }

    #[test]
    fn test_view_expression_columns_are_not_named_unknown() {
        let catalog = Catalog::from_ddl(&[
            "CREATE TABLE a (id INTEGER NOT NULL, v TEXT NOT NULL);",
            "CREATE VIEW ve AS SELECT id + 1, upper(v) FROM a;",
        ])
        .unwrap();
        let view = catalog
            .get_table("ve")
            .expect("view with expression columns must resolve");
        let names: Vec<&String> = view.columns.iter().map(|c| &c.name).collect();
        assert!(
            view.columns.iter().all(|c| c.name != "unknown"),
            "expression columns must get a real name through the analyzer, not the literal placeholder \"unknown\": {names:?}"
        );
    }

    // -- explicit view column list must not bypass the analyzer --------

    #[test]
    fn test_view_with_explicit_column_list_uses_real_types() {
        let catalog = Catalog::from_ddl(&[
            "CREATE TABLE sales (amount NUMERIC(10,2) NOT NULL);",
            "CREATE VIEW v (total) AS SELECT SUM(amount) FROM sales;",
        ])
        .unwrap();
        let view = catalog.get_table("v").expect("view should exist");
        assert_eq!(view.columns.len(), 1);
        let total = &view.columns[0];
        assert_eq!(total.name, "total", "the declared column name must still be used");
        assert_eq!(
            total.sql_type, "numeric",
            "an explicit view column list must run the analyzer over the SELECT body: \
             SUM(numeric) resolves to numeric, not the placeholder \"unknown\""
        );
    }

    #[test]
    fn test_view_with_explicit_column_list_uses_real_nullability() {
        let catalog = Catalog::from_ddl(&[
            "CREATE TABLE users (id SERIAL PRIMARY KEY, name TEXT NOT NULL);",
            "CREATE VIEW v (uid) AS SELECT id FROM users;",
        ])
        .unwrap();
        let view = catalog.get_table("v").expect("view should exist");
        let uid = &view.columns[0];
        assert_eq!(uid.name, "uid");
        assert!(
            !uid.nullable,
            "an explicit view column list must not hardcode nullable = true: \
             `id` is the table's NOT NULL primary key"
        );
    }

    #[test]
    fn test_view_with_explicit_column_list_and_matching_view_without_one_agree() {
        // The whole premise of resolving explicit-column-list views through
        // the analyzer is that two otherwise-identical views -- one with a
        // column alias list, one without -- describe the same query and so
        // must report the same types and nullability, differing only in
        // name.
        let catalog = Catalog::from_ddl(&[
            "CREATE TABLE users (id SERIAL PRIMARY KEY, name TEXT NOT NULL);",
            "CREATE TABLE profiles (id SERIAL PRIMARY KEY, user_id INTEGER NOT NULL, bio TEXT NOT NULL);",
            "CREATE VIEW plain AS SELECT u.id, p.bio FROM users u LEFT JOIN profiles p ON u.id = p.user_id;",
            "CREATE VIEW aliased (uid, ubio) AS SELECT u.id, p.bio FROM users u LEFT JOIN profiles p ON u.id = p.user_id;",
        ])
        .unwrap();
        let plain = catalog.get_table("plain").unwrap();
        let aliased = catalog.get_table("aliased").unwrap();
        assert_eq!(plain.columns[0].sql_type, aliased.columns[0].sql_type);
        assert_eq!(plain.columns[0].nullable, aliased.columns[0].nullable);
        assert_eq!(plain.columns[1].sql_type, aliased.columns[1].sql_type);
        assert_eq!(
            plain.columns[1].nullable, aliased.columns[1].nullable,
            "bio comes from the outer side of a LEFT JOIN and must be nullable through both views alike"
        );
        assert!(
            aliased.columns[1].nullable,
            "sanity check: LEFT JOIN must widen nullability at all"
        );
    }

    #[test]
    fn test_view_column_list_arity_mismatch_is_an_error() {
        let result = Catalog::from_ddl(&[
            "CREATE TABLE users (id SERIAL PRIMARY KEY, name TEXT NOT NULL);",
            "CREATE VIEW v (a, b) AS SELECT id FROM users;",
        ]);
        assert!(
            result.is_err(),
            "a view column alias list with a different arity than the query's projected columns \
             must be rejected, not silently mismatched by position"
        );
    }
}
