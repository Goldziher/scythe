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

fn rule_ids(findings: &[serde_json::Value]) -> Vec<&str> {
    findings
        .iter()
        .map(|f| f["rule_id"].as_str().expect("rule_id"))
        .collect()
}

/// Maintenance statements that sqlparser rejects (issue #343) are not parse
/// failures: each is reported as exactly one `SC-PARSE04` warning, and the
/// migration rules still classify the statement from its text. A
/// `lock_timeout` is set first so that SC-MIG20 stays out of the way.
#[test]
fn audit_accepts_postgres_maintenance_statements() {
    let cases: [(&str, &[&str], i32); 7] = [
        ("REINDEX INDEX CONCURRENTLY users_pkey;", &["SC-PARSE04"], 0),
        ("DROP INDEX CONCURRENTLY users_status_idx;", &["SC-PARSE04"], 0),
        ("CLUSTER users USING users_pkey;", &["SC-PARSE04", "SC-MIG32"], 2),
        ("CREATE PUBLICATION users_pub FOR ALL TABLES;", &["SC-PARSE04"], 0),
        ("DO $$ BEGIN PERFORM 1; END $$;", &["SC-PARSE04"], 0),
        ("DO LANGUAGE plpgsql $$ BEGIN PERFORM 1; END $$;", &["SC-PARSE04"], 0),
        ("VACUUM (ANALYZE) users;", &["SC-PARSE04"], 0),
    ];
    for (statement, expected_rules, expected_code) in cases {
        let (code, findings) = audit_json(&format!("SET lock_timeout = '5s';\n{statement}\n"), "postgres");

        let mut rules = rule_ids(&findings);
        rules.sort_unstable();
        let mut expected = expected_rules.to_vec();
        expected.sort_unstable();
        assert_eq!(rules, expected, "{statement}: {findings:?}");
        let parse = findings
            .iter()
            .find(|f| f["rule_id"] == "SC-PARSE04")
            .expect("SC-PARSE04");
        assert_eq!(parse["severity"], "warning", "{statement}");
        assert_eq!(code, Some(expected_code), "{statement}: {findings:?}");
    }
}

/// A `DO` with no code string is not a maintenance statement: it is a parse
/// failure like any other unparseable statement.
#[test]
fn audit_do_without_a_code_string_is_a_parse_failure() {
    let (code, findings) = audit_json("DO garbage;\n", "postgres");

    assert_eq!(rule_ids(&findings), ["SC-PARSE01"], "{findings:?}");
    assert_eq!(code, Some(1), "{findings:?}");
}

fn lines_of(findings: &[serde_json::Value], rule_id: &str) -> Vec<u64> {
    findings
        .iter()
        .filter(|f| f["rule_id"] == rule_id)
        .map(|f| f["line"].as_u64().expect("line"))
        .collect()
}

/// A tokenizer failure at the very start of a file (an unterminated string
/// before any statement) is one `SC-PARSE01`, not a panic and not a cascade.
#[test]
fn audit_reports_a_tokenizer_failure_at_file_start_as_exactly_one_parse_failure() {
    for sql in [
        "'unterminated\nGRANT ALL ON users TO bob;\n",
        "/* never closed\nGRANT ALL ON users TO bob;\n",
    ] {
        let (code, findings) = audit_json(sql, "postgres");

        assert_eq!(rule_ids(&findings), ["SC-PARSE01"], "{sql}: {findings:?}");
        assert_eq!(lines_of(&findings, "SC-PARSE01"), vec![1], "{sql}: {findings:?}");
        assert_eq!(code, Some(1), "{sql}: {findings:?}");
    }
}

/// Multibyte text in a comment ahead of a statement on the same line does not
/// shift the line the finding is reported on.
#[test]
fn audit_keeps_line_positions_after_a_multibyte_comment_on_the_statement_line() {
    let sql = "SELECT 1;\n/* caf\u{e9} \u{1f600} */ GRANT ALL ON users TO bob;\nGRANT ALL ON posts TO bob;\n";
    let (_, findings) = audit_json(sql, "postgres");

    assert_eq!(lines_of(&findings, "SC-SEC02"), vec![2, 3], "{findings:?}");
    assert!(lines_of(&findings, "SC-PARSE01").is_empty(), "{findings:?}");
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

/// An annotation line inside a `DO` body is part of the body, not an annotation:
/// it suppresses neither the statement that follows the block nor any other.
#[test]
fn audit_annotation_inside_a_do_body_suppresses_nothing() {
    let sql = "DO $$\n\
               BEGIN\n\
               -- scythe-audit: ignore[SC-SEC02]\n\
               PERFORM 1;\n\
               END\n\
               $$;\n\
               GRANT ALL ON users TO bob;\n\
               GRANT ALL ON posts TO bob;\n";
    let (_, findings) = audit_json(sql, "postgres");

    assert_eq!(lines_of(&findings, "SC-SEC02"), vec![7, 8], "{findings:?}");
}

/// Empty statements (`;;`) are not statements: they do not shift the index a
/// suppression attaches to.
#[test]
fn audit_suppression_after_empty_statements_applies_to_the_intended_statement() {
    let sql = "SELECT 1;;\n\
               -- scythe-audit: ignore[SC-SEC02]\n\
               GRANT ALL ON users TO bob;\n\
               GRANT ALL ON posts TO bob;\n";
    let (_, findings) = audit_json(sql, "postgres");

    assert_eq!(lines_of(&findings, "SC-SEC02"), vec![4], "{findings:?}");
}

/// A MySQL `#` comment and a backtick identifier, each holding a quote, must
/// not swallow the annotation that follows them.
#[test]
fn audit_mysql_suppression_survives_hash_comments_and_backtick_identifiers() {
    let sql = "# it's the users table\n\
               SELECT id FROM `it's`;\n\
               -- scythe-audit: ignore[SC-SEC02]\n\
               GRANT ALL ON users TO bob;\n\
               GRANT ALL ON posts TO bob;\n";
    let (_, findings) = audit_json(sql, "mysql");

    assert_eq!(lines_of(&findings, "SC-SEC02"), vec![5], "{findings:?}");
    assert!(lines_of(&findings, "SC-PARSE01").is_empty(), "{findings:?}");
}

/// A SQL Server `[...]` identifier holding a quote must not swallow the
/// annotation that follows it.
#[test]
fn audit_mssql_suppression_survives_bracket_identifiers() {
    let sql = "SELECT id FROM [o'brien];\n\
               -- scythe-audit: ignore[SC-SEC02]\n\
               GRANT ALL ON users TO bob;\n\
               GRANT ALL ON posts TO bob;\n";
    let (_, findings) = audit_json(sql, "mssql");

    assert_eq!(lines_of(&findings, "SC-SEC02"), vec![4], "{findings:?}");
    assert!(lines_of(&findings, "SC-PARSE01").is_empty(), "{findings:?}");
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
    assert!(lines_of(&findings, "SC-PARSE04").is_empty(), "{findings:?}");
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
    let sql =
        "-- scythe-audit: ignore[SC-PARSE04]\nCREATE PUBLICATION users_pub FOR ALL TABLES;\nVACUUM (ANALYZE) users;\n";
    let (code, findings) = audit_json(sql, "postgres");

    assert_eq!(code, Some(0), "{findings:?}");
    assert_eq!(lines_of(&findings, "SC-PARSE04"), vec![3], "{findings:?}");
}

/// An inline annotation suppresses the finding of a migration rule on a
/// statement the parser has no grammar for, which the rule reads from its text.
/// A `lock_timeout` is set first so that SC-MIG20 stays out of the way.
#[test]
fn audit_inline_suppression_reaches_findings_on_unparsed_statements() {
    let cases = [
        ("REINDEX TABLE users;", "SC-MIG29"),
        ("CLUSTER users USING users_pkey;", "SC-MIG32"),
        ("VACUUM FULL users;", "SC-MIG32"),
    ];
    for (statement, rule_id) in cases {
        let unsuppressed = format!("SET lock_timeout = '5s';\n{statement}\n");
        let (_, findings) = audit_json(&unsuppressed, "postgres");
        assert_eq!(lines_of(&findings, rule_id), vec![2], "{statement}: {findings:?}");

        let suppressed = format!("SET lock_timeout = '5s';\n-- scythe-audit: ignore[{rule_id}]\n{statement}\n");
        let (_, findings) = audit_json(&suppressed, "postgres");
        assert!(lines_of(&findings, rule_id).is_empty(), "{statement}: {findings:?}");

        let other_rule = format!("SET lock_timeout = '5s';\n-- scythe-audit: ignore[SC-MIG01]\n{statement}\n");
        let (_, findings) = audit_json(&other_rule, "postgres");
        assert_eq!(lines_of(&findings, rule_id), vec![3], "{statement}: {findings:?}");
    }
}

/// `CLUSTER` and `VACUUM FULL` rewrite the table under `ACCESS EXCLUSIVE`
/// (SC-MIG32); a `VACUUM` without `FULL`, a table the file created and a
/// `CLUSTER`/`VACUUM FULL` of it are not reported. The fixture harness cannot
/// express these statements, which the parser does not read.
#[test]
fn audit_reports_table_rewriting_maintenance_from_the_statement_text() {
    let cases = [
        ("CLUSTER users USING users_pkey;", true),
        ("CLUSTER users;", true),
        ("VACUUM FULL users;", true),
        ("VACUUM (FULL, ANALYZE) users;", true),
        ("VACUUM users;", false),
        ("VACUUM (ANALYZE) users;", false),
        ("ALTER TABLE users SET TABLESPACE fast;", true),
        ("ALTER TABLE ALL IN TABLESPACE slow SET TABLESPACE fast;", true),
        (
            "CREATE TABLE users (id bigint);\nCLUSTER users USING users_pkey;",
            false,
        ),
        ("CREATE TABLE users (id bigint);\nVACUUM FULL users;", false),
    ];
    for (body, fires) in cases {
        let (_, findings) = audit_json(&format!("SET lock_timeout = '5s';\n{body}\n"), "postgres");
        let reported = lines_of(&findings, "SC-MIG32");
        assert_eq!(!reported.is_empty(), fires, "{body}: {findings:?}");
    }
}

/// `ALTER TABLE ... SET TABLESPACE` is a maintenance statement under audit, so
/// SC-MIG20 and SC-MIG32 read it from its text instead of SC-PARSE01 reporting it.
#[test]
fn audit_reports_set_tablespace_from_the_statement_text() {
    let (_, findings) = audit_json("ALTER TABLE users SET TABLESPACE fast;\n", "postgres");
    let mut rules = rule_ids(&findings);
    rules.sort_unstable();
    assert_eq!(rules, ["SC-MIG20", "SC-MIG32", "SC-PARSE04"], "{findings:?}");
}

/// SC-MIG20 on a statement the parser has no grammar for is suppressed like any
/// other finding, and the statement's other findings stay.
#[test]
fn audit_inline_suppression_of_require_lock_timeout_on_an_unparsed_statement() {
    let (_, findings) = audit_json("REINDEX TABLE users;\n", "postgres");
    assert_eq!(lines_of(&findings, "SC-MIG20"), vec![1], "{findings:?}");

    let (_, findings) = audit_json("-- scythe-audit: ignore[SC-MIG20]\nREINDEX TABLE users;\n", "postgres");
    assert!(lines_of(&findings, "SC-MIG20").is_empty(), "{findings:?}");
    assert_eq!(lines_of(&findings, "SC-MIG29"), vec![2], "{findings:?}");
}

/// A suppression of SC-MIG20 on one statement does not hide the next statement
/// of the same transaction that needs a `lock_timeout` too.
#[test]
fn audit_suppressing_require_lock_timeout_reports_the_next_locking_statement() {
    let sql = "BEGIN;\n-- scythe-audit: ignore[SC-MIG20]\nALTER TABLE users ADD COLUMN nickname text;\n\
               ALTER TABLE orders ADD COLUMN note text;\nALTER TABLE invoices ADD COLUMN memo text;\nCOMMIT;\n";
    let (_, findings) = audit_json(sql, "postgres");
    assert_eq!(lines_of(&findings, "SC-MIG20"), vec![4], "{findings:?}");
}

/// `--list-rules` shows the parse rules audit can emit and `SC-PARSE03`, which
/// belongs to the default rule set, but not `SC-PARSE02`: audit never runs the
/// analyzer.
#[test]
fn audit_list_rules_shows_exactly_the_audit_parse_rules() {
    let output = scythe_bin()
        .args(["audit", "--list-rules"])
        .output()
        .expect("run scythe audit --list-rules");

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert_eq!(output.status.code(), Some(0), "{stdout}");
    let mut parse_ids: Vec<&str> = stdout
        .lines()
        .filter_map(|line| line.split_whitespace().next())
        .filter(|word| word.starts_with("SC-PARSE"))
        .collect();
    parse_ids.sort_unstable();
    assert_eq!(parse_ids, ["SC-PARSE01", "SC-PARSE03", "SC-PARSE04"], "{stdout}");
}

/// `--explain` knows the parse rules audit emits and rejects `SC-PARSE02`.
#[test]
fn audit_explain_covers_only_the_audit_parse_rules() {
    for (rule_id, expected_name) in [
        ("SC-PARSE01", "unparseable-query"),
        ("SC-PARSE04", "unanalysed-statement"),
    ] {
        let output = scythe_bin()
            .args(["audit", "--explain", rule_id])
            .output()
            .expect("run scythe audit --explain");

        let stdout = String::from_utf8_lossy(&output.stdout);
        assert_eq!(output.status.code(), Some(0), "{rule_id}: {stdout}");
        assert!(
            stdout.starts_with(&format!("{rule_id} — {expected_name}\n")),
            "{stdout}"
        );
    }

    let output = scythe_bin()
        .args(["audit", "--explain", "SC-PARSE02"])
        .output()
        .expect("run scythe audit --explain");

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(1), "{stderr}");
    assert!(stderr.contains("no rule with id 'SC-PARSE02'"), "{stderr}");
}
