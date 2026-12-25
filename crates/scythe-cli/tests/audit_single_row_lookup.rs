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
    sec08_lines_over(dir.path(), SCHEMA, queries)
}

fn sec08_lines_over(dir: &std::path::Path, schema: &str, queries: &str) -> Vec<String> {
    std::fs::write(dir.join("scythe.toml"), CONFIG).expect("write config");
    std::fs::write(dir.join("schema.sql"), schema).expect("write schema");
    std::fs::write(dir.join("q.sql"), queries).expect("write queries");
    let output = Command::new(env!("CARGO_BIN_EXE_scythe"))
        .args(["audit", "--format", "gcc"])
        .current_dir(dir)
        .output()
        .expect("run scythe audit");
    String::from_utf8(output.stdout)
        .expect("utf-8 report")
        .lines()
        .filter(|line| line.contains("[SC-SEC08]"))
        .filter_map(|line| line.split(':').nth(1).map(str::to_string))
        .collect()
}

// `--dialect` names an engine that does not enforce keys, over a configured
// schema and without one.
#[test]
fn an_engine_without_enforced_keys_is_reported_in_file_mode() {
    for dialect in ["redshift", "snowflake"] {
        let dir = tempfile::tempdir().expect("temp dir");
        std::fs::write(dir.path().join("schema.sql"), SCHEMA).expect("write schema");
        std::fs::write(dir.path().join("q.sql"), KEYED).expect("write queries");
        let report = |args: &[&str]| {
            let output = Command::new(env!("CARGO_BIN_EXE_scythe"))
                .args(["audit", "--format", "gcc", "--dialect", dialect])
                .args(args)
                .current_dir(dir.path())
                .output()
                .expect("run scythe audit");
            String::from_utf8(output.stdout).expect("utf-8 report")
        };

        let without_config = report(&["schema.sql", "q.sql"]);
        assert!(without_config.contains("q.sql:3:1"), "{dialect}: {without_config}");
        std::fs::write(dir.path().join("scythe.toml"), CONFIG).expect("write config");
        let configured = report(&["q.sql"]);
        assert!(configured.contains("q.sql:3:1"), "{dialect}: {configured}");
        assert!(configured.contains("[SC-SEC08]"), "{dialect}: {configured}");
    }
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

// Generation reads the keyword in any case.
#[test]
fn an_optional_keyword_in_capitals_is_read() {
    assert_eq!(sec08_lines(&OPTIONAL.replace("@optional", "@OPTIONAL")), ["4"]);
}

// The `@optional` header may be followed by a block comment.
#[test]
fn an_optional_header_above_a_block_comment_is_read() {
    let commented = OPTIONAL.replace("WITH one", "/* Explain\n   the lookup. */\nWITH one");
    assert_eq!(sec08_lines(&commented), ["6"]);
    let inline = OPTIONAL.replace("WITH one", "/* The lookup. */\nWITH one");
    assert_eq!(sec08_lines(&inline), ["5"]);
}

// Without `RECURSIVE`, a CTE body reads the table a later CTE is named after.
#[test]
fn a_later_cte_is_not_visible_in_an_earlier_one() {
    let shadowed = "-- @name Shadowed
-- @returns :many
WITH earlier AS (SELECT w.id FROM widgets w CROSS JOIN gadgets),
gadgets AS (SELECT id FROM public.gadgets WHERE id = $1)
SELECT * FROM earlier;
";
    assert_eq!(sec08_lines(shadowed), ["3"]);
    let preceding = "-- @name Preceding
-- @returns :many
WITH gadgets AS (SELECT id FROM public.gadgets WHERE id = $1),
later AS (SELECT w.id FROM widgets w CROSS JOIN gadgets)
SELECT * FROM later CROSS JOIN gadgets;
";
    assert_eq!(sec08_lines(preceding), Vec::<String>::new());
}

#[test]
fn a_partition_of_a_table_that_lost_its_key_proves_nothing() {
    for (drop, expected) in [
        ("ALTER TABLE parts DROP CONSTRAINT parts_pkey;", vec!["3"]),
        ("", vec![]),
    ] {
        let dir = tempfile::tempdir().expect("temp dir");
        let schema = format!(
            "CREATE TABLE parts (id uuid PRIMARY KEY) PARTITION BY RANGE (id);
{drop}
CREATE TABLE gadgets PARTITION OF parts DEFAULT;
CREATE TABLE widgets (id uuid PRIMARY KEY, gadget_id uuid NOT NULL);
"
        );
        assert_eq!(sec08_lines_over(dir.path(), &schema, KEYED), expected, "{drop}");
    }
}

#[test]
fn a_deferrable_key_added_with_its_column_proves_nothing() {
    for (constraint, expected) in [("PRIMARY KEY DEFERRABLE", vec!["3"]), ("PRIMARY KEY", vec![])] {
        let dir = tempfile::tempdir().expect("temp dir");
        let schema = format!(
            "CREATE TABLE gadgets (label text NOT NULL);
ALTER TABLE gadgets ADD COLUMN id uuid {constraint};
CREATE TABLE widgets (id uuid PRIMARY KEY, gadget_id uuid NOT NULL);
"
        );
        assert_eq!(sec08_lines_over(dir.path(), &schema, KEYED), expected, "{constraint}");
    }
}
