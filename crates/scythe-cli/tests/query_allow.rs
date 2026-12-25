//! `-- @allow RULE_ID[,RULE_ID...] reason` suppresses findings on one query, identically in
//! `scythe check`, `scythe lint` and `scythe generate --strict`.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use tempfile::TempDir;

const SCHEMA: &str = "CREATE TABLE users (id INT NOT NULL PRIMARY KEY, name TEXT NOT NULL);\n";

const SIBLING: &str = "-- @name RenameEveryone\n-- @returns :exec\nUPDATE users SET name = $1;\n";

fn project(dir: &Path, queries: &str) -> PathBuf {
    project_with(dir, queries, "postgresql", "")
}

fn project_with(dir: &Path, queries: &str, engine: &str, extra_config: &str) -> PathBuf {
    std::fs::write(dir.join("schema.sql"), SCHEMA).unwrap();
    std::fs::write(dir.join("queries.sql"), queries).unwrap();
    let config_path = dir.join("scythe.toml");
    std::fs::write(
        &config_path,
        format!(
            "[scythe]\nversion = \"1\"\n\n[[sql]]\nname = \"main\"\nengine = \"{engine}\"\nschema = [\"schema.sql\"]\n\
             queries = [\"queries.sql\"]\n\n[[sql.gen]]\nbackend = \"typescript-pg\"\noutput = \"gen\"\n\n{extra_config}"
        ),
    )
    .unwrap();
    config_path
}

fn run(args: &[&str], config_path: &Path) -> Output {
    Command::new(env!("CARGO_BIN_EXE_scythe"))
        .args(args)
        .args(["--config", config_path.to_str().unwrap()])
        .output()
        .expect("run scythe")
}

fn output_text(output: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

const COMMANDS: [&[&str]; 3] = [&["check"], &["lint"], &["generate", "--strict"]];

fn allowed(reason_line: &str) -> String {
    format!("-- @name ResetNames\n-- @returns :exec\n{reason_line}\nUPDATE users SET name = $1;\n")
}

#[test]
fn an_allowed_rule_is_suppressed_on_its_query() {
    for args in COMMANDS {
        let dir = TempDir::new().unwrap();
        let config = project(dir.path(), &allowed("-- @allow SC-S01 bulk reset is intended"));

        let output = run(args, &config);

        let text = output_text(&output);
        assert!(output.status.success(), "{args:?}: {text}");
        assert!(!text.contains("SC-S01"), "{args:?}: {text}");
    }
}

#[test]
fn an_allow_does_not_suppress_the_same_rule_on_a_sibling_query() {
    for args in COMMANDS {
        let dir = TempDir::new().unwrap();
        let queries = format!("{}\n{SIBLING}", allowed("-- @allow SC-S01 bulk reset is intended"));
        let config = project(dir.path(), &queries);

        let output = run(args, &config);

        let text = output_text(&output);
        assert!(!output.status.success(), "{args:?}: {text}");
        assert!(text.contains("RenameEveryone"), "{args:?}: {text}");
        assert!(!text.contains("ResetNames [check] error"), "{args:?}: {text}");
        assert!(!text.contains("ResetNames [lint] error"), "{args:?}: {text}");
    }
}

#[test]
fn an_allow_without_a_reason_is_an_error() {
    for args in COMMANDS {
        let dir = TempDir::new().unwrap();
        let config = project(dir.path(), &allowed("-- @allow SC-S01"));

        let output = run(args, &config);

        let text = output_text(&output);
        assert!(!output.status.success(), "{args:?}: {text}");
        assert!(text.contains("SC-ALLOW01"), "{args:?}: {text}");
        assert!(text.contains("requires a rule id and a reason"), "{args:?}: {text}");
    }
}

#[test]
fn an_allow_naming_an_unknown_rule_is_an_error() {
    for args in COMMANDS {
        let dir = TempDir::new().unwrap();
        let config = project(dir.path(), &allowed("-- @allow SC-NOPE99 because"));

        let output = run(args, &config);

        let text = output_text(&output);
        assert!(!output.status.success(), "{args:?}: {text}");
        assert!(text.contains("unknown rule \"SC-NOPE99\""), "{args:?}: {text}");
    }
}

#[test]
fn an_allow_that_suppresses_nothing_is_reported_as_a_warning() {
    let dir = TempDir::new().unwrap();
    let queries = "-- @name Names\n-- @returns :many\n-- @allow SC-S01 no longer needed\nSELECT id, name FROM users;\n";
    let config = project(dir.path(), queries);

    let output = run(&["lint"], &config);

    let text = output_text(&output);
    assert!(output.status.success(), "a warning does not fail lint: {text}");
    assert!(text.contains("SC-ALLOW02"), "{text}");
    assert!(text.contains("suppresses no finding"), "{text}");
}

fn drop_table(allow_line: &str) -> String {
    format!("-- @name DropScratch\n-- @returns :exec\n{allow_line}DROP TABLE IF EXISTS scratch;\n")
}

#[test]
fn an_allow_suppresses_sc_mig01_on_a_drop_table_query_block() {
    for args in COMMANDS {
        let dir = TempDir::new().unwrap();
        let config = project(
            dir.path(),
            &drop_table("-- @allow SC-MIG01 scratch table is rebuilt each run\n"),
        );

        let output = run(args, &config);

        let text = output_text(&output);
        assert!(output.status.success(), "{args:?}: {text}");
        assert!(!text.contains("SC-MIG01"), "{args:?}: {text}");
        assert!(!text.contains("SC-ALLOW"), "{args:?}: {text}");
    }
}

#[test]
fn a_drop_table_query_block_without_an_allow_reports_sc_mig01() {
    for args in COMMANDS {
        let dir = TempDir::new().unwrap();
        let config = project(dir.path(), &drop_table(""));

        let output = run(args, &config);

        let text = output_text(&output);
        assert!(!output.status.success(), "{args:?}: {text}");
        assert!(text.contains("SC-MIG01"), "{args:?}: {text}");
    }
}

#[test]
fn an_allow_on_a_variant_query_covers_every_expanded_combination() {
    let variant_query = "-- @name AllUsers\n-- @returns :many\n-- @variants col = name | id\n\
                         -- @allow SC-S03 every column is wanted\nSELECT * FROM users ORDER BY {{col}};\n";
    for args in COMMANDS {
        let dir = TempDir::new().unwrap();
        let config = project(dir.path(), variant_query);

        let output = run(args, &config);

        let text = output_text(&output);
        assert!(output.status.success(), "{args:?}: {text}");
        assert!(!text.contains("SC-S03"), "{args:?}: {text}");
        assert!(!text.contains("SC-ALLOW"), "{args:?}: {text}");
    }
}

#[test]
fn a_variant_query_without_an_allow_reports_the_rule() {
    let variant_query = "-- @name AllUsers\n-- @returns :many\n-- @variants col = name | id\n\
                         SELECT * FROM users ORDER BY {{col}};\n";
    let dir = TempDir::new().unwrap();
    let config = project(dir.path(), variant_query);

    let output = run(&["lint"], &config);

    let text = output_text(&output);
    assert!(text.contains("SC-S03"), "{text}");
}

#[test]
fn an_allow_naming_a_rule_that_is_off_is_reported_as_unused() {
    let dir = TempDir::new().unwrap();
    let queries = allowed("-- @allow SC-S01 bulk reset is intended");
    let config = project_with(
        dir.path(),
        &queries,
        "postgresql",
        "[lint.rules]\n\"SC-S01\" = \"off\"\n",
    );

    let output = run(&["lint"], &config);

    let text = output_text(&output);
    assert!(output.status.success(), "{text}");
    assert!(text.contains("SC-ALLOW02"), "{text}");
}

#[test]
fn an_allow_naming_a_postgres_only_rule_on_another_engine_is_reported_as_unused() {
    let dir = TempDir::new().unwrap();
    let queries = drop_table("-- @allow SC-MIG01 scratch table is rebuilt each run\n");
    let config = project_with(dir.path(), &queries, "mysql", "");

    let output = run(&["lint"], &config);

    let text = output_text(&output);
    assert!(text.contains("SC-ALLOW02"), "{text}");
    assert!(!text.contains("SC-ALLOW01"), "{text}");
}
