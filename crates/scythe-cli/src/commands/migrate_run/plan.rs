//! Pure migration planning: loading and checksumming files, comparing them
//! with the recorded history and choosing what to run or baseline.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use scythe_core::dialect::SqlDialect;
use sha2::{Digest, Sha256};

use super::super::shared::{MigrationFormat, read_up_migration};
use super::split::{SqlStatement, StandaloneReason, TransactionMode, split_statements, transaction_mode};

// Leading characters of a checksum shown in human output.
const SHORT_CHECKSUM_LEN: usize = 12;

/// A migration file on disk. Its version is the file name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MigrationFile {
    /// File name, the key in the history table.
    pub version: String,
    /// Path the file was read from.
    pub path: PathBuf,
    /// SHA-256 over the normalized content, lowercase hex.
    pub checksum: String,
    /// The up part of the file, as [`read_up_migration`] returns it: the whole
    /// file for a layout without sections, else the file with everything
    /// outside the up section blanked.
    pub sql: String,
    /// The file's own markers (goose `NO TRANSACTION`, dbmate `transaction:false`)
    /// ask for it to run outside a transaction.
    pub no_transaction: bool,
}

/// A row of the history table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppliedMigration {
    /// File name the migration was recorded under.
    pub version: String,
    /// Checksum recorded when it was applied.
    pub checksum: String,
    /// Timestamp of the record, rendered by the server.
    pub applied_at: String,
    /// Execution time in milliseconds; 0 for a baselined file.
    pub execution_ms: i64,
    /// Whether it was recorded by `baseline` instead of being run.
    pub baselined: bool,
}

/// Where one configured migration file stands against the history.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MigrationState {
    /// Recorded with the same checksum as the file on disk.
    Applied {
        /// Timestamp of the record, rendered by the server.
        applied_at: String,
        /// Whether it was recorded by `baseline` instead of being run.
        baselined: bool,
    },
    /// Not recorded yet.
    Pending,
    /// Recorded under the same version with a different checksum.
    Changed {
        /// Checksum in the history table.
        recorded: String,
    },
}

/// A configured migration file and its state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanEntry<'a> {
    /// The configured file.
    pub file: &'a MigrationFile,
    /// Where it stands against the history.
    pub state: MigrationState,
}

/// Configured files in order, plus recorded versions with no file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Plan<'a> {
    /// One entry per configured file, in apply order.
    pub entries: Vec<PlanEntry<'a>>,
    /// Recorded versions that no configured file matches.
    pub missing: Vec<&'a AppliedMigration>,
}

impl<'a> Plan<'a> {
    /// Files not yet recorded, in apply order.
    pub fn pending(&self) -> Vec<&'a MigrationFile> {
        self.entries
            .iter()
            .filter(|entry| entry.state == MigrationState::Pending)
            .map(|entry| entry.file)
            .collect()
    }

    /// Pending files that sort before the last applied file. Running one now
    /// would apply it after files that were written to come after it.
    pub fn out_of_order(&self) -> Vec<&'a MigrationFile> {
        let last_applied = self
            .entries
            .iter()
            .rposition(|entry| matches!(entry.state, MigrationState::Applied { .. }));
        let Some(last_applied) = last_applied else {
            return Vec::new();
        };
        self.entries[..last_applied]
            .iter()
            .filter(|entry| entry.state == MigrationState::Pending)
            .map(|entry| entry.file)
            .collect()
    }

    /// Entries whose recorded checksum differs from the file on disk.
    pub fn changed(&self) -> Vec<&PlanEntry<'a>> {
        self.entries
            .iter()
            .filter(|entry| matches!(entry.state, MigrationState::Changed { .. }))
            .collect()
    }
}

/// A pending migration with its statements and execution mode resolved.
#[derive(Debug, Clone)]
pub struct Prepared<'a> {
    /// The migration file.
    pub file: &'a MigrationFile,
    /// Its statements, in order.
    pub statements: Vec<SqlStatement>,
    /// How it runs.
    pub mode: TransactionMode,
}

/// First characters of a checksum, for display.
pub fn short_checksum(checksum: &str) -> &str {
    checksum.get(..SHORT_CHECKSUM_LEN).unwrap_or(checksum)
}

/// Checksum of a migration's content: SHA-256 over the text with a leading
/// byte-order mark removed, line endings normalized to `\n` and leading and
/// trailing whitespace trimmed, so those edits do not count as changes. The
/// content of a file read by [`load_migrations`] is its up section with
/// everything before it blanked (a byte-order mark and the marker lines
/// included), which the leading trim removes: the checksum covers the up
/// section's SQL and comments only.
pub fn checksum(content: &str) -> String {
    let normalized = content
        .strip_prefix('\u{feff}')
        .unwrap_or(content)
        .replace("\r\n", "\n");
    Sha256::digest(normalized.trim().as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// Read migration files in the given order (the order the schema globs
/// resolved to). A path listed twice is read once; two different paths with
/// the same file name are an error, since the name is the history key. Each
/// file is reduced to the up part of its migration as `format` lays it out.
pub fn load_migrations(
    paths: &[String],
    format: MigrationFormat,
    dialect: &SqlDialect,
) -> Result<Vec<MigrationFile>, String> {
    let mut files: Vec<MigrationFile> = Vec::new();
    let mut seen_paths: HashSet<&str> = HashSet::new();
    for path in paths {
        if !seen_paths.insert(path.as_str()) {
            continue;
        }
        let file = read_migration(Path::new(path), format, dialect)?;
        if let Some(existing) = files.iter().find(|other| other.version == file.version) {
            return Err(format!(
                "migration file name `{}` is used by both {} and {}; file names are the migration versions and must be unique",
                file.version,
                existing.path.display(),
                file.path.display()
            ));
        }
        files.push(file);
    }
    Ok(files)
}

fn read_migration(path: &Path, format: MigrationFormat, dialect: &SqlDialect) -> Result<MigrationFile, String> {
    let version = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .ok_or_else(|| format!("migration path `{}` has no file name", path.display()))?;
    let raw = std::fs::read_to_string(path)
        .map_err(|error| format!("failed to read migration file `{}`: {error}", path.display()))?;
    let up = read_up_migration(&raw, format, dialect).map_err(|error| {
        format!(
            "migration file `{}` (migration_format={format}): {error}",
            path.display()
        )
    })?;
    Ok(MigrationFile {
        version,
        path: path.to_path_buf(),
        checksum: checksum(&up.sql),
        sql: up.sql,
        no_transaction: up.no_transaction,
    })
}

/// Compare configured files with the recorded history.
pub fn build_plan<'a>(files: &'a [MigrationFile], applied: &'a [AppliedMigration]) -> Plan<'a> {
    let recorded: HashMap<&str, &AppliedMigration> = applied.iter().map(|row| (row.version.as_str(), row)).collect();
    let configured: HashSet<&str> = files.iter().map(|file| file.version.as_str()).collect();

    let entries = files
        .iter()
        .map(|file| {
            let state = match recorded.get(file.version.as_str()) {
                None => MigrationState::Pending,
                Some(row) if row.checksum == file.checksum => MigrationState::Applied {
                    applied_at: row.applied_at.clone(),
                    baselined: row.baselined,
                },
                Some(row) => MigrationState::Changed {
                    recorded: row.checksum.clone(),
                },
            };
            PlanEntry { file, state }
        })
        .collect();
    let missing = applied
        .iter()
        .filter(|row| !configured.contains(row.version.as_str()))
        .collect();
    Plan { entries, missing }
}

/// Pending files a baseline records: every pending file up to and including
/// `through`, or all of them when no version is given.
pub fn baseline_targets<'a>(plan: &Plan<'a>, through: Option<&str>) -> Result<Vec<&'a MigrationFile>, String> {
    if let Some(version) = through
        && !plan.entries.iter().any(|entry| entry.file.version == version)
    {
        return Err(format!(
            "baseline version `{version}` is not one of the configured migration files"
        ));
    }
    let mut targets = Vec::new();
    for entry in &plan.entries {
        if entry.state == MigrationState::Pending {
            targets.push(entry.file);
        }
        if through == Some(entry.file.version.as_str()) {
            break;
        }
    }
    Ok(targets)
}

/// Split a file into statements under the engine's `dialect` and resolve how it runs. `engine_needs_autocommit`
/// flags the statements the engine cannot run in a transaction on top of the ones
/// [`transaction_mode`] already recognizes.
pub fn prepare<'a>(
    file: &'a MigrationFile,
    dialect: &SqlDialect,
    engine_needs_autocommit: impl Fn(&SqlStatement) -> bool,
) -> Result<Prepared<'a>, String> {
    let statements = split_statements(&file.sql, dialect).map_err(|error| format!("{}: {error}", file.version))?;
    let mode = match transaction_mode(&file.sql, &statements, file.no_transaction) {
        TransactionMode::Transactional => statements
            .iter()
            .find(|statement| engine_needs_autocommit(statement))
            .map_or(TransactionMode::Transactional, |statement| {
                TransactionMode::Standalone(StandaloneReason::Statement { line: statement.line })
            }),
        standalone => standalone,
    };
    Ok(Prepared { file, statements, mode })
}

/// Render a plan as a JSON document for `status --format json`.
pub fn render_plan_json(plan: &Plan<'_>) -> serde_json::Value {
    let migrations: Vec<serde_json::Value> = plan
        .entries
        .iter()
        .map(|entry| {
            let (state, applied_at, recorded) = match &entry.state {
                MigrationState::Applied { applied_at, baselined } => (
                    if *baselined { "baselined" } else { "applied" },
                    Some(applied_at.as_str()),
                    None,
                ),
                MigrationState::Pending => ("pending", None, None),
                MigrationState::Changed { recorded } => ("changed", None, Some(recorded.as_str())),
            };
            serde_json::json!({
                "version": entry.file.version,
                "state": state,
                "checksum": entry.file.checksum,
                "applied_at": applied_at,
                "recorded_checksum": recorded,
            })
        })
        .collect();
    let missing: Vec<serde_json::Value> = plan
        .missing
        .iter()
        .map(|row| serde_json::json!({ "version": row.version, "applied_at": row.applied_at }))
        .collect();
    serde_json::json!({ "migrations": migrations, "missing": missing })
}

/// Render a plan as one line per migration, for `status`.
pub fn render_plan(plan: &Plan<'_>) -> String {
    let mut lines: Vec<String> = plan
        .entries
        .iter()
        .map(|entry| match &entry.state {
            MigrationState::Applied { applied_at, baselined } => {
                let kind = if *baselined { "baselined" } else { "applied" };
                format!("  {kind:<9} {}  {applied_at}", entry.file.version)
            }
            MigrationState::Pending => format!("  pending   {}", entry.file.version),
            MigrationState::Changed { recorded } => format!(
                "  changed   {}  (recorded {}, now {})",
                entry.file.version,
                short_checksum(recorded),
                short_checksum(&entry.file.checksum)
            ),
        })
        .collect();
    lines.extend(
        plan.missing
            .iter()
            .map(|row| format!("  missing   {}  (recorded as applied, no matching file)", row.version)),
    );
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn load_plain(paths: &[String]) -> Result<Vec<MigrationFile>, String> {
        load_migrations(paths, MigrationFormat::Plain, &SqlDialect::PostgreSQL)
    }

    fn file(version: &str, sql: &str) -> MigrationFile {
        MigrationFile {
            version: version.to_string(),
            path: PathBuf::from(version),
            checksum: checksum(sql),
            sql: sql.to_string(),
            no_transaction: false,
        }
    }

    fn row(version: &str, sql: &str) -> AppliedMigration {
        AppliedMigration {
            version: version.to_string(),
            checksum: checksum(sql),
            applied_at: "2026-01-01 00:00:00+00".to_string(),
            execution_ms: 3,
            baselined: false,
        }
    }

    #[test]
    fn checksum_is_a_known_sha256() {
        assert_eq!(
            checksum("abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn checksum_ignores_line_endings_bom_and_trailing_whitespace() {
        let base = checksum("CREATE TABLE a (id int);\nSELECT 1;");
        assert_eq!(checksum("CREATE TABLE a (id int);\r\nSELECT 1;\r\n"), base);
        assert_eq!(checksum("\u{feff}CREATE TABLE a (id int);\nSELECT 1;\n\n"), base);
        assert_eq!(checksum("   CREATE TABLE a (id int);\nSELECT 1;"), base);
        assert_ne!(checksum("CREATE TABLE a (id bigint);\nSELECT 1;"), base);
    }

    #[test]
    fn load_keeps_the_given_order_and_reads_each_path_once() {
        let dir = tempfile::tempdir().unwrap();
        let names = ["010_b.sql", "002_a.sql", "100_c.sql"];
        for name in names {
            std::fs::write(dir.path().join(name), format!("-- {name}\n")).unwrap();
        }
        let paths: Vec<String> = names
            .iter()
            .chain(&names[..1])
            .map(|name| dir.path().join(name).display().to_string())
            .collect();

        let files = load_plain(&paths).unwrap();

        assert_eq!(
            files.iter().map(|f| f.version.as_str()).collect::<Vec<_>>(),
            names.to_vec()
        );
        assert_eq!(files[0].checksum, checksum("-- 010_b.sql\n"));
    }

    #[test]
    fn load_rejects_duplicate_file_names_in_different_directories() {
        let dir = tempfile::tempdir().unwrap();
        let paths: Vec<String> = ["one", "two"]
            .iter()
            .map(|sub| {
                let sub_dir = dir.path().join(sub);
                std::fs::create_dir(&sub_dir).unwrap();
                let path = sub_dir.join("001_init.sql");
                std::fs::write(&path, "SELECT 1;").unwrap();
                path.display().to_string()
            })
            .collect();

        let error = load_plain(&paths).unwrap_err();

        assert!(error.contains("001_init.sql") && error.contains("unique"), "{error}");
    }

    #[test]
    fn load_reports_an_unreadable_file() {
        let error = load_plain(&["/nonexistent/001_init.sql".to_string()]).unwrap_err();
        assert!(error.contains("failed to read migration file"), "{error}");
    }

    #[test]
    fn plan_classifies_pending_applied_changed_and_missing() {
        let files = vec![
            file("001.sql", "SELECT 1;"),
            file("002.sql", "SELECT 2;"),
            file("003.sql", "SELECT 3;"),
        ];
        let applied = vec![
            row("001.sql", "SELECT 1;"),
            row("002.sql", "SELECT 20;"),
            row("000.sql", "x"),
        ];

        let plan = build_plan(&files, &applied);

        assert!(matches!(plan.entries[0].state, MigrationState::Applied { .. }));
        assert_eq!(
            plan.entries[1].state,
            MigrationState::Changed {
                recorded: checksum("SELECT 20;")
            }
        );
        assert_eq!(plan.entries[2].state, MigrationState::Pending);
        assert_eq!(plan.pending(), vec![&files[2]]);
        assert_eq!(plan.changed().len(), 1);
        assert_eq!(plan.missing, vec![&applied[2]]);
    }

    #[test]
    fn baseline_targets_stop_at_the_requested_version() {
        let files = vec![file("001.sql", "a"), file("002.sql", "b"), file("003.sql", "c")];
        let applied = vec![row("001.sql", "a")];
        let plan = build_plan(&files, &applied);

        let through = baseline_targets(&plan, Some("002.sql")).unwrap();
        let all = baseline_targets(&plan, None).unwrap();

        assert_eq!(through, vec![&files[1]]);
        assert_eq!(all, vec![&files[1], &files[2]]);
    }

    #[test]
    fn baseline_rejects_an_unknown_version() {
        let files = vec![file("001.sql", "a")];
        let plan = build_plan(&files, &[]);
        let error = baseline_targets(&plan, Some("009.sql")).unwrap_err();
        assert!(error.contains("009.sql"), "{error}");
    }

    #[test]
    fn prepare_names_the_file_when_the_sql_cannot_be_tokenized() {
        let error = prepare(
            &file("003_bad.sql", "SELECT 'unterminated"),
            &SqlDialect::PostgreSQL,
            |_| false,
        )
        .unwrap_err();
        assert!(error.starts_with("003_bad.sql: cannot tokenize SQL"), "{error}");
    }

    #[test]
    fn prepare_resolves_the_transaction_mode() {
        let plain = file("001.sql", "CREATE TABLE a (id int);");
        let concurrent = file("002.sql", "CREATE INDEX CONCURRENTLY a_idx ON a (id);");

        assert_eq!(
            prepare(&plain, &SqlDialect::PostgreSQL, |_| false).unwrap().mode,
            TransactionMode::Transactional
        );
        assert!(matches!(
            prepare(&concurrent, &SqlDialect::PostgreSQL, |_| false).unwrap().mode,
            TransactionMode::Standalone(_)
        ));
    }

    #[test]
    fn prepare_runs_a_file_standalone_when_the_engine_flags_a_statement() {
        let flagged = file("001.sql", "CREATE TABLE a (id int);\nSELECT 'engine';");
        let prepared = prepare(&flagged, &SqlDialect::PostgreSQL, |statement| {
            statement.text.contains("'engine'")
        })
        .unwrap();
        assert_eq!(
            prepared.mode,
            TransactionMode::Standalone(StandaloneReason::Statement { line: 2 })
        );

        let header = file("002.sql", "-- scythe:no-transaction\nSELECT 'engine';");
        assert_eq!(
            prepare(&header, &SqlDialect::PostgreSQL, |_| true).unwrap().mode,
            TransactionMode::Standalone(StandaloneReason::Header)
        );
    }

    #[test]
    fn a_leading_bom_is_stripped_before_header_detection_and_splitting() {
        let dir = tempfile::tempdir().unwrap();
        let header = dir.path().join("001_header.sql");
        let plain = dir.path().join("002_plain.sql");
        std::fs::write(&header, "\u{feff}-- scythe:no-transaction\nSELECT 1;").unwrap();
        std::fs::write(&plain, "\u{feff}CREATE TABLE a (id int);").unwrap();

        let files = load_plain(&[header.display().to_string(), plain.display().to_string()]).unwrap();

        assert!(!files[0].sql.starts_with('\u{feff}'));
        assert_eq!(
            prepare(&files[0], &SqlDialect::PostgreSQL, |_| false).unwrap().mode,
            TransactionMode::Standalone(super::super::split::StandaloneReason::Header)
        );
        assert_eq!(
            prepare(&files[1], &SqlDialect::PostgreSQL, |_| false)
                .unwrap()
                .statements[0]
                .text,
            "CREATE TABLE a (id int)"
        );
    }

    #[test]
    fn out_of_order_lists_pending_files_before_the_last_applied_one() {
        let files = vec![
            file("001.sql", "a"),
            file("002.sql", "b"),
            file("003.sql", "c"),
            file("004.sql", "d"),
        ];
        let applied = vec![row("001.sql", "a"), row("003.sql", "c")];

        let plan = build_plan(&files, &applied);

        assert_eq!(plan.out_of_order(), vec![&files[1]]);
        assert_eq!(plan.pending(), vec![&files[1], &files[3]]);
    }

    #[test]
    fn out_of_order_is_empty_when_pending_files_all_come_last_or_nothing_applied() {
        let files = vec![file("001.sql", "a"), file("002.sql", "b")];
        assert!(build_plan(&files, &[]).out_of_order().is_empty());
        assert!(build_plan(&files, &[row("001.sql", "a")]).out_of_order().is_empty());
    }

    #[test]
    fn render_plan_json_describes_every_state() {
        let files = vec![file("001.sql", "a"), file("002.sql", "b"), file("003.sql", "c")];
        let applied = vec![row("001.sql", "a"), row("002.sql", "changed"), row("000.sql", "z")];
        let plan = build_plan(&files, &applied);

        let json = render_plan_json(&plan);

        assert_eq!(
            json,
            serde_json::json!({
                "migrations": [
                    {
                        "version": "001.sql",
                        "state": "applied",
                        "checksum": checksum("a"),
                        "applied_at": "2026-01-01 00:00:00+00",
                        "recorded_checksum": null,
                    },
                    {
                        "version": "002.sql",
                        "state": "changed",
                        "checksum": checksum("b"),
                        "applied_at": null,
                        "recorded_checksum": checksum("changed"),
                    },
                    {
                        "version": "003.sql",
                        "state": "pending",
                        "checksum": checksum("c"),
                        "applied_at": null,
                        "recorded_checksum": null,
                    },
                ],
                "missing": [{ "version": "000.sql", "applied_at": "2026-01-01 00:00:00+00" }],
            })
        );
    }

    #[test]
    fn render_plan_lists_every_state() {
        let files = vec![file("001.sql", "a"), file("002.sql", "b"), file("003.sql", "c")];
        let applied = vec![row("001.sql", "a"), row("002.sql", "changed"), row("000.sql", "z")];
        let plan = build_plan(&files, &applied);

        let rendered = render_plan(&plan);

        assert!(rendered.contains("applied   001.sql"), "{rendered}");
        assert!(rendered.contains("changed   002.sql"), "{rendered}");
        assert!(rendered.contains("pending   003.sql"), "{rendered}");
        assert!(rendered.contains("missing   000.sql"), "{rendered}");
    }

    #[test]
    fn load_keeps_only_the_up_section_of_a_section_format_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("001_t.sql");
        std::fs::write(
            &path,
            "-- migrate:up\nCREATE TABLE t (id int);\n-- migrate:down\nDROP TABLE t;\n",
        )
        .unwrap();

        let files = load_migrations(
            &[path.display().to_string()],
            MigrationFormat::Dbmate,
            &SqlDialect::PostgreSQL,
        )
        .unwrap();

        assert!(files[0].sql.contains("CREATE TABLE t"), "{}", files[0].sql);
        assert!(!files[0].sql.contains("DROP TABLE"), "{}", files[0].sql);
    }

    #[test]
    fn load_reports_a_section_format_file_without_an_up_marker() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("001_t.sql");
        std::fs::write(&path, "CREATE TABLE t (id int);\n").unwrap();

        let error = load_migrations(
            &[path.display().to_string()],
            MigrationFormat::Goose,
            &SqlDialect::PostgreSQL,
        )
        .unwrap_err();

        assert!(
            error.contains("001_t.sql") && error.contains("migration_format=goose"),
            "{error}"
        );
    }

    fn load_one(dir: &Path, name: &str, content: &str, format: MigrationFormat) -> MigrationFile {
        let path = dir.join(name);
        std::fs::write(&path, content).unwrap();
        load_migrations(&[path.display().to_string()], format, &SqlDialect::PostgreSQL)
            .unwrap()
            .remove(0)
    }

    #[test]
    fn the_checksum_of_a_section_file_ignores_a_byte_order_mark_and_crlf_line_endings() {
        let dir = tempfile::tempdir().unwrap();
        let unix = "-- migrate:up\nCREATE TABLE t (id int);\nSELECT 1;\n-- migrate:down\nDROP TABLE t;\n";
        let windows = format!("\u{feff}{}", unix.replace('\n', "\r\n"));

        for format in [MigrationFormat::Dbmate, MigrationFormat::Plain] {
            let lf = load_one(dir.path(), "001_lf.sql", unix, format);
            let crlf = load_one(dir.path(), "001_crlf.sql", &windows, format);
            assert_eq!(lf.checksum, crlf.checksum, "{format:?}");
        }
    }

    #[test]
    fn the_checksum_of_a_section_file_ignores_edits_above_the_up_marker_and_to_its_options() {
        let dir = tempfile::tempdir().unwrap();
        let base = load_one(
            dir.path(),
            "001_a.sql",
            "-- migrate:up\nSELECT 1;\n-- migrate:down\nSELECT 2;\n",
            MigrationFormat::Dbmate,
        );
        let edited = load_one(
            dir.path(),
            "001_b.sql",
            "-- a longer note about the change\n-- migrate:up transaction:false\nSELECT 1;\n-- migrate:down\nSELECT 3;\n",
            MigrationFormat::Dbmate,
        );
        let changed = load_one(
            dir.path(),
            "001_c.sql",
            "-- migrate:up\nSELECT 9;\n-- migrate:down\nSELECT 2;\n",
            MigrationFormat::Dbmate,
        );

        assert_eq!(base.checksum, edited.checksum);
        assert_ne!(base.checksum, changed.checksum);
    }

    #[test]
    fn a_no_transaction_directive_of_the_tool_runs_the_file_without_a_transaction() {
        let dir = tempfile::tempdir().unwrap();
        let cases = [
            (
                MigrationFormat::Goose,
                "-- +goose NO TRANSACTION\n-- +goose Up\nALTER TYPE mood ADD VALUE 'x';\nUPDATE t SET m = 'x';\n",
            ),
            (
                MigrationFormat::Dbmate,
                "-- migrate:up transaction:false\nALTER TYPE mood ADD VALUE 'x';\nUPDATE t SET m = 'x';\n",
            ),
        ];
        for (format, content) in cases {
            let file = load_one(dir.path(), "001_enum.sql", content, format);

            let prepared = prepare(&file, &SqlDialect::PostgreSQL, |_| false).unwrap();

            assert_eq!(
                prepared.mode,
                TransactionMode::Standalone(super::super::split::StandaloneReason::Header),
                "{format:?}"
            );
        }
    }

    #[test]
    fn a_section_file_without_a_no_transaction_directive_stays_transactional() {
        let dir = tempfile::tempdir().unwrap();
        let file = load_one(
            dir.path(),
            "001_t.sql",
            "-- migrate:up\nSELECT 1;\n-- migrate:down transaction:false\nSELECT 2;\n",
            MigrationFormat::Dbmate,
        );

        let prepared = prepare(&file, &SqlDialect::PostgreSQL, |_| false).unwrap();

        assert_eq!(prepared.mode, TransactionMode::Transactional);
    }
}
