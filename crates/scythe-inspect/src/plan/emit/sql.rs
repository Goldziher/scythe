//! Quoting. Every name a step writes goes through [`ident`] and every string
//! through [`literal`]; only text the server itself deparsed is copied as is.

use crate::objects::Grantee;

pub(super) fn ident(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

pub(super) fn qualified(schema: &str, name: &str) -> String {
    format!("{}.{}", ident(schema), ident(name))
}

/// A string constant that means the same whatever
/// `standard_conforming_strings` is.
pub(super) fn literal(value: &str) -> String {
    let quoted = value.replace('\'', "''");
    if value.contains('\\') {
        format!("E'{}'", quoted.replace('\\', "\\\\"))
    } else {
        format!("'{quoted}'")
    }
}

pub(super) fn role(grantee: &Grantee) -> String {
    match grantee {
        Grantee::Public => "PUBLIC".to_string(),
        Grantee::Role(name) => ident(name),
    }
}

/// `body` as a dollar-quoted constant, under a tag it does not contain.
pub(super) fn dollar_quoted(body: &str) -> String {
    let mut tag = "$scythe$".to_string();
    let mut suffix = 0_u32;
    // A body ending in a prefix of the tag would close it early.
    while format!("{body}{tag}").find(&tag) != Some(body.len()) {
        suffix += 1;
        tag = format!("$scythe{suffix}$");
    }
    format!("{tag}{body}{tag}")
}

// The name of a `reloptions` or `attoptions` entry, which may be `toast.x`.
fn option_name(name: &str) -> String {
    name.split('.').map(ident).collect::<Vec<_>>().join(".")
}

/// `"name" = 'value', ...` of `name=value` entries.
pub(super) fn options(entries: &[String]) -> String {
    entries
        .iter()
        .map(|entry| {
            let (name, value) = entry.split_once('=').unwrap_or((entry, ""));
            format!("{} = {}", option_name(name), literal(value))
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// The `SET (...)` and `RESET (...)` clauses that turn `live` into `desired`.
pub(super) fn option_changes(live: &[String], desired: &[String]) -> Vec<String> {
    let name = |entry: &String| entry.split_once('=').map_or(entry.as_str(), |(n, _)| n).to_string();
    let wanted: Vec<String> = desired.iter().map(&name).collect();
    let set: Vec<String> = desired.iter().filter(|o| !live.contains(o)).cloned().collect();
    let reset: Vec<String> = live
        .iter()
        .map(&name)
        .filter(|n| !wanted.contains(n))
        .map(|n| option_name(&n))
        .collect();
    let mut clauses = Vec::new();
    if !set.is_empty() {
        clauses.push(format!("SET ({})", options(&set)));
    }
    if !reset.is_empty() {
        clauses.push(format!("RESET ({})", reset.join(", ")));
    }
    clauses
}

#[cfg(test)]
mod tests {
    use super::{dollar_quoted, ident, literal, option_changes};

    #[test]
    fn should_quote_names_and_strings_that_try_to_end_early() {
        assert_eq!(ident("a\"; DROP TABLE x; --"), "\"a\"\"; DROP TABLE x; --\"");
        assert_eq!(literal("it's"), "'it''s'");
        assert_eq!(literal("a\\'; DROP TABLE x; --"), "E'a\\\\''; DROP TABLE x; --'");
    }

    #[test]
    fn should_choose_a_dollar_tag_the_body_cannot_close() {
        assert_eq!(dollar_quoted("x"), "$scythe$x$scythe$");
        assert_eq!(dollar_quoted("a $scythe$ b"), "$scythe1$a $scythe$ b$scythe1$");
        assert_eq!(dollar_quoted("a $scythe"), "$scythe1$a $scythe$scythe1$");
    }

    #[test]
    fn should_set_what_differs_and_reset_what_is_gone() {
        let old = [
            "fillfactor=70".to_string(),
            "toast.autovacuum_enabled=false".to_string(),
        ];
        let new = ["fillfactor=80".to_string()];
        assert_eq!(
            option_changes(&old, &new),
            [
                "SET (\"fillfactor\" = '80')",
                "RESET (\"toast\".\"autovacuum_enabled\")"
            ]
        );
    }
}
