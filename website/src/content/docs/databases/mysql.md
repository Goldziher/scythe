---
title: MySQL
description: MySQL/MariaDB dialect support -- backend list, differences from PostgreSQL, and type mapping table.
---

Scythe supports MySQL/MariaDB with dialect-specific type handling across all 10 languages. MySQL support operates at the parser and analyzer level -- SQL parsing, type inference, and nullability analysis are fully MySQL-aware. The code generation backends work the same regardless of the source database.

## Backend support

Every language has at least one MySQL backend. Multi-engine backends (like `java-jdbc`, `php-pdo`, `rust-sqlx`) load engine-specific manifests automatically.

| Language | Backend | Library |
|----------|---------|---------|
| Rust | `rust-sqlx` | sqlx |
| Python | `python-aiomysql` | aiomysql |
| TypeScript | `typescript-mysql2` | mysql2 |
| Go | `go-database-sql` | database/sql |
| Java | `java-jdbc` | JDBC |
| Kotlin | `kotlin-jdbc` | JDBC |
| C# | `csharp-mysqlconnector` | MySqlConnector |
| Elixir | `elixir-myxql` | MyXQL |
| Ruby | `ruby-mysql2` | mysql2 gem |
| PHP | `php-pdo` | PDO |

## Differences from PostgreSQL

| Feature | PostgreSQL | MySQL |
|---------|-----------|-------|
| Auto-increment | `SERIAL` (type alias) | `AUTO_INCREMENT` (column modifier) |
| Enums | `CREATE TYPE ... AS ENUM` | `ENUM(...)` inline on column |
| Arrays | `TEXT[]` native | Not supported |
| Placeholders | `$1`, `$2` | `?`, `?` |
| JSONB | Native binary JSON | JSON only (no JSONB) |
| Schemas | `schema.table` | Database-scoped |
| RETURNING | Supported | Not supported (use `LAST_INSERT_ID()`) |
| Range types | Native | Not supported |

## Multi-table UPDATE and DELETE

The relations joined to an `UPDATE` or `DELETE` target are in scope for its `SET` values and `WHERE` clause,
and a column reference that does not resolve is an `UNKNOWN_COLUMN` error:

```sql
UPDATE users u JOIN posts p ON u.id = p.user_id SET u.name = p.title WHERE p.id = ?;
DELETE u FROM users u JOIN posts p ON u.id = p.user_id WHERE p.id = ?;
```

Placeholders in the join conditions are parameters too. Bare `?` placeholders bind in source order: the join
conditions, then `SET` (for an `UPDATE`), then `WHERE`.

A `SET` target may be qualified with the alias or the name of a relation in scope (`SET p.title = ?`,
`SET posts.title = ?`, `SET db.posts.title = ?`), and the placeholder takes the type of that relation's
column. A qualifier that names no relation in scope is an `UNKNOWN_COLUMN` error. A quoted column keeps its
case (`SET p."createdAt" = ?`).

## Schema files

`ALTER TABLE`, `RENAME TO` and `DROP` in schema files match a table or view name as written: with
`CREATE TABLE app.users (...)`, `ALTER TABLE users` and `DROP TABLE users` fail with `UNKNOWN_TABLE`, and
`ALTER TABLE app.users` and `DROP TABLE app.users` apply. Queries still resolve an unqualified `users` to
`app.users`. A `RENAME TO` checks its destination as written too, so `RENAME TO u` is not blocked by
`archive.u`.

## AUTO_INCREMENT handling

```sql
CREATE TABLE users (
    id INT AUTO_INCREMENT PRIMARY KEY,
    name VARCHAR(255) NOT NULL
);
```

`AUTO_INCREMENT` columns are treated as NOT NULL, equivalent to PostgreSQL's `SERIAL`.

## Inline ENUM

MySQL enums are declared inline on the column:

```sql
CREATE TABLE users (
    id INT AUTO_INCREMENT PRIMARY KEY,
    status ENUM('active', 'inactive', 'banned') NOT NULL
);
```

Scythe registers this as a catalog enum named `{table}_{column}` -- here, `users_status` -- and it
resolves to `enum::users_status`, generating a proper enum type rather than a bare `string`.

## Placeholder handling

MySQL uses `?` positional placeholders; write them as `?`:

```sql
SELECT id, name FROM users WHERE id = ?;
```

A PostgreSQL-style `$1` is rejected with an error naming the query and the position, because the
MySQL lexer reads `$1` as an identifier and the query would otherwise be analyzed with no
parameter. A backtick-quoted `` `$1` `` is still a valid identifier.

## Type mapping table

| MySQL Type | Neutral Type |
|-----------|-------------|
| `INT` / `INTEGER` | `int32` |
| `BIGINT` | `int64` |
| `SMALLINT` | `int16` |
| `TINYINT` | `int16` |
| `MEDIUMINT` | `int32` |
| `FLOAT` (bare, no precision) | `float32` |
| `DOUBLE` | `float64` |
| `DECIMAL` / `NUMERIC` | `decimal` |
| `TINYINT UNSIGNED` / `SMALLINT UNSIGNED` | `int16` |
| `MEDIUMINT UNSIGNED` / `INT UNSIGNED` | `int32` |
| `BIGINT UNSIGNED` | `int64` |
| `VARCHAR` / `CHAR` / `TEXT` | `string` |
| `TINYTEXT` / `MEDIUMTEXT` / `LONGTEXT` | `string` |
| `BOOLEAN` / `BOOL` | `bool` |
| `BIT` / `BIT(1)` | `bool` |
| `BIT(n)` where `n > 1` | `int64` |
| `BLOB` / `TINYBLOB` / `MEDIUMBLOB` / `LONGBLOB` | `bytes` |
| `BINARY` / `VARBINARY` | `bytes` |
| `DATE` | `date` |
| `TIME` | `time` |
| `DATETIME` | `datetime` |
| `TIMESTAMP` | `datetime` |
| `YEAR` | `int16` |
| `JSON` | `json` |
| `ENUM(...)` | `enum::{table}_{column}` |
| `SET(...)` | `string` |

`UNSIGNED` integer columns map to the same-width signed neutral type, as there is no unsigned neutral type.
In result columns, `rust-sqlx`, `go-database-sql`, the Java and Kotlin JDBC and R2DBC backends,
`csharp-mysqlconnector`, `php-pdo` and `php-amphp` use a type that holds every unsigned value. Parameters keep
the signed type, so values above its range cannot be passed, except in `php-pdo` and `php-amphp`, where a
`BIGINT UNSIGNED` parameter is `int|string`.

A `decimal` that only holds integers, such as `SUM` of an integer column or a mix of signed and `BIGINT UNSIGNED`
values, is `int64` in `go-database-sql`; a value outside that range is a scan error. A parameter compared with one
is an integer in every backend. `typescript-mysql2` and `typescript-kysely` type
them `number`, which is exact only up to 2^53.

A `COALESCE`, `CASE`, `IF` or `UNION` that mixes signed and unsigned integers is `int64`, or `decimal`
where one side is `BIGINT UNSIGNED`.


A column written or declared with capitals is aliased to the lowercase name the generated code reads. `SELECT *`
over a view is not: list its columns, or name them in lowercase in the view.
