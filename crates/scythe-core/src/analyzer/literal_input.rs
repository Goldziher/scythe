//! Whether PostgreSQL's input functions read an untyped quoted literal as a
//! value of a type.
//!
//! An untyped literal (`'42'`) takes the type of the operand it meets and is
//! parsed by that type's input function when the statement is prepared, so
//! `id = 'abc'` on a `bigint` column fails there. The syntax follows
//! PostgreSQL 16 and later. Only the types listed on [`InputType`] are checked;
//! any other type (`money`, `timestamp`, `json`, ...) has no validator here and
//! accepts every literal, leaving the check to the database.

use crate::catalog::Catalog;

use super::helpers::neutral_to_sql_label;
use super::type_conversion::strip_precision;

/// `printf`'s `isspace`, the whitespace PostgreSQL's input functions skip.
fn is_c_space(ch: char) -> bool {
    matches!(ch, ' ' | '\t' | '\n' | '\x0B' | '\x0C' | '\r')
}

/// The values PostgreSQL's boolean input accepts, including its unambiguous
/// prefixes (`t`, `tr`, `ye`, `of`, ...), compared case-insensitively.
const BOOLEAN_LITERALS: [&str; 19] = [
    "t", "tr", "tru", "true", "f", "fa", "fal", "fals", "false", "y", "ye", "yes", "n", "no", "on", "of", "off", "1",
    "0",
];

/// The radix prefixes of PostgreSQL 16's non-decimal integer input.
const RADIX_PREFIXES: [(&str, u32); 3] = [("0x", 16), ("0o", 8), ("0b", 2)];

/// Bytes of a UUID; the textual form is two hex digits per byte.
const UUID_BYTES: usize = 16;

/// Why an input function rejects a literal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Fault {
    Syntax,
    OutOfRange,
}

/// A type with a validator: the types whose input syntax is simple enough to
/// decide statically.
enum InputType<'c> {
    /// `smallint`, `integer` or `bigint` of `bits` bits, as `label` spells it.
    Integer {
        label: &'static str,
        bits: u32,
    },
    /// `real` (`single`) or `double precision`.
    Float {
        single: bool,
    },
    Numeric,
    Boolean,
    Uuid,
    /// An enum type of the catalog and its labels.
    Enum {
        name: String,
        labels: &'c [String],
    },
}

/// The message PostgreSQL gives for reading `text` as the type described by
/// `sql_type` (the column's declared type, when it has one) and `neutral_type`,
/// or `None` when it reads it or the type has no validator.
pub(super) fn input_error(catalog: &Catalog, sql_type: Option<&str>, neutral_type: &str, text: &str) -> Option<String> {
    let target = input_type(catalog, sql_type, neutral_type)?;
    let fault = target.check(text).err()?;
    Some(target.message(fault, text))
}

fn input_type<'c>(catalog: &'c Catalog, sql_type: Option<&str>, neutral_type: &str) -> Option<InputType<'c>> {
    let name = resolved_type_name(catalog, sql_type, neutral_type);
    match name.as_str() {
        "smallint" | "int2" | "smallserial" | "serial2" => Some(InputType::Integer {
            label: "smallint",
            bits: 16,
        }),
        "integer" | "int" | "int4" | "serial" | "serial4" => Some(InputType::Integer {
            label: "integer",
            bits: 32,
        }),
        "bigint" | "int8" | "bigserial" | "serial8" => Some(InputType::Integer {
            label: "bigint",
            bits: 64,
        }),
        "real" | "float4" => Some(InputType::Float { single: true }),
        "double precision" | "float8" | "float" | "double" => Some(InputType::Float { single: false }),
        "numeric" | "decimal" => Some(InputType::Numeric),
        "boolean" | "bool" => Some(InputType::Boolean),
        "uuid" => Some(InputType::Uuid),
        _ => catalog.get_enum(&name).map(|enum_type| InputType::Enum {
            name: name.clone(),
            labels: &enum_type.values,
        }),
    }
}

/// The lowercase base name of the type, a domain replaced by the type it is
/// built on. A computed expression has no declared type (or one spelled like
/// its neutral type): the neutral type stands in for it.
fn resolved_type_name(catalog: &Catalog, sql_type: Option<&str>, neutral_type: &str) -> String {
    let declared = sql_type.filter(|declared| *declared != neutral_type);
    let mut name = match declared {
        Some(declared) => strip_precision(&declared.trim().to_lowercase()),
        None => neutral_type
            .strip_prefix("enum::")
            .unwrap_or_else(|| neutral_to_sql_label(neutral_type))
            .to_string(),
    };
    while let Some(base) = catalog.get_domain_base_type(&name) {
        name = strip_precision(&base.trim().to_lowercase());
    }
    name
}

impl InputType<'_> {
    fn check(&self, text: &str) -> Result<(), Fault> {
        match self {
            Self::Integer { bits, .. } => check_integer(text, *bits),
            Self::Float { single } => check_float(text, *single),
            Self::Numeric => check_numeric(text),
            Self::Boolean => check_boolean(text),
            Self::Uuid => check_uuid(text),
            Self::Enum { labels, .. } => labels
                .iter()
                .any(|label| label == text)
                .then_some(())
                .ok_or(Fault::Syntax),
        }
    }

    fn label(&self) -> &'static str {
        match self {
            Self::Integer { label, .. } => label,
            Self::Float { single: true } => "real",
            Self::Float { single: false } => "double precision",
            Self::Numeric => "numeric",
            Self::Boolean => "boolean",
            Self::Uuid => "uuid",
            Self::Enum { .. } => "enum",
        }
    }

    fn message(&self, fault: Fault, text: &str) -> String {
        match (self, fault) {
            (Self::Enum { name, .. }, _) => format!("invalid input value for enum {name}: \"{text}\""),
            (_, Fault::Syntax) => format!("invalid input syntax for type {}: \"{text}\"", self.label()),
            (Self::Integer { .. }, Fault::OutOfRange) => {
                format!("value \"{text}\" is out of range for type {}", self.label())
            }
            (_, Fault::OutOfRange) => format!("\"{text}\" is out of range for type {}", self.label()),
        }
    }
}

/// An integer literal split into its sign and magnitude. `magnitude` is `None`
/// when it does not fit in 128 bits.
struct ParsedInteger {
    negative: bool,
    magnitude: Option<u128>,
}

/// Parse PostgreSQL 16's integer input: surrounding whitespace, an optional
/// sign, then decimal digits or a `0x`, `0o` or `0b` prefix and at least one
/// digit of that radix. A single `_` may separate two digits. `None` is a
/// syntax error.
fn parse_integer(text: &str) -> Option<ParsedInteger> {
    let trimmed = text.trim_matches(is_c_space);
    let (negative, unsigned) = match trimmed.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, trimmed.strip_prefix('+').unwrap_or(trimmed)),
    };
    let (radix, digits) = split_radix(unsigned);
    let values = digit_values(digits, radix)?;
    let magnitude = values.iter().try_fold(0u128, |acc, &digit| {
        acc.checked_mul(u128::from(radix))?.checked_add(u128::from(digit))
    });
    Some(ParsedInteger { negative, magnitude })
}

fn split_radix(unsigned: &str) -> (u32, &str) {
    RADIX_PREFIXES
        .iter()
        .find(|(prefix, _)| {
            unsigned
                .get(..prefix.len())
                .is_some_and(|head| head.eq_ignore_ascii_case(prefix))
        })
        .map_or((10, unsigned), |&(prefix, radix)| (radix, &unsigned[prefix.len()..]))
}

/// The value of each digit of `digits`, `None` when it is empty, holds a
/// character that is not a digit of `radix`, or places a `_` anywhere but
/// between two digits.
fn digit_values(digits: &str, radix: u32) -> Option<Vec<u32>> {
    let chars: Vec<char> = digits.chars().collect();
    let mut values = Vec::with_capacity(chars.len());
    for (index, &ch) in chars.iter().enumerate() {
        if ch != '_' {
            values.push(ch.to_digit(radix)?);
            continue;
        }
        let between_digits = index > 0 && chars.get(index + 1).is_some_and(|next| next.is_digit(radix));
        if !between_digits {
            return None;
        }
    }
    (!values.is_empty()).then_some(values)
}

fn check_integer(text: &str, bits: u32) -> Result<(), Fault> {
    let parsed = parse_integer(text).ok_or(Fault::Syntax)?;
    let largest_magnitude = if parsed.negative {
        1u128 << (bits - 1)
    } else {
        (1u128 << (bits - 1)) - 1
    };
    match parsed.magnitude {
        Some(magnitude) if magnitude <= largest_magnitude => Ok(()),
        _ => Err(Fault::OutOfRange),
    }
}

fn check_float(text: &str, single: bool) -> Result<(), Fault> {
    let trimmed = text.trim_matches(is_c_space);
    let wide: f64 = trimmed.parse().map_err(|_| Fault::Syntax)?;
    let overflows_double = wide.is_infinite() && !is_infinity_word(trimmed);
    let overflows_single = single && wide.is_finite() && (wide as f32).is_infinite();
    if overflows_double || overflows_single {
        return Err(Fault::OutOfRange);
    }
    Ok(())
}

fn is_infinity_word(text: &str) -> bool {
    let word = text.trim_start_matches(['+', '-']);
    word.eq_ignore_ascii_case("inf") || word.eq_ignore_ascii_case("infinity")
}

/// `numeric` has no range here: a decimal or exponent number, `NaN`, an
/// infinity, or any integer PostgreSQL 16 reads.
fn check_numeric(text: &str) -> Result<(), Fault> {
    let is_number = text.trim_matches(is_c_space).parse::<f64>().is_ok() || parse_integer(text).is_some();
    is_number.then_some(()).ok_or(Fault::Syntax)
}

fn check_boolean(text: &str) -> Result<(), Fault> {
    let lowered = text.trim_matches(is_c_space).to_ascii_lowercase();
    BOOLEAN_LITERALS
        .contains(&lowered.as_str())
        .then_some(())
        .ok_or(Fault::Syntax)
}

/// 32 hex digits, optionally in braces, with a hyphen allowed after any group
/// of four digits.
fn check_uuid(text: &str) -> Result<(), Fault> {
    let inner = match text.strip_prefix('{') {
        Some(rest) => rest.strip_suffix('}').ok_or(Fault::Syntax)?,
        None => text,
    };
    let mut chars = inner.chars().peekable();
    for byte in 0..UUID_BYTES {
        for _ in 0..2 {
            chars.next().filter(char::is_ascii_hexdigit).ok_or(Fault::Syntax)?;
        }
        let ends_group = byte % 2 == 1 && byte < UUID_BYTES - 1;
        if ends_group && chars.peek() == Some(&'-') {
            chars.next();
        }
    }
    chars.next().is_none().then_some(()).ok_or(Fault::Syntax)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn catalog() -> Catalog {
        Catalog::from_ddl(&[
            "CREATE TYPE status AS ENUM ('active', 'inactive');",
            "CREATE DOMAIN positive_int AS INTEGER;",
            "CREATE DOMAIN positive_small AS positive_int;",
            "CREATE DOMAIN cents AS MONEY;",
        ])
        .unwrap()
    }

    fn error(sql_type: Option<&str>, neutral: &str, text: &str) -> Option<String> {
        input_error(&catalog(), sql_type, neutral, text)
    }

    #[test]
    fn integers_follow_the_postgres_16_grammar() {
        let valid = [
            "0",
            "42",
            "-42",
            "+42",
            " 42 ",
            "\t42\n",
            "007",
            "1_000",
            "1_0_0",
            "0x1F",
            "0X1f",
            "0o17",
            "0O17",
            "0b101",
            "0B101",
            "-0x10",
            "+0b1",
            "0x1_F",
            "0b1_0",
            "9223372036854775807",
            "-9223372036854775808",
        ];
        for text in valid {
            assert_eq!(error(Some("bigint"), "int64", text), None, "{text:?}");
        }
        let invalid = [
            "", " ", "-", "+", "abc", "1.5", "1e3", "0x", "0xZZ", "0x_1", "0b2", "0o8", "0b", "1__0", "_1", "1_",
            "1_ 0", "- 1", "--1", "4 2", "1,000",
        ];
        for text in invalid {
            assert_eq!(
                error(Some("bigint"), "int64", text),
                Some(format!("invalid input syntax for type bigint: \"{text}\"")),
                "{text:?}"
            );
        }
    }

    #[test]
    fn integers_outside_the_range_of_their_width_are_out_of_range() {
        let cases = [
            ("smallint", "int16", "32768", "smallint"),
            ("smallint", "int16", "-32769", "smallint"),
            ("int2", "int16", "40000", "smallint"),
            ("integer", "int32", "2147483648", "integer"),
            ("integer", "int32", "0xFFFFFFFF", "integer"),
            ("bigint", "int64", "9223372036854775808", "bigint"),
            ("bigint", "int64", "99999999999999999999", "bigint"),
            (
                "bigint",
                "int64",
                "99999999999999999999999999999999999999999999",
                "bigint",
            ),
            ("bigint", "int64", "0x10000000000000000", "bigint"),
        ];
        for (sql_type, neutral, text, label) in cases {
            assert_eq!(
                error(Some(sql_type), neutral, text),
                Some(format!("value \"{text}\" is out of range for type {label}")),
                "{sql_type} {text}"
            );
        }
        for (sql_type, neutral, text) in [
            ("smallint", "int16", "32767"),
            ("smallint", "int16", "-32768"),
            ("integer", "int32", "-2147483648"),
            ("integer", "int32", "0x7FFFFFFF"),
        ] {
            assert_eq!(error(Some(sql_type), neutral, text), None, "{sql_type} {text}");
        }
    }

    #[test]
    fn floats_accept_numbers_and_the_special_values() {
        for text in [
            "1.5",
            "-1.5",
            "+1.5",
            ".5",
            "5.",
            "1e3",
            "1E-3",
            "1.5e+3",
            " 2 ",
            "NaN",
            "nan",
            "Infinity",
            "-Infinity",
            "inf",
            "+inf",
            "-INF",
            "3.4028234e38",
        ] {
            assert_eq!(error(Some("real"), "float32", text), None, "real {text:?}");
            assert_eq!(
                error(Some("double precision"), "float64", text),
                None,
                "double {text:?}"
            );
        }
        for text in ["", "fast", "1,5", "1e", "1.2.3", "0x10", "1_0", "--1"] {
            assert_eq!(
                error(Some("real"), "float32", text),
                Some(format!("invalid input syntax for type real: \"{text}\"")),
                "real {text:?}"
            );
            assert_eq!(
                error(Some("double precision"), "float64", text),
                Some(format!("invalid input syntax for type double precision: \"{text}\"")),
                "double {text:?}"
            );
        }
    }

    #[test]
    fn floats_beyond_their_range_are_out_of_range() {
        let cases = [
            ("real", "float32", "1e50", "real"),
            ("real", "float32", "-1e50", "real"),
            ("float4", "float32", "3.5e38", "real"),
            ("double precision", "float64", "1e400", "double precision"),
            ("float8", "float64", "-1e400", "double precision"),
        ];
        for (sql_type, neutral, text, label) in cases {
            assert_eq!(
                error(Some(sql_type), neutral, text),
                Some(format!("\"{text}\" is out of range for type {label}")),
                "{sql_type} {text}"
            );
        }
        assert_eq!(error(Some("double precision"), "float64", "1e50"), None);
    }

    #[test]
    fn numeric_accepts_decimal_exponent_and_integer_syntax_of_any_size() {
        for text in [
            "12.50",
            "-12.50",
            ".5",
            "1e400",
            "NaN",
            "Infinity",
            "0x1F",
            "1_000",
            "99999999999999999999999999999999999999999999",
        ] {
            assert_eq!(error(Some("numeric(10, 2)"), "decimal", text), None, "{text:?}");
        }
        for text in ["", "1,5", "abc", "1.2.3"] {
            assert_eq!(
                error(Some("numeric(10, 2)"), "decimal", text),
                Some(format!("invalid input syntax for type numeric: \"{text}\"")),
                "{text:?}"
            );
        }
    }

    #[test]
    fn booleans_accept_the_unambiguous_prefixes() {
        for text in [
            "t", "TRUE", " true ", "tr", "f", "False", "y", "YES", "n", "no", "on", "ON", "of", "off", "1", "0",
        ] {
            assert_eq!(error(Some("boolean"), "bool", text), None, "{text:?}");
        }
        for text in ["", "o", "maybe", "truee", "2", "yes please"] {
            assert_eq!(
                error(Some("boolean"), "bool", text),
                Some(format!("invalid input syntax for type boolean: \"{text}\"")),
                "{text:?}"
            );
        }
    }

    #[test]
    fn uuids_accept_the_forms_postgres_reads() {
        for text in [
            "a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11",
            "A0EEBC99-9C0B-4EF8-BB6D-6BB9BD380A11",
            "a0eebc999c0b4ef8bb6d6bb9bd380a11",
            "{a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11}",
            "{a0eebc999c0b4ef8bb6d6bb9bd380a11}",
            "a0ee-bc99-9c0b-4ef8-bb6d-6bb9-bd38-0a11",
            "a0eebc99-9c0b4ef8bb6d6bb9bd380a11",
        ] {
            assert_eq!(error(Some("uuid"), "uuid", text), None, "{text}");
        }
        for text in [
            "",
            "abc",
            "a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a1",
            "a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a111",
            "g0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11",
            "{a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11",
            "a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11}",
            "a0eebc99--9c0b-4ef8-bb6d-6bb9bd380a11",
            "a0e-ebc99-9c0b-4ef8-bb6d-6bb9bd380a11",
            "-a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11",
            " a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11",
        ] {
            assert_eq!(
                error(Some("uuid"), "uuid", text),
                Some(format!("invalid input syntax for type uuid: \"{text}\"")),
                "{text:?}"
            );
        }
    }

    #[test]
    fn enums_accept_exactly_their_labels() {
        assert_eq!(error(Some("status"), "enum::status", "active"), None);
        assert_eq!(error(None, "enum::status", "inactive"), None);
        for text in ["Active", "active ", "banned", ""] {
            assert_eq!(
                error(Some("status"), "enum::status", text),
                Some(format!("invalid input value for enum status: \"{text}\"")),
                "{text:?}"
            );
        }
    }

    #[test]
    fn types_without_a_validator_accept_every_literal() {
        for (sql_type, neutral) in [
            ("money", "decimal"),
            ("smallmoney", "decimal"),
            ("cents", "decimal"),
            ("text", "string"),
            ("varchar(20)", "string"),
            ("timestamptz", "datetime_tz"),
            ("date", "date"),
            ("jsonb", "json"),
            ("integer[]", "array<int32>"),
            ("bytea", "bytes"),
            ("inet", "inet"),
            ("tinyint", "int16"),
        ] {
            assert_eq!(error(Some(sql_type), neutral, "$5.00 not a value"), None, "{sql_type}");
        }
        assert_eq!(error(None, "unknown", "abc"), None);
        assert_eq!(error(None, "__unknown_column__x", "abc"), None);
    }

    #[test]
    fn domains_are_validated_as_the_type_they_are_built_on() {
        assert_eq!(error(Some("positive_int"), "int32", "7"), None);
        assert_eq!(
            error(Some("positive_int"), "int32", "x"),
            Some("invalid input syntax for type integer: \"x\"".to_string())
        );
        assert_eq!(
            error(Some("positive_small"), "int32", "x"),
            Some("invalid input syntax for type integer: \"x\"".to_string())
        );
    }

    #[test]
    fn a_declared_type_spelled_like_the_neutral_type_is_a_computed_expression() {
        assert_eq!(
            error(Some("int64"), "int64", "x"),
            Some("invalid input syntax for type bigint: \"x\"".to_string())
        );
        assert_eq!(error(Some("money"), "decimal", "x"), None);
    }

    #[test]
    fn a_missing_declared_type_falls_back_to_the_neutral_type() {
        assert_eq!(
            error(None, "int16", "40000"),
            Some("value \"40000\" is out of range for type smallint".to_string())
        );
        assert_eq!(
            error(None, "bool", "maybe"),
            Some("invalid input syntax for type boolean: \"maybe\"".to_string())
        );
        assert_eq!(error(None, "string", "anything"), None);
    }
}
