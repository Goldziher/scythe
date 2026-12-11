//! How the tool that runs a migration file wraps it in a transaction.
//!
//! dbmate (`-- migrate:up`, `-- migrate:down`) and goose (`-- +goose Up`,
//! `-- +goose Down`) split a file into an up and a down section and run one of
//! them. Each section is its own transaction (and its own session), so a
//! marker starts a new [`Section`]; nothing a section does is visible to the
//! other.

use serde::Deserialize;

use super::TransactionOrigin;

/// Whether the migration runner wraps each file in a transaction
/// (`[audit] migration_transaction`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
pub enum MigrationTransaction {
    /// Infer it from the file: a dbmate (`-- migrate:up`) or goose
    /// (`-- +goose Up`) file runs in a transaction unless it opts out with
    /// `transaction:false` (dbmate, per section) or `NO TRANSACTION` (goose,
    /// the whole file); any other file does not.
    #[default]
    #[serde(rename = "auto")]
    Auto,
    /// The runner wraps every file, unless the file opts out with a dbmate or
    /// goose marker.
    #[serde(rename = "per-file")]
    PerFile,
    /// Only explicit `BEGIN` / `COMMIT` open a transaction.
    #[serde(rename = "none")]
    Disabled,
}

/// One section of a migration file and the transaction the runner gives it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Section {
    /// Byte offset of the marker line that opens the section (`0` for the text
    /// before the first marker).
    start: usize,
    /// The transaction the runner opens around the section's statements.
    pub(super) wrap: Option<TransactionOrigin>,
}

/// The sections of one file, in order.
#[derive(Debug)]
pub(super) struct Sections(Vec<Section>);

impl Sections {
    /// The index of the section the statement starting at `offset` is in; the
    /// first section when the offset is unknown.
    pub(super) fn index_of(&self, offset: Option<usize>) -> usize {
        let Some(offset) = offset else {
            return 0;
        };
        self.0
            .partition_point(|section| section.start <= offset)
            .saturating_sub(1)
    }

    pub(super) fn get(&self, index: usize) -> Section {
        self.0[index]
    }
}

impl MigrationTransaction {
    /// The sections of the file whose text is `sql`, given the byte offset at
    /// which each of its statements starts.
    pub(super) fn sections(self, sql: &str, statement_starts: &[usize]) -> Sections {
        let markers = Markers::scan(sql);
        let mut boundaries = vec![SectionMarker::unmarked()];
        boundaries.extend(markers.sections.iter().copied());
        let mut sections = Vec::with_capacity(boundaries.len());
        for (position, marker) in boundaries.iter().enumerate() {
            let end = boundaries.get(position + 1).map_or(usize::MAX, |next| next.start);
            let statements = statement_starts
                .iter()
                .filter(|start| (marker.start..end).contains(*start))
                .count();
            sections.push(Section {
                start: marker.start,
                wrap: self.wrap(&markers, marker, statements),
            });
        }
        Sections(sections)
    }

    fn wrap(self, markers: &Markers, section: &SectionMarker, statements: usize) -> Option<TransactionOrigin> {
        let wrapped_by_default = match self {
            Self::Disabled => return None,
            Self::PerFile => true,
            Self::Auto => markers.runner_file,
        };
        if !wrapped_by_default || markers.file_opts_out {
            return None;
        }
        if !section.opts_out {
            return Some(TransactionOrigin::Runner);
        }
        // dbmate sends the statements of a `transaction:false` section to the
        // server as one multi-statement string, which PostgreSQL runs as one
        // implicit transaction. A single statement is its own transaction.
        (section.sent_as_one_string && statements > 1).then_some(TransactionOrigin::MultiStatement)
    }
}

/// A marker line that opens a section.
#[derive(Debug, Clone, Copy)]
struct SectionMarker {
    start: usize,
    /// The section opts out of the runner's transaction (dbmate
    /// `transaction:false`).
    opts_out: bool,
    /// The runner sends the section's statements as one string (dbmate).
    sent_as_one_string: bool,
}

impl SectionMarker {
    const fn unmarked() -> Self {
        Self {
            start: 0,
            opts_out: false,
            sent_as_one_string: false,
        }
    }
}

#[derive(Default)]
struct Markers {
    runner_file: bool,
    /// goose `NO TRANSACTION`, which applies to the whole file.
    file_opts_out: bool,
    sections: Vec<SectionMarker>,
}

impl Markers {
    fn scan(sql: &str) -> Self {
        let mut markers = Self::default();
        let mut start = 0;
        for line in sql.split_inclusive('\n') {
            if let Some(comment) = line.trim_start().strip_prefix("--") {
                markers.read_comment(&comment.trim().to_ascii_lowercase(), start);
            }
            start += line.len();
        }
        markers
    }

    fn read_comment(&mut self, comment: &str, start: usize) {
        let words: Vec<&str> = comment.split_whitespace().collect();
        match words.as_slice() {
            ["+goose", "no", "transaction", ..] => {
                self.runner_file = true;
                self.file_opts_out = true;
            }
            ["+goose", direction, ..] if matches!(*direction, "up" | "down") => {
                self.runner_file = true;
                self.sections.push(SectionMarker {
                    start,
                    opts_out: false,
                    sent_as_one_string: false,
                });
            }
            [first, rest @ ..] if matches!(*first, "migrate:up" | "migrate:down") => {
                self.runner_file = true;
                self.sections.push(SectionMarker {
                    start,
                    opts_out: rest.contains(&"transaction:false"),
                    sent_as_one_string: true,
                });
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The transaction of each section of `sql`, whose statements are `;`-terminated
    /// lines.
    fn wraps(mode: MigrationTransaction, sql: &str) -> Vec<Option<TransactionOrigin>> {
        let starts: Vec<usize> = sql.match_indices("SELECT").map(|(offset, _)| offset).collect();
        let sections = mode.sections(sql, &starts);
        (0..sections.0.len()).map(|index| sections.get(index).wrap).collect()
    }

    #[test]
    fn wrapping_by_mode_and_marker() {
        let runner = Some(TransactionOrigin::Runner);
        let cases = [
            (MigrationTransaction::Auto, "SELECT 1;", None),
            (MigrationTransaction::Auto, "-- migrate:up\nSELECT 1;", runner),
            (
                MigrationTransaction::Auto,
                "-- migrate:up transaction:false\nSELECT 1;",
                None,
            ),
            (MigrationTransaction::Auto, "-- +goose Up\nSELECT 1;", runner),
            (
                MigrationTransaction::Auto,
                "-- +goose NO TRANSACTION\n-- +goose Up\nSELECT 1;",
                None,
            ),
            (MigrationTransaction::PerFile, "SELECT 1;", runner),
            (
                MigrationTransaction::PerFile,
                "-- migrate:up transaction:false\nSELECT 1;",
                None,
            ),
            (
                MigrationTransaction::PerFile,
                "-- +goose NO TRANSACTION\nSELECT 1;",
                None,
            ),
            (MigrationTransaction::Disabled, "-- migrate:up\nSELECT 1;", None),
        ];
        for (mode, sql, expected) in cases {
            let last = wraps(mode, sql).pop().unwrap();
            assert_eq!(last, expected, "{mode:?} {sql:?}");
        }
    }

    #[test]
    fn each_marker_opens_a_section_with_its_own_wrapping() {
        let sql = "-- migrate:up\nSELECT 1;\n-- migrate:down transaction:false\nSELECT 2;\n";
        assert_eq!(
            wraps(MigrationTransaction::Auto, sql),
            [Some(TransactionOrigin::Runner), Some(TransactionOrigin::Runner), None]
        );
        let goose = "-- +goose Up\nSELECT 1;\n-- +goose Down\nSELECT 2;\n";
        assert_eq!(
            wraps(MigrationTransaction::Auto, goose),
            [
                Some(TransactionOrigin::Runner),
                Some(TransactionOrigin::Runner),
                Some(TransactionOrigin::Runner)
            ]
        );
    }

    #[test]
    fn dbmate_transaction_false_section_with_several_statements_is_one_multi_statement_string() {
        let several = "-- migrate:up transaction:false\nSELECT 1;\nSELECT 2;\n";
        let single = "-- migrate:up transaction:false\nSELECT 1;\n";
        assert_eq!(
            wraps(MigrationTransaction::Auto, several).pop().unwrap(),
            Some(TransactionOrigin::MultiStatement)
        );
        assert_eq!(wraps(MigrationTransaction::Auto, single).pop().unwrap(), None);
    }

    #[test]
    fn goose_no_transaction_does_not_send_one_string() {
        let sql = "-- +goose NO TRANSACTION\n-- +goose Up\nSELECT 1;\nSELECT 2;\n";
        assert_eq!(wraps(MigrationTransaction::Auto, sql).pop().unwrap(), None);
    }

    #[test]
    fn statement_offsets_map_to_the_section_that_contains_them() {
        let sql = "SELECT 0;\n-- migrate:up\nSELECT 1;\n-- migrate:down\nSELECT 2;\n";
        let sections = MigrationTransaction::Auto.sections(sql, &[0, 24, 51]);
        let indices: Vec<usize> = [Some(0), Some(24), Some(51), None]
            .into_iter()
            .map(|offset| sections.index_of(offset))
            .collect();
        assert_eq!(indices, [0, 1, 2, 0]);
    }

    #[test]
    fn marker_inside_a_statement_line_is_ignored() {
        let sections = MigrationTransaction::Auto.sections("SELECT 1; -- migrate:up\n", &[0]);
        assert_eq!(sections.0.len(), 1);
        assert_eq!(sections.get(0).wrap, None);
    }
}
