//! Enum, domain, composite and range types.

use std::collections::BTreeMap;

use tokio_postgres::Row;

use crate::error::InspectError;
use crate::snapshot::fetch::{NOT_VALID, collation_name, function_name, qualified_sql};

use super::super::{CompositeAttribute, DomainCheck, TypeDefinition, TypeObject};
use super::{MULTIRANGE_VERSION, Reader, expression, owned_in_scope};

const TYPE_HEAD: &str = "n.nspname::text AS schema, t.typname::text AS name, \
     pg_get_userbyid(t.typowner)::text AS owner";

fn type_object(row: &Row, definition: TypeDefinition) -> TypeObject {
    TypeObject {
        schema: row.get("schema"),
        name: row.get("name"),
        owner: row.get("owner"),
        definition,
    }
}

impl Reader<'_> {
    pub(super) async fn types(&self) -> Result<Vec<TypeObject>, InspectError> {
        let mut types = self.enums().await?;
        types.extend(self.domains().await?);
        types.extend(self.composites().await?);
        types.extend(self.ranges().await?);
        Ok(types)
    }

    async fn enums(&self) -> Result<Vec<TypeObject>, InspectError> {
        let sql = format!(
            "SELECT {TYPE_HEAD}, \
             ARRAY(SELECT e.enumlabel::text FROM pg_enum e WHERE e.enumtypid = t.oid \
                   ORDER BY e.enumsortorder) AS labels \
             FROM pg_type t JOIN pg_namespace n ON n.oid = t.typnamespace \
             WHERE t.typtype = 'e' AND {}",
            owned_in_scope("pg_type", "t.oid")
        );
        let rows = self.rows("enums", &sql).await?;
        Ok(rows
            .iter()
            .map(|row| {
                type_object(
                    row,
                    TypeDefinition::Enum {
                        labels: row.get("labels"),
                    },
                )
            })
            .collect())
    }

    async fn domains(&self) -> Result<Vec<TypeObject>, InspectError> {
        let sql = format!(
            "SELECT {TYPE_HEAD}, format_type(t.typbasetype, t.typtypmod) AS base_type, \
             {} AS collation, t.typdefaultbin IS NOT NULL AS has_default, pg_get_expr(t.typdefaultbin, 0) AS default_expr, t.typnotnull AS not_null \
             FROM pg_type t \
             JOIN pg_namespace n ON n.oid = t.typnamespace \
             JOIN pg_type bt ON bt.oid = t.typbasetype \
             WHERE t.typtype = 'd' AND {}",
            collation_name("t.typcollation", "bt.typcollation"),
            owned_in_scope("pg_type", "t.oid")
        );
        let rows = self.rows("domains", &sql).await?;
        let mut checks = self.domain_checks().await?;
        rows.iter()
            .map(|row| {
                let definition = TypeDefinition::Domain {
                    base_type: row.get("base_type"),
                    collation: row.get("collation"),
                    default: expression(row, "domains", "has_default", "default_expr")?,
                    not_null: row.get("not_null"),
                    constraints: checks.remove(&(row.get("schema"), row.get("name"))).unwrap_or_default(),
                };
                Ok(type_object(row, definition))
            })
            .collect()
    }

    async fn domain_checks(&self) -> Result<BTreeMap<(String, String), Vec<DomainCheck>>, InspectError> {
        let sql = format!(
            "SELECT n.nspname::text AS schema, t.typname::text AS name, c.conname::text AS constraint_name, \
             pg_get_constraintdef(c.oid) AS definition, c.convalidated AS validated \
             FROM pg_constraint c \
             JOIN pg_type t ON t.oid = c.contypid \
             JOIN pg_namespace n ON n.oid = t.typnamespace \
             WHERE c.contype = 'c' AND t.typtype = 'd' AND {} \
             ORDER BY c.conname",
            owned_in_scope("pg_type", "t.oid")
        );
        let mut checks: BTreeMap<(String, String), Vec<DomainCheck>> = BTreeMap::new();
        for row in &self.rows("domain-checks", &sql).await? {
            let definition: String = row.get("definition");
            checks
                .entry((row.get("schema"), row.get("name")))
                .or_default()
                .push(DomainCheck {
                    name: row.get("constraint_name"),
                    definition: definition.strip_suffix(NOT_VALID).unwrap_or(&definition).to_string(),
                    validated: row.get("validated"),
                });
        }
        Ok(checks)
    }

    async fn composites(&self) -> Result<Vec<TypeObject>, InspectError> {
        let sql = format!(
            "SELECT {TYPE_HEAD}, a.attname::text AS field_name, \
             format_type(a.atttypid, a.atttypmod) AS field_type, {} AS field_collation \
             FROM pg_type t \
             JOIN pg_namespace n ON n.oid = t.typnamespace \
             JOIN pg_class c ON c.oid = t.typrelid AND c.relkind = 'c' \
             LEFT JOIN pg_attribute a ON a.attrelid = c.oid AND a.attnum > 0 AND NOT a.attisdropped \
             LEFT JOIN pg_type ft ON ft.oid = a.atttypid \
             WHERE {} \
             ORDER BY n.nspname, t.typname, a.attnum",
            collation_name("a.attcollation", "ft.typcollation"),
            owned_in_scope("pg_type", "t.oid")
        );
        let mut composites: BTreeMap<(String, String), TypeObject> = BTreeMap::new();
        for row in &self.rows("composites", &sql).await? {
            let composite = composites
                .entry((row.get("schema"), row.get("name")))
                .or_insert_with(|| type_object(row, TypeDefinition::Composite { fields: Vec::new() }));
            let TypeDefinition::Composite { fields } = &mut composite.definition else {
                continue;
            };
            if let Some(name) = row.get::<_, Option<String>>("field_name") {
                fields.push(CompositeAttribute {
                    name,
                    sql_type: row.get("field_type"),
                    collation: row.get("field_collation"),
                });
            }
        }
        Ok(composites.into_values().collect())
    }

    async fn ranges(&self) -> Result<Vec<TypeObject>, InspectError> {
        let multirange_name = if self.version >= MULTIRANGE_VERSION {
            "(SELECT m.typname::text FROM pg_type m WHERE m.oid = r.rngmultitypid)"
        } else {
            "NULL::text"
        };
        let sql = format!(
            "SELECT {TYPE_HEAD}, format_type(r.rngsubtype, NULL) AS subtype, \
             (SELECT {} FROM pg_opclass oc JOIN pg_namespace ocn ON ocn.oid = oc.opcnamespace \
              WHERE oc.oid = r.rngsubopc AND NOT oc.opcdefault) AS opclass, \
             {} AS collation, {} AS canonical, {} AS subtype_diff, {multirange_name} AS multirange_name \
             FROM pg_range r \
             JOIN pg_type t ON t.oid = r.rngtypid \
             JOIN pg_type st ON st.oid = r.rngsubtype \
             JOIN pg_namespace n ON n.oid = t.typnamespace \
             WHERE {}",
            qualified_sql("ocn.nspname", "oc.opcname"),
            collation_name("r.rngcollation", "st.typcollation"),
            function_name("r.rngcanonical"),
            function_name("r.rngsubdiff"),
            owned_in_scope("pg_type", "t.oid")
        );
        let rows = self.rows("ranges", &sql).await?;
        Ok(rows
            .iter()
            .map(|row| {
                let definition = TypeDefinition::Range {
                    subtype: row.get("subtype"),
                    opclass: row.get("opclass"),
                    collation: row.get("collation"),
                    canonical: row.get("canonical"),
                    subtype_diff: row.get("subtype_diff"),
                    multirange_name: row.get("multirange_name"),
                };
                type_object(row, definition)
            })
            .collect())
    }
}
