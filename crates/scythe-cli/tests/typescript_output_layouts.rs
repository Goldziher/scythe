//! `scythe generate` and `scythe check` for the TypeScript row-type and output-layout options:
//! named row types (`-- @row`) shared by several queries, and `output_layout = "per_file"`,
//! which writes one module per query file plus a shared module.
//!
//! Every test drives the compiled binary via `Command::new(env!("CARGO_BIN_EXE_scythe"))`.

use std::path::Path;
use std::process::{Command, Output};

use tempfile::TempDir;

fn scythe_bin() -> Command {
    Command::new(env!("CARGO_BIN_EXE_scythe"))
}

fn run(subcommand: &str, config_path: &Path) -> Output {
    scythe_bin()
        .args([subcommand, "--config", config_path.to_str().unwrap()])
        .output()
        .unwrap_or_else(|e| panic!("run scythe {subcommand}: {e}"))
}

fn combined_output(output: &Output) -> String {
    format!(
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

const SCHEMA_SQL: &str = "\
CREATE TYPE invoice_status AS ENUM ('open', 'paid');
CREATE TABLE users (id INT PRIMARY KEY, email TEXT NOT NULL, name TEXT);
CREATE TABLE invoices (id INT PRIMARY KEY, user_id INT NOT NULL REFERENCES users(id), status invoice_status NOT NULL);
";

const USERS_SQL: &str = "\
-- @name GetUser
-- @returns :one
-- @row UserRow
SELECT id, email FROM users WHERE id = $1;

-- @name CreateUser
-- @returns :one
-- @row UserRow
INSERT INTO users (id, email) VALUES ($1, $2) RETURNING id, email;
";

const INVOICES_SQL: &str = "\
-- @name ListInvoices
-- @returns :many
SELECT id, status FROM invoices WHERE user_id = $1;
";

/// Write a project whose query files are `files` (relative path, content) and whose single
/// `[[sql.gen]]` target is `backend` with `gen_options` appended verbatim.
fn write_project(dir: &Path, files: &[(&str, &str)], backend: &str, gen_options: &str) -> std::path::PathBuf {
    std::fs::write(dir.join("schema.sql"), SCHEMA_SQL).unwrap();
    for (relative, content) in files {
        let path = dir.join(relative);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, content).unwrap();
    }
    let config = format!(
        "[scythe]\nversion = \"1\"\n\n\
         [[sql]]\nname = \"main\"\nengine = \"postgresql\"\n\
         schema = [\"schema.sql\"]\nqueries = [\"queries/**/*.sql\"]\n\n\
         [[sql.gen]]\nbackend = \"{backend}\"\noutput = \"gen\"\n{gen_options}"
    );
    let config_path = dir.join("scythe.toml");
    std::fs::write(&config_path, config).unwrap();
    config_path
}

fn read(dir: &Path, relative: &str) -> String {
    std::fs::read_to_string(dir.join(relative)).unwrap_or_else(|e| panic!("read {relative}: {e}"))
}

fn per_file_project(dir: &Path) -> std::path::PathBuf {
    write_project(
        dir,
        &[
            ("queries/users.sql", USERS_SQL),
            ("queries/billing/invoices.sql", INVOICES_SQL),
        ],
        "typescript-pg",
        "output_layout = \"per_file\"\n",
    )
}

#[test]
fn named_row_type_is_declared_once_and_shared_by_its_queries() {
    let dir = TempDir::new().unwrap();
    let config_path = write_project(dir.path(), &[("queries/users.sql", USERS_SQL)], "typescript-pg", "");

    let output = run("generate", &config_path);
    assert!(output.status.success(), "generate failed: {}", combined_output(&output));

    let queries = read(dir.path(), "gen/queries.ts");
    assert_eq!(queries.matches("export interface UserRow {").count(), 1, "{queries}");
    assert_eq!(queries.matches("): Promise<UserRow> {").count(), 2, "{queries}");
    assert!(!queries.contains("GetUserRow"), "{queries}");
    assert!(!queries.contains("CreateUserRow"), "{queries}");
}

#[test]
fn named_row_type_with_different_columns_is_rejected() {
    let dir = TempDir::new().unwrap();
    let mismatched = "\
-- @name GetUser
-- @returns :one
-- @row UserRow
SELECT id, email FROM users WHERE id = $1;

-- @name GetUserName
-- @returns :one
-- @row UserRow
SELECT id, name FROM users WHERE id = $1;
";
    let config_path = write_project(dir.path(), &[("queries/users.sql", mismatched)], "typescript-pg", "");

    let output = run("generate", &config_path);

    let text = combined_output(&output);
    assert!(
        !output.status.success(),
        "two shapes under one @row name must not generate: {text}"
    );
    assert!(text.contains("'UserRow'"), "the error must name the row type: {text}");
    assert!(text.contains("different bodies"), "{text}");
    for label in ["query 'GetUser'", "query 'GetUserName'"] {
        assert!(text.contains(label), "the error must name {label}: {text}");
    }
}

#[test]
fn named_row_is_ignored_by_backends_that_do_not_support_it() {
    let dir = TempDir::new().unwrap();
    let config_path = write_project(dir.path(), &[("queries/users.sql", USERS_SQL)], "rust-sqlx", "");

    let output = run("generate", &config_path);
    assert!(output.status.success(), "generate failed: {}", combined_output(&output));

    let queries = read(dir.path(), "gen/queries.rs");
    assert!(queries.contains("GetUserRow"), "{queries}");
    assert!(!queries.contains("struct UserRow"), "{queries}");
}

#[test]
fn per_file_layout_writes_a_module_per_query_file_and_a_shared_module() {
    let dir = TempDir::new().unwrap();
    let config_path = per_file_project(dir.path());

    let output = run("generate", &config_path);
    assert!(output.status.success(), "generate failed: {}", combined_output(&output));

    assert!(!dir.path().join("gen/queries.ts").exists());

    let common = read(dir.path(), "gen/_common.ts");
    assert!(common.contains("scythe:provenance"), "{common}");
    assert_eq!(common.matches("export interface UserRow {").count(), 1, "{common}");
    assert!(common.contains("export const InvoiceStatusValues = {"), "{common}");
    assert!(
        !common.contains("PoolClient"),
        "the shared module has no query function to type: {common}"
    );

    let users = read(dir.path(), "gen/users.ts");
    assert!(users.contains("scythe:provenance"), "{users}");
    assert!(users.contains("import type { PoolClient } from \"pg\";"), "{users}");
    assert!(
        users.contains("import type { UserRow } from \"./_common.js\";"),
        "{users}"
    );
    assert!(users.contains("export async function getUser("), "{users}");
    assert!(users.contains("export async function createUser("), "{users}");
    assert!(!users.contains("export interface UserRow"), "{users}");

    let invoices = read(dir.path(), "gen/billing/invoices.ts");
    assert!(invoices.contains("scythe:provenance"), "{invoices}");
    assert!(
        invoices.contains("import type { InvoiceStatus } from \"../_common.js\";"),
        "{invoices}"
    );
    assert!(invoices.contains("export interface ListInvoicesRow {"), "{invoices}");
    assert!(invoices.contains("export async function listInvoices("), "{invoices}");
    assert!(!invoices.contains("export type InvoiceStatus"), "{invoices}");
}

#[test]
fn per_file_layout_skips_the_shared_module_when_nothing_is_shared() {
    let dir = TempDir::new().unwrap();
    let plain = "-- @name CountUsers\n-- @returns :one\nSELECT count(*)::int AS n FROM users;\n";
    let config_path = write_project(
        dir.path(),
        &[("queries/counts.sql", plain)],
        "typescript-pg",
        "output_layout = \"per_file\"\n",
    );

    let output = run("generate", &config_path);
    assert!(output.status.success(), "generate failed: {}", combined_output(&output));

    assert!(dir.path().join("gen/counts.ts").exists());
    assert!(!dir.path().join("gen/_common.ts").exists());
    let counts = read(dir.path(), "gen/counts.ts");
    assert!(!counts.contains("_common"), "{counts}");
}

#[test]
fn check_is_clean_for_a_freshly_generated_per_file_layout() {
    let dir = TempDir::new().unwrap();
    let config_path = per_file_project(dir.path());
    assert!(run("generate", &config_path).status.success());

    let output = run("check", &config_path);

    let text = combined_output(&output);
    assert!(output.status.success(), "check must pass on fresh output: {text}");
    assert!(!text.contains("SC-PRV"), "no provenance finding expected: {text}");
}

#[test]
fn check_reports_query_drift_on_every_per_file_module() {
    let dir = TempDir::new().unwrap();
    let config_path = per_file_project(dir.path());
    assert!(run("generate", &config_path).status.success());

    let edited =
        format!("{INVOICES_SQL}\n-- @name CountInvoices\n-- @returns :one\nSELECT count(*)::int AS n FROM invoices;\n");
    std::fs::write(dir.path().join("queries/billing/invoices.sql"), edited).unwrap();

    let output = run("check", &config_path);

    let text = combined_output(&output);
    assert!(!output.status.success(), "stale output must fail check: {text}");
    for module in ["_common.ts", "users.ts", "invoices.ts"] {
        assert!(
            text.lines()
                .any(|line| line.contains("SC-PRV08") && line.contains(module)),
            "SC-PRV08 must name {module}: {text}"
        );
    }
}

#[test]
fn check_reports_options_drift_on_every_per_file_module_when_an_option_changes() {
    let dir = TempDir::new().unwrap();
    let config_path = per_file_project(dir.path());
    assert!(run("generate", &config_path).status.success());

    let config = std::fs::read_to_string(&config_path).unwrap();
    std::fs::write(&config_path, format!("{config}field_case = \"camelCase\"\n")).unwrap();

    let output = run("check", &config_path);

    let text = combined_output(&output);
    for module in ["_common.ts", "users.ts", "invoices.ts"] {
        assert!(
            text.lines()
                .any(|line| line.contains("SC-PRV11") && line.contains(module)),
            "SC-PRV11 must name {module}: {text}"
        );
    }
}

/// `output_layout` is part of the options fingerprint like any other option, so spelling out the
/// default drifts the file generated without it.
#[test]
fn check_reports_options_drift_when_the_layout_option_is_added() {
    let dir = TempDir::new().unwrap();
    let config_path = write_project(dir.path(), &[("queries/users.sql", USERS_SQL)], "typescript-pg", "");
    assert!(run("generate", &config_path).status.success());

    let config = std::fs::read_to_string(&config_path).unwrap();
    std::fs::write(&config_path, format!("{config}output_layout = \"single\"\n")).unwrap();

    let output = run("check", &config_path);

    let text = combined_output(&output);
    assert!(
        text.lines()
            .any(|line| line.contains("SC-PRV11") && line.contains("queries.ts")),
        "adding output_layout must report options drift on queries.ts: {text}"
    );
}

#[test]
fn per_file_layout_rejects_two_query_files_that_map_to_one_module() {
    let dir = TempDir::new().unwrap();
    let config_path = write_project(
        dir.path(),
        &[("queries/users.sql", USERS_SQL), ("queries/users.psql", INVOICES_SQL)],
        "typescript-pg",
        "output_layout = \"per_file\"\n",
    );
    let config = std::fs::read_to_string(&config_path)
        .unwrap()
        .replace("queries/**/*.sql", "queries/*");
    std::fs::write(&config_path, config).unwrap();

    let output = run("generate", &config_path);

    let text = combined_output(&output);
    assert!(!output.status.success(), "{text}");
    assert!(text.contains("both map to module 'users.ts'"), "{text}");
}

#[test]
fn per_file_layout_rejects_a_query_file_named_like_the_shared_module() {
    let dir = TempDir::new().unwrap();
    let config_path = write_project(
        dir.path(),
        &[("queries/_common.sql", INVOICES_SQL)],
        "typescript-pg",
        "output_layout = \"per_file\"\n",
    );

    let output = run("generate", &config_path);

    let text = combined_output(&output);
    assert!(!output.status.success(), "{text}");
    assert!(text.contains("reserved for shared declarations"), "{text}");
}

#[test]
fn output_layout_is_rejected_where_it_cannot_be_honoured() {
    for (backend, expected) in [
        ("rust-sqlx", "does not support output_layout"),
        ("javascript-pg", "does not support output_layout"),
    ] {
        let dir = TempDir::new().unwrap();
        let config_path = write_project(
            dir.path(),
            &[("queries/invoices.sql", INVOICES_SQL)],
            backend,
            "output_layout = \"per_file\"\n",
        );

        let output = run("generate", &config_path);

        let text = combined_output(&output);
        assert!(!output.status.success(), "{backend}: {text}");
        assert!(text.contains(expected), "{backend}: {text}");
    }
}

#[test]
fn output_layout_rejects_an_unknown_value() {
    let dir = TempDir::new().unwrap();
    let config_path = write_project(
        dir.path(),
        &[("queries/invoices.sql", INVOICES_SQL)],
        "typescript-pg",
        "output_layout = \"per-file\"\n",
    );

    let output = run("generate", &config_path);

    let text = combined_output(&output);
    assert!(!output.status.success(), "{text}");
    assert!(
        text.contains("output_layout must be \"single\" or \"per_file\", got 'per-file'"),
        "{text}"
    );
}

#[test]
fn explicit_single_layout_matches_the_default_output() {
    let default_dir = TempDir::new().unwrap();
    let single_dir = TempDir::new().unwrap();
    let files = [("queries/users.sql", USERS_SQL), ("queries/invoices.sql", INVOICES_SQL)];
    let default_config = write_project(default_dir.path(), &files, "typescript-pg", "");
    let single_config = write_project(
        single_dir.path(),
        &files,
        "typescript-pg",
        "output_layout = \"single\"\n",
    );

    assert!(run("generate", &default_config).status.success());
    assert!(run("generate", &single_config).status.success());

    let strip_provenance = |content: String| {
        content
            .lines()
            .filter(|line| !line.contains("scythe:provenance"))
            .collect::<Vec<_>>()
            .join("\n")
    };
    assert_eq!(
        strip_provenance(read(default_dir.path(), "gen/queries.ts")),
        strip_provenance(read(single_dir.path(), "gen/queries.ts"))
    );
}

fn generate_ok(config_path: &Path) {
    let output = run("generate", config_path);
    assert!(output.status.success(), "generate failed: {}", combined_output(&output));
}

fn check_ok(config_path: &Path) {
    let output = run("check", config_path);
    assert!(
        output.status.success(),
        "check must pass on fresh output: {}",
        combined_output(&output)
    );
}

fn append_to_config(config_path: &Path, line: &str) {
    let config = std::fs::read_to_string(config_path).unwrap();
    std::fs::write(config_path, format!("{config}{line}\n")).unwrap();
}

/// The expected `users.ts` of [`per_file_project`], after its provenance line.
const EXPECTED_USERS_MODULE: &str = "\
import type { PoolClient } from \"pg\";
import type { UserRow } from \"./_common.js\";


/** Fetch a single UserRow. */
export async function getUser(
\tclient: Pick<PoolClient, \"query\">,
\tid: number,
): Promise<UserRow> {
\tconst { rows } = await client.query<UserRow>(
\t\t`SELECT id, email FROM users WHERE id = $1`,
\t\t[id],
\t);
\tconst row = rows[0];
\tif (row === undefined) {
\t\tthrow new Error(\"no row found for query: GetUser\");
\t}
\treturn row;
}

/** Fetch a single UserRow. */
export async function createUser(
\tclient: Pick<PoolClient, \"query\">,
\tid: number,
\temail: string,
): Promise<UserRow> {
\tconst { rows } = await client.query<UserRow>(
\t\t`INSERT INTO users (id, email) VALUES ($1, $2) RETURNING id, email`,
\t\t[id, email],
\t);
\tconst row = rows[0];
\tif (row === undefined) {
\t\tthrow new Error(\"no row found for query: CreateUser\");
\t}
\treturn row;
}
";

/// The expected `_common.ts` of [`per_file_project`], after its provenance line.
const EXPECTED_COMMON_MODULE: &str = "\
export const InvoiceStatusValues = {
\tOpen: \"open\",
\tPaid: \"paid\",
} as const;

export type InvoiceStatus = typeof InvoiceStatusValues[keyof typeof InvoiceStatusValues];

/** Row type for UserRow queries. */
export interface UserRow {
\tid: number;
\temail: string;
}
";

/// A generated file without its leading provenance line.
fn after_provenance(content: &str) -> &str {
    let (first, rest) = content.split_once('\n').expect("a generated file has several lines");
    assert!(first.contains("scythe:provenance"), "{first}");
    rest
}

#[test]
fn per_file_modules_have_exactly_the_expected_text() {
    let dir = TempDir::new().unwrap();
    let config_path = per_file_project(dir.path());
    generate_ok(&config_path);

    assert_eq!(
        after_provenance(&read(dir.path(), "gen/users.ts")),
        EXPECTED_USERS_MODULE
    );
    assert_eq!(
        after_provenance(&read(dir.path(), "gen/_common.ts")),
        EXPECTED_COMMON_MODULE
    );
}

#[test]
fn regenerating_after_nothing_is_shared_any_more_removes_the_shared_module() {
    let dir = TempDir::new().unwrap();
    let config_path = write_project(
        dir.path(),
        &[("queries/users.sql", USERS_SQL)],
        "typescript-pg",
        "output_layout = \"per_file\"\n",
    );
    generate_ok(&config_path);
    assert!(dir.path().join("gen/_common.ts").exists());

    let unshared = "-- @name CountUsers\n-- @returns :one\nSELECT count(*)::int AS n FROM users;\n";
    std::fs::write(dir.path().join("queries/users.sql"), unshared).unwrap();
    generate_ok(&config_path);

    assert!(
        !dir.path().join("gen/_common.ts").exists(),
        "the stale shared module must go"
    );
    assert!(dir.path().join("gen/users.ts").exists());
    check_ok(&config_path);
}

#[test]
fn regenerating_after_a_query_file_is_removed_deletes_its_module() {
    let dir = TempDir::new().unwrap();
    let config_path = per_file_project(dir.path());
    generate_ok(&config_path);
    assert!(dir.path().join("gen/billing/invoices.ts").exists());

    std::fs::remove_file(dir.path().join("queries/billing/invoices.sql")).unwrap();
    generate_ok(&config_path);

    assert!(!dir.path().join("gen/billing/invoices.ts").exists());
    assert!(
        !dir.path().join("gen/billing").exists(),
        "the emptied directory goes with it"
    );
    assert!(dir.path().join("gen/users.ts").exists());
    check_ok(&config_path);
}

#[test]
fn switching_from_the_single_layout_deletes_the_single_file() {
    let dir = TempDir::new().unwrap();
    let config_path = write_project(dir.path(), &[("queries/users.sql", USERS_SQL)], "typescript-pg", "");
    generate_ok(&config_path);
    assert!(dir.path().join("gen/queries.ts").exists());

    append_to_config(&config_path, "output_layout = \"per_file\"");
    generate_ok(&config_path);

    assert!(!dir.path().join("gen/queries.ts").exists());
    assert!(dir.path().join("gen/users.ts").exists());
    check_ok(&config_path);
}

#[test]
fn regenerating_never_deletes_files_scythe_did_not_generate() {
    let dir = TempDir::new().unwrap();
    let config_path = per_file_project(dir.path());
    generate_ok(&config_path);
    let generated = read(dir.path(), "gen/users.ts");
    std::fs::write(dir.path().join("gen/stale.ts"), &generated).unwrap();
    std::fs::write(dir.path().join("gen/hand_written.ts"), "export const mine = 1;\n").unwrap();
    std::fs::create_dir_all(dir.path().join("gen/extra")).unwrap();
    std::fs::write(dir.path().join("gen/extra/notes.ts"), "// not generated\n").unwrap();

    generate_ok(&config_path);

    assert!(
        !dir.path().join("gen/stale.ts").exists(),
        "a generated file nothing writes any more goes"
    );
    assert_eq!(read(dir.path(), "gen/hand_written.ts"), "export const mine = 1;\n");
    assert_eq!(read(dir.path(), "gen/extra/notes.ts"), "// not generated\n");
}

/// Adding a query file in a directory beside the existing ones must not rename any module.
#[test]
fn module_paths_stay_put_when_a_sibling_directory_gains_a_query_file() {
    let dir = TempDir::new().unwrap();
    let config_path = write_project(
        dir.path(),
        &[("queries/billing/invoices.sql", INVOICES_SQL)],
        "typescript-pg",
        "output_layout = \"per_file\"\n",
    );
    generate_ok(&config_path);
    assert!(dir.path().join("gen/billing/invoices.ts").exists());

    let monthly = "-- @name CountUsers\n-- @returns :one\nSELECT count(*)::int AS n FROM users;\n";
    std::fs::create_dir_all(dir.path().join("queries/reports")).unwrap();
    std::fs::write(dir.path().join("queries/reports/monthly.sql"), monthly).unwrap();
    generate_ok(&config_path);

    assert!(dir.path().join("gen/billing/invoices.ts").exists());
    assert!(dir.path().join("gen/reports/monthly.ts").exists());
    assert!(!dir.path().join("gen/invoices.ts").exists());
    check_ok(&config_path);
}

#[test]
fn per_file_modules_in_nested_directories_import_the_shared_module_by_relative_path() {
    let dir = TempDir::new().unwrap();
    let config_path = write_project(
        dir.path(),
        &[("queries/a/b/deep.sql", USERS_SQL), ("queries/top.sql", INVOICES_SQL)],
        "typescript-pg",
        "output_layout = \"per_file\"\n",
    );
    generate_ok(&config_path);

    let deep = read(dir.path(), "gen/a/b/deep.ts");
    assert!(
        deep.contains("import type { UserRow } from \"../../_common.js\";"),
        "{deep}"
    );
    let top = read(dir.path(), "gen/top.ts");
    assert!(
        top.contains("import type { InvoiceStatus } from \"./_common.js\";"),
        "{top}"
    );
    check_ok(&config_path);
}

#[test]
fn per_file_layout_with_zod_parse_imports_the_schema_values_it_parses_with() {
    let dir = TempDir::new().unwrap();
    let config_path = write_project(
        dir.path(),
        &[("queries/users.sql", USERS_SQL)],
        "typescript-pg",
        "output_layout = \"per_file\"\nrow_type = \"zod\"\nzod_parse = true\n",
    );
    generate_ok(&config_path);

    let common = read(dir.path(), "gen/_common.ts");
    assert!(common.contains("import { z } from \"zod\";"), "{common}");
    assert!(!common.contains("PoolClient"), "{common}");
    assert!(common.contains("export const UserRowSchema = z.object({"), "{common}");

    let users = read(dir.path(), "gen/users.ts");
    assert!(
        users.contains("import { type UserRow, UserRowSchema } from \"./_common.js\";"),
        "{users}"
    );
    assert!(users.contains("return UserRowSchema.parse(row);"), "{users}");
    assert!(!users.contains("\"zod\""), "no query here needs zod itself: {users}");
    check_ok(&config_path);
}

#[test]
fn per_file_layout_with_camel_case_fields_shares_the_camel_cased_row_type() {
    let dir = TempDir::new().unwrap();
    let owner = "-- @name GetInvoiceOwner\n-- @returns :one\n-- @row InvoiceOwnerRow\n\
                 SELECT id, user_id FROM invoices WHERE id = $1;\n";
    let config_path = write_project(
        dir.path(),
        &[("queries/owners.sql", owner)],
        "typescript-pg",
        "output_layout = \"per_file\"\nfield_case = \"camelCase\"\n",
    );
    generate_ok(&config_path);

    let common = read(dir.path(), "gen/_common.ts");
    assert!(common.contains("\tuserId: number;"), "{common}");
    let owners = read(dir.path(), "gen/owners.ts");
    assert!(
        owners.contains("import type { InvoiceOwnerRow } from \"./_common.js\";"),
        "{owners}"
    );
    assert!(owners.contains("row.user_id"), "{owners}");
    check_ok(&config_path);
}

/// A generated declaration named like a user's: the type helper's two names, as a query function
/// and as a row type, under both layouts.
#[test]
fn queries_named_like_the_type_parser_helper_are_rejected() {
    let count_users = "SELECT count(*) AS n FROM users;\n";
    let cases = [
        (
            "-- @name RegisterScytheTypeParsers\n-- @returns :one\n",
            "",
            "registerScytheTypeParsers",
        ),
        (
            "-- @name CountUsers\n-- @returns :one\n-- @row ScytheTypeParsers\n",
            "",
            "ScytheTypeParsers",
        ),
        (
            "-- @name RegisterScytheTypeParsers\n-- @returns :one\n",
            "output_layout = \"per_file\"\n",
            "registerScytheTypeParsers",
        ),
        (
            "-- @name CountUsers\n-- @returns :one\n-- @row ScytheTypeParsers\n",
            "output_layout = \"per_file\"\n",
            "ScytheTypeParsers",
        ),
    ];
    for (annotations, layout, colliding_name) in cases {
        let dir = TempDir::new().unwrap();
        let config_path = write_project(
            dir.path(),
            &[("queries/counts.sql", &format!("{annotations}{count_users}"))],
            "typescript-pg",
            &format!("bigint = \"number\"\n{layout}"),
        );

        let output = run("generate", &config_path);

        let text = combined_output(&output);
        assert!(!output.status.success(), "{colliding_name} / {layout}: {text}");
        assert!(text.contains(colliding_name), "{colliding_name} / {layout}: {text}");
    }
}

/// A per-file `typescript-pg` `[[sql]]` block named `name`, reading `queries_dir` and writing
/// `output`.
fn per_file_block(name: &str, queries_dir: &str, output: &str) -> String {
    format!(
        "[[sql]]\nname = \"{name}\"\nengine = \"postgresql\"\n\
         schema = [\"schema.sql\"]\nqueries = [\"{queries_dir}/**/*.sql\"]\n\n\
         [[sql.gen]]\nbackend = \"typescript-pg\"\noutput = \"{output}\"\n\
         output_layout = \"per_file\"\n\n"
    )
}

fn write_blocks(dir: &Path, blocks: &[String]) -> std::path::PathBuf {
    std::fs::write(dir.join("schema.sql"), SCHEMA_SQL).unwrap();
    let config_path = dir.join("scythe.toml");
    std::fs::write(
        &config_path,
        format!("[scythe]\nversion = \"1\"\n\n{}", blocks.concat()),
    )
    .unwrap();
    config_path
}

fn write_query(dir: &Path, relative: &str, content: &str) {
    let path = dir.join(relative);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, content).unwrap();
}

#[test]
fn two_blocks_writing_one_shared_module_are_rejected_naming_both() {
    let dir = TempDir::new().unwrap();
    write_query(dir.path(), "qa/users.sql", USERS_SQL);
    write_query(dir.path(), "qb/invoices.sql", INVOICES_SQL);
    let config_path = write_blocks(
        dir.path(),
        &[
            per_file_block("first", "qa", "gen"),
            per_file_block("second", "qb", "gen"),
        ],
    );

    let output = run("generate", &config_path);

    let text = combined_output(&output);
    assert!(
        !output.status.success(),
        "two blocks into one directory must fail: {text}"
    );
    assert!(text.contains("[first] target 'typescript-pg'"), "{text}");
    assert!(text.contains("[second] target 'typescript-pg'"), "{text}");
    assert!(text.contains("both write"), "{text}");
    assert!(text.contains("_common.ts"), "{text}");
}

#[test]
fn two_blocks_writing_distinct_directories_both_generate() {
    let dir = TempDir::new().unwrap();
    write_query(dir.path(), "qa/users.sql", USERS_SQL);
    write_query(dir.path(), "qb/invoices.sql", INVOICES_SQL);
    let config_path = write_blocks(
        dir.path(),
        &[
            per_file_block("first", "qa", "gen_a"),
            per_file_block("second", "qb", "gen_b"),
        ],
    );

    generate_ok(&config_path);

    assert!(dir.path().join("gen_a/users.ts").exists());
    assert!(dir.path().join("gen_b/invoices.ts").exists());
    check_ok(&config_path);
}

#[test]
fn a_write_failure_in_a_later_block_skips_the_cleanup_of_stale_files() {
    let dir = TempDir::new().unwrap();
    write_query(dir.path(), "qa/users.sql", USERS_SQL);
    write_query(dir.path(), "qb/invoices.sql", INVOICES_SQL);
    let blocks = [
        per_file_block("first", "qa", "gen_a"),
        per_file_block("second", "qb", "gen_b"),
    ];
    let config_path = write_blocks(dir.path(), &blocks);
    generate_ok(&config_path);
    let generated = read(dir.path(), "gen_a/users.ts");
    std::fs::write(dir.path().join("gen_a/stale.ts"), generated).unwrap();

    // The first block's module changes, and the second block's output directory is a file, so
    // that block resolves but cannot be written.
    write_query(dir.path(), "qa/users.sql", &USERS_SQL.replace("GetUser", "FetchUser"));
    std::fs::remove_dir_all(dir.path().join("gen_b")).unwrap();
    std::fs::write(dir.path().join("gen_b"), "not a directory").unwrap();
    let output = run("generate", &config_path);

    let text = combined_output(&output);
    assert!(
        !output.status.success(),
        "an output directory that is a file must fail: {text}"
    );
    assert!(
        text.contains("failed to create output dir"),
        "the failure must be the later block's write: {text}"
    );
    assert!(
        read(dir.path(), "gen_a/users.ts").contains("export async function fetchUser("),
        "the first block must have been written before the failure"
    );
    assert!(
        dir.path().join("gen_a/stale.ts").exists(),
        "a run that failed midway must not delete anything"
    );
}

#[test]
fn check_rejects_two_blocks_claiming_one_shared_module_on_a_clean_checkout() {
    let dir = TempDir::new().unwrap();
    write_query(dir.path(), "qa/users.sql", USERS_SQL);
    write_query(dir.path(), "qb/invoices.sql", INVOICES_SQL);
    let config_path = write_blocks(
        dir.path(),
        &[
            per_file_block("first", "qa", "gen"),
            per_file_block("second", "qb", "gen"),
        ],
    );

    let output = run("check", &config_path);

    let text = combined_output(&output);
    assert!(!output.status.success(), "check must reject the clash: {text}");
    assert!(text.contains("[first] target 'typescript-pg'"), "{text}");
    assert!(text.contains("[second] target 'typescript-pg'"), "{text}");
    assert!(text.contains("both write"), "{text}");
    assert!(text.contains("_common.ts"), "{text}");
}

#[test]
fn a_destination_clash_in_a_later_block_writes_nothing() {
    let dir = TempDir::new().unwrap();
    write_query(dir.path(), "qa/users.sql", USERS_SQL);
    write_query(dir.path(), "qb/invoices.sql", INVOICES_SQL);
    write_query(dir.path(), "qc/more_invoices.sql", INVOICES_SQL);
    let config_path = write_blocks(
        dir.path(),
        &[
            per_file_block("first", "qa", "gen_a"),
            per_file_block("second", "qb", "gen_b"),
            per_file_block("third", "qc", "gen_b"),
        ],
    );

    let output = run("generate", &config_path);

    let text = combined_output(&output);
    assert!(!output.status.success(), "{text}");
    assert!(text.contains("[second] target 'typescript-pg'"), "{text}");
    assert!(text.contains("[third] target 'typescript-pg'"), "{text}");
    assert!(text.contains("both write"), "{text}");
    for untouched in ["gen_a", "gen_b"] {
        assert!(
            !dir.path().join(untouched).exists(),
            "{untouched} must not exist: a clash found in a later block aborts before any write"
        );
    }
}

#[test]
fn a_misconfigured_target_in_a_later_block_writes_nothing() {
    let dir = TempDir::new().unwrap();
    write_query(dir.path(), "qa/users.sql", USERS_SQL);
    write_query(dir.path(), "qb/invoices.sql", INVOICES_SQL);
    let broken = per_file_block("second", "qb", "gen_b").replace("per_file", "per_dir");
    let config_path = write_blocks(dir.path(), &[per_file_block("first", "qa", "gen_a"), broken]);

    let output = run("generate", &config_path);

    let text = combined_output(&output);
    assert!(!output.status.success(), "{text}");
    assert!(text.contains("output_layout must be"), "{text}");
    assert!(!dir.path().join("gen_a").exists(), "nothing may be written: {text}");
}

#[test]
fn cleanup_keeps_a_module_another_target_wrote_under_a_different_spelling_of_its_directory() {
    let dir = TempDir::new().unwrap();
    write_query(dir.path(), "qa/users.sql", USERS_SQL);
    write_query(dir.path(), "qb/invoices.sql", INVOICES_SQL);
    let config_path = write_blocks(
        dir.path(),
        &[
            per_file_block("first", "qa", "gen"),
            per_file_block("second", "qb", "gen/sub/../other"),
        ],
    );

    generate_ok(&config_path);

    assert!(dir.path().join("gen/users.ts").exists());
    assert!(
        dir.path().join("gen/other/invoices.ts").exists(),
        "the module the second block just wrote must not be cleaned up as stale"
    );
    assert!(dir.path().join("gen/other/_common.ts").exists());
}

#[test]
fn per_file_cleanup_leaves_node_modules_and_other_engines_output_alone() {
    let dir = TempDir::new().unwrap();
    let config_path = per_file_project(dir.path());
    generate_ok(&config_path);
    let generated = read(dir.path(), "gen/users.ts");
    let other_engine = generated.replace("engine=postgresql", "engine=mysql");
    assert_ne!(other_engine, generated, "the header must name the engine");
    for (relative, content) in [
        ("gen/stale.ts", generated.as_str()),
        ("gen/node_modules/pkg/copy.ts", generated.as_str()),
        ("gen/other_project/users.ts", other_engine.as_str()),
    ] {
        write_query(dir.path(), relative, content);
    }

    generate_ok(&config_path);

    assert!(!dir.path().join("gen/stale.ts").exists());
    assert!(dir.path().join("gen/node_modules/pkg/copy.ts").exists());
    assert!(dir.path().join("gen/other_project/users.ts").exists());
}

#[test]
fn per_file_layout_with_zod_imports_an_enum_exported_as_type_and_value_once() {
    let dir = TempDir::new().unwrap();
    let by_status = "-- @name ListByStatus\n-- @returns :many\n\
                     SELECT id, status FROM invoices WHERE status = $1;\n";
    let overdue = by_status.replace("ListByStatus", "ListOverdue");
    let config_path = write_project(
        dir.path(),
        &[("queries/invoices.sql", by_status), ("queries/overdue.sql", &overdue)],
        "typescript-pg",
        "output_layout = \"per_file\"\nrow_type = \"zod\"\n",
    );
    generate_ok(&config_path);

    let common = read(dir.path(), "gen/_common.ts");
    assert!(common.contains("export const InvoiceStatus = {"), "{common}");
    assert!(common.contains("export type InvoiceStatus = "), "{common}");
    for module in ["gen/invoices.ts", "gen/overdue.ts"] {
        let text = read(dir.path(), module);
        let import = text
            .lines()
            .find(|line| line.starts_with("import") && line.contains("./_common.js"))
            .unwrap_or_else(|| panic!("{module} must import from the shared module: {text}"));
        let names: Vec<&str> = import
            .split(['{', '}'])
            .nth(1)
            .unwrap()
            .split(',')
            .map(str::trim)
            .collect();
        let enum_entries = names.iter().filter(|name| **name == "InvoiceStatus").count();
        assert_eq!(enum_entries, 1, "{import}");
        assert!(!names.contains(&"type InvoiceStatus"), "{import}");
    }
}

#[test]
fn two_blocks_naming_one_directory_by_different_paths_are_rejected() {
    for second_output in ["gen/sub/..", "gen/./", "gen/nowhere/.."] {
        let dir = TempDir::new().unwrap();
        std::fs::create_dir_all(dir.path().join("gen/sub")).unwrap();
        write_query(dir.path(), "qa/users.sql", USERS_SQL);
        write_query(dir.path(), "qb/invoices.sql", INVOICES_SQL);
        let config_path = write_blocks(
            dir.path(),
            &[
                per_file_block("first", "qa", "gen"),
                per_file_block("second", "qb", second_output),
            ],
        );

        let output = run("generate", &config_path);

        let text = combined_output(&output);
        assert!(!output.status.success(), "{second_output}: {text}");
        assert!(text.contains("both write"), "{second_output}: {text}");
    }
}

#[test]
fn regenerating_keeps_a_file_that_only_mentions_a_partial_provenance_header() {
    let dir = TempDir::new().unwrap();
    let config_path = per_file_project(dir.path());
    generate_ok(&config_path);
    let partial = "// scythe:provenance backend=typescript-pg engine=postgresql\nexport const mine = 1;\n";
    std::fs::write(dir.path().join("gen/notes.ts"), partial).unwrap();

    generate_ok(&config_path);

    assert_eq!(read(dir.path(), "gen/notes.ts"), partial);
}

#[test]
fn check_reports_the_stale_module_a_moved_query_file_leaves_behind() {
    let dir = TempDir::new().unwrap();
    let config_path = per_file_project(dir.path());
    generate_ok(&config_path);
    check_ok(&config_path);

    std::fs::rename(
        dir.path().join("queries/billing/invoices.sql"),
        dir.path().join("queries/invoices.sql"),
    )
    .unwrap();
    let output = run("check", &config_path);

    let text = combined_output(&output);
    assert!(!output.status.success(), "a stale module must fail check: {text}");
    assert!(
        text.lines().any(|line| line.contains("SC-PRV08")
            && line.contains("stale generated module")
            && line.contains("billing")),
        "SC-PRV08 must name the module left at the old path: {text}"
    );

    generate_ok(&config_path);
    assert!(!dir.path().join("gen/billing/invoices.ts").exists());
    assert!(dir.path().join("gen/invoices.ts").exists());
    check_ok(&config_path);
}

#[test]
fn check_is_clean_when_nothing_was_generated_yet() {
    let dir = TempDir::new().unwrap();
    let config_path = per_file_project(dir.path());

    check_ok(&config_path);
}

#[test]
fn check_reports_modules_whose_query_files_swapped_contents() {
    let dir = TempDir::new().unwrap();
    let config_path = per_file_project(dir.path());
    generate_ok(&config_path);
    check_ok(&config_path);

    let users = read(dir.path(), "queries/users.sql");
    let invoices = read(dir.path(), "queries/billing/invoices.sql");
    write_query(dir.path(), "queries/users.sql", &invoices);
    write_query(dir.path(), "queries/billing/invoices.sql", &users);
    let output = run("check", &config_path);

    let text = combined_output(&output);
    assert!(!output.status.success(), "swapped query files must fail check: {text}");
    for module in ["users.ts", "invoices.ts"] {
        assert!(
            text.lines()
                .any(|line| line.contains("SC-PRV08") && line.contains("query drift") && line.contains(module)),
            "SC-PRV08 must name {module}: {text}"
        );
    }

    generate_ok(&config_path);
    assert!(read(dir.path(), "gen/users.ts").contains("export async function listInvoices("));
    check_ok(&config_path);
}

#[test]
fn per_file_modules_do_not_import_a_shared_type_they_only_use_as_a_property_key() {
    let dir = TempDir::new().unwrap();
    let odd = "-- @name GetOdd\n-- @returns :one\nSELECT 1 AS \"UserRow\" FROM users WHERE id = $1;\n";
    let config_path = write_project(
        dir.path(),
        &[("queries/users.sql", USERS_SQL), ("queries/odd.sql", odd)],
        "typescript-pg",
        "output_layout = \"per_file\"\n",
    );

    generate_ok(&config_path);

    let module = read(dir.path(), "gen/odd.ts");
    assert!(
        module.contains("\tUserRow:"),
        "the column stays a property key: {module}"
    );
    assert!(
        !module.contains("_common.js"),
        "a property key is no reference to the shared type: {module}"
    );
}

const COMPOSITE_SCHEMA_SQL: &str = "\
CREATE TYPE address AS (street TEXT, city TEXT);
CREATE TABLE users (id INT PRIMARY KEY, addr address);
";

#[test]
fn a_named_row_may_not_share_its_name_with_a_composite_type() {
    let cases = [
        ("-- @row Address\n", "", true),
        ("-- @row Address\n", "output_layout = \"per_file\"\n", true),
        ("", "", false),
        ("", "output_layout = \"per_file\"\n", false),
    ];
    for (row_annotation, gen_options, is_rejected) in cases {
        let dir = TempDir::new().unwrap();
        let query = format!(
            "-- @name GetUserAddress\n-- @returns :one\n{row_annotation}SELECT addr FROM users WHERE id = $1;\n"
        );
        let config_path = write_project(
            dir.path(),
            &[("queries/users.sql", &query)],
            "typescript-pg",
            gen_options,
        );
        std::fs::write(dir.path().join("schema.sql"), COMPOSITE_SCHEMA_SQL).unwrap();

        let output = run("generate", &config_path);

        let text = combined_output(&output);
        let label = format!("{row_annotation:?} / {gen_options:?}: {text}");
        assert_eq!(!output.status.success(), is_rejected, "{label}");
        if is_rejected {
            assert!(text.contains("named 'Address' with different bodies"), "{label}");
        }
    }
}

#[test]
fn a_named_row_may_not_shadow_a_name_the_driver_import_brings_in() {
    let dir = TempDir::new().unwrap();
    let query = USERS_SQL.replace("UserRow", "PoolClient");
    let config_path = write_project(dir.path(), &[("queries/users.sql", &query)], "typescript-pg", "");

    let output = run("generate", &config_path);

    let text = combined_output(&output);
    assert!(!output.status.success(), "{text}");
    assert!(text.contains("@row 'PoolClient'"), "{text}");
    assert!(text.contains("already imports or declares"), "{text}");
}

#[test]
fn a_zod_row_schema_may_not_share_its_name_with_a_query_function() {
    let queries = "\
-- @name GetUser
-- @returns :one
-- @row foo
SELECT id, email FROM users WHERE id = $1;

-- @name FooSchema
-- @returns :one
SELECT id FROM users WHERE id = $1;
";
    for (gen_options, is_rejected) in [("row_type = \"zod\"\n", true), ("", false)] {
        let dir = TempDir::new().unwrap();
        let config_path = write_project(
            dir.path(),
            &[("queries/users.sql", queries)],
            "typescript-pg",
            gen_options,
        );

        let output = run("generate", &config_path);

        let text = combined_output(&output);
        assert_eq!(!output.status.success(), is_rejected, "{gen_options:?}: {text}");
        if is_rejected {
            assert!(text.contains("named 'fooSchema' with different bodies"), "{text}");
        }
    }
}

const JSON_SCHEMA_SQL: &str = "CREATE TABLE events (id INT PRIMARY KEY, payload JSONB NOT NULL, tags JSONB);";

const JSON_EVENTS_SQL: &str = "\
-- @name GetEvent
-- @returns :one
-- @json payload = SourceThread
SELECT id, payload FROM events WHERE id = $1;

-- @name ListEvents
-- @returns :many
-- @json payload = SourceThread
-- @json tags = Array<Label>
SELECT id, payload, tags FROM events;

-- @name CreateEvent
-- @returns :exec
-- @json $2 = models.Payload
INSERT INTO events (id, payload) VALUES ($1, $2);

-- @name SetTags
-- @returns :exec
-- @json $2 = Record<string, Label>[]
UPDATE events SET tags = $2 WHERE id = $1;
";

/// A project like [`write_project`] whose schema holds a JSONB table.
fn write_json_project(dir: &Path, files: &[(&str, &str)], backend: &str, gen_options: &str) -> std::path::PathBuf {
    let config_path = write_project(dir, files, backend, gen_options);
    std::fs::write(dir.join("schema.sql"), JSON_SCHEMA_SQL).unwrap();
    config_path
}

#[test]
fn json_types_import_names_every_referenced_json_type_once_in_sorted_order() {
    let dir = TempDir::new().unwrap();
    let config_path = write_json_project(
        dir.path(),
        &[("queries/events.sql", JSON_EVENTS_SQL)],
        "typescript-pg",
        "json_types_import = \"../types/json\"\n",
    );

    generate_ok(&config_path);

    let queries = read(dir.path(), "gen/queries.ts");
    assert_eq!(
        queries
            .matches("import type { Label, SourceThread, models } from \"../types/json\";")
            .count(),
        1,
        "{queries}"
    );
    assert_eq!(queries.matches("from \"../types/json\"").count(), 1, "{queries}");
    check_ok(&config_path);
}

#[test]
fn json_types_import_is_omitted_when_no_query_references_a_json_type() {
    let dir = TempDir::new().unwrap();
    let config_path = write_json_project(
        dir.path(),
        &[(
            "queries/events.sql",
            "-- @name GetEvent\n-- @returns :one\nSELECT id FROM events WHERE id = $1;\n",
        )],
        "typescript-pg",
        "json_types_import = \"../types/json\"\n",
    );

    generate_ok(&config_path);

    assert!(!read(dir.path(), "gen/queries.ts").contains("../types/json"));
}

#[test]
fn json_types_import_is_omitted_for_built_in_types_only() {
    let dir = TempDir::new().unwrap();
    let config_path = write_json_project(
        dir.path(),
        &[(
            "queries/events.sql",
            "-- @name GetEvent\n-- @returns :one\n-- @json payload = Array<string>\nSELECT id, payload FROM events WHERE id = $1;\n",
        )],
        "typescript-pg",
        "json_types_import = \"../types/json\"\n",
    );

    generate_ok(&config_path);

    assert!(!read(dir.path(), "gen/queries.ts").contains("../types/json"));
}

#[test]
fn json_types_import_without_the_option_emits_no_import() {
    let dir = TempDir::new().unwrap();
    let config_path = write_json_project(
        dir.path(),
        &[("queries/events.sql", JSON_EVENTS_SQL)],
        "typescript-pg",
        "",
    );

    generate_ok(&config_path);

    assert!(!read(dir.path(), "gen/queries.ts").contains("import type { Label"));
}

#[test]
fn json_types_import_reports_options_drift_when_the_option_is_added() {
    let dir = TempDir::new().unwrap();
    let config_path = write_json_project(
        dir.path(),
        &[("queries/events.sql", JSON_EVENTS_SQL)],
        "typescript-pg",
        "",
    );
    generate_ok(&config_path);
    append_to_config(&config_path, "json_types_import = \"../types/json\"");

    let output = run("check", &config_path);

    let text = combined_output(&output);
    assert!(!output.status.success(), "{text}");
    assert!(
        text.lines()
            .any(|line| line.contains("SC-PRV11") && line.contains("queries.ts")),
        "SC-PRV11 must name queries.ts: {text}"
    );
}

#[test]
fn json_types_import_ignores_whitespace_around_the_specifier_in_the_options_fingerprint() {
    let dir = TempDir::new().unwrap();
    let config_path = write_json_project(
        dir.path(),
        &[("queries/events.sql", JSON_EVENTS_SQL)],
        "typescript-pg",
        "json_types_import = \" ../types/json \"\n",
    );
    generate_ok(&config_path);
    let config = std::fs::read_to_string(&config_path).unwrap();
    std::fs::write(&config_path, config.replace(" ../types/json ", "../types/json")).unwrap();

    check_ok(&config_path);
    assert!(read(dir.path(), "gen/queries.ts").contains("from \"../types/json\";"));
}

#[test]
fn json_types_import_in_per_file_modules_is_rebased_and_limited_to_the_types_each_module_uses() {
    let dir = TempDir::new().unwrap();
    let config_path = write_json_project(
        dir.path(),
        &[
            ("queries/top.sql", JSON_EVENTS_SQL),
            (
                "queries/a/deep.sql",
                "-- @name GetOther\n-- @returns :one\n-- @json payload = Other\nSELECT id, payload FROM events WHERE id = $1;\n",
            ),
        ],
        "typescript-pg",
        "output_layout = \"per_file\"\njson_types_import = \"../types/json\"\n",
    );

    generate_ok(&config_path);

    let top = read(dir.path(), "gen/top.ts");
    assert!(
        top.contains("import type { Label, SourceThread, models } from \"../types/json\";"),
        "{top}"
    );
    let deep = read(dir.path(), "gen/a/deep.ts");
    assert!(
        deep.contains("import type { Other } from \"../../types/json\";"),
        "{deep}"
    );
    check_ok(&config_path);
}

#[test]
fn json_types_import_is_rejected_where_it_cannot_be_honoured() {
    for backend in ["rust-sqlx", "javascript-pg"] {
        let dir = TempDir::new().unwrap();
        let config_path = write_json_project(
            dir.path(),
            &[("queries/events.sql", JSON_EVENTS_SQL)],
            backend,
            "json_types_import = \"../types/json\"\n",
        );

        let output = run("generate", &config_path);

        let text = combined_output(&output);
        assert!(!output.status.success(), "{backend}: {text}");
        assert!(
            text.contains(&format!("backend '{backend}' does not support json_types_import")),
            "{backend}: {text}"
        );
    }
}

#[test]
fn json_types_import_rejects_an_empty_value() {
    let dir = TempDir::new().unwrap();
    let config_path = write_json_project(
        dir.path(),
        &[("queries/events.sql", JSON_EVENTS_SQL)],
        "typescript-pg",
        "json_types_import = \"\"\n",
    );

    let output = run("generate", &config_path);

    let text = combined_output(&output);
    assert!(!output.status.success(), "{text}");
    assert!(
        text.contains("json_types_import must be a non-empty module specifier"),
        "{text}"
    );
}

const SHARED_JSON_ROW_SQL: &str = "\
-- @name GetEvent
-- @returns :one
-- @row EventRow
-- @json payload = Payload
SELECT id, payload FROM events WHERE id = $1;

-- @name FindEvent
-- @returns :one
-- @row EventRow
-- @json payload = Payload
SELECT id, payload FROM events WHERE id = $1 LIMIT 1;
";

#[test]
fn json_types_import_in_the_shared_module_covers_a_named_row_type_holding_a_json_type() {
    let dir = TempDir::new().unwrap();
    let config_path = write_json_project(
        dir.path(),
        &[("queries/events.sql", SHARED_JSON_ROW_SQL)],
        "typescript-pg",
        "output_layout = \"per_file\"\njson_types_import = \"../types/json\"\n",
    );

    generate_ok(&config_path);

    let common = read(dir.path(), "gen/_common.ts");
    assert_eq!(
        common
            .matches("import type { Payload } from \"../types/json\";")
            .count(),
        1,
        "{common}"
    );
    assert!(common.contains("export interface EventRow {"), "{common}");
    let events = read(dir.path(), "gen/events.ts");
    assert!(!events.contains("../types/json"), "{events}");
    check_ok(&config_path);
}

#[test]
fn json_types_import_works_with_zod_row_types() {
    let dir = TempDir::new().unwrap();
    let config_path = write_json_project(
        dir.path(),
        &[("queries/events.sql", JSON_EVENTS_SQL)],
        "typescript-pg",
        "row_type = \"zod\"\njson_types_import = \"../types/json\"\n",
    );

    generate_ok(&config_path);

    let queries = read(dir.path(), "gen/queries.ts");
    assert_eq!(
        queries
            .matches("import type { Label, SourceThread, models } from \"../types/json\";")
            .count(),
        1,
        "{queries}"
    );
    check_ok(&config_path);
}

#[test]
fn json_types_import_specifiers_are_rebased_or_kept_by_their_form() {
    let nested = "-- @name GetOther\n-- @returns :one\n-- @json payload = Other\nSELECT id, payload FROM events WHERE id = $1;\n";
    let top =
        "-- @name GetTop\n-- @returns :one\n-- @json payload = Top\nSELECT id, payload FROM events WHERE id = $1;\n";
    for (specifier, top_specifier, nested_specifier) in [
        ("./json", "./json", "../json"),
        (".", ".", ".."),
        ("..", "..", "../.."),
        ("../types/json.js", "../types/json.js", "../../types/json.js"),
        ("/abs/types/json", "/abs/types/json", "/abs/types/json"),
        ("@app/types", "@app/types", "@app/types"),
    ] {
        let dir = TempDir::new().unwrap();
        let config_path = write_json_project(
            dir.path(),
            &[("queries/top.sql", top), ("queries/a/deep.sql", nested)],
            "typescript-pg",
            &format!("output_layout = \"per_file\"\njson_types_import = \"{specifier}\"\n"),
        );

        generate_ok(&config_path);

        let top_module = read(dir.path(), "gen/top.ts");
        assert!(
            top_module.contains(&format!("import type {{ Top }} from \"{top_specifier}\";")),
            "{specifier}: {top_module}"
        );
        let nested_module = read(dir.path(), "gen/a/deep.ts");
        assert!(
            nested_module.contains(&format!("import type {{ Other }} from \"{nested_specifier}\";")),
            "{specifier}: {nested_module}"
        );
        check_ok(&config_path);
    }
}

#[test]
fn json_types_import_covers_a_json_typed_type_annotation() {
    let dir = TempDir::new().unwrap();
    let config_path = write_json_project(
        dir.path(),
        &[(
            "queries/events.sql",
            "-- @name GetEvent\n-- @returns :one\n-- @type payload = json_typed<models.Payload>\nSELECT id, payload FROM events WHERE id = $1;\n",
        )],
        "typescript-pg",
        "json_types_import = \"../types/json\"\n",
    );

    generate_ok(&config_path);

    assert!(read(dir.path(), "gen/queries.ts").contains("import type { models } from \"../types/json\";"));
}

#[test]
fn json_types_import_skips_neutral_names_and_typescript_globals() {
    let dir = TempDir::new().unwrap();
    let config_path = write_json_project(
        dir.path(),
        &[(
            "queries/events.sql",
            "-- @name GetEvent\n-- @returns :one\n-- @json payload = Awaited<Record<string, Uppercase<string>>>\nSELECT id, payload FROM events WHERE id = $1;\n",
        )],
        "typescript-pg",
        "json_types_import = \"../types/json\"\n",
    );

    generate_ok(&config_path);

    assert!(!read(dir.path(), "gen/queries.ts").contains("../types/json"));
}

#[test]
fn a_json_type_named_like_an_enum_of_the_module_is_rejected_with_a_rename_hint() {
    let dir = TempDir::new().unwrap();
    let config_path = write_project(
        dir.path(),
        &[(
            "queries/events.sql",
            "-- @name GetEvent\n-- @returns :one\n-- @json payload = InvoiceStatus\nSELECT id, status, payload FROM events WHERE id = $1;\n",
        )],
        "typescript-pg",
        "json_types_import = \"../types/json\"\n",
    );
    std::fs::write(
        dir.path().join("schema.sql"),
        "CREATE TYPE invoice_status AS ENUM ('open', 'paid');\n\
         CREATE TABLE events (id INT PRIMARY KEY, status invoice_status NOT NULL, payload JSONB NOT NULL);",
    )
    .unwrap();

    let output = run("generate", &config_path);

    let text = combined_output(&output);
    assert!(!output.status.success(), "{text}");
    assert!(text.contains("the @json type 'InvoiceStatus'"), "{text}");
    assert!(text.contains("rename"), "{text}");
}

#[test]
fn a_json_type_named_like_a_driver_import_is_rejected_with_a_rename_hint() {
    let dir = TempDir::new().unwrap();
    let config_path = write_json_project(
        dir.path(),
        &[(
            "queries/events.sql",
            "-- @name GetEvent\n-- @returns :one\n-- @json payload = PoolClient\nSELECT id, payload FROM events WHERE id = $1;\n",
        )],
        "typescript-pg",
        "json_types_import = \"../types/json\"\n",
    );

    let output = run("generate", &config_path);

    let text = combined_output(&output);
    assert!(!output.status.success(), "{text}");
    assert!(text.contains("the @json type 'PoolClient'"), "{text}");
    assert!(text.contains("rename"), "{text}");
}

#[test]
fn a_json_type_named_like_a_shared_module_declaration_is_rejected_in_per_file_modules() {
    let dir = TempDir::new().unwrap();
    let shared_row = "-- @name GetEvent\n-- @returns :one\n-- @row EventRow\nSELECT id FROM events WHERE id = $1;\n\n\
                      -- @name FindEvent\n-- @returns :one\n-- @row EventRow\nSELECT id FROM events WHERE id = $1 LIMIT 1;\n";
    let json_user = "-- @name GetPayload\n-- @returns :one\n-- @json payload = EventRow\nSELECT id, payload FROM events WHERE id = $1;\n\n\
                     -- @name ListEvents\n-- @returns :many\n-- @row EventRow\nSELECT id FROM events;\n";
    let config_path = write_json_project(
        dir.path(),
        &[("queries/a.sql", shared_row), ("queries/b.sql", json_user)],
        "typescript-pg",
        "output_layout = \"per_file\"\njson_types_import = \"../types/json\"\n",
    );

    let output = run("generate", &config_path);

    let text = combined_output(&output);
    assert!(!output.status.success(), "{text}");
    assert!(text.contains("the @json type 'EventRow'"), "{text}");
    assert!(text.contains("rename"), "{text}");
}

#[test]
fn a_json_typed_type_annotation_that_is_not_a_type_name_is_rejected() {
    let dir = TempDir::new().unwrap();
    let config_path = write_json_project(
        dir.path(),
        &[(
            "queries/events.sql",
            "-- @name GetEvent\n-- @returns :one\n-- @type payload = json_typed<typeof thing>\nSELECT id, payload FROM events WHERE id = $1;\n",
        )],
        "typescript-pg",
        "json_types_import = \"../types/json\"\n",
    );

    let output = run("generate", &config_path);

    let text = combined_output(&output);
    assert!(!output.status.success(), "{text}");
    assert!(
        text.contains("the json_typed<...> argument must be a type name"),
        "{text}"
    );
}

#[test]
fn a_json_typed_type_annotation_in_any_spelling_is_accepted_without_json_types_import() {
    let dir = TempDir::new().unwrap();
    let config_path = write_json_project(
        dir.path(),
        &[(
            "queries/events.sql",
            "-- @name GetEvent\n-- @returns :one\n-- @type payload = json_typed<Payload | null>\nSELECT id, payload FROM events WHERE id = $1;\n",
        )],
        "typescript-pg",
        "",
    );

    generate_ok(&config_path);

    assert!(read(dir.path(), "gen/queries.ts").contains("Payload | null"));
}
