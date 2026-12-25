---
title: CLI Reference
description: All scythe commands, flags, and exit codes.
---

```bash
scythe <command> [options]
```

## Commands

### generate

Generate code from SQL schema and queries.

```bash
scythe generate [--config <path>] [--allow-output-escape] [--validate-output] [--strict] [--check]
```

| Flag | Default | Description |
|------|---------|-------------|
| `-c, --config` | `scythe.toml` | Path to config file |
| `--allow-output-escape` | false | Allow a `[[sql.gen]]` `output` directory to resolve outside the project root (via `../` traversal or an absolute path). Without it, such a path is rejected before anything is written |
| `--validate-output` | false | Validate each target's generated output with the real compiler/linter for its language (`poly`, `tsc`, `javac`, `kotlinc`, `gofmt`, `ruby`, ...), reporting per target whether it was validated, skipped (no validator for that language, or the tool it needs is not installed), or failed. Exits 2, not 1, if any target fails. Off by default because it shells out to external toolchains that may not be installed |
| `--strict` | false | Run the `check` query rules over every analyzed query of every `[[sql]]` block before anything is written, and exit 2 if any reports an error-severity finding. Nothing is written when it does. Rule severities follow `[lint]` in `scythe.toml`, exactly as in `scythe check`. Also settable as `strict = true` under `[scythe]` |
| `--check` | false | Generate exactly as `generate` does but write nothing: compare every output file with what generation would write, print each stale or missing path to stderr, one per line, and exit 2 if any differs (0 if all match). Cannot be combined with `--validate-output` |

Reads the config, parses schema and queries, runs type inference, and writes generated code to the configured output directory. If `scythe.toml` is not found, the command exits with an error.

#### Unbound placeholders

`generate` fails, with or without `--strict`, when a `$N` or `?` placeholder in a query is not bound
to any generated parameter. The generated function would otherwise omit a parameter the SQL still
references and fail at runtime with a bind-count mismatch. The error (`UNBOUND_PLACEHOLDER`) names
the query and the placeholder; an explicit cast directly on the placeholder (`$1::text`) puts it in
a position scythe can bind.

A placeholder whose type nothing in the query determines (for example `WHERE $1 = $2`) fails with
`UNRESOLVED_TYPE`, naming the query and the parameter and suggesting the cast to add. `scythe check`
reports the same errors as analysis failures (`SC-PARSE02`).

#### `--check`

`--check` lets CI fail when committed generated code is out of date, without regenerating it in the
working tree:

```bash
scythe generate --check
```

It runs the full generation with the same config, `[[sql]]` blocks, `[[sql.gen]]` targets and file
headers as `generate`, then compares each file's content with the file on disk instead of writing it.
A file that is missing or differs is printed to stderr, one path per line, and the exit code is 2
(exit 1 stays reserved for an operational failure). A generated file that `per_file` layout would
remove is reported the same way. With `--strict`, the query rules run first and their findings fail
the run as usual.

#### `--strict`

`--strict` makes `generate` run the query rules of `scythe check` (the lint rules over each analyzed
query), so CI that only runs `generate` cannot ship a query those rules reject. It does not run the
catalog rules or the provenance verification that `scythe check` also performs:

```bash
scythe generate --strict
```

```toml
[scythe]
version = "1"
strict = true
```

Every `[[sql]]` block is analyzed and checked before any output is written, and the findings of all
blocks are reported together. Only error-severity findings fail the run, and the exit code is 2,
the code `scythe check` uses for findings (exit 1 stays reserved for an operational failure). Set a
rule's severity under `[lint.rules]` to choose what counts, for example `"SC-S01" = "warn"` to allow
an `UPDATE` without `WHERE`. A [`-- @variants`](/guide/annotations/#variants) query is checked on every
combination, and a finding only some combinations produce names the combination.

### check

Validate SQL without generating code. Runs parsing, analysis, and lint rules, plus provenance
verification of already-generated artifacts against the current schema (see below). With
`--database-url`, it also verifies inferred types and checks for schema drift against a live
database.

```bash
scythe check [--config <path>] [--database-url <url>] [--format <format>] [--output <path>] [--exit-zero]
```

| Flag | Default | Description |
|------|---------|-------------|
| `-c, --config` | `scythe.toml` | Path to config file |
| `--database-url` | none | Verify inferred types and detect schema drift against a live PostgreSQL database |
| `--format` | `human` | Output format: `human`, `sarif`, `json`, `github`, `junit`, `gitlab`, or `gcc` (see [Output formats](#output-formats)) |
| `-o, --output` | stdout | Write findings to a file |
| `--exit-zero` | false | Exit 0 even if error-severity findings are present (advisory CI gate) |

Exits with code 2 when any error-severity finding is present (unless `--exit-zero` is set), and 1
only on operational failure — an unreadable config, unparseable SQL, or an I/O error. Warnings never
affect the exit code. The split lets CI distinguish "your schema drifted" from "your config is
missing"; before 0.14.0 both exited 1. Same convention as `scythe audit` and `scythe inspect`.

Fragments and variants: an unknown fragment or a bad `-- @include` in a query is an `SC-PARSE01`
finding and the rest of the file is still checked. A fragment definition that cannot be used (a
duplicate, a cycle, an unclosed body) is one `SC-PARSE01` finding for its `[[sql]]` block, whose queries
are then skipped; the other blocks and the report (`--output`) are unaffected. The query rules run on
every combination of a `-- @variants` query, naming the combination when only some produce a finding. See
[@fragment and @include](/guide/annotations/#fragment-and-include).

#### Provenance verification

Every file `scythe generate` writes carries a first-line header recording the schema, queries,
engine, backend, and scythe version it was generated from:

```text
// scythe:provenance v=0.23.0 backend=rust-sqlx engine=postgresql schema=sch1:ebbab3de0c9715b8 queries=q1:4f39acbf854efd81
```

The comment marker matches the target language (`#` for Python, Ruby, and Elixir; `//` for
everything else). `scythe check` re-derives the same five values from the current `scythe.toml`,
schema and queries, and reports a mismatch as an `SC-PRV*` finding. Unlike [`--database-url`](#verifying-against-a-live-database)
verification below, this needs no database and no toolchain for the target language — it reads the
committed artifact and compares five strings, so it runs on every `scythe check` invocation with no
extra flag.

The `schema=` field is a fingerprint — `sch1:` followed by 16 hex characters (the leading 8 bytes of
a SHA-256 digest over a canonical, sorted rendering of the catalog). It changes if and only if the
schema's *shape* changes: table and column names, column order, types, nullability, primary-key
flags, and enum/composite values and field order. It is reformat-invariant (whitespace, comments,
and statement order in the DDL do not affect it) and deliberately excludes column `DEFAULT`
expressions and scythe's own version.

The `queries=` field is the same idea applied to the query set — `q1:` followed by 16 hex
characters, over a canonical rendering of the *analyzed* queries: each query's name and return kind,
its parameters' names and resolved types in positional order, and its result columns' names, types
and nullability in positional order. Analyzed rather than textual, so reformatting a `.sql` file or
editing its comments produces no drift, while anything that would change generated code does.
Schema drift and query drift are reported as separate findings (`SC-PRV01` and `SC-PRV08`), so a
failure tells you which of the two moved.

:::note[Scope]
Provenance answers "was this file generated from the current schema and the current queries?" —
nothing more. It compares fingerprints, not generated code, so a change that affects output through
neither the catalog nor the analyzed query shape (a backend template change within one scythe
version, say) is outside its reach. Where a full toolchain is available, `scythe generate` followed
by `git status` still answers the stronger question by actually regenerating and diffing; provenance
verification exists for the CI/review path where running the full generator on every check is too
expensive or the toolchain (database drivers, per-language compilers) is unavailable.

An artifact generated by scythe 0.14.0 or earlier carries no `queries=` field. That is not reported
as a malformed header (`SC-PRV06`) or as drift (`SC-PRV08`) — the check is simply skipped until the
file is next regenerated.
:::

| Rule | Default | Fires when |
|------|---------|-----------|
| `SC-PRV01` | Error | The artifact's embedded schema fingerprint differs from the current schema |
| `SC-PRV02` | Warn | The artifact was generated by a different scythe version than the one running |
| `SC-PRV03` | Error | The artifact was generated by a different backend than this target now configures |
| `SC-PRV04` | Error | The artifact was generated for a different engine than this target now configures |
| `SC-PRV05` | Warn | The artifact carries no provenance header at all (predates provenance tracking, or was never scythe-managed) |
| `SC-PRV06` | Warn | A provenance header is present but is missing one or more fields (hand-edited or truncated write) |
| `SC-PRV07` | Warn | The target could not be verified: its backend/engine pair does not construct, or its artifact could not be read for a reason other than not existing |
| `SC-PRV08` | Error | The artifact's embedded query fingerprint differs from the current query set, or a generated per-file module that no query file maps to |
| `SC-PRV09` | Error | A `[[sql.gen]]` target could not be constructed -- the same checks `scythe generate` performs before writing anything (unresolvable target, backend/engine that will not build, manifest override or options that fail to apply, output path escaping the project root) |
| `SC-PRV10` | Error | A query file has content but produced zero `-- name:` / `-- @name` query blocks and is not a fragment library (a file of `-- @fragment` definitions, blank lines and plain comments) -- nothing in it was checked |
| `SC-PRV11` | Error | The artifact was generated with different `[[sql.gen]]` options (derive list, serde flag, `row_type`, naming case, ...) or manifest overlay contents than this target now configures |

`SC-PRV02` defaults to `Warn`, not `Error`: a scythe release is not a defect in your project, and
defaulting it to `Error` would fail every consumer's CI the day they bump scythe, before they have
had a chance to regenerate. A missing output file (the common case in a fresh checkout, since the
default `.gitignore` excludes `**/generated/`) produces no finding at all — not even `SC-PRV07`.

`SC-PRV*` severities are configurable through the same `[lint]` table as every other rule:

```toml
[lint.rules]
"SC-PRV02" = "error"   # fail CI on any scythe version drift, not just schema/backend/engine drift

[lint.categories]
provenance = "off"      # skip provenance verification entirely
```

The `SC-PRV*` rules are excluded from `scythe lint` and `scythe audit --list-rules`: they compare a
generated file against the current build, which neither command has the context to do. They only
ever appear in `scythe check` output. See the [full rule catalog](/scythe/reference/lint-rules/) for
every provenance and drift rule.

#### Verifying against a live database

Type inference is static: scythe derives the row type from the schema DDL and
the query, without ever asking a database. `--database-url` adds a second
opinion. Each query is prepared server-side — prepared, never executed, so it
is safe against production — and the result columns and parameters the server
reports are compared against what was inferred.

```bash
scythe check --database-url postgres://user:pass@localhost/mydb
```

This catches a misparsed projection, a wrongly mapped catalog type, a
parameter count or type mismatch, and a query the parser accepted but the
server rejects — including schema drift, where the DDL declares a table that
was never migrated.

| Rule | Fires when |
|------|-----------|
| `SC-VER01` | The database rejected the query |
| `SC-VER02` | Result column count differs from inference |
| `SC-VER03` | A result column's type differs from inference |
| `SC-VER04` | Parameter count differs from inference |
| `SC-VER05` | A parameter's type differs from inference (array element nullability is not compared) |

Type comparison is deliberately permissive within a family — integer widths
against each other, float widths against each other, enum against string,
and an inferred `string` against a more specific type the server reports
(`uuid`, `json`, `inet`). Static inference cannot always recover the exact
width the server picks, and flagging those would bury the real mismatches.
`decimal` is held to exact equality against the float widths, and `uuid`,
`json`, and `inet` are held to exact equality against each other — these are
different types, not width variants, so a mismatch there is exactly the
wrongly-mapped catalog type this check exists to catch.

:::note
This cannot verify **nullability**. The server's describe response carries
type OIDs but no nullability information, and nullability is the part that
matters most — outer joins and aggregates over empty sets are where inference
is hardest. Verification covers the half the server knows about; the other
half remains scythe's own analysis.
:::

##### Schema drift

`--database-url` also compares the committed DDL against the live database's catalog directly —
closing exactly the nullability gap noted above by reading `pg_attribute.attnotnull`, which
preparing a statement can never report. Findings are `SC-DRF*`:

| Rule | Default | Fires when |
|------|---------|-----------|
| `SC-DRF01` | Error | A table declared in the DDL does not exist in the live database |
| `SC-DRF02` | Warn | A table exists in the live database but is not declared in the DDL |
| `SC-DRF03` | Error | A column declared in the DDL does not exist on the live table |
| `SC-DRF04` | Error | A column exists on the live table but is not declared in the DDL |
| `SC-DRF05` | Error | A column's DDL type does not match the type the live database reports |
| `SC-DRF06` | Error | A column's DDL nullability does not match the live database |
| `SC-DRF07` | Error | An enum type's DDL value set does not match the live database |

`SC-DRF02` defaults to `Warn`, not `Error`: every real database carries objects the committed DDL
never declares — a migration ledger (`schema_migrations`, `_sqlx_migrations`), extension
bookkeeping, a colleague's scratch table. Defaulting it to `Error` would fail the first run against
a production database and teach users to never pass `--database-url`. Every other rule describes the
DDL promising something the database does not deliver, which breaks generated code, so it errors.
scythe's own migration history table (`scythe_schema_migrations`, in any schema) is never reported; a history table
with another name (`migrate --table`) needs an `ignore_objects` entry. A table that a `schema_external` file declares counts as declared, so it is reported by `SC-DRF01` as missing when the live database lacks it; list it in `ignore_objects` if the database does not always have it.

Configure drift severities the same way as provenance:

```toml
[lint.rules]
"SC-DRF02" = "error"   # fail CI on any undeclared table, not just missing ones

[lint.categories]
drift = "off"           # skip drift checking entirely
```

In a database shared with other tools, exclude the objects the project does not own with
`[check] ignore_objects`, a list of globs matched against `schema.name` or the bare `name`:

```toml
[check]
ignore_objects = ["other_tool_*", "queue.*"]
```

Ignored objects are removed from both the DDL and the live schema before any rule runs, and
`scythe check` prints how many live objects the globs matched. See
[Configuration](/scythe/guide/configuration/#check).

Like `SC-VER*` and `SC-PRV*`, `SC-DRF*` findings only ever come from `scythe check --database-url` —
they are absent from `scythe lint` and `scythe audit --list-rules`, which have no live connection to
compare against.

The flag is opt-in and the URL is never read from the environment, so
`scythe check` cannot start requiring a database just because `DATABASE_URL`
happens to be set. Generation never needs a database at all. A natural fit is
to generate without one and verify in the CI job that has a real database.

`--database-url` is PostgreSQL only, for both halves: type verification needs the extended query
protocol's describe step, and drift detection reads `pg_catalog` directly through `tokio-postgres`.
A block configured for another engine is skipped with a warning rather than failing the run, so
`--database-url` stays harmless in a mixed-engine config.

### lint

Lint SQL files for correctness, performance, and style.

```bash
scythe lint [--config <path>] [--fix] [--dialect <dialect>] [--format <format>] [--output <path>] [--exit-zero] [files...]
```

| Flag | Default | Description |
|------|---------|-------------|
| `-c, --config` | `scythe.toml` | Path to config file |
| `--fix` | false | Auto-fix violations where possible |
| `--dialect` | (none) | SQL dialect for sqruff rules. If omitted: with a config file, each `[[sql]]` block uses its own `engine` (mapped to its sqruff dialect); with explicit files, scythe falls back to the first `[[sql]].engine` in the config. Falls back to `ansi` if no config resolves a dialect |
| `--format` | `human` | Output format: `human`, `sarif`, `json`, `github`, `junit`, `gitlab`, or `gcc` (see [Output formats](#output-formats)) |
| `-o, --output <PATH>` | (stdout) | Write reporter output to a file instead of stdout |
| `--exit-zero` | false | Exit 0 even if error-severity findings are present |
| `files...` | (from config) | SQL files to lint directly |

**Two modes:**

- **With config:** Runs both scythe rules (schema-aware) and sqruff rules. Each `[[sql]]` block is linted with its own engine's sqruff dialect, unless `--dialect` overrides it for all blocks.
- **With files:** Runs sqruff rules only (no schema context), using `--dialect` or the first `[[sql]].engine` in the config.

### fmt

Format SQL files using sqruff.

```bash
scythe fmt [--config <path>] [--check] [--diff] [--dialect <dialect>] [--exclude <glob>]... [files...]
```

| Flag | Default | Description |
|------|---------|-------------|
| `-c, --config` | `scythe.toml` | Path to config file |
| `--check` | false | Report files needing formatting; exit 1 if any |
| `--diff` | false | Show unified diff of changes |
| `--dialect` | (none) | SQL dialect for formatting rules. If omitted, scythe falls back to the first `[[sql]].engine` in the config (mapped to its sqruff dialect), then to `ansi` if no config resolves one |
| `--exclude <GLOB>` | (none) | Leave files matching the glob untouched; repeatable, adds to `[fmt] exclude`. Resolved relative to the config file's directory. Applies to files named on the command line as well as config-resolved ones |
| `files...` | (from config) | SQL files to format directly |

### Output formats

`check`, `lint`, `audit` and `inspect` share one set of reporters, selected with `--format`:

| Format | Output |
|--------|--------|
| `human` | Grouped text (default) |
| `sarif` | SARIF 2.1.0 for GitHub code scanning |
| `json` | Flat JSON array of findings |
| `github` | GitHub Actions workflow commands (`::error file=...,line=...,title=RULE::message`), shown as inline pull-request annotations without a SARIF upload |
| `junit` | JUnit XML: one `<testsuite>` per file, one `<testcase>` per finding, named `RULE [query] line:col`. Errors are `<failure>`, warnings are `<skipped message="warning: ...">`. A run with no findings emits one passing `scythe` test case, so test reports never see an empty file |
| `gitlab` | GitLab Code Quality JSON (`artifacts:reports:codequality`); errors are `major`, warnings `minor`. The fingerprint hashes the path, rule, query name and message (not the position), so it survives edits that only move a finding, and is stable across runs and machines |
| `gcc` (alias `compact`) | `file:line:col: severity: message [RULE]`, one line per finding, for editors and `errorformat` |

`github`, `junit`, `gitlab` and `gcc` report file paths relative to the working directory: an absolute
path beneath it is shortened and a leading `./` is dropped. CI annotations only land on the right file
when the paths match the repository, so run `scythe` from the repository root. GitHub displays at most
10 error and 10 warning annotations per step (50 per job); further findings stay in the step log only.

Findings that carry no line (some lint and audit findings) are reported at line 1, column 1 of their
file. Findings that carry no file (every `inspect` finding) are attributed to `<unknown>`; `github`
omits the location and emits a run-level annotation instead. `github` escapes `%`, `\r` and `\n` in
the message, and also `:` and `,` in property values, as the workflow-command syntax requires.

### migrate

Apply and track database migrations, or convert a sqlc project.

```bash
scythe migrate apply [OPTIONS]
scythe migrate status [OPTIONS]
scythe migrate baseline [OPTIONS] [VERSION | --from <TOOL[=TABLE]>]
scythe migrate verify [OPTIONS]
scythe migrate [sqlc_config]
```

The runner subcommands work on the `schema` files of one `[[sql]]` block, in the order the other commands read them. PostgreSQL, MySQL/MariaDB and SQLite. See the [Migrations guide](/scythe/guide/migrations/) for the history table, transactions and locking.

| Flag | Default | Description |
|------|---------|-------------|
| `-c, --config` | `scythe.toml` | Path to config file |
| `--name <NAME>` | (the only block) | `[[sql]]` block to use; required when the config has several |
| `--database-url <URL>` | (from env) | Falls back to `$DATABASE_URL`, then `$SCYTHE_DATABASE_URL`, then `[inspect].database_url`, then the libpq variables (PostgreSQL) |
| `--table <NAME>` | `scythe_schema_migrations` | History table, optionally schema-qualified |
| `--lock-timeout <SECS>` | `30` | How long to wait for the lock held by another runner |
| `--dry-run` | false | `apply` and `baseline` only: print the plan, change nothing |
| `--audit` | false | `apply` only: run `scythe audit` over the pending files first and exit 2 on error-severity findings |
| `--allow-out-of-order` | false | `apply` and `verify`: accept a pending file that sorts before the latest applied one; `baseline --from`: accept a gap in the imported history (the gap files stay pending, so `apply` and `verify` need the flag too) |
| `--format <FORMAT>` | `human` | `status` only: `human` or `json` |
| `--check` | false | `status` only: after printing, exit 3 when a file is pending or changed or a recorded version has no file |
| `--from <TOOL[=TABLE]>` | (none) | `baseline` only, PostgreSQL only: import another tool's history (`node-pg-migrate`, or `node-pg-migrate=schema.table` for a table other than `pgmigrations`); a recorded name matches the file whose name minus `.up.sql` (or else `.sql`) equals it; cannot be combined with `VERSION`; `--dry-run` reads without the lock and refuses a gap too; stop the other tool first, its lock is not honoured; the history relation must be a table |
| `--if-exists` | false | `baseline --from` only: when the other tool's history table does not exist (it never ran against this database), print a notice and exit 0 without recording anything or creating the history table; without it a missing table exits 1 |
| `VERSION` | (every pending file) | `baseline` only: last migration file name to record |

- `apply` runs pending files; `status` lists each file as applied, baselined, pending, changed or missing; `baseline` records files as applied without running them; `verify` compares recorded checksums with the files.
- Exit 2 when an applied file changed (`apply`, `baseline`, `verify`), has no file any more (`verify`), a pending file sorts before the latest applied one (`apply`, `verify`) or `apply --audit` finds errors; `baseline --from` also exits 2 for a recorded name without a file, a gap in the imported history or two files with one name once `.up.sql` / `.sql` is dropped; for a recorded name whose file was deleted or squashed away, record the files that exist with `baseline <version>` instead. `status --check` exits 3 when the files and the history differ. A failed migration exits 1.
- PostgreSQL connections follow `sslmode` and `sslrootcert` (see [PostgreSQL TLS](#postgresql-tls)); with no URL from any source, `PGHOST` or `PGDATABASE` selects the libpq variables.

`scythe migrate [sqlc_config]` (default `sqlc.yaml`, v1 or v2) converts query annotations from sqlc format to scythe format and generates a `scythe.toml`.

### audit

Run security rules over SQL schema and queries. Emits findings in any of the [output formats](#output-formats). See the [Audit guide](/scythe/guide/audit/) for the full rule catalog and CI integration recipes.

```bash
scythe audit [OPTIONS] [files...]
```

| Flag | Default | Description |
|------|---------|-------------|
| `-c, --config` | `scythe.toml` | Path to config file |
| `--format` | `human` | Output format: `human`, `sarif`, `json`, `github`, `junit`, `gitlab`, or `gcc` (see [Output formats](#output-formats)) |
| `--list-rules` | false | Print the rule catalog (id, name, severity, category) and exit 0. Besides the default rules it lists the parse rules audit emits, `SC-PARSE01` and `SC-PARSE04` (not `SC-PARSE02`) |
| `--explain <RULE_ID>` | -- | Print the description and CWE refs for a rule by id, then exit 0. Accepts the ids `--list-rules` shows |
| `--explain-locks` | false | Print the lock each DDL statement of the explicit PostgreSQL file(s) takes, what it blocks and whether it rewrites the table, then exit 0 (see [Reading the lock of a statement](/scythe/guide/audit/#reading-the-lock-of-a-statement)). Runs no rule; text only, so it conflicts with `--list-rules`, `--explain`, `--cluster-scope`, `--severity`, `--exit-zero` and `--ignore-suppressions`, and rejects a `--format` other than `human`. A statement the parser rejects is named on standard error with its file and line and the exit status is non-zero |
| `--severity <LEVEL>` | -- | Drop findings below this severity (`off`, `warn`, `error`) |
| `--exit-zero` | false | Exit 0 even if error-severity findings are present (advisory CI gate) |
| `-o, --output <PATH>` | (stdout) | Write reporter output to a file instead of stdout |
| `--ignore-suppressions` | false | Disable inline `-- scythe-audit: ignore[...]` annotations |
| `--cluster-scope` | false | Fail-closed cluster-scope gate for planned-schema files; requires explicit file arguments and the pinned parser helpers |
| `--pg-version <MAJOR>` | `18` | PostgreSQL grammar for `--cluster-scope`: `15` or `18` |
| `--dialect <DIALECT>` | `postgres` | SQL dialect for explicit-file mode (`postgres`, `mysql`, `sqlite`, `mssql`, `oracle`, `snowflake`) |
| `files...` | (from config) | SQL files to audit directly |

Exits with code 2 when any error-severity finding is present (unless `--exit-zero` is set); that includes `SC-PARSE04` when `[lint.rules]` sets it to `error` (an inline `ignore[SC-PARSE04]` removes it unless `--ignore-suppressions` is set). A statement the parser could not read (`SC-PARSE01`) exits 1. This is distinct from `scythe lint` exit code 1 so CI can tell apart lint failures from security failures.

With `--cluster-scope`, findings are never suppressed: the command exits 2 on any finding regardless of `--severity` or `--exit-zero`, because a parse gap or unresolved dynamic SQL must not pass a migration gate. See the [cluster-scope gate](/scythe/guide/audit/#cluster-scope-gate).

### inspect

Connect to a live database and run operational health checks — missing FK indexes, disabled RLS with policies, duplicate indexes. Supports PostgreSQL (27 checks) and MySQL/MariaDB (4 checks). Emits findings in the same [output formats](#output-formats) as `scythe audit`. See the [Inspect guide](/scythe/guide/inspect/) for the full check catalog and CI integration recipes.

```bash
scythe inspect [OPTIONS] [DATABASE_URL]
```

| Flag | Default | Description |
|------|---------|-------------|
| `DATABASE_URL` | (from env) | Positional connection URL. Falls back to `$DATABASE_URL`, then `$SCYTHE_DATABASE_URL`, then `[inspect].database_url`, then the libpq variables (PostgreSQL) |
| `--format` | `human` | Output format: `human`, `sarif`, `json`, `github`, `junit`, `gitlab`, or `gcc` (see [Output formats](#output-formats)) |
| `--list-checks` | false | Print the check catalog (id, name, severity, description) and exit 0 |
| `--severity <LEVEL>` | -- | Drop findings below this severity (`off`, `warn`, `error`) |
| `--exit-zero` | false | Exit 0 even if error-severity findings are present (advisory CI gate) |
| `-o, --output <PATH>` | (stdout) | Write reporter output to a file instead of stdout |
| `--explain <CHECK_ID>` | -- | Print full rationale and remediation for a single check ID, then exit 0 |
| `-c, --config <PATH>` | `scythe.toml` | Path to config file. Supplies `[inspect].database_url` when no URL is given elsewhere |
| `--dialect <DIALECT>` | (from URL scheme) | Engine override: `postgres`/`postgresql` (27 checks) or `mysql`/`mariadb` (4 checks) |

Exits with code 2 when any error-severity finding is present (unless `--exit-zero` is set). Same convention as `scythe audit`.

### snapshot

Write a live PostgreSQL schema as a deterministic DDL file that can be listed in `schema = [...]`, or in `schema_external = [...]` when the project uses `scythe migrate`, so that `migrate` never applies it. It is for the objects a project's migrations cannot rebuild: extensions, tables another tool creates at run time, objects infrastructure code creates. The catalog is read directly, so `pg_dump` is not needed, and the output is built for scythe's own schema reader: replaying it gives the catalog the database has.

```bash
scythe snapshot --database-url postgres://user:pass@host/db --schema public -o schema/external.sql
scythe snapshot --database-url "$DATABASE_URL" --schema public -o schema/external.sql --check
```

| Flag | Default | Description |
|------|---------|-------------|
| `--database-url <URL>` | (from env) | Connection URL. Falls back to `$DATABASE_URL`, then `$SCYTHE_DATABASE_URL`, then the libpq variables |
| `--schema <SCHEMA>` | every schema a user can own | Schema to include; repeat for several. A schema the database does not have is an error |
| `--exclude-schema <SCHEMA>` | -- | Schema to leave out, by exact name; repeat for several |
| `--exclude <GLOB>` | -- | Objects to leave out, matched against `schema.name` or the bare `name`, ignoring case; repeat for several. Added to `[check] ignore_objects` |
| `--comments` | false | Also write `COMMENT ON` statements for tables, views and columns |
| `-o, --output <PATH>` | (stdout) | Write the DDL to a file |
| `--check` | false | Compare the DDL with the `--output` file instead of writing it. Exits 2 when they differ, naming the first differing line; exits 1 when the file does not exist. Requires `--output` |
| `-c, --config <PATH>` | `scythe.toml` when it exists | Path to config file, read for `[check] ignore_objects`. An explicit path must exist |

The file is written in dependency order (one topological order over everything it holds, ties broken by kind and then by name), after `SET check_function_bodies = false;`, so a `CHECK` or `DEFAULT` that calls a function, a type built on another type, a domain over a composite and a function that returns a view's rows all replay in that order. A `LANGUAGE sql` function whose body reads a view replays because function bodies are not checked when the function is created, not because the view is written first. A dependency on an object an extension owns counts as available while the extension itself is written. Extensions are written after the extensions they require.

Objects that wait for each other cannot be ordered. `pg_dump` breaks some of those cycles with shell types; a snapshot does not, so a `DEFAULT` or a domain `CHECK` that calls a function whose signature uses the type, and a range type and its canonical function, are written together, in name order, as soon as nothing else holds them back, with a warning that names the objects that wait for each other. What waits for such a cycle follows it in dependency order.

What is written:

- schemas, and `CREATE EXTENSION` for extensions whose schema is selected;
- enum, domain (with `COLLATE`, defaults, `NOT NULL`, and `NOT VALID` constraints as `ALTER DOMAIN ... ADD CONSTRAINT ... NOT VALID`), composite and range types (the implicit multirange type comes with the range);
- sequences, with `ALTER SEQUENCE ... OWNED BY` for the ones a column owns; the sequence of an identity column is not written, its non-default options are written on the column (`GENERATED ... AS IDENTITY (START WITH ...)`);
- tables (foreign tables as ordinary tables, so scythe can type their columns), with defaults, stored and virtual generated columns, identity columns, column collations that differ from the type's, primary key, unique and check constraints, and foreign keys; partitioned tables as `PARTITION BY` and partitions as `PARTITION OF ... FOR VALUES` (a constraint a partition inherits, `CHECK` included, is not repeated, and neither is an index a partition inherits: the index on the partitioned table is written once);
- functions and procedures with their bodies, views, materialized views and indexes (including the indexes of a materialized view);
- with `--comments`, `COMMENT ON` for tables, views and columns.

What is not written: triggers, rules, policies, grants, ownership, exclusion constraints (each is a warning), indexes that are not valid (each is a warning), storage parameters, event triggers, casts, operators and other objects that do not change what scythe infers from a schema; base types (`CREATE TYPE ... (INPUT = ...)`), which a snapshot cannot write; objects an extension owns (`CREATE EXTENSION` is written instead).

Every name is schema qualified and objects are sorted by name, so the file changes only when the schema does and can be committed and diffed. Run it with `--check` in CI to fail when the database and the committed file drift apart; line endings are ignored in the comparison, and the output shows the first differing line, as expected (database) and actual (file).

The glob syntax and the objects it matches are those of [`[check] ignore_objects`](/scythe/guide/configuration/#check). As for the drift check, scythe's own migration history table (`scythe_schema_migrations`, in any schema) is never written; a history table with another name (`migrate --table`) needs `--exclude`. Each object left out of the file because of what is not selected is reported as a warning on stderr:

- a foreign key to a table that is left out;
- a view that reads a left-out object, and any view that reads that view;
- an extension whose schema is not selected, or that matches an exclude pattern;
- a base type;
- an index that is not valid (for example one left by a failed `CREATE INDEX CONCURRENTLY`);
- an exclusion constraint.

A table, type, function, index or check constraint that needs a type, sequence, function or extension that is not selected or is excluded is an error naming both, because the file could not be replayed without it: the hint names what keeps it out: add `--schema` for its schema, stop excluding the schema, or remove the `--exclude` pattern that matches it. So is a partition whose parent table is not selected, and so is a column of a type that an extension owns when the extension is left out; for an extension, the hint names the extension's schema, to select with `--schema`, or the `--exclude` pattern that matches the extension.

The snapshot reads in one `BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY` transaction with `SET LOCAL search_path = pg_catalog`, so the file is one consistent view of the catalog and does not depend on the role that runs it; the session's own settings are untouched. The connection uses TLS as the URL's `sslmode` asks, as `scythe inspect` does (see [TLS](#postgresql-tls)).

A default `scythe.toml` that cannot be parsed is set aside with a warning when `--config` is not given; an explicit `--config` that cannot be read is an error. A failed connection prints the host, port, database and user; the connection string, which may hold a password, is not printed.

### plan

Print the statements that bring a live PostgreSQL database to the state the schema files declare. See [Plan and apply](/scythe/guide/plan-apply/).

```bash
scythe plan [SCHEMA_FILE]... --shadow-url postgres://user@localhost:5433/postgres --output plan.json
```

| Flag | Default | Description |
|------|---------|-------------|
| `-c, --config <PATH>` | `scythe.toml` | Config whose `schema` globs, `[plan]` and `[inspect].database_url` are used |
| `--name <NAME>` | the only block | `[[sql]]` block to read; not with `SCHEMA_FILE` arguments |
| `--database-url <URL>` | (from env) | Target database |
| `--shadow-url <URL>` | `$SCYTHE_SHADOW_DATABASE_URL` | Server for the shadow database (required) |
| `--shadow-same-server` | false | Allow the target's own server, with a dedicated unprivileged role; not with `--ownership` |
| `--schema <SCHEMA>` | every user schema | Schema to compare; repeat for several |
| `--grants` | false | Also plan privileges |
| `--ownership` | false | Also plan owners |
| `--history-table <TABLE>` | -- | Migration history table to leave alone, `name` or `schema.name`; repeatable. `scythe_schema_migrations` always is |
| `--ignore-object <GLOB>` | -- | Leave alone objects only the database has, by `name` or `schema.name`; repeatable |
| `--format <FORMAT>` | `human` | Print the statements (`human`), the JSON plan (`json`) or the statements with GitHub Actions annotations (`github`) |
| `-o, --output <PATH>` | -- | Also write the JSON plan to a file, for `apply` |

Exits 0 with no changes, 2 when changes are pending or an object cannot be planned, 1 on an error.

### apply

Run a plan of `scythe plan`. The plan file is trusted input: its SQL runs as written, with the rights of the connecting role.

```bash
scythe apply plan.json --allow-destructive
```

| Flag | Default | Description |
|------|---------|-------------|
| `--database-url <URL>` | (from env) | Target database |
| `-c, --config <PATH>` | `scythe.toml` when it exists | Config read for `[inspect].database_url` |
| `--allow-destructive` | false | Run the steps that lose data |
| `--allow-locking` | false | Run the steps that block writes |
| `--allow-security` | false | Run the steps that can widen access |
| `--lock-timeout <SECONDS>` | 10 | Wait for a lock, another apply's included; 0 waits forever |

Exits 0 when applied, 2 when the plan is refused (nothing was changed), 1 on an error.

### MySQL and MariaDB TLS

`inspect`, `schema-diff` and `migrate` connect to MySQL and MariaDB with rustls. TLS is requested in the URL as `mysql_async` parses it: `?require_ssl=true` turns it on, `verify_ca=false` accepts an untrusted certificate chain and `verify_identity=false` skips the host name check (both default to checking). Without `require_ssl` the connection is plain text. A server that does not offer TLS fails a connection that asked for it.

### PostgreSQL TLS

Every command that connects to PostgreSQL (`check --database-url`, `inspect`, `snapshot`, `migrate`, `plan`, `apply`) reads TLS settings from the connection string, a `postgres://` URL or a `host=... dbname=...` key/value string:

| `sslmode` | Behavior |
|-----------|----------|
| `disable` | Plain text only |
| `allow` | Plain text first; retry with TLS only if the server answers the plain connection with an error (a connection that cannot be opened is not retried); the certificate is not checked |
| `prefer` (default) | Try TLS; fall back to plain text if the server refuses it, the TLS handshake fails or the server answers the encrypted connection with an error (for example a `pg_hba.conf` that rejects TLS), as libpq does; the certificate is not checked |
| `require` | TLS only; the certificate is not checked, unless a root certificate file exists (see below), then the chain is verified as in `verify-ca` |
| `verify-ca` | TLS only; the certificate chain must lead to a trusted root |
| `verify-full` | TLS only; the chain must be trusted and the certificate must name the host |

`verify-ca` and `verify-full` trust the root certificates of `sslrootcert=<path>` (a PEM file), else `$PGSSLROOTCERT`, else `~/.postgresql/root.crt`; when none exists the connection fails and names these options. `sslrootcert=system` trusts the bundled Mozilla web PKI roots instead, not the operating system store. `require` verifies the chain, without the host name, when `sslrootcert` or `$PGSSLROOTCERT` names a file or `~/.postgresql/root.crt` exists, and checks nothing otherwise, as libpq does; an explicit `sslrootcert` file that is missing or unreadable is an error naming it (see the differences below); `disable`, `allow` and `prefer` ignore `sslrootcert`. With `sslrootcert=system` and no `sslmode` (in the string or `$PGSSLMODE`) the mode is `verify-full`, as in libpq 16; with any other `sslmode` but `verify-full` it is an error. In a URL, percent-encode the path (`?sslmode=verify-full&sslrootcert=%2Fetc%2Fca.pem`).

A server error on the encrypted connection is retried in plain text under `prefer` only when the TLS handshake had completed, so a server without TLS sees one login attempt, not two. Where a retry does happen (`allow`, `prefer`) the server sees two login attempts, and a lockout or rate limit counts both. When the retry fails too, the error reports both failures, the first attempt first, so a wrong password is not hidden behind a TLS error.

A host list made only of Unix sockets (`host=/var/run/postgresql`) never uses TLS, whatever the `sslmode`. A socket mixed into a TCP list under `require`, `verify-ca` or `verify-full` fails closed and the next host is tried. Under `prefer`, the plain-text retry follows the error of the last host tried. `verify-full` with a `hostaddr` but no `host` fails, as in libpq, because there is no name to verify; an empty host in a list (`host=,db`, `PGHOST=a,,b`) is an error.

The libpq variables `PGHOST`, `PGPORT`, `PGUSER`, `PGPASSWORD`, `PGDATABASE`, `PGSSLMODE`, `PGSSLROOTCERT` and `PGCONNECT_TIMEOUT` are defaults for every keyword the connection string leaves unset; the string wins over them, also for a URL from `--database-url` or `$DATABASE_URL`. When `inspect`, `snapshot` or `migrate` (PostgreSQL) finds no URL in the flag, `$DATABASE_URL`, `$SCYTHE_DATABASE_URL` or `[inspect].database_url`, and `PGHOST` or `PGDATABASE` is set, the connection is built from them alone. `PGDATABASE` without `PGHOST` connects to `localhost` over TCP; libpq would use its default Unix socket. Error messages name the host, port, database and user and do not print the connection string.

Differences from libpq:

- Certificates are checked by rustls and `webpki`, which are stricter than OpenSSL. A self-signed certificate with `CA:TRUE` is rejected as a server certificate even when it is the trusted root (`CaUsedAsEndEntity`): use a separate CA and server certificate. Under `verify-full` a certificate with no subject alternative name is rejected: the common name is not consulted.
- Under `require`, an explicit `sslrootcert` (or `$PGSSLROOTCERT`) file that does not exist fails the connection and names the file; libpq connects without verification there. Only the implicit `~/.postgresql/root.crt` is skipped when absent.
- `~/.postgresql/root.crt` is looked up in `$HOME`, else `$USERPROFILE`, on every platform; libpq on Windows reads `%APPDATA%\postgresql\root.crt`.
- Without `PGHOST` and a `host`, `PGDATABASE` connects to `localhost` over TCP; libpq uses its default Unix socket. Set `PGHOST=/var/run/postgresql` (or the socket directory) to use a socket.
- Client certificates (`sslcert`, `sslkey`), `sslcrl` and `sslpassword` are not supported. Setting `$PGSSLCERT`, `$PGSSLKEY`, `$PGSSLCRL` or `$PGSSLCRLDIR` is an error naming the variable (unless `sslmode=disable`), instead of being ignored. `$PGREQUIRESSL=1` means `sslmode=require` when neither the string nor `$PGSSLMODE` sets a mode.
- A `sslrootcert` bundle may hold certificates rustls cannot use; they are skipped, and the connection fails only when none is usable.

## Exit Codes

| Code | Meaning |
|------|---------|
| 0 | Success |
| 1 | Operational failure (unreadable config, parse error, I/O error), or a `scythe lint` / `scythe fmt --check` failure |
| 2 | Error-severity finding from `scythe audit`, `scythe inspect`, or `scythe check`; a stale file under `scythe snapshot --check`; applied-migration drift, an out-of-order file, `--audit` findings or a refused `baseline --from` from `scythe migrate` (a missing file, a gap or a duplicate name; an engine other than PostgreSQL exits 1); pending changes or an unsupported object from `scythe plan`, or a plan refused by `scythe apply` |
| 3 | `scythe migrate status --check` found a pending or changed file or a recorded version without a file |

`--exit-zero` collapses 2 to 0 for `check`, `lint`, `audit` and `inspect`; `scythe snapshot`, `scythe migrate`, `scythe plan` and `scythe apply` have no such flag.

## Examples

```bash
# Generate code with default config
scythe generate

# Generate code with custom config path
scythe generate --config my-project.toml

# Check SQL validity
scythe check

# Lint with auto-fix
scythe lint --fix

# Lint specific files without a config
scythe lint --dialect postgres sql/*.sql

# Format check in CI
scythe fmt --check

# Preview formatting changes
scythe fmt --diff

# Apply pending migrations, then verify the history
scythe migrate apply --database-url "$DATABASE_URL"
scythe migrate verify

# Migrate from sqlc
scythe migrate sqlc.yaml

# Audit a project for security issues
scythe audit

# List every audit rule
scythe audit --list-rules

# Explain a specific rule
scythe audit --explain SC-SEC10

# CI: emit SARIF for GitHub code scanning
scythe audit --format sarif -o audit.sarif

# Advisory mode (don't fail the build)
scythe audit --exit-zero

# Audit explicit files with a non-default dialect
scythe audit --dialect mysql sql/migrations/*.sql
```
