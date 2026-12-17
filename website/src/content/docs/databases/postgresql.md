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
- **Advisory locks** -- `pg_advisory_lock`, `pg_advisory_xact_lock` and their `_shared` forms, and
  `pg_advisory_unlock_all`, return `void`; the `pg_try_advisory_*` functions and `pg_advisory_unlock[_shared]`
  return a non-null `bool`. A placeholder key is `int64` (one key) or `int32` (two keys)
- **`void` results** -- a column of type `void` (an advisory lock, or a function declared `RETURNS void`) is
  ignored by `:exec`, `:exec_rows`, `:exec_result` and `:batch`; under `:one`, `:opt`, `:many` and `:grouped`
  it is an error that suggests `:exec`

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
- Row-locking clauses `FOR UPDATE`, `FOR NO KEY UPDATE`, `FOR SHARE` and `FOR KEY SHARE`, with `OF table`,
  `NOWAIT` and `SKIP LOCKED`, are supported; the generated query keeps the clause as written
- Schema files may contain `REINDEX`, `CLUSTER`, `DO`, `CREATE PUBLICATION`, `DROP INDEX CONCURRENTLY` and
  `VACUUM` with an option list; they are skipped and add nothing to the catalog. Anything such a statement
  does is not seen either: tables created by DDL inside a `DO` body are not in the catalog. A `DO` is
  recognised only when a dollar-quoted or `'` string follows it, directly or after `LANGUAGE <name>`
- `scythe audit` does not audit the body of a `DO` block or any of those statements: it reports each as an
  `SC-PARSE04` warning. A strict pipeline should set `[lint.rules] "SC-PARSE04" = "error"` so the audit fails
  on them, and run `scythe audit --ignore-suppressions` so an inline `ignore[SC-PARSE04]` cannot hide one.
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
- The catalog records what each view reads: the tables and views in its query (a `WITH` alias is not one, and
  it shadows a table only within the query that declares it: in a plain `WITH` a query reads the aliases
  declared before it, never itself or the ones after), the functions it calls (also as a table function in
  `FROM`), and the enums, composite types and domains it casts to (also `'x'::mood[]` and `mood 'x'`) or has
  columns of. Dropping a table, view or type with `CASCADE` also drops the views that read it, and the views
  over those, so a query against such a view no longer type-checks. Without `CASCADE` (or with `RESTRICT`) the
  drop is a syntax error that names the dependent views, as PostgreSQL refuses it, and the catalog is
  unchanged; views dropped in the same statement (`DROP VIEW v1, v2`) do not block it. A `DROP` of several
  names checks all of them before removing any, so a refused or failing one changes nothing. `ALTER ... RENAME
  TO` and `CREATE OR REPLACE VIEW` keep the links. Other dialects keep a view over a dropped table, as MySQL
  and SQLite do.
- The catalog also records the columns a view reads: those it names anywhere in its query (select list,
  `WHERE`, `JOIN`, `GROUP BY`, `ORDER BY`, `USING`) and every column a `SELECT *` or `t.*` expands to, as of
  the view's creation. `ALTER TABLE ... DROP COLUMN` of a column a view reads is a syntax error that names the
  views, and with `CASCADE` it drops them and the views over them; a column no view reads drops as before.
  `RENAME COLUMN` and `RENAME TO` keep the links. An unqualified column counts for every relation of the query
  that has a column of that name, so a view may be taken to read a column it only shares a name with, never
  to miss one it reads.
- A catalog built from an inspected database (`scythe_inspect::fetch_live_catalog`) links its views the same
  way: the inspector reads each view's definition with `pg_get_viewdef`. A definition that does not parse as a
  single query does not fail the build: that view is kept without relation or column dependencies, so a drop
  of what it reads is neither refused nor cascaded to it.
- A function never refuses a drop. The catalog does not record which overload a view calls (built-in functions
  and overloads make resolving a bare name unreliable), so a view that calls a function depends on the name:
  `DROP FUNCTION name(types)` of one overload of several does not touch it, and dropping the last overload
  with `CASCADE` removes the view and the functions declared over the view's row type. Without `CASCADE` the
  view stays, even when the function it called is gone. A call counts only when its name is qualified or the
  replay `search_path` holds the function: a bare `lower(name)` is never taken for `app.lower` of some other
  schema, as it is most likely the built-in.
- `DROP TYPE ... CASCADE` and `DROP DOMAIN ... CASCADE` remove the views that depend on the type and the table
  columns of that type (also arrays of it), with the views that read those columns, as PostgreSQL does.
  Without `CASCADE` the columns stay in the catalog: dropping a type table columns still use is not refused.
- On PostgreSQL, `ALTER TABLE`, `RENAME TO` and `DROP` resolve a name the way queries do. An unqualified name
  resolves through the catalog's `search_path` when one is set, otherwise to `public`, then to the matching
  schema whose name sorts first. `CatalogBuilder::search_path` sets that path for a catalog built from an
  inspected database; it does not affect the replay of schema files, which has no path of its own until a file
  sets one. A `public.`-qualified name (or one qualified with the first schema of the `search_path`) also
  matches a relation created without a schema; any other qualifier does not. Renaming a relation onto a name
  that already exists in its schema is an error, and the new name of a `RENAME TO` is one identifier, so
  `RENAME TO "a.b"` keeps the dot. Other dialects match these names as written (see
  [MySQL](/scythe/databases/mysql/#schema-files) and [SQLite](/scythe/databases/sqlite/#schema-files)).
- `SET search_path`, `SET LOCAL search_path`, `RESET search_path` and `SELECT set_config('search_path',
  '<schemas>', <is_local>)` (which `pg_dump` uses to empty the path) are applied while a file is replayed. An
  unqualified table, view, type, domain or function is created in the first schema the path names, as schemas
  are commonly created outside the replayed files; only a schema a replayed file dropped with `DROP SCHEMA`
  (and did not create again) is passed over, and `public` is the fallback. So `SET search_path = app; CREATE
  TABLE users (...)` registers `app.users`, as does `SET search_path = app, public`, while after `DROP SCHEMA
  app` the latter registers `public.users`. Later unqualified `ALTER`, `RENAME` and `DROP` statements and
  queries resolve through the path. Without a `SET`, names are registered as written. An empty path has no
  schema to create in, so an unqualified `CREATE` after `pg_dump`'s `set_config('search_path', '', false)` is
  an error, and an unqualified `ALTER` or `DROP` finds nothing; `pg_dump` output qualifies every name and
  replays unchanged. `"$user"`, `pg_catalog` and `pg_temp` are skipped: scythe does not know the session user,
  and nothing is created in the other two. `SET LOCAL` and `set_config(..., true)` last until the `COMMIT` or
  `ROLLBACK` that ends the transaction. A migration runner wraps each file in one, so outside an explicit
  `BEGIN` they last to the end of the file (or to a `COMMIT` or `ROLLBACK`); inside `BEGIN` they end with the
  block, and a `ROLLBACK` also undoes a plain `SET` made inside it. A `ROLLBACK` does not remove the objects
  the block created: they stay in the catalog. Each schema file starts with no path, so a path set in one file
  does not carry into the next, `DEFAULT` and `RESET` return to no path, and queries resolve names as usual
  once replay is done. A value that is not a literal list of names (`SET search_path FROM CURRENT`,
  `set_config` with a computed value) is not applied, and `SAVEPOINT` and `ROLLBACK TO`, `DISCARD ALL` and
  `SET SESSION AUTHORIZATION` do not change the path. The body of a `BEGIN ATOMIC ... END` function stays in
  its `CREATE FUNCTION`, so its `END` is never read as a `COMMIT`.
- Temporary tables and views (`CREATE TEMP TABLE`, `CREATE TEMP VIEW`, `CREATE TEMP TABLE ... AS`, `SELECT ...
  INTO TEMP`) are registered under `pg_temp` whatever the `search_path` is, even an empty one, so `SET
  search_path = ''; CREATE TEMP TABLE staging (...)` loads and a temporary table never lands in the first
  schema of the path. An unqualified name resolves to the `pg_temp` relation first, as in PostgreSQL, and
  shadows a table of the same name.
- `DROP SCHEMA [IF EXISTS] name [, ...] [CASCADE | RESTRICT]` is applied. `CASCADE` removes every table, view,
  type, domain and function of the schema, and the views and functions of other schemas that read or are
  declared over them; without it a schema that holds any of them is a syntax error (`cannot drop schema app
  because other objects depend on it`) and nothing is dropped, and every name of the statement is checked
  before any is dropped. Objects registered without a schema belong to `public`, so `DROP SCHEMA public
  CASCADE; CREATE SCHEMA public;` empties it. A schema the replayed files never created is dropped without
  complaint: schemas may come from outside them. A dropped schema is passed over when an unqualified `CREATE`
  picks its schema, until a `CREATE SCHEMA` brings it back.
- `CREATE SCHEMA app CREATE TABLE t (...) CREATE VIEW v AS ...` creates its schema elements (`CREATE` and
  `GRANT` statements) in `app`. Their unqualified names resolve with `app` in front of the `search_path` in
  force, or in front of `public` when none is set, so an element can read a table of `public` that an earlier
  statement created. A `WITH GRANT OPTION` belongs to its `GRANT`. Only PostgreSQL replays schema elements:
  for the other dialects `CREATE SCHEMA` creates the schema and the statements written inside it are not
  replayed, so write them as separate statements.
- Function overloads are told apart by argument type as PostgreSQL does: typmods do not count (`varchar(10)`
  is `varchar`, `numeric(10,2)` is `numeric`), aliases are one type (`int4` and `integer`, `character varying`
  and `varchar`, `timestamptz` and `timestamp with time zone`, `float` and `double precision`, `float(p)` and
  `real` up to 24 bits, `double precision` above), `varchar` and `text` are different types, `"char"` is not
  `char`, `name` is its own type, and a domain and its base type are different overloads. An enum, composite
  type, domain or table row type argument is identified by the key its name resolves to through the
  `search_path`, so `mood` and `app.mood` are one overload when the path makes them so; a type the catalog
  does not define (`citext` from an extension) is identified by its last name part, so `citext` and
  `public.citext` are one type. `ALTER TYPE ... RENAME TO` and `ALTER TABLE ... RENAME TO` rename the type or
  row type in the functions declared over it, and dropping a type, domain, table, view or schema with
  `CASCADE` drops those functions. Output (`OUT` and `TABLE`) arguments are not part of the identity, `INOUT`
  and `VARIADIC` ones are. Names of functions and types are matched without regard to case, quoted or not,
  where PostgreSQL keeps `"F"` and `f` apart. `CREATE OR REPLACE FUNCTION` and `DROP FUNCTION name(types)`
  find the overload by that identity. Replacing a function with another return type is an error on PostgreSQL,
  where the return types are compared by the same identity (`varchar(10)`, `varchar` and `character varying`
  are one return type, and a set and a single value differ, a lone `OUT` argument or one-column `TABLE` is
  just its type, and the columns of a row of several `OUT` or `TABLE` columns compare by name and type); the
  other dialects (`CREATE OR ALTER`, `OR REPLACE`) have no overloading, so a name is one function that a
  second `CREATE FUNCTION` of it must replace, whatever it now returns. On PostgreSQL a replacement also keeps
  the name of every input argument that had one (`cannot change name of input parameter "a"`; naming an
  unnamed argument is fine) and does not remove parameter defaults (`cannot remove parameter defaults from
  existing function`). A function that has neither `RETURNS` nor output arguments is an error. `DROP FUNCTION
  name` without a signature is an error when the schemas the name is visible through (the `search_path`, else
  `public`) hold several overloads of it. A signature the catalog holds no overload for is ignored, with or
  without `IF EXISTS`, as it may be a function of an extension or a built-in.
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
