//! Classification of PostgreSQL maintenance statements that `sqlparser` does
//! not parse (`REINDEX`, `CLUSTER`, `DO`, `CREATE PUBLICATION`, and
//! `VACUUM`, whose option list the parser cannot read).
//!
//! These statements change no catalog state: schema loading skips them, and
//! `scythe audit` reports them to rules as unparsed statements instead of as
//! parse failures. Both callers classify through [`classify_maintenance_statement`]
//! so they agree on what counts as one.

use crate::sql_scan::{LexOptions, TokenKind, code_tokens};

/// A recognised PostgreSQL maintenance statement kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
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
    /// The statement's leading keywords, upper-cased (e.g. `CREATE PUBLICATION`).
    pub fn keywords(self) -> &'static str {
        LEADING_KEYWORDS
            .iter()
            .find(|(_, kind)| *kind == self)
            .map_or("", |(keywords, _)| keywords)
    }
}

/// Leading keywords (space separated) that identify each kind.
const LEADING_KEYWORDS: &[(&str, MaintenanceKind)] = &[
    ("REINDEX", MaintenanceKind::Reindex),
    ("CLUSTER", MaintenanceKind::Cluster),
    ("DO", MaintenanceKind::Do),
    ("CREATE PUBLICATION", MaintenanceKind::CreatePublication),
    ("VACUUM", MaintenanceKind::Vacuum),
];

/// Classify a single statement by its leading keywords.
///
/// Leading whitespace and comments are skipped. Matching is
/// case-insensitive and ignores whitespace and comments between the keywords, so
/// `vacuum(analyze) t` and `DO$$ ... $$` both classify. Every `VACUUM`
/// classifies, including a plain `VACUUM t`; callers decide whether the parser
/// already handled it.
pub fn classify_maintenance_statement(sql: &str) -> Option<MaintenanceKind> {
    let words: Vec<&str> = code_tokens(sql, LexOptions::POSTGRESQL)
        .into_iter()
        .take(2)
        .take_while(|token| token.kind == TokenKind::Word)
        .map(|token| &sql[token.span])
        .collect();
    LEADING_KEYWORDS.iter().find_map(|(keywords, kind)| {
        let expected: Vec<&str> = keywords.split(' ').collect();
        let matches = words.len() >= expected.len()
            && expected
                .iter()
                .zip(&words)
                .all(|(expected, word)| word.eq_ignore_ascii_case(expected));
        matches.then_some(*kind)
    })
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
            ("do$$ begin perform 1; end $$", Some(MaintenanceKind::Do)),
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
    fn keywords_name_each_kind() {
        assert_eq!(MaintenanceKind::CreatePublication.keywords(), "CREATE PUBLICATION");
        assert_eq!(MaintenanceKind::Vacuum.keywords(), "VACUUM");
    }
}
