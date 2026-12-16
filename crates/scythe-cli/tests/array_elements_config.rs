//! `[scythe] array_elements = "nullable" | "non_null"` decides whether array
//! parameters take NULL elements, for `scythe generate`, `scythe check` and `scythe lint`.

use std::path::Path;
use std::process::{Command, Output};

use tempfile::TempDir;

const SCHEMA: &str = "CREATE TABLE users (id INT NOT NULL PRIMARY KEY, email TEXT NOT NULL);\n";

const QUERIES: &str = "-- @name FindUsers\n-- @returns :many\nSELECT id FROM users WHERE id = ANY($1::int[]);\n\n\
                       -- @name FindPinned\n-- @returns :many\n-- @nullable_elements $1\n\
                       SELECT id FROM users WHERE id = ANY($1::int[]);\n";

fn project(dir: &Path, scythe_table_extra: &str) {
    std::fs::write(dir.join("schema.sql"), SCHEMA).unwrap();
    std::fs::write(dir.join("queries.sql"), QUERIES).unwrap();
    std::fs::write(
        dir.join("scythe.toml"),
        format!(
            "[scythe]\nversion = \"1\"\n{scythe_table_extra}\n[[sql]]\nname = \"main\"\nengine = \"postgresql\"\n\
             schema = [\"schema.sql\"]\nqueries = [\"queries.sql\"]\n\n\
             [[sql.gen]]\nbackend = \"typescript-pg\"\noutput = \"gen\"\n"
        ),
    )
    .unwrap();
}

fn scythe(args: &[&str], dir: &Path) -> Output {
    Command::new(env!("CARGO_BIN_EXE_scythe"))
        .args(args)
        .args(["--config", "scythe.toml"])
        .current_dir(dir)
        .output()
        .expect("run scythe")
}

/// The text of `function <name>(` up to its return type.
fn signature<'a>(code: &'a str, name: &str) -> &'a str {
    let start = code
        .find(&format!("function {name}("))
        .unwrap_or_else(|| panic!("no {name} in\n{code}"));
    let rest = &code[start..];
    &rest[..rest.find("Promise").unwrap_or(rest.len())]
}

fn generated_code(dir: &Path) -> String {
    let entries = std::fs::read_dir(dir.join("gen")).expect("generated output");
    let mut text = String::new();
    for entry in entries {
        text.push_str(&std::fs::read_to_string(entry.unwrap().path()).unwrap_or_default());
    }
    text
}

#[test]
fn array_parameters_are_non_null_by_default_and_nullable_under_the_config() {
    let cases = [
        ("", "ReadonlyArray<number>", "ReadonlyArray<number | null>"),
        (
            "array_elements = \"nullable\"\n",
            "ReadonlyArray<number | null>",
            "ReadonlyArray<number | null>",
        ),
        (
            "array_elements = \"non_null\"\n",
            "ReadonlyArray<number>",
            "ReadonlyArray<number | null>",
        ),
    ];
    for (extra, find_users_type, pinned_type) in cases {
        let dir = TempDir::new().unwrap();
        project(dir.path(), extra);

        let output = scythe(&["generate"], dir.path());

        assert!(
            output.status.success(),
            "{extra}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let code = generated_code(dir.path());
        assert!(
            signature(&code, "findUsers").contains(find_users_type),
            "{extra}: {code}"
        );
        assert!(signature(&code, "findPinned").contains(pinned_type), "{extra}: {code}");
    }
}

#[test]
fn an_unknown_array_elements_value_fails_every_command_that_reads_the_config() {
    let commands: [(&str, &[&str]); 4] = [
        ("generate", &["generate"]),
        ("check", &["check"]),
        ("lint", &["lint"]),
        ("lint with files", &["lint", "queries.sql"]),
    ];
    for (label, args) in commands {
        let dir = TempDir::new().unwrap();
        project(dir.path(), "array_elements = \"sometimes\"\n");

        let output = scythe(args, dir.path());

        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(1), "{label}: {stderr}");
        assert!(
            stderr.contains("unknown array_elements 'sometimes' (expected nullable | non_null)"),
            "{label}: {stderr}"
        );
    }
}

#[test]
fn lint_accepts_every_valid_array_elements_value() {
    for extra in ["", "array_elements = \"nullable\"\n", "array_elements = \"non_null\"\n"] {
        let dir = TempDir::new().unwrap();
        project(dir.path(), extra);

        let output = scythe(&["lint"], dir.path());

        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(!stderr.contains("array_elements"), "{extra}: {stderr}");
    }
}
