---
title: Annotations
description: All scythe SQL comment annotations -- @name, @returns, @optional, @nullable, @json, @type, and more.
---

Scythe uses SQL comment annotations to control code generation. All annotations start with `-- @`.

## @name (required)

Names the query. Used as the generated function and struct name.

```sql
-- @name GetUserById
-- @returns :one
SELECT id, name FROM users WHERE id = $1;
```

Generates: `get_user_by_id()` function and `GetUserByIdRow` struct.

## @returns (required)

Specifies the query return type. Must include a colon prefix.

| Value | Description | Use Case |
|-------|-------------|----------|
| `:one` | Returns exactly one row (errors if missing) | SELECT ... WHERE id = $1 |
| `:opt` | Returns zero or one row (nullable/optional) | SELECT ... WHERE email = $1 |
| `:many` | Returns multiple rows | SELECT ... WHERE status = $1 |
| `:exec` | Returns nothing | INSERT, UPDATE, DELETE without RETURNING |
| `:exec_result` | Returns affected row count | UPDATE/DELETE when you need the count |
| `:exec_rows` | Returns affected rows | Similar to exec_result |
| `:batch` | Batch execution | Bulk inserts |
| `:grouped` | Returns rows grouped by a key | JOIN queries with parent-child nesting |

```sql
-- @name ListActiveUsers
-- @returns :many
SELECT id, name, email FROM users WHERE status = 'active';

-- @name DeleteUser
-- @returns :exec
DELETE FROM users WHERE id = $1;
```

## @group_by

Specifies which table's columns become the parent struct when using `@returns :grouped`. All other selected columns become children collected into a nested list.

Format: `-- @group_by table.column`

This annotation is required when `@returns :grouped` is used and produces an error if omitted.

```sql
-- @name GetUsersWithOrders
-- @returns :grouped
-- @group_by users.id
SELECT
    u.id,
    u.name,
    u.email,
    o.id AS order_id,
    o.total,
    o.created_at AS order_date
FROM users u
JOIN orders o ON o.user_id = u.id
WHERE u.status = 'active';
```

This generates a parent struct containing the `users` columns (`id`, `name`, `email`) with a nested collection of child structs containing the `orders` columns (`order_id`, `total`, `order_date`). The exact shape depends on the backend language -- for example, Rust generates a `Vec<ChildRow>` field, Python generates a `list[ChildRow]` field, and so on.

## @optional

Marks a query parameter as optional. Scythe rewrites the SQL at generation time so that passing NULL for the parameter skips the filter condition entirely.

```sql
-- @name ListUsers
-- @returns :many
-- @optional status
SELECT id, name, email FROM users WHERE status = $1;
```

Scythe rewrites `WHERE status = $1` into `WHERE ($1 IS NULL OR status = $1)`. At runtime, passing NULL returns all rows; passing a value filters normally.

### Supported operators

`@optional` works with the following comparison operators:

| Operator | Rewritten form |
|----------|----------------|
| `=` | `($1 IS NULL OR col = $1)` |
| `<>` | `($1 IS NULL OR col <> $1)` |
| `!=` | `($1 IS NULL OR col != $1)` |
| `>` | `($1 IS NULL OR col > $1)` |
| `<` | `($1 IS NULL OR col < $1)` |
| `>=` | `($1 IS NULL OR col >= $1)` |
| `<=` | `($1 IS NULL OR col <= $1)` |
| `LIKE` | `($1 IS NULL OR col LIKE $1)` |
| `ILIKE` | `($1 IS NULL OR col ILIKE $1)` |

### Multiple optional parameters

```sql
-- @name SearchUsers
-- @returns :many
-- @optional status
-- @optional name_pattern
SELECT id, name, email FROM users
WHERE status = $1 AND name ILIKE $2;
```

### Parameter name validation

Parameter names in `@optional` are validated against the query. If the name does not match any parameter, scythe produces an error -- catching typos at generation time rather than at runtime.

## @param

Documents a query parameter. Does not affect code generation, but adds documentation to generated code.

```sql
-- @name GetUser
-- @returns :one
-- @param id: the user's unique identifier
-- @param status: filter by account status
SELECT id, name FROM users WHERE id = $1 AND status = $2;
```

Format: `-- @param <name>: <description>` or `-- @param <name>` (without description).

### Positional form

A second, distinct `@param` form binds a 1-based position to a name and, unlike the docs-only form
above, changes generated code: it renames the generated parameter from the `pN` fallback the analyzer
would otherwise infer.

```sql
-- @name GetUser
-- @returns :one
-- @param $1 user_id: the user's unique identifier
SELECT id, name FROM users WHERE id = $1;
```

Format: `-- @param $N name[: description]`. The `$N` token must come first; anything else after
`@param` is parsed as the docs-only form.

## @nullable

Forces specific columns to be nullable in generated code, overriding the inferred nullability.

```sql
-- @name GetUserProfile
-- @returns :one
-- @nullable bio, avatar_url
SELECT id, name, bio, avatar_url FROM users WHERE id = $1;
```

Accepts a comma-separated list of column names.

## @nonnull

Forces specific columns to be non-nullable in generated code, overriding the inferred nullability.

```sql
-- @name GetUserWithDefaults
-- @returns :one
-- @nonnull status
SELECT id, name, COALESCE(status, 'active') AS status FROM users WHERE id = $1;
```

Useful when you know a column cannot be null due to application logic that the analyzer cannot infer.

## @json

Maps a column to a typed JSON struct instead of a generic JSON value.

```sql
-- @name GetEvent
-- @returns :one
-- @json data = EventData
SELECT id, data FROM events WHERE id = $1;
```

Format: `-- @json <column> = <TypeName>`. The generated code will use `Json<EventData>` (Rust) or equivalent typed wrapper instead of a raw JSON value.

## @type

Overrides an output column's inferred neutral type. This is the escape hatch for an expression scythe
cannot type on its own -- a call to a function it does not know, a set-returning record such as
`jsonb_each` in a select list, or a cast whose result scythe widens too far.

```sql
-- @name SearchNotes
-- @returns :many
-- @type rank = float64
SELECT ts_rank(to_tsvector('english', body), plainto_tsquery('english', $1)) AS rank
FROM notes;
```

Format: `-- @type <column> = <neutral_type>`. The override is applied to the query's output column
before unresolved-column rejection, so it can rescue a column that would otherwise fail analysis. The
value must be a neutral type: a scalar (`string`, `int64`, `float64`, `json`, ...), `array<scalar>`,
`enum::<name>`, `composite::<name>`, or `json_typed<<type>>`. An unknown column or an invalid neutral
type is an error. Use `@json` when you want a typed object from a JSON column.

`-- @type $N = <neutral_type>` declares the type of parameter `$N` instead. It is the escape hatch for
a placeholder whose type inference cannot choose, such as the key of a `json ->` accessor, where a cast
(`$1::text`) is the alternative. A bare `SELECT $1 AS value` is typed by the declaration too:

```sql
-- @name FindByAttribute
-- @returns :many
-- @param $1 attribute
-- @type $1 = string
SELECT id FROM users WHERE attrs -> $1 IS NOT NULL;
```

It replaces any inferred type for that parameter and combines with `-- @param $N name`. A `$N` the
query does not use, a second `@type $N` for the same placeholder, and one that disagrees with an
explicit cast on that placeholder (`$1::int` with `@type $1 = string`) are errors. A column literally
named `$1` cannot take a `@type` override, because `@type $N` always targets the numbered parameter.

## @row

Names the row type a query returns, so several queries can share one declaration.

```sql
-- @name GetUser
-- @returns :one
-- @row UserRow
SELECT id, email FROM users WHERE id = $1;

-- @name CreateUser
-- @returns :one
-- @row UserRow
INSERT INTO users (id, email) VALUES ($1, $2) RETURNING id, email;
```

The TypeScript backends emit `UserRow` once and use it as the return type of both functions. The
name is used verbatim and must be an identifier that TypeScript can declare a type under: a reserved
word such as `class`, a contextual keyword such as `async` or `type`, a predefined type such as
`string` or a global type the generated signatures use (`Promise`, `Array`, `Record`, `Date`, `Buffer`,
`Map`, `Pick`, `Uint8Array`) is rejected, and so is a name the generated
module already imports or declares (`PoolClient` with `typescript-pg`, `Database` with
`typescript-better-sqlite3`, `z` with `row_type = "zod"`). A name that matches a composite type the
generated code declares (`@row Address` next to a composite `address`) or a query function is
rejected too, with an error naming both declarations. `@row` needs `@returns :one`, `:opt` or `:many`
(it is rejected on `:exec`, `:grouped` and the other commands) and may appear once per query. Two
queries that declare the same name with different columns fail generation with an error naming
both queries. Backends other than the TypeScript ones ignore `@row` and keep the per-query
`<QueryName>Row` type.

## @deprecated

Marks a query as deprecated. The generated code will include deprecation annotations in languages that support them.

```sql
-- @name GetUserV1
-- @returns :one
-- @deprecated Use GetUserV2 instead
SELECT id, name FROM users WHERE id = $1;
```

In Rust, this generates `#[deprecated(note = "Use GetUserV2 instead")]` on the function.

## Complete Example

```sql
-- @name GetOrderDetails
-- @returns :one
-- @param order_id: the order to look up
-- @optional status
-- @nullable discount_code
-- @nonnull total
-- @json metadata = OrderMetadata
-- @deprecated Use GetOrderDetailsV2 for new code
SELECT
    o.id,
    o.total,
    o.discount_code,
    o.metadata,
    u.name AS customer_name
FROM orders o
JOIN users u ON o.user_id = u.id
WHERE o.id = $1;
```

## Unrecognized Annotations

An annotation scythe does not recognize (`-- @foo bar`) is not a parse error. It is captured
verbatim as a custom annotation and exposed to crate consumers who want to layer their own
annotation vocabulary on top of scythe. This means a typo in a known annotation name (`@nullible`
instead of `@nullable`) is silently accepted rather than rejected -- double-check spelling manually.

## Case Insensitivity

Annotation keywords are case-insensitive. These are equivalent:

```sql
-- @name GetUser
-- @Name GetUser
-- @NAME GetUser
```

The annotation value (e.g., the query name) preserves its original casing.
