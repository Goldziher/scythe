//! Matcher `"add_exclusion_constraint"` — SC-MIG37 add-exclusion-constraint.
//!
//! Takes no `matcher_args`. Fires on `ALTER TABLE t ADD CONSTRAINT ... EXCLUDE
//! ...`, emitting one hit per added exclusion constraint. Bindings: `table`.
//!
//! A table the file created earlier and has put no rows into is exempt: the
//! index build scans nothing.
//!
//! Migration-safety motivation: an exclusion constraint is enforced by an
//! index that `ADD CONSTRAINT` builds while holding an `ACCESS EXCLUSIVE`
//! lock, and unlike `UNIQUE` and `PRIMARY KEY` there is no `USING INDEX` form
//! that attaches an index built `CONCURRENTLY` beforehand. Reads and writes
//! wait for the whole build.

use sqlparser::ast::{AlterTableOperation, Statement, TableConstraint};

use crate::audit::registry::MatcherHit;
use crate::types::LintContext;

pub fn match_add_exclusion_constraint(ctx: &LintContext<'_>, _args: &toml::Table) -> Vec<MatcherHit> {
    let Statement::AlterTable(alter) = ctx.stmt else {
        return Vec::new();
    };
    if ctx.file.empty_table_created_earlier(&alter.name) {
        return Vec::new();
    }
    let table = alter.name.to_string();
    alter
        .operations
        .iter()
        .filter(|operation| {
            matches!(
                operation,
                AlterTableOperation::AddConstraint {
                    constraint: TableConstraint::Exclude(_),
                    ..
                }
            )
        })
        .map(|_| MatcherHit::with_binding("table", table.clone()))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audit::file_context::MigrationTransaction;
    use crate::audit::matchers::test_support::run_last;

    fn tables(sql: &str) -> Vec<String> {
        run_last(match_add_exclusion_constraint, sql, MigrationTransaction::Disabled)
            .into_iter()
            .map(|hit| hit.bindings["table"].clone())
            .collect()
    }

    #[test]
    fn fires_once_per_added_exclusion_constraint() {
        let cases: [(&str, usize); 5] = [
            (
                "ALTER TABLE bookings ADD CONSTRAINT bookings_range_excl EXCLUDE USING gist (during WITH &&);",
                1,
            ),
            ("ALTER TABLE bookings ADD EXCLUDE USING gist (during WITH &&);", 1),
            (
                "ALTER TABLE bookings ADD CONSTRAINT r EXCLUDE USING gist (room WITH =, during WITH &&) WHERE (active);",
                1,
            ),
            (
                "ALTER TABLE bookings ADD CONSTRAINT a EXCLUDE USING gist (during WITH &&), \
                 ADD CONSTRAINT b EXCLUDE USING gist (room WITH =);",
                2,
            ),
            (
                "ALTER TABLE bookings ADD COLUMN note text, ADD CONSTRAINT r EXCLUDE USING gist (during WITH &&);",
                1,
            ),
        ];
        for (sql, count) in cases {
            assert_eq!(tables(sql), vec!["bookings".to_string(); count], "{sql}");
        }
    }

    #[test]
    fn silent_on_other_constraints_and_statements() {
        let cases = [
            "ALTER TABLE bookings ADD CONSTRAINT b_key UNIQUE (room);",
            "ALTER TABLE bookings ADD CONSTRAINT b_chk CHECK (room > 0);",
            "ALTER TABLE bookings DROP CONSTRAINT b_key;",
            "CREATE TABLE bookings (during tstzrange, EXCLUDE USING gist (during WITH &&));",
        ];
        for sql in cases {
            assert!(tables(sql).is_empty(), "{sql}");
        }
    }

    #[test]
    fn exempts_only_an_empty_table_the_file_created() {
        let alter = "ALTER TABLE bookings ADD CONSTRAINT r EXCLUDE USING gist (during WITH &&);";
        let empty = format!("CREATE TABLE bookings (during tstzrange);\n{alter}");
        let filled =
            format!("CREATE TABLE bookings (during tstzrange);\nINSERT INTO bookings VALUES ('empty');\n{alter}");
        assert!(tables(&empty).is_empty());
        assert_eq!(tables(&filled), ["bookings"]);
    }
}
