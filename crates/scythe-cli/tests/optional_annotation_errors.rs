//! An invalid `@optional` annotation is reported with the same
//! `INVALID_ANNOTATION` message by `scythe generate`, `scythe check` and
//! `scythe lint`.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use tempfile::TempDir;

const SCHEMA: &str = "CREATE TABLE users (id INT NOT NULL PRIMARY KEY, email TEXT NOT NULL);\n";

const QUERIES: &str = "-- @name FindUser\n-- @returns :one\n-- @optional nickname\n\
                       SELECT id, email FROM users WHERE email = $1;\n";

const EXPECTED_MESSAGE: &str =
    "INVALID_ANNOTATION: query \"FindUser\": @optional references unknown parameter 'nickname'";

fn project(dir: &Path) -> PathBuf {
    std::fs::write(dir.join("schema.sql"), SCHEMA).unwrap();
    std::fs::write(dir.join("queries.sql"), QUERIES).unwrap();
    let config_path = dir.join("scythe.toml");
    std::fs::write(
        &config_path,
        "[scythe]\nversion = \"1\"\n\n[[sql]]\nname = \"main\"\nengine = \"postgresql\"\nschema = [\"schema.sql\"]\n\
         queries = [\"queries.sql\"]\n\n[[sql.gen]]\nbackend = \"typescript-pg\"\noutput = \"gen\"\n",
    )
    .unwrap();
    config_path
}

fn run(command: &str, config_path: &Path) -> Output {
    Command::new(env!("CARGO_BIN_EXE_scythe"))
        .args([command, "--config", config_path.to_str().unwrap()])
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

#[test]
fn an_invalid_optional_annotation_gives_the_same_message_through_generate_check_and_lint() {
    for command in ["generate", "check", "lint"] {
        let dir = TempDir::new().unwrap();
        let config = project(dir.path());

        let output = run(command, &config);

        let text = output_text(&output);
        assert!(!output.status.success(), "{command}: {text}");
        assert!(text.contains(EXPECTED_MESSAGE), "{command}: {text}");
    }
}
