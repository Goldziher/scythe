//! Reusable SQL fragments shared across queries (`-- @fragment` / `-- @include`).
//!
//! A fragment is a named piece of SQL, optionally with named parameters,
//! expanded into every query that includes it *before* the query is parsed.
//! Analysis, lint and codegen therefore only ever see ordinary SQL.
//!
//! ```text
//! -- @fragment visible_to(@tenant)
//! tenant_id = @tenant AND deleted_at IS NULL
//! -- @end
//!
//! -- @name ListPosts
//! -- @returns :many
//! SELECT id, title FROM posts
//! WHERE
//! -- @include visible_to
//! AND created_at > $1;
//! ```
//!
//! The whole feature is this module: [`FragmentLibrary::collect`] extracts the
//! definitions of a set of files and [`FragmentLibrary::expand_block`] expands
//! one query block. Both are pure; callers own reading files.
//!
//! Errors are [`ScytheError::invalid_annotation`] whose message starts with
//! `path:line:`, the 1-based line in the original file.

use std::collections::BTreeMap;

use crate::SqlDialect;
use crate::dialect::POSTGRESQL_DIALECT_ENGINES;
use crate::errors::ScytheError;
use crate::parser::read_annotation;
use crate::sql_scan::{SqlSpanKind, is_identifier, is_identifier_char, tokenize_sql};

/// One file's path (for messages) and text.
#[derive(Debug, Clone, Copy)]
pub struct SourceFile<'a> {
    /// The file's path, as it appears in error messages.
    pub path: &'a str,
    /// The file's full text.
    pub text: &'a str,
}

/// One query block (annotations plus SQL) and where it starts in its file.
#[derive(Debug, Clone, Copy)]
pub struct BlockSource<'a> {
    /// The path of the file the block comes from, as it appears in error messages.
    pub path: &'a str,
    /// 1-based line of the block's first line in `path`.
    pub line: usize,
    /// The block's text: its annotations followed by its SQL.
    pub text: &'a str,
}

/// Every fragment visible to one set of query files, fully resolved: nested
/// includes are already expanded and cycles already rejected.
#[derive(Debug, Clone, Default)]
pub struct FragmentLibrary {
    fragments: BTreeMap<String, ResolvedFragment>,
}

// A fragment whose resolved text exceeds this many bytes is rejected: nested
// includes multiply, and a diamond of includes would otherwise grow without bound.
const MAX_FRAGMENT_BYTES: usize = 256 * 1024;

// A fragment that nests includes deeper than this is rejected.
const MAX_INCLUDE_DEPTH: usize = 16;

#[derive(Debug, Clone, PartialEq, Eq)]
struct ResolvedFragment {
    /// The fragment's SQL with nested includes expanded; parameters are still `@name`.
    text: String,
    /// Own declared parameters first, then those of included fragments, de-duplicated.
    params: Vec<String>,
    /// Levels of includes below this fragment: 0 when it includes nothing.
    depth: usize,
    /// The file that defines the fragment.
    path: String,
}

#[derive(Debug)]
struct Definition {
    name: String,
    params: Vec<String>,
    body: Vec<BodyLine>,
    path: String,
    line: usize,
}

#[derive(Debug)]
enum BodyLine {
    Sql(String),
    Include { name: String, line: usize },
}

impl FragmentLibrary {
    /// Extract the fragment definitions of `files` and resolve them.
    ///
    /// Returns the library and, per file, its text with every definition
    /// (header, body and `-- @end`) replaced by blank lines, so the remaining
    /// query blocks keep their original line numbers. `-- @fragment` and
    /// `-- @end` lines count only where `dialect` lexes them as comments:
    /// inside a block comment or a multi-line string they are text.
    pub fn collect(files: &[SourceFile<'_>], dialect: SqlDialect) -> Result<(Self, Vec<String>), ScytheError> {
        let mut definitions: BTreeMap<String, Definition> = BTreeMap::new();
        let mut stripped = Vec::with_capacity(files.len());
        for file in files {
            stripped.push(extract_definitions(file, dialect, &mut definitions)?);
        }
        let fragments = resolve_all(&definitions)?;
        Ok((Self { fragments }, stripped))
    }

    /// Whether the file at `path` defines at least one fragment.
    pub fn is_defined_in(&self, path: &str) -> bool {
        self.fragments.values().any(|fragment| fragment.path == path)
    }

    /// Expand every `-- @include` line of `block`. A block without one is
    /// returned unchanged. A `-- @include` inside a block comment or a
    /// multi-line string is text, not an include.
    ///
    /// Fragment parameters become numbered placeholders: a parameter named like
    /// one of the query's `-- @param $N name` lines takes that `$N`, any other
    /// takes the next number after the highest the query already uses, and the
    /// same name always takes the same number within the query. Every newly
    /// numbered parameter is declared with an injected `-- @param $N name` so
    /// the generated argument carries the fragment's name. Parameters need a
    /// numbered-placeholder engine, so a fragment that declares any is
    /// rejected unless the engine is one of [`POSTGRESQL_DIALECT_ENGINES`]
    /// (every engine whose [`SqlDialect`] is PostgreSQL's).
    pub fn expand_block(&self, block: &BlockSource<'_>, dialect: SqlDialect) -> Result<String, ScytheError> {
        let operands: Vec<Option<&str>> = live_annotations(block.text, dialect)
            .iter()
            .map(include_operand)
            .collect();
        if operands.iter().all(Option::is_none) {
            return Ok(block.text.to_string());
        }
        let mut numbering = Numbering::new(block.text, dialect);
        let mut out: Vec<String> = Vec::with_capacity(operands.len());
        for (index, (line, operand)) in block.text.lines().zip(operands).enumerate() {
            match operand {
                None => out.push(line.to_string()),
                Some(operand) => {
                    out.push(self.render_include(block.path, block.line + index, operand, dialect, &mut numbering)?);
                }
            }
        }
        let first_line_end = out.len().min(1);
        let tail = out.split_off(first_line_end);
        out.extend(numbering.declarations());
        out.extend(tail);
        Ok(out.join("\n"))
    }

    fn render_include(
        &self,
        path: &str,
        line: usize,
        operand: &str,
        dialect: SqlDialect,
        numbering: &mut Numbering,
    ) -> Result<String, ScytheError> {
        if !is_identifier(operand) {
            return Err(at(
                path,
                line,
                format!("`-- @include` takes exactly one fragment name, got \"{operand}\""),
            ));
        }
        let fragment = self
            .fragments
            .get(operand)
            .ok_or_else(|| unknown_fragment(path, line, operand, self.fragments.keys()))?;
        if fragment.params.is_empty() {
            return Ok(fragment.text.clone());
        }
        if dialect != SqlDialect::PostgreSQL {
            return Err(at(
                path,
                line,
                format!(
                    "fragment \"{operand}\" takes parameters ({}), which need `$N` placeholders; only the \
                     engines {} support them. Use a fragment without parameters on this engine",
                    fragment.params.join(", "),
                    POSTGRESQL_DIALECT_ENGINES.join(", ")
                ),
            ));
        }
        let mapping: Vec<(&str, i64)> = fragment
            .params
            .iter()
            .map(|param| {
                numbering
                    .number_for(param)
                    .map(|number| (param.as_str(), number))
                    .ok_or_else(|| {
                        at(
                            path,
                            line,
                            "placeholder number too large to number a fragment parameter".to_string(),
                        )
                    })
            })
            .collect::<Result<_, _>>()?;
        Ok(substitute_params(&fragment.text, &mapping))
    }
}

// The operand of a live `-- @include <operand>` line, `None` for any other line.
fn include_operand<'a>(note: &Option<Annotation<'a>>) -> Option<&'a str> {
    match note {
        Some((keyword, value)) if keyword == "include" => Some(*value),
        _ => None,
    }
}

// Allocates `$N` numbers for fragment parameters within one query.
struct Numbering {
    /// `-- @param $N name` lines the query already carries.
    bound: Vec<(String, i64)>,
    /// Highest number in use: the query's `$N` placeholders and `@param $N` lines.
    highest: i64,
    /// Parameters numbered by this expansion, in allocation order.
    added: Vec<(String, i64)>,
}

impl Numbering {
    fn new(block_text: &str, dialect: SqlDialect) -> Self {
        let bound: Vec<(String, i64)> = live_annotations(block_text, dialect)
            .into_iter()
            .flatten()
            .filter(|(keyword, _)| keyword == "param")
            .filter_map(|(_, value)| positional_param(value))
            .collect();
        let highest = bound
            .iter()
            .map(|(_, number)| *number)
            .chain(placeholder_numbers(block_text, dialect))
            .max()
            .unwrap_or(0);
        Self {
            bound,
            highest,
            added: Vec::new(),
        }
    }

    // `None` when the query already uses the largest placeholder number.
    fn number_for(&mut self, name: &str) -> Option<i64> {
        if let Some((_, number)) = self.bound.iter().chain(&self.added).find(|(bound, _)| bound == name) {
            return Some(*number);
        }
        self.highest = self.highest.checked_add(1)?;
        self.added.push((name.to_string(), self.highest));
        Some(self.highest)
    }

    fn declarations(&self) -> Vec<String> {
        self.added
            .iter()
            .map(|(name, number)| format!("-- @param ${number} {name}"))
            .collect()
    }
}

// `$N name[: description]` -> `(name, N)`; `None` for any other `@param` form.
fn positional_param(value: &str) -> Option<(String, i64)> {
    let (token, rest) = value.split_once(char::is_whitespace)?;
    let number: i64 = token.strip_prefix('$')?.parse().ok().filter(|number| *number > 0)?;
    let name = rest.split(':').next()?.trim();
    (!name.is_empty()).then(|| (name.to_string(), number))
}

fn extract_definitions(
    file: &SourceFile<'_>,
    dialect: SqlDialect,
    definitions: &mut BTreeMap<String, Definition>,
) -> Result<String, ScytheError> {
    let notes = live_annotations(file.text, dialect);
    let mut out: Vec<String> = Vec::new();
    let mut open: Option<Definition> = None;
    for ((index, line), note) in file.text.lines().enumerate().zip(&notes) {
        let line_no = index + 1;
        let (next, keep_line) = match open.take() {
            Some(definition) => (
                read_body_line(
                    file.path,
                    definition,
                    note.as_ref(),
                    line,
                    line_no,
                    (dialect, definitions),
                )?,
                false,
            ),
            None => start_definition(file.path, note.as_ref(), line_no)?,
        };
        out.push(if keep_line { line.to_string() } else { String::new() });
        open = next;
    }
    if let Some(definition) = open {
        return Err(at(
            &definition.path,
            definition.line,
            format!(
                "fragment \"{}\" is never closed; end it with `-- @end`",
                definition.name
            ),
        ));
    }
    Ok(out.join("\n"))
}

// Handle a line outside any definition: a `-- @fragment` header opens one
// (and is blanked), a stray `-- @end` is an error, anything else is kept.
fn start_definition(
    path: &str,
    note: Option<&Annotation<'_>>,
    line_no: usize,
) -> Result<(Option<Definition>, bool), ScytheError> {
    match note {
        Some((keyword, value)) if keyword == "fragment" => Ok((Some(parse_header(path, line_no, value)?), false)),
        Some((keyword, _)) if keyword == "end" => Err(at(
            path,
            line_no,
            "`-- @end` without a matching `-- @fragment`".to_string(),
        )),
        _ => Ok((None, true)),
    }
}

// Handle a line inside the open `definition`: `-- @end` closes and records it,
// an include or SQL line extends its body, and any other `-- @word` line is an
// error: after expansion it would be a live annotation of every including query.
// Returns the definition when it is still open.
fn read_body_line(
    path: &str,
    mut definition: Definition,
    note: Option<&Annotation<'_>>,
    line: &str,
    line_no: usize,
    (dialect, definitions): (SqlDialect, &mut BTreeMap<String, Definition>),
) -> Result<Option<Definition>, ScytheError> {
    let Some((keyword, value)) = note else {
        definition.body.push(BodyLine::Sql(line.to_string()));
        return Ok(Some(definition));
    };
    match keyword.as_str() {
        "end" => {
            insert_definition(definitions, finish(definition, dialect)?)?;
            Ok(None)
        }
        "include" => {
            definition.body.push(BodyLine::Include {
                name: (*value).to_string(),
                line: line_no,
            });
            Ok(Some(definition))
        }
        "fragment" => Err(at(
            path,
            line_no,
            format!(
                "`-- @fragment` inside fragment \"{}\" (opened at line {}); close it with `-- @end` first",
                definition.name, definition.line
            ),
        )),
        other => Err(at(
            path,
            line_no,
            format!(
                "annotation `@{other}` is not allowed inside fragment \"{}\" (opened at line {}); a fragment \
                 holds SQL, plain comments and `-- @include` lines, and ends at `-- @end`",
                definition.name, definition.line
            ),
        )),
    }
}

fn insert_definition(
    definitions: &mut BTreeMap<String, Definition>,
    definition: Definition,
) -> Result<(), ScytheError> {
    if let Some(existing) = definitions.get(&definition.name) {
        return Err(at(
            &definition.path,
            definition.line,
            format!(
                "fragment \"{}\" is already defined at {}:{}",
                definition.name, existing.path, existing.line
            ),
        ));
    }
    definitions.insert(definition.name.clone(), definition);
    Ok(())
}

// `name` or `name(@a, @b)`.
fn parse_header(path: &str, line: usize, value: &str) -> Result<Definition, ScytheError> {
    let shape = || {
        at(
            path,
            line,
            format!("`-- @fragment {value}`: expected `-- @fragment <name>` or `-- @fragment <name>(@param, ...)`"),
        )
    };
    let (name, params) = match value.split_once('(') {
        None => (value.trim(), Vec::new()),
        Some((name, rest)) => {
            let inner = rest.trim_end().strip_suffix(')').ok_or_else(shape)?;
            (name.trim(), parse_params(path, line, inner)?)
        }
    };
    if !is_identifier(name) {
        return Err(shape());
    }
    Ok(Definition {
        name: name.to_string(),
        params,
        body: Vec::new(),
        path: path.to_string(),
        line,
    })
}

fn parse_params(path: &str, line: usize, inner: &str) -> Result<Vec<String>, ScytheError> {
    if inner.trim().is_empty() {
        return Ok(Vec::new());
    }
    let mut params: Vec<String> = Vec::new();
    for raw in inner.split(',') {
        let Some(name) = raw.trim().strip_prefix('@').filter(|name| is_identifier(name)) else {
            return Err(at(
                path,
                line,
                format!("fragment parameter \"{}\" must be written `@name`", raw.trim()),
            ));
        };
        if params.iter().any(|existing| existing == name) {
            return Err(at(
                path,
                line,
                format!("fragment parameter \"@{name}\" is declared twice"),
            ));
        }
        params.push(name.to_string());
    }
    Ok(params)
}

// Validate a closed definition's body.
fn finish(definition: Definition, dialect: SqlDialect) -> Result<Definition, ScytheError> {
    let sql: String = definition
        .body
        .iter()
        .filter_map(|line| match line {
            BodyLine::Sql(text) => Some(text.as_str()),
            BodyLine::Include { .. } => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    let has_includes = definition
        .body
        .iter()
        .any(|line| matches!(line, BodyLine::Include { .. }));
    if !has_includes && sql.trim().is_empty() {
        return Err(at(
            &definition.path,
            definition.line,
            format!("fragment \"{}\" has an empty body", definition.name),
        ));
    }
    if let Some(number) = placeholder_numbers(&sql, dialect).first() {
        return Err(at(
            &definition.path,
            definition.line,
            format!(
                "fragment \"{}\" uses the numbered placeholder ${number}; declare a named parameter \
                 (`-- @fragment {}(@name)`) and write `@name` instead, so the including query's numbering is not \
                 part of the fragment's contract",
                definition.name, definition.name
            ),
        ));
    }
    let used = named_references(&sql, dialect);
    if let Some(unused) = definition.params.iter().find(|param| !used.contains(param)) {
        return Err(at(
            &definition.path,
            definition.line,
            format!(
                "fragment \"{}\" declares parameter @{unused} but its body never uses it",
                definition.name
            ),
        ));
    }
    Ok(definition)
}

fn resolve_all(definitions: &BTreeMap<String, Definition>) -> Result<BTreeMap<String, ResolvedFragment>, ScytheError> {
    let mut resolved = BTreeMap::new();
    for name in definitions.keys() {
        resolve(name, definitions, &mut resolved, &mut Vec::new())?;
    }
    Ok(resolved)
}

fn resolve(
    name: &str,
    definitions: &BTreeMap<String, Definition>,
    resolved: &mut BTreeMap<String, ResolvedFragment>,
    stack: &mut Vec<String>,
) -> Result<(), ScytheError> {
    if resolved.contains_key(name) {
        return Ok(());
    }
    if stack.len() > MAX_INCLUDE_DEPTH + 1 {
        // Refuse before recursing further: a longer chain would overflow the stack
        // before the depth of the fragments above it is known.
        let top = &definitions[&stack[0]];
        return Err(at(
            &top.path,
            top.line,
            format!(
                "fragment \"{}\" nests includes more than {MAX_INCLUDE_DEPTH} levels deep",
                top.name
            ),
        ));
    }
    let definition = &definitions[name];
    stack.push(name.to_string());
    let mut lines: Vec<String> = Vec::with_capacity(definition.body.len());
    let mut params = definition.params.clone();
    let mut depth = 0;
    let mut bytes = 0;
    for body_line in &definition.body {
        match body_line {
            BodyLine::Sql(text) => {
                bytes += text.len() + 1;
                lines.push(text.clone());
            }
            BodyLine::Include { name: included, line } => {
                let nested = resolve_include(definition, included, *line, definitions, resolved, stack)?;
                depth = depth.max(nested.depth + 1);
                bytes += nested.text.len() + 1;
                lines.push(nested.text);
                for param in nested.params {
                    if !params.contains(&param) {
                        params.push(param);
                    }
                }
            }
        }
        if bytes > MAX_FRAGMENT_BYTES {
            return Err(at(
                &definition.path,
                definition.line,
                format!(
                    "fragment \"{name}\" expands to more than {MAX_FRAGMENT_BYTES} bytes; split it or remove \
                     repeated includes"
                ),
            ));
        }
    }
    if depth > MAX_INCLUDE_DEPTH {
        return Err(at(
            &definition.path,
            definition.line,
            format!("fragment \"{name}\" nests includes more than {MAX_INCLUDE_DEPTH} levels deep"),
        ));
    }
    stack.pop();
    resolved.insert(
        name.to_string(),
        ResolvedFragment {
            text: lines.join("\n"),
            params,
            depth,
            path: definition.path.clone(),
        },
    );
    Ok(())
}

// Resolve the fragment `definition` includes at `line` and return it.
fn resolve_include(
    definition: &Definition,
    included: &str,
    line: usize,
    definitions: &BTreeMap<String, Definition>,
    resolved: &mut BTreeMap<String, ResolvedFragment>,
    stack: &mut Vec<String>,
) -> Result<ResolvedFragment, ScytheError> {
    check_include(definition, included, line, definitions, stack)?;
    resolve(included, definitions, resolved, stack)?;
    Ok(resolved[included].clone())
}

// Reject an include of `definition` whose operand is not a fragment name,
// names no fragment, or closes a cycle through the fragments in `stack`.
fn check_include(
    definition: &Definition,
    included: &str,
    line: usize,
    definitions: &BTreeMap<String, Definition>,
    stack: &[String],
) -> Result<(), ScytheError> {
    if !is_identifier(included) {
        return Err(at(
            &definition.path,
            line,
            format!("`-- @include` takes exactly one fragment name, got \"{included}\""),
        ));
    }
    if !definitions.contains_key(included) {
        return Err(unknown_fragment(&definition.path, line, included, definitions.keys()));
    }
    if let Some(position) = stack.iter().position(|entry| entry == included) {
        let cycle: Vec<&str> = stack[position..].iter().map(String::as_str).chain([included]).collect();
        return Err(at(
            &definition.path,
            line,
            format!("fragment include cycle: {}", cycle.join(" -> ")),
        ));
    }
    Ok(())
}

fn unknown_fragment<'a>(path: &str, line: usize, name: &str, defined: impl Iterator<Item = &'a String>) -> ScytheError {
    let defined: Vec<&str> = defined.map(String::as_str).collect();
    let known = if defined.is_empty() {
        "no fragments are defined".to_string()
    } else {
        format!("defined fragments: {}", defined.join(", "))
    };
    at(path, line, format!("unknown fragment \"{name}\" ({known})"))
}

fn at(path: &str, line: usize, message: String) -> ScytheError {
    ScytheError::invalid_annotation(format!("{path}:{line}: {message}"))
}

/// A `-- @keyword value` line as `(lowercased keyword, trimmed value)`.
pub(crate) type Annotation<'a> = (String, &'a str);

/// The annotation of every line of `text`, `None` for a line that is not one
/// or whose `--` the lexer does not read as a comment start: a line inside a
/// block comment or a multi-line string only looks like an annotation.
pub(crate) fn live_annotations(text: &str, dialect: SqlDialect) -> Vec<Option<Annotation<'_>>> {
    let mut span_starts: Vec<(usize, SqlSpanKind)> = Vec::new();
    let mut offset = 0;
    for (kind, span) in tokenize_sql(text, dialect) {
        span_starts.push((offset, kind));
        offset += span.len();
    }
    let mut line_start = 0;
    text.split_inclusive('\n')
        .map(|raw| {
            let first_char = line_start + raw.len() - raw.trim_start().len();
            line_start += raw.len();
            let covering = span_starts
                .partition_point(|(start, _)| *start <= first_char)
                .checked_sub(1)
                .map(|index| span_starts[index]);
            match covering {
                Some((start, SqlSpanKind::LineComment)) if start == first_char => {
                    read_annotation(raw.trim_end_matches(['\r', '\n']))
                }
                _ => None,
            }
        })
        .collect()
}

// The live-SQL spans of `sql`.
fn code_spans(sql: &str, dialect: SqlDialect) -> Vec<String> {
    tokenize_sql(sql, dialect)
        .into_iter()
        .filter(|(kind, _)| *kind == SqlSpanKind::Code)
        .map(|(_, text)| text)
        .collect()
}

// Every `$N` number in live SQL (never inside a string, identifier or comment).
fn placeholder_numbers(sql: &str, dialect: SqlDialect) -> Vec<i64> {
    let mut numbers = Vec::new();
    for code in code_spans(sql, dialect) {
        let chars: Vec<char> = code.chars().collect();
        for (index, _) in chars.iter().enumerate().filter(|(_, c)| **c == '$') {
            if index > 0 && is_identifier_char(chars[index - 1]) {
                continue;
            }
            let digits: String = chars[index + 1..].iter().take_while(|c| c.is_ascii_digit()).collect();
            if let Ok(number) = digits.parse::<i64>() {
                numbers.push(number);
            }
        }
    }
    numbers
}

// `@name` references in a run of live SQL as `(start, end, name)` byte offsets.
//
// An `@` only starts a reference when it is not glued to a preceding
// identifier character or `@` and an identifier follows, so `a@b`, `@@`
// and `@>` are left alone.
fn references(code: &str) -> Vec<(usize, usize, &str)> {
    let mut found = Vec::new();
    for (start, _) in code.match_indices('@') {
        let before = code[..start].chars().next_back();
        if before.is_some_and(|c| is_identifier_char(c) || c == '@') {
            continue;
        }
        let rest = &code[start + 1..];
        if !rest.chars().next().is_some_and(|c| c.is_ascii_alphabetic() || c == '_') {
            continue;
        }
        let len = rest.find(|c: char| !is_identifier_char(c)).unwrap_or(rest.len());
        found.push((start, start + 1 + len, &rest[..len]));
    }
    found
}

fn named_references(sql: &str, dialect: SqlDialect) -> Vec<String> {
    code_spans(sql, dialect)
        .iter()
        .flat_map(|code| references(code).into_iter().map(|(_, _, name)| name.to_string()))
        .collect()
}

// Replace `@name` in live SQL with `$N` for each `(name, N)` in `mapping`.
fn substitute_params(sql: &str, mapping: &[(&str, i64)]) -> String {
    let mut out = String::with_capacity(sql.len());
    for (kind, text) in tokenize_sql(sql, SqlDialect::PostgreSQL) {
        if kind != SqlSpanKind::Code {
            out.push_str(&text);
            continue;
        }
        let mut last = 0;
        for (start, end, name) in references(&text) {
            let Some((_, number)) = mapping.iter().find(|(param, _)| *param == name) else {
                continue;
            };
            out.push_str(&text[last..start]);
            out.push_str(&format!("${number}"));
            last = end;
        }
        out.push_str(&text[last..]);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const PG: SqlDialect = SqlDialect::PostgreSQL;

    const VISIBLE_TO: &str = "-- @fragment visible_to(@tenant)\ntenant_id = @tenant AND deleted_at IS NULL\n-- @end";

    fn file<'a>(path: &'a str, text: &'a str) -> SourceFile<'a> {
        SourceFile { path, text }
    }

    fn library(text: &str) -> FragmentLibrary {
        FragmentLibrary::collect(&[file("f.sql", text)], PG).unwrap().0
    }

    fn expand(library: &FragmentLibrary, text: &str, dialect: SqlDialect) -> Result<String, ScytheError> {
        library.expand_block(
            &BlockSource {
                path: "q.sql",
                line: 10,
                text,
            },
            dialect,
        )
    }

    fn collect_error(files: &[SourceFile<'_>]) -> String {
        FragmentLibrary::collect(files, PG).unwrap_err().message
    }

    #[test]
    fn is_defined_in_names_only_the_files_that_define_a_fragment() {
        let library = FragmentLibrary::collect(
            &[
                file("defs.sql", "-- shared\n-- @fragment live\ndeleted_at IS NULL\n-- @end"),
                file("queries.sql", "-- @name A\nSELECT 1;"),
            ],
            PG,
        )
        .unwrap()
        .0;
        assert!(library.is_defined_in("defs.sql"));
        assert!(!library.is_defined_in("queries.sql"));
        assert!(!library.is_defined_in("other.sql"));
    }

    #[test]
    fn collect_blanks_definitions_and_keeps_line_numbers() {
        let text = "-- @name A\nSELECT 1;\n-- @fragment f\nx = 1\n-- @end\n-- @name B\nSELECT 2;";
        let (library, stripped) = FragmentLibrary::collect(&[file("a.sql", text)], PG).unwrap();
        assert_eq!(stripped, ["-- @name A\nSELECT 1;\n\n\n\n-- @name B\nSELECT 2;"]);
        let block = "-- @name Q\n-- @returns :one\n-- @include f\n";
        assert_eq!(
            expand(&library, block, PG).unwrap(),
            "-- @name Q\n-- @returns :one\nx = 1"
        );
        assert_eq!(stripped[0].lines().count(), text.lines().count());
    }

    #[test]
    fn a_block_without_include_is_returned_unchanged() {
        let library = library(VISIBLE_TO);
        let text = "-- @name A\n-- @returns :one\nSELECT 1;\n";
        assert_eq!(expand(&library, text, PG).unwrap(), text);
    }

    #[test]
    fn include_replaces_the_line_and_numbers_the_parameter_after_the_query_own() {
        let library = library(VISIBLE_TO);
        let block = "-- @name ListPosts\n-- @returns :many\nSELECT id FROM posts\nWHERE\n-- @include visible_to\nAND created_at > $1;";
        assert_eq!(
            expand(&library, block, PG).unwrap(),
            "-- @name ListPosts\n-- @param $2 tenant\n-- @returns :many\nSELECT id FROM posts\nWHERE\ntenant_id = $2 AND deleted_at IS NULL\nAND created_at > $1;"
        );
    }

    #[test]
    fn first_fragment_parameter_is_one_when_the_query_has_no_placeholder() {
        let library = library(VISIBLE_TO);
        let block = "-- @name A\n-- @returns :many\nSELECT id FROM posts WHERE\n-- @include visible_to\n;";
        assert!(expand(&library, block, PG).unwrap().contains("tenant_id = $1 AND"));
    }

    #[test]
    fn a_parameter_named_like_a_param_annotation_takes_that_number() {
        let library = library(VISIBLE_TO);
        let block = "-- @name A\n-- @returns :many\n-- @param $1 tenant\nSELECT id FROM posts WHERE\n-- @include visible_to\nAND id > $2;";
        let expanded = expand(&library, block, PG).unwrap();
        assert!(expanded.contains("tenant_id = $1 AND deleted_at IS NULL"), "{expanded}");
        assert_eq!(expanded.matches("-- @param").count(), 1, "{expanded}");
    }

    #[test]
    fn a_param_line_inside_a_block_comment_binds_nothing() {
        let library = library(VISIBLE_TO);
        let block =
            "-- @name Q\n-- @returns :many\nSELECT 1 /*\n-- @param $5 tenant\n*/ WHERE\n-- @include visible_to\n;";
        assert_eq!(
            expand(&library, block, PG).unwrap(),
            "-- @name Q\n-- @param $1 tenant\n-- @returns :many\nSELECT 1 /*\n-- @param $5 tenant\n*/ WHERE\ntenant_id = $1 AND deleted_at IS NULL\n;"
        );
    }

    #[test]
    fn a_plain_comment_inside_a_fragment_is_kept() {
        let library = library("-- @fragment f\n-- tidy this up\nx = 1\n-- @end");
        let block = "-- @name Q\n-- @returns :one\n-- @include f\n";
        assert_eq!(
            expand(&library, block, PG).unwrap(),
            "-- @name Q\n-- @returns :one\n-- tidy this up\nx = 1"
        );
    }

    #[test]
    fn any_annotation_inside_a_fragment_is_rejected() {
        let keywords = [
            "returns :one",
            "param $1 id",
            "optional id",
            "type id = int32",
            "variants o = a | b",
            "owner team",
            "todo tidy this",
        ];
        for keyword in keywords {
            let text = format!("-- @fragment f\n-- @{keyword}\nx = 1\n-- @end");
            let word = keyword.split(' ').next().unwrap();
            assert_eq!(
                collect_error(&[file("f.sql", &text)]),
                format!(
                    "f.sql:2: annotation `@{word}` is not allowed inside fragment \"f\" (opened at line 1); a \
                     fragment holds SQL, plain comments and `-- @include` lines, and ends at `-- @end`"
                )
            );
        }
    }

    #[test]
    fn the_same_name_maps_to_the_same_number_across_includes_and_fragments() {
        let defs = "-- @fragment a(@tenant, @actor)\nt = @tenant AND a = @actor AND t2 = @tenant\n-- @end\n\
                    -- @fragment b(@tenant)\nu = @tenant\n-- @end";
        let library = library(defs);
        let block = "-- @name Q\n-- @returns :many\nSELECT 1 WHERE\n-- @include a\nAND\n-- @include b\nAND x = $1;";
        let expanded = expand(&library, block, PG).unwrap();
        assert!(expanded.contains("t = $2 AND a = $3 AND t2 = $2"), "{expanded}");
        assert!(expanded.contains("u = $2"), "{expanded}");
        assert!(
            expanded.contains("-- @param $2 tenant\n-- @param $3 actor"),
            "{expanded}"
        );
    }

    #[test]
    fn nested_includes_propagate_parameters() {
        let defs = format!("{VISIBLE_TO}\n-- @fragment live\n-- @include visible_to\nAND NOT archived\n-- @end");
        let library = library(&defs);
        let block = "-- @name Q\n-- @returns :many\nSELECT 1 WHERE\n-- @include live\n;";
        let expanded = expand(&library, block, PG).unwrap();
        assert!(
            expanded.contains("tenant_id = $1 AND deleted_at IS NULL\nAND NOT archived"),
            "{expanded}"
        );
    }

    #[test]
    fn parameters_are_substituted_in_live_sql_only() {
        let defs = "-- @fragment f(@x)\nname = '@x' AND a = @x -- @x\n AND b @> @x\n-- @end";
        let library = library(defs);
        let block = "-- @name Q\n-- @returns :many\nSELECT 1 WHERE\n-- @include f\n;";
        let expanded = expand(&library, block, PG).unwrap();
        assert!(
            expanded.contains("name = '@x' AND a = $1 -- @x\n AND b @> $1"),
            "{expanded}"
        );
    }

    #[test]
    fn a_fragment_without_parameters_works_on_every_dialect() {
        let library = library("-- @fragment live\ndeleted_at IS NULL\n-- @end");
        let block = "-- @name Q\n-- @returns :many\nSELECT 1 WHERE\n-- @include live\n;";
        for dialect in [
            SqlDialect::MySQL,
            SqlDialect::SQLite,
            SqlDialect::MsSql,
            SqlDialect::Oracle,
        ] {
            assert!(expand(&library, block, dialect).unwrap().contains("deleted_at IS NULL"));
        }
    }

    #[test]
    fn parameters_are_rejected_off_the_postgresql_family() {
        let library = library(VISIBLE_TO);
        let block = "-- @name Q\n-- @returns :many\nSELECT 1 WHERE\n-- @include visible_to\n;";
        let error = expand(&library, block, SqlDialect::MySQL).unwrap_err().message;
        assert!(
            error.starts_with("q.sql:13: fragment \"visible_to\" takes parameters (tenant)"),
            "{error}"
        );
    }

    #[test]
    fn include_errors_point_at_the_include_line_of_the_original_file() {
        let library = library(VISIBLE_TO);
        let block = "-- @name Q\n-- @returns :many\nSELECT 1 WHERE\n-- @include visible_too\n;";
        assert_eq!(
            expand(&library, block, PG).unwrap_err().message,
            "q.sql:13: unknown fragment \"visible_too\" (defined fragments: visible_to)"
        );
    }

    #[test]
    fn unknown_fragment_with_an_empty_library_says_so() {
        let block = "-- @name Q\n-- @returns :many\n-- @include x\n";
        assert_eq!(
            expand(&FragmentLibrary::default(), block, PG).unwrap_err().message,
            "q.sql:12: unknown fragment \"x\" (no fragments are defined)"
        );
    }

    #[test]
    fn rejects_a_bad_include_operand() {
        let block = "-- @name Q\n-- @returns :many\n-- @include a b\n";
        assert_eq!(
            expand(&FragmentLibrary::default(), block, PG).unwrap_err().message,
            "q.sql:12: `-- @include` takes exactly one fragment name, got \"a b\""
        );
    }

    #[test]
    fn definition_errors_name_file_and_line() {
        let cases: Vec<(&str, &str)> = vec![
            (
                "-- @name A\nSELECT 1;\n-- @end",
                "f.sql:3: `-- @end` without a matching `-- @fragment`",
            ),
            (
                "\n-- @fragment f\nx = 1",
                "f.sql:2: fragment \"f\" is never closed; end it with `-- @end`",
            ),
            (
                "-- @fragment f\n-- @fragment g\n-- @end",
                "f.sql:2: `-- @fragment` inside fragment \"f\" (opened at line 1)",
            ),
            (
                "-- @fragment f\nx = 1\n-- @name Q\n-- @end",
                "f.sql:3: annotation `@name` is not allowed inside fragment \"f\" (opened at line 1)",
            ),
            ("-- @fragment f\n-- @end", "f.sql:1: fragment \"f\" has an empty body"),
            (
                "-- @fragment f\nx = $1\n-- @end",
                "f.sql:1: fragment \"f\" uses the numbered placeholder $1",
            ),
            (
                "-- @fragment f(@a)\nx = 1\n-- @end",
                "f.sql:1: fragment \"f\" declares parameter @a but its body never uses it",
            ),
            (
                "-- @fragment f(@a, @a)\nx = @a\n-- @end",
                "f.sql:1: fragment parameter \"@a\" is declared twice",
            ),
            (
                "-- @fragment f(a)\nx = 1\n-- @end",
                "f.sql:1: fragment parameter \"a\" must be written `@name`",
            ),
            (
                "-- @fragment f(@a\nx = @a\n-- @end",
                "f.sql:1: `-- @fragment f(@a`: expected",
            ),
            ("-- @fragment\nx\n-- @end", "f.sql:1: `-- @fragment `: expected"),
            ("-- @fragment 1f\nx\n-- @end", "f.sql:1: `-- @fragment 1f`: expected"),
            (
                "-- @fragment f\n-- @include missing\n-- @end",
                "f.sql:2: unknown fragment \"missing\" (defined fragments: f)",
            ),
        ];
        for (text, expected) in cases {
            let error = collect_error(&[file("f.sql", text)]);
            assert!(error.starts_with(expected), "{text:?}: {error}");
        }
    }

    #[test]
    fn a_numbered_placeholder_in_a_string_or_comment_is_fine() {
        let library = library("-- @fragment f\nx = '$1' -- $2\n-- @end");
        let block = "-- @name Q\n-- @returns :one\n-- @include f\n";
        assert_eq!(
            expand(&library, block, PG).unwrap(),
            "-- @name Q\n-- @returns :one\nx = '$1' -- $2"
        );
    }

    #[test]
    fn rejects_duplicate_names_across_files_naming_both() {
        let error = collect_error(&[
            file("a.sql", "-- @fragment f\nx\n-- @end"),
            file("b.sql", "\n\n-- @fragment f\ny\n-- @end"),
        ]);
        assert_eq!(error, "b.sql:3: fragment \"f\" is already defined at a.sql:1");
    }

    #[test]
    fn rejects_cycles_even_when_nothing_includes_them() {
        let text = "-- @fragment a\n-- @include b\n-- @end\n-- @fragment b\nx\n-- @include c\n-- @end\n\
                    -- @fragment c\n-- @include a\n-- @end";
        assert_eq!(
            collect_error(&[file("f.sql", text)]),
            "f.sql:9: fragment include cycle: a -> b -> c -> a"
        );
    }

    #[test]
    fn rejects_a_fragment_including_itself() {
        assert_eq!(
            collect_error(&[file("f.sql", "-- @fragment a\n-- @include a\n-- @end")]),
            "f.sql:2: fragment include cycle: a -> a"
        );
    }

    #[test]
    fn fragments_are_visible_across_files() {
        let (library, stripped) = FragmentLibrary::collect(
            &[
                file("fragments.sql", VISIBLE_TO),
                file("queries.sql", "-- @name A\n-- @returns :one\nSELECT 1;"),
            ],
            PG,
        )
        .unwrap();
        assert_eq!(stripped[1], "-- @name A\n-- @returns :one\nSELECT 1;");
        let block = "-- @name Q\n-- @returns :many\nSELECT 1 WHERE\n-- @include visible_to\n;";
        assert!(expand(&library, block, PG).is_ok());
    }

    #[test]
    fn at_signs_that_are_operators_are_not_references() {
        assert!(references("a @> b AND c @@ d AND e@f").is_empty());
        assert_eq!(references("x = @tenant").len(), 1);
    }

    #[test]
    fn positional_param_forms() {
        assert_eq!(
            positional_param("$2 tenant: the tenant"),
            Some(("tenant".to_string(), 2))
        );
        assert_eq!(positional_param("$2"), None);
        assert_eq!(positional_param("tenant: docs only"), None);
        assert_eq!(positional_param("$0 tenant"), None);
    }

    #[test]
    fn a_fragment_with_parameters_included_twice_reuses_its_number() {
        let library = library(VISIBLE_TO);
        let block =
            "-- @name Q\n-- @returns :many\nSELECT 1 WHERE\n-- @include visible_to\nOR\n-- @include visible_to\n;";
        assert_eq!(
            expand(&library, block, PG).unwrap(),
            "-- @name Q\n-- @param $1 tenant\n-- @returns :many\nSELECT 1 WHERE\ntenant_id = $1 AND deleted_at IS NULL\nOR\ntenant_id = $1 AND deleted_at IS NULL\n;"
        );
    }

    #[test]
    fn parameters_are_accepted_exactly_on_the_numbered_placeholder_engines() {
        let library = library(VISIBLE_TO);
        let block = "-- @name Q\n-- @returns :many\nSELECT 1 WHERE\n-- @include visible_to\n;";
        let cases = [
            ("postgresql", true),
            ("postgres", true),
            ("pg", true),
            ("cockroachdb", true),
            ("crdb", true),
            ("redshift", true),
            ("duckdb", true),
            ("mysql", false),
            ("sqlite", false),
            ("mssql", false),
            ("oracle", false),
            ("snowflake", false),
        ];
        for (engine, accepted) in cases {
            let dialect = SqlDialect::from_str(engine).unwrap();
            assert_eq!(expand(&library, block, dialect).is_ok(), accepted, "{engine}");
        }
        for engine in POSTGRESQL_DIALECT_ENGINES {
            assert!(cases.contains(&(engine, true)), "{engine}");
        }
    }

    #[test]
    fn the_parameter_error_lists_the_supported_engines() {
        let library = library(VISIBLE_TO);
        let block = "-- @name Q\n-- @returns :many\nSELECT 1 WHERE\n-- @include visible_to\n;";
        assert_eq!(
            expand(&library, block, SqlDialect::MySQL).unwrap_err().message,
            "q.sql:13: fragment \"visible_to\" takes parameters (tenant), which need `$N` placeholders; only the \
             engines postgresql, postgres, pg, cockroachdb, crdb, duckdb, redshift support them. Use a fragment \
             without parameters on this engine"
        );
    }

    #[test]
    fn an_include_inside_a_block_comment_or_string_is_text() {
        let cases = [
            "-- @name Q\n-- @returns :one\nSELECT 1 /* start\n-- @include missing\n*/;",
            "-- @name Q\n-- @returns :one\nSELECT 'start\n-- @include missing\n' AS text;",
        ];
        for block in cases {
            assert_eq!(
                expand(&FragmentLibrary::default(), block, PG).unwrap(),
                block,
                "{block}"
            );
        }
    }

    #[test]
    fn an_include_after_a_closed_block_comment_is_live() {
        let library = library("-- @fragment live\ndeleted_at IS NULL\n-- @end");
        let block =
            "-- @name Q\n-- @returns :many\nSELECT 1 /* note\n-- @include missing\n*/ WHERE\n-- @include live\n;";
        assert_eq!(
            expand(&library, block, PG).unwrap(),
            "-- @name Q\n-- @returns :many\nSELECT 1 /* note\n-- @include missing\n*/ WHERE\ndeleted_at IS NULL\n;"
        );
    }

    #[test]
    fn fragment_markers_inside_a_block_comment_or_string_define_nothing() {
        let cases = [
            "/*\n-- @fragment f\nx = 1\n-- @end\n*/\n-- @name A\n-- @returns :one\nSELECT 1;",
            "-- @name A\n-- @returns :one\nSELECT '\n-- @fragment f\n' AS a, '\n-- @end\n' AS b;",
        ];
        for text in cases {
            let (library, stripped) = FragmentLibrary::collect(&[file("f.sql", text)], PG).unwrap();
            let include = "-- @name Q\n-- @returns :one\n-- @include f\n";
            assert_eq!(
                expand(&library, include, PG).unwrap_err().message,
                "q.sql:12: unknown fragment \"f\" (no fragments are defined)",
                "{text}"
            );
            assert_eq!(stripped, [text], "{text}");
        }
    }

    #[test]
    fn a_mysql_backtick_name_can_span_lines_where_postgresql_sees_a_comment() {
        let text = "-- @name A\n-- @returns :one\nSELECT `a\n-- @end\n` FROM t;";
        let (library, stripped) = FragmentLibrary::collect(&[file("f.sql", text)], SqlDialect::MySQL).unwrap();
        let include = "-- @name Q\n-- @returns :one\n-- @include a\n";
        assert_eq!(
            expand(&library, include, SqlDialect::MySQL).unwrap_err().message,
            "q.sql:12: unknown fragment \"a\" (no fragments are defined)"
        );
        assert_eq!(stripped, [text]);
        assert_eq!(
            FragmentLibrary::collect(&[file("f.sql", text)], PG)
                .unwrap_err()
                .message,
            "f.sql:4: `-- @end` without a matching `-- @fragment`"
        );
    }

    #[test]
    fn a_mysql_fragment_with_a_backslash_escaped_quote_is_lexed_as_mysql() {
        let text = "-- @fragment note\nlabel = 'it\\'s $1 off'\n-- @end";
        let (library, _) = FragmentLibrary::collect(&[file("f.sql", text)], SqlDialect::MySQL).unwrap();
        let block = "-- @name Q\n-- @returns :one\n-- @include note\n";
        assert_eq!(
            expand(&library, block, SqlDialect::MySQL).unwrap(),
            "-- @name Q\n-- @returns :one\nlabel = 'it\\'s $1 off'"
        );
    }

    fn doubling_chain(length: usize) -> String {
        let mut text = "-- @fragment f0\nx = 1\n-- @end\n".to_string();
        for n in 1..length {
            text.push_str(&format!(
                "-- @fragment f{n}\n-- @include f{p}\n-- @include f{p}\n-- @end\n",
                p = n - 1
            ));
        }
        text
    }

    #[test]
    fn a_doubling_chain_of_includes_is_rejected_once_it_exceeds_the_size_limit() {
        let error = collect_error(&[file("f.sql", &doubling_chain(25))]);
        assert!(
            error.starts_with("f.sql:")
                && error.ends_with(
                    "fragment \"f16\" expands to more than 262144 bytes; split it or remove repeated includes"
                ),
            "{error}"
        );
    }

    #[test]
    fn includes_nested_deeper_than_the_limit_are_rejected() {
        let mut text = "-- @fragment f0\nx = 1\n-- @end\n".to_string();
        for n in 1..=17 {
            text.push_str(&format!("-- @fragment f{n}\n-- @include f{}\n-- @end\n", n - 1));
        }
        let error = collect_error(&[file("f.sql", &text)]);
        assert!(
            error.ends_with("fragment \"f17\" nests includes more than 16 levels deep"),
            "{error}"
        );
        let within_limit = text.replace("-- @fragment f17\n-- @include f16\n-- @end\n", "");
        assert!(FragmentLibrary::collect(&[file("f.sql", &within_limit)], PG).is_ok());
    }

    #[test]
    fn a_very_long_include_chain_is_rejected_without_overflowing_the_stack() {
        let length = 20_000;
        let mut text = "-- @fragment f0\nx = 1\n-- @end\n".to_string();
        for n in 1..length {
            text.push_str(&format!("-- @fragment f{n}\n-- @include f{}\n-- @end\n", n - 1));
        }
        let error = std::thread::Builder::new()
            .stack_size(256 * 1024)
            .spawn(move || FragmentLibrary::collect(&[file("f.sql", &text)], PG).map(|_| ()))
            .unwrap()
            .join()
            .expect("resolving the chain must not overflow a small stack")
            .unwrap_err()
            .message;
        assert!(
            error.starts_with("f.sql:") && error.ends_with("nests includes more than 16 levels deep"),
            "{error}"
        );
    }

    #[test]
    fn a_parameter_cannot_be_numbered_past_the_largest_placeholder() {
        let library = library(VISIBLE_TO);
        let block = "-- @name Q\n-- @returns :many\n-- @param $9223372036854775807 other\nSELECT 1 WHERE\n\
                     -- @include visible_to\n;";
        assert_eq!(
            expand(&library, block, PG).unwrap_err().message,
            "q.sql:14: placeholder number too large to number a fragment parameter"
        );
    }
}
