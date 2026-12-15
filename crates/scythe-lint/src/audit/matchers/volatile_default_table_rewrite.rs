//! Matcher `"volatile_default_table_rewrite"` — SC-MIG25
//! volatile-default-table-rewrite and SC-MIG39 default-of-unknown-volatility.
//!
//! Walks `ALTER TABLE ... ADD COLUMN ...`. `matcher_args` holds:
//!
//! - `mode` (string, required): `"volatile"` or `"unknown_volatility"`, which
//!   decides what the matcher reports;
//! - `functions` (array of strings, case-insensitive, optional): the functions
//!   known to be `VOLATILE`; the built-in list ([`VOLATILE_FUNCTIONS`]) when
//!   absent;
//! - `non_volatile_functions` (array of strings, case-insensitive, optional,
//!   read in the `"unknown_volatility"` mode): the functions known to be
//!   `STABLE` or `IMMUTABLE`; the built-in list ([`NON_VOLATILE_FUNCTIONS`])
//!   when absent.
//!
//! The two modes share one source for both lists, so a function cannot be
//! volatile to one rule and unknown to the other. `[audit.migration]
//! stable_functions` adds the user's functions to the non-volatile ones, by
//! name whatever the schema, and takes them out of the volatile ones.
//! `[audit.migration] pg_version` below 11 makes every `DEFAULT` rewrite the
//! table (reported by the `"volatile"` mode, so the `"unknown_volatility"` mode
//! has nothing left to say).
//!
//! Mode `"volatile"` emits one hit per column that makes PostgreSQL rewrite the
//! table, with bindings `table`, `column` and `reason`:
//!
//! - a `DEFAULT` that calls a listed volatile function (`clock_timestamp()`,
//!   `random()`, `gen_random_uuid()`, `nextval(...)`), also inside a cast or an
//!   operator (`DEFAULT md5(random()::text)`);
//! - a stored generated column (`GENERATED ALWAYS AS (...) STORED`);
//! - an identity column (`GENERATED ... AS IDENTITY`);
//! - a `serial`, `smallserial` or `bigserial` column, whose default is
//!   `nextval(...)`;
//! - a column of a domain the file created with a `CHECK` or `NOT NULL`
//!   constraint (`CREATE DOMAIN ... CHECK (...)`), whose constraints PostgreSQL
//!   checks against every existing row. A domain the file made constrained
//!   (`ALTER DOMAIN ... ADD CONSTRAINT`, `SET NOT NULL`, or a domain created
//!   over a constrained one) counts. A domain the file did not create is not
//!   known and is not reported.
//!
//! Mode `"unknown_volatility"` emits one hit per column whose `DEFAULT` calls a
//! function that is neither listed as volatile nor as non-volatile, with
//! bindings `table`, `column` and `function`. PostgreSQL treats a function
//! created without `IMMUTABLE` or `STABLE` as `VOLATILE`, so such a default
//! rewrites the table, but only the function's declaration says so. A function
//! the file created earlier and declared `IMMUTABLE` or `STABLE` is known to be
//! non-volatile; under `scythe lint` there is no file context, so it is not
//! known. A default that also calls a listed volatile function is left to the
//! `"volatile"` mode.
//!
//! A constant default, a column without one, and a default that calls only
//! non-volatile functions (`now()`, `current_timestamp`, `lower(...)`) is
//! evaluated once and stored in the catalog from PostgreSQL 11 on: no rewrite.
//! A virtual generated column (PostgreSQL 18) never rewrites. A column added to
//! a table created earlier in the same file that holds no rows is exempt.
//!
//! Migration-safety motivation: the PostgreSQL documentation for `ALTER TABLE`
//! states that adding a column with a volatile `DEFAULT`, a stored generated
//! column or an identity column rewrites the entire table and its indexes
//! under an `ACCESS EXCLUSIVE` lock.

use sqlparser::ast::{
    AlterTableOperation, ColumnDef, ColumnOption, DataType, Expr, GeneratedAs, GeneratedExpressionMode, Statement,
    Value,
};

use super::function_calls::{Call, first_call_in, function_list};
use crate::audit::migration_settings::{MigrationSettings, PgVersion};
use crate::audit::registry::MatcherHit;
use crate::types::LintContext;

/// The built-in functions known to be `VOLATILE`: the default of `matcher_args.functions`.
pub const VOLATILE_FUNCTIONS: [&str; 17] = [
    "clock_timestamp",
    "timeofday",
    "random",
    "random_normal",
    "nextval",
    "currval",
    "lastval",
    "setval",
    "gen_random_uuid",
    "uuidv4",
    "uuidv7",
    "uuid_generate_v1",
    "uuid_generate_v1mc",
    "uuid_generate_v4",
    "gen_random_bytes",
    "gen_salt",
    "pg_sleep",
];

/// The built-in functions known to be `STABLE` or `IMMUTABLE`: the default of
/// `matcher_args.non_volatile_functions`, which `[audit.migration] stable_functions` extends.
pub const NON_VOLATILE_FUNCTIONS: [&str; 24] = [
    "now",
    "current_timestamp",
    "current_date",
    "current_time",
    "localtime",
    "localtimestamp",
    "statement_timestamp",
    "transaction_timestamp",
    "current_user",
    "session_user",
    "user",
    "current_catalog",
    "lower",
    "upper",
    "md5",
    "coalesce",
    "nullif",
    "to_char",
    "to_json",
    "to_jsonb",
    "json_build_object",
    "json_build_array",
    "jsonb_build_object",
    "jsonb_build_array",
];

/// The types whose columns get a `nextval(...)` default.
pub(crate) const SERIAL_TYPES: [&str; 6] = ["serial", "serial2", "serial4", "serial8", "smallserial", "bigserial"];

/// The values of `matcher_args.mode`.
pub const MODES: &[&str] = &[VOLATILE_MODE, UNKNOWN_VOLATILITY_MODE];

const VOLATILE_MODE: &str = "volatile";
const UNKNOWN_VOLATILITY_MODE: &str = "unknown_volatility";

/// What the matcher reports.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    /// A column that rewrites the table for a reason the statement states.
    Volatile,
    /// A default whose function has no declared volatility the audit knows.
    UnknownVolatility,
}

impl Mode {
    fn from_args(args: &toml::Table) -> Option<Self> {
        match args.get("mode")?.as_str()? {
            VOLATILE_MODE => Some(Self::Volatile),
            UNKNOWN_VOLATILITY_MODE => Some(Self::UnknownVolatility),
            _ => None,
        }
    }
}

/// `matcher_args.<key>` as lowercased names, or `defaults` when the rule does
/// not set the key.
fn list_or_default(args: &toml::Table, key: &str, defaults: &[&str]) -> Vec<String> {
    if args.contains_key(key) {
        function_list(args, key)
    } else {
        defaults.iter().map(|name| (*name).to_string()).collect()
    }
}

/// What the matcher knows about the volatility of functions and about the
/// server, lowercased.
struct Volatility {
    volatile: Vec<String>,
    non_volatile: Vec<String>,
    /// The functions `[audit.migration] stable_functions` declares.
    declared_stable: Vec<String>,
    pg_version: PgVersion,
}

impl Volatility {
    fn new(args: &toml::Table, settings: &MigrationSettings) -> Self {
        Self {
            volatile: list_or_default(args, "functions", &VOLATILE_FUNCTIONS),
            non_volatile: list_or_default(args, "non_volatile_functions", &NON_VOLATILE_FUNCTIONS),
            declared_stable: settings.stable_function_names(),
            pg_version: settings.pg_version,
        }
    }

    /// The lists the rules use when `matcher_args` names none, with
    /// `settings`' `stable_functions`.
    fn builtin(settings: &MigrationSettings) -> Self {
        Self::new(&toml::Table::new(), settings)
    }

    fn is_declared_stable(&self, call: &Call) -> bool {
        self.declared_stable.contains(&call.name)
    }

    fn is_volatile(&self, call: &Call) -> bool {
        self.volatile.contains(&call.name) && !self.is_declared_stable(call)
    }

    /// Whether PostgreSQL writes every `DEFAULT` into the existing rows (before
    /// version 11), whatever the expression.
    fn rewrites_any_default(&self) -> bool {
        !self.pg_version.at_least(PgVersion::FAST_COLUMN_DEFAULT)
    }
}

/// Whether the name of `call` can mean a built-in function: it is unqualified
/// or qualified with `pg_catalog`. A call qualified with another schema is a
/// function of that schema, which the lists of built-ins say nothing about.
fn names_builtin(call: &Call) -> bool {
    match call.written.0.as_slice() {
        [_] => true,
        [schema, _] => schema
            .as_ident()
            .is_some_and(|schema| schema.value.eq_ignore_ascii_case("pg_catalog")),
        _ => false,
    }
}

pub fn match_volatile_default_table_rewrite(ctx: &LintContext<'_>, args: &toml::Table) -> Vec<MatcherHit> {
    let Statement::AlterTable(alter) = ctx.stmt else {
        return Vec::new();
    };
    let Some(mode) = Mode::from_args(args) else {
        return Vec::new();
    };
    let functions = Volatility::new(args, ctx.file.migration_settings());
    let silent_for_every_default = functions.volatile.is_empty() && !functions.rewrites_any_default();
    if silent_for_every_default || ctx.file.empty_table_created_earlier(&alter.name) {
        return Vec::new();
    }
    let table = alter.name.to_string();
    alter
        .operations
        .iter()
        .filter_map(|operation| match operation {
            AlterTableOperation::AddColumn { column_def, .. } => Some(column_def),
            _ => None,
        })
        .filter_map(|column| finding(ctx, mode, &functions, column).map(|finding| (column, finding)))
        .map(|(column, (key, value))| {
            let mut hit = MatcherHit::with_binding("table", table.clone());
            hit.bindings.insert("column".to_string(), column.name.value.clone());
            hit.bindings.insert(key.to_string(), value);
            hit
        })
        .collect()
}

/// The binding (`reason` or `function`) that says why `column` is reported in
/// `mode`, or `None` when it is not.
fn finding(
    ctx: &LintContext<'_>,
    mode: Mode,
    functions: &Volatility,
    column: &ColumnDef,
) -> Option<(&'static str, String)> {
    match mode {
        Mode::Volatile => rewrite_reason(ctx, column, functions).map(|reason| ("reason", reason)),
        Mode::UnknownVolatility => unknown_volatility_call(ctx, column, functions).map(|name| ("function", name)),
    }
}

/// Why adding `column` rewrites the table, or `None` when it does not.
fn rewrite_reason(ctx: &LintContext<'_>, column: &ColumnDef, functions: &Volatility) -> Option<String> {
    column_rewrite_reason(column, functions).or_else(|| {
        constrained_domain(ctx, &column.data_type).map(|domain| {
            format!("is of the domain `{domain}`, whose constraints PostgreSQL checks against every existing row")
        })
    })
}

/// Why the definition of `column` alone rewrites the table, whatever the
/// file created before it.
fn column_rewrite_reason(column: &ColumnDef, functions: &Volatility) -> Option<String> {
    if functions.rewrites_any_default() && default_of(column).is_some_and(|expr| !is_null(expr)) {
        return Some(format!(
            "has a DEFAULT, which PostgreSQL before {} writes into every existing row",
            PgVersion::FAST_COLUMN_DEFAULT
        ));
    }
    if let Some(call) = default_of(column).and_then(|expr| first_call_in(expr, |call| functions.is_volatile(call))) {
        return Some(format!(
            "has a DEFAULT that calls the volatile function `{}()`",
            call.name
        ));
    }
    if column.options.iter().any(|option| is_stored_generated(&option.option)) {
        return Some("is a stored generated column".to_string());
    }
    if column.options.iter().any(|option| is_identity(&option.option)) {
        return Some("is an identity column".to_string());
    }
    let data_type = column.data_type.to_string().to_ascii_lowercase();
    if SERIAL_TYPES.contains(&data_type.as_str()) {
        return Some(format!("is a `{data_type}` column, whose DEFAULT is nextval(...)"));
    }
    None
}

/// The name of the domain `data_type` is, when the file created it with
/// constraints.
fn constrained_domain(ctx: &LintContext<'_>, data_type: &DataType) -> Option<String> {
    match data_type {
        DataType::Custom(name, _) if ctx.file.constrained_domain_created_earlier(name) => Some(name.to_string()),
        _ => None,
    }
}

/// The first function the `DEFAULT` of `column` calls whose volatility is
/// unknown, lowercased; `None` when the default calls no such function or
/// calls a listed volatile one.
fn unknown_volatility_call(ctx: &LintContext<'_>, column: &ColumnDef, functions: &Volatility) -> Option<String> {
    if functions.rewrites_any_default() {
        return None;
    }
    let default = default_of(column)?;
    if first_call_in(default, |call| functions.is_volatile(call)).is_some() {
        return None;
    }
    first_call_in(default, |call| !is_known_non_volatile(ctx, functions, call)).map(|call| call.name)
}

impl Volatility {
    /// Whether the lists name `call` as `STABLE` or `IMMUTABLE`: a built-in or
    /// a function `[audit.migration] stable_functions` declares.
    fn is_listed_non_volatile(&self, call: &Call) -> bool {
        (names_builtin(call) && self.non_volatile.contains(&call.name)) || self.is_declared_stable(call)
    }
}

/// What the functions a column `DEFAULT` calls say about its volatility.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DefaultVolatility {
    /// It calls a function listed as volatile.
    Volatile,
    /// It calls a function neither list names, so only the function's
    /// declaration says.
    Unknown,
    /// It calls no function, or only ones listed as `STABLE` or `IMMUTABLE`
    /// (literal arithmetic and concatenation included).
    NonVolatile,
}

/// The volatility of the `DEFAULT` `expr` under the built-in function lists and
/// `settings`: the one answer SC-MIG25, SC-MIG39 and the lock report share. It
/// does not see functions the file created.
pub(crate) fn default_volatility(expr: &Expr, settings: &MigrationSettings) -> DefaultVolatility {
    let functions = Volatility::builtin(settings);
    if first_call_in(expr, |call| functions.is_volatile(call)).is_some() {
        DefaultVolatility::Volatile
    } else if first_call_in(expr, |call| !functions.is_listed_non_volatile(call)).is_some() {
        DefaultVolatility::Unknown
    } else {
        DefaultVolatility::NonVolatile
    }
}

fn is_known_non_volatile(ctx: &LintContext<'_>, functions: &Volatility, call: &Call) -> bool {
    functions.is_listed_non_volatile(call)
        || ctx
            .file
            .non_volatile_function_created_earlier(&call.written, call.args.as_ref())
}

/// Whether `expr` is the literal `NULL`, a default that adds no value to store.
pub(crate) fn is_null(expr: &Expr) -> bool {
    matches!(expr, Expr::Value(value) if value.value == Value::Null)
}

pub(crate) fn default_of(column: &ColumnDef) -> Option<&Expr> {
    column.options.iter().find_map(|option| match &option.option {
        ColumnOption::Default(expr) => Some(expr),
        _ => None,
    })
}

pub(crate) fn is_stored_generated(option: &ColumnOption) -> bool {
    matches!(
        option,
        ColumnOption::Generated {
            generated_as: GeneratedAs::ExpStored,
            ..
        } | ColumnOption::Generated {
            generation_expr_mode: Some(GeneratedExpressionMode::Stored),
            ..
        }
    )
}

pub(crate) fn is_identity(option: &ColumnOption) -> bool {
    matches!(
        option,
        ColumnOption::Generated {
            sequence_options: Some(_),
            ..
        }
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audit::file_context::MigrationTransaction;
    use crate::audit::matchers::test_support::{
        run_last_with_args, run_last_with_settings, run_last_with_unparsed_args,
    };
    use sqlparser::dialect::{GenericDialect, PostgreSqlDialect};
    use sqlparser::parser::Parser;

    const VOLATILE: [&str; 6] = [
        "clock_timestamp",
        "random",
        "gen_random_uuid",
        "nextval",
        "uuid_generate_v4",
        "timeofday",
    ];

    const NON_VOLATILE: [&str; 11] = [
        "now",
        "current_timestamp",
        "current_date",
        "current_time",
        "localtime",
        "localtimestamp",
        "statement_timestamp",
        "transaction_timestamp",
        "current_user",
        "lower",
        "coalesce",
    ];

    fn strings(names: &[&str]) -> toml::Value {
        toml::Value::Array(
            names
                .iter()
                .map(|name| toml::Value::String((*name).to_string()))
                .collect(),
        )
    }

    fn args(mode: &str, volatile: &[&str], non_volatile: &[&str]) -> toml::Table {
        let mut args = toml::Table::new();
        args.insert("mode".to_string(), toml::Value::String(mode.to_string()));
        args.insert("functions".to_string(), strings(volatile));
        args.insert("non_volatile_functions".to_string(), strings(non_volatile));
        args
    }

    fn run(sql: &str, args: &toml::Table) -> Vec<MatcherHit> {
        run_last_with_args(
            match_volatile_default_table_rewrite,
            sql,
            args,
            MigrationTransaction::Disabled,
        )
    }

    fn found_with(sql: &str, functions: &[&str]) -> Vec<(String, String, String)> {
        reasons(run(sql, &args(VOLATILE_MODE, functions, &[])))
    }

    /// The `(table, column, reason)` of each of `hits`.
    fn reasons(hits: Vec<MatcherHit>) -> Vec<(String, String, String)> {
        hits.into_iter()
            .map(|hit| {
                (
                    hit.bindings["table"].clone(),
                    hit.bindings["column"].clone(),
                    hit.bindings["reason"].clone(),
                )
            })
            .collect()
    }

    fn found(sql: &str) -> Vec<(String, String, String)> {
        found_with(sql, &VOLATILE)
    }

    fn rewrite(table: &str, column: &str, reason: &str) -> Vec<(String, String, String)> {
        vec![(table.to_string(), column.to_string(), reason.to_string())]
    }

    /// The `(table, column, function)` of each hit of the unknown-volatility
    /// mode with the volatile and non-volatile lists given.
    fn unknown_in(sql: &str, volatile: &[&str], non_volatile: &[&str]) -> Vec<(String, String, String)> {
        run(sql, &args(UNKNOWN_VOLATILITY_MODE, volatile, non_volatile))
            .into_iter()
            .map(|hit| {
                assert!(!hit.bindings.contains_key("reason"), "{:?}", hit.bindings);
                (
                    hit.bindings["table"].clone(),
                    hit.bindings["column"].clone(),
                    hit.bindings["function"].clone(),
                )
            })
            .collect()
    }

    fn unknown(sql: &str) -> Vec<(String, String, String)> {
        unknown_in(sql, &VOLATILE, &NON_VOLATILE)
    }

    fn unknown_call(table: &str, column: &str, function: &str) -> Vec<(String, String, String)> {
        vec![(table.to_string(), column.to_string(), function.to_string())]
    }

    #[test]
    fn fires_on_a_default_that_calls_a_volatile_function() {
        let cases = [
            (
                "ALTER TABLE events ADD COLUMN created_at timestamptz DEFAULT clock_timestamp()",
                "created_at",
                "clock_timestamp",
            ),
            (
                "ALTER TABLE events ADD COLUMN token double precision DEFAULT random()",
                "token",
                "random",
            ),
            (
                "ALTER TABLE events ADD COLUMN external_id uuid DEFAULT gen_random_uuid()",
                "external_id",
                "gen_random_uuid",
            ),
            (
                "ALTER TABLE events ADD COLUMN seq bigint DEFAULT nextval('events_seq')",
                "seq",
                "nextval",
            ),
            (
                "ALTER TABLE events ADD COLUMN external_id uuid NOT NULL DEFAULT public.uuid_generate_v4()",
                "external_id",
                "uuid_generate_v4",
            ),
            (
                "ALTER TABLE events ADD COLUMN external_id uuid DEFAULT GEN_RANDOM_UUID()",
                "external_id",
                "gen_random_uuid",
            ),
        ];
        for (sql, column, function) in cases {
            assert_eq!(
                found(sql),
                rewrite(
                    "events",
                    column,
                    &format!("has a DEFAULT that calls the volatile function `{function}()`")
                ),
                "{sql}"
            );
        }
    }

    #[test]
    fn fires_when_the_volatile_call_is_nested_in_the_default() {
        for sql in [
            "ALTER TABLE events ADD COLUMN token text DEFAULT md5(random()::text)",
            "ALTER TABLE events ADD COLUMN due timestamptz DEFAULT now() + random() * interval '1 day'",
            "ALTER TABLE events ADD COLUMN token text DEFAULT (lower(md5(random()::text)))",
        ] {
            assert_eq!(found(sql).len(), 1, "{sql}");
        }
    }

    #[test]
    fn fires_on_a_stored_generated_column() {
        assert_eq!(
            found("ALTER TABLE events ADD COLUMN total bigint GENERATED ALWAYS AS (price * quantity) STORED"),
            rewrite("events", "total", "is a stored generated column")
        );
    }

    #[test]
    fn fires_on_an_identity_column() {
        for sql in [
            "ALTER TABLE events ADD COLUMN id bigint GENERATED ALWAYS AS IDENTITY",
            "ALTER TABLE events ADD COLUMN id bigint GENERATED BY DEFAULT AS IDENTITY",
        ] {
            assert_eq!(found(sql), rewrite("events", "id", "is an identity column"), "{sql}");
        }
    }

    #[test]
    fn fires_on_a_column_of_a_domain_the_file_created_with_constraints() {
        let cases = [
            "CREATE DOMAIN positive AS int CHECK (VALUE > 0);",
            "CREATE DOMAIN positive AS int CONSTRAINT p CHECK (VALUE > 0);",
            "CREATE DOMAIN positive AS int NOT NULL DEFAULT 1;",
            "CREATE DOMAIN positive AS int NOT NULL;",
        ];
        for create in cases {
            let snippets = [create, "ALTER TABLE events ADD COLUMN amount positive"];
            let hits = reasons(run_last_with_unparsed_args(
                match_volatile_default_table_rewrite,
                &snippets,
                &[],
                &args(VOLATILE_MODE, &VOLATILE, &[]),
                MigrationTransaction::Disabled,
            ));
            assert_eq!(
                hits,
                rewrite(
                    "events",
                    "amount",
                    "is of the domain `positive`, whose constraints PostgreSQL checks against every existing row"
                ),
                "{create}"
            );
        }
    }

    /// The `(table, column)` of each hit of the volatile mode for the file made
    /// of `setup` followed by `alter`, where the parser reads only what it can.
    fn domain_hits(setup: &[&str], alter: &str) -> Vec<(String, String)> {
        let snippets: Vec<&str> = setup.iter().copied().chain([alter]).collect();
        run_last_with_unparsed_args(
            match_volatile_default_table_rewrite,
            &snippets,
            &[],
            &args(VOLATILE_MODE, &VOLATILE, &[]),
            MigrationTransaction::Disabled,
        )
        .into_iter()
        .map(|hit| (hit.bindings["table"].clone(), hit.bindings["column"].clone()))
        .collect()
    }

    #[test]
    fn fires_on_a_column_of_a_domain_that_became_constrained() {
        let add = "ALTER TABLE events ADD COLUMN amount positive";
        let cases: [&[&str]; 5] = [
            &[
                "CREATE DOMAIN positive AS int;",
                "ALTER DOMAIN positive ADD CONSTRAINT positive_check CHECK (VALUE > 0);",
            ],
            &["CREATE DOMAIN positive AS int;", "ALTER DOMAIN positive SET NOT NULL;"],
            &[
                "CREATE DOMAIN old AS int CHECK (VALUE > 0);",
                "ALTER DOMAIN old RENAME TO positive;",
            ],
            &[
                "CREATE DOMAIN archive.positive AS int CHECK (VALUE > 0);",
                "ALTER DOMAIN archive.positive SET SCHEMA public;",
            ],
            &[
                "CREATE DOMAIN positive AS int CHECK (VALUE > 0);",
                "ALTER DOMAIN positive DROP DEFAULT;",
                "ALTER DOMAIN positive OWNER TO app;",
            ],
        ];
        for setup in cases {
            assert_eq!(
                domain_hits(setup, add),
                [("events".to_string(), "amount".to_string())],
                "{setup:?}"
            );
        }
    }

    #[test]
    fn fires_on_a_column_of_a_domain_created_over_a_constrained_domain() {
        let setup = [
            "CREATE DOMAIN positive AS int CHECK (VALUE > 0);",
            "CREATE DOMAIN small_positive AS positive;",
        ];
        assert_eq!(
            domain_hits(&setup, "ALTER TABLE events ADD COLUMN n small_positive"),
            [("events".to_string(), "n".to_string())]
        );
    }

    #[test]
    fn silent_for_a_domain_that_was_renamed_moved_or_built_on_an_unconstrained_domain() {
        let cases: [(&[&str], &str); 4] = [
            (
                &[
                    "CREATE DOMAIN old AS int CHECK (VALUE > 0);",
                    "ALTER DOMAIN old RENAME TO positive;",
                ],
                "ALTER TABLE events ADD COLUMN amount old",
            ),
            (
                &[
                    "CREATE DOMAIN positive AS int CHECK (VALUE > 0);",
                    "ALTER DOMAIN positive SET SCHEMA archive;",
                ],
                "ALTER TABLE events ADD COLUMN amount positive",
            ),
            (
                &["CREATE DOMAIN plain AS int;", "CREATE DOMAIN narrow AS plain;"],
                "ALTER TABLE events ADD COLUMN amount narrow",
            ),
            (
                &[
                    "CREATE DOMAIN positive AS int;",
                    "ALTER DOMAIN positive ADD CONSTRAINT positive_check CHECK (VALUE > 0);",
                    "DROP DOMAIN positive;",
                ],
                "ALTER TABLE events ADD COLUMN amount positive",
            ),
        ];
        for (setup, add) in cases {
            assert_eq!(domain_hits(setup, add), Vec::new(), "{setup:?}");
        }
    }

    #[test]
    fn silent_for_a_domain_without_constraints_or_unknown_to_the_file() {
        let cases = [
            "CREATE DOMAIN positive AS int;\nALTER TABLE events ADD COLUMN amount positive",
            "CREATE DOMAIN positive AS int DEFAULT 1;\nALTER TABLE events ADD COLUMN amount positive",
            "CREATE DOMAIN positive AS int CHECK (VALUE > 0);\nDROP DOMAIN positive;\nALTER TABLE events ADD COLUMN amount positive",
            "CREATE DOMAIN other AS int CHECK (VALUE > 0);\nALTER TABLE events ADD COLUMN amount positive",
            "ALTER TABLE events ADD COLUMN amount positive",
            "CREATE DOMAIN positive AS int CHECK (VALUE > 0);\nCREATE TABLE events (id int);\nALTER TABLE events ADD COLUMN amount positive",
        ];
        for sql in cases {
            assert_eq!(found(sql), Vec::new(), "{sql}");
        }
    }

    #[test]
    fn fires_on_a_serial_column() {
        for serial in ["serial", "bigserial", "smallserial"] {
            assert_eq!(
                found(&format!("ALTER TABLE events ADD COLUMN id {serial}")),
                rewrite(
                    "events",
                    "id",
                    &format!("is a `{serial}` column, whose DEFAULT is nextval(...)")
                ),
                "{serial}"
            );
        }
    }

    #[test]
    fn fires_for_each_rewriting_column_of_one_statement() {
        let sql = "ALTER TABLE events ADD COLUMN external_id uuid DEFAULT gen_random_uuid(), ADD COLUMN note text, ADD COLUMN token double precision DEFAULT random()";
        let columns: Vec<String> = found(sql).into_iter().map(|(_, column, _)| column).collect();
        assert_eq!(columns, ["external_id", "token"]);
    }

    #[test]
    fn silent_for_constant_and_stable_defaults() {
        let cases = [
            "ALTER TABLE events ADD COLUMN seen boolean NOT NULL DEFAULT false",
            "ALTER TABLE events ADD COLUMN created_at timestamptz DEFAULT now()",
            "ALTER TABLE events ADD COLUMN created_at timestamptz DEFAULT current_timestamp",
            "ALTER TABLE events ADD COLUMN due_on date DEFAULT current_date",
            "ALTER TABLE events ADD COLUMN started timestamptz DEFAULT statement_timestamp()",
            "ALTER TABLE events ADD COLUMN kind text DEFAULT lower('X')",
            "ALTER TABLE events ADD COLUMN tags text[] DEFAULT ARRAY[]::text[]",
            "ALTER TABLE events ADD COLUMN size integer DEFAULT 0",
            "ALTER TABLE events ADD COLUMN note text",
            "ALTER TABLE events ADD COLUMN note text NOT NULL DEFAULT ''",
        ];
        for sql in cases {
            assert!(found(sql).is_empty(), "{sql}");
        }
    }

    #[test]
    fn the_volatile_mode_is_silent_for_a_function_that_is_not_listed() {
        let sql = "ALTER TABLE events ADD COLUMN external_id uuid DEFAULT make_ref()";
        assert!(found(sql).is_empty());
        assert_eq!(found_with(sql, &["make_ref"]).len(), 1);
    }

    #[test]
    fn silent_for_a_virtual_generated_column() {
        let virtual_column =
            "ALTER TABLE events ADD COLUMN total bigint GENERATED ALWAYS AS (price * quantity) VIRTUAL";
        let stored_column = "ALTER TABLE events ADD COLUMN total bigint GENERATED ALWAYS AS (price * quantity) STORED";
        let functions = Volatility::new(&args(VOLATILE_MODE, &VOLATILE, &[]), &MigrationSettings::default());
        // The parser's PostgreSQL dialect rejects the PostgreSQL 18 `VIRTUAL`
        // keyword, so the generic dialect builds the column.
        let reason = |sql: &str| {
            let Statement::AlterTable(alter) = Parser::parse_sql(&GenericDialect {}, sql).unwrap().remove(0) else {
                panic!("not an ALTER TABLE: {sql}");
            };
            let AlterTableOperation::AddColumn { column_def, .. } = &alter.operations[0] else {
                panic!("not an ADD COLUMN: {sql}");
            };
            column_rewrite_reason(column_def, &functions)
        };
        assert_eq!(reason(stored_column), Some("is a stored generated column".to_string()));
        assert_eq!(reason(virtual_column), None);
    }

    #[test]
    fn silent_for_statements_that_add_no_column() {
        for sql in [
            "ALTER TABLE events ALTER COLUMN id ADD GENERATED ALWAYS AS IDENTITY",
            "ALTER TABLE events ALTER COLUMN created_at SET DEFAULT clock_timestamp()",
            "SELECT clock_timestamp()",
        ] {
            assert!(found(sql).is_empty(), "{sql}");
        }
    }

    #[test]
    fn silent_without_a_function_list() {
        let sql = "ALTER TABLE events ADD COLUMN external_id uuid DEFAULT gen_random_uuid()";
        assert!(found_with(sql, &[]).is_empty());
    }

    #[test]
    fn an_empty_function_list_does_not_silence_the_check_before_postgres_11() {
        let sql = "ALTER TABLE events ADD COLUMN seen boolean NOT NULL DEFAULT false";
        let mut no_functions = args(VOLATILE_MODE, &[], &[]);
        no_functions.insert("functions".to_string(), strings(&[]));
        for (major, expected) in [(10, 1), (11, 0)] {
            let hits = run_last_with_settings(
                match_volatile_default_table_rewrite,
                sql,
                &no_functions,
                settings_with_pg(major),
            );
            assert_eq!(hits.len(), expected, "PostgreSQL {major}");
        }
    }

    #[test]
    fn silent_without_a_recognised_mode() {
        let sql = "ALTER TABLE events ADD COLUMN external_id uuid DEFAULT gen_random_uuid()";
        for mode in ["", "unknown", "Volatile"] {
            assert!(run(sql, &args(mode, &VOLATILE, &NON_VOLATILE)).is_empty(), "{mode:?}");
        }
        let mut no_mode = args(VOLATILE_MODE, &VOLATILE, &NON_VOLATILE);
        no_mode.remove("mode");
        assert!(run(sql, &no_mode).is_empty());
    }

    #[test]
    fn silent_on_a_table_created_earlier_in_the_file() {
        let sql = "CREATE TABLE events (id bigint);\nALTER TABLE events ADD COLUMN external_id uuid DEFAULT gen_random_uuid();";
        assert!(found(sql).is_empty());
    }

    #[test]
    fn fires_on_a_table_created_earlier_in_the_file_that_was_filled() {
        let sql = "CREATE TABLE events (id bigint);\nINSERT INTO events SELECT id FROM staging;\nALTER TABLE events ADD COLUMN external_id uuid DEFAULT gen_random_uuid();";
        assert_eq!(found(sql).len(), 1);
    }

    #[test]
    fn unknown_volatility_fires_on_a_default_that_calls_an_unlisted_function() {
        let cases = [
            ("DEFAULT make_ref()", "make_ref"),
            ("DEFAULT public.make_ref()", "make_ref"),
            ("DEFAULT MAKE_REF()", "make_ref"),
            ("NOT NULL DEFAULT make_ref('x', 1)", "make_ref"),
            ("DEFAULT coalesce(make_ref(), 'none')", "make_ref"),
            ("DEFAULT lower(make_ref()::text)", "make_ref"),
            ("DEFAULT now() + make_interval_for(1)", "make_interval_for"),
        ];
        for (default, function) in cases {
            let sql = format!("ALTER TABLE events ADD COLUMN external_id text {default}");
            assert_eq!(unknown(&sql), unknown_call("events", "external_id", function), "{sql}");
        }
    }

    #[test]
    fn unknown_volatility_reports_the_first_unknown_call_of_each_column() {
        let sql = "ALTER TABLE events ADD COLUMN a text DEFAULT first_ref() || second_ref(), ADD COLUMN b text, ADD COLUMN c text DEFAULT third_ref()";
        let reported: Vec<(String, String)> = unknown(sql)
            .into_iter()
            .map(|(_, column, function)| (column, function))
            .collect();
        assert_eq!(
            reported,
            [
                ("a".to_string(), "first_ref".to_string()),
                ("c".to_string(), "third_ref".to_string())
            ]
        );
    }

    #[test]
    fn unknown_volatility_is_silent_for_the_known_non_volatile_functions() {
        let cases = [
            "DEFAULT now()",
            "DEFAULT NOW()",
            "DEFAULT pg_catalog.now()",
            "DEFAULT current_timestamp",
            "DEFAULT current_date",
            "DEFAULT current_time",
            "DEFAULT localtime",
            "DEFAULT localtimestamp",
            "DEFAULT statement_timestamp()",
            "DEFAULT transaction_timestamp()",
            "DEFAULT current_user",
            "DEFAULT lower('X')",
            "DEFAULT coalesce(NULL, 'none')",
        ];
        for default in cases {
            let sql = format!("ALTER TABLE events ADD COLUMN stamp text {default}");
            assert!(unknown(&sql).is_empty(), "{sql}");
        }
    }

    #[test]
    fn unknown_volatility_is_silent_without_a_function_call() {
        let cases = [
            "ADD COLUMN seen boolean NOT NULL DEFAULT false",
            "ADD COLUMN size integer DEFAULT 1 + 2",
            "ADD COLUMN kind text DEFAULT 'a'::text",
            "ADD COLUMN tags text[] DEFAULT ARRAY['a']::text[]",
            "ADD COLUMN payload jsonb DEFAULT '{}'::jsonb",
            "ADD COLUMN note text",
            "ADD COLUMN total bigint GENERATED ALWAYS AS (price * quantity) STORED",
            "ADD COLUMN id bigserial",
            "ADD COLUMN id bigint GENERATED ALWAYS AS IDENTITY",
        ];
        for column in cases {
            let sql = format!("ALTER TABLE events {column}");
            assert!(unknown(&sql).is_empty(), "{sql}");
        }
    }

    #[test]
    fn unknown_volatility_leaves_a_listed_volatile_function_to_the_volatile_mode() {
        for default in [
            "DEFAULT gen_random_uuid()",
            "DEFAULT md5(random()::text)",
            "DEFAULT make_ref(random())",
            "DEFAULT make_ref() || clock_timestamp()::text",
        ] {
            let sql = format!("ALTER TABLE events ADD COLUMN token text {default}");
            assert!(unknown(&sql).is_empty(), "{sql}");
        }
    }

    #[test]
    fn unknown_volatility_follows_the_lists_it_is_given() {
        let sql = "ALTER TABLE events ADD COLUMN external_id text DEFAULT make_ref()";
        assert!(unknown_in(sql, &VOLATILE, &["make_ref"]).is_empty());
        assert!(unknown_in(sql, &["make_ref"], &[]).is_empty());
        assert_eq!(unknown_in(sql, &VOLATILE, &[]).len(), 1);
        assert_eq!(
            unknown_in(sql, &VOLATILE, &["MAKE_REF_TOO"]),
            unknown_call("events", "external_id", "make_ref")
        );
    }

    #[test]
    fn unknown_volatility_is_silent_for_statements_that_add_no_column() {
        for sql in [
            "ALTER TABLE events ALTER COLUMN created_at SET DEFAULT make_ref()",
            "SELECT make_ref()",
        ] {
            assert!(unknown(sql).is_empty(), "{sql}");
        }
    }

    #[test]
    fn unknown_volatility_is_silent_on_a_table_created_earlier_in_the_file() {
        let sql =
            "CREATE TABLE events (id bigint);\nALTER TABLE events ADD COLUMN external_id text DEFAULT make_ref();";
        assert!(unknown(sql).is_empty());
        let filled = "CREATE TABLE events (id bigint);\nINSERT INTO events SELECT id FROM staging;\nALTER TABLE events ADD COLUMN external_id text DEFAULT make_ref();";
        assert_eq!(unknown(filled).len(), 1);
    }

    /// `CREATE FUNCTION make_ref() ...` and the `ALTER TABLE` that uses it, as
    /// one file.
    fn with_function(create: &str) -> String {
        format!("{create}\nALTER TABLE events ADD COLUMN external_id text DEFAULT make_ref();")
    }

    #[test]
    fn unknown_volatility_is_silent_for_a_function_the_file_created_immutable_or_stable() {
        for behavior in ["IMMUTABLE", "STABLE"] {
            let sql = with_function(&format!(
                "CREATE FUNCTION make_ref() RETURNS text LANGUAGE sql {behavior} AS $$ SELECT 'ref' $$;"
            ));
            assert!(unknown(&sql).is_empty(), "{behavior}");
        }
    }

    #[test]
    fn unknown_volatility_fires_for_a_function_the_file_created_volatile_or_without_a_volatility() {
        for behavior in ["VOLATILE", ""] {
            let sql = with_function(&format!(
                "CREATE FUNCTION make_ref() RETURNS text LANGUAGE sql {behavior} AS $$ SELECT 'ref' $$;"
            ));
            assert_eq!(
                unknown(&sql),
                unknown_call("events", "external_id", "make_ref"),
                "{behavior:?}"
            );
        }
    }

    #[test]
    fn unknown_volatility_fires_for_a_function_the_file_did_not_create() {
        let sql = "CREATE FUNCTION other_ref() RETURNS text LANGUAGE sql IMMUTABLE AS $$ SELECT 'ref' $$;\nALTER TABLE events ADD COLUMN external_id text DEFAULT make_ref();";
        assert_eq!(unknown(sql).len(), 1);
    }

    #[test]
    fn unknown_volatility_does_not_take_a_function_of_another_schema_for_a_listed_built_in() {
        let create =
            "CREATE FUNCTION billing.now() RETURNS timestamptz LANGUAGE sql AS $$ SELECT clock_timestamp() $$;";
        let alter = "ALTER TABLE events ADD COLUMN stamp timestamptz DEFAULT";
        assert_eq!(
            unknown(&format!("{create}\n{alter} billing.now();")),
            unknown_call("events", "stamp", "now")
        );
        // A listed volatile name matches in any schema, so the volatile mode
        // reports `billing.random()` and the unknown-volatility mode does not.
        let random = format!("{alter} billing.random()");
        assert!(unknown(&random).is_empty());
        assert_eq!(
            found(&random),
            rewrite(
                "events",
                "stamp",
                "has a DEFAULT that calls the volatile function `random()`"
            )
        );
        for call in ["now()", "pg_catalog.now()", "PG_CATALOG.random()"] {
            assert!(unknown(&format!("{create}\n{alter} {call};")).is_empty(), "{call}");
        }
    }

    #[test]
    fn unknown_volatility_follows_the_schema_a_function_was_created_in() {
        let create = "CREATE FUNCTION billing.make_ref() RETURNS text LANGUAGE sql IMMUTABLE AS $$ SELECT 'ref' $$;";
        let alter = "ALTER TABLE events ADD COLUMN external_id text DEFAULT";
        assert!(unknown(&format!("{create}\n{alter} billing.make_ref();")).is_empty());
        assert_eq!(unknown(&format!("{create}\n{alter} other.make_ref();")).len(), 1);
        assert_eq!(unknown(&format!("{create}\n{alter} make_ref();")).len(), 1);
    }

    #[test]
    fn unknown_volatility_fires_again_when_the_function_was_replaced_or_dropped() {
        let create = "CREATE FUNCTION make_ref() RETURNS text LANGUAGE sql IMMUTABLE AS $$ SELECT 'ref' $$;";
        let replaced = format!(
            "{create}\nCREATE OR REPLACE FUNCTION make_ref() RETURNS text LANGUAGE sql VOLATILE AS $$ SELECT 'ref' $$;"
        );
        assert_eq!(unknown(&with_function(&replaced)).len(), 1);
        let dropped = format!("{create}\nDROP FUNCTION make_ref();");
        assert_eq!(unknown(&with_function(&dropped)).len(), 1);
    }

    #[test]
    fn unknown_volatility_does_not_know_a_function_whose_creation_was_rolled_back() {
        let create = "CREATE FUNCTION make_ref() RETURNS text LANGUAGE sql IMMUTABLE AS $$ SELECT 'ref' $$;";
        let sql = with_function(&format!("BEGIN;\nSAVEPOINT s;\n{create}\nROLLBACK TO s;"));
        assert_eq!(unknown(&sql).len(), 1);
    }

    fn create(signature: &str, behavior: &str) -> String {
        format!("CREATE FUNCTION {signature} RETURNS text LANGUAGE sql {behavior} AS $$ SELECT 'ref' $$;")
    }

    /// The functions called by the unknown-volatility findings of the `ALTER
    /// TABLE` that gives a column the default `call()`, after the `setup`
    /// statements.
    fn reported_calls(setup: &[String], call: &str) -> Vec<String> {
        let sql = format!(
            "{}\nALTER TABLE events ADD COLUMN external_id text DEFAULT {call};",
            setup.join("\n")
        );
        unknown(&sql).into_iter().map(|(_, _, function)| function).collect()
    }

    /// Check each `(setup, call, reported)`: the default `call` is reported as
    /// being of unknown volatility exactly when `reported`.
    fn assert_reported(cases: &[(Vec<String>, &str, bool)]) {
        for (setup, call, reported) in cases {
            let expected: Vec<String> = if *reported {
                vec![call.split('(').next().unwrap().rsplit('.').next().unwrap().to_string()]
            } else {
                Vec::new()
            };
            assert_eq!(reported_calls(setup, call), expected, "{setup:?} then {call}");
        }
    }

    #[test]
    fn unknown_volatility_judges_an_overloaded_function_by_the_argument_count() {
        let mixed = vec![create("make_ref()", "IMMUTABLE"), create("make_ref(a int)", "VOLATILE")];
        let stable = vec![create("make_ref()", "STABLE"), create("make_ref(a int)", "IMMUTABLE")];
        assert_reported(&[
            (mixed.clone(), "make_ref()", false),
            (mixed.clone(), "make_ref(1)", true),
            (mixed.clone(), "make_ref(1, 2)", true),
            (mixed.clone(), "make_ref(seed => 1)", true),
            (stable.clone(), "make_ref()", false),
            (stable.clone(), "make_ref(1)", false),
            (stable, "make_ref(seed => 1)", false),
        ]);
    }

    #[test]
    fn unknown_volatility_tells_overloads_of_one_arity_apart_by_the_cast_types() {
        let mixed = vec![
            create("make_ref(a int)", "STABLE"),
            create("make_ref(a text)", "VOLATILE"),
        ];
        let stable = vec![
            create("make_ref(a int)", "STABLE"),
            create("make_ref(a text)", "IMMUTABLE"),
        ];
        assert_reported(&[
            (mixed.clone(), "make_ref(1::int)", false),
            (mixed.clone(), "make_ref(CAST(1 AS integer))", false),
            (mixed.clone(), "make_ref('a'::text)", true),
            (mixed.clone(), "make_ref('a'::varchar)", true),
            (mixed.clone(), "make_ref(1)", true),
            (mixed, "make_ref('a')", true),
            (stable.clone(), "make_ref(1)", false),
            (stable, "make_ref('a'::text)", false),
        ]);
    }

    #[test]
    fn unknown_volatility_counts_default_and_variadic_arguments() {
        let defaults = vec![
            create("make_ref(a int, b text DEFAULT 'x')", "STABLE"),
            create("make_ref(a int, b text, c text)", "VOLATILE"),
        ];
        let variadic = vec![create("make_ref(VARIADIC parts text[])", "IMMUTABLE")];
        assert_reported(&[
            (defaults.clone(), "make_ref(1)", false),
            (defaults.clone(), "make_ref(1, 'x')", false),
            (defaults.clone(), "make_ref(1, 'x', 'y')", true),
            (defaults, "make_ref()", true),
            (variadic.clone(), "make_ref()", false),
            (variadic, "make_ref('a', 'b', 'c')", false),
        ]);
    }

    #[test]
    fn unknown_volatility_follows_alter_function_volatility() {
        let volatile = create("make_ref()", "VOLATILE");
        let immutable = create("make_ref()", "IMMUTABLE");
        let alter = |action: &str| format!("ALTER FUNCTION make_ref() {action};");
        assert_reported(&[
            (vec![volatile.clone(), alter("IMMUTABLE")], "make_ref()", false),
            (vec![volatile.clone(), alter("STABLE")], "make_ref()", false),
            (vec![volatile.clone(), alter("STABLE STRICT")], "make_ref()", false),
            (vec![volatile, alter("STRICT")], "make_ref()", true),
            (vec![immutable.clone(), alter("VOLATILE")], "make_ref()", true),
            (vec![immutable.clone(), alter("VOLATILE STRICT")], "make_ref()", true),
            (vec![immutable.clone(), alter("STRICT")], "make_ref()", false),
            (vec![immutable.clone(), alter("SECURITY DEFINER")], "make_ref()", false),
            (
                vec![immutable, "ALTER FUNCTION make_ref() OWNER TO app;".to_string()],
                "make_ref()",
                false,
            ),
        ]);
    }

    #[test]
    fn unknown_volatility_applies_alter_function_to_the_overload_it_names() {
        let overloads = [create("make_ref()", "VOLATILE"), create("make_ref(a int)", "VOLATILE")];
        for signature in ["int", "a integer", "int4", "OUT x text, INOUT a int"] {
            let mut setup = overloads.to_vec();
            setup.push(format!("ALTER FUNCTION make_ref({signature}) STABLE;"));
            assert_reported(&[(setup.clone(), "make_ref(1)", false), (setup, "make_ref()", true)]);
        }
    }

    #[test]
    fn unknown_volatility_does_not_know_a_function_altered_but_not_created_by_the_file() {
        assert_reported(&[(
            vec!["ALTER FUNCTION make_ref() IMMUTABLE;".to_string()],
            "make_ref()",
            true,
        )]);
    }

    #[test]
    fn unknown_volatility_takes_back_an_alter_function_that_was_rolled_back() {
        let setup = vec![
            create("make_ref()", "VOLATILE"),
            "BEGIN;\nSAVEPOINT s;\nALTER FUNCTION make_ref() IMMUTABLE;\nROLLBACK TO s;".to_string(),
        ];
        assert_reported(&[(setup, "make_ref()", true)]);
    }

    #[test]
    fn unknown_volatility_follows_alter_function_rename() {
        let immutable = create("make_ref()", "IMMUTABLE");
        let overloaded = vec![
            immutable.clone(),
            create("make_ref(a int)", "VOLATILE"),
            "ALTER FUNCTION make_ref(int) RENAME TO other_ref;".to_string(),
        ];
        assert_reported(&[
            (
                vec![
                    immutable.clone(),
                    "ALTER FUNCTION make_ref() RENAME TO other_ref;".to_string(),
                ],
                "make_ref()",
                true,
            ),
            (
                vec![immutable, "ALTER FUNCTION make_ref() RENAME TO other_ref;".to_string()],
                "other_ref()",
                false,
            ),
            (overloaded.clone(), "make_ref()", false),
            (overloaded.clone(), "make_ref(1)", true),
            (overloaded, "other_ref(1)", true),
        ]);
    }

    #[test]
    fn unknown_volatility_follows_alter_function_set_schema() {
        let setup = vec![
            create("make_ref()", "IMMUTABLE"),
            "ALTER FUNCTION make_ref() SET SCHEMA billing;".to_string(),
        ];
        assert_reported(&[
            (setup.clone(), "make_ref()", true),
            (setup.clone(), "public.make_ref()", true),
            (setup.clone(), "other.make_ref()", true),
            (setup, "billing.make_ref()", false),
        ]);
    }

    #[test]
    fn unknown_volatility_drops_only_the_overload_a_drop_function_names() {
        let both = [
            create("make_ref()", "IMMUTABLE"),
            create("make_ref(a int)", "IMMUTABLE"),
        ];
        for signature in ["int", "a integer"] {
            let mut setup = both.to_vec();
            setup.push(format!("DROP FUNCTION make_ref({signature});"));
            assert_reported(&[(setup.clone(), "make_ref(1)", true), (setup, "make_ref()", false)]);
        }
        let mut dropped_all = both.to_vec();
        dropped_all.push("DROP FUNCTION make_ref();\nDROP FUNCTION make_ref(int);".to_string());
        assert_reported(&[
            (dropped_all.clone(), "make_ref(1)", true),
            (dropped_all, "make_ref()", true),
        ]);
    }

    #[test]
    fn unknown_volatility_replaces_only_the_overload_a_create_or_replace_names() {
        let replace = |behavior: &str| {
            format!("CREATE OR REPLACE FUNCTION make_ref() RETURNS text LANGUAGE sql {behavior} AS $$ SELECT 'ref' $$;")
        };
        let overloads =
            |behavior: &str, other: &str| vec![create("make_ref()", behavior), create("make_ref(a int)", other)];
        let mut now_stable = overloads("VOLATILE", "IMMUTABLE");
        now_stable.push(replace("IMMUTABLE"));
        let mut now_volatile = overloads("IMMUTABLE", "IMMUTABLE");
        now_volatile.push(replace("VOLATILE"));
        assert_reported(&[
            (now_stable.clone(), "make_ref()", false),
            (now_stable, "make_ref(1)", false),
            (now_volatile.clone(), "make_ref()", true),
            (now_volatile, "make_ref(1)", false),
        ]);
    }

    #[test]
    fn unknown_volatility_respects_the_schema_of_a_qualified_call() {
        let billing_stable = vec![
            create("billing.make_ref()", "IMMUTABLE"),
            create("make_ref()", "VOLATILE"),
        ];
        let billing_volatile = vec![
            create("billing.make_ref()", "VOLATILE"),
            create("make_ref()", "IMMUTABLE"),
        ];
        assert_reported(&[
            (billing_stable.clone(), "billing.make_ref()", false),
            (billing_stable.clone(), "make_ref()", true),
            (billing_stable.clone(), "public.make_ref()", true),
            (billing_stable, "other.make_ref()", true),
            (billing_volatile.clone(), "billing.make_ref()", true),
            (billing_volatile.clone(), "make_ref()", false),
            (billing_volatile.clone(), "public.make_ref()", false),
            (billing_volatile, "other.make_ref()", true),
        ]);
    }

    #[test]
    fn the_function_snippets_parse() {
        for behavior in ["IMMUTABLE", "STABLE", "VOLATILE", ""] {
            let sql = format!("CREATE FUNCTION make_ref() RETURNS text LANGUAGE sql {behavior} AS $$ SELECT 'ref' $$;");
            assert!(Parser::parse_sql(&PostgreSqlDialect {}, &sql).is_ok(), "{behavior}");
        }
    }

    fn mode_only(mode: &str) -> toml::Table {
        let mut args = toml::Table::new();
        args.insert("mode".to_string(), toml::Value::String(mode.to_string()));
        args
    }

    fn settings_with_pg(major: u32) -> MigrationSettings {
        MigrationSettings::default().with_pg_version(PgVersion::new(major).unwrap())
    }

    fn fired_with(mode: &str, sql: &str, settings: MigrationSettings) -> usize {
        run_last_with_settings(match_volatile_default_table_rewrite, sql, &mode_only(mode), settings).len()
    }

    #[test]
    fn the_built_in_lists_are_the_default_of_a_rule_that_sets_none() {
        let volatile = "ALTER TABLE events ADD COLUMN external_id uuid DEFAULT gen_random_uuid()";
        let unknown = "ALTER TABLE events ADD COLUMN external_id text DEFAULT make_ref()";
        let non_volatile = "ALTER TABLE events ADD COLUMN created_at timestamptz DEFAULT now()";
        let defaults = MigrationSettings::default();
        assert_eq!(fired_with(VOLATILE_MODE, volatile, defaults.clone()), 1);
        assert_eq!(fired_with(UNKNOWN_VOLATILITY_MODE, volatile, defaults.clone()), 0);
        assert_eq!(fired_with(UNKNOWN_VOLATILITY_MODE, unknown, defaults.clone()), 1);
        assert_eq!(fired_with(UNKNOWN_VOLATILITY_MODE, non_volatile, defaults.clone()), 0);
        assert_eq!(fired_with(VOLATILE_MODE, non_volatile, defaults), 0);
    }

    #[test]
    fn the_built_in_lists_name_no_function_twice_or_in_both() {
        let mut all: Vec<&str> = VOLATILE_FUNCTIONS
            .iter()
            .chain(NON_VOLATILE_FUNCTIONS.iter())
            .copied()
            .collect();
        let count = all.len();
        all.sort_unstable();
        all.dedup();
        assert_eq!(all.len(), count);
        assert!(VOLATILE_FUNCTIONS.contains(&"gen_random_uuid"));
        assert!(NON_VOLATILE_FUNCTIONS.contains(&"now"));
    }

    #[test]
    fn a_stable_function_of_the_settings_is_known_to_be_non_volatile() {
        let sql = "ALTER TABLE events ADD COLUMN external_id text DEFAULT app.Make_Ref()";
        let declared = MigrationSettings::default().with_stable_functions(&["MAKE_REF"]);
        assert_eq!(
            fired_with(UNKNOWN_VOLATILITY_MODE, sql, MigrationSettings::default()),
            1
        );
        assert_eq!(fired_with(UNKNOWN_VOLATILITY_MODE, sql, declared), 0);
    }

    #[test]
    fn a_qualified_stable_function_of_the_settings_matches_by_its_last_segment() {
        let sql = "ALTER TABLE events ADD COLUMN external_id text DEFAULT app.Make_Ref()";
        let declared = MigrationSettings::default().with_stable_functions(&["public.MAKE_REF"]);
        assert_eq!(fired_with(UNKNOWN_VOLATILITY_MODE, sql, declared), 0);
    }

    #[test]
    fn a_stable_function_of_the_settings_only_covers_its_own_name() {
        let sql = "ALTER TABLE events ADD COLUMN external_id text DEFAULT other_ref()";
        let declared = MigrationSettings::default().with_stable_functions(&["make_ref"]);
        assert_eq!(fired_with(UNKNOWN_VOLATILITY_MODE, sql, declared), 1);
    }

    #[test]
    fn a_stable_function_of_the_settings_is_not_reported_as_volatile() {
        let sql = "ALTER TABLE events ADD COLUMN token double precision DEFAULT random()";
        let declared = MigrationSettings::default().with_stable_functions(&["random"]);
        assert_eq!(fired_with(VOLATILE_MODE, sql, MigrationSettings::default()), 1);
        assert_eq!(fired_with(VOLATILE_MODE, sql, declared.clone()), 0);
        assert_eq!(fired_with(UNKNOWN_VOLATILITY_MODE, sql, declared), 0);
    }

    #[test]
    fn before_postgres_11_every_default_rewrites_the_table() {
        let constant = "ALTER TABLE events ADD COLUMN seen boolean NOT NULL DEFAULT false";
        for (major, expected) in [(9, 1), (10, 1), (11, 0), (12, 0), (15, 0)] {
            assert_eq!(
                fired_with(VOLATILE_MODE, constant, settings_with_pg(major)),
                expected,
                "PostgreSQL {major}"
            );
        }
        let hits = run_last_with_settings(
            match_volatile_default_table_rewrite,
            constant,
            &mode_only(VOLATILE_MODE),
            settings_with_pg(10),
        );
        assert_eq!(
            hits[0].bindings["reason"],
            "has a DEFAULT, which PostgreSQL before 11 writes into every existing row"
        );
    }

    #[test]
    fn before_postgres_11_a_column_without_a_value_to_store_is_not_rewritten() {
        for sql in [
            "ALTER TABLE events ADD COLUMN note text",
            "ALTER TABLE events ADD COLUMN note text DEFAULT NULL",
            "ALTER TABLE events ADD COLUMN note text NOT NULL",
        ] {
            assert_eq!(fired_with(VOLATILE_MODE, sql, settings_with_pg(10)), 0, "{sql}");
        }
    }

    #[test]
    fn before_postgres_11_a_function_default_is_reported_once_as_a_rewrite() {
        let sql = "ALTER TABLE events ADD COLUMN external_id text DEFAULT make_ref()";
        assert_eq!(fired_with(VOLATILE_MODE, sql, settings_with_pg(10)), 1);
        assert_eq!(fired_with(UNKNOWN_VOLATILITY_MODE, sql, settings_with_pg(10)), 0);
        assert_eq!(fired_with(UNKNOWN_VOLATILITY_MODE, sql, settings_with_pg(11)), 1);
    }
}
