<!--
AI-RULEZ :: GENERATED FILE — DO NOT EDIT
Content-Hash: blake3:8bce2fbb3a4434022fe8aac13402ad244e37a26fbff106a13b35d4350766e929
Source-Hash: blake3:a03c093c6498e78f8d2e8a07657ed2af801adbe72f48015f496fc7f92760b306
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
PostgreSQL (13 checks) and MySQL/MariaDB (4 checks); any other engine has no
`scythe inspect` driver.

```bash
scythe inspect [database_url] [--format <fmt>] [--severity <level>] [--exit-zero]
```

The connection URL resolves in order: positional argument, `$DATABASE_URL`,
`$SCYTHE_DATABASE_URL`, then `[inspect].database_url` in `scythe.toml`.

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

Convert a sqlc project to scythe format.

```bash
scythe migrate [sqlc_config]
```

Reads sqlc config (v1 or v2), converts annotations, generates `scythe.toml`.

## Exit Codes

`check`, `lint`, `audit` and `inspect` separate "your SQL has problems" from "scythe
could not run", because CI needs to tell them apart: a findings failure is the
tool working, while an operational failure means the check never happened and
must not be mistaken for a clean run.

| Code | Meaning |
|------|---------|
| 0 | Success -- no error-severity findings, or `--exit-zero` was passed |
| 1 | Operational failure: unreadable config, unreadable inputs or I/O error |
| 2 | Error-severity findings, including query parse/analysis and unconstructible check targets (`check`, `lint`, `audit`, `inspect`) |

`--exit-zero` collapses 2 to 0. It does not affect 1: an operational failure is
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
scythe migrate sqlc.yaml                 # Migrate from sqlc
```

## Pre-commit Hooks

```yaml
repos:
  - repo: https://github.com/Goldziher/scythe
    rev: v0.21.1
    hooks:
      - id: scythe-fmt
      - id: scythe-lint
      - id: scythe-audit
      - id: scythe-generate
      - id: scythe-check
```

`scythe-inspect` is an opt-in live-database hook. Add it only when the environment
provides a database URL or the config specifies an inspection connection.
