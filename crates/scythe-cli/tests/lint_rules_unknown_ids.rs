//! A `[lint.rules]` entry naming a rule id scythe does not know is reported, identically in
//! `scythe check`, `scythe lint`, `scythe audit` and `scythe generate --strict`, instead of
//! being silently ignored.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use tempfile::TempDir;

const SCHEMA: &str = "CREATE TABLE users (id INT NOT NULL PRIMARY KEY, name TEXT NOT NULL);\n";

const QUERIES: &str = "-- @name GetUser\n-- @returns :one\nSELECT id, name FROM users WHERE id = $1;\n";

fn project(dir: &Path, lint_rules: &str) -> PathBuf {
    std::fs::write(dir.join("schema.sql"), SCHEMA).unwrap();
    std::fs::write(dir.join("queries.sql"), QUERIES).unwrap();
    let config_path = dir.join("scythe.toml");
    std::fs::write(
        &config_path,
        format!(
            "[scythe]\nversion = \"1\"\n\n[[sql]]\nname = \"main\"\nengine = \"postgresql\"\nschema = [\"schema.sql\"]\n\
             queries = [\"queries.sql\"]\n\n[[sql.gen]]\nbackend = \"typescript-pg\"\noutput = \"gen\"\n\n\
             [lint.rules]\n{lint_rules}"
        ),
    )
    .unwrap();
    config_path
}

fn append(config: &Path, extra: &str) {
    let mut text = std::fs::read_to_string(config).unwrap();
    text.push_str(extra);
    std::fs::write(config, text).unwrap();
}

const USER_RULE: &str = "id = \"X-CUSTOM01\"\nname = \"custom\"\nseverity = \"warn\"\ndescription = \"d\"\nmessage = \"m\"\n\
     matcher = \"function_name_in_set\"\n\n";

fn occurrences(text: &str, needle: &str) -> usize {
    text.matches(needle).count()
}

fn run(args: &[&str], config_path: &Path) -> Output {
    Command::new(env!("CARGO_BIN_EXE_scythe"))
        .args(args)
        .args(["--config", config_path.to_str().unwrap()])
        .output()
        .expect("run scythe")
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

const COMMANDS: [&[&str]; 4] = [&["check"], &["lint"], &["audit"], &["generate", "--strict"]];

#[test]
fn an_unknown_rule_id_warns_and_names_the_id() {
    for args in COMMANDS {
        let dir = TempDir::new().unwrap();
        let config = project(dir.path(), "\"SC-NOPE99\" = \"off\"\n");

        let output = run(args, &config);

        let text = stderr(&output);
        assert!(text.contains("unknown rule id \"SC-NOPE99\""), "{args:?}: {text}");
        assert!(text.contains("[lint.rules]"), "{args:?}: {text}");
    }
}

#[test]
fn an_unknown_rule_id_does_not_change_the_exit_code_without_strict() {
    for args in [&["check"][..], &["lint"], &["audit"]] {
        let dir = TempDir::new().unwrap();
        let clean = run(args, &project(dir.path(), ""));
        let typo = run(args, &project(dir.path(), "\"SC-NOPE99\" = \"off\"\n"));

        assert_eq!(clean.status.code(), typo.status.code(), "{args:?}: {}", stderr(&typo));
    }
}

#[test]
fn a_known_rule_id_is_silent() {
    for args in COMMANDS {
        let dir = TempDir::new().unwrap();
        let config = project(
            dir.path(),
            "\"SC-S01\" = \"warn\"\n\"SC-PARSE01\" = \"warn\"\n\"SC-PRV01\" = \"warn\"\n\"SC-DRF01\" = \"warn\"\n",
        );

        let output = run(args, &config);

        let text = stderr(&output);
        assert!(!text.contains("unknown rule id"), "{args:?}: {text}");
        assert!(!text.contains("severity is fixed"), "{args:?}: {text}");
    }
}

#[test]
fn the_fixed_severity_allow_rules_say_so() {
    for args in COMMANDS {
        for id in ["SC-ALLOW01", "SC-ALLOW02"] {
            let dir = TempDir::new().unwrap();
            let config = project(dir.path(), &format!("\"{id}\" = \"off\"\n"));

            let output = run(args, &config);

            let text = stderr(&output);
            assert!(text.contains(id), "{args:?}: {text}");
            assert!(text.contains("severity is fixed"), "{args:?}: {text}");
            assert!(!text.contains("unknown rule id"), "{args:?}: {text}");
        }
    }
}

#[test]
fn a_typo_suggests_the_closest_known_id() {
    for args in COMMANDS {
        let dir = TempDir::new().unwrap();
        let config = project(dir.path(), "\"SC-S1\" = \"off\"\n");

        let output = run(args, &config);

        let text = stderr(&output);
        assert!(text.contains("unknown rule id \"SC-S1\""), "{args:?}: {text}");
        assert!(text.contains("did you mean \"SC-S01\"?"), "{args:?}: {text}");
    }
}

#[test]
fn an_unknown_rule_id_is_an_error_under_strict() {
    let dir = TempDir::new().unwrap();
    let config = project(dir.path(), "\"SC-NOPE99\" = \"off\"\n");

    let output = run(&["generate", "--strict"], &config);

    let text = stderr(&output);
    assert!(!output.status.success(), "{text}");
    assert!(text.contains("unknown rule id \"SC-NOPE99\""), "{text}");
    assert!(!dir.path().join("gen").exists(), "nothing is written: {text}");
}

#[test]
fn an_unknown_rule_id_in_a_config_with_strict_set_is_an_error() {
    let dir = TempDir::new().unwrap();
    let config = project(dir.path(), "\"SC-NOPE99\" = \"off\"\n");
    let text = std::fs::read_to_string(&config).unwrap();
    std::fs::write(
        &config,
        text.replace("version = \"1\"\n", "version = \"1\"\nstrict = true\n"),
    )
    .unwrap();

    let output = run(&["generate"], &config);

    assert!(!output.status.success(), "{}", stderr(&output));
    assert!(
        stderr(&output).contains("unknown rule id \"SC-NOPE99\""),
        "{}",
        stderr(&output)
    );
}

#[test]
fn a_user_defined_audit_rule_id_is_known() {
    let dir = TempDir::new().unwrap();
    let config = project(dir.path(), "\"X-CUSTOM01\" = \"warn\"\n");
    let mut text = std::fs::read_to_string(&config).unwrap();
    text.push_str(
        "\n[[audit.rule]]\nid = \"X-CUSTOM01\"\nname = \"custom\"\nseverity = \"warn\"\ndescription = \"d\"\n\
         message = \"m\"\nmatcher = \"function_name_in_set\"\n\n[audit.rule.matcher_args]\nfunctions = [\"dump\"]\n",
    );
    std::fs::write(&config, text).unwrap();

    let output = run(&["audit"], &config);

    let text = stderr(&output);
    assert!(!text.contains("unknown rule id"), "{text}");
}

#[test]
fn a_user_defined_audit_rule_id_is_known_to_every_command() {
    for args in COMMANDS {
        let dir = TempDir::new().unwrap();
        let config = project(dir.path(), "\"X-CUSTOM01\" = \"warn\"\n\"X-EXTRA01\" = \"warn\"\n");
        append(
            &config,
            &format!(
                "\n[audit]\nextra_rules = [\"rules.toml\"]\n\n[[audit.rule]]\n{USER_RULE}[audit.rule.matcher_args]\nfunctions = [\"dump\"]\n"
            ),
        );
        std::fs::write(
            dir.path().join("rules.toml"),
            USER_RULE
                .replace("X-CUSTOM01", "X-EXTRA01")
                .replace("id =", "schema_version = 1\n\n[[rule]]\nid =")
                + "[rule.matcher_args]\nfunctions = [\"dump\"]\n",
        )
        .unwrap();

        let output = run(args, &config);

        let text = stderr(&output);
        assert!(!text.contains("unknown rule id"), "{args:?}: {text}");
    }
}

#[test]
fn lint_with_files_warns_even_when_the_config_has_no_sql_block() {
    let dir = TempDir::new().unwrap();
    std::fs::write(dir.path().join("q.sql"), QUERIES).unwrap();
    let config = dir.path().join("scythe.toml");
    std::fs::write(
        &config,
        "[scythe]\nversion = \"1\"\n\n[lint.rules]\n\"SC-NOPE99\" = \"off\"\n",
    )
    .unwrap();

    let output = run(&["lint", dir.path().join("q.sql").to_str().unwrap()], &config);

    let text = stderr(&output);
    assert_eq!(occurrences(&text, "unknown rule id \"SC-NOPE99\""), 1, "{text}");
}

#[test]
fn the_closest_id_is_suggested_whatever_the_case() {
    let dir = TempDir::new().unwrap();
    let config = project(dir.path(), "\"sc-s01\" = \"off\"\n");

    let output = run(&["lint"], &config);

    assert!(
        stderr(&output).contains("did you mean \"SC-S01\"?"),
        "{}",
        stderr(&output)
    );
}

#[test]
fn an_unknown_rule_id_is_reported_exactly_once_per_run() {
    for args in [&["check"][..], &["lint"], &["audit"]] {
        let dir = TempDir::new().unwrap();
        let config = project(dir.path(), "\"SC-NOPE99\" = \"off\"\n");

        let text = stderr(&run(args, &config));

        assert_eq!(
            occurrences(&text, "unknown rule id \"SC-NOPE99\""),
            1,
            "{args:?}: {text}"
        );
    }
}

#[test]
fn audit_discovery_commands_stay_quiet() {
    for args in [&["audit", "--list-rules"][..], &["audit", "--explain", "SC-SEC01"]] {
        let dir = TempDir::new().unwrap();
        let config = project(dir.path(), "\"SC-NOPE99\" = \"off\"\n");

        let output = run(args, &config);

        assert!(output.status.success(), "{args:?}: {}", stderr(&output));
        assert!(
            !stderr(&output).contains("unknown rule id"),
            "{args:?}: {}",
            stderr(&output)
        );
    }
}

#[test]
fn audit_with_explicit_files_reports_once() {
    let dir = TempDir::new().unwrap();
    let config = project(dir.path(), "\"SC-NOPE99\" = \"off\"\n");
    let file = dir.path().join("queries.sql");

    let text = stderr(&run(&["audit", file.to_str().unwrap()], &config));

    assert_eq!(occurrences(&text, "unknown rule id \"SC-NOPE99\""), 1, "{text}");
}

#[test]
fn canonical_audit_ids_and_parse_ids_are_known() {
    let dir = TempDir::new().unwrap();
    let config = project(
        dir.path(),
        "\"SC-SEC01\" = \"warn\"\n\"SC-MIG01\" = \"warn\"\n\"SC-CHK01\" = \"warn\"\n\"SC-PARSE03\" = \"warn\"\n\"SC-PARSE04\" = \"warn\"\n",
    );

    for args in COMMANDS {
        let text = stderr(&run(args, &config));
        assert!(!text.contains("unknown rule id"), "{args:?}: {text}");
    }
}

#[test]
fn machine_readable_check_output_stays_clean_and_parseable() {
    for format in ["json", "sarif"] {
        let dir = TempDir::new().unwrap();
        let config = project(dir.path(), "\"SC-NOPE99\" = \"off\"\n");

        let output = run(&["check", "--format", format], &config);

        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            serde_json::from_str::<serde_json::Value>(&stdout).is_ok(),
            "{format}: {stdout}"
        );
        assert!(!stdout.contains("unknown rule id"), "{format}: {stdout}");
        assert!(stderr(&output).contains("unknown rule id"), "{format}");
    }
}

#[test]
fn the_fixed_severity_message_says_which_severity() {
    let dir = TempDir::new().unwrap();
    let config = project(dir.path(), "\"SC-ALLOW01\" = \"off\"\n\"SC-ALLOW02\" = \"error\"\n");

    let text = stderr(&run(&["lint"], &config));

    assert!(
        text.contains("\"SC-ALLOW01\" has no effect: its severity is fixed (error)"),
        "{text}"
    );
    assert!(
        text.contains("\"SC-ALLOW02\" has no effect: its severity is fixed (warn)"),
        "{text}"
    );
}

#[test]
fn an_empty_id_is_unknown_without_a_suggestion() {
    let dir = TempDir::new().unwrap();
    let config = project(dir.path(), "\"\" = \"off\"\n");

    let text = stderr(&run(&["lint"], &config));

    assert!(text.contains("unknown rule id \"\"; the entry is ignored"), "{text}");
}

#[test]
fn the_strict_error_says_nothing_was_written_and_exits_1() {
    let dir = TempDir::new().unwrap();
    let config = project(dir.path(), "\"SC-NOPE99\" = \"off\"\n\"SC-S1\" = \"off\"\n");

    let output = run(&["generate", "--strict"], &config);

    let text = stderr(&output);
    assert_eq!(output.status.code(), Some(1), "{text}");
    assert!(text.contains("nothing was written"), "{text}");
    assert_eq!(occurrences(&text, "[lint.rules]"), 1, "{text}");
    assert!(
        text.contains("\"SC-NOPE99\"") && text.contains("did you mean \"SC-S01\"?"),
        "{text}"
    );
}
