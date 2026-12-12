//! Annotations that adjust an inferred parameter: `@nullable`, `@json` and
//! `@nullable_elements`.
//!
//! Each accepts a parameter name or a `$N` position. `$N` always means the
//! parameter; a bare name means the output column of that name when there is
//! one (the long-standing meaning of `@nullable` and `@json`), and the
//! parameter otherwise.

use crate::errors::ScytheError;
use crate::parser::{Annotations, JsonMapping};

use super::helpers::{parse_placeholder, strip_nullable};
use super::types::{AnalyzedColumn, AnalyzedParam};

/// The custom annotation that makes array parameter elements nullable.
const NULLABLE_ELEMENTS_KEYWORD: &str = "nullable_elements";

/// The neutral type a parameter must have for `@json` to type it.
const JSON_NEUTRAL_TYPE: &str = "json";

/// The parameter a `@...` target names: `$N` by position, anything else by name.
fn find_param<'a>(params: &'a mut [AnalyzedParam], target: &str) -> Option<&'a mut AnalyzedParam> {
    match parse_placeholder(target) {
        Some(position) => params.iter_mut().find(|param| param.position == position),
        None => params.iter_mut().find(|param| param.name == target),
    }
}

/// Whether a bare `target` names an output column, which then takes it.
fn names_output_column(columns: &[AnalyzedColumn], target: &str) -> bool {
    parse_placeholder(target).is_none() && columns.iter().any(|column| column.name == target)
}

/// Apply `@nullable <param>` / `@nullable $N`: the parameter accepts NULL with
/// no change to the SQL.
///
/// A target that names no output column and no parameter is an error, so a
/// misspelt name cannot silently do nothing.
pub(super) fn apply_nullable_overrides(
    annotations: &Annotations,
    columns: &[AnalyzedColumn],
    params: &mut [AnalyzedParam],
) -> Result<(), ScytheError> {
    for target in &annotations.nullable_overrides {
        if names_output_column(columns, target) {
            continue;
        }
        let param = find_param(params, target).ok_or_else(|| {
            ScytheError::invalid_annotation(format!(
                "@nullable references unknown output column or parameter '{target}'"
            ))
        })?;
        param.nullable = true;
    }
    Ok(())
}

/// Apply `@json <param> = Type` / `@json $N = Type` to a `json` parameter.
///
/// Mappings whose target is an output column are left to the column pass. A
/// target that names no output column and no parameter (an unknown `$N` or a
/// misspelt name), a parameter that is not `json`, and a type that is not a
/// type name are errors, so a typo cannot silently do nothing.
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
        let param = find_param(params, target).ok_or_else(|| {
            ScytheError::invalid_annotation(format!(
                "@json references unknown output column or parameter '{target}'"
            ))
        })?;
        validate_json_type_name(target, &mapping.rust_type)?;
        let current = param.neutral_type.as_str();
        if current != JSON_NEUTRAL_TYPE && !current.starts_with("json_typed<") {
            return Err(ScytheError::invalid_annotation(format!(
                "@json {target} = {} targets a parameter of type {current}; only a json/jsonb parameter can be typed",
                mapping.rust_type
            )));
        }
        param.neutral_type = format!("json_typed<{}>", mapping.rust_type);
    }
    Ok(())
}

/// A `@json` type must be a type name, as the backends resolve it by name.
fn validate_json_type_name(target: &str, type_name: &str) -> Result<(), ScytheError> {
    if type_name.chars().next().is_some_and(|first| first.is_ascii_uppercase()) {
        return Ok(());
    }
    Err(ScytheError::invalid_annotation(format!(
        "@json {target} = {type_name}: the type must be a type name starting with an uppercase letter"
    )))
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
            let param = find_param(params, target).ok_or_else(|| {
                ScytheError::invalid_annotation(format!("@nullable_elements references unknown parameter '{target}'"))
            })?;
            param.neutral_type = nullable_elements(&param.neutral_type).ok_or_else(|| {
                ScytheError::invalid_annotation(format!(
                    "@nullable_elements applies to array parameters; '{target}' is {}",
                    param.neutral_type
                ))
            })?;
        }
    }
    Ok(())
}

/// `array<T>` -> `array<nullable<T>>`; `None` for a type that is not an array.
/// An element that is already nullable is left as it is.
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
