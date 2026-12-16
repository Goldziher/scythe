---
title: Migrations (apply and track)
description: Apply migration files to PostgreSQL, MySQL or SQLite, record them with checksums and detect edited migrations with scythe migrate.
---

`scythe migrate apply | status | baseline | verify` runs the migration files of a
`[[sql]]` block against a database and records what ran, so the same
`schema` configuration drives code generation, linting, audit, drift checks and
the migrations themselves.

PostgreSQL, MySQL (and MariaDB) and SQLite are supported, selected by the
`engine` of the block (`postgresql`, `mysql` or `mariadb`, `sqlite`). A `[[sql]]`
block with another engine is rejected with an error naming the engine. Where the
engines differ, the sections below say so.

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

A file in `schema_external` is never a migration: it declares tables that something else creates (for example
a library that sets up its own tables at runtime) so `check` and `generate` can type queries over them.
`apply`, `status`, `verify` and `baseline` skip it, and it is not recorded in the history table. A file
matched by both `schema` and `schema_external` is an error; a `schema_external` pattern that matches no file is not, since `migrate` never reads these files.

```toml
schema = ["db/migrations/*.sql"]
schema_external = ["db/external.sql"]
```

With several `[[sql]]` blocks, choose one with `--name`.

The database URL comes from `--database-url`, then `$DATABASE_URL`, then
`$SCYTHE_DATABASE_URL`, then `[inspect].database_url`, then, for PostgreSQL, the libpq
variables (`PGHOST`, `PGDATABASE`, ...). It is a `postgres://` URL,
a `mysql://` URL or, for SQLite, the path of the database file (created when it
does not exist), as for `scythe inspect`.

## Commands

```bash
scythe migrate apply              # run pending files
scythe migrate apply --dry-run    # print what would run, change nothing
scythe migrate apply --audit      # audit pending files first, refuse on errors
scythe migrate status             # applied / baselined / pending / changed / missing
scythe migrate status --format json
scythe migrate status --check     # exit 3 when anything is pending, changed or missing
scythe migrate verify             # compare recorded checksums with the files
scythe migrate baseline           # record every pending file without running it
scythe migrate baseline 003_x.sql # ... up to and including 003_x.sql
scythe migrate baseline --from node-pg-migrate   # import another tool's history
```

| Flag | Default | Description |
|------|---------|-------------|
| `-c, --config` | `scythe.toml` | Config file |
| `--name` | (the only block) | `[[sql]]` block to use |
| `--database-url` | (from env) | Connection URL |
| `--table` | `scythe_schema_migrations` | History table, optionally `schema.name` (the database on MySQL; on SQLite only `main`, the default: a table in an attached database is refused, since files attach after the table is created) |
| `--lock-timeout` | `30` | Seconds to wait for another runner's lock (the busy timeout on SQLite) |
| `--dry-run` | false | `apply`, `baseline`: print the plan only |
| `--from` | (none) | `baseline`: import the history of another tool, `node-pg-migrate` or `node-pg-migrate=schema.table` (PostgreSQL only; cannot be combined with a file name) |
| `--check` | false | `status`: after printing, exit 3 when a file is pending or changed or a recorded version has no file |
| `--audit` | false | `apply`: run `scythe audit` over the pending files first; error-severity findings refuse the run (exit 2) |
| `--allow-out-of-order` | false | `apply`, `verify`: accept a pending file that sorts before the latest applied one; `baseline --from`: accept a gap in the imported history |
| `--if-exists` | false | `baseline --from`: exit 0 and record nothing when the other tool's history table does not exist |
| `--format` | `human` | `status`: `human` or `json` |

## History table

`apply` creates the history table on first use. The columns are the same on every
engine; the column types follow the engine (`timestamptz` and `boolean` on
PostgreSQL, `DATETIME(3)` and `BOOLEAN` on MySQL, `TEXT` and `INTEGER` on SQLite):

| Column | Meaning |
|--------|---------|
| `version` | File name (primary key) |
| `checksum` | SHA-256 of the file content, lowercase hex |
| `applied_at` | When the file was recorded |
| `execution_time_ms` | How long it ran (0 for a baselined file) |
| `baselined` | `true` when recorded by `baseline` without running |

The checksum is the SHA-256 of the file's SQL after removing a leading byte-order mark,
converting `\r\n` to `\n` and trimming leading and trailing whitespace, so those edits
do not count as changes, and a file hashes the same on Linux and on a Windows checkout.
For a dbmate, goose or node-pg-migrate file it covers the up section only: the markers
(and their options, such as `transaction:false`), the text above the up marker and the
down section are not part of it. Any other edit to the up section does count.

## Edited migrations

An applied file must not change. When the checksum of an applied file differs
from the recorded one:

- `apply` and `baseline` print the file and exit 2 without running anything.
- `verify` prints it and exits 2.
- `status` lists it as `changed`.

`verify` also exits 2 for a recorded version that no configured file matches
(`missing`). `apply` only warns about those. `status` fails on drift only with
`--check`, which exits 3 when a file is pending or changed or a recorded version has no
file, after printing as usual (`--format json` included).

To change the schema, add a new migration.

## Out-of-order files

A pending file that sorts before the latest applied file would run after files
written to come after it. `apply` and `verify` refuse it: they print the file
and exit 2. Pass `--allow-out-of-order` to run it anyway (`apply` then only
warns) or to stop `verify` from failing on it.

## Status output

`status` prints one line per file. `status --format json` prints one document
instead:

```json
{
  "migrations": [
    {
      "version": "001_users.sql",
      "state": "applied",
      "checksum": "ba7816bf...",
      "applied_at": "2026-01-01 00:00:00+00",
      "recorded_checksum": null
    }
  ],
  "missing": []
}
```

`state` is `applied`, `baselined`, `pending` or `changed`; `recorded_checksum`
is set only for `changed`. `missing` lists recorded versions without a file
(`version`, `applied_at`).

## Auditing pending files

`apply --audit` runs `scythe audit` (with the dialect of the block's engine and the `[lint]` and
`[audit]` settings of the config) over the pending files before anything runs. If
any finding has error severity, the findings are printed and the command exits 2
without running a file. Files already applied are not audited. `--dry-run
--audit` runs the same check without applying.

## Transactions

This section describes PostgreSQL; [MySQL](#mysql-and-mariadb) and
[SQLite](#sqlite) follow below.

Each file runs in one transaction together with its history row. A failing
statement rolls the whole file back, nothing after it runs, and the command exits
1 naming the file, the line and the statement:

```text
002_bad.sql: statement at line 3 failed: relation "app.missing_table" does not exist (42P01)
    INSERT INTO app.missing_table VALUES (1)
```

A file runs without a transaction, statement by statement, when it:

- starts with a `-- scythe:no-transaction` comment line (before any SQL), or carries the
  tool's own directive: goose `-- +goose NO TRANSACTION` (anywhere in the file) or
  `transaction:false` on dbmate's `-- migrate:up` marker, the same directives
  `scythe audit` reads (node-pg-migrate has none in the file), or
- contains a statement PostgreSQL cannot run in a transaction block, or one that
  would end the transaction the runner wraps the file in:
  `CREATE [UNIQUE] INDEX CONCURRENTLY`, `DROP INDEX CONCURRENTLY`,
  `REINDEX ... CONCURRENTLY`, `REINDEX DATABASE` and `REINDEX SYSTEM`,
  `ALTER TABLE ... DETACH PARTITION ... CONCURRENTLY`, `VACUUM`, a bare `CLUSTER`,
  `CREATE`/`DROP DATABASE`, `CREATE`/`DROP TABLESPACE`,
  `ALTER DATABASE ... SET TABLESPACE`, `ALTER SYSTEM`,
  `CREATE`/`ALTER`/`DROP SUBSCRIPTION` (all treated as non-transactional, although
  some forms are allowed in a transaction), `PREPARE TRANSACTION`,
  `COMMIT PREPARED`, `ROLLBACK PREPARED`, or its own `BEGIN`, `START TRANSACTION`,
  `COMMIT`, `END`, `ABORT`, `ROLLBACK`.

Statements are recognized from their words, so comments between keywords
(`CREATE /* online */ INDEX CONCURRENTLY`) do not hide them. A statement that is
not in this list runs in the transaction, and if PostgreSQL rejects it there, the
file fails and rolls back: add the `-- scythe:no-transaction` header.

`ALTER TYPE ... ADD VALUE` is allowed in a transaction since PostgreSQL 12, but
the new value cannot be used until the transaction commits. A file that adds an
enum value and uses it needs the `-- scythe:no-transaction` header, or two files.

`apply --dry-run` shows the mode of every pending file. A file without a
transaction is recorded only after all its statements succeed. If one fails, the
statements before it have already taken effect and the file is not recorded:
make such files idempotent (`IF NOT EXISTS`) so they can run again.

Statements are split on semicolons outside string literals (including `E'...'`),
tagged dollar-quoted bodies, comments (block comments may nest), parentheses (so
`CREATE RULE ... DO ALSO (a; b)` stays whole) and `BEGIN ATOMIC ... END` function
bodies, including a `CASE ... END` inside one. Other constructs that put a
semicolon outside all of these are not recognized.

A leading byte-order mark is removed from every file before the header is
detected and the statements run.

A file with `DISCARD ALL` or `SELECT pg_advisory_unlock_all()` is refused before anything
runs, naming the statement: both release the session's advisory locks, the migration lock
included, so another runner could take it and apply the same files while this one is still
running. Re-taking the lock afterwards cannot close that window. Use `RESET ALL` or
`DEALLOCATE ALL` instead.

After each file, session settings the file changed (`SET search_path`, `SET
ROLE`, ...) are reset, so they do not reach the next file. The history table is
resolved once, at the start, to a schema-qualified name (the current schema when
`--table` has no schema), so a file that changes `search_path` still records
itself in the right table.

### MySQL and MariaDB

DDL statements (`CREATE`, `ALTER`, `DROP`, ...) commit implicitly in MySQL, so a
transaction cannot make a file all-or-nothing. Every file therefore runs
statement by statement, whatever its content, and is recorded after its last
statement succeeded. `apply --dry-run` shows `statement by statement: MySQL DDL
commits implicitly` for such files. A failing statement stops the file, the
command exits 1 naming the file, the line and the statement, and the statements
before it have already taken effect and the file is not recorded, as for a
PostgreSQL file without a transaction: make files idempotent (`IF NOT EXISTS`,
`DROP ... IF EXISTS`) so they can run again, or split them into one change per
file.

A file that leaves a transaction open (`START TRANSACTION` without `COMMIT`) or
turns `autocommit` off is refused: the open transaction is rolled back and the
file is not recorded. Seeing an open transaction needs the `PROCESS` privilege;
without it only the `autocommit` check applies. Session settings a file changes
(`SET sql_mode`, `SET foreign_key_checks`, ...) are not reset afterwards, because
resetting the connection would also drop the lock: set them back at the end of
the file.

### SQLite

A file runs in a savepoint inside the run's exclusive transaction, together with
its history row. A failing statement rolls that file back, nothing after it
runs, and the command exits 1; the files before it stay applied. A file with the
`-- scythe:no-transaction` header, or with a statement SQLite cannot run in a
transaction (`VACUUM`, `ATTACH`, `DETACH`, `PRAGMA foreign_keys`, `PRAGMA journal_mode`, or its own
`BEGIN`, `COMMIT`, `ROLLBACK`), runs statement
by statement outside it: the runner commits what ran so far, runs the file, and
takes the lock again. A file that fails halfway keeps its earlier statements and
is not recorded. Another `scythe migrate` stays excluded meanwhile (see [Locking](#locking)).

## Locking

On MySQL, `apply` and `baseline` hold a named lock (`GET_LOCK`) for the whole
run. Its name is derived from the schema-qualified history table, like the
PostgreSQL lock key, and `--lock-timeout` is the time `GET_LOCK` waits. The lock
is released when the run ends or the connection closes.

On SQLite the lock is an exclusive transaction (`BEGIN EXCLUSIVE`) on the
database file: while it is held no other connection writes the database, and
`--lock-timeout` is the busy timeout. In the default rollback-journal mode
readers are blocked too; in WAL mode they keep reading the last committed state.
A runner that cannot get the lock in time exits 1. A file without a transaction
cannot run inside that transaction, so the database itself is unlocked while it runs;
to keep another runner out for that stretch too, every run also holds an advisory
lock on a sidecar file, `<database>.scythe-lock` (created next to the database, not
for an in-memory one), from before `BEGIN EXCLUSIVE` until the run ends. A second
runner waits for it up to `--lock-timeout` and then exits 1, so the file never runs
twice. Other programs that write the database are not excluded. `status` and `verify` read without the
lock, so in rollback-journal mode they wait for it only as long as SQLite's
default busy timeout.

On PostgreSQL, `apply` and `baseline` hold a session-level advisory lock (`pg_try_advisory_lock`)
for the whole run, so two runners against one history table never interleave. The
lock key is derived from the schema-qualified history table, so runners that use
different tables (for example one per `[[sql]]` block) do not wait for each other.
A runner
that cannot get the lock within `--lock-timeout` seconds exits 1. The lock is
released when the run ends or the connection closes. `status`, `verify` and
`--dry-run` for `apply` and `baseline` do not lock.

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

### Importing another tool's history

For a database migrated by node-pg-migrate, let scythe read the tool's own history
instead of naming the last file by hand:

```bash
scythe migrate baseline --from node-pg-migrate --dry-run   # print the plan
scythe migrate baseline --from node-pg-migrate             # table `pgmigrations`, current schema
scythe migrate baseline --from node-pg-migrate=ops.migrations_log
```

A deploy step that runs on every database, including a brand-new one the other tool never
touched, adds `--if-exists`: when the history table does not exist, scythe prints that there
is nothing to adopt and exits 0 without recording anything or creating its own history
table. Without the flag a missing table exits 1.

```bash
scythe migrate baseline --from node-pg-migrate --if-exists && scythe migrate apply
```

When the other tool kept paired up and down files, the run order must contain only the up
files: set `migration_format = "updown"` or glob only `*.up.sql`. A `*.down.sql` file left in
the run order is reported as a gap, with a hint to that effect.

`--from node-pg-migrate` reads the `name` column of `pgmigrations` in the current
schema; `=schema.table` (or `=table`) names another table. Each recorded name is matched
to the configured file whose name, minus a trailing `.up.sql` (or else `.sql`), equals it
(`0001_users.up.sql` and `0001_users.sql` both match `0001_users`). The suffix is compared
case-insensitively, the rest exactly. Every file in the run order is a candidate, so with
`migration_format = "plain"` a `0001_users.down.sql` has the stem `0001_users.down`. The
matched files are recorded exactly as `baseline` records them (checksum from disk,
`baselined` true, execution time 0), in file order, under the migration lock; `--dry-run`
reads the history without taking the lock.

The command exits 2 and records nothing, `--dry-run` included, when:

- a recorded name has no matching file (it is named), for example after migrations were
  deleted or squashed. `--from` has no override for this: record the files that exist with
  `baseline <version>` instead;
- a file is not recorded but a later file is, so the imported set is not a prefix of the
  file order (the files are named). `--allow-out-of-order` imports such a history anyway,
  but the skipped files stay pending and sort before recorded ones, so `apply` and `verify`
  exit 2 and `status --check` exits 3 until they run with `--allow-out-of-order` too (or the
  skipped files are recorded with `baseline <version>`);
- a file scythe already recorded has changed since, as for any `baseline`;
- two configured files share a stem (`0001_users.up.sql` and `0001_users.sql`), since a
  recorded name could mean either. Both are named. This covers every configured file, also
  those whose names the history does not record.

It exits 1 when the source table does not exist or a recorded name is NULL. Files scythe
already recorded are skipped; when every matched file is recorded, the command says so and
exits 0, and a history table with no rows also exits 0 with its own message. `--from`
cannot be combined with a file name, and it works on PostgreSQL only: on a MySQL or SQLite
block it exits 1 with an error before connecting. The table name is quoted exactly as
given, so it may hold quotes, spaces and semicolons, but a `.` in it cannot be written
because the first `.` separates the schema. The relation must be a table or partitioned
table; a view or sequence of that name is an error.

Stop the other tool while the import runs: scythe takes its own migration lock, which the
other tool does not honour, so a migration it runs in between is not seen.

## CI

```bash
scythe migrate verify                 # fail the build when an applied file was edited
scythe migrate apply --database-url "$DATABASE_URL"
```

Use `apply --audit` to review the pending migrations in the same step, or run
`scythe audit` over the files first.

## Limits

- PostgreSQL connections use TLS as `sslmode` asks: `allow` connects in plain text and retries with TLS
  if the server rejects it, `prefer` (the default) tries TLS and falls
  back to plain text (also when the TLS handshake fails or the server answers the encrypted connection with an error; with several hosts the last host's error decides), `require` encrypts without checking the
  certificate unless a root certificate file exists, `verify-ca` checks the certificate chain and `verify-full` also checks the host name.
  These trust `sslrootcert=<PEM file>`, else `$PGSSLROOTCERT`, else `~/.postgresql/root.crt`;
  `sslrootcert=system` (with `verify-full` only) selects the bundled Mozilla web PKI roots, not the operating system store. A host
  list made only of Unix sockets never uses TLS; a socket mixed into a TCP list under `require` or a
  `verify-*` mode fails closed and the next host is tried. The libpq variables (`PGHOST`, `PGPORT`, `PGUSER`, `PGPASSWORD`, `PGDATABASE`, `PGSSLMODE`, `PGSSLROOTCERT`, `PGCONNECT_TIMEOUT`)
  fill any keyword the URL leaves unset, also a URL from `--database-url` or `$DATABASE_URL`.
- Statements are split with the engine's lexer, so MySQL `#` comments and
  backslash escapes, Oracle `q'[...]'` literals, and the `BEGIN ... END` bodies
  of `CREATE [OR REPLACE] [DEFINER = ...] TRIGGER` (and, on MySQL and MariaDB,
  `CREATE PROCEDURE`, `FUNCTION` and `EVENT`) stay whole. The MySQL client's
  `DELIMITER` command is not SQL and is not supported.
- Migrations are forward only: there is no rollback command.
- Order is checked against the file order, not against `applied_at`: a pending
  file before the latest applied one is refused unless `--allow-out-of-order`.
