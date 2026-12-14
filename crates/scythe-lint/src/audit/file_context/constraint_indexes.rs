//! The indexes PostgreSQL creates for `PRIMARY KEY`, `UNIQUE` and `EXCLUDE`
//! constraints, and the names it gives them.
//!
//! A constraint written with `CONSTRAINT name` gets an index of that name. An
//! unnamed one gets the default name PostgreSQL chooses: `<table>_pkey`,
//! `<table>_<columns>_key` and `<table>_<columns>_excl`, the column names
//! joined with `_`. Both parts are shortened to fit the 63 characters of an
//! identifier, the longer one first, as PostgreSQL does.
//!
//! Not modelled: the numeric suffix PostgreSQL appends when the default name is
//! taken (`t_pkey1`), counting characters where PostgreSQL counts bytes, and
//! the column names PostgreSQL derives for an expression of an `EXCLUDE`
//! element, so a constraint with one has no default name here. `ADD CONSTRAINT
//! ... USING INDEX` creates no index.

use sqlparser::ast::{ColumnDef, ColumnOption, ColumnOptionDef, Expr, Ident, IndexColumn, TableConstraint};

use super::names::ObjectKey;

/// The longest identifier PostgreSQL keeps (`NAMEDATALEN` less one).
const MAX_IDENTIFIER_LEN: usize = 63;

/// The kind of constraint an index backs, with the suffix PostgreSQL appends to
/// the default name of its index.
#[derive(Debug, Clone, Copy)]
enum Kind {
    PrimaryKey,
    Unique,
    Exclusion,
}

impl Kind {
    const fn label(self) -> &'static str {
        match self {
            Self::PrimaryKey => "pkey",
            Self::Unique => "key",
            Self::Exclusion => "excl",
        }
    }
}

/// The name of the index that the table constraint `constraint` of `table`
/// creates, if it creates one whose name is known.
pub(super) fn table_constraint_index(table: &str, constraint: &TableConstraint) -> Option<String> {
    match constraint {
        TableConstraint::PrimaryKey(key) => named_index(table, key.name.as_ref(), Kind::PrimaryKey, || {
            index_columns(&key.columns)
        }),
        TableConstraint::Unique(unique) => named_index(table, unique.name.as_ref(), Kind::Unique, || {
            index_columns(&unique.columns)
        }),
        TableConstraint::Exclude(exclude) => named_index(table, exclude.name.as_ref(), Kind::Exclusion, || {
            exclude
                .elements
                .iter()
                .map(|element| column_name(&element.column))
                .collect()
        }),
        _ => None,
    }
}

/// The name of the index that the option `option` of `column`, a column of
/// `table`, creates (`id INT PRIMARY KEY`, `email TEXT UNIQUE`).
pub(super) fn column_option_index(table: &str, column: &ColumnDef, option: &ColumnOptionDef) -> Option<String> {
    let kind = match option.option {
        ColumnOption::PrimaryKey(_) => Kind::PrimaryKey,
        ColumnOption::Unique(_) => Kind::Unique,
        _ => return None,
    };
    named_index(table, option.name.as_ref(), kind, || {
        Some(vec![ObjectKey::from_ident(&column.name).name().to_string()])
    })
}

/// The constraint's own name when it has one, else the default name built from
/// the columns `columns` reads.
fn named_index(
    table: &str,
    constraint: Option<&Ident>,
    kind: Kind,
    columns: impl FnOnce() -> Option<Vec<String>>,
) -> Option<String> {
    match constraint {
        Some(name) => Some(ObjectKey::from_ident(name).name().to_string()),
        None => Some(default_name(table, kind, &columns()?)),
    }
}

/// The names of the plain columns of `columns`; `None` when one is an expression.
fn index_columns(columns: &[IndexColumn]) -> Option<Vec<String>> {
    columns.iter().map(column_name).collect()
}

fn column_name(column: &IndexColumn) -> Option<String> {
    match &column.column.expr {
        Expr::Identifier(ident) => Some(ObjectKey::from_ident(ident).name().to_string()),
        _ => None,
    }
}

/// PostgreSQL's default index name for a constraint of `table` on `columns`.
fn default_name(table: &str, kind: Kind, columns: &[String]) -> String {
    match kind {
        Kind::PrimaryKey => object_name(table, None, kind.label()),
        Kind::Unique | Kind::Exclusion => object_name(table, Some(&column_list(columns)), kind.label()),
    }
}

/// The column names joined with `_`, stopping once the name is longer than an
/// identifier can be.
fn column_list(columns: &[String]) -> String {
    let mut list = String::new();
    for column in columns {
        if !list.is_empty() {
            list.push('_');
        }
        list.push_str(column);
        if list.chars().count() > MAX_IDENTIFIER_LEN {
            break;
        }
    }
    list
}

/// `name1_name2_label` (or `name1_label`), with `name1` and `name2` shortened,
/// the longer one first, until the whole fits an identifier.
fn object_name(name1: &str, name2: Option<&str>, label: &str) -> String {
    let separators = if name2.is_some() { 2 } else { 1 };
    let available = MAX_IDENTIFIER_LEN.saturating_sub(separators + label.chars().count());
    let mut first = name1.chars().count();
    let mut second = name2.map_or(0, |name| name.chars().count());
    while first + second > available {
        if first > second {
            first -= 1;
        } else {
            second -= 1;
        }
    }
    let mut name: String = name1.chars().take(first).collect();
    if let Some(name2) = name2 {
        name.push('_');
        name.extend(name2.chars().take(second));
    }
    name.push('_');
    name.push_str(label);
    name
}

#[cfg(test)]
mod tests {
    use sqlparser::ast::Statement;
    use sqlparser::dialect::PostgreSqlDialect;
    use sqlparser::parser::Parser;

    use super::*;

    fn create_table(sql: &str) -> sqlparser::ast::CreateTable {
        match Parser::parse_sql(&PostgreSqlDialect {}, sql).unwrap().remove(0) {
            Statement::CreateTable(create) => create,
            other => panic!("not a CREATE TABLE: {other}"),
        }
    }

    fn names(table: &str, definition: &str) -> Vec<String> {
        let create = create_table(&format!("CREATE TABLE {table} ({definition})"));
        let table = ObjectKey::from_object_name(&create.name).unwrap();
        let columns = create.columns.iter().flat_map(|column| {
            column
                .options
                .iter()
                .filter_map(|option| column_option_index(table.name(), column, option))
        });
        let constraints = create
            .constraints
            .iter()
            .filter_map(|constraint| table_constraint_index(table.name(), constraint));
        columns.chain(constraints).collect()
    }

    #[test]
    fn indexes_are_named_as_postgresql_names_them() {
        let cases = [
            ("t", "id INT PRIMARY KEY", vec!["t_pkey"]),
            ("t", "id INT, PRIMARY KEY (id)", vec!["t_pkey"]),
            ("t", "id INT, PRIMARY KEY (id, other)", vec!["t_pkey"]),
            ("t", "email TEXT UNIQUE", vec!["t_email_key"]),
            ("t", "a INT, b INT, UNIQUE (a, b)", vec!["t_a_b_key"]),
            ("t", "a INT, b INT, UNIQUE (b, a)", vec!["t_b_a_key"]),
            (
                "Orders",
                "\"Id\" INT PRIMARY KEY, \"Ref\" TEXT UNIQUE",
                vec!["orders_pkey", "orders_Ref_key"],
            ),
            ("t", "id INT CONSTRAINT t_id PRIMARY KEY", vec!["t_id"]),
            ("t", "a INT, CONSTRAINT Custom UNIQUE (a)", vec!["custom"]),
            ("t", "a INT, CONSTRAINT \"Custom\" PRIMARY KEY (a)", vec!["Custom"]),
            (
                "t",
                "a INT, b INT, EXCLUDE USING gist (a WITH =, b WITH &&)",
                vec!["t_a_b_excl"],
            ),
            (
                "t",
                "a INT, CONSTRAINT no_overlap EXCLUDE USING gist (a WITH =)",
                vec!["no_overlap"],
            ),
            ("t", "a INT NOT NULL CHECK (a > 0), b INT REFERENCES o (id)", Vec::new()),
            (
                "t",
                "a INT, CHECK (a > 0), FOREIGN KEY (a) REFERENCES o (id)",
                Vec::new(),
            ),
            ("t", "a INT, EXCLUDE USING gist ((a + 1) WITH =)", Vec::new()),
        ];
        for (table, definition, expected) in cases {
            assert_eq!(names(table, definition), expected, "{table} ({definition})");
        }
    }

    #[test]
    fn long_default_names_are_shortened_the_way_postgresql_shortens_them() {
        let table = "t".repeat(40);
        let column = "c".repeat(40);
        // 63 characters less "_", "_" and "key" leaves 58, shared out by
        // shortening the longer part (equal lengths shorten the second).
        let expected = format!("{}_{}_key", "t".repeat(29), "c".repeat(29));
        assert_eq!(
            names(&table, &format!("{column} INT UNIQUE")),
            std::slice::from_ref(&expected)
        );
        assert_eq!(expected.chars().count(), MAX_IDENTIFIER_LEN);
        let long_table = "t".repeat(70);
        assert_eq!(
            names(&long_table, "id INT PRIMARY KEY"),
            [format!("{}_pkey", "t".repeat(58))]
        );
    }
}
