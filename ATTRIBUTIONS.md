# Attributions

scythe is licensed under MIT (see `LICENSE`). This file lists external projects
whose ideas or detection patterns informed scythe's design, even when no source
code was copied.

## Inspirations

### supabase/splinter

Detection patterns for several `scythe audit` Postgres rules are inspired by
the runtime lint catalog in [supabase/splinter](https://github.com/supabase/splinter).
Splinter runs its lints as SELECT queries against `pg_catalog` and
`information_schema` on a live database; scythe runs the equivalent
detections at lint time against the `sqlparser` AST of a migration script.

splinter is licensed under the PostgreSQL License (Copyright (c) 2024,
Supabase). **No source code is copied from splinter.** Each rule is a
clean-room reimplementation of the published detection logic, so no splinter
code is part of scythe and none of the license's terms attach to it; this
notice credits the prior art and does not relicense anything.

Rules inspired by splinter lints:

| scythe rule | splinter lint | Adaptation |
|---|---|---|
| SC-SEC12 function-search-path-mutable | 0011_function_search_path_mutable | Lint-time check on `CreateFunction.set_params` instead of runtime `pg_proc.proconfig`. Complementary to existing SC-SEC10 (which owns the escalating `SECURITY DEFINER` case at `error`); SC-SEC12 covers the general invoker case at `warn`. |
| SC-MIG19 unsupported-reg-types | 0018_unsupported_reg_types | Lint-time check on `CREATE TABLE` / `ALTER TABLE ADD COLUMN` column types instead of runtime `pg_attribute` scan. Same banned-type set (regcollation, regconfig, regdictionary, regnamespace, regoper, regoperator, regproc, regprocedure); regclass is exempt. |
| SC-RLS01 policy-references-user-metadata | 0015_rls_references_user_metadata | AST walk of `CreatePolicy.using` / `.with_check` for substring `user_metadata`, instead of runtime `pg_policies.qual` regex. |
| SC-RLS02 policy-always-permissive | 0024_rls_policy_always_true | Typed-AST tautology detection over `Expr::Value(Boolean(true))` and `BinaryOp Eq(Value, Value)` with matching operands, ignoring casts (`NULL` denies every row and is not a tautology), instead of runtime string normalisation. Same exclusions: SELECT-only policies and RESTRICTIVE policies are not flagged. |
| SC-RLS03 policy-uses-uncached-auth-function | 0003_auth_rls_initplan | Typed-AST walk of `CreatePolicy.using` / `.with_check` for `Expr::Function` calls to `auth.uid` / `auth.jwt` / `auth.role` / `auth.email` / `current_setting`, stopping at `Expr::Subquery` boundaries (the `(select …)` wrapping is the safe form). Splinter uses substring matching with negative-pattern carve-outs for the wrapped form. |

Detection patterns from splinter lints that cannot be ported to the static
audit pipeline because they require live catalog state are implemented in the
`scythe inspect` command instead.

#### Live inspection rules inspired by splinter (scythe-inspect)

| scythe rule | splinter lint | Adaptation |
|---|---|---|
| SC-INS01 missing-fk-index | 0001_unindexed_foreign_keys | `pg_constraint` + `pg_index` join, grouping FK columns and asserting a covering index: valid, not partial, btree or hash, with the FK columns as its first key columns in any order. |
| SC-INS02 policy-exists-rls-disabled | 0007_policy_exists_rls_disabled | `pg_class` + `pg_policy` join filtering `NOT relrowsecurity`. Splinter's same shape. |
| SC-INS03 duplicate-index | 0009_duplicate_index | `pg_index` rows grouped by table, access method, key columns, operator classes, collations, options, uniqueness, expressions, predicate and storage parameters (not by name), HAVING `count(*) > 1`. Skips partition-inherited indexes and tables owned by an extension. Splinter's same shape. |
| SC-INS04 no-primary-key | 0004_no_primary_key | `pg_class` WHERE no `pg_index.indisprimary` exists. Skips inheritance children (`pg_inherits`) and partitioned parents (`relkind = 'p'`). Splinter's same detection shape. |
| SC-INS05 rls-enabled-no-policy | 0008_rls_enabled_no_policy | `pg_class` WHERE `relrowsecurity = true` AND no `pg_policy.polrelid` exists. Mirror of SC-INS02. Splinter's same shape. |
| SC-INS06 multiple-permissive-policies | 0006_multiple_permissive_policies | `pg_policy` GROUP BY (schema, table, role via `unnest(polroles)`, command `polcmd`) HAVING `count(*) > 1` WHERE `polpermissive = true`. Public-role case handled via `'{0}'::oid[]` sentinel. |
| SC-INS07 security-definer-view | 0010_security_definer_view | `pg_views` + `pg_class.reloptions` check for `security_invoker=true`. Requires PG 15+ (gated by `min_pg_version = 15`). Splinter's same detection principle. |
| SC-INS08 function-search-path-mutable-live | 0011_function_search_path_mutable | Runtime counterpart of static SC-SEC12. `pg_proc` WHERE `prosecdef = true` AND `proconfig` array contains no element LIKE `'search_path=%'`. Covers SECURITY DEFINER functions not caught statically. |
| SC-INS09 extension-in-public | 0014_extension_in_public | `pg_extension` JOIN `pg_namespace` WHERE `nspname = 'public'`. Projects `extname` and `extversion`. Splinter's same shape. |
| SC-INS10 rls-disabled-in-public | 0013_rls_disabled_in_public | `pg_class` WHERE `relkind` is `r` or `p` AND `relrowsecurity = false`, excluding inheritance and partition children, in the schemas of `[inspect].api_schemas` (default `public`). |
| SC-INS15 unused-index | 0005_unused_index | `pg_stat_user_indexes` WHERE `idx_scan = 0`, excluding unique, primary-key, exclusion, replica-identity and constraint-backing indexes, and an index that is the last cover of a foreign key's referencing columns (SC-INS01's covering rule: valid, not partial, btree or hash, leading with the FK columns; another cover counting only if SC-INS15 does not report it), with a minimum size and a minimum statistics age (`pg_stat_database.stats_reset`, else the postmaster start time) as `[inspect]` thresholds. |
| SC-INS17 rls-policy-always-true | 0024_rls_policy_always_true | Reads `pg_get_expr(polqual / polwithcheck)` and applies the typed-AST tautology predicate shared with SC-RLS02 (`scythe_lint::audit::policy_expr`), restricted to permissive policies on write commands, at warn instead of error when no PUBLIC, `anon` or `authenticated` role can reach the policy. |
| SC-INS18 rls-policy-references-user-metadata | 0015_rls_references_user_metadata | Substring test for `user_metadata` over the deparsed policy expressions, the same predicate as SC-RLS01. |
| SC-INS19 rls-policy-uncached-auth-function | 0003_auth_rls_initplan | Typed-AST walk over the parsed deparsed policy expressions, the same predicate as SC-RLS03, stopping at scalar-subquery boundaries. |
| SC-INS22 materialized-view-in-public | 0016_materialized_view_in_api | `pg_class` WHERE `relkind = 'm'` in the configured `api_schemas` with `SELECT` granted to `PUBLIC` (`aclexplode` over `relacl`) or held by `anon` or `authenticated` directly or through inherited roles (`has_table_privilege`). |
| SC-INS23 foreign-table-in-public | 0017_foreign_table_in_api | Same shape as SC-INS22 for `relkind = 'f'`. |
| SC-INS24 extension-version-outdated | 0022_extension_versions_outdated | `pg_extension.extversion` compared with `pg_available_extensions.default_version`; compared for difference, since versions are free-form strings. |
| SC-INS25 table-bloat | 0020_table_bloat | Dead-tuple share from `pg_stat_user_tables` (`n_dead_tup / (n_live_tup + n_dead_tup)`) above a threshold, for tables above a minimum size. An estimate from statistics, not a `pgstattuple` measurement. |
| SC-INS26 sensitive-columns-exposed | 0023_sensitive_columns_exposed | Columns of tables in the configured `api_schemas` whose names hold a pattern from the SC-SEC07 list as a whole `_`-delimited word, with RLS disabled and `SELECT` readable by `anon`, `authenticated` or `PUBLIC`. |
| SC-INS27 unsupported-reg-types-live | 0018_unsupported_reg_types | `pg_attribute` scan for the banned reg* type set shared with SC-MIG19 (`regclass` exempt), including arrays of those types. |
