//! The `CHECK (col IS NOT NULL)` constraints the file added, which let `SET NOT
//! NULL` skip its table scan once they are validated.

use std::ops::ControlFlow;

use sqlparser::ast::{BinaryOperator, CheckConstraint, Expr, Ident, Visit, Visitor};

use super::super::names::{ObjectKey, QualifiedName};
use super::{At, ColumnChange, Facts, Lifetime};

/// A `CHECK` constraint whose expression is false for a row where one of
/// `columns` is `NULL`, which lets `SET NOT NULL` skip its table scan once the
/// constraint is validated (PostgreSQL 12 and later).
#[derive(Debug, Clone)]
pub(super) struct NotNullCheck {
    pub(super) table: QualifiedName,
    /// The constraint's name, case-folded; `None` for an unnamed one.
    pub(super) name: Option<String>,
    /// The case-folded names of the columns the check proves non-null.
    pub(super) columns: Vec<String>,
    /// The case-folded names of every column the expression refers to (the
    /// columns it proves non-null included). PostgreSQL drops the constraint
    /// when any of them is dropped.
    pub(super) referenced: Vec<String>,
    /// The constraint was added valid or has been validated since.
    pub(super) validated: bool,
    pub(super) life: Lifetime,
}

impl NotNullCheck {
    /// The check once its column `from` is named `to`, holding from `life`.
    pub(super) fn with_renamed_column(&self, from: &str, to: &str, life: Lifetime) -> Self {
        let rename = |names: &[String]| -> Vec<String> {
            names
                .iter()
                .map(|column| if column == from { to.to_string() } else { column.clone() })
                .collect()
        };
        Self {
            columns: rename(&self.columns),
            referenced: rename(&self.referenced),
            life,
            ..self.clone()
        }
    }
}

impl Facts {
    pub(super) fn push_not_null_check(
        &mut self,
        at: &At<'_>,
        table: QualifiedName,
        check: &CheckConstraint,
        not_valid: bool,
    ) {
        let columns = not_null_columns(&check.expr);
        if columns.is_empty() {
            return;
        }
        self.not_null_checks.push(NotNullCheck {
            table,
            name: check
                .name
                .as_ref()
                .map(|name| ObjectKey::from_ident(name).name().to_string()),
            columns,
            referenced: referenced_columns(&check.expr),
            validated: !not_valid && check.enforced != Some(false),
            life: Lifetime::new(at),
        });
    }

    /// The checks named `name` that hold at `at` on `table`.
    fn matching_checks<'a>(
        &'a mut self,
        at: &'a At<'_>,
        table: &'a ObjectKey,
        name: &'a ObjectKey,
    ) -> impl Iterator<Item = &'a mut NotNullCheck> {
        self.not_null_checks.iter_mut().filter(move |check| {
            check.name.as_deref() == Some(name.name())
                && check.life.visible_at(at.index, at.section)
                && at.path.refers_to(table, &check.table)
        })
    }

    /// `VALIDATE CONSTRAINT name`: the check of that name is a validated one from
    /// the next statement on.
    pub(super) fn validate_not_null_check(&mut self, at: &At<'_>, table: &ObjectKey, name: &Ident) {
        let name = ObjectKey::from_ident(name);
        let validated: Vec<NotNullCheck> = self
            .matching_checks(at, table, &name)
            .filter(|check| !check.validated)
            .map(|check| NotNullCheck {
                validated: true,
                life: Lifetime::new(at),
                ..check.clone()
            })
            .collect();
        self.not_null_checks.extend(validated);
    }

    /// `DROP CONSTRAINT name`: the check of that name no longer proves anything.
    pub(super) fn drop_not_null_check(&mut self, at: &At<'_>, table: &ObjectKey, name: &Ident) {
        let name = ObjectKey::from_ident(name);
        for check in self.matching_checks(at, table, &name) {
            check.life.remove(at.index);
        }
    }

    /// Whether a validated check, that the same statement does not drop (the
    /// names in `dropped`), proves `column` of `table` is never `NULL` at `at`.
    pub(in super::super) fn proves_not_null(
        &self,
        at: &At<'_>,
        table: &ObjectKey,
        column: &Ident,
        dropped: &[Ident],
    ) -> bool {
        let column = ObjectKey::from_ident(column);
        let dropped: Vec<ObjectKey> = dropped.iter().map(ObjectKey::from_ident).collect();
        self.not_null_checks.iter().any(|check| {
            check.validated
                && check.life.visible_at(at.index, at.section)
                && at.path.refers_to(table, &check.table)
                && check.columns.iter().any(|name| name == column.name())
                && !dropped.iter().any(|name| check.name.as_deref() == Some(name.name()))
        })
    }

    /// PostgreSQL drops the table constraints that involve a dropped column, so a
    /// `CHECK` that refers to `name` of `table` (whether or not it is the column
    /// the check proves non-null) no longer holds; a renamed column keeps the
    /// check under its new name.
    pub(super) fn change_not_null_checks(
        &mut self,
        at: &At<'_>,
        table: &ObjectKey,
        name: &ObjectKey,
        change: &ColumnChange,
    ) {
        let mut renamed = Vec::new();
        for check in &mut self.not_null_checks {
            let refers_to_column = check.referenced.iter().any(|column| column == name.name());
            if !refers_to_column
                || !check.life.visible_at(at.index, at.section)
                || !at.path.refers_to(table, &check.table)
            {
                continue;
            }
            match change {
                ColumnChange::Drop => check.life.remove(at.index),
                ColumnChange::Rename(new_name) => {
                    check.life.remove(at.index);
                    renamed.push(check.with_renamed_column(name.name(), new_name, Lifetime::new(at)));
                }
                ColumnChange::Retype(_) => {}
            }
        }
        self.not_null_checks.extend(renamed);
    }
}

/// The columns `expr` is false for when they are `NULL`: those of an `IS NOT
/// NULL` test, also under parentheses and as an operand of `AND`.
fn not_null_columns(expr: &Expr) -> Vec<String> {
    match expr {
        Expr::Nested(inner) => not_null_columns(inner),
        Expr::BinaryOp {
            left,
            op: BinaryOperator::And,
            right,
        } => {
            let mut columns = not_null_columns(left);
            columns.extend(not_null_columns(right));
            columns
        }
        Expr::IsNotNull(inner) => match unparenthesized(inner) {
            Expr::Identifier(column) => vec![ObjectKey::from_ident(column).name().to_string()],
            _ => Vec::new(),
        },
        _ => Vec::new(),
    }
}

/// The case-folded names of the columns `expr` refers to, in source order,
/// without repeats. A qualified reference (`t.col`) counts by its last part.
fn referenced_columns(expr: &Expr) -> Vec<String> {
    struct Columns(Vec<String>);

    impl Visitor for Columns {
        type Break = ();

        fn pre_visit_expr(&mut self, expr: &Expr) -> ControlFlow<Self::Break> {
            let column = match expr {
                Expr::Identifier(column) => Some(column),
                Expr::CompoundIdentifier(parts) => parts.last(),
                _ => None,
            };
            if let Some(column) = column {
                let name = ObjectKey::from_ident(column).name().to_string();
                if !self.0.contains(&name) {
                    self.0.push(name);
                }
            }
            ControlFlow::Continue(())
        }
    }

    let mut columns = Columns(Vec::new());
    let _ = expr.visit(&mut columns);
    columns.0
}

fn unparenthesized(expr: &Expr) -> &Expr {
    match expr {
        Expr::Nested(inner) => unparenthesized(inner),
        other => other,
    }
}
