//! Splits a migration file into individual statements and decides whether the
//! file can run inside a transaction.

use sqlparser::dialect::PostgreSqlDialect;
use sqlparser::tokenizer::{Location, Token, Tokenizer};

/// File-level marker that forces a migration to run outside a transaction.
pub const NO_TRANSACTION_HEADER: &str = "scythe:no-transaction";

/// One SQL statement of a migration file, without its terminating semicolon.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SqlStatement {
    /// Statement text, starting at its first token.
    pub text: String,
    /// 1-based line of the statement's first token.
    pub line: usize,
    /// Unquoted keywords and identifiers of the statement in order, upper-cased
    /// and without comments, strings or punctuation.
    pub words: Vec<String>,
}

impl SqlStatement {
    /// First line of the statement, truncated, for error messages.
    pub fn excerpt(&self) -> String {
        self.text.lines().next().unwrap_or("").chars().take(100).collect()
    }

    /// Whether PostgreSQL refuses to run the statement inside a transaction
    /// block, or the statement ends the transaction that would wrap it.
    pub fn needs_autocommit(&self) -> bool {
        let words: Vec<&str> = self.words.iter().map(String::as_str).collect();
        cannot_run_in_transaction(&words)
    }
}

// Statements that cannot run in a transaction block (`CREATE INDEX
// CONCURRENTLY`, `VACUUM`, `CREATE DATABASE`, ...) or that end the wrapping
// transaction (`COMMIT`, `END`, `ABORT`, `ROLLBACK`, `BEGIN`). Matched on the
// statement's words, so comments between keywords do not matter.
fn cannot_run_in_transaction(words: &[&str]) -> bool {
    let has = |word: &str| words.contains(&word);
    let adjacent = |first: &str, second: &str| words.windows(2).any(|pair| pair[0] == first && pair[1] == second);
    match words {
        [] => false,
        ["BEGIN" | "START" | "COMMIT" | "END" | "ABORT" | "VACUUM", ..] => true,
        ["ROLLBACK", rest @ ..] => !rest.contains(&"TO"),
        ["PREPARE", "TRANSACTION", ..] | ["DISCARD", "ALL", ..] | ["ALTER", "SYSTEM", ..] => true,
        ["CLUSTER", rest @ ..] => rest.iter().all(|word| *word == "VERBOSE"),
        ["REINDEX", rest @ ..] => {
            has("CONCURRENTLY")
                || rest
                    .iter()
                    .find(|word| matches!(**word, "INDEX" | "TABLE" | "SCHEMA" | "DATABASE" | "SYSTEM"))
                    .is_some_and(|kind| matches!(*kind, "DATABASE" | "SYSTEM"))
        }
        ["CREATE" | "ALTER" | "DROP", "SUBSCRIPTION", ..] => true,
        ["CREATE" | "DROP", "DATABASE" | "TABLESPACE", ..] => true,
        ["ALTER", "DATABASE", ..] => adjacent("SET", "TABLESPACE"),
        ["ALTER", "TABLE", ..] => adjacent("DETACH", "PARTITION") && has("CONCURRENTLY"),
        ["DROP", "INDEX", "CONCURRENTLY", ..] => true,
        ["CREATE", "INDEX", "CONCURRENTLY", ..] | ["CREATE", "UNIQUE", "INDEX", "CONCURRENTLY", ..] => true,
        _ => false,
    }
}

/// Why a migration runs outside a transaction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StandaloneReason {
    /// The file carries the `-- scythe:no-transaction` header.
    Header,
    /// The statement starting at this line cannot run inside a transaction.
    Statement { line: usize },
}

/// How a migration file is executed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TransactionMode {
    /// All statements and the history record commit or roll back together.
    Transactional,
    /// Statements run one by one in autocommit mode.
    Standalone(StandaloneReason),
}

impl TransactionMode {
    /// Short human-readable description for plan output.
    pub fn describe(&self) -> String {
        match self {
            Self::Transactional => "transactional".to_string(),
            Self::Standalone(StandaloneReason::Header) => format!("no transaction: {NO_TRANSACTION_HEADER} header"),
            Self::Standalone(StandaloneReason::Statement { line }) => {
                format!("no transaction: statement at line {line} cannot run in one")
            }
        }
    }
}

/// Decide the execution mode of a file from its header and statements.
pub fn transaction_mode(sql: &str, statements: &[SqlStatement]) -> TransactionMode {
    if has_no_transaction_header(sql) {
        return TransactionMode::Standalone(StandaloneReason::Header);
    }
    statements
        .iter()
        .find(|statement| statement.needs_autocommit())
        .map_or(TransactionMode::Transactional, |statement| {
            TransactionMode::Standalone(StandaloneReason::Statement { line: statement.line })
        })
}

fn has_no_transaction_header(sql: &str) -> bool {
    sql.lines()
        .map(str::trim)
        .take_while(|line| line.is_empty() || line.starts_with("--"))
        .any(|line| line.trim_start_matches('-').trim() == NO_TRANSACTION_HEADER)
}

/// Split PostgreSQL source into statements. A semicolon does not split inside
/// string literals (including `E'...'`), tagged dollar-quoted bodies, comments
/// (nested block comments included), parentheses (`CREATE RULE ... DO ALSO
/// (a; b)`) or a `BEGIN ATOMIC ... END` function body, where a nested
/// `CASE ... END` is tracked too.
pub fn split_statements(sql: &str) -> Result<Vec<SqlStatement>, String> {
    let tokens = Tokenizer::new(&PostgreSqlDialect {}, sql)
        .tokenize_with_location()
        .map_err(|error| format!("cannot tokenize SQL: {error}"))?;
    let line_starts = line_starts(sql);
    let significant: Vec<_> = tokens
        .iter()
        .filter(|token| !matches!(token.token, Token::Whitespace(_) | Token::EOF))
        .collect();

    let mut statements = Vec::new();
    let mut open: Option<OpenStatement> = None;
    let mut nesting = Nesting::default();
    for (index, token) in significant.iter().enumerate() {
        if token.token == Token::SemiColon && nesting.is_top_level() {
            statements.extend(open.take().map(|statement| statement.close(sql, &line_starts)));
            continue;
        }
        nesting.observe(&token.token, significant.get(index + 1).map(|next| &next.token));
        let statement = open.get_or_insert_with(|| OpenStatement {
            start: token.span.start,
            end: token.span.end,
            words: Vec::new(),
        });
        statement.end = token.span.end;
        if let Token::Word(word) = &token.token
            && word.quote_style.is_none()
        {
            statement.words.push(word.value.to_ascii_uppercase());
        }
    }
    statements.extend(open.map(|statement| statement.close(sql, &line_starts)));
    Ok(statements)
}

struct OpenStatement {
    start: Location,
    end: Location,
    words: Vec<String>,
}

impl OpenStatement {
    fn close(self, sql: &str, line_starts: &[usize]) -> SqlStatement {
        let from = byte_offset(sql, line_starts, self.start);
        let to = byte_offset(sql, line_starts, self.end).max(from);
        SqlStatement {
            text: sql[from..to].to_string(),
            line: self.start.line as usize,
            words: self.words,
        }
    }
}

// Open parentheses and `BEGIN ATOMIC` / `CASE` blocks at the current token.
#[derive(Default)]
struct Nesting {
    parens: usize,
    blocks: usize,
}

impl Nesting {
    fn is_top_level(&self) -> bool {
        self.parens == 0 && self.blocks == 0
    }

    fn observe(&mut self, token: &Token, next: Option<&Token>) {
        match token {
            Token::LParen => self.parens += 1,
            Token::RParen => self.parens = self.parens.saturating_sub(1),
            Token::Word(word) if word.quote_style.is_none() => self.observe_word(&word.value, next),
            _ => {}
        }
    }

    // `BEGIN ATOMIC` opens a block; inside one, `CASE` opens a nested block.
    // Every `END` closes the innermost one (a plain `END` statement outside a
    // block has nothing to close).
    fn observe_word(&mut self, word: &str, next: Option<&Token>) {
        let next_is_atomic =
            matches!(next, Some(Token::Word(w)) if w.quote_style.is_none() && w.value.eq_ignore_ascii_case("atomic"));
        match word.to_ascii_lowercase().as_str() {
            "begin" if next_is_atomic => self.blocks += 1,
            "case" if self.blocks > 0 => self.blocks += 1,
            "end" => self.blocks = self.blocks.saturating_sub(1),
            _ => {}
        }
    }
}

fn line_starts(sql: &str) -> Vec<usize> {
    std::iter::once(0)
        .chain(sql.match_indices('\n').map(|(index, _)| index + 1))
        .collect()
}

fn byte_offset(sql: &str, line_starts: &[usize], location: Location) -> usize {
    let line_start = line_starts
        .get((location.line as usize).saturating_sub(1))
        .copied()
        .unwrap_or(sql.len());
    sql[line_start..]
        .char_indices()
        .nth((location.column as usize).saturating_sub(1))
        .map_or(sql.len(), |(offset, _)| line_start + offset)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn texts(sql: &str) -> Vec<String> {
        split_statements(sql).unwrap().into_iter().map(|s| s.text).collect()
    }

    fn mode(sql: &str) -> TransactionMode {
        transaction_mode(sql, &split_statements(sql).unwrap())
    }

    #[test]
    fn an_unterminated_string_is_a_tokenizer_error() {
        let error = split_statements("SELECT 'unterminated").unwrap_err();
        assert!(error.starts_with("cannot tokenize SQL"), "{error}");
    }

    #[test]
    fn splits_on_semicolons_and_drops_trailing_comments() {
        assert_eq!(
            texts("CREATE TABLE a (id int);\n-- note\nINSERT INTO a VALUES (1);\n-- end\n"),
            vec!["CREATE TABLE a (id int)", "INSERT INTO a VALUES (1)"]
        );
    }

    #[test]
    fn keeps_semicolons_inside_strings_and_dollar_quotes() {
        let sql = "SELECT 'a;b';\nCREATE FUNCTION f() RETURNS int AS $$ BEGIN RETURN 1; END; $$ LANGUAGE plpgsql;";
        assert_eq!(
            texts(sql),
            vec![
                "SELECT 'a;b'",
                "CREATE FUNCTION f() RETURNS int AS $$ BEGIN RETURN 1; END; $$ LANGUAGE plpgsql"
            ]
        );
    }

    #[test]
    fn keeps_tagged_dollar_quoted_bodies_whole() {
        assert_eq!(
            texts("SELECT $fn$ a; $$ b; $fn$; SELECT 2"),
            vec!["SELECT $fn$ a; $$ b; $fn$", "SELECT 2"]
        );
    }

    #[test]
    fn keeps_semicolons_inside_escape_strings() {
        assert_eq!(
            texts("SELECT E'it\\'s; fine'; SELECT 2"),
            vec!["SELECT E'it\\'s; fine'", "SELECT 2"]
        );
    }

    #[test]
    fn keeps_semicolons_inside_nested_block_comments() {
        assert_eq!(
            texts("SELECT 1 /* a; /* b; */ c; */ + 2; SELECT 3"),
            vec!["SELECT 1 /* a; /* b; */ c; */ + 2", "SELECT 3"]
        );
    }

    #[test]
    fn keeps_a_begin_atomic_body_whole_including_nested_case() {
        let function = "CREATE FUNCTION f() RETURNS int LANGUAGE sql BEGIN ATOMIC SELECT 1; \
                        SELECT CASE WHEN true THEN 2 ELSE 3 END; END";
        assert_eq!(
            texts(&format!("{function}; SELECT 9;")),
            vec![function.to_string(), "SELECT 9".to_string()]
        );
    }

    #[test]
    fn keeps_a_multi_action_rule_whole() {
        let rule = "CREATE RULE r AS ON INSERT TO t DO ALSO (INSERT INTO a VALUES (1); INSERT INTO b VALUES (1))";
        assert_eq!(
            texts(&format!("{rule}; SELECT 2")),
            vec![rule.to_string(), "SELECT 2".to_string()]
        );
    }

    #[test]
    fn transaction_control_statements_split_normally() {
        assert_eq!(texts("BEGIN; SELECT 1; END;"), vec!["BEGIN", "SELECT 1", "END"]);
    }

    #[test]
    fn records_the_line_of_each_statement() {
        let statements = split_statements("-- header\n\nSELECT 1;\nSELECT 2;").unwrap();
        assert_eq!(statements.iter().map(|s| s.line).collect::<Vec<_>>(), vec![3, 4]);
    }

    #[test]
    fn handles_multibyte_characters_before_a_statement() {
        assert_eq!(texts("SELECT 'é', 'ü'; SELECT 2"), vec!["SELECT 'é', 'ü'", "SELECT 2"]);
    }

    #[test]
    fn empty_and_comment_only_files_have_no_statements() {
        assert!(split_statements("").unwrap().is_empty());
        assert!(split_statements("-- nothing\n/* here */\n").unwrap().is_empty());
    }

    #[test]
    fn statement_words_are_upper_cased_and_skip_comments_strings_and_quoted_names() {
        let statements = split_statements("create /* c */ index -- d\n concurrently \"Idx\" on t ('x')").unwrap();
        assert_eq!(statements[0].words, vec!["CREATE", "INDEX", "CONCURRENTLY", "ON", "T"]);
    }

    #[test]
    fn plain_ddl_is_transactional() {
        assert_eq!(
            mode("CREATE TABLE a (id int);\nCREATE INDEX a_idx ON a (id);"),
            TransactionMode::Transactional
        );
    }

    #[test]
    fn concurrent_index_runs_standalone_at_its_line() {
        assert_eq!(
            mode("CREATE TABLE a (id int);\n-- build online\nCREATE UNIQUE INDEX CONCURRENTLY a_idx ON a (id);"),
            TransactionMode::Standalone(StandaloneReason::Statement { line: 3 })
        );
    }

    #[test]
    fn statements_that_cannot_run_in_a_transaction_are_detected() {
        for sql in [
            "DROP INDEX CONCURRENTLY a_idx",
            "DROP INDEX CONCURRENTLY IF EXISTS a_idx",
            "CREATE INDEX CONCURRENTLY IF NOT EXISTS a_idx ON a (id)",
            "CREATE /* x */ INDEX CONCURRENTLY a_idx ON a (id)",
            "CREATE INDEX -- c\n CONCURRENTLY a_idx ON a (id)",
            "REINDEX TABLE CONCURRENTLY a",
            "REINDEX (VERBOSE) DATABASE db",
            "REINDEX SYSTEM db",
            "ALTER TABLE p DETACH PARTITION q CONCURRENTLY",
            "ALTER DATABASE db SET TABLESPACE ts",
            "VACUUM a",
            "ALTER SYSTEM SET work_mem = '8MB'",
            "CREATE DATABASE d",
            "DROP DATABASE d",
            "CREATE TABLESPACE ts LOCATION '/tmp'",
            "DROP TABLESPACE ts",
            "CREATE SUBSCRIPTION s CONNECTION 'x' PUBLICATION p",
            "ALTER SUBSCRIPTION s REFRESH PUBLICATION",
            "DROP SUBSCRIPTION s",
            "CLUSTER",
            "CLUSTER VERBOSE",
            "DISCARD ALL",
            "PREPARE TRANSACTION 'x'",
            "COMMIT PREPARED 'x'",
            "ROLLBACK PREPARED 'x'",
            "COMMIT",
            "END",
            "ABORT",
            "ROLLBACK",
            "begin",
            "START TRANSACTION",
        ] {
            assert!(matches!(mode(sql), TransactionMode::Standalone(_)), "{sql}");
        }
    }

    #[test]
    fn statements_that_run_in_a_transaction_stay_transactional() {
        for sql in [
            "CREATE INDEX a_idx ON a (id)",
            "REINDEX TABLE a",
            "REINDEX SCHEMA s",
            "CLUSTER a USING a_idx",
            "DISCARD PLANS",
            "ROLLBACK TO SAVEPOINT s",
            "ALTER TYPE e ADD VALUE 'x'",
            "ALTER TABLE p DETACH PARTITION q",
            "ALTER DATABASE db SET search_path = public",
            "CREATE FUNCTION f() RETURNS int LANGUAGE sql BEGIN ATOMIC SELECT 1; END",
            "SELECT 'VACUUM'",
        ] {
            assert_eq!(mode(sql), TransactionMode::Transactional, "{sql}");
        }
    }

    #[test]
    fn header_forces_standalone_mode_only_in_the_leading_comments() {
        assert_eq!(
            mode("-- scythe:no-transaction\nSELECT 1;"),
            TransactionMode::Standalone(StandaloneReason::Header)
        );
        assert_eq!(
            mode("SELECT 1;\n-- scythe:no-transaction\n"),
            TransactionMode::Transactional
        );
    }
}
