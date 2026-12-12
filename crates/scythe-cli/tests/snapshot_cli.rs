//! `scythe snapshot` argument and configuration handling that needs no
//! database: what is rejected before a connection is attempted, and how a
//! failed connection is reported. The live behaviour (catalog read, DDL
//! replay, determinism) is covered by `scythe-inspect`'s `snapshot_live.rs`.
//!
//! Drives the compiled binary via `Command::new(env!("CARGO_BIN_EXE_scythe"))`.

use std::process::{Command, Output};

use tempfile::TempDir;

/// An address nothing listens on, so any attempt to connect fails fast.
const UNREACHABLE_URL: &str = "postgres://scythe:hunter2@127.0.0.1:1/shop";

fn snapshot(dir: &TempDir, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_scythe"))
        .arg("snapshot")
        .args(args)
        .current_dir(dir.path())
        .env_remove("DATABASE_URL")
        .env_remove("SCYTHE_DATABASE_URL")
        .output()
        .unwrap()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

#[test]
fn check_without_an_output_file_is_rejected_by_the_argument_parser() {
    let dir = TempDir::new().unwrap();

    let output = snapshot(&dir, &["--database-url", UNREACHABLE_URL, "--check"]);

    assert_eq!(output.status.code(), Some(2), "{}", stderr(&output));
    assert!(stderr(&output).contains("--output"), "{}", stderr(&output));
}

#[test]
fn invalid_arguments_and_config_fail_before_a_connection_is_attempted() {
    let dir = TempDir::new().unwrap();
    std::fs::write(dir.path().join("bad.toml"), "[check]\nignore_objects = [\"queue[\"]\n").unwrap();
    let cases: [(&[&str], &str); 3] = [
        (&["--exclude", "tmp["], "invalid --exclude: invalid glob 'tmp[': "),
        (
            &["--config", "bad.toml"],
            "invalid [check] ignore_objects: invalid glob 'queue[': ",
        ),
        (&["--config", "missing.toml"], "failed to read config 'missing.toml': "),
    ];
    for (args, expected) in cases {
        let mut full = vec!["--database-url", UNREACHABLE_URL];
        full.extend_from_slice(args);

        let output = snapshot(&dir, &full);

        assert_eq!(output.status.code(), Some(1), "{args:?}: {}", stderr(&output));
        assert!(stderr(&output).contains(expected), "{args:?}: {}", stderr(&output));
        assert!(
            !stderr(&output).contains("failed to connect"),
            "{args:?}: {}",
            stderr(&output)
        );
    }
}

#[test]
fn a_failed_connection_is_reported_without_the_password() {
    let dir = TempDir::new().unwrap();

    let output = snapshot(&dir, &["--database-url", UNREACHABLE_URL]);

    let message = stderr(&output);
    assert_eq!(output.status.code(), Some(1), "{message}");
    assert!(
        message.contains("failed to connect to 'postgres://scythe:***@127.0.0.1:1/shop'"),
        "{message}"
    );
    assert!(!message.contains("hunter2"), "{message}");
}

#[test]
fn a_missing_database_url_names_the_ways_to_provide_one() {
    let dir = TempDir::new().unwrap();

    let output = snapshot(&dir, &[]);

    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    assert!(stderr(&output).contains("DATABASE_URL"), "{}", stderr(&output));
}
