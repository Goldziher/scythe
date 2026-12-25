---
title: Plan and apply (desired state)
description: Diff the schema files against a live PostgreSQL database with scythe plan and run the reviewed plan with scythe apply.
---

`scythe plan` compares a PostgreSQL (12 and later) database with the state your schema files declare and prints the
statements between them. `scythe apply` runs a saved plan. Unlike [`scythe migrate`](/scythe/guide/migrations/), which
runs migration files you wrote, the statements are computed from the difference.

```bash
export DATABASE_URL=postgres://app@db.example.com/app
export SCYTHE_SHADOW_DATABASE_URL=postgres://postgres@localhost:5433/postgres

scythe plan --output plan.json      # exit 2: changes are pending; review the statements
scythe apply plan.json --allow-locking
scythe plan                         # exit 0: nothing left to do
```

## The plan file is trusted input

`apply` runs the SQL of the file's steps as written, with the rights of the connecting role, and refuses a file whose
session settings are not the ones `plan` records. The
`destructive`, `locking` and `security` flags that decide which `--allow-*` options are needed come from the file too.
The fingerprint shows that the database has not changed, not that the file is what `plan` wrote. Apply only a plan
whose origin and content you trust, and keep it where only trusted people and jobs can change it.

## The shadow database

The schema files run in a scratch database, created from `template0` and dropped afterwards, and that database is read
with the same catalog reader as the target. It needs a server of the target's major version, given by `--shadow-url`
or `$SCYTHE_SHADOW_DATABASE_URL`. Use a disposable one:

```bash
docker run --rm -d -p 127.0.0.1:5433:5432 -e POSTGRES_HOST_AUTH_METHOD=trust postgres:17-alpine
```

The URL's role needs `CREATEDB`, and `CREATEROLE` when the target names roles the server lacks. The files are trusted
input too: a shadow database is not a sandbox. The target's own server is refused unless you pass
`--shadow-same-server` with a URL that logs in as a dedicated unprivileged role; see the
[design](/scythe/reference/desired-state-plan/#where-the-schema-files-run). A killed `plan` leaves a
`scythe_shadow_*` database behind.

## Schema files

`scythe plan` takes the files as arguments, or reads the `schema` globs of a PostgreSQL `[[sql]]` block of
`scythe.toml` (`--name` when there are several). They have to declare the whole database, or the selected schemas
(`--schema`): anything they leave out is planned as a drop. A block with `schema_external` or with a
`migration_format` of `dbmate`, `goose` or `node-pg-migrate` is therefore refused; name files that declare the schema
as arguments instead. A dbmate or goose file is read up to its `down` marker. A file is refused when its down section
cannot be told apart from the schema: a node-pg-migrate down section, a `down` marker without an `up` marker before it,
one inside an unclosed goose `StatementBegin`, or an `up` marker after the first `down` marker. `[check]
ignore_objects` does not apply to plans.

The history table of `scythe migrate`, `scythe_schema_migrations`, is not planned as a drop. Name any other with
`--history-table <name|schema.name>` (repeatable): a table of `scythe migrate apply --table`, or another tool's, such as
`pgmigrations`. A name is matched as the database spells it, or as `migrate --table` folds it, to lower case. Without
it such a table is a drop like any other.

Privileges are compared with `--grants` and owners with `--ownership`.

## Objects created at run time

A table the application creates later, such as a monthly partition of a declared table, or the tables of a job queue
library, is in the database and not in the files, so it is planned as a drop. Leave such objects alone with
`--ignore-object <GLOB>` (repeatable):

```bash
scythe plan --ignore-object 'public.events_20*' --ignore-object 'queue.*'
```

A glob matches `schema.name` or the bare name, ignoring case, as `[check] ignore_objects` does. It applies only to an
object the files do not declare. An ignored table keeps its columns, constraints, indexes, triggers, policies and owned
sequences, and an undeclared schema that holds an ignored object is kept. An ignored partition keeps its own column
defaults, statistics and storage when its parent's change. A change that would drop an ignored object, or a type,
function, sequence, extension or column it needs, cannot be planned, and neither can retyping a column a policy of an
ignored partition uses. The fingerprint still covers ignored objects, so creating one between `plan` and `apply` makes
`apply` refuse.

## Configuration

What is compared can be set once in `scythe.toml`:

```toml
[plan]
schemas = ["public", "app"]  # default: every user schema
grants = true                # default: false
ownership = false            # default: false
history_tables = ["public.pgmigrations"]
ignore_objects = ["public.events_20*"]
```

`--schema` replaces `schemas`; `--history-table` and `--ignore-object` add to their lists; `--grants` and `--ownership`
can only turn an option on. An unknown key is an error.
`schemas`, `grants` and `ownership` are recorded in the plan, so `apply` does not read them. The shadow server is given by flag or environment,
and the `--allow-*` options of `apply` cannot be configured.

## Target database

Both commands resolve the URL as `scythe migrate` does: `--database-url`, then `$DATABASE_URL`, then
`$SCYTHE_DATABASE_URL`, then `[inspect].database_url`, then the libpq variables. TLS follows the URL's `sslmode`.
Errors do not print connection strings. A password in an argument is visible to other local users, so prefer the
environment.

## Reviewing a plan

`plan` prints each statement under a comment with its number and flags. `--output <PATH>` also saves the JSON plan, and
`--format json` prints it instead of the statements. Objects that cannot be planned are listed and the plan has no
steps. `--format github` prints the statements with workflow commands turned off, then a warning annotation for each
flagged step and an error annotation for each object that cannot be planned.

| Flag on a step | Meaning                                                                 | To apply it           |
| -------------- | ----------------------------------------------------------------------- | --------------------- |
| destructive    | Loses data                                                              | `--allow-destructive` |
| locking        | Blocks writes for longer than a catalog update                          | `--allow-locking`     |
| security       | Can widen access                                                        | `--allow-security`    |

Dropping an index or a constraint loses no data and needs no flag, so `apply` runs it as it is, a unique index
included. There is no rename detection: a renamed column is a drop and an add. Adding an identity to an existing column
is flagged destructive, as its new sequence starts over among the values already there.

The statements run with `TimeZone = 'UTC'` and `DateStyle = 'ISO, YMD'`. A column type change whose conversion may
depend on `TimeZone`, `DateStyle` or `IntervalStyle`, such as `timestamp` to `timestamptz`, shows as a `DO` block that
resets the three to what the `apply` session started with, from the database, the role and the connection. Check that
this is what the existing values were written under. A new column whose own or domain default calls a function or is a
value such as `CURRENT_DATE` is added the same way. Other expressions evaluated for existing rows are computed in UTC.

## What apply does

1. Refuses a plan with objects that cannot be planned, other session settings, or a step that is not allowed, before
   connecting.
2. Sets `lock_timeout` (`--lock-timeout`, 10 seconds by default, `0` waits forever) and takes an advisory lock.
3. Refuses when the server's major version differs, the live catalog no longer has the plan's fingerprint, or a step
   revokes a privilege on an object whose owner the connecting role is not a member of, which the server would not do.
4. Runs the steps PostgreSQL does not allow in a transaction with what uses them (new enum values), committing each.
5. Runs all other steps in one transaction.

A failed step is reported by number. The transaction is rolled back; the enum values committed before it stay, so make
a new plan. If the connection is lost during `COMMIT`, the outcome is unknown and a new plan shows it.

The advisory lock keeps other `scythe apply` runs out, not other sessions: a schema change made by another tool after
the fingerprint check is not detected. Values are not migrated, so a step that the data does not allow, such as
`SET NOT NULL` on a column holding nulls, fails.

## CI gate

This GitHub Actions workflow plans each pull request against a database and fails when the plan needs a review: it has
a destructive, locking or security step, or an object that cannot be planned. `plan` itself exits 2 for any pending
change, so the script reads the flags from the JSON plan with `jq`. It needs a scythe release newer than 0.22.2.

```yaml
name: Database plan
on: pull_request

permissions:
  contents: read

jobs:
  plan:
    runs-on: ubuntu-latest
    services:
      # The shadow server: disposable, and of the target's major version.
      shadow:
        image: postgres:17-alpine
        env:
          POSTGRES_HOST_AUTH_METHOD: trust
        ports:
          - 5433:5432
        options: >-
          --health-cmd "pg_isready -h 127.0.0.1"
          --health-interval 5s
          --health-retries 10
    env:
      SCYTHE_SHADOW_DATABASE_URL: postgres://postgres@localhost:5433/postgres
    steps:
      - uses: actions/checkout@v7
      - uses: Goldziher/scythe@v0
      - name: Plan and gate
        run: |
          rm -f plan.json
          status=0
          scythe plan --format github --output plan.json || status=$?
          # 0: no changes. 2: changes pending, or an object cannot be planned.
          if [ "$status" -ne 0 ] && [ "$status" -ne 2 ]; then exit "$status"; fi
          jq -e '(.unsupported | length == 0) and all(.steps[]; (.destructive or .locking or .security) | not)' \
            plan.json > /dev/null || {
            echo "The plan needs a review before it is applied." >&2
            exit 1
          }
        env:
          DATABASE_URL: ${{ secrets.PLAN_DATABASE_URL }}
      - uses: actions/upload-artifact@v7
        if: always()
        with:
          name: plan
          path: plan.json
          if-no-files-found: ignore
```

- Remove a flag from the `jq` filter to let such steps pass.
- Changes of privileges and owners are seen, and so gated, only with `grants` and `ownership` under
  [`[plan]`](#configuration).
- The job log and the artifact hold statements made from the target database, such as view and function bodies and
  policies, also ones no pull request touches. Do not use the workflow as it is on a public repository.
- `plan` only reads the target, so give `PLAN_DATABASE_URL` a role that cannot write.
- The schema files of the pull request run on the shadow server as a superuser, in a job that holds the target URL.
  Run this only for authors you trust; GitHub gives pull requests from forks no secrets.
- For a drift check on a schedule, run `scythe plan --format github` alone: it fails the job when anything is pending.
- To deploy, apply the reviewed `plan.json` in a job that needs an approval, with the `--allow-*` options the review
  granted. `apply` refuses it when the database has changed since.

## Exit codes

| Command | 0                        | 1     | 2                                                       |
| ------- | ------------------------ | ----- | ------------------------------------------------------- |
| `plan`  | No changes               | Error | Changes are pending, or an object cannot be planned     |
| `apply` | Applied, or nothing to do | Error | The plan was refused and nothing was changed            |

A lock that could not be had and a failed step are errors (1). Usage errors of these two commands exit 1 as well.
