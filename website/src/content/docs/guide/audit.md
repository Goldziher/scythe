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

# List the lock each DDL statement of a migration takes
scythe audit --explain-locks migrations/0042_add_tier.sql
```

Exit codes:

| Code | Meaning |
|------|---------|
| 0 | No error-severity findings, or `--exit-zero` was set. `SC-PARSE04` warnings do not fail the audit |
| 1 | Configuration error (bad `scythe.toml`, missing files, malformed rule file), or, by default, a statement the parser could not read (`SC-PARSE01`) |
| 2 | One or more error-severity findings, including `SC-PARSE04` when it is configured as `error` — distinct from `scythe lint` so CI can tell them apart |

## Unparsed maintenance statements

PostgreSQL maintenance statements the SQL parser has no grammar for (`REINDEX`, `CLUSTER`, `DO`, `CREATE PUBLICATION`, `DROP INDEX CONCURRENTLY` and `VACUUM` with an option list the parser cannot read) are not parse failures: `scythe audit` does not report `SC-PARSE01` for them and keeps auditing the rest of the file. Any other statement the parser rejects still produces `SC-PARSE01`.

They have no parse tree, so most rules cannot examine them: the migration rules that read the statement text (SC-MIG20, SC-MIG22 and SC-MIG28 to SC-MIG32) check `REINDEX`, `CLUSTER`, `DROP INDEX CONCURRENTLY` and `VACUUM FULL`, and no other rule does. A `DROP INDEX CONCURRENTLY` (the form SC-MIG28 asks for) also takes the named indexes out of the set the file created, so a later `REINDEX` of one is judged as for any other index. Each one is reported as an `SC-PARSE04` warning (`REINDEX statement at line 4 was not analysed: ...`) so the missing coverage is visible. The warning does not fail the audit, and includes the SQL parser's own error message. A plain `VACUUM t` is parsed normally and gets no warning.

The body of a `DO` block is never audited: DDL, `GRANT`s or dynamic SQL inside it are not seen by any rule. A pipeline that must not let such a statement through unexamined should set `[lint.rules] "SC-PARSE04" = "error"`, and the audit then exits 2 on every one of them. An inline `-- scythe-audit: ignore[SC-PARSE04]` removes that finding, so such a pipeline also runs `scythe audit --ignore-suppressions`, which disables all inline suppressions. `SC-PARSE04` is configurable like `SC-PARSE01` (`"off"`, `"warn"` or `"error"`, or `[lint.categories] parse = ...`) and can be suppressed with `-- scythe-audit: ignore[SC-PARSE04]` before the statement; the findings of the other rules on such a statement (for example `ignore[SC-MIG29]` before a `REINDEX`) are suppressed the same way. `scythe audit --list-rules` and `--explain` list it, and `SC-PARSE01`; `SC-PARSE02` needs the analyzer, which audit never runs, so audit does not list it.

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

The shipped rules span four prefixes: `SC-SEC*` (14 rules), `SC-RLS*` (3 rules), `SC-MIG*` (39
rules), and `SC-CHK01` (1 rule) — 57 rules total. Use `scythe audit --list-rules` to print the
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
| SC-SEC08 | cartesian-join | error | Unconstrained join producing a cartesian product (CWE-400); a `LATERAL` subquery or a table function (`unnest(t.arr)`, Oracle/Snowflake `TABLE(d.items)`, `jsonb_array_elements(t.data)`, or a bare `unnest(arr)`) that references a preceding `FROM` item is correlated, not a cartesian product; every `SELECT` of the statement is checked, including CTEs, derived tables and `INSERT ... SELECT`; parenthesised join groups are scanned; a join with no `ON`/`USING` (MySQL, SQLite), a constant-true `ON` (`ON true`, `ON 1 = 1`) and an uncorrelated T-SQL `CROSS APPLY` / `OUTER APPLY` count as unconstrained; a join is not reported when one side provably yields at most one row (a CTE or derived table that is a `SELECT` with no `FROM`, a one-row `VALUES`, an aggregate with no `GROUP BY`, a query with `LIMIT 1`, or a `SELECT` from one table whose `WHERE` requires every primary key column to equal a parameter or literal; not on Redshift or Snowflake, which do not enforce keys). The key does not prove one row when it is deferrable, when a table inherits from this one, after DDL that may have removed it (`DROP CONSTRAINT`, `DROP PRIMARY KEY`, MySQL `DROP INDEX` of `PRIMARY`, on the table or a parent it is or was attached to as a partition), in a schema or migration file, or for a name the audited file creates a table, temporary table or view under; on MySQL a string literal does not match a numeric key. A function declared in the schema does not widen such a side only when every overload of its name, in any schema, returns a single value and the name is not a set-returning built-in. A `FULL JOIN` side is never a single row. Parameters do not count in a query with `@optional`, and the key and function proofs need the schema, so explicit-file audits without a config do not get them |
| SC-SEC09 | unbounded-like | warn | `LIKE '%…%'` — both-side wildcards, full-scan, DoS-prone (CWE-1333) |
| SC-SEC10 | security-definer-no-search-path | error | `SECURITY DEFINER` function without pinned `search_path` (CWE-426) — Postgres only |
| SC-SEC11 | session-mutation | error | `SET ROLE` / `SET SESSION AUTHORIZATION` / `RESET ROLE` / `RESET SESSION AUTHORIZATION` inside application SQL (CWE-269) — Postgres only |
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

The largest rule family scythe ships — 39 rules, all Postgres-only, all flagging DDL that is
irreversible, breaks a still-deployed application version, or takes a write-blocking lock (SC-MIG35, off
by default, flags statements that cannot be re-run).

| ID | Name | Severity | What it catches |
|----|------|----------|-----------------|
| SC-MIG01 | ban-drop-table | error | `DROP TABLE` — irreversible |
| SC-MIG02 | ban-drop-column | error | `ALTER TABLE … DROP COLUMN` — breaks deployed readers |
| SC-MIG03 | require-concurrent-index-creation | error | `CREATE INDEX` without `CONCURRENTLY` — `SHARE` on the table for the build (writes wait, reads run); an index on a table or materialized view created earlier in the same file is exempt (not with `IF NOT EXISTS`, which may match an existing object) |
| SC-MIG04 | renaming-column | error | `ALTER TABLE … RENAME COLUMN` — breaks deployed readers |
| SC-MIG05 | constraint-missing-not-valid | error | `ADD CONSTRAINT` without `NOT VALID` — validates every row under the constraint's lock (`ACCESS EXCLUSIVE` for a `CHECK`, `SHARE ROW EXCLUSIVE` on both tables for a `FOREIGN KEY`); not reported on a table created earlier in the same file (no rows to validate; not with `IF NOT EXISTS`) |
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
| SC-MIG18 | adding-not-nullable-field | warn | `ADD COLUMN … NOT NULL` without a `DEFAULT` — rewrites rows / breaks deployed writers; not reported on a table created earlier in the same file while it holds no rows (not with `IF NOT EXISTS`, `CREATE TABLE … AS`, or after an `INSERT`, `COPY … FROM`, `UPDATE` or `MERGE` into it, also inside a `WITH` clause) |
| SC-MIG19 | unsupported-reg-types | error | `reg*` OID columns (other than `regclass`) — blocks `pg_upgrade`, doesn't survive dump/restore |
| SC-MIG20 | require-lock-timeout | warn | a statement that takes `SHARE` or a stronger lock on an existing table (an `ALTER TABLE` action, `CREATE INDEX`, `DROP TABLE`/`INDEX`, `TRUNCATE`, `LOCK TABLE` (not with `NOWAIT`), `CREATE`/`DROP TRIGGER`, `REINDEX`, `REFRESH MATERIALIZED VIEW`, `VACUUM FULL`, `CLUSTER`, …) with no `SET lock_timeout` in effect — see [Lock levels](#lock-levels). The `CONCURRENTLY` forms and `VALIDATE CONSTRAINT` take only `SHARE UPDATE EXCLUSIVE`, which holds up no read or write, and are not reported. Silent when `[audit.migration] lock_timeout_set_externally = true` ([server settings](#server-settings)) |
| SC-MIG21 | unnamed-constraint | warn | a `UNIQUE`, `FOREIGN KEY`, `CHECK` or `EXCLUDE` constraint without `CONSTRAINT <name>` in `CREATE TABLE`, `ALTER TABLE … ADD` or `ADD COLUMN`: PostgreSQL derives a `table_col_key` / `_pkey` / `_fkey` / `_check` / `_excl` name (truncated when long, numbered on a collision) that can differ between environments. `PRIMARY KEY` is not in the default `kinds` (PostgreSQL always names it `<table>_pkey`, whatever the columns; add `primary_key` to the rule's `kinds` to report it). `NOT NULL`, `DEFAULT`, an unnamed `UNIQUE` or `PRIMARY KEY` added `USING INDEX`, a `CREATE UNIQUE INDEX` and a temporary table are not reported. The message names the columns the constraint covers |
| SC-MIG22 | concurrent-ddl-in-transaction | error | `CREATE`/`DROP INDEX CONCURRENTLY`, `REINDEX … CONCURRENTLY`, `REINDEX DATABASE`/`SYSTEM`/`SCHEMA`, a bare `CLUSTER`, `VACUUM`, `CREATE`/`DROP DATABASE`, `CREATE`/`DROP TABLESPACE`, `CREATE SUBSCRIPTION` (unless it sets `create_slot = false` or `connect = false`) / `DROP SUBSCRIPTION`, `ALTER SYSTEM`, `ALTER DATABASE … SET TABLESPACE` or `DETACH PARTITION … CONCURRENTLY` inside a transaction block — fails at deploy time |
| SC-MIG23 | data-change-mixed-with-ddl | warn | an `UPDATE`, `DELETE`, `MERGE` or `INSERT … SELECT` in the transaction that still holds the lock of an `ALTER TABLE`, a non-concurrent `CREATE INDEX`, a `TRUNCATE` or a `LOCK TABLE` in a mode that blocks writers (`SHARE` and stronger; no mode means `ACCESS EXCLUSIVE`) on an existing table — the lock lasts until `COMMIT`, so a slow backfill extends the outage and a failed one rolls the DDL back. Only the first data change after the DDL is reported; `ALTER TABLE` forms that take only `SHARE UPDATE EXCLUSIVE` (`VALIDATE CONSTRAINT`, `ATTACH PARTITION` on the parent, `SET` / `RESET (storage parameter)`, `ALTER COLUMN … SET STATISTICS`, `CLUSTER ON`, `SET WITHOUT CLUSTER`), a `DROP TABLE` (the table is gone, nothing waits on it), a `LOCK TABLE` in a weaker mode, a table created in the file, a seed `INSERT … VALUES` or constant `INSERT … SELECT` without a `FROM` clause, and statements in autocommit are exempt. `ATTACH PARTITION` also locks the attached table (and a default partition) `ACCESS EXCLUSIVE`, so a data change on the attached table after it is reported. Not seen: a `DROP INDEX` lock, data changes made through `DO`, `CALL` or `SELECT fn()`, and tables locked only because a foreign key references them or `CASCADE` reaches them |
| SC-MIG24 | set-not-null-on-existing-column | warn | `ALTER COLUMN … SET NOT NULL` — scans the whole table under `ACCESS EXCLUSIVE`. Not reported on a table created earlier in the same file while it holds no rows, nor after the file added a `CHECK (col IS NOT NULL)` constraint (alone or joined by `AND`) and validated it (PostgreSQL 12+ then skips the scan); a check still `NOT VALID`, dropped, rolled back or dropped by the same statement does not count, and `DROP COLUMN` of any column the check's expression reads ends it, as PostgreSQL drops the constraint (a `RENAME COLUMN` of any of them carries it along). The message gives the one-statement `ADD COLUMN … NOT NULL DEFAULT <constant>` alternative for a new column and the PostgreSQL 18 `ADD CONSTRAINT … NOT NULL … NOT VALID` route |
| SC-MIG25 | volatile-default-table-rewrite | error | `ADD COLUMN` with a `DEFAULT` that calls a volatile function (`clock_timestamp()`, `random()`, `gen_random_uuid()`, `nextval(…)`, also nested), a stored generated column, an identity column or a `serial` column — rewrites the table and its indexes under `ACCESS EXCLUSIVE`. A column of a domain type that carries constraints (`CREATE DOMAIN … CHECK` or `NOT NULL` in the file; a domain the file did not create is not known and is not reported; a domain made constrained by `ALTER DOMAIN … ADD CONSTRAINT` or `SET NOT NULL`, or created over a constrained domain, is) is reported too: adding it scans or rewrites the table. A column added to an empty table the file created is exempt. Constant and stable defaults (`false`, `now()`, `current_timestamp`) are catalog-only on PostgreSQL 11+ and not reported. A function that is neither listed as volatile nor known stable is reported by SC-MIG39 instead. With `[audit.migration] pg_version` below 11 every non-`NULL` `DEFAULT` rewrites the table and is reported, whatever the expression ([server settings](#server-settings)) |
| SC-MIG26 | enum-value-used-in-same-transaction | error | an enum value added by `ALTER TYPE … ADD VALUE` and bound to the enum in the same transaction (an `INSERT` column, whether the row comes from `VALUES` or from the projection of an `INSERT … SELECT` or one of its `UNION` arms, `SET col = 'v'`, a comparison, a cast or typed literal, a default in `CREATE TABLE`, `ADD COLUMN` or `ALTER COLUMN … SET DEFAULT`, an index predicate; the literal may be written `'v'`, `E'v'` or `$$v$$`) — a literal bound to another column is not flagged, and the target columns of an `INSERT … SELECT` and of an `UPDATE` are those of the table written to, never of a table only read. A literal in a `UNION` arm is reported too, although PostgreSQL may raise an error other than `unsafe use of new value` for such a statement. A qualified column (`d.m`) is matched against the relation it names; a table's columns are the catalog's with the file's `DROP`/`RENAME COLUMN` and `ALTER COLUMN … TYPE` applied, and the column's type follows `ALTER TYPE … RENAME TO` — `unsafe use of new value`. With `[audit.migration] pg_version` below 12 a bare `ALTER TYPE … ADD VALUE` inside a transaction block is reported too, used or not, because PostgreSQL 11 and earlier reject it there ([server settings](#server-settings)) |
| SC-MIG27 | validate-constraint-in-same-transaction | warn | `VALIDATE CONSTRAINT` in the transaction that added the constraint `NOT VALID` — keeps the add's lock for the whole scan |
| SC-MIG28 | drop-index-not-concurrent | error | `DROP INDEX` without `CONCURRENTLY` — `ACCESS EXCLUSIVE` on the index's table; an index of a table created earlier in the same file is exempt |
| SC-MIG29 | reindex-not-concurrent | error | `REINDEX` without `CONCURRENTLY` — `ACCESS EXCLUSIVE` on each rebuilt index (reads that use it wait) and `SHARE` on its table (writes wait); silent with `[audit.migration] pg_version` below 12, which has no `REINDEX CONCURRENTLY` |
| SC-MIG30 | refresh-matview-not-concurrent | warn | `REFRESH MATERIALIZED VIEW` without `CONCURRENTLY` — `ACCESS EXCLUSIVE`, every read of the view waits for the refresh. `WITH NO DATA` (PostgreSQL rejects it with `CONCURRENTLY`) and a view created earlier in the file are not reported |
| SC-MIG31 | detach-partition-not-concurrent | warn | `ALTER TABLE … DETACH PARTITION` without `CONCURRENTLY` — `ACCESS EXCLUSIVE` on the partitioned table; silent with `[audit.migration] pg_version` below 14, which has no `DETACH PARTITION CONCURRENTLY` |
| SC-MIG32 | table-rewriting-maintenance | error | `VACUUM FULL`, `CLUSTER`, `ALTER TABLE … SET TABLESPACE` / `SET LOGGED` / `SET UNLOGGED` (each rewrites the table) and `LOCK TABLE` in `ACCESS EXCLUSIVE` mode (the default) |
| SC-MIG33 | ban-truncate | warn | `TRUNCATE` without `CASCADE` (SC-MIG08 reports the `CASCADE` form) — removes every row under `ACCESS EXCLUSIVE` and is not MVCC-safe; not reported on a table created earlier in the same file while it holds no rows |
| SC-MIG34 | ban-drop-constraint | warn | `ALTER TABLE … DROP CONSTRAINT` — removes a guarantee deployed code may rely on, under `ACCESS EXCLUSIVE`; not reported on a table created earlier in the same file |
| SC-MIG35 | prefer-robust-stmts | off | `CREATE TABLE`/`INDEX`/`EXTENSION`/`SCHEMA`/`SEQUENCE` without `IF NOT EXISTS` (a temporary table or sequence is not reported: it does not outlive its session), `DROP` (of a table, view, index, schema, sequence, type, function, procedure, trigger, policy, rule, extension, domain or operator) without `IF EXISTS`, `ADD COLUMN` without `IF NOT EXISTS`, `DROP COLUMN` / `DROP CONSTRAINT` without `IF EXISTS` — a retry of a half-applied migration stops at the first statement that already took effect. A `CREATE INDEX CONCURRENTLY` is re-runnable only when an earlier statement of the file runs `DROP INDEX [CONCURRENTLY] IF EXISTS` on the same index, in the schema of the table the index is built on (with or without `IF NOT EXISTS` on the create), since a failed build leaves an invalid index that a retry would find and `IF NOT EXISTS` would keep; without that drop it is reported, `IF NOT EXISTS` or not, with the advice to drop the possibly invalid index first. `DROP INDEX CONCURRENTLY` is not judged, because the parser has no grammar for it. For an unnamed `CREATE INDEX` to name it, since `IF NOT EXISTS` needs an index name. Statements inside a transaction (an explicit `BEGIN` … `COMMIT`, or a file the runner wraps in one) are not reported, since a failure there undoes the statements before it. Enable it with `[lint.rules] "SC-MIG35" = "warn"` |
| SC-MIG36 | multiple-alter-table | warn | consecutive `ALTER TABLE` statements on the same table that could be one statement with a list of actions (fewer lock acquisitions and table passes); reported at the second statement. Only actions that add or drop a column or constraint, or alter a column, are counted: any other form (`RENAME`, `SET SCHEMA`, `ATTACH`/`DETACH PARTITION`, `VALIDATE CONSTRAINT`, …) breaks the run, as does any other statement between them. A statement PostgreSQL could not run merged also starts a new run, since it runs the actions of one statement by pass rather than in the order written: an `ALTER COLUMN … TYPE`, `DROP DEFAULT`, `DROP NOT NULL` or `DROP COLUMN` of a column an earlier statement added, a `DROP CONSTRAINT` after a `SET NOT NULL` (the `NOT VALID` check constraint recipe), a `DROP COLUMN` of a column an earlier statement added or altered (or any `DROP COLUMN` after an `ADD CONSTRAINT`), and an action that undoes an earlier one on the same target (`DROP NOT NULL` after `SET NOT NULL`, `DROP DEFAULT` after `SET DEFAULT`, `DROP CONSTRAINT c` after `ADD CONSTRAINT c`). Most actions take an `ACCESS EXCLUSIVE` lock, but `ADD FOREIGN KEY` takes `SHARE ROW EXCLUSIVE`, and merging it with an `ACCESS EXCLUSIVE` action raises the level for the whole statement. Table names are resolved through the `search_path` when it is known (`accounts` and `public.accounts` match under the default path) and compared as written when it is not. A table created earlier in the file that holds no rows is not reported |
| SC-MIG37 | add-exclusion-constraint | error | `ALTER TABLE … ADD CONSTRAINT … EXCLUDE` — builds the index under `ACCESS EXCLUSIVE`, and no `USING INDEX` form attaches one built `CONCURRENTLY`; not reported on a table created earlier in the same file while it holds no rows |
| SC-MIG38 | add-json-column | warn | `json` column type, in `CREATE TABLE`, `ADD COLUMN` and `ALTER COLUMN … TYPE`, or an array of `json` (`json[]`), also when written `pg_catalog.json`, quoted or not (`"pg_catalog"."json"`; a quoted `"JSON"` is a different type) — prefer `jsonb`, which is indexable and not reparsed on every use; keep `json` only to preserve the exact text, key order or duplicate keys |
| SC-MIG39 | default-of-unknown-volatility | warn | `ADD COLUMN` with a `DEFAULT` that calls a function scythe cannot classify: not on the built-in volatile list (SC-MIG25) or the built-in non-volatile list, not in `[audit.migration] stable_functions`, and not created earlier in the file as `IMMUTABLE` or `STABLE`. Never reported with `pg_version` below 11, where SC-MIG25 reports every default. PostgreSQL treats a user function as `VOLATILE` unless declared otherwise, and a volatile default rewrites the table under `ACCESS EXCLUSIVE`. Functions the file created are judged by schema and signature: the overload the call's argument count selects (defaults and `VARIADIC` counted), told apart from same-arity overloads by explicit casts such as `f(x::int)`; when the call leaves it open (a named argument, an untyped literal) every overload that could take it must be `IMMUTABLE` or `STABLE`, and a call with a named argument is not matched to a signature, so every overload of the name must be. A column added to an empty table the file created is exempt. `CREATE OR REPLACE`, `ALTER FUNCTION … IMMUTABLE`/`STABLE`/`VOLATILE`, `RENAME TO` and `SET SCHEMA`, and `DROP FUNCTION` follow the overload they name; an `ALTER`/`DROP` of a function the parser cannot read (`ALTER ROUTINE`, `DROP ROUTINE`) makes the file forget every function of the names it mentions. A qualified call is judged only by functions of that schema. Not followed: implicit conversions between overloads of one arity, ownership and extension-dependency changes. Under `scythe lint` there is no file context, so a function created in the file counts as unknown |

SC-MIG03, SC-MIG05 and SC-MIG18 exempt an object the file itself creates (`CREATE TABLE` or, for SC-MIG03, `CREATE MATERIALIZED VIEW`): the object has no rows and no deployed readers or writers. SC-MIG18 holds the exemption only while the table cannot hold rows: an `INSERT`, `COPY … FROM`, `UPDATE` or `MERGE` that targets the table after its `CREATE TABLE` in the file (also one inside a `WITH` clause, and a statement the parser rejects, which may have filled any table created so far), or a table made by `CREATE TABLE … AS` or `SELECT … INTO`, makes a later `ADD COLUMN … NOT NULL` without a default reportable again (SC-MIG03 and SC-MIG05 keep the exemption). A renamed or moved table, and a renamed or moved materialized view, is exempt under its new name only. `CREATE ... IF NOT EXISTS` is never exempt, since it may match an object that already exists. SC-MIG08 is not exempt: `TRUNCATE ... CASCADE` clears the tables that reference the target, which may be old tables. Findings are reported in the order of the statements in the file.

SC-MIG28 to SC-MIG32 name the lock the statement takes and what it blocks, and exempt what the file
itself creates: a table or materialized view created earlier in the file, and an index on one. The indexes
PostgreSQL creates for a `PRIMARY KEY` or `UNIQUE` constraint (in `CREATE TABLE` or `ALTER TABLE ... ADD
CONSTRAINT`) or an `EXCLUDE` constraint of such a table count too, under the constraint's own name or, for an
unnamed one, the default name PostgreSQL gives it: `<table>_pkey`, `<table>_<columns>_key`,
`<table>_<columns>_excl`, shortened to 63 characters the way PostgreSQL does. The numeric suffix PostgreSQL
adds when the default name is taken, and the column names it derives for an expression in an `EXCLUDE`
element, are not modelled: such an index is not recognised as new. The `CONCURRENTLY` forms take a weaker lock but cannot run inside a transaction block, so
SC-MIG22 asks for their own migration (or, with dbmate, `transaction:false`). `REINDEX CONCURRENTLY`
needs PostgreSQL 12, `DETACH PARTITION … CONCURRENTLY` needs 14, and `REFRESH MATERIALIZED VIEW
CONCURRENTLY` needs a unique index on an already populated view.

SC-MIG20, SC-MIG22, SC-MIG23, SC-MIG24, SC-MIG25, SC-MIG26, SC-MIG27, SC-MIG33, SC-MIG34, SC-MIG35, SC-MIG36, SC-MIG37 and SC-MIG39 read the [migration context](#migration-context). SC-MIG22 is the
other half of SC-MIG03: when the runner wraps every file in a transaction, a file cannot satisfy both,
so put the `CONCURRENTLY` statement in its own migration that opts out of the transaction. Statements
the parser has no grammar for are checked by their leading keywords, so SC-MIG22 covers them too. A
statement that fails to parse for another reason is reported by SC-PARSE01 and checked the same way
against its own text.

SC-MIG20, SC-MIG22, SC-MIG23, SC-MIG26, SC-MIG27 and SC-MIG36 fire only under `scythe audit`: `scythe lint` registers them but
builds no per-file context, so they never report there. SC-MIG33, SC-MIG34 and SC-MIG37 report there too, but
without the exemption for a table the file created; SC-MIG35 judges every statement there. SC-MIG24 also fires under `scythe lint`, where it
cannot see the checks and tables of the file and reports every `SET NOT NULL`. SC-MIG39 fires under both, but under `scythe lint` it cannot see functions the file created. SC-MIG29, and the `VACUUM FULL`, `CLUSTER` and
`SET TABLESPACE` forms of SC-MIG32, are statements the parser has no grammar for: they are read from the
text of the statement under `scythe audit` and not seen by `scythe lint`.

#### Lock levels

SC-MIG20, SC-MIG28 to SC-MIG32, the `{lock}` of the other migration rules and `--explain-locks` read one table of the lock each statement takes, which follows the
PostgreSQL manual (Explicit Locking, and the notes of each command). Reads (`ACCESS SHARE`) wait only for
`ACCESS EXCLUSIVE`; writes (`ROW EXCLUSIVE`) wait for `SHARE` and every stronger mode.

| Statement | Lock | Blocks |
|-----------|------|--------|
| `CREATE INDEX` | `SHARE` | writes |
| `CREATE INDEX CONCURRENTLY`, `DROP INDEX CONCURRENTLY`, `REINDEX … CONCURRENTLY`, `DETACH PARTITION … CONCURRENTLY` | `SHARE UPDATE EXCLUSIVE` | other schema changes |
| `DROP INDEX`, `DROP TABLE`, `TRUNCATE`, `VACUUM FULL`, `CLUSTER`, `REFRESH MATERIALIZED VIEW`, `DETACH PARTITION` | `ACCESS EXCLUSIVE` | reads and writes |
| `REINDEX` | `ACCESS EXCLUSIVE` on the index, `SHARE` on its table (`REINDEX TABLE` lists both) | reads that use the index, writes |
| `REFRESH MATERIALIZED VIEW CONCURRENTLY` | `EXCLUSIVE` | writes |
| `LOCK TABLE` | the mode it names, `ACCESS EXCLUSIVE` without one | as the mode |
| `ALTER TABLE … ADD FOREIGN KEY`, `ENABLE`/`DISABLE TRIGGER`, `CREATE TRIGGER` | `SHARE ROW EXCLUSIVE` (the foreign key also on the referenced table) | writes |
| `DROP TRIGGER` | `ACCESS EXCLUSIVE` | reads and writes |
| `ALTER TABLE … VALIDATE CONSTRAINT` | `SHARE UPDATE EXCLUSIVE` | other schema changes |
| `ALTER TABLE … ATTACH PARTITION` | `SHARE UPDATE EXCLUSIVE` on the parent, `ACCESS EXCLUSIVE` on the partition | other schema changes, the partition |
| `CREATE TABLE … REFERENCES`, `ALTER TABLE … ADD COLUMN … REFERENCES` | `SHARE ROW EXCLUSIVE` on the referenced table (`ADD COLUMN` also `ACCESS EXCLUSIVE` on its own) | writes to the referenced table |
| `CREATE TABLE … PARTITION OF` | `ACCESS EXCLUSIVE` on the parent | reads and writes of the parent |
| any other `ALTER TABLE` action (`ADD COLUMN`, `DROP COLUMN`, `ALTER COLUMN`, `ADD CONSTRAINT`, `RENAME`, `SET LOGGED`, …) | `ACCESS EXCLUSIVE` | reads and writes |

`VACUUM FULL`, `CLUSTER`, `SET TABLESPACE`, `SET LOGGED` and `SET UNLOGGED` rewrite the table
(SC-MIG32). `LOCK TABLE … NOWAIT` never waits, so SC-MIG20 does not report it, while SC-MIG32 still does:
it holds the lock until the transaction ends. `DROP INDEX a, b` is one lock, and one SC-MIG28 finding, per index; an index the file created on a table it also created is exempt, but an index behind a `PRIMARY KEY` or `UNIQUE` constraint of a table the file did not create cannot be told from a plain one, so `DROP INDEX` of it is reported. Storage-parameter changes
(`SET (…)`), `ANALYZE` and `VACUUM` without `FULL` are not modelled and never reported. The table describes
PostgreSQL 12 and later; with `[audit.migration] pg_version` below 12, `ATTACH PARTITION` is `ACCESS EXCLUSIVE` on the
parent.

SC-MIG20 fires on the first statement of a transaction (or, outside one, of a session) that takes
`SHARE` or a stronger lock (every mode that conflicts with `ROW EXCLUSIVE`, so a queued request holds up the
writers) on a table the file did not create, when no `lock_timeout` is in effect there. `SHARE UPDATE EXCLUSIVE`
conflicts only with itself and stronger modes, so statements that take only it (`CREATE INDEX CONCURRENTLY`,
`VALIDATE CONSTRAINT`) are not reported. `SET lock_timeout` and `set_config('lock_timeout', …, false)` last for the session, `SET LOCAL`
for its transaction, `RESET`/`DEFAULT` take the timeout back, a rollback undoes a timeout set in the rolled
back span, and `0` (in any unit) means no timeout. Code the audit does not follow (a `DO` block whose code
names `lock_timeout`, `set_config` or `EXECUTE`, a `CALL`, a `set_config('lock_timeout', …)` call with a
non-literal name, value or flag or a `FROM` / `WHERE` clause, a statement the parser rejected that sets a
parameter) may have set one, and the rule stays silent until the file sets it again. A suppression
(`-- scythe-audit: ignore[SC-MIG20]`) on the statement that would be reported does not hide a later statement of
the same transaction that needs a timeout: that statement is reported instead. A timeout the role or database sets (`ALTER ROLE … SET lock_timeout`) is not visible in the file: turn
the rule off for such a project with `[lint.rules] SC-MIG20 = "off"`.

#### Reading the lock of a statement

`scythe audit --explain-locks <files>` prints one row per lock of every DDL statement of the named
PostgreSQL files, without running any rule: file and line, the operation, the table or index it locks,
the lock mode, what the mode blocks, and whether the statement rewrites the table. It honours
`[audit] migration_transaction`, reads each file with the `migration_format` of the `[[sql]]` block that
lists it (so a goose or dbmate down section is not listed), and follows `[audit.migration] pg_version`. It has
no machine-readable form: `--format` other than `human`, `--severity`, `--exit-zero` and
`--ignore-suppressions` are rejected. It exits 0 when the files could be read and parsed; a statement the
parser rejects is named on standard error with its file and line, and the exit status is non-zero, because
the report lacks its locks.

```text
migration.sql:1  ALTER TABLE ... ADD COLUMN        accounts  ACCESS EXCLUSIVE        blocks reads and writes                                    no rewrite
migration.sql:2  ALTER TABLE ... ALTER COLUMN TYPE accounts  ACCESS EXCLUSIVE        blocks reads and writes                                    rewrite depends on the change
migration.sql:3  CREATE INDEX                      accounts  SHARE UPDATE EXCLUSIVE   blocks other schema changes (reads and writes still run)  no rewrite
```

The rewrite column is `rewrites the table` for `VACUUM FULL`, `CLUSTER`, `SET TABLESPACE`, `SET LOGGED` and
`SET UNLOGGED`; `rewrites the table` also for `ADD COLUMN` with a stored generated, identity or `serial` column, and, with
`pg_version` below 11, with any non-`NULL` default; `rewrite depends on the change` for `ADD COLUMN` with a
non-constant default on PostgreSQL 11 and later (a volatile function) and `ALTER COLUMN … TYPE` (a type that is not
binary coercible); and `no rewrite` for the rest, including a literal default on PostgreSQL 11 and later.

The findings of the migration rules carry the same facts. In `--format json` each carries a
`properties` object, and in `--format sarif` the result's `properties` has the same keys:

| Property | Value |
|----------|-------|
| `lock_mode` | the strongest lock the statement takes (`ACCESS EXCLUSIVE`, `SHARE`, …) |
| `lock_blocks` | what that lock blocks, as a phrase |
| `table_rewrite` | `yes`, `no` or `depends` |

A finding of another category, and a migration finding about a statement the lock table does not know,
carry no properties.

#### Server settings

The audit cannot read from the migration files which PostgreSQL they run on, or what the role
sets. `[audit.migration]` in `scythe.toml` says, in explicit-file mode and config mode alike:

```toml
[audit.migration]
pg_version = 15                       # PostgreSQL major version, 9 to 99; default 15
lock_timeout_set_externally = false   # true when the role, database or connection sets lock_timeout
stable_functions = ["tenant_slug"]    # functions known to be STABLE or IMMUTABLE
```

An unknown key, a value of the wrong type or a `pg_version` outside 9 to 99 is a configuration error
(exit 1) that names the key, so a misspelled option cannot silently do nothing.

| Key | Effect |
|-----|--------|
| `pg_version` below 11 | `ADD COLUMN … DEFAULT <expr>` rewrites the table whatever the expression, so SC-MIG25 reports every default except `NULL`, and SC-MIG39 has nothing left to report |
| `pg_version` below 12 | `ALTER TYPE … ADD VALUE` inside a transaction block is an error, so SC-MIG26 reports it; `REINDEX CONCURRENTLY` does not exist, so SC-MIG29 stays silent; `ATTACH PARTITION` locks the parent `ACCESS EXCLUSIVE` in the `--explain-locks` report |
| `pg_version` below 14 | `DETACH PARTITION … CONCURRENTLY` does not exist, so SC-MIG31 stays silent |
| `lock_timeout_set_externally = true` | SC-MIG20 stays silent: the timeout is not in the files |
| `stable_functions` | the functions are added to the built-in non-volatile list that SC-MIG25 and SC-MIG39 read, by name, which may be qualified (`public.tenant_slug`): the last segment is compared, whatever the schema and without regard to case; an empty name, one with whitespace and one with an empty dot-separated segment (`.name`, `a..b`) is an error; SC-MIG39 no longer reports them and SC-MIG25 no longer reports them as volatile |

This `pg_version` is the version of the server the migrations run on. It is not the `--pg-version`
flag, which only picks the parser grammar of `--cluster-scope`.

#### Migration context

Migration rules judge a statement by the file around it. For each audited file scythe tracks:

- whether a statement runs inside a transaction: an explicit `BEGIN` … `COMMIT` / `ROLLBACK` block
  (with savepoints), or the transaction the migration runner wraps the file in;
- the `search_path` in effect (`SET`, `SET LOCAL`, `RESET`), which decides what an unqualified name
  refers to;
- the tables, types, columns, functions (and their `IMMUTABLE` / `STABLE` / `VOLATILE` declaration), `NOT VALID` constraints and enum values created earlier in the file, the
  validated `CHECK (col IS NOT NULL)` constraints, and the locks the transaction holds on tables the file
  did not create.

A file is one unit: nothing carries over from another file, so an index on a table created in an
earlier migration is still reported by SC-MIG03. The catalog is the one exception: whether you audit
the configured files or name files on the command line, the columns of a table the file did not create
come from the `[[sql]]` schema of the config (see *Columns*). A statement the parser could not read does not change
the transaction state, but it may have changed the `search_path` (see *Unknown `search_path`* below).

- **Sections.** Each `-- migrate:up` / `-- migrate:down` (dbmate), `-- +goose Up` / `-- +goose Down`
  (goose), `-- +migrate Up` / `-- +migrate Down` (sql-migrate) and `-- Up Migration` /
  `-- Down Migration` (node-pg-migrate) section is its own transaction with its own session: a value added in `up` is not used by
  `down`, and a `NOT VALID` constraint added in `up` and validated in `down` is fine. dbmate's
  `transaction:false` applies to one section; goose's `-- +goose NO TRANSACTION` applies to the file; sql-migrate's `notransaction` is an option of one
  `-- +migrate Up` / `Down` marker and applies to that section (a `-- +migrate notransaction` line of its own
  is not a marker). sql-migrate reads `Up`, `Down`, `StatementBegin`, `StatementEnd` and `notransaction`
  case-sensitively, so `-- +migrate up` is not a marker, and `StatementBegin` / `StatementEnd` group
  statements without opening a section. node-pg-migrate's markers are comments that are exactly
  `Up Migration` or `Down Migration` (any case, any number of leading dashes and spaces, nothing else:
  `-- Up migration for posts` is not one), and they count only in a file with no dbmate, goose or
  sql-migrate marker. Marker lines are read the same with CRLF line endings. A marker is a `--` comment that opens a line outside any string, block comment or dollar-quoted body: a `-- migrate:down` inside a function body is text. `scythe migrate` reads goose's and dbmate's no-transaction directives the same way, so it runs such a file without a transaction too. Marker sections are found whatever
  the SQL dialect, but only PostgreSQL files get the statement-text analysis described below.
- **dbmate `transaction:false`.** dbmate sends such a section to the server as one multi-statement
  string, which PostgreSQL runs as an implicit transaction. A `CONCURRENTLY` statement that shares
  the section with other statements is therefore flagged by SC-MIG22; keep it alone in its section.
- **Rollback.** `ROLLBACK` and `ROLLBACK TO` discard what was created or recorded inside the rolled-back
  span, and return the `search_path` to what it was at `BEGIN` or at the savepoint (an unknown
  `search_path` caused by a statement inside the span included), so an index on a
  table whose `CREATE TABLE` was rolled back is still reported by SC-MIG03. `SET LOCAL` lasts until
  the transaction ends (`SET LOCAL … TO DEFAULT` too: the `SET` value is back after it); `SET` lasts
  for the session and survives `COMMIT`. `RESET ALL` and `DISCARD ALL` return the settings to their
  defaults.
- **Before the first marker.** In a file with runner markers the migration runner never runs the
  statements before the first marker, so no rule checks them, they create nothing, and a statement
  there that the parser cannot read is not reported as SC-PARSE01 or SC-PARSE04 either.
- **Names.** An unqualified name resolves through the effective `search_path` (default `public`), so
  `CREATE TABLE archive.posts` does not make `CREATE INDEX ON posts` safe. Quoted schemas keep their
  case (`SET search_path = "Tenant", public`), and `SET search_path = ''` is an empty path that
  resolves no unqualified name. `ALTER TABLE … RENAME TO` (and `ALTER MATERIALIZED VIEW … RENAME TO`) moves the created table or view, `DROP TABLE`,
  `DROP COLUMN` and `ALTER COLUMN … TYPE` update the table or the column, and `ALTER TYPE … RENAME TO`
  renames the type. Names are folded to lower case unless quoted.
- **Unknown `search_path`.** A `CALL`, an `EXECUTE`, a `DO` block whose code names `search_path`,
  `set_config`, `EXECUTE` or `RESET` as a word (in any letter case; not inside an identifier such as
  `executed_at`, a comment or a string, and not the `EXECUTE` of a `GRANT` or `REVOKE`), and a
  `set_config(...)` call that can reach `search_path` may have changed it. Any other `DO` block (an idempotent `CREATE TYPE` guard, say)
  leaves the path known. The residual is a `DO` block that calls a user function which changes the path
  inside its body: that is not followed, as for any other call. A `set_config` call can reach it unless its setting is a
  string literal other than `search_path` (also as `SELECT * FROM set_config(...)`). A call whose
  arguments are all literals is followed like the `SET` it stands for instead, whichever setting it
  names: `false` is a session `SET`, `true` a `SET LOCAL`. That holds for a call that is the whole
  statement (`SELECT set_config(...)`, optionally with an alias): a `FROM`, `WHERE`, `LIMIT`, `OFFSET`,
  `FETCH`, `ORDER BY`, `DISTINCT`, `GROUP BY`, `HAVING`, `INTO` or locking clause makes the call
  unreadable, and an argument is a literal only as `'x'`, `E'x'` (escapes decoded) or one of these
  under a cast to `text`, `varchar` or `character varying` without a length (the flag also under a cast to
  `boolean`). A statement the parser could not read has the same effect when its text starts with
  `SET`, `RESET`, `DISCARD`, `CALL` or `EXECUTE`, or is a `DO` block of the kind above, or calls `set_config` (also quoted, whatever the
  case: `"set_config"(...)`, `pg_catalog."Set_Config"(...)`). Queries and data-changing
  statements, `EXPLAIN`, `ALTER ROLE` / `DATABASE … SET`, unparsed DDL such as `CREATE`, other `ALTER`,
  `COMMENT`, `GRANT`, `REVOKE` and `DROP`, and `REINDEX`, `CLUSTER`, `DROP INDEX CONCURRENTLY`, `VACUUM` and `CREATE PUBLICATION`
  cannot, and leave it known, whether the parser read them or not. A user function that changes
  `search_path` inside its body is not followed, whether it is called directly or under `EXPLAIN ANALYZE`
  (which runs the call it explains): `EXPLAIN ANALYZE SELECT f()` leaves the path known, as
  `SELECT f()` does. Until a session `SET search_path`,
  `RESET` or `DISCARD ALL` (or a rollback of the span the statement ran in) no unqualified name resolves
  to something the file created, so SC-MIG03 does not exempt an index on an unqualified table, and the
  rules that match types and columns by an unqualified name stay silent for a table the file created,
  changed or moved (SC-MIG26 skips an unqualified table whose columns it cannot tell, and uses the
  catalog's columns for a table the file did not touch). Schema-qualified names still resolve.
  `SET LOCAL search_path` does not end the uncertainty, which is still there after the transaction ends.
- **Moving objects.** An unparsed `ALTER TABLE … SET SCHEMA` or `ALTER TYPE … SET SCHEMA` that scythe can
  read moves the table or type it names: a value added to the type is used by its new name. A statement
  it cannot read (several objects in one statement) may have moved any object it mentions, so the file
  forgets everything it knew of those names (the objects, their columns, the changes made to them, the
  renames of a type and the values added to it): SC-MIG03 does not exempt an index on them and SC-MIG26
  skips them. Neither changes the `search_path`. The same goes for a table or type moved or renamed under
  an unqualified name while the `search_path` is unknown.
- **Columns.** SC-MIG26 reads a table's columns from the file when it created the table with a column
  list (`()` lists none), and from the catalog otherwise. With a config, the catalog is built from the
  `[[sql]]` schema globs, in config mode and when files are named on the command line alike (for named
  files, from the block whose schema globs contain the file, else the first block of the audit's dialect).
  The block is chosen first, and only the chosen block is validated and loaded: a block no named file
  belongs to may be broken (a glob that matches nothing, an unknown engine) without failing the run. A
  block with `schema_source = "execute"` executes its schema when a named file chooses it. A file held by
  a block of another dialect than `--dialect` prints a warning naming both.
  Without a config or a schema the catalog is empty and the table's columns are unknown, so SC-MIG26
  cannot tell whether a literal is bound to the enum and stays silent for a table created in an earlier
  file. A configured schema glob that matches no file is an error, and so is a `schema_external` glob that matches no file; its files join the catalog before `schema`, as plain SQL, but are not audited as migrations. A table created with `(LIKE source)` has the
  columns `source` had then, also after the table or `source` is renamed or moved, and one created with
  `PARTITION OF parent` has the columns `parent` has, following `parent` through a rename or move the
  file makes (if `parent` is not a table the file created, a rename or move of it leaves the partition's
  columns unknown). `ALTER TABLE parent DETACH PARTITION p` leaves `p` the columns `parent` had at that
  statement. The file's `DROP COLUMN`, `RENAME COLUMN`, `ALTER COLUMN … TYPE` and `ADD COLUMN` apply on
  top, also after an `ALTER TABLE … RENAME TO` or `SET SCHEMA`; the ones made before a `DROP TABLE` do not
  apply to a table of the same name created after it. The columns of a table created with `AS` or
  `INHERITS` cannot be told, and neither can those of `CREATE TABLE t OF type`, which scythe does not
  read: such a table has the catalog's columns.

Whether the runner wraps files in a transaction is set with `migration_transaction`:

```toml
[audit]
migration_transaction = "auto"   # "auto" (default) | "per-file" | "none"
```

| Value | Meaning |
|-------|---------|
| `auto` | Infer it per file: a dbmate (`-- migrate:up`), goose (`-- +goose Up`), sql-migrate (`-- +migrate Up`) or node-pg-migrate (`-- Up Migration`) file runs in a transaction unless it opts out with `transaction:false`, `-- +goose NO TRANSACTION` or `-- +migrate Up notransaction`; other files do not |
| `per-file` | The runner wraps every file in a transaction, unless the file opts out with one of those markers |
| `none` | Only an explicit `BEGIN` opens a transaction, whatever the markers say. The one exception is a dbmate `transaction:false` section with several statements: dbmate sends it as one multi-statement string whatever the config, so SC-MIG22 still reports a `CONCURRENTLY` statement that shares it |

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

A message may use `{lock}` and `{blocks}`: when the matcher binds neither, they are the strongest lock the
statement takes and what it blocks (see [Lock levels](#lock-levels)); a statement the lock table does not
know leaves the placeholder as written.

The `matcher` field references one of the in-tree matchers. Run `scythe audit --list-rules` after editing `scythe.toml` to confirm your rule is picked up.

### Available matchers

All 35 matchers scythe registers, with the `matcher_args` each one reads:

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
| `session_mutation` | `kinds = ["set_role", "set_session_authorization", "reset_role", "reset_session_authorization"]` |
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
| `column_type_disallowed` | `disallowed = ["int", "integer", ...]`, `suggested = "bigint"`, optional `include_array_elements = true` (judge an array column by its element type) and `include_type_changes = true` (also judge `ALTER COLUMN … TYPE`) |
| `add_constraint_without_using_index` | `kinds = ["unique"]` (or `"primary_key"`) |
| `create_domain_with_constraint` | -- |
| `alter_column_drop_not_null` | -- |
| `add_column_not_null_no_default` | -- |
| `check_constraint_always_true` | -- |
| `transaction_incompatible_statement` | -- |
| `enum_value_used_in_same_transaction` | -- |
| `validate_constraint_same_transaction` | -- |
| `unnamed_constraint` | `kinds = ["unique", "primary_key", "foreign_key", "check", "exclude"]` (any subset) |
| `data_change_mixed_with_ddl` | -- |
| `set_not_null_on_existing_column` | -- |
| `volatile_default_table_rewrite` | `mode = "volatile"` or `"unknown_volatility"`; optionally `functions = ["clock_timestamp", "random", ...]` (the volatile functions) and, for `unknown_volatility`, `non_volatile_functions = ["now", "lower", ...]`, which replace the built-in lists both modes share |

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
  rev: v0.23.0              # pin to a released tag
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
