//! `scythe snapshot` -- write a live PostgreSQL schema as a DDL file usable as
//! `schema` input, for objects the project's migrations cannot rebuild:
//! extensions, tables another tool creates at run time, objects infrastructure
//! code creates.
//!
//! The DDL is deterministic, so the file can be committed, and `--check` fails
//! when the database no longer matches it.
//!
//! URL precedence is the one of `scythe inspect`: `--database-url`, then
//! `$DATABASE_URL`, then `$SCYTHE_DATABASE_URL`. The connection is made without
//! TLS, as `scythe inspect` makes it. Objects matching `[check] ignore_objects`
//! in `scythe.toml` (when the file exists) or `--exclude` are left out.

use std::io::Write;
use std::path::Path;

use scythe_inspect::{IgnoreObjects, SnapshotOptions, snapshot_schema};

use super::generate::CheckConfig;
use super::inspect::resolve_url;
use super::shared::describe_connection;

// The config file read when `--config` is not given.
const DEFAULT_CONFIG: &str = "scythe.toml";

/// What a finished snapshot tells the caller to exit with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SnapshotOutcome {
    /// The snapshot was written, or `--check` found the file current.
    Done,
    /// `--check` found the file different from the database.
    Stale,
}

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

/// Read the schema of the database, then write, print or `--check` it as `opts` say.
pub fn run_snapshot(opts: RunSnapshotOpts) -> Result<SnapshotOutcome, Box<dyn std::error::Error>> {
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

    emit(opts.output.as_deref(), opts.check, &snapshot.ddl)
}

// Send `ddl` to stdout, write it to `output`, or with `check` compare it with
// the file at `output`.
fn emit(output: Option<&str>, check: bool, ddl: &str) -> Result<SnapshotOutcome, Box<dyn std::error::Error>> {
    match output {
        None => {
            std::io::stdout().write_all(ddl.as_bytes())?;
            Ok(SnapshotOutcome::Done)
        }
        Some(path) if check => check_snapshot(path, ddl),
        Some(path) => {
            std::fs::write(path, ddl).map_err(|e| format!("failed to write snapshot '{path}': {e}"))?;
            eprintln!("Wrote {path}.");
            Ok(SnapshotOutcome::Done)
        }
    }
}

fn read_snapshot(url: &str, options: &SnapshotOptions) -> Result<scythe_inspect::Snapshot, Box<dyn std::error::Error>> {
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
    runtime.block_on(async {
        let (client, connection) = tokio_postgres::connect(url, tokio_postgres::NoTls).await.map_err(|e| {
            format!(
                "failed to connect to '{}': {}",
                describe_connection(url),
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

// The objects to leave out: `[check] ignore_objects` of the config, then
// `--exclude`. An explicit `--config` must exist and be valid; the default
// `scythe.toml` is optional, because a snapshot needs no project, and one that
// cannot be read is reported and set aside rather than stopping the snapshot.
fn resolve_ignore(config_path: Option<&str>, exclude: &[String]) -> Result<IgnoreObjects, Box<dyn std::error::Error>> {
    let from_flags = IgnoreObjects::new(exclude).map_err(|error| format!("invalid --exclude: {error}"))?;
    let from_config = match config_path {
        Some(path) => read_config(Path::new(path))?.check.ignore_objects()?,
        None => default_config_ignore(Path::new(DEFAULT_CONFIG))?,
    };
    Ok(from_config.merged(from_flags))
}

// The globs of the default config: none when there is no file, and none, with
// a warning, when the file cannot be read or parsed. A glob that is not valid
// is an error all the same: the file is fine, and what it says is not.
fn default_config_ignore(path: &Path) -> Result<IgnoreObjects, Box<dyn std::error::Error>> {
    if !path.exists() {
        return Ok(IgnoreObjects::default());
    }
    match read_config(path) {
        Ok(config) => Ok(config.check.ignore_objects()?),
        Err(error) => {
            eprintln!("warning: {error}; not reading ignore_objects from it");
            Ok(IgnoreObjects::default())
        }
    }
}

fn read_config(path: &Path) -> Result<SnapshotConfigFile, String> {
    let text = std::fs::read_to_string(path).map_err(|e| format!("failed to read config '{}': {e}", path.display()))?;
    toml::from_str(&text).map_err(|e| format!("failed to parse config '{}': {e}", path.display()))
}

// Compare the committed snapshot at `path` with `ddl`. A stale file is
// `SnapshotOutcome::Stale`, which `main` exits 2 on, as `fmt --check` does for
// a file that needs formatting, so CI can tell a stale snapshot from an
// operational failure (exit 1).
fn check_snapshot(path: &str, ddl: &str) -> Result<SnapshotOutcome, Box<dyn std::error::Error>> {
    let committed = std::fs::read_to_string(path).map_err(|e| {
        format!("failed to read snapshot '{path}': {e} (create it with `scythe snapshot --output {path}`)")
    })?;
    match first_difference(&committed, ddl) {
        None => {
            eprintln!("{path} is up to date.");
            Ok(SnapshotOutcome::Done)
        }
        Some(difference) => {
            eprintln!("{}", describe_difference(path, &difference));
            Ok(SnapshotOutcome::Stale)
        }
    }
}

// The first line where the committed snapshot and the current one differ.
#[derive(Debug, PartialEq, Eq)]
struct Difference {
    // 1-based.
    line: usize,
    // The committed line, or `None` when the file ends before it.
    committed: Option<String>,
    // The current line, or `None` when the snapshot ends before it.
    current: Option<String>,
}

// Where `committed` and `current` first differ, or `None` when they are the
// same text. Line endings do not count, on either side: a file that was checked
// out with CRLF is the same snapshot, and so is a database whose function body
// or default was written with CRLF.
fn first_difference(committed: &str, current: &str) -> Option<Difference> {
    let committed = committed.replace("\r\n", "\n");
    let current = current.replace("\r\n", "\n");
    if committed == current {
        return None;
    }
    let mut committed_lines = committed.split('\n');
    let mut current_lines = current.split('\n');
    (1..).find_map(|line| {
        let (committed, current) = (committed_lines.next(), current_lines.next());
        (committed != current).then(|| Difference {
            line,
            committed: committed.map(str::to_string),
            current: current.map(str::to_string),
        })
    })
}

fn describe_difference(path: &str, difference: &Difference) -> String {
    let shown = |line: &Option<String>| match line.as_deref() {
        None => "<end of file>".to_string(),
        Some("") => "<empty line>".to_string(),
        Some(text) => text.to_string(),
    };
    format!(
        "snapshot: {path} differs from the database schema, first at line {}\n  expected (database): {}\n  actual (file):       {}\n\
         regenerate it with `scythe snapshot --output {path}`",
        difference.line,
        shown(&difference.current),
        shown(&difference.committed)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn difference(line: usize, committed: Option<&str>, current: Option<&str>) -> Option<Difference> {
        Some(Difference {
            line,
            committed: committed.map(str::to_string),
            current: current.map(str::to_string),
        })
    }

    #[test]
    fn first_difference_finds_the_first_differing_line() {
        let cases = [
            ("a\nb\nc\n", "a\nb\nc\n", None),
            ("a\nb\nc\n", "a\nx\nc\n", difference(2, Some("b"), Some("x"))),
            ("a\nb\n", "a\nb\nc\n", difference(3, Some(""), Some("c"))),
            ("a\nb\nc\n", "a\nb\n", difference(3, Some("c"), Some(""))),
            ("a\nb", "a\nb\n", difference(3, None, Some(""))),
            ("", "a\n", difference(1, Some(""), Some("a"))),
        ];
        for (committed, current, expected) in cases {
            assert_eq!(
                first_difference(committed, current),
                expected,
                "{committed:?} {current:?}"
            );
        }
    }

    #[test]
    fn first_difference_ignores_windows_line_endings_on_both_sides() {
        assert_eq!(first_difference("a\r\nb\r\n", "a\nb\n"), None);
        assert_eq!(first_difference("a\r\nb\r\n", "a\r\nb\n"), None);
        assert_eq!(first_difference("a\nb\n", "a\r\nb\r\n"), None);
        assert_eq!(
            first_difference("a\r\nb\r\nc\r\n", "a\nx\nc\n"),
            difference(2, Some("b"), Some("x"))
        );
    }

    #[test]
    fn describe_difference_shows_what_the_database_has_and_what_the_file_has() {
        let cases = [
            (
                difference(
                    7,
                    Some("CREATE TABLE a (id integer);"),
                    Some("CREATE TABLE b (id integer);"),
                ),
                "snapshot: schema/db.sql differs from the database schema, first at line 7\n  \
                 expected (database): CREATE TABLE b (id integer);\n  \
                 actual (file):       CREATE TABLE a (id integer);\n\
                 regenerate it with `scythe snapshot --output schema/db.sql`",
            ),
            (
                difference(3, None, Some("")),
                "snapshot: schema/db.sql differs from the database schema, first at line 3\n  \
                 expected (database): <empty line>\n  \
                 actual (file):       <end of file>\n\
                 regenerate it with `scythe snapshot --output schema/db.sql`",
            ),
        ];
        for (found, expected) in cases {
            assert_eq!(describe_difference("schema/db.sql", &found.unwrap()), expected);
        }
    }

    fn check_against(committed: &[u8], ddl: &str) -> SnapshotOutcome {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("snapshot.sql");
        std::fs::write(&path, committed).unwrap();

        check_snapshot(&path.to_string_lossy(), ddl).unwrap()
    }

    #[test]
    fn check_snapshot_reports_a_stale_file_as_an_outcome_instead_of_exiting() {
        assert_eq!(check_against(b"a\nb\n", "a\nb\n"), SnapshotOutcome::Done);
        assert_eq!(check_against(b"a\r\nb\r\n", "a\nb\n"), SnapshotOutcome::Done);
        assert_eq!(check_against(b"a\nb\n", "a\nx\n"), SnapshotOutcome::Stale);
    }

    #[test]
    fn check_snapshot_names_the_way_to_create_a_missing_file() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("missing.sql").to_string_lossy().into_owned();

        let error = check_snapshot(&path, "a\n").unwrap_err().to_string();

        assert!(error.starts_with("failed to read snapshot '"), "{error}");
        assert!(
            error.ends_with(&format!("(create it with `scythe snapshot --output {path}`)")),
            "{error}"
        );
    }

    #[test]
    fn emit_writes_a_file_that_a_following_check_accepts_and_a_changed_one_is_stale() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("snapshot.sql").to_string_lossy().into_owned();

        assert_eq!(emit(Some(&path), false, "a\nb\n").unwrap(), SnapshotOutcome::Done);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "a\nb\n");
        assert_eq!(emit(Some(&path), true, "a\nb\n").unwrap(), SnapshotOutcome::Done);
        assert_eq!(emit(Some(&path), true, "a\nx\n").unwrap(), SnapshotOutcome::Stale);
    }

    #[test]
    fn emit_reports_a_file_that_cannot_be_written() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir
            .path()
            .join("missing")
            .join("snapshot.sql")
            .to_string_lossy()
            .into_owned();

        let error = emit(Some(&path), false, "a\n").unwrap_err().to_string();

        assert!(
            error.starts_with(&format!("failed to write snapshot '{path}': ")),
            "{error}"
        );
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
    fn resolve_ignore_requires_an_explicit_config_to_parse() {
        let dir = tempfile::TempDir::new().unwrap();
        let config = write_config(&dir, "[check\n");

        let error = resolve_ignore(Some(&config), &[]).unwrap_err().to_string();

        assert!(error.starts_with("failed to parse config '"), "{error}");
    }

    #[test]
    fn default_config_ignore_treats_a_missing_config_as_no_globs() {
        let ignore = default_config_ignore(Path::new("definitely-not-a-scythe-config.toml")).unwrap();

        assert_eq!(ignore, IgnoreObjects::default());
    }

    #[test]
    fn default_config_ignore_sets_an_unparsable_config_aside() {
        let dir = tempfile::TempDir::new().unwrap();
        let config = write_config(&dir, "[check\nignore_objects = ");

        let ignore = default_config_ignore(Path::new(&config)).unwrap();

        assert_eq!(ignore, IgnoreObjects::default());
    }

    #[test]
    fn default_config_ignore_still_rejects_an_invalid_glob() {
        let dir = tempfile::TempDir::new().unwrap();
        let config = write_config(&dir, "[check]\nignore_objects = [\"queue[\"]\n");

        let error = default_config_ignore(Path::new(&config)).unwrap_err().to_string();

        assert!(error.starts_with("invalid [check] ignore_objects: "), "{error}");
    }

    #[test]
    fn default_config_ignore_reads_a_valid_config() {
        let dir = tempfile::TempDir::new().unwrap();
        let config = write_config(&dir, "[check]\nignore_objects = [\"queue_*\"]\n");

        let ignore = default_config_ignore(Path::new(&config)).unwrap();

        assert_eq!(ignore, IgnoreObjects::new(&["queue_*"]).unwrap());
    }
}
