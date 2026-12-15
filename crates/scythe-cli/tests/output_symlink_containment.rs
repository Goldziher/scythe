//! `generate` and `fmt` must not write or delete through a symlink that leaves the project.
//!
//! Every test drives the compiled binary and builds a self-contained project next to an
//! `outside` directory the project's symlinks point at.

#![cfg(unix)]

use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use tempfile::TempDir;

const SCHEMA_SQL: &str = "CREATE TABLE users (id bigint PRIMARY KEY, name text NOT NULL);\n";
const QUERY_SQL: &str = "-- @name GetUser\n-- @returns :one\nSELECT id, name FROM users WHERE id = $1;\n";
const UNFORMATTED_SQL: &str = "SELECT\n  id,\n    name\nFROM users\nWHERE id = $1;\n";

struct Fixture {
    _root: TempDir,
    project: PathBuf,
    outside: PathBuf,
}

fn fixture() -> Fixture {
    let root = TempDir::new().unwrap();
    let project = root.path().join("project");
    let outside = root.path().join("outside");
    std::fs::create_dir_all(project.join("queries")).unwrap();
    std::fs::create_dir(&outside).unwrap();
    std::fs::write(project.join("schema.sql"), SCHEMA_SQL).unwrap();
    std::fs::write(project.join("queries/users.sql"), QUERY_SQL).unwrap();
    Fixture {
        _root: root,
        project,
        outside,
    }
}

fn write_config(project: &Path, gen_options: &str, queries: &str) -> PathBuf {
    let config = format!(
        "[scythe]\nversion = \"1\"\n\n\
         [[sql]]\nname = \"main\"\nengine = \"postgresql\"\n\
         schema = [\"schema.sql\"]\nqueries = [{queries}]\n\n\
         [[sql.gen]]\nbackend = \"typescript-pg\"\noutput = \"gen\"\n{gen_options}"
    );
    let path = project.join("scythe.toml");
    std::fs::write(&path, config).unwrap();
    path
}

fn run(command: &str, config: &Path, extra: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_scythe"))
        .arg(command)
        .arg("--config")
        .arg(config)
        .args(extra)
        .output()
        .expect("run scythe")
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn is_empty_dir(path: &Path) -> bool {
    std::fs::read_dir(path).unwrap().next().is_none()
}

#[test]
fn generate_refuses_an_output_directory_that_is_a_symlink_out_of_the_project() {
    let f = fixture();
    symlink(&f.outside, f.project.join("gen")).unwrap();
    let config = write_config(&f.project, "", "\"queries/*.sql\"");

    let output = run("generate", &config, &[]);

    assert!(!output.status.success(), "{}", stderr(&output));
    assert!(
        stderr(&output).contains("resolves outside the project root"),
        "{}",
        stderr(&output)
    );
    assert!(is_empty_dir(&f.outside), "nothing may be written through the link");
}

#[test]
fn generate_refuses_a_per_file_subdirectory_that_is_a_symlink_out_of_the_project() {
    let f = fixture();
    std::fs::create_dir(f.project.join("queries/sub")).unwrap();
    std::fs::write(
        f.project.join("queries/sub/orders.sql"),
        QUERY_SQL.replace("GetUser", "GetOrder"),
    )
    .unwrap();
    std::fs::create_dir(f.project.join("gen")).unwrap();
    symlink(&f.outside, f.project.join("gen/sub")).unwrap();
    let config = write_config(&f.project, "output_layout = \"per_file\"\n", "\"queries/**/*.sql\"");

    let output = run("generate", &config, &[]);

    assert!(!output.status.success(), "{}", stderr(&output));
    assert!(
        stderr(&output).contains("resolves outside the project root"),
        "{}",
        stderr(&output)
    );
    assert!(is_empty_dir(&f.outside), "nothing may be written through the link");
}

#[test]
fn generate_does_not_delete_stale_modules_through_a_symlinked_output_directory() {
    let f = fixture();
    let victim = f.outside.join("old.ts");
    std::fs::write(&victim, "// scythe:provenance backend=typescript-pg\nexport {};\n").unwrap();
    symlink(&f.outside, f.project.join("gen")).unwrap();
    let config = write_config(&f.project, "output_layout = \"per_file\"\n", "\"queries/**/*.sql\"");

    let output = run("generate", &config, &[]);

    assert!(!output.status.success(), "{}", stderr(&output));
    assert!(victim.exists(), "a file outside the project must survive");
}

#[test]
fn generate_writes_through_a_symlink_out_of_the_project_with_the_opt_out() {
    let f = fixture();
    symlink(&f.outside, f.project.join("gen")).unwrap();
    let config = write_config(&f.project, "", "\"queries/*.sql\"");

    let output = run("generate", &config, &["--allow-output-escape"]);

    assert!(output.status.success(), "{}", stderr(&output));
    assert!(f.outside.join("queries.ts").exists());
}

#[test]
fn fmt_refuses_a_glob_that_matches_a_file_outside_the_project() {
    let f = fixture();
    let outside_file = f.outside.join("shared.sql");
    std::fs::write(&outside_file, UNFORMATTED_SQL).unwrap();
    let config = write_config(&f.project, "", "\"../outside/*.sql\"");

    let output = run("fmt", &config, &[]);

    let err = stderr(&output);
    assert!(!output.status.success(), "{err}");
    assert!(err.contains("shared.sql"), "the error must name the file: {err}");
    assert_eq!(std::fs::read_to_string(&outside_file).unwrap(), UNFORMATTED_SQL);
}

#[test]
fn fmt_refuses_a_symlinked_query_file_that_leads_outside_the_project() {
    let f = fixture();
    let outside_file = f.outside.join("linked.sql");
    std::fs::write(&outside_file, UNFORMATTED_SQL).unwrap();
    symlink(&outside_file, f.project.join("queries/linked.sql")).unwrap();
    let config = write_config(&f.project, "", "\"queries/*.sql\"");

    let output = run("fmt", &config, &[]);

    let err = stderr(&output);
    assert!(!output.status.success(), "{err}");
    assert!(err.contains("linked.sql"), "{err}");
    assert_eq!(std::fs::read_to_string(&outside_file).unwrap(), UNFORMATTED_SQL);
}

#[test]
fn fmt_still_rewrites_files_inside_the_project() {
    let f = fixture();
    std::fs::write(f.project.join("queries/users.sql"), UNFORMATTED_SQL).unwrap();
    let config = write_config(&f.project, "", "\"queries/*.sql\"");

    let output = run("fmt", &config, &[]);

    assert!(output.status.success(), "{}", stderr(&output));
    assert_ne!(
        std::fs::read_to_string(f.project.join("queries/users.sql")).unwrap(),
        UNFORMATTED_SQL
    );
}

#[test]
fn lint_fix_refuses_a_symlinked_query_file_that_leads_outside_the_project() {
    let f = fixture();
    let unfixed = "-- @name GetUser\n-- @returns :one\nSELECT id, name\nFROM users\nwhere id = $1;\n";
    let outside_file = f.outside.join("linked.sql");
    std::fs::write(&outside_file, unfixed).unwrap();
    symlink(&outside_file, f.project.join("queries/linked.sql")).unwrap();
    let config = write_config(&f.project, "", "\"queries/*.sql\"");

    let output = run("lint", &config, &["--fix", "--exit-zero"]);

    let err = stderr(&output);
    assert!(!output.status.success(), "{err}");
    assert!(err.contains("linked.sql"), "{err}");
    assert!(err.contains("outside the project root"), "{err}");
    assert_eq!(std::fs::read_to_string(&outside_file).unwrap(), unfixed);
}
