---
title: Configuration
description: Full scythe.toml reference -- SQL blocks, code generation options, type overrides, and lint configuration.
---

Scythe is configured via `scythe.toml` in your project root.

Relative paths in `scythe.toml` — `schema`, `queries` glob patterns, and
`output` directories — resolve relative to the directory containing
`scythe.toml`, not the current working directory the CLI is invoked from.
Running `scythe generate --config /path/to/project/scythe.toml` from any
directory behaves identically to running `cd /path/to/project && scythe
generate`. A glob pattern that matches no files is a hard error; if you hit
one unexpectedly after upgrading, check that the pattern is written relative
to the config file, not to your shell's current directory. Absolute paths and
patterns are always used as-is.

## Full Reference

```toml
# Required: scythe metadata
[scythe]
version = "1"

# One or more SQL blocks. Each block defines a schema + queries + output target.
[[sql]]
name = "main"                          # Block name (used in CLI output)
engine = "postgresql"                  # Database engine: postgresql, mysql, sqlite
schema_source = "parse"                # Catalog source: parse (default) or execute
migration_format = "plain"             # plain (default), dbmate, goose, node-pg-migrate or updown
schema = ["sql/schema/*.sql"]          # Glob patterns for DDL files
# schema_external = ["sql/external.sql"]  # Type-only DDL files, never migrations
queries = ["sql/queries/*.sql"]        # Glob patterns for annotated query files
output = "src/generated"               # Output directory for generated code

# Optional: code generation settings
[sql.gen.rust]
target = "sqlx"                        # Backend target (e.g. sqlx, tokio-postgres)
derive = ["Debug", "Clone", "serde::Serialize"]  # Extra derive macros on structs
serde = true                           # Add serde derives

# Optional: type overrides
[[sql.type_overrides]]
column = "users.metadata"              # Specific column to override
type = "json"                          # Neutral type to use

[[sql.type_overrides]]
db_type = "uuid"                       # Override all columns whose *neutral* type is this
type = "string"                        # Neutral type to map to

# Optional: lint configuration
[lint]

# Set severity by category (naming, safety, style, performance, antipattern, codegen,
# security, migration, provenance, drift)
[lint.categories]
safety = "error"
naming = "warn"
performance = "warn"

# Override severity for individual rules
[lint.rules]
"SC-S03" = "off"       # Disable SELECT * warning
"SC-N03" = "error"     # Promote query naming to error
```

## Fields

### `[scythe]`

| Field | Type | Required | Description |
|-------|------|----------|-------------|
| `version` | string | yes | Config version. Currently `"1"`. |
| `strict` | bool | no | Run the `check` query rules before `scythe generate` writes anything, and fail on an error-severity finding. Default `false`. Equivalent to `scythe generate --strict`; see the [CLI reference](/guide/cli-reference/). |
| `array_elements` | string | no | `"non_null"` (default) or `"nullable"`: whether array parameters take NULL elements. `"nullable"` types every array parameter as `array<nullable<T>>` (`Array<number | null>` in TypeScript); `-- @nullable_elements` still applies to a single parameter under `"non_null"`. Any other value is a config error. Read by `generate`, `check` and `lint`. |

### `[[sql]]`

| Field | Type | Required | Description |
|-------|------|----------|-------------|
| `name` | string | yes | Name for this SQL block. |
| `engine` | string | yes | Database dialect: `postgresql`, `mysql`, `sqlite`, `duckdb`, `cockroachdb`, `mssql`, `oracle`, `mariadb`, `redshift`, `snowflake`. |
| `schema_source` | string | no | Build the catalog by parsing DDL (`"parse"`, default) or executing trusted DDL in an embedded database (`"execute"`). Execute mode supports `sqlite`, `sqlite3`, and `duckdb`. |
| `migration_format` | string | no | How the schema files are laid out as migrations: `"plain"` (default), `"dbmate"`, `"goose"`, `"node-pg-migrate"` or `"updown"`. Only the up part of each migration feeds the catalog. See [Migration files](#migration-files). |
| `schema` | string[] | yes | Glob patterns for schema DDL files, processed in list order; the files one pattern matches are read in natural order. Relative patterns resolve against the config file's directory. See [Migration files](#migration-files). |
| `schema_external` | string[] | no | Glob patterns for type-only DDL files: tables, types or functions that something else creates, such as a library that sets up its own tables at runtime. They feed the catalog for `generate`, `check`, `lint` and the `check --database-url` drift comparison, loaded before the `schema` files and always read as plain SQL. `scythe migrate` never applies, lists or baselines them, and `scythe audit`, `scythe fmt` and the migration rules do not examine them. A file that `schema` also matches is an error. See [Snapshot](/scythe/guide/cli-reference/#snapshot) to generate one. See [External schema files](#external-schema-files). |
| `queries` | string[] | yes | Glob patterns for annotated query files. Relative patterns resolve against the config file's directory. |
| `fragments` | string[] | no | Glob patterns for files holding `-- @fragment` definitions shared by the queries of this block, in addition to fragments defined in the query files. Each pattern must match at least one file. A file also matched by `queries` is read once; a file only listed here may hold nothing but definitions. See [@fragment and @include](/guide/annotations/#fragment-and-include). |
| `output` | string | no | **Legacy.** Output directory used only as the default for the legacy `[sql.gen.<lang>]` table form below. Ignored by the `[[sql.gen]]` array form -- each array target needs its own `output` key. Defaults to `"generated"` when `gen` is absent entirely. A relative path resolves against the config file's directory. |
| `gen` | table | no | Code generation options per language. |
| `type_overrides` | array | no | Type mapping overrides. |

### Migration files

The entries of `schema` are read in list order. Each entry is expanded and sorted on its own, and the
files it matches are put in natural order: runs of digits compare by value, so `2_init.sql` comes
before `10_add.sql` and `20240102_b.sql` before `20240101120000_a.sql`. Paths compare directory by
directory, and everything else compares byte by byte, so the order is the same on every platform.
Numeric order can differ from the lexicographic order dbmate applies: timestamps of different lengths
(`20240102_b.sql` and `20240101120000_a.sql`) sort by value here and character by character there. Use the
list order to put baseline DDL first and views or functions last:

```toml
schema = ["schema/external.sql", "migrations/*.sql", "schema/views.sql"]
```

`migration_format` says how migrations are laid out, so that only the up direction is read:

| Value | Layout |
|-------|--------|
| `plain` | Each file is one up-only migration (atlas, sqlx, graphile-migrate). A file that nevertheless holds a dbmate `-- migrate:down` or goose `-- +goose Down` marker line is read only up to the first of them. Default. |
| `dbmate` | One file per migration with `-- migrate:up` and `-- migrate:down` sections. |
| `goose` | One file per migration with `-- +goose Up` and `-- +goose Down` sections, and optional `-- +goose StatementBegin` / `-- +goose StatementEnd` pairs. |
| `node-pg-migrate` | One file per migration with `-- Up Migration` and `-- Down Migration` sections. |
| `updown` | Paired `*.up.sql` and `*.down.sql` files (golang-migrate, sqlx). Only the `*.up.sql` files are read. |

With `dbmate`, `goose` or `node-pg-migrate`, scythe reads the text between the up marker and the down marker and fails
instead of guessing when a file is malformed: no up marker, a second up marker, a down marker before the
up marker, SQL before the up marker, or unbalanced `StatementBegin` / `StatementEnd` markers in the up
section. A marker is a `--` comment that is the only thing on its line and starts outside any string,
block comment or `$$` function body, so a body that mentions `-- migrate:down` does not end the section.
node-pg-migrate finds its markers ignoring case and with any run of dashes and spaces after the leading
`--`, so `--up migration` and `-- DOWN MIGRATION` are markers too, and scythe reads them the same way. A
node-pg-migrate file with no marker at all is one up migration, as it is for node-pg-migrate.
A leading byte order mark is ignored, and what counts as a comment before the up marker follows the
block's `engine` (a `# note` line is one for MySQL). Everything outside the up section is blanked, not
removed, so the line numbers of `scythe audit` findings are those of the file.

With these formats, and with `updown`, the markers of the other tool are ordinary comments and no file is
scanned for down markers. Only `plain` stops at a dbmate or goose down marker, and it does not know
node-pg-migrate, whose loose markers also match ordinary comments: set `migration_format = "node-pg-migrate"`
to read such files. `dbmate`, `goose` and
`node-pg-migrate` cannot be combined with `schema_source = "execute"`, because the embedded database would
run the down sections too; `updown` can, since the down files are never read.

With `updown`, a glob such as `migrations/*.sql` can match both files of each pair; the `*.down.sql` files
are dropped. The suffixes match ignoring case (`1_a.DOWN.SQL`), the rest of the name exactly. A `*.down.sql`
file without its `*.up.sql` sibling, or a pattern that matches only down files, is an error. Files with neither suffix are read as written.

`scythe fmt` is not a replay: it formats every file the `schema` globs match, up and down sections of both
directions included, whatever `migration_format` says.

### External schema files

`schema` doubles as the migration list for `scythe migrate`, so a file in it is applied to the database. List
a file in `schema_external` instead when it only declares objects that something else creates, so that
queries over them still type-check:

```toml
schema = ["db/migrations/*.sql"]
schema_external = ["db/external.sql"]
```

External files are loaded into the catalog before the `schema` files, so migrations can reference their
objects, and are read as plain SQL whatever `migration_format` says. `scythe migrate` ignores them and
`scythe audit` and the migration lint rules do not examine them. `scythe check --database-url` counts their
objects as declared, so a live table they describe is not reported as undeclared, and a table they describe
that the live database lacks is reported as declared but missing: list it in
[`[check] ignore_objects`](#check) when the database does not always have it. `scythe fmt` does not format
them, since they mirror DDL a library owns. They load before the `schema` files, so an external file cannot
reference a table that a migration creates, and a name that an external file and a migration both create
follows the usual replay rules for a second `CREATE`. Listing the same file in `schema` and
`schema_external`, also through a symlink or by absolute path, is an error, and so is a `schema_external`
pattern that matches no file for `generate`, `check`, `lint` and `audit`. `scythe migrate` never reads the
files, so a pattern that matches nothing is no error there; only a file also matched by `schema` is.

### Schema source

`schema_source = "parse"` reads the configured DDL without executing it. It remains the default and
supports every configured engine. Omitting `schema_source` produces the same catalog and generated
output as previous releases.

In parse mode, schema files are replayed in order, each from the start with no `search_path` of its own: a
`SET search_path` in one PostgreSQL file does not affect the next. See
[PostgreSQL schema files](/scythe/databases/postgresql/#schema-files).

Use `schema_source = "execute"` when your schema depends on migrations or engine behavior that static
DDL parsing cannot resolve. Execute mode runs the configured schema files in a fresh in-memory database,
then introspects the resulting catalog. It supports the `sqlite` and `sqlite3` aliases through bundled
SQLite, and `duckdb` through bundled DuckDB. DuckDB external access, extension autoloading, extension
auto-installation, and community extensions are disabled.

DuckDB exposes a column's enum labels but not its registered type identifier. Scythe resolves equal-label
enums across different schemas with DuckDB's database and schema catalog identifiers, including enum arrays.
If two enum types in the same schema have identical labels, DuckDB does not expose enough metadata to identify
which registered name belongs to a column. Execute mode keeps the valid schema and preserves the anonymous
`ENUM(...)` column type instead of assigning a named type by guesswork.

```toml
[[sql]]
name = "analytics"
engine = "duckdb"
schema_source = "execute"
schema = [
  "migrations/001_create_events.sql",
  "migrations/002_add_event_source.sql",
]
queries = ["queries/*.sql"]
```

`generate`, `check`, `lint`, and configured `audit` use the same selected catalog source. An execution
error names the command, SQL block, engine, and failing schema file, and stops the command; scythe never
falls back to parse mode. To migrate an existing block, set `schema_source = "execute"`, list migration
files in execution order, and run `scythe check` before regenerating code.

:::caution[Execute only trusted schema files]
Execute mode runs SQL, not just a DDL parser. A fresh in-memory database isolates catalog state between
commands, but SQL can still consume resources and SQLite statements can access files through supported
engine features. Keep schema files under the same review and trust boundary as build scripts.
:::

### `[[sql.gen]]` (recommended for v0.2.0+)

The new array syntax allows generating code for multiple backends from a single SQL block:

```toml
[[sql]]
name = "main"
engine = "postgresql"
schema = ["sql/schema/*.sql"]
queries = ["sql/queries/*.sql"]

[[sql.gen]]
backend = "rust-sqlx"
output = "src/generated/rust"

[[sql.gen]]
backend = "typescript-pg"
output = "src/generated/ts"

[[sql.gen]]
backend = "python-duckdb"
output = "src/generated/duckdb"

[[sql.gen]]
backend = "java-r2dbc"
output = "src/generated/java-r2dbc"

[[sql.gen]]
backend = "kotlin-exposed"
output = "src/generated/kotlin-exposed"
```

:::caution[`[[sql]].output` does not apply to `[[sql.gen]]` targets]
`output` on the enclosing `[[sql]]` block is legacy -- it is only used as the default output
directory for the `[sql.gen.<lang>]` table form documented further down. Every `[[sql.gen]]` array
entry needs its own `output` key, even if you also set `[[sql]].output`. Omitting it fails to parse
and names the specific mistake:

```text
error: failed to parse config 'scythe.toml': TOML parse error at line 4, column 1
[[sql.gen]] entry #1 (backend = "rust-sqlx") is missing `output`. This block sets
`[[sql]].output = "src/generated"`, but that field is only used as a default for the legacy
`[sql.gen.<lang>]` table form -- it is ignored for `[[sql.gen]]` array entries. Add
`output = "..."` to this entry directly.
```

:::

| Field | Type | Required | Description |
|-------|------|----------|-------------|
| `backend` | string | yes | Full backend name (e.g. `rust-sqlx`, `typescript-pg`, `python-aiomysql`). |
| `output` | string | yes | Output directory for this backend's generated code. A relative path resolves against the config file's directory. |
| `manifest` | string | no | Path to a partial manifest merged over the backend's built-in one. A relative path resolves against the config file's directory. See below. |
| `row_type` | string | no | Row type style for generated code. See below. |
| `outer_join_unions` | bool | no | Emit outer-join nullability as a discriminated union. TypeScript backends only. See below. |
| `structs_only` | bool | no | Suppress generated query functions, emitting only row/struct types. TypeScript backends and `rust-sqlx`. |
| `field_case` | string | no | Case convention for generated column/param field names. TypeScript and Java/Kotlin backends. See below. |
| `bigint` | string | no | `typescript-pg` only. Type node-postgres `int8` values: `string` (default), `number`, or `bigint`. See below. |
| `zod_parse` | bool | no | `typescript-pg` only. With `row_type = "zod"`, validate every returned row with the Zod schema. See below. |
| `output_layout` | string | no | TypeScript backends (not `javascript-*`). `single` (default) writes one file; `per_file` writes one module per query file. See below. |
| `json_types_import` | string | no | TypeScript backends (not `javascript-*`). Module the types named by `-- @json` annotations are imported from. See below. |
| `batch_transaction` | string | no | `typescript-pg` only. Transaction control for `:batch`: `savepoint` (default), `begin`, or `none`. See below. |
| `namespace` | string | no | PHP namespace for generated code. PHP backends only. See below. |
| `extension_functions` | bool | no | Generate idiomatic Kotlin extension functions. Kotlin backends only. See below. |
| `serde` | bool | no | Add `serde::Serialize, serde::Deserialize` to every generated struct and enum derive list. `rust-sqlx`, `rust-tokio-postgres`, `rust-tiberius`, `rust-sibyl` only. |
| `derive` | string | no | Comma-separated list of additional derive macros to append (e.g. `derive = "PartialEq, Hash"`). `rust-sqlx`, `rust-tokio-postgres`, `rust-tiberius`, `rust-sibyl` only. |

`row_type`, `outer_join_unions`, `structs_only`, and `field_case` are the options every TypeScript
backend accepts (`typescript-pg`, `typescript-postgres`, `typescript-kysely`, `typescript-mysql2`,
`typescript-mssql`, `typescript-oracledb`, `typescript-snowflake`, `typescript-duckdb`,
`typescript-better-sqlite3`, `typescript-node-sqlite`, `typescript-wasm-sqlite`);
`typescript-pg` additionally accepts `bigint` and `batch_transaction`. `namespace` and
`extension_functions` are not on that list. Setting either on a TypeScript target fails with the
`unknown option` error shown below — see the caution box.

The ten `javascript-*` names (`javascript-pg`, `javascript-postgres`, `javascript-mysql2`,
`javascript-better-sqlite3`, `javascript-duckdb`, `javascript-node-sqlite`, `javascript-wasm-sqlite`,
`javascript-mssql`, `javascript-oracledb`, `javascript-snowflake`) accept the same four keys, but
reject three of their values outright:
`row_type = "zod"`, `outer_join_unions = true`, and `field_case = "camelCase"` each need
TypeScript-only syntax a plain `.js` file cannot carry, so generation aborts with an error naming the
TypeScript backend to use instead. See
[JavaScript output (JSDoc)](/scythe/backends/typescript/#javascript-output-jsdoc).

:::caution[Unrecognized options are a hard error on every backend]
`[[sql.gen]]` uses `#[serde(flatten)]`, so every key besides `backend`, `output`, and `manifest` is
handed to the target backend's `apply_options`. Every backend rejects any key it doesn't recognize
instead of silently ignoring it — the `CodegenBackend::apply_options` trait default rejects all
options unless a backend explicitly declares a known-key list. A typo like `row_typ = "zod"` — or any
forward-compat key you were carrying for a future scythe version — aborts `scythe generate` instead
of doing nothing:

```text
error: backend 'typescript-pg' apply_options failed: unknown option 'row_typ' (did you mean 'row_type'?):
  valid options are row_type, outer_join_unions, structs_only, field_case, bigint, zod_parse, batch_transaction
```

If you hit this after upgrading, remove the offending key or fix the typo the error suggests. This
applies to every backend, not just TypeScript — for example, `field_casing = "camelCase"` (meant to be
`field_case`) on a `java-jdbc` target is also a hard error, not a silent no-op.
:::

### `row_type`

Controls what data structure is used for generated row types. Available options depend on the backend language:

**Python backends:**

| Value | Description |
|-------|-------------|
| `"dataclass"` | (default) Standard library `@dataclass` |
| `"pydantic"` | Pydantic `BaseModel` with validation |
| `"msgspec"` | msgspec `Struct` for high-performance serialization |

```toml
[[sql.gen]]
backend = "python-psycopg3"
output = "src/generated"
row_type = "pydantic"
```

**TypeScript backends:**

| Value | Description |
|-------|-------------|
| `"interface"` | (default) TypeScript `interface` |
| `"zod"` | Zod schema with inferred types |

```toml
[[sql.gen]]
backend = "typescript-pg"
output = "src/generated"
row_type = "zod"
```

Other languages use their standard row type and do not currently support `row_type` configuration.

### `outer_join_unions`

TypeScript backends only. Off by default.

For an outer join, scythe emits per-column optionality by default. That is
sound but imprecise: it admits rows the query can never produce.

Given `orders.total NOT NULL` and `orders.notes` nullable:

```sql
-- @name GetUserOrders
-- @returns :many
SELECT u.id, u.name, o.total, o.notes
FROM users u
LEFT JOIN orders o ON u.id = o.user_id
WHERE u.status = $1;
```

the default shape allows `{ total: null, notes: "gift" }`, which is
unreachable — `total` is null exactly when no order matched, and then `notes`
is null too.

```toml
[[sql.gen]]
backend = "typescript-pg"
output = "src/generated"
outer_join_unions = true
```

Every column projected from the outer-joined relation shares one match-bit, so
they are grouped into a union:

```ts
export type GetUserOrdersRow = {
	id: number;
	name: string;
} & (
	| { total: string; notes: string | null }
	| { total: null; notes: null }
);
```

The union is only emitted when the joined relation projects at least one
`NOT NULL` column — that column is the discriminant. Without one, every column
was independently nullable anyway and the flat shape is already exact, so
scythe keeps it. Two independently outer-joined relations each get their own
alternative.

Per-column optionality remains the default and the cross-target shape: Go,
Java, C# and PHP cannot express this cleanly.

### `field_case`

Accepted by 16 backends: the 11 TypeScript backends listed above, plus `java-jdbc`, `java-r2dbc`,
`kotlin-jdbc`, `kotlin-r2dbc`, and `kotlin-exposed`. Controls the case of generated
row/interface/record/data-class field names and function parameter names — the SQL side (column
names, bound parameter order) is unaffected.

| Value | Description |
|-------|-------------|
| `"snake_case"` | (default) Field names mirror SQL column/param names as-is |
| `"camelCase"` | Field names are converted to camelCase |

A **quoted** SQL identifier always keeps its literal casing, under either value: `SELECT
"createdAt"` declares `createdAt`, because that is the key the driver returns. Only an unquoted
identifier is case-transformed. (A quoted name that is not a valid identifier, such as `"my col"`,
still gets the backend's quoting or mangling rule.)

Those two values are the whole vocabulary; anything else fails `scythe generate` with an error naming
the backend and the rejected value.

```toml
[[sql.gen]]
backend = "typescript-pg"
output = "src/generated"
field_case = "camelCase"
```

```sql
-- @name GetUser
-- @returns :one
SELECT id, user_name, created_at FROM users WHERE id = $1;
```

```ts
export interface GetUserRow {
  id: number;
  userName: string;
  createdAt: Date;
}
```

On the ten driver-backed TypeScript backends, renaming a field is not just a label change: the driver
still returns rows keyed by the original SQL column name, so `field_case = "camelCase"` also switches
the function body from a blind cast of the driver's row to a field-by-field reconstruction
(`row['user_name']` read into a `userName` property). Without that remap the generated code would
still type-check under `tsc` but every field would read back `undefined` at runtime. The Java/Kotlin
backends need no such remap — each column is read by an explicit getter keyed by the raw SQL column
name, so only the declared field name changes. See
[Java](/scythe/backends/java/#field-naming-field_case) and
[Kotlin](/scythe/backends/kotlin/#field-naming-field_case).

:::caution[`typescript-kysely` requires `CamelCasePlugin`]
`typescript-kysely` is the exception, and it is the one case where the option alone is not enough.
It hands back Kysely's own result rows and deliberately does **not** remap, because Kysely's
`CamelCasePlugin` already renames result keys — including for `sql` template results, not just
builder queries. Two renamers disagreeing is worse than one.

So `field_case = "camelCase"` on `typescript-kysely` means "my Kysely instance already has
`CamelCasePlugin` installed". Scythe cannot verify that at generation time. If you set the option and
omit the plugin, the declared type says `userId` while the row carries `user_id`, and every field
reads back `undefined` at runtime with `tsc` still green.

```typescript
import { CamelCasePlugin, Kysely, PostgresDialect } from "kysely";
import { Pool } from "pg";

const db = new Kysely<any>({
  dialect: new PostgresDialect({ pool: new Pool() }),
  plugins: [new CamelCasePlugin()],
});
```

:::

The ten `javascript-*` backends accept `field_case = "snake_case"` but reject `"camelCase"`: the
remap needs a TypeScript `as T` assertion that a plain `.js` file cannot carry. The error points at
the matching `typescript-*` backend.

Two SQL identifiers that collapse onto the same generated name under the active `field_case` are a
hard error, not a silent last-write-wins — this also applies under the default `snake_case`, since
quoted SQL (`SELECT "USER_ID", user_id FROM t`) can produce two distinct column names that resolve
to one field:

```text
error: columns 'user_id' and 'userId' both resolve to field name 'userId' under field_case = "camelCase"
  -- alias one of them in SQL, or set field_case = "snake_case"
```

`field_case` is a backend option, not a manifest field: a manifest's `[naming]` table cannot set it
(see `manifest` below), so a partial manifest override cannot silently disable it.

### `bigint`

`typescript-pg` only. Controls how a PostgreSQL `bigint` / `int8` (`COUNT(*)`, `SUM(int)`,
`row_number()`, a `BIGINT` column) is typed, and how the generated code reads it.

| Value | Node-postgres runtime | TypeScript |
|-------|-----------------------|------------|
| `"string"` | (default) a string | `string` |
| `"number"` | a number, after `registerScytheTypeParsers` | `number` |
| `"bigint"` | a `bigint`, after `registerScytheTypeParsers` | `bigint` |

The driver returns `int8` as a string by default, so `"string"` is the only mapping that matches the
driver without extra setup. For `"number"` and `"bigint"` the generated file exports
`registerScytheTypeParsers(types)`, which installs parsers for OID 20 (`int8`) and OID 1016
(`int8[]`, in any number of dimensions; a `NULL` element becomes `null`). Importing the file has no side effect; call the helper once at start-up:

```typescript
import { types } from "pg";
import { registerScytheTypeParsers } from "./generated/queries.js";

registerScytheTypeParsers(types);
```

With `output_layout = "per_file"` the helper lives in the shared `_common` module, so import it from there
(`import { registerScytheTypeParsers } from "./generated/_common.js"`).

The parsers are global to the `pg` module, so they affect every query in the process, including
queries not generated by scythe. `"number"` accepts the precision loss above 2^53. A placeholder
used only as a `LIMIT` or `OFFSET` row count is typed `number` under every setting; one that is also
compared against a column (`WHERE id >= $1 LIMIT $1`) keeps the column's `int8` type.

### `zod_parse`

`typescript-pg` only, and only with `row_type = "zod"`. By default the Zod schemas describe the
rows but the generated functions cast the driver result. `zod_parse = true` makes each query
function return `Schema.parse(row)` (`z.array(Schema).parse(rows)` for `:many` and `:grouped`), so a
mismatch throws a `ZodError`. A `:opt` query that finds no row still returns `null`.

The schemas follow scythe's type mapping, which can differ from what the driver returns for a few
types (for example `interval`), so enabling validation on such a column can reject valid rows. With
`bigint = "bigint"` the schema expects a `bigint`, so validation only passes once
`registerScytheTypeParsers` has been called (see [`bigint`](#bigint)); with `bigint = "string"`
(the default) the schema expects the string the driver returns. `zod_parse` without
`row_type = "zod"` is a configuration error.

Validation covers the row's own scalar, array and nullable columns. The elements of a nested shape
are not validated: a `json_agg(p.*) AS posts` column is checked to be an array, but its elements, a
`row_to_json(u.*) AS author` object and a composite-typed column are typed with `z.custom<T>()`,
which performs no runtime check. An element with a wrong field type therefore passes `parse` and
reaches the caller typed as the generated interface. Scythe does not generate validators for these
nested shapes.

### `output_layout`

TypeScript backends other than the `javascript-*` modes. `"single"` (default) writes one
`queries.ts`. `"per_file"` writes one module per query file, mirroring the path under the output
directory (`queries/users.sql` becomes `users.ts`, `queries/billing/invoices.sql` becomes
`billing/invoices.ts`), plus `_common.ts` for declarations used by more than one module (named
`@row` types, enums, composites, the bigint helper). Modules import from the shared module with
relative `.js` specifiers (`./_common.js`, `../_common.js`), which resolve to the `.ts` sources
under `node16`, `nodenext` and `bundler` module resolution. `_common.ts` is omitted when nothing is
shared. Module paths are relative to the static prefix of the `queries` glob (`queries/**/*.sql`
gives `queries`), so a query file added in a sibling directory never renames an existing module; when
several globs have different prefixes, the deepest directory all matched files share is used. Two
query files that map to the same module, or a query file named `_common`, are an error.
Every module carries its own provenance header, and `scythe check` verifies all of them. A module's
`queries=` fingerprint covers the whole query set and the queries assigned to that module, so two
query files that swap their contents report drift on both modules. `scythe check` also
reports (SC-PRV08) a generated module that no current query file maps to, which is what a moved or
renamed query file leaves behind until `scythe generate` removes it. An unsupported backend rejects
the option.

`scythe generate` treats the output directory of a `per_file` target as its own: after every block
has been written, it deletes every file there that has the target's extension, carries a complete
scythe provenance header (version, backend, engine and schema) for the same backend and engine, and
was not written by this run. That removes
`_common.ts` once nothing is shared, the module of a deleted query file, and the `queries.ts` of an
earlier `single` layout. A file without a provenance header, or one that cannot be read as text, is
never touched, and `node_modules` and dot directories are not searched. A run that fails writes
nothing it would clean up after, and deletes nothing; so does a run whose `--validate-output` check
failed. A file another target of the same run wrote is never deleted, however the two paths are
spelled. Switching back to `single` does not delete the
per-file modules; remove them by hand.

Give each configuration its own output directory, and do not nest one configuration's output
inside another's: generated files of the same backend and engine below the output directory are
indistinguishable from this target's stale ones. Two `[[sql]]` blocks that would write the same file
(for instance `_common.ts` of two `per_file` blocks into one directory) are an error naming both,
however the two `output` paths are spelled (`gen` and `gen/sub/..` are one directory). Every destination of every block is
checked before the first file is written, so such a clash, like any other configuration error,
writes nothing.

### `json_types_import`

TypeScript backends other than the `javascript-*` modes. `-- @json payload = SourceThread` emits
`payload: SourceThread` and nothing else, so `tsc` fails with TS2304 unless the type is global. Set
`json_types_import` to the module the types come from and the generated code starts with one
`import type { ... } from "<module>";` naming every type the queries reference, sorted and without
duplicates. A file whose queries reference no `@json` type gets no import.

```toml
[[sql.gen]]
backend = "typescript-pg"
output = "src/gen"
json_types_import = "../types/json"
```

The specifier is written as given, so a relative one is relative to the generated file. With
`output_layout = "per_file"` it is read as relative to the output directory and rebased for modules in
subdirectories (`../types/json` becomes `../../types/json` in `billing/invoices.ts`); each module imports only
the types its own queries reference; `.` and `..` are rebased the same way. The root identifier of every type
path is imported (`Item` for `Item[]`, `Array<Item>` and `Record<string, Item>`; `models` for
`models.Payload`). Names the resolver already maps (`int32`, `uuid`, `enum::status`, the manifest's scalar
keys) and the TypeScript globals (`Array`, `Record`, `Partial`, `Date`, `Awaited`, `Error`, `Map`, ...) are
left out, so a user type that shares a global's name is never imported: rename it or alias it in the module the
specifier names. A `-- @type col = json_typed<Item>` annotation is imported like `@json`, and its argument
must be a type name (`typeof x` and `Foo | null` are errors while `json_types_import` is set); a type attached
through a `[[sql.type_overrides]]` entry is not.

The specifier is written as given, so under `moduleResolution = "node16"` or `"nodenext"` include the
extension yourself (`json_types_import = "../types/json.js"`). A type whose name equals a declaration or
import of the module it lands in (an enum, a row type, `Pool`, `z`, or a declaration of the shared `_common.ts`)
is an error naming the type; rename it. The value must be non-empty and free of quotes, backslashes, backticks
and line breaks; a backend that does not write TypeScript modules rejects the option.

### `batch_transaction`

`typescript-pg` only. `:batch` helpers take the caller's client, so a hard-coded `BEGIN`/`COMMIT`
committed the caller's open transaction. This option selects the behaviour:

| Value | Generated body |
|-------|----------------|
| `"savepoint"` | (default) `SAVEPOINT scythe_batch` / `RELEASE` / `ROLLBACK TO` — joins the caller's transaction and never commits it. Fails loudly if the caller did not open one. |
| `"begin"` | `BEGIN` / `COMMIT` / `ROLLBACK` — the old standalone behaviour. |
| `"none"` | No transaction statements; the caller owns atomicity. |

### `namespace`

Controls the PHP namespace declaration emitted at the top of every generated file. Applies to `php-pdo` and `php-amphp` backends.

| Value | Description |
|-------|-------------|
| `"App\\Generated"` | (default) |
| any valid PHP namespace | Emits `namespace <value>;` |
| `""` (empty string) | Omits the `namespace` declaration entirely |

```toml
[[sql.gen]]
backend = "php-pdo"
output = "src/generated"
namespace = "App\\Database\\Generated"
```

Set `namespace = ""` for scripts or frameworks that do not use namespaces.

### `extension_functions`

Generates query functions as idiomatic Kotlin [extension functions](https://kotlinlang.org/docs/extensions.html) on the connection receiver, instead of taking the connection as the first parameter. Applies to `kotlin-jdbc` and `kotlin-r2dbc`. Default `false` (non-breaking).

| Value | Description |
|-------|-------------|
| `false` | (default) `fun getUser(conn: Connection, id: Int): UserRow?` |
| `true` | `fun Connection.getUser(id: Int): UserRow?`, called as `connection.getUser(id)` |

```toml
[[sql.gen]]
backend = "kotlin-jdbc"
output = "src/generated"
extension_functions = true
```

When enabled, value-returning functions use expression bodies, and `kotlin-r2dbc` becomes a `suspend` extension on `io.r2dbc.spi.Connection` (the caller owns the connection lifecycle).

### `manifest`

Each backend ships with a built-in manifest holding its type mappings, naming conventions, and import rules. `manifest` points at a **partial** manifest that is merged over it, so you can retarget a few mappings without restating the rest.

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

The path resolves against the directory containing `scythe.toml`, not the directory you run `scythe` from — the same rule every other path in the config follows. Generated output is therefore identical no matter where the command is invoked.

The override is **per target**. A backend name alone does not identify a manifest: `rust-sqlx` covers five engines and `java-jdbc` nine, and each engine has its own type mappings. Because `manifest` sits on a `[[sql.gen]]` target, it inherits that target's engine from the enclosing `[[sql]]` block, and two targets naming the same backend under different engines each get their own override.

#### Merge rules

| Section | Granularity | New keys |
|---------|-------------|----------|
| `[types.scalars]` | per key | rejected |
| `[types.containers]` | per key | rejected |
| `[types.docblock_containers]` | per key | rejected |
| `[imports.rules]` | per key | allowed |
| `[naming]` | per field, whole value | rejected |

Map-valued tables merge one key at a time: a key you list replaces exactly that entry, and every key you omit keeps its built-in value. `[naming]` fields replace whole values; omitted fields inherit.

`[naming]` accepts four fields — `struct_case`, `fn_case`, `enum_variant_case` and `row_suffix`. The list is an allowlist rather than a mirror of the manifest, so any other naming field is a parse error, not a silent no-op.

:::caution[Breaking: acronym handling changed for `PascalCase` and `camelCase`]
Every case conversion now normalizes a run of consecutive capitals (an acronym, or an
`ID`/`URL`-style suffix) the same way: `to_pascal_case` — which backs `struct_case = "PascalCase"`,
set by every one of scythe's 102 shipped manifests — previously returned a mixed-case input with no
underscore unchanged, so `CreateAPIKey` produced the row type `CreateAPIKeyRow`, preserving the
`APIKey` run. It now routes through the same snake_case normalization `to_camel_case` (`fn_case =
"camelCase"`) uses, producing `CreateApiKeyRow`:

| Query name | Old `struct_case = "PascalCase"` row type | New |
|---|---|---|
| `CreateAPIKey` | `CreateAPIKeyRow` | `CreateApiKeyRow` |
| `RetrieveUserAccountByID` | `RetrieveUserAccountByIDRow` | `RetrieveUserAccountByIdRow` |

This is not limited to TypeScript: `struct_case = "PascalCase"` is universal across every backend,
so every language's generated struct, row-type, and enum-type name changes for any query, table, or
enum name with an acronym run. `to_camel_case` (`fn_case = "camelCase"`, set by 53 of the 102
manifests) is now defined in terms of the fixed `to_pascal_case`, guaranteeing struct and function
names derived from the same identifier agree — its own output for some inputs may shift too where
the two previously disagreed. `fn_case = "snake_case"` is unaffected. Update call sites that
reference an old identifier after regenerating.
:::

`[types.scalars]`, `[types.containers]` and `[types.docblock_containers]` are replace-only. Neutral type names (`int32`, `datetime_tz`, `array`, …) are a fixed vocabulary, so a key outside it is a typo — and a silently accepted typo would leave the original mapping in place and generate code you did not ask for. `[imports.rules]` does accept new keys, because its keys are prefixes of the *generated* language types, which necessarily change when you retarget a scalar.

`[types.docblock_containers]` maps the same container names as `[types.containers]`, but is used only where the target language accepts a type in a comment rather than in a native type position — a PHPStan docblock today. A container it omits falls back to `[types.containers]`, so only the PHP backends declare it: `array` maps to a bare `array` natively, because `public array<string> $tags` is a PHP parse error, and to `array<{T}>` in the docblock, because a bare `array` is `array<mixed, mixed>` at PHPStan level 9. Its accepted keys are the container vocabulary, not just the ones the backend already overrides for docblocks.

There is no `[backend]` section. `name`, `language`, `file_extension`, and `engine` are identity, not configuration.

`manifest` is read by `scythe generate` and exists only on the `[[sql.gen]]` array form; the legacy `[sql.gen.rust]` syntax below has no equivalent key.

#### Errors

Every problem fails `scythe generate` and names the backend, the resolved absolute path, and the offending key. Nothing falls back to the built-in manifest silently.

```text
error: backend 'rust-sqlx': invalid manifest override '/repo/manifests/rust-sqlx-custom.toml':
  manifest error: unknown [types.scalars] key 'int_64' (did you mean 'int64'?);
  this table may only override mappings the backend already defines
```

A missing file is an error, not a fallback:

```text
error: backend 'rust-sqlx': failed to read manifest override '/repo/manifests/nope.toml':
  No such file or directory (os error 2)
```

### `[sql.gen.rust]`, `[sql.gen.python]`, `[sql.gen.typescript]`, `[sql.gen.go]`, `[sql.gen.kotlin]` (legacy)

The legacy syntax is still supported but limited to a single backend per language. Each table takes a
`target` string that resolves to a full backend name; `[sql.gen.rust]` additionally accepts `derive`
and `serde`.

```toml
[sql.gen.rust]
target = "sqlx"                        # -> rust-sqlx
derive = ["Debug", "Clone", "serde::Serialize"]
serde = true

[sql.gen.python]
target = "psycopg3"                    # -> python-psycopg3

[sql.gen.typescript]
target = "pg"                          # -> typescript-pg

[sql.gen.go]
target = "pgx"                         # -> go-pgx

[sql.gen.kotlin]
target = "jdbc"                        # -> kotlin-jdbc
```

| Table | Field | Type | Required | Accepted `target` values |
|-------|-------|------|----------|---------------------------|
| `[sql.gen.rust]` | `target` | string | yes | `sqlx`, `tokio-postgres`, `tiberius`, `sibyl` |
| `[sql.gen.rust]` | `derive` | string[] | no | Additional derive macros for generated structs. |
| `[sql.gen.rust]` | `serde` | bool | no | Add serde Serialize/Deserialize derives. |
| `[sql.gen.python]` | `target` | string | yes | `psycopg3`, `asyncpg`, `aiomysql`, `aiosqlite`, `duckdb`, `pyodbc`, `oracledb`, `snowflake` |
| `[sql.gen.typescript]` | `target` | string | yes | `pg`, `postgres`, `mysql2`, `better-sqlite3`, `node-sqlite`, `duckdb`, `wasm-sqlite`, `kysely`, `mssql`, `oracledb`, `snowflake` |
| `[sql.gen.go]` | `target` | string | yes | `pgx`, `database-sql`, `godror`, `gosnowflake` |
| `[sql.gen.kotlin]` | `target` | string | yes | `jdbc`, `exposed`, `r2dbc` |

`target` resolves to a backend name by prefixing the language (e.g. `[sql.gen.python] target =
"psycopg3"` resolves to the `python-psycopg3` backend). `derive` and `serde` are Rust-only; the other
four tables accept only `target`. Anything beyond a single backend per language, or backend options
like `row_type` and `field_case`, requires the `[[sql.gen]]` array form above.

### `[[sql.type_overrides]]`

| Field | Type | Description |
|-------|------|-------------|
| `column` | string | Target a specific column (`table.column`). If both `column` and `db_type` are set on the same entry, `column` wins silently — nothing rejects setting both. |
| `db_type` | string | Target all columns whose *neutral* type matches this value (see [Custom Types](/scythe/guide/custom-types/) for what "neutral type" means here). |
| `type` | string | Neutral type to use (e.g. `string`, `json`, `int64`). |

### `[check]`

| Field | Type | Required | Description |
|-------|------|----------|-------------|
| `ignore_objects` | string[] | no | Globs of live database objects that `scythe check --database-url` leaves out of the schema drift comparison, and that `scythe snapshot` leaves out of a snapshot. Both always leave out scythe's own `scythe_schema_migrations` table. |

In a database shared with other tools, objects the project does not own (another library's tables,
extension-created objects, a job queue's schema) would be reported as drift. A glob matches an object's
qualified name (`schema.name`) or its bare `name`, ignoring case. The globs use the same syntax as
`schema = [...]` (`*`, `?`, `[abc]`, `[!abc]`); `*` also matches the `.` between schema and name, and `**`
means the same as `*`. A glob that is not valid fails the run, before any database is contacted, with an
error that names it (`invalid glob 'queue[': ...`). A DDL object written without a schema is matched under the schema of the
live object it compares against, so `public.users` also ignores `CREATE TABLE users`.

```toml
[check]
ignore_objects = ["other_tool_*", "queue.*", "public.legacy_status"]
```

An ignored object is left out of both sides of the comparison, so it is never reported as undeclared,
missing or mismatched. The drift check models tables, views, enum types and composite types (here
`public.legacy_status` is an enum); functions and sequences are not compared, so listing them has no
effect. `scythe check` prints how many live objects
the globs matched; a count of zero means a glob matches nothing, usually a typo.

### `[lint]`

See [Linting](/scythe/guide/linting/) for the full list of rules and categories.

A `[lint.rules]` key that names no rule is reported once per run on stderr by `scythe check`,
`scythe lint` and `scythe audit` (not by `audit --list-rules`, `--explain`, `--explain-locks` or
`--cluster-scope`, which return before the check), with the closest known id when one is near:

```text
scythe lint: warning: [lint.rules] unknown rule id "SC-S1", did you mean "SC-S01"?
```

The entry is ignored and the exit code is unchanged. `SC-ALLOW01` and `SC-ALLOW02` are reported too:
their severity is fixed (error and warning) and cannot be configured, and `-- @allow` cannot name them.
Correct the malformed annotation behind `SC-ALLOW01`; remove the unused one behind `SC-ALLOW02`. Ids of
user-defined rules (`[[audit.rule]]` and the files in `[audit] extra_rules`) are known if `scythe audit`
would accept them (they start with `USER-`); an `extra_rules` file that does not load is named beside the
unknown ids. Under `scythe generate --strict` (or `strict = true` under `[scythe]`) an unknown id is an
error: nothing is written and the exit code is 1.

### `[fmt]`

```toml
[fmt]
exclude = ["migrations/**"]
```

| Field | Type | Required | Description |
|-------|------|----------|-------------|
| `exclude` | array of strings | no | Globs, relative to the config file's directory, of `schema`/`queries` files `scythe fmt` leaves untouched (e.g. applied migrations). Combined with `--exclude`. Also applies to files named on the command line, so a pre-commit hook honours it. |

Unknown keys under `[fmt]` are rejected. `[fmt] exclude` applies to `scythe fmt` only. See [Formatting](/scythe/guide/formatting/#excluding-files).

### `[lint.sqruff]`

Controls the sqruff style-rule integration used by `scythe lint` (not `scythe fmt`, which always runs
sqruff's default rule set and ignores this table entirely -- except for `LT01`, which is excluded
under `scythe fmt` too; see [Formatting](/scythe/guide/formatting/)).

```toml
[lint.sqruff]
enabled = true      # set to false to skip sqruff entirely under `scythe lint`

[lint.sqruff.rules]
"LT01" = "off"      # bare sqruff codes, not the SQ- prefix scythe uses in output
```

| Field | Type | Required | Description |
|-------|------|----------|-------------|
| `enabled` | bool | no | When `false`, `scythe lint` skips sqruff entirely (no sqruff findings). Does not affect `scythe fmt`, which never reads `[lint.sqruff]`. |
| `rules` | table | no | Per-rule status keyed by bare sqruff code (e.g. `"LT01"`). Only `"off"` is supported -- sqruff has no per-rule severity, so any other value is rejected as a config error, as is an unrecognized rule code. A rejected table fails the entire `scythe lint` run, scythe's own rules included. Inert when `enabled = false`. See below. |

See [Linting](/scythe/guide/linting/#sqruff-configuration) for details.

### `[inspect]`

Configures `scythe inspect`, the live-database health-check command. See the
[Inspect guide](/scythe/guide/inspect/#project-configuration-inspect-in-scythetoml) for the full
field reference, including `[inspect.severity_overrides]`, `[[inspect.suppression]]`, and
`[[inspect.check]]` for user-defined checks (IDs must be prefixed `USER-INS-`).

```toml
[inspect]
database_url = "postgres://localhost/dev"
api_schemas  = ["public", "api"]
extra_rules  = ["./inspect-rules.toml"]
```

### `[plan]`

What [`scythe plan`](/scythe/guide/plan-apply/#configuration) compares. Its flags add to these settings, except
`--schema`, which replaces `schemas`.

```toml
[plan]
schemas = ["public", "app"]  # default: every user schema
grants = true                # also plan privileges
ownership = false            # also plan owners
history_tables = []          # migration history tables to leave alone
ignore_objects = []          # globs of objects only the database has
```

### `[audit]`

Configures `scythe audit`'s user-defined rules and how it derives a migration file's transaction state.
See the [Audit guide](/scythe/guide/audit/#user-defined-rules) for the full field reference and available
matchers. Custom rule IDs must be prefixed `USER-`. `migration_transaction` (`"auto"` by default,
`"per-file"` or `"none"`) says whether the migration runner wraps each file in a transaction; see
[Migration context](/scythe/guide/audit/#migration-context). `[audit.migration]` (`pg_version`, default
`15`; `lock_timeout_set_externally`; `stable_functions`) tells the migration rules which PostgreSQL the
migrations run on and what the role sets; an unknown key is an error. See
[Server settings](/scythe/guide/audit/#server-settings).

```toml
[audit]
migration_transaction = "auto"
extra_rules = ["./security_rules.toml"]

[audit.migration]
pg_version = 15
lock_timeout_set_externally = false
stable_functions = []

[[audit.rule]]
id = "USER-001"
name = "no-debug-functions"
severity = "error"
description = "calls to debug-only functions should not ship"
message = "call to debug function `{func}` — remove before merging"
matcher = "function_name_in_set"

[audit.rule.matcher_args]
functions = ["dump_internal_state", "debug_print"]
```

## Multiple SQL Blocks

You can define multiple `[[sql]]` blocks for different databases or schemas:

```toml
[scythe]
version = "1"

[[sql]]
name = "users"
engine = "postgresql"
schema = ["sql/users/schema.sql"]
queries = ["sql/users/queries/*.sql"]
output = "src/generated/users"

[[sql]]
name = "analytics"
engine = "postgresql"
schema = ["sql/analytics/schema.sql"]
queries = ["sql/analytics/queries/*.sql"]
output = "src/generated/analytics"
```

## Engine Aliases

Aliases resolve to one of six `SqlDialect` variants (`crates/scythe-core/src/dialect.rs`).
`duckdb`, `redshift`, `cockroachdb`, and `crdb` are not separate dialects — they alias directly to
the PostgreSQL dialect and get identical parsing and type resolution.

| Alias | Resolves to |
|-------|--------|
| `postgresql`, `postgres`, `pg`, `cockroachdb`, `crdb`, `duckdb`, `redshift` | PostgreSQL |
| `mysql`, `mariadb` | MySQL |
| `sqlite`, `sqlite3` | SQLite |
| `mssql`, `sqlserver`, `tsql` | MsSql |
| `oracle` | Oracle |
| `snowflake` | Snowflake |
