//! End-to-end tests for the per-file migration context: rules that depend on
//! the transaction a statement runs in, the search path in effect and the
//! objects created earlier in the same file (SC-MIG03 on a new table,
//! SC-MIG22, SC-MIG26, SC-MIG27).
//!
//! Drives the compiled binary via `Command::new(env!("CARGO_BIN_EXE_scythe"))`.

use std::process::Command;

use tempfile::TempDir;

/// Run `scythe audit` on `sql` as `migration.sql`, with `config` as
/// `scythe.toml` when given, and return the JSON findings.
fn audit_json(sql: &str, config: Option<&str>) -> Vec<serde_json::Value> {
    let dir = TempDir::new().unwrap();
    let sql_path = dir.path().join("migration.sql");
    std::fs::write(&sql_path, sql).unwrap();
    let config_path = dir.path().join("scythe.toml");
    std::fs::write(&config_path, config.unwrap_or("")).unwrap();

    let output = Command::new(env!("CARGO_BIN_EXE_scythe"))
        .args([
            "audit",
            "--config",
            config_path.to_str().unwrap(),
            "--format",
            "json",
            "--exit-zero",
            sql_path.to_str().unwrap(),
        ])
        .output()
        .expect("run scythe audit");

    let stdout = String::from_utf8_lossy(&output.stdout);
    let parsed: serde_json::Value = serde_json::from_str(&stdout).unwrap_or_else(|e| panic!("{e}: {stdout}"));
    parsed.as_array().expect("array").clone()
}

/// Run `scythe audit` on `sql` as `migration.sql`, with `config` as
/// `scythe.toml`, and return the process output.
fn audit_explicit_output(sql: &str, config: &str) -> std::process::Output {
    let dir = TempDir::new().unwrap();
    let sql_path = dir.path().join("migration.sql");
    std::fs::write(&sql_path, sql).unwrap();
    let config_path = dir.path().join("scythe.toml");
    std::fs::write(&config_path, config).unwrap();

    Command::new(env!("CARGO_BIN_EXE_scythe"))
        .args([
            "audit",
            "--config",
            config_path.to_str().unwrap(),
            sql_path.to_str().unwrap(),
        ])
        .output()
        .expect("run scythe audit")
}

fn lines_of(findings: &[serde_json::Value], rule_id: &str) -> Vec<u64> {
    findings
        .iter()
        .filter(|f| f["rule_id"] == rule_id)
        .map(|f| f["line"].as_u64().expect("line"))
        .collect()
}

const PER_FILE: &str = "[audit]\nmigration_transaction = \"per-file\"\n";

#[test]
fn index_on_a_table_created_in_the_same_file_is_not_flagged_by_mig03() {
    let sql = "CREATE TABLE posts (id BIGINT PRIMARY KEY, title TEXT NOT NULL);\n\
               CREATE INDEX posts_title_idx ON posts (title);\n";
    assert_eq!(lines_of(&audit_json(sql, None), "SC-MIG03"), Vec::<u64>::new());
}

#[test]
fn index_on_a_table_that_already_exists_is_still_flagged_by_mig03() {
    let sql = "CREATE TABLE posts (id BIGINT PRIMARY KEY);\n\
               CREATE INDEX users_email_idx ON users (email);\n";
    assert_eq!(lines_of(&audit_json(sql, None), "SC-MIG03"), vec![2]);
}

#[test]
fn concurrent_index_inside_begin_commit_is_flagged_by_mig22() {
    let sql = "BEGIN;\nCREATE INDEX CONCURRENTLY orders_status_idx ON orders (status);\nCOMMIT;\n";
    assert_eq!(lines_of(&audit_json(sql, None), "SC-MIG22"), vec![2]);
}

#[test]
fn concurrent_index_outside_a_transaction_is_not_flagged_by_mig22() {
    let sql = "BEGIN;\nALTER TABLE orders ADD COLUMN note text;\nCOMMIT;\n\
               CREATE INDEX CONCURRENTLY orders_note_idx ON orders (note);\n";
    assert_eq!(lines_of(&audit_json(sql, None), "SC-MIG22"), Vec::<u64>::new());
}

#[test]
fn per_file_config_flags_a_concurrent_index_anywhere_in_the_file() {
    let sql = "CREATE INDEX CONCURRENTLY orders_status_idx ON orders (status);\n";
    assert_eq!(lines_of(&audit_json(sql, Some(PER_FILE)), "SC-MIG22"), vec![1]);
    assert_eq!(lines_of(&audit_json(sql, None), "SC-MIG22"), Vec::<u64>::new());
}

#[test]
fn runner_markers_are_inferred_without_configuration() {
    let index = "CREATE INDEX CONCURRENTLY orders_status_idx ON orders (status);\n";
    let dbmate = format!("-- migrate:up\n{index}");
    let dbmate_opt_out = format!("-- migrate:up transaction:false\n{index}");
    let goose = format!("-- +goose Up\n{index}");
    let goose_opt_out = format!("-- +goose NO TRANSACTION\n-- +goose Up\n{index}");
    assert_eq!(lines_of(&audit_json(&dbmate, None), "SC-MIG22"), vec![2]);
    assert_eq!(lines_of(&audit_json(&goose, None), "SC-MIG22"), vec![2]);
    assert!(lines_of(&audit_json(&dbmate_opt_out, None), "SC-MIG22").is_empty());
    assert!(lines_of(&audit_json(&goose_opt_out, None), "SC-MIG22").is_empty());
}

#[test]
fn none_config_overrides_runner_markers() {
    let sql = "-- migrate:up\nCREATE INDEX CONCURRENTLY orders_status_idx ON orders (status);\n";
    let config = "[audit]\nmigration_transaction = \"none\"\n";
    assert!(lines_of(&audit_json(sql, Some(config)), "SC-MIG22").is_empty());
}

#[test]
fn unknown_migration_transaction_value_is_rejected() {
    let output = audit_explicit_output("SELECT 1;\n", "[audit]\nmigration_transaction = \"sometimes\"\n");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "{stderr}");
    assert!(
        stderr.contains("invalid [audit] migration_transaction") && stderr.contains("expected auto|per-file|none"),
        "{stderr}"
    );
}

#[test]
fn an_audit_value_that_is_not_a_table_is_not_blamed_on_migration_transaction() {
    let output = audit_explicit_output("SELECT 1;\n", "audit = 5\n");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "{stderr}");
    assert!(
        stderr.contains("invalid [audit]") && stderr.contains("expected a table, found integer"),
        "{stderr}"
    );
    assert!(!stderr.contains("migration_transaction"), "{stderr}");
}

#[test]
fn an_unparseable_statement_before_the_first_runner_marker_does_not_fail_the_audit() {
    let before = "CREATE garbage FOO;\n-- migrate:up\nSELECT 1;\n";
    let output = audit_explicit_output(before, "");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    assert!(!stderr.contains("failed to parse a statement"), "{stderr}");

    let after = "-- migrate:up\nCREATE garbage FOO;\n";
    let output = audit_explicit_output(after, "");
    assert!(!output.status.success());
}

#[test]
fn enum_value_used_in_the_adding_transaction_is_flagged_by_mig26() {
    let sql = "CREATE TABLE diary (id BIGINT, m mood);\nBEGIN;\nALTER TYPE mood ADD VALUE 'ok';\n\
               INSERT INTO diary (m) VALUES ('ok');\nCOMMIT;\n";
    assert_eq!(lines_of(&audit_json(sql, None), "SC-MIG26"), vec![4]);
}

#[test]
fn bare_add_value_is_not_flagged_by_mig26() {
    let sql = "ALTER TYPE mood ADD VALUE 'ok';\n";
    assert!(lines_of(&audit_json(sql, None), "SC-MIG26").is_empty());
}

#[test]
fn enum_value_used_in_a_table_created_with_an_empty_column_list_is_flagged_by_mig26() {
    let sql = "CREATE TABLE diary ();\nALTER TABLE diary ADD COLUMN m mood;\nBEGIN;\n\
               ALTER TYPE mood ADD VALUE 'ok';\nUPDATE diary SET m = 'ok';\nCOMMIT;\n";
    assert_eq!(lines_of(&audit_json(sql, None), "SC-MIG26"), vec![5]);
}

#[test]
fn a_query_the_parser_cannot_read_does_not_hide_the_table_a_file_created_from_mig03() {
    let sql = "CREATE TABLE posts (id BIGINT);\nSELECT 1 +;\nCREATE INDEX posts_id_idx ON posts (id);\n";
    assert!(lines_of(&audit_json(sql, None), "SC-MIG03").is_empty());
}

#[test]
fn an_unreadable_set_schema_does_not_leave_the_table_it_may_have_moved_exempt_from_mig03() {
    let sql = "CREATE TABLE a (id BIGINT);\nALTER TABLE a SET SCHEMA x, b SET SCHEMA y;\nSET search_path = public;\n\
               CREATE INDEX a_id_idx ON a (id);\n";
    assert_eq!(lines_of(&audit_json(sql, None), "SC-MIG03"), vec![4]);
}

#[test]
fn validate_in_the_transaction_that_adds_the_constraint_is_flagged_by_mig27() {
    let sql = "BEGIN;\n\
               ALTER TABLE orders ADD CONSTRAINT orders_account_fk FOREIGN KEY (account_id) REFERENCES accounts (id) NOT VALID;\n\
               ALTER TABLE orders VALIDATE CONSTRAINT orders_account_fk;\nCOMMIT;\n";
    assert_eq!(lines_of(&audit_json(sql, None), "SC-MIG27"), vec![3]);
}

#[test]
fn validate_in_its_own_file_is_not_flagged_by_mig27() {
    let sql = "ALTER TABLE orders VALIDATE CONSTRAINT orders_account_fk;\n";
    assert!(lines_of(&audit_json(sql, None), "SC-MIG27").is_empty());
}

#[test]
fn new_rules_are_listed() {
    let output = Command::new(env!("CARGO_BIN_EXE_scythe"))
        .args(["audit", "--list-rules"])
        .output()
        .expect("run scythe audit --list-rules");
    let stdout = String::from_utf8_lossy(&output.stdout);
    for id in ["SC-MIG22", "SC-MIG26", "SC-MIG27"] {
        assert!(stdout.contains(id), "{id} missing from the catalog: {stdout}");
    }
}

#[test]
fn index_on_a_table_in_another_schema_is_still_flagged_by_mig03() {
    let sql = "CREATE TABLE archive.posts (id BIGINT);\nCREATE INDEX ON posts (id);\n";
    assert_eq!(lines_of(&audit_json(sql, None), "SC-MIG03"), vec![2]);
}

#[test]
fn index_on_a_table_created_in_a_rolled_back_savepoint_is_still_flagged_by_mig03() {
    let sql = "BEGIN;\nSAVEPOINT s;\nCREATE TABLE posts (id BIGINT);\nROLLBACK TO s;\n\
               CREATE INDEX posts_id_idx ON posts (id);\nCOMMIT;\n";
    assert_eq!(lines_of(&audit_json(sql, None), "SC-MIG03"), vec![5]);
}

#[test]
fn enum_value_added_in_the_up_section_is_not_used_by_the_down_section() {
    let up_then_down = "-- migrate:up\nALTER TYPE mood ADD VALUE 'ok';\n-- migrate:down\nSELECT 'ok'::mood;\n";
    let same_section = "-- migrate:up\nALTER TYPE mood ADD VALUE 'ok';\nSELECT 'ok'::mood;\n";
    assert!(lines_of(&audit_json(up_then_down, None), "SC-MIG26").is_empty());
    assert_eq!(lines_of(&audit_json(same_section, None), "SC-MIG26"), vec![3]);
}

#[test]
fn enum_value_inserted_into_another_column_is_not_flagged_by_mig26() {
    let sql = "CREATE TABLE diary (id BIGINT, m mood, note TEXT);\nBEGIN;\nALTER TYPE mood ADD VALUE 'ok';\n\
               INSERT INTO diary (note) VALUES ('ok');\nINSERT INTO diary (m) VALUES ('ok');\nCOMMIT;\n";
    assert_eq!(lines_of(&audit_json(sql, None), "SC-MIG26"), vec![5]);
}

#[test]
fn constraint_added_in_the_up_section_is_not_validated_by_the_down_section() {
    let add = "ALTER TABLE orders ADD CONSTRAINT orders_account_fk FOREIGN KEY (account_id) \
               REFERENCES accounts (id) NOT VALID;\n";
    let validate = "ALTER TABLE orders VALIDATE CONSTRAINT orders_account_fk;\n";
    let up_then_down = format!("-- migrate:up\n{add}-- migrate:down\n{validate}");
    let same_section = format!("-- migrate:up\n{add}{validate}");
    assert!(lines_of(&audit_json(&up_then_down, None), "SC-MIG27").is_empty());
    assert_eq!(lines_of(&audit_json(&same_section, None), "SC-MIG27"), vec![3]);
}

#[test]
fn mixed_dbmate_opt_out_still_flags_the_wrapped_up_section() {
    let sql = "-- migrate:up\nCREATE INDEX CONCURRENTLY orders_status_idx ON orders (status);\n\
               -- migrate:down transaction:false\nDROP INDEX CONCURRENTLY orders_status_idx;\n";
    assert_eq!(lines_of(&audit_json(sql, None), "SC-MIG22"), vec![2]);
}

#[test]
fn dbmate_transaction_false_section_with_other_statements_flags_the_concurrent_index() {
    let shared = "-- migrate:up transaction:false\nCREATE INDEX CONCURRENTLY orders_status_idx ON orders (status);\n\
                  CREATE INDEX CONCURRENTLY orders_note_idx ON orders (note);\n";
    let alone = "-- migrate:up transaction:false\nCREATE INDEX CONCURRENTLY orders_status_idx ON orders (status);\n";
    assert_eq!(lines_of(&audit_json(shared, None), "SC-MIG22"), vec![2, 3]);
    assert!(lines_of(&audit_json(alone, None), "SC-MIG22").is_empty());
}

#[test]
fn statements_the_parser_cannot_read_are_flagged_by_mig22_inside_a_transaction() {
    let cases = [
        "DROP INDEX CONCURRENTLY orders_status_idx;",
        "REINDEX INDEX CONCURRENTLY orders_status_idx;",
        "REINDEX DATABASE reports;",
        "CLUSTER;",
        "CREATE TABLESPACE fast LOCATION '/ssd';",
        "ALTER SYSTEM SET work_mem = '64MB';",
        "CREATE SUBSCRIPTION s CONNECTION 'host=db' PUBLICATION p;",
        "VACUUM (ANALYZE) orders;",
    ];
    for statement in cases {
        let inside = format!("BEGIN;\n{statement}\nCOMMIT;\n");
        let outside = format!("{statement}\n");
        assert_eq!(lines_of(&audit_json(&inside, None), "SC-MIG22"), vec![2], "{statement}");
        assert!(
            lines_of(&audit_json(&outside, None), "SC-MIG22").is_empty(),
            "{statement}"
        );
    }
}

#[test]
fn transaction_state_survives_a_parse_failure_between_begin_and_commit() {
    let sql = "BEGIN;\nCREATE FROBNICATE widgets;\nCREATE INDEX CONCURRENTLY orders_status_idx ON orders (status);\n\
               COMMIT;\nCREATE INDEX CONCURRENTLY orders_note_idx ON orders (note);\n";
    let findings = audit_json(sql, None);
    assert_eq!(lines_of(&findings, "SC-PARSE01"), vec![2]);
    assert_eq!(lines_of(&findings, "SC-MIG22"), vec![3]);
}

/// Run `scythe audit` in config mode (`[[sql]]`) over a `queries.sql` holding
/// `queries`, with `audit_table` as the rest of `scythe.toml`, and return the
/// process output.
fn audit_config_mode(queries: &str, audit_table: &str) -> std::process::Output {
    run_config_mode(queries, &format!("{SQL_BLOCK}{audit_table}"))
}

/// The `[[sql]]` block of the config-mode tests: `schema.sql` and `queries.sql`.
const SQL_BLOCK: &str =
    "[[sql]]\nname = \"main\"\nengine = \"postgresql\"\nschema = [\"schema.sql\"]\nqueries = [\"queries.sql\"]\n\n";

/// Run `scythe audit` in config mode over a `queries.sql` holding `queries`,
/// with `config` as the whole `scythe.toml`.
fn run_config_mode(queries: &str, config: &str) -> std::process::Output {
    let dir = TempDir::new().unwrap();
    std::fs::write(
        dir.path().join("schema.sql"),
        "CREATE TABLE orders (id BIGINT, status TEXT);\n",
    )
    .unwrap();
    std::fs::write(dir.path().join("queries.sql"), queries).unwrap();
    let config_path = dir.path().join("scythe.toml");
    std::fs::write(&config_path, config).unwrap();

    Command::new(env!("CARGO_BIN_EXE_scythe"))
        .args([
            "audit",
            "--config",
            config_path.to_str().unwrap(),
            "--format",
            "json",
            "--exit-zero",
        ])
        .output()
        .expect("run scythe audit")
}

fn config_mode_findings(queries: &str, audit_table: &str) -> Vec<serde_json::Value> {
    let output = audit_config_mode(queries, audit_table);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let parsed: serde_json::Value = serde_json::from_str(&stdout).unwrap_or_else(|e| panic!("{e}: {stdout}"));
    parsed.as_array().expect("array").clone()
}

#[test]
fn config_mode_reads_migration_transaction_from_the_audit_table() {
    let queries = "CREATE INDEX CONCURRENTLY orders_status_idx ON orders (status);\n";
    assert_eq!(lines_of(&config_mode_findings(queries, PER_FILE), "SC-MIG22"), vec![1]);
    assert!(lines_of(&config_mode_findings(queries, ""), "SC-MIG22").is_empty());
}

#[test]
fn an_invalid_migration_transaction_is_rejected_in_config_mode_like_in_explicit_mode() {
    let output = audit_config_mode("SELECT 1;\n", "[audit]\nmigration_transaction = \"sometimes\"\n");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "{stderr}");
    assert!(
        stderr.contains("invalid [audit] migration_transaction") && stderr.contains("expected auto|per-file|none"),
        "{stderr}"
    );
    assert!(stderr.contains("sometimes"), "{stderr}");
}

#[test]
fn config_mode_reports_a_bad_audit_field_with_its_line_and_column() {
    let output = audit_config_mode("SELECT 1;\n", "[audit]\nextra_rules = 5\n");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "{stderr}");
    assert!(
        stderr.contains("failed to parse config") && stderr.contains("line 8"),
        "{stderr}"
    );
    assert!(!stderr.contains("migration_transaction"), "{stderr}");
}

#[test]
fn config_mode_does_not_blame_migration_transaction_for_an_audit_value_that_is_not_a_table() {
    let output = run_config_mode("SELECT 1;\n", &format!("audit = 5\n\n{SQL_BLOCK}"));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "{stderr}");
    assert!(
        stderr.contains("failed to parse config") && stderr.contains("line 1"),
        "{stderr}"
    );
    assert!(!stderr.contains("migration_transaction"), "{stderr}");
}

#[test]
fn statements_before_the_first_runner_marker_are_never_run_and_never_flagged_by_mig22() {
    let sql = "CREATE INDEX CONCURRENTLY orders_note_idx ON orders (note);\n-- migrate:up\nSELECT 1;\n";
    assert!(lines_of(&audit_json(sql, None), "SC-MIG22").is_empty());
    assert!(lines_of(&audit_json(sql, Some(PER_FILE)), "SC-MIG22").is_empty());
}

#[test]
fn dbmate_transaction_false_section_with_several_statements_is_flagged_whatever_migration_transaction_says() {
    let sql =
        "-- migrate:up transaction:false\nCREATE INDEX CONCURRENTLY orders_status_idx ON orders (status);\nSELECT 1;\n";
    let none = "[audit]\nmigration_transaction = \"none\"\n";
    assert_eq!(lines_of(&audit_json(sql, Some(none)), "SC-MIG22"), vec![2]);
    assert_eq!(lines_of(&audit_json(sql, None), "SC-MIG22"), vec![2]);

    let alone = "-- migrate:up transaction:false\nCREATE INDEX CONCURRENTLY orders_status_idx ON orders (status);\n";
    assert!(lines_of(&audit_json(alone, Some(none)), "SC-MIG22").is_empty());
}
