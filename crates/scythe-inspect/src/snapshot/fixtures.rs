//! Hand-built objects for the unit tests of [`super::order`], [`super::select`]
//! and [`super::render`].

use super::model::{
    Constraint, ConstraintKind, Dependency, EnumType, Function, Named, ObjectId, Ref, Schema, Sequence, SequenceOwner,
    SequenceParams, Table, View,
};

pub(crate) fn id(schema: &str, name: &str) -> ObjectId {
    ObjectId::new(schema, name)
}

pub(crate) fn named(schema: &str, name: &str) -> Named {
    Named::new(schema, name, &format!("{schema}.{name}"))
}

pub(crate) fn relation(schema: &str, name: &str) -> Ref {
    Ref::Relation(id(schema, name))
}

pub(crate) fn type_ref(schema: &str, name: &str) -> Ref {
    Ref::Type(id(schema, name))
}

pub(crate) fn function_ref(schema: &str, name: &str, arguments: &str) -> Ref {
    Ref::Function(id(schema, name), arguments.to_string())
}

pub(crate) fn schema(name: &str) -> Schema {
    Schema {
        name: name.to_string(),
        sql: name.to_string(),
    }
}

pub(crate) fn table(schema: &str, name: &str) -> Table {
    Table {
        name: named(schema, name),
        columns: Vec::new(),
        constraints: Vec::new(),
        comment: None,
        partition_key: None,
        partition_of: None,
    }
}

pub(crate) fn view(schema: &str, name: &str) -> View {
    View {
        name: named(schema, name),
        materialized: false,
        query: "SELECT 1".to_string(),
        comment: None,
    }
}

pub(crate) fn function(schema: &str, name: &str, arguments: &str) -> Function {
    Function {
        name: named(schema, name),
        arguments: arguments.to_string(),
        definition: format!("CREATE OR REPLACE FUNCTION {schema}.{name}({arguments})"),
    }
}

pub(crate) fn enum_type(schema: &str, name: &str) -> EnumType {
    EnumType {
        name: named(schema, name),
        labels: vec!["'new'".to_string()],
    }
}

pub(crate) fn sequence(schema: &str, name: &str, owner: Option<(&str, bool)>) -> Sequence {
    Sequence {
        name: named(schema, name),
        params: SequenceParams {
            data_type: "bigint".to_string(),
            start: "1".to_string(),
            increment: "1".to_string(),
            minimum: "1".to_string(),
            maximum: "9223372036854775807".to_string(),
            cache: "1".to_string(),
            cycle: false,
        },
        owner: owner.map(|(table, identity)| SequenceOwner {
            table: id(schema, table),
            column_sql: format!("{schema}.{table}.id"),
            identity,
        }),
    }
}

pub(crate) fn constraint(name: &str, kind: ConstraintKind, references: Option<Ref>) -> Constraint {
    Constraint {
        name: name.to_string(),
        sql_name: name.to_string(),
        kind,
        definition: "CHECK ((id > 0))".to_string(),
        references,
    }
}

pub(crate) fn foreign_key(name: &str, target: Ref) -> Constraint {
    constraint(name, ConstraintKind::ForeignKey, Some(target))
}

pub(crate) fn dependency(from: Ref, to: Ref) -> Dependency {
    Dependency {
        from,
        to,
        uses_type: false,
    }
}

pub(crate) fn type_dependency(from: Ref, to: Ref) -> Dependency {
    Dependency {
        from,
        to,
        uses_type: true,
    }
}
