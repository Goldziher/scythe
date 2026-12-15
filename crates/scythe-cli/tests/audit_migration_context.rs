//! End-to-end tests for the per-file migration context: rules that depend on
//! the transaction a statement runs in, the search path in effect and the
//! objects created earlier in the same file (SC-MIG03 on a new table,
//! SC-MIG22, SC-MIG23, SC-MIG24, SC-MIG26, SC-MIG27, SC-MIG33..38, SC-MIG39).
//!
//! Drives the compiled binary via `Command::new(env!("CARGO_BIN_EXE_scythe"))`.

use std::process::Command;

use tempfile::TempDir;

/// Run `scythe audit` with `extra_args` on `sql` as `migration.sql`, with
/// `config` as `scythe.toml`, and return the process output.
fn run_audit(sql: &str, config: &str, extra_args: &[&str]) -> std::process::Output {
    let dir = TempDir::new().unwrap();
    let sql_path = dir.path().join("migration.sql");
    std::fs::write(&sql_path, sql).unwrap();
    let config_path = dir.path().join("scythe.toml");
    std::fs::write(&config_path, config).unwrap();

    Command::new(env!("CARGO_BIN_EXE_scythe"))
        .args(["audit", "--config", config_path.to_str().unwrap()])
        .args(extra_args)
        .arg(&sql_path)
        .output()
        .expect("run scythe audit")
}

/// Run `scythe audit` on `sql` as `migration.sql`, with `config` as
/// `scythe.toml` when given, and return the JSON findings.
fn audit_json(sql: &str, config: Option<&str>) -> Vec<serde_json::Value> {
    let output = run_audit(sql, config.unwrap_or(""), &["--format", "json", "--exit-zero"]);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let parsed: serde_json::Value = serde_json::from_str(&stdout).unwrap_or_else(|e| panic!("{e}: {stdout}"));
    parsed.as_array().expect("array").clone()
}

/// Run `scythe audit` on `sql` as `migration.sql`, with `config` as
/// `scythe.toml`, and return the process output.
fn audit_explicit_output(sql: &str, config: &str) -> std::process::Output {
    run_audit(sql, config, &[])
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
    for id in [
        "SC-MIG21", "SC-MIG22", "SC-MIG23", "SC-MIG24", "SC-MIG25", "SC-MIG26", "SC-MIG27", "SC-MIG33", "SC-MIG34",
        "SC-MIG35", "SC-MIG36", "SC-MIG37", "SC-MIG38", "SC-MIG39",
    ] {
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
fn drop_index_concurrently_outside_a_transaction_is_an_unanalysed_statement_not_a_parse_failure() {
    let sql = "SET lock_timeout = '5s';\nDROP INDEX CONCURRENTLY orders_status_idx;\n";
    let findings = audit_json(sql, None);
    assert_eq!(lines_of(&findings, "SC-PARSE04"), vec![2], "{findings:?}");
    for rule in ["SC-PARSE01", "SC-MIG20", "SC-MIG22", "SC-MIG28"] {
        assert!(lines_of(&findings, rule).is_empty(), "{rule}: {findings:?}");
    }
    let without_timeout = audit_json("DROP INDEX CONCURRENTLY orders_status_idx;\n", None);
    assert!(
        lines_of(&without_timeout, "SC-MIG20").is_empty(),
        "SHARE UPDATE EXCLUSIVE holds up no read or write: {without_timeout:?}"
    );
    assert!(lines_of(&without_timeout, "SC-PARSE01").is_empty());
}

#[test]
fn an_index_dropped_concurrently_is_no_longer_an_index_of_a_new_table() {
    let sql = "CREATE TABLE orders (id BIGINT, status TEXT);\nCREATE INDEX orders_status_idx ON orders (status);\n\
               REINDEX INDEX orders_status_idx;\nDROP INDEX CONCURRENTLY orders_status_idx;\n\
               REINDEX INDEX orders_status_idx;\n";
    let findings = audit_json(sql, None);
    assert_eq!(lines_of(&findings, "SC-MIG29"), vec![5], "{findings:?}");
}

#[test]
fn the_indexes_of_constraints_on_a_table_created_in_the_file_are_exempt_like_explicit_ones() {
    let created = "CREATE TABLE orders (id BIGINT PRIMARY KEY, slug TEXT UNIQUE, a INT, b INT, UNIQUE (a, b));\n\
                   ALTER TABLE orders ADD CONSTRAINT orders_slug_uq UNIQUE (slug);\n\
                   REINDEX INDEX orders_pkey;\nREINDEX INDEX orders_slug_key;\nREINDEX INDEX orders_a_b_key;\n\
                   REINDEX INDEX orders_slug_uq;\n";
    let findings = audit_json(created, None);
    for rule in ["SC-MIG20", "SC-MIG29"] {
        assert!(lines_of(&findings, rule).is_empty(), "{rule}: {findings:?}");
    }
    let existing = audit_json("REINDEX INDEX orders_pkey;\n", None);
    assert_eq!(lines_of(&existing, "SC-MIG29"), vec![1], "{existing:?}");
    assert_eq!(lines_of(&existing, "SC-MIG20"), vec![1], "{existing:?}");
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

/// Write the migration files `files` (name, SQL) and `config` as `scythe.toml`
/// into a fresh directory, run `scythe audit` on the files named `audited`
/// (all of `files` when empty) with `args`, and return the process output.
fn audit_files_with(files: &[(&str, &str)], audited: &[&str], config: &str, args: &[&str]) -> std::process::Output {
    let dir = TempDir::new().unwrap();
    let config_path = dir.path().join("scythe.toml");
    std::fs::write(&config_path, config).unwrap();
    let mut command = Command::new(env!("CARGO_BIN_EXE_scythe"));
    command
        .args(["audit", "--config", config_path.to_str().unwrap()])
        .args(args);
    for (name, sql) in files {
        let path = dir.path().join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, sql).unwrap();
        if audited.is_empty() || audited.contains(name) {
            command.arg(path);
        }
    }
    command.output().expect("run scythe audit")
}

/// The JSON findings of `output`.
fn json_findings(output: &std::process::Output) -> Vec<serde_json::Value> {
    let stdout = String::from_utf8_lossy(&output.stdout);
    let parsed: serde_json::Value = serde_json::from_str(&stdout).unwrap_or_else(|e| panic!("{e}: {stdout}"));
    parsed.as_array().expect("array").clone()
}

/// Run `scythe audit` on the migration files `files` (name, SQL), in this
/// order, with `config` as `scythe.toml`, and return the JSON findings.
fn audit_files_json(files: &[(&str, &str)], config: &str) -> Vec<serde_json::Value> {
    json_findings(&audit_files_with(
        files,
        &[],
        config,
        &["--format", "json", "--exit-zero"],
    ))
}

/// The lines of the findings of `rule_id` in the file named `file`.
fn lines_in(findings: &[serde_json::Value], rule_id: &str, file: &str) -> Vec<u64> {
    findings
        .iter()
        .filter(|f| f["rule_id"] == rule_id && f["file"].as_str().is_some_and(|path| path.ends_with(file)))
        .map(|f| f["line"].as_u64().expect("line"))
        .collect()
}

/// A `[[sql]]` block of an engine whose schema is the files `globs` (a TOML
/// array body) name.
fn sql_block(name: &str, engine: &str, globs: &str) -> String {
    format!("[[sql]]\nname = \"{name}\"\nengine = \"{engine}\"\nschema = [{globs}]\nqueries = [\"queries/*.sql\"]\n\n")
}

const MOOD_SCHEMA: &str = "CREATE TYPE mood AS ENUM ('sad');\nCREATE TABLE diary (id BIGINT, m mood);\n";
const ADD_AND_USE: &str = "BEGIN;\nALTER TYPE mood ADD VALUE 'ok';\nUPDATE diary SET m = 'ok';\nCOMMIT;\n";

#[test]
fn a_table_an_earlier_file_created_is_known_through_the_configured_schema() {
    let config = sql_block("main", "postgresql", "\"migrations/001_diary.sql\"");
    let files = [
        ("migrations/001_diary.sql", MOOD_SCHEMA),
        ("migrations/002_ok.sql", ADD_AND_USE),
    ];
    let findings = audit_files_json(&files, &config);
    assert_eq!(lines_in(&findings, "SC-MIG26", "002_ok.sql"), vec![3]);
    assert!(lines_in(&findings, "SC-MIG26", "001_diary.sql").is_empty());
}

#[test]
fn without_a_schema_the_columns_of_an_earlier_files_table_are_unknown() {
    let files = [
        ("migrations/001_diary.sql", MOOD_SCHEMA),
        ("migrations/002_ok.sql", ADD_AND_USE),
    ];
    for config in ["", "[audit]\nmigration_transaction = \"auto\"\n"] {
        let findings = audit_files_json(&files, config);
        assert!(lines_in(&findings, "SC-MIG26", "002_ok.sql").is_empty(), "{config:?}");
    }
}

#[test]
fn explicit_files_are_audited_against_the_schema_block_that_contains_them() {
    let config = format!(
        "{}{}",
        sql_block("main", "postgresql", "\"schema/diary.sql\""),
        sql_block(
            "other",
            "postgresql",
            "\"other/unrelated.sql\", \"migrations/002_ok.sql\""
        ),
    );
    let files = [
        ("schema/diary.sql", MOOD_SCHEMA),
        ("other/unrelated.sql", "CREATE TABLE unrelated (id BIGINT);\n"),
        ("migrations/002_ok.sql", ADD_AND_USE),
        ("migrations/003_ok.sql", ADD_AND_USE),
    ];
    let findings = audit_files_json(&files, &config);
    assert!(
        lines_in(&findings, "SC-MIG26", "002_ok.sql").is_empty(),
        "the block that holds the file has no diary table"
    );
    assert_eq!(
        lines_in(&findings, "SC-MIG26", "003_ok.sql"),
        vec![3],
        "a file no block holds is audited against the first block of its dialect"
    );
}

#[test]
fn explicit_files_are_audited_against_the_first_schema_block_of_their_dialect() {
    let config = format!(
        "{}{}",
        sql_block("legacy", "mysql", "\"legacy/t.sql\""),
        sql_block("main", "postgresql", "\"schema/diary.sql\""),
    );
    let files = [
        ("legacy/t.sql", "CREATE TABLE t (id INT);\n"),
        ("schema/diary.sql", MOOD_SCHEMA),
        ("migrations/002_ok.sql", ADD_AND_USE),
    ];
    let findings = audit_files_json(&files, &config);
    assert_eq!(lines_in(&findings, "SC-MIG26", "002_ok.sql"), vec![3]);
}

#[test]
fn an_invalid_sql_table_is_rejected_in_explicit_mode() {
    let output = audit_explicit_output("SELECT 1;\n", "sql = 5\n");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "{stderr}");
    assert!(stderr.contains("invalid [[sql]]"), "{stderr}");
}

/// The block that holds the diary schema and the audited migration.
fn diary_block() -> String {
    sql_block("main", "postgresql", "\"schema/diary.sql\", \"migrations/002_ok.sql\"")
}

/// `block` with `schema_source = "execute"`.
fn with_execute_source(block: &str) -> String {
    format!("{}\nschema_source = \"execute\"\n\n", block.trim_end())
}

const DIARY_FILES: [(&str, &str); 2] = [
    ("schema/diary.sql", MOOD_SCHEMA),
    ("migrations/002_ok.sql", ADD_AND_USE),
];

#[test]
fn a_broken_block_no_audited_file_belongs_to_does_not_fail_an_explicit_audit() {
    let broken_blocks = [
        sql_block("missing", "postgresql", "\"nowhere/*.sql\""),
        sql_block("typo", "mysql8", "\"schema/diary.sql\""),
        with_execute_source(&sql_block("executed", "postgresql", "\"x.sql\"")),
    ];
    for broken in broken_blocks {
        let config = format!("{broken}{}", diary_block());
        let output = audit_files_with(
            &DIARY_FILES,
            &["migrations/002_ok.sql"],
            &config,
            &["--format", "json", "--exit-zero"],
        );
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{broken}{stderr}");
        let findings = json_findings(&output);
        assert_eq!(lines_in(&findings, "SC-MIG26", "002_ok.sql"), vec![3], "{broken}");
    }
}

#[test]
fn the_block_chosen_for_an_explicit_file_must_load() {
    let config = sql_block("missing", "postgresql", "\"nowhere/*.sql\"");
    let output = audit_files_with(&DIARY_FILES, &["migrations/002_ok.sql"], &config, &["--exit-zero"]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "{stderr}");
    assert!(
        stderr.contains("[missing] schema pattern 'nowhere/*.sql' matched no files"),
        "{stderr}"
    );

    let executed = with_execute_source(&sql_block("executed", "postgresql", "\"migrations/002_ok.sql\""));
    let output = audit_files_with(&DIARY_FILES, &["migrations/002_ok.sql"], &executed, &["--exit-zero"]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "{stderr}");
    assert!(
        stderr.contains("schema_source=execute is unsupported for engine `postgresql`"),
        "{stderr}"
    );
}

#[test]
fn a_file_in_a_block_of_another_dialect_than_the_audit_is_reported() {
    let files = [("migrations/001_t.sql", "CREATE TABLE t (id INT);\n")];
    let mismatched = sql_block("legacy", "mysql", "\"migrations/001_t.sql\"");
    let output = audit_files_with(&files, &[], &mismatched, &["--format", "json", "--exit-zero"]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    assert!(
        stderr.contains("[[sql]] block 'legacy' (engine mysql) but is audited as postgres"),
        "{stderr}"
    );

    let matching = sql_block("main", "postgresql", "\"migrations/001_t.sql\"");
    let output = audit_files_with(&files, &[], &matching, &["--format", "json", "--exit-zero"]);
    assert!(!String::from_utf8_lossy(&output.stderr).contains("warning:"));

    let output = audit_files_with(&files, &[], &mismatched, &["--dialect", "mysql", "--exit-zero"]);
    assert!(!String::from_utf8_lossy(&output.stderr).contains("warning:"));
}

#[test]
fn a_block_without_an_engine_is_validated_as_postgres_in_both_modes() {
    let block = "[[sql]]\nname = \"main\"\nschema = [\"schema.sql\"]\nqueries = [\"queries.sql\"]\n\
                 schema_source = \"execute\"\n";
    let output = run_config_mode("SELECT 1;\n", block);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "{stderr}");
    assert!(stderr.contains("unsupported for engine `postgres`"), "{stderr}");

    let files = [("schema.sql", "CREATE TABLE t (id INT);\n")];
    let output = audit_files_with(&files, &[], block, &["--exit-zero"]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "{stderr}");
    assert!(stderr.contains("unsupported for engine `postgres`"), "{stderr}");
}

const MARKER_PAIRS: [(&str, &str); 2] = [
    ("-- +migrate Up", "-- +migrate Down"),
    ("-- Up Migration", "-- Down Migration"),
];

#[test]
fn sql_migrate_and_node_pg_migrate_files_are_wrapped_in_a_transaction() {
    let index = "CREATE INDEX CONCURRENTLY orders_status_idx ON orders (status);\n";
    let none = "[audit]\nmigration_transaction = \"none\"\n";
    for (up, down) in MARKER_PAIRS {
        for direction in [up, down] {
            let sql = format!("{direction}\n{index}");
            assert_eq!(lines_of(&audit_json(&sql, None), "SC-MIG22"), vec![2], "{sql}");
            assert!(lines_of(&audit_json(&sql, Some(none)), "SC-MIG22").is_empty(), "{sql}");
        }
    }
}

#[test]
fn sql_migrate_notransaction_opts_out_of_the_runner_transaction() {
    let index = "CREATE INDEX CONCURRENTLY orders_status_idx ON orders (status);\n";
    let sql = format!("-- +migrate Up notransaction\n{index}");
    assert!(lines_of(&audit_json(&sql, None), "SC-MIG22").is_empty(), "{sql}");
}

#[test]
fn a_bare_sql_migrate_notransaction_line_and_a_lowercase_marker_are_not_runner_markers() {
    let index = "CREATE INDEX CONCURRENTLY orders_status_idx ON orders (status);\n";
    let bare = format!("-- +migrate notransaction\n-- +migrate Up\n{index}");
    assert_eq!(lines_of(&audit_json(&bare, None), "SC-MIG22"), vec![3], "{bare}");
    let lowercase = format!("-- +migrate up\n{index}");
    assert!(
        lines_of(&audit_json(&lowercase, None), "SC-MIG22").is_empty(),
        "{lowercase}"
    );
}

#[test]
fn a_comment_that_only_starts_like_a_node_pg_migrate_marker_does_not_open_a_section() {
    let create = "CREATE TABLE posts (id BIGINT);\n";
    let index = "CREATE INDEX posts_id_idx ON posts (id);\n";
    for marker in ["-- migrate:up", "-- +goose Up"] {
        let sql = format!("{marker}\n{create}-- Up migration for posts\n{index}");
        assert!(lines_of(&audit_json(&sql, None), "SC-MIG03").is_empty(), "{sql}");
    }
    let alone = format!("{create}-- Up Migration for posts\n{index}");
    assert!(lines_of(&audit_json(&alone, None), "SC-MIG03").is_empty(), "{alone}");
}

#[test]
fn a_sql_migrate_statement_marker_inside_the_up_section_leaves_the_down_section_apart() {
    let sql = "-- +migrate Up\n-- +migrate StatementBegin\nCREATE TABLE posts (id BIGINT);\n\
               -- +migrate StatementEnd\nCREATE INDEX posts_id_idx ON posts (id);\n-- +migrate Down\n\
               CREATE INDEX posts_down_idx ON posts (id);\n";
    assert_eq!(lines_of(&audit_json(sql, None), "SC-MIG03"), vec![7]);
}

#[test]
fn what_an_up_section_does_is_not_seen_by_the_down_section_of_a_sql_migrate_or_node_pg_migrate_file() {
    let add_not_valid = "ALTER TABLE orders ADD CONSTRAINT orders_total CHECK (total >= 0) NOT VALID;\n";
    let validate = "ALTER TABLE orders VALIDATE CONSTRAINT orders_total;\n";
    let create = "CREATE TABLE posts (id BIGINT);\n";
    let index = "CREATE INDEX posts_id_idx ON posts (id);\n";
    let add_value = "ALTER TYPE mood ADD VALUE 'ok';\n";
    let update = "UPDATE diary SET m = 'ok';\n";
    let config = sql_block("main", "postgresql", "\"schema.sql\"");
    for (up, down) in MARKER_PAIRS {
        let across = format!("{up}\n{add_not_valid}{down}\n{validate}");
        assert!(lines_of(&audit_json(&across, None), "SC-MIG27").is_empty(), "{across}");
        let within = format!("{up}\n{add_not_valid}{validate}{down}\nSELECT 1;\n");
        assert_eq!(lines_of(&audit_json(&within, None), "SC-MIG27"), vec![3], "{within}");

        let across = format!("{up}\n{create}{down}\n{index}");
        assert_eq!(lines_of(&audit_json(&across, None), "SC-MIG03"), vec![4], "{across}");
        let within = format!("{up}\n{create}{index}{down}\nSELECT 1;\n");
        assert!(lines_of(&audit_json(&within, None), "SC-MIG03").is_empty(), "{within}");

        let across = format!("{up}\n{add_value}{down}\n{update}");
        let findings = audit_files_json(&[("schema.sql", MOOD_SCHEMA), ("m.sql", &across)], &config);
        assert!(lines_in(&findings, "SC-MIG26", "m.sql").is_empty(), "{across}");
        let within = format!("{up}\n{add_value}{update}{down}\nSELECT 1;\n");
        let findings = audit_files_json(&[("schema.sql", MOOD_SCHEMA), ("m.sql", &within)], &config);
        assert_eq!(lines_in(&findings, "SC-MIG26", "m.sql"), vec![3], "{within}");
    }
}

#[test]
fn an_idempotent_enum_do_block_does_not_take_the_new_table_exemption_from_mig03() {
    let table = "CREATE TABLE posts (id BIGINT, m mood);\nCREATE INDEX posts_id_idx ON posts (id);\n";
    let idempotent =
        "DO $$ BEGIN CREATE TYPE mood AS ENUM ('ok'); EXCEPTION WHEN duplicate_object THEN NULL; END $$;\n";
    assert!(lines_of(&audit_json(&format!("{idempotent}{table}"), None), "SC-MIG03").is_empty());
}

#[test]
fn a_do_block_that_may_change_the_search_path_takes_the_new_table_exemption_from_mig03() {
    let table = "CREATE TABLE posts (id BIGINT);\nCREATE INDEX posts_id_idx ON posts (id);\n";
    for block in [
        "DO $$ BEGIN SET search_path = archive; END $$;",
        "DO $$ BEGIN PERFORM set_config('search_path', 'archive', false); END $$;",
        "DO $$ BEGIN EXECUTE 'SET search_path = archive'; END $$;",
        "DO $$ BEGIN RESET search_path; END $$;",
        "DO $$ BEGIN RESET ALL; END $$;",
    ] {
        let sql = format!("{block}\n{table}");
        assert_eq!(lines_of(&audit_json(&sql, None), "SC-MIG03"), vec![3], "{sql}");
    }
}

#[test]
fn a_do_block_that_only_looks_like_it_changes_the_search_path_keeps_the_new_table_exemption() {
    let table = "CREATE TABLE posts (id BIGINT);\nCREATE INDEX posts_id_idx ON posts (id);\n";
    for block in [
        "DO $$ BEGIN UPDATE jobs SET executed_at = now(); END $$;",
        "DO $$ BEGIN -- EXECUTE 'x'\n NULL; END $$;",
        "DO $$ BEGIN /* RESET ALL */ NULL; END $$;",
        "DO $$ BEGIN GRANT EXECUTE ON FUNCTION f() TO app; END $$;",
        "DO $$ BEGIN REVOKE EXECUTE ON FUNCTION f() FROM PUBLIC; END $$;",
    ] {
        let sql = format!("{block}\n{table}");
        assert!(lines_of(&audit_json(&sql, None), "SC-MIG03").is_empty(), "{sql}");
    }
}

#[test]
fn copy_data_rows_that_look_like_statements_do_not_make_the_search_path_unknown() {
    let sql = "CREATE TABLE notes (body TEXT);\nCOPY notes (body) FROM stdin;\ndo something\ncall me\n\\.\n\
               CREATE INDEX notes_body_idx ON notes (body);\nCREATE INDEX other_idx ON other (id);\n";
    let findings = audit_json(sql, None);
    assert!(lines_of(&findings, "SC-PARSE01").is_empty(), "{findings:?}");
    assert_eq!(lines_of(&findings, "SC-MIG03"), vec![7]);
}

#[test]
fn an_index_on_a_materialized_view_created_in_the_same_file_is_not_flagged_by_mig03() {
    let view = "CREATE MATERIALIZED VIEW stats AS SELECT 1 AS n;\n";
    let index = "CREATE UNIQUE INDEX stats_n_idx ON stats (n);\n";
    assert!(lines_of(&audit_json(&format!("{view}{index}"), None), "SC-MIG03").is_empty());
    let may_exist = "CREATE MATERIALIZED VIEW IF NOT EXISTS stats AS SELECT 1 AS n;\n";
    assert_eq!(
        lines_of(&audit_json(&format!("{may_exist}{index}"), None), "SC-MIG03"),
        vec![2]
    );
}

#[test]
fn a_table_created_in_the_same_file_is_exempt_from_mig05_and_mig18_but_not_from_mig08() {
    let add_column = "ALTER TABLE orders ADD COLUMN note text NOT NULL;\n";
    let add_check = "ALTER TABLE orders ADD CONSTRAINT orders_total CHECK (total >= 0);\n";
    let truncate = "TRUNCATE orders CASCADE;\n";
    let fresh = format!("CREATE TABLE orders (id BIGINT, total BIGINT);\n{add_column}{add_check}{truncate}");
    let findings = audit_json(&fresh, None);
    assert!(lines_of(&findings, "SC-MIG18").is_empty(), "{findings:?}");
    assert!(lines_of(&findings, "SC-MIG05").is_empty(), "{findings:?}");
    assert_eq!(lines_of(&findings, "SC-MIG08"), vec![4]);

    let existing = format!("{add_column}{add_check}{truncate}");
    let findings = audit_json(&existing, None);
    assert_eq!(lines_of(&findings, "SC-MIG18"), vec![1]);
    assert_eq!(lines_of(&findings, "SC-MIG05"), vec![2]);
    assert_eq!(lines_of(&findings, "SC-MIG08"), vec![3]);

    let may_exist = format!("CREATE TABLE IF NOT EXISTS orders (id BIGINT, total BIGINT);\n{add_column}{add_check}");
    let findings = audit_json(&may_exist, None);
    assert_eq!(lines_of(&findings, "SC-MIG18"), vec![2]);
    assert_eq!(lines_of(&findings, "SC-MIG05"), vec![3]);
}

#[test]
fn a_created_table_loses_the_mig18_exemption_once_it_may_hold_rows_but_keeps_the_mig05_one() {
    let create = "CREATE TABLE orders (id BIGINT, total BIGINT);\n";
    let add_column = "ALTER TABLE orders ADD COLUMN note text NOT NULL;\n";
    let add_check = "ALTER TABLE orders ADD CONSTRAINT orders_total CHECK (total >= 0);\n";
    let exempt = [
        format!("{create}{add_column}"),
        format!("{create}INSERT INTO accounts (id) VALUES (1);\n{add_column}"),
        format!("{create}DELETE FROM orders;\n{add_column}"),
    ];
    for sql in exempt {
        assert!(lines_of(&audit_json(&sql, None), "SC-MIG18").is_empty(), "{sql}");
    }
    let filled = [
        format!("{create}INSERT INTO orders (id) VALUES (1);\n"),
        format!("{create}COPY orders (id) FROM '/tmp/orders.csv';\n"),
        format!("{create}UPDATE orders SET total = 0;\n"),
        format!(
            "{create}MERGE INTO orders USING staging ON orders.id = staging.id \
             WHEN NOT MATCHED THEN INSERT (id) VALUES (staging.id);\n"
        ),
    ];
    for filled_table in filled {
        let sql = format!("{filled_table}{add_column}{add_check}");
        let findings = audit_json(&sql, None);
        assert_eq!(lines_of(&findings, "SC-MIG18"), vec![3], "{sql}");
        assert!(lines_of(&findings, "SC-MIG05").is_empty(), "{sql}");
    }
    let from_a_query = [
        "CREATE TABLE orders AS SELECT 1 AS id, 2 AS total;\n",
        "SELECT 1 AS id, 2 AS total INTO orders;\n",
    ];
    for created in from_a_query {
        let sql = format!("{created}{add_column}");
        assert_eq!(lines_of(&audit_json(&sql, None), "SC-MIG18"), vec![2], "{sql}");
    }
}

#[test]
fn a_renamed_created_table_is_exempt_from_mig05_and_mig18_only_under_its_new_name() {
    let create = "CREATE TABLE orders (id BIGINT, total BIGINT);\nALTER TABLE orders RENAME TO purchases;\n";
    let old_name = format!(
        "{create}ALTER TABLE orders ADD COLUMN note text NOT NULL;\n\
         ALTER TABLE orders ADD CONSTRAINT orders_total CHECK (total >= 0);\n"
    );
    let findings = audit_json(&old_name, None);
    assert_eq!(lines_of(&findings, "SC-MIG18"), vec![3]);
    assert_eq!(lines_of(&findings, "SC-MIG05"), vec![4]);
    let new_name = format!(
        "{create}ALTER TABLE purchases ADD COLUMN note text NOT NULL;\n\
         ALTER TABLE purchases ADD CONSTRAINT orders_total CHECK (total >= 0);\n"
    );
    let findings = audit_json(&new_name, None);
    assert!(lines_of(&findings, "SC-MIG18").is_empty(), "{findings:?}");
    assert!(lines_of(&findings, "SC-MIG05").is_empty(), "{findings:?}");
}

#[test]
fn a_moved_created_table_is_exempt_from_mig05_and_mig18_only_under_its_new_schema() {
    let create = "CREATE TABLE orders (id BIGINT, total BIGINT);\nALTER TABLE orders SET SCHEMA archive;\n";
    let old_schema = format!(
        "{create}ALTER TABLE orders ADD COLUMN note text NOT NULL;\n\
         ALTER TABLE orders ADD CONSTRAINT orders_total CHECK (total >= 0);\n"
    );
    let findings = audit_json(&old_schema, None);
    assert_eq!(lines_of(&findings, "SC-MIG18"), vec![3]);
    assert_eq!(lines_of(&findings, "SC-MIG05"), vec![4]);
    let new_schema = format!(
        "{create}ALTER TABLE archive.orders ADD COLUMN note text NOT NULL;\n\
         ALTER TABLE archive.orders ADD CONSTRAINT orders_total CHECK (total >= 0);\n"
    );
    let findings = audit_json(&new_schema, None);
    assert!(lines_of(&findings, "SC-MIG18").is_empty(), "{findings:?}");
    assert!(lines_of(&findings, "SC-MIG05").is_empty(), "{findings:?}");
}

#[test]
fn create_subscription_that_creates_no_replication_slot_may_run_in_a_transaction() {
    let in_a_transaction = |options: &str| {
        format!("BEGIN;\nCREATE SUBSCRIPTION s CONNECTION 'host=db' PUBLICATION p{options};\nCOMMIT;\n")
    };
    for options in [" WITH (connect = false)", " WITH (create_slot = false)"] {
        let findings = audit_json(&in_a_transaction(options), None);
        assert!(lines_of(&findings, "SC-MIG22").is_empty(), "{options}");
    }
    for options in ["", " WITH (copy_data = false)", " WITH (create_slot = true)"] {
        let findings = audit_json(&in_a_transaction(options), None);
        assert_eq!(lines_of(&findings, "SC-MIG22"), vec![2], "{options}");
    }
}

#[test]
fn findings_are_listed_in_the_order_of_the_statements() {
    let sql = "CREATE INDEX a_idx ON a (id);\nCREATE garbage FOO;\nCREATE INDEX b_idx ON b (id);\nREINDEX INDEX i;\nCREATE INDEX c_idx ON c (id);\n";
    let findings = audit_json(sql, None);
    let lines: Vec<u64> = findings
        .iter()
        .filter(|f| matches!(f["rule_id"].as_str(), Some("SC-MIG03" | "SC-PARSE01" | "SC-PARSE04")))
        .map(|f| f["line"].as_u64().expect("line"))
        .collect();
    assert_eq!(lines, vec![1, 2, 3, 4, 5]);
}

fn message_of(findings: &[serde_json::Value], rule_id: &str) -> String {
    findings
        .iter()
        .find(|f| f["rule_id"] == rule_id)
        .and_then(|f| f["message"].as_str())
        .unwrap_or_else(|| panic!("no {rule_id} finding in {findings:?}"))
        .to_string()
}

#[test]
fn data_change_after_ddl_in_a_runner_transaction_is_flagged_by_mig23() {
    let sql = "ALTER TABLE accounts ADD COLUMN tier text;\nUPDATE accounts SET tier = 'free';\n";
    let findings = audit_json(sql, Some(PER_FILE));
    assert_eq!(lines_of(&findings, "SC-MIG23"), vec![2], "{findings:?}");
    assert_eq!(
        message_of(&findings, "SC-MIG23"),
        "UPDATE runs in the transaction that still holds the lock of `ALTER TABLE accounts` — the lock is held \
         until the transaction commits, so a slow data change extends the outage and a failure rolls the DDL \
         back: the migration runner wraps this file in a transaction — put the data change in its own migration"
    );
    assert!(
        lines_of(&audit_json(sql, None), "SC-MIG23").is_empty(),
        "autocommit holds no lock"
    );
}

#[test]
fn data_change_after_ddl_in_an_explicit_transaction_is_flagged_by_mig23() {
    let sql = "BEGIN;\nALTER TABLE accounts ADD COLUMN tier text;\nUPDATE accounts SET tier = 'free';\nCOMMIT;\n";
    let findings = audit_json(sql, None);
    assert_eq!(lines_of(&findings, "SC-MIG23"), vec![3], "{findings:?}");
    assert!(message_of(&findings, "SC-MIG23").ends_with("end the BEGIN ... COMMIT block before the data change"));
}

#[test]
fn truncate_and_lock_table_hold_a_lock_for_the_data_change_that_follows_them_in_mig23() {
    for (lock, held) in [
        ("TRUNCATE accounts_archive;", "TRUNCATE accounts_archive"),
        (
            "LOCK TABLE accounts_archive IN SHARE MODE;",
            "LOCK TABLE accounts_archive",
        ),
        ("LOCK TABLE accounts_archive;", "LOCK TABLE accounts_archive"),
    ] {
        let sql = format!("BEGIN;\n{lock}\nUPDATE accounts SET tier = 'free';\nCOMMIT;\n");
        let findings = audit_json(&sql, None);
        assert_eq!(lines_of(&findings, "SC-MIG23"), vec![3], "{lock}: {findings:?}");
        assert!(
            message_of(&findings, "SC-MIG23").contains(&format!("the lock of `{held}`")),
            "{lock}"
        );
    }
}

#[test]
fn locks_that_do_not_block_writers_and_dropped_tables_are_not_flagged_by_mig23() {
    for lock in [
        "LOCK TABLE accounts_archive IN ROW EXCLUSIVE MODE;",
        "LOCK TABLE accounts_archive IN SHARE UPDATE EXCLUSIVE MODE;",
        "DROP TABLE accounts_archive;",
    ] {
        let sql = format!("BEGIN;\n{lock}\nUPDATE accounts SET tier = 'free';\nCOMMIT;\n");
        let findings = audit_json(&sql, None);
        assert!(lines_of(&findings, "SC-MIG23").is_empty(), "{lock}: {findings:?}");
    }
}

#[test]
fn seed_rows_for_a_table_created_in_the_file_are_not_flagged_by_mig23() {
    let sql =
        "CREATE TABLE plans (id bigint PRIMARY KEY, name text NOT NULL);\nINSERT INTO plans VALUES (1, 'free');\n";
    assert!(lines_of(&audit_json(sql, Some(PER_FILE)), "SC-MIG23").is_empty());
}

#[test]
fn set_not_null_is_flagged_by_mig24_unless_a_validated_check_precedes_it() {
    let bare = "ALTER TABLE accounts ALTER COLUMN email SET NOT NULL;\n";
    let findings = audit_json(bare, None);
    assert_eq!(lines_of(&findings, "SC-MIG24"), vec![1], "{findings:?}");
    assert!(message_of(&findings, "SC-MIG24").starts_with("SET NOT NULL on `accounts.email` scans the whole table"));

    let safe = "ALTER TABLE accounts ADD CONSTRAINT accounts_email_present CHECK (email IS NOT NULL) NOT VALID;\n\
                ALTER TABLE accounts VALIDATE CONSTRAINT accounts_email_present;\n\
                ALTER TABLE accounts ALTER COLUMN email SET NOT NULL;\n\
                ALTER TABLE accounts DROP CONSTRAINT accounts_email_present;\n";
    assert!(lines_of(&audit_json(safe, None), "SC-MIG24").is_empty());

    let in_new_table =
        "CREATE TABLE accounts (id bigint, email text);\nALTER TABLE accounts ALTER COLUMN email SET NOT NULL;\n";
    assert!(lines_of(&audit_json(in_new_table, None), "SC-MIG24").is_empty());

    let unvalidated = "ALTER TABLE accounts ADD CONSTRAINT accounts_email_present CHECK (email IS NOT NULL) NOT VALID;\n\
                       ALTER TABLE accounts ALTER COLUMN email SET NOT NULL;\n";
    assert_eq!(lines_of(&audit_json(unvalidated, None), "SC-MIG24"), vec![2]);
}

#[test]
fn set_not_null_message_names_the_alternatives_for_a_new_and_an_existing_column() {
    let findings = audit_json("ALTER TABLE accounts ALTER COLUMN email SET NOT NULL;\n", None);
    assert_eq!(
        message_of(&findings, "SC-MIG24"),
        "SET NOT NULL on `accounts.email` scans the whole table under ACCESS EXCLUSIVE — for a column you are \
         adding, add it in one statement with `ADD COLUMN email <type> NOT NULL DEFAULT <constant>` (catalog-only \
         on PostgreSQL 11+); for an existing column, add `CHECK (email IS NOT NULL) NOT VALID`, run VALIDATE \
         CONSTRAINT, then SET NOT NULL (PostgreSQL 12+ skips the scan because of the validated check) and drop \
         the check; PostgreSQL 18 can also add the not-null constraint itself with `ADD CONSTRAINT <name> NOT NULL \
         email NOT VALID` and VALIDATE CONSTRAINT it"
    );
}

#[test]
fn a_check_on_a_dropped_column_does_not_skip_the_set_not_null_scan() {
    let sql = "ALTER TABLE accounts ADD CONSTRAINT accounts_email_present CHECK (email IS NOT NULL) NOT VALID;\n\
               ALTER TABLE accounts VALIDATE CONSTRAINT accounts_email_present;\n\
               ALTER TABLE accounts DROP COLUMN email;\n\
               ALTER TABLE accounts ADD COLUMN email text;\n\
               ALTER TABLE accounts ALTER COLUMN email SET NOT NULL;\n";
    assert_eq!(lines_of(&audit_json(sql, None), "SC-MIG24"), vec![5]);

    let renamed = "ALTER TABLE accounts ADD CONSTRAINT accounts_email_present CHECK (email IS NOT NULL) NOT VALID;\n\
                   ALTER TABLE accounts VALIDATE CONSTRAINT accounts_email_present;\n\
                   ALTER TABLE accounts RENAME COLUMN email TO contact;\n\
                   ALTER TABLE accounts ALTER COLUMN contact SET NOT NULL;\n";
    assert!(lines_of(&audit_json(renamed, None), "SC-MIG24").is_empty());
}

#[test]
fn unnamed_constraints_are_flagged_by_mig21() {
    let sql = "ALTER TABLE accounts ADD UNIQUE (email);\n\
               ALTER TABLE accounts ADD CONSTRAINT accounts_email_key UNIQUE (email);\n\
               ALTER TABLE orders ADD COLUMN account_id bigint REFERENCES accounts (id);\n";
    let findings = audit_json(sql, None);
    assert_eq!(lines_of(&findings, "SC-MIG21"), vec![1, 3], "{findings:?}");
    assert_eq!(
        message_of(&findings, "SC-MIG21"),
        "unique constraint on `accounts` (email) has no name — PostgreSQL generates a `..._key` name from the \
         table and column names that can differ between environments; name it with `CONSTRAINT <name>`"
    );
}

#[test]
fn unnamed_primary_keys_are_not_flagged_by_mig21() {
    let sql = "CREATE TABLE accounts (id bigint PRIMARY KEY, email text);\n\
               ALTER TABLE orders ADD PRIMARY KEY (id);\n\
               ALTER TABLE events ADD COLUMN id bigint PRIMARY KEY;\n";
    let findings = audit_json(sql, None);
    assert!(lines_of(&findings, "SC-MIG21").is_empty(), "{findings:?}");
}

#[test]
fn volatile_defaults_are_flagged_by_mig25_and_constant_ones_are_not() {
    let sql = "ALTER TABLE events ADD COLUMN created_at timestamptz DEFAULT clock_timestamp();\n\
               ALTER TABLE events ADD COLUMN seen boolean NOT NULL DEFAULT false;\n\
               ALTER TABLE events ADD COLUMN noted_at timestamptz DEFAULT now();\n";
    let findings = audit_json(sql, None);
    assert_eq!(lines_of(&findings, "SC-MIG25"), vec![1], "{findings:?}");
    assert_eq!(
        message_of(&findings, "SC-MIG25"),
        "ADD COLUMN `events.created_at` has a DEFAULT that calls the volatile function `clock_timestamp()` — \
         PostgreSQL rewrites the whole table and its indexes under ACCESS EXCLUSIVE; add the column without it, \
         backfill in batches, then set the default for new rows"
    );
}

#[test]
fn defaults_of_unknown_volatility_are_flagged_by_mig39_and_not_by_mig25() {
    let sql = "ALTER TABLE events ADD COLUMN external_ref text DEFAULT make_ref();\n\
               ALTER TABLE events ADD COLUMN noted_at timestamptz DEFAULT now();\n\
               ALTER TABLE events ADD COLUMN token text DEFAULT md5(random()::text);\n";
    let findings = audit_json(sql, None);
    assert_eq!(lines_of(&findings, "SC-MIG39"), vec![1], "{findings:?}");
    assert_eq!(lines_of(&findings, "SC-MIG25"), vec![3], "{findings:?}");
    assert_eq!(
        message_of(&findings, "SC-MIG39"),
        "ADD COLUMN `events.external_ref` has a DEFAULT that calls `make_ref()`, whose volatility scythe cannot \
         tell — PostgreSQL rewrites the whole table and its indexes under ACCESS EXCLUSIVE when it is VOLATILE, the \
         default for a function created without IMMUTABLE or STABLE; declare it IMMUTABLE or STABLE earlier in this \
         file if it is, or add the column without the default, backfill in batches, then set the default for new rows"
    );
}

#[test]
fn a_function_the_file_created_immutable_or_stable_is_not_flagged_by_mig39() {
    let alter = "ALTER TABLE events ADD COLUMN external_ref text DEFAULT make_ref();\n";
    for behavior in ["IMMUTABLE", "STABLE"] {
        let sql =
            format!("CREATE FUNCTION make_ref() RETURNS text LANGUAGE sql {behavior} AS $$ SELECT 'ref' $$;\n{alter}");
        let findings = audit_json(&sql, None);
        assert!(lines_of(&findings, "SC-MIG39").is_empty(), "{behavior}: {findings:?}");
    }
    let volatile = format!("CREATE FUNCTION make_ref() RETURNS text LANGUAGE sql AS $$ SELECT 'ref' $$;\n{alter}");
    assert_eq!(lines_of(&audit_json(&volatile, None), "SC-MIG39"), vec![2]);
}

#[test]
fn enum_value_inserted_through_a_select_is_flagged_by_mig26() {
    let diary = "CREATE TABLE diary (id BIGINT, m mood, note TEXT);\nBEGIN;\nALTER TYPE mood ADD VALUE 'ok';\n";
    let flagged = [
        "INSERT INTO diary (m) SELECT 'ok';",
        "INSERT INTO diary (id, m) SELECT 1, 'ok';",
        "INSERT INTO diary (m) SELECT 'sad' UNION ALL SELECT 'ok';",
        "INSERT INTO diary (m) SELECT * FROM (VALUES ('ok')) AS v;",
    ];
    for statement in flagged {
        let sql = format!("{diary}{statement}\nCOMMIT;\n");
        assert_eq!(lines_of(&audit_json(&sql, None), "SC-MIG26"), vec![4], "{statement}");
    }
    let other_column = format!("{diary}INSERT INTO diary (note) SELECT 'ok';\nCOMMIT;\n");
    assert!(lines_of(&audit_json(&other_column, None), "SC-MIG26").is_empty());
    let committed = "CREATE TABLE diary (id BIGINT, m mood);\nBEGIN;\nALTER TYPE mood ADD VALUE 'ok';\nCOMMIT;\n\
                     INSERT INTO diary (m) SELECT 'ok';\n";
    assert!(lines_of(&audit_json(committed, None), "SC-MIG26").is_empty());
}

#[test]
fn enum_value_set_as_a_column_default_is_flagged_by_mig26() {
    let sql = "CREATE TABLE diary (id BIGINT, m mood, note TEXT);\nBEGIN;\nALTER TYPE mood ADD VALUE 'ok';\n\
               ALTER TABLE diary ALTER COLUMN m SET DEFAULT 'ok';\nALTER TABLE diary ALTER COLUMN note SET DEFAULT 'ok';\nCOMMIT;\n";
    assert_eq!(lines_of(&audit_json(sql, None), "SC-MIG26"), vec![4]);
}

const ENABLE_MIG35: &str = "[lint.rules]\n\"SC-MIG35\" = \"warn\"\n";

#[test]
fn plain_truncate_is_flagged_by_mig33_and_cascade_only_by_mig08() {
    let plain = "TRUNCATE accounts;\n";
    let cascade = "TRUNCATE accounts CASCADE;\n";
    let fresh = "CREATE TABLE accounts (id BIGINT);\nTRUNCATE accounts;\n";
    assert_eq!(lines_of(&audit_json(plain, None), "SC-MIG33"), vec![1]);
    assert!(lines_of(&audit_json(cascade, None), "SC-MIG33").is_empty());
    assert_eq!(lines_of(&audit_json(cascade, None), "SC-MIG08"), vec![1]);
    assert!(lines_of(&audit_json(fresh, None), "SC-MIG33").is_empty());
}

#[test]
fn drop_constraint_on_an_existing_table_is_flagged_by_mig34() {
    let existing = "ALTER TABLE accounts DROP CONSTRAINT accounts_email_key;\n";
    let fresh = "CREATE TABLE accounts (id BIGINT, email TEXT UNIQUE);\n\
                 ALTER TABLE accounts DROP CONSTRAINT accounts_email_key;\n";
    assert_eq!(lines_of(&audit_json(existing, None), "SC-MIG34"), vec![1]);
    assert!(lines_of(&audit_json(fresh, None), "SC-MIG34").is_empty());
}

#[test]
fn unguarded_statements_are_flagged_by_mig35_only_when_it_is_enabled_and_outside_a_transaction() {
    let sql = "CREATE TABLE audit (id BIGINT);\nDROP TABLE old_audit;\nALTER TABLE audit ADD COLUMN note TEXT;\n";
    assert!(lines_of(&audit_json(sql, None), "SC-MIG35").is_empty());
    assert_eq!(
        lines_of(&audit_json(sql, Some(ENABLE_MIG35)), "SC-MIG35"),
        vec![1, 2, 3]
    );

    let guarded = "CREATE TABLE IF NOT EXISTS audit (id BIGINT);\nDROP TABLE IF EXISTS old_audit;\n\
                   ALTER TABLE audit ADD COLUMN IF NOT EXISTS note TEXT;\n";
    assert!(lines_of(&audit_json(guarded, Some(ENABLE_MIG35)), "SC-MIG35").is_empty());

    let wrapped = format!("BEGIN;\n{sql}COMMIT;\n");
    assert!(lines_of(&audit_json(&wrapped, Some(ENABLE_MIG35)), "SC-MIG35").is_empty());
    assert!(lines_of(&audit_json(sql, Some(&format!("{ENABLE_MIG35}{PER_FILE}"))), "SC-MIG35").is_empty());
}

#[test]
fn mig35_flags_separately_parsed_drops_and_judges_a_concurrent_index_by_an_earlier_drop() {
    let drops =
        "DROP FUNCTION f(int);\nDROP TRIGGER t ON accounts;\nDROP POLICY p ON accounts;\nDROP EXTENSION pgcrypto;\n";
    assert_eq!(
        lines_of(&audit_json(drops, Some(ENABLE_MIG35)), "SC-MIG35"),
        vec![1, 2, 3, 4]
    );
    let guarded = "DROP FUNCTION IF EXISTS f(int);\nDROP TRIGGER IF EXISTS t ON accounts;\n";
    assert!(lines_of(&audit_json(guarded, Some(ENABLE_MIG35)), "SC-MIG35").is_empty());

    let create = "CREATE INDEX CONCURRENTLY IF NOT EXISTS i ON accounts (id);\n";
    let dropped = format!("DROP INDEX CONCURRENTLY IF EXISTS i;\n{create}");
    assert_eq!(lines_of(&audit_json(create, Some(ENABLE_MIG35)), "SC-MIG35"), vec![1]);
    assert!(lines_of(&audit_json(&dropped, Some(ENABLE_MIG35)), "SC-MIG35").is_empty());
}

#[test]
fn consecutive_alter_tables_on_one_table_are_flagged_by_mig36_at_the_second() {
    let split = "ALTER TABLE accounts ADD COLUMN a INT;\nALTER TABLE accounts ADD COLUMN b INT;\n\
                 ALTER TABLE accounts ADD COLUMN c INT;\n";
    let merged = "ALTER TABLE accounts ADD COLUMN a INT, ADD COLUMN b INT;\n";
    let apart = "ALTER TABLE accounts ADD COLUMN a INT;\nALTER TABLE orders ADD COLUMN b INT;\n";
    let sections = "-- migrate:up\nALTER TABLE accounts ADD COLUMN a INT;\n\
                    -- migrate:down\nALTER TABLE accounts DROP COLUMN a;\n";
    assert_eq!(lines_of(&audit_json(split, None), "SC-MIG36"), vec![2]);
    assert!(lines_of(&audit_json(merged, None), "SC-MIG36").is_empty());
    assert!(lines_of(&audit_json(apart, None), "SC-MIG36").is_empty());
    assert!(lines_of(&audit_json(sections, None), "SC-MIG36").is_empty());
}

#[test]
fn mig36_resolves_names_skips_actions_postgresql_reorders_and_exempts_an_empty_new_table() {
    let qualified = "ALTER TABLE accounts ADD COLUMN a INT;\nALTER TABLE public.accounts ADD COLUMN b INT;\n";
    let reordered = "ALTER TABLE accounts ADD COLUMN a INT;\nALTER TABLE accounts ALTER COLUMN a TYPE BIGINT;\n";
    let recipe = "ALTER TABLE accounts ALTER COLUMN a SET NOT NULL;\nALTER TABLE accounts DROP CONSTRAINT a_nn;\n";
    let fresh = "CREATE TABLE accounts (id BIGINT);\nALTER TABLE accounts ADD COLUMN a INT;\n\
                 ALTER TABLE accounts ADD COLUMN b INT;\n";
    assert_eq!(lines_of(&audit_json(qualified, None), "SC-MIG36"), vec![2]);
    assert!(lines_of(&audit_json(reordered, None), "SC-MIG36").is_empty());
    assert!(lines_of(&audit_json(recipe, None), "SC-MIG36").is_empty());
    assert!(lines_of(&audit_json(fresh, None), "SC-MIG36").is_empty());
}

#[test]
fn exclusion_constraint_on_an_existing_table_is_flagged_by_mig37() {
    let existing = "ALTER TABLE bookings ADD CONSTRAINT bookings_range_excl EXCLUDE USING gist (during WITH &&);\n";
    let fresh = "CREATE TABLE bookings (during TSTZRANGE);\n\
                 ALTER TABLE bookings ADD CONSTRAINT bookings_range_excl EXCLUDE USING gist (during WITH &&);\n";
    let unique = "ALTER TABLE bookings ADD CONSTRAINT bookings_room_key UNIQUE (room);\n";
    assert_eq!(lines_of(&audit_json(existing, None), "SC-MIG37"), vec![1]);
    assert!(lines_of(&audit_json(fresh, None), "SC-MIG37").is_empty());
    assert!(lines_of(&audit_json(unique, None), "SC-MIG37").is_empty());
}

#[test]
fn json_columns_are_flagged_by_mig38_and_jsonb_is_not() {
    let sql = "CREATE TABLE audit (id BIGINT PRIMARY KEY, payload JSON, body JSONB);\n\
               ALTER TABLE audit ADD COLUMN extra JSON;\nALTER TABLE audit ADD COLUMN extra_b JSONB;\n";
    assert_eq!(lines_of(&audit_json(sql, None), "SC-MIG38"), vec![1, 2]);
}

#[test]
fn json_arrays_and_json_column_type_changes_are_flagged_by_mig38() {
    let sql = "CREATE TABLE audit (id BIGINT PRIMARY KEY, payloads JSON[], bodies JSONB[]);\n\
               ALTER TABLE audit ALTER COLUMN id TYPE BIGINT;\nALTER TABLE audit ALTER COLUMN payloads TYPE JSON;\n";
    assert_eq!(lines_of(&audit_json(sql, None), "SC-MIG38"), vec![1, 3]);
}
