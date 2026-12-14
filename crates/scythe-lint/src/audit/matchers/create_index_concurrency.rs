//! Matcher `"create_index_concurrency"` — SC-MIG03
//! require-concurrent-index-creation.
//!
//! Takes no `matcher_args`. Fires on `CREATE INDEX` statements that omit the
//! `CONCURRENTLY` modifier. Emits a hit with bindings `index` (or `<unnamed>`)
//! and `table`.
//!
//! Migration-safety motivation: non-concurrent index creation takes a `SHARE`
//! lock on the table for the duration of the build, blocking writes (reads
//! still run). Always use `CREATE INDEX CONCURRENTLY` in production
//! migrations.
//!
//! An index on a table created earlier in the same file is exempt: the table is
//! new, so it holds no rows from before the migration and no deployed code
//! reads or writes it yet, and an index build on it blocks nothing. A table
//! the file dropped or rolled back, a table from the down section of a
//! migration, and a table created in an earlier file of the same run are not
//! exempt. The table is matched through the schema an unqualified name
//! resolves to, so an index on `posts` is not exempt because `archive.posts`
//! was created. A materialized view created earlier in the file is exempt for
//! the same reason; `CREATE TABLE IF NOT EXISTS` and `CREATE MATERIALIZED VIEW
//! IF NOT EXISTS` are not, since the relation may exist already, with rows.

use sqlparser::ast::Statement;

use crate::audit::registry::MatcherHit;
use crate::types::LintContext;

/// SC-MIG03: a hit for each `CREATE INDEX` without `CONCURRENTLY` on a table
/// the file did not create.
pub fn match_create_index_concurrency(ctx: &LintContext<'_>, _args: &toml::Table) -> Vec<MatcherHit> {
    let Statement::CreateIndex(idx) = ctx.stmt else {
        return Vec::new();
    };
    if idx.concurrently || ctx.file.table_created_earlier(&idx.table_name) {
        return Vec::new();
    }
    let mut hit = MatcherHit::empty();
    let index_name = idx
        .name
        .as_ref()
        .map(|n| n.to_string())
        .unwrap_or_else(|| "<unnamed>".to_string());
    hit.bindings.insert("index".to_string(), index_name);
    hit.bindings.insert("table".to_string(), idx.table_name.to_string());
    vec![hit]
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

    #[test]
    fn fires_on_non_concurrent_create_index() {
        let sql = "CREATE INDEX idx_users_email ON users(email);";
        let (stmt, analyzed, catalog, annotations) = make_parts(sql);
        let ctx = make_ctx(sql, &stmt, &analyzed, &catalog, &annotations);
        let hits = match_create_index_concurrency(&ctx, &toml::Table::new());
        assert_eq!(hits.len(), 1);
        assert_eq!(
            hits[0].bindings.get("index").map(|s| s.as_str()),
            Some("idx_users_email")
        );
        assert_eq!(hits[0].bindings.get("table").map(|s| s.as_str()), Some("users"));
    }

    #[test]
    fn no_match_concurrent_create_index() {
        let sql = "CREATE INDEX CONCURRENTLY idx_users_email ON users(email);";
        let (stmt, analyzed, catalog, annotations) = make_parts(sql);
        let ctx = make_ctx(sql, &stmt, &analyzed, &catalog, &annotations);
        let hits = match_create_index_concurrency(&ctx, &toml::Table::new());
        assert!(hits.is_empty());
    }

    #[test]
    fn no_match_unrelated_statement() {
        let sql = "SELECT 1;";
        let (stmt, analyzed, catalog, annotations) = make_parts(sql);
        let ctx = make_ctx(sql, &stmt, &analyzed, &catalog, &annotations);
        let hits = match_create_index_concurrency(&ctx, &toml::Table::new());
        assert!(hits.is_empty());
    }

    #[test]
    fn unnamed_index_uses_placeholder_binding() {
        let sql = "CREATE INDEX ON users(email);";
        let (stmt, analyzed, catalog, annotations) = make_parts(sql);
        let ctx = make_ctx(sql, &stmt, &analyzed, &catalog, &annotations);
        let hits = match_create_index_concurrency(&ctx, &toml::Table::new());
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].bindings.get("index").map(|s| s.as_str()), Some("<unnamed>"));
    }

    use crate::audit::file_context::MigrationTransaction;
    use crate::audit::matchers::test_support::{run_last, run_last_with_unparsed};

    #[test]
    fn exempts_index_on_table_created_earlier_in_the_file() {
        let sql = "CREATE TABLE posts (id BIGINT PRIMARY KEY, title TEXT NOT NULL);\n\
                   CREATE INDEX posts_title_idx ON posts (title);";
        assert!(run_last(match_create_index_concurrency, sql, MigrationTransaction::Disabled).is_empty());
    }

    #[test]
    fn exempts_schema_qualified_reference_to_created_table() {
        let sql = "CREATE TABLE public.posts (id BIGINT);\nCREATE INDEX i ON posts (id);";
        assert!(run_last(match_create_index_concurrency, sql, MigrationTransaction::Disabled).is_empty());
    }

    #[test]
    fn still_fires_for_an_index_on_a_different_table() {
        let sql = "CREATE TABLE posts (id BIGINT);\nCREATE INDEX users_email_idx ON users (email);";
        let hits = run_last(match_create_index_concurrency, sql, MigrationTransaction::Disabled);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].bindings.get("table").map(|s| s.as_str()), Some("users"));
    }

    #[test]
    fn still_fires_when_the_table_was_dropped_and_not_recreated() {
        let sql = "CREATE TABLE posts (id BIGINT);\nDROP TABLE posts;\nCREATE INDEX i ON posts (id);";
        assert_eq!(
            run_last(match_create_index_concurrency, sql, MigrationTransaction::Disabled).len(),
            1
        );
    }

    #[test]
    fn still_fires_for_a_table_created_in_an_earlier_file() {
        let sql = "CREATE INDEX posts_title_idx ON posts (title);";
        assert_eq!(
            run_last(match_create_index_concurrency, sql, MigrationTransaction::Disabled).len(),
            1
        );
    }

    #[test]
    fn still_fires_for_an_unqualified_index_on_a_table_created_in_another_schema() {
        let sql = "CREATE TABLE archive.posts (id BIGINT);\nCREATE INDEX ON posts (id);";
        assert_eq!(
            run_last(match_create_index_concurrency, sql, MigrationTransaction::Disabled).len(),
            1
        );
    }

    #[test]
    fn exempts_an_index_on_a_table_created_in_the_search_path_schema() {
        let sql = "SET search_path = archive, public;\nCREATE TABLE posts (id BIGINT);\nCREATE INDEX ON posts (id);";
        assert!(run_last(match_create_index_concurrency, sql, MigrationTransaction::Disabled).is_empty());
    }

    #[test]
    fn still_fires_after_discard_all_returns_the_search_path_to_its_default() {
        let sql =
            "SET search_path = archive;\nCREATE TABLE posts (id INT);\nDISCARD ALL;\nCREATE INDEX i ON posts (id);";
        assert_eq!(
            run_last(match_create_index_concurrency, sql, MigrationTransaction::Disabled).len(),
            1
        );
    }

    #[test]
    fn exempts_an_index_on_a_table_created_under_a_search_path_a_literal_set_config_set() {
        let sql = "SELECT pg_catalog.set_config('search_path', 'archive, public', false);\nCREATE TABLE posts (id INT);\nCREATE INDEX i ON posts (id);";
        assert!(run_last(match_create_index_concurrency, sql, MigrationTransaction::Disabled).is_empty());
    }

    #[test]
    fn still_fires_when_the_creation_was_rolled_back() {
        let sql =
            "BEGIN;\nSAVEPOINT s;\nCREATE TABLE posts (id BIGINT);\nROLLBACK TO s;\nCREATE INDEX i ON posts (id);";
        assert_eq!(
            run_last(match_create_index_concurrency, sql, MigrationTransaction::Disabled).len(),
            1
        );
    }

    #[test]
    fn still_fires_for_the_down_section_of_a_migration() {
        let sql = "-- migrate:up\nCREATE TABLE posts (id BIGINT);\n-- migrate:down\nCREATE INDEX i ON posts (id);";
        assert_eq!(
            run_last(match_create_index_concurrency, sql, MigrationTransaction::Disabled).len(),
            1
        );
    }

    #[test]
    fn exempts_an_index_on_a_renamed_new_table() {
        let sql =
            "CREATE TABLE posts (id BIGINT);\nALTER TABLE posts RENAME TO articles;\nCREATE INDEX i ON articles (id);";
        assert!(run_last(match_create_index_concurrency, sql, MigrationTransaction::Disabled).is_empty());
    }

    #[test]
    fn still_fires_after_a_statement_the_parser_rejected_called_set_config_by_a_quoted_name() {
        let calls = [
            "SELECT set_config('search_path', n, false) FROM names WHERE",
            "SELECT \"set_config\"('search_path', n, false) FROM names WHERE",
            "SELECT pg_catalog.\"set_config\"('search_path', n, false) FROM names WHERE",
            "SELECT \"SET_CONFIG\"('search_path', n, false) FROM names WHERE",
        ];
        for call in calls {
            let snippets = ["CREATE TABLE posts (id BIGINT)", call, "CREATE INDEX i ON posts (id)"];
            let hits = run_last_with_unparsed(
                match_create_index_concurrency,
                &snippets,
                &[],
                MigrationTransaction::Disabled,
            );
            assert_eq!(hits.len(), 1, "{call}");
        }
    }

    #[test]
    fn exempts_an_index_on_a_materialized_view_created_earlier_in_the_file() {
        let sql = "CREATE MATERIALIZED VIEW stats AS SELECT 1 AS n;\nCREATE UNIQUE INDEX stats_n_idx ON stats (n);";
        assert!(run_last(match_create_index_concurrency, sql, MigrationTransaction::Disabled).is_empty());
    }

    #[test]
    fn still_fires_for_a_materialized_view_that_may_hold_readers() {
        let preambles = [
            "CREATE MATERIALIZED VIEW IF NOT EXISTS stats AS SELECT 1 AS n;",
            "CREATE MATERIALIZED VIEW archive.stats AS SELECT 1 AS n;",
            "CREATE MATERIALIZED VIEW stats AS SELECT 1 AS n;\nDROP MATERIALIZED VIEW stats;",
            "BEGIN;\nSAVEPOINT s;\nCREATE MATERIALIZED VIEW stats AS SELECT 1 AS n;\nROLLBACK TO s;",
            "-- migrate:up\nCREATE MATERIALIZED VIEW stats AS SELECT 1 AS n;\n-- migrate:down",
        ];
        for preamble in preambles {
            let sql = format!("{preamble}\nCREATE INDEX stats_n_idx ON stats (n);");
            assert_eq!(
                run_last(match_create_index_concurrency, &sql, MigrationTransaction::Disabled).len(),
                1,
                "{sql}"
            );
        }
    }

    #[test]
    fn an_idempotent_enum_do_block_does_not_take_the_exemption_from_a_table_created_after_it() {
        let block = "DO $$ BEGIN CREATE TYPE mood AS ENUM ('ok'); EXCEPTION WHEN duplicate_object THEN NULL; END $$";
        let snippets = [block, "CREATE TABLE posts (id BIGINT)", "CREATE INDEX i ON posts (id)"];
        let hits = run_last_with_unparsed(
            match_create_index_concurrency,
            &snippets,
            &[],
            MigrationTransaction::Disabled,
        );
        assert!(hits.is_empty());
    }

    #[test]
    fn a_do_block_that_may_change_the_search_path_takes_the_exemption_from_a_table_created_after_it() {
        let blocks = [
            "DO $$ BEGIN SET search_path = archive; END $$",
            "DO $$ BEGIN PERFORM set_config('search_path', 'archive', false); END $$",
            "DO $$ BEGIN EXECUTE 'SET search_path = archive'; END $$",
        ];
        for block in blocks {
            let snippets = [block, "CREATE TABLE posts (id BIGINT)", "CREATE INDEX i ON posts (id)"];
            let hits = run_last_with_unparsed(
                match_create_index_concurrency,
                &snippets,
                &[],
                MigrationTransaction::Disabled,
            );
            assert_eq!(hits.len(), 1, "{block}");
        }
    }

    #[test]
    fn a_renamed_or_moved_materialized_view_is_exempt_only_under_its_new_name() {
        const CREATE_VIEW: &str = "CREATE MATERIALIZED VIEW stats AS SELECT 1 AS id;";
        let relocations = [
            ("ALTER MATERIALIZED VIEW stats RENAME TO totals;", "totals"),
            ("ALTER TABLE stats RENAME TO totals;", "totals"),
            ("ALTER MATERIALIZED VIEW stats SET SCHEMA archive;", "archive.stats"),
            ("ALTER TABLE stats SET SCHEMA archive;", "archive.stats"),
        ];
        for (relocation, new_name) in relocations {
            let index_on_old = [CREATE_VIEW, relocation, "CREATE INDEX ON stats (id);"];
            let hits = run_last_with_unparsed(
                match_create_index_concurrency,
                &index_on_old,
                &[],
                MigrationTransaction::Disabled,
            );
            assert_eq!(hits.len(), 1, "{index_on_old:?}");
            let on_new = format!("CREATE INDEX ON {new_name} (id);");
            let index_on_new = [CREATE_VIEW, relocation, on_new.as_str()];
            let hits = run_last_with_unparsed(
                match_create_index_concurrency,
                &index_on_new,
                &[],
                MigrationTransaction::Disabled,
            );
            assert!(hits.is_empty(), "{index_on_new:?}");
        }
    }
}
