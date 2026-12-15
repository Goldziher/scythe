//! The schemas of a replayed catalog: where an unqualified `CREATE` puts an
//! object (including a temporary one), what `CREATE SCHEMA` brings with it and
//! what `DROP SCHEMA` takes away.

use ahash::AHashMap;
use sqlparser::ast::ObjectName;

use crate::dialect::SqlDialect;
use crate::errors::ScytheError;
use crate::sql_scan::{LexOptions, Token, TokenKind, code_tokens};

use super::dependencies::Dependency;
use super::functions::FunctionRemovals;
use super::search_path::schema_name;
use super::type_normalizer::object_name_to_key;
use super::{Catalog, DEFAULT_SCHEMA, ViewKind};

pub(super) const TEMP_SCHEMA: &str = "pg_temp";

#[derive(Debug, PartialEq, Eq)]
pub(super) struct CreateSchema {
    // The schema it creates: the name given, or for `AUTHORIZATION role`
    // alone, the role's.
    pub(super) name: String,
    // The `CREATE` and `GRANT` statements written inside it, each as a
    // statement of its own. PostgreSQL creates them in the new schema.
    pub(super) elements: Vec<String>,
}

// The `CREATE SCHEMA [IF NOT EXISTS] name [AUTHORIZATION role] [element ...]`
// statement `statement` is, or `None` for any other statement and for one that
// names no schema. Only PostgreSQL creates the elements written inside the
// statement, so for any other dialect there are none.
pub(super) fn parse_create_schema(statement: &str, dialect: &SqlDialect) -> Option<CreateSchema> {
    let tokens = code_tokens(statement, LexOptions::for_dialect(dialect));
    let keyword = |index: usize, word: &str| tokens.get(index).is_some_and(|token| token.is_keyword(statement, word));
    if !(keyword(0, "CREATE") && keyword(1, "SCHEMA")) {
        return None;
    }
    let after_if_not_exists = if keyword(2, "IF") && keyword(3, "NOT") && keyword(4, "EXISTS") {
        5
    } else {
        2
    };
    let authorization_first = keyword(after_if_not_exists, "AUTHORIZATION");
    let name_index = after_if_not_exists + usize::from(authorization_first);
    let name = schema_name(statement, tokens.get(name_index)?)?;
    let mut elements_from = name_index + 1;
    if !authorization_first && keyword(elements_from, "AUTHORIZATION") {
        elements_from += 2;
    }
    let elements = if *dialect == SqlDialect::PostgreSQL {
        schema_elements(statement, tokens.get(elements_from..).unwrap_or_default())
    } else {
        Vec::new()
    };
    Some(CreateSchema { name, elements })
}

// The statements of the schema elements `tokens` hold: each starts at a
// `CREATE` or `GRANT` outside parentheses. A `GRANT` right after `WITH` is the
// `GRANT OPTION` of a grant element, not an element of its own.
fn schema_elements(statement: &str, tokens: &[Token]) -> Vec<String> {
    let mut depth = 0usize;
    let mut starts = Vec::new();
    for (index, token) in tokens.iter().enumerate() {
        let after_with = index > 0 && tokens[index - 1].is_keyword(statement, "WITH");
        match (token.kind, &statement[token.span.clone()]) {
            (TokenKind::Symbol, "(") => depth += 1,
            (TokenKind::Symbol, ")") => depth = depth.saturating_sub(1),
            _ if depth == 0
                && (token.is_keyword(statement, "CREATE") || (token.is_keyword(statement, "GRANT") && !after_with)) =>
            {
                starts.push(token.span.start);
            }
            _ => {}
        }
    }
    let ends = starts.iter().skip(1).copied().chain(std::iter::once(statement.len()));
    starts
        .iter()
        .zip(ends)
        .map(|(start, end)| format!("{};", statement[*start..end].trim().trim_end_matches(';').trim_end()))
        .collect()
}

struct SchemaRemoval {
    relations: Vec<String>,
    types: Vec<String>,
    functions: Vec<String>,
    views: Vec<String>,
    // The functions of other schemas declared over the relations and types
    // removed.
    dependent_functions: FunctionRemovals,
}

impl Catalog {
    pub(super) fn creation_key(&self, name: &ObjectName) -> Result<String, ScytheError> {
        self.qualify_created(object_name_to_key(name), name.0.len() == 1)
    }

    // The key a statement that creates the table or view `name` registers it
    // under. A `TEMPORARY` one with no schema lives in `pg_temp` on PostgreSQL,
    // whatever the `search_path` is, even an empty one.
    pub(super) fn relation_key(&self, name: &ObjectName, temporary: bool) -> Result<String, ScytheError> {
        if temporary && self.dialect == SqlDialect::PostgreSQL && name.0.len() == 1 {
            return Ok(format!("{TEMP_SCHEMA}.{}", object_name_to_key(name)));
        }
        self.creation_key(name)
    }

    // The key an object created under `key` is registered under. On
    // PostgreSQL an unqualified name belongs to the schema
    // [`Self::creation_schema`] names; without a `search_path` it is
    // registered as written. An empty path (`pg_dump` sets one) has no schema
    // to create in, so an unqualified name is an error, as in PostgreSQL.
    // Other dialects register names as written.
    pub(super) fn qualify_created(&self, key: String, unqualified: bool) -> Result<String, ScytheError> {
        if self.dialect != SqlDialect::PostgreSQL || !unqualified {
            return Ok(key);
        }
        match self.search_path.as_deref() {
            None => Ok(key),
            Some([]) => Err(ScytheError::syntax(format!(
                "no schema has been selected to create \"{key}\" in"
            ))),
            Some(_) => Ok(format!("{}.{key}", self.creation_schema())),
        }
    }

    // The schema an unqualified `CREATE` goes to: the first one the
    // `search_path` names, unless a `DROP SCHEMA` of a replayed file removed
    // it. Schemas are commonly created outside the replayed files, so a named
    // one is taken to exist. `"$user"`, `pg_catalog` and `pg_temp` are not on
    // the path (see [`super::search_path::ReplaySearchPath`]). With no schema
    // left it is `public`.
    pub(super) fn creation_schema(&self) -> &str {
        self.search_path
            .as_deref()
            .unwrap_or_default()
            .iter()
            .find(|schema| !self.dropped_schemas.contains(*schema))
            .map_or(DEFAULT_SCHEMA, String::as_str)
    }

    // Forget the temporary relations a replayed file created, and the views
    // over them. A file is one session, so they end with it and cannot shadow
    // the persistent relations of later files or queries.
    pub(super) fn drop_temporary_relations(&mut self) {
        let prefix = format!("{TEMP_SCHEMA}.");
        let temporary: Vec<String> = self
            .tables
            .keys()
            .filter(|key| key.starts_with(&prefix))
            .cloned()
            .collect();
        for key in &temporary {
            let dependents = self.dependent_views(&Dependency::Relation(key.clone()));
            self.remove_views(&dependents);
        }
        self.remove_views(&temporary);
    }

    // Apply `DROP SCHEMA` (PostgreSQL). With `CASCADE` every table, view, type
    // and function of the schema goes, and the views and functions elsewhere
    // that read or are declared over them;
    // without it a schema that holds any is an error. A schema the replayed
    // files never created is dropped without complaint, as schemas can come
    // from outside them. Every name of the statement is checked before any is
    // dropped.
    pub(super) fn drop_schemas(&mut self, names: &[ObjectName], cascade: bool) -> Result<(), ScytheError> {
        if self.dialect != SqlDialect::PostgreSQL {
            return Ok(());
        }
        let schemas: Vec<String> = names.iter().map(object_name_to_key).collect();
        let removals = schemas
            .iter()
            .map(|schema| self.plan_schema_drop(schema, cascade))
            .collect::<Result<Vec<_>, _>>()?;
        for removal in removals {
            self.remove_views(&removal.views);
            self.remove_functions(&removal.dependent_functions);
            removal.relations.iter().for_each(|key| self.remove_relation(key));
            removal.types.iter().for_each(|key| self.remove_type(key));
            removal.functions.iter().for_each(|key| {
                self.functions.remove(key);
            });
        }
        self.dropped_schemas.extend(schemas);
        Ok(())
    }

    fn plan_schema_drop(&self, schema: &str, cascade: bool) -> Result<SchemaRemoval, ScytheError> {
        let relations = keys_in_schema(&self.tables, schema);
        let types: Vec<String> = [
            keys_in_schema(&self.enums, schema),
            keys_in_schema(&self.composites, schema),
            keys_in_schema(&self.domains, schema),
        ]
        .concat();
        let functions = keys_in_schema(&self.functions, schema);
        if !cascade {
            let held = self.schema_contents(&relations, &types, &functions);
            if !held.is_empty() {
                return Err(ScytheError::syntax(format!(
                    "cannot drop schema {schema} because other objects depend on it: {}",
                    held.join(", ")
                )));
            }
        }
        let description = format!("schema {schema}");
        let mut views = Vec::new();
        for relation in &relations {
            let dependency = Dependency::Relation(relation.clone());
            views.extend(self.views_to_drop(&dependency, &description, true, &relations)?);
        }
        for type_key in &types {
            let dependency = Dependency::Type(type_key.clone());
            views.extend(self.views_to_drop(&dependency, &description, true, &relations)?);
        }
        for function in &functions {
            views.extend(self.views_calling(function, true));
        }
        views.sort();
        views.dedup();
        let dropped: Vec<String> = relations.iter().chain(&types).chain(&views).cloned().collect();
        let dependent_functions = self.functions_depending_on(&dropped);
        Ok(SchemaRemoval {
            relations,
            types,
            functions,
            views,
            dependent_functions,
        })
    }

    fn schema_contents(&self, relations: &[String], types: &[String], functions: &[String]) -> Vec<String> {
        let relation = |key: &String| match self.views.get(key) {
            None => format!("table {key}"),
            Some(ViewKind::Plain) => format!("view {key}"),
            Some(ViewKind::Materialized) => format!("materialized view {key}"),
        };
        relations
            .iter()
            .map(relation)
            .chain(types.iter().map(|key| format!("type {key}")))
            .chain(functions.iter().map(|key| format!("function {key}")))
            .collect()
    }
}

// The keys of `map`, in order, of the objects in `schema`. A key without a
// schema was registered as written, which PostgreSQL files under `public`.
fn keys_in_schema<T>(map: &AHashMap<String, T>, schema: &str) -> Vec<String> {
    let mut keys: Vec<String> = map
        .keys()
        .filter(|key| match key.split_once('.') {
            Some((owner, _)) => owner == schema,
            None => schema == DEFAULT_SCHEMA,
        })
        .cloned()
        .collect();
    keys.sort();
    keys
}

#[cfg(test)]
mod tests {
    use sqlparser::parser::Parser;

    use super::*;
    use crate::errors::ErrorCode;

    fn table_names(catalog: &Catalog) -> Vec<String> {
        let mut names: Vec<String> = catalog.tables().cloned().collect();
        names.sort();
        names
    }

    // Run `sql` against `catalog` the way a replayed file would, so a test can
    // inspect the catalog after a refused statement.
    fn replay(catalog: &mut Catalog, sql: &str) -> Result<(), ScytheError> {
        Parser::parse_sql(&sqlparser::dialect::PostgreSqlDialect {}, sql)
            .unwrap()
            .into_iter()
            .try_for_each(|statement| catalog.process_statement(statement, &SqlDialect::PostgreSQL))
    }

    fn created(name: &str, elements: &[&str]) -> Option<CreateSchema> {
        Some(CreateSchema {
            name: name.to_string(),
            elements: elements.iter().map(|element| (*element).to_string()).collect(),
        })
    }

    #[test]
    fn should_name_the_schema_and_split_the_elements_of_a_create_schema_statement() {
        let cases = [
            ("CREATE SCHEMA app;", created("app", &[])),
            ("create schema if not exists App;", created("app", &[])),
            ("CREATE SCHEMA \"Tenant\" AUTHORIZATION owner;", created("tenant", &[])),
            ("CREATE SCHEMA AUTHORIZATION owner;", created("owner", &[])),
            (
                "CREATE SCHEMA IF NOT EXISTS AUTHORIZATION owner;",
                created("owner", &[]),
            ),
            (
                "CREATE SCHEMA app CREATE TABLE t (id int, note text DEFAULT 'create') \
                 CREATE VIEW v AS SELECT id FROM t GRANT SELECT ON t TO reader;",
                created(
                    "app",
                    &[
                        "CREATE TABLE t (id int, note text DEFAULT 'create');",
                        "CREATE VIEW v AS SELECT id FROM t;",
                        "GRANT SELECT ON t TO reader;",
                    ],
                ),
            ),
            (
                "CREATE SCHEMA app AUTHORIZATION owner CREATE TABLE t (id int)",
                created("app", &["CREATE TABLE t (id int);"]),
            ),
            (
                "CREATE SCHEMA AUTHORIZATION owner CREATE TABLE t (id int);",
                created("owner", &["CREATE TABLE t (id int);"]),
            ),
            (
                "CREATE SCHEMA app CREATE TABLE t (id int) \
                 GRANT SELECT ON t TO reader WITH GRANT OPTION CREATE VIEW v AS SELECT id FROM t \
                 GRANT ALL ON v TO writer WITH GRANT OPTION;",
                created(
                    "app",
                    &[
                        "CREATE TABLE t (id int);",
                        "GRANT SELECT ON t TO reader WITH GRANT OPTION;",
                        "CREATE VIEW v AS SELECT id FROM t;",
                        "GRANT ALL ON v TO writer WITH GRANT OPTION;",
                    ],
                ),
            ),
            ("CREATE SCHEMA;", None),
            ("CREATE SCHEMA IF NOT EXISTS;", None),
            ("CREATE TABLE app.t (id int);", None),
            ("DROP SCHEMA app;", None),
        ];
        for (statement, expected) in cases {
            assert_eq!(
                parse_create_schema(statement, &SqlDialect::PostgreSQL),
                expected,
                "{statement}"
            );
        }
    }

    #[test]
    fn should_not_split_the_elements_of_a_create_schema_statement_for_other_dialects() {
        let statement = "CREATE SCHEMA app CREATE TABLE t (id int) CREATE VIEW v AS SELECT id FROM t;";
        for dialect in [
            SqlDialect::MySQL,
            SqlDialect::SQLite,
            SqlDialect::MsSql,
            SqlDialect::Oracle,
            SqlDialect::Snowflake,
        ] {
            assert_eq!(
                parse_create_schema(statement, &dialect),
                created("app", &[]),
                "{dialect:?}"
            );
        }
        assert_eq!(
            parse_create_schema(statement, &SqlDialect::PostgreSQL),
            created(
                "app",
                &["CREATE TABLE t (id int);", "CREATE VIEW v AS SELECT id FROM t;"]
            )
        );
    }

    #[test]
    fn should_lex_a_create_schema_statement_by_the_rules_of_its_dialect() {
        // PostgreSQL nests block comments, so this one never closes and hides
        // the name; MySQL ends it at the first `*/`.
        let statement = "CREATE SCHEMA /* a /* b */ app;";
        assert_eq!(parse_create_schema(statement, &SqlDialect::PostgreSQL), None);
        assert_eq!(parse_create_schema(statement, &SqlDialect::MySQL), created("app", &[]));
    }

    #[test]
    fn should_not_replay_the_elements_of_a_create_schema_statement_outside_postgresql() {
        let ddl = "CREATE SCHEMA app CREATE TABLE t (id int); CREATE TABLE u (id int);";
        let catalog = Catalog::from_ddl_with_dialect(&[ddl], &SqlDialect::MySQL).unwrap();
        assert_eq!(table_names(&catalog), ["u"]);
    }

    #[test]
    fn should_keep_the_grant_option_of_a_grant_element_in_that_element() {
        let catalog = Catalog::from_ddl(&["CREATE SCHEMA app CREATE TABLE t (id int)
             GRANT SELECT ON t TO reader WITH GRANT OPTION CREATE VIEW v AS SELECT id FROM t;"])
        .unwrap();
        assert_eq!(table_names(&catalog), ["app.t", "app.v"]);
    }

    #[test]
    fn should_key_the_objects_of_a_schema_in_order() {
        let map: AHashMap<String, ()> = ["b.x", "a.z", "a.y", "plain", "ab.q"]
            .into_iter()
            .map(|key| (key.to_string(), ()))
            .collect();
        let cases = [
            ("a", vec!["a.y", "a.z"]),
            ("b", vec!["b.x"]),
            ("public", vec!["plain"]),
            ("missing", vec![]),
        ];
        for (schema, expected) in cases {
            assert_eq!(keys_in_schema(&map, schema), expected, "{schema}");
        }
    }

    #[test]
    fn should_end_temporary_relations_with_the_file() {
        let cases: [(&str, &[&str]); 8] = [
            ("CREATE TEMP TABLE staging (id int);", &[]),
            ("SET search_path = ''; CREATE TEMP TABLE staging (id int);", &[]),
            (
                "SET search_path = app, public; CREATE TEMPORARY TABLE staging (id int);",
                &[],
            ),
            (
                "CREATE TABLE src (id int); CREATE TEMP TABLE staging AS SELECT id FROM src;",
                &["src"],
            ),
            (
                "CREATE TABLE src (id int); SELECT id INTO TEMP staging FROM src;",
                &["src"],
            ),
            (
                "CREATE TABLE src (id int); CREATE TEMP VIEW staging AS SELECT id FROM src;",
                &["src"],
            ),
            (
                "CREATE TEMP TABLE staging (id int); CREATE TEMP VIEW over_staging AS SELECT id FROM staging;",
                &[],
            ),
            (
                "SET search_path = app; CREATE TEMP TABLE a (id int); CREATE TABLE b (id int);",
                &["app.b"],
            ),
        ];
        for (ddl, expected) in cases {
            let catalog = Catalog::from_ddl(&[ddl]).unwrap_or_else(|e| panic!("{ddl}: {e}"));
            assert_eq!(table_names(&catalog), expected, "{ddl}");
        }
    }

    #[test]
    fn should_not_let_a_temporary_table_shadow_a_persistent_table_of_a_later_file() {
        let catalog = Catalog::from_ddl(&[
            "CREATE TABLE orders (id bigint NOT NULL, total numeric NOT NULL);",
            "CREATE TEMP TABLE orders AS SELECT id FROM orders;",
        ])
        .unwrap();
        assert_eq!(table_names(&catalog), ["orders"]);
        let columns: Vec<&str> = catalog
            .get_table("orders")
            .unwrap()
            .columns
            .iter()
            .map(|column| column.name.as_str())
            .collect();
        assert_eq!(columns, ["id", "total"]);
    }

    #[test]
    fn should_resolve_an_unqualified_name_to_the_temporary_relation_first() {
        let catalog = Catalog::from_ddl(&["SET search_path = app; CREATE TEMP TABLE staging (id int NOT NULL);
             CREATE TABLE copied AS SELECT id FROM staging;"])
        .unwrap();
        assert_eq!(table_names(&catalog), ["app.copied"]);
        assert_eq!(catalog.get_table("copied").unwrap().columns[0].name, "id");

        let catalog = Catalog::from_ddl(&[
            "CREATE TABLE staging (kept int); CREATE TEMP TABLE staging (shadowing int);
             CREATE TABLE seen AS SELECT shadowing FROM staging;",
        ])
        .unwrap();
        assert_eq!(table_names(&catalog), ["seen", "staging"]);
        assert_eq!(catalog.get_table("staging").unwrap().columns[0].name, "kept");
        assert_eq!(catalog.get_table("seen").unwrap().columns[0].name, "shadowing");

        let catalog = Catalog::from_ddl(&[
            "CREATE TABLE staging (kept int); CREATE TEMP TABLE staging (shadowing int); DROP TABLE staging;",
        ])
        .unwrap();
        assert_eq!(table_names(&catalog), ["staging"]);
        assert_eq!(catalog.get_table("staging").unwrap().columns[0].name, "kept");
    }

    #[test]
    fn should_drop_every_object_of_a_schema_with_cascade() {
        let catalog = Catalog::from_ddl(&["CREATE SCHEMA app;
             CREATE TABLE app.t (id int);
             CREATE VIEW app.v AS SELECT id FROM app.t;
             CREATE TYPE app.mood AS ENUM ('ok');
             CREATE TYPE app.pair AS (a int, b int);
             CREATE DOMAIN app.d AS text;
             CREATE FUNCTION app.f() RETURNS int LANGUAGE sql AS 'SELECT 1';
             CREATE TABLE keep (id int);
             CREATE VIEW over_table AS SELECT id FROM app.t;
             CREATE VIEW over_function AS SELECT app.f() AS one FROM keep;
             DROP SCHEMA app CASCADE;"])
        .unwrap();
        assert_eq!(table_names(&catalog), ["keep"]);
        assert!(catalog.enums.is_empty());
        assert!(catalog.composites.is_empty());
        assert!(catalog.domains.is_empty());
        assert!(catalog.functions.is_empty());
    }

    #[test]
    fn should_refuse_dropping_a_schema_that_holds_objects_without_cascade() {
        let setup = "CREATE TABLE app.a (id int); CREATE VIEW app.v AS SELECT id FROM app.a;
             CREATE TYPE app.mood AS ENUM ('ok'); CREATE FUNCTION app.f() RETURNS int LANGUAGE sql AS 'SELECT 1';";
        let expected = "cannot drop schema app because other objects depend on it: \
                        table app.a, view app.v, type app.mood, function app.f";
        for statement in [
            "DROP SCHEMA app;",
            "DROP SCHEMA IF EXISTS app RESTRICT;",
            "DROP SCHEMA other, app;",
        ] {
            let mut catalog = Catalog::from_ddl(&[setup]).unwrap();
            let error = replay(&mut catalog, statement).unwrap_err();
            assert_eq!(error.code, ErrorCode::SyntaxError, "{statement}");
            assert_eq!(error.message, expected, "{statement}");
            assert_eq!(table_names(&catalog), ["app.a", "app.v"], "{statement}");
            assert!(catalog.dropped_schemas.is_empty(), "{statement}");
        }
    }

    #[test]
    fn should_drop_schemas_that_hold_nothing_the_catalog_knows() {
        let cases = [
            "DROP SCHEMA app;",
            "DROP SCHEMA IF EXISTS app;",
            "CREATE SCHEMA app; DROP SCHEMA app RESTRICT;",
            "CREATE TABLE other.t (id int); DROP SCHEMA app CASCADE;",
        ];
        for ddl in cases {
            let catalog = Catalog::from_ddl(&[ddl]).unwrap_or_else(|e| panic!("{ddl}: {e}"));
            assert!(catalog.dropped_schemas.contains("app"), "{ddl}");
        }
    }

    #[test]
    fn should_drop_every_schema_of_a_statement_together() {
        let mut catalog = Catalog::from_ddl(&["CREATE TABLE a.t (id int); CREATE TABLE b.u (id int);"]).unwrap();
        let error = replay(&mut catalog, "DROP SCHEMA missing, a;").unwrap_err();
        assert_eq!(error.code, ErrorCode::SyntaxError);
        assert_eq!(
            error.message,
            "cannot drop schema a because other objects depend on it: table a.t"
        );
        assert_eq!(table_names(&catalog), ["a.t", "b.u"]);
        assert!(catalog.dropped_schemas.is_empty());

        replay(&mut catalog, "DROP SCHEMA b, a CASCADE;").unwrap();
        assert!(table_names(&catalog).is_empty());
        assert_eq!(catalog.dropped_schemas.len(), 2);
    }

    #[test]
    fn should_empty_and_recreate_the_public_schema() {
        let catalog = Catalog::from_ddl(&["CREATE TABLE users (id int); CREATE TABLE public.orders (id int);
             CREATE TABLE app.t (id int); DROP SCHEMA public CASCADE; CREATE SCHEMA public;
             CREATE TABLE after (id int);"])
        .unwrap();
        assert_eq!(table_names(&catalog), ["after", "app.t"]);
        assert!(catalog.dropped_schemas.is_empty());
    }

    #[test]
    fn should_remove_the_views_of_other_schemas_that_read_a_dropped_schema() {
        let setup = "CREATE TABLE app.t (id int); CREATE TABLE other.t (id int);
             CREATE VIEW other.over_app AS SELECT id FROM app.t;
             CREATE VIEW other.over_other AS SELECT id FROM other.t;";
        let catalog = Catalog::from_ddl(&[&format!("{setup} DROP SCHEMA app CASCADE;")]).unwrap();
        assert_eq!(table_names(&catalog), ["other.over_other", "other.t"]);
    }

    #[test]
    fn should_create_the_elements_of_a_create_schema_statement_in_that_schema() {
        let cases: [(&str, &[&str]); 5] = [
            (
                "CREATE SCHEMA app CREATE TABLE t (id int) CREATE VIEW v AS SELECT id FROM t;",
                &["app.t", "app.v"],
            ),
            (
                "SET search_path = ''; CREATE SCHEMA app CREATE TABLE t (id int);",
                &["app.t"],
            ),
            (
                "SET search_path = other; CREATE SCHEMA app CREATE TABLE t (id int); CREATE TABLE u (id int);",
                &["app.t", "other.u"],
            ),
            (
                "CREATE SCHEMA app AUTHORIZATION owner CREATE TABLE t (id int) GRANT SELECT ON t TO reader;",
                &["app.t"],
            ),
            ("CREATE SCHEMA AUTHORIZATION app CREATE TABLE t (id int);", &["app.t"]),
        ];
        for (ddl, expected) in cases {
            let catalog = Catalog::from_ddl(&[ddl]).unwrap_or_else(|e| panic!("{ddl}: {e}"));
            assert_eq!(table_names(&catalog), expected, "{ddl}");
        }
    }

    #[test]
    fn should_alter_a_table_created_by_a_schema_element() {
        let catalog = Catalog::from_ddl(&[
            "CREATE SCHEMA app CREATE TABLE t (id int) CREATE VIEW v AS SELECT id FROM t;
             ALTER TABLE app.t ADD COLUMN extra text;",
        ])
        .unwrap();
        let columns: Vec<&str> = catalog
            .get_table("app.t")
            .unwrap()
            .columns
            .iter()
            .map(|column| column.name.as_str())
            .collect();
        assert_eq!(columns, ["id", "extra"]);
        assert_eq!(
            catalog.view_dependencies["app.v"],
            [
                Dependency::Relation("app.t".to_string()),
                Dependency::Column("app.t".to_string(), "id".to_string()),
            ]
        );
    }

    #[test]
    fn should_restore_the_search_path_after_the_elements_of_a_create_schema_statement() {
        let error = Catalog::from_ddl(&["SET search_path = ''; CREATE SCHEMA app CREATE TABLE t (id int);
             CREATE TABLE u (id int);"])
        .unwrap_err();
        assert_eq!(error.message, "no schema has been selected to create \"u\" in");
    }

    #[test]
    fn should_resolve_the_elements_of_a_create_schema_statement_with_the_new_schema_in_front_of_the_search_path() {
        let cases: [(&str, &[&str]); 6] = [
            (
                "CREATE TABLE public.users (id int); CREATE SCHEMA app CREATE VIEW v AS SELECT id FROM users;",
                &["app.v", "public.users"],
            ),
            (
                "SET search_path = public; CREATE TABLE users (id int); \
                 CREATE SCHEMA app CREATE VIEW v AS SELECT id FROM users;",
                &["app.v", "public.users"],
            ),
            (
                "SET search_path = public; CREATE TABLE users (id int); \
                 CREATE SCHEMA app CREATE TABLE t (id int) \
                 CREATE VIEW v AS SELECT u.id FROM users u JOIN t ON t.id = u.id;",
                &["app.t", "app.v", "public.users"],
            ),
            (
                "SET search_path = other, public; CREATE TABLE users (id int); \
                 CREATE SCHEMA app CREATE TABLE t (id int REFERENCES users (id));",
                &["app.t", "other.users"],
            ),
            (
                "CREATE TABLE users (id int); CREATE SCHEMA app CREATE VIEW v AS SELECT id FROM users;",
                &["app.v", "users"],
            ),
            (
                "SET search_path = public; CREATE TABLE users (id int); \
                 CREATE SCHEMA app CREATE TABLE users (id int, name text) \
                 CREATE VIEW v AS SELECT name FROM users; CREATE TABLE after (id int);",
                &["app.users", "app.v", "public.after", "public.users"],
            ),
        ];
        for (ddl, expected) in cases {
            let catalog = Catalog::from_ddl(&[ddl]).unwrap_or_else(|e| panic!("{ddl}: {e}"));
            assert_eq!(table_names(&catalog), expected, "{ddl}");
        }
    }

    #[test]
    fn should_link_a_view_element_to_the_table_the_extended_search_path_resolves() {
        let catalog = Catalog::from_ddl(&["SET search_path = public; CREATE TABLE users (id int);
             CREATE SCHEMA app CREATE VIEW v AS SELECT id FROM users;"])
        .unwrap();
        assert_eq!(
            catalog.view_dependencies["app.v"],
            [
                Dependency::Relation("public.users".to_string()),
                Dependency::Column("public.users".to_string(), "id".to_string()),
            ]
        );
    }
}
