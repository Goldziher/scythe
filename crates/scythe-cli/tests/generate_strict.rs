//! `scythe generate` must never write code whose signature omits a placeholder
//! the SQL still contains, and `--strict` / `[scythe] strict = true` must run
//! the `check` query rules before anything is written (#310, #330).
//!
//! Every test drives the compiled binary via
//! `Command::new(env!("CARGO_BIN_EXE_scythe"))`.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use tempfile::TempDir;

const SCHEMA_SQL: &str = "CREATE TABLE users (\n  id INT NOT NULL PRIMARY KEY,\n  email TEXT NOT NULL,\n  name TEXT,\n  created_by TEXT\n);\n";

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

/// One `[[sql]]` block reading `<name>.sql` and writing `gen_<name>/queries.ts`.
fn sql_block(name: &str) -> String {
    format!(
        "[[sql]]\nname = \"{name}\"\nengine = \"postgresql\"\n\
         schema = [\"schema.sql\"]\nqueries = [\"{name}.sql\"]\n\n\
         [[sql.gen]]\nbackend = \"typescript-pg\"\noutput = \"gen_{name}\"\n\n"
    )
}

/// Write a project (schema, one queries file per block, config) and return the
/// config path. `blocks` is `(block name, queries)`; `trailer` is appended to
/// the config (a `[lint]` table, for instance).
fn project_with_blocks(dir: &Path, blocks: &[(&str, &str)], scythe_table_extra: &str, trailer: &str) -> PathBuf {
    std::fs::write(dir.join("schema.sql"), SCHEMA_SQL).unwrap();
    let mut config = format!("[scythe]\nversion = \"1\"\n{scythe_table_extra}\n");
    for (name, queries) in blocks {
        std::fs::write(dir.join(format!("{name}.sql")), queries).unwrap();
        config.push_str(&sql_block(name));
    }
    config.push_str(trailer);
    let config_path = dir.join("scythe.toml");
    std::fs::write(&config_path, config).unwrap();
    config_path
}

/// A single-block project whose output lands in `gen_main/queries.ts`.
fn project(dir: &Path, queries: &str, scythe_table_extra: &str) -> PathBuf {
    project_with_blocks(dir, &[("main", queries)], scythe_table_extra, "")
}

fn generate(config_path: &Path, extra_args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_scythe"))
        .args(["generate", "--config", config_path.to_str().unwrap()])
        .args(extra_args)
        .output()
        .expect("run scythe generate")
}

fn generated_source(dir: &Path) -> String {
    std::fs::read_to_string(dir.join("gen_main").join("queries.ts")).expect("generated typescript output")
}

/// The parameters of `function_name` after its first (the database handle),
/// read from the generated declaration.
fn parameters_of(source: &str, function_name: &str) -> Vec<String> {
    let header = format!("export async function {function_name}(");
    let start = source
        .find(&header)
        .unwrap_or_else(|| panic!("no `{function_name}` in:\n{source}"))
        + header.len();
    let list = &source[start..start + source[start..].find(')').expect("closing parenthesis")];
    // One parameter per line; the first is the client handle, whose type holds a comma itself.
    list.lines()
        .map(|line| line.trim().trim_end_matches(','))
        .filter(|parameter| !parameter.is_empty())
        .skip(1)
        .map(str::to_string)
        .collect()
}

/// A placeholder no analysis walk binds fails `generate` with the query and the
/// placeholder named, and writes nothing -- with no flag.
///
/// The query relies on `SET col = (SELECT $1::text)` being a shape the analyzer
/// does not bind today; no construct is unbindable by design, so if a future
/// walk binds it, switch to another unwalked shape. The check itself is covered
/// independently of any walk in the analyzer's `placeholders` unit tests.
#[test]
fn unbound_placeholder_fails_generate_without_any_flag() {
    let dir = TempDir::new().unwrap();
    let config_path = project(
        dir.path(),
        "-- @name Rename\n-- @returns :exec\nUPDATE users SET name = (SELECT $1::text) WHERE id = $2;\n",
        "",
    );

    let output = generate(&config_path, &[]);

    let err = stderr(&output);
    assert_eq!(
        output.status.code(),
        Some(1),
        "an analysis failure is operational; stderr: {err}"
    );
    assert!(err.contains("UNBOUND_PLACEHOLDER"), "{err}");
    assert!(err.contains("Rename"), "the error must name the query: {err}");
    assert!(err.contains("$1"), "the error must name the placeholder: {err}");
    assert!(
        !dir.path().join("gen_main").exists(),
        "nothing may be written on failure"
    );
}

/// Every position that used to drop its placeholder now generates a signature
/// that carries it.
#[test]
fn previously_dropped_positions_generate_complete_signatures() {
    let dir = TempDir::new().unwrap();
    let queries = "\
-- @name CountMine
-- @returns :one
SELECT count(*) FILTER (WHERE created_by = $1)::int AS mine FROM users;

-- @name ByName
-- @returns :many
SELECT id FROM users WHERE name IS NOT DISTINCT FROM $1;

-- @name Soon
-- @returns :one
SELECT now() + make_interval(days => $1) AS t;

-- @name Sorted
-- @returns :many
SELECT id FROM users ORDER BY CASE WHEN $1::text = 'email' THEN email END;

-- @name Flagged
-- @returns :many
SELECT id FROM users WHERE $1::boolean IS NOT TRUE;
";
    let config_path = project(dir.path(), queries, "");

    let output = generate(&config_path, &[]);

    assert!(
        output.status.success(),
        "generate must succeed; stderr: {}",
        stderr(&output)
    );
    let source = generated_source(dir.path());
    let expected: &[(&str, &[&str])] = &[
        ("countMine", &["created_by: string"]),
        ("byName", &["name: string | null"]),
        ("soon", &["days: number"]),
        ("sorted", &["p1: string"]),
        ("flagged", &["p1: boolean"]),
    ];
    for (function_name, parameters) in expected {
        assert_eq!(
            parameters_of(&source, function_name),
            *parameters,
            "`{function_name}` must carry exactly its placeholders:\n{source}"
        );
    }
}

/// A parameter whose type cannot be inferred fails with an actionable error
/// naming the query and the placeholder, not `INTERNAL_ERROR`.
#[test]
fn untypeable_placeholder_reports_the_cast_to_add() {
    let dir = TempDir::new().unwrap();
    let config_path = project(
        dir.path(),
        "-- @name Pair\n-- @returns :many\nSELECT id FROM users WHERE $1 = $2;\n",
        "",
    );

    let output = generate(&config_path, &[]);

    let err = stderr(&output);
    assert_eq!(
        output.status.code(),
        Some(1),
        "an analysis failure is operational; stderr: {err}"
    );
    assert!(err.contains("query \"Pair\""), "{err}");
    assert!(err.contains("$1::text"), "the error must suggest a cast: {err}");
    assert!(!err.contains("INTERNAL_ERROR"), "{err}");
}

const UNSAFE_UPDATE: &str = "-- @name RenameAll\n-- @returns :exec\nUPDATE users SET name = $1;\n";

/// Without `--strict`, an `UPDATE` with no `WHERE` (an error-severity check
/// rule) still generates, exactly as before.
#[test]
fn generate_without_strict_ignores_check_rule_errors() {
    let dir = TempDir::new().unwrap();
    let config_path = project(dir.path(), UNSAFE_UPDATE, "");

    let output = generate(&config_path, &[]);

    assert!(output.status.success(), "stderr: {}", stderr(&output));
    assert!(dir.path().join("gen_main").join("queries.ts").exists());
}

/// `--strict` runs the check rules first, fails on an error-severity finding
/// and writes nothing.
#[test]
fn strict_flag_fails_on_check_rule_errors_before_writing() {
    let dir = TempDir::new().unwrap();
    let config_path = project(dir.path(), UNSAFE_UPDATE, "");

    let output = generate(&config_path, &["--strict"]);

    let err = stderr(&output);
    assert_eq!(
        output.status.code(),
        Some(2),
        "strict findings exit 2 like `check`; stderr: {err}"
    );
    assert!(err.contains("--strict"), "{err}");
    assert!(
        err.contains("query:RenameAll"),
        "the finding must name the query: {err}"
    );
    assert!(err.contains("SC-S01"), "the finding must name the rule: {err}");
    assert!(
        !dir.path().join("gen_main").exists(),
        "nothing may be written on failure"
    );
}

/// `[scythe] strict = true` is the config spelling of `--strict`.
#[test]
fn strict_config_key_fails_on_check_rule_errors_before_writing() {
    let dir = TempDir::new().unwrap();
    let config_path = project(dir.path(), UNSAFE_UPDATE, "strict = true\n");

    let output = generate(&config_path, &[]);

    let err = stderr(&output);
    assert_eq!(output.status.code(), Some(2), "stderr: {err}");
    assert!(err.contains("SC-S01"), "{err}");
    assert!(
        !dir.path().join("gen_main").exists(),
        "nothing may be written on failure"
    );
}

/// A clean project generates under `--strict`.
#[test]
fn strict_passes_a_clean_project() {
    let dir = TempDir::new().unwrap();
    let config_path = project(
        dir.path(),
        "-- @name GetUser\n-- @returns :one\nSELECT id, email FROM users WHERE id = $1;\n",
        "strict = true\n",
    );

    let output = generate(&config_path, &["--strict"]);

    assert!(output.status.success(), "stderr: {}", stderr(&output));
    assert!(dir.path().join("gen_main").join("queries.ts").exists());
}

const UNSAFE_DELETE: &str = "-- @name WipeAll\n-- @returns :exec\nDELETE FROM users;\n";
const SAFE_SELECT: &str = "-- @name GetUser\n-- @returns :one\nSELECT id, email FROM users WHERE id = $1;\n";

/// `--strict` checks every block before writing any: an unsafe second block
/// leaves the safe first block unwritten too.
#[test]
fn strict_failure_in_a_later_block_writes_nothing_for_any_block() {
    let dir = TempDir::new().unwrap();
    let config_path = project_with_blocks(dir.path(), &[("first", SAFE_SELECT), ("second", UNSAFE_UPDATE)], "", "");

    let output = generate(&config_path, &["--strict"]);

    let err = stderr(&output);
    assert_eq!(output.status.code(), Some(2), "stderr: {err}");
    assert!(err.contains("query:RenameAll"), "{err}");
    assert!(
        !dir.path().join("gen_first").exists(),
        "the safe block must not be written"
    );
    assert!(
        !dir.path().join("gen_second").exists(),
        "nothing may be written on failure"
    );
}

/// The findings of every block are reported together, not just the first
/// block's.
#[test]
fn strict_reports_the_findings_of_every_block() {
    let dir = TempDir::new().unwrap();
    let config_path = project_with_blocks(
        dir.path(),
        &[("first", UNSAFE_UPDATE), ("second", UNSAFE_DELETE)],
        "",
        "",
    );

    let output = generate(&config_path, &["--strict"]);

    let err = stderr(&output);
    assert_eq!(output.status.code(), Some(2), "stderr: {err}");
    assert!(err.contains("[first] query:RenameAll"), "{err}");
    assert!(err.contains("[second] query:WipeAll"), "{err}");
    assert!(err.contains("2 error-severity finding(s)"), "{err}");
}

/// `[lint.rules]` decides what counts under `--strict`: a downgraded or
/// disabled rule no longer fails the run.
#[test]
fn strict_follows_rule_severity_overrides() {
    for severity in ["warn", "off"] {
        let dir = TempDir::new().unwrap();
        let config_path = project_with_blocks(
            dir.path(),
            &[("main", UNSAFE_UPDATE)],
            "",
            &format!("[lint.rules]\n\"SC-S01\" = \"{severity}\"\n"),
        );

        let output = generate(&config_path, &["--strict"]);

        assert!(
            output.status.success(),
            "SC-S01 = {severity} must not fail --strict; stderr: {}",
            stderr(&output)
        );
        assert!(dir.path().join("gen_main").join("queries.ts").exists());
    }
}

/// A severity raised to `error` makes a default-warning rule fail `--strict`.
#[test]
fn strict_fails_on_a_rule_raised_to_error() {
    let dir = TempDir::new().unwrap();
    let config_path = project_with_blocks(
        dir.path(),
        &[("main", "-- @name ListAll\n-- @returns :many\nSELECT * FROM users;\n")],
        "",
        "[lint.rules]\n\"SC-S03\" = \"error\"\n",
    );

    let output = generate(&config_path, &["--strict"]);

    assert_eq!(output.status.code(), Some(2), "stderr: {}", stderr(&output));
}

/// Placeholder-looking text in a string literal or a comment is not a
/// placeholder, so `--strict` does not flag SC-S07 for it.
#[test]
fn strict_ignores_placeholder_text_in_literals_and_comments() {
    let dir = TempDir::new().unwrap();
    let config_path = project(
        dir.path(),
        "-- @name Discounted\n-- @returns :many\n\
         SELECT id FROM users WHERE name = '$1 off' AND id = $1\n-- costs $5\n;\n",
        "",
    );

    let output = generate(&config_path, &["--strict"]);

    assert!(output.status.success(), "stderr: {}", stderr(&output));
}

/// A later block that fails analysis is an operational error (exit 1), but the
/// findings collected from the earlier blocks are still reported and nothing is
/// written.
#[test]
fn strict_reports_earlier_findings_when_a_later_block_fails_analysis() {
    let dir = TempDir::new().unwrap();
    let config_path = project_with_blocks(
        dir.path(),
        &[
            ("first", UNSAFE_UPDATE),
            (
                "second",
                "-- @name Missing\n-- @returns :many\nSELECT id FROM no_such_table;\n",
            ),
        ],
        "",
        "",
    );

    let output = generate(&config_path, &["--strict"]);

    let err = stderr(&output);
    assert_eq!(
        output.status.code(),
        Some(1),
        "an analysis failure stays operational; stderr: {err}"
    );
    assert!(err.contains("[first] query:RenameAll"), "{err}");
    assert!(err.contains("SC-S01"), "{err}");
    assert!(
        err.contains("no_such_table"),
        "the analysis error must still be reported: {err}"
    );
    assert!(
        !dir.path().join("gen_first").exists() && !dir.path().join("gen_second").exists(),
        "nothing may be written on failure"
    );
}

/// The cross-query duplicate-`@name` rule (SC-C03) is part of the `--strict`
/// gate, like the per-query rules.
#[test]
fn strict_fails_on_duplicate_query_names_before_writing() {
    let dir = TempDir::new().unwrap();
    let queries = format!("{SAFE_SELECT}\n{SAFE_SELECT}");
    let config_path = project(dir.path(), &queries, "");

    let output = generate(&config_path, &["--strict"]);

    let err = stderr(&output);
    assert_eq!(output.status.code(), Some(2), "stderr: {err}");
    assert!(err.contains("[main] query:GetUser [SC-C03]"), "{err}");
    assert!(
        !dir.path().join("gen_main").exists(),
        "nothing may be written on failure"
    );
}

/// A downgraded or disabled SC-C03 no longer gates `--strict`, the same as a
/// per-query rule.
#[test]
fn strict_does_not_gate_on_duplicate_query_names_downgraded_or_disabled() {
    for severity in ["warn", "off"] {
        let dir = TempDir::new().unwrap();
        let queries = format!("{SAFE_SELECT}\n{SAFE_SELECT}");
        let config_path = project_with_blocks(
            dir.path(),
            &[("main", &queries)],
            "",
            &format!("[lint.rules]\n\"SC-C03\" = \"{severity}\"\n"),
        );

        let output = generate(&config_path, &["--strict"]);

        assert!(
            output.status.success(),
            "SC-C03 = {severity} must not fail --strict; stderr: {}",
            stderr(&output)
        );
    }
}
