//! Objects, columns and constraints that earlier statements of the file
//! created, and the statement spans a rollback undoes.

use std::ops::ControlFlow;

use sqlparser::ast::{
    AlterColumnOperation, AlterFunction, AlterFunctionAction, AlterFunctionKind, AlterFunctionOperation,
    AlterTableOperation, AlterType, AlterTypeOperation, AlterView, AlterViewOperation, BinaryOperator, CheckConstraint,
    CreateFunction, CreateTable, CreateTableLikeKind, DataType, DropFunction, Expr, FunctionBehavior, FunctionDesc,
    Ident, ObjectName, ObjectType, RenameTableNameKind, Statement, TableConstraint, Visit, Visitor,
};

use super::TransactionState;
use super::functions::{CallArgs, Candidate, FunctionSignature, is_non_volatile_call};
use super::names::{ObjectKey, QualifiedName, SearchPath};
use super::statement_text::{Step, UnparsedEffect};
use super::transaction_events::{self, TransactionEvent, populated_table};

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
    pub(super) fn new(at: &At<'_>) -> Self {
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
    /// `CREATE MATERIALIZED VIEW` (without `IF NOT EXISTS`): the file's own
    /// relation, which nothing deployed reads yet, like a new table.
    MaterializedView,
}

/// A table a `CREATE TABLE ... LIKE` or `PARTITION OF` takes its columns from,
/// named as the statement wrote it.
#[derive(Debug, Clone)]
struct SourceTable {
    table: ObjectKey,
    /// The search path the statement resolved `table` with.
    path: SearchPath,
}

/// Where the columns of a table the file created come from.
#[derive(Debug, Clone)]
enum ColumnSource {
    /// The statement listed every column (`()` lists none), and `ALTER TABLE
    /// ... ADD COLUMN` adds the rest. Also the source of a type, which has no
    /// columns.
    Listed,
    /// `(LIKE source)`: the columns `source` had before the statement
    /// `taken_at`, which created the table. A partition `DETACH`ed from its
    /// parent takes the same form: it keeps the columns the parent had before
    /// the detaching statement.
    Like { source: SourceTable, taken_at: usize },
    /// `PARTITION OF parent`: the columns `parent` has.
    PartitionOf(SourceTable),
    /// `AS query`, `INHERITS`, `CLONE`, or a form the audit does not read:
    /// the columns cannot be told.
    Unknown,
}

/// An object created by a statement of the file.
#[derive(Debug, Clone)]
pub(super) struct CreatedObject {
    pub(super) kind: ObjectKind,
    pub(super) name: QualifiedName,
    pub(super) transaction: TransactionState,
    pub(super) life: Lifetime,
    /// The statement that created the table; a rename or move gives the object
    /// a new [`Lifetime`] but not a new birth.
    born: usize,
    columns: ColumnSource,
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

/// A table the file created, changed, renamed or moved under a name the search
/// path cannot place (an unqualified name while the path lists no schema), or
/// that an `ALTER ... SET SCHEMA` the audit cannot read may have moved: the
/// schema the table is in is not known, so neither are its columns.
#[derive(Debug, Clone)]
struct UnplacedTable {
    /// The table's bare name.
    name: String,
    life: Lifetime,
}

/// `ALTER TYPE ... RENAME TO`.
#[derive(Debug, Clone)]
struct TypeRename {
    from: QualifiedName,
    to: QualifiedName,
    life: Lifetime,
}

/// A table the file created that may hold rows from the next statement on: it
/// was filled by `CREATE TABLE ... AS`, or an `INSERT`, `COPY ... FROM`,
/// `UPDATE` or `MERGE` targeted it.
#[derive(Debug, Clone)]
struct PopulatedTable {
    table: QualifiedName,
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

/// A `CHECK` constraint whose expression is false for a row where one of
/// `columns` is `NULL`, which lets `SET NOT NULL` skip its table scan once the
/// constraint is validated (PostgreSQL 12 and later).
#[derive(Debug, Clone)]
pub(super) struct NotNullCheck {
    pub(super) table: QualifiedName,
    /// The constraint's name, case-folded; `None` for an unnamed one.
    name: Option<String>,
    /// The case-folded names of the columns the check proves non-null.
    columns: Vec<String>,
    /// The case-folded names of every column the expression refers to (the
    /// columns it proves non-null included). PostgreSQL drops the constraint
    /// when any of them is dropped.
    referenced: Vec<String>,
    /// The constraint was added valid or has been validated since.
    validated: bool,
    pub(super) life: Lifetime,
}

impl NotNullCheck {
    /// The check once its column `from` is named `to`, holding from `life`.
    fn with_renamed_column(&self, from: &str, to: &str, life: Lifetime) -> Self {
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

/// A function created by a statement of the file, one overload of its name.
#[derive(Debug, Clone)]
struct CreatedFunction {
    name: QualifiedName,
    signature: FunctionSignature,
    /// The function is `IMMUTABLE` or `STABLE`: its `CREATE` declared it so, or
    /// an `ALTER FUNCTION` since made it. A function created without a
    /// volatility is `VOLATILE`.
    non_volatile: bool,
    life: Lifetime,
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
    unplaced: Vec<UnplacedTable>,
    populated: Vec<PopulatedTable>,
    type_renames: Vec<TypeRename>,
    pub(super) not_valid_constraints: Vec<NotValidConstraint>,
    not_null_checks: Vec<NotNullCheck>,
    functions: Vec<CreatedFunction>,
    pub(super) enum_values: Vec<AddedEnumValue>,
    events: Vec<TransactionEvent>,
}

impl Facts {
    pub(super) const fn new() -> Self {
        Self {
            objects: Vec::new(),
            columns: Vec::new(),
            column_edits: Vec::new(),
            unplaced: Vec::new(),
            populated: Vec::new(),
            type_renames: Vec::new(),
            not_valid_constraints: Vec::new(),
            not_null_checks: Vec::new(),
            functions: Vec::new(),
            enum_values: Vec::new(),
            events: Vec::new(),
        }
    }

    /// Record what statement `stmt` creates, changes or drops. A name the
    /// search path cannot resolve (an unqualified one when the path is not
    /// known) is not recorded as an object; the table of that name is noted as
    /// being in a schema the audit cannot tell.
    fn record(&mut self, at: &At<'_>, stmt: &Statement) {
        self.record_event(at, stmt);
        match stmt {
            Statement::CreateTable(create) if !create.if_not_exists => self.record_create_table(at, create),
            Statement::CreateView(view) if view.materialized && !view.if_not_exists => {
                if let Some(name) = ObjectKey::from_object_name(&view.name).and_then(|key| at.path.resolve(&key)) {
                    self.create(at, ObjectKind::MaterializedView, name, ColumnSource::Unknown);
                }
            }
            Statement::CreateType { name, .. } => {
                if let Some(name) = ObjectKey::from_object_name(name).and_then(|key| at.path.resolve(&key)) {
                    self.create(at, ObjectKind::Type, name, ColumnSource::Listed);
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
            Statement::CreateFunction(create) => self.record_create_function(at, create),
            Statement::DropFunction(dropped) => self.drop_functions(at, dropped),
            Statement::AlterFunction(alter) => self.alter_function(at, alter),
            Statement::AlterType(alter) => self.record_alter_type(at, alter),
            Statement::AlterView(alter) if alter.materialized => self.record_alter_materialized_view(at, alter),
            _ => {
                if let Some(table) = populated_table(stmt).and_then(ObjectKey::from_object_name) {
                    self.note_populated(at, &table);
                }
            }
        }
    }

    /// Record what `step` changes: what the parsed statement creates, changes
    /// or drops, or the tables and types a statement the parser rejected moved.
    pub(super) fn record_step(&mut self, at: &At<'_>, step: &Step<'_>) {
        match step {
            Step::Parsed(stmt) => self.record(at, stmt),
            Step::Unparsed(UnparsedEffect::MovesTable { table, schema }) => {
                self.move_table_to_schema(at, table, schema)
            }
            Step::Unparsed(UnparsedEffect::MovesType { name, schema }) => self.move_type_to_schema(at, name, schema),
            Step::Unparsed(UnparsedEffect::MovesUnknown { names }) => self.forget_names(at, names),
            Step::Unparsed(UnparsedEffect::ChangesFunctions { names }) => self.forget_functions_named(at, names),
            Step::Unparsed(UnparsedEffect::Neutral | UnparsedEffect::SearchPathMayChange) => {}
        }
    }

    fn record_create_table(&mut self, at: &At<'_>, create: &CreateTable) {
        let Some(key) = ObjectKey::from_object_name(&create.name) else {
            return;
        };
        let Some(table) = at.path.resolve(&key) else {
            self.note_unplaced(at, key.name());
            return;
        };
        let source = column_source(at, create);
        if matches!(source, ColumnSource::Listed) {
            for column in &create.columns {
                self.declare_column(at, &table, &column.name, &column.data_type);
            }
        }
        if create.query.is_some() {
            self.push_populated(at, table.clone());
        }
        self.create(at, ObjectKind::Table, table, source);
    }

    /// Remember that statement `at` may have put rows into the table `key`
    /// refers to, when the file created it.
    fn note_populated(&mut self, at: &At<'_>, key: &ObjectKey) {
        let created = self
            .live_objects(at, ObjectKind::Table)
            .find(|object| at.path.refers_to(key, &object.name))
            .map(|object| object.name.clone());
        if let Some(table) = created {
            self.push_populated(at, table);
        }
    }

    fn push_populated(&mut self, at: &At<'_>, table: QualifiedName) {
        self.populated.push(PopulatedTable {
            table,
            life: Lifetime::new(at),
        });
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
            .chain(self.unplaced.iter_mut().map(|fact| &mut fact.life))
            .chain(self.populated.iter_mut().map(|fact| &mut fact.life))
            .chain(self.type_renames.iter_mut().map(|fact| &mut fact.life))
            .chain(self.not_valid_constraints.iter_mut().map(|fact| &mut fact.life))
            .chain(self.not_null_checks.iter_mut().map(|fact| &mut fact.life))
            .chain(self.functions.iter_mut().map(|fact| &mut fact.life))
            .chain(self.enum_values.iter_mut().map(|fact| &mut fact.life))
            .chain(self.events.iter_mut().map(|fact| fact.life_mut()));
        for life in lifetimes {
            life.roll_back(since, at, section);
        }
    }

    fn create(&mut self, at: &At<'_>, kind: ObjectKind, name: QualifiedName, columns: ColumnSource) {
        self.objects.push(CreatedObject {
            kind,
            name,
            transaction: at.transaction,
            life: Lifetime::new(at),
            born: at.index,
            columns,
        });
    }

    /// Remember that statement `at` created, changed or moved a table named
    /// `name` without the audit being able to tell which schema it is in.
    fn note_unplaced(&mut self, at: &At<'_>, name: &str) {
        self.unplaced.push(UnplacedTable {
            name: name.to_string(),
            life: Lifetime::new(at),
        });
    }

    /// An `ALTER ... SET SCHEMA` the audit cannot read may have moved the
    /// tables and types named `names` to any schema: what the file knew of them
    /// is no longer trusted.
    pub(super) fn forget_names(&mut self, at: &At<'_>, names: &[String]) {
        for name in names {
            self.forget_name(at, name);
        }
    }

    /// Take back what the file knew of the objects named `name` (in any
    /// schema) from the next statement on, and remember that the table of that
    /// name may be anywhere.
    fn forget_name(&mut self, at: &At<'_>, name: &str) {
        let lifetimes = self
            .objects
            .iter_mut()
            .filter(|fact| fact.name.name() == name)
            .map(|fact| &mut fact.life)
            .chain(
                self.columns
                    .iter_mut()
                    .filter(|fact| fact.table.name() == name)
                    .map(|fact| &mut fact.life),
            )
            .chain(
                self.not_valid_constraints
                    .iter_mut()
                    .filter(|fact| fact.table.name() == name)
                    .map(|fact| &mut fact.life),
            )
            .chain(
                self.not_null_checks
                    .iter_mut()
                    .filter(|fact| fact.table.name() == name)
                    .map(|fact| &mut fact.life),
            )
            .chain(
                self.populated
                    .iter_mut()
                    .filter(|fact| fact.table.name() == name)
                    .map(|fact| &mut fact.life),
            )
            .chain(
                self.enum_values
                    .iter_mut()
                    .filter(|fact| fact.enum_type.name() == name)
                    .map(|fact| &mut fact.life),
            )
            .chain(
                self.column_edits
                    .iter_mut()
                    .filter(|fact| fact.table.name() == name)
                    .map(|fact| &mut fact.life),
            )
            .chain(
                self.type_renames
                    .iter_mut()
                    .filter(|fact| fact.from.name() == name || fact.to.name() == name)
                    .map(|fact| &mut fact.life),
            );
        for life in lifetimes {
            if life.visible_at(at.index, at.section) {
                life.remove(at.index);
            }
        }
        self.follow_partition_parent(at, name, &[]);
        self.note_unplaced(at, name);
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
        self.live_objects(at, kind)
            .find(|object| at.path.refers_to(key, &object.name))
            .map(|object| object.name.clone())
            .or_else(|| at.path.resolve(key))
    }

    /// The objects of `kind` that hold at `at`.
    fn live_objects<'a>(&'a self, at: &'a At<'_>, kind: ObjectKind) -> impl Iterator<Item = &'a CreatedObject> {
        self.objects.iter().filter(move |object| object.is_live(at, kind))
    }

    /// [`Self::live_objects`], to change them.
    fn live_objects_mut<'a>(
        &'a mut self,
        at: &'a At<'_>,
        kind: ObjectKind,
    ) -> impl Iterator<Item = &'a mut CreatedObject> {
        self.objects.iter_mut().filter(move |object| object.is_live(at, kind))
    }

    /// Whether the file created a table that `key` refers to, which still
    /// holds at `at` and which nothing since has put rows into.
    pub(super) fn creates_empty_table(&self, at: &At<'_>, key: &ObjectKey) -> bool {
        let created = self
            .live_objects(at, ObjectKind::Table)
            .any(|object| at.path.refers_to(key, &object.name));
        let populated = self
            .populated
            .iter()
            .any(|fact| fact.life.visible_at(at.index, at.section) && at.path.refers_to(key, &fact.table));
        created && !populated
    }

    /// Whether the file created a table or a materialized view that `key`
    /// refers to, which still holds at `at`.
    pub(super) fn creates_relation(&self, at: &At<'_>, key: &ObjectKey) -> bool {
        [ObjectKind::Table, ObjectKind::MaterializedView]
            .into_iter()
            .any(|kind| {
                self.live_objects(at, kind)
                    .any(|object| at.path.refers_to(key, &object.name))
            })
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
            ObjectType::MaterializedView => ObjectKind::MaterializedView,
            _ => return,
        };
        for key in names.iter().filter_map(ObjectKey::from_object_name) {
            for object in self.live_objects_mut(at, kind) {
                if at.path.refers_to(&key, &object.name) {
                    object.life.remove(at.index);
                }
            }
            if kind == ObjectKind::Table {
                self.remove_table_members(at, &key);
            }
        }
    }

    /// A dropped table takes its columns, the changes made to its columns and
    /// its constraints with it.
    fn remove_table_members(&mut self, at: &At<'_>, table: &ObjectKey) {
        remove_facts(&mut self.columns, at, table);
        remove_facts(&mut self.column_edits, at, table);
        remove_facts(&mut self.not_valid_constraints, at, table);
        remove_facts(&mut self.not_null_checks, at, table);
        remove_facts(&mut self.populated, at, table);
    }

    fn record_alter_table(&mut self, at: &At<'_>, table: &ObjectKey, operation: &AlterTableOperation) {
        match operation {
            AlterTableOperation::AddColumn { column_def, .. } => {
                match self.existing_or_resolved(at, ObjectKind::Table, table) {
                    Some(table) => self.declare_column(at, &table, &column_def.name, &column_def.data_type),
                    None => self.note_unplaced(at, table.name()),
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
            AlterTableOperation::DetachPartitionOf { partition, .. } => {
                if let Some(partition) = ObjectKey::from_object_name(partition) {
                    self.detach_partition(at, &partition);
                }
            }
            AlterTableOperation::RenameTable { table_name } => {
                let (RenameTableNameKind::To(new_name) | RenameTableNameKind::As(new_name)) = table_name;
                if let Some(new_name) = ObjectKey::from_object_name(new_name) {
                    self.rename_table(at, table, new_name.name());
                }
            }
            AlterTableOperation::AddConstraint { constraint, not_valid } => {
                self.record_added_constraint(at, table, constraint, *not_valid);
            }
            AlterTableOperation::ValidateConstraint { name } => self.validate_not_null_check(at, table, name),
            AlterTableOperation::DropConstraint { name, .. } => self.drop_not_null_check(at, table, name),
            _ => {}
        }
    }

    /// `ADD CONSTRAINT`: a `NOT VALID` foreign key or check is remembered by
    /// name, and a check that proves columns non-null is remembered as one.
    fn record_added_constraint(
        &mut self,
        at: &At<'_>,
        table: &ObjectKey,
        constraint: &TableConstraint,
        not_valid: bool,
    ) {
        let name = match constraint {
            TableConstraint::ForeignKey(fk) => fk.name.as_ref(),
            TableConstraint::Check(check) => check.name.as_ref(),
            _ => None,
        };
        let Some(table) = self.existing_or_resolved(at, ObjectKind::Table, table) else {
            return;
        };
        if let TableConstraint::Check(check) = constraint {
            self.push_not_null_check(at, table.clone(), check, not_valid);
        }
        if let Some(name) = name
            && not_valid
        {
            self.not_valid_constraints.push(NotValidConstraint {
                table,
                name: ObjectKey::from_ident(name).name().to_string(),
                transaction: at.transaction,
                life: Lifetime::new(at),
            });
        }
    }

    fn push_not_null_check(&mut self, at: &At<'_>, table: QualifiedName, check: &CheckConstraint, not_valid: bool) {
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

    /// `VALIDATE CONSTRAINT name`: the check of that name is a validated one from
    /// the next statement on.
    fn validate_not_null_check(&mut self, at: &At<'_>, table: &ObjectKey, name: &Ident) {
        let name = ObjectKey::from_ident(name);
        let validated: Vec<NotNullCheck> = self
            .not_null_checks
            .iter()
            .filter(|check| {
                !check.validated
                    && check.name.as_deref() == Some(name.name())
                    && check.life.visible_at(at.index, at.section)
                    && at.path.refers_to(table, &check.table)
            })
            .map(|check| NotNullCheck {
                validated: true,
                life: Lifetime::new(at),
                ..check.clone()
            })
            .collect();
        self.not_null_checks.extend(validated);
    }

    /// `DROP CONSTRAINT name`: the check of that name no longer proves anything.
    fn drop_not_null_check(&mut self, at: &At<'_>, table: &ObjectKey, name: &Ident) {
        let name = ObjectKey::from_ident(name);
        for check in &mut self.not_null_checks {
            if check.name.as_deref() == Some(name.name())
                && check.life.visible_at(at.index, at.section)
                && at.path.refers_to(table, &check.table)
            {
                check.life.remove(at.index);
            }
        }
    }

    /// Whether a validated check, that the same statement does not drop (the
    /// names in `dropped`), proves `column` of `table` is never `NULL` at `at`.
    pub(super) fn proves_not_null(&self, at: &At<'_>, table: &ObjectKey, column: &Ident, dropped: &[Ident]) -> bool {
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

    /// `CREATE [OR REPLACE] FUNCTION`: remember the function, its signature and
    /// whether the statement declared it `IMMUTABLE` or `STABLE`. A function of
    /// the same name and input argument types that the file created before is
    /// replaced. A name the search path cannot place is not recorded.
    fn record_create_function(&mut self, at: &At<'_>, create: &CreateFunction) {
        let Some(name) = ObjectKey::from_object_name(&create.name).and_then(|key| at.path.resolve(&key)) else {
            return;
        };
        let signature = FunctionSignature::from_args(create.args.as_deref());
        for function in &mut self.functions {
            if function.name == name
                && function.signature.same_identity(&signature)
                && function.life.visible_at(at.index, at.section)
            {
                function.life.remove(at.index);
            }
        }
        self.functions.push(CreatedFunction {
            name,
            signature,
            non_volatile: matches!(
                create.behavior,
                Some(FunctionBehavior::Immutable | FunctionBehavior::Stable)
            ),
            life: Lifetime::new(at),
        });
    }

    /// `DROP FUNCTION`: the functions of each dropped name go; with an argument
    /// list, only the one with those input argument types.
    fn drop_functions(&mut self, at: &At<'_>, dropped: &DropFunction) {
        for described in &dropped.func_desc {
            for index in self.described_functions(at, described) {
                self.functions[index].life.remove(at.index);
            }
        }
    }

    /// `ALTER FUNCTION`: a rename, a move to another schema or a new volatility
    /// applies to the function the statement describes (every overload of the
    /// name without an argument list), from the next statement on. An aggregate
    /// and the other operations (owner, extension dependency, other actions)
    /// change nothing the file tracks.
    fn alter_function(&mut self, at: &At<'_>, alter: &AlterFunction) {
        if !matches!(alter.kind, AlterFunctionKind::Function) {
            return;
        }
        for index in self.described_functions(at, &alter.function) {
            let Some(altered) = altered_function(&self.functions[index], &alter.operation) else {
                continue;
            };
            self.functions[index].life.remove(at.index);
            self.functions.push(CreatedFunction {
                life: Lifetime::new(at),
                ..altered
            });
        }
    }

    /// The indexes of the functions the file created that `described` names and
    /// that hold at `at`.
    fn described_functions(&self, at: &At<'_>, described: &FunctionDesc) -> Vec<usize> {
        let Some(key) = ObjectKey::from_object_name(&described.name) else {
            return Vec::new();
        };
        let signature = described
            .args
            .as_deref()
            .map(|args| FunctionSignature::from_args(Some(args)));
        self.functions
            .iter()
            .enumerate()
            .filter(|(_, function)| {
                function.life.visible_at(at.index, at.section)
                    && at.path.refers_to(&key, &function.name)
                    && signature
                        .as_ref()
                        .is_none_or(|signature| signature.same_identity(&function.signature))
            })
            .map(|(index, _)| index)
            .collect()
    }

    /// A statement the parser rejected that may have changed any function of
    /// one of `names`: the file stops knowing those functions.
    fn forget_functions_named(&mut self, at: &At<'_>, names: &[String]) {
        for function in &mut self.functions {
            if function.life.visible_at(at.index, at.section) && names.iter().any(|name| name == function.name.name()) {
                function.life.remove(at.index);
            }
        }
    }

    /// Whether the file created the function a call to `key` means, which still
    /// holds at `at`, and it is `IMMUTABLE` or `STABLE`. The functions of that
    /// name (in the schema a qualified `key` names, in a schema of the search
    /// path otherwise) are judged by the call's arguments when they are known
    /// (`args`): the overload they select decides; when several overloads take
    /// them, all must be non-volatile.
    pub(super) fn creates_non_volatile_function(&self, at: &At<'_>, key: &ObjectKey, args: Option<&CallArgs>) -> bool {
        let candidates: Vec<Candidate<'_>> = self
            .functions
            .iter()
            .filter(|function| function.life.visible_at(at.index, at.section) && at.path.refers_to(key, &function.name))
            .map(|function| Candidate {
                signature: &function.signature,
                non_volatile: function.non_volatile,
            })
            .collect();
        is_non_volatile_call(&candidates, args)
    }

    /// Record the lock a statement holds to the end of its transaction, or the
    /// bulk data change it makes, unless it is on a table the file created.
    fn record_event(&mut self, at: &At<'_>, stmt: &Statement) {
        for shape in transaction_events::shapes(stmt) {
            let created = ObjectKey::from_object_name(shape.table()).is_none_or(|key| self.creates_relation(at, &key));
            if !created {
                self.events.push(TransactionEvent::new(at, shape));
            }
        }
    }

    /// The statement whose lock the transaction of statement `at` has held since
    /// before it, with no bulk data change in between.
    pub(super) fn held_lock(&self, at: &At<'_>) -> Option<&str> {
        self.events
            .iter()
            .filter(|event| event.is_visible_in(at))
            .fold(None, |held, event| event.held_after(held))
    }

    /// `ALTER MATERIALIZED VIEW ... RENAME TO | SET SCHEMA`: the view is
    /// relocated as a table is.
    fn record_alter_materialized_view(&mut self, at: &At<'_>, alter: &AlterView) {
        let Some(view) = ObjectKey::from_object_name(&alter.name) else {
            return;
        };
        match &alter.operation {
            AlterViewOperation::RenameTo { new_name } => {
                if let Some(new_name) = ObjectKey::from_object_name(new_name) {
                    self.rename_table(at, &view, new_name.name());
                }
            }
            AlterViewOperation::SetSchema { schema_name } => {
                if let Some(schema) = ObjectKey::from_object_name(schema_name) {
                    self.move_table_to_schema(at, &view, schema.name());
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
        self.change_not_null_checks(at, table, name, &change);
        match self.existing_or_resolved(at, ObjectKind::Table, table) {
            Some(table) => self.column_edits.push(ColumnEdit {
                table,
                column: name.name().to_string(),
                change,
                life: Lifetime::new(at),
            }),
            None => self.note_unplaced(at, table.name()),
        }
    }

    /// PostgreSQL drops the table constraints that involve a dropped column, so a
    /// `CHECK` that refers to `name` of `table` (whether or not it is the column
    /// the check proves non-null) no longer holds; a renamed column keeps the
    /// check under its new name.
    fn change_not_null_checks(&mut self, at: &At<'_>, table: &ObjectKey, name: &ObjectKey, change: &ColumnChange) {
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

    /// The columns of `table` at statement `at`, in table order, or `None` when
    /// they cannot be told.
    ///
    /// A table the file created with a full column list has the columns the
    /// file declared. A table created with `LIKE source` has the columns
    /// `source` had then, one created with `PARTITION OF parent` the columns
    /// `parent` has (those it had when the partition was detached from it, once
    /// one is), each with the file's later drops, renames and type changes
    /// applied and followed by the columns the file added. Another table has
    /// the columns `catalog` gives for it (the catalog is asked for the table
    /// and the search path to resolve it with), with the same changes. The
    /// columns are unknown for a table created with `AS`, `INHERITS` or
    /// `CLONE`, and for an unqualified `table` the file may have created,
    /// changed or moved in a schema the audit could not tell (the search path
    /// was unknown, or an unreadable `SET SCHEMA` ran).
    pub(super) fn columns_at(
        &self,
        at: &At<'_>,
        table: &ObjectKey,
        catalog: &dyn Fn(&ObjectKey, &SearchPath) -> Vec<TableColumn>,
    ) -> Option<Vec<TableColumn>> {
        self.columns_of(at, table, catalog, &mut Vec::new())
    }

    /// [`Self::columns_at`], with the tables whose columns are being derived in
    /// `deriving` (each by its name and the statement that created it, as a
    /// name can be created again after a `DROP`), so that a table that takes
    /// its columns from itself, through others, has none that can be told.
    fn columns_of(
        &self,
        at: &At<'_>,
        table: &ObjectKey,
        catalog: &dyn Fn(&ObjectKey, &SearchPath) -> Vec<TableColumn>,
        deriving: &mut Vec<(QualifiedName, usize)>,
    ) -> Option<Vec<TableColumn>> {
        if table.schema().is_none() && self.is_ambiguous(at, table.name()) {
            return None;
        }
        let creation = self
            .live_objects(at, ObjectKind::Table)
            .filter(|object| at.path.refers_to(table, &object.name))
            .last();
        let mut columns = match creation {
            None => self.edited(at, table, catalog(table, at.path), 0),
            Some(object) => self.created_columns(at, object, catalog, deriving)?,
        };
        let mut declared: Vec<&DeclaredColumn> = self
            .columns
            .iter()
            .filter(|declared| {
                declared.life.visible_at(at.index, at.section) && at.path.refers_to(table, &declared.table)
            })
            .collect();
        declared.sort_by_key(|declared| declared.ordinal);
        columns.extend(declared.into_iter().map(|declared| declared.column.clone()));
        Some(columns)
    }

    /// The columns of the table `object`, which the file created, before the
    /// columns the file added: none for a table with a column list, else the
    /// ones it takes from its source with the file's changes to the table
    /// applied.
    fn created_columns(
        &self,
        at: &At<'_>,
        object: &CreatedObject,
        catalog: &dyn Fn(&ObjectKey, &SearchPath) -> Vec<TableColumn>,
        deriving: &mut Vec<(QualifiedName, usize)>,
    ) -> Option<Vec<TableColumn>> {
        let (source, index) = match &object.columns {
            ColumnSource::Listed => return Some(Vec::new()),
            ColumnSource::Unknown => return None,
            ColumnSource::Like { source, taken_at } => (source, *taken_at),
            ColumnSource::PartitionOf(source) => (source, at.index),
        };
        let deriving_key = (object.name.clone(), object.born);
        if deriving.contains(&deriving_key) {
            return None;
        }
        deriving.push(deriving_key);
        let at_source = At {
            index,
            path: &source.path,
            ..*at
        };
        let taken = self.columns_of(&at_source, &source.table, catalog, deriving);
        deriving.pop();
        Some(self.edited(at, &object.name.key(), taken?, object.born))
    }

    /// Whether `name`, written without a schema at `at`, may be a table the
    /// audit cannot place. A path that resolves unqualified names puts a name
    /// the file created or changed in one schema, unless an unreadable
    /// statement may have moved it; a path that resolves none (unknown)
    /// leaves every table the file created, changed or moved under that name,
    /// in any schema, ambiguous.
    fn is_ambiguous(&self, at: &At<'_>, name: &str) -> bool {
        let visible = |life: &Lifetime| life.visible_at(at.index, at.section);
        let unplaced = self
            .unplaced
            .iter()
            .any(|fact| fact.name == name && visible(&fact.life));
        if at.path.resolves_unqualified() {
            return unplaced;
        }
        unplaced
            || self
                .objects
                .iter()
                .any(|object| object.kind == ObjectKind::Table && object.name.name() == name && visible(&object.life))
            || self
                .columns
                .iter()
                .any(|column| column.table.name() == name && visible(&column.life))
            || self
                .column_edits
                .iter()
                .any(|edit| edit.table.name() == name && visible(&edit.life))
    }

    /// `columns` of `table` with the file's changes to them applied, leaving
    /// out the ones made before statement `since`: a table of the same name
    /// that was dropped, not this one.
    fn edited(&self, at: &At<'_>, table: &ObjectKey, mut columns: Vec<TableColumn>, since: usize) -> Vec<TableColumn> {
        for edit in self.column_edits.iter().filter(|edit| {
            edit.life.created >= since
                && edit.life.visible_at(at.index, at.section)
                && at.path.refers_to(table, &edit.table)
        }) {
            edit.apply(&mut columns);
        }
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

    /// `ALTER TABLE parent DETACH PARTITION partition`: the partition keeps the
    /// columns its parent had before the statement, whatever the parent gets
    /// later.
    fn detach_partition(&mut self, at: &At<'_>, partition: &ObjectKey) {
        self.rewrite_column_sources(at, |object| match &object.columns {
            ColumnSource::PartitionOf(parent) if at.path.refers_to(partition, &object.name) => {
                Some(ColumnSource::Like {
                    source: parent.clone(),
                    taken_at: at.index,
                })
            }
            _ => None,
        });
    }

    /// Give each table the file created whose columns `rewrite` says change
    /// the column source it returns, from the next statement on.
    fn rewrite_column_sources(&mut self, at: &At<'_>, rewrite: impl Fn(&CreatedObject) -> Option<ColumnSource>) {
        let mut rewritten = Vec::new();
        for object in self.live_objects_mut(at, ObjectKind::Table) {
            if let Some(columns) = rewrite(object) {
                object.life.remove(at.index);
                rewritten.push(CreatedObject {
                    life: Lifetime::new(at),
                    columns,
                    ..object.clone()
                });
            }
        }
        self.objects.extend(rewritten);
    }

    /// A table was relocated: the file's partitions of it follow it where
    /// `followed` (the old and the new name of each table the file created and
    /// relocated) says it went, and those of a table named `name` that the file
    /// did not create have columns that cannot be told from the statement on.
    fn follow_partition_parent(&mut self, at: &At<'_>, name: &str, followed: &[(QualifiedName, QualifiedName)]) {
        self.rewrite_column_sources(at, |object| {
            let ColumnSource::PartitionOf(parent) = &object.columns else {
                return None;
            };
            if let Some((_, moved)) = followed
                .iter()
                .find(|(old, _)| parent.path.refers_to(&parent.table, old))
            {
                return Some(ColumnSource::PartitionOf(SourceTable {
                    table: moved.key(),
                    path: parent.path.clone(),
                }));
            }
            (parent.table.name() == name).then_some(ColumnSource::Unknown)
        });
    }

    /// `ALTER TABLE ... RENAME TO`: what the file knew of the table is known
    /// under the new name from the next statement on.
    fn rename_table(&mut self, at: &At<'_>, table: &ObjectKey, new_name: &str) {
        self.relocate_table(at, table, |name| name.renamed(new_name));
        if is_unplaceable(at, table) {
            self.forget_name(at, table.name());
            self.note_unplaced(at, new_name);
        }
    }

    /// `ALTER TABLE ... SET SCHEMA`: what the file knew of the table is known
    /// in the new schema from the next statement on.
    pub(super) fn move_table_to_schema(&mut self, at: &At<'_>, table: &ObjectKey, schema: &str) {
        self.relocate_table(at, table, |name| name.in_schema(schema));
        if is_unplaceable(at, table) {
            self.forget_name(at, table.name());
        }
    }

    /// `ALTER TYPE ... SET SCHEMA`: the type is known in the new schema from
    /// the next statement on, as it is under a new name after a `RENAME TO`.
    pub(super) fn move_type_to_schema(&mut self, at: &At<'_>, name: &ObjectKey, schema: &str) {
        let Some(from) = at.path.resolve(name) else {
            self.forget_name(at, name.name());
            return;
        };
        self.type_renames.push(TypeRename {
            to: from.in_schema(schema),
            from,
            life: Lifetime::new(at),
        });
    }

    /// Give what the file knew of `table` (the table or materialized view, its
    /// columns, the changes to its columns, its `NOT VALID` constraints and the
    /// rows put into it) the name `relocated` computes from the old one, from
    /// the next statement on.
    fn relocate_table(&mut self, at: &At<'_>, table: &ObjectKey, relocated: impl Fn(&QualifiedName) -> QualifiedName) {
        let followed = relocate_facts(&mut self.objects, at, table, &relocated);
        self.follow_partition_parent(at, table.name(), &followed);
        relocate_facts(&mut self.columns, at, table, &relocated);
        relocate_facts(&mut self.column_edits, at, table, &relocated);
        relocate_facts(&mut self.not_valid_constraints, at, table, &relocated);
        relocate_facts(&mut self.not_null_checks, at, table, &relocated);
        relocate_facts(&mut self.populated, at, table, &relocated);
    }
}

/// A fact about a table the file knows by name, which a drop, a rename and a
/// move of the table take along.
trait TableFact: Clone {
    /// The table the fact is about.
    fn table(&self) -> &QualifiedName;

    fn life(&self) -> &Lifetime;

    fn life_mut(&mut self) -> &mut Lifetime;

    /// The same fact about `table`, holding from `life`.
    fn moved(&self, table: QualifiedName, life: Lifetime) -> Self;

    /// The kind of object the fact records, for a fact that is one; `None` for
    /// a fact about the table's columns, constraints or rows.
    fn object_kind(&self) -> Option<ObjectKind> {
        None
    }
}

impl TableFact for CreatedObject {
    fn table(&self) -> &QualifiedName {
        &self.name
    }

    fn life(&self) -> &Lifetime {
        &self.life
    }

    fn life_mut(&mut self) -> &mut Lifetime {
        &mut self.life
    }

    fn moved(&self, table: QualifiedName, life: Lifetime) -> Self {
        Self {
            name: table,
            life,
            ..self.clone()
        }
    }

    fn object_kind(&self) -> Option<ObjectKind> {
        Some(self.kind)
    }
}

macro_rules! table_fact {
    ($fact:ty) => {
        impl TableFact for $fact {
            fn table(&self) -> &QualifiedName {
                &self.table
            }

            fn life(&self) -> &Lifetime {
                &self.life
            }

            fn life_mut(&mut self) -> &mut Lifetime {
                &mut self.life
            }

            fn moved(&self, table: QualifiedName, life: Lifetime) -> Self {
                let mut moved = self.clone();
                moved.table = table;
                moved.life = life;
                moved
            }
        }
    };
}

table_fact!(DeclaredColumn);
table_fact!(ColumnEdit);
table_fact!(NotValidConstraint);
table_fact!(NotNullCheck);
table_fact!(PopulatedTable);

/// The kinds of object a rename or a move of a table takes along: `ALTER TABLE`
/// and `ALTER MATERIALIZED VIEW` relocate both.
const RELOCATED_KINDS: [ObjectKind; 2] = [ObjectKind::Table, ObjectKind::MaterializedView];

/// The facts of `facts` about `table` that hold at `at`.
fn live_facts<'a, F: TableFact>(
    facts: &'a mut [F],
    at: &'a At<'_>,
    table: &'a ObjectKey,
) -> impl Iterator<Item = &'a mut F> {
    facts.iter_mut().filter(move |fact| {
        fact.object_kind().is_none_or(|kind| RELOCATED_KINDS.contains(&kind))
            && fact.life().visible_at(at.index, at.section)
            && at.path.refers_to(table, fact.table())
    })
}

/// Take the facts about `table` back from the next statement on.
fn remove_facts<F: TableFact>(facts: &mut [F], at: &At<'_>, table: &ObjectKey) {
    for fact in live_facts(facts, at, table) {
        fact.life_mut().remove(at.index);
    }
}

/// Replace the facts about `table` with the same facts about the table named as
/// `relocated` says, from the next statement on. Returns the old and the new
/// name of each table that was relocated.
fn relocate_facts<F: TableFact>(
    facts: &mut Vec<F>,
    at: &At<'_>,
    table: &ObjectKey,
    relocated: &impl Fn(&QualifiedName) -> QualifiedName,
) -> Vec<(QualifiedName, QualifiedName)> {
    let mut moved = Vec::new();
    let mut names = Vec::new();
    for fact in live_facts(facts, at, table) {
        fact.life_mut().remove(at.index);
        let name = relocated(fact.table());
        names.push((fact.table().clone(), name.clone()));
        moved.push(fact.moved(name, Lifetime::new(at)));
    }
    facts.extend(moved);
    names
}

impl CreatedObject {
    /// Whether the object is a `kind` that holds at `at`.
    fn is_live(&self, at: &At<'_>, kind: ObjectKind) -> bool {
        self.kind == kind && self.life.visible_at(at.index, at.section)
    }
}

/// Whether `table`, as written at `at`, is unqualified while the search path
/// lists no schema to put it in.
fn is_unplaceable(at: &At<'_>, table: &ObjectKey) -> bool {
    table.schema().is_none() && !at.path.resolves_unqualified()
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

/// The function `function` becomes under `operation`, or `None` when the
/// operation changes nothing the file tracks about it.
fn altered_function(function: &CreatedFunction, operation: &AlterFunctionOperation) -> Option<CreatedFunction> {
    match operation {
        AlterFunctionOperation::RenameTo { new_name } => Some(CreatedFunction {
            name: function.name.renamed(ObjectKey::from_ident(new_name).name()),
            ..function.clone()
        }),
        AlterFunctionOperation::SetSchema { schema_name } => {
            let schema = ObjectKey::from_object_name(schema_name)?;
            Some(CreatedFunction {
                name: function.name.in_schema(schema.name()),
                ..function.clone()
            })
        }
        AlterFunctionOperation::Actions { actions, .. } => {
            let behavior = actions.iter().rev().find_map(|action| match action {
                AlterFunctionAction::Behavior(behavior) => Some(behavior),
                _ => None,
            })?;
            Some(CreatedFunction {
                non_volatile: matches!(behavior, FunctionBehavior::Immutable | FunctionBehavior::Stable),
                ..function.clone()
            })
        }
        AlterFunctionOperation::OwnerTo(_) | AlterFunctionOperation::DependsOnExtension { .. } => None,
    }
}

/// Where the columns of the table `create` creates come from.
fn column_source(at: &At<'_>, create: &CreateTable) -> ColumnSource {
    if create.query.is_some() || create.clone.is_some() || create.inherits.is_some() {
        return ColumnSource::Unknown;
    }
    let source = |name: &ObjectName| {
        ObjectKey::from_object_name(name).map(|table| SourceTable {
            table,
            path: at.path.clone(),
        })
    };
    match (&create.like, &create.partition_of) {
        (None, None) => ColumnSource::Listed,
        (Some(CreateTableLikeKind::Parenthesized(like) | CreateTableLikeKind::Plain(like)), None)
            if create.columns.is_empty() =>
        {
            source(&like.name).map_or(ColumnSource::Unknown, |source| ColumnSource::Like {
                source,
                taken_at: at.index,
            })
        }
        (None, Some(parent)) => source(parent).map_or(ColumnSource::Unknown, ColumnSource::PartitionOf),
        _ => ColumnSource::Unknown,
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
