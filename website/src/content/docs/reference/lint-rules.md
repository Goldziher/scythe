---
title: Lint Rules
description: All 82 built-in scythe rules plus the check-time provenance and drift rules and sqruff style rules.
---

Scythe includes 25 built-in lint rules and integrates sqruff for additional SQL style and formatting
rules. `default_registry()` -- the registry `scythe lint` and `scythe audit --list-rules` both read
from -- also carries the 57 `scythe audit` rules (`SC-SEC*`, `SC-RLS*`, `SC-MIG*`, `SC-CHK01`), so all
82 rules are registered under `scythe lint` too. `SC-MIG20`, `SC-MIG22`, `SC-MIG23`, `SC-MIG26`, `SC-MIG27` and `SC-MIG36` need the per-file
migration context only `scythe audit` builds, so they fire under `scythe audit` and never under `scythe lint`;
`SC-MIG24`, `SC-MIG33`, `SC-MIG34`, `SC-MIG37` and `SC-MIG39` fire under both, but under `scythe lint` they cannot see what the file created;
`SC-MIG35` judges every statement under both;
`SC-MIG28`, `SC-MIG30`, `SC-MIG31` and the `LOCK TABLE` form of `SC-MIG32` judge a statement the parser reads on
its own and fire under `scythe lint` too, while `SC-MIG29` and the `VACUUM FULL`, `CLUSTER` and `SET TABLESPACE`
forms of `SC-MIG32` read statements the parser has no grammar for and need `scythe audit`. See the
[audit guide](/scythe/guide/audit/) for the audit-only catalog.

Two further families ship in their own registries and are **not** counted in the 82: the 11 `SC-PRV*`
[provenance rules](#provenance-rules-11) and the 13 `SC-DRF*` [schema drift rules](#schema-drift-rules-13).
Both fire only from `scythe check`, never from `scythe lint` or `scythe audit --list-rules`, so adding
them to the 82 would advertise rules those commands can never report. The `SC-PARSE*` [parse rules](#parse-rules-4)
are a third case: `SC-PARSE01`, `SC-PARSE02` and `SC-PARSE04` have their own registry, and
`scythe audit --list-rules` lists the two audit emits. Every rule count elsewhere in these docs refers to
the 82; the other families are always stated separately.

## Scythe rules (25)

### Safety

| Code | Name | Description | Default |
|------|------|-------------|---------|
| `SC-S01` | `update-without-where` | UPDATE without WHERE affects all rows | Error |
| `SC-S02` | `delete-without-where` | DELETE without WHERE affects all rows | Error |
| `SC-S03` | `no-select-star` | SELECT * makes queries fragile when columns change | Warn |
| `SC-S04` | `unused-params` | Declared parameter placeholders ($N) not all used | Warn |
| `SC-S05` | `missing-returning` | DML with :one/:many command should have a RETURNING clause (`:opt` does not trigger this rule) | Warn |
| `SC-S06` | `ambiguous-column-in-join` | SELECT with JOIN has unqualified column references | Warn |
| `SC-S07` | `unbound-sql-param` | SQL placeholder $N present in query body but absent from the generated parameter signature. A backstop: analysis rejects such a query first (`UNBOUND_PLACEHOLDER`, reported by `check` as `SC-PARSE02`), so this rule fires only if that check is bypassed | Error |
| `SC-S08` | `param-without-explicit-cast` | Parameter whose type is inferred only from a literal it is compared with (`$1 > 0` is an integer, `COALESCE($1, 'x')` is text); add an explicit cast: `$1::integer` on PostgreSQL, `CAST(? AS SIGNED)` on MySQL, `CAST(? AS INTEGER)` on SQLite, with the placeholder as the query writes it (a positional `?` is reported as `? (#N)`) and a decimal cast to the dialect's maximum precision (`CAST(? AS DECIMAL(65, 30))` on MySQL). A parameter with no type evidence at all (`$1 IS NULL`, `lower($1)`, `$1 \|\| $2`) fails analysis with `UNRESOLVED_TYPE`, reported as `SC-PARSE02` | Warn |

### Codegen

| Code | Name | Description | Default |
|------|------|-------------|---------|
| `SC-C01` | `missing-returns-annotation` | Query should have a @returns annotation (enforced by parser) | Off |
| `SC-C02` | `exec-with-returning` | :exec command but query has RETURNING clause -- returned rows will be discarded | Warn |
| `SC-C03` | `duplicate-query-names` | Multiple queries share the same @name | Error |

### Parse

| Code | Name | Description | Default |
|------|------|-------------|---------|
| `SC-PARSE03` | `misspelled-annotation` | Custom annotation that looks like a misspelling of a built-in one (`@nullible` for `@nullable`); names the suggested keyword | Warn |

### Naming

| Code | Name | Description | Default |
|------|------|-------------|---------|
| `SC-N01` | `prefer-snake-case-columns` | Column aliases should use snake_case | Warn |
| `SC-N02` | `prefer-snake-case-tables` | Table names should use snake_case | Warn |
| `SC-N03` | `query-name-convention` | Query name should start with an action verb | Warn |
| `SC-N04` | `consistent-alias-casing` | Table aliases should be lowercase | Warn |

### Antipattern

| Code | Name | Description | Default |
|------|------|-------------|---------|
| `SC-A01` | `not-equal-null` | Comparing with NULL using = or != always yields NULL; use IS NULL / IS NOT NULL | Error |
| `SC-A02` | `implicit-type-coercion` | Implicit type coercion may cause unexpected behavior | Off |
| `SC-A03` | `or-in-join-condition` | OR in JOIN ON condition usually prevents index usage | Warn |

### Performance

| Code | Name | Description | Default |
|------|------|-------------|---------|
| `SC-P01` | `order-without-limit` | ORDER BY without LIMIT may cause unnecessary sorting of large result sets; not reported when every row source of the query is a bounded CTE or derived table (see below) | Warn |
| `SC-P02` | `like-starts-with-wildcard` | LIKE pattern starting with % prevents index usage | Warn |
| `SC-P03` | `not-in-subquery` | NOT IN (SELECT ...) has unexpected NULL behavior; prefer NOT EXISTS | Warn |

`SC-P01` looks at the rows the final `ORDER BY` sorts. It stays silent when the query has its own
`LIMIT` or `FETCH FIRST`, or when every `FROM` and `JOIN` item is bounded: a CTE or derived table that has
a `LIMIT` (with a row count: `LIMIT ALL`, `LIMIT NULL` and a bare `OFFSET` do not count), `FETCH FIRST` or a T-SQL `TOP n` (not `TOP n PERCENT`), an aggregate without `GROUP BY`
(one row; a window such as `count(*) OVER ()` is not one), or a query that itself reads only bounded sources. A `UNION`, `INTERSECT` or `EXCEPT` is
bounded when both sides are. A join of bounded items is bounded by the product of their limits. Plain
tables, table functions and a recursive CTE's self-reference are never bounded, so a single unbounded
item in the `FROM` list keeps the warning.

### Style

| Code | Name | Description | Default |
|------|------|-------------|---------|
| `SC-T01` | `prefer-explicit-join` | Implicit join (FROM a, b WHERE ...) -- prefer explicit JOIN syntax | Warn |
| `SC-T02` | `prefer-coalesce-over-case` | CASE WHEN x IS NULL THEN y ELSE x END can be COALESCE(x, y) | Warn |
| `SC-T03` | `prefer-count-star` | COUNT(1) is equivalent to COUNT(*) -- prefer COUNT(*) for clarity | Warn |

### Parse

| Code | Name | Description | Default |
|------|------|-------------|---------|
| `SC-PARSE03` | `misspelled-annotation` | An unrecognised `-- @<name>` annotation is within edit distance of a supported annotation, so it was probably mistyped and had no effect | Warn |

## Configuration

Override severity per-rule or per-category in `scythe.toml`:

```toml
[lint.rules]
"SC-S03" = "error"      # Promote no-select-star to error
"SC-A02" = "warn"       # Enable implicit-type-coercion
"SC-T03" = "off"        # Disable prefer-count-star

[lint.categories]
safety = "error"         # All safety rules become errors
style = "off"            # Disable all style rules
```

Severity levels: `error`, `warn`, `off`.

Priority: per-rule override > per-category override > default severity.

## Provenance rules (11)

`SC-PRV*` rules compare an already-generated artifact's [provenance header](/scythe/guide/cli-reference/#provenance-verification)
against the current schema, queries, engine, backend, and scythe version -- plus, for `SC-PRV09` and
`SC-PRV10`, whether the config `scythe generate` would need is even constructible. They run only from
`scythe check` (no flag required) and are excluded from `scythe lint` and `scythe audit --list-rules` --
neither command reads generated files, so neither can ever produce one of these findings. They are not
part of the 25 scythe rules or the 82 built-in total quoted above.

| Code | Name | Description | Default |
|------|------|-------------|---------|
| `SC-PRV01` | `schema-drift` | Generated artifact was produced from a different schema than the one on disk | Error |
| `SC-PRV02` | `scythe-version-drift` | Generated artifact was produced by a different scythe version than the one running | Warn |
| `SC-PRV03` | `backend-drift` | Generated artifact was produced by a different backend than this target configures | Error |
| `SC-PRV04` | `engine-drift` | Generated artifact was produced for a different engine than this target configures | Error |
| `SC-PRV05` | `missing-provenance-header` | Generated artifact has no provenance header, so it cannot be checked for schema drift | Warn |
| `SC-PRV06` | `malformed-provenance-header` | Generated artifact's provenance header is missing one or more required fields | Warn |
| `SC-PRV07` | `unverifiable-provenance` | Generation target could not be verified: backend construction or artifact read failed | Warn |
| `SC-PRV08` | `query-drift` | Generated artifact's embedded query fingerprint differs from the current query set, or a generated per-file module that no query file maps to | Error |
| `SC-PRV09` | `gen-target-invalid` | A `[[sql.gen]]` target could not be constructed -- unresolvable target, backend/engine that will not build, manifest override or options that fail to apply, or an output path escaping the project root | Error |
| `SC-PRV10` | `empty-query-file` | A query file has content but produced zero `-- name:` / `-- @name` query blocks and is not a fragment library (a file of `-- @fragment` definitions, blank lines and plain comments) -- nothing in it was checked | Error |
| `SC-PRV11` | `options-drift` | Generated artifact was produced with different `[[sql.gen]]` options (derive list, serde flag, `row_type`, naming case, ...) or manifest overlay contents than this target now configures | Error |

All eleven `SC-PRV*` rules are ordinary registry rules: `scythe check` applies the same `[lint]` table
to the provenance registry that it applies to the SQL rules, so every severity is overridable and the
whole family is disableable.

```toml
[lint.rules]
"SC-PRV02" = "error"    # fail CI on scythe version drift too
"SC-PRV05" = "off"      # ignore artifacts with no provenance header

[lint.categories]
provenance = "off"      # skip provenance verification entirely
```

## Schema drift rules (13)

`SC-DRF*` rules compare the committed DDL against a live database's catalog. They run only from
[`scythe check --database-url`](/scythe/guide/cli-reference/#schema-drift) (PostgreSQL only) and are
likewise excluded from `scythe lint` and `scythe audit --list-rules`, and from the 25/82 counts above.

| Code | Name | Description | Default |
|------|------|-------------|---------|
| `SC-DRF01` | `table-missing-from-database` | Table declared in the DDL does not exist in the live database | Error |
| `SC-DRF02` | `table-missing-from-ddl` | Table exists in the live database but is not declared in the DDL | Warn |
| `SC-DRF03` | `column-missing-from-database` | Column declared in the DDL does not exist on the live table | Error |
| `SC-DRF04` | `column-missing-from-ddl` | Column exists on the live table but is not declared in the DDL | Error |
| `SC-DRF05` | `column-type-mismatch` | Column's DDL type does not match the type the live database reports | Error |
| `SC-DRF06` | `column-nullability-mismatch` | Column's DDL nullability does not match the live database | Error |
| `SC-DRF07` | `enum-values-mismatch` | Enum type's DDL value set does not match the live database | Error |
| `SC-DRF08` | `composite-missing-from-database` | Composite declared in the DDL does not exist in the live database | Error |
| `SC-DRF09` | `composite-missing-from-ddl` | Composite exists in the live database but is not declared in the DDL | Warn |
| `SC-DRF10` | `composite-field-missing-from-database` | Composite field declared in the DDL does not exist in the live database | Error |
| `SC-DRF11` | `composite-field-missing-from-ddl` | Composite field exists in the live database but is not declared in the DDL | Error |
| `SC-DRF12` | `composite-field-type-mismatch` | Composite field's DDL type does not match the live database | Error |
| `SC-DRF13` | `composite-field-nullability-mismatch` | Composite field's DDL nullability does not match the live database | Error |

`SC-DRF02` and `SC-DRF09` warn because live databases commonly carry objects the committed DDL never
declares. Every other rule describes a mismatch that can invalidate generated code, so it errors.

Drift severities come from the same `[lint]` table as every other rule:

```toml
[lint.rules]
"SC-DRF02" = "error"    # fail on any undeclared table
"SC-DRF04" = "warn"     # downgrade an undeclared column to a warning

[lint.categories]
drift = "off"           # skip drift checking entirely
```

## Parse rules (4)

The `SC-PARSE*` rules report SQL scythe could not parse or analyse. Each fires from a different set of commands:

| ID | Name | Fires from | Description | Default |
|----|------|------------|-------------|---------|
| `SC-PARSE01` | `unparseable-query` | `scythe check`, `scythe lint`, `scythe audit` | Query SQL text could not be parsed, so no rule could examine it | Error |
| `SC-PARSE02` | `unanalyzable-query` | `scythe check`, `scythe lint` | Query parsed but failed semantic analysis, so no rule could examine it | Error |
| `SC-PARSE03` | `misspelled-annotation` | `scythe check`, `scythe lint` | Unrecognised annotation is within edit distance 2 of a known annotation keyword | Warn |
| `SC-PARSE04` | `unanalysed-statement` | `scythe audit` only | A PostgreSQL maintenance statement the SQL parser has no grammar for was recognised by its leading keywords; it has no parse tree, so only the rules that read statement text (SC-MIG20, SC-MIG22, SC-MIG28 to SC-MIG32) examine it | Warn |

`SC-PARSE01`, `SC-PARSE02` and `SC-PARSE04` are not produced through `check_query`, so they live in their
own registry (category `parse`) and are not part of the 82. `SC-PARSE03` inspects a query that parsed and
analysed, so it sits in the default registry like every other query rule (category `codegen`).
`scythe audit --list-rules` and `--explain` list `SC-PARSE01`, `SC-PARSE03` and `SC-PARSE04`, but not
`SC-PARSE02`: audit never runs the analyzer. `scythe audit` itself fires only `SC-PARSE01` and `SC-PARSE04`.

`SC-PARSE04` is audit-only. The body of a `DO` block, like every other statement it reports, is never
audited, so a strict pipeline should set it to `error` and run `scythe audit --ignore-suppressions`, since an inline
`ignore[SC-PARSE04]` removes the finding (see the [audit guide](/scythe/guide/audit/#unparsed-maintenance-statements)).

Like every other rule, the parse rules are configurable, and `SC-PARSE04` can be suppressed inline with
`-- scythe-audit: ignore[SC-PARSE04]`:

```toml
[lint.rules]
"SC-PARSE04" = "error"  # exit 2 on any maintenance statement the audit could not examine

[lint.categories]
parse = "off"           # turn SC-PARSE01, SC-PARSE02 and SC-PARSE04 off
```

## Sqruff rules

Scythe integrates [sqruff](https://github.com/quarylabs/sqruff) for SQL formatting and style linting. Sqruff violations are prefixed with `SQ-` followed by the sqruff rule code.

| Category | Rules | Description |
|----------|-------|-------------|
| `AL` | AL01-AL09 | Aliasing rules |
| `AM` | AM01-AM09 | Ambiguity rules |
| `CP` | CP01-CP05 | Capitalization rules |
| `CV` | CV01-CV12 | Convention rules |
| `JJ` | JJ01 | Jinja rules |
| `LT` | LT01-LT15 | Layout rules |
| `RF` | RF01-RF06 | Reference rules |
| `ST` | ST01-ST12 | Structure rules |

### Selected sqruff rules

| Code | Name | Description |
|------|------|-------------|
| `SQ-AL01` | Implicit aliasing | Explicit aliasing with `AS` keyword |
| `SQ-AL02` | Implicit alias type | Column aliases should be explicit |
| `SQ-AM01` | Ambiguous DISTINCT | DISTINCT used with both DISTINCT and non-DISTINCT columns |
| `SQ-CP01` | Keyword capitalization | SQL keywords should be consistently capitalized |
| `SQ-CP02` | Identifier capitalization | Identifiers should be consistently cased |
| `SQ-CV02` | COALESCE vs IFNULL/NVL | Prefer COALESCE over vendor-specific functions |
| `SQ-LT01` | Layout spacing | **Excluded under both `scythe lint` and `scythe fmt`** (upstream sqruff bug splits compound operators like `>=` and `<@`) -- the one rule exclusion `scythe fmt` does not ignore |
| `SQ-LT02` | Indentation | Consistent indentation |
| `SQ-LT04` | Comma position | Leading or trailing commas consistently |
| `SQ-LT09` | SELECT targets | Each column on its own line |
| `SQ-RF02` | Qualified references | References should be qualified in JOINs |
| `SQ-ST05` | No CTEs | CTEs preferred over subqueries |

Sqruff rules are run via `scythe lint` and `scythe fmt`. Fixable violations are auto-corrected by `scythe fmt`.

Scythe prefixes every sqruff finding with `SQ-` in its own output (`SQ-LT02`), but `[lint.sqruff.rules]`
config keys use the bare sqruff code (`"LT02"`) -- see [Linting](/scythe/guide/linting/#sqruff-configuration).
