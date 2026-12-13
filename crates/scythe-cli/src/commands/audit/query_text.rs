//! A query file as `scythe audit` reads it: every `-- @include` expanded and
//! every `-- @variants` block expanded to each of its combinations, so the
//! security rules see ordinary SQL (`@name` parameters and `{{marker}}`s are
//! not valid SQL), examine the SQL of a fragment once per query that includes
//! it and examine every shape a variant query can take.

use scythe_core::dialect::SqlDialect;
use scythe_core::errors::ScytheError;
use scythe_core::fragments::{BlockSource, FragmentLibrary};
use scythe_core::parser::{parse_query_with_dialect, read_annotation};
use scythe_core::variants::{self, uses_variants};

use crate::commands::shared::{QueryFileText, split_query_blocks};

/// One audited text of a query file: every variant block holds one combination
/// of its options, and where each of its lines came from.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct AuditText {
    pub text: String,
    /// `origins[n - 1]` is the 1-based line of the original file that line `n`
    /// of `text` stands for.
    origins: Vec<usize>,
    /// `(first_line, last_line, label)` of every variant block of the original
    /// file, `label` naming the combination this text holds of it.
    variant_blocks: Vec<(usize, usize, String)>,
}

impl AuditText {
    /// The line of the original file that line `line` of the audited text stands for.
    pub fn original_line(&self, line: usize) -> usize {
        line.checked_sub(1)
            .and_then(|index| self.origins.get(index))
            .copied()
            .unwrap_or(line)
    }

    /// The combination this text holds of the variant block containing the
    /// original line `line`, or `None` when no variant block contains it.
    pub fn variant_label(&self, line: usize) -> Option<&str> {
        self.variant_blocks
            .iter()
            .find(|(first, last, _)| (*first..=*last).contains(&line))
            .map(|(_, _, label)| label.as_str())
    }
}

/// Expand `file` (its fragment definitions already blanked out) for auditing.
///
/// Returns one text per combination index: text `k` holds combination `k` of
/// every variant block (a block with fewer combinations repeats its last), so
/// the texts together cover every combination of every block. A file without
/// variants yields one text.
///
/// A block's expansion can add lines (a fragment's body, the `-- @param` lines
/// declaring its parameters); lines inside an expanded block are attributed to
/// the original line they would have had without the additions, so a finding on
/// a statement points at the statement in the file the user wrote.
pub(super) fn expand_for_audit(
    library: &FragmentLibrary,
    file: &QueryFileText,
    dialect: SqlDialect,
) -> Result<Vec<AuditText>, ScytheError> {
    let blocks = split_query_blocks(&file.content);
    let prelude = blocks.first().map_or(usize::MAX, |(line, _)| line - 1);
    let mut expanded_blocks = Vec::new();
    for (first_line, text) in &blocks {
        let source = BlockSource {
            path: &file.path,
            line: *first_line,
            text,
        };
        let expanded = library.expand_block(&source, dialect)?;
        let injected = param_lines(&expanded).saturating_sub(param_lines(text));
        let combinations = combinations(&expanded, dialect);
        expanded_blocks.push((*first_line, text.lines().count(), injected, combinations));
    }
    let text_count = expanded_blocks
        .iter()
        .map(|(_, _, _, combinations)| combinations.len())
        .max()
        .unwrap_or(1);
    Ok((0..text_count)
        .map(|k| {
            let mut lines: Vec<String> = Vec::new();
            let mut origins: Vec<usize> = Vec::new();
            let mut variant_blocks = Vec::new();
            for (index, line) in file.content.lines().take(prelude).enumerate() {
                lines.push(line.to_string());
                origins.push(index + 1);
            }
            for (first_line, line_count, injected, combinations) in &expanded_blocks {
                let (label, sql) = &combinations[k.min(combinations.len() - 1)];
                let last_original = line_count.saturating_sub(1);
                if let Some(label) = label {
                    variant_blocks.push((*first_line, first_line + last_original, label.clone()));
                }
                for (offset, line) in sql.lines().enumerate() {
                    lines.push(line.to_string());
                    origins.push(first_line + offset.saturating_sub(*injected).min(last_original));
                }
            }
            AuditText {
                text: lines.join("\n"),
                origins,
                variant_blocks,
            }
        })
        .collect())
}

fn param_lines(text: &str) -> usize {
    text.lines()
        .filter_map(read_annotation)
        .filter(|(keyword, _)| keyword == "param")
        .count()
}

/// Every combination of `block` as `(label, text)`: `block` with each
/// `{{marker}}` replaced by one option of its variant, labelled with the
/// options chosen. A block that uses no variants or does not parse (the
/// unparsed marker then surfaces as an unparseable statement) is its only
/// combination, unlabelled.
fn combinations(block: &str, dialect: SqlDialect) -> Vec<(Option<String>, String)> {
    let unchanged = || vec![(None, block.to_string())];
    if !uses_variants(block, dialect) {
        return unchanged();
    }
    let Some(template) = parse_query_with_dialect(block, &dialect)
        .ok()
        .and_then(|query| query.variants)
    else {
        return unchanged();
    };
    let all = variants::combinations(&template.specs);
    if all.is_empty() {
        return unchanged();
    }
    all.iter()
        .map(|choice| {
            (
                Some(variants::describe(&template.specs, choice)),
                variants::expand(block, dialect, &template.specs, choice),
            )
        })
        .collect()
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
        let audited = expand_for_audit(&FragmentLibrary::default(), &file(content), PG)
            .unwrap()
            .remove(0);
        assert_eq!(audited.text, content);
        for line in 1..=7 {
            assert_eq!(audited.original_line(line), line);
        }
    }

    #[test]
    fn an_include_is_expanded_and_the_statement_keeps_its_original_line() {
        let library = library("-- @fragment visible_to(@tenant)\ntenant_id = @tenant\nAND deleted_at IS NULL\n-- @end");
        let content = "-- @name A\n-- @returns :many\nSELECT id FROM posts\nWHERE\n-- @include visible_to\n;\n-- @name B\n-- @returns :one\nSELECT 2;";
        let audited = expand_for_audit(&library, &file(content), PG).unwrap().remove(0);
        assert_eq!(
            audited.text,
            "-- @name A\n-- @param $1 tenant\n-- @returns :many\nSELECT id FROM posts\nWHERE\ntenant_id = $1\nAND deleted_at IS NULL\n;\n-- @name B\n-- @returns :one\nSELECT 2;"
        );
        assert_eq!(audited.original_line(4), 3, "SELECT of A");
        assert_eq!(audited.original_line(9), 7, "-- @name B");
        assert_eq!(audited.original_line(11), 9, "SELECT of B");
    }

    #[test]
    fn a_variant_block_is_audited_as_every_combination() {
        let content =
            "-- @name A\n-- @returns :many\n-- @variants col = email | id\nSELECT id FROM users ORDER BY {{col}};";
        let audited = expand_for_audit(&FragmentLibrary::default(), &file(content), PG).unwrap();
        let texts: Vec<&str> = audited.iter().map(|a| a.text.as_str()).collect();
        assert_eq!(
            texts,
            [
                "-- @name A\n-- @returns :many\n-- @variants col = email | id\nSELECT id FROM users ORDER BY email;",
                "-- @name A\n-- @returns :many\n-- @variants col = email | id\nSELECT id FROM users ORDER BY id;",
            ]
        );
        assert_eq!(audited[1].variant_label(4), Some("col = id"));
        assert_eq!(audited[1].variant_label(1), Some("col = id"));
        assert_eq!(audited[1].original_line(4), 4);
    }

    #[test]
    fn a_block_with_fewer_combinations_repeats_its_last_and_a_plain_block_has_no_label() {
        let content = "-- @name A\n-- @returns :many\n-- @variants col = email | id | name\nSELECT id FROM users ORDER BY {{col}};\n-- @name B\n-- @returns :many\n-- @variants dir = asc | desc\nSELECT id FROM users ORDER BY id {{dir}};\n-- @name C\n-- @returns :one\nSELECT 1;";
        let audited = expand_for_audit(&FragmentLibrary::default(), &file(content), PG).unwrap();
        assert_eq!(audited.len(), 3);
        assert_eq!(audited[2].variant_label(8), Some("dir = desc"));
        assert_eq!(audited[2].variant_label(4), Some("col = name"));
        assert_eq!(audited[2].variant_label(11), None);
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
        .unwrap()
        .remove(0);
        assert_eq!(audited.original_line(0), 0);
        assert_eq!(audited.original_line(99), 99);
    }
}
