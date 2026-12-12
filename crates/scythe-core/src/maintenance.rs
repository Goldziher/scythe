//! Classification of PostgreSQL maintenance statements that `sqlparser` does
//! not parse (`REINDEX`, `CLUSTER`, `DO`, `CREATE PUBLICATION`, and
//! `VACUUM`, whose option list the parser cannot read).
//!
//! These statements change no catalog state: schema loading skips them, and
//! `scythe audit` reports each one as an unanalysed statement instead of as a
//! parse failure. Both callers classify through [`classify_maintenance_statement`]
//! so they agree on what counts as one.

use crate::sql_scan::{LexOptions, Token, TokenKind, code_tokens};

/// A recognised PostgreSQL maintenance statement kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MaintenanceKind {
    /// `REINDEX ...`
    Reindex,
    /// `CLUSTER ...`
    Cluster,
    /// `DO [LANGUAGE ...] $$ ... $$`
    Do,
    /// `CREATE PUBLICATION ...`
    CreatePublication,
    /// `VACUUM ...`; the parenthesised option list form is the one the parser
    /// cannot read.
    Vacuum,
}

impl MaintenanceKind {
    /// Every kind, in the order [`classify_maintenance_statement`] tries them.
    const ALL: [Self; 5] = [
        Self::Reindex,
        Self::Cluster,
        Self::Do,
        Self::CreatePublication,
        Self::Vacuum,
    ];

    /// The statement's leading keywords, upper-cased (e.g. `CREATE PUBLICATION`).
    pub fn keywords(self) -> &'static str {
        match self {
            Self::Reindex => "REINDEX",
            Self::Cluster => "CLUSTER",
            Self::Do => "DO",
            Self::CreatePublication => "CREATE PUBLICATION",
            Self::Vacuum => "VACUUM",
        }
    }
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
        .into_iter()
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
    match tokens {
        [code, ..] if is_code_string(sql, code) => true,
        [language, name, code, ..] => {
            language.is_keyword(sql, "LANGUAGE") && name.is_name() && is_code_string(sql, code)
        }
        _ => false,
    }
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
        assert_eq!(MaintenanceKind::ALL.map(|kind| (kind, kind.keywords())), expected);
    }

    /// The position of each kind in the declaration order. The `match` has no
    /// wildcard, so adding a variant fails to compile here until it is given an
    /// index, and [`KIND_COUNT`] (the number of arms) must grow with it; the
    /// test below then fails until [`MaintenanceKind::ALL`] lists the new kind.
    fn declaration_index(kind: MaintenanceKind) -> usize {
        match kind {
            MaintenanceKind::Reindex => 0,
            MaintenanceKind::Cluster => 1,
            MaintenanceKind::Do => 2,
            MaintenanceKind::CreatePublication => 3,
            MaintenanceKind::Vacuum => 4,
        }
    }

    /// The number of arms of [`declaration_index`].
    const KIND_COUNT: usize = 5;

    #[test]
    fn all_lists_every_kind_once_in_declaration_order() {
        let indices: Vec<usize> = MaintenanceKind::ALL.into_iter().map(declaration_index).collect();
        assert_eq!(indices, (0..KIND_COUNT).collect::<Vec<_>>());
    }
}
