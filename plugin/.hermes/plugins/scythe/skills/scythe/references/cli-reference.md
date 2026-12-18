<!--
AI-RULEZ :: GENERATED FILE — DO NOT EDIT
Content-Hash: blake3:a91c34e0adb705ae8c8d9739ccae9205df897e0096d8235ed72bf0e2f4771e38
Source-Hash: blake3:9ba49bce7c64638b5e4224a03d0767c651841b376485c40558877f61fe735d84
Schema-Version: v1
-->

# CLI Reference

```bash
scythe <command> [options]
```

## Commands

### generate

Generate code from SQL schema and queries.

```bash
scythe generate [--config <path>] [--allow-output-escape] [--validate-output] [--strict]
```

| Flag | Default | Description |
|------|---------|-------------|
| `-c, --config` | `scythe.toml` | Path to config file |
| `--allow-output-escape` | false | Allow a `[[sql.gen]]` `output` directory to resolve outside the project root (`../` traversal or an absolute path). Without it, such a path is rejected before anything is written |
| `--validate-output` | false | Validate each target's generated output with the real compiler/linter for its language (`poly`, `tsc`, `javac`, `kotlinc`, `gofmt`, `ruby`, ...). Exits 2, not 1, if any target fails. Off by default -- it shells out to external toolchains that may not be installed |
| `--strict` | false | Run the `check` query rules over every analyzed query of every `[[sql]]` block before anything is written, and exit 2 if any reports an error-severity finding; nothing is written when it does. Rule severities follow `[lint]` exactly as in `scythe check`. Also settable as `strict = true` under `[scythe]` |

`generate` also fails, with or without `--strict`, when a `$N` or `?` placeholder is not bound to any generated parameter (`UNBOUND_PLACEHOLDER`), or when a placeholder's type nothing determines (`UNRESOLVED_TYPE`, for example `WHERE $1 = $2`); `scythe check` reports both as `SC-PARSE02`. An explicit cast on the placeholder (`$1::text`) fixes either.

### check

Validate SQL without generating code. Runs parsing, analysis, lint rules, and
the provenance rules that compare committed artifacts against the current
schema.

```bash
scythe check [--config <path>] [--database-url <url>] [--format <fmt>] [--output <path>] [--exit-zero]
```

| Flag | Default | Description |
|------|---------|-------------|
| `-c, --config` | `scythe.toml` | Path to config file |
| `--database-url` | none | Verify inferred types and detect schema drift against a live database. PostgreSQL only. Never read from the environment -- `check` cannot start requiring a database just because `DATABASE_URL` is set |
| `--format` | `human` | `human`, `sarif`, `json`, `github`, `junit`, `gitlab`, or `gcc` (see [Output formats](#output-formats)) |
| `-o, --output` | stdout | Write findings to a file |
| `--exit-zero` | false | Exit 0 even when error-severity findings are present |

**Exits 2** -- not 1 -- on error-severity findings. See [Exit Codes](#exit-codes).
`[check] ignore_objects` (globs matched against `schema.name` or the bare name)
leaves live objects out of the drift comparison; `check` prints how many it
matched, and zero means a glob matches nothing.

### lint

Lint SQL files for correctness, performance, and style.

```bash
scythe lint [--config <path>] [--fix] [--dialect <dialect>] [--database-url <url>] [--format <fmt>] [--output <path>] [--exit-zero] [files...]
```

| Flag | Default | Description |
|------|---------|-------------|
| `-c, --config` | `scythe.toml` | Path to config file |
| `--fix` | false | Auto-fix violations where possible |
| `--dialect` | none | SQL dialect for sqruff rules. No default is declared; sqruff resolves it |
| `--database-url` | none | Also run the live-database `inspect` checks (PostgreSQL or MySQL/MariaDB) as part of this `lint` run. Opt-in like `check --database-url` -- never read from `$DATABASE_URL` automatically; falls back to `[inspect].database_url` in `scythe.toml` when omitted |
| `--format` | `human` | `human`, `sarif`, `json`, `github`, `junit`, `gitlab`, or `gcc` (see [Output formats](#output-formats)) |
| `-o, --output` | stdout | Write reporter output to a file |
| `--exit-zero` | false | Exit 0 even when error-severity findings are present |

**Two modes:**

- **With config:** Runs both scythe rules (schema-aware) and sqruff rules.
- **With files and a resolvable first SQL schema in the config:** Runs native schema-aware rules as well as sqruff.
- **With files and no config or first SQL schema:** Runs sqruff without native schema context.

### audit

Scan SQL for security issues: privilege grants, dangerous functions, cartesian
joins, unbounded `LIKE`, `SECURITY DEFINER` misuse, literal passwords, weak
hashes over credential columns, `SELECT *` over PII, session-state mutation.

```bash
scythe audit [--config <path>] [--format <fmt>] [--severity <level>] [--exit-zero] [files...]
```

| Flag | Default | Description |
|------|---------|-------------|
| `-c, --config` | `scythe.toml` | Path to config file |
| `--format` | `human` | `human`, `sarif`, `json`, `github`, `junit`, `gitlab`, or `gcc` (see [Output formats](#output-formats)) |
| `--list-rules` | false | Print the rule catalog (id, name, severity, category) and exit 0; includes the parse rules audit emits, `SC-PARSE01` and `SC-PARSE04` (not `SC-PARSE02`) |
| `--explain <RULE_ID>` | none | Print a rule's description and CWE references, then exit 0; accepts the ids `--list-rules` shows |
| `--explain-locks` | false | Print the lock each DDL statement of the explicit PostgreSQL file(s) takes, what it blocks and whether it rewrites the table, then exit 0; runs no rule, takes no `--format` other than human, `--severity`, `--exit-zero` or `--ignore-suppressions`; exits non-zero and names the file and line of a statement it cannot parse |
| `--severity <LEVEL>` | none | Drop findings below `off`, `warn`, or `error` |
| `--exit-zero` | false | Exit 0 even when error-severity findings are present |
| `-o, --output` | stdout | Write reporter output to a file |
| `--ignore-suppressions` | false | Disable inline `-- scythe-audit: ignore[...]` annotations |
| `--dialect` | from config | Dialect for explicit-file mode |
| `--cluster-scope` | false | Fail closed on cluster-scoped PostgreSQL planned-schema statements; explicit files and pinned PostgreSQL parser helpers required |
| `--pg-version <MAJOR>` | 18 | Grammar version for cluster-scope auditing: 15 or 18 |

### inspect

Check a live database for operational issues: foreign keys without covering
indexes, tables carrying policies while RLS is disabled, duplicate indexes.
PostgreSQL (27 checks) and MySQL/MariaDB (4 checks); any other engine has no
`scythe inspect` driver.

```bash
scythe inspect [database_url] [--format <fmt>] [--severity <level>] [--exit-zero]
```

The connection URL resolves in order: positional argument, `$DATABASE_URL`,
`$SCYTHE_DATABASE_URL`, then `[inspect].database_url` in `scythe.toml`, then (PostgreSQL)
the libpq variables `PGHOST`, `PGPORT`, `PGUSER`, `PGPASSWORD`, `PGDATABASE`, `PGSSLMODE`,
`PGSSLROOTCERT` and `PGCONNECT_TIMEOUT` when `PGHOST` or `PGDATABASE` is set; those variables also fill any keyword a URL leaves
unset, including a URL from `--database-url` or `$DATABASE_URL`. PostgreSQL TLS follows the URL's `sslmode` (`disable`, `allow` (plain text first, TLS if the server rejects it),
`prefer` (default: TLS, plain-text fallback, also after a server error on the encrypted connection),
`require`, `verify-ca`, `verify-full`); `verify-ca` and `verify-full` trust `sslrootcert=<pem>`, else
`$PGSSLROOTCERT`, else `~/.postgresql/root.crt`; `require` verifies the chain too when one of those files exists
(an explicit `sslrootcert` file that is missing is an error, unlike libpq);
`sslrootcert=system` selects the bundled Mozilla web PKI roots, not the operating system store, makes
`sslmode` default to `verify-full` and is an error with any other mode. A failed `allow` or `prefer` retry
reports both attempts' errors. rustls is stricter than OpenSSL: a `CA:TRUE` server certificate and a certificate without a
subject alternative name (`verify-full`) are rejected. A host list made only of Unix sockets never uses TLS; a socket mixed into a
TCP list under `require` or `verify-*` fails closed and the next host is tried. With several hosts the
`prefer` plain-text retry follows the last host's error. `$PGSSLCERT`, `$PGSSLKEY`, `$PGSSLCRL` and `$PGSSLCRLDIR` are an error (unless `sslmode=disable`); `$PGREQUIRESSL=1` means `sslmode=require` when no mode is set; unusable certificates in an `sslrootcert` bundle are skipped. MySQL/MariaDB use rustls: `?require_ssl=true` (with `verify_ca` and `verify_identity`) requests TLS, and without it the connection is plain text.

| Flag | Default | Description |
|------|---------|-------------|
| `--format` | `human` | `human`, `sarif`, `json`, `github`, `junit`, `gitlab`, or `gcc` (see [Output formats](#output-formats)) |
| `--list-checks` | false | Print the check catalog and exit 0 |
| `--explain <CHECK_ID>` | none | Print a check's rationale and remediation, then exit 0 |
| `--severity <LEVEL>` | none | Drop findings below `off`, `warn`, or `error` |
| `--exit-zero` | false | Exit 0 even when error-severity findings are present |
| `-o, --output` | stdout | Write reporter output to a file |
| `-c, --config` | `scythe.toml` | Path to config file |
| `--dialect` | from URL scheme | Engine to target: `postgres`/`postgresql` or `mysql`/`mariadb` |

### snapshot

Write a live PostgreSQL schema as a deterministic DDL file usable as `schema`
input, for objects the migrations cannot rebuild (extensions, tables another
tool creates at run time). Reads the catalog directly; `pg_dump` is not needed.

```bash
scythe snapshot [--database-url <url>] [--schema <name>]... [--exclude-schema <name>]... [--exclude <glob>]... [--comments] [-o <path>] [--check]
```

The URL resolves from `--database-url`, `$DATABASE_URL`, then
`$SCYTHE_DATABASE_URL`, then the libpq variables. Objects matching `[check] ignore_objects` or
`--exclude` are left out, and so are views that read them (with a warning). scythe's own
`scythe_schema_migrations` table is always left out.
Objects are written in dependency order (extensions after the ones they
require; objects that wait for each other are written together, in name order,
with a warning, and what waits for them follows).
Foreign tables are written as ordinary tables. Also written: functions and
procedures, range types, domain
collations and `NOT VALID` constraints, `OWNED BY`, identity options,
partitions (`PARTITION BY` / `PARTITION OF`). A skipped foreign key,
extension, base type, view, invalid index or exclusion constraint is a warning; a table, type, function, index or check constraint that
needs a type, sequence, function or extension that is not selected or is
excluded, or a partition whose parent is not selected, is an error. TLS follows `sslmode` (as `scythe inspect`).
Not written: triggers, rules, policies, grants, ownership, exclusion
constraints, invalid indexes, storage parameters, base types.

| Flag | Default | Description |
|------|---------|-------------|
| `--schema` | every user schema | Schema to include (repeatable); an unknown schema is an error |
| `--exclude-schema` | none | Schema to leave out by exact name (repeatable) |
| `--exclude` | none | Object-name glob to leave out (repeatable) |
| `--comments` | false | Also write `COMMENT ON` statements |
| `-o, --output` | stdout | Write the DDL to a file |
| `--check` | false | Compare with the `--output` file (line endings ignored) instead of writing; exit 2 when stale, showing the first differing line |
| `-c, --config` | `scythe.toml` if present | Read `[check] ignore_objects` |

### fmt

Format SQL files using sqruff.

```bash
scythe fmt [--config <path>] [--check] [--diff] [--dialect <dialect>] [--exclude <glob>]... [files...]
```

| Flag | Default | Description |
|------|---------|-------------|
| `--check` | false | Report unformatted files; exit 1 |
| `--diff` | false | Show unified diff of changes |
| `--dialect` | none | SQL dialect for formatting rules. No default is declared; sqruff resolves it |
| `--exclude <GLOB>` | none | Leave files matching the glob untouched; repeatable, adds to `[fmt] exclude`. Resolved relative to the config file's directory. Applies to files named on the command line as well as config-resolved ones |

### Output formats

`check`, `lint`, `audit` and `inspect` share one set of reporters, selected with `--format`:

| Format | Output |
|--------|--------|
| `human` | Grouped text (default) |
| `sarif` | SARIF 2.1.0 for GitHub code scanning |
| `json` | Flat JSON array of findings |
| `github` | GitHub Actions workflow commands (`::error file=...,line=...,title=RULE::message`), shown as inline pull-request annotations without a SARIF upload |
| `junit` | JUnit XML: one `<testsuite>` per file, one `<testcase>` per finding. Errors are `<failure>`, warnings are `<skipped message="warning: ...">`. A run with no findings emits one passing `scythe` test case, so test reports never see an empty file |
| `gitlab` | GitLab Code Quality JSON (`artifacts:reports:codequality`); errors are `major`, warnings `minor`. The fingerprint does not include the position, so it survives edits that only move a finding |
| `gcc` (alias `compact`) | `file:line:col: severity: message [RULE]`, one line per finding, for editors and `errorformat` |

`github`, `junit`, `gitlab` and `gcc` print paths relative to the working directory, so run `scythe`
from the repository root in CI for annotations to land on the right file. GitHub displays at most
10 error and 10 warning annotations per step (50 per job); the rest stay in the step log.

A finding without a line is reported at line 1 (column 1); a finding without a file (every `inspect`
finding) is attributed to `<unknown>`, and `github` emits it as a run-level annotation.

### migrate

Apply and track database migrations (PostgreSQL, MySQL/MariaDB, SQLite), or convert a sqlc project.

```bash
scythe migrate apply [--dry-run] [--audit] [--allow-out-of-order]  # Run pending files
scythe migrate status [--format json] [--check]  # applied / baselined / pending / changed / missing; --check exits 3 on drift
scythe migrate baseline [VERSION]       # Record files as applied without running them
scythe migrate baseline --from node-pg-migrate[=schema.table] [--if-exists]  # Import node-pg-migrate's history (PostgreSQL); --if-exists exits 0 when its table is missing
scythe migrate verify [--allow-out-of-order]  # Checksums of applied files vs files on disk
scythe migrate [sqlc_config]            # Convert a sqlc project (v1 or v2)
```

Runner flags: `-c, --config`, `--name` (`[[sql]]` block), `--database-url`, `--table` (default `scythe_schema_migrations`), `--lock-timeout` (seconds, default 30). Migrations are the block's `schema` files; the file name is the version. `--audit` runs `scythe audit` over the pending files first and refuses on error-severity findings. A pending file that sorts before the latest applied one is refused unless `--allow-out-of-order`. Exit 2 when an applied file changed or went missing, a file is out of order or the audit refuses; `baseline --from` also exits 2 for a recorded name without a file, a gap in the history (`--allow-out-of-order` accepts the gap, but the gap files stay pending, so `apply` and `verify` need the flag too), a changed applied file or two files with one name once `.up.sql` / `.sql` is dropped (a recorded name without a file has no override: use `baseline <version>`; stop the other tool while importing; a recorded name matches the file whose name minus `.up.sql`, else `.sql`, equals it; `--from` is refused on MySQL and SQLite with exit 1; `--dry-run` refuses a gap too); `status --check` exits 3 when a file is pending or changed or a recorded version has no file; exit 1 for a failed migration. PostgreSQL TLS follows `sslmode` and `sslrootcert`. MySQL files always run statement by statement (DDL commits implicitly).

## Exit Codes

`check`, `lint`, `audit`, `inspect`, `snapshot --check` and `migrate` separate "your SQL has problems" from "scythe
could not run", because CI needs to tell them apart: a findings failure is the
tool working, while an operational failure means the check never happened and
must not be mistaken for a clean run.

| Code | Meaning |
|------|---------|
| 0 | Success -- no error-severity findings, or `--exit-zero` was passed |
| 1 | Operational failure: unreadable config, unreadable inputs or I/O error |
| 2 | Error-severity findings, including query parse/analysis and unconstructible check targets (`check`, `lint`, `audit`, `inspect`); a stale file under `snapshot --check`; applied-migration drift, out-of-order file, `--audit` findings or a refused `baseline --from` (`migrate`: a missing file, a gap or a duplicate name; an engine other than PostgreSQL exits 1) |
| 3 | `migrate status --check` found a pending or changed file or a recorded version without a file |

`--exit-zero` collapses 2 to 0 for `check`, `lint`, `audit` and `inspect`; `snapshot` and `migrate` have no such flag, so a stale `snapshot --check` always exits 2. It does not affect 1: an operational failure is
still a failure.

## Examples

```bash
scythe generate                          # Generate with default config
scythe generate --config my-project.toml # Custom config path
scythe check                             # Validate SQL
scythe check --database-url "$DB_URL"    # Also verify types and detect schema drift
scythe lint --fix                        # Lint with auto-fix
scythe lint --dialect postgres sql/*.sql # Lint specific files
scythe audit --format sarif -o audit.sarif  # Security scan for CI
scythe audit --explain SC-SEC01          # Why a rule exists, and its CWE refs
scythe inspect "$DB_URL"                 # Operational health of a live database
scythe fmt --check                       # CI formatting check
scythe fmt --diff                        # Preview formatting changes
scythe migrate apply --dry-run           # Preview pending migrations
scythe migrate verify                    # Detect edited applied migrations
scythe migrate sqlc.yaml                 # Migrate from sqlc
```

## Pre-commit Hooks

```yaml
repos:
  - repo: https://github.com/Goldziher/scythe
    rev: v0.22.2
    hooks:
      - id: scythe-fmt
      - id: scythe-lint
      - id: scythe-audit
      - id: scythe-generate
      - id: scythe-check
```

`scythe-inspect` is an opt-in live-database hook. Add it only when the environment
provides a database URL or the config specifies an inspection connection.
