//! Dialect-aware SQL lexing shared by SQL text rewriting in `scythe-core` and
//! `scythe-codegen`.
//!
//! One lexer decides which characters are live SQL and which sit inside a
//! string, quoted identifier, dollar-quoted body or comment, so the `@optional`
//! rewrite and the comment/placeholder rewrites of every backend agree.

use crate::SqlDialect;

/// A classified span of SQL text produced by [`tokenize_sql`].
///
/// One lexer pass drives both comment-stripping (`clean_sql_dialect`,
/// `clean_sql_oneline_dialect`) and placeholder-rewriting (`rewrite_placeholders`)
/// -- see #186 and board #148, where two independent character scanners each got
/// string/comment handling wrong in a different way. `Code` spans are the
/// only spans either consumer may rewrite; every other span is opaque SQL
/// text that must be reproduced byte-for-byte (module the caller's own
/// whitespace joining).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SqlSpanKind {
    /// Ordinary SQL: identifiers, keywords, operators, placeholders.
    Code,
    /// A `'...'` string literal, with `''` as the escape for an embedded quote.
    /// A backslash also escapes the next character in a MySQL/MariaDB or
    /// Snowflake literal and in a PostgreSQL `E'...'` literal.
    SingleQuoted,
    /// A `"..."` quoted identifier, with `""` as the escape for an embedded quote.
    /// Under MySQL/MariaDB it is a string, and a backslash also escapes the
    /// next character.
    DoubleQuoted,
    /// A PostgreSQL `$$...$$` or `$tag$...$tag$` dollar-quoted string.
    DollarQuoted,
    /// A MySQL/MariaDB `` `...` `` quoted identifier, with `` `` `` as the
    /// escape for an embedded backtick. Only ever produced when the caller's
    /// dialect is [`SqlDialect::MySQL`] (board #148 item 2).
    Backtick,
    /// An MSSQL `[...]` delimited identifier, with `]]` as the escape for an
    /// embedded `]`. Only ever produced when the caller's dialect is
    /// [`SqlDialect::MsSql`] (board #148 item 4) -- gating on dialect is what keeps
    /// this from misreading PostgreSQL array-subscript syntax (`arr[1]`).
    Bracketed,
    /// A `-- ...` comment, running to end of line (the newline itself is not
    /// part of the span).
    LineComment,
    /// A `/* ... */` comment. PostgreSQL and MSSQL nest these (see
    /// [`block_comments_nest`]); every other dialect ends the comment at the
    /// first `*/`. An unterminated comment consumes to end of input.
    BlockComment,
}

/// Tokenize `sql` into a sequence of classified spans whose text
/// concatenates back to exactly `sql`.
///
/// This is the single source of truth for "is this character part of a
/// string/identifier/comment, or is it live SQL". `dialect` gates the lexical
/// forms that cannot be told apart from the text alone without knowing the
/// target engine: MySQL/MariaDB backtick identifiers and `#` line comments
/// (only under [`SqlDialect::MySQL`]), and MSSQL `[bracketed]` identifiers
/// (only under [`SqlDialect::MsSql`]) -- `#` in particular collides with
/// PostgreSQL's `#>`/`#>>` JSON operators, and `[`/`]` collide with
/// PostgreSQL array-subscript syntax, so neither can be recognized
/// dialect-blind (board #148). Block comments nest only where
/// [`block_comments_nest`] says so.
pub fn tokenize_sql(sql: &str, dialect: SqlDialect) -> Vec<(SqlSpanKind, String)> {
    let chars: Vec<char> = sql.chars().collect();
    let len = chars.len();
    let mut spans: Vec<(SqlSpanKind, String)> = Vec::new();
    let mut code_buf = String::new();
    let mut i = 0;

    while i < len {
        let c = chars[i];

        if c == '-' && i + 1 < len && chars[i + 1] == '-' {
            flush_code_buf(&mut code_buf, &mut spans);
            let start = i;
            i += 2;
            while i < len && chars[i] != '\n' {
                i += 1;
            }
            spans.push((SqlSpanKind::LineComment, chars[start..i].iter().collect()));
            continue;
        }

        if c == '/' && i + 1 < len && chars[i + 1] == '*' {
            flush_code_buf(&mut code_buf, &mut spans);
            let start = i;
            i += 2;
            let nests = block_comments_nest(dialect);
            let mut depth = 1u32;
            while i < len && depth > 0 {
                if nests && chars[i] == '/' && i + 1 < len && chars[i + 1] == '*' {
                    depth += 1;
                    i += 2;
                } else if chars[i] == '*' && i + 1 < len && chars[i + 1] == '/' {
                    depth -= 1;
                    i += 2;
                } else {
                    i += 1;
                }
            }
            spans.push((SqlSpanKind::BlockComment, chars[start..i].iter().collect()));
            continue;
        }

        if c == '\'' {
            flush_code_buf(&mut code_buf, &mut spans);
            let end = quoted_end(&chars, i, backslash_escapes(&chars, i, dialect));
            spans.push((SqlSpanKind::SingleQuoted, chars[i..end].iter().collect()));
            i = end;
            continue;
        }

        if c == '"' {
            flush_code_buf(&mut code_buf, &mut spans);
            let end = quoted_end(&chars, i, double_quote_backslash_escapes(dialect));
            spans.push((SqlSpanKind::DoubleQuoted, chars[i..end].iter().collect()));
            i = end;
            continue;
        }

        if c == '`' && dialect == SqlDialect::MySQL {
            flush_code_buf(&mut code_buf, &mut spans);
            let end = quoted_end(&chars, i, false);
            spans.push((SqlSpanKind::Backtick, chars[i..end].iter().collect()));
            i = end;
            continue;
        }

        if c == '#' && dialect == SqlDialect::MySQL {
            flush_code_buf(&mut code_buf, &mut spans);
            let start = i;
            while i < len && chars[i] != '\n' {
                i += 1;
            }
            spans.push((SqlSpanKind::LineComment, chars[start..i].iter().collect()));
            continue;
        }

        if c == '[' && dialect == SqlDialect::MsSql {
            flush_code_buf(&mut code_buf, &mut spans);
            let start = i;
            i += 1;
            while i < len {
                if chars[i] == ']' {
                    if i + 1 < len && chars[i + 1] == ']' {
                        i += 2;
                        continue;
                    }
                    i += 1;
                    break;
                }
                i += 1;
            }
            spans.push((SqlSpanKind::Bracketed, chars[start..i].iter().collect()));
            continue;
        }

        if c == '$'
            && let Some(open_end) = match_dollar_quote_open(&chars, i)
        {
            flush_code_buf(&mut code_buf, &mut spans);
            let start = i;
            let delim: Vec<char> = chars[i..open_end].to_vec();
            let mut j = open_end;
            let mut found = false;
            while j < len {
                if chars[j] == '$' && j + delim.len() <= len && chars[j..j + delim.len()] == delim[..] {
                    j += delim.len();
                    found = true;
                    break;
                }
                j += 1;
            }
            if !found {
                j = len;
            }
            spans.push((SqlSpanKind::DollarQuoted, chars[start..j].iter().collect()));
            i = j;
            continue;
        }

        code_buf.push(c);
        i += 1;
    }

    flush_code_buf(&mut code_buf, &mut spans);
    spans
}

/// Whether a `/* ... */` comment may contain another one under `dialect`, so
/// that `/* a /* b */ c */` is one comment. True for PostgreSQL and MSSQL (as
/// in sqlparser's `Dialect::supports_nested_comments`); MySQL, SQLite, Oracle
/// and Snowflake end the comment at the first `*/`, so what follows it is live
/// SQL.
fn block_comments_nest(dialect: SqlDialect) -> bool {
    matches!(dialect, SqlDialect::PostgreSQL | SqlDialect::MsSql)
}

/// The index just past the quoted run that opens at `chars[open]`: the next
/// unescaped occurrence of the same quote character, or the end of the text
/// when the run is unterminated. A doubled quote is an escaped quote, and a
/// backslash also escapes the next character when `backslash` is set.
fn quoted_end(chars: &[char], open: usize, backslash: bool) -> usize {
    let quote = chars[open];
    let len = chars.len();
    let mut i = open + 1;
    while i < len {
        if backslash && chars[i] == '\\' {
            i = (i + 2).min(len);
        } else if chars[i] == quote && i + 1 < len && chars[i + 1] == quote {
            i += 2;
        } else if chars[i] == quote {
            return i + 1;
        } else {
            i += 1;
        }
    }
    len
}

/// Whether a backslash escapes the next character inside the string literal
/// whose opening quote is `chars[quote]`: every MySQL/MariaDB and Snowflake
/// literal, and a PostgreSQL escape-string literal (`E'...'`).
fn backslash_escapes(chars: &[char], quote: usize, dialect: SqlDialect) -> bool {
    match dialect {
        SqlDialect::MySQL | SqlDialect::Snowflake => true,
        SqlDialect::PostgreSQL => {
            quote > 0
                && matches!(chars[quote - 1], 'e' | 'E')
                && (quote == 1 || !(chars[quote - 2].is_alphanumeric() || chars[quote - 2] == '_'))
        }
        _ => false,
    }
}

/// Whether a backslash escapes the next character inside a `"..."` run. Only
/// MySQL/MariaDB: under their default `sql_mode` a double-quoted run is a
/// string, not an identifier, so it takes the same escapes as a `'...'` one.
fn double_quote_backslash_escapes(dialect: SqlDialect) -> bool {
    dialect == SqlDialect::MySQL
}

fn flush_code_buf(code_buf: &mut String, spans: &mut Vec<(SqlSpanKind, String)>) {
    if !code_buf.is_empty() {
        spans.push((SqlSpanKind::Code, std::mem::take(code_buf)));
    }
}

/// If `chars[i]` (a `$`) opens a dollar-quote delimiter (`$$` or `$tag$`),
/// return the index just past the opening delimiter. A tag follows SQL
/// identifier rules (must not start with a digit), which is exactly what
/// keeps this from misfiring on a `$1`-style placeholder.
fn match_dollar_quote_open(chars: &[char], i: usize) -> Option<usize> {
    let mut j = i + 1;
    if j < chars.len() && chars[j] == '$' {
        return Some(j + 1);
    }
    let tag_start = j;
    while j < chars.len() && (chars[j].is_alphanumeric() || chars[j] == '_') {
        j += 1;
    }
    if j > tag_start && j < chars.len() && chars[j] == '$' && !chars[tag_start].is_ascii_digit() {
        return Some(j + 1);
    }
    None
}

/// The [`SqlSpanKind`] of every character of `sql`, indexed by `char` position
/// so it lines up with a `Vec<char>` of the same text.
pub fn char_kinds(sql: &str, dialect: SqlDialect) -> Vec<SqlSpanKind> {
    tokenize_sql(sql, dialect)
        .into_iter()
        .flat_map(|(kind, text)| std::iter::repeat_n(kind, text.chars().count()))
        .collect()
}

/// Whether `c` may continue an identifier: an ASCII letter, digit or `_`.
pub(crate) fn is_identifier_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_'
}

/// Whether `text` is an identifier every target language can spell: an ASCII
/// letter or `_` followed by ASCII letters, digits and `_`.
pub(crate) fn is_identifier(text: &str) -> bool {
    let mut chars = text.chars();
    chars
        .next()
        .is_some_and(|first| first.is_ascii_alphabetic() || first == '_')
        && chars.all(is_identifier_char)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identifiers_start_with_a_letter_or_underscore() {
        let cases = [
            ("a", true),
            ("_a1", true),
            ("Order_By2", true),
            ("", false),
            ("1a", false),
            ("a-b", false),
            ("a b", false),
            ("é", false),
        ];
        for (text, expected) in cases {
            assert_eq!(is_identifier(text), expected, "{text:?}");
        }
    }

    fn opaque(sql: &str, dialect: SqlDialect) -> String {
        sql.chars()
            .zip(char_kinds(sql, dialect))
            .map(|(c, kind)| if kind == SqlSpanKind::Code { '.' } else { c })
            .collect()
    }

    #[test]
    fn kinds_cover_every_character() {
        let sql = "SELECT 'a' -- c\n, \"q\" /* b */ FROM t";
        assert_eq!(char_kinds(sql, SqlDialect::PostgreSQL).len(), sql.chars().count());
    }

    #[test]
    fn kinds_hide_strings_identifiers_dollar_bodies_and_comments() {
        assert_eq!(
            opaque("a = 'x' AND \"b\" = $$y$$ -- z", SqlDialect::PostgreSQL),
            "....'x'.....\"b\"...$$y$$.-- z"
        );
    }

    #[test]
    fn mysql_hides_backticks_and_hash_comments() {
        assert_eq!(opaque("`a` = 1 # c", SqlDialect::MySQL), "`a`.....# c");
        assert_eq!(opaque("`a` = 1", SqlDialect::PostgreSQL), ".......");
    }

    #[test]
    fn mysql_backslash_escapes_a_quote_inside_a_literal() {
        assert_eq!(
            opaque(r"a = 'it\'s' AND b = 1", SqlDialect::MySQL),
            r"....'it\'s'.........."
        );
        assert_eq!(opaque(r"a = 'x\\' AND b", SqlDialect::MySQL), r"....'x\\'......");
    }

    #[test]
    fn postgres_backslash_escapes_only_in_escape_strings() {
        assert_eq!(
            opaque(r"a = E'it\'s' AND b = 1", SqlDialect::PostgreSQL),
            r".....'it\'s'.........."
        );
        assert_eq!(
            opaque(r"a = e'it\'s' AND b", SqlDialect::PostgreSQL),
            r".....'it\'s'......"
        );
        // A plain literal ends at the quote after the backslash.
        assert_eq!(opaque(r"a = 'x\' AND b", SqlDialect::PostgreSQL), r"....'x\'......");
        // An `e` that ends a longer word is not an escape-string prefix.
        assert_eq!(opaque(r"SELECT name'x\' ", SqlDialect::PostgreSQL), r"...........'x\'.");
    }

    #[test]
    fn backslash_escapes_a_quote_in_a_double_quoted_mysql_string_only() {
        let sql = r#"c = "a\"b -- c\"d" AND e = 1"#;
        assert_eq!(opaque(sql, SqlDialect::MySQL), r#"...."a\"b -- c\"d".........."#);
        // Elsewhere `"..."` is an identifier and a backslash is an ordinary character.
        assert_eq!(opaque(sql, SqlDialect::PostgreSQL), r#"...."a\"..-- c\"d" AND e = 1"#);
    }

    #[test]
    fn backslash_escapes_a_quote_inside_a_snowflake_literal() {
        let sql = r"a = 'it\'s' AND b = 1";
        assert_eq!(opaque(sql, SqlDialect::Snowflake), r"....'it\'s'..........");
        for dialect in [SqlDialect::SQLite, SqlDialect::MsSql, SqlDialect::Oracle] {
            assert_eq!(opaque(sql, dialect), r"....'it\'.' AND b = 1", "{dialect:?}");
        }
    }

    #[test]
    fn an_unterminated_escape_does_not_overrun_the_text() {
        let sql = r"a = 'x\";
        assert_eq!(char_kinds(sql, SqlDialect::MySQL).len(), sql.chars().count());
    }

    #[test]
    fn block_comments_nest_only_in_postgresql_and_mssql() {
        let sql = "/* a /* b */ SELECT 1";
        let nested_unterminated = sql;
        let ended_at_first_close = "/* a /* b */.........";
        for (dialect, expected) in [
            (SqlDialect::PostgreSQL, nested_unterminated),
            (SqlDialect::MsSql, nested_unterminated),
            (SqlDialect::MySQL, ended_at_first_close),
            (SqlDialect::SQLite, ended_at_first_close),
            (SqlDialect::Oracle, ended_at_first_close),
            (SqlDialect::Snowflake, ended_at_first_close),
        ] {
            assert_eq!(opaque(sql, dialect), expected, "{dialect:?}");
        }
    }

    #[test]
    fn mssql_hides_bracketed_identifiers() {
        assert_eq!(opaque("[a b] = 1", SqlDialect::MsSql), "[a b]....");
    }
}
