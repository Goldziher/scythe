---
title: Desired-state plan (design, v1 scope)
description: The scope of the planned plan/apply mode that diffs the schema files against a live PostgreSQL database.
---

Design for [#414](https://github.com/Goldziher/scythe/issues/414). Nothing below is a command yet; this page fixes
what the first release of the feature will and will not do. It lands in stages: catalog introspection, diff, plan
format, apply, CLI.

## v1 scope

- PostgreSQL only.
- Shadow-database approach: the schema files are executed in a scratch database, and that database and the live
  one are read with one catalog reader. The plan is the difference, by object kind.
- The plan is JSON. Each step has a type, an operation, and a destructive and a locking classification.
  `--allow-destructive` and `--allow-locking` gate the steps that carry them.
- The plan has a fingerprint of the live catalog it was computed from. `apply` reads the catalog again and refuses
  to run if the fingerprint differs.
- DDL is emitted in phases rather than one topological sort: types, tables, columns, functions, indexes,
  constraints, triggers, row-level security, policies, grants; drops last.
- An object kind the planner cannot diff is reported and the command exits 2, never silently ignored.
- No rename detection: a rename is a drop and a create.
- Grants and ownership are opt-in.

## Catalog introspection (stage 1)

`scythe_inspect::introspect_objects` reads what `schema_diff` omits into a sorted, serialisable `ObjectCatalog`:
extensions, per-table `ENABLE`/`FORCE ROW LEVEL SECURITY`, policies, functions and procedures (owner,
`SECURITY DEFINER`, per-function settings such as `search_path`, full definition), user triggers and, when asked
for, explicit grants. It reads in one `REPEATABLE READ` read-only transaction with `search_path = pg_catalog`, as
`scythe snapshot` does, and leaves out objects an extension owns. Privileges the owner holds implicitly are not
reported as grants.
