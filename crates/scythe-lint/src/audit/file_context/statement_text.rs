//! What the source text of a statement says about it, for the statements the
//! parsed form cannot answer for.
//!
//! - Statements PostgreSQL refuses to run inside a transaction block. The text,
//!   not the parsed statement, because the parser has no grammar for several of
//!   them (`REINDEX`, `CLUSTER`, `VACUUM (...)`, `CREATE TABLESPACE`, `ALTER
//!   SYSTEM`, `CREATE SUBSCRIPTION`) or reads one differently (`DROP INDEX
//!   CONCURRENTLY`), and a statement the parser rejects still has text.
//! - What a statement the parser rejected may do to the state the audit tracks
//!   ([`effect_of`]).
//!
//! Matching the code tokens of the statement ignores case, whitespace,
//! comments, and anything inside a string or a dollar-quoted body.

use scythe_core::code_tokens_as_text;

use super::StatementView;
use super::names::ObjectKey;

/// What a statement the parser rejected may do to the state the audit tracks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum UnparsedEffect {
    /// Nothing the audit tracks: DDL, `COMMENT`, `GRANT`, a query or a
    /// data-changing statement (which can only change the search path through
    /// a `set_config` call the text shows) and the like.
    Neutral,
    /// It may have changed the search path: it sets a parameter or runs code
    /// the audit cannot read (`SET`, `RESET`, `DISCARD`, `DO`, `CALL`,
    /// `EXECUTE`), or its text calls `set_config`.
    SearchPathMayChange,
    /// `ALTER TABLE table SET SCHEMA schema`, read exactly.
    MovesTable { table: ObjectKey, schema: String },
    /// `ALTER TYPE name SET SCHEMA schema`, read exactly.
    MovesType { name: ObjectKey, schema: String },
    /// An `ALTER TABLE` or `ALTER TYPE ... SET SCHEMA` that cannot be read
    /// exactly (several objects, an unusual form). It may have moved any of
    /// `names`, the bare names the statement mentions, to a schema the audit
    /// does not know. The search path is untouched.
    MovesUnknown { names: Vec<String> },
}

/// The leading keywords of a statement that sets a session parameter or runs
/// code the audit cannot read. A statement the parser read is classified the
/// same way: `SET`, `RESET` and `DISCARD ALL` are followed exactly, `CALL`,
/// `EXECUTE`, a `DO` block and a `set_config` call that can reach
/// `search_path` make the search path unknown.
const RUNS_CODE: [&str; 6] = ["SET", "RESET", "DISCARD", "DO", "CALL", "EXECUTE"];

/// The words that are part of the syntax of `ALTER ... SET SCHEMA`, not names.
const SET_SCHEMA_SYNTAX: [&str; 5] = ["IF", "EXISTS", "ONLY", "SET", "SCHEMA"];

/// What the statement `view`, whose source text is `text`, may do to the
/// state the audit tracks beyond what a parsed statement says for itself. Only
/// a statement the parser rejected has such an effect.
pub(super) fn effect_of(view: &StatementView<'_>, text: Option<&str>) -> UnparsedEffect {
    match view {
        StatementView::Unknown => unparsed_effect(text),
        StatementView::Parsed(_) | StatementView::Maintenance(_) => UnparsedEffect::Neutral,
    }
}

/// The effect of the statement the parser rejected whose source text is
/// `text`. A statement without text may have done anything.
fn unparsed_effect(text: Option<&str>) -> UnparsedEffect {
    let Some(text) = text else {
        return UnparsedEffect::SearchPathMayChange;
    };
    let tokens = code_tokens_as_text(text);
    let end = tokens.iter().position(|token| token == ";").unwrap_or(tokens.len());
    let words: Vec<&str> = tokens[..end].iter().map(String::as_str).collect();
    if let Some(moved) = moves_object(&words) {
        return moved;
    }
    if may_change_search_path(&words) {
        UnparsedEffect::SearchPathMayChange
    } else {
        UnparsedEffect::Neutral
    }
}

fn may_change_search_path(words: &[&str]) -> bool {
    let first = words.iter().find(|word| **word != "(");
    first.is_some_and(|first| RUNS_CODE.contains(first)) || words.iter().any(|word| names_set_config(word))
}

/// Whether the code token `word` is the identifier `set_config`: a bare word
/// (the tokens upper-case those) or a quoted one, whatever its case, as the
/// parsed form of a statement is read.
fn names_set_config(word: &str) -> bool {
    match word.strip_prefix('"').and_then(|rest| rest.strip_suffix('"')) {
        Some(quoted) => quoted.replace("\"\"", "\"").eq_ignore_ascii_case("set_config"),
        None => word == "SET_CONFIG",
    }
}

/// `ALTER TABLE | TYPE ... SET SCHEMA ...`: the table or type it moves when the
/// statement can be read exactly, else every name it mentions.
fn moves_object(words: &[&str]) -> Option<UnparsedEffect> {
    let ["ALTER", "TABLE" | "TYPE", rest @ ..] = words else {
        return None;
    };
    if !words.windows(2).any(|pair| pair == ["SET", "SCHEMA"]) {
        return None;
    }
    Some(moves_exactly(words).unwrap_or_else(|| UnparsedEffect::MovesUnknown {
        names: mentioned_names(rest),
    }))
}

/// `ALTER TABLE [IF EXISTS] [ONLY] name SET SCHEMA schema` and `ALTER TYPE name
/// SET SCHEMA schema`.
fn moves_exactly(words: &[&str]) -> Option<UnparsedEffect> {
    match words {
        ["ALTER", "TABLE", rest @ ..] => {
            let rest = rest.strip_prefix(&["IF", "EXISTS"]).unwrap_or(rest);
            let rest = rest.strip_prefix(&["ONLY"]).unwrap_or(rest);
            let (table, schema) = name_and_schema(rest)?;
            Some(UnparsedEffect::MovesTable { table, schema })
        }
        ["ALTER", "TYPE", rest @ ..] => {
            let (name, schema) = name_and_schema(rest)?;
            Some(UnparsedEffect::MovesType { name, schema })
        }
        _ => None,
    }
}

/// The object and the schema of `name SET SCHEMA schema`.
fn name_and_schema(words: &[&str]) -> Option<(ObjectKey, String)> {
    let (name, tail) = words.split_at(qualified_name_len(words));
    let ["SET", "SCHEMA", schema] = tail else {
        return None;
    };
    Some((
        ObjectKey::from_text(&name.concat())?,
        ObjectKey::from_text(schema)?.name().to_string(),
    ))
}

/// The case-folded bare names among `words`, in order.
fn mentioned_names(words: &[&str]) -> Vec<String> {
    words
        .iter()
        .filter(|word| is_name(word) && !SET_SCHEMA_SYNTAX.contains(word))
        .filter_map(|word| ObjectKey::from_text(word))
        .map(|key| key.name().to_string())
        .collect()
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
            "DO $$ BEGIN END $$",
            "CALL switch_tenant(1)",
            "( CALL switch_tenant(1) )",
            "EXECUTE plan(1)",
            "SELECT set_config('search_path', name, false) FROM names",
            "(SELECT set_config('search_path', name, false) FROM names)",
            "INSERT INTO t SELECT set_config('search_path', name, false) FROM names",
            "WITH c AS (SELECT set_config('search_path', 'x', true)) SELECT * FROM c",
            "CREATE TABLE t AS SELECT pg_catalog.set_config('search_path', name, false) FROM names",
            "SELECT \"set_config\"('search_path', name, false) FROM names",
            "SELECT pg_catalog.\"set_config\"('search_path', name, false) FROM names",
            "SELECT \"SET_CONFIG\"('search_path', name, false) FROM names",
            "SELECT pg_catalog . \"Set_Config\" ( 'search_path', name, false ) FROM names",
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
            "CREATE TABLESPACE fast LOCATION '/ssd'",
            "CREATE SUBSCRIPTION s CONNECTION 'x' PUBLICATION p",
            "ALTER TABLE t ADD COLUMN c int",
            "ALTER TABLE t SET (fillfactor = 70)",
            "ALTER ROLE app WITH LOGIN",
            "ALTER ROLE app SET search_path = archive",
            "ALTER ROLE app RESET search_path",
            "ALTER DATABASE reports SET search_path = archive",
            "ALTER DATABASE reports RENAME TO archive",
            "ALTER SYSTEM SET work_mem = '64MB'",
            "ALTER FUNCTION f() SET SCHEMA archive",
            "ALTER SEQUENCE s SET SCHEMA archive",
            "ALTER VIEW v SET SCHEMA archive",
            "COMMENT ON TABLE t IS 'SELECT 1'",
            "GRANT SELECT ON t TO app",
            "REVOKE ALL ON t FROM app",
            "DROP TABLE t",
            "TRUNCATE t",
            "SELECT f()",
            "(SELECT f())",
            "SELECT 'set_config' FROM names",
            "SELECT \"set_config_x\"(name) FROM names",
            "SELECT \"set\"\"config\"(name) FROM names",
            "SELECT 1 +",
            "WITH c AS (SELECT 1) SELECT * FROM c",
            "VALUES (1)",
            "INSERT INTO t SELECT f()",
            "UPDATE t SET c = f()",
            "DELETE FROM t WHERE f()",
            "MERGE INTO t USING s ON t.id = s.id WHEN MATCHED THEN DELETE",
            "EXPLAIN SELECT f()",
            "COPY t FROM STDIN",
            "\"SELECT\" 1",
            "",
            "-- SELECT 1",
            "/* c */ -- n\n select 1",
        ];
        for text in cases {
            assert_eq!(unparsed_effect(Some(text)), UnparsedEffect::Neutral, "{text}");
        }
    }

    #[test]
    fn effect_of_reads_the_text_of_a_rejected_statement_only() {
        use scythe_core::maintenance::MaintenanceKind;

        let unknown = StatementView::Unknown;
        assert_eq!(
            effect_of(&unknown, Some("SET search_path = archive")),
            UnparsedEffect::SearchPathMayChange
        );
        assert_eq!(effect_of(&unknown, Some("DROP TABLE t")), UnparsedEffect::Neutral);
        assert_eq!(effect_of(&unknown, None), UnparsedEffect::SearchPathMayChange);
        let maintenance = StatementView::Maintenance(MaintenanceKind::Do);
        assert_eq!(
            effect_of(&maintenance, Some("SET search_path = archive")),
            UnparsedEffect::Neutral
        );
    }

    #[test]
    fn an_alter_table_or_type_set_schema_that_cannot_be_read_exactly_may_move_every_name_it_mentions() {
        let cases = [
            ("ALTER TABLE a SET SCHEMA x, b SET SCHEMA y", vec!["a", "x", "b", "y"]),
            ("ALTER TYPE a SET SCHEMA x, b SET SCHEMA y", vec!["a", "x", "b", "y"]),
            ("alter type if exists \"Mood\" set schema \"Old\"", vec!["Mood", "Old"]),
            ("ALTER TABLE ONLY * SET SCHEMA archive", vec!["archive"]),
        ];
        for (text, names) in cases {
            assert_eq!(
                unparsed_effect(Some(text)),
                UnparsedEffect::MovesUnknown {
                    names: names.into_iter().map(str::to_string).collect()
                },
                "{text}"
            );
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
    fn alter_type_set_schema_is_read_for_the_type_it_moves() {
        let name = |text: &str| ObjectKey::from_text(text).unwrap();
        let cases = [
            ("ALTER TYPE mood SET SCHEMA archive", "mood", "archive"),
            ("alter type public.Mood set schema Archive;", "public.mood", "archive"),
            (
                "ALTER TYPE \"Tenant\".\"Mood\" SET SCHEMA \"Old\"",
                "\"Tenant\".\"Mood\"",
                "Old",
            ),
        ];
        for (text, moved, schema) in cases {
            assert_eq!(
                unparsed_effect(Some(text)),
                UnparsedEffect::MovesType {
                    name: name(moved),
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
