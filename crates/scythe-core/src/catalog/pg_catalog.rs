//! The PostgreSQL system catalog relations a query may read without declaring them: their real
//! column names and types, resolved as a fallback after every relation the schema declares.

use std::sync::OnceLock;

use ahash::AHashMap;

use super::{Column, RelationKind, Table};

// `name type` pairs; a trailing `?` on the type marks a nullable column. Names, `"char"` and
// `pg_node_tree` are text; `oid`, `reg*` and `xid` map to int64 in the type conversion.
const RELATIONS: &[(&str, &str)] = &[
    (
        "pg_trigger",
        "oid oid, tgrelid oid, tgparentid oid, tgname text, tgfoid oid, tgtype smallint, tgenabled text, \
         tgisinternal boolean, tgconstrrelid oid, tgconstrindid oid, tgconstraint oid, tgdeferrable boolean, \
         tginitdeferred boolean, tgnargs smallint, tgattr smallint[], tgargs bytea, tgqual text?, \
         tgoldtable text?, tgnewtable text?",
    ),
    (
        "pg_proc",
        "oid oid, proname text, pronamespace oid, proowner oid, prolang oid, procost real, prorows real, \
         provariadic oid, prosupport regproc, prokind text, prosecdef boolean, proleakproof boolean, \
         proisstrict boolean, proretset boolean, provolatile text, proparallel text, pronargs smallint, \
         pronargdefaults smallint, prorettype oid, proargtypes oid[], proallargtypes oid[]?, proargmodes text[]?, \
         proargnames text[]?, proargdefaults text?, protrftypes oid[]?, prosrc text, probin text?, \
         prosqlbody text?, proconfig text[]?, proacl text[]?",
    ),
    (
        "pg_class",
        "oid oid, relname text, relnamespace oid, reltype oid, reloftype oid, relowner oid, relam oid, \
         relfilenode oid, reltablespace oid, relpages integer, reltuples real, relallvisible integer, \
         reltoastrelid oid, relhasindex boolean, relisshared boolean, relpersistence text, relkind text, \
         relnatts smallint, relchecks smallint, relhasrules boolean, relhastriggers boolean, \
         relhassubclass boolean, relrowsecurity boolean, relforcerowsecurity boolean, relispopulated boolean, \
         relreplident text, relispartition boolean, relrewrite oid, relfrozenxid xid, relminmxid xid, \
         relacl text[]?, reloptions text[]?, relpartbound text?",
    ),
    ("pg_namespace", "oid oid, nspname text, nspowner oid, nspacl text[]?"),
    (
        "pg_type",
        "oid oid, typname text, typnamespace oid, typowner oid, typlen smallint, typbyval boolean, typtype text, \
         typcategory text, typispreferred boolean, typisdefined boolean, typdelim text, typrelid oid, \
         typsubscript regproc, typelem oid, typarray oid, typinput regproc, typoutput regproc, \
         typreceive regproc, typsend regproc, typmodin regproc, typmodout regproc, typanalyze regproc, \
         typalign text, typstorage text, typnotnull boolean, typbasetype oid, typtypmod integer, \
         typndims integer, typcollation oid, typdefaultbin text?, typdefault text?, typacl text[]?",
    ),
    (
        "pg_attribute",
        "attrelid oid, attname text, atttypid oid, attstattarget integer?, attlen smallint, attnum smallint, \
         attndims integer, attcacheoff integer, atttypmod integer, attbyval boolean, attalign text, \
         attstorage text, attcompression text, attnotnull boolean, atthasdef boolean, atthasmissing boolean, \
         attidentity text, attgenerated text, attisdropped boolean, attislocal boolean, attinhcount integer, \
         attcollation oid, attacl text[]?, attoptions text[]?, attfdwoptions text[]?",
    ),
    (
        "pg_index",
        "indexrelid oid, indrelid oid, indnatts smallint, indnkeyatts smallint, indisunique boolean, \
         indnullsnotdistinct boolean, indisprimary boolean, indisexclusion boolean, indimmediate boolean, \
         indisclustered boolean, indisvalid boolean, indcheckxmin boolean, indisready boolean, \
         indislive boolean, indisreplident boolean, indkey smallint[], indcollation oid[], indclass oid[], \
         indoption smallint[], indexprs text?, indpred text?",
    ),
    (
        "pg_constraint",
        "oid oid, conname text, connamespace oid, contype text, condeferrable boolean, condeferred boolean, \
         convalidated boolean, conrelid oid, contypid oid, conindid oid, conparentid oid, confrelid oid, \
         confupdtype text, confdeltype text, confmatchtype text, conislocal boolean, coninhcount integer, \
         connoinherit boolean, conkey smallint[]?, confkey smallint[]?, conpfeqop oid[]?, conppeqop oid[]?, \
         conffeqop oid[]?, confdelsetcols smallint[]?, conexclop oid[]?, conbin text?",
    ),
    (
        "pg_extension",
        "oid oid, extname text, extowner oid, extnamespace oid, extrelocatable boolean, extversion text, \
         extconfig oid[]?, extcondition text[]?",
    ),
    (
        "pg_policy",
        "oid oid, polname text, polrelid oid, polcmd text, polpermissive boolean, polroles oid[], \
         polqual text?, polwithcheck text?",
    ),
    (
        "pg_roles",
        "rolname text, rolsuper boolean, rolinherit boolean, rolcreaterole boolean, rolcreatedb boolean, \
         rolcanlogin boolean, rolreplication boolean, rolconnlimit integer, rolpassword text?, \
         rolvaliduntil timestamptz?, rolbypassrls boolean, rolconfig text[]?, oid oid",
    ),
    ("pg_am", "oid oid, amname text, amhandler regproc, amtype text"),
];

fn parse_columns(spec: &str) -> Vec<Column> {
    spec.split(',')
        .map(|part| {
            let (name, sql_type) = part.trim().split_once(' ').expect("`name type` pair");
            let (sql_type, nullable) = sql_type.strip_suffix('?').map_or((sql_type, false), |t| (t, true));
            Column {
                name: name.to_string(),
                sql_type: sql_type.to_string(),
                nullable,
                default: None,
                primary_key: false,
                quoted: false,
            }
        })
        .collect()
}

fn relations() -> &'static AHashMap<&'static str, Table> {
    static TABLES: OnceLock<AHashMap<&'static str, Table>> = OnceLock::new();
    TABLES.get_or_init(|| {
        RELATIONS
            .iter()
            .map(|(name, spec)| {
                let mut table = Table::base(parse_columns(spec), (*name).to_string(), false);
                table.kind = RelationKind::Table;
                (*name, table)
            })
            .collect()
    })
}

/// The built-in system relation `name` (`pg_class` or `pg_catalog.pg_class`), if it is one.
pub(super) fn builtin_relation(name: &str) -> Option<&'static Table> {
    let lower = name.to_lowercase();
    let bare = lower.strip_prefix("pg_catalog.").unwrap_or(&lower);
    relations().get(bare)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_relation_spec_parses() {
        for (name, table) in relations() {
            assert!(!table.columns.is_empty(), "{name}");
        }
        assert_eq!(relations().len(), RELATIONS.len());
    }
}
