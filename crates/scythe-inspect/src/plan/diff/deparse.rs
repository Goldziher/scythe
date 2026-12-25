//! The server's deparser is not a fixed point: an expression created from its
//! own output can be printed differently. Both spellings have to compare equal,
//! or a plan would never be done.
//!
//! Two differences are known. An array of `character varying` constants is cast
//! as a whole or item by item. A conjunction inside a conjunction, such as the
//! one `BETWEEN` stands for, is printed nested and flattened when the text is
//! parsed again; the same holds for disjunctions.

use std::borrow::Cow;

const OPEN: &str = "(ARRAY[";
const CLOSE: &str = "])::text[]";
const VARYING: &str = "::character varying";

/// `expression` in the one spelling both readings of it share.
pub(super) fn canonical(expression: &str) -> Cow<'_, str> {
    match cast_arrays(expression) {
        Cow::Borrowed(text) => flatten(text),
        Cow::Owned(text) => Cow::Owned(flatten(&text).into_owned()),
    }
}

// The word that joins the operands of a group, and nothing else does.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Junction {
    And,
    Or,
}

impl Junction {
    fn word(self) -> &'static str {
        match self {
            Self::And => " AND ",
            Self::Or => " OR ",
        }
    }
}

// Where each byte of `text` that is outside quotes is, with the depth of
// parentheses it is at; a parenthesis is at the depth outside it.
fn unquoted(text: &str) -> impl Iterator<Item = (usize, u8, usize)> + '_ {
    let bytes = text.as_bytes();
    let (mut at, mut depth) = (0, 0_usize);
    std::iter::from_fn(move || {
        while at < bytes.len() {
            let byte = bytes[at];
            if byte == b'\'' || byte == b'"' {
                let escaped = byte == b'\'' && at > 0 && bytes[at - 1] == b'E';
                at += 1;
                while at < bytes.len() && bytes[at] != byte {
                    at += if escaped && bytes[at] == b'\\' { 2 } else { 1 };
                }
                // A doubled quote opens the next quoted run.
                at += 1;
                continue;
            }
            if byte == b')' {
                depth = depth.saturating_sub(1);
            }
            let found = (at, byte, depth);
            if byte == b'(' {
                depth += 1;
            }
            at += 1;
            return Some(found);
        }
        None
    })
}

// The operands of `group`, the inside of a pair of parentheses, when one kind of
// junction joins them and no comma separates them.
fn operands(group: &str) -> Option<(Junction, Vec<&str>)> {
    let (mut found, mut parts, mut start) = (None, Vec::new(), 0);
    for (at, byte, depth) in unquoted(group) {
        if depth != 0 || (byte != b' ' && byte != b',') {
            continue;
        }
        if byte == b',' {
            return None;
        }
        let rest = &group.as_bytes()[at..];
        let Some(junction) = [Junction::And, Junction::Or]
            .into_iter()
            .find(|junction| rest.starts_with(junction.word().as_bytes()))
        else {
            continue;
        };
        if found.is_some_and(|other| other != junction) {
            return None;
        }
        found = Some(junction);
        parts.push(&group[start..at]);
        start = at + junction.word().len();
    }
    parts.push(&group[start..]);
    found.map(|junction| (junction, parts))
}

// The inside of `text` when it is one pair of parentheses and what they hold.
fn parenthesised(text: &str) -> Option<&str> {
    let inside = text.strip_prefix('(')?.strip_suffix(')')?;
    let closes_at_the_end = unquoted(text).all(|(at, byte, depth)| byte != b')' || depth != 0 || at == text.len() - 1);
    closes_at_the_end.then_some(inside)
}

// `expression` with every junction that is an operand of the same junction
// spliced into it. Both are associative, so the meaning stays.
fn flatten(expression: &str) -> Cow<'_, str> {
    let mut out = String::new();
    let (mut copied, mut open) = (0, 0);
    for (at, byte, depth) in unquoted(expression) {
        if depth != 0 {
            continue;
        }
        if byte == b'(' {
            open = at + 1;
        } else if byte == b')' && open > 0 {
            let group = &expression[open..at];
            let inner = flatten(group);
            let spliced = splice(&inner);
            if spliced.is_some() || matches!(inner, Cow::Owned(_)) {
                out.push_str(&expression[copied..open]);
                out.push_str(spliced.as_deref().unwrap_or(&inner));
                copied = at;
            }
        }
    }
    if copied == 0 {
        return Cow::Borrowed(expression);
    }
    out.push_str(&expression[copied..]);
    Cow::Owned(out)
}

fn splice(group: &str) -> Option<String> {
    let (junction, parts) = operands(group)?;
    let mut changed = false;
    let spliced: Vec<&str> = parts
        .into_iter()
        .map(|part| match parenthesised(part) {
            Some(inside) if operands(inside).is_some_and(|(other, _)| other == junction) => {
                changed = true;
                inside
            }
            _ => part,
        })
        .collect();
    changed.then(|| spliced.join(junction.word()))
}

// `expression` with every array of `character varying` constants cast as a whole
// to `text[]`, which `IN` on a `varchar` column is first printed as, written as
// the array of cast constants it is printed as when created from that text.
fn cast_arrays(expression: &str) -> Cow<'_, str> {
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
    fn should_match_nested_and_flattened_conjunctions() {
        // What `CHECK (a BETWEEN 1 AND 9 AND b)` is first printed as, and what
        // that text is printed as once it has been parsed.
        let nested = "CHECK ((((a >= 1) AND (a <= 9)) AND (b <> 'x) AND ('::text)))";
        let flat = "CHECK (((a >= 1) AND (a <= 9) AND (b <> 'x) AND ('::text)))";

        assert_eq!(canonical(nested), flat);
        assert_eq!(canonical(flat), flat);
        assert!(same(
            "(((a) OR (b)) OR ((c) AND ((d) AND (e))))",
            "((a) OR (b) OR ((c) AND (d) AND (e)))"
        ));
    }

    #[test]
    fn should_keep_the_grouping_that_changes_the_meaning() {
        for text in [
            "(((a) OR (b)) AND (c))",
            "(((a) AND (b)) OR (c))",
            "(NOT ((a) AND (b)) AND (c))",
            "f(((a) AND (b)), (c))",
            "((\"x) AND (y\" = 1) AND (c))",
            "((a = E'\\') AND (b'::text) AND (c))",
        ] {
            assert_eq!(canonical(text), text);
        }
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
