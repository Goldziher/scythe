use ahash::AHashMap;
use sqlparser::ast::{ArrayElemTypeDef, DataType, ObjectName, TimezoneInfo};

use crate::dialect::SqlDialect;

use super::DomainDef;

/// Normalize a sqlparser DataType into a lowercase PostgreSQL type string.
/// Returns (type_string, is_serial).
pub(crate) fn normalize_data_type(
    dt: &DataType,
    domains: &AHashMap<String, DomainDef>,
    dialect: SqlDialect,
) -> (String, bool) {
    match dt {
        DataType::Custom(name, tokens) => {
            let raw = object_name_to_key(name);
            match raw.as_str() {
                "serial" | "serial4" => return ("integer".to_string(), true),
                "bigserial" | "serial8" => return ("bigint".to_string(), true),
                "smallserial" | "serial2" => return ("smallint".to_string(), true),
                "timestamptz" => return ("timestamptz".to_string(), false),
                "timetz" => return ("timetz".to_string(), false),
                // ~keep Only a non-zero scale makes NUMBER a decimal. Rewriting
                // NUMBER(p,0) to numeric(p,0) sent it to the decimal arm, so an
                // explicit zero scale disagreed with both NUMBER(p) and bare
                // NUMBER -- and NUMBER(38,0) is exactly how Snowflake's own
                // DESCRIBE TABLE reports the storage behind INT, so a schema
                // dumped from a live table typed its keys as decimal while the
                // same table written with INT typed them as int64.
                "number" if tokens.len() >= 2 && tokens[1].to_string() != "0" => {
                    return (format!("numeric({},{})", tokens[0], tokens[1]), false);
                }
                "number" if tokens.len() >= 2 => return ("number".to_string(), false),
                _ => {}
            }
            // Qualifier-tolerant, same as `Catalog::get_domain_base_type`:
            // a bare reference (`nn`) must resolve a domain registered
            // under a schema qualifier (`app.nn`) exactly the same way
            // `get_domain_base_type` does, so a column's resolved type and
            // its `NOT NULL`-ness never take two different lookup paths
            // that can disagree. See issue #184 (item 3).
            if let Some(domain) = super::lookup_qualified(domains, &raw, super::Scope::new(None, dialect)) {
                return (domain.base_type.clone(), domain.not_null);
            }
            (raw, false)
        }

        DataType::Int(_) | DataType::Int4(_) | DataType::Integer(_) => ("integer".to_string(), false),
        DataType::SmallInt(_) | DataType::Int2(_) => ("smallint".to_string(), false),
        DataType::BigInt(_) | DataType::Int8(_) => ("bigint".to_string(), false),

        DataType::Bool | DataType::Boolean => ("boolean".to_string(), false),

        DataType::Real | DataType::Float4 => ("real".to_string(), false),
        DataType::DoublePrecision | DataType::Float8 => ("double precision".to_string(), false),
        DataType::Float(info) => {
            use sqlparser::ast::ExactNumberInfo;
            match info {
                ExactNumberInfo::Precision(p) if *p <= 24 => ("real".to_string(), false),
                ExactNumberInfo::Precision(_) | ExactNumberInfo::PrecisionAndScale(_, _) => {
                    ("double precision".to_string(), false)
                }
                // ~keep Bare `FLOAT` with no precision: MySQL's bare `FLOAT` is a genuine
                // 4-byte single-precision type. Every other engine here (PostgreSQL,
                // MSSQL, Oracle, SQLite, Snowflake) defaults bare `FLOAT` to 8-byte
                // double precision (equivalent to `FLOAT(53)`).
                ExactNumberInfo::None if dialect == SqlDialect::MySQL => ("real".to_string(), false),
                ExactNumberInfo::None => ("double precision".to_string(), false),
            }
        }
        // MySQL's UNSIGNED numeric qualifier does not change the neutral width, so
        // these canonicalize to the same string as their signed counterparts.
        DataType::FloatUnsigned(info) => {
            use sqlparser::ast::ExactNumberInfo;
            match info {
                ExactNumberInfo::Precision(p) if *p <= 24 => ("real".to_string(), false),
                ExactNumberInfo::Precision(_) | ExactNumberInfo::PrecisionAndScale(_, _) => {
                    ("double precision".to_string(), false)
                }
                ExactNumberInfo::None if dialect == SqlDialect::MySQL => ("real".to_string(), false),
                ExactNumberInfo::None => ("double precision".to_string(), false),
            }
        }
        DataType::RealUnsigned => ("real".to_string(), false),
        DataType::DoubleUnsigned(_) | DataType::DoublePrecisionUnsigned => ("double precision".to_string(), false),
        DataType::DecimalUnsigned(info) | DataType::DecUnsigned(info) => {
            use sqlparser::ast::ExactNumberInfo;
            match info {
                ExactNumberInfo::PrecisionAndScale(p, s) => (format!("numeric({},{})", p, s), false),
                ExactNumberInfo::Precision(p) => (format!("numeric({})", p), false),
                ExactNumberInfo::None => ("numeric".to_string(), false),
            }
        }
        // ~keep MySQL UNSIGNED integer types. There is no dedicated "unsigned" neutral
        // type, so these canonicalize to the same-width signed spelling; the
        // neutral-type mapping (`sql_type_to_neutral`) maps them to the same-width
        // signed integer and documents the resulting range caveat.
        DataType::TinyIntUnsigned(_) => ("tinyint unsigned".to_string(), false),
        DataType::Int2Unsigned(_) | DataType::SmallIntUnsigned(_) => ("smallint unsigned".to_string(), false),
        DataType::MediumIntUnsigned(_) => ("mediumint unsigned".to_string(), false),
        DataType::IntUnsigned(_) | DataType::Int4Unsigned(_) | DataType::IntegerUnsigned(_) => {
            ("int unsigned".to_string(), false)
        }
        DataType::BigIntUnsigned(_) | DataType::Int8Unsigned(_) => ("bigint unsigned".to_string(), false),

        DataType::Varchar(len) | DataType::CharVarying(len) | DataType::CharacterVarying(len) => match len {
            Some(sqlparser::ast::CharacterLength::IntegerLength { length, .. }) => {
                (format!("varchar({})", length), false)
            }
            _ => ("text".to_string(), false),
        },
        DataType::Char(len) | DataType::Character(len) => match len {
            Some(sqlparser::ast::CharacterLength::IntegerLength { length, .. }) => (format!("char({})", length), false),
            _ => ("char(1)".to_string(), false),
        },
        DataType::Text => ("text".to_string(), false),

        DataType::Nvarchar(len) => match len {
            Some(sqlparser::ast::CharacterLength::IntegerLength { length, .. }) => {
                (format!("varchar({})", length), false)
            }
            _ => ("text".to_string(), false),
        },

        // ~keep T-SQL's unbounded `VARBINARY(MAX)`. Without this arm it fell to the
        // generic `other => other.to_string().to_lowercase()` branch below, which
        // renders `BinaryLength::Max` as the literal `"varbinary(max)"`.
        // `sql_type_to_neutral`'s `strip_precision` only strips a trailing
        // `(<digits>)`, so that survives intact, never matches the bare
        // `"varbinary"` arm, and resolves to the invalid neutral type
        // `"varbinary(max)"` rather than `"bytes"`. The `Varchar`/`Nvarchar` arms
        // above are unaffected because their `_` catch-all already routes
        // `CharacterLength::Max` to `"text"`.
        //
        // `DataType::Binary` needs no equivalent arm: sqlparser types it
        // `Option<u64>`, so `BINARY(MAX)` is unrepresentable and the bounded form
        // already round-trips through `strip_precision`.
        DataType::Varbinary(len) => match len {
            Some(sqlparser::ast::BinaryLength::IntegerLength { length }) => (format!("varbinary({})", length), false),
            _ => ("varbinary".to_string(), false),
        },
        DataType::Numeric(info) | DataType::Decimal(info) | DataType::Dec(info) => {
            use sqlparser::ast::ExactNumberInfo;
            match info {
                ExactNumberInfo::PrecisionAndScale(p, s) => (format!("numeric({},{})", p, s), false),
                ExactNumberInfo::Precision(p) => (format!("numeric({})", p), false),
                ExactNumberInfo::None => ("numeric".to_string(), false),
            }
        }

        DataType::Date => ("date".to_string(), false),
        DataType::Time(prec, tz) => {
            let base = match tz {
                TimezoneInfo::WithTimeZone | TimezoneInfo::Tz => "timetz",
                TimezoneInfo::WithoutTimeZone | TimezoneInfo::None => "time",
            };
            match prec {
                Some(p) => (format!("{}({})", base, p), false),
                None => (base.to_string(), false),
            }
        }
        DataType::Timestamp(prec, tz) => {
            let base = match tz {
                TimezoneInfo::WithTimeZone | TimezoneInfo::Tz => "timestamptz",
                TimezoneInfo::WithoutTimeZone | TimezoneInfo::None => "timestamp",
            };
            match prec {
                Some(p) => (format!("{}({})", base, p), false),
                None => (base.to_string(), false),
            }
        }
        DataType::Interval { .. } => ("interval".to_string(), false),

        DataType::JSON => ("json".to_string(), false),
        DataType::JSONB => ("jsonb".to_string(), false),

        DataType::Bytea => ("bytea".to_string(), false),

        DataType::Uuid => ("uuid".to_string(), false),

        DataType::Array(elem) => {
            let inner = match elem {
                ArrayElemTypeDef::SquareBracket(inner_dt, _) => {
                    let (inner_type, _) = normalize_data_type(inner_dt, domains, dialect);
                    inner_type
                }
                ArrayElemTypeDef::AngleBracket(inner_dt) => {
                    let (inner_type, _) = normalize_data_type(inner_dt, domains, dialect);
                    inner_type
                }
                ArrayElemTypeDef::Parenthesis(inner_dt) | ArrayElemTypeDef::ParenthesisNotNull(inner_dt) => {
                    let (inner_type, _) = normalize_data_type(inner_dt, domains, dialect);
                    inner_type
                }
                ArrayElemTypeDef::Qualified(inner_dt, _) => {
                    let (inner_type, _) = normalize_data_type(inner_dt, domains, dialect);
                    inner_type
                }
                ArrayElemTypeDef::None => "unknown".to_string(),
            };
            let short = match inner.as_str() {
                "integer" => "int",
                "character varying" => "text",
                _ => &inner,
            };
            (format!("{}[]", short), false)
        }

        // ~keep Preserve the declared width so downstream neutral-type resolution can
        // distinguish a single-bit `BIT`/`BIT(1)` (boolean-ish) from a multi-bit
        // `BIT(n)` (a bitfield in MySQL, a true bit string in PostgreSQL). `BIT
        // VARYING`/`VARBIT` has no fixed width worth preserving here.
        DataType::Bit(width) => match width {
            Some(w) => (format!("bit({})", w), false),
            None => ("bit".to_string(), false),
        },
        DataType::BitVarying(_) | DataType::VarBit(_) => ("bit varying".to_string(), false),

        other => (other.to_string().to_lowercase(), false),
    }
}

/// The lookup key of one part of an object name: its lowercased identifier, or
/// `None` for a part that is not an identifier (a function-call part).
pub(crate) fn object_name_part_key(part: &sqlparser::ast::ObjectNamePart) -> Option<String> {
    match part {
        sqlparser::ast::ObjectNamePart::Identifier(ident) => Some(ident.value.to_lowercase()),
        _ => None,
    }
}

pub(crate) fn object_name_to_key(name: &ObjectName) -> String {
    name.0
        .iter()
        .map(|part| object_name_part_key(part).unwrap_or_default())
        .collect::<Vec<_>>()
        .join(".")
}

pub(crate) fn ident_to_lower(ident: &sqlparser::ast::Ident) -> String {
    if ident.quote_style.is_some() {
        ident.value.clone()
    } else {
        ident.value.to_lowercase()
    }
}

/// The DDL-original spelling of an object name's final identifier part --
/// e.g. `table` in `schema.table` -- as raw material for lint rules that
/// need to see what the author actually typed, not the lookup key
/// [`object_name_to_key`] derives from it.
///
/// [`object_name_to_key`] lowercases every part unconditionally, quoted or
/// not, because that is what a case-insensitive catalog lookup needs. This
/// function instead applies [`ident_to_lower`]'s quote-aware rule to just
/// the final part: a quoted identifier keeps its literal casing (the
/// database preserves it verbatim), an unquoted one is folded to lowercase
/// (what an unquoted identifier resolves to in every dialect this catalog
/// targets). For a bare identifier this therefore equals the normalised
/// key's bare name -- the two values only diverge when the DDL quoted a
/// mixed-case or uppercase name, which is exactly the case a
/// naming-convention lint (SC-N02) needs to observe. Callers that need a
/// schema-qualified raw name must join this with their own separator; this
/// function intentionally returns only the bare part, since every current
/// caller only ever compares the bare table name against a casing
/// convention.
pub(crate) fn object_name_to_raw_name(name: &ObjectName) -> String {
    name.0
        .iter()
        .rev()
        .find_map(|part| match part {
            sqlparser::ast::ObjectNamePart::Identifier(ident) => Some(ident_to_lower(ident)),
            _ => None,
        })
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use crate::catalog::Catalog;
    use crate::dialect::SqlDialect;

    /// Helper to create a single-column table and return (sql_type, nullable).
    fn col_type(col_ddl: &str) -> (String, bool) {
        col_type_with_dialect(col_ddl, SqlDialect::PostgreSQL)
    }

    /// Helper to create a single-column table under a specific dialect and return
    /// (sql_type, nullable).
    fn col_type_with_dialect(col_ddl: &str, dialect: SqlDialect) -> (String, bool) {
        let ddl = format!("CREATE TABLE _t_ ({});", col_ddl);
        let catalog = Catalog::from_ddl_with_dialect(&[&ddl], &dialect).unwrap();
        let table = catalog.get_table("_t_").unwrap();
        let col = &table.columns[0];
        (col.sql_type.clone(), col.nullable)
    }

    #[test]
    fn test_timestamp_variants() {
        assert_eq!(col_type("a TIMESTAMP").0, "timestamp");
        assert_eq!(col_type("a TIMESTAMP WITH TIME ZONE").0, "timestamptz");
        assert_eq!(col_type("a TIMESTAMP WITHOUT TIME ZONE").0, "timestamp");
        assert_eq!(col_type("a TIMESTAMPTZ").0, "timestamptz");
    }

    #[test]
    fn test_varchar_with_length() {
        assert_eq!(col_type("a VARCHAR(255)").0, "varchar(255)");
        assert_eq!(col_type("a VARCHAR").0, "text");
    }

    #[test]
    fn test_numeric_with_precision() {
        assert_eq!(col_type("a NUMERIC(10,2)").0, "numeric(10,2)");
        assert_eq!(col_type("a NUMERIC(5)").0, "numeric(5)");
        assert_eq!(col_type("a NUMERIC").0, "numeric");
    }

    #[test]
    fn test_array_types() {
        assert_eq!(col_type("a INTEGER[]").0, "int[]");
        assert_eq!(col_type("a TEXT[]").0, "text[]");
    }

    #[test]
    fn test_boolean() {
        assert_eq!(col_type("a BOOLEAN").0, "boolean");
        assert_eq!(col_type("a BOOL").0, "boolean");
    }

    #[test]
    fn test_serial_types() {
        let (ty, nullable) = col_type("a SERIAL");
        assert_eq!(ty, "integer");
        assert!(!nullable, "SERIAL should be NOT NULL");

        let (ty, nullable) = col_type("a BIGSERIAL");
        assert_eq!(ty, "bigint");
        assert!(!nullable, "BIGSERIAL should be NOT NULL");

        let (ty, _) = col_type("a SMALLSERIAL");
        assert_eq!(ty, "smallint");
    }

    #[test]
    fn test_domain_types() {
        let catalog = Catalog::from_ddl(&[
            "CREATE DOMAIN positive_int AS INTEGER CHECK (VALUE > 0);",
            "CREATE TABLE _t_ (a positive_int);",
        ])
        .unwrap();
        let table = catalog.get_table("_t_").unwrap();
        assert_eq!(table.columns[0].sql_type, "integer");
    }

    #[test]
    fn test_domain_not_null() {
        let catalog = Catalog::from_ddl(&[
            "CREATE DOMAIN nonempty_text AS TEXT NOT NULL;",
            "CREATE TABLE _t_ (a nonempty_text);",
        ])
        .unwrap();
        let table = catalog.get_table("_t_").unwrap();
        assert_eq!(table.columns[0].sql_type, "text");
    }

    #[test]
    fn test_interval() {
        assert_eq!(col_type("a INTERVAL").0, "interval");
    }

    #[test]
    fn test_uuid() {
        assert_eq!(col_type("a UUID").0, "uuid");
    }

    #[test]
    fn test_json_jsonb() {
        assert_eq!(col_type("a JSON").0, "json");
        assert_eq!(col_type("a JSONB").0, "jsonb");
    }

    /// Regression for https://github.com/Goldziher/scythe/issues/73: a bare `FLOAT`
    /// (no precision) normalizes to 8-byte `double precision` everywhere except
    /// MySQL, where bare `FLOAT` is a genuine 4-byte type and normalizes to `real`.
    #[test]
    fn test_bare_float_normalizes_by_dialect() {
        assert_eq!(
            col_type_with_dialect("a FLOAT", SqlDialect::PostgreSQL).0,
            "double precision"
        );
        assert_eq!(
            col_type_with_dialect("a FLOAT", SqlDialect::MsSql).0,
            "double precision"
        );
        assert_eq!(col_type_with_dialect("a FLOAT", SqlDialect::MySQL).0, "real");
    }

    /// Regression for https://github.com/Goldziher/scythe/issues/75: the declared
    /// width of `BIT(n)` must survive normalization so downstream neutral-type
    /// resolution can distinguish `BIT(1)` (boolean-ish) from `BIT(n>1)` (a
    /// bitfield/bit string). `BIT` with no width has no distinguishable neutral
    /// type change, so it stays the bare `"bit"` string.
    #[test]
    fn test_bit_width_preserved() {
        assert_eq!(col_type("a BIT").0, "bit");
        assert_eq!(col_type("a BIT(1)").0, "bit(1)");
        assert_eq!(col_type("a BIT(8)").0, "bit(8)");
        assert_eq!(col_type("a BIT VARYING(16)").0, "bit varying");
        assert_eq!(col_type("a VARBIT(16)").0, "bit varying");
    }

    /// Regression for https://github.com/Goldziher/scythe/issues/74: MySQL's
    /// `UNSIGNED` numeric qualifier must normalize to a clean string with the
    /// display width discarded (`strip_precision` cannot rescue a string like
    /// `"bigint(20) unsigned"` because the parens are not trailing), so the
    /// neutral-type resolver has a matching arm instead of dying as
    /// `BackendError::UnknownType`.
    #[test]
    fn test_mysql_unsigned_types_normalize_without_width() {
        assert_eq!(
            col_type_with_dialect("a BIGINT(20) UNSIGNED", SqlDialect::MySQL).0,
            "bigint unsigned"
        );
        assert_eq!(
            col_type_with_dialect("a BIGINT UNSIGNED", SqlDialect::MySQL).0,
            "bigint unsigned"
        );
        assert_eq!(
            col_type_with_dialect("a INT(11) UNSIGNED", SqlDialect::MySQL).0,
            "int unsigned"
        );
        assert_eq!(
            col_type_with_dialect("a INT UNSIGNED", SqlDialect::MySQL).0,
            "int unsigned"
        );
        assert_eq!(
            col_type_with_dialect("a SMALLINT UNSIGNED", SqlDialect::MySQL).0,
            "smallint unsigned"
        );
        assert_eq!(
            col_type_with_dialect("a TINYINT UNSIGNED", SqlDialect::MySQL).0,
            "tinyint unsigned"
        );
        assert_eq!(
            col_type_with_dialect("a MEDIUMINT UNSIGNED", SqlDialect::MySQL).0,
            "mediumint unsigned"
        );
    }

    #[test]
    fn test_object_name_to_key() {
        use super::object_name_to_key;
        use sqlparser::ast::{Ident, ObjectName, ObjectNamePart};
        let name = ObjectName(vec![
            ObjectNamePart::Identifier(Ident::new("Public")),
            ObjectNamePart::Identifier(Ident::new("Users")),
        ]);
        assert_eq!(object_name_to_key(&name), "public.users");
    }

    #[test]
    fn test_ident_to_lower() {
        use super::ident_to_lower;
        use sqlparser::ast::Ident;
        assert_eq!(ident_to_lower(&Ident::new("FooBar")), "foobar");
        assert_eq!(ident_to_lower(&Ident::with_quote('"', "FooBar")), "FooBar");
    }
}
