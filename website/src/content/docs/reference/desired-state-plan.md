---
title: Desired-state plan (design, v1 scope)
description: The scope of the planned plan/apply mode that diffs the schema files against a live PostgreSQL database.
---

Design for [#414](https://github.com/Goldziher/scythe/issues/414). Nothing below is a command yet; this page fixes
what the first release of the feature will and will not do. Only the introspection and comparison libraries exist so far.

## v1 scope

- PostgreSQL 12 and later only.
- Shadow-database approach: the schema files are executed in a scratch database, and that database and the live
  one are read with one catalog reader. The plan is the difference, object by object.
- The plan is JSON. Each step has an object, an operation, its SQL, and a destructive and a locking
  classification. `--allow-destructive`, `--allow-locking` and `--allow-security` gate the steps that carry them.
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
| `functions`      | schema, name, input types   | arguments, result, owner, `SECURITY DEFINER`, settings, definition  |
| `triggers`       | schema, table, name         | enabled state, `CREATE TRIGGER` text                                |
| `policies`       | schema, table, name         | permissive, command, roles, `USING`, `WITH CHECK`                   |
| `grants`         | object, column, grantee     | privilege and grant option (only when asked for)                    |
| `owner_revocations` | object, privilege        | default privileges an owner gave up (only with grants)              |
| `extension_state` | schema, object, member     | what a user can change on an extension's tables and functions       |
| `comments`       | object                     | the `COMMENT ON` text of every object above                         |
| `dependencies`   | both ends                   | which object needs which                                            |
| `unsupported`    | kind, schema, name          | what was found but is not modelled                                  |

Names are stored unquoted and quoted by whoever writes DDL. Types, expressions and definitions are the server's own
schema-qualified text. Objects an extension owns are left out. A partition's inherited copies of constraints,
indexes and triggers are left out; creating them on the parent creates them.

Privileges are the effective ones, the built-in defaults included (`EXECUTE` on a new function for `PUBLIC`, `USAGE`
on a new type), so that a `REVOKE` shows as a difference. The owner's own privileges are not listed; default ones an
owner gave up are in `owner_revocations`. A grantee is either `PUBLIC` or a role, since a role can be named
`"PUBLIC"`.

A column also carries its statistics target, storage, compression and attribute options. A comment on something the
model folds into another object (a constraint's index, an identity sequence, a partition's copy, a `NOT NULL`
constraint, a multirange type) is listed in `unsupported`.

A function is identified by its input argument types, as the server does. Argument names, `OUT` arguments, defaults
and the result type are read too: `CREATE OR REPLACE` cannot change them (a default can be added, not removed), so
such a change is a drop and a create. `SET` clauses in the definition are put in a fixed order.

`unsupported` holds aggregates, window functions, operators and operator classes, casts, collations, conversions,
text search objects, extended statistics, base types, rules, foreign tables, wrappers and servers, table
inheritance, typed tables, view column defaults, non-default replica identity, tablespace or access method,
a range whose multirange type is in another schema,
a sequence whose persistence differs from its table's, clustered indexes, storage parameters of constraint indexes
and of a partition's index, statistics targets of index expressions, column settings of materialized views, security
labels, a pending partition detach, `DEPENDS ON EXTENSION`, event triggers, publications,
subscriptions, access methods, languages, transforms, user mappings and, with grants, default privileges and
privileges on an extension's objects that differ from those recorded in `pg_init_privs` at installation. Those that
belong to the database rather than a schema are reported whatever schemas are selected. It also holds table state
the other lists leave out: disabled internal (foreign-key) triggers, a partition's trigger enabled differently from
its parent's, a `NOT VALID` or `NO INHERIT` `NOT NULL` constraint, and policies, triggers or row-level security on a
table an extension owns.

A user can also add columns, constraints and indexes to an extension's table, or change the owner, `SECURITY
DEFINER` or settings of its functions. One database does not say which of these the extension made itself, so they
are listed in `extension_state` and compared: both sides have the extension's own. A column there carries its type,
collation, storage, compression, nullability, default, identity or generation expression, statistics target and
attribute options.

Not read, and therefore never part of a plan: column order, names of `NOT NULL` constraints, comments on the
database, roles, languages and other objects outside the lists, sequence and identity current values, rows, roles,
database and role settings, and privileges on the database, languages, parameters and foreign objects.

The server's deparsers read the current catalog rather than the transaction's snapshot, so DDL running during a read
can make one return nothing. The read then fails rather than take the object to have no expression.

## Comparison (stage 2)

### Where the schema files run

Schema files can hold statements that act on the whole server, not one database: `CREATE`, `ALTER` and `DROP ROLE`,
role grants, `ALTER SYSTEM`, `GRANT ... ON DATABASE`. A scratch database does not contain them.

- By default the shadow database is on a separate, disposable server of the target's major version, given by its own
  connection string. The planner refuses when it is the target server: before anything is created by the same
  `pg_control_system()` identifier or, where that is not readable, the same address and port, and after the shadow
  database is created by looking for it in the target's `pg_database`, which also catches a forwarder or a socket.
  Roles the live catalog names and the server lacks are created `NOLOGIN` there. A connecting role that is no
  superuser is granted them (`WITH INHERIT TRUE, SET TRUE` from PostgreSQL 16), so that the files can give them
  objects; as on any server, a new owner also needs `CREATE` on the schema.
- Running on the target server is an explicit opt-in. The files then run as a dedicated role, not through `SET ROLE`,
  that is not a superuser, has none of `CREATEROLE`, `CREATEDB`, `REPLICATION` and `BYPASSRLS`, is a member of no
  role and holds no `ADMIN OPTION`. The planner checks this and refuses otherwise. A file that needs more fails.
  Ownership cannot be managed in this mode.

The plan itself never contains a statement that acts on the whole server. A schema file that manages roles, role
memberships, databases or tablespaces, grants on a database, tablespace or parameter, runs `ALTER SYSTEM` or
`COPY ... PROGRAM`, is therefore refused before it runs.

**Schema files are trusted input.** The refusal guards against accidents and is no security boundary: code inside a
`DO` block or a function is not inspected, runs with the rights of the connecting role, and can reach any server,
the live database included, for example through `dblink`.

The shadow database is created from `template0` and dropped afterwards. A plan refuses two catalogs whose
`server_major` differs.

The files run in the order given, on one session, one statement at a time, as `psql` would run them; psql
meta-commands are not understood. Each statement is sent with the extended protocol, so the server rejects a second
command in it. Files that hold no statement, or leave a transaction open, are an error rather than an empty desired
state. The shadow database is dropped also after a failure or when the caller gives up, which stops the files. A
killed process leaves a `scythe_shadow_*` database behind; from PostgreSQL 14 the server notices that its client is
gone and stops the statement that was running.

`scythe_inspect::compare_with_schema_files` returns both catalogs with their difference, and `scythe_inspect::plan::diff`
compares two catalogs without a database.

### Matching

- Both sides are read with the same schemas. The live side is always read with `grants: true`, whether or not
  grants are managed, so that owners and privileges can be put back (see below).
- Objects are matched by the identity column above. A match with different content is an alter or a replace, an
  object only in the desired catalog a create, one only in the live catalog a drop.
- Functions are matched by name and input argument types. A difference `CREATE OR REPLACE` cannot express is a
  `recreate`: the drop comes before the create.
- An extension is read whichever schema it is in, and one the files do not name is dropped only from a selected
  schema. A selected schema may exist on one side only; one that exists on neither is an error.
- The server does not always print its own text back unchanged: a restored `pg_dump` of `x IN (...)` on a `varchar`
  column carries other casts than the original. A view query, check or exclusion constraint, index, domain check,
  policy expression, trigger, column default or generation expression that differs is therefore created once more in
  the shadow database from both sides, rolled back, and compared again. When they agree, the desired catalog carries
  the live text. Function bodies are compared as printed.
- Only what differs is reported. Replacing or recreating a table, view, type, function or column can take what depends
  on it along, but a dependent that does not differ is not a change: much is replaced in place and keeps it. The plan
  works out from the live catalog what has to be dropped and created again.
- A validated constraint satisfies a desired `NOT VALID` one, and a valid index a desired invalid one.
- Row-level-security flags, owners, privileges and comments are changes of the object that carries them.
- The `public` schema of the desired state is that of `template0` as the schema files leave it.
- Columns are matched by name within a table. A partition's column is compared where its default, `NOT NULL` or
  generation expression differs from the parent's, on either side; otherwise the parent's step covers it.
- Owners are compared only with ownership enabled. The shadow database's objects belong to the role that ran the
  schema files unless the files set an owner.
- Privileges are compared only with grants enabled. Those of an object's owner are not listed, and live and shadow
  owners may differ, so with ownership off a desired grant to the live owner is ignored.
- A dependency may point outside the selected schemas. Such an object is taken to exist and is not planned.
- `extension_state` entries that differ are reported like unsupported objects, for extensions both sides have.
- Any `unsupported` entry, on either side, stops the plan with exit code 2. Those listed only with grants (default
  and extension privileges) stop it only when grants are managed.

### Replacing an object

A drop and create loses the object's owner and privileges. Whether or not ownership and grants are managed, the plan
restores the live object's owner, grants and `owner_revocations` in the same transaction, after revoking whatever the
new object got by default. Managed ownership or grants then take the desired values instead.

A new object has no live state to restore: it belongs to the applying role, and a function is executable by `PUBLIC`.
A new or newly `SECURITY DEFINER` function therefore runs with the applier's rights. Such a step is a security change,
and the plan refuses it unless the desired state names the function's owner (ownership managed) or
`--allow-security` is given. Its default `EXECUTE` is revoked in the transaction that creates it unless the
desired state grants it to `PUBLIC`.

## Plan format (stage 3)

A plan records `format_version`, the server major version, the options it was made with, the fingerprint and the
steps. A step names its object with the `ObjectRef` that `dependencies` uses, and carries its phase, operation
(create, alter, replace, drop), SQL statements, classification and whether it can run in a transaction.

- The fingerprint is a SHA-256 of the serialised live `ObjectCatalog`. Any change to anything read invalidates the
  plan.
- Destructive: dropping a table, column, type, schema, sequence or materialized view, and a column type change that
  is not binary coercible.
- Security: every step that can widen access. Creating or altering a policy, dropping one (a restrictive one
  included), disabling or un-forcing row-level security, adding a grant, a new or changed `SECURITY DEFINER`
  function, changing or resetting a function's `search_path`, resetting a view's `security_invoker` or
  `security_barrier`, disabling a trigger and changing an owner. The planner does not try to prove a change only
  narrows. `--allow-security` gates these steps.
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

A new table is committed together with its row-level security, policies and privileges, and a replaced object with
its owner and privileges: no step that can be run in a transaction is visible to others before those that protect it.
Where a step cannot run in a transaction, it comes after the commit that protects its object.

`apply` takes an advisory lock, reads the live catalog again and refuses on a fingerprint mismatch. It sets
`lock_timeout`, and runs the steps in one transaction except those PostgreSQL does not allow in one. A new enum value
is committed before anything uses it.

## CLI (stage 5)

`scythe plan` and `scythe apply`. `plan` exits 0 with no changes, 1 on an error and 2 when changes are pending or an
object is unsupported. Destructive, locking and security steps need their `--allow-*` flag to be applied.
