//! Fixtures shared by the unit tests of the code-generation backends.

use scythe_core::analyzer::AnalyzedParam;

/// The single `id` parameter that a `WHERE id = <placeholder>` fixture binds.
pub(super) fn id_param() -> AnalyzedParam {
    AnalyzedParam {
        name: "id".to_string(),
        neutral_type: "int32".to_string(),
        nullable: false,
        position: 1,
        source_relation: None,
        sql_type: None,
    }
}

/// The parameters the analyzer would number for `sql`: one `id` for a
/// statement with a placeholder, none otherwise.
pub(super) fn params_for(sql: &str) -> Vec<AnalyzedParam> {
    if sql.contains('?') || sql.contains("$1") {
        vec![id_param()]
    } else {
        Vec::new()
    }
}
