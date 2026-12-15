//! PostgreSQL driver — connects via `tokio-postgres` and runs checks from the
//! TOML-driven registry.
//!
//! # Read-only guarantee
//!
//! Every check runs inside its own `BEGIN READ ONLY` transaction, and the
//! session also sets `default_transaction_read_only = on` once connected.
//! A statement that writes, in a built-in or a user-defined check, is refused by
//! the server, and a check cannot switch the mode back: a transaction's
//! read-only mode cannot be raised to read-write once it has run a query. This
//! guarantees no writes. It does not make every function harmless:
//! `pg_terminate_backend`, `pg_cancel_backend`, `pg_advisory_lock` and other
//! functions with effects outside the transaction are not blocked, so only run
//! checks you trust.

use std::collections::HashMap;

use async_trait::async_trait;
use scythe_lint::reporters::Finding;
use scythe_lint::types::Severity;
use tokio_postgres::{Client, NoTls};

use crate::driver::{CheckCatalogEntry, DbDriver, SkippedCheck};
use crate::error::InspectError;
use crate::registry::CheckRegistry;
use crate::spec::CheckSpec;
use crate::suppression::SuppressionEngine;

pub mod analyzers;
pub mod runner;
pub mod settings;
pub mod sources;

pub use settings::InspectSettings;

/// Build the [`Finding`] reported when a check's SQL cannot be executed.
///
/// A check may fail for reasons that have nothing to do with the schema under
/// inspection: a catalog view missing on an unusual build, a role without
/// permission to read it, or a bug in the check's own SQL.  Reporting the
/// failure as a warning keeps the remaining checks useful instead of losing the
/// whole run to one bad query.
///
/// The finding keeps the failing check's `rule_id` so existing suppression
/// rules continue to address it by ID.
fn check_failure_finding(spec: &CheckSpec, error: &InspectError) -> Finding {
    let detail = error.to_string();

    Finding {
        file: String::new(),
        query_name: None,
        rule_id: spec.id.clone(),
        rule_name: Some(format!("{}-check-failed", spec.name)),
        rule_description: Some(spec.description.clone()),
        severity: Severity::Warn,
        message: format!("check `{}` could not be executed: {detail}", spec.id),
        line: None,
        column: None,
        cwe: Vec::new(),
        source: Some("inspect".to_string()),
        properties: Default::default(),
    }
}

/// The check ID for SC-INS10 (rls-disabled-in-public). When `api_schemas` is
/// configured, the post-run filter restricts SC-INS10 findings to schemas in
/// that list.  When `api_schemas` is empty the filter defaults to `["public"]`.
///
/// SC-INS10's SQL reports tables without RLS across ALL user schemas so the
/// filter (not the SQL) determines scope.  This keeps the SQL simple while
/// making the scope configurable without SQL parameterisation.
const SC_INS10_ID: &str = "SC-INS10";

/// PostgreSQL driver. Holds a `tokio_postgres::Client` after `connect()`
/// succeeds; methods that need the client return
/// [`InspectError::NotConnected`] otherwise.
///
/// The check registry is built once at construction time from the embedded
/// canonical TOML; it is stored on the driver so `checks()` can return
/// a borrowed slice backed by the registry.
pub struct PostgresDriver {
    client: Option<Client>,
    /// Canonical check registry, built at `new()`.
    registry: CheckRegistry,
    /// Catalog entries derived from `registry` at construction, stored so
    /// `checks()` can return a `&[CheckCatalogEntry]` without lifetime
    /// gymnastics.
    catalog: Vec<CheckCatalogEntry>,
    /// Postgres server version number (e.g. `160004` for PG 16.4).
    ///
    /// `None` until `connect()` succeeds and `SHOW server_version_num` is
    /// queried; used to gate `min_pg_version` checks.
    pg_version: Option<u32>,
    /// Suppression engine built from `[[inspect.suppression]]` rules.
    ///
    /// `None` means no suppression rules are configured.
    suppression: Option<SuppressionEngine>,
    /// Thresholds, schema lists and `plpgsql_check` options the checks read,
    /// or `None` for the defaults, which `run_all` loads because loading them
    /// can fail.
    ///
    /// `api_schemas` is also what SC-INS10 (rls-disabled-in-public) filters
    /// on: its findings whose `schema_name` binding is NOT in the effective
    /// list are dropped. The effective list defaults to `["public"]`.
    settings: Option<InspectSettings>,
    /// Checks the last `run_all` skipped, with the reason.
    skipped: Vec<SkippedCheck>,
}

impl PostgresDriver {
    /// Construct an unconnected driver and load the canonical check registry.
    /// Call [`DbDriver::connect`] before [`DbDriver::run_all`].
    pub fn new() -> Self {
        Self::with_registry(CheckRegistry::canonical())
    }

    /// Build a driver with a pre-configured registry (e.g. after applying
    /// severity overrides and user checks from `[inspect]` config).
    ///
    /// The catalog is derived from the provided registry.
    pub fn with_registry(registry: CheckRegistry) -> Self {
        let catalog = registry
            .for_engine("postgres")
            .map(|spec| CheckCatalogEntry {
                id: spec.id.clone(),
                name: spec.name.clone(),
                severity: spec.severity,
                description: spec.description.clone(),
            })
            .collect();
        Self {
            client: None,
            registry,
            catalog,
            pg_version: None,
            suppression: None,
            settings: None,
            skipped: Vec::new(),
        }
    }

    /// Set the suppression engine.  Call before `connect()` / `run_all()`.
    ///
    /// The engine is bound to this driver's registry here, which is what tells
    /// it *which* result column `[[inspect.suppression]] object = "…"` and
    /// `schema = "…"` compare against. Without that binding it falls back to
    /// searching the row, and searching the row is what made suppression depend
    /// on hash-map iteration order.
    pub fn set_suppression(&mut self, mut engine: SuppressionEngine) {
        engine.bind_to_registry(&self.registry);
        self.suppression = Some(engine);
    }

    /// Replace the settings the checks read (thresholds, schema lists,
    /// `plpgsql_check` options). Call before `run_all()`.
    pub fn set_settings(&mut self, settings: InspectSettings) {
        self.settings = Some(settings);
    }

    /// Borrow the underlying client (test/inspection helper).
    pub fn client(&self) -> Option<&Client> {
        self.client.as_ref()
    }
}

impl Default for PostgresDriver {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl DbDriver for PostgresDriver {
    fn engine(&self) -> &str {
        "postgres"
    }

    async fn connect(&mut self, url: &str) -> Result<(), InspectError> {
        let config: tokio_postgres::Config = url.parse().map_err(|e| InspectError::Connect {
            engine: "postgres",
            source: Box::new(e),
        })?;
        let (client, connection) = config.connect(NoTls).await.map_err(|e| InspectError::Connect {
            engine: "postgres",
            source: Box::new(e),
        })?;

        tokio::spawn(async move {
            if let Err(e) = connection.await {
                eprintln!("scythe-inspect: postgres connection task error: {e}");
            }
        });

        client
            .batch_execute("SET SESSION default_transaction_read_only = on")
            .await
            .map_err(|e| InspectError::Connect {
                engine: "postgres",
                source: Box::new(e),
            })?;

        let version_row =
            client
                .query_one("SHOW server_version_num", &[])
                .await
                .map_err(|e| InspectError::Connect {
                    engine: "postgres",
                    source: Box::new(e),
                })?;
        let version_str: &str = version_row.get(0);
        let pg_version: u32 = version_str.parse().map_err(|e| InspectError::Connect {
            engine: "postgres",
            source: Box::<dyn std::error::Error + Send + Sync>::from(format!(
                "failed to parse server_version_num {version_str:?}: {e}"
            )),
        })?;

        self.client = Some(client);
        self.pg_version = Some(pg_version);
        Ok(())
    }

    fn checks(&self) -> &[CheckCatalogEntry] {
        &self.catalog
    }

    async fn run_all(&mut self) -> Result<Vec<Finding>, InspectError> {
        self.skipped.clear();
        let client = self
            .client
            .as_ref()
            .ok_or(InspectError::NotConnected { engine: "postgres" })?;

        let pg_version = self.pg_version.unwrap_or(u32::MAX);

        let default_settings;
        let settings = match &self.settings {
            Some(settings) => settings,
            None => {
                default_settings = InspectSettings::try_default()?;
                &default_settings
            }
        };
        let effective_api_schemas = settings.effective_api_schemas();

        let mut all_pairs = Vec::new();
        let mut state = runner::RunState::default();

        for spec in self.registry.for_engine("postgres") {
            if !settings.runs(spec) {
                continue;
            }

            if let Some(min_major) = spec.min_pg_version
                && pg_version < min_major.saturating_mul(10_000)
            {
                state.skip(
                    &spec.id,
                    format!(
                        "it needs PostgreSQL {min_major} or later, and the server is PostgreSQL {}",
                        pg_version / 10_000
                    ),
                );
                continue;
            }

            let pairs = match runner::run_check_with_bindings(client, spec, settings, &mut state).await {
                Ok(pairs) => pairs,
                Err(error) => {
                    all_pairs.push((check_failure_finding(spec, &error), HashMap::new()));
                    continue;
                }
            };

            for (finding, bindings) in pairs {
                // The schema column comes from the check's own declaration, not
                // from a substring search over a randomly-ordered map — the
                // same defect that made suppression non-deterministic.
                if finding.rule_id == SC_INS10_ID
                    && let Some(column) = spec.schema_binding.as_deref()
                    && let Some(schema) = bindings.get(column).map(String::as_str)
                    && !effective_api_schemas.iter().any(|api| api == schema)
                {
                    continue;
                }

                all_pairs.push((finding, bindings));
            }
        }

        self.skipped = state.into_skipped();

        let findings = if let Some(sup) = &self.suppression {
            sup.filter(all_pairs)
        } else {
            all_pairs.into_iter().map(|(f, _)| f).collect()
        };

        Ok(findings)
    }

    fn skipped_checks(&self) -> &[SkippedCheck] {
        &self.skipped
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn engine_name_is_postgres() {
        assert_eq!(PostgresDriver::new().engine(), "postgres");
    }

    #[test]
    fn catalog_lists_canonical_checks() {
        use crate::spec::CANONICAL_CHECK_IDS;
        let d = PostgresDriver::new();
        let catalog = d.checks();
        assert_eq!(catalog.len(), CANONICAL_CHECK_IDS.len());
        assert_eq!(catalog[0].id, "SC-INS01");
        assert_eq!(catalog[1].id, "SC-INS02");
        assert_eq!(catalog[2].id, "SC-INS03");
    }

    /// Regression guard for the SC-INS13 outage: PostgreSQL only defines the
    /// two-argument `round(v, s)` for `numeric`, so `round(float8, int)` fails
    /// with SQLSTATE 42883 on every server version.  Because `run_all` used to
    /// abort on the first failing check, this single expression took the entire
    /// `scythe inspect` command down.
    #[test]
    fn no_check_calls_two_arg_round_on_a_float() {
        let registry = CheckRegistry::canonical();
        for spec in registry.for_engine("postgres") {
            assert!(
                !spec.sql.contains("round((last_value::float8"),
                "check {} calls round() on a float8 — PostgreSQL has no round(double precision, integer)",
                spec.id
            );
        }
    }

    /// A check whose SQL the server rejects must degrade to a single warning
    /// rather than aborting the run, so the remaining checks still report.
    #[test]
    fn failed_check_becomes_a_warning_finding() {
        let registry = CheckRegistry::canonical();
        let spec = registry.for_engine("postgres").next().expect("at least one check");

        let error = InspectError::MessageBindingMissing {
            check_id: spec.id.clone(),
            binding: "schema_name".to_string(),
        };
        let finding = check_failure_finding(spec, &error);

        assert_eq!(finding.rule_id, spec.id);
        assert_eq!(finding.severity, Severity::Warn);
        assert_eq!(finding.source.as_deref(), Some("inspect"));
        assert!(
            finding.message.contains("could not be executed"),
            "message should explain the check did not run: {}",
            finding.message
        );
    }

    /// The finding's detail is the error's own rendering: `Query` already walks
    /// the driver's source chain, so walking it again would print the server
    /// message twice.
    #[test]
    fn failed_check_warning_reports_the_server_message_once() {
        let registry = CheckRegistry::canonical();
        let spec = registry.for_engine("postgres").next().expect("at least one check");
        let error = InspectError::Query {
            engine: "postgres",
            check_id: spec.id.clone(),
            source: crate::error::test_support::opaque("ERROR: permission denied for table pg_constraint"),
        };

        let finding = check_failure_finding(spec, &error);

        assert_eq!(
            finding.message,
            format!(
                "check `{id}` could not be executed: postgres catalog query {id} failed: \
                 db error: ERROR: permission denied for table pg_constraint",
                id = spec.id
            )
        );
    }

    /// Every parameter, analyzer and row source a canonical check names must
    /// exist, or the check would degrade to a "could not be executed" warning on
    /// every run.
    #[test]
    fn canonical_checks_name_only_known_params_analyzers_and_sources() {
        let registry = CheckRegistry::canonical();
        let settings = InspectSettings::try_default().expect("default settings load");
        for spec in registry.for_engine("postgres") {
            settings
                .bind(&spec.id, &spec.params)
                .unwrap_or_else(|e| panic!("{}: {e}", spec.id));
            if let Some(name) = spec.analyzer.as_deref() {
                assert!(
                    analyzers::lookup(name).is_some(),
                    "{}: unknown analyzer {name}",
                    spec.id
                );
            }
            if let Some(name) = spec.source.as_deref() {
                assert!(sources::is_known(name), "{}: unknown source {name}", spec.id);
            }
        }
    }

    /// The `$n` placeholders a check's SQL reads must be exactly `$1..=$k`, where
    /// `k` counts the listed `params` plus the row source's parameter: a gap or a
    /// surplus is a server error at run time.
    #[test]
    fn canonical_checks_read_exactly_the_placeholders_they_are_bound() {
        let placeholder = regex::Regex::new(r"\$(\d+)").expect("placeholder regex is valid");
        let registry = CheckRegistry::canonical();
        for spec in registry.for_engine("postgres") {
            let used: std::collections::BTreeSet<usize> = placeholder
                .captures_iter(&spec.sql)
                .map(|capture| capture[1].parse().expect("digits"))
                .collect();
            let bound = spec.params.len() + usize::from(spec.source.is_some());
            let expected: std::collections::BTreeSet<usize> = (1..=bound).collect();
            assert_eq!(
                used, expected,
                "{}: SQL reads {used:?} but binds {bound} parameters",
                spec.id
            );
        }
    }

    /// Objects an extension owns cannot be changed by the user, so a finding on
    /// one is unfixable noise. Every check that reports on user objects must
    /// exclude them through `pg_depend`, in its own SQL or in the row source it
    /// reads; SC-INS09 and SC-INS24 report on the extensions themselves.
    ///
    /// This is a textual tripwire: it catches a check or source that forgot the
    /// exclusion, not one that has it wrong. The live test
    /// `checks_skip_extension_owned_objects_and_keep_reporting_user_owned_ones`
    /// (`tests/pg_live.rs`) is what proves the exclusion works.
    #[test]
    fn every_object_check_excludes_extension_owned_objects() {
        let registry = CheckRegistry::canonical();
        let about_extensions = ["SC-INS09", "SC-INS24"];
        for spec in registry.for_engine("postgres") {
            if about_extensions.contains(&spec.id.as_str()) {
                continue;
            }
            let objects_sql = spec
                .source
                .as_deref()
                .and_then(sources::object_sql)
                .unwrap_or(spec.sql.as_str());
            assert!(
                objects_sql.contains("d.deptype = 'e'") || objects_sql.contains("dep.deptype = 'e'"),
                "{} does not exclude extension-owned objects (pg_depend deptype 'e')",
                spec.id
            );
        }
    }

    /// One source per group of checks, so the catalog is read once for all of them.
    #[test]
    fn checks_that_read_the_same_rows_share_one_source() {
        let registry = CheckRegistry::canonical();
        let checks_reading = |source: &str| -> Vec<&str> {
            registry
                .for_engine("postgres")
                .filter(|spec| spec.source.as_deref() == Some(source))
                .map(|spec| spec.id.as_str())
                .collect()
        };
        assert_eq!(checks_reading("policies"), vec!["SC-INS17", "SC-INS18", "SC-INS19"]);
        assert_eq!(checks_reading("plpgsql_check"), vec!["SC-INS20", "SC-INS21"]);
    }

    #[test]
    fn only_the_plpgsql_check_checks_require_an_extension() {
        let registry = CheckRegistry::canonical();
        let gated: Vec<&str> = registry
            .for_engine("postgres")
            .filter(|spec| spec.requires_extension.is_some())
            .map(|spec| spec.id.as_str())
            .collect();
        assert_eq!(gated, vec!["SC-INS20", "SC-INS21"]);
        for id in gated {
            assert_eq!(
                registry.get(id).and_then(|spec| spec.requires_extension.as_deref()),
                Some("plpgsql_check")
            );
        }
    }

    #[test]
    fn plpgsql_check_checks_are_switched_off_by_config_and_nothing_else_is() {
        let registry = CheckRegistry::canonical();
        let mut settings = InspectSettings::try_default().expect("default settings load");
        settings.plpgsql_check.enabled = false;

        for spec in registry.for_engine("postgres") {
            let expected = spec.requires_extension.is_none();
            assert_eq!(settings.runs(spec), expected, "{}", spec.id);
        }
        assert!(
            InspectSettings::try_default()
                .expect("default settings load")
                .runs(registry.get("SC-INS20").unwrap())
        );
    }

    /// A remediation is printed by `--explain` as written, and its placeholders
    /// name the columns the check projects: one no column supplies is a typo.
    #[test]
    fn every_remediation_placeholder_is_a_column_the_check_projects() {
        let registry = CheckRegistry::canonical();
        for spec in registry.for_engine("postgres") {
            let Some(remediation) = spec.remediation.as_deref() else {
                continue;
            };
            let probe = CheckSpec {
                message: remediation.to_string(),
                ..spec.clone()
            };
            crate::spec::validate_message_bindings(&probe)
                .unwrap_or_else(|e| panic!("{}: remediation names an unprojected column: {e}", spec.id));
        }
    }

    fn sql_of(id: &str) -> String {
        CheckRegistry::canonical()
            .get(id)
            .unwrap_or_else(|| panic!("{id} exists"))
            .sql
            .clone()
    }

    /// The statement of `sql` that starts at the first `marker` and runs to the
    /// end of the balanced parentheses it opens.
    fn balanced_from(sql: &str, marker: &str) -> String {
        let start = sql
            .find(marker)
            .unwrap_or_else(|| panic!("`{marker}` not found in:\n{sql}"));
        let mut depth = 0_i32;
        for (offset, ch) in sql[start..].char_indices() {
            match ch {
                '(' => depth += 1,
                ')' => {
                    depth -= 1;
                    if depth == 0 {
                        return sql[start..start + offset + 1].to_string();
                    }
                }
                _ => {}
            }
        }
        panic!("`{marker}` is not balanced in:\n{sql}");
    }

    /// SC-INS22, SC-INS23 and SC-INS26 each carry a copy of the "readable by the
    /// API roles or PUBLIC" predicate (one table's checks cannot share SQL), so
    /// a fix applied to one copy must reach the others.
    #[test]
    fn the_api_readability_predicate_is_the_same_in_every_check_that_uses_it() {
        let alias = regex::Regex::new(r"\b(?:a|acl)\b").expect("alias regex is valid");
        let predicate = |id: &str| {
            let sql = sql_of(id);
            let public_grant = balanced_from(&sql, "EXISTS (\n          SELECT 1\n          FROM aclexplode");
            let role_grant = balanced_from(&sql, "EXISTS (\n          SELECT 1\n          FROM pg_roles r");
            alias
                .replace_all(&format!("{public_grant}\n{role_grant}"), "ACL")
                .into_owned()
        };
        let reference = predicate("SC-INS22");
        assert!(reference.contains("has_table_privilege"), "{reference}");
        assert_eq!(predicate("SC-INS23"), reference, "SC-INS23 differs from SC-INS22");
        assert_eq!(predicate("SC-INS26"), reference, "SC-INS26 differs from SC-INS22");
    }

    /// SC-INS20 and SC-INS21 read the same documents and render the same
    /// location and trigger text; they differ only in the level they keep and
    /// what they show as the diagnostic.
    #[test]
    fn the_plpgsql_check_projections_share_their_common_columns() {
        let column = |sql: &str, alias: &str| -> String {
            let suffix = format!("AS {alias},");
            let line = sql
                .lines()
                .find(|line| line.trim_end().ends_with(&suffix))
                .unwrap_or_else(|| panic!("no column `{alias}` in:\n{sql}"));
            line.trim().to_string()
        };
        let (errors, warnings) = (sql_of("SC-INS20"), sql_of("SC-INS21"));
        for alias in [
            "schema_name",
            "function_name",
            "argument_types",
            "function_signature",
            "level",
            "trigger_on",
            "location",
        ] {
            assert_eq!(column(&errors, alias), column(&warnings, alias), "column {alias}");
        }
    }

    /// A partial index, or one that is not btree or hash, cannot serve a
    /// foreign-key lookup: every copy of the covering rule must say so.
    #[test]
    fn every_foreign_key_cover_test_requires_a_non_partial_btree_or_hash_index() {
        let hash_or_btree = "amname IN ('btree', 'hash')";
        assert_eq!(sql_of("SC-INS01").matches(hash_or_btree).count(), 1);
        assert_eq!(sql_of("SC-INS01").matches("indpred IS NULL").count(), 1);
        // The reported index (`unscanned`) and the other cover candidate.
        assert_eq!(sql_of("SC-INS15").matches(hash_or_btree).count(), 2);
        assert_eq!(sql_of("SC-INS15").matches("indpred IS NULL").count(), 2);
    }

    #[test]
    fn sql_shaped_text_names_objects_through_quoted_columns() {
        let registry = CheckRegistry::canonical();
        let statement = regex::Regex::new(
            r"(?:ALTER|DROP|CREATE|REVOKE|VACUUM)[^`]*\{(?:schema_name|table_name|view_name|index_name|sequence_name|function_name|extension_name|column_name|policy_name)\}",
        )
        .expect("regex is valid");
        for spec in registry.for_engine("postgres") {
            for (field, text) in [
                ("message", Some(spec.message.as_str())),
                ("remediation", spec.remediation.as_deref()),
            ] {
                let Some(text) = text else { continue };
                assert!(
                    !statement.is_match(text),
                    "{} {field} shows SQL with an unquoted identifier placeholder: {text}",
                    spec.id
                );
            }
        }
    }

    #[tokio::test]
    async fn run_all_without_connect_errors() {
        let mut d = PostgresDriver::new();
        let err = d.run_all().await.unwrap_err();
        assert!(matches!(err, InspectError::NotConnected { engine: "postgres" }));
    }

    /// Sanity-check the major-version × 10_000 conversion used to gate
    /// `min_pg_version`. PG 12 = 120000, PG 16 = 160000, PG 17 = 170000.
    /// Regression guard: a check with `min_pg_version = 15` must NOT fire
    /// against a server reporting `server_version_num = 140004`, but MUST fire
    /// against one reporting `160007`.
    #[test]
    fn min_pg_version_gates_against_server_version_num_form() {
        let min_major: u32 = 15;
        let pg_14: u32 = 140004;
        let pg_16: u32 = 160007;
        assert!(pg_14 < min_major.saturating_mul(10_000));
        assert!(pg_16 >= min_major.saturating_mul(10_000));
    }

    #[test]
    fn with_registry_builds_catalog_correctly() {
        use crate::spec::CANONICAL_CHECK_IDS;
        let reg = CheckRegistry::canonical();
        let d = PostgresDriver::with_registry(reg);
        assert_eq!(d.checks().len(), CANONICAL_CHECK_IDS.len());
    }
}
