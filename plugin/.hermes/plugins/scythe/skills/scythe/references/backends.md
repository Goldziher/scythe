<!--
AI-RULEZ :: GENERATED FILE — DO NOT EDIT
Content-Hash: blake3:39cd00357039003433d2abb05dfdce3fba4e042d5ad3880f91a616b5167176e1
Source-Hash: blake3:3cd6aed06935320c6320737123cfd768c9588885b5abdd52291029c2a99d78c4
Schema-Version: v1
-->

# Backends Reference

Scythe provides 62 selectable backend names across 11 language names and 10 database engines, implemented by 52 `CodegenBackend` types -- the ten `javascript-*` names are a JSDoc emit mode on the matching TypeScript backend, not separate implementations.

## Language Coverage

| Language | PostgreSQL | MySQL | SQLite | DuckDB | CockroachDB | MSSQL | Oracle | MariaDB | Redshift | Snowflake |
|----------|-----------|-------|--------|--------|-------------|-------|--------|---------|----------|-----------|
| Rust | sqlx, tokio-postgres | sqlx | sqlx | -- | sqlx, tokio-postgres | tiberius | sibyl | sqlx | sqlx, tokio-postgres | -- |
| Python | psycopg3, asyncpg | aiomysql | aiosqlite | duckdb | psycopg3, asyncpg | pyodbc | oracledb | aiomysql | psycopg3, asyncpg | snowflake-connector |
| TypeScript | postgres.js, pg, kysely | mysql2, kysely | better-sqlite3, node:sqlite, sqlite-wasm, kysely | duckdb-node | postgres.js, pg, kysely | mssql, kysely | oracledb | mysql2, kysely | postgres.js, pg, kysely | snowflake-sdk |
| JavaScript | postgres.js, pg | mysql2 | better-sqlite3, node:sqlite, sqlite-wasm | duckdb-node | postgres.js, pg | mssql | oracledb | mysql2 | postgres.js, pg | snowflake-sdk |
| Go | pgx | database/sql | database/sql | database/sql | pgx | go-mssqldb | godror | database/sql | pgx | gosnowflake |
| Java | JDBC, R2DBC | JDBC, R2DBC | JDBC, R2DBC | JDBC | JDBC, R2DBC | JDBC | JDBC | JDBC, R2DBC | JDBC | JDBC |
| Kotlin | JDBC, R2DBC, Exposed | JDBC, R2DBC | JDBC, R2DBC | JDBC | JDBC, R2DBC, Exposed | JDBC | JDBC | JDBC, R2DBC | JDBC | JDBC |
| C# | Npgsql | MySqlConnector | Microsoft.Data.Sqlite | -- | Npgsql | Microsoft.Data.SqlClient | ODP.NET | MySqlConnector | Npgsql | Snowflake.Data |
| Elixir | Postgrex, Ecto | MyXQL | Exqlite | -- | Postgrex, Ecto | tds | jamdb_oracle | MyXQL | Postgrex | -- |
| Ruby | pg | mysql2, Trilogy | sqlite3 | -- | pg | tiny_tds | ruby-oci8 | mysql2, Trilogy | pg | -- |
| PHP | PDO, AMPHP | PDO, AMPHP | PDO | -- | PDO, AMPHP | PDO | -- | PDO, AMPHP | PDO | PDO |

The CockroachDB column matches the PostgreSQL column exactly, by construction:
`normalize_engine` folds `cockroachdb` and `crdb` into `postgresql` before a
backend's engine support is consulted, so every PostgreSQL backend is also a
CockroachDB backend. Redshift does not fold that way -- it stays a distinct
engine requiring a per-backend `*.redshift.toml` manifest, which is why fewer
backends offer it.

R2DBC covers PostgreSQL, MySQL, MariaDB and SQLite only. It does *not* cover
MSSQL or Oracle -- `supported_engines()` rejects both engines, and no
MSSQL/Oracle manifests ship for `java-r2dbc` or `kotlin-r2dbc` (see
[#105](https://github.com/Goldziher/scythe/issues/105)).

`kysely` (backend `typescript-kysely`) is dialect-parameterised: it compiles to Kysely's `sql` tag, which renders whatever placeholder syntax the connected `Dialect` needs at runtime, so one generated call site runs against any Kysely dialect. Scythe pins and tests five dialects -- PostgreSQL, MySQL, SQLite, MSSQL, MariaDB -- plus a Redshift manifest that reuses the PostgreSQL dialect. Third-party dialects (libsql, PlanetScale, Cloudflare D1, Neon, PGlite, and `node:sqlite` / `@sqlite.org/sqlite-wasm` used as a Kysely dialect) are wire-compatible but not pinned or tested by scythe.

`typescript-node-sqlite` and `typescript-wasm-sqlite` (and their `javascript-node-sqlite` / `javascript-wasm-sqlite` counterparts) generate synchronous code (plain `export function`, no `async`, no `Promise`), unlike every other TypeScript/JavaScript backend. `typescript-node-sqlite` and `javascript-node-sqlite` require `--experimental-sqlite` on Node 22 and are unflagged from Node 23.4 onward.

The JavaScript row is `javascript-postgres`, `javascript-pg`, `javascript-mysql2`, `javascript-better-sqlite3`, `javascript-duckdb`, `javascript-node-sqlite`, `javascript-wasm-sqlite`, `javascript-mssql`, `javascript-oracledb`, and `javascript-snowflake` -- a JSDoc emit mode on the matching TypeScript backend, not separate backends. Output is `queries.js`: plain ESM, no driver import for most (handles are typed inline as `import("pg").PoolClient` in `@param`), row types as `@typedef {object}` with nullable columns always `{T | null}`. `javascript-mssql` and `javascript-oracledb` are the exception: they keep a real runtime driver import (`import sql from "mssql"` / `import oracledb from 'oracledb'`) because generated bodies read driver constants (`sql.Int`, `oracledb.BIND_OUT`, ...) as values, not just as types, and their handle types (`sql.ConnectionPool`, `oracledb.Connection`) resolve through that same import rather than an `import("...")` type-only spelling. `row_type = "zod"`, `outer_join_unions`, and `field_case = "camelCase"` are hard errors there, each naming the TypeScript backend to use instead; `structs_only` and `field_case = "snake_case"` work. `typescript-kysely` is the only TypeScript backend with no JavaScript counterpart.

## Backend Names

Use these exact names in `[[sql.gen]] backend = "..."`:

### PostgreSQL

`rust-sqlx`, `rust-tokio-postgres`, `python-psycopg3`, `python-asyncpg`, `typescript-postgres`, `typescript-pg`, `typescript-kysely`, `javascript-postgres`, `javascript-pg`, `go-pgx`, `java-jdbc`, `java-r2dbc`, `kotlin-jdbc`, `kotlin-r2dbc`, `kotlin-exposed`, `csharp-npgsql`, `elixir-postgrex`, `elixir-ecto`, `ruby-pg`, `php-pdo`, `php-amphp`

### MySQL

`rust-sqlx`, `python-aiomysql`, `typescript-mysql2`, `typescript-kysely`, `javascript-mysql2`, `go-database-sql`, `java-jdbc`, `java-r2dbc`, `kotlin-jdbc`, `kotlin-r2dbc`, `csharp-mysqlconnector`, `elixir-myxql`, `ruby-mysql2`, `ruby-trilogy`, `php-pdo`, `php-amphp`

### SQLite

`rust-sqlx`, `python-aiosqlite`, `typescript-better-sqlite3`, `typescript-node-sqlite`, `typescript-wasm-sqlite`, `typescript-kysely`, `javascript-better-sqlite3`, `javascript-node-sqlite`, `javascript-wasm-sqlite`, `go-database-sql`, `java-jdbc`, `java-r2dbc`, `kotlin-jdbc`, `kotlin-r2dbc`, `csharp-microsoft-sqlite`, `elixir-exqlite`, `ruby-sqlite3`, `php-pdo`

### DuckDB

`python-duckdb`, `typescript-duckdb`, `javascript-duckdb`, `go-database-sql`, `java-jdbc`, `kotlin-jdbc`

### CockroachDB

Use the PostgreSQL backend list above. `normalize_engine` maps `cockroachdb` and
`crdb` to `postgresql`, so backend selection matches PostgreSQL.

### MSSQL

`rust-tiberius`, `python-pyodbc`, `typescript-mssql`, `typescript-kysely`, `javascript-mssql`, `go-database-sql`, `java-jdbc`, `kotlin-jdbc`, `csharp-sqlclient`, `ruby-tiny-tds`, `php-pdo`, `elixir-tds`

### Oracle

`rust-sibyl`, `python-oracledb`, `typescript-oracledb`, `javascript-oracledb`, `go-godror`, `java-jdbc`, `kotlin-jdbc`, `csharp-oracle`, `ruby-oci8`, `elixir-jamdb`

`php-pdo` does not support Oracle.

### MariaDB

`rust-sqlx`, `python-aiomysql`, `typescript-mysql2`, `typescript-kysely`, `javascript-mysql2`, `go-database-sql`, `java-jdbc`, `java-r2dbc`, `kotlin-jdbc`, `kotlin-r2dbc`, `csharp-mysqlconnector`, `elixir-myxql`, `ruby-mysql2`, `ruby-trilogy`, `php-pdo`, `php-amphp`

### Redshift

`rust-sqlx`, `rust-tokio-postgres`, `python-psycopg3`, `python-asyncpg`, `typescript-pg`, `typescript-postgres`, `typescript-kysely`, `javascript-pg`, `javascript-postgres`, `go-pgx`, `java-jdbc`, `kotlin-jdbc`, `csharp-npgsql`, `elixir-postgrex`, `ruby-pg`, `php-pdo`

### Snowflake

`python-snowflake`, `typescript-snowflake`, `javascript-snowflake`, `go-gosnowflake`, `java-jdbc`, `kotlin-jdbc`, `csharp-snowflake`, `php-pdo`

## Row Type Options

| Language | Backend | row_type Values |
|----------|---------|----------------|
| Python | all Python backends | `dataclass` (default), `pydantic`, `msgspec` |
| TypeScript | all TS backends | `interface` (default), `zod` |
| JavaScript | all `javascript-*` backends | JSDoc `@typedef` only -- `zod` is rejected |

```toml
[[sql.gen]]
backend = "python-psycopg3"
output = "src/generated"
row_type = "pydantic"
```

## structs_only Option

`structs_only = "true"` emits only row types (interfaces/Zod schemas, enums, composites) and suppresses query functions and the driver import. Supported by `rust-sqlx` and every TypeScript backend. Combine with `row_type = "zod"` for a types-only package with no driver dependency:

```toml
[[sql.gen]]
backend = "typescript-pg"
output = "src/generated/types"
row_type = "zod"
structs_only = "true"
```

## TypeScript Options

- `bigint` (`typescript-pg`, `javascript-pg`): `string` (default), `number` or `bigint`. For `number` and `bigint` call the exported `registerScytheTypeParsers(types)` once at start-up, or `int8` values stay strings.
- `zod_parse` (`typescript-pg` only): `"true"` returns `Schema.parse(row)`; requires `row_type = "zod"`.
- `output_layout` (TypeScript backends, not `javascript-*`): `single` (default) or `per_file`, one module per query file plus `_common.ts`. `scythe check` reports SC-PRV08 for a generated module no query file maps to, and `scythe generate` deletes such stale modules (only files with a matching scythe provenance header).
- `json_types_import` (TypeScript backends, not `javascript-*`): module the `-- @json` types are imported from; emits one `import type { ... } from "<module>";` of the referenced non-built-in types, none when no `@json` type is used.

```toml
[[sql.gen]]
backend = "typescript-pg"
output = "src/generated"
row_type = "zod"
zod_parse = "true"
bigint = "number"
output_layout = "per_file"
```

## Type Resolution

```text
SQL type  -->  neutral type  -->  language type
SERIAL         int32              i32 (Rust) / int (Python) / number (TS)
TIMESTAMPTZ    datetime_tz        chrono::DateTime<Utc> / datetime / Date
TEXT[]         array<string>      Vec<String> / list[str] / string[]
user_status    enum::user_status  UserStatus (all languages)
```
