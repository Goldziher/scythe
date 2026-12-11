//! Session settings (`SET`, `SET LOCAL`, `RESET`) in effect at a statement.

use std::collections::BTreeMap;

use sqlparser::ast::{Expr, ObjectName, Value};

/// One setting's value, as the session and the current transaction left it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SettingValue {
    /// The value of `SET`, which outlives the transaction that set it (unless
    /// that transaction rolls back).
    pub session: Option<String>,
    /// The value of `SET LOCAL`, which ends with the transaction that set it.
    /// It takes precedence over `session` while it lasts.
    pub local: Option<String>,
}

impl SettingValue {
    /// The value in effect: the `SET LOCAL` value, else the `SET` value.
    pub fn effective(&self) -> Option<&str> {
        self.local.as_deref().or(self.session.as_deref())
    }
}

/// The settings in effect at a statement, keyed by the lower-cased full name
/// (`lock_timeout`, `app.tenant`, ...). Values are kept as written, without
/// string quotes (`5s`, `0`, `a, b`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SessionSettings {
    values: BTreeMap<String, SettingValue>,
    incomplete: bool,
}

impl SessionSettings {
    pub(super) const fn new() -> Self {
        Self {
            values: BTreeMap::new(),
            incomplete: false,
        }
    }

    /// The setting `name` (any case), when a `SET` earlier in the file still
    /// applies.
    pub fn get(&self, name: &str) -> Option<&SettingValue> {
        self.values.get(&name.to_ascii_lowercase())
    }

    /// Whether every earlier statement could be read. When `false` a
    /// statement the parser rejected, a `DO` block or a `set_config` call may
    /// have changed a setting, so an absent setting is not proof that it is
    /// unset.
    pub fn is_complete(&self) -> bool {
        !self.incomplete
    }

    /// `SET name = value`: the value outlives the transaction and replaces an
    /// earlier `SET LOCAL`.
    pub(super) fn set_session(&mut self, name: &str, value: String) {
        self.values.insert(
            name.to_string(),
            SettingValue {
                session: Some(value),
                local: None,
            },
        );
    }

    /// `SET LOCAL name = value`: the value ends with the transaction.
    pub(super) fn set_local(&mut self, name: &str, value: String) {
        self.values.entry(name.to_string()).or_default().local = Some(value);
    }

    pub(super) fn reset(&mut self, name: &str) {
        self.values.remove(name);
    }

    pub(super) fn reset_all(&mut self) {
        self.values.clear();
    }

    pub(super) fn mark_incomplete(&mut self) {
        self.incomplete = true;
    }

    /// Apply the end of a transaction: a commit drops the `SET LOCAL` values,
    /// a rollback restores the settings as they were at `BEGIN`.
    pub(super) fn end_transaction(&mut self, committed: bool, at_begin: &Self) {
        if committed {
            for setting in self.values.values_mut() {
                setting.local = None;
            }
            self.values.retain(|_, setting| setting.session.is_some());
        } else {
            let incomplete = self.incomplete;
            *self = at_begin.clone();
            self.incomplete = incomplete;
        }
    }
}

/// The lower-cased full name of a setting, dots included: `app.tenant` and
/// `other.tenant` are different settings. `None` for a name with a
/// non-identifier part.
pub(super) fn setting_name(name: &ObjectName) -> Option<String> {
    let parts: Option<Vec<String>> = name
        .0
        .iter()
        .map(|part| part.as_ident().map(|ident| ident.value.to_ascii_lowercase()))
        .collect();
    parts.map(|parts| parts.join("."))
}

/// The text of a `SET` value, without string quotes.
pub(super) fn setting_text(values: &[Expr]) -> String {
    values.iter().map(expr_text).collect::<Vec<_>>().join(", ")
}

fn expr_text(expr: &Expr) -> String {
    match expr {
        Expr::Value(value) => match &value.value {
            Value::SingleQuotedString(text) | Value::DoubleQuotedString(text) => text.clone(),
            Value::Number(text, _) => text.clone(),
            other => other.to_string(),
        },
        Expr::Identifier(ident) => ident.value.clone(),
        other => other.to_string(),
    }
}

/// Whether `values` is the bare keyword `DEFAULT` (`SET x TO DEFAULT`).
pub(super) fn is_default_keyword(values: &[Expr]) -> bool {
    matches!(values, [Expr::Identifier(ident)] if ident.value.eq_ignore_ascii_case("default"))
}
