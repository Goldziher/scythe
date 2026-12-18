//! `scythe generate --check` runs the full generation, writes nothing, and exits 2 listing every
//! output file that is missing or differs from what generation would write.
//!
//! Every test drives the compiled binary via `Command::new(env!("CARGO_BIN_EXE_scythe"))`.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use tempfile::TempDir;

const SCHEMA_SQL: &str = "CREATE TABLE users (\n  id INT NOT NULL PRIMARY KEY,\n  email TEXT NOT NULL\n);\n";
const QUERIES_SQL: &str = "-- @name GetUser\n-- @returns :one\nSELECT id, email FROM users WHERE id = $1;\n";
const CHANGED_QUERIES_SQL: &str = "-- @name GetUserEmail\n-- @returns :one\nSELECT email FROM users WHERE id = $1;\n";
const UNSAFE_UPDATE_SQL: &str = "-- @name RenameAll\n-- @returns :exec\nUPDATE users SET email = $1;\n";

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

/// A project with two `[[sql.gen]]` targets, `gen_a` and `gen_b`, and its config path.
fn project(dir: &Path, queries: &str) -> PathBuf {
    std::fs::write(dir.join("schema.sql"), SCHEMA_SQL).unwrap();
    std::fs::write(dir.join("queries.sql"), queries).unwrap();
    let config = "[scythe]\nversion = \"1\"\n\n\
        [[sql]]\nname = \"main\"\nengine = \"postgresql\"\n\
        schema = [\"schema.sql\"]\nqueries = [\"queries.sql\"]\n\n\
        [[sql.gen]]\nbackend = \"typescript-pg\"\noutput = \"gen_a\"\n\n\
        [[sql.gen]]\nbackend = \"typescript-pg\"\noutput = \"gen_b\"\n";
    let config_path = dir.join("scythe.toml");
    std::fs::write(&config_path, config).unwrap();
    config_path
}

fn scythe_generate(config_path: &Path, extra_args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_scythe"))
        .args(["generate", "--config", config_path.to_str().unwrap()])
        .args(extra_args)
        .output()
        .expect("run scythe generate")
}

fn generate(config_path: &Path) {
    let output = scythe_generate(config_path, &[]);
    assert!(output.status.success(), "{}", stderr(&output));
}

fn check(config_path: &Path) -> Output {
    scythe_generate(config_path, &["--check"])
}

#[test]
fn check_passes_when_every_output_is_current() {
    let dir = TempDir::new().unwrap();
    let config_path = project(dir.path(), QUERIES_SQL);
    generate(&config_path);

    let output = check(&config_path);

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
}

#[test]
fn check_reports_every_missing_output_and_writes_nothing() {
    let dir = TempDir::new().unwrap();
    let config_path = project(dir.path(), QUERIES_SQL);

    let output = check(&config_path);

    let err = stderr(&output);
    assert_eq!(output.status.code(), Some(2), "{err}");
    let reported: Vec<&str> = err.lines().filter(|line| line.ends_with("queries.ts")).collect();
    assert_eq!(reported.len(), 2, "one line per missing file: {err}");
    assert!(reported[0].contains("gen_a") && reported[1].contains("gen_b"), "{err}");
    assert!(
        !dir.path().join("gen_a").exists(),
        "check must not create the output directory"
    );
    assert!(
        !dir.path().join("gen_b").exists(),
        "check must not create the output directory"
    );
}

#[test]
fn check_reports_only_the_file_that_differs_and_leaves_it_untouched() {
    let dir = TempDir::new().unwrap();
    let config_path = project(dir.path(), QUERIES_SQL);
    generate(&config_path);
    let stale = dir.path().join("gen_b").join("queries.ts");
    std::fs::write(&stale, "// edited by hand\n").unwrap();

    let output = check(&config_path);

    let err = stderr(&output);
    assert_eq!(output.status.code(), Some(2), "{err}");
    assert!(err.lines().any(|line| line.ends_with("gen_b/queries.ts")), "{err}");
    assert!(!err.contains("gen_a"), "a current file must not be reported: {err}");
    assert_eq!(std::fs::read_to_string(&stale).unwrap(), "// edited by hand\n");
}

#[test]
fn check_reports_outputs_that_a_changed_query_makes_stale() {
    let dir = TempDir::new().unwrap();
    let config_path = project(dir.path(), QUERIES_SQL);
    generate(&config_path);
    std::fs::write(dir.path().join("queries.sql"), CHANGED_QUERIES_SQL).unwrap();

    let output = check(&config_path);

    let err = stderr(&output);
    assert_eq!(output.status.code(), Some(2), "{err}");
    assert!(
        err.contains("gen_a/queries.ts") && err.contains("gen_b/queries.ts"),
        "{err}"
    );
}

#[test]
fn check_with_strict_still_fails_on_findings_and_passes_when_clean() {
    let dir = TempDir::new().unwrap();
    let config_path = project(dir.path(), QUERIES_SQL);
    generate(&config_path);

    let clean = scythe_generate(&config_path, &["--check", "--strict"]);
    assert_eq!(clean.status.code(), Some(0), "{}", stderr(&clean));

    std::fs::write(dir.path().join("queries.sql"), UNSAFE_UPDATE_SQL).unwrap();
    let findings = scythe_generate(&config_path, &["--check", "--strict"]);
    let err = stderr(&findings);
    assert_eq!(findings.status.code(), Some(2), "{err}");
    assert!(err.contains("SC-S01"), "{err}");
}

#[test]
fn check_cannot_be_combined_with_validate_output() {
    let dir = TempDir::new().unwrap();
    let config_path = project(dir.path(), QUERIES_SQL);

    let output = scythe_generate(&config_path, &["--check", "--validate-output"]);

    assert_eq!(output.status.code(), Some(2), "{}", stderr(&output));
    assert!(stderr(&output).contains("cannot be used with"), "{}", stderr(&output));
}

#[test]
fn check_reports_a_per_file_module_that_generation_would_remove() {
    let dir = TempDir::new().unwrap();
    std::fs::write(dir.path().join("schema.sql"), SCHEMA_SQL).unwrap();
    std::fs::create_dir(dir.path().join("queries")).unwrap();
    std::fs::write(dir.path().join("queries/a.sql"), QUERIES_SQL).unwrap();
    std::fs::write(dir.path().join("queries/b.sql"), CHANGED_QUERIES_SQL).unwrap();
    let config = "[scythe]\nversion = \"1\"\n\n\
        [[sql]]\nname = \"main\"\nengine = \"postgresql\"\n\
        schema = [\"schema.sql\"]\nqueries = [\"queries/*.sql\"]\n\n\
        [[sql.gen]]\nbackend = \"typescript-pg\"\noutput = \"gen\"\noutput_layout = \"per_file\"\n";
    let config_path = dir.path().join("scythe.toml");
    std::fs::write(&config_path, config).unwrap();
    generate(&config_path);
    assert_eq!(check(&config_path).status.code(), Some(0));

    std::fs::remove_file(dir.path().join("queries/b.sql")).unwrap();
    let output = check(&config_path);

    let err = stderr(&output);
    assert_eq!(output.status.code(), Some(2), "{err}");
    assert!(err.lines().any(|line| line.ends_with("b.ts")), "{err}");
    assert!(dir.path().join("gen/b.ts").exists(), "check must not remove the file");
}
