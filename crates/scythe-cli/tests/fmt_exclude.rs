//! Regression tests for issue #316: `scythe fmt` must be able to leave
//! config-resolved schema files (applied migrations) untouched, through
//! `[fmt] exclude` in `scythe.toml` and the repeatable `--exclude` flag.

use std::path::Path;
use std::process::{Command, Output};

use tempfile::TempDir;

/// Deliberately inconsistent indentation (2 spaces then 4) so sqruff's LT02
/// indentation rule reports the file as needing formatting.
const UNFORMATTED_SQL: &str = "SELECT\n  id,\n    name\nFROM users\nWHERE id = 1;\n";

fn scythe_bin() -> Command {
    Command::new(env!("CARGO_BIN_EXE_scythe"))
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn diagnostics(output: &Output) -> String {
    format!(
        "status: {:?}\nstdout: {}\nstderr: {}",
        output.status.code(),
        String::from_utf8_lossy(&output.stdout),
        stderr(output)
    )
}

/// A project whose `schema` glob matches an unformatted migration and whose
/// `queries` glob matches an unformatted query, with `extra_config` placed ahead of
/// the other tables in `scythe.toml`.
fn write_project(dir: &Path, extra_config: &str) -> String {
    std::fs::create_dir_all(dir.join("migrations")).unwrap();
    std::fs::create_dir_all(dir.join("queries")).unwrap();
    std::fs::write(dir.join("migrations/0001_init.sql"), UNFORMATTED_SQL).unwrap();
    std::fs::write(dir.join("queries/users.sql"), UNFORMATTED_SQL).unwrap();
    let config = format!(
        "{extra_config}\n[scythe]\nversion = \"1\"\n\n[[sql]]\nname = \"app\"\nengine = \"postgresql\"\n\
         schema = [\"migrations/*.sql\"]\nqueries = [\"queries/*.sql\"]\noutput = \"generated\"\n"
    );
    let path = dir.join("scythe.toml");
    std::fs::write(&path, config).unwrap();
    path.display().to_string()
}

fn run_fmt_check(config: &str, extra_args: &[&str]) -> Output {
    scythe_bin()
        .args(["fmt", "--check", "--config", config])
        .args(extra_args)
        .output()
        .expect("run scythe fmt --check")
}

#[test]
fn fmt_without_exclude_still_checks_schema_files() {
    let dir = TempDir::new().unwrap();
    let config = write_project(dir.path(), "");

    let output = run_fmt_check(&config, &[]);
    let err = stderr(&output);
    let diag = diagnostics(&output);

    assert!(err.contains("0001_init.sql needs formatting"), "{diag}");
    assert!(err.contains("users.sql needs formatting"), "{diag}");
}

#[test]
fn fmt_config_exclude_skips_matching_schema_files() {
    let dir = TempDir::new().unwrap();
    let config = write_project(dir.path(), "[fmt]\nexclude = [\"migrations/**\"]\n");

    let output = run_fmt_check(&config, &[]);
    let err = stderr(&output);
    let diag = diagnostics(&output);

    assert!(!err.contains("0001_init.sql"), "{diag}");
    assert!(err.contains("users.sql needs formatting"), "{diag}");
    assert_eq!(output.status.code(), Some(2), "{diag}");
}

#[test]
fn fmt_exclude_flag_skips_matching_schema_files() {
    let dir = TempDir::new().unwrap();
    let config = write_project(dir.path(), "");

    let output = run_fmt_check(&config, &["--exclude", "migrations/*.sql"]);
    let err = stderr(&output);
    let diag = diagnostics(&output);

    assert!(!err.contains("0001_init.sql"), "{diag}");
    assert!(err.contains("users.sql needs formatting"), "{diag}");
}

#[test]
fn fmt_exclude_flag_adds_to_config_exclude() {
    let dir = TempDir::new().unwrap();
    let config = write_project(dir.path(), "[fmt]\nexclude = [\"migrations/**\"]\n");

    let output = run_fmt_check(&config, &["--exclude", "queries/**"]);
    let err = stderr(&output);
    let diag = diagnostics(&output);

    assert!(!err.contains("needs formatting"), "{diag}");
    assert!(err.contains("No SQL files found to format."), "{diag}");
    assert_eq!(output.status.code(), Some(0), "{diag}");
}

#[test]
fn fmt_exclude_never_applies_to_explicit_files() {
    let dir = TempDir::new().unwrap();
    let config = write_project(dir.path(), "[fmt]\nexclude = [\"migrations/**\"]\n");
    let migration = dir.path().join("migrations/0001_init.sql");

    let output = run_fmt_check(&config, &[migration.to_str().unwrap()]);
    let err = stderr(&output);
    let diag = diagnostics(&output);

    assert!(err.contains("0001_init.sql needs formatting"), "{diag}");
}

#[test]
fn fmt_exclude_rejects_invalid_pattern() {
    let dir = TempDir::new().unwrap();
    let config = write_project(dir.path(), "");

    let output = run_fmt_check(&config, &["--exclude", "[unclosed"]);

    assert_eq!(output.status.code(), Some(1), "{}", diagnostics(&output));
    assert!(stderr(&output).contains("invalid fmt exclude pattern '[unclosed'"));
}
