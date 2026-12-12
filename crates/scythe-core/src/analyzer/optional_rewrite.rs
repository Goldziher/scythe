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
//! Every occurrence of an optional parameter must be accounted for. An
//! occurrence is
//!
//! - inside a predicate the rewrite wraps: a comparison `operand <op> $N` or
//!   `$N <op> operand`, with `<op>` one of `=`, `<>`, `!=`, `<`, `<=`, `>`,
//!   `>=`, `[NOT] LIKE`, `[NOT] ILIKE`; the right side may be a `||`
//!   concatenation containing the parameter (`name ILIKE '%' || $N || '%'`);
//!   a quantified comparison `operand <op> ANY|ALL|SOME ($N)`; or a row-value
//!   comparison `(a, b) <op> ($N, $M)`; the predicate must sit in a filter clause
//!   (`WHERE`, `ON`, `HAVING`, or a `WHEN` condition inside one) and not under a
//!   `NOT`, an `IS [NOT] TRUE`-style test, a subquery under `NOT EXISTS`,
//!   `NOT IN` or `<op> ALL`, or a subquery used as a single value (`x = (SELECT
//!   ...)`, a select-list item), where the rewrite would change a value, invert
//!   the filter for NULL or let the subquery return several rows;
//! - itself a `$N IS [NOT] NULL` test;
//! - inside the arm of a hand-written guard, `$N IS NULL OR <arm>`, up to the
//!   end of its parenthesised group or the next set operator or clause keyword
//!   at its own level (`IS NOT NULL` guards nothing); or
//! - the operand of `LIMIT` / `OFFSET` on an engine where `NULL` means "no
//!   limit", in which case nothing needs rewriting.
//!
//! Anything else would leave a nullable parameter whose SQL is unchanged:
//! type-correct code in which `NULL` silently matches nothing.

use std::ops::{Deref, Range};

use super::helpers::neutral_to_sql_label;
use super::param_annotations::resolve_targets;
use super::types::AnalyzedParam;
use super::unwrap_neutral_containers;
use crate::SqlDialect;
use crate::dialect::is_postgresql_engine;
use crate::errors::ScytheError;
use crate::sql_scan::{SqlSpanKind, char_kinds};

const COMPARISON_OPERATORS: [&str; 7] = [">=", "<=", "<>", "!=", ">", "<", "="];
const PATTERN_OPERATORS: [&str; 4] = ["not ilike", "not like", "ilike", "like"];
const QUANTIFIERS: [&str; 3] = ["any", "all", "some"];
/// Words that can precede `=`-style punctuation but never name an operand.
const RESERVED_OPERAND_WORDS: [&str; 8] = ["not", "and", "or", "is", "null", "where", "on", "when"];
/// Keywords after which an opening parenthesis starts a row value, not a call.
const ROW_VALUE_CONTEXT_WORDS: [&str; 8] = ["where", "and", "or", "on", "when", "then", "else", "having"];
/// Keywords after which `$N IS NULL OR ...` starts a disjunction of its own
/// rather than the tail of a conjunction (`a AND $N IS NULL OR b` reads as
/// `(a AND $N IS NULL) OR b`).
const GUARD_CONTEXT_WORDS: [&str; 4] = ["where", "on", "having", "when"];
/// Symbols after which the matched text continues as a larger expression the
/// rewrite cannot wrap one side of: arithmetic, concatenation and comparison
/// (`a = $1 * 2`, `a = $1 = b`).
const TRAILING_SYMBOLS: &str = "+-*/%|^&~<>=!";
/// Keywords after which the matched text continues as a larger expression:
/// wrapping would give `(...) AT TIME ZONE`, `(...) COLLATE`, `(...) IS NULL`.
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
/// Symbols after which an operand is not the start of a predicate: it belongs
/// to the expression before it (`a = b = $1`, `x::int = $1`) or to a list
/// (`SET a = $1, b = $2`).
const PRECEDING_BLOCKERS: &str = "+-*/%|^&~<>=!,:";
/// Words after which an operand is not the start of a predicate: `NOT a = $1`
/// would invert the guard, and `SET a = $1` is an assignment, not a filter.
const BLOCKING_WORDS: [&str; 2] = ["not", "set"];
/// Interval fields and field ranges that follow `interval`, longest first.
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
/// Type names that continue in further words, and the words that may follow.
const MULTI_WORD_TYPE_TAILS: [(&str, &[&str]); 7] = [
    ("double", &["precision"]),
    ("character", &["varying"]),
    ("char", &["varying"]),
    ("bit", &["varying"]),
    ("timestamp", &["with time zone", "without time zone"]),
    ("time", &["with time zone", "without time zone"]),
    ("interval", &INTERVAL_FIELDS),
];
/// Clause keywords whose expression is a filter condition: a predicate after
/// one is a row filter the rewrite can skip.
const FILTER_CLAUSE_WORDS: [&str; 3] = ["where", "on", "having"];
/// Keywords after which an expression is a value or a list, not a condition:
/// wrapping a predicate there changes the value, not the rows kept.
const VALUE_CLAUSE_WORDS: [&str; 12] = [
    "select",
    "from",
    "by",
    "limit",
    "offset",
    "set",
    "values",
    "returning",
    "window",
    "using",
    "then",
    "else",
];
/// Words that end the reach of a `NOT`, besides the clause keywords: it governs
/// the predicate after it only up to one of these.
const EXPRESSION_BOUNDARY_WORDS: [&str; 4] = ["and", "or", "when", "case"];
/// Words after which a parenthesised subquery is a single value.
const VALUE_INTRODUCING_WORDS: [&str; 6] = ["select", "distinct", "then", "else", "when", "by"];
/// Keywords that end a guard's arm at its own nesting level: a set operator
/// starts another query, a clause keyword starts another clause.
const ARM_TERMINATORS: [&str; 10] = [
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
];
/// Characters of context shown on each side of an occurrence in an error.
const SNIPPET_CONTEXT: usize = 20;

/// Engines besides the PostgreSQL family that read `LIMIT NULL` as "no limit"
/// and `OFFSET NULL` as "no offset": DuckDB, whose `LIMIT` operator
/// (`PhysicalLimit::ComputeOffset`) maps a NULL limit to the maximum limit and a
/// NULL offset to zero.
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

/// SQL text with every character classified as live SQL, literal or comment.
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

    /// Whether the character at `i` is inside a string literal, quoted
    /// identifier, dollar-quoted body or comment.
    fn is_opaque(&self, i: usize) -> bool {
        self.kinds.get(i) != Some(&SqlSpanKind::Code)
    }

    fn is_comment(&self, i: usize) -> bool {
        matches!(
            self.kinds.get(i),
            Some(SqlSpanKind::LineComment | SqlSpanKind::BlockComment)
        )
    }

    /// The end of the string literal, quoted identifier, dollar-quoted body or
    /// comment starting at `i`; `None` for live SQL.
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

/// A predicate the rewrite can wrap.
struct Match {
    end: usize,
    /// The cast the matched text wrote on the placeholder (`::timestamptz`),
    /// reused on the `IS NULL` side so the guard types the placeholder the
    /// same way.
    placeholder_cast: Option<String>,
}

/// A parsed `$N` with its trailing cast chain.
struct PlaceholderToken {
    position: i64,
    start: usize,
    end: usize,
    cast: Option<String>,
}

/// How one optional parameter's placeholders are used in the SQL.
#[derive(Debug, Default)]
struct Usage {
    name: String,
    /// Every occurrence of the placeholder outside literals and comments.
    total: usize,
    /// Occurrences nothing guards, as a snippet of surrounding SQL.
    unhandled: Vec<String>,
    /// Occurrences that are the operand of `LIMIT` or `OFFSET`, as snippets.
    limit_offset: Vec<String>,
}

impl Usage {
    /// The first occurrence the rewrite leaves unguarded, as
    /// `(snippet, is_limit_offset)`.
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

/// Rewrite SQL for optional parameters.
///
/// Every predicate that tests an optional parameter becomes
/// `($N IS NULL OR <predicate>)`; see the module documentation for the shapes.
/// A predicate already inside a hand-written `$N IS NULL OR ...` arm is left
/// alone. The `IS NULL` operand carries the placeholder's own cast when the
/// predicate wrote one.
///
/// `optional_params` names parameters exactly as `params` does; a name
/// shared by several parameters selects all of them.
pub fn rewrite_optional_params(
    sql: &str,
    dialect: SqlDialect,
    optional_params: &[String],
    params: &[AnalyzedParam],
) -> String {
    plan(sql, dialect, &resolve_targets(params, optional_params), params, false).0
}

/// PostgreSQL variant of [`rewrite_optional_params`] that types the placeholder
/// it introduces when the predicate did not: `($1::text IS NULL OR col = $1)`.
///
/// The `IS NULL` operand gives the placeholder no type context, so PostgreSQL
/// would otherwise reject the query with `could not determine data type of
/// parameter $1` (#298).
pub fn rewrite_optional_params_pg(sql: &str, optional_params: &[String], params: &[AnalyzedParam]) -> String {
    plan(
        sql,
        SqlDialect::PostgreSQL,
        &resolve_targets(params, optional_params),
        params,
        true,
    )
    .0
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

/// Apply every optional parameter's rewrite in turn, returning the final SQL
/// and each parameter's usage.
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
        let cast = if typed {
            pg_cast_suffix(&param.neutral_type)
        } else {
            None
        };
        let scan = Scan::new(&result, dialect);
        let tokens = placeholder_occurrences(&scan, param.position);
        let guards = guard_regions(&scan, &tokens);
        let (rewritten, wrapped) = rewrite_param(&scan, param.position, &guards, cast.as_deref());
        usages.push(usage_of(&scan, param, &tokens, &guards, &wrapped));
        result = rewritten;
    }

    (result, usages)
}

/// Classify every occurrence (`tokens`) of `param`'s placeholder in `scan`;
/// `guards` are the arms of hand-written guards and `wrapped` the ranges the
/// rewrite wrapped.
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
        let covered = null_test(scan, token).is_some()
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

/// The SQL around an occurrence, whitespace collapsed, for an error message.
fn snippet_around(scan: &Scan, token: &PlaceholderToken) -> String {
    let from = token.start.saturating_sub(SNIPPET_CONTEXT);
    let to = (token.end + SNIPPET_CONTEXT).min(scan.len());
    scan.text(from..to).split_whitespace().collect::<Vec<_>>().join(" ")
}

/// The PostgreSQL cast suffix for an optional parameter's neutral type.
///
/// Returns `None` for a neutral type with no safe spelling, in which case the
/// untyped rewrite is left as-is (#298).
fn pg_cast_suffix(neutral_type: &str) -> Option<String> {
    if let Some(enum_name) = neutral_type.strip_prefix("enum::") {
        return Some(enum_name.to_string());
    }
    if let Some(composite_name) = neutral_type.strip_prefix("composite::") {
        // Composite parameters are bound as their text form (`encode{Name}`).
        return Some(format!("text::{composite_name}"));
    }
    if neutral_type.starts_with("json_typed<") {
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

/// Wrap every predicate that tests `$position` and no guard already covers;
/// returns the SQL and the ranges (in the input) that were wrapped.
fn rewrite_param(
    scan: &Scan,
    position: i64,
    guards: &[Range<usize>],
    typed_cast: Option<&str>,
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

/// Try every predicate shape at `i`.
fn match_predicate(scan: &Scan, i: usize, position: i64) -> Option<Match> {
    if !at_predicate_boundary(scan, i) {
        return None;
    }
    let found = match_row_value(scan, i, position)
        .or_else(|| match_quantified(scan, i, position))
        .or_else(|| match_operand_op_operand(scan, i, position))
        .or_else(|| match_placeholder_op_operand(scan, i, position))?;
    (!continues_expression(scan, found.end) && in_filter_clause(scan, i)).then_some(found)
}

/// Whether the text at `i` is a row filter: the nearest clause keyword before
/// it is `WHERE`, `ON` or `HAVING` (the condition of a `WHEN` belongs to the
/// clause its `CASE` sits in), and no group around it is negated.
///
/// A select list, `ORDER BY`, `GROUP BY` and the like hold values, and wrapping
/// a comparison in `$N IS NULL OR ...` there changes the value; under a `NOT`
/// it inverts the filter for NULL. A `CASE ... END` that closes before `i` is
/// skipped whole, so its `THEN`/`ELSE` do not count as the clause of `i`.
///
/// The walk continues outward past the nearest filter clause, so a predicate
/// inside a subquery is judged by the groups the subquery sits in too: under
/// `NOT EXISTS (...)`, `NOT IN (...)` or `<op> ALL (...)` a NULL parameter
/// enlarges the subquery's rows and inverts the outer filter, and a subquery
/// used as one value may then return several rows.
fn in_filter_clause(scan: &Scan, i: usize) -> bool {
    let mut depth = 0usize;
    let mut closed_cases = 0usize;
    let mut in_filter = false;
    for j in (0..i).rev() {
        if scan.is_opaque(j) {
            continue;
        }
        match scan[j] {
            ')' => depth += 1,
            '(' if depth > 0 => depth -= 1,
            '(' if negates_group(scan, j) || negates_subquery(scan, j) => return false,
            _ if in_filter || depth > 0 || !ends_word(scan, j) => {}
            _ => {
                let word = word_ending_at(scan, j + 1).to_ascii_lowercase();
                match word.as_str() {
                    "end" => closed_cases += 1,
                    "case" if closed_cases > 0 => closed_cases -= 1,
                    _ if closed_cases > 0 => {}
                    _ => match clause_kind(scan, j + 1, &word) {
                        Some(false) => return false,
                        Some(true) => in_filter = true,
                        None => {}
                    },
                }
            }
        }
    }
    in_filter
}

/// Whether the character at `j` is the last of a word.
fn ends_word(scan: &Scan, j: usize) -> bool {
    is_ident_char(scan[j]) && !scan.get(j + 1).is_some_and(|next| is_ident_char(*next))
}

/// Whether the lowercase `word`, ending at `end`, opens a filter clause
/// (`Some(true)`), a value clause (`Some(false)`), or neither (`None`).
///
/// `ON` after `DISTINCT` and `FROM` after `DISTINCT` (`IS DISTINCT FROM`) are
/// not clauses.
fn clause_kind(scan: &Scan, end: usize, word: &str) -> Option<bool> {
    let after_distinct = || follows_distinct(scan, end - word.chars().count());
    if FILTER_CLAUSE_WORDS.contains(&word) {
        return (!after_distinct()).then_some(true);
    }
    if word == "from" && after_distinct() {
        return None;
    }
    VALUE_CLAUSE_WORDS.contains(&word).then_some(false)
}

/// Whether the word starting at `word_start` comes right after `DISTINCT`, as
/// the `ON` of `DISTINCT ON (...)` and the `FROM` of `IS DISTINCT FROM` do.
fn follows_distinct(scan: &Scan, word_start: usize) -> bool {
    word_ending_at(scan, skip_whitespace_back(scan, word_start)).eq_ignore_ascii_case("distinct")
}

/// Whether the group opened at `open` is negated, or is an operand of a larger
/// expression: it follows `NOT`, or a comparison or `IS` test follows it.
fn negates_group(scan: &Scan, open: usize) -> bool {
    let k = skip_whitespace_back(scan, open);
    let after_not = k > 0 && is_ident_char(scan[k - 1]) && word_ending_at(scan, k).eq_ignore_ascii_case("not");
    after_not || end_of_parentheses(scan, open).is_some_and(|end| continues_expression(scan, end))
}

/// Whether the group opened at `open` is a subquery whose rows a NULL
/// parameter enlarges while the outer filter reads them negatively
/// (`NOT EXISTS (...)`, `NOT IN (...)`, `NOT a IN (...)`, `NOT a = ANY (...)`
/// and `<op> ALL (...)`), or one used as a single value, where more rows fail
/// at runtime. `EXISTS`, `IN` and `ANY` are monotone in the subquery's rows, so
/// the rewrite is correct there.
fn negates_subquery(scan: &Scan, open: usize) -> bool {
    let k = skip_whitespace_back(scan, open);
    let word = word_ending_at(scan, k).to_ascii_lowercase();
    let word_start = k - word.chars().count();
    match word.as_str() {
        "in" | "exists" | "any" | "some" => governed_by_not(scan, word_start),
        "all" => {
            let before = skip_whitespace_back(scan, word_start);
            before > 0 && matches!(scan[before - 1], '=' | '<' | '>')
        }
        _ => is_scalar_subquery(scan, open),
    }
}

/// Whether a `NOT` governs the predicate whose first word starts at `start`:
/// one precedes it in the same expression, before any `AND`, `OR`, clause
/// keyword or enclosing parenthesis (`NOT a IN (...)`, `NOT a = ANY (...)`).
fn governed_by_not(scan: &Scan, start: usize) -> bool {
    let mut depth = 0usize;
    for j in (0..start).rev() {
        if scan.is_opaque(j) {
            continue;
        }
        match scan[j] {
            ')' => depth += 1,
            '(' if depth > 0 => depth -= 1,
            '(' => return false,
            _ if depth == 0 && ends_word(scan, j) => {
                let word = word_ending_at(scan, j + 1).to_ascii_lowercase();
                if word == "not" {
                    return true;
                }
                if EXPRESSION_BOUNDARY_WORDS.contains(&word.as_str()) || clause_kind(scan, j + 1, &word).is_some() {
                    return false;
                }
            }
            _ => {}
        }
    }
    false
}

/// Whether the group opened at `open` is a subquery standing as one value: an
/// operand of an operator, a select-list or `ORDER BY` item, a `THEN` or
/// `ELSE` result, or a function argument. A derived table, a CTE body, a set
/// operand and the subquery of `EXISTS`, `IN` or `ANY` are not.
fn is_scalar_subquery(scan: &Scan, open: usize) -> bool {
    let inner = skip_whitespace(scan, open + 1);
    if !["select", "with"]
        .iter()
        .any(|keyword| match_keyword(scan, inner, keyword).is_some())
    {
        return false;
    }
    let k = skip_whitespace_back(scan, open);
    let Some(before) = k.checked_sub(1) else {
        return false;
    };
    match scan[before] {
        symbol if TRAILING_SYMBOLS.contains(symbol) => true,
        '(' => before > 0 && is_ident_char(scan[before - 1]),
        ',' => in_value_list(scan, before),
        _ => VALUE_INTRODUCING_WORDS.contains(&word_ending_at(scan, k).to_ascii_lowercase().as_str()),
    }
}

/// Whether the list item after the comma at `comma` belongs to a select list
/// or an `ORDER BY` / `GROUP BY` list, not a `FROM` list.
fn in_value_list(scan: &Scan, comma: usize) -> bool {
    let mut depth = 0usize;
    for j in (0..comma).rev() {
        if scan.is_opaque(j) {
            continue;
        }
        match scan[j] {
            ')' => depth += 1,
            '(' if depth > 0 => depth -= 1,
            '(' => return false,
            _ if depth == 0 && ends_word(scan, j) => {
                let word = word_ending_at(scan, j + 1).to_ascii_lowercase();
                if clause_kind(scan, j + 1, &word).is_some() {
                    return matches!(word.as_str(), "select" | "by");
                }
            }
            _ => {}
        }
    }
    false
}

/// A predicate starts at a token boundary that no other operator governs: not
/// mid-identifier, not after a cast, and not as an operand of `NOT`, of an
/// arithmetic or comparison operator, or of a `SET` assignment list.
fn at_predicate_boundary(scan: &Scan, i: usize) -> bool {
    if i > 0 {
        let previous = scan[i - 1];
        if is_ident_char(previous) || matches!(previous, ':' | '$' | '"' | '`') {
            return false;
        }
    }
    let k = skip_whitespace_back(scan, i);
    if k == 0 {
        return true;
    }
    let before = scan[k - 1];
    if PRECEDING_BLOCKERS.contains(before) {
        return false;
    }
    if !is_ident_char(before) {
        return true;
    }
    let word = word_ending_at(scan, k);
    !BLOCKING_WORDS
        .iter()
        .any(|blocking| word.eq_ignore_ascii_case(blocking))
}

/// Whether the text after a predicate extends it into a larger expression the
/// rewrite cannot wrap (`a = $1 + 1`, `a = $1 AT TIME ZONE 'UTC'`,
/// `name LIKE $1 ESCAPE '\'`).
fn continues_expression(scan: &Scan, end: usize) -> bool {
    let next = skip_whitespace(scan, end);
    scan.get(next).is_some_and(|symbol| TRAILING_SYMBOLS.contains(*symbol))
        || TRAILING_KEYWORDS
            .iter()
            .any(|keyword| match_keyword(scan, next, keyword).is_some())
}

/// `operand <op> operand-or-concatenation`, where the right side holds `$N`.
fn match_operand_op_operand(scan: &Scan, i: usize, position: i64) -> Option<Match> {
    let after_operand = parse_column_operand(scan, i)?;
    let after_operator = parse_operator(scan, skip_whitespace(scan, after_operand), true)?;
    let (tokens, end) = parse_concatenation(scan, skip_whitespace(scan, after_operator))?;
    let tested = tokens.into_iter().find(|token| token.position == position)?;
    Some(Match {
        end,
        placeholder_cast: tested.cast,
    })
}

/// `$N <op> operand`
fn match_placeholder_op_operand(scan: &Scan, i: usize, position: i64) -> Option<Match> {
    let token = parse_placeholder(scan, i).filter(|token| token.position == position)?;
    let after_operator = parse_operator(scan, skip_whitespace(scan, token.end), true)?;
    let end = parse_column_operand(scan, skip_whitespace(scan, after_operator))?;
    Some(Match {
        end,
        placeholder_cast: token.cast,
    })
}

/// `operand <op> ANY|ALL|SOME ($N)`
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

/// `(a, b) <op> ($N, $M)` in either orientation.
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
        .find_map(|item| item.as_ref().filter(|token| token.position == position))?;
    Some(Match {
        end,
        placeholder_cast: tested.cast.clone(),
    })
}

/// Whether the `(` at `i` opens a function call or `IN (...)` list rather than a
/// row value: it directly follows a word that is not a clause keyword.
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

/// Parse `( item, item, ... )`; each item is a placeholder (`Some`) or any other
/// operand or literal (`None`).
fn parse_tuple(scan: &Scan, start: usize) -> Option<(Vec<Option<PlaceholderToken>>, usize)> {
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

/// Parse a `||` chain of items, returning the placeholders in it. A single
/// item is the degenerate chain.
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

/// One operand: a placeholder (`Some`), a string literal or a column-like
/// operand (`None`), with the index after it.
fn parse_item(scan: &Scan, start: usize) -> Option<(Option<PlaceholderToken>, usize)> {
    if let Some(token) = parse_placeholder(scan, start) {
        let end = token.end;
        return Some((Some(token), end));
    }
    let end = parse_literal(scan, start).or_else(|| parse_column_operand(scan, start))?;
    Some((None, end))
}

/// A string literal with an optional cast chain.
fn parse_literal(scan: &Scan, start: usize) -> Option<usize> {
    (scan.get(start) == Some(&'\'')).then(|| skip_casts(scan, scan.opaque_end(start).unwrap_or(scan.len())))
}

/// Parse a comparison operator at `j`; `allow_patterns` adds `[NOT] LIKE|ILIKE`.
fn parse_operator(scan: &Scan, j: usize, allow_patterns: bool) -> Option<usize> {
    let symbolic = COMPARISON_OPERATORS.iter().find_map(|operator| {
        let end = j + operator.len();
        let matches = operator.chars().enumerate().all(|(k, c)| scan.get(j + k) == Some(&c));
        // `=>` is a named-argument arrow, not a comparison.
        (matches && !(*operator == "=" && scan.get(end) == Some(&'>'))).then_some(end)
    });
    if symbolic.is_some() || !allow_patterns {
        return symbolic;
    }
    PATTERN_OPERATORS.iter().find_map(|word| match_keyword(scan, j, word))
}

/// A column-like operand: a (qualified, possibly quoted) name, an optional call
/// and an optional cast chain. A reserved word is not an operand.
///
/// A name part is an identifier, `"quoted"`, `` `quoted` `` or `[quoted]`; a
/// bracket opens a name only where a name starts (`[t].[c]`), never after one
/// (`arr[1]`).
fn parse_column_operand(scan: &Scan, start: usize) -> Option<usize> {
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

/// Parse `$N` and the cast chain after it.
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

/// A cast chain as written, without the whitespace around its `::`
/// (`$1 :: date` guards as `$1::date`).
fn normalize_cast(written: &str) -> String {
    written.split("::").map(str::trim_start).collect::<Vec<_>>().join("::")
}

/// Skip any number of `::type` casts starting at `j`, with optional whitespace
/// around each `::`.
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

/// End of a type name: `ident [(args)] [multi-word tail] [(args)] [[]...]`.
///
/// The identifier may be dotted or quoted. The tail is what follows a head word
/// in a multi-word type name (`double precision`, `character varying`,
/// `timestamp with time zone`, `interval day to second`); the arguments may
/// come before it (`timestamp(3) with time zone`) or after it
/// (`character varying(10)`, `interval day to second(3)`).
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

/// The index after the `(args)` that directly follows `j`, or `j` without them.
fn end_of_type_arguments(scan: &Scan, j: usize) -> Option<usize> {
    if scan.get(j) == Some(&'(') {
        end_of_parentheses(scan, j)
    } else {
        Some(j)
    }
}

/// The index after the multi-word tail of the type named `head` (`precision`
/// for `double`), when the text after `j` spells one.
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

/// The `$N IS [NOT] NULL` test on `token`, as whether it negates and where it ends.
fn null_test(scan: &Scan, token: &PlaceholderToken) -> Option<NullTest> {
    let after_is = match_keyword(scan, skip_whitespace(scan, token.end), "is")?;
    let j = skip_whitespace(scan, after_is);
    let after_not = match_keyword(scan, j, "not");
    let end = match_keyword(scan, after_not.map_or(j, |end| skip_whitespace(scan, end)), "null")?;
    Some(NullTest {
        negated: after_not.is_some(),
        end,
    })
}

struct NullTest {
    negated: bool,
    end: usize,
}

/// The arms of every hand-written `$N IS NULL OR <arm>` guard: from after the
/// `OR` to the end of the enclosing parenthesised group.
///
/// Only an `IS NULL` test that opens its own disjunction (after `(` or a
/// clause keyword) guards its arm; `IS NOT NULL` guards nothing.
fn guard_regions(scan: &Scan, tokens: &[PlaceholderToken]) -> Vec<Range<usize>> {
    tokens
        .iter()
        .filter(|token| opens_disjunction(scan, token.start))
        .filter_map(|token| {
            let test = null_test(scan, token).filter(|test| !test.negated)?;
            let arm_start = match_keyword(scan, skip_whitespace(scan, test.end), "or")?;
            Some(arm_start..end_of_group(scan, arm_start))
        })
        .collect()
}

/// Whether the text at `start` begins a disjunction: it follows `(`, a clause
/// keyword, or nothing.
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

/// The end of the guard arm starting at `start`: the `)` closing the group that
/// holds it, a set operator or clause keyword at its own nesting level, or the
/// end of the SQL.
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

/// Whether a set operator or clause keyword starts at `j`.
fn starts_arm_terminator(scan: &Scan, j: usize) -> bool {
    let starts_word = scan[j].is_alphabetic() && (j == 0 || !is_ident_char(scan[j - 1]));
    starts_word
        && ARM_TERMINATORS
            .iter()
            .any(|keyword| match_keyword(scan, j, keyword).is_some())
}

/// Whether `token` is the operand of `LIMIT` or `OFFSET`.
fn follows_limit_or_offset(scan: &Scan, token: &PlaceholderToken) -> bool {
    let k = skip_whitespace_back(scan, token.start);
    k > 0 && {
        let word = word_ending_at(scan, k);
        word.eq_ignore_ascii_case("limit") || word.eq_ignore_ascii_case("offset")
    }
}

/// Every `$position` outside string literals, quoted identifiers and comments.
fn placeholder_occurrences(scan: &Scan, position: i64) -> Vec<PlaceholderToken> {
    let mut found = Vec::new();
    let mut i = 0;
    while i < scan.len() {
        if let Some(end) = scan.opaque_end(i) {
            i = end;
        } else if let Some(token) = parse_placeholder(scan, i) {
            i = token.end;
            if token.position == position {
                found.push(token);
            }
        } else {
            i += 1;
        }
    }
    found
}

/// Index just past the closing delimiter of the `"..."`, `` `...` `` or
/// `[...]` identifier starting at `start`; a doubled closing delimiter is an
/// escape.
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

/// Index just past the `)` matching the `(` at `start`.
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

/// Match the keyword or multi-word phrase `phrase` (lowercase, single spaces)
/// at `j`, case-insensitively and ending on a word boundary.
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

/// The identifier ending just before index `end`.
fn word_ending_at(scan: &Scan, end: usize) -> String {
    let mut start = end;
    while start > 0 && is_ident_char(scan[start - 1]) {
        start -= 1;
    }
    scan.text(start..end)
}

/// The first index at or after `j` that is neither whitespace nor a comment.
fn skip_whitespace(scan: &Scan, mut j: usize) -> usize {
    while j < scan.len() && (scan[j].is_whitespace() || scan.is_comment(j)) {
        j += 1;
    }
    j
}

/// The index just after the last character before `k` that is neither
/// whitespace nor a comment.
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
        }
    }

    fn rewrite_for(dialect: SqlDialect, sql: &str, name: &str, neutral_type: &str) -> String {
        rewrite_optional_params(sql, dialect, &[name.to_string()], &[param(name, 1, neutral_type)])
    }

    fn rewrite(sql: &str, name: &str, neutral_type: &str) -> String {
        rewrite_for(PG, sql, name, neutral_type)
    }

    fn rewrite_pg(sql: &str, name: &str, neutral_type: &str) -> String {
        rewrite_optional_params_pg(sql, &[name.to_string()], &[param(name, 1, neutral_type)])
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
        let both = rewrite_optional_params(
            "SELECT id FROM t WHERE (a, b) > ($1, $2)",
            PG,
            &["x".to_string(), "y".to_string()],
            &[param("x", 1, "int32"), param("y", 2, "int32")],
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
                "SELECT 1 WHERE ($1::text::address IS NULL OR c = $1)",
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
    fn rejects_a_pattern_built_by_a_function_with_a_hint() {
        let error = check_error("WHERE name ILIKE concat('%', $1, '%')");
        assert!(error.contains("not a predicate it can guard"), "{error}");
        assert!(error.contains("`column ILIKE '%' || $N || '%'`"), "{error}");
    }

    #[test]
    fn does_not_match_a_longer_placeholder_or_a_literal() {
        let sql = "WHERE status = $10 AND note = '$1 = x'";
        assert_eq!(rewrite(sql, "p", "string"), sql);
    }

    #[test]
    fn does_not_wrap_half_of_a_larger_expression() {
        for sql in [
            "WHERE NOT a = $1",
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
            "WHERE NOT (a = $1)",
            "WHERE NOT (a = 1 AND b = $1)",
            "WHERE x = 1 AND NOT (y = 2 OR (b = $1))",
            "WHERE (a = $1) IS NOT TRUE",
            "WHERE ((a = $1)) IS FALSE",
            "WHERE (a = $1) = false",
            "SELECT a = $1 AS hit FROM t",
            "SELECT id FROM t ORDER BY a = $1",
            "SELECT id FROM t GROUP BY a = $1",
            "SELECT CASE WHEN a = $1 THEN 1 ELSE 0 END AS hit FROM t",
            "SELECT id FROM t WHERE CASE WHEN x THEN a = $1 ELSE false END",
            "SELECT id FROM t WHERE x = 1 ORDER BY CASE WHEN a = $1 THEN 0 ELSE 1 END",
            "SELECT DISTINCT ON (a = $1) id FROM t",
            "UPDATE t SET flag = (a = $1) WHERE id = 1",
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
                "SELECT id FROM t WHERE CASE WHEN a = $1 THEN true ELSE false END",
                "SELECT id FROM t WHERE CASE WHEN ($1 IS NULL OR a = $1) THEN true ELSE false END",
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

    /// A NULL parameter drops the inner predicate, so the subquery returns more
    /// rows: right under `EXISTS`, `IN` and `ANY`, inverted under a negation of
    /// the subquery.
    #[test]
    fn a_subquery_predicate_is_wrapped_only_where_more_inner_rows_widen_the_outer_filter() {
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
                "SELECT id FROM a UNION ALL (SELECT id FROM b WHERE b.k = $1)",
                "SELECT id FROM a UNION ALL (SELECT id FROM b WHERE ($1 IS NULL OR b.k = $1))",
            ),
            (
                "SELECT x.id FROM (SELECT id FROM posts p WHERE p.id = $1) x",
                "SELECT x.id FROM (SELECT id FROM posts p WHERE ($1 IS NULL OR p.id = $1)) x",
            ),
            (
                "WITH s AS (SELECT id FROM posts p WHERE p.id = $1) SELECT id FROM s",
                "WITH s AS (SELECT id FROM posts p WHERE ($1 IS NULL OR p.id = $1)) SELECT id FROM s",
            ),
            (
                "SELECT p.id FROM posts p, (SELECT post_id FROM post_tags t WHERE t.tag = $1) s WHERE s.post_id = p.id",
                "SELECT p.id FROM posts p, (SELECT post_id FROM post_tags t WHERE ($1 IS NULL OR t.tag = $1)) s WHERE \
                 s.post_id = p.id",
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
        ] {
            assert_eq!(rewrite(sql, "p", "int32"), expected, "{sql}");
            assert!(check(sql, "p", true).is_ok(), "{sql}");
        }
    }

    #[test]
    fn a_predicate_in_a_negated_subquery_is_rejected() {
        for sql in [
            "SELECT id FROM posts p WHERE NOT EXISTS (SELECT 1 FROM post_tags t WHERE t.post_id = p.id AND t.tag = $1)",
            "SELECT id FROM posts p WHERE NOT EXISTS(SELECT 1 FROM post_tags t WHERE t.tag = $1)",
            "SELECT id FROM posts p WHERE p.id NOT IN (SELECT t.post_id FROM post_tags t WHERE t.tag = $1)",
            "SELECT id FROM posts p WHERE p.id <> ALL (SELECT t.post_id FROM post_tags t WHERE t.tag = $1)",
            "SELECT id FROM posts p WHERE p.id = ALL (SELECT t.post_id FROM post_tags t WHERE t.tag = $1)",
            "SELECT id FROM posts p WHERE NOT (p.id IN (SELECT t.post_id FROM post_tags t WHERE t.tag = $1))",
            "SELECT id FROM posts p WHERE NOT (EXISTS (SELECT 1 FROM post_tags t WHERE t.tag = $1))",
            "SELECT id FROM posts p WHERE NOT p.id IN (SELECT t.post_id FROM post_tags t WHERE t.tag = $1)",
            "SELECT id FROM posts p WHERE NOT p.id = ANY (SELECT t.post_id FROM post_tags t WHERE t.tag = $1)",
            "SELECT id FROM posts p WHERE p.archived = false AND NOT p.id IN (SELECT t.post_id FROM post_tags t WHERE \
             t.tag = $1)",
            "SELECT id FROM posts p WHERE NOT EXISTS (SELECT 1 FROM post_tags t WHERE t.post_id IN \
             (SELECT x.id FROM x WHERE x.k = $1))",
        ] {
            let error = check_error(sql);
            assert!(error.contains("not a predicate it can guard"), "{sql}: {error}");
            assert_eq!(rewrite(sql, "p", "int32"), sql, "{sql}");
        }
    }

    /// A subquery used as one value returns one row only because its predicate
    /// filters: with the predicate skipped it can return several and fail at
    /// runtime, so the rewrite is refused wherever the subquery sits as a value.
    #[test]
    fn a_predicate_in_a_scalar_subquery_is_rejected() {
        for sql in [
            "SELECT id FROM posts p WHERE p.id = (SELECT max(t.post_id) FROM post_tags t WHERE t.tag = $1)",
            "SELECT id FROM posts p WHERE (SELECT max(t.post_id) FROM post_tags t WHERE t.tag = $1) = p.id",
            "SELECT id FROM posts p WHERE p.id > 1 + (SELECT max(t.post_id) FROM post_tags t WHERE t.tag = $1)",
            "SELECT p.id, (SELECT count(*) FROM post_tags t WHERE t.post_id = p.id AND t.tag = $1) AS n FROM posts p",
            "SELECT (SELECT t.tag FROM post_tags t WHERE t.post_id = p.id AND t.tag = $1) FROM posts p",
            "SELECT DISTINCT (SELECT t.tag FROM post_tags t WHERE t.tag = $1) FROM posts p",
            "SELECT coalesce((SELECT t.tag FROM post_tags t WHERE t.tag = $1), 'none') FROM posts p",
            "SELECT CASE WHEN p.id > 1 THEN (SELECT t.tag FROM post_tags t WHERE t.tag = $1) ELSE 'x' END FROM posts p",
            "SELECT id FROM posts p ORDER BY (SELECT count(*) FROM post_tags t WHERE t.tag = $1)",
        ] {
            let error = check_error(sql);
            assert!(error.contains("not a predicate it can guard"), "{sql}: {error}");
            assert_eq!(rewrite(sql, "p", "int32"), sql, "{sql}");
        }
    }

    /// A `THEN`/`ELSE` value belongs to its `CASE`: an open one makes the text a
    /// value, and a closed one is skipped to reach the clause that holds it.
    #[test]
    fn then_and_else_are_value_clauses_only_inside_their_case() {
        for sql in [
            "SELECT CASE WHEN x THEN b = $1 ELSE false END FROM t",
            "SELECT CASE WHEN x THEN 1 ELSE b = $1 END FROM t",
            "SELECT CASE WHEN x THEN 1 ELSE 0 END = 1 AND b = $1 FROM t",
        ] {
            assert!(check(sql, "p", true).is_err(), "{sql}");
        }
        assert!(
            check(
                "SELECT id FROM t WHERE CASE WHEN x THEN 1 ELSE 0 END = 1 AND b = $1",
                "p",
                true
            )
            .is_ok()
        );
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
        assert_eq!(rewrite_optional_params(sql, PG, &[], &[param("a", 1, "int32")]), sql);
    }

    #[test]
    fn accepts_a_covered_parameter() {
        for sql in [
            "WHERE a = $1",
            "WHERE id = ANY($1)",
            "WHERE (a, b) > ($1, 1)",
            "WHERE $1 IS NULL OR a = $1",
            "WHERE $1 IS NOT NULL",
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
            "SELECT id FROM t WHERE NOT a = $1",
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
    fn rewrites_each_selected_duplicate_by_position() {
        let sql = "WHERE a.id = $1 OR b.id = $2";
        let renamed = [param("id_1", 1, "int32"), param("id_2", 2, "int32")];
        let positions = vec![1, 2];
        assert_eq!(names_at(&positions, &renamed), ["id_1", "id_2"]);
        assert_eq!(
            rewrite_optional_params(sql, PG, &names_at(&positions, &renamed), &renamed),
            "WHERE ($1 IS NULL OR a.id = $1) OR ($2 IS NULL OR b.id = $2)"
        );
        assert_eq!(
            rewrite_optional_params(sql, PG, &["id_1".to_string()], &renamed),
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
