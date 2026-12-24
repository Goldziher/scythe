---
title: Desired-state plan (design, v1 scope)
description: The scope of the planned plan/apply mode that diffs the schema files against a live PostgreSQL database.
---

Design for [#414](https://github.com/Goldziher/scythe/issues/414). Nothing below is a command yet; this page fixes
what the first release of the feature will and will not do. Only the introspection and comparison libraries exist so
far.

## v1 scope

- PostgreSQL 12 and later only.
- Shadow-database approach: the schema files are executed in a scratch database, and that database and the live
  one are read with one catalog reader. The plan is the difference, object by object.
- The plan is JSON. Each step has an object, an operation, its SQL, and a destructive and a locking
  classification. `--allow-destructive` and `--allow-locking` gate the steps that carry them.
- The plan has a fingerprint of the live catalog it was computed from. `apply` reads the catalog again and refuses
  to run if the fingerprint differs.
- DDL is emitted in phases, with dependencies between objects taking precedence over the phase order.
- An object the planner cannot diff is reported and the command exits 2, never silently ignored.
- No rename detection: a rename is a drop and a create.
- Grants and ownership are opt-in.

The work lands in six stages: catalog introspection ([#419](https://github.com/Goldziher/scythe/issues/419)),
shadow database and comparison ([#420](https://github.com/Goldziher/scythe/issues/420)), plan format
([#421](https://github.com/Goldziher/scythe/issues/421)), apply
([#422](https://github.com/Goldziher/scythe/issues/422)), CLI
([#423](https://github.com/Goldziher/scythe/issues/423)) and qualification against a real schema
([#424](https://github.com/Goldziher/scythe/issues/424)).

## Catalog introspection (stage 1)

`scythe_inspect::introspect_objects` reads a database into a sorted, serialisable `ObjectCatalog`. It reads in one
`REPEATABLE READ` read-only transaction with `search_path = pg_catalog` and fixed `DateStyle`, `IntervalStyle`,
`TimeZone`, float, `bytea` and quoting settings, so the same database reads the same for every role and session. It
needs no superuser.

| List             | An object is identified by  | Holds                                                               |
| ---------------- | --------------------------- | ------------------------------------------------------------------- |
| `schemas`        | name                        | owner                                                               |
| `extensions`     | name                        | schema, version; `plpgsql` is left out                              |
| `types`          | schema, name                | owner; enum labels, domain, composite fields or range               |
| `sequences`      | schema, name                | owner, parameters, `OWNED BY`; not those of identity columns        |
| `tables`         | schema, name                | owner, persistence, storage parameters, partitioning, columns       |
| `table_security` | schema, table               | `ENABLE` and `FORCE ROW LEVEL SECURITY`                             |
| `constraints`    | schema, table, name         | primary key, unique, check, foreign key, exclusion; validity        |
| `indexes`        | schema, name                | `CREATE INDEX` text, validity; not those a constraint owns          |
| `views`          | schema, name                | owner, materialized, `security_invoker` and other options, query    |
| `functions`      | schema, name, argument list | owner, language, `SECURITY DEFINER`, settings, full definition      |
| `triggers`       | schema, table, name         | enabled state, `CREATE TRIGGER` text                                |
| `policies`       | schema, table, name         | permissive, command, roles, `USING`, `WITH CHECK`                   |
| `grants`         | object, column, grantee     | privilege and grant option (only when asked for)                    |
| `dependencies`   | both ends                   | which object needs which                                            |
| `unsupported`    | kind, schema, name          | what was found but is not modelled                                  |

Names are stored unquoted and quoted by whoever writes DDL. Types, expressions and definitions are the server's own
schema-qualified text. Objects an extension owns are left out. A partition's inherited copies of constraints,
indexes and triggers are left out; creating them on the parent creates them.

Privileges are the effective ones, the built-in defaults included (`EXECUTE` on a new function for `PUBLIC`, `USAGE`
on a new type), so that a `REVOKE` shows as a difference. The owner's own privileges are not listed.

`unsupported` holds aggregates, window functions, operators and operator classes, casts, collations, conversions,
text search objects, extended statistics, base types, rules, foreign tables, wrappers and servers, table
inheritance, typed tables, view column defaults, non-default replica identity, tablespace or access method,
unlogged sequences, clustered indexes, storage parameters of constraint indexes, event triggers, publications,
subscriptions, access methods, languages, transforms, user mappings and, with grants, default privileges. Those that
belong to the database rather than a schema are reported whatever schemas are selected. It also holds table state
the other lists leave out: disabled internal (foreign-key) triggers, a partition's trigger enabled differently from
its parent's, a `NOT VALID` or `NO INHERIT` `NOT NULL` constraint, and policies, triggers or row-level security on a
table an extension owns.

Not read, and therefore never part of a plan: comments, security labels, column order, column storage, compression
and statistics targets, names of `NOT NULL` constraints, sequence and identity current values, rows, roles,
database and role settings, privileges on the database, languages, parameters, foreign objects and extension
objects, and indexes a user added to an extension's table.

The server's deparsers read the current catalog rather than the transaction's snapshot, so DDL running during a read
can make it fail; it does not return a partial definition.

## Comparison (stage 2)

`scythe_inspect::compare_with_schema_files` reads the live database, builds the desired state and returns both
catalogs with their difference. `scythe_inspect::plan::diff` compares two catalogs without a database.

### Shadow database

- It runs on a separate, disposable server of the target's major version; there is no implicit default. A server
  with the target's system identifier is refused.
- The target's own server is an explicit opt-in, and then the role that runs the files, and every role it can
  become, has to lack `SUPERUSER` and `CREATEROLE`.
- It is created from `template0`, needs `CREATEDB`, and is dropped afterwards, also after a failure; a killed
  process leaves a `scythe_shadow_*` database behind.
- The schema files run in the order given, on one session, one statement at a time, as `psql` would run them. psql
  meta-commands are not understood.
- The shadow database is not a sandbox. The files are trusted input. Statements that change the whole cluster
  (roles, role memberships, databases, tablespaces, `ALTER SYSTEM`) are refused, so roles are created outside the
  schema files, but code inside a `DO` block or a function is not inspected.
- Files that hold no statement, or leave a transaction open, are an error rather than an empty desired state.
- A plan refuses two catalogs whose `server_major` differs.

### Matching

- Both sides are read with the same `IntrospectOptions`, except that extensions are read whichever schema they are
  in. An extension the files do not name is dropped only from a selected schema.
- A selected schema may exist on one side only. One that exists on neither is an error.
- Objects are matched by the identity column above, functions by name and input argument types. A match with
  different content is an alter or a replace, an object only in the desired catalog a create, one only in the live
  catalog a drop. A replace is issued as `CREATE OR REPLACE` where the server allows it, otherwise as a drop and a
  create, which loses the object's privileges and owner unless the plan sets them again.
- Columns are matched by name within a table. Columns of a partition follow its parent's; a default, `NOT NULL` or
  generation expression that differs from the parent's on either side is compared, and planned on the partition
  after the parent's changes.
- The live side's owners and privileges are always read, also when they are not compared, so that an object dropped
  and created again gets them back.
- A validated constraint satisfies a desired `NOT VALID` one, and a valid index a desired invalid one.
- Row-level-security flags, owners and privileges are changes of the object that carries them.
- Owners are compared only with ownership enabled. The shadow database's objects belong to the role that ran the
  schema files unless the files set an owner.
- Privileges of an object's owner are not listed. With ownership off, the live and shadow owners may differ, so a
  privilege of either of them on that object is ignored.
- A dependency may point outside the selected schemas. Such an object is taken to exist and is not planned.
- The `public` schema of the desired state is that of `template0` as the schema files leave it. Files that harden
  it have to say so, or the plan restores the server's defaults.
- Any `unsupported` entry, on either side, stops the plan with exit code 2.

## Plan format (stage 3)

A plan records `format_version`, the server major version, the options it was made with, the fingerprint and the
steps. A step names its object with the `ObjectRef` that `dependencies` uses, and carries its phase, operation
(create, alter, replace, drop), SQL statements, classification and whether it can run in a transaction.

- The fingerprint is a SHA-256 of the serialised live `ObjectCatalog`. Any change to anything read invalidates the
  plan.
- Destructive: dropping a table, column, type, schema, sequence or materialized view, a column type change that is
  not binary coercible, and dropping a policy or disabling or un-forcing row-level
  security). Adding a grant is not destructive, but the plan marks it as a security change.
- Locking: a step that holds a lock blocking writes for longer than a catalog update, such as a table rewrite, a
  non-concurrent index build or validating a constraint.

## Ordering and apply (stage 4)

Phases, in order: schemas, extensions, types, sequences, tables, columns, functions, views, indexes, constraints,
triggers, row-level security, policies, ownership, grants, drops. Steps are sorted topologically over the
dependency edges of both catalogs (desired for creates, live and reversed for drops), taking the lowest ready phase
first. So a function a column default calls is created before that column, and a function returning a table's rows
after the table. A drop that another step needs out of the way, such as a view over a column whose type changes,
comes before that step rather than last. Cycles are broken by separate steps: foreign keys and column defaults are
added after both ends exist, and `check_function_bodies` is off.

`apply` takes an advisory lock, reads the live catalog again and refuses on a fingerprint mismatch. It sets
`lock_timeout`, and runs the steps in one transaction except those PostgreSQL does not allow in one. A new enum value
is committed before anything uses it. New functions have their default `EXECUTE` revoked in the transaction that
creates them when the desired state does not grant it.

## CLI (stage 5)

`scythe plan` and `scythe apply`. `plan` exits 0 with no changes, 1 on an error and 2 when changes are pending or an
object is unsupported. Destructive and locking steps need their `--allow-*` flag to be applied.
