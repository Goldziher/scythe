//! Dialect-aware splitting of a SQL script into statements.
//!
//! Built on the lexer of [`crate::sql_scan`], so a `;` inside a string literal,
//! quoted identifier, comment or dollar-quoted body never ends a statement, and
//! which of those exist follows the [`SqlDialect`].

use std::fmt;
use std::ops::Range;

use crate::dialect::SqlDialect;
use crate::sql_scan::{LexOptions, Token, TokenKind, code_byte_mask, code_token_iter, unterminated_region_start};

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
/// `CREATE TRIGGER` (SQLite, MySQL) or MySQL `CREATE PROCEDURE`, `FUNCTION`
/// or `EVENT`, where a nested `CASE ... END` is tracked
/// too. The last statement needs no terminating semicolon, and a
/// script of only whitespace and comments has no statements.
///
/// # Errors
///
/// [`UnterminatedRegion`] when a string, quoted identifier, block comment or
/// dollar-quoted body is never closed.
pub fn split_sql_statements(sql: &str, dialect: &SqlDialect) -> Result<Vec<SqlStatementSpan>, UnterminatedRegion> {
    let options = LexOptions::for_dialect(dialect);
    let line_starts = line_starts(sql, options.cr_ends_line_comments);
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
        let in_body = open
            .as_ref()
            .is_some_and(|statement| statement.has_begin_end_body(dialect));
        nesting.observe(sql, token, next, in_body);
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

// Objects whose `CREATE` statement can carry a `BEGIN ... END` body.
const BODY_KINDS: [&str; 4] = ["TRIGGER", "PROCEDURE", "FUNCTION", "EVENT"];

// Words that may sit between `CREATE` and the object kind.
const CREATE_MODIFIERS: [&str; 6] = ["OR", "REPLACE", "TEMP", "TEMPORARY", "CONSTRAINT", "DEFINER"];

// Words after `DEFINER = <user>` that show the object is not a routine: the
// user itself is unquoted words, so these end the skip.
const DEFINER_ENDERS: [&str; 4] = ["VIEW", "SQL", "TABLE", "ALGORITHM"];

/// A line of a T-SQL script that holds only `GO`, the batch separator of
/// `sqlcmd` and SSMS: a client command, not SQL.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GoLine {
    /// Byte range of the line without its line terminator, so the separator
    /// can be blanked without moving anything after it.
    pub range: Range<usize>,
    /// 1-based line of the separator.
    pub line: usize,
    /// Whether the line is `GO <count>`, which repeats the batch.
    pub counted: bool,
    /// Byte offset where the next batch starts: the start of the next line, or
    /// past the block comment the line leaves open.
    pub resume: usize,
}

/// The `GO` batch-separator lines of `sql` under the T-SQL lexical rules.
///
/// A line is a separator when only whitespace and comments follow `GO` (any
/// case), or, for `GO <count>`, one number and comments. A comment may stay
/// open at the end of the line: the lines it spans belong to the separator. A
/// `GO` that starts inside a block comment, a multi-line string or a quoted
/// identifier is text, and so is a line with other code after `GO`. Any other
/// dialect has no batch separator, so its result is empty.
pub fn go_separator_lines(sql: &str, dialect: &SqlDialect) -> Vec<GoLine> {
    if *dialect != SqlDialect::MsSql {
        return Vec::new();
    }
    let code = code_byte_mask(sql, dialect);
    let mut lines = Vec::new();
    let mut offset = 0;
    for (index, line) in sql.split_inclusive('\n').enumerate() {
        let content = line.trim_end_matches(['\r', '\n']);
        let line_end = offset + line.len();
        if let Some(counted) = classify_go_line(content, &code[offset..offset + content.len()]) {
            lines.push(GoLine {
                range: offset..offset + content.len(),
                line: index + 1,
                counted,
                resume: resume_after_open_comment(&code, line_end),
            });
        }
        offset = line_end;
    }
    lines
}

// Where the next batch starts after a line ending at `line_end`: there, or past
// the block comment the line leaves open.
fn resume_after_open_comment(code: &[bool], line_end: usize) -> usize {
    if line_end == 0 || code[line_end - 1] {
        return line_end;
    }
    code[line_end..]
        .iter()
        .position(|is_code| *is_code)
        .map_or(code.len(), |gap| line_end + gap)
}

// `Some(counted)` when `line`, whose per-byte code mask is `code`, is a `GO`
// separator.
fn classify_go_line(line: &str, code: &[bool]) -> Option<bool> {
    let leading = line.len() - line.trim_start().len();
    if !code.get(leading).copied().unwrap_or(false) {
        return None;
    }
    let bytes = line.as_bytes();
    if !bytes.get(leading..leading + 2)?.eq_ignore_ascii_case(b"go") {
        return None;
    }
    let after = leading + 2;
    let rest: Vec<usize> = (after..bytes.len())
        .filter(|&index| code[index] && !bytes[index].is_ascii_whitespace())
        .collect();
    if rest.is_empty() {
        return Some(false);
    }
    let is_count = bytes[after].is_ascii_whitespace()
        && rest.iter().all(|&index| bytes[index].is_ascii_digit())
        && rest.windows(2).all(|pair| pair[1] == pair[0] + 1);
    is_count.then_some(true)
}

/// A run of a T-SQL script between `GO` separator lines.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GoBatch<'a> {
    /// The batch text, without the separator lines.
    pub text: &'a str,
    /// Byte offset of `text` in the script.
    pub offset: usize,
    /// 1-based line of the script on which `text` starts.
    pub line: usize,
}

/// The batches of `sql` between its [`go_separator_lines`], and the first line
/// holding a `GO <count>` that repeats a batch (which a caller that cannot
/// repeat a batch should reject).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GoBatches<'a> {
    pub batches: Vec<GoBatch<'a>>,
    pub counted_line: Option<usize>,
}

/// Split `sql` into the batches its `GO` lines separate; a script without one
/// is a single batch. Every separator line ends a batch, a counted one too.
pub fn split_go_batches<'a>(sql: &'a str, dialect: &SqlDialect) -> GoBatches<'a> {
    let separators = go_separator_lines(sql, dialect);
    let counted_line = separators
        .iter()
        .find(|separator| separator.counted)
        .map(|separator| separator.line);
    let mut batches = Vec::with_capacity(separators.len() + 1);
    let (mut start, mut start_line) = (0, 1);
    for separator in &separators {
        batches.push(GoBatch {
            text: &sql[start..separator.range.start],
            offset: start,
            line: start_line,
        });
        start = separator.resume;
        start_line = separator.line + sql[separator.range.end..separator.resume].matches('\n').count();
    }
    batches.push(GoBatch {
        text: &sql[start..],
        offset: start,
        line: start_line,
    });
    GoBatches { batches, counted_line }
}

struct OpenStatement {
    range: Range<usize>,
    words: Vec<String>,
}

impl OpenStatement {
    // Whether the statement so far is a `CREATE` of an object whose body is a
    // `BEGIN ... END` block: a trigger in any dialect, and a procedure,
    // function or event in MySQL and MariaDB.
    fn has_begin_end_body(&self, dialect: &SqlDialect) -> bool {
        match self.created_kind() {
            Some("TRIGGER") => true,
            Some(_) => *dialect == SqlDialect::MySQL,
            None => false,
        }
    }

    // The `TRIGGER`, `PROCEDURE`, `FUNCTION` or `EVENT` a `CREATE` statement
    // creates, past modifiers such as `OR REPLACE`, `TEMP`, `CONSTRAINT` and
    // `DEFINER = <user>` (quoted, `user@host`, `CURRENT_USER`, `CURRENT_USER()`).
    fn created_kind(&self) -> Option<&str> {
        let mut words = self.words.iter().map(String::as_str);
        if words.next() != Some("CREATE") {
            return None;
        }
        let mut in_definer = false;
        for word in words {
            if BODY_KINDS.contains(&word) {
                return Some(word);
            }
            match word {
                "DEFINER" => in_definer = true,
                _ if in_definer && DEFINER_ENDERS.contains(&word) => return None,
                _ if in_definer || CREATE_MODIFIERS.contains(&word) => {}
                _ => return None,
            }
        }
        None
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
// statement: not a number, and not the `E`, `N`, `X`, `B` or `Q` prefix of a string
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
            "E" | "N" | "X" | "B" | "Q"
        )
}

// Open parentheses and `BEGIN ATOMIC` / routine `BEGIN` / `CASE` blocks at the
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

    fn observe(&mut self, sql: &str, token: &Token, next: Option<&Token>, in_body: bool) {
        match (token.kind, &sql[token.span.clone()]) {
            (TokenKind::Symbol, "(") => self.parens += 1,
            (TokenKind::Symbol, ")") => self.parens = self.parens.saturating_sub(1),
            (TokenKind::Word, word) => self.observe_word(sql, word, next, in_body),
            _ => {}
        }
    }

    // `BEGIN ATOMIC`, and the first `BEGIN` of a `CREATE TRIGGER` (or MySQL
    // `CREATE PROCEDURE`, `FUNCTION`, `EVENT`), open a block; inside such a
    // body a nested `BEGIN` opens one too, and inside
    // any block `CASE` opens a nested block. `END` closes the innermost one (a
    // plain `END` statement outside a block has nothing to close). `END IF`,
    // `END LOOP`, `END WHILE` and `END REPEAT` close constructs this scanner
    // never opened, so they leave the depth alone; `END CASE` closes a `CASE`
    // statement.
    fn observe_word(&mut self, sql: &str, word: &str, next: Option<&Token>, in_body: bool) {
        let next_is_atomic = next.is_some_and(|next| next.is_keyword(sql, "ATOMIC"));
        match word.to_ascii_lowercase().as_str() {
            "begin" if next_is_atomic || in_body => self.blocks += 1,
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

// Where each line starts. With `lone_cr`, a carriage return that no line feed
// follows ends a line too.
pub(crate) fn line_starts(sql: &str, lone_cr: bool) -> Vec<usize> {
    let bytes = sql.as_bytes();
    let ends_line = |index: usize| {
        bytes[index] == b'\n' || (lone_cr && bytes[index] == b'\r' && bytes.get(index + 1) != Some(&b'\n'))
    };
    std::iter::once(0)
        .chain(
            (0..bytes.len())
                .filter(|&index| ends_line(index))
                .map(|index| index + 1),
        )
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
    fn ends_a_postgresql_line_comment_at_a_carriage_return() {
        let sql = "-- note\rCREATE TABLE a ();\rCREATE TABLE b ();\r";
        let statements = split_sql_statements(sql, &SqlDialect::PostgreSQL).unwrap();
        let found: Vec<_> = statements.iter().map(|s| (s.text.as_str(), s.line)).collect();
        assert_eq!(found, [("CREATE TABLE a ()", 2), ("CREATE TABLE b ()", 3)]);
        assert_eq!(texts("-- note\rSELECT 1;", SqlDialect::MySQL), Vec::<String>::new());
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

    #[test]
    fn keeps_a_mysql_trigger_with_or_replace_or_a_definer_whole() {
        for head in [
            "CREATE OR REPLACE TRIGGER t",
            "CREATE DEFINER = CURRENT_USER TRIGGER t",
            "CREATE DEFINER = CURRENT_USER() TRIGGER t",
            "CREATE DEFINER=root@localhost TRIGGER t",
            "CREATE DEFINER = 'app'@'%' TRIGGER t",
            "CREATE OR REPLACE DEFINER = `a`@`b` TRIGGER IF NOT EXISTS t",
        ] {
            let sql =
                format!("{head} BEFORE INSERT ON a FOR EACH ROW BEGIN SET NEW.x = 1; SET NEW.y = 2; END;\nSELECT 1;");
            let statements = texts(&sql, SqlDialect::MySQL);
            assert_eq!(statements.len(), 2, "{head}: {statements:?}");
            assert!(statements[0].ends_with("SET NEW.y = 2; END"), "{head}: {statements:?}");
            assert_eq!(statements[1], "SELECT 1");
        }
    }

    #[test]
    fn keeps_a_mysql_procedure_function_or_event_body_whole() {
        let bodies = [
            "CREATE PROCEDURE p() BEGIN SELECT 1; SELECT 2; END",
            "CREATE DEFINER = root@localhost PROCEDURE p(IN a INT) BEGIN SELECT 1; SELECT 2; END",
            "CREATE FUNCTION f() RETURNS INT DETERMINISTIC BEGIN DECLARE x INT; SET x = 1; RETURN x; END",
            "CREATE EVENT e ON SCHEDULE EVERY 1 DAY DO BEGIN DELETE FROM a; DELETE FROM b; END",
            "CREATE PROCEDURE p() lbl: BEGIN IF 1 THEN SELECT 1; END IF; BEGIN SELECT 2; END; \
             w: WHILE 1 DO SELECT 3; END WHILE w; CASE 1 WHEN 1 THEN SELECT 4; END CASE; END lbl",
        ];
        for body in bodies {
            let statements = texts(&format!("{body};\nSELECT 9;"), SqlDialect::MySQL);
            assert_eq!(statements, vec![body.to_string(), "SELECT 9".to_string()], "{body}");
        }
    }

    #[test]
    fn splits_a_mysql_function_without_begin_and_non_mysql_routines_normally() {
        assert_eq!(
            texts("CREATE FUNCTION f() RETURNS INT RETURN 1; SELECT 2;", SqlDialect::MySQL),
            vec!["CREATE FUNCTION f() RETURNS INT RETURN 1", "SELECT 2"]
        );
        assert_eq!(
            texts(
                "CREATE DEFINER = x ALGORITHM = MERGE VIEW v AS SELECT event FROM t; SELECT 2;",
                SqlDialect::MySQL
            ),
            vec![
                "CREATE DEFINER = x ALGORITHM = MERGE VIEW v AS SELECT event FROM t",
                "SELECT 2"
            ]
        );
        assert_eq!(
            postgres(
                "CREATE OR REPLACE TRIGGER t BEFORE INSERT ON a FOR EACH ROW EXECUTE FUNCTION f(); BEGIN; COMMIT;"
            ),
            vec![
                "CREATE OR REPLACE TRIGGER t BEFORE INSERT ON a FOR EACH ROW EXECUTE FUNCTION f()",
                "BEGIN",
                "COMMIT"
            ]
        );
        assert_eq!(
            postgres("CREATE PROCEDURE p() LANGUAGE sql AS 'SELECT 1'; BEGIN; SELECT 2; END;"),
            vec![
                "CREATE PROCEDURE p() LANGUAGE sql AS 'SELECT 1'",
                "BEGIN",
                "SELECT 2",
                "END"
            ]
        );
    }

    #[test]
    fn keeps_an_oracle_alternative_quoted_literal_whole() {
        for literal in [
            "q'[it's; -- ok]'",
            "Q'{a;b's}'",
            "q'(a;b)'",
            "q'<a;b>'",
            "q'!a;b's!'",
            "q'[]'",
        ] {
            assert_eq!(
                texts(&format!("SELECT {literal} FROM dual; SELECT 2"), SqlDialect::Oracle),
                vec![format!("SELECT {literal} FROM dual"), "SELECT 2".to_string()],
                "{literal}"
            );
        }
        let unterminated = split_sql_statements("SELECT q'[a; b'", &SqlDialect::Oracle);
        assert_eq!(unterminated, Err(UnterminatedRegion { offset: 8, line: 1 }));
    }

    #[test]
    fn finds_go_separator_lines_only_in_t_sql_code() {
        let script = "SELECT 1\n  go  -- end\nSELECT 'x\nGO\ny'\n/* a\nGO\n*/\nGo /* done */\nGO 3\nGOTO x\nGO;\n";
        let lines = go_separator_lines(script, &SqlDialect::MsSql);
        assert_eq!(
            lines.iter().map(|line| (line.line, line.counted)).collect::<Vec<_>>(),
            vec![(2, false), (9, false), (10, true)]
        );
        assert_eq!(&script[lines[0].range.clone()], "  go  -- end");
        assert!(go_separator_lines(script, &SqlDialect::PostgreSQL).is_empty());
        assert!(go_separator_lines(script, &SqlDialect::MySQL).is_empty());
    }

    #[test]
    fn a_go_line_with_code_between_comments_or_after_a_count_is_text() {
        for rest in [
            "/* a */ DROP TABLE t /* b */",
            "/* a */ INSERT INTO t VALUES (1) /* b */",
            "5 6",
            "5 SELECT 1",
        ] {
            let script = format!("SELECT 1\nGO {rest}\nSELECT 2");
            assert!(go_separator_lines(&script, &SqlDialect::MsSql).is_empty(), "{rest}");
        }
    }

    #[test]
    fn a_go_line_with_a_comment_that_stays_open_owns_the_lines_the_comment_spans() {
        let script = "CREATE TABLE a (id INT)\nGO /* batch\n end */\nCREATE VIEW v AS SELECT id FROM a\n";
        let split = split_go_batches(script, &SqlDialect::MsSql);

        assert_eq!(
            split
                .batches
                .iter()
                .map(|batch| (batch.text.trim(), batch.line))
                .collect::<Vec<_>>(),
            vec![("CREATE TABLE a (id INT)", 1), ("CREATE VIEW v AS SELECT id FROM a", 3)]
        );
        assert_eq!(split.counted_line, None);
    }

    #[test]
    fn a_counted_go_followed_by_a_comment_is_still_counted() {
        for line in ["GO 5 -- x", "GO 5 /* x */", "GO /* x */ 5", "go 12\t-- x"] {
            let script = format!("SELECT 1\n{line}\nSELECT 2");
            let split = split_go_batches(&script, &SqlDialect::MsSql);
            assert_eq!(split.counted_line, Some(2), "{line}");
        }
        assert_eq!(
            split_go_batches("SELECT 1\nGO5\nSELECT 2", &SqlDialect::MsSql).counted_line,
            None
        );
    }

    #[test]
    fn splits_a_t_sql_script_into_go_batches_with_their_offsets_and_lines() {
        let script = "CREATE TABLE a (id INT)\nGO\nCREATE VIEW v AS SELECT id FROM a\r\n go\r\nSELECT 1\nGO 2\n";
        let split = split_go_batches(script, &SqlDialect::MsSql);
        assert_eq!(split.counted_line, Some(6));
        assert_eq!(
            split
                .batches
                .iter()
                .map(|batch| (batch.text, batch.line))
                .collect::<Vec<_>>(),
            vec![
                ("CREATE TABLE a (id INT)\n", 1),
                ("CREATE VIEW v AS SELECT id FROM a\r\n", 3),
                ("SELECT 1\n", 5),
                ("", 7)
            ]
        );
        for batch in &split.batches {
            assert_eq!(&script[batch.offset..batch.offset + batch.text.len()], batch.text);
        }
        let single = split_go_batches("SELECT 1\nGO", &SqlDialect::MsSql);
        assert_eq!(single.batches.len(), 2);
        assert_eq!(single.batches[1].text, "");
        assert_eq!(single.counted_line, None);
        assert_eq!(split_go_batches("SELECT 1\nGO\n", &SqlDialect::MySQL).batches.len(), 1);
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
