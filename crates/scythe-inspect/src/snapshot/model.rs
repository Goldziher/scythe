//! The objects a snapshot reads out of `pg_catalog` and renders as DDL.
//!
//! Every identifier is carried twice: raw (`ObjectId`), for sorting and for
//! matching globs, and quoted as PostgreSQL's own `quote_ident` renders it, for
//! the DDL. Quoting is left to the server so that an identifier is quoted
//! exactly when PostgreSQL would require it, which keeps the quoted-identifier
//! flag of a replayed column the same as the one a hand-written schema gets.

/// A schema-qualified object name, as stored in the catalog.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) struct ObjectId {
    pub schema: String,
    pub name: String,
}

impl ObjectId {
    pub fn new(schema: impl Into<String>, name: impl Into<String>) -> Self {
        Self {
            schema: schema.into(),
            name: name.into(),
        }
    }

    /// `schema.name`, unquoted: the form `ignore_objects` globs match.
    pub fn qualified(&self) -> String {
        format!("{}.{}", self.schema, self.name)
    }
}

/// An object's identity and its DDL spelling (`"Schema".name`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Named {
    pub id: ObjectId,
    pub sql: String,
}

impl Named {
    pub fn new(schema: &str, name: &str, sql: &str) -> Self {
        Self {
            id: ObjectId::new(schema, name),
            sql: sql.to_string(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Schema {
    pub name: String,
    pub sql: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Extension {
    pub name: String,
    pub sql: String,
    pub schema: Schema,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct EnumType {
    pub name: Named,
    pub labels: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Domain {
    pub name: Named,
    pub base_type: String,
    pub default: Option<String>,
    pub not_null: bool,
    /// `CONSTRAINT name CHECK (...)` clauses, in name order.
    pub constraints: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CompositeField {
    pub sql_name: String,
    pub sql_type: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Composite {
    pub name: Named,
    pub fields: Vec<CompositeField>,
}

/// The table a sequence belongs to, and how.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SequenceOwner {
    pub table: ObjectId,
    /// An identity column's sequence is recreated by the column itself.
    pub identity: bool,
}

/// Sequence parameters are kept as the text PostgreSQL printed: they are only
/// ever written back out, never computed with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Sequence {
    pub name: Named,
    pub data_type: String,
    pub start: String,
    pub increment: String,
    pub minimum: String,
    pub maximum: String,
    pub cache: String,
    pub cycle: bool,
    pub owner: Option<SequenceOwner>,
}

/// How a column gets its value when an insert does not give one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ColumnValue {
    Default(String),
    Generated { expression: String, stored: bool },
    Identity { always: bool },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Column {
    pub sql_name: String,
    pub sql_type: String,
    pub not_null: bool,
    pub value: Option<ColumnValue>,
    pub comment: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ConstraintKind {
    PrimaryKey,
    Unique,
    Check,
    ForeignKey,
}

impl ConstraintKind {
    /// Primary-key and unique constraints are written inside `CREATE TABLE`;
    /// the others follow every table, so a foreign key never precedes the table
    /// it references and a `NOT VALID` check stays valid DDL.
    pub fn is_inline(self) -> bool {
        matches!(self, Self::PrimaryKey | Self::Unique)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Constraint {
    pub sql_name: String,
    pub kind: ConstraintKind,
    /// `pg_get_constraintdef`, e.g. `PRIMARY KEY (id)`.
    pub definition: String,
    /// The table a foreign key points at.
    pub references: Option<ObjectId>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Table {
    pub name: Named,
    pub columns: Vec<Column>,
    pub constraints: Vec<Constraint>,
    pub comment: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Index {
    pub table: ObjectId,
    pub name: String,
    /// `pg_get_indexdef`, a complete `CREATE INDEX` statement without `;`.
    pub definition: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct View {
    pub name: Named,
    pub materialized: bool,
    /// `pg_get_viewdef`: the `SELECT`, without a trailing `;`.
    pub query: String,
    pub comment: Option<String>,
    /// The tables and views the query reads.
    pub depends_on: Vec<ObjectId>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Function {
    pub name: Named,
    /// `pg_get_function_identity_arguments`, to order overloads.
    pub arguments: String,
    /// `pg_get_functiondef`: a complete `CREATE OR REPLACE` statement.
    pub definition: String,
}

/// Everything a snapshot can contain.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Objects {
    pub schemas: Vec<Schema>,
    pub extensions: Vec<Extension>,
    pub enums: Vec<EnumType>,
    pub domains: Vec<Domain>,
    pub composites: Vec<Composite>,
    pub sequences: Vec<Sequence>,
    pub tables: Vec<Table>,
    pub indexes: Vec<Index>,
    pub views: Vec<View>,
    pub functions: Vec<Function>,
}
