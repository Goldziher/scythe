//! Matcher `"unnamed_constraint"` — SC-MIG21 unnamed-constraint.
//!
//! `matcher_args.kinds` (array of strings, case-insensitive) selects the
//! constraint kinds to flag: `"unique"`, `"primary_key"`, `"foreign_key"`,
//! `"check"` and `"exclude"`. The matcher fires on a constraint written without
//! `CONSTRAINT <name>` in the table constraints of `CREATE TABLE`, in its
//! column definitions (`email text UNIQUE`, `account_id bigint REFERENCES
//! accounts (id)`), in `ALTER TABLE ... ADD <constraint>` and in `ALTER TABLE
//! ... ADD COLUMN` with an inline constraint. `NOT NULL` and `DEFAULT` have no
//! name in PostgreSQL and are never reported, nor is a constraint added `USING
//! INDEX` (it takes the name of the index) or in a temporary table.
//!
//! Emits one hit per unnamed constraint with bindings `table`,
//! `constraint_kind` (`"unique"`, `"primary key"`, `"foreign key"`, `"check"`
//! or `"exclusion"`) and `suffix` (the suffix of the name PostgreSQL gives it).
//!
//! Migration-safety motivation: PostgreSQL derives the name from the table and
//! column names (`accounts_email_key`, `orders_account_id_fkey`,
//! `accounts_balance_check`, `accounts_pkey`, `events_range_excl`), truncates a
//! long one to 63 bytes and appends a number on a collision. The result can
//! differ between environments that were migrated in another order, which makes
//! a later `DROP CONSTRAINT` or `VALIDATE CONSTRAINT` and a schema comparison
//! fragile.

use sqlparser::ast::{
    AlterTableOperation, ColumnDef, ColumnOption, ColumnOptionDef, Ident, Statement, TableConstraint,
};

use crate::audit::registry::MatcherHit;
use crate::types::LintContext;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Unique,
    PrimaryKey,
    ForeignKey,
    Check,
    Exclude,
}

impl Kind {
    const ALL: [Kind; 5] = [
        Kind::Unique,
        Kind::PrimaryKey,
        Kind::ForeignKey,
        Kind::Check,
        Kind::Exclude,
    ];

    /// The spelling of the kind in `matcher_args.kinds`.
    fn arg(self) -> &'static str {
        match self {
            Kind::Unique => "unique",
            Kind::PrimaryKey => "primary_key",
            Kind::ForeignKey => "foreign_key",
            Kind::Check => "check",
            Kind::Exclude => "exclude",
        }
    }

    fn label(self) -> &'static str {
        match self {
            Kind::Unique => "unique",
            Kind::PrimaryKey => "primary key",
            Kind::ForeignKey => "foreign key",
            Kind::Check => "check",
            Kind::Exclude => "exclusion",
        }
    }

    /// The suffix of the name PostgreSQL generates for the kind.
    fn suffix(self) -> &'static str {
        match self {
            Kind::Unique => "key",
            Kind::PrimaryKey => "pkey",
            Kind::ForeignKey => "fkey",
            Kind::Check => "check",
            Kind::Exclude => "excl",
        }
    }
}

/// The kinds `matcher_args.kinds` asks for.
fn wanted_kinds(args: &toml::Table) -> Vec<Kind> {
    let requested: Vec<String> = args
        .get("kinds")
        .and_then(|value| value.as_array())
        .map(|kinds| {
            kinds
                .iter()
                .filter_map(|kind| kind.as_str().map(str::to_ascii_lowercase))
                .collect()
        })
        .unwrap_or_default();
    Kind::ALL
        .into_iter()
        .filter(|kind| requested.iter().any(|name| name == kind.arg()))
        .collect()
}

pub fn match_unnamed_constraint(ctx: &LintContext<'_>, args: &toml::Table) -> Vec<MatcherHit> {
    let wanted = wanted_kinds(args);
    let (table, unnamed) = match ctx.stmt {
        Statement::AlterTable(alter) => (&alter.name, alter_unnamed(&alter.operations)),
        Statement::CreateTable(create) if !create.temporary => {
            (&create.name, create_unnamed(&create.constraints, &create.columns))
        }
        _ => return Vec::new(),
    };
    let table = table.to_string();
    unnamed
        .into_iter()
        .filter(|kind| wanted.contains(kind))
        .map(|kind| {
            let mut hit = MatcherHit::with_binding("table", table.clone());
            hit.bindings
                .insert("constraint_kind".to_string(), kind.label().to_string());
            hit.bindings.insert("suffix".to_string(), kind.suffix().to_string());
            hit
        })
        .collect()
}

fn alter_unnamed(operations: &[AlterTableOperation]) -> Vec<Kind> {
    operations
        .iter()
        .flat_map(|operation| match operation {
            AlterTableOperation::AddConstraint { constraint, .. } => {
                table_constraint_kind(constraint).into_iter().collect::<Vec<_>>()
            }
            AlterTableOperation::AddColumn { column_def, .. } => column_unnamed(column_def),
            _ => Vec::new(),
        })
        .collect()
}

fn create_unnamed(constraints: &[TableConstraint], columns: &[ColumnDef]) -> Vec<Kind> {
    columns
        .iter()
        .flat_map(column_unnamed)
        .chain(constraints.iter().filter_map(table_constraint_kind))
        .collect()
}

/// The kind of `constraint` when it has no name.
fn table_constraint_kind(constraint: &TableConstraint) -> Option<Kind> {
    let (kind, name): (Kind, &Option<Ident>) = match constraint {
        TableConstraint::Unique(unique) => (Kind::Unique, &unique.name),
        TableConstraint::PrimaryKey(primary) => (Kind::PrimaryKey, &primary.name),
        TableConstraint::ForeignKey(foreign) => (Kind::ForeignKey, &foreign.name),
        TableConstraint::Check(check) => (Kind::Check, &check.name),
        TableConstraint::Exclude(exclude) => (Kind::Exclude, &exclude.name),
        _ => return None,
    };
    name.is_none().then_some(kind)
}

/// The kinds of the constraints written inline in `column` without a name.
fn column_unnamed(column: &ColumnDef) -> Vec<Kind> {
    column.options.iter().filter_map(inline_constraint_kind).collect()
}

fn inline_constraint_kind(option: &ColumnOptionDef) -> Option<Kind> {
    let kind = match option.option {
        ColumnOption::Unique(_) => Kind::Unique,
        ColumnOption::PrimaryKey(_) => Kind::PrimaryKey,
        ColumnOption::ForeignKey(_) => Kind::ForeignKey,
        ColumnOption::Check(_) => Kind::Check,
        _ => return None,
    };
    option.name.is_none().then_some(kind)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audit::file_context::MigrationTransaction;
    use crate::audit::matchers::test_support::run_last_listing;

    const ALL_KINDS: [&str; 5] = ["unique", "primary_key", "foreign_key", "check", "exclude"];

    fn hits(sql: &str, kinds: &[&str]) -> Vec<(String, String, String)> {
        run_last_listing(
            match_unnamed_constraint,
            sql,
            "kinds",
            kinds,
            MigrationTransaction::Disabled,
        )
        .into_iter()
        .map(|hit| {
            (
                hit.bindings["table"].clone(),
                hit.bindings["constraint_kind"].clone(),
                hit.bindings["suffix"].clone(),
            )
        })
        .collect()
    }

    fn found(table: &str, kind: &str, suffix: &str) -> Vec<(String, String, String)> {
        vec![(table.to_string(), kind.to_string(), suffix.to_string())]
    }

    #[test]
    fn fires_once_for_each_unnamed_constraint_form() {
        let cases = [
            ("ALTER TABLE accounts ADD UNIQUE (email)", "unique", "key"),
            ("ALTER TABLE accounts ADD CHECK (balance >= 0)", "check", "check"),
            (
                "ALTER TABLE orders ADD FOREIGN KEY (account_id) REFERENCES accounts (id)",
                "foreign key",
                "fkey",
            ),
            ("ALTER TABLE accounts ADD PRIMARY KEY (id)", "primary key", "pkey"),
            (
                "ALTER TABLE events ADD EXCLUDE USING gist (span WITH &&)",
                "exclusion",
                "excl",
            ),
            (
                "ALTER TABLE orders ADD COLUMN account_id bigint REFERENCES accounts (id)",
                "foreign key",
                "fkey",
            ),
            ("ALTER TABLE accounts ADD COLUMN email text UNIQUE", "unique", "key"),
            (
                "ALTER TABLE accounts ADD COLUMN balance bigint CHECK (balance >= 0)",
                "check",
                "check",
            ),
            ("CREATE TABLE accounts (id bigint PRIMARY KEY)", "primary key", "pkey"),
            ("CREATE TABLE accounts (id bigint, email text UNIQUE)", "unique", "key"),
            (
                "CREATE TABLE orders (id bigint, account_id bigint REFERENCES accounts (id))",
                "foreign key",
                "fkey",
            ),
            (
                "CREATE TABLE accounts (balance bigint, CHECK (balance >= 0))",
                "check",
                "check",
            ),
            (
                "CREATE TABLE accounts (id bigint, email text, UNIQUE (email))",
                "unique",
                "key",
            ),
        ];
        for (sql, kind, suffix) in cases {
            let table = sql.split_whitespace().nth(2).unwrap().to_string();
            assert_eq!(hits(sql, &ALL_KINDS), found(&table, kind, suffix), "{sql}");
        }
    }

    #[test]
    fn silent_for_every_named_constraint_form() {
        let cases = [
            "ALTER TABLE accounts ADD CONSTRAINT accounts_email_key UNIQUE (email)",
            "ALTER TABLE accounts ADD CONSTRAINT accounts_balance_nonneg CHECK (balance >= 0)",
            "ALTER TABLE accounts ADD CONSTRAINT accounts_pk PRIMARY KEY (id)",
            "ALTER TABLE orders ADD CONSTRAINT orders_account_fk FOREIGN KEY (account_id) REFERENCES accounts (id)",
            "ALTER TABLE events ADD CONSTRAINT events_span_excl EXCLUDE USING gist (span WITH &&)",
            "ALTER TABLE orders ADD COLUMN account_id bigint CONSTRAINT orders_account_fk REFERENCES accounts (id)",
            "CREATE TABLE accounts (id bigint CONSTRAINT accounts_pk PRIMARY KEY, email text CONSTRAINT accounts_email_key UNIQUE)",
            "CREATE TABLE accounts (balance bigint, CONSTRAINT accounts_balance_nonneg CHECK (balance >= 0))",
        ];
        for sql in cases {
            assert!(hits(sql, &ALL_KINDS).is_empty(), "{sql}");
        }
    }

    #[test]
    fn silent_for_constraints_that_have_no_name() {
        let cases = [
            "ALTER TABLE accounts ADD COLUMN flag boolean NOT NULL DEFAULT false",
            "ALTER TABLE accounts ADD COLUMN note text",
            "CREATE TABLE accounts (id bigint NOT NULL, email text DEFAULT '')",
            "ALTER TABLE accounts ADD CONSTRAINT accounts_email_key UNIQUE USING INDEX accounts_email_idx",
            "CREATE TEMPORARY TABLE scratch (id bigint PRIMARY KEY)",
            "UPDATE accounts SET email = ''",
        ];
        for sql in cases {
            assert!(hits(sql, &ALL_KINDS).is_empty(), "{sql}");
        }
    }

    #[test]
    fn kinds_narrow_what_is_reported() {
        let sql =
            "CREATE TABLE orders (id bigint PRIMARY KEY, account_id bigint REFERENCES accounts (id), UNIQUE (id))";
        assert_eq!(hits(sql, &["foreign_key"]), found("orders", "foreign key", "fkey"));
        assert_eq!(hits(sql, &["UNIQUE"]), found("orders", "unique", "key"));
        assert_eq!(hits(sql, &["primary_key"]), found("orders", "primary key", "pkey"));
        assert!(hits(sql, &["check", "exclude"]).is_empty());
    }

    #[test]
    fn nothing_is_reported_without_kinds() {
        assert!(hits("ALTER TABLE accounts ADD UNIQUE (email)", &[]).is_empty());
        assert!(hits("ALTER TABLE accounts ADD UNIQUE (email)", &["tables"]).is_empty());
    }

    #[test]
    fn reports_each_unnamed_constraint_of_a_statement_in_order() {
        let sql =
            "CREATE TABLE orders (id bigint PRIMARY KEY, account_id bigint REFERENCES accounts (id), CHECK (id > 0))";
        let kinds: Vec<String> = hits(sql, &ALL_KINDS).into_iter().map(|(_, kind, _)| kind).collect();
        assert_eq!(kinds, ["primary key", "foreign key", "check"]);
    }

    #[test]
    fn keeps_the_schema_of_the_table_in_the_binding() {
        assert_eq!(
            hits("ALTER TABLE billing.accounts ADD UNIQUE (email)", &ALL_KINDS),
            found("billing.accounts", "unique", "key")
        );
    }
}
