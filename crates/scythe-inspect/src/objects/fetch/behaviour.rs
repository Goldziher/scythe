//! Functions, triggers, policies and privileges.

use tokio_postgres::Row;

use crate::error::InspectError;
use crate::snapshot::fetch::not_extension_member;

use super::super::{FunctionObject, GrantObject, GrantTarget, PolicyCommand, PolicyObject};
use super::super::{RoutineKind, TriggerObject, TriggerState};
use super::{Reader, TRIGGER_PARENT_VERSION, deparsed, in_scope, owned_in_scope};

// Range and multirange types bring constructor functions of their own, which
// depend on the type internally.
pub(super) const NOT_INTERNAL_FUNCTION: &str = "NOT EXISTS (SELECT 1 FROM pg_depend own \
     WHERE own.classid = 'pg_proc'::regclass AND own.objid = p.oid AND own.deptype = 'i')";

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
        arguments: deparsed(row, "grants", "arguments")?,
        column: row.get("column_name"),
        grantee: row.get("grantee"),
        privilege: row.get("privilege"),
        grantable: row.get("grantable"),
    })
}

impl Reader<'_> {
    pub(super) async fn functions(&self) -> Result<Vec<FunctionObject>, InspectError> {
        let sql = format!(
            "SELECT n.nspname::text AS schema, p.proname::text AS name, \
             pg_get_function_identity_arguments(p.oid) AS arguments, \
             oidvectortypes(p.proargtypes) AS signature, p.prokind = 'p' AS is_procedure, \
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
                Ok(FunctionObject {
                    schema: row.get("schema"),
                    name: row.get("name"),
                    arguments: deparsed(row, "functions", "arguments")?,
                    signature: deparsed(row, "functions", "signature")?,
                    kind: if row.get("is_procedure") {
                        RoutineKind::Procedure
                    } else {
                        RoutineKind::Function
                    },
                    owner: row.get("owner"),
                    language: row.get("language"),
                    security_definer: row.get("security_definer"),
                    config,
                    definition: deparsed(row, "functions", "definition")?.trim().to_string(),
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
             p.polpermissive AS permissive, p.polcmd::text AS command, \
             ARRAY(SELECT CASE WHEN r = 0 THEN 'PUBLIC' ELSE pg_get_userbyid(r)::text END \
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
        Ok(rows
            .iter()
            .map(|row| {
                let mut roles: Vec<String> = row.get("roles");
                roles.sort();
                PolicyObject {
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
                    using: row.get("using_expr"),
                    with_check: row.get("check_expr"),
                }
            })
            .collect())
    }

    pub(super) async fn grants(&self) -> Result<Vec<GrantObject>, InspectError> {
        // An object with a NULL ACL has the built-in privileges `acldefault`
        // names; columns have none. Grants by several grantors are one.
        let relation_scope = owned_in_scope("pg_class", "c.oid");
        let sql = format!(
            "WITH object(target, schema, name, arguments, column_name, owner, acl) AS ( \
                 SELECT 'schema', n.nspname::text, n.nspname::text, '', '', n.nspowner, \
                        coalesce(n.nspacl, acldefault('n', n.nspowner)) \
                 FROM pg_namespace n WHERE {schema_scope} \
                 UNION ALL \
                 SELECT c.relkind::text, n.nspname::text, c.relname::text, '', '', c.relowner, \
                        coalesce(c.relacl, acldefault( \
                            (CASE WHEN c.relkind = 'S' THEN 's' ELSE 'r' END)::\"char\", c.relowner)) \
                 FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace \
                 WHERE c.relkind IN ('r', 'p', 'v', 'm', 'f', 'S') AND {relation_scope} \
                 UNION ALL \
                 SELECT c.relkind::text, n.nspname::text, c.relname::text, '', a.attname::text, c.relowner, a.attacl \
                 FROM pg_attribute a \
                 JOIN pg_class c ON c.oid = a.attrelid \
                 JOIN pg_namespace n ON n.oid = c.relnamespace \
                 WHERE c.relkind IN ('r', 'p', 'v', 'm', 'f') AND a.attnum > 0 AND NOT a.attisdropped \
                   AND a.attacl IS NOT NULL AND {relation_scope} \
                 UNION ALL \
                 SELECT CASE WHEN p.prokind = 'p' THEN 'procedure' ELSE 'function' END, n.nspname::text, \
                        p.proname::text, pg_get_function_identity_arguments(p.oid), '', p.proowner, \
                        coalesce(p.proacl, acldefault('f', p.proowner)) \
                 FROM pg_proc p JOIN pg_namespace n ON n.oid = p.pronamespace \
                 WHERE p.prokind IN ('f', 'p') AND {NOT_INTERNAL_FUNCTION} AND {routine_scope} \
                 UNION ALL \
                 SELECT 'type', n.nspname::text, t.typname::text, '', '', t.typowner, \
                        coalesce(t.typacl, acldefault('T', t.typowner)) \
                 FROM pg_type t JOIN pg_namespace n ON n.oid = t.typnamespace \
                 LEFT JOIN pg_class rc ON rc.oid = t.typrelid \
                 WHERE (t.typtype IN ('e', 'd', 'r') OR (t.typtype = 'c' AND rc.relkind = 'c')) AND {type_scope} \
             ) \
             SELECT o.target, o.schema, o.name, o.arguments, o.column_name, \
                    CASE WHEN x.grantee = 0 THEN 'PUBLIC' ELSE pg_get_userbyid(x.grantee)::text END AS grantee, \
                    x.privilege_type AS privilege, bool_or(x.is_grantable) AS grantable \
             FROM object o CROSS JOIN LATERAL aclexplode(o.acl) x \
             WHERE x.grantee <> o.owner \
             GROUP BY 1, 2, 3, 4, 5, 6, 7",
            schema_scope = format_args!("{} AND {}", in_scope(), not_extension_member("pg_namespace", "n.oid")),
            routine_scope = owned_in_scope("pg_proc", "p.oid"),
            type_scope = owned_in_scope("pg_type", "t.oid"),
        );
        let rows = self.rows("grants", &sql).await?;
        rows.iter().map(grant).collect()
    }
}
