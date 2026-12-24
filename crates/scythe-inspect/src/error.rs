//! Error types for the live-DB inspection pipeline.

use thiserror::Error;

/// Safe, stable categories for schema-file failures.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(C)]
pub enum SchemaExecutionErrorCategory {
    /// The schema file could not be read.
    Read,
    /// The embedded database rejected the schema SQL.
    SqlRejected,
}

impl SchemaExecutionErrorCategory {
    /// Stable code suitable for conversion at language boundaries.
    pub const fn code(self) -> &'static str {
        match self {
            Self::Read => "SCHEMA_READ_ERROR",
            Self::SqlRejected => "SCHEMA_SQL_REJECTED",
        }
    }
}

impl std::fmt::Display for SchemaExecutionErrorCategory {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Read => formatter.write_str("schema file could not be read"),
            Self::SqlRejected => formatter.write_str("database rejected schema SQL"),
        }
    }
}

/// Render an error together with its full `source()` chain.
///
/// `tokio_postgres::Error` displays as a bare `"db error"` — the SQLSTATE and
/// the server's message live further down the chain. For a raw driver error,
/// walk it with this function. An [`InspectError::Connect`] or
/// [`InspectError::Query`] already does so in its `Display`, so its
/// `to_string()` is complete and must not be passed through here again.
pub fn error_chain(error: &dyn std::error::Error) -> String {
    let mut rendered = error.to_string();
    let mut cause = error.source();
    while let Some(current) = cause {
        rendered.push_str(": ");
        rendered.push_str(&current.to_string());
        cause = current.source();
    }
    rendered
}

/// Errors that arise while connecting to a database, running catalog queries,
/// or interpreting a connection URL.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum InspectError {
    /// Reading or executing one configured schema file failed.
    #[error(
        "{engine} schema file `{path}` failed while {operation} [{code}]: {category}",
        code = category.code(),
        path = path.display()
    )]
    SchemaExecution {
        /// Engine executing the schema.
        engine: &'static str,
        /// File whose read or execution failed.
        path: std::path::PathBuf,
        /// Operation in progress when the failure occurred.
        operation: &'static str,
        /// Sanitized category. The engine error is deliberately not retained because it may echo SQL.
        category: SchemaExecutionErrorCategory,
    },

    /// Engine introspection produced definitions rejected by the catalog boundary.
    #[error("{engine} catalog construction failed while {operation}: {source}")]
    CatalogConstruction {
        /// Engine whose inspected definitions were rejected.
        engine: &'static str,
        /// Introspection operation in progress.
        operation: &'static str,
        /// Catalog validation error.
        #[source]
        source: scythe_core::errors::ScytheError,
    },

    /// Connection setup failed (TLS handshake, auth, network, etc.).
    ///
    /// Rendered through [`error_chain`] rather than `{source}`: a
    /// `tokio_postgres::Error` displays as a bare `"db error"`, which makes a
    /// wrong password, a missing database and a missing role indistinguishable.
    /// The server's `FATAL: ...` text lives one level further down the chain.
    #[error("connection to {engine} failed: {}", error_chain(&**source))]
    Connect {
        /// Engine that was being connected to (e.g. `"postgres"`).
        engine: &'static str,
        /// Underlying driver error.
        #[source]
        source: Box<dyn std::error::Error + Send + Sync>,
    },

    /// A catalog query failed at execution time.
    ///
    /// Rendered through [`error_chain`] for the same reason as
    /// [`InspectError::Connect`]: the SQLSTATE and the server's message are
    /// not in the top-level `Display`.
    #[error("{engine} catalog query {check_id} failed: {}", error_chain(&**source))]
    Query {
        /// Engine that ran the query.
        engine: &'static str,
        /// Identifier of the check whose SQL failed.
        check_id: String,
        /// Underlying driver error.
        #[source]
        source: Box<dyn std::error::Error + Send + Sync>,
    },

    /// The requested engine has no `scythe inspect` implementation.
    ///
    /// Carries the engine the *user* asked for, not the engine of whichever
    /// driver happened to be constructed. Naming the wrong engine here reads
    /// as a scythe bug rather than an unsupported-engine notice, and sends the
    /// reader looking for a defect that is not there.
    #[error(
        "engine `{engine}` is not supported by `scythe inspect` — live inspection, \
         schema drift and the SC-INS checks are implemented for PostgreSQL \
         (`postgres`, `postgresql`) and MySQL/MariaDB (`mysql`, `mariadb`) only"
    )]
    Unsupported {
        /// The engine name as the user spelled it (URL scheme or `--dialect`).
        engine: String,
    },

    /// A message placeholder resolved to a column whose driver-reported type
    /// this runner cannot render as text.
    ///
    /// Reported rather than rendered as an empty string: a blank in the middle
    /// of a finding message is indistinguishable from a genuinely empty value,
    /// and a check that reports `ratio= ts=` has told the reader nothing while
    /// looking like it worked.
    #[error(
        "check {check_id}: message placeholder '{{{binding}}}' is bound to column `{binding}` of \
         {engine} type `{type_name}`, which cannot be rendered as text — cast it to text in the \
         check's SQL and re-alias it as `{binding}`"
    )]
    UnrenderableBinding {
        /// ID of the check whose message could not be rendered.
        check_id: String,
        /// The `{var}` name, which is also the projected column name.
        binding: String,
        /// Engine that reported the type (e.g. `"postgres"`, `"mysql"`).
        engine: &'static str,
        /// The driver-reported type name for that column.
        type_name: String,
    },

    /// [`drift_findings`](crate::drift_findings) was called with nothing to
    /// compare.
    ///
    /// An empty candidate set is not a clean schema — it is a check that never
    /// ran. Returning "no findings" for it would report success for work that
    /// was never done, which is exactly what a drift gate exists to prevent.
    #[error(
        "schema drift has nothing to compare: no schema description was supplied — \
         a `[[sql]]` block whose schema glob matched no file cannot be checked for drift"
    )]
    NoSchemasToCompare,

    /// Every schema the drift check would read is missing from the database.
    ///
    /// `current_schemas(false)` skips search-path entries that do not exist, so
    /// a `search_path` naming only absent schemas resolves to nothing. Reading
    /// nothing and comparing it against nothing is a silent all-clear on a
    /// database the check never actually looked at.
    #[error(
        "schema drift found no schema to read: neither the connection's search_path ({search_path:?}) \
         nor the schemas the committed DDL qualifies ({declared:?}) name a schema that exists in \
         this database"
    )]
    EmptySchemaScope {
        /// The search path as `current_schemas(false)` reported it.
        search_path: Vec<String>,
        /// Schema qualifiers taken from the DDL's own object names.
        declared: Vec<String>,
    },

    /// A schema named for catalog introspection is not in the database.
    #[error("cannot introspect schema `{schema}`: it does not exist in this database")]
    IntrospectSchemaNotFound {
        /// The schema as requested.
        schema: String,
    },

    /// The two sides of a comparison come from different PostgreSQL majors,
    /// whose deparsed text is not comparable.
    #[error(
        "cannot compare a PostgreSQL {live} database with a PostgreSQL {desired} shadow database: \
         run the shadow database on the same major version as the target"
    )]
    ServerMajorMismatch {
        /// Major version of the target server.
        live: i32,
        /// Major version of the shadow server.
        desired: i32,
    },

    /// No server was named for the schema files to run on.
    #[error(
        "no shadow server: name a separate disposable server of the target's major version, or opt in to the \
         target's own server with a dedicated unprivileged role"
    )]
    ShadowServerRequired,

    /// The server named as a separate shadow server is the target's.
    #[error(
        "the shadow server is the target server: schema files can change the whole cluster, so name a separate \
         server, or opt in to the target's server with a dedicated unprivileged role"
    )]
    ShadowOnTargetServer,

    /// The role for a shadow database on the target's server can change the
    /// cluster.
    #[error(
        "role `{role}` cannot run schema files on the target server: it has to log in itself, without SUPERUSER, \
         CREATEROLE, CREATEDB, REPLICATION or BYPASSRLS, and be a member of no role"
    )]
    ShadowRolePrivileged {
        /// The connecting role.
        role: String,
    },

    /// Ownership was asked for with a shadow database on the target's server,
    /// whose role cannot give objects away.
    #[error("owners cannot be compared with a shadow database on the target server: use a separate server")]
    ShadowOwnershipUnsupported,

    /// A plan could not be written as JSON, or what was read is not a plan of
    /// the format this release reads.
    #[error("not a usable plan: {reason}")]
    PlanFormat { reason: String },

    /// The schema files hold no statement. Comparing against them would plan
    /// the drop of everything.
    #[error("the schema files hold no SQL statement, so there is no desired state to compare with")]
    EmptyDesiredSchema,

    /// A schema file cannot be read or split into statements.
    #[error("cannot read schema file `{path}`: {reason}", path = path.display())]
    SchemaFile {
        /// The file.
        path: std::path::PathBuf,
        /// Why.
        reason: String,
    },

    /// A statement of a schema file was refused, by the server or before it
    /// reached the server.
    #[error("schema file `{path}`, line {line}: {reason}", path = path.display())]
    ShadowStatement {
        /// The file.
        path: std::path::PathBuf,
        /// Line of the statement's first token.
        line: usize,
        /// The server's message, or why the statement is not allowed.
        reason: String,
    },

    /// The schema files open a transaction and never end it, so what follows it
    /// would be rolled back unseen.
    #[error("the schema files leave a transaction open: add the missing COMMIT")]
    ShadowTransactionOpen,

    /// Creating or dropping the shadow database failed.
    #[error("cannot {operation} shadow database `{database}`: {}", error_chain(&**source))]
    ShadowDatabase {
        /// `create` or `drop`.
        operation: &'static str,
        /// Name of the shadow database.
        database: String,
        /// Underlying driver error.
        #[source]
        source: Box<dyn std::error::Error + Send + Sync>,
    },

    /// The task that builds the shadow database did not finish.
    #[error("building the shadow database failed: {reason}")]
    ShadowTask {
        /// What the runtime reported.
        reason: String,
    },

    /// A schema named for a snapshot is not in the database. Reported rather
    /// than skipped: a typo would otherwise write an empty snapshot that CI
    /// records as a successful run.
    #[error("cannot snapshot schema `{schema}`: it does not exist in this database")]
    SnapshotSchemaNotFound {
        /// The schema as requested.
        schema: String,
    },

    /// An object a snapshot keeps needs something that is not part of it: a
    /// type whose schema is not selected or that is excluded, an extension left
    /// out, the parent of a partition. Replaying the snapshot would fail on the
    /// missing object, so nothing is written.
    #[error("cannot snapshot {object}: it uses {depends_on}, which is not part of the snapshot ({hint})")]
    SnapshotMissingDependency {
        /// The object that is kept, as `schema.name`.
        object: String,
        /// What it needs, as `schema.name`.
        depends_on: String,
        /// How to put `depends_on` into the snapshot.
        hint: String,
    },

    /// No connection URL could be resolved from CLI, env, or config.
    #[error("no database URL provided — pass a positional URL, set DATABASE_URL, or set SCYTHE_DATABASE_URL")]
    UrlMissing,

    /// A driver method was called before [`DbDriver::connect`] succeeded.
    #[error("driver {engine} is not connected — call connect() before run_all()")]
    NotConnected {
        /// Engine whose method was called.
        engine: &'static str,
    },

    /// A message template `{var}` placeholder had no matching column in the
    /// SQL row.  The canonical-time binding validation in
    /// [`crate::spec::validate_message_bindings`] should make this unreachable
    /// for built-in checks; this variant exists as a defence-in-depth guard
    /// for user-defined checks.
    #[error("check {check_id}: message placeholder '{{{binding}}}' not found in query result")]
    MessageBindingMissing {
        /// ID of the check whose message template is broken.
        check_id: String,
        /// The `{var}` name that was absent from the row.
        binding: String,
    },

    /// A check's SQL names a bind parameter this driver cannot supply.
    ///
    /// Reported instead of binding nothing: the query would then fail with
    /// "there is no parameter $1", which names neither the check nor the
    /// misspelled setting.
    #[error("check {check_id}: unknown parameter `{parameter}` — it is not one of the settings a check can bind")]
    UnknownCheckParameter {
        /// ID of the check that listed the parameter.
        check_id: String,
        /// The parameter name as the check wrote it.
        parameter: String,
    },

    /// A check names a row analyzer this driver does not implement.
    #[error("check {check_id}: unknown analyzer `{analyzer}`")]
    UnknownAnalyzer {
        /// ID of the check that named the analyzer.
        check_id: String,
        /// The analyzer name as the check wrote it.
        analyzer: String,
    },

    /// A shared row source failed to load earlier in the run, so the check that
    /// reads it afterwards reports that failure instead of running the source's
    /// statements again.
    #[error("check {check_id}: row source `{row_source}` could not be loaded: {detail}")]
    RowSourceUnavailable {
        /// ID of the check that asked for the source.
        check_id: String,
        /// The source name.
        row_source: String,
        /// The failure the first load reported.
        detail: String,
    },

    /// A check names a shared row source this driver does not implement.
    #[error("check {check_id}: unknown row source `{row_source}`")]
    UnknownRowSource {
        /// ID of the check that named the source.
        check_id: String,
        /// The source name as the check wrote it.
        row_source: String,
    },

    /// A result row carried a `finding_severity` value that is not a severity.
    #[error("check {check_id}: `finding_severity` is `{value}`, expected `warn` or `error`")]
    InvalidRowSeverity {
        /// ID of the check whose row carried the value.
        check_id: String,
        /// The value as the row carried it.
        value: String,
    },

    /// A canonical audit rule the default settings read has no such list.
    #[error("the embedded audit rule {rule_id} declares no `matcher_args.{key}` list")]
    CanonicalMatcherList {
        /// The audit rule the list is shared with.
        rule_id: String,
        /// The `matcher_args` key that was absent.
        key: String,
    },

    /// Two objects in the committed DDL reduce to the same schema-drift
    /// comparison key.
    ///
    /// Drift matches on the bare, unqualified name because scythe's catalog
    /// stores whatever the DDL wrote (`users` or `public.users`) while
    /// `pg_catalog` always knows the schema.  When the DDL declares the same
    /// bare name in two schemas, that key no longer identifies one object and
    /// there is no search path on this side to arbitrate — unlike the live
    /// side, which resolves the same collision by search-path position.
    ///
    /// Reported rather than resolved by picking one: whichever were picked
    /// would be a guess, and the guess would silently produce phantom
    /// missing-table and missing-column findings for the object that lost.
    #[error(
        "schema drift cannot tell {kind} `{first}` and `{second}` apart — both reduce to `{key}`, \
         and the DDL gives no search path to say which one the database's `{key}` is"
    )]
    AmbiguousSchemaObject {
        /// What collided: `"tables"` or `"enum types"`.
        kind: &'static str,
        /// The shared bare key both objects reduced to.
        key: String,
        /// The lexicographically first colliding name, as the DDL wrote it.
        first: String,
        /// The lexicographically second colliding name, as the DDL wrote it.
        second: String,
    },
}

/// Driver-error doubles shared by the unit tests of this crate.
#[cfg(test)]
pub(crate) mod test_support {
    /// A driver error whose own `Display` says nothing, with the useful text
    /// one level down — the exact shape `tokio_postgres::Error` has.
    #[derive(Debug)]
    struct OpaqueDriverError {
        cause: ServerMessage,
    }

    #[derive(Debug)]
    struct ServerMessage(&'static str);

    impl std::fmt::Display for OpaqueDriverError {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("db error")
        }
    }

    impl std::fmt::Display for ServerMessage {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str(self.0)
        }
    }

    impl std::error::Error for OpaqueDriverError {
        fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
            Some(&self.cause)
        }
    }

    impl std::error::Error for ServerMessage {}

    pub(crate) fn opaque(message: &'static str) -> Box<dyn std::error::Error + Send + Sync> {
        Box::new(OpaqueDriverError {
            cause: ServerMessage(message),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::opaque;
    use super::*;

    /// The whole point of the variant: a connection failure must say *why*.
    /// Before this, a wrong password, a missing database and a missing role all
    /// rendered as the same four characters.
    #[test]
    fn should_render_the_server_message_when_a_connection_fails() {
        let error = InspectError::Connect {
            engine: "postgres",
            source: opaque("FATAL: database \"does_not_exist\" does not exist"),
        };
        assert_eq!(
            error.to_string(),
            "connection to postgres failed: db error: FATAL: database \"does_not_exist\" does not exist"
        );
    }

    #[test]
    fn should_render_the_server_message_when_a_catalog_query_fails() {
        let error = InspectError::Query {
            engine: "postgres",
            check_id: "SC-INS01".to_string(),
            source: opaque("ERROR: permission denied for table pg_constraint"),
        };
        assert_eq!(
            error.to_string(),
            "postgres catalog query SC-INS01 failed: db error: \
             ERROR: permission denied for table pg_constraint"
        );
    }

    /// The unsupported-engine message must name the engine the user asked for.
    /// Naming a different one sends the reader hunting for a scythe bug.
    #[test]
    fn should_name_the_requested_engine_when_it_is_unsupported() {
        let error = InspectError::Unsupported {
            engine: "sqlite".to_string(),
        };
        let rendered = error.to_string();
        assert!(rendered.starts_with("engine `sqlite` is not supported"), "{rendered}");
        // ~keep A bare `!contains("mysql")` used to stand in for this, and
        // stopped meaning anything once MySQL became a supported engine the
        // message legitimately lists. What must never happen is naming some
        // other engine as the *subject* of the failure -- the original defect,
        // where a SQLite user was told `engine "mysql" is not supported`.
        assert!(!rendered.contains("engine `mysql`"), "{rendered}");
        assert!(!rendered.contains("engine `postgres`"), "{rendered}");
    }

    #[test]
    fn should_name_the_column_and_type_when_a_binding_cannot_be_rendered() {
        let error = InspectError::UnrenderableBinding {
            check_id: "USER-INS-001".to_string(),
            binding: "ratio".to_string(),
            engine: "postgres",
            type_name: "numeric".to_string(),
        };
        assert_eq!(
            error.to_string(),
            "check USER-INS-001: message placeholder '{ratio}' is bound to column `ratio` of \
             postgres type `numeric`, which cannot be rendered as text — cast it to text in the \
             check's SQL and re-alias it as `ratio`"
        );
    }

    #[test]
    fn should_name_the_check_and_parameter_when_a_parameter_is_unknown() {
        let error = InspectError::UnknownCheckParameter {
            check_id: "SC-INS15".to_string(),
            parameter: "no_such_setting".to_string(),
        };
        assert_eq!(
            error.to_string(),
            "check SC-INS15: unknown parameter `no_such_setting` — it is not one of the settings a check can bind"
        );
    }

    #[test]
    fn should_name_the_check_and_value_when_a_row_severity_is_invalid() {
        let error = InspectError::InvalidRowSeverity {
            check_id: "SC-INS17".to_string(),
            value: "loud".to_string(),
        };
        assert_eq!(
            error.to_string(),
            "check SC-INS17: `finding_severity` is `loud`, expected `warn` or `error`"
        );
    }

    #[test]
    fn should_name_the_engine_that_reported_an_unrenderable_type() {
        let error = InspectError::UnrenderableBinding {
            check_id: "SC-INS-MY03".to_string(),
            binding: "max_value".to_string(),
            engine: "mysql",
            type_name: "decimal".to_string(),
        };
        assert!(error.to_string().contains("mysql type `decimal`"), "{error}");
    }
}
