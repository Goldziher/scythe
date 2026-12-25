//! Reader helpers shared by the five JVM backends (`java-jdbc`, `java-r2dbc`,
//! `kotlin-jdbc`, `kotlin-r2dbc`, `kotlin-exposed`).
//!
//! Every one of those backends used to resolve a column's accessor from a
//! hardcoded table of neutral-ish type spellings whose final arm was an
//! *untyped* fallback -- `rs.getObject(col)` on the JDBC family,
//! `row.get(col, Object.class)` / `row.get(col, Any::class.java)` on the R2DBC
//! pair. The declared field type, meanwhile, comes from the manifest. The two
//! were free to disagree, and for every type outside that table they did: the
//! accessor's static type is `Object`/`Any`, which is assignable to nothing,
//! so the emitted file did not compile (`incompatible types: Object cannot be
//! converted to TortureAddress`, `actual type is 'Any!', but 'UUID' was
//! expected`).
//!
//! The fix is to stop maintaining a second, independent table of types. A
//! reference-typed column is read through the accessor overload that *takes
//! the target class* -- `rs.getObject(col, T.class)` (JDBC 4.1) and
//! `row.get(col, T.class)` (R2DBC) -- with `T` derived from the declared type
//! itself. Declaration and reader then cannot drift apart, because there is
//! only one of them. The named accessors below stay for the types JDBC gives
//! a directly typed getter (`getInt`, `getString`, `getBytes`, ...), which is
//! both idiomatic and, for the primitives, the only way to reach `wasNull()`
//! semantics.
//!
//! What this does *not* claim: that every driver can satisfy every class it is
//! now handed. `rs.getObject("home_address", TortureAddress.class)` against
//! pgjdbc with no registered mapping throws `conversion to class
//! TortureAddress ... not supported` at runtime. That is a driver-level
//! failure with a message naming the type, which is strictly better than a
//! file that never compiles -- and it is now the *only* remaining failure
//! mode, rather than one of two.

use scythe_backend::manifest::BackendManifest;
use scythe_backend::types::resolve_type;

use scythe_core::SqlDialect;
use scythe_core::analyzer::{AnalyzedParam, CompositeFieldInfo};

use crate::backend_trait::{ResolvedColumn, ResolvedParam};

/// One bind the generated code makes: the zero-based placeholder index and the
/// parameter whose value goes there.
pub(crate) type R2dbcBind<'a> = (usize, &'a ResolvedParam);

/// The statement text for an R2DBC driver and the binds that go with it.
///
/// PostgreSQL R2DBC numbers its placeholders (`$1`, `$2`, ...) and a repeated
/// `$N` is one placeholder, so the statement is kept as written and each
/// declared parameter is bound once, at its own index. MySQL and SQLite
/// R2DBC drivers take positional `?`: every occurrence of a placeholder in the
/// text is its own slot, so `$2 ... $1` binds the second parameter first and a
/// repeated `$1` binds twice, each at the slot of its occurrence.
pub(crate) fn r2dbc_statement<'a>(
    sql: &str,
    dialect: SqlDialect,
    analyzed_params: &[AnalyzedParam],
    params: &'a [ResolvedParam],
) -> (String, Vec<R2dbcBind<'a>>) {
    if dialect == SqlDialect::PostgreSQL {
        return (sql.to_string(), params.iter().enumerate().collect());
    }
    let (rewritten, occurrences) = super::rewrite_placeholders_indexed(sql, dialect, |_| "?".to_string());
    let binds = occurrences
        .iter()
        .enumerate()
        .map(|(slot, position)| {
            (
                slot,
                super::resolved_param_for_position(analyzed_params, params, *position),
            )
        })
        .collect();
    (rewritten, binds)
}

/// ~keep Append explicit casts to PostgreSQL placeholders for typed string parameters.
///
/// R2DBC is stricter than JDBC here. A JDBC `setObject` sends the value untyped and lets the
/// server infer it, so `WHERE status = $1` against a `user_status` column just works. The
/// r2dbc-postgresql driver instead sends a *typed* parameter, and since the bind expression is
/// the enum's SQL spelling (a String -- see `r2dbc_bind_expr_for`), the server receives
/// `character varying` and refuses: "column \"status\" is of type user_status but expression is
/// of type character varying", or "operator does not exist: user_status = character varying" in
/// a predicate. Casting at the placeholder keeps the generated code self-sufficient -- the
/// alternative, registering an `EnumCodec` on the ConnectionFactory, would push the requirement
/// onto every caller and silently break the ones who did not.
///
/// Only for PostgreSQL: MySQL enums are already strings on the wire.
pub(crate) fn add_pg_enum_casts(
    sql: &str,
    analyzed_params: &[AnalyzedParam],
    params: &[ResolvedParam],
    is_pg: bool,
) -> String {
    if !is_pg
        || !params.iter().any(|p| {
            p.neutral_type.starts_with("enum::")
                || p.neutral_type.starts_with("composite::")
                || super::list_params::enum_element(&p.neutral_type).is_some()
                || r2dbc_text_array_element(&p.neutral_type).is_some()
        })
    {
        return sql.to_string();
    }
    super::rewrite_pg_typed_placeholders(sql, analyzed_params, params, true, |position| {
        let param = super::resolved_param_for_position(analyzed_params, params, position);
        let element = r2dbc_text_array_element(&param.neutral_type);
        let cast = element.map(|key| {
            let name = super::cast_type_name(analyzed_params, position, key);
            super::list_params::text_array_cast(name.strip_suffix("[]").unwrap_or(name))
        });
        format!("${position}{}", cast.unwrap_or_default())
    })
    .0
}

/// The child row class of a Kotlin `:grouped` query. A self-join may select no
/// column of its own for the child, and a `data class` needs at least one.
pub(crate) fn kotlin_child_class(name: &str, columns: &[ResolvedColumn]) -> String {
    if columns.is_empty() {
        return format!("class {name}\n");
    }
    let fields: String = columns
        .iter()
        .map(|col| format!("    val {}: {},\n", col.field_name, col.full_type))
        .collect();
    format!("data class {name}(\n{fields})\n")
}

/// Whether a PostgreSQL parameter of this type is bound without a type, so the
/// server takes the column's. The host type is a string, which r2dbc-postgresql
/// sends as `varchar`, and there is no assignment from that to these.
pub(crate) fn binds_untyped(neutral_type: &str) -> bool {
    matches!(neutral_type, "json" | "inet" | "interval") || neutral_type.starts_with("range<")
}

/// The lambda the Kotlin `toPgArray` helper applies to each element of a list
/// to get its text.
pub(crate) fn kotlin_pg_array_element_text(element: &str) -> &'static str {
    if element.starts_with("enum::") {
        "{ it.value }"
    } else if element.starts_with("composite::") {
        "{ it.toPgText() }"
    } else if element == "bytes" {
        r#"{ it.joinToString("", "\\x") { byte -> "%02x".format(byte) } }"#
    } else {
        "{ it }"
    }
}

/// The type a list an R2DBC statement binds as `String[]` has to be cast to,
/// other than a list of enums, which [`super::rewrite_pg_typed_placeholders`]
/// casts itself.
///
/// `bytea[]` is among them because r2dbc-postgresql does not escape the `\` of
/// a `byte[][]` element, so the server stores the hex digits as the bytes.
/// JSON, network and interval values are Java strings, and the server has no
/// operator or assignment from `text[]` to their arrays. The names returned
/// here are the defaults: a declared `json[]`, `cidr[]` or `macaddr[]` is
/// cast to as written.
fn r2dbc_text_array_element(neutral_type: &str) -> Option<&str> {
    let element = super::list_params::element_type(neutral_type)?;
    match element {
        "bytes" => Some("bytea"),
        "json" => Some("jsonb"),
        "inet" | "interval" => Some(element),
        _ => element.strip_prefix("composite::"),
    }
}

/// Strip generic arguments from a declared type, leaving something that can be
/// suffixed into a class literal.
///
/// `List<String>` has no class literal in Java (`List<String>.class` is a
/// syntax error); the raw `List.class` is the only spelling, and assigning its
/// `List` result to a `List<String>` field is an unchecked-but-legal
/// conversion. Types with no generic arguments are returned unchanged.
pub(crate) fn erase_generics(lang_type: &str) -> &str {
    match lang_type.find('<') {
        Some(index) => lang_type[..index].trim_end(),
        None => lang_type,
    }
}

/// The Java class literal for a declared type: `TortureAddress` ->
/// `TortureAddress.class`, `java.util.UUID` -> `java.util.UUID.class`,
/// `byte[]` -> `byte[].class`.
pub(crate) fn java_class_literal(java_type: &str) -> String {
    format!("{}.class", erase_generics(java_type))
}

/// The Kotlin class literal for a declared type: `TortureAddress` ->
/// `TortureAddress::class.java`.
///
/// Kotlin's primitive-backed types are handled by
/// [`kotlin_boxed_class_literal`] instead -- `Int::class.java` is
/// `int.class`, the primitive `Class` object, which no JDBC or R2DBC driver
/// returns a value for.
pub(crate) fn kotlin_class_literal(kotlin_type: &str) -> String {
    format!("{}::class.java", erase_generics(kotlin_type))
}

/// Kotlin's types that map to a JVM primitive, and therefore need
/// `::class.javaObjectType` (the boxed `Class`) rather than `::class.java`
/// (the primitive one) when handed to a driver that returns boxed values.
fn is_kotlin_primitive(kotlin_type: &str) -> bool {
    matches!(
        kotlin_type,
        "Boolean" | "Byte" | "Short" | "Int" | "Long" | "Float" | "Double" | "Char"
    )
}

/// The Kotlin class literal to hand a driver accessor that returns a boxed
/// value: the boxed `Class` for primitive-backed types, the plain one
/// otherwise.
pub(crate) fn kotlin_boxed_class_literal(kotlin_type: &str) -> String {
    if is_kotlin_primitive(kotlin_type) {
        format!("{kotlin_type}::class.javaObjectType")
    } else {
        kotlin_class_literal(kotlin_type)
    }
}

/// The `ResultSet` accessor for the Java types JDBC exposes a directly typed
/// getter for.
///
/// `None` means there is none, and the caller must read through
/// `rs.getObject(col, T.class)` -- never bare `rs.getObject(col)`, whose
/// static type is `Object`.
pub(crate) fn java_named_getter(java_type: &str) -> Option<&'static str> {
    match java_type {
        "boolean" | "Boolean" => Some("getBoolean"),
        "byte" | "Byte" => Some("getByte"),
        "short" | "Short" => Some("getShort"),
        "int" | "Integer" => Some("getInt"),
        "long" | "Long" => Some("getLong"),
        "float" | "Float" => Some("getFloat"),
        "double" | "Double" => Some("getDouble"),
        "String" => Some("getString"),
        "byte[]" => Some("getBytes"),
        _ if java_type.contains("BigDecimal") => Some("getBigDecimal"),
        _ => None,
    }
}

/// The `ResultSet` accessor for the Kotlin types JDBC exposes a directly typed
/// getter for. See [`java_named_getter`] for what `None` obliges the caller to
/// do.
pub(crate) fn kotlin_named_getter(kotlin_type: &str) -> Option<&'static str> {
    match kotlin_type {
        "Boolean" => Some("getBoolean"),
        "Byte" => Some("getByte"),
        "Short" => Some("getShort"),
        "Int" => Some("getInt"),
        "Long" => Some("getLong"),
        "Float" => Some("getFloat"),
        "Double" => Some("getDouble"),
        "String" => Some("getString"),
        "ByteArray" => Some("getBytes"),
        _ if kotlin_type.contains("BigDecimal") => Some("getBigDecimal"),
        _ => None,
    }
}

/// The full `ResultSet` read call for a Java column, typed either way:
/// `rs.getInt("n")` where JDBC has a named getter, `rs.getObject("n",
/// T.class)` where it does not.
pub(crate) fn java_jdbc_read_call(column: &str, java_type: &str) -> String {
    match java_named_getter(java_type) {
        Some(getter) => format!("rs.{getter}(\"{column}\")"),
        None => format!("rs.getObject(\"{column}\", {})", java_class_literal(java_type)),
    }
}

/// The full `ResultSet` read call for a Kotlin column. See
/// [`java_jdbc_read_call`].
pub(crate) fn kotlin_jdbc_read_call(column: &str, kotlin_type: &str) -> String {
    match kotlin_named_getter(kotlin_type) {
        Some(getter) => format!("rs.{getter}(\"{column}\")"),
        None => format!("rs.getObject(\"{column}\", {})", kotlin_class_literal(kotlin_type)),
    }
}

/// Whether a neutral type names a generated enum, whose column is read as
/// text and converted, not read through a driver accessor for the enum class.
pub(crate) fn is_enum_column(neutral_type: &str) -> bool {
    neutral_type.starts_with("enum::")
}

/// The element neutral type of an `array<...>` neutral type (`"array<int32>"`
/// -> `Some("int32")`), or `None` when `neutral_type` does not name an array.
///
/// Used instead of the manifest's `array` container pattern to derive the
/// *element* type independently, because the manifest's `{T}` substitution
/// draws on the same scalar table a plain field uses -- which on Java is
/// deliberately unboxed (`int32` -> `int`) -- and `List<int>` is not legal
/// Java. See `java_jdbc.rs`'s array reader for where this gets boxed.
pub(crate) fn array_element_neutral_type(neutral_type: &str) -> Option<&str> {
    neutral_type.strip_prefix("array<")?.strip_suffix('>')
}

/// Convert a Java primitive type to its boxed equivalent for nullable usage.
pub(crate) fn box_primitive(java_type: &str) -> &str {
    match java_type {
        "boolean" => "Boolean",
        "byte" => "Byte",
        "short" => "Short",
        "int" => "Integer",
        "long" => "Long",
        "float" => "Float",
        "double" => "Double",
        "char" => "Character",
        _ => java_type,
    }
}

/// Whether `neutral_type` is a string to the JVM but not to PostgreSQL, which
/// rejects it bound as `varchar`: it has to be sent untyped (`Types.OTHER`).
pub(crate) fn binds_as_untyped_text(neutral_type: &str) -> bool {
    matches!(neutral_type, "json" | "inet" | "interval") || neutral_type.starts_with("range<")
}

/// The Java type of a composite's record component. A nullable one is boxed: a
/// primitive cannot hold the SQL NULL that `fromText` reads.
pub(crate) fn java_composite_field_type(field: &CompositeFieldInfo, manifest: &BackendManifest) -> String {
    let resolve = |nullable| {
        resolve_type(&field.neutral_type, manifest, nullable)
            .map_or_else(|_| "Object".to_string(), |resolved| resolved.into_owned())
    };
    let declared = resolve(field.nullable);
    if !field.nullable {
        return declared;
    }
    let base = resolve(false);
    declared.replacen(&base, box_primitive(&base), 1)
}

/// Check whether a Java type is a primitive (not a reference type).
pub(crate) fn is_java_primitive(java_type: &str) -> bool {
    matches!(
        java_type,
        "boolean" | "byte" | "short" | "int" | "long" | "float" | "double" | "char"
    )
}

/// The boxed Java element type for an array column's `List<{T}>`, derived
/// from the element's own neutral type through the manifest's ordinary
/// scalar/enum/composite resolution.
///
/// Deliberately not `col.lang_type`/`col.full_type`: those come from the
/// manifest's `array` container pattern substituting `{T}` with whatever
/// `[types.scalars]` spells the element as, which for Java is deliberately
/// unboxed (`int32` -> `int`) because that is the right spelling for a plain
/// field. `List<int>` is not legal Java, so the element is re-resolved here
/// and boxed exactly like a nullable primitive *field* already is.
/// A NULL-accepting element (`nullable<int32>`) is unwrapped first: the manifest spells it
/// `@Nullable int`, which is neither boxed nor legal as a cast target.
pub(crate) fn java_array_element_type(element_neutral: &str, manifest: &BackendManifest) -> String {
    let element = scythe_core::analyzer::strip_nullable(element_neutral).unwrap_or(element_neutral);
    if let Some(inner) = array_element_neutral_type(element) {
        return format!("java.util.List<{}>", java_array_element_type(inner, manifest));
    }
    resolve_type(element, manifest, false)
        .map(|t| box_primitive(&t).to_string())
        .unwrap_or_else(|_| "Object".to_string())
}

/// The Java type an array parameter is declared as: `<list_type><T>` with `T` boxed,
/// since a generic argument cannot be a primitive. A boxed element already
/// accepts NULL, so `array<nullable<T>>` needs no annotation; the generated
/// `javax.annotation.Nullable` has no `TYPE_USE` target and cannot mark a type
/// argument. Not `param.full_type`, which keeps the manifest's unboxed scalar
/// spelling (`List<int>`). `list_type` is the backend's spelling of the list
/// (`List` or `java.util.List`).
pub(crate) fn java_array_param_type(element_neutral: &str, manifest: &BackendManifest, list_type: &str) -> String {
    format!("{list_type}<{}>", java_array_element_type(element_neutral, manifest))
}

/// Resolve the display type for a Java param, boxing primitives when nullable.
pub(crate) fn java_param_type(param: &ResolvedParam, manifest: &BackendManifest, list_type: &str) -> String {
    if let Some(element) = array_element_neutral_type(&param.neutral_type) {
        return java_array_param_type(element, manifest, list_type);
    }
    if param.nullable {
        box_primitive(&param.lang_type).to_string()
    } else {
        param.full_type.clone()
    }
}

/// Format a Java parameter with nullability annotation.
pub(crate) fn java_annotated_param(param: &ResolvedParam, manifest: &BackendManifest, list_type: &str) -> String {
    let param_type = java_param_type(param, manifest, list_type);
    if param.nullable {
        format!("@Nullable {} {}", param_type, param.field_name)
    } else if !is_java_primitive(&param.lang_type) {
        format!("@Nonnull {} {}", param_type, param.field_name)
    } else {
        format!("{} {}", param_type, param.field_name)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn erase_generics_strips_type_arguments_and_leaves_plain_types_alone() {
        assert_eq!(erase_generics("List<String>"), "List");
        assert_eq!(erase_generics("java.util.Map<String, Integer>"), "java.util.Map");
        assert_eq!(erase_generics("java.util.UUID"), "java.util.UUID");
        assert_eq!(erase_generics("byte[]"), "byte[]");
    }

    #[test]
    fn class_literals_are_valid_for_qualified_array_and_generic_types() {
        assert_eq!(java_class_literal("TortureAddress"), "TortureAddress.class");
        assert_eq!(java_class_literal("java.util.UUID"), "java.util.UUID.class");
        assert_eq!(java_class_literal("byte[]"), "byte[].class");
        assert_eq!(java_class_literal("List<String>"), "List.class");
        assert_eq!(kotlin_class_literal("TortureAddress"), "TortureAddress::class.java");
        assert_eq!(kotlin_class_literal("java.util.UUID"), "java.util.UUID::class.java");
    }

    #[test]
    fn kotlin_primitive_backed_types_use_the_boxed_class_object() {
        assert_eq!(kotlin_boxed_class_literal("Int"), "Int::class.javaObjectType");
        assert_eq!(kotlin_boxed_class_literal("Boolean"), "Boolean::class.javaObjectType");
        assert_eq!(kotlin_boxed_class_literal("String"), "String::class.java");
        assert_eq!(kotlin_boxed_class_literal("ByteArray"), "ByteArray::class.java");
    }

    /// The regression itself: every type outside the named-getter table must
    /// resolve to a *class-literal* read, never a bare `getObject`.
    #[test]
    fn types_without_a_named_getter_read_through_a_class_literal() {
        assert_eq!(java_named_getter("java.util.UUID"), None);
        assert_eq!(java_named_getter("TortureAddress"), None);
        assert_eq!(
            java_jdbc_read_call("home_address", "TortureAddress"),
            "rs.getObject(\"home_address\", TortureAddress.class)"
        );
        assert_eq!(
            kotlin_jdbc_read_call("external_id", "java.util.UUID"),
            "rs.getObject(\"external_id\", java.util.UUID::class.java)"
        );
    }

    #[test]
    fn array_element_neutral_type_extracts_the_inner_type() {
        assert_eq!(array_element_neutral_type("array<int32>"), Some("int32"));
        assert_eq!(
            array_element_neutral_type("array<enum::widget_status>"),
            Some("enum::widget_status")
        );
        assert_eq!(array_element_neutral_type("int32"), None);
        assert_eq!(array_element_neutral_type("range<int32>"), None);
    }

    #[test]
    fn named_getters_are_used_where_jdbc_has_one() {
        assert_eq!(java_jdbc_read_call("id", "int"), "rs.getInt(\"id\")");
        assert_eq!(java_jdbc_read_call("payload", "byte[]"), "rs.getBytes(\"payload\")");
        assert_eq!(kotlin_jdbc_read_call("id", "Int"), "rs.getInt(\"id\")");
        assert_eq!(
            kotlin_jdbc_read_call("amount", "java.math.BigDecimal"),
            "rs.getBigDecimal(\"amount\")"
        );
    }

    #[test]
    fn java_array_param_type_uses_the_given_list_spelling_and_boxes_the_element() {
        use crate::backend_trait::CodegenBackend;
        let backend = crate::backends::java_jdbc::JavaJdbcBackend::new("postgresql").unwrap();
        let manifest = backend.manifest();
        assert_eq!(java_array_param_type("int32", manifest, "List"), "List<Integer>");
        assert_eq!(
            java_array_param_type("int32", manifest, "java.util.List"),
            "java.util.List<Integer>"
        );
    }

    #[test]
    fn box_primitive_boxes_only_primitives() {
        assert_eq!(box_primitive("int"), "Integer");
        assert_eq!(box_primitive("String"), "String");
        assert!(is_java_primitive("long"));
        assert!(!is_java_primitive("Long"));
    }
}
