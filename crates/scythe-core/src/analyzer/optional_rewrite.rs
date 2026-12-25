//! The SQL rewrite behind `-- @optional`, and the check that it applies.
//!
//! `@optional name` types a parameter nullable *and* rewrites every predicate
//! that tests the parameter into `($N IS NULL OR <predicate>)`, so a caller
//! passes `NULL` to skip the filter. The rewrite works on SQL text, after
//! comments are gone and before placeholders are renumbered for a driver, so
//! the same engine serves analysis (which rejects an annotation that would
//! change nothing) and every backend (which emits the rewritten SQL).
//!
//! Lexing goes through [`crate::sql_scan`], so string literals, quoted
//! identifiers (`"a"`, `` `a` ``, `[a]`), dollar-quoted bodies and comments
//! (`--`, `/* */`, and `#` on MySQL) are never read as predicates.
//!
//! Where an optional parameter may sit at all (a position where a NULL argument
//! can only add rows) is decided on the parsed statement by
//! [`super::optional_placement`], before this module reads the SQL text. This
//! module only locates a predicate and wraps its text: it does not judge the
//! clause or the negation around it.
//!
//! Every occurrence of an optional parameter must be accounted for. An
//! occurrence is
//!
//! - inside a predicate the rewrite wraps: a comparison `operand <op> $N` or
//!   `$N <op> operand`, where an operand is a column, a function call, a cast,
//!   a parenthesised expression (`(doc ->> 'k')::int`) or a JSON access chain
//!   (`doc -> 'a' ->> 'b'`, `doc #>> '{a,b}'`), with `<op>` one of `=`, `<>`,
//!   `!=`, `<`, `<=`, `>`, `>=`, `[NOT] LIKE`, `[NOT] ILIKE`; the right side may be a `||`
//!   concatenation containing the parameter (`name ILIKE '%' || $N || '%'`);
//!   a quantified comparison `operand <op> ANY|ALL|SOME ($N)`; or a row-value
//!   comparison `(a, b) <op> ($N, $M)`; an operand may be a function call holding
//!   the parameter (`lower(tag) = lower($N)`);
//! - itself a `$N IS NULL` test;
//! - inside the arm of a hand-written guard, `$N IS NULL OR <arm>`, up to the
//!   end of its parenthesised group or the next set operator or clause keyword
//!   at its own level; or
//! - the operand of `LIMIT` / `OFFSET` on an engine where `NULL` means "no
//!   limit", in which case nothing needs rewriting.
//!
//! Anything else would leave a nullable parameter whose SQL is unchanged:
//! type-correct code in which `NULL` silently matches nothing.

use std::ops::{Deref, Range};

use super::helpers::neutral_to_sql_label;
use super::optional_placement::check_optional_placement;
use super::param_annotations::resolve_targets;
use super::type_conversion::is_citext_name;
use super::types::AnalyzedParam;
use super::unwrap_neutral_containers;
use crate::SqlDialect;
use crate::dialect::is_postgresql_engine;
use crate::errors::ScytheError;
use crate::parser::{JSON_TYPED_PREFIX, parse_statement};
use crate::sql_scan::{SqlSpanKind, char_kinds};

const COMPARISON_OPERATORS: [&str; 7] = [">=", "<=", "<>", "!=", ">", "<", "="];
const PATTERN_OPERATORS: [&str; 4] = ["not ilike", "not like", "ilike", "like"];
// JSON access operators, longest first so `->>` is not read as `->`.
const JSON_OPERATORS: [&str; 4] = ["->>", "#>>", "->", "#>"];
const QUANTIFIERS: [&str; 3] = ["any", "all", "some"];
// Words that can precede `=`-style punctuation but never name an operand.
const RESERVED_OPERAND_WORDS: [&str; 8] = ["not", "and", "or", "is", "null", "where", "on", "when"];
// Keywords after which an opening parenthesis starts a row value, not a call.
const ROW_VALUE_CONTEXT_WORDS: [&str; 8] = ["where", "and", "or", "on", "when", "then", "else", "having"];
// Keywords after which `$N IS NULL OR ...` starts a disjunction of its own
// rather than the tail of a conjunction (`a AND $N IS NULL OR b` reads as
// `(a AND $N IS NULL) OR b`).
const GUARD_CONTEXT_WORDS: [&str; 4] = ["where", "on", "having", "when"];
// Symbols after which the matched text continues as a larger expression the
// rewrite cannot wrap one side of: arithmetic, concatenation and comparison
// (`a = $1 * 2`, `a = $1 = b`) and the JSON and containment operators
// (`doc #>> '{a}'`, `@>`, `?`).
const TRAILING_SYMBOLS: &str = "+-*/%|^&~<>=!#@?";
// Keywords after which the matched text continues as a larger expression:
// wrapping would give `(...) AT TIME ZONE`, `(...) COLLATE`, `(...) IS NULL`.
const TRAILING_KEYWORDS: [&str; 9] = [
    "escape",
    "at time zone",
    "collate",
    "is",
    "between",
    "in",
    "not",
    "like",
    "ilike",
];
// Symbols after which an operand is not the start of a predicate: it belongs
// to the expression before it (`a = b = $1`, `x::int = $1`) or to a list
// (`SET a = $1, b = $2`). `?`, `@` and `#` end the jsonb key-existence, jsonpath and
// path operators (`attrs ? key = $1`, `@?`, `@@`, `#-`).
const PRECEDING_BLOCKERS: &str = "+-*/%|^&~<>=!,:?@#";
// Interval fields and field ranges that follow `interval`, longest first.
const INTERVAL_FIELDS: [&str; 13] = [
    "year to month",
    "day to hour",
    "day to minute",
    "day to second",
    "hour to minute",
    "hour to second",
    "minute to second",
    "year",
    "month",
    "day",
    "hour",
    "minute",
    "second",
];
// Type names that continue in further words, and the words that may follow.
const MULTI_WORD_TYPE_TAILS: [(&str, &[&str]); 7] = [
    ("double", &["precision"]),
    ("character", &["varying"]),
    ("char", &["varying"]),
    ("bit", &["varying"]),
    ("timestamp", &["with time zone", "without time zone"]),
    ("time", &["with time zone", "without time zone"]),
    ("interval", &INTERVAL_FIELDS),
];
// Keywords that end a guard's arm at its own nesting level: a set operator
// starts another query, a clause or join keyword starts another clause. `from`
// is absent: it also follows `IS DISTINCT` inside an arm.
const ARM_TERMINATORS: [&str; 13] = [
    "union",
    "intersect",
    "except",
    "order by",
    "group by",
    "limit",
    "offset",
    "having",
    "window",
    "returning",
    "where",
    "join",
    "on",
];
// Type names that may precede a string literal (`DATE '2024-01-01'`).
const TYPED_LITERAL_TYPES: [&str; 6] = ["date", "time", "timestamp", "timestamptz", "timetz", "interval"];
// Single letters that prefix a string literal when written directly before its quote.
const LITERAL_PREFIXES: [&str; 5] = ["e", "n", "x", "b", "q"];
// Characters of context shown on each side of an occurrence in an error.
const SNIPPET_CONTEXT: usize = 20;

// Engines besides the PostgreSQL family that read `LIMIT NULL` as "no limit"
// and `OFFSET NULL` as "no offset": DuckDB, whose `LIMIT` operator
// (`PhysicalLimit::ComputeOffset`) maps a NULL limit to the maximum limit and a
// NULL offset to zero.
const NULL_LIMIT_ENGINES: [&str; 1] = ["duckdb"];

/// Whether `LIMIT $N` with a `NULL` parameter means "no limit" on a query's
/// engine.
///
/// Only engines confirmed to read it that way qualify: the PostgreSQL family
/// and DuckDB. An engine not confirmed to (MySQL, SQLite, SQL Server, Oracle,
/// Snowflake, Redshift) is treated as not reading it that way, so an
/// `@optional` limit is rejected rather than risking a silently different
/// result.
///
/// An unstated engine takes its meaning from the catalog's `dialect`: scythe
/// treats a catalog built without an engine as its flagship engine,
/// PostgreSQL.
pub(crate) fn engine_accepts_null_limit(engine: Option<&str>, dialect: SqlDialect) -> bool {
    engine.map_or(dialect == SqlDialect::PostgreSQL, |engine| {
        let engine = engine.to_lowercase();
        is_postgresql_engine(&engine) || NULL_LIMIT_ENGINES.contains(&engine.as_str())
    })
}

/// Reject `@optional` on an engine where `$N` is not a placeholder.
///
/// The rewrite finds and writes `$N` placeholders, which MySQL and MariaDB do
/// not have: their lexer reads `$1` as an identifier.
pub(crate) fn reject_unsupported_dialect(engine: Option<&str>, dialect: SqlDialect) -> Result<(), ScytheError> {
    if dialect != SqlDialect::MySQL {
        return Ok(());
    }
    Err(ScytheError::invalid_annotation(format!(
        "@optional is not supported on {}: its rewrite needs numbered $N placeholders, which this engine does not have",
        engine.unwrap_or("mysql")
    )))
}

// SQL text with every character classified as live SQL, literal or comment.
struct Scan {
    chars: Vec<char>,
    kinds: Vec<SqlSpanKind>,
}

impl Scan {
    fn new(sql: &str, dialect: SqlDialect) -> Self {
        Self {
            chars: sql.chars().collect(),
            kinds: char_kinds(sql, dialect),
        }
    }

    fn is_comment(&self, i: usize) -> bool {
        matches!(
            self.kinds.get(i),
            Some(SqlSpanKind::LineComment | SqlSpanKind::BlockComment)
        )
    }

    // The end of the string literal, quoted identifier, dollar-quoted body or
    // comment starting at `i`; `None` for live SQL.
    fn opaque_end(&self, i: usize) -> Option<usize> {
        if self.kinds.get(i) == Some(&SqlSpanKind::Code) {
            return None;
        }
        Some(
            (i + 1..self.chars.len())
                .find(|&j| self.kinds[j] == SqlSpanKind::Code)
                .unwrap_or(self.chars.len()),
        )
    }

    fn text(&self, range: Range<usize>) -> String {
        self.chars[range].iter().collect()
    }
}

impl Deref for Scan {
    type Target = [char];

    fn deref(&self) -> &[char] {
        &self.chars
    }
}

// A predicate the rewrite can wrap.
struct Match {
    end: usize,
    // The cast the matched text wrote on the placeholder (`::timestamptz`),
    // reused on the `IS NULL` side so the guard types the placeholder the
    // same way.
    placeholder_cast: Option<String>,
}

// A parsed `$N` with its trailing cast chain.
struct PlaceholderToken {
    position: i64,
    start: usize,
    end: usize,
    cast: Option<String>,
}

// How one optional parameter's placeholders are used in the SQL.
#[derive(Debug, Default)]
struct Usage {
    name: String,
    // Every occurrence of the placeholder outside literals and comments.
    total: usize,
    // Occurrences nothing guards, as a snippet of surrounding SQL.
    unhandled: Vec<String>,
    // Occurrences that are the operand of `LIMIT` or `OFFSET`, as snippets.
    limit_offset: Vec<String>,
}

impl Usage {
    // The first occurrence the rewrite leaves unguarded, as
    // `(snippet, is_limit_offset)`.
    fn first_unguarded(&self, null_limit: bool) -> Option<(&str, bool)> {
        self.unhandled
            .first()
            .map(|snippet| (snippet.as_str(), false))
            .or_else(|| {
                self.limit_offset
                    .first()
                    .filter(|_| !null_limit)
                    .map(|snippet| (snippet.as_str(), true))
            })
    }
}

/// The casts that make the server read a text argument as the `citext` type `sql_type`, or `None`
/// for any other type. A `text` argument compares case-sensitively with `citext`, and not every
/// driver can bind `citext`, so every placeholder goes through both casts.
fn citext_cast(sql_type: &str) -> Option<String> {
    let array = if sql_type.ends_with("[]") { "[]" } else { "" };
    is_citext_name(sql_type).then(|| format!("text{array}::{sql_type}"))
}

/// Cast every placeholder of a `citext` parameter in PostgreSQL `sql` that the statement did not
/// cast itself. The parameters in `optional_params` are left to [`rewrite_optional_params_pg`].
pub fn cast_citext_params(sql: &str, optional_params: &[String], params: &[AnalyzedParam]) -> String {
    let optional = resolve_targets(params, optional_params);
    params
        .iter()
        .filter(|param| !optional.contains(&param.position))
        .filter_map(|param| Some((param.position, citext_cast(param.sql_type.as_deref()?)?)))
        .fold(sql.to_string(), |sql, (position, cast)| {
            let scan = Scan::new(&sql, SqlDialect::PostgreSQL);
            cast_bare_placeholders(&scan, 0..scan.len(), position, &cast)
        })
}

/// Rewrite SQL for optional parameters.
///
/// Every predicate that tests an optional parameter becomes
/// `($N IS NULL OR <predicate>)`; see the module documentation for the shapes.
/// A predicate already inside a hand-written `$N IS NULL OR ...` arm is left
/// alone. The `IS NULL` operand carries the placeholder's own cast when the
/// predicate wrote one.
///
/// The SQL is parsed and each optional parameter's placement checked first,
/// with the check [`analyze`](super::analyze) runs, so a position where a NULL
/// argument would remove rows or change a value is an error here too, never a
/// silently wrong rewrite. MySQL and MariaDB are rejected, as in `analyze`:
/// they have no `$N` placeholders to check or rewrite.
///
/// `optional_params` names parameters exactly as `params` does; a name
/// shared by several parameters selects all of them.
pub fn rewrite_optional_params(
    sql: &str,
    dialect: SqlDialect,
    optional_params: &[String],
    params: &[AnalyzedParam],
) -> Result<String, ScytheError> {
    rewrite_checked(sql, dialect, optional_params, params, false)
}

/// PostgreSQL variant of [`rewrite_optional_params`] that types the placeholder
/// it introduces when the predicate did not: `($1::text IS NULL OR col = $1)`.
///
/// The `IS NULL` operand gives the placeholder no type context, so PostgreSQL
/// would otherwise reject the query with `could not determine data type of
/// parameter $1` (#298).
pub fn rewrite_optional_params_pg(
    sql: &str,
    optional_params: &[String],
    params: &[AnalyzedParam],
) -> Result<String, ScytheError> {
    rewrite_checked(sql, SqlDialect::PostgreSQL, optional_params, params, true)
}

fn rewrite_checked(
    sql: &str,
    dialect: SqlDialect,
    optional_params: &[String],
    params: &[AnalyzedParam],
    typed: bool,
) -> Result<String, ScytheError> {
    if !optional_params.is_empty() {
        reject_unsupported_dialect(None, dialect)?;
    }
    let positions = resolve_targets(params, optional_params);
    if positions.is_empty() {
        return Ok(sql.to_string());
    }
    check_optional_placement(&parse_statement(sql, &dialect)?, &positions, params)?;
    Ok(plan(sql, dialect, &positions, params, typed).0)
}

/// The names of the parameters at `positions`, in that order.
pub(super) fn names_at(positions: &[i64], params: &[AnalyzedParam]) -> Vec<String> {
    positions
        .iter()
        .filter_map(|position| params.iter().find(|param| param.position == *position))
        .map(|param| param.name.clone())
        .collect()
}

/// Reject an `@optional` parameter with an occurrence the rewrite would leave
/// unchanged.
///
/// `null_limit` is whether `LIMIT NULL` / `OFFSET NULL` mean "no limit" on the
/// query's engine (see [`engine_accepts_null_limit`]).
pub(crate) fn check_optional_params(
    sql: &str,
    dialect: SqlDialect,
    positions: &[i64],
    params: &[AnalyzedParam],
    null_limit: bool,
) -> Result<(), ScytheError> {
    for usage in plan(sql, dialect, positions, params, false).1 {
        let reason = match (usage.total, usage.first_unguarded(null_limit)) {
            (0, _) => "the SQL has no `$N` placeholder for it".to_string(),
            (_, Some((snippet, true))) => {
                return Err(ScytheError::invalid_annotation(format!(
                    "@optional cannot be applied to parameter '{}': `{snippet}` is a limit or offset, and NULL is not \
                     known to mean \"no limit\" on this engine (only PostgreSQL, CockroachDB and DuckDB are); pass an \
                     explicit limit instead of marking it @optional",
                    usage.name
                )));
            }
            (_, Some((snippet, false))) => format!("`{snippet}` is not a predicate it can guard"),
            (_, None) => continue,
        };
        return Err(ScytheError::invalid_annotation(format!(
            "@optional cannot be applied to parameter '{}': {reason}, so NULL would match nothing instead of \
             skipping a filter. Use `column <op> $N`, `column <op> ANY($N)`, `column ILIKE '%' || $N || '%'` or a \
             row value `(a, b) <op> ($N, ...)`, or guard it yourself with `$N IS NULL OR ...`. `@optional` rewrites \
             `$N` placeholders only, so number placeholders `$1`, `$2`, ... instead of `?`",
            usage.name
        )));
    }
    Ok(())
}

// Apply every optional parameter's rewrite in turn, returning the final SQL
// and each parameter's usage.
fn plan(
    sql: &str,
    dialect: SqlDialect,
    positions: &[i64],
    params: &[AnalyzedParam],
    typed: bool,
) -> (String, Vec<Usage>) {
    let mut result = sql.to_string();
    let mut usages = Vec::new();

    for param in positions
        .iter()
        .filter_map(|position| params.iter().find(|param| param.position == *position))
    {
        let citext = param.sql_type.as_deref().filter(|_| typed).and_then(citext_cast);
        let cast = match &citext {
            Some(cast) => Some(cast.clone()),
            None if typed => pg_cast_suffix(&param.neutral_type),
            None => None,
        };
        let scan = Scan::new(&result, dialect);
        let tokens = placeholder_occurrences(&scan, param.position);
        let guards = guard_regions(&scan, &tokens);
        let (rewritten, wrapped) = rewrite_param(&scan, param.position, &guards, cast.as_deref(), citext.as_deref());
        usages.push(usage_of(&scan, param, &tokens, &guards, &wrapped));
        result = rewritten;
    }

    (result, usages)
}

// Classify every occurrence (`tokens`) of `param`'s placeholder in `scan`;
// `guards` are the arms of hand-written guards and `wrapped` the ranges the
// rewrite wrapped.
fn usage_of(
    scan: &Scan,
    param: &AnalyzedParam,
    tokens: &[PlaceholderToken],
    guards: &[Range<usize>],
    wrapped: &[Range<usize>],
) -> Usage {
    let mut usage = Usage {
        name: param.name.clone(),
        total: tokens.len(),
        ..Usage::default()
    };
    for token in tokens {
        let covered = null_test_end(scan, token).is_some()
            || wrapped.iter().any(|range| range.contains(&token.start))
            || guards.iter().any(|range| range.contains(&token.start));
        if covered {
            continue;
        }
        let snippet = snippet_around(scan, token);
        if follows_limit_or_offset(scan, token) {
            usage.limit_offset.push(snippet);
        } else {
            usage.unhandled.push(snippet);
        }
    }
    usage
}

// The SQL around an occurrence, whitespace collapsed, for an error message.
fn snippet_around(scan: &Scan, token: &PlaceholderToken) -> String {
    let from = token.start.saturating_sub(SNIPPET_CONTEXT);
    let to = (token.end + SNIPPET_CONTEXT).min(scan.len());
    scan.text(from..to).split_whitespace().collect::<Vec<_>>().join(" ")
}

// The PostgreSQL cast suffix for an optional parameter's neutral type.
//
// Returns `None` for a neutral type with no safe spelling, in which case the
// untyped rewrite is left as-is (#298).
fn pg_cast_suffix(neutral_type: &str) -> Option<String> {
    if let Some(enum_name) = neutral_type.strip_prefix("enum::") {
        return Some(enum_name.to_string());
    }
    if let Some(composite_name) = neutral_type.strip_prefix("composite::") {
        // ~keep `ROW(NULL) IS NULL` is true, so the guard tests the text form instead.
        return Some(format!("{composite_name}::text"));
    }
    if neutral_type.starts_with(JSON_TYPED_PREFIX) {
        return Some("jsonb".to_string());
    }
    if let Some(inner) = neutral_type
        .strip_prefix("array<")
        .and_then(|rest| rest.strip_suffix('>'))
    {
        let element = unwrap_neutral_containers(inner);
        // A composite array has no cast spelling: its elements are bound as text.
        if element.starts_with("composite::") {
            return None;
        }
        let element = if element == "json_array" { "json" } else { element };
        return pg_cast_suffix(element).map(|element| format!("{element}[]"));
    }
    if let Some(element) = neutral_type
        .strip_prefix("range<")
        .and_then(|rest| rest.strip_suffix('>'))
    {
        let range = match element {
            "int32" => "int4range",
            "int64" => "int8range",
            "decimal" => "numrange",
            "date" => "daterange",
            "datetime" => "tsrange",
            "datetime_tz" => "tstzrange",
            _ => return None,
        };
        return Some(range.to_string());
    }
    match neutral_type {
        "json" => Some("jsonb".to_string()),
        "json_array" => Some("jsonb[]".to_string()),
        "bool" | "int16" | "int32" | "int64" | "float32" | "float64" | "string" | "bytes" | "uuid" | "decimal"
        | "date" | "time" | "time_tz" | "datetime" | "datetime_tz" | "interval" | "inet" => {
            Some(neutral_to_sql_label(neutral_type).to_string())
        }
        _ => None,
    }
}

// Wrap every predicate that tests `$position` and no guard already covers;
// returns the SQL and the ranges (in the input) that were wrapped.
fn rewrite_param(
    scan: &Scan,
    position: i64,
    guards: &[Range<usize>],
    typed_cast: Option<&str>,
    every_cast: Option<&str>,
) -> (String, Vec<Range<usize>>) {
    let mut out = String::with_capacity(scan.len() + 32);
    let mut wrapped = Vec::new();
    let mut i = 0;

    while i < scan.len() {
        if let Some(found) = match_predicate(scan, i, position) {
            let predicate = scan.text(i..found.end);
            if guards.iter().any(|range| range.contains(&i)) {
                out.push_str(&predicate);
            } else {
                let guard = match (&found.placeholder_cast, typed_cast) {
                    (Some(written), _) => format!("${position}{written}"),
                    (None, Some(cast)) => format!("${position}::{cast}"),
                    (None, None) => format!("${position}"),
                };
                let predicate = match every_cast {
                    Some(cast) => cast_bare_placeholders(scan, i..found.end, position, cast),
                    None => predicate,
                };
                out.push_str(&format!("({guard} IS NULL OR {predicate})"));
                wrapped.push(i..found.end);
            }
            i = found.end;
            continue;
        }
        let next = scan.opaque_end(i).unwrap_or(i + 1);
        out.extend(&scan[i..next]);
        i = next;
    }

    (out, wrapped)
}

// The text of `range` with `::cast` after each `$position` that has no cast of its own.
fn cast_bare_placeholders(scan: &Scan, range: Range<usize>, position: i64, cast: &str) -> String {
    let mut out = String::new();
    let mut copied = range.start;
    for token in placeholders_between(scan, range.clone()) {
        if token.position == position && token.cast.is_none() {
            out.push_str(&scan.text(copied..token.end));
            out.push_str("::");
            out.push_str(cast);
            copied = token.end;
        }
    }
    out.push_str(&scan.text(copied..range.end));
    out
}

// Try every predicate shape at `i`.
fn match_predicate(scan: &Scan, i: usize, position: i64) -> Option<Match> {
    if !at_predicate_boundary(scan, i) {
        return None;
    }
    let found = match_row_value(scan, i, position)
        .or_else(|| match_quantified(scan, i, position))
        .or_else(|| match_operand_op_operand(scan, i, position))
        .or_else(|| match_placeholder_op_operand(scan, i, position))?;
    (!continues_expression(scan, found.end) && !followed_by_quote(scan, found.end)).then_some(found)
}

// Whether a string literal opens right after `end`: the match stopped inside a
// literal form it does not parse (`'a' 'b'` continuation, an unlisted type
// prefix), and wrapping it would split the literal from its prefix.
fn followed_by_quote(scan: &Scan, end: usize) -> bool {
    scan.get(skip_whitespace(scan, end)) == Some(&'\'')
}

// A predicate starts at a token boundary that no other operator governs: not
// mid-identifier, not after a cast, and not as an operand of an arithmetic or
// comparison operator or of a list.
fn at_predicate_boundary(scan: &Scan, i: usize) -> bool {
    if i > 0 {
        let previous = scan[i - 1];
        if is_ident_char(previous) || matches!(previous, ':' | '$' | '"' | '`') {
            return false;
        }
    }
    let k = skip_whitespace_back(scan, i);
    k == 0 || !PRECEDING_BLOCKERS.contains(scan[k - 1])
}

// Whether the text after a predicate extends it into a larger expression the
// rewrite cannot wrap (`a = $1 + 1`, `a = $1 AT TIME ZONE 'UTC'`,
// `name LIKE $1 ESCAPE '\'`).
fn continues_expression(scan: &Scan, end: usize) -> bool {
    let next = skip_whitespace(scan, end);
    scan.get(next).is_some_and(|symbol| TRAILING_SYMBOLS.contains(*symbol))
        || TRAILING_KEYWORDS
            .iter()
            .any(|keyword| match_keyword(scan, next, keyword).is_some())
}

// `operand <op> operand-or-concatenation`, where the right side holds `$N`.
fn match_operand_op_operand(scan: &Scan, i: usize, position: i64) -> Option<Match> {
    let after_operand = parse_column_operand(scan, i)?;
    let after_operator = parse_operator(scan, skip_whitespace(scan, after_operand), true)?;
    let (right, end) = parse_concatenation(scan, skip_whitespace(scan, after_operator))?;
    let tested = placeholders_between(scan, i..after_operand)
        .into_iter()
        .chain(right)
        .find(|token| token.position == position)?;
    Some(Match {
        end,
        placeholder_cast: tested.cast,
    })
}

// `$N <op> operand`
fn match_placeholder_op_operand(scan: &Scan, i: usize, position: i64) -> Option<Match> {
    let token = parse_placeholder(scan, i).filter(|token| token.position == position)?;
    let after_operator = parse_operator(scan, skip_whitespace(scan, token.end), true)?;
    let end = parse_column_operand(scan, skip_whitespace(scan, after_operator))?;
    Some(Match {
        end,
        placeholder_cast: token.cast,
    })
}

// `operand <op> ANY|ALL|SOME ($N)`
fn match_quantified(scan: &Scan, i: usize, position: i64) -> Option<Match> {
    let after_operand = parse_column_operand(scan, i)?;
    let after_operator = parse_operator(scan, skip_whitespace(scan, after_operand), true)?;
    let mut j = skip_whitespace(scan, after_operator);
    j = QUANTIFIERS.iter().find_map(|word| match_keyword(scan, j, word))?;
    j = skip_whitespace(scan, j);
    if scan.get(j) != Some(&'(') {
        return None;
    }
    let token = parse_placeholder(scan, skip_whitespace(scan, j + 1))?;
    let close = skip_whitespace(scan, token.end);
    if token.position != position || scan.get(close) != Some(&')') {
        return None;
    }
    Some(Match {
        end: close + 1,
        placeholder_cast: token.cast,
    })
}

// `(a, b) <op> ($N, $M)` in either orientation.
fn match_row_value(scan: &Scan, i: usize, position: i64) -> Option<Match> {
    if scan.get(i) != Some(&'(') || opens_call(scan, i) {
        return None;
    }
    let (left, after_left) = parse_tuple(scan, i)?;
    let after_operator = parse_operator(scan, skip_whitespace(scan, after_left), false)?;
    let (right, end) = parse_tuple(scan, skip_whitespace(scan, after_operator))?;
    if left.len() != right.len() {
        return None;
    }
    let tested = left
        .iter()
        .chain(&right)
        .flatten()
        .find(|token| token.position == position)?;
    Some(Match {
        end,
        placeholder_cast: tested.cast.clone(),
    })
}

// Whether the `(` at `i` opens a function call or `IN (...)` list rather than a
// row value: it directly follows a word that is not a clause keyword.
fn opens_call(scan: &Scan, i: usize) -> bool {
    let k = skip_whitespace_back(scan, i);
    if k == 0 || !is_ident_char(scan[k - 1]) {
        return k > 0 && matches!(scan[k - 1], ')' | ']');
    }
    let word = word_ending_at(scan, k);
    !ROW_VALUE_CONTEXT_WORDS
        .iter()
        .any(|keyword| word.eq_ignore_ascii_case(keyword))
}

// Parse `( item, item, ... )`; each item lists the placeholders it holds.
fn parse_tuple(scan: &Scan, start: usize) -> Option<(Vec<Vec<PlaceholderToken>>, usize)> {
    if scan.get(start) != Some(&'(') {
        return None;
    }
    let mut items = Vec::new();
    let mut j = start + 1;
    loop {
        let (item, end) = parse_item(scan, skip_whitespace(scan, j))?;
        items.push(item);
        j = skip_whitespace(scan, end);
        match scan.get(j) {
            Some(',') => j += 1,
            Some(')') => return Some((items, j + 1)),
            _ => return None,
        }
    }
}

// Parse a `||` chain of items, returning the placeholders in it. A single
// item is the degenerate chain.
fn parse_concatenation(scan: &Scan, start: usize) -> Option<(Vec<PlaceholderToken>, usize)> {
    let mut tokens = Vec::new();
    let mut j = start;
    loop {
        let (item, end) = parse_item(scan, j)?;
        tokens.extend(item);
        let next = skip_whitespace(scan, end);
        if scan.get(next) == Some(&'|') && scan.get(next + 1) == Some(&'|') {
            j = skip_whitespace(scan, next + 2);
        } else {
            return Some((tokens, end));
        }
    }
}

// One operand: a placeholder, a string literal or a column-like operand, with
// the placeholders it holds (those in the arguments of a call too) and the
// index after it.
fn parse_item(scan: &Scan, start: usize) -> Option<(Vec<PlaceholderToken>, usize)> {
    if let Some(token) = parse_placeholder(scan, start) {
        let end = token.end;
        return Some((vec![token], end));
    }
    let end = parse_literal(scan, start).or_else(|| parse_column_operand(scan, start))?;
    Some((placeholders_between(scan, start..end), end))
}

// A string literal with an optional cast chain.
fn parse_literal(scan: &Scan, start: usize) -> Option<usize> {
    (scan.get(start) == Some(&'\'')).then(|| skip_casts(scan, scan.opaque_end(start).unwrap_or(scan.len())))
}

// A typed or prefixed string literal and its cast chain: `DATE '...'`,
// `TIMESTAMP [WITH[OUT] TIME ZONE] '...'`, `INTERVAL '...' [field]`, and the
// `E`, `N`, `X`, `B`, `Q` and `U&` prefixes written directly before the quote.
// It is one operand, never a name followed by a stray literal.
fn parse_typed_literal(scan: &Scan, start: usize) -> Option<usize> {
    let mut j = start;
    while scan.get(j).is_some_and(|c| c.is_alphanumeric() || *c == '_') {
        j += 1;
    }
    if j == start {
        return None;
    }
    let word = scan.text(start..j).to_ascii_lowercase();
    let quote = if scan.get(j) == Some(&'\'') && LITERAL_PREFIXES.contains(&word.as_str()) {
        j
    } else if word == "u" && scan.get(j) == Some(&'&') && scan.get(j + 1) == Some(&'\'') {
        j + 1
    } else if TYPED_LITERAL_TYPES.contains(&word.as_str()) {
        let after_tail = end_of_type_tail(scan, &word, j).unwrap_or(j);
        let quote = skip_whitespace(scan, after_tail);
        (scan.get(quote) == Some(&'\'')).then_some(quote)?
    } else {
        return None;
    };
    let after_literal = scan.opaque_end(quote)?;
    let after_field = if word == "interval" {
        let field = skip_whitespace(scan, after_literal);
        INTERVAL_FIELDS
            .iter()
            .find_map(|field_name| match_keyword(scan, field, field_name))
            .unwrap_or(after_literal)
    } else {
        after_literal
    };
    Some(skip_casts(scan, after_field))
}

// Parse a comparison operator at `j`; `allow_patterns` adds `[NOT] LIKE|ILIKE`.
fn parse_operator(scan: &Scan, j: usize, allow_patterns: bool) -> Option<usize> {
    let symbolic = COMPARISON_OPERATORS.iter().find_map(|operator| {
        let end = match_symbol(scan, j, operator)?;
        // `=>` is a named-argument arrow, not a comparison.
        (!(*operator == "=" && scan.get(end) == Some(&'>'))).then_some(end)
    });
    if symbolic.is_some() || !allow_patterns {
        return symbolic;
    }
    PATTERN_OPERATORS.iter().find_map(|word| match_keyword(scan, j, word))
}

// A column-like operand: a name or a parenthesised expression, then any JSON
// accessors.
fn parse_column_operand(scan: &Scan, start: usize) -> Option<usize> {
    let end = if let Some(end) = parse_typed_literal(scan, start) {
        end
    } else if scan.get(start) == Some(&'(') {
        parse_parenthesised_operand(scan, start)?
    } else {
        parse_name_operand(scan, start)?
    };
    Some(skip_json_accessors(scan, end))
}

// A parenthesised expression and its cast chain (`(doc ->> 'k')::int`). It is
// an operand only when it is a single expression without placeholders: a comma
// makes it a row value, and a placeholder inside it belongs to a predicate of
// its own (`a = (SELECT ... WHERE b = $1)`), which the rewrite must wrap alone.
fn parse_parenthesised_operand(scan: &Scan, start: usize) -> Option<usize> {
    if opens_call(scan, start) {
        return None;
    }
    let end = end_of_parentheses(scan, start)?;
    if has_top_level_comma(scan, start + 1..end - 1) || !placeholders_between(scan, start..end).is_empty() {
        return None;
    }
    Some(skip_casts(scan, end))
}

// Whether a comma sits in `range` outside any nested parentheses, literal or
// comment.
fn has_top_level_comma(scan: &Scan, range: Range<usize>) -> bool {
    let mut depth = 0usize;
    let mut j = range.start;
    while j < range.end {
        if let Some(end) = scan.opaque_end(j) {
            j = end;
            continue;
        }
        match scan[j] {
            '(' => depth += 1,
            ')' => depth = depth.saturating_sub(1),
            ',' if depth == 0 => return true,
            _ => {}
        }
        j += 1;
    }
    false
}

// The JSON access operators and their keys after an operand
// (`-> 'a' ->> 'b'`, `#>> '{a,b}'`, `-> 0`); `end` when none follows.
fn skip_json_accessors(scan: &Scan, mut end: usize) -> usize {
    loop {
        let operator = skip_whitespace(scan, end);
        let Some(after_operator) = parse_json_operator(scan, operator) else {
            return end;
        };
        let key = skip_whitespace(scan, after_operator);
        let Some(after_key) = parse_json_key(scan, key) else {
            return end;
        };
        end = after_key;
    }
}

fn parse_json_operator(scan: &Scan, j: usize) -> Option<usize> {
    JSON_OPERATORS
        .iter()
        .find_map(|operator| match_symbol(scan, j, operator))
}

// The index after `symbol` when it is written at `j`.
fn match_symbol(scan: &Scan, j: usize, symbol: &str) -> Option<usize> {
    symbol
        .chars()
        .enumerate()
        .all(|(k, c)| scan.get(j + k) == Some(&c))
        .then(|| j + symbol.len())
}

// A JSON key: a string literal, an integer index or a name-like operand.
fn parse_json_key(scan: &Scan, start: usize) -> Option<usize> {
    if let Some(end) = parse_literal(scan, start) {
        return Some(end);
    }
    let digits_start = if scan.get(start) == Some(&'-') {
        start + 1
    } else {
        start
    };
    let mut j = digits_start;
    while scan.get(j).is_some_and(char::is_ascii_digit) {
        j += 1;
    }
    if j > digits_start {
        return Some(j);
    }
    parse_name_operand(scan, start)
}

// A (qualified, possibly quoted) name, an optional call and an optional cast
// chain. A reserved word is not an operand.
//
// A name part is an identifier, `"quoted"`, `` `quoted` `` or `[quoted]`; a
// bracket opens a name only where a name starts (`[t].[c]`), never after one
// (`arr[1]`).
fn parse_name_operand(scan: &Scan, start: usize) -> Option<usize> {
    let mut j = start;
    while j < scan.len() {
        if matches!(scan[j], '"' | '`') || (scan[j] == '[' && (j == start || scan[j - 1] == '.')) {
            j = end_of_delimited_identifier(scan, j)?;
        } else if is_ident_char(scan[j]) {
            j += 1;
        } else {
            break;
        }
    }
    if j == start || scan[start] == '.' {
        return None;
    }
    let name = scan.text(start..j);
    if RESERVED_OPERAND_WORDS
        .iter()
        .any(|word| name.eq_ignore_ascii_case(word))
    {
        return None;
    }
    if scan.get(j) == Some(&'(') {
        j = end_of_parentheses(scan, j)?;
    }
    Some(skip_casts(scan, j))
}

// Parse `$N` and the cast chain after it.
fn parse_placeholder(scan: &Scan, start: usize) -> Option<PlaceholderToken> {
    if scan.get(start) != Some(&'$') {
        return None;
    }
    let mut j = start + 1;
    while scan.get(j).is_some_and(char::is_ascii_digit) {
        j += 1;
    }
    if j == start + 1 {
        return None;
    }
    let position: i64 = scan.text(start + 1..j).parse().ok()?;
    let end = skip_casts(scan, j);
    let cast = (end > j).then(|| normalize_cast(&scan.text(j..end)));
    Some(PlaceholderToken {
        position,
        start,
        end,
        cast,
    })
}

// A cast chain as written, without the whitespace around its `::`
// (`$1 :: date` guards as `$1::date`).
fn normalize_cast(written: &str) -> String {
    written.split("::").map(str::trim_start).collect::<Vec<_>>().join("::")
}

// Skip any number of `::type` casts starting at `j`, with optional whitespace
// around each `::`.
fn skip_casts(scan: &Scan, mut j: usize) -> usize {
    loop {
        let colons = skip_whitespace(scan, j);
        if scan.get(colons) != Some(&':') || scan.get(colons + 1) != Some(&':') {
            return j;
        }
        match end_of_type_name(scan, skip_whitespace(scan, colons + 2)) {
            Some(end) => j = end,
            None => return j,
        }
    }
}

// End of a type name: `ident [(args)] [multi-word tail] [(args)] [[]...]`.
//
// The identifier may be dotted or quoted. The tail is what follows a head word
// in a multi-word type name (`double precision`, `character varying`,
// `timestamp with time zone`, `interval day to second`); the arguments may
// come before it (`timestamp(3) with time zone`) or after it
// (`character varying(10)`, `interval day to second(3)`).
fn end_of_type_name(scan: &Scan, start: usize) -> Option<usize> {
    let mut j = start;
    if scan.get(j) == Some(&'"') {
        j = end_of_delimited_identifier(scan, j)?;
    }
    while scan.get(j).is_some_and(|c| is_ident_char(*c)) {
        j += 1;
    }
    if j == start {
        return None;
    }
    let head = scan.text(start..j);
    j = end_of_type_arguments(scan, j)?;
    if let Some(end) = end_of_type_tail(scan, &head, j) {
        j = end_of_type_arguments(scan, end)?;
    }
    while scan.get(j) == Some(&'[') && scan.get(j + 1) == Some(&']') {
        j += 2;
    }
    Some(j)
}

// The index after the `(args)` that directly follows `j`, or `j` without them.
fn end_of_type_arguments(scan: &Scan, j: usize) -> Option<usize> {
    if scan.get(j) == Some(&'(') {
        end_of_parentheses(scan, j)
    } else {
        Some(j)
    }
}

// The index after the multi-word tail of the type named `head` (`precision`
// for `double`), when the text after `j` spells one.
fn end_of_type_tail(scan: &Scan, head: &str, j: usize) -> Option<usize> {
    let (_, tails) = MULTI_WORD_TYPE_TAILS
        .iter()
        .find(|(type_head, _)| head.eq_ignore_ascii_case(type_head))?;
    let after = skip_whitespace(scan, j);
    if after == j {
        return None;
    }
    tails.iter().find_map(|tail| match_keyword(scan, after, tail))
}

// Where the `$N IS NULL` test on `token` ends, when it is one.
//
// `$N IS NOT NULL` is not a guard, and the placement check rejects it.
fn null_test_end(scan: &Scan, token: &PlaceholderToken) -> Option<usize> {
    let after_is = match_keyword(scan, skip_whitespace(scan, token.end), "is")?;
    match_keyword(scan, skip_whitespace(scan, after_is), "null")
}

// The arms of every hand-written `$N IS NULL OR <arm>` guard: from after the
// `OR` to the end of the enclosing parenthesised group.
//
// Only an `IS NULL` test that opens its own disjunction (after `(` or a
// clause keyword) guards its arm.
fn guard_regions(scan: &Scan, tokens: &[PlaceholderToken]) -> Vec<Range<usize>> {
    tokens
        .iter()
        .filter(|token| opens_disjunction(scan, token.start))
        .filter_map(|token| {
            let test_end = null_test_end(scan, token)?;
            let arm_start = match_keyword(scan, skip_whitespace(scan, test_end), "or")?;
            Some(arm_start..end_of_group(scan, arm_start))
        })
        .collect()
}

// Whether the text at `start` begins a disjunction: it follows `(`, a clause
// keyword, or nothing.
fn opens_disjunction(scan: &Scan, start: usize) -> bool {
    let k = skip_whitespace_back(scan, start);
    if k == 0 {
        return true;
    }
    if scan[k - 1] == '(' {
        return true;
    }
    is_ident_char(scan[k - 1]) && {
        let word = word_ending_at(scan, k);
        GUARD_CONTEXT_WORDS
            .iter()
            .any(|keyword| word.eq_ignore_ascii_case(keyword))
    }
}

// The end of the guard arm starting at `start`: the `)` closing the group that
// holds it, a set operator or clause keyword at its own nesting level, or the
// end of the SQL.
fn end_of_group(scan: &Scan, start: usize) -> usize {
    let mut depth = 0usize;
    let mut j = start;
    while j < scan.len() {
        if let Some(end) = scan.opaque_end(j) {
            j = end;
            continue;
        }
        match scan[j] {
            '(' => depth += 1,
            ')' if depth == 0 => return j,
            ')' => depth -= 1,
            _ if depth == 0 && starts_arm_terminator(scan, j) => return j,
            _ => {}
        }
        j += 1;
    }
    scan.len()
}

// Whether a set operator or clause keyword starts at `j`.
fn starts_arm_terminator(scan: &Scan, j: usize) -> bool {
    let starts_word = scan[j].is_alphabetic() && (j == 0 || !is_ident_char(scan[j - 1]));
    starts_word
        && ARM_TERMINATORS
            .iter()
            .any(|keyword| match_keyword(scan, j, keyword).is_some())
}

// Whether `token` is the operand of `LIMIT` or `OFFSET`.
fn follows_limit_or_offset(scan: &Scan, token: &PlaceholderToken) -> bool {
    let k = skip_whitespace_back(scan, token.start);
    k > 0 && {
        let word = word_ending_at(scan, k);
        word.eq_ignore_ascii_case("limit") || word.eq_ignore_ascii_case("offset")
    }
}

// Every `$position` outside string literals, quoted identifiers and comments.
fn placeholder_occurrences(scan: &Scan, position: i64) -> Vec<PlaceholderToken> {
    placeholders_between(scan, 0..scan.len())
        .into_iter()
        .filter(|token| token.position == position)
        .collect()
}

/// Every placeholder in `range` outside string literals, quoted identifiers and
/// comments.
fn placeholders_between(scan: &Scan, range: Range<usize>) -> Vec<PlaceholderToken> {
    let mut found = Vec::new();
    let mut i = range.start;
    while i < range.end {
        if let Some(end) = scan.opaque_end(i) {
            i = end;
        } else if let Some(token) = parse_placeholder(scan, i) {
            i = token.end;
            found.push(token);
        } else {
            i += 1;
        }
    }
    found
}

// Index just past the closing delimiter of the `"..."`, `` `...` `` or
// `[...]` identifier starting at `start`; a doubled closing delimiter is an
// escape.
fn end_of_delimited_identifier(scan: &Scan, start: usize) -> Option<usize> {
    let close = match scan[start] {
        '[' => ']',
        quote => quote,
    };
    let mut j = start + 1;
    while j < scan.len() {
        if scan[j] == close {
            if scan.get(j + 1) == Some(&close) {
                j += 2;
                continue;
            }
            return Some(j + 1);
        }
        j += 1;
    }
    None
}

// Index just past the `)` matching the `(` at `start`.
fn end_of_parentheses(scan: &Scan, start: usize) -> Option<usize> {
    let mut depth = 0usize;
    let mut j = start;
    while j < scan.len() {
        if let Some(end) = scan.opaque_end(j) {
            j = end;
            continue;
        }
        match scan[j] {
            '(' => depth += 1,
            ')' => {
                depth -= 1;
                if depth == 0 {
                    return Some(j + 1);
                }
            }
            _ => {}
        }
        j += 1;
    }
    None
}

// Match the keyword or multi-word phrase `phrase` (lowercase, single spaces)
// at `j`, case-insensitively and ending on a word boundary.
fn match_keyword(scan: &Scan, mut j: usize, phrase: &str) -> Option<usize> {
    for (index, word) in phrase.split(' ').enumerate() {
        if index > 0 {
            let after = skip_whitespace(scan, j);
            if after == j {
                return None;
            }
            j = after;
        }
        for expected in word.chars() {
            if !scan.get(j).is_some_and(|c| c.eq_ignore_ascii_case(&expected)) {
                return None;
            }
            j += 1;
        }
    }
    (!scan.get(j).is_some_and(|c| is_ident_char(*c))).then_some(j)
}

// The identifier ending just before index `end`.
fn word_ending_at(scan: &Scan, end: usize) -> String {
    let mut start = end;
    while start > 0 && is_ident_char(scan[start - 1]) {
        start -= 1;
    }
    scan.text(start..end)
}

// The first index at or after `j` that is neither whitespace nor a comment.
fn skip_whitespace(scan: &Scan, mut j: usize) -> usize {
    while j < scan.len() && (scan[j].is_whitespace() || scan.is_comment(j)) {
        j += 1;
    }
    j
}

// The index just after the last character before `k` that is neither
// whitespace nor a comment.
fn skip_whitespace_back(scan: &Scan, mut k: usize) -> usize {
    while k > 0 && (scan[k - 1].is_whitespace() || scan.is_comment(k - 1)) {
        k -= 1;
    }
    k
}

fn is_ident_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_' || c == '.'
}

#[cfg(test)]
mod tests {
    use super::*;

    const PG: SqlDialect = SqlDialect::PostgreSQL;

    fn param(name: &str, position: i64, neutral_type: &str) -> AnalyzedParam {
        AnalyzedParam {
            name: name.to_string(),
            neutral_type: neutral_type.to_string(),
            nullable: true,
            position,
            source_relation: None,
            sql_type: None,
        }
    }

    /// The text rewrite alone, on SQL fragments the placement check would not parse.
    fn rewrite_text(sql: &str, dialect: SqlDialect, names: &[String], params: &[AnalyzedParam], typed: bool) -> String {
        plan(sql, dialect, &resolve_targets(params, names), params, typed).0
    }

    fn rewrite_for(dialect: SqlDialect, sql: &str, name: &str, neutral_type: &str) -> String {
        rewrite_text(
            sql,
            dialect,
            &[name.to_string()],
            &[param(name, 1, neutral_type)],
            false,
        )
    }

    #[test]
    fn rewrite_optional_params_rejects_mysql() {
        let params = [param("status", 1, "string")];
        let error = rewrite_optional_params(
            "SELECT id FROM users WHERE NOT (status = $1)",
            SqlDialect::MySQL,
            &["status".to_string()],
            &params,
        )
        .expect_err("MySQL has no $N placeholders");
        assert_eq!(error.code, crate::errors::ErrorCode::InvalidAnnotation);
    }

    fn rewrite(sql: &str, name: &str, neutral_type: &str) -> String {
        rewrite_for(PG, sql, name, neutral_type)
    }

    fn rewrite_pg(sql: &str, name: &str, neutral_type: &str) -> String {
        rewrite_text(sql, PG, &[name.to_string()], &[param(name, 1, neutral_type)], true)
    }

    fn check_for(dialect: SqlDialect, sql: &str, name: &str, null_limit: bool) -> Result<(), ScytheError> {
        check_optional_params(sql, dialect, &[1], &[param(name, 1, "int32")], null_limit)
    }

    fn check(sql: &str, name: &str, null_limit: bool) -> Result<(), ScytheError> {
        check_for(PG, sql, name, null_limit)
    }

    fn check_error(sql: &str) -> String {
        check(sql, "p", true).expect_err(sql).to_string()
    }

    #[test]
    fn rewrites_every_comparison_operator_in_both_orientations() {
        for operator in [
            "=",
            "<>",
            "!=",
            "<",
            "<=",
            ">",
            ">=",
            "LIKE",
            "ilike",
            "NOT LIKE",
            "NOT ILIKE",
        ] {
            assert_eq!(
                rewrite(&format!("SELECT 1 FROM t WHERE c {operator} $1"), "p", "string"),
                format!("SELECT 1 FROM t WHERE ($1 IS NULL OR c {operator} $1)"),
                "column {operator} placeholder"
            );
            assert_eq!(
                rewrite(&format!("SELECT 1 FROM t WHERE $1 {operator} c"), "p", "string"),
                format!("SELECT 1 FROM t WHERE ($1 IS NULL OR $1 {operator} c)"),
                "placeholder {operator} column"
            );
        }
    }

    /// #312: the cast written on the placeholder stays inside the predicate
    /// and is reused by the guard, instead of landing on the whole boolean.
    #[test]
    fn keeps_a_written_cast_inside_the_predicate() {
        let expected = "SELECT id FROM users WHERE ($1::timestamptz IS NULL OR created_at > $1::timestamptz)";
        let sql = "SELECT id FROM users WHERE created_at > $1::timestamptz";
        assert_eq!(rewrite(sql, "since", "datetime_tz"), expected);
        assert_eq!(rewrite_pg(sql, "since", "datetime_tz"), expected);
    }

    #[test]
    fn keeps_multi_word_and_array_casts_inside_the_predicate() {
        assert_eq!(
            rewrite("WHERE c = $1::double precision", "p", "float64"),
            "WHERE ($1::double precision IS NULL OR c = $1::double precision)"
        );
        assert_eq!(
            rewrite("WHERE c = $1::numeric(10, 2)", "p", "decimal"),
            "WHERE ($1::numeric(10, 2) IS NULL OR c = $1::numeric(10, 2))"
        );
        assert_eq!(
            rewrite("WHERE c = ANY($1::int[])", "p", "array<int32>"),
            "WHERE ($1::int[] IS NULL OR c = ANY($1::int[]))"
        );
    }

    #[test]
    fn accepts_whitespace_around_a_cast_operator() {
        assert_eq!(
            rewrite("WHERE created_at > $1 ::timestamptz", "since", "datetime_tz"),
            "WHERE ($1::timestamptz IS NULL OR created_at > $1 ::timestamptz)"
        );
        assert_eq!(
            rewrite("WHERE created_at > $1 :: timestamptz", "since", "datetime_tz"),
            "WHERE ($1::timestamptz IS NULL OR created_at > $1 :: timestamptz)"
        );
        assert!(check("WHERE created_at > $1 ::timestamptz", "since", true).is_ok());
    }

    /// A cast on the operand is part of the operand, never a boundary the
    /// predicate is split at.
    #[test]
    fn wraps_a_spaced_cast_on_the_operand_whole() {
        assert_eq!(
            rewrite("WHERE created_at :: date = $1", "day", "date"),
            "WHERE ($1 IS NULL OR created_at :: date = $1)"
        );
        assert_eq!(
            rewrite("WHERE created_at::date = $1", "day", "date"),
            "WHERE ($1 IS NULL OR created_at::date = $1)"
        );
    }

    /// Only `$N IS NULL OR <arm>` is a guard, and only for its own arm.
    #[test]
    fn leaves_a_hand_written_guard_alone() {
        for sql in [
            "SELECT id FROM users WHERE ($1::timestamptz IS NULL OR created_at > $1::timestamptz)",
            "SELECT id FROM users WHERE $1 IS NULL OR created_at > $1",
            "SELECT id FROM users WHERE x = 1 AND ($1 IS NULL OR created_at > $1 AND id > 0)",
        ] {
            assert_eq!(rewrite(sql, "since", "datetime_tz"), sql);
            assert_eq!(rewrite_pg(sql, "since", "datetime_tz"), sql);
            assert!(check(sql, "since", true).is_ok(), "{sql}");
        }
    }

    #[test]
    fn wraps_a_predicate_outside_the_guard_arm() {
        assert_eq!(
            rewrite("WHERE ($1 IS NULL OR a = $1) AND b = $1", "p", "int32"),
            "WHERE ($1 IS NULL OR a = $1) AND ($1 IS NULL OR b = $1)"
        );
        assert_eq!(
            rewrite("WHERE x = 1 AND $1 IS NULL OR a = $1", "p", "int32"),
            "WHERE x = 1 AND $1 IS NULL OR ($1 IS NULL OR a = $1)",
            "a guard after AND is not a disjunction of its own"
        );
    }

    #[test]
    fn is_not_null_and_a_trailing_null_test_do_not_guard() {
        assert_eq!(
            rewrite(
                "SELECT id FROM users WHERE $1 IS NOT NULL AND created_at > $1",
                "p",
                "int32"
            ),
            "SELECT id FROM users WHERE $1 IS NOT NULL AND ($1 IS NULL OR created_at > $1)"
        );
        assert_eq!(
            rewrite("SELECT id FROM users WHERE created_at > $1 OR $1 IS NULL", "p", "int32"),
            "SELECT id FROM users WHERE ($1 IS NULL OR created_at > $1) OR $1 IS NULL"
        );
    }

    #[test]
    fn rejects_an_occurrence_nothing_covers() {
        let error = check_error("WHERE a > $1 AND b BETWEEN $1 AND now()");
        assert!(error.contains("INVALID_ANNOTATION"), "{error}");
        assert!(error.contains("`> $1 AND b BETWEEN $1 AND now()`"), "{error}");
        assert!(
            check("WHERE a > $1 AND b = $1", "p", true).is_ok(),
            "every occurrence is a predicate"
        );
    }

    /// #319: `col = ANY($1::int[])` gets the guard the issue asks for.
    #[test]
    fn rewrites_quantified_comparisons() {
        assert_eq!(
            rewrite("SELECT id FROM users WHERE id = ANY($1::int[])", "ids", "array<int32>"),
            "SELECT id FROM users WHERE ($1::int[] IS NULL OR id = ANY($1::int[]))"
        );
        assert_eq!(
            rewrite_pg("SELECT id FROM users WHERE id = ANY($1)", "ids", "array<int32>"),
            "SELECT id FROM users WHERE ($1::integer[] IS NULL OR id = ANY($1))"
        );
        assert_eq!(
            rewrite("SELECT id FROM t WHERE c <> ALL ( $1 )", "ids", "array<int32>"),
            "SELECT id FROM t WHERE ($1 IS NULL OR c <> ALL ( $1 ))"
        );
        assert_eq!(
            rewrite("SELECT id FROM t WHERE $1 = ANY(tags)", "tag", "string"),
            "SELECT id FROM t WHERE ($1 IS NULL OR $1 = ANY(tags))"
        );
    }

    #[test]
    fn types_an_array_with_nullable_elements_by_its_element() {
        assert_eq!(
            rewrite_pg("WHERE id = ANY($1)", "ids", "array<nullable<int32>>"),
            "WHERE ($1::integer[] IS NULL OR id = ANY($1))"
        );
    }

    /// #319: a row-value comparison is guarded on each optional placeholder it holds.
    #[test]
    fn rewrites_row_value_comparisons() {
        assert_eq!(
            rewrite(
                "SELECT id FROM t WHERE (created_at, id) < ($1::timestamptz, $2)",
                "cursor",
                "datetime_tz"
            ),
            "SELECT id FROM t WHERE ($1::timestamptz IS NULL OR (created_at, id) < ($1::timestamptz, $2))"
        );
        let both = rewrite_text(
            "SELECT id FROM t WHERE (a, b) > ($1, $2)",
            PG,
            &["x".to_string(), "y".to_string()],
            &[param("x", 1, "int32"), param("y", 2, "int32")],
            false,
        );
        assert_eq!(
            both,
            "SELECT id FROM t WHERE ($1 IS NULL OR ($2 IS NULL OR (a, b) > ($1, $2)))"
        );
    }

    /// #298: PostgreSQL types the placeholder the guard introduces.
    #[test]
    fn pg_guard_is_typed_by_the_neutral_type_when_it_has_a_safe_spelling() {
        for (neutral_type, expected) in [
            ("string", "SELECT 1 WHERE ($1::text IS NULL OR c = $1)"),
            (
                "enum::user_status",
                "SELECT 1 WHERE ($1::user_status IS NULL OR c = $1)",
            ),
            (
                "composite::address",
                "SELECT 1 WHERE ($1::address::text IS NULL OR c = $1)",
            ),
            ("array<int32>", "SELECT 1 WHERE ($1::integer[] IS NULL OR c = $1)"),
            (
                "array<enum::user_status>",
                "SELECT 1 WHERE ($1::user_status[] IS NULL OR c = $1)",
            ),
            (
                "array<nullable<enum::user_status>>",
                "SELECT 1 WHERE ($1::user_status[] IS NULL OR c = $1)",
            ),
            ("array<json>", "SELECT 1 WHERE ($1::jsonb[] IS NULL OR c = $1)"),
            ("array<json_array>", "SELECT 1 WHERE ($1::jsonb[] IS NULL OR c = $1)"),
            (
                "array<json_typed<Payload>>",
                "SELECT 1 WHERE ($1::jsonb[] IS NULL OR c = $1)",
            ),
            ("array<composite::address>", "SELECT 1 WHERE ($1 IS NULL OR c = $1)"),
            ("array<unknown>", "SELECT 1 WHERE ($1 IS NULL OR c = $1)"),
            ("json", "SELECT 1 WHERE ($1::jsonb IS NULL OR c = $1)"),
            ("json_typed<Payload>", "SELECT 1 WHERE ($1::jsonb IS NULL OR c = $1)"),
            ("unknown", "SELECT 1 WHERE ($1 IS NULL OR c = $1)"),
        ] {
            assert_eq!(
                rewrite_pg("SELECT 1 WHERE c = $1", "p", neutral_type),
                expected,
                "{neutral_type}"
            );
        }
    }

    #[test]
    fn rewrites_every_occurrence_of_the_parameter() {
        assert_eq!(
            rewrite("WHERE a = $1 AND b = $1", "p", "int32"),
            "WHERE ($1 IS NULL OR a = $1) AND ($1 IS NULL OR b = $1)"
        );
    }

    #[test]
    fn rewrites_qualified_quoted_and_function_operands() {
        assert_eq!(
            rewrite("WHERE u.status = $1", "status", "string"),
            "WHERE ($1 IS NULL OR u.status = $1)"
        );
        assert_eq!(
            rewrite("WHERE \"Status\" = $1", "status", "string"),
            "WHERE ($1 IS NULL OR \"Status\" = $1)"
        );
        assert_eq!(
            rewrite("WHERE lower(email) = $1", "email", "string"),
            "WHERE ($1 IS NULL OR lower(email) = $1)"
        );
    }

    #[test]
    fn rewrites_a_pattern_over_a_concatenation_whole() {
        assert_eq!(
            rewrite("WHERE name ILIKE '%' || $1 || '%'", "q", "string"),
            "WHERE ($1 IS NULL OR name ILIKE '%' || $1 || '%')"
        );
        assert_eq!(
            rewrite_pg("WHERE name LIKE $1 || '%' AND id > 0", "q", "string"),
            "WHERE ($1::text IS NULL OR name LIKE $1 || '%') AND id > 0"
        );
        assert!(check("WHERE name ILIKE '%' || $1 || '%'", "q", true).is_ok());
    }

    #[test]
    fn rejects_an_occurrence_outside_a_predicate_with_a_hint() {
        let error = check_error("SELECT concat('%', $1, '%') FROM t");
        assert!(error.contains("not a predicate it can guard"), "{error}");
        assert!(error.contains("`column ILIKE '%' || $N || '%'`"), "{error}");
    }

    /// #397: a JSON access chain is an operand like a column, in either orientation.
    #[test]
    fn wraps_a_predicate_whose_operand_is_a_json_access_chain() {
        for (sql, expected) in [
            (
                "WHERE part -> 'result' ->> 'contentType' = $1",
                "WHERE ($1 IS NULL OR part -> 'result' ->> 'contentType' = $1)",
            ),
            (
                "WHERE part->'result'->>'contentType'=$1",
                "WHERE ($1 IS NULL OR part->'result'->>'contentType'=$1)",
            ),
            (
                "WHERE doc #>> '{a,b}' = $1",
                "WHERE ($1 IS NULL OR doc #>> '{a,b}' = $1)",
            ),
            (
                "WHERE t.doc #> '{a}' ->> 'b' <> $1 AND id > 0",
                "WHERE ($1 IS NULL OR t.doc #> '{a}' ->> 'b' <> $1) AND id > 0",
            ),
            (
                "WHERE doc -> 0 ->> 'k' = $1",
                "WHERE ($1 IS NULL OR doc -> 0 ->> 'k' = $1)",
            ),
            (
                "WHERE doc ->> key_col ILIKE $1",
                "WHERE ($1 IS NULL OR doc ->> key_col ILIKE $1)",
            ),
            ("WHERE $1 = doc ->> 'k'", "WHERE ($1 IS NULL OR $1 = doc ->> 'k')"),
            (
                "WHERE lower(doc ->> 'k') = $1",
                "WHERE ($1 IS NULL OR lower(doc ->> 'k') = $1)",
            ),
            (
                "WHERE doc ->> 'k' = $1::text",
                "WHERE ($1::text IS NULL OR doc ->> 'k' = $1::text)",
            ),
        ] {
            assert_eq!(rewrite(sql, "p", "string"), expected, "{sql}");
            assert!(check(sql, "p", true).is_ok(), "{sql}");
        }
    }

    /// Key forms after a JSON operator: negative index, quoted names, calls,
    /// literals holding operator text and placeholders, and comments.
    #[test]
    fn wraps_a_json_access_chain_with_every_supported_key_form() {
        for (sql, expected) in [
            ("WHERE doc -> -1 = $1", "WHERE ($1 IS NULL OR doc -> -1 = $1)"),
            ("WHERE doc->-1=$1", "WHERE ($1 IS NULL OR doc->-1=$1)"),
            (
                "WHERE \"Doc\" -> \"k\" = $1",
                "WHERE ($1 IS NULL OR \"Doc\" -> \"k\" = $1)",
            ),
            (
                "WHERE doc ->> lower(k) = $1",
                "WHERE ($1 IS NULL OR doc ->> lower(k) = $1)",
            ),
            (
                "WHERE doc ->> coalesce(k, 'x') = $1",
                "WHERE ($1 IS NULL OR doc ->> coalesce(k, 'x') = $1)",
            ),
            ("WHERE doc ->> 'a=$1' = $1", "WHERE ($1 IS NULL OR doc ->> 'a=$1' = $1)"),
            (
                "WHERE doc ->> 'a ->> b' = $1",
                "WHERE ($1 IS NULL OR doc ->> 'a ->> b' = $1)",
            ),
            (
                "WHERE doc /* c */ ->> 'k' = $1",
                "WHERE ($1 IS NULL OR doc /* c */ ->> 'k' = $1)",
            ),
            (
                "WHERE doc ->> -- c\n 'k' = $1",
                "WHERE ($1 IS NULL OR doc ->> -- c\n 'k' = $1)",
            ),
            (
                "WHERE NOT NOT doc ->> 'k' = $1",
                "WHERE NOT NOT ($1 IS NULL OR doc ->> 'k' = $1)",
            ),
        ] {
            assert_eq!(rewrite(sql, "p", "string"), expected, "{sql}");
            assert!(check(sql, "p", true).is_ok(), "{sql}");
        }
    }

    /// A key the chain parser does not read leaves the parameter unwrapped, so
    /// the check rejects it.
    #[test]
    fn a_json_key_the_chain_cannot_read_is_not_wrapped() {
        for sql in [
            "WHERE doc ->> E'k' = $1",
            "WHERE doc -> $1 = name",
            "WHERE doc ->> $1::text = name",
        ] {
            assert_eq!(rewrite(sql, "p", "string"), sql, "{sql}");
            let error = check_error(sql);
            assert!(error.contains("not a predicate it can guard"), "{sql}: {error}");
        }
    }

    /// A parenthesised expression is an operand, with its casts and accessors;
    /// a row value, a call and a subquery holding the placeholder are not.
    #[test]
    fn wraps_a_predicate_whose_operand_is_parenthesised() {
        for (sql, expected) in [
            (
                "WHERE (doc ->> 'k')::int = $1",
                "WHERE ($1 IS NULL OR (doc ->> 'k')::int = $1)",
            ),
            ("WHERE (doc ->> 'k') = $1", "WHERE ($1 IS NULL OR (doc ->> 'k') = $1)"),
            (
                "WHERE $1 = (doc ->> 'k')::int",
                "WHERE ($1 IS NULL OR $1 = (doc ->> 'k')::int)",
            ),
            (
                "WHERE ((doc ->> 'k')::int) = $1",
                "WHERE ($1 IS NULL OR ((doc ->> 'k')::int) = $1)",
            ),
            (
                "WHERE (doc -> 'a') ->> 'b' = $1",
                "WHERE ($1 IS NULL OR (doc -> 'a') ->> 'b' = $1)",
            ),
            (
                "WHERE x IN (1, 2) AND (doc ->> 'k') = $1",
                "WHERE x IN (1, 2) AND ($1 IS NULL OR (doc ->> 'k') = $1)",
            ),
            (
                "WHERE (a, b) = (c, d) AND e = $1",
                "WHERE (a, b) = (c, d) AND ($1 IS NULL OR e = $1)",
            ),
            ("WHERE (a, b) = ($1, 2)", "WHERE ($1 IS NULL OR (a, b) = ($1, 2))"),
            (
                "WHERE a = (SELECT x FROM t WHERE y = $1)",
                "WHERE a = (SELECT x FROM t WHERE ($1 IS NULL OR y = $1))",
            ),
        ] {
            assert_eq!(rewrite(sql, "p", "int32"), expected, "{sql}");
            assert!(check(sql, "p", true).is_ok(), "{sql}");
        }
    }

    #[test]
    fn a_parenthesised_operand_inside_a_larger_expression_is_not_wrapped() {
        let sql = "WHERE (doc ->> 'k')::int = $1 + 1";
        assert_eq!(rewrite(sql, "p", "int32"), sql);
        assert!(check_error(sql).contains("not a predicate it can guard"));
    }

    #[test]
    fn a_json_access_chain_inside_a_larger_expression_is_not_wrapped() {
        for sql in [
            "WHERE doc ->> 'k' = $1 -> 'x'",
            "WHERE doc ->> 'k' = $1 + 1",
            "WHERE doc ->> 'k' = $1 #>> '{b}'",
            "WHERE doc ->> 'k' = $1 #> '{a}'",
            "WHERE $1 = doc #>> '{a}' @> x",
            "WHERE doc ->> 'k' = $1 ? 'x'",
        ] {
            assert_eq!(rewrite(sql, "p", "string"), sql, "{sql}");
            let error = check_error(sql);
            assert!(error.contains("not a predicate it can guard"), "{sql}: {error}");
        }
    }

    /// A call holding the placeholder is part of the operand: the predicate is
    /// wrapped whole, and the cast written inside the call types the guard.
    #[test]
    fn wraps_a_predicate_whose_operand_calls_a_function_on_the_placeholder() {
        for (sql, expected) in [
            (
                "WHERE lower(tag) = lower($1)",
                "WHERE ($1 IS NULL OR lower(tag) = lower($1))",
            ),
            (
                "WHERE lower($1) = lower(tag)",
                "WHERE ($1 IS NULL OR lower($1) = lower(tag))",
            ),
            (
                "WHERE ts >= date_trunc('day', $1::timestamptz) AND id > 0",
                "WHERE ($1::timestamptz IS NULL OR ts >= date_trunc('day', $1::timestamptz)) AND id > 0",
            ),
            (
                "WHERE name ILIKE concat('%', $1, '%')",
                "WHERE ($1 IS NULL OR name ILIKE concat('%', $1, '%'))",
            ),
            (
                "WHERE (a, b) < (lower($1), 2)",
                "WHERE ($1 IS NULL OR (a, b) < (lower($1), 2))",
            ),
        ] {
            assert_eq!(rewrite(sql, "p", "string"), expected, "{sql}");
            assert!(check(sql, "p", true).is_ok(), "{sql}");
        }
    }

    /// The rewrite does not judge the clause or negation around a predicate: the
    /// placement gate does.
    #[test]
    fn wraps_a_predicate_wherever_it_is_found() {
        for (sql, expected) in [
            ("WHERE NOT NOT a = $1", "WHERE NOT NOT ($1 IS NULL OR a = $1)"),
            ("WHERE NOT (NOT (a = $1))", "WHERE NOT (NOT (($1 IS NULL OR a = $1)))"),
        ] {
            assert_eq!(rewrite(sql, "p", "int32"), expected, "{sql}");
        }
    }

    #[test]
    fn does_not_match_a_longer_placeholder_or_a_literal() {
        let sql = "WHERE status = $10 AND note = '$1 = x'";
        assert_eq!(rewrite(sql, "p", "string"), sql);
    }

    #[test]
    fn does_not_wrap_half_of_a_larger_expression() {
        for sql in [
            "WHERE a + b = $1",
            "WHERE a = $1 + 1",
            "WHERE name LIKE $1 ESCAPE '\\'",
            "WHERE a = b = $1",
            "WHERE a = $1 <> b",
            "WHERE ts = $1 AT TIME ZONE 'UTC'",
            "WHERE name = $1 COLLATE \"C\"",
            "WHERE flag = $1 IS TRUE",
            "WHERE a = $1 BETWEEN b AND c",
            "WHERE a = $1 IN (b)",
        ] {
            assert_eq!(rewrite(sql, "p", "string"), sql, "{sql}");
            let error = check_error(sql);
            assert!(error.contains("not a predicate it can guard"), "{sql}: {error}");
        }
    }

    #[test]
    fn wraps_a_predicate_in_every_filter_clause() {
        for (sql, expected) in [
            (
                "SELECT 1 FROM a JOIN b ON b.id = $1",
                "SELECT 1 FROM a JOIN b ON ($1 IS NULL OR b.id = $1)",
            ),
            (
                "SELECT c FROM t GROUP BY c HAVING count(*) > $1",
                "SELECT c FROM t GROUP BY c HAVING ($1 IS NULL OR count(*) > $1)",
            ),
            (
                "SELECT id FROM t WHERE x = 1 AND (y = 2 OR (b = $1)) ORDER BY id",
                "SELECT id FROM t WHERE x = 1 AND (y = 2 OR (($1 IS NULL OR b = $1))) ORDER BY id",
            ),
            (
                "SELECT id FROM t WHERE id IN (SELECT t_id FROM u WHERE u.k = $1)",
                "SELECT id FROM t WHERE id IN (SELECT t_id FROM u WHERE ($1 IS NULL OR u.k = $1))",
            ),
            (
                "SELECT id FROM t WHERE a = 1 AND b = $1 ORDER BY id",
                "SELECT id FROM t WHERE a = 1 AND ($1 IS NULL OR b = $1) ORDER BY id",
            ),
            (
                "SELECT id FROM t WHERE NOT a = 1 AND b = $1",
                "SELECT id FROM t WHERE NOT a = 1 AND ($1 IS NULL OR b = $1)",
            ),
            (
                "SELECT id FROM t WHERE a IS DISTINCT FROM c AND b = $1",
                "SELECT id FROM t WHERE a IS DISTINCT FROM c AND ($1 IS NULL OR b = $1)",
            ),
            (
                "SELECT id FROM t WHERE a IS NOT DISTINCT FROM c AND b = $1",
                "SELECT id FROM t WHERE a IS NOT DISTINCT FROM c AND ($1 IS NULL OR b = $1)",
            ),
            (
                "SELECT id FROM t WHERE CASE WHEN x THEN 1 ELSE 0 END = 1 AND b = $1",
                "SELECT id FROM t WHERE CASE WHEN x THEN 1 ELSE 0 END = 1 AND ($1 IS NULL OR b = $1)",
            ),
            (
                "SELECT id FROM t WHERE CASE WHEN CASE WHEN x THEN true ELSE false END THEN a ELSE false END AND b = $1",
                "SELECT id FROM t WHERE CASE WHEN CASE WHEN x THEN true ELSE false END THEN a ELSE false END AND \
                 ($1 IS NULL OR b = $1)",
            ),
        ] {
            assert_eq!(rewrite(sql, "p", "int32"), expected, "{sql}");
            assert!(check(sql, "p", true).is_ok(), "{sql}");
        }
    }

    /// The rewrite wraps a predicate inside a subquery like any other; whether
    /// that subquery may hold an optional parameter is decided on the statement
    /// by `optional_placement`.
    #[test]
    fn a_predicate_inside_a_subquery_is_wrapped_in_place() {
        for (sql, expected) in [
            (
                "SELECT id FROM posts p WHERE EXISTS (SELECT 1 FROM post_tags t WHERE t.post_id = p.id AND t.tag = $1)",
                "SELECT id FROM posts p WHERE EXISTS (SELECT 1 FROM post_tags t WHERE t.post_id = p.id AND \
                 ($1 IS NULL OR t.tag = $1))",
            ),
            (
                "SELECT id FROM posts p WHERE id = ANY (SELECT post_id FROM post_tags t WHERE t.tag = $1)",
                "SELECT id FROM posts p WHERE id = ANY (SELECT post_id FROM post_tags t WHERE ($1 IS NULL OR t.tag = $1))",
            ),
            (
                "SELECT id FROM posts p WHERE NOT p.archived AND EXISTS (SELECT 1 FROM post_tags t WHERE t.tag = $1)",
                "SELECT id FROM posts p WHERE NOT p.archived AND EXISTS (SELECT 1 FROM post_tags t WHERE ($1 IS NULL OR \
                 t.tag = $1))",
            ),
            (
                "SELECT id FROM posts p WHERE NOT EXISTS (SELECT 1 FROM post_tags t WHERE t.tag = 'x') AND p.id = $1",
                "SELECT id FROM posts p WHERE NOT EXISTS (SELECT 1 FROM post_tags t WHERE t.tag = 'x') AND \
                 ($1 IS NULL OR p.id = $1)",
            ),
            (
                "SELECT id FROM posts p WHERE NOT EXISTS (SELECT 1 FROM post_tags t WHERE t.tag = 'NOT EXISTS') \
                 AND p.id = $1 -- NOT EXISTS (",
                "SELECT id FROM posts p WHERE NOT EXISTS (SELECT 1 FROM post_tags t WHERE t.tag = 'NOT EXISTS') \
                 AND ($1 IS NULL OR p.id = $1) -- NOT EXISTS (",
            ),
        ] {
            assert_eq!(rewrite(sql, "p", "int32"), expected, "{sql}");
            assert!(check(sql, "p", true).is_ok(), "{sql}");
        }
    }

    #[test]
    fn rewrites_a_cast_spelled_with_several_words_whole() {
        for cast in [
            "timestamp with time zone",
            "timestamp without time zone",
            "timestamp(3) with time zone",
            "timestamp(3) without time zone",
            "TIMESTAMP(3)",
            "time with time zone",
            "time(3) without time zone",
            "time(3)",
            "double precision",
            "character varying",
            "character varying(10)",
            "character varying(10)[]",
            "char varying(4)",
            "bit varying(8)",
            "interval",
            "interval day to second",
            "interval day to second(3)",
            "interval year to month",
            "interval second",
            "interval(3)",
            "numeric(10, 2)",
            "timestamp(3) with time zone[]",
            "public.my_type",
            "\"MyType\"",
        ] {
            let sql = format!("WHERE c = $1::{cast}");
            let expected = format!("WHERE ($1::{cast} IS NULL OR c = $1::{cast})");
            assert_eq!(rewrite(&sql, "p", "string"), expected, "{cast}");
            let followed = format!("{sql} AND d = 1");
            assert_eq!(
                rewrite(&followed, "p", "string"),
                format!("{expected} AND d = 1"),
                "{cast} then AND"
            );
        }
    }

    #[test]
    fn a_cast_word_that_is_not_a_type_tail_stays_outside_the_cast() {
        assert_eq!(
            rewrite("WHERE c = $1::timestamp AT TIME ZONE 'UTC'", "p", "datetime"),
            "WHERE c = $1::timestamp AT TIME ZONE 'UTC'"
        );
        assert_eq!(
            rewrite("WHERE c = $1::interval AND d = 1", "p", "interval"),
            "WHERE ($1::interval IS NULL OR c = $1::interval) AND d = 1"
        );
    }

    #[test]
    fn a_guard_arm_in_a_join_condition_ends_at_the_next_clause_or_join() {
        assert_eq!(
            rewrite(
                "SELECT a.id FROM a JOIN b ON $1 IS NULL OR b.x = $1 WHERE a.y = $1",
                "p",
                "int32"
            ),
            "SELECT a.id FROM a JOIN b ON $1 IS NULL OR b.x = $1 WHERE ($1 IS NULL OR a.y = $1)"
        );
        assert_eq!(
            rewrite(
                "SELECT a.id FROM a JOIN b ON $1 IS NULL OR b.x = $1 LEFT JOIN c ON c.y = $1",
                "p",
                "int32"
            ),
            "SELECT a.id FROM a JOIN b ON $1 IS NULL OR b.x = $1 LEFT JOIN c ON ($1 IS NULL OR c.y = $1)"
        );
    }

    /// A guard arm ends at a set operator or clause keyword of its own query.
    #[test]
    fn a_guard_arm_stops_at_a_set_operator_or_clause_keyword() {
        assert_eq!(
            rewrite(
                "SELECT id FROM a WHERE $1 IS NULL OR x = 1 UNION SELECT id FROM b WHERE y = $1",
                "p",
                "int32"
            ),
            "SELECT id FROM a WHERE $1 IS NULL OR x = 1 UNION SELECT id FROM b WHERE ($1 IS NULL OR y = $1)"
        );
        for terminator in [
            "UNION",
            "UNION ALL",
            "INTERSECT",
            "EXCEPT",
            "ORDER BY",
            "GROUP BY",
            "LIMIT",
            "OFFSET",
            "HAVING",
            "WINDOW",
            "RETURNING",
            "WHERE",
            "JOIN",
            "LEFT JOIN",
        ] {
            let sql = format!("SELECT id FROM a WHERE $1 IS NULL OR x = 1 {terminator} SELECT $1::int");
            let error = check_error(&sql);
            assert!(error.contains("not a predicate it can guard"), "{terminator}: {error}");
        }
        let nested = "SELECT id FROM a WHERE $1 IS NULL OR x IN (SELECT y FROM b ORDER BY y LIMIT 1) AND z = $1";
        assert_eq!(
            rewrite(nested, "p", "int32"),
            nested,
            "a nested clause does not end the arm"
        );
    }

    #[test]
    fn row_values_and_calls_are_told_apart() {
        assert_eq!(
            rewrite("WHERE lower(a, b) = ($1, 2)", "p", "int32"),
            "WHERE lower(a, b) = ($1, 2)"
        );
    }

    #[test]
    fn a_non_optional_parameter_is_untouched() {
        let sql = "WHERE a = $1 AND b = $2";
        assert_eq!(
            rewrite_optional_params(sql, PG, &[], &[param("a", 1, "int32")]).unwrap(),
            sql
        );
    }

    #[test]
    fn accepts_a_covered_parameter() {
        for sql in [
            "WHERE a = $1",
            "WHERE id = ANY($1)",
            "WHERE (a, b) > ($1, 1)",
            "WHERE $1 IS NULL OR a = $1",
        ] {
            assert!(check(sql, "p", false).is_ok(), "{sql}");
        }
    }

    /// #319: a placement the rewrite cannot reach is rejected, not typed nullable.
    #[test]
    fn rejects_a_parameter_the_rewrite_would_leave_unchanged() {
        for sql in [
            "SELECT id FROM t WHERE a BETWEEN $1 AND 5",
            "SELECT id FROM t WHERE a IN ($1, 2)",
            "SELECT id FROM t WHERE a @> $1",
            "SELECT $1::int AS v",
            "WHERE $1 IS NOT NULL",
        ] {
            let error = check_error(sql);
            assert!(error.contains("INVALID_ANNOTATION"), "{sql}: {error}");
            assert!(
                error.contains("@optional cannot be applied to parameter 'p'"),
                "{sql}: {error}"
            );
        }
    }

    #[test]
    fn limit_and_offset_depend_on_the_engine() {
        for sql in [
            "SELECT id FROM t LIMIT $1",
            "SELECT id FROM t OFFSET $1",
            "SELECT id FROM t limit $1::int",
        ] {
            assert!(check(sql, "n", true).is_ok(), "{sql}");
            let error = check(sql, "n", false).expect_err(sql).to_string();
            assert!(
                error.contains("NULL is not known to mean \"no limit\""),
                "{sql}: {error}"
            );
        }
    }

    #[test]
    fn limit_with_null_is_left_unchanged_for_postgres() {
        let sql = "SELECT id FROM t LIMIT $1";
        assert_eq!(rewrite_pg(sql, "n", "int64"), sql);
    }

    #[test]
    fn engines_that_read_a_null_limit_as_unbounded() {
        assert!(engine_accepts_null_limit(None, SqlDialect::PostgreSQL));
        assert!(engine_accepts_null_limit(Some("postgresql"), SqlDialect::PostgreSQL));
        assert!(engine_accepts_null_limit(Some("cockroachdb"), SqlDialect::PostgreSQL));
        assert!(engine_accepts_null_limit(Some("duckdb"), SqlDialect::PostgreSQL));
        for engine in ["DuckDB", "PostgreSQL", "CockroachDB"] {
            assert!(
                engine_accepts_null_limit(Some(engine), SqlDialect::PostgreSQL),
                "{engine}"
            );
        }
        for engine in ["mysql", "sqlite", "mssql", "oracle", "snowflake", "redshift"] {
            assert!(
                !engine_accepts_null_limit(Some(engine), SqlDialect::from_str(engine).unwrap_or_default()),
                "{engine}"
            );
        }
    }

    #[test]
    fn an_unstated_engine_follows_the_dialect() {
        for dialect in [
            SqlDialect::MySQL,
            SqlDialect::SQLite,
            SqlDialect::MsSql,
            SqlDialect::Oracle,
            SqlDialect::Snowflake,
        ] {
            assert!(!engine_accepts_null_limit(None, dialect), "{dialect:?}");
        }
    }

    #[test]
    fn question_mark_placeholders_are_rejected_with_a_numbering_hint() {
        let error = check_error("SELECT id FROM t WHERE a = ?");
        assert!(error.contains("no `$N` placeholder for it"), "{error}");
        assert!(
            error.contains("number placeholders `$1`, `$2`, ... instead of `?`"),
            "{error}"
        );
    }

    #[test]
    fn comments_are_not_scanned_for_a_guard() {
        let sql = "SELECT id FROM t -- $1 IS NULL\nWHERE a = $1";
        assert_eq!(
            rewrite(sql, "p", "int32"),
            "SELECT id FROM t -- $1 IS NULL\nWHERE ($1 IS NULL OR a = $1)"
        );
    }

    #[test]
    fn a_comment_after_a_predicate_does_not_continue_it() {
        assert_eq!(
            rewrite("WHERE a = $1 -- trailing\nAND b = 2", "p", "int32"),
            "WHERE ($1 IS NULL OR a = $1) -- trailing\nAND b = 2"
        );
    }

    #[test]
    fn dollar_quoted_bodies_are_not_scanned() {
        assert_eq!(
            rewrite("SELECT $tag$ a = $1 $tag$ AS body FROM t WHERE a = $1", "p", "int32"),
            "SELECT $tag$ a = $1 $tag$ AS body FROM t WHERE ($1 IS NULL OR a = $1)"
        );
    }

    #[test]
    fn mysql_backtick_operands_and_hash_comments() {
        let sql = "SELECT id FROM users WHERE `status` = $1 AND `u`.`created at` > $1 # a = $1";
        assert_eq!(
            rewrite_for(SqlDialect::MySQL, sql, "p", "string"),
            "SELECT id FROM users WHERE ($1 IS NULL OR `status` = $1) AND ($1 IS NULL OR `u`.`created at` > $1) \
             # a = $1"
        );
        assert!(check_for(SqlDialect::MySQL, sql, "p", false).is_ok());
    }

    #[test]
    fn a_mysql_hash_comment_is_not_rewritten() {
        let sql = "SELECT id FROM users WHERE a = $1 # AND b = $1\n AND c = $1";
        assert_eq!(
            rewrite_for(SqlDialect::MySQL, sql, "p", "int32"),
            "SELECT id FROM users WHERE ($1 IS NULL OR a = $1) # AND b = $1\n AND ($1 IS NULL OR c = $1)"
        );
        assert!(check_for(SqlDialect::MySQL, sql, "p", false).is_ok());
    }

    #[test]
    fn a_backslash_escaped_quote_does_not_end_a_mysql_literal() {
        let sql = "SELECT id FROM users WHERE note = 'it\\'s $1 = x' AND a = $1";
        assert_eq!(
            rewrite_for(SqlDialect::MySQL, sql, "p", "int32"),
            "SELECT id FROM users WHERE note = 'it\\'s $1 = x' AND ($1 IS NULL OR a = $1)"
        );
    }

    #[test]
    fn a_backslash_escaped_quote_does_not_end_a_postgres_escape_string() {
        let sql = "SELECT id FROM users WHERE note = E'it\\'s $1 = x' AND a = $1";
        assert_eq!(
            rewrite(sql, "p", "int32"),
            "SELECT id FROM users WHERE note = E'it\\'s $1 = x' AND ($1 IS NULL OR a = $1)"
        );
        assert!(check(sql, "p", false).is_ok());
    }

    #[test]
    fn mssql_bracket_operands() {
        assert_eq!(
            rewrite_for(
                SqlDialect::MsSql,
                "SELECT id FROM users WHERE [users].[created at] > $1",
                "p",
                "datetime"
            ),
            "SELECT id FROM users WHERE ($1 IS NULL OR [users].[created at] > $1)"
        );
        assert!(check_for(SqlDialect::MsSql, "WHERE [a] = $1", "p", false).is_ok());
    }

    #[test]
    fn a_bracket_after_a_name_is_a_subscript_not_an_identifier() {
        let sql = "WHERE tags[1] = $1";
        assert_eq!(rewrite(sql, "p", "string"), sql);
        assert!(check(sql, "p", true).is_err());
    }

    #[test]
    fn a_predicate_after_a_jsonb_operator_is_not_rewritten_inside_the_operator() {
        for sql in [
            "WHERE attrs ? key_col = $1",
            "WHERE attrs @? path_col = $1",
            "WHERE doc @@ query_col = $1",
            "WHERE attrs #- path_col = $1",
        ] {
            assert_eq!(rewrite(sql, "p", "string"), sql, "{sql}");
        }
    }

    #[test]
    fn wraps_a_typed_or_prefixed_literal_operand_whole() {
        for literal in [
            "DATE '2024-01-01'",
            "date\n'2024-01-01'",
            "TIMESTAMP '2024-01-01 00:00:00'",
            "TIMESTAMP WITH TIME ZONE '2024-01-01 00:00:00+00'",
            "timestamp without time zone '2024-01-01 00:00:00'",
            "TIME '10:00'",
            "INTERVAL '1 day'",
            "INTERVAL '1' DAY",
            "INTERVAL '1-2' YEAR TO MONTH",
            "E'a\\nb'",
            "N'text'",
            "X'1F'",
            "B'101'",
            "U&'d\\0061ta'",
            "DATE '2024-01-01'::timestamp",
        ] {
            let after = format!("WHERE $1::date = {literal} AND z = 1");
            assert_eq!(
                rewrite(&after, "p", "string"),
                format!("WHERE ($1::date IS NULL OR $1::date = {literal}) AND z = 1"),
                "{literal}"
            );
            let before = format!("WHERE {literal} = $1");
            assert_eq!(
                rewrite(&before, "p", "string"),
                format!("WHERE ($1 IS NULL OR {literal} = $1)"),
                "{literal} on the left"
            );
        }
        assert_eq!(
            rewrite("WHERE date_trunc('day', $1) = DATE '2024-01-01'", "p", "string"),
            "WHERE ($1 IS NULL OR date_trunc('day', $1) = DATE '2024-01-01')"
        );
    }

    #[test]
    fn leaves_a_predicate_unwrapped_when_a_string_literal_follows_the_match() {
        for sql in ["WHERE c = $1 'continued'", "WHERE c = $1\n'continued'"] {
            assert_eq!(rewrite(sql, "p", "string"), sql);
            assert!(check(sql, "p", true).is_err(), "{sql}");
        }
    }

    #[test]
    fn a_column_named_like_a_type_is_still_a_name() {
        assert_eq!(
            rewrite("WHERE date = $1 AND time = interval", "p", "string"),
            "WHERE ($1 IS NULL OR date = $1) AND time = interval"
        );
    }

    #[test]
    fn rewrites_each_selected_duplicate_by_position() {
        let sql = "WHERE a.id = $1 OR b.id = $2";
        let renamed = [param("id_1", 1, "int32"), param("id_2", 2, "int32")];
        let positions = vec![1, 2];
        assert_eq!(names_at(&positions, &renamed), ["id_1", "id_2"]);
        assert_eq!(
            rewrite_text(sql, PG, &names_at(&positions, &renamed), &renamed, false),
            "WHERE ($1 IS NULL OR a.id = $1) OR ($2 IS NULL OR b.id = $2)"
        );
        assert_eq!(
            rewrite_text(sql, PG, &["id_1".to_string()], &renamed, false),
            "WHERE ($1 IS NULL OR a.id = $1) OR b.id = $2"
        );
    }

    #[test]
    fn checks_every_selected_duplicate() {
        let params = [param("id", 1, "int32"), param("id", 2, "int32")];
        assert!(check_optional_params("WHERE a.id = $1 OR b.id = $2", PG, &[1, 2], &params, true).is_ok());
        let error = check_optional_params("WHERE a.id = $1 OR b.id BETWEEN $2 AND 5", PG, &[1, 2], &params, true)
            .expect_err("the second parameter is not rewritable")
            .to_string();
        assert!(error.contains("parameter 'id'"), "{error}");
        assert!(error.contains("$2 AND 5"), "{error}");
    }
}
