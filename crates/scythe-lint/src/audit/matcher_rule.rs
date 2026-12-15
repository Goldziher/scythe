//! `MatcherRule` — a single `LintRule` impl that delegates to a named matcher.
//!
//! Leaked strings: `LintRule::id`, `name`, and `description` must return
//! `&'static str`.  Since `RuleSpec` fields are runtime `String`s we
//! `Box::leak` them once at construction time.  This is intentional and
//! bounded: we register rules once at startup and the count is fixed.

use std::borrow::Cow;

use crate::rule::LintRule;
use crate::types::{LintContext, RuleCategory, Severity, Violation};

use super::file_context::StatementScope;
use super::lock_table::{StatementLock, locks_of, strongest_lock};
use super::registry::{MatcherFn, MatcherHit, UnparsedMatcherFn};
use super::spec::RuleSpec;
use scythe_core::dialect::SqlDialect;

/// Single-pass `{ident}` substitution.
///
/// Scans `template` left-to-right using byte offsets (safe because `{` and `}`
/// are single-byte ASCII characters that cannot appear as continuation bytes in
/// valid UTF-8).  Each `{ident}` token whose key is present in `bindings` is
/// replaced with the bound value.  Unknown keys are left as the literal
/// `{ident}` text.  Substituted content is never re-scanned.
pub fn render_template(template: &str, bindings: &ahash::AHashMap<String, String>) -> String {
    let mut out = String::with_capacity(template.len());
    let bytes = template.as_bytes();
    let len = bytes.len();
    let mut i = 0;

    while i < len {
        if bytes[i] == b'{'
            && let Some(close_offset) = bytes[i + 1..].iter().position(|&b| b == b'}')
        {
            let close = i + 1 + close_offset;
            let key = &template[i + 1..close];
            if !key.is_empty()
                && key.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
                && let Some(value) = bindings.get(key)
            {
                out.push_str(value);
                i = close + 1;
                continue;
            }
            out.push_str(&template[i..=close]);
            i = close + 1;
            continue;
        }
        let ch_len = utf8_char_len(bytes[i]);
        out.push_str(&template[i..i + ch_len]);
        i += ch_len;
    }

    out
}

/// Return the byte length of the UTF-8 character whose leading byte is `b`.
///
/// Leading byte ranges per the UTF-8 spec:
/// - `0x00–0x7F`: 1 byte (ASCII)
/// - `0x80–0xBF`: continuation byte — should not appear at a character
///   boundary; fall back to 1 so the scanner always makes progress.
/// - `0xC0–0xDF`: 2 bytes
/// - `0xE0–0xEF`: 3 bytes
/// - `0xF0–0xF7`: 4 bytes
fn utf8_char_len(b: u8) -> usize {
    match b {
        0x00..=0xBF => 1,
        0xC0..=0xDF => 2,
        0xE0..=0xEF => 3,
        _ => 4,
    }
}

/// The placeholder that asks for the lock the statement takes.
const LOCK_PLACEHOLDER: &str = "{lock}";

/// The `lock` and `blocks` bindings for the strongest of `locks`; none for a
/// statement that takes no lock the lock table knows.
fn lock_bindings(locks: &[StatementLock]) -> Vec<(&'static str, String)> {
    let Some(strongest) = strongest_lock(locks) else {
        return Vec::new();
    };
    vec![
        ("lock", strongest.mode.as_str().to_string()),
        ("blocks", strongest.mode.blocks().to_string()),
    ]
}

/// The locks of the statement `ctx` checks: the file context's, which also read
/// the text of statements the parser does not fully read, or, without a file
/// context, the parsed statement's.
fn statement_locks(ctx: &LintContext<'_>) -> Vec<StatementLock> {
    if ctx.file.state().is_some() {
        ctx.file.locks().to_vec()
    } else {
        locks_of(ctx.stmt, ctx.file.migration_settings())
    }
}

/// A `LintRule` backed by a TOML `RuleSpec` and a `MatcherFn`.
pub struct MatcherRule {
    spec: RuleSpec,
    matcher_fn: MatcherFn,
    unparsed_fn: Option<UnparsedMatcherFn>,
    id_leaked: &'static str,
    name_leaked: &'static str,
    description_leaked: &'static str,
}

impl MatcherRule {
    /// Construct a `MatcherRule`.
    ///
    /// The `id`, `name`, and `description` strings from `spec` are leaked via
    /// `Box::leak` so they satisfy the `&'static str` contract of `LintRule`.
    /// This is acceptable because rules are registered once at startup and
    /// never freed.
    pub fn new(spec: RuleSpec, matcher_fn: MatcherFn) -> Self {
        let id_leaked = Box::leak(spec.id.clone().into_boxed_str());
        let name_leaked = Box::leak(spec.name.clone().into_boxed_str());
        let description_leaked = Box::leak(spec.description.clone().into_boxed_str());
        Self {
            spec,
            matcher_fn,
            unparsed_fn: None,
            id_leaked,
            name_leaked,
            description_leaked,
        }
    }

    /// The rule also examines statements that have no parsed form, with `f`
    /// (see [`LintRule::check_unparsed_statement`]).
    pub fn with_unparsed(mut self, f: UnparsedMatcherFn) -> Self {
        self.unparsed_fn = Some(f);
        self
    }

    /// The violations of `hits`. A message that names `{lock}` gets the lock
    /// the statement takes (`{lock}` and `{blocks}`, from `locks`) for each hit
    /// whose matcher did not bind one itself.
    fn violations(&self, hits: Vec<MatcherHit>, locks: impl FnOnce() -> Vec<StatementLock>) -> Vec<Violation> {
        let defaults = if !hits.is_empty() && self.spec.message.contains(LOCK_PLACEHOLDER) {
            lock_bindings(&locks())
        } else {
            Vec::new()
        };
        hits.into_iter()
            .map(|mut hit| {
                for (key, value) in &defaults {
                    hit.bindings.entry(key.to_string()).or_insert_with(|| value.clone());
                }
                Violation {
                    rule_id: Cow::Owned(self.spec.id.clone()),
                    message: render_template(&self.spec.message, &hit.bindings),
                    fix: None,
                }
            })
            .collect()
    }
}

impl LintRule for MatcherRule {
    fn id(&self) -> &'static str {
        self.id_leaked
    }

    fn name(&self) -> &'static str {
        self.name_leaked
    }

    fn category(&self) -> RuleCategory {
        self.spec.category
    }

    fn default_severity(&self) -> Severity {
        self.spec.severity
    }

    fn description(&self) -> &'static str {
        self.description_leaked
    }

    fn cwe(&self) -> Vec<String> {
        if !self.spec.cwe.is_empty() {
            self.spec.cwe.clone()
        } else {
            crate::reporters::extract_cwe(&self.spec.description)
        }
    }

    fn is_applicable_to(&self, dialect: scythe_core::dialect::SqlDialect) -> bool {
        self.spec.dialects.is_empty() || self.spec.dialects.contains(&dialect)
    }

    fn check_query(&self, ctx: &LintContext<'_>) -> Vec<Violation> {
        if !self.is_applicable_to(ctx.dialect) || ctx.file.is_inert() {
            return Vec::new();
        }

        self.violations((self.matcher_fn)(ctx, &self.spec.matcher_args), || statement_locks(ctx))
    }

    fn check_unparsed_statement(&self, scope: StatementScope<'_>, dialect: SqlDialect) -> Vec<Violation> {
        match self.unparsed_fn {
            Some(unparsed_fn) if self.is_applicable_to(dialect) && !scope.is_inert() => {
                self.violations(unparsed_fn(scope, &self.spec.matcher_args), || scope.locks().to_vec())
            }
            _ => Vec::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audit::migration_settings::MigrationSettings;
    use ahash::AHashMap;

    #[test]
    fn render_literal_passthrough() {
        let bindings = AHashMap::new();
        assert_eq!(render_template("no placeholders", &bindings), "no placeholders");
    }

    #[test]
    fn render_single_binding() {
        let mut b = AHashMap::new();
        b.insert("func".to_string(), "pg_read_file".to_string());
        assert_eq!(
            render_template("call to {func} — dangerous", &b),
            "call to pg_read_file — dangerous"
        );
    }

    #[test]
    fn render_missing_binding_left_as_literal() {
        let bindings = AHashMap::new();
        assert_eq!(render_template("call to {func}", &bindings), "call to {func}");
    }

    #[test]
    fn render_brace_in_bound_value_not_rescanned() {
        let mut b = AHashMap::new();
        b.insert("func".to_string(), "{pattern}".to_string());
        b.insert("pattern".to_string(), "SHOULD_NOT_APPEAR".to_string());
        let result = render_template("call to {func}", &b);
        assert_eq!(result, "call to {pattern}");
        assert!(!result.contains("SHOULD_NOT_APPEAR"));
    }

    #[test]
    fn render_multiple_bindings() {
        let mut b = AHashMap::new();
        b.insert("func".to_string(), "xp_cmdshell".to_string());
        b.insert("reason".to_string(), "dangerous".to_string());
        assert_eq!(render_template("{func} is {reason}", &b), "xp_cmdshell is dangerous");
    }

    use scythe_core::analyzer::AnalyzedQuery;
    use scythe_core::catalog::Catalog;
    use scythe_core::dialect::SqlDialect;
    use scythe_core::parser::{Annotations, QueryCommand};
    use sqlparser::ast::Statement;
    use sqlparser::dialect::PostgreSqlDialect;
    use sqlparser::parser::Parser;

    fn parse_stmt(sql: &str) -> Statement {
        Parser::parse_sql(&PostgreSqlDialect {}, sql).unwrap().remove(0)
    }

    fn empty_catalog() -> Catalog {
        Catalog::from_ddl(&[]).unwrap()
    }

    fn dummy_analyzed() -> AnalyzedQuery {
        AnalyzedQuery::build(|aq| {
            aq.name = "q".to_string();
            aq.command = QueryCommand::Many;
            aq.sql = "SELECT 1".to_string();
            aq.columns = vec![];
            aq.params = vec![];
            aq.deprecated = None;
            aq.source_table = None;
            aq.composites = vec![];
            aq.enums = vec![];
            aq.optional_params = vec![];
            aq.group_by = None;
            aq.custom = vec![];
        })
    }

    fn dummy_annotations() -> Annotations {
        Annotations {
            name: "q".to_string(),
            command: QueryCommand::Many,
            param_docs: vec![],
            nullable_overrides: vec![],
            nonnull_overrides: vec![],
            json_mappings: vec![],
            deprecated: None,
            optional_params: vec![],
            group_by: None,
            positional_param_docs: vec![],
            custom: vec![],
        }
    }

    fn always_fires(_ctx: &LintContext<'_>, _args: &toml::Table) -> Vec<MatcherHit> {
        vec![MatcherHit::with_binding("func", "dangerous_fn")]
    }

    fn never_fires(_ctx: &LintContext<'_>, _args: &toml::Table) -> Vec<MatcherHit> {
        vec![]
    }

    fn minimal_spec(id: &str, message: &str, severity: Severity) -> RuleSpec {
        use toml::Table;
        RuleSpec {
            id: id.to_string(),
            name: "test-rule".to_string(),
            category: RuleCategory::Security,
            severity,
            dialects: vec![],
            cwe: vec![],
            description: "test description (CWE-78)".to_string(),
            message: message.to_string(),
            matcher: "always_fires".to_string(),
            matcher_args: Table::new(),
        }
    }

    fn make_ctx<'a>(
        sql: &'a str,
        stmt: &'a Statement,
        analyzed: &'a AnalyzedQuery,
        catalog: &'a Catalog,
        annotations: &'a Annotations,
    ) -> LintContext<'a> {
        LintContext::new(sql, stmt, analyzed, catalog, annotations, SqlDialect::PostgreSQL)
    }

    #[test]
    fn matcher_rule_fires_and_renders_message() {
        let spec = minimal_spec("SC-TEST01", "call to {func} — bad", Severity::Error);
        let rule = MatcherRule::new(spec, always_fires);

        let sql = "SELECT 1";
        let stmt = parse_stmt(sql);
        let catalog = empty_catalog();
        let analyzed = dummy_analyzed();
        let annotations = dummy_annotations();
        let ctx = make_ctx(sql, &stmt, &analyzed, &catalog, &annotations);

        let violations = rule.check_query(&ctx);
        assert_eq!(violations.len(), 1);
        assert_eq!(violations[0].rule_id, "SC-TEST01");
        assert_eq!(violations[0].message, "call to dangerous_fn — bad");
    }

    fn unparsed_fires(_scope: StatementScope<'_>, _args: &toml::Table) -> Vec<MatcherHit> {
        vec![MatcherHit::with_binding("func", "dangerous_fn")]
    }

    #[test]
    fn matcher_rule_skips_a_statement_the_runner_never_runs() {
        use crate::audit::file_context::MigrationTransaction;
        use crate::audit::matchers::test_support::build_file;

        let sql = "SELECT 1;\n-- migrate:up\nSELECT 2;\n";
        let file = build_file(sql, MigrationTransaction::Auto);
        let rule = MatcherRule::new(minimal_spec("SC-TEST08", "msg", Severity::Error), always_fires)
            .with_unparsed(unparsed_fires);

        let stmt = parse_stmt("SELECT 1");
        let catalog = empty_catalog();
        let analyzed = dummy_analyzed();
        let annotations = dummy_annotations();
        let parsed = |index: usize| {
            let ctx = make_ctx(sql, &stmt, &analyzed, &catalog, &annotations).with_file(file.scope(index));
            rule.check_query(&ctx).len()
        };
        let unparsed = |index: usize| {
            rule.check_unparsed_statement(file.scope(index), SqlDialect::PostgreSQL)
                .len()
        };

        assert_eq!([parsed(0), parsed(1)], [0, 1]);
        assert_eq!([unparsed(0), unparsed(1)], [0, 1]);
    }

    #[test]
    fn matcher_rule_dialect_filter_skips_when_not_matching() {
        let mut spec = minimal_spec("SC-TEST02", "msg", Severity::Warn);
        spec.dialects = vec![SqlDialect::MySQL];

        let rule = MatcherRule::new(spec, always_fires);

        let sql = "SELECT 1";
        let stmt = parse_stmt(sql);
        let catalog = empty_catalog();
        let analyzed = dummy_analyzed();
        let annotations = dummy_annotations();
        let ctx = make_ctx(sql, &stmt, &analyzed, &catalog, &annotations);
        let violations = rule.check_query(&ctx);
        assert!(violations.is_empty());
    }

    #[test]
    fn matcher_rule_silent_when_matcher_returns_empty() {
        let spec = minimal_spec("SC-TEST03", "msg", Severity::Error);
        let rule = MatcherRule::new(spec, never_fires);

        let sql = "SELECT 1";
        let stmt = parse_stmt(sql);
        let catalog = empty_catalog();
        let analyzed = dummy_analyzed();
        let annotations = dummy_annotations();
        let ctx = make_ctx(sql, &stmt, &analyzed, &catalog, &annotations);

        let violations = rule.check_query(&ctx);
        assert!(violations.is_empty());
    }

    /// Regression for #140: a user-supplied rule that declares `cwe` in TOML
    /// but whose description contains no `CWE-\d+` text must still expose
    /// its declared CWEs through the `LintRule` trait -- the surface every
    /// non-matcher-internal consumer (e.g. a SARIF reporter) actually uses.
    #[test]
    fn matcher_rule_cwe_prefers_declared_spec_cwe() {
        let mut spec = minimal_spec("USER-001", "msg", Severity::Error);
        spec.description = "no lo import allowed".to_string();
        spec.cwe = vec!["CWE-89".to_string(), "CWE-22".to_string()];
        let rule = MatcherRule::new(spec, never_fires);
        assert_eq!(rule.cwe(), vec!["CWE-89".to_string(), "CWE-22".to_string()]);
    }

    /// A canonical rule with no declared `cwe` array (all of today's
    /// built-ins) must still resolve a CWE by scanning its description, as
    /// before.
    #[test]
    fn matcher_rule_cwe_falls_back_to_description_when_spec_cwe_empty() {
        let mut spec = minimal_spec("SC-TEST05", "msg", Severity::Error);
        spec.cwe = vec![];
        spec.description = "call to dangerous fn (CWE-78)".to_string();
        let rule = MatcherRule::new(spec, never_fires);
        assert_eq!(rule.cwe(), vec!["CWE-78".to_string()]);
    }

    /// Declared `cwe` wins outright -- it is not merged with whatever the
    /// description happens to mention.
    #[test]
    fn matcher_rule_cwe_declared_spec_cwe_not_merged_with_description() {
        let mut spec = minimal_spec("USER-002", "msg", Severity::Error);
        spec.description = "mentions CWE-79 in prose".to_string();
        spec.cwe = vec!["CWE-89".to_string()];
        let rule = MatcherRule::new(spec, never_fires);
        assert_eq!(rule.cwe(), vec!["CWE-89".to_string()]);
    }

    /// Neither declared nor description-derived: an empty, well-formed list
    /// rather than a panic or a placeholder.
    #[test]
    fn matcher_rule_cwe_empty_when_neither_source_has_one() {
        let mut spec = minimal_spec("USER-003", "msg", Severity::Error);
        spec.description = "no cwe mentioned anywhere".to_string();
        spec.cwe = vec![];
        let rule = MatcherRule::new(spec, never_fires);
        assert!(rule.cwe().is_empty());
    }

    /// Regression for #167: a rule scoped to Postgres must expose that
    /// through `is_applicable_to`, not only via a silent `check_query`
    /// early-return, so a caller can count and report skipped rules per
    /// engine instead of `scythe audit` on a non-Postgres engine claiming
    /// "no findings" while most rules never ran.
    #[test]
    fn matcher_rule_is_applicable_to_honours_spec_dialects() {
        let mut spec = minimal_spec("SC-TEST06", "msg", Severity::Error);
        spec.dialects = vec![SqlDialect::PostgreSQL];
        let rule = MatcherRule::new(spec, never_fires);

        assert!(rule.is_applicable_to(SqlDialect::PostgreSQL));
        assert!(!rule.is_applicable_to(SqlDialect::MySQL));
    }

    /// An empty `dialects` list means "every dialect", matching the existing
    /// `check_query` gate semantics.
    #[test]
    fn matcher_rule_is_applicable_to_empty_dialects_means_every_dialect() {
        let spec = minimal_spec("SC-TEST07", "msg", Severity::Error);
        let rule = MatcherRule::new(spec, never_fires);

        assert!(rule.is_applicable_to(SqlDialect::PostgreSQL));
        assert!(rule.is_applicable_to(SqlDialect::MySQL));
    }

    #[test]
    fn matcher_rule_static_str_methods() {
        let spec = minimal_spec("SC-TEST04", "msg", Severity::Warn);
        let rule = MatcherRule::new(spec, never_fires);
        assert_eq!(rule.id(), "SC-TEST04");
        assert_eq!(rule.name(), "test-rule");
        assert!(rule.description().contains("CWE-78"));
        assert_eq!(rule.default_severity(), Severity::Warn);
        assert_eq!(rule.category(), RuleCategory::Security);
    }

    fn check_message(message: &str, matcher: MatcherFn, sql: &str) -> Vec<String> {
        let rule = MatcherRule::new(minimal_spec("SC-TEST09", message, Severity::Error), matcher);
        let stmt = parse_stmt(sql);
        let catalog = empty_catalog();
        let analyzed = dummy_analyzed();
        let annotations = dummy_annotations();
        let ctx = make_ctx(sql, &stmt, &analyzed, &catalog, &annotations);
        rule.check_query(&ctx)
            .into_iter()
            .map(|violation| violation.message)
            .collect()
    }

    #[test]
    fn a_message_that_names_the_lock_gets_the_lock_the_statement_takes() {
        assert_eq!(
            check_message(
                "{func} takes {lock}, which {blocks}",
                always_fires,
                "ALTER TABLE accounts ADD COLUMN tier text"
            ),
            ["dangerous_fn takes ACCESS EXCLUSIVE, which blocks reads and writes"]
        );
        assert_eq!(
            check_message(
                "{func} takes {lock}",
                always_fires,
                "CREATE INDEX accounts_idx ON accounts (tier)"
            ),
            ["dangerous_fn takes SHARE"]
        );
    }

    #[test]
    fn a_lock_bound_by_the_matcher_is_not_replaced() {
        fn binds_lock(_ctx: &LintContext<'_>, _args: &toml::Table) -> Vec<MatcherHit> {
            vec![MatcherHit::with_binding("lock", "the earlier statement")]
        }
        assert_eq!(
            check_message("holds {lock}", binds_lock, "ALTER TABLE accounts ADD COLUMN tier text"),
            ["holds the earlier statement"]
        );
    }

    #[test]
    fn lock_bindings_name_the_strongest_lock_of_the_statement() {
        let locks = locks_of(
            &parse_stmt("ALTER TABLE orders ADD CONSTRAINT orders_a_fk FOREIGN KEY (a_id) REFERENCES accounts (id)"),
            &MigrationSettings::new(),
        );
        assert_eq!(
            lock_bindings(&locks),
            [
                ("lock", "SHARE ROW EXCLUSIVE".to_string()),
                ("blocks", "blocks writes (reads still run)".to_string())
            ]
        );
        assert!(lock_bindings(&[]).is_empty());
    }

    #[test]
    fn a_statement_without_a_known_lock_leaves_the_placeholder_alone() {
        assert_eq!(
            check_message("{func} takes {lock}", always_fires, "SELECT 1"),
            ["dangerous_fn takes {lock}"]
        );
    }
}
