//! Generic check runner — executes a [`CheckSpec`] against a live Postgres
//! connection and converts the result rows into [`Finding`]s.

use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;

use regex::Regex;
use scythe_lint::reporters::Finding;
use scythe_lint::types::Severity;
use tokio_postgres::Client;
use tokio_postgres::types::ToSql;

use super::analyzers::{self, Analyzer};
use super::settings::{InspectSettings, SqlParam};
use super::sources::SharedRows;
use crate::driver::SkippedCheck;
use crate::error::InspectError;
use crate::spec::CheckSpec;

/// Opens the transaction every check runs in. Read-only, so a check cannot
/// write whatever its SQL says, and it cannot raise the mode once it has run a
/// query.
const BEGIN_READ_ONLY: &str = "BEGIN READ ONLY";

/// Ends a check's transaction. A rollback, because a check never has anything to
/// commit, and because it is also valid in a transaction a failed statement
/// aborted.
const END_TRANSACTION: &str = "ROLLBACK";

/// Compiled once on first use; `{var}` placeholder regex shared by every
/// message render call.
fn placeholder_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\{(\w+)\}").expect("placeholder regex is valid"))
}

/// A result column that lowers the severity of the finding its row becomes.
///
/// The value is `warn` or `error`. A row can only lower the check's severity,
/// never raise it, so a `severity_overrides` entry for the check stays a ceiling.
const ROW_SEVERITY_COLUMN: &str = "finding_severity";

/// State the checks of one inspection share.
#[derive(Debug, Default)]
pub struct RunState {
    rows: SharedRows,
    unanalysable_policies: HashSet<String>,
    skipped: Vec<SkippedCheck>,
}

impl RunState {
    /// The checks skipped so far, with the reason.
    pub fn into_skipped(self) -> Vec<SkippedCheck> {
        self.skipped
    }
}

/// One result row, split into the columns that can be rendered into a message
/// and the columns that cannot.
///
/// The split exists because a column this runner cannot decode must not become
/// an empty string. A finding that reads `ratio= ts= f=` looks like it worked
/// and says nothing, and the blanks are indistinguishable from genuinely empty
/// values. Keeping the undecodable columns aside — with the PostgreSQL type
/// name the server reported — lets [`render_message`] fail with something
/// actionable, and only for the checks whose message actually depends on one.
#[derive(Debug, Default)]
pub(crate) struct RowBindings {
    /// `column name → rendered value`, for every column that decoded.
    values: HashMap<String, String>,
    /// `column name → PostgreSQL type name`, for every column that did not.
    unrenderable: HashMap<String, String>,
}

/// Extract every column of a [`tokio_postgres::Row`] that can be rendered as
/// text.
///
/// Decoding is attempted in this order, stopping at the first that succeeds:
/// text-compatible types (`TEXT`/`VARCHAR`/`NAME`/…), `TEXT[]`, `INT8`, `INT4`,
/// `INT2`, `OID`, `FLOAT8`, `FLOAT4`, `BOOL`.
///
/// Anything else — `NUMERIC`, the date/time types, `JSON`, a user type — is
/// recorded as unrenderable rather than blanked. Decoding those needs
/// `tokio-postgres` feature flags (and third-party numeric and date crates)
/// this crate deliberately does not pull in; a check that needs one casts it in
/// its own SQL, which is what the canonical SC-INS13 already does with
/// `round(...)::text`.
fn row_to_map(row: &tokio_postgres::Row) -> RowBindings {
    let mut bindings = RowBindings::default();

    for col in row.columns() {
        let name = col.name().to_string();

        if let Ok(v) = row.try_get::<&str, &str>(&*name) {
            bindings.values.insert(name, v.to_string());
            continue;
        }

        if let Ok(v) = row.try_get::<&str, Vec<String>>(&*name) {
            bindings.values.insert(name, v.join(", "));
            continue;
        }

        if let Ok(v) = row.try_get::<&str, i64>(&*name) {
            bindings.values.insert(name, v.to_string());
            continue;
        }

        if let Ok(v) = row.try_get::<&str, i32>(&*name) {
            bindings.values.insert(name, v.to_string());
            continue;
        }

        if let Ok(v) = row.try_get::<&str, i16>(&*name) {
            bindings.values.insert(name, v.to_string());
            continue;
        }

        if let Ok(v) = row.try_get::<&str, u32>(&*name) {
            bindings.values.insert(name, v.to_string());
            continue;
        }

        if let Ok(v) = row.try_get::<&str, f64>(&*name) {
            bindings.values.insert(name, v.to_string());
            continue;
        }

        if let Ok(v) = row.try_get::<&str, f32>(&*name) {
            bindings.values.insert(name, v.to_string());
            continue;
        }

        if let Ok(v) = row.try_get::<&str, bool>(&*name) {
            bindings.values.insert(name, v.to_string());
            continue;
        }

        let pg_type = col.type_().name().to_string();
        bindings.unrenderable.insert(name, pg_type);
    }

    bindings
}

/// Render a message template by substituting `{var}` placeholders with bound
/// column values.
///
/// # Errors
///
/// - [`InspectError::UnrenderableBinding`] if a placeholder names a column the
///   row carried but this runner could not decode. Reported rather than
///   substituted blank: a message with a hole in it claims to have inspected
///   something it could not read.
/// - [`InspectError::MessageBindingMissing`] if a placeholder names no column
///   at all.
fn render_message(template: &str, bindings: &RowBindings, check_id: &str) -> Result<String, InspectError> {
    let re = placeholder_regex();
    let mut last_end = 0;
    let mut output = String::with_capacity(template.len());

    for cap in re.captures_iter(template) {
        let full_match = cap.get(0).unwrap();
        let var_name = &cap[1];

        output.push_str(&template[last_end..full_match.start()]);

        match bindings.values.get(var_name) {
            Some(value) => output.push_str(value),
            None if bindings.unrenderable.contains_key(var_name) => {
                return Err(InspectError::UnrenderableBinding {
                    check_id: check_id.to_string(),
                    binding: var_name.to_string(),
                    engine: "postgres",
                    type_name: bindings.unrenderable[var_name].clone(),
                });
            }
            None => {
                return Err(InspectError::MessageBindingMissing {
                    check_id: check_id.to_string(),
                    binding: var_name.to_string(),
                });
            }
        }

        last_end = full_match.end();
    }

    output.push_str(&template[last_end..]);
    Ok(output)
}

/// Render the check's remediation text against the `bindings` of one of its
/// findings, so the statement it suggests names that finding's objects, quoted.
///
/// `None` when the check has no remediation.
///
/// # Errors
///
/// [`InspectError::MessageBindingMissing`] if the remediation names a column the
/// finding's bindings do not carry.
pub fn render_remediation(
    spec: &CheckSpec,
    bindings: &HashMap<String, String>,
) -> Result<Option<String>, InspectError> {
    let bindings = RowBindings {
        values: bindings.clone(),
        unrenderable: HashMap::new(),
    };
    spec.remediation
        .as_deref()
        .map(|template| render_message(template, &bindings, &spec.id))
        .transpose()
}

/// Whether the extension `name` is installed in the connected database.
async fn extension_installed(client: &Client, spec: &CheckSpec, name: &str) -> Result<bool, InspectError> {
    let row = client
        .query_one(
            "SELECT EXISTS (SELECT 1 FROM pg_extension WHERE extname = $1::text)",
            &[&name],
        )
        .await
        .map_err(|e| InspectError::Query {
            engine: "postgres",
            check_id: spec.id.clone(),
            source: Box::new(e),
        })?;
    Ok(row.get(0))
}

/// The result of judging one row with the check's analyzer.
enum RowOutcome {
    /// The row is a finding.
    Report,
    /// The row is not a finding.
    Skip,
    /// The analyzer could not judge the row; the pair is a warning that says so.
    Unanalysable(Box<(Finding, HashMap<String, String>)>),
}

/// Apply `analyzer` to a row, recording the clause it names in the row's
/// bindings so the message can render it.
///
/// An analyzer failure never aborts the check or passes the row: it becomes a
/// warning finding naming the row's policy, so one expression the parser does
/// not understand costs one finding, not the whole check. Several checks parse
/// the same policy, so only the first to fail on it reports; the others skip it.
fn analyze_row(spec: &CheckSpec, analyzer: Analyzer, bindings: &mut RowBindings, state: &mut RunState) -> RowOutcome {
    match analyzer(&bindings.values) {
        Ok(Some(clause)) => {
            bindings.values.insert("clause".to_string(), clause.to_string());
            RowOutcome::Report
        }
        Ok(None) => RowOutcome::Skip,
        Err(parse_error) => {
            let value = |key: &str| bindings.values.get(key).cloned().unwrap_or_default();
            let table = format!("{}.{}", value("schema_name"), value("table_name"));
            let policy = value("policy_name");
            if !state.unanalysable_policies.insert(format!("{table}.{policy}")) {
                return RowOutcome::Skip;
            }
            let finding = unanalysable_policy_finding(spec, &policy, &table, &parse_error.to_string());
            RowOutcome::Unanalysable(Box::new((finding, bindings.values.clone())))
        }
    }
}

/// The warning for a policy whose expression the parser rejected.
fn unanalysable_policy_finding(spec: &CheckSpec, policy: &str, table: &str, detail: &str) -> Finding {
    Finding {
        file: String::new(),
        query_name: None,
        rule_id: spec.id.clone(),
        rule_name: Some("rls-policy-unparseable".to_string()),
        rule_description: Some("an RLS policy expression the policy content checks could not parse".to_string()),
        severity: Severity::Warn,
        message: format!(
            "policy `{policy}` on `{table}` could not be analysed: its expression does not parse ({detail}), \
             so the checks that parse policy expressions did not judge it"
        ),
        line: None,
        column: None,
        cwe: Vec::new(),
        source: Some("inspect".to_string()),
    }
}

/// The severity of the finding `bindings` becomes: the check's own, lowered by
/// the row's [`ROW_SEVERITY_COLUMN`] when it carries one.
fn row_severity(spec: &CheckSpec, bindings: &RowBindings) -> Result<Severity, InspectError> {
    let Some(value) = bindings.values.get(ROW_SEVERITY_COLUMN) else {
        return Ok(spec.severity);
    };
    let requested = Severity::parse_cli(value)
        .filter(|severity| *severity != Severity::Off)
        .ok_or_else(|| InspectError::InvalidRowSeverity {
            check_id: spec.id.clone(),
            value: value.clone(),
        })?;
    Ok(requested.min(spec.severity))
}

/// Execute `spec.sql` against `client` and return one `(Finding, bindings)`
/// pair per result row.
///
/// The `bindings` map (`column_name → value`) is kept alongside the finding so
/// the caller (e.g. the suppression engine) can match against individual column
/// values without re-parsing the rendered message string.
///
/// The check runs in its own `BEGIN READ ONLY` transaction, rolled back when it
/// ends, so it cannot write.
///
/// A check that names `requires_extension` returns no rows, without touching
/// its SQL, when that extension is not installed; `state` records it as skipped. A check that names an
/// `analyzer` keeps only the rows the analyzer reports. A check that names a
/// `source` gets that source's rows, loaded once per inspection through
/// `state`, as its last bind parameter.
///
/// # Errors
///
/// - [`InspectError::Query`] if the database rejects the query.
/// - [`InspectError::UnknownCheckParameter`] / [`InspectError::UnknownAnalyzer`] /
///   [`InspectError::UnknownRowSource`] if the check names a parameter,
///   analyzer or row source this driver does not have.
/// - [`InspectError::InvalidRowSeverity`] if a row's `finding_severity` is not
///   `warn` or `error`.
/// - [`InspectError::MessageBindingMissing`] if a `{var}` placeholder in
///   `spec.message` has no matching column in the result set (should be caught
///   at registry-load time by `validate_message_bindings`, but guarded here as
///   a defence-in-depth measure).
/// - [`InspectError::UnrenderableBinding`] if a `{var}` placeholder names a
///   column whose PostgreSQL type this runner cannot decode. Only the check
///   whose message depends on it fails, and it degrades to a warning finding
///   naming the column and the cast that would fix it.
pub async fn run_check_with_bindings(
    client: &Client,
    spec: &CheckSpec,
    settings: &InspectSettings,
    state: &mut RunState,
) -> Result<Vec<(Finding, HashMap<String, String>)>, InspectError> {
    let transaction_error = |source: tokio_postgres::Error| InspectError::Query {
        engine: "postgres",
        check_id: spec.id.clone(),
        source: Box::new(source),
    };
    client.batch_execute(BEGIN_READ_ONLY).await.map_err(transaction_error)?;
    let outcome = run_check_statements(client, spec, settings, state).await;
    let end = client.batch_execute(END_TRANSACTION).await.map_err(transaction_error);
    let pairs = outcome?;
    end?;
    Ok(pairs)
}

/// The body of [`run_check_with_bindings`], inside the transaction it opens.
async fn run_check_statements(
    client: &Client,
    spec: &CheckSpec,
    settings: &InspectSettings,
    state: &mut RunState,
) -> Result<Vec<(Finding, HashMap<String, String>)>, InspectError> {
    if let Some(extension) = spec.requires_extension.as_deref()
        && !extension_installed(client, spec, extension).await?
    {
        tracing::info!(check = %spec.id, extension, "skipping check: extension not installed");
        state.skipped.push(SkippedCheck {
            check_id: spec.id.clone(),
            reason: format!("the `{extension}` extension is not installed in the inspected database"),
        });
        return Ok(Vec::new());
    }

    let analyzer = spec
        .analyzer
        .as_deref()
        .map(|name| {
            analyzers::lookup(name).ok_or_else(|| InspectError::UnknownAnalyzer {
                check_id: spec.id.clone(),
                analyzer: name.to_string(),
            })
        })
        .transpose()?;

    let mut params = settings.bind(&spec.id, &spec.params)?;
    if let Some(source) = spec.source.as_deref() {
        let rows = state.rows.rows(client, source, settings, &spec.id).await?;
        params.push(SqlParam::Text(rows));
    }
    let param_refs: Vec<&(dyn ToSql + Sync)> = params.iter().map(SqlParam::as_to_sql).collect();

    let rows = client
        .query(spec.sql.as_str(), &param_refs)
        .await
        .map_err(|e| InspectError::Query {
            engine: "postgres",
            check_id: spec.id.clone(),
            source: Box::new(e),
        })?;

    let mut pairs = Vec::with_capacity(rows.len());

    for row in rows {
        let mut bindings = row_to_map(&row);

        if let Some(analyzer) = analyzer {
            match analyze_row(spec, analyzer, &mut bindings, state) {
                RowOutcome::Report => {}
                RowOutcome::Skip => continue,
                RowOutcome::Unanalysable(pair) => {
                    pairs.push(*pair);
                    continue;
                }
            }
        }

        let message = render_message(&spec.message, &bindings, &spec.id)?;
        let severity = row_severity(spec, &bindings)?;
        let bindings = bindings.values;

        let finding = Finding {
            file: String::new(),
            query_name: None,
            rule_id: spec.id.clone(),
            rule_name: Some(spec.name.clone()),
            rule_description: Some(spec.description.clone()),
            severity,
            message,
            line: None,
            column: None,
            cwe: spec.cwe.clone(),
            source: Some("inspect".to_string()),
        };

        pairs.push((finding, bindings));
    }

    Ok(pairs)
}

/// Execute `spec.sql` against `client` and return one [`Finding`] per result
/// row.
///
/// This is a thin wrapper around [`run_check_with_bindings`] that drops the
/// bindings after the findings are constructed and shares no state with other
/// calls, so a row source is loaded again by each call.  Use it when suppression
/// is not needed (e.g. unit tests, callers that have already applied
/// suppression).
///
/// # Errors
///
/// See [`run_check_with_bindings`].
pub async fn run_check(
    client: &Client,
    spec: &CheckSpec,
    settings: &InspectSettings,
) -> Result<Vec<Finding>, InspectError> {
    let pairs = run_check_with_bindings(client, spec, settings, &mut RunState::default()).await?;
    Ok(pairs.into_iter().map(|(f, _)| f).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn renderable(pairs: &[(&str, &str)]) -> RowBindings {
        RowBindings {
            values: pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect(),
            unrenderable: HashMap::new(),
        }
    }

    #[test]
    fn render_message_substitutes_bindings() {
        let template =
            "foreign-key `{schema_name}.{table_name}.{constraint_name}` on columns ({columns}) has no covering index";
        let bindings = renderable(&[
            ("schema_name", "public"),
            ("table_name", "orders"),
            ("constraint_name", "orders_user_id_fkey"),
            ("columns", "user_id"),
        ]);

        let result = render_message(template, &bindings, "SC-INS01").unwrap();
        assert_eq!(
            result,
            "foreign-key `public.orders.orders_user_id_fkey` on columns (user_id) has no covering index"
        );
    }

    #[test]
    fn render_message_errors_on_missing_binding() {
        let template = "table {schema_name}.{missing_var}";
        let bindings = renderable(&[("schema_name", "public")]);

        let err = render_message(template, &bindings, "SC-TST").unwrap_err();
        match err {
            InspectError::MessageBindingMissing { check_id, binding } => {
                assert_eq!(check_id, "SC-TST");
                assert_eq!(binding, "missing_var");
            }
            other => panic!("expected MessageBindingMissing, got {other:?}"),
        }
    }

    fn bindings_of(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
    }

    /// A policy with a space and a table with capitals read as the statement
    /// that works, not as one that fails or names another object.
    #[test]
    fn remediation_renders_quoted_identifiers_exactly() {
        let remediation = render_remediation(
            &spec("SC-INS17"),
            &bindings_of(&[
                ("quoted_policy_name", "\"open write\""),
                ("qualified_table", "app.\"Order Items\""),
            ]),
        )
        .expect("renders")
        .expect("SC-INS17 has a remediation");
        assert_eq!(
            remediation,
            "Replace the tautology with a predicate that ties the row to the caller, for example \
             `ALTER POLICY \"open write\" ON app.\"Order Items\" USING (owner_id = (select auth.uid()))`, \
             or drop the policy."
        );
    }

    #[test]
    fn remediation_quotes_a_hyphenated_extension_name() {
        let bindings = bindings_of(&[
            ("quoted_extension_name", "\"uuid-ossp\""),
            ("extension_name", "uuid-ossp"),
        ]);
        let remediation = render_remediation(&spec("SC-INS09"), &bindings)
            .expect("renders")
            .expect("SC-INS09 has a remediation");
        assert!(
            remediation.contains("DROP EXTENSION \"uuid-ossp\"; CREATE EXTENSION \"uuid-ossp\" SCHEMA extensions;"),
            "{remediation}"
        );

        let update = render_remediation(&spec("SC-INS24"), &bindings)
            .expect("renders")
            .expect("SC-INS24 has a remediation");
        assert!(
            update.starts_with("Run `ALTER EXTENSION \"uuid-ossp\" UPDATE`"),
            "{update}"
        );
        let message = render_message(
            &spec("SC-INS24").message,
            &RowBindings {
                values: bindings_of(&[
                    ("extension_name", "uuid-ossp"),
                    ("quoted_extension_name", "\"uuid-ossp\""),
                    ("installed_version", "1.0"),
                    ("default_version", "1.1"),
                ]),
                unrenderable: HashMap::new(),
            },
            "SC-INS24",
        )
        .expect("renders");
        assert!(
            message.ends_with("run `ALTER EXTENSION \"uuid-ossp\" UPDATE`"),
            "{message}"
        );
    }

    #[test]
    fn remediation_errors_on_a_binding_the_finding_lacks() {
        let error =
            render_remediation(&spec("SC-INS17"), &bindings_of(&[("qualified_table", "app.notes")])).unwrap_err();
        assert!(
            matches!(&error, InspectError::MessageBindingMissing { binding, .. } if binding == "quoted_policy_name"),
            "{error:?}"
        );
    }

    #[test]
    fn a_check_without_remediation_renders_none() {
        let mut check = spec("SC-INS17");
        check.remediation = None;
        assert_eq!(render_remediation(&check, &HashMap::new()).expect("renders"), None);
    }

    #[test]
    fn render_message_handles_no_placeholders() {
        let result = render_message("static message", &RowBindings::default(), "SC-TST").unwrap();
        assert_eq!(result, "static message");
    }

    fn spec(id: &str) -> CheckSpec {
        crate::registry::CheckRegistry::canonical()
            .get(id)
            .unwrap_or_else(|| panic!("canonical check {id}"))
            .clone()
    }

    fn policy_row(using: &str, with_check: &str) -> RowBindings {
        let mut bindings = renderable(&[
            ("schema_name", "app"),
            ("table_name", "notes"),
            ("policy_name", "open_write"),
            ("command", "UPDATE"),
        ]);
        bindings.values.insert("using_expr".to_string(), using.to_string());
        bindings
            .values
            .insert("with_check_expr".to_string(), with_check.to_string());
        bindings
    }

    /// A row the analyzer reports gets the clause it names, and the message
    /// then renders with it.
    #[test]
    fn analyze_row_records_the_reported_clause_for_the_message() {
        let spec = spec("SC-INS17");
        let analyzer = analyzers::lookup("rls_always_true").unwrap();
        let mut bindings = policy_row("true", "");

        assert!(matches!(
            analyze_row(&spec, analyzer, &mut bindings, &mut RunState::default()),
            RowOutcome::Report
        ));
        assert_eq!(bindings.values.get("clause").map(String::as_str), Some("USING"));

        let message = render_message(&spec.message, &bindings, &spec.id).unwrap();
        assert_eq!(
            message,
            "policy `open_write` on `app.notes` has an always-true USING clause for UPDATE — every role the policy \
             applies to gets unconditional write access; replace the tautology with a real predicate"
        );
    }

    #[test]
    fn analyze_row_skips_a_row_the_analyzer_does_not_report() {
        let spec = spec("SC-INS17");
        let analyzer = analyzers::lookup("rls_always_true").unwrap();
        let mut bindings = policy_row("(owner = ( SELECT auth.uid() AS uid))", "");

        assert!(matches!(
            analyze_row(&spec, analyzer, &mut bindings, &mut RunState::default()),
            RowOutcome::Skip
        ));
        assert!(!bindings.values.contains_key("clause"));
    }

    /// An expression the parser rejects is neither a pass nor a crash: it is
    /// one warning that names the policy, says what did not happen, and keeps
    /// the check's rule id.
    #[test]
    fn analyze_row_turns_an_unparseable_expression_into_a_warning_naming_the_policy() {
        let spec = spec("SC-INS17");
        let analyzer = analyzers::lookup("rls_always_true").unwrap();
        let mut bindings = policy_row("((( broken", "");

        let RowOutcome::Unanalysable(pair) = analyze_row(&spec, analyzer, &mut bindings, &mut RunState::default())
        else {
            panic!("an unparseable expression must not be reported or skipped");
        };
        let (finding, _) = *pair;
        assert_eq!(finding.rule_id, "SC-INS17");
        assert_eq!(finding.severity, Severity::Warn);
        assert!(
            finding.message.starts_with(
                "policy `open_write` on `app.notes` could not be analysed: its expression does not parse ("
            ),
            "{}",
            finding.message
        );
        assert!(
            finding
                .message
                .ends_with("), so the checks that parse policy expressions did not judge it"),
            "{}",
            finding.message
        );
        assert!(
            !finding.message.contains("could not be executed"),
            "{}",
            finding.message
        );
    }

    /// Two checks parse the same policy; the second must not repeat the
    /// warning, and a different policy still gets its own.
    #[test]
    fn analyze_row_reports_an_unparseable_policy_once_per_inspection() {
        let first = spec("SC-INS17");
        let second = spec("SC-INS19");
        let always_true = analyzers::lookup("rls_always_true").unwrap();
        let uncached = analyzers::lookup("rls_uncached_auth_function").unwrap();
        let mut state = RunState::default();

        let mut bindings = policy_row("((( broken", "");
        assert!(matches!(
            analyze_row(&first, always_true, &mut bindings, &mut state),
            RowOutcome::Unanalysable(_)
        ));
        let mut again = policy_row("((( broken", "");
        assert!(matches!(
            analyze_row(&second, uncached, &mut again, &mut state),
            RowOutcome::Skip
        ));

        let mut other = policy_row("((( broken", "");
        other
            .values
            .insert("policy_name".to_string(), "other_policy".to_string());
        assert!(matches!(
            analyze_row(&second, uncached, &mut other, &mut state),
            RowOutcome::Unanalysable(_)
        ));
    }

    #[test]
    fn row_severity_only_lowers_the_checks_severity() {
        let error_check = spec("SC-INS17");
        assert_eq!(error_check.severity, Severity::Error);
        let warn_check = spec("SC-INS19");
        assert_eq!(warn_check.severity, Severity::Warn);

        let cases = [
            (&error_check, None, Severity::Error),
            (&error_check, Some("warn"), Severity::Warn),
            (&error_check, Some("error"), Severity::Error),
            (&warn_check, Some("error"), Severity::Warn),
            (&warn_check, Some("warn"), Severity::Warn),
        ];
        for (check, requested, expected) in cases {
            let bindings = match requested {
                Some(value) => renderable(&[(ROW_SEVERITY_COLUMN, value)]),
                None => renderable(&[]),
            };
            assert_eq!(
                row_severity(check, &bindings).unwrap(),
                expected,
                "{} with {requested:?}",
                check.id
            );
        }
    }

    #[test]
    fn row_severity_rejects_a_value_that_is_not_warn_or_error() {
        let check = spec("SC-INS17");
        for value in ["off", "loud", ""] {
            let error = row_severity(&check, &renderable(&[(ROW_SEVERITY_COLUMN, value)])).unwrap_err();
            assert!(
                matches!(&error, InspectError::InvalidRowSeverity { check_id, value: found }
                    if check_id == "SC-INS17" && found == value),
                "{value}: {error:?}"
            );
        }
    }

    /// The reported defect: a `numeric` column rendered as nothing, so
    /// `message = "ratio={ratio}"` emitted `ratio=` and the finding looked like
    /// it had inspected something. It must name the column, its PostgreSQL
    /// type, and the cast that fixes it instead.
    #[test]
    fn should_error_naming_the_column_when_a_placeholder_binds_an_undecodable_type() {
        let bindings = RowBindings {
            values: HashMap::new(),
            unrenderable: HashMap::from([("ratio".to_string(), "numeric".to_string())]),
        };

        let err = render_message("ratio={ratio}", &bindings, "USER-INS-001").unwrap_err();

        let InspectError::UnrenderableBinding {
            check_id,
            binding,
            engine,
            type_name,
        } = &err
        else {
            panic!("expected UnrenderableBinding, got {err:?}");
        };
        assert_eq!(check_id, "USER-INS-001");
        assert_eq!(binding, "ratio");
        assert_eq!(*engine, "postgres");
        assert_eq!(type_name, "numeric");
        assert!(err.to_string().contains("re-alias it as `ratio`"), "{err}");
    }

    /// An undecodable column the message never mentions must not fail the
    /// check: the blast radius is the message that depends on it, nothing more.
    #[test]
    fn should_render_successfully_when_an_undecodable_column_is_not_referenced() {
        let bindings = RowBindings {
            values: HashMap::from([("table_name".to_string(), "orders".to_string())]),
            unrenderable: HashMap::from([("created_at".to_string(), "timestamptz".to_string())]),
        };

        let result = render_message("table {table_name}", &bindings, "USER-INS-002").unwrap();
        assert_eq!(result, "table orders");
    }

    /// An undecodable column and a genuinely absent one are different
    /// problems with different fixes, and the error has to tell them apart.
    #[test]
    fn should_distinguish_an_undecodable_column_from_an_absent_one() {
        let bindings = RowBindings {
            values: HashMap::new(),
            unrenderable: HashMap::from([("ratio".to_string(), "numeric".to_string())]),
        };

        assert!(matches!(
            render_message("{ratio}", &bindings, "SC-TST").unwrap_err(),
            InspectError::UnrenderableBinding { .. }
        ));
        assert!(matches!(
            render_message("{absent}", &bindings, "SC-TST").unwrap_err(),
            InspectError::MessageBindingMissing { .. }
        ));
    }
}
