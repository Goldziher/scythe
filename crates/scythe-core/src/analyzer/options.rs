//! Settings that change how every query is analyzed, as opposed to the
//! annotations of one query.

use std::fmt;
use std::str::FromStr;

/// Whether the elements of an array parameter may be NULL when no
/// `-- @nullable_elements` annotation says so.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ArrayElements {
    /// Elements are never NULL: `array<int32>`.
    #[default]
    NonNull,
    /// Elements may be NULL: `array<nullable<int32>>`.
    Nullable,
}

impl ArrayElements {
    /// Every accepted spelling, for error messages.
    pub const ACCEPTED: &'static str = "nullable | non_null";
}

impl FromStr for ArrayElements {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "nullable" => Ok(Self::Nullable),
            "non_null" => Ok(Self::NonNull),
            other => Err(format!(
                "unknown array_elements '{other}' (expected {})",
                Self::ACCEPTED
            )),
        }
    }
}

impl fmt::Display for ArrayElements {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::NonNull => "non_null",
            Self::Nullable => "nullable",
        })
    }
}

/// Project-wide analysis settings, from the `[scythe]` table of `scythe.toml`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AnalyzeOptions {
    /// Nullability of array parameter elements by default.
    pub array_elements: ArrayElements,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn array_elements_parses_both_spellings_and_defaults_to_non_null() {
        assert_eq!("nullable".parse(), Ok(ArrayElements::Nullable));
        assert_eq!("non_null".parse(), Ok(ArrayElements::NonNull));
        assert_eq!(ArrayElements::default(), ArrayElements::NonNull);
        assert_eq!(AnalyzeOptions::default().array_elements, ArrayElements::NonNull);
    }

    #[test]
    fn array_elements_rejects_an_unknown_value_naming_the_accepted_ones() {
        assert_eq!(
            "sometimes".parse::<ArrayElements>(),
            Err("unknown array_elements 'sometimes' (expected nullable | non_null)".to_string())
        );
    }
}
