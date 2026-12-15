//! `scythe audit` inspects PostgreSQL `CREATE PROCEDURE ... LANGUAGE plpgsql`
//! statements even though `sqlparser` cannot parse them (its grammar is the
//! T-SQL one): the procedure is recovered from its tokens, so SC-SEC13 and
//! SC-SEC14 see it and SC-PARSE01 does not report it.
//!
//! These cases are CLI tests rather than `testing_data/lint/security` fixtures:
//! the fixture harness (`tools/test-generator`) parses each `query_sql` with
//! `scythe_core::parser::parse_query` and runs the lint engine on the result,
//! and `sqlparser` rejects the PostgreSQL `CREATE PROCEDURE` form, so a fixture
//! can only reach the recovery path through `scythe audit`.

use assert_cmd::Command;
use serde_json::Value;
use tempfile::TempDir;

const INJECTABLE_PROCEDURE: &str =
    "CREATE PROCEDURE p(tbl text) LANGUAGE plpgsql SECURITY DEFINER AS $$ BEGIN EXECUTE 'DROP TABLE ' || tbl; END $$;";

const SC_SEC13_MESSAGE: &str = "procedure `p` passes `tbl` into EXECUTE without quote_ident/quote_literal, format %I/%L or USING (SQL injection) — the routine is SECURITY DEFINER, so injected SQL runs with its owner's privileges";

/// The findings and the exit code of `scythe audit --format json` on `sql`.
fn audit(sql: &str) -> (Vec<Value>, Option<i32>) {
    let dir = TempDir::new().expect("tempdir");
    let sql_path = dir.path().join("routines.sql");
    std::fs::write(&sql_path, sql).expect("write routines.sql");
    let config_path = dir.path().join("scythe.toml");
    let output = Command::cargo_bin("scythe")
        .expect("scythe binary must exist")
        .args([
            "audit",
            "--config",
            &config_path.to_string_lossy(),
            "--format",
            "json",
            &sql_path.to_string_lossy(),
        ])
        .output()
        .expect("run scythe audit");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let findings = serde_json::from_str::<Value>(&stdout)
        .unwrap_or_else(|error| panic!("audit must print JSON ({error}): {stdout}"))
        .as_array()
        .expect("findings array")
        .clone();
    (findings, output.status.code())
}

fn with_rule<'a>(findings: &'a [Value], rule_id: &str) -> Vec<&'a Value> {
    findings
        .iter()
        .filter(|finding| finding["rule_id"] == rule_id)
        .collect()
}

#[test]
fn an_injectable_plpgsql_procedure_is_reported() {
    let (findings, code) = audit(INJECTABLE_PROCEDURE);

    let sec13 = with_rule(&findings, "SC-SEC13");
    assert_eq!(sec13.len(), 1, "findings: {findings:?}");
    assert_eq!(sec13[0]["message"], SC_SEC13_MESSAGE);
    assert_eq!(sec13[0]["severity"], "error");
    assert_eq!(sec13[0]["line"], 1);
    assert!(
        with_rule(&findings, "SC-PARSE01").is_empty(),
        "a recovered procedure is not an unparseable statement: {findings:?}"
    );
    assert_eq!(code, Some(2));
}

#[test]
fn the_finding_points_at_the_procedure_in_a_multi_statement_file() {
    let sql = format!(
        "SELECT 1;\n\n-- a comment\n{INJECTABLE_PROCEDURE}\nSELECT 2;\nCREATE PROCEDURE q(tbl text) LANGUAGE plpgsql AS $$ BEGIN EXECUTE format('DROP TABLE %I', tbl); END $$;\n"
    );
    let (findings, _) = audit(&sql);

    let sec13 = with_rule(&findings, "SC-SEC13");
    assert_eq!(sec13.len(), 1, "findings: {findings:?}");
    assert_eq!(sec13[0]["line"], 4);
    assert_eq!(sec13[0]["message"], SC_SEC13_MESSAGE);
    assert!(with_rule(&findings, "SC-PARSE01").is_empty(), "{findings:?}");
}

#[test]
fn a_procedure_after_multi_byte_text_is_recovered_on_the_right_line() {
    for (prefix, line) in [
        ("SELECT 'é'; ", 1),
        ("SELECT '日本語🙂'; SELECT 1; ", 1),
        ("-- café\n", 2),
        ("-- café\nSELECT 'é'; ", 2),
    ] {
        let (findings, code) = audit(&format!("{prefix}{INJECTABLE_PROCEDURE}"));
        let sec13 = with_rule(&findings, "SC-SEC13");
        assert_eq!(sec13.len(), 1, "prefix {prefix:?}, findings: {findings:?}");
        assert_eq!(sec13[0]["message"], SC_SEC13_MESSAGE, "prefix {prefix:?}");
        assert_eq!(sec13[0]["line"], line, "prefix {prefix:?}");
        assert!(
            with_rule(&findings, "SC-PARSE01").is_empty(),
            "prefix {prefix:?}, findings: {findings:?}"
        );
        assert_eq!(code, Some(2), "prefix {prefix:?}");
    }
}

#[test]
fn a_procedure_without_a_trailing_semicolon_is_recovered() {
    let sql = INJECTABLE_PROCEDURE.trim_end_matches(';');
    let (findings, _) = audit(sql);
    assert_eq!(with_rule(&findings, "SC-SEC13").len(), 1, "findings: {findings:?}");
    assert!(with_rule(&findings, "SC-PARSE01").is_empty(), "{findings:?}");
}

#[test]
fn clauses_after_the_body_are_read() {
    let sql = "CREATE OR REPLACE PROCEDURE p(tbl text) AS $$ BEGIN EXECUTE 'DROP TABLE ' || tbl; END $$ LANGUAGE plpgsql SECURITY DEFINER;";
    let (findings, _) = audit(sql);
    let sec13 = with_rule(&findings, "SC-SEC13");
    assert_eq!(sec13.len(), 1, "findings: {findings:?}");
    assert_eq!(sec13[0]["message"], SC_SEC13_MESSAGE);
}

#[test]
fn a_quoted_plpgsql_procedure_is_clean() {
    let sql = "CREATE PROCEDURE p(tbl text) LANGUAGE plpgsql SECURITY DEFINER AS $$ BEGIN EXECUTE 'DROP TABLE ' || quote_ident(tbl); END $$;";
    let (findings, _) = audit(sql);
    assert!(with_rule(&findings, "SC-SEC13").is_empty(), "{findings:?}");
    assert!(with_rule(&findings, "SC-PARSE01").is_empty(), "{findings:?}");
}

#[test]
fn a_procedure_in_another_language_is_not_an_injection_finding() {
    let sql = "CREATE PROCEDURE p(tbl text) LANGUAGE sql SECURITY DEFINER AS $$ SELECT 'DROP TABLE ' || tbl $$;";
    let (findings, _) = audit(sql);
    assert!(with_rule(&findings, "SC-SEC13").is_empty(), "{findings:?}");
    assert!(with_rule(&findings, "SC-SEC14").is_empty(), "{findings:?}");
}

#[test]
fn an_unreadable_plpgsql_procedure_body_is_reported_as_not_inspected() {
    let sql = "CREATE PROCEDURE p(tbl text) LANGUAGE plpgsql AS $$ BEGIN EXECUTE 'DROP TABLE ' || tbl; /* open END $$;";
    let (findings, _) = audit(sql);

    assert!(with_rule(&findings, "SC-SEC13").is_empty(), "{findings:?}");
    let sec14 = with_rule(&findings, "SC-SEC14");
    assert_eq!(sec14.len(), 1, "findings: {findings:?}");
    assert_eq!(
        sec14[0]["message"],
        "procedure `p` body could not be inspected (unterminated block comment); its dynamic EXECUTE statements were not checked for SQL injection"
    );
    assert_eq!(with_rule(&findings, "SC-PARSE01").len(), 0, "{findings:?}");
}

#[test]
fn every_procedure_of_a_file_with_many_procedures_is_reported_at_its_own_line() {
    const PROCEDURES: usize = 60;
    let sql: String = (0..PROCEDURES)
        .map(|index| {
            format!(
                "CREATE PROCEDURE p{index}(tbl text) LANGUAGE plpgsql SECURITY DEFINER AS $$ BEGIN EXECUTE 'DROP TABLE ' || tbl; END $$;\n"
            )
        })
        .collect();

    let (findings, code) = audit(&sql);

    let sec13 = with_rule(&findings, "SC-SEC13");
    assert_eq!(sec13.len(), PROCEDURES, "findings: {findings:?}");
    for (index, finding) in sec13.iter().enumerate() {
        assert_eq!(finding["line"], index + 1, "{finding}");
        assert!(
            finding["message"]
                .as_str()
                .is_some_and(|message| message.starts_with(&format!("procedure `p{index}` "))),
            "{finding}"
        );
    }
    assert_eq!(code, Some(2));
}
