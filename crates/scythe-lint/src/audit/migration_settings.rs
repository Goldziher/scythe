//! The `[audit.migration]` settings of `scythe.toml`: what the audit cannot
//! read from the migration files and needs to know about the database they run
//! on.
//!
//! ```toml
//! [audit.migration]
//! pg_version = 15                      # the PostgreSQL major version; default 15
//! lock_timeout_set_externally = false  # the role or database sets lock_timeout
//! stable_functions = ["my_schema_tag"] # functions known to be STABLE or IMMUTABLE
//! ```
//!
//! `pg_version` drives every rule whose advice or verdict depends on the
//! server:
//!
//! | Version | Effect |
//! |---|---|
//! | before 11 | `ADD COLUMN ... DEFAULT <expr>` rewrites the table whatever the expression (`SC-MIG25`) |
//! | before 12 | `ALTER TYPE ... ADD VALUE` in a transaction block is an error (`SC-MIG26`); `REINDEX CONCURRENTLY` does not exist, so `SC-MIG29` stays silent |
//! | before 14 | `DETACH PARTITION CONCURRENTLY` does not exist, so `SC-MIG31` stays silent |
//!
//! Unknown keys are an error, so a misspelled option cannot silently do
//! nothing.

use serde::Deserialize;

/// A PostgreSQL major version (`15` for 15.4).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Deserialize)]
#[serde(try_from = "u32")]
pub struct PgVersion(u32);

impl PgVersion {
    /// The version assumed when `pg_version` is not set.
    pub const DEFAULT: Self = Self(15);

    /// The oldest major version a setting may name.
    pub const OLDEST: u32 = 9;

    /// The newest major version a setting may name.
    pub const NEWEST: u32 = 99;

    /// The first version in which `ADD COLUMN` with a non-volatile default is a
    /// catalog-only change.
    pub const FAST_COLUMN_DEFAULT: u32 = 11;

    /// The first version that allows `ALTER TYPE ... ADD VALUE` in a
    /// transaction block, and has `REINDEX CONCURRENTLY`.
    pub const ENUM_ADD_VALUE_IN_TRANSACTION: u32 = 12;

    /// The first version in which `ATTACH PARTITION` takes `SHARE UPDATE
    /// EXCLUSIVE` on the parent table instead of `ACCESS EXCLUSIVE`.
    pub const ATTACH_PARTITION_LIGHT_LOCK: u32 = 12;

    /// The first version that has `REINDEX CONCURRENTLY`.
    pub const REINDEX_CONCURRENTLY: u32 = 12;

    /// The first version that has `DETACH PARTITION CONCURRENTLY`.
    pub const DETACH_PARTITION_CONCURRENTLY: u32 = 14;

    /// The version `major`, `None` when outside [`Self::OLDEST`] to
    /// [`Self::NEWEST`].
    pub const fn new(major: u32) -> Option<Self> {
        if major >= Self::OLDEST && major <= Self::NEWEST {
            Some(Self(major))
        } else {
            None
        }
    }

    /// The major version.
    pub const fn major(self) -> u32 {
        self.0
    }

    /// Whether the server is at `major` or newer.
    pub const fn at_least(self, major: u32) -> bool {
        self.0 >= major
    }
}

impl Default for PgVersion {
    fn default() -> Self {
        Self::DEFAULT
    }
}

impl TryFrom<u32> for PgVersion {
    type Error = String;

    fn try_from(major: u32) -> Result<Self, Self::Error> {
        Self::new(major).ok_or_else(|| {
            format!(
                "pg_version {major} is out of range (expected a PostgreSQL major version from {} to {})",
                Self::OLDEST,
                Self::NEWEST
            )
        })
    }
}

/// The `[audit.migration]` table.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct MigrationSettings {
    /// The PostgreSQL major version the migrations run on.
    pub pg_version: PgVersion,
    /// The role, database or connection sets `lock_timeout`, so a migration
    /// does not need to (`SC-MIG20` stays silent).
    pub lock_timeout_set_externally: bool,
    /// Functions known to be `STABLE` or `IMMUTABLE`, added to the built-in list
    /// that `SC-MIG25` and `SC-MIG39` read. A name may be qualified
    /// (`public.tenant_slug`); names are compared case-insensitively on their
    /// last segment, without the schema. An empty name, one with whitespace and
    /// one with an empty dot-separated segment (`.name`, `a..b`, `name.`) is an error.
    #[serde(deserialize_with = "deserialize_stable_functions")]
    pub stable_functions: Vec<String>,
}

impl MigrationSettings {
    /// The settings when `[audit.migration]` is absent.
    pub const fn new() -> Self {
        Self {
            pg_version: PgVersion::DEFAULT,
            lock_timeout_set_externally: false,
            stable_functions: Vec::new(),
        }
    }

    /// The names of `stable_functions` as the matchers compare them: the last
    /// segment, lowercased.
    pub fn stable_function_names(&self) -> Vec<String> {
        self.stable_functions
            .iter()
            .map(|name| stable_function_base_name(name).to_ascii_lowercase())
            .collect()
    }

    /// These settings for a server at `pg_version`.
    #[must_use]
    pub fn with_pg_version(self, pg_version: PgVersion) -> Self {
        Self { pg_version, ..self }
    }

    /// These settings with `lock_timeout_set_externally` set to `external`.
    #[must_use]
    pub fn with_lock_timeout_set_externally(self, external: bool) -> Self {
        Self {
            lock_timeout_set_externally: external,
            ..self
        }
    }

    /// These settings with `names` as the user's `stable_functions`.
    #[must_use]
    pub fn with_stable_functions(self, names: &[&str]) -> Self {
        Self {
            stable_functions: names.iter().map(|name| (*name).to_string()).collect(),
            ..self
        }
    }
}

/// The last dot-separated segment of a function name: `tenant_slug` for
/// `public.tenant_slug`.
fn stable_function_base_name(name: &str) -> &str {
    name.rsplit('.').next().unwrap_or(name)
}

fn deserialize_stable_functions<'de, D>(deserializer: D) -> Result<Vec<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let names = Vec::<String>::deserialize(deserializer)?;
    for name in &names {
        if name.chars().any(char::is_whitespace) || name.split('.').any(str::is_empty) {
            return Err(serde::de::Error::custom(format!(
                "stable_functions entry {name:?} is not a function name (expected a name such as \"tenant_slug\" or \"public.tenant_slug\", without whitespace)"
            )));
        }
    }
    Ok(names)
}

impl Default for MigrationSettings {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(source: &str) -> Result<MigrationSettings, toml::de::Error> {
        toml::from_str(source)
    }

    #[test]
    fn an_empty_table_is_the_default_settings() {
        let settings = parse("").unwrap();
        assert_eq!(settings, MigrationSettings::default());
        assert_eq!(settings.pg_version.major(), 15);
        assert!(!settings.lock_timeout_set_externally);
        assert!(settings.stable_functions.is_empty());
    }

    #[test]
    fn every_option_is_read() {
        let settings = parse(
            "pg_version = 11\nlock_timeout_set_externally = true\nstable_functions = [\"tenant_slug\", \"Brand_Tag\"]\n",
        )
        .unwrap();
        assert_eq!(settings.pg_version.major(), 11);
        assert!(settings.lock_timeout_set_externally);
        assert_eq!(settings.stable_functions, ["tenant_slug", "Brand_Tag"]);
    }

    #[test]
    fn an_unknown_key_is_an_error_that_names_it() {
        let error = parse("pg_versoin = 14\n").unwrap_err().to_string();
        assert!(error.contains("pg_versoin"), "{error}");
    }

    #[test]
    fn a_value_of_the_wrong_type_is_an_error() {
        for source in [
            "pg_version = \"15\"",
            "pg_version = 15.5",
            "pg_version = [15]",
            "lock_timeout_set_externally = \"yes\"",
            "stable_functions = \"now\"",
            "stable_functions = [1]",
        ] {
            assert!(parse(source).is_err(), "{source}");
        }
    }

    #[test]
    fn a_stable_function_may_be_qualified_and_is_compared_by_its_last_segment() {
        let settings = parse("stable_functions = [\"public.Tenant_Slug\", \"Brand_Tag\"]\n").unwrap();
        assert_eq!(settings.stable_function_names(), ["tenant_slug", "brand_tag"]);
    }

    #[test]
    fn an_empty_or_blank_stable_function_is_an_error_that_names_the_key() {
        for entry in [
            "",
            " ",
            "tenant slug",
            " tenant_slug",
            "public.",
            ".tenant_slug ",
            ".tenant_slug",
            "public..tenant_slug",
            ".",
        ] {
            let error = parse(&format!("stable_functions = [{entry:?}]\n"))
                .unwrap_err()
                .to_string();
            assert!(error.contains("stable_functions"), "{entry:?}: {error}");
        }
    }

    #[test]
    fn a_version_out_of_range_is_an_error() {
        for source in [
            "pg_version = 0",
            "pg_version = 8",
            "pg_version = 100",
            "pg_version = -15",
        ] {
            assert!(parse(source).is_err(), "{source}");
        }
        let error = parse("pg_version = 8").unwrap_err().to_string();
        assert!(error.contains("out of range"), "{error}");
    }

    #[test]
    fn versions_compare_by_major() {
        let eleven = PgVersion::new(11).unwrap();
        assert!(eleven.at_least(11));
        assert!(!eleven.at_least(12));
        assert!(PgVersion::DEFAULT.at_least(PgVersion::DETACH_PARTITION_CONCURRENTLY));
        assert_eq!(PgVersion::new(100), None);
    }
}
