<!--
AI-RULEZ :: GENERATED FILE — DO NOT EDIT
Content-Hash: blake3:dbd3585a8f36b3d2410bc8649b72b3a728588c6232342a72ba5d5f93ac136b50
Source-Hash: blake3:8bf485e5b2cd8957b58a2d7bc0cdb38804c811bce26df20da01240d469a1c7f8
Schema-Version: v1
-->

# Lint Rules Reference

Scythe has 25 built-in lint rules and 57 audit rules (82 built-in), plus sqruff's 69 style rules via integration. The 57 audit rules are 14 `SC-SEC`, 3 `SC-RLS`, 39 `SC-MIG` and 1 `SC-CHK`.

The 11 `SC-PRV*` provenance rules and the 13 `SC-DRF*` schema drift rules are not counted in the 82. They
run only from `scythe check` and never appear in `scythe lint` or `scythe audit --list-rules` output.

`SC-PARSE01` (query fails to parse), `SC-PARSE02` (query fails analysis) and `SC-PARSE04` (`scythe audit`
has no parse tree for a PostgreSQL maintenance statement such as `REINDEX` or `DROP INDEX CONCURRENTLY`; only the rules that read statement text, SC-MIG20, SC-MIG22 and SC-MIG28 to SC-MIG32, examine it) are also not counted in the 82: they are not produced
through `check_query`/`check_catalog`, so they live in their own `parse_registry()` (category `parse`)
instead of the default one. They are configurable via `[lint.rules]` and `[lint.categories]`, exactly like
`SC-PRV01`-`SC-PRV11`. Where each fires: `SC-PARSE01` from `check`, `lint` and `audit`; `SC-PARSE02` from
`check` and `lint` (audit never runs the analyzer); `SC-PARSE04` from `audit` only (warn by default,
suppressible with `-- scythe-audit: ignore[SC-PARSE04]`; set it to `error` and run with `--ignore-suppressions` when a `DO` body must not go
unexamined). `SC-PARSE03` is different: it runs through the default registry (category `codegen`), from
`check` and `lint`. `scythe audit --list-rules` lists `SC-PARSE01`, `SC-PARSE03` and `SC-PARSE04`, not
`SC-PARSE02`.

## Scythe Rules

### Safety (SC-S)

| Rule | Default | Description |
|------|---------|-------------|
| `SC-S01` | error | UPDATE without WHERE affects all rows |
| `SC-S02` | error | DELETE without WHERE affects all rows |
| `SC-S03` | warn | SELECT * makes queries fragile when columns change |
| `SC-S04` | warn | Declared parameter placeholders ($N) not all used |
| `SC-S05` | warn | DML with :one/:many command should have a RETURNING clause |
| `SC-S06` | warn | SELECT with JOIN has unqualified column references |
| `SC-S07` | error | SQL placeholder $N present in query body but absent from the generated parameter signature. A backstop: analysis rejects such a query first (`UNBOUND_PLACEHOLDER`, reported by `check` as `SC-PARSE02`) |
| `SC-S08` | warn | Parameter whose type is inferred only from a literal it is compared with (`$1 > 0`, `COALESCE($1, 'x')`); add an explicit cast such as `$1::integer`. A parameter with no type evidence at all (`$1 IS NULL`, `lower($1)`) fails analysis with `UNRESOLVED_TYPE`, reported as `SC-PARSE02` |

### Naming (SC-N)

| Rule | Default | Description |
|------|---------|-------------|
| `SC-N01` | warn | Column aliases should use snake_case |
| `SC-N02` | warn | Table names should use snake_case |
| `SC-N03` | warn | Query name should start with an action verb |
| `SC-N04` | warn | Table aliases should be lowercase |

### Style (SC-T)

| Rule | Default | Description |
|------|---------|-------------|
| `SC-T01` | warn | Implicit join (FROM a, b WHERE ...) -- prefer explicit JOIN syntax |
| `SC-T02` | warn | CASE WHEN x IS NULL THEN y ELSE x END can be COALESCE(x, y) |
| `SC-T03` | warn | COUNT(1) is equivalent to COUNT(*) -- prefer COUNT(*) for clarity |

### Performance (SC-P)

| Rule | Default | Description |
|------|---------|-------------|
| `SC-P01` | warn | ORDER BY without LIMIT may cause unnecessary sorting of large result sets; silent when every row source of the query is a bounded CTE or derived table (a `LIMIT` with a row count, `FETCH FIRST`, T-SQL `TOP n`, or an aggregate without `GROUP BY`) |
| `SC-P02` | warn | LIKE pattern starting with % prevents index usage |
| `SC-P03` | warn | NOT IN (SELECT ...) has unexpected NULL behavior -- prefer NOT EXISTS |

### Antipattern (SC-A)

| Rule | Default | Description |
|------|---------|-------------|
| `SC-A01` | error | Comparing with NULL using = or != always yields NULL -- use IS NULL / IS NOT NULL |
| `SC-A02` | off | Implicit type coercion may cause unexpected behavior |
| `SC-A03` | warn | OR in JOIN ON condition usually prevents index usage |

### Codegen (SC-C)

| Rule | Default | Description |
|------|---------|-------------|
| `SC-C01` | off | Query should have a @returns annotation (already enforced by parser) |
| `SC-C02` | warn | :exec command but query has RETURNING clause -- returned rows will be discarded |
| `SC-C03` | error | Multiple queries share the same @name |

## Check-time Rules

These two families are not reachable from `scythe lint`.

### Provenance (SC-PRV)

Compares a generated artifact's provenance header against the current schema, queries, engine,
backend and scythe version. Runs on every `scythe check`, no flag required.

| Rule | Default | Description |
|------|---------|-------------|
| `SC-PRV01` | error | Generated artifact was produced from a different schema than the one on disk |
| `SC-PRV02` | warn | Generated artifact was produced by a different scythe version than the one running |
| `SC-PRV03` | error | Generated artifact was produced by a different backend than this target configures |
| `SC-PRV04` | error | Generated artifact was produced for a different engine than this target configures |
| `SC-PRV05` | warn | Generated artifact has no provenance header, so it cannot be checked for schema drift |
| `SC-PRV06` | warn | Generated artifact's provenance header is missing one or more required fields |
| `SC-PRV07` | warn | Generation target could not be verified: backend construction or artifact read failed |
| `SC-PRV08` | error | Generated artifact's embedded query fingerprint differs from the current query set, or a generated per-file module that no query file maps to |
| `SC-PRV09` | error | A `[[sql.gen]]` target could not be constructed -- unresolvable target, backend/engine that will not build, manifest override or options that fail to apply, or an output path escaping the project root |
| `SC-PRV10` | error | A query file has content but produced zero `-- name:` / `-- @name` query blocks and is not a fragment library (a file of `-- @fragment` definitions, blank lines and plain comments) -- nothing in it was checked |
| `SC-PRV11` | error | Generated artifact was produced with different `[[sql.gen]]` options (derive list, serde flag, `row_type`, naming case, ...) or manifest overlay contents than this target now configures |

### Schema drift (SC-DRF)

Compares the committed DDL against a live database catalog. Runs only from
`scythe check --database-url` (PostgreSQL only).

| Rule | Default | Description |
|------|---------|-------------|
| `SC-DRF01` | error | Table declared in the DDL does not exist in the live database |
| `SC-DRF02` | warn | Table exists in the live database but is not declared in the DDL |
| `SC-DRF03` | error | Column declared in the DDL does not exist on the live table |
| `SC-DRF04` | error | Column exists on the live table but is not declared in the DDL |
| `SC-DRF05` | error | Column's DDL type does not match the type the live database reports |
| `SC-DRF06` | error | Column's DDL nullability does not match the live database |
| `SC-DRF07` | error | Enum type's DDL value set does not match the live database |
| `SC-DRF08` | error | Composite declared in the DDL does not exist in the live database |
| `SC-DRF09` | warn | Composite exists in the live database but is not declared in the DDL |
| `SC-DRF10` | error | Composite field declared in the DDL does not exist in the live database |
| `SC-DRF11` | error | Composite field exists in the live database but is not declared in the DDL |
| `SC-DRF12` | error | Composite field's DDL type does not match the live database |
| `SC-DRF13` | error | Composite field's DDL nullability does not match the live database |

`SC-DRF02` and `SC-DRF09` are the warnings: every migrated database carries a `schema_migrations` or extension
bookkeeping table the committed DDL never declares. scythe's own `scythe_schema_migrations` table (in any schema) is never reported;
a history table with another name needs a `[check] ignore_objects` entry.

## sqruff Rule Categories

| Prefix | Category | Rules |
|--------|----------|-------|
| AL | Aliasing | AL01-AL09 |
| AM | Ambiguity | AM01-AM09 |
| CP | Capitalisation | CP01-CP05 |
| CV | Convention | CV01-CV12 |
| JJ | Jinja | JJ01 |
| LT | Layout | LT01-LT15 |
| RF | References | RF01-RF06 |
| ST | Structure | ST01-ST12 |

## Configuration

```toml
# Category-level severity
[lint.categories]
safety = "error"
naming = "warn"
performance = "warn"
style = "off"
antipattern = "warn"
codegen = "error"

# Per-rule overrides (takes precedence)
[lint.rules]
"SC-S03" = "off"        # allow SELECT *
"SC-N03" = "error"      # enforce verb naming
"SC-P02" = "off"        # allow leading wildcard LIKE
```

`SC-PRV*` and `SC-DRF*` use the same table. `scythe check` applies `[lint]` to their registries before
resolving severities, so per-rule and per-category overrides work identically:

```toml
[lint.rules]
"SC-PRV02" = "error"    # fail CI on scythe version drift
"SC-DRF02" = "error"    # fail on tables the DDL never declares

[lint.categories]
provenance = "off"      # skip provenance verification
drift = "off"           # skip schema drift checking
```

Severity values: `"error"` (fails findings checks), `"warn"` (reports only), `"off"` (disabled).

## Annotation spelling

`SC-PARSE03` warns when an unrecognized annotation resembles a supported annotation.
The supported annotations include `@fragment`, `@include` and `@variants`, so `-- @inlcude` and
`-- @varients` get a suggestion instead of being read as custom annotations. The singular or plural of
those three (`@variant`, `@fragments`, `@includes`) is taken as a custom annotation and not flagged.
It belongs to the default registry (unlike SC-PARSE01/02), and can be configured
through `[lint.rules]` or `[lint.categories]`.
