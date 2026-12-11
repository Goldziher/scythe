use std::borrow::Cow;

use scythe_core::dialect::SqlDialect;
use serde::Deserialize;

use crate::audit::StatementScope;

// ---------------------------------------------------------------------------
// ---------------------------------------------------------------------------

/// Severity of a lint/audit finding.
///
/// Variants are declared in increasing order of seriousness so the derived
/// `PartialOrd`/`Ord` impls give the expected ranking (`Off < Warn < Error`).
/// Callers can filter findings by a minimum severity with `severity >= min`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Severity {
    Off,
    Warn,
    Error,
}

impl Severity {
    /// Parse a CLI string into a Severity. Accepts lowercase variants.
    pub fn parse_cli(s: &str) -> Option<Self> {
        match s.to_ascii_lowercase().as_str() {
            "off" => Some(Self::Off),
            "warn" | "warning" => Some(Self::Warn),
            "error" => Some(Self::Error),
            _ => None,
        }
    }
}

/// Every alias [`SqlDialect::from_str`] recognizes, kept in one place so a
/// config- or CLI-supplied engine name can be validated against exactly what
/// that parser accepts, instead of two independently maintained copies of
/// the same list drifting apart.
pub const KNOWN_ENGINE_ALIASES: &[&str] = &[
    "postgresql",
    "postgres",
    "pg",
    "cockroachdb",
    "crdb",
    "mysql",
    "mariadb",
    "sqlite",
    "sqlite3",
    "duckdb",
    "redshift",
    "mssql",
    "sqlserver",
    "tsql",
    "oracle",
    "snowflake",
];

/// Parse an `engine = "..."` value into the [`SqlDialect`] it names.
///
/// Unlike `SqlDialect::from_str(..).unwrap_or(SqlDialect::PostgreSQL)`, an
/// unrecognized value is an error, not a silent fallback to PostgreSQL: a
/// typo like `mysql8` used to be analyzed as PostgreSQL with no diagnostic,
/// so a query written for one dialect was checked against another's rules
/// and syntax while the run reported success (#165, item 3).
pub fn parse_engine_dialect(engine: &str) -> Result<SqlDialect, String> {
    SqlDialect::from_str(engine).ok_or_else(|| {
        format!(
            "unknown engine '{engine}' (expected {})",
            KNOWN_ENGINE_ALIASES.join("|")
        )
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RuleCategory {
    Naming,
    Safety,
    Style,
    Performance,
    Antipattern,
    Codegen,
    Security,
    /// Schema-migration safety: irreversible or lock-prone DDL operations.
    Migration,
    // ~keep The two categories below are the check-time ones: neither can be
    // produced by `scythe lint` or `scythe audit`, and their rules live in
    // their own registries rather than `default_registry()`. Both are
    // appended after the existing variants on purpose — `scythe audit
    // --list-rules` groups its output by `category as u8`, so inserting a
    // variant anywhere else would silently reorder the printed catalog.
    /// Provenance of *generated artifacts*: whether the committed output
    /// still matches the schema, engine, backend, and scythe version it was
    /// generated from.
    Provenance,
    /// Schema drift: the committed DDL disagrees with a live database.
    ///
    /// Its own category rather than a reuse of `Safety` so that an existing
    /// `[lint.categories] safety = "off"` in someone's `scythe.toml` cannot
    /// silently disable drift reporting the first time they pass
    /// `--database-url`.
    Drift,
    // ~keep `Parse` differs from Provenance/Drift above in one way: its two
    // rules fire from `scythe check`, `scythe lint`, *and* `scythe audit`,
    // not from a single check-time command. It still belongs outside
    // `default_registry()` for the same reason those two do -- no command
    // reaches it through `check_query`/`check_catalog`, because a query that
    // fails to parse or analyze never becomes the `LintContext` any rule
    // needs. Appended last for the same reason as Provenance/Drift: `scythe
    // audit --list-rules` groups by `category as u8`, so a variant inserted
    // anywhere else would reorder the printed catalog.
    /// A query could not become an `AnalyzedQuery` at all -- it failed to
    /// parse, or parsed but failed semantic analysis -- so no other rule had
    /// anything to examine.
    Parse,
}

impl std::fmt::Display for RuleCategory {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RuleCategory::Naming => write!(f, "naming"),
            RuleCategory::Safety => write!(f, "safety"),
            RuleCategory::Style => write!(f, "style"),
            RuleCategory::Performance => write!(f, "performance"),
            RuleCategory::Antipattern => write!(f, "antipattern"),
            RuleCategory::Codegen => write!(f, "codegen"),
            RuleCategory::Security => write!(f, "security"),
            RuleCategory::Migration => write!(f, "migration"),
            RuleCategory::Provenance => write!(f, "provenance"),
            RuleCategory::Drift => write!(f, "drift"),
            RuleCategory::Parse => write!(f, "parse"),
        }
    }
}

#[derive(Debug, Clone)]
pub struct LintFix {
    pub description: String,
    pub replacement: String,
}

#[derive(Debug, Clone)]
pub struct Violation {
    pub rule_id: Cow<'static, str>,
    pub message: String,
    pub fix: Option<LintFix>,
}

pub struct LintContext<'a> {
    pub sql: &'a str,
    pub stmt: &'a sqlparser::ast::Statement,
    pub analyzed: &'a scythe_core::analyzer::AnalyzedQuery,
    pub catalog: &'a scythe_core::catalog::Catalog,
    pub annotations: &'a scythe_core::parser::Annotations,
    pub dialect: SqlDialect,
    /// The statement's place in its file: transaction state, session settings
    /// and objects created earlier. [`StatementScope::none`] when the caller
    /// audits a statement on its own.
    pub file: StatementScope<'a>,
}

impl<'a> LintContext<'a> {
    /// A context for a statement audited on its own: no file context
    /// ([`StatementScope::none`]). Build contexts with this and
    /// [`with_file`](Self::with_file) rather than with a struct literal, so a
    /// field added later does not break the caller.
    pub fn new(
        sql: &'a str,
        stmt: &'a sqlparser::ast::Statement,
        analyzed: &'a scythe_core::analyzer::AnalyzedQuery,
        catalog: &'a scythe_core::catalog::Catalog,
        annotations: &'a scythe_core::parser::Annotations,
        dialect: SqlDialect,
    ) -> Self {
        Self {
            sql,
            stmt,
            analyzed,
            catalog,
            annotations,
            dialect,
            file: StatementScope::none(),
        }
    }

    /// The same context for a statement at `file`'s position in its file.
    pub fn with_file(self, file: StatementScope<'a>) -> Self {
        Self { file, ..self }
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct SqruffConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub rules: ahash::AHashMap<String, String>,
}

// Hand-written rather than derived: `#[serde(default = "default_true")]` only
// applies when `enabled` is absent from TOML input, so a derived `Default`
// would produce `enabled: false` -- the opposite of what an absent
// `[lint.sqruff]` table means everywhere else in the codebase.
impl Default for SqruffConfig {
    fn default() -> Self {
        Self {
            enabled: default_true(),
            rules: ahash::AHashMap::new(),
        }
    }
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Deserialize, Default)]
pub struct LintConfig {
    #[serde(default)]
    pub categories: ahash::AHashMap<RuleCategory, Severity>,
    #[serde(default)]
    pub rules: ahash::AHashMap<String, Severity>,
    #[serde(default)]
    pub sqruff: Option<SqruffConfig>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn severity_serde_round_trip() {
        let json = r#""warn""#;
        let sev: Severity = serde_json::from_str(json).unwrap();
        assert_eq!(sev, Severity::Warn);

        let json = r#""error""#;
        let sev: Severity = serde_json::from_str(json).unwrap();
        assert_eq!(sev, Severity::Error);

        let json = r#""off""#;
        let sev: Severity = serde_json::from_str(json).unwrap();
        assert_eq!(sev, Severity::Off);
    }

    #[test]
    fn rule_category_serde_round_trip() {
        let json = r#""naming""#;
        let cat: RuleCategory = serde_json::from_str(json).unwrap();
        assert_eq!(cat, RuleCategory::Naming);

        let json = r#""safety""#;
        let cat: RuleCategory = serde_json::from_str(json).unwrap();
        assert_eq!(cat, RuleCategory::Safety);

        let json = r#""performance""#;
        let cat: RuleCategory = serde_json::from_str(json).unwrap();
        assert_eq!(cat, RuleCategory::Performance);
    }

    #[test]
    fn rule_category_variants_exist() {
        let cats = [
            RuleCategory::Naming,
            RuleCategory::Safety,
            RuleCategory::Style,
            RuleCategory::Performance,
            RuleCategory::Antipattern,
            RuleCategory::Codegen,
            RuleCategory::Security,
        ];
        for (i, a) in cats.iter().enumerate() {
            for (j, b) in cats.iter().enumerate() {
                if i == j {
                    assert_eq!(a, b);
                } else {
                    assert_ne!(a, b);
                }
            }
        }
    }

    #[test]
    fn rule_category_display() {
        assert_eq!(RuleCategory::Naming.to_string(), "naming");
        assert_eq!(RuleCategory::Safety.to_string(), "safety");
        assert_eq!(RuleCategory::Style.to_string(), "style");
        assert_eq!(RuleCategory::Performance.to_string(), "performance");
        assert_eq!(RuleCategory::Antipattern.to_string(), "antipattern");
        assert_eq!(RuleCategory::Codegen.to_string(), "codegen");
        assert_eq!(RuleCategory::Security.to_string(), "security");
    }

    #[test]
    fn rule_category_security_serde() {
        let json = r#""security""#;
        let cat: RuleCategory = serde_json::from_str(json).unwrap();
        assert_eq!(cat, RuleCategory::Security);
    }

    #[test]
    fn violation_creation() {
        let v = Violation {
            rule_id: Cow::Borrowed("SC-T01"),
            message: "test violation".to_string(),
            fix: None,
        };
        assert_eq!(v.rule_id, "SC-T01");
        assert_eq!(v.message, "test violation");
        assert!(v.fix.is_none());
    }

    #[test]
    fn violation_with_fix() {
        let v = Violation {
            rule_id: Cow::Owned("SC-T02".to_string()),
            message: "needs fix".to_string(),
            fix: Some(LintFix {
                description: "apply fix".to_string(),
                replacement: "fixed sql".to_string(),
            }),
        };
        assert!(v.fix.is_some());
        let fix = v.fix.unwrap();
        assert_eq!(fix.description, "apply fix");
        assert_eq!(fix.replacement, "fixed sql");
    }

    #[test]
    fn lint_config_default_is_empty() {
        let config = LintConfig::default();
        assert!(config.categories.is_empty());
        assert!(config.rules.is_empty());
    }

    #[test]
    fn lint_config_deserialize() {
        let json = r#"{"categories": {"safety": "error"}, "rules": {"SC-S01": "off"}}"#;
        let config: LintConfig = serde_json::from_str(json).unwrap();
        assert_eq!(config.categories.len(), 1);
        assert_eq!(config.categories.get(&RuleCategory::Safety), Some(&Severity::Error));
        assert_eq!(config.rules.len(), 1);
        assert_eq!(config.rules.get("SC-S01"), Some(&Severity::Off));
    }
}
