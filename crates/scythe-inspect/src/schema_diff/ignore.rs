//! Objects a drift check must not look at.
//!
//! A database shared with other tools holds objects the project's schema will
//! never declare: another library's tables, extension-created objects, a job
//! queue's schema. Reporting each of them as drift makes the check unusable as
//! a CI gate, so `[check] ignore_objects` removes them from both sides of the
//! comparison before any rule runs.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};

use glob::{MatchOptions, Pattern};

use super::model::SchemaDescription;

/// Object names compare case-insensitively, as unquoted identifiers do; the
/// name is not a path, so `.` and a leading `.` carry no special meaning.
const MATCH_OPTIONS: MatchOptions = MatchOptions {
    case_sensitive: false,
    require_literal_separator: false,
    require_literal_leading_dot: false,
};

/// A configured glob that cannot match object names.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("invalid glob '{glob}': {reason}")]
pub struct InvalidGlob {
    /// The glob as configured.
    pub glob: String,
    /// Why it was rejected.
    pub reason: String,
}

/// A list of object-name globs excluded from drift comparison.
///
/// A glob matches an object when it matches the object's qualified name
/// (`schema.name`) or its bare `name`, ignoring case. The syntax is the one of
/// the `schema = [...]` globs: `*`, `?`, `[abc]` and `[!abc]`. `*` matches
/// any run of characters, `.` included, and `**` means the same as `*`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct IgnoreObjects {
    patterns: Vec<Pattern>,
}

impl IgnoreObjects {
    /// Build the matcher from the configured globs.
    ///
    /// # Errors
    ///
    /// The first glob that is not valid glob syntax, such as an unclosed `[`.
    pub fn new<S: AsRef<str>>(globs: &[S]) -> Result<Self, InvalidGlob> {
        let patterns = globs
            .iter()
            .map(|glob| compile(glob.as_ref()))
            .collect::<Result<_, _>>()?;
        Ok(Self { patterns })
    }

    /// The matcher for the globs of `self` and of `other`.
    #[must_use]
    pub fn merged(mut self, other: Self) -> Self {
        self.patterns.extend(other.patterns);
        self
    }

    /// Whether no glob is configured.
    pub fn is_empty(&self) -> bool {
        self.patterns.is_empty()
    }

    /// Whether an object called `name` (qualified or bare) is ignored.
    pub fn matches(&self, name: &str) -> bool {
        let qualified = name.replace('"', "");
        let bare = bare_name(name).trim_matches('"');
        self.patterns
            .iter()
            .any(|pattern| pattern.matches_with(&qualified, MATCH_OPTIONS) || pattern.matches_with(bare, MATCH_OPTIONS))
    }

    /// The live `description` without the ignored tables, enums and
    /// composites, and the number of distinct ignored objects. Borrowed
    /// unchanged when nothing is configured.
    pub fn apply<'a>(&self, description: &'a SchemaDescription) -> (Cow<'a, SchemaDescription>, usize) {
        self.filter(description, None)
    }

    /// A DDL `description` without the ignored objects.
    ///
    /// An object the DDL wrote without a schema is matched under the name of
    /// the live object it compares against (the search-path winner in `live`),
    /// so `public.users` ignores a DDL `CREATE TABLE users`.
    pub fn apply_ddl<'a>(
        &self,
        description: &'a SchemaDescription,
        live: &SchemaDescription,
    ) -> Cow<'a, SchemaDescription> {
        self.filter(description, Some(live)).0
    }

    fn filter<'a>(
        &self,
        description: &'a SchemaDescription,
        live: Option<&SchemaDescription>,
    ) -> (Cow<'a, SchemaDescription>, usize) {
        if self.is_empty() {
            return (Cow::Borrowed(description), 0);
        }
        let mut kept = SchemaDescription::new();
        let tables = self.retain(
            &description.tables,
            &mut kept.tables,
            live.map(|live| &live.tables),
            |table| &table.display_name,
        );
        let enums = self.retain(
            &description.enums,
            &mut kept.enums,
            live.map(|live| &live.enums),
            |entry| &entry.display_name,
        );
        let composites = self.retain(
            &description.composites,
            &mut kept.composites,
            live.map(|live| &live.composites),
            |entry| &entry.display_name,
        );
        (Cow::Owned(kept), tables + enums + composites)
    }

    /// Copy the entries of `source` that are not ignored into `kept`, and count
    /// the distinct display names that were dropped. Aliased entries share a
    /// display name, so an alias and its qualified entry count once.
    ///
    /// With `live` set, an entry whose name has no schema is matched under the
    /// display name of the `live` entry sharing its key, when there is one.
    fn retain<T: Clone>(
        &self,
        source: &BTreeMap<String, T>,
        kept: &mut BTreeMap<String, T>,
        live: Option<&BTreeMap<String, T>>,
        display_name: impl Fn(&T) -> &String,
    ) -> usize {
        let mut ignored = BTreeSet::new();
        for (key, entry) in source {
            let name = display_name(entry);
            let matched = live
                .filter(|_| bare_name(name) == name)
                .and_then(|live| live.get(key))
                .map_or(name, &display_name);
            if self.matches(matched) {
                ignored.insert(name.to_lowercase());
            } else {
                kept.insert(key.clone(), entry.clone());
            }
        }
        ignored.len()
    }
}

/// Compile one configured glob. A run of `*` is one `*`: object names have no
/// path components for a recursive `**` to span, and `*` already crosses `.`.
fn compile(glob: &str) -> Result<Pattern, InvalidGlob> {
    let mut collapsed = String::with_capacity(glob.len());
    for character in glob.chars() {
        if character != '*' || !collapsed.ends_with('*') {
            collapsed.push(character);
        }
    }
    Pattern::new(&collapsed).map_err(|error| InvalidGlob {
        glob: glob.to_string(),
        reason: error.to_string(),
    })
}

/// The part of `name` after its schema qualifier. The qualifier ends at the
/// last `.` outside double quotes, so `app."a.b"` has the bare name `"a.b"`.
fn bare_name(name: &str) -> &str {
    let mut in_quotes = false;
    let mut bare_start = 0;
    for (index, character) in name.char_indices() {
        match character {
            '"' => in_quotes = !in_quotes,
            '.' if !in_quotes => bare_start = index + 1,
            _ => {}
        }
    }
    &name[bare_start..]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::schema_diff::model::{CompositeDescription, EnumDescription, TableDescription};

    #[test]
    fn should_match_globs_against_qualified_and_bare_names() {
        let cases = [
            ("other_tool_*", "public.other_tool_jobs", true),
            ("other_tool_*", "other_tool_jobs", true),
            ("queue.*", "queue.jobs", true),
            ("queue.*", "public.jobs", false),
            ("public.job_state", "public.job_state", true),
            ("public.job_state", "app.job_state", false),
            ("users", "public.users", true),
            ("users", "public.users_archive", false),
            ("user?", "public.users", true),
            ("user?", "public.user", false),
            ("*", "public.anything", true),
            ("*_tmp", "public.Cache_TMP", true),
            ("Queue.*", "queue.jobs", true),
            ("a*b*c", "a_x_b_y_c", true),
            ("a*b*c", "a_x_c_y_b", false),
            ("", "public.users", false),
            ("user[sz]", "public.users", true),
            ("user[!s]", "public.users", false),
            ("public.*", "public.users", true),
            ("other.*", "public.other_tool", false),
        ];
        for (glob, name, expected) in cases {
            assert_eq!(
                IgnoreObjects::new(&[glob]).unwrap().matches(name),
                expected,
                "{glob} vs {name}"
            );
        }
    }

    #[test]
    fn should_split_the_schema_off_at_a_dot_outside_quotes() {
        let cases = [
            ("a.b", "b"),
            ("b", "b"),
            ("app.\"a.b\"", "\"a.b\""),
            ("\"a.b\"", "\"a.b\""),
            ("\"s.t\".\"a.b\"", "\"a.b\""),
            ("app.", ""),
        ];
        for (name, expected) in cases {
            assert_eq!(bare_name(name), expected, "{name}");
        }
    }

    #[test]
    fn should_match_the_bare_name_of_a_quoted_identifier_that_contains_a_dot() {
        let cases = [
            ("a.b", "app.\"a.b\"", true),
            ("app.a.b", "app.\"a.b\"", true),
            ("b", "app.\"a.b\"", false),
            ("a.*", "app.\"a.b\"", true),
        ];
        for (glob, name, expected) in cases {
            assert_eq!(
                IgnoreObjects::new(&[glob]).unwrap().matches(name),
                expected,
                "{glob} vs {name}"
            );
        }
    }

    #[test]
    fn should_reject_a_glob_that_is_not_valid_syntax() {
        let error = IgnoreObjects::new(&["ok_*", "b["]).unwrap_err();
        assert_eq!(error.glob, "b[");
        assert!(error.to_string().starts_with("invalid glob 'b[': "), "{error}");
        assert!(IgnoreObjects::new(&["ok_*", "[a-c]_*"]).is_ok());
    }

    #[test]
    fn should_read_a_double_star_like_a_single_star() {
        let cases = [
            ("queue.**", "queue.job", true),
            ("queue.*", "queue.job", true),
            ("**", "public.users", true),
            ("a**b", "a_x_b", true),
            ("a***b", "a_x_b", true),
            ("queue.**", "public.job", false),
        ];
        for (glob, name, expected) in cases {
            assert_eq!(
                IgnoreObjects::new(&[glob]).unwrap().matches(name),
                expected,
                "{glob} vs {name}"
            );
        }
    }

    #[test]
    fn should_match_the_globs_of_both_matchers_when_merged() {
        let merged = IgnoreObjects::new(&["queue_*"])
            .unwrap()
            .merged(IgnoreObjects::new(&["tmp_*"]).unwrap());

        assert_eq!(merged, IgnoreObjects::new(&["queue_*", "tmp_*"]).unwrap());
        assert!(merged.matches("public.queue_jobs"));
        assert!(merged.matches("public.tmp_x"));
        assert!(!merged.matches("public.orders"));
        assert_eq!(
            IgnoreObjects::default().merged(IgnoreObjects::default()),
            IgnoreObjects::default()
        );
    }

    #[test]
    fn should_ignore_nothing_without_globs() {
        let ignore = IgnoreObjects::new::<&str>(&[]).unwrap();
        assert!(ignore.is_empty());
        assert!(!ignore.matches("public.users"));
    }

    fn description() -> SchemaDescription {
        let mut description = SchemaDescription::new();
        for (key, name) in [
            ("users", "public.users"),
            ("jobs", "queue.jobs"),
            ("other_tool_x", "public.other_tool_x"),
        ] {
            description.tables.insert(key.to_string(), TableDescription::new(name));
        }
        description.tables.insert(
            "other_tool_x_alias".to_string(),
            TableDescription::new("public.other_tool_x"),
        );
        description.enums.insert(
            "job_state".to_string(),
            EnumDescription::new("queue.job_state", vec!["queued".to_string()]),
        );
        description
            .composites
            .insert("job_ref".to_string(), CompositeDescription::new("queue.job_ref"));
        description
    }

    #[test]
    fn should_remove_ignored_objects_of_every_kind_and_count_them_once() {
        let ignore = IgnoreObjects::new(&["other_tool_*", "queue.*"]).unwrap();

        let source = description();
        let (kept, ignored) = ignore.apply(&source);

        assert_eq!(kept.tables.keys().collect::<Vec<_>>(), vec!["users"]);
        assert!(kept.enums.is_empty());
        assert!(kept.composites.is_empty());
        assert_eq!(
            ignored, 4,
            "other_tool_x (aliased twice), queue.jobs, queue.job_state, queue.job_ref"
        );
    }

    #[test]
    fn should_match_an_unqualified_ddl_object_under_the_live_name_it_compares_against() {
        let mut ddl = SchemaDescription::new();
        ddl.tables.insert("users".to_string(), TableDescription::new("users"));
        ddl.tables.insert("posts".to_string(), TableDescription::new("posts"));
        ddl.tables
            .insert("queue.jobs".to_string(), TableDescription::new("queue.jobs"));
        let mut live = SchemaDescription::new();
        live.tables
            .insert("users".to_string(), TableDescription::new("public.users"));
        live.tables
            .insert("posts".to_string(), TableDescription::new("blog.posts"));
        live.tables
            .insert("public.users".to_string(), TableDescription::new("public.users"));

        let ignore = IgnoreObjects::new(&["public.users", "queue.*"]).unwrap();
        let kept = ignore.apply_ddl(&ddl, &live);

        assert_eq!(kept.tables.keys().collect::<Vec<_>>(), vec!["posts"]);
    }

    #[test]
    fn should_keep_an_unqualified_ddl_object_without_a_live_counterpart_under_its_own_name() {
        let mut ddl = SchemaDescription::new();
        ddl.tables.insert("users".to_string(), TableDescription::new("users"));

        let by_own_name = IgnoreObjects::new(&["users"]).unwrap();
        let by_live_name = IgnoreObjects::new(&["public.users"]).unwrap();

        assert!(by_own_name.apply_ddl(&ddl, &SchemaDescription::new()).tables.is_empty());
        assert_eq!(by_live_name.apply_ddl(&ddl, &SchemaDescription::new()).tables.len(), 1);
    }

    #[test]
    fn should_borrow_the_description_when_nothing_is_ignored() {
        let description = description();

        let (kept, ignored) = IgnoreObjects::new::<&str>(&[]).unwrap().apply(&description);

        assert!(matches!(kept, Cow::Borrowed(_)));
        assert_eq!(ignored, 0);
    }

    #[test]
    fn should_count_nothing_for_a_glob_that_matches_no_object() {
        let source = description();
        let (kept, ignored) = IgnoreObjects::new(&["typo_*"]).unwrap().apply(&source);

        assert_eq!(*kept, description());
        assert_eq!(ignored, 0);
    }
}
