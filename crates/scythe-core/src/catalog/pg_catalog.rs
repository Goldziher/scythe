//! The PostgreSQL system relations a query may read without declaring them: `pg_catalog` tables and
//! views and the `information_schema` views, resolved after every relation the schema declares.
//!
//! The columns are those of PostgreSQL 19, with the type and `NOT NULL` flag `pg_attribute` reports
//! (views report every column as nullable). `scythe-inspect`'s `system_catalog_live` test compares
//! them with a running server. Do not edit `RELATIONS` by hand: its `regenerate_built_in_relations`
//! test rewrites it.

use std::sync::OnceLock;

use ahash::AHashMap;

use super::{Column, Table};

/// The relations of `pg_catalog` in [`RELATIONS`] that are views.
const VIEWS: [&str; 4] = ["pg_indexes", "pg_roles", "pg_tables", "pg_views"];

// `name type` pairs as `format_type` prints them; a trailing `?` marks a nullable column.
const RELATIONS: &[(&str, &str)] = &[
    (
        "information_schema.check_constraints",
        "constraint_catalog sql_identifier?, constraint_schema sql_identifier?, \
         constraint_name sql_identifier?, check_clause character_data?",
    ),
    (
        "information_schema.columns",
        "table_catalog sql_identifier?, table_schema sql_identifier?, table_name sql_identifier?, \
         column_name sql_identifier?, ordinal_position cardinal_number?, column_default character_data?, \
         is_nullable yes_or_no?, data_type character_data?, character_maximum_length cardinal_number?, \
         character_octet_length cardinal_number?, numeric_precision cardinal_number?, \
         numeric_precision_radix cardinal_number?, numeric_scale cardinal_number?, \
         datetime_precision cardinal_number?, interval_type character_data?, \
         interval_precision cardinal_number?, character_set_catalog sql_identifier?, \
         character_set_schema sql_identifier?, character_set_name sql_identifier?, \
         collation_catalog sql_identifier?, collation_schema sql_identifier?, \
         collation_name sql_identifier?, domain_catalog sql_identifier?, domain_schema sql_identifier?, \
         domain_name sql_identifier?, udt_catalog sql_identifier?, udt_schema sql_identifier?, \
         udt_name sql_identifier?, scope_catalog sql_identifier?, scope_schema sql_identifier?, \
         scope_name sql_identifier?, maximum_cardinality cardinal_number?, dtd_identifier sql_identifier?, \
         is_self_referencing yes_or_no?, is_identity yes_or_no?, identity_generation character_data?, \
         identity_start character_data?, identity_increment character_data?, \
         identity_maximum character_data?, identity_minimum character_data?, identity_cycle yes_or_no?, \
         is_generated character_data?, generation_expression character_data?, is_updatable yes_or_no?",
    ),
    (
        "information_schema.constraint_column_usage",
        "table_catalog sql_identifier?, table_schema sql_identifier?, table_name sql_identifier?, \
         column_name sql_identifier?, constraint_catalog sql_identifier?, constraint_schema sql_identifier?, \
         constraint_name sql_identifier?",
    ),
    (
        "information_schema.domains",
        "domain_catalog sql_identifier?, domain_schema sql_identifier?, domain_name sql_identifier?, \
         data_type character_data?, character_maximum_length cardinal_number?, \
         character_octet_length cardinal_number?, character_set_catalog sql_identifier?, \
         character_set_schema sql_identifier?, character_set_name sql_identifier?, \
         collation_catalog sql_identifier?, collation_schema sql_identifier?, \
         collation_name sql_identifier?, numeric_precision cardinal_number?, \
         numeric_precision_radix cardinal_number?, numeric_scale cardinal_number?, \
         datetime_precision cardinal_number?, interval_type character_data?, \
         interval_precision cardinal_number?, domain_default character_data?, udt_catalog sql_identifier?, \
         udt_schema sql_identifier?, udt_name sql_identifier?, scope_catalog sql_identifier?, \
         scope_schema sql_identifier?, scope_name sql_identifier?, maximum_cardinality cardinal_number?, \
         dtd_identifier sql_identifier?",
    ),
    (
        "information_schema.key_column_usage",
        "constraint_catalog sql_identifier?, constraint_schema sql_identifier?, \
         constraint_name sql_identifier?, table_catalog sql_identifier?, table_schema sql_identifier?, \
         table_name sql_identifier?, column_name sql_identifier?, ordinal_position cardinal_number?, \
         position_in_unique_constraint cardinal_number?",
    ),
    (
        "information_schema.parameters",
        "specific_catalog sql_identifier?, specific_schema sql_identifier?, specific_name sql_identifier?, \
         ordinal_position cardinal_number?, parameter_mode character_data?, is_result yes_or_no?, \
         as_locator yes_or_no?, parameter_name sql_identifier?, data_type character_data?, \
         character_maximum_length cardinal_number?, character_octet_length cardinal_number?, \
         character_set_catalog sql_identifier?, character_set_schema sql_identifier?, \
         character_set_name sql_identifier?, collation_catalog sql_identifier?, \
         collation_schema sql_identifier?, collation_name sql_identifier?, \
         numeric_precision cardinal_number?, numeric_precision_radix cardinal_number?, \
         numeric_scale cardinal_number?, datetime_precision cardinal_number?, interval_type character_data?, \
         interval_precision cardinal_number?, udt_catalog sql_identifier?, udt_schema sql_identifier?, \
         udt_name sql_identifier?, scope_catalog sql_identifier?, scope_schema sql_identifier?, \
         scope_name sql_identifier?, maximum_cardinality cardinal_number?, dtd_identifier sql_identifier?, \
         parameter_default character_data?",
    ),
    (
        "information_schema.referential_constraints",
        "constraint_catalog sql_identifier?, constraint_schema sql_identifier?, \
         constraint_name sql_identifier?, unique_constraint_catalog sql_identifier?, \
         unique_constraint_schema sql_identifier?, unique_constraint_name sql_identifier?, \
         match_option character_data?, update_rule character_data?, delete_rule character_data?",
    ),
    (
        "information_schema.routines",
        "specific_catalog sql_identifier?, specific_schema sql_identifier?, specific_name sql_identifier?, \
         routine_catalog sql_identifier?, routine_schema sql_identifier?, routine_name sql_identifier?, \
         routine_type character_data?, module_catalog sql_identifier?, module_schema sql_identifier?, \
         module_name sql_identifier?, udt_catalog sql_identifier?, udt_schema sql_identifier?, \
         udt_name sql_identifier?, data_type character_data?, character_maximum_length cardinal_number?, \
         character_octet_length cardinal_number?, character_set_catalog sql_identifier?, \
         character_set_schema sql_identifier?, character_set_name sql_identifier?, \
         collation_catalog sql_identifier?, collation_schema sql_identifier?, \
         collation_name sql_identifier?, numeric_precision cardinal_number?, \
         numeric_precision_radix cardinal_number?, numeric_scale cardinal_number?, \
         datetime_precision cardinal_number?, interval_type character_data?, \
         interval_precision cardinal_number?, type_udt_catalog sql_identifier?, \
         type_udt_schema sql_identifier?, type_udt_name sql_identifier?, scope_catalog sql_identifier?, \
         scope_schema sql_identifier?, scope_name sql_identifier?, maximum_cardinality cardinal_number?, \
         dtd_identifier sql_identifier?, routine_body character_data?, routine_definition character_data?, \
         external_name character_data?, external_language character_data?, parameter_style character_data?, \
         is_deterministic yes_or_no?, sql_data_access character_data?, is_null_call yes_or_no?, \
         sql_path character_data?, schema_level_routine yes_or_no?, \
         max_dynamic_result_sets cardinal_number?, is_user_defined_cast yes_or_no?, \
         is_implicitly_invocable yes_or_no?, security_type character_data?, \
         to_sql_specific_catalog sql_identifier?, to_sql_specific_schema sql_identifier?, \
         to_sql_specific_name sql_identifier?, as_locator yes_or_no?, created time_stamp?, \
         last_altered time_stamp?, new_savepoint_level yes_or_no?, is_udt_dependent yes_or_no?, \
         result_cast_from_data_type character_data?, result_cast_as_locator yes_or_no?, \
         result_cast_char_max_length cardinal_number?, result_cast_char_octet_length cardinal_number?, \
         result_cast_char_set_catalog sql_identifier?, result_cast_char_set_schema sql_identifier?, \
         result_cast_char_set_name sql_identifier?, result_cast_collation_catalog sql_identifier?, \
         result_cast_collation_schema sql_identifier?, result_cast_collation_name sql_identifier?, \
         result_cast_numeric_precision cardinal_number?, \
         result_cast_numeric_precision_radix cardinal_number?, result_cast_numeric_scale cardinal_number?, \
         result_cast_datetime_precision cardinal_number?, result_cast_interval_type character_data?, \
         result_cast_interval_precision cardinal_number?, result_cast_type_udt_catalog sql_identifier?, \
         result_cast_type_udt_schema sql_identifier?, result_cast_type_udt_name sql_identifier?, \
         result_cast_scope_catalog sql_identifier?, result_cast_scope_schema sql_identifier?, \
         result_cast_scope_name sql_identifier?, result_cast_maximum_cardinality cardinal_number?, \
         result_cast_dtd_identifier sql_identifier?",
    ),
    (
        "information_schema.schemata",
        "catalog_name sql_identifier?, schema_name sql_identifier?, schema_owner sql_identifier?, \
         default_character_set_catalog sql_identifier?, default_character_set_schema sql_identifier?, \
         default_character_set_name sql_identifier?, sql_path character_data?",
    ),
    (
        "information_schema.sequences",
        "sequence_catalog sql_identifier?, sequence_schema sql_identifier?, sequence_name sql_identifier?, \
         data_type character_data?, numeric_precision cardinal_number?, \
         numeric_precision_radix cardinal_number?, numeric_scale cardinal_number?, \
         start_value character_data?, minimum_value character_data?, maximum_value character_data?, \
         increment character_data?, cycle_option yes_or_no?",
    ),
    (
        "information_schema.table_constraints",
        "constraint_catalog sql_identifier?, constraint_schema sql_identifier?, \
         constraint_name sql_identifier?, table_catalog sql_identifier?, table_schema sql_identifier?, \
         table_name sql_identifier?, constraint_type character_data?, is_deferrable yes_or_no?, \
         initially_deferred yes_or_no?, enforced yes_or_no?, nulls_distinct yes_or_no?",
    ),
    (
        "information_schema.tables",
        "table_catalog sql_identifier?, table_schema sql_identifier?, table_name sql_identifier?, \
         table_type character_data?, self_referencing_column_name sql_identifier?, \
         reference_generation character_data?, user_defined_type_catalog sql_identifier?, \
         user_defined_type_schema sql_identifier?, user_defined_type_name sql_identifier?, \
         is_insertable_into yes_or_no?, is_typed yes_or_no?, commit_action character_data?",
    ),
    (
        "information_schema.triggers",
        "trigger_catalog sql_identifier?, trigger_schema sql_identifier?, trigger_name sql_identifier?, \
         event_manipulation character_data?, event_object_catalog sql_identifier?, \
         event_object_schema sql_identifier?, event_object_table sql_identifier?, \
         action_order cardinal_number?, action_condition character_data?, action_statement character_data?, \
         action_orientation character_data?, action_timing character_data?, \
         action_reference_old_table sql_identifier?, action_reference_new_table sql_identifier?, \
         action_reference_old_row sql_identifier?, action_reference_new_row sql_identifier?, \
         created time_stamp?",
    ),
    (
        "information_schema.views",
        "table_catalog sql_identifier?, table_schema sql_identifier?, table_name sql_identifier?, \
         view_definition character_data?, check_option character_data?, is_updatable yes_or_no?, \
         is_insertable_into yes_or_no?, is_trigger_updatable yes_or_no?, is_trigger_deletable yes_or_no?, \
         is_trigger_insertable_into yes_or_no?",
    ),
    (
        "pg_catalog.pg_am",
        "oid oid, amname name, amhandler regproc, amtype \"char\"",
    ),
    (
        "pg_catalog.pg_attrdef",
        "oid oid, adrelid oid, adnum smallint, adbin pg_node_tree",
    ),
    (
        "pg_catalog.pg_attribute",
        "attrelid oid, attname name, atttypid oid, attlen smallint, attnum smallint, atttypmod integer, \
         attndims smallint, attbyval boolean, attalign \"char\", attstorage \"char\", \
         attcompression \"char\", attnotnull boolean, atthasdef boolean, atthasmissing boolean, \
         attidentity \"char\", attgenerated \"char\", attisdropped boolean, attislocal boolean, \
         attinhcount smallint, attcollation oid, attstattarget smallint?, attacl aclitem[]?, \
         attoptions text[]?, attfdwoptions text[]?, attmissingval anyarray?",
    ),
    (
        "pg_catalog.pg_class",
        "oid oid, relname name, relnamespace oid, reltype oid, reloftype oid, relowner oid, relam oid, \
         relfilenode oid, reltablespace oid, relpages integer, reltuples real, relallvisible integer, \
         relallfrozen integer, reltoastrelid oid, relhasindex boolean, relisshared boolean, \
         relpersistence \"char\", relkind \"char\", relnatts smallint, relchecks smallint, \
         relhasrules boolean, relhastriggers boolean, relhassubclass boolean, relrowsecurity boolean, \
         relforcerowsecurity boolean, relispopulated boolean, relreplident \"char\", relispartition boolean, \
         relrewrite oid, relfrozenxid xid, relminmxid xid, relacl aclitem[]?, reloptions text[]?, \
         relpartbound pg_node_tree?",
    ),
    (
        "pg_catalog.pg_constraint",
        "oid oid, conname name, connamespace oid, contype \"char\", condeferrable boolean, \
         condeferred boolean, conenforced boolean, convalidated boolean, conrelid oid, contypid oid, \
         conindid oid, conparentid oid, confrelid oid, confupdtype \"char\", confdeltype \"char\", \
         confmatchtype \"char\", conislocal boolean, coninhcount smallint, connoinherit boolean, \
         conperiod boolean, conkey smallint[]?, confkey smallint[]?, conpfeqop oid[]?, conppeqop oid[]?, \
         conffeqop oid[]?, confdelsetcols smallint[]?, conexclop oid[]?, conbin pg_node_tree?",
    ),
    (
        "pg_catalog.pg_database",
        "oid oid, datname name, datdba oid, encoding integer, datlocprovider \"char\", \
         datistemplate boolean, datallowconn boolean, dathasloginevt boolean, datconnlimit integer, \
         datfrozenxid xid, datminmxid xid, dattablespace oid, datcollate text, datctype text, \
         datlocale text?, daticurules text?, datcollversion text?, datacl aclitem[]?",
    ),
    (
        "pg_catalog.pg_depend",
        "classid oid, objid oid, objsubid integer, refclassid oid, refobjid oid, refobjsubid integer, \
         deptype \"char\"",
    ),
    (
        "pg_catalog.pg_description",
        "objoid oid, classoid oid, objsubid integer, description text",
    ),
    (
        "pg_catalog.pg_enum",
        "oid oid, enumtypid oid, enumsortorder real, enumlabel name",
    ),
    (
        "pg_catalog.pg_extension",
        "oid oid, extname name, extowner oid, extnamespace oid, extrelocatable boolean, extversion text, \
         extconfig oid[]?, extcondition text[]?",
    ),
    (
        "pg_catalog.pg_index",
        "indexrelid oid, indrelid oid, indnatts smallint, indnkeyatts smallint, indisunique boolean, \
         indnullsnotdistinct boolean, indisprimary boolean, indisexclusion boolean, indimmediate boolean, \
         indisclustered boolean, indisvalid boolean, indcheckxmin boolean, indisready boolean, \
         indislive boolean, indisreplident boolean, indkey int2vector, indcollation oidvector, \
         indclass oidvector, indoption int2vector, indexprs pg_node_tree?, indpred pg_node_tree?",
    ),
    (
        "pg_catalog.pg_indexes",
        "schemaname name?, tablename name?, indexname name?, tablespace name?, indexdef text?",
    ),
    (
        "pg_catalog.pg_inherits",
        "inhrelid oid, inhparent oid, inhseqno integer, inhdetachpending boolean",
    ),
    (
        "pg_catalog.pg_namespace",
        "oid oid, nspname name, nspowner oid, nspacl aclitem[]?",
    ),
    (
        "pg_catalog.pg_policy",
        "oid oid, polname name, polrelid oid, polcmd \"char\", polpermissive boolean, polroles oid[], \
         polqual pg_node_tree?, polwithcheck pg_node_tree?",
    ),
    (
        "pg_catalog.pg_proc",
        "oid oid, proname name, pronamespace oid, proowner oid, prolang oid, procost real, prorows real, \
         provariadic oid, prosupport regproc, prokind \"char\", prosecdef boolean, proleakproof boolean, \
         proisstrict boolean, proretset boolean, provolatile \"char\", proparallel \"char\", \
         pronargs smallint, pronargdefaults smallint, prorettype oid, proargtypes oidvector, \
         proallargtypes oid[]?, proargmodes \"char\"[]?, proargnames text[]?, proargdefaults pg_node_tree?, \
         protrftypes oid[]?, prosrc text, probin text?, prosqlbody pg_node_tree?, proconfig text[]?, \
         proacl aclitem[]?",
    ),
    (
        "pg_catalog.pg_roles",
        "rolname name?, rolsuper boolean?, rolinherit boolean?, rolcreaterole boolean?, \
         rolcreatedb boolean?, rolcanlogin boolean?, rolreplication boolean?, rolconnlimit integer?, \
         rolpassword text?, rolvaliduntil timestamp with time zone?, rolbypassrls boolean?, \
         rolconfig text[]?, oid oid?",
    ),
    (
        "pg_catalog.pg_sequence",
        "seqrelid oid, seqtypid oid, seqstart bigint, seqincrement bigint, seqmax bigint, seqmin bigint, \
         seqcache bigint, seqcycle boolean",
    ),
    (
        "pg_catalog.pg_tables",
        "schemaname name?, tablename name?, tableowner name?, tablespace name?, hasindexes boolean?, \
         hasrules boolean?, hastriggers boolean?, rowsecurity boolean?",
    ),
    (
        "pg_catalog.pg_trigger",
        "oid oid, tgrelid oid, tgparentid oid, tgname name, tgfoid oid, tgtype smallint, tgenabled \"char\", \
         tgisinternal boolean, tgconstrrelid oid, tgconstrindid oid, tgconstraint oid, tgdeferrable boolean, \
         tginitdeferred boolean, tgnargs smallint, tgattr int2vector, tgargs bytea, tgqual pg_node_tree?, \
         tgoldtable name?, tgnewtable name?",
    ),
    (
        "pg_catalog.pg_type",
        "oid oid, typname name, typnamespace oid, typowner oid, typlen smallint, typbyval boolean, \
         typtype \"char\", typcategory \"char\", typispreferred boolean, typisdefined boolean, \
         typdelim \"char\", typrelid oid, typsubscript regproc, typelem oid, typarray oid, typinput regproc, \
         typoutput regproc, typreceive regproc, typsend regproc, typmodin regproc, typmodout regproc, \
         typanalyze regproc, typalign \"char\", typstorage \"char\", typnotnull boolean, typbasetype oid, \
         typtypmod integer, typndims integer, typcollation oid, typdefaultbin pg_node_tree?, \
         typdefault text?, typacl aclitem[]?",
    ),
    (
        "pg_catalog.pg_views",
        "schemaname name?, viewname name?, viewowner name?, definition text?",
    ),
];

fn parse_columns(spec: &str) -> Vec<Column> {
    spec.split(", ")
        .map(|part| {
            let (name, sql_type) = part.split_once(' ').expect("`name type` pair");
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
            .map(|(key, spec)| {
                let name = key.split_once('.').map_or(*key, |(_, name)| name);
                // A base table has the system columns (`tableoid`, `xmin`, ...); a view has none.
                let has_system_columns = !key.starts_with("information_schema.") && !VIEWS.contains(&name);
                (
                    *key,
                    Table::base(parse_columns(spec), name.to_string(), has_system_columns),
                )
            })
            .collect()
    })
}

/// The qualified names of the built-in system relations (`pg_catalog.pg_class`, ...).
pub fn system_relation_names() -> impl Iterator<Item = &'static str> {
    RELATIONS.iter().map(|(name, _)| *name)
}

/// The built-in system relation `name`, if it is one. `pg_catalog` is always on PostgreSQL's
/// search path, so its relations also match unqualified; `information_schema` views do not.
pub(super) fn builtin_relation(name: &str) -> Option<&'static Table> {
    let lower = name.to_lowercase();
    if lower.contains('.') {
        relations().get(lower.as_str())
    } else {
        relations().get(format!("pg_catalog.{lower}").as_str())
    }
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
