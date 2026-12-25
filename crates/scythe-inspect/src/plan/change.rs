//! The difference between two catalogs.

use serde::{Deserialize, Serialize};

use crate::objects::{
    ColumnObject, CommentObject, ConstraintObject, ExtensionObject, FunctionObject, GrantObject, IndexObject,
    ObjectRef, PolicyObject, SchemaObject, SequenceObject, TableObject, TableSecurity, TriggerObject, TypeObject,
    UnsupportedObject, ViewObject,
};

/// What [`super::diff`] found.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Diff {
    /// The changes, sorted by object. The order is not the order to apply them
    /// in.
    pub changes: Vec<Change>,
    /// What cannot be compared or planned. A plan must not be made while this
    /// is not empty.
    pub unsupported: Vec<UnsupportedObject>,
}

impl Diff {
    /// Whether the live database already is in the desired state, as far as
    /// the comparison can tell. False whenever something is unsupported.
    pub fn is_empty(&self) -> bool {
        self.changes.is_empty() && self.unsupported.is_empty()
    }
}

/// How the live database has to change.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Operation {
    Create,
    /// Changed in place.
    Alter,
    /// Dropped and then created again, in that order, because the server cannot
    /// replace it in place.
    Recreate,
    /// The definition has to be issued again: `CREATE OR REPLACE` where the
    /// server allows it for this difference, otherwise a drop and a create.
    Replace,
    Drop,
}

/// One difference.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize)]
pub struct Change {
    /// The object the change is made to, named as in the desired catalog, or in
    /// the live one for a drop. Row-level-security flags, owners and privileges
    /// are changes of the object that carries them; [`Self::detail`] tells them
    /// apart.
    pub object: ObjectRef,
    pub operation: Operation,
    /// What differs, with both sides of it.
    pub detail: ChangeDetail,
}

/// The two sides of a [`Change`]; `live` is `None` for a create and `desired`
/// for a drop.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize)]
pub struct Sides<T> {
    pub live: Option<T>,
    pub desired: Option<T>,
}

/// Which part of an object a [`Change`] is about.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(tag = "facet", rename_all = "snake_case")]
#[expect(
    clippy::large_enum_variant,
    reason = "a diff holds few changes, and boxing would burden every match on them"
)]
pub enum ChangeDetail {
    Schema(Sides<SchemaObject>),
    Extension(Sides<ExtensionObject>),
    Type(Sides<TypeObject>),
    Sequence(Sides<SequenceObject>),
    /// A created, dropped or replaced table with its columns, or an alteration
    /// of the table itself; column changes of a kept table are
    /// [`Self::Column`].
    Table(Sides<TableObject>),
    /// A column of a table. On a partition it is one of the settings the
    /// partition has of its own (`DEFAULT`, `NOT NULL`, generation), applied
    /// after the parent's changes; `live` is `None` when the partition or the
    /// column is new, and the operation is still an alter.
    Column(Sides<ColumnObject>),
    RowSecurity(Sides<TableSecurity>),
    Constraint(Sides<ConstraintObject>),
    Index(Sides<IndexObject>),
    View(Sides<ViewObject>),
    Function(Sides<FunctionObject>),
    Trigger(Sides<TriggerObject>),
    Policy(Sides<PolicyObject>),
    /// The role that owns the object. `live` is `None` for a new object.
    Owner(Sides<String>),
    /// One privilege of one grantee: a create is a `GRANT`, a drop a `REVOKE`
    /// and an alter a change of the grant option.
    Grant(Sides<GrantObject>),
    /// A default privilege the object's owner does not have: a create is a
    /// `REVOKE` from the owner and a drop grants it back.
    OwnerRevocation(Sides<GrantObject>),
    /// The `COMMENT ON` text.
    Comment(Sides<CommentObject>),
}
