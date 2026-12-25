//! Views, indexes, constraints, functions, triggers, policies and
//! row-level security.

use crate::objects::{
    ConstraintObject, FunctionObject, ObjectCatalog, ObjectKind, ObjectRef, PolicyCommand, PolicyObject, RoutineKind,
    TableSecurity, TriggerObject, TriggerState, ViewObject,
};

use super::super::change::{Operation, Sides};
use super::super::diff::deparse;
use super::super::format::Phase;
use super::sql::{ident, option_changes, options, qualified, role};
use super::tables::find_table;
use super::{Emitter, Role};

fn find_view<'a>(catalog: &'a ObjectCatalog, object: &ObjectRef) -> Option<&'a ViewObject> {
    catalog
        .views
        .iter()
        .find(|v| v.schema == object.schema && v.name == object.name)
}

pub(super) fn find_function<'a>(catalog: &'a ObjectCatalog, object: &ObjectRef) -> Option<&'a FunctionObject> {
    catalog
        .functions
        .iter()
        .find(|f| f.schema == object.schema && f.name == object.name && f.signature == object.member)
}

fn find_constraint<'a>(catalog: &'a ObjectCatalog, object: &ObjectRef) -> Option<&'a ConstraintObject> {
    catalog
        .constraints
        .iter()
        .find(|c| c.schema == object.schema && c.table == object.name && c.name == object.member)
}

fn find_trigger<'a>(catalog: &'a ObjectCatalog, object: &ObjectRef) -> Option<&'a TriggerObject> {
    catalog
        .triggers
        .iter()
        .find(|t| t.schema == object.schema && t.table == object.name && t.name == object.member)
}

fn find_policy<'a>(catalog: &'a ObjectCatalog, object: &ObjectRef) -> Option<&'a PolicyObject> {
    catalog
        .policies
        .iter()
        .find(|p| p.schema == object.schema && p.table == object.name && p.name == object.member)
}

pub(super) fn view_word(view: &ViewObject) -> &'static str {
    if view.materialized { "MATERIALIZED VIEW" } else { "VIEW" }
}

pub(super) fn routine_word(function: &FunctionObject) -> &'static str {
    match function.kind {
        RoutineKind::Function => "FUNCTION",
        RoutineKind::Procedure => "PROCEDURE",
    }
}

/// `"schema"."name"(argument types)`.
pub(super) fn routine_name(function: &FunctionObject) -> String {
    format!(
        "{}({})",
        qualified(&function.schema, &function.name),
        function.signature
    )
}

// Any spelling PostgreSQL reads as false: a prefix of `false` or `no`, `off`,
// `of` or `0`.
fn is_off(value: &str) -> bool {
    let value = value.to_ascii_lowercase();
    !value.is_empty()
        && ("false".starts_with(&value) || "no".starts_with(&value) || ["off", "of", "0"].contains(&value.as_str()))
}

// Whether a protection of the live view is not there as it was. Booleans have
// many spellings, so anything but the same entry counts.
fn loses_protection(live: &ViewObject, desired: &ViewObject) -> bool {
    live.options.iter().any(|option| {
        option.split_once('=').is_some_and(|(name, value)| {
            ["security_invoker", "security_barrier", "check_option"].contains(&name)
                && !is_off(value)
                && !desired.options.contains(option)
        })
    })
}

// Whether an existing view can show, or let be written, more afterwards: its
// query changes, it loses a protection, or its stored rows are computed again,
// by the applying role.
fn exposes(live: &ViewObject, desired: &ViewObject) -> bool {
    live.materialized
        || desired.materialized
        || !deparse::same(&live.query, &desired.query)
        || loses_protection(live, desired)
}

fn create_view_sql(view: &ViewObject, replace: bool) -> String {
    let replace = if replace { "OR REPLACE " } else { "" };
    let with = if view.options.is_empty() {
        String::new()
    } else {
        format!(" WITH ({})", options(&view.options))
    };
    format!(
        "CREATE {replace}{} {}{with} AS {}",
        view_word(view),
        qualified(&view.schema, &view.name),
        view.query
    )
}

fn policy_clauses(policy: &PolicyObject) -> String {
    let roles: Vec<String> = policy.roles.iter().map(role).collect();
    let mut out = format!("TO {}", roles.join(", "));
    if let Some(using) = &policy.using {
        out.push_str(&format!(" USING ({using})"));
    }
    if let Some(check) = &policy.with_check {
        out.push_str(&format!(" WITH CHECK ({check})"));
    }
    out
}

fn trigger_state_sql(trigger: &TriggerObject) -> String {
    let action = match trigger.state {
        TriggerState::Origin => "ENABLE TRIGGER",
        TriggerState::Disabled => "DISABLE TRIGGER",
        TriggerState::Replica => "ENABLE REPLICA TRIGGER",
        TriggerState::Always => "ENABLE ALWAYS TRIGGER",
    };
    format!(
        "ALTER TABLE {} {action} {}",
        qualified(&trigger.schema, &trigger.table),
        ident(&trigger.name)
    )
}

// Off in ordinary sessions.
fn silenced(state: TriggerState) -> bool {
    matches!(state, TriggerState::Disabled | TriggerState::Replica)
}

// On in sessions that apply replicated changes.
fn fires_for_replicas(state: TriggerState) -> bool {
    matches!(state, TriggerState::Replica | TriggerState::Always)
}

impl Emitter<'_> {
    pub(super) fn create_view(&mut self, object: &ObjectRef, operation: Operation) {
        let Some(view) = find_view(self.desired, object) else {
            return;
        };
        let exposed = find_view(self.live, object).is_some_and(|live| exposes(live, view));
        let sql = create_view_sql(view, false);
        self.fresh.insert(object.clone());
        self.push(Role::Define, Phase::Views, object, operation, sql)
            .security(exposed);
    }

    pub(super) fn drop_view(&mut self, object: &ObjectRef, operation: Operation) {
        let Some(view) = find_view(self.live, object) else {
            return;
        };
        let sql = format!("DROP {} {}", view_word(view), qualified(&view.schema, &view.name));
        let phase = self.drop_phase(object);
        self.push(Role::Drop, phase, object, operation, sql)
            .destructive(view.materialized);
    }

    // A view that keeps its columns: replaced in place, or only its options.
    pub(super) fn alter_view(&mut self, object: &ObjectRef, sides: &Sides<ViewObject>, operation: Operation) {
        let (Some(live), Some(desired)) = (&sides.live, &sides.desired) else {
            return;
        };
        let exposed = exposes(live, desired);
        if operation == Operation::Replace {
            let sql = create_view_sql(desired, true);
            self.push(Role::Define, Phase::Views, object, operation, sql)
                .security(exposed);
            return;
        }
        for clause in option_changes(&live.options, &desired.options) {
            let sql = format!(
                "ALTER {} {} {clause}",
                view_word(desired),
                qualified(&desired.schema, &desired.name)
            );
            self.push(Role::Define, Phase::Views, object, operation, sql)
                .security(exposed);
        }
    }

    pub(super) fn create_index(&mut self, object: &ObjectRef, operation: Operation) {
        let found = self
            .desired
            .indexes
            .iter()
            .find(|i| i.schema == object.schema && i.name == object.name);
        let Some(index) = found else { return };
        // A new table or a materialized view has no writers to block.
        let existing = !self.new_table(&index.schema, &index.table);
        let sql = index.definition.clone();
        self.push(Role::Define, Phase::Indexes, object, operation, sql)
            .locking(existing);
    }

    pub(super) fn drop_index(&mut self, object: &ObjectRef, operation: Operation) {
        let found = self
            .live
            .indexes
            .iter()
            .find(|i| i.schema == object.schema && i.name == object.name);
        let Some(index) = found else { return };
        // An index of a dropped table goes with it, unless its name is needed
        // before that.
        let table_goes = find_table(self.live, &index.schema, &index.table).is_some()
            && find_table(self.desired, &index.schema, &index.table).is_none()
            && !self.rebuild.reused.contains(object)
            && !self.rebuild.objects.contains(object);
        if table_goes {
            return;
        }
        let sql = format!("DROP INDEX {}", qualified(&index.schema, &index.name));
        let phase = self.drop_phase(object);
        self.push(Role::Drop, phase, object, operation, sql);
    }

    pub(super) fn create_constraint(&mut self, object: &ObjectRef, operation: Operation) {
        let Some(constraint) = find_constraint(self.desired, object) else {
            return;
        };
        let not_valid = if constraint.validated { "" } else { " NOT VALID" };
        let sql = format!(
            "ALTER TABLE {} ADD CONSTRAINT {} {}{not_valid}",
            qualified(&constraint.schema, &constraint.table),
            ident(&constraint.name),
            constraint.definition
        );
        let locking = constraint.validated && !self.new_table(&constraint.schema, &constraint.table);
        self.push(Role::Define, Phase::Constraints, object, operation, sql)
            .locking(locking);
    }

    pub(super) fn drop_constraint(&mut self, object: &ObjectRef, operation: Operation) {
        let Some(constraint) = find_constraint(self.live, object) else {
            return;
        };
        // Only the foreign keys of a dropped table are dropped apart from it, and
        // what holds a name that is needed before the table goes.
        if find_table(self.desired, &constraint.schema, &constraint.table).is_none()
            && constraint.references.is_none()
            && !self.rebuild.reused.contains(object)
        {
            return;
        }
        let sql = format!(
            "ALTER TABLE {} DROP CONSTRAINT {}",
            qualified(&constraint.schema, &constraint.table),
            ident(&constraint.name)
        );
        let phase = self.drop_phase(object);
        self.push(Role::Drop, phase, object, operation, sql);
    }

    pub(super) fn validate_constraint(&mut self, object: &ObjectRef) {
        if self.rebuild.objects.contains(object) {
            return;
        }
        let sql = format!(
            "ALTER TABLE {} VALIDATE CONSTRAINT {}",
            qualified(&object.schema, &object.name),
            ident(&object.member)
        );
        self.push(Role::Define, Phase::Constraints, object, Operation::Alter, sql)
            .locking(true);
    }

    pub(super) fn create_function(&mut self, object: &ObjectRef, operation: Operation) {
        let Some(function) = find_function(self.desired, object) else {
            return;
        };
        let live = find_function(self.live, object);
        let security = match live {
            None => function.security_definer,
            // Policies and views may rest on what any function answers.
            Some(live) => live.security_definer || function.security_definer || live.definition != function.definition,
        };
        // The definition is `CREATE OR REPLACE`, which also creates.
        let sql = function.definition.clone();
        if operation != Operation::Replace || self.rebuild.objects.contains(object) {
            self.fresh.insert(object.clone());
        }
        self.push(Role::Define, Phase::Functions, object, operation, sql)
            .security(security);
        self.revoke_public_execute(object, function, live, operation);
    }

    pub(super) fn drop_function(&mut self, object: &ObjectRef, operation: Operation) {
        let Some(function) = find_function(self.live, object) else {
            return;
        };
        if self.kept_domain_uses(object) {
            self.cannot("drop of a function a domain check uses", object);
        }
        let sql = format!("DROP {} {}", routine_word(function), routine_name(function));
        let phase = self.drop_phase(object);
        self.push(Role::Drop, phase, object, operation, sql);
    }

    // A domain that is not changed still calls the function when it is to be
    // dropped, which the server refuses. One that changes may let go of it.
    fn kept_domain_uses(&self, function: &ObjectRef) -> bool {
        let uses = self
            .live
            .dependencies
            .iter()
            .filter(|edge| edge.referenced == *function);
        uses.filter(|edge| edge.dependent.kind == ObjectKind::Type).any(|edge| {
            let domain = |catalog: &ObjectCatalog| {
                let found = catalog
                    .types
                    .iter()
                    .find(|t| t.schema == edge.dependent.schema && t.name == edge.dependent.name);
                found.map(|t| t.definition.clone())
            };
            !self.rebuild.objects.contains(&edge.dependent) && domain(self.live) == domain(self.desired)
        })
    }

    pub(super) fn create_trigger(&mut self, object: &ObjectRef, operation: Operation) {
        let Some(trigger) = find_trigger(self.desired, object) else {
            return;
        };
        let sql = trigger.definition.clone();
        let state = (trigger.state != TriggerState::Origin).then(|| trigger_state_sql(trigger));
        let security = silenced(trigger.state);
        self.push(Role::Define, Phase::Triggers, object, operation, sql);
        if let Some(sql) = state {
            self.push(Role::Follow, Phase::Triggers, object, operation, sql)
                .security(security);
        }
    }

    pub(super) fn drop_trigger(&mut self, object: &ObjectRef, operation: Operation) {
        let Some(trigger) = find_trigger(self.live, object) else {
            return;
        };
        if find_table(self.live, &trigger.schema, &trigger.table).is_some()
            && find_table(self.desired, &trigger.schema, &trigger.table).is_none()
        {
            return;
        }
        let sql = format!(
            "DROP TRIGGER {} ON {}",
            ident(&trigger.name),
            qualified(&trigger.schema, &trigger.table)
        );
        let phase = self.drop_phase(object);
        self.push(Role::Drop, phase, object, operation, sql).security(true);
    }

    pub(super) fn alter_trigger(&mut self, object: &ObjectRef, sides: &Sides<TriggerObject>) {
        let Some(desired) = &sides.desired else { return };
        let sql = trigger_state_sql(desired);
        let stops_replicas = sides
            .live
            .as_ref()
            .is_some_and(|live| fires_for_replicas(live.state) && !fires_for_replicas(desired.state));
        self.push(Role::Follow, Phase::Triggers, object, Operation::Alter, sql)
            .security(silenced(desired.state) || stops_replicas);
    }

    pub(super) fn create_policy(&mut self, object: &ObjectRef, operation: Operation) {
        let Some(policy) = find_policy(self.desired, object) else {
            return;
        };
        let kind = if policy.permissive { "PERMISSIVE" } else { "RESTRICTIVE" };
        let command = match policy.command {
            PolicyCommand::All => "ALL",
            PolicyCommand::Select => "SELECT",
            PolicyCommand::Insert => "INSERT",
            PolicyCommand::Update => "UPDATE",
            PolicyCommand::Delete => "DELETE",
        };
        let sql = format!(
            "CREATE POLICY {} ON {} AS {kind} FOR {command} {}",
            ident(&policy.name),
            qualified(&policy.schema, &policy.table),
            policy_clauses(policy)
        );
        self.push(Role::Define, Phase::Policies, object, operation, sql)
            .security(true);
    }

    pub(super) fn drop_policy(&mut self, object: &ObjectRef, operation: Operation) {
        let Some(policy) = find_policy(self.live, object) else {
            return;
        };
        if find_table(self.desired, &policy.schema, &policy.table).is_none() {
            return;
        }
        let sql = format!(
            "DROP POLICY {} ON {}",
            ident(&policy.name),
            qualified(&policy.schema, &policy.table)
        );
        let phase = self.drop_phase(object);
        self.push(Role::Drop, phase, object, operation, sql).security(true);
    }

    pub(super) fn alter_policy(&mut self, object: &ObjectRef, sides: &Sides<PolicyObject>) {
        let Some(desired) = &sides.desired else { return };
        let sql = format!(
            "ALTER POLICY {} ON {} {}",
            ident(&desired.name),
            qualified(&desired.schema, &desired.table),
            policy_clauses(desired)
        );
        self.push(Role::Define, Phase::Policies, object, Operation::Alter, sql)
            .security(true);
    }

    pub(super) fn row_security(&mut self, object: &ObjectRef, sides: &Sides<TableSecurity>) {
        let Some(desired) = &sides.desired else { return };
        let (enabled, forced) = sides
            .live
            .as_ref()
            .map_or((false, false), |s| (s.rls_enabled, s.rls_forced));
        let table = qualified(&desired.schema, &desired.table);
        let flags = [
            (enabled, desired.rls_enabled, "ENABLE", "DISABLE"),
            (forced, desired.rls_forced, "FORCE", "NO FORCE"),
        ];
        for (old, new, on, off) in flags {
            if old != new {
                let action = if new { on } else { off };
                let sql = format!("ALTER TABLE {table} {action} ROW LEVEL SECURITY");
                self.push(Role::Follow, Phase::RowSecurity, object, Operation::Alter, sql)
                    .security(!new);
            }
        }
    }
}
