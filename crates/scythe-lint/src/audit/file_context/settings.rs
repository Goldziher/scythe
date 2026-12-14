//! Session settings (`SET`, `SET LOCAL`, `RESET`) in effect at a statement, as
//! far as a rule reads them: the `search_path`.

use std::collections::BTreeMap;

use sqlparser::ast::{Expr, ObjectName, Value};

use super::names::SearchPath;

/// The setting that decides how an unqualified name resolves.
pub(super) const SEARCH_PATH: &str = "search_path";

/// What a `SET` or `SET LOCAL` assigns.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Assignment {
    /// `DEFAULT`: the setting's built-in value.
    Default,
    /// A value, as written without string quotes.
    Value(String),
}

/// One setting's value, as the session and the current transaction left it.
#[derive(Debug, Clone, Default)]
struct SettingValue {
    /// The value of `SET`, which outlives the transaction that set it (unless
    /// that transaction rolls back).
    session: Option<String>,
    /// The assignment of `SET LOCAL`, which ends with the transaction that made
    /// it. It takes precedence over `session` while it lasts.
    local: Option<Assignment>,
}

impl SettingValue {
    /// The value in effect: the `SET LOCAL` assignment, else the `SET` value.
    /// `None` is the built-in default.
    fn effective(&self) -> Option<&str> {
        match &self.local {
            Some(Assignment::Value(value)) => Some(value),
            Some(Assignment::Default) => None,
            None => self.session.as_deref(),
        }
    }
}

/// The settings in effect at a statement, keyed by the lower-cased full name
/// (`lock_timeout`, `app.tenant`, ...).
#[derive(Debug, Clone)]
pub(super) struct SessionSettings {
    values: BTreeMap<String, SettingValue>,
    /// Something the audit does not follow (a statement the parser rejected, a
    /// `CALL`, a `DO` block, a `set_config` call that can reach `search_path`)
    /// may have changed the search path. Part of the transactional state: a
    /// rollback returns it to what it was, and a session `SET search_path`
    /// replaces what it does not know with a value.
    search_path_uncertain: bool,
}

impl SessionSettings {
    pub(super) const fn new() -> Self {
        Self {
            values: BTreeMap::new(),
            search_path_uncertain: false,
        }
    }

    /// The value of the setting `name` (lower case) in effect, `None` when it
    /// is at its default.
    pub(super) fn effective(&self, name: &str) -> Option<&str> {
        self.values.get(name).and_then(SettingValue::effective)
    }

    /// The search path in effect: unknown once something the audit does not
    /// follow may have changed it.
    pub(super) fn search_path(&self) -> SearchPath {
        if self.search_path_uncertain {
            SearchPath::unknown()
        } else {
            SearchPath::from_setting(self.effective(SEARCH_PATH))
        }
    }

    /// `SET name = value`: the value outlives the transaction and replaces an
    /// earlier `SET LOCAL`. For `search_path` it is the whole path, so what the
    /// audit did not know about it is gone.
    pub(super) fn set_session(&mut self, name: &str, value: String) {
        self.forget_search_path_uncertainty(name);
        self.values.insert(
            name.to_string(),
            SettingValue {
                session: Some(value),
                local: None,
            },
        );
    }

    /// `SET LOCAL name = value`: the assignment ends with the transaction, and
    /// the `SET` value (if any) is back after it.
    pub(super) fn set_local(&mut self, name: &str, assignment: Assignment) {
        self.values.entry(name.to_string()).or_default().local = Some(assignment);
    }

    /// `RESET name`, and `SET name TO DEFAULT`.
    pub(super) fn reset(&mut self, name: &str) {
        self.forget_search_path_uncertainty(name);
        self.values.remove(name);
    }

    /// `RESET ALL`, and `DISCARD ALL`.
    pub(super) fn reset_all(&mut self) {
        self.search_path_uncertain = false;
        self.values.clear();
    }

    fn forget_search_path_uncertainty(&mut self, name: &str) {
        if name == SEARCH_PATH {
            self.search_path_uncertain = false;
        }
    }

    pub(super) fn mark_search_path_uncertain(&mut self) {
        self.search_path_uncertain = true;
    }

    /// `COMMIT`: the `SET LOCAL` assignments end, the `SET` values stay.
    pub(super) fn commit(&mut self) {
        for setting in self.values.values_mut() {
            setting.local = None;
        }
        self.values.retain(|_, setting| setting.session.is_some());
    }

    /// `ROLLBACK`, and `ROLLBACK TO` a savepoint: every setting returns to its
    /// state in `saved`, taken at `BEGIN` or at the savepoint, and so does the
    /// uncertainty about the search path: a statement the audit does not follow
    /// that ran in the rolled-back span changed nothing that outlives it.
    pub(super) fn restore(&mut self, saved: &Self) {
        self.clone_from(saved);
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

/// What a `SET` assigns: `DEFAULT`, or the text of the values.
pub(super) fn assignment(values: &[Expr]) -> Assignment {
    match values {
        [Expr::Identifier(ident)] if ident.quote_style.is_none() && ident.value.eq_ignore_ascii_case("default") => {
            Assignment::Default
        }
        _ => Assignment::Value(setting_text(values)),
    }
}

/// The text of a `SET` value, without string quotes. A quoted identifier keeps
/// its double quotes, so `"Tenant"` stays apart from `Tenant`.
fn setting_text(values: &[Expr]) -> String {
    values.iter().map(expr_text).collect::<Vec<_>>().join(", ")
}

fn expr_text(expr: &Expr) -> String {
    match expr {
        Expr::Value(value) => match &value.value {
            Value::SingleQuotedString(text) | Value::DoubleQuotedString(text) => text.clone(),
            Value::Number(text, _) => text.clone(),
            other => other.to_string(),
        },
        Expr::Identifier(ident) => ident.to_string(),
        other => other.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn value(text: &str) -> Assignment {
        Assignment::Value(text.to_string())
    }

    #[test]
    fn set_local_over_a_session_value_returns_to_it_at_commit() {
        let mut settings = SessionSettings::new();
        settings.set_session("lock_timeout", "5s".to_string());
        settings.set_local("lock_timeout", value("1s"));
        assert_eq!(settings.effective("lock_timeout"), Some("1s"));
        settings.commit();
        assert_eq!(settings.effective("lock_timeout"), Some("5s"));
    }

    #[test]
    fn set_local_to_default_hides_the_session_value_until_commit() {
        let mut settings = SessionSettings::new();
        settings.set_session("lock_timeout", "5s".to_string());
        settings.set_local("lock_timeout", Assignment::Default);
        assert_eq!(settings.effective("lock_timeout"), None);
        settings.commit();
        assert_eq!(settings.effective("lock_timeout"), Some("5s"));
    }

    #[test]
    fn session_set_replaces_a_local_assignment_and_outlives_commit() {
        let mut settings = SessionSettings::new();
        settings.set_local("lock_timeout", value("1s"));
        settings.set_session("lock_timeout", "9s".to_string());
        settings.commit();
        assert_eq!(settings.effective("lock_timeout"), Some("9s"));
    }

    #[test]
    fn a_local_setting_without_a_session_value_is_gone_after_commit() {
        let mut settings = SessionSettings::new();
        settings.set_local("statement_timeout", value("0"));
        settings.commit();
        assert_eq!(settings.effective("statement_timeout"), None);
    }

    #[test]
    fn restore_returns_the_values_and_the_uncertainty_of_the_saved_state() {
        let mut settings = SessionSettings::new();
        settings.set_session("lock_timeout", "5s".to_string());
        let certain = settings.clone();
        settings.mark_search_path_uncertain();
        let uncertain = settings.clone();

        settings.set_local("lock_timeout", value("1s"));
        settings.set_session("statement_timeout", "9s".to_string());
        settings.restore(&certain);
        assert_eq!(settings.effective("lock_timeout"), Some("5s"));
        assert_eq!(settings.effective("statement_timeout"), None);
        assert_eq!(settings.search_path(), SearchPath::default());

        settings.mark_search_path_uncertain();
        settings.restore(&certain);
        assert_eq!(settings.search_path(), SearchPath::default());

        settings.restore(&uncertain);
        assert_eq!(settings.search_path(), SearchPath::unknown());
    }

    #[test]
    fn a_session_value_of_the_search_path_replaces_the_uncertainty() {
        let clears: [fn(&mut SessionSettings); 3] = [
            |settings| settings.set_session(SEARCH_PATH, "archive".to_string()),
            |settings| settings.reset(SEARCH_PATH),
            SessionSettings::reset_all,
        ];
        for clear in clears {
            let mut settings = SessionSettings::new();
            settings.mark_search_path_uncertain();
            clear(&mut settings);
            assert_ne!(settings.search_path(), SearchPath::unknown());
        }
    }

    #[test]
    fn other_settings_and_set_local_leave_the_uncertainty_in_place() {
        let leaves: [fn(&mut SessionSettings); 3] = [
            |settings| settings.set_session("lock_timeout", "5s".to_string()),
            |settings| settings.reset("lock_timeout"),
            |settings| settings.set_local(SEARCH_PATH, Assignment::Value("archive".to_string())),
        ];
        for leave in leaves {
            let mut settings = SessionSettings::new();
            settings.mark_search_path_uncertain();
            leave(&mut settings);
            assert_eq!(settings.search_path(), SearchPath::unknown());
        }
    }

    #[test]
    fn search_path_follows_the_setting_and_is_unknown_once_uncertain() {
        let mut settings = SessionSettings::new();
        assert_eq!(settings.search_path(), SearchPath::default());
        settings.set_session(SEARCH_PATH, "archive, public".to_string());
        assert_eq!(
            settings.search_path(),
            SearchPath::from_setting(Some("archive, public"))
        );
        settings.mark_search_path_uncertain();
        assert_eq!(settings.search_path(), SearchPath::unknown());
    }
}
