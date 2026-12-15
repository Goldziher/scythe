//! Dialect-aware splitting of a SQL script into statements.
//!
//! Built on the lexer of [`crate::sql_scan`], so a `;` inside a string literal,
//! quoted identifier, comment or dollar-quoted body never ends a statement, and
//! which of those exist follows the [`SqlDialect`].

use std::fmt;
use std::ops::Range;

use crate::dialect::SqlDialect;
use crate::sql_scan::{LexOptions, Token, TokenKind, code_token_iter, unterminated_region_start};

/// One statement of a SQL script, without its terminating semicolon.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SqlStatementSpan {
    /// Byte range of the statement in the script: from its first token to its
    /// last, so leading and trailing whitespace and comments are outside it.
    pub range: Range<usize>,
    /// Statement text, `script[range]`.
    pub text: String,
    /// 1-based line of the statement's first token.
    pub line: usize,
    /// Unquoted keywords and identifiers of the statement in order, upper-cased
    /// and without comments, strings, numbers or punctuation.
    pub words: Vec<String>,
}

/// A string literal, quoted identifier, block comment or dollar-quoted body
/// that is opened and never closed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UnterminatedRegion {
    /// Byte offset of the opening delimiter.
    pub offset: usize,
    /// 1-based line of the opening delimiter.
    pub line: usize,
}

impl fmt::Display for UnterminatedRegion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "unterminated string, quoted identifier, comment or dollar-quoted body opened at line {}",
            self.line
        )
    }
}

impl std::error::Error for UnterminatedRegion {}

/// Split `sql` into statements under the lexical rules of `dialect`.
///
/// A semicolon does not end a statement inside a string literal (including a
/// PostgreSQL `E'...'` and a MySQL backslash escape), a quoted identifier, a
/// comment (nested where the dialect nests them), a dollar-quoted body
/// (PostgreSQL and Snowflake), parentheses (`CREATE RULE ... DO ALSO (a; b)`)
/// a `BEGIN ATOMIC ... END` function body or the `BEGIN ... END` body of a
/// `CREATE TRIGGER` (SQLite, MySQL), where a nested `CASE ... END` is tracked
/// too. The last statement needs no terminating semicolon, and a
/// script of only whitespace and comments has no statements.
///
/// # Errors
///
/// [`UnterminatedRegion`] when a string, quoted identifier, block comment or
/// dollar-quoted body is never closed.
pub fn split_sql_statements(sql: &str, dialect: &SqlDialect) -> Result<Vec<SqlStatementSpan>, UnterminatedRegion> {
    let options = LexOptions::for_dialect(dialect);
    let line_starts = line_starts(sql);
    if let Some(offset) = unterminated_region_start(sql, options) {
        return Err(UnterminatedRegion {
            offset,
            line: line_at(&line_starts, offset),
        });
    }

    let tokens: Vec<Token> = code_token_iter(sql, options).collect();
    let mut statements = Vec::new();
    let mut open: Option<OpenStatement> = None;
    let mut nesting = Nesting::default();
    for (index, token) in tokens.iter().enumerate() {
        let next = tokens.get(index + 1);
        if is_terminator(sql, token) && nesting.is_top_level() {
            statements.extend(open.take().map(|statement| statement.close(sql, &line_starts)));
            continue;
        }
        let in_trigger = open.as_ref().is_some_and(OpenStatement::creates_a_trigger);
        nesting.observe(sql, token, next, in_trigger);
        let statement = open.get_or_insert_with(|| OpenStatement {
            range: token.span.clone(),
            words: Vec::new(),
        });
        statement.range.end = token.span.end;
        statement.words.extend(statement_word(sql, token, next));
    }
    statements.extend(open.map(|statement| statement.close(sql, &line_starts)));
    Ok(statements)
}

struct OpenStatement {
    range: Range<usize>,
    words: Vec<String>,
}

impl OpenStatement {
    // `CREATE [TEMP | TEMPORARY] TRIGGER [IF NOT EXISTS] ...` so far.
    fn creates_a_trigger(&self) -> bool {
        self.words.first().is_some_and(|word| word == "CREATE")
            && self.words.iter().take(3).any(|word| word == "TRIGGER")
    }

    fn close(self, sql: &str, line_starts: &[usize]) -> SqlStatementSpan {
        SqlStatementSpan {
            text: sql[self.range.clone()].to_string(),
            line: line_at(line_starts, self.range.start),
            range: self.range,
            words: self.words,
        }
    }
}

fn is_terminator(sql: &str, token: &Token) -> bool {
    token.kind == TokenKind::Symbol && sql.as_bytes()[token.span.start] == b';'
}

// The upper-cased text of `token` when it is a keyword or identifier of the
// statement: not a number, and not the `E`, `N`, `X` or `B` prefix of a string
// literal that follows it directly.
fn statement_word(sql: &str, token: &Token, next: Option<&Token>) -> Option<String> {
    if token.kind != TokenKind::Word {
        return None;
    }
    let text = &sql[token.span.clone()];
    if text.as_bytes()[0].is_ascii_digit() || is_literal_prefix(sql, token, next) {
        return None;
    }
    Some(text.to_ascii_uppercase())
}

fn is_literal_prefix(sql: &str, token: &Token, next: Option<&Token>) -> bool {
    let adjacent_quote = next.is_some_and(|next| {
        next.kind == TokenKind::Quoted && next.span.start == token.span.end && sql.as_bytes()[next.span.start] == b'\''
    });
    adjacent_quote
        && matches!(
            sql[token.span.clone()].to_ascii_uppercase().as_str(),
            "E" | "N" | "X" | "B"
        )
}

// Open parentheses and `BEGIN ATOMIC` / trigger `BEGIN` / `CASE` blocks at the
// current token.
#[derive(Default)]
struct Nesting {
    parens: usize,
    blocks: usize,
    // The `CASE` of an `END CASE` just seen: it closes the statement and opens
    // nothing.
    closing_case: bool,
}

impl Nesting {
    fn is_top_level(&self) -> bool {
        self.parens == 0 && self.blocks == 0
    }

    fn observe(&mut self, sql: &str, token: &Token, next: Option<&Token>, in_trigger: bool) {
        match (token.kind, &sql[token.span.clone()]) {
            (TokenKind::Symbol, "(") => self.parens += 1,
            (TokenKind::Symbol, ")") => self.parens = self.parens.saturating_sub(1),
            (TokenKind::Word, word) => self.observe_word(sql, word, next, in_trigger),
            _ => {}
        }
    }

    // `BEGIN ATOMIC`, and the first `BEGIN` of a `CREATE TRIGGER`, open a
    // block; inside a trigger body a nested `BEGIN` opens one too, and inside
    // any block `CASE` opens a nested block. `END` closes the innermost one (a
    // plain `END` statement outside a block has nothing to close). `END IF`,
    // `END LOOP`, `END WHILE` and `END REPEAT` close constructs this scanner
    // never opened, so they leave the depth alone; `END CASE` closes a `CASE`
    // statement.
    fn observe_word(&mut self, sql: &str, word: &str, next: Option<&Token>, in_trigger: bool) {
        let next_is_atomic = next.is_some_and(|next| next.is_keyword(sql, "ATOMIC"));
        match word.to_ascii_lowercase().as_str() {
            "begin" if next_is_atomic || in_trigger => self.blocks += 1,
            "case" if self.closing_case => self.closing_case = false,
            "case" if self.blocks > 0 => self.blocks += 1,
            "end" if !next.is_some_and(|next| ends_untracked_construct(sql, next)) => {
                self.blocks = self.blocks.saturating_sub(1);
                self.closing_case = next.is_some_and(|next| next.is_keyword(sql, "CASE"));
            }
            _ => {}
        }
    }
}

// Whether `token` is the word after `END` in `END IF`, `END LOOP`, `END WHILE`
// or `END REPEAT`.
fn ends_untracked_construct(sql: &str, token: &Token) -> bool {
    ["IF", "LOOP", "WHILE", "REPEAT"]
        .iter()
        .any(|word| token.is_keyword(sql, word))
}

fn line_starts(sql: &str) -> Vec<usize> {
    std::iter::once(0)
        .chain(sql.match_indices('\n').map(|(index, _)| index + 1))
        .collect()
}

// The 1-based line of the byte `offset`.
fn line_at(line_starts: &[usize], offset: usize) -> usize {
    line_starts.partition_point(|start| *start <= offset)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn texts(sql: &str, dialect: SqlDialect) -> Vec<String> {
        split_sql_statements(sql, &dialect)
            .unwrap()
            .into_iter()
            .map(|statement| statement.text)
            .collect()
    }

    #[test]
    fn keeps_a_trigger_body_whole() {
        let sql = "CREATE TRIGGER audit_insert AFTER INSERT ON accounts BEGIN \
                   INSERT INTO audit VALUES (new.id, CASE WHEN new.id > 0 THEN 'up' ELSE 'down' END); \
                   UPDATE totals SET n = n + 1; END;\nSELECT 1;";
        for dialect in [SqlDialect::SQLite, SqlDialect::MySQL] {
            let statements = texts(sql, dialect);
            assert_eq!(statements.len(), 2, "{dialect:?} {statements:?}");
            assert!(
                statements[0].ends_with("UPDATE totals SET n = n + 1; END"),
                "{dialect:?}"
            );
            assert_eq!(statements[1], "SELECT 1");
        }
        assert_eq!(
            texts(
                "CREATE TEMP TRIGGER t AFTER DELETE ON a BEGIN DELETE FROM b; END; BEGIN; COMMIT;",
                SqlDialect::SQLite
            ),
            vec![
                "CREATE TEMP TRIGGER t AFTER DELETE ON a BEGIN DELETE FROM b; END",
                "BEGIN",
                "COMMIT"
            ]
        );
    }

    #[test]
    fn keeps_a_mysql_trigger_with_end_if_loop_while_and_repeat_whole() {
        for closer in ["IF", "LOOP", "WHILE", "REPEAT"] {
            let sql = format!(
                "CREATE TRIGGER t BEFORE INSERT ON a FOR EACH ROW BEGIN {closer} x; SET y = 1; END {closer}; SET z = 2; END;\nSELECT 1;"
            );
            let statements = texts(&sql, SqlDialect::MySQL);
            assert_eq!(statements.len(), 2, "{closer}: {statements:?}");
            assert!(statements[0].ends_with("SET z = 2; END"), "{closer}: {statements:?}");
            assert_eq!(statements[1], "SELECT 1");
        }
    }

    #[test]
    fn keeps_a_mysql_trigger_with_a_case_statement_and_nested_begin_whole() {
        let sql = "CREATE TRIGGER t BEFORE INSERT ON a FOR EACH ROW BEGIN \
                   CASE x WHEN 1 THEN SET y = 1; END CASE; \
                   BEGIN SET z = CASE WHEN 1 THEN 2 END; END; \
                   SET w = 3; END;\nSELECT 1;";
        let statements = texts(sql, SqlDialect::MySQL);
        assert_eq!(statements.len(), 2, "{statements:?}");
        assert!(statements[0].ends_with("SET w = 3; END"), "{statements:?}");
    }

    fn postgres(sql: &str) -> Vec<String> {
        texts(sql, SqlDialect::PostgreSQL)
    }

    #[test]
    fn splits_on_semicolons_and_drops_trailing_comments() {
        assert_eq!(
            postgres("CREATE TABLE a (id int);\n-- note\nINSERT INTO a VALUES (1);\n-- end\n"),
            vec!["CREATE TABLE a (id int)", "INSERT INTO a VALUES (1)"]
        );
    }

    #[test]
    fn keeps_the_last_statement_without_a_trailing_semicolon() {
        for dialect in [
            SqlDialect::PostgreSQL,
            SqlDialect::MySQL,
            SqlDialect::SQLite,
            SqlDialect::MsSql,
            SqlDialect::Oracle,
            SqlDialect::Snowflake,
        ] {
            assert_eq!(
                texts("SELECT 1;\n  SELECT 2 -- tail\n", dialect),
                vec!["SELECT 1", "SELECT 2"],
                "{dialect:?}"
            );
        }
    }

    #[test]
    fn keeps_semicolons_inside_strings_and_dollar_quotes() {
        let sql = "SELECT 'a;b';\nCREATE FUNCTION f() RETURNS int AS $$ BEGIN RETURN 1; END; $$ LANGUAGE plpgsql;";
        assert_eq!(
            postgres(sql),
            vec![
                "SELECT 'a;b'",
                "CREATE FUNCTION f() RETURNS int AS $$ BEGIN RETURN 1; END; $$ LANGUAGE plpgsql"
            ]
        );
    }

    #[test]
    fn keeps_tagged_dollar_quoted_bodies_whole() {
        assert_eq!(
            postgres("SELECT $fn$ a; $$ b; $fn$; SELECT 2"),
            vec!["SELECT $fn$ a; $$ b; $fn$", "SELECT 2"]
        );
        assert_eq!(
            texts("SELECT $$ a; b $$; SELECT 2", SqlDialect::Snowflake),
            vec!["SELECT $$ a; b $$", "SELECT 2"]
        );
    }

    #[test]
    fn splits_inside_dollar_signs_where_the_dialect_has_no_dollar_quotes() {
        assert_eq!(
            texts("SELECT $$a; SELECT 2", SqlDialect::MySQL),
            vec!["SELECT $$a", "SELECT 2"]
        );
    }

    #[test]
    fn keeps_semicolons_inside_escape_strings() {
        assert_eq!(
            postgres("SELECT E'it\\'s; fine'; SELECT 2"),
            vec!["SELECT E'it\\'s; fine'", "SELECT 2"]
        );
    }

    #[test]
    fn keeps_semicolons_after_a_backslash_escaped_quote_in_mysql() {
        assert_eq!(
            texts("SELECT 'it\\'s; fine', \"a\\\";b\"; SELECT 2", SqlDialect::MySQL),
            vec!["SELECT 'it\\'s; fine', \"a\\\";b\"", "SELECT 2"]
        );
    }

    #[test]
    fn keeps_semicolons_inside_nested_block_comments() {
        assert_eq!(
            postgres("SELECT 1 /* a; /* b; */ c; */ + 2; SELECT 3"),
            vec!["SELECT 1 /* a; /* b; */ c; */ + 2", "SELECT 3"]
        );
    }

    #[test]
    fn ends_a_block_comment_at_the_first_close_where_the_dialect_does_not_nest() {
        assert_eq!(
            texts("SELECT 1 /* a /* b */; SELECT 2 */", SqlDialect::MySQL),
            vec!["SELECT 1", "SELECT 2 */"]
        );
    }

    #[test]
    fn keeps_a_begin_atomic_body_whole_including_nested_case() {
        let function = "CREATE FUNCTION f() RETURNS int LANGUAGE sql BEGIN ATOMIC SELECT 1; \
                        SELECT CASE WHEN true THEN 2 ELSE 3 END; END";
        assert_eq!(
            postgres(&format!("{function}; SELECT 9;")),
            vec![function.to_string(), "SELECT 9".to_string()]
        );
    }

    #[test]
    fn keeps_a_multi_action_rule_whole() {
        let rule = "CREATE RULE r AS ON INSERT TO t DO ALSO (INSERT INTO a VALUES (1); INSERT INTO b VALUES (1))";
        assert_eq!(
            postgres(&format!("{rule}; SELECT 2")),
            vec![rule.to_string(), "SELECT 2".to_string()]
        );
    }

    #[test]
    fn transaction_control_statements_split_normally() {
        assert_eq!(postgres("BEGIN; SELECT 1; END;"), vec!["BEGIN", "SELECT 1", "END"]);
    }

    #[test]
    fn records_the_line_and_byte_range_of_each_statement() {
        let sql = "-- header\n\nSELECT 1;\nSELECT 2;";
        let statements = split_sql_statements(sql, &SqlDialect::PostgreSQL).unwrap();
        assert_eq!(statements.iter().map(|s| s.line).collect::<Vec<_>>(), vec![3, 4]);
        assert_eq!(
            statements.iter().map(|s| s.range.clone()).collect::<Vec<_>>(),
            vec![11..19, 21..29]
        );
    }

    #[test]
    fn handles_multibyte_characters_before_a_statement() {
        assert_eq!(
            postgres("SELECT '\u{e9}', '\u{fc}'; SELECT 2"),
            vec!["SELECT '\u{e9}', '\u{fc}'", "SELECT 2"]
        );
    }

    #[test]
    fn empty_and_comment_only_scripts_have_no_statements() {
        assert!(split_sql_statements("", &SqlDialect::PostgreSQL).unwrap().is_empty());
        assert!(
            split_sql_statements("-- nothing\n/* here */\n;;\n", &SqlDialect::PostgreSQL)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn statement_words_are_upper_cased_and_skip_comments_strings_numbers_and_quoted_names() {
        let statements = split_sql_statements(
            "create /* c */ index -- d\n concurrently \"Idx\" on t (a, 12, E'x', n'y')",
            &SqlDialect::PostgreSQL,
        )
        .unwrap();
        assert_eq!(
            statements[0].words,
            vec!["CREATE", "INDEX", "CONCURRENTLY", "ON", "T", "A"]
        );
    }

    #[test]
    fn a_single_letter_word_is_kept_when_no_string_follows_it() {
        let statements = split_sql_statements("SELECT e, n FROM b", &SqlDialect::PostgreSQL).unwrap();
        assert_eq!(statements[0].words, vec!["SELECT", "E", "N", "FROM", "B"]);
    }

    #[test]
    fn reports_where_an_unterminated_region_opens() {
        let cases = [
            (SqlDialect::PostgreSQL, "SELECT 1;\nSELECT 'open", 2, 17),
            (SqlDialect::PostgreSQL, "SELECT \"open", 1, 7),
            (SqlDialect::PostgreSQL, "SELECT 1; /* open", 1, 10),
            (SqlDialect::PostgreSQL, "SELECT $t$ open $u$", 1, 7),
            (SqlDialect::PostgreSQL, "SELECT 'it''", 1, 7),
            (SqlDialect::MySQL, "SELECT 'it\\'", 1, 7),
            (SqlDialect::MySQL, "SELECT `open", 1, 7),
            (SqlDialect::MsSql, "SELECT [open", 1, 7),
        ];
        for (dialect, sql, line, offset) in cases {
            assert_eq!(
                split_sql_statements(sql, &dialect),
                Err(UnterminatedRegion { offset, line }),
                "{dialect:?} {sql}"
            );
        }
    }

    #[test]
    fn describes_an_unterminated_region_with_its_line() {
        let error = split_sql_statements("SELECT 1;\n'open", &SqlDialect::PostgreSQL).unwrap_err();
        assert_eq!(
            error.to_string(),
            "unterminated string, quoted identifier, comment or dollar-quoted body opened at line 2"
        );
    }

    #[test]
    fn a_line_comment_never_runs_into_the_next_statement_and_needs_no_newline() {
        assert_eq!(postgres("SELECT 1; -- end"), vec!["SELECT 1"]);
    }
}
