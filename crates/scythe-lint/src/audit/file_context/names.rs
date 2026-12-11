//! Case-folded object names, and their resolution through the search path.

use sqlparser::ast::{DataType, Ident, ObjectName};

/// The schema an unqualified name resolves to when `search_path` is unset.
const DEFAULT_SCHEMA: &str = "public";

/// A table, type or constraint name as written: unquoted identifiers fold to
/// lower case, quoted ones keep their spelling.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ObjectKey {
    schema: Option<String>,
    name: String,
}

impl ObjectKey {
    /// The key of a possibly qualified name; the last two parts are kept
    /// (`schema.name`), a leading database part is ignored. `None` for a name
    /// with a non-identifier part.
    pub fn from_object_name(name: &ObjectName) -> Option<Self> {
        let mut parts: Vec<String> = name
            .0
            .iter()
            .map(|part| part.as_ident().map(fold))
            .collect::<Option<_>>()?;
        let name = parts.pop()?;
        Some(Self {
            schema: parts.pop(),
            name,
        })
    }

    /// The key of an unqualified identifier.
    pub fn from_ident(ident: &Ident) -> Self {
        Self {
            schema: None,
            name: fold(ident),
        }
    }

    /// The key of a possibly qualified name written as text (`mood`,
    /// `public."Mood"`), as a catalog stores a column's type. `None` for text
    /// that is not a plain name, such as an array type (`mood[]`) or a
    /// parameterised one (`varchar(10)`).
    pub fn from_text(text: &str) -> Option<Self> {
        let text = text.trim();
        let plain = text
            .chars()
            .all(|c| c.is_alphanumeric() || matches!(c, '_' | '$' | '.' | '"'));
        if text.is_empty() || !plain {
            return None;
        }
        let mut parts: Vec<String> = text.split('.').map(|part| fold_text(part.trim())).collect();
        let name = parts.pop()?;
        Some(Self {
            schema: parts.pop(),
            name,
        })
    }

    /// The name of a user-defined type: the key of a [`DataType::Custom`], and
    /// nothing for a built-in type or an array (`mood[]` is not `mood`).
    pub fn from_data_type(data_type: &DataType) -> Option<Self> {
        match data_type {
            DataType::Custom(name, _) => Self::from_object_name(name),
            _ => None,
        }
    }

    /// The unqualified, case-folded name.
    pub fn name(&self) -> &str {
        &self.name
    }
}

fn fold(ident: &Ident) -> String {
    if ident.quote_style.is_some() {
        ident.value.clone()
    } else {
        ident.value.to_ascii_lowercase()
    }
}

fn fold_text(part: &str) -> String {
    match part.strip_prefix('"').and_then(|rest| rest.strip_suffix('"')) {
        Some(quoted) => quoted.to_string(),
        None => part.to_ascii_lowercase(),
    }
}

/// An object name resolved to the schema it lives in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QualifiedName {
    schema: String,
    name: String,
}

impl QualifiedName {
    /// The unqualified, case-folded name.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// The same schema under another name (`ALTER TABLE ... RENAME TO`).
    pub(super) fn renamed(&self, name: &str) -> Self {
        Self {
            schema: self.schema.clone(),
            name: name.to_string(),
        }
    }
}

/// The schemas an unqualified name is looked up in, in order, as `SET
/// search_path` left them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchPath {
    schemas: Vec<String>,
}

impl Default for SearchPath {
    fn default() -> Self {
        Self {
            schemas: vec![DEFAULT_SCHEMA.to_string()],
        }
    }
}

impl SearchPath {
    /// The path a `search_path` setting value (`archive, public`) spells; the
    /// default path when the setting is unset or names no schema. `$user` is
    /// skipped: no per-user schema is assumed to exist.
    pub fn from_setting(value: Option<&str>) -> Self {
        let schemas: Vec<String> = value
            .unwrap_or_default()
            .split(',')
            .map(|schema| fold_text(schema.trim()))
            .filter(|schema| !schema.is_empty() && schema != "$user")
            .collect();
        if schemas.is_empty() {
            Self::default()
        } else {
            Self { schemas }
        }
    }

    /// The name `key` denotes when it creates an object: a qualified name
    /// keeps its schema, an unqualified one goes to the first schema of the
    /// path.
    pub fn resolve(&self, key: &ObjectKey) -> QualifiedName {
        let schema = key
            .schema
            .clone()
            .or_else(|| self.schemas.first().cloned())
            .unwrap_or_else(|| DEFAULT_SCHEMA.to_string());
        QualifiedName {
            schema,
            name: key.name.clone(),
        }
    }

    /// The names a catalog may hold the object `written` refers to under:
    /// `schema.name` for each schema it can be in, then the bare name.
    pub fn catalog_names(&self, written: &ObjectKey) -> Vec<String> {
        match &written.schema {
            Some(schema) => vec![format!("{schema}.{}", written.name)],
            None => self
                .schemas
                .iter()
                .map(|schema| format!("{schema}.{}", written.name))
                .chain(std::iter::once(written.name.clone()))
                .collect(),
        }
    }

    /// Whether the object `created` can be the one `written` refers to: the
    /// names are equal, and a qualified `written` names the same schema while
    /// an unqualified one names a schema of the path.
    pub fn refers_to(&self, written: &ObjectKey, created: &QualifiedName) -> bool {
        written.name == created.name
            && match &written.schema {
                Some(schema) => *schema == created.schema,
                None => self.schemas.contains(&created.schema),
            }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlparser::dialect::PostgreSqlDialect;
    use sqlparser::parser::Parser;

    fn key(name: &str) -> ObjectKey {
        let mut parser = Parser::new(&PostgreSqlDialect {}).try_with_sql(name).unwrap();
        ObjectKey::from_object_name(&parser.parse_object_name(false).unwrap()).unwrap()
    }

    #[test]
    fn unquoted_names_fold_and_quoted_names_keep_case() {
        assert_eq!(key("Orders").name(), "orders");
        assert_eq!(key("\"Orders\"").name(), "Orders");
    }

    #[test]
    fn leading_database_part_is_ignored() {
        assert_eq!(key("db.public.orders"), key("public.orders"));
    }

    #[test]
    fn text_keys_follow_the_same_folding_as_parsed_names() {
        let cases = [
            ("Mood", key("mood")),
            ("\"Mood\"", key("\"Mood\"")),
            ("public.mood", key("public.mood")),
            ("public.\"Mood\"", key("public.\"Mood\"")),
            ("  mood ", key("mood")),
        ];
        for (text, expected) in cases {
            assert_eq!(ObjectKey::from_text(text), Some(expected), "{text}");
        }
    }

    #[test]
    fn text_keys_reject_array_and_parameterised_types() {
        for text in ["mood[]", "varchar(10)", "mood array", "", "text[3]"] {
            assert_eq!(ObjectKey::from_text(text), None, "{text}");
        }
    }

    #[test]
    fn unqualified_name_resolves_to_the_first_schema_of_the_path() {
        let archive_first = SearchPath::from_setting(Some("archive, public"));
        let default_path = SearchPath::default();
        assert_eq!(
            archive_first.resolve(&key("orders")),
            default_path.resolve(&key("archive.orders"))
        );
        assert_eq!(
            default_path.resolve(&key("orders")),
            default_path.resolve(&key("public.orders"))
        );
    }

    #[test]
    fn search_path_setting_skips_user_and_unquotes_schemas() {
        let path = SearchPath::from_setting(Some("$user, \"Tenant\", public"));
        assert_eq!(path.schemas, ["Tenant", "public"]);
        assert_eq!(SearchPath::from_setting(Some("$user")), SearchPath::default());
        assert_eq!(SearchPath::from_setting(None), SearchPath::default());
    }

    #[test]
    fn catalog_names_follow_the_search_path() {
        let path = SearchPath::from_setting(Some("archive, public"));
        assert_eq!(
            path.catalog_names(&key("posts")),
            ["archive.posts", "public.posts", "posts"]
        );
        assert_eq!(path.catalog_names(&key("Tenant.Posts")), ["tenant.posts"]);
    }

    #[test]
    fn data_type_keys_cover_custom_types_only() {
        let dialect = PostgreSqlDialect {};
        let parse = |sql: &str| {
            Parser::new(&dialect)
                .try_with_sql(sql)
                .unwrap()
                .parse_data_type()
                .unwrap()
        };
        assert_eq!(
            ObjectKey::from_data_type(&parse("public.Mood")),
            Some(key("public.mood"))
        );
        assert_eq!(ObjectKey::from_data_type(&parse("\"Mood\"")), Some(key("\"Mood\"")));
        assert_eq!(ObjectKey::from_data_type(&parse("mood[]")), None);
        assert_eq!(ObjectKey::from_data_type(&parse("text")), None);
    }

    #[test]
    fn qualified_and_unqualified_names_match_only_through_the_resolved_schema() {
        let default_path = SearchPath::default();
        let archive_path = SearchPath::from_setting(Some("archive, public"));
        let created = default_path.resolve(&key("archive.posts"));
        assert!(!default_path.refers_to(&key("posts"), &created));
        assert!(default_path.refers_to(&key("archive.posts"), &created));
        assert!(archive_path.refers_to(&key("posts"), &created));
        assert!(!default_path.refers_to(&key("public.posts"), &created));
        assert!(!archive_path.refers_to(&key("users"), &created));
    }
}
