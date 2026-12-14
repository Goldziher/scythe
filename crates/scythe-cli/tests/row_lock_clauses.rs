//! `scythe generate` accepts PostgreSQL's `FOR NO KEY UPDATE` and
//! `FOR KEY SHARE` row-locking clauses (with `OF table`, `NOWAIT` and
//! `SKIP LOCKED`) and keeps the original clause in the generated query text.
//!
//! Drives the compiled binary via `Command::new(env!("CARGO_BIN_EXE_scythe"))`.

use std::path::Path;
use std::process::Command;

use tempfile::TempDir;

const SCHEMA_SQL: &str = "CREATE TABLE users (id INT PRIMARY KEY, email TEXT NOT NULL);\n";

fn write_project(dir: &Path, query: &str) -> String {
    std::fs::write(dir.join("schema.sql"), SCHEMA_SQL).unwrap();
    std::fs::write(
        dir.join("queries.sql"),
        format!("-- @name LockUser\n-- @returns :opt\n{query}\n"),
    )
    .unwrap();
    let config = "[scythe]\nversion = \"1\"\n\n\
        [[sql]]\nname = \"main\"\nengine = \"postgresql\"\n\
        schema = [\"schema.sql\"]\nqueries = [\"queries.sql\"]\n\n\
        [[sql.gen]]\nbackend = \"typescript-pg\"\noutput = \"gen\"\n";
    let config_path = dir.join("scythe.toml");
    std::fs::write(&config_path, config).unwrap();
    config_path.to_string_lossy().into_owned()
}

fn generated_text(dir: &Path) -> String {
    std::fs::read_dir(dir.join("gen"))
        .expect("generate wrote an output directory")
        .map(|entry| std::fs::read_to_string(entry.unwrap().path()).unwrap())
        .collect()
}

#[test]
fn generate_preserves_row_lock_clauses() {
    let clauses = [
        "FOR NO KEY UPDATE",
        "FOR KEY SHARE",
        "FOR NO KEY UPDATE OF users",
        "FOR NO KEY UPDATE NOWAIT",
        "FOR KEY SHARE SKIP LOCKED",
        "FOR NO KEY UPDATE OF users SKIP LOCKED",
        "FOR UPDATE",
        "FOR SHARE NOWAIT",
    ];
    for clause in clauses {
        let dir = TempDir::new().unwrap();
        let query = format!("SELECT id FROM users WHERE id = $1 {clause};");
        let config_path = write_project(dir.path(), &query);

        let output = Command::new(env!("CARGO_BIN_EXE_scythe"))
            .args(["generate", "--config", &config_path])
            .current_dir(dir.path())
            .output()
            .expect("run scythe generate");

        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{clause}: generate failed: {stderr}");
        let generated = generated_text(dir.path());
        assert!(
            generated.contains(&format!("WHERE id = $1 {clause}")),
            "{clause}: the clause must survive into generated code:\n{generated}"
        );
    }
}
