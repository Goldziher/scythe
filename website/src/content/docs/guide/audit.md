---
title: Audit (security)
description: Run scythe's curated security rule set over SQL schema and queries.
---

`scythe audit` runs a curated set of security rules over your SQL schema and queries. It catches the kinds of issues that lint rules don't surface and that would otherwise only show up in a manual review or an incident: dangerous functions, over-broad GRANTs, cartesian joins, unbounded LIKE patterns, `SECURITY DEFINER` functions without a pinned `search_path`, role privilege escalation, literal passwords in DDL, weak hashes over credential columns, `SELECT *` over PII columns, and runtime session-state mutation.

The output is human-readable by default, and SARIF 2.1.0, flat JSON, `github`, `junit`, `gitlab` or `gcc` for CI integration (see [output formats](/scythe/guide/cli-reference/#output-formats)).

## Quick start

```bash
# Audit the SQL referenced by scythe.toml
scythe audit

# Audit one or more files directly
scythe audit migrations/*.sql

# Emit SARIF for GitHub code scanning
scythe audit --format sarif -o audit.sarif
```

Exit codes:

| Code | Meaning |
|------|---------|
| 0 | No error-severity findings, or `--exit-zero` was set. `SC-PARSE04` warnings do not fail the audit |
| 1 | Configuration error (bad `scythe.toml`, missing files, malformed rule file), or, by default, a statement the parser could not read (`SC-PARSE01`) |
| 2 | One or more error-severity findings, including `SC-PARSE04` when it is configured as `error` — distinct from `scythe lint` so CI can tell them apart |

## Unparsed maintenance statements

PostgreSQL maintenance statements the SQL parser has no grammar for (`REINDEX`, `CLUSTER`, `DO`, `CREATE PUBLICATION` and `VACUUM` with an option list the parser cannot read) are not parse failures: `scythe audit` does not report `SC-PARSE01` for them and keeps auditing the rest of the file. Any other statement the parser rejects still produces `SC-PARSE01`.

No rule examines these statements, so each one is reported as an `SC-PARSE04` warning (`REINDEX statement at line 4 was not analysed: ...`) so the missing coverage is visible. The warning does not fail the audit, and includes the SQL parser's own error message. A plain `VACUUM t` is parsed normally and gets no warning.

The body of a `DO` block is never audited: DDL, `GRANT`s or dynamic SQL inside it are not seen by any rule. A pipeline that must not let such a statement through unexamined should set `[lint.rules] "SC-PARSE04" = "error"`, and the audit then exits 2 on every one of them. An inline `-- scythe-audit: ignore[SC-PARSE04]` removes that finding, so such a pipeline also runs `scythe audit --ignore-suppressions`, which disables all inline suppressions. `SC-PARSE04` is configurable like `SC-PARSE01` (`"off"`, `"warn"` or `"error"`, or `[lint.categories] parse = ...`) and can be suppressed with `-- scythe-audit: ignore[SC-PARSE04]` before the statement. `scythe audit --list-rules` and `--explain` list it, and `SC-PARSE01`; `SC-PARSE02` needs the analyzer, which audit never runs, so audit does not list it.

A statement is recognised by its leading keywords, so a syntax error in the rest of it (`REINDEX garbage`) is not reported as `SC-PARSE01`; the `SC-PARSE04` message carries the parser's error to show why the statement was not analysed. A `DO` is recognised only when a dollar-quoted or `'` string follows it, directly or after `LANGUAGE <name>`: `DO garbage` is an `SC-PARSE01` parse failure.

`FOR NO KEY UPDATE` and `FOR KEY SHARE` row-locking clauses are accepted by `scythe audit` for PostgreSQL, as they are by `scythe generate`.

Inline `-- scythe-audit: ignore[...]` annotations attach to the next statement the audit read, in file order, and the statement must start on the next code line, at its first code byte: comment-only lines (`--` lines and `/* ... */` blocks) may sit between the annotation and the statement, but one inside a multi-line statement, a line that ends an earlier statement before the annotated one starts, or a blank line between them, suppresses nothing. Statements are numbered as the parser reads them, so an empty statement (`;;`), a `;` inside a string, comment or `$$ ... $$` body (a `DO` block is one statement), a statement that failed to parse, and a dialect's own quoting cannot move an annotation onto the wrong statement. An annotation line inside a string or a dollar-quoted body is part of that text, not an annotation. Where a dialect's quoting decides which text is a string or comment, the audited dialect's rules apply: backslash escapes in MySQL strings, `#` comments and backtick identifiers in MySQL (where `--` opens a comment only before whitespace), `[...]` identifiers in SQL Server and SQLite.

## Fragments and variants

Query files that use [`-- @fragment` / `-- @include`](/guide/annotations/#fragment-and-include) are audited
after expansion, so the rules see the SQL each query runs: a fragment's SQL is examined once per query
that includes it, and the `fragments` files of a `[[sql]]` block are read. A query that declares
`-- @variants` is audited on every combination, so a finding that only one option produces (a table
name that is a PII table, a `FOR UPDATE` lock) is not missed. A finding every combination produces is
reported once; one that only some produce carries `(variant: <combination>)` in its message. A finding
reports the line of the statement in the file as written. With explicit files (`scythe audit queries.sql fragments.sql`), fragments defined in any
of the files are visible to all of them; files of different `[[sql]]` blocks may define the same fragment name, as for `scythe lint`. An unknown fragment or a bad `-- @include` stops the audit with the
file and line, because the query cannot be examined.

## Cluster-scope gate

`scythe audit --cluster-scope <file>...` is a fail-closed gate for planned PostgreSQL schema
inputs, such as the synthesized desired schema a migration applies. It parses the input with a
real, version-pinned PostgreSQL grammar — not sqlparser — and refuses, by default, every
statement that is not proven database-local: role and membership, database, tablespace,
subscription, parameter-privilege, `ALTER SYSTEM`, and shared-ownership writes.

```bash
# Gate a synthesized schema against the PostgreSQL 18 grammar (the default)
scythe audit --cluster-scope --pg-version 18 desired-schema.sql

# Machine-readable findings for CI
scythe audit --cluster-scope --format json desired-schema.sql
```

Routine bodies (`DO`, `FUNCTION`, `PROCEDURE`) are inspected recursively, including statically
recoverable `EXECUTE`/`format(...)`; unresolved dynamic SQL is refused rather than assumed local.
Nothing is ever skipped silently: a parse gap, an uninspectable routine language, or an
unresolved `EXECUTE` is a finding, and the command exits 2 on any finding regardless of
`--severity` or `--exit-zero`. Findings carry stable codes:

| Code | Meaning |
|------|---------|
| `SC-CLUSTER01` | Cluster-scoped statement (role, database, tablespace, subscription, parameter privilege, `ALTER SYSTEM`, shared ownership) |
| `SC-CLUSTER02` | Statement kind outside the database-local allow-list |
| `SC-CLUSTER03` | Dynamic SQL that could not be proven database-local |
| `SC-CLUSTER04` | Statement or routine body that could not be inspected (fail closed) |

The gate needs the pinned parser helpers (`scythe-pg15-parser`, `scythe-pg18-parser`), which ship
beside the `scythe` binary in the Linux and macOS release archives. Point `SCYTHE_PG_PARSER_DIR`
at their directory when running from a source build. The Windows archive carries
`PARSER_HELPERS_UNAVAILABLE.txt` instead of the helpers, because upstream libpg_query needs POSIX
socket headers the Windows libc lacks; there the gate exits 1 with the missing-helper error rather
than passing the input unchecked, so run it on Linux or macOS, or build the helpers yourself and
point `SCYTHE_PG_PARSER_DIR` at them.

## Rule catalog

The shipped rules span four prefixes: `SC-SEC*` (14 rules), `SC-RLS*` (3 rules), `SC-MIG*` (19
rules), and `SC-CHK01` (1 rule) — 37 rules total. Use `scythe audit --list-rules` to print the
whole catalog with effective severities, which also holds the lint rules and the two parse rules
audit emits (`SC-PARSE01` and `SC-PARSE04`), and `scythe audit --explain <RULE_ID>` for the
description and CWE references of a specific rule.

### Security (`SC-SEC*`, category `security`)

| ID | Name | Severity | What it catches |
|----|------|----------|-----------------|
| SC-SEC01 | dangerous-function | error | Calls to functions that grant filesystem, network, or shell access (CWE-78) |
| SC-SEC02 | grant-all | error | `GRANT ALL` privilege widening (CWE-269) |
| SC-SEC03 | grant-to-public | error | `GRANT … TO PUBLIC` (CWE-269) |
| SC-SEC04 | superuser-role | error | `CREATE/ALTER ROLE` with SUPERUSER / CREATEROLE / similar high-privilege attributes (CWE-269) — Postgres only |
| SC-SEC05 | literal-password | error | Hard-coded literal password in `CREATE/ALTER ROLE` (CWE-798) — Postgres only |
| SC-SEC06 | weak-hash-in-auth | error | `md5()` / `sha1()` over credential-like columns (CWE-327, CWE-916) |
| SC-SEC07 | select-star-pii | warn | `SELECT *` against tables with PII or credential columns (CWE-200) |
| SC-SEC08 | cartesian-join | error | Unconstrained join producing a cartesian product (CWE-400); a `LATERAL` subquery or a table function (`unnest(t.arr)`, Oracle/Snowflake `TABLE(d.items)`, `jsonb_array_elements(t.data)`, or a bare `unnest(arr)`) that references a preceding `FROM` item is correlated, not a cartesian product; every `SELECT` of the statement is checked, including CTEs, derived tables and `INSERT ... SELECT`; parenthesised join groups are scanned; a join with no `ON`/`USING` (MySQL, SQLite), a constant-true `ON` (`ON true`, `ON 1 = 1`) and an uncorrelated T-SQL `CROSS APPLY` / `OUTER APPLY` count as unconstrained |
| SC-SEC09 | unbounded-like | warn | `LIKE '%…%'` — both-side wildcards, full-scan, DoS-prone (CWE-1333) |
| SC-SEC10 | security-definer-no-search-path | error | `SECURITY DEFINER` function without pinned `search_path` (CWE-426) — Postgres only |
| SC-SEC11 | session-mutation | error | `SET ROLE` / `SET SESSION AUTHORIZATION` / `RESET ROLE` inside application SQL (CWE-269) — Postgres only |
| SC-SEC12 | function-search-path-mutable | warn | `CREATE FUNCTION` without an explicit `SET search_path` (CWE-426) — Postgres only |
| SC-SEC13 | plpgsql-dynamic-sql-injection | error | PL/pgSQL `EXECUTE` that concatenates a parameter or variable into the command without quoting (CWE-89) — Postgres only |
| SC-SEC14 | plpgsql-body-not-inspected | warn | PL/pgSQL body that the SC-SEC13 scanner cannot read (an unterminated string, quoted identifier or comment, or a body that is not a string literal), so its `EXECUTE` statements were not checked (CWE-89) — Postgres only |

PG-only rules are no-ops on other dialects: when the dialect is not PostgreSQL they skip the AST entirely instead of producing false positives.

#### SC-SEC13: dynamic SQL in PL/pgSQL

`SC-SEC13` reads the body of a `CREATE FUNCTION` or `CREATE PROCEDURE ... LANGUAGE plpgsql` statement and reports each
`EXECUTE` whose command string embeds a function parameter or variable without quoting it. The
message names the offending values and, for a `SECURITY DEFINER` function, notes that the injected SQL
runs with the owner's privileges.

```sql
-- reported: tbl and name are concatenated into the command
CREATE FUNCTION find_user(tbl text, name text) RETURNS void
LANGUAGE plpgsql SECURITY DEFINER SET search_path = pg_catalog AS $$
BEGIN
  EXECUTE 'SELECT * FROM ' || tbl || ' WHERE name = ''' || name || '''';
END $$;

-- clean: identifier quoted with %I, value passed with USING
CREATE FUNCTION find_user(tbl text, name text) RETURNS void
LANGUAGE plpgsql SECURITY DEFINER SET search_path = pg_catalog AS $$
BEGIN
  EXECUTE format('SELECT * FROM %I WHERE name = $1', tbl) USING name;
END $$;
```

The body is tokenized, not fully parsed, so the rule is deliberately conservative. When a `format()` template is
not a string literal, every argument is treated as interpolated raw.

- **Tainted values** are named input parameters of a text-like type (numeric, boolean, date/time and
  `uuid` parameters and `OUT` parameters are excluded), `$n` references to them (`$n` counts every
  declared parameter, `OUT` ones included), and local variables that receive one of them: by `:=`,
  `=`, `DECLARE v text DEFAULT ...`, `v ALIAS FOR $n`, `SELECT <tainted> INTO v`,
  `FOR v IN SELECT <tainted> ...` or `FOREACH v IN ARRAY <tainted>`. A value flows through every
  function except `quote_ident`, `quote_literal`, `quote_nullable` and the functions whose result
  cannot carry SQL text (`length`, `char_length`, `octet_length`, `cardinality`, `md5`, `strpos`,
  `position`), so `coalesce(tbl, 't')`, `split_part(tbl, '.', 1)`, `(regexp_match(tbl, 'x'))[1]` and
  a user-defined wrapper such as `my_fn(tbl)` keep the taint. Comparisons and `LIKE` yield booleans
  and do not. Quoted identifiers (`"Tbl"`) match the parameter of the same exact spelling.
- **Reported** when a tainted value is an operand of `||`, an argument of `concat`, `concat_ws`,
  `lower` or any other function that is not a sanitizer, the whole command (`EXECUTE sql`), or the
  argument of a `%s` specifier of `format`. JSON operators (`->`, `->>`, `#>`, `#>>`) carry the value
  through: `EXECUTE cfg -> 'sql'` is reported. `EXECUTE` is recognized at the start of a statement and
  after `THEN`, `ELSE`, `LOOP`, `BEGIN`, a label, `FOR ... IN`, `RETURN QUERY` and `OPEN ... FOR`.
- **Not reported** when the value is wrapped in `quote_ident`, `quote_literal` or `quote_nullable`
  (unqualified or `pg_catalog.`-qualified; `myschema.quote_ident` is a different function and is not
  trusted), consumed by `%I` or `%L`, passed through `USING`, or when the whole operand is cast to a
  type that cannot carry SQL (`::int`, `::bigint`, `::numeric`, `::boolean`, `::regclass`, `::uuid`,
  `CAST(x AS bigint)`, ...); nor when the command is a constant string. A cast inside a larger
  expression (`CASE WHEN a::int > 1 THEN tbl END`) does not sanitize it, and in `cfg ->> 'k'::int`
  the cast applies only to `'k'`. A comparison inside a parenthesised subquery (`(SELECT tbl WHERE tbl <> '')`) does not make the selected value harmless.
- **Sanitized in place**: a parameter that is reassigned only through those calls or constants
  (`tbl := quote_ident(tbl)`) is clean in every `EXECUTE` after its first assignment that is not
  inside an `IF`, `CASE` or loop. A body with an `EXCEPTION` handler does not get this treatment. Later assignments see the sanitized value: after `tbl := quote_ident(tbl)`, `v := tbl` is clean.
- **Not detected**: dynamic SQL in `LANGUAGE sql` functions and `DO` blocks, a `format` template that
  is not a string literal, and taint that flows through values read from table columns, `FETCH`,
  `RETURNING ... INTO` or `GET DIAGNOSTICS`.
- The scanner is hand-written, not the PostgreSQL parser. A routine whose body it cannot read (an
  unterminated string, quoted identifier or comment, or a body that is not a string literal) is not
  an injection finding: `SC-SEC14` reports it as a warning (`warn` by default) so the body is not
  mistaken for a clean one.
- PostgreSQL's `CREATE PROCEDURE ... LANGUAGE plpgsql` is not valid for the SQL parser `scythe audit`
  uses, so `scythe audit` reads the procedure's name, parameters, language, security mode and body
  from its tokens. A procedure read this way is inspected by `SC-SEC13` and `SC-SEC14` and is not
  also reported as an unparseable statement (`SC-PARSE01`); a procedure in another language still is.

`SC-SEC13` has one severity (`error` by default) for every finding. Lower it with
`[lint.rules] "SC-SEC13" = "warn"` if findings should not fail the build.

### Row Level Security (`SC-RLS*`, category `security`)

All three are Postgres-only.

| ID | Name | Severity | What it catches |
|----|------|----------|-----------------|
| SC-RLS01 | policy-references-user-metadata | error | RLS policy reads `user_metadata` (end-user-editable JWT claim) instead of `app_metadata` (CWE-639) |
| SC-RLS02 | policy-always-permissive | error | Permissive RLS policy with an always-true `USING`/`WITH CHECK` on a write command (CWE-285) |
| SC-RLS03 | policy-uses-uncached-auth-function | warn | RLS policy calls `auth.uid()`/`auth.jwt()`/`current_setting()` directly instead of `(select …)`, so it re-evaluates per row (CWE-405) |

### Migration safety (`SC-MIG*`, category `migration`)

The largest rule family scythe ships — 19 rules, all Postgres-only, all flagging DDL that is
irreversible, breaks a still-deployed application version, or takes a write-blocking lock.

| ID | Name | Severity | What it catches |
|----|------|----------|-----------------|
| SC-MIG01 | ban-drop-table | error | `DROP TABLE` — irreversible |
| SC-MIG02 | ban-drop-column | error | `ALTER TABLE … DROP COLUMN` — breaks deployed readers |
| SC-MIG03 | require-concurrent-index-creation | error | `CREATE INDEX` without `CONCURRENTLY` — `ACCESS EXCLUSIVE` for the build |
| SC-MIG04 | renaming-column | error | `ALTER TABLE … RENAME COLUMN` — breaks deployed readers |
| SC-MIG05 | constraint-missing-not-valid | error | `ADD CONSTRAINT` without `NOT VALID` — validates every row under `ACCESS EXCLUSIVE` |
| SC-MIG06 | ban-drop-database-or-schema | error | `DROP DATABASE`/`DROP SCHEMA` — destroys every contained object |
| SC-MIG07 | renaming-table | error | `ALTER TABLE … RENAME TO` — breaks deployed readers |
| SC-MIG08 | ban-truncate-cascade | error | `TRUNCATE … CASCADE` — clears every referencing table invisibly |
| SC-MIG09 | ban-alter-column-type | error | `ALTER COLUMN … TYPE` — rewrites the table under `ACCESS EXCLUSIVE` |
| SC-MIG10 | prefer-bigint-over-int | error | `int`/`integer`/`int4`/`smallint`/`int2` columns — 32-bit overflow risk |
| SC-MIG11 | prefer-text-over-varchar | error | `varchar(n)`/`character varying(n)`/`char(n)` — length increases are write-blocking |
| SC-MIG12 | prefer-timestamptz | error | `timestamp`/`timestamp without time zone` — silently shifts on session timezone |
| SC-MIG13 | prefer-identity-over-serial | error | `serial`/`bigserial`/`smallserial` — prefer `GENERATED ALWAYS AS IDENTITY` |
| SC-MIG14 | disallowed-unique-constraint | error | `ADD CONSTRAINT … UNIQUE (…)` — builds the index inline under `ACCESS EXCLUSIVE` |
| SC-MIG15 | adding-primary-key-constraint | error | `ADD CONSTRAINT … PRIMARY KEY (…)` — builds the index inline under `ACCESS EXCLUSIVE` |
| SC-MIG16 | ban-create-domain-with-constraint | error | `CREATE DOMAIN` with a `CHECK` — validates every row of every using table under `ACCESS EXCLUSIVE` |
| SC-MIG17 | ban-drop-not-null | error | `ALTER COLUMN … DROP NOT NULL` — relaxes a contract deployed code may rely on |
| SC-MIG18 | adding-not-nullable-field | warn | `ADD COLUMN … NOT NULL` without a `DEFAULT` — rewrites rows / breaks deployed writers |
| SC-MIG19 | unsupported-reg-types | error | `reg*` OID columns (other than `regclass`) — blocks `pg_upgrade`, doesn't survive dump/restore |

### Antipattern (`SC-CHK01`, category `antipattern`)

Despite living in the `quality.toml` source file, this rule's configured category is `antipattern`,
not `quality` — `[lint.categories]` keys off the configured category, so `[lint.categories]
antipattern = "off"` silences it, not a nonexistent `quality` key.

| ID | Name | Severity | What it catches |
|----|------|----------|-----------------|
| SC-CHK01 | check-constraint-always-true | warn | `CHECK` constraint expression is a tautology (`true`, `1 = 1`, …) — Postgres only |

## Suppression

A rule firing in one specific spot can be silenced with an inline annotation on the line above the offending statement:

```sql
-- scythe-audit: ignore[SC-SEC02] reason="security-reviewed: vetted role"
GRANT ALL ON internal_audit TO ops_admin;
```

Multiple rule IDs can be silenced on the same line by comma-separating them: `ignore[SC-SEC01,SC-SEC02]`. The annotation attaches to the next non-blank, non-comment line; only statements that begin on that line are exempt.

To run an audit *without* honouring any suppressions (useful for periodic strict scans), pass `--ignore-suppressions`.

## Severity filtering and exit codes

CI gates often want a graduated rollout: surface warnings, but only fail the build on errors. The default behaviour matches that.

| Want | Flag |
|------|------|
| Only see errors | `--severity error` |
| Surface warnings but never fail the build | `--exit-zero` |
| Block on any error finding | (default) |
| Treat the run as advisory | `--severity warn --exit-zero` |

## User-defined rules

Custom rules live in `scythe.toml` under `[audit]`, or in a separate TOML file referenced by `extra_rules`. Custom rule IDs must start with `USER-` to avoid collisions with shipped rules. (The
equivalent for `scythe inspect`'s live-DB checks requires the longer `USER-INS-` prefix — see
[Inspect](/scythe/guide/inspect/).)

```toml
[audit]
extra_rules = ["./security_rules.toml"]

[[audit.rule]]
id = "USER-001"
name = "no-debug-functions"
category = "security"
severity = "error"
description = "calls to debug-only functions should not ship"
message = "call to debug function `{func}` — remove before merging"
matcher = "function_name_in_set"

[audit.rule.matcher_args]
functions = ["dump_internal_state", "debug_print"]
```

The `matcher` field references one of the in-tree matchers. Run `scythe audit --list-rules` after editing `scythe.toml` to confirm your rule is picked up.

### Available matchers

All 28 matchers scythe registers, with the `matcher_args` each one reads:

| Matcher | Required `matcher_args` |
|---------|-------------------------|
| `function_name_in_set` | `functions = ["fn1", "fn2", ...]` |
| `grant_kind` | `kind = "all"` |
| `grantee_includes` | `grantee = "public"` |
| `cartesian_join` | -- |
| `unbounded_pattern` | -- |
| `security_definer_no_search_path` | -- |
| `role_with_attribute` | `attributes = ["superuser", "createdb", ...]` |
| `role_password_literal` | -- |
| `weak_hash_over_sensitive_column` | `functions = ["md5", "sha1"]`, `column_patterns = ["password", ...]` |
| `select_star_over_pii_columns` | `column_patterns = ["password", "ssn", ...]` |
| `session_mutation` | `kinds = ["set_role", "set_session_authorization", "reset_role"]` |
| `function_search_path_mutable` | -- |
| `policy_references_user_metadata` | -- |
| `policy_always_permissive` | -- |
| `policy_uses_uncached_auth_function` | -- |
| `drop_statement` | `kinds = ["table"]` (or `"column"`, `"database"`, `"schema"`) |
| `create_index_concurrency` | -- |
| `alter_table_rename_column` | -- |
| `constraint_missing_not_valid` | -- |
| `alter_table_rename_table` | -- |
| `truncate_cascade` | -- |
| `alter_column_type` | -- |
| `column_type_disallowed` | `disallowed = ["int", "integer", ...]`, `suggested = "bigint"` |
| `add_constraint_without_using_index` | `kinds = ["unique"]` (or `"primary_key"`) |
| `create_domain_with_constraint` | -- |
| `alter_column_drop_not_null` | -- |
| `add_column_not_null_no_default` | -- |
| `check_constraint_always_true` | -- |

## CI integration

### GitHub Actions — SARIF upload

```yaml
- name: Run scythe audit
  run: scythe audit --format sarif -o audit.sarif --exit-zero
- name: Upload SARIF
  uses: github/codeql-action/upload-sarif@v3
  with:
    sarif_file: audit.sarif
```

`--exit-zero` keeps the job green so the SARIF upload always runs; GitHub Code Scanning still surfaces findings in the PR.

### GitHub Actions — inline annotations

```yaml
- name: Audit
  run: scythe audit --format github
```

Each finding becomes an inline annotation on the pull request, with no SARIF upload or
code-scanning permissions needed.

### GitLab CI — Code Quality report

```yaml
audit:
  image: rust:latest
  script:
    - cargo install scythe-cli
    - scythe audit --format gitlab -o gl-code-quality-report.json --exit-zero
  artifacts:
    reports:
      codequality: gl-code-quality-report.json
```

`--format junit` produces a JUnit report for GitLab test reports, Jenkins and Azure DevOps. See the
[CLI reference](/scythe/guide/cli-reference/#output-formats) for every format.

### Pre-commit — block on errors

Use the public hooks published by this repo:

```yaml
- repo: https://github.com/Goldziher/scythe
  rev: v0.21.1              # pin to a released tag
  hooks:
    - id: scythe-audit     # SC-SEC*/SC-RLS*/SC-MIG*/SC-CHK* on changed files
    # - id: scythe-lint    # full pipeline: sqruff + scythe-lint + audit (needs scythe.toml)
```

`scythe-audit` runs on every staged `.sql` file with the default postgres dialect.
Override per-hook via the standard pre-commit `args:` block:

```yaml
- id: scythe-audit
  args: [--dialect, mysql, --severity, warn]
```

`scythe lint` already invokes the audit rule pack with dialect gating —
rules whose `dialects` list excludes the configured `[[sql]].engine` are
silently skipped, so a `mysql` project will not see SC-MIG* (postgres-only)
findings. The `scythe-lint` hook is the right choice when a `scythe.toml`
is present at the repo root; `scythe-audit` covers projects that don't (yet)
use scythe for codegen.

By default `scythe audit` exits 2 on error findings, which pre-commit treats as a failed hook.
For advisory CI integration that publishes findings without blocking, add `--exit-zero`.
