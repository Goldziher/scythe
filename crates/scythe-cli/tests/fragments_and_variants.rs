//! `-- @fragment` / `-- @include` (#327) and `-- @variants` (#328) through the
//! compiled binary: expansion before analysis, the `fragments` config key,
//! errors that point into the original file, and the backends that render (or
//! reject) a variant query.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use tempfile::TempDir;

const SCHEMA_SQL: &str = "\
CREATE TABLE users (id INT NOT NULL PRIMARY KEY, email TEXT NOT NULL, name TEXT);\n\
CREATE TABLE posts (\n  id INT NOT NULL PRIMARY KEY,\n  tenant_id INT NOT NULL,\n  title TEXT NOT NULL,\n  \
deleted_at TIMESTAMPTZ,\n  created_at TIMESTAMPTZ NOT NULL\n);\n";

const VISIBLE_TO: &str = "\
-- @fragment visible_to(@tenant)\n\
tenant_id = @tenant AND deleted_at IS NULL\n\
-- @end\n";

const LIST_POSTS: &str = "\
-- @name ListPosts\n\
-- @returns :many\n\
SELECT id, title FROM posts\n\
WHERE\n\
-- @include visible_to\n\
AND created_at > $1;\n";

const LIST_USERS: &str = "\
-- @name ListUsers\n\
-- @returns :many\n\
-- @variants order = id | email | name\n\
-- @variants dir = asc | desc\n\
SELECT id, email FROM users ORDER BY {{order}} {{dir}} LIMIT $1;\n";

fn output_text(output: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

/// Write `schema.sql`, every `(file name, content)` of `files` and a one-block
/// config whose `queries` and `fragments` globs list the given file names, and
/// return the config path. Output goes to `gen/`.
fn project(dir: &Path, backend: &str, queries: &[&str], fragments: &[&str], files: &[(&str, &str)]) -> PathBuf {
    std::fs::write(dir.join("schema.sql"), SCHEMA_SQL).unwrap();
    for (name, content) in files {
        std::fs::write(dir.join(name), content).unwrap();
    }
    let list = |names: &[&str]| {
        names
            .iter()
            .map(|name| format!("\"{name}\""))
            .collect::<Vec<_>>()
            .join(", ")
    };
    let fragments_line = if fragments.is_empty() {
        String::new()
    } else {
        format!("fragments = [{}]\n", list(fragments))
    };
    let config = format!(
        "[scythe]\nversion = \"1\"\n\n[[sql]]\nname = \"main\"\nengine = \"postgresql\"\nschema = [\"schema.sql\"]\n\
         queries = [{}]\n{fragments_line}\n[[sql.gen]]\nbackend = \"{backend}\"\noutput = \"gen\"\n",
        list(queries)
    );
    let config_path = dir.join("scythe.toml");
    std::fs::write(&config_path, config).unwrap();
    config_path
}

fn scythe(command: &str, config_path: &Path) -> Output {
    Command::new(env!("CARGO_BIN_EXE_scythe"))
        .args([command, "--config", config_path.to_str().unwrap()])
        .output()
        .expect("run scythe")
}

fn generated(dir: &Path, file: &str) -> String {
    std::fs::read_to_string(dir.join("gen").join(file)).expect("generated output")
}

/// Run `scythe <args...> --config <config>`.
fn scythe_args(args: &[&str], config_path: &Path) -> Output {
    Command::new(env!("CARGO_BIN_EXE_scythe"))
        .args(args)
        .args(["--config", config_path.to_str().unwrap()])
        .output()
        .expect("run scythe")
}

/// Run `scythe lint --format json --config <config> <files...>`.
fn lint_json(config_path: &Path, files: &[&Path]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_scythe"))
        .args(["lint", "--format", "json", "--config", config_path.to_str().unwrap()])
        .args(files)
        .output()
        .expect("run scythe lint")
}

/// The findings of the JSON report on stdout.
fn json_findings(output: &Output) -> Vec<serde_json::Value> {
    let stdout = String::from_utf8_lossy(&output.stdout);
    let report: serde_json::Value = serde_json::from_str(&stdout).unwrap_or_else(|e| panic!("{e}: {stdout}"));
    report.as_array().expect("a JSON array").clone()
}

/// The messages of the findings of rule `rule_id`, in report order.
fn messages_of(findings: &[serde_json::Value], rule_id: &str) -> Vec<String> {
    findings
        .iter()
        .filter(|finding| finding["rule_id"] == rule_id)
        .map(|finding| finding["message"].as_str().unwrap().to_string())
        .collect()
}

/// Append `text` to the config (a `[lint.rules]` table, for instance).
fn append_to_config(config_path: &Path, text: &str) {
    let mut config = std::fs::read_to_string(config_path).unwrap();
    config.push_str(text);
    std::fs::write(config_path, config).unwrap();
}

const ORDERED_POSTS: &str = "\
-- @name ListPostsOrdered\n\
-- @returns :many\n\
-- @variants order = created_at | title\n\
SELECT id, title FROM posts\n\
WHERE\n\
-- @include visible_to\n\
ORDER BY {{order}};\n";

/// One option adds an `ORDER BY` without a `LIMIT` (`SC-P01`), the other does not.
const ORDER_ON_ONE_OPTION: &str = "\
-- @name ListEmails\n\
-- @returns :many\n\
-- @variants tail = GROUP BY id | ORDER BY email\n\
SELECT id FROM users {{tail}};\n";

const ORDER_ON_EVERY_OPTION: &str = "\
-- @name ListEmails\n\
-- @returns :many\n\
-- @variants dir = ASC | DESC\n\
SELECT id FROM users ORDER BY email {{dir}};\n";

const ORDER_WITHOUT_LIMIT: &str = "ORDER BY without LIMIT \u{2014} consider adding LIMIT";

#[test]
fn an_include_expands_into_the_generated_sql_and_names_the_parameter() {
    let dir = TempDir::new().unwrap();
    let queries = format!("{VISIBLE_TO}\n{LIST_POSTS}");
    let config = project(
        dir.path(),
        "typescript-pg",
        &["queries.sql"],
        &[],
        &[("queries.sql", &queries)],
    );

    let output = scythe("generate", &config);

    assert!(output.status.success(), "{}", output_text(&output));
    let code = generated(dir.path(), "queries.ts");
    assert!(
        code.contains("tenant_id = $2 AND deleted_at IS NULL"),
        "fragment text, numbered after the query's own $1:\n{code}"
    );
    assert!(code.contains("created_at > $1"), "{code}");
    assert!(
        code.contains("tenant: number"),
        "the generated argument carries the fragment parameter's name:\n{code}"
    );
}

#[test]
fn fragments_from_the_fragments_key_are_visible_to_every_query_file() {
    let dir = TempDir::new().unwrap();
    let config = project(
        dir.path(),
        "typescript-pg",
        &["queries.sql"],
        &["fragments.sql"],
        &[("fragments.sql", VISIBLE_TO), ("queries.sql", LIST_POSTS)],
    );

    let output = scythe("generate", &config);

    assert!(output.status.success(), "{}", output_text(&output));
    assert!(generated(dir.path(), "queries.ts").contains("tenant_id = $2 AND deleted_at IS NULL"));
}

#[test]
fn a_fragment_with_no_include_changes_nothing() {
    let dir = TempDir::new().unwrap();
    let plain = "-- @name CountUsers\n-- @returns :one\nSELECT count(*)::int AS total FROM users;\n";
    let with_fragment = format!("{VISIBLE_TO}\n{plain}");
    let first = project(
        dir.path(),
        "typescript-pg",
        &["queries.sql"],
        &[],
        &[("queries.sql", plain)],
    );
    assert!(scythe("generate", &first).status.success());
    let baseline = generated(dir.path(), "queries.ts");

    std::fs::write(dir.path().join("queries.sql"), with_fragment).unwrap();
    assert!(scythe("generate", &first).status.success());

    assert_eq!(generated(dir.path(), "queries.ts"), baseline);
}

#[test]
fn an_unknown_fragment_fails_with_the_file_and_line_of_the_include() {
    let dir = TempDir::new().unwrap();
    let queries = LIST_POSTS.replace("visible_to", "visible_too");
    let config = project(
        dir.path(),
        "typescript-pg",
        &["queries.sql"],
        &["fragments.sql"],
        &[("fragments.sql", VISIBLE_TO), ("queries.sql", &queries)],
    );

    let output = scythe("generate", &config);

    let text = output_text(&output);
    assert_eq!(output.status.code(), Some(1), "{text}");
    assert!(
        text.contains("queries.sql:5: unknown fragment \"visible_too\" (defined fragments: visible_to)"),
        "{text}"
    );
    assert!(!dir.path().join("gen").exists(), "nothing may be written on failure");
}

#[test]
fn a_fragment_cycle_fails_even_when_no_query_includes_it() {
    let dir = TempDir::new().unwrap();
    let fragments = "-- @fragment a\n-- @include b\n-- @end\n-- @fragment b\n-- @include a\n-- @end\n";
    let queries = "-- @name One\n-- @returns :one\nSELECT 1 AS one;\n";
    let config = project(
        dir.path(),
        "typescript-pg",
        &["queries.sql"],
        &["fragments.sql"],
        &[("fragments.sql", fragments), ("queries.sql", queries)],
    );

    let output = scythe("generate", &config);

    let text = output_text(&output);
    assert_eq!(output.status.code(), Some(1), "{text}");
    assert!(
        text.contains("fragments.sql:5: fragment include cycle: a -> b -> a"),
        "{text}"
    );
}

#[test]
fn a_duplicate_fragment_name_names_both_definitions() {
    let dir = TempDir::new().unwrap();
    let queries = format!("{VISIBLE_TO}\n{VISIBLE_TO}\n{LIST_POSTS}");
    let config = project(
        dir.path(),
        "typescript-pg",
        &["queries.sql"],
        &[],
        &[("queries.sql", &queries)],
    );

    let output = scythe("generate", &config);

    let text = output_text(&output);
    assert_eq!(output.status.code(), Some(1), "{text}");
    let queries_path = dir.path().join("queries.sql");
    let queries_path = queries_path.display();
    assert!(
        text.contains(&format!(
            "{queries_path}:5: fragment \"visible_to\" is already defined at {queries_path}:1"
        )),
        "{text}"
    );
}

#[test]
fn a_fragment_with_parameters_is_rejected_on_a_mysql_engine() {
    let dir = TempDir::new().unwrap();
    std::fs::write(
        dir.path().join("schema.sql"),
        "CREATE TABLE posts (id INT NOT NULL PRIMARY KEY, tenant_id INT NOT NULL);\n",
    )
    .unwrap();
    let queries = format!(
        "{VISIBLE_TO}\n-- @name ListPosts\n-- @returns :many\nSELECT id FROM posts WHERE\n-- @include visible_to\n;\n"
    );
    std::fs::write(dir.path().join("queries.sql"), queries).unwrap();
    std::fs::write(
        dir.path().join("scythe.toml"),
        "[scythe]\nversion = \"1\"\n\n[[sql]]\nname = \"main\"\nengine = \"mysql\"\nschema = [\"schema.sql\"]\n\
         queries = [\"queries.sql\"]\n\n[[sql.gen]]\nbackend = \"typescript-mysql2\"\noutput = \"gen\"\n",
    )
    .unwrap();

    let output = scythe("generate", &dir.path().join("scythe.toml"));

    let text = output_text(&output);
    assert_eq!(output.status.code(), Some(1), "{text}");
    assert!(
        text.contains("queries.sql:8: fragment \"visible_to\" takes parameters (tenant)"),
        "{text}"
    );
}

#[test]
fn check_reports_a_bad_include_as_a_finding_and_keeps_checking_the_rest() {
    let dir = TempDir::new().unwrap();
    let broken = "-- @name Broken\n-- @returns :many\nSELECT id FROM posts WHERE\n-- @include missing\n;\n";
    let queries = format!("{VISIBLE_TO}\n{broken}\n{LIST_POSTS}");
    let config = project(
        dir.path(),
        "typescript-pg",
        &["queries.sql"],
        &[],
        &[("queries.sql", &queries)],
    );

    let output = scythe_args(&["check", "--format", "json"], &config);

    assert!(!output.status.success(), "{}", output_text(&output));
    let findings = json_findings(&output);
    let queries_path = dir.path().join("queries.sql").display().to_string();
    assert_eq!(
        messages_of(&findings, "SC-PARSE01"),
        vec![format!(
            "{queries_path}:8: unknown fragment \"missing\" (defined fragments: visible_to)"
        )],
        "one location prefix, and the query after the broken one is still checked"
    );
}

#[test]
fn check_with_a_downgraded_definition_error_skips_the_block_without_a_clean_message() {
    let dir = TempDir::new().unwrap();
    let queries = format!("{VISIBLE_TO}\n{VISIBLE_TO}\n{LIST_POSTS}");
    let config = project(
        dir.path(),
        "typescript-pg",
        &["queries.sql"],
        &[],
        &[("queries.sql", &queries)],
    );
    append_to_config(&config, "\n[lint.rules]\n\"SC-PARSE01\" = \"warn\"\n");

    let output = scythe_args(&["check", "--format", "json"], &config);

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{}", output_text(&output));
    assert!(
        stderr.contains("[main] skipped: fragment definition error."),
        "{stderr}"
    );
    assert!(!stderr.contains("All queries valid."), "{stderr}");
    assert!(!stderr.contains("Checking 0 queries"), "{stderr}");
    assert_eq!(messages_of(&json_findings(&output), "SC-PARSE01").len(), 1);
}

#[test]
fn variants_generate_one_function_that_selects_among_fixed_sql() {
    let dir = TempDir::new().unwrap();
    let config = project(
        dir.path(),
        "typescript-pg",
        &["queries.sql"],
        &[],
        &[("queries.sql", LIST_USERS)],
    );

    let output = scythe("generate", &config);

    assert!(output.status.success(), "{}", output_text(&output));
    let code = generated(dir.path(), "queries.ts");
    assert!(
        code.contains(
            "function LIST_USERS_ORDER(key: \"id\" | \"email\" | \"name\"): string {\n\tswitch (key) {\n\t\tcase \"id\":\n\t\t\treturn \"id\";\n\t\tcase \"email\":\n\t\t\treturn \"email\";\n\t\tcase \"name\":\n\t\t\treturn \"name\";\n\t\tdefault:\n\t\t\tthrow new Error(\"scythe: invalid order value\");\n\t}\n}\n"
        ),
        "{code}"
    );
    assert!(
        code.contains(
            "function LIST_USERS_DIR(key: \"asc\" | \"desc\"): string {\n\tswitch (key) {\n\t\tcase \"asc\":\n\t\t\treturn \"asc\";\n\t\tcase \"desc\":\n\t\t\treturn \"desc\";\n\t\tdefault:\n\t\t\tthrow new Error(\"scythe: invalid dir value\");\n\t}\n}\n"
        ),
        "{code}"
    );
    assert!(code.contains("order: \"id\" | \"email\" | \"name\""), "{code}");
    assert!(code.contains("dir: \"asc\" | \"desc\""), "{code}");
    assert!(
        code.contains("ORDER BY ${LIST_USERS_ORDER(order)} ${LIST_USERS_DIR(dir)} LIMIT $1"),
        "{code}"
    );
}

#[test]
fn variants_in_javascript_mode_emit_untyped_selectors() {
    let dir = TempDir::new().unwrap();
    let config = project(
        dir.path(),
        "javascript-pg",
        &["queries.sql"],
        &[],
        &[("queries.sql", LIST_USERS)],
    );

    let output = scythe("generate", &config);

    assert!(output.status.success(), "{}", output_text(&output));
    let code = generated(dir.path(), "queries.js");
    assert!(
        code.contains("function LIST_USERS_DIR(key) {\n\tswitch (key) {"),
        "{code}"
    );
    assert!(
        code.contains("throw new Error(\"scythe: invalid order value\");"),
        "{code}"
    );
    assert!(code.contains("${LIST_USERS_ORDER(order)}"), "{code}");
}

#[test]
fn a_backend_without_variant_support_rejects_the_query_naming_it() {
    let dir = TempDir::new().unwrap();
    let config = project(
        dir.path(),
        "rust-sqlx",
        &["queries.sql"],
        &[],
        &[("queries.sql", LIST_USERS)],
    );

    let output = scythe("generate", &config);

    let text = output_text(&output);
    assert_eq!(output.status.code(), Some(1), "{text}");
    assert!(
        text.contains("query \"ListUsers\": @variants is not supported by backend 'rust-sqlx'"),
        "{text}"
    );
    assert!(!dir.path().join("gen").exists(), "nothing may be written on failure");
}

#[test]
fn variants_whose_combinations_return_different_columns_fail() {
    let dir = TempDir::new().unwrap();
    let queries = "-- @name Pick\n-- @returns :many\n-- @variants col = email | id\nSELECT {{col}} FROM users;\n";
    let config = project(
        dir.path(),
        "typescript-pg",
        &["queries.sql"],
        &[],
        &[("queries.sql", queries)],
    );

    let output = scythe("generate", &config);

    let text = output_text(&output);
    assert_eq!(output.status.code(), Some(1), "{text}");
    assert!(
        text.contains("every combination must return the same columns and take the same parameters"),
        "{text}"
    );
}

#[test]
fn check_accepts_variants_and_fragments_together() {
    let dir = TempDir::new().unwrap();
    let ordered = "\
-- @name ListPostsOrdered
-- @returns :many
-- @variants order = created_at | title
SELECT id, title FROM posts
WHERE
-- @include visible_to
ORDER BY {{order}};
";
    let queries = format!("{VISIBLE_TO}\n{ordered}");
    let config = project(
        dir.path(),
        "typescript-pg",
        &["queries.sql"],
        &[],
        &[("queries.sql", &queries)],
    );

    let output = scythe("check", &config);

    let text = output_text(&output);
    assert!(
        output.status.success(),
        "every combination and include must analyze: {text}"
    );
    assert!(text.contains("[main] All queries valid."), "{text}");
}

#[test]
fn a_fragment_with_parameters_included_twice_takes_one_argument() {
    let dir = TempDir::new().unwrap();
    let twice = "\
-- @name ListPostsEither
-- @returns :many
SELECT id, title FROM posts
WHERE
-- @include visible_to
OR
-- @include visible_to
;
";
    let queries = format!("{VISIBLE_TO}\n{twice}");
    let config = project(
        dir.path(),
        "typescript-pg",
        &["queries.sql"],
        &[],
        &[("queries.sql", &queries)],
    );

    let output = scythe("generate", &config);

    assert!(output.status.success(), "{}", output_text(&output));
    let code = generated(dir.path(), "queries.ts");
    assert_eq!(
        code.matches("tenant_id = $1 AND deleted_at IS NULL").count(),
        2,
        "{code}"
    );
    assert!(code.contains("tenant: number"), "{code}");
    assert!(!code.contains("$2"), "the same name keeps its number:\n{code}");
}

#[test]
fn a_file_listed_under_queries_and_fragments_defines_its_fragments_once() {
    let dir = TempDir::new().unwrap();
    let queries = format!("{VISIBLE_TO}\n{LIST_POSTS}");
    let config = project(
        dir.path(),
        "typescript-pg",
        &["queries.sql"],
        &["queries.sql"],
        &[("queries.sql", &queries)],
    );

    let output = scythe("generate", &config);

    assert!(output.status.success(), "{}", output_text(&output));
    assert!(generated(dir.path(), "queries.ts").contains("tenant_id = $2 AND deleted_at IS NULL"));
}

#[test]
fn a_fragments_file_that_declares_a_query_names_the_file_and_line() {
    let dir = TempDir::new().unwrap();
    let fragments = format!("{VISIBLE_TO}\n-- @name Stray\n-- @returns :one\nSELECT 1 AS one;\n");
    let config = project(
        dir.path(),
        "typescript-pg",
        &["queries.sql"],
        &["fragments.sql"],
        &[("fragments.sql", &fragments), ("queries.sql", LIST_POSTS)],
    );

    let output = scythe("generate", &config);

    let text = output_text(&output);
    assert_eq!(output.status.code(), Some(1), "{text}");
    assert!(
        text.contains(
            "fragments.sql:5: a file listed under `fragments` may only hold `-- @fragment` definitions, but it \
             declares the query `-- @name Stray`; move the query to a `queries` file"
        ),
        "{text}"
    );
    assert!(!dir.path().join("gen").exists(), "nothing may be written on failure");
}

#[test]
fn an_include_inside_a_string_or_block_comment_is_not_expanded() {
    let dir = TempDir::new().unwrap();
    let queries = "\
-- @name Notes
-- @returns :many
SELECT id, '
-- @include missing
' AS note FROM posts /*
-- @include missing
*/ WHERE created_at > $1;
";
    let config = project(
        dir.path(),
        "typescript-pg",
        &["queries.sql"],
        &[],
        &[("queries.sql", queries)],
    );

    let output = scythe("generate", &config);

    let text = output_text(&output);
    assert!(output.status.success(), "{text}");
    assert!(!text.contains("unknown fragment"), "{text}");
    let code = generated(dir.path(), "queries.ts");
    // The string keeps its text; the block comment is stripped like any other
    // comment, without its include being expanded.
    assert!(code.contains("'\n-- @include missing\n' AS note FROM posts"), "{code}");
    assert!(code.contains("WHERE created_at > $1"), "{code}");
    assert!(!code.contains("posts /*"), "{code}");
}

#[test]
fn more_than_the_limit_of_variant_combinations_fails_with_the_file_and_line() {
    let dir = TempDir::new().unwrap();
    let options = (1..=6).map(|n| format!("c{n}")).collect::<Vec<_>>().join(" | ");
    let queries = format!(
        "-- @name One\n-- @returns :one\nSELECT 1 AS one;\n\n\
         -- @name Wide\n-- @returns :many\n-- @variants a = {options}\n-- @variants b = {options}\n\
         SELECT id FROM users ORDER BY {{{{a}}}}, {{{{b}}}};\n"
    );
    let config = project(
        dir.path(),
        "typescript-pg",
        &["queries.sql"],
        &[],
        &[("queries.sql", &queries)],
    );

    let output = scythe("generate", &config);

    let text = output_text(&output);
    assert_eq!(output.status.code(), Some(1), "{text}");
    assert!(
        text.contains("queries.sql:5: query \"Wide\": @variants declare 36 combinations, more than the limit of 32"),
        "{text}"
    );
}

#[test]
fn a_variant_error_in_check_names_the_file_and_line() {
    let dir = TempDir::new().unwrap();
    let queries = "-- @name One\n-- @returns :one\nSELECT 1 AS one;\n\n\
                   -- @name Pick\n-- @returns :many\nSELECT id FROM users ORDER BY {{order}};\n";
    let config = project(
        dir.path(),
        "typescript-pg",
        &["queries.sql"],
        &[],
        &[("queries.sql", queries)],
    );

    let check = output_text(&scythe("check", &config));

    assert!(
        check.contains(
            "queries.sql:5: failed to parse query: INVALID_ANNOTATION: query \"Pick\": the SQL uses {{order}}"
        ),
        "{check}"
    );
}

#[test]
fn fmt_leaves_a_query_file_with_fragment_definitions_usable() {
    let dir = TempDir::new().unwrap();
    let queries = format!("{VISIBLE_TO}\n{LIST_POSTS}");
    let config = project(
        dir.path(),
        "typescript-pg",
        &["queries.sql"],
        &[],
        &[("queries.sql", &queries)],
    );

    let formatted = scythe("fmt", &config);

    assert!(formatted.status.success(), "{}", output_text(&formatted));
    let queries_path = dir.path().join("queries.sql");
    let text = std::fs::read_to_string(&queries_path).unwrap();
    let lines: Vec<&str> = text.lines().collect();
    for marker in ["-- @fragment visible_to(@tenant)", "-- @end", "-- @include visible_to"] {
        assert_eq!(
            lines.iter().filter(|line| **line == marker).count(),
            1,
            "{marker}:\n{text}"
        );
    }
    let fragment_start = lines
        .iter()
        .position(|line| *line == "-- @fragment visible_to(@tenant)")
        .unwrap();
    let fragment_end = lines.iter().position(|line| *line == "-- @end").unwrap();
    assert!(
        fragment_start < fragment_end
            && lines[fragment_start + 1..fragment_end]
                .iter()
                .any(|line| line.contains("@tenant")),
        "the fragment body stays between its markers:\n{text}"
    );

    let again = scythe("fmt", &config);
    assert!(again.status.success(), "{}", output_text(&again));
    assert_eq!(
        std::fs::read_to_string(&queries_path).unwrap(),
        text,
        "formatting is idempotent"
    );
    let checked = scythe("check", &config);
    assert!(checked.status.success(), "{}", output_text(&checked));
}

#[test]
fn lint_reports_an_unknown_include_once_with_its_location() {
    let dir = TempDir::new().unwrap();
    let queries = LIST_POSTS.replace("visible_to", "visible_too");
    let config = project(
        dir.path(),
        "typescript-pg",
        &["queries.sql"],
        &["fragments.sql"],
        &[("fragments.sql", VISIBLE_TO), ("queries.sql", &queries)],
    );

    let output = lint_json(&config, &[]);

    assert_eq!(output.status.code(), Some(2), "{}", output_text(&output));
    let queries_path = dir.path().join("queries.sql").display().to_string();
    assert_eq!(
        messages_of(&json_findings(&output), "SC-PARSE01"),
        vec![format!(
            "{queries_path}:5: unknown fragment \"visible_too\" (defined fragments: visible_to) \
             \u{2014} no lint rule could examine it"
        )]
    );
}

#[test]
fn lint_checks_a_query_that_combines_fragment_parameters_and_variants() {
    let dir = TempDir::new().unwrap();
    let queries = format!("{VISIBLE_TO}\n{ORDERED_POSTS}");
    let config = project(
        dir.path(),
        "typescript-pg",
        &["queries.sql"],
        &[],
        &[("queries.sql", &queries)],
    );

    let output = lint_json(&config, &[]);

    let text = output_text(&output);
    let parse_findings: Vec<_> = json_findings(&output)
        .into_iter()
        .filter(|finding| finding["rule_id"].as_str().unwrap().starts_with("SC-PARSE"))
        .collect();
    assert!(parse_findings.is_empty(), "{parse_findings:?}\n{text}");
    assert!(text.contains("[main] checked 1 query(ies) against"), "{text}");
}

#[test]
fn lint_reports_variant_combinations_that_disagree_at_the_query_line() {
    let dir = TempDir::new().unwrap();
    let queries = "-- @name One\n-- @returns :one\nSELECT 1 AS one;\n\n\
                   -- @name Pick\n-- @returns :many\n-- @variants col = email | id\nSELECT {{col}} FROM users;\n";
    let config = project(
        dir.path(),
        "typescript-pg",
        &["queries.sql"],
        &[],
        &[("queries.sql", queries)],
    );

    let output = lint_json(&config, &[]);

    assert_eq!(output.status.code(), Some(2), "{}", output_text(&output));
    let findings = json_findings(&output);
    let analyze: Vec<_> = findings.iter().filter(|f| f["rule_id"] == "SC-PARSE02").collect();
    assert_eq!(analyze.len(), 1, "{findings:?}");
    assert_eq!(analyze[0]["line"], 5);
    assert_eq!(analyze[0]["query_name"], "Pick");
    let message = analyze[0]["message"].as_str().unwrap();
    assert!(message.starts_with("failed to analyze query 'Pick': "), "{message}");
    assert!(
        message.contains(
            "@variants: every combination must return the same columns and take the same parameters, but \
             (col = id) differs from (col = email): columns "
        ),
        "{message}"
    );
    assert!(
        message.ends_with(" \u{2014} no lint rule could examine it"),
        "{message}"
    );
}

#[test]
fn lint_reports_a_variant_parse_error_at_the_query_line() {
    let dir = TempDir::new().unwrap();
    let queries = "-- @name One\n-- @returns :one\nSELECT 1 AS one;\n\n\
                   -- @name Pick\n-- @returns :many\nSELECT id FROM users ORDER BY {{order}};\n";
    let config = project(
        dir.path(),
        "typescript-pg",
        &["queries.sql"],
        &[],
        &[("queries.sql", queries)],
    );

    let output = lint_json(&config, &[]);

    let findings = json_findings(&output);
    let parse: Vec<_> = findings.iter().filter(|f| f["rule_id"] == "SC-PARSE01").collect();
    assert_eq!(parse.len(), 1, "{findings:?}");
    assert_eq!(parse[0]["line"], 5);
    let message = parse[0]["message"].as_str().unwrap();
    assert!(
        message.starts_with("failed to parse query: INVALID_ANNOTATION: query \"Pick\": the SQL uses {{order}}"),
        "{message}"
    );
}

#[test]
fn lint_of_explicit_files_shares_fragments_across_all_of_them() {
    let dir = TempDir::new().unwrap();
    let config = project(
        dir.path(),
        "typescript-pg",
        &["queries.sql"],
        &["fragments.sql"],
        &[("fragments.sql", VISIBLE_TO), ("queries.sql", LIST_POSTS)],
    );
    let queries = dir.path().join("queries.sql");
    let fragments = dir.path().join("fragments.sql");

    let together = lint_json(&config, &[queries.as_path(), fragments.as_path()]);

    let text = output_text(&together);
    assert!(
        messages_of(&json_findings(&together), "SC-PARSE01").is_empty(),
        "{text}"
    );
    assert!(text.contains("[native] checked 1 query(ies) against"), "{text}");

    let alone = lint_json(&config, &[queries.as_path()]);

    assert_eq!(
        messages_of(&json_findings(&alone), "SC-PARSE01"),
        vec![format!(
            "{}:5: unknown fragment \"visible_to\" (no fragments are defined) \u{2014} no lint rule could examine it",
            queries.display()
        )]
    );
}

#[test]
fn lint_of_explicit_files_lets_unrelated_query_files_define_the_same_fragment() {
    let dir = TempDir::new().unwrap();
    let first = format!("{VISIBLE_TO}{LIST_POSTS}");
    let second = format!("{VISIBLE_TO}{}", LIST_POSTS.replace("ListPosts", "ListMorePosts"));
    let config = project(
        dir.path(),
        "typescript-pg",
        &["a.sql"],
        &[],
        &[("a.sql", &first), ("b.sql", &second)],
    );
    let a = dir.path().join("a.sql");
    let b = dir.path().join("b.sql");

    let output = lint_json(&config, &[a.as_path(), b.as_path()]);

    let text = output_text(&output);
    assert_eq!(
        messages_of(&json_findings(&output), "SC-PARSE01"),
        Vec::<String>::new(),
        "{text}"
    );
    assert!(text.contains("[native] checked 2 query(ies) against"), "{text}");
}

#[test]
fn lint_of_explicit_files_rejects_a_fragment_defined_in_the_file_and_in_a_fragments_file() {
    let dir = TempDir::new().unwrap();
    let queries = format!("{VISIBLE_TO}{LIST_POSTS}");
    let config = project(
        dir.path(),
        "typescript-pg",
        &["queries.sql"],
        &["fragments.sql"],
        &[("fragments.sql", VISIBLE_TO), ("queries.sql", &queries)],
    );
    let queries_path = dir.path().join("queries.sql");
    let fragments_path = dir.path().join("fragments.sql");

    let output = lint_json(&config, &[fragments_path.as_path(), queries_path.as_path()]);

    assert_eq!(
        messages_of(&json_findings(&output), "SC-PARSE01"),
        vec![format!(
            "{q}:1: fragment \"visible_to\" is already defined at {f}:1 \u{2014} no lint rule could examine it",
            q = queries_path.display(),
            f = fragments_path.display()
        )],
        "{}",
        output_text(&output)
    );
}

#[test]
fn lint_evaluates_the_rules_on_every_variant_combination() {
    let dir = TempDir::new().unwrap();
    let config = project(
        dir.path(),
        "typescript-pg",
        &["queries.sql"],
        &[],
        &[("queries.sql", ORDER_ON_ONE_OPTION)],
    );

    let output = lint_json(&config, &[]);

    assert_eq!(
        messages_of(&json_findings(&output), "SC-P01"),
        vec![format!("{ORDER_WITHOUT_LIMIT} (variant: tail = ORDER BY email)")],
        "{}",
        output_text(&output)
    );
}

#[test]
fn a_finding_every_variant_combination_produces_is_reported_once() {
    let dir = TempDir::new().unwrap();
    let config = project(
        dir.path(),
        "typescript-pg",
        &["queries.sql"],
        &[],
        &[("queries.sql", ORDER_ON_EVERY_OPTION)],
    );

    let output = lint_json(&config, &[]);

    assert_eq!(
        messages_of(&json_findings(&output), "SC-P01"),
        vec![ORDER_WITHOUT_LIMIT.to_string()],
        "{}",
        output_text(&output)
    );
}

#[test]
fn check_evaluates_the_rules_on_every_variant_combination() {
    let dir = TempDir::new().unwrap();
    let config = project(
        dir.path(),
        "typescript-pg",
        &["queries.sql"],
        &[],
        &[("queries.sql", ORDER_ON_ONE_OPTION)],
    );
    append_to_config(&config, "\n[lint.rules]\n\"SC-P01\" = \"error\"\n");

    let output = scythe_args(&["check", "--format", "json"], &config);

    assert!(!output.status.success(), "{}", output_text(&output));
    assert_eq!(
        messages_of(&json_findings(&output), "SC-P01"),
        vec![format!("{ORDER_WITHOUT_LIMIT} (variant: tail = ORDER BY email)")]
    );
}

#[test]
fn strict_generation_evaluates_the_rules_on_every_variant_combination() {
    let dir = TempDir::new().unwrap();
    let config = project(
        dir.path(),
        "typescript-pg",
        &["queries.sql"],
        &[],
        &[("queries.sql", ORDER_ON_ONE_OPTION)],
    );
    append_to_config(&config, "\n[lint.rules]\n\"SC-P01\" = \"error\"\n");

    let output = scythe_args(&["generate", "--strict"], &config);

    let text = output_text(&output);
    assert_eq!(output.status.code(), Some(2), "{text}");
    assert!(
        text.contains(&format!(
            "[main] query:ListEmails [SC-P01] {ORDER_WITHOUT_LIMIT} (variant: tail = ORDER BY email)"
        )),
        "{text}"
    );
    assert!(!dir.path().join("gen").exists(), "nothing may be written on failure");
}

#[test]
fn check_reports_a_fragment_definition_error_and_keeps_checking_the_other_blocks() {
    let dir = TempDir::new().unwrap();
    let cycle = "-- @fragment a\n-- @include b\n-- @end\n-- @fragment b\n-- @include a\n-- @end\n";
    let one = "-- @name One\n-- @returns :one\nSELECT 1 AS one;\n";
    let unsafe_update = "-- @name RenameAll\n-- @returns :exec\nUPDATE users SET name = $1;\n";
    for (name, content) in [
        ("schema.sql", SCHEMA_SQL),
        ("fragments.sql", cycle),
        ("broken.sql", one),
        ("fine.sql", unsafe_update),
    ] {
        std::fs::write(dir.path().join(name), content).unwrap();
    }
    let config = dir.path().join("scythe.toml");
    std::fs::write(
        &config,
        "[scythe]\nversion = \"1\"\n\n\
         [[sql]]\nname = \"broken\"\nengine = \"postgresql\"\nschema = [\"schema.sql\"]\n\
         queries = [\"broken.sql\"]\nfragments = [\"fragments.sql\"]\n\n\
         [[sql.gen]]\nbackend = \"typescript-pg\"\noutput = \"gen_broken\"\n\n\
         [[sql]]\nname = \"fine\"\nengine = \"postgresql\"\nschema = [\"schema.sql\"]\n\
         queries = [\"fine.sql\"]\n\n\
         [[sql.gen]]\nbackend = \"typescript-pg\"\noutput = \"gen_fine\"\n",
    )
    .unwrap();
    let report = dir.path().join("report.json");

    let output = scythe_args(
        &["check", "--format", "json", "--output", report.to_str().unwrap()],
        &config,
    );

    let text = output_text(&output);
    assert_eq!(output.status.code(), Some(2), "{text}");
    let written: Vec<serde_json::Value> =
        serde_json::from_str(&std::fs::read_to_string(&report).expect("the report is still written")).unwrap();
    assert_eq!(
        messages_of(&written, "SC-PARSE01"),
        vec![format!(
            "{}:5: fragment include cycle: a -> b -> a",
            dir.path().join("fragments.sql").display()
        )]
    );
    assert_eq!(
        written.iter().filter(|finding| finding["rule_id"] == "SC-S01").count(),
        1,
        "the other block is still checked: {written:?}"
    );
}

#[test]
fn an_annotation_inside_a_fragment_is_rejected_with_its_file_and_line() {
    let dir = TempDir::new().unwrap();
    let fragments = "-- @fragment f\n-- @variants order = a | b\nx = 1\n-- @end\n";
    let config = project(
        dir.path(),
        "typescript-pg",
        &["queries.sql"],
        &["fragments.sql"],
        &[("fragments.sql", fragments), ("queries.sql", LIST_POSTS)],
    );

    let output = scythe("generate", &config);

    let text = output_text(&output);
    assert_eq!(output.status.code(), Some(1), "{text}");
    assert!(
        text.contains(&format!(
            "{}:2: annotation `@variants` is not allowed inside fragment \"f\" (opened at line 1); a fragment \
             holds SQL, plain comments and `-- @include` lines, and ends at `-- @end`",
            dir.path().join("fragments.sql").display()
        )),
        "{text}"
    );
}

/// The lines of `text` that must survive formatting or fixing untouched.
const KEPT_LINES: [&str; 6] = [
    "-- @fragment visible_to(@tenant)",
    "-- @end",
    "-- @variants order = created_at | title",
    "-- @include visible_to",
    "ORDER BY {{order}};",
    "-- @name ListPostsOrdered",
];

fn assert_kept_lines(text: &str) {
    let lines: Vec<&str> = text.lines().collect();
    for kept in KEPT_LINES {
        assert_eq!(lines.iter().filter(|line| **line == kept).count(), 1, "{kept}:\n{text}");
    }
}

/// Run `command` twice over a file holding a fragment, a variant marker and an
/// include: the structural lines survive the first run, the second changes
/// nothing, and `check` still accepts the result.
fn assert_rewrite_preserves_structure(command: &[&str]) {
    let dir = TempDir::new().unwrap();
    let queries = format!("{VISIBLE_TO}\n{ORDERED_POSTS}");
    let config = project(
        dir.path(),
        "typescript-pg",
        &["queries.sql"],
        &[],
        &[("queries.sql", &queries)],
    );
    let path = dir.path().join("queries.sql");

    scythe_args(command, &config);
    let once = std::fs::read_to_string(&path).unwrap();
    assert_kept_lines(&once);

    scythe_args(command, &config);
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        once,
        "the rewrite is idempotent"
    );

    let checked = scythe("check", &config);
    assert!(checked.status.success(), "{}", output_text(&checked));
}

#[test]
fn fmt_preserves_variant_markers_includes_and_fragment_definitions() {
    assert_rewrite_preserves_structure(&["fmt"]);
}

#[test]
fn lint_fix_preserves_variant_markers_includes_and_fragment_definitions() {
    assert_rewrite_preserves_structure(&["lint", "--fix", "--exit-zero"]);
}

const MATCHING: &str = "\
-- @fragment matching(@tenant)\n\
title LIKE '%admin%' AND tenant_id = @tenant\n\
-- @end\n";

const AUDITED_QUERIES: &str = "\
-- @name ListPosts\n\
-- @returns :many\n\
-- @variants dir = asc | desc\n\
SELECT id, title FROM posts\n\
WHERE\n\
-- @include matching\n\
ORDER BY created_at {{dir}};\n\
\n\
-- @name FindUsers\n\
-- @returns :many\n\
SELECT id FROM users WHERE name LIKE '%bob%';\n";

/// The schema of the audit tests: `bigint` keys, so the schema itself passes
/// the migration rules and only the query findings remain.
const AUDITED_SCHEMA: &str = "\
CREATE TABLE users (id BIGINT NOT NULL PRIMARY KEY, email TEXT NOT NULL, name TEXT);\n\
CREATE TABLE posts (\n  id BIGINT NOT NULL PRIMARY KEY,\n  tenant_id BIGINT NOT NULL,\n  title TEXT NOT NULL,\n  \
deleted_at TIMESTAMPTZ,\n  created_at TIMESTAMPTZ NOT NULL\n);\n";

/// A project for the audit tests, with [`AUDITED_SCHEMA`] as its schema.
fn audited_project(dir: &Path, files: &[(&str, &str)]) -> PathBuf {
    let config = project(dir, "typescript-pg", &["queries.sql"], &["fragments.sql"], files);
    std::fs::write(dir.join("schema.sql"), AUDITED_SCHEMA).unwrap();
    config
}

const UNBOUNDED_LIKE: &str =
    "LIKE pattern \"%{}%\" is wildcarded on both sides \u{2014} use a trigram index or full-text search";

/// `(rule id, line, message)` of every finding in the JSON report on stdout.
fn audit_findings(output: &Output) -> Vec<(String, u64, String)> {
    let stdout = String::from_utf8_lossy(&output.stdout);
    let report: serde_json::Value = serde_json::from_str(&stdout).unwrap_or_else(|e| panic!("{e}: {stdout}"));
    report
        .as_array()
        .expect("a JSON array")
        .iter()
        .map(|finding| {
            (
                finding["rule_id"].as_str().unwrap().to_string(),
                finding["line"].as_u64().unwrap(),
                finding["message"].as_str().unwrap().to_string(),
            )
        })
        .collect()
}

fn expected_audit_findings() -> Vec<(String, u64, String)> {
    vec![
        ("SC-SEC09".to_string(), 4, UNBOUNDED_LIKE.replace("{}", "admin")),
        ("SC-SEC09".to_string(), 11, UNBOUNDED_LIKE.replace("{}", "bob")),
    ]
}

#[test]
fn audit_expands_fragments_and_variants_and_reports_original_lines() {
    let dir = TempDir::new().unwrap();
    let config = audited_project(
        dir.path(),
        &[("fragments.sql", MATCHING), ("queries.sql", AUDITED_QUERIES)],
    );

    let output = Command::new(env!("CARGO_BIN_EXE_scythe"))
        .args(["audit", "--config", config.to_str().unwrap(), "--format", "json"])
        .output()
        .expect("run scythe audit");

    assert!(output.status.success(), "{}", output_text(&output));
    assert_eq!(audit_findings(&output), expected_audit_findings());
}

#[test]
fn audit_of_explicit_files_expands_fragments_defined_in_another_file() {
    let dir = TempDir::new().unwrap();
    let config = audited_project(
        dir.path(),
        &[("fragments.sql", MATCHING), ("queries.sql", AUDITED_QUERIES)],
    );

    let output = Command::new(env!("CARGO_BIN_EXE_scythe"))
        .args([
            "audit",
            dir.path().join("fragments.sql").to_str().unwrap(),
            dir.path().join("queries.sql").to_str().unwrap(),
            "--config",
            config.to_str().unwrap(),
            "--format",
            "json",
        ])
        .output()
        .expect("run scythe audit");

    assert!(output.status.success(), "{}", output_text(&output));
    assert_eq!(audit_findings(&output), expected_audit_findings());
}

#[test]
fn audit_of_explicit_files_lets_unrelated_query_files_define_the_same_fragment() {
    let dir = TempDir::new().unwrap();
    let first = format!("{VISIBLE_TO}{LIST_POSTS}");
    let second = format!("{VISIBLE_TO}{}", LIST_POSTS.replace("ListPosts", "ListMorePosts"));
    let config = project(
        dir.path(),
        "typescript-pg",
        &["a.sql"],
        &[],
        &[("a.sql", &first), ("b.sql", &second)],
    );

    let output = Command::new(env!("CARGO_BIN_EXE_scythe"))
        .args([
            "audit",
            dir.path().join("a.sql").to_str().unwrap(),
            dir.path().join("b.sql").to_str().unwrap(),
            "--config",
            config.to_str().unwrap(),
            "--format",
            "json",
        ])
        .output()
        .expect("run scythe audit");

    let text = output_text(&output);
    assert!(!text.contains("already defined"), "{text}");
    assert_eq!(audit_findings(&output), Vec::<(String, u64, String)>::new(), "{text}");
}

#[test]
fn audit_reports_a_finding_only_a_later_variant_combination_produces_with_that_combination() {
    let dir = TempDir::new().unwrap();
    let queries = format!(
        "{AUDITED_QUERIES}\n-- @name ListRows\n-- @returns :many\n-- @variants tbl = posts | users\nSELECT * FROM {{{{tbl}}}};\n"
    );
    let statement_line = queries
        .lines()
        .position(|line| line.starts_with("SELECT * FROM"))
        .unwrap() as u64
        + 1;
    let config = audited_project(dir.path(), &[("fragments.sql", MATCHING), ("queries.sql", &queries)]);

    let output = Command::new(env!("CARGO_BIN_EXE_scythe"))
        .args(["audit", "--config", config.to_str().unwrap(), "--format", "json"])
        .output()
        .expect("run scythe audit");

    let pii: Vec<_> = audit_findings(&output)
        .into_iter()
        .filter(|(rule, _, _)| rule == "SC-SEC07")
        .collect();
    assert_eq!(
        pii,
        vec![(
            "SC-SEC07".to_string(),
            statement_line,
            "SELECT * from `users` includes sensitive column `email` (matches pattern `email`) \u{2014} list columns \
             explicitly to avoid leaking PII (variant: tbl = users)"
                .to_string()
        )]
    );
}

#[test]
fn audit_fails_on_an_unknown_fragment_naming_the_file_and_line() {
    let dir = TempDir::new().unwrap();
    let queries = AUDITED_QUERIES.replace("@include matching", "@include matchin");
    let config = audited_project(dir.path(), &[("fragments.sql", MATCHING), ("queries.sql", &queries)]);

    let output = scythe("audit", &config);

    let text = output_text(&output);
    assert_eq!(output.status.code(), Some(1), "{text}");
    assert!(
        text.contains("queries.sql:6: unknown fragment \"matchin\" (defined fragments: matching)"),
        "{text}"
    );
}
