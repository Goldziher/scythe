---
description: Generate type-safe database access code from annotated SQL; configure scythe.toml, select drivers, lint or format SQL, and migrate sqlc projects.
name: scythe
license: MIT
---

<!--
AI-RULEZ :: GENERATED FILE — DO NOT EDIT
Content-Hash: blake3:0d525df4177e8a279dc5c3359820009ce75a6229d10b34cc435010fc60dc32fb
Source-Hash: blake3:be60081a5b06406d9ea29628b164232d1d1316c846993a52d479e9596b7c835c
Schema-Version: v1
-->

# Scythe SQL-to-Code Generator

Scythe compiles annotated SQL into type-safe database access code. You write SQL queries with annotations, scythe generates the boilerplate -- structs, functions, type mappings -- for Rust, Python, TypeScript, JavaScript, Go, Java, Kotlin, C#, Elixir, Ruby and PHP across ten database engines. Built-in linting and formatting catch SQL bugs before they ship.

Use this skill when:

- Writing SQL queries with scythe annotations (`@name`, `@returns`, `@optional`, etc.)
- Configuring `scythe.toml` for code generation
- Choosing which backend driver to use for a language/database combination
- Linting or formatting SQL files
- Setting up pre-commit hooks for SQL quality
- Migrating from sqlc to scythe

## Installation

```bash
cargo install scythe-cli
# or
brew install Goldziher/tap/scythe
```

## Quick Start

**1. Write annotated SQL:**

```sql
-- @name GetUserById
-- @returns :one
SELECT id, name, email FROM users WHERE id = $1;
```

**2. Configure `scythe.toml`:**

```toml
[scythe]
version = "1"

[[sql]]
name = "main"
engine = "postgresql"
schema = ["sql/schema/*.sql"]
queries = ["sql/queries/*.sql"]

[[sql.gen]]
backend = "rust-sqlx"
output = "src/generated"
```

**3. Generate code:**

```bash
scythe generate
```

## CLI Commands

```bash
scythe generate [--config <path>] [--strict]   # Generate code (default: scythe.toml)
scythe check [--config <path>]                 # Validate SQL without generating
scythe lint [--config <path>] [--fix] [files]  # Lint SQL files
scythe audit [--config <path>] [files]         # Security scan (SC-SEC*)
scythe inspect [database_url]                  # Operational checks on a live database
scythe snapshot [-o path] [--check]            # Live schema as a replayable DDL file
scythe fmt [--config <path>] [--check] [--exclude <glob>] [files] # Format SQL files
scythe migrate apply|status|baseline|verify    # Run and track PostgreSQL, MySQL or SQLite migrations
scythe migrate [sqlc_config]                   # Convert sqlc project
```

| Flag | Commands | Description |
|------|----------|-------------|
| `-c, --config` | all except `migrate [sqlc_config]` | Path to config file (default: `scythe.toml`) |
| `--fix` | lint | Auto-fix violations |
| `--exclude <glob>` | fmt | Leave matching files untouched; repeatable, adds to `[fmt] exclude` |
| `--strict` | generate | Run the `check` query rules before writing anything; exit 2 on error-severity findings (also `strict = true` under `[scythe]`) |
| `--validate-output` | generate | Validate each target's output with the language's real compiler/linter; exit 2 on failure |
| `--allow-output-escape` | generate | Allow a `[[sql.gen]]` `output` outside the project root |
| `--check` | fmt | Check without modifying (exit 1 if changes needed) |
| `--check` | snapshot | Compare the `--output` file with the live schema instead of writing it; exit 2 when stale |
| `--schema`, `--exclude-schema`, `--exclude`, `--comments` | snapshot | Pick the schemas and objects written (objects matching `[check] ignore_objects`, and scythe's `scythe_schema_migrations` table, are left out too); `--comments` also writes `COMMENT ON` |
| `--diff` | fmt | Show unified diff of changes |
| `--dialect` | lint, fmt, audit, inspect | SQL dialect: `postgres`, `mysql`, `sqlite`, `mssql`, `oracle`, `snowflake` |
| `--database-url` | snapshot | Live PostgreSQL database to read (else `$DATABASE_URL`, then `$SCYTHE_DATABASE_URL`) |
| `--from node-pg-migrate[=schema.table]` | migrate baseline | Import node-pg-migrate's history table (PostgreSQL only); the run order must hold only up files (`migration_format = "updown"` or an `*.up.sql` glob) |
| `--allow-out-of-order` | migrate baseline (with `--from`) | Import a history that has gaps instead of exiting 2; the gap files stay pending, so `apply` and `verify` need `--allow-out-of-order` too. A recorded name without a file always exits 2: use `baseline <version>` |
| `--check` | migrate status | Exit 3 when a file is pending or changed or a recorded version has no file |
| `--database-url` | migrate apply/status/baseline/verify | Database to migrate (PostgreSQL, MySQL, or a SQLite file; PostgreSQL TLS follows `sslmode`) |
| `--audit`, `--allow-out-of-order` | migrate apply (`--allow-out-of-order` also verify) | Audit pending files first; accept a pending file that sorts before the latest applied one |
| `--database-url` | check | Verify types and detect schema drift against a live database (PostgreSQL only) |
| `--database-url` | lint | Also run the live-database `inspect` checks as part of `lint` (PostgreSQL or MySQL/MariaDB) |
| `--format` | check, lint, audit, inspect | `human` (default), `sarif`, `json`, `github`, `junit`, `gitlab`, `gcc` (alias `compact`); see [Output formats](references/cli-reference.md#output-formats) |
| `-o, --output` | check, lint, audit, inspect, snapshot | Write findings, or the snapshot DDL, to a file instead of stdout |
| `--severity` | audit, inspect | Drop findings below `off`, `warn`, or `error` |
| `--explain-locks` | audit | Print the lock each DDL statement of the explicit PostgreSQL files takes, what it blocks and whether it rewrites the table; runs no rule and rejects `--format` other than human, `--severity`, `--exit-zero` and `--ignore-suppressions` |
| `--exit-zero` | check, lint, audit, inspect | Exit 0 even when error-severity findings are present |
| `files...` | lint, fmt, audit | Specific SQL files (if empty, uses config) |

**Exit codes:** 0 clean, **2** on error-severity findings from `check`, `lint`,
`audit` or `inspect`, or a stale file under `snapshot --check` (which has no `--exit-zero`), or a refused `migrate baseline --from` (a missing file, a gap or a duplicate name; an engine other than PostgreSQL exits 1), **3** when `migrate status --check` finds a pending or changed file or a recorded version without a file, 1 on operational failure (unreadable config or I/O error). Query parse and
analysis findings from `check`, `lint` and `audit` use exit 2. `--exit-zero` collapses 2 to 0 and leaves 1 alone. Findings failures and
"scythe could not run" are deliberately distinguishable, so CI never mistakes a
crashed run for a clean one.

See [references/cli-reference.md](references/cli-reference.md) for the full flag
tables.

## Annotations

All annotations use `-- @` prefix in SQL comments.

| Annotation | Required | Description |
|------------|----------|-------------|
| `@name QueryName` | Yes | Names the generated function and struct |
| `@returns :type` | Yes | Return type: `:one`, `:opt`, `:many`, `:exec`, `:exec_result`, `:exec_rows`, `:batch`, `:grouped` |
| `@group_by table.column` | With `:grouped` | Specifies parent table for grouped results |
| `@optional param` | No | Makes a parameter optional (SQL rewritten to skip filter when NULL) |
| `@param name: desc` | No | Documents a parameter |
| `@nullable col1, param, $N` | No | Forces columns or parameters to be nullable (SQL unchanged) |
| `@nullable_elements param, $N` | No | Allows NULL elements in an array parameter |
| `@nonnull col1, param, $N` | No | Forces columns or parameters to be non-nullable |
| `@json col = TypeName` | No | Maps column (or `$N` / parameter) to typed JSON struct |
| `@row Name` | No | Names the row type a query returns so queries can share one declaration (TypeScript backends; needs `:one`, `:opt` or `:many`) |
| `@deprecated message` | No | Marks query as deprecated |

### @returns values

| Value | Description |
|-------|-------------|
| `:one` | Exactly one row (SELECT ... WHERE id = $1) |
| `:opt` | Optional row (zero or one) |
| `:many` | Multiple rows (SELECT ... WHERE status = $1) |
| `:exec` | No return (INSERT, UPDATE, DELETE) |
| `:exec_result` | Driver result or affected count, depending on backend |
| `:exec_rows` | Affected row count |
| `:batch` | Bulk execution |
| `:grouped` | Rows grouped by `@group_by` key |

### @optional rewriting

`@optional` rewrites `WHERE col = $1` into `WHERE ($1 IS NULL OR col = $1)`. Works with: `=`, `<>`, `!=`, `>`, `<`, `>=`, `<=`, `LIKE`, `ILIKE`. The column side may be a function call, a cast, a parenthesised expression (`(doc ->> 'k')::int = $1`) or a JSON access chain (`doc -> 'a' ->> 'b' = $1`, `doc #>> '{a,b}' = $1`).

```sql
-- @name SearchUsers
-- @returns :many
-- @optional status
-- @optional name
SELECT id, name FROM users
WHERE status = $1 AND name ILIKE $2;
```

The parameter must sit in a `WHERE` or `HAVING` condition or an `INNER JOIN ... ON` of the top-level
query, or in a plain `EXISTS` / `IN` / `= ANY` subquery reached from there. Under a `NOT`, `NOT EXISTS`,
`NOT IN` or `ALL`, in a scalar subquery, derived table, CTE, `UNION`/`EXCEPT` operand, outer join `ON`,
`CASE`, a predicate inside a function argument, `$N IS NOT NULL`, select list or `ORDER BY`, it is an
`INVALID_ANNOTATION` error, as is the `WHERE` or `ON` of a `SELECT` that has a `HAVING`. In an `UPDATE`,
`DELETE` or `INSERT ... SELECT`, a NULL argument skips the filter, so keep a required condition beside
it or every row changes.

### @json typed mapping

```sql
-- @name GetEvent
-- @returns :one
-- @json data = EventData
SELECT id, data FROM events WHERE id = $1;
```

Generates `Json<EventData>` (Rust), `EventData` (TypeScript), etc.

### @returns :grouped

```sql
-- @name GetUsersWithOrders
-- @returns :grouped
-- @group_by users.id
SELECT u.id, u.name, o.id AS order_id, o.total
FROM users u JOIN orders o ON o.user_id = u.id;
```

Generates a parent struct with nested child collection.

## Configuration

### scythe.toml structure

```toml
[scythe]
version = "1"

[[sql]]
name = "main"
engine = "postgresql"           # postgresql, mysql, sqlite, duckdb, cockroachdb, mssql, oracle, mariadb, redshift, snowflake
schema = ["sql/schema/*.sql"]
queries = ["sql/queries/*.sql"]

# Multiple backends from one SQL block
[[sql.gen]]
backend = "rust-sqlx"
output = "src/generated/rust"

[[sql.gen]]
backend = "typescript-pg"
output = "src/generated/ts"
row_type = "zod"                # optional: interface (default) or zod

[[sql.gen]]
backend = "python-psycopg3"
output = "src/generated/python"
row_type = "pydantic"           # optional: dataclass (default), pydantic, or msgspec

# Type overrides
[[sql.type_overrides]]
column = "users.metadata"      # specific column
type = "json"

[[sql.type_overrides]]
db_type = "citext"             # all columns of this type
type = "string"

# Lint configuration
[lint.categories]
safety = "error"
naming = "warn"

[lint.rules]
"SC-S03" = "off"               # disable SELECT * warning
```

### Engine aliases

| Alias | Engine |
|-------|--------|
| `postgresql`, `postgres`, `pg` | PostgreSQL |
| `mysql` | MySQL |
| `sqlite`, `sqlite3` | SQLite |
| `duckdb` | DuckDB |
| `cockroachdb`, `crdb` | CockroachDB |
| `mssql`, `sqlserver` | MSSQL |
| `oracle` | Oracle |
| `mariadb` | MariaDB |
| `redshift` | Redshift |
| `snowflake` | Snowflake |

### row_type options

| Language | Values |
|----------|--------|
| Python | `dataclass` (default), `pydantic`, `msgspec` |
| TypeScript | `interface` (default), `zod` |

### TypeScript options

- `bigint = "string"` (default), `"number"` or `"bigint"` (`typescript-pg`, `javascript-pg`): for `number` and `bigint` call the exported `registerScytheTypeParsers(types)` once at start-up (import it from `_common` with `output_layout = "per_file"`), or `int8` values stay strings.
- `zod_parse = "true"` (`typescript-pg` only): returns `Schema.parse(row)`; needs `row_type = "zod"`.
- `output_layout = "per_file"` (not `javascript-*`): one module per query file plus `_common.ts`. `scythe check` reports SC-PRV08 for a generated module no query file maps to; `scythe generate` deletes stale modules that carry a matching scythe provenance header. Switching back to `single` does not delete per-file modules.
- `json_types_import = "../types/json"` (not `javascript-*`): imports the types named by `-- @json` annotations with one `import type { ... }` from that module; without it `-- @json payload = SourceThread` leaves `SourceThread` unresolved in the generated file.

### structs_only option

`structs_only = "true"` emits only row types (interfaces/Zod schemas, enums, composites) and suppresses query functions and the driver import. Supported by `rust-sqlx` and every TypeScript backend (`typescript-postgres`, `typescript-pg`, `typescript-mysql2`, `typescript-better-sqlite3`, `typescript-node-sqlite`, `typescript-wasm-sqlite`, `typescript-duckdb`, `typescript-mssql`, `typescript-oracledb`, `typescript-snowflake`, `typescript-kysely`). Combine with `row_type = "zod"` for a types-only package with no driver dependency:

```toml
[[sql.gen]]
backend = "typescript-pg"
output = "src/generated/types"
row_type = "zod"
structs_only = "true"
```

## Supported Backends

Use exact backend identifiers from [references/backends.md](references/backends.md).
That reference covers each engine, aliases, synchronous SQLite output, JavaScript
JSDoc mode and option restrictions. Driver dependencies belong to the generated
application; installing this skills-only plugin does not install Scythe or drivers.

## Type System

### Type resolution pipeline

```text
SQL type  -->  neutral type  -->  language type
SERIAL         int32              i32 (Rust) / int (Python) / number (TS)
TIMESTAMPTZ    datetime_tz        chrono::DateTime<Utc> / datetime / Date
TEXT[]         array<string>      Vec<String> / list[str] / string[]
```

### Type inference

Scythe infers nullability from SQL context:

- **LEFT JOIN**: Right-side columns become nullable
- **RIGHT JOIN**: Left-side columns become nullable
- **COALESCE**: Result is non-nullable
- **Aggregates**: COUNT is non-nullable; SUM/AVG/MIN/MAX are nullable
- **CASE WHEN**: Nullable unless all branches and ELSE are non-nullable
- **Subqueries**: Scalar subqueries are nullable unless the subquery is a single ungrouped, non-windowed aggregate

Override with `@nullable` and `@nonnull` annotations.

### Custom type overrides

```toml
# Column-level (takes precedence)
[[sql.type_overrides]]
column = "users.metadata"
type = "json"

# Database type-level
[[sql.type_overrides]]
db_type = "ltree"
type = "string"
```

Common PostgreSQL extension mappings:

| DB Type | Neutral Type |
|---------|-------------|
| `ltree`, `citext`, `tsvector`, `macaddr` | `string` |
| `hstore` | `json` |
| `money` | `decimal` |
| `geometry` (PostGIS) | `string` |

## Linting

25 built-in scythe lint rules + 57 audit rules = 82 built-in, plus sqruff's 69 style rules via integration. The 57 audit rules are 14 `SC-SEC`, 3 `SC-RLS`, 39 `SC-MIG` and 1 `SC-CHK`.

The 11 `SC-PRV*` provenance rules and the 13 `SC-DRF*` schema drift rules are not part of the 82. They
run only from `scythe check` and never appear in `scythe lint` or `scythe audit --list-rules` output.

### Rule categories

| Category | Prefix | Examples |
|----------|--------|---------|
| Safety | `SC-S` | UPDATE/DELETE without WHERE, SELECT *, unused params |
| Naming | `SC-N` | snake_case tables/columns, verb prefixes on queries |
| Style | `SC-T` | Prefer explicit JOINs, COALESCE, COUNT(*) |
| Performance | `SC-P` | Missing ORDER BY with LIMIT, leading wildcard LIKE |
| Antipattern | `SC-A` | NULL comparisons with =, implicit type coercion |
| Codegen | `SC-C` | Missing @returns, duplicate @name |
| Security | `SC-SEC`, `SC-RLS` | Dangerous functions, GRANT ALL, RLS misconfiguration |
| Migration | `SC-MIG` | Irreversible or lock-prone DDL |
| Provenance | `SC-PRV` | `scythe check` only: generated artifact vs. current schema/engine/backend/version |
| Drift | `SC-DRF` | `scythe check --database-url` only: committed DDL vs. a live database |

### Configuration

```toml
[lint.categories]
safety = "error"
naming = "warn"
style = "off"

[lint.rules]
"SC-S03" = "off"        # allow SELECT *
"SC-N03" = "error"      # enforce query naming
```

`SC-PRV*` and `SC-DRF*` are configured from the same table -- `scythe check` applies `[lint]` to their
registries before resolving severities:

```toml
[lint.rules]
"SC-PRV02" = "error"    # fail CI on scythe version drift
"SC-DRF02" = "error"    # fail on tables the DDL never declares

[lint.categories]
provenance = "off"      # skip provenance verification
drift = "off"           # skip schema drift checking
```

## Pre-commit Hooks

```yaml
repos:
  - repo: https://github.com/Goldziher/scythe
    rev: v0.22.0
    hooks:
      - id: scythe-fmt       # Format SQL files
      - id: scythe-lint      # Lint SQL with auto-fix
      - id: scythe-audit     # Security scan
      - id: scythe-inspect   # Live-database operational checks
      - id: scythe-generate  # Regenerate code on SQL changes
      - id: scythe-check     # Validate SQL without generating
```

## Common Pitfalls

1. **Missing `@returns`**: Every query needs both `@name` and `@returns` annotations.
2. **`:one` vs `:many`**: Use `:one` when a missing row is an error and `:opt` for zero-or-one rows. `:opt` returns `Option<T>` / `T | null`.
3. **LEFT JOIN nullability**: Columns from the right side of LEFT JOIN are always nullable. Use `@nonnull` to override if you know better.
4. **`@optional` parameter names**: Must match a parameter in the query. Typos produce errors.
5. **Engine mismatch**: Backend must support the configured engine (e.g., `python-asyncpg` only works with `postgresql`).
6. **Multiple `[[sql.gen]]` blocks**: Each needs its own `output` directory.
7. **Type overrides**: `column` and `db_type` are mutually exclusive in each override entry.

## Additional Resources

Detailed reference files for specific topics:

- **[Configuration Reference](references/configuration.md)** -- Full scythe.toml reference
- **[Annotations Reference](references/annotations.md)** -- All annotations with examples
- **[Backends Reference](references/backends.md)** -- All 62 canonical backend names with engine support
- **[Lint Rules Reference](references/lint-rules.md)** -- All rules with codes and examples
- **[CLI Reference](references/cli-reference.md)** -- All commands, flags, exit codes

Full documentation: <https://goldziher.github.io/scythe>
GitHub: <https://github.com/Goldziher/scythe>
