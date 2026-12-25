//! Reading the "up" part of migration files.
//!
//! Migration tools keep both directions of a change together, and only the up
//! direction describes the schema. Replaying a down section against the catalog
//! undoes the change it just applied.
//!
//! Three single-file layouts are understood, each with its own section markers:
//!
//! | Tool            | Up marker           | Down marker           | Statement markers                   |
//! |-----------------|---------------------|-----------------------|-------------------------------------|
//! | dbmate          | `-- migrate:up`     | `-- migrate:down`     | none                                |
//! | goose           | `-- +goose Up`      | `-- +goose Down`      | `-- +goose StatementBegin` / `End`  |
//! | node-pg-migrate | `-- Up Migration`   | `-- Down Migration`   | none                                |
//!
//! node-pg-migrate finds its markers with the case-insensitive pattern
//! `--[\s-]*(up|down)\s+migration`, so `--Up Migration` and `-- - down migration`
//! count too. A node-pg-migrate file without any marker is an up migration as a
//! whole.
//!
//! [`up_section`] reads one format strictly and rejects a malformed file. It
//! returns the whole file with everything outside the up section blanked, so
//! byte offsets and line numbers still point into the original file.
//! [`strip_down_section`] is the lenient reader the catalog applies to schema
//! files read as written: it drops everything from the first dbmate or goose
//! down marker and leaves a file without such markers untouched. It does not
//! know node-pg-migrate, whose loose pattern also matches ordinary comments.
//!
//! A marker is a `--` comment that is the only thing on its line and starts
//! outside any string, block comment or dollar-quoted body, so a function body
//! that mentions `-- migrate:down` does not end the up section. A leading byte
//! order mark is ignored.

use std::borrow::Cow;
use std::ops::Range;

use crate::dialect::SqlDialect;
use crate::errors::ScytheError;
use crate::sql_scan::{LexOptions, outside_mask, sql_regions};
use crate::sql_split::line_starts;

const BYTE_ORDER_MARK: char = '\u{FEFF}';

/// A single-file migration layout with up and down sections.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SectionFormat {
    /// dbmate: `-- migrate:up` and `-- migrate:down` sections.
    Dbmate,
    /// goose: `-- +goose Up` and `-- +goose Down` sections, with optional
    /// `-- +goose StatementBegin` / `-- +goose StatementEnd` pairs.
    Goose,
    /// node-pg-migrate: `-- Up Migration` and `-- Down Migration` sections.
    NodePgMigrate,
}

impl SectionFormat {
    fn up_marker(self) -> &'static str {
        match self {
            Self::Dbmate => "-- migrate:up",
            Self::Goose => "-- +goose Up",
            Self::NodePgMigrate => "-- Up Migration",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Directive {
    Up,
    Down,
    StatementBegin,
    StatementEnd,
    // goose `-- +goose NO TRANSACTION`, which applies to the whole file.
    NoTransaction,
}

// One line of a migration file and the marker it holds, if any.
struct Line {
    number: usize,
    start: usize,
    end: usize,
    marker: Option<(SectionFormat, Directive)>,
    // The marker tells the tool to run the file without a transaction.
    no_transaction: bool,
}

// The format and meaning of a migration marker line, or `None` for any other
// line. A marker is a `--` comment that is the only thing on its line.
fn parse_directive(line: &str) -> Option<(SectionFormat, Directive)> {
    let comment = line.trim().strip_prefix("--")?;
    parse_dbmate(comment)
        .or_else(|| parse_goose(comment))
        .or_else(|| parse_node_pg_migrate(comment))
}

fn parse_dbmate(comment: &str) -> Option<(SectionFormat, Directive)> {
    let directive = match comment.split_whitespace().next()?.to_ascii_lowercase().as_str() {
        "migrate:up" => Directive::Up,
        "migrate:down" => Directive::Down,
        _ => return None,
    };
    Some((SectionFormat::Dbmate, directive))
}

fn parse_goose(comment: &str) -> Option<(SectionFormat, Directive)> {
    if is_goose_no_transaction(comment) {
        return Some((SectionFormat::Goose, Directive::NoTransaction));
    }
    let mut words = comment.split_whitespace();
    if !words.next()?.eq_ignore_ascii_case("+goose") {
        return None;
    }
    let directive = match words.next()?.to_ascii_lowercase().as_str() {
        "up" => Directive::Up,
        "down" => Directive::Down,
        "statementbegin" => Directive::StatementBegin,
        "statementend" => Directive::StatementEnd,
        _ => return None,
    };
    Some((SectionFormat::Goose, directive))
}

/// Whether `comment`, the text after a `--`, is goose's `+goose NO TRANSACTION`
/// directive, which runs the whole file outside a transaction.
pub fn is_goose_no_transaction(comment: &str) -> bool {
    let mut words = comment.split_whitespace();
    let mut next_is = |expected: &str| words.next().is_some_and(|word| word.eq_ignore_ascii_case(expected));
    next_is("+goose") && next_is("no") && next_is("transaction")
}

/// Whether `comment`, the text after a `--`, is a dbmate `migrate:up` or
/// `migrate:down` marker carrying the `transaction:false` option, which runs
/// that section outside a transaction.
pub fn is_dbmate_no_transaction(comment: &str) -> bool {
    let mut words = comment.split_whitespace();
    let is_marker = words
        .next()
        .is_some_and(|word| word.eq_ignore_ascii_case("migrate:up") || word.eq_ignore_ascii_case("migrate:down"));
    is_marker && words.any(|word| word.eq_ignore_ascii_case("transaction:false"))
}

// Whether the marker on `raw` opts the file out of its transaction: goose's
// `NO TRANSACTION` anywhere, or `transaction:false` on dbmate's up marker.
fn opts_out_of_transaction(marker: Option<(SectionFormat, Directive)>, raw: &str) -> bool {
    let comment = raw.trim().strip_prefix("--").unwrap_or_default();
    match marker {
        Some((SectionFormat::Goose, Directive::NoTransaction)) => true,
        Some((SectionFormat::Dbmate, Directive::Up)) => is_dbmate_no_transaction(comment),
        _ => false,
    }
}

// node-pg-migrate's own pattern, `--[\s-]*(up|down)\s+migration` ignoring
// case, applied to what follows the leading `--`. The word after `migration`
// may continue (`-- Up Migrations`), as it does there.
fn parse_node_pg_migrate(comment: &str) -> Option<(SectionFormat, Directive)> {
    let mut words = comment
        .trim_start_matches(|character: char| character == '-' || character.is_whitespace())
        .split_whitespace();
    let directive = match words.next()?.to_ascii_lowercase().as_str() {
        "up" => Directive::Up,
        "down" => Directive::Down,
        _ => return None,
    };
    let keyword = words.next()?.get(.."migration".len())?;
    keyword
        .eq_ignore_ascii_case("migration")
        .then_some((SectionFormat::NodePgMigrate, directive))
}

/// `sql` with a leading byte order mark replaced by as many spaces, so every
/// offset into the result is an offset into `sql`.
pub fn without_byte_order_mark(sql: &str) -> Cow<'_, str> {
    match sql.strip_prefix(BYTE_ORDER_MARK) {
        Some(rest) => Cow::Owned(format!("{}{rest}", " ".repeat(BYTE_ORDER_MARK.len_utf8()))),
        None => Cow::Borrowed(sql),
    }
}

// The lines of `text`, each with its marker when it is one. A line is a marker
// only when its first non-space byte opens a comment, not when it falls inside
// a string, a block comment or a dollar-quoted body.
// Lines end where the dialect ends a `--` comment, so a marker after a lone
// carriage return is found wherever SQL after it would run.
fn lines(text: &str, regions: &[Range<usize>], options: LexOptions) -> Vec<Line> {
    let starts = line_starts(text, options.cr_ends_line_comments);
    let ends = starts.iter().copied().skip(1).chain([text.len()]);
    starts
        .iter()
        .copied()
        .zip(ends)
        .filter(|(start, end)| start < end)
        .enumerate()
        .map(|(index, (start, end))| {
            let raw = &text[start..end];
            let first_byte = end - raw.trim_start().len();
            let opens_region = regions.binary_search_by_key(&first_byte, |region| region.start).is_ok();
            let marker = if opens_region { parse_directive(raw) } else { None };
            Line {
                number: index + 1,
                start,
                end,
                marker,
                no_transaction: opts_out_of_transaction(marker, raw),
            }
        })
        .collect()
}

// The start of the first dbmate or goose down marker that is not inside a
// goose `StatementBegin` / `StatementEnd` body. node-pg-migrate markers are
// ignored: its loose pattern also matches ordinary comments, so only a reader
// told the file is node-pg-migrate may act on them.
fn first_down_marker(lines: &[Line]) -> Option<usize> {
    let mut in_statement = false;
    for line in lines {
        match line.marker {
            Some((SectionFormat::NodePgMigrate, _)) => {}
            Some((_, Directive::StatementBegin)) => in_statement = true,
            Some((_, Directive::StatementEnd)) => in_statement = false,
            Some((_, Directive::Down)) if !in_statement => return Some(line.start),
            _ => {}
        }
    }
    None
}

/// `sql` up to the first dbmate or goose down marker line. The down section
/// undoes the change and must not feed the catalog. A file without such a
/// marker is returned whole, node-pg-migrate markers included: use
/// [`up_section`] to read a node-pg-migrate file.
pub(crate) fn strip_down_section(sql: &str, options: LexOptions) -> Cow<'_, str> {
    let text = without_byte_order_mark(sql);
    let end = first_down_marker(&lines(&text, &sql_regions(&text, options), options)).unwrap_or(text.len());
    match text {
        Cow::Borrowed(text) => Cow::Borrowed(&text[..end]),
        Cow::Owned(mut text) => {
            text.truncate(end);
            Cow::Owned(text)
        }
    }
}

/// `sql` as the plain schema reader sees it: a leading byte order mark blanked
/// and the file cut at its first dbmate or goose down marker line (see
/// [`Catalog::from_ddl_with_dialect`](crate::catalog::Catalog::from_ddl_with_dialect)).
pub fn without_down_section<'a>(sql: &'a str, dialect: &SqlDialect) -> Cow<'a, str> {
    strip_down_section(sql, LexOptions::for_dialect(dialect))
}

/// The 1-based line of a dbmate, goose or node-pg-migrate down marker that
/// [`without_down_section`] does not safely leave out, for a reader that must
/// neither run a down section nor silently drop part of the schema: SQL follows
/// a marker the cut keeps (node-pg-migrate's, or one inside an unclosed goose
/// `StatementBegin`), the cut is made at a marker with no up marker before it,
/// or a dbmate or goose up marker follows the cut, which drops what it opens.
pub fn unsafe_down_marker(sql: &str, dialect: &SqlDialect) -> Option<usize> {
    let options = LexOptions::for_dialect(dialect);
    let text = without_byte_order_mark(sql);
    let regions = sql_regions(&text, options);
    let outside = outside_mask(text.len(), &regions);
    let lines = lines(&text, &regions, options);
    let cut = first_down_marker(&lines).unwrap_or(text.len());
    let cut_line = lines.iter().find(|line| line.start == cut).map(|line| line.number);
    let mut up = Vec::new();
    for line in &lines {
        match line.marker {
            // node-pg-migrate's loose pattern also matches ordinary comments.
            Some((format, Directive::Up)) if line.start > cut && format != SectionFormat::NodePgMigrate => {
                return cut_line;
            }
            Some((format, Directive::Up)) => up.push(format),
            Some((format, Directive::Down)) => {
                let unsafe_cut = line.start == cut && !up.contains(&format);
                let runs = line.end < cut && has_code(&text[line.end..cut], &outside[line.end..cut], cut - line.end);
                if unsafe_cut || runs {
                    return Some(line.number);
                }
            }
            _ => {}
        }
    }
    None
}

/// The up section of a single-file `format` migration, as the whole file with
/// everything outside the section (the markers included) blanked: every such
/// byte becomes a space and every `\n` stays. Byte offsets and line numbers of
/// the result are those of `sql`, so findings still point into the file.
///
/// `dialect` selects the comment and string syntax that decides whether a
/// marker is one and whether SQL precedes the up marker.
///
/// Errors instead of guessing when the file is malformed: no up marker, a
/// second up marker, a down marker before the up marker, SQL before the up
/// marker, or unbalanced goose `StatementBegin` / `StatementEnd` markers in the
/// up section. Markers of the other format are ordinary comments.
pub fn up_section(sql: &str, format: SectionFormat, dialect: &SqlDialect) -> Result<String, ScytheError> {
    read_up_section(sql, format, dialect).map(|section| section.sql)
}

/// The up section of a migration file, as [`up_section`] returns it, and whether
/// the file's own markers ask the tool to run it outside a transaction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpSection {
    /// The whole file with everything outside the up section blanked.
    pub sql: String,
    /// goose `-- +goose NO TRANSACTION`, or `transaction:false` on dbmate's up
    /// marker (see [`is_goose_no_transaction`] and [`is_dbmate_no_transaction`]).
    pub no_transaction: bool,
}

/// [`up_section`] together with the no-transaction directive of the file.
pub fn read_up_section(sql: &str, format: SectionFormat, dialect: &SqlDialect) -> Result<UpSection, ScytheError> {
    let options = LexOptions::for_dialect(dialect);
    let text = without_byte_order_mark(sql);
    let regions = sql_regions(&text, options);
    let lines = lines(&text, &regions, options);
    let up = up_range(&text, &lines, &outside_mask(text.len(), &regions), format)?;
    let no_transaction = lines
        .iter()
        .any(|line| line.no_transaction && line.marker.is_some_and(|(found, _)| found == format));
    Ok(UpSection {
        sql: blank_outside(&text, &up),
        no_transaction,
    })
}

fn up_range(text: &str, lines: &[Line], outside: &[bool], format: SectionFormat) -> Result<Range<usize>, ScytheError> {
    let mut up_start = None;
    let mut open_statement = None;

    for line in lines {
        let directive = line
            .marker
            .filter(|(found, _)| *found == format)
            .map(|(_, directive)| directive);

        match (directive, up_start) {
            (Some(Directive::Up), Some(_)) => {
                return Err(malformed(format, line.number, "has a second up marker"));
            }
            (Some(Directive::Up), None) => {
                if has_code(text, outside, line.start) {
                    return Err(malformed(format, line.number, "has SQL before the up marker"));
                }
                up_start = Some(line.end);
            }
            (Some(Directive::Down), None) => {
                return Err(malformed(format, line.number, "has a down marker before the up marker"));
            }
            (Some(Directive::Down), Some(start)) => {
                ensure_statements_closed(format, open_statement)?;
                return Ok(start..line.start);
            }
            (Some(Directive::StatementBegin), Some(_)) => {
                if open_statement.replace(line.number).is_some() {
                    return Err(malformed(
                        format,
                        line.number,
                        "nests StatementBegin inside StatementBegin",
                    ));
                }
            }
            (Some(Directive::StatementEnd), Some(_)) => {
                if open_statement.take().is_none() {
                    return Err(malformed(
                        format,
                        line.number,
                        "has StatementEnd without StatementBegin",
                    ));
                }
            }
            (Some(Directive::StatementBegin | Directive::StatementEnd | Directive::NoTransaction) | None, _) => {}
        }
    }

    if format == SectionFormat::NodePgMigrate && up_start.is_none() {
        return Ok(0..text.len());
    }
    let start = up_start.ok_or_else(|| {
        ScytheError::syntax(format!(
            "malformed {format:?} migration: no `{}` marker found",
            format.up_marker()
        ))
    })?;
    ensure_statements_closed(format, open_statement)?;
    Ok(start..text.len())
}

// `text` with every byte outside `keep` replaced by a space, except `\n` and a
// `\r` that ends a line on its own.
fn blank_outside(text: &str, keep: &Range<usize>) -> String {
    let mut blanked = String::with_capacity(text.len());
    for (index, character) in text.char_indices() {
        let lone_cr = character == '\r' && text.as_bytes().get(index + 1) != Some(&b'\n');
        if keep.contains(&index) || character == '\n' || lone_cr {
            blanked.push(character);
        } else {
            blanked.extend(std::iter::repeat_n(' ', character.len_utf8()));
        }
    }
    blanked
}

// Whether `sql[..end]` holds anything but whitespace and comments.
fn has_code(sql: &str, outside: &[bool], end: usize) -> bool {
    sql.as_bytes()[..end]
        .iter()
        .zip(outside)
        .any(|(byte, is_outside)| *is_outside && !byte.is_ascii_whitespace())
}

fn ensure_statements_closed(format: SectionFormat, open_statement: Option<usize>) -> Result<(), ScytheError> {
    match open_statement {
        Some(line_number) => Err(malformed(
            format,
            line_number,
            "has a StatementBegin that is never closed",
        )),
        None => Ok(()),
    }
}

fn malformed(format: SectionFormat, line_number: usize, problem: &str) -> ScytheError {
    ScytheError::syntax(format!("malformed {format:?} migration: line {line_number} {problem}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    const POSTGRES: LexOptions = LexOptions::POSTGRESQL;

    // `text` with every byte but `\n` replaced by a space, which is what
    // `up_section` does to everything outside the up section.
    fn blank(text: &str) -> String {
        text.bytes()
            .map(|byte| if byte == b'\n' { '\n' } else { ' ' })
            .collect()
    }

    fn read_up(sql: &str, format: SectionFormat) -> String {
        up_section(sql, format, &SqlDialect::PostgreSQL).unwrap()
    }

    #[test]
    fn should_skip_the_down_section_of_a_single_file_migration() {
        let cases = [
            (
                "-- migrate:up\nCREATE TABLE t (id int);\n-- migrate:down\nDROP TABLE t;\n",
                "-- migrate:up\nCREATE TABLE t (id int);\n",
            ),
            (
                "-- migrate:up transaction:false\nSELECT 1;\n--migrate:down\nDROP TABLE t;",
                "-- migrate:up transaction:false\nSELECT 1;\n",
            ),
            (
                "-- +goose Up\nCREATE TABLE t (id int);\n-- +goose Down\nDROP TABLE t;\n",
                "-- +goose Up\nCREATE TABLE t (id int);\n",
            ),
            (
                "-- +goose Up\nSELECT 1;\n  -- +goose down\nDROP TABLE t;",
                "-- +goose Up\nSELECT 1;\n",
            ),
            ("-- +goose Down\nDROP TABLE t;", ""),
            (
                "CREATE TABLE t (id int); -- migrate:down is not at line start\n",
                "CREATE TABLE t (id int); -- migrate:down is not at line start\n",
            ),
            (
                "-- +goose StatementBegin\nSELECT 1;\n-- +goose StatementEnd\n",
                "-- +goose StatementBegin\nSELECT 1;\n-- +goose StatementEnd\n",
            ),
            (
                "CREATE TABLE t (id int);\nDROP TABLE t;\n",
                "CREATE TABLE t (id int);\nDROP TABLE t;\n",
            ),
        ];
        for (input, expected) in cases {
            assert_eq!(strip_down_section(input, POSTGRES), expected, "{input:?}");
        }
    }

    #[test]
    fn should_cut_the_down_section_for_every_dialect_through_the_public_reader() {
        let down = "-- migrate:up\nCREATE TABLE t (id int);\n-- migrate:down\nDROP TABLE t;\n";
        let kept = "-- migrate:up\nCREATE TABLE t (id int);\n";
        for dialect in [
            SqlDialect::PostgreSQL,
            SqlDialect::MySQL,
            SqlDialect::SQLite,
            SqlDialect::MsSql,
        ] {
            assert_eq!(without_down_section(down, &dialect), kept, "{dialect:?}");
        }
        let bom = format!("\u{FEFF}{down}");
        assert_eq!(
            without_down_section(&bom, &SqlDialect::PostgreSQL),
            format!("   {kept}")
        );
        let plain = "CREATE TABLE t (id int);\n";
        assert!(matches!(
            without_down_section(plain, &SqlDialect::PostgreSQL),
            Cow::Borrowed(text) if text == plain
        ));
    }

    #[test]
    fn should_end_a_marker_line_at_a_lone_carriage_return_where_the_dialect_does() {
        for (up, down) in [("-- +goose Up", "-- +goose Down"), ("-- migrate:up", "-- migrate:down")] {
            let sql = format!("{up}\rCREATE TABLE t (id int);\r{down}\rDROP TABLE t;\r");
            let kept = format!("{up}\rCREATE TABLE t (id int);\r");
            assert_eq!(without_down_section(&sql, &SqlDialect::PostgreSQL), kept);
        }
        let sql = "-- +goose Up\rCREATE TABLE t (id int);\r-- +goose Down\rDROP TABLE t;\r";
        let up = up_section(sql, SectionFormat::Goose, &SqlDialect::PostgreSQL).unwrap();
        // The line breaks stay, so a finding keeps its line.
        assert_eq!(up.matches('\r').count(), 4);
        assert_eq!(up.trim(), "CREATE TABLE t (id int);");
    }

    #[test]
    fn should_ignore_a_byte_order_mark_when_stripping_the_down_section() {
        let input = "\u{FEFF}-- migrate:up\r\nCREATE TABLE t (id int);\r\n-- migrate:down\r\nDROP TABLE t;\r\n";

        let kept = strip_down_section(input, POSTGRES);

        assert_eq!(kept, "   -- migrate:up\r\nCREATE TABLE t (id int);\r\n");
    }

    #[test]
    fn should_not_take_a_marker_inside_a_string_comment_or_body_for_a_down_marker() {
        let cases = [
            "CREATE FUNCTION f() RETURNS int AS $$\n-- migrate:down\nSELECT 1;\n$$ LANGUAGE sql;\n",
            "/*\n-- migrate:down\n*/\nSELECT 1;\n",
            "SELECT 'a\n-- +goose Down\nb';\n",
            "-- +goose StatementBegin\nSELECT 1;\n-- migrate:down\nSELECT 2;\n-- +goose StatementEnd\n",
            "-- +goose StatementBegin\nSELECT 1;\n-- +goose Down\nSELECT 2;\n-- +goose StatementEnd\n",
        ];
        for input in cases {
            assert_eq!(strip_down_section(input, POSTGRES), input, "{input:?}");
        }
    }

    #[test]
    fn should_report_a_down_marker_before_a_later_up_marker() {
        for (up, down) in [("-- +goose Up", "-- +goose Down"), ("-- migrate:up", "-- migrate:down")] {
            let sql = format!("{up}\nCREATE TABLE a (i int);\n{down}\nDROP TABLE a;\n{up}\nCREATE TABLE b (i int);\n");
            assert_eq!(unsafe_down_marker(&sql, &SqlDialect::PostgreSQL), Some(3), "{sql}");
            let ordinary = format!("{up}\nCREATE TABLE a (i int);\n{down}\nDROP TABLE a;\n");
            assert_eq!(
                unsafe_down_marker(&ordinary, &SqlDialect::PostgreSQL),
                None,
                "{ordinary}"
            );
        }
    }

    #[test]
    fn should_read_the_up_section_of_a_well_formed_migration() {
        let cases = [
            (
                SectionFormat::Dbmate,
                "-- migrate:up\nCREATE TABLE t (id int);\n-- migrate:down\nDROP TABLE t;\n",
                format!(
                    "{}CREATE TABLE t (id int);\n{}",
                    blank("-- migrate:up\n"),
                    blank("-- migrate:down\nDROP TABLE t;\n")
                ),
            ),
            (
                SectionFormat::Dbmate,
                "-- migrate:up transaction:false\nCREATE TABLE t (id int);\n",
                format!(
                    "{}CREATE TABLE t (id int);\n",
                    blank("-- migrate:up transaction:false\n")
                ),
            ),
            (
                SectionFormat::Dbmate,
                "-- migrate:up\n-- migrate:down\nDROP TABLE t;\n",
                blank("-- migrate:up\n-- migrate:down\nDROP TABLE t;\n"),
            ),
            (
                SectionFormat::Dbmate,
                "/* header */\n-- notes\n\n-- migrate:up\nSELECT 1;\n",
                format!("{}SELECT 1;\n", blank("/* header */\n-- notes\n\n-- migrate:up\n")),
            ),
            (
                SectionFormat::Goose,
                "-- +goose Up\nCREATE TABLE t (id int);\n-- +goose Down\nDROP TABLE t;\n",
                format!(
                    "{}CREATE TABLE t (id int);\n{}",
                    blank("-- +goose Up\n"),
                    blank("-- +goose Down\nDROP TABLE t;\n")
                ),
            ),
            (
                SectionFormat::Goose,
                "-- +goose Up\n-- +goose StatementBegin\nCREATE FUNCTION f() RETURNS int AS $$ SELECT 1; $$ LANGUAGE sql;\n\
                 -- +goose StatementEnd\n-- +goose Down\nDROP FUNCTION f;\n",
                format!(
                    "{}-- +goose StatementBegin\nCREATE FUNCTION f() RETURNS int AS $$ SELECT 1; $$ LANGUAGE sql;\n\
                     -- +goose StatementEnd\n{}",
                    blank("-- +goose Up\n"),
                    blank("-- +goose Down\nDROP FUNCTION f;\n")
                ),
            ),
            (
                SectionFormat::Goose,
                "-- +goose Up\nSELECT 1;\n-- +goose Down\n-- +goose StatementBegin\nSELECT 2;\n",
                format!(
                    "{}SELECT 1;\n{}",
                    blank("-- +goose Up\n"),
                    blank("-- +goose Down\n-- +goose StatementBegin\nSELECT 2;\n")
                ),
            ),
            (
                SectionFormat::Goose,
                "-- migrate:up\n-- +goose Up\nSELECT 1;\n",
                format!("{}SELECT 1;\n", blank("-- migrate:up\n-- +goose Up\n")),
            ),
        ];
        for (format, input, expected) in cases {
            assert_eq!(read_up(input, format), expected, "{format:?} {input:?}");
        }
    }

    #[test]
    fn should_keep_every_byte_offset_and_line_of_the_file() {
        let input = "-- header \u{e9}\n\n-- +goose Up\n\nCREATE TABLE t (id int);\n-- +goose Down\nDROP TABLE t;\n";

        let up = read_up(input, SectionFormat::Goose);

        assert_eq!(up.len(), input.len());
        assert_eq!(up.matches('\n').count(), input.matches('\n').count());
        let create_line = up.lines().position(|line| line.starts_with("CREATE")).unwrap();
        assert_eq!(create_line, 4);
        assert_eq!(up.find("CREATE"), input.find("CREATE"));
    }

    #[test]
    fn should_ignore_a_byte_order_mark_and_crlf_line_endings() {
        let input = "\u{FEFF}-- migrate:up\r\nCREATE TABLE t (id int);\r\n-- migrate:down\r\nDROP TABLE t;\r\n";

        let up = read_up(input, SectionFormat::Dbmate);

        assert_eq!(up.len(), input.len());
        assert_eq!(
            up,
            format!(
                "{}CREATE TABLE t (id int);\r\n{}",
                blank("\u{FEFF}-- migrate:up\r\n"),
                blank("-- migrate:down\r\nDROP TABLE t;\r\n")
            )
        );
    }

    #[test]
    fn should_not_take_a_marker_inside_a_string_comment_or_body_for_the_down_marker() {
        let cases = [
            (
                SectionFormat::Dbmate,
                "-- migrate:up\nCREATE FUNCTION f() RETURNS int AS $$\n-- migrate:down\nSELECT 1;\n$$ LANGUAGE sql;\n",
            ),
            (
                SectionFormat::Dbmate,
                "-- migrate:up\n/*\n-- migrate:down\n*/\nSELECT 1;\n",
            ),
            (
                SectionFormat::Dbmate,
                "-- migrate:up\nSELECT 'a\n-- migrate:down\nb';\n",
            ),
            (
                SectionFormat::Goose,
                "-- +goose Up\n-- +goose StatementBegin\nSELECT 1;\n-- migrate:down\nSELECT 2;\n-- +goose StatementEnd\n",
            ),
        ];
        for (format, input) in cases {
            let marker = input.lines().next().unwrap();
            let expected = format!("{}{}", blank(&format!("{marker}\n")), &input[marker.len() + 1..]);
            assert_eq!(read_up(input, format), expected, "{format:?} {input:?}");
        }
    }

    #[test]
    fn should_accept_a_mysql_hash_comment_before_the_up_marker_only_for_mysql() {
        let input = "# notes\n-- +goose Up\nSELECT 1;\n";

        let mysql = up_section(input, SectionFormat::Goose, &SqlDialect::MySQL).unwrap();
        let postgres = up_section(input, SectionFormat::Goose, &SqlDialect::PostgreSQL).unwrap_err();

        assert_eq!(mysql, format!("{}SELECT 1;\n", blank("# notes\n-- +goose Up\n")));
        assert!(postgres.message.contains("line 2 has SQL before the up marker"));
    }

    #[test]
    fn should_reject_a_malformed_single_file_migration() {
        let cases = [
            (
                SectionFormat::Dbmate,
                "CREATE TABLE t (id int);\n",
                "no `-- migrate:up` marker",
            ),
            (
                SectionFormat::Dbmate,
                "-- +goose Up\nCREATE TABLE t (id int);\n",
                "no `-- migrate:up` marker",
            ),
            (SectionFormat::Goose, "", "no `-- +goose Up` marker"),
            (
                SectionFormat::Dbmate,
                "-- migrate:down\nDROP TABLE t;\n-- migrate:up\nSELECT 1;\n",
                "line 1 has a down marker before the up marker",
            ),
            (
                SectionFormat::Dbmate,
                "-- migrate:up\nSELECT 1;\n-- migrate:up\nSELECT 2;\n",
                "line 3 has a second up marker",
            ),
            (
                SectionFormat::Goose,
                "SELECT 1;\n-- +goose Up\nSELECT 2;\n",
                "line 2 has SQL before the up marker",
            ),
            (
                SectionFormat::Goose,
                "-- +goose Up\n-- +goose StatementBegin\nSELECT 1;\n",
                "line 2 has a StatementBegin that is never closed",
            ),
            (
                SectionFormat::Goose,
                "-- +goose Up\n-- +goose StatementBegin\nSELECT 1;\n-- +goose Down\n-- +goose StatementEnd\n",
                "line 2 has a StatementBegin that is never closed",
            ),
            (
                SectionFormat::Goose,
                "-- +goose Up\nSELECT 1;\n-- +goose StatementEnd\n",
                "line 3 has StatementEnd without StatementBegin",
            ),
            (
                SectionFormat::Goose,
                "-- +goose Up\n-- +goose StatementBegin\n-- +goose StatementBegin\n",
                "line 3 nests StatementBegin inside StatementBegin",
            ),
        ];
        for (format, input, expected) in cases {
            let error = up_section(input, format, &SqlDialect::PostgreSQL).unwrap_err();
            assert!(
                error.message.contains(expected),
                "{format:?} {input:?}: {}",
                error.message
            );
        }
    }

    #[test]
    fn should_read_the_up_section_of_a_node_pg_migrate_migration() {
        let cases = [
            (
                "-- Up Migration\nCREATE TABLE t (id int);\n-- Down Migration\nDROP TABLE t;\n",
                format!(
                    "{}CREATE TABLE t (id int);\n{}",
                    blank("-- Up Migration\n"),
                    blank("-- Down Migration\nDROP TABLE t;\n")
                ),
            ),
            (
                "--up migration\nSELECT 1;\n  ---- DOWN   MIGRATION\nSELECT 2;\n",
                format!(
                    "{}SELECT 1;\n{}",
                    blank("--up migration\n"),
                    blank("  ---- DOWN   MIGRATION\nSELECT 2;\n")
                ),
            ),
            (
                "-- Up Migration\nSELECT 1;\n",
                format!("{}SELECT 1;\n", blank("-- Up Migration\n")),
            ),
            (
                "-- Up Migration\n-- Down Migration\nDROP TABLE t;\n",
                blank("-- Up Migration\n-- Down Migration\nDROP TABLE t;\n"),
            ),
            (
                "CREATE TABLE t (id int);\nCREATE TABLE u (id int);\n",
                "CREATE TABLE t (id int);\nCREATE TABLE u (id int);\n".to_string(),
            ),
            (
                "-- Up Migration\nSELECT '\n-- Down Migration\n';\n",
                format!("{}SELECT '\n-- Down Migration\n';\n", blank("-- Up Migration\n")),
            ),
        ];
        for (input, expected) in cases {
            assert_eq!(read_up(input, SectionFormat::NodePgMigrate), expected, "{input:?}");
        }
    }

    #[test]
    fn should_reject_a_malformed_node_pg_migrate_migration() {
        let cases = [
            (
                "-- Down Migration\nDROP TABLE t;\n-- Up Migration\nSELECT 1;\n",
                "line 1 has a down marker before the up marker",
            ),
            (
                "-- Up Migration\nSELECT 1;\n-- Up Migration\nSELECT 2;\n",
                "line 3 has a second up marker",
            ),
            (
                "SELECT 1;\n-- Up Migration\nSELECT 2;\n",
                "line 2 has SQL before the up marker",
            ),
        ];
        for (input, expected) in cases {
            let error = up_section(input, SectionFormat::NodePgMigrate, &SqlDialect::PostgreSQL).unwrap_err();
            assert!(error.message.contains(expected), "{input:?}: {}", error.message);
        }
    }

    #[test]
    fn should_not_take_other_comments_for_node_pg_migrate_markers() {
        let cases = [
            "-- Up\n",
            "-- Up Migrate\n",
            "-- migration up\n",
            "SELECT 1; -- Up Migration\n",
            "-- note: Up Migration\n",
        ];
        for input in cases {
            assert_eq!(
                read_up(input, SectionFormat::NodePgMigrate),
                input,
                "{input:?} is not a marker, so the file has none and is read whole"
            );
        }
    }

    #[test]
    fn should_keep_everything_when_the_lenient_reader_meets_node_pg_migrate_markers() {
        let cases = [
            "-- Down migrations live in ../down\nCREATE TABLE t (id int);\n",
            "-- Down migration notes\nCREATE TABLE t (id int);\n",
            "-- Down Migrations are generated\nCREATE TABLE t (id int);\n",
            "-- Up Migration\nCREATE TABLE t (id int);\n-- Down Migration\nDROP TABLE t;\n",
        ];
        for input in cases {
            assert_eq!(strip_down_section(input, POSTGRES), input, "{input:?}");
        }
    }

    #[test]
    fn should_ignore_a_byte_order_mark_in_a_node_pg_migrate_file() {
        let input = "\u{FEFF}-- Up Migration\nSELECT 1;\n";

        assert_eq!(
            read_up(input, SectionFormat::NodePgMigrate),
            format!("{}SELECT 1;\n", blank("\u{FEFF}-- Up Migration\n"))
        );
    }

    fn opts_out(sql: &str, format: SectionFormat) -> bool {
        read_up_section(sql, format, &SqlDialect::PostgreSQL)
            .unwrap()
            .no_transaction
    }

    #[test]
    fn should_report_the_no_transaction_directive_of_each_format() {
        let cases = [
            (
                "-- +goose NO TRANSACTION\n-- +goose Up\nSELECT 1;\n",
                SectionFormat::Goose,
                true,
            ),
            (
                "-- +goose no transaction\n-- +goose Up\nSELECT 1;\n",
                SectionFormat::Goose,
                true,
            ),
            (
                "-- +goose Up\nSELECT 1;\n-- +goose NO TRANSACTION\n",
                SectionFormat::Goose,
                true,
            ),
            ("-- +goose Up\nSELECT 1;\n", SectionFormat::Goose, false),
            (
                "-- migrate:up transaction:false\nSELECT 1;\n",
                SectionFormat::Dbmate,
                true,
            ),
            (
                "-- migrate:up\nSELECT 1;\n-- migrate:down transaction:false\n",
                SectionFormat::Dbmate,
                false,
            ),
            ("-- migrate:up\nSELECT 1;\n", SectionFormat::Dbmate, false),
            (
                "-- migrate:up\n-- +goose NO TRANSACTION\nSELECT 1;\n",
                SectionFormat::Dbmate,
                false,
            ),
            ("-- Up Migration\nSELECT 1;\n", SectionFormat::NodePgMigrate, false),
        ];
        for (sql, format, expected) in cases {
            assert_eq!(opts_out(sql, format), expected, "{format:?} {sql:?}");
        }
    }

    #[test]
    fn should_not_take_a_no_transaction_directive_inside_a_body_for_an_opt_out() {
        let sql = "-- +goose Up\nCREATE FUNCTION f() RETURNS int AS $$\n-- +goose NO TRANSACTION\nSELECT 1;\n$$ LANGUAGE sql;\n";

        assert!(!opts_out(sql, SectionFormat::Goose));
    }

    #[test]
    fn should_keep_the_up_sql_when_reading_the_no_transaction_directive() {
        let sql = "-- +goose NO TRANSACTION\n-- +goose Up\nSELECT 1;\n";

        let section = read_up_section(sql, SectionFormat::Goose, &SqlDialect::PostgreSQL).unwrap();

        assert_eq!(
            section.sql,
            format!("{}SELECT 1;\n", blank("-- +goose NO TRANSACTION\n-- +goose Up\n"))
        );
    }
}
