//! Classification of PostgreSQL maintenance statements that `sqlparser` does
//! not parse (`REINDEX`, `CLUSTER`, `DO`, `CREATE PUBLICATION`,
//! `DROP INDEX CONCURRENTLY`, `CREATE TABLESPACE`, `DROP TABLESPACE`,
//! `ALTER TABLE ... SET TABLESPACE`, `ALTER DATABASE ... SET TABLESPACE`, and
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
    /// `DROP INDEX CONCURRENTLY ...`; a plain `DROP INDEX` parses and is not
    /// classified.
    DropIndexConcurrently => "DROP INDEX CONCURRENTLY",
    /// `VACUUM ...`; the parenthesised option list form is the one the parser
    /// cannot read.
    Vacuum => "VACUUM",
    /// `CREATE TABLESPACE ...`
    CreateTablespace => "CREATE TABLESPACE",
    /// `DROP TABLESPACE ...`
    DropTablespace => "DROP TABLESPACE",
    /// `ALTER TABLE ... SET TABLESPACE ...` and `ALTER TABLE ALL IN TABLESPACE
    /// ... SET TABLESPACE ...`; any other `ALTER TABLE` is not classified.
    AlterTableSetTablespace => "ALTER TABLE",
    /// `ALTER DATABASE ... SET TABLESPACE ...`; any other `ALTER DATABASE` is
    /// not classified.
    AlterDatabaseSetTablespace => "ALTER DATABASE",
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
/// statement, so it stays an ordinary parse failure. An `ALTER TABLE` or `ALTER
/// DATABASE` classifies only when it has a `SET TABLESPACE` action.
pub fn classify_maintenance_statement(sql: &str) -> Option<MaintenanceKind> {
    let tokens = code_tokens(sql, LexOptions::POSTGRESQL);
    let kind = MaintenanceKind::ALL
        .iter()
        .copied()
        .find(|kind| starts_with_keywords(sql, &tokens, kind.keywords()))?;
    match kind {
        MaintenanceKind::Do if !do_code_follows(sql, &tokens[1..]) => None,
        MaintenanceKind::AlterTableSetTablespace | MaintenanceKind::AlterDatabaseSetTablespace
            if !has_set_tablespace(sql, &tokens) =>
        {
            None
        }
        _ => Some(kind),
    }
}

fn starts_with_keywords(sql: &str, tokens: &[Token], keywords: &str) -> bool {
    let words: Vec<&str> = keywords.split(' ').collect();
    tokens.len() >= words.len()
        && tokens
            .iter()
            .zip(&words)
            .all(|(token, word)| token.is_keyword(sql, word))
}

/// Whether `tokens` hold the words `SET TABLESPACE` one after the other.
fn has_set_tablespace(sql: &str, tokens: &[Token]) -> bool {
    tokens
        .windows(2)
        .any(|pair| pair[0].is_keyword(sql, "SET") && pair[1].is_keyword(sql, "TABLESPACE"))
}

// The tokens after `DO` are the block's code: a string, or `LANGUAGE <name>`
// and then a string.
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

fn starts_with_code_string(sql: &str, tokens: &[Token]) -> bool {
    match tokens {
        [prefix, quoted, ..] if is_escape_prefix(sql, prefix, quoted) => true,
        [code, ..] => is_code_string(sql, code),
        [] => false,
    }
}

// The `E` of an escape string must sit directly before the quote: `E 'x'` is
// an identifier followed by a string.
fn is_escape_prefix(sql: &str, prefix: &Token, quoted: &Token) -> bool {
    prefix.is_keyword(sql, "E") && prefix.span.end == quoted.span.start && is_code_string(sql, quoted)
}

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
            (
                "DROP INDEX CONCURRENTLY IF EXISTS i",
                Some(MaintenanceKind::DropIndexConcurrently),
            ),
            (
                "drop /* c */ index\n concurrently i",
                Some(MaintenanceKind::DropIndexConcurrently),
            ),
            ("VACUUM (ANALYZE) t", Some(MaintenanceKind::Vacuum)),
            ("vacuum(analyze) t", Some(MaintenanceKind::Vacuum)),
            ("VACUUM t", Some(MaintenanceKind::Vacuum)),
            (
                "CREATE TABLESPACE fast LOCATION '/ssd'",
                Some(MaintenanceKind::CreateTablespace),
            ),
            ("drop tablespace if exists fast", Some(MaintenanceKind::DropTablespace)),
            (
                "ALTER TABLE orders SET TABLESPACE fast",
                Some(MaintenanceKind::AlterTableSetTablespace),
            ),
            (
                "alter table all in tablespace slow set /* c */ tablespace fast",
                Some(MaintenanceKind::AlterTableSetTablespace),
            ),
            (
                "ALTER DATABASE reports SET TABLESPACE fast",
                Some(MaintenanceKind::AlterDatabaseSetTablespace),
            ),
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
            "DROP INDEX i",
            "DROP INDEX IF EXISTS i",
            "DROP INDEX CONCURRENTLYX i",
            "DROP TABLE CONCURRENTLY t",
            "ALTER TABLE orders ADD COLUMN note text",
            "ALTER TABLE orders ADD PRIMARY KEY (id) USING INDEX TABLESPACE fast",
            "ALTER DATABASE reports SET search_path = public",
            "CREATE TABLESPACES fast",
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
            (MaintenanceKind::DropIndexConcurrently, "DROP INDEX CONCURRENTLY"),
            (MaintenanceKind::Vacuum, "VACUUM"),
            (MaintenanceKind::CreateTablespace, "CREATE TABLESPACE"),
            (MaintenanceKind::DropTablespace, "DROP TABLESPACE"),
            (MaintenanceKind::AlterTableSetTablespace, "ALTER TABLE"),
            (MaintenanceKind::AlterDatabaseSetTablespace, "ALTER DATABASE"),
        ];
        let actual: Vec<_> = MaintenanceKind::ALL
            .iter()
            .map(|kind| (*kind, kind.keywords()))
            .collect();
        assert_eq!(actual, expected);
    }
}
