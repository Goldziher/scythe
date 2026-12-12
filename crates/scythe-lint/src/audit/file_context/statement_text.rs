//! What the source text of a statement says about it, for the statements the
//! parsed form cannot answer for.
//!
//! - Statements PostgreSQL refuses to run inside a transaction block. The text,
//!   not the parsed statement, because the parser has no grammar for several of
//!   them (`REINDEX`, `CLUSTER`, `VACUUM (...)`, `CREATE TABLESPACE`, `ALTER
//!   SYSTEM`, `CREATE SUBSCRIPTION`) or reads one differently (`DROP INDEX
//!   CONCURRENTLY`), and a statement the parser rejects still has text.
//! - What a statement the parser rejected may do to the state the audit tracks
//!   ([`unparsed_effect`]).
//!
//! Matching the code tokens of the statement ignores case, whitespace,
//! comments, and anything inside a string or a dollar-quoted body.

use scythe_core::code_tokens_as_text;

use super::names::ObjectKey;

/// What a statement the parser rejected may do to the state the audit tracks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum UnparsedEffect {
    /// Nothing the audit tracks: DDL, `COMMENT`, `GRANT` and the like cannot
    /// change the search path.
    Neutral,
    /// It may have changed the search path: it sets a parameter or runs code
    /// (a query, a `DO` block, a `CALL`, a data-changing statement, which can
    /// call a function that does), or it moves an object to another schema.
    SearchPathMayChange,
    /// `ALTER TABLE table SET SCHEMA schema`, read exactly.
    MovesTable { table: ObjectKey, schema: String },
}

/// The leading keywords of a statement that sets a session parameter or runs
/// code the audit cannot read.
const RUNS_CODE: [&str; 15] = [
    "SET", "RESET", "DISCARD", "SELECT", "WITH", "VALUES", "DO", "CALL", "EXECUTE", "INSERT", "UPDATE", "DELETE",
    "MERGE", "EXPLAIN", "COPY",
];

/// The effect of the statement the parser rejected whose source text is
/// `text`. A statement without text may have done anything.
pub(super) fn unparsed_effect(text: Option<&str>) -> UnparsedEffect {
    let Some(text) = text else {
        return UnparsedEffect::SearchPathMayChange;
    };
    let tokens = code_tokens_as_text(text);
    let end = tokens.iter().position(|token| token == ";").unwrap_or(tokens.len());
    let words: Vec<&str> = tokens[..end].iter().map(String::as_str).collect();
    if let Some(moved) = moves_table(&words) {
        return moved;
    }
    if may_change_search_path(&words) {
        UnparsedEffect::SearchPathMayChange
    } else {
        UnparsedEffect::Neutral
    }
}

fn may_change_search_path(words: &[&str]) -> bool {
    match words {
        [first, ..] if RUNS_CODE.contains(first) => true,
        ["ALTER", "ROLE" | "USER" | "DATABASE", ..] if words.iter().any(|word| matches!(*word, "SET" | "RESET")) => {
            true
        }
        ["ALTER", ..] if words.windows(2).any(|pair| pair == ["SET", "SCHEMA"]) => true,
        _ => words.contains(&"SET_CONFIG"),
    }
}

/// `ALTER TABLE [IF EXISTS] [ONLY] name SET SCHEMA schema`.
fn moves_table(words: &[&str]) -> Option<UnparsedEffect> {
    let ["ALTER", "TABLE", rest @ ..] = words else {
        return None;
    };
    let rest = rest.strip_prefix(&["IF", "EXISTS"]).unwrap_or(rest);
    let rest = rest.strip_prefix(&["ONLY"]).unwrap_or(rest);
    let (name, tail) = rest.split_at(qualified_name_len(rest));
    let ["SET", "SCHEMA", schema] = tail else {
        return None;
    };
    Some(UnparsedEffect::MovesTable {
        table: ObjectKey::from_text(&name.concat())?,
        schema: ObjectKey::from_text(schema)?.name().to_string(),
    })
}

/// The number of words of the possibly qualified name that `words` start with
/// (`a`, `a . b`, `a . b . c`).
fn qualified_name_len(words: &[&str]) -> usize {
    if !words.first().is_some_and(|word| is_name(word)) {
        return 0;
    }
    let mut len = 1;
    while words.get(len) == Some(&".") && words.get(len + 1).is_some_and(|word| is_name(word)) {
        len += 2;
    }
    len
}

/// Whether `word` is an identifier: a quoted one, or a word of identifier
/// characters.
fn is_name(word: &str) -> bool {
    word.starts_with('"') || word.chars().next().is_some_and(|c| c.is_alphanumeric() || c == '_')
}

/// The label of the transaction-incompatible statement `text` is, if it is one.
pub(super) fn incompatible_in_transaction(text: &str) -> Option<&'static str> {
    let tokens = code_tokens_as_text(text);
    let end = tokens.iter().position(|token| token == ";").unwrap_or(tokens.len());
    let words: Vec<&str> = tokens[..end].iter().map(String::as_str).collect();
    match words.as_slice() {
        ["CREATE", "INDEX" | "UNIQUE", ..] if creates_index_concurrently(&words) => Some("CREATE INDEX CONCURRENTLY"),
        ["DROP", "INDEX", "CONCURRENTLY", ..] => Some("DROP INDEX CONCURRENTLY"),
        ["ALTER", "TABLE", ..] if detaches_partition_concurrently(&words) => {
            Some("ALTER TABLE ... DETACH PARTITION ... CONCURRENTLY")
        }
        ["VACUUM", ..] => Some("VACUUM"),
        ["CREATE", "DATABASE", ..] => Some("CREATE DATABASE"),
        ["DROP", "DATABASE", ..] => Some("DROP DATABASE"),
        ["CREATE", "TABLESPACE", ..] => Some("CREATE TABLESPACE"),
        ["DROP", "TABLESPACE", ..] => Some("DROP TABLESPACE"),
        ["CREATE", "SUBSCRIPTION", ..] => Some("CREATE SUBSCRIPTION"),
        ["DROP", "SUBSCRIPTION", ..] => Some("DROP SUBSCRIPTION"),
        ["ALTER", "SYSTEM", ..] => Some("ALTER SYSTEM"),
        ["ALTER", "DATABASE", _, "SET", "TABLESPACE", ..] => Some("ALTER DATABASE ... SET TABLESPACE"),
        ["REINDEX", rest @ ..] => reindex(rest),
        ["CLUSTER", rest @ ..] => cluster_without_table(rest).then_some("CLUSTER without a table"),
        _ => None,
    }
}

/// `CREATE [UNIQUE] INDEX CONCURRENTLY`.
fn creates_index_concurrently(words: &[&str]) -> bool {
    matches!(
        words,
        ["CREATE", "INDEX", "CONCURRENTLY", ..] | ["CREATE", "UNIQUE", "INDEX", "CONCURRENTLY", ..]
    )
}

/// `ALTER TABLE ... DETACH PARTITION ... CONCURRENTLY`.
fn detaches_partition_concurrently(words: &[&str]) -> bool {
    words.windows(2).any(|pair| pair == ["DETACH", "PARTITION"]) && words.contains(&"CONCURRENTLY")
}

/// `REINDEX ... CONCURRENTLY` (the option is off for `CONCURRENTLY false`), and
/// `REINDEX DATABASE | SYSTEM | SCHEMA` without it, which cannot run in a
/// transaction block either. `REINDEX TABLE` and `REINDEX INDEX` can.
fn reindex(rest: &[&str]) -> Option<&'static str> {
    let (options, rest) = split_options(rest);
    if option_enabled(options, "CONCURRENTLY") || rest.get(1) == Some(&"CONCURRENTLY") {
        return Some("REINDEX ... CONCURRENTLY");
    }
    match *rest.first()? {
        "DATABASE" => Some("REINDEX DATABASE"),
        "SYSTEM" => Some("REINDEX SYSTEM"),
        "SCHEMA" => Some("REINDEX SCHEMA"),
        _ => None,
    }
}

/// `CLUSTER` with no table (`CLUSTER`, `CLUSTER VERBOSE`, `CLUSTER (VERBOSE)`)
/// reclusters every table, which cannot run in a transaction block. With a
/// table it can.
fn cluster_without_table(rest: &[&str]) -> bool {
    let (_, rest) = split_options(rest);
    rest.iter().all(|word| *word == "VERBOSE")
}

/// Whether the boolean option `name` is in `options` (the words between the
/// parentheses of an option list) and not switched off with a value such as
/// `false` or `off`.
fn option_enabled(options: &[&str], name: &str) -> bool {
    options.split(|word| *word == ",").any(|option| match option {
        [word] => *word == name,
        [word, value] => *word == name && !is_false(value),
        _ => false,
    })
}

/// Whether `value` is a spelling of false PostgreSQL accepts for a boolean
/// option (`false`, `off`, `no`, `0`, or an unambiguous prefix of them).
fn is_false(value: &str) -> bool {
    let prefix_of = |word: &str| !value.is_empty() && word.starts_with(value);
    prefix_of("FALSE") || matches!(value, "OFF" | "OF" | "NO" | "N" | "0")
}

/// The words of a leading parenthesised option list, and the words after it.
fn split_options<'a, 'b>(words: &'a [&'b str]) -> (&'a [&'b str], &'a [&'b str]) {
    if words.first() != Some(&"(") {
        return (&[], words);
    }
    match words.iter().position(|word| *word == ")") {
        Some(close) => (&words[1..close], &words[close + 1..]),
        None => (&[], words),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recognises_each_transaction_incompatible_statement() {
        let cases = [
            ("CREATE INDEX CONCURRENTLY i ON t (c)", "CREATE INDEX CONCURRENTLY"),
            (
                "create unique index concurrently i on t (c);",
                "CREATE INDEX CONCURRENTLY",
            ),
            ("DROP INDEX CONCURRENTLY IF EXISTS i", "DROP INDEX CONCURRENTLY"),
            ("drop /* c */ index concurrently i", "DROP INDEX CONCURRENTLY"),
            (
                "ALTER TABLE t DETACH PARTITION p CONCURRENTLY",
                "ALTER TABLE ... DETACH PARTITION ... CONCURRENTLY",
            ),
            ("VACUUM", "VACUUM"),
            ("VACUUM (ANALYZE) t", "VACUUM"),
            ("CREATE DATABASE reports", "CREATE DATABASE"),
            ("DROP DATABASE reports", "DROP DATABASE"),
            ("CREATE TABLESPACE fast LOCATION '/ssd'", "CREATE TABLESPACE"),
            ("DROP TABLESPACE fast", "DROP TABLESPACE"),
            (
                "CREATE SUBSCRIPTION s CONNECTION 'x' PUBLICATION p",
                "CREATE SUBSCRIPTION",
            ),
            ("DROP SUBSCRIPTION s", "DROP SUBSCRIPTION"),
            ("ALTER SYSTEM SET work_mem = '64MB'", "ALTER SYSTEM"),
            ("REINDEX INDEX CONCURRENTLY i", "REINDEX ... CONCURRENTLY"),
            ("REINDEX TABLE CONCURRENTLY t", "REINDEX ... CONCURRENTLY"),
            ("REINDEX (VERBOSE, CONCURRENTLY) TABLE t", "REINDEX ... CONCURRENTLY"),
            ("REINDEX (CONCURRENTLY) TABLE t", "REINDEX ... CONCURRENTLY"),
            ("REINDEX (CONCURRENTLY true) TABLE t", "REINDEX ... CONCURRENTLY"),
            ("REINDEX (CONCURRENTLY on, VERBOSE) INDEX i", "REINDEX ... CONCURRENTLY"),
            ("REINDEX (CONCURRENTLY false) DATABASE reports", "REINDEX DATABASE"),
            (
                "ALTER DATABASE reports SET TABLESPACE fast",
                "ALTER DATABASE ... SET TABLESPACE",
            ),
            (
                "alter database \"Reports\" set tablespace fast",
                "ALTER DATABASE ... SET TABLESPACE",
            ),
            ("REINDEX DATABASE CONCURRENTLY reports", "REINDEX ... CONCURRENTLY"),
            ("REINDEX DATABASE reports", "REINDEX DATABASE"),
            ("REINDEX SYSTEM reports", "REINDEX SYSTEM"),
            ("REINDEX SCHEMA public", "REINDEX SCHEMA"),
            ("CLUSTER", "CLUSTER without a table"),
            ("CLUSTER VERBOSE", "CLUSTER without a table"),
            ("CLUSTER (VERBOSE)", "CLUSTER without a table"),
        ];
        for (text, expected) in cases {
            assert_eq!(incompatible_in_transaction(text), Some(expected), "{text}");
        }
    }

    #[test]
    fn unparsed_statements_that_set_a_parameter_or_run_code_may_change_the_search_path() {
        let cases = [
            "SET search_path = archive",
            "set schema 'archive'",
            "RESET ALL",
            "DISCARD ALL",
            "SELECT set_config('search_path', name, false) FROM names",
            "WITH c AS (SELECT 1) SELECT * FROM c",
            "VALUES (1)",
            "DO $$ BEGIN END $$",
            "CALL switch_tenant(1)",
            "EXECUTE plan(1)",
            "INSERT INTO t SELECT f()",
            "UPDATE t SET c = f()",
            "DELETE FROM t WHERE f()",
            "CREATE TABLE t AS SELECT pg_catalog.set_config('search_path', name, false) FROM names",
            "ALTER ROLE app SET search_path = archive",
            "ALTER ROLE app RESET search_path",
            "ALTER DATABASE reports SET search_path = archive",
            "ALTER FUNCTION f() SET SCHEMA archive",
            "ALTER TYPE mood SET SCHEMA archive",
            "ALTER TABLE ONLY * SET SCHEMA archive",
            "ALTER TABLE a SET SCHEMA archive, b SET SCHEMA archive",
            "/* c */ -- n\n select 1",
        ];
        for text in cases {
            assert_eq!(
                unparsed_effect(Some(text)),
                UnparsedEffect::SearchPathMayChange,
                "{text}"
            );
        }
        assert_eq!(unparsed_effect(None), UnparsedEffect::SearchPathMayChange);
    }

    #[test]
    fn other_unparsed_statements_leave_the_search_path_known() {
        let cases = [
            "CREATE TABLE t (id int)",
            "CREATE INDEX i ON t (c)",
            "CREATE FUNCTION f() RETURNS void AS $$ SELECT set_config('search_path', 'x', false) $$ LANGUAGE sql",
            "ALTER TABLE t ADD COLUMN c int",
            "ALTER TABLE t SET (fillfactor = 70)",
            "ALTER ROLE app WITH LOGIN",
            "ALTER DATABASE reports RENAME TO archive",
            "COMMENT ON TABLE t IS 'SELECT 1'",
            "GRANT SELECT ON t TO app",
            "REVOKE ALL ON t FROM app",
            "DROP TABLE t",
            "TRUNCATE t",
            "\"SELECT\" 1",
            "",
            "-- SELECT 1",
        ];
        for text in cases {
            assert_eq!(unparsed_effect(Some(text)), UnparsedEffect::Neutral, "{text}");
        }
    }

    #[test]
    fn alter_table_set_schema_is_read_for_the_table_it_moves() {
        let table = |text: &str| ObjectKey::from_text(text).unwrap();
        let cases = [
            ("ALTER TABLE posts SET SCHEMA archive", "posts", "archive"),
            (
                "alter table if exists only public.Posts set schema Archive;",
                "public.posts",
                "archive",
            ),
            (
                "ALTER TABLE \"Tenant\".\"Posts\" SET SCHEMA \"Old\"",
                "\"Tenant\".\"Posts\"",
                "Old",
            ),
            ("ALTER TABLE /* c */ posts SET SCHEMA archive", "posts", "archive"),
        ];
        for (text, moved, schema) in cases {
            assert_eq!(
                unparsed_effect(Some(text)),
                UnparsedEffect::MovesTable {
                    table: table(moved),
                    schema: schema.to_string(),
                },
                "{text}"
            );
        }
    }

    #[test]
    fn leaves_statements_that_may_run_in_a_transaction() {
        let cases = [
            "CREATE INDEX i ON t (c)",
            "DROP INDEX i",
            "ALTER TABLE t DETACH PARTITION p",
            "ALTER TABLE t ADD COLUMN c int",
            "CREATE TABLE t (id int)",
            "REINDEX TABLE t",
            "REINDEX INDEX i",
            "REINDEX (VERBOSE) TABLE t",
            "REINDEX (CONCURRENTLY false) TABLE t",
            "REINDEX (CONCURRENTLY off) INDEX i",
            "REINDEX (VERBOSE, CONCURRENTLY 0) TABLE t",
            "REINDEX (CONCURRENTLY no) TABLE t",
            "ALTER DATABASE reports SET search_path = archive",
            "ALTER DATABASE reports RENAME TO archive",
            "ALTER TABLE t SET TABLESPACE fast",
            "CLUSTER t USING i",
            "CLUSTER VERBOSE t",
            "REFRESH MATERIALIZED VIEW CONCURRENTLY v",
            "SELECT 'VACUUM'",
            "SELECT 1; VACUUM",
            "INSERT INTO notes (body) VALUES ('ALTER SYSTEM')",
            "-- VACUUM\nSELECT 1",
            "DO $$ BEGIN VACUUM; END $$",
            "CREATE FUNCTION f() RETURNS void AS $$ ALTER SYSTEM SET x = 1 $$ LANGUAGE sql",
            "\"CLUSTER\"",
            "",
        ];
        for text in cases {
            assert_eq!(incompatible_in_transaction(text), None, "{text}");
        }
    }
}
