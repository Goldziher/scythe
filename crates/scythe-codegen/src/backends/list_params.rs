//! Binding a list parameter to a PostgreSQL array.
//!
//! No JDBC, `pg` or PDO call binds a language list as it is. Where the driver
//! can leave the parameter untyped, the generated code sends the array's text
//! form and the server reads it as whatever array type it inferred, so a
//! `text`, `citext`, `uuid` or enum column each get their own element type.
//! R2DBC, Npgsql and pgx send a typed `text[]` for a list of enum labels, so
//! their statement casts it to the enum array.

use scythe_core::analyzer::strip_nullable;

use crate::NestedStructDef;
use crate::backend_trait::ResolvedParam;

/// The neutral type of a list parameter's elements, without nullability.
///
/// `None` for a scalar, and for a list of lists: no encoder here writes a
/// multidimensional array.
pub(crate) fn element_type(neutral_type: &str) -> Option<&str> {
    let element = neutral_type.strip_prefix("array<")?.strip_suffix('>')?;
    let element = strip_nullable(element).unwrap_or(element);
    (!element.starts_with("array<")).then_some(element)
}

/// The enum a list parameter holds, when it is a list of enum values.
pub(crate) fn enum_element(neutral_type: &str) -> Option<&str> {
    element_type(neutral_type)?.strip_prefix("enum::")
}

/// The composite a list parameter holds, when it is a list of composite values.
pub(crate) fn composite_element(neutral_type: &str) -> Option<&str> {
    element_type(neutral_type)?.strip_prefix("composite::")
}

/// Whether the elements of a list parameter may be NULL.
pub(crate) fn elements_nullable(neutral_type: &str) -> bool {
    neutral_type.starts_with("array<nullable<")
}

/// The cast a placeholder needs when its driver sends a list as `text[]`, which
/// the server does not compare or assign to an array of another type.
pub(crate) fn text_array_cast(element: &str) -> String {
    format!("::text[]::{element}[]")
}

/// The declaration of a generated encoder, when one of `params` is a list.
pub(crate) fn support_def(params: &[ResolvedParam], name: &str, code: &str) -> Vec<NestedStructDef> {
    if !params.iter().any(|param| element_type(&param.neutral_type).is_some()) {
        return Vec::new();
    }
    vec![NestedStructDef {
        name: name.to_string(),
        code: code.to_string(),
    }]
}

/// Every element is quoted, with `\` and `"` escaped, so no element can end the
/// literal or be read as `NULL`; only an absent element is written as `NULL`.
pub(crate) const JAVA_PG_ARRAY_HELPER: &str = r#"private static <T> String toPgArray(
        java.util.List<T> values, java.util.function.Function<? super T, ?> text) {
    if (values == null) {
        return null;
    }
    var literal = new StringBuilder("{");
    for (T value : values) {
        if (literal.length() > 1) {
            literal.append(',');
        }
        if (value == null) {
            literal.append("NULL");
        } else {
            var element = String.valueOf(text.apply(value));
            literal.append('"').append(element.replace("\\", "\\\\").replace("\"", "\\\"")).append('"');
        }
    }
    return literal.append('}').toString();
}"#;

/// See [`JAVA_PG_ARRAY_HELPER`].
pub(crate) const KOTLIN_PG_ARRAY_HELPER: &str = r#"private fun <T> toPgArray(values: List<T>?, text: (T & Any) -> Any): String? =
    values?.joinToString(",", "{", "}") { value ->
        if (value == null) {
            "NULL"
        } else {
            "\"" + text(value).toString().replace("\\", "\\\\").replace("\"", "\\\"") + "\""
        }
    }"#;

/// Exposed binds a `String` as `character varying`; `Types.OTHER` leaves it
/// untyped. See [`JAVA_PG_ARRAY_HELPER`] for the literal.
pub(crate) const EXPOSED_PG_OTHER_COLUMN_TYPE: &str = r#"private object PgOtherColumnType : ColumnType<String>() {
    override fun sqlType(): String = "text"

    override fun valueFromDB(value: Any): String = value.toString()

    override fun setParameter(stmt: PreparedStatementApi, index: Int, value: Any?) {
        (stmt as JdbcPreparedStatementImpl).statement.setObject(index, value, java.sql.Types.OTHER)
    }
}"#;

/// See [`JAVA_PG_ARRAY_HELPER`].
pub(crate) const PHP_PG_ARRAY_HELPER: &str = r#"final class PgArrayLiteral {
    public static function encode(?array $values): ?string {
        if ($values === null) {
            return null;
        }
        $elements = array_map(static function (mixed $value): string {
            if ($value === null) {
                return 'NULL';
            }
            if ($value instanceof \DateTimeInterface) {
                $value = $value->format('Y-m-d H:i:s.uP');
            } elseif (is_bool($value)) {
                $value = $value ? 't' : 'f';
            }
            return '"' . addcslashes((string) $value, '"\\') . '"';
        }, $values);
        return '{' . implode(',', $elements) . '}';
    }
}"#;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn element_type_unwraps_one_list_level_and_its_nullability() {
        assert_eq!(element_type("array<int64>"), Some("int64"));
        assert_eq!(element_type("array<nullable<enum::mood>>"), Some("enum::mood"));
        assert_eq!(element_type("array<array<int32>>"), None);
        assert_eq!(element_type("int64"), None);
    }

    #[test]
    fn text_array_cast_names_the_element_type() {
        assert_eq!(text_array_cast("\"Mood\""), "::text[]::\"Mood\"[]");
        assert!(elements_nullable("array<nullable<int32>>"));
        assert!(!elements_nullable("array<int32>"));
    }
}
