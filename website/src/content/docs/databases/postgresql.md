---
title: PostgreSQL
description: Scythe's primary and most complete SQL dialect -- supported features and type mapping table.
---

Scythe's primary and most complete dialect. Every feature below is parsed and compiled; the two
caveats worth knowing before you rely on them are runtime composite decoding and nested aggregates,
both noted where they apply.

## Supported features

- **Enums** -- `CREATE TYPE ... AS ENUM (...)` parsed and mapped to `enum::name`
- **Composite types** -- `CREATE TYPE ... AS (...)` mapped to `composite::name`
- **Arrays** -- `TEXT[]`, `INTEGER[]`, etc. mapped to `array<T>`
- **JSONB / JSON** -- mapped to `json`; typed JSON via `@json` annotation
- **Nested aggregates** -- `json_agg`/`jsonb_agg` and `row_to_json`/`to_json`/`to_jsonb` over
  `alias.*` mapped to `json_nested<T>`
- **Views** -- resolved through underlying table definitions
- **Domains** -- `CREATE DOMAIN` resolved to base type with NOT NULL propagation
- **Range types** -- `int4range`, `tstzrange`, etc. mapped to `range<T>`
- **Network types** -- `INET`, `CIDR`, `MACADDR` mapped to `inet`

## Type mapping table

| PostgreSQL Type | Neutral Type | Notes |
|----------------|-------------|-------|
| `SERIAL` / `INTEGER` / `INT4` | `int32` | SERIAL implies NOT NULL |
| `BIGSERIAL` / `BIGINT` / `INT8` | `int64` | |
| `SMALLSERIAL` / `SMALLINT` / `INT2` | `int16` | |
| `REAL` / `FLOAT4` | `float32` | |
| `DOUBLE PRECISION` / `FLOAT8` | `float64` | |
| `NUMERIC` / `DECIMAL` | `decimal` | Precision is stripped |
| `MONEY` | `decimal` | Fixed-point currency type |
| `TEXT` / `VARCHAR` / `CHAR` | `string` | All character types unify to `string` |
| `XML` | `string` | No driver surfaces it as anything richer |
| `BOOLEAN` / `BOOL` | `bool` | |
| `BYTEA` | `bytes` | |
| `UUID` | `uuid` | |
| `DATE` | `date` | |
| `TIME` / `TIME WITHOUT TIME ZONE` | `time` | |
| `TIMETZ` / `TIME WITH TIME ZONE` | `time_tz` | |
| `TIMESTAMP` / `TIMESTAMP WITHOUT TIME ZONE` | `datetime` | |
| `TIMESTAMPTZ` / `TIMESTAMP WITH TIME ZONE` | `datetime_tz` | |
| `INTERVAL` | `interval` | |
| `JSON` / `JSONB` | `json` | |
| `INET` / `CIDR` / `MACADDR` | `inet` | |
| `INTEGER[]` | `array<int32>` | Recursive resolution |
| `TEXT[]` | `array<string>` | |
| `INT4RANGE` | `range<int32>` | |
| `INT8RANGE` | `range<int64>` | |
| `TSRANGE` | `range<datetime>` | |
| `TSTZRANGE` | `range<datetime_tz>` | |
| `DATERANGE` | `range<date>` | |
| `NUMRANGE` | `range<decimal>` | |
| User-defined enum | `enum::name` | |
| User-defined composite | `composite::name` | See note below -- most backends declare the type but do not decode it |
| Domain type | resolves to base | NOT NULL propagated |

A composite column is parsed and mapped to `composite::name` on every backend, and every backend
emits a struct/record type for it. Decoding a **nullable composite column at runtime**, however, only
works on four of the fifteen PostgreSQL backends: `rust-sqlx` and `rust-tokio-postgres` (via their
drivers' derive macros) and `java-jdbc` and `kotlin-jdbc` (which parse the composite text form). On
the other eleven -- `csharp-npgsql`, `python-psycopg3`, `python-asyncpg`, the `typescript-pg` family,
`php-pdo`, `php-amphp`, `ruby-pg`, `elixir-postgrex`, `elixir-ecto` and `go-pgx` -- the generated row
type declares the composite struct, but the driver's raw value is assigned straight through without
parsing it, so the type annotation does not match what the driver returns at runtime.

## PostgreSQL-specific annotations

```sql
-- @name GetUser
-- @returns :one
SELECT id, name, email FROM users WHERE id = $1;
```

- Parameter placeholders use `$N` syntax (`$1`, `$2`, ...)
- `RETURNING` clause support for `:one` and `:many` on INSERT/UPDATE/DELETE
- `ON CONFLICT` (UPSERT) is fully supported
- Row-locking clauses `FOR UPDATE`, `FOR NO KEY UPDATE`, `FOR SHARE` and `FOR KEY SHARE`, with `OF table`, `NOWAIT` and `SKIP LOCKED`, are supported; the generated query keeps the clause as written
- Schema files may contain `REINDEX`, `CLUSTER`, `DO`, `CREATE PUBLICATION`, `DROP INDEX CONCURRENTLY` and `VACUUM` with an option list; they are skipped and add nothing to the catalog. Anything such a statement does is not seen either: tables created by DDL inside a `DO` body are not in the catalog. A `DO` is recognised only when a dollar-quoted or `'` string follows it, directly or after `LANGUAGE <name>`
- `scythe audit` does not audit the body of a `DO` block or any of those statements: it reports each as an `SC-PARSE04` warning. A strict pipeline should set `[lint.rules] "SC-PARSE04" = "error"` so the audit fails on them, and run `scythe audit --ignore-suppressions` so an inline `ignore[SC-PARSE04]` cannot hide one.
- `SERIAL` / `BIGSERIAL` columns are automatically marked NOT NULL

## Nested aggregates

`json_agg(alias.*)`, `jsonb_agg(alias.*)`, `row_to_json(alias.*)`, `to_json(alias.*)` and
`to_jsonb(alias.*)` over a relation resolve to a struct scythe synthesizes from that relation's
columns, rather than to an opaque `json` scalar:

```sql
-- @name GetUsersWithOrders
-- @returns :many
SELECT u.id, u.name, json_agg(o.*) AS orders
FROM users u
JOIN orders o ON o.user_id = u.id
GROUP BY u.id, u.name;
```

`orders` becomes `Option<sqlx::types::Json<Vec<GetUsersWithOrdersRowOrders>>>` on `rust-sqlx`, with
the struct declared alongside the row struct.

`json_agg(json_build_object(...))`/`jsonb_agg(jsonb_build_object(...))` also infer a struct, with
fields taken from the call's own string-literal keys instead of the relation's schema -- see
[the inline form](/scythe/guide/type-inference/#the-json_build_object-inline-form) for the
nullability rules, which differ from the whole-row form above.

This is PostgreSQL-only, and among PostgreSQL-compatible engines it applies to PostgreSQL and
CockroachDB. Redshift is excluded: it uses the PostgreSQL dialect but has no `json_agg`. Nine backends
decode the result -- `rust-sqlx`, `rust-tokio-postgres`, `go-pgx`, `python-psycopg3`, `php-pdo` and
`php-amphp`, plus `typescript-pg`, `typescript-postgres`, and PostgreSQL `typescript-kysely`. On every
other backend the column keeps the plain `json` mapping.

See [Type Inference](/scythe/guide/type-inference/#nested-aggregates) for naming, nullability and JSON
key handling.

## Schema files

Scythe replays the files listed under `schema` in order to build its catalog, so a migration set and a
`pg_dump --schema-only` snapshot both work as input.

- `CREATE`, `ALTER TABLE` (including `RENAME COLUMN` and `RENAME TO`), `ALTER VIEW ... RENAME TO` and
  `DROP TABLE`, `DROP VIEW`, `DROP MATERIALIZED VIEW`, `DROP TYPE`, `DROP DOMAIN` and `DROP FUNCTION` are
  applied, in statement order. A dropped object is no longer visible to queries. A renamed relation stays in
  its schema, and a view stays a view.
- An unqualified `DROP TYPE` removes one type: enums, composite types and domains share a namespace, and
  the name resolves to a single one of them. `DROP FUNCTION name(types)` removes the overload with that
  signature from the first schema that has one; a qualified name only looks in its own schema, except that the
  default schema (`public`, or the first schema of the catalog's `search_path`) also matches a function created
  without a schema.
- Dropping a table or view that is not in the catalog is an `UNKNOWN_TABLE` error unless `IF EXISTS` is
  given, and so is dropping a view with `DROP TABLE` (or a table with `DROP VIEW`): a drop of the wrong
  relation kind reports the same `UNKNOWN_TABLE` code, as there is no separate code for it. Missing types,
  domains and functions are ignored, because the catalog does not model every kind of them (range and base
  types, procedures).
- A table created with `CREATE TABLE ... AS` (with or without `WITH NO DATA`), `SELECT ... INTO` (also over a
  `UNION`, `INTERSECT` or `EXCEPT`), `(LIKE ...)` or `PARTITION OF` is in the catalog. The columns of a
  `CREATE TABLE ... AS` or `SELECT ... INTO` table are nullable, as PostgreSQL copies no constraints (SQLite's
  `CREATE TABLE ... AS` behaves the same; MySQL keeps `NOT NULL`). `CREATE TABLE IF NOT EXISTS` and
  `CREATE ... VIEW IF NOT EXISTS` leave an existing relation of that name unchanged, with or without the
  default schema in the name.
- Views carry no link to their source tables, so `CASCADE` removes only the objects named: a view over a
  dropped table stays in the catalog, and dropping a table never fails because a view depends on it.
- On PostgreSQL, `ALTER TABLE`, `RENAME TO` and `DROP` resolve a name the way queries do. An unqualified name
  resolves through the catalog's `search_path` when one is set (`CatalogBuilder::search_path`), otherwise to
  `public`, then to the matching schema whose name sorts first. A `public.`-qualified name (or one qualified
  with the first schema of the `search_path`) also matches a relation created without a schema; any other
  qualifier does not. Renaming a relation onto a name that already exists in its schema is an error, and the
  new name of a `RENAME TO` is one identifier, so `RENAME TO "a.b"` keeps the dot. A `SET search_path`
  statement in a schema file is not applied. Other dialects match these names as written (see
  [MySQL](/scythe/databases/mysql/#schema-files) and [SQLite](/scythe/databases/sqlite/#schema-files)).
- A single-file migration with both directions contributes only its "up" part: everything from a dbmate
  `-- migrate:down` or goose `-- +goose Down` line to the end of the file is ignored (a line of that form
  inside a block comment or string does not count), so the `DROP` statements of the down section do not
  empty the catalog. Set `migration_format` on the `[[sql]]` block to read one layout strictly (`dbmate`,
  `goose`, `node-pg-migrate`) or to skip the `*.down.sql` files of paired up/down migrations (`updown`); see
  [Migration files](/scythe/guide/configuration/#migration-files).
- Identity columns, inline or added with `ALTER TABLE ... ALTER COLUMN ... ADD GENERATED ... AS IDENTITY
  (SEQUENCE NAME ...)`, are `NOT NULL` and have a default. The sequence options are ignored.
  `ALTER COLUMN ... DROP IDENTITY` removes the default and keeps the column `NOT NULL`; with `IF EXISTS`
  it leaves the ordinary default of a column that is not an identity column.
- `ALTER SEQUENCE` (for example `OWNED BY`) is accepted and has no effect on the catalog. This applies to
  the PostgreSQL dialect only.

## Queries on aliased targets

`UPDATE users u`, `DELETE FROM users u` and `INSERT INTO users AS u` qualify the target's columns with the
alias in `SET`, `WHERE`, `ON CONFLICT ... DO UPDATE` and `RETURNING`, as do the relations of an
`UPDATE ... FROM` or `DELETE ... USING` clause. A column of an outer-joined source stays nullable in
`RETURNING p.*`, and a bare relation name in a `SET` value (`SET payload = s FROM users s`) is that
relation's whole-row value, as is `excluded` in `ON CONFLICT ... DO UPDATE SET`. A name that is also a
column is that column first, so it can be ambiguous, and other dialects have no whole-row value. A relation
with an alias is named by the alias only (`UPDATE users u SET bio = users` is an unknown column).

## Placeholder syntax

PostgreSQL uses positional `$N` placeholders:

```sql
INSERT INTO users (name, email) VALUES ($1, $2);
```
