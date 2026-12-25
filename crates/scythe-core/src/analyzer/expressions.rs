use sqlparser::ast::{self, BinaryOperator, Expr, FunctionArg, FunctionArgExpr, InTarget, UnaryOperator};

use crate::catalog::{Function, FunctionArgumentMode, FunctionReturn};
use crate::dialect::SqlDialect;

use super::helpers::*;
use super::non_columns::is_pseudo_column;
use super::system_functions::system_function;
use super::type_conversion::{
    datatype_to_neutral, internal_value_type, is_object_identifier_type, sql_type_to_neutral,
};
use super::types::*;

/// `make_interval(years, months, weeks, days, hours, mins, secs)`: every field
/// is an integer except `secs`, a `double precision`.
const MAKE_INTERVAL_SIGNATURE: &[(Option<&str>, &str)] = &[
    (Some("years"), "int32"),
    (Some("months"), "int32"),
    (Some("weeks"), "int32"),
    (Some("days"), "int32"),
    (Some("hours"), "int32"),
    (Some("mins"), "int32"),
    (Some("secs"), "float64"),
];

/// The type of column `col_name` (optionally under `qualifier`) among the
/// sources of `scope`: its type, an ambiguity marker when an unqualified name
/// matches several sources, or `None` when no source has it. A source matches
/// by a declared column or, failing that, by one of its implicit columns (see
/// [`source_column`]). `fold_case` compares column names whatever their case.
fn find_column_in_sources(col_name: &str, qualifier: Option<&str>, scope: &Scope, fold_case: bool) -> Option<TypeInfo> {
    let mut matches = scope
        .sources
        .iter()
        .filter(|source| match qualifier {
            Some(qual) => source.alias == qual || source.table_name == qual,
            None => !source.qualified_only,
        })
        .filter_map(|source| {
            let col = source_column(source, col_name, fold_case)?;
            let type_info = TypeInfo::from_scope_column(
                col.sql_type.clone(),
                col.neutral_type.clone(),
                col.base_nullable,
                &source.alias,
                source.nullable_from_join,
                &source.table_name,
                col.untyped_literal,
            )
            .with_database_not_null(col.database_not_null);
            let type_info = if col.declared {
                type_info.with_declared_type(col.sql_type.clone())
            } else {
                type_info
            };
            Some((source, type_info))
        });
    let (_, mut found) = matches.next()?;
    if qualifier.is_some() {
        return Some(found);
    }
    for (source, other) in matches {
        if !source
            .merged
            .iter()
            .any(|merged| same_name(merged, col_name, fold_case))
        {
            return Some(TypeInfo::new(format!("{AMBIGUOUS_COLUMN_MARKER}{col_name}"), false));
        }
        // A merged column takes the side that cannot be null-extended.
        if found.join_group.is_some() && other.join_group.is_none() {
            found = other;
        }
    }
    Some(found)
}

/// The column `name` of `source`. A declared column wins over an implicit one
/// of the same name (`rowid` of a table that declares a `rowid` column is that
/// column), and an exact spelling over one that differs in case.
fn source_column<'s>(source: &'s ScopeSource, name: &str, fold_case: bool) -> Option<&'s ScopeColumn> {
    [&source.columns, &source.implicit_columns]
        .into_iter()
        .find_map(|columns| {
            columns
                .iter()
                .find(|c| c.name == name)
                .or_else(|| columns.iter().find(|c| same_name(&c.name, name, fold_case)))
        })
}

pub(super) fn same_name(name: &str, reference: &str, fold_case: bool) -> bool {
    if fold_case {
        name.eq_ignore_ascii_case(reference)
    } else {
        name == reference
    }
}

/// Whether `scope` settles a name its columns do not have, so the search must
/// not continue outward: a qualifier names one of its sources, or an
/// unqualified name may belong to a source whose columns scythe cannot type.
fn scope_claims_name(scope: &Scope, qualifier: Option<&str>) -> bool {
    scope.sources.iter().any(|source| match qualifier {
        Some(qual) => source.alias == qual || source.table_name == qual,
        None => source.columns.is_empty(),
    })
}

fn is_integer(neutral_type: &str) -> bool {
    matches!(neutral_type, "int16" | "int32" | "int64")
}

/// The result of MySQL's unsigned integer arithmetic and of its bit operators, `BIGINT UNSIGNED`.
/// `int64` is the neutral type, as for an unsigned column; `sql_type` keeps the signedness.
fn mysql_unsigned(nullable: bool) -> TypeInfo {
    let mut ti = TypeInfo::new("int64", nullable);
    ti.sql_type = Some("bigint unsigned".to_string());
    ti
}

/// The `sql_type` of a MySQL signed integer whose width only the server knows: a literal, or
/// integer arithmetic. The server sends `INT` or `BIGINT` for either, by the operands' lengths,
/// `MariaDB` and MySQL differently, and a derived table narrows a literal to `INT`.
pub(super) const MYSQL_ANY_WIDTH: &str = "int";

/// The `sql_type` of a MySQL or `MariaDB` `DECIMAL` that only ever holds integers, such as a `SUM`
/// of integers or a choice between signed and unsigned ones. A backend without a decimal type
/// reads it as an integer, and a parameter compared with it is one.
pub const MYSQL_INTEGER_DECIMAL: &str = "decimal(65,0)";

fn mysql_integer_decimal(nullable: bool) -> TypeInfo {
    let mut ti = TypeInfo::new("decimal", nullable);
    ti.sql_type = Some(MYSQL_INTEGER_DECIMAL.to_string());
    ti
}

fn is_integer_decimal(ti: &TypeInfo) -> bool {
    ti.sql_type.as_deref() == Some(MYSQL_INTEGER_DECIMAL)
}

/// Whether MySQL holds only integers in `ti`.
fn is_integral(ti: &TypeInfo) -> bool {
    is_integer(&ti.neutral_type) || ti.neutral_type == "bool" || is_integer_decimal(ti)
}

/// MySQL computes a `BOOLEAN`, which is a `TINYINT`, as the integer it is.
fn mysql_operand(ti: &TypeInfo) -> TypeInfo {
    if ti.neutral_type == "bool" {
        TypeInfo::new("int32", ti.nullable)
    } else {
        ti.clone()
    }
}

fn is_unsigned(ti: &TypeInfo) -> bool {
    is_integer(&ti.neutral_type) && ti.sql_type.as_deref().is_some_and(|sql| sql.ends_with(" unsigned"))
}

/// The rank of an unsigned SQL type by width.
fn unsigned_rank(sql_type: &str) -> u8 {
    match sql_type.split_once(' ').map_or(sql_type, |(name, _)| name) {
        "tinyint" => 0,
        "smallint" => 1,
        "mediumint" => 2,
        "bigint" => 4,
        _ => 3,
    }
}

/// Whether the window of `func` holds the current row, so that an aggregate over it sees a row.
/// A named window is not resolved, so its frame is unknown.
fn window_holds_current_row(func: &ast::Function) -> bool {
    let Some(ast::WindowType::WindowSpec(spec)) = &func.over else {
        return false;
    };
    spec.window_name.is_none()
        && spec.window_frame.as_ref().is_none_or(|frame| {
            !matches!(frame.start_bound, ast::WindowFrameBound::Following(_))
                && !matches!(frame.end_bound, Some(ast::WindowFrameBound::Preceding(_)))
        })
}

/// Whether an aggregate over the window of `func` can have no value to aggregate.
fn aggregates_no_value(func: &ast::Function, argument_nullable: bool) -> bool {
    argument_nullable || func.filter.is_some() || !window_holds_current_row(func)
}

/// Whether `expr` is a numeric literal other than zero, so that dividing by it never gives NULL.
fn is_nonzero_literal(expr: &Expr) -> bool {
    match expr {
        Expr::Value(vws) => {
            matches!(&vws.value, ast::Value::Number(text, _) if text.parse::<f64>().is_ok_and(|value| value != 0.0))
        }
        Expr::Nested(inner) => is_nonzero_literal(inner),
        Expr::UnaryOp {
            op: UnaryOperator::Minus | UnaryOperator::Plus,
            expr: inner,
        } => is_nonzero_literal(inner),
        _ => false,
    }
}

impl<'a> Analyzer<'a> {
    /// MySQL computes and returns integer expressions as `BIGINT`, whatever the operands' width.
    /// MariaDB returns `INT` for some, which an `int64` still holds.
    fn widen_mysql_integer(&self, mut ti: TypeInfo) -> TypeInfo {
        if self.catalog.dialect() == SqlDialect::MySQL && is_integer(&ti.neutral_type) {
            ti.neutral_type = "int64".to_string();
        }
        ti
    }

    /// The type MySQL or MariaDB gives an integer chosen among `values`, as `COALESCE`, `CASE`
    /// or `UNION` do, when one of them is unsigned; `None` otherwise. All unsigned gives the
    /// widest. A mix with signed ones is `DECIMAL` on MariaDB, and on MySQL `BIGINT`, or
    /// `DECIMAL` where an operand is `BIGINT UNSIGNED`. A `NULL` or placeholder takes no part.
    pub(super) fn mysql_integer_choice(&self, values: &[TypeInfo]) -> Option<TypeInfo> {
        if self.catalog.dialect() != SqlDialect::MySQL {
            return None;
        }
        let typed: Vec<&TypeInfo> = values.iter().filter(|ti| ti.neutral_type != "unknown").collect();
        if !typed.iter().all(|ti| is_integral(ti)) {
            return None;
        }
        let widest = typed
            .iter()
            .filter(|ti| is_unsigned(ti))
            .max_by_key(|ti| ti.sql_type.as_deref().map(unsigned_rank));
        let decimal = typed.iter().any(|ti| is_integer_decimal(ti));
        if widest.is_none() && !decimal {
            return None;
        }
        let nullable = values.iter().any(|ti| ti.nullable);
        if let Some(widest) = widest
            && typed.iter().all(|ti| is_unsigned(ti))
        {
            let mut result = TypeInfo::new(widest.neutral_type.clone(), nullable);
            result.sql_type.clone_from(&widest.sql_type);
            return Some(result);
        }
        let exceeds_bigint = decimal
            || self.catalog.engine() == Some("mariadb")
            || typed.iter().any(|ti| is_unsigned(ti) && ti.neutral_type == "int64");
        if exceeds_bigint {
            return Some(mysql_integer_decimal(nullable));
        }
        let mut result = TypeInfo::new("int64", nullable);
        // MySQL sends the width the operands need, which a driver has to be told to widen.
        result.sql_type = Some(MYSQL_ANY_WIDTH.to_string());
        Some(result)
    }

    /// Whether the engine adds up `FLOAT` values as `DOUBLE`. PostgreSQL's `sum(real)` is `real`.
    fn sums_floats_as_double(&self) -> bool {
        matches!(
            self.catalog.dialect(),
            SqlDialect::MySQL | SqlDialect::SQLite | SqlDialect::MsSql
        ) || self.catalog.engine() == Some("duckdb")
    }

    /// The result of `+`, `-`, `*`, `%` or `DIV`, widened to the wider operand (#121). MySQL
    /// computes integers as `BIGINT`, `UNSIGNED` when `unsigned`.
    fn arithmetic(&self, left: &TypeInfo, right: &TypeInfo, unsigned: bool) -> TypeInfo {
        if self.catalog.dialect() != SqlDialect::MySQL {
            return widen_type_info(left, right);
        }
        let (left, right) = (mysql_operand(left), mysql_operand(right));
        let widened = widen_type_info(&left, &right);
        if !is_integer(&widened.neutral_type) {
            if widened.neutral_type == "decimal" && is_integral(&left) && is_integral(&right) {
                return mysql_integer_decimal(widened.nullable);
            }
            return widened;
        }
        if unsigned {
            return mysql_unsigned(widened.nullable);
        }
        let mut ti = self.widen_mysql_integer(widened);
        // A string or placeholder operand can make the server compute something else.
        if is_integer(&left.neutral_type) && is_integer(&right.neutral_type) {
            ti.sql_type = Some(MYSQL_ANY_WIDTH.to_string());
        }
        ti
    }

    /// `-x` or `abs(x)`, which is `unsigned` for `abs` of an unsigned value.
    fn unary_arithmetic(&self, ti: TypeInfo, unsigned: bool) -> TypeInfo {
        if self.catalog.dialect() != SqlDialect::MySQL {
            return ti;
        }
        self.arithmetic(&ti, &ti, unsigned)
    }

    /// MySQL, MariaDB and SQLite give NULL, not an error, for a zero divisor.
    fn nullable_by_zero(&self, mut ti: TypeInfo, divisor: &Expr) -> TypeInfo {
        ti.nullable |=
            matches!(self.catalog.dialect(), SqlDialect::MySQL | SqlDialect::SQLite) && !is_nonzero_literal(divisor);
        ti
    }

    fn infer_mysql_mod_type(&mut self, func: &ast::Function, scope: &Scope) -> TypeInfo {
        let args = self.get_function_args(func);
        let [dividend, divisor] = args.as_slice() else {
            return TypeInfo::new(UNRESOLVED_EXPR_MARKER, true);
        };
        let left = self.infer_expr_type(dividend, scope);
        let right = self.infer_expr_type(divisor, scope);
        let ti = self.arithmetic(&left, &right, is_unsigned(&left));
        self.nullable_by_zero(ti, divisor)
    }

    /// MySQL's `IF(condition, then, otherwise)` and SQLite's `iif`, whose `otherwise` may be
    /// left out.
    fn infer_if_type(&mut self, func: &ast::Function, scope: &Scope) -> TypeInfo {
        let args = self.get_function_args(func);
        let null = Expr::Value(ast::Value::Null.with_empty_span());
        let (condition, then, otherwise) = match args.as_slice() {
            [condition, then, otherwise] => (condition, then, otherwise),
            [condition, then] if self.catalog.dialect() == SqlDialect::SQLite => (condition, then, &null),
            _ => return TypeInfo::new(UNRESOLVED_EXPR_MARKER, true),
        };
        let placeholder = |analyzer: &mut Self, expr: &Expr| match expr {
            Expr::Value(vws) => {
                value_is_placeholder(vws).and_then(|p| analyzer.resolve_placeholder_position(p, vws.span))
            }
            _ => None,
        };
        let _ = self.infer_expr_type(condition, scope);
        if let Some(position) = placeholder(self, condition) {
            self.register_param(
                position,
                Some("flag".to_string()),
                Some("bool".to_string()),
                false,
                None,
            );
        }
        let first = self.infer_expr_type(then, scope);
        let second = self.infer_expr_type(otherwise, scope);
        let result = widen_neutral_type(&first.neutral_type, &second.neutral_type);
        let nullable = first.nullable || second.nullable;
        let choice = self.mysql_integer_choice(&[first, second]);
        let param_type = choice.as_ref().map_or(result.as_str(), TypeInfo::param_neutral_type);
        for (branch, other) in [(then, otherwise), (otherwise, then)] {
            if let Some(position) = placeholder(self, branch) {
                let neutral = (param_type != "unknown").then(|| param_type.to_string());
                self.register_param(position, expr_name(other), neutral, false, None);
            }
        }
        choice.unwrap_or_else(|| TypeInfo::new(result, nullable))
    }

    pub(super) fn infer_expr_type(&mut self, expr: &Expr, scope: &Scope) -> TypeInfo {
        let mut ti = self.infer_expr_kind_type(expr, scope);
        ti.database_not_null &= matches!(
            expr,
            Expr::Identifier(_) | Expr::CompoundIdentifier(_) | Expr::Nested(_)
        );
        ti
    }

    fn infer_expr_kind_type(&mut self, expr: &Expr, scope: &Scope) -> TypeInfo {
        match expr {
            Expr::Identifier(ident) => {
                let col_name = if ident.quote_style.is_some() {
                    ident.value.clone()
                } else {
                    ident.value.to_lowercase()
                };
                let errors = self.column_errors.borrow().len();
                let ti = self.resolve_column_in_scope(&col_name, None, scope);
                if self.non_columns.contains(&ident.span) {
                    self.column_errors.borrow_mut().truncate(errors);
                }
                ti
            }

            Expr::CompoundIdentifier(parts) => {
                if parts.len() == 2 {
                    let qualifier = parts[0].value.to_lowercase();
                    let col_name = quoted_sql_name(&parts[1]);
                    self.resolve_column_in_scope(&col_name, Some(&qualifier), scope)
                } else if parts.len() >= 3 {
                    let qualifier = parts[parts.len() - 2].value.to_lowercase();
                    let col_name = quoted_sql_name(&parts[parts.len() - 1]);
                    self.resolve_column_in_scope(&col_name, Some(&qualifier), scope)
                } else {
                    // Unreachable via `Parser::parse_sql` -- sqlparser never emits a
                    // zero/one-part `CompoundIdentifier` -- but a marker here still
                    // beats a bare "unknown" reaching codegen unexplained if some
                    // future AST change makes it reachable (#223).
                    TypeInfo::new(UNRESOLVED_EXPR_MARKER, true)
                }
            }

            Expr::Value(vws) => {
                if let ast::Value::Number(text, _) = &vws.value {
                    // A fractional or exponent literal is not an integer --
                    // see #122. `literal_number_neutral_type` decides
                    // between int64/decimal/float64 from the literal's raw
                    // text.
                    let mut literal = TypeInfo::new(literal_number_neutral_type(text), false);
                    let fits_int = literal.neutral_type == "int32";
                    // MariaDB types a literal `INT` wherever it is read.
                    if self.catalog.engine() != Some("mariadb") && is_integer(&literal.neutral_type) {
                        literal = self.widen_mysql_integer(literal);
                        if fits_int && self.catalog.dialect() == SqlDialect::MySQL {
                            literal.sql_type = Some(MYSQL_ANY_WIDTH.to_string());
                        }
                    }
                    literal
                } else if value_is_string(vws) {
                    // A string literal is non-nullable everywhere except
                    // Oracle's `''`, which the engine stores as NULL --
                    // see `value_is_null_in_dialect`.
                    TypeInfo::new("string", value_is_null_in_dialect(vws, self.catalog.dialect()))
                } else if value_is_boolean(vws) {
                    TypeInfo::new("bool", false)
                } else if value_is_null(vws) {
                    // ~keep A literal `NULL` reached bare (no `CAST`, comparison, or
                    // other typed context around it) has nothing to infer a type from.
                    // `untyped_literal()` marks that so `analyze()` can reject it as a
                    // user error instead of letting `neutral_type: "unknown"` reach
                    // codegen (GH #170's residual half).
                    TypeInfo::untyped_literal()
                } else if let Some(p) = value_is_placeholder(vws) {
                    // ~keep `parse_placeholder` alone only resolves `$N`; a bare MySQL `?`
                    // parses to `None` and was silently dropped here whenever this was
                    // the only place a placeholder was reached (e.g. `age + ?` or a
                    // top-level `SELECT ?`), undercounting the query's parameters
                    // (#170). `resolve_placeholder_position` handles both: it parses
                    // `$N` exactly as before and, for `?`, assigns (and memoizes by
                    // span) the next positional slot.
                    let position = self.resolve_placeholder_position(p, vws.span);
                    if let Some(pos) = position {
                        self.register_param(pos, None, None, false, None);
                    }
                    // A `-- @type $N = <type>` declaration is the type this
                    // placeholder was given, so the projected column has one.
                    // Nullable like the `$N::<type>` cast it stands in for.
                    if let Some(declared) = position.and_then(|pos| self.param_type_overrides.get(&pos)) {
                        return TypeInfo::new(declared.clone(), true);
                    }
                    // ~keep Same "nothing to infer a type from" shape as the NULL arm
                    // above -- a bare placeholder reached with no CAST/comparison/
                    // COALESCE context. See `TypeInfo::untyped_literal`.
                    TypeInfo::untyped_literal()
                } else {
                    TypeInfo::new("string", false)
                }
            }

            Expr::Cast {
                expr: inner,
                data_type,
                kind,
                ..
            } => {
                let inner_ti = self.infer_expr_type(inner, scope);
                let neutral = datatype_to_neutral(data_type, self.catalog);
                self.collect_param_type_from_cast(inner, &neutral);
                // TRY_CAST/SAFE_CAST return NULL on a conversion failure
                // instead of erroring -- that is the entire point of the
                // syntax -- so the result is nullable even when the
                // operand is proven non-null (#120).
                let nullable = match kind {
                    ast::CastKind::TryCast | ast::CastKind::SafeCast => true,
                    ast::CastKind::Cast | ast::CastKind::DoubleColon => inner_ti.nullable,
                };
                let mut cast = TypeInfo::new(neutral, nullable).with_declared_type(data_type.to_string());
                // Keeps the identifier type visible to codegen, which rejects what its driver cannot read.
                if self.catalog.dialect() == SqlDialect::PostgreSQL {
                    cast.sql_type = internal_value_type(&data_type.to_string());
                }
                if self.catalog.dialect() == SqlDialect::MySQL
                    && matches!(data_type, ast::DataType::Unsigned | ast::DataType::UnsignedInteger)
                {
                    cast.sql_type = Some("bigint unsigned".to_string());
                }
                cast
            }

            Expr::Function(func) => self.infer_function_type(func, scope),

            Expr::BinaryOp { left, op, right } => {
                let left_ti = self.infer_expr_type(left, scope);
                let right_ti = self.infer_expr_type(right, scope);

                match op {
                    BinaryOperator::StringConcat => TypeInfo::new("string", left_ti.nullable || right_ti.nullable),
                    BinaryOperator::Plus | BinaryOperator::Minus | BinaryOperator::Multiply => {
                        let unsigned = is_unsigned(&left_ti) || is_unsigned(&right_ti);
                        self.arithmetic(&left_ti, &right_ti, unsigned)
                    }
                    // The result of MySQL's `%` takes the dividend's signedness.
                    BinaryOperator::Modulo => {
                        let ti = self.arithmetic(&left_ti, &right_ti, is_unsigned(&left_ti));
                        self.nullable_by_zero(ti, right)
                    }
                    BinaryOperator::Divide => {
                        let mysql = self.catalog.dialect() == SqlDialect::MySQL;
                        let mut widened = if mysql {
                            widen_type_info(&mysql_operand(&left_ti), &mysql_operand(&right_ti))
                        } else {
                            widen_type_info(&left_ti, &right_ti)
                        };
                        if mysql && is_integer(&widened.neutral_type) {
                            widened.neutral_type = "decimal".to_string();
                        }
                        self.nullable_by_zero(widened, right)
                    }
                    BinaryOperator::MyIntegerDivide => {
                        let unsigned = is_unsigned(&left_ti) || is_unsigned(&right_ti);
                        let mut ti = self.arithmetic(&left_ti, &right_ti, unsigned);
                        // `DIV` is an integer whatever the operands are.
                        if self.catalog.dialect() == SqlDialect::MySQL && !is_integer(&ti.neutral_type) {
                            ti = if unsigned {
                                mysql_unsigned(ti.nullable)
                            } else {
                                let mut integer = TypeInfo::new("int64", ti.nullable);
                                integer.sql_type = Some(MYSQL_ANY_WIDTH.to_string());
                                integer
                            };
                        }
                        self.nullable_by_zero(ti, right)
                    }
                    BinaryOperator::BitwiseAnd
                    | BinaryOperator::BitwiseOr
                    | BinaryOperator::BitwiseXor
                    | BinaryOperator::PGBitwiseShiftLeft
                    | BinaryOperator::PGBitwiseShiftRight
                        if self.catalog.dialect() == SqlDialect::MySQL
                            && left_ti.neutral_type != "bytes"
                            && right_ti.neutral_type != "bytes" =>
                    {
                        mysql_unsigned(left_ti.nullable || right_ti.nullable)
                    }
                    BinaryOperator::Eq
                    | BinaryOperator::NotEq
                    | BinaryOperator::Lt
                    | BinaryOperator::LtEq
                    | BinaryOperator::Gt
                    | BinaryOperator::GtEq
                    | BinaryOperator::And
                    | BinaryOperator::Or
                    | BinaryOperator::PGRegexMatch
                    | BinaryOperator::PGRegexIMatch
                    | BinaryOperator::PGRegexNotMatch
                    | BinaryOperator::PGRegexNotIMatch
                    // jsonb key-existence, containment and jsonpath/text-search
                    // match operators are predicates wherever they appear (#394).
                    // The parser only produces these for PostgreSQL and Generic.
                    | BinaryOperator::Question
                    | BinaryOperator::QuestionPipe
                    | BinaryOperator::QuestionAnd
                    | BinaryOperator::AtArrow
                    | BinaryOperator::ArrowAt
                    | BinaryOperator::AtQuestion
                    | BinaryOperator::AtAt => {
                        self.bind_jsonb_predicate_params(op, (left, &left_ti), (right, &right_ti));
                        // SQL is three-valued: a comparison (or AND/OR) with
                        // a NULL operand yields NULL, not `false` (#119).
                        // `false AND NULL = false` is a stricter true
                        // semantics this deliberately doesn't model -- see
                        // the issue's "not worth the complexity" note.
                        TypeInfo::new("bool", left_ti.nullable || right_ti.nullable)
                    }
                    BinaryOperator::Arrow => TypeInfo::new("json", true),
                    BinaryOperator::LongArrow => TypeInfo::new("string", true),
                    BinaryOperator::HashArrow => TypeInfo::new("json", true),
                    BinaryOperator::HashLongArrow => TypeInfo::new("string", true),
                    _ => TypeInfo::new(left_ti.neutral_type, left_ti.nullable || right_ti.nullable),
                }
            }

            Expr::UnaryOp { op, expr: inner } => {
                let ti = self.infer_expr_type(inner, scope);
                match op {
                    UnaryOperator::Not => TypeInfo::new("bool", ti.nullable),
                    // Negating an unsigned value gives a signed one.
                    UnaryOperator::Minus => self.unary_arithmetic(ti, false),
                    UnaryOperator::Plus => ti,
                    UnaryOperator::BitwiseNot
                        if self.catalog.dialect() == SqlDialect::MySQL && ti.neutral_type != "bytes" =>
                    {
                        mysql_unsigned(ti.nullable)
                    }
                    // Square root, absolute value, factorial and the like
                    // change the type, so the operand's declared type no
                    // longer describes the result.
                    _ => ti.computed(),
                }
            }

            Expr::Nested(inner) => self.infer_expr_type(inner, scope),

            Expr::IsNull(_) | Expr::IsNotNull(_) => TypeInfo::new("bool", false),

            // The null-safe comparisons never yield NULL.
            Expr::IsDistinctFrom(..) | Expr::IsNotDistinctFrom(..) => TypeInfo::new("bool", false),

            Expr::IsTrue(_)
            | Expr::IsFalse(_)
            | Expr::IsNotTrue(_)
            | Expr::IsNotFalse(_)
            | Expr::IsUnknown(_)
            | Expr::IsNotUnknown(_) => TypeInfo::new("bool", false),

            Expr::In {
                expr: col_expr,
                target: InTarget::List(list),
                ..
            } => {
                let col_ti = self.infer_expr_type(col_expr, scope);
                self.bind_in_list_params(col_expr, &col_ti, list);
                // `NULL IN (1, 2)` is NULL, not false (#119).
                TypeInfo::new("bool", col_ti.nullable)
            }

            Expr::In {
                expr: col_expr,
                target: InTarget::Subquery(_),
                ..
            } => {
                let col_ti = self.infer_expr_type(col_expr, scope);
                TypeInfo::new("bool", col_ti.nullable)
            }

            Expr::Between {
                expr: col_expr,
                low,
                high,
                ..
            } => {
                let col_ti = self.infer_expr_type(col_expr, scope);
                self.bind_between_params(&col_ti, low, high);
                let low_ti = self.infer_expr_type(low, scope);
                let high_ti = self.infer_expr_type(high, scope);
                // `NULL BETWEEN 1 AND 5` is NULL, not false (#119).
                TypeInfo::new("bool", col_ti.nullable || low_ti.nullable || high_ti.nullable)
            }

            Expr::Like {
                expr: col_expr,
                pattern,
                ..
            }
            | Expr::ILike {
                expr: col_expr,
                pattern,
                ..
            } => {
                let col_ti = self.infer_expr_type(col_expr, scope);
                self.collect_named_param(pattern, Some("string"), expr_name(col_expr).as_deref(), false);
                let pattern_ti = self.infer_expr_type(pattern, scope);
                // `NULL LIKE 'A%'` is NULL, not false (#119, #163).
                TypeInfo::new("bool", col_ti.nullable || pattern_ti.nullable)
            }

            // MySQL `RLIKE` and `SIMILAR TO` are boolean like the other pattern
            // matches, NULL when either operand is. Their pattern placeholders
            // are bound by `collect_pattern_operand_params`.
            Expr::RLike {
                expr: left, pattern, ..
            }
            | Expr::SimilarTo {
                expr: left, pattern, ..
            } => {
                let left_ti = self.infer_expr_type(left, scope);
                let pattern_ti = self.infer_expr_type(pattern, scope);
                TypeInfo::new("bool", left_ti.nullable || pattern_ti.nullable)
            }

            Expr::Case {
                operand,
                conditions,
                else_result,
                ..
            } => {
                // Simple CASE (`CASE operand WHEN x THEN ...`) puts the
                // compared value in `condition`, not a boolean -- unlike
                // searched CASE (`CASE WHEN cond THEN ...`), where
                // `condition` really is boolean. A placeholder in
                // `condition` must be typed against the operand, not `bool`
                // (#125).
                let operand_ti = operand.as_ref().map(|op| self.infer_expr_type(op, scope));

                let mut result_type = "unknown".to_string();
                let mut any_nullable = false;
                let mut arm_types = Vec::with_capacity(conditions.len() + 1);

                for case_when in conditions {
                    let _ = self.infer_expr_type(&case_when.condition, scope);
                    if let Expr::Value(vws) = &case_when.condition
                        && let Some(p) = value_is_placeholder(vws)
                        && let Some(pos) = self.resolve_placeholder_position(p, vws.span)
                    {
                        match &operand_ti {
                            Some(op_ti) => {
                                self.note_param_sql_type(&case_when.condition, op_ti.sql_type.as_deref());
                                let name = operand.as_ref().and_then(|op| expr_name(op));
                                let neutral = op_ti.param_neutral_type().to_string();
                                self.register_param(pos, name, Some(neutral), false, None);
                            }
                            None => {
                                self.register_param(
                                    pos,
                                    Some("flag".to_string()),
                                    Some("bool".to_string()),
                                    false,
                                    None,
                                );
                            }
                        }
                    }

                    let ti = self.infer_expr_type(&case_when.result, scope);
                    // Widen across every arm instead of keeping only the
                    // first non-unknown one (#121).
                    result_type = widen_neutral_type(&result_type, &ti.neutral_type);
                    let guarded = is_not_null_guard(&case_when.condition, &case_when.result, scope);
                    if ti.nullable && !guarded {
                        any_nullable = true;
                    }
                    arm_types.push(ti);
                }

                if let Some(else_expr) = else_result {
                    let ti = self.infer_expr_type(else_expr, scope);
                    result_type = widen_neutral_type(&result_type, &ti.neutral_type);
                    if ti.nullable {
                        any_nullable = true;
                    }
                    arm_types.push(ti);
                } else {
                    any_nullable = true;
                }

                let mut result = self.mysql_integer_choice(&arm_types).unwrap_or_else(|| {
                    TypeInfo::new(result_type, false).with_sql_type(shared_internal_type(&arm_types))
                });
                result.nullable = any_nullable;
                result
            }

            Expr::Subquery(query) => {
                // Analyzed against the enclosing scope, so a correlated column
                // resolves and its placeholders are typed; a repeat visit
                // re-registers the same positions, which merge.
                let cols = self.analyze_subquery_recording(query, scope);
                if let Some(first) = cols.first() {
                    // A scalar subquery evaluates to SQL NULL when it matches
                    // zero rows, regardless of the projected column's own
                    // nullability — unless the query is guaranteed to return
                    // exactly one row (an ungrouped aggregate), in which case
                    // the aggregate's own nullability (already correct per
                    // function) is what determines the result.
                    let nullable = if is_single_row_aggregate_query(query) {
                        first.nullable
                    } else {
                        true
                    };
                    let mut ti = TypeInfo::new(first.neutral_type.clone(), nullable)
                        .with_sql_type(internal_value_type(&first.sql_type));
                    if first.sql_type.ends_with(" unsigned") || first.sql_type == MYSQL_INTEGER_DECIMAL {
                        ti.sql_type = Some(first.sql_type.clone());
                    }
                    return ti;
                }
                // The inner query failed to analyze (its error is recorded and
                // returned by `analyze()`) or produced no columns -- either way
                // there is nothing to give this scalar subquery a type, so mark
                // it rather than surface a bare "unknown".
                TypeInfo::new(UNRESOLVED_EXPR_MARKER, true)
            }

            Expr::Exists { .. } => TypeInfo::new("bool", false),

            // `ALL` needs the same array registration as `ANY`, cast operands
            // (`$1::text[]`) included; without it the placeholder never reached
            // the signature while the emitted SQL still referenced it (#295).
            Expr::AnyOp { left, right, .. } | Expr::AllOp { left, right, .. } => {
                self.bind_quantified_param(left, right, scope);
                TypeInfo::new("bool", false)
            }

            Expr::Array(arr) => {
                if let Some(first) = arr.elem.first() {
                    let ti = self.infer_expr_type(first, scope);
                    let sql_type = array_of_internal(&ti);
                    TypeInfo::new(format!("array<{}>", ti.neutral_type), false).with_sql_type(sql_type)
                } else {
                    TypeInfo::new("array<unknown>", false)
                }
            }

            Expr::Tuple(exprs) => {
                // A single-element tuple is just a parenthesized expression;
                // its type is that element's type. A real row constructor
                // (`ROW(a, b, ...)`, zero or more than one element) has no
                // single neutral type today -- taking the first field's type
                // and silently dropping the rest produced a confidently wrong
                // answer (e.g. `array_agg(ROW(o.id, o.total))` inferring
                // `array<int32>`, see #117). The marker turns that into an
                // actionable `UNRESOLVED_TYPE` error at analyze time instead
                // of a bare "unknown" reaching codegen as `INTERNAL_ERROR`
                // (#223).
                match exprs.as_slice() {
                    [only] => self.infer_expr_type(only, scope),
                    _ => {
                        for e in exprs {
                            let _ = self.infer_expr_type(e, scope);
                        }
                        TypeInfo::new(UNTYPEABLE_ROW_MARKER, true)
                    }
                }
            }

            Expr::Extract { expr, .. } => {
                let ti = self.infer_expr_type(expr, scope);
                // Dialect-dependent: PostgreSQL 14+ returns `numeric`,
                // MySQL returns an integer -- see #123.
                TypeInfo::new(extract_result_type(self.catalog.dialect()), ti.nullable)
            }

            Expr::Substring { expr, .. } => {
                let ti = self.infer_expr_type(expr, scope);
                TypeInfo::new("string", ti.nullable)
            }

            Expr::Trim { expr, .. } => {
                let ti = self.infer_expr_type(expr, scope);
                TypeInfo::new("string", ti.nullable)
            }

            Expr::Position {
                expr: needle,
                r#in: haystack,
            } => {
                let needle_ti = self.infer_expr_type(needle, scope);
                let haystack_ti = self.infer_expr_type(haystack, scope);
                // Neither operand was inspected before -- see #120.
                TypeInfo::new("int32", needle_ti.nullable || haystack_ti.nullable)
            }

            Expr::AtTimeZone { timestamp, .. } => {
                let ti = self.infer_expr_type(timestamp, scope);
                if ti.neutral_type == "datetime_tz" {
                    TypeInfo::new("datetime", ti.nullable)
                } else {
                    TypeInfo::new("datetime_tz", ti.nullable)
                }
            }

            Expr::TypedString(ts) => {
                let neutral = datatype_to_neutral(&ts.data_type, self.catalog);
                TypeInfo::new(neutral, false)
            }

            Expr::Interval { .. } => TypeInfo::new("interval", false),

            Expr::CompoundFieldAccess { root, access_chain } => {
                let root_ti = self.infer_expr_type(root, scope);
                if let Some(comp_name) = root_ti.neutral_type.strip_prefix("composite::")
                    && let Some(comp) = self.catalog.get_composite(comp_name)
                    && let Some(last) = access_chain.last()
                    && let ast::AccessExpr::Dot(Expr::Identifier(ident)) = last
                {
                    let field_name = ident.value.to_lowercase();
                    if let Some(field) = comp.fields.iter().find(|f| f.name == field_name) {
                        let neutral = sql_type_to_neutral(&field.sql_type, self.catalog);
                        return TypeInfo::new(neutral, true);
                    }
                }
                // Either `root` isn't a known composite, or the field name
                // doesn't exist on it -- nothing here can be given a type.
                TypeInfo::new(UNRESOLVED_EXPR_MARKER, true)
            }

            Expr::Ceil { expr: inner, .. } | Expr::Floor { expr: inner, .. } => {
                let ti = self.infer_expr_type(inner, scope);
                if is_integer_decimal(&ti) {
                    return mysql_integer_decimal(ti.nullable);
                }
                TypeInfo::new(ti.neutral_type, ti.nullable)
            }

            // No dedicated inference arm for this expression shape.
            _ => TypeInfo::new(UNRESOLVED_EXPR_MARKER, true),
        }
    }

    /// Whether the engine matches column names whatever their case, quoted or not.
    pub(super) fn folds_column_case(&self) -> bool {
        matches!(
            self.catalog.dialect(),
            SqlDialect::MySQL | SqlDialect::SQLite | SqlDialect::MsSql
        ) || self.catalog.engine() == Some("duckdb")
    }

    /// Resolve a column against `scope`, then against the enclosing queries'
    /// scopes (innermost first) when `scope` does not have it, so a local
    /// column always wins over an outer one. Within a scope each source is
    /// searched on its own, declared columns before implicit ones, so a bare
    /// name that one source declares and another provides implicitly is
    /// ambiguous.
    pub(super) fn resolve_column_in_scope(&self, col_name: &str, qualifier: Option<&str>, scope: &Scope) -> TypeInfo {
        let fold_case = self.folds_column_case();
        for candidate in std::iter::once(scope).chain(self.outer_scopes.iter().rev()) {
            if let Some(found) = find_column_in_sources(col_name, qualifier, candidate, fold_case) {
                if column_resolution_error(&found.neutral_type).is_some() {
                    self.column_errors.borrow_mut().push(found.neutral_type.clone());
                }
                return found;
            }
            if scope_claims_name(candidate, qualifier) {
                break;
            }
        }
        // ~keep Nothing in scope has the column -- including a scope with no typed
        // columns at all (no FROM clause, or only FROM-clause functions scythe
        // cannot type). It is a user error either way, reported as PostgreSQL
        // does (`column "x" does not exist`), not as the generic #223 marker
        // "scythe could not determine a type for this expression".
        if qualifier.is_none()
            && let Some((_, alias_type)) = self
                .visible_aliases
                .iter()
                .find(|(alias, _)| names_match(self.catalog.dialect(), alias, col_name))
        {
            return alias_type.clone();
        }
        let marker = format!("{UNKNOWN_COLUMN_MARKER}{col_name}");
        // PostgreSQL reads a bare relation name that is no column as that
        // relation's whole-row value (`to_jsonb(users)`).
        let whole_row = qualifier.is_none()
            && self.catalog.dialect() == SqlDialect::PostgreSQL
            && std::iter::once(scope)
                .chain(&self.outer_scopes)
                .flat_map(|candidate| &candidate.sources)
                .any(|source| source.alias == col_name);
        if !whole_row && !self.may_not_be_a_column(col_name, qualifier, scope) {
            self.column_errors.borrow_mut().push(marker.clone());
        }
        TypeInfo::new(marker, true)
    }

    /// Whether an unresolved name may still be valid: a pseudo-column, a
    /// column of a `FROM` function, or a field of a struct column.
    fn may_not_be_a_column(&self, col_name: &str, qualifier: Option<&str>, scope: &Scope) -> bool {
        let struct_access = self.catalog.engine() == Some("duckdb") || self.catalog.dialect() == SqlDialect::Snowflake;
        is_pseudo_column(self.catalog, qualifier, col_name)
            || std::iter::once(scope)
                .chain(&self.outer_scopes)
                .flat_map(|candidate| &candidate.sources)
                .any(|source| {
                    (source.from_function && qualifier.is_none_or(|qual| source.alias == qual))
                        || (struct_access && source.columns.iter().any(|c| Some(c.name.as_str()) == qualifier))
                })
    }

    pub(super) fn infer_function_type(&mut self, func: &ast::Function, scope: &Scope) -> TypeInfo {
        let qualified_name = object_name_to_string(&func.name).to_lowercase();
        // The built-in arms below match the unqualified name, so `pg_catalog.lower` types like `lower`.
        let func_name = builtin_function_name(&qualified_name).to_string();
        let is_window = func.over.is_some();

        let first_arg_ti = self.get_first_arg_type(func, scope);
        let first_arg_nullable = first_arg_ti.as_ref().map(|ti| ti.nullable).unwrap_or(true);

        match func_name.as_str() {
            "count" => TypeInfo::new("int64", false),
            "sum" => {
                // See `sum_result_type` for the engine semantics this mirrors.
                let mysql = self.catalog.dialect() == SqlDialect::MySQL;
                let nullable = !is_window || aggregates_no_value(func, first_arg_nullable);
                // MySQL sums every exact value, `BOOLEAN` included, as `DECIMAL`.
                if mysql && first_arg_ti.as_ref().is_some_and(is_integral) {
                    return mysql_integer_decimal(nullable);
                }
                let base_type = first_arg_ti
                    .as_ref()
                    .map(|ti| match ti.neutral_type.as_str() {
                        "float32" if self.sums_floats_as_double() => "float64".to_string(),
                        neutral => sum_result_type(neutral),
                    })
                    .unwrap_or_else(|| "int64".to_string());
                TypeInfo::new(base_type, nullable)
            }
            "avg" => {
                // See `avg_result_type` for the engine semantics this mirrors.
                let base_type = first_arg_ti
                    .as_ref()
                    .map(|ti| avg_result_type(&ti.neutral_type))
                    .unwrap_or_else(|| "decimal".to_string());
                TypeInfo::new(base_type, !is_window || aggregates_no_value(func, first_arg_nullable))
            }
            "min" | "max" => {
                let base_type = first_arg_ti
                    .as_ref()
                    .map(|ti| ti.neutral_type.clone())
                    .unwrap_or_else(|| "unknown".to_string());
                let internal = first_arg_ti.as_ref().and_then(internal_type_of);
                let mut ti = TypeInfo::new(base_type, !is_window || aggregates_no_value(func, first_arg_nullable))
                    .with_sql_type(internal);
                // A `TINYINT` keeps its name too: a driver reads it as an 8-bit integer.
                if let Some(argument) = first_arg_ti.filter(|argument| {
                    is_unsigned(argument)
                        || is_integer_decimal(argument)
                        || self.catalog.dialect() == SqlDialect::MySQL
                            && argument.sql_type.as_deref() == Some("tinyint")
                }) {
                    ti.sql_type = argument.sql_type;
                }
                ti
            }
            "string_agg" | "array_agg" => {
                let base_type = if func_name == "string_agg" {
                    "string".to_string()
                } else {
                    let inner = first_arg_ti
                        .as_ref()
                        .map(|ti| ti.neutral_type.clone())
                        .unwrap_or_else(|| "unknown".to_string());
                    format!("array<{}>", inner)
                };
                let sql_type = match func_name.as_str() {
                    "array_agg" => first_arg_ti.as_ref().and_then(array_of_internal),
                    _ => None,
                };
                TypeInfo::new(base_type, true).with_sql_type(sql_type)
            }
            "bool_and" | "bool_or" | "every" => TypeInfo::new("bool", true),
            // ~keep `jsonb_agg` is `json_agg` with a different storage type, not a
            // different shape: both aggregate one JSON object per row into a
            // JSON array, and `sql_type_to_neutral` already collapses
            // `json`/`jsonb` onto the same neutral `json`. Splitting them here
            // would mean `jsonb_agg(o.*)` — the form most PostgreSQL code
            // actually writes — silently losing the nested struct that
            // `json_agg(o.*)` gets.
            "json_agg" | "jsonb_agg" => self
                .infer_nested_aggregate_type(func, scope, WrapArray::Yes)
                .unwrap_or_else(|| TypeInfo::new("json", true)),
            // ~keep `json_object_agg(k, v)` deliberately does NOT get nested-struct
            // inference, unlike its `json_agg` neighbour above. It builds a
            // JSON *object keyed by the runtime values of its first argument*
            // (`json_object_agg(o.id, o.status)` over one row yields
            // `{"1": "shipped"}`), so the result has no fixed field set to
            // synthesize a struct from — the keys are data, not schema. The
            // `json_nested<...>` container can only express "array of T" or
            // "single T" anyway (see `nested_struct_shape` in scythe-codegen),
            // and there is no map shape to put a row type into. A flat `json`
            // is the honest answer.
            //
            // Nullability is `true` for all four: an aggregate over zero rows
            // returns SQL NULL, not `[]`/`{}` (verified against PostgreSQL 16;
            // only `count` is exempt — see `is_aggregate_function_name`).
            "json_object_agg" | "jsonb_object_agg" => TypeInfo::new("json", true),
            "row_to_json" => self
                .infer_nested_aggregate_type(func, scope, WrapArray::No)
                .unwrap_or_else(|| {
                    TypeInfo::new(format!("{UNKNOWN_FUNCTION_MARKER}{qualified_name}"), first_arg_nullable)
                }),

            "if" if self.catalog.dialect() == SqlDialect::MySQL => self.infer_if_type(func, scope),
            "iif" if self.catalog.dialect() == SqlDialect::SQLite => self.infer_if_type(func, scope),
            name if name == "coalesce"
                || (name == "ifnull" && matches!(self.catalog.dialect(), SqlDialect::MySQL | SqlDialect::SQLite)) =>
            {
                let args = self.get_function_args(func);
                let mut result_type = "unknown".to_string();
                let mut any_non_nullable = false;
                let mut coalesce_name: Option<String> = None;
                let mut arg_types = Vec::with_capacity(args.len());

                for arg in &args {
                    let ti = self.infer_expr_type(arg, scope);
                    // Widen across every argument instead of keeping only
                    // the first non-unknown one (#121).
                    result_type = widen_neutral_type(&result_type, &ti.neutral_type);
                    // `is_non_null_literal`, not `is_literal`: on Oracle a
                    // `''` fallback proves nothing, because the engine
                    // returns NULL for it.
                    if !ti.nullable || is_non_null_literal(arg, self.catalog.dialect()) {
                        any_non_nullable = true;
                    }
                    if coalesce_name.is_none()
                        && !matches!(arg, Expr::Value(vws) if value_is_placeholder(vws).is_some())
                    {
                        coalesce_name = expr_name(arg);
                    }
                    arg_types.push(ti);
                }
                self.report_invalid_coalesce_literals(&args, &arg_types);
                if let Some(sql_type) = arg_types.iter().find_map(|ti| ti.sql_type.clone()) {
                    for arg in &args {
                        self.note_param_sql_type(arg, Some(&sql_type));
                    }
                }

                let choice = self.mysql_integer_choice(&arg_types);
                let widened = choice
                    .as_ref()
                    .map_or(result_type.as_str(), TypeInfo::param_neutral_type);
                for arg in &args {
                    if let Expr::Value(vws) = arg
                        && let Some(p) = value_is_placeholder(vws)
                        && let Some(pos) = self.resolve_placeholder_position(p, vws.span)
                    {
                        let param_type = (widened != "unknown").then(|| widened.to_string());
                        match (param_type, coalesce_literal(&args)) {
                            (Some(neutral), Some(literal)) => {
                                let evidence = LiteralEvidence::new(p, literal);
                                self.register_literal_typed_param(pos, coalesce_name.clone(), neutral, true, evidence);
                            }
                            (neutral, _) => self.register_param(pos, coalesce_name.clone(), neutral, true, None),
                        }
                    }
                }

                let mut result = choice.unwrap_or_else(|| {
                    TypeInfo::new(result_type, false).with_sql_type(shared_internal_type(&arg_types))
                });
                result.nullable = !any_non_nullable;
                result
            }

            "nullif" => {
                let ti = first_arg_ti.unwrap_or_else(TypeInfo::unknown);
                if is_integer_decimal(&ti) {
                    return mysql_integer_decimal(true);
                }
                let sql_type = internal_type_of(&ti);
                TypeInfo::new(ti.neutral_type, true).with_sql_type(sql_type)
            }

            // The explicit `ROW(a, b, ...)` row-constructor syntax parses as
            // a plain function call named "row" (sqlparser has no dedicated
            // AST node for it), not as `Expr::Tuple` -- so it needs the same
            // "no single neutral type for more than one field" treatment
            // `Expr::Tuple` gets, for the same reason (#117): silently
            // collapsing to the first field's type produced a confidently
            // wrong answer for e.g. `array_agg(ROW(o.id, o.total))`. The
            // marker turns that into an actionable error instead of a bare
            // "unknown" reaching codegen as `INTERNAL_ERROR` (#223).
            "row" => {
                let args = self.get_function_args(func);
                match args.as_slice() {
                    [only] => self.infer_expr_type(only, scope),
                    _ => {
                        for arg in &args {
                            let _ = self.infer_expr_type(arg, scope);
                        }
                        TypeInfo::new(UNTYPEABLE_ROW_MARKER, true)
                    }
                }
            }

            "upper" | "lower" | "initcap" | "reverse" | "ltrim" | "rtrim" | "btrim" | "lpad" | "rpad" | "repeat"
            | "replace" | "translate" | "left" | "right" | "md5" | "encode" | "decode" | "chr" | "to_hex"
            | "quote_ident" | "quote_literal" | "format" | "regexp_replace" => {
                TypeInfo::new("string", first_arg_nullable)
            }
            "concat" | "concat_ws" => {
                // Dialect-blind before: true on PostgreSQL (`concat`
                // ignores NULL arguments), false on MySQL (any NULL
                // argument makes the whole result NULL) -- see #120.
                let nullable = self.catalog.dialect() == SqlDialect::MySQL && self.any_arg_nullable(func, scope);
                TypeInfo::new("string", nullable)
            }
            "substring" | "substr" => TypeInfo::new("string", first_arg_nullable),
            "length" | "char_length" | "character_length" | "octet_length" | "bit_length" | "strpos" => {
                TypeInfo::new("int32", first_arg_nullable)
            }

            "abs" => {
                let ti = first_arg_ti.unwrap_or_else(TypeInfo::unknown);
                let unsigned = is_unsigned(&ti);
                self.unary_arithmetic(ti, unsigned)
            }
            "sign" => self.widen_mysql_integer(first_arg_ti.unwrap_or_else(TypeInfo::unknown)),
            "ceil" | "ceiling" | "floor" => {
                let ti = first_arg_ti.unwrap_or_else(TypeInfo::unknown);
                if is_integer_decimal(&ti) {
                    return mysql_integer_decimal(ti.nullable);
                }
                TypeInfo::new(ti.neutral_type, ti.nullable)
            }
            "round" | "trunc" if first_arg_ti.as_ref().is_some_and(is_integer_decimal) => {
                mysql_integer_decimal(first_arg_nullable)
            }
            "round" | "trunc" => {
                // `ROUND(double precision)` returns `double precision`, not
                // `numeric`, on PostgreSQL -- only the exact-numeric
                // overload does (#123).
                let input_type = first_arg_ti
                    .as_ref()
                    .map(|ti| ti.neutral_type.as_str())
                    .unwrap_or("decimal");
                TypeInfo::new(round_result_type(input_type), first_arg_nullable)
            }
            // `pi`/`random` take no operand that could be NULL; every other
            // function here previously hardcoded non-null while ignoring
            // `first_arg_nullable`, which was already computed and unused
            // (#120).
            "pi" | "random" => TypeInfo::new("float64", false),
            "power" | "sqrt" | "cbrt" | "log" | "ln" | "exp" | "sin" | "cos" | "tan" | "asin" | "acos" | "atan"
            | "atan2" | "degrees" | "radians" => TypeInfo::new("float64", first_arg_nullable),
            "mod" if self.catalog.dialect() == SqlDialect::MySQL => self.infer_mysql_mod_type(func, scope),
            "mod" => first_arg_ti.map_or_else(|| TypeInfo::new("int32", false), TypeInfo::computed),
            "div" => TypeInfo::new("int64", first_arg_nullable),
            "greatest" | "least" => {
                let args = self.get_function_args(func);
                let mut result_type = "unknown".to_string();
                // Whether at least one argument is proven non-null. On
                // every dialect except MySQL, GREATEST/LEAST ignore NULLs
                // and only return NULL when *every* argument is NULL, so a
                // single proven-non-null argument guarantees a non-null
                // result -- the same reasoning as COALESCE.
                let mut any_proven_non_null = false;
                let mut any_nullable_arg = false;
                let mut arg_types = Vec::with_capacity(args.len());
                for arg in &args {
                    let ti = self.infer_expr_type(arg, scope);
                    // Widen across every argument instead of taking only
                    // the first one for both type and nullability (#121).
                    result_type = widen_neutral_type(&result_type, &ti.neutral_type);
                    if ti.nullable {
                        any_nullable_arg = true;
                    } else {
                        any_proven_non_null = true;
                    }
                    arg_types.push(ti);
                }
                let nullable = if self.catalog.dialect() == SqlDialect::MySQL {
                    // MySQL: NULL if any argument is NULL.
                    any_nullable_arg
                } else {
                    !any_proven_non_null
                };
                let mut result = self.mysql_integer_choice(&arg_types).unwrap_or_else(|| {
                    TypeInfo::new(result_type, false).with_sql_type(shared_internal_type(&arg_types))
                });
                result.nullable = nullable;
                result
            }

            "now" | "current_timestamp" | "statement_timestamp" | "transaction_timestamp" | "clock_timestamp" => {
                TypeInfo::new("datetime_tz", false)
            }
            // Unlike `current_date`/`localdate` (0-arg, genuinely never
            // null), `date` is a conversion function over an argument that
            // can itself be nullable (#120).
            "current_date" | "localdate" => TypeInfo::new("date", false),
            "date" => TypeInfo::new("date", first_arg_nullable),
            "current_time" | "localtime" => TypeInfo::new("time_tz", false),
            "date_trunc" => {
                let args = self.get_function_args(func);
                if args.len() >= 2 {
                    let ti = self.infer_expr_type(&args[1], scope);
                    TypeInfo::new(ti.neutral_type, ti.nullable)
                } else {
                    TypeInfo::new("datetime_tz", first_arg_nullable)
                }
            }
            // `date_part(text, source)` (the PostgreSQL function, as opposed
            // to the `EXTRACT(field FROM source)` syntax) always returns
            // `double precision`, on every PostgreSQL version -- the
            // PG14+ `numeric` change applies only to `EXTRACT`. A bare
            // `extract(...)` function call (some dialects parse it that way
            // instead of the dedicated `Expr::Extract` node) gets the same
            // dialect-aware answer as the `EXTRACT` syntax (#123).
            "date_part" => TypeInfo::new("float64", first_arg_nullable),
            "extract" => TypeInfo::new(extract_result_type(self.catalog.dialect()), first_arg_nullable),
            "age" => {
                let nullable = self.any_arg_nullable(func, scope);
                TypeInfo::new("interval", nullable)
            }
            "make_date" => TypeInfo::new("date", self.any_arg_nullable(func, scope)),
            "make_time" => TypeInfo::new("time", self.any_arg_nullable(func, scope)),
            "make_timestamp" => TypeInfo::new("datetime", self.any_arg_nullable(func, scope)),
            "make_timestamptz" => TypeInfo::new("datetime_tz", self.any_arg_nullable(func, scope)),
            "make_interval" => {
                self.register_signature_arg_types(func, MAKE_INTERVAL_SIGNATURE);
                TypeInfo::new("interval", self.any_arg_nullable(func, scope))
            }
            "to_timestamp" => TypeInfo::new("datetime_tz", first_arg_nullable),
            "to_date" => TypeInfo::new("date", first_arg_nullable),
            "to_char" => TypeInfo::new("string", first_arg_nullable),

            // PostgreSQL full-text search. `tsvector`/`tsquery` have text
            // input/output representations and the neutral vocabulary has no
            // dedicated spelling for either, so both map to `string`; a
            // backend can still install custom parsers. `ts_rank` is `real`,
            // i.e. `float32`. All are strict, so nullability follows the
            // arguments. These were previously rejected as unknown functions
            // when projected (#300).
            "to_tsvector"
            | "to_tsquery"
            | "plainto_tsquery"
            | "phraseto_tsquery"
            | "websearch_to_tsquery"
            | "setweight" => {
                self.register_function_arg_types(func, &["string", "string"]);
                TypeInfo::new("string", self.any_arg_nullable(func, scope))
            }
            "ts_rank" | "ts_rank_cd" => {
                self.register_function_arg_types(func, &["string", "string"]);
                TypeInfo::new("float32", self.any_arg_nullable(func, scope))
            }

            // PostgreSQL jsonpath. `jsonb_path_query`/`_first` are `SETOF
            // jsonb` / `jsonb`, and `jsonb_path_exists` is `boolean`. A path
            // may match nothing, so the JSON results are nullable regardless
            // of the arguments. `_exists` is strict.
            "jsonb_path_query" | "jsonb_path_query_first" => {
                self.register_function_arg_types(func, &["json", "string"]);
                TypeInfo::new("json", true)
            }
            "jsonb_path_exists" => {
                self.register_function_arg_types(func, &["json", "string"]);
                TypeInfo::new("bool", self.any_arg_nullable(func, scope))
            }

            // `SETOF text` for the `*_text` variants of the JSON array
            // expanders; a JSON `null` element still expands to SQL `NULL`.
            "json_array_elements_text" | "jsonb_array_elements_text" => {
                self.register_function_arg_types(func, &["json"]);
                TypeInfo::new("string", true)
            }

            // Polymorphic: the result column shares the widened type of the
            // first two arguments, exactly like the FROM-side handler in
            // `scope.rs` (#300, #123).
            "generate_series" => {
                let args = self.get_function_args(func);
                let mut result_type = "unknown".to_string();
                for arg in args.iter().take(2) {
                    let ti = self.infer_expr_type(arg, scope);
                    result_type = widen_neutral_type(&result_type, &ti.neutral_type);
                }
                let result_type = if result_type == "unknown" {
                    "int32".to_string()
                } else {
                    result_type
                };
                TypeInfo::new(result_type, false)
            }

            "row_number" | "rank" | "dense_rank" | "cume_dist" | "ntile" | "percent_rank" => {
                TypeInfo::new("int64", false)
            }
            "lag" | "lead" => {
                let ti = first_arg_ti.unwrap_or_else(TypeInfo::unknown);
                let sql_type = internal_type_of(&ti);
                // A three-argument LAG/LEAD returns the third argument (the
                // default) instead of NULL at partition boundaries, so the
                // result is non-null only when both the tracked expression
                // and the default are non-null. With fewer than three
                // arguments the boundary genuinely returns NULL.
                //
                // `IGNORE NULLS` changes which rows the offset counts over
                // and can exhaust the partition even when both operands are
                // non-null, so it forces nullable regardless of arity. See
                // `function_has_null_treatment`.
                let nullable = if function_has_null_treatment(func) {
                    true
                } else {
                    let args = self.get_function_args(func);
                    if args.len() >= 3 {
                        let default_ti = self.infer_expr_type(&args[2], scope);
                        ti.nullable || default_ti.nullable
                    } else {
                        true
                    }
                };
                TypeInfo::new(ti.neutral_type, nullable).with_sql_type(sql_type)
            }
            "first_value" | "last_value" | "nth_value" => {
                let ti = first_arg_ti.unwrap_or_else(TypeInfo::unknown);
                let sql_type = internal_type_of(&ti);
                TypeInfo::new(ti.neutral_type, true).with_sql_type(sql_type)
            }

            // ~keep The `json_build_*` family is `proisstrict = f` in `pg_proc`:
            // `json_build_object('a', NULL)` yields `{"a": null}`, a JSON null
            // *inside* a non-NULL document, so the column itself never goes
            // SQL NULL. That is why these stay unconditionally non-nullable
            // and must not be folded into the `to_json` arm below.
            "json_build_object" | "jsonb_build_object" | "json_build_array" | "jsonb_build_array" => {
                TypeInfo::new("json", false)
            }
            // ~keep `to_json(o.*)` / `to_jsonb(o)` over a whole-row reference is
            // `row_to_json` spelled differently — PostgreSQL 16 returns the
            // identical document for all three — so it gets the same
            // `WrapArray::No` nested single-object inference. `to_json` is not
            // an aggregate, so there is no array to wrap.
            //
            // The fallback is the scalar case (`to_json(o.notes)`), which
            // `row_to_json` cannot express and which is why this arm does not
            // simply share `row_to_json`'s `UNKNOWN_FUNCTION_MARKER` fallback:
            // a scalar conversion really is a plain `json`.
            //
            // Nullability follows the argument rather than being hardcoded
            // `false`: all three are `proisstrict = t` in `pg_proc`, so
            // `to_json(NULL::text)` is SQL NULL, not the JSON document `null`
            // (verified against PostgreSQL 16). The nested path is nullable
            // for the same reason `row_to_json`'s is: on a null-extended row
            // from an outer join the whole-row variable is itself NULL.
            "to_json" | "to_jsonb" => self
                .infer_nested_aggregate_type(func, scope, WrapArray::No)
                .unwrap_or_else(|| TypeInfo::new("json", first_arg_nullable)),
            // ~keep Strict too (`proisstrict = t`), so it belongs with `to_json`
            // rather than with the `json_build_*` family it used to share an
            // arm with: `json_strip_nulls(NULL::json)` is SQL NULL, not the
            // document `null`. It gets no nested inference because it takes a
            // JSON document, not a whole-row reference -- the shape it strips
            // from is whatever its argument already was.
            "json_strip_nulls" | "jsonb_strip_nulls" => TypeInfo::new("json", first_arg_nullable),
            // ~keep `array_to_json` is `proisstrict = t`, so the column is SQL NULL
            // exactly when an argument is -- including the common
            // `array_to_json(array_agg(x))` shape, where the inner aggregate
            // over zero rows is already NULL and carries that through.
            // Nothing else makes it NULL: an empty array converts to the
            // document `[]` and a NULL *element* becomes a JSON `null`
            // inside a non-NULL document (`array_to_json(ARRAY[1,NULL,3])`
            // is `[1,null,3]`).
            //
            // `any_arg_nullable`, not `first_arg_nullable`, because the
            // two-argument `array_to_json(anyarray, boolean)` pretty-print
            // form is strict in the flag too.
            //
            // No nested-struct inference: the argument is an array
            // expression, not the whole-row reference
            // `infer_nested_aggregate_type` needs.
            "array_to_json" => {
                let nullable = self.any_arg_nullable(func, scope);
                TypeInfo::new("json", nullable)
            }
            // ~keep `json_object(text[])` and `json_object(text[], text[])` are both
            // strict, and neither has a second NULL source: an empty array
            // yields the document `{}` and an odd-length one raises
            // `array must have even number of elements` rather than
            // returning NULL.
            "json_object" | "jsonb_object" => {
                let nullable = self.any_arg_nullable(func, scope);
                TypeInfo::new("json", nullable)
            }
            // ~keep Both are strict in *every* argument, not just the document:
            // `jsonb_set('{"a":1}', '{a}', NULL)` and
            // `jsonb_set('{"a":1}', NULL, '1')` are each SQL NULL, so a
            // nullable replacement value or path makes the column nullable.
            "jsonb_set" | "jsonb_insert" => {
                let nullable = self.any_arg_nullable(func, scope);
                TypeInfo::new("json", nullable)
            }
            // ~keep The one JSON function where `proisstrict` is not the whole
            // story in the *other* direction. `jsonb_set_lax` is
            // `proisstrict = f`, yet a NULL target or a NULL path still
            // yields SQL NULL -- only the third argument, the replacement,
            // gets the lenient treatment `null_value_treatment` selects
            // (`use_json_null` embeds `null`, `return_target` returns the
            // document unchanged, `delete_key` drops the key; none of them
            // returns SQL NULL). So nullability comes from the first two
            // arguments alone, and a nullable replacement -- the whole point
            // of reaching for `_lax` over `jsonb_set` -- must not be allowed
            // to infect the column.
            "jsonb_set_lax" => {
                let args = self.get_function_args(func);
                // Fewer than the three mandatory arguments means a malformed
                // call; stay conservative rather than claim non-null.
                let nullable =
                    args.len() < 3 || args.iter().take(2).any(|arg| self.infer_expr_type(arg, scope).nullable);
                TypeInfo::new("json", nullable)
            }
            // ~keep Strict, and no second NULL source: every JSON value has a type
            // name, and the JSON `null` document reports the *string*
            // `'null'`, not SQL NULL. So the column is nullable exactly when
            // the argument is, rather than unconditionally.
            "json_typeof" | "jsonb_typeof" => TypeInfo::new("string", first_arg_nullable),
            // ~keep Strict *and* unconditionally nullable, which is not a
            // contradiction and is why these do not follow the
            // `json_typeof` rule above: a path that does not exist in a
            // perfectly non-NULL document returns SQL NULL
            // (`json_extract_path('{"a":1}', 'b')` is NULL). Path presence
            // is data, not schema, so scythe cannot prove the lookup hits.
            "json_extract_path_text" | "jsonb_extract_path_text" => TypeInfo::new("string", true),
            "json_extract_path" | "jsonb_extract_path" => TypeInfo::new("json", true),
            // ~keep Strict, and a non-NULL argument can only produce a number or
            // an error (`json_array_length('{"a":1}')` raises "cannot get
            // array length of a non-array"), never SQL NULL -- an empty
            // array is `0`. Nullability therefore follows the argument.
            "json_array_length" | "jsonb_array_length" => TypeInfo::new("int32", first_arg_nullable),
            // ~keep Strict, returns `text`; the pretty-printed rendering of a
            // non-NULL document is never SQL NULL.
            "jsonb_pretty" => TypeInfo::new("string", first_arg_nullable),
            // ~keep In FROM position (`FROM json_each(j) AS kv`) these expand into
            // two real columns -- see the `known_functions` match in
            // `scope.rs`, which types `key` as `string` and `value` as
            // `json`/`string`. In *select-list* position
            // (`SELECT json_each(j) FROM t`), PostgreSQL's SRF-in-target-list
            // extension instead yields a single column of the pseudo-type
            // `record` -- an anonymous composite, not a scalar. The neutral
            // type vocabulary can name a *catalog* composite
            // (`composite::{name}`) or a *synthesized* one for
            // `json_agg`/`row_to_json` (`json_nested<...>`, which tells every
            // backend "decode this value as embedded JSON"), but neither fits
            // here: there is no catalog entry to point `composite::` at, and
            // the value on the wire is a native PostgreSQL record, not JSON
            // text, so `json_nested<...>` would tell backends to decode it
            // the wrong way. `string` was worse still -- a silent wrong
            // answer, not merely an imprecise one. A bare `unknown` used to be
            // the fallback here, but it reached codegen unexplained as
            // `INTERNAL_ERROR: unknown neutral type: unknown` on every backend
            // (#223) -- `UNTYPEABLE_RECORD_MARKER` turns it into an analyze-time
            // error that names the function and points at the FROM-clause form
            // that resolves correctly instead (see
            // `testing_data/types/json_jsonb_advanced/06_jsonb_each_from.json`).
            // Same reasoning applies to `json_populate_record`/
            // `jsonb_populate_recordset` and friends just below, another
            // record-shaped result the vocabulary cannot name.
            "json_each" | "jsonb_each" | "json_each_text" | "jsonb_each_text" => {
                TypeInfo::new(format!("{UNTYPEABLE_RECORD_MARKER}{func_name}"), true)
            }
            "json_object_keys" | "jsonb_object_keys" => TypeInfo::new("string", false),
            "json_populate_record"
            | "jsonb_populate_record"
            | "json_populate_recordset"
            | "jsonb_populate_recordset" => TypeInfo::new(format!("{UNTYPEABLE_RECORD_MARKER}{func_name}"), true),
            // ~keep Unlike `json_each`, these are `SETOF json`/`SETOF jsonb` --
            // one scalar JSON value per row, not a record -- so in
            // select-list position (`SELECT json_array_elements(j) FROM t`)
            // the column genuinely is `json`, matching the `value` column
            // FROM position already assigns in `scope.rs`. Previously
            // unhandled here, these fell through to the catch-all arm below
            // and were reported as an unknown-function error rather than
            // resolved.
            "json_array_elements" | "jsonb_array_elements" => TypeInfo::new("json", true),

            "array_length" | "array_ndims" | "array_lower" | "array_upper" | "cardinality" => {
                TypeInfo::new("int32", true)
            }
            "array_cat" | "array_append" | "array_prepend" | "array_remove" | "array_replace" | "array_positions" => {
                first_arg_ti.unwrap_or_else(TypeInfo::unknown)
            }
            "array_position" => TypeInfo::new("int32", true),
            "array_to_string" => TypeInfo::new("string", true),
            "string_to_array" => {
                self.register_function_arg_types(func, &["string", "string"]);
                TypeInfo::new("array<string>", self.any_arg_nullable(func, scope))
            }
            "unnest" => {
                let ti = first_arg_ti.unwrap_or_else(TypeInfo::unknown);
                let inner = if ti.neutral_type.starts_with("array<") && ti.neutral_type.ends_with('>') {
                    ti.neutral_type[6..ti.neutral_type.len() - 1].to_string()
                } else {
                    // The argument isn't (or didn't resolve to) an array
                    // type, so there is no element type to give this column
                    // -- mark it rather than reach codegen as a bare
                    // "unknown" (#223).
                    UNRESOLVED_EXPR_MARKER.to_string()
                };
                TypeInfo::new(inner, true)
            }

            "gen_random_uuid" | "uuid_generate_v4" => TypeInfo::new("uuid", false),
            "nextval" | "currval" | "lastval" | "setval" => TypeInfo::new("int64", false),
            "pg_typeof" => TypeInfo::new("string", false),
            "set_config" => {
                self.register_function_arg_types(func, &["string", "string", "bool"]);
                TypeInfo::new("string", false)
            }
            "current_setting" => {
                self.register_function_arg_types(func, &["string", "bool"]);
                // With `missing_ok` an unknown setting yields NULL instead of an error; a literal
                // `false` is the default and keeps the error.
                let missing_ok = self
                    .get_function_args(func)
                    .get(1)
                    .is_some_and(|arg| !is_false_literal(arg));
                TypeInfo::new("string", missing_ok)
            }
            // ~keep The advisory-lock family takes one bigint key or two int keys. The
            // `void` ones (acquire, `unlock_all`) are settled per command by
            // `settle_void_columns`; the `try`/`unlock` ones return a plain boolean.
            "pg_advisory_lock"
            | "pg_advisory_lock_shared"
            | "pg_advisory_xact_lock"
            | "pg_advisory_xact_lock_shared" => {
                self.register_advisory_lock_key_types(func);
                TypeInfo::new(VOID_NEUTRAL_TYPE, false)
            }
            "pg_advisory_unlock_all" => TypeInfo::new(VOID_NEUTRAL_TYPE, false),
            "pg_try_advisory_lock"
            | "pg_try_advisory_lock_shared"
            | "pg_try_advisory_xact_lock"
            | "pg_try_advisory_xact_lock_shared"
            | "pg_advisory_unlock"
            | "pg_advisory_unlock_shared" => {
                self.register_advisory_lock_key_types(func);
                TypeInfo::new("bool", false)
            }

            // A function the schema declares wins over a built-in of the same name.
            _ => self
                .infer_catalog_function_type(func, scope)
                .or_else(|| self.infer_system_function_type(func, scope, &func_name, first_arg_ti.as_ref()))
                .unwrap_or_else(|| {
                    let ti = first_arg_ti.unwrap_or_else(TypeInfo::unknown);
                    TypeInfo::new(format!("{UNKNOWN_FUNCTION_MARKER}{qualified_name}"), ti.nullable)
                }),
        }
    }

    /// The type of a PostgreSQL system function, typing its bare placeholder arguments. Every
    /// argument is analyzed, so an unresolved one fails the call.
    fn infer_system_function_type(
        &mut self,
        func: &ast::Function,
        scope: &Scope,
        name: &str,
        first_arg: Option<&TypeInfo>,
    ) -> Option<TypeInfo> {
        let function = self
            .catalog
            .has_postgresql_system_catalog()
            .then(|| system_function(name))
            .flatten()?;
        let args = self.get_function_args(func);
        let neutral_args: Vec<String> = function
            .args
            .iter()
            .map(|sql_type| match *sql_type {
                "unknown" => "unknown".to_string(),
                sql_type => sql_type_to_neutral(sql_type, self.catalog).into_owned(),
            })
            .collect();
        let neutral_args: Vec<&str> = neutral_args.iter().map(String::as_str).collect();
        self.register_function_arg_types(func, &neutral_args);
        for (arg, sql_type) in args.iter().zip(function.args) {
            self.note_param_sql_type(arg, Some(sql_type));
        }

        // The caller inferred the first argument already.
        let mut any_nullable = first_arg.map_or(!args.is_empty(), |ti| ti.nullable);
        let is_unresolved = |ti: &TypeInfo| unresolved_type_error(&ti.neutral_type, "", "").is_some();
        let mut unresolved = first_arg.filter(|ti| is_unresolved(ti)).cloned();
        for arg in args.iter().skip(1) {
            let ti = self.infer_expr_type(arg, scope);
            any_nullable |= ti.nullable;
            if unresolved.is_none() && is_unresolved(&ti) {
                unresolved = Some(ti);
            }
        }
        if let Some(unresolved) = unresolved {
            return Some(TypeInfo::new(unresolved.neutral_type, true));
        }

        let neutral = sql_type_to_neutral(function.returns, self.catalog).into_owned();
        let mut ti = TypeInfo::new(neutral, function.nullability.is_nullable(any_nullable));
        if is_object_identifier_type(function.returns) {
            ti.sql_type = Some(function.returns.to_string());
        }
        Some(ti)
    }

    fn infer_catalog_function_type(&mut self, func: &ast::Function, scope: &Scope) -> Option<TypeInfo> {
        let function_name = object_name_to_string(&func.name).to_lowercase();
        let overloads = self.catalog.get_functions(&function_name)?;
        let call_arguments = catalog_call_arguments(func)?;
        let inferred = call_arguments
            .iter()
            .map(|(_, expression)| self.infer_expr_type(expression, scope))
            .collect::<Vec<_>>();

        let mut matches = overloads
            .iter()
            .filter_map(|function| match_catalog_function(function, &call_arguments, &inferred, self.catalog))
            .collect::<Vec<_>>();
        matches.sort_by_key(|matched| matched.score);
        let Some(best) = matches.first() else {
            self.type_errors.push(format!(
                "no overload of function \"{function_name}\" accepts the supplied argument types"
            ));
            return Some(TypeInfo::unknown());
        };
        if matches.get(1).is_some_and(|other| other.score == best.score) {
            return Some(TypeInfo::new(
                format!("{AMBIGUOUS_FUNCTION_MARKER}{function_name}"),
                true,
            ));
        }

        self.register_catalog_function_params(best, &call_arguments);

        Some(match best.function.return_type() {
            FunctionReturn::Scalar { sql_type } | FunctionReturn::SetOf { sql_type } => TypeInfo::new(
                catalog_function_return_neutral(&function_name, sql_type, self.catalog),
                true,
            )
            .with_sql_type(internal_value_type(sql_type)),
            FunctionReturn::Table { .. } => TypeInfo::new(UNRESOLVED_EXPR_MARKER, true),
        })
    }

    pub(super) fn register_catalog_function_params(
        &mut self,
        matched: &CatalogFunctionMatch<'_>,
        call_arguments: &[(Option<String>, &Expr)],
    ) {
        for (call_index, declaration_index) in &matched.bindings {
            let expression = call_arguments[*call_index].1;
            let declaration = &matched.function.arguments()[*declaration_index];
            if let Expr::Value(value) = expression
                && let Some(placeholder) = value_is_placeholder(value)
                && let Some(position) = self.resolve_placeholder_position(placeholder, value.span)
            {
                let mut neutral_type = sql_type_to_neutral(&declaration.sql_type, self.catalog).into_owned();
                if declaration.mode == FunctionArgumentMode::Variadic {
                    neutral_type = array_element_type(&neutral_type).unwrap_or(&neutral_type).to_string();
                }
                let nullable = !self.filtering_params.contains(&position);
                self.register_param(position, declaration.name.clone(), Some(neutral_type), nullable, None);
                if declaration.mode != FunctionArgumentMode::Variadic {
                    self.note_param_sql_type(expression, Some(&declaration.sql_type));
                }
            }
        }
    }

    pub(super) fn get_first_arg_type(&mut self, func: &ast::Function, scope: &Scope) -> Option<TypeInfo> {
        let args = self.get_function_args(func);
        args.first().map(|arg| self.infer_expr_type(arg, scope))
    }

    /// Whether any argument of `func` is nullable -- the nullability rule
    /// for functions where any operand being NULL can make the whole call
    /// NULL (date/time constructors like `make_date`, `age`; MySQL's
    /// `CONCAT`), as opposed to the single-first-argument heuristic most
    /// other arms in [`Analyzer::infer_function_type`] use (#120).
    pub(super) fn any_arg_nullable(&mut self, func: &ast::Function, scope: &Scope) -> bool {
        let args = self.get_function_args(func);
        args.iter().any(|arg| self.infer_expr_type(arg, scope).nullable)
    }

    pub(super) fn get_function_args(&self, func: &ast::Function) -> Vec<Expr> {
        match &func.args {
            ast::FunctionArguments::List(arg_list) => function_arg_exprs(&arg_list.args),
            _ => Vec::new(),
        }
    }

    /// Type the placeholder keys of an advisory-lock call: a single key is a
    /// `bigint`, a pair of keys are two `integer`s.
    fn register_advisory_lock_key_types(&mut self, func: &ast::Function) {
        let key_types: &[&str] = if self.get_function_args(func).len() == 2 {
            &["int32", "int32"]
        } else {
            &["int64"]
        };
        self.register_function_arg_types(func, key_types);
    }

    /// Give a bare placeholder argument the type the function signature
    /// expects. `infer_expr_type` registers a bare `$N` with no type (it has
    /// nothing to infer from), so `plainto_tsquery('english', $1)` used to
    /// reach codegen as `unknown` -- the exact shape #300 reports. Values are
    /// aligned positionally; a trailing variable-arity slot is not modelled,
    /// which is sufficient for the fixed-signature builtins this is used for.
    fn register_function_arg_types(&mut self, func: &ast::Function, types: &[&str]) {
        let signature: Vec<(Option<&str>, &str)> = types.iter().map(|neutral_type| (None, *neutral_type)).collect();
        self.register_signature_arg_types(func, &signature);
    }

    /// Type bare placeholder arguments against a function's declared
    /// `(name, neutral type)` signature, matching a named argument
    /// (`make_interval(days => $1)`) by its name and a positional one by its
    /// index. A slot with a name also names the parameter after the argument it
    /// fills.
    fn register_signature_arg_types(&mut self, func: &ast::Function, signature: &[(Option<&str>, &str)]) {
        let ast::FunctionArguments::List(arg_list) = &func.args else {
            return;
        };
        let Some(call_arguments) = catalog_call_arguments_from_args(&arg_list.args) else {
            return;
        };
        for (index, (name, expression)) in call_arguments.into_iter().enumerate() {
            let slot = match name {
                Some(name) => signature
                    .iter()
                    .find(|(slot_name, _)| *slot_name == Some(name.as_str())),
                None => signature.get(index),
            };
            if let Some((slot_name, neutral_type)) = slot
                && let Expr::Value(vws) = strip_nesting(expression)
                && let Some(placeholder) = value_is_placeholder(vws)
                && let Some(position) = self.resolve_placeholder_position(placeholder, vws.span)
            {
                self.register_param(
                    position,
                    slot_name.map(str::to_string),
                    Some((*neutral_type).to_string()),
                    false,
                    None,
                );
            }
        }
    }

    /// Widened view of a function's argument list that preserves wildcard and
    /// relation-reference shapes `get_function_args` drops.
    ///
    /// Deliberately a sibling, not a replacement: `get_function_args` feeds
    /// `get_first_arg_type`, which in turn feeds `sum`, `avg`, `min`/`max`,
    /// `array_agg`, `lag`/`lead`, `first_value`, `unnest`, `array_cat` and the
    /// catch-all arm of [`Analyzer::infer_function_type`]. Widening that path
    /// would silently change how `array_agg(o.*)` and nullability derived
    /// from `first_arg_nullable` behave. Only the PostgreSQL nested-aggregate
    /// arms use this method; every other call site is untouched.
    ///
    /// **Arity is not guaranteed to match the source argument list.** Like
    /// `get_function_args`, this uses `filter_map`: a `FunctionArg` variant
    /// this match doesn't recognize (currently `ExprNamed`, sqlparser's
    /// arbitrary-expression-as-name form) is silently dropped rather than
    /// represented as a shape. Every current caller passes a single-argument
    /// aggregate call and checks `shapes.len() == 1` before indexing, so a
    /// dropped argument shows up as a length mismatch and is caught, not
    /// misread as a different argument. A caller that needs positional
    /// correspondence with the source list must not assume `shapes[i]`
    /// corresponds to `arg_list.args[i]`.
    ///
    /// Consumed by [`Analyzer::infer_nested_aggregate_type`] for the
    /// PostgreSQL `json_agg`/`row_to_json` nested-struct arms.
    pub(super) fn get_function_arg_shapes(&self, func: &ast::Function, scope: &Scope) -> Vec<FuncArgShape> {
        let ast::FunctionArguments::List(arg_list) = &func.args else {
            return Vec::new();
        };

        arg_list
            .args
            .iter()
            .filter_map(|arg| {
                let fae = match arg {
                    FunctionArg::Unnamed(fae) | FunctionArg::Named { arg: fae, .. } => fae,
                    _ => return None,
                };
                Some(self.classify_function_arg_expr(fae, scope))
            })
            .collect()
    }

    fn classify_function_arg_expr(&self, fae: &FunctionArgExpr, scope: &Scope) -> FuncArgShape {
        match fae {
            FunctionArgExpr::Expr(Expr::Identifier(ident)) => {
                let name = if ident.quote_style.is_some() {
                    ident.value.clone()
                } else {
                    ident.value.to_lowercase()
                };
                match self.scope_relation_alias(&name, scope) {
                    Some(alias) => FuncArgShape::Relation(alias),
                    None => FuncArgShape::Expr(Box::new(Expr::Identifier(ident.clone()))),
                }
            }
            FunctionArgExpr::Expr(e) => FuncArgShape::Expr(Box::new(e.clone())),
            FunctionArgExpr::QualifiedWildcard(object_name) => {
                let qualifier = object_name_to_string(object_name).to_lowercase();
                match self.find_scope_source_alias(&qualifier, scope) {
                    Some(alias) => FuncArgShape::Relation(alias),
                    None => FuncArgShape::Wildcard,
                }
            }
            FunctionArgExpr::Wildcard | FunctionArgExpr::WildcardWithOptions(_) => FuncArgShape::Wildcard,
        }
    }

    /// Resolve a bare identifier to the scope source it names, but only when
    /// it is unambiguously a relation reference (`json_agg(o)` where `o` is
    /// the `orders o` alias) rather than a column that happens to share the
    /// name.
    fn scope_relation_alias(&self, name: &str, scope: &Scope) -> Option<String> {
        let is_column = scope.sources.iter().any(|s| s.columns.iter().any(|c| c.name == name));
        if is_column {
            return None;
        }
        self.find_scope_source_alias(name, scope)
    }

    /// Resolve a name to the alias of the scope source it matches (by alias
    /// or table name), mirroring the `o.*` expansion in `statements.rs`.
    fn find_scope_source_alias(&self, name: &str, scope: &Scope) -> Option<String> {
        scope
            .sources
            .iter()
            .find(|s| s.alias == name || s.table_name == name)
            .map(|s| s.alias.clone())
    }

    /// PostgreSQL-only nested-struct type inference for
    /// `json_agg`/`jsonb_agg` over a relation wildcard (or the
    /// bare-identifier form `json_agg(relation)`), over an inline
    /// `json_build_object(...)`/`jsonb_build_object(...)` call (#78 --
    /// see [`Analyzer::infer_inline_object_aggregate_type`]), and for
    /// `row_to_json`/`to_json`/`to_jsonb` over a relation wildcard.
    ///
    /// `WrapArray::Yes` wraps the placeholder in `array<>` for the two
    /// aggregates (one JSON array element per row aggregated);
    /// `WrapArray::No` leaves it bare for the three row-to-document
    /// conversions (one JSON object per output row, not an aggregate). The
    /// inline `json_build_object(...)` shape is only recognized for
    /// `WrapArray::Yes` -- `to_json(json_build_object(...))` would just be
    /// redundant, not a shape worth a dedicated struct for.
    ///
    /// Returns `None` whenever the nested shape can't be established — wrong
    /// dialect or engine, zero or more than one argument, or an argument that
    /// isn't a `FuncArgShape::Relation` and isn't a recognized inline
    /// `json_build_object(...)` call (a bare wildcard, some other scalar
    /// expression, or a relation alias that somehow resolved to no scope
    /// columns). Every caller falls back to the pre-existing behaviour for
    /// that function on `None`, so this never changes output for anything it
    /// doesn't explicitly handle.
    fn infer_nested_aggregate_type(
        &mut self,
        func: &ast::Function,
        scope: &Scope,
        wrap: WrapArray,
    ) -> Option<TypeInfo> {
        if !catalog_has_nested_aggregates(self.catalog) {
            return None;
        }

        let shapes = self.get_function_arg_shapes(func, scope);

        if wrap == WrapArray::Yes
            && let [FuncArgShape::Expr(expr)] = shapes.as_slice()
            && let Expr::Function(inner_func) = expr.as_ref()
        {
            return self.infer_inline_object_aggregate_type(inner_func, scope);
        }

        let [FuncArgShape::Relation(alias)] = shapes.as_slice() else {
            return None;
        };

        let fields = self.nested_fields_for_relation(alias, scope);
        if fields.is_empty() {
            return None;
        }

        // ~keep Nested-of-nested: `alias` is a CTE or derived-subquery column
        // whose own neutral_type is itself an unresolved `__nested__{id}`
        // placeholder (e.g. an outer json_agg(oi.*) over a CTE column that
        // is itself the result of an inner json_agg). Phase 2 naming
        // (resolve_nested_struct_names) only walks the query's own
        // top-level output columns, not recursively into the fields of the
        // NestedStructInfo it just built, so a placeholder embedded here
        // would never be substituted -- it would reach resolve_type in
        // every backend's generate_nested_struct_def, including opted-in
        // ones, as an unresolvable type name. Reject with a clear
        // diagnostic instead of leaking that placeholder into a
        // downstream "unknown type" error.
        if let Some(field) = fields.iter().find(|f| f.neutral_type.contains("__nested__")) {
            self.type_errors.push(format!(
                "nested aggregate over nested aggregate is not supported: field \"{}\" of \"{alias}\" is itself \
                 a json_agg/row_to_json result; wrap only one level of aggregation per query",
                field.name
            ));
            return None;
        }

        let source_nullable_from_join = scope
            .sources
            .iter()
            .find(|s| s.alias == *alias)
            .is_some_and(|s| s.nullable_from_join);

        // ~keep #78: `FILTER (WHERE {alias}.{col} IS NOT NULL)`, optionally
        // `AND`-conjoined, provably rules the phantom row out -- see
        // `filter_excludes_null_relation` -- regardless of which column of
        // `alias` it names, because the phantom row (below) makes *every*
        // column of `alias` NULL at once, not just the filtered one.
        // Confirmed against PostgreSQL 16 (see the module-level test evidence
        // in the analyzer test module): unfiltered, a LEFT JOIN miss yields
        // `[null]`; with this filter, the group's aggregate is SQL NULL
        // instead (every candidate row was excluded), never `[null]`.
        let filter_excludes_phantom = wrap == WrapArray::Yes
            && func
                .filter
                .as_deref()
                .is_some_and(|f| filter_excludes_null_relation(f, alias));

        let elements_nullable = source_nullable_from_join && !filter_excludes_phantom;

        let id = self.push_pending_nested(fields);
        let placeholder = format!("__nested__{id}");

        // ~keep Element nullability, not field nullability, is the axis an outer
        // join moves. For a LEFT JOIN row with no match PostgreSQL makes the
        // whole-row variable itself NULL — not a row of NULLs — so
        // `json_agg(o.*)` aggregates one NULL and the column's value is the
        // JSON array `[null]`, never `[{"id":null,...}]`. Widening the
        // *fields* would therefore model a value PostgreSQL never produces
        // while still leaving `Vec<Foo>` / `list[Foo]` unable to hold the one
        // it does: `serde_json` rejects `[null]` into `Vec<Foo>` with
        // "invalid type: null", and Python's `[Foo(...) for item in raw]`
        // raises on the NULL element.
        //
        // `filter_excludes_phantom` above recognizes the standard
        // `FILTER (WHERE {alias}.{col} IS NOT NULL)` idiom that suppresses
        // exactly that `[null]`. Deliberately narrow, not a general filter
        // prover: anything else (`OR`, an unqualified column, a UDF, a
        // filter over some *other* relation) stays conservative, since
        // proving an arbitrary filter excludes the non-matching rows in
        // general is not attempted. Over-approximating costs an
        // `Option`/`| None` that is always `Some`; under-approximating is a
        // runtime deserialization failure, so unrecognized filters still err
        // toward the former.
        let element = if elements_nullable {
            format!("nullable<{placeholder}>")
        } else {
            placeholder.clone()
        };
        let neutral_type = match wrap {
            WrapArray::Yes => format!("json_nested<array<{element}>>"),
            // ~keep `row_to_json(o.*)` over a null-extended row returns SQL NULL,
            // not a JSON null, so the *column* is nullable (it always is
            // here) and there is no element to wrap.
            WrapArray::No => format!("json_nested<{placeholder}>"),
        };
        Some(TypeInfo::new(neutral_type, true))
    }

    /// Build the field list for a nested struct from a scope source's
    /// columns.
    ///
    /// Unlike [`TypeInfo::from_scope_column`] for a plain column reference,
    /// `nullable_from_join` is deliberately *not* folded in here — see
    /// [`Analyzer::infer_nested_aggregate_type`], which applies an outer
    /// join's effect to the array element instead. Inside a JSON object that
    /// `json_agg` actually emitted, every field carries its own schema
    /// nullability and nothing more.
    fn nested_fields_for_relation(&self, alias: &str, scope: &Scope) -> Vec<NestedFieldInfo> {
        let Some(source) = scope.sources.iter().find(|s| s.alias == alias) else {
            return Vec::new();
        };
        source
            .columns
            .iter()
            .map(|col| NestedFieldInfo {
                name: col.name.clone(),
                neutral_type: col.neutral_type.clone(),
                nullable: col.base_nullable,
            })
            .collect()
    }

    /// `json_agg(json_build_object('id', o.id, 'total', o.total))` element
    /// type (#78): an inline field list built from the call's own key/value
    /// pairs, not a relation's schema -- the form people write when the
    /// columns they want are not a whole table.
    ///
    /// Confirmed against PostgreSQL 16: `json_build_object`/
    /// `jsonb_build_object` is `proisstrict = f`, so the object it builds is
    /// never itself SQL NULL -- not even when every argument is NULL, and
    /// not even when the arguments come from the phantom all-NULL row a
    /// LEFT JOIN miss produces for `o.*`
    /// (`json_agg(json_build_object('id', o.id, 'total', o.total))` over an
    /// unmatched LEFT JOIN row yields `[{"id": null, "total": null}]`, never
    /// `[null]`). So unlike [`Analyzer::nested_fields_for_relation`]'s
    /// caller, the *element* here is unconditionally non-nullable; only
    /// individual *fields* can be NULL, and each field's nullability falls
    /// straight out of the ordinary `infer_expr_type` call on its value
    /// expression -- including outer-join widening, since
    /// `TypeInfo::from_scope_column` already folds `nullable_from_join` into
    /// a column reference's own nullability.
    fn infer_inline_object_aggregate_type(&mut self, inner_func: &ast::Function, scope: &Scope) -> Option<TypeInfo> {
        let fields = self.inline_json_object_fields(inner_func, scope)?;
        if fields.is_empty() {
            return None;
        }
        // Same #223 discipline as every other arm here: a field built from
        // an unresolvable value expression (typo'd column, unknown
        // function, ...) must fail analysis with a named error, not leak an
        // internal marker into a nested struct's field list where
        // `reject_unresolved_columns` (which only walks top-level output
        // columns) would never catch it.
        if let Some(err) = fields
            .iter()
            .find_map(|f| unresolved_type_error(&f.neutral_type, "field", &f.name))
        {
            self.type_errors.push(err.to_string());
            return None;
        }
        let id = self.push_pending_nested(fields);
        Some(TypeInfo::new(format!("json_nested<array<__nested__{id}>>"), true))
    }

    /// Extract the field list of a `json_build_object(...)`/
    /// `jsonb_build_object(...)` call: alternating `'key', value` pairs where
    /// every key is a string literal.
    ///
    /// Returns `None` -- letting the caller fall back to a flat `json` type
    /// -- when `inner_func` isn't one of those two functions, has an odd
    /// argument count, or has any key that isn't a string literal (e.g.
    /// `json_build_object(k, v)` with a *computed* key: the field name
    /// can't be known until the query runs, so there is no fixed field set
    /// to synthesize a struct from -- the same reasoning
    /// `json_object_agg`'s arm above already applies to its whole call).
    fn inline_json_object_fields(&mut self, inner_func: &ast::Function, scope: &Scope) -> Option<Vec<NestedFieldInfo>> {
        let inner_name = object_name_to_string(&inner_func.name).to_lowercase();
        if !matches!(inner_name.as_str(), "json_build_object" | "jsonb_build_object") {
            return None;
        }
        let args = self.get_function_args(inner_func);
        if args.is_empty() || !args.len().is_multiple_of(2) {
            return None;
        }
        let mut fields = Vec::with_capacity(args.len() / 2);
        for pair in args.as_chunks::<2>().0 {
            let name = string_literal_value(&pair[0])?;
            let ti = self.infer_expr_type(&pair[1], scope);
            fields.push(NestedFieldInfo {
                name,
                neutral_type: ti.neutral_type,
                nullable: ti.nullable,
            });
        }
        Some(fields)
    }
}

pub(super) struct CatalogFunctionMatch<'a> {
    pub(super) function: &'a Function,
    pub(super) score: u32,
    pub(super) bindings: Vec<(usize, usize)>,
}

fn catalog_call_arguments(func: &ast::Function) -> Option<Vec<(Option<String>, &Expr)>> {
    let ast::FunctionArguments::List(arguments) = &func.args else {
        return Some(Vec::new());
    };
    catalog_call_arguments_from_args(&arguments.args)
}

pub(super) fn catalog_call_arguments_from_args(arguments: &[FunctionArg]) -> Option<Vec<(Option<String>, &Expr)>> {
    arguments
        .iter()
        .map(|argument| match argument {
            FunctionArg::Unnamed(FunctionArgExpr::Expr(expression)) => Some((None, expression)),
            FunctionArg::Named {
                name,
                arg: FunctionArgExpr::Expr(expression),
                ..
            } => Some((Some(name.value.to_lowercase()), expression)),
            FunctionArg::ExprNamed {
                name: Expr::Identifier(name),
                arg: FunctionArgExpr::Expr(expression),
                ..
            } => Some((Some(name.value.to_lowercase()), expression)),
            _ => None,
        })
        .collect()
}

pub(super) fn match_catalog_function<'a>(
    function: &'a Function,
    call_arguments: &[(Option<String>, &Expr)],
    inferred: &[TypeInfo],
    catalog: &crate::catalog::Catalog,
) -> Option<CatalogFunctionMatch<'a>> {
    let declaration_indices = function
        .arguments()
        .iter()
        .enumerate()
        .filter(|(_, argument)| argument.mode != FunctionArgumentMode::Out)
        .map(|(index, _)| index)
        .collect::<Vec<_>>();
    let variadic = declaration_indices
        .last()
        .copied()
        .filter(|index| function.arguments()[*index].mode == FunctionArgumentMode::Variadic);
    let mut used = vec![false; function.arguments().len()];
    let mut next_positional = 0usize;
    let mut bindings = Vec::with_capacity(call_arguments.len());
    for (call_index, (name, _)) in call_arguments.iter().enumerate() {
        let declaration_index = if let Some(name) = name {
            declaration_indices
                .iter()
                .copied()
                .find(|index| !used[*index] && function.arguments()[*index].name.as_deref() == Some(name.as_str()))?
        } else if next_positional < declaration_indices.len() {
            let index = declaration_indices[next_positional];
            if Some(index) != variadic {
                next_positional += 1;
            }
            index
        } else {
            variadic?
        };
        if Some(declaration_index) != variadic && used[declaration_index] {
            return None;
        }
        used[declaration_index] = true;
        bindings.push((call_index, declaration_index));
    }
    if declaration_indices.iter().copied().any(|index| {
        !used[index]
            && function.arguments()[index].mode != FunctionArgumentMode::Variadic
            && !function.arguments()[index].has_default
    }) {
        return None;
    }

    let mut score = 0u32;
    for (call_index, declaration_index) in &bindings {
        let actual_type = &inferred[*call_index];
        let actual = &actual_type.neutral_type;
        if actual == "unknown" {
            continue;
        }
        let declaration = &function.arguments()[*declaration_index];
        let declared = sql_type_to_neutral(&declaration.sql_type, catalog);
        let declared = if declaration.mode == FunctionArgumentMode::Variadic {
            array_element_type(&declared).unwrap_or(&declared)
        } else {
            declared.as_ref()
        };
        let neutral_score = numeric_promotion_distance(actual, declared)?;
        score += neutral_score;
        if neutral_score == 0
            && let Some(actual_sql_type) = actual_type.sql_type.as_deref()
        {
            let declared_sql_type = if declaration.mode == FunctionArgumentMode::Variadic {
                sql_array_element_type(&declaration.sql_type).unwrap_or(&declaration.sql_type)
            } else {
                declaration.sql_type.as_str()
            };
            if normalize_sql_type_name(actual_sql_type) != normalize_sql_type_name(declared_sql_type) {
                score += 1;
            }
        }
    }
    Some(CatalogFunctionMatch {
        function,
        score,
        bindings,
    })
}

pub(super) fn array_element_type(neutral_type: &str) -> Option<&str> {
    neutral_type.strip_prefix("array<")?.strip_suffix('>')
}

fn internal_type_of(ti: &TypeInfo) -> Option<String> {
    ti.sql_type.as_deref().and_then(internal_value_type)
}

/// The type of an array of `element`, when `element` has an internal type that is not one.
fn array_of_internal(element: &TypeInfo) -> Option<String> {
    internal_type_of(element)
        .filter(|sql_type| !sql_type.ends_with("[]"))
        .map(|sql_type| format!("{sql_type}[]"))
}

/// The internal type of a result taken from one of `arms`: PostgreSQL resolves an object
/// identifier over the other numeric types, and rejects `"char"` or `pg_node_tree` beside a type
/// it has to give way to.
pub(super) fn shared_internal_type<'a>(arms: impl IntoIterator<Item = &'a TypeInfo>) -> Option<String> {
    arms.into_iter().find_map(internal_type_of)
}

fn sql_array_element_type(sql_type: &str) -> Option<&str> {
    sql_type.trim().strip_suffix("[]").map(str::trim)
}

fn normalize_sql_type_name(sql_type: &str) -> String {
    sql_type
        .split_ascii_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

pub(super) fn catalog_function_return_neutral(
    function_name: &str,
    sql_type: &str,
    catalog: &crate::catalog::Catalog,
) -> String {
    if sql_type.eq_ignore_ascii_case("record") {
        format!("{UNTYPEABLE_CATALOG_RECORD_MARKER}{function_name}")
    } else {
        sql_type_to_neutral(sql_type, catalog).into_owned()
    }
}

fn numeric_promotion_distance(actual: &str, declared: &str) -> Option<u32> {
    const NUMERIC_PROMOTION_PENALTY: u32 = 100;
    if actual == declared {
        return Some(0);
    }
    const NUMERIC_TYPES: &[&str] = &["int16", "int32", "int64", "decimal", "float32", "float64"];
    if !NUMERIC_TYPES.contains(&actual)
        || !NUMERIC_TYPES.contains(&declared)
        || widen_type(actual, declared) != declared
    {
        return None;
    }
    let distance = match (actual, declared) {
        ("int16", "int32") => 1,
        ("int16", "int64") | ("int32", "int64") => 2,
        ("int16" | "int32" | "int64", "decimal") => 3,
        ("float32", "float64") => 1,
        (_, "float64") => 4,
        _ => return None,
    };
    Some(NUMERIC_PROMOTION_PENALTY + distance)
}

/// Whether nested-aggregate inference is available for this catalog.
///
/// Two independent conditions, because neither implies the other:
/// - the dialect must be PostgreSQL, since `json_agg`/`row_to_json` and the
///   whole-row `alias.*` argument form are PostgreSQL syntax; and
/// - the *engine*, when stated, must actually ship those functions.
///   `SqlDialect::from_str` maps `redshift` and `duckdb` onto
///   `SqlDialect::PostgreSQL`, but Redshift has no `json_agg` at all and
///   DuckDB spells it `json_group_array`, so the dialect check alone admits
///   two engines where the inferred type could never be produced.
///
/// An unstated engine (`Catalog::from_ddl`, every unit test, any embedder
/// predating `Catalog::with_engine`) is treated as PostgreSQL proper.
fn catalog_has_nested_aggregates(catalog: &crate::catalog::Catalog) -> bool {
    if catalog.dialect() != SqlDialect::PostgreSQL {
        return false;
    }
    catalog.engine().is_none_or(crate::dialect::is_postgresql_engine)
}

/// The string value of a `key` argument in `json_build_object('key', ...)`,
/// or `None` when the key isn't a literal -- see
/// [`Analyzer::inline_json_object_fields`].
fn string_literal_value(expr: &Expr) -> Option<String> {
    match expr {
        Expr::Value(vws) => match &vws.value {
            ast::Value::SingleQuotedString(s) | ast::Value::DoubleQuotedString(s) => Some(s.clone()),
            _ => None,
        },
        _ => None,
    }
}

/// Whether `filter` -- a `json_agg`/`jsonb_agg` call's `FILTER (WHERE ...)`
/// clause -- provably excludes the phantom all-NULL row a LEFT JOIN miss
/// produces for `alias`. See the `filter_excludes_phantom` comment in
/// [`Analyzer::infer_nested_aggregate_type`] for the PostgreSQL evidence and
/// why this stays narrow rather than trying to prove an arbitrary filter
/// excludes the non-matching rows.
///
/// Recurses through `AND` and parenthesization so
/// `FILTER (WHERE o.id IS NOT NULL AND o.total > 0)` and
/// `FILTER (WHERE (o.id IS NOT NULL))` are both recognized; any other shape
/// -- `OR`, `IS DISTINCT FROM`, a bare unqualified column, a UDF -- returns
/// `false`.
fn filter_excludes_null_relation(filter: &Expr, alias: &str) -> bool {
    match filter {
        Expr::IsNotNull(inner) => expr_is_column_of_relation(inner, alias),
        Expr::Nested(inner) => filter_excludes_null_relation(inner, alias),
        Expr::BinaryOp {
            left,
            op: BinaryOperator::And,
            right,
        } => filter_excludes_null_relation(left, alias) || filter_excludes_null_relation(right, alias),
        _ => false,
    }
}

/// Whether `expr` is a qualified `alias.column` reference. Mirrors the
/// last-two-parts qualifier convention `infer_expr_type`'s
/// `Expr::CompoundIdentifier` arm uses, so `db.schema.alias.column` still
/// resolves against `alias`.
fn expr_is_column_of_relation(expr: &Expr, alias: &str) -> bool {
    let Expr::CompoundIdentifier(parts) = expr else {
        return false;
    };
    let Some(qualifier) = parts.len().checked_sub(2).and_then(|i| parts.get(i)) else {
        return false;
    };
    let qualifier_name = if qualifier.quote_style.is_some() {
        qualifier.value.clone()
    } else {
        qualifier.value.to_lowercase()
    };
    qualifier_name == alias
}

/// Whether [`Analyzer::infer_nested_aggregate_type`] wraps its placeholder in
/// `array<>` (`json_agg`/`jsonb_agg`, one element per aggregated row) or
/// leaves it bare (`row_to_json`/`to_json`/`to_jsonb`, one object per output
/// row).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WrapArray {
    Yes,
    No,
}

/// Shape of a single function argument, widened from sqlparser's
/// `FunctionArgExpr` to preserve wildcard and relation-reference forms that
/// [`Analyzer::get_function_args`] silently drops.
///
/// `infer_nested_aggregate_type` distinguishes `Relation` from a
/// `json_build_object(...)`/`jsonb_build_object(...)` call carried by
/// `Expr` (#78's inline field-list path) from everything else; every other
/// `Expr` payload is currently read by tests only (see
/// `test_get_function_arg_shapes_plain_expr_unaffected`).
#[derive(Debug, Clone)]
#[allow(dead_code)]
pub(super) enum FuncArgShape {
    /// A normal scalar/column expression argument. Boxed: `Expr` is ~328
    /// bytes and this enum is carried by value through `Vec<FuncArgShape>`.
    Expr(Box<Expr>),
    /// `*`, or `alias.*` whose qualifier did not resolve to a scope source.
    Wildcard,
    /// `alias.*`, or a bare identifier that names a scope source (table
    /// alias or table name) rather than a column — e.g. `json_agg(o)` where
    /// `o` is the `orders o` alias. Carries the resolved alias.
    Relation(String),
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::Catalog;
    use sqlparser::ast::{
        Function, FunctionArg, FunctionArgExpr, FunctionArgumentClause, FunctionArgumentList, FunctionArguments, Ident,
        NullTreatment, ObjectName, ObjectNamePart, Value, ValueWithSpan, WildcardAdditionalOptions, WindowFrame,
        WindowFrameBound, WindowFrameUnits, WindowSpec, WindowType,
    };
    use sqlparser::tokenizer::Span;
    use std::rc::Rc;

    fn empty_catalog() -> Catalog {
        Catalog::from_ddl(&[]).unwrap()
    }

    fn empty_catalog_with_dialect(dialect: crate::dialect::SqlDialect) -> Catalog {
        Catalog::from_ddl_with_dialect(&[], &dialect).unwrap()
    }

    fn make_analyzer(catalog: &Catalog) -> Analyzer<'_> {
        Analyzer::new(catalog, Rc::default())
    }

    fn empty_scope() -> Scope {
        Scope { sources: Vec::new() }
    }

    fn make_func(name: &str, args: Vec<Expr>) -> ast::Function {
        let func_args = args
            .into_iter()
            .map(|e| FunctionArg::Unnamed(FunctionArgExpr::Expr(e)))
            .collect();
        Function {
            name: ObjectName(vec![ObjectNamePart::Identifier(Ident::new(name))]),
            args: FunctionArguments::List(FunctionArgumentList {
                args: func_args,
                duplicate_treatment: None,
                clauses: Vec::new(),
            }),
            filter: None,
            over: None,
            null_treatment: None,
            within_group: Vec::new(),
            parameters: FunctionArguments::None,
            uses_odbc_syntax: false,
        }
    }

    fn make_window_func(name: &str, args: Vec<Expr>) -> ast::Function {
        let mut f = make_func(name, args);
        f.over = Some(WindowType::WindowSpec(WindowSpec {
            window_name: None,
            partition_by: Vec::new(),
            order_by: Vec::new(),
            window_frame: Some(WindowFrame {
                units: WindowFrameUnits::Rows,
                start_bound: WindowFrameBound::CurrentRow,
                end_bound: None,
            }),
        }));
        f
    }

    fn make_no_arg_func(name: &str) -> ast::Function {
        Function {
            name: ObjectName(vec![ObjectNamePart::Identifier(Ident::new(name))]),
            args: FunctionArguments::None,
            filter: None,
            over: None,
            null_treatment: None,
            within_group: Vec::new(),
            parameters: FunctionArguments::None,
            uses_odbc_syntax: false,
        }
    }

    fn string_literal(s: &str) -> Expr {
        Expr::Value(ValueWithSpan {
            value: Value::SingleQuotedString(s.to_string()),
            span: Span::empty(),
        })
    }

    fn int_literal() -> Expr {
        Expr::Value(ValueWithSpan {
            value: Value::Number("1".to_string(), false),
            span: Span::empty(),
        })
    }

    fn null_literal() -> Expr {
        Expr::Value(ValueWithSpan {
            value: Value::Null,
            span: Span::empty(),
        })
    }

    fn col_expr(name: &str) -> Expr {
        Expr::Identifier(Ident::new(name))
    }

    /// Regression for #117: a bare parenthesized tuple with more than one
    /// element (`(a, b)`, e.g. `VALUES` or `x IN ((1, 2), (3, 4))`) has no
    /// single neutral type. Taking the first element's type silently dropped
    /// every other field; `UNTYPEABLE_ROW_MARKER` surfaces the gap instead --
    /// a plain `"unknown"` would reach codegen unexplained as
    /// `INTERNAL_ERROR` (#223), and the marker is what
    /// `reject_unresolved_columns` turns into an actionable error.
    #[test]
    fn test_tuple_multi_element_is_untypeable_row_marker() {
        let catalog = empty_catalog();
        let mut analyzer = make_analyzer(&catalog);
        let scope = empty_scope();
        let expr = Expr::Tuple(vec![int_literal(), string_literal("a")]);
        let ti = analyzer.infer_expr_type(&expr, &scope);
        assert_eq!(ti.neutral_type, UNTYPEABLE_ROW_MARKER);
        assert!(ti.nullable);
    }

    /// A single-element "tuple" is just a parenthesized expression and
    /// keeps that element's real type.
    #[test]
    fn test_tuple_single_element_keeps_element_type() {
        let catalog = empty_catalog();
        let mut analyzer = make_analyzer(&catalog);
        let scope = empty_scope();
        let expr = Expr::Tuple(vec![int_literal()]);
        let ti = analyzer.infer_expr_type(&expr, &scope);
        assert_eq!(ti.neutral_type, "int32");
    }

    /// Regression for #117: the explicit `ROW(...)` syntax parses as a
    /// function call named "row", not `Expr::Tuple` -- it needs the same
    /// `UNTYPEABLE_ROW_MARKER` treatment through a separate code path (#223).
    #[test]
    fn test_row_function_multi_arg_is_untypeable_row_marker() {
        let catalog = empty_catalog();
        let mut analyzer = make_analyzer(&catalog);
        let scope = empty_scope();
        let func = make_func("row", vec![int_literal(), string_literal("a")]);
        let ti = analyzer.infer_function_type(&func, &scope);
        assert_eq!(ti.neutral_type, UNTYPEABLE_ROW_MARKER);
    }

    /// A single-source scope with one column `c` of the given neutral type,
    /// for exercising aggregate-function widening rules against every
    /// numeric neutral type (columns, unlike numeric literals, carry their
    /// real neutral type instead of always resolving to `int64`).
    fn scope_with_column(neutral_type: &str) -> Scope {
        Scope {
            sources: vec![ScopeSource::new(
                "t",
                "t",
                vec![ScopeColumn::new("c", neutral_type, false)],
                false,
            )],
        }
    }

    /// Same as [`scope_with_column`] but the column is nullable -- for tests
    /// that need to prove narrowing does *not* fire when the source column
    /// can be NULL.
    fn scope_with_nullable_column(neutral_type: &str) -> Scope {
        Scope {
            sources: vec![ScopeSource::new(
                "t",
                "t",
                vec![ScopeColumn::new("c", neutral_type, true)],
                false,
            )],
        }
    }

    #[test]
    fn test_count_returns_int64() {
        let catalog = empty_catalog();
        let mut analyzer = make_analyzer(&catalog);
        let scope = empty_scope();
        let func = make_func("count", vec![int_literal()]);
        let ti = analyzer.infer_function_type(&func, &scope);
        assert_eq!(ti.neutral_type, "int64");
        assert!(!ti.nullable, "count should not be nullable");
    }

    #[test]
    fn test_sum_returns_nullable() {
        let catalog = empty_catalog();
        let mut analyzer = make_analyzer(&catalog);
        let scope = empty_scope();
        // `int_literal()` is now `int32` (see #122's magnitude-aware literal
        // typing), so `sum_result_type` widens it to `int64`, not `decimal`
        // -- `sum(int64)` is the case that widens to `decimal`.
        let func = make_func("sum", vec![int_literal()]);
        let ti = analyzer.infer_function_type(&func, &scope);
        assert_eq!(ti.neutral_type, "int64");
        assert!(ti.nullable, "sum (non-window) should be nullable");
    }

    #[test]
    fn test_sum_window_not_nullable() {
        let catalog = empty_catalog();
        let mut analyzer = make_analyzer(&catalog);
        let scope = empty_scope();
        let func = make_window_func("sum", vec![int_literal()]);
        let ti = analyzer.infer_function_type(&func, &scope);
        assert_eq!(ti.neutral_type, "int64");
        assert!(!ti.nullable, "sum as window function should not be nullable");
    }

    #[test]
    fn test_sum_result_type_int32_widens_to_int64() {
        let catalog = empty_catalog();
        let mut analyzer = make_analyzer(&catalog);
        let scope = scope_with_column("int32");
        let func = make_func("sum", vec![col_expr("c")]);
        let ti = analyzer.infer_function_type(&func, &scope);
        assert_eq!(ti.neutral_type, "int64");
    }

    #[test]
    fn test_sum_result_type_int64_widens_to_decimal() {
        let catalog = empty_catalog();
        let mut analyzer = make_analyzer(&catalog);
        let scope = scope_with_column("int64");
        let func = make_func("sum", vec![col_expr("c")]);
        let ti = analyzer.infer_function_type(&func, &scope);
        assert_eq!(ti.neutral_type, "decimal");
    }

    #[test]
    fn test_sum_result_type_decimal_stays_decimal() {
        let catalog = empty_catalog();
        let mut analyzer = make_analyzer(&catalog);
        let scope = scope_with_column("decimal");
        let func = make_func("sum", vec![col_expr("c")]);
        let ti = analyzer.infer_function_type(&func, &scope);
        assert_eq!(ti.neutral_type, "decimal");
    }

    #[test]
    fn test_sum_result_type_float32_stays_float32() {
        let catalog = empty_catalog();
        let mut analyzer = make_analyzer(&catalog);
        let scope = scope_with_column("float32");
        let func = make_func("sum", vec![col_expr("c")]);
        let ti = analyzer.infer_function_type(&func, &scope);
        assert_eq!(ti.neutral_type, "float32");
    }

    #[test]
    fn test_sum_result_type_float64_stays_float64() {
        let catalog = empty_catalog();
        let mut analyzer = make_analyzer(&catalog);
        let scope = scope_with_column("float64");
        let func = make_func("sum", vec![col_expr("c")]);
        let ti = analyzer.infer_function_type(&func, &scope);
        assert_eq!(ti.neutral_type, "float64");
    }

    #[test]
    fn test_avg_returns_decimal_nullable() {
        let catalog = empty_catalog();
        let mut analyzer = make_analyzer(&catalog);
        let scope = empty_scope();
        let func = make_func("avg", vec![int_literal()]);
        let ti = analyzer.infer_function_type(&func, &scope);
        assert_eq!(ti.neutral_type, "decimal");
        assert!(ti.nullable);
    }

    #[test]
    fn test_avg_result_type_int32_widens_to_decimal() {
        let catalog = empty_catalog();
        let mut analyzer = make_analyzer(&catalog);
        let scope = scope_with_column("int32");
        let func = make_func("avg", vec![col_expr("c")]);
        let ti = analyzer.infer_function_type(&func, &scope);
        assert_eq!(ti.neutral_type, "decimal");
    }

    #[test]
    fn test_avg_result_type_int64_widens_to_decimal() {
        let catalog = empty_catalog();
        let mut analyzer = make_analyzer(&catalog);
        let scope = scope_with_column("int64");
        let func = make_func("avg", vec![col_expr("c")]);
        let ti = analyzer.infer_function_type(&func, &scope);
        assert_eq!(ti.neutral_type, "decimal");
    }

    #[test]
    fn test_avg_result_type_decimal_stays_decimal() {
        let catalog = empty_catalog();
        let mut analyzer = make_analyzer(&catalog);
        let scope = scope_with_column("decimal");
        let func = make_func("avg", vec![col_expr("c")]);
        let ti = analyzer.infer_function_type(&func, &scope);
        assert_eq!(ti.neutral_type, "decimal");
    }

    #[test]
    fn test_avg_result_type_float32_widens_to_float64() {
        let catalog = empty_catalog();
        let mut analyzer = make_analyzer(&catalog);
        let scope = scope_with_column("float32");
        let func = make_func("avg", vec![col_expr("c")]);
        let ti = analyzer.infer_function_type(&func, &scope);
        assert_eq!(ti.neutral_type, "float64");
    }

    #[test]
    fn test_avg_result_type_float64_stays_float64() {
        let catalog = empty_catalog();
        let mut analyzer = make_analyzer(&catalog);
        let scope = scope_with_column("float64");
        let func = make_func("avg", vec![col_expr("c")]);
        let ti = analyzer.infer_function_type(&func, &scope);
        assert_eq!(ti.neutral_type, "float64");
    }

    #[test]
    fn test_string_functions_return_string() {
        let catalog = empty_catalog();
        let scope = empty_scope();
        for fname in &["upper", "lower", "initcap", "reverse", "ltrim", "rtrim", "replace"] {
            let mut analyzer = make_analyzer(&catalog);
            let func = make_func(fname, vec![string_literal("hello")]);
            let ti = analyzer.infer_function_type(&func, &scope);
            assert_eq!(ti.neutral_type, "string", "{} should return string", fname);
        }
    }

    #[test]
    fn test_concat_returns_non_nullable_string() {
        let catalog = empty_catalog();
        let mut analyzer = make_analyzer(&catalog);
        let scope = empty_scope();
        let func = make_func("concat", vec![string_literal("a"), string_literal("b")]);
        let ti = analyzer.infer_function_type(&func, &scope);
        assert_eq!(ti.neutral_type, "string");
        assert!(!ti.nullable, "concat should not be nullable");
    }

    #[test]
    fn test_substring_returns_string() {
        let catalog = empty_catalog();
        let mut analyzer = make_analyzer(&catalog);
        let scope = empty_scope();
        let func = make_func("substring", vec![string_literal("hello")]);
        let ti = analyzer.infer_function_type(&func, &scope);
        assert_eq!(ti.neutral_type, "string");
    }

    #[test]
    fn test_length_returns_int32() {
        let catalog = empty_catalog();
        let mut analyzer = make_analyzer(&catalog);
        let scope = empty_scope();
        let func = make_func("length", vec![string_literal("hello")]);
        let ti = analyzer.infer_function_type(&func, &scope);
        assert_eq!(ti.neutral_type, "int32");
    }

    #[test]
    fn test_math_functions_abs_sign() {
        let catalog = empty_catalog();
        let scope = empty_scope();
        for fname in &["abs", "sign"] {
            let mut analyzer = make_analyzer(&catalog);
            let func = make_func(fname, vec![int_literal()]);
            let ti = analyzer.infer_function_type(&func, &scope);
            assert_eq!(
                ti.neutral_type, "int32",
                "{} should return int32 for int32 literal input",
                fname
            );
        }
    }

    #[test]
    fn test_math_functions_ceil_floor() {
        let catalog = empty_catalog();
        let scope = empty_scope();
        for fname in &["ceil", "ceiling", "floor"] {
            let mut analyzer = make_analyzer(&catalog);
            let func = make_func(fname, vec![int_literal()]);
            let ti = analyzer.infer_function_type(&func, &scope);
            assert_eq!(ti.neutral_type, "int32", "{} preserves input type", fname);
        }
    }

    #[test]
    fn test_math_functions_round() {
        let catalog = empty_catalog();
        let mut analyzer = make_analyzer(&catalog);
        let scope = empty_scope();
        let func = make_func("round", vec![int_literal()]);
        let ti = analyzer.infer_function_type(&func, &scope);
        assert_eq!(ti.neutral_type, "decimal");
    }

    #[test]
    fn test_math_functions_power_sqrt() {
        let catalog = empty_catalog();
        let scope = empty_scope();
        for fname in &["power", "sqrt", "cbrt", "log", "ln", "exp", "random"] {
            let mut analyzer = make_analyzer(&catalog);
            let func = make_func(fname, vec![int_literal()]);
            let ti = analyzer.infer_function_type(&func, &scope);
            assert_eq!(ti.neutral_type, "float64", "{} should return float64", fname);
            assert!(!ti.nullable, "{} should not be nullable", fname);
        }
    }

    #[test]
    fn test_now_returns_datetime_tz() {
        let catalog = empty_catalog();
        let mut analyzer = make_analyzer(&catalog);
        let scope = empty_scope();
        let func = make_no_arg_func("now");
        let ti = analyzer.infer_function_type(&func, &scope);
        assert_eq!(ti.neutral_type, "datetime_tz");
        assert!(!ti.nullable);
    }

    #[test]
    fn test_current_date_returns_date() {
        let catalog = empty_catalog();
        let mut analyzer = make_analyzer(&catalog);
        let scope = empty_scope();
        let func = make_no_arg_func("current_date");
        let ti = analyzer.infer_function_type(&func, &scope);
        assert_eq!(ti.neutral_type, "date");
        assert!(!ti.nullable);
    }

    #[test]
    fn test_extract_function_name_form_postgresql_returns_decimal() {
        // PostgreSQL 14+ types `EXTRACT` as `numeric` -- see #123. The
        // function-call spelling gets the same dialect-aware answer as the
        // `Expr::Extract` AST node.
        let catalog = empty_catalog();
        let mut analyzer = make_analyzer(&catalog);
        let scope = empty_scope();
        let func = make_func("extract", vec![string_literal("year")]);
        let ti = analyzer.infer_function_type(&func, &scope);
        assert_eq!(ti.neutral_type, "decimal");
    }

    #[test]
    fn test_extract_function_name_form_mysql_returns_int64() {
        let catalog = empty_catalog_with_dialect(crate::dialect::SqlDialect::MySQL);
        let mut analyzer = make_analyzer(&catalog);
        let scope = empty_scope();
        let func = make_func("extract", vec![string_literal("year")]);
        let ti = analyzer.infer_function_type(&func, &scope);
        assert_eq!(ti.neutral_type, "int64");
    }

    #[test]
    fn test_date_part_function_always_returns_float64() {
        // `date_part(text, source)` is a distinct PostgreSQL function from
        // `EXTRACT` and always returns `double precision`, on every version
        // -- the PG14+ `numeric` change applies only to `EXTRACT` (#123).
        let catalog = empty_catalog();
        let mut analyzer = make_analyzer(&catalog);
        let scope = empty_scope();
        let func = make_func("date_part", vec![string_literal("year"), string_literal("2024-01-01")]);
        let ti = analyzer.infer_function_type(&func, &scope);
        assert_eq!(ti.neutral_type, "float64");
    }

    #[test]
    fn test_date_trunc_with_two_args() {
        let catalog = empty_catalog();
        let mut analyzer = make_analyzer(&catalog);
        let scope = empty_scope();
        let func = make_func(
            "date_trunc",
            vec![string_literal("month"), string_literal("2024-01-01")],
        );
        let ti = analyzer.infer_function_type(&func, &scope);
        assert_eq!(ti.neutral_type, "string");
    }

    #[test]
    fn test_age_returns_interval() {
        let catalog = empty_catalog();
        let mut analyzer = make_analyzer(&catalog);
        let scope = empty_scope();
        let func = make_no_arg_func("age");
        let ti = analyzer.infer_function_type(&func, &scope);
        assert_eq!(ti.neutral_type, "interval");
        assert!(!ti.nullable);
    }

    #[test]
    fn test_row_number_returns_int64() {
        let catalog = empty_catalog();
        let mut analyzer = make_analyzer(&catalog);
        let scope = empty_scope();
        let func = make_no_arg_func("row_number");
        let ti = analyzer.infer_function_type(&func, &scope);
        assert_eq!(ti.neutral_type, "int64");
        assert!(!ti.nullable);
    }

    #[test]
    fn test_rank_dense_rank_ntile() {
        let catalog = empty_catalog();
        let scope = empty_scope();
        for fname in &["rank", "dense_rank", "ntile", "cume_dist", "percent_rank"] {
            let mut analyzer = make_analyzer(&catalog);
            let func = make_no_arg_func(fname);
            let ti = analyzer.infer_function_type(&func, &scope);
            assert_eq!(ti.neutral_type, "int64", "{} should return int64", fname);
            assert!(!ti.nullable, "{} should not be nullable", fname);
        }
    }

    #[test]
    fn test_lag_lead_nullable() {
        let catalog = empty_catalog();
        let scope = empty_scope();
        for fname in &["lag", "lead"] {
            let mut analyzer = make_analyzer(&catalog);
            let func = make_func(fname, vec![int_literal()]);
            let ti = analyzer.infer_function_type(&func, &scope);
            assert_eq!(ti.neutral_type, "int32", "{} should pass through input type", fname);
            assert!(ti.nullable, "{} should be nullable", fname);
        }
    }

    #[test]
    fn test_lag_lead_three_args_non_null_default_and_source_is_non_null() {
        let catalog = empty_catalog();
        for fname in &["lag", "lead"] {
            let mut analyzer = make_analyzer(&catalog);
            let scope = scope_with_column("int64");
            let func = make_window_func(fname, vec![col_expr("c"), int_literal(), int_literal()]);
            let ti = analyzer.infer_function_type(&func, &scope);
            assert!(
                !ti.nullable,
                "{} with a non-null default and non-null tracked expr should not be nullable",
                fname
            );
        }
    }

    #[test]
    fn test_lag_lead_two_args_stays_nullable_even_when_source_non_null() {
        let catalog = empty_catalog();
        for fname in &["lag", "lead"] {
            let mut analyzer = make_analyzer(&catalog);
            let scope = scope_with_column("int64");
            let func = make_window_func(fname, vec![col_expr("c"), int_literal()]);
            let ti = analyzer.infer_function_type(&func, &scope);
            assert!(
                ti.nullable,
                "{} without a default must stay nullable at partition boundaries",
                fname
            );
        }
    }

    #[test]
    fn test_lag_lead_three_args_nullable_source_stays_nullable() {
        let catalog = empty_catalog();
        for fname in &["lag", "lead"] {
            let mut analyzer = make_analyzer(&catalog);
            let scope = scope_with_nullable_column("int64");
            let func = make_window_func(fname, vec![col_expr("c"), int_literal(), int_literal()]);
            let ti = analyzer.infer_function_type(&func, &scope);
            assert!(
                ti.nullable,
                "{} must stay nullable when the tracked expression is nullable, even with a default",
                fname
            );
        }
    }

    #[test]
    fn test_lag_lead_three_args_null_default_stays_nullable() {
        let catalog = empty_catalog();
        for fname in &["lag", "lead"] {
            let mut analyzer = make_analyzer(&catalog);
            let scope = scope_with_column("int64");
            let func = make_window_func(fname, vec![col_expr("c"), int_literal(), null_literal()]);
            let ti = analyzer.infer_function_type(&func, &scope);
            assert!(
                ti.nullable,
                "{} with an explicit NULL default should be nullable",
                fname
            );
        }
    }

    #[test]
    fn test_lag_lead_ignore_nulls_postfix_bails_out_to_nullable() {
        let catalog = empty_catalog();
        for fname in &["lag", "lead"] {
            let mut analyzer = make_analyzer(&catalog);
            let scope = scope_with_column("int64");
            let mut func = make_window_func(fname, vec![col_expr("c"), int_literal(), int_literal()]);
            func.null_treatment = Some(NullTreatment::IgnoreNulls);
            let ti = analyzer.infer_function_type(&func, &scope);
            assert!(
                ti.nullable,
                "{} with IGNORE NULLS must stay nullable even with a non-null default",
                fname
            );
        }
    }

    #[test]
    fn test_lag_lead_ignore_nulls_argument_clause_bails_out_to_nullable() {
        let catalog = empty_catalog();
        for fname in &["lag", "lead"] {
            let mut analyzer = make_analyzer(&catalog);
            let scope = scope_with_column("int64");
            let mut func = make_window_func(fname, vec![col_expr("c"), int_literal(), int_literal()]);
            if let FunctionArguments::List(arg_list) = &mut func.args {
                arg_list
                    .clauses
                    .push(FunctionArgumentClause::IgnoreOrRespectNulls(NullTreatment::IgnoreNulls));
            }
            let ti = analyzer.infer_function_type(&func, &scope);
            assert!(
                ti.nullable,
                "{} with an in-argument-list IGNORE NULLS clause must stay nullable",
                fname
            );
        }
    }

    #[test]
    fn test_json_build_object() {
        let catalog = empty_catalog();
        let mut analyzer = make_analyzer(&catalog);
        let scope = empty_scope();
        let func = make_no_arg_func("json_build_object");
        let ti = analyzer.infer_function_type(&func, &scope);
        assert_eq!(ti.neutral_type, "json");
        assert!(!ti.nullable);
    }

    #[test]
    fn test_set_config_returns_non_nullable_string() {
        let catalog = empty_catalog();
        let mut analyzer = make_analyzer(&catalog);
        let scope = empty_scope();
        let func = make_func(
            "set_config",
            vec![string_literal("lock_timeout"), string_literal("5s"), int_literal()],
        );
        let ti = analyzer.infer_function_type(&func, &scope);
        assert_eq!(ti.neutral_type, "string");
        assert!(!ti.nullable);
    }

    #[test]
    fn test_current_setting_is_non_nullable_without_missing_ok() {
        let catalog = empty_catalog();
        let mut analyzer = make_analyzer(&catalog);
        let scope = empty_scope();
        let func = make_func("current_setting", vec![string_literal("lock_timeout")]);
        let ti = analyzer.infer_function_type(&func, &scope);
        assert_eq!(ti.neutral_type, "string");
        assert!(!ti.nullable);
    }

    #[test]
    fn test_current_setting_with_missing_ok_is_nullable() {
        let catalog = empty_catalog();
        let mut analyzer = make_analyzer(&catalog);
        let scope = empty_scope();
        let func = make_func("current_setting", vec![string_literal("app.tenant"), int_literal()]);
        let ti = analyzer.infer_function_type(&func, &scope);
        assert_eq!(ti.neutral_type, "string");
        assert!(ti.nullable);
    }

    #[test]
    fn test_advisory_lock_functions_return_the_documented_type() {
        const VOID: &[&str] = &[
            "pg_advisory_lock",
            "pg_advisory_lock_shared",
            "pg_advisory_xact_lock",
            "pg_advisory_xact_lock_shared",
        ];
        const BOOLEAN: &[&str] = &[
            "pg_try_advisory_lock",
            "pg_try_advisory_lock_shared",
            "pg_try_advisory_xact_lock",
            "pg_try_advisory_xact_lock_shared",
            "pg_advisory_unlock",
            "pg_advisory_unlock_shared",
        ];
        let catalog = empty_catalog();
        let scope = empty_scope();
        let expected = VOID
            .iter()
            .map(|name| (*name, "void"))
            .chain(BOOLEAN.iter().map(|name| (*name, "bool")));
        for (name, neutral_type) in expected {
            for args in [vec![int_literal()], vec![int_literal(), int_literal()]] {
                let mut analyzer = make_analyzer(&catalog);
                let ti = analyzer.infer_function_type(&make_func(name, args), &scope);
                assert_eq!(ti.neutral_type, neutral_type, "{name}");
                assert!(!ti.nullable, "{name} never returns NULL");
            }
        }
    }

    #[test]
    fn test_advisory_unlock_all_returns_non_nullable_void() {
        let catalog = empty_catalog();
        let mut analyzer = make_analyzer(&catalog);
        let ti = analyzer.infer_function_type(&make_no_arg_func("pg_advisory_unlock_all"), &empty_scope());
        assert_eq!(ti.neutral_type, "void");
        assert!(!ti.nullable);
    }

    #[test]
    fn test_gen_random_uuid() {
        let catalog = empty_catalog();
        let mut analyzer = make_analyzer(&catalog);
        let scope = empty_scope();
        let func = make_no_arg_func("gen_random_uuid");
        let ti = analyzer.infer_function_type(&func, &scope);
        assert_eq!(ti.neutral_type, "uuid");
        assert!(!ti.nullable);
    }

    /// The scope has to carry the column this resolves: against an empty scope `x`
    /// names nothing, and a bare identifier that resolves against no source is the
    /// `UNKNOWN_COLUMN` error PostgreSQL reports too -- not an input from which
    /// COALESCE's fallback literal should be allowed to infer a type (#223).
    #[test]
    fn test_coalesce_with_literal_is_not_nullable() {
        let catalog = empty_catalog();
        let mut analyzer = make_analyzer(&catalog);
        let scope = scope_with_nullable_column("string");
        let func = make_func("coalesce", vec![col_expr("c"), string_literal("default")]);
        let ti = analyzer.infer_function_type(&func, &scope);
        assert_eq!(ti.neutral_type, "string");
        assert!(!ti.nullable, "coalesce with a literal fallback should not be nullable");
    }

    #[test]
    fn coalesce_with_an_empty_string_fallback_is_nullable_on_oracle() {
        // Oracle stores `''` as NULL, so the fallback is itself NULL and
        // COALESCE really can return NULL. Inferring this non-nullable made
        // codegen emit a non-optional field that the driver then could not
        // decode -- caught by the live Oracle conformance leg as an A2
        // soundness failure, see
        // `testing_data/nullability_live/coalesce_non_null/live_coalesce_with_empty_string_default_is_null_on_oracle.json`.
        let catalog = empty_catalog_with_dialect(crate::dialect::SqlDialect::Oracle);
        let mut analyzer = make_analyzer(&catalog);
        let scope = empty_scope();
        let func = make_func("coalesce", vec![col_expr("x"), string_literal("")]);
        let ti = analyzer.infer_function_type(&func, &scope);
        assert!(
            ti.nullable,
            "on Oracle an empty-string COALESCE fallback proves nothing about nullability"
        );
    }

    #[test]
    fn coalesce_with_an_empty_string_fallback_is_not_nullable_off_oracle() {
        // The counterpart the Oracle branch must not overreach into: every
        // other engine keeps `''` distinct from NULL, so the fallback does
        // guarantee non-NULL there and marking it nullable would be a
        // gratuitous `Option` in generated code for five of six engines.
        for dialect in [
            crate::dialect::SqlDialect::PostgreSQL,
            crate::dialect::SqlDialect::MySQL,
            crate::dialect::SqlDialect::SQLite,
            crate::dialect::SqlDialect::MsSql,
            crate::dialect::SqlDialect::Snowflake,
        ] {
            let catalog = empty_catalog_with_dialect(dialect);
            let mut analyzer = make_analyzer(&catalog);
            let scope = empty_scope();
            let func = make_func("coalesce", vec![col_expr("x"), string_literal("")]);
            let ti = analyzer.infer_function_type(&func, &scope);
            assert!(
                !ti.nullable,
                "{dialect:?} keeps '' distinct from NULL, so the fallback guarantees non-NULL"
            );
        }
    }

    #[test]
    fn a_non_empty_string_fallback_is_still_non_nullable_on_oracle() {
        // The Oracle branch is about the *empty* literal only: `''` is NULL
        // there, `'none'` is not. Widening it to every string literal would
        // make every COALESCE on Oracle nullable.
        let catalog = empty_catalog_with_dialect(crate::dialect::SqlDialect::Oracle);
        let mut analyzer = make_analyzer(&catalog);
        let scope = empty_scope();
        let func = make_func("coalesce", vec![col_expr("x"), string_literal("none")]);
        let ti = analyzer.infer_function_type(&func, &scope);
        assert!(!ti.nullable, "a non-empty literal fallback is non-NULL on Oracle too");
    }

    #[test]
    fn test_nullif_always_nullable() {
        let catalog = empty_catalog();
        let mut analyzer = make_analyzer(&catalog);
        let scope = empty_scope();
        let func = make_func("nullif", vec![int_literal(), int_literal()]);
        let ti = analyzer.infer_function_type(&func, &scope);
        assert_eq!(ti.neutral_type, "int32");
        assert!(ti.nullable, "nullif should always be nullable");
    }

    #[test]
    fn test_min_max_nullable_non_window() {
        let catalog = empty_catalog();
        let scope = empty_scope();
        for fname in &["min", "max"] {
            let mut analyzer = make_analyzer(&catalog);
            let func = make_func(fname, vec![int_literal()]);
            let ti = analyzer.infer_function_type(&func, &scope);
            assert_eq!(ti.neutral_type, "int32", "{} should preserve input type", fname);
            assert!(ti.nullable, "{} (non-window) should be nullable", fname);
        }
    }

    #[test]
    fn test_unknown_function() {
        let catalog = empty_catalog();
        let mut analyzer = make_analyzer(&catalog);
        let scope = empty_scope();
        let func = make_no_arg_func("my_custom_function");
        let ti = analyzer.infer_function_type(&func, &scope);
        assert_eq!(ti.neutral_type, "__unknown_func__:my_custom_function");
    }

    #[test]
    fn test_nextval_returns_int64() {
        let catalog = empty_catalog();
        let mut analyzer = make_analyzer(&catalog);
        let scope = empty_scope();
        let func = make_func("nextval", vec![string_literal("seq")]);
        let ti = analyzer.infer_function_type(&func, &scope);
        assert_eq!(ti.neutral_type, "int64");
        assert!(!ti.nullable);
    }

    fn make_func_with_arg_exprs(name: &str, args: Vec<FunctionArgExpr>) -> ast::Function {
        let mut f = make_func(name, Vec::new());
        f.args = FunctionArguments::List(FunctionArgumentList {
            args: args.into_iter().map(FunctionArg::Unnamed).collect(),
            duplicate_treatment: None,
            clauses: Vec::new(),
        });
        f
    }

    fn qualified_wildcard(qualifier: &str) -> FunctionArgExpr {
        FunctionArgExpr::QualifiedWildcard(ObjectName(vec![ObjectNamePart::Identifier(Ident::new(qualifier))]))
    }

    /// Pins `get_function_args` to still drop wildcard args entirely — the
    /// contract `get_function_arg_shapes` was added alongside, not in place
    /// of, it (see the doc comment on `get_function_arg_shapes`).
    #[test]
    fn test_get_function_args_still_drops_wildcards() {
        let catalog = empty_catalog();
        let analyzer = make_analyzer(&catalog);
        let func = make_func_with_arg_exprs("json_agg", vec![qualified_wildcard("o")]);
        assert_eq!(analyzer.get_function_args(&func), Vec::<Expr>::new());
    }

    #[test]
    fn test_get_function_arg_shapes_qualified_wildcard_resolves_relation() {
        let catalog = empty_catalog();
        let analyzer = make_analyzer(&catalog);
        let scope = scope_with_source_alias("o", "orders");
        let func = make_func_with_arg_exprs("json_agg", vec![qualified_wildcard("o")]);
        let shapes = analyzer.get_function_arg_shapes(&func, &scope);
        assert_eq!(shapes.len(), 1);
        assert!(matches!(&shapes[0], FuncArgShape::Relation(alias) if alias == "o"));
    }

    /// `add_table_factor_to_scope` (`scope.rs`) always lowercases an
    /// unquoted table alias when it builds `ScopeSource.alias`, so `FROM
    /// orders O` still stores `alias: "o"`. `json_agg(O.*)`, written with the
    /// alias's original case, must resolve against that lowercased scope
    /// entry rather than degrading to `Wildcard`.
    #[test]
    fn test_get_function_arg_shapes_qualified_wildcard_uppercase_alias_resolves_relation() {
        let catalog = empty_catalog();
        let analyzer = make_analyzer(&catalog);
        let scope = scope_with_source_alias("o", "orders");
        let func = make_func_with_arg_exprs("json_agg", vec![qualified_wildcard("O")]);
        let shapes = analyzer.get_function_arg_shapes(&func, &scope);
        assert_eq!(shapes.len(), 1);
        assert!(matches!(&shapes[0], FuncArgShape::Relation(alias) if alias == "o"));
    }

    /// Same as above for the bare-identifier form: `json_agg(O)` against a
    /// scope built from `FROM orders O` (alias stored lowercased as `"o"`).
    #[test]
    fn test_get_function_arg_shapes_bare_identifier_uppercase_alias_is_relation() {
        let catalog = empty_catalog();
        let analyzer = make_analyzer(&catalog);
        let scope = scope_with_source_alias("o", "orders");
        let func = make_func_with_arg_exprs("json_agg", vec![FunctionArgExpr::Expr(col_expr("O"))]);
        let shapes = analyzer.get_function_arg_shapes(&func, &scope);
        assert_eq!(shapes.len(), 1);
        assert!(matches!(&shapes[0], FuncArgShape::Relation(alias) if alias == "o"));
    }

    #[test]
    fn test_get_function_arg_shapes_qualified_wildcard_unresolved_is_wildcard() {
        let catalog = empty_catalog();
        let analyzer = make_analyzer(&catalog);
        let scope = empty_scope();
        let func = make_func_with_arg_exprs("json_agg", vec![qualified_wildcard("o")]);
        let shapes = analyzer.get_function_arg_shapes(&func, &scope);
        assert_eq!(shapes.len(), 1);
        assert!(matches!(&shapes[0], FuncArgShape::Wildcard));
    }

    #[test]
    fn test_get_function_arg_shapes_bare_wildcard() {
        let catalog = empty_catalog();
        let analyzer = make_analyzer(&catalog);
        let scope = empty_scope();
        let func = make_func_with_arg_exprs("count", vec![FunctionArgExpr::Wildcard]);
        let shapes = analyzer.get_function_arg_shapes(&func, &scope);
        assert_eq!(shapes.len(), 1);
        assert!(matches!(&shapes[0], FuncArgShape::Wildcard));
    }

    #[test]
    fn test_get_function_arg_shapes_wildcard_with_options() {
        let catalog = empty_catalog();
        let analyzer = make_analyzer(&catalog);
        let scope = empty_scope();
        let func = make_func_with_arg_exprs(
            "count",
            vec![FunctionArgExpr::WildcardWithOptions(
                WildcardAdditionalOptions::default(),
            )],
        );
        let shapes = analyzer.get_function_arg_shapes(&func, &scope);
        assert_eq!(shapes.len(), 1);
        assert!(matches!(&shapes[0], FuncArgShape::Wildcard));
    }

    /// `json_agg(o)` where `o` is a scope source alias, not a column, must
    /// resolve as `Relation("o")` rather than falling into
    /// `Expr::Identifier` (which would resolve to `__unknown_col__:o` today).
    #[test]
    fn test_get_function_arg_shapes_bare_identifier_matching_alias_is_relation() {
        let catalog = empty_catalog();
        let analyzer = make_analyzer(&catalog);
        let scope = scope_with_source_alias("o", "orders");
        let func = make_func_with_arg_exprs("json_agg", vec![FunctionArgExpr::Expr(col_expr("o"))]);
        let shapes = analyzer.get_function_arg_shapes(&func, &scope);
        assert_eq!(shapes.len(), 1);
        assert!(matches!(&shapes[0], FuncArgShape::Relation(alias) if alias == "o"));
    }

    /// A bare identifier that is also a real column name must NOT be
    /// reclassified as a relation, even if some other source in scope
    /// happens to share the same alias — column identity wins.
    #[test]
    fn test_get_function_arg_shapes_bare_identifier_matching_column_stays_expr() {
        let catalog = empty_catalog();
        let analyzer = make_analyzer(&catalog);
        // `t` is both a source alias (via scope_with_column) and, separately,
        // a column named "c" lives on it; use a name ("c") that collides with
        // the column instead of the alias to prove column identity wins.
        let mut scope = scope_with_column("string");
        scope.sources[0].alias = "c".to_string();
        scope.sources[0].table_name = "c".to_string();
        let func = make_func_with_arg_exprs("json_agg", vec![FunctionArgExpr::Expr(col_expr("c"))]);
        let shapes = analyzer.get_function_arg_shapes(&func, &scope);
        assert_eq!(shapes.len(), 1);
        assert!(
            matches!(&shapes[0], FuncArgShape::Expr(e) if matches!(e.as_ref(), Expr::Identifier(ident) if ident.value == "c"))
        );
    }

    #[test]
    fn test_get_function_arg_shapes_plain_expr_unaffected() {
        let catalog = empty_catalog();
        let analyzer = make_analyzer(&catalog);
        let scope = empty_scope();
        let func = make_func_with_arg_exprs("sum", vec![FunctionArgExpr::Expr(int_literal())]);
        let shapes = analyzer.get_function_arg_shapes(&func, &scope);
        assert_eq!(shapes.len(), 1);
        assert!(matches!(&shapes[0], FuncArgShape::Expr(e) if matches!(e.as_ref(), Expr::Value(_))));
    }

    /// `jsonb_agg` must take the same nested-aggregate path as `json_agg`:
    /// same `array<>` wrapper, same nullable column.
    #[test]
    fn test_jsonb_agg_relation_arg_infers_nested_array() {
        let catalog = empty_catalog();
        let mut analyzer = make_analyzer(&catalog);
        let scope = scope_with_source_alias("o", "orders");
        let func = make_func_with_arg_exprs("jsonb_agg", vec![qualified_wildcard("o")]);
        let ti = analyzer.infer_function_type(&func, &scope);
        assert_eq!(ti.neutral_type, "json_nested<array<__nested__0>>");
        assert!(ti.nullable, "an aggregate over zero rows is SQL NULL");
    }

    /// A scope source with an arbitrary set of `(name, neutral_type,
    /// base_nullable)` columns and a settable `nullable_from_join` -- the
    /// nested-aggregate FILTER/inline-field-list tests below need both
    /// multi-column relations and an outer-join-widened source, neither of
    /// which `scope_with_source_alias`'s fixed one-column, never-nullable
    /// shape can express.
    fn scope_with_relation_columns(alias: &str, columns: Vec<(&str, &str, bool)>, nullable_from_join: bool) -> Scope {
        Scope {
            sources: vec![ScopeSource::new(
                alias,
                alias,
                columns
                    .into_iter()
                    .map(|(name, neutral_type, base_nullable)| ScopeColumn::new(name, neutral_type, base_nullable))
                    .collect(),
                nullable_from_join,
            )],
        }
    }

    fn qualified_col(qualifier: &str, name: &str) -> Expr {
        Expr::CompoundIdentifier(vec![Ident::new(qualifier), Ident::new(name)])
    }

    fn func_call(name: &str, args: Vec<Expr>) -> Expr {
        Expr::Function(make_func(name, args))
    }

    fn with_filter(mut f: ast::Function, filter: Expr) -> ast::Function {
        f.filter = Some(Box::new(filter));
        f
    }

    /// #78: `json_agg(json_build_object('id', o.id, 'total', o.total))` --
    /// the form people write when the columns they want are not a whole
    /// table -- must synthesize an inline field list instead of falling
    /// back to flat `json`. Mutation: deleting the `FuncArgShape::Expr`
    /// branch (or its `wrap == WrapArray::Yes` guard) in
    /// `infer_nested_aggregate_type` makes this assert `"json"` instead.
    #[test]
    fn test_json_agg_json_build_object_infers_inline_field_list() {
        let catalog = empty_catalog();
        let mut analyzer = make_analyzer(&catalog);
        let scope = scope_with_relation_columns("o", vec![("id", "int64", false), ("total", "decimal", false)], false);
        let func = make_func_with_arg_exprs(
            "json_agg",
            vec![FunctionArgExpr::Expr(func_call(
                "json_build_object",
                vec![
                    string_literal("id"),
                    qualified_col("o", "id"),
                    string_literal("total"),
                    qualified_col("o", "total"),
                ],
            ))],
        );
        let ti = analyzer.infer_function_type(&func, &scope);
        assert_eq!(ti.neutral_type, "json_nested<array<__nested__0>>");
        assert!(ti.nullable, "an aggregate over zero rows is SQL NULL");
        assert_eq!(analyzer.pending_nested.len(), 1);
        assert_eq!(
            analyzer.pending_nested[0].fields,
            vec![
                NestedFieldInfo {
                    name: "id".to_string(),
                    neutral_type: "int64".to_string(),
                    nullable: false,
                },
                NestedFieldInfo {
                    name: "total".to_string(),
                    neutral_type: "decimal".to_string(),
                    nullable: false,
                },
            ]
        );
    }

    /// `jsonb_agg`/`jsonb_build_object` must take the same inline path as
    /// their `json_*` counterparts. Mutation: matching only
    /// `"json_build_object"` (not `"jsonb_build_object"`) in
    /// `inline_json_object_fields` makes this fall back to flat `json`.
    #[test]
    fn test_jsonb_agg_jsonb_build_object_infers_inline_field_list() {
        let catalog = empty_catalog();
        let mut analyzer = make_analyzer(&catalog);
        let scope = scope_with_relation_columns("o", vec![("id", "int64", false)], false);
        let func = make_func_with_arg_exprs(
            "jsonb_agg",
            vec![FunctionArgExpr::Expr(func_call(
                "jsonb_build_object",
                vec![string_literal("id"), qualified_col("o", "id")],
            ))],
        );
        let ti = analyzer.infer_function_type(&func, &scope);
        assert_eq!(ti.neutral_type, "json_nested<array<__nested__0>>");
    }

    /// Field-level nullability must follow each value expression's own
    /// inferred type, not be hardcoded. Mutation: hardcoding `nullable:
    /// false` (or `true`) in `inline_json_object_fields` makes one of these
    /// two assertions fail.
    #[test]
    fn test_json_agg_json_build_object_field_nullability_follows_value_expr() {
        let catalog = empty_catalog();
        let mut analyzer = make_analyzer(&catalog);
        let scope = scope_with_relation_columns("o", vec![("id", "int64", false), ("note", "string", true)], false);
        let func = make_func_with_arg_exprs(
            "json_agg",
            vec![FunctionArgExpr::Expr(func_call(
                "json_build_object",
                vec![
                    string_literal("id"),
                    qualified_col("o", "id"),
                    string_literal("note"),
                    qualified_col("o", "note"),
                ],
            ))],
        );
        let _ti = analyzer.infer_function_type(&func, &scope);
        let fields = &analyzer.pending_nested[0].fields;
        assert!(!fields[0].nullable, "id is NOT NULL in the schema");
        assert!(fields[1].nullable, "note is nullable in the schema");
    }

    /// The defining contrast with the relation-argument path: confirmed
    /// against PostgreSQL 16, `json_build_object` is not strict (#78), so
    /// even when `o` sits on the nullable side of a LEFT JOIN the *element*
    /// it builds is never `null` -- only the individual fields inside it
    /// are (`[{"id": null}]`, never `[null]`, for an unmatched LEFT JOIN
    /// row). Mutation: reusing the relation-arg path's `elements_nullable`
    /// computation for this shape wraps the element in `nullable<>` and the
    /// first assert fails; computing fields from schema instead of
    /// `infer_expr_type` (losing the outer-join fold-in) makes the second
    /// assert fail.
    #[test]
    fn test_json_agg_json_build_object_element_never_nullable_across_outer_join() {
        let catalog = empty_catalog();
        let mut analyzer = make_analyzer(&catalog);
        let scope = scope_with_relation_columns("o", vec![("id", "int64", false)], true);
        let func = make_func_with_arg_exprs(
            "json_agg",
            vec![FunctionArgExpr::Expr(func_call(
                "json_build_object",
                vec![string_literal("id"), qualified_col("o", "id")],
            ))],
        );
        let ti = analyzer.infer_function_type(&func, &scope);
        assert_eq!(
            ti.neutral_type, "json_nested<array<__nested__0>>",
            "the element must never be wrapped in nullable<>, even across an outer join"
        );
        assert!(
            analyzer.pending_nested[0].fields[0].nullable,
            "the field itself must pick up the outer join's nullability instead"
        );
    }

    /// A computed (non-literal) key has no field name available at analyze
    /// time, so there is no fixed field set to synthesize a struct from --
    /// the same reasoning `json_object_agg`'s arm applies to its whole
    /// call. Mutation: accepting any expression as a key (e.g. via
    /// `expr_to_name`) instead of requiring a string literal makes this
    /// synthesize a struct instead of falling back.
    #[test]
    fn test_json_agg_json_build_object_non_literal_key_falls_back_to_flat_json() {
        let catalog = empty_catalog();
        let mut analyzer = make_analyzer(&catalog);
        let scope = scope_with_relation_columns("o", vec![("k", "string", false), ("v", "string", false)], false);
        let func = make_func_with_arg_exprs(
            "json_agg",
            vec![FunctionArgExpr::Expr(func_call(
                "json_build_object",
                vec![qualified_col("o", "k"), qualified_col("o", "v")],
            ))],
        );
        let ti = analyzer.infer_function_type(&func, &scope);
        assert_eq!(
            ti.neutral_type, "json",
            "a computed key has no fixed field name to synthesize a struct from"
        );
        assert!(analyzer.pending_nested.is_empty());
    }

    /// A malformed (odd-arity) `json_build_object` call must not panic and
    /// must not synthesize a partial struct. Mutation: removing the
    /// `args.len() % 2 != 0` guard in `inline_json_object_fields` either
    /// panics on the unpaired chunk or silently drops the last key.
    #[test]
    fn test_json_agg_json_build_object_odd_arg_count_falls_back_to_flat_json() {
        let catalog = empty_catalog();
        let mut analyzer = make_analyzer(&catalog);
        let scope = empty_scope();
        let func = make_func_with_arg_exprs(
            "json_agg",
            vec![FunctionArgExpr::Expr(func_call(
                "json_build_object",
                vec![string_literal("id")],
            ))],
        );
        let ti = analyzer.infer_function_type(&func, &scope);
        assert_eq!(ti.neutral_type, "json");
    }

    /// Unresolvable field values must fail analysis by name instead of
    /// leaking an internal marker into the nested struct's field list --
    /// `reject_unresolved_columns` only walks top-level output columns, so
    /// a marker embedded in a nested field would otherwise reach codegen
    /// unexplained (#223). Mutation: deleting the `unresolved_type_error`
    /// check in `infer_inline_object_aggregate_type` leaves `type_errors`
    /// empty and registers the struct anyway.
    #[test]
    fn test_json_agg_json_build_object_unresolved_field_reports_type_error_not_marker() {
        let catalog = empty_catalog();
        let mut analyzer = make_analyzer(&catalog);
        let scope = scope_with_relation_columns("o", vec![("id", "int64", false)], false);
        let func = make_func_with_arg_exprs(
            "json_agg",
            vec![FunctionArgExpr::Expr(func_call(
                "json_build_object",
                vec![string_literal("bad"), qualified_col("o", "nonexistent")],
            ))],
        );
        let _ti = analyzer.infer_function_type(&func, &scope);
        assert_eq!(analyzer.type_errors.len(), 1);
        assert!(
            analyzer.type_errors[0].contains("nonexistent"),
            "must name the unresolvable column, not just fail silently: {}",
            analyzer.type_errors[0]
        );
        assert!(
            analyzer.pending_nested.is_empty(),
            "no struct should be registered for a rejected field list"
        );
    }

    /// Baseline (no FILTER): confirmed against PostgreSQL 16, an outer join
    /// with no matching row still produces the phantom `[null]` element for
    /// `json_agg(o.*)`. No existing test exercised `nullable_from_join:
    /// true` for this path before #78; this is the control
    /// `test_json_agg_relation_filter_is_not_null_suppresses_element_nullability`
    /// is contrasted against. Mutation: hardcoding `elements_nullable` to
    /// `false` makes this assert the wrong (unwrapped) type.
    #[test]
    fn test_json_agg_relation_arg_wraps_nullable_element_across_outer_join_without_filter() {
        let catalog = empty_catalog();
        let mut analyzer = make_analyzer(&catalog);
        let scope = scope_with_relation_columns("o", vec![("id", "int64", false)], true);
        let func = make_func_with_arg_exprs("json_agg", vec![qualified_wildcard("o")]);
        let ti = analyzer.infer_function_type(&func, &scope);
        assert_eq!(
            ti.neutral_type, "json_nested<array<nullable<__nested__0>>>",
            "without FILTER, an outer join can still produce the phantom [null] element"
        );
    }

    /// #78: `json_agg(o.*) FILTER (WHERE o.id IS NOT NULL)` is the standard
    /// idiom for suppressing the `[null]` element an outer join miss
    /// otherwise produces -- confirmed against PostgreSQL 16 (see the
    /// `filter_excludes_phantom` comment in `infer_nested_aggregate_type`
    /// for the exact queries and results). Mutation: deleting the
    /// `filter_excludes_phantom` check, or making
    /// `filter_excludes_null_relation` always return `false`, leaves the
    /// `nullable<>` wrapper and this assert fails.
    #[test]
    fn test_json_agg_relation_filter_is_not_null_suppresses_element_nullability() {
        let catalog = empty_catalog();
        let mut analyzer = make_analyzer(&catalog);
        let scope = scope_with_relation_columns("o", vec![("id", "int64", false)], true);
        let func = with_filter(
            make_func_with_arg_exprs("json_agg", vec![qualified_wildcard("o")]),
            Expr::IsNotNull(Box::new(qualified_col("o", "id"))),
        );
        let ti = analyzer.infer_function_type(&func, &scope);
        assert_eq!(ti.neutral_type, "json_nested<array<__nested__0>>");
    }

    /// A FILTER clause that isn't the recognized `IS NOT NULL` idiom must
    /// not suppress nullability -- proving an arbitrary filter excludes the
    /// phantom row is out of scope (see the comment next to
    /// `elements_nullable`). Mutation: recognizing any non-`None` `FILTER`
    /// clause (e.g. `func.filter.is_some()` alone) instead of inspecting
    /// its shape makes this drop the `nullable<>` wrapper.
    #[test]
    fn test_json_agg_relation_filter_unrelated_condition_leaves_element_nullable() {
        let catalog = empty_catalog();
        let mut analyzer = make_analyzer(&catalog);
        let scope = scope_with_relation_columns("o", vec![("id", "int64", false), ("total", "decimal", false)], true);
        let func = with_filter(
            make_func_with_arg_exprs("json_agg", vec![qualified_wildcard("o")]),
            Expr::BinaryOp {
                left: Box::new(qualified_col("o", "total")),
                op: BinaryOperator::Gt,
                right: Box::new(int_literal()),
            },
        );
        let ti = analyzer.infer_function_type(&func, &scope);
        assert_eq!(
            ti.neutral_type, "json_nested<array<nullable<__nested__0>>>",
            "a filter that isn't the recognized `IS NOT NULL` idiom must stay conservative"
        );
    }

    /// `AND`-conjoined filters must still be recognized when one conjunct
    /// is the `IS NOT NULL` idiom -- `AND` only narrows the row set, so a
    /// passing row still proves the conjunct true. Mutation: deleting the
    /// `BinaryOp { op: And, .. }` arm in `filter_excludes_null_relation`
    /// makes this fall back to the `nullable<>` wrapper.
    #[test]
    fn test_json_agg_relation_filter_and_conjunction_is_recognized() {
        let catalog = empty_catalog();
        let mut analyzer = make_analyzer(&catalog);
        let scope = scope_with_relation_columns("o", vec![("id", "int64", false), ("total", "decimal", false)], true);
        let func = with_filter(
            make_func_with_arg_exprs("json_agg", vec![qualified_wildcard("o")]),
            Expr::BinaryOp {
                left: Box::new(Expr::BinaryOp {
                    left: Box::new(qualified_col("o", "total")),
                    op: BinaryOperator::Gt,
                    right: Box::new(int_literal()),
                }),
                op: BinaryOperator::And,
                right: Box::new(Expr::IsNotNull(Box::new(qualified_col("o", "id")))),
            },
        );
        let ti = analyzer.infer_function_type(&func, &scope);
        assert_eq!(ti.neutral_type, "json_nested<array<__nested__0>>");
    }

    /// `IS NOT NULL` on a *different* relation's column proves nothing
    /// about whether the aggregated one is the phantom all-NULL row.
    /// Mutation: `expr_is_column_of_relation` ignoring the qualifier (e.g.
    /// matching any `CompoundIdentifier` regardless of which alias it
    /// names) makes this incorrectly drop the `nullable<>` wrapper.
    #[test]
    fn test_json_agg_relation_filter_on_different_relation_does_not_count() {
        let catalog = empty_catalog();
        let mut analyzer = make_analyzer(&catalog);
        let mut scope = scope_with_relation_columns("o", vec![("id", "int64", false)], true);
        scope.sources.push(ScopeSource::new(
            "c",
            "customers",
            vec![ScopeColumn::new("id", "int64", false)],
            false,
        ));
        let func = with_filter(
            make_func_with_arg_exprs("json_agg", vec![qualified_wildcard("o")]),
            Expr::IsNotNull(Box::new(qualified_col("c", "id"))),
        );
        let ti = analyzer.infer_function_type(&func, &scope);
        assert_eq!(
            ti.neutral_type, "json_nested<array<nullable<__nested__0>>>",
            "IS NOT NULL on a different relation's column proves nothing about the aggregated one"
        );
    }

    /// `to_json`/`to_jsonb` over a whole-row reference are `row_to_json`
    /// spelled differently: one nested object, no array wrapper.
    #[test]
    fn test_to_json_relation_arg_infers_nested_object() {
        let catalog = empty_catalog();
        let scope = scope_with_source_alias("o", "orders");
        for fname in ["to_json", "to_jsonb"] {
            let mut analyzer = make_analyzer(&catalog);
            let func = make_func_with_arg_exprs(fname, vec![qualified_wildcard("o")]);
            let ti = analyzer.infer_function_type(&func, &scope);
            assert_eq!(
                ti.neutral_type, "json_nested<__nested__0>",
                "{fname} must not wrap in array<>"
            );
            assert!(ti.nullable, "{fname} of a null-extended whole-row variable is SQL NULL");
        }
    }

    /// `to_json`/`to_jsonb` are strict, so a scalar conversion is nullable
    /// exactly when its argument is.
    #[test]
    fn test_to_json_scalar_arg_follows_argument_nullability() {
        let catalog = empty_catalog();
        for fname in ["to_json", "to_jsonb"] {
            let mut analyzer = make_analyzer(&catalog);
            let nullable_scope = scope_with_nullable_column("string");
            let func = make_func(fname, vec![col_expr("c")]);
            let ti = analyzer.infer_function_type(&func, &nullable_scope);
            assert_eq!(ti.neutral_type, "json");
            assert!(ti.nullable, "{fname} is strict, so a nullable argument yields SQL NULL");

            let mut analyzer = make_analyzer(&catalog);
            let non_null_scope = scope_with_column("string");
            let func = make_func(fname, vec![col_expr("c")]);
            let ti = analyzer.infer_function_type(&func, &non_null_scope);
            assert!(!ti.nullable, "{fname} of a NOT NULL argument can never be SQL NULL");
        }
    }

    /// Guardrail for the deliberate non-change: `json_object_agg` builds a
    /// map keyed by its first argument's runtime values, so it has no fixed
    /// row shape to infer and stays a flat nullable `json` even when handed
    /// a relation-shaped argument.
    #[test]
    fn test_json_object_agg_relation_arg_stays_plain_json() {
        let catalog = empty_catalog();
        let scope = scope_with_source_alias("o", "orders");
        for fname in ["json_object_agg", "jsonb_object_agg"] {
            let mut analyzer = make_analyzer(&catalog);
            let func = make_func_with_arg_exprs(fname, vec![qualified_wildcard("o")]);
            let ti = analyzer.infer_function_type(&func, &scope);
            assert_eq!(
                ti.neutral_type, "json",
                "{fname} has no fixed field set to synthesize a struct from"
            );
            assert!(ti.nullable, "{fname} over zero rows is SQL NULL");
        }
    }

    /// The `json_build_*` family is not strict — it embeds a JSON `null`
    /// rather than returning SQL NULL — so splitting it out of the `to_json`
    /// arm must leave it unconditionally non-nullable.
    #[test]
    fn test_json_build_family_stays_non_nullable() {
        let catalog = empty_catalog();
        let scope = scope_with_nullable_column("string");
        for fname in [
            "json_build_object",
            "jsonb_build_object",
            "json_build_array",
            "jsonb_build_array",
        ] {
            let mut analyzer = make_analyzer(&catalog);
            let func = make_func(fname, vec![col_expr("c")]);
            let ti = analyzer.infer_function_type(&func, &scope);
            assert_eq!(ti.neutral_type, "json");
            assert!(!ti.nullable, "{fname} never returns SQL NULL for a NULL argument");
        }
    }

    /// The other half of that split: `json_strip_nulls` shared the
    /// `json_build_*` arm but is strict, so a nullable argument yields SQL
    /// NULL and the column must be nullable.
    #[test]
    fn test_json_strip_nulls_follows_argument_nullability() {
        let catalog = empty_catalog();
        for fname in ["json_strip_nulls", "jsonb_strip_nulls"] {
            let mut analyzer = make_analyzer(&catalog);
            let func = make_func(fname, vec![col_expr("c")]);
            let ti = analyzer.infer_function_type(&func, &scope_with_nullable_column("string"));
            assert_eq!(ti.neutral_type, "json");
            assert!(ti.nullable, "{fname} is strict, so a nullable argument yields SQL NULL");

            let mut analyzer = make_analyzer(&catalog);
            let func = make_func(fname, vec![col_expr("c")]);
            let ti = analyzer.infer_function_type(&func, &scope_with_column("string"));
            assert!(!ti.nullable, "{fname} of a NOT NULL argument can never be SQL NULL");
        }
    }

    /// `array_to_json` had no arm at all, so it fell through to the
    /// catch-all and became `__unknown_func__:array_to_json` -- a marker
    /// `reject_unresolved_columns` turns into an `unknown function` error,
    /// making a perfectly ordinary PostgreSQL query uncompilable. It is
    /// `proisstrict = t` and returns `json`.
    #[test]
    fn test_array_to_json_follows_argument_nullability() {
        let catalog = empty_catalog();

        let mut analyzer = make_analyzer(&catalog);
        let func = make_func("array_to_json", vec![col_expr("c")]);
        let ti = analyzer.infer_function_type(&func, &scope_with_nullable_column("array<int32>"));
        assert_eq!(ti.neutral_type, "json");
        assert!(
            ti.nullable,
            "array_to_json is strict, so a nullable array yields SQL NULL"
        );

        let mut analyzer = make_analyzer(&catalog);
        let func = make_func("array_to_json", vec![col_expr("c")]);
        let ti = analyzer.infer_function_type(&func, &scope_with_column("array<int32>"));
        assert_eq!(ti.neutral_type, "json");
        assert!(
            !ti.nullable,
            "an empty array converts to `[]` and a NULL element to a JSON `null`, \
             so a NOT NULL array can never yield SQL NULL"
        );
    }

    /// The pretty-print flag of the two-argument
    /// `array_to_json(anyarray, boolean)` is strict too, so the arm must use
    /// `any_arg_nullable` rather than looking only at the array.
    #[test]
    fn test_array_to_json_second_argument_is_strict_too() {
        let catalog = empty_catalog();

        let mut analyzer = make_analyzer(&catalog);
        let func = make_func("array_to_json", vec![col_expr("c"), null_literal()]);
        let ti = analyzer.infer_function_type(&func, &scope_with_column("array<int32>"));
        assert!(ti.nullable, "a NULL pretty-print flag makes the whole call SQL NULL");

        let mut analyzer = make_analyzer(&catalog);
        let func = make_func("array_to_json", vec![col_expr("c"), string_literal("t")]);
        let ti = analyzer.infer_function_type(&func, &scope_with_column("array<int32>"));
        assert!(!ti.nullable, "a non-NULL flag leaves the array's nullability alone");
    }

    /// `json_object`/`jsonb_object` had no arm either. Both are strict, and
    /// an empty key array yields the document `{}` while an odd-length one
    /// raises an error -- neither is a second source of SQL NULL.
    #[test]
    fn test_json_object_follows_argument_nullability() {
        let catalog = empty_catalog();
        for fname in ["json_object", "jsonb_object"] {
            let mut analyzer = make_analyzer(&catalog);
            let func = make_func(fname, vec![col_expr("c")]);
            let ti = analyzer.infer_function_type(&func, &scope_with_nullable_column("array<string>"));
            assert_eq!(ti.neutral_type, "json");
            assert!(ti.nullable, "{fname} is strict, so a nullable array yields SQL NULL");

            let mut analyzer = make_analyzer(&catalog);
            let func = make_func(fname, vec![col_expr("c")]);
            let ti = analyzer.infer_function_type(&func, &scope_with_column("array<string>"));
            assert!(!ti.nullable, "{fname} of a NOT NULL array can never be SQL NULL");
        }
    }

    /// `jsonb_set`/`jsonb_insert` are strict in *every* argument, so a
    /// nullable replacement value is enough to make the column nullable even
    /// when the document is NOT NULL.
    #[test]
    fn test_jsonb_set_is_strict_in_every_argument() {
        let catalog = empty_catalog();
        for fname in ["jsonb_set", "jsonb_insert"] {
            let mut analyzer = make_analyzer(&catalog);
            let func = make_func(
                fname,
                vec![string_literal("{\"a\":1}"), string_literal("{a}"), col_expr("c")],
            );
            let ti = analyzer.infer_function_type(&func, &scope_with_nullable_column("json"));
            assert_eq!(ti.neutral_type, "json");
            assert!(ti.nullable, "{fname} with a nullable replacement yields SQL NULL");

            let mut analyzer = make_analyzer(&catalog);
            let func = make_func(
                fname,
                vec![string_literal("{\"a\":1}"), string_literal("{a}"), col_expr("c")],
            );
            let ti = analyzer.infer_function_type(&func, &scope_with_column("json"));
            assert!(
                !ti.nullable,
                "{fname} with all arguments NOT NULL can never be SQL NULL"
            );
        }
    }

    /// `jsonb_set_lax` is the counter-example to reading `proisstrict`
    /// alone: it is `proisstrict = f`, yet a NULL target or path still gives
    /// SQL NULL. Only the replacement gets lenient treatment, so a nullable
    /// third argument -- the entire reason to use `_lax` -- must leave the
    /// column non-nullable.
    #[test]
    fn test_jsonb_set_lax_ignores_replacement_nullability() {
        let catalog = empty_catalog();

        let mut analyzer = make_analyzer(&catalog);
        let func = make_func(
            "jsonb_set_lax",
            vec![string_literal("{\"a\":1}"), string_literal("{a}"), col_expr("c")],
        );
        let ti = analyzer.infer_function_type(&func, &scope_with_nullable_column("json"));
        assert_eq!(ti.neutral_type, "json");
        assert!(
            !ti.nullable,
            "a NULL replacement is embedded as a JSON null (or drops the key), never SQL NULL"
        );

        let mut analyzer = make_analyzer(&catalog);
        let func = make_func(
            "jsonb_set_lax",
            vec![col_expr("c"), string_literal("{a}"), string_literal("1")],
        );
        let ti = analyzer.infer_function_type(&func, &scope_with_nullable_column("json"));
        assert!(ti.nullable, "a NULL target document still yields SQL NULL");
    }

    /// `json_typeof` was unconditionally nullable. It is strict and every
    /// JSON value has a type name -- the JSON `null` document reports the
    /// string `'null'`, not SQL NULL -- so nullability follows the argument.
    #[test]
    fn test_json_typeof_follows_argument_nullability() {
        let catalog = empty_catalog();
        for fname in ["json_typeof", "jsonb_typeof"] {
            let mut analyzer = make_analyzer(&catalog);
            let func = make_func(fname, vec![col_expr("c")]);
            let ti = analyzer.infer_function_type(&func, &scope_with_column("json"));
            assert_eq!(ti.neutral_type, "string");
            assert!(
                !ti.nullable,
                "{fname} of a NOT NULL document always names a type, so it is never SQL NULL"
            );

            let mut analyzer = make_analyzer(&catalog);
            let func = make_func(fname, vec![col_expr("c")]);
            let ti = analyzer.infer_function_type(&func, &scope_with_nullable_column("json"));
            assert!(ti.nullable, "{fname} is strict, so a nullable document yields SQL NULL");
        }
    }

    /// Same fix for `json_array_length`: strict, and a non-NULL argument
    /// either produces a number (`0` for `[]`) or raises -- never SQL NULL.
    #[test]
    fn test_json_array_length_follows_argument_nullability() {
        let catalog = empty_catalog();
        for fname in ["json_array_length", "jsonb_array_length"] {
            let mut analyzer = make_analyzer(&catalog);
            let func = make_func(fname, vec![col_expr("c")]);
            let ti = analyzer.infer_function_type(&func, &scope_with_column("json"));
            assert_eq!(ti.neutral_type, "int32");
            assert!(!ti.nullable, "{fname} of a NOT NULL array document is never SQL NULL");

            let mut analyzer = make_analyzer(&catalog);
            let func = make_func(fname, vec![col_expr("c")]);
            let ti = analyzer.infer_function_type(&func, &scope_with_nullable_column("json"));
            assert!(ti.nullable, "{fname} is strict, so a nullable document yields SQL NULL");
        }
    }

    /// `jsonb_pretty` had no arm and became an `unknown function` error. It
    /// is strict and returns `text`.
    #[test]
    fn test_jsonb_pretty_returns_string_following_argument_nullability() {
        let catalog = empty_catalog();

        let mut analyzer = make_analyzer(&catalog);
        let func = make_func("jsonb_pretty", vec![col_expr("c")]);
        let ti = analyzer.infer_function_type(&func, &scope_with_column("json"));
        assert_eq!(ti.neutral_type, "string", "jsonb_pretty returns text, not json");
        assert!(!ti.nullable, "the rendering of a NOT NULL document is never SQL NULL");

        let mut analyzer = make_analyzer(&catalog);
        let func = make_func("jsonb_pretty", vec![col_expr("c")]);
        let ti = analyzer.infer_function_type(&func, &scope_with_nullable_column("json"));
        assert!(
            ti.nullable,
            "jsonb_pretty is strict, so a nullable document yields SQL NULL"
        );
    }

    /// Guardrail for the deliberate non-change next door: `json_extract_path`
    /// and its `_text` variant are strict *and* unconditionally nullable,
    /// because a path that does not exist in a non-NULL document returns SQL
    /// NULL. They must not be "fixed" to follow their argument the way
    /// `json_typeof` now does.
    #[test]
    fn test_json_extract_path_stays_unconditionally_nullable() {
        let catalog = empty_catalog();
        for (fname, expected) in [
            ("json_extract_path", "json"),
            ("jsonb_extract_path", "json"),
            ("json_extract_path_text", "string"),
            ("jsonb_extract_path_text", "string"),
        ] {
            let mut analyzer = make_analyzer(&catalog);
            let func = make_func(fname, vec![col_expr("c"), string_literal("a")]);
            let ti = analyzer.infer_function_type(&func, &scope_with_column("json"));
            assert_eq!(ti.neutral_type, expected, "{fname} return type");
            assert!(
                ti.nullable,
                "{fname} returns SQL NULL for a missing path even on a NOT NULL document"
            );
        }
    }

    fn scope_with_source_alias(alias: &str, table_name: &str) -> Scope {
        Scope {
            sources: vec![ScopeSource::new(
                alias,
                table_name,
                vec![ScopeColumn::new("id", "int64", false)],
                false,
            )],
        }
    }

    /// #300: full-text search, jsonpath and set/array builtins that used to
    /// fall through to `UNKNOWN_FUNCTION`.
    #[test]
    fn test_postgres_builtins_have_neutral_types() {
        let catalog = empty_catalog();
        for (fname, expected) in [
            ("to_tsvector", "string"),
            ("to_tsquery", "string"),
            ("plainto_tsquery", "string"),
            ("websearch_to_tsquery", "string"),
            ("setweight", "string"),
            ("ts_rank", "float32"),
            ("ts_rank_cd", "float32"),
            ("jsonb_path_query", "json"),
            ("jsonb_path_query_first", "json"),
            ("jsonb_path_exists", "bool"),
            ("jsonb_array_elements_text", "string"),
            ("jsonb_array_elements", "json"),
            ("string_to_array", "array<string>"),
        ] {
            let mut analyzer = make_analyzer(&catalog);
            let func = make_func(fname, vec![col_expr("c"), col_expr("d")]);
            let ti = analyzer.infer_function_type(&func, &scope_with_column("string"));
            assert_eq!(ti.neutral_type, expected, "{fname} return type");
        }
    }

    /// #300: `generate_series` in a select list widens the same way its FROM
    /// handler does instead of falling through to `UNKNOWN_FUNCTION`.
    #[test]
    fn test_generate_series_in_select_list_widens_arguments() {
        let catalog = empty_catalog();
        let mut analyzer = make_analyzer(&catalog);
        let func = make_func("generate_series", vec![int_literal(), int_literal()]);
        let ti = analyzer.infer_function_type(&func, &empty_scope());
        assert_eq!(ti.neutral_type, "int32");
        assert!(!ti.nullable);
    }
}
