//! Adopting a database another tool migrated: where that tool records its
//! history and how its recorded names map to the configured migration files.

use std::collections::{HashMap, HashSet};

use super::engine::quote_ident;
use super::plan::MigrationFile;
use crate::commands::shared::{UP_SUFFIX, strip_suffix_ignore_case};

const NODE_PG_MIGRATE: &str = "node-pg-migrate";

// Table node-pg-migrate records into unless told otherwise.
const NODE_PG_MIGRATE_DEFAULT_TABLE: &str = "pgmigrations";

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

impl ForeignTable {
    /// The table as a double-quoted SQL identifier, schema first when given.
    pub fn quoted(&self) -> String {
        let name = quote_ident(&self.name, '"');
        match &self.schema {
            Some(schema) => format!("{}.{name}", quote_ident(schema, '"')),
            None => name,
        }
    }
}

impl std::fmt::Display for ForeignTable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.schema {
            Some(schema) => write!(f, "{schema}.{}", self.name),
            None => f.write_str(&self.name),
        }
    }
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

    /// Query listing the recorded migration names and their ids as text,
    /// oldest first, from `table` (quoted here, schema first when it has one).
    pub fn names_query(&self, table: &ForeignTable) -> String {
        match self {
            Self::NodePgMigrate { .. } => format!("SELECT name::text, id::text FROM {} ORDER BY id", table.quoted()),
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

// A file's name without its `.up.sql`, else `.sql`, suffix (any letter case).
fn stem(version: &str) -> &str {
    strip_suffix_ignore_case(version, UP_SUFFIX)
        .or_else(|| strip_suffix_ignore_case(version, SQL_SUFFIX))
        .unwrap_or(version)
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
/// versions scythe's own history has, which do not count as gaps. Two files
/// with one stem are an error naming both, since a recorded name cannot say
/// which it means.
pub fn match_history<'a>(
    files: &'a [MigrationFile],
    recorded: &[String],
    already_recorded: &HashSet<&str>,
) -> Result<Import<'a>, String> {
    let mut by_stem: HashMap<&str, usize> = HashMap::new();
    for (index, file) in files.iter().enumerate() {
        if let Some(first) = by_stem.insert(stem(&file.version), index) {
            return Err(format!(
                "{} and {} both map to the recorded name `{}`; rename one so each name matches a single file",
                files[first].version,
                file.version,
                stem(&file.version)
            ));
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
            .filter(|(file, imported)| !**imported && !already_recorded.contains(file.version.as_str()))
            .map(|(file, _)| file)
            .collect(),
        None => Vec::new(),
    };
    Ok(Import {
        matched,
        unmatched,
        gaps,
    })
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
            no_transaction: false,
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
    fn a_foreign_table_displays_with_its_schema_when_given() {
        let bare = HistorySource::parse("node-pg-migrate").unwrap();
        let qualified = HistorySource::parse("node-pg-migrate=ops.history").unwrap();
        assert_eq!(bare.table().to_string(), "pgmigrations");
        assert_eq!(qualified.table().to_string(), "ops.history");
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
        let table = ForeignTable {
            schema: Some("public".to_string()),
            name: "pgmigrations".to_string(),
        };
        assert_eq!(
            source.names_query(&table),
            "SELECT name::text, id::text FROM \"public\".\"pgmigrations\" ORDER BY id"
        );
    }

    #[test]
    fn the_names_query_quotes_the_schema_and_table_it_is_given() {
        let source = HistorySource::parse("node-pg-migrate=we\"ird.Hist; DROP").unwrap();
        assert_eq!(
            source.names_query(source.table()),
            "SELECT name::text, id::text FROM \"we\"\"ird\".\"Hist; DROP\" ORDER BY id"
        );
    }

    #[test]
    fn a_table_without_a_schema_is_quoted_by_name_alone() {
        let source = HistorySource::parse("node-pg-migrate").unwrap();
        assert_eq!(
            source.names_query(source.table()),
            "SELECT name::text, id::text FROM \"pgmigrations\" ORDER BY id"
        );
    }

    #[test]
    fn recorded_names_match_case_sensitively() {
        let files = [file("0001_users.sql")];

        let import = match_history(&files, &recorded(&["0001_Users"]), &HashSet::new()).unwrap();

        assert!(import.matched.is_empty());
        assert_eq!(import.unmatched, ["0001_Users"]);
    }

    #[test]
    fn stems_drop_the_up_then_the_plain_sql_suffix() {
        assert_eq!(stem("0001_users.up.sql"), "0001_users");
        assert_eq!(stem("0001_users.sql"), "0001_users");
        assert_eq!(stem("0001_users.UP.SQL"), "0001_users");
        assert_eq!(stem("0001_users"), "0001_users");
        assert_eq!(stem("0001_users.down.sql"), "0001_users.down");
    }

    #[test]
    fn recorded_names_match_files_by_stem_in_file_order() {
        let files = [file("0001_users.up.sql"), file("0002_posts.sql"), file("0003_tags.sql")];

        let import = match_history(&files, &recorded(&["0002_posts", "0001_users"]), &HashSet::new()).unwrap();

        assert_eq!(names(&import.matched), ["0001_users.up.sql", "0002_posts.sql"]);
        assert!(import.unmatched.is_empty());
        assert!(import.gaps.is_empty());
    }

    #[test]
    fn a_down_file_in_the_run_order_is_matched_by_its_full_stem() {
        let files = [file("0001_users.down.sql")];

        let import = match_history(&files, &recorded(&["0001_users", "0001_users.down"]), &HashSet::new()).unwrap();

        assert_eq!(names(&import.matched), ["0001_users.down.sql"]);
        assert_eq!(import.unmatched, ["0001_users"]);
    }

    #[test]
    fn two_files_with_one_stem_are_an_error_naming_both() {
        let files = [file("0001_users.up.sql"), file("0002_a.sql"), file("0001_users.sql")];

        let error = match_history(&files, &recorded(&["0002_a"]), &HashSet::new()).unwrap_err();

        assert_eq!(
            error,
            "0001_users.up.sql and 0001_users.sql both map to the recorded name `0001_users`; \
             rename one so each name matches a single file"
        );
    }

    #[test]
    fn recorded_names_without_a_file_are_listed_once_in_recorded_order() {
        let files = [file("0001_users.sql")];

        let import = match_history(
            &files,
            &recorded(&["0009_gone", "0001_users", "0008_gone", "0009_gone"]),
            &HashSet::new(),
        )
        .unwrap();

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

        let import = match_history(&files, &recorded(&["0001_a", "0003_c"]), &HashSet::new()).unwrap();

        assert_eq!(names(&import.gaps), ["0002_b.sql"]);
        assert_eq!(names(&import.matched), ["0001_a.sql", "0003_c.sql"]);
    }

    #[test]
    fn files_after_the_last_recorded_one_are_not_gaps() {
        let files = [file("0001_a.sql"), file("0002_b.sql"), file("0003_c.sql")];

        let import = match_history(&files, &recorded(&["0001_a"]), &HashSet::new()).unwrap();

        assert!(import.gaps.is_empty());
    }

    #[test]
    fn a_file_scythe_already_recorded_is_not_a_gap() {
        let files = [file("0001_a.sql"), file("0002_b.sql"), file("0003_c.sql")];
        let already: HashSet<&str> = HashSet::from(["0002_b.sql"]);

        let import = match_history(&files, &recorded(&["0001_a", "0003_c"]), &already).unwrap();

        assert!(import.gaps.is_empty());
    }

    #[test]
    fn a_down_file_between_recorded_files_is_a_gap_like_any_other() {
        let files = [file("0001_a.up.sql"), file("0001_a.down.sql"), file("0002_b.up.sql")];

        let import = match_history(&files, &recorded(&["0001_a", "0002_b"]), &HashSet::new()).unwrap();

        assert_eq!(names(&import.gaps), ["0001_a.down.sql"]);
    }

    #[test]
    fn an_empty_history_matches_nothing() {
        let files = [file("0001_a.sql")];

        let import = match_history(&files, &[], &HashSet::new()).unwrap();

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
