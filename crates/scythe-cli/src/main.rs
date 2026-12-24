use clap::{Args, Parser, Subcommand};

mod commands;

#[derive(Parser)]
#[command(name = "scythe", version, about = "SQL-to-code generator")]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Generate code from SQL schema and queries
    Generate {
        /// Path to config file
        #[arg(short, long, default_value = "scythe.toml")]
        config: String,
        /// Allow a `[[sql.gen]]` `output` directory to resolve outside the
        /// project root (via `../` traversal or an absolute path). Off by
        /// default: without it, such a path is rejected before anything is
        /// written.
        #[arg(long)]
        allow_output_escape: bool,
        /// Validate each target's generated output with the real
        /// compiler/linter for its language (`poly`, `tsc`, `javac`,
        /// `kotlinc`, `gofmt`, `ruby`, ...), reporting per target whether it
        /// was validated, skipped (no validator for that language, or the
        /// tool it needs is not installed), or failed. Exits 2 -- not 1 --
        /// if any target fails.
        ///
        /// Off by default: it shells out to external toolchains that may not
        /// be installed, so making it the default would break `generate` for
        /// anyone missing one.
        #[arg(long)]
        validate_output: bool,
        /// Run the `check` query rules over every analyzed query of every
        /// `[[sql]]` block before anything is written, and exit 2 (writing
        /// nothing) if any reports an error-severity finding. Rule severities
        /// follow `[lint]` in `scythe.toml`, exactly as in `scythe check`.
        /// Equivalent to `strict = true` under `[scythe]`.
        ///
        /// A placeholder that no generated parameter binds is an error with or
        /// without this flag; `--strict` adds the rest of the query rules.
        #[arg(long)]
        strict: bool,
        /// Generate exactly as `generate` does, but write nothing: compare
        /// each output file with what generation would write and print every
        /// stale or missing path to stderr, one per line, exiting 2 if any
        /// differs (including a generated file that a `per_file` layout would
        /// now remove) and 0 if all match. Combines with `--strict`, which
        /// still runs first.
        #[arg(long, conflicts_with = "validate_output")]
        check: bool,
    },
    /// Apply and track database migrations (`apply`, `status`, `baseline`,
    /// `verify`), or convert a sqlc project: `scythe migrate [SQLC_CONFIG]`
    /// migrates from sqlc to scythe format. PostgreSQL TLS follows the URL's
    /// `sslmode` and `sslrootcert`; `status --check` exits 3 when a file is
    /// pending or changed.
    #[command(args_conflicts_with_subcommands = true)]
    Migrate {
        #[command(subcommand)]
        command: Option<MigrateCommand>,
        /// Path to sqlc config file
        #[arg(default_value = "sqlc.yaml")]
        sqlc_config: String,
    },
    /// Validate SQL without generating code. Exits 0 clean, 2 on
    /// error-severity findings (unless --exit-zero) -- including an
    /// unparseable query (SC-PARSE01/02) or a `[sql.gen]` target that
    /// `scythe generate` would refuse to construct (SC-PRV09), both
    /// reported without discarding findings collected from the rest of the
    /// config -- 1 on operational failure (unreadable config, or other I/O
    /// error).
    Check {
        #[arg(short, long, default_value = "scythe.toml")]
        config: String,
        /// Verify inferred query types and detect schema drift against a live
        /// database.
        ///
        /// Each query is prepared server-side (never executed) and the reported
        /// result columns and parameters are diffed against static inference
        /// (SC-VER*). The committed schema is then compared against the live
        /// catalog for missing tables and columns, type mismatches, nullability
        /// mismatches and enum drift (SC-DRF*). PostgreSQL only. Without this
        /// flag `check` needs no database.
        ///
        /// Preparing a statement cannot report nullability, so SC-DRF06 —
        /// reading the catalog directly — is the only check that can tell you a
        /// `NOT NULL` in your DDL is not true in the database.
        ///
        /// Opt-in by design: the URL is never picked up from the environment,
        /// so `scythe check` cannot start requiring a database just because
        /// `DATABASE_URL` happens to be set.
        #[arg(long)]
        database_url: Option<String>,
        /// Output format: human, sarif, json, github, junit, gitlab, or gcc
        #[arg(long, default_value = "human")]
        format: String,
        /// Write findings to a file instead of stdout
        #[arg(short, long)]
        output: Option<String>,
        /// Exit 0 even if error-severity findings are present
        #[arg(long)]
        exit_zero: bool,
    },
    /// Format SQL files using sqruff
    Fmt {
        /// Path to config file
        #[arg(short, long, default_value = "scythe.toml")]
        config: String,
        /// Check formatting without modifying files
        #[arg(long)]
        check: bool,
        /// Show diff of formatting changes
        #[arg(long)]
        diff: bool,
        /// SQL dialect (e.g. ansi, postgres, mysql, bigquery)
        #[arg(long)]
        dialect: Option<String>,
        /// Glob of files to leave unformatted, relative to the config's
        /// directory (repeatable; adds to `[fmt] exclude`). Applies to files
        /// named on the command line as well as config-resolved ones.
        #[arg(long, value_name = "GLOB")]
        exclude: Vec<String>,
        /// SQL files to format (if empty, uses config)
        files: Vec<String>,
    },
    /// Lint SQL files (scythe rules + sqruff rules). Exits 2 on any
    /// error-severity finding (unless --exit-zero), 1 on operational
    /// failure (unreadable config, unparseable SQL, invalid [lint.sqruff]).
    Lint {
        /// Path to config file
        #[arg(short, long, default_value = "scythe.toml")]
        config: String,
        /// Auto-fix violations where possible
        #[arg(long)]
        fix: bool,
        /// SQL dialect (e.g. ansi, postgres, mysql, bigquery)
        #[arg(long)]
        dialect: Option<String>,
        /// SQL files to lint (if empty, uses config)
        files: Vec<String>,
        /// Database URL for the auto-run `inspect` pass (live operational
        /// checks: missing FK indexes, disabled RLS, duplicate indexes).
        ///
        /// Opt-in by design, like `check`'s `--database-url`: without this
        /// flag (or a `[inspect].database_url` in scythe.toml), `lint` never
        /// connects to a database, even if `$DATABASE_URL` happens to be set.
        #[arg(long)]
        database_url: Option<String>,
        /// Output format: human (default), sarif, json, github, junit, gitlab, gcc
        #[arg(long, default_value = "human")]
        format: String,
        /// Write reporter output to file instead of stdout
        #[arg(short, long, value_name = "PATH")]
        output: Option<String>,
        /// Exit 0 even if error-severity findings are present
        #[arg(long)]
        exit_zero: bool,
    },
    /// Audit SQL files for security issues (privilege grants, dangerous
    /// functions, cartesian joins, unbounded LIKE, SECURITY DEFINER misuse).
    /// Exits with code 2 on any error-severity finding (unless --exit-zero).
    Audit {
        /// Path to config file
        #[arg(short, long, default_value = "scythe.toml")]
        config: String,
        /// Output format: human (default), sarif, json, github, junit, gitlab, gcc
        #[arg(long, default_value = "human")]
        format: String,
        /// Print the rule catalog (id, name, severity, category) and exit 0
        #[arg(long)]
        list_rules: bool,
        /// Print the description and CWE refs for a rule by id, then exit 0
        #[arg(long, value_name = "RULE_ID")]
        explain: Option<String>,
        /// Print the lock each DDL statement of the explicit SQL file(s) takes,
        /// what it blocks and whether it rewrites the table, then exit 0
        /// (PostgreSQL; text only, so `--format` other than human, `--severity`,
        /// `--exit-zero` and `--ignore-suppressions` are rejected; honours
        /// `[audit] migration_transaction` and `[audit.migration]` of the config)
        #[arg(
            long,
            conflicts_with_all = ["list_rules", "explain", "cluster_scope", "severity", "exit_zero", "ignore_suppressions"]
        )]
        explain_locks: bool,
        /// Drop findings below this severity (off|warn|error)
        #[arg(long, value_name = "LEVEL")]
        severity: Option<String>,
        /// Exit 0 even if error-severity findings are present
        #[arg(long)]
        exit_zero: bool,
        /// Write reporter output to file instead of stdout
        #[arg(short, long, value_name = "PATH")]
        output: Option<String>,
        /// Disable inline `-- scythe-audit: ignore[...]` annotations
        #[arg(long)]
        ignore_suppressions: bool,
        /// Fail closed on cluster-scoped PostgreSQL planned-schema statements
        /// (role/membership, database, tablespace, subscription, parameter
        /// privileges, ALTER SYSTEM, shared ownership). Inspects routine bodies
        /// recursively and refuses unresolved dynamic SQL. Requires explicit
        /// file arguments and the pinned parser helpers.
        #[arg(long)]
        cluster_scope: bool,
        /// PostgreSQL grammar for --cluster-scope: 15 or 18 (default 18)
        #[arg(long, value_name = "MAJOR")]
        pg_version: Option<String>,
        /// SQL dialect for explicit-file mode (postgres|mysql|sqlite|mssql|oracle|snowflake)
        #[arg(long)]
        dialect: Option<String>,
        /// SQL files to audit (if empty, uses config schema + queries)
        files: Vec<String>,
    },
    /// Inspect a live database for operational issues (missing FK indexes,
    /// disabled RLS with policies, duplicate indexes). Connects via
    /// tokio-postgres or mysql_async, chosen by the resolved dialect.
    /// Exits 2 on error-severity findings unless --exit-zero.
    ///
    /// Connection URL is resolved in order: positional argument, then
    /// $DATABASE_URL, then $SCYTHE_DATABASE_URL, then [inspect].database_url
    /// in scythe.toml, then (PostgreSQL) the libpq variables PGHOST, PGPORT,
    /// PGUSER, PGPASSWORD, PGDATABASE, PGSSLMODE, PGSSLROOTCERT and PGCONNECT_TIMEOUT when PGHOST
    /// or PGDATABASE is set. PostgreSQL TLS follows the URL's sslmode
    /// (disable, prefer, require, verify-ca, verify-full) and sslrootcert.
    Inspect {
        /// Database URL (e.g. postgres://user:pass@host/db)
        database_url: Option<String>,
        /// Output format: human (default), sarif, json, github, junit, gitlab, gcc
        #[arg(long, default_value = "human")]
        format: String,
        /// Print the check catalog (id, name, severity, description) and exit 0
        #[arg(long)]
        list_checks: bool,
        /// Print full rationale and remediation for a single check ID, then exit 0
        #[arg(long, value_name = "CHECK_ID")]
        explain: Option<String>,
        /// Drop findings below this severity (off|warn|error)
        #[arg(long, value_name = "LEVEL")]
        severity: Option<String>,
        /// Exit 0 even if error-severity findings are present
        #[arg(long)]
        exit_zero: bool,
        /// Write reporter output to file instead of stdout
        #[arg(short, long, value_name = "PATH")]
        output: Option<String>,
        /// Engine to target: postgres|postgresql or mysql|mariadb.
        /// Default: parsed from URL scheme.
        #[arg(long)]
        dialect: Option<String>,
        /// Path to config file (default: scythe.toml)
        #[arg(short, long, default_value = "scythe.toml")]
        config: String,
    },
    /// Print the statements that bring a live PostgreSQL (12 and later)
    /// database to the state the schema files declare. Exits 0 with no changes,
    /// 2 when changes are pending or an object cannot be planned, 1 on an error.
    ///
    /// The schema files run in a throwaway database on the server of
    /// --shadow-url, which has to have the target's major version. They are
    /// trusted input: they run with the rights of that URL's role, and a shadow
    /// database is not a sandbox. The target database is only read.
    ///
    /// Without SCHEMA_FILE arguments the files are the `schema` globs of a
    /// PostgreSQL [[sql]] block of the config.
    ///
    /// `schemas`, `grants`, `ownership`, `history_tables` and `ignore_objects`
    /// can also be set under [plan] in the config; --schema replaces its list,
    /// --history-table and --ignore-object add to theirs.
    ///
    /// The target URL is resolved in order: --database-url, $DATABASE_URL,
    /// $SCYTHE_DATABASE_URL, [inspect].database_url, then the libpq variables.
    /// A password given as an argument is visible to other local users; prefer
    /// the environment.
    Plan {
        /// Schema files, run in the order given
        #[arg(value_name = "SCHEMA_FILE")]
        schema_files: Vec<std::path::PathBuf>,
        /// Path to config file (default: scythe.toml)
        #[arg(short, long)]
        config: Option<String>,
        /// Name of the [[sql]] block whose `schema` files declare the state
        /// (required when the config has several blocks)
        #[arg(long, conflicts_with = "schema_files")]
        name: Option<String>,
        /// Target database URL
        #[arg(long)]
        database_url: Option<String>,
        /// Server to create the shadow database on. Falls back to
        /// $SCYTHE_SHADOW_DATABASE_URL
        #[arg(long)]
        shadow_url: Option<String>,
        /// Allow the shadow database on the target's own server. --shadow-url
        /// must then log in as an unprivileged role made for this
        #[arg(long, conflicts_with = "ownership")]
        shadow_same_server: bool,
        /// Schema to compare; repeat for several. Default: every user schema
        #[arg(long = "schema", value_name = "SCHEMA")]
        schemas: Vec<String>,
        /// Also plan privileges
        #[arg(long)]
        grants: bool,
        /// Also plan owners
        #[arg(long)]
        ownership: bool,
        /// History table of a migration tool to leave alone, as `name` or
        /// `schema.name`; repeat for several. `scythe_schema_migrations` always is
        #[arg(long = "history-table", value_name = "TABLE")]
        history_tables: Vec<String>,
        /// Leave alone objects that only the database has and this glob matches,
        /// by `name` or `schema.name`, with all that is on them; repeat for
        /// several. For what is created at run time, such as partitions
        #[arg(long = "ignore-object", value_name = "GLOB")]
        ignore_objects: Vec<String>,
        /// What to print: the statements, the JSON plan, or the statements with
        /// GitHub Actions annotations
        #[arg(long, value_enum, default_value_t)]
        format: commands::plan::PlanFormat,
        /// Also write the JSON plan to this file, for `scythe apply`
        #[arg(short, long, value_name = "PATH")]
        output: Option<std::path::PathBuf>,
    },
    /// Run a JSON plan of `scythe plan` against a PostgreSQL database. Exits 0
    /// when applied, 2 when the plan is refused (nothing was changed), 1 on an
    /// error.
    ///
    /// The plan file is trusted input: the SQL in it runs as written, with the
    /// rights of the connecting role, and its flags decide which --allow-* are
    /// needed. Apply only a plan whose origin and content you trust.
    ///
    /// The plan is refused when the database has changed since it was made, when
    /// the server's major version differs, when it lists objects that cannot be
    /// planned, or when a destructive, locking or security step is not allowed.
    /// An advisory lock keeps other applies out, not other sessions that change
    /// the schema. All steps run in one transaction, except those PostgreSQL
    /// does not allow in one (new enum values), which are committed first.
    Apply {
        /// The JSON plan
        #[arg(value_name = "PLAN")]
        plan: std::path::PathBuf,
        /// Path to config file, read for [inspect].database_url (default:
        /// scythe.toml when it exists)
        #[arg(short, long)]
        config: Option<String>,
        /// Target database URL; resolved as for `scythe plan`
        #[arg(long)]
        database_url: Option<String>,
        /// Run the steps that lose data
        #[arg(long)]
        allow_destructive: bool,
        /// Run the steps that block writes for longer than a catalog update
        #[arg(long)]
        allow_locking: bool,
        /// Run the steps that can widen access
        #[arg(long)]
        allow_security: bool,
        /// Seconds a statement waits for a lock, another apply's included; 0
        /// waits forever
        #[arg(long, value_name = "SECONDS", default_value_t = scythe_inspect::plan::DEFAULT_LOCK_TIMEOUT.as_secs())]
        lock_timeout: u64,
    },
    /// Write a live PostgreSQL schema as a deterministic DDL file usable as
    /// `schema` input: for objects the migrations cannot rebuild (extensions,
    /// tables another tool creates at run time). Reads the catalog directly;
    /// `pg_dump` is not needed. Exits 2 under --check when the file is stale.
    /// TLS follows the URL's sslmode and sslrootcert, as for `scythe inspect`.
    ///
    /// Connection URL is resolved in order: --database-url, then
    /// $DATABASE_URL, then $SCYTHE_DATABASE_URL, then the libpq variables
    /// PGHOST, PGPORT, PGUSER, PGPASSWORD, PGDATABASE, PGSSLMODE,
    /// PGSSLROOTCERT and PGCONNECT_TIMEOUT when PGHOST or PGDATABASE is set.
    ///
    /// Objects matching `[check] ignore_objects` in scythe.toml (read when the
    /// file exists) or --exclude are left out. A view that reads a left-out
    /// object, a foreign key to one, and an extension in a schema that is not
    /// selected are left out too, with a warning. A table, type, function or
    /// check constraint that uses a type that is not part of the snapshot is an
    /// error.
    Snapshot {
        /// Database URL (e.g. postgres://user:pass@host/db)
        #[arg(long)]
        database_url: Option<String>,
        /// Schema to include; repeat for several. Default: every schema a
        /// user can own. A schema the database does not have is an error.
        #[arg(long = "schema", value_name = "SCHEMA")]
        schemas: Vec<String>,
        /// Schema to leave out by exact name; repeat for several
        #[arg(long = "exclude-schema", value_name = "SCHEMA")]
        exclude_schemas: Vec<String>,
        /// Glob of objects to leave out, matched against `schema.name` or the
        /// bare name, case-insensitively; repeat for several
        #[arg(long, value_name = "GLOB")]
        exclude: Vec<String>,
        /// Also write COMMENT ON statements for tables, views and columns
        #[arg(long)]
        comments: bool,
        /// Write the DDL to this file instead of stdout
        #[arg(short, long, value_name = "PATH")]
        output: Option<String>,
        /// Compare the DDL with the --output file instead of writing it; exit
        /// 2 when they differ
        #[arg(long, requires = "output")]
        check: bool,
        /// Path to config file, read for `[check] ignore_objects`. Default:
        /// scythe.toml when it exists
        #[arg(short, long)]
        config: Option<String>,
    },
}

/// Options shared by every `scythe migrate` runner subcommand.
#[derive(Args)]
struct MigrateTarget {
    /// Path to config file
    #[arg(short, long, default_value = "scythe.toml")]
    config: String,
    /// Name of the `[[sql]]` block whose `schema` files are the migrations
    /// (required when the config has several blocks)
    #[arg(long)]
    name: Option<String>,
    /// Database URL. Falls back to $DATABASE_URL, then $SCYTHE_DATABASE_URL,
    /// then [inspect].database_url in scythe.toml, then (PostgreSQL) the libpq
    /// variables PGHOST, PGPORT, PGUSER, PGPASSWORD, PGDATABASE, PGSSLMODE,
    /// PGSSLROOTCERT and PGCONNECT_TIMEOUT. PostgreSQL TLS follows the URL's sslmode and sslrootcert
    #[arg(long)]
    database_url: Option<String>,
    /// History table, optionally schema-qualified
    #[arg(long, default_value = commands::migrate_run::DEFAULT_TABLE)]
    table: String,
    /// Seconds to wait for the migration lock held by another runner
    #[arg(long, default_value_t = commands::migrate_run::DEFAULT_LOCK_TIMEOUT_SECS)]
    lock_timeout: u64,
}

impl MigrateTarget {
    fn into_opts(self, action: commands::migrate_run::MigrateAction) -> commands::migrate_run::RunMigrateOpts {
        commands::migrate_run::RunMigrateOpts {
            config_path: self.config,
            block: self.name,
            database_url: self.database_url,
            table: self.table,
            lock_timeout_secs: self.lock_timeout,
            action,
        }
    }
}

/// Database migration runner for PostgreSQL, MySQL/MariaDB and SQLite.
/// Migration files are the `schema` globs of a `[[sql]]` block; each file's
/// name is its version. Exits 2 when an applied file changed after it was
/// applied; `status --check` exits 3 when a file is pending or changed.
/// PostgreSQL TLS follows the URL's `sslmode` and `sslrootcert`.
#[derive(Subcommand)]
enum MigrateCommand {
    /// Run pending migration files, one transaction per file. A file with a
    /// statement that cannot run in a transaction (CREATE INDEX CONCURRENTLY)
    /// or a `-- scythe:no-transaction` header runs statement by statement, and
    /// so does every MySQL file, since MySQL commits DDL implicitly.
    Apply {
        #[command(flatten)]
        target: MigrateTarget,
        /// Print the migrations that would run without running them
        #[arg(long)]
        dry_run: bool,
        /// Run pending files that sort before the latest applied file
        /// (refused with exit 2 otherwise)
        #[arg(long)]
        allow_out_of_order: bool,
        /// Audit the pending files first and refuse (exit 2) on
        /// error-severity findings
        #[arg(long)]
        audit: bool,
    },
    /// List every migration file as applied, pending, changed or missing
    Status {
        #[command(flatten)]
        target: MigrateTarget,
        /// Output format: human (default), json
        #[arg(long, default_value = "human")]
        format: String,
        /// Exit 3 after printing when a file is pending or changed or a
        /// recorded version has no file
        #[arg(long)]
        check: bool,
    },
    /// Record existing migration files as applied without running them, for a
    /// database already migrated by another tool. With --from, record the
    /// files that tool's history names instead (PostgreSQL only); exits 2
    /// without recording when a recorded name has no file (record the files
    /// that exist with `baseline <version>` instead) or the history has a
    /// gap. Stop the other tool while it runs: its lock is not honoured.
    Baseline {
        #[command(flatten)]
        target: MigrateTarget,
        /// Last migration file name to record (default: every pending file)
        version: Option<String>,
        /// Import the history of another tool: `node-pg-migrate`, or
        /// `node-pg-migrate=schema.table` for a table other than
        /// `pgmigrations` in the current schema. Cannot be combined with a
        /// file name
        #[arg(
            long,
            value_name = "TOOL[=TABLE]",
            value_parser = commands::migrate_run::HistorySource::parse,
            conflicts_with = "version"
        )]
        from: Option<commands::migrate_run::HistorySource>,
        /// With --from, exit 0 without recording anything when the other
        /// tool's history table does not exist (it never ran against this
        /// database), instead of failing
        #[arg(long, requires = "from")]
        if_exists: bool,
        /// With --from, import the history even when a file is not recorded
        /// but a later one is. The skipped files stay pending, so `apply` and
        /// `verify` need --allow-out-of-order too (or record them with
        /// `baseline <version>`)
        #[arg(long, requires = "from")]
        allow_out_of_order: bool,
        /// Print what would be recorded without recording it
        #[arg(long)]
        dry_run: bool,
    },
    /// Compare the checksums of applied migrations with the files on disk.
    /// Exits 2 if one changed, no longer has a file, or a pending file sorts
    /// before the latest applied one.
    Verify {
        #[command(flatten)]
        target: MigrateTarget,
        /// Do not treat a pending file before the latest applied file as an error
        #[arg(long)]
        allow_out_of_order: bool,
    },
}

fn run_migrate_command(command: MigrateCommand) -> Result<(), Box<dyn std::error::Error>> {
    use commands::migrate_run::{MigrateAction, Outcome, StatusFormat, run_migrate_runner};

    let opts = match command {
        MigrateCommand::Apply {
            target,
            dry_run,
            allow_out_of_order,
            audit,
        } => target.into_opts(MigrateAction::Apply {
            dry_run,
            allow_out_of_order,
            audit,
        }),
        MigrateCommand::Status { target, format, check } => target.into_opts(MigrateAction::Status {
            format: StatusFormat::parse(&format)?,
            check,
        }),
        MigrateCommand::Baseline {
            target,
            version,
            from,
            if_exists,
            allow_out_of_order,
            dry_run,
        } => target.into_opts(MigrateAction::Baseline {
            through: version,
            from,
            if_exists,
            allow_out_of_order,
            dry_run,
        }),
        MigrateCommand::Verify {
            target,
            allow_out_of_order,
        } => target.into_opts(MigrateAction::Verify { allow_out_of_order }),
    };
    let outcome = run_migrate_runner(opts)?;
    if outcome != Outcome::Clean {
        std::process::exit(outcome.exit_code());
    }
    Ok(())
}

// Exit 2 of `plan` and `apply` means pending changes or a refused plan, so their
// usage errors must not use it, as clap's do.
fn parse_cli() -> Cli {
    Cli::try_parse().unwrap_or_else(|error| {
        let exit_code_two_is_taken = std::env::args()
            .nth(1)
            .is_some_and(|command| command == "plan" || command == "apply");
        if exit_code_two_is_taken && error.use_stderr() {
            let _ = error.print();
            std::process::exit(1);
        }
        error.exit()
    })
}

fn exit_with(
    outcome: Result<commands::plan::Outcome, Box<dyn std::error::Error>>,
) -> Result<(), Box<dyn std::error::Error>> {
    let outcome = outcome?;
    if outcome != commands::plan::Outcome::Clean {
        std::process::exit(outcome.exit_code());
    }
    Ok(())
}

fn main() {
    let cli = parse_cli();

    let result = match cli.command {
        Commands::Generate {
            config,
            allow_output_escape,
            validate_output,
            strict,
            check,
        } => commands::generate::run_generate(&config, allow_output_escape, validate_output, strict, check),
        Commands::Migrate {
            command: Some(command), ..
        } => run_migrate_command(command),
        Commands::Migrate {
            command: None,
            sqlc_config,
        } => commands::migrate::run_migrate(std::path::Path::new(&sqlc_config))
            .map_err(|e| Box::new(e) as Box<dyn std::error::Error>),
        Commands::Check {
            config,
            database_url,
            format,
            output,
            exit_zero,
        } => commands::generate::run_check(commands::generate::RunCheckOpts {
            config_path: config,
            database_url,
            format,
            output,
            exit_zero,
        }),
        Commands::Fmt {
            config,
            check,
            diff,
            dialect,
            exclude,
            files,
        } => commands::fmt::run_fmt(&config, check, diff, dialect.as_deref(), &files, &exclude),
        Commands::Lint {
            config,
            fix,
            dialect,
            files,
            database_url,
            format,
            output,
            exit_zero,
        } => commands::lint_cmd::run_lint(commands::lint_cmd::RunLintOpts {
            config_path: config,
            fix,
            dialect,
            files,
            database_url,
            format,
            output,
            exit_zero,
        }),
        Commands::Audit {
            config,
            format,
            list_rules,
            explain,
            explain_locks,
            severity,
            exit_zero,
            output,
            ignore_suppressions,
            cluster_scope,
            pg_version,
            dialect,
            files,
        } => commands::audit::run_audit(commands::audit::RunAuditOpts {
            config_path: config,
            format,
            list_rules,
            explain,
            explain_locks,
            severity,
            exit_zero,
            output,
            ignore_suppressions,
            cluster_scope,
            pg_version,
            dialect,
            files,
        }),
        Commands::Inspect {
            database_url,
            format,
            list_checks,
            explain,
            severity,
            exit_zero,
            output,
            dialect,
            config,
        } => commands::inspect::run_inspect(commands::inspect::RunInspectOpts {
            database_url,
            format,
            list_checks,
            explain,
            severity,
            exit_zero,
            output,
            dialect,
            config_path: config,
        }),
        Commands::Plan {
            schema_files,
            config,
            name,
            database_url,
            shadow_url,
            shadow_same_server,
            schemas,
            grants,
            ownership,
            history_tables,
            ignore_objects,
            format,
            output,
        } => exit_with(commands::plan::run_plan(commands::plan::RunPlanOpts {
            schema_files,
            config_path: config,
            block: name,
            database_url,
            shadow_url,
            shadow_same_server,
            schemas,
            grants,
            ownership,
            history_tables,
            ignore_objects,
            format,
            output,
        })),
        Commands::Apply {
            plan,
            config,
            database_url,
            allow_destructive,
            allow_locking,
            allow_security,
            lock_timeout,
        } => exit_with(commands::plan::run_apply(commands::plan::RunApplyOpts {
            plan_path: plan,
            config_path: config,
            database_url,
            options: scythe_inspect::plan::ApplyOptions {
                allow_destructive,
                allow_locking,
                allow_security,
                lock_timeout: std::time::Duration::from_secs(lock_timeout),
            },
        })),
        Commands::Snapshot {
            database_url,
            schemas,
            exclude_schemas,
            exclude,
            comments,
            output,
            check,
            config,
        } => match commands::snapshot::run_snapshot(commands::snapshot::RunSnapshotOpts {
            database_url,
            schemas,
            exclude_schemas,
            exclude,
            comments,
            output,
            check,
            config_path: config,
        }) {
            Ok(commands::snapshot::SnapshotOutcome::Done) => Ok(()),
            Ok(commands::snapshot::SnapshotOutcome::Stale) => std::process::exit(2),
            Err(error) => Err(error),
        },
    };

    if let Err(e) = result {
        eprintln!("error: {e}");
        std::process::exit(1);
    }
}
