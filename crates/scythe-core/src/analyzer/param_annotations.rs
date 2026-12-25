//! Annotations that adjust an inferred parameter: `@nullable`, `@nonnull`,
//! `@json`, `@nullable_elements` and `@optional`.
//!
//! Every one names its target the same way ([`resolve_target`]): `$N` selects
//! the parameter at that position, a bare name selects every parameter of that
//! name (before duplicates are renamed), and a renamed name (`id_1`) selects
//! just that one. For `@nullable`, `@nonnull` and `@json` a bare name that
//! names an output column means the column (their long-standing meaning), and
//! the parameter otherwise.

use crate::errors::ScytheError;
use crate::parser::{Annotations, JSON_TYPED_PREFIX, JsonMapping};

use super::helpers::{disambiguate_duplicate_names, parse_placeholder, strip_nullable};
use super::options::ArrayElements;
use super::types::{AnalyzedColumn, AnalyzedParam};

// The custom annotation that makes array parameter elements nullable.
const NULLABLE_ELEMENTS_KEYWORD: &str = "nullable_elements";

// The neutral type a parameter must have for `@json` to type it.
const JSON_NEUTRAL_TYPE: &str = "json";

// What a target of `@nullable`, `@nonnull` and `@json` may name.
const COLUMN_OR_PARAMETER: &str = "output column or parameter";

/// The positions of the parameters `target` selects, in parameter order; empty
/// when it names none.
pub(super) fn resolve_target(params: &[AnalyzedParam], target: &str) -> Vec<i64> {
    if let Some(position) = parse_placeholder(target) {
        return params
            .iter()
            .filter(|param| param.position == position)
            .map(|param| param.position)
            .collect();
    }
    let mut renamed: Vec<String> = params.iter().map(|param| param.name.clone()).collect();
    disambiguate_duplicate_names(renamed.iter_mut());
    params
        .iter()
        .zip(&renamed)
        .filter(|(param, renamed_name)| param.name == target || renamed_name.as_str() == target)
        .map(|(param, _)| param.position)
        .collect()
}

/// The positions every target selects, each position once, in the order the
/// targets name them.
pub(super) fn resolve_targets<'a>(params: &[AnalyzedParam], targets: impl IntoIterator<Item = &'a String>) -> Vec<i64> {
    let mut positions = Vec::new();
    for position in targets.into_iter().flat_map(|target| resolve_target(params, target)) {
        if !positions.contains(&position) {
            positions.push(position);
        }
    }
    positions
}

// [`resolve_target`], but a target that selects nothing is an error naming
// the annotation and what it may target.
fn require_target(
    params: &[AnalyzedParam],
    target: &str,
    annotation: &str,
    what: &str,
) -> Result<Vec<i64>, ScytheError> {
    let positions = resolve_target(params, target);
    if positions.is_empty() {
        return Err(ScytheError::invalid_annotation(format!(
            "@{annotation} references unknown {what} '{target}'"
        )));
    }
    Ok(positions)
}

// The parameters at `positions`.
fn params_at<'a>(params: &'a mut [AnalyzedParam], positions: &'a [i64]) -> impl Iterator<Item = &'a mut AnalyzedParam> {
    params
        .iter_mut()
        .filter(move |param| positions.contains(&param.position))
}

// Whether a bare `target` names an output column, which then takes it.
fn names_output_column(columns: &[AnalyzedColumn], target: &str) -> bool {
    parse_placeholder(target).is_none() && columns.iter().any(|column| column.name == target)
}

/// Resolve the `@optional` names to the positions of the parameters they
/// select, before duplicate parameter names are renamed.
///
/// A target that selects no parameter is an error, so a misspelt name cannot
/// silently do nothing.
pub(super) fn resolve_optional_positions(names: &[String], params: &[AnalyzedParam]) -> Result<Vec<i64>, ScytheError> {
    for name in names {
        require_target(params, name, "optional", "parameter")?;
    }
    Ok(resolve_targets(params, names))
}

/// Reject `@nonnull` on a parameter that `@optional` also selects: an optional
/// parameter accepts NULL by definition, so the two cannot both hold.
pub(super) fn reject_nonnull_optional(
    nonnull_targets: &[String],
    columns: &[AnalyzedColumn],
    params: &[AnalyzedParam],
    optional_positions: &[i64],
) -> Result<(), ScytheError> {
    for target in nonnull_targets {
        if names_output_column(columns, target) {
            continue;
        }
        if resolve_target(params, target)
            .iter()
            .any(|position| optional_positions.contains(position))
        {
            return Err(ScytheError::invalid_annotation(format!(
                "@nonnull {target} conflicts with @optional: an optional parameter accepts NULL"
            )));
        }
    }
    Ok(())
}

/// Apply `@nullable <param>` / `@nullable $N` (the parameter accepts NULL with
/// no change to the SQL) and `@nonnull <param>` / `@nonnull $N` (the parameter
/// does not, whatever was inferred).
///
/// `@nonnull` runs last, as it does for output columns. A target that names no
/// output column and no parameter is an error, so a misspelt name cannot
/// silently do nothing.
pub(super) fn apply_nullability_overrides(
    annotations: &Annotations,
    columns: &[AnalyzedColumn],
    params: &mut [AnalyzedParam],
) -> Result<(), ScytheError> {
    set_nullability(&annotations.nullable_overrides, "nullable", true, columns, params)?;
    set_nullability(&annotations.nonnull_overrides, "nonnull", false, columns, params)
}

fn set_nullability(
    targets: &[String],
    annotation: &str,
    nullable: bool,
    columns: &[AnalyzedColumn],
    params: &mut [AnalyzedParam],
) -> Result<(), ScytheError> {
    for target in targets {
        if names_output_column(columns, target) {
            continue;
        }
        let positions = require_target(params, target, annotation, COLUMN_OR_PARAMETER)?;
        for param in params_at(params, &positions) {
            param.nullable = nullable;
        }
    }
    Ok(())
}

/// Apply `@json <param> = Type` / `@json $N = Type` to a `json` parameter.
///
/// Mappings whose target is an output column are left to the column pass. A
/// target that names no output column and no parameter (an unknown `$N` or a
/// misspelt name) and a parameter that is not `json` are errors, so a typo
/// cannot silently do nothing. The parser has already checked that every type
/// is a type name.
pub(super) fn apply_json_param_mappings(
    mappings: &[JsonMapping],
    columns: &[AnalyzedColumn],
    params: &mut [AnalyzedParam],
) -> Result<(), ScytheError> {
    for mapping in mappings {
        let target = mapping.column.as_str();
        if names_output_column(columns, target) {
            continue;
        }
        let positions = require_target(params, target, "json", COLUMN_OR_PARAMETER)?;
        for param in params_at(params, &positions) {
            let current = param.neutral_type.as_str();
            if current != JSON_NEUTRAL_TYPE && !current.starts_with(JSON_TYPED_PREFIX) {
                return Err(ScytheError::invalid_annotation(format!(
                    "@json {target} = {} targets a parameter of type {current}; only a json/jsonb parameter can be typed",
                    mapping.rust_type
                )));
            }
            param.neutral_type = format!("json_typed<{}>", mapping.rust_type);
        }
    }
    Ok(())
}

/// Under the `array_elements = "nullable"` default, make the elements of every
/// array parameter nullable. `-- @nullable_elements` on a parameter that is
/// already nullable changes nothing, so the annotation still applies.
pub(super) fn apply_default_array_elements(default: ArrayElements, params: &mut [AnalyzedParam]) {
    if default != ArrayElements::Nullable {
        return;
    }
    for param in params {
        if let Some(neutral_type) = nullable_elements(&param.neutral_type) {
            param.neutral_type = neutral_type;
        }
    }
}

/// Apply `-- @nullable_elements <param>[, <param>...]` to array parameters:
/// `array<T>` becomes `array<nullable<T>>`.
///
/// The annotation is read from `annotations.custom`, the query's custom
/// (non-native) annotation list, so no `Annotations { .. }` literal has to
/// spell it out.
pub(super) fn apply_nullable_elements(
    annotations: &Annotations,
    params: &mut [AnalyzedParam],
) -> Result<(), ScytheError> {
    for annotation in annotations
        .custom
        .iter()
        .filter(|annotation| annotation.name == NULLABLE_ELEMENTS_KEYWORD)
    {
        let targets: Vec<&str> = annotation
            .value
            .split(',')
            .map(str::trim)
            .filter(|target| !target.is_empty())
            .collect();
        if targets.is_empty() {
            return Err(ScytheError::invalid_annotation(
                "@nullable_elements requires an array parameter name or $N (e.g. `-- @nullable_elements ids`)",
            ));
        }
        for target in targets {
            let positions = require_target(params, target, NULLABLE_ELEMENTS_KEYWORD, "parameter")?;
            for param in params_at(params, &positions) {
                param.neutral_type = nullable_elements(&param.neutral_type).ok_or_else(|| {
                    ScytheError::invalid_annotation(format!(
                        "@nullable_elements applies to array parameters; '{target}' is {}",
                        param.neutral_type
                    ))
                })?;
            }
        }
    }
    Ok(())
}

// `array<T>` -> `array<nullable<T>>`; `None` for a type that is not an array.
// An element that is already nullable is left as it is.
fn nullable_elements(neutral_type: &str) -> Option<String> {
    let element = neutral_type.strip_prefix("array<")?.strip_suffix('>')?.trim();
    if strip_nullable(element).is_some() {
        return Some(neutral_type.to_string());
    }
    Some(format!("array<nullable<{element}>>"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parser::CustomAnnotation;

    fn param(name: &str, position: i64, neutral_type: &str, nullable: bool) -> AnalyzedParam {
        AnalyzedParam {
            name: name.to_string(),
            neutral_type: neutral_type.to_string(),
            nullable,
            position,
            source_relation: None,
            sql_type: None,
        }
    }

    /// Two parameters called `id` and one called `status`, as inferred before
    /// duplicate names are renamed.
    fn duplicated(neutral_type: &str, nullable: bool) -> Vec<AnalyzedParam> {
        vec![
            param("id", 1, neutral_type, nullable),
            param("id", 2, neutral_type, nullable),
            param("status", 3, neutral_type, nullable),
        ]
    }

    fn nullability(params: &[AnalyzedParam]) -> Vec<bool> {
        params.iter().map(|param| param.nullable).collect()
    }

    fn types(params: &[AnalyzedParam]) -> Vec<&str> {
        params.iter().map(|param| param.neutral_type.as_str()).collect()
    }

    fn strings(values: &[&str]) -> Vec<String> {
        values.iter().map(ToString::to_string).collect()
    }

    fn custom(name: &str, value: &str) -> CustomAnnotation {
        CustomAnnotation {
            name: name.to_string(),
            value: value.to_string(),
            line: 1,
            suggested_keyword: None,
        }
    }

    fn error_of(result: Result<(), ScytheError>) -> String {
        result.expect_err("the annotation is rejected").to_string()
    }

    #[test]
    fn a_target_selects_by_position_by_bare_name_or_by_renamed_name() {
        let params = duplicated("int32", false);
        for (target, expected) in [
            ("id", vec![1, 2]),
            ("id_1", vec![1]),
            ("id_2", vec![2]),
            ("status", vec![3]),
            ("$2", vec![2]),
            ("$9", vec![]),
            ("id_3", vec![]),
            ("nope", vec![]),
        ] {
            assert_eq!(resolve_target(&params, target), expected, "{target}");
        }
    }

    #[test]
    fn several_targets_select_each_position_once_in_the_order_named() {
        let params = duplicated("int32", false);
        assert_eq!(
            resolve_targets(&params, &strings(&["status", "id_2", "id"])),
            vec![3, 2, 1]
        );
        assert_eq!(resolve_targets(&params, &strings(&["$1", "id"])), vec![1, 2]);
    }

    #[test]
    fn optional_resolves_a_bare_name_to_every_duplicate_a_renamed_name_to_one_and_a_position() {
        let params = duplicated("int32", false);
        let resolve = |names: &[&str]| resolve_optional_positions(&strings(names), &params);
        assert_eq!(resolve(&["id"]).unwrap(), vec![1, 2]);
        assert_eq!(resolve(&["id_1"]).unwrap(), vec![1]);
        assert_eq!(resolve(&["id_2"]).unwrap(), vec![2]);
        assert_eq!(resolve(&["$2"]).unwrap(), vec![2]);
        assert_eq!(resolve(&["status", "id_2", "id"]).unwrap(), vec![3, 2, 1]);
        for unknown in ["id_3", "$9"] {
            let error = resolve(&[unknown]).expect_err("no such parameter").to_string();
            assert!(
                error.contains(&format!("@optional references unknown parameter '{unknown}'")),
                "{error}"
            );
        }
    }

    #[test]
    fn nullable_and_nonnull_apply_to_every_parameter_a_target_selects() {
        for (annotation, from, to) in [("nullable", false, true), ("nonnull", true, false)] {
            for (target, expected) in [
                ("id", vec![to, to, from]),
                ("id_1", vec![to, from, from]),
                ("id_2", vec![from, to, from]),
                ("$3", vec![from, from, to]),
            ] {
                let mut annotations = Annotations::default();
                let overrides = if to {
                    &mut annotations.nullable_overrides
                } else {
                    &mut annotations.nonnull_overrides
                };
                overrides.push(target.to_string());
                let mut params = duplicated("int32", from);
                apply_nullability_overrides(&annotations, &[], &mut params).unwrap();
                assert_eq!(nullability(&params), expected, "@{annotation} {target}");
            }
        }
    }

    #[test]
    fn nonnull_wins_over_nullable_and_an_output_column_name_skips_the_parameter() {
        let mut annotations = Annotations::default();
        annotations.nullable_overrides.push("$1".to_string());
        annotations.nonnull_overrides.push("$1".to_string());
        annotations.nonnull_overrides.push("id".to_string());
        let columns = [AnalyzedColumn {
            name: "id".to_string(),
            nullable: true,
            ..AnalyzedColumn::default()
        }];
        let mut params = vec![param("id", 1, "int32", true), param("other", 2, "int32", true)];
        apply_nullability_overrides(&annotations, &columns, &mut params).unwrap();
        assert_eq!(
            nullability(&params),
            vec![false, true],
            "$1 is nonnull; the bare `id` is the output column, so parameter `id` is untouched by it"
        );
    }

    #[test]
    fn nullable_and_nonnull_reject_a_target_that_selects_nothing() {
        for annotation in ["nullable", "nonnull"] {
            for target in ["nope", "$9", "id_3"] {
                let mut annotations = Annotations::default();
                if annotation == "nullable" {
                    annotations.nullable_overrides.push(target.to_string());
                } else {
                    annotations.nonnull_overrides.push(target.to_string());
                }
                let error = error_of(apply_nullability_overrides(
                    &annotations,
                    &[],
                    &mut duplicated("int32", false),
                ));
                assert!(
                    error.contains(&format!(
                        "@{annotation} references unknown output column or parameter '{target}'"
                    )),
                    "{error}"
                );
            }
        }
    }

    #[test]
    fn json_types_every_parameter_a_target_selects() {
        for (target, expected) in [
            ("id", vec!["json_typed<Payload>", "json_typed<Payload>", "json"]),
            ("id_2", vec!["json", "json_typed<Payload>", "json"]),
            ("$3", vec!["json", "json", "json_typed<Payload>"]),
        ] {
            let mappings = [JsonMapping {
                column: target.to_string(),
                rust_type: "Payload".to_string(),
            }];
            let mut params = duplicated("json", false);
            apply_json_param_mappings(&mappings, &[], &mut params).unwrap();
            assert_eq!(types(&params), expected, "{target}");
        }
    }

    #[test]
    fn json_rejects_a_duplicate_that_is_not_json() {
        let mappings = [JsonMapping {
            column: "id".to_string(),
            rust_type: "Payload".to_string(),
        }];
        let mut params = vec![param("id", 1, "json", false), param("id", 2, "int32", false)];
        let error = error_of(apply_json_param_mappings(&mappings, &[], &mut params));
        assert!(error.contains("only a json/jsonb parameter can be typed"), "{error}");
    }

    #[test]
    fn nullable_elements_applies_to_every_parameter_a_target_selects() {
        for (target, expected) in [
            (
                "id",
                vec!["array<nullable<int32>>", "array<nullable<int32>>", "array<int32>"],
            ),
            ("id_1", vec!["array<nullable<int32>>", "array<int32>", "array<int32>"]),
            ("$2", vec!["array<int32>", "array<nullable<int32>>", "array<int32>"]),
        ] {
            let annotations = Annotations {
                custom: vec![custom(NULLABLE_ELEMENTS_KEYWORD, target)],
                ..Annotations::default()
            };
            let mut params = duplicated("array<int32>", false);
            apply_nullable_elements(&annotations, &mut params).unwrap();
            assert_eq!(types(&params), expected, "{target}");
        }
    }

    #[test]
    fn the_nullable_default_wraps_every_array_parameter_and_leaves_other_types_alone() {
        let mut params = vec![
            param("ids", 1, "array<int32>", false),
            param("tags", 2, "array<nullable<string>>", false),
            param("email", 3, "string", false),
        ];
        apply_default_array_elements(ArrayElements::Nullable, &mut params);
        let types: Vec<&str> = params.iter().map(|p| p.neutral_type.as_str()).collect();
        assert_eq!(types, ["array<nullable<int32>>", "array<nullable<string>>", "string"]);
    }

    #[test]
    fn the_non_null_default_changes_nothing() {
        let mut params = vec![param("ids", 1, "array<int32>", false)];
        apply_default_array_elements(ArrayElements::NonNull, &mut params);
        assert_eq!(params[0].neutral_type, "array<int32>");
    }

    #[test]
    fn nullable_elements_wraps_the_element_once() {
        assert_eq!(
            nullable_elements("array<int32>").as_deref(),
            Some("array<nullable<int32>>")
        );
        assert_eq!(
            nullable_elements("array<nullable<int32>>").as_deref(),
            Some("array<nullable<int32>>")
        );
        assert_eq!(
            nullable_elements("array<enum::status>").as_deref(),
            Some("array<nullable<enum::status>>")
        );
        assert_eq!(nullable_elements("int32"), None);
        assert_eq!(nullable_elements("json_typed<Payload>"), None);
    }
}
