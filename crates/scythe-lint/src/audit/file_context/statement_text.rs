//! What the source text of a statement says about it, for the statements the
//! parsed form cannot answer for.
//!
//! - Statements PostgreSQL refuses to run inside a transaction block. The text,
//!   not the parsed statement, because the parser has no grammar for several of
//!   them (`REINDEX`, `CLUSTER`, `VACUUM (...)`, `CREATE TABLESPACE`, `ALTER
//!   SYSTEM`, `CREATE SUBSCRIPTION`, `DROP INDEX CONCURRENTLY`), and a
//!   statement the parser rejects still has text.
//! - What a statement the parser rejected may do to the state the audit tracks
//!   ([`Step::of`]).
//! - The locks of the statements the parser has no grammar for or reads only in
//!   part (`REINDEX`, `CLUSTER`, `VACUUM`, `DROP INDEX CONCURRENTLY`, `ALTER
//!   TABLE ... SET TABLESPACE`), which the lock table classifies from the
//!   parsed statement for every other one ([`statement_locks`]).
//!
//! Matching the code tokens of the statement ignores case, whitespace,
//! comments, and anything inside a string or a dollar-quoted body. Every
//! statement is asked whether it cannot run in a transaction block, so that
//! question reads the first two tokens of the text and goes on only for a
//! statement that can be one.

use scythe_core::maintenance::MaintenanceKind;
use scythe_core::{code_tokens_as_text, code_tokens_as_text_iter};
use sqlparser::ast::Statement;

use super::StatementView;
use super::names::ObjectKey;
use crate::audit::lock_table::{self, LockTarget, Shape, StatementLock};
use crate::audit::migration_settings::MigrationSettings;

/// A statement as the forward pass reads it: the parsed statement, or what the
/// text of one the parser did not read may do to the state the audit tracks.
#[derive(Debug, Clone)]
pub(super) enum Step<'a> {
    Parsed(&'a sqlparser::ast::Statement),
    Unparsed(UnparsedEffect),
}

impl<'a> Step<'a> {
    /// The step for the statement `view`, whose source text is `text`. The text
    /// of a statement the parser did not read is classified once, here, and
    /// only for PostgreSQL, whose statements the classification knows; another
    /// dialect's unread statement changes nothing the audit tracks, except
    /// that it may have put rows into a table.
    pub(super) fn of(view: &StatementView<'a>, text: Option<&str>, postgres: bool) -> Self {
        match view {
            StatementView::Parsed(stmt) => Self::Parsed(stmt),
            // A `DROP INDEX CONCURRENTLY` cannot change the search path, so
            // without its text it changes nothing the audit tracks.
            StatementView::Maintenance(MaintenanceKind::DropIndexConcurrently) if text.is_none() => {
                Self::Unparsed(UnparsedEffect::Neutral)
            }
            StatementView::Maintenance(MaintenanceKind::Do | MaintenanceKind::DropIndexConcurrently)
            | StatementView::Unknown
                if postgres =>
            {
                Self::Unparsed(unparsed_effect(text))
            }
            StatementView::Unknown => Self::Unparsed(rows_effect(text)),
            StatementView::Maintenance(_) => Self::Unparsed(UnparsedEffect::Neutral),
        }
    }
}

/// What a statement the parser rejected may do to the state the audit tracks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum UnparsedEffect {
    /// Nothing the audit tracks: DDL, `COMMENT`, `GRANT`, a query, a `DELETE`
    /// (which can only change the search path through a `set_config` call the
    /// text shows), a `DO` block that names none of `search_path`,
    /// `lock_timeout`, `set_config`, `EXECUTE` and `RESET`, and the like.
    Neutral,
    /// It may have put rows into any table the file created so far: an
    /// `INSERT`, `UPDATE`, `MERGE` or `COPY ... FROM`, or a `WITH` query that
    /// names one of them. The text does not say which table without parsing
    /// it. A statement that may also change the search path is
    /// [`UnparsedEffect::SearchPathMayChange`].
    MayPopulateRows,
    /// It may have changed the search path or the `lock_timeout`: it sets a
    /// parameter or runs code the audit cannot read (`SET`, `RESET`, `DISCARD`,
    /// `CALL`, `EXECUTE`, a `DO` block that names `search_path`, `lock_timeout`,
    /// `set_config`, `EXECUTE` or `RESET`), or its text calls `set_config`. Code
    /// the audit cannot read may also have put rows into any table the file
    /// created so far.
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
    /// An `ALTER` or `DROP` of a function or routine the parser did not read
    /// (`ALTER ROUTINE`, `DROP ROUTINE`, or a form of `ALTER FUNCTION` it
    /// rejects). It may have renamed, moved, dropped or changed the volatility
    /// of any function of one of `names`, the bare names the statement
    /// mentions. The search path is untouched.
    ChangesFunctions { names: Vec<String> },
    /// `CREATE DOMAIN name ...` the parser did not read (a `NOT NULL` domain is
    /// one). The domain is assumed to carry constraints. The search path is
    /// untouched.
    CreatesDomain { name: ObjectKey },
    /// `ALTER DOMAIN name ...`, which the parser has no grammar for, in a form
    /// that constrains, renames or moves the domain. The search path is
    /// untouched.
    AltersDomain { name: ObjectKey, change: DomainChange },
    /// `DROP INDEX CONCURRENTLY [IF EXISTS] name [, ...]`, read exactly: the
    /// file no longer has the indexes named.
    DropsIndexes { names: Vec<ObjectKey> },
    /// `DROP INDEX [CONCURRENTLY] IF EXISTS name [, ...]` that the parser has
    /// no grammar for (the `CONCURRENTLY` form), read exactly: the indexes it
    /// drops when they exist.
    DropsIndexIfExists { names: Vec<ObjectKey> },
}

/// What an `ALTER DOMAIN` does to the domain the audit tracks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum DomainChange {
    /// `ADD CONSTRAINT` or `SET NOT NULL`, or a form that cannot be read: the
    /// domain is assumed to carry a constraint from now on.
    Constrain,
    /// `RENAME TO`: the new bare name, case-folded.
    Rename(String),
    /// `SET SCHEMA`: the new schema, case-folded.
    SetSchema(String),
}

/// The leading keywords of a statement that sets a session parameter or runs
/// code the audit cannot read. A statement the parser read is classified the
/// same way: `SET`, `RESET` and `DISCARD ALL` are followed exactly, `CALL`,
/// `EXECUTE` and a `set_config` call that can reach `search_path` make the
/// search path unknown. A `DO` block does only when its body says it may
/// ([`body_may_change_search_path`]).
const RUNS_CODE: [&str; 5] = ["SET", "RESET", "DISCARD", "CALL", "EXECUTE"];

/// What a `DO` block body names, as words of its code (comments and strings are
/// not code), when the block can change the search path or the `lock_timeout`:
/// the settings, the function that sets them, dynamic SQL, which can run
/// either, or `RESET`. A function the block calls that changes one is not
/// followed.
const DO_BODY_IDENTIFIERS: [&str; 3] = ["search_path", "lock_timeout", "set_config"];

/// The keywords of a `DO` block body that make it change the search path.
const DO_BODY_KEYWORDS: [&str; 2] = ["EXECUTE", "RESET"];

/// The words that are part of the syntax of `ALTER ... SET SCHEMA`, not names.
const SET_SCHEMA_SYNTAX: [&str; 5] = ["IF", "EXISTS", "ONLY", "SET", "SCHEMA"];

/// The keywords of a statement that put rows into a table.
const ROW_WRITING_KEYWORDS: [&str; 3] = ["INSERT", "UPDATE", "MERGE"];

/// The effect on the rows of a statement of a dialect other than PostgreSQL
/// that the parser rejected, whose source text is `text`.
fn rows_effect(text: Option<&str>) -> UnparsedEffect {
    let Some(text) = text else {
        return UnparsedEffect::Neutral;
    };
    let tokens = code_tokens_as_text(text);
    if may_populate_rows(&first_statement_words(&tokens)) {
        UnparsedEffect::MayPopulateRows
    } else {
        UnparsedEffect::Neutral
    }
}

/// The code tokens of the first statement of `tokens`, up to its `;`.
fn first_statement_words(tokens: &[String]) -> Vec<&str> {
    let end = tokens.iter().position(|token| token == ";").unwrap_or(tokens.len());
    tokens[..end].iter().map(String::as_str).collect()
}

/// The effect of the statement the parser rejected whose source text is
/// `text`. A statement without text may have done anything.
fn unparsed_effect(text: Option<&str>) -> UnparsedEffect {
    let Some(text) = text else {
        return UnparsedEffect::SearchPathMayChange;
    };
    let tokens = code_tokens_as_text(text);
    let words = first_statement_words(&tokens);
    if let Some(moved) = moves_object(&words) {
        return moved;
    }
    if let Some(changed) = changes_functions(&words) {
        return changed;
    }
    if let Some(created) = creates_domain(&words) {
        return created;
    }
    if let Some(altered) = alters_domain(&words) {
        return altered;
    }
    if let Some(names) = drops_indexes_if_exists(&words) {
        return UnparsedEffect::DropsIndexIfExists { names };
    }
    if let Some(dropped) = drops_indexes(&words) {
        return dropped;
    }
    if may_change_search_path(&words) {
        UnparsedEffect::SearchPathMayChange
    } else if may_populate_rows(&words) {
        UnparsedEffect::MayPopulateRows
    } else {
        UnparsedEffect::Neutral
    }
}

/// Whether the statement `words` is a data-changing one: it starts with
/// `INSERT`, `UPDATE`, `MERGE` or `COPY table ... FROM`, or it is a `WITH` query
/// that names `INSERT`, `UPDATE` or `MERGE`.
fn may_populate_rows(words: &[&str]) -> bool {
    let mut words = words.iter().copied().skip_while(|word| *word == "(");
    match words.next() {
        Some("INSERT" | "UPDATE" | "MERGE") => true,
        Some("COPY") => {
            let rest: Vec<&str> = words.collect();
            rest.first() != Some(&"(") && rest.contains(&"FROM")
        }
        Some("WITH") => words.any(|word| ROW_WRITING_KEYWORDS.contains(&word)),
        _ => false,
    }
}

fn may_change_search_path(words: &[&str]) -> bool {
    match words.iter().find(|word| **word != "(") {
        Some(&"DO") => do_body_may_change_search_path(words),
        Some(first) if RUNS_CODE.contains(first) => true,
        _ => words.iter().any(|word| names_identifier(word, "set_config")),
    }
}

/// Whether the `DO` statement `words` has a body (a string or a dollar-quoted
/// one) whose code can change the search path.
fn do_body_may_change_search_path(words: &[&str]) -> bool {
    words
        .iter()
        .filter_map(|word| quoted_text(word))
        .any(|body| body_may_change_search_path(&body))
}

/// The text inside a string or dollar-quoted token, as written.
fn quoted_text(token: &str) -> Option<String> {
    if let Some(string) = token.strip_prefix('\'') {
        return Some(string.strip_suffix('\'').unwrap_or(string).replace("''", "'"));
    }
    let delimiter_end = token.strip_prefix('$')?.find('$')? + 2;
    let (delimiter, rest) = token.split_at(delimiter_end);
    Some(rest.strip_suffix(delimiter).unwrap_or(rest).to_string())
}

/// Whether the code of a `DO` block body names `search_path`, `lock_timeout` or
/// `set_config`, runs dynamic SQL (`EXECUTE`) or `RESET`s a setting. The `EXECUTE` of a `GRANT`
/// or `REVOKE` is a privilege, not a statement.
fn body_may_change_search_path(body: &str) -> bool {
    let mut privilege_statement = false;
    for token in code_tokens_as_text_iter(body) {
        match token.as_str() {
            ";" => privilege_statement = false,
            "GRANT" | "REVOKE" => privilege_statement = true,
            "EXECUTE" if privilege_statement => {}
            keyword if DO_BODY_KEYWORDS.contains(&keyword) => return true,
            _ if DO_BODY_IDENTIFIERS.iter().any(|name| names_identifier(&token, name)) => return true,
            _ => {}
        }
    }
    false
}

/// Whether the code token `word` is the identifier `name` (lower case): a bare
/// word (the tokens upper-case those) or a quoted one, whatever its case, as the
/// parsed form of a statement is read.
fn names_identifier(word: &str, name: &str) -> bool {
    match word.strip_prefix('"').and_then(|rest| rest.strip_suffix('"')) {
        Some(quoted) => quoted.replace("\"\"", "\"").eq_ignore_ascii_case(name),
        None => word.eq_ignore_ascii_case(name),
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

/// `ALTER | DROP FUNCTION | ROUTINE ...`: the functions it may change, every
/// name it mentions. A parsed `ALTER FUNCTION` and `DROP FUNCTION` are read
/// exactly instead, so this is the text of what the parser rejected.
fn changes_functions(words: &[&str]) -> Option<UnparsedEffect> {
    let ["ALTER" | "DROP", "FUNCTION" | "ROUTINE", rest @ ..] = words else {
        return None;
    };
    Some(UnparsedEffect::ChangesFunctions {
        names: mentioned_names(rest),
    })
}

/// `CREATE DOMAIN name ...`: the domain it creates.
fn creates_domain(words: &[&str]) -> Option<UnparsedEffect> {
    let ["CREATE", "DOMAIN", rest @ ..] = words else {
        return None;
    };
    let name = ObjectKey::from_text(&rest[..qualified_name_len(rest)].concat())?;
    Some(UnparsedEffect::CreatesDomain { name })
}

/// `ALTER DOMAIN name action`: the change to the domain, `None` for an action
/// that leaves what the audit tracks as it is (`DROP`, `SET DEFAULT`, `OWNER TO`,
/// `RENAME CONSTRAINT`, `VALIDATE CONSTRAINT`). A `DROP` leaves the domain
/// constrained, as it may have other constraints.
fn alters_domain(words: &[&str]) -> Option<UnparsedEffect> {
    let ["ALTER", "DOMAIN", rest @ ..] = words else {
        return None;
    };
    let (name, action) = rest.split_at(qualified_name_len(rest));
    let name = ObjectKey::from_text(&name.concat())?;
    let change = match action {
        ["DROP" | "OWNER" | "VALIDATE", ..] | ["SET", "DEFAULT", ..] | ["RENAME", "CONSTRAINT", ..] => return None,
        ["RENAME", "TO", new] => DomainChange::Rename(ObjectKey::from_text(new)?.name().to_string()),
        ["SET", "SCHEMA", schema] => DomainChange::SetSchema(ObjectKey::from_text(schema)?.name().to_string()),
        _ => DomainChange::Constrain,
    };
    Some(UnparsedEffect::AltersDomain { name, change })
}

/// `DROP INDEX CONCURRENTLY [IF EXISTS] name [, ...]`, the form the parser does
/// not read: the indexes it drops.
fn drops_indexes(words: &[&str]) -> Option<UnparsedEffect> {
    let ["DROP", "INDEX", "CONCURRENTLY", rest @ ..] = words else {
        return None;
    };
    let rest = rest.strip_prefix(&["IF", "EXISTS"]).unwrap_or(rest);
    Some(UnparsedEffect::DropsIndexes {
        names: read_names(rest),
    })
}

/// The indexes `DROP INDEX [CONCURRENTLY] IF EXISTS name [, ...]` drops; `None`
/// for any other statement and for a form that cannot be read exactly.
fn drops_indexes_if_exists(words: &[&str]) -> Option<Vec<ObjectKey>> {
    let rest = words.strip_prefix(&["DROP", "INDEX"])?;
    let rest = rest.strip_prefix(&["CONCURRENTLY"]).unwrap_or(rest);
    let mut rest = rest.strip_prefix(&["IF", "EXISTS"])?;
    let mut names = Vec::new();
    loop {
        let len = qualified_name_len(rest);
        if len == 0 {
            return None;
        }
        names.push(ObjectKey::from_text(&rest[..len].concat())?);
        rest = &rest[len..];
        match rest.split_first() {
            Some((&",", tail)) => rest = tail,
            _ => return Some(names),
        }
    }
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

/// The code tokens of the statement `text` up to its terminator, upper-cased,
/// one at a time.
fn statement_words(text: &str) -> impl Iterator<Item = String> + '_ {
    code_tokens_as_text_iter(text).take_while(|token| token != ";")
}

/// The statements that may be one PostgreSQL refuses to run inside a
/// transaction block, by their first keyword and the second keywords that can
/// make them one (`None`: any). Every other statement is left after two tokens.
const MAY_NOT_RUN_IN_TRANSACTION: [(&str, Option<&[&str]>); 6] = [
    (
        "CREATE",
        Some(&["INDEX", "UNIQUE", "DATABASE", "TABLESPACE", "SUBSCRIPTION"]),
    ),
    ("DROP", Some(&["INDEX", "DATABASE", "TABLESPACE", "SUBSCRIPTION"])),
    ("ALTER", Some(&["TABLE", "SYSTEM", "DATABASE"])),
    ("VACUUM", None),
    ("REINDEX", None),
    ("CLUSTER", None),
];

/// Whether a statement that starts with the keywords `first` and `second` may
/// be one of [`MAY_NOT_RUN_IN_TRANSACTION`].
fn may_not_run_in_transaction(first: &str, second: Option<&str>) -> bool {
    MAY_NOT_RUN_IN_TRANSACTION.iter().any(|(keyword, seconds)| {
        *keyword == first && seconds.is_none_or(|seconds| second.is_some_and(|word| seconds.contains(&word)))
    })
}

/// The label of the transaction-incompatible statement `text` is, if it is one.
pub(super) fn incompatible_in_transaction(text: &str) -> Option<&'static str> {
    let mut rest = statement_words(text);
    let first = rest.next()?;
    let second = rest.next();
    if !may_not_run_in_transaction(&first, second.as_deref()) {
        return None;
    }
    let tokens: Vec<String> = std::iter::once(first).chain(second).chain(rest).collect();
    let words: Vec<&str> = tokens.iter().map(String::as_str).collect();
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
        ["CREATE", "SUBSCRIPTION", ..] if creates_replication_slot(&words) => Some("CREATE SUBSCRIPTION"),
        ["DROP", "SUBSCRIPTION", ..] => Some("DROP SUBSCRIPTION"),
        ["ALTER", "SYSTEM", ..] => Some("ALTER SYSTEM"),
        ["ALTER", "DATABASE", _, "SET", "TABLESPACE", ..] => Some("ALTER DATABASE ... SET TABLESPACE"),
        ["REINDEX", rest @ ..] => reindex(rest),
        ["CLUSTER", rest @ ..] => cluster_without_table(rest).then_some("CLUSTER without a table"),
        _ => None,
    }
}

/// A `CREATE SUBSCRIPTION` creates the replication slot on the publisher, which
/// cannot run in a transaction block, unless its `WITH` options say `create_slot
/// = false` or `connect = false` (which connects to nothing and creates no
/// slot).
fn creates_replication_slot(words: &[&str]) -> bool {
    let Some(with) = words.windows(2).position(|pair| pair == ["WITH", "("]) else {
        return true;
    };
    let (options, _) = split_options(&words[with + 1..]);
    !["CREATE_SLOT", "CONNECT"]
        .iter()
        .any(|name| option_set_to_false(options, name))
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
        [word, value] => *word == name && !is_false(&value.trim_matches('\'').to_ascii_uppercase()),
        _ => false,
    })
}

/// Whether the option `name` is in `options` as `name = value` with a value that
/// is a spelling of false, written bare or as a string (`connect = 'off'`).
fn option_set_to_false(options: &[&str], name: &str) -> bool {
    options.split(|word| *word == ",").any(|option| match option {
        [word, "=", value] => *word == name && is_false(&value.trim_matches('\'').to_ascii_uppercase()),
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

/// The locks of the statement `view`, whose source text is `text`. A parsed
/// statement is classified from its parse tree, except `VACUUM`, which the
/// parser reads only up to its options, and the statements that have no parse
/// tree are classified from their text.
pub(super) fn statement_locks(
    view: &StatementView<'_>,
    text: Option<&str>,
    settings: &MigrationSettings,
) -> Vec<StatementLock> {
    match view {
        StatementView::Parsed(stmt) if !matches!(stmt, Statement::Vacuum(_)) => lock_table::locks_of(stmt, settings),
        _ => text.map(locks_from_text).unwrap_or_default(),
    }
}

/// The locks of the statement `text` from its leading keywords: `REINDEX`,
/// `CLUSTER`, `VACUUM FULL`, `DROP INDEX` and `ALTER TABLE ... SET TABLESPACE`.
fn locks_from_text(text: &str) -> Vec<StatementLock> {
    let tokens = code_tokens_as_text(text);
    let end = tokens.iter().position(|token| token == ";").unwrap_or(tokens.len());
    let words: Vec<&str> = tokens[..end].iter().map(String::as_str).collect();
    match words.as_slice() {
        ["VACUUM", rest @ ..] => vacuum_full_locks(rest),
        ["REINDEX", rest @ ..] => reindex_locks(rest),
        ["CLUSTER", rest @ ..] => cluster_locks(rest),
        ["DROP", "INDEX", rest @ ..] => drop_index_locks(rest),
        ["ALTER", "TABLE", rest @ ..] => set_tablespace_locks(rest),
        _ => Vec::new(),
    }
}

/// The words of `VACUUM` that are options written without parentheses.
const VACUUM_FLAGS: [&str; 5] = ["FULL", "FREEZE", "VERBOSE", "ANALYZE", "ANALYSE"];

/// `VACUUM (FULL) [table, ...]` and `VACUUM FULL [table, ...]`: every table
/// named, or every table of the database. A `VACUUM` without `FULL` takes
/// `SHARE UPDATE EXCLUSIVE` and is not a schema change, so it has no lock here.
fn vacuum_full_locks(rest: &[&str]) -> Vec<StatementLock> {
    let (options, after) = split_options(rest);
    let flags = after.iter().take_while(|word| VACUUM_FLAGS.contains(*word)).count();
    let full = option_enabled(options, "FULL") || after[..flags].contains(&"FULL");
    if !full {
        return Vec::new();
    }
    let tables = read_names(&after[flags..]);
    if tables.is_empty() {
        return vec![vacuum_full(LockTarget::Everything(
            "every table of the database".to_string(),
        ))];
    }
    tables
        .into_iter()
        .map(|table| vacuum_full(LockTarget::Relation(table)))
        .collect()
}

fn vacuum_full(target: LockTarget) -> StatementLock {
    StatementLock::table_rewrite(Shape::VacuumFull, "VACUUM FULL", target)
}

/// `REINDEX [(options)] { INDEX | TABLE | SCHEMA | DATABASE | SYSTEM } [CONCURRENTLY] name`.
/// `REINDEX TABLE` also locks the table itself (`SHARE`), besides the indexes it rebuilds.
fn reindex_locks(rest: &[&str]) -> Vec<StatementLock> {
    let (options, rest) = split_options(rest);
    let Some((kind, tail)) = rest.split_first() else {
        return Vec::new();
    };
    let (concurrent_keyword, tail) = match tail.split_first() {
        Some((&"CONCURRENTLY", after)) => (true, after),
        _ => (false, tail),
    };
    let concurrently = concurrent_keyword || option_enabled(options, "CONCURRENTLY");
    let name = read_name(tail).map(|(key, _)| key);
    let target = match (*kind, name) {
        ("INDEX", Some(key)) => LockTarget::Index(key),
        ("TABLE", Some(key)) => LockTarget::Relation(key),
        ("SCHEMA" | "DATABASE" | "SYSTEM", name) => LockTarget::Everything(everything_in(kind, name.as_ref())),
        _ => return Vec::new(),
    };
    let table_lock = match &target {
        LockTarget::Relation(_) => Some(lock_table::reindex_table_lock(concurrently, target.clone())),
        _ => None,
    };
    std::iter::once(lock_table::reindex_lock(concurrently, target))
        .chain(table_lock)
        .collect()
}

/// What `REINDEX SCHEMA | DATABASE | SYSTEM` rebuilds, as a message names it.
fn everything_in(kind: &str, name: Option<&ObjectKey>) -> String {
    let kind = kind.to_ascii_lowercase();
    match name {
        Some(key) => format!("{kind} {}", LockTarget::Relation(key.clone()).name()),
        None => format!("the current {kind}"),
    }
}

/// `CLUSTER [VERBOSE | (options)] [table [USING index]]` and the old `CLUSTER
/// index ON table`: the table, or every table clustered before.
fn cluster_locks(rest: &[&str]) -> Vec<StatementLock> {
    let (_, rest) = split_options(rest);
    let rest = rest.strip_prefix(&["VERBOSE"]).unwrap_or(rest);
    let target = match read_name(rest) {
        None => LockTarget::Everything("every table clustered before".to_string()),
        Some((first, tail)) => match tail.split_first() {
            Some((&"ON", after)) => match read_name(after) {
                Some((table, _)) => LockTarget::Relation(table),
                None => return Vec::new(),
            },
            _ => LockTarget::Relation(first),
        },
    };
    vec![StatementLock::table_rewrite(Shape::Cluster, "CLUSTER", target)]
}

/// `DROP INDEX [CONCURRENTLY] [IF EXISTS] name [, ...]`.
fn drop_index_locks(rest: &[&str]) -> Vec<StatementLock> {
    let (concurrently, rest) = match rest.split_first() {
        Some((&"CONCURRENTLY", after)) => (true, after),
        _ => (false, rest),
    };
    let rest = rest.strip_prefix(&["IF", "EXISTS"]).unwrap_or(rest);
    read_names(rest)
        .into_iter()
        .map(|index| lock_table::drop_index_lock(concurrently, LockTarget::Index(index)))
        .collect()
}

/// `ALTER TABLE [IF EXISTS] [ONLY] name ... SET TABLESPACE ...` and `ALTER TABLE
/// ALL IN TABLESPACE ... SET TABLESPACE ...`, which move the table's files.
fn set_tablespace_locks(rest: &[&str]) -> Vec<StatementLock> {
    if !rest.windows(2).any(|pair| pair == ["SET", "TABLESPACE"]) {
        return Vec::new();
    }
    let target = if rest.first() == Some(&"ALL") {
        LockTarget::Everything("every table of the tablespace".to_string())
    } else {
        let rest = rest.strip_prefix(&["IF", "EXISTS"]).unwrap_or(rest);
        let rest = rest.strip_prefix(&["ONLY"]).unwrap_or(rest);
        match read_name(rest) {
            Some((table, _)) => LockTarget::Relation(table),
            None => return Vec::new(),
        }
    };
    vec![StatementLock::table_rewrite(
        Shape::TableRewrite,
        "ALTER TABLE ... SET TABLESPACE",
        target,
    )]
}

/// The possibly qualified name `words` start with, and the words after it.
fn read_name<'a, 'b>(words: &'a [&'b str]) -> Option<(ObjectKey, &'a [&'b str])> {
    let len = qualified_name_len(words);
    let key = ObjectKey::from_text(&words[..len].concat())?;
    Some((key, &words[len..]))
}

/// The comma separated names `words` start with, each possibly followed by a
/// parenthesised column list (`VACUUM t (a, b), u`).
fn read_names(mut words: &[&str]) -> Vec<ObjectKey> {
    let mut names = Vec::new();
    while let Some((key, after)) = read_name(words) {
        names.push(key);
        words = skip_columns(after);
        match words.split_first() {
            Some((&",", tail)) => words = tail,
            _ => break,
        }
    }
    names
}

/// `words` without a leading parenthesised column list.
fn skip_columns<'a, 'b>(words: &'a [&'b str]) -> &'a [&'b str] {
    match (words.first(), words.iter().position(|word| *word == ")")) {
        (Some(&"("), Some(close)) => &words[close + 1..],
        _ => words,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audit::lock_table::LockMode;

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
            (
                "CREATE SUBSCRIPTION s CONNECTION 'x' PUBLICATION p WITH (create_slot = true)",
                "CREATE SUBSCRIPTION",
            ),
            (
                "CREATE SUBSCRIPTION s CONNECTION 'x' PUBLICATION p, q WITH (copy_data = false, slot_name = 's')",
                "CREATE SUBSCRIPTION",
            ),
            (
                "CREATE SUBSCRIPTION s CONNECTION 'x' PUBLICATION p WITH (connect = true)",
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
            "DELETE FROM t WHERE f()",
            "EXPLAIN SELECT f()",
            "COPY t TO STDOUT",
            "COPY (SELECT 1) TO STDOUT",
            "COPY (SELECT id FROM t) TO STDOUT",
            "WITH c AS (SELECT 1) DELETE FROM t WHERE id IN (SELECT * FROM c)",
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
    fn an_unparsed_statement_that_writes_rows_may_populate_any_table() {
        let cases = [
            "INSERT INTO t SELECT f()",
            "insert into t select",
            "UPDATE t SET c = f()",
            "MERGE INTO t USING s ON t.id = s.id WHEN MATCHED THEN DELETE",
            "COPY t FROM STDIN",
            "COPY t (id) FROM '/tmp/t.csv'",
            "WITH ins AS (INSERT INTO t SELECT 1 RETURNING id) SELECT +",
            "WITH c AS (SELECT 1) UPDATE t SET id = 1 WHERE",
            "(INSERT INTO t SELECT 1",
        ];
        for text in cases {
            assert_eq!(unparsed_effect(Some(text)), UnparsedEffect::MayPopulateRows, "{text}");
        }
    }

    #[test]
    fn an_unparsed_statement_that_writes_rows_and_may_change_the_search_path_is_read_as_the_latter() {
        let text = "INSERT INTO t SELECT set_config('search_path', n, false) FROM";
        assert_eq!(unparsed_effect(Some(text)), UnparsedEffect::SearchPathMayChange);
    }

    #[test]
    fn a_do_block_may_change_the_search_path_only_when_its_body_says_so() {
        let may_change = [
            "DO $$ BEGIN SET search_path = archive; END $$",
            "DO $$ BEGIN SET LOCAL SEARCH_PATH TO archive; END $$",
            "DO $$ BEGIN PERFORM set_config('search_path', 'archive', false); END $$",
            "DO $$ BEGIN PERFORM SET_CONFIG('x', 'y', false); END $$",
            "DO $$ BEGIN EXECUTE format('SET search_path = %I', 'archive'); END $$",
            "DO $$ BEGIN execute 'select 1'; END $$",
            "DO $$ BEGIN RESET ALL; END $$",
            "DO $$ BEGIN reset search_path; END $$",
            "DO $$ BEGIN SET lock_timeout = '5s'; END $$",
            "DO $$ BEGIN SET LOCAL LOCK_TIMEOUT TO '5s'; END $$",
            "DO $$ BEGIN PERFORM set_config('lock_timeout', '5s', true); END $$",
            "DO $$ BEGIN SET SESSION \"lock_timeout\" = '5s'; END $$",
            "DO $$ BEGIN GRANT EXECUTE ON FUNCTION f() TO app; EXECUTE 'x'; END $$",
            "DO $$ BEGIN PERFORM \"set_config\"('x', 'y', false); END $$",
            "DO LANGUAGE plpgsql $body$ BEGIN EXECUTE 'x'; END $body$",
            "DO 'BEGIN EXECUTE ''x''; END'",
            "DO $$ BEGIN EXECUTE 'x'; END $$ LANGUAGE plpgsql",
        ];
        for text in may_change {
            assert_eq!(
                unparsed_effect(Some(text)),
                UnparsedEffect::SearchPathMayChange,
                "{text}"
            );
        }
        let inert = [
            "DO $$ BEGIN END $$",
            "DO $$ BEGIN CREATE TYPE mood AS ENUM ('ok'); EXCEPTION WHEN duplicate_object THEN NULL; END $$",
            "DO LANGUAGE plpgsql $body$ BEGIN PERFORM 1; END $body$",
            "do $$ begin perform f(); end $$",
            "DO 'BEGIN NULL; END'",
            "-- set_config\nDO /* search_path */ $$ BEGIN NULL; END $$",
            "DO $$ BEGIN UPDATE jobs SET executed_at = now(); END $$",
            "DO $$ BEGIN PERFORM f(executed_at, reset_count, my_set_config) FROM jobs; END $$",
            "DO $$ BEGIN -- EXECUTE 'x'\n NULL; END $$",
            "DO $$ BEGIN /* set_config and search_path */ NULL; END $$",
            "DO $$ BEGIN PERFORM current_setting('search_path'); END $$",
            "DO $$ BEGIN PERFORM current_setting('lock_timeout'); END $$",
            "DO $$ BEGIN /* lock_timeout */ NULL; END $$",
            "DO $$ BEGIN SET statement_timeout = '5s'; END $$",
            "DO $$ BEGIN GRANT EXECUTE ON FUNCTION f() TO app; END $$",
            "DO $$ BEGIN REVOKE EXECUTE ON FUNCTION f() FROM PUBLIC; END $$",
            "DO $$ BEGIN GRANT SELECT ON t TO app; REVOKE ALL ON t FROM PUBLIC; END $$",
            "DO 'BEGIN GRANT EXECUTE ON FUNCTION f() TO app; END'",
        ];
        for text in inert {
            assert_eq!(unparsed_effect(Some(text)), UnparsedEffect::Neutral, "{text}");
        }
        assert_eq!(unparsed_effect(None), UnparsedEffect::SearchPathMayChange);
    }

    #[test]
    fn a_step_reads_the_text_of_a_statement_the_parser_did_not_read_only() {
        let statement = sqlparser::parser::Parser::parse_sql(&sqlparser::dialect::PostgreSqlDialect {}, "SELECT 1")
            .unwrap()
            .remove(0);
        let effect = |view: StatementView<'_>, text: Option<&str>, postgres: bool| match Step::of(&view, text, postgres)
        {
            Step::Unparsed(effect) => effect,
            Step::Parsed(_) => panic!("{view:?} is parsed"),
        };
        let set = Some("SET search_path = archive");
        assert_eq!(
            effect(StatementView::Unknown, set, true),
            UnparsedEffect::SearchPathMayChange
        );
        assert_eq!(
            effect(StatementView::Unknown, Some("DROP TABLE t"), true),
            UnparsedEffect::Neutral
        );
        assert_eq!(
            effect(StatementView::Unknown, None, true),
            UnparsedEffect::SearchPathMayChange
        );
        assert_eq!(effect(StatementView::Unknown, set, false), UnparsedEffect::Neutral);
        assert_eq!(effect(StatementView::Unknown, None, false), UnparsedEffect::Neutral);
        assert_eq!(
            effect(StatementView::Unknown, Some("INSERT INTO t SELECT"), false),
            UnparsedEffect::MayPopulateRows
        );
        assert_eq!(
            effect(StatementView::Unknown, Some("DROP TABLE t"), false),
            UnparsedEffect::Neutral
        );
        let do_block = StatementView::Maintenance(MaintenanceKind::Do);
        assert_eq!(
            effect(do_block, Some("DO $$ BEGIN EXECUTE 'x'; END $$"), true),
            UnparsedEffect::SearchPathMayChange
        );
        assert_eq!(
            effect(do_block, Some("DO $$ BEGIN NULL; END $$"), true),
            UnparsedEffect::Neutral
        );
        assert_eq!(effect(do_block, None, true), UnparsedEffect::SearchPathMayChange);
        assert_eq!(
            effect(do_block, Some("DO $$ BEGIN EXECUTE 'x'; END $$"), false),
            UnparsedEffect::Neutral
        );
        let maintenance = StatementView::Maintenance(MaintenanceKind::Reindex);
        assert_eq!(effect(maintenance, set, true), UnparsedEffect::Neutral);
        let drop_index = StatementView::Maintenance(MaintenanceKind::DropIndexConcurrently);
        assert_eq!(
            effect(drop_index, Some("DROP INDEX CONCURRENTLY a, public.b"), true),
            UnparsedEffect::DropsIndexes {
                names: vec![
                    ObjectKey::from_text("A").unwrap(),
                    ObjectKey::from_text("PUBLIC.B").unwrap()
                ]
            }
        );
        assert_eq!(
            effect(drop_index, Some("DROP INDEX CONCURRENTLY a"), false),
            UnparsedEffect::Neutral
        );
        assert_eq!(effect(drop_index, None, true), UnparsedEffect::Neutral);
        assert!(matches!(
            Step::of(&StatementView::Parsed(&statement), set, true),
            Step::Parsed(_)
        ));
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
    fn an_unread_alter_or_drop_of_a_function_may_change_every_name_it_mentions() {
        let cases = [
            (
                "ALTER ROUTINE make_ref(int) IMMUTABLE",
                vec!["make_ref", "int", "immutable"],
            ),
            ("DROP ROUTINE IF EXISTS billing.make_ref", vec!["billing", "make_ref"]),
            (
                "alter function \"Make_Ref\" rename to other",
                vec!["Make_Ref", "rename", "to", "other"],
            ),
        ];
        for (text, names) in cases {
            assert_eq!(
                unparsed_effect(Some(text)),
                UnparsedEffect::ChangesFunctions {
                    names: names.into_iter().map(str::to_string).collect()
                },
                "{text}"
            );
        }
    }

    #[test]
    fn create_domain_is_read_for_the_domain_it_creates() {
        let cases = [
            ("CREATE DOMAIN positive AS int NOT NULL", "positive"),
            ("create domain billing.Amount as numeric not null;", "billing.amount"),
        ];
        for (text, name) in cases {
            assert_eq!(
                unparsed_effect(Some(text)),
                UnparsedEffect::CreatesDomain {
                    name: ObjectKey::from_text(name).unwrap()
                },
                "{text}"
            );
        }
    }

    #[test]
    fn alter_domain_is_read_for_the_change_it_makes() {
        let name = |text: &str| ObjectKey::from_text(text).unwrap();
        let cases = [
            (
                "ALTER DOMAIN positive ADD CONSTRAINT c CHECK (VALUE > 0)",
                "positive",
                DomainChange::Constrain,
            ),
            (
                "alter domain billing.Amount set not null;",
                "billing.amount",
                DomainChange::Constrain,
            ),
            (
                "ALTER DOMAIN old RENAME TO new",
                "old",
                DomainChange::Rename("new".to_string()),
            ),
            (
                "ALTER DOMAIN public.old SET SCHEMA Archive",
                "public.old",
                DomainChange::SetSchema("archive".to_string()),
            ),
        ];
        for (text, domain, change) in cases {
            assert_eq!(
                unparsed_effect(Some(text)),
                UnparsedEffect::AltersDomain {
                    name: name(domain),
                    change
                },
                "{text}"
            );
        }
        for text in [
            "ALTER DOMAIN positive VALIDATE CONSTRAINT c",
            "ALTER DOMAIN positive DROP NOT NULL",
            "ALTER DOMAIN positive DROP CONSTRAINT c",
            "ALTER DOMAIN positive SET DEFAULT 1",
            "ALTER DOMAIN positive OWNER TO app",
            "ALTER DOMAIN positive RENAME CONSTRAINT a TO b",
        ] {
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
    fn drop_index_if_exists_is_read_for_the_indexes_it_drops() {
        let key = |text: &str| ObjectKey::from_text(text).unwrap();
        let cases: [(&str, &[&str]); 4] = [
            ("DROP INDEX CONCURRENTLY IF EXISTS audit_id_idx", &["audit_id_idx"]),
            (
                "drop index concurrently if exists Public.Audit_Idx;",
                &["public.audit_idx"],
            ),
            (
                "DROP INDEX CONCURRENTLY IF EXISTS \"Tenant\".\"Idx\", other_idx CASCADE",
                &["\"Tenant\".\"Idx\"", "other_idx"],
            ),
            ("DROP /* c */ INDEX IF EXISTS i", &["i"]),
        ];
        for (text, names) in cases {
            assert_eq!(
                unparsed_effect(Some(text)),
                UnparsedEffect::DropsIndexIfExists {
                    names: names.iter().map(|name| key(name)).collect()
                },
                "{text}"
            );
        }
    }

    #[test]
    fn drop_index_without_if_exists_is_neutral() {
        for text in ["DROP INDEX audit_id_idx", "DROP TABLE IF EXISTS audit"] {
            assert_eq!(unparsed_effect(Some(text)), UnparsedEffect::Neutral, "{text}");
        }
    }

    #[test]
    fn drop_index_concurrently_that_names_no_index_if_exists_drops_the_indexes_it_names() {
        let key = |text: &str| ObjectKey::from_text(text).unwrap();
        for (text, names) in [
            ("DROP INDEX CONCURRENTLY audit_id_idx", vec!["audit_id_idx"]),
            ("DROP INDEX CONCURRENTLY IF EXISTS", vec![]),
        ] {
            assert_eq!(
                unparsed_effect(Some(text)),
                UnparsedEffect::DropsIndexes {
                    names: names.iter().map(|name| key(name)).collect()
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
            "CREATE SUBSCRIPTION s CONNECTION 'x' PUBLICATION p WITH (create_slot = false)",
            "CREATE SUBSCRIPTION s CONNECTION 'x' PUBLICATION p WITH (connect = false)",
            "create subscription s connection 'x' publication p with (connect = 'off')",
            "CREATE SUBSCRIPTION s CONNECTION 'x' PUBLICATION p WITH (copy_data = true, create_slot = 0)",
            "CREATE SUBSCRIPTION s CONNECTION 'x' PUBLICATION p WITH (slot_name = 's', connect = FALSE, enabled = false)",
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

    /// The shape, mode, `CONCURRENTLY` flag and target of each lock of
    /// the statement `text`.
    fn text_locks(text: &str) -> Vec<(Shape, LockMode, bool, String)> {
        locks_from_text(text)
            .into_iter()
            .map(|lock| (lock.shape, lock.mode, lock.concurrently, lock.target.name()))
            .collect()
    }

    #[test]
    fn vacuum_full_locks_each_table_it_names() {
        let access_exclusive = |table: &str| (Shape::VacuumFull, LockMode::AccessExclusive, false, table.to_string());
        let cases = [
            ("VACUUM FULL orders", vec![access_exclusive("orders")]),
            (
                "vacuum full verbose analyze public.orders",
                vec![access_exclusive("public.orders")],
            ),
            ("VACUUM (FULL) orders", vec![access_exclusive("orders")]),
            ("VACUUM (FULL true, VERBOSE) orders", vec![access_exclusive("orders")]),
            (
                "VACUUM (ANALYZE, FULL) orders (id, status), invoices",
                vec![access_exclusive("orders"), access_exclusive("invoices")],
            ),
            ("VACUUM FULL", vec![access_exclusive("every table of the database")]),
            ("VACUUM (FULL)", vec![access_exclusive("every table of the database")]),
        ];
        for (text, expected) in cases {
            assert_eq!(text_locks(text), expected, "{text}");
        }
    }

    #[test]
    fn vacuum_without_full_has_no_lock() {
        let cases = [
            "VACUUM",
            "VACUUM orders",
            "VACUUM (ANALYZE) orders",
            "VACUUM (FULL false) orders",
            "VACUUM (FULL off, VERBOSE) orders",
            "VACUUM (FULL 'off') orders",
            "VACUUM ANALYZE orders",
        ];
        for text in cases {
            assert!(text_locks(text).is_empty(), "{text}");
        }
    }

    #[test]
    fn reindex_locks_the_index_or_table_it_names() {
        let reindex = |mode, concurrently, target: &str| vec![(Shape::Reindex, mode, concurrently, target.to_string())];
        // `REINDEX TABLE` also locks the table itself: `SHARE`, or `SHARE UPDATE
        // EXCLUSIVE` with `CONCURRENTLY`, besides the indexes it rebuilds.
        let reindex_table = |concurrently: bool, target: &str| {
            let (index_mode, table_mode) = if concurrently {
                (LockMode::ShareUpdateExclusive, LockMode::ShareUpdateExclusive)
            } else {
                (LockMode::AccessExclusive, LockMode::Share)
            };
            vec![
                (Shape::Reindex, index_mode, concurrently, target.to_string()),
                (Shape::Other, table_mode, concurrently, target.to_string()),
            ]
        };
        let plain = LockMode::AccessExclusive;
        let concurrent = LockMode::ShareUpdateExclusive;
        let cases = [
            (
                "REINDEX INDEX orders_status_idx",
                reindex(plain, false, "orders_status_idx"),
            ),
            ("REINDEX TABLE orders", reindex_table(false, "orders")),
            (
                "REINDEX (VERBOSE) TABLE public.orders",
                reindex_table(false, "public.orders"),
            ),
            (
                "REINDEX INDEX CONCURRENTLY orders_status_idx",
                reindex(concurrent, true, "orders_status_idx"),
            ),
            ("REINDEX TABLE CONCURRENTLY orders", reindex_table(true, "orders")),
            ("REINDEX (CONCURRENTLY) TABLE orders", reindex_table(true, "orders")),
            (
                "REINDEX (CONCURRENTLY false) TABLE orders",
                reindex_table(false, "orders"),
            ),
            (
                "REINDEX (CONCURRENTLY 'false') TABLE orders",
                reindex_table(false, "orders"),
            ),
            ("REINDEX SCHEMA public", reindex(plain, false, "schema public")),
            ("REINDEX DATABASE reports", reindex(plain, false, "database reports")),
            ("REINDEX SYSTEM", reindex(plain, false, "the current system")),
            (
                "REINDEX SCHEMA CONCURRENTLY public",
                reindex(concurrent, true, "schema public"),
            ),
        ];
        for (text, expected) in cases {
            assert_eq!(text_locks(text), expected, "{text}");
        }
    }

    #[test]
    fn reindex_without_a_readable_target_has_no_lock() {
        for text in [
            "REINDEX",
            "REINDEX INDEX",
            "REINDEX TABLE",
            "REINDEX (VERBOSE)",
            "REINDEX LIBRARY x",
        ] {
            assert!(text_locks(text).is_empty(), "{text}");
        }
    }

    #[test]
    fn cluster_locks_its_table_or_every_clustered_table() {
        let cluster = |target: &str| vec![(Shape::Cluster, LockMode::AccessExclusive, false, target.to_string())];
        let cases = [
            ("CLUSTER orders", cluster("orders")),
            ("CLUSTER orders USING orders_pkey", cluster("orders")),
            ("CLUSTER VERBOSE orders", cluster("orders")),
            (
                "CLUSTER (VERBOSE) public.orders USING orders_pkey",
                cluster("public.orders"),
            ),
            ("CLUSTER orders_pkey ON orders", cluster("orders")),
            ("CLUSTER", cluster("every table clustered before")),
            ("CLUSTER VERBOSE", cluster("every table clustered before")),
        ];
        for (text, expected) in cases {
            assert_eq!(text_locks(text), expected, "{text}");
        }
        assert!(text_locks("CLUSTER orders_pkey ON").is_empty());
    }

    #[test]
    fn drop_index_concurrently_takes_the_weaker_lock() {
        let drop = |mode, concurrently, index: &str| (Shape::DropIndex, mode, concurrently, index.to_string());
        assert_eq!(
            text_locks("DROP INDEX CONCURRENTLY IF EXISTS orders_status_idx, public.orders_total_idx"),
            [
                drop(LockMode::ShareUpdateExclusive, true, "orders_status_idx"),
                drop(LockMode::ShareUpdateExclusive, true, "public.orders_total_idx"),
            ]
        );
        assert_eq!(
            text_locks("DROP INDEX orders_status_idx"),
            [drop(LockMode::AccessExclusive, false, "orders_status_idx")]
        );
    }

    #[test]
    fn set_tablespace_rewrites_the_table() {
        let moved = |target: &str| {
            vec![(
                Shape::TableRewrite,
                LockMode::AccessExclusive,
                false,
                target.to_string(),
            )]
        };
        let cases = [
            ("ALTER TABLE orders SET TABLESPACE fast", moved("orders")),
            (
                "alter table if exists only public.orders set tablespace fast",
                moved("public.orders"),
            ),
            (
                "ALTER TABLE ALL IN TABLESPACE slow SET TABLESPACE fast",
                moved("every table of the tablespace"),
            ),
        ];
        for (text, expected) in cases {
            assert_eq!(text_locks(text), expected, "{text}");
        }
        for text in [
            "ALTER TABLE orders ADD COLUMN c int",
            "ALTER TABLE orders ADD PRIMARY KEY (id) USING INDEX TABLESPACE fast",
        ] {
            assert!(text_locks(text).is_empty(), "{text}");
        }
    }

    #[test]
    fn text_that_is_not_one_of_these_statements_has_no_lock() {
        for text in [
            "SELECT 1",
            "",
            "DO $$ BEGIN PERFORM 1; END $$",
            "CREATE INDEX i ON t (c)",
            "VACUUM_x t",
        ] {
            assert!(text_locks(text).is_empty(), "{text}");
        }
    }

    #[test]
    fn a_parsed_statement_is_classified_from_its_tree_and_vacuum_from_its_text() {
        use sqlparser::dialect::PostgreSqlDialect;
        use sqlparser::parser::Parser;

        let parse = |sql: &str| Parser::parse_sql(&PostgreSqlDialect {}, sql).unwrap().remove(0);
        let drop = parse("DROP TABLE orders");
        let vacuum = parse("VACUUM FULL orders");
        assert_eq!(
            statement_locks(
                &StatementView::Parsed(&drop),
                Some("DROP TABLE orders"),
                &MigrationSettings::new()
            )
            .len(),
            1
        );
        assert_eq!(
            statement_locks(
                &StatementView::Parsed(&vacuum),
                Some("VACUUM FULL orders"),
                &MigrationSettings::new()
            )[0]
            .shape,
            Shape::VacuumFull
        );
        assert!(statement_locks(&StatementView::Parsed(&vacuum), None, &MigrationSettings::new()).is_empty());
        assert_eq!(
            statement_locks(
                &StatementView::Maintenance(MaintenanceKind::Reindex),
                Some("REINDEX TABLE orders"),
                &MigrationSettings::new()
            )[0]
            .shape,
            Shape::Reindex
        );
        assert!(statement_locks(&StatementView::Unknown, None, &MigrationSettings::new()).is_empty());
    }
}
