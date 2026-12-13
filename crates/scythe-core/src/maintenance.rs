//! Classification of PostgreSQL maintenance statements that `sqlparser` does
//! not parse (`REINDEX`, `CLUSTER`, `DO`, `CREATE PUBLICATION`, and
//! `VACUUM`, whose option list the parser cannot read).
//!
//! These statements change no catalog state: schema loading skips them, and
//! `scythe audit` reports each one as an unanalysed statement instead of as a
//! parse failure. Both callers classify through [`classify_maintenance_statement`]
//! so they agree on what counts as one.

use crate::sql_scan::{LexOptions, Token, TokenKind, code_tokens};

/// Declares [`MaintenanceKind`], its `ALL` list and `keywords` from one list of
/// variants, so a variant cannot be missing from either.
macro_rules! maintenance_kinds {
    ($($(#[$doc:meta])* $variant:ident => $keywords:literal,)+) => {
        /// A recognised PostgreSQL maintenance statement kind.
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        pub enum MaintenanceKind {
            $($(#[$doc])* $variant,)+
        }

        impl MaintenanceKind {
            /// Every kind, in the order [`classify_maintenance_statement`] tries them.
            const ALL: &'static [Self] = &[$(Self::$variant),+];

            /// The statement's leading keywords, upper-cased (e.g. `CREATE PUBLICATION`).
            pub fn keywords(self) -> &'static str {
                match self {
                    $(Self::$variant => $keywords,)+
                }
            }
        }
    };
}

maintenance_kinds! {
    /// `REINDEX ...`
    Reindex => "REINDEX",
    /// `CLUSTER ...`
    Cluster => "CLUSTER",
    /// `DO [LANGUAGE ...] $$ ... $$`
    Do => "DO",
    /// `CREATE PUBLICATION ...`
    CreatePublication => "CREATE PUBLICATION",
    /// `VACUUM ...`; the parenthesised option list form is the one the parser
    /// cannot read.
    Vacuum => "VACUUM",
}

/// Classify a single statement by its leading keywords.
///
/// Leading whitespace and comments are skipped. Matching is
/// case-insensitive and ignores whitespace and comments between the keywords, so
/// `vacuum(analyze) t` classifies. Every `VACUUM` classifies, including a plain
/// `VACUUM t`; callers decide whether the parser already handled it.
///
/// A `DO` classifies only when its code follows: a dollar-quoted or `'` string,
/// or `LANGUAGE <name>` and then such a string. `DO garbage` is not a `DO`
/// statement, so it stays an ordinary parse failure.
pub fn classify_maintenance_statement(sql: &str) -> Option<MaintenanceKind> {
    let tokens = code_tokens(sql, LexOptions::POSTGRESQL);
    let kind = MaintenanceKind::ALL
        .iter()
        .copied()
        .find(|kind| starts_with_keywords(sql, &tokens, kind.keywords()))?;
    match kind {
        MaintenanceKind::Do if !do_code_follows(sql, &tokens[1..]) => None,
        _ => Some(kind),
    }
}

/// Whether `tokens` open with the space-separated `keywords`.
fn starts_with_keywords(sql: &str, tokens: &[Token], keywords: &str) -> bool {
    let words: Vec<&str> = keywords.split(' ').collect();
    tokens.len() >= words.len()
        && tokens
            .iter()
            .zip(&words)
            .all(|(token, word)| token.is_keyword(sql, word))
}

/// Whether the tokens after `DO` are the code of the block: a string, or
/// `LANGUAGE <name>` and then a string.
fn do_code_follows(sql: &str, tokens: &[Token]) -> bool {
    if starts_with_code_string(sql, tokens) {
        return true;
    }
    match tokens {
        [language, name, rest @ ..] => {
            language.is_keyword(sql, "LANGUAGE") && name.is_name() && starts_with_code_string(sql, rest)
        }
        _ => false,
    }
}

/// Whether `tokens` open with a code string: a `'...'` string, an escape string
/// (`E'...'`, the `E` directly before the quote), or a dollar-quoted body.
fn starts_with_code_string(sql: &str, tokens: &[Token]) -> bool {
    match tokens {
        [prefix, quoted, ..] if is_escape_prefix(sql, prefix, quoted) => true,
        [code, ..] => is_code_string(sql, code),
        [] => false,
    }
}

/// Whether `prefix` is the `E` of an escape string whose quoted part is `quoted`.
fn is_escape_prefix(sql: &str, prefix: &Token, quoted: &Token) -> bool {
    prefix.is_keyword(sql, "E") && prefix.span.end == quoted.span.start && is_code_string(sql, quoted)
}

/// Whether `token` is a `'...'` string or a dollar-quoted body.
fn is_code_string(sql: &str, token: &Token) -> bool {
    token.kind == TokenKind::Quoted && matches!(sql.as_bytes()[token.span.start], b'\'' | b'$')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_each_maintenance_statement() {
        let cases = [
            ("REINDEX INDEX CONCURRENTLY i", Some(MaintenanceKind::Reindex)),
            ("CLUSTER t USING i", Some(MaintenanceKind::Cluster)),
            ("DO $$ BEGIN PERFORM 1; END $$", Some(MaintenanceKind::Do)),
            ("do $fn$ begin perform 1; end $fn$", Some(MaintenanceKind::Do)),
            ("DO 'BEGIN PERFORM 1; END'", Some(MaintenanceKind::Do)),
            ("DO E'BEGIN PERFORM 1; END'", Some(MaintenanceKind::Do)),
            ("do e'begin perform 1; end'", Some(MaintenanceKind::Do)),
            ("DO LANGUAGE plpgsql E'BEGIN END'", Some(MaintenanceKind::Do)),
            ("DO E'BEGIN END' LANGUAGE plpgsql", Some(MaintenanceKind::Do)),
            ("DO LANGUAGE plpgsql $$ BEGIN END $$", Some(MaintenanceKind::Do)),
            ("DO LANGUAGE 'plpgsql' $$ BEGIN END $$", Some(MaintenanceKind::Do)),
            ("DO $$ BEGIN END $$ LANGUAGE plpgsql", Some(MaintenanceKind::Do)),
            ("DO /* c */ $$ BEGIN END $$", Some(MaintenanceKind::Do)),
            (
                "CREATE PUBLICATION p FOR ALL TABLES",
                Some(MaintenanceKind::CreatePublication),
            ),
            ("create   publication p", Some(MaintenanceKind::CreatePublication)),
            (
                "CREATE /* c */ -- n\n PUBLICATION p",
                Some(MaintenanceKind::CreatePublication),
            ),
            ("VACUUM (ANALYZE) t", Some(MaintenanceKind::Vacuum)),
            ("vacuum(analyze) t", Some(MaintenanceKind::Vacuum)),
            ("VACUUM t", Some(MaintenanceKind::Vacuum)),
            ("-- c\nDO $$ $$", Some(MaintenanceKind::Do)),
            ("/* c */ REINDEX i", Some(MaintenanceKind::Reindex)),
            (
                "/* a /* nested */ b */\n  -- x\nCLUSTER t",
                Some(MaintenanceKind::Cluster),
            ),
        ];
        for (sql, expected) in cases {
            assert_eq!(classify_maintenance_statement(sql), expected, "{sql}");
        }
    }

    #[test]
    fn does_not_classify_other_statements() {
        let cases = [
            "CREATE TABLE t (id INT)",
            "CREATE PUBLISHER p",
            "CREATE ; PUBLICATION p",
            "CREATE 'x' PUBLICATION p",
            "DOMAIN x",
            "DOUBLE PRECISION",
            "CLUSTERED t",
            "REINDEXED t",
            "SELECT 1",
            "-- DO\nSELECT 1",
            "/* unterminated REINDEX i",
            "",
        ];
        for sql in cases {
            assert_eq!(classify_maintenance_statement(sql), None, "{sql}");
        }
    }

    #[test]
    fn does_not_classify_a_do_without_a_code_string() {
        let cases = [
            "DO",
            "DO garbage",
            "DO garbage $$ x $$",
            "DO;",
            "DO LANGUAGE plpgsql",
            "DO LANGUAGE $$ x $$",
            "DO LANGUAGE plpgsql garbage",
            "DO \"x\"",
            "DO \"x\" $$ BEGIN END $$ LANGUAGE plpgsql",
            "do$$ begin perform 1; end $$",
            "DO 1",
            "DO E",
            "DO E $$ x $$ garbage",
            "DO E \"x\"",
            "DO LANGUAGE plpgsql E",
        ];
        for sql in cases {
            assert_eq!(classify_maintenance_statement(sql), None, "{sql}");
        }
    }

    #[test]
    fn keywords_name_each_kind() {
        let expected = [
            (MaintenanceKind::Reindex, "REINDEX"),
            (MaintenanceKind::Cluster, "CLUSTER"),
            (MaintenanceKind::Do, "DO"),
            (MaintenanceKind::CreatePublication, "CREATE PUBLICATION"),
            (MaintenanceKind::Vacuum, "VACUUM"),
        ];
        let actual: Vec<_> = MaintenanceKind::ALL
            .iter()
            .map(|kind| (*kind, kind.keywords()))
            .collect();
        assert_eq!(actual, expected);
    }
}
