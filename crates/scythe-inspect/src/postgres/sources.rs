//! Shared row sources: queries that more than one check reads, run once per
//! inspection.
//!
//! A check names a source in its TOML `source` key. The runner loads the
//! source's rows once, caches them in [`SharedRows`], and binds them to the
//! check's SQL as one more `text[]` parameter of JSON documents. The checks then
//! differ only in how they filter and project those documents.
//!
//! - [`POLICIES`] lists every row-level security policy, for `SC-INS17`..`SC-INS19`.
//! - [`PLPGSQL_CHECK`] runs `plpgsql_check` over each PL/pgSQL function, for
//!   `SC-INS20` and `SC-INS21`. Each function is checked by its own statement
//!   inside a savepoint, so one function that makes the extension fail is
//!   reported as not checked instead of dropping the diagnostics of every other
//!   function.
//!
//! Every statement here only reads, and a source loads inside the read-only
//! transaction the runner opens around each check (the savepoints need one).

use std::collections::HashMap;

use tokio_postgres::{Client, Row, Statement};

use super::settings::InspectSettings;
use crate::config::PlpgsqlCheckConfig;
use crate::error::InspectError;

/// Source of `SC-INS17`..`SC-INS19`: every user policy as a JSON document.
pub const POLICIES: &str = "policies";

/// Source of `SC-INS20` and `SC-INS21`: the diagnostics `plpgsql_check` reports
/// for every user PL/pgSQL function, as JSON documents.
pub const PLPGSQL_CHECK: &str = "plpgsql_check";

/// The extension the [`PLPGSQL_CHECK`] source calls into.
pub const PLPGSQL_CHECK_EXTENSION: &str = "plpgsql_check";

/// Savepoint around one function's `plpgsql_check` call.
const FUNCTION_SAVEPOINT: &str = "scythe_plpgsql_check_function";

/// One JSON document per policy. `api_reachable` is true when the policy applies
/// to PUBLIC, or to a role whose privileges `anon` or `authenticated` inherit
/// (`pg_has_role(..., 'USAGE')`: a NOINHERIT member does not count).
/// `qualified_table` and `quoted_policy_name` are the names quoted for SQL.
const POLICIES_SQL: &str = "
SELECT to_jsonb(r)::text
FROM (
    SELECT n.nspname AS schema_name,
           c.relname AS table_name,
           p.polname AS policy_name,
           format('%I.%I', n.nspname, c.relname) AS qualified_table,
           quote_ident(p.polname) AS quoted_policy_name,
           CASE p.polcmd
               WHEN 'r' THEN 'SELECT'
               WHEN 'a' THEN 'INSERT'
               WHEN 'w' THEN 'UPDATE'
               WHEN 'd' THEN 'DELETE'
               ELSE 'ALL'
           END AS command,
           p.polpermissive AS permissive,
           (p.polroles = '{0}'::oid[] OR EXISTS (
               SELECT 1
               FROM unnest(p.polroles) AS applies_to(role_oid)
               JOIN pg_roles api ON api.rolname IN ('anon', 'authenticated')
               WHERE applies_to.role_oid <> 0
                 AND pg_has_role(api.oid, applies_to.role_oid, 'USAGE')
           )) AS api_reachable,
           COALESCE(pg_get_expr(p.polqual, p.polrelid), '')      AS using_expr,
           COALESCE(pg_get_expr(p.polwithcheck, p.polrelid), '') AS with_check_expr
    FROM pg_policy p
    JOIN pg_class c     ON c.oid = p.polrelid
    JOIN pg_namespace n ON n.oid = c.relnamespace
    WHERE n.nspname NOT IN ('pg_catalog', 'information_schema', 'pg_toast')
      AND NOT EXISTS (SELECT 1 FROM pg_depend d WHERE d.classid = 'pg_class'::regclass AND d.objid = c.oid AND d.deptype = 'e')
) r";

/// The PL/pgSQL functions to check, with the one table a trigger function is
/// checked against. `$1` is the schema allow-list, `$2` the excluded functions.
///
/// A trigger function used by several triggers is one row, checked against the
/// table with the lowest OID; `DISTINCT ON` keeps the first row of each function
/// under the inner `ORDER BY`.
const PLPGSQL_CANDIDATES_SQL: &str = "
SELECT function_oid, relation_oid, schema_name, function_name, argument_types, trigger_table
FROM (
    SELECT DISTINCT ON (p.oid)
           p.oid AS function_oid,
           COALESCE(trg.tgrelid, 0::oid) AS relation_oid,
           n.nspname AS schema_name,
           p.proname AS function_name,
           pg_get_function_identity_arguments(p.oid) AS argument_types,
           trg.tgrelid::regclass::text AS trigger_table
    FROM pg_proc p
    JOIN pg_namespace n ON n.oid = p.pronamespace
    JOIN pg_language l  ON l.oid = p.prolang AND l.lanname = 'plpgsql'
    LEFT JOIN pg_trigger trg ON trg.tgfoid = p.oid AND NOT trg.tgisinternal
    WHERE p.prokind IN ('f', 'p')
      AND (p.prorettype <> 'trigger'::regtype OR trg.oid IS NOT NULL)
      AND n.nspname NOT IN ('pg_catalog', 'information_schema', 'pg_toast')
      AND (cardinality($1::text[]) = 0 OR n.nspname = ANY ($1::text[]))
      AND NOT (p.proname = ANY ($2::text[]) OR n.nspname || '.' || p.proname = ANY ($2::text[]))
      AND NOT EXISTS (SELECT 1 FROM pg_depend d WHERE d.classid = 'pg_proc'::regclass AND d.objid = p.oid AND d.deptype = 'e')
    ORDER BY p.oid, trg.tgrelid
) candidates
ORDER BY schema_name, function_name, argument_types";

/// The schema `plpgsql_check` is installed in, quoted for use in SQL. `$1` is
/// the extension name.
const EXTENSION_SCHEMA_SQL: &str = "
SELECT quote_ident(n.nspname)
FROM pg_extension e
JOIN pg_namespace n ON n.oid = e.extnamespace
WHERE e.extname = $1::text";

/// The statement that checks one function, calling the extension through
/// `extension_schema` (already quoted) so the `search_path` does not matter.
///
/// `$1`..`$3` identify the function for display (`$3` carries argument names),
/// `$4`/`$5` are its and its table's OIDs, `$6`/`$7` the extra and performance
/// warning switches and `$8` the trigger table's name, or NULL. The document
/// also carries `function_regprocedure`, the function as `regprocedure` text
/// (argument types only), which a statement can quote back as a function
/// reference where the names-and-types signature would not parse.
fn diagnostics_sql(extension_schema: &str) -> String {
    format!(
        "
SELECT jsonb_build_object(
           'schema_name', $1::text,
           'function_name', $2::text,
           'argument_types', $3::text,
           'function_regprocedure', $4::oid::regprocedure::text,
           'trigger_table', $8::text,
           'level', r.level,
           'lineno', r.lineno,
           'message', r.message
       )::text
FROM {extension_schema}.plpgsql_check_function_tb(
    $4::oid::regprocedure,
    $5::oid::regclass,
    fatal_errors => false,
    extra_warnings => $6::boolean,
    performance_warnings => $7::boolean,
    security_warnings => true
) r"
    )
}

/// Whether `name` is a source this driver implements.
pub fn is_known(name: &str) -> bool {
    matches!(name, POLICIES | PLPGSQL_CHECK)
}

/// The statement that selects the user objects source `name` is built from.
///
/// Exposed so that the extension-owned-object exclusion every user-object query
/// carries can be checked for the sources too.
pub fn object_sql(name: &str) -> Option<&'static str> {
    match name {
        POLICIES => Some(POLICIES_SQL),
        PLPGSQL_CHECK => Some(PLPGSQL_CANDIDATES_SQL),
        _ => None,
    }
}

/// The rows of every source loaded so far in one inspection.
///
/// A source that failed to load is remembered too, so a failure costs one load
/// attempt per run, not one per check that reads the source.
#[derive(Debug, Default)]
pub struct SharedRows {
    loaded: HashMap<String, Result<Vec<String>, LoadFailure>>,
}

/// Why a source could not be loaded, kept so the checks that read it after the
/// first failure report the same cause without running its statements again.
#[derive(Debug, Clone)]
struct LoadFailure(String);

impl SharedRows {
    /// The JSON documents of source `name`, loading them on first use.
    ///
    /// # Errors
    ///
    /// - [`InspectError::UnknownRowSource`] if no such source exists.
    /// - [`InspectError::Query`] if the database rejects a statement while the
    ///   source loads. The failure is cached for the rest of the run.
    /// - [`InspectError::RowSourceUnavailable`] for each later check that reads
    ///   a source whose load failed.
    pub async fn rows(
        &mut self,
        client: &Client,
        name: &str,
        settings: &InspectSettings,
        check_id: &str,
    ) -> Result<Vec<String>, InspectError> {
        if let Some(cached) = self.remembered(name, check_id) {
            return cached;
        }
        let loaded = match name {
            POLICIES => policy_documents(client, check_id).await,
            PLPGSQL_CHECK => plpgsql_documents(client, &settings.plpgsql_check, check_id).await,
            other => {
                return Err(InspectError::UnknownRowSource {
                    check_id: check_id.to_string(),
                    row_source: other.to_string(),
                });
            }
        };
        self.remember(name, &loaded);
        loaded
    }

    /// What an earlier load of source `name` produced, as the result `check_id`
    /// gets, or `None` if the source has not been loaded yet.
    fn remembered(&self, name: &str, check_id: &str) -> Option<Result<Vec<String>, InspectError>> {
        self.loaded.get(name).map(|cached| {
            cached
                .clone()
                .map_err(|LoadFailure(detail)| InspectError::RowSourceUnavailable {
                    check_id: check_id.to_string(),
                    row_source: name.to_string(),
                    detail,
                })
        })
    }

    fn remember(&mut self, name: &str, loaded: &Result<Vec<String>, InspectError>) {
        let cached = match loaded {
            Ok(rows) => Ok(rows.clone()),
            Err(error) => Err(LoadFailure(error.to_string())),
        };
        self.loaded.insert(name.to_string(), cached);
    }
}

fn query_error(check_id: &str) -> impl FnOnce(tokio_postgres::Error) -> InspectError {
    let check_id = check_id.to_string();
    move |source| InspectError::Query {
        engine: "postgres",
        check_id,
        source: Box::new(source),
    }
}

fn first_column(rows: &[Row]) -> Vec<String> {
    rows.iter().map(|row| row.get::<_, String>(0)).collect()
}

async fn policy_documents(client: &Client, check_id: &str) -> Result<Vec<String>, InspectError> {
    let rows = client.query(POLICIES_SQL, &[]).await.map_err(query_error(check_id))?;
    Ok(first_column(&rows))
}

/// A PL/pgSQL function selected for checking.
struct Candidate {
    function_oid: u32,
    relation_oid: u32,
    schema: String,
    function: String,
    arguments: String,
    trigger_table: Option<String>,
}

impl Candidate {
    fn from_row(row: &Row) -> Self {
        Self {
            function_oid: row.get("function_oid"),
            relation_oid: row.get("relation_oid"),
            schema: row.get("schema_name"),
            function: row.get("function_name"),
            arguments: row.get("argument_types"),
            trigger_table: row.get("trigger_table"),
        }
    }
}

/// The quoted schema `plpgsql_check` is installed in, or `None` when it is not
/// installed.
async fn extension_schema(client: &Client, check_id: &str) -> Result<Option<String>, InspectError> {
    let row = client
        .query_opt(EXTENSION_SCHEMA_SQL, &[&PLPGSQL_CHECK_EXTENSION])
        .await
        .map_err(query_error(check_id))?;
    Ok(row.map(|row| row.get(0)))
}

/// The diagnostics of every candidate function, or nothing when the extension
/// is not installed.
///
/// The built-in checks name `requires_extension`, so the runner skips them (and
/// records why) before this runs. The absent-extension branch is for a
/// user-defined `[[inspect.check]]` that reads this source without declaring
/// `requires_extension`: validation allows it, and such a check gets no rows
/// instead of an error.
async fn plpgsql_documents(
    client: &Client,
    config: &PlpgsqlCheckConfig,
    check_id: &str,
) -> Result<Vec<String>, InspectError> {
    let Some(schema) = extension_schema(client, check_id).await? else {
        return Ok(Vec::new());
    };
    let statement = client
        .prepare(&diagnostics_sql(&schema))
        .await
        .map_err(query_error(check_id))?;
    let candidates = client
        .query(PLPGSQL_CANDIDATES_SQL, &[&config.schemas, &config.exclude_functions])
        .await
        .map_err(query_error(check_id))?;

    let mut documents = Vec::new();
    for row in &candidates {
        let candidate = Candidate::from_row(row);
        let outcome = check_function(client, &statement, &candidate, config, check_id).await?;
        documents.extend(documents_for(&candidate, outcome));
    }
    Ok(documents)
}

/// Run `plpgsql_check` over one function.
///
/// The outer error is a failure of the session itself and ends the source. The
/// inner one is the extension failing on this function: the call runs in a
/// savepoint that is rolled back, so the transaction stays usable for the next
/// function.
async fn check_function(
    client: &Client,
    statement: &Statement,
    candidate: &Candidate,
    config: &PlpgsqlCheckConfig,
    check_id: &str,
) -> Result<Result<Vec<String>, String>, InspectError> {
    client
        .batch_execute(&format!("SAVEPOINT {FUNCTION_SAVEPOINT}"))
        .await
        .map_err(query_error(check_id))?;
    let diagnostics = client
        .query(
            statement,
            &[
                &candidate.schema,
                &candidate.function,
                &candidate.arguments,
                &candidate.function_oid,
                &candidate.relation_oid,
                &config.extra_warnings,
                &config.performance_warnings,
                &candidate.trigger_table,
            ],
        )
        .await;
    // A rollback leaves the savepoint defined: release it too, or the next
    // function's savepoint nests under it.
    let end = match &diagnostics {
        Ok(_) => format!("RELEASE SAVEPOINT {FUNCTION_SAVEPOINT}"),
        Err(_) => format!("ROLLBACK TO SAVEPOINT {FUNCTION_SAVEPOINT}; RELEASE SAVEPOINT {FUNCTION_SAVEPOINT}"),
    };
    client.batch_execute(&end).await.map_err(query_error(check_id))?;
    Ok(diagnostics
        .map(|rows| first_column(&rows))
        .map_err(|error| failure_detail(&error)))
}

/// The documents one function contributes: its diagnostics, or a single
/// `not checked` document when the extension failed on it.
fn documents_for(candidate: &Candidate, outcome: Result<Vec<String>, String>) -> Vec<String> {
    match outcome {
        Ok(documents) => documents,
        Err(detail) => vec![not_checked_document(candidate, &detail)],
    }
}

fn not_checked_document(candidate: &Candidate, detail: &str) -> String {
    serde_json::json!({
        "schema_name": candidate.schema,
        "function_name": candidate.function,
        "argument_types": candidate.arguments,
        "trigger_table": candidate.trigger_table,
        "level": "not checked",
        "message": not_checked_message(detail),
    })
    .to_string()
}

fn failure_detail(error: &tokio_postgres::Error) -> String {
    error
        .as_db_error()
        .map_or_else(|| error.to_string(), |db| db.message().to_string())
}

fn not_checked_message(detail: &str) -> String {
    format!("plpgsql_check could not check this function: {detail}")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn candidate(trigger_table: Option<&str>) -> Candidate {
        Candidate {
            function_oid: 16_400,
            relation_oid: 0,
            schema: "app".to_string(),
            function: "sync_users".to_string(),
            arguments: "p_id bigint".to_string(),
            trigger_table: trigger_table.map(str::to_string),
        }
    }

    fn parsed(document: &str) -> serde_json::Value {
        serde_json::from_str(document).unwrap_or_else(|e| panic!("{document} is not JSON: {e}"))
    }

    /// A failed load is cached as the error's own rendering, which already
    /// walks the driver's source chain; walking it again would repeat the
    /// server message in every later check's detail.
    #[test]
    fn a_cached_load_failure_reports_the_server_message_once() {
        let mut rows = SharedRows::default();
        let failure = InspectError::Query {
            engine: "postgres",
            check_id: "SC-INS17".to_string(),
            source: crate::error::test_support::opaque("ERROR: permission denied for table pg_policy"),
        };
        rows.remember(POLICIES, &Err(failure));

        let Some(Err(error)) = rows.remembered(POLICIES, "SC-INS18") else {
            panic!("a failed load is remembered");
        };
        assert_eq!(
            error.to_string(),
            "check SC-INS18: row source `policies` could not be loaded: \
             postgres catalog query SC-INS17 failed: db error: ERROR: permission denied for table pg_policy"
        );
    }

    #[test]
    fn only_the_two_implemented_sources_are_known() {
        assert!(is_known("policies"));
        assert!(is_known("plpgsql_check"));
        assert!(!is_known("no_such_source"));
        assert!(!is_known(""));
    }

    #[test]
    fn every_known_source_selects_its_objects_without_extension_owned_ones() {
        for name in [POLICIES, PLPGSQL_CHECK] {
            let sql = object_sql(name).unwrap_or_else(|| panic!("{name} has object SQL"));
            assert!(
                sql.contains("deptype = 'e'"),
                "{name} must exclude extension-owned objects"
            );
        }
        assert_eq!(object_sql("no_such_source"), None);
    }

    #[test]
    fn a_function_the_extension_fails_on_is_described_as_not_checked() {
        assert_eq!(
            not_checked_message("cache lookup failed for type 0"),
            "plpgsql_check could not check this function: cache lookup failed for type 0"
        );
    }

    /// The extension raising on one function (mocked here: no live input makes
    /// every plpgsql_check version raise) must yield exactly one `not checked`
    /// document for that function, carrying the reason, and nothing else.
    #[test]
    fn a_failed_function_yields_exactly_one_not_checked_document() {
        let documents = documents_for(&candidate(None), Err("cache lookup failed for type 0".to_string()));

        assert_eq!(documents.len(), 1, "{documents:?}");
        assert_eq!(
            parsed(&documents[0]),
            serde_json::json!({
                "schema_name": "app",
                "function_name": "sync_users",
                "argument_types": "p_id bigint",
                "trigger_table": null,
                "level": "not checked",
                "message": "plpgsql_check could not check this function: cache lookup failed for type 0",
            })
        );
    }

    #[test]
    fn a_failed_trigger_function_names_its_table() {
        let documents = documents_for(&candidate(Some("app.users")), Err("boom".to_string()));
        assert_eq!(parsed(&documents[0])["trigger_table"], "app.users");
    }

    #[test]
    fn a_checked_function_keeps_its_diagnostics_untouched() {
        let diagnostics = vec!["{\"level\":\"error\"}".to_string(), "{\"level\":\"extra\"}".to_string()];
        assert_eq!(documents_for(&candidate(None), Ok(diagnostics.clone())), diagnostics);
        assert!(documents_for(&candidate(None), Ok(Vec::new())).is_empty());
    }

    fn query_failure(check_id: &str) -> InspectError {
        InspectError::Query {
            engine: "postgres",
            check_id: check_id.to_string(),
            source: "permission denied for table pg_policy".into(),
        }
    }

    #[test]
    fn a_source_not_loaded_yet_is_not_remembered() {
        assert!(SharedRows::default().remembered(POLICIES, "SC-INS17").is_none());
    }

    #[test]
    fn a_loaded_source_is_replayed_to_every_later_check() {
        let mut rows = SharedRows::default();
        rows.remember(POLICIES, &Ok(vec!["{}".to_string()]));

        for check in ["SC-INS17", "SC-INS18"] {
            let replay = rows.remembered(POLICIES, check).expect("remembered");
            assert_eq!(replay.expect("loaded"), vec!["{}".to_string()], "{check}");
        }
    }

    #[test]
    fn a_failed_source_is_replayed_as_a_failure_naming_the_asking_check() {
        let mut rows = SharedRows::default();
        rows.remember(POLICIES, &Err(query_failure("SC-INS17")));

        let error = rows
            .remembered(POLICIES, "SC-INS18")
            .expect("remembered")
            .expect_err("the failure is replayed");
        match error {
            InspectError::RowSourceUnavailable {
                check_id,
                row_source,
                detail,
            } => {
                assert_eq!(check_id, "SC-INS18");
                assert_eq!(row_source, "policies");
                assert!(detail.contains("permission denied for table pg_policy"), "{detail}");
                assert!(detail.contains("SC-INS17"), "{detail}");
            }
            other => panic!("expected RowSourceUnavailable, got {other:?}"),
        }
    }

    #[test]
    fn a_failure_of_one_source_does_not_hide_another() {
        let mut rows = SharedRows::default();
        rows.remember(POLICIES, &Err(query_failure("SC-INS17")));
        assert!(rows.remembered(PLPGSQL_CHECK, "SC-INS20").is_none());
    }

    #[test]
    fn the_extension_is_called_through_its_schema_not_the_search_path() {
        let sql = diagnostics_sql("\"ext schema\"");
        assert!(
            sql.contains("FROM \"ext schema\".plpgsql_check_function_tb("),
            "the call must be schema-qualified: {sql}"
        );
        assert!(sql.contains("$8::text"), "the trigger table is bound: {sql}");
    }

    /// `pg_get_function_identity_arguments` carries argument names, which
    /// `regprocedure` input rejects, so the document also carries the
    /// `regprocedure` rendering (argument types only) for a remediation to quote.
    #[test]
    fn the_document_carries_the_function_as_regprocedure_text() {
        let sql = diagnostics_sql("ext");
        assert!(
            sql.contains("'function_regprocedure', $4::oid::regprocedure::text"),
            "{sql}"
        );
    }

    #[test]
    fn policy_reach_follows_inherited_privileges_not_bare_membership() {
        assert!(POLICIES_SQL.contains("pg_has_role(api.oid, applies_to.role_oid, 'USAGE')"));
        assert!(!POLICIES_SQL.contains("'MEMBER'"));
    }

    #[test]
    fn a_trigger_function_with_several_triggers_is_one_candidate() {
        assert!(PLPGSQL_CANDIDATES_SQL.contains("DISTINCT ON (p.oid)"));
        assert!(PLPGSQL_CANDIDATES_SQL.contains("ORDER BY p.oid, trg.tgrelid"));
    }
}
