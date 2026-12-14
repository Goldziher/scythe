//! Named matcher functions for the built-in security rules.
//!
//! Each submodule exports a single `match_*` function that implements the
//! `MatcherFn` signature: `fn(&LintContext, &toml::Table) -> Vec<MatcherHit>`.

pub mod add_column_not_null_no_default;
pub mod add_constraint_without_using_index;
pub mod add_exclusion_constraint;
pub mod alter_column_drop_not_null;
pub mod alter_column_type;
pub mod alter_table_rename;
pub mod alter_table_rename_table;
pub mod blocking_maintenance_statement;
pub mod cartesian_join;
pub mod check_constraint_always_true;
pub mod column_type_disallowed;
pub mod constraint_missing_not_valid;
pub mod create_domain_with_constraint;
pub mod create_index_concurrency;
pub mod data_change_mixed_with_ddl;
pub mod drop_constraint;
pub mod drop_statement;
pub mod enum_value_used_in_same_transaction;
mod function_calls;
pub mod function_name_in_set;
pub mod function_search_path_mutable;
pub mod grant_kind;
pub mod grantee_includes;
pub mod multiple_alter_table;
pub mod plpgsql_dynamic_sql;
pub mod policy_always_permissive;
pub mod policy_references_user_metadata;
pub mod policy_uses_uncached_auth_function;
pub mod prefer_robust_statements;
pub mod require_lock_timeout;
pub mod role_password_literal;
pub mod role_with_attribute;
pub mod security_definer_no_search_path;
pub mod select_star_over_pii_columns;
pub mod session_mutation;
pub mod set_not_null_on_existing_column;
pub mod transaction_incompatible_statement;
mod transaction_scope;
pub mod truncate_cascade;
pub mod truncate_table;
pub mod unbounded_pattern;
pub mod unnamed_constraint;
pub mod validate_constraint_same_transaction;
pub mod volatile_default_table_rewrite;
pub mod weak_hash_over_sensitive_column;

use super::registry::MatcherRegistry;

/// Register all canonical built-in matchers into `reg`.
pub fn register_canonical(reg: &mut MatcherRegistry) {
    reg.register("function_name_in_set", function_name_in_set::match_function_name_in_set);
    reg.register("grant_kind", grant_kind::match_grant_kind);
    reg.register("grantee_includes", grantee_includes::match_grantee_includes);
    reg.register("cartesian_join", cartesian_join::match_cartesian_join);
    reg.register("unbounded_pattern", unbounded_pattern::match_unbounded_pattern);
    reg.register(
        "security_definer_no_search_path",
        security_definer_no_search_path::match_security_definer_no_search_path,
    );
    reg.register("role_with_attribute", role_with_attribute::match_role_with_attribute);
    reg.register(
        "role_password_literal",
        role_password_literal::match_role_password_literal,
    );
    reg.register(
        "weak_hash_over_sensitive_column",
        weak_hash_over_sensitive_column::match_weak_hash_over_sensitive_column,
    );
    reg.register(
        "select_star_over_pii_columns",
        select_star_over_pii_columns::match_select_star_over_pii_columns,
    );
    reg.register("session_mutation", session_mutation::match_session_mutation);
    reg.register(
        "function_search_path_mutable",
        function_search_path_mutable::match_function_search_path_mutable,
    );
    reg.register("plpgsql_dynamic_sql", plpgsql_dynamic_sql::match_plpgsql_dynamic_sql);
    reg.register(
        "plpgsql_body_unreadable",
        plpgsql_dynamic_sql::match_plpgsql_body_unreadable,
    );
    reg.register(
        "policy_references_user_metadata",
        policy_references_user_metadata::match_policy_references_user_metadata,
    );
    reg.register(
        "policy_always_permissive",
        policy_always_permissive::match_policy_always_permissive,
    );
    reg.register(
        "policy_uses_uncached_auth_function",
        policy_uses_uncached_auth_function::match_policy_uses_uncached_auth_function,
    );

    reg.register("drop_statement", drop_statement::match_drop_statement);
    reg.register(
        "create_index_concurrency",
        create_index_concurrency::match_create_index_concurrency,
    );
    reg.register(
        "alter_table_rename_column",
        alter_table_rename::match_alter_table_rename_column,
    );
    reg.register(
        "constraint_missing_not_valid",
        constraint_missing_not_valid::match_constraint_missing_not_valid,
    );
    reg.register(
        "alter_table_rename_table",
        alter_table_rename_table::match_alter_table_rename_table,
    );
    reg.register("truncate_cascade", truncate_cascade::match_truncate_cascade);
    reg.register("alter_column_type", alter_column_type::match_alter_column_type);
    reg.register(
        "column_type_disallowed",
        column_type_disallowed::match_column_type_disallowed,
    );
    reg.register(
        "add_constraint_without_using_index",
        add_constraint_without_using_index::match_add_constraint_without_using_index,
    );
    reg.register(
        "create_domain_with_constraint",
        create_domain_with_constraint::match_create_domain_with_constraint,
    );
    reg.register(
        "alter_column_drop_not_null",
        alter_column_drop_not_null::match_alter_column_drop_not_null,
    );
    reg.register(
        "add_column_not_null_no_default",
        add_column_not_null_no_default::match_add_column_not_null_no_default,
    );

    reg.register(
        "check_constraint_always_true",
        check_constraint_always_true::match_check_constraint_always_true,
    );

    reg.register(
        "transaction_incompatible_statement",
        transaction_incompatible_statement::match_transaction_incompatible_statement,
    );
    reg.register_unparsed(
        "transaction_incompatible_statement",
        transaction_incompatible_statement::match_unparsed_transaction_incompatible_statement,
    );
    reg.register(
        "enum_value_used_in_same_transaction",
        enum_value_used_in_same_transaction::match_enum_value_used_in_same_transaction,
    );
    reg.register(
        "validate_constraint_same_transaction",
        validate_constraint_same_transaction::match_validate_constraint_same_transaction,
    );
    reg.register("unnamed_constraint", unnamed_constraint::match_unnamed_constraint);
    reg.register(
        "data_change_mixed_with_ddl",
        data_change_mixed_with_ddl::match_data_change_mixed_with_ddl,
    );
    reg.register(
        "set_not_null_on_existing_column",
        set_not_null_on_existing_column::match_set_not_null_on_existing_column,
    );
    reg.register(
        "volatile_default_table_rewrite",
        volatile_default_table_rewrite::match_volatile_default_table_rewrite,
    );
    reg.register("require_lock_timeout", require_lock_timeout::match_require_lock_timeout);
    reg.register_unparsed(
        "require_lock_timeout",
        require_lock_timeout::match_unparsed_require_lock_timeout,
    );
    reg.register(
        "blocking_maintenance_statement",
        blocking_maintenance_statement::match_blocking_maintenance_statement,
    );
    reg.register_unparsed(
        "blocking_maintenance_statement",
        blocking_maintenance_statement::match_unparsed_blocking_maintenance_statement,
    );
    reg.register("truncate_table", truncate_table::match_truncate_table);
    reg.register("drop_constraint", drop_constraint::match_drop_constraint);
    reg.register(
        "prefer_robust_statements",
        prefer_robust_statements::match_prefer_robust_statements,
    );
    reg.register("multiple_alter_table", multiple_alter_table::match_multiple_alter_table);
    reg.register(
        "add_exclusion_constraint",
        add_exclusion_constraint::match_add_exclusion_constraint,
    );
}

/// Helpers shared by the tests that need a file context.
#[cfg(test)]
pub(crate) mod test_support {
    use scythe_core::analyzer::AnalyzedQuery;
    use scythe_core::catalog::Catalog;
    use scythe_core::dialect::SqlDialect;
    use scythe_core::parser::Annotations;
    use sqlparser::ast::Statement;
    use sqlparser::dialect::PostgreSqlDialect;
    use sqlparser::parser::Parser;
    use sqlparser::tokenizer::{Location, Token};

    use crate::audit::file_context::{FileContext, FileOptions, MigrationTransaction, StatementScope, StatementView};
    use crate::audit::migration_settings::MigrationSettings;
    use crate::audit::registry::{MatcherFn, MatcherHit};
    use crate::types::LintContext;

    /// The byte offset of `location` in `sql`.
    fn byte_offset(sql: &str, location: Location) -> usize {
        let line_start: usize = sql
            .split_inclusive('\n')
            .take(location.line as usize - 1)
            .map(str::len)
            .sum();
        let column = sql[line_start..]
            .char_indices()
            .nth(location.column as usize - 1)
            .map_or(sql.len() - line_start, |(offset, _)| offset);
        line_start + column
    }

    /// The statements of `sql`, which must all parse, and the byte offset at
    /// which each starts.
    pub(crate) fn parse_with_starts(sql: &str) -> (Vec<Statement>, Vec<usize>) {
        let mut parser = Parser::new(&PostgreSqlDialect {}).try_with_sql(sql).unwrap();
        let mut statements = Vec::new();
        let mut starts = Vec::new();
        loop {
            while parser.consume_token(&Token::SemiColon) {}
            let next = parser.peek_token_ref();
            if matches!(next.token, Token::EOF) {
                break;
            }
            starts.push(byte_offset(sql, next.span.start));
            statements.push(parser.parse_statement().unwrap());
        }
        (statements, starts)
    }

    /// The file context of `sql`, whose statements must all parse.
    pub(crate) fn build_file(sql: &str, mode: MigrationTransaction) -> FileContext {
        let (statements, starts) = parse_with_starts(sql);
        let views: Vec<StatementView<'_>> = statements.iter().map(StatementView::Parsed).collect();
        FileContext::build(
            sql,
            FileOptions {
                migration_transaction: mode,
                ..FileOptions::default()
            },
            &starts,
            &views,
        )
    }

    /// `snippets`, one statement each, joined by newlines, and the byte offset
    /// at which each starts.
    fn join_snippets(snippets: &[&str]) -> (String, Vec<usize>) {
        let mut starts = Vec::new();
        let mut offset = 0;
        for snippet in snippets {
            starts.push(offset);
            offset += snippet.len() + 1;
        }
        (snippets.join("\n"), starts)
    }

    /// Each of `snippets` as the statement the parser reads from it, `None`
    /// for one it rejects.
    fn parse_snippets(snippets: &[&str]) -> Vec<Option<Statement>> {
        snippets
            .iter()
            .map(|snippet| {
                let mut statements = Parser::parse_sql(&PostgreSqlDialect {}, snippet).ok()?;
                (statements.len() == 1).then(|| statements.remove(0))
            })
            .collect()
    }

    /// The file context of `snippets`, one statement each, joined by newlines.
    /// A snippet the parser rejects is a statement the audit could not parse.
    pub(crate) fn build_file_with_unparsed(snippets: &[&str], mode: MigrationTransaction) -> FileContext {
        build_file_with_unparsed_as(
            snippets,
            FileOptions {
                migration_transaction: mode,
                ..FileOptions::default()
            },
        )
    }

    /// [`build_file_with_unparsed`] with all of the file's `options`.
    pub(crate) fn build_file_with_unparsed_as(snippets: &[&str], options: FileOptions) -> FileContext {
        let (sql, starts) = join_snippets(snippets);
        let parsed = parse_snippets(snippets);
        file_of_snippets(&sql, &starts, &parsed, options)
    }

    fn file_of_snippets(
        sql: &str,
        starts: &[usize],
        parsed: &[Option<Statement>],
        options: FileOptions,
    ) -> FileContext {
        let views: Vec<StatementView<'_>> = parsed
            .iter()
            .map(|statement| statement.as_ref().map_or(StatementView::Unknown, StatementView::Parsed))
            .collect();
        FileContext::build(sql, options, starts, &views)
    }

    /// Run `matcher` on the last statement of `sql`, with the file context of
    /// the whole `sql` and no catalog.
    pub(crate) fn run_last(matcher: MatcherFn, sql: &str, mode: MigrationTransaction) -> Vec<MatcherHit> {
        run_last_with_catalog(matcher, sql, &[], mode)
    }

    /// [`run_last`] with the `matcher_args` of a rule that lists `strings` under
    /// `key`.
    pub(crate) fn run_last_listing(
        matcher: MatcherFn,
        sql: &str,
        key: &str,
        strings: &[&str],
        mode: MigrationTransaction,
    ) -> Vec<MatcherHit> {
        let list: toml::value::Array = strings.iter().map(|s| toml::Value::String((*s).to_string())).collect();
        let mut args = toml::Table::new();
        args.insert(key.to_string(), toml::Value::Array(list));
        run_last_with_args(matcher, sql, &args, mode)
    }

    /// [`run_last`] with `args` as the rule's `matcher_args`.
    pub(crate) fn run_last_with_args(
        matcher: MatcherFn,
        sql: &str,
        args: &toml::Table,
        mode: MigrationTransaction,
    ) -> Vec<MatcherHit> {
        let (statements, _) = parse_with_starts(sql);
        let file = build_file(sql, mode);
        let index = statements.len() - 1;
        run_matcher(matcher, sql, &statements[index], &[], file.scope(index), args)
    }

    /// [`run_last`] with a catalog built from `schema`.
    pub(crate) fn run_last_with_catalog(
        matcher: MatcherFn,
        sql: &str,
        schema: &[&str],
        mode: MigrationTransaction,
    ) -> Vec<MatcherHit> {
        let (statements, _) = parse_with_starts(sql);
        let file = build_file(sql, mode);
        let index = statements.len() - 1;
        run_matcher(
            matcher,
            sql,
            &statements[index],
            schema,
            file.scope(index),
            &toml::Table::new(),
        )
    }

    /// [`run_last_with_args`] for a file audited with the `[audit.migration]`
    /// `settings`.
    pub(crate) fn run_last_with_settings(
        matcher: MatcherFn,
        sql: &str,
        args: &toml::Table,
        settings: MigrationSettings,
    ) -> Vec<MatcherHit> {
        let (statements, starts) = parse_with_starts(sql);
        let views: Vec<StatementView<'_>> = statements.iter().map(StatementView::Parsed).collect();
        let options = FileOptions {
            migration_transaction: MigrationTransaction::Disabled,
            ..FileOptions::default()
        }
        .with_migration_settings(settings);
        let file = FileContext::build(sql, options, &starts, &views);
        let index = statements.len() - 1;
        run_matcher(matcher, sql, &statements[index], &[], file.scope(index), args)
    }

    /// The file context of `snippets` (see [`build_file_with_unparsed`]) audited
    /// with the `[audit.migration]` `settings`.
    pub(crate) fn build_file_with_settings(snippets: &[&str], settings: MigrationSettings) -> FileContext {
        let options = FileOptions {
            migration_transaction: MigrationTransaction::Disabled,
            ..FileOptions::default()
        }
        .with_migration_settings(settings);
        build_file_with_unparsed_as(snippets, options)
    }

    /// Run `matcher` on the last of `snippets`, which must parse, with the file
    /// context of all of them (see [`build_file_with_unparsed`]) and a catalog
    /// built from `schema`.
    pub(crate) fn run_last_with_unparsed(
        matcher: MatcherFn,
        snippets: &[&str],
        schema: &[&str],
        mode: MigrationTransaction,
    ) -> Vec<MatcherHit> {
        run_last_with_unparsed_args(matcher, snippets, schema, &toml::Table::new(), mode)
    }

    /// [`run_last_with_unparsed`] with `args` as the rule's `matcher_args`.
    pub(crate) fn run_last_with_unparsed_args(
        matcher: MatcherFn,
        snippets: &[&str],
        schema: &[&str],
        args: &toml::Table,
        mode: MigrationTransaction,
    ) -> Vec<MatcherHit> {
        let (sql, starts) = join_snippets(snippets);
        let parsed = parse_snippets(snippets);
        let options = FileOptions {
            migration_transaction: mode,
            ..FileOptions::default()
        };
        let file = file_of_snippets(&sql, &starts, &parsed, options);
        let index = parsed.len() - 1;
        let stmt = parsed[index].as_ref().expect("the last snippet parses");
        run_matcher(matcher, &sql, stmt, schema, file.scope(index), args)
    }

    fn run_matcher(
        matcher: MatcherFn,
        sql: &str,
        stmt: &Statement,
        schema: &[&str],
        scope: StatementScope<'_>,
        args: &toml::Table,
    ) -> Vec<MatcherHit> {
        let analyzed = AnalyzedQuery::default();
        let annotations = Annotations::default();
        let catalog = Catalog::from_ddl(schema).unwrap();
        let ctx =
            LintContext::new(sql, stmt, &analyzed, &catalog, &annotations, SqlDialect::PostgreSQL).with_file(scope);
        matcher(&ctx, args)
    }
}
