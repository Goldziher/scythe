//! The objects a snapshot reads out of `pg_catalog` and renders as DDL.
//!
//! Every identifier is carried twice: raw (`ObjectId`), for sorting and for
//! matching globs, and quoted as PostgreSQL's own `quote_ident` renders it, for
//! the DDL. String literals (enum labels, comments) are carried as
//! `quote_literal` renders them. Quoting is left to the server so that an
//! identifier is quoted exactly when PostgreSQL would require it, which keeps
//! the quoted-identifier flag of a replayed column the same as the one a
//! hand-written schema gets.

use std::collections::{BTreeSet, HashMap};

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

/// What an object is called in the dependency graph. Tables, views, sequences
/// and indexes share one namespace in PostgreSQL, as do the types.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) enum Ref {
    Schema(String),
    Extension(String),
    Type(ObjectId),
    /// A table, view, materialized view, sequence or index.
    Relation(ObjectId),
    /// A function or procedure with its identity arguments, to tell overloads
    /// apart.
    Function(ObjectId, String),
    /// A constraint written as `ALTER TABLE ... ADD CONSTRAINT`: the table and
    /// the constraint's raw name.
    Constraint(ObjectId, String),
}

impl Ref {
    /// The reference the catalog query names by `kind`; `args` is the identity
    /// arguments of a function or the name of a constraint.
    pub fn from_catalog(kind: &str, schema: String, name: String, args: String) -> Option<Self> {
        Some(match kind {
            "extension" => Self::Extension(name),
            "type" => Self::Type(ObjectId::new(schema, name)),
            "relation" => Self::Relation(ObjectId::new(schema, name)),
            "function" => Self::Function(ObjectId::new(schema, name), args),
            "constraint" => Self::Constraint(ObjectId::new(schema, name), args),
            _ => return None,
        })
    }

    /// How a warning or an error names the object.
    pub fn label(&self) -> String {
        match self {
            Self::Schema(name) => format!("schema {name}"),
            Self::Extension(name) => format!("extension {name}"),
            Self::Type(id) | Self::Relation(id) => id.qualified(),
            Self::Function(id, arguments) => format!("{}({arguments})", id.qualified()),
            Self::Constraint(table, name) => format!("constraint {name} on {}", table.qualified()),
        }
    }
}

/// `from` needs `to` to exist first.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Dependency {
    pub from: Ref,
    pub to: Ref,
    /// `to` is used as a type: a column's, an argument's, a cast's. Such an
    /// object has to be in the snapshot for `from` to be replayable.
    pub uses_type: bool,
}

/// What each object needs to exist before it does, and whether it needs it as a
/// type.
pub(crate) type Dependencies = HashMap<Ref, BTreeSet<(Ref, bool)>>;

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
    /// Labels as SQL string literals.
    pub labels: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DomainConstraint {
    /// Raw name, to sort by.
    pub name: String,
    pub sql_name: String,
    /// `pg_get_constraintdef` without a trailing `NOT VALID`, e.g.
    /// `CHECK ((VALUE > 0))`.
    pub definition: String,
    /// A constraint that is not valid cannot be part of `CREATE DOMAIN`; it is
    /// added afterwards with `NOT VALID`.
    pub valid: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Domain {
    pub name: Named,
    pub base_type: String,
    /// The collation, when it is not the base type's own.
    pub collation: Option<String>,
    pub default: Option<String>,
    pub not_null: bool,
    pub constraints: Vec<DomainConstraint>,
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

/// A `CREATE TYPE ... AS RANGE`. The multirange type of PostgreSQL 14 and later
/// is created with it, under `multirange_name`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RangeType {
    pub name: Named,
    pub subtype: String,
    /// The operator class, when it is not the subtype's default.
    pub opclass: Option<String>,
    /// The collation, when it is not the subtype's own.
    pub collation: Option<String>,
    pub canonical: Option<String>,
    pub subtype_diff: Option<String>,
    pub multirange_name: Option<String>,
}

/// The table column a sequence belongs to, and how.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SequenceOwner {
    pub table: ObjectId,
    /// `schema.table.column`, as `OWNED BY` takes it.
    pub column_sql: String,
    /// An identity column's sequence is recreated by the column itself.
    pub identity: bool,
}

/// Sequence parameters are kept as the text PostgreSQL printed: they are only
/// ever written back out, never computed with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SequenceParams {
    pub data_type: String,
    pub start: String,
    pub increment: String,
    pub minimum: String,
    pub maximum: String,
    pub cache: String,
    pub cycle: bool,
}

impl SequenceParams {
    /// The options of `CREATE SEQUENCE` or of an identity column, in the order
    /// `pg_dump` writes them.
    pub fn options(&self) -> String {
        let cycle = if self.cycle { " CYCLE" } else { "" };
        format!(
            "INCREMENT BY {} MINVALUE {} MAXVALUE {} START WITH {} CACHE {}{cycle}",
            self.increment, self.minimum, self.maximum, self.start, self.cache
        )
    }

    /// The options an identity column needs to get this sequence, or `None`
    /// when the sequence is the one PostgreSQL makes by default for its type.
    pub fn identity_options(&self) -> Option<String> {
        let type_maximum = match self.data_type.as_str() {
            "smallint" => "32767",
            "integer" => "2147483647",
            "bigint" => "9223372036854775807",
            _ => "",
        };
        let is_default = self.start == "1"
            && self.increment == "1"
            && self.minimum == "1"
            && self.maximum == type_maximum
            && self.cache == "1"
            && !self.cycle;
        (!is_default).then(|| self.options())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Sequence {
    pub name: Named,
    pub params: SequenceParams,
    pub owner: Option<SequenceOwner>,
}

/// How a column gets its value when an insert does not give one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ColumnValue {
    Default(String),
    Generated {
        expression: String,
        stored: bool,
    },
    Identity {
        always: bool,
        /// The sequence options, when they are not the defaults.
        options: Option<String>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Column {
    pub sql_name: String,
    pub sql_type: String,
    /// The collation, when it is not the type's own.
    pub collation: Option<String>,
    pub not_null: bool,
    pub value: Option<ColumnValue>,
    /// The comment as a SQL string literal.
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
    /// Raw name, to sort by.
    pub name: String,
    pub sql_name: String,
    pub kind: ConstraintKind,
    /// `pg_get_constraintdef`, e.g. `PRIMARY KEY (id)`.
    pub definition: String,
    /// What a foreign key points at: its table, or the extension that owns it.
    pub references: Option<Ref>,
}

/// A table that is a partition of another, and the bound it holds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Partition {
    pub parent: ObjectId,
    pub parent_sql: String,
    /// `FOR VALUES ...` or `DEFAULT`.
    pub bound: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Table {
    pub name: Named,
    pub columns: Vec<Column>,
    pub constraints: Vec<Constraint>,
    /// The comment as a SQL string literal.
    pub comment: Option<String>,
    /// `RANGE (created_at)`, for a table that is itself partitioned.
    pub partition_key: Option<String>,
    pub partition_of: Option<Partition>,
}

impl Table {
    /// Whether a constraint is written inside `CREATE TABLE`. A partition
    /// takes its columns from its parent and has no list to write them in.
    pub fn writes_inline(&self, constraint: &Constraint) -> bool {
        self.partition_of.is_none() && constraint.kind.is_inline()
    }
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
    /// The comment as a SQL string literal.
    pub comment: Option<String>,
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
    pub ranges: Vec<RangeType>,
    pub sequences: Vec<Sequence>,
    pub tables: Vec<Table>,
    pub indexes: Vec<Index>,
    pub views: Vec<View>,
    pub functions: Vec<Function>,
}

/// Which kind of user-defined type an entry of [`Objects::types`] is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TypeKind {
    Enum,
    Domain,
    Composite,
    Range,
}

impl Objects {
    /// Every enum, domain, composite and range type: its kind, its position in
    /// the vector of that kind and its name.
    pub fn types(&self) -> impl Iterator<Item = (TypeKind, usize, &ObjectId)> {
        let enums = self
            .enums
            .iter()
            .enumerate()
            .map(|(index, item)| (TypeKind::Enum, index, &item.name.id));
        let domains = self
            .domains
            .iter()
            .enumerate()
            .map(|(index, item)| (TypeKind::Domain, index, &item.name.id));
        let composites = self
            .composites
            .iter()
            .enumerate()
            .map(|(index, item)| (TypeKind::Composite, index, &item.name.id));
        let ranges = self
            .ranges
            .iter()
            .enumerate()
            .map(|(index, item)| (TypeKind::Range, index, &item.name.id));
        enums.chain(domains).chain(composites).chain(ranges)
    }

    /// What the types are called in the dependency graph.
    pub fn type_refs(&self) -> impl Iterator<Item = Ref> {
        self.types().map(|(_, _, id)| Ref::Type(id.clone()))
    }
}

/// An object of a table that a snapshot does not write, by the table and its
/// own name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TableMember {
    pub table: ObjectId,
    pub name: String,
}

/// What a read of the catalog returns: the objects, how they depend on each
/// other, and what has no `CREATE` a snapshot can write: user-defined base
/// types, invalid indexes and exclusion constraints.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Fetched {
    pub objects: Objects,
    pub dependencies: Vec<Dependency>,
    pub base_types: Vec<ObjectId>,
    pub invalid_indexes: Vec<TableMember>,
    pub exclusion_constraints: Vec<TableMember>,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn params(data_type: &str, start: &str, maximum: &str) -> SequenceParams {
        SequenceParams {
            data_type: data_type.to_string(),
            start: start.to_string(),
            increment: "1".to_string(),
            minimum: "1".to_string(),
            maximum: maximum.to_string(),
            cache: "1".to_string(),
            cycle: false,
        }
    }

    #[test]
    fn should_write_no_identity_options_for_the_default_sequence_of_each_type() {
        let cases = [
            ("smallint", "32767"),
            ("integer", "2147483647"),
            ("bigint", "9223372036854775807"),
        ];
        for (data_type, maximum) in cases {
            assert_eq!(params(data_type, "1", maximum).identity_options(), None, "{data_type}");
        }
    }

    #[test]
    fn should_write_every_identity_option_when_one_differs_from_the_default() {
        let mut changed = params("integer", "100", "2147483647");
        changed.increment = "5".to_string();
        changed.cycle = true;
        assert_eq!(
            changed.identity_options().as_deref(),
            Some("INCREMENT BY 5 MINVALUE 1 MAXVALUE 2147483647 START WITH 100 CACHE 1 CYCLE")
        );
        assert_eq!(
            params("integer", "1", "1000").identity_options().as_deref(),
            Some("INCREMENT BY 1 MINVALUE 1 MAXVALUE 1000 START WITH 1 CACHE 1")
        );
    }

    #[test]
    fn should_list_every_kind_of_type_with_its_position() {
        let composite = |name: &str| Composite {
            name: crate::snapshot::fixtures::named("app", name),
            fields: Vec::new(),
        };
        let objects = Objects {
            enums: vec![
                crate::snapshot::fixtures::enum_type("app", "status"),
                crate::snapshot::fixtures::enum_type("app", "kind"),
            ],
            composites: vec![composite("address")],
            ..Objects::default()
        };

        let listed: Vec<(TypeKind, usize, String)> = objects
            .types()
            .map(|(kind, index, id)| (kind, index, id.qualified()))
            .collect();

        assert_eq!(
            listed,
            [
                (TypeKind::Enum, 0, "app.status".to_string()),
                (TypeKind::Enum, 1, "app.kind".to_string()),
                (TypeKind::Composite, 0, "app.address".to_string()),
            ]
        );
        assert_eq!(
            objects.type_refs().collect::<Vec<_>>(),
            [
                Ref::Type(ObjectId::new("app", "status")),
                Ref::Type(ObjectId::new("app", "kind")),
                Ref::Type(ObjectId::new("app", "address")),
            ]
        );
    }

    #[test]
    fn should_read_a_reference_from_its_catalog_kind() {
        let reference =
            |kind: &str| Ref::from_catalog(kind, "app".to_string(), "orders".to_string(), "integer".to_string());
        assert_eq!(
            reference("relation"),
            Some(Ref::Relation(ObjectId::new("app", "orders")))
        );
        assert_eq!(reference("type"), Some(Ref::Type(ObjectId::new("app", "orders"))));
        assert_eq!(
            reference("function"),
            Some(Ref::Function(ObjectId::new("app", "orders"), "integer".to_string()))
        );
        assert_eq!(
            reference("constraint"),
            Some(Ref::Constraint(ObjectId::new("app", "orders"), "integer".to_string()))
        );
        assert_eq!(reference("extension"), Some(Ref::Extension("orders".to_string())));
        assert_eq!(reference("operator"), None);
    }

    #[test]
    fn should_label_references_as_a_reader_would_name_them() {
        let id = ObjectId::new("app", "orders");
        assert_eq!(Ref::Relation(id.clone()).label(), "app.orders");
        assert_eq!(
            Ref::Function(id.clone(), "integer".to_string()).label(),
            "app.orders(integer)"
        );
        assert_eq!(
            Ref::Constraint(id, "orders_check".to_string()).label(),
            "constraint orders_check on app.orders"
        );
        assert_eq!(Ref::Extension("citext".to_string()).label(), "extension citext");
    }
}
