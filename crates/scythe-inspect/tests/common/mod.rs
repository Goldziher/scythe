//! Helpers shared by the live-database test files.

use scythe_inspect::{CheckCategory, CheckSpec};
use scythe_lint::types::Severity;

/// A minimal user check for `engine`. A test sets the one field it is about
/// with struct-update syntax (`CheckSpec { min_pg_version: Some(99), ..probe_check(..) }`).
pub fn probe_check(id: &str, engine: &str, sql: &str, message: &str) -> CheckSpec {
    CheckSpec {
        id: id.to_string(),
        name: "probe".to_string(),
        category: CheckCategory::Schema,
        severity: Severity::Warn,
        engines: vec![engine.to_string()],
        description: "test".to_string(),
        message: message.to_string(),
        sql: sql.to_string(),
        cwe: Vec::new(),
        explanation: None,
        remediation: None,
        min_pg_version: None,
        object_binding: None,
        schema_binding: None,
        params: Vec::new(),
        requires_extension: None,
        analyzer: None,
        source: None,
    }
}
