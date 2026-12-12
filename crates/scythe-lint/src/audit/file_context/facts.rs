//! Objects, columns and constraints that earlier statements of the file
//! created, and the statement spans a rollback undoes.

use sqlparser::ast::{
    AlterColumnOperation, AlterTableOperation, AlterType, AlterTypeOperation, DataType, Ident, ObjectName, ObjectType,
    RenameTableNameKind, Statement, TableConstraint,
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

    /// Undo what the statements from `since` on did, at the rollback `at`. The
    /// first rollback that undoes a statement is the one that counts: a later
    /// rollback over the same span changes nothing.
    fn roll_back(&mut self, since: usize, at: usize, section: usize) {
        if self.section != section {
            return;
        }
        if self.created >= since {
            self.discarded_at.get_or_insert(at);
        } else if self.removed_at.is_some_and(|removed| removed >= since) && self.restored_at.is_none() {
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

/// A column of a table, as the file leaves it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TableColumn {
    /// The column's name, case-folded.
    pub name: String,
    /// The name of the column's type when it is a user-defined one (an enum, a
    /// domain, a composite); `None` for a built-in type and for an array
    /// (`mood[]` is not `mood`).
    pub custom_type: Option<ObjectKey>,
}

/// A column declared by `CREATE TABLE` or `ALTER TABLE ... ADD COLUMN`.
#[derive(Debug, Clone)]
pub(super) struct DeclaredColumn {
    table: QualifiedName,
    column: TableColumn,
    /// The column's position among the table's columns: a renamed or retyped
    /// column keeps the position it was declared in.
    ordinal: usize,
    life: Lifetime,
}

/// What a statement did to an existing column.
#[derive(Debug, Clone)]
enum ColumnChange {
    /// `DROP COLUMN`.
    Drop,
    /// `RENAME COLUMN ... TO`: the new name.
    Rename(String),
    /// `ALTER COLUMN ... TYPE`: the new type.
    Retype(Option<ObjectKey>),
}

impl ColumnChange {
    /// The column after the change; `None` when it is gone.
    fn applied_to(&self, column: &TableColumn) -> Option<TableColumn> {
        match self {
            Self::Drop => None,
            Self::Rename(name) => Some(TableColumn {
                name: name.clone(),
                ..column.clone()
            }),
            Self::Retype(custom_type) => Some(TableColumn {
                custom_type: custom_type.clone(),
                ..column.clone()
            }),
        }
    }
}

/// A change to a column the file may not have declared itself (a table that
/// exists in the catalog).
#[derive(Debug, Clone)]
struct ColumnEdit {
    table: QualifiedName,
    /// The column's name before the change.
    column: String,
    change: ColumnChange,
    life: Lifetime,
}

/// `ALTER TYPE ... RENAME TO`.
#[derive(Debug, Clone)]
struct TypeRename {
    from: QualifiedName,
    to: QualifiedName,
    life: Lifetime,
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
    columns: Vec<DeclaredColumn>,
    column_edits: Vec<ColumnEdit>,
    type_renames: Vec<TypeRename>,
    pub(super) not_valid_constraints: Vec<NotValidConstraint>,
    pub(super) enum_values: Vec<AddedEnumValue>,
}

impl Facts {
    pub(super) const fn new() -> Self {
        Self {
            objects: Vec::new(),
            columns: Vec::new(),
            column_edits: Vec::new(),
            type_renames: Vec::new(),
            not_valid_constraints: Vec::new(),
            enum_values: Vec::new(),
        }
    }

    /// Record what statement `stmt` creates, changes or drops. A name the
    /// search path cannot resolve (an unqualified one when the path is not
    /// known) is not recorded.
    pub(super) fn record(&mut self, at: &At<'_>, stmt: &Statement) {
        match stmt {
            Statement::CreateTable(create) if !create.if_not_exists => {
                let Some(table) = ObjectKey::from_object_name(&create.name).and_then(|key| at.path.resolve(&key))
                else {
                    return;
                };
                for column in &create.columns {
                    self.declare_column(at, &table, &column.name, &column.data_type);
                }
                self.create(at, ObjectKind::Table, table);
            }
            Statement::CreateType { name, .. } => {
                if let Some(name) = ObjectKey::from_object_name(name).and_then(|key| at.path.resolve(&key)) {
                    self.create(at, ObjectKind::Type, name);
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
            Statement::AlterType(alter) => self.record_alter_type(at, alter),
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
            .chain(self.column_edits.iter_mut().map(|fact| &mut fact.life))
            .chain(self.type_renames.iter_mut().map(|fact| &mut fact.life))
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
            column: TableColumn {
                name: ObjectKey::from_ident(name).name().to_string(),
                custom_type: ObjectKey::from_data_type(data_type),
            },
            ordinal: self.columns.len(),
            life: Lifetime::new(at),
        });
    }

    /// The name of the object of `kind` that `key` refers to, when the file
    /// created one; else the name `key` resolves to through the search path.
    /// `None` when `key` is unqualified and the path has no schema to put it in.
    fn existing_or_resolved(&self, at: &At<'_>, kind: ObjectKind, key: &ObjectKey) -> Option<QualifiedName> {
        if kind == ObjectKind::Type
            && let Some(original) = self.type_before_renames(at, key)
        {
            return Some(original);
        }
        self.objects
            .iter()
            .find(|object| {
                object.kind == kind
                    && object.life.visible_at(at.index, at.section)
                    && at.path.refers_to(key, &object.name)
            })
            .map(|object| object.name.clone())
            .or_else(|| at.path.resolve(key))
    }

    /// The name the type `key` has when no `ALTER TYPE ... RENAME TO` is taken
    /// into account, when one gave it its current name.
    fn type_before_renames(&self, at: &At<'_>, key: &ObjectKey) -> Option<QualifiedName> {
        let mut current = key.clone();
        let mut original = None;
        for rename in self
            .type_renames
            .iter()
            .rev()
            .filter(|rename| rename.life.visible_at(at.index, at.section))
        {
            if at.path.refers_to(&current, &rename.to) {
                current = rename.from.key();
                original = Some(rename.from.clone());
            }
        }
        original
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
                if let Some(table) = self.existing_or_resolved(at, ObjectKind::Table, table) {
                    self.declare_column(at, &table, &column_def.name, &column_def.data_type);
                }
            }
            AlterTableOperation::DropColumn { column_names, .. } => {
                for name in column_names {
                    self.change_column(at, table, &ObjectKey::from_ident(name), ColumnChange::Drop);
                }
            }
            AlterTableOperation::RenameColumn {
                old_column_name,
                new_column_name,
            } => {
                let new_name = ObjectKey::from_ident(new_column_name).name().to_string();
                self.change_column(
                    at,
                    table,
                    &ObjectKey::from_ident(old_column_name),
                    ColumnChange::Rename(new_name),
                );
            }
            AlterTableOperation::AlterColumn {
                column_name,
                op: AlterColumnOperation::SetDataType { data_type, .. },
            } => {
                let retype = ColumnChange::Retype(ObjectKey::from_data_type(data_type));
                self.change_column(at, table, &ObjectKey::from_ident(column_name), retype);
            }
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
                if let Some(name) = name
                    && let Some(table) = self.existing_or_resolved(at, ObjectKind::Table, table)
                {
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

    fn record_alter_type(&mut self, at: &At<'_>, alter: &AlterType) {
        let Some(key) = ObjectKey::from_object_name(&alter.name) else {
            return;
        };
        match &alter.operation {
            AlterTypeOperation::AddValue(add) => {
                if let Some(enum_type) = self.existing_or_resolved(at, ObjectKind::Type, &key) {
                    self.enum_values.push(AddedEnumValue {
                        enum_type,
                        value: add.value.value.clone(),
                        statement_index: at.index,
                        transaction: at.transaction,
                        life: Lifetime::new(at),
                    });
                }
            }
            AlterTypeOperation::Rename(rename) => {
                if let Some(from) = at.path.resolve(&key) {
                    let to = from.renamed(ObjectKey::from_ident(&rename.new_name).name());
                    self.type_renames.push(TypeRename {
                        from,
                        to,
                        life: Lifetime::new(at),
                    });
                }
            }
            AlterTypeOperation::RenameValue(_) => {}
        }
    }

    /// Apply `change` to the column `name` of `table`: to the columns the file
    /// declared, and as an edit of the table's columns the file did not.
    fn change_column(&mut self, at: &At<'_>, table: &ObjectKey, name: &ObjectKey, change: ColumnChange) {
        let mut changed = Vec::new();
        for declared in &mut self.columns {
            if declared.column.name == name.name()
                && declared.life.visible_at(at.index, at.section)
                && at.path.refers_to(table, &declared.table)
            {
                declared.life.remove(at.index);
                if let Some(column) = change.applied_to(&declared.column) {
                    changed.push(DeclaredColumn {
                        column,
                        life: Lifetime::new(at),
                        ..declared.clone()
                    });
                }
            }
        }
        self.columns.extend(changed);
        if let Some(table) = self.existing_or_resolved(at, ObjectKind::Table, table) {
            self.column_edits.push(ColumnEdit {
                table,
                column: name.name().to_string(),
                change,
                life: Lifetime::new(at),
            });
        }
    }

    /// The columns of `table` at statement `at`, in table order. A table the
    /// file created has the columns the file declared. Another table has the
    /// `catalog` columns, with the file's drops, renames and type changes
    /// applied, followed by the columns the file added.
    pub(super) fn columns_at(&self, at: &At<'_>, table: &ObjectKey, catalog: Vec<TableColumn>) -> Vec<TableColumn> {
        let created = self.objects.iter().any(|object| {
            object.kind == ObjectKind::Table
                && object.life.visible_at(at.index, at.section)
                && at.path.refers_to(table, &object.name)
        });
        let mut columns = if created { Vec::new() } else { catalog };
        if !created {
            for edit in self
                .column_edits
                .iter()
                .filter(|edit| edit.life.visible_at(at.index, at.section) && at.path.refers_to(table, &edit.table))
            {
                edit.apply(&mut columns);
            }
        }
        let mut declared: Vec<&DeclaredColumn> = self
            .columns
            .iter()
            .filter(|declared| {
                declared.life.visible_at(at.index, at.section) && at.path.refers_to(table, &declared.table)
            })
            .collect();
        declared.sort_by_key(|declared| declared.ordinal);
        columns.extend(declared.into_iter().map(|declared| declared.column.clone()));
        columns
    }

    /// Whether the type named `written` at statement `at` is `created`, or the
    /// name a later `ALTER TYPE ... RENAME TO` gave it.
    pub(super) fn names_type(&self, at: &At<'_>, written: &ObjectKey, created: &QualifiedName) -> bool {
        let mut name = created.clone();
        let mut names = vec![name.clone()];
        for rename in self
            .type_renames
            .iter()
            .filter(|rename| rename.life.visible_at(at.index, at.section))
        {
            if rename.from == name {
                name = rename.to.clone();
                names.push(name.clone());
            }
        }
        names.iter().any(|name| at.path.refers_to(written, name))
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

impl ColumnEdit {
    /// Apply the edit to the columns of the table it changed.
    fn apply(&self, columns: &mut Vec<TableColumn>) {
        let mut edited = Vec::with_capacity(columns.len());
        for column in columns.drain(..) {
            if column.name == self.column {
                edited.extend(self.change.applied_to(&column));
            } else {
                edited.push(column);
            }
        }
        *columns = edited;
    }
}
