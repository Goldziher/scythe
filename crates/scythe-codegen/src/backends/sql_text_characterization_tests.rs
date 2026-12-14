//! Characterization tests for the pure SQL-text rewriters in [`super`]:
//! [`clean_sql_dialect`], [`clean_sql_oneline_dialect`] and
//! [`rewrite_placeholders`].
//!
//! Every assertion compares the full output string; nothing here uses
//! `contains`, because a `contains` check passes on garbage. A test that does
//! not name a dialect runs under PostgreSQL.

use scythe_core::SqlDialect;

use super::{clean_sql_dialect, clean_sql_oneline_dialect, rewrite_placeholders};

/// [`clean_sql_dialect`] under PostgreSQL, the dialect every test that does not
/// name another one runs in.
fn clean(sql: &str) -> String {
    clean_sql_dialect(sql, SqlDialect::PostgreSQL)
}

/// [`clean_sql_oneline_dialect`] under PostgreSQL.
fn clean_oneline(sql: &str) -> String {
    clean_sql_oneline_dialect(sql, SqlDialect::PostgreSQL)
}

/// [`rewrite_placeholders`] under `dialect`, with the [`mark`] formatter.
fn rewrite(dialect: SqlDialect, sql: &str) -> String {
    rewrite_placeholders(sql, dialect, mark)
}

/// Placeholder formatter used by every `rewrite` test. The
/// `[P{n}]` shape is deliberately unlike any real dialect's placeholder
/// syntax so an expected string shows at a glance which characters the
/// function replaced and which it copied through.
fn mark(n: u32) -> String {
    format!("[P{n}]")
}

// ---------------------------------------------------------------------------
// clean_sql_dialect / clean_sql_oneline_dialect: degenerate input
// ---------------------------------------------------------------------------

#[test]
fn clean_sql_of_empty_input_is_empty() {
    assert_eq!(clean(""), "");
    assert_eq!(clean_oneline(""), "");
}

#[test]
fn clean_sql_of_whitespace_only_input_is_empty() {
    assert_eq!(clean("   \n\t \n  "), "");
    assert_eq!(clean_oneline("   \n\t \n  "), "");
}

#[test]
fn clean_sql_of_line_comment_only_input_is_empty() {
    assert_eq!(clean("-- just a comment"), "");
    assert_eq!(clean_oneline("-- just a comment"), "");
}

#[test]
fn clean_sql_of_block_comment_only_input_is_empty() {
    assert_eq!(clean("/* just a comment */"), "");
    assert_eq!(clean_oneline("/* just a comment */"), "");
}

#[test]
fn clean_sql_of_lone_dollar_sign_is_preserved() {
    assert_eq!(clean("SELECT $ FROM t"), "SELECT $ FROM t");
}

#[test]
fn clean_sql_of_unterminated_string_literal_keeps_the_literal_text() {
    assert_eq!(clean("SELECT 'abc FROM t"), "SELECT 'abc FROM t");
}

#[test]
fn clean_sql_of_unterminated_dollar_quote_keeps_the_body_text() {
    assert_eq!(clean("SELECT $$abc FROM t"), "SELECT $$abc FROM t");
}

#[test]
fn clean_sql_of_unterminated_block_comment_drops_everything_after_the_open() {
    assert_eq!(clean("SELECT id FROM t /* oops"), "SELECT id FROM t");
}

// ---------------------------------------------------------------------------
// clean_sql_dialect / clean_sql_oneline_dialect: whitespace, newlines, semicolons
// ---------------------------------------------------------------------------

#[test]
fn clean_sql_trims_leading_and_trailing_whitespace() {
    assert_eq!(clean("   SELECT 1   "), "SELECT 1");
}

#[test]
fn clean_sql_strips_a_single_trailing_semicolon() {
    assert_eq!(clean("SELECT 1;"), "SELECT 1");
}

#[test]
fn clean_sql_strips_every_trailing_semicolon_not_just_one() {
    assert_eq!(clean("SELECT 1;;;"), "SELECT 1");
}

#[test]
fn clean_sql_strips_a_trailing_semicolon_followed_by_a_newline() {
    assert_eq!(clean("SELECT 1;\n"), "SELECT 1");
}

#[test]
fn clean_sql_stops_stripping_semicolons_at_the_first_intervening_space() {
    // `trim_end_matches(';')` runs once, between two `trim()` calls, so a
    // space between two trailing semicolons ends the strip.
    assert_eq!(clean("SELECT 1 ; ;"), "SELECT 1 ;");
}

#[test]
fn clean_sql_keeps_statement_separating_semicolons_that_are_not_trailing() {
    assert_eq!(clean("SELECT 1; SELECT 2;"), "SELECT 1; SELECT 2");
}

#[test]
fn clean_sql_does_not_strip_a_semicolon_inside_a_string_literal() {
    assert_eq!(clean("SELECT 'a;'"), "SELECT 'a;'");
}

#[test]
fn clean_sql_does_not_strip_a_semicolon_inside_a_dollar_quoted_body() {
    assert_eq!(clean("SELECT $$body;$$"), "SELECT $$body;$$");
}

#[test]
fn clean_sql_preserves_interior_newlines_but_oneline_joins_them_with_a_space() {
    let sql = "SELECT id\nFROM users\nWHERE id = $1";
    assert_eq!(clean(sql), "SELECT id\nFROM users\nWHERE id = $1");
    assert_eq!(clean_oneline(sql), "SELECT id FROM users WHERE id = $1");
}

#[test]
fn clean_sql_preserves_per_line_indentation_verbatim() {
    // Only the whole-string ends are trimmed; each line's indentation is copied
    // through.
    let sql = "SELECT *\n  FROM t\n WHERE a = $1";
    assert_eq!(clean(sql), "SELECT *\n  FROM t\n WHERE a = $1");
}

#[test]
fn clean_sql_oneline_leaks_source_indentation_as_runs_of_spaces() {
    // The join adds one space on top of each line's own indentation.
    let sql = "SELECT *\n  FROM t\n WHERE a = $1";
    assert_eq!(clean_oneline(sql), "SELECT *   FROM t  WHERE a = $1");
}

#[test]
fn clean_sql_keeps_source_blank_lines_that_no_comment_touched() {
    let sql = "SELECT 1\n\nFROM t";
    assert_eq!(clean(sql), "SELECT 1\n\nFROM t");
}

#[test]
fn clean_sql_oneline_turns_a_source_blank_line_into_a_double_space() {
    // A blank source line survives as an empty line, which the join turns into
    // two spaces.
    assert_eq!(clean_oneline("SELECT 1\n\nFROM t"), "SELECT 1  FROM t");
}

#[test]
fn clean_sql_normalizes_crlf_to_lf() {
    let sql = "SELECT id\r\nFROM users\r\nWHERE id = $1;";
    assert_eq!(clean(sql), "SELECT id\nFROM users\nWHERE id = $1");
}

// ---------------------------------------------------------------------------
// clean_sql_dialect / clean_sql_oneline_dialect: comments
// ---------------------------------------------------------------------------

#[test]
fn clean_sql_drops_whole_lines_that_were_only_a_header_comment() {
    let sql = "-- @name GetUser\n-- @returns :one\nSELECT 1\n";
    assert_eq!(clean(sql), "SELECT 1");
    assert_eq!(clean_oneline(sql), "SELECT 1");
}

#[test]
fn clean_sql_drops_an_indented_comment_only_line() {
    assert_eq!(clean("SELECT 1\n   -- note\nFROM t"), "SELECT 1\nFROM t");
}

#[test]
fn clean_sql_drops_a_line_a_block_comment_emptied_of_everything_but_spaces() {
    assert_eq!(clean("SELECT 1\n  /* x */  \nFROM t"), "SELECT 1\nFROM t");
}

#[test]
fn clean_sql_strips_a_trailing_line_comment_but_leaves_the_space_before_it() {
    // The space before the comment stays, and the oneline join doubles it.
    assert_eq!(clean("SELECT 1 -- hi\nFROM t"), "SELECT 1 \nFROM t");
    assert_eq!(clean_oneline("SELECT 1 -- hi\nFROM t"), "SELECT 1  FROM t");
}

#[test]
fn clean_sql_replaces_a_mid_line_block_comment_with_nothing_leaving_two_spaces() {
    // The spaces on both sides of the comment stay.
    assert_eq!(clean("SELECT 1 /* mid */ FROM t"), "SELECT 1  FROM t");
}

#[test]
fn clean_sql_drops_the_lines_a_multiline_block_comment_spans() {
    let sql = "SELECT 1\n/* line one\n   line two */\nFROM t";
    assert_eq!(clean(sql), "SELECT 1\nFROM t");
}

#[test]
fn clean_sql_treats_block_comments_as_nesting() {
    let sql = "SELECT id /* outer /* inner */ still outer */ FROM t";
    assert_eq!(clean(sql), "SELECT id  FROM t");
}

#[test]
fn clean_sql_lets_an_unbalanced_nested_block_comment_swallow_the_whole_query() {
    // PostgreSQL nests block comments, so `/* a /* b */ SELECT 1` is unterminated.
    assert_eq!(clean("/* a /* b */ SELECT 1"), "");
}

#[test]
fn clean_sql_does_not_treat_a_double_dash_inside_a_string_literal_as_a_comment() {
    assert_eq!(clean("SELECT 'a -- b' FROM t"), "SELECT 'a -- b' FROM t");
}

#[test]
fn clean_sql_does_not_treat_a_double_dash_inside_a_dollar_quote_as_a_comment() {
    assert_eq!(clean("SELECT $$a -- b$$ FROM t"), "SELECT $$a -- b$$ FROM t");
}

#[test]
fn clean_sql_does_not_treat_a_block_comment_open_inside_a_string_as_a_comment() {
    assert_eq!(clean("SELECT '/*' FROM t"), "SELECT '/*' FROM t");
}

#[test]
fn clean_sql_does_not_let_an_apostrophe_inside_a_line_comment_open_a_string() {
    assert_eq!(clean("-- it's fine\nSELECT 1"), "SELECT 1");
}

#[test]
fn clean_sql_does_not_treat_a_minus_minus_that_is_two_operators_as_a_comment() {
    // `1--2` is a comment in every SQL dialect (the lexer is greedy), so
    // this is correct, not a wart: it is pinned because a tokenizer rewrite
    // could plausibly get it wrong in the other direction.
    assert_eq!(clean("SELECT 1--2"), "SELECT 1");
    assert_eq!(clean("SELECT 1 - -2"), "SELECT 1 - -2");
}

#[test]
fn a_hash_starts_a_line_comment_under_mysql_and_is_an_operator_under_postgresql() {
    assert_eq!(clean("SELECT 1 # note\nFROM t"), "SELECT 1 # note\nFROM t");
    assert_eq!(
        clean_sql_dialect("SELECT 1 # note\nFROM t", SqlDialect::MySQL),
        "SELECT 1 \nFROM t"
    );
}

#[test]
fn a_double_dash_inside_a_mysql_backtick_identifier_is_not_a_comment() {
    let sql = "SELECT `a -- b` FROM t";
    assert_eq!(clean_sql_dialect(sql, SqlDialect::MySQL), sql);
    // PostgreSQL has no backtick quoting, so the `--` opens a comment there.
    assert_eq!(clean(sql), "SELECT `a");
}

#[test]
fn a_double_dash_inside_an_mssql_bracket_identifier_is_not_a_comment() {
    let sql = "SELECT [a -- b] FROM t";
    assert_eq!(clean_sql_dialect(sql, SqlDialect::MsSql), sql);
    // PostgreSQL has no bracket quoting, so the `--` opens a comment there.
    assert_eq!(clean(sql), "SELECT [a");
}

#[test]
fn clean_sql_handles_non_ascii_inside_comments_and_string_literals() {
    let sql = "SELECT name -- 名前を取得\nFROM t WHERE label = 'héllo wörld';";
    assert_eq!(clean(sql), "SELECT name \nFROM t WHERE label = 'héllo wörld'");
}

// ---------------------------------------------------------------------------
// rewrite_placeholders: $N numbering
// ---------------------------------------------------------------------------

#[test]
fn dollar_placeholder_is_rewritten_through_the_formatter() {
    assert_eq!(
        rewrite(SqlDialect::PostgreSQL, "SELECT * FROM t WHERE id = $1"),
        "SELECT * FROM t WHERE id = [P1]"
    );
}

#[test]
fn multi_digit_placeholder_is_matched_greedily_as_one_number() {
    assert_eq!(rewrite(SqlDialect::PostgreSQL, "SELECT $10"), "SELECT [P10]");
}

#[test]
fn dollar_one_followed_by_a_separate_zero_token_is_still_read_as_ten() {
    // Not a defect -- `$1 0` needs the space, and `$10` is unambiguously
    // parameter 10 in PostgreSQL. Pinned because greedy-vs-single-digit is
    // the classic off-by-one in a rewrite.
    assert_eq!(rewrite(SqlDialect::PostgreSQL, "SELECT $1 0"), "SELECT [P1] 0");
    assert_eq!(rewrite(SqlDialect::PostgreSQL, "SELECT $10"), "SELECT [P10]");
}

#[test]
fn digits_stop_the_placeholder_at_the_first_non_digit() {
    assert_eq!(rewrite(SqlDialect::PostgreSQL, "SELECT $1x"), "SELECT [P1]x");
}

#[test]
fn a_repeated_placeholder_is_rewritten_at_every_occurrence() {
    assert_eq!(
        rewrite(SqlDialect::PostgreSQL, "SELECT $1 FROM t WHERE a = $1"),
        "SELECT [P1] FROM t WHERE a = [P1]"
    );
}

#[test]
fn out_of_order_placeholders_keep_their_own_numbers() {
    assert_eq!(
        rewrite(SqlDialect::PostgreSQL, "WHERE a = $2 AND b = $1"),
        "WHERE a = [P2] AND b = [P1]"
    );
}

#[test]
fn gaps_in_the_placeholder_sequence_are_preserved_not_renumbered() {
    assert_eq!(
        rewrite(SqlDialect::PostgreSQL, "WHERE a = $1 AND b = $3"),
        "WHERE a = [P1] AND b = [P3]"
    );
}

#[test]
fn a_leading_zero_placeholder_parses_as_its_numeric_value() {
    assert_eq!(rewrite(SqlDialect::PostgreSQL, "SELECT $01"), "SELECT [P1]");
}

#[test]
fn a_dollar_right_after_a_placeholder_is_not_a_second_placeholder() {
    // A `$` after a word character continues that word, as in an identifier, so
    // only `$1` is a placeholder. PostgreSQL rejects `$1$2` ("trailing junk after
    // parameter"), so no valid query depends on reading it as two.
    assert_eq!(rewrite(SqlDialect::PostgreSQL, "SELECT $1$2"), "SELECT [P1]$2");
}

#[test]
fn a_dollar_inside_an_identifier_is_left_alone() {
    // `$` is a legal identifier character after the first position in
    // PostgreSQL, Oracle and MySQL, so `amount$1` is a column name.
    assert_eq!(
        rewrite(SqlDialect::PostgreSQL, "SELECT amount$1 FROM t"),
        "SELECT amount$1 FROM t"
    );
}

#[test]
fn a_lone_dollar_sign_is_copied_through_untouched() {
    assert_eq!(rewrite(SqlDialect::PostgreSQL, "SELECT $ , $1"), "SELECT $ , [P1]");
    assert_eq!(rewrite(SqlDialect::PostgreSQL, "SELECT $"), "SELECT $");
}

#[test]
fn sql_with_no_placeholders_is_returned_unchanged() {
    assert_eq!(
        rewrite(SqlDialect::PostgreSQL, "SELECT id, name FROM users"),
        "SELECT id, name FROM users"
    );
}

#[test]
fn empty_sql_rewrites_to_empty_sql() {
    assert_eq!(rewrite(SqlDialect::PostgreSQL, ""), "");
}

// ---------------------------------------------------------------------------
// rewrite_placeholders: string literals
// ---------------------------------------------------------------------------

#[test]
fn placeholder_inside_a_single_quoted_literal_is_not_rewritten() {
    assert_eq!(
        rewrite(SqlDialect::PostgreSQL, "SELECT '$1' , $2"),
        "SELECT '$1' , [P2]"
    );
}

#[test]
fn doubled_single_quote_escape_does_not_end_the_literal_early() {
    assert_eq!(
        rewrite(SqlDialect::PostgreSQL, "SELECT 'it''s $1 here' , $2"),
        "SELECT 'it''s $1 here' , [P2]"
    );
}

#[test]
fn question_mark_inside_a_single_quoted_literal_is_not_a_placeholder() {
    assert_eq!(rewrite(SqlDialect::SQLite, "SELECT '?' , ?"), "SELECT '?' , [P1]");
}

#[test]
fn a_named_colon_parameter_is_never_rewritten_inside_or_outside_a_literal() {
    // The core parser rewrites Oracle `:name` to `?` before this function is
    // reached, so `:name` reaching here is copied through verbatim.
    assert_eq!(
        rewrite(SqlDialect::PostgreSQL, "SELECT ':name' , :name"),
        "SELECT ':name' , :name"
    );
}

#[test]
fn a_backslash_escapes_a_quote_only_where_the_dialect_says_so() {
    // PostgreSQL with `standard_conforming_strings = on` (the default since
    // 9.1): `'a\'` is a complete literal whose last character is a backslash,
    // so the following `$1` is a placeholder.
    assert_eq!(
        rewrite(SqlDialect::PostgreSQL, "SELECT 'a\\' , $1"),
        "SELECT 'a\\' , [P1]"
    );
    // MySQL/MariaDB: `\'` escapes the quote, so the whole tail is string
    // content and `$1` is left alone.
    assert_eq!(rewrite(SqlDialect::MySQL, "SELECT 'a\\' , $1"), "SELECT 'a\\' , $1");
}

#[test]
fn a_postgres_e_string_backslash_escape_keeps_the_literal_open() {
    // `E'it\'s'` is a single PostgreSQL escape-string literal containing
    // `it's`, so the trailing `$1` is a placeholder.
    assert_eq!(
        rewrite(SqlDialect::PostgreSQL, "SELECT E'it\\'s' , $1"),
        "SELECT E'it\\'s' , [P1]"
    );
}

#[test]
fn an_unterminated_string_literal_swallows_every_later_placeholder() {
    assert_eq!(rewrite(SqlDialect::PostgreSQL, "SELECT 'abc , $1"), "SELECT 'abc , $1");
}

// ---------------------------------------------------------------------------
// rewrite_placeholders: dollar-quoted strings
// ---------------------------------------------------------------------------

#[test]
fn dollar_quoted_body_is_not_placeholder_rewritten() {
    assert_eq!(
        rewrite(SqlDialect::PostgreSQL, "SELECT $$ $1 $$ , $2"),
        "SELECT $$ $1 $$ , [P2]"
    );
}

#[test]
fn tagged_dollar_quoted_body_is_not_placeholder_rewritten() {
    assert_eq!(
        rewrite(SqlDialect::PostgreSQL, "SELECT $tag$ $1 $tag$ , $2"),
        "SELECT $tag$ $1 $tag$ , [P2]"
    );
}

#[test]
fn a_tag_may_contain_digits_after_its_first_character() {
    assert_eq!(
        rewrite(SqlDialect::PostgreSQL, "SELECT $a1$ $1 $a1$ , $2"),
        "SELECT $a1$ $1 $a1$ , [P2]"
    );
}

#[test]
fn a_tag_starting_with_a_digit_is_not_a_dollar_quote_open() {
    // `$1$` cannot open a dollar quote (tags follow identifier rules), so
    // `$1` is a placeholder and the trailing `$x` text stays literal.
    assert_eq!(rewrite(SqlDialect::PostgreSQL, "SELECT $1$ x"), "SELECT [P1]$ x");
}

#[test]
fn an_inner_tag_does_not_close_an_outer_dollar_quote() {
    assert_eq!(
        rewrite(SqlDialect::PostgreSQL, "SELECT $a$ $b$ $1 $b$ $a$ , $2"),
        "SELECT $a$ $b$ $1 $b$ $a$ , [P2]"
    );
}

#[test]
fn an_empty_dollar_quote_consumes_exactly_four_dollar_signs() {
    assert_eq!(
        rewrite(SqlDialect::PostgreSQL, "SELECT $$$$ , $1"),
        "SELECT $$$$ , [P1]"
    );
}

#[test]
fn a_mismatched_closing_tag_swallows_every_later_placeholder() {
    // PostgreSQL rejects this SQL; the text is copied through unchanged.
    assert_eq!(
        rewrite(SqlDialect::PostgreSQL, "SELECT $a$ x $b$ , $1"),
        "SELECT $a$ x $b$ , $1"
    );
}

#[test]
fn an_unterminated_dollar_quote_swallows_every_later_placeholder() {
    assert_eq!(rewrite(SqlDialect::PostgreSQL, "SELECT $$ x , $1"), "SELECT $$ x , $1");
}

#[test]
fn a_question_mark_inside_a_dollar_quoted_body_is_not_a_placeholder() {
    assert_eq!(
        rewrite(SqlDialect::Snowflake, "SELECT $$ ? $$ , ?"),
        "SELECT $$ ? $$ , [P1]"
    );
}

#[test]
fn sqlite_has_no_dollar_quoting_so_a_question_mark_between_dollar_pairs_is_a_placeholder() {
    assert_eq!(
        rewrite(SqlDialect::SQLite, "SELECT $$ ? $$ , ?"),
        "SELECT $$ [P1] $$ , [P2]"
    );
}

// ---------------------------------------------------------------------------
// rewrite_placeholders: comments
// ---------------------------------------------------------------------------

#[test]
fn placeholder_inside_a_line_comment_is_not_rewritten() {
    assert_eq!(
        rewrite(SqlDialect::PostgreSQL, "SELECT 1 -- $1\n, $2"),
        "SELECT 1 -- $1\n, [P2]"
    );
}

#[test]
fn placeholder_inside_a_block_comment_is_not_rewritten() {
    assert_eq!(
        rewrite(SqlDialect::PostgreSQL, "SELECT /* $1 */ $2"),
        "SELECT /* $1 */ [P2]"
    );
}

#[test]
fn placeholder_inside_a_nested_block_comment_is_not_rewritten() {
    assert_eq!(
        rewrite(SqlDialect::PostgreSQL, "SELECT /* a /* $1 */ b */ $2"),
        "SELECT /* a /* $1 */ b */ [P2]"
    );
}

#[test]
fn an_apostrophe_inside_a_line_comment_does_not_open_a_string_literal() {
    assert_eq!(
        rewrite(SqlDialect::PostgreSQL, "-- it's\nSELECT $1"),
        "-- it's\nSELECT [P1]"
    );
}

#[test]
fn a_question_mark_inside_a_comment_does_not_advance_the_positional_counter() {
    assert_eq!(
        rewrite(SqlDialect::SQLite, "SELECT ? -- ?\n, ?"),
        "SELECT [P1] -- ?\n, [P2]"
    );
}

// ---------------------------------------------------------------------------
// rewrite_placeholders: quoted identifiers
// ---------------------------------------------------------------------------

#[test]
fn placeholder_inside_a_double_quoted_identifier_is_not_rewritten() {
    assert_eq!(
        rewrite(SqlDialect::PostgreSQL, "SELECT \"col$1\" FROM t WHERE a = $2"),
        "SELECT \"col$1\" FROM t WHERE a = [P2]"
    );
}

#[test]
fn a_doubled_double_quote_does_not_end_a_quoted_identifier_early() {
    assert_eq!(
        rewrite(SqlDialect::PostgreSQL, "SELECT \"a\"\"b $1\" , $2"),
        "SELECT \"a\"\"b $1\" , [P2]"
    );
}

#[test]
fn question_mark_inside_a_double_quoted_identifier_is_not_a_placeholder() {
    assert_eq!(
        rewrite(SqlDialect::SQLite, "SELECT \"a?b\" FROM t WHERE c = ?"),
        "SELECT \"a?b\" FROM t WHERE c = [P1]"
    );
}

#[test]
fn question_mark_inside_a_mysql_backtick_identifier_is_not_a_placeholder() {
    assert_eq!(
        rewrite(SqlDialect::MySQL, "SELECT `a?b` FROM t WHERE c = ?"),
        "SELECT `a?b` FROM t WHERE c = [P1]"
    );
}

#[test]
fn question_mark_inside_an_mssql_bracket_identifier_is_not_a_placeholder() {
    assert_eq!(
        rewrite(SqlDialect::MsSql, "SELECT [a?b] FROM t WHERE c = ?"),
        "SELECT [a?b] FROM t WHERE c = [P1]"
    );
}

#[test]
fn a_backslash_escapes_the_quote_in_a_mysql_string_so_its_question_mark_is_not_a_placeholder() {
    assert_eq!(
        rewrite(SqlDialect::MySQL, "SELECT 1 FROM t WHERE note = 'it\\'s ?' AND id = ?"),
        "SELECT 1 FROM t WHERE note = 'it\\'s ?' AND id = [P1]"
    );
    assert_eq!(
        rewrite(
            SqlDialect::MySQL,
            "SELECT 1 FROM t WHERE note = \"a\\\"b ?\" AND id = ?"
        ),
        "SELECT 1 FROM t WHERE note = \"a\\\"b ?\" AND id = [P1]"
    );
}

#[test]
fn a_backslash_escapes_the_quote_in_a_snowflake_string_so_its_question_mark_is_not_a_placeholder() {
    assert_eq!(
        rewrite(
            SqlDialect::Snowflake,
            "SELECT 1 FROM t WHERE note = 'it\\'s ?' AND id = ?"
        ),
        "SELECT 1 FROM t WHERE note = 'it\\'s ?' AND id = [P1]"
    );
}

#[test]
fn a_double_quoted_mysql_string_with_a_backslash_escape_keeps_its_double_dash() {
    let sql = "SELECT 1 WHERE c = \"a\\\"b -- c\\\"d\"";
    assert_eq!(clean_sql_dialect(sql, SqlDialect::MySQL), sql);
}

// ---------------------------------------------------------------------------
// rewrite_placeholders: bare `?` and the dialect heuristic
// ---------------------------------------------------------------------------

#[test]
fn bare_question_marks_are_numbered_sequentially_under_a_question_mark_dialect() {
    assert_eq!(
        rewrite(SqlDialect::SQLite, "SELECT * FROM t WHERE a = ? AND b = ?"),
        "SELECT * FROM t WHERE a = [P1] AND b = [P2]"
    );
}

#[test]
fn a_bare_question_mark_is_never_a_placeholder_under_postgresql() {
    assert_eq!(
        rewrite(SqlDialect::PostgreSQL, "WHERE a = $1 AND data ? 'k'"),
        "WHERE a = [P1] AND data ? 'k'"
    );
    assert_eq!(
        rewrite(SqlDialect::PostgreSQL, "SELECT * FROM docs WHERE data ? 'active'"),
        "SELECT * FROM docs WHERE data ? 'active'"
    );
}

#[test]
fn multi_char_jsonb_operators_survive_even_with_no_dollar_placeholder_to_anchor_on() {
    assert_eq!(
        rewrite(
            SqlDialect::PostgreSQL,
            "SELECT * FROM docs WHERE tags ?| ARRAY['a'] AND meta ?& ARRAY['b']"
        ),
        "SELECT * FROM docs WHERE tags ?| ARRAY['a'] AND meta ?& ARRAY['b']"
    );
}

#[test]
fn geometry_operators_survive_and_the_longest_match_wins() {
    assert_eq!(
        rewrite(SqlDialect::PostgreSQL, "WHERE a ?-| b AND c ?- d AND e ?|| f"),
        "WHERE a ?-| b AND c ?- d AND e ?|| f"
    );
}

#[test]
fn the_jsonpath_exists_operator_survives() {
    assert_eq!(
        rewrite(SqlDialect::PostgreSQL, "WHERE doc @? '$.a'"),
        "WHERE doc @? '$.a'"
    );
}

#[test]
fn the_positional_counter_runs_across_string_and_comment_spans_in_order() {
    assert_eq!(
        rewrite(SqlDialect::SQLite, "SELECT ?, '?' , ? /* ? */, ?"),
        "SELECT [P1], '?' , [P2] /* ? */, [P3]"
    );
}

#[test]
fn a_question_mark_at_the_very_end_of_the_input_is_rewritten() {
    assert_eq!(rewrite(SqlDialect::SQLite, "SELECT ?"), "SELECT [P1]");
}
