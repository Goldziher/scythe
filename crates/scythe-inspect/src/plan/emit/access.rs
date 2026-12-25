//! Owners, privileges and comments, and what a new object gets back of them.

use std::collections::BTreeSet;

use crate::objects::{
    FunctionObject, GrantObject, GrantTarget, Grantee, ObjectCatalog, ObjectKind, ObjectRef, TypeDefinition,
};

use super::super::change::{ChangeDetail, Operation, Sides};
use super::super::diff::access::grant_holder;
use super::super::diff::object_ref;
use super::super::format::Phase;
use super::routines::{find_function, routine_name, routine_word, view_word};
use super::sql::{dollar_quoted, ident, literal, qualified, role};
use super::types::type_word;
use super::{Emitter, Role};

// Privilege names are written as keywords, so only known ones are.
const PRIVILEGES: [&str; 11] = [
    "SELECT",
    "INSERT",
    "UPDATE",
    "DELETE",
    "TRUNCATE",
    "REFERENCES",
    "TRIGGER",
    "EXECUTE",
    "USAGE",
    "CREATE",
    "MAINTAIN",
];

const DELEGATED: &str = "revoke of a grant another role made";
const DELEGATED_REBUILD: &str = "recreation of an object with a grant another role made";

// How the statements about one owned object name it.
struct Named {
    // `TABLE`, `FUNCTION` and so on, as `ALTER ... OWNER TO` takes it.
    word: &'static str,
    name: String,
    // As `GRANT ... ON` takes it: views are tables there.
    grant_word: &'static str,
    // The catalog that holds the ACL, its owner and ACL columns, the letter
    // `acldefault` knows it by and the cast that finds the row.
    catalog: (&'static str, &'static str, &'static str, char, &'static str),
}

const RELATION: (&str, &str, &str, char, &str) = ("pg_class", "relowner", "relacl", 'r', "regclass");

fn named(catalog: &ObjectCatalog, object: &ObjectRef) -> Option<Named> {
    let name = qualified(&object.schema, &object.name);
    let relation = |word, grant_word| {
        Some(Named {
            word,
            name: name.clone(),
            grant_word,
            catalog: RELATION,
        })
    };
    match object.kind {
        ObjectKind::Table => relation("TABLE", "TABLE"),
        ObjectKind::View => {
            let view = catalog
                .views
                .iter()
                .find(|v| v.schema == object.schema && v.name == object.name)?;
            relation(view_word(view), "TABLE")
        }
        ObjectKind::Sequence => Some(Named {
            word: "SEQUENCE",
            name,
            grant_word: "SEQUENCE",
            catalog: ("pg_class", "relowner", "relacl", 's', "regclass"),
        }),
        ObjectKind::Schema => Some(Named {
            word: "SCHEMA",
            name: ident(&object.name),
            grant_word: "SCHEMA",
            catalog: ("pg_namespace", "nspowner", "nspacl", 'n', "regnamespace"),
        }),
        ObjectKind::Type => {
            let item = catalog
                .types
                .iter()
                .find(|t| t.schema == object.schema && t.name == object.name)?;
            Some(Named {
                word: type_word(item),
                name,
                grant_word: type_word(item),
                catalog: ("pg_type", "typowner", "typacl", 'T', "regtype"),
            })
        }
        ObjectKind::Function => {
            let function = find_function(catalog, object)?;
            Some(Named {
                word: routine_word(function),
                name: routine_name(function),
                grant_word: routine_word(function),
                catalog: ("pg_proc", "proowner", "proacl", 'f', "regprocedure"),
            })
        }
        _ => None,
    }
}

// Whatever the server gave a new object to others, default privileges
// included, which only it knows.
fn revoke_all(named: &Named) -> String {
    let (catalog, owner, acl, letter, cast) = named.catalog;
    let statement = format!("REVOKE ALL ON {} {} FROM ", named.grant_word, named.name);
    let body = format!(
        " DECLARE held record; BEGIN FOR held IN SELECT DISTINCT x.grantee FROM pg_catalog.{catalog} o, \
         LATERAL pg_catalog.aclexplode(coalesce(o.{acl}, pg_catalog.acldefault('{letter}', o.{owner}))) x \
         WHERE o.oid = {}::pg_catalog.{cast} AND x.grantee <> o.{owner} LOOP \
         EXECUTE {} || CASE WHEN held.grantee = 0 THEN 'PUBLIC' \
         ELSE pg_catalog.quote_ident(pg_catalog.pg_get_userbyid(held.grantee)) END; END LOOP; END ",
        literal(&named.name),
        literal(&statement)
    );
    format!("DO {}", dollar_quoted(&body))
}

// A privilege every new object of its kind has.
fn built_in(grant: &GrantObject) -> bool {
    grant.grantee == Grantee::Public
        && !grant.grantable
        && matches!(
            (grant.target, grant.privilege.as_str()),
            (GrantTarget::Function | GrantTarget::Procedure, "EXECUTE") | (GrantTarget::Type, "USAGE")
        )
}

fn public_execute(catalog: &ObjectCatalog, object: &ObjectRef) -> bool {
    catalog
        .grants
        .iter()
        .any(|g| g.grantee == Grantee::Public && grant_holder(g) == *object)
}

fn comment_target(catalog: &ObjectCatalog, object: &ObjectRef) -> Option<String> {
    let ObjectRef {
        kind,
        schema,
        name,
        member,
    } = object;
    let full = qualified(schema, name);
    let on_table = |word: &str| Some(format!("{word} {} ON {full}", ident(member)));
    match kind {
        ObjectKind::Schema => Some(format!("SCHEMA {}", ident(name))),
        ObjectKind::Extension => Some(format!("EXTENSION {}", ident(name))),
        ObjectKind::Sequence => Some(format!("SEQUENCE {full}")),
        ObjectKind::Table => Some(format!("TABLE {full}")),
        ObjectKind::Index => Some(format!("INDEX {full}")),
        ObjectKind::Column => Some(format!("COLUMN {full}.{}", ident(member))),
        ObjectKind::Constraint => on_table("CONSTRAINT"),
        ObjectKind::Policy => on_table("POLICY"),
        ObjectKind::Trigger => on_table("TRIGGER"),
        ObjectKind::Type => {
            let item = catalog.types.iter().find(|t| t.schema == *schema && t.name == *name)?;
            Some(match &item.definition {
                _ if member.is_empty() => format!("{} {full}", type_word(item)),
                TypeDefinition::Domain { .. } => format!("CONSTRAINT {} ON DOMAIN {full}", ident(member)),
                _ => format!("COLUMN {full}.{}", ident(member)),
            })
        }
        ObjectKind::View | ObjectKind::Function => {
            let named = named(catalog, object)?;
            Some(format!("{} {}", named.word, named.name))
        }
    }
}

// Whether `object`, or what it is part of, was just created.
fn part_of_new(fresh: &BTreeSet<ObjectRef>, rebuilt: &BTreeSet<ObjectRef>, object: &ObjectRef) -> bool {
    if fresh.contains(object) || rebuilt.contains(object) {
        return true;
    }
    let of = |kind| object_ref(kind, &object.schema, &object.name, "");
    match object.kind {
        ObjectKind::Column => fresh.contains(&of(ObjectKind::Table)) || fresh.contains(&of(ObjectKind::View)),
        ObjectKind::Type => fresh.contains(&of(ObjectKind::Type)),
        _ => false,
    }
}

impl Emitter<'_> {
    fn is_new(&self, object: &ObjectRef) -> bool {
        part_of_new(&self.fresh, &self.rebuild.objects, object)
    }

    pub(super) fn restore_and_annotate(&mut self) {
        for object in self.fresh.clone() {
            if self.rebuild.objects.contains(&object) {
                self.restore_owner(&object);
            }
            self.restore_privileges(&object);
        }
        let changes = self.changes;
        for change in changes {
            let object = &change.object;
            match &change.detail {
                ChangeDetail::Owner(sides) if !self.rebuild.objects.contains(object) => {
                    self.change_owner(object, sides);
                }
                ChangeDetail::Grant(sides) => self.change_grant(sides),
                ChangeDetail::OwnerRevocation(sides) => self.change_revocation(sides),
                ChangeDetail::Comment(sides) if !self.is_new(object) => {
                    let text = sides.desired.as_ref().map(|c| c.text.as_str());
                    self.comment(object, text, change.operation);
                }
                _ => {}
            }
        }
        let desired = self.desired;
        let new: Vec<_> = desired.comments.iter().filter(|c| self.is_new(&c.object)).collect();
        for comment in new {
            self.comment(&comment.object, Some(&comment.text), Operation::Create);
        }
    }

    pub(super) fn comment(&mut self, object: &ObjectRef, text: Option<&str>, operation: Operation) {
        let Some(target) = comment_target(self.desired, object) else {
            return;
        };
        let text = text.map_or_else(|| "NULL".to_string(), literal);
        let sql = format!("COMMENT ON {target} IS {text}");
        self.push(Role::Follow, Phase::Comments, object, operation, sql);
    }

    fn change_owner(&mut self, object: &ObjectRef, sides: &Sides<String>) {
        let (Some(owner), Some(named)) = (&sides.desired, named(self.desired, object)) else {
            return;
        };
        let secdef = find_function(self.desired, object).is_some_and(|f| f.security_definer);
        let sql = format!("ALTER {} {} OWNER TO {}", named.word, named.name, ident(owner));
        self.push(Role::Follow, Phase::Ownership, object, Operation::Alter, sql)
            .security(sides.live.is_some() || secdef);
    }

    // A dropped and created object gets its owner back, the desired one when
    // owners are managed.
    fn restore_owner(&mut self, object: &ObjectRef) {
        let catalog = if self.options.ownership {
            self.desired
        } else {
            self.live
        };
        let owner = match object.kind {
            ObjectKind::Type => catalog
                .types
                .iter()
                .find(|t| t.schema == object.schema && t.name == object.name)
                .map(|t| &t.owner),
            ObjectKind::View => catalog
                .views
                .iter()
                .find(|v| v.schema == object.schema && v.name == object.name)
                .map(|v| &v.owner),
            ObjectKind::Function => find_function(catalog, object).map(|f| &f.owner),
            _ => None,
        };
        let (Some(owner), Some(named)) = (owner, named(self.desired, object)) else {
            return;
        };
        let changed = self.options.ownership
            && self
                .changes
                .iter()
                .any(|c| c.object == *object && matches!(c.detail, ChangeDetail::Owner(_)));
        let sql = format!("ALTER {} {} OWNER TO {}", named.word, named.name, ident(owner));
        self.push(Role::Follow, Phase::Ownership, object, Operation::Alter, sql)
            .security(changed);
    }

    // A new object gets the desired privileges when they are managed, and a
    // dropped and created one the live ones otherwise.
    fn restore_privileges(&mut self, object: &ObjectRef) {
        let rebuilt = self.rebuild.objects.contains(object);
        let source = if self.options.grants {
            self.desired
        } else if rebuilt {
            self.live
        } else {
            return;
        };
        let Some(named) = named(self.desired, object) else {
            return;
        };
        // Granted again by another role, a delegated grant would outlive a
        // cascading revoke of the grant option it came from.
        if rebuilt && self.live.delegated_grants.iter().any(|g| grant_holder(g) == *object) {
            self.cannot(DELEGATED_REBUILD, object);
        }
        let sql = revoke_all(&named);
        self.push(Role::Follow, Phase::Grants, object, Operation::Alter, sql);
        let secdef = find_function(self.desired, object).is_some_and(|f| f.security_definer);
        for grant in source.grants.iter().filter(|g| grant_holder(g) == *object) {
            let widens = if rebuilt {
                !self.live.grants.contains(grant)
            } else {
                secdef || !built_in(grant)
            };
            self.grant(object, grant, Operation::Create, widens);
        }
        for revocation in source.owner_revocations.iter().filter(|g| grant_holder(g) == *object) {
            // A rebuilt object has its live owner back.
            let owner = match owner_of(self.live, object).filter(|_| rebuilt) {
                _ if self.options.ownership => role(&revocation.grantee),
                Some(owner) => ident(&owner),
                None => "CURRENT_USER".to_string(),
            };
            self.revoke(object, revocation, &owner, Operation::Create);
        }
    }

    pub(super) fn revoke_public_execute(
        &mut self,
        object: &ObjectRef,
        desired: &FunctionObject,
        live: Option<&FunctionObject>,
        operation: Operation,
    ) {
        // With managed grants the privileges are set from the desired state.
        let newly = desired.security_definer && !live.is_some_and(|f| f.security_definer);
        if self.options.grants || !newly || public_execute(self.desired, object) {
            return;
        }
        let delegated = |g: &GrantObject| g.grantee == Grantee::Public && grant_holder(g) == *object;
        if self.live.delegated_grants.iter().any(delegated) {
            self.cannot(DELEGATED, object);
        }
        let sql = format!(
            "REVOKE EXECUTE ON {} {} FROM PUBLIC",
            routine_word(desired),
            routine_name(desired)
        );
        // After the live privileges are put back.
        self.push(Role::Follow, Phase::Grants, object, operation, sql).rank(3);
    }

    // The clause `GRANT` and `REVOKE` share, for a privilege on the object or
    // on one of its columns.
    fn privilege(&mut self, object: &ObjectRef, grant: &GrantObject, catalog: &ObjectCatalog) -> Option<String> {
        if !PRIVILEGES.contains(&grant.privilege.as_str()) {
            self.cannot("unknown privilege", object);
            return None;
        }
        let holder = grant_holder(grant);
        let named = named(catalog, &holder).or_else(|| {
            // An identity column's sequence is not listed.
            (holder.kind == ObjectKind::Sequence).then(|| Named {
                word: "SEQUENCE",
                name: qualified(&holder.schema, &holder.name),
                grant_word: "SEQUENCE",
                catalog: RELATION,
            })
        })?;
        let column = if grant.column.is_empty() {
            String::new()
        } else {
            format!(" ({})", ident(&grant.column))
        };
        Some(format!(
            "{}{column} ON {} {}",
            grant.privilege, named.grant_word, named.name
        ))
    }

    fn grant(&mut self, object: &ObjectRef, grant: &GrantObject, operation: Operation, widens: bool) {
        let Some(privilege) = self.privilege(object, grant, self.desired) else {
            return;
        };
        let option = if grant.grantable { " WITH GRANT OPTION" } else { "" };
        let sql = format!("GRANT {privilege} TO {}{option}", role(&grant.grantee));
        // A column grant goes after the table-level revoke that would take it.
        self.push(Role::Follow, Phase::Grants, object, operation, sql)
            .rank(2)
            .security(widens);
    }

    fn revoke(&mut self, object: &ObjectRef, grant: &GrantObject, grantee: &str, operation: Operation) {
        let catalog = if operation == Operation::Drop {
            self.live
        } else {
            self.desired
        };
        let Some(privilege) = self.privilege(object, grant, catalog) else {
            return;
        };
        let sql = format!("REVOKE {privilege} FROM {grantee}");
        self.push(Role::Follow, Phase::Grants, object, operation, sql).rank(1);
    }

    fn change_grant(&mut self, sides: &Sides<GrantObject>) {
        let Some(found) = sides.desired.as_ref().or(sides.live.as_ref()) else {
            return;
        };
        let holder = grant_holder(found);
        // The privileges of a new object are set from scratch.
        if self.fresh.contains(&holder) {
            return;
        }
        match (&sides.live, &sides.desired) {
            (None, Some(new)) => self.grant(&holder, new, Operation::Create, true),
            (Some(old), None) => {
                self.refuse_delegated(&holder, old);
                self.revoke(&holder, old, &role(&old.grantee), Operation::Drop);
                self.regrant_columns(&holder, old);
            }
            (Some(_), Some(new)) if new.grantable => self.grant(&holder, new, Operation::Alter, true),
            (Some(old), Some(_)) => {
                self.refuse_delegated(&holder, old);
                let Some(privilege) = self.privilege(&holder, old, self.desired) else {
                    return;
                };
                let sql = format!("REVOKE GRANT OPTION FOR {privilege} FROM {}", role(&old.grantee));
                self.push(Role::Follow, Phase::Grants, &holder, Operation::Alter, sql)
                    .rank(1);
            }
            (None, None) => {}
        }
    }

    // A `REVOKE` by the owner leaves what another role granted, without an
    // error.
    fn refuse_delegated(&mut self, holder: &ObjectRef, grant: &GrantObject) {
        if self.live.delegated_grants.contains(grant) {
            self.cannot(DELEGATED, holder);
        }
    }

    // Revoking a privilege on a table revokes it on each column too.
    fn regrant_columns(&mut self, holder: &ObjectRef, revoked: &GrantObject) {
        if !revoked.column.is_empty() {
            return;
        }
        let desired = self.desired;
        let kept = desired.grants.iter().filter(|g| {
            !g.column.is_empty()
                && g.grantee == revoked.grantee
                && g.privilege == revoked.privilege
                && grant_holder(g) == *holder
                // New ones are granted by their own change.
                && self.live.grants.contains(g)
        });
        for grant in kept.collect::<Vec<_>>() {
            self.grant(holder, grant, Operation::Alter, false);
        }
    }

    fn change_revocation(&mut self, sides: &Sides<GrantObject>) {
        let Some(found) = sides.desired.as_ref().or(sides.live.as_ref()) else {
            return;
        };
        let holder = grant_holder(found);
        if self.fresh.contains(&holder) {
            return;
        }
        match (&sides.live, &sides.desired) {
            (None, Some(new)) => {
                // Without managed ownership the live owner stays.
                let owner = if self.options.ownership {
                    Some(role(&new.grantee))
                } else {
                    owner_of(self.live, &holder).map(|owner| ident(&owner))
                };
                let owner = owner.unwrap_or_else(|| "CURRENT_USER".to_string());
                self.revoke(&holder, new, &owner, Operation::Create);
            }
            (Some(old), None) => self.grant(&holder, old, Operation::Drop, true),
            _ => {}
        }
    }
}

pub(in crate::plan) fn owner_of(catalog: &ObjectCatalog, object: &ObjectRef) -> Option<String> {
    let ObjectRef { schema, name, .. } = object;
    let owner = match object.kind {
        ObjectKind::Schema => &catalog.schemas.iter().find(|s| s.name == *name)?.owner,
        ObjectKind::Table => {
            &catalog
                .tables
                .iter()
                .find(|t| t.schema == *schema && t.name == *name)?
                .owner
        }
        ObjectKind::View => {
            &catalog
                .views
                .iter()
                .find(|v| v.schema == *schema && v.name == *name)?
                .owner
        }
        ObjectKind::Sequence => {
            let listed = catalog
                .sequences
                .iter()
                .find(|s| s.schema == *schema && s.name == *name);
            match listed {
                Some(sequence) => &sequence.owner,
                // An identity column's sequence is not listed; its table's owner
                // owns it.
                None => {
                    &catalog
                        .tables
                        .iter()
                        .find(|t| {
                            t.schema == *schema
                                && t.columns.iter().any(|column| {
                                    let identity = column.identity.as_ref();
                                    identity.is_some_and(|i| i.sequence_name.as_ref() == Some(name))
                                })
                        })?
                        .owner
                }
            }
        }
        ObjectKind::Type => {
            &catalog
                .types
                .iter()
                .find(|t| t.schema == *schema && t.name == *name)?
                .owner
        }
        ObjectKind::Function => &find_function(catalog, object)?.owner,
        _ => return None,
    };
    Some(owner.clone())
}
