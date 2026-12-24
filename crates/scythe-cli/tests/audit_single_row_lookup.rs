//! SC-SEC08 in `scythe audit` over files of annotated queries: a primary key
//! lookup is one row unless the query it belongs to has an `@optional`
//! parameter (#433).

use std::process::Command;

const SCHEMA: &str = "CREATE TABLE gadgets (id uuid PRIMARY KEY, label text NOT NULL);
CREATE TABLE widgets (id uuid PRIMARY KEY, gadget_id uuid NOT NULL);
";

const KEYED: &str = "-- @name Keyed
-- @returns :many
WITH one AS (SELECT id FROM gadgets WHERE id = $1)
SELECT w.id FROM widgets w CROSS JOIN one;
";

const OPTIONAL: &str = "-- @name Optional
-- @optional id
-- @returns :many
WITH one AS (SELECT id FROM gadgets WHERE id = $1)
SELECT w.id FROM widgets w CROSS JOIN one;
";

const CONFIG: &str = r#"[scythe]
version = "1"

[[sql]]
name = "main"
engine = "postgresql"
schema = ["schema.sql"]
queries = ["q.sql"]
output = "out"
"#;

// The 1-based lines of the SC-SEC08 findings in `queries`.
fn sec08_lines(queries: &str) -> Vec<String> {
    let dir = tempfile::tempdir().expect("temp dir");
    std::fs::write(dir.path().join("scythe.toml"), CONFIG).expect("write config");
    std::fs::write(dir.path().join("schema.sql"), SCHEMA).expect("write schema");
    std::fs::write(dir.path().join("q.sql"), queries).expect("write queries");
    let output = Command::new(env!("CARGO_BIN_EXE_scythe"))
        .args(["audit", "--format", "gcc"])
        .current_dir(dir.path())
        .output()
        .expect("run scythe audit");
    String::from_utf8(output.stdout)
        .expect("utf-8 report")
        .lines()
        .filter(|line| line.contains("[SC-SEC08]"))
        .filter_map(|line| line.split(':').nth(1).map(str::to_string))
        .collect()
}

#[test]
fn a_primary_key_lookup_is_not_reported() {
    assert_eq!(sec08_lines(KEYED), Vec::<String>::new());
}

#[test]
fn an_optional_parameter_is_reported_on_its_own_query_only() {
    assert_eq!(sec08_lines(OPTIONAL), ["4"]);
    assert_eq!(sec08_lines(&format!("{KEYED}\n{OPTIONAL}")), ["9"]);
    assert_eq!(sec08_lines(&format!("{OPTIONAL}\n{KEYED}")), ["4"]);
}
