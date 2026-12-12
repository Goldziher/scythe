//! End-to-end tests of the dialect-aware SQL-text pipeline
//! (`clean_sql_oneline_with_optional_dialect` / `rewrite_placeholders` in
//! `crates/scythe-codegen/src/backends/mod.rs`) through the real
//! `generate_with_backend` path, not just the unit tests in `mod.rs` itself.
//! `java-jdbc` supports `postgresql`, `mysql` and `mssql` from one backend;
//! the placeholder tests run the MySQL backends that write their own
//! placeholder syntax.
//!
//! Every SQL fixture here is constructed directly as `AnalyzedQuery.sql`
//! (bypassing the parser), so it does not need to be valid, parseable SQL --
//! only realistic MySQL/MSSQL source text.

use scythe_codegen::{generate_with_backend, get_backend};
use scythe_core::analyzer::{AnalyzedParam, AnalyzedQuery};
use scythe_core::parser::QueryCommand;

fn zero_param_exec_query(sql: &str) -> AnalyzedQuery {
    AnalyzedQuery::build(|q| {
        q.name = "TouchRow".to_string();
        q.command = QueryCommand::Exec;
        q.sql = sql.to_string();
        q.columns = vec![];
        q.params = vec![];
    })
}

fn query_fn(engine: &str, query: &AnalyzedQuery) -> String {
    let backend =
        get_backend("java-jdbc", engine).unwrap_or_else(|error| panic!("java-jdbc must support {engine}: {error}"));
    let generated = generate_with_backend(query, &*backend).unwrap_or_else(|error| panic!("codegen failed: {error}"));
    generated.query_fn.unwrap_or_else(|| panic!("produced no query fn"))
}

/// A MySQL backtick-quoted identifier containing `-- ` survives intact: the
/// `--` inside is not a line comment.
#[test]
fn java_jdbc_mysql_preserves_a_backtick_identifier_containing_double_dash() {
    let query = zero_param_exec_query("SELECT `a -- b` FROM t");
    let code = query_fn("mysql", &query);
    assert!(
        code.contains("prepareStatement(\"SELECT `a -- b` FROM t\")"),
        "backtick identifier must survive intact; got:\n{code}"
    );
}

/// The same for an MSSQL `[bracketed]` identifier.
#[test]
fn java_jdbc_mssql_preserves_a_bracket_identifier_containing_double_dash() {
    let query = zero_param_exec_query("SELECT [a -- b] FROM t");
    let code = query_fn("mssql", &query);
    assert!(
        code.contains("prepareStatement(\"SELECT [a -- b] FROM t\")"),
        "bracket identifier must survive intact; got:\n{code}"
    );
}

/// A MySQL `#` line comment is stripped from the generated SQL literal.
#[test]
fn java_jdbc_mysql_strips_a_hash_comment() {
    let query = zero_param_exec_query("SELECT 1 # do not leak this comment\nFROM t");
    let code = query_fn("mysql", &query);
    assert!(
        !code.contains("do not leak this comment"),
        "# comment must be stripped under MySQL; got:\n{code}"
    );
    assert!(code.contains("SELECT 1"), "got:\n{code}");
    assert!(code.contains("FROM t"), "got:\n{code}");
}

/// A zero-placeholder PostgreSQL query using the JSONB `?` key-existence
/// operator must not synthesize a phantom bind: the operator stays in the SQL
/// text and no `ps.set` is emitted. Were the bare `?` read as a placeholder,
/// `resolved_param_for_position` would panic for the position it invented.
#[test]
fn java_jdbc_postgresql_zero_param_jsonb_query_emits_no_binds() {
    let query = zero_param_exec_query("SELECT * FROM docs WHERE data ? 'active'");
    let code = query_fn("postgresql", &query);
    assert!(
        code.contains("prepareStatement(\"SELECT * FROM docs WHERE data ? 'active'\")"),
        "got:\n{code}"
    );
    assert_eq!(
        code.matches("ps.set").count(),
        0,
        "a zero-parameter query must emit no bind statements; got:\n{code}"
    );
}

fn one_param_query(sql: &str) -> AnalyzedQuery {
    AnalyzedQuery::build(|q| {
        q.name = "TouchRow".to_string();
        q.command = QueryCommand::Exec;
        q.sql = sql.to_string();
        q.columns = vec![];
        q.params = vec![AnalyzedParam {
            name: "id".to_string(),
            neutral_type: "int32".to_string(),
            position: 1,
            ..AnalyzedParam::default()
        }];
    })
}

fn backend_query_fn(backend_name: &str, engine: &str, query: &AnalyzedQuery) -> String {
    let backend = get_backend(backend_name, engine)
        .unwrap_or_else(|error| panic!("{backend_name} must support {engine}: {error}"));
    generate_with_backend(query, &*backend)
        .unwrap_or_else(|error| panic!("{backend_name} codegen failed: {error}"))
        .query_fn
        .unwrap_or_else(|| panic!("{backend_name} produced no query fn"))
}

/// The backends that rewrite a MySQL `?` into their own placeholder must lex the
/// SQL as MySQL: a `?` inside a backtick identifier is part of the name, so
/// only the real placeholder is rewritten.
#[test]
fn mysql_backends_rewrite_only_the_real_question_mark_next_to_a_backtick_identifier() {
    let query = one_param_query("SELECT `a?b` FROM t WHERE id = ?");
    for (backend_name, rewritten) in [
        ("csharp-mysqlconnector", "SELECT `a?b` FROM t WHERE id = @p1"),
        ("python-aiomysql", "SELECT `a?b` FROM t WHERE id = %s"),
        ("php-pdo", "SELECT `a?b` FROM t WHERE id = :p1"),
    ] {
        let code = backend_query_fn(backend_name, "mysql", &query);
        assert!(code.contains(rewritten), "{backend_name}:\n{code}");
    }
}

/// A backslash escapes the quote in a MySQL string, so the `?` after it is still
/// string text and only the final `?` is a placeholder.
#[test]
fn csharp_mysqlconnector_ignores_a_question_mark_after_a_backslash_escaped_quote() {
    let query = one_param_query("SELECT 1 FROM t WHERE note = 'it\\'s ?' AND id = ?");
    let code = backend_query_fn("csharp-mysqlconnector", "mysql", &query);
    assert!(
        code.contains("SELECT 1 FROM t WHERE note = 'it\\'s ?' AND id = @p1"),
        "{code}"
    );
}
