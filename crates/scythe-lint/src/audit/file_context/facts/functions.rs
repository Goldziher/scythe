//! Functions the file created: their signatures and volatility, and how
//! `CREATE`, `ALTER` and `DROP FUNCTION` change them.

use sqlparser::ast::{
    AlterFunction, AlterFunctionAction, AlterFunctionKind, AlterFunctionOperation, CreateFunction, DropFunction,
    FunctionBehavior, FunctionDesc,
};

use super::super::functions::{CallArgs, Candidate, FunctionSignature, is_non_volatile_call};
use super::super::names::{ObjectKey, QualifiedName};
use super::{At, Facts, Lifetime};

/// A function created by a statement of the file, one overload of its name.
#[derive(Debug, Clone)]
pub(super) struct CreatedFunction {
    pub(super) name: QualifiedName,
    pub(super) signature: FunctionSignature,
    /// The function is `IMMUTABLE` or `STABLE`: its `CREATE` declared it so, or
    /// an `ALTER FUNCTION` since made it. A function created without a
    /// volatility is `VOLATILE`.
    pub(super) non_volatile: bool,
    pub(super) life: Lifetime,
}

impl Facts {
    /// `CREATE [OR REPLACE] FUNCTION`: remember the function, its signature and
    /// whether the statement declared it `IMMUTABLE` or `STABLE`. A function of
    /// the same name and input argument types that the file created before is
    /// replaced. A name the search path cannot place is not recorded.
    pub(super) fn record_create_function(&mut self, at: &At<'_>, create: &CreateFunction) {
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
    pub(super) fn drop_functions(&mut self, at: &At<'_>, dropped: &DropFunction) {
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
    pub(super) fn alter_function(&mut self, at: &At<'_>, alter: &AlterFunction) {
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
    pub(super) fn forget_functions_named(&mut self, at: &At<'_>, names: &[String]) {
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
    pub(in super::super) fn creates_non_volatile_function(
        &self,
        at: &At<'_>,
        key: &ObjectKey,
        args: Option<&CallArgs>,
    ) -> bool {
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
