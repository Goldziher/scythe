---
title: Linting
description: Scythe's 25 built-in lint rules plus sqruff integration for SQL style and formatting.
---

Scythe includes 25 built-in lint rules plus sqruff integration for SQL style and formatting. The same
`default_registry()` also carries the 57 `scythe audit` rules (`SC-SEC*`, `SC-RLS*`, `SC-MIG*`,
`SC-CHK01`), so `scythe lint` runs all 82 built-in rules together -- see [Audit](/scythe/guide/audit/)
for the audit-only catalog.

The 11 `SC-PRV*` provenance rules and the 13 `SC-DRF*` schema drift rules are not part of that 82. They
live in separate registries, fire only from [`scythe check`](/scythe/guide/cli-reference/#check), and
never appear in `scythe lint` or `scythe audit --list-rules` output. See the
[lint rules reference](/scythe/reference/lint-rules/) for both catalogs.

## Running the Linter

```bash
# Lint using config (scythe rules + sqruff rules)
scythe lint

# Lint specific files (sqruff rules only)
scythe lint file1.sql file2.sql

# Auto-fix violations where possible
scythe lint --fix

# Use a specific dialect
scythe lint --dialect postgres
```

Both invocation modes also resolve a database URL the same way `scythe inspect` does
(`$DATABASE_URL`, `$SCYTHE_DATABASE_URL`, `[inspect].database_url` when a `scythe.toml` exists) and,
if one is found, connect and run the live `SC-INS*` checks alongside the static rules. If no URL
resolves, the live checks are silently skipped — no error, no warning.

### Fragments and variants

`scythe lint` expands [`-- @include`](/guide/annotations/#fragment-and-include) before it runs the
scythe rules, so they see the SQL each query runs, and reads the `fragments` files of the `[[sql]]` block.
With explicit files, fragments defined in any file given are visible to all of them. A query that
declares [`-- @variants`](/guide/annotations/#variants) is checked on every combination: a finding that
every combination produces is reported once, and one that only some produce is reported per combination
with `(variant: name = option)` appended. `scythe check` and `generate --strict` do the same. A bad
include is an `SC-PARSE01` finding that names the file and line once; a variant error is reported at the
first line of the query. sqruff reads the query file as written, `{{marker}}` and `-- @include` lines
included.

## Scythe Rules

### Safety

| Rule | Default | Description |
|------|---------|-------------|
| `SC-S01` | error | UPDATE without WHERE affects all rows |
| `SC-S02` | error | DELETE without WHERE affects all rows |
| `SC-S03` | warn | SELECT * makes queries fragile when columns change |
| `SC-S04` | warn | Declared parameter placeholders ($N) not all used |
| `SC-S05` | warn | DML with :one/:many command should have a RETURNING clause |
| `SC-S06` | warn | SELECT with JOIN has unqualified column references |
| `SC-S07` | error | SQL placeholder $N present in the query body but absent from the generated parameter signature. A backstop: analysis rejects such a query first (`UNBOUND_PLACEHOLDER`, reported by `check` as `SC-PARSE02`), so this rule fires only if that check is bypassed |
| `SC-S08` | warn | Parameter whose type is inferred only from a literal it is compared with (`$1 > 0`, `COALESCE($1, 'x')`); add an explicit cast: `$1::integer` on PostgreSQL, `CAST(? AS SIGNED)` on MySQL, `CAST(? AS INTEGER)` on SQLite, with the placeholder as the query writes it (a positional `?` is reported as `? (#N)`) and a decimal cast to the dialect's maximum precision (`CAST(? AS DECIMAL(65, 30))` on MySQL). A parameter with no type evidence at all (`$1 IS NULL`, `lower($1)`) fails analysis with `UNRESOLVED_TYPE` (`SC-PARSE02`) instead |

### Naming

| Rule | Default | Description |
|------|---------|-------------|
| `SC-N01` | warn | Column aliases should use snake_case |
| `SC-N02` | warn | Table names should use snake_case |
| `SC-N03` | warn | Query name should start with an action verb |
| `SC-N04` | warn | Table aliases should be lowercase |

### Style

| Rule | Default | Description |
|------|---------|-------------|
| `SC-T01` | warn | Implicit join (FROM a, b WHERE ...) -- prefer explicit JOIN |
| `SC-T02` | warn | CASE WHEN x IS NULL can be COALESCE(x, y) |
| `SC-T03` | warn | COUNT(1) is equivalent to COUNT(*) -- prefer COUNT(*) |

### Performance

| Rule | Default | Description |
|------|---------|-------------|
| `SC-P01` | warn | ORDER BY without LIMIT may sort large result sets; silent when every row source is a bounded CTE or derived table |
| `SC-P02` | warn | LIKE pattern starting with % prevents index usage |
| `SC-P03` | warn | NOT IN (SELECT ...) has unexpected NULL behavior -- prefer NOT EXISTS |

### Antipattern

| Rule | Default | Description |
|------|---------|-------------|
| `SC-A01` | error | Comparing with NULL using = or != -- use IS NULL / IS NOT NULL |
| `SC-A02` | off | Implicit type coercion may cause unexpected behavior |
| `SC-A03` | warn | OR in JOIN ON condition usually prevents index usage |

### Codegen

| Rule | Default | Description |
|------|---------|-------------|
| `SC-C01` | off | Query should have a @returns annotation |
| `SC-C02` | warn | :exec with RETURNING -- should use :one or :many |
| `SC-C03` | error | Multiple queries share the same @name |

## sqruff Rules

Scythe integrates sqruff rules from [sqruff](https://github.com/quarylabs/sqruff), a Rust-based SQL linter. These rules are prefixed with `SQ-` and cover formatting, style, and correctness. They run automatically alongside scythe rules when using `scythe lint`. `scythe check` does not run sqruff rules;
`scythe fmt` also runs sqruff, but ignores `[lint.sqruff]` (see [Formatting](/scythe/guide/formatting/)).

## Configuration

Configure lint severity in `scythe.toml`:

```toml
[lint]

# Set severity by category
[lint.categories]
safety = "error"        # All safety rules become errors
naming = "warn"         # All naming rules become warnings
performance = "off"     # Disable all performance rules

# Override individual rules
[lint.rules]
"SC-S03" = "off"        # Disable SELECT * warning
"SC-A01" = "error"      # NULL comparison is an error
"SC-N03" = "off"        # Don't enforce query naming convention
```

### Severity Levels

| Level | Behavior |
|-------|----------|
| `error` | Fails the lint/check command |
| `warn` | Reported but does not fail |
| `off` | Rule is disabled |

### Categories

| Category | Prefix | Description |
|----------|--------|-------------|
| `safety` | `SC-S` | Prevents dangerous operations |
| `naming` | `SC-N` | Enforces naming conventions |
| `style` | `SC-T` | Encourages clean SQL style |
| `performance` | `SC-P` | Flags performance issues |
| `antipattern` | `SC-A` | Catches common SQL mistakes, plus `SC-CHK01` (tautological CHECK constraints) |
| `codegen` | `SC-C` | Validates code generation annotations |
| `security` | `SC-SEC`, `SC-RLS` | Dangerous functions, over-broad GRANTs, RLS misconfiguration — see [Audit](/scythe/guide/audit/) |
| `migration` | `SC-MIG` | Irreversible or lock-prone DDL — see [Audit](/scythe/guide/audit/) |
| `provenance` | `SC-PRV` | Check-time only: generated artifact vs. current schema/engine/backend/version. Not reachable from `scythe lint`. |
| `drift` | `SC-DRF` | Check-time only: committed DDL vs. a live database. Not reachable from `scythe lint`. |

`security` and `migration` between them cover 50 of the 82 built-in rules. `provenance` (11 rules) and
`drift` (13 rules) are counted separately and only fire from `scythe check`; see the
[lint rules reference](/scythe/reference/lint-rules/).

Category-level settings are overridden by rule-level settings.

### Check-time rules

All `SC-PRV*` and all `SC-DRF*` rules are ordinary registry rules, configured from this same `[lint]`
table even though `scythe lint` never reports them. `scythe check` applies your `[lint]` config to their
registries before resolving severities, so per-rule overrides and whole-category switches work
exactly as they do above (see the
[lint rules reference](/scythe/reference/lint-rules/#provenance-rules-11)):

```toml
[lint.rules]
"SC-PRV02" = "error"    # fail CI on scythe version drift
"SC-DRF02" = "error"    # fail on tables the DDL never declares

[lint.categories]
provenance = "off"      # skip provenance verification entirely
drift = "off"           # skip schema drift checking entirely
```

## sqruff Configuration

Configure sqruff rules in `[lint.sqruff]`. There is no `exclude_rules` key — set the rule's status
under `[lint.sqruff.rules]` instead:

```toml
[lint.sqruff]
enabled = true          # set to false to skip sqruff entirely

[lint.sqruff.rules]
"LT01" = "off"
"LT02" = "off"
"CP01" = "off"
```

Setting `enabled = false` makes `scythe lint` skip sqruff entirely — no sqruff findings are produced.
It has no effect on `scythe fmt` (see below).

`[lint.sqruff.rules]` recognizes only `"off"` as a value with defined meaning: it excludes that rule.

:::caution[Only `"off"` is accepted -- sqruff has no per-rule severity]
sqruff-lib has no notion of per-rule severity: every sqruff finding scythe reports is hardcoded to
`Severity::Warn` regardless of any value written here, and sqruff's `rules` config key is an
allowlist, not a severity table -- setting it to a non-`"off"` value would silently restrict sqruff to
running only the listed rules and disable every other rule, including ones you never mentioned. To
prevent that trap, `scythe lint` rejects any `[lint.sqruff.rules]` entry whose value is not `"off"`
with a config error naming the offending key and value. For example:

```toml
[lint.sqruff.rules]
"LT02" = "warn"
```

fails immediately with an error rather than being silently misinterpreted as an allowlist entry or a
severity override. To exclude specific rules while keeping the rest, only ever set `"off"` values in
this table.

The same applies to a rule code sqruff does not recognize — a typo such as `"LT0" = "off"` is
reported rather than ignored.

A rejected `[lint.sqruff]` table fails the whole `scythe lint` run, including scythe's own rules, and
is reported before any query file is read. Fix the config to get lint output back; setting
`enabled = false` makes the table inert if you want to keep it around while sqruff is off.
:::

This config only affects `scythe lint` — `scythe fmt` ignores `[lint.sqruff]` entirely and always runs
sqruff's default rule set, with one exception: `LT01` is excluded under `scythe fmt` too (see below),
so it is the one rule `[lint.sqruff]` cannot re-enable for `fmt`.

### sqruff Rule Categories

| Prefix | Category | Description |
|--------|----------|-------------|
| AL | Aliasing | Table and column aliasing |
| AM | Ambiguous | Ambiguous SQL constructs |
| CP | Capitalisation | Keyword and identifier casing |
| CV | Convention | SQL conventions |
| JJ | Jinja | Jinja templating constructs |
| LT | Layout | Formatting, spacing, indentation |
| RF | References | Column and table references |
| ST | Structure | SQL structure |

### Common sqruff Rules

| Code | Description |
|------|-------------|
| LT01 | Layout spacing around operators — **excluded under both `scythe lint` and `scythe fmt`** (upstream sqruff bug; not "trailing whitespace") |
| LT02 | Inconsistent indentation |
| LT05 | Line too long |
| LT12 | File must end with newline |
| CP01 | Keywords should be consistent case |
| AM01 | DISTINCT with GROUP BY |
| AM02 | UNION without DISTINCT/ALL |
| ST01 | Unnecessary ELSE NULL |

Scythe re-prefixes every sqruff finding as `SQ-<code>` (e.g. `SQ-LT02`) in its own output, but
`[lint.sqruff.rules]` config keys use the bare sqruff code (`"LT02"`, not `"SQ-LT02"`).

## Category-level Configuration

Override severity for all rules in a category:

```toml
[lint.categories]
safety = "error"
naming = "warn"
style = "off"
```

Per-rule overrides take precedence over category settings.

## Pre-commit Hook

Scythe provides a pre-commit hook for linting with auto-fix on commit. See [Pre-commit Hooks](/scythe/guide/pre-commit-hooks/) for setup instructions.
