//! Inline suppression comments — `-- scythe-audit: ignore[ID1,ID2,...]`.
//!
//! # Annotation syntax
//!
//! ```text
//! -- scythe-audit: ignore[SC-SEC01,SC-SEC02] reason="vetted by security team"
//! ```
//!
//! - Leading whitespace is allowed.
//! - The comment prefix must be `--` (two dashes); block comments are not supported
//!   as annotations, but may sit between an annotation and its statement.
//! - IDs are `[A-Z][A-Z0-9-]*`, separated by commas with no internal whitespace.
//! - The optional `reason="..."` clause is parsed and discarded.
//! - Malformed annotations are silently ignored (no panic, no suppression created).
//!
//! # Attachment rules
//!
//! An annotation attaches only to the statement that starts at the first code
//! byte of the next code line, the first line after it that holds code. Lines
//! holding only whitespace and comments (`--` lines, and `/* ... */` blocks of
//! one or several lines) are skipped, whereas a blank line between the
//! annotation and the statement discards the pending annotation entirely (it
//! does not "reach through" the blank line). So does a code line that does not
//! begin a statement: one that continues an earlier statement, or that opens
//! with the tail of one before a second statement on the same line (an
//! annotation inside a multi-line statement suppresses nothing). Multiple
//! consecutive annotation lines stack their ID sets onto the statement that
//! follows them. Whitespace is `char::is_whitespace`, and a byte order mark at
//! the start of the input counts as whitespace.
//!
//! # Keying: statement index, not source line
//!
//! Suppressions are keyed by **statement index** (0-based, in file order),
//! not by source line. Keying by line previously over-suppressed: two
//! statements written on the same line (`DROP TABLE a; DROP TABLE b;`) share
//! one line number, so a suppression intended only for the first spilled
//! onto the second. A single statement spanning multiple lines still gets
//! exactly one index — the annotation attaches at the line where the
//! statement begins, and every later line of that same statement carries no
//! `pending` set of its own to (re-)attach.
//!
//! A caller must look a suppression up by the index of the statement it is
//! checking, not by a computed source line. Two constructors decide that index:
//!
//! - [`SuppressionSet::from_statement_starts`] takes the byte offset at which
//!   each statement of the text starts, as the caller's own parser saw them,
//!   and numbers annotations by those statements. The caller's enumeration and
//!   the set therefore agree by construction, whatever the dialect's quoting,
//!   empty statements (`;;`) or statements the parser skipped. An annotation
//!   inside a string, quoted identifier, block comment or dollar-quoted body
//!   is not an annotation.
//! - [`SuppressionSet::parse_with_dialect`] is for text that holds a single
//!   statement (one query block of `scythe lint`): it counts the `;` on each
//!   code line, and reads comments and strings by the dialect's lexical rules.

use ahash::{AHashMap, AHashSet};
use scythe_core::{SqlDialect, code_byte_mask};

/// The literal prefix that introduces a suppression annotation.
const ANNOTATION_PREFIX: &str = "-- scythe-audit: ignore[";

/// Set of per-statement rule-ID suppressions parsed from inline annotations.
#[derive(Debug, Default, Clone)]
pub struct SuppressionSet {
    /// Map: 0-based statement index (in file order) → set of suppressed rule IDs.
    by_statement: AHashMap<usize, AHashSet<String>>,
}

impl SuppressionSet {
    /// Parse a complete SQL string and build the suppression set from every
    /// `-- scythe-audit: ignore[…]` annotation found in it, reading comments
    /// and strings by PostgreSQL's lexical rules. Kept for callers that predate
    /// the dialect-aware constructors; see
    /// [`parse_with_dialect`](Self::parse_with_dialect).
    pub fn parse(sql: &str) -> Self {
        Self::parse_with_dialect(sql, &SqlDialect::PostgreSQL)
    }

    /// Parse a complete SQL string in `dialect` and build the suppression set
    /// from every `-- scythe-audit: ignore[…]` annotation found in it.
    /// Statements are numbered by counting the `;` on each code line
    /// textually, so it is meant for the single-statement blocks of
    /// `scythe lint`; `dialect` decides which `--` lines are comments rather
    /// than the inside of a string, quoted identifier, block comment or
    /// dollar-quoted body. Use
    /// [`from_statement_starts`](Self::from_statement_starts) when the
    /// statements of the text are known.
    pub fn parse_with_dialect(sql: &str, dialect: &SqlDialect) -> Self {
        let code = code_byte_mask(sql, dialect);
        let mut stmt_index = 0usize;
        let mut in_statement = false;
        Self::scan(
            sql,
            &code,
            |offset| opens_comment(&code, offset),
            |_, line| {
                let line_start = line.as_ptr() as usize - sql.as_ptr() as usize;
                let line_code = &code[line_start..line_start + line.len()];
                let terminators: Vec<usize> = line
                    .bytes()
                    .zip(line_code)
                    .enumerate()
                    .filter_map(|(i, (byte, &is_code))| (is_code && byte == b';').then_some(i))
                    .collect();
                // Advance the statement counter once per `;` crossed on the
                // line. A statement that shares a line with an earlier,
                // annotated statement (`DROP TABLE a; DROP TABLE b;`) must land
                // on its own, later index rather than inheriting the first
                // statement's suppression.
                let current = stmt_index;
                stmt_index += terminators.len();
                // A line that continues a statement begun on an earlier line
                // starts none, so an annotation in front of it attaches to
                // nothing.
                let starts_statement = !in_statement;
                let tail_start = terminators.last().map_or(0, |&i| i + 1);
                in_statement = line
                    .bytes()
                    .zip(line_code)
                    .skip(tail_start)
                    .any(|(byte, &is_code)| is_code && !byte.is_ascii_whitespace());
                starts_statement.then_some(current)
            },
        )
    }

    /// Build the suppression set of `sql`, whose statements start at the byte
    /// offsets `starts` (ascending; the position of an offset is the statement
    /// index). `dialect` decides which `--` lines are comments rather than the
    /// inside of a string, quoted identifier or dollar-quoted body.
    pub fn from_statement_starts(sql: &str, starts: &[usize], dialect: &SqlDialect) -> Self {
        let code = code_byte_mask(sql, dialect);
        Self::scan(
            sql,
            &code,
            |offset| opens_comment(&code, offset),
            |first_code, _| starts.binary_search(&first_code).ok(),
        )
    }

    /// Walk `sql` line by line. `code` is the code-byte mask of `sql`,
    /// `is_comment(offset)` says whether the `--` at byte `offset` opens a
    /// comment, and `statement_of(first_code, line)` names the statement that
    /// starts exactly at byte `first_code`, the first code byte of a content
    /// line, or `None` when none does.
    ///
    /// A line with no code byte (whitespace and comment bytes only, also inside
    /// a multi-line block comment) is skipped and keeps the pending
    /// annotations. Each run of annotations attaches to the statement starting
    /// at the first code byte of the first content line after it, and is
    /// dropped when no statement starts there.
    fn scan(
        sql: &str,
        code: &[bool],
        is_comment: impl Fn(usize) -> bool,
        mut statement_of: impl FnMut(usize, &str) -> Option<usize>,
    ) -> Self {
        let mut set = Self::default();
        let mut pending: AHashSet<String> = AHashSet::new();
        let mut line_start = 0usize;

        for line in sql.split('\n') {
            let this_line_start = line_start;
            line_start += line.len() + 1;
            let indent = indent_len(line, this_line_start);
            if indent == line.len() {
                pending.clear();
                continue;
            }

            if is_comment(this_line_start + indent)
                && let Some(ids) = try_parse_annotation(line[indent..].trim_end())
            {
                pending.extend(ids);
                continue;
            }

            let Some(first_code) = first_code_offset(code, this_line_start, line) else {
                continue;
            };

            // A content line: attach any pending annotation to its statement
            // exactly once -- later lines of the same (possibly multi-line)
            // statement have no pending set left to attach.
            let statement = statement_of(first_code, line);
            let ids = std::mem::take(&mut pending);
            if let Some(index) = statement
                && !ids.is_empty()
            {
                set.by_statement.entry(index).or_default().extend(ids);
            }
        }

        set
    }

    /// Return `true` if `rule_id` is suppressed on the statement at
    /// `stmt_index` (0-based, in file order — see the module docs).
    pub fn is_suppressed(&self, rule_id: &str, stmt_index: usize) -> bool {
        self.by_statement
            .get(&stmt_index)
            .is_some_and(|ids| ids.contains(rule_id))
    }

    /// Return `true` if no suppressions are recorded.
    pub fn is_empty(&self) -> bool {
        self.by_statement.is_empty()
    }
}

/// Whether the comment region of `code` (see [`code_byte_mask`]) opens at
/// `offset`: the byte there is not code and the byte before it is (or there is
/// none). A `--` line inside a multi-line string or dollar-quoted body is
/// preceded by a byte that is not code either.
fn opens_comment(code: &[bool], offset: usize) -> bool {
    code.get(offset) == Some(&false) && offset.checked_sub(1).is_none_or(|before| code[before])
}

/// Whether `ch` at byte `offset` of the input is whitespace: `char::is_whitespace`,
/// or a byte order mark at the very start of the input.
fn is_space(ch: char, offset: usize) -> bool {
    ch.is_whitespace() || (offset == 0 && ch == '\u{feff}')
}

/// The length in bytes of the whitespace that opens the line at `line_start`
/// (the whole line when it is blank).
fn indent_len(line: &str, line_start: usize) -> usize {
    line.char_indices()
        .find(|(index, ch)| !is_space(*ch, line_start + index))
        .map_or(line.len(), |(index, _)| index)
}

/// The offset of the first byte of the line at `line_start` that is code and not
/// whitespace, or `None` when the line holds only whitespace and comments.
fn first_code_offset(code: &[bool], line_start: usize, line: &str) -> Option<usize> {
    line.char_indices()
        .map(|(index, ch)| (line_start + index, ch))
        .find(|(offset, ch)| code[*offset] && !is_space(*ch, *offset))
        .map(|(offset, _)| offset)
}

/// Attempt to parse a trimmed line as a `-- scythe-audit: ignore[ID,...]`
/// annotation.  Returns `Some(ids)` on success; `None` if the line is not a
/// matching annotation or the annotation is malformed.
fn try_parse_annotation(trimmed: &str) -> Option<Vec<String>> {
    let rest = trimmed.strip_prefix(ANNOTATION_PREFIX)?;

    let close = rest.find(']')?;
    let id_part = &rest[..close];

    if id_part.is_empty() {
        return None;
    }

    let ids: Vec<String> = id_part.split(',').map(|s| s.trim().to_string()).collect();

    for id in &ids {
        if !is_valid_rule_id(id) {
            return None;
        }
    }

    Some(ids)
}

/// Check that `s` matches `[A-Z][A-Z0-9-]*`.
fn is_valid_rule_id(s: &str) -> bool {
    let mut chars = s.chars();
    match chars.next() {
        Some(c) if c.is_ascii_uppercase() => {}
        _ => return false,
    }
    chars.all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '-')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_parse_matches_the_postgres_dialect_reading() {
        let sql = "-- scythe-audit: ignore[SC-SEC02]\nGRANT ALL ON users TO bob;";
        let set = SuppressionSet::parse(sql);
        assert!(set.is_suppressed("SC-SEC02", 0));
        assert!(!set.is_suppressed("SC-SEC01", 0));
    }

    #[test]
    fn lint_annotation_inside_a_multi_line_statement_suppresses_nothing() {
        let sql = "SELECT *\n-- scythe-audit: ignore[SC-S03]\nFROM users;";
        let set = parse(sql);
        assert!(!set.is_suppressed("SC-S03", 0));
        assert!(set.is_empty());
    }

    #[test]
    fn annotation_before_a_multi_line_statement_still_attaches_to_its_first_line() {
        let sql = "-- scythe-audit: ignore[SC-S03]\n-- note\nSELECT *\nFROM users;";
        let set = parse(sql);
        assert!(set.is_suppressed("SC-S03", 0));
    }

    fn parse(sql: &str) -> SuppressionSet {
        SuppressionSet::parse_with_dialect(sql, &SqlDialect::PostgreSQL)
    }

    #[test]
    fn single_rule_ignore_suppresses_next_statement() {
        let sql = "-- scythe-audit: ignore[SC-SEC02]\nGRANT ALL ON users TO bob;";
        let set = parse(sql);
        assert!(set.is_suppressed("SC-SEC02", 0));
        assert!(!set.is_suppressed("SC-SEC01", 0));
    }

    #[test]
    fn multi_rule_ignore_suppresses_both_ids() {
        let sql = "-- scythe-audit: ignore[SC-SEC01,SC-SEC02]\nSELECT 1;";
        let set = parse(sql);
        assert!(set.is_suppressed("SC-SEC01", 0));
        assert!(set.is_suppressed("SC-SEC02", 0));
        assert!(!set.is_suppressed("SC-SEC03", 0));
    }

    #[test]
    fn reason_clause_is_parsed_and_discarded() {
        let sql = r#"-- scythe-audit: ignore[SC-SEC01] reason="vetted"
SELECT pg_read_file('foo');"#;
        let set = parse(sql);
        assert!(set.is_suppressed("SC-SEC01", 0));
    }

    #[test]
    fn stacked_annotations_union_ids() {
        let sql = "-- scythe-audit: ignore[SC-SEC01]\n-- scythe-audit: ignore[SC-SEC02]\nSELECT 1;";
        let set = parse(sql);
        assert!(set.is_suppressed("SC-SEC01", 0));
        assert!(set.is_suppressed("SC-SEC02", 0));
    }

    #[test]
    fn multi_line_statement_suppressed_at_single_statement_index() {
        let sql = "-- scythe-audit: ignore[SC-SEC08]\nSELECT *\nFROM a, b\nWHERE a.id = b.id;";
        let set = parse(sql);
        assert!(set.is_suppressed("SC-SEC08", 0));
        // There is only ever one statement here, so index 1 is meaningless,
        // but it must not spuriously appear suppressed either.
        assert!(!set.is_suppressed("SC-SEC08", 1));
    }

    #[test]
    fn blank_line_terminates_suppression_scope() {
        let sql = "-- scythe-audit: ignore[SC-SEC02]\nGRANT ALL ON a TO x;\n\nGRANT ALL ON b TO y;";
        let set = parse(sql);
        assert!(set.is_suppressed("SC-SEC02", 0));
        assert!(!set.is_suppressed("SC-SEC02", 1));
    }

    #[test]
    fn semicolon_terminates_statement() {
        let sql = "-- scythe-audit: ignore[SC-SEC02]\nGRANT ALL ON a TO x;\nGRANT ALL ON b TO y;";
        let set = parse(sql);
        assert!(set.is_suppressed("SC-SEC02", 0));
        assert!(!set.is_suppressed("SC-SEC02", 1));
    }

    /// Regression for #140: two statements sharing one physical line must
    /// resolve to two different statement indices, so an annotation meant
    /// for the first does not silently cover the second.
    #[test]
    fn two_statements_on_one_line_only_first_is_suppressed() {
        let sql = "-- scythe-audit: ignore[SC-MIG01]\nDROP TABLE a; DROP TABLE b;";
        let set = parse(sql);
        assert!(
            set.is_suppressed("SC-MIG01", 0),
            "the first statement on the annotated line must be suppressed"
        );
        assert!(
            !set.is_suppressed("SC-MIG01", 1),
            "the second statement sharing the line must NOT inherit the first's suppression"
        );
    }

    /// Regression for #140's documentation/behavior mismatch: the module
    /// doc used to claim an annotation "attaches to the next non-blank,
    /// non-comment line", but the code cleared `pending` on any blank line
    /// first -- so a blank line between the annotation and the statement
    /// silently dropped the suppression. That is now the documented,
    /// intentional contract: verify it holds.
    #[test]
    fn blank_line_between_annotation_and_statement_drops_the_suppression() {
        let sql = "-- scythe-audit: ignore[SC-SEC02]\n\nGRANT ALL ON x TO y;";
        let set = parse(sql);
        assert!(
            !set.is_suppressed("SC-SEC02", 0),
            "a blank line between the annotation and the statement must drop the suppression"
        );
    }

    #[test]
    fn annotation_at_eof_with_no_following_statement_is_harmless() {
        let sql = "SELECT 1;\n-- scythe-audit: ignore[SC-SEC02]";
        let set = parse(sql);
        assert!(!set.is_suppressed("SC-SEC02", 0));
        assert!(!set.is_suppressed("SC-SEC02", 1));
    }

    #[test]
    fn ordinary_comment_does_not_consume_pending_suppression() {
        let sql = "-- scythe-audit: ignore[SC-SEC02]\n-- just a comment\nGRANT ALL ON x TO y;";
        let set = parse(sql);
        assert!(set.is_suppressed("SC-SEC02", 0));
    }

    #[test]
    fn malformed_annotation_empty_brackets_is_silently_ignored() {
        let sql = "-- scythe-audit: ignore[]\nGRANT ALL ON x TO y;";
        let set = parse(sql);
        assert!(set.is_empty());
    }

    #[test]
    fn malformed_annotation_space_in_id_is_silently_ignored() {
        let sql = "-- scythe-audit: ignore[SC SEC01]\nSELECT 1;";
        let set = parse(sql);
        assert!(set.is_empty());
    }

    #[test]
    fn is_suppressed_returns_false_for_unknown_id() {
        let sql = "-- scythe-audit: ignore[SC-SEC02]\nGRANT ALL ON x TO y;";
        let set = parse(sql);
        assert!(!set.is_suppressed("SC-SEC99", 0));
    }

    #[test]
    fn is_suppressed_returns_true_for_known_id_on_suppressed_statement() {
        let sql = "-- scythe-audit: ignore[SC-SEC02]\nGRANT ALL ON x TO y;";
        let set = parse(sql);
        assert!(set.is_suppressed("SC-SEC02", 0));
    }

    #[test]
    fn unsuppressed_statement_returns_false() {
        let sql = "GRANT ALL ON x TO y;";
        let set = parse(sql);
        assert!(!set.is_suppressed("SC-SEC02", 0));
    }

    #[test]
    fn is_empty_when_no_annotations() {
        let sql = "SELECT 1; SELECT 2;";
        let set = parse(sql);
        assert!(set.is_empty());
    }

    /// The set `from_statement_starts` builds for `sql` when its statements
    /// start where each of `statements` first occurs.
    fn set_for(sql: &str, dialect: SqlDialect, statements: &[&str]) -> SuppressionSet {
        let starts: Vec<usize> = statements
            .iter()
            .map(|statement| {
                sql.find(statement)
                    .unwrap_or_else(|| panic!("{statement:?} is not in {sql:?}"))
            })
            .collect();
        SuppressionSet::from_statement_starts(sql, &starts, &dialect)
    }

    /// Which of the first `count` statements have `SC-SEC02` suppressed.
    fn suppressed_statements(set: &SuppressionSet, count: usize) -> Vec<usize> {
        (0..count)
            .filter(|index| set.is_suppressed("SC-SEC02", *index))
            .collect()
    }

    const GRANT_USERS: &str = "GRANT ALL ON users TO bob;";
    const GRANT_POSTS: &str = "GRANT ALL ON posts TO bob;";

    #[test]
    fn empty_statements_do_not_shift_the_statement_index() {
        let sql = format!("SELECT 1;;\n-- scythe-audit: ignore[SC-SEC02]\n{GRANT_USERS}\n{GRANT_POSTS}");
        let set = set_for(&sql, SqlDialect::PostgreSQL, &["SELECT 1", GRANT_USERS, GRANT_POSTS]);
        assert_eq!(suppressed_statements(&set, 4), [1]);
    }

    #[test]
    fn annotation_attaches_to_the_first_statement_starting_after_it() {
        let sql = format!("{GRANT_USERS}\n-- scythe-audit: ignore[SC-SEC02]\n{GRANT_POSTS}\n{GRANT_USERS}");
        let set = SuppressionSet::from_statement_starts(
            &sql,
            &[0, sql.find(GRANT_POSTS).unwrap(), sql.rfind(GRANT_USERS).unwrap()],
            &SqlDialect::PostgreSQL,
        );
        assert_eq!(suppressed_statements(&set, 4), [1]);
    }

    #[test]
    fn annotation_inside_a_multi_line_statement_suppresses_nothing() {
        let sql = "GRANT ALL ON a\n-- scythe-audit: ignore[SC-SEC02]\n  TO bob;\nGRANT ALL ON b TO bob;";
        let set = set_for(sql, SqlDialect::PostgreSQL, &["GRANT ALL ON a", "GRANT ALL ON b"]);
        assert!(set.is_empty());
        assert_eq!(suppressed_statements(&set, 2), Vec::<usize>::new());
    }

    #[test]
    fn blank_line_still_drops_the_annotation_with_statement_starts() {
        let sql = format!("-- scythe-audit: ignore[SC-SEC02]\n\n{GRANT_USERS}");
        let set = set_for(&sql, SqlDialect::PostgreSQL, &[GRANT_USERS]);
        assert!(set.is_empty());
    }

    #[test]
    fn annotation_after_the_last_statement_start_is_harmless() {
        let sql = format!("{GRANT_USERS}\n-- scythe-audit: ignore[SC-SEC02]\n;");
        let set = set_for(&sql, SqlDialect::PostgreSQL, &[GRANT_USERS]);
        assert!(set.is_empty());
    }

    #[test]
    fn mysql_hash_comment_with_a_quote_does_not_hide_the_annotation() {
        let sql = format!("# it's a note\n-- scythe-audit: ignore[SC-SEC02]\n{GRANT_USERS}\n{GRANT_POSTS}");
        let statements = [GRANT_USERS, GRANT_POSTS];
        let set = set_for(&sql, SqlDialect::MySQL, &statements);
        assert_eq!(suppressed_statements(&set, 3), [0]);
        // PostgreSQL has no `#` comments: the quote opens a string that
        // swallows the annotation.
        assert!(set_for(&sql, SqlDialect::PostgreSQL, &statements).is_empty());
    }

    #[test]
    fn mysql_backtick_identifier_with_a_quote_does_not_hide_the_annotation() {
        let sql = format!("SELECT 1 FROM `it's`;\n-- scythe-audit: ignore[SC-SEC02]\n{GRANT_USERS}\n{GRANT_POSTS}");
        let statements = ["SELECT 1", GRANT_USERS, GRANT_POSTS];
        let set = set_for(&sql, SqlDialect::MySQL, &statements);
        assert_eq!(suppressed_statements(&set, 4), [1]);
        assert!(set_for(&sql, SqlDialect::PostgreSQL, &statements).is_empty());
    }

    #[test]
    fn mssql_bracket_identifier_with_a_quote_does_not_hide_the_annotation() {
        let sql = format!("SELECT 1 FROM [o'brien];\n-- scythe-audit: ignore[SC-SEC02]\n{GRANT_USERS}\n{GRANT_POSTS}");
        let statements = ["SELECT 1", GRANT_USERS, GRANT_POSTS];
        let set = set_for(&sql, SqlDialect::MsSql, &statements);
        assert_eq!(suppressed_statements(&set, 4), [1]);
        assert!(set_for(&sql, SqlDialect::MySQL, &statements).is_empty());
    }

    #[test]
    fn annotation_inside_a_dollar_quoted_body_is_not_an_annotation() {
        let sql = format!(
            "DO $$\nBEGIN\n-- scythe-audit: ignore[SC-SEC02]\nPERFORM 1;\nEND\n$$;\n{GRANT_USERS}\n{GRANT_POSTS}"
        );
        let set = set_for(&sql, SqlDialect::PostgreSQL, &["DO $$", GRANT_USERS, GRANT_POSTS]);
        assert!(set.is_empty());
    }

    #[test]
    fn annotation_after_a_dollar_quoted_body_still_applies() {
        let sql = format!(
            "DO $$\nBEGIN\n-- scythe-audit: ignore[SC-SEC02]\nPERFORM 1;\nEND\n$$;\n{GRANT_USERS}\n-- scythe-audit: ignore[SC-SEC02]\n{GRANT_POSTS}"
        );
        let set = set_for(&sql, SqlDialect::PostgreSQL, &["DO $$", GRANT_USERS, GRANT_POSTS]);
        assert_eq!(suppressed_statements(&set, 4), [2]);
    }

    #[test]
    fn annotation_inside_a_multi_line_string_is_not_an_annotation() {
        let sql = format!("SELECT 'a\n-- scythe-audit: ignore[SC-SEC02]\nb';\n{GRANT_USERS}");
        let set = set_for(&sql, SqlDialect::PostgreSQL, &["SELECT", GRANT_USERS]);
        assert!(set.is_empty());
    }

    #[test]
    fn indented_annotation_is_found_by_statement_starts() {
        let sql = format!("SELECT 1;\n    -- scythe-audit: ignore[SC-SEC02]\n{GRANT_USERS}");
        let set = set_for(&sql, SqlDialect::PostgreSQL, &["SELECT 1", GRANT_USERS]);
        assert_eq!(suppressed_statements(&set, 3), [1]);
    }

    #[test]
    fn annotation_after_an_unparsed_statement_applies_to_the_next_start() {
        let sql = format!("VACUUM (ANALYZE) t;\n-- scythe-audit: ignore[SC-SEC02]\n{GRANT_USERS}\n{GRANT_POSTS}");
        let set = set_for(&sql, SqlDialect::PostgreSQL, &["VACUUM", GRANT_USERS, GRANT_POSTS]);
        assert_eq!(suppressed_statements(&set, 4), [1]);
    }

    #[test]
    fn block_comment_lines_between_annotation_and_statement_are_skipped() {
        let cases = [
            ("one-line block comment", "/* vetted */"),
            ("several one-line block comments", "/* vetted */\n/* twice */"),
            ("multi-line block comment", "/* vetted\n   by the security team\n*/"),
            ("block comment after a line comment", "-- note\n/* vetted */"),
        ];
        for (name, comment) in cases {
            let sql = format!("-- scythe-audit: ignore[SC-SEC02]\n{comment}\n{GRANT_USERS}\n{GRANT_POSTS}");
            let statements = [GRANT_USERS, GRANT_POSTS];
            let set = set_for(&sql, SqlDialect::PostgreSQL, &statements);
            assert_eq!(suppressed_statements(&set, 3), [0], "{name}");
        }
    }

    #[test]
    fn a_semicolon_in_a_comment_line_before_the_annotation_does_not_move_it() {
        let cases = [
            ("one-line block comment", "/* v1; */"),
            ("multi-line block comment", "/* v1;\n   v2; */"),
            ("line comment", "-- v1;"),
        ];
        for (name, comment) in cases {
            let set = parse(&format!("{comment}\n-- scythe-audit: ignore[SC-SEC02]\nSELECT 1"));
            assert_eq!(suppressed_statements(&set, 3), [0], "{name}");
        }
    }

    #[test]
    fn parse_ignores_an_annotation_inside_a_block_comment_or_dollar_quoted_body() {
        let cases = [
            ("block comment", "/*\n-- scythe-audit: ignore[SC-SEC02]\n*/\nSELECT 1;"),
            (
                "dollar-quoted body",
                "SELECT $$\n-- scythe-audit: ignore[SC-SEC02]\n$$ ;",
            ),
            ("string", "SELECT 'a\n-- scythe-audit: ignore[SC-SEC02]\nb';"),
        ];
        for (name, sql) in cases {
            assert!(parse(sql).is_empty(), "{name}");
        }
    }

    #[test]
    fn parse_with_dialect_reads_comments_by_the_dialect() {
        let sql = "# legacy; note\n-- scythe-audit: ignore[SC-SEC02]\nSELECT 1";
        let mysql = SuppressionSet::parse_with_dialect(sql, &SqlDialect::MySQL);
        assert_eq!(suppressed_statements(&mysql, 2), [0]);
        // PostgreSQL has no `#` comments: `note` opens a statement that runs
        // on through `SELECT 1`, so the annotation sits inside it and
        // suppresses nothing.
        assert!(suppressed_statements(&parse(sql), 2).is_empty());
    }

    /// `(case, sql, dialect, statements, suppressed statement indices)`.
    type AttachmentCase<'a> = (&'a str, String, SqlDialect, &'a [&'a str], Vec<usize>);

    #[test]
    fn statement_attachment_edge_cases() {
        let ann = "-- scythe-audit: ignore[SC-SEC02]";
        let both = [GRANT_USERS, GRANT_POSTS];
        let tail = ["GRANT ALL ON a TO", "GRANT ALL ON b TO bob;"];
        let cases: [AttachmentCase; 8] = [
            (
                "statement after the closing `*/` of a multi-line block comment",
                format!("{ann}\n/* vetted\nby us\n*/ {GRANT_USERS}\n{GRANT_POSTS}"),
                SqlDialect::PostgreSQL,
                &both,
                vec![0],
            ),
            (
                "CRLF line endings",
                format!("{ann}\r\n{GRANT_USERS}\r\n{GRANT_POSTS}"),
                SqlDialect::PostgreSQL,
                &both,
                vec![0],
            ),
            (
                "tab-indented statement",
                format!("{ann}\n\t{GRANT_USERS}\n{GRANT_POSTS}"),
                SqlDialect::PostgreSQL,
                &both,
                vec![0],
            ),
            (
                "multibyte text before the statement on its line",
                format!("{ann}\n/* é */ {GRANT_USERS}\n{GRANT_POSTS}"),
                SqlDialect::PostgreSQL,
                &both,
                vec![0],
            ),
            (
                "annotation at the end of the input",
                format!("{GRANT_USERS}\n{ann}"),
                SqlDialect::PostgreSQL,
                &both[..1],
                vec![],
            ),
            (
                "MySQL `#` comment between annotation and statement",
                format!("{ann}\n# note\n{GRANT_USERS}\n{GRANT_POSTS}"),
                SqlDialect::MySQL,
                &both,
                vec![0],
            ),
            (
                "line opening with the tail of the previous statement",
                format!("GRANT ALL ON a TO\n{ann}\nbob; GRANT ALL ON b TO bob;"),
                SqlDialect::PostgreSQL,
                &tail,
                vec![],
            ),
            (
                "no-break space before the statement",
                format!("{ann}\n\u{a0}{GRANT_USERS}\n{GRANT_POSTS}"),
                SqlDialect::PostgreSQL,
                &both,
                vec![0],
            ),
        ];
        for (name, sql, dialect, statements, expected) in cases {
            let set = set_for(&sql, dialect, statements);
            assert_eq!(suppressed_statements(&set, 2), expected, "{name}");
        }
    }

    #[test]
    fn consecutive_annotations_with_a_block_comment_between_stack() {
        let sql = format!(
            "-- scythe-audit: ignore[SC-SEC01]\n/* vetted */\n-- scythe-audit: ignore[SC-SEC02]\n{GRANT_USERS}"
        );
        let set = set_for(&sql, SqlDialect::PostgreSQL, &[GRANT_USERS]);
        assert!(set.is_suppressed("SC-SEC01", 0));
        assert!(set.is_suppressed("SC-SEC02", 0));
    }

    #[test]
    fn byte_order_mark_at_the_start_is_whitespace() {
        let cases = [
            (
                "before the annotation",
                format!("\u{feff}-- scythe-audit: ignore[SC-SEC02]\n{GRANT_USERS}"),
            ),
            (
                "on a line of its own",
                format!("\u{feff}\n-- scythe-audit: ignore[SC-SEC02]\n{GRANT_USERS}"),
            ),
        ];
        for (name, sql) in cases {
            let set = set_for(&sql, SqlDialect::PostgreSQL, &[GRANT_USERS]);
            assert_eq!(suppressed_statements(&set, 1), [0], "{name}");
        }
    }

    #[test]
    fn unicode_whitespace_is_whitespace_everywhere() {
        let ann = "-- scythe-audit: ignore[SC-SEC02]";
        let attached = [
            ("indented annotation", format!("\u{3000}{ann}\n{GRANT_USERS}")),
            ("indented statement", format!("{ann}\n\u{2003}{GRANT_USERS}")),
        ];
        for (name, sql) in attached {
            let set = set_for(&sql, SqlDialect::PostgreSQL, &[GRANT_USERS]);
            assert_eq!(suppressed_statements(&set, 1), [0], "{name}");
        }
        let blank = format!("{ann}\n\u{3000}\n{GRANT_USERS}");
        assert!(set_for(&blank, SqlDialect::PostgreSQL, &[GRANT_USERS]).is_empty());
    }

    #[test]
    fn a_byte_order_mark_after_the_start_is_not_whitespace() {
        let sql = format!("SELECT 1;\n\u{feff}-- scythe-audit: ignore[SC-SEC02]\n{GRANT_USERS}");
        assert!(set_for(&sql, SqlDialect::PostgreSQL, &["SELECT 1", GRANT_USERS]).is_empty());
    }

    #[test]
    fn annotation_inside_a_block_comment_is_not_an_annotation() {
        let sql = format!("/*\n-- scythe-audit: ignore[SC-SEC02]\n*/\n{GRANT_USERS}");
        assert!(set_for(&sql, SqlDialect::PostgreSQL, &[GRANT_USERS]).is_empty());
    }

    #[test]
    fn blank_line_inside_a_block_comment_drops_the_annotation() {
        let sql = format!("-- scythe-audit: ignore[SC-SEC02]\n/* vetted\n\n*/\n{GRANT_USERS}");
        assert!(set_for(&sql, SqlDialect::PostgreSQL, &[GRANT_USERS]).is_empty());
    }

    #[test]
    fn statement_starting_after_the_tail_of_another_on_the_next_line_suppresses_neither() {
        let sql = "GRANT ALL ON a\n-- scythe-audit: ignore[SC-SEC02]\n  TO bob; GRANT ALL ON b TO bob;";
        let set = set_for(sql, SqlDialect::PostgreSQL, &["GRANT ALL ON a", "GRANT ALL ON b"]);
        assert!(set.is_empty());
    }

    #[test]
    fn indented_statement_after_the_annotation_is_suppressed() {
        let sql = format!("-- scythe-audit: ignore[SC-SEC02]\n    {GRANT_USERS}");
        let set = set_for(&sql, SqlDialect::PostgreSQL, &[GRANT_USERS]);
        assert_eq!(suppressed_statements(&set, 1), [0]);
    }

    #[test]
    fn statement_after_a_block_comment_on_its_own_line_is_suppressed() {
        let sql = format!("-- scythe-audit: ignore[SC-SEC02]\n/* vetted */ {GRANT_USERS}");
        let set = set_for(&sql, SqlDialect::PostgreSQL, &[GRANT_USERS]);
        assert_eq!(suppressed_statements(&set, 1), [0]);
    }

    #[test]
    fn mysql_double_dash_without_whitespace_is_code_and_drops_the_annotation() {
        let sql = format!("SELECT 1\n-- scythe-audit: ignore[SC-SEC02]\n--1;\n{GRANT_USERS}");
        let statements = ["SELECT 1", GRANT_USERS];
        assert!(set_for(&sql, SqlDialect::MySQL, &statements).is_empty());
        // PostgreSQL reads `--1;` as a comment, which the annotation skips.
        let postgres = set_for(&sql, SqlDialect::PostgreSQL, &statements);
        assert_eq!(suppressed_statements(&postgres, 2), [1]);
    }
}
