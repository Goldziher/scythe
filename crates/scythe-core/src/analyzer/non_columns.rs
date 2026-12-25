//! Names that parse as column references and are not: date-part keywords,
//! lambda parameters, niladic keywords, pseudo-columns and variables. A name
//! here that no relation has is not reported as an unknown column.

use std::ops::ControlFlow;

use ahash::AHashSet;
use sqlparser::ast::{self, BinaryOperator, Expr, FunctionArg, FunctionArgExpr, FunctionArguments, Statement};
use sqlparser::tokenizer::Span;

use crate::catalog::Catalog;
use crate::dialect::SqlDialect;

/// The words `DATEADD`, `TIMESTAMPDIFF` and the like take as a date part.
const DATE_PARTS: &[&str] = &[
    "century",
    "d",
    "day",
    "dayofmonth",
    "dayofweek",
    "dayofyear",
    "days",
    "dd",
    "decade",
    "dow",
    "doy",
    "dw",
    "dy",
    "epoch",
    "hh",
    "hour",
    "hours",
    "hr",
    "hrs",
    "iso_week",
    "isodow",
    "isoweek",
    "isowk",
    "isoww",
    "isoyear",
    "m",
    "mcs",
    "mi",
    "microsecond",
    "microseconds",
    "millennium",
    "millisecond",
    "milliseconds",
    "min",
    "mins",
    "minute",
    "minutes",
    "mm",
    "mon",
    "mons",
    "month",
    "months",
    "ms",
    "n",
    "nanosecond",
    "ns",
    "q",
    "qq",
    "qtr",
    "quarter",
    "quarters",
    "s",
    "sec",
    "second",
    "seconds",
    "secs",
    "sql_tsi_day",
    "sql_tsi_frac_second",
    "sql_tsi_hour",
    "sql_tsi_microsecond",
    "sql_tsi_minute",
    "sql_tsi_month",
    "sql_tsi_quarter",
    "sql_tsi_second",
    "sql_tsi_week",
    "sql_tsi_year",
    "timezone_hour",
    "timezone_minute",
    "tz",
    "tzoffset",
    "us",
    "w",
    "week",
    "weekday",
    "weekofyear",
    "weeks",
    "wk",
    "ww",
    "y",
    "year",
    "years",
    "yr",
    "yrs",
    "yy",
    "yyyy",
];

/// The spans of the identifiers of `statement` that their position shows are
/// not column references. A column of the same name still resolves as one.
pub(super) fn non_column_identifiers(statement: &Statement, catalog: &Catalog) -> AHashSet<Span> {
    let dialect = catalog.dialect();
    let engine = catalog.engine().unwrap_or_default();
    let mut spans = AHashSet::new();
    let _ = ast::visit_expressions(statement, |expr: &Expr| {
        match expr {
            // SQLite reads a double-quoted name no column has as a string.
            Expr::Identifier(ident) if dialect == SqlDialect::SQLite && ident.quote_style == Some('"') => {
                spans.insert(ident.span);
            }
            Expr::Function(function) => {
                date_part_arguments(function, dialect, engine, &mut spans);
                if engine == "duckdb" || dialect == SqlDialect::Snowflake {
                    lambda_parameters(function, &mut spans);
                }
            }
            _ => {}
        }
        ControlFlow::<()>::Continue(())
    });
    spans
}

fn arguments(function: &ast::Function) -> Vec<&Expr> {
    let FunctionArguments::List(list) = &function.args else {
        return Vec::new();
    };
    list.args
        .iter()
        .filter_map(|argument| match argument {
            FunctionArg::Unnamed(FunctionArgExpr::Expr(expr)) => Some(expr),
            _ => None,
        })
        .collect()
}

fn date_part_arguments(function: &ast::Function, dialect: SqlDialect, engine: &str, spans: &mut AHashSet<Span>) {
    let name = function.name.to_string().to_ascii_lowercase();
    let takes_keywords = dialect == SqlDialect::MsSql || dialect == SqlDialect::Snowflake || engine == "redshift";
    let position = match name.as_str() {
        "timestampadd" | "timestampdiff" => 0,
        "dateadd" | "datediff" | "datediff_big" | "datepart" | "datename" | "datetrunc" | "date_part"
        | "date_trunc" | "timeadd" | "timediff"
            if takes_keywords =>
        {
            0
        }
        "last_day" if takes_keywords => 1,
        _ => return,
    };
    if let Some(Expr::Identifier(ident)) = arguments(function).get(position)
        && DATE_PARTS.contains(&ident.value.to_ascii_lowercase().as_str())
    {
        spans.insert(ident.span);
    }
}

/// The spans of the date-part keywords of `statement`.
pub(super) fn date_part_keywords(statement: &Statement, dialect: SqlDialect, engine: &str) -> AHashSet<Span> {
    let mut spans = AHashSet::new();
    let _ = ast::visit_expressions(statement, |expr: &Expr| {
        if let Expr::Function(function) = expr {
            date_part_arguments(function, dialect, engine, &mut spans);
        }
        ControlFlow::<()>::Continue(())
    });
    spans
}

/// `x -> upper(x)` binds `x`; the PostgreSQL grammar DuckDB is parsed with
/// reads it as the JSON `->` operator.
fn lambda_parameters(function: &ast::Function, spans: &mut AHashSet<Span>) {
    for argument in arguments(function) {
        let parameters: Vec<String> = match argument {
            Expr::BinaryOp {
                left,
                op: BinaryOperator::Arrow,
                ..
            } => match left.as_ref() {
                Expr::Identifier(ident) => vec![ident.value.to_lowercase()],
                Expr::Tuple(items) => items.iter().map(|item| item.to_string().to_lowercase()).collect(),
                _ => continue,
            },
            Expr::Lambda(lambda) => lambda.params.iter().map(|p| p.name.value.to_lowercase()).collect(),
            _ => continue,
        };
        let _ = ast::visit_expressions(argument, |expr: &Expr| {
            if let Expr::Identifier(ident) = expr
                && parameters.contains(&ident.value.to_lowercase())
            {
                spans.insert(ident.span);
            }
            ControlFlow::<()>::Continue(())
        });
    }
}

/// Whether the engine provides `qualifier.name` without any relation having it:
/// `ROWNUM`, `SYSDATE`, `CURRENT_SCHEMA`, `@variable`, `sequence.NEXTVAL`.
pub(super) fn is_pseudo_column(catalog: &Catalog, qualifier: Option<&str>, name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    let dialect = catalog.dialect();
    let engine = catalog.engine().unwrap_or_default();
    // MySQL user and system variables, and SQL Server's `@@` functions.
    if matches!(dialect, SqlDialect::MySQL | SqlDialect::MsSql)
        && (name.starts_with('@') || qualifier.is_some_and(|q| q.starts_with('@')))
    {
        return true;
    }
    if qualifier.is_some() {
        return matches!(dialect, SqlDialect::Oracle | SqlDialect::Snowflake)
            && matches!(name.as_str(), "nextval" | "currval");
    }
    if matches!(
        name.as_str(),
        "current_date" | "current_time" | "current_timestamp" | "localtime" | "localtimestamp"
    ) {
        return true;
    }
    let words: &[&str] = match dialect {
        SqlDialect::PostgreSQL => &[
            "current_catalog",
            "current_role",
            "current_schema",
            "current_user",
            "session_user",
            "system_user",
            "user",
        ],
        SqlDialect::MySQL => &["current_role", "current_user", "utc_date", "utc_time", "utc_timestamp"],
        SqlDialect::SQLite => &[],
        SqlDialect::MsSql => &["current_user", "session_user", "system_user", "user"],
        SqlDialect::Oracle => &[
            "connect_by_iscycle",
            "connect_by_isleaf",
            "current_user",
            "dbtimezone",
            "level",
            "ora_rowscn",
            "rowid",
            "rownum",
            "sessiontimezone",
            "sessiontimestamp",
            "sysdate",
            "systimestamp",
            "uid",
            "user",
        ],
        SqlDialect::Snowflake => &["current_user", "level", "sysdate"],
    };
    words.contains(&name.as_str())
        || (engine == "redshift" && matches!(name.as_str(), "sysdate" | "current_user_id"))
        || (engine == "duckdb" && name == "rowid")
        || (dialect == SqlDialect::Snowflake && name.starts_with("metadata$"))
}
