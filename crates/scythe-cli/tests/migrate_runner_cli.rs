//! DB-free CLI tests for `scythe migrate apply|status|baseline|verify`.
//! Everything here fails or returns before a database connection is opened (one test
//! talks to a stub that only answers the TLS request);
//! the live-database scenarios are in `migrate_runner_live.rs`.

use std::fs;
use std::io::{Read, Write};

use assert_cmd::Command;
use assert_cmd::assert::Assert;
use tempfile::TempDir;

fn stderr_of(assert: &Assert) -> String {
    String::from_utf8_lossy(&assert.get_output().stderr).into_owned()
}

fn scythe() -> Command {
    Command::cargo_bin("scythe").expect("scythe binary must exist")
}

fn project(engine: &str) -> (TempDir, String) {
    let dir = TempDir::new().unwrap();
    fs::create_dir(dir.path().join("migrations")).unwrap();
    fs::write(dir.path().join("migrations/001_init.sql"), "CREATE TABLE t (id int);\n").unwrap();
    let config = dir.path().join("scythe.toml");
    fs::write(
        &config,
        format!(
            "[scythe]\nversion = \"1\"\n\n[[sql]]\nname = \"main\"\nengine = \"{engine}\"\n\
             schema = [\"migrations/*.sql\"]\nqueries = [\"q.sql\"]\n"
        ),
    )
    .unwrap();
    let path = config.to_string_lossy().into_owned();
    (dir, path)
}

#[test]
fn help_lists_the_runner_subcommands() {
    let assert = scythe().args(["migrate", "--help"]).assert().success();
    let stdout = String::from_utf8_lossy(&assert.get_output().stdout).into_owned();
    for subcommand in ["apply", "status", "baseline", "verify"] {
        assert!(stdout.contains(subcommand), "missing {subcommand}:\n{stdout}");
    }
}

#[test]
fn help_describes_tls_and_the_status_check_exit_code() {
    let assert = scythe().args(["migrate", "--help"]).assert().success();
    let stdout = String::from_utf8_lossy(&assert.get_output().stdout).into_owned();
    let flattened = stdout.split_whitespace().collect::<Vec<_>>().join(" ");
    assert!(!flattened.contains("without TLS"), "{stdout}");
    assert!(
        flattened.contains("PostgreSQL TLS follows the URL's `sslmode` and `sslrootcert`"),
        "{stdout}"
    );
    assert!(flattened.contains("`status --check` exits 3"), "{stdout}");
}

#[test]
fn each_subcommand_has_help() {
    for subcommand in ["apply", "status", "baseline", "verify"] {
        scythe().args(["migrate", subcommand, "--help"]).assert().success();
    }
}

#[test]
fn unsupported_engine_blocks_are_rejected_before_connecting() {
    let (_dir, config) = project("mssql");
    let assert = scythe()
        .args([
            "migrate",
            "status",
            "--config",
            &config,
            "--database-url",
            "mssql://u@localhost/db",
        ])
        .assert()
        .failure()
        .code(1);
    let stderr = stderr_of(&assert);
    assert!(stderr.contains("does not support engine `mssql`"), "{stderr}");
    assert!(stderr.contains("mysql") && stderr.contains("sqlite"), "{stderr}");
}

#[test]
fn invalid_table_names_are_rejected() {
    let (_dir, config) = project("postgresql");
    let assert = scythe()
        .args(["migrate", "verify", "--config", &config, "--table", "t; DROP TABLE x"])
        .assert()
        .failure()
        .code(1);
    assert!(stderr_of(&assert).contains("invalid --table"));
}

#[test]
fn a_missing_database_url_is_an_operational_failure() {
    let (_dir, config) = project("postgresql");
    let assert = scythe()
        .args(["migrate", "apply", "--dry-run", "--config", &config])
        .env_remove("DATABASE_URL")
        .env_remove("SCYTHE_DATABASE_URL")
        .assert()
        .failure()
        .code(1);
    assert!(
        stderr_of(&assert).contains("no database URL provided"),
        "{}",
        stderr_of(&assert)
    );
}

#[test]
fn a_missing_config_is_an_operational_failure() {
    let assert = scythe()
        .args(["migrate", "status", "--config", "/nonexistent/scythe.toml"])
        .assert()
        .failure()
        .code(1);
    assert!(stderr_of(&assert).contains("failed to read config"));
}

#[test]
fn a_positional_path_still_converts_a_sqlc_project() {
    let dir = TempDir::new().unwrap();
    let assert = scythe()
        .current_dir(dir.path())
        .args(["migrate", "missing-sqlc.yaml"])
        .assert()
        .failure()
        .code(1);
    assert!(
        stderr_of(&assert).contains("config file not found: missing-sqlc.yaml"),
        "{}",
        stderr_of(&assert)
    );
}

#[test]
fn a_bare_migrate_looks_for_the_default_sqlc_config() {
    let dir = TempDir::new().unwrap();
    let assert = scythe()
        .current_dir(dir.path())
        .arg("migrate")
        .assert()
        .failure()
        .code(1);
    assert!(
        stderr_of(&assert).contains("config file not found: sqlc.yaml"),
        "{}",
        stderr_of(&assert)
    );
}

#[test]
fn an_unknown_status_format_is_rejected_before_connecting() {
    let (_dir, config) = project("postgresql");
    let assert = scythe()
        .args(["migrate", "status", "--format", "sarif", "--config", &config])
        .assert()
        .failure()
        .code(1);
    assert!(
        stderr_of(&assert).contains("unknown --format 'sarif' (expected human|json)"),
        "{}",
        stderr_of(&assert)
    );
}

#[test]
fn an_unknown_sslmode_is_reported_without_echoing_the_url() {
    let (_dir, config) = project("postgresql");
    let assert = scythe()
        .args([
            "migrate",
            "status",
            "--config",
            &config,
            "--database-url",
            "postgres://u:hunter2@127.0.0.1:1/db?sslmode=sometimes",
        ])
        .assert()
        .failure()
        .code(1);
    let stderr = stderr_of(&assert);
    assert!(
        stderr.contains("failed to connect to postgres: invalid connection string: unknown sslmode `sometimes`"),
        "{stderr}"
    );
    assert!(!stderr.contains("hunter2"), "{stderr}");
}

#[test]
fn a_url_requiring_tls_negotiates_it_with_the_server() {
    // The PostgreSQL SSLRequest packet: length 8, then the code 80877103.
    const SSL_REQUEST: [u8; 8] = [0, 0, 0, 8, 4, 210, 22, 47];
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut request = [0u8; 8];
        stream.read_exact(&mut request).unwrap();
        stream.write_all(b"N").unwrap();
        request
    });

    let (_dir, config) = project("postgresql");
    let assert = scythe()
        .args([
            "migrate",
            "status",
            "--config",
            &config,
            "--database-url",
            &format!("postgres://u@127.0.0.1:{port}/db?sslmode=require"),
        ])
        .assert()
        .failure()
        .code(1);

    let stderr = stderr_of(&assert);
    assert!(
        stderr.contains("failed to connect to postgres: error performing TLS handshake: server does not support TLS"),
        "{stderr}"
    );
    assert!(!stderr.contains("connects without TLS"), "{stderr}");
    assert_eq!(server.join().unwrap(), SSL_REQUEST);
}

#[test]
fn the_new_flags_are_documented_in_help() {
    for (subcommand, flags) in [
        ("apply", vec!["--allow-out-of-order", "--audit", "--dry-run"]),
        ("verify", vec!["--allow-out-of-order"]),
        ("status", vec!["--format"]),
    ] {
        let assert = scythe().args(["migrate", subcommand, "--help"]).assert().success();
        let stdout = String::from_utf8_lossy(&assert.get_output().stdout).into_owned();
        for flag in flags {
            assert!(stdout.contains(flag), "{subcommand} help lacks {flag}:\n{stdout}");
        }
    }
}
