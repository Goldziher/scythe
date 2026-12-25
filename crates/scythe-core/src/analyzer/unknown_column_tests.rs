//! A column that does not exist is reported wherever the expression around it
//! has a type of its own, such as a cast (#441).

use super::analyze;
use crate::catalog::Catalog;
use crate::dialect::SqlDialect;
use crate::errors::ErrorCode;
use crate::parser::{parse_query, parse_query_with_dialect};

fn catalog() -> Catalog {
    Catalog::from_ddl(&["CREATE TABLE t (id bigint NOT NULL, name text);"]).unwrap()
}

fn analyzed(body: &str) -> Result<super::AnalyzedQuery, crate::errors::ScytheError> {
    let query = parse_query(&format!("-- @name Q\n-- @returns :many\n{body}")).unwrap();
    analyze(&catalog(), &query)
}

#[test]
fn an_unknown_column_is_reported_inside_any_expression() {
    for expression in [
        "nope",
        "nope::bigint",
        "CAST(nope AS text)",
        "(t.nope)::bigint",
        "upper(nope)",
        "count(nope)",
        "coalesce(nope, 1)",
        "nope || 'x'",
        "nope = 1",
        "nope IS NULL",
        "CASE WHEN nope > 0 THEN 1 ELSE 2 END",
        "EXISTS (SELECT 1 FROM t WHERE nope::int = 1)",
        "(SELECT nope::int FROM t)",
    ] {
        let body = format!("SELECT {expression} AS n FROM t;");
        let error = analyzed(&body).expect_err(&body);
        assert_eq!(error.code, ErrorCode::UnknownColumn, "{body}: {error}");
        assert!(error.to_string().contains("nope"), "{body}: {error}");
    }
}

#[test]
fn an_unknown_column_is_reported_behind_a_derived_table_or_cte() {
    for body in [
        "SELECT s.n FROM (SELECT nope::bigint AS n FROM t) s;",
        "WITH c AS (SELECT nope::bigint AS n FROM t) SELECT n FROM c;",
        "SELECT id FROM t UNION SELECT nope::bigint FROM t;",
    ] {
        let error = analyzed(body).expect_err(body);
        assert_eq!(error.code, ErrorCode::UnknownColumn, "{body}: {error}");
    }
}

#[test]
fn an_ambiguous_column_is_reported_inside_a_cast() {
    let body = "SELECT id::text AS a FROM t x, t y;";
    let error = analyzed(body).expect_err(body);
    assert_eq!(error.code, ErrorCode::AmbiguousColumn, "{error}");
}

#[test]
fn a_bare_relation_name_is_its_whole_row_value() {
    analyzed("SELECT to_jsonb(t) AS doc, t::text AS line FROM t;").unwrap_or_else(|error| panic!("{error}"));
}

#[test]
fn known_columns_inside_casts_are_accepted() {
    for body in [
        "SELECT id::text AS a, upper(name) AS b FROM t;",
        "SELECT id::text AS a FROM t ORDER BY a;",
        "SELECT (SELECT max(u.id)::int FROM t u WHERE u.id = t.id) AS m FROM t;",
    ] {
        analyzed(body).unwrap_or_else(|error| panic!("{body}: {error}"));
    }
}

/// Analyze `body` for `engine` over `t(id, name, created)` and `u(id, note)`.
fn analyzed_on(engine: &str, body: &str) -> Result<super::AnalyzedQuery, crate::errors::ScytheError> {
    let dialect = SqlDialect::from_str(engine).expect("dialect");
    let catalog = Catalog::from_ddl_with_dialect(
        &[
            "CREATE TABLE t (id bigint PRIMARY KEY, name varchar(20) NOT NULL, created timestamp NOT NULL); \
           CREATE TABLE u (id bigint NOT NULL, note varchar(20));",
        ],
        &dialect,
    )
    .expect("schema")
    .with_engine(engine);
    let query = parse_query_with_dialect(&format!("-- @name Q\n-- @returns :many\n{body}"), &dialect)?;
    analyze(&catalog, &query)
}

fn assert_accepted(cases: &[(&str, &str)]) {
    for (engine, body) in cases {
        analyzed_on(engine, body).unwrap_or_else(|error| panic!("{engine}: {body}: {error}"));
    }
}

#[test]
fn on_conflict_update_sees_excluded() {
    let insert = "INSERT INTO t (id, name, created) VALUES ($1, $2, now()) ON CONFLICT (id) DO UPDATE SET name =";
    let upsert = |rest: &str| format!("{insert} {rest}");
    for rest in [
        "excluded.name WHERE excluded.name <> t.name",
        "upper(excluded.name) WHERE excluded.id > 0 AND excluded.* IS DISTINCT FROM t.*",
        "coalesce(excluded.name, t.name) WHERE excluded IS NOT NULL AND name <> ''",
    ] {
        assert_accepted(&[("postgresql", &upsert(rest))]);
    }
    assert_accepted(&[(
        "sqlite",
        "INSERT INTO t (id, name, created) VALUES (?, ?, CURRENT_TIMESTAMP) ON CONFLICT (id) DO UPDATE SET \
         name = excluded.name WHERE excluded.name <> name",
    )]);
    let body = upsert("excluded.name WHERE excluded.nope > 0");
    let error = analyzed_on("postgresql", &body).expect_err(&body);
    assert_eq!(error.code, ErrorCode::UnknownColumn, "{error}");
}

#[test]
fn output_aliases_are_visible_where_the_dialect_allows_them() {
    assert_accepted(&[
        ("mysql", "SELECT name, count(*) AS n FROM t GROUP BY name HAVING n > 1"),
        ("mysql", "SELECT name AS Nm FROM t GROUP BY nm HAVING NM <> ''"),
        (
            "mysql",
            "SELECT id + 1 AS x FROM t ORDER BY CASE WHEN x > ? THEN 1 ELSE 0 END",
        ),
        ("sqlite", "SELECT name, count(*) AS n FROM t GROUP BY name HAVING n > ?"),
        ("sqlite", "SELECT id + 1 AS x FROM t WHERE x > 1"),
        ("sqlite", "SELECT name AS nm FROM t JOIN u ON u.note = nm"),
        (
            "sqlite",
            "SELECT name AS nm FROM t WHERE EXISTS (SELECT 1 FROM u WHERE u.note = nm)",
        ),
        ("duckdb", "SELECT id + 1 AS x, x * 2 AS y FROM t WHERE y > 1"),
        ("redshift", "SELECT id + 1 AS x, x * 2 AS y FROM t"),
        ("snowflake", "SELECT id + 1 AS x, x * 2 AS y FROM t WHERE x > 1"),
        (
            "snowflake",
            "SELECT name AS nm, count(*) AS n FROM t GROUP BY nm HAVING n > 1",
        ),
    ]);
    for (engine, body) in [
        ("postgresql", "SELECT id + 1 AS x FROM t WHERE x > 1"),
        ("postgresql", "SELECT count(*) AS n FROM t HAVING n > 1"),
        ("postgresql", "SELECT id + 1 AS x, x * 2 AS y FROM t"),
        ("mysql", "SELECT id + 1 AS x FROM t WHERE x > 1"),
        // A derived table's alias does not reach the query around it.
        ("sqlite", "SELECT s.a FROM (SELECT id AS a FROM t) s WHERE nope > 1"),
    ] {
        let error = analyzed_on(engine, body).expect_err(body);
        assert_eq!(error.code, ErrorCode::UnknownColumn, "{engine}: {body}: {error}");
    }
}

#[test]
fn date_part_keywords_are_not_columns() {
    assert_accepted(&[
        ("mssql", "SELECT id FROM t WHERE DATEADD(dd, 1, created) > GETDATE()"),
        (
            "mssql",
            "SELECT id FROM t WHERE DATEPART(year, created) > 0 AND DATENAME(weekday, created) <> ''",
        ),
        (
            "snowflake",
            "SELECT id FROM t WHERE DATEDIFF(yyyy, created, created) > 0 AND LAST_DAY(created, month) > created",
        ),
        ("redshift", "SELECT id FROM t WHERE DATEDIFF(qtr, created, SYSDATE) > 0"),
        (
            "mysql",
            "SELECT id FROM t WHERE TIMESTAMPDIFF(SQL_TSI_YEAR, created, now()) > 0 \
             AND TIMESTAMPADD(WEEK, 1, created) > now()",
        ),
    ]);
    for (engine, body) in [
        ("postgresql", "SELECT upper(day::text) AS a FROM t"),
        ("mssql", "SELECT id FROM t WHERE upper(day) = 'X'"),
    ] {
        let error = analyzed_on(engine, body).expect_err(body);
        assert_eq!(error.code, ErrorCode::UnknownColumn, "{engine}: {body}: {error}");
    }
}

#[test]
fn using_and_natural_joins_merge_their_columns() {
    assert_accepted(&[
        ("postgresql", "SELECT upper(id::text) AS a FROM t JOIN u USING (id)"),
        ("postgresql", "SELECT id::text AS a, id + 1 AS b FROM t NATURAL JOIN u"),
        ("postgresql", "SELECT id FROM t LEFT JOIN u USING (id) WHERE id = $1"),
        (
            "postgresql",
            "SELECT coalesce(id, 0) AS a FROM t FULL JOIN u USING (id)",
        ),
    ]);
    let analyzed = analyzed_on("postgresql", "SELECT id FROM u RIGHT JOIN t USING (id)").expect("right join");
    assert!(!analyzed.columns[0].nullable, "the preserved side's column");
    for body in [
        "SELECT id::text AS a FROM t JOIN u ON t.id = u.id",
        "SELECT id::text AS a FROM t JOIN u USING (id), u u2",
    ] {
        let error = analyzed_on("postgresql", body).expect_err(body);
        assert_eq!(error.code, ErrorCode::AmbiguousColumn, "{body}: {error}");
    }
}

#[test]
fn keywords_pseudo_columns_and_variables_are_not_columns() {
    assert_accepted(&[
        (
            "postgresql",
            "SELECT upper(CURRENT_USER) AS a, upper(SESSION_USER) AS b, upper(USER) AS c, \
             upper(CURRENT_SCHEMA) AS d, upper(CURRENT_CATALOG) AS e, upper(CURRENT_ROLE) AS f FROM t",
        ),
        (
            "mysql",
            "SELECT upper(CURRENT_USER) AS a, upper(CURRENT_DATE) AS b, upper(UTC_DATE) AS d FROM t",
        ),
        (
            "mysql",
            "SELECT id FROM t WHERE (@rank := @rank + 1) > @min AND @@global.time_zone <> ''",
        ),
        (
            "mssql",
            "SELECT id FROM t WHERE @@ROWCOUNT > 0 AND id < @@IDENTITY AND (@p IS NULL OR id = @p)",
        ),
        ("sqlite", "SELECT upper(\"abc\") AS a FROM t WHERE name = \"bob\""),
        (
            "oracle",
            "SELECT id FROM t WHERE ROWNUM <= 10 AND created < SYSDATE - 1 AND name = USER",
        ),
        ("oracle", "SELECT id FROM t WHERE LEVEL <= 3"),
        ("oracle", "SELECT upper(ROWID) AS r FROM t"),
        (
            "snowflake",
            "SELECT upper(METADATA$FILENAME) AS a FROM t WHERE seq.NEXTVAL > 0",
        ),
        ("duckdb", "SELECT upper(rowid::text) AS c FROM t"),
        (
            "duckdb",
            "SELECT id FROM t WHERE len(list_filter(name, x -> x <> 'a')) > 0",
        ),
    ]);
    for (engine, body) in [
        ("postgresql", "SELECT upper(rownum) AS a FROM t"),
        ("postgresql", "SELECT upper(\"abc\") AS a FROM t"),
        ("sqlite", "SELECT upper(`abc`) AS a FROM t"),
        ("oracle", "SELECT upper(t.rownum) AS a FROM t"),
    ] {
        let error = analyzed_on(engine, body).expect_err(body);
        assert_eq!(error.code, ErrorCode::UnknownColumn, "{engine}: {body}: {error}");
    }
}

#[test]
fn columns_of_a_function_in_from_are_not_reported() {
    assert_accepted(&[
        (
            "postgresql",
            "SELECT upper(a.a) AS z FROM json_array_elements_text('[1]') a(a)",
        ),
        (
            "snowflake",
            "SELECT upper(value::string) AS v FROM TABLE(FLATTEN(input => parse_json('[1]')))",
        ),
    ]);
}

#[test]
fn a_column_is_found_whatever_its_case_where_the_engine_folds_it() {
    let queries = [
        "SELECT count(*) FROM users WHERE deletedAt IS NULL",
        "SELECT upper(NAME) AS n FROM users",
        "SELECT upper(deletedat) AS d FROM users u JOIN orders o USING (userid) WHERE userId > 0",
        "SELECT upper(deletedat) AS d FROM users NATURAL JOIN orders WHERE USERID > 0",
    ];
    for engine in ["mysql", "sqlite", "mssql", "duckdb"] {
        let dialect = SqlDialect::from_str(engine).expect("dialect");
        let quote = if engine == "mysql" { '`' } else { '"' };
        let ddl = format!(
            "CREATE TABLE users ({quote}userId{quote} int NOT NULL, {quote}deletedAt{quote} text, Name text); \
             CREATE TABLE orders (userid int NOT NULL);"
        );
        let catalog = Catalog::from_ddl_with_dialect(&[ddl.as_str()], &dialect)
            .expect("schema")
            .with_engine(engine);
        for body in queries {
            // SQL Server has no `USING` or `NATURAL` join.
            if engine == "mssql" && (body.contains("USING") || body.contains("NATURAL")) {
                continue;
            }
            let query = parse_query_with_dialect(&format!("-- @name Q\n-- @returns :many\n{body}"), &dialect)
                .unwrap_or_else(|error| panic!("{engine}: {body}: {error}"));
            analyze(&catalog, &query).unwrap_or_else(|error| panic!("{engine}: {body}: {error}"));
        }
    }
}

#[test]
fn an_mssql_update_target_repeated_in_from_is_not_ambiguous() {
    assert_accepted(&[
        (
            "mssql",
            "UPDATE t SET name = 'x' FROM t JOIN u ON u.id = t.id WHERE created IS NULL",
        ),
        (
            "mssql",
            "UPDATE t SET name = 'x' FROM t AS a JOIN u ON u.id = a.id WHERE created IS NULL",
        ),
    ]);
}

#[test]
fn a_written_column_is_found_whatever_its_case_where_the_engine_folds_it() {
    for (engine, quote) in [("mysql", '`'), ("sqlite", '"'), ("mssql", '"'), ("duckdb", '"')] {
        let dialect = SqlDialect::from_str(engine).expect("dialect");
        let ddl = format!("CREATE TABLE users (id int NOT NULL, {quote}userId{quote} int NOT NULL);");
        let catalog = Catalog::from_ddl_with_dialect(&[ddl.as_str()], &dialect)
            .expect("schema")
            .with_engine(engine);
        let placeholder = match engine {
            "mssql" => "@p1",
            "duckdb" => "$1",
            _ => "?",
        };
        for body in [
            format!("UPDATE users SET userId = {placeholder}"),
            format!("INSERT INTO users (id, userid) VALUES (1, {placeholder})"),
        ] {
            let query = parse_query_with_dialect(&format!("-- @name Q\n-- @returns :exec\n{body}"), &dialect)
                .unwrap_or_else(|error| panic!("{engine}: {body}: {error}"));
            let analyzed = analyze(&catalog, &query).unwrap_or_else(|error| panic!("{engine}: {body}: {error}"));
            // SQLite stores every `int` in up to 8 bytes.
            let expected = if engine == "sqlite" { "int64" } else { "int32" };
            assert_eq!(analyzed.params[0].neutral_type, expected, "{engine}: {body}");
        }
    }
}

#[test]
fn sqlite_names_a_column_spelled_in_another_case_as_the_schema_declares_it() {
    let dialect = SqlDialect::SQLite;
    let catalog = Catalog::from_ddl_with_dialect(&["CREATE TABLE users (\"userId\" int NOT NULL);"], &dialect)
        .expect("schema")
        .with_engine("sqlite");
    let query =
        parse_query_with_dialect("-- @name Q\n-- @returns :many\nSELECT userId FROM users", &dialect).expect("query");
    let analyzed = analyze(&catalog, &query).unwrap_or_else(|error| panic!("{error}"));
    assert_eq!(analyzed.columns[0].name, "userid");
    assert_eq!(analyzed.columns[0].origin.renamed_from.as_deref(), Some("userId"));
}
