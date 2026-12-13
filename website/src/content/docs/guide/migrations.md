---
title: Migrations (apply and track)
description: Apply migration files to PostgreSQL, record them with checksums and detect edited migrations with scythe migrate.
---

`scythe migrate apply | status | baseline | verify` runs the migration files of a
`[[sql]]` block against a database and records what ran, so the same
`schema` configuration drives code generation, linting, audit, drift checks and
the migrations themselves.

PostgreSQL is supported. A `[[sql]]` block with another engine is rejected with
an error naming the engine.

`scythe migrate [sqlc_config]` without a subcommand still converts a sqlc
project; see the [CLI reference](/scythe/guide/cli-reference/#migrate).

## Which files are migrations

The files are the `schema` globs of the selected block, in the order those globs
resolve: patterns in list order, files within a pattern in sorted path order. The
file name is the migration's version, so names must be unique across the globs.
Name files so that this order is the apply order (`001_users.sql`,
`002_posts.sql`).

```toml
[scythe]
version = "1"

[[sql]]
name = "main"
engine = "postgresql"
schema = ["db/migrations/*.sql"]
queries = ["db/queries/*.sql"]
```

With several `[[sql]]` blocks, choose one with `--name`.

The database URL comes from `--database-url`, then `$DATABASE_URL`, then
`$SCYTHE_DATABASE_URL`, then `[inspect].database_url`.

## Commands

```bash
scythe migrate apply              # run pending files
scythe migrate apply --dry-run    # print what would run, change nothing
scythe migrate status             # applied / baselined / pending / changed / missing
scythe migrate verify             # compare recorded checksums with the files
scythe migrate baseline           # record every pending file without running it
scythe migrate baseline 003_x.sql # ... up to and including 003_x.sql
```

| Flag | Default | Description |
|------|---------|-------------|
| `-c, --config` | `scythe.toml` | Config file |
| `--name` | (the only block) | `[[sql]]` block to use |
| `--database-url` | (from env) | Connection URL |
| `--table` | `scythe_schema_migrations` | History table, optionally `schema.name` |
| `--lock-timeout` | `30` | Seconds to wait for another runner's lock |
| `--dry-run` | false | `apply`, `baseline`: print the plan only |

## History table

`apply` creates the history table on first use:

| Column | Meaning |
|--------|---------|
| `version` | File name (primary key) |
| `checksum` | SHA-256 of the file content, lowercase hex |
| `applied_at` | When the file was recorded |
| `execution_time_ms` | How long it ran (0 for a baselined file) |
| `baselined` | `true` when recorded by `baseline` without running |

The checksum is taken over the content after removing a leading byte-order mark,
converting `\r\n` to `\n` and trimming trailing whitespace, so those edits do not
count as changes. Any other edit does.

## Edited migrations

An applied file must not change. When the checksum of an applied file differs
from the recorded one:

- `apply` and `baseline` print the file and exit 2 without running anything.
- `verify` prints it and exits 2.
- `status` lists it as `changed`.

`verify` also exits 2 for a recorded version that no configured file matches
(`missing`). `apply` only warns about those. `status` never fails on drift.

To change the schema, add a new migration.

## Transactions

Each file runs in one transaction together with its history row. A failing
statement rolls the whole file back, nothing after it runs, and the command exits
1 naming the file, the line and the statement:

```text
002_bad.sql: statement at line 3 failed: relation "app.missing_table" does not exist (42P01)
    INSERT INTO app.missing_table VALUES (1)
```

A file runs without a transaction, statement by statement, when it:

- starts with a `-- scythe:no-transaction` comment line (before any SQL), or
- contains a statement PostgreSQL cannot run in a transaction block:
  `CREATE [UNIQUE] INDEX CONCURRENTLY`, `DROP INDEX CONCURRENTLY`,
  `REINDEX ... CONCURRENTLY`, `ALTER TABLE ... DETACH PARTITION ... CONCURRENTLY`,
  `VACUUM`, `CREATE`/`DROP DATABASE`, `CREATE`/`DROP TABLESPACE`, `ALTER SYSTEM`,
  or its own `BEGIN`, `START TRANSACTION`, `COMMIT`, `ROLLBACK`.

`apply --dry-run` shows the mode of every pending file. A file without a
transaction is recorded only after all its statements succeed. If one fails, the
statements before it have already taken effect and the file is not recorded:
make such files idempotent (`IF NOT EXISTS`) so they can run again.

Statements are split on semicolons outside strings, comments and dollar-quoted
bodies, so function bodies are safe.

## Locking

`apply` and `baseline` hold a session-level advisory lock (`pg_try_advisory_lock`)
for the whole run, so two runners against one database never interleave. A runner
that cannot get the lock within `--lock-timeout` seconds exits 1. The lock is
released when the run ends or the connection closes. `status`, `verify` and
`--dry-run` for `apply` do not lock.

## Adopting an existing database

For a database already migrated by another tool, record its files without running
them:

```bash
scythe migrate baseline 004_add_orders.sql   # files up to this one
scythe migrate status
scythe migrate apply                         # runs only what comes after
```

Baselined files get their checksums computed from the files on disk, so later
edits to them are detected like any other.

## CI

```bash
scythe migrate verify                 # fail the build when an applied file was edited
scythe migrate apply --database-url "$DATABASE_URL"
```

Run `scythe audit` first to review the migrations themselves.

## Limits

- PostgreSQL only; connections do not use TLS.
- Migrations are forward only: there is no rollback command.
- A file added with a name that sorts before already-applied files still runs on
  the next `apply`; the runner does not enforce history order.
