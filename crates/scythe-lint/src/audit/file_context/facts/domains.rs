//! Domains the file created, and whether they carry constraints: adding a
//! column of a constrained domain makes PostgreSQL check every existing row.

use sqlparser::ast::{CreateDomain, DropDomain, ObjectName};

use super::super::names::{ObjectKey, QualifiedName};
use super::{At, Facts, Lifetime};

/// A domain created by a statement of the file.
#[derive(Debug, Clone)]
pub(super) struct CreatedDomain {
    name: QualifiedName,
    /// The domain has a `CHECK` or `NOT NULL` constraint. A `CREATE DOMAIN` the
    /// parser could not read is assumed to have one.
    constrained: bool,
    pub(super) life: Lifetime,
}

impl Facts {
    /// `CREATE DOMAIN`: remember the domain and whether it has constraints.
    pub(super) fn record_create_domain(&mut self, at: &At<'_>, create: &CreateDomain) {
        self.push_domain(at, &create.name, !create.constraints.is_empty());
    }

    /// A `CREATE DOMAIN` the parser rejected (`NOT NULL` is one such form).
    pub(super) fn record_unparsed_domain(&mut self, at: &At<'_>, name: &ObjectKey) {
        if let Some(name) = at.path.resolve(name) {
            self.create_domain(at, name, true);
        }
    }

    fn push_domain(&mut self, at: &At<'_>, name: &ObjectName, constrained: bool) {
        if let Some(name) = ObjectKey::from_object_name(name).and_then(|key| at.path.resolve(&key)) {
            self.create_domain(at, name, constrained);
        }
    }

    fn create_domain(&mut self, at: &At<'_>, name: QualifiedName, constrained: bool) {
        self.domains.push(CreatedDomain {
            name,
            constrained,
            life: Lifetime::new(at),
        });
    }

    /// `DROP DOMAIN`: the domain is gone from the next statement on.
    pub(super) fn drop_domain(&mut self, at: &At<'_>, dropped: &DropDomain) {
        let Some(key) = ObjectKey::from_object_name(&dropped.name) else {
            return;
        };
        for domain in &mut self.domains {
            if domain.life.visible_at(at.index, at.section) && at.path.refers_to(&key, &domain.name) {
                domain.life.remove(at.index);
            }
        }
    }

    /// Whether the file created a domain with constraints that `key` refers to,
    /// which still holds at `at`.
    pub(in super::super) fn creates_constrained_domain(&self, at: &At<'_>, key: &ObjectKey) -> bool {
        self.domains.iter().any(|domain| {
            domain.constrained && domain.life.visible_at(at.index, at.section) && at.path.refers_to(key, &domain.name)
        })
    }
}
