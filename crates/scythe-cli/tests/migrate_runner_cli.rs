//! DB-free CLI tests for `scythe migrate apply|status|baseline|verify`.
//! Everything here fails or returns before a database connection is opened;
//! the live-database scenarios are in `migrate_runner_live.rs`.

use std::fs;

use assert_cmd::Command;
use assert_cmd::assert::Assert;
use tempfile::TempDir;

fn stderr_of(assert: &Assert) -> String {
    String::from_utf8_lossy(&assert.get_output().stderr).into_owned()
}

fn scythe() -> Command {
    Command::cargo_bin("scythe").expect("scythe binary must exist")
}

fn project(engine: &str) -> (TempDir, String) {
    let dir = TempDir::new().unwrap();
    fs::create_dir(dir.path().join("migrations")).unwrap();
    fs::write(dir.path().join("migrations/001_init.sql"), "CREATE TABLE t (id int);\n").unwrap();
    let config = dir.path().join("scythe.toml");
    fs::write(
        &config,
        format!(
            "[scythe]\nversion = \"1\"\n\n[[sql]]\nname = \"main\"\nengine = \"{engine}\"\n\
             schema = [\"migrations/*.sql\"]\nqueries = [\"q.sql\"]\n"
        ),
    )
    .unwrap();
    let path = config.to_string_lossy().into_owned();
    (dir, path)
}

#[test]
fn help_lists_the_runner_subcommands() {
    let assert = scythe().args(["migrate", "--help"]).assert().success();
    let stdout = String::from_utf8_lossy(&assert.get_output().stdout).into_owned();
    for subcommand in ["apply", "status", "baseline", "verify"] {
        assert!(stdout.contains(subcommand), "missing {subcommand}:\n{stdout}");
    }
}

#[test]
fn each_subcommand_has_help() {
    for subcommand in ["apply", "status", "baseline", "verify"] {
        scythe().args(["migrate", subcommand, "--help"]).assert().success();
    }
}

#[test]
fn mysql_blocks_are_rejected_before_connecting() {
    let (_dir, config) = project("mysql");
    let assert = scythe()
        .args([
            "migrate",
            "status",
            "--config",
            &config,
            "--database-url",
            "mysql://u@localhost/db",
        ])
        .assert()
        .failure()
        .code(1);
    let stderr = stderr_of(&assert);
    assert!(stderr.contains("does not support engine `mysql`"), "{stderr}");
}

#[test]
fn invalid_table_names_are_rejected() {
    let (_dir, config) = project("postgresql");
    let assert = scythe()
        .args(["migrate", "verify", "--config", &config, "--table", "t; DROP TABLE x"])
        .assert()
        .failure()
        .code(1);
    assert!(stderr_of(&assert).contains("invalid --table"));
}

#[test]
fn a_missing_database_url_is_an_operational_failure() {
    let (_dir, config) = project("postgresql");
    scythe()
        .args(["migrate", "apply", "--dry-run", "--config", &config])
        .env_remove("DATABASE_URL")
        .env_remove("SCYTHE_DATABASE_URL")
        .assert()
        .failure()
        .code(1);
}

#[test]
fn a_missing_config_is_an_operational_failure() {
    let assert = scythe()
        .args(["migrate", "status", "--config", "/nonexistent/scythe.toml"])
        .assert()
        .failure()
        .code(1);
    assert!(stderr_of(&assert).contains("failed to read config"));
}

#[test]
fn a_positional_path_still_converts_a_sqlc_project() {
    let dir = TempDir::new().unwrap();
    let assert = scythe()
        .current_dir(dir.path())
        .args(["migrate", "missing-sqlc.yaml"])
        .assert()
        .failure();
    assert!(!stderr_of(&assert).contains("unrecognized subcommand"));
}
