<!--
AI-RULEZ :: GENERATED FILE — DO NOT EDIT
Content-Hash: blake3:10dccd36454d8139fd4ab5779c29eaf2b397f576f68fcf731aa938f234f85d30
Source-Hash: blake3:7d81ff5fc7163206559b698ef39fc9a242a8a271775686f25e6916c5b5e6dcbf
Schema-Version: v1
-->

# Configuration Reference

Scythe is configured via `scythe.toml` in your project root.

## Full Reference

```toml
# Required: scythe metadata
[scythe]
version = "1"

# One or more SQL blocks
[[sql]]
name = "main"                          # Block name
engine = "postgresql"                  # postgresql, mysql, sqlite, duckdb, cockroachdb, mssql, oracle, mariadb, redshift, snowflake
schema = ["sql/schema/*.sql"]          # Glob patterns for DDL files
queries = ["sql/queries/*.sql"]        # Glob patterns for query files

# Code generation backends (multiple allowed)
[[sql.gen]]
backend = "rust-sqlx"                  # Full backend name
output = "src/generated/rust"          # Output directory for this backend

# Type overrides
[[sql.type_overrides]]
column = "users.metadata"              # Column-level (table.column)
type = "json"                          # Neutral type

[[sql.type_overrides]]
db_type = "citext"                     # DB type-level
type = "string"

# Lint configuration
[lint.categories]
safety = "error"
naming = "warn"
performance = "warn"
style = "off"

[lint.rules]
"SC-S03" = "off"
"SC-N03" = "error"
```

## Fields

### `[scythe]`

| Field | Type | Required | Description |
|-------|------|----------|-------------|
| `version` | string | yes | Config version. Currently `"1"`. |

### `[[sql]]`

| Field | Type | Required | Description |
|-------|------|----------|-------------|
| `name` | string | yes | Name for this SQL block. |
| `engine` | string | yes | Database dialect. |
| `schema` | string[] | yes | Glob patterns for schema DDL files. |
| `queries` | string[] | yes | Glob patterns for annotated query files. |
| `output` | string | no | **Legacy.** Default output directory for the legacy `[sql.gen.<lang>]` table form only -- ignored by `[[sql.gen]]` array entries, which each need their own `output` key. |
| `gen` | array | no | Code generation backend configurations. |
| `type_overrides` | array | no | Type mapping overrides. |

### `[[sql.gen]]`

| Field | Type | Required | Description |
|-------|------|----------|-------------|
| `backend` | string | yes | Full backend name (e.g. `rust-sqlx`, `typescript-pg`). |
| `output` | string | yes | Output directory for this backend. |
| `manifest` | string | no | Partial manifest merged over the backend's built-in one. See below. |
| `row_type` | string | no | Row type style. Python: `dataclass`/`pydantic`/`msgspec`. TypeScript: `interface`/`zod`. |

#### `manifest`

Points at a **partial** manifest merged over the backend's built-in one, so a few mappings can be retargeted without restating the rest.

```toml
[[sql.gen]]
backend = "rust-sqlx"
output = "src/db"
manifest = "manifests/rust-sqlx-custom.toml"
```

```toml
# manifests/rust-sqlx-custom.toml
[types.scalars]
decimal = "bigdecimal::BigDecimal"

[imports.rules]
"bigdecimal::" = "use bigdecimal::BigDecimal;"
```

The path resolves against the directory containing `scythe.toml`, not the current working directory. The override is per `[[sql.gen]]` target, so it inherits that target's engine from the enclosing `[[sql]]` block — two targets naming the same backend under different engines each get their own.

Merge granularity:

| Section | Granularity | New keys |
|---------|-------------|----------|
| `[types.scalars]` | per key | rejected |
| `[types.containers]` | per key | rejected |
| `[types.docblock_containers]` | per key | rejected |
| `[imports.rules]` | per key | allowed |
| `[naming]` | per field, whole value | rejected |

Keys you omit keep their built-in values. `[types.docblock_containers]` covers the container names again for positions where the language accepts a type only in a comment (a PHPStan docblock); a container it omits falls back to `[types.containers]`, and only the PHP manifests declare it. There is no `[backend]` section — `name`, `language`, `file_extension`, and `engine` are identity, not configuration. An unknown key, an invalid mapping, or a missing file fails `scythe generate` with an error naming the backend, the resolved absolute path, and the offending key; nothing falls back to the built-in manifest silently.

### `[[sql.type_overrides]]`

| Field | Type | Description |
|-------|------|-------------|
| `column` | string | Target a specific column (`table.column`). Mutually exclusive with `db_type`. |
| `db_type` | string | Target all columns with this database type. Mutually exclusive with `column`. |
| `type` | string | Neutral type to use (e.g. `string`, `json`, `int64`). |

### `[inspect]`

Optional. Settings for `scythe inspect` and for the live-database pass of `scythe lint`.

| Key | Type | Description |
|-----|------|-------------|
| `database_url` | string | Connection URL. Lowest precedence after `--database-url` and, for `scythe inspect`, the environment. `scythe lint` connects only when this or `--database-url` is set. |
| `api_schemas` | string list | Schemas treated as the API surface by SC-INS10, SC-INS22, SC-INS23 and SC-INS26. Default `["public"]`. |
| `extra_rules` | string list | Paths to extra check TOML files, relative to `scythe.toml`. |
| `unused_index_min_size_bytes`, `unused_index_min_stats_age_days` | integer | SC-INS15 thresholds (defaults 1 MiB and 7; at most 36500 days). |
| `table_bloat_min_size_bytes`, `table_bloat_min_dead_percent` | integer | SC-INS25 thresholds (defaults 10 MiB and 20; at most 100). |
| `sensitive_column_patterns` | string list | Column-name words SC-INS26 treats as sensitive. |
| `[inspect.plpgsql_check]` | table | `enabled`, `schemas`, `exclude_functions`, `extra_warnings`, `performance_warnings` for SC-INS20 and SC-INS21. |
| `[inspect.severity_overrides]` | table | Check ID to `warn`, `error` or `off`. An ID that matches no check is an error. |
| `[[inspect.suppression]]` | array | `rule` (required) plus optional `schema` and `object` to suppress matching findings. |
| `[[inspect.check]]` | array | Inline user checks; IDs start with `USER-INS-`. |

Every table in `[inspect]` rejects a key it does not define, naming it. `scythe inspect` exits 1 with that error before it connects. `scythe lint` prints it as a warning on standard error and skips the live inspection for that run without connecting. Checks skipped because an extension is missing or the server is too old print a note on standard error (`scythe-inspect: note:` from `inspect`, `scythe lint: note:` from `lint`).

### Engine Aliases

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

## Multiple SQL Blocks

```toml
[scythe]
version = "1"

[[sql]]
name = "users"
engine = "postgresql"
schema = ["sql/users/schema.sql"]
queries = ["sql/users/queries/*.sql"]

[[sql.gen]]
backend = "rust-sqlx"
output = "src/generated/users"

[[sql]]
name = "analytics"
engine = "postgresql"
schema = ["sql/analytics/schema.sql"]
queries = ["sql/analytics/queries/*.sql"]

[[sql.gen]]
backend = "python-psycopg3"
output = "src/generated/analytics"
```

## Neutral Types

Available neutral types for `type_overrides`:

`bool`, `int16`, `int32`, `int64`, `float32`, `float64`, `string`, `bytes`, `decimal`, `uuid`, `date`, `time`, `datetime`, `datetime_tz`, `interval`, `json`, `inet`, `array`, `nullable`
