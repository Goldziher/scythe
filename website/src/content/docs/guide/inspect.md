---
title: Inspect (live database)
description: Connect to a running database and run operational health checks with scythe inspect.
---

`scythe inspect` connects to a running database and runs a set of catalog
checks for operational issues that **only emerge in a live system** — foreign
keys without covering indexes, RLS misconfiguration, missing primary keys,
unlogged tables, sequences approaching overflow, invalid and unused indexes, RLS policies whose
expressions grant too much, and more. Slow-query analysis is not implemented — see the roadmap
below.

It is the live counterpart to `scythe audit` (static rules) and `scythe lint`
(schema-aware static rules + sqruff). All three share the same `Finding`
shape, severity model, and reporter dispatch — output is human-readable text,
SARIF 2.1.0, or JSON.

## Quick start

```bash
# Default reporter (human-readable, grouped by file)
scythe inspect postgres://user:pass@localhost/mydb

# SARIF 2.1.0 for GitHub Actions code-scanning
scythe inspect "$DATABASE_URL" --format sarif --output report.sarif

# Print the check catalog and exit
scythe inspect --list-checks
```

The connection URL is resolved in order: positional argument →
`$DATABASE_URL` → `$SCYTHE_DATABASE_URL` → `[inspect].database_url` in
`scythe.toml`. If none is set, `scythe inspect` exits with a clear error.

## Check catalog

Scythe ships 27 PostgreSQL checks across three categories (`performance`, `security`,
`reliability`), plus 4 MySQL/MariaDB checks (`reliability`, `performance`) under the same
`--dialect mysql` / `--dialect mariadb` engine.

| ID | Name | Category | Severity | Detection |
|---|---|---|---|---|
| SC-INS01 | missing-fk-index | performance | warn | Foreign-key columns with no covering index — every join through the constraint forces a sequential scan. |
| SC-INS02 | policy-exists-rls-disabled | security | error | Table has `CREATE POLICY` definitions but `ROW LEVEL SECURITY` is disabled — policies never apply. |
| SC-INS03 | duplicate-index | performance | warn | Two or more indexes on the same table have identical definitions modulo name — wasted writes and storage. |
| SC-INS04 | no-primary-key | reliability | warn | Ordinary table with no `PRIMARY KEY` — breaks logical replication and index-based joins. |
| SC-INS05 | rls-enabled-no-policy | security | warn | `ROW LEVEL SECURITY` is on but no policies exist — table is unreadable to non-owners (default-deny). |
| SC-INS06 | multiple-permissive-policies | performance | warn | Two or more `PERMISSIVE` policies for the same table/role/command — each adds an OR to every row filter. |
| SC-INS07 | security-definer-view | security | error | View not created with `security_invoker=true` — queries run with the view owner's permissions, bypassing RLS. Requires PG 15+. |
| SC-INS08 | function-search-path-mutable-live | security | error | `SECURITY DEFINER` function with no fixed `search_path` — vulnerable to search-path hijacking. |
| SC-INS09 | extension-in-public | security | warn | Extension installed in the `public` schema — widens search_path attack surface. |
| SC-INS10 | rls-disabled-in-public | security | warn | Table in `public` (default API exposure) with RLS disabled — any role with SELECT reads every row. |
| SC-INS11 | unlogged-table-in-prod | reliability | warn | `UNLOGGED` table — all data is discarded on crash or unclean shutdown. |
| SC-INS12 | partition-without-default | reliability | warn | Partitioned table has no `DEFAULT` partition — out-of-range inserts fail at runtime. |
| SC-INS13 | sequence-overflow-risk | reliability | warn | Sequence has consumed over 70% of its range — approaching overflow. |
| SC-INS14 | invalid-index | reliability | error | Index left invalid or not ready by a failed `CREATE INDEX CONCURRENTLY` — costs writes, serves no reads. |
| SC-INS15 | unused-index | performance | warn | Index with no recorded scan over a long enough statistics window, excluding unique, primary-key, exclusion and constraint-backing indexes. |
| SC-INS16 | redundant-prefix-index | performance | warn | Index whose key columns are a leading prefix of another index on the same table (same access method, operator classes, collations, sort options, predicate and expressions). |
| SC-INS17 | rls-policy-always-true | security | error | Permissive policy with an always-true `USING` / `WITH CHECK` clause on a write command. Live twin of `SC-RLS02`. |
| SC-INS18 | rls-policy-references-user-metadata | security | error | Policy that reads `user_metadata`, an end-user-editable JWT claim. Live twin of `SC-RLS01`. |
| SC-INS19 | rls-policy-uncached-auth-function | performance | warn | Policy that calls `auth.uid()`, `auth.jwt()`, `auth.role()`, `auth.email()` or `current_setting()` without `(select …)`. Live twin of `SC-RLS03`. |
| SC-INS20 | plpgsql-function-error | reliability | error | Error found in a PL/pgSQL function body by `plpgsql_check`. Skipped when the extension is not installed. |
| SC-INS21 | plpgsql-function-warning | reliability | warn | Warning, performance or security finding in a PL/pgSQL function body from `plpgsql_check`. Skipped when the extension is not installed. |
| SC-INS22 | materialized-view-in-public | security | warn | Materialized view in an API-exposed schema that `anon`, `authenticated` or `PUBLIC` can `SELECT` — materialized views have no RLS. |
| SC-INS23 | foreign-table-in-public | security | warn | Foreign table in an API-exposed schema that `anon`, `authenticated` or `PUBLIC` can `SELECT` — foreign tables have no RLS. |
| SC-INS24 | extension-version-outdated | reliability | warn | Installed extension version differs from the default version the server ships. |
| SC-INS25 | table-bloat | performance | warn | Table whose dead-tuple share is above a threshold, from `pg_stat_user_tables`. |
| SC-INS26 | sensitive-columns-exposed | security | error | Table in an API-exposed schema with credential or PII-looking columns, RLS disabled and `SELECT` granted to `anon`, `authenticated` or `PUBLIC`. |
| SC-INS27 | unsupported-reg-types-live | reliability | error | Live column of a `reg*` type other than `regclass` — blocks `pg_upgrade`. Live twin of `SC-MIG19`. |

SC-INS01–03 are clean-room reimplementations of the equivalent supabase/splinter lints (0001, 0006,
0009). See `ATTRIBUTIONS.md`.

### Extension-owned objects

Objects that belong to an installed extension (`pg_depend.deptype = 'e'`) cannot be changed by the
user, so no check reports them: the views `CREATE EXTENSION pg_stat_statements` creates never appear
under SC-INS07, an extension's tables never appear under SC-INS04 or SC-INS10, and so on. Only
SC-INS09 and SC-INS24, which are about the extensions themselves, look at them.

### Index health (SC-INS14–16)

SC-INS14 and SC-INS16 are catalog-only. SC-INS14 skips indexes on a partitioned parent, which stay
invalid by design until every partition has an attached index; an index still being built by a
concurrent `CREATE INDEX` also shows up until the build ends.

SC-INS15 reads `pg_stat_user_indexes.idx_scan` and has three caveats:

- Statistics are per server. An index that is idle on the primary can serve reads on a replica, so run
  the check against every node before dropping anything.
- A zero is only meaningful over a long window. The window starts at `pg_stat_database.stats_reset`,
  or at the postmaster start time when statistics were never reset, and must be at least
  `unused_index_min_stats_age_days` long.
- Only indexes of at least `unused_index_min_size_bytes` are reported.

Unique, primary-key, exclusion, replica-identity and constraint-backing indexes are never reported,
because they enforce something even when no query scans them.

### RLS policy contents (SC-INS17–19)

The policies are read from the catalog and judged with the same predicates `scythe audit` applies to
`CREATE POLICY` statements (`SC-RLS01`–`SC-RLS03`), so a policy created outside your committed DDL —
by an ORM, a dashboard or a hand-run script — is checked too. SC-INS17 looks at permissive policies on
write commands only: a `SELECT` policy with `USING (true)` is a common, deliberate pattern, and
`USING (false)` or `USING (NULL)` denies every row. SC-INS19 recognises a helper by its
schema-qualified name; PostgreSQL deparses a name unqualified when its schema is on the `search_path`,
so a helper reached that way is not recognised. A policy whose expression cannot be parsed is reported
as a warning naming it, not skipped.

### plpgsql_check (SC-INS20–21)

When the `plpgsql_check` extension is installed in the inspected database, `scythe inspect` runs it over
every PL/pgSQL function and trigger function outside system schemas, and reports its diagnostics:
`error` level as SC-INS20, every other level (`warning`, `performance`, `extra`, `security`) as
SC-INS21. Security-level findings are prefixed with `security:`. When the extension is absent, both
checks are skipped without a finding or a warning; scythe never installs it. The extension's functions
must be on the connection's `search_path`. Configure it under `[inspect.plpgsql_check]` (below).

### API-exposed schemas (SC-INS22, 23, 26)

SC-INS22, SC-INS23 and SC-INS26 apply to the schemas listed in `api_schemas` (default `public`), and
treat a table as readable when `anon`, `authenticated` or `PUBLIC` holds `SELECT` on it. SC-INS26 looks
for column names containing any of `sensitive_column_patterns`; the default list is the one `SC-SEC07`
uses.

### Table bloat (SC-INS25)

SC-INS25 estimates bloat from `pg_stat_user_tables`: a table is reported when it is at least
`table_bloat_min_size_bytes` and `n_dead_tup / (n_live_tup + n_dead_tup)` reaches
`table_bloat_min_dead_percent`. It is an estimate from statistics (per server, reset by
`pg_stat_reset()`), not a measurement; `pgstattuple` is not used.

### MySQL / MariaDB checks

MySQL and MariaDB share one driver and one check set — `SqlDialect::from_str` already normalizes
both spellings to the same dialect, and both engines carry the same relevant `information_schema`
columns. `--dialect mariadb` runs the identical `SC-INS-MY*` checks as `--dialect mysql`.

| ID | Name | Category | Severity | Detection |
|---|---|---|---|---|
| SC-INS-MY01 | no-primary-key | reliability | warn | Ordinary `BASE TABLE` with no `PRIMARY KEY` — harms InnoDB row clustering and replication. |
| SC-INS-MY02 | duplicate-index | performance | warn | Two or more indexes on the same table cover the same columns in the same order — wasted writes and storage. |
| SC-INS-MY03 | auto-increment-overflow-risk | reliability | warn | An `AUTO_INCREMENT` column has consumed a large share of its type's range — approaching overflow. |
| SC-INS-MY04 | memory-engine-in-prod | reliability | warn | A table is on the `MEMORY` storage engine — all data is discarded on restart. |

MySQL/MariaDB has no equivalent of PostgreSQL's row-level security, extensions, or
`SECURITY DEFINER` search-path pinning, so those PostgreSQL-only checks have no MySQL counterpart.

## Severity and exit codes

`scythe inspect` follows the same exit-code convention as `scythe audit`:

- **0** — no findings, or no error-severity findings.
- **2** — at least one error-severity finding.
- **1** — runtime error (couldn't connect, query failed, bad config).

The `--exit-zero` flag forces exit 0 even when error-severity findings are
present, for advisory CI integration that publishes findings without
blocking a merge.

`--severity warn|error` drops findings below the given level before
emission. The default keeps everything.

## Engine support

`scythe inspect` supports PostgreSQL (and PostgreSQL-compatible engines like CockroachDB; see the
[`SqlDialect::from_str`](https://docs.rs/scythe-core/) mapping for the full list of accepted scheme
aliases) and MySQL/MariaDB. `--dialect postgres`/`postgresql` runs the 27 `SC-INS*` checks; `--dialect
mysql`/`mariadb` runs the 4 `SC-INS-MY*` checks — both engines share one driver and one check set,
since `SqlDialect::from_str` normalizes both spellings onto the same dialect.

Any other engine (SQLite, MSSQL, Snowflake, Oracle, Redshift) has no `scythe inspect` driver.
`scythe inspect --dialect <engine> --list-checks` for one of these prints:

```text
no checks available for engine `<engine>` — try `scythe inspect --list-checks` with --dialect postgres
```

and a live run reports the engine as unsupported rather than connecting.

## Project configuration (`[inspect]` in `scythe.toml`)

`scythe.toml` accepts an `[inspect]` section, mirroring the shape of
`[audit]`:

```toml
[inspect]
database_url = "postgres://localhost/dev"
api_schemas  = ["public", "api"]
extra_rules  = ["./inspect-rules.toml"]

unused_index_min_size_bytes     = 1048576   # SC-INS15
unused_index_min_stats_age_days = 7         # SC-INS15
table_bloat_min_size_bytes      = 10485760  # SC-INS25
table_bloat_min_dead_percent    = 20        # SC-INS25

[inspect.plpgsql_check]                     # SC-INS20, SC-INS21
enabled              = true
schemas              = ["app"]
exclude_functions    = ["app.legacy_import"]
extra_warnings       = true
performance_warnings = false

[inspect.severity_overrides]
"SC-INS10" = "error"
"SC-INS13" = "off"

[[inspect.suppression]]
rule   = "SC-INS09"
schema = "public"
object = "pgtap"

[[inspect.check]]
id          = "USER-INS-001"
name        = "no-comments-on-tables"
category    = "schema"
severity    = "warn"
engines     = ["postgres"]
description = "tables must have COMMENT ON TABLE"
message     = "table `{schema_name}.{table_name}` has no COMMENT"
sql         = """
SELECT n.nspname AS schema_name, c.relname AS table_name
FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace
WHERE c.relkind = 'r' AND n.nspname = 'app'
  AND obj_description(c.oid, 'pg_class') IS NULL
"""
```

- `database_url` — lowest-precedence URL source; see the resolution order
  above.
- `api_schemas` — schemas treated as the "API surface" for SC-INS10 (tables
  without RLS), SC-INS22, SC-INS23 and SC-INS26. Defaults to `["public"]` when empty.
- `unused_index_min_size_bytes` — smallest index SC-INS15 reports. Default 1 MiB.
- `unused_index_min_stats_age_days` — days of statistics SC-INS15 needs before it trusts a zero scan
  count. Default 7.
- `table_bloat_min_size_bytes` — smallest table SC-INS25 reports. Default 10 MiB.
- `table_bloat_min_dead_percent` — dead-tuple share, in percent, from which SC-INS25 reports a table.
  Default 20.
- `sensitive_column_patterns` — column-name fragments SC-INS26 treats as sensitive. Empty uses the list
  `SC-SEC07` ships with.
- `[inspect.plpgsql_check]` — how SC-INS20 and SC-INS21 run `plpgsql_check`: `enabled` (default `true`;
  `false` turns both checks off even when the extension is installed), `schemas` (check only these
  schemas; empty checks every user schema), `exclude_functions` (`name` or `schema.name`),
  `extra_warnings` (default `true`) and `performance_warnings` (default `false`).
- `extra_rules` — paths to additional check TOML files, resolved relative to
  `scythe.toml`.
- `[inspect.severity_overrides]` — per-check severity override keyed by
  check ID. Value is `"warn"`, `"error"`, or `"off"`; `"off"` removes the
  check from the active set.
- `[[inspect.suppression]]` — suppresses matching findings. A finding is
  suppressed when every `Some` field matches: `rule` (required), `schema`
  (matches a row binding whose name contains `"schema"`), `object` (matches
  a row binding whose name contains `"name"`).
- `[[inspect.check]]` — inline user-defined checks. IDs must be prefixed
  `USER-INS-`; every `{binding}` placeholder in `message` must exist as a
  column in the check's `sql`. Both are validated when `scythe.toml` loads.

`scythe inspect --explain <CHECK_ID>` prints a check's full rationale
without connecting to a database, for both canonical `SC-INS*` and
user-defined `USER-INS-*` checks.

## CI integration

### GitHub Actions

```yaml
name: scythe inspect

on:
  pull_request:
    branches: [main]

jobs:
  inspect:
    runs-on: ubuntu-latest
    services:
      postgres:
        image: postgres:19-alpine
        env:
          POSTGRES_USER: scythe
          POSTGRES_PASSWORD: scythe
          POSTGRES_DB: scythe_ci
        ports: ["5432:5432"]
        options: >-
          --health-cmd pg_isready
          --health-interval 10s
          --health-timeout 5s
          --health-retries 5
    steps:
      - uses: actions/checkout@v6
      - name: Apply schema
        run: PGPASSWORD=scythe psql -h localhost -U scythe -d scythe_ci -f schema.sql
      - name: Install scythe
        run: cargo install scythe-cli --locked
      - name: Inspect
        run: scythe inspect postgres://scythe:scythe@localhost/scythe_ci --format sarif --output inspect.sarif
      - uses: github/codeql-action/upload-sarif@v3
        with: { sarif_file: inspect.sarif }
```

### Pre-commit hook (CI mode)

The published `scythe-inspect` pre-commit hook runs `scythe inspect` with no
positional URL argument, so it resolves the connection URL the same way the
CLI does: `$DATABASE_URL` → `$SCYTHE_DATABASE_URL` →
`[inspect].database_url` in `scythe.toml`. Runs where none of the three is
set fail loudly with the same error as the CLI.

```yaml
- repo: https://github.com/Goldziher/scythe
  rev: v0.21.1
  hooks:
    - id: scythe-inspect
      # args: [--exit-zero]    # uncomment for advisory CI integration
```

Set `[inspect].database_url` in `scythe.toml` (see above) to make the hook
usable in ordinary local pre-commit runs, not just CI jobs that export
`$DATABASE_URL`.

## What `scythe inspect` does **not** do (yet)

`scythe inspect` is a per-invocation CLI command, not a daemon. It connects,
runs a fixed set of queries, prints findings, and exits. There is no
continuous monitoring, no historical state, no anomaly detection. For
those, point a real observability stack (pganalyze, Datadog, Prometheus +
postgres_exporter) at your database — `scythe inspect` is for the things you
can catch with a single catalog snapshot.

Also not implemented (by `scythe inspect` specifically):

- **Slow-query analysis** (`pg_stat_statements`) and exact bloat measurement
  (`pgstattuple`). SC-INS15 and SC-INS25 read `pg_stat_user_indexes` and
  `pg_stat_user_tables`, which is as far as statistics-based checks go today.

:::note[Schema drift shipped, but in `scythe check`, not here]
Schema drift (declared `scythe.toml` catalog vs. live database) is implemented as of v0.14.0, as
`SC-DRF01`–`SC-DRF13` under [`scythe check --database-url`](/scythe/guide/cli-reference/#schema-drift),
not as a `scythe inspect` check. It reads `pg_catalog` the same way `scythe inspect`'s checks do, but
answers a different question ("does my committed schema still match the database?") than `scythe
inspect` does ("does my live database have an operational problem?").
:::

## Phased roadmap

| Phase | Release | Theme | Engines | Checks |
|---|---|---|---|---|
| **0** | v0.10.0 (shipped) | MVP — three Postgres checks | PG (MySQL stub) | SC-INS01..03 |
| **1** | v0.11.0 (shipped) | Full PG check pack + TOML rule registry + `--explain` + `[inspect]` config | PG | SC-INS04..13 |
| **2** | v0.14.0 (expanded in v0.18.0) | Schema drift — declared catalog vs live | PG | SC-DRF01..13 |
| **3** | shipped | MySQL/MariaDB driver + initial check pack | PG + MySQL/MariaDB | SC-INS-MY01..04 |
| **4** | shipped | Index health, live RLS policy contents, `plpgsql_check`, remaining generic checks (unused index and table bloat read `pg_stat_user_*`) | PG | SC-INS14..27 |

All phases are implemented; phase 2 landed as `scythe check --database-url` rather than as an
`inspect` check (see the note above). Phase 3 shipped with 4 checks, not the 6 originally scoped.
Slow-query analysis via `pg_stat_statements` is not implemented.
