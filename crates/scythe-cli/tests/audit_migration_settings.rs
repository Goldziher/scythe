//! End-to-end tests for the `[audit.migration]` settings (`pg_version`,
//! `lock_timeout_set_externally`, `stable_functions`) and the lock report:
//! `scythe audit --explain-locks` and the `lock_mode` property of the findings
//! of the migration rules in the JSON and SARIF reports.
//!
//! Drives the compiled binary via `Command::new(env!("CARGO_BIN_EXE_scythe"))`.

use std::process::{Command, Output};

use tempfile::TempDir;

/// Run `scythe audit` with `extra_args` on `sql` as `migration.sql`, with
/// `config` as `scythe.toml`, and return the process output.
fn run_audit(sql: &str, config: &str, extra_args: &[&str]) -> Output {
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

fn json_report(sql: &str, config: &str) -> Vec<serde_json::Value> {
    let output = run_audit(sql, config, &["--format", "json", "--exit-zero"]);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let parsed: serde_json::Value = serde_json::from_str(&stdout).unwrap_or_else(|e| panic!("{e}: {stdout}"));
    parsed.as_array().expect("array").clone()
}

fn lines_of(findings: &[serde_json::Value], rule_id: &str) -> Vec<u64> {
    findings
        .iter()
        .filter(|f| f["rule_id"] == rule_id)
        .map(|f| f["line"].as_u64().expect("line"))
        .collect()
}

/// The `[audit.migration]` table with `body` as its keys.
fn migration(body: &str) -> String {
    format!("[audit.migration]\n{body}\n")
}

fn pg(version: u32) -> String {
    migration(&format!("pg_version = {version}"))
}

fn stderr_of(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

#[test]
fn the_lock_timeout_rule_is_silent_when_the_timeout_is_set_externally() {
    let sql = "ALTER TABLE accounts ADD COLUMN nickname text;\n";
    assert_eq!(lines_of(&json_report(sql, ""), "SC-MIG20"), vec![1]);
    assert_eq!(
        lines_of(
            &json_report(sql, &migration("lock_timeout_set_externally = false")),
            "SC-MIG20"
        ),
        vec![1]
    );
    assert!(
        lines_of(
            &json_report(sql, &migration("lock_timeout_set_externally = true")),
            "SC-MIG20"
        )
        .is_empty()
    );
}

#[test]
fn before_postgres_11_a_constant_default_rewrites_the_table() {
    let sql = "ALTER TABLE events ADD COLUMN seen boolean NOT NULL DEFAULT false;\n";
    assert!(lines_of(&json_report(sql, ""), "SC-MIG25").is_empty());
    assert!(lines_of(&json_report(sql, &pg(11)), "SC-MIG25").is_empty());
    let findings = json_report(sql, &pg(10));
    assert_eq!(lines_of(&findings, "SC-MIG25"), vec![1]);
    let message = findings
        .iter()
        .find(|f| f["rule_id"] == "SC-MIG25")
        .map(|f| f["message"].as_str().unwrap().to_string())
        .unwrap();
    assert!(
        message.contains("has a DEFAULT, which PostgreSQL before 11 writes into every existing row"),
        "{message}"
    );
}

#[test]
fn a_function_in_stable_functions_is_not_a_default_of_unknown_volatility() {
    let sql = "ALTER TABLE events ADD COLUMN ref text DEFAULT make_ref();\n";
    assert_eq!(lines_of(&json_report(sql, ""), "SC-MIG39"), vec![1]);
    assert!(
        lines_of(
            &json_report(sql, &migration("stable_functions = [\"Make_Ref\"]")),
            "SC-MIG39"
        )
        .is_empty()
    );
    assert_eq!(
        lines_of(
            &json_report(sql, &migration("stable_functions = [\"other_ref\"]")),
            "SC-MIG39"
        ),
        vec![1]
    );
}

#[test]
fn a_qualified_function_in_stable_functions_matches_by_its_last_segment() {
    let sql = "ALTER TABLE events ADD COLUMN ref text DEFAULT make_ref();\n";
    assert!(
        lines_of(
            &json_report(sql, &migration("stable_functions = [\"public.make_ref\"]")),
            "SC-MIG39"
        )
        .is_empty()
    );
}

#[test]
fn an_empty_or_blank_stable_function_is_rejected_and_the_key_is_named() {
    for entry in ["", " ", "make ref"] {
        let output = run_audit(
            "SELECT 1;\n",
            &migration(&format!("stable_functions = [{entry:?}]")),
            &[],
        );
        let stderr = stderr_of(&output);
        assert!(!output.status.success(), "{entry:?}: {stderr}");
        assert!(stderr.contains("stable_functions"), "{entry:?}: {stderr}");
    }
}

#[test]
fn a_bare_add_value_in_a_transaction_is_reported_before_postgres_12() {
    let sql = "BEGIN;\nALTER TYPE mood ADD VALUE 'ok';\nCOMMIT;\n";
    assert!(lines_of(&json_report(sql, ""), "SC-MIG26").is_empty());
    assert!(lines_of(&json_report(sql, &pg(12)), "SC-MIG26").is_empty());
    assert_eq!(lines_of(&json_report(sql, &pg(11)), "SC-MIG26"), vec![2]);
}

#[test]
fn a_bare_add_value_outside_a_transaction_is_never_reported() {
    let sql = "ALTER TYPE mood ADD VALUE 'ok';\n";
    assert!(lines_of(&json_report(sql, &pg(11)), "SC-MIG26").is_empty());
}

#[test]
fn reindex_is_reported_from_postgres_12_only() {
    let sql = "REINDEX TABLE accounts;\n";
    assert_eq!(lines_of(&json_report(sql, &pg(12)), "SC-MIG29"), vec![1]);
    assert_eq!(lines_of(&json_report(sql, ""), "SC-MIG29"), vec![1]);
    assert!(lines_of(&json_report(sql, &pg(11)), "SC-MIG29").is_empty());
}

#[test]
fn detach_partition_is_reported_from_postgres_14_only() {
    let sql = "ALTER TABLE measurements DETACH PARTITION measurements_2024;\n";
    assert_eq!(lines_of(&json_report(sql, &pg(14)), "SC-MIG31"), vec![1]);
    assert!(lines_of(&json_report(sql, &pg(13)), "SC-MIG31").is_empty());
}

#[test]
fn an_unknown_audit_migration_key_is_rejected_and_named() {
    let output = run_audit("SELECT 1;\n", &migration("pg_versoin = 14"), &[]);
    let stderr = stderr_of(&output);
    assert!(!output.status.success(), "{stderr}");
    assert!(stderr.contains("invalid [audit.migration]"), "{stderr}");
    assert!(stderr.contains("pg_versoin"), "{stderr}");
}

#[test]
fn an_audit_migration_value_of_the_wrong_type_is_rejected() {
    for body in [
        "pg_version = \"15\"",
        "lock_timeout_set_externally = \"yes\"",
        "stable_functions = \"now\"",
    ] {
        let output = run_audit("SELECT 1;\n", &migration(body), &[]);
        let stderr = stderr_of(&output);
        assert!(!output.status.success(), "{body}: {stderr}");
        assert!(stderr.contains("invalid [audit.migration]"), "{body}: {stderr}");
    }
}

#[test]
fn a_postgres_version_out_of_range_is_rejected() {
    for version in [0, 8, 100] {
        let output = run_audit("SELECT 1;\n", &pg(version), &[]);
        let stderr = stderr_of(&output);
        assert!(!output.status.success(), "{version}: {stderr}");
        assert!(stderr.contains("out of range"), "{version}: {stderr}");
    }
}

#[test]
fn an_audit_migration_that_is_not_a_table_is_rejected() {
    let output = run_audit("SELECT 1;\n", "[audit]\nmigration = 5\n", &[]);
    let stderr = stderr_of(&output);
    assert!(!output.status.success(), "{stderr}");
    assert!(stderr.contains("invalid [audit.migration]"), "{stderr}");
}

#[test]
fn config_mode_reads_the_audit_migration_table() {
    let sql_block =
        "[[sql]]\nname = \"main\"\nengine = \"postgresql\"\nschema = [\"schema.sql\"]\nqueries = [\"queries.sql\"]\n\n";
    let run = |audit_table: &str| {
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("schema.sql"), "CREATE TABLE accounts (id BIGINT);\n").unwrap();
        std::fs::write(
            dir.path().join("queries.sql"),
            "ALTER TABLE accounts ADD COLUMN nickname text;\n",
        )
        .unwrap();
        let config_path = dir.path().join("scythe.toml");
        std::fs::write(&config_path, format!("{sql_block}{audit_table}")).unwrap();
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
    };
    let report = |output: &Output| {
        let parsed: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        parsed.as_array().unwrap().clone()
    };
    assert_eq!(lines_of(&report(&run("")), "SC-MIG20"), vec![1]);
    let external = run(&migration("lock_timeout_set_externally = true"));
    assert!(lines_of(&report(&external), "SC-MIG20").is_empty());
    let invalid = run(&migration("pg_versoin = 14"));
    assert!(!invalid.status.success());
    assert!(stderr_of(&invalid).contains("invalid [audit.migration]"));
}

const LOCK_REPORT_SQL: &str = "ALTER TABLE accounts ADD COLUMN tier text;\n\
     ALTER TABLE accounts ALTER COLUMN age TYPE bigint;\n\
     CREATE INDEX CONCURRENTLY accounts_tier_idx ON accounts (tier);\n";

#[test]
fn explain_locks_lists_the_lock_each_statement_takes() {
    let output = run_audit(LOCK_REPORT_SQL, "", &["--explain-locks"]);
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(output.status.success(), "{}", stderr_of(&output));
    let rows: Vec<Vec<&str>> = stdout
        .lines()
        .map(|line| {
            line.split("  ")
                .map(str::trim)
                .filter(|cell| !cell.is_empty())
                .collect()
        })
        .collect();
    assert_eq!(rows.len(), 3, "{stdout}");
    assert!(rows[0][0].ends_with("migration.sql:1"), "{stdout}");
    assert_eq!(
        rows[0][1..],
        [
            "ALTER TABLE ... ADD COLUMN",
            "accounts",
            "ACCESS EXCLUSIVE",
            "blocks reads and writes",
            "no rewrite"
        ]
    );
    assert!(rows[1][0].ends_with("migration.sql:2"), "{stdout}");
    assert_eq!(
        rows[1][1..],
        [
            "ALTER TABLE ... ALTER COLUMN TYPE",
            "accounts",
            "ACCESS EXCLUSIVE",
            "blocks reads and writes",
            "rewrite depends on the change"
        ]
    );
    assert!(rows[2][0].ends_with("migration.sql:3"), "{stdout}");
    assert_eq!(
        rows[2][1..],
        [
            "CREATE INDEX",
            "accounts",
            "SHARE UPDATE EXCLUSIVE",
            "blocks other schema changes (reads and writes still run)",
            "no rewrite"
        ]
    );
}

#[test]
fn explain_locks_reads_statements_the_parser_has_no_grammar_for() {
    let output = run_audit("VACUUM FULL accounts;\n", "", &["--explain-locks"]);
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(output.status.success(), "{}", stderr_of(&output));
    assert!(stdout.contains("VACUUM FULL"), "{stdout}");
    assert!(stdout.contains("ACCESS EXCLUSIVE"), "{stdout}");
    assert!(stdout.contains("rewrites the table"), "{stdout}");
}

#[test]
fn explain_locks_prints_nothing_but_a_note_for_statements_that_take_no_lock() {
    let output = run_audit("SELECT 1;\n", "", &["--explain-locks"]);
    assert!(output.status.success(), "{}", stderr_of(&output));
    assert!(output.stdout.is_empty());
    assert!(stderr_of(&output).contains("no statement takes a lock"));
}

#[test]
fn explain_locks_does_not_run_the_rules_and_exits_zero_on_a_finding() {
    let output = run_audit("DROP TABLE accounts;\n", "", &["--explain-locks"]);
    assert!(output.status.success(), "{}", stderr_of(&output));
    assert!(String::from_utf8_lossy(&output.stdout).contains("DROP TABLE"));
}

/// A project whose `[[sql]]` block reads `migrations/1_accounts.sql` as `format`.
fn migration_project(format: &str, migration: &str) -> (TempDir, std::path::PathBuf) {
    let dir = TempDir::new().unwrap();
    std::fs::create_dir_all(dir.path().join("migrations")).unwrap();
    let migration_path = dir.path().join("migrations").join("1_accounts.sql");
    std::fs::write(&migration_path, migration).unwrap();
    std::fs::write(
        dir.path().join("scythe.toml"),
        format!(
            "[scythe]\nversion = \"1\"\n\n[[sql]]\nname = \"main\"\nengine = \"postgresql\"\nmigration_format = \"{format}\"\n\
             schema = [\"migrations/*.sql\"]\nqueries = [\"queries.sql\"]\noutput = \"generated\"\n"
        ),
    )
    .unwrap();
    (dir, migration_path)
}

fn explain_locks_of(dir: &TempDir, migration_path: &std::path::Path) -> Output {
    Command::new(env!("CARGO_BIN_EXE_scythe"))
        .args(["audit", "--explain-locks", "--config", "scythe.toml"])
        .arg(migration_path)
        .current_dir(dir.path())
        .output()
        .expect("run scythe audit")
}

#[test]
fn explain_locks_skips_the_down_section_of_a_goose_or_dbmate_migration() {
    let goose = "-- +goose Up\nALTER TABLE accounts ADD COLUMN nickname text;\n-- +goose Down\nDROP TABLE accounts;\n";
    let dbmate =
        "-- migrate:up\nALTER TABLE accounts ADD COLUMN nickname text;\n-- migrate:down\nDROP TABLE accounts;\n";
    for (format, migration) in [("goose", goose), ("dbmate", dbmate)] {
        let (dir, path) = migration_project(format, migration);
        let output = explain_locks_of(&dir, &path);
        assert!(output.status.success(), "{format}: {}", stderr_of(&output));
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(stdout.contains("ALTER TABLE"), "{format}: {stdout}");
        assert!(!stdout.contains("DROP TABLE"), "{format}: {stdout}");
        assert_eq!(stdout.lines().count(), 1, "{format}: {stdout}");
    }
}

#[test]
fn explain_locks_needs_explicit_files() {
    let dir = TempDir::new().unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_scythe"))
        .args(["audit", "--explain-locks"])
        .current_dir(dir.path())
        .output()
        .expect("run scythe audit");
    assert!(!output.status.success());
    assert!(stderr_of(&output).contains("requires explicit SQL file"));
}

#[test]
fn explain_locks_rejects_another_dialect() {
    let output = run_audit("SELECT 1;\n", "", &["--explain-locks", "--dialect", "mysql"]);
    assert!(!output.status.success());
    assert!(stderr_of(&output).contains("PostgreSQL locks"));
}

#[test]
fn explain_locks_conflicts_with_the_other_report_modes() {
    for flag in ["--list-rules", "--cluster-scope"] {
        let output = run_audit("SELECT 1;\n", "", &["--explain-locks", flag]);
        assert!(!output.status.success(), "{flag}");
    }
}

#[test]
fn explain_locks_reports_a_bad_audit_migration_table() {
    let output = run_audit("SELECT 1;\n", &migration("pg_versoin = 14"), &["--explain-locks"]);
    assert!(!output.status.success());
    assert!(stderr_of(&output).contains("invalid [audit.migration]"));
}

#[test]
fn json_findings_of_migration_rules_carry_the_lock_as_properties() {
    let sql =
        "ALTER TABLE accounts ALTER COLUMN age TYPE bigint;\nCREATE INDEX accounts_tier_idx ON accounts (tier);\n";
    let findings = json_report(sql, "");
    let find = |rule: &str| {
        findings
            .iter()
            .find(|f| f["rule_id"] == rule)
            .unwrap_or_else(|| panic!("{findings:?}"))
    };
    let alter = &find("SC-MIG09")["properties"];
    assert_eq!(alter["lock_mode"], "ACCESS EXCLUSIVE");
    assert_eq!(alter["lock_blocks"], "blocks reads and writes");
    assert_eq!(alter["table_rewrite"], "depends");
    let index = &find("SC-MIG03")["properties"];
    assert_eq!(index["lock_mode"], "SHARE");
    assert_eq!(index["table_rewrite"], "no");
}

#[test]
fn json_findings_of_other_rules_carry_no_properties() {
    let findings = json_report("GRANT ALL ON accounts TO PUBLIC;\n", "");
    let finding = findings.iter().find(|f| f["rule_id"] == "SC-SEC02").expect("SC-SEC02");
    assert!(finding.get("properties").is_none(), "{finding}");
}

#[test]
fn sarif_results_of_migration_rules_carry_the_lock_as_properties() {
    let output = run_audit(
        "CREATE INDEX accounts_tier_idx ON accounts (tier);\n",
        "",
        &["--format", "sarif", "--exit-zero"],
    );
    let parsed: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let results = parsed["runs"][0]["results"].as_array().unwrap();
    let result = results
        .iter()
        .find(|r| r["ruleId"] == "SC-MIG03")
        .unwrap_or_else(|| panic!("{results:?}"));
    assert_eq!(result["properties"]["lock_mode"], "SHARE");
    assert_eq!(result["properties"]["lock_blocks"], "blocks writes (reads still run)");
    assert_eq!(result["properties"]["table_rewrite"], "no");
    assert_eq!(result["properties"]["source"], "audit");
}

#[test]
fn migration_rule_messages_name_the_lock_of_the_statement() {
    let findings = json_report("CREATE INDEX accounts_tier_idx ON accounts (tier);\n", "");
    let message = findings
        .iter()
        .find(|f| f["rule_id"] == "SC-MIG03")
        .map(|f| f["message"].as_str().unwrap().to_string())
        .expect("SC-MIG03");
    assert!(
        message.contains("takes SHARE, which blocks writes (reads still run)"),
        "{message}"
    );
}
