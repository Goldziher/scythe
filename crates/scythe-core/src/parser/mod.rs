use sqlparser::dialect::PostgreSqlDialect;
use sqlparser::parser::Parser;
use sqlparser::tokenizer::{Token as SqlToken, Tokenizer};

use crate::dialect::SqlDialect;
use crate::errors::ScytheError;
use crate::sql_scan::{LexOptions, SqlSpanKind, Token, TokenKind, code_mask, code_tokens, is_word_byte, tokenize_sql};
use crate::variants::{self, VariantSpec};

#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum QueryCommand {
    One,
    Opt,
    Many,
    #[default]
    Exec,
    ExecResult,
    ExecRows,
    Batch,
    Grouped,
}

impl std::fmt::Display for QueryCommand {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            QueryCommand::One => write!(f, "one"),
            QueryCommand::Opt => write!(f, "opt"),
            QueryCommand::Many => write!(f, "many"),
            QueryCommand::Exec => write!(f, "exec"),
            QueryCommand::ExecResult => write!(f, "exec_result"),
            QueryCommand::ExecRows => write!(f, "exec_rows"),
            QueryCommand::Batch => write!(f, "batch"),
            QueryCommand::Grouped => write!(f, "grouped"),
        }
    }
}

impl QueryCommand {
    fn from_str(s: &str) -> Result<Self, ScytheError> {
        match s {
            "one" => Ok(QueryCommand::One),
            "opt" => Ok(QueryCommand::Opt),
            "many" => Ok(QueryCommand::Many),
            "exec" => Ok(QueryCommand::Exec),
            "exec_result" => Ok(QueryCommand::ExecResult),
            "exec_rows" => Ok(QueryCommand::ExecRows),
            "batch" => Ok(QueryCommand::Batch),
            "grouped" => Ok(QueryCommand::Grouped),
            other => Err(ScytheError::invalid_annotation(format!(
                "invalid @returns value: {other}"
            ))),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct ParamDoc {
    pub name: String,
    pub description: String,
}

/// An explicit `-- @param $N name[: description]` annotation that binds a
/// position number to a human-chosen parameter name, overriding the `pN`
/// fallback name that the analyzer would otherwise infer.
///
/// The positional form (`$N` as first token) is distinct from the existing
/// docs-only `-- @param name: description` form, which is preserved unchanged
/// for backward compatibility.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct PositionalParamDoc {
    /// 1-based parameter position (`$N`).
    pub position: i64,
    /// Caller-chosen name that replaces the `pN` fallback.
    pub name: String,
    /// Optional description (everything after the `:` separator).
    pub description: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct JsonMapping {
    pub column: String,
    pub rust_type: String,
}

/// A custom (non-native) annotation captured verbatim from the SQL source.
///
/// Scythe parses its known annotations (`@name`, `@returns`, `@param`, `@nullable`,
/// `@nonnull`, `@json`, `@optional`, `@group_by`, `@deprecated`, `@type`, `@row`,
/// `@nullable_elements`) into typed fields. `@type`, `@row` and `@nullable_elements` are
/// captured here as custom annotations and applied by the analyzer, rather than adding fields
/// every downstream `Annotations { .. }` literal would have to spell out; [`Annotations::row_name`]
/// reads the validated `@row` value.
/// Any other `-- @<name> <value>` line is captured here as an opaque triple and
/// exposed to crate consumers, who can layer their own annotation vocabulary on
/// top of scythe without coupling scythe to their domain.
///
/// That escape hatch means an unrecognised annotation can never be a hard parse
/// error -- rejecting it outright would break every legitimate consumer-defined
/// annotation (e.g. `@http`, `@http_auth`) alongside the typos it was meant to
/// catch. [`suggested_keyword`](Self::suggested_keyword) is the softer signal:
/// it flags names close enough to a known keyword to plausibly be a typo of it
/// (`@nullible` for `@nullable`, `@optionall` for `@optional`), for a caller to
/// surface as a warning without duplicating scythe's keyword list or edit-distance
/// logic. See #152 -- before this field existed, a misspelled `@nullable` /
/// `@nonnull` / `@optional` was captured here and never inspected by anything,
/// so `scythe generate`, `scythe check` and `scythe lint` all reported success
/// while the override it named was silently discarded.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct CustomAnnotation {
    /// Annotation name, lowercased, without the leading `@` (e.g. `http`, `http_param`).
    pub name: String,
    /// Everything after the name on the line, trimmed. Empty if the annotation had no value.
    pub value: String,
    /// 1-based line number within the query SQL, for diagnostics.
    pub line: usize,
    /// A known annotation keyword within edit distance 2 of `name`, if any -- e.g.
    /// `Some("nullable".to_string())` for `nullible`. `None` when `name` is not close to
    /// any known keyword (the common case: a genuine consumer-defined annotation). An owned
    /// `String` rather than `&'static str` so the type stays trivially `Deserialize` (a
    /// borrowed-forever `&'static str` field cannot round-trip through an arbitrary
    /// deserializer's input lifetime).
    #[cfg_attr(feature = "serde", serde(default))]
    pub suggested_keyword: Option<String>,
}

/// A `-- @allow RULE_ID[,RULE_ID...] reason` suppression read from a query's annotation block.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AllowAnnotation {
    /// The rule ids the annotation names, uppercased, in source order. Empty when the
    /// annotation names none.
    pub rule_ids: Vec<String>,
    /// Why the findings are accepted. Empty when the annotation gives no reason.
    pub reason: String,
    /// 1-based line number within the query SQL, for diagnostics.
    pub line: usize,
}

/// Name of the custom annotation that suppresses rule findings on one query (`-- @allow`).
const ALLOW_ANNOTATION: &str = "allow";

/// The annotation keywords [`parse_query_with_dialect`] recognises natively. Anything else
/// becomes a [`CustomAnnotation`]; [`suggest_known_keyword`] checks a rejected name against
/// this list to flag likely typos.
const KNOWN_ANNOTATION_KEYWORDS: &[&str] = &[
    "name",
    "returns",
    "param",
    "nullable",
    "nonnull",
    "json",
    "deprecated",
    "group_by",
    "optional",
    "type",
    "row",
    "nullable_elements",
];

// Keywords read before the query parser runs (fragment expansion and `@variants`), so a
// misspelling of one is as silent as a misspelled native keyword. They are only typo
// candidates: [`is_known_annotation_keyword`] does not list them. `@end` is left out because
// it is short enough to be within edit distance 2 of unrelated custom names (`id`, `and`).
// The singular or plural of one (`@variant`, `@fragments`, `@includes`) is ordinary vocabulary
// for a custom annotation, so it is never suggested. Neither is a name with another first
// letter (`@exclude`, `@invariants`): a typo rarely changes it, and these are common words.
const STRUCTURAL_KEYWORD_TYPO_CANDIDATES: &[&str] = &["fragment", "include", "variants"];

/// Whether `keyword` (lowercased, without the `@`) is one of the annotation keywords the
/// parser recognises natively, as opposed to a custom annotation.
pub fn is_known_annotation_keyword(keyword: &str) -> bool {
    KNOWN_ANNOTATION_KEYWORDS.contains(&keyword)
}

/// Read a `-- @keyword value` comment line as `(lowercased keyword, trimmed value)`, or `None`
/// for any other line. The one reader of the annotation line shape: the query parser, fragment
/// expansion and the CLI all use it.
pub fn read_annotation(line: &str) -> Option<(String, &str)> {
    let body = line.trim().strip_prefix("--")?.trim_start().strip_prefix('@')?;
    let (keyword, value) = match body.find(char::is_whitespace) {
        Some(position) => (&body[..position], body[position..].trim()),
        None => (body, ""),
    };
    Some((keyword.to_ascii_lowercase(), value))
}

/// Maximum Levenshtein edit distance at which an unrecognised annotation name is flagged as a
/// likely typo of a known keyword. Matches the threshold `scythe-codegen::backend_options` and
/// `scythe-backend::manifest` already use for "did you mean" suggestions on unknown option/type
/// keys -- close enough to catch `nullible` -> `nullable` or `optionall` -> `optional` without
/// false-positiving on a genuinely unrelated custom annotation name.
const ANNOTATION_TYPO_DISTANCE_THRESHOLD: usize = 2;

/// Suggest a known annotation keyword for an unrecognised annotation `name`, if one is within
/// [`ANNOTATION_TYPO_DISTANCE_THRESHOLD`] edits.
///
/// An exact match is never a typo: `@type`, `@row` and `@nullable_elements` are known keywords
/// kept as custom annotations (read by the analyzer), so they must not be flagged as
/// misspellings of themselves.
fn suggest_known_keyword(name: &str) -> Option<&'static str> {
    if KNOWN_ANNOTATION_KEYWORDS.contains(&name) {
        return None;
    }
    let structural = STRUCTURAL_KEYWORD_TYPO_CANDIDATES
        .iter()
        .filter(|&&candidate| !is_number_variant(name, candidate) && name.chars().next() == candidate.chars().next());
    KNOWN_ANNOTATION_KEYWORDS
        .iter()
        .chain(structural)
        .map(|&candidate| (candidate, annotation_levenshtein_distance(name, candidate)))
        .filter(|&(_, distance)| (1..=ANNOTATION_TYPO_DISTANCE_THRESHOLD).contains(&distance))
        .min_by_key(|&(_, distance)| distance)
        .map(|(candidate, _)| candidate)
}

// Whether `name` and `candidate` differ only by a trailing `s` (`variant` / `variants`).
fn is_number_variant(name: &str, candidate: &str) -> bool {
    name.strip_suffix('s').unwrap_or(name) == candidate.strip_suffix('s').unwrap_or(candidate)
}

/// Levenshtein edit distance between two strings, used by [`suggest_known_keyword`].
fn annotation_levenshtein_distance(a: &str, b: &str) -> usize {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();

    let mut prev_row: Vec<usize> = (0..=b.len()).collect();
    let mut curr_row = vec![0usize; b.len() + 1];

    for (i, &char_a) in a.iter().enumerate() {
        curr_row[0] = i + 1;
        for (j, &char_b) in b.iter().enumerate() {
            let substitution_cost = usize::from(char_a != char_b);
            curr_row[j + 1] = (prev_row[j + 1] + 1)
                .min(curr_row[j] + 1)
                .min(prev_row[j] + substitution_cost);
        }
        std::mem::swap(&mut prev_row, &mut curr_row);
    }

    prev_row[b.len()]
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct Annotations {
    pub name: String,
    pub command: QueryCommand,
    pub param_docs: Vec<ParamDoc>,
    pub nullable_overrides: Vec<String>,
    pub nonnull_overrides: Vec<String>,
    pub json_mappings: Vec<JsonMapping>,
    pub deprecated: Option<String>,
    pub optional_params: Vec<String>,
    pub group_by: Option<String>,
    /// Explicit `-- @param $N name[: description]` annotations that override
    /// the inferred or fallback `pN` name for a specific positional parameter.
    #[cfg_attr(feature = "serde", serde(default))]
    pub positional_param_docs: Vec<PositionalParamDoc>,
    /// Annotations scythe does not natively recognise, preserved in source order
    /// for crate consumers to interpret.
    pub custom: Vec<CustomAnnotation>,
}

impl Annotations {
    /// The query's `-- @allow RULE_ID[,RULE_ID...] reason` annotations, in source order.
    ///
    /// The first word is the comma-separated rule id list and the rest of the line is the
    /// reason. Neither is validated here: the lint layer reports an empty id list or reason
    /// and ids that name no rule.
    #[must_use]
    pub fn allows(&self) -> Vec<AllowAnnotation> {
        self.custom
            .iter()
            .filter(|annotation| annotation.name == ALLOW_ANNOTATION)
            .map(|annotation| {
                let (ids, reason) = annotation
                    .value
                    .split_once(char::is_whitespace)
                    .unwrap_or((annotation.value.as_str(), ""));
                AllowAnnotation {
                    rule_ids: ids
                        .split(',')
                        .filter(|id| !id.is_empty())
                        .map(str::to_ascii_uppercase)
                        .collect(),
                    reason: reason.trim().to_string(),
                    line: annotation.line,
                }
            })
            .collect()
    }

    /// The `-- @row <TypeName>` value naming the row type this query returns, if any.
    ///
    /// Queries that declare the same name share one generated row type. The value is
    /// validated as an identifier at parse time, so a `Some` here is always usable as one.
    #[must_use]
    pub fn row_name(&self) -> Option<&str> {
        self.custom
            .iter()
            .find(|annotation| annotation.name == ROW_ANNOTATION)
            .map(|annotation| annotation.value.as_str())
    }
}

/// The marker form of a query that declares `-- @variants`.
///
/// [`Query::sql`] and [`Query::stmt`] hold the first combination, so every
/// consumer that does not care about variants sees an ordinary statement; this
/// keeps what the analyzer needs to analyze every combination and what codegen
/// needs to select among them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VariantTemplate {
    /// The declared variants, in declaration order.
    pub specs: Vec<VariantSpec>,
    /// The query SQL with `{{name}}` markers, as written (before dialect preprocessing).
    pub raw_sql: String,
    /// `raw_sql` as generated code runs it (see [`codegen_sql`]), markers intact.
    pub sql: String,
    /// The dialect `raw_sql` is lexed and parsed under.
    pub dialect: SqlDialect,
}

#[derive(Debug)]
pub struct Query {
    pub name: String,
    pub command: QueryCommand,
    /// The SQL generated code runs; for a variant query, its first combination.
    pub sql: String,
    pub stmt: sqlparser::ast::Statement,
    pub annotations: Annotations,
    /// Set when the query declares `-- @variants`.
    pub variants: Option<VariantTemplate>,
}

/// Name of the custom annotation that names a query's row type (`-- @row UserRow`).
const ROW_ANNOTATION: &str = "row";

/// Reject an annotation value (`@name`, `@row`) that cannot become an identifier in generated
/// code.
///
/// Every backend uses this value verbatim (after case conversion) as the
/// generated function's name or row type name, so anything that is not an
/// identifier produces a file that does not compile -- and says so nowhere.
/// `-- @name` with no value was accepted outright until #174: it emitted
/// `async def (conn):` in Python and collapsed the row type to a bare `Row`
/// that collides with every other unnamed query in the file, at exit code 0.
///
/// The accepted set is deliberately the intersection every target language
/// can spell: an ASCII letter or `_` followed by ASCII letters, digits and
/// `_`. A dot, dash, space or quote in the value is a mistake in every one of
/// them.
///
/// `annotation` is the keyword with its `@` (`"@name"`), and `example` the
/// usage hint shown when the value is missing.
fn validate_identifier_value(annotation: &str, value: &str, example: &str) -> Result<(), ScytheError> {
    if value.is_empty() {
        return Err(ScytheError::invalid_annotation(format!(
            "{annotation} requires a value (e.g. `{example}`)"
        )));
    }

    let mut chars = value.chars();
    let first = chars.next().expect("value is non-empty");
    if !first.is_ascii_alphabetic() && first != '_' {
        return Err(ScytheError::invalid_annotation(format!(
            "{annotation} \"{value}\" must start with an ASCII letter or underscore to be a valid \
             identifier in generated code"
        )));
    }
    if let Some(invalid) = chars.find(|c| !c.is_ascii_alphanumeric() && *c != '_') {
        return Err(ScytheError::invalid_annotation(format!(
            "{annotation} \"{value}\" contains '{invalid}'; only ASCII letters, digits and underscores \
             are valid in generated code"
        )));
    }

    Ok(())
}

fn validate_query_name(name: &str) -> Result<(), ScytheError> {
    validate_identifier_value("@name", name, "-- @name GetUser")
}

/// Validate every `-- @row <TypeName>` annotation against the query's command.
///
/// A row type only exists for `:one`, `:opt` and `:many` (a `:grouped` query declares its own
/// parent/child pair, and `:exec`/`:batch` return no rows), and one query declares at most one,
/// so a second `@row` is an error rather than a silent last-wins.
fn validate_row_annotations(custom: &[CustomAnnotation], command: &QueryCommand) -> Result<(), ScytheError> {
    let mut row_annotations = custom.iter().filter(|annotation| annotation.name == ROW_ANNOTATION);
    let Some(first) = row_annotations.next() else {
        return Ok(());
    };
    if row_annotations.next().is_some() {
        return Err(ScytheError::invalid_annotation(
            "@row may appear at most once per query",
        ));
    }
    validate_identifier_value("@row", &first.value, "-- @row UserRow")?;
    if !matches!(command, QueryCommand::One | QueryCommand::Opt | QueryCommand::Many) {
        return Err(ScytheError::invalid_annotation(format!(
            "@row requires `@returns :one`, `:opt` or `:many` (found `:{command}`): other commands do not \
             return a row type to name"
        )));
    }
    Ok(())
}

/// Parse the value of `@json <target> = <Type>`.
///
/// Fails when the value has no `=`, when either side is empty, or when the type
/// is not a type name (see [`validate_json_type_name`]). The type is checked
/// here, once, so it is a name whatever the target is: a parameter or an
/// output column.
fn parse_json_mapping(value: &str) -> Result<JsonMapping, ScytheError> {
    let shape_error = || ScytheError::invalid_annotation(format!("@json {value}: expected `@json <target> = <Type>`"));
    let (column, rust_type) = value.split_once('=').ok_or_else(shape_error)?;
    let (column, rust_type) = (column.trim(), rust_type.trim());
    if column.is_empty() || rust_type.is_empty() {
        return Err(shape_error());
    }
    validate_json_type_name(column, rust_type)?;
    Ok(JsonMapping {
        column: column.to_string(),
        rust_type: rust_type.to_string(),
    })
}

/// The deepest nesting of generic arguments a `@json` type may have.
const MAX_JSON_TYPE_DEPTH: usize = 64;

/// The prefix of a `json_typed<...>` neutral type, whose argument is a user-written type.
pub const JSON_TYPED_PREFIX: &str = "json_typed<";

/// Whether `type_name` is spelled the way a `@json` type must be (see
/// [`validate_json_type_name`]). A `@type ... = json_typed<...>` argument is only held to
/// this grammar by a backend that has to parse it, such as the TypeScript `json_types_import`.
pub fn is_json_type_name(type_name: &str) -> bool {
    type_expression_rest(type_name, 0) == Some("")
}

/// A `@json` type is written the way the target language spells a type, and
/// pasted into generated code as written, so only that spelling is accepted:
/// identifiers joined by `.` or `::` (`Payload`, `models.Payload`,
/// `crate::models::Payload`), optionally with generic arguments (`Vec<Item>`,
/// `Map<String, Item>`) and `[]` array markers on either side (`Item[]`,
/// `[]Item`). Whitespace other than after a generic argument's comma, and
/// every other punctuation, is rejected.
fn validate_json_type_name(target: &str, type_name: &str) -> Result<(), ScytheError> {
    if is_json_type_name(type_name) {
        return Ok(());
    }
    Err(ScytheError::invalid_annotation(format!(
        "@json {target} = {type_name}: the type must be a type name (identifiers joined by `.` or `::`, with \
         optional generic arguments and `[]` array markers, e.g. `Payload`, `models.Payload`, \
         `crate::models::Payload`, `Vec<Item>`, `Item[]` or `[]Item`)"
    )))
}

/// Consume one type expression from the front of `s` and return what follows
/// it, or `None` when `s` does not start with one:
/// `[]* path [ '<' type { ',' ' '* type } '>' ] []*`. Generic arguments nested
/// deeper than [`MAX_JSON_TYPE_DEPTH`] are not a type, so the recursion is bounded.
fn type_expression_rest(s: &str, depth: usize) -> Option<&str> {
    if depth > MAX_JSON_TYPE_DEPTH {
        return None;
    }
    let mut rest = s;
    while let Some(after) = rest.strip_prefix("[]") {
        rest = after;
    }
    rest = type_path_rest(rest)?;
    if let Some(args) = rest.strip_prefix('<') {
        rest = type_arguments_rest(args, depth + 1)?;
    }
    while let Some(after) = rest.strip_prefix("[]") {
        rest = after;
    }
    Some(rest)
}

/// Consume `ident { ('.' | '::') ident }`.
fn type_path_rest(s: &str) -> Option<&str> {
    let mut rest = identifier_rest(s)?;
    while let Some(after) = rest.strip_prefix("::").or_else(|| rest.strip_prefix('.')) {
        rest = identifier_rest(after)?;
    }
    Some(rest)
}

/// Consume `type { ',' ' '* type } '>'`, the inside of a generic argument list
/// and its closing bracket.
fn type_arguments_rest(s: &str, depth: usize) -> Option<&str> {
    let mut rest = s;
    loop {
        rest = type_expression_rest(rest, depth)?;
        if let Some(after) = rest.strip_prefix('>') {
            return Some(after);
        }
        rest = rest.strip_prefix(',')?.trim_start_matches(' ');
    }
}

/// Consume `[A-Za-z_][A-Za-z0-9_]*`.
fn identifier_rest(s: &str) -> Option<&str> {
    let mut chars = s.char_indices();
    let (_, first) = chars.next()?;
    if !first.is_ascii_alphabetic() && first != '_' {
        return None;
    }
    let end = chars
        .find(|(_, c)| !c.is_ascii_alphanumeric() && *c != '_')
        .map_or(s.len(), |(index, _)| index);
    Some(&s[end..])
}

/// Parse a single annotated SQL query into a `Query` using the PostgreSQL dialect.
pub fn parse_query(query_sql: &str) -> Result<Query, ScytheError> {
    parse_query_with_dialect(query_sql, &SqlDialect::PostgreSQL)
}

/// Parse a single annotated SQL query into a `Query` using the specified dialect.
pub fn parse_query_with_dialect(query_sql: &str, dialect: &SqlDialect) -> Result<Query, ScytheError> {
    let mut name: Option<String> = None;
    let mut command: Option<QueryCommand> = None;
    let mut param_docs = Vec::new();
    let mut positional_param_docs: Vec<PositionalParamDoc> = Vec::new();
    let mut nullable_overrides = Vec::new();
    let mut nonnull_overrides = Vec::new();
    let mut json_mappings = Vec::new();
    let mut deprecated: Option<String> = None;
    let mut optional_params = Vec::new();
    let mut json_errors: Vec<ScytheError> = Vec::new();
    let mut group_by: Option<String> = None;
    let mut custom: Vec<CustomAnnotation> = Vec::new();

    let mut sql_lines = Vec::new();

    let annotations = crate::fragments::live_annotations(query_sql, *dialect);
    for (line_idx, line) in query_sql.lines().enumerate() {
        let line_no = line_idx + 1;
        if let Some((keyword, value)) = annotations.get(line_idx).cloned().flatten() {
            match keyword.as_str() {
                "name" => {
                    name = Some(value.to_string());
                }
                "returns" => {
                    let cmd_str = value.strip_prefix(':').unwrap_or(value);
                    command = Some(QueryCommand::from_str(cmd_str)?);
                }
                "param" => {
                    //   Positional: -- @param $N name[: description]
                    //   Docs-only:  -- @param name[: description]
                    let first_end = value.find(|c: char| c.is_whitespace());
                    let first_token = first_end.map(|p| &value[..p]).unwrap_or(value);

                    if let Some(digits) = first_token.strip_prefix('$')
                        && let Ok(pos) = digits.parse::<i64>()
                        && pos > 0
                    {
                        let rest = first_end.map(|p| value[p..].trim()).unwrap_or("").trim();
                        if !rest.is_empty() {
                            let (param_name, description) = if let Some(colon_pos) = rest.find(':') {
                                (
                                    rest[..colon_pos].trim().to_string(),
                                    rest[colon_pos + 1..].trim().to_string(),
                                )
                            } else {
                                (rest.to_string(), String::new())
                            };
                            if !param_name.is_empty() {
                                positional_param_docs.push(PositionalParamDoc {
                                    position: pos,
                                    name: param_name,
                                    description,
                                });
                            }
                        }
                    } else {
                        if let Some(colon_pos) = value.find(':') {
                            let param_name = value[..colon_pos].trim().to_string();
                            let description = value[colon_pos + 1..].trim().to_string();
                            param_docs.push(ParamDoc {
                                name: param_name,
                                description,
                            });
                        } else {
                            param_docs.push(ParamDoc {
                                name: value.to_string(),
                                description: String::new(),
                            });
                        }
                    }
                }
                "nullable" => {
                    for col in value.split(',') {
                        let col = col.trim();
                        if !col.is_empty() {
                            nullable_overrides.push(col.to_string());
                        }
                    }
                }
                "nonnull" => {
                    for col in value.split(',') {
                        let col = col.trim();
                        if !col.is_empty() {
                            nonnull_overrides.push(col.to_string());
                        }
                    }
                }
                "json" => match parse_json_mapping(value) {
                    Ok(mapping) => json_mappings.push(mapping),
                    Err(error) => json_errors.push(error),
                },
                "deprecated" => {
                    deprecated = Some(value.to_string());
                }
                "group_by" => {
                    group_by = Some(value.to_string());
                }
                "optional" => {
                    for param in value.split(',') {
                        let param = param.trim();
                        if !param.is_empty() {
                            optional_params.push(param.to_string());
                        }
                    }
                }
                other => {
                    custom.push(CustomAnnotation {
                        name: other.to_string(),
                        value: value.to_string(),
                        line: line_no,
                        suggested_keyword: suggest_known_keyword(other).map(str::to_string),
                    });
                }
            }
        } else {
            sql_lines.push(line);
        }
    }

    let name = name.ok_or_else(|| ScytheError::missing_annotation("name"))?;
    validate_query_name(&name)?;
    let command = command.ok_or_else(|| ScytheError::missing_annotation("returns"))?;
    validate_row_annotations(&custom, &command)?;

    if let Some(error) = json_errors.into_iter().next() {
        return Err(error.in_query(&name));
    }

    if command == QueryCommand::Grouped && group_by.is_none() {
        return Err(ScytheError::invalid_annotation(
            "@returns :grouped requires a @group_by annotation (e.g. @group_by users.id)",
        ));
    }

    let sql = sql_lines.join("\n").trim().to_string();

    if sql.is_empty() {
        return Err(ScytheError::syntax("empty SQL body"));
    }

    let variant_specs = variants::parse_specs(&custom).map_err(|error| error.in_query(&name))?;
    variants::validate_markers(&sql, *dialect, &variant_specs).map_err(|error| error.in_query(&name))?;
    let (first_sql, variant_info) = if variant_specs.is_empty() {
        (sql, None)
    } else {
        let parts = variant_template(&name, &command, &optional_params, sql, dialect, variant_specs)?;
        (parts.first_sql, Some(parts.template))
    };

    let (sql, stmt) = parse_sql_statement(&first_sql, dialect)?;

    let annotations = Annotations {
        name: name.clone(),
        command: command.clone(),
        param_docs,
        positional_param_docs,
        nullable_overrides,
        nonnull_overrides,
        json_mappings,
        deprecated,
        optional_params,
        group_by,
        custom,
    };

    Ok(Query {
        name,
        command,
        sql,
        stmt,
        annotations,
        variants: variant_info,
    })
}

/// Rewrite PostgreSQL-only syntax that sqlparser cannot parse into an
/// equivalent form it can, for the parser only. The caller keeps the original
/// SQL for codegen + runtime, where Postgres validates it.
fn preprocess_postgres_sql(sql: &str) -> String {
    rewrite_postgres_row_locks(&strip_conflict_target_where(sql))
}

/// Make the PostgreSQL-only row-lock strengths `FOR NO KEY UPDATE` and
/// `FOR KEY SHARE` readable by sqlparser, which accepts only `FOR UPDATE` and
/// `FOR SHARE`: the leading `NO KEY` / `KEY` words are blanked out. The
/// strengths differ only in which concurrent locks they block, which does not
/// affect result columns or parameters. `OF table`, `NOWAIT` and `SKIP LOCKED`
/// follow the strength and are left untouched.
///
/// Only code is rewritten: the text of string literals, quoted identifiers,
/// comments and dollar-quoted bodies is never touched. Blanking keeps the
/// text's byte length and line breaks, so a byte offset or line found in the
/// result is also valid in `sql`. A column counts characters and a multibyte
/// character in a blanked comment becomes several spaces, so resolve a
/// line/column location against the result, not `sql`. For parsing only:
/// callers keep the original SQL for codegen and runtime.
pub fn rewrite_postgres_row_locks(sql: &str) -> String {
    let mask = code_mask(sql, LexOptions::POSTGRESQL);
    let mut result = String::with_capacity(sql.len());
    let mut last = 0;
    let mut search_from = 0;
    while let Some(rel) = find_keyword(&mask[search_from..], "FOR") {
        let after_for = search_from + rel + "FOR".len();
        search_from = after_for;
        let Some(strength) = row_lock_strength(sql, &mask, after_for) else {
            continue;
        };
        result.push_str(&sql[last..strength.blank.start]);
        for c in sql[strength.blank.clone()].chars() {
            if c.is_ascii_whitespace() {
                result.push(c);
            } else {
                result.push_str(&" ".repeat(c.len_utf8()));
            }
        }
        last = strength.blank.end;
        search_from = strength.end;
    }
    result.push_str(&sql[last..]);
    result
}

/// Make `CREATE TRIGGER ... EXECUTE FUNCTION f('a', 1)` readable by sqlparser,
/// which reads a trigger's arguments as the data types of a function
/// declaration (apache/datafusion-sqlparser-rs#2446): the argument list is
/// blanked out. The arguments are constants handed to the trigger at run time
/// and name no object. A list PostgreSQL would reject is left for the parser.
///
/// Blanking keeps byte offsets and line breaks, as in
/// [`rewrite_postgres_row_locks`].
pub fn rewrite_postgres_trigger_arguments(sql: &str) -> String {
    let tokens = code_tokens(sql, LexOptions::POSTGRESQL);
    let mut result = String::with_capacity(sql.len());
    let mut last = 0;
    for statement in tokens.split(|token| &sql[token.span.clone()] == ";") {
        let Some(arguments) = trigger_arguments(sql, statement) else {
            continue;
        };
        result.push_str(&sql[last..arguments.start]);
        for c in sql[arguments.clone()].chars() {
            if c.is_ascii_whitespace() {
                result.push(c);
            } else {
                result.push_str(&" ".repeat(c.len_utf8()));
            }
        }
        last = arguments.end;
    }
    result.push_str(&sql[last..]);
    result
}

/// The byte range between the parentheses of the function call a
/// `CREATE TRIGGER` statement executes, if it holds valid trigger arguments.
fn trigger_arguments(sql: &str, statement: &[Token]) -> Option<std::ops::Range<usize>> {
    let is = |index: usize, keyword: &str| statement.get(index).is_some_and(|t| t.is_keyword(sql, keyword));
    if !is(0, "CREATE") {
        return None;
    }
    let mut index = if is(1, "OR") && is(2, "REPLACE") { 3 } else { 1 };
    if is(index, "CONSTRAINT") {
        index += 1;
    }
    if !is(index, "TRIGGER") {
        return None;
    }
    let execute =
        (index..statement.len()).find(|&i| is(i, "EXECUTE") && (is(i + 1, "FUNCTION") || is(i + 1, "PROCEDURE")))?;
    let symbol = |token: &Token, symbol: &str| &sql[token.span.clone()] == symbol;
    let open = execute + statement[execute..].iter().position(|t| symbol(t, "("))?;
    let close = open + statement[open..].iter().position(|t| symbol(t, ")"))?;
    let range = statement[open].span.end..statement[close].span.start;
    is_trigger_argument_list(&sql[range.clone()]).then_some(range)
}

/// Whether `list` is a non-empty, comma-separated list of what PostgreSQL's
/// `TriggerFuncArg` accepts: a string, an unsigned number or a bare name.
fn is_trigger_argument_list(list: &str) -> bool {
    let Ok(tokens) = Tokenizer::new(&PostgreSqlDialect {}, list).tokenize() else {
        return false;
    };
    let mut tokens = tokens
        .into_iter()
        .filter(|token| !matches!(token, SqlToken::Whitespace(_)));
    loop {
        let argument = match tokens.next() {
            // A Unicode escape can spell NUL, which PostgreSQL rejects.
            Some(
                SqlToken::SingleQuotedString(value)
                | SqlToken::EscapedStringLiteral(value)
                | SqlToken::UnicodeStringLiteral(value),
            ) => !value.contains('\0'),
            Some(SqlToken::DollarQuotedString(_) | SqlToken::Number(_, false) | SqlToken::Word(_)) => true,
            _ => false,
        };
        match tokens.next() {
            None => return argument,
            Some(SqlToken::Comma) if argument => {}
            Some(_) => return false,
        }
    }
}

/// A row-lock strength found after `FOR`.
struct RowLockStrength {
    /// Range of the words sqlparser does not know (`NO KEY` / `KEY`), up to
    /// the start of the final word.
    blank: std::ops::Range<usize>,
    /// Byte offset just past the final word (`UPDATE` / `SHARE`).
    end: usize,
}

/// If the words after `FOR` (starting at `from`) spell `NO KEY UPDATE` or
/// `KEY SHARE`, locate them. Only whitespace and comments may sit between the
/// words: a literal or quoted identifier there (`FOR NO 'x' KEY UPDATE`) is not
/// a row-lock strength and is left for the parser to reject.
fn row_lock_strength(sql: &str, mask: &str, from: usize) -> Option<RowLockStrength> {
    const STRENGTHS: &[&[&str]] = &[&["NO", "KEY", "UPDATE"], &["KEY", "SHARE"]];
    STRENGTHS.iter().find_map(|words| {
        let mut cursor = from;
        let mut starts = Vec::with_capacity(words.len());
        for word in *words {
            let (start, end) = next_word(mask, cursor)?;
            if holds_literal(sql, cursor, start) || &mask[start..end] != *word {
                return None;
            }
            starts.push(start);
            cursor = end;
        }
        Some(RowLockStrength {
            blank: starts[0]..*starts.last()?,
            end: cursor,
        })
    })
}

/// Whether `sql[from..to]`, which the code mask shows as blank, holds a string
/// literal or quoted identifier rather than only whitespace and comments.
fn holds_literal(sql: &str, from: usize, to: usize) -> bool {
    !code_tokens(&sql[from..to], LexOptions::POSTGRESQL).is_empty()
}

/// Byte range of the next identifier-like word in `mask` at or after `from`,
/// skipping whitespace. `None` if something else comes first.
fn next_word(mask: &str, from: usize) -> Option<(usize, usize)> {
    let bytes = mask.as_bytes();
    let start = from + bytes[from..].iter().take_while(|b| b.is_ascii_whitespace()).count();
    let len = bytes[start..]
        .iter()
        .take_while(|b| b.is_ascii_alphanumeric() || **b == b'_')
        .count();
    (len > 0).then_some((start, start + len))
}

/// Parse `sql` (already preprocessed for `dialect`) into its one statement.
fn parse_single_statement(sql: &str, dialect: &SqlDialect) -> Result<sqlparser::ast::Statement, ScytheError> {
    let parser_dialect = dialect.to_sqlparser_dialect();
    let statements = Parser::parse_sql(parser_dialect.as_ref(), sql)
        .map_err(|e| ScytheError::syntax(format!("syntax error: {}", e)))?;

    if statements.len() == 1 {
        return Ok(statements.into_iter().next().expect("length checked"));
    }
    let mut non_empty = statements
        .into_iter()
        .filter(|s| !matches!(s, sqlparser::ast::Statement::Flush { .. }) && format!("{s}") != "");
    match (non_empty.next(), non_empty.next()) {
        (Some(stmt), None) => Ok(stmt),
        _ => Err(ScytheError::syntax("expected exactly one SQL statement")),
    }
}

/// Parse the SQL text of one query body, as [`parse_query_with_dialect`] does
/// after it has stripped the annotations: the dialect's placeholder and
/// statement preprocessing first, then the parser.
pub(crate) fn parse_statement(sql: &str, dialect: &SqlDialect) -> Result<sqlparser::ast::Statement, ScytheError> {
    let parse_sql = preprocess_for_parse(sql, dialect);
    parse_single_statement(&parse_sql, dialect)
}

// The text handed to the parser: the dialect's placeholder and statement
// preprocessing applied to `sql`.
fn preprocess_for_parse(sql: &str, dialect: &SqlDialect) -> String {
    match dialect {
        SqlDialect::Oracle => preprocess_oracle_sql(sql),
        SqlDialect::MsSql => preprocess_mssql_sql(sql),
        SqlDialect::PostgreSQL => preprocess_postgres_sql(sql),
        _ => sql.to_string(),
    }
}

// A variant query's marker template together with its first combination.
struct VariantParts {
    template: VariantTemplate,
    first_sql: String,
}

// Validate a query's `@variants` against its SQL and build its template.
//
// `:batch` and `:grouped` queries are rejected: a batch replays one statement
// per item and a grouped query folds rows by a fixed column set, and neither
// has a place to choose between statements. `@optional` is rejected too: it
// rewrites predicates of the one statement the analyzer sees, which a
// template whose text differs per combination has no single form of.
fn variant_template(
    query_name: &str,
    command: &QueryCommand,
    optional_params: &[String],
    sql: String,
    dialect: &SqlDialect,
    specs: Vec<VariantSpec>,
) -> Result<VariantParts, ScytheError> {
    if matches!(command, QueryCommand::Batch | QueryCommand::Grouped) {
        return Err(ScytheError::invalid_annotation(format!(
            "@variants cannot be combined with `@returns :{command}`: that command has a single fixed statement"
        ))
        .in_query(query_name));
    }
    if !optional_params.is_empty() {
        return Err(ScytheError::invalid_annotation(
            "@variants cannot be combined with @optional: the optional rewrite is applied to one fixed statement, \
             and a variant query has one statement per combination. Write one query per case instead",
        )
        .in_query(query_name));
    }
    let first_sql = variants::expand(&sql, *dialect, &specs, &vec![0; specs.len()]);
    Ok(VariantParts {
        first_sql,
        template: VariantTemplate {
            sql: codegen_sql(&sql, dialect),
            raw_sql: sql,
            specs,
            dialect: *dialect,
        },
    })
}

/// The SQL text generated code runs: `sql` with the dialect's placeholder
/// syntax normalized (Oracle `:N` and MSSQL `@pN` become `$N`).
pub fn codegen_sql(sql: &str, dialect: &SqlDialect) -> String {
    match dialect {
        SqlDialect::Oracle => preprocess_oracle_sql(sql),
        SqlDialect::MsSql => convert_mssql_placeholders(sql),
        _ => sql.to_string(),
    }
}

/// Parse one SQL statement under `dialect`, returning the SQL text generated
/// code runs (see [`codegen_sql`]) alongside the statement.
///
/// The text handed to sqlparser is not always the codegen text: PostgreSQL's
/// `ON CONFLICT (cols) WHERE ...` and MSSQL's `OUTPUT` clause are lifted out
/// for the parser and stay in the codegen text.
pub fn parse_sql_statement(
    sql: &str,
    dialect: &SqlDialect,
) -> Result<(String, sqlparser::ast::Statement), ScytheError> {
    let stmt = parse_statement(sql, dialect)?;
    Ok((codegen_sql(sql, dialect), stmt))
}

/// Strip the `WHERE …` predicate that PostgreSQL allows between
/// `ON CONFLICT (cols)` and `DO …` (the index-inference form for partial
/// unique indexes). sqlparser-rs through 0.61 does not parse this construct;
/// we lift it out for the parser and let the caller keep the original SQL
/// for codegen + runtime, where Postgres validates it.
fn strip_conflict_target_where(sql: &str) -> String {
    let tokens = code_tokens(sql, LexOptions::POSTGRESQL);
    let is_symbol =
        |token: &Token, symbol: char| token.kind == TokenKind::Symbol && sql[token.span.clone()].starts_with(symbol);
    let mut result = String::with_capacity(sql.len());
    let mut last = 0;
    let mut index = 0;
    while index + 2 < tokens.len() {
        let opens_target = tokens[index].is_keyword(sql, "ON")
            && tokens[index + 1].is_keyword(sql, "CONFLICT")
            && is_symbol(&tokens[index + 2], '(');
        if !opens_target {
            index += 1;
            continue;
        }
        let mut depth = 0i32;
        let mut close = None;
        for (offset, token) in tokens[index + 2..].iter().enumerate() {
            if is_symbol(token, '(') {
                depth += 1;
            } else if is_symbol(token, ')') {
                depth -= 1;
                if depth == 0 {
                    close = Some(index + 2 + offset);
                    break;
                }
            }
        }
        let Some(close) = close else {
            return sql.to_string();
        };
        let where_index = close + 1;
        if tokens
            .get(where_index)
            .is_some_and(|token| token.is_keyword(sql, "WHERE"))
            && let Some(do_offset) = tokens[where_index + 1..]
                .iter()
                .position(|token| token.is_keyword(sql, "DO"))
        {
            let do_index = where_index + 1 + do_offset;
            result.push_str(&sql[last..tokens[where_index].span.start]);
            last = tokens[do_index].span.start;
            index = do_index;
            continue;
        }
        index = where_index;
    }
    result.push_str(&sql[last..]);
    result
}

/// Locate a whitespace-separated keyword in an uppercase haystack. Returns the
/// byte offset of the keyword's start, or None if not found. A match must not
/// touch an identifier byte (`A-Z`, `0-9`, `_`, `$`), so `x_for` and `for$1`
/// do not contain `FOR`.
fn find_keyword(haystack: &str, keyword: &str) -> Option<usize> {
    let bytes = haystack.as_bytes();
    let key = keyword.as_bytes();
    let mut i = 0;
    while i + key.len() <= bytes.len() {
        if &bytes[i..i + key.len()] == key {
            let prev_ok = i == 0 || !is_word_byte(bytes[i - 1]);
            let next = i + key.len();
            let next_ok = next >= bytes.len() || !is_word_byte(bytes[next]);
            if prev_ok && next_ok {
                return Some(i);
            }
        }
        i += 1;
    }
    None
}

/// Preprocess Oracle SQL before parsing:
/// 1. Strip `INTO :N, :N, ...` suffix from `RETURNING ... INTO` clauses.
/// 2. Convert `:N` positional placeholders to `$N`, preserving the declared
///    position (#149).
///
/// `$N`, not bare `?`: collapsing every `:N` to the same `?` spelling
/// discarded which N a repeated (`:1 ... :1`) or out-of-order
/// (`:2` before `:1`) placeholder referred to, so a backend binding by SQL
/// occurrence order could no longer recover the caller's intended argument
/// -- a repeated placeholder produced too few binds (runtime error) and an
/// out-of-order one silently bound the wrong argument to the wrong slot.
/// `$N` is safe to emit here for two independent reasons: sqlparser's
/// tokenizer accepts `$<digits>` as `Token::Placeholder` under the default
/// `Dialect` impl that `OracleDialect` inherits (verified by inspecting
/// `tokenize_dollar_preceded_value` in sqlparser 0.62's `tokenizer.rs`: a
/// `$`-prefixed all-digit run with no following `$` always falls through to
/// `Token::Placeholder(format!("${value}"))`), and the downstream SQL-text
/// pipeline (`rewrite_placeholders_indexed` in scythe-codegen) already
/// treats Oracle and PostgreSQL identically as "`$N`-style" dialects.
fn preprocess_oracle_sql(sql: &str) -> String {
    let sql = strip_returning_into(sql);
    rewrite_placeholders(&sql, SqlDialect::Oracle, oracle_placeholder_prefix)
}

// The length of the `:` before the digits of an Oracle `:N` placeholder at
// the start of `code`, or 0 when `code` does not start one.
fn oracle_placeholder_prefix(code: &[u8]) -> usize {
    match code {
        [b':', digit, ..] if digit.is_ascii_digit() => 1,
        _ => 0,
    }
}

// The length of the `@p` before the digits of an MSSQL `@pN` placeholder at
// the start of `code`, or 0 when `code` does not start one.
fn mssql_placeholder_prefix(code: &[u8]) -> usize {
    match code {
        [b'@', b'p' | b'P', digit, ..] if digit.is_ascii_digit() => 2,
        _ => 0,
    }
}

// Rewrite each positional placeholder in the code of `sql` to `$N`.
// `prefix_len` gives the length of a placeholder's non-digit prefix at a
// position, or 0 when none starts there. Strings, quoted identifiers and
// comments are copied unchanged.
fn rewrite_placeholders(sql: &str, dialect: SqlDialect, prefix_len: fn(&[u8]) -> usize) -> String {
    let mut result = String::with_capacity(sql.len());
    for (kind, text) in tokenize_sql(sql, dialect) {
        if kind != SqlSpanKind::Code {
            result.push_str(&text);
            continue;
        }
        let bytes = text.as_bytes();
        let mut index = 0;
        while index < bytes.len() {
            let prefix = prefix_len(&bytes[index..]);
            if prefix == 0 {
                let next = text[index..].chars().next().map_or(1, char::len_utf8);
                result.push_str(&text[index..index + next]);
                index += next;
                continue;
            }
            result.push('$');
            index += prefix;
            while index < bytes.len() && bytes[index].is_ascii_digit() {
                result.push(bytes[index] as char);
                index += 1;
            }
        }
    }
    result
}

/// Convert MSSQL `@pN` positional placeholders to `$N` (outside string
/// literals), preserving the declared position (#149) instead of collapsing
/// every occurrence to bare `?` -- see [`preprocess_oracle_sql`]'s doc
/// comment for why `$N` and not `?`, and why it is safe to hand sqlparser's
/// `MsSqlDialect` (which, like `OracleDialect`, inherits the default
/// `Dialect::supports_dollar_placeholder` impl that makes `$N` tokenize as
/// `Token::Placeholder`). MsSqlDialect treats bare `@` as an identifier
/// start, so `@p1` would otherwise become an identifier rather than a
/// `Placeholder` token.
fn convert_mssql_placeholders(sql: &str) -> String {
    rewrite_placeholders(sql, SqlDialect::MsSql, mssql_placeholder_prefix)
}

/// Preprocess MSSQL SQL before parsing:
/// 1. Strip `OUTPUT INSERTED.col, ...` clauses and convert to RETURNING
/// 2. Convert `@pN` positional placeholders to `$N` (see
///    [`convert_mssql_placeholders`])
fn preprocess_mssql_sql(sql: &str) -> String {
    let sql = strip_and_convert_mssql_output(sql);
    convert_mssql_placeholders(&sql)
}

/// Strip MSSQL `OUTPUT INSERTED.col1, INSERTED.col2, ...` from INSERT statements
/// and convert it to a `RETURNING col1, col2, ...` clause.
/// The OUTPUT clause appears between the column list and VALUES clause:
///   INSERT INTO table (cols) OUTPUT INSERTED.col1, INSERTED.col2, ... VALUES (...)
/// becomes:
///   INSERT INTO table (cols) VALUES (...) RETURNING col1, col2, ...
fn strip_and_convert_mssql_output(sql: &str) -> String {
    let tokens = code_tokens(sql, LexOptions::for_dialect(&SqlDialect::MsSql));
    let Some(output) = tokens.iter().position(|token| token.is_keyword(sql, "OUTPUT")) else {
        return sql.to_string();
    };
    if !tokens[..output].iter().any(|token| token.is_keyword(sql, "INSERT")) {
        return sql.to_string();
    }
    let Some(values) = tokens[output + 1..]
        .iter()
        .find(|token| token.is_keyword(sql, "VALUES"))
    else {
        return sql.to_string();
    };
    let output_pos = tokens[output].span.start;
    let values_pos = values.span.start;
    let cols = parse_inserted_columns(&sql[tokens[output].span.end..values_pos]);
    if cols.is_empty() {
        return sql.to_string();
    }
    let before_output_sql = sql[..output_pos].trim_end();
    let after_values = sql[values_pos..].trim_end();
    let (values_body, trailing) = match after_values.strip_suffix(';') {
        Some(stripped) => (stripped, ";"),
        None => (after_values, ""),
    };
    format!("{}\n{} RETURNING {}{}", before_output_sql, values_body, cols, trailing)
}

/// Parse INSERTED.col1, INSERTED.col2, ... and extract column names as "col1, col2, ..."
fn parse_inserted_columns(output_str: &str) -> String {
    let mut cols = Vec::new();

    for part in output_str.split(',') {
        let trimmed = part.trim();

        if let Some(after_inserted) = trimmed
            .strip_prefix("INSERTED.")
            .or_else(|| trimmed.strip_prefix("inserted."))
            .or_else(|| trimmed.strip_prefix("INSERTED"))
            .or_else(|| trimmed.strip_prefix("inserted"))
        {
            let col_name = after_inserted.trim().to_string();
            if !col_name.is_empty() {
                cols.push(col_name);
            }
        }
    }

    cols.join(", ")
}

/// Strip the `INTO :N, :N, ...` suffix from an Oracle `RETURNING ... INTO` clause.
fn strip_returning_into(sql: &str) -> String {
    let tokens = code_tokens(sql, LexOptions::for_dialect(&SqlDialect::Oracle));
    let Some(returning) = tokens.iter().rposition(|token| token.is_keyword(sql, "RETURNING")) else {
        return sql.to_string();
    };
    match tokens[returning + 1..]
        .iter()
        .find(|token| token.is_keyword(sql, "INTO"))
    {
        Some(into) => sql[..into.span.start].trim_end().to_string(),
        None => sql.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::errors::ErrorCode;

    fn parse(sql: &str) -> Result<Query, ScytheError> {
        parse_query(sql)
    }

    #[test]
    fn read_annotation_splits_keyword_and_value() {
        let cases = [
            ("-- @name GetUsers", Some(("name", "GetUsers"))),
            ("   --   @Returns   :many  ", Some(("returns", ":many"))),
            ("-- @end", Some(("end", ""))),
            ("-- @param $1 id: the id", Some(("param", "$1 id: the id"))),
            ("-- plain comment", None),
            ("SELECT 1 -- @name X", None),
        ];
        for (line, expected) in cases {
            let expected = expected.map(|(keyword, value)| (keyword.to_string(), value));
            assert_eq!(read_annotation(line), expected, "{line}");
        }
    }

    #[test]
    fn known_annotation_keywords_exclude_custom_ones() {
        for keyword in ["name", "returns", "param", "optional", "type", "nullable_elements"] {
            assert!(is_known_annotation_keyword(keyword), "{keyword}");
        }
        for keyword in ["http", "variants", "fragment", "include", "end", "Name"] {
            assert!(!is_known_annotation_keyword(keyword), "{keyword}");
        }
    }

    #[test]
    fn misspelled_structural_keywords_get_a_suggestion() {
        let cases = [
            ("inlcude", Some("include")),
            ("varients", Some("variants")),
            ("fragmnt", Some("fragment")),
            ("include", None),
            ("variants", None),
            ("fragment", None),
            ("variant", None),
            ("fragments", None),
            ("includes", None),
            ("exclude", None),
            ("invariants", None),
        ];
        for (name, expected) in cases {
            assert_eq!(suggest_known_keyword(name), expected, "{name}");
        }
    }

    #[test]
    fn test_basic_parse() {
        let input = "-- @name GetUsers\n-- @returns :many\nSELECT * FROM users;";
        let q = parse(input).unwrap();
        assert_eq!(q.name, "GetUsers");
        assert_eq!(q.command, QueryCommand::Many);
        assert!(q.sql.contains("SELECT"));
    }

    #[test]
    fn test_all_command_types() {
        let cases = vec![
            (":one", QueryCommand::One),
            (":many", QueryCommand::Many),
            (":exec", QueryCommand::Exec),
            (":exec_result", QueryCommand::ExecResult),
            (":exec_rows", QueryCommand::ExecRows),
        ];
        for (tag, expected) in cases {
            let input = format!("-- @name Q\n-- @returns {}\nSELECT 1", tag);
            let q = parse(&input).unwrap();
            assert_eq!(q.command, expected, "failed for {}", tag);
        }
    }

    #[test]
    fn test_case_insensitive_keywords() {
        let input = "-- @Name GetUsers\n-- @RETURNS :many\nSELECT 1";
        let q = parse(input).unwrap();
        assert_eq!(q.name, "GetUsers");
        assert_eq!(q.command, QueryCommand::Many);
    }

    #[test]
    fn test_missing_name_errors() {
        let input = "-- @returns :many\nSELECT 1";
        let err = parse(input).unwrap_err();
        assert_eq!(err.code, ErrorCode::MissingAnnotation);
        assert!(err.message.contains("name"));
    }

    #[test]
    fn test_missing_returns_errors() {
        let input = "-- @name Foo\nSELECT 1";
        let err = parse(input).unwrap_err();
        assert_eq!(err.code, ErrorCode::MissingAnnotation);
        assert!(err.message.contains("returns"));
    }

    #[test]
    fn test_invalid_returns_value() {
        let input = "-- @name Foo\n-- @returns :invalid\nSELECT 1";
        let err = parse(input).unwrap_err();
        assert_eq!(err.code, ErrorCode::InvalidAnnotation);
    }

    /// Inverted with #174: this used to assert that `-- @name` with no value
    /// parses to an empty name, which generated `async def (conn):` and a
    /// bare `Row` type at exit 0.
    #[test]
    fn test_empty_name_value_is_rejected() {
        let input = "-- @name\n-- @returns :one\nSELECT 1";
        let err = parse(input).unwrap_err();
        assert_eq!(err.code, ErrorCode::InvalidAnnotation);
        assert!(
            err.message.contains("@name requires a value"),
            "message must say what is missing; got: {}",
            err.message
        );
    }

    #[test]
    fn test_name_value_that_is_not_an_identifier_is_rejected() {
        for bad in ["Get User", "get-user", "users.get", "2fast", "\"GetUser\""] {
            let input = format!("-- @name {bad}\n-- @returns :one\nSELECT 1");
            let err = parse(&input).unwrap_err();
            assert_eq!(
                err.code,
                ErrorCode::InvalidAnnotation,
                "@name \"{bad}\" must be rejected"
            );
        }
    }

    #[test]
    fn test_identifier_name_values_are_accepted() {
        for good in ["GetUser", "get_user", "_private", "Query2"] {
            let input = format!("-- @name {good}\n-- @returns :one\nSELECT 1");
            let query = parse(&input).unwrap_or_else(|e| panic!("@name \"{good}\" must parse; got: {e}"));
            assert_eq!(query.name, good);
        }
    }

    #[test]
    fn test_param_annotation() {
        let input = "-- @name Foo\n-- @returns :one\n-- @param id: the user ID\nSELECT 1";
        let q = parse(input).unwrap();
        assert_eq!(q.annotations.param_docs.len(), 1);
        assert_eq!(q.annotations.param_docs[0].name, "id");
        assert_eq!(q.annotations.param_docs[0].description, "the user ID");
    }

    #[test]
    fn test_param_no_description() {
        let input = "-- @name Foo\n-- @returns :one\n-- @param id\nSELECT 1";
        let q = parse(input).unwrap();
        assert_eq!(q.annotations.param_docs.len(), 1);
        assert_eq!(q.annotations.param_docs[0].name, "id");
        assert_eq!(q.annotations.param_docs[0].description, "");
    }

    #[test]
    fn test_nullable_annotation() {
        let input = "-- @name Foo\n-- @returns :one\n-- @nullable col1, col2\nSELECT 1";
        let q = parse(input).unwrap();
        assert_eq!(q.annotations.nullable_overrides, vec!["col1", "col2"]);
    }

    #[test]
    fn test_nonnull_annotation() {
        let input = "-- @name Foo\n-- @returns :one\n-- @nonnull col1\nSELECT 1";
        let q = parse(input).unwrap();
        assert_eq!(q.annotations.nonnull_overrides, vec!["col1"]);
    }

    #[test]
    fn test_json_annotation() {
        let input = "-- @name Foo\n-- @returns :one\n-- @json data = EventData\nSELECT 1";
        let q = parse(input).unwrap();
        assert_eq!(q.annotations.json_mappings.len(), 1);
        assert_eq!(q.annotations.json_mappings[0].column, "data");
        assert_eq!(q.annotations.json_mappings[0].rust_type, "EventData");
    }

    #[test]
    fn allows_reads_rule_ids_and_reason() {
        let input = "-- @name Foo\n-- @returns :one\n-- @allow sc-mig01 reviewed by the team\n\
                     -- @allow SC-S02 second reason\nSELECT 1";
        let query = parse_query(input).unwrap();

        let allows = query.annotations.allows();

        assert_eq!(allows.len(), 2);
        assert_eq!(allows[0].rule_ids, ["SC-MIG01"]);
        assert_eq!(allows[0].reason, "reviewed by the team");
        assert_eq!(allows[1].rule_ids, ["SC-S02"]);
        assert_eq!(allows[1].reason, "second reason");
    }

    #[test]
    fn allows_splits_a_comma_separated_id_list() {
        let input = "-- @name Foo\n-- @returns :one\n-- @allow SC-MIG01,sc-s01,,SC-S02 some reason\nSELECT 1";
        let query = parse_query(input).unwrap();

        let allows = query.annotations.allows();

        assert_eq!(allows[0].rule_ids, ["SC-MIG01", "SC-S01", "SC-S02"]);
        assert_eq!(allows[0].reason, "some reason");
        assert_eq!(allows[0].line, 3);
    }

    #[test]
    fn allows_leaves_a_missing_reason_or_id_empty() {
        let input = "-- @name Foo\n-- @returns :one\n-- @allow SC-S01\n-- @allow\nSELECT 1";
        let query = parse_query(input).unwrap();

        let allows = query.annotations.allows();

        assert_eq!(allows[0].rule_ids, ["SC-S01"]);
        assert_eq!(allows[0].reason, "");
        assert!(allows[1].rule_ids.is_empty());
        assert_eq!(allows[1].reason, "");
    }

    #[test]
    fn allows_is_empty_without_an_allow_annotation() {
        let query = parse_query("-- @name Foo\n-- @returns :one\n-- @http GET /foo\nSELECT 1").unwrap();

        assert!(query.annotations.allows().is_empty());
    }

    #[test]
    fn test_custom_annotations_captured() {
        let input = "-- @name GetUser
-- @returns :one
-- @http GET /users/{id}
-- @http_auth bearer:jwt
-- @http_status 200,404
SELECT id FROM users WHERE id = $1";
        let q = parse(input).unwrap();
        assert_eq!(q.annotations.custom.len(), 3);
        assert_eq!(q.annotations.custom[0].name, "http");
        assert_eq!(q.annotations.custom[0].value, "GET /users/{id}");
        assert_eq!(q.annotations.custom[0].line, 3);
        assert_eq!(q.annotations.custom[1].name, "http_auth");
        assert_eq!(q.annotations.custom[1].value, "bearer:jwt");
        assert_eq!(q.annotations.custom[1].line, 4);
        assert_eq!(q.annotations.custom[2].name, "http_status");
        assert_eq!(q.annotations.custom[2].value, "200,404");
        assert_eq!(q.annotations.custom[2].line, 5);
    }

    #[test]
    fn test_custom_annotation_without_value() {
        let input = "-- @name GetUser
-- @returns :one
-- @http_internal
SELECT 1";
        let q = parse(input).unwrap();
        assert_eq!(q.annotations.custom.len(), 1);
        assert_eq!(q.annotations.custom[0].name, "http_internal");
        assert_eq!(q.annotations.custom[0].value, "");
    }

    #[cfg(feature = "serde")]
    #[test]
    fn test_custom_annotation_serde_round_trip() {
        let original = CustomAnnotation {
            name: "http".to_string(),
            value: "GET /users/{id}".to_string(),
            line: 7,
            suggested_keyword: None,
        };
        let json = serde_json::to_string(&original).unwrap();
        let back: CustomAnnotation = serde_json::from_str(&json).unwrap();
        assert_eq!(back, original);
    }

    #[test]
    fn test_custom_annotation_name_lowercased() {
        let input = "-- @name GetUser
-- @returns :one
-- @HTTP_Auth Bearer
SELECT 1";
        let q = parse(input).unwrap();
        assert_eq!(q.annotations.custom.len(), 1);
        assert_eq!(q.annotations.custom[0].name, "http_auth");
        assert_eq!(q.annotations.custom[0].value, "Bearer");
    }

    /// Regression for #152: a misspelled `@nullable` / `@nonnull` / `@optional` used to be
    /// captured as an opaque `CustomAnnotation` that nothing ever inspected -- `scythe generate`,
    /// `scythe check` and `scythe lint` all reported success while the nullability override the
    /// user wrote never took effect. `suggested_keyword` must name the intended keyword so a
    /// caller can turn this into a warning instead of silence.
    #[test]
    fn test_typo_annotation_suggests_known_keyword() {
        let input = "-- @name GetUser
-- @returns :one
-- @nullible email
-- @optionall email
-- @nonull name
SELECT id, name, email FROM users WHERE id = $1";
        let q = parse(input).unwrap();
        assert_eq!(q.annotations.custom.len(), 3);
        assert_eq!(q.annotations.custom[0].name, "nullible");
        assert_eq!(q.annotations.custom[0].suggested_keyword.as_deref(), Some("nullable"));
        assert_eq!(q.annotations.custom[1].name, "optionall");
        assert_eq!(q.annotations.custom[1].suggested_keyword.as_deref(), Some("optional"));
        assert_eq!(q.annotations.custom[2].name, "nonull");
        assert_eq!(q.annotations.custom[2].suggested_keyword.as_deref(), Some("nonnull"));

        // The override itself must NOT have silently applied under its misspelled name --
        // otherwise the typo would behave identically to the real keyword and there would be
        // nothing to warn about.
        assert!(q.annotations.nullable_overrides.is_empty());
        assert!(q.annotations.optional_params.is_empty());
        assert!(q.annotations.nonnull_overrides.is_empty());
    }

    /// A misspelled `@include` or `@variants` survives expansion as a custom annotation, so it
    /// must carry a suggestion for the lint warning.
    #[test]
    fn test_misspelled_structural_annotations_are_flagged() {
        let input = "-- @name GetUser
-- @returns :one
-- @inlcude visible
-- @varients order = a | b
SELECT id FROM users";
        let q = parse(input).unwrap();
        let suggestions: Vec<(&str, Option<&str>)> = q
            .annotations
            .custom
            .iter()
            .map(|annotation| (annotation.name.as_str(), annotation.suggested_keyword.as_deref()))
            .collect();
        assert_eq!(
            suggestions,
            vec![("inlcude", Some("include")), ("varients", Some("variants"))]
        );
    }

    /// A genuinely consumer-defined annotation vocabulary (`@http`, `@http_auth`, ...) must not
    /// be flagged -- `suggested_keyword` is a typo signal, not a closed-vocabulary rejection; see
    /// the `CustomAnnotation` doc comment for why an unrecognised annotation is never a hard
    /// error.
    #[test]
    fn test_custom_annotation_far_from_any_keyword_has_no_suggestion() {
        let input = "-- @name GetUser
-- @returns :one
-- @http GET /users/{id}
-- @http_auth bearer:jwt
-- @http_status 200,404
SELECT id FROM users WHERE id = $1";
        let q = parse(input).unwrap();
        assert_eq!(q.annotations.custom.len(), 3);
        for annotation in &q.annotations.custom {
            assert_eq!(
                annotation.suggested_keyword, None,
                "{:?} must not be flagged as a typo of a known keyword",
                annotation.name
            );
        }
    }

    /// `@type` and `@nullable_elements` are read from the custom-annotation list, so they are
    /// known keywords that never reach a native match arm. They must not be flagged as a
    /// misspelling of themselves, while a near miss still is.
    #[test]
    fn test_known_custom_keywords_are_not_flagged_as_typos() {
        let input = "-- @name GetUser
-- @returns :one
-- @type id = int64
-- @nullable_elements ids
-- @nullable_element ids
-- @types id = int64
SELECT id FROM users WHERE id = $1";
        let q = parse(input).unwrap();
        let suggestions: Vec<(&str, Option<&str>)> = q
            .annotations
            .custom
            .iter()
            .map(|annotation| (annotation.name.as_str(), annotation.suggested_keyword.as_deref()))
            .collect();
        assert_eq!(
            suggestions,
            vec![
                ("type", None),
                ("nullable_elements", None),
                ("nullable_element", Some("nullable_elements")),
                ("types", Some("type")),
            ]
        );
    }

    /// `@json` without `<target> = <Type>` used to be dropped silently.
    #[test]
    fn test_malformed_json_annotation_is_rejected() {
        for value in ["", "data", "data =", "= EventData", " = "] {
            let input = format!("-- @name Foo\n-- @returns :one\n-- @json {value}\nSELECT 1");
            let error = parse(&input).expect_err(value);
            assert_eq!(error.code, ErrorCode::InvalidAnnotation, "{value:?}: {error}");
            assert!(
                error.to_string().contains("query \"Foo\": @json")
                    && error.to_string().contains("expected `@json <target> = <Type>`"),
                "{value:?}: {error}"
            );
        }
    }

    /// The type of `@json` is checked once, at parse time, whatever the target
    /// is: an output column (`data`) or a parameter (`$1`).
    #[test]
    fn test_json_type_that_is_not_a_type_name_is_rejected_for_every_target() {
        for target in ["data", "$1"] {
            for invalid in [
                "Foo Bar",
                "Foo<",
                "Foo<>",
                "Foo<Bar",
                "Foo>",
                "Foo<Bar>>",
                "Foo<Bar Baz>",
                "Foo<,Bar>",
                "Foo<Bar,>",
                "Foo); drop(",
                "2Foo",
                "Foo.",
                ".Foo",
                "Foo..Bar",
                "Foo::",
                "Foo:Bar",
                "Foo-Bar",
                "Foo[",
                "Foo[]]",
                "Foo[0]",
                "Foo<Bar>Baz",
                "Foo'Bar",
                "Fo\u{f6}",
            ] {
                let input = format!("-- @name Foo\n-- @returns :one\n-- @json {target} = {invalid}\nSELECT 1");
                let error = parse(&input).expect_err(&input);
                assert_eq!(error.code, ErrorCode::InvalidAnnotation, "{input:?}: {error}");
                assert_eq!(
                    error.to_string(),
                    format!(
                        "INVALID_ANNOTATION: query \"Foo\": @json {target} = {invalid}: the type must be a type \
                         name (identifiers joined by `.` or `::`, with optional generic arguments and `[]` array \
                         markers, e.g. `Payload`, `models.Payload`, `crate::models::Payload`, `Vec<Item>`, \
                         `Item[]` or `[]Item`)"
                    ),
                    "{input:?}"
                );
            }
        }
    }

    #[test]
    fn test_json_type_nested_deeper_than_the_limit_is_rejected_without_overflowing_the_stack() {
        let deep = "A<".repeat(200_000);
        let unbalanced = deep.clone();
        let balanced = format!("{}A{}", "A<".repeat(200_000), ">".repeat(200_000));
        let results = std::thread::Builder::new()
            .stack_size(256 * 1024)
            .spawn(move || (is_json_type_name(&unbalanced), is_json_type_name(&balanced)))
            .unwrap()
            .join()
            .expect("the grammar check must not overflow a small stack");
        assert_eq!(results, (false, false));

        let input = format!("-- @name Foo\n-- @returns :one\n-- @json data = {deep}\nSELECT 1");
        let error = parse(&input).expect_err("a type nested this deep is not a type name");
        assert_eq!(error.code, ErrorCode::InvalidAnnotation);
    }

    #[test]
    fn test_json_type_nested_within_the_limit_is_accepted() {
        let nested = format!(
            "{}A{}",
            "A<".repeat(MAX_JSON_TYPE_DEPTH),
            ">".repeat(MAX_JSON_TYPE_DEPTH)
        );
        assert!(is_json_type_name(&nested));
        let too_deep = format!(
            "{}A{}",
            "A<".repeat(MAX_JSON_TYPE_DEPTH + 1),
            ">".repeat(MAX_JSON_TYPE_DEPTH + 1)
        );
        assert!(!is_json_type_name(&too_deep));
    }

    #[test]
    fn test_json_type_that_is_a_type_name_is_accepted() {
        for valid in [
            "Payload",
            "payload",
            "_Payload",
            "Payload2",
            "models.Payload",
            "a.b.C",
            "crate::models::Payload",
            "Vec<Item>",
            "Option<Vec<Item>>",
            "HashMap<String, Item>",
            "HashMap<String,Item>",
            "Map<string, models.Item>",
            "std::collections::HashMap<String, Vec<Item>>",
            "Item[]",
            "Item[][]",
            "[]Item",
            "[][]Item",
            "[]models.Item",
            "Array<Item>[]",
        ] {
            let input = format!("-- @name Foo\n-- @returns :one\n-- @json data = {valid}\nSELECT 1");
            let q = parse(&input).expect(valid);
            assert_eq!(q.annotations.json_mappings.len(), 1, "{valid}");
            assert_eq!(q.annotations.json_mappings[0].rust_type, valid);
        }
    }

    // ---- @param positional form ----

    #[test]
    fn test_positional_param_basic() {
        let input = "-- @name Foo\n-- @returns :one\n-- @param $1 user_id\nSELECT 1";
        let q = parse(input).unwrap();
        assert_eq!(q.annotations.positional_param_docs.len(), 1);
        assert_eq!(q.annotations.positional_param_docs[0].position, 1);
        assert_eq!(q.annotations.positional_param_docs[0].name, "user_id");
        assert_eq!(q.annotations.positional_param_docs[0].description, "");
        assert_eq!(q.annotations.param_docs.len(), 0);
    }

    #[test]
    fn test_positional_param_with_description() {
        let input = "-- @name Foo\n-- @returns :one\n-- @param $4 bucket: time bucket as text\nSELECT 1";
        let q = parse(input).unwrap();
        assert_eq!(q.annotations.positional_param_docs.len(), 1);
        assert_eq!(q.annotations.positional_param_docs[0].position, 4);
        assert_eq!(q.annotations.positional_param_docs[0].name, "bucket");
        assert_eq!(
            q.annotations.positional_param_docs[0].description,
            "time bucket as text"
        );
    }

    #[test]
    fn test_positional_param_does_not_affect_docs_only_param() {
        let input = "-- @name Foo\n-- @returns :one\n-- @param id: the user ID\n-- @param $2 name\nSELECT 1";
        let q = parse(input).unwrap();
        assert_eq!(q.annotations.param_docs.len(), 1);
        assert_eq!(q.annotations.param_docs[0].name, "id");
        assert_eq!(q.annotations.positional_param_docs.len(), 1);
        assert_eq!(q.annotations.positional_param_docs[0].position, 2);
        assert_eq!(q.annotations.positional_param_docs[0].name, "name");
    }

    #[test]
    fn test_positional_param_multiple() {
        let input =
            "-- @name Foo\n-- @returns :one\n-- @param $1 start_date: start\n-- @param $2 end_date: end\nSELECT 1";
        let q = parse(input).unwrap();
        assert_eq!(q.annotations.positional_param_docs.len(), 2);
        assert_eq!(q.annotations.positional_param_docs[0].position, 1);
        assert_eq!(q.annotations.positional_param_docs[0].name, "start_date");
        assert_eq!(q.annotations.positional_param_docs[1].position, 2);
        assert_eq!(q.annotations.positional_param_docs[1].name, "end_date");
    }

    #[test]
    fn test_deprecated_annotation() {
        let input = "-- @name Foo\n-- @returns :one\n-- @deprecated Use V2\nSELECT 1";
        let q = parse(input).unwrap();
        assert_eq!(q.annotations.deprecated, Some("Use V2".to_string()));
    }

    #[test]
    fn test_sql_syntax_error() {
        let input = "-- @name Foo\n-- @returns :one\nSELCT * FROM users";
        let err = parse(input).unwrap_err();
        assert_eq!(err.code, ErrorCode::SyntaxError);
    }

    #[test]
    fn test_trailing_semicolon() {
        let input = "-- @name Foo\n-- @returns :one\nSELECT 1;";
        let q = parse(input).unwrap();
        assert_eq!(q.name, "Foo");
    }

    #[test]
    fn test_multiple_statements_error() {
        let input = "-- @name Foo\n-- @returns :one\nSELECT 1; SELECT 2;";
        let err = parse(input).unwrap_err();
        assert_eq!(err.code, ErrorCode::SyntaxError);
    }

    #[test]
    fn test_sql_preserved_without_annotations() {
        let input = "-- @name Foo\n-- @returns :one\nSELECT id, name FROM users WHERE id = $1";
        let q = parse(input).unwrap();
        assert_eq!(q.sql, "SELECT id, name FROM users WHERE id = $1");
    }

    /// End-to-end confirmation for #149: sqlparser must actually accept the
    /// `$N` spelling `preprocess_oracle_sql`/`convert_mssql_placeholders` now
    /// emit under `OracleDialect`/`MsSqlDialect` -- not just produce text that
    /// looks plausible. An out-of-order `:2 ... :1` (Oracle) / `@p2 ... @p1`
    /// (MSSQL) proves the position survives into `Query.sql` unrenumbered,
    /// which is what lets a codegen backend bind by occurrence instead of by
    /// declaration order.
    #[test]
    fn test_oracle_out_of_order_placeholders_parse_and_preserve_position_in_sql() {
        let input = "-- @name Foo\n-- @returns :one\nSELECT * FROM users WHERE b = :2 AND a = :1";
        let q = parse_query_with_dialect(input, &SqlDialect::Oracle).unwrap();
        assert_eq!(q.sql, "SELECT * FROM users WHERE b = $2 AND a = $1");
    }

    #[test]
    fn test_mssql_out_of_order_placeholders_parse_and_preserve_position_in_sql() {
        let input = "-- @name Foo\n-- @returns :one\nSELECT * FROM users WHERE b = @p2 AND a = @p1";
        let q = parse_query_with_dialect(input, &SqlDialect::MsSql).unwrap();
        assert_eq!(q.sql, "SELECT * FROM users WHERE b = $2 AND a = $1");
    }

    #[test]
    fn test_returns_without_colon_prefix() {
        let input = "-- @name Foo\n-- @returns many\nSELECT 1";
        let q = parse(input).unwrap();
        assert_eq!(q.command, QueryCommand::Many);
    }

    #[test]
    fn test_batch_command() {
        let input = "-- @name Foo\n-- @returns :batch\nSELECT 1";
        let q = parse(input).unwrap();
        assert_eq!(q.command, QueryCommand::Batch);
    }

    #[test]
    fn test_grouped_command_with_group_by() {
        let input = "-- @name GetUsersWithOrders\n-- @returns :grouped\n-- @group_by users.id\nSELECT u.id, u.name FROM users u JOIN orders o ON o.user_id = u.id";
        let q = parse(input).unwrap();
        assert_eq!(q.command, QueryCommand::Grouped);
        assert_eq!(q.annotations.group_by, Some("users.id".to_string()));
    }

    #[test]
    fn test_grouped_command_without_group_by_errors() {
        let input = "-- @name Foo\n-- @returns :grouped\nSELECT 1";
        let err = parse(input).unwrap_err();
        assert_eq!(err.code, ErrorCode::InvalidAnnotation);
        assert!(err.message.contains("@group_by"));
    }

    #[test]
    fn test_group_by_without_grouped_is_ignored() {
        let input = "-- @name Foo\n-- @returns :many\n-- @group_by users.id\nSELECT 1";
        let q = parse(input).unwrap();
        assert_eq!(q.command, QueryCommand::Many);
        assert_eq!(q.annotations.group_by, Some("users.id".to_string()));
    }

    #[test]
    fn test_row_annotation_names_the_row_type() {
        for command in ["one", "opt", "many"] {
            let input = format!("-- @name GetUser\n-- @returns :{command}\n-- @row UserRow\nSELECT id FROM users");
            let q = parse(&input).unwrap_or_else(|e| panic!("@row with :{command} must parse; got: {e}"));
            assert_eq!(q.annotations.row_name(), Some("UserRow"), "command :{command}");
        }
    }

    #[test]
    fn test_row_name_is_none_without_the_annotation() {
        let q = parse("-- @name GetUser\n-- @returns :one\nSELECT id FROM users").unwrap();
        assert_eq!(q.annotations.row_name(), None);
    }

    #[test]
    fn test_row_annotation_is_not_flagged_as_a_typo() {
        let q = parse("-- @name GetUser\n-- @returns :one\n-- @row UserRow\nSELECT id FROM users").unwrap();
        assert_eq!(q.annotations.custom.len(), 1);
        assert_eq!(q.annotations.custom[0].suggested_keyword, None);
    }

    #[test]
    fn test_row_annotation_typo_suggests_row() {
        let q = parse("-- @name GetUser\n-- @returns :one\n-- @rows UserRow\nSELECT id FROM users").unwrap();
        assert_eq!(q.annotations.custom[0].suggested_keyword.as_deref(), Some("row"));
        assert_eq!(q.annotations.row_name(), None);
    }

    #[test]
    fn test_invalid_row_annotations_are_rejected() {
        let cases = [
            ("-- @returns :one\n-- @row", "@row requires a value"),
            (
                "-- @returns :one\n-- @row 1User",
                "@row \"1User\" must start with an ASCII letter",
            ),
            ("-- @returns :one\n-- @row User-Row", "@row \"User-Row\" contains '-'"),
            ("-- @returns :one\n-- @row A\n-- @row B", "@row may appear at most once"),
            ("-- @returns :exec\n-- @row UserRow", "@row requires `@returns :one`"),
            ("-- @returns :batch\n-- @row UserRow", "@row requires `@returns :one`"),
        ];
        for (annotations, expected) in cases {
            let input = format!("-- @name GetUser\n{annotations}\nSELECT id FROM users");
            let err = parse(&input).expect_err("an invalid @row must be rejected");
            assert_eq!(err.code, ErrorCode::InvalidAnnotation, "{annotations}");
            assert!(err.message.contains(expected), "{annotations}: got {}", err.message);
        }
    }

    #[test]
    fn test_row_annotation_rejects_grouped_queries() {
        let input = "-- @name Foo\n-- @returns :grouped\n-- @group_by users.id\n-- @row UserRow\nSELECT 1";
        let err = parse(input).expect_err("@row on :grouped must be rejected");
        assert_eq!(err.code, ErrorCode::InvalidAnnotation);
        assert!(err.message.contains("@row requires"), "got {}", err.message);
    }

    #[test]
    fn test_preprocess_postgres_strips_partial_index_where() {
        let sql = "INSERT INTO billing_events (project_id, stripe_event_id) \
                   VALUES ($1, $2) \
                   ON CONFLICT (stripe_event_id) WHERE stripe_event_id IS NOT NULL DO NOTHING";
        let cleaned = preprocess_postgres_sql(sql);
        assert!(
            !cleaned.to_uppercase().contains("WHERE STRIPE_EVENT_ID IS NOT NULL"),
            "WHERE clause must be stripped between ON CONFLICT cols and DO; got: {cleaned}"
        );
        assert!(
            cleaned
                .to_uppercase()
                .contains("ON CONFLICT (STRIPE_EVENT_ID) DO NOTHING")
        );
        sqlparser::parser::Parser::parse_sql(&sqlparser::dialect::PostgreSqlDialect {}, &cleaned)
            .expect("cleaned SQL should parse");
    }

    #[test]
    fn test_preprocess_postgres_no_op_when_no_partial_clause() {
        let sql = "INSERT INTO t (a) VALUES ($1) ON CONFLICT (a) DO UPDATE SET a = EXCLUDED.a";
        assert_eq!(preprocess_postgres_sql(sql), sql);
    }

    #[test]
    fn test_preprocess_postgres_leaves_on_conflict_on_constraint_alone() {
        let sql = "INSERT INTO t (a) VALUES ($1) ON CONFLICT ON CONSTRAINT t_a_uidx DO NOTHING";
        assert_eq!(preprocess_postgres_sql(sql), sql);
    }

    #[test]
    fn test_preprocess_postgres_handles_compound_index_cols() {
        let sql = "INSERT INTO t (a, b) VALUES ($1, $2) \
                   ON CONFLICT (a, b) WHERE a IS NOT NULL AND b > 0 DO UPDATE SET b = EXCLUDED.b";
        let cleaned = preprocess_postgres_sql(sql);
        assert!(cleaned.to_uppercase().contains("ON CONFLICT (A, B) DO UPDATE"));
        assert!(!cleaned.to_uppercase().contains("WHERE A IS NOT NULL"));
    }

    #[test]
    fn test_preprocess_postgres_preserves_unrelated_where() {
        let sql = "DELETE FROM t WHERE id = $1";
        assert_eq!(preprocess_postgres_sql(sql), sql);
    }

    #[test]
    fn test_preprocess_postgres_ignores_text_inside_line_comments() {
        let sql = "-- inline doc: `ON CONFLICT (col) WHERE …` is the partial form\n\
                   INSERT INTO t (a) VALUES ($1) \
                   ON CONFLICT (a) WHERE a IS NOT NULL DO NOTHING";
        let cleaned = preprocess_postgres_sql(sql);
        assert!(
            cleaned.contains("-- inline doc"),
            "comment must survive the pass; got: {cleaned}"
        );
        assert!(cleaned.contains("ON CONFLICT (a) DO NOTHING"));
    }

    #[test]
    fn test_preprocess_postgres_ignores_text_inside_string_literals() {
        let sql = "SELECT 'ON CONFLICT (a) WHERE a IS NOT NULL DO NOTHING' AS s";
        assert_eq!(preprocess_postgres_sql(sql), sql);
    }

    #[test]
    fn test_preprocess_oracle_colon_placeholders() {
        assert_eq!(
            preprocess_oracle_sql("SELECT * FROM users WHERE id = :1"),
            "SELECT * FROM users WHERE id = $1"
        );
        assert_eq!(
            preprocess_oracle_sql("INSERT INTO users (name, email) VALUES (:1, :2)"),
            "INSERT INTO users (name, email) VALUES ($1, $2)"
        );
    }

    #[test]
    fn test_preprocess_oracle_preserves_string_literals() {
        assert_eq!(
            preprocess_oracle_sql("SELECT * FROM users WHERE name = ':1' AND id = :1"),
            "SELECT * FROM users WHERE name = ':1' AND id = $1"
        );
    }

    #[test]
    fn test_preprocess_oracle_strips_returning_into() {
        assert_eq!(
            preprocess_oracle_sql("INSERT INTO users (name) VALUES (:1) RETURNING id, name INTO :2, :3"),
            "INSERT INTO users (name) VALUES ($1) RETURNING id, name"
        );
    }

    #[test]
    fn test_preprocess_oracle_full_insert_returning_into() {
        let sql = "INSERT INTO users (name, email, active) VALUES (:1, :2, :3) RETURNING id, name, email, active, created_at INTO :4, :5, :6, :7, :8";
        let result = preprocess_oracle_sql(sql);
        assert_eq!(
            result,
            "INSERT INTO users (name, email, active) VALUES ($1, $2, $3) RETURNING id, name, email, active, created_at"
        );
    }

    #[test]
    fn test_preprocess_oracle_no_returning_into_unchanged() {
        assert_eq!(
            preprocess_oracle_sql("DELETE FROM users WHERE id = :1"),
            "DELETE FROM users WHERE id = $1"
        );
    }

    /// #149: a repeated `:1` must resolve to two occurrences of the *same*
    /// position, not collapse to indistinguishable bare `?`s a bind-per-
    /// occurrence backend can no longer tell apart.
    #[test]
    fn test_preprocess_oracle_repeated_placeholder_keeps_its_own_position() {
        assert_eq!(
            preprocess_oracle_sql("SELECT * FROM users WHERE id = :1 OR parent_id = :1"),
            "SELECT * FROM users WHERE id = $1 OR parent_id = $1"
        );
    }

    /// #149: `:2` declared before `:1` in the SQL text must keep its own
    /// number rather than being renumbered by text order -- renumbering is
    /// exactly what silently swapped a caller's arguments before this fix.
    #[test]
    fn test_preprocess_oracle_out_of_order_placeholders_keep_their_own_numbers() {
        assert_eq!(
            preprocess_oracle_sql("SELECT * FROM users WHERE b = :2 AND a = :1"),
            "SELECT * FROM users WHERE b = $2 AND a = $1"
        );
    }

    #[test]
    fn test_preprocess_mssql_single_placeholder() {
        assert_eq!(
            preprocess_mssql_sql("SELECT * FROM users WHERE id = @p1"),
            "SELECT * FROM users WHERE id = $1"
        );
    }

    #[test]
    fn test_preprocess_mssql_multiple_placeholders() {
        assert_eq!(
            preprocess_mssql_sql("INSERT INTO users (name, email) VALUES (@p1, @p2)"),
            "INSERT INTO users (name, email) VALUES ($1, $2)"
        );
    }

    #[test]
    fn test_preprocess_mssql_preserves_string_literals() {
        assert_eq!(
            preprocess_mssql_sql("SELECT * FROM users WHERE name = '@p1' AND id = @p1"),
            "SELECT * FROM users WHERE name = '@p1' AND id = $1"
        );
    }

    #[test]
    fn test_preprocess_mssql_case_insensitive_p() {
        assert_eq!(
            preprocess_mssql_sql("SELECT * FROM users WHERE id = @P1"),
            "SELECT * FROM users WHERE id = $1"
        );
    }

    #[test]
    fn test_preprocess_mssql_non_placeholder_at_variable_unchanged() {
        assert_eq!(preprocess_mssql_sql("SELECT @myvar"), "SELECT @myvar");
    }

    #[test]
    fn test_preprocess_mssql_multi_digit_placeholder() {
        assert_eq!(preprocess_mssql_sql("SELECT @p10, @p2"), "SELECT $10, $2");
    }

    /// #149: a repeated `@p1` must resolve to two occurrences of the same
    /// position; see the Oracle counterpart above for the full reasoning.
    #[test]
    fn test_preprocess_mssql_repeated_placeholder_keeps_its_own_position() {
        assert_eq!(
            preprocess_mssql_sql("SELECT * FROM users WHERE id = @p1 OR parent_id = @p1"),
            "SELECT * FROM users WHERE id = $1 OR parent_id = $1"
        );
    }

    /// #149: `@p2` declared before `@p1` must keep its own number.
    #[test]
    fn test_preprocess_mssql_out_of_order_placeholders_keep_their_own_numbers() {
        assert_eq!(
            preprocess_mssql_sql("SELECT * FROM users WHERE b = @p2 AND a = @p1"),
            "SELECT * FROM users WHERE b = $2 AND a = $1"
        );
    }

    #[test]
    fn test_preprocess_mssql_output_inserted_simple() {
        let sql = "INSERT INTO users (id, name) OUTPUT INSERTED.id, INSERTED.name VALUES (@p1, @p2)";
        let result = preprocess_mssql_sql(sql);
        assert!(result.contains("RETURNING id, name"), "got: {}", result);
        assert!(result.contains("VALUES ($1, $2)"), "got: {}", result);
        assert!(!result.contains("OUTPUT"), "got: {}", result);
    }

    #[test]
    fn test_preprocess_mssql_output_inserted_full_example() {
        let sql = "INSERT INTO users (id, name, email, active) OUTPUT INSERTED.id, INSERTED.name, INSERTED.email, INSERTED.active, INSERTED.created_at VALUES (@p1, @p2, @p3, @p4)";
        let result = preprocess_mssql_sql(sql);
        assert!(
            result.contains("RETURNING id, name, email, active, created_at"),
            "got: {}",
            result
        );
        assert!(result.contains("VALUES ($1, $2, $3, $4)"), "got: {}", result);
    }

    #[test]
    fn test_preprocess_mssql_output_case_insensitive() {
        let sql = "INSERT INTO users (id) output inserted.id values (@p1)";
        let result = preprocess_mssql_sql(sql);
        assert!(result.contains("RETURNING id"), "got: {}", result);
        assert!(
            result.contains("values ($1)") || result.contains("VALUES ($1)"),
            "got: {}",
            result
        );
    }

    #[test]
    fn test_preprocess_mssql_no_output_unchanged() {
        let sql = "INSERT INTO users (id, name) VALUES (@p1, @p2)";
        let result = preprocess_mssql_sql(sql);
        assert_eq!(result, "INSERT INTO users (id, name) VALUES ($1, $2)");
    }

    #[test]
    fn test_preprocess_mssql_output_with_string_literal() {
        let sql = "INSERT INTO users (id, name) OUTPUT INSERTED.id, INSERTED.name VALUES (@p1, '@p2')";
        let result = preprocess_mssql_sql(sql);
        assert!(result.contains("RETURNING id, name"), "got: {}", result);
        assert!(result.contains("($1, '@p2')"), "got: {}", result);
    }

    #[test]
    fn test_preprocess_mssql_output_with_whitespace() {
        let sql = "INSERT INTO users (id, name)\nOUTPUT INSERTED.id,\n  INSERTED.name\nVALUES (@p1, @p2)";
        let result = preprocess_mssql_sql(sql);
        assert!(result.contains("RETURNING id, name"), "got: {}", result);
        assert!(result.contains("VALUES ($1, $2)"), "got: {}", result);
    }

    #[test]
    fn test_parse_query_accepts_postgres_row_lock_strengths_and_keeps_original_sql() {
        let cases = [
            "SELECT id FROM users WHERE id = $1 FOR NO KEY UPDATE",
            "SELECT id FROM users WHERE id = $1 FOR KEY SHARE",
            "SELECT id FROM users WHERE id = $1 for no key update",
            "SELECT id FROM users WHERE id = $1 FOR\n  NO   KEY\tUPDATE",
            "SELECT id FROM users WHERE id = $1 FOR NO KEY UPDATE OF users NOWAIT",
            "SELECT id FROM users WHERE id = $1 FOR KEY SHARE OF users SKIP LOCKED",
            "SELECT id FROM users WHERE id = $1 FOR UPDATE",
            "SELECT id FROM users WHERE id = $1 FOR SHARE",
        ];
        for body in cases {
            let input = format!("-- @name LockUser\n-- @returns :opt\n{body}");
            let query = parse(&input).unwrap_or_else(|e| panic!("{body}: {e}"));
            assert_eq!(query.sql, body, "generated SQL must keep the original clause");
        }
    }

    #[test]
    fn test_preprocess_postgres_rewrites_only_row_lock_strengths() {
        let blank = |count: usize| " ".repeat(count);
        let rewritten = [
            (
                "SELECT 1 FOR NO KEY UPDATE".to_string(),
                format!("SELECT 1 FOR {}UPDATE", blank(7)),
            ),
            (
                "SELECT 1 FOR KEY SHARE".to_string(),
                format!("SELECT 1 FOR {}SHARE", blank(4)),
            ),
            (
                "SELECT 1 FOR NO KEY UPDATE OF t NOWAIT".to_string(),
                format!("SELECT 1 FOR {}UPDATE OF t NOWAIT", blank(7)),
            ),
            (
                "SELECT 1 FROM (SELECT 1 FOR KEY SHARE) s FOR NO KEY UPDATE SKIP LOCKED".to_string(),
                format!(
                    "SELECT 1 FROM (SELECT 1 FOR {}SHARE) s FOR {}UPDATE SKIP LOCKED",
                    blank(4),
                    blank(7)
                ),
            ),
            (
                "SELECT x_for FROM t FOR KEY SHARE".to_string(),
                format!("SELECT x_for FROM t FOR {}SHARE", blank(4)),
            ),
        ];
        for (input, expected) in rewritten {
            assert_eq!(preprocess_postgres_sql(&input), expected, "{input}");
        }

        let untouched = [
            "SELECT 'FOR NO KEY UPDATE' FROM t",
            "SELECT 1 -- FOR KEY SHARE\n",
            r#"SELECT "for key share" FROM t"#,
            "SELECT $$ FOR NO KEY UPDATE $$",
            "SELECT $a$ FOR KEY SHARE $a$",
            "SELECT 1 /* FOR KEY SHARE */",
            "SELECT 1 /* a /* FOR KEY SHARE */ FOR NO KEY UPDATE */",
            r"SELECT E'it\'s FOR KEY SHARE' FROM t",
            "SELECT x_for, for$1 FROM t",
            "SELECT x$for key share FROM t",
            "SELECT 1 FOR UPDATE",
            "SELECT 1 FOR NO",
            "SELECT 1 FOR KEYS",
            "SELECT id FROM t FOR NO 'x' KEY UPDATE",
            "SELECT id FROM t FOR NO KEY 'x' UPDATE",
            "SELECT id FROM t FOR KEY 'x' SHARE",
            "SELECT id FROM t FOR \"x\" NO KEY UPDATE",
            "SELECT id FROM t FOR NO $$x$$ KEY UPDATE",
            "SELECT id FROM t FOR NO /* c */ 'x' KEY UPDATE",
        ];
        for input in untouched {
            assert_eq!(preprocess_postgres_sql(input), input);
        }
    }

    #[test]
    fn test_row_lock_rewrite_preserves_line_breaks() {
        let sql = "SELECT 1 FOR NO\nKEY\nUPDATE";
        assert_eq!(rewrite_postgres_row_locks(sql), "SELECT 1 FOR   \n   \nUPDATE");
    }

    #[test]
    fn test_trigger_arguments_are_blanked() {
        let trigger = "CREATE TRIGGER t BEFORE UPDATE ON g FOR EACH ROW EXECUTE FUNCTION f";
        for arguments in [
            "'changed'",
            "'a)b', 'it''s', E'x\\'y', $$z$$",
            "1, 2.5, name",
            "'\u{e9}' /* ) */,\n'b'",
        ] {
            let sql = format!("{trigger}({arguments});\nSELECT f('kept');");
            let rewritten = rewrite_postgres_trigger_arguments(&sql);
            assert_eq!(rewritten.len(), sql.len(), "{sql}");
            assert_eq!(rewritten.lines().count(), sql.lines().count(), "{sql}");
            assert!(rewritten.ends_with("SELECT f('kept');"), "{rewritten}");
            sqlparser::parser::Parser::parse_sql(&sqlparser::dialect::PostgreSqlDialect {}, &rewritten)
                .unwrap_or_else(|e| panic!("{sql}: {e}"));
        }
        for header in [
            "CREATE OR REPLACE TRIGGER t BEFORE UPDATE ON g EXECUTE PROCEDURE s.\"F(\"",
            "create constraint trigger t after update on g for each row execute function f",
        ] {
            let sql = format!("{header}('x')");
            assert_eq!(rewrite_postgres_trigger_arguments(&sql), format!("{header}(   )"));
        }
    }

    #[test]
    fn test_invalid_trigger_arguments_and_other_statements_are_kept() {
        for sql in [
            "CREATE TRIGGER t BEFORE UPDATE ON g EXECUTE FUNCTION f(-1)",
            "CREATE TRIGGER t BEFORE UPDATE ON g EXECUTE FUNCTION f(1L)",
            "CREATE TRIGGER t BEFORE UPDATE ON g EXECUTE FUNCTION f(U&'\\0000')",
            "CREATE TRIGGER t BEFORE UPDATE ON g EXECUTE FUNCTION f(a.b)",
            "CREATE TRIGGER t BEFORE UPDATE ON g EXECUTE FUNCTION f('a',)",
            "CREATE TRIGGER t BEFORE UPDATE ON g EXECUTE FUNCTION f('a' 'b')",
            "CREATE TRIGGER t BEFORE UPDATE ON g EXECUTE FUNCTION f(g('a'))",
            "CREATE EVENT TRIGGER_X ON ddl_command_start EXECUTE FUNCTION f('a')",
            "SELECT 'CREATE TRIGGER t EXECUTE FUNCTION f(''a'')'",
        ] {
            assert_eq!(rewrite_postgres_trigger_arguments(sql), sql);
        }
    }

    #[test]
    fn test_row_lock_strengths_are_postgres_only() {
        let result = parse_query_with_dialect(
            "-- @name Q\n-- @returns :opt\nSELECT id FROM users FOR NO KEY UPDATE",
            &SqlDialect::MySQL,
        );
        let err = result.unwrap_err();
        assert_eq!(err.code, ErrorCode::SyntaxError);
        assert!(err.message.starts_with("syntax error:"), "{}", err.message);
    }

    #[test]
    fn test_row_lock_rewrite_blanks_exactly_the_unknown_words() {
        let spaces = |count: usize| " ".repeat(count);
        let cases = [
            (
                "SELECT id FROM t FOR NO /*c*/ KEY UPDATE".to_string(),
                format!("SELECT id FROM t FOR {}UPDATE", spaces(13)),
            ),
            (
                "SELECT id FROM t FOR NO /* \u{e9} */ KEY UPDATE".to_string(),
                format!("SELECT id FROM t FOR {}UPDATE", spaces(16)),
            ),
            (
                "(SELECT id FROM t FOR NO KEY UPDATE) UNION (SELECT id FROM u FOR KEY SHARE)".to_string(),
                format!(
                    "(SELECT id FROM t FOR {}UPDATE) UNION (SELECT id FROM u FOR {}SHARE)",
                    spaces(7),
                    spaces(4)
                ),
            ),
            (
                "WITH l AS (SELECT id FROM t FOR KEY SHARE) SELECT id FROM l FOR NO KEY UPDATE OF l".to_string(),
                format!(
                    "WITH l AS (SELECT id FROM t FOR {}SHARE) SELECT id FROM l FOR {}UPDATE OF l",
                    spaces(4),
                    spaces(7)
                ),
            ),
        ];
        for (input, expected) in cases {
            let rewritten = rewrite_postgres_row_locks(&input);
            assert_eq!(rewritten, expected, "{input}");
            assert_eq!(rewritten.len(), input.len(), "{input}");
            sqlparser::parser::Parser::parse_sql(&sqlparser::dialect::PostgreSqlDialect {}, &rewritten)
                .unwrap_or_else(|e| panic!("{input}: {e}"));
        }
    }

    #[test]
    fn test_conflict_target_where_ignores_quoted_identifiers() {
        let cases = [
            (
                r#"INSERT INTO t (a) VALUES ($1) ON CONFLICT ("where") WHERE a IS NOT NULL DO NOTHING"#,
                r#"INSERT INTO t (a) VALUES ($1) ON CONFLICT ("where") DO NOTHING"#,
            ),
            (
                r#"INSERT INTO t (a) VALUES ($1) ON CONFLICT (a) WHERE a <> "do" DO NOTHING"#,
                "INSERT INTO t (a) VALUES ($1) ON CONFLICT (a) DO NOTHING",
            ),
            (
                "INSERT INTO t (a) VALUES ($1) ON CONFLICT (a) WHERE a <> $$ DO $$ DO NOTHING",
                "INSERT INTO t (a) VALUES ($1) ON CONFLICT (a) DO NOTHING",
            ),
            (
                "INSERT INTO t (a) VALUES ($1) ON CONFLICT (a) WHERE do$x IS NULL DO NOTHING",
                "INSERT INTO t (a) VALUES ($1) ON CONFLICT (a) DO NOTHING",
            ),
        ];
        for (input, expected) in cases {
            assert_eq!(strip_conflict_target_where(input), expected, "{input}");
        }
    }

    #[test]
    fn test_oracle_placeholders_ignore_comments_and_quoted_identifiers() {
        let cases = [
            (
                "-- @name Q\n-- don't filter archived\nSELECT id FROM t WHERE a = :1 AND b = :2",
                "-- @name Q\n-- don't filter archived\nSELECT id FROM t WHERE a = $1 AND b = $2",
            ),
            (
                "SELECT /* :1 */ id FROM t WHERE a = :1",
                "SELECT /* :1 */ id FROM t WHERE a = $1",
            ),
            (
                r#"SELECT "col:1" FROM t WHERE a = :1"#,
                r#"SELECT "col:1" FROM t WHERE a = $1"#,
            ),
        ];
        for (input, expected) in cases {
            assert_eq!(preprocess_oracle_sql(input), expected, "{input}");
        }
    }

    #[test]
    fn test_mssql_placeholders_ignore_comments_and_quoted_identifiers() {
        let cases = [
            (
                "-- don't filter archived\nSELECT id FROM t WHERE a = @p1 AND b = @p2",
                "-- don't filter archived\nSELECT id FROM t WHERE a = $1 AND b = $2",
            ),
            (
                "SELECT /* @p1 */ id FROM t WHERE a = @p1",
                "SELECT /* @p1 */ id FROM t WHERE a = $1",
            ),
            (
                "SELECT [a@p1] FROM t WHERE a = @p1",
                "SELECT [a@p1] FROM t WHERE a = $1",
            ),
            (
                r#"SELECT "a@p1" FROM t WHERE a = @p1"#,
                r#"SELECT "a@p1" FROM t WHERE a = $1"#,
            ),
        ];
        for (input, expected) in cases {
            assert_eq!(preprocess_mssql_sql(input), expected, "{input}");
        }
    }

    #[test]
    fn test_oracle_returning_into_needs_the_into_word() {
        assert_eq!(
            preprocess_oracle_sql("INSERT INTO t (a) VALUES (:1) RETURNING id, printout"),
            "INSERT INTO t (a) VALUES ($1) RETURNING id, printout"
        );
        assert_eq!(
            preprocess_oracle_sql("INSERT INTO t (a) VALUES (:1) RETURNING id, printout INTO :2, :3"),
            "INSERT INTO t (a) VALUES ($1) RETURNING id, printout"
        );
        assert_eq!(
            preprocess_oracle_sql("-- RETURNING x INTO\nINSERT INTO t (a) VALUES (:1) RETURNING 'into' INTO :2"),
            "-- RETURNING x INTO\nINSERT INTO t (a) VALUES ($1) RETURNING 'into'"
        );
    }

    #[test]
    fn test_mssql_output_survives_non_ascii_text_before_the_keyword() {
        let sql = "-- Stra\u{df}e \u{131}\nINSERT INTO t (a) OUTPUT INSERTED.id VALUES (@p1)";
        assert_eq!(
            preprocess_mssql_sql(sql),
            "-- Stra\u{df}e \u{131}\nINSERT INTO t (a)\nVALUES ($1) RETURNING id"
        );
    }

    #[test]
    fn test_conflict_target_where_tolerates_whitespace_and_comments_between_words() {
        let cases = [
            (
                "INSERT INTO t (a) VALUES ($1) ON\n  CONFLICT (a) WHERE a > 0 DO NOTHING",
                "INSERT INTO t (a) VALUES ($1) ON\n  CONFLICT (a) DO NOTHING",
            ),
            (
                "INSERT INTO t (a) VALUES ($1) ON /* c */ CONFLICT\t(a) WHERE a > 0 DO NOTHING",
                "INSERT INTO t (a) VALUES ($1) ON /* c */ CONFLICT\t(a) DO NOTHING",
            ),
        ];
        for (input, expected) in cases {
            assert_eq!(strip_conflict_target_where(input), expected, "{input}");
        }
    }
}
