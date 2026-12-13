<!--
AI-RULEZ :: GENERATED FILE — DO NOT EDIT
Content-Hash: blake3:960edcf30fb33d14aae89e362f6439bfa9c713e2c0288578fc1265c3f68da5bf
Source-Hash: blake3:4932dd694e8754b3b64134af8cae1f8d90958012bfc7718cf7e5961cc5701a52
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

Supported operators: `=`, `<>`, `!=`, `>`, `<`, `>=`, `<=`, `LIKE`, `ILIKE`

Parameter names are validated against the query -- typos cause errors.

## @param

Documents a query parameter. The docs-only form `-- @param <name>: <description>` does not affect code generation; `-- @param $N <name>` renames the generated parameter `$N`.

```sql
-- @param id: the user's unique identifier
-- @param status: filter by account status
-- @param $1 user_id
```

## @nullable

Forces columns to be nullable in generated code.

```sql
-- @nullable bio, avatar_url
```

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

## @type

`-- @type <column> = <neutral_type>` overrides the type of an output column. The value must be a neutral
type: a scalar (`string`, `int64`, `float64`, `json`, ...), `array<scalar>`, `enum::<name>`,
`composite::<name>`, or `json_typed<<type>>`. An unknown column or an invalid neutral type is an error.

`-- @type $N = <neutral_type>` declares the type of parameter `$N` instead. It is the escape hatch for
a placeholder whose type inference cannot choose, such as the key of a `json ->` accessor, where a cast (`$1::text`) is the alternative. It replaces any inferred type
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
