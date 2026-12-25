---
title: Annotations
description: All scythe SQL comment annotations -- @name, @returns, @optional, @nullable, @nullable_elements, @json, @type, and more.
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

### Engines

`@optional` works on engines whose queries use numbered `$N` placeholders: PostgreSQL, CockroachDB,
DuckDB, Redshift, SQLite, SQL Server and Oracle. SQL Server `@pN` and Oracle `:N` placeholders are
converted to `$N` when the query is parsed, before the check and the rewrite, so a query written
`WHERE email = @p1` or `WHERE email = :1` is rewritten like one written `WHERE email = $1`. MySQL and
MariaDB do not have numbered placeholders (the engine reads `$1` as an identifier), so `@optional` on
them is an `INVALID_ANNOTATION` error whichever placeholder style the query uses: `@optional is not
supported on mysql: its rewrite needs numbered $N placeholders, which this engine does not have`.

### Supported placements

`@optional` rewrites a predicate only in the shapes below. Every occurrence of the parameter in one of
them is wrapped; a cast written on the placeholder stays inside the predicate and is reused by the
`IS NULL` test.

On PostgreSQL-family engines except DuckDB the `IS NULL` test is given a cast to the parameter's type
where the query wrote none (`($1::text IS NULL OR status = $1)`), since the server cannot infer it
from that test. The tables here leave these casts out.

| Placement | Rewritten form |
|-----------|----------------|
| `col = $1`, `<>`, `!=`, `>`, `<`, `>=`, `<=`, `LIKE`, `ILIKE`, `NOT LIKE`, `NOT ILIKE` (either operand order) | `($1 IS NULL OR col = $1)` |
| `doc -> 'a' ->> 'b' = $1`, `doc #>> '{a,b}' = $1`, `lower(name) = $1` (any column, call, cast, parenthesised expression or JSON access chain on the other side) | `($1 IS NULL OR doc -> 'a' ->> 'b' = $1)` |
| `col = $1::timestamptz` | `($1::timestamptz IS NULL OR col = $1::timestamptz)` |
| `col = ANY($1::int[])`, `ALL`, `SOME` | `($1::int[] IS NULL OR col = ANY($1::int[]))` |
| `name ILIKE '%' \|\| $1 \|\| '%'` (a `\|\|` concatenation containing the placeholder on the right) | `($1 IS NULL OR name ILIKE '%' \|\| $1 \|\| '%')` |
| `(a, b) < ($1, $2)` | `($1 IS NULL OR (a, b) < ($1, $2))`, once per optional placeholder in the tuple |
| a predicate inside a hand-written `$1 IS NULL OR ...` arm | left as written |
| `LIMIT $1`, `OFFSET $1` on PostgreSQL, CockroachDB and DuckDB | left as written: `LIMIT NULL` means no limit and `OFFSET NULL` means no offset |

Operands can be qualified, function calls or cast (`lower(email) = $1`, `created_at :: date = $1`), and
quoted as `"a"`, `` `a` `` (MySQL) or `[a]` (SQL Server). String literals, dollar-quoted bodies and
comments are never read as predicates. A backslash inside a MySQL string literal, and inside a
PostgreSQL `E'...'` string, escapes the next character, so `'it\'s'` is one literal. A typed or prefixed
literal on the other side (`DATE '2024-01-01'`, `TIMESTAMP WITH TIME ZONE '...'`, `INTERVAL '1 day'`,
`E'..'`, `N'..'`, `X'..'`, `B'..'`, `U&'..'`) is one operand and is wrapped whole. A predicate that a
string literal directly follows is not rewritten, so the occurrence is reported as unguarded rather than
emitted as broken SQL.

A predicate is rewritten only where skipping it can only add rows to the result. The check is made on
the parsed statement, as an allowlist. `@optional` is accepted in:

- a condition of the `HAVING` of the top-level `SELECT`, of its `WHERE` when it has no `HAVING` (an
  `INSERT ... SELECT` source counts), or of the `WHERE` of an `UPDATE` or `DELETE`, combined with
  `AND` and parentheses, and under an even number of `NOT`s;
- the `ON` of an `INNER JOIN` (or plain `JOIN`) of the top-level `SELECT` when it has no `HAVING`,
  unless a later join of the same `FROM` item is a `RIGHT` or `FULL` join (it would keep the rows the
  `ON` drops);
- the `WHERE` of a subquery reached from there only through `EXISTS (...)`, `x IN (...)` or
  `x <op> ANY|SOME (...)`, and recursively inside such a subquery. A subquery of this kind must be a
  plain `SELECT`: no `GROUP BY` or `HAVING`, no `DISTINCT ON`, `OFFSET` or `FETCH`, and the
  parameter may not sit in one of its join conditions. An `IN` or `ANY` subquery may not call a
  function in its select list (it may be an aggregate or window function, so any call is refused);
  an `EXISTS` subquery may, since only whether a row exists matters. It may have no `LIMIT`, except an
  `EXISTS` subquery, which may end in `LIMIT n` for a positive integer literal `n`;
- a `LIMIT` or `OFFSET` operand on an engine where `NULL` means "no limit" (see the table above).

Every other placement is an `INVALID_ANNOTATION` error naming it, because a NULL argument would
silently invert a filter or change a value there: inside an `OR` arm that has no hand-written
`$N IS NULL` guard (the rewritten arm is true for NULL, so the whole `OR` matches every row), under a `NOT`, inside `NOT EXISTS`, `NOT IN` or
`<op> ALL (SELECT ...)`, inside a scalar subquery (`x = (SELECT ... WHERE y = $1)`), a derived table
(`FROM (SELECT ...) s`, `LATERAL`), a CTE body, a set-operation operand (`UNION`, `INTERSECT`,
`EXCEPT`), an outer join's `ON` (`LEFT JOIN ... ON t.k = $1 WHERE t.x IS NULL` is an anti-join), a
`CASE`, a predicate inside a function argument (`coalesce(tag = $1, false)`), an `IS [NOT] TRUE` test,
a select list, `ORDER BY`, `GROUP BY`, a `SET` assignment, `VALUES` or `RETURNING`, and the `WHERE`
or an `ON` of a `SELECT` that also has a `HAVING` (a skipped filter changes which groups pass it).
`GROUP BY` without `HAVING` is accepted: `WHERE tag = $1 GROUP BY author` aggregates every row when
the argument is NULL, so a count or sum then covers more rows, as with any skipped filter. A scalar function
around the placeholder, below the predicate, is a value and is accepted (`lower(tag) = lower($1)`,
`ts >= date_trunc('day', $1)`); a predicate on the left of `IN` or `ANY` is not
(`(a = $1) IN (SELECT ...)`). `$1 IS NOT NULL` is not a guard and is rejected: only `$1 IS NULL`
(true for a NULL argument) is one. A `CASE ... END` or an `IS DISTINCT FROM` that comes earlier in
the same `WHERE` does not change that: `WHERE CASE WHEN x THEN 1 ELSE 0 END = 1 AND b = $1` still
wraps `b = $1`.

To skip a filter in a rejected placement, write the guard on an accepted outer condition yourself, for
example `WHERE $1::text IS NULL OR NOT EXISTS (SELECT 1 FROM post_tags t WHERE t.post_id = p.id AND t.tag = $1)`
(a hand-written guard needs no `@optional`, see below, and its arm is not checked).

In an `UPDATE`, `DELETE` or `INSERT ... SELECT`, a NULL argument skips the filter, so unless another
condition that is not optional limits the `WHERE`, the statement changes, deletes or copies every row.
Keep a required condition beside an `@optional` one there.

`coalesce($1, ...)`, `nullif($1, ...)` and `ifnull($1, ...)` around an optional parameter do not
apply a default for NULL: the rewrite wraps the whole predicate, so a NULL argument skips the filter
instead. Write the default in the application, or guard by hand.

Selecting parameters: `-- @optional status` selects every parameter named `status`, and
`-- @optional $2` selects the second placeholder by position, which also works for a parameter that
has no useful name.

A parameter the query already guards by hand, `($1::text IS NULL OR email = $1::text)`, needs no
`@optional` (it is typed nullable on its own), and `@optional` on it does not wrap the predicate a
second time. Only a `$1 IS NULL OR ...` disjunction guards, and only its own arm, up to the closing
parenthesis: in `($1 IS NULL OR a = $1) AND b = $1` the predicate `b = $1` is still wrapped, and
`$1 IS NOT NULL` guards nothing (and `@optional` rejects it). The arm also ends at the next set operator or clause keyword at its
own level (`UNION`, `INTERSECT`, `EXCEPT`, `ORDER BY`, `GROUP BY`, `LIMIT`, `OFFSET`, `HAVING`, `WHERE`, `JOIN`, `ON`), so
in `WHERE $1 IS NULL OR a = 1 UNION SELECT ... WHERE b = $1` the second `b = $1` is still wrapped, and
so is the `WHERE` after `JOIN b ON $1 IS NULL OR b.x = $1`.

Every occurrence of the parameter must be covered. An occurrence in none of these placements is an
`INVALID_ANNOTATION` error naming it: `BETWEEN`, an `IN (...)` list, `@>`, a parameter inside an
expression (`a + $1 = b`), a predicate in any of the rejected placements above, a predicate followed by `AT TIME ZONE`,
`COLLATE`, `IS`, `BETWEEN`, `IN` or another operator, a pattern built by a function
(`ILIKE concat('%', $1, '%')`; write `ILIKE '%' || $1 || '%'`), or a `?` placeholder
(`@optional` rewrites `$N` placeholders, so on an engine that accepts them number them `$1`, `$2`, ...;
SQL Server `@pN` and Oracle `:N` are accepted as they are). A nullable parameter whose SQL
did not change would make NULL match nothing instead of skipping the filter, so scythe refuses to
generate it. `LIMIT NULL` means "no limit" on PostgreSQL, CockroachDB and DuckDB. On every other
engine (MySQL, SQLite, SQL Server, Oracle, Snowflake, Redshift) it is not confirmed to read
`LIMIT NULL` as no limit, so `@optional` on a `LIMIT` or `OFFSET` operand is rejected the same way;
pass an explicit limit instead.

### Backends

The rewrite writes the placeholder twice (`$1 IS NULL OR col = $1`). A backend that binds one value
per declared parameter would pass too few values, so code generation refuses an `@optional` query for
it, with an `INVALID_ANNOTATION` error naming the backend and the engine. These backends bind each
parameter once and do not support `@optional`: python-aiomysql, python-aiosqlite, python-duckdb,
python-pyodbc, python-snowflake, typescript-snowflake, javascript-snowflake, go-gosnowflake,
csharp-snowflake, typescript-mysql2, javascript-mysql2, ruby-mysql2, ruby-trilogy, elixir-myxql, and,
on MySQL and MariaDB, rust-sqlx, go-database-sql and php-pdo, and java-r2dbc and kotlin-r2dbc on
MySQL, MariaDB and SQLite. `@optional` works on the backends that bind a repeated numbered
placeholder once (for example typescript-pg, go-pgx, rust-sqlx on PostgreSQL, csharp-sqlclient) and on
those that bind every occurrence (java-jdbc, kotlin-jdbc, kotlin-exposed, php-amphp).

On MySQL and MariaDB a query never reaches this check: analysis rejects `@optional` first, with the
engine error above. The backend error is what an application calling the code generation library
directly sees, and what a SQLite, DuckDB, SQL Server or Snowflake query sees on the backends listed
for those engines.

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

When several parameters share a name (`WHERE a.id = $1 OR b.id = $2` infers `id` twice), scythe renames
them `id_1`, `id_2`. `-- @optional id` applies to every parameter named `id`; `-- @optional id_1` applies to
that one only. `@nullable`, `@nonnull`, `@json`, `@nullable_elements` and `@optional` resolve a target
the same way: `$N` is a position, a name is every parameter of that name, and a renamed name (`id_1`)
is one.

An optional parameter accepts NULL, so `@nonnull` on the same parameter (`-- @nonnull $1` with
`-- @optional $1`, or the same name) is an `INVALID_ANNOTATION` error.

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

Forces specific columns or parameters to be nullable in generated code, overriding the inferred
nullability.

```sql
-- @name GetUserProfile
-- @returns :one
-- @nullable bio, avatar_url
SELECT id, name, bio, avatar_url FROM users WHERE id = $1;
```

Accepts a comma-separated list. A bare name is an output column when the query has one of that name,
and a parameter otherwise; `$N` always names the parameter. A name that matches neither is an
`INVALID_ANNOTATION` error.

### Nullable parameters

`@nullable` on a parameter changes only the generated type; the SQL is not rewritten, unlike
`@optional`:

```sql
-- @name SetEmail
-- @returns :exec
-- @nullable email
UPDATE users SET email = $2 WHERE id = $1;
```

Most nullable parameters need no annotation. A parameter is nullable on its own when it

- is the whole value of `SET col = $N` or `INSERT ... VALUES ($N)` and `col` is nullable (so the
  column can be set to NULL), or the value of `ON CONFLICT ... DO UPDATE SET col = $N`;
- is tested with `$N IS NULL` or `$N IS NOT NULL`, including the hand-written
  `($1::text IS NULL OR email = $1::text)` filter; or
- is compared with `IS [NOT] DISTINCT FROM`.

`@nullable $N` covers everything else. `SET col = col + $N` is an expression, not the stored value,
so its parameter stays non-null.

## @nonnull

Forces specific columns to be non-nullable in generated code, overriding the inferred nullability.

```sql
-- @name GetUserWithDefaults
-- @returns :one
-- @nonnull status
SELECT id, name, COALESCE(status, 'active') AS status FROM users WHERE id = $1;
```

Useful when you know a column cannot be null due to application logic that the analyzer cannot infer.

`-- @nonnull $N` and `-- @nonnull <param>` do the same for a parameter: they override the inferred
nullability, so a placeholder that scythe types nullable (for example `col = $1 OR $1 IS NULL`)
becomes a required, non-null argument. A bare name is an output column when the query has one of
that name, and a parameter otherwise. A target that matches neither is an `INVALID_ANNOTATION`
error. When a parameter has both `@nullable` and `@nonnull`, `@nonnull` wins. `@nonnull` with
`@optional` on the same parameter is an `INVALID_ANNOTATION` error, because an optional parameter
accepts NULL.

## @json

Maps a column or a parameter to a typed JSON struct instead of a generic JSON value.

```sql
-- @name GetEvent
-- @returns :one
-- @json data = EventData
SELECT id, data FROM events WHERE id = $1;
```

Format: `-- @json <column> = <TypeName>`. The generated code will use `Json<EventData>` (Rust) or equivalent typed wrapper instead of a raw JSON value.

### Typed JSON parameters

`-- @json <parameter> = <TypeName>` and `-- @json $N = <TypeName>` type a `json`/`jsonb` parameter the
same way, so the payload is checked at every call site:

```sql
-- @name CreateEvent
-- @returns :exec
-- @json $2 = EventPayload
INSERT INTO events (id, payload) VALUES ($1, $2);
```

A bare name is an output column when the query has one of that name, and a parameter otherwise;
`$N` always names the parameter. The type must be a type name, whether the target is a column or a
parameter, written the way the target language spells it: identifiers joined by `.` or `::`
(`Payload`, `models.Payload`, `crate::models::Payload`), optionally with generic arguments
(`Vec<Item>`, `Map<String, Item>`) and `[]` array markers on either side (`Item[]`, `[]Item`). The
name is written into the generated code exactly as given. Anything else (`Foo Bar`, `Foo<`,
`Foo<>`, `Foo-Bar`) is an `INVALID_ANNOTATION` error when the annotation is parsed. A
`-- @json` without `= <Type>`, or with an empty side, is an `INVALID_ANNOTATION` error too
(expected `@json <target> = <Type>`). An unknown `$N`, and a parameter that is not `json`/`jsonb`, are
`INVALID_ANNOTATION` errors. A `jsonb` cast on the placeholder (`$2::jsonb`) is accepted;
`-- @type $2 = json_typed<EventPayload>` is the equivalent spelling.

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
`enum::<name>`, `composite::<name>`, or `json_typed<<type>>` (any non-empty type, pasted into the generated
code as written; a TypeScript target with `json_types_import` needs a type name there). An unknown column or
an invalid neutral type is an error. Use `@json` when you want a typed object from a JSON column.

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

## @nullable_elements

Allows NULL elements in an array parameter. An array parameter is otherwise typed with non-null
elements, so a sparse column passed to `unnest` or `= ANY(...)` could not be expressed.

```sql
-- @name ByPins
-- @returns :many
-- @param $1 pins
-- @nullable_elements pins
SELECT id FROM users WHERE pin = ANY($1::int[]);
```

Format: `-- @nullable_elements <parameter or $N>[, ...]`. The parameter's type `array<int32>` becomes
`array<nullable<int32>>`, which each backend renders with its own nullable form for the element, for
example `Array<number | null>` (TypeScript), `Vec<Option<i32>>` (Rust), `list[int | None]` (Python),
`[]*int32` (Go), `List<Int?>` (Kotlin), `List<Integer>` (Java, whose boxed elements accept `null` as they are) and `List<int?>` (C#). The
Ruby backends render `Array<Integer>`, since their YARD types have no nullable form (a NULL element
arrives as `nil` regardless); the RBS output declares `Array[Integer?]`. The array itself stays non-null; combine
with `@nullable` or `@optional` for that. A parameter that is not an array, or an unknown name, is an
`INVALID_ANNOTATION` error.

To allow NULL elements in every array parameter, set `array_elements = "nullable"` under `[scythe]` (see
[Configuration](/guide/configuration/)). The annotation then changes nothing for a parameter that already
allows them.

## @deprecated

Marks a query as deprecated. The generated code will include deprecation annotations in languages that support them.

```sql
-- @name GetUserV1
-- @returns :one
-- @deprecated Use GetUserV2 instead
SELECT id, name FROM users WHERE id = $1;
```

In Rust, this generates `#[deprecated(note = "Use GetUserV2 instead")]` on the function.

## @allow

Suppresses findings of named rules on one query, with a reason. List one or more rule ids,
separated by commas and no spaces, then the reason.

```sql
-- @name ResetNames
-- @returns :exec
-- @allow SC-S01 resets every row on purpose
UPDATE users SET name = $1;
```

The suppression applies to that query only: the same rule still fires on every other query in the
file. It covers `scythe check`, `scythe lint` and `scythe generate --strict`.

| Mistake | Result |
| ------- | ------ |
| No reason, or no rule id | `SC-ALLOW01` error, and nothing is suppressed |
| A rule id scythe does not know | `SC-ALLOW01` error |
| The rule produces no finding on the query | `SC-ALLOW02` warning (an unused suppression) |

Rule ids are case-insensitive. To silence a rule for every query, set it in `[lint.rules]` instead.
In migration files, which have no query blocks, put `-- scythe-audit: ignore[RULE]` above the statement instead.

`SC-ALLOW01` and `SC-ALLOW02` have fixed severities (error and warning) and are not listed by `scythe audit --list-rules`,
so a `[lint.rules]` entry for either id does not change them. An `@allow` naming a real rule that does not run for the project's
engine (a dialect-gated rule) or that is set to `off` suppresses nothing and is reported as `SC-ALLOW02`.
On a query with `@variants`, the `@allow` applies to every expanded variant.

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
  to all blocks that list the file under `fragments = [...]` (see [Configuration](/guide/configuration/)).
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
  fragment definition (a duplicate name, a cycle, an unclosed fragment, an unused parameter, a fragment that
  expands to more than 256 KiB or nests includes more than 16 levels deep) stops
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
  parameters (types, nullability and positions) and need the same enums and nested structs, otherwise the
  query fails and names the combination that differs. Parameter names may differ, as with `{{col}} = $1`; the first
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
