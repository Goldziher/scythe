//! Matcher `"blocking_maintenance_statement"` — SC-MIG28 drop-index-not-concurrent,
//! SC-MIG29 reindex-not-concurrent, SC-MIG30 refresh-matview-not-concurrent,
//! SC-MIG31 detach-partition-not-concurrent and SC-MIG32
//! table-rewriting-maintenance.
//!
//! Reads `matcher_args.kinds` (array of strings). Recognized values:
//! - `drop_index` — `DROP INDEX` without `CONCURRENTLY`.
//! - `reindex` — `REINDEX` without `CONCURRENTLY` (`INDEX`, `TABLE`, `SCHEMA`,
//!   `DATABASE` and `SYSTEM`).
//! - `refresh_materialized_view` — `REFRESH MATERIALIZED VIEW` without
//!   `CONCURRENTLY`, except `WITH NO DATA`, which cannot be concurrent.
//! - `detach_partition` — `ALTER TABLE ... DETACH PARTITION` without
//!   `CONCURRENTLY` (or `FINALIZE`).
//! - `table_rewrite` — `VACUUM FULL`, `CLUSTER`, `ALTER TABLE ... SET
//!   TABLESPACE`, `SET LOGGED` and `SET UNLOGGED`, which rewrite the table under
//!   `ACCESS EXCLUSIVE`, and `LOCK TABLE ... IN ACCESS EXCLUSIVE MODE` (the mode
//!   `LOCK TABLE` takes without a `IN ... MODE` clause).
//!
//! Emits one hit per lock with bindings `statement` (the operation), `target`
//! (the table, index or tables), `lock` (the mode), `blocks` (what the mode
//! blocks). The locks come from the [lock table](crate::audit::lock_table).
//!
//! Migration-safety motivation: each of these statements takes a lock that
//! blocks writes, usually reads too, for as long as it runs, and all but the
//! last kind have a `CONCURRENTLY` form that takes `SHARE UPDATE EXCLUSIVE` (or,
//! for `REFRESH MATERIALIZED VIEW`, `EXCLUSIVE`, which still allows reads)
//! instead. The `CONCURRENTLY` forms cannot run inside a transaction block
//! (`SC-MIG22`).
//!
//! `[audit.migration] pg_version` below 12 silences `reindex` and below 14
//! `detach_partition`: the `CONCURRENTLY` form the rule asks for does not exist
//! there, so the statement as written is the only one.
//!
//! An index, table or materialized view that an earlier statement of the file
//! created is exempt: it holds no rows from before the migration and no
//! deployed code uses it, so nothing can be blocked. An index is exempt when
//! its table is. A table the file dropped or rolled back, a table from the down
//! section of a migration and a table created in an earlier file of the run
//! are not exempt. Under `scythe lint`, which has no file context, each
//! statement is judged on its own and nothing is exempt, and only the parsed
//! statements are seen (`REINDEX`, `CLUSTER` and `VACUUM` need `scythe audit`).

use std::borrow::Cow;

use crate::audit::file_context::StatementScope;
use crate::audit::lock_table::{LockMode, Shape, StatementLock, locks_of};
use crate::audit::migration_settings::PgVersion;
use crate::audit::registry::MatcherHit;
use crate::types::LintContext;

/// A statement shape the matcher can be asked to look for, as `kinds` spells it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    DropIndex,
    Reindex,
    RefreshMaterializedView,
    DetachPartition,
    TableRewrite,
}

/// The values of `kinds` the matcher recognises.
pub const RECOGNIZED_KINDS: &[&str] = &[
    "drop_index",
    "reindex",
    "refresh_materialized_view",
    "detach_partition",
    "table_rewrite",
];

impl Kind {
    fn parse(name: &str) -> Option<Self> {
        match name.to_ascii_lowercase().as_str() {
            "drop_index" => Some(Self::DropIndex),
            "reindex" => Some(Self::Reindex),
            "refresh_materialized_view" => Some(Self::RefreshMaterializedView),
            "detach_partition" => Some(Self::DetachPartition),
            "table_rewrite" => Some(Self::TableRewrite),
            _ => None,
        }
    }

    /// Whether the `CONCURRENTLY` form this kind recommends exists on a server
    /// at `pg_version`. A kind without one, or whose form is not there yet,
    /// has no safer statement to ask for: `REINDEX CONCURRENTLY` needs 12 and
    /// `DETACH PARTITION CONCURRENTLY` 14.
    fn has_safer_form(self, pg_version: PgVersion) -> bool {
        match self {
            Self::Reindex => pg_version.at_least(PgVersion::REINDEX_CONCURRENTLY),
            Self::DetachPartition => pg_version.at_least(PgVersion::DETACH_PARTITION_CONCURRENTLY),
            Self::DropIndex | Self::RefreshMaterializedView | Self::TableRewrite => true,
        }
    }

    /// Whether `lock` is the statement this kind looks for, in the form with
    /// the heavy lock.
    fn matches(self, lock: &StatementLock) -> bool {
        match self {
            Self::DropIndex => lock.shape == Shape::DropIndex && !lock.concurrently,
            Self::Reindex => lock.shape == Shape::Reindex && !lock.concurrently,
            Self::RefreshMaterializedView => lock.shape == Shape::RefreshMaterializedView && !lock.concurrently,
            Self::DetachPartition => lock.shape == Shape::DetachPartition && !lock.concurrently,
            Self::TableRewrite => match lock.shape {
                Shape::VacuumFull | Shape::Cluster | Shape::TableRewrite => true,
                Shape::LockTable => lock.mode == LockMode::AccessExclusive,
                _ => false,
            },
        }
    }
}

fn read_kinds(args: &toml::Table) -> Vec<Kind> {
    args.get("kinds")
        .and_then(|value| value.as_array())
        .map(|kinds| {
            kinds
                .iter()
                .filter_map(|kind| kind.as_str().and_then(Kind::parse))
                .collect()
        })
        .unwrap_or_default()
}

/// SC-MIG28 to SC-MIG32 on a parsed statement: a hit for each lock the
/// statement takes that is of one of `matcher_args.kinds`, on a target the file
/// did not create.
pub fn match_blocking_maintenance_statement(ctx: &LintContext<'_>, args: &toml::Table) -> Vec<MatcherHit> {
    hits(ctx.file, &statement_locks(ctx), &read_kinds(args))
}

/// The same check for a statement that has no parsed form (`REINDEX`, `VACUUM
/// FULL`, `CLUSTER`, `ALTER TABLE ... SET TABLESPACE`).
pub fn match_unparsed_blocking_maintenance_statement(scope: StatementScope<'_>, args: &toml::Table) -> Vec<MatcherHit> {
    hits(scope, scope.locks(), &read_kinds(args))
}

/// The locks of the statement: the file context's, which read the text of the
/// statements the parser does not fully read, or, without a file context, the
/// parsed statement's.
fn statement_locks<'a>(ctx: &LintContext<'a>) -> Cow<'a, [StatementLock]> {
    if ctx.file.state().is_some() {
        Cow::Borrowed(ctx.file.locks())
    } else {
        Cow::Owned(locks_of(ctx.stmt, ctx.file.migration_settings()))
    }
}

fn hits(scope: StatementScope<'_>, locks: &[StatementLock], kinds: &[Kind]) -> Vec<MatcherHit> {
    let pg_version = scope.migration_settings().pg_version;
    locks
        .iter()
        .filter(|lock| {
            kinds
                .iter()
                .any(|kind| kind.has_safer_form(pg_version) && kind.matches(lock))
        })
        .filter(|lock| !scope.lock_target_created_earlier(&lock.target))
        .map(StatementLock::hit)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audit::file_context::MigrationTransaction;
    use crate::audit::matchers::test_support::{
        build_file_with_settings, build_file_with_unparsed, run_last_with_args, run_last_with_settings,
    };
    use crate::audit::migration_settings::MigrationSettings;

    const PLAIN: MigrationTransaction = MigrationTransaction::Disabled;

    fn args(kind: &str) -> toml::Table {
        let mut args = toml::Table::new();
        args.insert(
            "kinds".to_string(),
            toml::Value::Array(vec![toml::Value::String(kind.to_string())]),
        );
        args
    }

    /// The targets of the hits of the last statement of `sql`, which the parser
    /// must read.
    fn targets(kind: &str, sql: &str) -> Vec<String> {
        run_last_with_args(match_blocking_maintenance_statement, sql, &args(kind), PLAIN)
            .into_iter()
            .map(|hit| hit.bindings["target"].clone())
            .collect()
    }

    /// The targets of the hits of the last of `snippets`, whether the parser
    /// reads it or not.
    fn unparsed_targets(kind: &str, snippets: &[&str]) -> Vec<String> {
        let file = build_file_with_unparsed(snippets, PLAIN);
        match_unparsed_blocking_maintenance_statement(file.scope(snippets.len() - 1), &args(kind))
            .into_iter()
            .map(|hit| hit.bindings["target"].clone())
            .collect()
    }

    #[test]
    fn drop_index_fires_without_concurrently() {
        assert_eq!(
            targets("drop_index", "DROP INDEX orders_status_idx;"),
            ["orders_status_idx"]
        );
        assert_eq!(
            targets(
                "drop_index",
                "DROP INDEX IF EXISTS orders_status_idx, archive.orders_total_idx;"
            ),
            ["orders_status_idx", "archive.orders_total_idx"]
        );
        assert!(unparsed_targets("drop_index", &["DROP INDEX CONCURRENTLY orders_status_idx"]).is_empty());
    }

    #[test]
    fn drop_index_exempts_an_index_of_a_table_created_in_the_file() {
        let created = "CREATE TABLE tmp_items (id bigint PRIMARY KEY);\n\
                       CREATE INDEX tmp_items_idx ON tmp_items (id);\n\
                       DROP INDEX tmp_items_idx;";
        assert!(targets("drop_index", created).is_empty());
        let on_existing = "CREATE TABLE tmp_items (id bigint PRIMARY KEY);\n\
                           CREATE INDEX orders_idx ON orders (status);\n\
                           DROP INDEX orders_idx;";
        assert_eq!(targets("drop_index", on_existing), ["orders_idx"]);
        let dropped_twice = "CREATE TABLE tmp_items (id bigint PRIMARY KEY);\n\
                             CREATE INDEX tmp_items_idx ON tmp_items (id);\n\
                             DROP INDEX tmp_items_idx;\nDROP INDEX tmp_items_idx;";
        assert_eq!(targets("drop_index", dropped_twice), ["tmp_items_idx"]);
        let rolled_back = "BEGIN;\nCREATE TABLE tmp_items (id bigint);\nCREATE INDEX tmp_items_idx ON tmp_items (id);\n\
                           ROLLBACK;\nDROP INDEX tmp_items_idx;";
        assert_eq!(targets("drop_index", rolled_back), ["tmp_items_idx"]);
        let other_schema = "CREATE TABLE archive.tmp_items (id bigint);\n\
                            CREATE INDEX tmp_items_idx ON archive.tmp_items (id);\nDROP INDEX tmp_items_idx;";
        assert_eq!(targets("drop_index", other_schema), ["tmp_items_idx"]);
    }

    #[test]
    fn reindex_fires_without_concurrently() {
        let cases = [
            ("REINDEX INDEX orders_status_idx", "orders_status_idx"),
            ("REINDEX TABLE orders", "orders"),
            ("REINDEX SCHEMA public", "schema public"),
            ("REINDEX DATABASE reports", "database reports"),
            ("REINDEX (VERBOSE) TABLE orders", "orders"),
            ("REINDEX (CONCURRENTLY false) TABLE orders", "orders"),
        ];
        for (sql, target) in cases {
            assert_eq!(unparsed_targets("reindex", &[sql]), [target], "{sql}");
        }
        for sql in [
            "REINDEX INDEX CONCURRENTLY orders_status_idx",
            "REINDEX TABLE CONCURRENTLY orders",
            "REINDEX (CONCURRENTLY) TABLE orders",
        ] {
            assert!(unparsed_targets("reindex", &[sql]).is_empty(), "{sql}");
        }
    }

    #[test]
    fn reindex_exempts_what_the_file_created() {
        let table = [
            "CREATE TABLE tmp_items (id bigint PRIMARY KEY)",
            "REINDEX TABLE tmp_items",
        ];
        let index = [
            "CREATE TABLE tmp_items (id bigint PRIMARY KEY)",
            "CREATE INDEX tmp_items_idx ON tmp_items (id)",
            "REINDEX INDEX tmp_items_idx",
        ];
        let schema = [
            "CREATE TABLE tmp_items (id bigint PRIMARY KEY)",
            "REINDEX SCHEMA public",
        ];
        assert!(unparsed_targets("reindex", &table).is_empty());
        assert!(unparsed_targets("reindex", &index).is_empty());
        assert_eq!(unparsed_targets("reindex", &schema), ["schema public"]);
    }

    #[test]
    fn refresh_materialized_view_fires_without_concurrently() {
        assert_eq!(
            targets("refresh_materialized_view", "REFRESH MATERIALIZED VIEW daily_totals;"),
            ["daily_totals"]
        );
        assert_eq!(
            targets(
                "refresh_materialized_view",
                "REFRESH MATERIALIZED VIEW daily_totals WITH DATA;"
            ),
            ["daily_totals"]
        );
        // `WITH NO DATA` cannot be `CONCURRENTLY`: there is no safer form to ask for.
        assert!(
            targets(
                "refresh_materialized_view",
                "REFRESH MATERIALIZED VIEW daily_totals WITH NO DATA;"
            )
            .is_empty()
        );
        assert!(
            targets(
                "refresh_materialized_view",
                "REFRESH MATERIALIZED VIEW CONCURRENTLY daily_totals;"
            )
            .is_empty()
        );
        assert!(
            targets(
                "refresh_materialized_view",
                "CREATE MATERIALIZED VIEW daily_totals AS SELECT 1 AS total;\nREFRESH MATERIALIZED VIEW daily_totals;"
            )
            .is_empty()
        );
    }

    #[test]
    fn detach_partition_fires_without_concurrently() {
        assert_eq!(
            targets("detach_partition", "ALTER TABLE events DETACH PARTITION events_2020;"),
            ["events"]
        );
        for suffix in ["CONCURRENTLY", "FINALIZE"] {
            let sql = format!("ALTER TABLE events DETACH PARTITION events_2020 {suffix};");
            assert!(targets("detach_partition", &sql).is_empty(), "{sql}");
        }
        let created = "CREATE TABLE events (id bigint) PARTITION BY RANGE (id);\n\
                       ALTER TABLE events DETACH PARTITION events_2020;";
        assert!(targets("detach_partition", created).is_empty());
    }

    #[test]
    fn table_rewrite_fires_for_each_statement_that_rewrites_or_holds_the_table() {
        let cases = [
            ("VACUUM FULL orders", "VACUUM FULL", "orders"),
            ("VACUUM (FULL, ANALYZE) orders", "VACUUM FULL", "orders"),
            ("VACUUM FULL", "VACUUM FULL", "every table of the database"),
            ("CLUSTER orders USING orders_pkey", "CLUSTER", "orders"),
            ("CLUSTER", "CLUSTER", "every table clustered before"),
            (
                "ALTER TABLE orders SET TABLESPACE fast",
                "ALTER TABLE ... SET TABLESPACE",
                "orders",
            ),
            ("ALTER TABLE orders SET LOGGED", "ALTER TABLE ... SET LOGGED", "orders"),
            (
                "ALTER TABLE orders SET UNLOGGED",
                "ALTER TABLE ... SET UNLOGGED",
                "orders",
            ),
            ("LOCK TABLE orders", "LOCK TABLE", "orders"),
            ("LOCK TABLE orders IN ACCESS EXCLUSIVE MODE", "LOCK TABLE", "orders"),
        ];
        for (sql, statement, target) in cases {
            let file = build_file_with_unparsed(&[sql], PLAIN);
            let hits = match_unparsed_blocking_maintenance_statement(file.scope(0), &args("table_rewrite"));
            assert_eq!(hits.len(), 1, "{sql}");
            assert_eq!(hits[0].bindings["statement"], statement, "{sql}");
            assert_eq!(hits[0].bindings["target"], target, "{sql}");
            assert_eq!(hits[0].bindings["lock"], "ACCESS EXCLUSIVE", "{sql}");
            assert_eq!(hits[0].bindings["blocks"], "blocks reads and writes", "{sql}");
        }
    }

    #[test]
    fn table_rewrite_reports_lock_table_nowait_too() {
        for sql in [
            "LOCK TABLE orders IN ACCESS EXCLUSIVE MODE NOWAIT",
            "LOCK TABLE orders NOWAIT",
        ] {
            let file = build_file_with_unparsed(&[sql], PLAIN);
            let hits = match_unparsed_blocking_maintenance_statement(file.scope(0), &args("table_rewrite"));
            assert_eq!(hits.len(), 1, "{sql}");
            assert_eq!(hits[0].bindings["statement"], "LOCK TABLE", "{sql}");
            assert_eq!(hits[0].bindings["lock"], "ACCESS EXCLUSIVE", "{sql}");
        }
    }

    #[test]
    fn table_rewrite_ignores_what_does_not_rewrite_or_hold_everything() {
        let cases = [
            "VACUUM orders",
            "VACUUM (ANALYZE) orders",
            "VACUUM (FULL false) orders",
            "LOCK TABLE orders IN SHARE MODE",
            "LOCK TABLE orders IN ACCESS SHARE MODE",
            "ALTER TABLE orders ADD COLUMN note text",
            "TRUNCATE orders",
        ];
        for sql in cases {
            assert!(unparsed_targets("table_rewrite", &[sql]).is_empty(), "{sql}");
        }
    }

    #[test]
    fn table_rewrite_exempts_a_table_created_in_the_file() {
        for statement in [
            "VACUUM FULL tmp_items",
            "CLUSTER tmp_items USING tmp_items_pkey",
            "LOCK TABLE tmp_items",
            "ALTER TABLE tmp_items SET LOGGED",
            "ALTER TABLE tmp_items SET TABLESPACE fast",
        ] {
            assert!(
                unparsed_targets(
                    "table_rewrite",
                    &["CREATE TABLE tmp_items (id bigint PRIMARY KEY)", statement]
                )
                .is_empty(),
                "{statement}"
            );
        }
    }

    #[test]
    fn a_kind_matches_only_its_own_statement() {
        let drop_index = ["DROP INDEX orders_status_idx"];
        let reindex = ["REINDEX TABLE orders"];
        for other in [
            "reindex",
            "refresh_materialized_view",
            "detach_partition",
            "table_rewrite",
        ] {
            assert!(unparsed_targets(other, &drop_index).is_empty(), "{other}");
        }
        for other in [
            "drop_index",
            "refresh_materialized_view",
            "detach_partition",
            "table_rewrite",
        ] {
            assert!(unparsed_targets(other, &reindex).is_empty(), "{other}");
        }
    }

    #[test]
    fn several_kinds_fire_on_their_own_statements() {
        let mut args = toml::Table::new();
        args.insert(
            "kinds".to_string(),
            toml::Value::Array(
                ["drop_index", "reindex"]
                    .iter()
                    .map(|kind| toml::Value::String((*kind).to_string()))
                    .collect(),
            ),
        );
        for sql in ["DROP INDEX orders_status_idx", "REINDEX TABLE orders"] {
            let file = build_file_with_unparsed(&[sql], PLAIN);
            assert_eq!(
                match_unparsed_blocking_maintenance_statement(file.scope(0), &args).len(),
                1,
                "{sql}"
            );
        }
    }

    #[test]
    fn unknown_or_missing_kinds_fire_on_nothing() {
        let sql = ["DROP INDEX orders_status_idx"];
        let file = build_file_with_unparsed(&sql, PLAIN);
        assert!(match_unparsed_blocking_maintenance_statement(file.scope(0), &toml::Table::new()).is_empty());
        assert!(match_unparsed_blocking_maintenance_statement(file.scope(0), &args("drop_indexes")).is_empty());
        let mut wrong_type = toml::Table::new();
        wrong_type.insert("kinds".to_string(), toml::Value::String("drop_index".to_string()));
        assert!(match_unparsed_blocking_maintenance_statement(file.scope(0), &wrong_type).is_empty());
    }

    #[test]
    fn kinds_are_case_insensitive_and_all_recognized() {
        for kind in RECOGNIZED_KINDS {
            assert!(Kind::parse(kind).is_some(), "{kind}");
            assert!(Kind::parse(&kind.to_ascii_uppercase()).is_some(), "{kind}");
        }
        assert!(Kind::parse("create_index").is_none());
    }

    #[test]
    fn the_parsed_statement_is_judged_on_its_own_without_a_file_context() {
        use crate::audit::file_context::StatementScope;
        use scythe_core::analyzer::AnalyzedQuery;
        use scythe_core::catalog::Catalog;
        use scythe_core::dialect::SqlDialect;
        use scythe_core::parser::Annotations;
        use sqlparser::dialect::PostgreSqlDialect;
        use sqlparser::parser::Parser;

        let sql = "DROP INDEX orders_status_idx;";
        let stmt = Parser::parse_sql(&PostgreSqlDialect {}, sql).unwrap().remove(0);
        let analyzed = AnalyzedQuery::default();
        let annotations = Annotations::default();
        let catalog = Catalog::from_ddl(&[]).unwrap();
        let ctx = LintContext::new(sql, &stmt, &analyzed, &catalog, &annotations, SqlDialect::PostgreSQL);
        assert!(ctx.file.state().is_none());
        let found = match_blocking_maintenance_statement(&ctx, &args("drop_index"));
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].bindings["target"], "orders_status_idx");
        assert!(match_unparsed_blocking_maintenance_statement(StatementScope::none(), &args("drop_index")).is_empty());
    }

    fn settings_at(pg_version: u32) -> MigrationSettings {
        MigrationSettings::default().with_pg_version(PgVersion::new(pg_version).unwrap())
    }

    /// The targets of the hits of the unparsed `statement` for `kind` on a
    /// server at `pg_version`.
    fn unparsed_targets_at(kind: &str, statement: &str, pg_version: u32) -> Vec<String> {
        let file = build_file_with_settings(&[statement], settings_at(pg_version));
        match_unparsed_blocking_maintenance_statement(file.scope(0), &args(kind))
            .into_iter()
            .map(|hit| hit.bindings["target"].clone())
            .collect()
    }

    #[test]
    fn reindex_is_reported_only_where_reindex_concurrently_exists() {
        for (pg_version, expected) in [(9, false), (10, false), (11, false), (12, true), (14, true), (15, true)] {
            assert_eq!(
                unparsed_targets_at("reindex", "REINDEX TABLE orders", pg_version) == ["orders"],
                expected,
                "PostgreSQL {pg_version}"
            );
        }
    }

    #[test]
    fn detach_partition_is_reported_only_where_the_concurrent_form_exists() {
        let sql = "ALTER TABLE measurements DETACH PARTITION measurements_2024";
        for (pg_version, expected) in [(11, 0), (12, 0), (13, 0), (14, 1), (15, 1)] {
            let found = run_last_with_settings(
                match_blocking_maintenance_statement,
                sql,
                &args("detach_partition"),
                settings_at(pg_version),
            );
            assert_eq!(found.len(), expected, "PostgreSQL {pg_version}");
        }
    }

    #[test]
    fn the_other_kinds_do_not_depend_on_the_version() {
        let cases = [
            ("drop_index", "DROP INDEX orders_status_idx;"),
            ("refresh_materialized_view", "REFRESH MATERIALIZED VIEW daily_totals;"),
            ("table_rewrite", "LOCK TABLE orders;"),
        ];
        for (kind, sql) in cases {
            for pg_version in [9, 11, 12, 14, 15] {
                let found = run_last_with_settings(
                    match_blocking_maintenance_statement,
                    sql,
                    &args(kind),
                    settings_at(pg_version),
                );
                assert_eq!(found.len(), 1, "{kind} on PostgreSQL {pg_version}");
            }
        }
    }
}
