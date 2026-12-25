# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.23.0] - 2026-12-25

### Breaking changes

- Rust API: `AnalyzedParam` has a new `sql_type` field (set `None` in struct literals), and `AnalyzedColumn` has new
  `inferred_not_null`, `shadows_input` and `origin` fields (`false`, `false`, `Default::default()`).
  `scythe_codegen::overrides::find_override` returns `Option<Cow<str>>` instead of `Option<&str>`.
- Input that generated before can now fail: selecting an internal catalog type (`oid`, `reg*`, `xid`, `"char"`,
  `pg_node_tree`, ...) that the backend cannot decode, or binding one it cannot bind; a missing or ambiguous column
  anywhere in an expression; an unknown column, a subquery, `ISNULL` or `@optional` in an `ON CONFLICT ... WHERE`
  predicate; and, on `rust-sqlx`, a non-null override whose alias a reference cannot repeat.
- `scythe generate --strict` exits 1 on an unknown `[lint.rules]` id, SC-SEC11 reports more statements, and
  `scythe migrate` on MySQL and MariaDB refuses a file that leaves an empty transaction open.
- Generated types change, mostly on MySQL and MariaDB (integer arithmetic, `SUM`, unsigned values, divisions), and
  for window aggregates, SQLite divisions and PostgreSQL `oid` and `reg*`. Parameter names, optionality, signatures,
  declaration order and embedded SQL can change too.
- `rust-sqlx` no longer checks SQLite column types, or MariaDB `RETURNING` rows, at compile time.
- No Intel macOS (`x86_64-apple-darwin`) binary is published any more: there is no release archive, no
  `scythe-cli-darwin-x64` npm package and no `macosx_*_x86_64` wheel, the Homebrew formula requires Apple silicon and
  the GitHub Action fails on Intel macOS runners for 0.23.0 and later. Build from source with `cargo install scythe-cli`.

Regenerate after upgrading; `scythe generate --check` lists the stale files.

### Added

- `scythe_inspect::introspect_objects` reads a live PostgreSQL (12 and later) into a sorted `ObjectCatalog`: tables,
  constraints, indexes, types, sequences, views, functions, triggers, policies, row-level-security flags, extensions,
  owners, comments, column settings, opt-in privileges, the dependencies between them and the objects it cannot
  describe. It is the groundwork for the desired-state plan of #414.
- `scythe_inspect::compare_with_schema_files` runs the schema files in a throwaway shadow database and returns how the
  live database differs from it, object by object; `scythe_inspect::plan::diff` compares two catalogs without a
  database. The schema files run on a separate server unless the target's own is opted in to with a dedicated
  unprivileged role. Objects the comparison cannot plan are reported as unsupported, and nothing is detected as
  renamed. Definitions that only the server's deparser tells apart count as equal. Only what differs is reported: a
  dependent that a replacement would take along is not listed as created again. Schema files are trusted input.
- `scythe_inspect::plan::Plan` turns that comparison into a versioned JSON plan: ordered SQL statements, each
  classified as destructive, locking or security relevant, a fingerprint of the live catalog and a readable rendering.
  Changes it cannot make are reported as unsupported and leave the plan without steps, a revoke of a grant another
  role made and a drop that would take partitions of unselected schemas among them. Column type conversions that read
  `TimeZone`, `DateStyle` or `IntervalStyle`, and new columns whose default calls a function or is a value such as
  `CURRENT_DATE`, run under the database's settings.
- `scythe plan` prints the statements between a live PostgreSQL database and its schema files and saves them as JSON;
  `scythe apply` (`scythe_inspect::plan::apply`) runs a saved plan under an advisory lock and `lock_timeout`, after
  checking the server's major version and the fingerprint, with `--allow-destructive`, `--allow-locking` and
  `--allow-security` gates. A revoke the connecting role could not carry out refuses the plan. The plan file is
  trusted input. Migration history tables are not dropped:
  `scythe_schema_migrations`, and those named with `--history-table`. Exit codes: 0 done or no changes, 1 error, 2 changes
  pending, an object that cannot be planned or a refused plan.
- `[plan]` in `scythe.toml` sets the `schemas`, `grants`, `ownership` and `history_tables` of `scythe plan`.
  `scythe plan --format github` adds GitHub Actions annotations for flagged steps and unplannable objects, and the
  plan and apply guide has a CI gate workflow.
- `scythe plan --ignore-object <GLOB>` and `[plan] ignore_objects` leave alone objects only the database has, such as
  partitions created at run time. A change that would have to drop one of them cannot be planned.
- PostgreSQL system relations and functions resolve without schema stubs: the common `pg_catalog` tables and views,
  the common `information_schema` views (qualified only), and system functions such as `sha256`, `convert_to`,
  `to_regclass`, `pg_get_*` and `has_*_privilege`, whose bare `$n` arguments are typed. Relations and functions the
  schema declares still win. DuckDB and Redshift are unaffected (#418).
- `oid` and `reg*` types map to `int64`. As with system columns, selecting a value of an internal catalog type
  (`oid`, `reg*`, `xid`, `xid8`, `cid`, `tid`, an array of one of these, `"char"`, `"char"[]`, `pg_node_tree`,
  `aclitem[]`, `oidvector`, `int2vector`) is an error that names the cast to add, unless the backend decodes it.
  The value keeps its type through casts to such a type, `coalesce`, `CASE`, scalar subqueries, aggregates, set
  operations and declared function results.
- The system columns (`tableoid`, `xmin`, ...) of the built-in system tables resolve.
- `Catalog::from_ddl_for_engine` and `from_up_ddl_for_engine` set the engine before the schema is replayed.
- A `$n` parameter that PostgreSQL types (at its first use) as `oid`, `reg*`, `"char"` or an array of one is likewise
  an error naming the cast (`$1::bigint::oid`, `$1::text::regclass`), including for your own `oid` columns and system
  columns, but only where the generated code cannot bind it: every such type for `rust-sqlx` and
  `rust-tokio-postgres`, `reg*` and `"char"` for `python-asyncpg`, and `regnamespace`, `regrole` and `regcollation`
  for the Elixir backends.

### Changed

- `scythe generate --strict` (and `strict = true` under `[scythe]`) exits 1 without writing anything when
  `[lint.rules]` names an unknown rule id.
- MySQL and MariaDB: a `COALESCE`, `IFNULL`, `IF`, `CASE`, `GREATEST`, `LEAST` or `UNION` that mixes signed and
  unsigned integers is `decimal` on MariaDB, and on MySQL `int64`, or `decimal` where one side is
  `BIGINT UNSIGNED`. `MIN`, `MAX` and choices among unsigned values only stay unsigned, and `DIV` is an integer
  whatever its operands are (#461).
- `go-database-sql`, `java-jdbc`, `java-r2dbc`, `kotlin-jdbc`, `kotlin-r2dbc`, `csharp-mysqlconnector`, `php-pdo`
  and `php-amphp` on MySQL and MariaDB: `UNSIGNED` result columns have types that hold every value (Go `uint16` to
  `uint64`; Java and Kotlin `int`, `long` and `BigInteger`; C# `ushort`, `uint` and `ulong`; PHP `string` for
  `BIGINT UNSIGNED`). Field types change. Parameters keep their signed types, except in PHP (#461).
- `php-pdo` and `php-amphp` on MySQL and MariaDB: parameters compared with or written to a `BIGINT UNSIGNED`, or to
  an integer-valued `decimal`, are `int|string` instead of `int`, so a value read back as a `string` can be bound
  again. A `[[sql.type_overrides]]` naming `int64` keeps `int` (#461).
- `go-database-sql` on MySQL and MariaDB: a `decimal` that only holds integers (`SUM` of integers, or a mix of
  signed and unsigned ones) is `int64`, not `float64`, which rounded values past 2^53. A value outside `int64` is a
  scan error. Fields computed from unsigned columns this way are not `uint64` (#461).
- A parameter compared with such a value is an integer, where it was `decimal`: in Go a `float64` parameter could
  match, and delete, other rows (#461).
- `SUM` of a `FLOAT` or `REAL` is `float64` on MySQL, MariaDB, SQLite, DuckDB and SQL Server (#461).
- A window `SUM`, `AVG`, `MIN` or `MAX` is nullable when its argument is, when it has a `FILTER`, or when its frame
  can leave out the current row. Over a named window (`OVER w`) it is always nullable (#461).
- SQLite: `/` and `%` by anything but a non-zero literal are nullable, and `ifnull` and `iif` are known (#461).
- MySQL and MariaDB: `SUM` of an integer is `decimal`; unsigned arithmetic and bit operators stay unsigned; a `/`,
  `%`, `DIV` or `MOD` whose divisor is not a non-zero literal is nullable; `IF()` and `IFNULL()` are known; arithmetic
  on a `BOOLEAN` is an integer.
- MySQL and MariaDB integer arithmetic and literals are typed `int64` and integer `/` as `decimal`, as the server
  returns them, so `rust-sqlx` output compiles. Generated field types change for such columns.
- `rust-sqlx` query functions compile and run for column shapes that failed before (#443): SQLite expression
  columns, nullable and MySQL enum columns and parameters, PostgreSQL enum arrays, composites and nested-JSON
  columns, composite parameters, preserved-side columns of an outer join, select lists with several wildcards or
  two columns of one name, and `INSERT`/`DELETE ... RETURNING` on MariaDB. Every SQLite column is now selected
  with a type override, so sqlx no longer checks SQLite column types at compile time. MariaDB `RETURNING` rows are
  read with `sqlx::query`, by position, which is not checked at compile time.
- A column that does not exist is reported wherever it is written, not only as a bare column: `SELECT nope::bigint`,
  `upper(nope)`, `count(nope)` or `WHERE nope = 1` generated code before (#441). An ambiguous column inside such an
  expression is reported too. Names that are not columns are still accepted: date-part keywords, niladic keywords and
  pseudo-columns, variables, lambda parameters, columns of a `FROM` function, and output aliases where the dialect
  allows them.
- `rust-sqlx` output compiles for a non-null column the database describes as nullable: a cast or other expression,
  `count(*)`, a view column, a `UNION` column or a `@nonnull` column (#437). The column is selected `AS "name!"`, which
  expands a `*` that covers one, and an `ORDER BY`, `DISTINCT ON` or `GROUP BY` that named it now gives its position.
  A MySQL or SQLite reference inside an expression, `HAVING` or SQLite `WHERE`, and a Redshift lateral reference,
  repeats the aliased expression; where that is not possible generation fails and names the column. Regenerated SQL
  changes for these queries.
- A parameter that `INSERT ... VALUES` or an `UPDATE`/`DO UPDATE` assignment writes unchanged is named after that column, not after the column of an earlier expression that reads it (#436). Generated parameter names change for such queries.
- A parameter that a `DO UPDATE` assignment writes unchanged is also named after its column when an earlier `INSERT` expression reads it.
- A parameter passed to a schema function is no longer `Option` when an `AND`ed condition of the statement's own `WHERE` compares it, since a NULL would match no row (#435). Otherwise a function argument still accepts NULL, also in a query that returns a row without a match: an ungrouped aggregate, `HAVING` or grouping sets. Affects PostgreSQL `$n` placeholders.
- A composite type is declared once per file, ahead of the models and rows that use it, also when a `SELECT *` model
  and another query reach it (#455). Generated files that declare composites change order.
- A parameter in the index predicate of `INSERT ... ON CONFLICT (columns) WHERE ...` is now part of the
  generated signature; it was silently omitted while the SQL still referred to it. The predicate is now
  analyzed, so an unknown column or a subquery in it is an error, as is `@optional` on a parameter used there.
- SC-SEC11 now reports `RESET SESSION AUTHORIZATION`. A custom rule using the `session_mutation` matcher
  opts in with the `reset_session_authorization` kind.
- SC-SEC11 now reports the assignment spellings `SET role = ...` and `SET session_authorization = ...`.
- An `ON CONFLICT ... WHERE` predicate must now be parseable: `ISNULL` there is a syntax error, so write
  `IS NULL`.
- The CLI now tells the analyzer which `engine` a schema is for, views in the schema included; before, every engine of
  the PostgreSQL dialect was analyzed as PostgreSQL itself. Redshift and DuckDB queries no longer resolve
  PostgreSQL's system catalog, functions, system columns or nested `json_agg` structs, CockroachDB no longer gets the
  system columns, and `@optional` on a Redshift `LIMIT` or `OFFSET` is rejected.
- `scythe migrate` on MySQL and MariaDB refuses a file that leaves an empty transaction open and no longer refuses
  one that committed just before the check. The `PROCESS` privilege is no longer used.
- Splitting PostgreSQL SQL ends a `--` comment at a carriage return, as the server does. A file with CR line endings
  was read as one comment. A migration marker after a lone carriage return is found the same way, so a down
  section in such a file is left out rather than run.

### Fixed

- `INSERT ... SELECT <expr> ON CONFLICT` without a `FROM` clause is accepted, as PostgreSQL accepts it.
- MySQL and MariaDB: `CAST(x AS SIGNED)` and `CAST(x AS UNSIGNED)` generate instead of failing (#461).
- `rust-sqlx` on MySQL and MariaDB: `MIN`, `MAX` and `COALESCE` of unsigned columns, and nullable `TINYINT` columns,
  compile (#461).
- An override naming a column's own neutral type is honoured for `UNSIGNED` columns (#461).
- MySQL, MariaDB and SQLite: a column the database names in another case (`SELECT Name`, `AS Total`, or `*` over a
  column declared with capitals) is aliased to the name the generated code reads (#461).
- A bare `citext` column is cast with the schema of `CREATE EXTENSION citext SCHEMA ...`. PostgreSQL still compares
  case-sensitively while that schema is off the `search_path`, since it does not find the `citext` operators (#461).
- TypeScript composite encoders write array fields as array literals and `timestamp` and `date` values in local time,
  and `typescript-postgres` binds a composite holding other composites as text, so no inner type is cast by name.
- PostgreSQL composite parameters compared with `=` or `= ANY(...)` are cast to their type, and lists are converted
  element by element; several drivers failed at runtime before. A composite whose fields are all NULL no longer
  disables its `@optional` filter.
- A PostgreSQL `citext` parameter, `@optional` or not, is cast to `citext`, spelled with the schema the column names,
  so drivers that declare it as `text` no longer compare case-sensitively or insert it as `text`.
- A `db_type` override matches a schema-qualified database type (`citext` matches `public.citext`) and the elements of
  an array of one (`citext[]`).
- Backends that read a row by column name alias the columns the database names differently: unnamed expressions such
  as `a || b` or MySQL's `COUNT(*)`, and columns that share a name. Reading them failed at runtime before.
- `ORDER BY` on the server's name of an aliased expression (`"exists"`, `"substring"`) no longer fails.
- `rust-sqlx` on MySQL and MariaDB: `UNSIGNED` columns and results are `u16`, `u32` and `u64`, and nullable integer
  literals and arithmetic compile whether the server sends `INT` or `BIGINT`.
- `rust-sqlx` binds a parameter under the name in its signature (`as_`).
- `typescript-postgres` casts a composite `@optional` guard once.
- The migrate runner no longer says a whole file was rolled back when only its open transaction was (MySQL
  `completion_type=CHAIN`).
- `rust-sqlx`: unnamed nullable expressions get a column alias, `SELECT *` is followed through nested derived tables
  and schema-qualified tables, and `ORDER BY` on a column behind an unnamed expression is no longer rewritten.
- `python-asyncpg` and `python-psycopg3` import the range type they annotate.
- PHP backends bind a null enum for `@optional`, and JVM backends bind range parameters.
- `redshift`: `@optional` JSON parameters are no longer cast to `jsonb`.
- Queries of one table that reach different composite types no longer fail with a duplicate declaration.
- A column merged by `JOIN ... USING` or `NATURAL` is no longer ambiguous.
- `scythe audit` no longer reports `SC-PARSE01` for a PostgreSQL trigger whose function takes arguments (`EXECUTE FUNCTION f('a', 1)`) (#434), and a schema with such a `CREATE CONSTRAINT TRIGGER` now loads. sqlparser reads the arguments as data types (apache/datafusion-sqlparser-rs#2446).
- SC-SEC08 no longer reports a join whose side is a `SELECT` keyed by the whole primary key of one table, or a `SELECT` with no `FROM` that calls functions the schema declares to return a single value (#433). It still reports the join when the key comparison is not an `AND`ed equality with a parameter or literal, the query has an `@optional` parameter, the key is deferrable, a constraint, key column or MySQL `PRIMARY` index of the table or of a partitioned parent was dropped, another table inherits from it, the audited file is a schema or migration file or creates a table, temporary table or view of that name, MySQL compares a numeric key with a string literal, a called function has a set-returning overload, the side is a `FULL JOIN`, an `ORDER BY` may return a set, or the engine is Redshift or Snowflake, which do not enforce keys.
- A schema snapshot that is dropped before it finishes no longer leaves its transaction open on the connection.
- `scythe inspect` no longer fails the unused-index (SC-INS15) or table-bloat (SC-INS25) check as a whole when an index
  or table is dropped while it runs.
- A placeholder on the left of `LIKE` or `ILIKE` in a predicate (`$1 ILIKE email`) is bound instead of
  reported as unbound. It is typed as text only when nothing else in the statement types it.
- A `[lint.rules]` entry that names no rule was silently ignored: a mistyped id left its rule on, and
  `SC-ALLOW01` / `SC-ALLOW02`, whose severity is fixed, could not be switched off. `scythe check`,
  `scythe lint` and `scythe audit` now warn once on stderr, naming the id and the closest known id.
  The exit code of a config with such an entry is unchanged. An
  `[audit] extra_rules` file that does not load is named beside the unknown ids.
- A placeholder under nested casts inside `= ANY(...)` (`$1::bigint[]::oid[]`) is bound instead of reported as unbound.
- A rejected `@optional` in a `SET` assignment now names `@nullable` as the annotation to use.
- A set-returning function called with a column definition list (`jsonb_to_recordset($1::jsonb) AS r(id BIGINT, name TEXT)`, and `json_to_recordset`, `jsonb_to_record`, `json_to_record`) is analyzed with the list as its output columns, in `FROM`, `LATERAL` joins, CTEs and `INSERT ... SELECT`, instead of failing with `UNKNOWN_TABLE` or `UNKNOWN_FUNCTION` (#413). Columns are nullable, as a missing JSON key yields NULL. Only these built-ins (bare or `pg_catalog.`-qualified) qualify; functions declared in the schema keep their declared columns and types, and a misspelled or otherwise qualified name still fails. A declared function that returns `record` or `SETOF record` has no columns of its own, so it takes them from the list too instead of failing with `UNRESOLVED_TYPE`.
- List parameters work on PostgreSQL for `java-jdbc`, `java-r2dbc`, `kotlin-jdbc`, `kotlin-r2dbc`, `kotlin-exposed`,
  `ruby-pg` and `php-pdo`, which failed at runtime for every element type (#438). Generated files gain a small array
  encoder where the driver has none; every element is quoted and escaped. The R2DBC backends cast a list of JSON,
  network or interval values from `text[]`; `macaddr` lists and other element types they send as strings still need a
  cast in the query.
- Lists with NULL-accepting elements now compile on `java-r2dbc`, `kotlin-r2dbc`, `csharp-npgsql` and `rust-sqlx`.
- `ruby-pg` sends time parameters with their fraction of a second.
- An enum or composite declared with a quoted name (`"Color"`) is quoted in the casts the generated SQL adds.
- Enum labels containing quotes or backslashes are escaped in the generated code.
- `INT[][]` columns compile on `java-jdbc`, `java-r2dbc` and `kotlin-r2dbc`.
- Lists of enum values also work on `go-pgx`, `csharp-npgsql` and `rust-sqlx`. Their statements cast the placeholder
  (`$1::text[]::mood[]`), except on `rust-sqlx`, which names the Rust type.
- An enum or composite used only inside an array is declared in the generated file; before, the code referred to a type
  it did not define.
- `java-r2dbc` and `kotlin-r2dbc` `:batch` functions no longer hang with the transaction left open, and do nothing for
  an empty list or a `count` of zero.
- `java-r2dbc` and `kotlin-r2dbc` bind `json`, `jsonb`, `inet` and `interval` parameters, and read a NULL enum column as
  null instead of failing.
- `csharp-npgsql` binds `null` parameters, nullable enums, `json` and `jsonb` values and lists of them, which failed to
  compile or at runtime.
- Lists of composite values work on `go-pgx` and `csharp-npgsql`.
- `@optional` parameters are typed on `go-pgx` and `csharp-npgsql`, where PostgreSQL rejected the statement.
- A cast the query already writes after a placeholder is no longer repeated (`::text[]::mood[]::mood[]`).
- `:grouped` queries compile on `kotlin-r2dbc` and on `kotlin-jdbc` with `extension_functions`, and on the three Kotlin
  backends also when the child row has no columns.
- A NULL enum parameter no longer fails on `java-jdbc`, and compiles on `kotlin-jdbc`.
- `scythe migrate` on SQLite frees its lock file at once, even while another thread of the process is starting a child
  process.
- `rust-sqlx`: `:batch` queries with `RETURNING` compile; the rows are fetched and dropped (#455).
- `rust-sqlx`: a wildcard over a CTE or subquery column that the database has no name for (`a + 1`) compiles, as does a
  bare `*` whose source is a quoted mixed-case table or alias (#455). The embedded SQL names such columns in the CTE or
  subquery, and qualifies an expanded wildcard with the table or alias as written.
- `@optional` placeholders are typed on every backend for PostgreSQL-family engines except DuckDB, not only
  `typescript-pg`, `go-pgx` and `csharp-npgsql`, so the server no longer rejects the statement (#454). Composite,
  composite array and range parameters are typed too.
- `java-jdbc` and `java-r2dbc` declare nullable composite record components as boxed types, so a NULL field no longer
  throws `NullPointerException` (#454).
- `java-jdbc`, `kotlin-jdbc` and `kotlin-exposed` bind `json`, `jsonb`, `inet` and `interval` parameters on PostgreSQL,
  which rejected them as `character varying` (#454). `kotlin-exposed` files declare `PgOtherColumnType` for these and
  for lists.

## [0.22.2] - 2026-12-18

### Added

- `-- @allow RULE_ID[,RULE_ID...] reason` suppresses the named rules' findings on one query in
  `scythe check`, `scythe lint` and `scythe generate --strict`. A missing reason or rule id and an
  unknown rule id are errors (`SC-ALLOW01`); an `@allow` that suppresses nothing is a warning
  (`SC-ALLOW02`).
- `scythe generate --check` runs the full generation but writes nothing: it compares each output file
  with what generation would write, prints every stale or missing path to stderr, one per line, and
  exits 2 if any differs and 0 if all match. It combines with `--strict`.

## [0.22.1] - 2026-12-17

### Added

- `scythe migrate baseline --from <tool> --if-exists` exits 0 with a notice and records nothing when the
  other tool's history table does not exist, so a "baseline, then apply" deploy step also runs on a new
  database and on re-runs. It is valid only with `--from`; without it a missing table still exits 1.
- PostgreSQL connections read `$PGCONNECT_TIMEOUT` (seconds; `0` waits indefinitely, as in libpq) when the
  connection string sets no `connect_timeout`; a value that is not a number is an error naming the variable.

### Changed

- The TypeScript backends emit array parameters as `ReadonlyArray<T>` instead of `Array<T>`, so a caller
  holding a `readonly T[]` can pass it. Row and result field types are unchanged.

### Fixed

- PostgreSQL's advisory lock functions (`pg_advisory_lock`, `pg_advisory_xact_lock`, `pg_try_advisory_lock`,
  `pg_advisory_unlock` and their `_shared`/`_xact` forms) are typed instead of failing with
  `UNKNOWN_FUNCTION`, and a `void` result (an advisory lock or a function declared `RETURNS void`) no longer
  fails with `INTERNAL_ERROR: unknown neutral type: void`: `:exec`, `:exec_rows`, `:exec_result` and `:batch`
  ignore it, and `:one`, `:opt`, `:many` and `:grouped` report an error naming the column and suggesting `:exec`.
- A PostgreSQL `WITH ... INSERT ... SELECT`, `WITH ... UPDATE ... FROM` or `WITH ... DELETE ... USING`
  is analyzed like the same statement without the CTE: the placeholders of the INSERT's source `SELECT`,
  of `SET` and of `WHERE` are bound instead of failing with `UNBOUND_PLACEHOLDER`, and its `RETURNING`
  columns are reported.
- The SC-SEC08 cartesian-join audit rule no longer reports a join whose one side provably yields at most one
  row: a CTE or derived table that is a `SELECT` with no `FROM`, a one-row `VALUES`, an aggregate with no
  `GROUP BY`, or a query with `LIMIT 1`.

## [0.22.0] - 2026-12-16

### Added

- `scythe migrate baseline --from node-pg-migrate[=schema.table]` adopts a PostgreSQL database that
  node-pg-migrate migrated (issue #360): it reads the tool's history table (`pgmigrations` in the current
  schema by default; it must be a table) and records the matching files, matched by file name without
  `.up.sql` / `.sql`, as baselined. It exits 2 and records nothing when a recorded name has no file (record
  the files that exist with `baseline <version>` instead), the history has a gap, an applied file changed or
  two files share a name once the suffix is dropped; `--dry-run` refuses a gap too.
  `--allow-out-of-order` accepts a gap, but the gap files stay pending, so `apply` and `verify` need
  `--allow-out-of-order` too (or `baseline <version>`). It skips files scythe already recorded, works with
  `--dry-run`, and does not honour the other tool's lock, so stop that tool first. A `*.down.sql` file in the
  run order is reported with a hint to use `migration_format = "updown"` or an `*.up.sql` glob. It cannot be
  combined with a file name and is refused up front on MySQL and SQLite.
- `scythe migrate status --check` exits 3 after printing when a file is pending or changed or a recorded
  version has no file, with `--format json` as well (issue #360).
- PostgreSQL connections support TLS (rustls; issue #360). `sslmode` follows libpq: `disable`, `allow` (plain
  text first, TLS if the server answers the plain connection with an error), `prefer` (the default: TLS is
  attempted and the connection falls back to plain text if the server refuses it, the handshake fails or the
  server answers the encrypted connection with an error; with several hosts the retry follows the last host's
  error), `require` (encrypted; the certificate is not checked unless a root certificate file exists, then the
  chain is verified as in `verify-ca`), `verify-ca` (chain checked) and `verify-full` (chain and host name
  checked; a `hostaddr` without a `host` fails, as in libpq). A host list made only of Unix sockets never uses
  TLS, whatever the `sslmode`; a socket mixed into a TCP list under `require` or a `verify-*` mode fails
  closed and the next host is tried. An empty host in a list (`host=,db`, `PGHOST=a,,b`) is an error.
  `verify-ca` and `verify-full` take their roots from `sslrootcert=<PEM file>`, else `$PGSSLROOTCERT`, else
  `~/.postgresql/root.crt`, and fail when none exists; `sslrootcert=system` selects the bundled Mozilla web
  PKI roots, not the operating system store, makes `sslmode` default to `verify-full` and is an error with any
  other mode, as in libpq 16. Under `require` an explicit `sslrootcert` file that is missing fails naming it,
  where libpq connects unverified. When the `allow` or `prefer` retry fails too, the error reports both
  attempts, so a wrong password is not hidden behind a TLS error. `disable`, `allow` and `prefer` ignore
  `sslrootcert`. rustls is stricter than OpenSSL: a `CA:TRUE` server certificate and, under `verify-full`, a
  certificate without a subject alternative name are rejected; `~/.postgresql/root.crt` is read from `$HOME`,
  else `$USERPROFILE`, not `%APPDATA%`. `scythe inspect`, `scythe snapshot`, `scythe check --database-url` and
  `scythe migrate` share one connect path, and `scythe migrate` no longer rejects
  `sslmode=require|verify-ca|verify-full`.
- PostgreSQL commands (`inspect`, `snapshot`, `migrate`, `check --database-url`) read the libpq variables
  `PGHOST`, `PGPORT`, `PGUSER`, `PGPASSWORD`, `PGDATABASE`, `PGSSLMODE` and `PGSSLROOTCERT` as defaults for
  every keyword the connection string leaves unset, also a URL from `--database-url` or `$DATABASE_URL`.
  With no database URL from the flag, `$DATABASE_URL`, `$SCYTHE_DATABASE_URL` or `[inspect].database_url`,
  they build the connection when `PGHOST` or `PGDATABASE` is set; `PGDATABASE` alone connects to `localhost`
  over TCP, where libpq would use its default socket. A `hostaddr` without a `host` takes the host name from
  `PGHOST` (issue #360).
- `set_config(text, text, boolean)` and `current_setting(text [, boolean])` are in the PostgreSQL function
  catalog: both return text, placeholder arguments are typed text, and `current_setting` is nullable only
  when `missing_ok` is passed and is not the literal `false` (issue #398).
- `-- @optional` guards a predicate whose column side is a JSON access chain (`doc -> 'a' ->> 'b' = $1`,
  `doc #>> '{a,b}' = $1`, `doc -> 0 = $1`) the same way as a column, function call or cast operand. The
  guard stays `($1 IS NULL OR <predicate>)` and the parameter is typed from the expression (issue #397).
  A parenthesised operand with casts (`(doc ->> 'k')::int = $1`) is guarded too; a row value with a comma, or
  a parenthesised subquery holding the placeholder, is not an operand. A predicate followed by `#>`, `#>>`,
  `@>` or `?` (`doc ->> 'k' = $1 #>> '{b}'`) is no longer wrapped in the middle of a larger expression.
- `json_types_import = "../types/json"` on a TypeScript `[[sql.gen]]` target imports the types named by
  `-- @json` annotations: the generated file starts with one `import type { A, B } from "../types/json";`
  listing the sorted, de-duplicated types the queries reference (root identifier of each type path, from
  `-- @json` and `-- @type col = json_typed<...>`), and no import when none is referenced. With the option
  set, a `json_typed<...>` argument that is not a type name (`typeof x`, `Foo | null`) is an error, since the
  import is computed from its identifiers; without it any non-empty spelling is accepted as before. Neutral names
  (`int32`, `uuid`, `enum::`, `composite::`, manifest scalars) and TypeScript globals (`Array`, `Record`,
  `Date`, `Awaited`, `Error`, ...) are never imported, so a user type named like a global is not either. With
  `output_layout = "per_file"` each module imports only its own types and a relative specifier (`.`, `..`,
  `./x`, `../x`) is rebased for modules in subdirectories. A type named like a declaration or import of the
  module (an enum, row type, `Pool`, `z`, or a shared `_common.ts` declaration) is an error with a rename hint,
  and an empty value, or a backend that does not write TypeScript modules (`javascript-*` included), is a
  config error. Under `moduleResolution = "node16"` or `"nodenext"` write the extension yourself
  (`../types/json.js`), the specifier is written as given (issue #399).
- `schema_external = ["db/external.sql"]` on a `[[sql]]` block lists type-only schema files, for tables that
  a library creates at runtime. `generate`, `check`, `lint` and the `check --database-url` drift comparison
  read them (before the `schema` files, as plain SQL), but `scythe migrate` never applies, lists or
  baselines them and `scythe audit` and the migration rules skip them. A file matched by both `schema` and
  `schema_external`, or a `schema_external` pattern that matches nothing, is an error for those commands (issue
  #400). `scythe fmt` leaves external files alone, they are read as plain SQL (down sections cut) whatever
  `migration_format` says, and a `schema_external` pattern that matches nothing does not stop `scythe migrate`.
- `array_elements = "nullable" | "non_null"` under `[scythe]` sets whether array parameters take NULL elements
  by default (`non_null` unless set). `-- @nullable_elements` still applies to one parameter. Any other value
  is a config error (issue #321). New public API: `scythe_core::analyzer::analyze_with_options` with
  `AnalyzeOptions` and `ArrayElements`.
- PostgreSQL queries accept the `FOR NO KEY UPDATE` and `FOR KEY SHARE` row-locking
  clauses, with `OF table`, `NOWAIT` and `SKIP LOCKED`. The generated query keeps
  the clause exactly as written (issue #317). `scythe audit` reads them too. A literal or quoted
  identifier between the words (`FOR NO 'x' KEY UPDATE`) is no longer taken for whitespace: the
  statement is rejected as before.
- `migration_format = "dbmate" | "goose" | "node-pg-migrate" | "updown" | "plain"` on a `[[sql]]` block reads
  only the up part of migrations: the up section of dbmate, goose and node-pg-migrate files (including goose
  `StatementBegin` / `StatementEnd` markers), or the `*.up.sql` files of paired `*.up.sql` /
  `*.down.sql` migrations. A malformed file is an error (issue #359). A leading byte order mark is ignored,
  the `*.up.sql` / `*.down.sql` suffixes match ignoring case, and MySQL `#` comments count as comments
  before the up marker. The default `plain` format stops at a dbmate or goose down marker only, not at
  node-pg-migrate's, whose loose markers also match ordinary comments.
- `[check] ignore_objects` lists globs of live database objects that `scythe check --database-url` leaves out
  of the schema drift comparison, so a database shared with other tools can gate CI. `check` prints how many
  live objects the globs matched (issue #357). A glob that is not valid is an error that names it before any
  database is contacted, `**` means the same as `*`, and a qualified glob also ignores a DDL object written
  without a schema.
- `scythe generate --strict`, and `strict = true` under `[scythe]`, run the `check` query rules
  over every analyzed query of every `[[sql]]` block before anything is written. An error-severity
  finding writes nothing, reports the findings of all blocks together and exits 2, the code
  `scythe check` uses for findings (issue #330).
- Parameter types are inferred for `INSERT ... SELECT $1, $2` (from the target columns), the
  regular-expression operators `~`, `!~`, `~*`, `!~*`, `RLIKE` and `SIMILAR TO` (text), the JSON
  accessors `#>`, `#>>` (text-array path), and row-value comparisons `(a, b) < ($1, $2)` (pairwise)
  (issue #318). Only a projected placeholder, or a cast of one, takes the target column's type; a
  placeholder nested in an expression (`substr(email, $1)`) is typed by its own context.
- Arguments of `make_interval(...)` are typed and named (`days => $1` is an `int32` named `days`).
- A parameter whose type cannot be inferred fails with `UNRESOLVED_TYPE`, naming the query and the
  placeholder and suggesting an explicit cast, instead of `INTERNAL_ERROR: unknown neutral type`
  (issue #318). The key of a `->` or `->>` accessor is deliberately left untyped, since a `json`/`jsonb`
  operand accepts a key or an index: cast it (`$1::text`).
- `-- @type $N = <neutral_type>` declares a parameter's type when no cast can express it
  (issue #318). A duplicate `@type $N`, or one that disagrees with an explicit cast on that
  placeholder, is an `INVALID_ANNOTATION` error.
- New public API: `ErrorCode::UnboundPlaceholder` and `scythe_core::analyzer::numbered_placeholders`.
- `-- @row <TypeName>` names a query's row type so several queries share one
  declaration. The TypeScript backends emit the type once; two queries that
  declare the same name with different columns fail generation with an error
  naming both. Other backends ignore the annotation.
- `typescript-pg` accepts `zod_parse = true` (with `row_type = "zod"`), which
  validates every returned row with the generated Zod schema instead of
  casting it.
- `output_layout = "per_file"` on the TypeScript backends writes one module
  per query file (`queries/users.sql` becomes `users.ts`) plus a shared
  `_common.ts`, with relative ESM `.js` specifiers. `scythe check` verifies
  every module.
- `--format github|junit|gitlab|gcc` for `lint`, `check`, `audit` and `inspect`
  (alias `compact` for `gcc`). `github` emits GitHub Actions workflow commands
  for inline pull-request annotations (GitHub displays at most 10 error and 10
  warning annotations per step), `junit` JUnit XML with `errors="0"` on every
  suite, `gitlab` GitLab Code Quality JSON with stable fingerprints, and `gcc`
  `file:line:col: severity: message [RULE]`. Findings without a line are
  reported at line 1, and paths are reported relative to the working directory
  (including through symlinked prefixes such as `/tmp` and `/private/tmp`), so
  run `scythe` from the repository root in CI. A clean `junit` run emits one
  passing `scythe` test case, and `gitlab` fingerprints ignore the finding's
  position so they survive edits that move it (issue #351).
- `scythe fmt` accepts `[fmt] exclude = [...]` in `scythe.toml` and a
  repeatable `--exclude <glob>` flag to leave files, such as applied migrations
  under `schema`, unformatted. Excludes apply to files named on the command
  line as well as config-resolved ones, so a pre-commit hook that passes
  filenames honours them. Paths and patterns are made absolute and normalised
  lexically before matching, unknown keys under `[fmt]` are an error in both
  modes, and `[fmt] exclude` applies to `scythe fmt` only, not `scythe lint`
  (issue #316).
- `SC-SEC13` (`plpgsql-dynamic-sql-injection`, error, CWE-89, Postgres only)
  reports `EXECUTE` statements in `LANGUAGE plpgsql` function and procedure
  bodies that build the command string from a function parameter or variable
  with `||`, `concat` or `format('%s')` instead of `quote_ident` /
  `quote_literal` / `quote_nullable` (unqualified or `pg_catalog.`-qualified),
  `%I` / `%L` or `USING`. A variable is tainted when it receives a tainted
  value by `:=`, `=`, `DECLARE v text DEFAULT`, `v ALIAS FOR $n`,
  `SELECT ... INTO`, `FOR v IN SELECT ...` or `FOREACH v IN ARRAY ...`; the
  value flows through every function except the sanitizers and `length`,
  `strpos` and similar, and comparisons do not carry it. Only a cast of the
  whole operand to a safe type (`::int`, `CAST(x AS bigint)`) sanitizes it,
  and a parameter reassigned only through sanitizers (`tbl :=
  quote_ident(tbl)`) is clean afterwards. `$n` counts every declared
  parameter, `OUT` ones included. The finding notes when the routine is
  `SECURITY DEFINER`. The rule uses a hand-written scanner and a single
  severity (issue #346).
- `SC-SEC14` (`plpgsql-body-not-inspected`, warn, CWE-89, Postgres only)
  reports a PL/pgSQL routine whose body the `SC-SEC13` scanner cannot read (an
  unterminated string, quoted identifier or comment, or a body that is not a
  string literal), so an unread body is neither an injection error nor a
  silent pass (issue #346).
- `-- @nullable <name>` and `-- @nullable $N` mark a parameter nullable with no SQL rewrite. A bare name
  still means the output column when the query has one of that name; a name that matches neither a
  column nor a parameter is an `INVALID_ANNOTATION` error (issue #320).
- `-- @nullable_elements <param>[, ...]` allows NULL elements in an array parameter: `array<int32>`
  becomes `array<nullable<int32>>`, rendered per backend as `Array<number | null>`, `Vec<Option<i32>>`,
  `list[int | None]`, `[]*int32`, `List<Int?>`, `List<int?>`, and so on (issue #321).
- `-- @json <param> = <Type>` and `-- @json $N = <Type>` type a `json`/`jsonb` parameter. A
  `-- @type $N = json_typed<Type>` override no longer conflicts with a `$N::jsonb` cast (issue #322).
- New public API: `scythe_core::analyzer::rewrite_optional_params(sql, dialect, names, params)` and
  `rewrite_optional_params_pg` (the `@optional` rewrite, moved out of `scythe-codegen`; both parse the
  SQL and run the placement check `analyze` runs, returning `Result<String, ScytheError>`),
  `scythe_core::analyzer::strip_nullable`, `scythe_core::dialect::is_postgresql_engine`, and
  `scythe_core::sql_scan` (the dialect-aware SQL lexer `scythe-codegen` already used, moved into core
  so the rewrite and the backends share it).
- Lint rule `SC-S08` (`param-without-explicit-cast`, warn): flags a parameter whose type rests only
  on a literal it is compared with (`$1 > 0`, `$1 > -1`, `COALESCE($1, 'x')`, `COALESCE($1, NULL, 0)`)
  and suggests the cast in the dialect's syntax, with the placeholder as the query writes it:
  `$1::integer` on PostgreSQL, `CAST(? AS SIGNED)` on MySQL, `CAST(? AS INTEGER)` on SQLite, and the
  equivalents on MSSQL, Oracle and Snowflake. The message names the placeholder as written (`?`, `@p1`,
  `:1`, `$1`; a positional `?` carries its number, `? (#2)`), and a decimal is cast to the dialect's
  maximum precision: `DECIMAL(65, 30)` (MySQL) or `DECIMAL(38, 18)`/`NUMBER(38, 18)` (MSSQL, Oracle,
  Snowflake). The scale is 30 on MySQL and 18 elsewhere, so a longer fraction rounds, and on MSSQL,
  Oracle and Snowflake at most 20 integer digits fit. A typed binding of the placeholder
  elsewhere in the query (`$1 > 0 AND id = $1`) replaces the literal's type, whichever comes first.
  `AnalyzedQuery::weak_params` and `WeakParam` (position, literal and placeholder) expose the same
  classification (issue #345).
- Implicit columns resolve with their types: SQLite `rowid`, `_rowid_` and `oid` on a table that is not
  `WITHOUT ROWID` (`int64`, never NULL, matched case-insensitively even when quoted), and the PostgreSQL
  system columns `ctid` (`string`), `xmin`, `xmax`, `cmin`, `cmax` and `tableoid` (`int64`) on tables and
  materialized views. They are not provided on plain views, CTEs, derived tables, DuckDB, Redshift or
  CockroachDB, and never appear in `SELECT *`. Each source is searched on its own, declared columns first:
  a declared column shadows an implicit one of the same name in its own source, and an unqualified name
  that two sources provide, declared or implicit, is an `AMBIGUOUS_COLUMN` error. A SQLite `WITHOUT ROWID`
  table and a PostgreSQL materialized view change the catalog fingerprint; no other catalog's moves.
  An implicit column as an `INSERT` or `UPDATE` target is not supported yet. Most PostgreSQL drivers do
  not return `xid`, `cid`, `oid` or `tid` as an `int64` or a string, so generating code for such a column
  fails with `UNRESOLVED_TYPE` and asks for a cast (`ctid::text`, `xmin::text::bigint`) unless the backend
  decodes it: `python-asyncpg` decodes `oid`, `xid`, `xid8` and `cid`, `python-psycopg3` decodes `oid` and
  `tid` (issue #372).
- `catalog::RelationKind::MaterializedView` and `RelationDefinition::materialized_view` declare an
  inspected PostgreSQL materialized view, which has the system columns; `catalog::Table` is
  `#[non_exhaustive]` and built with `Table::new`. A catalog built by inspecting a database never
  declares a materialized view, so its queries do not see the system columns on one; declare it with
  `RelationDefinition::materialized_view` or in the schema DDL.
- `-- @fragment name(@a)` ... `-- @end` and `-- @include name` share SQL between queries. Fragments live in
  the query files or in files listed under the new `fragments` key of `[[sql]]`, may include other fragments,
  and are expanded before analysis. Named parameters are renumbered to the next free `$N` (every engine that
  parses as PostgreSQL: `postgresql`, `postgres`, `pg`, `cockroachdb`, `crdb`, `redshift` and `duckdb`). A `--
  @fragment`, `-- @end` or `-- @include` line inside a block comment or a multi-line string is text. A file
  listed under both `queries` and `fragments` is read once, and a file only under `fragments` may not declare
  a query. Errors in a definition (duplicate fragments, cycles, unused parameters, an unclosed body, a
  fragment that expands to more than 256 KiB or nests includes more than 16 levels deep) stop `generate`,
  `lint` and `audit` with the file and line; `scythe check` reports one as an `SC-PARSE01` finding, skips that
  `[[sql]]` block (no "All queries valid." and no `--database-url` verification, even with `SC-PARSE01`
  downgraded to a warning) and goes on with the other blocks and the report. An unknown fragment or bad `--
  @include` in a query is an `SC-PARSE01` finding in `scythe check` and `scythe lint`, which keep checking the
  rest; the message carries the file and line once. A `-- @fragment` body holds SQL, plain comments and `--
  @include` lines: any other `-- @word` line (`@name`, `@returns`, `@variants`, a custom annotation, ...) is
  rejected with the fragment name and line, because after expansion it would be an annotation of every query
  that includes it. `scythe audit` expands fragments and examines each query as written, with a `-- @variants`
  query audited on every combination (a finding only some combinations produce names the combination), and
  reports lines of the file as written; a bad `-- @include` stops the audit with the file and line, and a
  `fragments` key under `[[sql]]` is honoured. `scythe lint a.sql b.sql` shares the fragments of all the given
  files, as `scythe audit a.sql b.sql` does (issue #327). Files of different `[[sql]]` blocks may define the
  same fragment name: when sharing every file's fragments finds a duplicate, each file with queries sees its
  own fragments plus those of the files without queries, and only a name defined twice within that view is an
  `SC-PARSE01` finding. `scythe audit a.sql b.sql` resolves fragments the same way.
- `-- @inlcude`, `-- @fragmnt` and `-- @varients` get the "did you mean" suggestion of a misspelled keyword,
  so a mistyped `@include` no longer disappears into a custom annotation unnoticed. The singular or plural of
  a structural keyword (`@variant`, `@fragments`, `@includes`) and a name with another first letter
  (`@exclude`, `@invariants`) are custom annotations and are not flagged.
- `-- @variants name = a | b` with `{{name}}` markers selects an `ORDER BY` column, direction, lock mode or
  table name from an allowlist at run time. All combinations (at most 32) are analyzed and must return the
  same columns, parameter types, nullability and positions (parameter names may differ between combinations;
  the first combination's names are used); only a marker in live SQL is replaced, never one in a string
  literal, quoted identifier or comment, identically in analysis, `check --database-url` and generated code.
  The `typescript-pg`, `typescript-mysql2`, `typescript-better-sqlite3`, `typescript-node-sqlite`,
  `typescript-wasm-sqlite`, `typescript-duckdb` and `typescript-snowflake` backends (and their JavaScript
  forms) generate one function with a union-typed argument that picks the SQL with a function over the allowed
  keys and throws `Error("scythe: invalid <variant> value")` on any other value; other backends reject the
  query with an error naming the backend. The query rules (`scythe lint`, `scythe check` and `generate
  --strict`) run on every combination: a finding every combination produces is reported once, any other is
  reported per combination with `(variant: name = option)` appended. `@variants` cannot be combined with
  `@optional`, `:batch` or `:grouped`, a variant argument may not share a name with the connection argument,
  another variant or a parameter, and errors name the file and first line of the query. `Query` gains
  `variants: Option<VariantTemplate>` and `AnalyzedQuery` gains `variants: Vec<VariantSpec>` (issue #328).
- `scythe audit` builds a per-file migration context (`FileContext`, read by matchers through
  `LintContext::file`): the transaction a statement runs in (explicit `BEGIN` / `COMMIT` blocks and
  savepoints, or the transaction a migration runner wraps the file in), the `search_path` in effect (`SET`,
  `SET LOCAL`, `RESET`), and the tables, types, columns, `NOT VALID` constraints and enum values created
  earlier in the file (issue #332). `[audit] migration_transaction = "auto" | "per-file" | "none"` says
  whether the runner wraps files; `auto` infers it from dbmate and goose markers. Each dbmate `-- migrate:up`
  / `-- migrate:down` and goose `-- +goose Up` / `Down` section is its own transaction and session, and the
  statements before the first marker, which the runner never runs, are not checked. `ROLLBACK` and `ROLLBACK
  TO` discard what was created inside the rolled-back span and return the `search_path` to its value at
  `BEGIN` or at the savepoint. An unqualified name resolves through the effective `search_path` (quoted
  schemas keep their case, `SET search_path = ''` is an empty path), `ALTER TABLE ... RENAME TO`, `DROP
  TABLE`, `DROP COLUMN`, `ALTER COLUMN ... TYPE` and `ALTER TYPE ... RENAME TO` update the tracked objects,
  and `SET LOCAL` is kept apart from `SET`. A `CALL`, an `EXECUTE`, a `DO` block whose code names
  `search_path`, `set_config`, `EXECUTE` or `RESET` as a word (not inside an identifier such as `executed_at`,
  a comment or a string, and not the `EXECUTE` of a `GRANT` or `REVOKE`), and a `set_config(...)` call that
  can reach `search_path` make the `search_path` unknown (a function a `DO` block calls is not followed), and
  so does a statement the parser could not read whose text starts with `SET`, `RESET`, `DISCARD`, `CALL` or
  `EXECUTE` or calls `set_config` (also as a quoted name); queries, data-changing statements, `EXPLAIN`,
  `ALTER ROLE` / `DATABASE ... SET`, `REINDEX`, `CLUSTER`, `VACUUM`, `CREATE PUBLICATION` and other DDL do
  not, parsed or not: no unqualified name then resolves to something the file created, so SC-MIG03 does not
  exempt it. A session `SET search_path`, `RESET` or `DISCARD ALL` makes it known again, and a rollback undoes
  the uncertainty of the span it rolls back. A `set_config(...)` call that is the whole statement (an alias is
  fine; `FROM`, `WHERE`, `LIMIT`, `OFFSET`, `FETCH`, `ORDER BY`, `DISTINCT`, `GROUP BY`, `HAVING`, `INTO` and
  locking clauses are not) and whose arguments are literals (`'x'`, `E'x'` or either under a cast to `text`,
  `varchar` or `character varying` without a length) is read as the `SET` it stands for, whichever setting it
  names. An unparsed `ALTER TABLE ... SET SCHEMA` or `ALTER TYPE ... SET SCHEMA` moves the table or type it
  names (a value added to the type is used by its new name); one it cannot read exactly makes the file forget
  the objects it mentions (their columns, changes, type renames and added values), without touching the
  `search_path`. A statement before the first dbmate or goose marker is not reported as unparseable or
  unanalysed either, since the runner never runs it.
- `scythe audit` with files named on the command line builds the catalog from the config's `[[sql]]` schema
  globs, as config mode does, so SC-MIG26 sees a table created in an earlier file. Without a config the
  catalog is empty and the table's columns are unknown. The `[[sql]]` block of each file is chosen first (the
  block whose schema globs contain the file, else the first block of the audit's dialect), and only a chosen
  block is validated and loaded, so a broken block no audited file belongs to does not fail the run; a block
  with `schema_source = "execute"` executes its schema when it is chosen. A file held by a block of another
  dialect than `--dialect` prints a warning naming both. sql-migrate (`-- +migrate Up` / `Down`, whose
  `notransaction` option opts that section out; the command names are case-sensitive as in sql-migrate, and
  `StatementBegin` / `StatementEnd` open no section) and node-pg-migrate (a comment that is exactly `Up
  Migration` or `Down Migration`, in any case, counted only in a file with no dbmate, goose or sql-migrate
  marker) markers open sections like dbmate and goose. SC-MIG03 also exempts an index on a materialized view
  created earlier in the file (it follows an `ALTER ... RENAME TO` or `SET SCHEMA` like a table), SC-MIG05
  exempts a table created earlier in the file, and SC-MIG18 does while the table holds no rows: an `INSERT`,
  `COPY ... FROM`, `UPDATE` or `MERGE` that targets the table after it is created (also inside a `WITH`
  clause, and when the parser rejects the statement, which may have filled any table created so far), or
  `CREATE TABLE ... AS`, ends the exemption (issue #332). `CREATE ... IF NOT EXISTS` is never exempt and
  SC-MIG08 is not exempt. SC-MIG22 reports `CREATE SUBSCRIPTION` only without `create_slot = false` / `connect
  = false`. Findings come in statement order. Statement text is read only for PostgreSQL files.
- `LintRule::check_unparsed_statement` and `MatcherRegistry::register_unparsed` let a rule inspect the
  text of a statement the parser could not read, with the same file context as parsed statements.
  `scythe_core::code_tokens_as_text` returns the code tokens of a SQL text, and
  `scythe_core::code_tokens_as_text_iter` returns them one at a time. `LintContext::new` and
  `LintContext::with_file` build a context.
- SC-MIG22 concurrent-ddl-in-transaction: `CREATE INDEX CONCURRENTLY`, `DROP INDEX CONCURRENTLY`,
  `REINDEX ... CONCURRENTLY`, `REINDEX DATABASE` / `SYSTEM` / `SCHEMA`, `CLUSTER` without a table, `VACUUM`,
  `CREATE` / `DROP DATABASE`, `CREATE` / `DROP TABLESPACE`, `CREATE` / `DROP SUBSCRIPTION`, `ALTER SYSTEM`,
  `ALTER DATABASE ... SET TABLESPACE` and `DETACH PARTITION ... CONCURRENTLY` inside a transaction block,
  including statements the parser cannot read (issue #335); `REINDEX (CONCURRENTLY false)` is not
  concurrent. A dbmate `transaction:false` section holding other statements is sent as one
  multi-statement string, which PostgreSQL runs as an implicit transaction, so a `CONCURRENTLY` statement
  sharing it is reported too, also with `migration_transaction = "none"`.
- SC-MIG26 enum-value-used-in-same-transaction: an enum value added by `ALTER TYPE ... ADD VALUE` and
  bound to the enum in the same transaction (an `INSERT` column, `SET col = 'v'`, a comparison, a cast or
  typed literal, a default); a literal bound to another column is not reported (issue #339). A column
  written with a qualifier (`d.m`, `diary.m`) is matched against the relation the qualifier names, column
  names are compared exactly after case folding, the columns of a table that is not created in the file
  come from the catalog with the file's `DROP COLUMN`, `RENAME COLUMN` and `ALTER COLUMN ... TYPE`
  applied, also after an `ALTER TABLE ... RENAME TO` or `SET SCHEMA`. A table the file creates with a
  column list (`()` lists none) has only the columns it lists, one created with `(LIKE source)` has the
  columns `source` had then (also after a rename or move), and one created with `PARTITION OF parent` has
  the columns `parent` has, following a rename or move of `parent` and keeping the columns it had when
  `DETACH PARTITION` ran; the changes made before a `DROP TABLE` do not reach a table of the same name
  created after it. A table created with `AS` or `INHERITS` has columns that cannot be told. A column follows an
  `ALTER TYPE ... RENAME TO` of its type. A table whose columns cannot be told is skipped: an unqualified
  name the file created, changed or moved in a schema scythe could not tell (the `search_path` was
  unknown, or an `ALTER ... SET SCHEMA` it cannot read ran).
- SC-MIG27 validate-constraint-in-same-transaction: `VALIDATE CONSTRAINT` in the transaction that added
  the constraint `NOT VALID` (issue #340).
- SC-MIG21 unnamed-constraint (warn): a `UNIQUE`, `FOREIGN KEY`, `CHECK` or `EXCLUDE`
  constraint written without `CONSTRAINT <name>` in `CREATE TABLE` (table constraint or inline in a
  column), `ALTER TABLE ... ADD` or `ALTER TABLE ... ADD COLUMN`, whose generated name (`..._key`,
  `_fkey`, `_check`, `_excl`) can differ between environments (issue #334). `PRIMARY KEY` is not in the
  default `kinds`, because PostgreSQL always names it `<table>_pkey`; a custom rule can list `primary_key`.
  `NOT NULL`, `DEFAULT`, an unnamed `UNIQUE` or `PRIMARY KEY` added `USING INDEX`, `CREATE UNIQUE INDEX` and
  temporary tables are not reported. The message names the columns the constraint covers (`columns`
  binding). The matcher's `kinds` list (`unique`, `primary_key`, `foreign_key`, `check`, `exclude`) narrows
  the kinds in a custom rule.
- SC-MIG23 data-change-mixed-with-ddl (warn): an `UPDATE`, `DELETE`, `MERGE` or `INSERT ... SELECT` in the
  transaction that still holds the lock of an `ALTER TABLE`, a non-concurrent `CREATE INDEX`, a `TRUNCATE`
  or a `LOCK TABLE` in a mode that blocks writers (`SHARE` and stronger; no mode means `ACCESS EXCLUSIVE`)
  on a table the file did not create (issue #336). Only the first data change after the DDL is
  reported, and the message names the DDL statement. `ALTER TABLE` forms that take only `SHARE UPDATE
  EXCLUSIVE` (`VALIDATE CONSTRAINT`, `ATTACH PARTITION` on the parent, `SET` / `RESET (storage parameter)`,
  `ALTER COLUMN ... SET STATISTICS`, `CLUSTER ON`, `SET WITHOUT CLUSTER`), a `DROP TABLE`, a `LOCK TABLE` in a
  weaker mode, tables the file created, seed `INSERT ... VALUES` or constant `INSERT ... SELECT` without a
  `FROM` clause, and autocommit statements are exempt. `ATTACH PARTITION` also takes `ACCESS EXCLUSIVE` on the
  attached table, which a later data change on it hits. Not
  seen: a `DROP INDEX` lock, data changes made by `DO`, `CALL` or `SELECT fn()`, and tables locked only
  through a foreign key or `CASCADE`.
- SC-MIG24 set-not-null-on-existing-column (warn): `ALTER COLUMN ... SET NOT NULL`, which scans the table
  under `ACCESS EXCLUSIVE` (issue #337). Not reported on a table the file created while it holds no
  rows, nor after the file added and validated a `CHECK (col IS NOT NULL)` constraint (alone or joined by
  `AND`), which PostgreSQL 12 and later use to skip the scan; a check that is still `NOT VALID`, was
  dropped or rolled back, or is dropped by the same statement does not count. `DROP COLUMN` of any column
  the check's expression reads (not only the one it proves non-null: `CHECK (email IS NOT NULL AND
  length(name) > 3)` is gone once `name` is dropped, as PostgreSQL drops it) ends the check, and
  `RENAME COLUMN` of any of them carries it to the new name. The message offers a one-statement
  `ADD COLUMN ... NOT NULL DEFAULT <constant>` for a new column and the PostgreSQL 18 `NOT NULL ... NOT
  VALID` route. Fires under `scythe lint` too, where the file is not known.
- SC-MIG25 volatile-default-table-rewrite (error): `ALTER TABLE ... ADD COLUMN` with a `DEFAULT` that calls a
  listed volatile function (`clock_timestamp()`, `random()`, `gen_random_uuid()`, `nextval(...)`, also nested
  in a cast or operator), a stored generated column, an identity column or a `serial` column, each of which
  rewrites the table (issue #338). Constant and stable defaults (`false`, `now()`, `current_timestamp`) are
  catalog-only on PostgreSQL 11 and later and are not reported. A column of a domain type with constraints
  (`CREATE DOMAIN ... CHECK` / `NOT NULL` in the file; a domain the file did not create is not known and is
  not reported; `ALTER DOMAIN ... ADD CONSTRAINT` / `SET NOT NULL` and a domain created over a constrained
  domain count as constrained) is reported, since it scans or rewrites the table. A column added to an empty
  table the file created is exempt. The volatile functions are the rule's `functions` list; the matcher takes
  a required `mode = "volatile"`.
- SC-MIG39 default-of-unknown-volatility (warn, postgres): `ADD COLUMN` whose `DEFAULT` calls a function
  that is not on SC-MIG25's volatile list, not on the rule's `non_volatile_functions` list (`now()`,
  `lower()`, `md5()`, `to_jsonb()`, ...) and not created earlier in the file as `IMMUTABLE` or `STABLE`
  (issue #338). PostgreSQL treats a user function as `VOLATILE` unless declared otherwise, and a volatile
  default rewrites the table. It is the same matcher as SC-MIG25 with `mode = "unknown_volatility"`. Under
  `scythe lint` there is no file context, so a function created in the file counts as unknown. Functions
  the file created are tracked by schema and signature: a call is judged by the overload its argument count
  selects (defaults and `VARIADIC` counted), overloads of one arity are told apart by explicit casts
  (`f(x::int)`), and when the call does not settle it (an untyped literal) every
  overload that could take it must be `IMMUTABLE` or `STABLE`, and a call with a named argument is not
  matched to a signature, so every overload of the name must be. A column added to an empty table the file
  created is exempt. `CREATE OR REPLACE` replaces only the
  overload of the same input types, `ALTER FUNCTION ... IMMUTABLE | STABLE | VOLATILE`, `RENAME TO` and
  `SET SCHEMA` and `DROP FUNCTION f(types)` follow the overload they name, and an `ALTER` or `DROP` of a
  function or routine the parser cannot read (`ALTER ROUTINE`, `DROP ROUTINE`) makes the file forget every
  function of the names it mentions. A qualified call (`billing.f()`) is judged only by functions of that
  schema. Not followed: `ALTER ... DEPENDS ON EXTENSION`, ownership changes, implicit argument
  conversions between overloads of one arity, and `pg_catalog` functions the file shadows.
- `FileContext` also tracks the validated `CHECK (col IS NOT NULL)` constraints, the functions and the domains
  with constraints the file created and the locks and bulk data changes of a transaction
  (`FileContext::check_proves_not_null`, `FileContext::lock_held_before`,
  `FileContext::non_volatile_function_created_before`, `FileContext::constrained_domain_created_before`, and
  the `StatementScope` forms), and `scythe_lint::audit::file_context::bulk_data_change` names the table and
  kind (`BulkDataChange`) of an `UPDATE`, `DELETE`, `MERGE` or `INSERT ... SELECT`.
- `crate::audit::lock_table` maps each DDL statement shape to the PostgreSQL lock it takes (`LockMode`,
  `locks_of`): `CREATE INDEX` is `SHARE`, its `CONCURRENTLY` form `SHARE UPDATE EXCLUSIVE`, `DROP INDEX`,
  `DROP TABLE`, `TRUNCATE`, `VACUUM FULL`, `CLUSTER`, `REFRESH MATERIALIZED VIEW` and `DETACH PARTITION`
  `ACCESS EXCLUSIVE`, `ADD FOREIGN KEY` and `CREATE TRIGGER` `SHARE ROW EXCLUSIVE` (`ADD FOREIGN KEY` on
  both tables), `DROP TRIGGER` `ACCESS EXCLUSIVE`, `VALIDATE CONSTRAINT` `SHARE UPDATE EXCLUSIVE`, any
  other `ALTER TABLE` action `ACCESS EXCLUSIVE`, and whether the request waits (`LOCK TABLE ... NOWAIT`
  does not). The rules below read it, and their messages name the lock and what it blocks (issue #344).
  SC-MIG03 and SC-MIG05 name the lock the table gives: `SHARE` for a plain `CREATE INDEX` (writes wait,
  reads run), `ACCESS EXCLUSIVE` for a `CHECK` and `SHARE ROW EXCLUSIVE` for a `FOREIGN KEY`.
- SC-MIG20 require-lock-timeout: a statement that takes `SHARE` or a stronger lock (one that blocks writes) on
  a table the file did not create, with no `lock_timeout` in effect. `SHARE UPDATE EXCLUSIVE` statements
  (`CREATE INDEX CONCURRENTLY`, `VALIDATE CONSTRAINT`) block no reads or writes while they wait. `SET`, `SET LOCAL`, `set_config`,
  `RESET`, a rollback and `0` (no timeout) are followed per statement through the migration context;
  it reports once per transaction, on the first statement whose finding is not suppressed inline (issue
  #333). `LOCK TABLE ... NOWAIT` never waits and is not reported. A `DO` block whose code names
  `lock_timeout`, and a `set_config(...)` call that can name it (a non-literal name, value or flag, or a
  `FROM` / `WHERE` clause), may have set one, so the rule stays silent until the file sets it again.
  `CREATE TRIGGER` (`SHARE ROW EXCLUSIVE`) and `DROP TRIGGER` (`ACCESS EXCLUSIVE`) are reported too.
  Fires only under `scythe audit`.
- SC-MIG28 drop-index-not-concurrent, SC-MIG29 reindex-not-concurrent, SC-MIG30
  refresh-matview-not-concurrent, SC-MIG31 detach-partition-not-concurrent and SC-MIG32
  table-rewriting-maintenance (`VACUUM FULL`, `CLUSTER`, `ALTER TABLE ... SET TABLESPACE` / `SET LOGGED` /
  `SET UNLOGGED`, `LOCK TABLE` in `ACCESS EXCLUSIVE` mode). A table or materialized view created earlier
  in the file, and an index on one, is exempt (issue #341). `REINDEX`, `VACUUM FULL`, `CLUSTER` and
  `SET TABLESPACE` have no parse tree and are read from the statement text, so they fire only under
  `scythe audit`.
- SC-MIG26 also reports an enum value used through `INSERT ... SELECT` (the literals of the projection,
  of either arm of a `UNION`, of a parenthesised query and of a `SELECT * FROM (VALUES ...)` are mapped to
  the target columns by position; the items after a `*` are not) and through
  `ALTER COLUMN ... SET DEFAULT 'v'` on an enum column (issue #368). The target columns of an
  `INSERT`, the assignments of an `UPDATE` or `ON CONFLICT DO UPDATE` and the column of `SET DEFAULT` are
  columns of the table written to, never of a table the statement only reads. A literal written `E'v'` or
  `$$v$$` is read like `'v'`. A literal in a `UNION` arm is still reported, although PostgreSQL may raise
  an error other than `unsafe use of new value` for such a statement.
- Six more migration-safety rules (issue #342), all PostgreSQL-only:
  - SC-MIG33 ban-truncate (warn): `TRUNCATE` without `CASCADE`, which SC-MIG08 keeps reporting; a table
    created earlier in the file that holds no rows is exempt.
  - SC-MIG34 ban-drop-constraint (warn): `ALTER TABLE ... DROP CONSTRAINT`; a table created earlier in
    the file is exempt.
  - SC-MIG35 prefer-robust-stmts (off by default; enable with `[lint.rules] "SC-MIG35" = "warn"`): `CREATE
    TABLE`/`INDEX`/`EXTENSION`/`SCHEMA`/`SEQUENCE` without `IF NOT EXISTS`, `DROP` (of a table, view, index,
    schema, sequence, type, function, procedure, trigger, policy, rule, extension, domain or operator) without
    `IF EXISTS`, `ADD COLUMN` without `IF NOT EXISTS`, `DROP COLUMN` and `DROP CONSTRAINT` without `IF
    EXISTS`. A statement inside a transaction is not reported, since a failure there undoes the statements
    before it. A `CREATE INDEX CONCURRENTLY` is re-runnable only when an earlier statement of the file runs
    `DROP INDEX [CONCURRENTLY] IF EXISTS` on the same index, in the schema of the table the index is built on
    (a failed build leaves an invalid index that a retry would find and `IF NOT EXISTS` would keep); without
    that drop it is reported, also with `IF NOT EXISTS`, and the advice is to drop the possibly invalid index
    first. An unnamed `CREATE INDEX` is advised to be named (`IF NOT EXISTS` needs an index name). `DROP INDEX
    CONCURRENTLY` is not judged, because the parser has no grammar for it.
  - SC-MIG36 multiple-alter-table (warn): consecutive `ALTER TABLE` statements on the same table that could be
    one statement (fewer lock acquisitions and table passes; most actions take `ACCESS EXCLUSIVE`, but
    `ADD FOREIGN KEY` takes `SHARE ROW EXCLUSIVE`, which merging raises); fires under `scythe audit` only.
    Only actions that add or drop a column or constraint, or alter a column, are counted. A statement
    PostgreSQL could not run merged, because it runs the actions of one statement by pass rather than in the
    order written, starts a new run: `ALTER COLUMN ... TYPE`, `DROP DEFAULT`, `DROP NOT NULL` or `DROP COLUMN`
    of a column an earlier statement added, `DROP CONSTRAINT` after `SET NOT NULL`, a `DROP COLUMN` of a
    column an earlier statement added or altered (or any `DROP COLUMN` after an `ADD CONSTRAINT`), and an
    action that undoes an earlier one on the same target (`DROP NOT NULL` after `SET NOT NULL`, `DROP DEFAULT`
    after `SET DEFAULT`, `DROP CONSTRAINT c` after `ADD CONSTRAINT c`). Table names are resolved through the
    `search_path` when it is known (`accounts` and `public.accounts` match under the default path) and
    compared as written when it is not. A table created earlier in the file that holds no rows is exempt.
  - SC-MIG37 add-exclusion-constraint (error): `ALTER TABLE ... ADD CONSTRAINT ... EXCLUDE`; a table created
    earlier in the file that holds no rows is exempt.
  - SC-MIG38 add-json-column (warn): a `json` column, in `CREATE TABLE` and `ADD COLUMN`, a `json[]` column,
    and `ALTER COLUMN ... TYPE json`, each also written `pg_catalog.json` (quoted or not). The
    `column_type_disallowed` matcher takes the optional `include_array_elements` and `include_type_changes`
    arguments for the last two; the other rules that use it are unchanged.
- A lint fixture can declare `expected.lint.absent_rules`, a list of rule ids that the generated test asserts
  are not reported (until now a fixture could only name violations that must be present).
- Views are linked to the tables, views, functions and types they read, so on PostgreSQL `DROP ... CASCADE`
  removes the views over a dropped object (and the views over those), including views that read it through
  a table function (`FROM f(...)`), a typed literal (`mood 'ok'`) or an array cast (`::mood[]`); a `WITH`
  alias shadows a table only within the query that declares it, and a plain `WITH` alias is not visible to
  itself or to the aliases declared after it. A function never refuses a drop (built-in
  functions and overloads make resolving a bare name unreliable), but `DROP FUNCTION ... CASCADE` removes the
  views that call it once its last overload is gone. A call counts only through a qualified name or the
  replay `search_path`, so a view calling the built-in `lower(...)` survives `DROP FUNCTION app.lower(...)
  CASCADE` (issue #365).
- Views are also linked to the columns they read (named anywhere in the query, or every column a `SELECT *`
  expands to), so on PostgreSQL `ALTER TABLE ... DROP COLUMN` of a column a view reads is a syntax error that
  names the views, and with `CASCADE` it drops those views and the views over them. A column no view reads
  drops as before, and `RENAME COLUMN` and `RENAME TO` keep the links. An unqualified column counts for every
  relation of the query that has a column of that name, so a view may be taken to read a column it only
  shares a name with. `DROP TYPE ... CASCADE` and `DROP DOMAIN ... CASCADE` also drop the table columns of
  that type, and the views that read those columns; without `CASCADE` the columns stay (issue #365).
- A catalog built from an inspected PostgreSQL database links its views to what they read, from the
  definition `pg_get_viewdef` reports, so it refuses and cascades drops as a replayed schema does.
  `RelationDefinition::query` attaches a view's definition; one that does not parse as a single query is kept
  without relation or column dependencies (so a drop of what it reads is neither refused nor cascaded to it)
  rather than failing the catalog build, while a replayed `CREATE VIEW` that does not parse stays an error
  (issue #365).
- A column qualified by an unaliased quoted table (`SELECT "Orders".total FROM "Orders"`, `"Orders".*`) counts
  as read by a view, so `ALTER TABLE "Orders" DROP COLUMN total` is refused or cascaded (issue #365).
- `SET search_path`, `SET LOCAL`, `RESET` and `set_config('search_path', ...)` are applied while schema files
  are replayed (PostgreSQL), so unqualified names created after them land in the right schema and resolve
  through it. Each file starts with no path, and `DEFAULT` or `RESET` return to no path;
  `CatalogBuilder::search_path` does not affect replay. An unqualified `CREATE` goes to the first schema the
  path names, as schemas are commonly created outside the replayed files, unless a replayed `DROP SCHEMA`
  removed it (`public` is the fallback). `"$user"` is skipped. An unqualified `CREATE` under an empty path (as
  set by `pg_dump`) is an error. `SET LOCAL` outside an explicit `BEGIN` lasts to the end of the file, as
  migration runners wrap each file in a transaction (issue #366).
- `DROP SCHEMA [IF EXISTS] ... [CASCADE | RESTRICT]` is applied (PostgreSQL): `CASCADE` removes the tables,
  views, types, domains and functions of the schema and the views elsewhere that read them, and without it a
  schema that holds any is an error (`cannot drop schema app because other objects depend on it`) that
  changes nothing. `DROP SCHEMA public CASCADE; CREATE SCHEMA public;` empties `public`. The schema elements
  of `CREATE SCHEMA app CREATE TABLE ... CREATE VIEW ...` are created in `app`, resolving unqualified names
  with `app` in front of the `search_path` in force, or in front of `public` when none is set (issue #366).
- Temporary tables and views are registered under `pg_temp` whatever the `search_path`, even an empty one, and
  an unqualified name resolves to the `pg_temp` relation first (issue #366).
- `scythe snapshot` writes a live PostgreSQL schema as a deterministic DDL file usable as `schema` input, for
  objects the migrations cannot rebuild: extensions, tables another tool creates at run time. It reads the
  catalog directly (no `pg_dump`) in one read-only `REPEATABLE READ` transaction and writes schemas,
  extensions, enum, domain (with collations and `NOT VALID` constraints), composite and range types, sequences
  (with `OWNED BY` and identity options), tables (defaults, generated and identity columns, collations,
  constraints, partitioning as `PARTITION BY` / `PARTITION OF`), functions and procedures, views, materialized
  views and indexes, optionally with comments. Objects are written in dependency order, so a check or default
  that calls a function, a type built on another type and a function that returns a view's rows all replay; a
  `LANGUAGE sql` function body over a view replays because function bodies are not checked (`SET
  check_function_bodies = false;` is written first), not because of dependency ordering; objects that wait for
  each other are written together as soon as nothing else holds them back, with a warning, and what waits for
  them follows in dependency order; extension members count as available while the extension is written, and
  an extension follows the ones it requires. An index on a partitioned table is written once, on the table,
  and a partition whose parent is not selected is an error. `--schema`, `--exclude-schema`, `--exclude` and
  `[check] ignore_objects` choose the objects. Every foreign key, extension, base type, view, invalid index or
  exclusion constraint that is left out is reported as a warning, a `CHECK` a partition inherits is not
  repeated, and a table, type, function, index or check constraint that needs a type, sequence, function or
  extension that is not selected or is excluded is an error naming both. `--check` ignores line-ending
  differences, shows the first differing line (expected and actual) and exits 2 when the file is stale (issue
  #356).
- `scythe inspect` index-health checks `SC-INS14` (invalid or not-ready index
  left by a failed `CREATE INDEX CONCURRENTLY`), `SC-INS15` (index with no
  recorded scan over a long enough statistics window, with
  `unused_index_min_size_bytes` and `unused_index_min_stats_age_days` under
  `[inspect]`) and `SC-INS16` (index that is a leading prefix of another)
  (issue #349). `SC-INS14` skips an index a build is still creating (a row in
  `pg_stat_progress_create_index`); `SC-INS15` skips the only valid index
  covering a foreign key's referencing columns; `SC-INS16` compares btree
  indexes only, requires the shorter index's `INCLUDE` columns to be held by the
  longer one, and skips partitioned parent indexes. `SC-INS15` skips an index
  that covers a foreign key unless another index it does not itself report
  covers it too, so it never advises dropping the last cover. A role without
  `pg_read_all_stats` cannot see other roles' builds, so `SC-INS14` findings
  from such a role end with a note saying so.
- `scythe inspect` checks the contents of live row-level security policies
  with the predicates `scythe audit` uses: `SC-INS17` (always-true policy on a
  write command), `SC-INS18` (reads `user_metadata`) and `SC-INS19` (uncached
  `auth.*()` / `current_setting()` call). The predicates now live in
  `scythe_lint::audit::policy_expr`, shared by the static `SC-RLS01`..`SC-RLS03`
  rules (issue #350). The policies are read once for all three checks. A literal
  compared with itself is a tautology whatever its casts (`'a'::text =
  'a'::text`), in `SC-RLS02` too. `SC-INS17` reports a policy that no PUBLIC,
  `anon` or `authenticated` role can reach (directly or through inherited
  privileges) at
  warning level instead of error. A policy whose expression cannot be parsed
  yields one warning, not one per check.
- `scythe inspect` runs `plpgsql_check` over PL/pgSQL functions when the extension is installed: `SC-INS20`
  for errors, `SC-INS21` for every other level. They are skipped when the extension is absent, without a
  finding and with a note on standard error; scythe never installs it. Configure with
  `[inspect.plpgsql_check]` (`enabled`, `schemas`, `exclude_functions`, `extra_warnings`,
  `performance_warnings`, `lock_timeout_ms`, `statement_timeout_ms`) (issue #352). The two timeouts (defaults
  5 s and 60 s) bound the call on each function, so a table with a queued `ACCESS EXCLUSIVE` lock request
  cannot hang the inspection; a function that exceeds one is reported as not checked. The extension runs once
  per function for both checks, and a function it fails on is reported as not checked instead of dropping the
  other functions' diagnostics. CI runs these tests against Debian PostgreSQL 16 and 17 with the extension
  installed (`SCYTHE_REQUIRE_PLPGSQL_CHECK=1` makes a missing extension a failure). A function used by several
  triggers is checked once and its findings name the table. The extension is called through the schema it is
  installed in and runs under the inspecting role.
- `scythe inspect` checks `SC-INS22` (materialized view in an API-exposed
  schema), `SC-INS23` (foreign table in an API-exposed schema), `SC-INS24`
  (outdated extension), `SC-INS25` (table bloat estimate, with
  `table_bloat_min_size_bytes` and `table_bloat_min_dead_percent`), `SC-INS26`
  (sensitive columns exposed, with `sensitive_column_patterns`) and `SC-INS27`
  (`reg*` columns that block `pg_upgrade`) (issue #353). `SC-INS22`, `SC-INS23`
  and `SC-INS26` count `SELECT` that `anon` or `authenticated` hold through a
  role they inherit, or as owner (`has_table_privilege`), not only direct grants;
  column-level grants are not considered. `SC-INS26` matches the sensitive
  names as whole `_`-delimited words (`user_email` matches `email`,
  `emailaddress` does not, and camelCase names are not split). A partitioned
  table is reported once, as the parent.
- `scythe inspect` rejects `table_bloat_min_dead_percent` above 100 and
  `unused_index_min_stats_age_days` above 36500 when it reads `scythe.toml`
  (issue #349, issue #353).
- A check skipped because its extension is not installed, or because the server
  is older than the check's `min_pg_version`, prints one note on standard error
  (``SC-INS20, SC-INS21 skipped: the `plpgsql_check` extension is not installed
  in the inspected database``, `SC-INS07 skipped: it needs PostgreSQL 15 or
  later, and the server is PostgreSQL 14`). `scythe lint` prints the same notes
  with a `scythe lint: note:` prefix. A check turned off in `[inspect]` is not
  noted. `DbDriver::skipped_checks` returns them for library users; the JSON and
  SARIF documents are unchanged (issue #352).
- User checks (`[[inspect.check]]` and `extra_rules`) are validated for unknown
  `params`, `analyzer`, `source` and `requires_extension` names when the
  registry loads, not when a database is inspected (issue #350, issue #352).
- `scythe migrate apply | status | baseline | verify` runs the migration files of a `[[sql]]` block
  (its `schema` globs, in their resolved order) against PostgreSQL (issue #360). Applied files are
  recorded in a history table (`scythe_schema_migrations`, `--table` to change it) with a SHA-256
  checksum, the apply time and the execution time; `apply` refuses, and `verify` exits 2, when an
  applied file changed or went missing. Each file runs in one transaction together with its history
  row, except files with a `-- scythe:no-transaction` header or a statement PostgreSQL cannot run in
  a transaction (`CREATE INDEX CONCURRENTLY`, `VACUUM`, ...), which run statement by statement. A
  failing statement rolls the file back and is reported with file, line and statement. A
  session-level advisory lock, keyed by the history table, keeps concurrent runners apart
  (`--lock-timeout`). `baseline [VERSION]` records existing files without running them, and
  `apply --dry-run` prints the plan; neither dry run takes the lock. A non-transactional file that
  leaves an explicit `BEGIN` open is refused instead of being rolled back at disconnect. Other engines are
  rejected with a clear error.
  `scythe migrate [SQLC_CONFIG]` still converts a sqlc project.
  - The history table is resolved once to a schema-qualified name (the current schema when
    `--table` has none), and session settings a file changes (`search_path`, role, ...) are reset
    after each file.
  - Statements are split on semicolons outside strings, comments, dollar-quoted bodies,
    parentheses (`CREATE RULE ... DO ALSO (a; b)`) and `BEGIN ATOMIC ... END` function bodies.
    Statements that cannot run in a transaction are recognized from the statement's words, so
    comments between keywords do not matter, and now include `END`/`ABORT`, `PREPARE TRANSACTION`,
    `REINDEX DATABASE|SYSTEM`, a bare `CLUSTER`, `DISCARD ALL`, subscriptions and
    `ALTER DATABASE ... SET TABLESPACE`.
  - A leading byte-order mark is removed before the header is detected and the file runs.
  - `apply` and `verify` refuse (exit 2) a pending file that sorts before the latest applied one,
    unless `--allow-out-of-order` is given.
  - `status --format json` prints the plan as JSON (`human` is the default).
  - `apply --audit` runs `scythe audit` over the pending files first and refuses (exit 2) on
    error-severity findings; `--dry-run --audit` previews that check.
  - PostgreSQL TLS follows the URL's `sslmode` and `sslrootcert`, as in `scythe inspect`.
- `scythe migrate` also runs `engine = "mysql"` / `"mariadb"` and `"sqlite"` blocks (issue #360). The history
  table has the same columns and checksums on every engine. MySQL takes a `GET_LOCK` named after the history
  table (`--lock-timeout` is its wait) and runs every file statement by statement, since DDL commits
  implicitly there: a failing file keeps the statements that ran before the failure and is not recorded,
  and `apply --dry-run` says so. SQLite takes a `BEGIN EXCLUSIVE` lock for the run (`--lock-timeout` is the
  busy timeout) and runs each file in a savepoint, so a failing file rolls back alone; a
  `-- scythe:no-transaction` file, or one with `VACUUM`, `ATTACH`, `DETACH`, `PRAGMA foreign_keys` or
  `PRAGMA journal_mode`, commits, runs outside the lock and takes it again. MySQL compares history versions
  case-sensitively like the other engines. Files are split with the engine's lexer, and a `CREATE TRIGGER ...
  BEGIN ... END` body stays one statement. `--audit` lints with the engine's dialect.
- Every pass that reads SQL text uses the dialect-aware lexer of `scythe_core::sql_scan`, with no
  hand-written quote or comment scanners left (issue #374). `scythe_core::sql_split::split_sql_statements`
  splits a script into statements (text, byte range, 1-based start line and keywords) under a dialect's
  rules, and reports a string, quoted identifier, block comment or dollar-quoted body that is never closed;
  `scythe migrate run` splits migration files with it. `scythe_core::sql_scan::continues_word` and
  `continues_word_char` are public. `IDENTITY(seed, step)` stripping, leading-comment skipping and the
  `NOT NULL` search of `CREATE DOMAIN` now also skip dollar-quoted bodies, nested block comments and
  `E'...'` strings, and the cluster-scope gate reads dollar-quoted literals of a dynamic statement too.
- `[audit.migration]` in `scythe.toml` tells the migration rules about the server the migrations run
  on (issues #333, #338, #339, #341). An unknown key, a value of the wrong type or a `pg_version`
  outside 9 to 99 is a configuration error that names the key.
  - `pg_version` (default 15) is the PostgreSQL major version. Below 11, SC-MIG25 reports every
    non-`NULL` `ADD COLUMN ... DEFAULT`, because those versions rewrite the table whatever the
    expression, and SC-MIG39 has nothing left to report. Below 12, SC-MIG26 reports a bare
    `ALTER TYPE ... ADD VALUE` inside a transaction block, which PostgreSQL 11 and earlier reject, and
    SC-MIG29 stays silent because `REINDEX CONCURRENTLY` does not exist. Below 14, SC-MIG31 stays silent
    because `DETACH PARTITION ... CONCURRENTLY` does not exist.
  - `lock_timeout_set_externally = true` silences SC-MIG20 for a project whose role, database or
    connection sets `lock_timeout`.
  - `stable_functions = [...]` adds functions to the non-volatile list that SC-MIG25 and SC-MIG39 read,
    by name, whatever the schema and case; a qualified name (`public.tenant_slug`) matches on its
    last segment, and an empty name, one with whitespace and one with an empty dot-separated segment
    (`.name`, `a..b`) is an error naming the key.
- `scythe audit --explain-locks <files>` lists the lock each DDL statement of PostgreSQL files takes,
  what it blocks and whether it rewrites the table, without running any rule (issue #344). It reads each
  file with the `migration_format` of its `[[sql]]` block, as the audit does, and `ADD COLUMN` without a
  default, generated or identity clause reports no rewrite. It prints a report only: `--format` other than
  `human`, `--severity`, `--exit-zero` and `--ignore-suppressions` are rejected. A statement the parser
  rejects is reported on standard error with its file and line, and the exit status is non-zero, because its
  locks are missing from the report. Findings
  of the migration rules in `--format json` and `--format sarif` carry `lock_mode`, `lock_blocks` and
  `table_rewrite` as `properties`, and a rule message can use `{lock}` and `{blocks}` for any statement
  the lock table knows.
- `--explain-locks` follows `[audit.migration] pg_version`: before PostgreSQL 11 an `ADD COLUMN` with a
  non-`NULL` default is reported as rewriting the table, a literal default is `no rewrite` from 11 on, a stored
  generated, identity or `serial` column always rewrites, and before PostgreSQL 12 `ATTACH PARTITION` locks the
  parent `ACCESS EXCLUSIVE`.
- MySQL and MariaDB connections (`scythe inspect`, `schema-diff`, `migrate`) support TLS through rustls: a URL
  with `require_ssl=true` (and `verify_ca` / `verify_identity`) encrypts the connection and fails when the
  server does not offer TLS, instead of being sent in plain text.

### Changed

- Updated `rusqlite` to 0.44.
- The messages of SC-MIG01, SC-MIG02, SC-MIG03, SC-MIG33 and SC-MIG34 name the lock the statement takes
  and what it blocks, and those of SC-MIG09, SC-MIG14, SC-MIG15, SC-MIG24, SC-MIG25, SC-MIG37 and
  SC-MIG39 read it from the lock table instead of repeating `ACCESS EXCLUSIVE`; SC-MIG26's message
  has a `{problem}` placeholder for its two cases.
- The volatile and non-volatile function lists of SC-MIG25 and SC-MIG39 are built into the
  `volatile_default_table_rewrite` matcher, one source for both rules. `functions` and
  `non_volatile_functions` in a rule's `matcher_args` are now optional and replace the built-in list
  when set; a rule that sets `functions` to an empty list or a non-list is still rejected.
- `scythe audit --list-rules` and `--explain` now also cover the parse rules audit
  emits, `SC-PARSE01` and `SC-PARSE04` (category `parse`), so the listing grows by
  those two rules. `SC-PARSE02` is not listed: audit never runs the analyzer.
- New public items: `scythe_core::maintenance` (`MaintenanceKind`,
  `classify_maintenance_statement`), `scythe_core::parser::rewrite_postgres_row_locks`,
  `scythe_core::code_byte_mask`, `scythe_lint::audit_parse_registry`,
  `scythe_lint::SuppressionSet::from_statement_starts`,
  `scythe_lint::SuppressionSet::parse_with_dialect` and
  `scythe_lint::rules::parse::UnanalysedStatement`. No existing public signature
  changed: `SuppressionSet::parse` keeps taking only the SQL text (it reads comments and strings
  by PostgreSQL's rules).
- `schema` globs are read in natural order: runs of digits compare by value, so `2_init.sql` precedes
  `10_add.sql`, on every platform. The replay order of an existing config changes when its file names hold
  numbers of different lengths. The entries of the `schema` list are still processed in list order, each
  expanded and sorted on its own (issue #358).
- Generated parameter names change in two cases. A placeholder that is a direct argument of a
  function compared with a column (`lower($1::text) = email`) is now named after the column
  (`email`) instead of `p1`; a placeholder compared with a literal, or with no column at all
  (`$1::text = 'x'`, `'a' = ANY($1::text[])`, `'a' IN ($1)`, `CASE 'x' WHEN $1 ...`), is named
  `p<N>` instead of `unknown` / `unknowns`. Regenerate and update call sites that use keyword
  arguments or typed parameter names (issue #323).
- A placeholder used in several positions is nullable if any use accepts NULL, regardless of which
  use comes first. `a = $1 OR b IS NOT DISTINCT FROM $1` now yields a nullable parameter in both
  orders.
- A placeholder written to a `NOT NULL` column stays non-nullable even when another use of it
  (`col IS NOT DISTINCT FROM $1`) accepts NULL. This holds for the placeholder itself and for one
  nested in parentheses, casts, operators and ordinary functions (`lower($1)`, `$1 || '@x'`), where
  a NULL input makes the written value NULL. It stops at the functions that can turn a NULL into a
  value, matched on the last part of the name (`pg_catalog.coalesce` too): `COALESCE`, `IFNULL`,
  `NVL`, `NVL2`, `ISNULL`, `CONCAT`, `CONCAT_WS`, `FORMAT`, `GREATEST`, `LEAST`, `IF`, `IIF`,
  `DECODE`, `ARRAY_APPEND`, `ARRAY_PREPEND`, `ARRAY_CAT` and the `JSON[B]_BUILD_OBJECT`,
  `JSON[B]_BUILD_ARRAY`, `JSON_OBJECT` and `JSON_ARRAY` builders; at `CASE`, `AND` / `OR`, the
  second argument of `NULLIF` and subqueries (`SET email = COALESCE($1, email)`). The function list
  is explicit, not exhaustive: any other function is taken to return NULL for a NULL argument.
  Nullability follows PostgreSQL semantics in every dialect; MySQL, SQLite, SQL Server, Oracle and
  Snowflake functions that differ (`CONCAT` returning NULL in MySQL, say) are not modelled.
  A placeholder in the condition of a `CASE` (`CASE WHEN $1::int > 0 THEN $2 ...`) is not the
  written value, so it keeps its own name and type instead of the target column's.
- A placeholder written to a nullable column by `UPDATE ... SET` or `ON CONFLICT DO UPDATE SET`
  (`UPDATE users SET nickname = $1`) is nullable, as it already was in `INSERT`; it was typed
  non-nullable. Regenerate and update call sites that passed a non-optional value.
- A placeholder inside `TRIM(...)`, `SUBSTRING(...)`, `CEIL(...)` and `FLOOR(...)` in a written
  position (`INSERT ... VALUES (..., trim(lower($1)))`, `SET email = trim(lower($1))`) is bound and
  typed from the target column at any nesting depth; it used to be reported as `UNBOUND_PLACEHOLDER`.
- In `INSERT INTO t (a) SELECT $1 ... WHERE b = $1` the target column gives the parameter its name
  and type (`a`), wherever the placeholder is reused. An explicit cast on the projected placeholder
  (`$1::bigint`) wins over the target column's type; a cast on a reuse in the `WHERE` clause
  (`WHERE b = $1::bigint`) does not. Regenerate if you relied on the reuse naming it.
- `?` is a placeholder in every dialect but PostgreSQL, so `LIKE ?||'%'` and `c = ?-1` in MySQL,
  SQLite, Snowflake, Oracle and SQL Server bind one parameter followed by an operator. In
  PostgreSQL, `?|`, `?&`, `?-`, `?-|`, `?||` and `@?` stay operators and `?` is never a placeholder.
  Every code generator for a MySQL, SQLite, SQL Server, Oracle or Snowflake engine rewrites the
  placeholders under that dialect, so the rewrite and the `?` count check always agree. DuckDB and
  Redshift follow the PostgreSQL rules: write their placeholders as `$N`.
- A numbered (`?1`) or named (`:name`, `$name`) placeholder is rejected with `TYPE_MISMATCH` and the
  message `unsupported placeholder "<spelling>": named placeholders are not supported; use $N
  (PostgreSQL) or ? (MySQL/SQLite) instead`.
- A statement that mixes `$N` and bare `?` placeholders, or uses a spelling scythe cannot number
  (`?1`, `:name`) in a clause the analyzer does not walk (`GROUP BY`), is rejected with
  `TYPE_MISMATCH` instead of generating a call with the wrong number of arguments.
- `generate --strict` also runs the duplicate-`@name` rule (`SC-C03`) before writing, and still
  reports the findings collected from earlier blocks when a later block fails analysis (exit 1).
- The code generators check that the bare `?` count they bind equals the analyzer's parameter count
  under the engine's own SQL dialect (a `?` in a MySQL backtick identifier or `#` comment is not a
  placeholder), and no longer skip the check for a query without parameters.
- The `UNRESOLVED_TYPE` hint for an untyped MySQL `?` suggests `CAST(? AS CHAR)`.
- Generated parameter names change for a placeholder compared with a function call, in both operand
  orders. A function with exactly one column argument names the parameter after that column, looking
  through parentheses and casts: `lower(email) = $1`, `$1 = lower(email)`, `(lower(email)) = $1` and
  `lower(email)::text = $1` are all `email`. Only the type-preserving text functions `lower`,
  `upper`, `trim`, `btrim`, `ltrim`, `rtrim`, `unaccent`, `lcase` and `ucase` name the parameter,
  also through nested calls of them (`lower(trim(email))` is `email`); any other function
  (`length(email) = $1`), and one with no column argument or several (`concat(name, email) = $1`),
  names it `p<N>`, and an aggregate against a bound keeps its prefix
  (`count(*) > $1` is `min_count`). Regenerate and update call sites that use keyword arguments.
  A `-- @type $N` declaration is checked against every explicit cast on the placeholder, and
  types a bare projected `SELECT $N`.
- A column a correlated subquery does not have resolves against the enclosing queries, innermost
  first, so `EXISTS (SELECT 1 WHERE b.id = $1)` and a correlated scalar subquery in a projection type
  `$1`. A qualifier that names a source of the subquery, or an unqualified name when a source has
  untyped columns, ends the search. A derived table sees the queries around it and, when `LATERAL`,
  the `FROM` sources before it; `-- @type $N` reaches placeholders inside derived tables.
  `ROW(a, b) < ROW($1, $2)` binds pairwise like the tuple form; `make_interval(days => ($1))` binds.
- An error inside a subquery (an unknown table in `EXISTS (SELECT ... FROM missing)`, say) is
  returned with its own error code instead of being dropped.
- A placeholder inside `COALESCE($1, col)` is nullable: the expression exists to accept NULL. It was
  typed non-null, so callers could not pass the NULL the query is written for.
- A projected `col ~ 'x'`, `!~`, `~*` and `!~*` is `bool` (nullable when an operand is) instead of
  the type of its left operand; `RLIKE` and `SIMILAR TO` project as `bool` instead of failing with an
  unresolved type.
- `scythe check` and `scythe audit` now report a parameter whose type cannot be inferred as an
  `UNRESOLVED_TYPE` analysis failure (`SC-PARSE02`); previously only `generate` rejected it, and
  `check` passed queries that `generate` then failed on.
- `scythe check` reports an unbound placeholder as an `UNBOUND_PLACEHOLDER` analysis failure
  (`SC-PARSE02`) instead of an `SC-S07` finding. `SC-S07` (`unbound-sql-param`) keeps its id as a
  backstop and now reads placeholders from the parsed statement instead of scanning the SQL text.
- `SC-S04` (`unused-params`) reads placeholders from the parsed statement too, so `$N` inside a
  string literal, a dollar-quoted string or a comment no longer counts as a reference.
- `IS [NOT] DISTINCT FROM` projects a non-null `bool`.
- `DROP TABLE`, `DROP VIEW` and `DROP MATERIALIZED VIEW` of a relation that is not in the catalog is now an
  `UNKNOWN_TABLE` error unless `IF EXISTS` is given, as is dropping a view with `DROP TABLE` or a table
  with `DROP VIEW`. Schema files that dropped a name they never created, which used to be ignored, now fail.
  `DROP TYPE`, `DROP DOMAIN` and `DROP FUNCTION` of a missing object are still ignored.
- `typescript-pg`: with `bigint = "number"` or `"bigint"`, the generated file no
  longer registers `setTypeParser` when it is imported. It exports
  `registerScytheTypeParsers(types)` instead, and `bigint = "number"` now
  converts `int8` and `int8[]` values to numbers, matching the emitted type.
- `-- @row` is part of the `queries=` provenance fingerprint only for the
  backends that honour it, so adding it to a query never reports drift on
  output of a backend that ignores it.
- `scythe generate` deletes the files an earlier `output_layout = "per_file"`
  run wrote and this run no longer does (the shared module once nothing is
  shared, the modules of removed query files, the single-layout `queries.ts`).
  Only files carrying the scythe provenance header of the same backend and
  engine are deleted, never in `node_modules` or dot directories, and nothing is
  deleted when the run fails. Two `[[sql]]` blocks that write the same file are an
  error naming both. Per-file module paths are relative to the static prefix of the
  `queries` glob, so adding a query file in a sibling directory does not rename
  existing modules. The provenance header must be complete (version, backend,
  engine, schema) for a file to count as generated, nothing is deleted when
  `--validate-output` fails, and output directories are compared by where they
  resolve on disk, so `gen` and `gen/sub/..` collide.
- `scythe check` reports (SC-PRV08) a generated per-file module that no query
  file maps to any more, such as the one a moved query file leaves behind.
  A per-file module's `queries=` fingerprint also covers the queries assigned to
  it, so two query files that swap their contents report drift on both modules.
  Cleanup compares files by where they resolve on disk, so a module another target
  wrote under a different spelling of its directory is kept.
- `typescript-pg` and `typescript-kysely` export the composite `encode<Name>`
  function, so a per-file query module can import it from `_common.ts`.
- `typescript-pg` with `zod_parse = true` binds a parameter named `z` as `z_`, so
  it cannot shadow the Zod import; turning `zod_parse` off again undoes that
  reservation (a reservation the manifest brought stays). A rejected option update,
  such as `row_type = "interface"` while `zod_parse` is on, changes nothing, and
  `row_type = "interface"` with `zod_parse = false` in one update is accepted.
- `zod_parse` validates a row's scalar, array and nullable columns only: the
  elements of a nested `json_agg(...)` array, a `row_to_json(...)` object and a
  composite column are typed with `z.custom<T>()` and are not checked at runtime.
- `-- @row` rejects names TypeScript cannot declare a type under (`class`,
  `string`, ...), contextual keywords (`async`, `type`, ...) and the global types the
  generated signatures use (`Promise`, `Array`, `Record`, ...) with an error naming the
  query, and names the generated module
  already imports or declares (`PoolClient` with `typescript-pg`). A named row
  that shares its name with a composite type, or whose `row_type = "zod"` schema
  (`<row>Schema`) shares it with a query function, fails generation with an error
  naming both declarations.
- `typescript-pg`: a placeholder that is both compared and used as a row count
  (`WHERE id >= $1 LIMIT $1`) keeps its int8 type instead of becoming `number`;
  a PostgreSQL `E'...'` string with an escaped quote no longer hides a later
  `LIMIT $N` from that detection. `LIMIT CAST($1 AS bigint)` is typed like
  `LIMIT $1::bigint`, and an identifier such as `price$1` is no longer read as a
  placeholder, nor is a non-ASCII identifier such as `é$1`, and a `$` inside an identifier
  (`price$tag$`) never opens a dollar quote.
- `scythe check` rejects two targets that write the same file (such as `_common.ts`)
  with the error `scythe generate` gives, instead of passing on a clean checkout.
- `output_layout = "per_file"` no longer mistakes the contents of a multi-line SQL
  literal, or a non-ASCII enum name such as `État`, for imports and exports when
  it splits modules.
- The analyzer types `FETCH FIRST $N ROWS ONLY` like `LIMIT $N`.
- `FETCH FIRST $N PERCENT ROWS ONLY` binds `$N` as a `float64` parameter named
  `fetch_percent` instead of leaving it out of the generated signature.
- `scythe generate` reads, analyzes and (under `--strict`) lints every `[[sql]]` block before it
  writes anything, with or without `--strict`. Schema loading for all blocks now happens first, and
  an analysis error in a later block writes nothing instead of leaving the earlier blocks' files
  behind. Every target of every block is also resolved, and every destination claimed, before the
  first file is written, so a destination clash or a misconfigured target in a later block writes
  nothing either.
- `-- @nonnull $N` and `-- @nonnull <param>` now apply to parameters as well as output columns,
  overriding the inferred parameter nullability (the opt-out for a placeholder scythe types nullable).
  A `@nonnull` target that matches no output column or parameter is an `INVALID_ANNOTATION` error;
  it was silently ignored.
- `@optional` rewrites a predicate only in a `WHERE`, `ON` or `HAVING` clause (or a `WHEN` inside
  one). A predicate under `NOT`, in a select list, `ORDER BY` or `GROUP BY` is rejected with
  `INVALID_ANNOTATION` instead of being wrapped into a different expression. An `IS DISTINCT FROM`
  or a finished `CASE ... END` earlier in the same `WHERE` does not hide the clause: `WHERE a IS
  DISTINCT FROM c AND b = $1` and `WHERE CASE WHEN x THEN 1 ELSE 0 END = 1 AND b = $1` still wrap
  `b = $1`.
- `@optional` is rejected on MySQL and MariaDB with `INVALID_ANNOTATION` (`@optional is not supported on
  mysql: its rewrite needs numbered $N placeholders, which this engine does not have`), whichever
  placeholder style the query uses: the engine has no numbered placeholders, and reads `$1` as an
  identifier, so the rewrite had nothing to wrap.
- Code generation rejects `@optional`, naming the backend and the engine, on backends that bind one
  value per declared parameter and so cannot pass the repeated placeholder: python-aiomysql,
  python-aiosqlite, python-duckdb, python-pyodbc, the Snowflake backends, typescript/javascript-mysql2,
  ruby-mysql2, ruby-trilogy, elixir-myxql, and on MySQL and MariaDB (plus SQLite for the R2DBC pair)
  rust-sqlx, go-database-sql, php-pdo, java-r2dbc and kotlin-r2dbc. It works on backends with
  numbered placeholders and on those that bind every occurrence. A query on MySQL or MariaDB never
  reaches that check from `scythe generate`, because analysis rejects `@optional` there first; the
  backend error is what a caller of the code generation library sees. Each backend states this through
  `CodegenBackend::binds_each_placeholder_once`.
- `LIMIT NULL` is treated as "no limit" for `@optional` on PostgreSQL, CockroachDB and DuckDB; every
  other engine is not confirmed to do so and still rejects `@optional` on `LIMIT` and `OFFSET`.
- Annotation errors (`@optional`, `@nullable`, `@nonnull`, `@json`, `@nullable_elements`) name the
  query: `query "Name": ...`.
- SQL for MySQL and SQL Server backends is cleaned with the engine's lexer, so MySQL `#` comments are
  stripped and a backslash escapes a quote inside a MySQL literal.
- The generated SQL of every backend that rewrites placeholders (MySQL, SQL Server, Oracle, SQLite,
  DuckDB and Snowflake backends, and the PostgreSQL ones) is rewritten with the same lexer, so a `?`
  inside a MySQL backtick identifier, a SQL Server `[bracketed]` identifier, or a string with a
  backslash-escaped quote (`'it\'s ?'`) is no longer taken for a placeholder, which shifted every later
  parameter. `scythe_codegen`'s dialect-blind `rewrite_pg_placeholders` is replaced by
  `rewrite_placeholders(sql, dialect, formatter)`.
- A backslash also escapes a quote inside a Snowflake string literal and inside a MySQL/MariaDB
  `"..."` string, so neither ends the literal early.
- `-- @optional $N` selects a parameter by position, like `@nullable $N`.
- `-- @json` without `= <Type>` is an `INVALID_ANNOTATION` error, and a `@json` type that is not a
  type name (`Foo Bar`, `Foo<`, `Foo<>`, empty) is rejected, for an output column and for a parameter alike,
  when the annotation is parsed, instead of reaching the generated code. A type name is written as the
  target language spells it and emitted as written: identifiers joined by `.` or `::`, optional generic
  arguments and `[]` array markers (`Payload`, `models.Payload`, `crate::models::Payload`, `Vec<Item>`,
  `Item[]`, `[]Item`); `json_typed<...>` resolves such a name verbatim instead of failing as an unknown type.
- `-- @nonnull` and `-- @optional` on the same parameter is an `INVALID_ANNOTATION` error; `@optional`
  used to win silently.
- `@optional` wraps a cast written with several words or arguments (`double precision`,
  `timestamp(3) with time zone`, `varchar(20)`, `int[]`) as a whole, and types the `IS NULL` guard
  of an array parameter by its element type.
- A hand-written `$1 IS NULL OR ...` guard arm ends at the next `UNION`, `INTERSECT`, `EXCEPT`,
  clause keyword, `WHERE`, `JOIN` or `ON`, so a later `WHERE b = $1` or `JOIN ... ON c = $1` is still
  wrapped.
- A backslash escapes a quote inside a PostgreSQL `E'...'` literal, so the scanner no longer ends
  the literal early.
- A parameter is now inferred nullable, with no annotation, when it is the whole value of
  `SET col = $N` or `ON CONFLICT ... DO UPDATE SET col = $N` for a nullable column, so the column can be
  set to NULL, and when the query tests it with `$N IS NULL` or `$N IS NOT NULL`, including the
  hand-written `($1::text IS NULL OR email = $1::text)` filter (issue #320). This changes the generated
  signature of such queries (`string` becomes `string | null`, `String` becomes `Option<String>`, and so
  on): regenerate your code and update the call sites that pass these parameters.
- `@optional` is validated at analysis time. A parameter with no occurrence in a placement scythe can
  rewrite (`col <op> $N`, `col <op> ANY($N)`, a row value `(a, b) <op> ($N, ...)`, an existing
  `$N IS NULL OR ...` guard, or `LIMIT` / `OFFSET` on PostgreSQL and CockroachDB) is an
  `INVALID_ANNOTATION` error instead of a nullable parameter over unchanged SQL, and so is any single
  occurrence of an `@optional` parameter that none of those covers (`WHERE a > $1 AND b BETWEEN $1 AND
  now()`). This now rejects `@optional` on `BETWEEN`, `IN (...)`, expressions, `SET` assignments, a
  predicate followed by `AT TIME ZONE`, `COLLATE`, `IS`, `BETWEEN`, `IN` or another operator, and `?`
  placeholders, and on `LIMIT` / `OFFSET` for engines where `LIMIT NULL` does not mean "no limit"
  (issue #319). SQL Server `@pN` and Oracle `:N` placeholders are converted to `$N` when the query
  is parsed, so `@optional` applies to them.
- `@optional` now also guards `col = ANY($N::int[])` (and `ALL`, `SOME`), row-value comparisons, and
  `[NOT] LIKE` / `[NOT] ILIKE` regardless of case (including `name ILIKE '%' || $1 || '%'`), and matches
  operands that are qualified, function calls or cast, with or without spaces around `::`
  (`lower(email) = $1`, `created_at :: date = $1`), and quoted as `"a"` everywhere, `` `a` `` and
  `[a]` (issue #319). Only a `$N IS NULL OR ...` disjunction counts as a hand-written guard, and only for
  its own arm: `$N IS NOT NULL` guards nothing, so `($1 IS NULL OR a = $1) AND b = $1` still wraps
  `b = $1`. The rewrite reads SQL through the shared dialect-aware lexer, so string literals,
  dollar-quoted bodies and comments (`#` on MySQL) are never read as predicates.
- `@nullable` or `@json` with a name that is neither an output column nor a parameter is an
  `INVALID_ANNOTATION` error; it was silently ignored.
- `@json` on a parameter that is not `json`/`jsonb` is an `INVALID_ANNOTATION` error.
- `AnalyzedQuery.optional_params` lists the final parameter names, so a duplicated name selected by
  `@optional` (`id` for `a.id = $1 OR b.id = $2`) appears as `id_1`, `id_2`.
- **Breaking (`@optional`)**: placement is checked on the parsed statement against an allowlist of positions
  where a NULL argument can only add rows (issue #369), replacing the earlier text heuristics. Accepted: a
  condition of the `HAVING` of the top-level `SELECT`, of its `WHERE` when it has no `HAVING`, or of the
  `WHERE` of an `UPDATE`, `DELETE` or `INSERT ... SELECT`, combined with `AND`, `OR`, parentheses and an even
  number of `NOT`s (in an `UPDATE`, `DELETE` or `INSERT ... SELECT` a NULL argument skips the filter and
  changes, deletes or copies every row unless another condition limits it); the `ON` of an `INNER JOIN` of a
  `SELECT` without `HAVING` that no later `RIGHT` or `FULL` join follows; and the `WHERE` of a subquery
  reached through `EXISTS`, `IN` or `ANY` only. A scalar function around the placeholder (`lower(tag) =
  lower($1)`) is accepted, and so is `EXISTS (... LIMIT n)` for a positive integer `n`. Every other placement
  is rejected with `INVALID_ANNOTATION` naming it: under an odd number of `NOT`s, `NOT EXISTS`, `NOT IN`,
  `<op> ALL`, a scalar subquery, a derived table, a CTE body, a `UNION`/`INTERSECT`/`EXCEPT` operand, an outer
  join's `ON`, a `CASE`, a predicate inside a function argument, `$1 IS NOT NULL` (only `$1 IS NULL` guards),
  a select list, `ORDER BY`, `GROUP BY`, `SET`, `VALUES`, `RETURNING`, the `WHERE` or `ON` of a `SELECT` that
  has a `HAVING`, or a subquery with grouping, `HAVING`, a function call in its select list (an `EXISTS`
  subquery may call one), `DISTINCT ON` or a `LIMIT` other than that of `EXISTS`. Derived tables, CTEs and set
  operands used to be accepted and rewritten, and an `EXCEPT` right operand or a `LEFT JOIN ... ON t.k = $1
  WHERE t.x IS NULL` anti-join was rewritten into a filter that inverts for NULL: the generated code returned
  wrong rows with no error. To skip a filter in a rejected placement, write the `$1 IS NULL OR ...` guard
  yourself on an accepted condition. An `IS DISTINCT FROM` or a finished `CASE ... END` earlier in the same
  `WHERE` does not hide the clause: `WHERE a IS DISTINCT FROM c AND b = $1` and `WHERE CASE WHEN x THEN 1 ELSE
  0 END = 1 AND b = $1` still wrap `b = $1`.
- A hand-written `$1 IS NULL OR ...` guard arm ends at the next `UNION`, `INTERSECT`, `EXCEPT` or
  clause keyword, so a later `WHERE b = $1` is still wrapped.
- `LintContext` has a new `file` field, so code that builds it with a struct literal must use
  `LintContext::new(...)` (and `with_file`) instead.
- `scythe_lint::FileOptions` is `#[non_exhaustive]`: build it with `FileOptions::default()`,
  `with_migration_transaction` and `for_dialect` instead of a struct literal.
- SC-MIG20, SC-MIG22, SC-MIG23, SC-MIG26, SC-MIG27 and SC-MIG36 need the per-file context and fire only under
  `scythe audit`, not `scythe lint`. SC-MIG24, SC-MIG33, SC-MIG34, SC-MIG37 and SC-MIG39 also fire under
  `scythe lint`, without the file facts; SC-MIG35 judges every statement there.
- A plain `TRUNCATE` is now reported by SC-MIG33; the built-in rule count is 82 (25 lint, 57 audit).
- On PostgreSQL, dropping a table, view, type or domain that a view reads, without `CASCADE`, is now a syntax
  error naming the dependent views and leaves the catalog unchanged; before, the drop went through and the
  view stayed behind (issue #365).
- A `DROP` of several names (`DROP TABLE a, b`, `DROP FUNCTION f(int), g(text)`) checks every name before
  removing any, so a refused or failing one changes nothing. `DROP FUNCTION f` of a name with several
  overloads is an error (`function name "f" is not unique`) instead of removing all of them (issue #365).
- `CREATE OR REPLACE FUNCTION` that changes the return type of the overload it replaces is an error on
  PostgreSQL (`cannot change return type of existing function`), as in PostgreSQL; return types are compared
  by the same type identity as arguments, so `varchar(10)`, `varchar` and `character varying` are one return
  type. Other dialects (`CREATE OR ALTER`, `OR REPLACE`) replace the function whatever it now returns
  (issue #373).
- `Function` is `#[non_exhaustive]` and its fields are private, as it carries identities derived from them:
  read it through `Function::arguments()` and `Function::return_type()` (issue #373).
- `CREATE SCHEMA` elements (`CREATE SCHEMA app CREATE TABLE ...`) are replayed on PostgreSQL only; other
  dialects create the schema and do not replay the statements written inside it, and lex the statement by their
  own rules (issue #366).
- `scythe inspect` runs every check in its own read-only transaction
  (`BEGIN READ ONLY` on PostgreSQL, `START TRANSACTION READ ONLY` on
  MySQL and MariaDB) and makes the session read-only
  (`default_transaction_read_only = on`, `SET SESSION TRANSACTION READ ONLY`), so
  the server refuses a write from any check, built-in or user-defined. Functions
  with effects outside the transaction, such as `pg_terminate_backend()` or
  `GET_LOCK()`, are not blocked. On MySQL and MariaDB a check's SQL runs as a
  prepared statement, which takes one statement, so a check that chains
  `COMMIT` and a write after its query is rejected instead of leaving the
  read-only transaction (issue #352).
- `SC-INS01` counts an index as covering a foreign key only when it is valid, is
  not partial, is a btree or hash index, and the foreign-key columns are its
  first key columns, in any order: an index on `(b, a)` covers `(a, b)`, a
  column held only in `INCLUDE` does not, and neither does an invalid index, a
  partial index or a BRIN, GiST or GIN index. Only btree and hash indexes are
  recognised: a `btree_gist` or `btree_gin` index that supports equality
  lookups does not count. `SC-INS15` applies the same rule
  to the index it might report and to the indexes that could stand in as the
  cover (issue #349).
- `SC-INS10` names the schema the table is in instead of `public`, and reports a
  partitioned table once, as the parent. `SC-INS01` does the same for a
  partitioned table with a foreign key and no index.
- `SC-INS03` compares indexes by their catalog definition (columns, operator
  classes, collations, sort options, expressions, predicate, `INCLUDE` columns
  and storage options) instead of by the text of `CREATE INDEX`, so indexes whose
  names need quoting are compared too.
- `SC-INS12` no longer reports hash-partitioned tables: PostgreSQL does not
  allow a default partition on one.
- `scythe inspect` exits 1 with the error when `[inspect]` in `scythe.toml` does
  not parse (an unknown key, an out-of-range value), instead of printing a
  warning and running with the defaults; `scythe lint` prints the same error as
  a warning on standard error and skips the live inspection, without
  connecting, instead of dropping the error and inspecting with the defaults.
- Every message of the PostgreSQL checks that shows SQL quotes the objects in it
  (`"Order Items"`, `"open write"`, `"uuid-ossp"`), through `qualified_*` /
  `quoted_*` result columns. The remediation text of a check is written for the
  rule, not a finding: `scythe inspect --explain <ID>` prints it with its
  `{placeholders}` unfilled. `SC-INS08` shows the identity
  arguments of the function, which `ALTER FUNCTION` accepts (issue #347).
- `SC-INS07` treats `security_invoker` as on for `true`, `on`, `1`, `yes` and `t`
  in any case, as PostgreSQL's boolean reloption parser does (issue #347).
- `SC-RLS02` and `SC-INS17` treat a literal compared with itself as a tautology
  whatever its casts (`'a'::text = 'a'::text`), and `SC-RLS03` / `SC-INS19`
  find an uncached `auth.*()` or `current_setting()` call inside `ANY` / `ALL`,
  `LIKE` / `ILIKE`, `CASE` and array constructors as well (issue #350).
- `SC-INS17` judges a policy's roles by `pg_has_role(..., 'USAGE')`: a role
  `anon` or `authenticated` is a member of without inheriting its privileges no
  longer makes the policy reachable (issue #350).
- `[inspect]`, `[inspect.plpgsql_check]` and every check definition reject a key
  they do not define, naming it, and an ID in `[inspect.severity_overrides]`
  that matches no check is an error naming it, instead of both being ignored
  (issue #349).
- Library API: `CheckRegistry::apply_severity_overrides` returns a `Result`,
  `DbDriver` gains the provided method `skipped_checks`, and `InspectError` is
  `#[non_exhaustive]`, so a `match` on it needs a wildcard arm.
- `SC-INS15` says the index has not been scanned "since at least" the start of
  statistics, and `SC-INS24` says the installed version differs from the
  default version, instead of implying an order (issue #349, issue #353).

- The `require_lock_timeout` matcher is reserved for the built-in SC-MIG20 rule and rejected in user rules.
- An inspect check that lists a non-PostgreSQL engine and selects a `finding_severity` column is rejected when
  checks load, because only the PostgreSQL driver honours that column.

### Removed

- `PostgresDriver::set_api_schemas`: nothing used it. Pass the schemas through
  `PostgresDriver::set_settings` with an `InspectSettings` whose `api_schemas`
  is set (issue #353).

### Fixed

- `scythe migrate` checksums no longer change with a byte-order mark, CRLF line endings, edits above the up marker
  or a changed marker option: a dbmate, goose or node-pg-migrate file is hashed over its trimmed up section only,
  so an applied file is not reported as changed after a Windows save or a checkout with autocrlf.
- `scythe migrate` refuses a PostgreSQL file with `DISCARD ALL` or `pg_advisory_unlock_all()`, which would release
  the migration lock mid-run and let a second runner apply the same files, and it runs a goose
  `-- +goose NO TRANSACTION` or dbmate `transaction:false` file without a transaction, as `scythe audit` already
  assumed.
- `scythe migrate` on SQLite keeps another runner out while a standalone file (`VACUUM`, `ATTACH`,
  `PRAGMA foreign_keys`) runs, through an advisory lock on `<database>.scythe-lock`; the file no longer runs twice.
- `scythe audit` finds migration section markers only where a `--` comment opens a line outside strings, block
  comments and dollar-quoted bodies, so a `-- migrate:down` inside a function body no longer splits the file, and
  it lexes only the statement of a parsed `CREATE PROCEDURE` instead of the whole file for every rule.
- The conformance executor no longer drops code on a T-SQL `GO /* a */ <statement> /* b */` line, treats
  `GO /* multi-line` as a separator and rejects `GO 5 -- x` as a counted `GO`; a MySQL routine or event body stays
  one statement instead of being rejected.
- `CREATE OR REPLACE TRIGGER` and `CREATE DEFINER = <user> TRIGGER` (quoted, `user@host`, `CURRENT_USER`,
  `CURRENT_USER()`) keep their `BEGIN ... END` body whole in the statement splitter, and so does a MySQL or
  MariaDB `CREATE [DEFINER = ...] PROCEDURE`, `FUNCTION` or `EVENT` body (labels, nested `BEGIN`, `END IF`,
  `END LOOP`, `END WHILE`, `END REPEAT` and `END CASE` included); they were cut at the first inner `;`.
  `CREATE FUNCTION ... RETURN <expr>` without a `BEGIN` still splits normally.
- `-- @optional` treats a typed or prefixed literal (`DATE '...'`, `TIMESTAMP [WITH[OUT] TIME ZONE] '...'`,
  `INTERVAL '...'`, `E'..'`, `N'..'`, `X'..'`, `B'..'`, `U&'..'`) as one operand instead of wrapping the
  type word alone, which emitted `(... = DATE) '2024-01-01'`. A match directly followed by a string literal
  is no longer rewritten, so it is reported as unguarded.
- A `-- @json` type or an `-- @include` chain nested far deeper than the limits (64 generic levels, 16
  include levels) is rejected with the usual error instead of overflowing the stack and aborting scythe.
- Oracle `q'[...]'`, `q'{...}'`, `q'(...)'`, `q'<...>'` and `q'!...!'` literals are lexed as one string, so a
  `;`, `--` or `'` inside one no longer splits a statement, opens a comment or reports an unterminated string.
- A T-SQL schema with `GO` batch-separator lines loads (`generate`, `check`, `lint`): a line holding only `GO`
  (any case, optionally with a trailing comment, not inside a string or block comment) ends the statement
  before it instead of failing to parse.
- The conformance suite's MySQL, SQL Server and Oracle drivers no longer send a truncated statement for a schema
  they cannot split at `;`. SQL Server schemas are split into batches at lines holding only `GO` (not inside a
  block comment or multi-line string; `GO <count>` is an error); a MySQL `DELIMITER` directive, a MySQL
  `CREATE [DEFINER = ...] PROCEDURE`, `FUNCTION` or `EVENT`, a T-SQL `CREATE [OR ALTER] PROCEDURE`, `FUNCTION`
  or `TRIGGER` and an Oracle PL/SQL unit (`CREATE [OR REPLACE] PROCEDURE`, `FUNCTION`, `PACKAGE`, `TRIGGER`,
  `TYPE BODY`, `DECLARE` and `BEGIN` blocks) fail with an error naming the line, since those drivers run plain
  DDL and DML only. The SQL Server driver builds with `--features mssql` again (two `mod tests` blocks clashed).
- `split_sql_statements` keeps a MySQL trigger body whole when it holds `IF ... END IF`, `LOOP`, `WHILE` or
  `REPEAT` blocks, a `CASE` statement or a nested `BEGIN ... END`; `END IF` and the like no longer close the
  trigger early.
- `scythe audit` lock model: `SC-MIG20` no longer asks for a `lock_timeout` before statements that take only
  `SHARE UPDATE EXCLUSIVE` (`CREATE INDEX CONCURRENTLY`, `VALIDATE CONSTRAINT`, the other `CONCURRENTLY` forms),
  which hold up no read or write. `CREATE TABLE ... REFERENCES`, `ADD COLUMN ... REFERENCES` and `CREATE TABLE
  ... PARTITION OF` now lock the referenced table or the parent, `REINDEX TABLE` lists its `SHARE` lock on the
  table, and the `--explain-locks` rewrite column for `ADD COLUMN ... DEFAULT` uses the volatility SC-MIG25
  reports (`now()`, `lower('x')` and literal arithmetic never rewrite; `random()` always does; an unlisted
  function is `depends`). `SC-MIG30` leaves `REFRESH MATERIALIZED VIEW ... WITH NO DATA` alone, a finding's lock
  properties leave out a table the file created, and the `{type}` of `SC-MIG26` is the same name for both of its
  problems.
- The PostgreSQL operators `?`, `?|`, `?&`, `@>`, `<@`, `@?` and `@@` infer `bool` in a projection and
  inside `CASE` branches, not `json`, and their placeholders are typed from the operator: `?` text, `?|` and
  `?&` text array, `@>` and `<@` jsonb (or the array type of the other operand), `@?` and `@@` text, in
  `WHERE` and in a projection (issue #394).
- A `pg_catalog.`-qualified built-in function (`pg_catalog.set_config`, `pg_catalog.current_setting`,
  `pg_catalog.lower`) is typed like the unqualified call.
- A `pg_catalog.`-qualified aggregate (`pg_catalog.count(*)`) is an aggregate in a scalar subquery and
  against a `HAVING` bound (`min_count`), as the unqualified call is.
- `@>` and `<@` bind a placeholder as json only opposite a json operand, and as the array type opposite an
  array; opposite a range, hstore, ltree or geometric operand it is left for a cast or `@type`. A jsonb
  predicate operator binds only a bare, cast or parenthesized placeholder, not one inside a function call
  (`attrs @> jsonb_build_object('id', $1)`, `body @@ to_tsquery('english', $2)`).
- `-- @optional` no longer rewrites `attrs ? key_col = $1` as `attrs ? ($1 IS NULL OR key_col = $1)`: the
  predicate after a `?`, `@` or `#` operator is an operand of it.
- `current_setting(name, false)` is non-nullable: only a `missing_ok` that is not the literal `false` makes it
  nullable.
- `scythe check --database-url` no longer reports SC-VER03 or SC-VER05 for a
  parameter with `-- @nullable_elements` (`array<nullable<int32>>`): the server never reports whether array
  elements may be NULL, so array parameters and result columns are compared by element type only (issue #395).
- SC-PRV10 no longer fires on a fragment library: a query file of `-- @fragment` definitions, blank lines and
  plain comments. A fragment file that also holds unannotated SQL, a commented-out query or a mistyped
  annotation (`--name: Foo`) is still reported (issue #396).
- The schema drift check leaves out scythe's own migration history table (`scythe_schema_migrations`), so
  SC-DRF02 no longer reports it without an `ignore_objects` entry. A history table created with
  `migrate --table <name>`, or adopted with `migrate baseline --from`, is not known to `check`: list it
  under `[check] ignore_objects` (issue #401). `scythe snapshot` leaves the history table out as well.
- A correlated column inside `x = ANY (SELECT ...)` or `x <> ALL (SELECT ...)` resolves against the enclosing
  query, and an unknown column in such a subquery is reported as `UNKNOWN_COLUMN` instead of being dropped
  without an error.
- `@variants` combinations that differ in the enum types or nested structs they need are rejected like a
  column difference, instead of generating code that defines only the first combination's.
- `SC-MIG35` (`prefer-robust-stmts`) no longer flags `CREATE TEMP TABLE` or `CREATE TEMPORARY SEQUENCE` without
  `IF NOT EXISTS`: a temporary object does not outlive its session, so a retry cannot find it.
- A `DO E'...'` escape-string body is recognised as a maintenance statement (`SC-PARSE04` in audit, skipped in
  schema loading), and a maintenance statement behind a nested block comment
  (`/* a /* b */ c */ REINDEX ...`) is skipped in schema loading instead of failing it. In `scythe lint`, an
  inline `-- scythe-audit: ignore[...]` annotation inside a multi-line query no longer suppresses findings;
  it attaches only in front of the query's first line.
- Backtick-quoted identifiers are recognised when schema SQL is scanned before parsing for MySQL and
  SQLite, so `` `t#1` `` in MySQL no longer starts a comment. MySQL `# ...` comments are recognised too,
  so a quote or semicolon inside one no longer opens a string or splits a statement, and a `#` comment
  before a `CREATE SCHEMA` or `CREATE DOMAIN` statement is skipped.
- Placeholders in `count(*) FILTER (WHERE ...)`, `IS [NOT] DISTINCT FROM`, named function arguments
  (`make_interval(days => $1)`), `ORDER BY` expressions and `IS [NOT] TRUE / FALSE / UNKNOWN` were
  silently dropped from the generated signature. They are now bound (issue #310).
- `generate` fails with `UNBOUND_PLACEHOLDER` when any `$N` or `?` placeholder in a query is not
  bound to a generated parameter, instead of writing code that fails at runtime with a bind-count
  mismatch (issue #310).
- A parameter compared with a literal after a cast (`$1::text = 'x'`) is named `p<N>` instead of
  `unknown`, and a placeholder inside a function call (`lower($1::text) = email`) is named after
  the compared column (issue #323).
- A placeholder in a `JOIN ... ON` condition was dropped from the generated signature, or rejected
  with `UNBOUND_PLACEHOLDER`. It is now bound, named and typed like the same predicate in `WHERE`,
  against the relations joined up to that join. This covers inner, outer, `STRAIGHT_JOIN`, nested
  and parenthesised joins in `SELECT`, in `UPDATE ... FROM` and in `DELETE ... USING`, including
  joins inside subqueries and CTEs, and the joins of a MySQL multi-table `UPDATE a JOIN b ON ... SET`
  and `DELETE t1 FROM t1 JOIN t2 ON ...`. Join conditions are only searched for placeholders:
  comparing columns of different types in `ON` (`a.code = b.a_code` over text and int) is not a type
  error, as before. Not covered, and still failing with `UNBOUND_PLACEHOLDER` when they hold a
  placeholder: the `match_condition` of an `ASOF JOIN` and the operand of `CROSS APPLY` and
  `OUTER APPLY`.
- A bare `?` placeholder is numbered by where it is written in the query. It was numbered in the
  order the analyzer visited the query, so a `?` in a derived table (`FROM (SELECT ... ?) s`) was
  numbered before one in the select list or in an `ON` condition written ahead of it, and the
  generated parameters swapped names and types. Code generation now checks that the
  number of `?` it binds equals the number of parameters the analyzer numbered, and a disagreement
  is an `INTERNAL_ERROR` instead of arguments bound to the wrong placeholders.
- A semi or anti join inside a parenthesised join group makes its relation nullable, as it already
  did outside one.
- Qualified references through the alias of an `UPDATE`, `DELETE` or `INSERT ... AS` target
  (`UPDATE users u ... WHERE u.email = $1`, `INSERT INTO users AS u ... ON CONFLICT ... DO UPDATE SET
  name = u.name`), including `RETURNING`, the `FROM` / `USING` relations and the relations joined to an
  `UPDATE` target (MySQL's `UPDATE users u JOIN posts p ...`), resolve (issue #309). `RETURNING c.*` over an
  outer-joined source stays nullable, and on PostgreSQL a whole-row reference (`SET payload = s FROM users s`)
  is accepted unless the name is also a column. Bare `?` placeholders in the join conditions of a MySQL
  `UPDATE` target bind before `SET` and `WHERE`, and a qualified `SET` target (`SET p.title = ?`) takes its
  placeholder's type from the relation it names.
- `pg_dump --schema-only` output parses as a schema: `ALTER SEQUENCE` statements are accepted (PostgreSQL;
  comments between the two words are fine, as they are before the identity options),
  the `ADD GENERATED ... AS IDENTITY (SEQUENCE NAME ...)` form marks the column `NOT NULL` with a default,
  inline identity columns are `NOT NULL`, `ALTER COLUMN ... DROP IDENTITY` is accepted (with `IF EXISTS`
  it keeps the ordinary default of a non-identity column), and `;` inside a `$_$` dollar-quoted body no
  longer splits a statement. A `$` inside an identifier (`a$$tag$`, `c$1`) never opens a dollar quote
  (issue #355).
- Schema files that hold both directions of a migration contribute only the "up" part: everything after a
  dbmate `-- migrate:down` or goose `-- +goose Down` line is ignored (a line of that form inside a block
  comment, string or dollar-quoted body, whose tag may hold non-ASCII letters, is not a directive, and psql
  client lines such as `\! echo don't` never hide one), so the `DROP` statements of a down section no longer
  empty the catalog.
- `ALTER TABLE`, `RENAME TO` and `DROP` in schema files resolve a name the way the dialect does. On
  PostgreSQL an unqualified name resolves through the `search_path` in force when one is set (by a `SET`
  in the file, `RESET` clears it), otherwise to `public` and then to the schema that sorts first, and a name
  qualified with the first schema of the `search_path` (`public` when none is set) also matches a relation
  created without a schema. On every other dialect the name must match as written, for `ALTER TABLE`,
  `RENAME TO` and every `DROP` alike, so `ALTER TABLE users` and `DROP TABLE users` no longer find
  `app.users` there (queries still resolve an unqualified name to it). Renaming a relation onto another
  existing relation of its schema, in either spelling, is an error (a table of another schema with that
  name is not a conflict), while renaming one to its own name in another case (`RENAME TO "Users"`) only
  updates its spelling, and `RENAME TO "a.b"` keeps the dot of the quoted name.
- `CREATE TABLE ... AS` on PostgreSQL and SQLite registers nullable columns, as `SELECT ... INTO` does,
  instead of keeping the source's `NOT NULL` (issue #367). MySQL keeps `NOT NULL`.
- `CREATE TABLE IF NOT EXISTS` leaves an existing table unchanged whether it names it with or without the
  default schema.
- A whole-row reference in an `UPDATE` or `ON CONFLICT ... DO UPDATE` assignment names an aliased relation
  by its alias only, and on PostgreSQL `excluded` is accepted as a whole row (`SET payload = excluded`).
- `a$$tag$` and `c$1` in a query file are read as identifiers by the code generators' scanners too (including
  `java-r2dbc` and `ruby-tiny-tds`): a `$` after an identifier character neither opens a dollar quote nor
  starts a `$N` placeholder.
- A qualified `SET` target names a relation of the statement by its alias or table name, with or without the
  schema (`SET p.title`, `SET posts.title`, `SET db.posts.title`), and a qualifier that names none is an
  `UNKNOWN_COLUMN` error. A quoted column in a `SET` target keeps its case (`SET "createdAt" = $1`), and a
  tuple target (`SET (name, age) = ($1, $2)`) types each placeholder from its own column.
- The relations joined to a MySQL `DELETE` target (`DELETE u FROM users u JOIN posts p ON ...`) are in scope
  for its `WHERE` clause, and bare `?` placeholders in their `ON` conditions bind before it.
- `ruby-tiny-tds` leaves a bracketed identifier (`[a?b]`, `[col $1]`) alone when it names placeholders `@pN`,
  in grouped and ungrouped queries alike.
- `Catalog::column_generated_kind` resolves the relation among the catalog's tables first, so a table with no
  generated columns no longer lends its name to a same-named table of another schema.
- A column reference in the value of an `UPDATE ... SET` assignment or an `ON CONFLICT ... DO UPDATE SET`
  assignment (`SET name = u.nope`, `excluded.nope`) that does not resolve is an `UNKNOWN_COLUMN` error
  instead of being ignored.
- `scythe audit` inline suppressions keep applying to the intended statement after
  an earlier statement in the file failed to parse, after an empty statement
  (`;;`) or after a `DO $$ ... $$` block. They now follow the statements the audit
  itself parsed, in file order, instead of a separate count of `;`. An annotation
  line inside a string or dollar-quoted body is no longer taken for an annotation.
  The audited dialect's quoting decides what is a string or comment there (for
  example a MySQL `'it\'s'` literal, `#` comment or backtick identifier, or a SQL
  Server `[o'brien]` identifier).
  An annotation attaches only to the statement that starts at the first code of
  the next content line (comment-only lines, block comments included, may sit in
  between): one inside a multi-line statement no longer suppresses a later,
  unrelated statement.
- Schema loading splits statements at the `;` that the dialect's lexical rules
  leave outside strings, quoted identifiers and comments: nested block comments
  (PostgreSQL, SQL Server), backslash escapes (MySQL strings, PostgreSQL `E'...'`,
  Snowflake `'...'`), `#` comments (MySQL), `//` comments (Snowflake), backtick
  identifiers (MySQL, SQLite), `[...]` identifiers (SQL Server, SQLite) and
  `$$ ... $$` bodies (PostgreSQL, Snowflake) no longer split or hide a statement.
  In MySQL `--` opens a comment only before whitespace (any Unicode whitespace), so `1--1` is an
  expression and a `--` at the end of the input is code.
- `FOR NO KEY UPDATE` and `FOR KEY SHARE` inside a string, quoted identifier,
  comment or dollar-quoted body are no longer mistaken for row-locking clauses,
  and a column such as `x_for` no longer matches the `FOR` keyword.
- The partial-index predicate of `ON CONFLICT (cols) WHERE ... DO ...` is located
  on the text outside strings, quoted identifiers and dollar-quoted bodies, so a
  quoted `"where"` or `"do"` identifier or a `$` inside a name no longer confuses it.
- With `output_layout = "per_file"`, query files whose modules differ only in case (`Users.sql` and
  `users.sql`, or `_Common.sql` next to the shared `_common.ts`) are rejected as colliding instead of
  overwriting each other on a case-insensitive file system.
- The TypeScript backends read `E'...'` strings the way the shared SQL lexer does, so a backslash-escaped
  quote inside one no longer shifts placeholder rewriting and `LIMIT`/`OFFSET` parameter typing apart.
- `SC-SEC08` no longer reports `CROSS JOIN LATERAL` or `JOIN LATERAL ... ON
  true` when the lateral subquery or table function references a column of a
  preceding `FROM` item, nor a table function without `LATERAL`
  (`FROM t, unnest(t.arr)`, `CROSS JOIN jsonb_array_elements(t.data)`) that
  does. A table alias declared inside the lateral subquery shadows the outer
  one. A `LATERAL` item that does not reference the outer row is still
  reported (issue #313).
- `SC-P01` no longer warns about an `ORDER BY` without `LIMIT` when every row
  source of the query is a CTE or derived table bounded by `LIMIT` /
  `FETCH FIRST` (or an aggregate without `GROUP BY`). `LIMIT NULL` and a bare
  `OFFSET` count as no limit, like `LIMIT ALL` (issue #315).
- `scythe audit` inspects PostgreSQL `CREATE PROCEDURE ... LANGUAGE plpgsql`
  statements. `sqlparser` implements the T-SQL grammar and rejects them, so
  the audit read nothing from a procedure and reported it as an unparseable
  statement (`SC-PARSE01`). The procedure's name, parameters, language,
  security mode and body are now read from its tokens and checked by
  `SC-SEC13` and `SC-SEC14`; a recovered procedure is no longer reported as
  unparseable (issue #346).
- `SC-SEC08` no longer reports a correlated `TABLE(...)` collection unnesting
  (Oracle `FROM dept d, TABLE(d.employees) e`, Snowflake
  `TABLE(FLATTEN(input => t.col))`), and its message for an unconstrained join
  names every shape it reports (no join condition, a constant-true `ON`,
  `CROSS JOIN`, `APPLY`).
- `SC-SEC13` inspects the arguments of `format()` when the template is not a
  single string literal (a variable or a concatenation), treating each as
  consumed by `%s`, and keeps `format` argument positions intact when an
  argument contains an `ARRAY[...]` constructor or a subscript.
- `SC-P01` treats a T-SQL `SELECT TOP n` (without `PERCENT`) as a row limit,
  in a CTE, a derived table or the top-level query.
- `SC-SEC08` knows the alias of every `FROM` item (`UNNEST`, table functions,
  `JSON_TABLE`, pivots) when it decides whether a `LATERAL` item is
  correlated, and a name declared in a nested `EXISTS` subquery no longer
  hides an outer reference (issue #313).
- `SC-SEC08` reports a plain `LEFT JOIN` / `RIGHT JOIN ... ON true`, treats a
  bare identifier argument of a table function or `UNNEST`
  (`FROM posts, unnest(tags)`) as a reference to a preceding `FROM` item,
  reads `JSON_TABLE`, `XMLTABLE` and `OPENJSON` as correlatable, and checks
  every `SELECT` of the statement (CTE bodies, derived tables, subqueries,
  `INSERT ... SELECT`) instead of only the top-level query (issue #313). It
  also scans parenthesised join groups (`FROM (a CROSS JOIN b) JOIN c ON ...`),
  and reports a join with no `ON`/`USING` (`FROM a JOIN b` in MySQL and
  SQLite), a constant-true `ON` (`ON 1 = 1`), and an uncorrelated T-SQL
  `CROSS APPLY` / `OUTER APPLY`. A MySQL `CROSS JOIN b ON ...` is an inner
  join and stays silent.
- `SC-SEC13` keeps a parameter sanitised in place clean in later assignments
  (`tbl := quote_ident(tbl); v := tbl;`), no longer treats a comparison inside
  a parenthesised subquery as making the selected value harmless, and treats
  `numeric(10,2)`, `char(10)` and `timestamp(3) with time zone` as unnamed
  procedure parameter types. A procedure keeps the spelling of its name in the
  finding message (issue #346).
- Documentation rule counts, the `README` audit rule count and the lint
  rules reference now agree: 13 schema drift rules, 11 provenance rules, and
  a Parse section for `SC-PARSE03`.
- DuckDB queries are parsed with the PostgreSQL dialect, so only `$N` is a placeholder there: a bare
  `?` is neither typed nor bound and reaches the generated SQL unchanged. This is now documented on the
  DuckDB page.
- `java-r2dbc` and `kotlin-r2dbc` on MySQL, MariaDB and SQLite bind once per placeholder occurrence in
  the statement text, as the JDBC backends do: `$2 ... $1` no longer swaps the two values and a
  repeated `$1` is bound at each of its `?` slots.
- `csharp-microsoft-sqlite` no longer appends a number to a `?` inside a quoted identifier or string
  (`"what?"` was rewritten to `"what?1"`).
- The error for `@optional` on a backend that binds each parameter once points at the annotations
  guide instead of naming backends.
- On MySQL, SQLite, MSSQL, Oracle and Snowflake, `?` followed by `-`, `|`, `||` or `&` (`a = ?-1`,
  `name = ?||'x'`) is a placeholder and is rewritten; only PostgreSQL reads those as JSONB and
  geometric operators.
- A `/* ... */` comment nests only on PostgreSQL and MSSQL. On MySQL, SQLite, Oracle and Snowflake it
  ends at the first `*/`, so SQL after `/* a /* b */` is no longer swallowed by the comment.
- `@optional` on a predicate whose placeholder carries a cast (`created_at > $1::timestamptz`) left the
  cast outside the guarded predicate, producing `(...)::timestamptz` and invalid SQL. The cast now
  stays inside the predicate and is reused by the `IS NULL` test (issue #312).
- `@optional` on a query that already guards a predicate with `$N IS NULL OR ...` no longer wraps that
  predicate a second time; the SQL is emitted as written (issue #312).
- `@optional` on a name shared by several parameters (`id` for `a.id = $1 OR b.id = $2`, renamed
  `id_1` / `id_2`) rewrote none of them; a bare name now selects every one, and the renamed name
  selects one.
- `java-jdbc` and `java-r2dbc` declared array parameters with a primitive element (`List<int>`,
  `List<@Nullable int>`), which is not valid Java; elements are now boxed (`List<Integer>`), which
  also accepts a `null` element.
- A `@type` or other known custom annotation (`@type`, `@nullable_elements`) is no longer reported by
  lint rule `SC-PARSE03` as a misspelling of itself.
- A `$N` written as a placeholder on MySQL or MariaDB is an error instead of a silent wrong answer
  (issue #375): their lexer reads `$1` as an identifier, so the query used to analyze with no
  parameter and generate a function without the argument. The error names the query and the
  position and says to use `?`. A backtick-quoted `` `$1` `` is still an identifier.
- A placeholder inside the subquery of `x = ANY (SELECT ...)` or `x <> ALL (SELECT ...)` is bound
  like one under `IN (SELECT ...)`; it used to fail with `UNBOUND_PLACEHOLDER` (issue #369).
- An untyped quoted literal compared with a column (`id = '1'`, `created_at > '2024-01-01'`,
  `flag = 'true'`) takes the column's type, as in PostgreSQL, instead of failing with
  `TYPE_MISMATCH: operator does not exist: bigint = text`. The same holds for the value of an `INSERT`
  or `UPDATE` assignment, an `IN` list, a `BETWEEN` bound and a `COALESCE` argument next to a typed one.
  A literal PostgreSQL cannot read as the column's type is `invalid input syntax for type bigint: "abc"`
  (or `value "40000" is out of range for type smallint`). Validated by the column's SQL type: integers
  (PostgreSQL 16+ syntax: sign, `0x`/`0o`/`0b` prefixes, `_` between digits, range), `real` and `double
  precision` (including range), `numeric`, `boolean`, `uuid` (braces, no hyphens, uppercase) and enum
  labels. Other types, such as `money`, accept any literal. A literal is validated only against a
  type that is certain, the declared type of a catalog column (also through a CTE or derived table that
  selects it unchanged) or the target of an explicit cast: a computed operand (`price_money * 2`,
  `max(price_money)`, `COALESCE(price_money, 0)`) accepts any literal. `numeric` accepts `_` between
  digits of the integer part, fraction and exponent and only an unsigned `NaN`; a domain built on
  itself has no validator. A typed text operand (`id = label`, `id = '1'::text`) is still an error.
  A `COALESCE` whose typed arguments differ in declared type (`COALESCE(small_col, big_col, '99999')`)
  resolves to a wider type, so its literals are not validated.
  MySQL, SQLite, DuckDB, Redshift, CockroachDB and the other engines accept any literal; only
  PostgreSQL rejects one when the query is prepared (issue #348).
- SC-MIG03 no longer reports `CREATE INDEX` on a table created earlier in the same file (issue #314):
  a table created in the file holds no rows and no deployed code uses it yet, so the index build
  blocks nothing. An index on a table created in an earlier file, in another schema or in a rolled-back
  span is still reported.
- `scythe audit` and schema loading accept the PostgreSQL maintenance statements
  `REINDEX`, `CLUSTER`, `DO`, `CREATE PUBLICATION`, `DROP INDEX CONCURRENTLY`
  (the form SC-MIG28 recommends, which the parser does not read) and `VACUUM`
  with an option list the parser cannot read. Audit no longer reports `SC-PARSE01` for them or
  exits 1, and they add nothing to the catalog (issue #343). They have no parse
  tree, so the migration rules that read statement text (SC-MIG20, SC-MIG22,
  SC-MIG28 to SC-MIG32) look at `REINDEX`, `CLUSTER`, `DROP INDEX CONCURRENTLY`
  and `VACUUM FULL` and no other rule does; audit reports each one as an `SC-PARSE04` warning that carries
  the SQL parser's error message, and an inline annotation suppresses a finding
  of those rules on it. `SC-PARSE04` is configurable through `[lint.rules]` and
  `[lint.categories]`, can be suppressed inline, and is listed by
  `scythe audit --list-rules`. Anything such a statement does, such as DDL inside a
  `DO` body, is not seen by the catalog or audited: a pipeline that must not let
  that through sets `SC-PARSE04` to `error`, which makes audit exit 2. A `DO`
  counts only when a dollar-quoted or `'` string follows it, directly or after
  `LANGUAGE <name>`; `DO garbage` is still an `SC-PARSE01` parse failure.
  `DROP INDEX CONCURRENTLY` also removes the indexes it names from those the file
  created, so a later `REINDEX` of one is no longer exempt.
- `scythe audit` exempts the indexes PostgreSQL creates for `PRIMARY KEY`,
  `UNIQUE` and `EXCLUDE` constraints of a table created earlier in the file
  (`CREATE TABLE` and `ALTER TABLE ... ADD CONSTRAINT`), like an explicit
  `CREATE INDEX`: `REINDEX INDEX t_pkey` right after `CREATE TABLE t (id INT
  PRIMARY KEY)` no longer fires SC-MIG29 or SC-MIG20. Unnamed constraints get
  PostgreSQL's default name (`t_pkey`, `t_a_b_key`, `t_a_excl`), shortened to 63
  characters; the numeric suffix for a taken name is not modelled.
- `CREATE OR REPLACE FUNCTION` compares return types as PostgreSQL does (`ProcedureCreate`): the type and
  whether it is a set, and the names of the columns only for a row of two or more columns. A function with one
  `OUT` argument returns that argument's type, and `RETURNS TABLE (x int)` is `SETOF int`, so `(a int)
  RETURNS int` can be replaced by `(a int, OUT b int)` and `RETURNS TABLE (id int)` by `RETURNS TABLE (ident
  int)`; `RETURNS TABLE (o varchar)` is a set and `(OUT o varchar)` is not, so neither replaces the other, and
  nor does a `RETURNS TABLE (a int, b int)` replace `(OUT a int, OUT b int)`. A `CREATE FUNCTION` with neither
  a `RETURNS` clause nor output arguments is an error (`function result type must be specified`) instead of
  being skipped (issue #373).
- Dialects without function overloading (MSSQL) keep one function per name: a second `CREATE FUNCTION` of the
  name is an error (`function "f" already exists`) even with other argument types, and `CREATE OR ALTER`
  replaces the function (issue #373).
- `ALTER TABLE ... RENAME TO` and `ALTER VIEW ... RENAME TO` rename the relation's row type in the functions
  declared over it, as `ALTER TYPE ... RENAME TO` does for a type, and `ALTER TYPE ... RENAME TO` resolves its
  name once across enums, composite types and domains instead of renaming an enum and a composite of two
  schemas together (issues #365, #373).
- On PostgreSQL, `DROP TYPE`, `DROP DOMAIN`, `DROP TABLE`, `DROP VIEW` and `DROP SCHEMA` with `CASCADE` remove
  the functions declared over what they drop (an argument, result or `OUT` column of the type, or of the row
  type of a table or view), then the views that call a function with no overload left. Without `CASCADE` the
  functions stay (issue #365).
- `DROP FUNCTION name` without an argument list counts the overloads of every schema the name is visible
  through (the replay `search_path`, else `public`): two overloads of different signatures in different schemas
  are `function name "name" is not unique`, and one with the same signature in a later schema is hidden by the
  earlier one (issue #373).
- A `GRANT ... WITH GRANT OPTION` written inside `CREATE SCHEMA` stays one element; its `GRANT OPTION` no
  longer starts another (issue #366).
- Function overloads are identified by PostgreSQL type identity: argument typmods and type aliases no longer
  matter, so `CREATE OR REPLACE FUNCTION f(v varchar(10))` and `DROP FUNCTION f(varchar)` find the same overload
  instead of leaving a stale one behind, while `varchar` and `text`, and a domain and its base type, stay
  separate overloads (issue #373). An argument that is an enum, composite type or domain is identified by the
  key the `search_path` resolves its name to, so `f(mood)` and `f(app.mood)` are one overload; output
  arguments are not part of the identity, `INOUT` and `VARIADIC` ones are, `float` is `double precision`,
  `float(p)` is `real` up to 24 bits and `double precision` above, and `"char"` stays apart from `char`. A type
  the catalog does not define is identified by its last name part (`citext` is `public.citext`), a table row
  type by the key it resolves to, and `ALTER TYPE ... RENAME TO` renames the type in the functions declared
  over it.
- `CREATE OR REPLACE FUNCTION` on PostgreSQL also refuses to rename an input argument that had a name
  (`cannot change name of input parameter "a"`) and to remove parameter defaults (`cannot remove parameter
  defaults from existing function`), as PostgreSQL does; naming an unnamed argument is still accepted.
- `DROP ... CASCADE` follows the chain to its end: a view removed because it calls a dropped function (or
  reads a dropped type) takes the functions declared over that view's row type with it.
- A `BEGIN ATOMIC ... END` function body stays in its statement while a schema file is replayed, so its `END`
  is never read as a `COMMIT` (issue #366).
- `DROP TABLE`, `DROP VIEW`, `DROP MATERIALIZED VIEW`, `DROP TYPE`, `DROP DOMAIN` and `DROP FUNCTION` in
  schema files now remove the object from the catalog instead of being ignored, in statement order, so `CREATE
  DOMAIN d ...; DROP DOMAIN d; CREATE DOMAIN d ...` keeps the last definition (issue #308). `DROP TYPE`
  removes one type across enums, composites and domains, and `DROP FUNCTION name(types)` finds the overload
  with that signature in any schema. `SELECT ... INTO` (including over a set operation, parenthesised or not)
  now registers the table it creates, with nullable columns. `ALTER VIEW ... RENAME TO` is applied, a renamed
  table keeps its schema, and `CREATE VIEW IF NOT EXISTS` leaves an existing relation unchanged.
- `scythe check` and `scythe snapshot` no longer print any part of a database connection string when they
  fail to connect: the error names only the host, port, database and user (issue #356).
- Schema replay reads `CREATE TABLE ... PARTITION OF` partitions with their parent's columns, accepts
  `GENERATED ALWAYS AS (...) VIRTUAL` (PostgreSQL 18) as a generated column, and ignores `ALTER DOMAIN ... ADD
  [CONSTRAINT name] CHECK (...)` and the other constraint commands (an `ADD [CONSTRAINT name] NOT NULL` is
  still rejected) instead of failing on it, and reads `virtual` after a parenthesis as a generated-column
  keyword only in `CREATE TABLE` and `ALTER TABLE` (issue #356).
- `scythe inspect` no longer reports objects an extension owns (a
  `pg_depend` dependency of type `e`): the views `CREATE EXTENSION
  pg_stat_statements` creates, extension tables, functions and sequences were
  reported by `SC-INS07` and by the other checks that read user-owned objects
  (issue #347).
- `scythe inspect` no longer reports an index a partition inherited from a
  partitioned parent's index in `SC-INS03`, `SC-INS14`, `SC-INS15` and
  `SC-INS16`: PostgreSQL refuses to drop it on its own, so the advice could not
  be followed.
- A user check that lists an engine other than `postgres` and sets `params`,
  `source`, `analyzer` or `requires_extension` is rejected when the registry
  loads; those keys are read by the PostgreSQL driver only and were ignored
  without a word.
- A check that could not run, or a row source that failed to load, reports the
  server's message once in its `could not be executed` or `could not be loaded`
  warning; it was repeated.

- Oracle `:N` and MSSQL `@pN` placeholder conversion uses the shared SQL lexer: an apostrophe in a comment no
  longer stops the conversion, and placeholder-like text in comments or quoted identifiers is left alone.
- Oracle `RETURNING ... INTO` stripping and MSSQL `OUTPUT` conversion match whole keywords outside strings and
  comments, so a column such as `printout` is no longer truncated and non-ASCII text in a comment no longer
  corrupts the query or panics.
- PostgreSQL `ON CONFLICT (cols) WHERE ...` is recognised when its keywords are separated by newlines, tabs,
  several spaces or comments.
- `@variants` options may be numbers (`-- @variants n = 10 | 100` for `LIMIT {{n}}`).
- On MySQL and MariaDB, a placeholder passed to `CONCAT`, `GREATEST`, `LEAST` or `FORMAT` and written to a
  `NOT NULL` column is no longer generated as nullable. `CONCAT_WS` with a NULL separator is strict everywhere.
- A placeholder in a `CASE` result or `ELSE` arm written to a `NOT NULL` column is required unless the same
  `CASE` tests it with `IS [NOT] NULL` or `IS [NOT] DISTINCT FROM`.
- `@variants` queries whose combinations name a parameter differently get the neutral name `p<N>`, and a source
  table that differs between combinations is no longer taken from the first one.
- `CREATE TEMP TABLE` and temporary views no longer outlive the schema file that creates them, so they cannot
  shadow a table of the same name in later files.
- `DROP MATERIALIZED VIEW` works on a catalog built from inspected metadata, and `relation_kind` reports the
  kind of relations parsed from DDL.
- An `ALTER TABLE` that combines other actions with `SET TABLESPACE` applies the other actions instead of being
  skipped whole.
- ruby-tiny-tds renders a nil numeric or boolean parameter as SQL `NULL` (it produced invalid SQL or wrote 0),
  coerces numeric parameters with `Integer()`/`Float()`/`BigDecimal` before splicing them into the SQL, and no
  longer rewrites `@p1`-like text inside string literals or bracketed identifiers.
- Ruby backends escape `#$var`, `#@ivar` and `#@@cvar` in embedded SQL as well as `#{`.
- Stripping a block comment from embedded SQL no longer fuses neighbouring tokens, and optimizer hints
  (`/*+ ... */`, MySQL `/*! ... */`) are kept.
- A `$N` placeholder with no analyzed parameter, or too large to be a position, fails generation with an error
  naming the query instead of panicking or binding position 0.
- The audit's empty-table exemptions (SC-MIG20, SC-MIG33, SC-MIG36 and related) no longer apply after a `CALL`,
  `EXECUTE` or `DO` block that may have filled the table.
- User audit rules with a duplicate id are rejected instead of registering and reporting every match twice.
- `scythe migrate` honours `migration_format` and natural file order: dbmate, goose and node-pg-migrate files
  run only their up section, and `*.down.sql` files of an updown layout are not applied.
- `scythe audit <file>` (and `scythe migrate apply --audit`) honour `migration_format` the same way, and fail
  on an invalid `[[audit.rule]]` entry, `extra_rules` entry or `[lint]` table instead of running without it.
- The `scythe lint` inspect connection warning no longer prints a password from a URL query string.
- `scythe inspect` no longer reports a version-skip note for a check disabled with `enabled = false`, and a
  failed run no longer leaves the previous run's skip notes behind.
- `scythe generate` and `scythe check` refuse an `output` that resolves outside the project through a symlink
  (a symlinked output directory, a symlinked subdirectory of a `per_file` output or a symlinked module file),
  not only through `..` or an absolute path, unless `--allow-output-escape` is set; stale-module deletion
  therefore never reaches files outside the project.
- `scythe fmt` rewrites files matched by the config's globs only when they lie inside the project once
  symlinks are resolved; a glob match outside it is an error naming the file and nothing is written.
- `scythe inspect` on MySQL and MariaDB binds the schema names of the `information_schema` query as
  parameters. A schema name with a backslash or quote in the committed DDL no longer alters the query.
- `scythe inspect` no longer prints a database URL or key/value connection string in its engine error: it
  names the engine only from a `scheme://` prefix, reads a libpq `key=value` string as PostgreSQL and says the
  engine cannot be determined for anything else. A string counts as libpq's only when it parses with libpq's
  grammar, names only libpq keywords and has no unescaped `;` in an unquoted value, so another driver's string
  (`server=db;database=shop`, `Host=db Database=shop`) asks for `--dialect` instead of failing inside the
  PostgreSQL driver; `key = value` with spaces around `=` is read too. The engine now follows the URL from `$DATABASE_URL`,
  `$SCYTHE_DATABASE_URL` and `[inspect].database_url` too, so `DATABASE_URL=mysql://...` selects MySQL.
- PostgreSQL connections fail with an error naming `$PGSSLCERT`, `$PGSSLKEY`, `$PGSSLCRL` or `$PGSSLCRLDIR` when
  one is set (unless `sslmode=disable`) instead of ignoring it, and `$PGREQUIRESSL=1` means `sslmode=require`
  when neither the string nor `$PGSSLMODE` sets a mode.
- A `sslrootcert` bundle that holds a certificate rustls cannot use loads the others, as libpq does; the
  connection fails only when none is usable.

### Breaking

- Library users: `scythe_lint::Finding` has a new public field `properties` and `StatementLock` a new public
  field `rewrite`, so code that builds either with a struct literal must set them, and
  `scythe_lint::locks_of` takes the `MigrationSettings` the locks are computed for.
- `@optional` rejects a parameter in an `OR` arm without a hand-written `$N IS NULL` guard: a NULL argument made
  the whole disjunction true and returned every row instead of skipping the arm.
- The schema fingerprint tag is now `sch3`. It tells a view from a base table with the same columns in catalogs
  parsed from DDL, and records implicit columns where they differ from a base table's (SQLite `WITHOUT ROWID`,
  materialized views), so replacing a table with a view is reported as drift. Regenerate once after upgrading;
  until then `scythe check` reports the provenance of earlier generated files as stale.
- `typescript-pg`: `LIMIT $N` and `OFFSET $N` (and `FETCH FIRST $N ROWS`)
  parameters are typed `number` under every `bigint` setting. Under the default
  `bigint = "string"` they were `string`, so callers passing a numeric string
  must now pass a number; under `bigint = "bigint"` they were `bigint` and are
  now `number`.
- Every backend: the `LIMIT`, `OFFSET` and `FETCH` placeholders of an
  `INSERT ... SELECT` source now yield `limit_val` / `offset_val` parameters (they
  were left out, so the statement was sent with an unbound `$N`); the generated
  function gains an argument and the query's `queries=` fingerprint changes.
- Every backend: `FETCH FIRST $N ROWS ONLY` now yields the `limit_val`
  parameter (it was not extracted before), so the generated function gains an
  argument and the query's `queries=` provenance fingerprint changes. Run
  `scythe generate` after upgrading, or `scythe check` reports drift for
  queries that use it.
- `typescript-pg`: with `bigint = "number"` or `"bigint"`, importing the
  generated file no longer installs the `int8` parsers; call
  `registerScytheTypeParsers` once at start-up, before the first query.
  Without it `int8` columns arrive as strings under a `number` or `bigint`
  type. With `output_layout = "per_file"` the function lives in the shared
  `_common` module and is imported from there.

  ```typescript
  import { types } from "pg";
  import { registerScytheTypeParsers } from "./generated/queries.js";

  registerScytheTypeParsers(types);
  ```

- Library users: `scythe_codegen::GeneratedCode` has a new public field
  `support_defs`, and `scythe_core::analyzer::AnalyzedQuery` a new public field
  `row_name`. Code that builds either with a struct literal must set them.

## [0.21.1] - 2026-12-02

### Fixed

- npm publishes the Windows x64 binary as `scythe-cli-windows-x64`. npm's
  spam filter rejects the previous `scythe-cli-win32-x64` name, so the
  umbrella package now installs the Windows binary from the registry instead
  of falling back to a GitHub download.
- The npm download fallback extracts archives through tar 8's API after the
  dependency bump to tar 8.

## [0.21.0] - 2026-12-01

### Added

- `typescript-pg` accepts `bigint = "string" | "number" | "bigint"` for
  `int8` values. The default, `string`, matches node-postgres, which returns
  `int8` (`COUNT(*)`, `SUM(int)`, `row_number()`, `BIGINT` columns) as a
  string; `number` accepts the precision loss, and `bigint` emits a
  `types.setTypeParser` helper for OIDs 20 and 1016 (issue #293).
- `typescript-pg` accepts `batch_transaction = "savepoint" | "begin" | "none"`
  for `:batch`. The default, `savepoint`, joins the caller's transaction
  instead of committing it (issue #297).
- The `-- @type <column> = <neutral_type>` annotation overrides an output
  column's inferred type, including a column the analyzer could not type on
  its own (issue #300).
- PostgreSQL full-text search, jsonpath and set/array builtins are known
  functions: `to_tsvector`, `to_tsquery`, `plainto_tsquery`,
  `websearch_to_tsquery`, `setweight`, `ts_rank`, `ts_rank_cd`,
  `jsonb_path_query`, `jsonb_path_query_first`, `jsonb_path_exists`,
  `jsonb_array_elements_text`, `string_to_array`, and `generate_series` in a
  select list (issue #300).
- npm ships five platform packages (`scythe-cli-<platform>`) and PyPI ships a
  platform wheel per release target, each containing the full release archive
  (binary, parser helpers, manifest and notices). Installation needs no
  GitHub download and no proxy; the registry's integrity hashes cover the
  binaries. A download fallback remains for hosts no platform covers (musl
  Linux, Windows arm64). `scythe audit --cluster-scope` now finds its parser
  helpers when installed from npm or PyPI.
- A hand-maintained `typescript-pg-regressions` integration harness exercises
  the runtime behaviour of the fixes below against a real database.

### Changed

- Minimum supported versions raised: Node.js 22, PHP 8.3, Elixir 1.17, Go
  1.27, Java 25. Python 3.11 is now the minimum supported version; Python 3.10
  reached end of life.
- `typescript-pg` emits types that match node-postgres at runtime: `int64` is
  `string` (see `bigint`), `date` is `Date`, and `JSON`/`JSONB` is `unknown`
  (it can be an object, array, or scalar; `@json` still gives a typed object)
  (issues #293, #294, #301).
- Generated `typescript-pg` functions take `Pick<PoolClient, "query">` instead
  of `PoolClient`, so a `Pool`, `Client`, or pooled client all work (issue
  #303).
- A quoted SQL identifier keeps its literal casing in generated field names;
  `SELECT "createdAt"` is keyed `createdAt`, not `created_at` (issue #296).
- Development tasks run with mise instead of go-task. `mise.toml` and
  `mise.lock` pin every tool at the xberg-io/toolchains baseline, with Rust
  still pinned by `rust-toolchain.toml`. Integration tasks live in
  `integration_tests/mise.toml` and run from that directory.
- CI installs its tools with `setup-mise`, runs its macOS jobs on `macos-26`
  and `macos-26-intel`, and pins every action to a tag.
- Governance and plugin bundles are regenerated with ai-rulez, which is no
  longer pinned anywhere: tasks, the MCP server and the hook source follow its
  latest release.
- `generate:scaffolding` no longer rewrites an existing dependency manifest
  (`go.mod`, `package.json`, `pom.xml`, `pyproject.toml`, ...). Those are owned
  by their package manager, which also owns the committed lockfile;
  `--force-deps` restores the template-driven behaviour.

### Fixed

- `<> ALL($1::text[])` registers its parameter, like `ANY` (issue #295).
- Columns of `unnest(...)` in `FROM` resolve from the array element type,
  including the multi-array, `WITH ORDINALITY`, aliased-column and bare-alias
  forms (issue #299).
- `@optional` rewrites type their placeholder for PostgreSQL
  (`($1::text IS NULL OR …)`), instead of failing with "could not determine
  data type of parameter" (issue #298).
- A JSON parameter is JSON-encoded before binding, so a JS array round-trips
  through `jsonb` instead of being sent as a PostgreSQL array literal (issue
  #301).
- The `:one`/`:opt` contract is documented correctly across the TypeScript,
  Python, C#, Java and Kotlin pages: `:one` throws (or raises) on a missing
  row, and `:opt` is the nullable variant (issue #302).
- The Snowflake row adapter no longer calls `str()` on an already-`str` key,
  which a newer pyrefly flagged.
- The published crate manifests no longer repeat `license-file` alongside
  `license` or `homepage` alongside `documentation`, which Cargo 1.100 warns
  on.

### Upgrade notes

- `typescript-pg` `int64` is now `string`. Set `bigint = "number"` to keep the
  old type, or `bigint = "bigint"` to install a `setTypeParser` helper.
- `typescript-pg` `date` is now `Date`; `JSON`/`JSONB` is `unknown`. Use
  `@json` for a typed object.
- `:batch` now uses a savepoint by default and expects the caller's
  transaction. Set `batch_transaction = "begin"` for the old standalone
  behaviour, or `"none"` to leave transaction control to the caller.
- A quoted column's field name keeps its literal casing, so a schema that
  relied on the previous snake_case rename must alias the column in SQL or set
  `field_case = "camelCase"`.

## [0.20.2] - 2026-10-31

### Changed

- `duckdb` and `libduckdb-sys` move from the exact `=1.10506.1` pin to the
  `1.20000` caret range. The pin existed only because DuckDB 1.2's static
  extension autoregister archive broke the zig cross-linker the pre-0.20.1
  single-job pipeline used; every archive is built natively on its own runner
  now, so the workaround is obsolete (issue #278).
- `release/duckdb-binary-sizes.json` is re-baselined for the DuckDB 1.2
  binaries from native canary builds on the hosts this change could build on.
  Entries that could not be observed here are marked `"measured": false` and
  keep their previous figure until CI's `task release:canary` records them.
- The `python-snowflake` backend reads result rows by projected column name
  through `snowflake.connector.DictCursor` instead of by position. Generated
  code therefore type-checks against both snowflake-connector-python 4.x and
  5.x, whose `cursor.fetchall()` rows are typed `dict[str, Any]` (issue #281).
  The python-snowflake harness lockfile moves to 5.1.0 and its minimum Python
  to 3.11, as required by that connector release. The fakesnow-emulator run
  pins the client to 4.x at invocation time because fakesnow 0.12.1 still
  imports a module the 5.x connector removed; 5.x is covered by generated type
  checking.
- Workspace dependencies upgraded, including `sqruff-lib` 0.44 and the DuckDB
  1.2 stack (`arrow` 60, `comfy-table` 8, `zip` removal). `cargo update` also
  took the compatible patch releases across the workspace.

## [0.20.1] - 2026-10-27

### Fixed

- Releases publish archives, checksums and a GitHub release again. GoReleaser
  cleaned `dist` and then rejected its own distribution directory after the
  parser-helper before-hook wrote into it ("dist is not empty"), so v0.20.0
  reached crates.io with no installable release (issues #271 and #277).

### Changed

- The release pipeline no longer uses GoReleaser. Each of the five archives is
  built natively on its own runner (Linux in a manylinux_2_28 container, macOS
  on the native Intel and arm64 runners, Windows on MSVC) and uploaded to a
  draft release that is promoted only once every archive and the checksums file
  are present.
- The Windows target is `x86_64-pc-windows-msvc` instead of the mingw
  cross-build `x86_64-pc-windows-gnu`. The setup action, the npm and PyPI
  wrappers and the binstall metadata resolve the same platform as before.
- Workspace dependencies upgraded, including `rusqlite` 0.41, `sqruff-lib` 0.43,
  `minijinja` 3 and the Arrow 60 stack. The integration test generator moved to
  minijinja 3's `value::Serde` context wrapper.
- `duckdb` stays on 1.10506.1 for this release. DuckDB 1.2 links its static
  extension autoregister archive in a form the cross-compiler the old pipeline
  used rejects; building natively removes that blocker, but the binary-size
  ratchet has not been re-measured for it, so the upgrade lands separately.

### Added

- Publish CI verifies the published Linux archive: its checksum, the bundled
  `scythe-pg15-parser`/`scythe-pg18-parser` helpers against
  `pg-parser-manifest.json`, and the cluster-scope gate run from the extracted
  archive for both grammar versions.
- Publish CI fails unless crates.io, the GitHub release (including its "latest"
  marker), npm and PyPI all carry the release, and publishes to crates.io only
  after the archives are verified, so the channels cannot drift apart the way
  they did for v0.20.0 and v0.18.2.

### Security

- Updated `rustls` to 0.23.46, `rustls-webpki` to 0.103.16, `tokio` to 1.54.1,
  `ctutils` to 0.4.6 and `webpki-roots` to 1.0.11 to resolve RUSTSEC-2026-0346,
  -0347, -0348, -0349, -0381, -0382, -0385 and -0386.

## [0.20.0] - 2026-10-06

### Added

- `scythe audit --cluster-scope` gates PostgreSQL planned-schema inputs with a
  real, version-pinned grammar (`--pg-version 15|18`, default 18) instead of a
  hand-written scanner. It refuses, by default, every statement not proven
  database-local: role and membership, database, tablespace, subscription,
  parameter-privilege, `ALTER SYSTEM`, and shared-ownership writes.
- Routine bodies (`DO`, `FUNCTION`, `PROCEDURE`) are inspected recursively,
  including statically recoverable `EXECUTE`/`format(...)`; unresolved dynamic
  SQL is refused rather than assumed local. Findings carry stable codes
  (`SC-CLUSTER01`–`SC-CLUSTER04`) and can never be suppressed by `--severity` or
  `--exit-zero`.
- The pinned PostgreSQL parser helpers (`scythe-pg15-parser`,
  `scythe-pg18-parser`), their provenance manifest, and third-party license
  notices ship beside the `scythe` binary in the Linux and macOS release
  archives. The PG18 helper is built from a pinned libpg_query 18.1.0 patch that
  fixes three upstream PL/pgSQL JSON regressions (pganalyze/libpg_query#337).

### Changed

- Workspace versions and generated provenance headers move to 0.20.0.

## [0.19.0] - 2026-10-04

### Changed

- Upgraded workspace dependencies and integration fixtures across the supported language backends,
  including Snowflake, Exposed, and the TypeScript, .NET, Elixir, Ruby, and JVM drivers.
- Updated release toolchain setup and expanded release-canary coverage for wrapper dispatch.

### Fixed

- Audit treats SQL parse gaps as operational failures even when a rule is disabled, filtered, or
  invoked with `--exit-zero`.
- Native Cargo is used for macOS release targets, and generated Kotlin Exposed fixture output and
  import assertions are synchronized with the upgraded driver.

## [0.18.2] - 2026-09-23

### Fixed

- Array element types written in the qualified form (for example `INT ARRAY`) are normalized
  correctly after the sqlparser 0.63 upgrade.

### Security

- Updated `rustls` to 0.23.45 to resolve RUSTSEC-2026-0285.

## [0.18.1] - 2026-08-22

### Added

- A GitHub Marketplace setup action installs checksum-verified release binaries through the moving
  `Goldziher/scythe@v0` tag, with version pinning, optional caching, and installation metadata
  outputs.
- A native Poly producer catalog exposes all six Scythe hooks through guarded system and pinned
  Cargo execution paths.

### Fixed

- The Go integration fixture and harness now exercise nullable PostgreSQL composite fields with the
  generated pointer encoder instead of leaving that path uncompiled.
- Kysely camel-case generation now matches the plugin's recursively transformed nested JSON keys.

## [0.18.0] - 2026-08-22

**Upgrading**: pass the field nullability as the third argument to
`CompositeFieldDefinition::new`, add `nullable` to `CompositeFieldInfo` values and serialized
metadata, and initialize the new `SchemaDescription.composites` field. Prefer
`SchemaDescription::new()` or `..SchemaDescription::new()` for forward-compatible construction.

### Added

- Schema-defined SQL functions participate in catalog analysis, overload resolution, fingerprints,
  placeholder typing, and set-returning function expansion.
- PostgreSQL live catalogs include standalone composite types and report composite schema drift via
  `SC-DRF08` through `SC-DRF13`.
- `typescript-pg`, `typescript-postgres`, and PostgreSQL Kysely generate typed nested JSON result
  interfaces for whole-row JSON aggregates.
- Release automation verifies every platform archive and checksum before advancing the floating
  `v0` tag.

### Changed

- Composite fields carry required nullability metadata through catalogs, analyzed queries, generated
  models, and provenance fingerprints. Serialized metadata without `nullable` is rejected.
- Repository builds use the pinned Rust 1.97.1 toolchain across all five release targets.

### Fixed

- Removed dormant vulnerable Rust dependency chains from MSSQL conformance without changing its
  TLS coverage.

## [0.17.0] - 2026-08-20

This release adds execution-backed catalogs for embedded databases, expands typed PostgreSQL
code generation, and closes the composite-parameter runtime gap across every PostgreSQL backend.

### Added

- `php-pdo` and `php-amphp` decode PostgreSQL nested JSON rows into readonly generated objects.
  JSON `numeric` fields use PHP `float` values and therefore follow binary floating-point precision.
- Schema blocks can select execution-backed catalog construction for SQLite and DuckDB. SQLite DDL
  runs through `rusqlite`; DuckDB DDL runs with external access and extension loading disabled.
- A validated public catalog builder preserves inspected names, raw types, relation and generated
  column kinds, and produces deterministic metadata-aware fingerprints.

### Fixed

- PostgreSQL composite parameters are encoded and bound correctly across the generated backends.
- DuckDB schema execution preserves valid same-label enums conservatively and redacts SQL text from
  execution errors.
- Java, Kotlin, and C# composite casts use token-aware placeholder rewriting.
- The documentation site uses `nanoid` 3.3.18, resolving its high-severity advisory.

### Tests

- A live Kysely project verifies `CamelCasePlugin` result-key conversion.
- The PostgreSQL integration matrix covers composite parameter round trips.
- Release CI builds and size-checks bundled-DuckDB binaries on five supported targets.

## [0.16.1] - 2026-08-20

This stabilization release fixes three generated TypeScript/JavaScript failures, accepts PostgreSQL
trigger definitions that sqlparser cannot represent correctly, and closes gaps in generated-code
validation. Integration harnesses now apply the same schema files used by code generation, while the
Java and Kotlin harness templates share canonical lifecycle and test-program macros without changing
their generated output.

### Fixed

- PostgreSQL schemas containing `EXECUTE FUNCTION` or `EXECUTE PROCEDURE` trigger arguments no
  longer block catalog construction. Trigger definitions are skipped because they do not contribute
  catalog state; surrounding tables and functions remain available. (#238)
- `javascript-duckdb` qualifies `DuckDBBlobValue` through the DuckDB Node API in JSDoc output. (#230)
- `typescript-postgres` guards nullable composite parameters, binds JSON through `sql.json`, and uses
  the driver's `JSONValue` type. The backend now passes the torture-project TypeScript check. (#231)
- TypeScript and C# integration harnesses execute their selected schema fixture instead of maintaining
  inline copies of its DDL. (#234)

### Changed

- Java and Kotlin integration templates now centralize lifecycle and test programs in parameterized
  macros. Regenerated JVM harnesses remain byte-identical. (#235)

### Tests

- Generated output from `rust-tiberius` and `rust-sibyl` now receives the same `syn` syntax gate as
  the other Rust backends. (#229)
- `javascript-mssql` reconstructs explicit result objects so strict JSDoc checking validates row
  shapes; a mutation test proves incorrect emitted keys are rejected. (#233)

## [0.16.0] - 2026-08-15

0.15.0 shipped fixes only and moved everything that was coverage debt or a feature into this
release, so 0.16.0 is the mixed one: four bugs, six gates, and the two features outside users asked
for.

Three of the bugs turned out to be one. The analyzer used the string `"unknown"` as an in-band
sentinel for "nothing resolved this", and when it escaped into codegen the user got
`INTERNAL_ERROR: unknown neutral type: unknown` — which reads as "file a bug" for input scythe had
diagnosed perfectly well. A set-returning function in the SELECT list, `array_agg(ROW(a, b))` and a
UNION whose arms widened in the wrong order were three symptoms of the same thing. The sentinel now
leaves the analyzer as a real `UNRESOLVED_TYPE` diagnostic naming the column or the parameter and,
where one exists, the form that works instead.

The gates are the shape 0.15.0 spent itself on, one layer further out: a check whose failure path is
unreachable. A fixture suite that skipped every assertion when codegen errored. A compile-check
script that exits 0 when project discovery finds nothing. A schema comparison that degrades to
comparing two empty lists. A generator that warned and succeeded on zero fixtures. Two suites that
run a real interpreter over generated code, and reported success when the interpreter was missing.
A dependency audit that could not see an optional-feature-only dependency, because `cargo deny
check` uses the default feature set. And `field_case`, honoured by sixteen backends, whose every
assertion was on a generated string rather than on a row a database returned.

On the feature side, `json_agg(json_build_object(...))` now infers a struct from the call's own keys
instead of degrading to flat `json`, and `FILTER (WHERE ... IS NOT NULL)` — the idiom for
suppressing the `[null]` a LEFT JOIN miss produces — is recognized rather than ignored. Six more
TypeScript backends gained a `javascript-*` JSDoc emit mode.

**Upgrading**: two nested-aggregate changes move types in code that already worked. A query using
`json_agg(json_build_object('id', o.id, ...))` previously generated a flat JSON value and now
generates a struct, so anything hand-typed on the receiving end needs updating. A query using
`json_agg(o.*) FILTER (WHERE o.id IS NOT NULL)` previously produced an optional element and now
produces a non-optional one — `Vec<Option<T>>` becomes `Vec<T>`, and the equivalent in every other
language. Separately, a query whose result column or parameter has no nameable type now fails at
analyze time with `UNRESOLVED_TYPE` instead of reaching codegen; such queries never generated
working code, but the error now arrives earlier and from a different layer. Fixture authors: the
`config.naming` and `config.type_overrides` keys are now load errors, and
`testing_data/00-FIXTURE-SCHEMA.json` is gone — `tools/test-generator/src/fixture.rs` is the schema.

### Security

- **Every PHP integration harness created an order and never checked it was the one returned.**
  The same defect fixed for all 13 Python harnesses in 0.15.0 was left live in all 9 PHP ones:
  `test_create_order` returns the new row's id and `test_get_orders_by_user` ignored it, asserting
  only the first result's `notes`, so a query returning someone else's order still passed.
  `test_get_orders_by_user` now takes the created `order_id` and asserts it is among the returned
  rows. (#112)

### Fixed

- **The `python-psycopg3-msgspec` harness never checked its rows were msgspec structs.** The
  project exists to prove the `row_type = "msgspec"` codegen option works, and its Pydantic twin
  carries seven assertions — a dedicated row-type test plus five `isinstance` checks — while the
  msgspec harness had none; `import msgspec` was the only trace of it, unused. It now mirrors the
  Pydantic assertions. Three unconditional imports (`asyncio`, `Decimal`, `msgspec`) that were
  unused on some engine branches are now emitted only where used, so the generated Python harnesses
  are `F401`- and `I001`-clean. (#112)

- **Every codegen assertion in the fixture-generated test suite was skipped when codegen errored.**
  One line in the generator wrapped each backend loop in `if let Ok(generated) = …`, producing 273
  skip-guards across 13 files that between them discarded the result of **4993**
  `generate_with_backend` calls. Backend *construction* failure already panicked; generation failure
  one line later did not — and `generate_generated_code_assertions`, added in 0.15.0 specifically to
  stop assertions being dropped, was emitted *inside* that guard, so the fix for dropped assertions
  was itself dropped. A codegen error now fails the test naming the backend, engine, fixture and
  error. A fixture may declare an expected failure via `expected.codegen_errors`, which requires a
  written reason and fails in both directions: an undeclared failure fails, and a declared failure
  that now succeeds fails as stale. No fixture currently declares one — measured across all 4993
  combinations, none fail. (#222)

- **A set-returning function in the select list, and a multi-field `ROW(...)`, passed analysis and
  then failed every backend with `INTERNAL_ERROR: unknown neutral type: unknown`.**
  `SELECT jsonb_each(data) FROM documents` and `SELECT array_agg(ROW(o.id, o.total)) FROM orders o`
  both reported an internal error — "file a bug against scythe" — for input scythe had diagnosed
  perfectly well. PostgreSQL's anonymous `record` and a bare multi-field row genuinely have no
  neutral type, but that is a fact to report, not an internal fault. Both now fail at analyze time
  with `UNRESOLVED_TYPE`, naming the column and the construct; the set-returning-function message
  points at the `FROM`-clause form (`FROM documents, jsonb_each(data) AS kv`), which already
  resolves to real `key` and `value` columns. The same treatment covers `json_each_text`, the
  `json_populate_record` family, `unnest` over a non-array, and nine other expression shapes that
  previously reached codegen as a bare `"unknown"`. (#223)

- **An unresolved marker wrapped in a container leaked its internal spelling to the user.**
  `SELECT array_agg(bogus_fn(id)) FROM t` reported
  `INTERNAL_ERROR: unknown neutral type: __unknown_func__:bogus_fn` — scythe's own internal marker,
  verbatim. The markers that stand for "ambiguous column", "unknown column" and "unknown function"
  were matched only at the start of a neutral type, so `array_agg` wrapping one as
  `array<__unknown_func__:…>` slipped past every check. This is the #173 failure mode the marker
  family's own doc comment warns about, still live for the container case. It now reports
  `UNKNOWN_FUNCTION: function "bogus_fn" does not exist`.

- **Two CLI integration tests gated their generated output on its byte count.**
  `test_generate_pagila_writes_file`'s entire body, after checking the file existed, was
  `content.len() > 500` — pagila generates 7016 bytes, so the check permitted losing 93% of it, and
  `test_generate_writes_file`'s `> 100` was no better. Both now assert that every query in the
  fixture produced a named function, and that the file defines exactly that many and no more; the
  count is what catches two queries collapsing onto one name, which a presence check cannot see.
  (#161)

- **A composite-typed query parameter was bound to postgres.js as a whole object, so
  `typescript-postgres` output did not type-check** (`TS2345: 'TortureAddress | null' is not
  assignable to 'ParameterOrFragment<never>'`). The codegen that renders `ROW(a, b)::type_name` for
  a bound composite was already correct but never ran: it looks the composite up in
  `analyzed.composites`, and the analyzer's composite worklist seeded itself from a query's columns
  and nested-struct fields but never from its params. A composite bound only as a parameter — an
  `INSERT` whose composite column never appears in `RETURNING` — therefore never reached that list
  at all, and the emitter took its silent whole-object fallback. The worklist now chains params the
  way the enum scan beside it always did, and `typescript-pg` compiles the torture project as a
  result. `typescript-postgres` still does not: with the composite reaching the emitter, two further
  defects in that backend became visible — a nullable composite param dereferences null, and a
  `jsonb` param binds as a raw object postgres.js rejects. Its
  `scripts/torture-expected-failures.txt` entry has been restored with those reasons and now points
  at #231. (#225)

- **A `UNION` whose `NULL`-projecting arm came first failed type resolution instead of widening.**
  `SELECT id AS tag FROM accounts UNION SELECT NULL AS tag FROM users` compiled; swapping the arms
  produced `INTERNAL_ERROR: type resolution failed for column 'tag': unknown neutral type: unknown`.
  `widen_union_arm_type`'s non-nested fallthrough called `widen_type` directly, and `widen_type`
  returned its left argument for any pair its numeric ladder does not handle — so an `unknown` arm
  on the left won over the other arm's real type. `widen_type` now absorbs `unknown` from either
  position, and the call site routes through `widen_neutral_type`, the helper whose own doc comment
  names it the single rule every widening call site must use (#121) and which every other call site
  already used. `UNION` is commutative, so both spellings now agree. Reported and fixed by
  @snowyukitty in #227. (#224)

- **An internal type marker still reached the user, through query parameters.** The fix for this
  defect covered result columns only. A placeholder inside a function whose result has no nameable
  type adopts that result as its own type, and nothing rejected it afterwards, so
  `SELECT id FROM documents WHERE data::text = COALESCE($1, ROW(id, data))::text` reported
  `INTERNAL_ERROR: type resolution failed for param 'row': unknown neutral type:
  __untypeable_row__:` -- scythe's internal marker spelling, verbatim, in front of a user. It now
  reports the same actionable `UNRESOLVED_TYPE` diagnostic the column path does, naming the
  parameter. `GREATEST`/`LEAST`, `NULLIF` and `CASE` reached it the same way. (#223)

- **`field_case` had no runtime assertion anywhere.** Sixteen backends honour the option
  (`apply_field_case_option`), but every existing assertion was on a generated string, never on a
  row a database actually returned. The new `typescript-pg-camel` integration project drives a
  real `pg` query with `field_case = "camelCase"` and asserts on the live row object: the remapped
  `userId` key is present with the expected value, and the original `user_id` key is gone — the
  negative check is the point, since a backend that adds the camelCase key while leaving the
  snake_case one in place would pass a positive-only check. `typescript-kysely` is not covered: it
  deliberately does not remap, relying on the caller registering `CamelCasePlugin`, so its camelCase
  keys come from the driver rather than from generated code and the harness has to register the
  plugin to assert anything — tracked as #228. (#92)

- **Three gates reported success for having checked nothing.** `check-generated-backends.py`,
  which compile-checks every backend against the torture schema, exits 0 when project discovery
  returns nothing: its pass/fail flag is only cleared by lists derived from the discovered set. An
  allowlist entry naming a vanished project used to catch that by accident, and that backstop went
  inert when the last active entry was deleted. `schema_variant_consistency` compares two schema
  files through a parser that recognises only a literal `CREATE TABLE` line, so any restyling it
  stops recognising hits both files at once and reduces the comparison to two empty lists. And
  `test-generator` warned and exited 0 on zero fixtures, leaving the committed tree untouched so
  CI's freshness check reported everything fresh — its own vacuity guard counts committed files,
  which are still there. All three now fail. (#196)

- **A missing interpreter silently deleted two suites' only real check.**
  `composite_text_escaping_regression.rs` runs the emitted composite parser against the exact text
  PostgreSQL 16 produces, and `sql_literal_injection_regression.rs` compiles every backend's
  escaped literal with that language's real compiler — both precisely because the string match they
  sit next to cannot tell a correct branch from a plausible-looking one. When the interpreter or
  compiler was absent, both returned early and reported success, degrading to the string match they
  exist to supersede. Under `SCYTHE_VALIDATE_STRICT` (set for CI's `cargo test --workspace`) the
  skip is now a failure naming the missing tool; locally it still skips, since nobody has all ten
  toolchains. (#127)

- **A per-query codegen error in the real-tool harness was swallowed, and the harness kept going.**
  `tool_validation.rs` generates three queries per backend and then ran every structural and
  real-compiler check over whatever subset happened to succeed, logging the rest to a captured
  stderr. A backend that broke only on `QUERY_ONE` -- the query carrying the array, enum-in-array,
  composite, `uuid` and `jsonb` columns, i.e. the one worth checking -- still produced a struct and a
  function from the other two and passed. The nominal backstop, `assert!(!code.trim().is_empty())`,
  cannot fail: `provenance::assemble_file` always prepends a non-empty provenance header no matter
  how many query bodies survived. A codegen error now panics, naming the backend and the failing
  query. The same file's exemption list also claimed all four Rust backends were "still
  syntax-checked by `syn::parse_file` elsewhere"; only two are, since the generated suite gates that
  call on `rust-sqlx` and `rust-tokio-postgres` by name and `compile_check.rs` reaches `rust-sqlx`
  alone. The comment now states the real coverage. (#229)

### Added

- **`javascript-node-sqlite`: a JSDoc emit mode for `typescript-node-sqlite`.** The fifth
  `javascript-*` backend (alongside `javascript-postgres`, `javascript-pg`, `javascript-mysql2`,
  `javascript-better-sqlite3`): plain, JSDoc-annotated `.js` output for Node's built-in
  `node:sqlite` module, checked against real `node --check` and `tsc --checkJs --strict` in CI.
  `node:sqlite` is synchronous, like `better-sqlite3`, so this mirrors
  `javascript-better-sqlite3`'s emit shape rather than the `async` pg/postgres.js/mysql2 one, except
  for `:batch`: `DatabaseSync` has no `.transaction()` helper, so the generated code wraps explicit
  `BEGIN`/`COMMIT`/`ROLLBACK` statements, matching `typescript-node-sqlite`'s own TS-mode `:batch`
  shape.

- **The `javascript-*` backends' `:many` output is now type-checked by real `tsc`.** The JS-mode
  tool-validation fixture built only a `:one` and a `:grouped` query, so the one command whose JSDoc
  cast is not a plain one-step assertion was pinned by hand-written string matching alone, on all
  five backends. It now builds a `:many` query too. (#93)

- **`javascript-wasm-sqlite` and `javascript-snowflake`: two more JSDoc emit modes.** The sixth and
  seventh `javascript-*` backends. `javascript-wasm-sqlite` mirrors `javascript-better-sqlite3`'s
  synchronous shape (`@sqlite.org/sqlite-wasm`'s OO1 API is sync, and the driver's one-time async
  `sqlite3InitModule()` stays entirely outside generated code); unlike the sync sqlite backends
  already shipped, its single-row *and* array casts are both genuine `tsc` `TS2352`s as a TypeScript
  `as`, but the JSDoc `/** @type {T} */ (...)` spelling of both is accepted, verified against real
  `tsc --checkJs --strict`, so it never needs the TS path's `unknown` hop. `javascript-snowflake` is
  the first `javascript-*` backend whose `file_header` is not empty: `normalizeRow`, the runtime
  helper the generated query bodies call to lowercase Snowflake's uppercase column names, has to stay
  in JSDoc mode too (re-typed via a JSDoc block), and only the TS-only `import type { Binds,
  Connection }` line drops. Its `binds` cast is the one JSDoc cast across all seven backends that
  still needs the `unknown` hop -- `Binds`'s declared type does not admit every parameter type this
  backend can emit, and that failure reproduces identically whether the cast is written `as` or
  `/** @type */`. (#93)

- **`javascript-duckdb`, `javascript-oracledb` and `javascript-mssql`: the last three JSDoc emit
  modes.** Ten of the eleven TypeScript backends now have a `javascript-*` counterpart.
  `typescript-kysely` is the one left out, and deliberately: JSDoc has no way to spell `Kysely<DB>`.
  Two of the three break the family's "no driver import" rule for a real reason -- `mssql` and
  `oracledb` generated bodies read driver constants (`sql.Int`, `oracledb.BIND_OUT`) as runtime
  values and not merely as types, so the import stays live in JS mode and the handle types are
  `sql.ConnectionPool` / `oracledb.Connection` rather than the inline `import("...")` spelling the
  other eight use. `javascript-oracledb` carries its TypeScript counterpart's identifier
  case-folding (#218) into every JS-mode row read, not just into the type annotations.
  `javascript-mssql` is the one backend in the family whose row read carries no JSDoc cast at all:
  `mssql`'s typed `query<Entity>()` needs an explicit type argument that JSDoc cannot supply at a
  call site, and the untyped overload returns `any`, so `tsc` checks nothing there and the
  string-content assertions are the only guard -- recorded here because it is a real weakness in
  this backend's verification, not an oversight. (#93)

- **`json_agg(json_build_object(...))`/`jsonb_agg(jsonb_build_object(...))` now infer an inline
  nested field list.** The relation-argument form (`json_agg(o.*)`) already synthesized a struct;
  the inline-object form — what people actually write when the columns they want are not a whole
  table — fell back to flat `json`. Field names come from the call's own string-literal keys, and
  field nullability follows each value expression's real type, including outer-join widening.
  Confirmed against PostgreSQL 16: `json_build_object` is not strict, so the built object is never
  itself SQL NULL — not even for the phantom all-NULL row a LEFT JOIN miss produces — so unlike the
  relation-argument form, elements here are never wrapped `nullable<>`; only individual fields are.
  Also recognizes the standard `FILTER (WHERE {alias}.{col} IS NOT NULL)` idiom (optionally
  `AND`-conjoined) on the relation-argument form: it provably excludes that phantom row regardless
  of which column of the relation it names, so the array element is no longer marked nullable when
  the filter is present. (#78)

### Changed

- **Every integration harness now applies the same schema file its `scythe.toml` generated from.**
  `schema_file` reached `scythe.toml.jinja` and one Kotlin branch; the other ~16 sites across 11
  harness templates hardcoded a filename per engine, and `SCHEMA_FILE_OVERRIDES` was keyed by
  backend name so it covered only the 2 backends that happened to already agree. 7 of 9 Oracle
  projects and all 14 Redshift projects generated code from `schema.sql` while their harness created
  the database from `schema_full.sql` / `schema_pg_compat.sql`. The override table is now keyed by
  engine, which is the thing that actually determines the answer, so it cannot go stale when a
  backend is added for an engine already listed. No inferred type changes — the two schema variants
  agree today, which is exactly why this stayed invisible; only the recorded schema hash moves.
  (#196)

- **The generated-type check now covers 10 of 13 Python and 10 of 10 PHP integration projects**, up
  from 5 and 2. The three Python projects still excluded use `aiomysql` or `pyodbc`, neither of
  which ships type information, and are documented in place rather than wired up to a checker that
  cannot fail on them. Every expected-error count is measured, not assumed, and the eight PHP
  projects that newly run `composer install` in CI have committed lock files so the install is
  pinned. `python-duckdb` joins the loop: the comment excluding it claimed it had no
  `integration_tests/` project directory, which stopped being true several releases ago. (#127)

### Removed

- **`testing_data/00-FIXTURE-SCHEMA.json`**, the JSON Schema `CONTRIBUTING.md` pointed contributors
  at. It had drifted far enough to reject every current fixture: it required `rust_type` where the
  loader reads `type`, named `generated_rust` where the loader reads `generated_code`, listed 3
  engines against the loader's 9, and defined no `lint` key under `additionalProperties: false`. A
  hand-maintained mirror of the loader is exactly what drifted, so it is gone rather than
  re-synchronised — `tools/test-generator/src/fixture.rs` is the schema, and its
  `#[serde(deny_unknown_fields)]` structs already fail a bad fixture by naming the offending key.

- **The `config.naming` and `config.type_overrides` fixture keys.** Both were deserialized and never
  read. Zero fixtures declared `naming`. One declared `type_overrides` — with `lang_type` and `json`
  fields that do not exist in the real `[[type_overrides]]` shape `scythe-cli` reads (`column`,
  `db_type`, `type`), so it was never a silently-ignored feature, just a shape that had never been
  wired to anything. What that fixture actually proves — a JSON column mapped to a typed struct — is
  asserted independently through its `@json` annotation. Both keys are now load errors. (#156)

## [0.15.0] - 2026-08-15

This release is mostly about checks that could not fail. A validator whose only callers were its own
tests, an allowlist nobody reconciled, a CI step whose assertion was vacuous, a fixture that asserted
only that *something* was generated — each one reported success while measuring nothing, and several
had done so since the feature they guarded shipped. Auditing them found real defects underneath:
generated Rust whose bytes depended on whether `rustfmt` happened to be on `PATH`, two queries whose
names collapsed onto one function, a nested aggregate quietly degraded to an opaque string, and a
`ruby-pg` signature promising a `Hash` for a value that was the driver's raw wire text.

A second shape recurred often enough to name: the test that pins the bug. Several tests asserted the
*defective* output verbatim, so they failed when someone fixed the thing they were named after. Those
are inverted here, each with a doc comment stating what it now guards.

Nullability, JVM enum round-trips, `?` placeholder counting and Oracle's LOB reads were all measured
against live PostgreSQL, MySQL, MariaDB and Oracle rather than against scythe's own model. Four
backends that had never executed anywhere — `kotlin-exposed` among them — now run in CI, and running
them found seven defects no string-matching test could reach.

**Upgrading**: three changes can turn a config that used to be accepted into an error. `[lint.sqruff]`
is now actually read, so a table that was previously inert may now fail the run; keys in a `[[sql]]`
block that scythe does not define are now rejected instead of ignored; and Ruby `.rbs` output changes,
so committed signatures need regenerating. `scythe-codegen`'s public `generate_from_catalog` stub is
also removed (#132) — a breaking change for any direct caller, though it had none in this repository.
Two lint-crate suppression and audit APIs also changed shape (see **Fixed**): `SuppressionSet` is now
keyed by statement index instead of source line, and `LintRule` gained `cwe()` / `is_applicable_to()`
methods with safe defaults. `scythe-lint` also drops four `sqruff_adapter` free functions in favour of
building a `SqruffLinter` once (see **Removed**). `scythe-core`'s public `CustomAnnotation` struct
gained a `suggested_keyword: Option<String>` field (see **Fixed**, #152) — a breaking change for any
direct caller that builds one by struct literal rather than through the parser. Details below.

### Security

- **`SC-RLS02` (`policy-always-permissive`) reported a deny-all RLS policy as granting
  unconditional access.** `WITH CHECK (NULL)` / `USING (NULL)` reject every row — NULL is not
  TRUE — but the rule's tautology check folded `NULL` in alongside `true` and `1=1`, so the most
  restrictive policy possible was flagged at `error` severity with remediation advice ("replace
  the tautology with an actual predicate") that would have *loosened* security in response to a
  security finding. `NULL` is no longer treated as a tautology by this rule; `SC-CHK01`
  (`check-constraint-always-true`), where `NULL` genuinely does satisfy a CHECK constraint, is
  unaffected. (#139)
- **Every Python integration harness created an order and never checked it was the one returned.**
  `test_create_order` returns the new row's id, but `test_get_orders_by_user` ignored it and only
  asserted the first result's `notes`, so a query that returned someone else's order (or the wrong
  row) would still pass. `test_get_orders_by_user` now takes the created `order_id` and asserts it
  is present in the returned rows, in all 13 Python harnesses. (#112)

- **`java.java.jinja` and `kotlin.kt.jinja`'s non-postgresql engine branches were missing tests for
  queries their own fixtures already defined.** GH #195/#196's parity gate (`10066723`) made the
  drift visible via `test-parity-exemptions.txt` but left the 44 "never wired up" gaps open;
  `UpdateUserEmail` and `SearchUsers` are now called from every engine branch in both templates,
  `GetOrderTotal` from every branch that didn't already have it (duckdb, mssql, redshift,
  snowflake, sqlite), and `ListActiveUsers` from redshift's. Redshift's `SearchUsers` and
  `ListActiveUsers` queries filter by `status`, not a name `LIKE` pattern like every other engine —
  its ported tests call them with a status value rather than `"%Alice%"`, matching what
  `queries/users.sql` actually defines for that engine. The 44 closed exemption lines are deleted;
  the 48 remaining entries are all structural (a `UserStatus` enum parameter or the nullable
  composite-column read from board #197 with no per-engine equivalent) and are unchanged.

### Added

- **`kotlin-exposed` has a running integration project, and running it found seven defects.** The
  backend had shipped since 0.6.0 with nothing ever executing its output, and none of the seven was
  reachable by a string-matching test: the generated file declared no `package generated`, so any
  caller importing it failed outright; an enum parameter was bound as the Kotlin enum object rather
  than its SQL spelling; those parameters then needed an explicit `::<enum type>` cast, because
  Exposed sends a typed `character varying` that PostgreSQL will not coerce to a user enum;
  `:exec_rows` and `:exec_result` read a row count off `Transaction.exec`, which returns `Unit`, so
  they never compiled; a `RETURNING` query ran as an `INSERT` and the driver raised "A result was
  returned when none was expected", now fixed with an explicit `StatementType.SELECT`; the bind list
  was an unannotated `listOf(...)` whose type inference collapsed on a heterogeneous parameter set;
  and `UUIDColumnType` was emitted but never imported. The project runs 14 assertions in CI,
  including the composite-escaping and nullable-enum reads. (#213, #214)

- **`java-r2dbc` and `kotlin-r2dbc` have running integration projects on PostgreSQL.** Both backends
  shipped with nothing executing their output, and running them found defects no string-matching
  test could see: an enum parameter was bound as the Java/Kotlin enum object, which
  r2dbc-postgresql cannot encode, and once bound as its SQL spelling the server rejected the
  untyped `character varying` against a `user_status` column. Enum placeholders now carry an
  explicit `::<enum type>` cast on PostgreSQL, so the generated code needs no `EnumCodec`
  registration from the caller. The MySQL, MariaDB and SQLite pairs stay uncovered, each with a
  measured reason recorded in `tools/integration-test-generator/coverage-exemptions.txt`.

- **`php-amphp` on MySQL and `typescript-kysely` on Redshift now have integration projects that
  actually run in CI.** Both manifests shipped with nothing exercising them. `php-amphp-mysql`
  immediately found two real defects — the harness's `MysqlConfig::fromArray()` does not exist, and
  the generated pool type made `LAST_INSERT_ID()` unreliable (see **Fixed**) — which is the whole
  point of the exemption list these two came off. `typescript-kysely-redshift` gates the queries
  Redshift's fixture does not define and reads `status` as a varchar rather than an enum, matching
  what the `pg` and `postgres` drivers already did for that engine.

- **`rust-tokio-postgres` can read and write range columns.** The manifest previously declared no
  `range` mapping at all, because `postgres-types` ships no `Range<T>` with a `FromSql`/`ToSql`
  impl the way `sqlx-postgres` does, and the mapping it used to carry (`String`) could not decode:
  `String`'s `accepts()` matches no range OID, so `row.get` panicked before `from_sql` ran. The
  backend now emits a hand-rolled `PgRange<T>` built on `postgres_protocol::types::range_from_sql`
  / `range_to_sql` — the same wire-format primitives `postgres-types` uses internally for arrays —
  gated on a generated fragment actually naming `PgRange<`, so a file with no range column does not
  carry it. `Empty` is a distinct variant from a fully-unbounded range rather than collapsed into
  it, because the two are different values on the wire and collapsing them would make an empty
  range decode as if it contained everything. Verified against live PostgreSQL across bounded,
  empty, unbounded and both binding directions; note that no schema in this repository has a range
  column yet, so no CI job compiles the emitted wrapper. (unfiled)

- **Integration coverage for nullable enum and nullable composite columns.** No integration project
  had ever selected a composite column, so the entire runtime read path was unexercised while
  codegen compiled green. The PostgreSQL schema gains a `user_address` composite and two nullable
  columns, and a `GetUserProfile` query asserts both a present value and a SQL NULL — the shape
  that catches a reader which decodes NULL as a zero-valued variant or an all-default struct.

  Running it revealed that composite decoding is implemented in only four of the fifteen PostgreSQL
  backends: `rust-sqlx` and `rust-tokio-postgres`, which get it from their drivers' derive macros,
  and `java-jdbc` and `kotlin-jdbc`, which parse the composite text form. In the other eleven the
  generated row type declares the composite struct while the driver's raw value is assigned straight
  through, so the annotation is wrong at runtime — `php-pdo`, `php-amphp` and `csharp-npgsql` throw,
  and `python-psycopg3`, `python-asyncpg`, the `typescript-pg` family, `ruby-pg`, `elixir-postgrex`,
  `elixir-ecto` and `go-pgx` return a raw string, a driver record, or `undefined` with no error at
  all. The new assertions are therefore scoped to the four backends that work, with each excluded
  language's template carrying a note to restore them once that backend learns to parse a composite,
  so the gap is explicit rather than a green suite that proves nothing. (unfiled)

- **`scythe inspect` now has a real MySQL/MariaDB driver.** Live inspection was PostgreSQL-only;
  every other engine fell through to a stub that reported itself as `mysql` regardless of what the
  user asked for. `MySqlDriver` (backed by `mysql_async`) ships four checks driven by its own
  `mysql/checks.toml`, merged into the canonical registry alongside PostgreSQL's: `SC-INS-MY01`
  (no primary key), `SC-INS-MY02` (duplicate index), `SC-INS-MY03` (`AUTO_INCREMENT` past 70% of its
  type range), `SC-INS-MY04` (`MEMORY` storage engine). The two check sets are deliberately not
  symmetric — PostgreSQL's row-level-security, extension and `SECURITY DEFINER` search-path checks
  have no MySQL equivalent and are not approximated — and `verify_queries` stays PostgreSQL-only
  because it depends on the extended-query protocol's describe response. SQLite, MSSQL, Oracle,
  Snowflake and Redshift still get `UnsupportedDriver`, which names the engine the user actually
  asked for and refuses rather than returning an empty finding set. (#131, partial)

- **`scythe generate --validate-output`** runs the generated code through the real compiler or linter
  for its language and reports, per target, whether it was `VALIDATED`, `SKIPPED`, or `FAILED`.
  `validate_generated_code` previously had no production caller at all — every call site outside
  `validation.rs` was a test — so `generate` never checked its own output. Off by default because it
  shells out to toolchains that may not be installed. A run where the validator found no tool to
  invoke is reported as `SKIPPED`, never as success: reporting it as validated would recreate the
  unfalsifiable gate the flag exists to close. A `FAILED` target exits 2, matching the exit-code
  contract `check`/`lint`/`fmt --check` follow, where exit 1 stays reserved for operational failure.
  (unfiled)

- **DuckDB integration coverage.** `python-duckdb`, `typescript-duckdb`, `java-jdbc-duckdb` and
  `kotlin-jdbc-duckdb` now run in a new `integration-duckdb` CI job, against the schema and query
  set added earlier in this release. DuckDB is embedded, so the job needs no service container.
  `go-database-sql-duckdb` exists and its harness is written, but stays exempt: `go-duckdb` cannot
  bind a nil pointer, and the backend emits `*T` for a nullable parameter, so any NULL argument
  fails at runtime — measured against the driver, tracked as board #228. (#126)

- **`scythe-inspect` can read a SQLite or MySQL catalog.** A new `SchemaCatalogDriver` trait gives
  catalog reading the engine seam it never had — `fetch_live_schema` was a bare function hardcoded to
  `tokio_postgres::Client`. `SqliteCatalogSource` reads `sqlite_master` plus `PRAGMA table_info` and
  needs no server, so it is tested in-process; `MySqlCatalogSource` reads `information_schema`, with
  live tests gated the way the PostgreSQL ones already are. `ColumnDescription` gained `primary_key`.
  At the time this landed, the `SC-INS` health checks were still PostgreSQL-only hand-written
  `pg_catalog` SQL and the CLI was not wired to either source, so `scythe inspect`'s user-facing
  behaviour was unchanged — MySQL/MariaDB got a real `SC-INS` driver and honest CLI dispatch
  separately (see the "`scythe inspect` now has a real MySQL/MariaDB driver" entry above). What this
  entry's `SchemaCatalogDriver` sources still are not wired into is schema drift: nothing yet feeds
  `SqliteCatalogSource` or `MySqlCatalogSource` output into `diff_schemas` the way `fetch_live_schema`
  is for PostgreSQL, so drift detection stays PostgreSQL-only.
- **Generated Python and PHP are type-checked in CI.** A new `validate-generated-types` job installs
  each project's real driver, then runs `pyrefly check -p strict` over five Python backends and
  PHPStan over both PHP ones. Every step was proven able to fail by injecting a defect first. The
  `strict` preset is load-bearing — pyrefly's default `basic` preset misses a wrong return-type
  annotation entirely — and the job already catches one real pre-existing bug. Ruby and Elixir were
  investigated and deliberately left out rather than given a step that cannot fail: no Ruby driver
  has signatures in `gem_rbs_collection` (and `rbs validate` returns 0 even for a nonexistent class),
  and Dialyzer needs `dialyxir`'s translation layer, which no integration project depends on.

### Fixed

- **The java/kotlin engine-test-parity gate never measured five of its twelve branches, and one
  measured branch silently overwrote another's count.** `branch_test_names` only recognised a
  top-level `if`/`elif engine == "..."` line, so `driver == "r2dbc"`-conditioned branches and
  `backend == "kotlin-exposed"` were invisible to it entirely — 21 java and 35 kotlin test
  functions sat outside every window it built and were excluded from every comparison without a
  trace, leaving `integration_tests/java-r2dbc`, `kotlin-r2dbc`, and `kotlin-exposed` with zero
  parity coverage. Separately, a nested column-0 `{% if engine == "mariadb" %}` inside
  `kotlin.kt.jinja`'s r2dbc branch was mistaken for a real top-level branch, and its measured test
  set was overwritten by the real `mariadb` branch's via a plain `BTreeMap::insert` with no
  warning. Branch discovery now derives a key from every quoted literal a top-level condition
  compares against (`r2dbc-postgresql`, `r2dbc-mysql-mariadb`, `kotlin-exposed`, alongside the
  existing per-engine keys), a duplicate derived key is now a hard `panic!` naming both branch
  starts instead of a silent overwrite, and a new assertion fails if any test function falls
  outside every measured branch range. The newly measured `kotlin-exposed` gap was closed by
  renaming a test to match its postgresql counterpart; the remaining genuine gaps (all in the two
  `r2dbc` branches, one of which — mysql/mariadb — has no generated project to run it) are recorded
  in `test-parity-exemptions.txt` with reasons specific to why porting isn't safe or possible yet,
  taking that file from 48 entries to 60. (#195)

- **`ruby-pg` declared a `json`/`jsonb` column `Hash` in its `.rbs` but never decoded it.**
  `ruby-pg.toml` maps `json = "Hash"`, but `ruby_coercion` had no arm for it, so the generated
  `.rb` code read the bare `row["col"]` — the `pg` gem does no client-side JSON decoding, so
  that value was the raw wire-format `String`, contradicting the `Hash[String, untyped]` its
  own `.rbs` signature promised. This is the `json` sibling of #198's `decimal` bug, left open
  when that fix only covered `BigDecimal`. `ruby_coercion` now wraps a `json`/`json_array`
  column's value in `JSON.parse(...)`, gated behind a conditional `require "json"` the same way
  `.to_d` gates `require "bigdecimal/util"`. `json_array` (the `json_agg` array shape) is a new
  manifest scalar mapped to `Array`, so a degraded nested aggregate keeps declaring an `Array`
  instead of falsely claiming `Hash`. (#147)

- **`php-amphp` typed its handle as `SqlConnectionPool`, which made MySQL's generated
  `LAST_INSERT_ID()` lookups unreliable.** Every generated function took
  `\Amp\Sql\SqlConnectionPool`, so a single `MysqlConnection` was rejected outright — but a pool is
  the wrong thing to pass on MySQL: `GetLastInsertUser` resolves `LAST_INSERT_ID()`, which is scoped
  to the connection that ran the `INSERT`, so the pool routes the follow-up `SELECT` to a different
  connection and it finds no row. The parameter is now `\Amp\Sql\SqlExecutor`, the narrowest
  interface carrying the `prepare()` the generated code actually calls; both the pool and the bare
  connection implement it on PostgreSQL and MySQL alike. This is a widening — callers already
  passing a pool are unaffected. Found by running the new `php-amphp-mysql` integration project.

- **`go-database-sql` on DuckDB failed at runtime on every nullable parameter.** The manifest maps a
  nullable parameter to `*{T}`, and `go-duckdb` cannot bind a typed pointer at all: measured against
  v2.3.3, both a nil and a *non-nil* `*string` fail with `could not bind parameter / unsupported data
  type: unknown type`, while an untyped nil and a bare value both bind. So this was never limited to
  NULL arguments — any query with a nullable parameter was unusable. Pointer-typed arguments are now
  dereferenced at the bind site (nil becoming an untyped nil) by a generated helper, leaving the
  public function signature unchanged. The other `database/sql` engines bind pointers natively and
  are untouched. `go-database-sql-duckdb` now runs in the `integration-duckdb` CI job, which is what
  surfaced this. (#228)

- **`ruby-oci8` handed back a LOB locator where the generated row type declared a `String`.**
  OCI8 returns a lazy `OCI8::CLOB` / `NCLOB` / `BLOB` / `BFILE` handle rather than a materialized
  value, so a LOB-backed field held the locator instead of its contents. Both CLOB and VARCHAR2
  resolve to the neutral type `string` (and BLOB and RAW to `bytes`), so nothing at the neutral
  level could tell them apart — the fix dispatches on the column's raw `sql_type`, matching what
  `rust_sibyl.rs` already does for the same problem on the same engine. Applied at all seven
  column-read sites, deliberately **not** to the grouped-query grouping key: a LOB's read position
  hits EOF after the first `#read`, so wrapping the key would blank the field read afterwards.
  Found by `ruby-oci8-oracle`'s first CI run that got far enough to execute queries. Its step is
  restored and now runs last in the Oracle job, so a failure there costs only its own coverage.
  Applied to the `cursor.fetch` reads only: a `RETURNING ... INTO` output bind is declared to OCI8
  up front as `bind_param(n, nil, String)` and OCI8 materializes the value into that class, so
  `cursor[n]` there is already a `String` and wrapping it raised `undefined method 'read' for an
  instance of String` in `create_order`. The test covering that path had asserted the wrapped
  spelling, so it guarded the defect instead of against it; it is inverted. (#225)

- **`ruby-oci8` called a cursor method on an integer for `:exec_rows` and `:exec_result`.**
  `OCI8#exec` is polymorphic in its return: an `OCI8::Cursor` for a `SELECT`, but the number of
  rows processed — a plain `Integer` — for `INSERT`/`UPDATE`/`DELETE`. The generated code bound the
  result and called `.row_count` on it, which is a `Cursor` method, so `delete_orders_by_user`
  raised `undefined method 'row_count' for an instance of Integer`. For DML the count is already
  the return value. Surfaced by the Oracle CI job only after the LOB fix above let it run that
  far. (#225)

- **A harness executing the shared schema could send several statements as one.** Every generated
  harness splits `schema.sql` on `;` and runs the fragments; the split was not SQL-aware, so a
  semicolon inside a string literal or a `$$`-quoted body split mid-statement. All eight templates
  now split with a small state machine that tracks `'...'`, `"..."`, `$$...$$` **and `--` line
  comments** — the last of those is not optional: without it an apostrophe in a comment
  (`schema.sql's`) opens a phantom literal and swallows every following semicolon, which is
  strictly worse than the naive split it replaced. Block comments are not handled, and each
  splitter says so; no schema under `integration_tests/sql/` uses them. (#224)

- **`csharp` and `elixir` harnesses printed `PASS` for a test whose assertions had just failed.**
  Same defect fixed for typescript in this release. `python`, `php` and `ruby` turned out **not**
  to share it — their assertion helpers raise or throw, so the `PASS` line after a failure is
  unreachable — and `go`, `java` and `kotlin` already use a passed/failed counter. In every case
  the run still exited non-zero; the damage was to whoever reads the log. (#227)

- **`elixir-jamdb` generated code could not run at all.** Four independent defects, each hidden
  behind the last, found by giving `elixir-jamdb-oracle` its first CI step and then fixed and
  verified against a local Oracle 21c:

  - Every generated function called `Jamdb.Oracle.query/3` on the value `Jamdb.Oracle.start_link/1`
    returns. That is a `DBConnection` **pool**, and `query/3` sends a `{:sql_query, ...}`
    `GenServer` call only a raw connection process answers, so the first call raised
    `FunctionClauseError`. The backend's own `@spec` already said `DBConnection.conn()`. Queries now
    execute through `DBConnection.execute/3`.
  - `DBConnection.execute/3` returns `{:ok, query, result}`, so every result match gained the
    middle element.
  - **`RETURNING ... INTO` returns rows column-wise** — one single-element list per OUT parameter.
    `INSERT ... RETURNING id, name INTO :2, :3` yields `%{rows: [[1], ["Alice"]]}`, not
    `[[1, "Alice"]]`, so the old `[row | _]` match bound only the first column and destructured it
    across every field. A plain `SELECT` is row-wise, so only the `RETURNING` path transposes.
  - jamdb returns an Oracle `NUMBER` as an Elixir **float** whatever its scale — `1.0` for an
    integer key, `99.99` for a `NUMBER(10,2)` — while the manifest declares those columns
    `integer()` and `Decimal.t()`. `Decimal.equal?/2` rejects a float outright, which is how this
    surfaced; the integer case was quieter and merely wrong. Numeric columns are now converted to
    the type the struct declares.

  `elixir-postgrex` and `elixir-ecto` were unaffected throughout. The CI step is restored, and
  `elixir-jamdb-oracle` now passes end-to-end. (#223)

- **A composite value containing a double quote came back truncated, with every field after it
  shifted.** PostgreSQL's `record_out` escapes a literal `"` inside a quoted composite field by
  *doubling* it (`ROW('he said "hi"', 'back\slash')` renders as `("he said ""hi""","back\\slash")`),
  but every composite text parser scythe emits recognized only the backslash spelling. On a doubled
  quote each one took the first `"` for the field's closing quote — truncating that field's value and
  then resynchronizing on the wrong character, so unrelated later fields silently received wrong
  values. Fixed in all nine emitted parsers (`java-jdbc`, `java-r2dbc`, `kotlin-jdbc`, `kotlin-r2dbc`,
  `kotlin-exposed`, `python-psycopg3`, `typescript-pg`, `typescript-postgres`, `typescript-kysely`);
  the five JVM ones shipped with the defect, the rest inherited it from `java_jdbc.rs` as the model.
  Covered by `composite_text_escaping_regression.rs`, which runs the emitted python parser against
  the exact text PostgreSQL 16 produced. (#204)

- **A nullable composite column decoded to the driver's raw value while the generated type claimed
  otherwise.** `python-psycopg3` and `python-asyncpg` declared `address: UserAddress | None` and the
  three typescript backends declared the composite interface, but all five assigned the driver's raw
  value straight through — a `str` for psycopg3, an `asyncpg.Record` for asyncpg, `undefined` fields
  for the typescript drivers. psycopg3 and typescript now parse PostgreSQL's composite text form
  through a generated `_from_text` / `parse{Name}`; asyncpg reads the `Record` it already decodes
  through `_from_record`. A nullable enum column likewise now reads as `None if raw is None else T(raw)`
  rather than calling the enum constructor on `None`. Verified live against PostgreSQL 16, which is
  how the defect was found in the first place.

  The remaining seven PostgreSQL backends are now fixed too, each according to what its driver
  actually does — established by reading the vendored driver source rather than assuming:
  `elixir-postgrex` and `elixir-ecto` get a `from_tuple` conversion, because Postgrex already
  decodes a composite into a natively-typed positional tuple and never hands back text; `ruby-pg`,
  `php-pdo`, `php-amphp`, `csharp-npgsql` and `go-pgx` get a text parser, because their drivers do
  hand back `record_out` text. `csharp-npgsql` additionally sets `UnknownResultTypeList` for the
  composite column, since Npgsql's native `MapComposite<T>` needs a registration the generated code
  cannot perform on the caller's behalf; `go-pgx` is the same story for pgx's type map. PHP's parser
  is emitted once per file as a shared class rather than copied into each composite. (#204)

  All seven integration harnesses now select a composite column and assert on it — a present value,
  a SQL NULL, a nullable enum, and a field containing `"` and `,`. That last case is the one that
  matters: an assertion using only plain values passes identically against the pre-fix parser, which
  is how the doubled-quote defect survived in nine backends. Confirmed falsifiable by reverting the
  fix in `ruby-pg` and watching the new assertion catch it —
  `expected "12 \"Main\", Apt 3", got "12 "`. (#204, #226)

- **The generated python composite parser did not type-check, and cast a NULL sub-field away.**
  `_from_text` fed `_parse_composite_fields`' `str | None` tokens straight into fields declared
  `str`, which pyrefly rejects — and PostgreSQL does permit a NULL sub-field, so the value really
  can arrive. Silencing the checker with a cast would have traded a type error for a value that
  lies at runtime, so the str-typed fields now route through a `_require_composite_field` guard that
  raises naming the field that was NULL. asyncpg's `_from_record` also gained an `Any` annotation on
  its `record` parameter, which pyrefly rejected outright as unannotated. (#204)

- **A composite whose field named another composite emitted the two definitions in the wrong order.**
  The analyzer discovers composites breadth-first, so a type reached only through another composite's
  field list landed *after* the type that references it. Languages whose declarations hoist never
  noticed; python evaluates `@dataclass` annotations when the class body runs, so the generated module
  raised `NameError` on import. Definitions are now emitted in dependency order. (#204)

- **Four integration projects had their generated output checked for freshness but never executed.**
  `elixir-jamdb-oracle` and `ruby-oci8-oracle` now run in `integration-oracle`, `kotlin-jdbc-ext` and
  `php-pdo-namespace` in `integration-pg`. Each already had a `test:*` Taskfile target and needed no
  new infrastructure — only the missing workflow step. `php-pdo-snowflake` stays exempt, with its
  reason corrected: `pdo_snowflake` ships as neither a PECL nor an apt package and must be built from
  source against Snowflake's C driver, which is infrastructure work rather than a missing step. This
  is the gap that let the csharp-snowflake parameter-binding bug survive from v0.6.0 to 0.14.0. (#118)

- **A semicolon inside a SQL comment broke every harness that executes the shared schema.** Each
  generated harness runs `sql/<engine>/schema.sql` by splitting it into single statements on the
  semicolon character, and that split is not comment-aware — so a semicolon inside a `--` comment
  ended the fragment there and left the rest of the comment line to be sent as bare SQL.
  `elixir-postgrex` failed with `ERROR 42601 syntax error at or near "this"`. Only elixir surfaced
  it, because the postgres job fails fast and the harnesses ahead of it happen not to split that
  schema. The comment is rewritten and a `schema_sql_comments_contain_no_semicolon` generator test
  now enforces the fixture side of the contract; the naive splitting itself is tracked separately.

- **`ruby-oci8`'s teardown called a method that does not exist.** The generated harness ended with
  `conn&.close`, but `OCI8` disconnects via `#logoff` — so the `ensure` block raised
  `NoMethodError` and masked whatever the real failure had been.

- **Generated Ruby raised `LoadError` on Ruby 3.4+.** `bigdecimal` stopped shipping as a default gem
  in Ruby 3.4.0, and `ruby-pg`, `ruby-mysql2` and `ruby-trilogy` emit `require "bigdecimal/util"`
  whenever a query's generated code applies `.to_d` to a `decimal` column — so on 3.4 that `require`
  failed unless something else in the bundle happened to depend on the gem. The generated `Gemfile`
  for those three drivers now declares `bigdecimal` explicitly. `ruby-oci8` declares it too, for a
  second and independent reason: ruby-oci8's own `lib/oci8/bindtype.rb` requires `bigdecimal` lazily
  when it decodes an Oracle `NUMBER` column and does not declare that dependency in its gemspec, so
  reading any numeric column raises `LoadError` regardless of what scythe emits. `ruby-sqlite3` and
  `ruby-tiny-tds` need neither and are unaffected. CI pinned Ruby 3.3 — a version predating the
  change — so it structurally could not observe any of this; the integration workflow now pins 3.4.

- **An enum reachable only through an array column generated with no variants.** The analyzer's
  enum-discovery loop matched the bare `enum::x` neutral type, so a column typed `mood[]` — neutral
  type `array<enum::mood>` — was never recognized as referencing `mood`. `scythe-codegen`, which
  unwraps containers on its own, then found the type reachable but had no `EnumInfo` for it and fell
  back to a stub with an empty variant list, emitting an enum declaration with no variants. (#165)

- **An explicit but empty `[sql.gen]` table silently generated a `rust-sqlx` target.** A legacy
  `[sql.gen]` block naming none of `rust`/`python`/`typescript`/`go`/`kotlin` resolved to a default
  `rust-sqlx` target rather than an error — the same silent-fallback shape #97 removed for an
  *unresolvable* target, left open for a block that resolves to *nothing*. Omitting the `gen` key
  entirely still defaults to `rust-sqlx`, which is documented and intended. (#165)

- **A `derive` backend option repeating a base derive produced code that would not compile.**
  `SqlxBackend::derive_line` appended every `extra_derives` entry unconditionally, so naming `Debug`
  (always in the base set) or `serde::Serialize` alongside `serde = true` emitted a duplicate derive
  token — `E0119`, conflicting trait implementations, in the generated file. (#165)

- **A typo'd case name in a `[naming]` manifest overlay installed silently.** `apply_case` passes an
  unrecognized case name through unchanged, which is safe for the compiled-in manifests but not for an
  overlay, the one path a case name reaches it from outside. `struct_case = "PascalCse"` was accepted
  and then emitted every affected identifier uncased. Overlays are now validated against the four real
  case names. (#165)

- **`scythe lint <file>` ignored `[lint.sqruff]`.** Explicit-file mode built its sqruff linter with
  `None` in place of the config's rule table, unconditionally — the same gap #206 closed for `fmt`,
  left open in `lint`. A `[lint.sqruff]` that config-mode `lint` rejects was silently accepted when
  the same config was paired with a file argument. (#206)

- **A `column = "table.col"` override that could only ever match a *parameter* was never flagged.**
  The unmatched-override preflight built its known-references set from columns alone, so a qualified
  override naming a real parameter reference but no column passed silently — as did a typo'd one,
  since neither could be distinguished from an override that simply never fires. `resolve::param_references`
  is now chained into the same set, feeding the existing diagnostic rather than adding a second. (#189)

- **`SC-PRV09`, `SC-PRV10`, `SC-PARSE01` and `SC-PARSE02` could not be configured, counted, or
  discovered.** All four were ad hoc `Error`-severity findings `scythe-cli` constructed directly at
  the point of failure (an unconstructable `[[sql.gen]]` target, a query file with zero recognized
  blocks, a query that fails to parse, a query that fails semantic analysis), never as registered
  `LintRule`s — so `[lint.rules]` and `[lint.categories]` had no effect on any of the four, and the
  documented "8 provenance rules" undercounted the 11 that actually exist by two. `SC-PRV09`
  (`gen-target-invalid`) and `SC-PRV10` (`empty-query-file`) now join `SC-PRV01`-`08`/`SC-PRV11` in
  `scythe_lint::provenance_registry`; `SC-PARSE01` (`unparseable-query`) and `SC-PARSE02`
  (`unanalyzable-query`) get a new `scythe_lint::parse_registry` and `RuleCategory::Parse`, since they
  fire from `check`, `lint`, and `audit` alike rather than a single check-time command. All four are
  zero-behavior `LintRule`s exactly like the rest of the provenance family: the finding itself is
  still built where the failure is detected, but its severity is now resolved from the registry
  instead of hardcoded. (#216)

- **A schema-qualified enum or composite generated two different names for the same type.** The
  declaration side spelled the type through `enum_type_name` / `composite_type_name`, which strip
  characters an identifier cannot hold; the reference side — the type as it appears in a column,
  parameter or composite-field annotation — called `to_pascal_case` directly. So
  `CREATE TYPE app.point` was declared as `AppPoint` and referred to as `App.point`, a `.` inside
  a type position that no target language parses, and the reference never matched the declaration
  it named. Both paths now share one helper. The same call also hardcoded PascalCase instead of
  honouring the manifest's `struct_case`; that half was latent only because all manifests currently
  set PascalCase, and is fixed alongside. Separately, the composite declaration itself inlined
  `to_pascal_case(&composite.sql_name)` in roughly sixty backend call sites rather than sharing one
  place, including five nested-composite reference sites that disagreed with their own declaration.
  (unfiled)

- **A composite reachable only as another composite's field was never emitted.** The analyzer
  collected composites by scanning selected columns and nested field types, and never looked inside
  a composite's own fields, so selecting a column whose type nests another composite produced code
  referring to a type that was never defined. Codegen gated emission on the same incomplete check,
  so collecting it in the analyzer alone would not have been enough. Both now walk the full
  reachability closure, with a visited set that also serves as the diamond and cycle guard. This
  was documented as a known gap when the JVM composite reader landed; it is now closed. (unfiled)

- **A qualified `column = "table.col"` type override was silently ignored for parameters outside
  `SELECT *`.** The per-parameter match key was built from a query-level table name that only ever
  exists for a single-table `SELECT *`, so on any explicit select list the override matched nothing
  and was dropped without a word — the parameter half of the defect whose column half was fixed
  earlier. Parameters bound by a direct `col op $N` comparison now carry their own owning relation,
  taken from the real table name rather than an alias. Parameters with no single owning column (an
  `IN` list, a `LIKE` pattern, a literal comparison) deliberately carry none and keep their previous
  behaviour rather than guessing. (#189)

- **Every JVM backend read a composite column through `getObject(col, T.class)`, which throws at
  runtime.** pgjdbc registers no type map for a user-defined composite, so `PSQLException:
  conversion to class T ... not supported` was raised the first time any generated JVM reader
  touched one — code that compiled and then failed on first use. Composites now read as text and
  parse through a generated `fromText` factory implementing PostgreSQL's composite text-form rules:
  an empty unquoted field is NULL, a field needing quoting is wrapped in `"` with `"` and `\`
  backslash-escaped inside, and a nested composite arrives quoted and recurses. Five assertions that
  pinned the broken `getObject` shape as correct were inverted. Still unhandled and documented
  rather than dropped: array-typed composite fields, per-field NULL into a primitive-typed field,
  and a composite reachable only as another composite's field, which the analyzer never collects.
  (unfiled)

- **`rust-tokio-postgres` could not bind or read a composite column at all.** The generated struct
  derived neither `ToSql` nor `FromSql`, so `row.get` and the bind path both failed to resolve.
  Composites now derive `postgres_types::ToSql`/`FromSql` with `#[postgres(name = "...")]`, since
  postgres-derive matches the Postgres type name exactly while scythe PascalCases the identifier.
  `postgres-types` is a transitive dependency of `tokio-postgres`, but its `derive` feature is not
  forwarded, so it is now declared directly in the integration scaffolding. (unfiled)

- **A `column = "table.col"` type override was a silent no-op unless the query was `SELECT *`.**
  Column resolution built one qualified name from a query-level source table populated only for a
  star expansion, so an explicit select list had nothing to qualify against. Columns now carry their
  own source relation — the real table name, not the alias — and `None` where there genuinely is
  one (a computed expression, literal, or function result). Two silent halves went with it: a
  combined `column` + `db_type` entry returned `false` the moment `column` missed instead of falling
  through to `db_type`, and an override matching nothing produced no diagnostic whatsoever. It is
  now a hard error before generation starts. A qualified override on a *parameter* is still inert
  outside `SELECT *`; that needs analyzer work and is tracked, not quietly half-fixed. (#189)

- **A schema-qualified table emitted a `.` inside its model struct name.** `SELECT * FROM
  app.widgets` produced `pub struct App.widget`, the same defect fixed for enums earlier. Row struct
  names are unaffected — `@name` is already restricted to ASCII identifier characters, verified
  rather than assumed. Separately, two different queries in one output file whose generated types
  collapse onto one identifier emitted two declarations of that name; collisions are now keyed by
  name *and* rendered body, so the identical-body case remains the intended dedupe. Composite struct
  names still carry the dot bug across 56 inlined call sites and are tracked separately. (#136)

- **`scythe migrate` passed a malformed annotation straight through and still reported success.** A
  wrong-case return-type keyword, a missing return type, or whitespace inside `sqlc.arg( name )`
  missed the strict pattern and was emitted unconverted. Malformed input is now reported, and the
  final output is scanned for residual `sqlc.arg(`/`sqlc.narg(`. (#152, partial)

- **`scythe lint` and `scythe audit` accepted an unknown `[[sql]] engine` and silently analyzed it as
  PostgreSQL.** `SqlDialect::from_str(&engine).unwrap_or(SqlDialect::PostgreSQL)` in both
  `lint_cmd.rs` (config mode and explicit-file mode, two separate call sites) and `audit.rs`
  (config mode) turned a typo like `mysql8` into a silent PostgreSQL run — wrong catalog parsing,
  wrong dialect-gated rule set, no diagnostic — while `scythe generate` already rejected the same
  config outright. A new `scythe_lint::parse_engine_dialect`, sharing one alias list with
  `audit --dialect`'s existing validation, now errors naming the offending value and the accepted
  aliases. (#165, item 3)

- **`scythe check` passed on stale output after a `[[sql.gen]]` option changed.** The provenance
  header fingerprinted the schema and the queries but not the options that decide what is generated
  from them, so switching `row_type` from `pydantic` to `msgspec`, or editing the contents of a
  manifest overlay, left the header byte-identical and `check` reported the artifact fresh. A sixth
  `options=` field now covers the target's resolved `[[sql.gen]]` options together with the *contents*
  of its manifest overlay, and `SC-PRV11` reports a mismatch as its own finding rather than folding
  into the existing header rules. A header written before this field existed is still read as
  complete — absence means "generated by an older scythe", not "drifted" — and a target with no
  options and no overlay produces bytes identical to the old five-field header. All 111 committed
  integration artifacts are regenerated to carry it. Fingerprinting uses FNV-1a rather than the
  `ahash` used elsewhere: ahash's "fixed" keys are regenerated per process from OS randomness, so it
  cannot produce a value that is stable across the write and the later verify. (#155)

- **Two queries selecting the same composite column emitted its model struct twice.** Enum
  definitions were already deduplicated when assembling an output file; the composite/model structs
  beside them were not, so a second query selecting the same composite produced a duplicate type
  declaration — a compile error in every target with a one-definition rule. Deduplicated on the
  rendered struct text, the same way enums already are, and not scoped to the JVM. (unfiled)

- **A schema-qualified enum emitted a `.` inside the generated type name, and two names colliding in
  one file went undetected.** `CREATE TYPE app.status AS ENUM (...)` carries its qualifier into
  `EnumInfo::sql_name`, and case conversion alone does not remove it, so `app.status` became
  `App.status` — `pub enum App.status`, a syntax error in every target that shares this path. Enum
  type names now go through the same `sanitize_for_identifier` the variant labels already used.
  Separately, `to_pascal_case` returned the empty string when every `_`-delimited part was empty (a
  bare `"_"`, or the underscore run a symbols-only label sanitizes to), emitting a type with no name;
  it now falls back to its sanitized input, matching what `to_camel_case` already did. Two generated
  *type* names that collapse onto one identifier — two enums, or an enum and the query's own row type
  — are now rejected with `DuplicateAlias` instead of emitting two declarations of the same name.
  (#136)

- **Parameters were bound by declaration order rather than by where they appear in the SQL, so a
  repeated or out-of-order placeholder bound the wrong argument.** `java-jdbc`, `kotlin-jdbc`,
  `kotlin-exposed` and `php-amphp` emitted one `?` per *declared* parameter and then set them
  `1..n` in declaration order. A query writing `$2` before `$1` therefore bound the caller's first
  argument to the second slot — silently wrong results, no error — and a query repeating `$1` emitted
  fewer binds than the rewritten SQL contained, which the driver rejects at execute time. Placeholder
  rewriting now returns the sequence of parameter positions it actually emitted, and each backend
  binds from that sequence. `preprocess_oracle_sql` and `preprocess_mssql_sql` were also collapsing
  `:N` / `@pN` to a bare `?` before parsing, discarding which N each referred to; they now emit `$N`,
  which sqlparser's `OracleDialect` and `MsSqlDialect` both tokenize as `Token::Placeholder` through
  the default `supports_dollar_placeholder` impl. (#149)

- **SQL-text cleanup and placeholder rewriting were dialect-blind, corrupting MySQL and MSSQL
  identifiers.** The comment stripper and placeholder rewriter knew only PostgreSQL quoting, so a
  MySQL backtick-quoted identifier containing `--` had the rest of the query deleted, a MySQL `#`
  line comment was left in place, and an MSSQL `[bracketed]` identifier containing a comment marker
  was truncated the same way. `SqlDialect` is now threaded through the whole SQL-text pipeline, and
  backtick and bracket spans are recognised as quoted regions alongside PostgreSQL's. Bare `?` under
  PostgreSQL was previously governed by a heuristic — rewrite `?` only if the query contains no
  `$<digit>` anywhere — which corrupted a zero-parameter query using the JSONB `?` operator; the
  decision is now made from the dialect instead of from a scan of the text. This is the last of
  #186's items; the JSONB `?` operator, dollar-quoted strings and `NOT LIKE` were fixed earlier.
  (#186)

- **`:one` and `:opt` rendered identical code on 53 backends, so one of the two contracts was always
  silently wrong.** `:one` means "exactly one row, error if absent"; `:opt` means "zero or one". Every
  affected backend matched `QueryCommand::One | QueryCommand::Opt` in a single arm, so whichever
  behaviour that arm happened to implement won for both. Each language now gets an error path built
  from its own idiom — a raised `ScytheNoRowsError` / `RecordNotFound` / `RecordNotFoundException`, a
  thrown `NoSuchElementException` or `InvalidOperationException`, `Mono.error` on the reactive
  backends, the driver's own `ErrNoRows` in Go, `{:error, :not_found}` in Elixir, and `Err` in Rust —
  while `:opt` keeps its existing shape everywhere. Ruby `.rbs` signatures and PHP return-type
  declarations were narrowed to match, so signatures no longer over-promise nullability. (#197)

  The direction was not uniform, and the earlier census recorded it wrongly for 10 of the 53. On the
  `go-*` and `elixir-*` backends `:one` was already correct — `sql.ErrNoRows` propagates through
  `row.Scan`, and Elixir already returned `{:error, :not_found}` — and it was `:opt` that wrongly
  errored on a legitimately absent row. `go-godror` folded the permissive way while its three Go
  siblings did not, so even same-family behaviour was not safe to assume.

- **`python-snowflake` declared `:execrows` as `-> int` while returning `cur.rowcount`, which the
  DB-API types `int | None`.** Narrowed at the call site rather than widening the annotation:
  psycopg, aiosqlite, aiomysql and oracledb all type `rowcount` as plain `int`, so snowflake was the
  lone outlier and widening would have spread the imprecision to seven backends. (unfiled)

- **`typescript-postgres` could not bind a composite-typed parameter.** postgres.js serialises only
  values it recognises, and a plain object standing for a PostgreSQL composite is not one, so the
  generated tagged template failed to type-check. Composite parameters are now expanded to
  `ROW(${field}, ...)::type_name` — one binding per scalar field, recursing through nested composites
  — instead of being interpolated whole. (unfiled)

- **A `rust-sqlx` `:grouped` query selecting a non-identifier column produced code that could not
  compile.** The grouped path reads its flat rows through the untyped `sqlx::query!` macro, whose row
  field names come from sqlx's own expansion of the raw column names rather than from this backend's
  `sanitize_field_names` convention. sqlx's `parse_ident` requires the driver-reported name to be a
  valid Rust identifier and otherwise fails macro expansion outright, so a quoted `"my col"` was a
  hard compile error, not a silent mismatch. Such columns now get an explicit `AS "field_name"` so the
  macro sees a name scythe chose. Note this is a different mechanism from the `#[sqlx(rename)]`
  attribute added earlier for `FromRow`: both `query!` and `query_as!` build their row type directly
  and never consult `FromRow`, so that attribute has no effect on either macro path. (unfiled)

- **The same `rust-sqlx` defect was live on the plain `:one`/`:many`/`:opt` path, and its enum
  aliasing emitted a stray backslash into the SQL.** `generate_query_fn` selected a non-identifier
  column unaliased, so `parse_ident` failed macro expansion there too; and a column whose name is a
  valid identifier but differs in shape from this backend's `field_name` (case, or
  `sanitize_field_names` reshaping) failed against a struct-literal field spelled differently, since
  `quote_query_as` builds `#out_ty { #ident: #var_name }` from the driver-reported name. Separately,
  `rewrite_sql_for_enums` hand-wrote its alias as `\"…\"` in Rust source — a literal backslash and
  quote — and then passed it through `escape_rust_string`, which escaped both again, so the SQL sqlx
  saw at compile time contained a backslash nobody asked for. Both paths now share one
  `rewrite_sql_for_row_columns`, which aliases whenever `field_name` differs from the column name or
  an enum override applies, writes the alias as a single plain `"…"`, and is escaped exactly once.
  (unfiled)

- **`check` printed "All queries valid." for a query file it had not checked at all.** A file whose
  annotations were never recognised — a mistyped `--name:`, or every statement commented out — yields
  zero query blocks, and `has_unannotated_sql` deliberately ignores it, so the run reported success
  having examined nothing. A non-empty file that produces no query blocks is now an `SC-PRV10` error
  naming the file. A genuinely empty or whitespace-only file is still accepted: there is nothing there
  that could have been misrecognised. (unfiled)

- **`VARBINARY(MAX)` resolved to the invalid neutral type `varbinary(max)`, which no manifest maps.**
  SQL Server's unbounded binary type parses to `DataType::Varbinary(Some(BinaryLength::Max))`, for
  which `normalize_data_type` had no arm at all, so it fell to the catch-all that stringifies through
  `Display`. `strip_precision` only strips a trailing `(<digits>)`, so `max` survived, never matched
  the bare `varbinary` arm, and the column resolved to a type name rather than `bytes`. The sibling
  `VARCHAR(MAX)`/`NVARCHAR(MAX)` spellings were already correct — their arms route
  `CharacterLength::Max` through a `_ => "text"` fallback — and all ten mssql-capable manifests
  already mapped `bytes`, so no manifest changed. `BINARY` needs no equivalent arm: sqlparser types
  it `Option<u64>`, making `BINARY(MAX)` unrepresentable. (unfiled)

- **A literal `%` in SQL broke every `%`-paramstyle Python driver at execute time.** `WHERE name LIKE
  'a%'` reaches psycopg3 and aiomysql as a format string, and `%'` is not a valid placeholder, so the
  driver raised before the statement was ever sent. The `%` is now doubled — but only for a query that
  actually binds parameters. psycopg3 and PyMySQL run `%`-formatting exclusively from
  `execute(query, params)`; a parameterless `execute(query)` passes the string through untouched, so
  doubling it there would have replaced a driver-side error with a silently wrong `LIKE 'a%%'` that
  matches nothing. `python-snowflake` additionally emits
  `snowflake.connector.paramstyle = "qmark"` to match the `?` it generates — previously the only
  `paramstyle` assignment in the tree was a hand-written compensation inside the integration harness,
  so every consumer of the generated module got none. (#201)
- **`python-aiomysql` rewrote a `?` inside a SQL string literal.** A blind `.replace('?', "%s")` ran
  *after* the literal-aware `rewrite_pg_placeholders`, so `WHERE note = 'really?'` became
  `'really%s'` — a silent wrong answer, not an error. GH #153 was closed with this half unfixed.
- **`scythe lint <file>` ran no scythe rules at all.** Explicit-file mode built a sqruff linter and
  never constructed a `LintEngine`, so every `SC-*` rule was skipped — `scythe lint queries.sql`
  silently checked far less than `scythe lint` with the same config, and the code said so in a
  comment. It now builds a catalog from the config's first `[[sql]]` block and runs the native rules
  with suppressions honoured, falling back to sqruff-only when there is genuinely no schema to build
  from. `scythe fmt <file>` likewise dropped `[lint.sqruff]` entirely, honouring only the dialect
  half of #206.
- **`scythe check` green-lit an `output` path that `scythe generate` refuses.** `check` never applied
  #207's containment rule, so a config could pass the check and then fail the thing the check exists
  to predict. (#206, #207)
- **A `CREATE VIEW` with an explicit column list got no types at all.** The branch handling
  `CREATE VIEW v (a, b) AS SELECT …` never ran the analyzer: `sql_type` fell back to the literal
  string `"unknown"` and `nullable` was hardcoded `true`, so the same view declared with and without
  a column list produced different — and wrong — columns. It now analyzes the body and overlays the
  declared names. A declared list whose arity disagrees with the body is now an error rather than
  silently mismatched output, mirroring how a `WITH t(a,b) AS …` alias list is already handled.
- **`ALTER TABLE … RENAME TO` on an unknown table did nothing, silently.** Every sibling operation —
  `AddColumn`, `DropColumn`, `RenameColumn`, `AlterColumn`, `AddConstraint` — errors on a missing
  table; `RenameTable` alone fell through with no `else`, so a typo'd migration was indistinguishable
  from a correct one. It now follows the same precedent.
- **`json_each` and friends were typed `string` in select-list position.** They return `SETOF record`,
  not text. The neutral type vocabulary cannot name an anonymous record — `composite::{name}` needs a
  catalog entry and the `json_nested` machinery assumes the value on the wire is JSON text, which a
  native composite is not — so they now resolve to `unknown`, following the precedent
  `json_populate_record` already set, rather than to a confidently wrong scalar.
  `json_array_elements`/`jsonb_array_elements` previously hit the unknown-function error path and now
  resolve to `json`, matching what the FROM-position handling already assigned.
- **`rust-sqlx`'s `:opt` output never compiled.** The return type said `{Struct}` while the body's
  `has_row_struct` guard excluded `Opt`, so it emitted the anonymous-record `sqlx::query!` instead of
  `sqlx::query_as!` — the declared type and the produced type disagreed on every `:opt` query the
  backend has ever generated. `:opt` now returns `Option<{Struct}>` and fetches with
  `.fetch_optional`, which is what the command means. `rust-tiberius`'s `:opt` likewise stopped
  emitting `.expect("expected one row")`, a panic in generated code on exactly the absent row `:opt`
  exists to handle. (#197)
- **`rust-sqlx` mapped a mangled field back to the wrong column.** The backend derives
  `sqlx::FromRow`, which looks a column up *by the Rust field name*, and #215's
  `sanitize_field_names` renames any non-identifier column — so `my col` became a field `my_col` that
  `FromRow` then searched for under that name and could not find. A compile fix bought at the cost of
  a runtime one. Fields whose generated name differs from the SQL column now carry
  `#[sqlx(rename = "…")]`. The other Rust backends were checked and are unaffected: tokio-postgres
  and tiberius look up by the raw SQL name, sibyl reads positionally.
- **`typescript-duckdb` typed a `bytes` column as something the driver never returns.** The manifest
  declared `Uint8Array`; `@duckdb/node-api` hands a BLOB back as `DuckDBBlobValue`. Verified against
  the published package rather than inferred — 1.5.5-r.4 ships
  `class DuckDBBlobValue { readonly bytes: Uint8Array }` and lists it in the `DuckDBValue` union. The
  read direction had no test at all, which is why this survived. Note the manifest has no read/bind
  split, so the bind-position type changed too: construct one with the driver's
  `blobValue(Uint8Array | string)`.
- **The tool-validation schemas contained no container or user-defined type.** The ~20 PostgreSQL
  backend tests that compile generated code with a real compiler — the strongest gate in the project
  — never asked one to accept an array, an enum, an array of enums, a composite, a `uuid` or a
  `jsonb` column, which is why the JSDoc and JVM enum defects above survived. The schemas now carry
  all of them, and every added column is selected by the query each test runs; a widened schema with
  an unwidened query would have added columns no generated file reaches. MySQL gains an inline
  `ENUM(...)` column for the same reason. (#146)
- **The two `SC-INS09` live tests raced each other.** Both trusted `CREATE EXTENSION IF NOT EXISTS`
  to tell them where an extension landed; they now verify against `pg_extension`/`pg_namespace`. (#144)
- **`SC-N02` (`table-naming`) could not see a CamelCase table name.** The catalog stores tables under
  a lowercased lookup key, so by the time the rule read the name every table looked snake_case and
  `CREATE TABLE "UserProfile"` passed. `Table` now keeps the DDL's own spelling in `raw_name`
  alongside the lookup key, and the rule reads that. The existing test asserted the miss verbatim —
  it guarded the bug rather than against it — and is inverted here. (#145)
- **A placeholder inside a `LIKE` pattern or an `IS NULL` operand was dropped from the generated
  signature.** `WHERE name LIKE '%' || $1 || '%'` and `WHERE $1 IS NULL` both bind a parameter, but
  the analyzer only collected one from a `LIKE` whose pattern was a bare literal and never descended
  into `IS NULL` / `IS NOT NULL` at all — so the generated function took fewer arguments than the
  statement needs. Placeholder positions are now memoised by source span, which keeps a parameter
  repeated across several expressions from being counted more than once. (#171)
- **`go-pgx` emitted a static import block that omitted imports its own types needed.** A query
  selecting a `json` or `uuid` column produced `*json.RawMessage` and `uuid.UUID` with neither import,
  so the file did not compile; the generated header conceded as much by advising `goimports -w .`.
  #100 fixed the opposite direction — an import emitted but unused. Imports are now derived from the
  types actually emitted, via the `[imports.rules]` table every Go manifest already declared and
  nothing read. `go-pgx` consequently passes the torture gate and has been removed from the
  expected-failure allowlist. The PHP casts likewise come from the manifest instead of a hardcoded
  table that contradicted it. (#198)
- **A JVM enum whose SQL spelling was not the uppercase of its variant threw on every read.** Binding
  emitted `.getValue()` / `.value` — the SQL value — while reading emitted
  `valueOf(rs.getString(col).toUpperCase())` — the variant *name*. For a value like `in-active` with
  variant `IN_ACTIVE`, `toUpperCase()` yields `IN-ACTIVE`, which `valueOf` rejects with
  `IllegalArgumentException`; case-folding is not the same operation as sanitising. The generated
  `value`/`getValue()` accessor that makes this exact was emitted and consulted by no reader. Reads
  now match on the declared SQL value. The existing tests asserted the `toUpperCase()` spelling
  verbatim, so they pinned the defect and changed with the fix. (#213)
- **Every `javascript-*` file containing an enum failed `tsc --checkJs`.** The generated
  `/** @type {const} */` sat on the declaration, where it is `TS2304: Cannot find name 'const'`. The
  valid position is the initializer expression — `= /** @type {const} */ ({…})` — which also narrows
  to literal types as intended. The same spelling existed as three byte-identical copies across
  `typescript-pg`, `typescript-postgres` and `typescript-mysql2`; they now share one
  `generate_js_enum_def`, so the next fix here lands once instead of three times.
- **A non-identifier column name was spliced raw into a JSDoc `@property`.** `@property {string} my
  col` is `TS1003: Identifier expected`, and unlike the TypeScript emit path the JSDoc row typedef
  cannot mangle the name — a generated row type is cast onto the driver's rows, so its key must stay
  the column's own spelling. The typedef now switches to JSDoc's quoted type-literal form
  (`@typedef {{ "my col": string }}`) when any key is not a bare name, and keeps the `@property` form
  otherwise. `@param` mangling is unaffected and remains correct: a binding is a JavaScript
  parameter, which has no quoted form.
- **`javascript-better-sqlite3`'s `:batch` path never type-checked.** `db.transaction((items) => …)`
  with an unannotated parameter makes TypeScript infer `never` from better-sqlite3's variadic
  signature, giving TS2488 and TS2345. The TypeScript emit path annotates it as `(items: T[])`; the
  js_mode path now carries the equivalent inline `@param`. This was invisible until the enum fix
  above stopped `tsc` short-circuiting on an earlier error.
- **`typescript-postgres`'s single-parameter `:batch` rewrote `${field}` inside a SQL string
  literal.** A blind `String::replace` matched the tail of an escaped `\${field}`. #219 covered the
  `$N` form only.
- **A `:grouped` query's `.rbs` described a class the `.rb` file never defines.** The RBS producer
  resolved the flat column list where the Ruby producer splits parent from child, so the signature
  declared one class with neither the `children` reader nor the child class `Data.define` actually
  emits — `steep check` against a correct `.rb` failed on the signature, not the code. The RBS path
  now performs the same split. `RbsQueryInfo` carries the child columns in their own field; an
  earlier revision smuggled them through a sentinel in `ResolvedColumn.full_type`, which is the shape
  that leaked `__unknown_col__` into user-visible output in #173. (#203)
- **Eight `.rbs` files were rejected outright by `rbs parse`.** The Ruby backend emitted
  `library "bigdecimal"` ahead of any signature referencing `BigDecimal`, but `library` is Steepfile
  and CLI syntax, not an RBS declaration, so the parser failed at the first token with "cannot start
  a declaration". A signature naming `BigDecimal` needs no directive at all. The `.rb` side keeps its
  `require "bigdecimal/util"`, which is genuinely needed for `.to_d`.
- `elixir-exqlite` releases its prepared statement on every exit path, not just the success one;
  `elixir-tds` types `bytes` and `time`/`time_tz` parameters instead of falling through to `:string`;
  and a `:grouped` query with no parent columns no longer emits `defstruct [, :children]`, which is
  not valid Elixir. (#202)
- **A column named `my col`, `with-dash` or `2fa` reached a field declaration verbatim in every
  language but TypeScript.** `pub my col: String`, `my col: str`, `My col string`, `String my col` —
  none of them parse, and no gate caught it because the torture schema has no such column. #215 fixed
  this for TypeScript by quoting (`"my col": string`, `row["my col"]`), which is the right answer
  *there* and only there: a generated TypeScript row type is cast onto the driver's rows, so its key
  has to stay the column's own spelling. The other nine targets have no quoted form for a field and
  never read a column back by the generated name — they use the position or the raw SQL name
  (`rs.getString("my col")`) — so their 85 manifests now set `[naming] sanitize_field_names`, and
  `field_name` replaces the characters an identifier cannot hold. A leading digit takes a `col_`
  prefix rather than a bare `_`, because `to_pascal_case` drops a leading underscore and go-pgx and
  the C# backends case the field name a second time, which handed the digit straight back. The SQL
  text is untouched. (#215)
- **`IDENTITY` preprocessing ate the whitespace after the keyword and rewrote its case.** The catalog
  strips `IDENTITY(seed, step)` before parsing; when the keyword was *not* followed by a clause, the
  branch that put it back pushed a literal uppercase `"IDENTITY"` and resumed from the position it had
  already advanced past the whitespace, so `GENERATED ALWAYS AS IDENTITY PRIMARY KEY` became
  `IDENTITYPRIMARY KEY` and a column named `identity` became `IDENTITYTEXT NOT NULL`. The original
  characters are now copied through unchanged. Thanks to @fzlzjerry. (#154)
- **An unsupported nested `json_agg` degraded to a single JSON object even where the driver could
  describe the array.** The degradation pass rewrote every column referencing a nested struct the
  backend did not implement to plain `json`. A distinct `json_array` scalar marker now carries "one
  JSON document whose top level is an array", and `typescript-pg`, `python-asyncpg`, `elixir-postgrex`
  and `php-pdo` opt into it by declaring it in their manifests. It is deliberately not the `array<json>`
  container, which means a SQL `json[]` column and can select a typed array reader: `csharp-npgsql`
  would have declared `List<string>` while reading through the untyped `GetValue` accessor. Backends
  that declare no `json_array` mapping keep the plain-`json` fallback unchanged. Thanks to @fzlzjerry.
- **A parameter named after a column like `my col`, `with-dash` or `2fa` was emitted verbatim into a
  binding.** `export async function findWeird(client: PoolClient, my col: string)` does not parse, and
  neither does its equivalent in the other nine target languages. #215 fixed the two positions that
  have a quoted form — the declared property key and the property read — and left this one pinned as a
  known gap, because a binding has no quoted form anywhere and mangling is a cross-language naming
  decision. `scythe_backend::naming::param_name` now makes it: characters an identifier cannot hold
  become `_`, and a leading digit takes a `_` prefix. Only parameters are mangled. A column's field
  name is a contract with whatever the driver returns, so it keeps its raw spelling and its quoting;
  the SQL text is untouched, and any collision the mangling introduces (`my col` against a real
  `my_col`) is reported by the existing duplicate-field check rather than silently resolved. (#215)
- **`python-psycopg3` bound a reserved-word parameter to a name it never passed.** It is the one
  backend that binds by name rather than position, and it derived the two halves of that contract
  separately — the `execute` dict from the resolved param's `field_name`, the `%(...)s` placeholder
  from a second `to_snake_case` of the raw SQL name. The spellings matched until anything else touched
  `field_name`: a param named `class` became `class_` in the signature and the dict while the SQL still
  asked for `%(class)s`, so every call raised `query parameter missing: class` at execute time. Nothing
  earlier could catch it — the module imports, type-checks and passes the generated-code gate, which
  compiles generated code and never runs it. Both halves now come from the resolved param, the way
  `typescript-postgres` already did it. `crates/scythe-codegen/tests/python_named_placeholder_regression.rs`
  asserts the invariant (every placeholder is a dict key) rather than the single keyword that exposed it.
- **A column named after a TypeScript keyword produced a file that would not parse.** Every generated
  TypeScript query function takes its parameter names from the columns they are compared against, so a
  `class` column emitted `export async function q(client: PoolClient, class: string)` — `TS1390`, and
  the syntax error stopped `tsc` before it type-checked anything else in the file. The seventeen
  TypeScript manifests now declare `[naming] reserved_bindings`, consulted by a new
  `scythe_backend::naming::param_name`, which mangles a keyword to `class_` where it lands in a
  binding. Deliberately *not* the existing `[naming] reserved` list: that is applied to columns too,
  and a generated TypeScript row type is cast straight onto the driver's rows
  (`client.query<FindByClassRow>(...)`), so renaming the key would have described an object `pg` never
  returns — a compile error traded for a silent wrong answer. `class` therefore stays `class` in the
  row type and in `row.class`, both of which are legal TypeScript. Five of the six TypeScript entries
  in `scripts/torture-expected-failures.txt` are gone; `typescript-postgres` still fails, on a
  composite-typed parameter postgres.js cannot bind, which was invisible behind the syntax error.
  (#180)
- `scripts/check-generated-backends.py` ran `ruby -c` over `queries.rbs`. The script globs every file
  in a backend's output directory and picked the syntax checker by *backend*, but RBS is a signature
  language, not Ruby, so it choked on `ACTIVE: String` and reported a `ruby-pg` failure that no change
  to the generated code could ever have cleared. The entry sat in
  `scripts/torture-expected-failures.txt` blamed on unescaped SQL, which it never had anything to do
  with. Syntax checkers are now selected by file extension first, since a file's language is a property
  of the file and not of the backend that emitted it — the distinction
  `scripts/check-generated-syntax.sh` already made, now with one derivation instead of two. `ruby-pg`
  builds clean against the torture schema and is out of the allowlist.
- Every remaining reason in `scripts/torture-expected-failures.txt` was re-derived from the compiler's
  actual output rather than carried forward. All five non-TypeScript entries had been grouped under
  "unescaped quoted identifier (#179)", written mid-rollout and wrong for every one of them by the time
  740cc99 finished the escaping layer: the three Rust projects fail because their scaffolding declares
  neither `serde_json` nor `uuid`, `go-pgx` fails on a static import block that omits what its own
  emitted types reference (#198), and `ruby-pg` was the harness bug above. A gate that checks only
  pass/fail cannot check *why*, so the file now carries an instruction to re-derive before editing.
- `SC-SEC01` (`dangerous-function`) missed set-returning functions called in `FROM` position
  (`FROM dblink(...)`, `FROM pg_ls_dir('/etc')`, `FROM openrowset(...)`) — the idiomatic way these
  particular functions are written — because the matcher only inspected `Expr::Function` nodes and
  `pre_visit_relation` was a no-op. It now also matches the relation name. (#138)
- `SC-SEC06` (`weak-hash-in-auth`) missed salted and wrapped hash arguments: `md5(password || salt)`
  and `md5(lower(password))` produced no finding, only the bare `md5(password)` form did.
  `extract_sensitive_column` now recurses through `BinaryOp`, `Nested`, `Function` and `Cast`. (#138)
- `SC-A03` (`or-in-join-condition`) only fired when the `OR` in a JOIN's `ON` clause was
  unparenthesised, and only inspected the ON clause's root expression instead of descending it — so
  `ON (a OR b)` and `ON x AND (a OR b)`, both real occurrences of the same antipattern, produced no
  finding. It now unwraps parentheses and descends through `AND` conjuncts, counting each top-level
  disjunction once. (#145)
- `engine.rs`'s cross-query duplicate-name check (`SC-C03`) hardcoded `Severity::Error` regardless of
  `[lint.rules]`, so `"SC-C03" = "warn"` had no effect, and it fired even when `DuplicateQueryNames`
  was not registered in the calling registry at all. It now resolves severity through the registry,
  same as every other rule, and produces no finding when the rule isn't active. (#137)
- `SC-A02` (`implicit-type-coercion`) implements no check and is off by default with no way to ever
  produce a finding if enabled; its description now says so explicitly, matching `SC-C01`. (#137)
- Inline suppression comments (`-- scythe-audit: ignore[...]`) were keyed by source line, so two
  statements sharing one physical line (`DROP TABLE a; DROP TABLE b;`) resolved to the same key and a
  suppression meant only for the first silently covered the second too. `SuppressionSet` is now keyed
  by 0-based statement index instead — **callers must pass a statement index, not a computed source
  line**. The module doc's claim that a blank line between an annotation and its statement still
  attaches was also wrong; the code discarded it then and still does, so the doc was corrected instead
  of the (intentional) behavior. (#140)
- A user-supplied `[[audit.rule]]`'s declared `cwe` array had no way to reach a caller through
  `LintRule` — only `MatcherRule`'s private `RuleSpec` held it, so every consumer fell back to
  scanning `description` for `CWE-\d+` text and a declared `cwe` with no such text in its description
  was silently dropped. `LintRule` gained a `cwe()` method (default: empty; `MatcherRule` prefers the
  declared `cwe`, falling back to the description scan only when it's empty). (#140)
- `MatcherRule::check_query`'s dialect gate (`spec.dialects`) was invisible from outside — a rule
  scoped to Postgres just silently returned nothing on every other engine, indistinguishable from a
  rule that ran and found nothing. `LintRule` gained an `is_applicable_to(dialect)` method (default:
  every dialect; `MatcherRule` exposes its `spec.dialects` gate) so a caller can count and report
  skipped, not-applicable rules instead of an engine's `scythe audit` reading as a clean pass when
  most rules never ran. (#167)
- `[lint.sqruff] enabled` was declared and never read: `enabled = false` did not disable sqruff.
  It now does. Separately, `[lint.sqruff.rules]` wrote any non-`"off"` value into sqruff's `rules`
  key, which sqruff treats as an *allowlist* — so `"LT02" = "warn"` silently disabled every other
  sqruff rule, the opposite of what it reads like and of what the docs claimed. sqruff has no
  per-rule severity at all, so only `"off"` can be honoured and any other value is now rejected with
  a message naming the offending key. An unknown rule code, previously swallowed, is also reported.
  (#113, #114)
- A rejected `[lint.sqruff]` table aborted the entire lint run and discarded every scythe-native
  finding along with it, because the sqruff call sits ahead of the rule engine in the per-file loop.
  A single typo could silently switch off the security rules, `SC-SEC07` PII detection included. The
  configuration is now validated once per `[[sql]]` block before any query file is read, so a config
  mistake is reported as one and the blast radius is visible rather than silent. Note validation
  lints a trivial statement: sqruff checks rule codes when a string is linted, not when the linter is
  built.
- `SqruffConfig::default()` returned `enabled: false`, the opposite of an absent `[lint.sqruff]`
  table, because `#[serde(default)]` only applies to absent TOML input and not to a derived `Default`.
  No call site hit it, but `enabled` only recently became load-bearing.
- Ruby `.rbs` signatures were emitted from a hardcoded scalar table rather than the backend manifest,
  so they could disagree with the `.rb` code generated beside them. `ruby-oci8` declared
  `created_at: Date` while the query bound a `Time`. Every RBS scalar now comes from the manifest.
  Regenerate to pick this up. (#106)
- A `[[sql.gen]]` entry missing its required `output` key produced a generic untagged-enum
  deserialization error that named neither the field nor the block. The error now names both, and
  unknown keys in a `[[sql]]` block are rejected rather than silently ignored. (#116)
- Every PHP manifest declared its `array` container as `array<{T}>`, which reached the generated file
  in a native type position where PHP has no generics: `public array<string> $tags` is a parse error.
  Two routes hit it — a PostgreSQL array column, and an `= ANY(...)` parameter, which the analyzer
  synthesises as `array<T>` in *every* dialect, so the broken type landed in function signatures even
  on engines with no array type of their own. (#200)
- All five JVM backends resolved a column's reader from a table maintained in parallel with the
  manifest, and every type outside that table fell through to an untyped accessor — `rs.getObject(col)`
  on the JDBC family, `row.get(col, Object.class)` / `Any::class.java` on the R2DBC pair. The declared
  field type came from the manifest, nothing compared the two, and the result did not compile:
  `incompatible types: Object cannot be converted to WidgetAddress`. Readers now derive from the
  declared type itself, so the two cannot drift. Three defects fell out of the same tables: the R2DBC
  arms matched `LocalDate` before `LocalDateTime` and read every datetime column as a date;
  `kotlin-exposed` called `wasNull()` nowhere, so a SQL NULL in a nullable `Int?` arrived as `0`; and
  all three JDBC backends read a nullable enum as `valueOf(getString(col).toUpperCase())`, an NPE on
  exactly the value the column exists to hold. (#191, #192, #213, #214)
- `java-r2dbc` emitted top-level records, a top-level enum and bare static methods into one
  compilation unit, and closed its `:grouped` row buffer with `});` while `.flatMap(` was still open.
  Neither had ever compiled. (#191)
- TypeScript emitted raw column names into positions that require an identifier. `ts_property_key`
  existed and was correct but only the row-struct emitters used it, so batch-params interface members,
  per-item binds, dot-access row reads and oracledb object-literal keys spliced the name verbatim —
  `first name: string;`, `[item.first name]`, and `row['it's']` closing its own quote. Property
  positions are now quoted; a scalar *parameter* named after a non-identifier column is still broken,
  because quoting is not available in a binding position, and is pinned by a failing-when-fixed test.
  (#215)
- `row_type = "zod"` derived its types from a table maintained beside the manifest, so the two
  disagreed on four of six columns in the same query: `active` was `number` under `interface` and
  `boolean` under `z.infer`, `price` `number` vs `string`, `created_at` `string` vs `Date`. Zod types
  now derive from the resolved TypeScript type, so `z.infer` equals the manifest type by construction.
  Enum variants also went through raw `to_pascal_case` and had their values spliced unescaped —
  `In-active: "in-active",` is not a valid key. (#216)
- `typescript-duckdb` imported `Connection`, which `@duckdb/node-api` does not export, and called
  `stmt.run(args)`, which takes no arguments. Every file this backend has ever produced failed to
  compile. Values now bind through `stmt.bind()`. (#217)
- `typescript-oracledb` bound the driver result to `const result` inside the block where the grouped
  fold declares its own (`Cannot redeclare block-scoped variable`), uppercased row keys
  unconditionally so a quoted lower-case column read as `undefined` with no compile error, and ignored
  `row_type = "zod"` entirely — there was a test certifying that no-op. (#218)
- The postgres.js `:batch` path rewrote `$N` with a raw string replace while every other command path
  used the literal-aware rewriter, so `VALUES ($1, $2, 'lit $1 $2 end')` turned an inert SQL string
  literal into two extra live bindings. It compiled, ran, and stored the wrong text. (#219)
- Six JSON functions were split across arms whose behaviour followed from which arm they landed in
  rather than from their semantics: `jsonb_agg` lost the nested-struct inference `json_agg` got,
  `to_json`/`to_jsonb` over a whole-row reference returned flat `json` and were hardcoded non-nullable
  despite being strict, and `json_strip_nulls` was likewise fixed non-nullable.
- The JSON function table is now derived from `pg_proc.proisstrict` and measured behaviour rather than
  assumption. Four functions had no arm at all, so legal PostgreSQL failed with a hard
  `unknown function` error: `array_to_json`, `json_object`/`jsonb_object`, `jsonb_set`/`jsonb_insert`
  and `jsonb_pretty`. `jsonb_set_lax` reports `proisstrict = f` but still returns NULL for a NULL
  target or path — only its replacement argument is exempt — so it gets its own arm. `json_typeof`,
  `jsonb_typeof` and `json_array_length`/`jsonb_array_length` were unconditionally nullable where the
  database is strict, and now follow their argument.
- A bare MySQL `?` placeholder used as a plain arithmetic operand in the SELECT list (`SELECT age + ?
  AS x FROM users`) was dropped entirely: `infer_expr_type`'s `Expr::Value` arm only resolved a
  placeholder's position via `parse_placeholder`, which parses `$N` but returns `None` for `?`, so the
  occurrence never reached `resolve_placeholder_position` and the generated function signature was
  missing an argument. Separately, `analyze_select` visited `WHERE`/`HAVING` before the projection, so
  a `?` textually first in the SELECT list was numbered *after* one appearing later in `WHERE` —
  `SELECT CAST(? AS CHAR) AS tag, name FROM users WHERE age = ?` bound the WHERE placeholder first.
  Projection is now analyzed before `WHERE`/`HAVING`, and the `Expr::Value` placeholder arm resolves
  through `resolve_placeholder_position` for both `$N` and `?`. (#170)
- **`java-r2dbc` and `kotlin-r2dbc` threw `IllegalArgumentException` on any null argument.** R2DBC's
  `Statement.bind(index, value)` rejects null outright — `bindNull(index, Class<?>)` is the only way
  to send SQL NULL — and both backends emitted `bind` for every parameter regardless of nullability,
  so a nullable parameter failed at the bind call rather than reaching the database. Ordinary
  nullable parameters now route through a generated `bindNullable` helper; a nullable enum gets an
  inline null check instead, because its bind expression calls `.getValue()`/`.value` on the field
  and would throw before any helper could test it. Both PostgreSQL harnesses gained a call that
  passes a real null, which is what makes the regression catchable: reverting the fix now fails them
  with the driver's own "value must not be null". The `Batch` bind sites are untouched and still have
  a separate pre-existing gap — a batch enum parameter binds the raw enum object with no
  `.getValue()`/`.value` call.
- **`java-r2dbc` and `kotlin-r2dbc`'s `:batch` bind sites never got either fix above.** They bound
  every parameter unconditionally (the same `IllegalArgumentException` on a null batch argument that
  ordinary bind sites had) and, for an enum, bound the raw Java/Kotlin enum object instead of its SQL
  spelling (the same "no codec for a user enum type" failure). Both backends' bind-site logic is now
  shared between the ordinary and `:batch` code paths through a `write_r2dbc_bind_for`/`r2dbc_bind_expr_for`
  pair that takes an explicit receiver expression (a loop variable or a batch-params record/data-class
  accessor) instead of always reading the parameter's own field. The PostgreSQL enum placeholder cast
  (`add_pg_enum_casts`) already reached `:batch` SQL before this fix, since it operates on the one `sql`
  local shared by every command shape — that part needed a test, not a fix. Covered by new backend unit
  tests only: the PostgreSQL fixture schema both harnesses build from (`integration_tests/sql/pg/queries/`)
  has no `:batch` query at all, so neither harness can yet exercise this path end to end — still an
  unfalsifiable gate at the integration level until a `:batch` fixture query exists.
- **A misspelled annotation (`@nullible`, `@optionall`, `@nonull`, ...) was captured and silently
  discarded.** Any `-- @<name> <value>` line scythe does not natively recognise is deliberately kept
  as an opaque `CustomAnnotation` — that escape hatch is how consumers layer their own annotation
  vocabulary (`@http`, `@http_auth`, ...) on top of scythe — but nothing ever inspected it, so a
  typo'd override behaved identically to one with no override at all while `scythe generate`,
  `scythe check` and `scythe lint` all reported success. `CustomAnnotation` now carries a
  `suggested_keyword` when the unrecognised name is within edit distance 2 of a known keyword
  (`name`, `returns`, `param`, `nullable`, `nonnull`, `json`, `deprecated`, `group_by`, `optional`),
  for a caller to turn into a warning. Left as a signal rather than a hard parse error: rejecting
  every unrecognised annotation would break the same consumer-defined vocabulary the escape hatch
  exists for. (#152)
- **`scythe migrate` reported every `sqlc.arg`/`sqlc.narg` name as "renamed" while discarding it.**
  It emitted `-- @param {name}`, which `scythe_core::parser` stores as a docs-only `ParamDoc` that
  the analyzer never reads for naming — only the positional `-- @param $N {name}` form becomes a
  `PositionalParamDoc` and actually renames the generated parameter. A migrated
  `sqlc.arg(needle)`/`sqlc.arg(mailbox)` query silently fell back to inferred or `pN` parameter
  names on the very next `scythe generate`, even though `migrate` printed "2 param(s) renamed".
  `migrate` now emits the positional form, with the same sequential numbering it already assigns to
  the placeholder. (#152)
- **Two SQL values of the same enum could collide on the generated variant name and `scythe generate`
  wrote both anyway.** `'gpt-3.5-turbo'` and `'gpt_3_5_turbo'` both sanitize and case-convert to
  `Gpt35Turbo` under `enum_variant_case = "PascalCase"` (Rust, C#, Go, TypeScript); nothing compared
  the rendered variant names before `generate_enum_defs_via_backend` handed them to a backend, so the
  file came out with `pub enum Model { Gpt35Turbo, Gpt35Turbo, }` — `E0428` under a real `rustc`, a
  redeclaration in every other target — while the command exited 0. A new `resolve::check_enum_variant_collisions`
  runs once per enum, the variant counterpart of the existing enum/query-type-name check, and rejects
  the query with `DUPLICATE_ALIAS` before any backend renders it. (#136)

- **Four more PostgreSQL manifests lost a nested aggregate's list-ness on degrade, the same way
  `java-jdbc.toml`'s `json = "String"` collapses `json_agg` down to one opaque string.**
  `elixir-ecto`, `php-amphp`, `typescript-kysely` and `typescript-postgres` now declare `json_array`
  for an array-shaped `json_agg`/`row_to_json` result their backend does not construct into a typed
  struct, each verified against the exact decode path an already-declared sibling manifest relies on:
  `elixir-postgrex`'s Postgrex/Jason pipeline for `elixir-ecto` (both run raw SQL through the same
  Postgrex binary protocol, verified live against PostgreSQL 16); `php-pdo`'s generated
  `json_decode($value, true)` for `php-amphp` (the same call, independently emitted); `typescript-pg`'s
  `pg` auto-parsing for `typescript-kysely`'s PostgreSQL dialect (documented as running over `pg`
  unchanged) and for `typescript-postgres`'s `postgres.js` driver (which parses `json`/`jsonb` the same
  way). Scope, precisely: `catalog_has_nested_aggregates` only infers a nested aggregate for the
  PostgreSQL dialect on a postgresql-family engine — Redshift and DuckDB are excluded by name — so only
  the 19 postgresql-engine manifests can reach this path at all, and after this change 4 of them build a
  real struct, 8 keep the array shape, and 7 still collapse to plain `json` (`csharp-npgsql`,
  `java-jdbc`, `java-r2dbc`, `kotlin-exposed`, `kotlin-jdbc`, `kotlin-r2dbc`, `ruby-pg`). Those 7 map
  `json` to a raw string with no driver- or codegen-level array decoding to point to, so a distinct
  `json_array` marker would carry no real information over `json` itself; `ruby-pg` is the one worth
  revisiting, since the `pg` gem can decode JSON but nothing in the generated code configures it. `json_nested` (a typed struct, not just array-shape) requires a
  backend-side decoder — `generate_nested_struct_def` — that a manifest alone cannot add, so it stays at
  its existing four (`rust-sqlx`, `rust-tokio-postgres`, `go-pgx`, `python-psycopg3`). (#147)

- **A `json_agg`/`row_to_json` column degraded to plain `json` (or `json_array`) on the 15 of 19
  PostgreSQL backends that do not implement `generate_nested_struct_def`, and nothing said so.**
  `degrade_unsupported_nested_structs` rewrote the column's neutral type and `scythe generate` exited 0,
  so a user asking for a structured nested row from, say, `java-jdbc` (`json = "String"`, read back via
  `rs.getString`) got an opaque string with no indication a struct was ever requested. The function now
  also returns one `NestedStructDegradation` per rewritten column — the SQL column name, the struct that
  could not be built, the fallback type it got instead, and the backend — threaded onto
  `GeneratedCode::degraded_nested_structs`. This is a library-side signal only: `scythe-cli` still needs
  to turn each entry into a reported finding (`scythe-codegen` cannot install a subscriber or depend on
  `scythe-cli`/`scythe-lint`). Not a hard error by default — failing every degrading backend outright
  would break working setups. (#147)

- **A bare `?` placeholder or literal `NULL` projected with no `CAST`/comparison/`COALESCE` to borrow a
  type from reached `analyze()`'s `Ok` result typed `neutral_type: "unknown"`, then surfaced two layers
  down as the backend's `INTERNAL_ERROR: unknown neutral type: unknown`** — the part of #170 the
  counting/ordering fix (c288fce1) left open. `analyze()` now rejects the shape with `TYPE_MISMATCH`,
  naming the query and column and suggesting an explicit `CAST`. The rejection is origin-based, not a
  blanket check on `neutral_type == "unknown"`: it only fires on a column whose projected expression is
  itself a bare placeholder/`NULL`, so a UNION arm's `NULL` that a sibling arm resolves, and a
  `jsonb_each`/`json_each` record column (legitimately `"unknown"` — PostgreSQL's `record` pseudo-type
  has no neutral-type representation), are both unaffected. (#170)

- **A UNION with both arms projecting a bare `NULL`, or a bare `NULL`/placeholder projected out of a
  derived table or CTE, still reached codegen as `INTERNAL_ERROR: unknown neutral type: unknown`
  instead of the clean `TYPE_MISMATCH` above.** Two places stripped the `untyped_literal` taint before
  `analyze()`'s final check ever saw it: a UNION arm's widened column was rebuilt with
  `..Default::default()`, always dropping to `false` regardless of whether either side actually
  resolved a type; and a derived table's or CTE's output columns were folded back into scope through a
  constructor that hardcoded `untyped_literal: false`, resetting the flag the moment a column crossed a
  subquery boundary. The UNION case now survives the taint only when *both* arms are untyped — either
  side supplying a real type still clears it, so a `NULL` arm a sibling resolves is unaffected — and
  `ScopeColumn` now carries the flag from an already-analyzed output column through a derived-table/CTE
  boundary via a new `from_analyzed_column` constructor, while a genuine catalog column or a function's
  synthetic result (`jsonb_each` included) is untouched and stays untainted no matter how many subquery
  or UNION layers it passes through. (#170)

- **The Java and Kotlin integration-test generators had no way to notice their per-engine harness
  branches drifting apart.** `java.java.jinja` and `kotlin.kt.jinja` duplicate a whole test program
  per SQL engine, and nothing compared what one branch tests against another — the redshift branches
  quietly ended up with fewer than half the postgresql branch's test functions. A new parity gate
  (`tests/engine_test_parity.rs`) now fails the build when an engine branch is missing a test
  function the postgresql branch of the same template has, unless it is named in the new
  `test-parity-exemptions.txt` ratcheting allowlist with a reason; the allowlist also fails on stale
  entries, so it can only shrink. Separately, `oracle/schema_full.sql` and
  `redshift/schema_pg_compat.sql` are runtime-only schema variants that harness templates apply
  independently of the (possibly different) file `scythe.toml` generated queries from — safe only as
  long as both files agree on table/column shape, which nothing checked; a new
  `tests/schema_variant_consistency.rs` now checks it. (#196, #195)

- **Two queries in one `[[sql]]` block whose `@name` values differed only in case could render the
  same function name into one file, and `generate` exited 0.** `CreateAPIKey` and `CreateApiKey` both
  `snake_case` to `create_api_key`; `check_file_level_type_name_collisions` already caught this shape
  for row/model structs and enums but never compared query function names, and `assemble_body` has no
  dedup pass at all for `query_fn` (unlike the struct/enum lists, it pushes every result's function
  unconditionally), so the collision always reached the output file as two function definitions. The
  check now also compares `fn_name` across every query destined for the same file. (#136)

- **`scythe generate` silently produced different bytes for the same input depending on whether
  `rustfmt` happened to be on `PATH`, and said nothing either way.** `format_rust_code_if_possible`
  piped `rustfmt`'s `stderr` to `/dev/null` and fell back to the unformatted code on a failed spawn,
  a non-zero exit, or a broken pipe, all indistinguishably. A missing `rustfmt` is now reported as a
  warning (and still never fails the run — a missing toolchain says nothing about whether the
  generated code is correct); `rustfmt` spawning and then rejecting the input is reported with its
  own stderr and, since Rust has no other tool-based validator, now counts as a `--validate-output`
  finding the same way every other backend's real-compiler check already does. (#167)
- **A misspelled annotation still reported success — nothing consumed the `suggested_keyword` signal
  #152 added to `CustomAnnotation`.** A typo like `@nullible` parsed clean, analyzed clean, and
  `scythe generate`/`check`/`lint` all exited 0 while the nullability override it named silently
  never took effect. New rule `SC-PARSE03` (`misspelled-annotation`) fires when
  `suggested_keyword` is set, naming both the annotation as written and the suggested keyword (e.g.
  `@nullible` → did you mean `@nullable`?). `Warn` by default, not `Error`: the same escape hatch
  the signal rides on is a deliberate extension point with legitimate shipping usage (`@http`,
  `@http_auth`), and `suggested_keyword` is a heuristic, not proof the annotation is wrong. Lives in
  `default_registry` rather than `parse_registry` (unlike `SC-PARSE01`/`SC-PARSE02`): it has a real,
  already-analyzed `LintContext` to inspect, so it needs no additional `scythe check` wiring beyond
  registration. The default registry now holds 59 built-in rules, up from 58. (#152, #167)
- **`scythe migrate` parsed sqlc's top-level `plugins:` array and each `gen.<lang>.package` field
  and discarded both with no diagnostic.** Neither has a `scythe.toml` equivalent — scythe has no
  wasm/process plugin system to receive `plugins:`, and no backend supports overriding the
  generated-code package/module name (every scythe Go file hardcodes `package queries`) — so there
  is no config key `migrate` could fill in for either. Both are now a `warning:` on stderr naming
  what was dropped, rather than silence. Left as warnings, not `invalid_config` errors like an
  unsupported `gen.<lang>` target: a hard error on the mere presence of `plugins:` would fail
  ordinary, fully-convertible v2 configs that declare it only to satisfy sqlc's own plugin
  resolution alongside an otherwise-unremarkable `gen.go` block. (#152)
- **`scythe-backend`'s type tests ran against a stale private copy of the manifests, not what
  scythe actually ships.** `crates/scythe-backend/test-manifests/{rust-sqlx,rust-tokio-postgres}.toml`
  had drifted from `crates/scythe-codegen/manifests/`: the private copies were missing
  `json_nested`, `sanitize_field_names` and the ~50-entry `reserved` keyword list entirely, and the
  tokio-postgres copy declared `range = "String"` where the shipped manifest declares
  `PgRange<{T}>`. Worse, a test asserted that stale `"String"` value directly, so it wasn't merely
  blind to drift — it actively pinned the bug, and would have broken the moment someone pointed it
  at the real file. `4ef83676` had already proven `PgRange<{T}>` correct by compiling the emitted
  wrapper with `rustc`. The private copies are deleted; both `types.rs` and `manifest.rs` tests now
  `include_str!` the manifests `scythe-codegen` ships, and assertions cover `reserved`,
  `sanitize_field_names`, `json_nested` and the corrected `range` value. (#157)

- **`scythe-conformance` never checked that a fixture's `expected.query.columns` matched what the
  analyzer actually produced for `query_sql`.** The four nullability assertions only ever iterate
  `analyzed.columns`, so a declared column absent from that list — a rename, a dropped `SELECT`
  item, a typo — was never fed into any of them: not a failure, not a skip, just silently never
  examined, even though every row still named it. `crate::runner::evaluate_fixture` now rejects a
  declared column the analyzer produced no match for, via a new
  `RunnerError::DeclaredColumnNotAnalyzed`. (#160)

- **A typo in a live-fixture's `live` block, a run, a row expectation, or an `engine_expectations`
  entry parsed clean and silently dropped the whole thing.** `LiveBlock`, `Run`, `RowExpectation`
  and `EngineExpectation` had no `#[serde(deny_unknown_fields)]`, and `null_together` /
  `engine_expectations` are `#[serde(default)]`, so a misspelled key evaporated instead of failing
  to parse. All four now reject unknown fields. (#160)

- **`DIVERGENCES.toml`'s `engine` field was a bare, unvalidated `String`.** A typo'd engine name
  (e.g. `"postgres"` instead of `"postgresql"`) loaded successfully and then matched no `Verdict`,
  forever, with no diagnostic — the entry would sit in the registry looking active while
  suppressing nothing. `DivergenceEntry::engine` is now typed as `Engine`, so an unrecognized
  engine name fails to deserialize instead. (#160)

- **The three unit tests in `scythe-conformance/src/executors/mssql.rs` ran in no CI job at all.**
  `ci.yml`'s `test` job runs `cargo test --workspace` with this crate's default (empty) feature
  set, which never compiles the `mssql`-gated module; `nullability-conformance.yml`'s mssql job
  passes `--test live`, which restricts `cargo test` to that one integration binary and excludes
  lib unit tests. `ci.yml` now runs `cargo test -p scythe-conformance --features mssql --lib` as
  its own step, on every push and pull request. (#160)

### Changed

- **Six of the surviving `range` mappings named a type their driver does not produce, and are
  corrected; a seventh is removed.** Verified by running each real client against a live PostgreSQL
  instance rather than by reading the manifests. `csharp-npgsql` said `string`, but `GetString`
  throws `InvalidCastException` — now `NpgsqlTypes.NpgsqlRange<{T}>`. `go-pgx` said `string`, but
  pgx v5 refuses to scan a range into `*string` at all — now `pgtype.Range[{T}]`. Both Elixir
  manifests said `String.t()` where Postgrex returns `%Postgrex.Range{}` and rejects a plain string
  as a bind parameter. Both Python manifests said `tuple[{T}, {T}]`, and neither driver returns a
  tuple; they now name `asyncpg.Range[{T}]` and `psycopg.types.range.Range[{T}]` respectively,
  which are genuinely different classes, so the family spelling legitimately diverges.
  `rust-tokio-postgres` has no usable mapping — `postgres-types` excludes every range OID from
  `FromSql for String` and ships no range decoder — so its declaration is removed and recorded as a
  capability exception that fails the gate if anyone re-adds one without justification. Any query
  selecting a range column on these backends generated code that did not work; it now does, but the
  host type it names has changed. (#190)

- **The `range` container is now declared only on PostgreSQL manifests — 84 declarations become 19.**
  `range` was mapped in 84 of 102 manifests in seven mutually incompatible spellings, and nothing
  asserted anything about it. Presence tracked no engine capability in either direction: it was
  declared for MySQL, MariaDB, SQLite, MSSQL, Oracle, DuckDB and Redshift, none of which has a
  PostgreSQL-style range column type, and omitted from manifests whose siblings declared it. The
  spellings contradicted each other inside single language families and, in two cases, inside one
  file — `python-asyncpg` said `tuple[{T}, {T}]` while `python-asyncpg.redshift` said `str`;
  `elixir-postgrex` said `string()`, which is not the Elixir typespec for a binary at all. Dropping
  the key on an engine with no range type is a degradation only in the sense that a query can no
  longer silently resolve `range<T>` to a wrong host type there — it now falls through the unknown-
  container path like any other unmapped container. `range_container_consistency.rs` gates presence
  against engine and spelling against each family's own `string` scalar, in both directions. (#190)
- **`scythe fmt --check` exits 2 rather than 1 when files need formatting.** #212 reserves exit 1 for
  operational failure — an unreadable file, an invalid config — and a distinct code for "the thing
  you asked about is not satisfied", which is what `lint` and `check` already do. `fmt --check` used
  a plain error for both, so a CI step could not tell a formatting difference from a broken run.
  Scripts branching on exit 1 from `fmt --check` need updating.
- **Breaking (`elixir-ecto`): the backend emits Ecto instead of a Postgrex clone.** Generated
  functions take a `repo` rather than a `conn`, specs change from `Postgrex.conn()` to
  `Ecto.Repo.t()`, queries run through `Ecto.Adapters.SQL.query(repo, sql, args, [])`, and `:batch`
  uses `repo.transaction/1` with `repo.rollback/1`. Struct definitions also move to top level instead
  of nesting under `Scythe.Queries.*`. A backend named after Ecto that generated raw Postgrex calls
  was misnamed rather than merely limited. Every caller of a generated `elixir-ecto` function must
  now pass a repo module. (#202)
- The PHP backends now render a type twice: the native position (property, parameter, return) keeps
  the bare `array` PHP's syntax requires, and `@var`/`@param` docblocks get `array<T>` back. A bare
  `array` is `array<mixed, mixed>` to PHPStan, so the fix that made the output parse cost every array
  column and every `= ANY(...)` parameter its element type at level 9. Manifests gained an optional
  `[types.docblock_containers]` table, which falls back per container name to `[types.containers]`;
  only the nine `php-*.toml` manifests declare it, and every other language's output is byte-identical.
  Measured on the torture schema at PHPStan level 9: 15 findings to 9 (php-pdo), 24 to 18 (php-amphp),
  all six removed being `missingType.iterableValue`.
- Dependency pins for `integration_tests/**` are managed by Renovate against the jinja templates in
  `tools/integration-test-generator/templates/`, which is where they actually live. Dependabot cannot
  target generated files, so its PRs against them were dead on arrival. (#115)
- `snowflake-jdbc` is unified on 4.0.2 across both JVM templates, which previously disagreed.
- **The JVM backends have a real array reader, and array columns are `List<T>` again.** An earlier
  revision of this release degraded the JVM manifests to declare array columns as `String`, because
  no JVM backend could read one and `int[]`/`bool[]` additionally rendered `java.util.List<int>`,
  which is not valid Java. That entry said the degradation was not the destination; the reader now
  exists, so `array` maps to a boxed `List<T>` and the `String` fallback is gone. Regenerated JVM
  output changes shape for every array column. (#192)
- `scythe lint` and `scythe fmt` build one sqruff linter per `[[sql]]` block instead of one per file.
  Construction compiles the dialect's lexer, so a run over N files paid N+1 constructions where one
  suffices; measured on 200 single-query files in one block, `scythe lint` goes from 0.547s to 0.047s.
  Construction is also validation, which moves an invalid `[lint.sqruff]` table from "error against
  whichever file was read first" to an error about the config itself. (#130)

### Removed

- **Breaking (`scythe-codegen`)**: removed the public `generate_from_catalog` stub. It ignored its
  argument and always returned `Ok(GeneratedCode::default())`, so a caller could not distinguish
  "nothing to generate" from "this function does nothing" — reporting success while doing nothing is
  worse than not existing. It had no caller besides its own tautological test, which asserted the
  stub's behavior matched the stub's behavior and could never fail. If catalog-level codegen is
  implemented later it should land as a real implementation, not a reserved name. (#132)
- **Breaking (`scythe-backend`)**: removed `BackendRenderer`, its jinja fixtures, and the
  `BackendError::TemplateError` variant, along with the crate's `minijinja` dependency. Code
  generation is done by the per-language emitters in `scythe-codegen`; the template renderer was a
  parallel mechanism with no production caller, so it read as a supported extension point that did
  not exist. Breaking only for a caller matching directly on that error variant.
- Four `r2dbc` manifests for engines the r2dbc backends never accepted. They were unreachable.
- **Breaking (`scythe-lint`)**: removed the free functions `sqruff_adapter::validate_config`,
  `lint_sql`, `lint_and_fix_sql` and `format_sql`. Each built a `SqruffLinter` per call, and building
  one compiles the dialect's lexer — the cost that dominated `scythe lint` until #130 hoisted
  construction out of the per-file loop. Leaving them in left a second way to do the same thing where
  the obvious use (a loop over files) silently reintroduced that cost. Use `SqruffLinter::for_linting`
  (returns `None` for `[lint.sqruff] enabled = false`) with `lint` / `lint_and_fix`, or
  `SqruffLinter::new` with `format`, building one linter per run instead of per file;
  `validate_config` is `for_linting` with the linter discarded, so keep the linter. None were
  re-exported from the crate root, so only a caller naming `scythe_lint::sqruff_adapter::` directly is
  affected. (#130)

## [0.14.0] - 2026-08-09

This release checks scythe's output against something other than scythe. Nullability inference is
measured against what live database engines actually return across all six of them. Generated files
now record the schema they came from, and `scythe check` can diff your DDL against the database the
code will actually run against. A Snowflake backend that had never executed anywhere runs in CI for
the first time.

Three of those checks found real bugs the model-only tests could not: Oracle returns NULL for an
empty string literal, `typescript-duckdb` had been reading rows positionally while indexing them by
name, and `typescript-oracledb` cast nullable columns to their non-null type. All three are fixed
below.

**Upgrading**: `scythe check` now exits `2` for findings and `1` for operational failures, so a CI
script keying on `1` needs updating. Unrecognized options on any `[[sql.gen]]` target — not just
TypeScript — are now an error rather than silently ignored. Identifiers derived from names with
consecutive capitals change spelling (`CreateAPIKeyRow` becomes `CreateApiKeyRow`). And every
generated file gains a provenance header, so the first regeneration after upgrading touches every
artifact. See **Changed** for the full list.

### Added

- A per-target manifest override: `manifest = "..."` on a `[[sql.gen]]` target names a **partial**
  manifest merged over the backend's compiled-in one, so a project can retarget a few type mappings,
  naming fields or import rules without vendoring a whole manifest. The path resolves against the
  directory containing `scythe.toml` — the same rule every other path in the config follows since
  0.13.0 — so generated output does not depend on where the command was run. The override is keyed
  per target rather than per backend name: `rust-sqlx` covers five engines and `java-jdbc` nine,
  each with its own type mappings, and a `[[sql.gen]]` target inherits its engine from the enclosing
  `[[sql]]` block, so two targets naming the same backend under different engines each get their own
  file. `[types.scalars]` and `[types.containers]` may only replace mappings the backend already
  defines — neutral type names are a fixed vocabulary, so a key outside it is a typo, and the error
  suggests the near miss; `[imports.rules]` does accept new keys, because retargeting a scalar
  requires an import rule keyed on the new type's prefix. There is no `[backend]` section: manifest
  selection stays a pure function of `(backend, engine)`. Every failure — unknown section, unknown
  key, missing file — fails `scythe generate` naming the backend, the resolved absolute path and the
  offending key, and nothing falls back to the compiled-in manifest silently
  ([#82](https://github.com/Goldziher/scythe/issues/82))
- A live nullability conformance suite (`scythe-conformance`), a dev-only workspace member that
  compares inferred nullability against what engines actually return rather than against scythe's
  own model. Per (fixture, engine, column) it holds three facts side by side: the analyzer's
  verdict, whether the generated code actually *renders* the column as optional (parsed out of the
  resolved type against the backend manifest, deliberately not copied from the analyzer, so the two
  can genuinely disagree), and the engine's observed per-row nullness from a real query run. Four
  assertions relate them: fidelity (analyzer and generated code agree), soundness (an observed NULL
  implies the generated code renders the column optional), anti-vacuity (a column called nullable
  must be demonstrated NULL by some run, or the suite is satisfied by marking everything nullable),
  and join-group coherence (columns widened by the same outer join go NULL together). Accepted
  over-pessimism — the analyzer is stricter than an engine turns out to be — goes in a capped
  registry with a tracking issue per entry, and an entry that stops reproducing fails the build, so
  fixing the gap forces deleting the entry that excused it. A soundness failure is never
  suppressible by any registry entry. The crate is unpublished, has no CLI surface, and nothing in
  `scythe generate` touches it
- Live drivers in that suite for all six engines — PostgreSQL, MySQL, MariaDB, SQLite, SQL Server and
  Oracle — each behind its own Cargo feature plus a `live-tests` gate, with one CI job per engine. No
  driver is linked by default, so `cargo test --workspace` exercises the pure comparison logic
  without a container. Selecting an engine whose feature was not compiled in is a hard error naming
  the feature to enable, never a silent skip. Each engine's isolation is its own problem: SQL Server
  gets a fresh database per connection, because T-SQL's default schema belongs to the database
  principal rather than the session and `USE` does not survive tiberius routing statements through
  `sp_executesql`, so tables would otherwise land in `master`; Oracle gets a user per connection,
  because in Oracle a schema is a user. Fixtures are now analyzed under their own engine's dialect
  rather than PostgreSQL's, which is what made the Oracle empty-string bug below observable
  ([#71](https://github.com/Goldziher/scythe/issues/71))
- **A provenance header in every generated file**, recording the scythe version, backend, engine, a
  fingerprint of the schema and a fingerprint of the query set the file was generated from:

  ```text
  // scythe:provenance v=0.14.0 backend=go-pgx engine=postgresql schema=sch1:2e813606acee8b51 queries=q1:9c4e1f77a0b3d582
  ```

  The comment token follows the target language (`#` for Python, Ruby and Elixir), and where a
  language requires particular first bytes the header goes second — after `<?php`, after Ruby's
  `# frozen_string_literal: true`. Python's variant carries a trailing `# noqa: E501`, since the line
  exceeds ruff's default 88-column limit and would otherwise fail `ruff check` on line 1 of every
  generated Python file. Ruby's `queries.rbs` signature file gets one too.

  The schema fingerprint is a SHA-256 over a canonical rendering of the *resolved* catalog — tables,
  columns, enums, composites, domains, dialect — rather than over DDL text, so reformatting a
  migration or reordering statements does not move it while a real schema change does. It excludes
  column defaults (free-form AST text that churns on dependency bumps) and scythe's own version,
  which would otherwise report every artifact as drifted on every release.

  The query fingerprint covers the *analyzed* query set — each query's name, command, parameter names
  and types, and resolved column names, types and nullability — rather than the SQL text, so
  reformatting a `.sql` file or editing a comment does not report drift while a change that moves a
  generated signature does. Parameter names participate because every backend emits them as the
  generated function's argument names: swapping `WHERE name = $1` for `WHERE email = $1` leaves both
  parameters typed `string` but rewrites the signature from `name: &str` to `email: &str`, breaking
  every caller. Schema drift and query drift are reported as distinct findings, `SC-PRV01` and
  `SC-PRV08`.

  Generated code is only as correct as the schema snapshot scythe read, and nothing in the artifact
  recorded which snapshot that was. Code generated against a drifted local schema compiles, reviews
  as an ordinary diff, and meets a different migration state in production. Raised by **Mads
  Hansen**.

  `scythe check` verifies it through seven rules: `SC-PRV01` schema drift, `SC-PRV03` backend drift
  and `SC-PRV04` engine drift as errors; `SC-PRV02` scythe-version drift, `SC-PRV05` missing header,
  `SC-PRV06` malformed header and `SC-PRV07` unverifiable header as warnings. They are ordinary
  registry rules, so `[lint.rules]` and `[lint.categories]` can downgrade or disable any of them. A
  scythe upgrade alone is a warning by design — upgrading the tool must never fail a consumer's CI
  before they have had a chance to regenerate. A missing artifact produces no finding at all, since
  the default `.gitignore` excludes `**/generated/`.

  It answers "was this generated from this schema?", not "from these queries?" — editing a query file
  without touching the schema produces no mismatch
  ([#68](https://github.com/Goldziher/scythe/issues/68))
- **`scythe check --database-url` now also diffs your DDL against the live database.** PostgreSQL
  only; blocks on other engines are skipped with a warning naming the block. Seven `SC-DRF` rules
  cover tables and columns missing from either side, type mismatches, nullability mismatches and enum
  value mismatches — all errors except `SC-DRF02`, a table present in the database but not in your
  DDL, which is a warning because every real database has a `schema_migrations` table scythe knows
  nothing about.

  `SC-DRF06` is the rule that justifies the feature. Query verification cannot check nullability:
  preparing a statement makes PostgreSQL report type OIDs and nothing about NULL-ness. Reading
  `pg_attribute.attnotnull` is the only way scythe can tell you a `NOT NULL` in your DDL is not true
  in production, where the generated non-optional field fails to decode the first NULL row it meets.

  The catalog is read from `pg_catalog`, not `information_schema`, which reports `USER-DEFINED` for
  every enum column and never names the type — the enum and type-mismatch rules would be undetectable
  through it. Type comparison is exact equality rather than the tolerant predicate query verification
  uses, which forgives string widening and so reported nothing when a `text` column became `uuid`.
  Types neither side can express in scythe's neutral vocabulary are skipped rather than reported as
  mismatches. Views and materialized views are excluded from the nullability check, since PostgreSQL
  stores `attnotnull = false` for every view column.

  Opt-in via the flag: with no `--database-url` nothing connects, and unlike `scythe inspect`, `check`
  never falls back to `$DATABASE_URL` — it cannot start requiring a database because that variable
  happens to be set, which is what keeps it usable in a pre-commit hook.

  This is the cheaper intermediate the issue proposes, not its headline `schema_source = "execute"`
  design: scythe still builds its catalog by parsing DDL and does not execute your migrations against
  an ephemeral database, so DDL that only a real engine can resolve is still out of reach. Raised by
  **u/Character-Forever-91** ([#79](https://github.com/Goldziher/scythe/issues/79))
- **Nested struct types inferred from `json_agg(alias.*)` and `row_to_json(alias.*)`.** A column that
  aggregates a whole relation now resolves to a generated struct with that relation's fields instead
  of an opaque JSON scalar. PostgreSQL and CockroachDB only, and only on `rust-sqlx`,
  `rust-tokio-postgres`, `go-pgx` and `python-psycopg3` — every other backend degrades to exactly the
  plain `json` mapping it produced before, including on Redshift, where `json_agg` does not exist.

  Element nullability is modelled on the element, not the fields. `json_agg` over a LEFT JOIN emits a
  JSON `null` element, never an object of null fields, so an inner join yields
  `Vec<GetUserOrdersRowOrders>` and an outer join `Vec<Option<GetUserOrdersOuterRowOrders>>`.
  Widening the fields instead would model a value PostgreSQL never produces while leaving the type
  unable to hold the one it does.

  JSON keys are the raw SQL column names, so a quoted `"createdAt"` column gets `#[serde(rename)]` in
  Rust, a `json:"createdAt"` struct tag in Go, and an explicit `_from_json` classmethod in Python —
  `Cls(**item)` would pass `createdAt` as an unexpected keyword argument. Enums reachable only
  through a nested struct are emitted with per-variant renames, since the driver's own
  `rename_all` tells serde nothing.

  `jsonb_agg` is deliberately not covered, nor is `json_agg` over a scalar or a bare `*`. Two queries
  in one file deriving the same struct name deduplicate if their shapes match and are a hard error
  naming both if they do not. Your own `@json` annotations are untouched
  ([#78](https://github.com/Goldziher/scythe/issues/78))
- **A `field_case` option** on a `[[sql.gen]]` target, accepting `snake_case` (the default) or
  `camelCase`, honored by the 11 TypeScript backends and by `java-jdbc`, `java-r2dbc`, `kotlin-jdbc`,
  `kotlin-r2dbc` and `kotlin-exposed`. It renames generated field and parameter names only; every
  backend still reads the driver row by the raw SQL column name, so the rename cannot break decoding.

  On TypeScript the naive version of this would ship a type that lies: 10 of the 11 backends return
  the driver's row through a blind `rows[0] as StructName` cast, so renaming the declared field alone
  type-checks green and returns `undefined` for every field at runtime — `tsc` certifies the bug.
  Under `camelCase` the function body therefore reconstructs the row field by field, reading raw keys
  and writing renamed ones ([#87](https://github.com/Goldziher/scythe/issues/87))
- **Four JSDoc `javascript-*` backends**: `javascript-pg`, `javascript-postgres`,
  `javascript-mysql2` and `javascript-better-sqlite3`. They emit plain ESM `.js` carrying its types
  entirely in JSDoc comments — `@typedef`/`@property` for row types, `@param`/`@returns` for
  functions — with no driver import statement, referencing driver types inline as
  `import("pg").PoolClient`. Nullability is always `T | null`, never the optional-property form.
  These are an emit mode on the existing TypeScript backends rather than new manifests, so the
  manifest count is unchanged. `row_type = "zod"`, `outer_join_unions` and `field_case = "camelCase"`
  are rejected with an error naming the TypeScript backend to use instead: each needs syntax a plain
  `.js` file cannot carry. Output is validated in CI with real `node --check` and
  `tsc --checkJs --strict` ([#81](https://github.com/Goldziher/scythe/issues/81))
- `--exit-zero` on `scythe check`, matching the flag `audit` and `inspect` already had
- **A `queries=` fingerprint in the provenance header**, covering the analyzed query set alongside
  the schema. The schema fingerprint said nothing about the `.sql` files, so editing a query and
  forgetting to regenerate left an artifact that `scythe check` called clean. Computed over each
  query's name, command, parameter names and types, and resolved column names, types and
  nullability — not the SQL text — so reformatting a query or editing a comment stays silent while a
  change that moves a generated signature does not. Parameter names participate because every
  backend emits them as the generated function's argument name: swapping `WHERE name = $1` for
  `WHERE email = $1` leaves both typed `string` but rewrites the signature from `name: &str` to
  `email: &str`, breaking every caller. Reported as `SC-PRV08` (`query-drift`, Error), distinct from
  `SC-PRV01`, so a drift report names which of the two moved. An artifact whose header predates this
  field is not reported as malformed ([#94](https://github.com/Goldziher/scythe/issues/94))
- **`ErrorCode::InvalidConfig`**, so a mistake in `scythe.toml` no longer surfaces under
  `INTERNAL_ERROR` and read as a scythe bug rather than something the user can fix. `ErrorCode` is
  now `#[non_exhaustive]`, so adding a future variant is no longer a breaking change ([#102](https://github.com/Goldziher/scythe/issues/102))
- Live nullability coverage for seven more rules: `MAX`/`AVG` over an empty set, `NULLIF` with equal
  operands, `CASE` with no `ELSE`, a scalar subquery matching no row, `RIGHT JOIN` and `FULL JOIN`.
  Each is asserted against real engines rather than against the analyzer's own model. `FULL JOIN`
  joins users to tags rather than users to orders, because the foreign key on `orders.user_id` means
  no order can ever be unmatched and the join would degenerate to a `LEFT JOIN` — proving half the
  rule while appearing to prove all of it. It is scoped away from MySQL and MariaDB, which parse
  `FULL` as a table alias and reject the query ([#71](https://github.com/Goldziher/scythe/issues/71))

### Changed

- **The README is a front page again, and its code is checked.** It was 412 lines, 227 of them ten
  hand-written samples of "generated" code that no tool validated — and five of the ten were wrong,
  including a Go block still showing pre-0.14.0 field casing and typing `NUMERIC` as `*string`. It
  now carries one Rust sample copied verbatim from committed generated output, and `README.md` is
  in `snippet-runner`'s reference set so CI compiles it. The feature list and the language/database
  matrix moved to the docs pages that own them.
- **The documentation was audited against the source and corrected.** Seven claims contradicted the
  implementation: the unknown-option rule was described as TypeScript-only; `[lint.sqruff] enabled`
  was documented as a working toggle when nothing reads it; `[lint.sqruff.rules]` was documented as
  the opposite of the allowlist it actually builds; `--dialect` on `lint`/`fmt` was described as
  unset; the crate table omitted `audit` and `inspect`; `scythe fmt` was described as running
  sqruff's full default rule set, when `LT01` is excluded there too; and
  `[sql.gen.python|typescript|go|kotlin]` were supported but undocumented. Per-language backend
  pages replace the combined Java/Kotlin page and the "Other" grab-bag, with the old URLs kept as
  stubs.
- **`llms.txt` generation no longer destroys the code samples.** `minify.collapseCodeBlocks` was
  enabled, which collapses whitespace inside code fences as well as prose — so the abridged file
  rendered the whole site as 258 lines with every sample unparseable. It is off; the changelog and
  Starlight's anchor markup (22% of the corpus between them) are excluded; and `llms.txt` now
  carries the facts a model gets wrong by default, above all that the annotation syntax is not
  sqlc's. Backends, databases and guide are addressable as separate sets.
- **Generated-code tool validation reports a skipped checker as a skip, not a pass.**
  `validate_with_tools` returned `Option<Vec<String>>`, where `None` meant "tool not installed" and
  every call site spelled `if let Some(errors)` — so a checker that was never installed was
  indistinguishable from one that ran and found nothing. In practice 31 of 76 backend tests were
  passing without any tool touching the generated code: 13 because `biome` was installed nowhere,
  and 18 because Java, C#, Elixir and Rust have no validator at all. `validate_python_tools` was the
  worst case, returning `Some([])` when `ruff` was absent. The return type is now `ToolValidation`,
  reporting each checker separately as `Ran`/`Missing`/`Failed`, and CI runs with
  `SCYTHE_VALIDATE_STRICT=1`, where a missing tool fails the build instead of being skipped
  ([#98](https://github.com/Goldziher/scythe/issues/98))
- **Generated code is checked by `poly`**, this repository's linter, rather than by a per-language
  collection of separately-installed binaries. poly bundles its engines in-process -- `oxc` for
  TypeScript, `ruff` for Python, `mago` for PHP -- so one already-required tool replaces `biome`,
  standalone `ruff`, the `python3 -m ast` syntax pass and `php -l`, and CI drops four install steps
  along with the Python, PHP and JDK toolchains it only needed in order to feed them. `node` and
  `tsc --checkJs --strict` remain for the `javascript-*` JSDoc backends, since oxc lints JavaScript
  but does not typecheck JSDoc annotations; `gofmt` and `ruby -c` remain because poly delegates those
  languages rather than bundling them. Kotlin loses its tool validation: poly delegates to `ktlint`,
  and standing up a JVM plus a downloaded jar to lint generated Kotlin is out of proportion to what
  it catches -- `validate_structural` still covers those backends, and an inventory test keeps the
  gap visible. Validation runs against a dedicated `generated-code-poly.toml` passed explicitly,
  because poly resolves config by walking up from the file it is handed and a temporary file finds
  nothing, so what CI enforced would otherwise depend on where the system temp directory sits
- **Unknown `[[sql.gen]]` keys are rejected on every backend**, not just TypeScript. 24 of the 52
  backends had no `apply_options` at all and inherited a permissive default that accepted anything
  ([#103](https://github.com/Goldziher/scythe/issues/103))

- **`scythe check` exits `2` for findings and `1` for operational failures.** It previously exited
  `1` for both, so a CI script could not distinguish "your schema drifted" from "your config file is
  missing". Any script or hook keying on `1` for findings must change to `2`, or use `--exit-zero`
  for an advisory gate. Warnings have never affected the exit code and still do not
- **Unrecognized options on any `[[sql.gen]]` target are now a hard error.** Every backend previously
  inherited the default `apply_options`, which silently discarded any key it did not read —
  `row_typ = "zod"` parsed as valid TOML and did nothing, with no diagnostic. This was fixed for the
  11 TypeScript backends first; the same typo behaving differently depending on target language was
  itself a trap, so the `CodegenBackend` trait default now rejects every key unless a backend
  declares it known, closing the gap for the other 41 backends in one change
  ([#103](https://github.com/Goldziher/scythe/issues/103)). Unknown keys fail generation, with a
  suggestion when the key is within edit distance 2 of a real one. A config carrying a
  forward-compatibility key on any target will fail on upgrade
- **Identifiers derived from names with consecutive capitals change spelling.** PascalCase conversion
  previously returned mixed-case input containing no underscore unchanged, so a query named
  `CreateAPIKey` generated the function `createApiKey` returning the type `CreateAPIKeyRow` — the
  same query, spelled two ways. Both sides now normalize identically: `CreateAPIKeyRow` becomes
  `CreateApiKeyRow`. This affects row, enum and composite type names on every backend, and function
  names on the 16 backends whose manifests use PascalCase function naming (all `csharp-*` and all
  `go-*`). Names that are snake_case, or PascalCase without consecutive capitals, are unaffected
- **Two SQL columns whose names collapse onto one field name are now a hard error.** `SELECT
  "USER_ID", user_id FROM t` is legal SQL and passes the analyzer's case-sensitive duplicate-alias
  check, which runs on raw names before conversion; it previously emitted a struct with two
  identically-named fields. This applies on every backend, including under the default `snake_case`,
  and covers parameters as well as columns
- **The `Auto-generated by scythe. Do not edit.` banner is gone**, replaced by the provenance header,
  which carries the same warning plus the version, backend, engine and schema fingerprint — and which
  `scythe check` verifies rather than merely stating. Removed from 40 of the 52 backends; the Go,
  Kotlin and Elixir backends never emitted it. Go's `// Code generated by scythe. DO NOT EDIT.` line
  is unchanged, since the Go toolchain matches on it. Together with the header, the first
  regeneration after upgrading touches every generated file

### Fixed

- **`[sql.gen.rust] serde` and `derive` failed on three of the four Rust backends.** Both keys are
  documented on the legacy table independently of `target`, and the CLI puts them into the options
  map whichever backend was selected — but only `rust-tokio-postgres` recognized them.
  `rust-sqlx` accepted `structs_only` alone, and `rust-tiberius` and `rust-sibyl` declared no
  options at all, so the reject-by-default trait default turned the documented config into
  `unknown option 'serde'`. All four now accept both keys. Emitted output is unchanged when neither
  is set.
- **`scythe audit --list-rules` under-reported the rule set by two.** It printed 56 rules against a
  registry of 58, and `--explain SC-A02` reported no such rule. Both built their catalog from the
  active-rule set, which drops anything resolving to `off` — correct for deciding what runs, wrong
  for a catalog. `SC-A02` and `SC-C01` are off by default but are registered rules a user can
  enable, and they now appear with their `off` severity. What actually fires is unchanged.
- **The schema fingerprint could report drift that was not real, and miss a change that was.**
  Schema-qualifier stripping was gated on PostgreSQL although `Catalog::get_table` is dialect-blind,
  and it stripped only `public.` where `get_table` strips any prefix, so `myschema.users` and
  `users` diverged. Enum values were emitted unescaped, so `ENUM ('a|b')` and `ENUM ('a','b')`
  produced an identical canonical line, and a value containing a tab or newline could forge an
  entire extra record. `CREATE DOMAIN` was absent from the canonical form. The escaping scheme
  escapes only when a delimiter is actually present, so every fingerprint in the corpus is unchanged
  and `FINGERPRINT_ALGORITHM_TAG` is deliberately not bumped — bumping it would hand every user a
  spurious drift report on upgrade. Eight fixture fingerprints are now pinned to their released
  values ([#91](https://github.com/Goldziher/scythe/issues/91))
- **`scythe migrate` wrote configs that could not generate.** A stock sqlc-for-Go config produced
  `backend = "go-go"`, since the language and target were concatenated unconditionally. Kotlin was
  worse: it had no field in the legacy config at all, so a migrated Kotlin project silently emitted
  `rust-sqlx` output. This is the on-ramp for every sqlc user ([#97](https://github.com/Goldziher/scythe/issues/97))
- **Generated Go failed to compile against a schema with no temporal or decimal column**, because
  the import block was emitted unconditionally across `go-pgx`, `go-godror` and `go-gosnowflake`.
  `gofmt -e` parses but does not typecheck, so it could never have caught an unused import
  ([#100](https://github.com/Goldziher/scythe/issues/100))
- **`ruby-sqlite3` and `ruby-tiny-tds` emitted an `.rbs` signature contradicting the `.rb` beside
  it**, because the RBS generator hardcoded the `json` type instead of following the manifest.
  Manifest scalars are Ruby *doc* names rather than RBS types, so this needed a translation table,
  not a passthrough ([#101](https://github.com/Goldziher/scythe/issues/101))
- **`WITH t(a, b) AS (...)` ignored the column alias list.** A CTE's explicit column names were never
  applied to the analyzed scope, so the outer query could not reference them: `WITH t(a, b) AS
  (SELECT 1, 2) SELECT a, b FROM t` failed with "column a does not exist", because a body projection
  carrying no names of its own labels its columns `unknown`. The alias list is now applied at all
  three registration points -- the recursive anchor's seed, the widened recursive union shape, and
  the plain fall-through path -- and an alias count that disagrees with the body's column count is
  rejected the way PostgreSQL rejects it, rather than being matched positionally into mislabelled
  columns. Contributed by **Znie** ([#107](https://github.com/Goldziher/scythe/pull/107))
- **`LEAD`/`LAG` were always inferred nullable**, even when both the argument and the three-argument
  default are non-null. `IGNORE NULLS` bails out, since it can return NULL regardless ([#89](https://github.com/Goldziher/scythe/issues/89))
- `typescript-kysely` output now carries a note recording that it requires `CamelCasePlugin`
  ([#96](https://github.com/Goldziher/scythe/issues/96))
- The grouped-fold row reads in `typescript-pg` and `typescript-mysql2` are cast in TypeScript mode,
  matching every other read site. The two `js_mode` sites stay uncast, since `as T` is not valid
  JavaScript ([#95](https://github.com/Goldziher/scythe/issues/95))

- **`csharp-snowflake` generated parameter bindings that Snowflake rejects.** Generated code named
  each positional binding `p1`, `p2`, `p3`, but Snowflake's REST protocol keys `?` placeholders by
  bare ordinal, so the server read them as *named* bindings and the query failed. Bindings are now
  named `"1"`, `"2"`, `"3"`. The backend had shipped since 0.6.0 without ever running anywhere: it
  was held out of the Snowflake integration job on the diagnosis that fakesnow's binding-name
  heuristic was at fault, and 0.12.0 recorded that as a fakesnow limitation rather than a codegen
  one. The diagnosis was backwards — fakesnow was right to reject `p1`, and real Snowflake would
  have rejected it too. The backend now runs against the shared fakesnow server in CI
- **`scythe migrate` silently converted nothing when the project directory contained a glob
  metacharacter.** The pattern used to find `.sql` query files was built by joining the base
  directory onto the `queries` entry, and the "is this already a glob, or a bare directory needing
  `/*.sql`" decision was then made on the *joined* string. Neither step escaped the base directory,
  so a project in a directory named e.g. `a[b]` had its `[b]` compiled as a glob character class,
  matched no files, and reported `Migration complete: 0 file(s) converted` instead of converting
  anything — the same silent-zero failure mode #84 fixed for `generate`/`check`/`lint`/`audit`/`fmt`
  in 0.13.0. The base directory is now escaped with `glob::Pattern::escape` and joined with `/` on
  every platform, and the directory-vs-glob decision is made on the raw pattern, never on the string
  after the base directory has been prefixed onto it
  ([#88](https://github.com/Goldziher/scythe/issues/88))
- `task version:check` asserted that every crate's own version matched `scythe-cli`'s, including
  crates marked `publish = false`. An unpublished crate never reaches crates.io, so its version
  carries no meaning and `version:sync` deliberately leaves it alone — which made the two steps
  contradict each other, with no version that could satisfy both. Unpublished crates are now exempt
  from the own-version check; their inter-crate pins are still checked
- **Oracle's empty string literal is NULL, and the analyzer did not know it.** Oracle is alone in
  treating `''` as NULL, so `SELECT COALESCE(email, '') AS email_or_empty` was typed non-optional —
  `String` rather than `Option<String>` — and the driver could not decode the first row where Oracle
  returned NULL. The literal now carries the right nullability under the Oracle dialect, which
  propagates through `COALESCE`, `CASE ... ELSE ''` and concatenation. The other five dialects are
  unaffected. `NVL` is not covered, though it was already optional by a different route. Found by the
  live Oracle conformance leg; a model-only fixture could never have caught it, since it compares the
  analyzer against the same model it is built from
- **`typescript-duckdb` read every row positionally while indexing it by name.** The generated code
  called `getRows()`, which returns positional arrays, then read fields by property name — so every
  field came back `undefined` at runtime, with no `tsc` error because the row cast is unchecked. It
  now calls `getRowObjects()`. Present since the backend shipped in 0.6.0; there is no
  `typescript-duckdb` integration project, which is why nothing caught it
- **`typescript-oracledb` cast nullable columns to their non-null type.** Three sites — both read
  paths and the `RETURNING` out-binds path — cast to the column's base type while the declared
  interface said `| null`, so a null column was typed as though it could never be null
- **The TypeScript discriminated-union row type omitted some columns entirely.** With
  `outer_join_unions = true`, a column belonging to a join group that carries no discriminant — one
  where every projected column was already nullable in the schema — matched neither the base-field
  loop nor any union variant, so it was declared nowhere. A query selecting five columns produced a
  row type declaring three. The Zod form of the same function had the identical defect, despite its
  contract that the two shapes cannot drift apart
- **Provenance verification could discard every lint finding.** A target whose backend and engine
  pair failed to construct — a config with no `[[sql.gen]]` block synthesizes a `rust-sqlx` target,
  which does not support every engine `check` accepts — aborted the run before findings were emitted,
  so `check` exited with an error and an empty SARIF report while real findings existed. Verification
  now cannot unwind past emission. Related: the header was compared against the raw backend alias
  from the config rather than the canonical name, so a target written as `sqlx` reported backend
  drift against its own output forever
- **`task version:sync` invalidated every generated artifact.** The provenance header embeds the
  scythe version, so bumping it made all committed artifacts stale and failed the generated-freshness
  gate on the release commit itself — on every future release, not just this one. `version:sync` now
  regenerates after bumping and rewrites the version in documented examples, and CI carries a guard
  comparing every committed header against the workspace version

## [0.13.0] - 2026-08-07

This release makes generation depend on committed inputs rather than on where the command was run
from, and widens distribution to Node and Python.

### Added

- npm and PyPI wrapper packages for the CLI, so Node and Python teams can pin scythe as a dev
  dependency without installing a Rust toolchain. The npm package is
  [`scythe-cli`](https://www.npmjs.com/package/scythe-cli) and the PyPI package is
  [`scythe-sql`](https://pypi.org/project/scythe-sql/); both expose the binary as `scythe`. Each
  resolves the host platform to a release target triple, downloads the matching asset, verifies its
  SHA-256 against the release checksums file, and unpacks it. They are shims over assets the release
  already produced, so the build matrix is unchanged ([#80](https://github.com/Goldziher/scythe/issues/80))
- The two platform gaps are handled deliberately rather than silently. musl Linux has no published
  asset and the gnu binary dies at exec with an opaque loader error, so it fails at install time
  naming the platform. Windows on ARM also has no asset, but the x64 binary runs under emulation, so
  it falls back with a warning rather than blocking a configuration that works
- Both wrappers work behind a corporate proxy and a TLS-intercepting one: they honour `HTTPS_PROXY`,
  `NO_PROXY` and npm's or pip's own proxy settings, and read a CA bundle from `npm_config_cafile` or
  `NODE_EXTRA_CA_CERTS`. The cached binary is written through a temp file and renamed into place, so
  an interrupted install leaves no truncated binary for the next run to trust
- `task version:check` fails on either a crate whose own version disagrees with `scythe-cli`'s or an
  inter-crate pin that does. `version:sync` now runs it, so a partial version bump can no longer
  reach a tag

### Fixed

- **`scythe.toml` paths resolved against the working directory, so `--config` was close to unusable
  from outside the project.** `scythe generate --config /path/to/project/scythe.toml` run from
  anywhere else silently found no schema and no queries, and a `scythe.toml` could not describe its
  own project independently of where it was invoked from. Paths now resolve against the directory
  containing the config file — see Breaking Changes below ([#84](https://github.com/Goldziher/scythe/issues/84))
- **`task generate:all` regenerated with whatever `scythe` was first on `$PATH`.** With an older
  release installed via `cargo install`, it silently rewrote committed output backwards, printed
  `Done.` per backend and exited 0. During the 0.12.0 release this reverted four files from the
  SQLite `int64` fix back to `int32`, and the damage was indistinguishable from legitimate
  regeneration. The task now builds `scythe-cli` from the workspace and invokes it by absolute path,
  matching what CI's freshness job already did ([#85](https://github.com/Goldziher/scythe/issues/85))
- **`task version:sync` silently skipped `scythe-inspect`**, which was absent from both `sed` file
  lists and missing from the second `sed`'s crate alternation. Because `publish_crates` tolerates an
  "already exists" error from crates.io, a release would publish five crates, skip the sixth and
  report success — while the published `scythe-cli` declared a dependency on the *previous*
  `scythe-inspect`, which resolves fine and therefore never surfaces
- Snowflake typed the same underlying storage three different widths depending on spelling. Snowflake
  aliases every integer spelling — `INT`, `INTEGER`, `BIGINT`, `SMALLINT`, `TINYINT` — to
  `NUMBER(38,0)`, but only `BIGINT` resolved to `int64`; `SMALLINT` and `TINYINT` fell through to
  `int16` and `INT`/`INTEGER` to `int32`. `REAL` and `FLOAT4` likewise reported `float32` for what
  Snowflake stores as an 8-byte double. See Breaking Changes
  ([#83](https://github.com/Goldziher/scythe/issues/83))
- `NUMBER(p,s)` with a non-zero scale is now scale-aware. Through the DDL path this was already
  handled upstream by `normalize_data_type`, but the AST path — `CAST` and parameter inference —
  reached the bare `number` arm and typed a decimal as `int64`. `NUMBER(p,0)` and bare `NUMBER` keep
  `int64`
- Types that had no arm at all and fell through as unknown, erroring only later at the backend
  boundary: `INT1`, `HUGEINT`/`UHUGEINT` (DuckDB), `MONEY`/`SMALLMONEY` (MSSQL and PostgreSQL),
  `XML` (MSSQL and PostgreSQL), `BYTEINT` (Snowflake's synonym for `TINYINT`) and
  `GEOGRAPHY`/`GEOMETRY`. The 128-bit DuckDB integers map to `decimal` rather than a silently
  truncating `int64` — no integer neutral type is wide enough. `GEOGRAPHY`/`GEOMETRY` had been
  documented as `string` since the Snowflake page was written, with no code behind it
- **An explicit `NUMBER(p,0)` resolved to `decimal` through the schema path**, because catalog
  normalization rewrote every two-token `NUMBER(p,s)` to `numeric(p,s)` regardless of the scale, so
  a zero scale reached the decimal arm. `NUMBER(38,0)` is exactly what Snowflake's `DESCRIBE TABLE`
  reports for `INT`, so a schema reverse-engineered from a live table typed its keys `decimal` while
  the same table written with `INT` typed them `int64` — the spelling-dependent inconsistency #83
  set out to end, still reachable by a different route. `oracle.md` had documented the correct
  behaviour (`NUMBER(*, 0)` → `int64`) all along ([#86](https://github.com/Goldziher/scythe/issues/86))
- The unit test guarding zero-scale `NUMBER` passed a hand-built string straight to the conversion
  function, which is not the spelling the schema path produces — so it stayed green while real
  schemas resolved the other way. The type-mapping regressions now drive the whole pipeline
- `verify-binstall` never ran on a release re-run, because `release_assets` is *skipped* rather than
  successful when the assets already exist
- The release workflow's "already published" probe against crates.io sent no `User-Agent`, which
  their data-access policy answers with `403`. The check therefore always reported "not published",
  so a re-run replayed the full publish chain and its 30-second inter-crate sleeps
- The documented pre-commit `rev:` pins in the guide were bumped by nothing and validated by nothing,
  so they still pointed at the previous release. `version:sync` now rewrites them and `version:check`
  fails on drift

### Changed

- `UNSIGNED` is now documented on the MariaDB page, which inherits it from the MySQL dialect but
  never mentioned it

### Breaking Changes

- **Paths in `scythe.toml` resolve against the config file's directory, not the process working
  directory.** This covers `schema` and `queries` glob patterns and `[[sql.gen]].output`. Absolute
  paths and patterns are unchanged, and a config invoked from its own directory — the overwhelmingly
  common case, including every project in this repository — behaves identically. Output moves with
  the inputs: leaving it working-directory-relative would turn a silent wrong read into a silent
  wrong write, scattering generated trees into whatever directory the command ran from. A pattern
  matching nothing is now a hard error naming the pattern, the config directory and the resolved
  pattern, since after this change an empty match is the most common symptom of a stale path
  ([#84](https://github.com/Goldziher/scythe/issues/84))
- **Snowflake `SMALLINT`, `TINYINT`, `INT` and `INTEGER` now generate 64-bit integers**, and `REAL`
  and `FLOAT4` now generate 64-bit floats. Regenerate; in the statically typed targets this changes
  field types and driver accessors (`int` → `long`, `setInt` → `setLong`). Languages that map both
  widths to one native type — Python, TypeScript, PHP — are unaffected
  ([#83](https://github.com/Goldziher/scythe/issues/83))

## [0.12.0] - 2026-08-07

### Added

- `typescript-kysely` backend targeting [Kysely](https://kysely.dev)'s `sql` template tag instead of a specific driver, so one generated file runs against any Kysely dialect. Covered end to end against all four built-in dialects — `PostgresDialect`, `MysqlDialect` (mysql2), `SqliteDialect` (better-sqlite3) and `MssqlDialect` (tedious + tarn) — plus a MariaDB project, each running against a live container. A `redshift` manifest also ships, but has no integration project of its own — Redshift coverage is inherited from the wire-compatible PostgreSQL path, not directly tested. Supports the same `row_type` (interface/zod) and `outer_join_unions` options as the other TypeScript backends; the latter makes scythe's Kysely output strictly more precise than a hand-written Kysely query can express, since Kysely has no way to know a joined column's nullability is correlated with its schema `NOT NULL` constraint ([#66](https://github.com/Goldziher/scythe/issues/66))
- `typescript-node-sqlite` backend targeting Node's built-in `node:sqlite` module (`DatabaseSync`), with zero npm dependencies. Requires Node 23.4+ to run unflagged (`--experimental-sqlite` on Node 22). `DatabaseSync` has no `transaction()` helper, so `:batch` queries emit explicit `BEGIN`/`COMMIT` with a rethrowing `ROLLBACK` ([#66](https://github.com/Goldziher/scythe/issues/66))
- `typescript-wasm-sqlite` backend targeting the official [`@sqlite.org/sqlite-wasm`](https://www.npmjs.com/package/@sqlite.org/sqlite-wasm) build via its synchronous OO1 API ([#66](https://github.com/Goldziher/scythe/issues/66))
- Both new SQLite backends generate **fully synchronous** code — no `async`, `await` or `Promise` anywhere, asserted in tests. This was the explicit ask in [#66](https://github.com/Goldziher/scythe/issues/66): these clients are synchronous, and routing them through Kysely "introduces async promise thrashing"
- `structs_only` now applies to every TypeScript backend, not just `rust-sqlx`. It suppresses the query functions and the driver import while still emitting interfaces, Zod schemas, enums and composites. Combined with `row_type = "zod"` this produces the types-only output requested in [#66](https://github.com/Goldziher/scythe/issues/66)
- `scythe check --database-url` verifies inferred query types against a live PostgreSQL database using the extended query protocol (Parse/Describe), reporting mismatches as rules SC-VER01 through SC-VER05 ([#65](https://github.com/Goldziher/scythe/issues/65))
- Opt-in `outer_join_unions` for the TypeScript backends: outer-join nullability is expressed as a discriminated union rather than independent per-column optionals, so a shape like `{ total: null, notes: "gift" }` — unreachable when `orders.total` is `NOT NULL` — is no longer admitted by the generated type. Now supported for `row_type = "zod"` as well, emitting a real `z.union([...])` ([#64](https://github.com/Goldziher/scythe/issues/64))
- Generated TypeScript is now type-checked with `tsc --noEmit` in every TypeScript integration project and in CI. The strict `tsconfig.json` in those projects was previously decorative: `tsx` only transpiles, and the validation harness ran biome alone. This gate immediately caught several codegen defects listed under Fixed
- SQLite coverage in the tool-validation suite via a new `sqlite_backend_test!` macro. That suite previously exercised only PostgreSQL, MySQL and DuckDB, so `typescript-better-sqlite3` had never been checked against the real TypeScript toolchain
- `cargo binstall` support
- `typescript-snowflake` and `go-gosnowflake` integration coverage against the shared fakesnow server ([#27](https://github.com/Goldziher/scythe/issues/27), [#61](https://github.com/Goldziher/scythe/issues/61))
- End-to-end coverage for `outer_join_unions` (interface and Zod forms) and `structs_only`, which previously had none — every assertion was a unit test over hand-built columns, so no generated project set either option, `tsc` never checked their output and no database ever ran it. `typescript-kysely`'s test now calls all of its generated functions; six were imported and never invoked
- A CI job that regenerates all integration code and fails if the tree moved. The integration jobs test the committed files and never regenerate, so drift meant CI was validating output no current build produces — which is exactly how the `ruby-trilogy` and `go-godror` defects above stayed hidden
- Criterion benchmarks over the analyzer and codegen path (`task bench`). The repo previously had none, so allocation changes in the hot path were unmeasurable
- fakesnow now serves snowflake-jdbc its native Arrow result format, dispatching per session on the login request's `CLIENT_APP_ID` so the Node, Go and .NET drivers keep the JSON path unchanged

### Fixed

- **The integration-test generator's templates had been silently corrupted since July.** The commit that migrated linting to poly ran its prose formatter over `tools/integration-test-generator/templates/*.jinja`, because that config carried no exclusion for `.jinja` files — one was added later, but the damage was never repaired. The formatter stripped every newline and re-wrapped all seven language templates at 120 columns, which split string literals across lines and left `//` comments swallowing the code behind them. Word counts were identical before and after, so nothing was lost; the templates are restored from the last good revision with every subsequent change re-applied. The corruption stayed invisible for a month because it only reaches the tree when someone regenerates, and it surfaced as unrelated-looking compiler errors when they did. `scripts/check-generated-syntax.sh` now parses every generated harness, and the freshness job regenerates the scaffolding as well as the query code so drift in either is caught ([#72](https://github.com/Goldziher/scythe/issues/72))
- **`scythe inspect` was unusable against every live database.** Check SC-INS13 called `round(float8, integer)`, which PostgreSQL does not define, raising SQLSTATE 42883 on every server version. Because `run_all()` was fail-fast, that one bad check aborted the entire inspection. The check is repaired and `run_all()` now isolates a failing check instead of abandoning the run
- `:batch` queries emitted TypeScript that does not compile. When a generated signature exceeded 80 characters the line-wrapping helper discarded the signature its caller passed and rebuilt one from the query's own per-column params — so the function declared `(db, name, email)` while its body referenced `items`, an identifier that was never declared. Affected seven TypeScript backends; any `:batch` query with two or more params and a long enough name was broken
- Oracle `CLOB`, `BLOB`, `NCLOB` and `BFILE` columns failed at runtime in the `rust-sibyl` backend with `Interface("cannot return as a String")`. These are now read through a LOB locator, and the read loop no longer discards the returned byte count (a short read previously truncated large LOBs silently)
- Generated TypeScript did not escape SQL spliced into template literals. A backtick — idiomatic identifier quoting in MySQL/MariaDB, `` `users`.`id` `` — terminated the literal early, a backslash escaped the following character, and a literal `${` opened a live interpolation (inside a Kysely `sql` tag, a parameter binding). Newly reachable once Kysely made MySQL a supported target
- Elixir TDS encoded a `nil` boolean parameter as `0` rather than NULL, because `nil` is falsy in Elixir — silently writing `false` where the caller meant "unknown". Also corrects the MSSQL type map: `float32`/`float64` were mapped to `:decimal` and `date` to `:datetime` ([#28](https://github.com/Goldziher/scythe/issues/28))
- `SUM` and `AVG` result types now follow engine semantics instead of echoing the argument type: `sum(int)` widens to `int64`, `sum(bigint)` to `decimal`, and `avg(int|numeric)` yields `decimal`, matching PostgreSQL
- `scythe check --database-url` prepared every `[[sql]]` block against the PostgreSQL connection regardless of the block's configured engine, so a MySQL or MSSQL block produced a flood of spurious SC-VER01 errors and a non-zero exit. Non-PostgreSQL blocks are now skipped with a warning, as the flag's own documentation already promised
- `scythe check --database-url` printed the connection URL — including the password — into stderr and CI logs on a connection failure. Credentials are now redacted
- Type verification treated `string`, `uuid`, `json` and `inet` as mutually interchangeable, so an inferred `uuid` against a reported `json` passed silently — exactly the wrongly mapped catalog type SC-VER03 exists to catch. Only one-directional widening to `string` is now accepted, and PostgreSQL domain types resolve to their base type
- Boolean codegen options (`outer_join_unions`, `structs_only`, and others) silently coerced any unrecognised value to `false`, so `"on"`, `"TRUE"` or a typo disabled the feature without complaint. They are now parsed strictly and reject invalid values with an error naming the option
- `csharp-oracle` emitted code that does not compile: `OracleDecimal` has no `ToDecimal()`, `bytes` parameters used the wrong `OracleDbType`, and binary columns used a reader method that does not exist for `byte[]`
- The Zod emitter mapped every `bytes` column to `z.instanceof(Buffer)` regardless of backend — wrong for the two new SQLite backends, whose drivers yield `Uint8Array`, and unresolvable in a browser where `Buffer` does not exist. The grouped-struct Zod emitter additionally bypassed the column-aware path entirely, degrading an enum column to a bare `z.string()` instead of referencing its generated enum schema
- `typescript-better-sqlite3`'s integration test was a no-op: the harness template had import and connection branches but no test body, so `main()` was a bare `process.exit` and the CI step passed while exercising nothing. It now runs a full create/read/update/delete round trip with assertions
- The integration-test config templates emitted invalid TOML
- Kysely's `:batch` threw at runtime when handed an existing transaction. `Transaction<DB> extends Kysely<DB>`, so the unconditional `db.transaction()` call nested a transaction inside itself; it now reuses the active one via `db.isTransaction`
- CI's `poly fmt --check` went red repeatedly because `cargo-sort` (run by `poly lint`) rewrites `Cargo.toml` with a 4-space indent while poly's formatter insists on 2, so the two rewrote each other indefinitely. `Cargo.toml` is now excluded from poly's formatter, and `task update` reformats after a dependency bump
- `INSERT INTO t VALUES (...)` with no column list registered no parameters at all — the generated function took none while the SQL carried placeholders, so it compiled and then failed at runtime on a bind-count mismatch. Values now bind positionally to the table's columns in catalog order. Placeholders nested inside function calls or `CASE` branches in `INSERT ... VALUES` and `UPDATE ... SET` were swallowed by a catch-all match arm and are now collected, keeping the target column's type, name and nullability. Contributed by [@Zniece](https://github.com/Zniece) ([#67](https://github.com/Goldziher/scythe/pull/67))
- `ruby-trilogy` quoted only `enum::*` and `string` parameters, so `uuid`, `date`, `time`, `datetime`, `json`, `inet`, `bytes` and `interval` were interpolated bare — a UUID rendered as `WHERE id = f3373249-...`, which MySQL parses as an identifier. It is also the one Ruby backend that builds SQL by interpolation rather than binding, so any value containing an apostrophe broke the statement and was injectable. Trilogy's client has no bind API (its C extension defines only `query`, `query_with_flags` and `escape`), so every non-numeric value now goes through `Trilogy#escape`, with temporal types `strftime`-formatted and `json` serialised first
- `go-godror` declared Oracle `RETURNING ... INTO` OUT variables from the column's neutral type alone, ignoring nullability, then assigned them to pointer fields — code that does not compile. Nullable numeric and temporal params now bind `sql.NullInt32`/`NullInt64`/`NullFloat64`/`NullTime`; string-like columns keep a plain OUT var and take its address, since godror documents `sql.NullString` as unsupported (Oracle cannot distinguish `''` from NULL)
- `java-jdbc` and `kotlin-jdbc` read temporal columns with `rs.getObject(col, LocalDateTime.class)`, which snowflake-jdbc does not implement — its `getObject(int, Class<T>)` dispatches only on the legacy `java.sql` temporal types, so every `TIMESTAMP_NTZ` or `TIMESTAMP_TZ` read threw against real Snowflake. Snowflake now uses the legacy getters with null-safe conversion; the other eight JDBC engines are unchanged
- Oracle schemas written as SQL\*Plus scripts failed to parse, freezing two integration projects at output an old build produced. The statement splitter only recognised `;`, but such scripts terminate on a lone `/` and contain no top-level semicolons; `CREATE SEQUENCE ... START WITH ... INCREMENT BY ...` is also rejected by the parser, and trigger bodies are PL/SQL it cannot read. Sequences and triggers contribute no columns and are now skipped, as `CREATE SCHEMA` already was
- `validate_structural` knew 31 of the 52 registered backends; the other 21 reported "unknown backend" instead of being checked. Enrolling them surfaced two real defects: `python-oracledb`, `python-pyodbc` and `python-snowflake` emitted lines that violate ruff's line length for any query with a few columns, and `typescript-snowflake` emitted `any` for row and bind types
- `scythe check` retained every analyzed query and verifiable block even when `--database-url` was absent, though both are only read when it is set
- **CI's generated-code freshness gate had three holes that let real drift through unnoticed.** `integration_tests/Taskfile.yaml` hand-maintained a list of backends to regenerate that had drifted to 71 of the generator's own `build_backends()` 99 entries, so every Redshift, MSSQL and Snowflake backend was silently excluded and never regenerated by CI; the list now comes from a new `--list` flag on the generator instead of a hand-copied one. The gate also compared with `git diff --exit-code`, which cannot see untracked files, so a newly added backend with no committed output yet would pass green with nothing to regenerate against — it now uses `git status --porcelain`. And `scripts/check-generated-syntax.sh` printed `SKIPPED` and returned success whenever a language checker binary was missing, while the job that ran it installed no PHP, Ruby, Python or Go toolchain at all, so every one of those checks had been silently doing nothing since it was added. The script now fails on a missing checker in `--strict` mode (implied by `CI=true`), and the job installs all four toolchains. Regenerating the 29 backends the gate had never covered turned up no behavioral drift — 13 files changed, all formatting ([#72](https://github.com/Goldziher/scythe/issues/72))
- Bare `FLOAT` (no precision) normalized incorrectly on two dialects, though not the defect [#73](https://github.com/Goldziher/scythe/issues/73) reported: the silent narrowing of `FLOAT(53)` it described does not exist, since `normalize_data_type` already maps any precision above 24 to `double precision` on every dialect. The real bugs were in the two unparameterized paths. The neutral-type resolver's bare `"float"` string arm defaulted to `float32` unconditionally, wrong on PostgreSQL, MSSQL and Oracle, where bare `FLOAT` is 8-byte double precision; and `DataType::Float(None)` — sqlparser's node for the same bare `FLOAT` — normalized to `double precision` for every dialect, wrong on MySQL, whose bare `FLOAT` is a genuine 4-byte type. Both paths are now dialect-aware: MySQL's bare `FLOAT` resolves to `float32`, every other dialect to `float64`
- MySQL `UNSIGNED` integer columns (`INT UNSIGNED`, `BIGINT UNSIGNED`, etc.) failed codegen outright with `BackendError::UnknownType("bigint unsigned")` — a hard failure on an ordinary MySQL schema, not a silently wrong type. `normalize_data_type` preserved the MySQL display width (e.g. `"bigint(20) unsigned"`), which the neutral-type resolver had no matching arm for and which its `strip_precision` helper couldn't rescue, since the parenthesized width isn't trailing. The normalizer now discards the display width for every unsigned integer type, giving the resolver a clean string to match ([#74](https://github.com/Goldziher/scythe/issues/74))
- `BIT` columns lost their declared width during normalization, collapsing `BIT(1)` and `BIT(n>1)` to the same bare `"bit"` string and making them indistinguishable downstream. The width is now preserved (`"bit(1)"`, `"bit(8)"`), so the neutral-type resolver can tell a boolean-ish `BIT(1)` from a genuine multi-bit value — which PostgreSQL treats as a bit string (`bytes`) and MySQL treats as an integer bitfield (`int64`). MSSQL's `BIT` is untouched: it has no width and was already correctly `bool`, and none of the 11 MSSQL integration harnesses changed when regenerated, which is the evidence the fix is scoped to PostgreSQL and MySQL ([#75](https://github.com/Goldziher/scythe/issues/75))
- A scalar subquery's inferred type inherited only its projected column's own nullability, ignoring that the subquery itself evaluates to `NULL` when it matches zero rows: `(SELECT name FROM users WHERE id = $1)` was typed non-nullable whenever `users.name` was `NOT NULL`, even though the subquery is nullable by construction. It's now nullable unless the query is provably guaranteed to return exactly one row — an ungrouped aggregate — in which case the aggregate's own nullability already accounts for the empty-input case. That carve-out stops short of windowed aggregates: `COUNT(*) OVER ()` looks like a single-row aggregate but produces one output row per input row, so it stays subject to the general zero-rows-means-`NULL` rule ([#76](https://github.com/Goldziher/scythe/issues/76))
- `WITH RECURSIVE` queries were typed from the anchor branch alone, discarding the recursive branch's analysis with `let _ = ...` — under-reporting nullability whenever the recursive term introduced a `NULL` the anchor didn't have, such as a `LEFT JOIN` or an explicit `NULL` literal filling a column the anchor fills with a `NOT NULL` value. The full anchor-UNION-recursive query is now re-analyzed and kept, taking the same `SetOperation` path as any other `UNION` — which also means a column-count mismatch between the anchor and recursive branches now surfaces as an error instead of being silently swallowed ([#77](https://github.com/Goldziher/scythe/issues/77))
- SQLite integration harnesses are retyped to match the widened `int64`/`float64` neutral types from the dialect-aware fixes above. **`rust-sqlx-sqlite` had not compiled since `93b76b9`**, the earlier commit in this same release that widened SQLite `REAL` to `float64`: its harness template still declared `let total: f32`, so `order.total == total` could not type-check against the now-`f64` generated field. CI runs this suite on every push, so the job had been red since that commit landed; a concurrent GitHub Actions outage kept the failure from getting the scrutiny a red required job normally gets. `go-database-sql-sqlite` had the same defect from the `INTEGER` → `int64` change, failing with eight type errors because its harness declared `var createdUserID int32` while the generated code returned `int64`; its template grouped SQLite with MySQL, MSSQL and Snowflake, which legitimately use 32-bit ids, and SQLite now has its own arm. The remaining statically typed SQLite harnesses — C#, Java, Kotlin and the four TypeScript projects — were compile-checked and were already correct. Both fixed here
- Every generated `Gemfile` declared no gem source, so all six Ruby integration projects failed to install. The same formatter pass had joined the magic comment and the source directive onto one line — `# frozen_string_literal: true source "https://rubygems.org"` — and since `#` opens a Ruby comment, the `source` call was silently commented out. The file stayed valid Ruby, which is why it survived: Bundler simply reported that gems were missing "in locally installed gems". CI additionally ran an older Bundler than the committed `Gemfile.lock` files were written with, which an older Bundler cannot read, so the Ruby steps now pin `bundler: latest`
- Every generated `mix.exs` was a syntax error, failing six integration jobs before any Elixir test ran. Its template had been reflowed as prose and re-wrapped at 120 columns, putting the whole module on one line, which Elixir rejected at `mix.exs:1:63`. Formatting only — project name, version, `elixirc_paths` and every dependency are unchanged. Together with `pyproject.toml` below, this is the last functionally broken residue of that formatter pass; `composer.json` and `tsconfig.json` were reflowed by it too but remain valid, since JSON ignores whitespace
- Five Kotlin projects had their generated file committed as `Queries.kt` while the generator writes `queries.kt`. On a case-insensitive filesystem those are one path, so generation overwrote in place and git never recorded the rename — meaning those projects shipped generated code that no current build produces, visible only on Linux. All nine Kotlin projects now use the generator's name. Java keeps `Queries.java`, which is correct, as Java requires the filename to match the public class
- `go-godror-oracle` did not compile: its harness passed `int64` where the generated `CreateOrder` expects `float64`. Oracle's `NUMBER(10, 2)` is a scaled decimal and correctly maps to `float64`, so the harness was stale, not the type mapping
- `go-gosnowflake` failed with missing `go.sum` entries across the driver's Azure, AWS and Arrow dependency tree. It was the only one of the eight Go integration steps not running `go mod tidy`, and since the generated `go.mod` carries direct dependencies only while Go 1.17+ module-graph pruning needs the indirect set resolved, that step could never have succeeded
- Every generated Python integration project had an unparseable `pyproject.toml`. Its template's first line had been collapsed into `[project] name = "..." version = "..." requires-python = "..." dependencies = [`, which looks plausible but is invalid TOML, so `uv` failed with `TOML parse error at line 1, column 11` before running anything. This broke seven of the eight integration jobs — every one that touches a Python backend — and is unrepaired residue from the same formatter pass that reflowed the Jinja templates as prose in `d895d04`; the follow-up repair in `d4d6694` missed this file. The other two TOML templates were checked and are intact
- **Manifest selection no longer depends on the process working directory.** At 56 call sites, one per backend constructor, manifest loading preferred a CWD-relative `backends/<name>/manifest.toml` over the compiled-in manifest, so identical inputs produced different generated code depending on where `scythe` was invoked, with nothing in the output recording which manifest was used. The lookup was also engine-blind: every `rust-sqlx` engine variant probed the same PostgreSQL file, and `java-jdbc` collapsed nine engines onto one path, so a MySQL or SQLite target run from a directory containing `backends/` would have silently received PostgreSQL type mappings. Manifests are now compiled in and selected purely from `(backend, engine)`. The lookup was undocumented — no CLI flag, no config key, no log line, discoverable only by reading the source — and fired in no integration project and no CI job; all 13 stub manifests were byte-identical to their compiled-in counterparts, so removing it changes no generated output. Note that this is the determinism half of [#82](https://github.com/Goldziher/scythe/issues/82) only: there is no user-facing manifest override yet, and the issue stays open for one, since a global override directory would reintroduce the engine collision above. Also corrects the MSSQL type-mapping docs, which claimed `TINYINT` maps to a nonexistent `int8` neutral type — it maps to `int16`

### Changed

- **Breaking (output):** `scythe check` now writes its report to stdout instead of stderr, and no longer prints the trailing `Check passed.` line or the warnings-only summary. Scripts parsing either will need updating
- **Breaking (types):** SQLite `REAL` and `INTEGER` columns now resolve to `float64` and `int64` instead of `float32` and `int32`. Both of SQLite's storage classes are 8 bytes wide with no narrower variant — `REAL` is defined as an 8-byte IEEE float, and `INTEGER` holds up to 8 bytes — but the type mapper applied PostgreSQL's 4-byte widths (`real`/`integer` genuinely are `float4`/`int4` there) to every engine. Statically typed SQLite targets change accordingly (`f32` → `f64`, `int32` → `int64`, `float`/`int`/`getFloat`/`getInt` → `double`/`long`/`getDouble`/`getLong`); because `INTEGER PRIMARY KEY` is SQLite's rowid alias, every SQLite primary key retypes along with it. PostgreSQL is unaffected ([#70](https://github.com/Goldziher/scythe/issues/70))
- **Breaking (API):** generated Kysely functions now take `QueryExecutorProvider` rather than `Kysely<DB>`. The previous `<DB = any>` generic did nothing useful, and the narrower type rejected callers holding a connection or a controlled transaction — both of which Kysely's `RawBuilder.execute` accepts
- The Snowflake `NUMBER(p, s)` normalizer now preserves precision and scale in `Catalog::Column::sql_type` (consumed by the `rust-sibyl` backend). This does **not** change inferred neutral types: `sql_type_to_neutral` strips precision before mapping, so `numeric(10,2)` and `numeric` resolve identically. The `int64` → `float64` shift visible in the Snowflake integration output came from regenerating stale committed files, not from this change. *(Supersedes an earlier entry in this section which credited this commit with fixing money-column truncation across all seven Snowflake projects — that truncation was a real bug, but it was fixed for Oracle in 0.11.0 and the Snowflake output was merely out of date.)*
- `better-sqlite3` moves to `^12.11.1` in the integration projects, and the SQLite CI job to Node 24. `node:sqlite` is only unflagged from Node 23.4, and better-sqlite3 11.10 will not load on Node 24+
- The documentation site migrated from zensical to Astro Starlight, which incidentally fixed `guide/audit` and `guide/inspect` being unreachable on the live site
- fakesnow's shared query-request wrapper (moved to `integration_tests/fakesnow/fakesnow_server.py`, see Removed) now always emits the plain Snowflake JSON rowset format — every cell stringified, matching real Snowflake's wire format — instead of doing so only for the Node driver. Query execution is serialized with an `asyncio.Lock` so a client's HTTP retry cannot re-run a statement concurrently with the still-in-flight original. The login handler now advertises `CLIENT_RESULT_COLUMN_CASE_INSENSITIVE`, which snowflake-jdbc needs to resolve lowercase generated-code column lookups (`getInt("id")`) against fakesnow's uppercase column labels
- `go-gosnowflake`'s generated harness pointed at `sql/snowflake/schema_emu.sql`, a leftover from an abandoned Docker-emulator plan that lacked `AUTOINCREMENT`; it now uses `sql/snowflake/schema.sql` like every other Snowflake backend
- `elixir-tds-mssql` is back in CI — its step was added in `7b3ec72`, removed in `5edaaa6` while the backend was broken, and restored once the type mapping was fixed. Its `integration_tests/Taskfile.yaml` entry is new ([#28](https://github.com/Goldziher/scythe/issues/28))

### Removed

- `integration_tests/typescript-snowflake/fakesnow_server.py` moved to `integration_tests/fakesnow/fakesnow_server.py` — it is shared infrastructure for every non-Python Snowflake driver, not a TypeScript-specific fixture
- The root-level `backends/` directory (23 files): 13 manifests byte-identical to their compiled-in counterparts under `crates/scythe-codegen/manifests/`, plus 10 Jinja templates that no code path reads — a vestige of an abandoned template-based architecture, since every backend emits strings directly. It existed only to be picked up by the working-directory-relative manifest lookup removed above. `scythe-backend`'s renderer tests, the sole remaining reader, now use a fixture under `crates/scythe-backend/tests/fixtures/`
- `naming.field_case` manifest option. It was deserialized from all 106 manifests and never read — field names come from `to_snake_case` in `resolve.rs` regardless of what's declared, so the 73 manifests declaring `camelCase` or `PascalCase` were silently ignored, while `fn_case` on those same manifests is honored, which is what made the gap easy to miss. Implementing it instead would rename fields in generated code for most backends and break every downstream caller that destructures a row, so the option is deleted rather than wired up — universal snake_case field naming is now intentional instead of accidental. Regenerating all 99 integration backends afterward produced no diff, which is the proof the option was dead ([#69](https://github.com/Goldziher/scythe/issues/69))

### Unverified / Skipped in CI

These backends have codegen support but are not exercised against a live database. The equivalent
list under [0.6.8] describes that release and is now out of date; this one supersedes it.

**Snowflake** ([#27](https://github.com/Goldziher/scythe/issues/27)) — `python-snowflake`,
`typescript-snowflake`, `go-gosnowflake`, `java-jdbc-snowflake` and `kotlin-jdbc-snowflake` all run
against the shared [fakesnow](https://github.com/tekumara/fakesnow) server. The two JDBC suites were
unblocked this release by teaching fakesnow to serve snowflake-jdbc its native Arrow result format.
Still excluded:

- `csharp-snowflake` — the codegen defect was fixed this release, but the harness fails earlier:
  Snowflake.Data names its bind parameters `p1`/`p2`/`p3`, which fakesnow's binding-name heuristic
  treats as named rather than positional. A fakesnow limitation, not a codegen one
- `php-pdo-snowflake` — uncoverable. Snowflake has no PDO driver; access requires the proprietary
  closed-source ODBC driver preinstalled on the runner

**Oracle** — `elixir-jamdb` (`DBConnection.ConnectionPool` dispatch error with `jamdb_oracle`) and
`ruby-oci8` (native gem needs Oracle Instant Client SDK headers unavailable in CI).

**SQLite** — `php-pdo-sqlite` has no CI job. The `createUser` arity mismatch noted under [0.6.8] is
resolved (generated signature and harness call now agree, and the harness parses), but it has never
been run against a database.

## [0.11.0] - 2026-07-04

### Added

- Full `:grouped` / `@group_by` nested code generation across every backend. A `:grouped` query now emits a child struct plus a parent struct carrying a `children` collection, and a query function that runs the flat SQL and folds rows into an order-preserving list of parents keyed by the grouping column — all client-side, with the SQL unchanged from `:many`. Previously `:grouped` silently degraded to a flat `:many` proxy despite the docs promising nesting (#55). Implemented for all Rust, Python, TypeScript, C#, Go, Ruby, PHP, Elixir, and Java/Kotlin backends, each with language-native structs, collection types, and fold idioms.
- `CodegenBackend::generate_grouped_structs` and `generate_grouped_query_fn` trait methods (inputs bundled in a `GroupedQueryFn` context struct) with default implementations that return a clear "grouped queries are not yet supported by '<backend>'" error, so future backends opt in incrementally without panicking.
- Positional param-naming escape hatch: `-- @param $N <name>[: <description>]` overrides the inferred/`pN` fallback name for a placeholder by position, flowing the chosen name to every language. The existing docs-only `-- @param <name>: <description>` form is unchanged (#53).
- Lint rule SC-S07 `unbound-sql-param` (error): flags any `$N` present in the SQL body but absent from the generated parameter signature, backstopping the whole class of silent param drops.

### Fixed

- Params inside a FROM-clause derived table (subquery) are no longer discarded — the sub-analyzer's collected params and positional counter are merged back into the parent scope (#52, Case C).
- Placeholders nested inside an `UPDATE … SET` arithmetic expression such as `SET credits = credits + $2` are now collected instead of silently dropped; param collection recurses through `BinaryOp`/`UnaryOp`/`Nested` expressions (but not subqueries, which own their own param scope). Caught by SC-S07 (#52).
- Unsupported inline named placeholders (`:name`) now fail fast with a query-pointed error instead of emitting broken codegen (#52, Cases A/B).

### Changed

- Workspace crate versions bumped 0.10.0 → 0.11.0 across all six crates, with cross-crate path-dep version pins updated.
- `sqruff-lib` upgraded 0.38 → 0.39 (`cargo upgrade --incompatible`); lockfile refreshed.

## [0.10.0] - 2026-06-14

### Added

- `scythe inspect <database-url>` subcommand — live-database operational health checks. Connects via `tokio-postgres` and runs a set of `pg_catalog` queries that detect issues only visible in a running database, then emits findings in the same human / SARIF 2.1.0 / JSON reporter shapes used by `scythe audit`. URL resolution: positional argument, then `$DATABASE_URL`, then `$SCYTHE_DATABASE_URL`. Builds a per-invocation `tokio::runtime::Builder::new_current_thread()` runtime so the rest of the CLI (`lint`, `audit`, `generate`) stays synchronous.
- New `scythe-inspect` crate (`crates/scythe-inspect/`) carrying a `DbDriver` async trait, a `PostgresDriver` implementation backed by `tokio-postgres`, and a `MysqlDriver` stub that returns `InspectError::Unsupported("mysql")` from `connect` and `run_all`. The stub exists to keep the trait shape engine-agnostic; a real MySQL driver lands in Phase 3 (v0.13.0).
- Three Postgres operational checks at Phase 0, clean-room reimplemented from the equivalent supabase/splinter lints (no source code copied; ATTRIBUTIONS.md updated): SC-INS01 missing-fk-index (warn — foreign-key columns with no covering index force a sequential scan on every join through the constraint; splinter 0001), SC-INS02 policy-exists-rls-disabled (error — table has `CREATE POLICY` definitions but `ROW LEVEL SECURITY` is disabled, so the policies never apply; splinter 0006), and SC-INS03 duplicate-index (warn — two or more indexes with identical definitions modulo name; splinter 0009).
- `scythe inspect --list-checks` prints the check catalog (id, name, severity, description) without connecting, so users can discover the rule set offline.
- `scythe inspect --format <human|sarif|json>`, `--severity <off|warn|error>`, `--exit-zero`, `--output <PATH>`, `--dialect <postgres|mysql>` — mirror the audit subcommand surface for consistency. Exit code 2 on remaining error-severity findings unless `--exit-zero` is set; exit 0 otherwise. Severity floor filtering applies before emission.
- Public `scythe-inspect` pre-commit hook published via `.pre-commit-hooks.yaml`. CI-mode hook: `always_run: true`, `pass_filenames: false`, requires `$DATABASE_URL` (or `$SCYTHE_DATABASE_URL`) in the hook environment. Local pre-commit runs without the variable fail loudly with the same error as the CLI. Phase 1 (v0.11.0) will add `scythe.toml` `[inspect]` URL sourcing so local use becomes natural.
- New documentation page `docs/guide/inspect.md` covering quick-start, check catalog, severity/exit-code semantics, GitHub Actions CI recipe with `services: postgres`, pre-commit usage, what `scythe inspect` does not do (yet), and the phased roadmap through v0.14.0.
- `docs/guide/cli-reference.md` extended with the `inspect` subcommand and every flag; `docs/guide/pre-commit-hooks.md` adds the new `scythe-inspect` hook row and section; README adds `scythe inspect` to the feature list and a Documentation link.
- New CI workflow `.github/workflows/inspect-live.yml` spins up `postgres:16-alpine` as a service and runs `cargo test -p scythe-inspect --features live-tests`. Triggered on PRs that touch `crates/scythe-inspect/**`. Default `cargo test` runs stay DB-free.
- `ATTRIBUTIONS.md` extended with a "Live inspection rules inspired by splinter (scythe-inspect)" subsection citing splinter lints 0001, 0006, 0009 against SC-INS01, SC-INS02, SC-INS03 respectively.

### Changed

- Workspace crate versions bumped 0.9.0 → 0.10.0 across all six crates (the five existing crates plus the new `scythe-inspect`), with cross-crate path-dep version pins updated.
- `scythe lint` and `scythe audit` are unaffected — Phase 0 adds the inspect surface without touching the static pipeline.

## [0.9.0] - 2026-06-14

### Added

- `scythe audit` subcommand — static security analyzer for SQL. Reads `.sql` files, runs a built-in security rule pack, and emits findings as human-readable text, SARIF 2.1.0 (with CWE tags for code-scanning ingest), or JSON. Exits non-zero when any rule fires, so it slots into CI gates.
- `scythe audit --list-rules` — print the rule catalog (id, name, severity, category, description) grouped by category, then exit 0. Reflects user-loaded rules from `scythe.toml` so the catalog is honest.
- `scythe audit --explain <RULE_ID>` — print the description and CWE references for a rule by id, then exit 0. Useful for figuring out why a rule fired without going to the docs.
- `scythe audit --severity <off|warn|error>` — drop findings below the given level so CI gates can graduate from warnings to errors.
- `scythe audit --exit-zero` — always exit 0 after emitting findings, for advisory CI integrations that publish findings but don't gate the build.
- `scythe audit -o, --output <PATH>` — write reporter output to a file instead of stdout. Useful for SARIF/JSON artifacts in CI.
- `scythe audit --ignore-suppressions` — disable inline `-- scythe-audit: ignore[...]` annotations for periodic strict scans.
- `scythe audit --dialect <postgres|mysql|sqlite|mssql|oracle|snowflake>` — set the SQL dialect for explicit-file mode (config mode already inherits the dialect from `[[sql]].engine`).
- New docs page `docs/guide/audit.md` covering quick-start, rule catalog, suppression syntax, user-defined rules, available matchers, and CI integration recipes (GitHub Actions SARIF, GitLab SAST, pre-commit). `docs/guide/cli-reference.md` extended with the `audit` subcommand and every flag.
- `Severity` now derives `PartialOrd`/`Ord` and gains a `Severity::parse_cli` helper so CLI consumers can resolve `off`/`warn`/`error` to a typed minimum.
- Eleven canonical security rules ship in `scythe-lint`'s `audit` module: SC-SEC01 dangerous-function (CWE-78), SC-SEC02 grant-all (CWE-269), SC-SEC03 grant-to-public (CWE-269), SC-SEC04 superuser-role (CWE-269) covering SUPERUSER/CREATEDB/CREATEROLE/REPLICATION/BYPASSRLS, SC-SEC05 literal-password (CWE-798), SC-SEC06 weak-hash-in-auth (CWE-327, CWE-916), SC-SEC07 select-star-pii (CWE-200), SC-SEC08 cartesian-join (CWE-400), SC-SEC09 unbounded-like (CWE-1333), SC-SEC10 security-definer-no-search-path (CWE-426), and SC-SEC11 session-mutation (CWE-269) covering SET ROLE / SET SESSION AUTHORIZATION / RESET ROLE.
- Hybrid matcher framework: rule metadata lives in TOML, AST-matching logic lives in named Rust functions registered against a `MatcherRegistry`. Adding a rule that reuses an existing matcher is now a TOML stanza, not a Rust file. Canonical rules ship in-tree via `include_str!` so the default registry has zero runtime config dependencies.
- User-defined audit rules via `scythe.toml`: `[[audit.rule]]` for inline rules and `extra_rules = ["./path.toml"]` to load separate files. IDs must start with `USER-`; collisions with canonical `SC-SEC*` IDs are rejected at load time with the offending ID and source path.
- Inline suppressions: `-- scythe-audit: ignore[SC-SEC02,SC-SEC09] reason="vetted"` attaches to the next statement and suppresses the listed rule IDs for every line of that statement (terminated by a blank line or `;`). Reason clauses are parsed and discarded. Malformed annotations are silently ignored.
- `LintContext.dialect: SqlDialect` field, threaded through every rule call site, so matchers can dialect-filter via `dialects = [...]` in the rule spec.
- `RuleFile` TOML schema with `schema_version = 1` for forward-compatible rule files.
- New `migration` rule category and nine canonical migration-safety rules under the `SC-MIG*` prefix: SC-MIG01 ban-drop-table, SC-MIG02 ban-drop-column, SC-MIG03 require-concurrent-index-creation, SC-MIG04 renaming-column, SC-MIG05 constraint-missing-not-valid, SC-MIG06 ban-drop-database-or-schema, SC-MIG07 renaming-table, SC-MIG08 ban-truncate-cascade, SC-MIG09 ban-alter-column-type. Each rule targets a class of irreversible or lock-prone Postgres DDL change that breaks zero-downtime deployments. All declare `dialects = ["postgres"]`. Seven matcher functions back them: `drop_statement` (parameterised by `kinds = ["table", "column", "database", "schema"]` so a single matcher serves SC-MIG01/SC-MIG02/SC-MIG06), `create_index_concurrency`, `alter_table_rename_column`, `constraint_missing_not_valid`, `alter_table_rename_table`, `truncate_cascade`, `alter_column_type`. The matcher framework is unchanged.
- Four additional column-type-preference migration rules backed by a single new `column_type_disallowed` matcher: SC-MIG10 prefer-bigint-over-int (fires on `int`/`integer`/`int4`/`smallint`/`int2` — 32-bit keys overflow at 2^31 and widening requires a write-blocking ALTER), SC-MIG11 prefer-text-over-varchar (fires on `varchar(n)`/`character varying(n)`/`char(n)` — Postgres stores these identically to `text`; a length bump is write-blocking), SC-MIG12 prefer-timestamptz (fires on `timestamp`/`timestamp without time zone` — naive timestamps silently shift on session timezone changes), SC-MIG13 prefer-identity-over-serial (fires on `serial`/`bigserial`/`smallserial` — SERIAL is legacy implicit-sequence shorthand; `GENERATED AS IDENTITY` is the SQL-standard replacement). The matcher walks `CREATE TABLE` columns and `ALTER TABLE … ADD COLUMN` operations, using exact-match and prefix-before-`(` semantics to avoid false-positives (e.g. `bigint` does not fire when `int` is disallowed). Emits `table`, `column`, `actual_type`, and `suggested_type` bindings.
- The `scythe audit` dispatcher now also runs rules in the new `migration` category; `--list-rules` groups SC-MIG* under a separate `[migration]` heading.
- Three additional constraint-lock migration rules covering the next class of Squawk-derived ALTER hazards: SC-MIG14 disallowed-unique-constraint (fires on `ALTER TABLE … ADD CONSTRAINT … UNIQUE (…)` — builds the index inline under ACCESS EXCLUSIVE; safe pattern is `CREATE UNIQUE INDEX CONCURRENTLY` followed by `ADD CONSTRAINT … UNIQUE USING INDEX`), SC-MIG15 adding-primary-key-constraint (fires on `ALTER TABLE … ADD CONSTRAINT … PRIMARY KEY (…)` — same lock hazard, same `USING INDEX` workaround), SC-MIG16 ban-create-domain-with-constraint (fires on `CREATE DOMAIN … CHECK (…)` — Postgres validates every row of every table using the domain under ACCESS EXCLUSIVE and the constraint cannot be split into `NOT VALID` + `VALIDATE`). Two new matchers back them: `add_constraint_without_using_index` (parameterised by `kinds = ["unique", "primary_key"]` so a single matcher serves SC-MIG14/SC-MIG15, and distinguishes the plain `UNIQUE`/`PRIMARY KEY` table constraints from the `… USING INDEX` variants) and `create_domain_with_constraint`.
- Two NULL-contract-integrity migration rules: SC-MIG17 ban-drop-not-null (error — fires on `ALTER TABLE … ALTER COLUMN … DROP NOT NULL`; relaxing a NOT NULL contract breaks deployed application versions and ORM mappings that still treat the column as non-null) and SC-MIG18 adding-not-nullable-field (warn — fires on `ALTER TABLE … ADD COLUMN … NOT NULL` without a `DEFAULT`; rewrites every existing row on Postgres <11 and breaks deployed application versions that insert without the new column). Two new matchers back them: `alter_column_drop_not_null` and `add_column_not_null_no_default`. Both rules declare `dialects = ["postgres"]`.
- Two splinter-inspired rules covering function search-path hygiene and pg_upgrade-blocking column types: SC-SEC12 function-search-path-mutable (warn — fires on `CREATE FUNCTION` without `SET search_path = …` and not `SECURITY DEFINER`; complementary to SC-SEC10 which owns the escalating DEFINER case at error severity, so the two rules never double-count on the same statement) and SC-MIG19 unsupported-reg-types (error — fires when a column type is `regcollation`/`regconfig`/`regdictionary`/`regnamespace`/`regoper`/`regoperator`/`regproc`/`regprocedure`; reg* OID types other than `regclass` block `pg_upgrade` and do not survive logical dump/restore). One new matcher (`function_search_path_mutable`); SC-MIG19 reuses the existing `column_type_disallowed` matcher with an empty `suggested` and a regtype `disallowed` list. Detection patterns inspired by supabase/splinter lints 0011 and 0018 — see `ATTRIBUTIONS.md`.
- `ATTRIBUTIONS.md` at the repo root listing external projects whose detection patterns informed scythe rules. Initial entry credits supabase/splinter and documents the no-license caveat (clean-room reimplementation only).
- Row Level Security rule pack — three rules under the new `SC-RLS*` prefix (still `category = "security"`): SC-RLS01 policy-references-user-metadata (error, CWE-639 — fires on `CREATE POLICY` whose USING or WITH CHECK reads from `user_metadata`, an end-user-editable JWT claim; safe path uses server-set `app_metadata`), SC-RLS02 policy-always-permissive (error, CWE-285 — fires on a permissive policy whose USING or WITH CHECK is a tautology like `(true)`, `(1 = 1)`, or `NULL` on a write-side command; SELECT policies and restrictive policies are excluded), SC-RLS03 policy-uses-uncached-auth-function (warn, CWE-405 — fires on a bare `auth.uid()` / `auth.jwt()` / `auth.role()` / `auth.email()` / `current_setting(…)` call in the policy expression without wrapping in a scalar subquery; wrapping lets Postgres cache the result as an InitPlan instead of re-evaluating per row). Three new matchers walk the typed `CreatePolicy.using` / `.with_check` `Expr` ASTs. SC-RLS03 specifically stops at `Expr::Subquery` boundaries — that's the safe form. Detection patterns inspired by supabase/splinter lints 0015, 0024, 0003 — see `ATTRIBUTIONS.md`.
- CHECK-constraint quality rule SC-CHK01 check-constraint-always-true (warn, `category = "antipattern"`): fires when a CHECK constraint expression is a tautology (`true`, `1 = 1`, `NULL`, parenthesised variants). Covers column-level CHECK in `CREATE TABLE`, table-level CHECK in `CREATE TABLE`, and `ALTER TABLE … ADD CONSTRAINT … CHECK`. A tautological CHECK enforces nothing — almost always signals a copy-paste mistake or unfinished migration. New matcher `check_constraint_always_true`. New canonical TOML file `rules/quality.toml` carrying the `SC-CHK*` rule namespace.
- `scythe audit` now dispatches rules in the `Antipattern` category alongside `Security` and `Migration`, so non-security canonical rules surface in audit output. `--list-rules` groups SC-CHK* under a separate `[antipattern]` heading.
- `scythe lint` now runs the canonical SC-SEC*, SC-RLS*, SC-MIG*, and SC-CHK* audit packs alongside the existing schema-aware safety/codegen/naming rules and sqruff. Dialect gating: rules whose `dialects` list excludes the configured `[[sql]].engine` are silently skipped, so a `mysql` project does not see postgres-only `SC-MIG*` findings without explicit opt-in. No CLI flag is required — the rules ship in `default_registry()` and respect the same `[lint]` severity overrides as the rest of the rule set.
- Public `scythe-audit` pre-commit hook published via `.pre-commit-hooks.yaml`. Runs the canonical audit rule packs over staged `.sql` files with no `scythe.toml` required. Defaults to the postgres dialect; override per-hook via `args: [--dialect, mysql]`. The existing `scythe-lint` hook now also picks up audit rules whenever a `scythe.toml` is present. Documented in `docs/guide/pre-commit-hooks.md` and `docs/guide/audit.md`.
- Oracle bindings upgraded to sibyl 0.7. The codegen emitter (`crates/scythe-codegen/src/backends/rust_sibyl.rs`) was rewritten for sibyl 0.7's broken APIs: `sibyl::prelude` is gone (top-level re-exports used directly), `Varchar::as_str()` now returns `&str` instead of `Result<&str>`, and `Date::timestamp()` was removed (chrono::NaiveDateTime now built from the `date_and_time()` tuple). The integration test template selects `["tokio", "nonblocking"]`; without `nonblocking`, sibyl 0.7's `impl Debug for LOB` has every `fn fmt` body cfg-gated away and the lib fails to build. The Oracle manifest now maps `decimal` to `f64` because sibyl 0.7 has no `ToSql`/`FromSql` for `rust_decimal::Decimal` — flagged as a precision trade-off for follow-up.
- sqlx 0.8 → 0.9 in the Rust integration test crates (`rust-sqlx`, `rust-sqlx-mysql`, `rust-sqlx-mariadb`, `rust-sqlx-sqlite`, `rust-sqlx-redshift`). sqlx 0.9 tightened `raw_sql` and `query` to require `SqlSafeStr`; the integration test template now wraps runtime SQL strings with `sqlx::AssertSqlSafe`.

### Fixed

- Five `test_engines` codegen tests that were failing on `main` against the previous baseline are green. Three were neutral-type mappings falling through to the unknown-type literal fallback: MSSQL `DATETIMEOFFSET` → `datetime_tz` (was `"datetimeoffset"`), Redshift `SUPER` → `json` (was `"super"`), Oracle `NUMBER(p, s)` with a non-zero scale → `decimal` (was `int64` because `normalize_data_type` was ignoring the `Custom`-token scale parameter). Two were stale fixture expectations: Oracle `NUMBER(10)` correctly maps to `int64` (10 digits overflows int32), and Snowflake `INTEGER` correctly maps to `int32` (sqlparser parses it dialect-agnostically as `DataType::Integer(None)`; dialect-aware widening to int64 is tracked as a separate follow-up).

### Changed

- The four Postgres-specific audit rules (SC-SEC04 superuser-role, SC-SEC05 literal-password, SC-SEC10 security-definer-no-search-path, SC-SEC11 session-mutation) now declare `dialects = ["postgres"]` and no-op on non-PostgreSQL dialects instead of producing false positives. Behaviour is unchanged for the default PostgreSQL workflow.
- Pre-commit hook chain aligned with the polyrepo's shared `kreuzberg-dev/pre-commit-hooks v2.1.10` source. Nine individual hook repos collapsed into a single consolidated source for general file checks, markdown, Rust (fmt/clippy/sort/machete/deny), shell (shfmt/shellcheck), typos, and ai-rulez governance. `taplo-format` and `biome-format` stay as separate repos. `rustdoc-lint`, `markdownlint-rumdl-strict`, and `rust-max-lines` are listed in the config but commented out with TODOs — scythe's current codebase trips each one (~449 missing-doc errors, 35 long-line markdown files, 4 source files over 1,000 LOC); each is its own focused remediation. A new `_typos.toml` allowlists SQL aliases (`ba`), a singularize edge case (`statu`), the typos default dictionary's surprise prefix entries (`CHEC`→`CHECK`, `SELEC`→`SELECT`) that fire on plural SQL keywords, and excludes lockfiles where hex commit hashes routinely trip false matches.
- Sibyl-driven Oracle integration test now reads `schema.sql` instead of `schema_full.sql`. `schema_full.sql` contained PL/SQL `CREATE SEQUENCE … INCREMENT BY …` blocks that sqlparser cannot parse; the trimmed `schema.sql` carries only the `CREATE TABLE` DDL scythe actually needs for type inference. The test database setup still uses `schema_full.sql` separately.

## [0.8.0] - 2026-05-26

### Added

- Kotlin `extension_functions` backend option (opt-in, default off) for `kotlin-jdbc` and `kotlin-r2dbc`. When enabled, query functions are generated as idiomatic Kotlin extension functions on the connection receiver (`fun Connection.getUser(id: Int)` called as `connection.getUser(id)`) with expression bodies for value-returning queries. `kotlin-r2dbc` is reworked into a `suspend` extension on `io.r2dbc.spi.Connection`, moving the connection lifecycle to the caller. (#43)
- PHP `namespace` backend option for `php-pdo` and `php-amphp`. Any value emits `namespace <value>;`; an empty string omits the declaration. Default remains `App\Generated`, so existing output is unchanged. Enables PSR-4 framework integration (Laravel, Symfony, etc.). (#46)

### Fixed

- Schema parser no longer crashes on psql client meta-commands. `pg_dump 18+` and `dbmate` emit `\restrict` / `\unrestrict` lines that are not SQL; scythe now strips any line whose first non-whitespace character is `\` before parsing, so plain-format Postgres 18 dumps are consumed as-is. (#49)
- `python-psycopg3`, `python-asyncpg`, and `python-aiomysql` now emit `import uuid` and `from typing import Any` when their type mappings use `uuid.UUID` / `dict[str, Any]`. Generated modules previously raised `NameError` on import. (#48)

## [0.7.0] - 2026-05-20

### Added

- `scythe-core` now captures unknown `-- @<name> <value>` annotation lines as `CustomAnnotation { name, value, line }` triples on `Annotations.custom` and `AnalyzedQuery.custom`. Lets crate consumers layer their own annotation vocabularies (e.g. HTTP routing metadata) on top of scythe without coupling the SQL compiler to any one domain. Native annotations (`@name`, `@returns`, `@param`, `@nullable`, `@nonnull`, `@json`, `@optional`, `@group_by`, `@deprecated`) are unaffected — only previously-ignored unknowns are captured.
- `scythe-core` gained an optional `serde` feature that adds `Serialize` / `Deserialize` derives to the public IR types (`AnalyzedQuery`, `AnalyzedColumn`, `AnalyzedParam`, `EnumInfo`, `CompositeInfo`, `CompositeFieldInfo`, `GroupByConfig`, `QueryCommand`, `Annotations`, `ParamDoc`, `JsonMapping`, `CustomAnnotation`). Off by default.
- `Catalog::tables_iter()` accessor returning `(&String, &Table)` pairs, complementing the existing `tables()` (which returns names only).

### Fixed

- sqlparser 0.62 compatibility: handle multi-alias select items, object-name insert targets, and unsupported table-query insert targets so `cargo clippy --workspace -- -D warnings` is clean.

## [0.6.13] - 2026-05-10

### Fixed

- Generated Rust code is now rustfmt-clean — scythe invokes rustfmt on generated `.rs` files to ensure long function signatures are properly formatted across multiple lines, eliminating unnecessary diffs when downstream projects run `cargo fmt`

## [0.6.12] - 2026-05-07

### Fixed

- The 0.6.11 ON CONFLICT preprocessor scanned the raw SQL byte string, so text inside `--` line comments and `'…'` literals could trigger the predicate-stripping path and chew into the surrounding INSERT body. The scanner now runs against an ASCII-uppercase mask where comments + string literals are replaced with same-length spaces, so positions still line up but only structural SQL is matched.

## [0.6.11] - 2026-05-07

### Fixed

- PostgreSQL: accept `INSERT … ON CONFLICT (cols) WHERE … DO …` (the index-inference form for partial unique indexes). sqlparser-rs through 0.61 doesn't recognise the predicate, so scythe now strips it for the parser pass while keeping the original SQL for codegen and runtime, where Postgres validates and uses the predicate to pick the matching partial index. Mirrors the existing dialect-preprocess pattern used for Oracle and MSSQL.

## [0.6.10] - 2026-05-06

### Fixed

- Clippy warnings in `scythe-lint` style rules (`collapsible_match`) and `typescript-postgres` backend (`unnecessary_sort_by`)

### Changed

- Fixture data for pending engines (MSSQL, Oracle, Redshift, Snowflake) moved from `engines_pending/` to `testing_data/engines_pending/` — all fixtures now under one directory
- Updated pre-commit hooks: ai-rulez v4.1.6, rumdl v0.1.88, cargo-sort v2.1.4
- Bumped integration test dependencies: `rand` 0.8.5 → 0.8.6, `pgx/v5` 5.7.4 → 5.9.2, `gosnowflake` 1.10.1 → 1.13.3, `snowflake-sdk` 1.15.0 → 2.0.4, `snowflake-jdbc` 3.16.1 → 4.0.2

## [0.6.9] - 2026-04-15

### Fixed

- `scythe fmt` and `scythe lint` now auto-detect SQL dialect from `scythe.toml` when files are passed directly (e.g. by pre-commit hooks)
- PHP amphp: autoload vendor deps, use `query()` instead of `exec()`
- Ruby SQLite: handle `:exec` CreateUser/CreateOrder with post-insert fetch
- PHP SQLite: pass `status` param to `createUser`
- Oracle CI: install Instant Client SDK headers for ruby-oci8
- Snowflake CI: simplified to Python fakesnow only (no Docker emulator)
- Kotlin SQLite: Float literal types for total values
- Elixir jamdb Oracle: use `DBConnection.execute` and `schema_full.sql`
- Elixir Ecto: use Postgrex directly, fix `:one` empty result handling
- MariaDB C#: `GetValue().ToString()` for UUID columns (was `GetString()`)
- Oracle Go: EZ Connect format (`//host:port/service`) for godror

## [0.6.8] - 2026-04-15

### Added

- MSSQL integration tests across 10 backends (Rust tiberius, Python pyodbc, Go go-mssqldb, TypeScript mssql, Java JDBC, Kotlin JDBC, C# SqlClient, Elixir TDS, Ruby TinyTds, PHP PDO)
- Redshift integration tests across 13 backends (all PostgreSQL-compatible drivers with Redshift-specific manifests)
- Snowflake integration tests across 7 backends (Python, TypeScript, Go, Java, Kotlin, C#, PHP)
- MSSQL CI job with SQL Server 2022 Docker
- Redshift CI job using PostgreSQL container with PG-compatible schema
- Snowflake CI job with snowflake-emulator Docker + fakesnow for Python
- MSSQL `OUTPUT INSERTED` preprocessing: converts to `RETURNING` for parser, preserves original SQL in codegen
- Redshift `IDENTITY(N,N)` schema preprocessing: strips before parsing
- Snowflake type mappings: `TIMESTAMP_NTZ`, `TIMESTAMP_TZ`, `TIMESTAMP_LTZ`, `VARIANT`
- 89 total integration test backends (up from 69)

### Fixed

- CI: `libaio1` → `libaio1t64` for Ubuntu 24.04 (Oracle job)
- CI: SQLite `create_if_missing(true)` + `touch` step
- CI: removed committed macOS `.bundle/config`
- Go codegen: `@pN` placeholder rewriting for MSSQL
- Rust tiberius codegen: `Compat<TcpStream>` type, `&dyn ToSql` param binding, string `FromSql` handling
- Ruby TinyTds codegen: type-aware param escaping (integers/booleans not escaped)
- TypeScript mssql codegen: explicit `sql.*` type bindings for params
- Template fixes for Redshift (no enums, `schema_pg_compat.sql`, status as string)
- Elixir: `elixirc_paths` includes `generated/` for all backends
- TypeScript: `String()` coercion for decimal total comparisons

### Unverified / Skipped in CI

The following backends have codegen support but are **not tested in CI** due to driver/infra limitations:

**MSSQL:**

- `elixir-tds` — Elixir `tds` library parameter type encoding fails ([#28](https://github.com/Goldziher/scythe/issues/28))

**Oracle:**

- `elixir-jamdb` — `DBConnection.ConnectionPool` dispatch error with `jamdb_oracle`
- `ruby-oci8` — native gem requires Oracle Instant Client SDK headers not available in CI

**SQLite:**

- `php-pdo-sqlite` — generated `createUser` param count mismatch with test template

**Snowflake** ([#27](https://github.com/Goldziher/scythe/issues/27)):

`python-snowflake`, `typescript-snowflake`, and `go-gosnowflake` all run in CI against a shared
[fakesnow](https://github.com/tekumara/fakesnow) server
(`integration_tests/fakesnow/fakesnow_server.py`) — gosnowflake connects with `protocol=http&insecureMode=true`
to skip TLS/OCSP the same way the Node driver does. The remaining three are still excluded:

- `java-jdbc-snowflake` / `kotlin-jdbc-snowflake` — both use the snowflake-jdbc driver, which fakesnow forces
  into its JSON result format (fakesnow has no Arrow chunk-download endpoint). snowflake-jdbc's JSON-format
  `ResultSet` doesn't implement `getObject(int, LocalDateTime.class)`, so any query touching a `TIMESTAMP_NTZ`
  column throws regardless of how the connection is configured. Enabling these needs an Arrow chunk-download
  endpoint in `fakesnow_server.py`; the JDBC-side wiring (insecure TLS URL parameters) was deliberately not
  landed, since it can't be verified end to end until that blocker is lifted.
- `csharp-snowflake` — not attempted. The Snowflake.Data driver needs its own TLS/OCSP and result-format
  investigation, which was not carried out, so no claim is made either way about whether it can work.
- `php-pdo-snowflake` — genuinely uncoverable in CI: `composer.json` only declares `ext-pdo_odbc`, and the
  proprietary `pdo_snowflake` PHP extension isn't installable through Composer, PECL, or any standard CI
  package manager. It requires Snowflake's closed-source ODBC driver preinstalled on the runner.

## [0.6.7] - 2026-04-12

### Added

- Oracle integration tests across 9 backends (Python oracledb, TypeScript oracledb, Go godror, Java JDBC, Kotlin JDBC, C# Oracle, Elixir jamdb, Ruby oci8, Rust sibyl)
- Oracle CI job with Oracle XE 21 and Instant Client
- Oracle SQL support: `:N` placeholder preprocessing, `RETURNING ... INTO` output bind codegen
- Oracle `orders.sql` queries with `RETURNING INTO` support
- `structs_only` option for Rust sqlx backend (skips `sqlx::query!()` macros that require compile-time DB)

### Changed

- Java codegen: emit `package generated;` and `public class Queries { ... }` wrapper — eliminates hand-written wrapper files
- Kotlin codegen: emit `package generated` header
- Java output path: `src/main/java/generated/Queries.java`; Kotlin: `src/main/kotlin/generated/queries.kt`
- Rust sqlx integration tests output to `src/queries.rs` with `structs_only` mode
- Oracle dialect uses `OracleDialect` from sqlparser (was `GenericDialect`)

### Fixed

- Go database-sql MySQL: fixed connection failure when `MYSQL_URL` uses `mysql://` URL format
- Ruby mysql2 MySQL: regenerated code to use `stmt.affected_rows` (fixes incorrect `DELETE` row counts)
- Java/Kotlin JDBC: enum columns read via `valueOf(toUpperCase())` instead of broken `getObject()`
- Java/Kotlin JDBC: PostgreSQL enum params use `setObject(Types.OTHER)`, others use `setString(getValue())`
- Java/Kotlin JDBC MariaDB: `RETURNING` queries use `execute()` + `getResultSet()` (MySQL Connector/J doesn't support `executeQuery()` for DML RETURNING)
- Rust sqlx MariaDB: UUID columns cast to `CHAR` in all queries (sqlx can't decode MariaDB BINARY UUID)
- Rust sqlx MariaDB/MySQL: use `last_insert_id()` from result instead of `LAST_INSERT_ID()` SQL function (pool connection mismatch)
- Rust sqlx: `raw_sql()` for multi-statement schema loading (PG and SQLite)
- MariaDB manifests: UUID mapped to `String` for Rust sqlx, Java JDBC, Kotlin JDBC (drivers return String, not UUID object)
- Java imports: `java.time.*` wildcard for all temporal types

## [0.6.6] - 2026-04-12

### Added

- MariaDB integration tests across all 11 supported backends (Rust sqlx, Python aiomysql, TypeScript mysql2, Go database/sql, Java JDBC, Kotlin JDBC, C# MySqlConnector, Elixir MyXQL, Ruby mysql2, Ruby trilogy, PHP PDO)
- MariaDB CI job running all 11 backends against MariaDB 11
- MariaDB `orders.sql` queries with `INSERT...RETURNING` support

## [0.6.5] - 2026-04-12

### Added

- Java JDBC and Kotlin JDBC: Oracle backend support

### Fixed

- tokio-postgres: enums now implement `FromSql` and `ToSql` traits natively, enabling direct use as query parameters and row fields without manual string conversion
- Ruby mysql2: `affected_rows` now called on the statement instead of the client, fixing incorrect return values for exec queries

## [0.6.4] - 2026-04-10

### Added

- Integration tests now run all generated code against real databases (PostgreSQL, MySQL, SQLite) across all 39 backends and 10 languages
- CI split into 3 parallel jobs (PostgreSQL, MySQL, SQLite) covering all backends
- New MySQL/SQLite SQL queries: GetUserOrders, CountUsersByStatus, GetUserWithTags

### Fixed

- tokio-postgres: enum parameters now use `::text::enum_name` casts for proper PostgreSQL enum handling
- tokio-postgres: enum columns in SELECT/RETURNING use `::text` cast for correct deserialization
- sqlx: RETURNING clauses now include enum type annotations (`"status: UserStatus"`)
- sqlx: aggregate functions (COUNT, SUM) get non-null override annotations (`"column_name!"`)
- C# Npgsql: enum extension methods moved to top-level static classes (fixes CS1109)
- C# Microsoft.Data.Sqlite: fixed type mappings (int32->long, float32->double for SQLite)
- Elixir exqlite: updated to Exqlite 0.36 prepare/bind/step API
- Elixir myxql/exqlite/ecto: generated code now properly wrapped in `defmodule`
- Python aiomysql: `?` placeholders correctly rewritten to `%s`
- Go pgx: added missing `time` and `decimal` imports in generated code
- Ruby trilogy: parameterized queries use string interpolation (trilogy lacks prepared statement support)
- TypeScript pg-zod: enum columns use correct Zod schema references

## [0.6.3] - 2026-04-10

### Added

- `fmt` and `lint` commands now auto-detect the SQL dialect from the config `engine` field (CLI `--dialect` flag still takes precedence)

### Fixed

- Sqruff rule `LT01` excluded by default — it incorrectly splits compound operators (`>=`, `<=`, `<@`)
- Compound operators inside CHECK constraints no longer get split by the formatter (e.g., `>=` becoming `> =`)

## [0.6.2] - 2026-04-10

### Changed

- tokio-postgres: `from_row` is now infallible (returns `Self` instead of `Result`) matching tokio-postgres `row.get()` conventions
- tokio-postgres: all query functions uniformly return `Result<T, tokio_postgres::Error>` instead of mixed error types
- tokio-postgres: extracted `ERROR_TYPE` constant to reduce string duplication in signatures

### Fixed

- `:opt` command now correctly generates row structs (was missing from struct generation match)

## [0.6.1] - 2026-04-10

### Added

- `:opt` query command across all backends — returns optional/nullable single row (distinct from `:one` which expects exactly one row)
- Serde and custom derive support for tokio-postgres backend via `serde` and `derive` options
- `apply_options()` method on tokio-postgres backend for runtime configuration
- `is_column_nullable()` helper on analyzer scope for nullable column lookups
- `collect_param_from_expr_with_type_nullable()` for nullable-aware parameter collection
- `version:sync` task in Taskfile for updating all crate versions at once

### Changed

- tokio-postgres: `client` parameter now accepts `&(impl GenericClient + Sync)` instead of concrete `&Client`
- tokio-postgres: batch functions no longer wrap operations in implicit transactions

### Fixed

- INSERT parameter analysis now propagates column nullability to parameters
- Changelog retroactively aligned with Cargo.toml version history (0.1.0–0.6.0)

## [0.6.0] - 2026-04-08

### Added

- Microsoft SQL Server engine (6 backends: tiberius, pyodbc, mssql, sqlclient, tiny_tds, tds)
- Oracle Database engine (6 backends: sibyl, oracledb, godror, oracle, oci8, jamdb)
- MariaDB engine with native UUID support, RETURNING clause, and dedicated manifests
- Amazon Redshift engine (PostgreSQL-based with SUPER type support)
- Snowflake engine with VARIANT/OBJECT/ARRAY types
- 17 new database backends and 51 type mapping manifests
- Pre-commit/prek hooks for scythe users

### Changed

- Flattened docs structure for better organization
- Expanded to 10 total databases with 70+ backend drivers across 10 languages

### Fixed

- Extracted shared `rewrite_pg_placeholders` function (eliminated 26+ duplicated functions)
- Extracted shared `load_or_default_manifest` function (eliminated 49 duplicated code blocks)
- CockroachDB documentation TOML snippet duplicate key issue
- Python DuckDB missing datetime import
- TypeScript DuckDB import type issue
- Go godror PascalCase conversion issue
- Go unconditional imports problem
- SQLx hardcoded PgPool issue
- Tiberius unwrap error handling
- Kotlin wasNull null handling
- Ruby batch operation fix
- Sibyl error swallowing issue
- Go `interface{}` updated to `any` keyword

## [0.5.0] - 2026-04-08

### Added

- CockroachDB engine support
- DuckDB engine support
- `:grouped` operation support
- Kotlin Exposed backend
- R2DBC backend support
- Homebrew bottles for distribution
- Integration test generator for all 39 backend test suites

## [0.4.0] - 2026-04-08

### Added

- Real `:batch` operations across all backends
- PHP AMPHP backend
- Custom type overrides feature
- `@optional` annotation support
- Elixir Ecto backend
- Ruby Trilogy backend
- Pydantic/msgspec row types for Python
- Zod v4 schemas for TypeScript
- GenOptions infrastructure for per-backend configuration

### Changed

- Extended Quick Start documentation with all 10 languages

## [0.3.0] - 2026-04-07

### Added

- Snippet-runner tool for validating documentation code snippets across 13 languages
- PHP namespace support and Generator for `:many` queries
- C# SQLite async API
- Ruby module `Queries` encapsulation across all 3 backends

### Changed

- C# all backends: Enum.TryParse with descriptive InvalidOperationException
- Python aiosqlite: Decimal maps to `decimal.Decimal` instead of float
- Go database-sql MySQL: Decimal maps to float64
- Ruby: SCREAMING_SNAKE_CASE enum variants
- PHP: Final class `Queries` wrapper

### Fixed

- 8 backend-specific fixes across PHP, Ruby, C#, Rust, Python, and Go

## [0.2.0] - 2026-04-07

### Added

- Engine-aware backend architecture — `get_backend(name, engine)` loads engine-specific manifests
- 12 new language backends for MySQL and SQLite: go-database-sql, python-aiomysql, python-aiosqlite, typescript-mysql2, typescript-better-sqlite3, ruby-mysql2, ruby-sqlite3, csharp-mysqlconnector, csharp-microsoft-sqlite, elixir-myxql, elixir-exqlite
- Multi-backend CLI config via `[[sql.gen]]` array syntax in scythe.toml
- Full MySQL support across all 10 languages (Rust, Go, Python, TypeScript, Java, Kotlin, C#, Elixir, Ruby, PHP)
- Full SQLite support across all 10 languages
- 33 real integration tests against PostgreSQL, MySQL, and SQLite
- `supported_engines()` method on CodegenBackend trait for engine validation
- `manifest()` method on CodegenBackend trait for direct manifest access
- `file_footer()` method on CodegenBackend trait for class wrappers (C#)
- Engine-specific manifest files for multi-DB backends (java-jdbc, kotlin-jdbc, php-pdo, rust-sqlx)
- Docker Compose setup for integration testing (PostgreSQL + MySQL)

### Changed

- `get_backend()` now requires engine parameter for database-aware code generation
- Backend constructors accept engine parameter and load appropriate manifests
- PG-only backends reject non-PostgreSQL engines with clear error messages

### Fixed

- Python codegen: multiline SQL now uses triple-quoted strings
- Python codegen: added missing `import decimal` to file headers
- TypeScript pg codegen: multiline SQL now uses backtick template literals
- C# codegen: generated code now wrapped in `public static class Queries { }`
- C# codegen: enum parameters use `.ToString().ToLower()` with `::enum_type` SQL cast
- C# codegen: enum columns deserialized via `Enum.Parse<T>(reader.GetString(i), true)`
- PHP codegen: MySQL `?` placeholders use positional arrays instead of named params
- PHP codegen: enum params use `->value`, enum columns use `::from()`, DateTimeImmutable for timestamps
- Go codegen: added missing `time` and `decimal` imports to file header
- Java codegen: added import statements to file header
- Ruby mysql2 codegen: `affected_rows` called on statement instead of client

## [0.1.0] - 2026-04-06

### Added

- SQL-to-code generation for 13 language backends:
  - Rust (sqlx, tokio-postgres)
  - Python (psycopg3, asyncpg)
  - TypeScript (postgres.js, pg)
  - Go (pgx v5)
  - Java (JDBC with records)
  - Kotlin (JDBC with data classes)
  - C# (Npgsql with records)
  - Elixir (Postgrex with defstruct)
  - Ruby (pg gem with Data.define)
  - PHP (PDO with readonly classes)
- Database dialect support: PostgreSQL, MySQL, SQLite
- SQL annotation system (@name, @returns, @param, @nullable, @nonnull, @json, @deprecated)
- Smart type inference with nullability propagation (JOIN, COALESCE, aggregates, CASE)
- Language-neutral type vocabulary with per-backend type mapping via manifest.toml
- 93 SQL lint rules (22 scythe-specific + 71 via sqruff integration)
- SQL formatting via sqruff integration
- CLI commands: generate, check, lint, fmt, migrate
- sqlc migration tool (convert sqlc.yaml to scythe.toml, migrate query annotations)
- 275 JSON test fixtures with auto-generated test code
- Real language tool validation (ruff, biome, gofmt, ktlint, ruby -c, php -l)
- Template-based backend architecture (manifest.toml + MiniJinja templates)
- Trait-based CodegenBackend for extensible language support
