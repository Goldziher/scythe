//! A parameter of an enum declared with a quoted name carries that name, quoted, for casts.

use scythe_core::analyzer::analyze;
use scythe_core::catalog::Catalog;
use scythe_core::parser::parse_query;

fn param_sql_type(type_name: &str) -> Option<String> {
    let schema = format!("CREATE TYPE {type_name} AS ENUM ('a'); CREATE TABLE t (id INT, v {type_name}[]);");
    let catalog = Catalog::from_ddl(&[&schema]).expect("schema must parse");
    let query = parse_query("-- @name Put\n-- @returns :exec\nUPDATE t SET v = $1;").expect("query must parse");
    analyze(&catalog, &query).expect("query must analyze").params[0]
        .sql_type
        .clone()
}

#[test]
fn only_a_name_case_folding_would_lose_is_quoted() {
    assert_eq!(param_sql_type("\"Color\"").as_deref(), Some("\"Color\""));
    assert_eq!(param_sql_type("\"color\""), None);
    assert_eq!(param_sql_type("Color"), None);
}
