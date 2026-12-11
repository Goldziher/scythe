//! Objects, columns and constraints that earlier statements of the file
//! created, and the statement spans a rollback undoes.

use sqlparser::ast::{
    AlterTableOperation, AlterTypeOperation, DataType, Ident, ObjectName, ObjectType, RenameTableNameKind, Statement,
    TableConstraint,
};

use super::TransactionState;
use super::names::{ObjectKey, QualifiedName, SearchPath};

/// Where a statement runs: its place in the file and the search path it
/// resolves unqualified names with.
#[derive(Clone, Copy)]
pub(super) struct At<'a> {
    pub(super) index: usize,
    pub(super) section: usize,
    pub(super) transaction: TransactionState,
    pub(super) path: &'a SearchPath,
}

/// When a fact holds. A fact belongs to one section of the file (the up and
/// the down part of a migration are separate runs), starts to hold after the
/// statement that records it, and can be taken back by a `DROP` and by a
/// rollback.
#[derive(Debug, Clone, Copy)]
pub(super) struct Lifetime {
    section: usize,
    created: usize,
    /// The statement that removed the fact (`DROP`, `RENAME`).
    removed_at: Option<usize>,
    /// The rollback that undid the removal.
    restored_at: Option<usize>,
    /// The rollback that undid the statement that recorded the fact.
    discarded_at: Option<usize>,
}

impl Lifetime {
    fn new(at: &At<'_>) -> Self {
        Self {
            section: at.section,
            created: at.index,
            removed_at: None,
            restored_at: None,
            discarded_at: None,
        }
    }

    /// Whether the fact holds for the statement `index` of `section`.
    pub(super) fn visible_at(&self, index: usize, section: usize) -> bool {
        let removed = self.removed_at.is_some_and(|removed| removed < index)
            && !self.restored_at.is_some_and(|restored| restored < index);
        let discarded = self.discarded_at.is_some_and(|discarded| discarded < index);
        self.section == section && self.created < index && !removed && !discarded
    }

    fn remove(&mut self, index: usize) {
        self.removed_at = Some(index);
        self.restored_at = None;
    }

    /// Undo what the statements from `since` on did, at the rollback `at`.
    fn roll_back(&mut self, since: usize, at: usize, section: usize) {
        if self.section != section {
            return;
        }
        if self.created >= since {
            self.discarded_at = Some(at);
        } else if self.removed_at.is_some_and(|removed| removed >= since) {
            self.restored_at = Some(at);
        }
    }
}

/// What kind of object a [`CreatedObject`] is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ObjectKind {
    /// `CREATE TABLE` (without `IF NOT EXISTS`).
    Table,
    /// `CREATE TYPE`.
    Type,
}

/// An object created by a statement of the file.
#[derive(Debug, Clone)]
pub(super) struct CreatedObject {
    pub(super) kind: ObjectKind,
    pub(super) name: QualifiedName,
    pub(super) transaction: TransactionState,
    pub(super) life: Lifetime,
}

/// A column declared by `CREATE TABLE` or `ALTER TABLE ... ADD COLUMN`.
#[derive(Debug, Clone)]
pub struct DeclaredColumn {
    pub table: QualifiedName,
    /// The column's name, case-folded.
    pub name: String,
    /// The name of the column's type when it is a user-defined one (an enum, a
    /// domain, a composite); `None` for a built-in type and for an array
    /// (`mood[]` is not `mood`).
    pub custom_type: Option<ObjectKey>,
    /// Index of the declaring statement.
    pub statement_index: usize,
    pub(super) life: Lifetime,
}

/// A constraint added with `ADD CONSTRAINT ... NOT VALID`.
#[derive(Debug, Clone)]
pub(super) struct NotValidConstraint {
    pub(super) table: QualifiedName,
    pub(super) name: String,
    pub(super) transaction: TransactionState,
    pub(super) life: Lifetime,
}

/// A value added with `ALTER TYPE ... ADD VALUE`.
#[derive(Debug, Clone)]
pub struct AddedEnumValue {
    pub enum_type: QualifiedName,
    pub value: String,
    /// Index of the `ADD VALUE` statement.
    pub statement_index: usize,
    pub transaction: TransactionState,
    pub(super) life: Lifetime,
}

#[derive(Debug, Default)]
pub(super) struct Facts {
    pub(super) objects: Vec<CreatedObject>,
    pub(super) columns: Vec<DeclaredColumn>,
    pub(super) not_valid_constraints: Vec<NotValidConstraint>,
    pub(super) enum_values: Vec<AddedEnumValue>,
}

impl Facts {
    pub(super) const fn new() -> Self {
        Self {
            objects: Vec::new(),
            columns: Vec::new(),
            not_valid_constraints: Vec::new(),
            enum_values: Vec::new(),
        }
    }

    /// Record what statement `stmt` creates, changes or drops.
    pub(super) fn record(&mut self, at: &At<'_>, stmt: &Statement) {
        match stmt {
            Statement::CreateTable(create) if !create.if_not_exists => {
                let Some(key) = ObjectKey::from_object_name(&create.name) else {
                    return;
                };
                let table = at.path.resolve(&key);
                for column in &create.columns {
                    self.declare_column(at, &table, &column.name, &column.data_type);
                }
                self.create(at, ObjectKind::Table, table);
            }
            Statement::CreateType { name, .. } => {
                if let Some(key) = ObjectKey::from_object_name(name) {
                    self.create(at, ObjectKind::Type, at.path.resolve(&key));
                }
            }
            Statement::Drop { object_type, names, .. } => self.drop_objects(at, object_type, names),
            Statement::AlterTable(alter) => {
                if let Some(key) = ObjectKey::from_object_name(&alter.name) {
                    for operation in &alter.operations {
                        self.record_alter_table(at, &key, operation);
                    }
                }
            }
            Statement::AlterType(alter) => {
                if let (Some(key), AlterTypeOperation::AddValue(add)) =
                    (ObjectKey::from_object_name(&alter.name), &alter.operation)
                {
                    let enum_type = self.existing_or_resolved(at, ObjectKind::Type, &key);
                    self.enum_values.push(AddedEnumValue {
                        enum_type,
                        value: add.value.value.clone(),
                        statement_index: at.index,
                        transaction: at.transaction,
                        life: Lifetime::new(at),
                    });
                }
            }
            _ => {}
        }
    }

    /// Undo the facts the statements from `since` on recorded in `section`,
    /// at the rollback statement `at`.
    pub(super) fn roll_back(&mut self, since: usize, at: usize, section: usize) {
        let lifetimes = self
            .objects
            .iter_mut()
            .map(|fact| &mut fact.life)
            .chain(self.columns.iter_mut().map(|fact| &mut fact.life))
            .chain(self.not_valid_constraints.iter_mut().map(|fact| &mut fact.life))
            .chain(self.enum_values.iter_mut().map(|fact| &mut fact.life));
        for life in lifetimes {
            life.roll_back(since, at, section);
        }
    }

    fn create(&mut self, at: &At<'_>, kind: ObjectKind, name: QualifiedName) {
        self.objects.push(CreatedObject {
            kind,
            name,
            transaction: at.transaction,
            life: Lifetime::new(at),
        });
    }

    fn declare_column(&mut self, at: &At<'_>, table: &QualifiedName, name: &Ident, data_type: &DataType) {
        self.columns.push(DeclaredColumn {
            table: table.clone(),
            name: ObjectKey::from_ident(name).name().to_string(),
            custom_type: ObjectKey::from_data_type(data_type),
            statement_index: at.index,
            life: Lifetime::new(at),
        });
    }

    /// The name of the object of `kind` that `key` refers to, when the file
    /// created one; else the name `key` resolves to through the search path.
    fn existing_or_resolved(&self, at: &At<'_>, kind: ObjectKind, key: &ObjectKey) -> QualifiedName {
        self.objects
            .iter()
            .find(|object| {
                object.kind == kind
                    && object.life.visible_at(at.index, at.section)
                    && at.path.refers_to(key, &object.name)
            })
            .map_or_else(|| at.path.resolve(key), |object| object.name.clone())
    }

    fn drop_objects(&mut self, at: &At<'_>, object_type: &ObjectType, names: &[ObjectName]) {
        let kind = match object_type {
            ObjectType::Table => ObjectKind::Table,
            ObjectType::Type => ObjectKind::Type,
            _ => return,
        };
        for key in names.iter().filter_map(ObjectKey::from_object_name) {
            for object in &mut self.objects {
                if object.kind == kind
                    && object.life.visible_at(at.index, at.section)
                    && at.path.refers_to(&key, &object.name)
                {
                    object.life.remove(at.index);
                }
            }
            if kind == ObjectKind::Table {
                self.remove_table_members(at, &key);
            }
        }
    }

    /// A dropped table takes its columns and constraints with it.
    fn remove_table_members(&mut self, at: &At<'_>, table: &ObjectKey) {
        for column in &mut self.columns {
            if column.life.visible_at(at.index, at.section) && at.path.refers_to(table, &column.table) {
                column.life.remove(at.index);
            }
        }
        for constraint in &mut self.not_valid_constraints {
            if constraint.life.visible_at(at.index, at.section) && at.path.refers_to(table, &constraint.table) {
                constraint.life.remove(at.index);
            }
        }
    }

    fn record_alter_table(&mut self, at: &At<'_>, table: &ObjectKey, operation: &AlterTableOperation) {
        match operation {
            AlterTableOperation::AddColumn { column_def, .. } => {
                let table = self.existing_or_resolved(at, ObjectKind::Table, table);
                self.declare_column(at, &table, &column_def.name, &column_def.data_type);
            }
            AlterTableOperation::DropColumn { column_names, .. } => {
                for name in column_names {
                    self.remove_column(at, table, &ObjectKey::from_ident(name));
                }
            }
            AlterTableOperation::RenameColumn {
                old_column_name,
                new_column_name,
            } => self.rename_column(at, table, old_column_name, new_column_name),
            AlterTableOperation::RenameTable { table_name } => {
                let (RenameTableNameKind::To(new_name) | RenameTableNameKind::As(new_name)) = table_name;
                if let Some(new_name) = ObjectKey::from_object_name(new_name) {
                    self.rename_table(at, table, new_name.name());
                }
            }
            AlterTableOperation::AddConstraint {
                constraint,
                not_valid: true,
            } => {
                let name = match constraint {
                    TableConstraint::ForeignKey(fk) => fk.name.as_ref(),
                    TableConstraint::Check(check) => check.name.as_ref(),
                    _ => None,
                };
                if let Some(name) = name {
                    let table = self.existing_or_resolved(at, ObjectKind::Table, table);
                    self.not_valid_constraints.push(NotValidConstraint {
                        table,
                        name: ObjectKey::from_ident(name).name().to_string(),
                        transaction: at.transaction,
                        life: Lifetime::new(at),
                    });
                }
            }
            _ => {}
        }
    }

    fn remove_column(&mut self, at: &At<'_>, table: &ObjectKey, name: &ObjectKey) {
        for column in &mut self.columns {
            if column.name == name.name()
                && column.life.visible_at(at.index, at.section)
                && at.path.refers_to(table, &column.table)
            {
                column.life.remove(at.index);
            }
        }
    }

    fn rename_column(&mut self, at: &At<'_>, table: &ObjectKey, old: &Ident, new: &Ident) {
        let old = ObjectKey::from_ident(old);
        let new = ObjectKey::from_ident(new);
        let mut renamed = Vec::new();
        for column in &mut self.columns {
            if column.name == old.name()
                && column.life.visible_at(at.index, at.section)
                && at.path.refers_to(table, &column.table)
            {
                column.life.remove(at.index);
                renamed.push(DeclaredColumn {
                    name: new.name().to_string(),
                    life: Lifetime::new(at),
                    ..column.clone()
                });
            }
        }
        self.columns.extend(renamed);
    }

    /// `ALTER TABLE ... RENAME TO`: what the file knew of the table is known
    /// under the new name from the next statement on.
    fn rename_table(&mut self, at: &At<'_>, table: &ObjectKey, new_name: &str) {
        let mut objects = Vec::new();
        for object in &mut self.objects {
            if object.kind == ObjectKind::Table
                && object.life.visible_at(at.index, at.section)
                && at.path.refers_to(table, &object.name)
            {
                object.life.remove(at.index);
                objects.push(CreatedObject {
                    name: object.name.renamed(new_name),
                    life: Lifetime::new(at),
                    ..object.clone()
                });
            }
        }
        self.objects.extend(objects);

        let mut columns = Vec::new();
        for column in &mut self.columns {
            if column.life.visible_at(at.index, at.section) && at.path.refers_to(table, &column.table) {
                column.life.remove(at.index);
                columns.push(DeclaredColumn {
                    table: column.table.renamed(new_name),
                    life: Lifetime::new(at),
                    ..column.clone()
                });
            }
        }
        self.columns.extend(columns);

        let mut constraints = Vec::new();
        for constraint in &mut self.not_valid_constraints {
            if constraint.life.visible_at(at.index, at.section) && at.path.refers_to(table, &constraint.table) {
                constraint.life.remove(at.index);
                constraints.push(NotValidConstraint {
                    table: constraint.table.renamed(new_name),
                    life: Lifetime::new(at),
                    ..constraint.clone()
                });
            }
        }
        self.not_valid_constraints.extend(constraints);
    }
}
