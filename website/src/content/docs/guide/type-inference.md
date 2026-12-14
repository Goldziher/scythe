---
title: Type Inference
description: How scythe infers nullability from JOINs, COALESCE, CASE, window functions, and aggregates.
---

Scythe infers types from your SQL schema and query structure. The key insight: not all columns are nullable, and not all nullable columns stay nullable after transformation.

## Neutral Type System

Scythe uses a language-neutral type vocabulary internally. Each backend maps these to concrete types.

| Neutral Type | PostgreSQL Source |
|---|---|
| `bool` | `BOOLEAN` |
| `int16` | `SMALLINT` |
| `int32` | `INTEGER`, `SERIAL` |
| `int64` | `BIGINT`, `BIGSERIAL` |
| `float32` | `REAL` |
| `float64` | `DOUBLE PRECISION` |
| `string` | `TEXT`, `VARCHAR`, `CHAR` |
| `bytes` | `BYTEA` |
| `decimal` | `NUMERIC`, `DECIMAL` |
| `uuid` | `UUID` |
| `date` | `DATE` |
| `time` | `TIME` |
| `time_tz` | `TIME WITH TIME ZONE` |
| `datetime` | `TIMESTAMP` |
| `datetime_tz` | `TIMESTAMPTZ` |
| `interval` | `INTERVAL` |
| `json` | `JSON`, `JSONB` |
| `inet` | `INET`, `CIDR` |

## Nullability from JOINs

Columns from the right side of a `LEFT JOIN` are always nullable, even if the column is defined as `NOT NULL`:

```sql
-- @name GetUserOrders
-- @returns :many
SELECT u.id, u.name, o.total
FROM users u
LEFT JOIN orders o ON u.id = o.user_id;
```

| Column | Type | Nullable | Reason |
|--------|------|----------|--------|
| `u.id` | `int32` | no | Left side of LEFT JOIN |
| `u.name` | `string` | no | Left side of LEFT JOIN |
| `o.total` | `decimal` | **yes** | Right side of LEFT JOIN |

Similarly, columns from the left side of a `RIGHT JOIN` become nullable.

The same widening applies to `LEFT SEMI JOIN` and `LEFT ANTI JOIN` (the non-preserved side's columns
are not projected, but the widening rule is the same as `LEFT JOIN`). `FULL OUTER JOIN` widens **both**
sides -- every column from either table can be NULL, since a row might exist on only one side. This
also applies inside nested joins (parenthesized `FROM` clauses).

## Nullability from COALESCE

`COALESCE` strips nullability when **any** argument -- not just the last one -- is non-nullable:

```sql
-- @name GetUserDisplayName
-- @returns :one
SELECT COALESCE(nickname, name, 'Anonymous') AS display_name
FROM users WHERE id = $1;
```

`display_name` is non-nullable because the final fallback `'Anonymous'` is a non-null literal. The
same result holds if any earlier argument -- not only the last -- is itself non-nullable (for example
a `NOT NULL` column), even if later arguments are nullable.

```sql
-- @name GetUserNickname
-- @returns :one
SELECT COALESCE(nickname, name) AS display_name
FROM users WHERE id = $1;
```

If both `nickname` and `name` are nullable columns, `display_name` remains nullable.

:::caution[Oracle exception]
On Oracle, empty string literals (`''`, `N''`) evaluate to NULL rather than an empty value. A literal
fallback like `COALESCE(email, '')` is treated as a non-null literal on every other dialect, but on
Oracle the fallback itself is NULL, so `display_name` stays **nullable** there. See
[Oracle: Empty string is NULL](/scythe/databases/oracle/#notes) and the live conformance fixture
`testing_data/nullability_live/coalesce_non_null/live_coalesce_with_empty_string_default_is_null_on_oracle.json`.
:::

## Nullability from Aggregates

Aggregate functions have specific nullability rules for ordinary (non-windowed) aggregation:

| Function | Nullable? | Reason |
|----------|-----------|--------|
| `COUNT(*)` | no | Always returns a number |
| `COUNT(col)` | no | Always returns a number |
| `SUM(col)` | yes | Returns NULL for empty sets |
| `AVG(col)` | yes | Returns NULL for empty sets |
| `MIN(col)` | yes | Returns NULL for empty sets |
| `MAX(col)` | yes | Returns NULL for empty sets |

```sql
-- @name GetUserStats
-- @returns :one
SELECT
    COUNT(*) AS total_orders,
    SUM(total) AS revenue,
    MAX(created_at) AS last_order
FROM orders WHERE user_id = $1;
```

| Column | Nullable | Reason |
|--------|----------|--------|
| `total_orders` | no | COUNT is never null |
| `revenue` | yes | SUM returns NULL for empty result |
| `last_order` | yes | MAX returns NULL for empty result |

### Windowed aggregates

A windowed aggregate (`OVER (...)`) produces one output row per input row, so an empty result set
means zero output rows rather than a NULL aggregate value. Nullability differs from the non-windowed
case above:

| Function | Windowed nullability | Reason |
|----------|----------------------|--------|
| `SUM(col) OVER (...)` | no | Cannot be evaluated over zero rows within the window |
| `AVG(col) OVER (...)` | no | Same as `SUM` |
| `MIN(col) OVER (...)` / `MAX(col) OVER (...)` | same as `col` | Takes the nullability of the argument column, not `true` |

### Aggregate result types

Aggregates can widen the argument's neutral type, not just its nullability:

| Function | Argument type | Result type |
|----------|---------------|-------------|
| `SUM` | `int32` (or narrower) | `int64` |
| `SUM` | `int64` | `decimal` (arbitrary precision, since `int64` has no wider integer type) |
| `SUM` | float type | Same float type, unwidened |
| `AVG` | non-float | `decimal` |
| `AVG` | float type | `float64` |

## Nested aggregates

On PostgreSQL, `json_agg(alias.*)`, `jsonb_agg(alias.*)`, `row_to_json(alias.*)`,
`to_json(alias.*)` and `to_jsonb(alias.*)` resolve to a struct scythe synthesizes from the
aggregated relation, not to an opaque `json` scalar. The neutral type is `json_nested<T>`:

| Expression | Join | Neutral type |
|---|---|---|
| `json_agg(o.*)`, `jsonb_agg(o.*)` | inner | `json_nested<array<GetUserOrdersRowOrders>>` |
| `json_agg(o.*)`, `jsonb_agg(o.*)` | outer | `json_nested<array<nullable<GetUserOrdersOuterRowOrders>>>` |
| `row_to_json(o.*)`, `to_json(o.*)`, `to_jsonb(o.*)` | -- | `json_nested<GetOrderPayloadRowPayload>` |

`jsonb_agg` differs from `json_agg` only in storage type, and `to_json`/`to_jsonb` over a whole-row
reference return the same document `row_to_json` does, so each pair infers the same shape.

The struct name is the query name, then `Row`, then the output column name: query `GetUserOrders` with
an `AS orders` column produces `GetUserOrdersRowOrders`. A name that collides with a composite or enum
in the catalog gains a numeric suffix. Fields are the aggregated relation's columns in schema order,
each keeping its own schema nullability.

The bare-identifier form (`json_agg(o)`, where `o` is a table alias rather than a column) is
recognized the same way.

### The `json_build_object` inline form

`json_agg(json_build_object('id', o.id, 'total', o.total, ...))` (and the `jsonb` spellings) also
infers a struct, distinct from the whole-row `json_agg(o.*)` form above. Field names come from the
call's own string-literal keys rather than from the aggregated relation's schema, and field
nullability follows each value expression's real type, including outer-join widening.

`json_build_object` is not strict: the object it builds is never itself SQL NULL, not even for the
phantom all-NULL row a `LEFT JOIN` miss produces. So unlike `json_agg(o.*)`, the array element for
this form is never wrapped `nullable<>` on an outer join -- only the individual fields inside it are,
following their own nullability.

`FILTER (WHERE ...)` therefore changes nothing for this form -- there is no element nullability left
to suppress. It is recognized on the whole-row form only, where it does have an effect; see
[Nullability of the aggregate](#nullability-of-the-aggregate) below.

### Generated code

```sql
-- @name GetUsersWithOrders
-- @returns :many
SELECT u.id, u.name, json_agg(o.*) AS orders
FROM users u
JOIN orders o ON o.user_id = u.id
GROUP BY u.id, u.name;
```

Against an `orders` table of `id`, `user_id`, `total`, `weight_kg`, `notes`, `created_at`, the
`rust-sqlx` backend emits:

```rust
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct GetUsersWithOrdersRowOrders {
    pub id: i32,
    pub user_id: i32,
    pub total: rust_decimal::Decimal,
    pub weight_kg: Option<f64>,
    pub notes: Option<String>,
    pub created_at: chrono::DateTime<chrono::Utc>,
}

#[derive(Debug, Clone, sqlx::FromRow)]
pub struct GetUsersWithOrdersRow {
    pub id: i32,
    pub name: String,
    pub orders: Option<sqlx::types::Json<Vec<GetUsersWithOrdersRowOrders>>>,
}
```

`row_to_json` has no array wrapper -- one JSON object per output row rather than one element per
aggregated row:

```rust
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct GetUserAsJsonRow {
    pub payload: Option<sqlx::types::Json<GetUserAsJsonRowPayload>>,
}
```

### Nullability of the aggregate

The column is always nullable: `json_agg`/`jsonb_agg` return NULL for an empty group, and
`row_to_json`/`to_json`/`to_jsonb` over a null-extended row return SQL NULL.

An outer join widens the array *element*, not the fields. For a non-matching row PostgreSQL makes the
whole-row variable itself NULL, so `json_agg(o.*)` aggregates one JSON `null` and the column's value
is `[null]` -- never `[{"id": null, ...}]`. The same query over a `LEFT JOIN` therefore emits:

```rust
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct GetUsersWithOrdersOuterRow {
    pub id: i32,
    pub orders: Option<sqlx::types::Json<Vec<Option<GetUsersWithOrdersOuterRowOrders>>>>,
}
```

`json_agg(o.*) FILTER (WHERE {alias}.{col} IS NOT NULL)` -- the idiom for suppressing that
`[null]`, optionally with `AND`-conjoined conditions -- is recognized regardless of which column of
the relation it names: the filter provably excludes the phantom row, so the array element is not
marked nullable when it is present. Without the filter, the element stays optional.

### JSON keys

The keys `json_agg` and `row_to_json` emit are the raw SQL column names, which need not match the
generated field names. Each backend spells the mapping out:

| Backend | Row field type for `json_nested<T>` | Key mapping |
|---|---|---|
| `rust-sqlx` | `sqlx::types::Json<T>` | `#[serde(rename = "...")]` where the field name differs |
| `rust-tokio-postgres` | `postgres_types::Json<T>` | same |
| `go-pgx` | `T` | `json:"..."` struct tag |
| `python-psycopg3` | `T` | a `_from_json` classmethod |
| `php-pdo`, `php-amphp` | `T` | a `fromJson` static factory |
| `typescript-pg`, `typescript-postgres`, PostgreSQL `typescript-kysely` | `T` | raw SQL keys in an exported interface |

PHP nested JSON maps PostgreSQL `numeric` fields to `float`. PHP's native JSON decoder produces a
floating-point value for a JSON number, so the generated property states that runtime type instead
of presenting the already-rounded value as an exact decimal string. Select the value as JSON text
when decimal precision must be preserved exactly.

The TypeScript PostgreSQL backends follow the decoded JSON value rather than their native wire
mapping: `numeric` is `number`, timestamps and bytea are `string`, and a composite uses a separate
`*Json` interface. Nested properties keep their raw PostgreSQL keys even when outer result fields use
`field_case = "camelCase"`. Zod row schemas use `z.custom<Nested>()`; this preserves the static type
but does not recursively validate the JSON object's fields. Kysely's `CamelCasePlugin` behavior
inside JSON objects is outside this contract. Select precision-sensitive numerics as JSON text.

A quoted mixed-case column keeps its key and renames the field:

```rust
    #[serde(rename = "createdAt")]
    pub created_at: chrono::DateTime<chrono::Utc>,
```

An enum reachable only through a nested struct is emitted with serde derives and per-variant renames,
because inside a JSON result the value is decoded by serde rather than off the wire by the driver:

```rust
#[derive(Debug, Clone, PartialEq, Eq, sqlx::Type, serde::Serialize, serde::Deserialize)]
#[sqlx(type_name = "user_status", rename_all = "snake_case")]
pub enum UserStatus {
    #[serde(rename = "active")]
    Active,
    #[serde(rename = "inactive")]
    Inactive,
    #[serde(rename = "banned")]
    Banned,
}
```

### Where it does not apply

Only the nine backends in the table above emit nested structs. Every other backend rewrites the column
to plain `json`, byte-identical to what it produced before nested inference existed -- including the
enums and composites reachable only through the discarded struct, which are not emitted.

Inference is also gated on the engine. PostgreSQL and CockroachDB infer nested structs; on every other
engine `json_agg` keeps its plain `json` mapping. That includes Redshift and DuckDB, which map onto
the PostgreSQL dialect but have no `json_agg`.

These are not covered:

- `json_object_agg` and `jsonb_object_agg` -- plain `json`. They build an object keyed by the
  runtime values of their first argument (`json_object_agg(o.id, o.status)` yields
  `{"1": "shipped"}`), so there is no fixed field set to synthesize a struct from.
- `json_agg`/`jsonb_agg` over a scalar expression, or over a bare `*` -- plain `json`.
- `to_json`/`to_jsonb` over a scalar expression -- plain `json`, nullable exactly when the argument
  is (both are strict: `to_json(NULL)` is SQL NULL, not the JSON document `null`).
- `json_build_object`, `json_build_array` and their `jsonb` spellings used *outside* `json_agg`/
  `jsonb_agg` -- plain, non-nullable `json`. They are not strict, so a NULL argument becomes a JSON
  `null` inside a non-NULL document. Wrapped in `json_agg`/`jsonb_agg`, `json_build_object` infers the
  inline field list described above instead.
- `json_strip_nulls`/`jsonb_strip_nulls` -- plain `json`, nullable exactly when the argument is.
  They are strict, unlike the `json_build_*` family they sit next to.
- `array_agg` and `string_agg` -- unaffected, still `array<T>` and `string`.
- A nested aggregate over a nested aggregate -- rejected with an error. Wrap one level per query.
- `@json` annotations, which produce `json_typed<T>` -- untouched.

Two queries in one output file that derive the same struct name emit one definition when their field
shapes match, and fail with an error naming both when they do not.

See [Neutral Types](/scythe/reference/neutral-types/) for the full container table.

## Nullability from CASE

CASE expressions are nullable if any branch can produce NULL:

```sql
-- @name GetUserTier
-- @returns :one
SELECT
    CASE
        WHEN total_spent > 1000 THEN 'gold'
        WHEN total_spent > 100 THEN 'silver'
        ELSE 'bronze'
    END AS tier
FROM users WHERE id = $1;
```

`tier` is non-nullable because all branches (including ELSE) produce non-null values.

```sql
SELECT
    CASE
        WHEN total_spent > 1000 THEN 'gold'
    END AS tier
FROM users WHERE id = $1;
```

`tier` is nullable because the implicit ELSE returns NULL.

### The `IS NOT NULL` guard exception

A branch that returns a nullable column is not counted as nullable if its condition is exactly
`WHEN <col> IS NOT NULL THEN <col>` -- guarding a column with its own null check proves that branch's
result cannot be NULL:

```sql
SELECT
    CASE WHEN bio IS NOT NULL THEN bio ELSE 'No bio' END AS bio_display
FROM users WHERE id = $1;
```

`bio_display` is non-nullable: the `bio` branch is exempted by the guard, and the `ELSE` branch is a
non-null literal. This exception only matches the exact `col IS NOT NULL THEN col` shape (same
expression on both sides); it does not generalize to other guard conditions.

## Nullability from Expressions

Binary operators fall into three groups:

- **Arithmetic (`+`, `-`, `*`, `/`, `%`) and string concatenation (`||`)** propagate nullability: if
  either operand is nullable, the result is nullable.

  ```sql
  SELECT a + b AS sum FROM t;
  ```

  If either `a` or `b` is nullable, `sum` is nullable.

- **Comparison (`=`, `<>`, `<`, `<=`, `>`, `>=`) and boolean (`AND`, `OR`)** always produce a
  non-nullable `bool`, regardless of operand nullability.

- **JSON operators (`->`, `->>`, `#>`, `#>>`)** are always nullable, regardless of operand nullability
  -- a missing key or path segment naturally produces SQL NULL.

### Scalar subqueries

A scalar subquery (a subquery used as a single expression value) is nullable if it can return zero
rows, because a zero-row result evaluates to SQL NULL regardless of the projected column's own
nullability. The one exception is an ungrouped aggregate query with no `HAVING` clause and a single
projected column (e.g. `(SELECT COUNT(*) FROM ...)`) -- that shape always returns exactly one row, so
its nullability is the aggregate's own nullability from the tables above, not forced to nullable.

## Constructs with no nameable type

Some SQL constructs have no type scythe can name for a result column or a query parameter -- a
set-returning function used in the select list (`SELECT jsonb_each(data) FROM documents`), or a
bare multi-field `ROW(...)` (`SELECT array_agg(ROW(o.id, o.total)) FROM orders o`). PostgreSQL's
anonymous `record` and a bare multi-field row genuinely have no fixed shape to synthesize a struct
or scalar type from.

These now fail at analyze time with the `UNRESOLVED_TYPE` error code, naming the column or
parameter, rather than reaching codegen and failing later as an internal error. For a set-returning
function in the select list, the message points at the `FROM`-clause form instead
(`FROM documents, jsonb_each(data) AS kv`), which resolves to real `key` and `value` columns. The
same diagnostic covers `json_each_text`, the `json_populate_record` family, `unnest` over a
non-array, and other expression shapes with no nameable result type -- for both result columns and
query parameters (e.g. a placeholder compared against a function whose result has no nameable type,
such as `COALESCE($1, ROW(id, data))`).

## Query parameters

Every placeholder in a query becomes exactly one parameter, typed and named from the position it
sits in. Parameters are bound in these positions, among others:

| Position | Type | Name |
|----------|------|------|
| `col = $1`, `col < $1`, `col IS [NOT] DISTINCT FROM $1` | the column's type (`IS [NOT] DISTINCT FROM` accepts NULL) | the column |
| `(a, b) < ($1, $2)`, `ROW(a, b) < ROW($1, $2)` and the other row comparisons | pairwise from `a` and `b` | `a`, `b` |
| `col ~ $1`, `!~`, `~*`, `!~*`, `RLIKE`, `SIMILAR TO` | text | the column |
| `json -> $1`, `json ->> $1` | none -- a key or an index is valid, so cast it (`$1::text`, `$1::int`) or declare it with `-- @type $1 = <type>` | `key` |
| `json #>> $1`, `#>` | text array | `path` |
| `INSERT INTO t (a, b) SELECT $1, $2` | the target columns, by position, up to the first `*`; an explicit cast on the projected placeholder wins, a cast on a reuse in `WHERE` does not | `a`, `b` |
| `count(*) FILTER (WHERE col = $1)` (also inside a comparison such as `HAVING ... > 0`), `WITHIN GROUP`, window `PARTITION BY` / `ORDER BY` | as in any `WHERE` | as in any `WHERE` |
| `make_interval(days => $1)` | the argument's declared type | the argument name |
| `ORDER BY CASE WHEN col = $1 ...` | as in any `WHERE` | as in any `WHERE` |
| `$1::boolean IS [NOT] TRUE / FALSE / UNKNOWN` | the cast type | `p1` |
| `$1::text = 'x'` | the cast type | `p1` |
| `lower($1::text) = email` | the cast type | the compared column |

A parameter is named after the column it is compared with, in every position that names one
(comparisons, `IN` lists, `= ANY(...)` / `<> ALL(...)`, `LIKE`, `CASE` operands). When there is no
such column (a literal, an operator expression) the name is `p<N>`; a real column called `unknown`
keeps that name. A type-preserving text function (`lower`, `upper`, `trim`, `btrim`, `ltrim`,
`rtrim`, `unaccent`, `lcase`, `ucase`) on the compared side names the parameter after its only column
argument, also through nested calls of them (`lower(email) = $1`, `$1 = lower(email)` and
`lower(trim(email)) = $1` are `email`). Any other function (`length(email) = $1`) is `p<N>`, and so is
a call with no column argument or several; an aggregate against a bound keeps its prefix
(`count(*) > $1` is `min_count`). Repeated names are suffixed `_1`, `_2` in positional order, and `-- @param $N name`
always wins over an inferred name.

A placeholder reused in several positions is one parameter, nullable if any of its uses accepts
NULL, whichever use comes first -- unless one of its uses writes it to a `NOT NULL` column
(`UPDATE users SET email = $1 WHERE name IS NOT DISTINCT FROM $1`), which keeps it non-nullable.
These uses accept NULL:

- `col IS [NOT] DISTINCT FROM $1`;
- `$1 IS NULL` and `$1 IS NOT NULL` (so a hand-written `($1::text IS NULL OR email = $1::text)` filter
  needs no annotation);
- a `SET col = $1`, `INSERT ... VALUES ($1)` or `ON CONFLICT ... DO UPDATE SET col = $1` whose target
  column is nullable, so the column can be set to NULL;
- `COALESCE($1, col)`.

A `NOT NULL` target holds for a placeholder nested in parentheses, casts,
operators and ordinary functions (`SET email = lower($1)`, `SET email = $1 || '@x'`), because a NULL
input makes the written value NULL. A construct that can turn a NULL into a value makes it nullable
instead: `COALESCE`, `IFNULL`, `NVL`, `NVL2`, `ISNULL`, `CONCAT`, `CONCAT_WS`, `FORMAT`, `GREATEST`,
`LEAST`, `IF`, `IIF`, `DECODE`, `ARRAY_APPEND`, `ARRAY_PREPEND`, `ARRAY_CAT`, the `JSON_BUILD_OBJECT`,
`JSON_BUILD_ARRAY`, `JSONB_BUILD_OBJECT` and `JSONB_BUILD_ARRAY` builders, `JSON_OBJECT`,
`JSON_ARRAY`, `CASE`, `AND` / `OR`, the second argument of `NULLIF`, and a subquery
(`SET email = COALESCE($1, email)`). A function is matched on the last part of its name
(`pg_catalog.coalesce` too). The list is explicit, not exhaustive: any other function is taken to
return NULL for a NULL argument, with PostgreSQL semantics in every dialect (a MySQL `CONCAT` that
returns NULL for a NULL argument is not modelled). A placeholder in the condition of a `CASE`
(`CASE WHEN $1::int > 0 THEN $2 ...`) is not the written value: it keeps its own name and type.

A placeholder written to a nullable column (`INSERT` values, `UPDATE ... SET` and
`ON CONFLICT DO UPDATE SET` alike) is nullable. It is bound at any nesting depth through `TRIM`,
`SUBSTRING`, `CEIL`, `FLOOR`, casts, operators and function calls (`SET email = trim(lower($1))`)
and takes its name and type from the target column.

`-- @nullable <param>` and `-- @optional <param>` cover the rest; see
[Annotations](/scythe/guide/annotations/).

A column that a subquery does not have resolves against the query around it, so the placeholders of
a correlated subquery (`EXISTS (SELECT 1 WHERE b.id = $1)`, in `WHERE` or a join `ON`) are typed by
the outer column; the same holds for a correlated scalar subquery in a projection. Enclosing queries
are searched innermost first and the subquery's own columns win. A qualifier that names one of the
subquery's own sources ends the search, and so does an unqualified name when a source has columns
scythe cannot type. A derived table sees the queries around it, and its `FROM` siblings only when it
is `LATERAL`. An error inside a subquery is reported as such.

A statement uses either `$N` or bare `?` placeholders, not both, and a spelling scythe cannot number
(`?1`, `:name`, `$name`) is rejected wherever it appears, including in clauses such as `GROUP BY`,
with `unsupported placeholder "<spelling>"`.

Outside PostgreSQL `?` is always a placeholder, so `LIKE ?||'%'` and `c = ?-1` are a placeholder
followed by an operator. PostgreSQL has no bare-`?` placeholder: `?|`, `?&`, `?-`, `?-|`, `?||` and
`@?` are operators there. DuckDB and Redshift follow the PostgreSQL rules, so write their
placeholders as `$N`. The code generators rewrite and count placeholders under the same dialect as
the analyzer.

If nothing in the query determines a parameter's type, analysis fails with `UNRESOLVED_TYPE` naming
the query and the parameter, and suggests an explicit cast such as `$1::text` or a
`-- @type $1 = <type>` annotation. `scythe check` and `scythe audit` report the failure as an
analysis error (`SC-PARSE02`), the same as any other query that cannot be analyzed.

A parameter compared only with a literal (`$1 > 0`, `COALESCE($1, 'x')`) is typed from the literal's
default type, which is a guess: the lint rule `SC-S08` (`param-without-explicit-cast`) flags it and
suggests the cast, spelled for the dialect and with the placeholder as the query writes it (`$1::integer`
on PostgreSQL, `CAST(? AS SIGNED)` on MySQL, `CAST(? AS INTEGER)` on SQLite). A signed number
(`$1 > -1`) counts as a literal, and `NULL` next to a literal in `COALESCE($1, NULL, 0)` does not
change that. A column comparison, a cast or a `-- @type` annotation elsewhere in the query pins the
parameter and silences the rule: such a binding also replaces the type a literal gave the parameter, in
whichever order they appear (`$1 > 0 AND id = $1` is the type of `id`, not `integer`).

The message names the placeholder as the query writes it (`$1`, `@p1`, `:1`), and a positional `?` with
its number (`? (#2)`), because every `?` is the same token. A decimal parameter is cast to the
dialect's maximum precision: `DECIMAL(65, 30)` on MySQL, `DECIMAL(38, 18)` on MSSQL and
`NUMBER(38, 18)` on Oracle and Snowflake. The scale is 30 on MySQL and 18 elsewhere, so a longer
fraction rounds, and on MSSQL, Oracle and Snowflake at most 20 integer digits fit. SQLite casts to
`REAL`, PostgreSQL to `numeric`.

## Untyped literals

An untyped quoted literal (`'1'`, `'2024-01-01'`, `'true'`) has no type of its own in PostgreSQL: it takes
the type of the operand it meets, and that type's input function reads it when the query is prepared. The
operand can be a compared value (`WHERE id = '1'`, `created_at > '2024-01-01'`), the column an `INSERT ...
VALUES` or an `UPDATE ... SET` (and `ON CONFLICT ... DO UPDATE SET`) stores it in, the tested value of an
`IN` list or a `BETWEEN`, or the typed argument of a `COALESCE`. A literal the input function rejects is
reported as `invalid input syntax for type bigint: "abc"`, or `value "40000" is out of range for type
smallint` when it is well formed but too large.

Scythe validates the types whose input syntax it can decide statically. Every other type (`money`, text,
dates and timestamps, JSON, arrays, ...) accepts any literal and leaves the check to the database. A domain
is validated as the type it is built on; a domain that is built, directly or through others, on itself has
no base type and accepts any literal.

A literal is validated only against a type that is certain: the declared type of a catalog column, or the
target of an explicit cast (`id::smallint = '40000'`). A bare reference to a declared column through a CTE
or derived table keeps its declared type. A computed value (`price_money * 2`, `max(price_money)`,
`COALESCE(price_money, 0)`, `n * INTERVAL '1 day'`, a CTE column computed from an expression) has only an
estimated type, so a literal compared with it is never rejected. The check applies to PostgreSQL itself:
DuckDB, Redshift and CockroachDB, which share its dialect, accept any literal.

| Type | A literal is valid when it is |
|------|-------------------------------|
| `smallint`, `integer`, `bigint` (and `serial` forms) | PostgreSQL 16+ integer syntax within the type's range: optional sign, then decimal digits, or `0x`, `0o` or `0b` followed by at least one digit of that base, with a single `_` allowed between two digits; surrounding whitespace is ignored. `'1_000'` and `'0x1F'` are valid, `'0x'`, `'0b2'`, `'1__0'`, `'_1'` and `'1.5'` are not |
| `real`, `double precision` | a decimal or exponent number, `NaN` or an infinity, and within the type's range (`'1e50'` is out of range for `real`) |
| `numeric` | a decimal or exponent number, an unsigned `NaN` (`'+nan'` and `'-nan'` are not valid), an infinity, or any integer PostgreSQL 16 reads; a single `_` may separate two digits of the integer part, the fraction or the exponent (`'1_000.000_5'`, `'1e1_0'`); the size is not checked |
| `boolean` | `true`, `false`, `yes`, `no`, `on`, `off`, `1`, `0` or an unambiguous prefix (`t`, `ye`, `of`), in any case |
| `uuid` | 32 hex digits, optionally in braces, with a hyphen allowed after any group of four digits |
| an enum | exactly one of its labels (`invalid input value for enum status: "banned"`) |

The integer syntax is PostgreSQL 16's: a server before 16 rejects the `0x`, `0o`, `0b` and `_` forms that
scythe accepts.

A cast (`'1'::text`, `CAST('1' AS text)`) or a text column is typed, and comparing it with a number is
still `operator does not exist`. MySQL, SQLite and the other engines convert the operands at run time and
never reject the literal.

## Implicit columns

Columns the engine provides without declaring them resolve with their types, but never appear in
`SELECT *`, and a declared column of the same name always wins:

| Engine | Columns | Type |
|--------|---------|------|
| SQLite | `rowid`, `_rowid_`, `oid` | `int64`, not null |
| PostgreSQL | `ctid` | `string` (`tid`) |
| PostgreSQL | `xmin`, `xmax`, `cmin`, `cmax`, `tableoid` | `int64` (`xid`, `cid`, `oid`) |

Most PostgreSQL drivers do not return `xid`, `cid`, `oid` or `tid` as an `int64` or a string, so code
generation for a column of one of those types fails with `UNRESOLVED_TYPE` unless the backend is known to
decode it: `python-asyncpg` decodes `oid`, `xid`, `xid8` and `cid`, `python-psycopg3` decodes `oid` and
`tid`. On every other backend cast the column in the query: `ctid::text`, `xmin::text::bigint`,
`tableoid::bigint`.
Analysis, `scythe check` and `scythe lint` accept the bare column.

Base tables and PostgreSQL materialized views provide them. Plain views, CTEs, derived tables, SQLite
`WITHOUT ROWID` tables, DuckDB, Redshift and CockroachDB do not. SQLite matches the implicit names
case-insensitively, even when quoted (`"ROWID"`); PostgreSQL folds only unquoted names.

A catalog built by inspecting a live database never declares a materialized view, so the system columns of
a materialized view are not available to queries checked against an inspected catalog; declare the view in
the schema DDL to have them.

Each source of a query is searched on its own, declared columns first, so an unqualified name that two
sources provide, declared or implicit, is ambiguous (`SELECT rowid FROM a JOIN b` is `AMBIGUOUS_COLUMN`);
qualify it (`a.rowid`).

Implicit columns are readable only. Using one as the target of an `INSERT` or `UPDATE` assignment is not
supported yet.

## Manual Overrides

When the analyzer cannot determine nullability correctly, use annotations:

```sql
-- @name GetUser
-- @returns :one
-- @nullable bio
-- @nonnull computed_status
SELECT id, bio, some_complex_expression() AS computed_status
FROM users WHERE id = $1;
```

See [Annotations](/scythe/guide/annotations/) for details on `@nullable` and `@nonnull`.
