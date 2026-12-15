//! Adopting a database another tool migrated: where that tool records its
//! history and how its recorded names map to the configured migration files.

use std::collections::{HashMap, HashSet};

use super::plan::MigrationFile;

const NODE_PG_MIGRATE: &str = "node-pg-migrate";

// Table node-pg-migrate records into unless told otherwise.
const NODE_PG_MIGRATE_DEFAULT_TABLE: &str = "pgmigrations";

const UP_SUFFIX: &str = ".up.sql";
const DOWN_SUFFIX: &str = ".down.sql";
const SQL_SUFFIX: &str = ".sql";

/// A table that holds another tool's migration history. A schema of `None`
/// means the current schema of the connection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForeignTable {
    /// Schema the table lives in, when given.
    pub schema: Option<String>,
    /// Table name, matched exactly (the tool created it quoted).
    pub name: String,
}

/// A tool whose migration history `baseline --from` can import.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HistorySource {
    /// node-pg-migrate: `id`, `name` and `run_on` columns, one row per run
    /// migration, named without a file extension.
    NodePgMigrate {
        /// The table the tool records into.
        table: ForeignTable,
    },
}

impl HistorySource {
    /// Tool names `--from` accepts, for messages.
    pub const SUPPORTED: &'static str = NODE_PG_MIGRATE;

    /// Parse a `--from` value: `<tool>` or `<tool>=<schema.table>` /
    /// `<tool>=<table>`.
    pub fn parse(raw: &str) -> Result<Self, String> {
        let (tool, table) = match raw.split_once('=') {
            Some((tool, table)) => (tool, Some(table)),
            None => (raw, None),
        };
        match tool {
            NODE_PG_MIGRATE => {
                let table = match table {
                    Some(table) => parse_table(table)?,
                    None => ForeignTable {
                        schema: None,
                        name: NODE_PG_MIGRATE_DEFAULT_TABLE.to_string(),
                    },
                };
                Ok(Self::NodePgMigrate { table })
            }
            _ => Err(format!(
                "unknown history source `{tool}` for --from (supported: {})",
                Self::SUPPORTED
            )),
        }
    }

    /// Name of the tool, as `--from` spells it.
    pub fn tool(&self) -> &'static str {
        match self {
            Self::NodePgMigrate { .. } => NODE_PG_MIGRATE,
        }
    }

    /// The table that holds the history.
    pub fn table(&self) -> &ForeignTable {
        match self {
            Self::NodePgMigrate { table } => table,
        }
    }

    /// Query listing the recorded migration names, oldest first, from the
    /// already quoted `qualified_table`.
    pub fn names_query(&self, qualified_table: &str) -> String {
        match self {
            Self::NodePgMigrate { .. } => format!("SELECT name::text FROM {qualified_table} ORDER BY id"),
        }
    }
}

// `table` or `schema.table`, both parts non-empty. The parts are quoted when
// they reach SQL, so any other character is fine.
fn parse_table(raw: &str) -> Result<ForeignTable, String> {
    let invalid = || format!("invalid --from table `{raw}`: expected `table` or `schema.table`");
    let (schema, name) = match raw.split_once('.') {
        Some((schema, name)) => (Some(schema), name),
        None => (None, raw),
    };
    if name.is_empty() || name.contains('.') || schema.is_some_and(str::is_empty) {
        return Err(invalid());
    }
    Ok(ForeignTable {
        schema: schema.map(str::to_string),
        name: name.to_string(),
    })
}

// A file's name without its `.up.sql`, else `.sql`, suffix. `None` for a down
// file, which is never a migration of its own.
fn stem(version: &str) -> Option<&str> {
    let lower = version.to_ascii_lowercase();
    if lower.ends_with(DOWN_SUFFIX) {
        return None;
    }
    let suffix_len = [UP_SUFFIX, SQL_SUFFIX]
        .iter()
        .copied()
        .find(|suffix| lower.ends_with(suffix))
        .map_or(0, str::len);
    Some(&version[..version.len() - suffix_len])
}

/// Recorded history mapped onto the configured files.
#[derive(Debug, PartialEq, Eq)]
pub struct Import<'a> {
    /// Files the source recorded, in file order.
    pub matched: Vec<&'a MigrationFile>,
    /// Recorded names no configured file matches, in recorded order.
    pub unmatched: Vec<String>,
    /// Files the source did not record that sort before one it did, and that
    /// scythe has not recorded either.
    pub gaps: Vec<&'a MigrationFile>,
}

/// Match `recorded` names to `files` by stem. `already_recorded` holds the
/// versions scythe's own history has, which do not count as gaps.
pub fn match_history<'a>(
    files: &'a [MigrationFile],
    recorded: &[String],
    already_recorded: &HashSet<&str>,
) -> Import<'a> {
    let mut by_stem: HashMap<&str, usize> = HashMap::new();
    for (index, file) in files.iter().enumerate() {
        if let Some(stem) = stem(&file.version) {
            by_stem.entry(stem).or_insert(index);
        }
    }

    let mut imported = vec![false; files.len()];
    let mut unmatched: Vec<String> = Vec::new();
    for name in recorded {
        match by_stem.get(name.as_str()) {
            Some(&index) => imported[index] = true,
            None if !unmatched.contains(name) => unmatched.push(name.clone()),
            None => {}
        }
    }

    let matched = files
        .iter()
        .zip(&imported)
        .filter_map(|(file, imported)| imported.then_some(file))
        .collect();
    let gaps = match imported.iter().rposition(|imported| *imported) {
        Some(last) => files[..last]
            .iter()
            .zip(&imported)
            .filter(|(file, imported)| {
                !**imported && stem(&file.version).is_some() && !already_recorded.contains(file.version.as_str())
            })
            .map(|(file, _)| file)
            .collect(),
        None => Vec::new(),
    };
    Import {
        matched,
        unmatched,
        gaps,
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;

    fn file(version: &str) -> MigrationFile {
        MigrationFile {
            version: version.to_string(),
            path: PathBuf::from(version),
            checksum: String::new(),
            sql: String::new(),
        }
    }

    fn names(files: &[&MigrationFile]) -> Vec<String> {
        files.iter().map(|file| file.version.clone()).collect()
    }

    fn recorded(names: &[&str]) -> Vec<String> {
        names.iter().map(|name| name.to_string()).collect()
    }

    #[test]
    fn node_pg_migrate_defaults_to_the_pgmigrations_table_in_the_current_schema() {
        assert_eq!(
            HistorySource::parse("node-pg-migrate"),
            Ok(HistorySource::NodePgMigrate {
                table: ForeignTable {
                    schema: None,
                    name: "pgmigrations".to_string()
                }
            })
        );
    }

    #[test]
    fn a_table_override_may_be_bare_or_schema_qualified() {
        for (raw, schema, name) in [
            ("node-pg-migrate=legacy_history", None, "legacy_history"),
            ("node-pg-migrate=ops.Legacy History", Some("ops"), "Legacy History"),
        ] {
            let source = HistorySource::parse(raw).unwrap();
            assert_eq!(source.table().schema.as_deref(), schema, "{raw}");
            assert_eq!(source.table().name, name, "{raw}");
        }
    }

    #[test]
    fn malformed_table_overrides_are_rejected() {
        for raw in [
            "node-pg-migrate=",
            "node-pg-migrate=.t",
            "node-pg-migrate=s.",
            "node-pg-migrate=a.b.c",
        ] {
            let error = HistorySource::parse(raw).unwrap_err();
            assert!(error.contains("expected `table` or `schema.table`"), "{raw}: {error}");
        }
    }

    #[test]
    fn an_unknown_tool_is_rejected_naming_the_supported_ones() {
        assert_eq!(
            HistorySource::parse("flyway=public.history"),
            Err("unknown history source `flyway` for --from (supported: node-pg-migrate)".to_string())
        );
        assert!(HistorySource::parse("").is_err());
    }

    #[test]
    fn the_names_query_reads_the_name_column_in_id_order() {
        let source = HistorySource::parse("node-pg-migrate").unwrap();
        assert_eq!(source.tool(), "node-pg-migrate");
        assert_eq!(
            source.names_query("\"public\".\"pgmigrations\""),
            "SELECT name::text FROM \"public\".\"pgmigrations\" ORDER BY id"
        );
    }

    #[test]
    fn stems_drop_the_up_then_the_plain_sql_suffix_and_skip_down_files() {
        assert_eq!(stem("0001_users.up.sql"), Some("0001_users"));
        assert_eq!(stem("0001_users.sql"), Some("0001_users"));
        assert_eq!(stem("0001_users.UP.SQL"), Some("0001_users"));
        assert_eq!(stem("0001_users"), Some("0001_users"));
        assert_eq!(stem("0001_users.down.sql"), None);
        assert_eq!(stem("0001_users.DOWN.SQL"), None);
    }

    #[test]
    fn recorded_names_match_files_by_stem_in_file_order() {
        let files = [
            file("0001_users.up.sql"),
            file("0001_users.down.sql"),
            file("0002_posts.sql"),
            file("0003_tags.sql"),
        ];

        let import = match_history(&files, &recorded(&["0002_posts", "0001_users"]), &HashSet::new());

        assert_eq!(names(&import.matched), ["0001_users.up.sql", "0002_posts.sql"]);
        assert!(import.unmatched.is_empty());
        assert!(import.gaps.is_empty());
    }

    #[test]
    fn a_down_file_never_matches_a_recorded_name() {
        let files = [file("0001_users.down.sql")];

        let import = match_history(&files, &recorded(&["0001_users", "0001_users.down"]), &HashSet::new());

        assert!(import.matched.is_empty());
        assert_eq!(import.unmatched, ["0001_users", "0001_users.down"]);
    }

    #[test]
    fn recorded_names_without_a_file_are_listed_once_in_recorded_order() {
        let files = [file("0001_users.sql")];

        let import = match_history(
            &files,
            &recorded(&["0009_gone", "0001_users", "0008_gone", "0009_gone"]),
            &HashSet::new(),
        );

        assert_eq!(names(&import.matched), ["0001_users.sql"]);
        assert_eq!(import.unmatched, ["0009_gone", "0008_gone"]);
    }

    #[test]
    fn an_unrecorded_file_before_a_recorded_one_is_a_gap() {
        let files = [
            file("0001_a.sql"),
            file("0002_b.sql"),
            file("0003_c.sql"),
            file("0004_d.sql"),
        ];

        let import = match_history(&files, &recorded(&["0001_a", "0003_c"]), &HashSet::new());

        assert_eq!(names(&import.gaps), ["0002_b.sql"]);
        assert_eq!(names(&import.matched), ["0001_a.sql", "0003_c.sql"]);
    }

    #[test]
    fn files_after_the_last_recorded_one_are_not_gaps() {
        let files = [file("0001_a.sql"), file("0002_b.sql"), file("0003_c.sql")];

        let import = match_history(&files, &recorded(&["0001_a"]), &HashSet::new());

        assert!(import.gaps.is_empty());
    }

    #[test]
    fn a_file_scythe_already_recorded_is_not_a_gap() {
        let files = [file("0001_a.sql"), file("0002_b.sql"), file("0003_c.sql")];
        let already: HashSet<&str> = HashSet::from(["0002_b.sql"]);

        let import = match_history(&files, &recorded(&["0001_a", "0003_c"]), &already);

        assert!(import.gaps.is_empty());
    }

    #[test]
    fn down_files_between_recorded_files_are_not_gaps() {
        let files = [file("0001_a.up.sql"), file("0001_a.down.sql"), file("0002_b.up.sql")];

        let import = match_history(&files, &recorded(&["0001_a", "0002_b"]), &HashSet::new());

        assert!(import.gaps.is_empty());
    }

    #[test]
    fn an_empty_history_matches_nothing() {
        let files = [file("0001_a.sql")];

        let import = match_history(&files, &[], &HashSet::new());

        assert_eq!(
            import,
            Import {
                matched: vec![],
                unmatched: vec![],
                gaps: vec![]
            }
        );
    }
}
