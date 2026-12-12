//! `scythe snapshot` -- write a live PostgreSQL schema as a DDL file usable as
//! `schema` input, for objects the project's migrations cannot rebuild:
//! extensions, tables another tool creates at run time, objects infrastructure
//! code creates.
//!
//! The DDL is deterministic, so the file can be committed, and `--check` fails
//! when the database no longer matches it.
//!
//! URL precedence is the one of `scythe inspect`: `--database-url`, then
//! `$DATABASE_URL`, then `$SCYTHE_DATABASE_URL`. Objects matching
//! `[check] ignore_objects` in `scythe.toml` (when the file exists) or
//! `--exclude` are left out.

use std::io::Write;
use std::path::Path;

use scythe_inspect::{IgnoreObjects, SnapshotOptions, snapshot_schema};

use super::generate::CheckConfig;
use super::inspect::resolve_url;
use super::shared::redact_url_password;

/// The config file read when `--config` is not given.
const DEFAULT_CONFIG: &str = "scythe.toml";

/// Inputs to [`run_snapshot`]. Mirrors the clap `Commands::Snapshot` shape.
pub struct RunSnapshotOpts {
    /// `--database-url`; `None` falls back to the environment.
    pub database_url: Option<String>,
    /// `--schema`, repeatable; empty means every schema a user can own.
    pub schemas: Vec<String>,
    /// `--exclude-schema`, repeatable.
    pub exclude_schemas: Vec<String>,
    /// `--exclude`, repeatable object-name globs.
    pub exclude: Vec<String>,
    /// `--comments`: also write `COMMENT ON` statements.
    pub comments: bool,
    /// `--output`; `None` means stdout.
    pub output: Option<String>,
    /// `--check`: compare against `output` instead of writing it.
    pub check: bool,
    /// `--config`; `None` reads `scythe.toml` when it exists.
    pub config_path: Option<String>,
}

#[derive(Debug, Default, serde::Deserialize)]
struct SnapshotConfigFile {
    #[serde(default)]
    check: CheckConfig,
}

pub fn run_snapshot(opts: RunSnapshotOpts) -> Result<(), Box<dyn std::error::Error>> {
    let ignore = resolve_ignore(opts.config_path.as_deref(), &opts.exclude)?;
    let url = resolve_url(opts.database_url.as_deref(), None)?;
    let options = SnapshotOptions {
        schemas: opts.schemas,
        exclude_schemas: opts.exclude_schemas,
        ignore,
        comments: opts.comments,
    };

    let snapshot = read_snapshot(&url, &options)?;
    for warning in &snapshot.warnings {
        eprintln!("warning: {warning}");
    }

    match opts.output.as_deref() {
        None => Ok(std::io::stdout().write_all(snapshot.ddl.as_bytes())?),
        Some(path) if opts.check => check_snapshot(path, &snapshot.ddl),
        Some(path) => {
            std::fs::write(path, &snapshot.ddl).map_err(|e| format!("failed to write snapshot '{path}': {e}"))?;
            eprintln!("Wrote {path}.");
            Ok(())
        }
    }
}

fn read_snapshot(url: &str, options: &SnapshotOptions) -> Result<scythe_inspect::Snapshot, Box<dyn std::error::Error>> {
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
    runtime.block_on(async {
        let (client, connection) = tokio_postgres::connect(url, tokio_postgres::NoTls).await.map_err(|e| {
            format!(
                "failed to connect to '{}': {}",
                redact_url_password(url),
                scythe_inspect::error::error_chain(&e)
            )
        })?;
        tokio::spawn(async move {
            if let Err(e) = connection.await {
                eprintln!("scythe snapshot: database connection error: {e}");
            }
        });
        Ok(snapshot_schema(&client, options).await?)
    })
}

/// The objects to leave out: `[check] ignore_objects` of the config, then
/// `--exclude`. An explicit `--config` must exist; the default `scythe.toml`
/// is optional, because a snapshot needs no project.
fn resolve_ignore(config_path: Option<&str>, exclude: &[String]) -> Result<IgnoreObjects, Box<dyn std::error::Error>> {
    IgnoreObjects::new(exclude).map_err(|error| format!("invalid --exclude: {error}"))?;
    let mut globs = match config_path {
        Some(path) => config_globs(Path::new(path), true)?,
        None => config_globs(Path::new(DEFAULT_CONFIG), false)?,
    };
    globs.extend(exclude.iter().cloned());
    Ok(IgnoreObjects::new(&globs)?)
}

fn config_globs(path: &Path, required: bool) -> Result<Vec<String>, Box<dyn std::error::Error>> {
    if !required && !path.exists() {
        return Ok(Vec::new());
    }
    let text = std::fs::read_to_string(path).map_err(|e| format!("failed to read config '{}': {e}", path.display()))?;
    let config: SnapshotConfigFile =
        toml::from_str(&text).map_err(|e| format!("failed to parse config '{}': {e}", path.display()))?;
    config.check.ignore_objects()?;
    Ok(config.check.ignore_objects)
}

/// Compare the committed snapshot at `path` with `ddl`. Exits 2 when they
/// differ, as `fmt --check` does for a file that needs formatting, so CI can
/// tell a stale snapshot from an operational failure (exit 1).
fn check_snapshot(path: &str, ddl: &str) -> Result<(), Box<dyn std::error::Error>> {
    let committed = std::fs::read_to_string(path).map_err(|e| {
        format!("failed to read snapshot '{path}': {e} (create it with `scythe snapshot --output {path}`)")
    })?;
    match first_difference(&committed, ddl) {
        None => {
            eprintln!("{path} is up to date.");
            Ok(())
        }
        Some(line) => {
            eprintln!(
                "snapshot: {path} differs from the database schema, first at line {line}; \
                 regenerate it with `scythe snapshot --output {path}`"
            );
            std::process::exit(2);
        }
    }
}

/// The 1-based line where `committed` and `current` first differ, or `None`
/// when they are the same text.
fn first_difference(committed: &str, current: &str) -> Option<usize> {
    if committed == current {
        return None;
    }
    let mut committed_lines = committed.split('\n');
    let mut current_lines = current.split('\n');
    let mut line = 1;
    loop {
        match (committed_lines.next(), current_lines.next()) {
            (Some(a), Some(b)) if a == b => line += 1,
            _ => return Some(line),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn first_difference_finds_the_first_differing_line() {
        let cases = [
            ("a\nb\nc\n", "a\nb\nc\n", None),
            ("a\nb\nc\n", "a\nx\nc\n", Some(2)),
            ("a\nb\n", "a\nb\nc\n", Some(3)),
            ("a\nb\nc\n", "a\nb\n", Some(3)),
            ("a\nb", "a\nb\n", Some(3)),
            ("", "a\n", Some(1)),
        ];
        for (committed, current, expected) in cases {
            assert_eq!(
                first_difference(committed, current),
                expected,
                "{committed:?} {current:?}"
            );
        }
    }

    fn write_config(dir: &tempfile::TempDir, text: &str) -> String {
        let path = dir.path().join("scythe.toml");
        std::fs::write(&path, text).unwrap();
        path.to_string_lossy().into_owned()
    }

    #[test]
    fn resolve_ignore_merges_config_globs_with_exclude() {
        let dir = tempfile::TempDir::new().unwrap();
        let config = write_config(&dir, "[check]\nignore_objects = [\"queue_*\"]\n");

        let ignore = resolve_ignore(Some(&config), &["tmp_*".to_string()]).unwrap();

        assert_eq!(ignore, IgnoreObjects::new(&["queue_*", "tmp_*"]).unwrap());
    }

    #[test]
    fn resolve_ignore_reads_only_the_check_table_of_a_full_project_config() {
        let dir = tempfile::TempDir::new().unwrap();
        let config = write_config(
            &dir,
            "[scythe]\nversion = \"1\"\n\n[[sql]]\nname = \"main\"\nengine = \"postgresql\"\n\
             schema = [\"schema.sql\"]\nqueries = [\"q.sql\"]\n\n[check]\nignore_objects = [\"jobs.*\"]\n",
        );

        let ignore = resolve_ignore(Some(&config), &[]).unwrap();

        assert_eq!(ignore, IgnoreObjects::new(&["jobs.*"]).unwrap());
    }

    #[test]
    fn resolve_ignore_rejects_invalid_globs_naming_their_source() {
        let dir = tempfile::TempDir::new().unwrap();
        let config = write_config(&dir, "[check]\nignore_objects = [\"queue[\"]\n");
        let from_config = resolve_ignore(Some(&config), &[]).unwrap_err().to_string();
        let from_flag = resolve_ignore(None, &["tmp[".to_string()]).unwrap_err().to_string();

        assert!(
            from_config.starts_with("invalid [check] ignore_objects: invalid glob 'queue[': "),
            "{from_config}"
        );
        assert!(
            from_flag.starts_with("invalid --exclude: invalid glob 'tmp[': "),
            "{from_flag}"
        );
    }

    #[test]
    fn resolve_ignore_requires_an_explicit_config_to_exist() {
        let dir = tempfile::TempDir::new().unwrap();
        let missing = dir.path().join("missing.toml");

        let error = resolve_ignore(Some(&missing.to_string_lossy()), &[])
            .unwrap_err()
            .to_string();

        assert!(error.starts_with("failed to read config '"), "{error}");
    }

    #[test]
    fn config_globs_treats_a_missing_optional_config_as_no_globs() {
        let ignore = config_globs(Path::new("definitely-not-a-scythe-config.toml"), false).unwrap();

        assert!(ignore.is_empty());
    }
}
