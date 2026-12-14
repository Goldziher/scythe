//! SQL variants: a closed set of SQL snippets a query selects among at run
//! time (`-- @variants order = created_at | email | name`, `{{order}}`).
//!
//! Everything here is pure text work shared by the parser (which keeps the
//! first combination as the query's statement) and the analyzer (which
//! analyzes every combination as an ordinary static query). Placeholders are
//! never involved: an option is a plain run of SQL words, so substituting one
//! cannot change parameter numbering, and nothing a caller supplies at run
//! time reaches the statement -- the generated code looks the option up by key
//! in a table of fixed strings.

use crate::SqlDialect;
use crate::errors::ScytheError;
use crate::fragments::live_annotations;
use crate::parser::CustomAnnotation;
use crate::sql_scan::{SqlSpanKind, is_identifier, is_identifier_char, tokenize_sql};

/// The most combinations (product of every variant's option count) one query
/// may declare. Analysis and database verification run every combination, so
/// the limit bounds that work; generated code lists each variant's options
/// once, so its size grows with the sum of the option counts, not the product.
pub const MAX_VARIANT_COMBINATIONS: usize = 32;

const MARKER_OPEN: &str = "{{";
const MARKER_CLOSE: &str = "}}";

/// One `-- @variants name = option | option ...` declaration.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct VariantSpec {
    /// The marker name (`order` for `{{order}}`) and the generated argument's name.
    pub name: String,
    /// The allowed options, in declaration order. Each is both the key a caller
    /// passes and the SQL text that replaces the marker.
    pub options: Vec<String>,
}

// A `{{name}}` marker found in live SQL, as byte offsets into the scanned text.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Marker<'a> {
    start: usize,
    end: usize,
    name: &'a str,
}

/// Read the `@variants` declarations from a query's custom annotations.
///
/// `@variants` is captured by the parser as a custom annotation (like `@type`),
/// so no `Annotations { .. }` literal has to grow a field for it.
pub fn parse_specs(custom: &[CustomAnnotation]) -> Result<Vec<VariantSpec>, ScytheError> {
    let mut specs: Vec<VariantSpec> = Vec::new();
    for annotation in custom.iter().filter(|annotation| annotation.name == "variants") {
        let spec = parse_spec(&annotation.value)?;
        if specs.iter().any(|existing| existing.name == spec.name) {
            return Err(ScytheError::invalid_annotation(format!(
                "@variants \"{}\" is declared more than once",
                spec.name
            )));
        }
        specs.push(spec);
    }
    Ok(specs)
}

fn parse_spec(value: &str) -> Result<VariantSpec, ScytheError> {
    let (name, options) = value.split_once('=').ok_or_else(|| {
        ScytheError::invalid_annotation(format!(
            "@variants {value}: expected `@variants <name> = <option> | <option> ...`"
        ))
    })?;
    let spec = VariantSpec {
        name: name.trim().to_string(),
        options: options.split('|').map(|option| option.trim().to_string()).collect(),
    };
    validate_spec(&spec)?;
    Ok(spec)
}

/// Check that `spec` is one the parser would have accepted: an identifier
/// name and at least two distinct options that are plain SQL words.
///
/// The parser runs this on every declaration, and code generation runs it
/// again, so an [`AnalyzedQuery`](crate::analyzer::AnalyzedQuery) that was
/// deserialized rather than parsed cannot carry text into generated code that
/// a declaration could not.
pub fn validate_spec(spec: &VariantSpec) -> Result<(), ScytheError> {
    let name = spec.name.as_str();
    if !is_identifier(name) {
        return Err(ScytheError::invalid_annotation(format!(
            "@variants \"{name}\": the name must be an ASCII letter or underscore followed by letters, digits or \
             underscores, because it becomes an argument name in generated code"
        )));
    }
    if spec.options.len() < 2 {
        return Err(ScytheError::invalid_annotation(format!(
            "@variants {name}: needs at least two options separated by `|`; a single option is just SQL"
        )));
    }
    for (index, option) in spec.options.iter().enumerate() {
        validate_option(name, option)?;
        if spec.options[..index].contains(option) {
            return Err(ScytheError::invalid_annotation(format!(
                "@variants {name}: option \"{option}\" is listed twice"
            )));
        }
    }
    Ok(())
}

// A dotted segment of an option: an identifier or a run of digits (`LIMIT {{n}}`).
fn is_option_word(segment: &str) -> bool {
    is_identifier(segment) || (!segment.is_empty() && segment.bytes().all(|byte| byte.is_ascii_digit()))
}

// An option is pasted into SQL and used as a lookup key, so only plain SQL
// words are accepted: `created_at`, `public.users`, `FOR NO KEY UPDATE`, `100`.
fn validate_option(name: &str, option: &str) -> Result<(), ScytheError> {
    let is_word_run = !option.is_empty()
        && option
            .split(' ')
            .all(|word| !word.is_empty() && word.split('.').all(is_option_word));
    if is_word_run {
        return Ok(());
    }
    Err(ScytheError::invalid_annotation(format!(
        "@variants {name}: option \"{option}\" must be plain SQL words (letters, digits and underscores, joined by \
         `.` or a single space, e.g. `created_at`, `public.users`, `FOR UPDATE`); quotes, placeholders and other \
         punctuation are not allowed"
    )))
}

/// Check that `sql` and `specs` agree: every `{{name}}` marker is declared,
/// every declaration is used, and the combination count is within
/// [`MAX_VARIANT_COMBINATIONS`].
pub fn validate_markers(sql: &str, dialect: SqlDialect, specs: &[VariantSpec]) -> Result<(), ScytheError> {
    let used = marker_names(sql, dialect);
    if let Some(undeclared) = used.iter().find(|name| !specs.iter().any(|spec| spec.name == **name)) {
        return Err(ScytheError::invalid_annotation(format!(
            "the SQL uses {MARKER_OPEN}{undeclared}{MARKER_CLOSE} but no `-- @variants {undeclared} = <option> | \
             <option>` declares it"
        )));
    }
    if let Some(unused) = specs.iter().find(|spec| !used.contains(&spec.name.as_str())) {
        return Err(ScytheError::invalid_annotation(format!(
            "@variants {} is declared but {MARKER_OPEN}{}{MARKER_CLOSE} does not appear in the SQL",
            unused.name, unused.name
        )));
    }
    let combinations = combination_count(specs);
    if combinations > MAX_VARIANT_COMBINATIONS {
        return Err(ScytheError::invalid_annotation(format!(
            "@variants declare {combinations} combinations, more than the limit of {MAX_VARIANT_COMBINATIONS}; \
             every combination is analyzed and generated, so reduce the options"
        )));
    }
    Ok(())
}

/// Whether the query block `block` (annotations plus SQL) uses variants: it has
/// a live `-- @variants` declaration or a live `{{name}}` marker. Text inside a
/// string, identifier or block comment does not count.
pub fn uses_variants(block: &str, dialect: SqlDialect) -> bool {
    !live_markers(block, dialect).is_empty()
        || live_annotations(block, dialect)
            .iter()
            .flatten()
            .any(|(keyword, _)| keyword == "variants")
}

/// The number of combinations `specs` produce, saturating instead of overflowing.
pub fn combination_count(specs: &[VariantSpec]) -> usize {
    specs
        .iter()
        .fold(1usize, |count, spec| count.saturating_mul(spec.options.len()))
}

/// Every combination as one option index per spec, the last spec varying
/// fastest. The first combination is all zeros.
pub fn combinations(specs: &[VariantSpec]) -> Vec<Vec<usize>> {
    (0..combination_count(specs))
        .map(|ordinal| {
            let mut remainder = ordinal;
            let mut choice = vec![0; specs.len()];
            for (slot, spec) in choice.iter_mut().zip(specs).rev() {
                *slot = remainder % spec.options.len();
                remainder /= spec.options.len();
            }
            choice
        })
        .collect()
}

/// `sql` with every marker replaced by the option `choice` selects.
pub fn expand(sql: &str, dialect: SqlDialect, specs: &[VariantSpec], choice: &[usize]) -> String {
    splice(
        sql,
        dialect,
        specs,
        |text| text.to_string(),
        |index| specs[index].options[choice[index]].clone(),
    )
}

/// Rebuild `sql` with each live `{{name}}` marker of a declared variant
/// replaced by `replacement(index of its spec)`, and the text around the
/// markers passed through `plain`.
///
/// This is the one place that decides which markers are live: a marker inside
/// a string literal, a quoted identifier or a comment is plain text. Analysis,
/// database verification and generated code all splice through it, so they
/// agree on where the variant SQL goes. `plain` runs once per stretch between
/// markers, so a caller that escapes the text still sees every character of
/// the stretch together.
pub fn splice(
    sql: &str,
    dialect: SqlDialect,
    specs: &[VariantSpec],
    plain: impl Fn(&str) -> String,
    replacement: impl Fn(usize) -> String,
) -> String {
    let mut out = String::with_capacity(sql.len());
    let mut last = 0;
    for marker in live_markers(sql, dialect) {
        let Some(index) = specs.iter().position(|spec| spec.name == marker.name) else {
            continue;
        };
        out.push_str(&plain(&sql[last..marker.start]));
        out.push_str(&replacement(index));
        last = marker.end;
    }
    out.push_str(&plain(&sql[last..]));
    out
}

/// Human-readable name of a combination for error messages: `order = email, dir = asc`.
pub fn describe(specs: &[VariantSpec], choice: &[usize]) -> String {
    specs
        .iter()
        .zip(choice)
        .map(|(spec, &index)| format!("{} = {}", spec.name, spec.options[index]))
        .collect::<Vec<_>>()
        .join(", ")
}

fn marker_names(sql: &str, dialect: SqlDialect) -> Vec<&str> {
    live_markers(sql, dialect)
        .into_iter()
        .map(|marker| marker.name)
        .collect()
}

// The markers in the live (non-string, non-comment) spans of `sql`, with
// offsets and names relative to the whole of `sql`.
fn live_markers(sql: &str, dialect: SqlDialect) -> Vec<Marker<'_>> {
    let mut found = Vec::new();
    let mut offset = 0;
    for (kind, text) in tokenize_sql(sql, dialect) {
        if kind == SqlSpanKind::Code {
            for range in marker_ranges(&text) {
                let (start, end) = (offset + range.start, offset + range.end);
                found.push(Marker {
                    start,
                    end,
                    name: &sql[start + MARKER_OPEN.len()..end - MARKER_CLOSE.len()],
                });
            }
        }
        offset += text.len();
    }
    found
}

// The byte ranges of the `{{name}}` markers inside one span of live SQL.
fn marker_ranges(code: &str) -> Vec<std::ops::Range<usize>> {
    let mut found = Vec::new();
    let mut from = 0;
    while let Some(open) = code[from..].find(MARKER_OPEN).map(|index| from + index) {
        let name_start = open + MARKER_OPEN.len();
        let name_len = code[name_start..]
            .find(|c: char| !is_identifier_char(c))
            .unwrap_or(code.len() - name_start);
        let close = name_start + name_len;
        if is_identifier(&code[name_start..close]) && code[close..].starts_with(MARKER_CLOSE) {
            found.push(open..close + MARKER_CLOSE.len());
            from = close + MARKER_CLOSE.len();
        } else {
            from = name_start;
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    fn custom(value: &str) -> CustomAnnotation {
        CustomAnnotation {
            name: "variants".to_string(),
            value: value.to_string(),
            line: 1,
            suggested_keyword: None,
        }
    }

    fn spec(name: &str, options: &[&str]) -> VariantSpec {
        VariantSpec {
            name: name.to_string(),
            options: options.iter().map(|option| (*option).to_string()).collect(),
        }
    }

    #[test]
    fn uses_variants_counts_live_declarations_and_markers_only() {
        let cases = [
            ("-- @name A\n-- @variants o = a | b\nSELECT {{o}};", true),
            ("-- @name A\n--  @VARIANTS o = a | b\nSELECT 1;", true),
            ("-- @name A\nSELECT {{o}};", true),
            ("-- @name A\n-- @returns :one\nSELECT 1;", false),
            ("-- @name A\n-- @variantsx o\nSELECT 1;", false),
            ("-- @name A\nSELECT '{{o}}' AS text;", false),
            ("-- @name A\nSELECT 1; -- {{o}}", false),
            ("-- @name A\nSELECT 1 /* {{o}} */;", false),
            ("-- @name A\nSELECT 1 /*\n-- @variants o = a | b\n*/;", false),
            ("-- @name A\nSELECT '\n-- @variants o = a | b\n' AS text;", false),
        ];
        for (block, expected) in cases {
            assert_eq!(uses_variants(block, SqlDialect::PostgreSQL), expected, "{block:?}");
        }
    }

    #[test]
    fn parses_declarations_in_order() {
        let specs = parse_specs(&[custom("order = created_at | email"), custom("dir = asc | desc")]).unwrap();
        assert_eq!(
            specs,
            vec![spec("order", &["created_at", "email"]), spec("dir", &["asc", "desc"])]
        );
    }

    #[test]
    fn accepts_multi_word_and_dotted_options() {
        let specs = parse_specs(&[custom("lock = FOR UPDATE | FOR NO KEY UPDATE | public.users")]).unwrap();
        assert_eq!(specs[0].options, ["FOR UPDATE", "FOR NO KEY UPDATE", "public.users"]);
    }

    #[test]
    fn ignores_other_custom_annotations() {
        let mut other = custom("whatever");
        other.name = "http".to_string();
        assert!(parse_specs(&[other]).unwrap().is_empty());
    }

    #[test]
    fn rejects_malformed_declarations() {
        let cases = [
            (
                "order created_at | email",
                "expected `@variants <name> = <option> | <option> ...`",
            ),
            ("1order = a | b", "the name must be an ASCII letter or underscore"),
            ("order = created_at", "needs at least two options"),
            ("order = a | a", "option \"a\" is listed twice"),
            ("order = a | ", "option \"\" must be plain SQL words"),
            (
                "order = a | b; DROP TABLE users",
                "option \"b; DROP TABLE users\" must be plain SQL words",
            ),
            ("order = a | \"b\"", "option \"\"b\"\" must be plain SQL words"),
            ("order = a | $1", "option \"$1\" must be plain SQL words"),
            ("order = a | b  c", "option \"b  c\" must be plain SQL words"),
        ];
        for (value, expected) in cases {
            let error = parse_specs(&[custom(value)]).unwrap_err();
            assert!(
                error.message.contains(expected),
                "{value:?}: {} does not contain {expected:?}",
                error.message
            );
        }
    }

    #[test]
    fn rejects_a_variant_declared_twice() {
        let error = parse_specs(&[custom("order = a | b"), custom("order = c | d")]).unwrap_err();
        assert_eq!(error.message, "@variants \"order\" is declared more than once");
    }

    #[test]
    fn counts_and_enumerates_combinations_last_spec_fastest() {
        let specs = [spec("a", &["x", "y"]), spec("b", &["1", "2", "3"])];
        assert_eq!(combination_count(&specs), 6);
        assert_eq!(
            combinations(&specs),
            vec![vec![0, 0], vec![0, 1], vec![0, 2], vec![1, 0], vec![1, 1], vec![1, 2]]
        );
    }

    #[test]
    fn expands_markers_in_live_sql_only() {
        let specs = [spec("order", &["created_at", "email"])];
        let sql = "SELECT '{{order}}', \"{{order}}\" FROM t -- {{order}}\nORDER BY {{order}}";
        assert_eq!(
            expand(sql, SqlDialect::PostgreSQL, &specs, &[1]),
            "SELECT '{{order}}', \"{{order}}\" FROM t -- {{order}}\nORDER BY email"
        );
    }

    #[test]
    fn expands_every_occurrence() {
        let specs = [spec("col", &["a", "b"])];
        assert_eq!(
            expand("SELECT {{col}}, {{col}} FROM t", SqlDialect::PostgreSQL, &specs, &[0]),
            "SELECT a, a FROM t"
        );
    }

    #[test]
    fn validates_markers_against_declarations() {
        let specs = [spec("order", &["a", "b"])];
        let cases = [
            ("SELECT 1 ORDER BY {{order}}", None),
            (
                "SELECT 1 ORDER BY {{ordr}}",
                Some("the SQL uses {{ordr}} but no `-- @variants ordr"),
            ),
            (
                "SELECT 1",
                Some("@variants order is declared but {{order}} does not appear in the SQL"),
            ),
            ("SELECT '{{order}}'", Some("@variants order is declared but")),
        ];
        for (sql, expected) in cases {
            let result = validate_markers(sql, SqlDialect::PostgreSQL, &specs);
            match expected {
                None => assert!(result.is_ok(), "{sql}"),
                Some(text) => {
                    let error = result.unwrap_err();
                    assert!(error.message.contains(text), "{sql}: {}", error.message);
                }
            }
        }
    }

    #[test]
    fn accepts_exactly_the_limit_and_rejects_one_option_more() {
        const FIRST_OPTIONS: usize = 4;
        let options = |count: usize| (0..count).map(|i| format!("c{i}")).collect::<Vec<_>>();
        let validate = |second: usize| {
            let first = options(FIRST_OPTIONS);
            let second = options(second);
            let first_refs: Vec<&str> = first.iter().map(String::as_str).collect();
            let second_refs: Vec<&str> = second.iter().map(String::as_str).collect();
            let specs = [spec("a", &first_refs), spec("b", &second_refs)];
            validate_markers("SELECT {{a}}, {{b}}", SqlDialect::PostgreSQL, &specs)
        };
        let second_at_limit = MAX_VARIANT_COMBINATIONS / FIRST_OPTIONS;

        assert!(validate(second_at_limit).is_ok());
        let error = validate(second_at_limit + 1).unwrap_err();
        assert_eq!(
            error.message,
            format!(
                "@variants declare {} combinations, more than the limit of {MAX_VARIANT_COMBINATIONS}; every \
                 combination is analyzed and generated, so reduce the options",
                FIRST_OPTIONS * (second_at_limit + 1)
            )
        );
    }

    #[test]
    fn describes_a_combination() {
        let specs = [spec("order", &["created_at", "email"]), spec("dir", &["asc", "desc"])];
        assert_eq!(describe(&specs, &[1, 0]), "order = email, dir = asc");
    }

    #[test]
    fn a_marker_with_a_bad_name_is_not_a_marker() {
        assert!(marker_ranges("{{1a}} {{a b}} {{a").is_empty());
    }

    #[test]
    fn markers_in_literals_and_comments_do_not_count_as_uses() {
        let specs = [spec("order", &["a", "b"])];
        let sql = "SELECT '{{order}}' AS \"{{order}}\" -- {{order}}\n/* {{order}} */";
        let error = validate_markers(sql, SqlDialect::PostgreSQL, &specs).unwrap_err();
        assert_eq!(
            error.message,
            "@variants order is declared but {{order}} does not appear in the SQL"
        );
    }

    #[test]
    fn markers_in_mysql_backtick_identifiers_are_left_alone() {
        let specs = [spec("col", &["a", "b"])];
        assert_eq!(
            expand("SELECT `{{col}}`, {{col}} FROM t", SqlDialect::MySQL, &specs, &[1]),
            "SELECT `{{col}}`, b FROM t"
        );
    }

    #[test]
    fn splice_hands_each_stretch_between_live_markers_to_plain() {
        let specs = [spec("order", &["a", "b"])];
        let spliced = splice(
            "x '{{order}}' {{order}} y -- {{order}}",
            SqlDialect::PostgreSQL,
            &specs,
            |text| text.to_uppercase(),
            |index| format!("<{index}>"),
        );
        assert_eq!(spliced, "X '{{ORDER}}' <0> Y -- {{ORDER}}");
    }

    #[test]
    fn splice_keeps_an_undeclared_marker_as_text() {
        let specs = [spec("order", &["a", "b"])];
        let spliced = splice(
            "{{other}} {{order}}",
            SqlDialect::PostgreSQL,
            &specs,
            |text| text.to_string(),
            |index| format!("<{index}>"),
        );
        assert_eq!(spliced, "{{other}} <0>");
    }

    #[test]
    fn validate_spec_accepts_numeric_options() {
        assert!(validate_spec(&spec("n", &["10", "100"])).is_ok());
        assert!(validate_spec(&spec("n", &["10", "FETCH FIRST 5"])).is_ok());
        assert!(validate_spec(&spec("n", &["10", "-1"])).is_err());
    }

    #[test]
    fn validate_spec_rejects_what_the_parser_would_reject() {
        let cases = [
            (
                spec("bad name", &["a", "b"]),
                "the name must be an ASCII letter or underscore",
            ),
            (spec("order", &["a"]), "needs at least two options"),
            (spec("order", &["a", "a"]), "option \"a\" is listed twice"),
            (
                spec("order", &["a", "b\"; DROP TABLE users; --"]),
                "option \"b\"; DROP TABLE users; --\" must be plain SQL words",
            ),
            (spec("order", &["a", "b$1"]), "option \"b$1\" must be plain SQL words"),
        ];
        for (candidate, expected) in cases {
            let error = validate_spec(&candidate).unwrap_err();
            assert!(
                error.message.contains(expected),
                "{candidate:?}: {} does not contain {expected:?}",
                error.message
            );
        }
        assert!(validate_spec(&spec("order", &["created_at", "FOR UPDATE", "public.users"])).is_ok());
    }
}
