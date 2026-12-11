//! Regression test for issue #208: `scythe audit` used to abandon a whole
//! file at the first statement it could not parse, discarding every
//! finding from statements already parsed successfully (including real
//! security findings) and printing "No findings." with exit 0.
//!
//! Drives the compiled binary via `Command::new(env!("CARGO_BIN_EXE_scythe"))`.

use std::process::Command;

use tempfile::TempDir;

fn scythe_bin() -> Command {
    Command::new(env!("CARGO_BIN_EXE_scythe"))
}

/// A real `GRANT ALL ... TO PUBLIC` finding (SC-SEC02 + SC-SEC03) precedes a
/// statement using syntax the parser cannot handle.
const MIXED_SQL: &str =
    "GRANT ALL ON users TO PUBLIC;\nCREATE POLICY p ON t USING (true) NOT VALID GARBAGE SYNTAX HERE;\n";

/// `scythe audit` must still report the GRANT ALL finding from the
/// statement before the unparseable one, and must exit non-zero (not the
/// silent "No findings." + exit 0 issue #208 reproduces).
#[test]
fn audit_reports_findings_from_statements_before_an_unparseable_one() {
    let dir = TempDir::new().unwrap();
    let sql_path = dir.path().join("bad.sql");
    std::fs::write(&sql_path, MIXED_SQL).unwrap();

    let output = scythe_bin()
        .args(["audit", sql_path.to_str().unwrap()])
        .output()
        .expect("run scythe audit");

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);

    assert!(
        stdout.contains("SC-SEC02") || stdout.contains("SC-SEC03"),
        "the GRANT ALL finding from the parseable statement must survive; \
         stdout: {stdout}\nstderr: {stderr}"
    );
    assert_ne!(
        output.status.code(),
        Some(0),
        "a file with a real security finding must not exit 0, regardless of the unparseable statement; \
         stdout: {stdout}"
    );
    assert!(
        !stdout.trim().is_empty() && stdout != "No findings.\n",
        "audit must not silently report a clean run over a file with a real finding; stdout: {stdout}"
    );
}

/// The unparseable statement itself must be visible as a finding (not just
/// a stderr note a CI job checking the exit code would never see).
#[test]
fn audit_reports_the_unparseable_statement_as_its_own_finding() {
    let dir = TempDir::new().unwrap();
    let sql_path = dir.path().join("bad.sql");
    std::fs::write(&sql_path, MIXED_SQL).unwrap();

    let output = scythe_bin()
        .args(["audit", sql_path.to_str().unwrap()])
        .output()
        .expect("run scythe audit");

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("SC-PARSE01"),
        "the unparseable statement must itself be an error finding, not only a stderr note: {stdout}"
    );
}

/// `SC-PARSE01` joined `parse_registry` so `[lint.rules]` could reach it.
/// Before that, `run_security_rules_over_sql` hardcoded `Severity::Error` at
/// the point this finding was constructed, so a `"SC-PARSE01" = "warn"`
/// entry in `scythe.toml` had no effect: the finding stayed an `error`-level
/// SARIF/JSON result regardless of what `--config` pointed at.
#[test]
fn audit_unparseable_statement_honours_configured_severity() {
    let dir = TempDir::new().unwrap();
    let sql_path = dir.path().join("bad.sql");
    std::fs::write(&sql_path, MIXED_SQL).unwrap();
    let config_path = dir.path().join("scythe.toml");
    std::fs::write(&config_path, "[lint.rules]\n\"SC-PARSE01\" = \"warn\"\n").unwrap();

    let output = scythe_bin()
        .args([
            "audit",
            sql_path.to_str().unwrap(),
            "--config",
            config_path.to_str().unwrap(),
            "--format",
            "json",
        ])
        .output()
        .expect("run scythe audit");

    let stdout = String::from_utf8_lossy(&output.stdout);
    let parsed: serde_json::Value = serde_json::from_str(&stdout).expect("valid JSON");
    let sc_parse01 = parsed
        .as_array()
        .expect("array")
        .iter()
        .find(|f| f["rule_id"] == "SC-PARSE01")
        .unwrap_or_else(|| panic!("SC-PARSE01 must still be reported; stdout: {stdout}"));

    assert_eq!(
        sc_parse01["severity"], "warning",
        "the configured severity must win: {stdout}"
    );
}

#[test]
fn audit_parse_failure_is_operational_even_when_finding_is_disabled() {
    for configured_severity in ["off", "warn"] {
        let dir = TempDir::new().unwrap();
        let sql_path = dir.path().join("bad.sql");
        std::fs::write(
            &sql_path,
            "CREATE ROLE planted_role;\nCREATE POLICY p ON t USING (true) NOT VALID GARBAGE SYNTAX HERE;\n",
        )
        .unwrap();
        let config_path = dir.path().join("scythe.toml");
        std::fs::write(
            &config_path,
            format!("[lint.rules]\n\"SC-PARSE01\" = \"{configured_severity}\"\n"),
        )
        .unwrap();

        let output = scythe_bin()
            .args([
                "audit",
                "--config",
                config_path.to_str().unwrap(),
                "--format",
                "json",
                "--severity",
                "error",
                "--exit-zero",
                sql_path.to_str().unwrap(),
            ])
            .output()
            .expect("run scythe audit");

        assert_eq!(output.status.code(), Some(1), "{configured_severity}");
        let stdout = String::from_utf8_lossy(&output.stdout);
        let _: serde_json::Value = serde_json::from_str(&stdout).expect("audit report remains valid JSON");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains("audit could not parse") && stderr.contains("the audit is incomplete"),
            "stderr: {stderr}"
        );
    }
}

/// Negative control: a file with no parse failures at all must behave
/// exactly as before -- every statement's findings reported, exit non-zero
/// on a real finding.
#[test]
fn audit_reports_findings_normally_when_everything_parses() {
    let dir = TempDir::new().unwrap();
    let sql_path = dir.path().join("clean_grant.sql");
    std::fs::write(&sql_path, "GRANT ALL ON users TO PUBLIC;\n").unwrap();

    let output = scythe_bin()
        .args(["audit", sql_path.to_str().unwrap()])
        .output()
        .expect("run scythe audit");

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("SC-SEC02") || stdout.contains("SC-SEC03"),
        "stdout: {stdout}"
    );
    assert!(
        !stdout.contains("SC-PARSE01"),
        "a fully-parseable file must not report a parse finding: {stdout}"
    );
}

/// Maintenance statements that sqlparser rejects (issue #343) are not parse
/// failures: the audit exits 0 with no `SC-PARSE01` when nothing else is wrong.
#[test]
fn audit_accepts_postgres_maintenance_statements() {
    let statements = [
        "REINDEX INDEX CONCURRENTLY users_pkey;",
        "CLUSTER users USING users_pkey;",
        "CREATE PUBLICATION users_pub FOR ALL TABLES;",
        "DO $$ BEGIN PERFORM 1; END $$;",
        "VACUUM (ANALYZE) users;",
    ];
    for statement in statements {
        let dir = TempDir::new().unwrap();
        let sql_path = dir.path().join("migration.sql");
        std::fs::write(&sql_path, format!("{statement}\n")).unwrap();

        let output = scythe_bin()
            .args(["audit", "--dialect", "postgres", sql_path.to_str().unwrap()])
            .output()
            .expect("run scythe audit");

        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            !stdout.contains("SC-PARSE01"),
            "{statement}: must not report a parse failure; stdout: {stdout}"
        );
        assert_eq!(
            output.status.code(),
            Some(0),
            "{statement}: stdout: {stdout}\nstderr: {stderr}"
        );
    }
}

fn audit_json(sql: &str, dialect: &str) -> (Option<i32>, Vec<serde_json::Value>) {
    let dir = TempDir::new().unwrap();
    let sql_path = dir.path().join("migration.sql");
    std::fs::write(&sql_path, sql).unwrap();

    let output = scythe_bin()
        .args([
            "audit",
            "--dialect",
            dialect,
            "--format",
            "json",
            sql_path.to_str().unwrap(),
        ])
        .output()
        .expect("run scythe audit");

    let stdout = String::from_utf8_lossy(&output.stdout);
    let parsed: serde_json::Value = serde_json::from_str(&stdout).unwrap_or_else(|e| panic!("{e}: {stdout}"));
    (output.status.code(), parsed.as_array().expect("array").clone())
}

fn lines_of(findings: &[serde_json::Value], rule_id: &str) -> Vec<u64> {
    findings
        .iter()
        .filter(|f| f["rule_id"] == rule_id)
        .map(|f| f["line"].as_u64().expect("line"))
        .collect()
}

/// A suppression after a maintenance statement applies to the statement it
/// annotates, and the statement after that is still reported.
#[test]
fn audit_suppression_after_a_maintenance_statement_applies_to_the_intended_statement() {
    let sql = "VACUUM (ANALYZE) users;\n\
               -- scythe-audit: ignore[SC-SEC02,SC-SEC03]\n\
               GRANT ALL ON users TO PUBLIC;\n\
               GRANT ALL ON posts TO PUBLIC;\n";
    let (_, findings) = audit_json(sql, "postgres");

    assert_eq!(lines_of(&findings, "SC-SEC02"), vec![4], "{findings:?}");
    assert!(lines_of(&findings, "SC-PARSE01").is_empty(), "{findings:?}");
}

/// A `;` inside a `DO` body does not shift the statement a suppression
/// attaches to.
#[test]
fn audit_suppression_after_a_do_block_applies_to_the_intended_statement() {
    let sql = "DO $$ BEGIN PERFORM 1; PERFORM 2; END $$;\n\
               -- scythe-audit: ignore[SC-SEC02,SC-SEC03]\n\
               GRANT ALL ON users TO PUBLIC;\n\
               GRANT ALL ON posts TO PUBLIC;\n";
    let (_, findings) = audit_json(sql, "postgres");

    assert_eq!(lines_of(&findings, "SC-SEC02"), vec![4], "{findings:?}");
}

/// A maintenance statement is not analysed by the built-in rules: the audit
/// says so with a warning that does not fail the run.
#[test]
fn audit_warns_that_a_maintenance_statement_was_not_analysed() {
    let (code, findings) = audit_json("REINDEX INDEX CONCURRENTLY users_pkey;\n", "postgres");

    assert_eq!(code, Some(0), "{findings:?}");
    assert_eq!(lines_of(&findings, "SC-PARSE04"), vec![1], "{findings:?}");
    assert!(lines_of(&findings, "SC-PARSE01").is_empty(), "{findings:?}");
}

/// A bare `VACUUM` parses normally: no parse failure and no coverage warning.
#[test]
fn audit_plain_vacuum_is_not_a_parse_failure() {
    let (_, findings) = audit_json("VACUUM users;\n", "postgres");

    assert!(lines_of(&findings, "SC-PARSE01").is_empty(), "{findings:?}");
}

/// PostgreSQL's `FOR NO KEY UPDATE` / `FOR KEY SHARE` are accepted by audit,
/// as they are by `scythe generate`.
#[test]
fn audit_accepts_postgres_row_lock_strengths() {
    let sql = "SELECT id FROM users FOR NO KEY UPDATE;\nSELECT id FROM users FOR KEY SHARE SKIP LOCKED;\n";
    let (code, findings) = audit_json(sql, "postgres");

    assert_eq!(code, Some(0), "{findings:?}");
    assert!(lines_of(&findings, "SC-PARSE01").is_empty(), "{findings:?}");
}

/// sqlparser reads SQLite's `VACUUM INTO 'file'` as `VACUUM` of a table named
/// `INTO` and then fails on the file name: one parse failure, and neither the
/// PostgreSQL option-list re-read nor an unanalysed-statement warning.
#[test]
fn audit_sqlite_vacuum_into_is_a_plain_parse_failure() {
    let (code, findings) = audit_json("VACUUM INTO 'backup.db';\n", "sqlite");

    assert_eq!(lines_of(&findings, "SC-PARSE01"), vec![1], "{findings:?}");
    assert!(lines_of(&findings, "SC-PARSE04").is_empty(), "{findings:?}");
    assert_eq!(code, Some(1), "{findings:?}");
}

fn audit_json_with_config(sql: &str, config: &str) -> (Option<i32>, Vec<serde_json::Value>) {
    let dir = TempDir::new().unwrap();
    let sql_path = dir.path().join("migration.sql");
    std::fs::write(&sql_path, sql).unwrap();
    let config_path = dir.path().join("scythe.toml");
    std::fs::write(&config_path, config).unwrap();

    let output = scythe_bin()
        .args([
            "audit",
            "--config",
            config_path.to_str().unwrap(),
            "--format",
            "json",
            sql_path.to_str().unwrap(),
        ])
        .output()
        .expect("run scythe audit");

    let stdout = String::from_utf8_lossy(&output.stdout);
    let parsed: serde_json::Value = serde_json::from_str(&stdout).unwrap_or_else(|e| panic!("{e}: {stdout}"));
    (output.status.code(), parsed.as_array().expect("array").clone())
}

/// `SC-PARSE04` is configured like the other `SC-PARSE*` rules.
#[test]
fn audit_unanalysed_statement_severity_is_configurable() {
    let sql = "REINDEX INDEX CONCURRENTLY users_pkey;\n";
    let cases = [
        ("warn", 0, Some("warning")),
        ("error", 2, Some("error")),
        ("off", 0, None),
    ];
    for (configured, expected_code, expected_severity) in cases {
        let (code, findings) =
            audit_json_with_config(sql, &format!("[lint.rules]\n\"SC-PARSE04\" = \"{configured}\"\n"));
        let severities: Vec<&str> = findings
            .iter()
            .filter(|f| f["rule_id"] == "SC-PARSE04")
            .map(|f| f["severity"].as_str().expect("severity"))
            .collect();
        assert_eq!(
            severities,
            expected_severity.into_iter().collect::<Vec<_>>(),
            "{configured}"
        );
        assert_eq!(code, Some(expected_code), "{configured}: {findings:?}");
    }
}

/// An inline annotation suppresses the warning for the statement it precedes only.
#[test]
fn audit_unanalysed_statement_can_be_suppressed_inline() {
    let sql = "-- scythe-audit: ignore[SC-PARSE04]\nREINDEX INDEX users_pkey;\nCLUSTER users USING users_pkey;\n";
    let (code, findings) = audit_json(sql, "postgres");

    assert_eq!(code, Some(0), "{findings:?}");
    assert_eq!(lines_of(&findings, "SC-PARSE04"), vec![3], "{findings:?}");
}

/// `SC-PARSE04` appears in the rule catalog.
#[test]
fn audit_lists_the_unanalysed_statement_rule() {
    let output = scythe_bin()
        .args(["audit", "--list-rules"])
        .output()
        .expect("run scythe audit --list-rules");

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert_eq!(output.status.code(), Some(0), "{stdout}");
    assert!(stdout.contains("SC-PARSE04"), "{stdout}");
}
