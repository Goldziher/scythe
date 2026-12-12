//! A query file as `scythe audit` reads it: every `-- @include` expanded and
//! every `-- @variants` block reduced to its first combination, so the
//! security rules see ordinary SQL (`@name` parameters and `{{marker}}`s are
//! not valid SQL) and examine the SQL of a fragment once per query that
//! includes it.

use scythe_core::dialect::SqlDialect;
use scythe_core::errors::ScytheError;
use scythe_core::fragments::{BlockSource, FragmentLibrary};
use scythe_core::parser::{parse_query_with_dialect, read_annotation};
use scythe_core::variants::{self, uses_variants};

use crate::commands::shared::{QueryFileText, split_query_blocks};

/// The audited text of a query file and where each of its lines came from.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct AuditText {
    pub text: String,
    /// `origins[n - 1]` is the 1-based line of the original file that line `n`
    /// of `text` stands for.
    origins: Vec<usize>,
}

impl AuditText {
    /// The line of the original file that line `line` of the audited text stands for.
    pub fn original_line(&self, line: usize) -> usize {
        line.checked_sub(1)
            .and_then(|index| self.origins.get(index))
            .copied()
            .unwrap_or(line)
    }
}

/// Expand `file` (its fragment definitions already blanked out) for auditing.
///
/// A block's expansion can add lines (a fragment's body, the `-- @param` lines
/// declaring its parameters); lines inside an expanded block are attributed to
/// the original line they would have had without the additions, so a finding on
/// a statement points at the statement in the file the user wrote.
pub(super) fn expand_for_audit(
    library: &FragmentLibrary,
    file: &QueryFileText,
    dialect: SqlDialect,
) -> Result<AuditText, ScytheError> {
    let blocks = split_query_blocks(&file.content);
    let prelude = blocks.first().map_or(usize::MAX, |(line, _)| line - 1);
    let mut lines: Vec<String> = Vec::new();
    let mut origins: Vec<usize> = Vec::new();
    for (index, line) in file.content.lines().take(prelude).enumerate() {
        lines.push(line.to_string());
        origins.push(index + 1);
    }
    for (first_line, text) in &blocks {
        let source = BlockSource {
            path: &file.path,
            line: *first_line,
            text,
        };
        let expanded = library.expand_block(&source, dialect)?;
        let injected = param_lines(&expanded).saturating_sub(param_lines(text));
        let last_original = text.lines().count().saturating_sub(1);
        for (offset, line) in first_combination(&expanded, dialect).lines().enumerate() {
            lines.push(line.to_string());
            origins.push(first_line + offset.saturating_sub(injected).min(last_original));
        }
    }
    Ok(AuditText {
        text: lines.join("\n"),
        origins,
    })
}

fn param_lines(text: &str) -> usize {
    text.lines()
        .filter_map(read_annotation)
        .filter(|(keyword, _)| keyword == "param")
        .count()
}

/// `block` with every `{{marker}}` replaced by the first option of its variant,
/// or `block` unchanged when it uses no variants or does not parse (the
/// unparsed marker then surfaces as an unparseable statement).
fn first_combination(block: &str, dialect: SqlDialect) -> String {
    if !uses_variants(block, dialect) {
        return block.to_string();
    }
    let Some(template) = parse_query_with_dialect(block, &dialect)
        .ok()
        .and_then(|query| query.variants)
    else {
        return block.to_string();
    };
    let first = variants::combinations(&template.specs)
        .into_iter()
        .next()
        .unwrap_or_default();
    variants::expand(block, dialect, &template.specs, &first)
}

#[cfg(test)]
mod tests {
    use super::*;

    const PG: SqlDialect = SqlDialect::PostgreSQL;

    fn library(definitions: &str) -> FragmentLibrary {
        let source = scythe_core::fragments::SourceFile {
            path: "f.sql",
            text: definitions,
        };
        FragmentLibrary::collect(&[source], PG).unwrap().0
    }

    fn file(content: &str) -> QueryFileText {
        QueryFileText {
            path: "q.sql".to_string(),
            content: content.to_string(),
        }
    }

    #[test]
    fn a_file_without_fragments_or_variants_is_unchanged_and_keeps_its_lines() {
        let content = "-- header\n-- @name A\n-- @returns :one\nSELECT 1;\n-- @name B\n-- @returns :one\nSELECT 2;";
        let audited = expand_for_audit(&FragmentLibrary::default(), &file(content), PG).unwrap();
        assert_eq!(audited.text, content);
        for line in 1..=7 {
            assert_eq!(audited.original_line(line), line);
        }
    }

    #[test]
    fn an_include_is_expanded_and_the_statement_keeps_its_original_line() {
        let library = library("-- @fragment visible_to(@tenant)\ntenant_id = @tenant\nAND deleted_at IS NULL\n-- @end");
        let content = "-- @name A\n-- @returns :many\nSELECT id FROM posts\nWHERE\n-- @include visible_to\n;\n-- @name B\n-- @returns :one\nSELECT 2;";
        let audited = expand_for_audit(&library, &file(content), PG).unwrap();
        assert_eq!(
            audited.text,
            "-- @name A\n-- @param $1 tenant\n-- @returns :many\nSELECT id FROM posts\nWHERE\ntenant_id = $1\nAND deleted_at IS NULL\n;\n-- @name B\n-- @returns :one\nSELECT 2;"
        );
        assert_eq!(audited.original_line(4), 3, "SELECT of A");
        assert_eq!(audited.original_line(9), 7, "-- @name B");
        assert_eq!(audited.original_line(11), 9, "SELECT of B");
    }

    #[test]
    fn a_variant_block_is_audited_as_its_first_combination() {
        let content =
            "-- @name A\n-- @returns :many\n-- @variants col = email | id\nSELECT id FROM users ORDER BY {{col}};";
        let audited = expand_for_audit(&FragmentLibrary::default(), &file(content), PG).unwrap();
        assert_eq!(
            audited.text,
            "-- @name A\n-- @returns :many\n-- @variants col = email | id\nSELECT id FROM users ORDER BY email;"
        );
    }

    #[test]
    fn a_failed_include_names_the_file_and_line() {
        let content = "-- @name A\n-- @returns :one\n-- @include missing\n;";
        let error = expand_for_audit(&FragmentLibrary::default(), &file(content), PG).unwrap_err();
        assert_eq!(
            error.message,
            "q.sql:3: unknown fragment \"missing\" (no fragments are defined)"
        );
    }

    #[test]
    fn original_line_falls_back_to_the_line_itself_past_the_end() {
        let audited = expand_for_audit(
            &FragmentLibrary::default(),
            &file("-- @name A\n-- @returns :one\nSELECT 1;"),
            PG,
        )
        .unwrap();
        assert_eq!(audited.original_line(0), 0);
        assert_eq!(audited.original_line(99), 99);
    }
}
