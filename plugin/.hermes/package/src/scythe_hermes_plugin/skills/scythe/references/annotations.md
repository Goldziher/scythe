<!--
AI-RULEZ :: GENERATED FILE — DO NOT EDIT
Content-Hash: blake3:b55b7d858f4478881f530e89ad718ed51388abbe3a32ea843513371d8c43060e
Source-Hash: blake3:8a54f270a97c74bc7c830a76b9bb5c11d58903c824fcb387931b4a01201a8267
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
needs no `@optional`); `$N IS NOT NULL` guards nothing, so the predicates beside it are still wrapped.
Every occurrence of the parameter must be covered: one that is not in a supported placement (`BETWEEN`,
`IN (...)`, an expression, a predicate followed by `AT TIME ZONE`, `COLLATE`, `IS`, `BETWEEN` or `IN`, or a
`?`, `:N` or `@pN` placeholder) is an `INVALID_ANNOTATION` error instead of a nullable type over unchanged
SQL. Write placeholders as `$1`, `$2`, ... for `@optional`.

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

## @fragment and @include

A fragment is a named piece of SQL that several queries share, such as a tenant filter or a soft-delete
predicate. `-- @include` pastes it into a query before the query is analyzed, so the generated code sees
ordinary SQL.

```sql
-- @fragment tenant_scope(@tenant)
tenant_id = @tenant AND deleted_at IS NULL
-- @end

-- @name ListOrders
-- @returns :many
SELECT id, total FROM orders
WHERE status = $1 AND
-- @include tenant_scope
;
```

`ListOrders` is analyzed as `... WHERE status = $1 AND tenant_id = $2 AND deleted_at IS NULL`, and the
generated function takes `status` and `tenant`.

- A fragment is `-- @fragment name(@a, @b)` up to `-- @end`. The body holds SQL, plain comments and
  `-- @include` lines. The parameter list is optional for a fragment without parameters. Any other
  `-- @word` line (`@name`, `@returns`, `@param`, `@variants`, a custom annotation, ...) is an error
  naming the fragment and the line: after expansion it would be an annotation of every query that
  includes the fragment. Write a note as a plain `-- comment`.
- `-- @include name` goes on its own line, inside the query. A `-- @fragment`, `-- @end` or
  `-- @include` line inside a block comment or a multi-line string literal is text, not an annotation.
- Fragments are visible to every query file of the `[[sql]]` block when they sit in a query file, and
  to all blocks that list the file under `fragments = [...]`.
- A fragment may include other fragments. Cycles, unknown names and duplicate names are errors, and an
  error names the file and line of the include (or of the fragment definition).
- Named parameters (`@tenant`) are renumbered to the next free `$N` after the query's own placeholders
  and its `-- @param $N name` lines. The same name always maps to the same `$N`, and a name matching a
  `@param $N name` takes that number, so a query and its fragments can share a parameter.
- A body must not use `$N` placeholders. A declared parameter that the body does not use is an error.
- Parameters are supported for every engine that takes `$N` placeholders: `postgresql` (`postgres`,
  `pg`), `cockroachdb` (`crdb`), `redshift` and `duckdb`. On other engines a fragment with parameters is rejected at the include; a
  fragment without parameters works on every engine.
- A file listed under both `queries` and `fragments` is read once. A file listed only under `fragments`
  may hold nothing but definitions: a query block in it is an error naming the file and line.
- `scythe check` and `scythe lint` report an unknown fragment or a bad `-- @include` as an `SC-PARSE01`
  finding, naming the file and line once, and keep checking the remaining queries. An error in a
  fragment definition (a duplicate name, a cycle, an unclosed fragment, an unused parameter) stops
  `generate`, `lint` and `audit` with the file and line of the definition. `scythe check` reports it as
  an `SC-PARSE01` finding too, skips the queries of that `[[sql]]` block (none can be expanded) and
  carries on with the other blocks and the report, so `--output` still gets its file. The skipped block
  prints `skipped: fragment definition error.` instead of "All queries valid.", whatever severity
  `SC-PARSE01` has, and is not verified with `--database-url`.
- `scythe audit` expands fragments before running the security rules, so each query is examined as it
  runs, and audits every combination of a `-- @variants` query. Findings carry the lines of the
  file as written. An unknown fragment or a bad `-- @include` stops the audit with the file and line.
- `scythe lint queries.sql fragments.sql` shares the fragments of every file given, like
  `scythe audit`; a file named alone sees only its own fragments. When two of the files define the
  same fragment name, each file with queries sees its own fragments and those of the files without
  queries; a name defined in two files that one query would see is an `SC-PARSE01` finding on that file.
- `scythe fmt` formats a query file as plain SQL, including the fragment definitions in it, and does not
  read the files under `fragments`.
- Style linting with sqruff reads the query file as written, so a file with `-- @include` lines can
  report style findings on the unexpanded text.

## @variants

`-- @variants` selects an identifier, such as an `ORDER BY` column, a sort direction, a lock mode or a
table name, from a fixed list when the query runs. The caller never supplies SQL text.

```sql
-- @name ListUsers
-- @returns :many
-- @variants order = id | email | created_at
-- @variants dir = ASC | DESC
SELECT id, email FROM users ORDER BY {{order}} {{dir}} LIMIT $1;
```

- `-- @variants name = option | option ...` declares at least two unique options. An option is plain SQL
  words (`created_at`, `public.users`, `FOR UPDATE`): letters, digits and underscores joined by `.` or a
  single space. Quotes, placeholders and other punctuation are rejected.
- `{{name}}` marks where the option goes. Every marker needs a declaration and every declaration needs a
  marker. Markers inside string literals, quoted identifiers and comments are left alone, in analysis,
  in `check --database-url` and in generated code alike.
- Every combination is analyzed. All combinations must return the same columns and take the same
  parameters (types, nullability and positions), otherwise the query fails and names the
  combination that differs. Parameter names may differ, as with `{{col}} = $1`; the first
  combination's names are used.
- At most 32 combinations (the product of the option counts). `@variants` cannot be combined with
  `:batch`, `:grouped` or `@optional`.
- The query rules of `scythe lint`, `scythe check` and `scythe generate --strict` run on every
  combination. A finding that every combination produces is reported once; one that only some produce
  is reported per combination with `(variant: order = email)` appended, so a rule that fires on a single
  option is neither lost nor blamed on the whole query. `scythe audit` examines every combination too,
  with the same reporting.
- A variant becomes a function argument, so its name must differ, after case conversion, from the
  other variants, from the query's parameters and from the connection argument of the backend
  (`client`, `pool`, `db` or `conn`). Two queries in one output file must not produce the same
  `QUERY_VARIANT` function name.
- An error in a variant declaration or in one combination names the file and the first line of the query.

The generated function takes one union-typed argument per variant and picks the SQL with a module-level
function that returns the fixed text of the matching option and throws on any other value, so no caller
input is concatenated:

```ts
function LIST_USERS_ORDER(key: "id" | "email" | "created_at"): string {
  switch (key) {
    case "id":
      return "id";
    case "email":
      return "email";
    case "created_at":
      return "created_at";
    default:
      throw new Error("scythe: invalid order value");
  }
}
// LIST_USERS_DIR is generated the same way

export async function listUsers(
  client: Queryable,
  order: "id" | "email" | "created_at",
  dir: "ASC" | "DESC",
  limit: number,
) { /* SELECT ... ORDER BY ${LIST_USERS_ORDER(order)} ${LIST_USERS_DIR(dir)} LIMIT $1 */ }
```

The JavaScript output has the same functions without the types. A value outside the declared options,
which only an untyped caller can pass, throws `Error("scythe: invalid <variant> value")` before the
query runs.

### Backends

Variants are generated by the backends that build the SQL as a template literal:
`typescript-pg` (also used for Redshift), `typescript-mysql2`, `typescript-better-sqlite3`,
`typescript-node-sqlite`, `typescript-wasm-sqlite`, `typescript-duckdb` and `typescript-snowflake`, and
their `javascript-*` forms. Every other backend rejects a query with `@variants` and names the backend in
the error, for example `typescript-postgres` (its tagged template binds `${}` as a parameter),
`typescript-kysely`, `typescript-mssql`, `typescript-oracledb` and all non-TypeScript backends. Write one
query per variant for those.

With `scythe check --database-url`, every combination is prepared against the database.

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
