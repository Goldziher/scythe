//! Lexical scanning of raw SQL text shared by the pre-parse passes.
//!
//! Several passes inspect SQL before (or instead of) handing it to the
//! parser: splitting a script into statements, finding keywords, matching
//! parentheses. Each must ignore text that is not code. [`sql_outside_mask`]
//! is the single definition of what that means, parameterised by the lexical
//! rules of the SQL dialect ([`LexOptions`]).

use std::ops::Range;

use crate::dialect::SqlDialect;

/// Which string literals treat a backslash as an escape character.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BackslashEscapes {
    /// No literal does (standard SQL, SQLite, SQL Server, Oracle).
    Never,
    /// Only `E'...'` literals do (PostgreSQL).
    EscapeStringsOnly,
    /// Every `'...'` literal does, but not a `"..."` quoted identifier (Snowflake).
    SingleQuotedStrings,
    /// Every `'...'` and `"..."` literal does (MySQL, MariaDB).
    AllStrings,
}

/// The dialect-dependent lexical rules [`sql_outside_mask`] applies.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct LexOptions {
    /// Whether `/* ... */` comments nest.
    pub nested_comments: bool,
    /// Whether `$$ ... $$` and `$tag$ ... $tag$` quote a string.
    pub dollar_quotes: bool,
    /// Which literals honour backslash escapes.
    pub backslash_escapes: BackslashEscapes,
    /// Whether `#` starts a comment that runs to the end of the line.
    pub hash_comments: bool,
    /// Whether `--` starts a comment only when a whitespace character follows
    /// (MySQL: `1--1` is `1 - -1`), as `sqlparser` tokenizes it.
    pub dash_comments_need_space: bool,
    /// Whether `//` starts a comment that runs to the end of the line.
    pub double_slash_comments: bool,
    /// Whether backticks quote an identifier, with a doubled backtick as the escape.
    pub backtick_identifiers: bool,
    /// Whether `[...]` quotes an identifier, with `]]` as the escape.
    pub bracket_identifiers: bool,
    /// Whether `q'[...]'` alternative-quoting literals exist (Oracle): the
    /// delimiter after `q'` closes the literal only when followed by `'`.
    pub oracle_q_quotes: bool,
    /// Whether a carriage return ends a line comment, as a line feed does.
    pub cr_ends_line_comments: bool,
}

impl LexOptions {
    /// Standard SQL: no nested comments, dollar quotes, backslash escapes,
    /// `#` or `//` comments, or backtick and bracket identifiers.
    const STANDARD: Self = Self {
        nested_comments: false,
        dollar_quotes: false,
        backslash_escapes: BackslashEscapes::Never,
        hash_comments: false,
        dash_comments_need_space: false,
        double_slash_comments: false,
        backtick_identifiers: false,
        bracket_identifiers: false,
        oracle_q_quotes: false,
        cr_ends_line_comments: false,
    };

    /// PostgreSQL's rules, also the ones used for PostgreSQL-only rewrites.
    pub(crate) const POSTGRESQL: Self = Self {
        nested_comments: true,
        dollar_quotes: true,
        backslash_escapes: BackslashEscapes::EscapeStringsOnly,
        cr_ends_line_comments: true,
        ..Self::STANDARD
    };

    /// The rules of `dialect`.
    ///
    /// Each rule follows the `sqlparser` tokenizer of that dialect where the
    /// tokenizer sets it on purpose (nested comments, `#` and `//` comments,
    /// backslash escapes, which identifier quotes exist). Where `sqlparser`
    /// only inherits a generic default that the database does not share, the
    /// database wins: `$$ ... $$` is a quoted body only in PostgreSQL and
    /// Snowflake, and backticks quote identifiers only in MySQL and SQLite.
    pub(crate) fn for_dialect(dialect: &SqlDialect) -> Self {
        match dialect {
            SqlDialect::PostgreSQL => Self::POSTGRESQL,
            SqlDialect::MySQL => Self {
                backslash_escapes: BackslashEscapes::AllStrings,
                hash_comments: true,
                dash_comments_need_space: true,
                backtick_identifiers: true,
                ..Self::STANDARD
            },
            SqlDialect::MsSql => Self {
                nested_comments: true,
                bracket_identifiers: true,
                ..Self::STANDARD
            },
            SqlDialect::Snowflake => Self {
                dollar_quotes: true,
                backslash_escapes: BackslashEscapes::SingleQuotedStrings,
                double_slash_comments: true,
                ..Self::STANDARD
            },
            SqlDialect::SQLite => Self {
                backtick_identifiers: true,
                bracket_identifiers: true,
                ..Self::STANDARD
            },
            SqlDialect::Oracle => Self {
                oracle_q_quotes: true,
                ..Self::STANDARD
            },
        }
    }
}

/// Whether `byte` can be part of an unquoted identifier or keyword.
pub(crate) fn is_identifier_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_'
}

/// For every byte of `sql`, whether it is code (`true`) or inside a string
/// literal, quoted identifier, comment or dollar-quoted body (`false`).
/// Delimiters belong to the region they open and close.
///
/// Recognised regions (`options` selects the dialect-dependent ones):
/// - `'...'` with `''` as the escape; with `\` escapes too when
///   [`LexOptions::backslash_escapes`] says so (for PostgreSQL only after an
///   `E` / `e` that is not the tail of a longer word, `E'...'`);
/// - `"..."` with `""` as the escape (and `\` escapes for MySQL);
/// - backtick identifiers when [`LexOptions::backtick_identifiers`] and `[...]`
///   identifiers when [`LexOptions::bracket_identifiers`];
/// - `-- ...` to the end of the line (only before a whitespace character when
///   [`LexOptions::dash_comments_need_space`]), and likewise `# ...` when
///   [`LexOptions::hash_comments`] and `// ...` when
///   [`LexOptions::double_slash_comments`];
/// - `q'[...]'` and the other `q'<delimiter>...<delimiter>'` literals when
///   [`LexOptions::oracle_q_quotes`], where `[`, `{`, `(` and `<` close with their
///   mirror and any other delimiter closes with itself;
/// - `/* ... */`, which nests only when [`LexOptions::nested_comments`];
/// - `$$ ... $$` and `$tag$ ... $tag$` when [`LexOptions::dollar_quotes`].
///
/// A word is consumed whole before the next region is looked for, so a `$`
/// inside an identifier (`c$1`, `a$$tag$`) never opens a dollar quote.
///
/// An unterminated region extends to the end of the input.
pub(crate) fn sql_outside_mask(sql: &str, options: LexOptions) -> Vec<bool> {
    outside_mask(sql.len(), &sql_regions(sql, options))
}

/// The [`sql_outside_mask`] of a text of `length` bytes whose regions are
/// `regions`, for a caller that needs the regions as well.
pub(crate) fn outside_mask(length: usize, regions: &[Range<usize>]) -> Vec<bool> {
    let mut outside = vec![true; length];
    for region in regions {
        outside[region.clone()].fill(false);
    }
    outside
}

/// For every byte of `sql`, whether it is code (`true`) or inside a string
/// literal, quoted identifier, comment or dollar-quoted body (`false`) under
/// the lexical rules of `dialect`. Delimiters belong to the region they open
/// and close, so a `--` comment's own bytes are `false`.
pub fn code_byte_mask(sql: &str, dialect: &SqlDialect) -> Vec<bool> {
    sql_outside_mask(sql, LexOptions::for_dialect(dialect))
}

/// Whether `byte` can be part of an unquoted PostgreSQL identifier or keyword:
/// [`is_identifier_byte`] plus `$`, which is allowed after the first character.
pub(crate) fn is_word_byte(byte: u8) -> bool {
    is_identifier_byte(byte) || byte == b'$'
}

/// ASCII-uppercase copy of `sql` with the same byte length, where every byte
/// inside a string, quoted identifier, comment or dollar-quoted body is
/// replaced by a space, and so is every non-ASCII byte. Positions in the
/// result line up with `sql`, so a keyword search on it yields offsets valid
/// in `sql`.
pub(crate) fn code_mask(sql: &str, options: LexOptions) -> String {
    let masked = sql
        .bytes()
        .zip(sql_outside_mask(sql, options))
        .map(|(byte, is_code)| {
            if is_code && byte.is_ascii() {
                byte.to_ascii_uppercase()
            } else {
                b' '
            }
        })
        .collect();
    String::from_utf8(masked).expect("mask is ASCII by construction")
}

/// Byte offsets of every `;` in `sql` that terminates a statement: a `;` that
/// is code, not part of a string, quoted identifier, comment or (where
/// `options` allow them) dollar-quoted body.
pub(crate) fn terminator_offsets(sql: &str, options: LexOptions) -> Vec<usize> {
    sql_outside_mask(sql, options)
        .into_iter()
        .zip(sql.bytes())
        .enumerate()
        .filter(|(_, (is_code, byte))| *is_code && *byte == b';')
        .map(|(offset, _)| offset)
        .collect()
}

/// The byte ranges of the regions [`sql_outside_mask`] masks, in order. A
/// region starts where the scan is back in code, so a delimiter inside another
/// region does not open one.
pub(crate) fn sql_regions(sql: &str, options: LexOptions) -> Vec<Range<usize>> {
    let mut regions = Vec::new();
    let mut index = 0usize;
    while index < sql.len() {
        let Some(region) = region_at(sql, index, options) else {
            index = word_end(sql.as_bytes(), index);
            continue;
        };
        regions.push(index..region.end);
        index = region.end;
    }
    regions
}

/// `sql` from its first code token on: leading whitespace and comments under
/// `options` are skipped, and an input of only those gives `""`.
pub(crate) fn skip_leading_comments(sql: &str, options: LexOptions) -> &str {
    code_token_iter(sql, options)
        .next()
        .map_or("", |token| &sql[token.span.start..])
}

/// Byte offset where the first string literal, quoted identifier, block comment
/// or dollar-quoted body of `sql` opens without a closing delimiter, or `None`
/// when every region is closed.
pub(crate) fn unterminated_region_start(sql: &str, options: LexOptions) -> Option<usize> {
    let mut index = 0usize;
    while index < sql.len() {
        let Some(region) = region_at(sql, index, options) else {
            index = word_end(sql.as_bytes(), index);
            continue;
        };
        if !region.terminated {
            return Some(index);
        }
        index = region.end;
    }
    None
}

/// What a [`Token`] is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TokenKind {
    /// An unquoted identifier or keyword (or a number).
    Word,
    /// A string literal, quoted identifier or dollar-quoted body.
    Quoted,
    /// Any other single ASCII byte.
    Symbol,
}

/// A lexical token of `sql`: its kind and byte range.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Token {
    pub kind: TokenKind,
    pub span: std::ops::Range<usize>,
}

impl Token {
    /// Whether this is the unquoted word `keyword`, ignoring ASCII case.
    pub(crate) fn is_keyword(&self, sql: &str, keyword: &str) -> bool {
        self.kind == TokenKind::Word && sql[self.span.clone()].eq_ignore_ascii_case(keyword)
    }

    /// Whether this can name an object: an unquoted word or a quoted identifier.
    pub(crate) fn is_name(&self) -> bool {
        self.kind != TokenKind::Symbol
    }
}

/// The tokens of `sql` in order, without whitespace and comments.
pub(crate) fn code_tokens(sql: &str, options: LexOptions) -> Vec<Token> {
    code_token_iter(sql, options).collect()
}

/// [`code_tokens`] one token at a time, so a caller that needs only the first
/// few tokens lexes no further.
pub(crate) fn code_token_iter(sql: &str, options: LexOptions) -> impl Iterator<Item = Token> + '_ {
    let bytes = sql.as_bytes();
    let mut index = 0usize;
    std::iter::from_fn(move || {
        while index < bytes.len() {
            let byte = bytes[index];
            let (kind, end) = if let Some(region) = region_at(sql, index, options) {
                if region.is_comment {
                    index = region.end;
                    continue;
                }
                (TokenKind::Quoted, region.end)
            } else if starts_word(byte) {
                (TokenKind::Word, word_end(bytes, index))
            } else if byte.is_ascii_whitespace() {
                index += 1;
                continue;
            } else {
                (TokenKind::Symbol, index + 1)
            };
            let token = Token { kind, span: index..end };
            index = end;
            return Some(token);
        }
        None
    })
}

/// The code tokens of `sql` under PostgreSQL's lexical rules, as text: a word
/// is upper-cased, every other token (a string, a quoted identifier or one
/// symbol byte) is kept as written. Whitespace and comments are skipped, so
/// `drop /* c */ index` and `DROP INDEX` give the same words, and a quoted
/// `"CLUSTER"` never equals the keyword.
pub fn code_tokens_as_text(sql: &str) -> Vec<String> {
    code_tokens_as_text_iter(sql).collect()
}

/// [`code_tokens_as_text`] one token at a time, so a caller that needs only the
/// first few tokens of a statement lexes no further.
pub fn code_tokens_as_text_iter(sql: &str) -> impl Iterator<Item = String> + '_ {
    code_token_iter(sql, LexOptions::POSTGRESQL).map(move |token| {
        let text = &sql[token.span];
        match token.kind {
            TokenKind::Word => text.to_ascii_uppercase(),
            TokenKind::Quoted | TokenKind::Symbol => text.to_string(),
        }
    })
}

/// Byte length of the opening `$tag$` (or `$$`) delimiter at the start of
/// `value`, or `None` when `value` does not start with one.
///
/// A tag is empty or follows PostgreSQL's identifier rules without `$`: ASCII
/// letters, any non-ASCII character, digits after the first character, and
/// underscores. A tag never starts with a digit, so a positional placeholder
/// (`$1`, `$1$2`) is never a delimiter.
fn dollar_quote_delimiter(value: &str) -> Option<usize> {
    let bytes = value.as_bytes();
    if bytes.first() != Some(&b'$') {
        return None;
    }
    let closing = value[1..].find('$')? + 1;
    let tag = &bytes[1..closing];
    let valid = tag.iter().all(|byte| is_identifier_byte(*byte) || !byte.is_ascii())
        && !tag.first().is_some_and(u8::is_ascii_digit);
    valid.then_some(closing + 1)
}

// A string literal, quoted identifier, comment or dollar-quoted body.
struct Region {
    // Byte offset just past the region.
    end: usize,
    is_comment: bool,
    // Whether the closing delimiter is present (a line comment always is).
    terminated: bool,
}

impl Region {
    fn comment((end, terminated): (usize, bool)) -> Self {
        Self {
            end,
            is_comment: true,
            terminated,
        }
    }

    fn quoted((end, terminated): (usize, bool)) -> Self {
        Self {
            end,
            is_comment: false,
            terminated,
        }
    }

    fn line_comment(end: usize) -> Self {
        Self::comment((end, true))
    }
}

/// The region that opens at `start`, or `None` when `start` does not open one.
fn region_at(sql: &str, start: usize, options: LexOptions) -> Option<Region> {
    let bytes = sql.as_bytes();
    let next_is = |byte: u8| bytes.get(start + 1) == Some(&byte);
    match bytes[start] {
        b'\'' => {
            if let Some(quoted) = options
                .oracle_q_quotes
                .then(|| oracle_q_quote_end(sql, start))
                .flatten()
            {
                return Some(Region::quoted(quoted));
            }
            let backslash = match options.backslash_escapes {
                BackslashEscapes::Never => false,
                BackslashEscapes::EscapeStringsOnly => is_escape_string(bytes, start),
                BackslashEscapes::SingleQuotedStrings | BackslashEscapes::AllStrings => true,
            };
            Some(Region::quoted(quoted_end(bytes, start, b'\'', backslash)))
        }
        b'"' => Some(Region::quoted(quoted_end(
            bytes,
            start,
            b'"',
            options.backslash_escapes == BackslashEscapes::AllStrings,
        ))),
        b'`' if options.backtick_identifiers => Some(Region::quoted(quoted_end(bytes, start, b'`', false))),
        b'[' if options.bracket_identifiers => Some(Region::quoted(quoted_end(bytes, start, b']', false))),
        b'-' if next_is(b'-') && dash_comment_opens(sql, start, options) => {
            Some(Region::line_comment(line_comment_end(bytes, start, options)))
        }
        b'#' if options.hash_comments => Some(Region::line_comment(line_comment_end(bytes, start, options))),
        b'/' if next_is(b'/') && options.double_slash_comments => {
            Some(Region::line_comment(line_comment_end(bytes, start, options)))
        }
        b'/' if next_is(b'*') => Some(Region::comment(block_comment_end(
            bytes,
            start,
            options.nested_comments,
        ))),
        b'$' if options.dollar_quotes => dollar_quote_end(sql, start).map(Region::quoted),
        _ => None,
    }
}

/// End of the Oracle `q'<delimiter>...<delimiter>'` literal whose opening quote
/// is at `quote`, or `None` when the quote does not follow a `q` / `Q` that
/// starts a word or no usable delimiter follows it.
fn oracle_q_quote_end(sql: &str, quote: usize) -> Option<(usize, bool)> {
    let bytes = sql.as_bytes();
    let prefix = quote.checked_sub(1)?;
    if !matches!(bytes[prefix], b'q' | b'Q')
        || prefix
            .checked_sub(1)
            .is_some_and(|before| continues_word(bytes[before]))
    {
        return None;
    }
    let open = sql[quote + 1..].chars().next()?;
    if open.is_whitespace() || open == '\'' {
        return None;
    }
    let close = match open {
        '[' => ']',
        '{' => '}',
        '(' => ')',
        '<' => '>',
        other => other,
    };
    let body = quote + 1 + open.len_utf8();
    let closing = format!("{close}'");
    Some(
        sql[body..]
            .find(&closing)
            .map_or((sql.len(), false), |found| (body + found + closing.len(), true)),
    )
}

fn dash_comment_opens(sql: &str, start: usize, options: LexOptions) -> bool {
    !options.dash_comments_need_space || sql[start + 2..].chars().next().is_some_and(char::is_whitespace)
}

/// Whether the quote at `quote` opens an `E'...'` string.
fn is_escape_string(bytes: &[u8], quote: usize) -> bool {
    let Some(prefix) = quote.checked_sub(1) else {
        return false;
    };
    matches!(bytes[prefix], b'E' | b'e')
        && prefix
            .checked_sub(1)
            .is_none_or(|before| !continues_word(bytes[before]))
}

/// Whether `byte` extends a word to its right, so that a `$` or `E` after it
/// is part of that word rather than the start of a token. PostgreSQL allows
/// `$` after the first character of an identifier.
pub fn continues_word(byte: u8) -> bool {
    is_identifier_byte(byte) || byte == b'$' || !byte.is_ascii()
}

/// [`continues_word`] for a `char`: whether a `$` after `previous` belongs to
/// the word `previous` ends instead of opening a dollar quote or a `$N`
/// placeholder.
pub fn continues_word_char(previous: char) -> bool {
    !previous.is_ascii() || continues_word(previous as u8)
}

/// Whether `byte` can begin a word: a `$` cannot, it begins a placeholder or
/// a dollar quote.
fn starts_word(byte: u8) -> bool {
    byte != b'$' && continues_word(byte)
}

/// End of the word that starts at `start`, or `start + 1` when no word does.
fn word_end(bytes: &[u8], start: usize) -> usize {
    if !starts_word(bytes[start]) {
        return start + 1;
    }
    start + bytes[start..].iter().take_while(|byte| continues_word(**byte)).count()
}

/// End of the quoted region opening at `start` and closed by `close`, which a
/// doubled `close` escapes; `backslash_escapes` makes `\x` skip the next byte.
/// The flag says whether the closing delimiter was found.
fn quoted_end(bytes: &[u8], start: usize, close: u8, backslash_escapes: bool) -> (usize, bool) {
    let mut index = start + 1;
    while index < bytes.len() {
        if backslash_escapes && bytes[index] == b'\\' {
            index += 2;
        } else if bytes[index] != close {
            index += 1;
        } else if bytes.get(index + 1) == Some(&close) {
            index += 2;
        } else {
            return (index + 1, true);
        }
    }
    (bytes.len(), false)
}

fn line_comment_end(bytes: &[u8], start: usize, options: LexOptions) -> usize {
    bytes[start..]
        .iter()
        .position(|byte| *byte == b'\n' || (options.cr_ends_line_comments && *byte == b'\r'))
        .map_or(bytes.len(), |offset| start + offset)
}

fn block_comment_end(bytes: &[u8], start: usize, nested: bool) -> (usize, bool) {
    let mut depth = 1usize;
    let mut index = start + 2;
    while index + 1 < bytes.len() {
        match (bytes[index], bytes[index + 1]) {
            (b'/', b'*') if nested => {
                depth += 1;
                index += 2;
            }
            (b'*', b'/') => {
                depth -= 1;
                index += 2;
                if depth == 0 {
                    return (index, true);
                }
            }
            _ => index += 1,
        }
    }
    (bytes.len(), false)
}

fn dollar_quote_end(sql: &str, start: usize) -> Option<(usize, bool)> {
    let tag_len = dollar_quote_delimiter(&sql[start..])?;
    let tag = &sql[start..start + tag_len];
    let body = start + tag_len;
    Some(
        sql[body..]
            .find(tag)
            .map_or((sql.len(), false), |close| (body + close + tag_len, true)),
    )
}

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
    /// A `$$...$$` or `$tag$...$tag$` dollar-quoted string (PostgreSQL and
    /// Snowflake; see [`LexOptions::for_dialect`]).
    DollarQuoted,
    /// A MySQL/MariaDB `` `...` `` quoted identifier, with `` `` `` as the
    /// escape for an embedded backtick. Produced for MySQL/MariaDB and SQLite.
    Backtick,
    /// A `[...]` delimited identifier, with `]]` as the escape for an embedded
    /// `]`. Produced for MSSQL and SQLite only; gating on dialect keeps this
    /// from misreading PostgreSQL array-subscript syntax (`arr[1]`).
    Bracketed,
    /// A `-- ...` comment, or a MySQL/MariaDB `#` or Snowflake `//` comment,
    /// running to end of line (the newline itself is not part of the span).
    LineComment,
    /// A `/* ... */` comment. PostgreSQL and MSSQL nest these (see
    /// [`LexOptions::nested_comments`]); every other dialect ends the comment at the
    /// first `*/`. An unterminated comment consumes to end of input.
    BlockComment,
}

/// Tokenize `sql` into a sequence of classified spans whose text
/// concatenates back to exactly `sql`.
///
/// The spans are the regions [`sql_regions`] finds under the lexical rules of
/// `dialect` ([`LexOptions::for_dialect`]), with the code between them as
/// [`SqlSpanKind::Code`]; this is the single definition of "is this character
/// part of a string, identifier or comment, or is it live SQL".
pub fn tokenize_sql(sql: &str, dialect: SqlDialect) -> Vec<(SqlSpanKind, String)> {
    let mut spans = Vec::new();
    let mut cursor = 0usize;
    for region in sql_regions(sql, LexOptions::for_dialect(&dialect)) {
        if region.start > cursor {
            spans.push((SqlSpanKind::Code, sql[cursor..region.start].to_string()));
        }
        spans.push((region_kind(&sql[region.clone()]), sql[region.clone()].to_string()));
        cursor = region.end;
    }
    if cursor < sql.len() {
        spans.push((SqlSpanKind::Code, sql[cursor..].to_string()));
    }
    spans
}

/// The [`SqlSpanKind`] of a region, from the delimiter that opens it.
fn region_kind(region: &str) -> SqlSpanKind {
    match region.as_bytes()[0] {
        b'\'' => SqlSpanKind::SingleQuoted,
        b'"' => SqlSpanKind::DoubleQuoted,
        b'`' => SqlSpanKind::Backtick,
        b'[' => SqlSpanKind::Bracketed,
        b'$' => SqlSpanKind::DollarQuoted,
        b'/' if region.starts_with("/*") => SqlSpanKind::BlockComment,
        _ => SqlSpanKind::LineComment,
    }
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
    use crate::sql_split::split_sql_statements;

    /// `sql` with every masked byte replaced by `_`, for ASCII input.
    fn visible_with(sql: &str, options: LexOptions) -> String {
        sql.bytes()
            .zip(sql_outside_mask(sql, options))
            .map(|(byte, outside)| if outside { byte as char } else { '_' })
            .collect()
    }

    fn visible(sql: &str) -> String {
        visible_with(sql, LexOptions::POSTGRESQL)
    }

    fn masked(length: usize) -> String {
        "_".repeat(length)
    }

    #[test]
    fn should_mask_regions_with_their_delimiters() {
        let cases = [
            ("a 'b' c", format!("a {} c", masked(3))),
            ("a 'it''s' c", format!("a {} c", masked(7))),
            ("a \"b\" c", format!("a {} c", masked(3))),
            ("a \"x\"\"y\" c", format!("a {} c", masked(6))),
            ("a -- b\nc", format!("a {}\nc", masked(4))),
            ("a /* b */ c", format!("a {} c", masked(7))),
            ("a /* b /* c */ d */ e", format!("a {} e", masked(17))),
            ("a $$ b; $$ c", format!("a {} c", masked(8))),
            ("a $t$ b; $t$ c", format!("a {} c", masked(10))),
            ("a $t$ $u$ x; $u$ $t$ c", format!("a {} c", masked(18))),
        ];
        for (sql, expected) in cases {
            assert_eq!(visible(sql), expected, "{sql}");
        }
    }

    #[test]
    fn should_honour_backslash_escapes_only_in_escape_strings() {
        let cases = [
            ("E'a\\'b' c", format!("E{} c", masked(6))),
            ("e'a\\'b' c", format!("e{} c", masked(6))),
            ("'a\\' c", format!("{} c", masked(4))),
            ("xE'a\\' c", format!("xE{} c", masked(4))),
        ];
        for (sql, expected) in cases {
            assert_eq!(visible(sql), expected, "{sql}");
        }
    }

    #[test]
    fn should_not_open_a_dollar_quote_after_an_identifier_byte() {
        for sql in ["SELECT v$a$ FROM t", "SELECT v1$a$ FROM t", "SELECT v_$a$ FROM t"] {
            assert_eq!(visible(sql), sql);
        }
        assert!(
            sql_outside_mask("\u{e9}$a$ x", LexOptions::POSTGRESQL)
                .iter()
                .all(|outside| *outside)
        );
    }

    #[test]
    fn should_not_open_a_dollar_quote_inside_an_identifier_with_consecutive_dollars() {
        for sql in [
            "CREATE TABLE t (a$$tag$ int); CREATE DOMAIN d AS int;",
            "SELECT a$$ FROM t; SELECT 1",
        ] {
            assert_eq!(visible(sql), sql);
        }
    }

    #[test]
    fn should_open_adjacent_dollar_quotes_after_a_closing_delimiter() {
        assert_eq!(visible("a $$x$$$$y$$ b"), format!("a {} b", masked(10)));
        assert_eq!(visible("$$x$$ $t$y$t$"), format!("{} {}", masked(5), masked(7)));
    }

    #[test]
    fn should_not_treat_positional_placeholders_as_quotes() {
        let sql = "SELECT $1, $2 FROM t WHERE a = $1$2";
        assert_eq!(visible(sql), sql);
    }

    #[test]
    fn should_parse_dollar_quote_delimiters() {
        let cases = [
            ("$1$ x", None),
            ("$1abc$ x", None),
            ("$a b$ x", None),
            ("$a", None),
            ("a$$", None),
            ("$a1$ x", Some(4)),
            ("$$ x", Some(2)),
            ("$_$ x", Some(3)),
            ("$\u{e9}$ x", Some(4)),
            ("$a\u{e9}1$ x", Some(6)),
            ("$1\u{e9}$ x", None),
            ("$\u{e9}a$b$ x", Some(5)),
        ];
        for (value, expected) in cases {
            assert_eq!(dollar_quote_delimiter(value), expected, "{value}");
        }
    }

    #[test]
    fn should_mask_to_the_end_when_a_region_is_unterminated() {
        let cases = [
            ("a $t$ b; c", 2),
            ("a $$ b; c", 2),
            ("a 'b; c", 2),
            ("a \"b; c", 2),
            ("a /* b; c", 2),
            ("a /* b /* c */ d", 2),
            ("a -- b; c", 2),
        ];
        for (sql, first_masked) in cases {
            assert_eq!(visible(sql), format!("a {}", masked(sql.len() - first_masked)), "{sql}");
        }
    }

    #[test]
    fn should_mask_a_dollar_quote_with_a_non_ascii_tag() {
        let sql = "a $\u{e9}$\n-- migrate:down\n$\u{e9}$ b";
        let mask = sql_outside_mask(sql, LexOptions::POSTGRESQL);
        let body_start = sql.find("$\u{e9}$").unwrap();
        assert!(mask[..body_start].iter().all(|outside| *outside));
        assert!(mask[body_start..sql.len() - 2].iter().all(|outside| !*outside));
        assert!(mask[sql.len() - 2..].iter().all(|outside| *outside));
    }

    #[test]
    fn should_close_a_dollar_quote_only_on_its_own_tag() {
        assert_eq!(visible("$a$ x $b$ y $a$ z"), format!("{} z", masked(15)));
    }

    #[test]
    fn should_return_a_mask_the_length_of_the_input() {
        let sql = "SELECT '\u{e9}' -- \u{fc}\n, $$\u{f1}$$";
        assert_eq!(sql_outside_mask(sql, LexOptions::POSTGRESQL).len(), sql.len());
    }

    #[test]
    fn should_apply_the_lexical_rules_of_each_dialect() {
        let cases = [
            (SqlDialect::MySQL, "a 'it\\'s;' c", format!("a {} c", masked(8))),
            (SqlDialect::MySQL, "a \"it\\\";\" c", format!("a {} c", masked(7))),
            (
                SqlDialect::MySQL,
                "a /* b /* c */ ; */ d",
                format!("a {} ; */ d", masked(12)),
            ),
            (SqlDialect::MySQL, "a $$ ; $$ c", "a $$ ; $$ c".to_string()),
            (SqlDialect::MySQL, "a # it's ;\nb", format!("a {}\nb", masked(8))),
            (SqlDialect::MySQL, "a `it's;` c", format!("a {} c", masked(7))),
            (SqlDialect::MySQL, "a `x``y;` c", format!("a {} c", masked(7))),
            (SqlDialect::MySQL, "a [x'y] c", format!("a [x{}", masked(5))),
            (SqlDialect::MySQL, "a // x ; c", "a // x ; c".to_string()),
            (SqlDialect::MySQL, "a `t#1;` c", format!("a {} c", masked(6))),
            (SqlDialect::MySQL, "a `t``#;` c", format!("a {} c", masked(7))),
            (SqlDialect::SQLite, "a `t#1;` c", format!("a {} c", masked(6))),
            (SqlDialect::PostgreSQL, "a `b` c", "a `b` c".to_string()),
            (
                SqlDialect::SQLite,
                "a 'x\\' ; 'y' c",
                format!("a {} ; {} c", masked(4), masked(3)),
            ),
            (
                SqlDialect::SQLite,
                "a /* b /* c */ ; */ d",
                format!("a {} ; */ d", masked(12)),
            ),
            (SqlDialect::SQLite, "a $t$ ; $t$ c", "a $t$ ; $t$ c".to_string()),
            (SqlDialect::SQLite, "a `it's;` c", format!("a {} c", masked(7))),
            (SqlDialect::SQLite, "a [it's;] c", format!("a {} c", masked(7))),
            (SqlDialect::SQLite, "a # ; c", "a # ; c".to_string()),
            (
                SqlDialect::MsSql,
                "a /* b /* c */ ; */ d",
                format!("a {} d", masked(17)),
            ),
            (SqlDialect::MsSql, "a $$ ; $$ c", "a $$ ; $$ c".to_string()),
            (SqlDialect::MsSql, "a [o'brien;] c", format!("a {} c", masked(10))),
            (SqlDialect::MsSql, "a [x]];y] c", format!("a {} c", masked(7))),
            (SqlDialect::MsSql, "a #t ; c", "a #t ; c".to_string()),
            (SqlDialect::MsSql, "a `x'y` c", format!("a `x{}", masked(5))),
            (SqlDialect::Snowflake, "a $$ ; $$ c", format!("a {} c", masked(7))),
            (
                SqlDialect::Snowflake,
                "a 'x\\' ; 'y' c",
                format!("a {}y{}", masked(8), masked(3)),
            ),
            (SqlDialect::Snowflake, "a \"x\\\" ; c", format!("a {} ; c", masked(4))),
            (SqlDialect::Snowflake, "a # ; c", "a # ; c".to_string()),
            (SqlDialect::MySQL, "a --x ; c", "a --x ; c".to_string()),
            (SqlDialect::MySQL, "a -- x ; c", format!("a {}", masked(8))),
            (SqlDialect::MySQL, "a --\nb", format!("a {}\nb", masked(2))),
            (SqlDialect::MySQL, "a --", "a --".to_string()),
            (SqlDialect::MySQL, "a --\tx ; c", format!("a {}", masked(8))),
            (SqlDialect::MySQL, "a --\rx\nb", format!("a {}\nb", masked(4))),
            (SqlDialect::MySQL, "a --\u{a0}x ; c", format!("a {}", masked(9))),
            (SqlDialect::MySQL, "a --\u{1}x ; c", "a --\u{1}x ; c".to_string()),
            (SqlDialect::PostgreSQL, "a --x ; c", format!("a {}", masked(7))),
            (SqlDialect::Snowflake, "a // x'y ;\nb", format!("a {}\nb", masked(8))),
            (SqlDialect::Snowflake, "a `x ; c", "a `x ; c".to_string()),
            (
                SqlDialect::Oracle,
                "a /* b /* c */ ; */ d",
                format!("a {} ; */ d", masked(12)),
            ),
            (SqlDialect::Oracle, "a # `x [y ; c", "a # `x [y ; c".to_string()),
            (SqlDialect::Oracle, "q'[it's;]' c", format!("q{} c", masked(9))),
            (SqlDialect::Oracle, "Q'{a--b}' c", format!("Q{} c", masked(8))),
            (SqlDialect::Oracle, "q'(a;b)' c", format!("q{} c", masked(7))),
            (SqlDialect::Oracle, "q'<a;b>' c", format!("q{} c", masked(7))),
            (SqlDialect::Oracle, "q'!a;b's!' c", format!("q{} c", masked(9))),
            (SqlDialect::Oracle, "q'[]' c", format!("q{} c", masked(4))),
            (SqlDialect::Oracle, "xq'[a;b]' c", format!("xq{} c", masked(7))),
            (
                SqlDialect::PostgreSQL,
                "q'[it's;]' c",
                format!("q{}s;]{}", masked(5), masked(3)),
            ),
            (
                SqlDialect::PostgreSQL,
                "a 'x\\' ; 'y' c",
                format!("a {} ; {} c", masked(4), masked(3)),
            ),
            (SqlDialect::PostgreSQL, "a # [x ; `y", "a # [x ; `y".to_string()),
        ];
        for (dialect, sql, expected) in cases {
            assert_eq!(
                visible_with(sql, LexOptions::for_dialect(&dialect)),
                expected,
                "{dialect:?} {sql}"
            );
        }
    }

    fn code_words(sql: &str) -> Vec<String> {
        let mask = code_mask(sql, LexOptions::POSTGRESQL);
        assert_eq!(mask.len(), sql.len(), "{sql}");
        mask.split_whitespace().map(str::to_string).collect()
    }

    #[test]
    fn should_blank_everything_that_is_not_code_in_the_code_mask() {
        let cases: [(&str, &[&str]); 11] = [
            ("select 1 from t", &["SELECT", "1", "FROM", "T"]),
            (r#"SELECT "for key share" FROM t"#, &["SELECT", "FROM", "T"]),
            ("$$ FOR NO KEY UPDATE $$", &[]),
            ("$a$ FOR KEY SHARE $a$", &[]),
            ("/* FOR KEY SHARE */ x", &["X"]),
            ("/* a /* FOR UPDATE */ FOR SHARE */ x", &["X"]),
            ("-- FOR KEY SHARE\nx", &["X"]),
            ("'it''s FOR KEY SHARE' x", &["X"]),
            (r"E'it\'s FOR KEY SHARE' x", &["E", "X"]),
            ("\u{e9} x", &["X"]),
            ("'unterminated FOR KEY SHARE", &[]),
        ];
        for (sql, expected) in cases {
            assert_eq!(code_words(sql), expected, "{sql}");
        }
    }

    #[test]
    fn should_keep_placeholders_and_dollar_identifiers_in_the_code_mask() {
        let cases: [(&str, &[&str]); 2] = [
            ("a = $1 and b = $2", &["A", "=", "$1", "AND", "B", "=", "$2"]),
            ("a$b$ x", &["A$B$", "X"]),
        ];
        for (sql, expected) in cases {
            assert_eq!(code_words(sql), expected, "{sql}");
        }
    }

    #[test]
    fn should_count_dollar_as_a_word_byte_but_not_a_space() {
        assert!(is_word_byte(b'$') && is_word_byte(b'a') && is_word_byte(b'_'));
        assert!(!is_identifier_byte(b'$') && !is_word_byte(b' '));
    }

    #[test]
    fn should_find_statement_terminators_by_dialect() {
        let cases = [
            (
                SqlDialect::PostgreSQL,
                "SELECT ';'; -- ;\nDO $$ BEGIN PERFORM 1; END $$; /* ; */ SELECT \"a;b\"",
                vec![10, 46],
            ),
            (SqlDialect::MySQL, "SELECT 'it\\'s;'; SELECT 1;", vec![15, 25]),
            (SqlDialect::SQLite, "SELECT $$; SELECT 2;", vec![9, 19]),
            (SqlDialect::PostgreSQL, "SELECT $$; SELECT 2; $$;", vec![23]),
            (SqlDialect::PostgreSQL, "SELECT 1 # it's;\n;", vec![]),
            (SqlDialect::Snowflake, "SELECT 1 # it's;\n;", vec![]),
            (SqlDialect::MySQL, "SELECT 1--1;", vec![11]),
            (SqlDialect::MySQL, "SELECT 1-- 1;\n;", vec![14]),
            (SqlDialect::PostgreSQL, "SELECT 1--1;", vec![]),
            (SqlDialect::PostgreSQL, "SELECT 'a\\';b';", vec![11]),
            (SqlDialect::SQLite, "SELECT 'a\\';b';", vec![11]),
            (SqlDialect::MsSql, "SELECT 'a\\';b';", vec![11]),
            (SqlDialect::Oracle, "SELECT 'a\\';b';", vec![11]),
            (SqlDialect::Oracle, "SELECT q'[a;b's]'; SELECT 2;", vec![17, 27]),
            (
                SqlDialect::Oracle,
                "SELECT q'{a;b}', q'(c;d)', q'<e;f>', q'!g;h!';",
                vec![45],
            ),
            (SqlDialect::PostgreSQL, "SELECT q'[a;b's]'; SELECT 2;", vec![]),
            (SqlDialect::MySQL, "SELECT 'a\\';b';", vec![14]),
            (SqlDialect::Snowflake, "SELECT 'a\\';b';", vec![14]),
            (SqlDialect::MySQL, "SELECT [a;'b] FROM t;", vec![9]),
            (SqlDialect::PostgreSQL, "SELECT [a;'b] FROM t;", vec![9]),
            (SqlDialect::Oracle, "SELECT [a;'b] FROM t;", vec![9]),
            (SqlDialect::MsSql, "SELECT `a;'b` FROM t;", vec![9]),
            (SqlDialect::Snowflake, "SELECT `a;'b` FROM t;", vec![9]),
        ];
        for (dialect, sql, expected) in cases {
            assert_eq!(
                terminator_offsets(sql, LexOptions::for_dialect(&dialect)),
                expected,
                "{dialect:?} {sql}"
            );
        }
    }

    /// Each statement holds one `;` that the dialect's lexical rules hide
    /// inside a comment, string or quoted identifier, and ends with the only
    /// real terminator.
    #[test]
    fn should_hide_semicolons_inside_each_dialects_quoted_regions() {
        let cases = [
            (SqlDialect::PostgreSQL, "DO $$ BEGIN PERFORM 1; END $$;"),
            (SqlDialect::PostgreSQL, "SELECT E'a\\';b';"),
            (SqlDialect::PostgreSQL, "SELECT 1 /* a /* ; */ ; */ ;"),
            (SqlDialect::MySQL, "SELECT 1 # it's;\n;"),
            (SqlDialect::MySQL, "SELECT `a;'b` FROM t;"),
            (SqlDialect::MySQL, "SELECT \"a\\\";b\";"),
            (SqlDialect::MySQL, "SELECT 1 /* a /* ; */ ;"),
            (SqlDialect::SQLite, "SELECT `a;'b` FROM t;"),
            (SqlDialect::SQLite, "SELECT [a;'b] FROM t;"),
            (SqlDialect::SQLite, "SELECT \"a;'b\" FROM t;"),
            (SqlDialect::MsSql, "SELECT [a;'b] FROM t;"),
            (SqlDialect::MsSql, "SELECT [a]];b] FROM t;"),
            (SqlDialect::MsSql, "SELECT 1 /* a /* ; */ ; */ ;"),
            (SqlDialect::Snowflake, "SELECT $$a;$$;"),
            (SqlDialect::Snowflake, "SELECT 1 // it's;\n;"),
            (SqlDialect::Snowflake, "SELECT 1 -- it's;\n;"),
            (SqlDialect::Oracle, "SELECT 1 /* a /* ; */ ;"),
            (SqlDialect::Oracle, "SELECT \"a;'b\" FROM t;"),
        ];
        for (dialect, sql) in cases {
            assert_eq!(
                terminator_offsets(sql, LexOptions::for_dialect(&dialect)),
                [sql.len() - 1],
                "{dialect:?} {sql}"
            );
        }
    }

    #[test]
    fn should_mask_hash_comments_only_where_the_dialect_has_them() {
        let sql = "a # it's\nb";
        assert_eq!(
            visible_with(sql, LexOptions::for_dialect(&SqlDialect::MySQL)),
            format!("a {}\nb", masked(6))
        );
        assert_eq!(
            visible_with(sql, LexOptions::POSTGRESQL),
            format!("a # it{}", masked(4))
        );
    }

    #[test]
    fn should_list_the_regions_in_order() {
        assert_eq!(
            sql_regions("a 'b' -- c\n/* d */", LexOptions::POSTGRESQL),
            vec![2..5, 6..10, 11..18]
        );
    }

    #[test]
    fn should_tokenize_code_without_whitespace_and_comments() {
        let sql = "a /* c */ \"q;\" -- n\n; x$1 '\u{e9}'";
        let rendered: Vec<(TokenKind, &str)> = code_tokens(sql, LexOptions::POSTGRESQL)
            .into_iter()
            .map(|token| (token.kind, &sql[token.span]))
            .collect();
        assert_eq!(
            rendered,
            [
                (TokenKind::Word, "a"),
                (TokenKind::Quoted, "\"q;\""),
                (TokenKind::Symbol, ";"),
                (TokenKind::Word, "x$1"),
                (TokenKind::Quoted, "'\u{e9}'"),
            ]
        );
    }

    #[test]
    fn should_keep_a_dollar_inside_a_word_but_not_start_one() {
        let sql = "c$1 $1 d$$";
        let rendered: Vec<&str> = code_tokens(sql, LexOptions::POSTGRESQL)
            .into_iter()
            .map(|token| &sql[token.span])
            .collect();
        assert_eq!(rendered, ["c$1", "$", "1", "d$$"]);
    }

    #[test]
    fn should_give_code_tokens_upper_cased_with_quotes_and_symbols_as_written() {
        assert_eq!(
            code_tokens_as_text("drop /* c */ Index \"Idx\" -- n\n; 'x'"),
            ["DROP", "INDEX", "\"Idx\"", ";", "'x'"]
        );
        assert!(code_tokens_as_text("-- only a comment").is_empty());
    }

    #[test]
    fn should_give_the_same_text_tokens_one_at_a_time() {
        let sql = "drop /* c */ Index \"Idx\" -- n\n; 'x'";
        let mut tokens = code_tokens_as_text_iter(sql);
        assert_eq!(tokens.next().as_deref(), Some("DROP"));
        assert_eq!(tokens.next().as_deref(), Some("INDEX"));
        assert_eq!(tokens.collect::<Vec<_>>(), ["\"Idx\"", ";", "'x'"]);
        assert_eq!(code_tokens_as_text_iter("").next(), None);
    }

    #[test]
    fn should_match_keywords_case_insensitively_only_for_words() {
        let sql = "Drop 'drop' $";
        let tokens = code_tokens(sql, LexOptions::POSTGRESQL);
        assert!(tokens[0].is_keyword(sql, "DROP"));
        assert!(!tokens[1].is_keyword(sql, "DROP"));
        assert!(tokens[0].is_name() && tokens[1].is_name() && !tokens[2].is_name());
    }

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

    /// `sql` with every non-code byte replaced by `_`, from the byte mask.
    fn visible_by_mask(sql: &str, dialect: SqlDialect) -> String {
        sql.bytes()
            .zip(code_byte_mask(sql, &dialect))
            .map(|(byte, is_code)| if is_code { byte as char } else { '_' })
            .collect()
    }

    /// The same view, rebuilt from the classified spans.
    fn visible_by_spans(sql: &str, dialect: SqlDialect) -> String {
        tokenize_sql(sql, dialect)
            .into_iter()
            .map(|(kind, text)| {
                if kind == SqlSpanKind::Code {
                    text
                } else {
                    "_".repeat(text.len())
                }
            })
            .collect()
    }

    /// The same view, rebuilt from the per-character kinds.
    fn visible_by_char_kinds(sql: &str, dialect: SqlDialect) -> String {
        sql.chars()
            .zip(char_kinds(sql, dialect))
            .map(|(character, kind)| if kind == SqlSpanKind::Code { character } else { '_' })
            .collect()
    }

    /// Every consumer reads the same regions: the byte mask, the span
    /// tokenizer, the per-character kinds and the statement splitter must
    /// agree on tricky input of each dialect. Each script holds two
    /// statements, with `;` inside the regions that hide it.
    #[test]
    fn should_agree_across_every_public_view_on_tricky_input_of_each_dialect() {
        let cases = [
            (
                SqlDialect::PostgreSQL,
                "SELECT $a$ x; $b$ y; $a$; SELECT 2",
                format!("SELECT {}; SELECT 2", masked(17)),
            ),
            (
                SqlDialect::PostgreSQL,
                r"SELECT E'it\'s;', 'a\'; SELECT 2",
                format!("SELECT E{}, {}; SELECT 2", masked(8), masked(4)),
            ),
            (
                SqlDialect::PostgreSQL,
                "SELECT 1 /* a /* b; */ c; */; SELECT 2",
                format!("SELECT 1 {}; SELECT 2", masked(19)),
            ),
            (
                SqlDialect::PostgreSQL,
                "SELECT '-- not; a comment'; SELECT 2 -- real; comment",
                format!("SELECT {}; SELECT 2 {}", masked(19), masked(16)),
            ),
            (
                SqlDialect::PostgreSQL,
                "SELECT c$1, $1 FROM t; SELECT 2",
                "SELECT c$1, $1 FROM t; SELECT 2".to_string(),
            ),
            (
                SqlDialect::MySQL,
                r#"SELECT 'it\'s; x', "a\"; b"; SELECT 2"#,
                format!("SELECT {}, {}; SELECT 2", masked(10), masked(8)),
            ),
            (
                SqlDialect::MySQL,
                "SELECT 1 # note; x\n; SELECT 2",
                format!("SELECT 1 {}\n; SELECT 2", masked(9)),
            ),
            (
                SqlDialect::MySQL,
                "SELECT 1--1; SELECT `a;b`",
                format!("SELECT 1--1; SELECT {}", masked(5)),
            ),
            (
                SqlDialect::MySQL,
                "SELECT $$a; SELECT 2",
                "SELECT $$a; SELECT 2".to_string(),
            ),
            (
                SqlDialect::MySQL,
                "SELECT 'a--b'; -- c;d\nSELECT 2",
                format!("SELECT {}; {}\nSELECT 2", masked(6), masked(6)),
            ),
            (
                SqlDialect::Snowflake,
                "SELECT $$a; 'b$$; SELECT 2",
                format!("SELECT {}; SELECT 2", masked(9)),
            ),
            (
                SqlDialect::Snowflake,
                "SELECT 'it\\'s; x'; // c; d\nSELECT 2",
                format!("SELECT {}; {}\nSELECT 2", masked(10), masked(7)),
            ),
            (
                SqlDialect::Snowflake,
                r#"SELECT "a\"; SELECT 2"#,
                format!("SELECT {}; SELECT 2", masked(4)),
            ),
            (
                SqlDialect::MsSql,
                "SELECT [a;]]b] /* x /* y; */ z; */; SELECT 2",
                format!("SELECT {} {}; SELECT 2", masked(7), masked(19)),
            ),
            (
                SqlDialect::SQLite,
                "SELECT `a;b`, [c;d]; SELECT 2 /* e; */",
                format!("SELECT {}, {}; SELECT 2 {}", masked(5), masked(5), masked(8)),
            ),
            (
                SqlDialect::Oracle,
                r#"SELECT 'it''s; x' FROM dual; SELECT "a;b" FROM dual /* c; */"#,
                format!(
                    "SELECT {} FROM dual; SELECT {} FROM dual {}",
                    masked(10),
                    masked(5),
                    masked(8)
                ),
            ),
            (
                SqlDialect::Oracle,
                r"SELECT 'a\'; SELECT 2",
                format!("SELECT {}; SELECT 2", masked(4)),
            ),
        ];
        for (dialect, sql, expected) in cases {
            assert_eq!(visible_by_mask(sql, dialect), expected, "mask {dialect:?} {sql}");
            assert_eq!(visible_by_spans(sql, dialect), expected, "spans {dialect:?} {sql}");
            assert_eq!(visible_by_char_kinds(sql, dialect), expected, "kinds {dialect:?} {sql}");
            let statements = split_sql_statements(sql, &dialect).unwrap();
            assert_eq!(statements.len(), 2, "statements {dialect:?} {sql}");
            assert!(
                statements.iter().all(|statement| statement.text.starts_with("SELECT")),
                "{dialect:?} {sql}"
            );
        }
    }
}
