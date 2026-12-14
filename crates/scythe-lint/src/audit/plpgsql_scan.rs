//! A small PL/pgSQL lexer and token-slice helpers.
//!
//! `scythe audit` needs to look inside `LANGUAGE plpgsql` function bodies,
//! which `sqlparser` keeps as one opaque string. This module splits a body
//! into [`Token`]s that already have comments removed and string literals
//! collapsed, so a matcher never mistakes the text of a comment or literal
//! for code. It is a lexer only: it does not parse PL/pgSQL.

use std::fmt;

/// One lexical unit of a PL/pgSQL body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Token {
    /// An unquoted word (keyword or identifier), lower-cased.
    Word(String),
    /// A `"quoted identifier"`, case preserved.
    QuotedIdent(String),
    /// A string literal (`'...'`, `E'...'` or `$tag$...$tag$`), contents only.
    Str(String),
    /// A numeric literal.
    Number(String),
    /// A `$n` reference to the n-th function parameter.
    Positional(usize),
    /// An operator or punctuation mark, e.g. `||`, `::`, `:=`, `(`, `;`.
    Punct(&'static str),
}

impl Token {
    /// Whether this token is the unquoted word `word` (lower-case).
    pub fn is_word(&self, word: &str) -> bool {
        matches!(self, Token::Word(w) if w == word)
    }

    /// The name an identifier token resolves to: unquoted words are already
    /// lower-cased, quoted identifiers keep their case.
    pub fn ident_name(&self) -> Option<&str> {
        match self {
            Token::Word(name) | Token::QuotedIdent(name) => Some(name.as_str()),
            _ => None,
        }
    }

    /// Whether this token is the punctuation `punct`.
    pub fn is_punct(&self, punct: &str) -> bool {
        matches!(self, Token::Punct(p) if *p == punct)
    }
}

/// Why a body could not be tokenized.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScanError {
    /// A `'...'` or `"..."` literal that never closes.
    UnterminatedLiteral,
    /// A `$tag$` string that never closes.
    UnterminatedDollarQuote,
    /// A `/* ... */` comment that never closes.
    UnterminatedComment,
}

impl fmt::Display for ScanError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            ScanError::UnterminatedLiteral => "unterminated quoted literal",
            ScanError::UnterminatedDollarQuote => "unterminated dollar-quoted string",
            ScanError::UnterminatedComment => "unterminated block comment",
        })
    }
}

// Three-character operators, tried before [`PUNCT_PAIRS`] so `->>` never
// reads as `->` followed by a comparison.
const PUNCT_TRIPLES: &[&str] = &["->>", "#>>", "<->"];

// Two-character punctuation. The JSON and containment operators (`->`, `#>`,
// `@>`, `<@`) are listed so their `>` and `<` never read as comparisons.
const PUNCT_PAIRS: &[&str] = &[
    "||", ":=", "::", "<<", ">>", "..", "<=", ">=", "<>", "!=", "=>", "->", "#>", "@>", "<@",
];

const PUNCT_CHARS: &[&str] = &[
    "(", ")", "[", "]", ",", ";", ".", "+", "-", "*", "/", "%", "^", "<", ">", "=", ":", "$", "~", "!", "&", "|", "#",
    "@", "?", "{", "}", "\\",
];

/// Split `source` into tokens, dropping whitespace and comments.
pub fn tokenize(source: &str) -> Result<Vec<Token>, ScanError> {
    let chars: Vec<char> = source.chars().collect();
    let mut tokens = Vec::new();
    let mut pos = 0;
    while pos < chars.len() {
        pos = lex_one(&chars, pos, &mut tokens)?;
    }
    Ok(tokens)
}

fn lex_one(chars: &[char], pos: usize, tokens: &mut Vec<Token>) -> Result<usize, ScanError> {
    let c = chars[pos];
    let next = chars.get(pos + 1).copied();
    match c {
        _ if c.is_whitespace() => Ok(pos + 1),
        '-' if next == Some('-') => Ok(skip_line_comment(chars, pos)),
        '/' if next == Some('*') => skip_block_comment(chars, pos),
        '\'' => lex_string(chars, pos, false, tokens),
        '"' => {
            let (name, end) = read_quoted(chars, pos, '"', false)?;
            tokens.push(Token::QuotedIdent(name));
            Ok(end)
        }
        '$' => lex_dollar(chars, pos, tokens),
        _ if c.is_ascii_digit() => Ok(lex_number(chars, pos, tokens)),
        _ if is_word_start(c) => lex_word(chars, pos, tokens),
        _ => Ok(lex_punct(chars, pos, tokens)),
    }
}

fn skip_line_comment(chars: &[char], pos: usize) -> usize {
    chars[pos..]
        .iter()
        .position(|&c| c == '\n')
        .map_or(chars.len(), |offset| pos + offset + 1)
}

// Block comments nest in PostgreSQL.
fn skip_block_comment(chars: &[char], pos: usize) -> Result<usize, ScanError> {
    let mut depth = 0usize;
    let mut i = pos;
    while i < chars.len() {
        match (chars[i], chars.get(i + 1).copied()) {
            ('/', Some('*')) => {
                depth += 1;
                i += 2;
            }
            ('*', Some('/')) => {
                depth -= 1;
                i += 2;
                if depth == 0 {
                    return Ok(i);
                }
            }
            _ => i += 1,
        }
    }
    Err(ScanError::UnterminatedComment)
}

// Read a literal that opens at `start` with `quote`; a doubled quote is an
// escaped quote, and with `backslash_escapes` a backslash escapes the next
// character. Returns the contents and the position after the closing quote.
fn read_quoted(
    chars: &[char],
    start: usize,
    quote: char,
    backslash_escapes: bool,
) -> Result<(String, usize), ScanError> {
    let mut contents = String::new();
    let mut i = start + 1;
    while i < chars.len() {
        let c = chars[i];
        if c == quote {
            if chars.get(i + 1) == Some(&quote) {
                contents.push(quote);
                i += 2;
                continue;
            }
            return Ok((contents, i + 1));
        }
        if backslash_escapes && c == '\\' {
            i = read_escape(chars, i + 1, &mut contents);
            continue;
        }
        contents.push(c);
        i += 1;
    }
    Err(ScanError::UnterminatedLiteral)
}

// Decode the backslash escape whose first character after the backslash is at
// `from`, the way PostgreSQL does inside `E'...'`: `\n`-style control
// escapes, octal (`\101`), hex (`\x41`) and Unicode (`\u0041`, `\U00000041`)
// code points, and any other character as itself. Returns the position after
// the escape.
fn read_escape(chars: &[char], from: usize, contents: &mut String) -> usize {
    let Some(&first) = chars.get(from) else {
        return from;
    };
    let (radix, max_digits, start) = match first {
        'n' | 't' | 'r' | 'b' | 'f' => {
            contents.push(match first {
                'n' => '\n',
                't' => '\t',
                'r' => '\r',
                'b' => '\u{8}',
                _ => '\u{c}',
            });
            return from + 1;
        }
        '0'..='7' => (8, 3, from),
        'x' => (16, 2, from + 1),
        'u' => (16, 4, from + 1),
        'U' => (16, 8, from + 1),
        other => {
            contents.push(other);
            return from + 1;
        }
    };
    let digits: String = chars[start..]
        .iter()
        .take(max_digits)
        .take_while(|c| c.is_digit(radix))
        .collect();
    match u32::from_str_radix(&digits, radix).ok().and_then(char::from_u32) {
        Some(decoded) => {
            contents.push(decoded);
            start + digits.len()
        }
        None => {
            contents.push(first);
            from + 1
        }
    }
}

fn lex_string(
    chars: &[char],
    pos: usize,
    backslash_escapes: bool,
    tokens: &mut Vec<Token>,
) -> Result<usize, ScanError> {
    let (contents, end) = read_quoted(chars, pos, '\'', backslash_escapes)?;
    tokens.push(Token::Str(contents));
    Ok(end)
}

// `$n` parameter reference, `$tag$...$tag$` string, or a stray `$`.
fn lex_dollar(chars: &[char], pos: usize, tokens: &mut Vec<Token>) -> Result<usize, ScanError> {
    let digits: String = chars[pos + 1..].iter().take_while(|c| c.is_ascii_digit()).collect();
    if !digits.is_empty() {
        tokens.push(Token::Positional(digits.parse().unwrap_or(usize::MAX)));
        return Ok(pos + 1 + digits.len());
    }
    let tag_len = chars[pos + 1..]
        .iter()
        .take_while(|c| c.is_alphanumeric() || **c == '_')
        .count();
    if chars.get(pos + 1 + tag_len) != Some(&'$') {
        return Ok(lex_punct(chars, pos, tokens));
    }
    let delimiter: Vec<char> = chars[pos..=pos + 1 + tag_len].to_vec();
    let body_start = pos + delimiter.len();
    let offset = chars[body_start..]
        .windows(delimiter.len())
        .position(|window| window == delimiter.as_slice())
        .ok_or(ScanError::UnterminatedDollarQuote)?;
    tokens.push(Token::Str(chars[body_start..body_start + offset].iter().collect()));
    Ok(body_start + offset + delimiter.len())
}

fn lex_number(chars: &[char], pos: usize, tokens: &mut Vec<Token>) -> usize {
    let mut end = pos;
    while end < chars.len()
        && (chars[end].is_ascii_alphanumeric()
            || chars[end] == '_'
            || (chars[end] == '.' && chars.get(end + 1).is_some_and(char::is_ascii_digit)))
    {
        end += 1;
    }
    tokens.push(Token::Number(chars[pos..end].iter().collect()));
    end
}

fn is_word_start(c: char) -> bool {
    c.is_alphabetic() || c == '_'
}

fn lex_word(chars: &[char], pos: usize, tokens: &mut Vec<Token>) -> Result<usize, ScanError> {
    let len = chars[pos..]
        .iter()
        .take_while(|c| c.is_alphanumeric() || **c == '_' || **c == '$')
        .count();
    let end = pos + len;
    let word: String = chars[pos..end].iter().collect::<String>().to_lowercase();
    if word == "e" && chars.get(end) == Some(&'\'') {
        return lex_string(chars, end, true, tokens);
    }
    tokens.push(Token::Word(word));
    Ok(end)
}

fn lex_punct(chars: &[char], pos: usize, tokens: &mut Vec<Token>) -> usize {
    for operators in [PUNCT_TRIPLES, PUNCT_PAIRS] {
        let width = operators[0].len();
        let text: String = chars[pos..].iter().take(width).collect();
        if let Some(punct) = operators.iter().find(|p| **p == text) {
            tokens.push(Token::Punct(punct));
            return pos + width;
        }
    }
    let single = chars[pos].to_string();
    // Characters outside the table (unicode symbols and the like) carry no
    // meaning for the matchers; dropping them keeps the lexer total.
    if let Some(punct) = PUNCT_CHARS.iter().find(|p| **p == single) {
        tokens.push(Token::Punct(punct));
    }
    pos + 1
}

// Net nesting depth change of a token; `[` `]` nest like parentheses so
// array constructors and subscripts stay in one piece.
fn depth_delta(token: &Token) -> isize {
    match token {
        Token::Punct("(" | "[") => 1,
        Token::Punct(")" | "]") => -1,
        _ => 0,
    }
}

/// Split `tokens` at each `separator` that is outside parentheses. The
/// separators themselves are dropped; a trailing empty piece is kept so
/// `a,` yields two pieces like `str::split`.
pub fn split_top<'a>(tokens: &'a [Token], separator: &str) -> Vec<&'a [Token]> {
    let mut pieces = Vec::new();
    let mut depth = 0isize;
    let mut start = 0;
    for (i, token) in tokens.iter().enumerate() {
        depth += depth_delta(token);
        if depth == 0 && token.is_punct(separator) {
            pieces.push(&tokens[start..i]);
            start = i + 1;
        }
    }
    pieces.push(&tokens[start..]);
    pieces
}

/// Index of the `)` that closes the `(` at `open`.
pub fn matching_paren(tokens: &[Token], open: usize) -> Option<usize> {
    let mut depth = 0isize;
    for (i, token) in tokens.iter().enumerate().skip(open) {
        depth += depth_delta(token);
        if depth == 0 {
            return Some(i);
        }
    }
    None
}

/// Index of the first token at paren depth 0 for which `is_end` holds,
/// scanning from `from`.
pub fn find_top(tokens: &[Token], from: usize, is_end: impl Fn(&Token) -> bool) -> Option<usize> {
    let mut depth = 0isize;
    for (i, token) in tokens.iter().enumerate().skip(from) {
        if depth == 0 && is_end(token) {
            return Some(i);
        }
        depth += depth_delta(token);
    }
    None
}

/// Index of the last token at paren depth 0 for which `is_end` holds.
pub fn rfind_top(tokens: &[Token], is_end: impl Fn(&Token) -> bool) -> Option<usize> {
    let mut depth = 0isize;
    let mut found = None;
    for (i, token) in tokens.iter().enumerate() {
        if depth == 0 && is_end(token) {
            found = Some(i);
        }
        depth += depth_delta(token);
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    fn word(w: &str) -> Token {
        Token::Word(w.to_string())
    }

    fn string(s: &str) -> Token {
        Token::Str(s.to_string())
    }

    #[test]
    fn tokenizes_words_operators_and_literals() {
        let tokens = tokenize("v := 'a' || Tbl::int; $1").unwrap();
        assert_eq!(
            tokens,
            vec![
                word("v"),
                Token::Punct(":="),
                string("a"),
                Token::Punct("||"),
                word("tbl"),
                Token::Punct("::"),
                word("int"),
                Token::Punct(";"),
                Token::Positional(1),
            ]
        );
    }

    #[test]
    fn comments_are_dropped() {
        let tokens = tokenize("a -- EXECUTE x\n b /* c /* nested */ d */ e").unwrap();
        assert_eq!(tokens, vec![word("a"), word("b"), word("e")]);
    }

    #[test]
    fn string_literals_hide_their_contents() {
        let tokens = tokenize("'it''s ; EXECUTE' E'a\\'b' $q$ x ' y $q$ \"Mixed Case\"").unwrap();
        assert_eq!(
            tokens,
            vec![
                string("it's ; EXECUTE"),
                string("a'b"),
                string(" x ' y "),
                Token::QuotedIdent("Mixed Case".to_string()),
            ]
        );
    }

    #[test]
    fn json_and_containment_operators_are_single_tokens() {
        let tokens = tokenize("a -> b ->> c #> d #>> e @> f <@ g <-> h").unwrap();
        assert_eq!(
            tokens,
            vec![
                word("a"),
                Token::Punct("->"),
                word("b"),
                Token::Punct("->>"),
                word("c"),
                Token::Punct("#>"),
                word("d"),
                Token::Punct("#>>"),
                word("e"),
                Token::Punct("@>"),
                word("f"),
                Token::Punct("<@"),
                word("g"),
                Token::Punct("<->"),
                word("h"),
            ]
        );
    }

    #[test]
    fn comparisons_next_to_a_sign_stay_comparisons() {
        assert_eq!(
            tokenize("a<-1 b>=2 c<>d").unwrap(),
            vec![
                word("a"),
                Token::Punct("<"),
                Token::Punct("-"),
                Token::Number("1".to_string()),
                word("b"),
                Token::Punct(">="),
                Token::Number("2".to_string()),
                word("c"),
                Token::Punct("<>"),
                word("d"),
            ]
        );
    }

    #[test]
    fn escape_strings_decode_their_escapes() {
        for (source, decoded) in [
            ("E'a\\nb'", "a\nb"),
            ("E'it''s'", "it's"),
            ("E'a\\\\b'", "a\\b"),
            ("E'\\x41\\101\\u0042\\U00000043'", "AABC"),
            ("E'\\q\\''", "q'"),
            ("E'bad\\xZ'", "badxZ"),
            ("E'tab\\there'", "tab\there"),
        ] {
            assert_eq!(tokenize(source).unwrap(), vec![string(decoded)], "source: {source}");
        }
    }

    #[test]
    fn numbers_keep_their_fraction() {
        assert_eq!(tokenize("1.5").unwrap(), vec![Token::Number("1.5".to_string())]);
        assert_eq!(
            tokenize("1..3").unwrap(),
            vec![
                Token::Number("1".to_string()),
                Token::Punct(".."),
                Token::Number("3".to_string())
            ]
        );
    }

    #[test]
    fn unterminated_input_is_an_error() {
        assert_eq!(tokenize("'open"), Err(ScanError::UnterminatedLiteral));
        assert_eq!(tokenize("\"open"), Err(ScanError::UnterminatedLiteral));
        assert_eq!(tokenize("$q$ open"), Err(ScanError::UnterminatedDollarQuote));
        assert_eq!(tokenize("/* open"), Err(ScanError::UnterminatedComment));
        assert_eq!(tokenize("E'open\\"), Err(ScanError::UnterminatedLiteral));
    }

    #[test]
    fn split_top_ignores_separators_inside_parens() {
        let tokens = tokenize("a, f(b, c), d").unwrap();
        let pieces = split_top(&tokens, ",");
        assert_eq!(pieces.len(), 3);
        assert_eq!(pieces[1].len(), 6);
    }

    #[test]
    fn split_top_ignores_separators_inside_brackets() {
        let tokens = tokenize("a, ARRAY[1, 2], b[1:2], c").unwrap();
        let lengths: Vec<usize> = split_top(&tokens, ",").iter().map(|piece| piece.len()).collect();
        assert_eq!(lengths, vec![1, 6, 6, 1]);
    }

    #[test]
    fn matching_paren_finds_the_closing_paren() {
        let tokens = tokenize("f(a, (b), c) d").unwrap();
        assert_eq!(matching_paren(&tokens, 1), Some(9));
        assert_eq!(matching_paren(&tokens[..5], 1), None);
    }

    #[test]
    fn find_top_skips_nested_matches() {
        let tokens = tokenize("a (using) using b").unwrap();
        assert_eq!(find_top(&tokens, 0, |t| t.is_word("using")), Some(4));
    }

    #[test]
    fn rfind_top_returns_the_last_top_level_match() {
        let tokens = tokenize("a::int (b::text) c::bigint").unwrap();
        assert_eq!(rfind_top(&tokens, |t| t.is_punct("::")), Some(9));
        assert_eq!(rfind_top(&tokens, |t| t.is_word("missing")), None);
    }
}
