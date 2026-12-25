//! `scythe plan` and `scythe apply` up to where they would need a database.

use assert_cmd::Command;
use assert_cmd::assert::Assert;
use tempfile::TempDir;

fn scythe(dir: &TempDir, args: &[&str]) -> Assert {
    Command::cargo_bin("scythe")
        .unwrap()
        .current_dir(dir.path())
        .env_remove("DATABASE_URL")
        .env_remove("SCYTHE_DATABASE_URL")
        .env_remove("SCYTHE_SHADOW_DATABASE_URL")
        .env_remove("PGHOST")
        .env_remove("PGDATABASE")
        .args(args)
        .assert()
}

fn stderr(assert: &Assert) -> String {
    String::from_utf8_lossy(&assert.get_output().stderr).into_owned()
}

fn project(block: &str) -> TempDir {
    let dir = TempDir::new().unwrap();
    std::fs::write(dir.path().join("schema.sql"), "CREATE TABLE t (id integer);\n").unwrap();
    std::fs::write(
        dir.path().join("scythe.toml"),
        format!("[scythe]\nversion = \"1\"\n\n[[sql]]\nname = \"main\"\nqueries = [\"q.sql\"]\n{block}"),
    )
    .unwrap();
    dir
}

#[test]
fn usage_errors_of_plan_and_apply_exit_1_as_2_means_pending_or_refused() {
    let dir = TempDir::new().unwrap();
    for args in [&["plan", "--no-such-flag"][..], &["apply"][..]] {
        scythe(&dir, args).code(1);
    }
    scythe(&dir, &["plan", "--help"]).code(0);
}

#[test]
fn plan_refuses_a_block_that_does_not_declare_the_whole_database() {
    let cases = [
        ("engine = \"mysql\"\nschema = [\"schema.sql\"]\n", "PostgreSQL only"),
        (
            "engine = \"postgresql\"\nschema = [\"schema.sql\"]\nschema_external = [\"other.sql\"]\n",
            "schema_external",
        ),
        (
            "engine = \"postgresql\"\nschema = [\"schema.sql\"]\nmigration_format = \"dbmate\"\n",
            "does not read as a schema",
        ),
    ];
    for (block, expected) in cases {
        let dir = project(block);

        let assert = scythe(&dir, &["plan", "--database-url", "postgres://localhost/db"]).code(1);

        let message = stderr(&assert);
        assert!(message.contains(expected), "{block}: {message}");
    }
}

#[test]
fn plan_needs_a_shadow_server() {
    let dir = project("engine = \"postgresql\"\nschema = [\"schema.sql\"]\n");

    let assert = scythe(&dir, &["plan", "--database-url", "postgres://localhost/db"]).code(1);

    let message = stderr(&assert);
    assert!(message.contains("SCYTHE_SHADOW_DATABASE_URL"), "{message}");
}

#[test]
fn apply_refuses_a_file_that_is_not_a_plan_of_this_format() {
    let dir = TempDir::new().unwrap();
    std::fs::write(dir.path().join("plan.json"), "{\"format_version\": 2}").unwrap();

    let assert = scythe(
        &dir,
        &["apply", "plan.json", "--database-url", "postgres://localhost/db"],
    )
    .code(1);

    let message = stderr(&assert);
    assert!(message.contains("format version 2"), "{message}");
}

#[test]
fn apply_help_says_that_a_plan_is_trusted_input() {
    let dir = TempDir::new().unwrap();

    let assert = scythe(&dir, &["apply", "--help"]).code(0);

    let help = String::from_utf8_lossy(&assert.get_output().stdout).into_owned();
    assert!(help.contains("trusted input"), "{help}");
}

#[test]
fn a_named_config_that_does_not_exist_is_an_error_not_a_fallback() {
    let dir = project("engine = \"postgresql\"\nschema = [\"schema.sql\"]\n");
    std::fs::write(
        dir.path().join("plan.json"),
        "{\"format_version\":1,\"server_major\":17,\"options\":{\"schemas\":[],\"grants\":false,\"ownership\":false},\
         \"fingerprint\":\"\",\"session\":[],\"steps\":[],\"unsupported\":[]}",
    )
    .unwrap();

    for args in [
        &["apply", "plan.json", "--config", "typo.toml"][..],
        &["plan", "schema.sql", "--config", "typo.toml"][..],
    ] {
        let assert = scythe(&dir, &[args, &["--database-url", "postgres://localhost:1/db"]].concat()).code(1);

        let message = stderr(&assert);
        assert!(message.contains("config 'typo.toml' does not exist"), "{message}");
    }
}

#[test]
fn a_config_syntax_error_does_not_print_the_line_it_is_on() {
    let dir = TempDir::new().unwrap();
    std::fs::write(
        dir.path().join("scythe.toml"),
        "[inspect]\ndatabase_url = \"postgres://u:s3cret-not-printed@h/db\n",
    )
    .unwrap();

    let assert = scythe(&dir, &["plan"]).code(1);

    let message = stderr(&assert);
    assert!(message.contains("line 2"), "{message}");
    assert!(!message.contains("s3cret-not-printed"), "{message}");
}

#[test]
fn a_config_type_error_does_not_print_the_value_it_is_about() {
    let dir = TempDir::new().unwrap();
    std::fs::write(
        dir.path().join("scythe.toml"),
        "inspect = \"postgres://u:s3cret-not-printed@h/db\"\n\n[[sql]]\nname = \"main\"\nengine = \"postgresql\"\n\
         schema = [\"schema.sql\"]\n",
    )
    .unwrap();

    for args in [&["plan"][..], &["plan", "schema.sql"][..]] {
        let assert = scythe(&dir, args).code(1);

        let message = stderr(&assert);
        assert!(message.contains("scythe.toml"), "{message}");
        assert!(!message.contains("s3cret-not-printed"), "{message}");
    }
}

#[test]
fn a_config_type_error_in_a_block_does_not_print_the_value_it_is_about() {
    let dir = TempDir::new().unwrap();
    std::fs::write(
        dir.path().join("scythe.toml"),
        "[[sql]]\nname = \"main\"\nengine = \"postgresql\"\nschema = \"postgres://u:s3cret-not-printed@h/db\"\n",
    )
    .unwrap();

    let assert = scythe(&dir, &["plan"]).code(1);

    let message = stderr(&assert);
    assert!(message.contains("scythe.toml"), "{message}");
    assert!(!message.contains("s3cret-not-printed"), "{message}");
}

#[test]
fn apply_refuses_with_exit_2_a_plan_with_other_session_settings() {
    let dir = TempDir::new().unwrap();
    std::fs::write(
        dir.path().join("plan.json"),
        "{\"format_version\":1,\"server_major\":17,\"options\":{\"schemas\":[],\"grants\":false,\"ownership\":false},\
         \"fingerprint\":\"\",\"session\":[\"DROP TABLE t\"],\"steps\":[],\"unsupported\":[]}",
    )
    .unwrap();

    let assert = scythe(
        &dir,
        &["apply", "plan.json", "--database-url", "postgres://localhost:1/db"],
    )
    .code(2);

    let message = stderr(&assert);
    assert!(message.contains("session settings"), "{message}");
}

#[test]
fn a_bad_plan_section_is_an_error_that_does_not_print_the_config() {
    for (section, expected) in [
        ("schema = [\"app\"]", "unknown key `schema`"),
        ("grants = \"s3cret-not-printed\"", "`grants` has to be true or false"),
        ("schemas = \"s3cret-not-printed\"", "`schemas` has to be a list"),
        (
            "history_tables = [\"s3cret-not-printed\"]",
            "`history_tables` takes `name` or `schema.name`",
        ),
        ("allow_destructive = true", "unknown key `allow_destructive`"),
    ] {
        let dir = project("engine = \"postgresql\"\nschema = [\"schema.sql\"]\n");
        let config = std::fs::read_to_string(dir.path().join("scythe.toml")).unwrap();
        std::fs::write(
            dir.path().join("scythe.toml"),
            format!(
                "{config}\n[inspect]\ndatabase_url = \"postgres://u:s3cret-not-printed@localhost/db\"\n\n[plan]\n{section}\n"
            ),
        )
        .unwrap();

        let assert = scythe(&dir, &["plan"]).code(1);

        let message = stderr(&assert);
        assert!(message.contains("invalid [plan]"), "{section}: {message}");
        assert!(message.contains(expected), "{section}: {message}");
        assert!(!message.contains("s3cret-not-printed"), "{section}: {message}");
    }
}

#[test]
fn ownership_from_the_config_is_refused_on_the_targets_own_server() {
    let dir = project("engine = \"postgresql\"\nschema = [\"schema.sql\"]\n\n[plan]\nownership = true\n");

    let assert = scythe(
        &dir,
        &[
            "plan",
            "--database-url",
            "postgres://localhost:1/db",
            "--shadow-url",
            "postgres://localhost:1/db",
            "--shadow-same-server",
        ],
    )
    .code(1);

    let message = stderr(&assert);
    assert!(message.contains("owners cannot be compared"), "{message}");
}

#[test]
fn a_missing_database_url_names_the_ways_to_give_one() {
    let dir = project("engine = \"postgresql\"\nschema = [\"schema.sql\"]\n");
    std::fs::write(
        dir.path().join("plan.json"),
        "{\"format_version\":1,\"server_major\":17,\"options\":{\"schemas\":[],\"grants\":false,\"ownership\":false},\
         \"fingerprint\":\"\",\"session\":[],\"steps\":[],\"unsupported\":[]}",
    )
    .unwrap();

    for args in [&["apply", "plan.json"][..], &["plan", "schema.sql"][..]] {
        let assert = scythe(&dir, args).code(1);

        let message = stderr(&assert);
        assert!(message.contains("--database-url"), "{message}");
        assert!(!message.contains("positional"), "{message}");
    }
}
