<!--
AI-RULEZ :: GENERATED FILE — DO NOT EDIT
Content-Hash: blake3:ced095d8b71892a038344046b8d68e0e7a8168077f6e1c98c7a5cd876159a8da
Source-Hash: blake3:8bf485e5b2cd8957b58a2d7bc0cdb38804c811bce26df20da01240d469a1c7f8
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
| `strict` | bool | no | Run the `check` query rules before `scythe generate` writes anything, and fail on an error-severity finding. Default `false`. Equivalent to `scythe generate --strict`. |

### `[[sql]]`

| Field | Type | Required | Description |
|-------|------|----------|-------------|
| `name` | string | yes | Name for this SQL block. |
| `engine` | string | yes | Database dialect. |
| `migration_format` | string | no | How the schema files are laid out as migrations, so that only the up part is read: `plain` (default), `dbmate`, `goose`, `node-pg-migrate` or `updown`. |
| `schema` | string[] | yes | Glob patterns for schema DDL files, processed in list order; the files one pattern matches are read in natural order (`2_init.sql` before `10_add.sql`). |
| `schema_external` | string[] | no | Glob patterns for type-only DDL files (objects that something else creates at runtime). They join the catalog for `generate`, `check`, `lint` and drift checks, loaded before `schema` and read as plain SQL, but are never migrations: `scythe migrate` and `scythe audit` skip them. A file also matched by `schema` is an error. |
| `queries` | string[] | yes | Glob patterns for annotated query files. |
| `fragments` | string[] | no | Glob patterns for files that define `-- @fragment`s. Their fragments are visible to every query file of the block. A file listed only here may hold nothing but fragment definitions. |
| `output` | string | no | **Legacy.** Default output directory for the legacy `[sql.gen.<lang>]` table form only -- ignored by `[[sql.gen]]` array entries, which each need their own `output` key. |
| `gen` | array | no | Code generation backend configurations. |
| `type_overrides` | array | no | Type mapping overrides. |

### `[fmt]`

```toml
[fmt]
exclude = ["migrations/**"]
```

`exclude` is an array of globs, relative to the config file's directory, of files `scythe fmt` leaves
untouched (e.g. applied migrations). It is combined with `--exclude`, applies to files named on the
command line as well as config-resolved ones, and affects `scythe fmt` only. Unknown keys under
`[fmt]` are an error.

### `[[sql.gen]]`

| Field | Type | Required | Description |
|-------|------|----------|-------------|
| `backend` | string | yes | Full backend name (e.g. `rust-sqlx`, `typescript-pg`). |
| `output` | string | yes | Output directory for this backend. |
| `manifest` | string | no | Partial manifest merged over the backend's built-in one. See below. |
| `row_type` | string | no | Row type style. Python: `dataclass`/`pydantic`/`msgspec`. TypeScript: `interface`/`zod`. |
| `bigint` | string | no | `typescript-pg` and `javascript-pg`: type of `int8` values, `string` (default), `number` or `bigint`. |
| `zod_parse` | string | no | `typescript-pg` only, with `row_type = "zod"`: `"true"` returns `Schema.parse(row)` instead of casting the driver result. |
| `output_layout` | string | no | TypeScript backends other than `javascript-*`: `single` (default) or `per_file`. |
| `json_types_import` | string | no | TypeScript backends other than `javascript-*`: module the `-- @json` types are imported from. |

#### TypeScript `bigint`, `zod_parse` and `output_layout`

`bigint = "number"` or `"bigint"` makes the generated file export `registerScytheTypeParsers(types)`. Call it once at start-up (`import { types } from "pg"; registerScytheTypeParsers(types);`), or `int8` values are still returned as strings. With `output_layout = "per_file"` import it from `_common`. A placeholder used only as a `LIMIT` or `OFFSET` row count is typed `number` under every setting; one also compared against a column keeps the column's `int8` type.

`zod_parse = "true"` needs `row_type = "zod"` (otherwise a configuration error) and is rejected by `javascript-pg`. Elements of nested JSON shapes and composite columns are not validated.

`output_layout = "per_file"` writes one module per query file, mirroring its path relative to the static prefix of the `queries` glob (`queries/users.sql` becomes `users.ts`), plus `_common.ts` for declarations used by more than one module (`@row` types, enums, composites, the bigint helper); `_common.ts` is omitted when nothing is shared. Query files mapping to the same module, compared case-insensitively, or a query file named `_common`, are an error. Every module carries its own provenance header and `scythe check` verifies all of them; it reports SC-PRV08 for a generated module that no query file maps to any more.

`json_types_import = "../types/json"` makes the generated file start with one `import type { A, B } from "../types/json";` naming the sorted, de-duplicated user-written types of every `-- @json` annotation (the root identifier of each type path, from `-- @json` and `-- @type col = json_typed<...>`; neutral names such as `int32` or `enum::x` and TypeScript globals such as `Array`, `Record`, `Date`, `Awaited` are skipped, so a user type named like a global is never imported), and no import when none is referenced. With `output_layout = "per_file"` the specifier (`.`, `..`, `./x`, `../x`) is relative to the output directory and rebased per module. Under `node16`/`nodenext` module resolution write the extension (`../types/json.js`). A type named like a declaration or import of its module (enum, row type, `Pool`, `z`, shared `_common.ts` declaration) is an error: rename it. A `-- @type col = json_typed<...>` argument that is not a type name (`typeof x`, `Foo | null`) is an error while the option is set. It must be non-empty, free of quotes, backslashes, backticks and line breaks, and is rejected on other backends.

`scythe generate` treats the output directory of a `per_file` target as its own: after every block is written it deletes every file there with the target's extension and a complete scythe provenance header for the same backend and engine that this run did not write (`_common.ts` once nothing is shared, the module of a deleted query file, the `queries.ts` of an earlier `single` layout). Files without a provenance header, files that are not text, `node_modules` and dot directories are never touched. A failed run, or one whose `--validate-output` check failed, deletes nothing. Switching back to `single` does not delete the per-file modules; remove them by hand.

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

### `[check]`

| Field | Type | Required | Description |
|-------|------|----------|-------------|
| `ignore_objects` | string[] | no | Globs of live database objects that `scythe check --database-url` leaves out of the schema drift comparison, and that `scythe snapshot` leaves out of a snapshot. Both always leave out scythe's own `scythe_schema_migrations` table. |

A glob matches an object's qualified name (`schema.name`) or its bare `name`, ignoring case; `*` also matches the `.`. An invalid glob fails the run before any database is contacted.

```toml
[check]
ignore_objects = ["other_tool_*", "queue.*"]
```

### `[audit.migration]`

Tells the migration audit rules about the server the migrations run on. An unknown key, a value of the wrong type or a `pg_version` outside 9 to 99 is a configuration error that names the key.

| Field | Type | Default | Description |
|-------|------|---------|-------------|
| `pg_version` | integer | `15` | PostgreSQL major version. Below 11, SC-MIG25 reports every non-`NULL` `ADD COLUMN ... DEFAULT`; below 12, SC-MIG26 reports a bare `ALTER TYPE ... ADD VALUE` in a transaction and SC-MIG29 is silent; below 14, SC-MIG31 is silent. `scythe audit --explain-locks` follows it too |
| `lock_timeout_set_externally` | bool | `false` | Silences SC-MIG20 for a project whose role, database or connection sets `lock_timeout` |
| `stable_functions` | string[] | `[]` | Functions SC-MIG25 and SC-MIG39 treat as non-volatile, by name whatever the schema and case; a qualified name matches on its last segment. An empty name, one with whitespace or an empty dot-separated segment is an error |

```toml
[audit.migration]
pg_version = 14
lock_timeout_set_externally = true
stable_functions = ["tenant_slug"]
```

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
