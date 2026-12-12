<!--
AI-RULEZ :: GENERATED FILE — DO NOT EDIT
Content-Hash: blake3:0ae50060df19197672344bb97e49d7c8cab942f3cfaca2ca9844f6f08bb3b8c3
Source-Hash: blake3:ca60621e3c621c8165d274a1f41fd20750172273d383a16c163fe9c0e9a6f382
Schema-Version: v1
-->

# Annotations Reference

All annotations use `-- @` prefix in SQL comments. Keywords are case-insensitive.

## @name (required)

Names the query. Used as the generated function and struct name.

```sql
-- @name GetUserById
```

Generates: `get_user_by_id()` function and `GetUserByIdRow` struct (naming depends on backend).

## @returns (required)

Specifies the query return type. Use the canonical colon-prefixed spelling shown below.

| Value | Description | Use Case |
|-------|-------------|----------|
| `:one` | Requires exactly one row | SELECT ... WHERE id = $1 |
| `:opt` | Returns an optional row | Zero-or-one SELECT |
| `:many` | Returns multiple rows | SELECT ... WHERE status = $1 |
| `:exec` | Returns nothing | INSERT, UPDATE, DELETE |
| `:exec_result` | Driver result or affected count, depending on backend | DML driver result |
| `:exec_rows` | Returns affected row count | UPDATE/DELETE when count matters |
| `:batch` | Batch execution | Bulk inserts |
| `:grouped` | Grouped results | JOIN with parent-child nesting |

## @group_by

Required with `@returns :grouped`. Specifies which table's columns form the parent struct.

```sql
-- @name GetUsersWithOrders
-- @returns :grouped
-- @group_by users.id
SELECT u.id, u.name, o.id AS order_id, o.total
FROM users u JOIN orders o ON o.user_id = u.id;
```

## @optional

Makes a query parameter optional. Scythe rewrites SQL so NULL skips the filter.

```sql
-- @name SearchUsers
-- @returns :many
-- @optional status
-- @optional name
SELECT id, name FROM users WHERE status = $1 AND name ILIKE $2;
```

Rewritten: `WHERE ($1 IS NULL OR status = $1) AND ($2 IS NULL OR name ILIKE $2)`

Supported placements: `col <op> $N` or `$N <op> col` with `=`, `<>`, `!=`, `>`, `<`, `>=`, `<=`,
`[NOT] LIKE`, `[NOT] ILIKE`; `col = ANY($N::int[])` (also `ALL`, `SOME`); a row value
`(a, b) < ($N, $M)`; and `LIMIT $N` / `OFFSET $N` on PostgreSQL and CockroachDB, where NULL means no
limit and the SQL is left as written. A cast written on the placeholder (`$N::timestamptz`) stays
inside the predicate. The right side may be a `||` concatenation containing the placeholder
(`name ILIKE '%' || $1 || '%'`), and an operand may be quoted (`"a"`, `` `a` ``, `[a]`). A predicate already
inside a hand-written `$N IS NULL OR ...` arm is left as written (`($1::text IS NULL OR email = $1::text)`
needs no `@optional`); `$N IS NOT NULL` guards nothing and is rejected.
Every occurrence of the parameter must be covered: one that is not in a supported placement (`BETWEEN`,
`IN (...)`, an expression, a predicate followed by `AT TIME ZONE`, `COLLATE`, `IS`, `BETWEEN` or `IN`, or a
`?`, `:N` or `@pN` placeholder) is an `INVALID_ANNOTATION` error instead of a nullable type over unchanged
SQL. Write placeholders as `$1`, `$2`, ... for `@optional`.

Allowed positions: the parameter must sit where skipping its predicate can only add rows. Accepted: a
condition of the `HAVING` of the top-level `SELECT`, of its `WHERE` or an `INNER JOIN`'s `ON` when it
has no `HAVING`, or of the `WHERE` of an `UPDATE`, `DELETE` or `INSERT ... SELECT`, combined with
`AND`, `OR` and parentheses (the `ON` not before a later `RIGHT` or `FULL` join); and the `WHERE` of a
plain subquery (no grouping, `HAVING`, `DISTINCT ON`, `OFFSET`, no function call in its select list
unless it is an `EXISTS` subquery, and no `LIMIT` unless an `EXISTS` subquery has a positive integer
one) reached through `EXISTS`, `IN` or `= ANY` only. `GROUP BY` without `HAVING` is accepted (a NULL
argument aggregates every row). A scalar
function around the placeholder (`lower(tag) = lower($1)`) is accepted. Rejected with
`INVALID_ANNOTATION`: `$1 IS NOT NULL` (not a guard), under a
`NOT`, inside `NOT EXISTS`, `NOT IN` or `<op> ALL`, a scalar subquery, a derived table, a CTE body, a
`UNION`/`INTERSECT`/`EXCEPT` operand, an outer join's `ON`, a `CASE`, a predicate inside a function
argument, a select list, `ORDER BY`, `GROUP BY`, `SET`, `VALUES`, `RETURNING`, or the `WHERE` or `ON`
of a `SELECT` that has a `HAVING`. Write the `$1 IS NULL OR ...` guard by hand to skip a filter in a
rejected placement. In an `UPDATE`, `DELETE` or `INSERT ... SELECT`, a NULL argument skips the filter,
so keep a required condition beside it or every row changes. `coalesce($1, ...)`, `nullif` and `ifnull`
around the parameter skip the filter for NULL instead of applying a default.

Parameter names are validated against the query -- typos cause errors.

## @param

Documents a query parameter (does not affect code generation).

```sql
-- @param id: the user's unique identifier
-- @param status: filter by account status
```

## @nullable

Forces columns or parameters to be nullable in generated code.

```sql
-- @nullable bio, avatar_url
```

A bare name is an output column when the query has one of that name and a parameter otherwise; `$N`
always names the parameter; a name that matches neither is an `INVALID_ANNOTATION` error. A nullable
parameter changes only the generated type, not the SQL (unlike `@optional`). A parameter is nullable
on its own when it is the whole value of `SET col = $N` / `INSERT ... VALUES ($N)` for a nullable
column, is tested with `$N IS [NOT] NULL`, or is compared with `IS [NOT] DISTINCT FROM`.

## @nonnull

Forces columns to be non-nullable in generated code.

```sql
-- @nonnull status
```

## @json

Maps a column to a typed JSON struct.

```sql
-- @json data = EventData
```

Generates `Json<EventData>` (Rust), typed wrapper in other languages.

`-- @json <parameter> = <TypeName>` and `-- @json $N = <TypeName>` type a `json`/`jsonb` parameter the
same way (`-- @json $2 = EventPayload`). A bare name is an output column when the query has one of that
name and a parameter otherwise. An unknown `$N`, a parameter that is not json, and a type name that
does not start with an uppercase letter are `INVALID_ANNOTATION` errors.

## @nullable_elements

`-- @nullable_elements <parameter or $N>[, ...]` allows NULL elements in an array parameter:
`array<int32>` becomes `array<nullable<int32>>` (`Array<number | null>` in TypeScript,
`Vec<Option<i32>>` in Rust, `list[int | None]` in Python). The array itself stays non-null. A
parameter that is not an array is an `INVALID_ANNOTATION` error.

```sql
-- @name ByPins
-- @returns :many
-- @param $1 pins
-- @nullable_elements pins
SELECT id FROM users WHERE pin = ANY($1::int[]);
```

## @type

`-- @type <column> = <neutral_type>` overrides the type of an output column. The value must be a neutral
type: a scalar (`string`, `int64`, `float64`, `json`, ...), `array<scalar>`, `enum::<name>`,
`composite::<name>`, or `json_typed<<type>>`. An unknown column or an invalid neutral type is an error.

`-- @type $N = <neutral_type>` declares the type of parameter `$N` instead. It is the escape hatch for
a placeholder no cast can type, such as the key of a `json ->` accessor. It replaces any inferred type
and combines with `-- @param $N name`. A `$N` the query does not use, a second `@type $N` for the same
placeholder, and one that disagrees with an explicit cast on that placeholder are errors. A column
literally named `$1` cannot take a `@type` override.

```sql
-- @name FindByAttribute
-- @returns :many
-- @param $1 attribute
-- @type $1 = string
SELECT id FROM users WHERE attrs -> $1 IS NOT NULL;
```

## @deprecated

Marks a query as deprecated with an optional message.

```sql
-- @deprecated Use GetUserV2 instead
```

## Complete Example

```sql
-- @name GetOrderDetails
-- @returns :one
-- @param $1 order_id: the order to look up
-- @nullable discount_code
-- @nonnull total
-- @json metadata = OrderMetadata
-- @deprecated Use GetOrderDetailsV2 for new code
SELECT
    o.id, o.total, o.discount_code, o.metadata,
    u.name AS customer_name
FROM orders o
JOIN users u ON o.user_id = u.id
WHERE o.id = $1;
```
