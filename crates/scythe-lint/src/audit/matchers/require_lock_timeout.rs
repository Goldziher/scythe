//! Matcher `"require_lock_timeout"` — SC-MIG20 require-lock-timeout.
//!
//! Takes no `matcher_args`. Fires on the first statement of a transaction (or,
//! outside one, of a session) that takes a lock of `SHARE` or stronger on a table the file did not create, when no `lock_timeout` is in
//! effect there. Emits a hit with bindings `statement` (the operation), `target`
//! (the table, index or tables locked), `lock` (the lock mode) and `blocks`
//! (what the mode blocks).
//!
//! Silent for every statement when `[audit.migration]
//! lock_timeout_set_externally = true`: the role, database or connection sets
//! `lock_timeout`, which no file shows.
//!
//! Migration-safety motivation: a lock request queues behind every transaction
//! that holds a conflicting lock, and while it waits the requests that conflict
//! with it queue behind it. An `ACCESS EXCLUSIVE` request that waits for a
//! long-running query therefore stops every query that arrives after it, which
//! is how a one-line `ALTER TABLE` becomes an outage. `SET lock_timeout` makes
//! the statement give up instead.
//!
//! The locks come from the [lock table](crate::audit::lock_table); the
//! timeout in effect from the file context: a `SET lock_timeout` (or a
//! `set_config('lock_timeout', ...)` with literal arguments) earlier in the
//! file, `SET LOCAL` only inside the transaction that made it, `RESET` and
//! `DEFAULT` taking it back, and `0` (in any unit) meaning no timeout. Code the
//! audit does not follow (a `DO` block, a `CALL`, a statement the parser
//! rejected that sets a parameter) may have set one, and then the rule stays
//! silent until the file sets it again.
//!
//! A statement on a table, materialized view or index of a table that the file
//! created earlier is exempt: nothing can be blocked. That includes the indexes
//! PostgreSQL creates for a `PRIMARY KEY`, `UNIQUE` or `EXCLUDE` constraint of
//! such a table. One finding per transaction, or per session section for
//! statements outside one, on the first statement that needs a timeout: later
//! statements in the same span have the same fix. A statement whose finding an
//! inline `ignore[SC-MIG20]` suppresses does not count as reported: the next
//! statement of the span that needs a timeout is. `LOCK TABLE ... NOWAIT` never
//! waits, so it needs none. A timeout set only after the statement does not
//! cover it. A timeout the role or the database sets (`ALTER ROLE ... SET
//! lock_timeout`) is not visible in the file; a project that sets one can turn
//! the rule off.

use crate::audit::file_context::StatementScope;
use crate::audit::lock_table::StatementLock;
use crate::audit::registry::MatcherHit;
use crate::types::LintContext;

/// SC-MIG20 on a parsed statement: a hit for the first statement of a
/// transaction (or session section) whose lock of `SHARE` or
/// stronger is requested with no `lock_timeout` in effect.
pub fn match_require_lock_timeout(ctx: &LintContext<'_>, _args: &toml::Table) -> Vec<MatcherHit> {
    hits(ctx.file)
}

/// The same check for a statement that has no parsed form (`REINDEX`, `VACUUM
/// FULL`, `CLUSTER`, `DROP INDEX CONCURRENTLY`).
pub fn match_unparsed_require_lock_timeout(scope: StatementScope<'_>, _args: &toml::Table) -> Vec<MatcherHit> {
    hits(scope)
}

/// The id of the rule this matcher implements, which an inline annotation
/// names.
const RULE_ID: &str = "SC-MIG20";

/// The strongest lock of the statement that needs a `lock_timeout` the
/// statement does not have. A request that does not wait (`LOCK TABLE ...
/// NOWAIT`) fails at once, so a timeout would change nothing.
fn unguarded_lock(scope: StatementScope<'_>) -> Option<&StatementLock> {
    if scope.lock_timeout().bounds_the_wait() {
        return None;
    }
    scope
        .locks()
        .iter()
        .filter(|lock| {
            lock.waits && lock.mode.warrants_lock_timeout() && !scope.lock_target_created_earlier(&lock.target)
        })
        .reduce(|strongest, lock| if lock.mode > strongest.mode { lock } else { strongest })
}

fn hits(scope: StatementScope<'_>) -> Vec<MatcherHit> {
    if scope.migration_settings().lock_timeout_set_externally {
        return Vec::new();
    }
    let Some(lock) = unguarded_lock(scope) else {
        return Vec::new();
    };
    let file = scope.file();
    let reported_earlier = file
        .first_lock_timeout_report(scope.index(), |position| {
            !file.is_suppressed(RULE_ID, position) && unguarded_lock(file.scope(position)).is_some()
        })
        .is_some_and(|first| first < scope.index());
    if reported_earlier {
        return Vec::new();
    }
    vec![lock.hit()]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audit::file_context::MigrationTransaction;
    use crate::audit::matchers::test_support::{
        build_file, build_file_with_settings, build_file_with_unparsed, parse_with_starts, run_last,
        run_last_with_settings,
    };
    use crate::audit::migration_settings::MigrationSettings;
    use crate::audit::suppression::SuppressionSet;
    use scythe_core::dialect::SqlDialect;

    const PLAIN: MigrationTransaction = MigrationTransaction::Disabled;

    fn found(sql: &str) -> Vec<MatcherHit> {
        run_last(match_require_lock_timeout, sql, PLAIN)
    }

    /// The statements of `snippets` the matcher fires on, by index, whether the
    /// parser reads them or not.
    fn fired_on(snippets: &[&str], mode: MigrationTransaction) -> Vec<usize> {
        let file = build_file_with_unparsed(snippets, mode);
        (0..snippets.len())
            .filter(|index| !match_unparsed_require_lock_timeout(file.scope(*index), &toml::Table::new()).is_empty())
            .collect()
    }

    #[test]
    fn fires_on_a_locking_statement_without_a_timeout() {
        let hits = found("ALTER TABLE accounts ADD COLUMN nickname text;");
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].bindings["statement"], "ALTER TABLE ... ADD COLUMN");
        assert_eq!(hits[0].bindings["target"], "accounts");
        assert_eq!(hits[0].bindings["lock"], "ACCESS EXCLUSIVE");
        assert_eq!(hits[0].bindings["blocks"], "blocks reads and writes");
    }

    #[test]
    fn fires_for_each_statement_that_takes_a_heavy_lock() {
        let cases = [
            (
                "CREATE INDEX accounts_idx ON accounts (nickname);",
                "CREATE INDEX",
                "SHARE",
            ),
            ("DROP TABLE accounts;", "DROP TABLE", "ACCESS EXCLUSIVE"),
            ("TRUNCATE accounts;", "TRUNCATE", "ACCESS EXCLUSIVE"),
            ("LOCK TABLE accounts IN SHARE MODE;", "LOCK TABLE", "SHARE"),
            (
                "ALTER TABLE accounts ADD CONSTRAINT accounts_org_fk FOREIGN KEY (org_id) REFERENCES orgs (id);",
                "ALTER TABLE ... ADD FOREIGN KEY",
                "SHARE ROW EXCLUSIVE",
            ),
            (
                "CREATE TRIGGER accounts_audit BEFORE INSERT ON accounts FOR EACH ROW EXECUTE FUNCTION audit();",
                "CREATE TRIGGER",
                "SHARE ROW EXCLUSIVE",
            ),
            (
                "DROP TRIGGER accounts_audit ON accounts;",
                "DROP TRIGGER",
                "ACCESS EXCLUSIVE",
            ),
            (
                "LOCK TABLE accounts IN ACCESS EXCLUSIVE MODE;",
                "LOCK TABLE",
                "ACCESS EXCLUSIVE",
            ),
            (
                "REFRESH MATERIALIZED VIEW daily_totals;",
                "REFRESH MATERIALIZED VIEW",
                "ACCESS EXCLUSIVE",
            ),
        ];
        for (sql, statement, lock) in cases {
            let hits = found(sql);
            assert_eq!(hits.len(), 1, "{sql}");
            assert_eq!(hits[0].bindings["statement"], statement, "{sql}");
            assert_eq!(hits[0].bindings["lock"], lock, "{sql}");
        }
    }

    #[test]
    fn share_update_exclusive_statements_need_no_timeout() {
        // `SHARE UPDATE EXCLUSIVE` conflicts only with itself and stronger modes,
        // so waiting for it never blocks a plain read or write.
        for sql in [
            "CREATE INDEX CONCURRENTLY accounts_idx ON accounts (nickname);",
            "ALTER TABLE accounts VALIDATE CONSTRAINT accounts_org_fk;",
            "LOCK TABLE accounts IN SHARE UPDATE EXCLUSIVE MODE;",
        ] {
            assert!(found(sql).is_empty(), "{sql}");
        }
        assert_eq!(
            fired_on(
                &[
                    "REINDEX TABLE CONCURRENTLY accounts",
                    "DROP INDEX CONCURRENTLY accounts_idx",
                    "ALTER TABLE accounts DETACH PARTITION accounts_2024 CONCURRENTLY;"
                ],
                PLAIN
            ),
            Vec::<usize>::new()
        );
    }

    #[test]
    fn fires_on_a_create_table_that_locks_an_existing_table() {
        let hits = found("CREATE TABLE orders (id bigint, account_id bigint REFERENCES accounts (id));");
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].bindings["target"], "accounts");
        assert_eq!(hits[0].bindings["lock"], "SHARE ROW EXCLUSIVE");
        let hits = found("CREATE TABLE events_2024 PARTITION OF events FOR VALUES FROM (1) TO (2);");
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].bindings["target"], "events");
        assert_eq!(hits[0].bindings["lock"], "ACCESS EXCLUSIVE");
        let created = "CREATE TABLE accounts (id bigint PRIMARY KEY);\n\
                       CREATE TABLE orders (id bigint, account_id bigint REFERENCES accounts (id));";
        assert!(found(created).is_empty());
    }

    #[test]
    fn reports_the_strongest_lock_of_a_statement() {
        let hits = found(
            "ALTER TABLE accounts VALIDATE CONSTRAINT accounts_org_fk, ADD COLUMN nickname text, \
             ADD CONSTRAINT accounts_age_fk FOREIGN KEY (age_id) REFERENCES ages (id);",
        );
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].bindings["statement"], "ALTER TABLE ... ADD COLUMN");
        assert_eq!(hits[0].bindings["lock"], "ACCESS EXCLUSIVE");
    }

    #[test]
    fn a_timeout_set_before_the_statement_covers_it() {
        let cases = [
            "SET lock_timeout = '5s';\nALTER TABLE accounts ADD COLUMN nickname text;",
            "SET lock_timeout TO 5000;\nALTER TABLE accounts ADD COLUMN nickname text;",
            "SET SESSION lock_timeout = '5s';\nALTER TABLE accounts ADD COLUMN nickname text;",
            "SELECT set_config('lock_timeout', '5s', false);\nALTER TABLE accounts ADD COLUMN nickname text;",
            "BEGIN;\nSET LOCAL lock_timeout = '5s';\nALTER TABLE accounts ADD COLUMN nickname text;\nCOMMIT;",
            "BEGIN;\nSET lock_timeout = '5s';\nALTER TABLE accounts ADD COLUMN nickname text;\nCOMMIT;",
            "SET lock_timeout = '5s';\nBEGIN;\nALTER TABLE accounts ADD COLUMN nickname text;\nCOMMIT;",
        ];
        for sql in cases {
            assert!(found(sql).is_empty(), "{sql}");
        }
    }

    #[test]
    fn a_timeout_that_is_zero_unset_or_set_too_late_does_not_cover_the_statement() {
        let cases = [
            "SET lock_timeout = 0;\nALTER TABLE accounts ADD COLUMN nickname text;",
            "SET lock_timeout = '0';\nALTER TABLE accounts ADD COLUMN nickname text;",
            "SET lock_timeout = '0ms';\nALTER TABLE accounts ADD COLUMN nickname text;",
            "SET lock_timeout = '5s';\nSET lock_timeout = 0;\nALTER TABLE accounts ADD COLUMN nickname text;",
            "SET lock_timeout = '5s';\nRESET lock_timeout;\nALTER TABLE accounts ADD COLUMN nickname text;",
            "SET lock_timeout = '5s';\nSET lock_timeout = DEFAULT;\nALTER TABLE accounts ADD COLUMN nickname text;",
            "SET lock_timeout = '5s';\nRESET ALL;\nALTER TABLE accounts ADD COLUMN nickname text;",
            "SET lock_timeout = '5s';\nDISCARD ALL;\nALTER TABLE accounts ADD COLUMN nickname text;",
            "SET statement_timeout = '5s';\nALTER TABLE accounts ADD COLUMN nickname text;",
            "SET other.lock_timeout = '5s';\nALTER TABLE accounts ADD COLUMN nickname text;",
        ];
        for sql in cases {
            assert_eq!(found(sql).len(), 1, "{sql}");
        }
    }

    #[test]
    fn set_local_only_covers_its_own_transaction() {
        let after_commit =
            "BEGIN;\nSET LOCAL lock_timeout = '5s';\nCOMMIT;\nALTER TABLE accounts ADD COLUMN nickname text;";
        let after_rollback =
            "BEGIN;\nSET lock_timeout = '5s';\nROLLBACK;\nALTER TABLE accounts ADD COLUMN nickname text;";
        let outside = "SET LOCAL lock_timeout = '5s';\nALTER TABLE accounts ADD COLUMN nickname text;";
        let after_savepoint_rollback = "BEGIN;\nSAVEPOINT before_timeout;\nSET lock_timeout = '5s';\n\
             ROLLBACK TO before_timeout;\nALTER TABLE accounts ADD COLUMN nickname text;";
        for sql in [after_commit, after_rollback, outside, after_savepoint_rollback] {
            assert_eq!(found(sql).len(), 1, "{sql}");
        }
    }

    #[test]
    fn a_timeout_set_only_after_the_statement_does_not_cover_it() {
        assert_eq!(
            fired_on(
                &[
                    "ALTER TABLE accounts ADD COLUMN nickname text;",
                    "SET lock_timeout = '5s';"
                ],
                PLAIN
            ),
            [0]
        );
    }

    #[test]
    fn a_table_created_in_the_file_has_nothing_to_block() {
        let cases = [
            "CREATE TABLE accounts (id bigint PRIMARY KEY);\nALTER TABLE accounts ADD COLUMN nickname text;",
            "CREATE TABLE accounts (id bigint PRIMARY KEY);\nCREATE INDEX accounts_idx ON accounts (id);\nDROP TABLE accounts;",
            "CREATE MATERIALIZED VIEW daily_totals AS SELECT 1 AS total;\nREFRESH MATERIALIZED VIEW daily_totals;",
        ];
        for sql in cases {
            assert!(found(sql).is_empty(), "{sql}");
        }
    }

    #[test]
    fn a_table_that_only_looks_created_is_not_exempt() {
        let cases = [
            "CREATE TABLE IF NOT EXISTS accounts (id bigint);\nALTER TABLE accounts ADD COLUMN nickname text;",
            "CREATE TABLE other (id bigint);\nALTER TABLE accounts ADD COLUMN nickname text;",
            "CREATE TABLE archive.accounts (id bigint);\nALTER TABLE accounts ADD COLUMN nickname text;",
            "CREATE TABLE accounts (id bigint);\nDROP TABLE accounts;\nALTER TABLE accounts ADD COLUMN nickname text;",
            "BEGIN;\nCREATE TABLE accounts (id bigint);\nROLLBACK;\nALTER TABLE accounts ADD COLUMN nickname text;",
        ];
        for sql in cases {
            assert_eq!(found(sql).len(), 1, "{sql}");
        }
    }

    #[test]
    fn fires_once_per_transaction() {
        let sql = "BEGIN;\nALTER TABLE accounts ADD COLUMN nickname text;\nALTER TABLE accounts ADD COLUMN bio text;\n\
                   COMMIT;\nBEGIN;\nALTER TABLE accounts ADD COLUMN age integer;\nALTER TABLE accounts DROP COLUMN age;\nCOMMIT;";
        let snippets: Vec<&str> = sql.lines().collect();
        assert_eq!(fired_on(&snippets, PLAIN), [1, 5]);
    }

    #[test]
    fn fires_once_for_statements_outside_a_transaction() {
        let snippets = [
            "ALTER TABLE accounts ADD COLUMN nickname text;",
            "ALTER TABLE accounts ADD COLUMN bio text;",
            "DROP TABLE legacy;",
        ];
        assert_eq!(fired_on(&snippets, PLAIN), [0]);
    }

    #[test]
    fn a_runner_transaction_is_one_span_and_each_section_is_its_own() {
        let snippets = [
            "-- migrate:up",
            "ALTER TABLE accounts ADD COLUMN nickname text;",
            "ALTER TABLE accounts ADD COLUMN bio text;",
            "-- migrate:down",
            "ALTER TABLE accounts DROP COLUMN bio;",
        ];
        let sql = snippets.join("\n");
        let file = crate::audit::matchers::test_support::build_file(&sql, MigrationTransaction::Auto);
        let fired: Vec<usize> = (0..file_statement_count(&sql))
            .filter(|index| !match_unparsed_require_lock_timeout(file.scope(*index), &toml::Table::new()).is_empty())
            .collect();
        assert_eq!(fired, [0, 2]);
    }

    fn file_statement_count(sql: &str) -> usize {
        crate::audit::matchers::test_support::parse_with_starts(sql).0.len()
    }

    #[test]
    fn a_timeout_set_inside_a_section_does_not_reach_the_next_one() {
        let sql = "-- migrate:up\nSET lock_timeout = '5s';\nALTER TABLE accounts ADD COLUMN nickname text;\n\
                   -- migrate:down\nALTER TABLE accounts DROP COLUMN nickname;";
        let file = crate::audit::matchers::test_support::build_file(sql, MigrationTransaction::Auto);
        let fired: Vec<usize> = (0..file_statement_count(sql))
            .filter(|index| !match_unparsed_require_lock_timeout(file.scope(*index), &toml::Table::new()).is_empty())
            .collect();
        assert_eq!(fired, [2]);
    }

    #[test]
    fn statements_the_parser_cannot_read_are_covered_and_checked_too() {
        let unparsed = [
            "REINDEX TABLE accounts",
            "VACUUM FULL accounts",
            "CLUSTER accounts USING accounts_pkey",
            "ALTER TABLE accounts SET TABLESPACE fast",
        ];
        for statement in unparsed {
            assert_eq!(fired_on(&[statement], PLAIN), [0], "{statement}");
            assert!(
                fired_on(&["SET lock_timeout = '5s'", statement], PLAIN).is_empty(),
                "{statement}"
            );
        }
        assert!(fired_on(&["DROP INDEX CONCURRENTLY accounts_idx"], PLAIN).is_empty());
    }

    #[test]
    fn code_the_audit_does_not_follow_may_have_set_a_timeout() {
        let cases = [
            "DO $$ BEGIN PERFORM set_config('lock_timeout', '5s', false); END $$",
            "DO $$ BEGIN SET lock_timeout = '5s'; END $$",
            "DO $$ BEGIN SET LOCAL lock_timeout = '5s'; END $$",
            "DO $$ BEGIN SET SESSION lock_timeout TO '5s'; END $$",
            "CALL set_timeouts()",
            "SET lock_timeout = :timeout",
        ];
        for code in cases {
            assert!(
                fired_on(&[code, "ALTER TABLE accounts ADD COLUMN nickname text"], PLAIN).is_empty(),
                "{code}"
            );
        }
        assert_eq!(
            fired_on(
                &[
                    "CALL set_timeouts()",
                    "SET lock_timeout = 0",
                    "ALTER TABLE accounts ADD COLUMN nickname text"
                ],
                PLAIN
            ),
            [2]
        );
    }

    #[test]
    fn a_trigger_on_a_table_the_file_created_has_nothing_to_block() {
        let cases = [
            "CREATE TABLE accounts (id bigint);\nCREATE TRIGGER accounts_audit BEFORE INSERT ON accounts FOR EACH ROW EXECUTE FUNCTION audit();",
            "CREATE TABLE accounts (id bigint);\nDROP TRIGGER accounts_audit ON accounts;",
        ];
        for sql in cases {
            assert!(found(sql).is_empty(), "{sql}");
        }
        assert!(
            found("SET lock_timeout = '5s';\nCREATE TRIGGER accounts_audit BEFORE INSERT ON accounts FOR EACH ROW EXECUTE FUNCTION audit();")
                .is_empty()
        );
    }

    #[test]
    fn lock_table_nowait_never_waits_so_it_needs_no_timeout() {
        let silent = [
            "LOCK TABLE accounts IN ACCESS EXCLUSIVE MODE NOWAIT;",
            "LOCK TABLE accounts NOWAIT;",
            "LOCK TABLE accounts IN SHARE MODE NOWAIT;",
        ];
        for sql in silent {
            assert!(found(sql).is_empty(), "{sql}");
        }
        assert_eq!(found("LOCK TABLE accounts IN ACCESS EXCLUSIVE MODE;").len(), 1);
        assert_eq!(found("LOCK TABLE accounts;").len(), 1);
        // A NOWAIT lock does not hide the waiting statement after it.
        assert_eq!(
            fired_on(
                &[
                    "LOCK TABLE accounts IN ACCESS EXCLUSIVE MODE NOWAIT",
                    "ALTER TABLE accounts ADD COLUMN nickname text"
                ],
                PLAIN
            ),
            [1]
        );
    }

    #[test]
    fn a_set_config_that_may_name_the_lock_timeout_may_have_set_one() {
        let cases = [
            "SELECT set_config('lock_timeout', current_setting('app.lt'), false);",
            "SELECT set_config('lock_timeout', '5s', false) FROM settings;",
            "SELECT set_config('lock_timeout', '5s', is_local);",
            "SELECT * FROM set_config('lock_timeout', '5s', false);",
            "SELECT set_config(name, '5s', false) FROM settings;",
        ];
        for code in cases {
            assert!(
                found(&format!("{code}\nALTER TABLE accounts ADD COLUMN nickname text;")).is_empty(),
                "{code}"
            );
        }
        assert_eq!(
            found("SELECT set_config('app.tenant', current_setting('app.t'), false);\nALTER TABLE accounts ADD COLUMN nickname text;")
                .len(),
            1
        );
    }

    // The statements of `sql` reported after the inline annotations of `sql`
    // are applied, as the audit applies them to the matcher's hits.
    fn fired_honouring_suppressions(sql: &str) -> Vec<usize> {
        let (statements, starts) = parse_with_starts(sql);
        let file = build_file(sql, PLAIN).with_suppressions(SuppressionSet::from_statement_starts(
            sql,
            &starts,
            &SqlDialect::PostgreSQL,
        ));
        (0..statements.len())
            .filter(|index| !match_unparsed_require_lock_timeout(file.scope(*index), &toml::Table::new()).is_empty())
            .filter(|index| !file.is_suppressed(RULE_ID, *index))
            .collect()
    }

    #[test]
    fn a_suppressed_statement_does_not_hide_the_next_one_of_its_span() {
        let suppress = "-- scythe-audit: ignore[SC-MIG20]\n";
        let alter_a = "ALTER TABLE accounts ADD COLUMN nickname text;\n";
        let alter_b = "ALTER TABLE orders ADD COLUMN note text;\n";
        let alter_c = "ALTER TABLE invoices ADD COLUMN memo text;\n";
        let cases = [
            (format!("{suppress}{alter_a}{alter_b}"), vec![1]),
            (format!("BEGIN;\n{suppress}{alter_a}{alter_b}COMMIT;"), vec![2]),
            (format!("{suppress}{alter_a}{suppress}{alter_b}{alter_c}"), vec![2]),
            (format!("{suppress}{alter_a}{suppress}{alter_b}"), vec![]),
            (format!("{alter_a}{suppress}{alter_b}"), vec![0]),
            (
                "-- scythe-audit: ignore[SC-MIG03]\nALTER TABLE accounts ADD COLUMN nickname text;\n".to_string(),
                vec![0],
            ),
        ];
        for (sql, expected) in cases {
            assert_eq!(fired_honouring_suppressions(&sql), expected, "{sql}");
        }
        // Without the annotations honoured the first statement is the one reported.
        assert_eq!(
            fired_on(
                &[
                    "ALTER TABLE accounts ADD COLUMN nickname text",
                    "ALTER TABLE orders ADD COLUMN note text"
                ],
                PLAIN
            ),
            [0]
        );
    }

    #[test]
    fn statements_that_take_no_heavy_lock_are_silent() {
        let cases = [
            "SELECT 1;",
            "INSERT INTO accounts (id) VALUES (1);",
            "CREATE TABLE accounts (id bigint);",
            "LOCK TABLE accounts IN ROW EXCLUSIVE MODE;",
            "ALTER TABLE accounts SET (fillfactor = 70);",
            "VACUUM accounts;",
        ];
        for sql in cases {
            assert!(found(sql).is_empty(), "{sql}");
        }
    }

    #[test]
    fn is_silent_without_a_file_context() {
        use crate::audit::file_context::StatementScope;
        assert!(match_unparsed_require_lock_timeout(StatementScope::none(), &toml::Table::new()).is_empty());
    }

    #[test]
    fn is_silent_when_the_timeout_is_set_externally() {
        let external = MigrationSettings::default().with_lock_timeout_set_externally(true);
        let sql = "ALTER TABLE accounts ADD COLUMN nickname text;";
        let fired = |settings: MigrationSettings| {
            run_last_with_settings(match_require_lock_timeout, sql, &toml::Table::new(), settings).len()
        };
        assert_eq!(fired(MigrationSettings::default()), 1);
        assert_eq!(
            fired(MigrationSettings::default().with_lock_timeout_set_externally(false)),
            1
        );
        assert_eq!(fired(external), 0);
    }

    #[test]
    fn is_silent_for_a_statement_the_parser_rejects_when_the_timeout_is_set_externally() {
        let snippets = ["REINDEX TABLE accounts"];
        let default = build_file_with_settings(&snippets, MigrationSettings::default());
        let external = build_file_with_settings(
            &snippets,
            MigrationSettings::default().with_lock_timeout_set_externally(true),
        );
        assert_eq!(
            match_unparsed_require_lock_timeout(default.scope(0), &toml::Table::new()).len(),
            1
        );
        assert!(match_unparsed_require_lock_timeout(external.scope(0), &toml::Table::new()).is_empty());
    }
}
