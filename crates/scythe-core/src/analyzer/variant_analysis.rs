//! Analysis of a query that declares `-- @variants`.
//!
//! Every combination of the declared variants is a complete static query, so
//! each one goes through the ordinary analyzer. Generated code is one function
//! with one signature, so every combination must agree on columns and
//! parameters; the first combination's analysis, with the marker template as
//! its SQL, is the result.

use crate::catalog::Catalog;
use crate::errors::ScytheError;
use crate::parser::{Query, VariantTemplate, parse_sql_statement};
use crate::variants;

use super::{AnalyzedQuery, analyze_single};

/// Analyze every combination of `template` and require identical shapes.
pub(super) fn analyze_variants(
    catalog: &Catalog,
    query: &Query,
    template: &VariantTemplate,
) -> Result<AnalyzedQuery, ScytheError> {
    let mut choices = variants::combinations(&template.specs).into_iter();
    let first_choice = choices.next().unwrap_or_default();
    let mut first = analyze_combination(catalog, query, template, &first_choice)?;
    for choice in choices {
        let other = analyze_combination(catalog, query, template, &choice)?;
        if let Some(difference) = shape_difference(&first, &other) {
            return Err(ScytheError::type_mismatch(format!(
                "@variants: every combination must return the same columns and take the same parameters, but \
                 ({}) differs from ({}): {difference}",
                variants::describe(&template.specs, &choice),
                variants::describe(&template.specs, &first_choice),
            ))
            .in_query(&query.name));
        }
        reconcile(&mut first, &other);
    }
    first.sql = template.sql.clone();
    first.variants = template.specs.clone();
    Ok(first)
}

fn analyze_combination(
    catalog: &Catalog,
    query: &Query,
    template: &VariantTemplate,
    choice: &[usize],
) -> Result<AnalyzedQuery, ScytheError> {
    let with_combination =
        |error: ScytheError| in_combination(error, &query.name, &variants::describe(&template.specs, choice));
    let raw_sql = variants::expand(&template.raw_sql, template.dialect, &template.specs, choice);
    let (sql, stmt) = parse_sql_statement(&raw_sql, &template.dialect).map_err(with_combination)?;
    let combination = Query {
        name: query.name.clone(),
        command: query.command.clone(),
        sql,
        stmt,
        annotations: query.annotations.clone(),
        variants: None,
    };
    analyze_single(catalog, &combination).map_err(with_combination)
}

// Folds what `other` says beyond the shape into `first`, the analysis that is
// returned: a parameter the combinations name differently (`{{col}} = $1` bound to
// `email` or `handle`) takes the neutral name `p<N>`, a source table that differs
// is dropped, and the weak parameters of every combination are kept.
fn reconcile(first: &mut AnalyzedQuery, other: &AnalyzedQuery) {
    for (param, other_param) in first.params.iter_mut().zip(&other.params) {
        if param.name != other_param.name {
            param.name = format!("p{}", param.position);
        }
    }
    if first.source_table != other.source_table {
        first.source_table = None;
    }
    for weak in &other.weak_params {
        if !first.weak_params.contains(weak) {
            first.weak_params.push(weak.clone());
        }
    }
}

// `error` as `query "name": variant (choice): message`, whether or not the
// analyzer already named the query.
fn in_combination(error: ScytheError, query_name: &str, choice: &str) -> ScytheError {
    let prefix = format!("query \"{query_name}\": ");
    let message = error.message.strip_prefix(&prefix).unwrap_or(&error.message);
    ScytheError::new(error.code, format!("{prefix}variant ({choice}): {message}"))
}

// The first way `other` differs from `first` in what generated code exposes,
// or `None` when the two have the same columns and parameters.
fn shape_difference(first: &AnalyzedQuery, other: &AnalyzedQuery) -> Option<String> {
    let columns = |query: &AnalyzedQuery| -> Vec<(String, String, bool)> {
        query
            .columns
            .iter()
            .map(|column| (column.name.clone(), column.neutral_type.clone(), column.nullable))
            .collect()
    };
    let params = |query: &AnalyzedQuery| -> Vec<(String, bool, i64)> {
        query
            .params
            .iter()
            .map(|param| (param.neutral_type.clone(), param.nullable, param.position))
            .collect()
    };
    if columns(first) != columns(other) {
        return Some(format!(
            "columns {} vs {}",
            render_columns(first),
            render_columns(other)
        ));
    }
    (params(first) != params(other)).then(|| format!("parameters {} vs {}", render_params(first), render_params(other)))
}

fn render_columns(query: &AnalyzedQuery) -> String {
    let columns: Vec<String> = query
        .columns
        .iter()
        .map(|column| {
            let nullable = if column.nullable { "?" } else { "" };
            format!("{}: {}{nullable}", column.name, column.neutral_type)
        })
        .collect();
    format!("[{}]", columns.join(", "))
}

fn render_params(query: &AnalyzedQuery) -> String {
    let params: Vec<String> = query
        .params
        .iter()
        .map(|param| {
            let nullable = if param.nullable { "?" } else { "" };
            format!("${} {}: {}{nullable}", param.position, param.name, param.neutral_type)
        })
        .collect();
    format!("[{}]", params.join(", "))
}

#[cfg(test)]
mod tests {
    use super::in_combination;
    use crate::analyzer::analyze;
    use crate::catalog::Catalog;
    use crate::errors::{ErrorCode, ScytheError};
    use crate::parser::parse_query;
    use crate::variants::VariantSpec;

    fn catalog() -> Catalog {
        Catalog::from_ddl(&[
            "CREATE TABLE users (id SERIAL PRIMARY KEY, email TEXT NOT NULL, handle TEXT NOT NULL, name TEXT, created_at TIMESTAMPTZ NOT NULL);",
            "CREATE TABLE archived_users (id SERIAL PRIMARY KEY, email TEXT NOT NULL, name TEXT, created_at TIMESTAMPTZ NOT NULL);",
            "CREATE TABLE posts (id SERIAL PRIMARY KEY, title TEXT NOT NULL);",
        ])
        .unwrap()
    }

    const LIST_USERS: &str = "-- @name ListUsers\n-- @returns :many\n-- @variants order = created_at | email | name\n\
                              -- @variants dir = asc | desc\n\
                              SELECT id, email FROM users ORDER BY {{order}} {{dir}} LIMIT $1;";

    #[test]
    fn analyzes_every_combination_and_keeps_the_template() {
        let query = parse_query(LIST_USERS).unwrap();
        let analyzed = analyze(&catalog(), &query).unwrap();
        assert_eq!(
            analyzed.sql,
            "SELECT id, email FROM users ORDER BY {{order}} {{dir}} LIMIT $1;"
        );
        assert_eq!(
            analyzed.variants,
            vec![
                VariantSpec {
                    name: "order".to_string(),
                    options: vec!["created_at".to_string(), "email".to_string(), "name".to_string()],
                },
                VariantSpec {
                    name: "dir".to_string(),
                    options: vec!["asc".to_string(), "desc".to_string()],
                },
            ]
        );
        assert_eq!(analyzed.columns.len(), 2);
        assert_eq!(analyzed.params.len(), 1);
        assert_eq!(analyzed.params[0].name, "limit_val");
        assert_eq!(analyzed.params[0].neutral_type, "int64");
    }

    #[test]
    fn a_parameter_named_differently_by_the_combinations_takes_a_neutral_name() {
        let query = parse_query(
            "-- @name Find\n-- @returns :many\n-- @variants col = email | handle\n\
             SELECT id FROM users WHERE {{col}} = $1;",
        )
        .unwrap();
        let analyzed = analyze(&catalog(), &query).unwrap();
        assert_eq!(analyzed.params.len(), 1);
        assert_eq!(analyzed.params[0].name, "p1");
    }

    #[test]
    fn a_parameter_named_alike_by_every_combination_keeps_its_name() {
        let query = parse_query(
            "-- @name Find\n-- @returns :many\n-- @variants col = email | handle\n\
             SELECT id FROM users WHERE {{col}} IS NOT NULL AND id = $1;",
        )
        .unwrap();
        let analyzed = analyze(&catalog(), &query).unwrap();
        assert_eq!(analyzed.params[0].name, "id");
    }

    #[test]
    fn the_parsed_statement_is_the_first_combination() {
        let query = parse_query(LIST_USERS).unwrap();
        assert_eq!(
            query.sql,
            "SELECT id, email FROM users ORDER BY created_at asc LIMIT $1;"
        );
        assert_eq!(query.variants.as_ref().unwrap().specs.len(), 2);
    }

    #[test]
    fn a_query_without_variants_is_unchanged() {
        let query = parse_query("-- @name A\n-- @returns :one\nSELECT id FROM users WHERE id = $1;").unwrap();
        assert!(query.variants.is_none());
        assert!(analyze(&catalog(), &query).unwrap().variants.is_empty());
    }

    #[test]
    fn an_unknown_column_in_one_combination_is_named() {
        let query = parse_query(
            "-- @name Pick\n-- @returns :many\n-- @variants col = email | nickname\nSELECT {{col}} FROM users;",
        );
        let error = analyze(&catalog(), &query.unwrap()).unwrap_err();
        assert_eq!(error.code, ErrorCode::UnknownColumn);
        assert_eq!(
            error.message,
            "query \"Pick\": variant (col = nickname): column \"nickname\" does not exist"
        );
    }

    #[test]
    fn in_combination_names_the_query_once() {
        let cases = [
            ("column \"x\" does not exist", "column \"x\" does not exist"),
            ("query \"Pick\": bad", "bad"),
        ];
        for (message, rest) in cases {
            let error = in_combination(ScytheError::syntax(message), "Pick", "col = a");
            assert_eq!(error.message, format!("query \"Pick\": variant (col = a): {rest}"));
            assert_eq!(error.code, ErrorCode::SyntaxError);
        }
    }

    #[test]
    fn rejects_combinations_with_different_columns() {
        let query =
            parse_query("-- @name Pick\n-- @returns :many\n-- @variants col = email | id\nSELECT {{col}} FROM users;")
                .unwrap();
        let error = analyze(&catalog(), &query).unwrap_err();
        assert_eq!(error.code, ErrorCode::TypeMismatch);
        assert_eq!(
            error.message,
            "query \"Pick\": @variants: every combination must return the same columns and take the same \
             parameters, but (col = id) differs from (col = email): columns [email: string] vs [id: int32]"
        );
    }

    #[test]
    fn rejects_combinations_with_different_parameters() {
        let query = parse_query(
            "-- @name Pick\n-- @returns :many\n-- @variants col = id | email\n\
             SELECT id FROM users WHERE {{col}} = $1;",
        )
        .unwrap();
        let error = analyze(&catalog(), &query).unwrap_err();
        assert_eq!(error.code, ErrorCode::TypeMismatch);
        assert!(
            error
                .message
                .contains("parameters [$1 id: int32] vs [$1 email: string]"),
            "{}",
            error.message
        );
    }

    #[test]
    fn rejects_combinations_with_different_nullability() {
        let query = parse_query(
            "-- @name Pick\n-- @returns :many\n-- @variants col = email | name\nSELECT {{col}} AS value FROM users;",
        )
        .unwrap();
        let error = analyze(&catalog(), &query).unwrap_err();
        assert!(
            error.message.contains("columns [value: string] vs [value: string?]"),
            "{}",
            error.message
        );
    }

    #[test]
    fn table_variants_with_identical_shapes_are_accepted() {
        let query = parse_query(
            "-- @name FindUser\n-- @returns :one\n-- @variants source = users | archived_users\n\
             SELECT id, email FROM {{source}} WHERE id = $1;",
        )
        .unwrap();
        let analyzed = analyze(&catalog(), &query).unwrap();
        assert_eq!(analyzed.columns.len(), 2);
    }

    #[test]
    fn table_variants_with_different_shapes_are_rejected() {
        let query = parse_query(
            "-- @name FindRow\n-- @returns :one\n-- @variants source = users | posts\n\
             SELECT id, email FROM {{source}} WHERE id = $1;",
        )
        .unwrap();
        let error = analyze(&catalog(), &query).unwrap_err();
        assert_eq!(error.code, ErrorCode::UnknownColumn);
        assert!(error.message.contains("variant (source = posts):"), "{}", error.message);
    }

    #[test]
    fn markers_in_literals_and_comments_stay_text_in_every_combination() {
        let query = parse_query(
            "-- @name Pick\n-- @returns :many\n-- @variants col = created_at | email\n\
             SELECT id, '{{col}}' AS label FROM users -- {{col}}\nORDER BY {{col}};",
        )
        .unwrap();
        assert_eq!(
            query.sql,
            "SELECT id, '{{col}}' AS label FROM users -- {{col}}\nORDER BY created_at;"
        );
        let analyzed = analyze(&catalog(), &query).unwrap();
        assert_eq!(
            analyzed.sql,
            "SELECT id, '{{col}}' AS label FROM users -- {{col}}\nORDER BY {{col}};"
        );
        assert_eq!(analyzed.columns.len(), 2);
    }

    #[test]
    fn variant_parse_errors_name_the_query() {
        let cases = [
            (
                "-- @name Q\n-- @returns :many\n-- @variants order = a | b\nSELECT id FROM users;",
                "query \"Q\": @variants order is declared but {{order}} does not appear in the SQL",
            ),
            (
                "-- @name Q\n-- @returns :many\nSELECT id FROM users ORDER BY {{order}};",
                "query \"Q\": the SQL uses {{order}} but no `-- @variants order = <option> | <option>` declares it",
            ),
            (
                "-- @name Q\n-- @returns :batch\n-- @variants col = a | b\nINSERT INTO users (email) VALUES ({{col}});",
                "query \"Q\": @variants cannot be combined with `@returns :batch`",
            ),
            (
                "-- @name Q\n-- @returns :many\n-- @variants col = id | email\n-- @optional name\n\
                 SELECT id FROM users WHERE name = $1 ORDER BY {{col}};",
                "query \"Q\": @variants cannot be combined with @optional: the optional rewrite is applied to one \
                 fixed statement",
            ),
        ];
        for (sql, expected) in cases {
            let error = parse_query(sql).unwrap_err();
            assert!(error.message.starts_with(expected), "{sql}: {}", error.message);
        }
    }
}
