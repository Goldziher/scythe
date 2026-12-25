//! Functions, triggers, policies and privileges.

use tokio_postgres::Row;

use crate::error::InspectError;
use crate::snapshot::fetch::not_extension_member;

use super::super::{FunctionObject, GrantObject, GrantTarget, Grantee, PolicyCommand, PolicyObject};
use super::super::{RoutineKind, TriggerObject, TriggerState};
use super::{Reader, TRIGGER_PARENT_VERSION, deparsed, expression, in_scope, owned_in_scope};

// Range and multirange types bring constructor functions of their own, which
// depend on the type internally.
pub(super) const NOT_INTERNAL_FUNCTION: &str = "NOT EXISTS (SELECT 1 FROM pg_depend own \
     WHERE own.classid = 'pg_proc'::regclass AND own.objid = p.oid AND own.deptype = 'i')";

// The catalog's role 0 is `PUBLIC`, which the queries return as NULL.
fn grantee(role: Option<String>) -> Grantee {
    role.map_or(Grantee::Public, Grantee::Role)
}

// The quote `line` leaves open, given the one it starts inside. A doubled quote
// closes and reopens.
fn open_quote(line: &str, open: Option<char>) -> Option<char> {
    line.chars().fold(open, |open, c| match open {
        None if c == '\'' || c == '"' => Some(c),
        Some(quote) if c == quote => None,
        _ => open,
    })
}

// `pg_get_functiondef` prints the `SET` clauses in the order they were set, so
// two equal functions could differ. The header's clauses are the first lines
// starting with ` SET ` outside a quoted name or literal, and a value may span
// lines. A body may hold such lines too, so only `settings` clauses are sorted.
fn sort_settings(definition: &str, settings: usize) -> String {
    if settings == 0 {
        return definition.to_string();
    }
    let lines: Vec<&str> = definition.split('\n').collect();
    let mut open = None;
    let start = lines.iter().position(|line| {
        let found = open.is_none() && line.starts_with(" SET ");
        open = open_quote(line, open);
        found
    });
    let Some(start) = start else {
        return definition.to_string();
    };
    let mut clauses: Vec<String> = Vec::new();
    let mut end = start;
    while clauses.len() < settings && end < lines.len() && lines[end].starts_with(" SET ") {
        let mut clause = lines[end].to_string();
        let mut open = open_quote(lines[end], None);
        end += 1;
        while open.is_some() && end < lines.len() {
            clause.push('\n');
            clause.push_str(lines[end]);
            open = open_quote(lines[end], open);
            end += 1;
        }
        clauses.push(clause);
    }
    clauses.sort();
    let mut sorted: Vec<&str> = lines[..start].to_vec();
    sorted.extend(clauses.iter().map(String::as_str));
    sorted.extend(&lines[end..]);
    sorted.join("\n")
}

// What the privilege query finds; `delegated` repeats some of `grants`.
#[derive(Default)]
pub(super) struct Grants {
    pub(super) grants: Vec<GrantObject>,
    pub(super) revocations: Vec<GrantObject>,
    pub(super) delegated: Vec<GrantObject>,
}

fn grant(row: &Row) -> Result<GrantObject, InspectError> {
    let target = match row.get::<_, String>("target").as_str() {
        "schema" => GrantTarget::Schema,
        "r" | "p" => GrantTarget::Table,
        "v" => GrantTarget::View,
        "m" => GrantTarget::MaterializedView,
        "f" => GrantTarget::ForeignTable,
        "S" => GrantTarget::Sequence,
        "function" => GrantTarget::Function,
        "procedure" => GrantTarget::Procedure,
        _ => GrantTarget::Type,
    };
    Ok(GrantObject {
        target,
        schema: row.get("schema"),
        name: row.get("name"),
        signature: deparsed(row, "grants", "signature")?,
        column: row.get("column_name"),
        grantee: grantee(row.get("grantee")),
        privilege: row.get("privilege"),
        grantable: row.get("grantable"),
    })
}

impl Reader<'_> {
    pub(super) async fn functions(&self) -> Result<Vec<FunctionObject>, InspectError> {
        let sql = format!(
            "SELECT n.nspname::text AS schema, p.proname::text AS name, \
             oidvectortypes(p.proargtypes) AS signature, pg_get_function_arguments(p.oid) AS arguments, \
             p.prokind = 'f' AS has_result, pg_get_function_result(p.oid) AS returns, p.prokind = 'p' AS is_procedure, \
             pg_get_userbyid(p.proowner)::text AS owner, l.lanname::text AS language, \
             p.prosecdef AS security_definer, coalesce(p.proconfig, ARRAY[]::text[]) AS config, \
             pg_get_functiondef(p.oid) AS definition \
             FROM pg_proc p \
             JOIN pg_namespace n ON n.oid = p.pronamespace \
             JOIN pg_language l ON l.oid = p.prolang \
             WHERE p.prokind IN ('f', 'p') AND {NOT_INTERNAL_FUNCTION} AND {}",
            owned_in_scope("pg_proc", "p.oid")
        );
        let rows = self.rows("functions", &sql).await?;
        rows.iter()
            .map(|row| {
                let mut config: Vec<String> = row.get("config");
                config.sort();
                let settings = config.len();
                Ok(FunctionObject {
                    schema: row.get("schema"),
                    name: row.get("name"),
                    signature: deparsed(row, "functions", "signature")?,
                    arguments: deparsed(row, "functions", "arguments")?,
                    returns: expression(row, "functions", "has_result", "returns")?,
                    kind: if row.get("is_procedure") {
                        RoutineKind::Procedure
                    } else {
                        RoutineKind::Function
                    },
                    owner: row.get("owner"),
                    language: row.get("language"),
                    security_definer: row.get("security_definer"),
                    config,
                    definition: sort_settings(deparsed(row, "functions", "definition")?.trim(), settings),
                })
            })
            .collect()
    }

    pub(super) async fn triggers(&self) -> Result<Vec<TriggerObject>, InspectError> {
        let not_cloned = if self.version >= TRIGGER_PARENT_VERSION {
            "t.tgparentid = 0"
        } else {
            "true"
        };
        let sql = format!(
            "SELECT n.nspname::text AS schema, c.relname::text AS table_name, t.tgname::text AS name, \
             t.tgenabled::text AS state, pg_get_triggerdef(t.oid) AS definition \
             FROM pg_trigger t \
             JOIN pg_class c ON c.oid = t.tgrelid \
             JOIN pg_namespace n ON n.oid = c.relnamespace \
             WHERE NOT t.tgisinternal AND {not_cloned} AND {} AND {}",
            owned_in_scope("pg_class", "c.oid"),
            not_extension_member("pg_trigger", "t.oid")
        );
        let rows = self.rows("triggers", &sql).await?;
        rows.iter()
            .map(|row| {
                Ok(TriggerObject {
                    schema: row.get("schema"),
                    table: row.get("table_name"),
                    name: row.get("name"),
                    state: match row.get::<_, String>("state").as_str() {
                        "D" => TriggerState::Disabled,
                        "R" => TriggerState::Replica,
                        "A" => TriggerState::Always,
                        _ => TriggerState::Origin,
                    },
                    definition: deparsed(row, "triggers", "definition")?,
                })
            })
            .collect()
    }

    pub(super) async fn policies(&self) -> Result<Vec<PolicyObject>, InspectError> {
        let sql = format!(
            "SELECT n.nspname::text AS schema, c.relname::text AS table_name, p.polname::text AS name, \
             p.polqual IS NOT NULL AS has_using, p.polwithcheck IS NOT NULL AS has_check, \
             p.polpermissive AS permissive, p.polcmd::text AS command, \
             ARRAY(SELECT CASE WHEN r <> 0 THEN pg_get_userbyid(r)::text END \
                   FROM unnest(p.polroles) r) AS roles, \
             pg_get_expr(p.polqual, p.polrelid) AS using_expr, \
             pg_get_expr(p.polwithcheck, p.polrelid) AS check_expr \
             FROM pg_policy p \
             JOIN pg_class c ON c.oid = p.polrelid \
             JOIN pg_namespace n ON n.oid = c.relnamespace \
             WHERE {}",
            owned_in_scope("pg_class", "c.oid")
        );
        let rows = self.rows("policies", &sql).await?;
        rows.iter()
            .map(|row| {
                let roles: Vec<Option<String>> = row.get("roles");
                let mut roles: Vec<Grantee> = roles.into_iter().map(grantee).collect();
                roles.sort();
                Ok(PolicyObject {
                    schema: row.get("schema"),
                    table: row.get("table_name"),
                    name: row.get("name"),
                    permissive: row.get("permissive"),
                    command: match row.get::<_, String>("command").as_str() {
                        "r" => PolicyCommand::Select,
                        "a" => PolicyCommand::Insert,
                        "w" => PolicyCommand::Update,
                        "d" => PolicyCommand::Delete,
                        _ => PolicyCommand::All,
                    },
                    roles,
                    using: expression(row, "policies", "has_using", "using_expr")?,
                    with_check: expression(row, "policies", "has_check", "check_expr")?,
                })
            })
            .collect()
    }

    pub(super) async fn grants(&self) -> Result<Grants, InspectError> {
        // An object with a NULL ACL has the built-in privileges `acldefault`
        // names; columns have none. Grants by several grantors are one.
        let relation_scope = owned_in_scope("pg_class", "c.oid");
        let sql = format!(
            "WITH object(target, schema, name, signature, column_name, owner, letter, acl) AS ( \
                 SELECT 'schema', n.nspname::text, n.nspname::text, '', '', n.nspowner, 'n'::\"char\", \
                        coalesce(n.nspacl, acldefault('n', n.nspowner)) \
                 FROM pg_namespace n WHERE {schema_scope} \
                 UNION ALL \
                 SELECT c.relkind::text, n.nspname::text, c.relname::text, '', '', c.relowner, \
                        (CASE WHEN c.relkind = 'S' THEN 's' ELSE 'r' END)::\"char\", \
                        coalesce(c.relacl, acldefault( \
                            (CASE WHEN c.relkind = 'S' THEN 's' ELSE 'r' END)::\"char\", c.relowner)) \
                 FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace \
                 WHERE c.relkind IN ('r', 'p', 'v', 'm', 'f', 'S') AND {relation_scope} \
                 UNION ALL \
                 SELECT c.relkind::text, n.nspname::text, c.relname::text, '', a.attname::text, c.relowner, NULL, a.attacl \
                 FROM pg_attribute a \
                 JOIN pg_class c ON c.oid = a.attrelid \
                 JOIN pg_namespace n ON n.oid = c.relnamespace \
                 WHERE c.relkind IN ('r', 'p', 'v', 'm', 'f') AND a.attnum > 0 AND NOT a.attisdropped \
                   AND a.attacl IS NOT NULL AND {relation_scope} \
                 UNION ALL \
                 SELECT CASE WHEN p.prokind = 'p' THEN 'procedure' ELSE 'function' END, n.nspname::text, \
                        p.proname::text, oidvectortypes(p.proargtypes), '', p.proowner, 'f'::\"char\", \
                        coalesce(p.proacl, acldefault('f', p.proowner)) \
                 FROM pg_proc p JOIN pg_namespace n ON n.oid = p.pronamespace \
                 WHERE p.prokind IN ('f', 'p') AND {NOT_INTERNAL_FUNCTION} AND {routine_scope} \
                 UNION ALL \
                 SELECT 'type', n.nspname::text, t.typname::text, '', '', t.typowner, 'T'::\"char\", \
                        coalesce(t.typacl, acldefault('T', t.typowner)) \
                 FROM pg_type t JOIN pg_namespace n ON n.oid = t.typnamespace \
                 LEFT JOIN pg_class rc ON rc.oid = t.typrelid \
                 WHERE (t.typtype IN ('e', 'd', 'r') OR (t.typtype = 'c' AND rc.relkind = 'c')) AND {type_scope} \
             ) \
             SELECT o.target, o.schema, o.name, o.signature, o.column_name, \
                    CASE WHEN x.grantee <> 0 THEN pg_get_userbyid(x.grantee)::text END AS grantee, \
                    x.privilege_type AS privilege, bool_or(x.is_grantable) AS grantable, false AS revoked, \
                    bool_or(x.grantor <> o.owner) AS delegated \
             FROM object o CROSS JOIN LATERAL aclexplode(o.acl) x \
             WHERE x.grantee <> o.owner \
             GROUP BY 1, 2, 3, 4, 5, 6, 7 \
             UNION ALL \
             SELECT o.target, o.schema, o.name, o.signature, o.column_name, \
                    pg_get_userbyid(o.owner)::text, x.privilege_type, false, true, false \
             FROM object o CROSS JOIN LATERAL aclexplode(acldefault(o.letter, o.owner)) x \
             WHERE o.letter IS NOT NULL AND x.grantee = o.owner \
               AND NOT EXISTS (SELECT 1 FROM aclexplode(o.acl) held \
                               WHERE held.grantee = o.owner AND held.privilege_type = x.privilege_type)",
            schema_scope = format_args!("{} AND {}", in_scope(), not_extension_member("pg_namespace", "n.oid")),
            routine_scope = owned_in_scope("pg_proc", "p.oid"),
            type_scope = owned_in_scope("pg_type", "t.oid"),
        );
        let rows = self.rows("grants", &sql).await?;
        let mut out = Grants::default();
        for row in &rows {
            if row.get("delegated") {
                out.delegated.push(grant(row)?);
            }
            let list = if row.get("revoked") {
                &mut out.revocations
            } else {
                &mut out.grants
            };
            list.push(grant(row)?);
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::sort_settings;

    #[test]
    fn should_order_set_clauses_and_leave_the_body_alone() {
        let definition = "CREATE FUNCTION f()\n SET work_mem TO '4MB'\n SET app.note TO 'two\n SET lines'\n\
                          AS $$\n SET b TO 1\n SET a TO 2\n$$";
        assert_eq!(
            sort_settings(definition, 2),
            "CREATE FUNCTION f()\n SET app.note TO 'two\n SET lines'\n SET work_mem TO '4MB'\n\
             AS $$\n SET b TO 1\n SET a TO 2\n$$"
        );
    }

    #[test]
    fn should_find_the_header_past_quotes_in_names_and_literals() {
        let definition = "CREATE FUNCTION s.\"f'\"(a text DEFAULT 'x\n SET y')\n SET work_mem TO '4MB'\n \
                          SET lock_timeout TO '1s'\nAS $$\n -- it's\n SET b = 2\n SET a = 1\n$$";
        assert_eq!(
            sort_settings(definition, 2),
            "CREATE FUNCTION s.\"f'\"(a text DEFAULT 'x\n SET y')\n SET lock_timeout TO '1s'\n \
             SET work_mem TO '4MB'\nAS $$\n -- it's\n SET b = 2\n SET a = 1\n$$"
        );
    }

    #[test]
    fn should_leave_the_body_of_a_function_without_settings_alone() {
        let definition = "CREATE FUNCTION f()\n RETURNS void\n LANGUAGE plpgsql\nAS $function$\nBEGIN\n \
                          SET LOCAL app.mode = 'second';\n SET LOCAL app.mode = 'first';\nEND $function$";
        assert_eq!(sort_settings(definition, 0), definition);
    }

    #[test]
    fn should_sort_no_more_clauses_than_the_function_has_settings() {
        let definition = "CREATE FUNCTION f()\n SET work_mem TO '4MB'\nBEGIN ATOMIC\n UPDATE t\n SET b = 1,\n a = 2;\n\
                          END";
        assert_eq!(sort_settings(definition, 1), definition);
        let adjacent = "CREATE FUNCTION f()\n SET work_mem TO '4MB'\n SET a = 1";
        assert_eq!(sort_settings(adjacent, 1), adjacent);
    }
}
