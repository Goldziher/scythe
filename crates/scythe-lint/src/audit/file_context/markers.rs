//! How the tool that runs a migration file wraps it in a transaction.
//!
//! dbmate (`-- migrate:up`, `-- migrate:down`), goose (`-- +goose Up`,
//! `-- +goose Down`), sql-migrate (`-- +migrate Up`, `-- +migrate Down`) and
//! node-pg-migrate (`-- Up Migration`, `-- Down Migration`) split a file into
//! an up and a down section and run one of them. Each section is its own
//! transaction (and its own session), so a marker starts a new [`Section`];
//! nothing a section does is visible to the other. node-pg-migrate's markers
//! are plain comments, so they count only in a file with no dbmate, goose or
//! sql-migrate marker.
//!
//! A marker is a `--` comment that is the only thing on its line and starts
//! outside any string, block comment or dollar-quoted body, as in
//! [`scythe_core::migration`]. The no-transaction directives of goose and
//! dbmate are read with that module's definitions, so the runner and the audit
//! agree on them.

use scythe_core::dialect::SqlDialect;
use scythe_core::migration::{is_dbmate_no_transaction, is_goose_no_transaction};
use scythe_core::sql_scan::code_byte_mask;
use serde::Deserialize;

use super::TransactionOrigin;

/// Whether the migration runner wraps each file in a transaction
/// (`[audit] migration_transaction`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
pub enum MigrationTransaction {
    /// Infer it from the file: a dbmate (`-- migrate:up`), goose
    /// (`-- +goose Up`), sql-migrate (`-- +migrate Up`) or node-pg-migrate
    /// (`-- Up Migration`) file runs in a transaction unless it opts out with
    /// `transaction:false` (dbmate, per section), `notransaction` (sql-migrate,
    /// an option of the `Up` or `Down` marker) or `NO TRANSACTION` (goose, the
    /// whole file); any other file does not.
    #[default]
    #[serde(rename = "auto")]
    Auto,
    /// The runner wraps every file, unless the file opts out with a dbmate,
    /// goose or sql-migrate marker.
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
    /// The runner never runs the section's statements: the text before the
    /// first marker of a file that has one.
    pub(super) inert: bool,
}

/// The sections of one file, in order.
#[derive(Debug)]
pub(super) struct Sections(Vec<Section>);

impl Sections {
    /// The index of the section the statement starting at `offset` is in; the
    /// first section the runner runs when the offset is unknown.
    pub(super) fn index_of(&self, offset: Option<usize>) -> usize {
        let Some(offset) = offset else {
            return self.0.iter().position(|section| !section.inert).unwrap_or(0);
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
    /// The sections of the file whose text is `sql` in `dialect`, given the
    /// byte offset at which each of its statements starts.
    pub(super) fn sections(self, sql: &str, dialect: &SqlDialect, statement_starts: &[usize]) -> Sections {
        let markers = Markers::scan(sql, dialect);
        let mut boundaries = vec![SectionMarker::unmarked()];
        boundaries.extend(markers.sections.iter().copied());
        let mut sections = Vec::with_capacity(boundaries.len());
        for (position, marker) in boundaries.iter().enumerate() {
            let end = boundaries.get(position + 1).map_or(usize::MAX, |next| next.start);
            let statements = statement_starts
                .iter()
                .filter(|start| (marker.start..end).contains(*start))
                .count();
            let inert = position == 0 && !markers.sections.is_empty();
            sections.push(Section {
                start: marker.start,
                wrap: if inert {
                    None
                } else {
                    self.wrap(&markers, marker, statements)
                },
                inert,
            });
        }
        Sections(sections)
    }

    fn wrap(self, markers: &Markers, section: &SectionMarker, statements: usize) -> Option<TransactionOrigin> {
        if markers.file_opts_out {
            return None;
        }
        let wrapped_by_default = match self {
            Self::Disabled => false,
            Self::PerFile => true,
            Self::Auto => markers.runner_file,
        };
        if wrapped_by_default && !section.opts_out {
            return Some(TransactionOrigin::Runner);
        }
        // dbmate sends the statements of a `transaction:false` section to the
        // server as one multi-statement string, which PostgreSQL runs as one
        // implicit transaction, whether or not the runner wraps files. A single
        // statement is its own transaction.
        (section.opts_out && section.sent_as_one_string && statements > 1).then_some(TransactionOrigin::MultiStatement)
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
    /// node-pg-migrate's markers, which count only when no other runner's
    /// marker is in the file.
    node_pg_migrate_sections: Vec<SectionMarker>,
}

impl Markers {
    fn scan(sql: &str, dialect: &SqlDialect) -> Self {
        let mut markers = Self::default();
        let code = code_byte_mask(sql, dialect);
        let mut start = 0;
        for line in sql.split_inclusive('\n') {
            // The line starts in code when the byte before it, the previous
            // line's `\n`, is code, and its `--` opens a comment of its own.
            let starts_in_code = start == 0 || code[start - 1];
            let trimmed = line.trim_start();
            let dashes = start + line.len() - trimmed.len();
            if starts_in_code
                && !code[dashes..].first().copied().unwrap_or(true)
                && let Some(comment) = trimmed.strip_prefix("--")
            {
                markers.read_comment(comment.trim(), start);
            }
            start += line.len();
        }
        if !markers.runner_file && !markers.node_pg_migrate_sections.is_empty() {
            markers.runner_file = true;
            markers.sections = std::mem::take(&mut markers.node_pg_migrate_sections);
        }
        markers
    }

    fn read_comment(&mut self, comment: &str, start: usize) {
        if let Some(options) = sql_migrate_options(comment) {
            self.open_section(start, options.contains(&"notransaction"), false);
            return;
        }
        if is_goose_no_transaction(comment) {
            self.runner_file = true;
            self.file_opts_out = true;
            return;
        }
        let lowercase = comment.to_ascii_lowercase();
        let words: Vec<&str> = lowercase.split_whitespace().collect();
        match words.as_slice() {
            ["+goose", direction, ..] if is_direction(direction) => self.open_section(start, false, false),
            [first, ..] if matches!(*first, "migrate:up" | "migrate:down") => {
                self.open_section(start, is_dbmate_no_transaction(comment), true);
            }
            _ if is_node_pg_migrate_marker(comment) => self.node_pg_migrate_sections.push(SectionMarker {
                start,
                opts_out: false,
                sent_as_one_string: false,
            }),
            _ => {}
        }
    }

    fn open_section(&mut self, start: usize, opts_out: bool, sent_as_one_string: bool) {
        self.runner_file = true;
        self.sections.push(SectionMarker {
            start,
            opts_out,
            sent_as_one_string,
        });
    }
}

/// Whether `word` names a direction of a goose marker (the comment is
/// lower-cased).
fn is_direction(word: &str) -> bool {
    matches!(word, "up" | "down")
}

/// The options of a sql-migrate `-- +migrate Up` or `Down` marker. sql-migrate
/// reads the command and its options case-sensitively, and only these two
/// commands open a section: `StatementBegin`, `StatementEnd` and a lower-case
/// `up` do not.
fn sql_migrate_options(comment: &str) -> Option<Vec<&str>> {
    let mut words = comment.split_whitespace();
    (words.next() == Some("+migrate") && matches!(words.next(), Some("Up" | "Down"))).then(|| words.collect())
}

/// node-pg-migrate's marker: a comment that is `Up Migration` or `Down
/// Migration` after its dashes and spaces, in any case, and nothing else.
fn is_node_pg_migrate_marker(comment: &str) -> bool {
    let lowercase = comment.to_ascii_lowercase();
    let mut words = lowercase
        .trim_start_matches(|c: char| c == '-' || c.is_whitespace())
        .split_whitespace();
    matches!(
        (words.next(), words.next(), words.next()),
        (Some("up" | "down"), Some("migration"), None)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The transaction of each section of `sql`, whose statements are `;`-terminated
    /// lines.
    fn wraps(mode: MigrationTransaction, sql: &str) -> Vec<Option<TransactionOrigin>> {
        let starts: Vec<usize> = sql.match_indices("SELECT").map(|(offset, _)| offset).collect();
        let sections = mode.sections(sql, &SqlDialect::PostgreSQL, &starts);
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
            (MigrationTransaction::Auto, "-- +migrate Up\nSELECT 1;", runner),
            (MigrationTransaction::Auto, "-- +migrate Down\nSELECT 1;", runner),
            (
                MigrationTransaction::Auto,
                "-- +migrate Up notransaction\nSELECT 1;",
                None,
            ),
            (
                MigrationTransaction::Auto,
                "-- +migrate notransaction\n-- +migrate Up\nSELECT 1;",
                runner,
            ),
            (
                MigrationTransaction::PerFile,
                "-- +migrate notransaction\nSELECT 1;",
                runner,
            ),
            (MigrationTransaction::Auto, "-- +migrate up\nSELECT 1;", None),
            (MigrationTransaction::Auto, "-- +migrate DOWN\nSELECT 1;", None),
            (
                MigrationTransaction::Auto,
                "-- +migrate Up NOTRANSACTION\nSELECT 1;",
                runner,
            ),
            (MigrationTransaction::Auto, "-- Up Migration for users\nSELECT 1;", None),
            (MigrationTransaction::Auto, "-- Up Migration\nSELECT 1;", runner),
            (MigrationTransaction::Disabled, "-- +migrate Up\nSELECT 1;", None),
            (MigrationTransaction::Auto, "-- Down Migration\nSELECT 1;", runner),
            (MigrationTransaction::Auto, "--- up   MIGRATION\nSELECT 1;", runner),
            (MigrationTransaction::Disabled, "-- Up Migration\nSELECT 1;", None),
            (MigrationTransaction::Auto, "-- Up to date\nSELECT 1;", None),
            (MigrationTransaction::Auto, "-- Migration notes\nSELECT 1;", None),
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
            [None, Some(TransactionOrigin::Runner), None]
        );
        let goose = "-- +goose Up\nSELECT 1;\n-- +goose Down\nSELECT 2;\n";
        assert_eq!(
            wraps(MigrationTransaction::Auto, goose),
            [None, Some(TransactionOrigin::Runner), Some(TransactionOrigin::Runner)]
        );
    }

    #[test]
    fn sql_migrate_and_node_pg_migrate_sections_are_each_their_own_transaction() {
        let runner = Some(TransactionOrigin::Runner);
        let sql_migrate = "-- +migrate Up\nSELECT 1;\n-- +migrate Down\nSELECT 2;\n";
        assert_eq!(wraps(MigrationTransaction::Auto, sql_migrate), [None, runner, runner]);
        let node = "-- Up Migration\nSELECT 1;\n-- Down Migration\nSELECT 2;\n";
        assert_eq!(wraps(MigrationTransaction::Auto, node), [None, runner, runner]);
        let mixed = "-- +migrate Up notransaction\nSELECT 1;\n-- +migrate Down\nSELECT 2;\n";
        assert_eq!(wraps(MigrationTransaction::Auto, mixed), [None, None, runner]);
    }

    #[test]
    fn node_pg_migrate_markers_count_only_in_a_file_without_another_runners_marker() {
        let runner = Some(TransactionOrigin::Runner);
        let cases = [
            ("-- migrate:up\n-- Up migration\nSELECT 1;", 2, runner),
            ("-- +goose Up\n-- Up migration for users\nSELECT 1;", 2, runner),
            ("-- Up Migration\n-- +goose Up\nSELECT 1;", 2, runner),
            ("-- +goose NO TRANSACTION\n-- Up Migration\nSELECT 1;", 1, None),
            ("-- +migrate Up\n-- Down Migration\nSELECT 1;", 2, runner),
            ("-- Up Migration\nSELECT 1;\n-- Down Migration\nSELECT 2;", 3, runner),
        ];
        for (sql, section_count, last) in cases {
            let wrapped = wraps(MigrationTransaction::Auto, sql);
            assert_eq!(wrapped.len(), section_count, "{sql:?}");
            assert_eq!(wrapped.last().copied().flatten(), last, "{sql:?}");
        }
    }

    #[test]
    fn sql_migrate_statement_markers_do_not_open_a_section() {
        let sql = "-- +migrate Up\n-- +migrate StatementBegin\nSELECT 1;\n-- +migrate StatementEnd\n";
        assert_eq!(
            wraps(MigrationTransaction::Auto, sql),
            [None, Some(TransactionOrigin::Runner)]
        );
    }

    #[test]
    fn sql_migrate_statement_markers_inside_the_up_section_leave_the_down_section_its_own() {
        let sql = "-- +migrate Up\n-- +migrate StatementBegin\nSELECT 1;\n-- +migrate StatementEnd\n\
                   -- +migrate Down\nSELECT 2;\n";
        let runner = Some(TransactionOrigin::Runner);
        assert_eq!(wraps(MigrationTransaction::Auto, sql), [None, runner, runner]);
    }

    #[test]
    fn sql_migrate_notransaction_statements_are_not_sent_as_one_string() {
        let sql = "-- +migrate Up notransaction\nSELECT 1;\nSELECT 2;\n";
        for mode in [
            MigrationTransaction::Auto,
            MigrationTransaction::PerFile,
            MigrationTransaction::Disabled,
        ] {
            assert_eq!(wraps(mode, sql).pop().unwrap(), None, "{mode:?}");
        }
    }

    #[test]
    fn crlf_marker_lines_are_read_like_lf_ones() {
        let runner = Some(TransactionOrigin::Runner);
        let cases = [
            ("-- migrate:up\r\nSELECT 1;\r\n", runner),
            ("-- migrate:up transaction:false\r\nSELECT 1;\r\n", None),
            ("-- +goose Up\r\nSELECT 1;\r\n", runner),
            ("-- +goose NO TRANSACTION\r\n-- +goose Up\r\nSELECT 1;\r\n", None),
            ("-- +migrate Up\r\nSELECT 1;\r\n", runner),
            ("-- +migrate Up notransaction\r\nSELECT 1;\r\n", None),
            ("-- Up Migration\r\nSELECT 1;\r\n", runner),
        ];
        for (sql, expected) in cases {
            let wrapped = wraps(MigrationTransaction::Auto, sql);
            assert_eq!(wrapped.len(), 2, "{sql:?}");
            assert_eq!(wrapped[1], expected, "{sql:?}");
        }
    }

    #[test]
    fn text_before_the_first_marker_is_inert_and_never_wrapped() {
        let inert = |mode: MigrationTransaction, sql: &str| {
            let sections = mode.sections(sql, &SqlDialect::PostgreSQL, &[]);
            (0..sections.0.len())
                .map(|index| (sections.get(index).inert, sections.get(index).wrap))
                .collect::<Vec<_>>()
        };
        let runner = Some(TransactionOrigin::Runner);
        for mode in [
            MigrationTransaction::Auto,
            MigrationTransaction::PerFile,
            MigrationTransaction::Disabled,
        ] {
            let wrapped = if mode == MigrationTransaction::Disabled {
                None
            } else {
                runner
            };
            assert_eq!(
                inert(mode, "SELECT 1;\n-- migrate:up\nSELECT 2;"),
                [(true, None), (false, wrapped)],
                "{mode:?}"
            );
        }
        assert_eq!(
            inert(MigrationTransaction::PerFile, "SELECT 1;"),
            [(false, runner)],
            "a file without a marker is one section that runs"
        );
        assert_eq!(
            inert(
                MigrationTransaction::Auto,
                "-- +goose NO TRANSACTION\n-- +goose Up\nSELECT 1;"
            ),
            [(true, None), (false, None)]
        );
        for sql in [
            "SELECT 1;\n-- +migrate Up\nSELECT 2;",
            "SELECT 1;\n-- Up Migration\nSELECT 2;",
        ] {
            assert_eq!(
                inert(MigrationTransaction::Auto, sql),
                [(true, None), (false, runner)],
                "{sql:?}"
            );
        }
    }

    #[test]
    fn dbmate_multi_statement_section_is_detected_whatever_the_mode() {
        let several = "-- migrate:up transaction:false\nSELECT 1;\nSELECT 2;\n";
        let single = "-- migrate:up transaction:false\nSELECT 1;\n";
        let wrapped_section = "-- migrate:up\nSELECT 1;\nSELECT 2;\n";
        for mode in [
            MigrationTransaction::Auto,
            MigrationTransaction::PerFile,
            MigrationTransaction::Disabled,
        ] {
            assert_eq!(
                wraps(mode, several).pop().unwrap(),
                Some(TransactionOrigin::MultiStatement),
                "{mode:?}"
            );
            assert_eq!(wraps(mode, single).pop().unwrap(), None, "{mode:?}");
        }
        assert_eq!(
            wraps(MigrationTransaction::Disabled, wrapped_section).pop().unwrap(),
            None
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
        let sections = MigrationTransaction::Auto.sections(sql, &SqlDialect::PostgreSQL, &[0, 24, 51]);
        let indices: Vec<usize> = [Some(0), Some(24), Some(51), None]
            .into_iter()
            .map(|offset| sections.index_of(offset))
            .collect();
        assert_eq!(indices, [0, 1, 2, 1]);
    }

    #[test]
    fn a_statement_without_an_offset_is_in_the_first_section_the_runner_runs() {
        let marked =
            MigrationTransaction::Auto.sections("SELECT 0;\n-- migrate:up\nSELECT 1;\n", &SqlDialect::PostgreSQL, &[]);
        assert!(marked.get(0).inert);
        assert_eq!(marked.index_of(None), 1);
        let plain = MigrationTransaction::Auto.sections("SELECT 0;\n", &SqlDialect::PostgreSQL, &[]);
        assert_eq!(plain.index_of(None), 0);
    }

    #[test]
    fn marker_inside_a_statement_line_is_ignored() {
        let sections = MigrationTransaction::Auto.sections("SELECT 1; -- migrate:up\n", &SqlDialect::PostgreSQL, &[0]);
        assert_eq!(sections.0.len(), 1);
        assert_eq!(sections.get(0).wrap, None);
    }

    #[test]
    fn a_marker_inside_a_body_string_or_block_comment_is_text() {
        let runner = Some(TransactionOrigin::Runner);
        let cases = [
            "-- migrate:up\nCREATE FUNCTION f() RETURNS int AS $$\n-- migrate:down\nSELECT 1;\n$$ LANGUAGE sql;\nSELECT 2;\n",
            "-- +goose Up\nSELECT 'a\n-- +goose Down\nb';\nSELECT 2;\n",
            "-- migrate:up\n/*\n-- migrate:down transaction:false\n*/\nSELECT 2;\n",
            "-- +goose Up\nCREATE FUNCTION f() RETURNS int AS $tag$\n  -- +goose NO TRANSACTION\n$tag$ LANGUAGE sql;\n",
        ];
        for sql in cases {
            let wrapped = wraps(MigrationTransaction::Auto, sql);
            assert_eq!(wrapped, [None, runner], "{sql:?}");
        }
    }

    #[test]
    fn a_marker_after_a_comment_line_or_a_closed_body_still_counts() {
        let sql = "-- note\n-- migrate:up\nCREATE FUNCTION f() RETURNS int AS $$ SELECT 1 $$ LANGUAGE sql;\n-- migrate:down transaction:false\nSELECT 2;\n";

        assert_eq!(
            wraps(MigrationTransaction::Auto, sql),
            [None, Some(TransactionOrigin::Runner), None]
        );
    }
}
