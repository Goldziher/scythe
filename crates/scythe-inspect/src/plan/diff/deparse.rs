//! The server's deparser is not a fixed point: an expression created from its
//! own output can be printed differently. Both spellings have to compare equal,
//! or a plan would never be done.

use std::borrow::Cow;

const OPEN: &str = "(ARRAY[";
const CLOSE: &str = "])::text[]";
const VARYING: &str = "::character varying";

/// `expression` with every array of `character varying` constants cast as a
/// whole to `text[]`, which `IN` on a `varchar` column is first printed as,
/// written as the array of cast constants it is printed as when created from
/// that text.
pub(super) fn canonical(expression: &str) -> Cow<'_, str> {
    let mut out = String::new();
    let mut rest = expression;
    while let Some(at) = rest.find(OPEN) {
        let (head, tail) = rest.split_at(at);
        out.push_str(head);
        if let Some((items, after)) = varying_array(&tail[OPEN.len()..]) {
            let cast: Vec<String> = items.iter().map(|item| format!("({item})::text")).collect();
            out.push_str(&format!("ARRAY[{}]", cast.join(", ")));
            rest = after;
        } else {
            out.push_str(OPEN);
            rest = &tail[OPEN.len()..];
        }
    }
    if out.is_empty() {
        return Cow::Borrowed(expression);
    }
    out.push_str(rest);
    Cow::Owned(out)
}

pub(in crate::plan) fn same(live: &str, desired: &str) -> bool {
    canonical(live) == canonical(desired)
}

pub(super) fn same_optional(live: Option<&String>, desired: Option<&String>) -> bool {
    live.map(|text| canonical(text)) == desired.map(|text| canonical(text))
}

// The items of the array that starts `text` and what follows its cast, when
// each item is a string constant of type `character varying`.
fn varying_array(mut text: &str) -> Option<(Vec<&str>, &str)> {
    let mut items = Vec::new();
    loop {
        let end = constant(text)? + VARYING.len();
        if !text.get(..end)?.ends_with(VARYING) {
            return None;
        }
        items.push(&text[..end]);
        text = &text[end..];
        match text.strip_prefix(", ") {
            Some(next) => text = next,
            None => return text.strip_prefix(CLOSE).map(|after| (items, after)),
        }
    }
}

// The length of the string constant that starts `text`.
fn constant(text: &str) -> Option<usize> {
    let escaped = text.starts_with("E'");
    let start = if escaped { 2 } else { 1 };
    if !escaped && !text.starts_with('\'') {
        return None;
    }
    let bytes = text.as_bytes();
    let mut at = start;
    while at < bytes.len() {
        match bytes[at] {
            b'\\' if escaped => at += 2,
            b'\'' if bytes.get(at + 1) == Some(&b'\'') => at += 2,
            b'\'' => return Some(at + 1),
            _ => at += 1,
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::{canonical, same};

    #[test]
    fn should_match_both_spellings_of_in_on_a_varchar_column() {
        let written =
            "CHECK (((kind)::text = ANY ((ARRAY['a'::character varying, 'it''s]'::character varying])::text[])))";
        let reread =
            "CHECK (((kind)::text = ANY (ARRAY[('a'::character varying)::text, ('it''s]'::character varying)::text])))";

        assert_eq!(canonical(written), reread);
        assert!(same(written, reread));
        assert!(!same(written, &reread.replace("'a'", "'b'")));
    }

    #[test]
    fn should_leave_other_arrays_alone() {
        for text in [
            "x = ANY (ARRAY[1, 2])",
            "(ARRAY[a, b])::text[]",
            "(ARRAY['a'::text])::text[]",
            "(ARRAY['unterminated",
        ] {
            assert_eq!(canonical(text), text);
        }
    }
}
