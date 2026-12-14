use std::fmt::Write;

use scythe_backend::manifest::BackendManifest;
use scythe_backend::naming::{
    NamingConfig, composite_type_name, enum_type_name, param_name, to_camel_case, to_pascal_case,
    to_screaming_snake_case,
};
use scythe_core::SqlDialect;
use scythe_core::analyzer::{AnalyzedQuery, CompositeInfo, NestedStructInfo};
use scythe_core::errors::{ErrorCode, ScytheError};
use scythe_core::parser::QueryCommand;
use scythe_core::variants::{self, VariantSpec};

use super::{SqlSpanKind, tokenize_sql};
use crate::backend_trait::ResolvedColumn;

/// Supported TypeScript row type styles for generated code.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum TsRowType {
    #[default]
    Interface,
    Zod,
}

impl TsRowType {
    /// Parse a row_type option string into a `TsRowType`.
    pub fn from_option(value: &str) -> Result<Self, ScytheError> {
        match value {
            "interface" => Ok(Self::Interface),
            "zod" => Ok(Self::Zod),
            _ => Err(ScytheError::new(
                ErrorCode::InvalidConfig,
                format!("invalid row_type '{}': expected 'interface' or 'zod'", value),
            )),
        }
    }
}

/// Case convention for row/interface field names, as selected by the
/// `field_case` backend option.
///
/// Naming the field (`NamingConfig.field_case`, read centrally in
/// `resolve.rs`) and remapping the *runtime* row to match it are two
/// separate concerns: renaming alone would type-check but return `undefined`
/// for every field once `Camel` disagrees with what the driver actually
/// returns. This enum drives the latter -- see
/// [`generate_ts_one_row_remap`] and [`generate_ts_many_row_remap`], which a
/// backend's `apply_options` selects between based on the same
/// `field_case` option string that also sets `NamingConfig.field_case`, so
/// the two never drift apart.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum TsFieldCase {
    #[default]
    Snake,
    Camel,
}

impl TsFieldCase {
    /// Parse a field_case option string into a `TsFieldCase`.
    pub fn from_option(value: &str) -> Result<Self, ScytheError> {
        match value {
            "snake_case" => Ok(Self::Snake),
            "camelCase" => Ok(Self::Camel),
            _ => Err(ScytheError::new(
                ErrorCode::InvalidConfig,
                format!("invalid field_case '{}': expected 'snake_case' or 'camelCase'", value),
            )),
        }
    }
}

/// Which declared row-type shape a reconstructed row object literal has to
/// satisfy.
///
/// A remap builds a plain object literal and returns it against the query
/// function's declared row type, so the cast on each field has to agree with
/// what that type declares for it. The two shapes disagree about exactly one
/// class of column — see [`TsRowShape::cast_type`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum TsRowShape {
    /// Plain interface (`outer_join_unions = false`, and every `:grouped`
    /// parent/child struct): every field is declared at `full_type`.
    #[default]
    Flat,
    /// Discriminated union (`outer_join_unions = true`): see
    /// [`generate_ts_union_row_struct`].
    Union,
}

impl TsRowShape {
    /// The shape a backend declares given its `outer_join_unions` setting.
    pub fn from_outer_join_unions(outer_join_unions: bool) -> Self {
        if outer_join_unions { Self::Union } else { Self::Flat }
    }

    /// The TypeScript type a reconstructed field must be cast to so the
    /// object literal stays assignable to the declared row type.
    ///
    /// `full_type` everywhere except a join discriminant under
    /// [`TsRowShape::Union`]. There, [`generate_ts_union_row_struct`]
    /// declares the column as `lang_type` in the matched variant and as
    /// literal `null` in the unmatched one, and `T | null` is assignable to
    /// neither — casting through `full_type` is a TS2322, not a widening.
    /// `lang_type` would stay sound under `Flat` as well (`T` is assignable
    /// to `T | null`), but `Flat` keeps `full_type` so the generated text is
    /// unchanged for the shape that never needed the narrowing.
    pub fn cast_type(self, col: &ResolvedColumn) -> &str {
        if self == Self::Union && col.is_join_discriminant() {
            return &col.lang_type;
        }
        &col.full_type
    }
}

/// Parse a boolean backend option strictly.
///
/// Accepts (case-insensitively) `true`/`false`, `1`/`0`, and `yes`/`no`. Any
/// other value — a typo, `"on"`, an empty string — is rejected with an error
/// naming the option and the offending value, rather than being silently
/// coerced to `false` as `matches!` or `== "true"` would do.
pub fn parse_bool_option(option_name: &str, value: &str) -> Result<bool, ScytheError> {
    match value.to_ascii_lowercase().as_str() {
        "true" | "1" | "yes" => Ok(true),
        "false" | "0" | "no" => Ok(false),
        _ => Err(ScytheError::new(
            ErrorCode::InvalidConfig,
            format!("invalid {option_name} '{value}': expected 'true'/'false', '1'/'0', or 'yes'/'no'"),
        )),
    }
}

/// Escape a SQL string for safe splicing into a JS backtick template
/// literal.
///
/// Order matters: backslash must be escaped first, so the backslashes this
/// pass inserts ahead of a backtick or `${` are not themselves re-escaped by
/// a later pass. Left unescaped, a backslash in the source SQL (e.g.
/// `E'\n'`) would escape whatever JS character follows it; a literal
/// backtick (idiomatic identifier quoting in MySQL/MariaDB — `` `users`.`id` ``)
/// would terminate the template literal early; and a literal `${` would open
/// a live JS interpolation — worse still inside a Kysely `sql` tag, where
/// `${}` is a parameter binding.
pub fn escape_ts_template_literal(sql: &str) -> String {
    sql.replace('\\', "\\\\").replace('`', "\\`").replace("${", "\\${")
}

/// Escape a SQL string for safe splicing into a double-quoted JS string
/// literal.
///
/// Used by the oracledb backend, which binds SQL text as a plain
/// double-quoted string rather than a template literal, so `` ` `` and `${`
/// are inert there but a literal `"` would terminate the string early.
/// Backslash is escaped first for the same reason as
/// [`escape_ts_template_literal`].
pub fn escape_ts_double_quoted_literal(sql: &str) -> String {
    sql.replace('\\', "\\\\").replace('"', "\\\"")
}

/// Render `name` as a TypeScript/JavaScript object or interface property
/// key, quoting it when it is not a valid bare identifier.
///
/// `interface Foo { class: string }` is legal TS -- reserved words are fine
/// unquoted as property keys, only *identifier shape* matters. A column
/// named `with-dash`, `my col`, or `1st` is not a valid identifier, so
/// emitting it bare (`with-dash: string;`) produces `TS1131`/`TS1351`
/// (#215); quoting it (`"with-dash": string;`) is valid in every property-key
/// position TypeScript has: interface members, type literal members, and
/// object literals.
///
/// `__proto__` is deliberately *not* special-cased here: quoted or bare, an
/// object literal key spelled exactly `__proto__` sets the prototype instead
/// of defining an own property. That is a separate bug from #215's
/// "not a valid identifier" class and is not something this function's
/// contract (produce a syntactically valid property key) can fix by itself.
pub fn ts_property_key(name: &str) -> String {
    if is_ts_identifier(name) {
        name.to_string()
    } else {
        format!("\"{}\"", escape_ts_double_quoted_literal(name))
    }
}

/// Render a property *read* of `name` off `object`, using dot access when
/// `name` is a valid bare identifier and bracket access otherwise.
///
/// The read counterpart of [`ts_property_key`], and the other half of #215:
/// quoting the declared key is not enough if the generated code then reads
/// it back with `row.first name` or `item.2fa`, neither of which parses.
/// `row["first name"]` and `item["2fa"]` are valid in every position a dot
/// access is.
///
/// A reserved word stays on the dot form deliberately: `row.class` is legal
/// property access in ES5+ (only *bindings* may not be keywords), so #215's
/// rule here is identifier shape, exactly as it is for the key position.
pub fn ts_member_access(object: &str, name: &str) -> String {
    if is_ts_identifier(name) {
        format!("{object}.{name}")
    } else {
        format!("{object}[\"{}\"]", escape_ts_double_quoted_literal(name))
    }
}

/// Render a bracket property read `object['name']` with `name` escaped for
/// the single-quoted JS string literal it is spliced into.
///
/// The backends whose driver hands back an untyped row read every column
/// this way, because the key is the raw SQL column name and bracket access
/// works for any of them. Splicing the name in unescaped is still wrong for
/// one shape #215 covers: a column named `it's` produced `row['it's']`,
/// which closes the string after `it` and does not parse.
///
/// Deliberately always brackets rather than reusing [`ts_member_access`]:
/// these call sites are reading a raw driver row, and switching the
/// overwhelmingly common identifier case to dot access would rewrite every
/// generated file in the repository to say the same thing a second way.
pub fn ts_index_access(object: &str, name: &str) -> String {
    format!("{object}['{}']", escape_ts_single_quoted_literal(name))
}

/// Escape a string for splicing into a single-quoted JS string literal.
///
/// The single-quote counterpart of [`escape_ts_double_quoted_literal`], with
/// backslash escaped first for the same reason.
fn escape_ts_single_quoted_literal(value: &str) -> String {
    value.replace('\\', "\\\\").replace('\'', "\\'")
}

/// Whether `name` is a valid TypeScript/JavaScript identifier: starts with
/// a letter, `_`, or `$`, followed by letters, digits, `_`, or `$`. (Unicode
/// identifier characters beyond ASCII are conservatively treated as
/// requiring quoting -- rare in SQL column names, and quoting is always
/// syntactically valid even when it was not strictly necessary.)
fn is_ts_identifier(name: &str) -> bool {
    let mut chars = name.chars();
    match chars.next() {
        Some(c) if c.is_ascii_alphabetic() || c == '_' || c == '$' => {}
        _ => return false,
    }
    chars.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '$')
}

/// Map an already-resolved TypeScript type expression to the Zod schema
/// whose `z.infer` is exactly that type.
///
/// This is keyed on the *TypeScript* type, not on the neutral SQL type,
/// which is the whole point (#216). `row_type = "zod"` used to consult a
/// hardcoded neutral-type table while `row_type = "interface"` resolved the
/// very same column through the backend manifest's `[types.scalars]`, so the
/// two modes disagreed wherever a manifest departed from that table's
/// assumptions -- and every TypeScript manifest departs from it somewhere.
/// On `typescript-node-sqlite`, for one file: `bool` is `number` in the
/// manifest and `z.boolean()` in the table, `decimal` is `number` versus
/// `z.string()`, `datetime` is `string` versus `z.date()`, `json` is
/// `Record<string, unknown>` versus `z.unknown()`. Four of six columns
/// declared one type under `interface` and a different one under `zod`, on
/// the same backend and the same query. Deriving the schema from the type
/// the manifest already produced makes that disagreement unrepresentable.
///
/// The fallback is `z.custom<T>()` rather than `z.unknown()`: `z.custom`
/// infers exactly `T` for any `T`, so an unrecognised manifest type (a
/// hand-written `[types.scalars]` override naming a project's own type)
/// still yields a schema whose inferred type matches the interface. It
/// performs no runtime check without a validator, which is the honest
/// outcome -- scythe has no way to know how to validate a type it has never
/// seen -- whereas `z.unknown()` would have silently widened the field.
pub fn ts_type_to_zod(ts_type: &str) -> String {
    let ts_type = ts_type.trim();
    if let Some(base) = ts_type.strip_suffix(" | null") {
        return format!("{}.nullable()", ts_type_to_zod(base));
    }
    if let Some(element) = ts_type.strip_prefix("Array<").and_then(|value| value.strip_suffix('>')) {
        return format!("z.array({})", ts_type_to_zod(element));
    }
    if let Some(element) = ts_type.strip_suffix("[]") {
        return format!("z.array({})", ts_type_to_zod(element));
    }
    match ts_type {
        "boolean" => "z.boolean()".to_string(),
        "number" => "z.number()".to_string(),
        "bigint" => "z.bigint()".to_string(),
        "string" => "z.string()".to_string(),
        "Date" => "z.date()".to_string(),
        "unknown" => "z.unknown()".to_string(),
        // The two binary runtimes any TypeScript manifest maps `bytes` to.
        // Both are real constructors, so `z.instanceof` resolves as a value
        // and infers the class type back.
        "Buffer" | "Uint8Array" => format!("z.instanceof({ts_type})"),
        "Record<string, unknown>" => "z.record(z.string(), z.unknown())".to_string(),
        _ => format!("z.custom<{ts_type}>()"),
    }
}

pub fn resolve_ts_json_runtime_type(neutral_type: &str, manifest: &BackendManifest) -> Result<String, ScytheError> {
    let neutral_type = neutral_type.trim();
    if let Some(inner) = container_inner(neutral_type, "nullable") {
        return Ok(format!("{} | null", resolve_ts_json_runtime_type(inner, manifest)?));
    }
    if let Some(inner) = container_inner(neutral_type, "array") {
        return Ok(format!("Array<{}>", resolve_ts_json_runtime_type(inner, manifest)?));
    }
    if let Some(inner) = container_inner(neutral_type, "json_nested") {
        return resolve_ts_json_runtime_type(inner, manifest);
    }
    if let Some(inner) = container_inner(neutral_type, "json_typed") {
        return Ok(inner.to_string());
    }
    if let Some(sql_name) = neutral_type.strip_prefix("enum::") {
        return Ok(enum_type_name(sql_name, &manifest.naming));
    }
    if let Some(sql_name) = neutral_type.strip_prefix("composite::") {
        return Ok(format!("{}Json", composite_type_name(sql_name, &manifest.naming)));
    }

    let runtime_type = match neutral_type {
        "bool" => "boolean",
        "int16" | "int32" | "int64" | "float32" | "float64" | "decimal" => "number",
        "string" | "bytes" | "uuid" | "date" | "time" | "time_tz" | "datetime" | "datetime_tz" | "interval"
        | "inet" => "string",
        "json" => "unknown",
        "json_array" => "Array<unknown>",
        custom if custom.chars().next().is_some_and(char::is_uppercase) => custom,
        _ => {
            return Err(ScytheError::new(
                ErrorCode::InternalError,
                format!("unsupported TypeScript JSON runtime type: {neutral_type}"),
            ));
        }
    };
    Ok(runtime_type.to_string())
}

pub fn generate_ts_nested_interface(
    nested: &NestedStructInfo,
    manifest: &BackendManifest,
) -> Result<String, ScytheError> {
    generate_ts_nested_interface_with_field_case(nested, manifest, TsFieldCase::Snake)
}

pub fn generate_ts_nested_interface_with_field_case(
    nested: &NestedStructInfo,
    manifest: &BackendManifest,
    field_case: TsFieldCase,
) -> Result<String, ScytheError> {
    let name = to_pascal_case(&nested.name);
    let mut out = String::new();
    let _ = writeln!(out, "/** JSON object produced for {}. */", nested.name);
    let _ = writeln!(out, "export interface {name} {{");
    for field in &nested.fields {
        let mut field_type = resolve_ts_json_runtime_type(&field.neutral_type, manifest)?;
        if field.nullable {
            field_type.push_str(" | null");
        }
        let field_name = match field_case {
            TsFieldCase::Snake => field.name.clone(),
            TsFieldCase::Camel => to_camel_case(&field.name).into_owned(),
        };
        let _ = writeln!(out, "\t{}: {field_type};", ts_property_key(&field_name));
    }
    let _ = write!(out, "}}");
    Ok(out)
}

pub fn generate_ts_json_composite_interface(
    composite: &CompositeInfo,
    manifest: &BackendManifest,
) -> Result<String, ScytheError> {
    generate_ts_json_composite_interface_with_field_case(composite, manifest, TsFieldCase::Snake)
}

pub fn generate_ts_json_composite_interface_with_field_case(
    composite: &CompositeInfo,
    manifest: &BackendManifest,
    field_case: TsFieldCase,
) -> Result<String, ScytheError> {
    let name = format!("{}Json", composite_type_name(&composite.sql_name, &manifest.naming));
    let mut out = String::new();
    let _ = writeln!(
        out,
        "/** JSON representation of composite type {}. */",
        composite.sql_name
    );
    let _ = writeln!(out, "export interface {name} {{");
    for field in &composite.fields {
        let mut field_type = resolve_ts_json_runtime_type(&field.neutral_type, manifest)?;
        if field.nullable {
            field_type.push_str(" | null");
        }
        let field_name = match field_case {
            TsFieldCase::Snake => field.name.clone(),
            TsFieldCase::Camel => to_camel_case(&field.name).into_owned(),
        };
        let _ = writeln!(out, "\t{}: {field_type};", ts_property_key(&field_name));
    }
    let _ = write!(out, "}}");
    Ok(out)
}

fn container_inner<'a>(neutral_type: &'a str, container: &str) -> Option<&'a str> {
    neutral_type
        .strip_prefix(container)?
        .strip_prefix('<')?
        .strip_suffix('>')
        .map(str::trim)
}

/// Render the plain TypeScript interface for a row.
///
/// Shared by every TypeScript backend so the shape cannot drift between them.
pub fn generate_ts_interface_row_struct(struct_name: &str, query_name: &str, columns: &[ResolvedColumn]) -> String {
    generate_ts_interface_row_struct_with_base(struct_name, query_name, columns, None)
}

/// As [`generate_ts_interface_row_struct`], but extending `base` when the
/// target requires it (mysql2's `RowDataPacket`).
pub fn generate_ts_interface_row_struct_with_base(
    struct_name: &str,
    query_name: &str,
    columns: &[ResolvedColumn],
    base: Option<&str>,
) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "/** Row type for {} queries. */", query_name);
    match base {
        Some(base) => {
            let _ = writeln!(out, "export interface {} extends {} {{", struct_name, base);
        }
        None => {
            let _ = writeln!(out, "export interface {} {{", struct_name);
        }
    }
    for col in columns {
        let _ = writeln!(out, "\t{}: {};", ts_property_key(&col.field_name), col.full_type);
    }
    let _ = write!(out, "}}");
    out
}

/// Group the columns that an outer join can null out together.
///
/// Returns the groups in first-appearance order, keeping only those with at
/// least one discriminant — a column that was `NOT NULL` in the schema and so
/// can only be null when the join found no row. A group without a discriminant
/// carries no information a union could express, because every column in it was
/// independently nullable anyway.
fn discriminated_join_groups(columns: &[ResolvedColumn]) -> Vec<String> {
    let mut groups: Vec<String> = Vec::new();
    for col in columns {
        if let Some(group) = &col.join_group
            && !groups.contains(group)
            && columns
                .iter()
                .any(|c| c.join_group.as_ref() == Some(group) && c.is_join_discriminant())
        {
            groups.push(group.clone());
        }
    }
    groups
}

/// Render a row type that expresses outer-join nullability as a discriminated
/// union instead of independent per-column optionals.
///
/// For a `LEFT JOIN` where the joined relation projects at least one `NOT NULL`
/// column, the flat interface is sound but imprecise: it admits rows the query
/// can never produce. Given
///
/// ```sql
/// SELECT u.id, u.name, o.total, o.notes
/// FROM users u LEFT JOIN orders o ON u.id = o.user_id
/// ```
///
/// where `orders.total` is `NOT NULL` and `orders.notes` is not, a flat shape
/// admits `{ total: null, notes: "gift" }` — unreachable, because `total` is
/// null exactly when no order matched, and then `notes` is null too.
///
/// Columns from the inner side stay in a base object; each discriminated join
/// group contributes one matched/unmatched alternative.
///
/// Falls back to the plain interface when there is nothing to discriminate, so
/// callers can use this unconditionally.
/// `base` is intersected into the result when the target requires the row to
/// extend a driver type (mysql2's `RowDataPacket`). A union cannot use
/// `extends`, so it is expressed as an intersection instead.
pub fn generate_ts_union_row_struct(
    struct_name: &str,
    query_name: &str,
    columns: &[ResolvedColumn],
    base: Option<&str>,
) -> String {
    let groups = discriminated_join_groups(columns);
    if groups.is_empty() {
        return generate_ts_interface_row_struct_with_base(struct_name, query_name, columns, base);
    }

    let mut out = String::new();
    let _ = writeln!(out, "/** Row type for {} queries. */", query_name);
    match base {
        Some(base) => {
            let _ = writeln!(out, "export type {} = {} & {{", struct_name, base);
        }
        None => {
            let _ = writeln!(out, "export type {} = {{", struct_name);
        }
    }

    // ~keep Not just `join_group.is_none()`: a column belonging to a join group
    // that `discriminated_join_groups` dropped -- one where every projected
    // column was already nullable in the schema -- has no union variant to
    // live in, so filtering on `is_none()` alone omitted it from the row
    // type entirely. A query with two LEFT JOINs where only one joined
    // relation projects a NOT NULL column selected five columns and got a
    // type declaring three: silent on `typescript-pg`, which hands driver
    // rows back directly, and a compile error on the nine remap backends,
    // whose object literal then assigns properties the type does not
    // declare. Such a column is independently nullable, so `full_type` is
    // exactly right for it -- which is also what `TsRowShape::cast_type`
    // gives it, since it is not a join discriminant.
    for col in columns
        .iter()
        .filter(|c| c.join_group.as_ref().is_none_or(|group| !groups.contains(group)))
    {
        let _ = writeln!(out, "\t{}: {};", ts_property_key(&col.field_name), col.full_type);
    }
    let _ = write!(out, "}}");

    for group in &groups {
        let members: Vec<&ResolvedColumn> = columns
            .iter()
            .filter(|c| c.join_group.as_ref() == Some(group))
            .collect();

        let _ = writeln!(out, " & (");

        // Matched: the join found a row, so each column takes its own
        // schema nullability.
        let _ = write!(out, "\t| {{ ");
        for (index, col) in members.iter().enumerate() {
            if index > 0 {
                let _ = write!(out, "; ");
            }
            let matched_type = if col.nullable_before_join {
                col.full_type.as_str()
            } else {
                col.lang_type.as_str()
            };
            let _ = write!(out, "{}: {}", ts_property_key(&col.field_name), matched_type);
        }
        let _ = writeln!(out, " }}");

        // Unmatched: no row on the outer side, so every projected column is
        // null together.
        let _ = write!(out, "\t| {{ ");
        for (index, col) in members.iter().enumerate() {
            if index > 0 {
                let _ = write!(out, "; ");
            }
            let _ = write!(out, "{}: null", ts_property_key(&col.field_name));
        }
        let _ = writeln!(out, " }}");

        let _ = write!(out, ")");
    }

    // A type alias needs the terminator; the interface form does not.
    let _ = write!(out, ";");
    out
}

/// Generate a Zod schema and inferred type for a row struct.
pub fn generate_zod_row_struct(struct_name: &str, query_name: &str, columns: &[ResolvedColumn]) -> String {
    let schema_name = format!("{struct_name}Schema");
    let mut out = String::new();
    let _ = writeln!(out, "/** Row type for {} queries. */", query_name);
    let _ = writeln!(out, "export const {} = z.object({{", schema_name);
    for col in columns {
        let zod_type = column_to_zod(col);
        let _ = writeln!(out, "\t{}: {},", ts_property_key(&col.field_name), zod_type);
    }
    let _ = writeln!(out, "}});");
    let _ = writeln!(out);
    let _ = write!(out, "export type {} = z.infer<typeof {}>;", struct_name, schema_name);
    out
}

/// Map a ResolvedColumn to its Zod schema expression, handling enums properly.
fn column_to_zod(col: &ResolvedColumn) -> String {
    column_to_zod_with_nullable(col, col.nullable)
}

/// As [`column_to_zod`], but with an explicit nullability instead of
/// `col.nullable`.
///
/// Needed by [`generate_zod_union_row_struct`]: inside the "matched" branch
/// of a discriminated union, a join-group column's schema nullability is
/// `col.nullable_before_join` (its own nullability, independent of the
/// join), not `col.nullable` (which the analyzer has already widened to
/// `true` for every column in the group).
fn column_to_zod_with_nullable(col: &ResolvedColumn, nullable: bool) -> String {
    if col.neutral_type.starts_with("enum::") {
        let base = if col.lang_type.starts_with("enum::") {
            col.lang_type
                .strip_prefix("enum::")
                .unwrap_or(&col.lang_type)
                .to_string()
        } else {
            col.lang_type.clone()
        };
        let schema_name = format!("{}Schema", base);
        if nullable {
            format!("{schema_name}.nullable()")
        } else {
            schema_name
        }
    } else {
        // Everything else is decided by the type the manifest already
        // resolved for this column, so `zod` and `interface` mode cannot
        // disagree -- see [`ts_type_to_zod`]. The one refinement layered on
        // top is `uuid`: `z.string().uuid()` still infers `string`, so it
        // agrees with the manifest while validating more than a bare
        // `z.string()` would.
        let base = if col.neutral_type == "uuid" && col.lang_type == "string" {
            "z.string().uuid()".to_string()
        } else {
            ts_type_to_zod(&col.lang_type)
        };
        if nullable { format!("{base}.nullable()") } else { base }
    }
}

/// Render a Zod schema that expresses outer-join nullability as a
/// discriminated union instead of independent per-column optionals.
///
/// This is the Zod counterpart to [`generate_ts_union_row_struct`]: the
/// inferred type of the generated schema matches the shape that function
/// produces. Grouping is computed by the same [`discriminated_join_groups`]
/// helper so the two can never drift apart on which joins qualify.
///
/// Falls back to [`generate_zod_row_struct`] when there is nothing to
/// discriminate, so callers can use this unconditionally — matching the
/// fallback behavior of `generate_ts_union_row_struct`.
pub fn generate_zod_union_row_struct(struct_name: &str, query_name: &str, columns: &[ResolvedColumn]) -> String {
    let groups = discriminated_join_groups(columns);
    if groups.is_empty() {
        return generate_zod_row_struct(struct_name, query_name, columns);
    }

    let schema_name = format!("{struct_name}Schema");
    let mut out = String::new();
    let _ = writeln!(out, "/** Row type for {} queries. */", query_name);
    let _ = writeln!(out, "export const {} = z.object({{", schema_name);
    // ~keep Not just `join_group.is_none()`, for the same reason as the interface
    // path above: a column in a group `discriminated_join_groups` dropped --
    // one where every projected column was already nullable in the schema --
    // gets no union variant, so filtering on `is_none()` alone left it out of
    // the schema entirely and `z.infer` produced a type missing that field.
    for col in columns
        .iter()
        .filter(|c| c.join_group.as_ref().is_none_or(|group| !groups.contains(group)))
    {
        let zod_type = column_to_zod(col);
        let _ = writeln!(out, "\t{}: {},", ts_property_key(&col.field_name), zod_type);
    }
    let _ = write!(out, "}})");

    for group in &groups {
        let members: Vec<&ResolvedColumn> = columns
            .iter()
            .filter(|c| c.join_group.as_ref() == Some(group))
            .collect();

        // Matched: the join found a row, so each column takes its own
        // pre-join schema nullability.
        let matched_fields: Vec<String> = members
            .iter()
            .map(|col| {
                format!(
                    "{}: {}",
                    ts_property_key(&col.field_name),
                    column_to_zod_with_nullable(col, col.nullable_before_join)
                )
            })
            .collect();
        // Unmatched: no row on the outer side, so every projected column is
        // null together.
        let unmatched_fields: Vec<String> = members
            .iter()
            .map(|col| format!("{}: z.null()", ts_property_key(&col.field_name)))
            .collect();

        let _ = write!(
            out,
            ".and(z.union([z.object({{ {} }}), z.object({{ {} }})]))",
            matched_fields.join(", "),
            unmatched_fields.join(", "),
        );
    }
    let _ = writeln!(out, ";");
    let _ = writeln!(out);
    let _ = write!(out, "export type {} = z.infer<typeof {}>;", struct_name, schema_name);
    out
}

/// Generate paired child + parent TypeScript interfaces for a `:grouped` query.
///
/// Child interface is emitted first so the parent's `children: ChildType[]` field
/// resolves without a forward reference.
pub fn generate_grouped_interface_structs(
    child_struct_name: &str,
    parent_struct_name: &str,
    parent_columns: &[ResolvedColumn],
    child_columns: &[ResolvedColumn],
) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "/** Child row type for grouped query. */");
    let _ = writeln!(out, "export interface {child_struct_name} {{");
    for col in child_columns {
        let _ = writeln!(out, "\t{}: {};", ts_property_key(&col.field_name), col.full_type);
    }
    let _ = writeln!(out, "}}");
    let _ = writeln!(out);
    let _ = writeln!(out, "/** Parent row type for grouped query. */");
    let _ = writeln!(out, "export interface {parent_struct_name} {{");
    for col in parent_columns {
        let _ = writeln!(out, "\t{}: {};", ts_property_key(&col.field_name), col.full_type);
    }
    let _ = writeln!(out, "\tchildren: {child_struct_name}[];");
    let _ = write!(out, "}}");
    out
}

/// Generate paired child + parent Zod schemas for a `:grouped` query.
///
/// Child schema is emitted first so the parent's `children: z.array(ChildSchema)`
/// reference resolves without a forward declaration.
pub fn generate_zod_grouped_structs(
    child_struct_name: &str,
    parent_struct_name: &str,
    parent_columns: &[ResolvedColumn],
    child_columns: &[ResolvedColumn],
) -> String {
    let child_schema = format!("{child_struct_name}Schema");
    let parent_schema = format!("{parent_struct_name}Schema");
    let mut out = String::new();
    let _ = writeln!(out, "/** Child row type for grouped query. */");
    let _ = writeln!(out, "export const {child_schema} = z.object({{");
    for col in child_columns {
        let zod = column_to_zod(col);
        let _ = writeln!(out, "\t{}: {},", ts_property_key(&col.field_name), zod);
    }
    let _ = writeln!(out, "}});");
    let _ = writeln!(out);
    let _ = writeln!(out, "export type {child_struct_name} = z.infer<typeof {child_schema}>;");
    let _ = writeln!(out);
    let _ = writeln!(out, "/** Parent row type for grouped query. */");
    let _ = writeln!(out, "export const {parent_schema} = z.object({{");
    for col in parent_columns {
        let zod = column_to_zod(col);
        let _ = writeln!(out, "\t{}: {},", ts_property_key(&col.field_name), zod);
    }
    let _ = writeln!(out, "\tchildren: z.array({child_schema}),");
    let _ = writeln!(out, "}});");
    let _ = writeln!(out);
    let _ = write!(
        out,
        "export type {parent_struct_name} = z.infer<typeof {parent_schema}>;"
    );
    out
}

/// Render the `field: value,` lines of a TypeScript object literal for a
/// row's columns, one per line, at the given `indent`.
///
/// `row_access(sql_col_name, ts_full_type)` returns the TypeScript expression
/// that reads that column from the current row variable -- see
/// [`generate_ts_grouped_fold_body`] for the per-backend examples.
///
/// `shape` picks the type each field is cast to, so the literal stays
/// assignable to the row type the caller declared -- see
/// [`TsRowShape::cast_type`].
///
/// Shared by both halves of `generate_ts_grouped_fold_body` -- the parent
/// object and the child object it pushes into `children` -- so their field
/// lists cannot drift apart. Also used by [`generate_ts_one_row_remap`] and
/// [`generate_ts_many_row_remap`] for `:one`/`:many` row construction under
/// `field_case = "camelCase"`. Callers own the surrounding `{ ... }` and any
/// additional properties (e.g. `children: []`), since those differ between
/// call sites.
pub fn generate_ts_row_object_literal(
    columns: &[ResolvedColumn],
    indent: &str,
    shape: TsRowShape,
    row_access: impl Fn(&str, &str) -> String,
) -> String {
    let mut out = String::new();
    for col in columns {
        let _ = writeln!(
            out,
            "{indent}{}: {},",
            ts_property_key(&col.field_name),
            row_access(&col.name, shape.cast_type(col))
        );
    }
    out
}

/// Render the `throw new Error(...)` statement a `:one` query emits when no
/// row matched, unindented -- the caller splices it at whatever depth its
/// surrounding `if` block sits at.
///
/// A plain `Error`, not a scythe-defined error class (#192): no TypeScript
/// or JavaScript backend emits a custom error type into generated output
/// today -- every backend's try/catch already re-throws a driver failure
/// as-is (`throw error;`), so a caller of a generated query function
/// already has to handle a bare `Error` from it, and a `:one` miss joins
/// that same surface instead of adding a second, differently-typed one to
/// tell apart. Introducing an exported class would also need a
/// run-once-per-generated-file emission slot this trait does not have --
/// the only such dedup machinery lives in the file assembler (`scythe-cli`,
/// outside this crate), and it is keyed by SQL type name, not by "this file
/// happens to contain a `:one` query".
pub fn ts_row_not_found_throw(query_name: &str) -> String {
    format!(
        "throw new Error(\"no row found for query: {}\");",
        escape_ts_double_quoted_literal(query_name)
    )
}

/// Render a `:one`/`:opt` return body that reconstructs the row field by
/// field instead of trusting a blind cast of the driver's raw row.
///
/// Assumes the caller has already bound the raw driver row (or
/// `undefined`/`null`, if none matched) to a local `row`. Null-checks it,
/// then builds the return value via [`generate_ts_row_object_literal`],
/// using the same `row_access` closure the backend already passes to
/// [`generate_ts_grouped_fold_body`] to read a named column off a raw row.
///
/// A blind `as StructName` cast of the driver's row (what every `:one`/
/// `:opt` used before this existed, and still does under the default
/// `field_case = "snake_case"`, where it is sound) is unsound once
/// `field_case = "camelCase"` renames the declared fields: the driver still
/// returns snake_case keys, so `tsc` reports no error while every field
/// reads back `undefined` at runtime.
///
/// `shape` must be the shape of the row type the enclosing function
/// declares, so the literal is assignable to it -- see
/// [`TsRowShape::cast_type`].
///
/// `command` picks the missing-row branch (#192): `QueryCommand::One` throws
/// via [`ts_row_not_found_throw`], naming the query `query_name`; anything
/// else (`QueryCommand::Opt`, the only other caller) keeps the pre-#192
/// `return null;`.
pub fn generate_ts_one_row_remap(
    columns: &[ResolvedColumn],
    shape: TsRowShape,
    command: &QueryCommand,
    query_name: &str,
    row_access: impl Fn(&str, &str) -> String,
) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "\tif (!row) {{");
    if matches!(command, QueryCommand::One) {
        let _ = writeln!(out, "\t\t{}", ts_row_not_found_throw(query_name));
    } else {
        let _ = writeln!(out, "\t\treturn null;");
    }
    let _ = writeln!(out, "\t}}");
    let _ = writeln!(out, "\treturn {{");
    out.push_str(&generate_ts_row_object_literal(columns, "\t\t", shape, row_access));
    let _ = writeln!(out, "\t}};");
    out
}

/// Render a `:many` return body that reconstructs each row field by field
/// instead of trusting a blind cast of the driver's raw rows.
///
/// Assumes the caller has already bound the raw driver rows to a local
/// `rows` array. Maps each one (bound to `row` inside the callback) through
/// [`generate_ts_row_object_literal`]. See [`generate_ts_one_row_remap`] for
/// why this exists instead of a blind cast, and for what `shape` selects.
pub fn generate_ts_many_row_remap(
    columns: &[ResolvedColumn],
    shape: TsRowShape,
    row_access: impl Fn(&str, &str) -> String,
) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "\treturn rows.map((row) => ({{");
    out.push_str(&generate_ts_row_object_literal(columns, "\t\t", shape, row_access));
    let _ = writeln!(out, "\t}}));");
    out
}

/// Generate the client-side fold body for a `:grouped` query.
///
/// `row_access(sql_col_name, ts_full_type)` returns the TypeScript expression that
/// reads that column from the current `row` loop variable.  Examples:
/// - pg/mysql2 (dot access):   `|name, ty| format!("row.{name} as {ty}")`
/// - postgres.js/mssql/duckdb: `|name, ty| format!("row['{}'] as {}", name, ty)`
/// - Oracle (uppercase keys):  `|name, ty| format!("row['{}'] as {}", name.to_uppercase(), ty)`
///
/// Every TypeScript-mode caller casts. pg and mysql2 hand back rows whose
/// fields are already `any` (`QueryResult<any>` and `RowDataPacket`'s index
/// signature), so the cast is not load-bearing *today* -- but the `:one` and
/// `:many` paths in those same two backends have always cast, and a fold that
/// silently disagreed with its neighbours would be the thing to break first if
/// either driver's row type were ever narrowed.
///
/// The `javascript-*` emit mode is the sole exception and must never cast:
/// `as T` is not valid JavaScript. Those callers pass `|name, _ty|` by
/// necessity, not by preference.
///
/// The helper emits the fold loop into a string that is appended directly inside
/// the function body; the caller is responsible for surrounding braces.
///
/// The parent and child objects are always built at [`TsRowShape::Flat`]:
/// `:grouped` declares its structs through
/// [`generate_grouped_interface_structs`] (or its Zod twin), which emits a
/// plain object per struct at `full_type` regardless of the backend's
/// `outer_join_unions` setting, so there is no union variant here to agree
/// with.
///
/// `js_mode` drops the `: Type` local-variable annotations and the
/// `Map<unknown, Type>` generic argument, neither of which plain JavaScript
/// can parse -- the JSDoc-mode counterpart used by the `javascript-*` emit
/// mode. The fold logic itself (the `Map`-based grouping loop) is identical
/// either way, so this stays one function rather than a duplicated one.
pub fn generate_ts_grouped_fold_body(
    parent_struct_name: &str,
    _child_struct_name: &str,
    parent_columns: &[ResolvedColumn],
    child_columns: &[ResolvedColumn],
    key_col_name: &str,
    js_mode: bool,
    row_access: impl Fn(&str, &str) -> String,
) -> String {
    let key_type = parent_columns
        .iter()
        .find(|c| c.name == key_col_name)
        .map_or("unknown", |c| c.full_type.as_str());

    let mut out = String::new();
    if js_mode {
        let _ = writeln!(out, "\tconst result = [];");
        let _ = writeln!(out, "\tconst index = new Map();");
    } else {
        let _ = writeln!(out, "\tconst result: {parent_struct_name}[] = [];");
        let _ = writeln!(out, "\tconst index = new Map<unknown, {parent_struct_name}>();");
    }
    let _ = writeln!(out, "\tfor (const row of flatRows) {{");
    let _ = writeln!(out, "\t\tconst key = {};", row_access(key_col_name, key_type));
    let _ = writeln!(out, "\t\tlet parent = index.get(key);");
    let _ = writeln!(out, "\t\tif (!parent) {{");
    let _ = writeln!(out, "\t\t\tparent = {{");
    out.push_str(&generate_ts_row_object_literal(
        parent_columns,
        "\t\t\t\t",
        TsRowShape::Flat,
        &row_access,
    ));
    let _ = writeln!(out, "\t\t\t\tchildren: [],");
    let _ = writeln!(out, "\t\t\t}};");
    let _ = writeln!(out, "\t\t\tindex.set(key, parent);");
    let _ = writeln!(out, "\t\t\tresult.push(parent);");
    let _ = writeln!(out, "\t\t}}");
    let _ = writeln!(out, "\t\tparent.children.push({{");
    out.push_str(&generate_ts_row_object_literal(
        child_columns,
        "\t\t\t",
        TsRowShape::Flat,
        &row_access,
    ));
    let _ = writeln!(out, "\t\t}});");
    let _ = writeln!(out, "\t}}");
    let _ = writeln!(out, "\treturn result;");
    out
}

/// Render `name` as a JSDoc `@property`/`@param` name token.
///
/// JSDoc tag syntax has no quoted or bracketed name form -- the name is a
/// bare, whitespace-delimited token right after the `{type}` capture -- so
/// neither of #215's two TypeScript answers to a hostile column name apply
/// here. [`ts_property_key`]'s `"my col"` quoting and [`ts_index_access`]'s
/// `row["my col"]` bracket access are both TypeScript/JavaScript *value*
/// syntax; a `@property`/`@param` name is not a value position and cannot
/// carry a string literal or a bracket expression. This is the same "no
/// quoted form" situation `scythe_backend::naming::param_name` already
/// resolves for parameter bindings across every target language, so the fix
/// here is the same one: fold every character an identifier cannot hold
/// into `_`, and prefix a leading digit so the token still opens like one.
///
/// The JSDoc name can therefore read differently from the row struct's own
/// field spelling, which deliberately keeps the raw SQL column name (see
/// [`ts_property_key`]'s doc comment) because it is cast straight onto the
/// driver's row. That divergence is unavoidable once the name has to fit a
/// syntax with no quoting at all -- it is the same trade-off every
/// `sanitize_field_names` backend already accepts, for the same reason.
pub fn js_doc_name(name: &str) -> String {
    if is_ts_identifier(name) {
        return name.to_string();
    }
    let mut mangled = String::with_capacity(name.len());
    for ch in name.chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' || ch == '$' {
            mangled.push(ch);
        } else {
            mangled.push('_');
        }
    }
    if mangled.starts_with(|c: char| c.is_ascii_digit()) {
        mangled.insert(0, '_');
    }
    mangled
}

/// Render one JSDoc `@property` line for a row typedef.
///
/// This function's source is grepped by a dedicated test
/// (`test_js_property_line_source_cannot_emit_optional_syntax_into_the_name_position`)
/// to guarantee no future edit can reintroduce JSDoc's bracket-optional
/// (`[name]`) or `?`-suffix property syntax here. A nullable SQL column is a
/// property that is always present on the row and may hold `null` --
/// `{T | null}` -- never a property that may be *absent*, which is what
/// `[name]`/`name?` mean in JSDoc. `col.full_type` already carries the
/// `| null` suffix when `col.nullable` is true (computed once, upstream, by
/// the type resolver -- see [`ResolvedColumn`]), so this function has no
/// reason to branch on `col.nullable` at all: there is deliberately no such
/// conditional here for the grep guard to catch a regression of.
///
/// The name goes through [`js_doc_name`] because a column is not guaranteed
/// to be identifier-shaped and JSDoc's `@property` name has no quoted form
/// -- see that function's doc comment.
// jsdoc-property-line-start
pub fn js_property_line(col: &ResolvedColumn) -> String {
    format!(" * @property {{{}}} {}", col.full_type, js_doc_name(&col.field_name))
}
// jsdoc-property-line-end

/// True when every column's key can be spelled as a bare JSDoc `@property`
/// name. See [`render_row_typedef_body`] for why that governs which of two
/// `@typedef` forms a row gets.
fn every_key_is_a_bare_jsdoc_name(columns: &[ResolvedColumn]) -> bool {
    columns.iter().all(|col| is_ts_identifier(&col.field_name))
}

/// Render the `@typedef` line(s) describing a row's shape, choosing between
/// JSDoc's two forms according to whether any key needs quoting.
///
/// A generated row typedef describes the object the *driver* hands back:
/// the `javascript-*` query fns end in `return rows;`, so the runtime keys
/// are the column's own SQL spelling, exactly as in TypeScript mode, where
/// [`ts_property_key`] quotes rather than mangles for precisely this reason.
///
/// JSDoc has two ways to describe an object and they do not have the same
/// expressive power, which is what forces the branch here:
///
/// * `@typedef {object} Name` plus one `@property {T} key` line each. The
///   `@property` name is a bare token -- TypeScript's JSDoc parser rejects a
///   quoted one with `TS1003: Identifier expected` -- so this form simply
///   cannot describe a key like `my col`.
/// * `@typedef {{ "my col": string, id: number }} Name`, an inline object
///   type expression, which accepts quoted keys and checks clean.
///
/// Mangling the name to fit the first form would be a silent wrong answer,
/// not a cosmetic one: `@property {string} my_col` tells `tsc --checkJs`
/// that the row has a `my_col` property, so `row["my col"]` -- the access
/// that actually works at runtime -- becomes an error, while `row.my_col`
/// type-checks and is `undefined`. That is the same trade the row-key
/// contract rejects everywhere else in this file.
///
/// The `@property` form is kept for the overwhelmingly common all-identifier
/// case so ordinary generated output stays byte-identical and stays readable;
/// the type-literal form is used only where the first form would lie.
fn render_row_typedef_body(out: &mut String, struct_name: &str, columns: &[ResolvedColumn], children_of: Option<&str>) {
    if every_key_is_a_bare_jsdoc_name(columns) {
        let _ = writeln!(out, " * @typedef {{object}} {}", struct_name);
        for col in columns {
            let _ = writeln!(out, "{}", js_property_line(col));
        }
        if let Some(child_struct_name) = children_of {
            let _ = writeln!(out, " * @property {{{}[]}} children", child_struct_name);
        }
        return;
    }

    let mut fields: Vec<String> = columns
        .iter()
        .map(|col| format!("{}: {}", ts_property_key(&col.field_name), col.full_type))
        .collect();
    if let Some(child_struct_name) = children_of {
        fields.push(format!("children: {child_struct_name}[]"));
    }
    let _ = writeln!(out, " * @typedef {{{{ {} }}}} {}", fields.join(", "), struct_name);
}

/// Render a plain-JS JSDoc `@typedef` for a row -- the JSDoc-mode
/// counterpart of [`generate_ts_interface_row_struct`], used by the
/// `javascript-*` emit mode of the TypeScript backends (#81). The
/// nullable-as-`T | null` rule applies uniformly here too, via either
/// [`js_property_line`] or the column's `full_type` directly; see
/// [`render_row_typedef_body`] for which form a given row gets.
pub fn generate_js_typedef_row_struct(struct_name: &str, query_name: &str, columns: &[ResolvedColumn]) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "/**");
    let _ = writeln!(out, " * Row type for {} queries.", query_name);
    render_row_typedef_body(&mut out, struct_name, columns, None);
    let _ = write!(out, " */");
    out
}

/// Render a generic JSDoc `@typedef` from arbitrary `(name, type)` fields --
/// used for `:batch` params objects, which are built from [`ResolvedParam`]s
/// rather than [`ResolvedColumn`]s and so carry no SQL nullability to encode,
/// and for composite type typedefs.
///
/// `name` goes through [`js_doc_name`] like every other JSDoc name token.
/// `ResolvedParam::field_name` is already identifier-mangled unconditionally
/// (`scythe_backend::naming::param_name` has no `sanitize_field_names`
/// opt-out, unlike columns), so this is a no-op for the batch-params caller;
/// it is load-bearing for the composite-field caller, whose names go through
/// `to_camel_case` only and can still carry non-identifier characters.
pub fn generate_js_typedef(type_name: &str, description: &str, fields: &[(String, String)]) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "/**");
    let _ = writeln!(out, " * {}", description);
    let _ = writeln!(out, " * @typedef {{object}} {}", type_name);
    for (name, ty) in fields {
        let _ = writeln!(out, " * @property {{{}}} {}", ty, js_doc_name(name));
    }
    let _ = write!(out, " */");
    out
}

/// Render paired child + parent JSDoc `@typedef`s for a `:grouped` query --
/// the JSDoc-mode counterpart of [`generate_grouped_interface_structs`].
pub fn generate_js_grouped_typedef_structs(
    child_struct_name: &str,
    parent_struct_name: &str,
    parent_columns: &[ResolvedColumn],
    child_columns: &[ResolvedColumn],
) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "/**");
    let _ = writeln!(out, " * Child row type for grouped query.");
    render_row_typedef_body(&mut out, child_struct_name, child_columns, None);
    let _ = writeln!(out, " */");
    let _ = writeln!(out);
    let _ = writeln!(out, "/**");
    let _ = writeln!(out, " * Parent row type for grouped query.");
    render_row_typedef_body(&mut out, parent_struct_name, parent_columns, Some(child_struct_name));
    let _ = write!(out, " */");
    out
}

/// Render a JSDoc inline type cast: `/** @type {T} */ (expr)`.
///
/// The JSDoc analog of a TypeScript `as T` assertion, for plain `.js` files
/// checked with `tsc --checkJs`. `as` is TS-only syntax and would make the
/// file fail to parse as JavaScript, so the `javascript-*` emit mode uses
/// this everywhere a TypeScript backend would write `expr as T`.
pub fn js_type_cast(ty: &str, expr: &str) -> String {
    format!("/** @type {{{ty}}} */ ({expr})")
}

/// Render a JSDoc block combining a one-line description, one `@param` tag
/// per `(name, type)` pair, and a `@returns` tag -- the JSDoc-mode
/// counterpart of a TypeScript function's inline `(name: Type): Ret`
/// annotations, which a plain `.js` file cannot carry on the signature
/// itself.
///
/// `name` goes through [`js_doc_name`] for the same reason [`js_property_line`]
/// does. Every caller today passes an already-mangled `ResolvedParam::field_name`
/// (or a literal like `"sql"`/`"items"`/`"count"`), so this is a no-op in
/// practice, but it keeps `@param` from becoming the one JSDoc position that
/// silently regresses if a future caller ever hands it a raw SQL name.
pub fn generate_jsdoc_fn_header(description: &str, sig_params: &[(String, String)], ret_type: &str) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "/**");
    let _ = writeln!(out, " * {}", description);
    for (name, ty) in sig_params {
        let _ = writeln!(out, " * @param {{{}}} {}", ty, js_doc_name(name));
    }
    let _ = writeln!(out, " * @returns {{{}}}", ret_type);
    let _ = write!(out, " */");
    out
}

/// Render a JS function signature line with plain parameter names and no
/// type annotations -- the JSDoc-mode counterpart of a TypeScript
/// `name: Type` signature (see [`generate_jsdoc_fn_header`] for where the
/// types go instead).
pub fn js_fn_signature_line(is_async: bool, name: &str, sig_params: &[(String, String)]) -> String {
    let params_inline = sig_params.iter().map(|(n, _)| n.clone()).collect::<Vec<_>>().join(", ");
    let keyword = if is_async {
        "export async function"
    } else {
        "export function"
    };
    format!("{keyword} {name}({params_inline}) {{")
}

/// Generate a Zod enum schema from enum values.
///
/// `naming` is the backend manifest's [`NamingConfig`], and is what makes
/// the variant keys here identical to the ones the `interface` path emits
/// through [`scythe_backend::naming::enum_variant_name`] (#216). Calling
/// `to_pascal_case` directly instead -- which is what this did -- skips that
/// function's identifier sanitisation, so a SQL enum value that is not
/// already identifier-shaped came out differently in the two modes: the
/// value `in-active` became `InActive` under `interface` and `In-active`
/// under `zod`, and the latter is not a valid object key at all.
///
/// Both the `z.enum([...])` members and the const's values are string
/// literals holding a value that came from user DDL, so both go through
/// [`escape_ts_double_quoted_literal`]; an enum value containing a `"` or a
/// `\` would otherwise terminate or corrupt the literal.
pub fn generate_zod_enum(type_name: &str, values: &[String], naming: &scythe_backend::naming::NamingConfig) -> String {
    let schema_name = format!("{type_name}Schema");
    let mut out = String::new();
    let variants: Vec<String> = values
        .iter()
        .map(|v| format!("\"{}\"", escape_ts_double_quoted_literal(v)))
        .collect();
    let _ = writeln!(out, "export const {} = z.enum([{}]);", schema_name, variants.join(", "));
    let _ = writeln!(out);
    let _ = write!(out, "export type {} = z.infer<typeof {}>;", type_name, schema_name);
    let _ = writeln!(out);
    let _ = writeln!(out);
    let _ = writeln!(out, "export const {} = {{", type_name);
    for value in values {
        let key = scythe_backend::naming::enum_variant_name(value, naming);
        let _ = writeln!(
            out,
            "\t{}: \"{}\",",
            ts_property_key(&key),
            escape_ts_double_quoted_literal(value)
        );
    }
    let _ = write!(out, "}} as const;");
    out
}

/// Render the JSDoc-mode enum definition: a frozen values object plus the
/// union `@typedef` derived from it.
///
/// `as const` is TypeScript-only syntax, so the literal narrowing the TS path
/// gets from it has to come from a JSDoc cast here. The cast must sit on the
/// *initializer expression*, never on the declaration:
///
/// ```js
/// export const XValues = /** @type {const} */ ({ A: "a" });  // narrows
/// /** @type {const} */ export const XValues = { A: "a" };    // TS2304
/// ```
///
/// There is no `const` *type* for JSDoc to name — `const` is only meaningful
/// as an assertion applied to an expression — so the declaration form was
/// never valid in any TypeScript version. All three `javascript-*` emitters
/// used it until the tool-validation schema grew an enum column and
/// `tsc --checkJs` rejected every one of them with
/// `TS2304: Cannot find name 'const'`.
///
/// It lives here, rather than as three byte-identical copies in
/// `typescript_pg.rs` / `typescript_postgres.rs` / `typescript_mysql2.rs`,
/// because those copies are exactly why one wrong spelling took three fixes
/// to remove.
pub fn generate_js_enum_def(type_name: &str, variants: &[(String, String)]) -> String {
    let values_name = format!("{type_name}Values");
    let mut out = String::new();
    let _ = writeln!(out, "export const {} = /** @type {{const}} */ ({{", values_name);
    for (variant, value) in variants {
        let _ = writeln!(out, "\t{}: \"{}\",", variant, value);
    }
    let _ = writeln!(out, "}});");
    let _ = writeln!(out);
    let _ = write!(
        out,
        "/** @typedef {{typeof {}[keyof typeof {}]}} {} */",
        values_name, values_name, type_name
    );
    out
}

/// Wrap the value a generated function returns in `<parser>.parse(...)`.
///
/// `body` is a function body without its closing brace whose last statement is a
/// `\treturn <expr>;` indented by exactly one tab -- the shape every `:one`, `:opt`, `:many`
/// and `:grouped` emitter produces, including the multi-line `return { ... };` object literals
/// of the composite and `camelCase` paths. A `return` nested deeper (an early `return null;`
/// inside an `if`) carries more indentation and is left alone. The expression may span several
/// lines; only its first and last characters move.
///
/// Fails instead of returning `body` unchanged when there is no such statement: a caller that
/// asked for validation and silently got none would ship an unvalidated function.
pub fn wrap_final_return_in_parse(body: &str, parser: &str) -> Result<String, ScytheError> {
    const RETURN: &str = "\n\treturn ";
    let missing = || {
        ScytheError::new(
            ErrorCode::InternalError,
            "generated function body has no final `return <expr>;` statement to validate".to_string(),
        )
    };
    let at = body.rfind(RETURN).ok_or_else(missing)?;
    let expr_start = at + RETURN.len();
    let expr = body[expr_start..].trim_end().strip_suffix(';').ok_or_else(missing)?;
    Ok(format!("{}{parser}.parse({expr});\n", &body[..expr_start]))
}

/// The `$N` positions that only ever bound a result's row count: every occurrence of the
/// placeholder sits right after `LIMIT` or `OFFSET`, or after `FETCH FIRST` / `FETCH NEXT`, in
/// `sql`.
///
/// Those clauses are the one place a caller always holds a plain JS number, while the analyzer
/// types the placeholder `int64` (`bigint`) -- so a driver that returns `int8` as a string would
/// otherwise force a `string` parameter on `LIMIT $1`. A placeholder that is also compared or
/// assigned elsewhere (`WHERE id >= $1 LIMIT $1`) is a real int8 value too and is not listed: its
/// parameter keeps the configured int8 type. The operand may carry a cast, `$1::bigint` or
/// `CAST($1 AS bigint)`. `LIMIT ALL`, a literal count and an expression (`LIMIT LEAST($1, 100)`)
/// bind no placeholder directly and yield nothing.
///
/// Comments, string literals, quoted identifiers and dollar-quoted bodies are blanked first, as the
/// shared SQL lexer classifies them, so text inside them never counts.
pub fn limit_offset_param_positions(sql: &str) -> Vec<i64> {
    let masked = mask_sql_text(sql);
    let tokens = sql_tokens(&masked);
    let mut bound = Vec::new();
    for (index, token) in tokens.iter().enumerate() {
        let operand = match token.to_ascii_lowercase().as_str() {
            "limit" | "offset" => index + 1,
            "fetch" if tokens.get(index + 1).is_some_and(|next| is_fetch_direction(next)) => index + 2,
            _ => continue,
        };
        if let Some(position) = row_count_placeholder(&tokens, operand) {
            bound.push(position);
        }
    }
    let occurrences = |positions: &[i64], wanted: i64| positions.iter().filter(|position| **position == wanted).count();
    let used: Vec<i64> = tokens.iter().filter_map(|token| placeholder_position(token)).collect();
    let mut exclusive: Vec<i64> = bound
        .iter()
        .copied()
        .filter(|position| occurrences(&bound, *position) == occurrences(&used, *position))
        .collect();
    exclusive.sort_unstable();
    exclusive.dedup();
    exclusive
}

// Integer type names a row count may be cast to with `CAST($N AS <type>)`.
const ROW_COUNT_CAST_TYPES: [&str; 7] = ["bigint", "int8", "integer", "int", "int4", "smallint", "int2"];

// The position of the placeholder `tokens[operand..]` starts with as a row count: `$N`
// (`$N::bigint` included, as the `::` cast leaves `$N` first) or `CAST($N AS <integer type>)`.
fn row_count_placeholder(tokens: &[&str], operand: usize) -> Option<i64> {
    let token = tokens.get(operand)?;
    if !token.eq_ignore_ascii_case("cast") {
        return placeholder_position(token);
    }
    let [open, placeholder, as_keyword, target] = tokens.get(operand + 1..operand + 5)? else {
        return None;
    };
    let is_cast = *open == "("
        && as_keyword.eq_ignore_ascii_case("as")
        && ROW_COUNT_CAST_TYPES
            .iter()
            .any(|name| target.eq_ignore_ascii_case(name));
    is_cast.then(|| placeholder_position(placeholder)).flatten()
}

// Whether `token` is the `FIRST` or `NEXT` of a `FETCH FIRST|NEXT <count> ROWS` clause.
fn is_fetch_direction(token: &str) -> bool {
    token.eq_ignore_ascii_case("first") || token.eq_ignore_ascii_case("next")
}

// The `N` of a `$N` placeholder token.
fn placeholder_position(token: &str) -> Option<i64> {
    token.strip_prefix('$')?.parse().ok()
}

// Split masked SQL into words (ASCII alphanumerics, `_` and non-ASCII characters, which may also
// hold `$` after their first character, as in the identifiers `price$1` and `é$1`), placeholders (`$N`) and single punctuation
// characters; whitespace separates tokens and is dropped.
fn sql_tokens(masked: &str) -> Vec<&str> {
    let is_word = |c: char| c.is_ascii_alphanumeric() || c == '_' || (!c.is_ascii() && !c.is_whitespace());
    let mut tokens = Vec::new();
    let mut chars = masked.char_indices().peekable();
    while let Some((start, c)) = chars.next() {
        if c.is_whitespace() {
            continue;
        }
        let mut end = start + c.len_utf8();
        if is_word(c) || c == '$' {
            while let Some(&(next, n)) = chars.peek() {
                if !(is_word(n) || (c != '$' && n == '$')) {
                    break;
                }
                end = next + n.len_utf8();
                chars.next();
            }
        }
        tokens.push(&masked[start..end]);
    }
    tokens
}

// `sql` with every comment, string literal, quoted identifier and dollar-quoted body replaced by
// spaces, keeping the code (including `$N` placeholders) in place.
fn mask_sql_text(sql: &str) -> String {
    tokenize_sql(sql, SqlDialect::PostgreSQL)
        .into_iter()
        .map(|(kind, text)| {
            if kind == SqlSpanKind::Code {
                text
            } else {
                " ".repeat(text.chars().count())
            }
        })
        .collect()
}

/// What an `@variants` query adds to a TypeScript or JavaScript query function.
///
/// Built once per query by [`ts_variant_query`] so every backend renders the
/// SQL, the selector functions and the leading arguments from one place.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TsVariantQuery {
    /// The selector functions of the query's variants, emitted ahead of the
    /// query function (empty for an ordinary query).
    pub selectors: String,
    /// The SQL as the body of a template literal: escaped, with each marker
    /// replaced by a call of its variant's selector.
    pub sql: String,
    /// The leading signature arguments: the connection argument, then one
    /// argument per variant typed as the union of its keys.
    pub leading_params: Vec<(String, String)>,
}

/// Render the SQL, selectors and leading arguments of one query.
///
/// `cleaned_sql` is the query SQL after comment stripping and placeholder
/// rewriting, still holding `{{name}}` markers, lexed under `dialect`. Only a
/// marker in live SQL is replaced (see [`scythe_core::variants::splice`]); the
/// text around the markers is escaped for a template literal as one piece.
/// `typed` marks TypeScript output. `leading` is the connection argument's
/// name and type; a variant whose argument would shadow it is rejected.
///
/// Each variant becomes a function holding a `switch` over its keys that
/// returns the fixed SQL text of the matching option and throws on any other
/// value, so the SQL is chosen among strings the generated file contains and
/// never built from what the caller passes.
pub fn ts_variant_query(
    analyzed: &AnalyzedQuery,
    cleaned_sql: &str,
    dialect: SqlDialect,
    typed: bool,
    leading: (&str, &str),
    naming: &NamingConfig,
) -> Result<TsVariantQuery, ScytheError> {
    reject_connection_shadowing(analyzed, leading.0, naming)?;
    let sql = variants::splice(
        cleaned_sql,
        dialect,
        &analyzed.variants,
        escape_ts_template_literal,
        |index| {
            let spec = &analyzed.variants[index];
            format!(
                "${{{}({})}}",
                ts_variant_selector_name(&analyzed.name, &spec.name),
                param_name(&spec.name, naming)
            )
        },
    );
    let leading_params = std::iter::once((leading.0.to_string(), leading.1.to_string()))
        .chain(ts_variant_sig_params(analyzed, naming))
        .collect();
    Ok(TsVariantQuery {
        selectors: ts_variant_selectors(analyzed, typed),
        sql,
        leading_params,
    })
}

/// The module-level function of one variant: `LIST_USERS_ORDER`. Unique per
/// output file only while no two queries produce the same name, which
/// [`super::reject_variant_selector_conflicts`] checks.
pub(crate) fn ts_variant_selector_name(query_name: &str, variant: &str) -> String {
    format!(
        "{}_{}",
        to_screaming_snake_case(query_name),
        to_screaming_snake_case(variant)
    )
}

fn reject_connection_shadowing(
    analyzed: &AnalyzedQuery,
    connection: &str,
    naming: &NamingConfig,
) -> Result<(), ScytheError> {
    match analyzed
        .variants
        .iter()
        .find(|spec| param_name(&spec.name, naming) == connection)
    {
        None => Ok(()),
        Some(spec) => Err(ScytheError::invalid_annotation(format!(
            "@variants {} becomes the argument `{connection}`, which the generated function already uses for the \
             database connection; rename the variant",
            spec.name
        ))
        .in_query(&analyzed.name)),
    }
}

fn ts_variant_selectors(analyzed: &AnalyzedQuery, typed: bool) -> String {
    let mut out = String::new();
    for spec in &analyzed.variants {
        let (key_type, return_type) = if typed {
            (format!(": {}", ts_variant_key_union(spec)), ": string")
        } else {
            (String::new(), "")
        };
        let _ = writeln!(
            out,
            "function {}(key{key_type}){return_type} {{",
            ts_variant_selector_name(&analyzed.name, &spec.name)
        );
        let _ = writeln!(out, "\tswitch (key) {{");
        for option in &spec.options {
            let _ = writeln!(out, "\t\tcase \"{option}\":\n\t\t\treturn \"{option}\";");
        }
        let _ = writeln!(out, "\t\tdefault:");
        let _ = writeln!(out, "\t\t\tthrow new Error(\"scythe: invalid {} value\");", spec.name);
        let _ = writeln!(out, "\t}}\n}}\n");
    }
    out
}

// The signature arguments an `@variants` query adds ahead of its SQL
// parameters: one per variant, typed as the union of its keys.
fn ts_variant_sig_params(analyzed: &AnalyzedQuery, naming: &NamingConfig) -> Vec<(String, String)> {
    analyzed
        .variants
        .iter()
        .map(|spec| (param_name(&spec.name, naming), ts_variant_key_union(spec)))
        .collect()
}

fn ts_variant_key_union(spec: &VariantSpec) -> String {
    spec.options
        .iter()
        .map(|option| format!("\"{option}\""))
        .collect::<Vec<_>>()
        .join(" | ")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Regression coverage for #215: a column name that is not a valid TS
    /// identifier must be quoted, not spliced bare into a property-key
    /// position.
    #[test]
    fn ts_property_key_quotes_non_identifier_names() {
        assert_eq!(ts_property_key("with-dash"), "\"with-dash\"");
        assert_eq!(ts_property_key("my col"), "\"my col\"");
        assert_eq!(ts_property_key("1st"), "\"1st\"");
    }

    /// A reserved word is a valid TS property key unquoted -- #215 is about
    /// identifier *shape*, not keyword-ness (unlike #180/#151's field-name
    /// mangling, which is the opposite: keyword-ness, not shape).
    #[test]
    fn ts_property_key_leaves_valid_identifiers_and_keywords_bare() {
        assert_eq!(ts_property_key("user_id"), "user_id");
        assert_eq!(ts_property_key("class"), "class");
        assert_eq!(ts_property_key("_private"), "_private");
        assert_eq!(ts_property_key("$special"), "$special");
    }

    #[test]
    fn ts_property_key_escapes_a_quote_inside_the_name() {
        assert_eq!(ts_property_key("weird\"name"), "\"weird\\\"name\"");
    }

    fn postgres_manifest() -> BackendManifest {
        crate::backends::parse_manifest(include_str!("../../manifests/typescript-pg.toml"))
            .expect("TypeScript PostgreSQL manifest must parse")
    }

    #[test]
    fn json_runtime_types_follow_postgresql_json_encoding() {
        let manifest = postgres_manifest();
        assert_eq!(resolve_ts_json_runtime_type("decimal", &manifest).unwrap(), "number");
        assert_eq!(
            resolve_ts_json_runtime_type("datetime_tz", &manifest).unwrap(),
            "string"
        );
        assert_eq!(resolve_ts_json_runtime_type("bytes", &manifest).unwrap(), "string");
        assert_eq!(
            resolve_ts_json_runtime_type("enum::order_status", &manifest).unwrap(),
            "OrderStatus"
        );
        assert_eq!(
            resolve_ts_json_runtime_type("array<nullable<int32>>", &manifest).unwrap(),
            "Array<number | null>"
        );
        assert_eq!(
            resolve_ts_json_runtime_type("composite::shipping_address", &manifest).unwrap(),
            "ShippingAddressJson"
        );
        assert_eq!(
            resolve_ts_json_runtime_type("json_typed<ApiPayload>", &manifest).unwrap(),
            "ApiPayload"
        );
        assert!(resolve_ts_json_runtime_type("unknown", &manifest).is_err());
        assert!(resolve_ts_json_runtime_type("future_geography", &manifest).is_err());
    }

    #[test]
    fn nested_interface_preserves_raw_json_keys_and_required_nullability() {
        let nested = NestedStructInfo {
            name: "get_orders_row_orders".to_string(),
            fields: vec![
                scythe_core::analyzer::NestedFieldInfo {
                    name: "createdAt".to_string(),
                    neutral_type: "datetime_tz".to_string(),
                    nullable: false,
                },
                scythe_core::analyzer::NestedFieldInfo {
                    name: "delivery notes".to_string(),
                    neutral_type: "string".to_string(),
                    nullable: true,
                },
            ],
        };
        assert_eq!(
            generate_ts_nested_interface(&nested, &postgres_manifest()).unwrap(),
            "/** JSON object produced for get_orders_row_orders. */\n\
             export interface GetOrdersRowOrders {\n\
             \tcreatedAt: string;\n\
             \t\"delivery notes\": string | null;\n\
             }"
        );
    }

    #[test]
    fn json_composite_interface_is_distinct_from_driver_native_type() {
        let composite = CompositeInfo {
            sql_name: "shipping_address".to_string(),
            fields: vec![scythe_core::analyzer::CompositeFieldInfo {
                name: "zip_code".to_string(),
                neutral_type: "int32".to_string(),
                nullable: true,
            }],
        };
        assert_eq!(
            generate_ts_json_composite_interface(&composite, &postgres_manifest()).unwrap(),
            "/** JSON representation of composite type shipping_address. */\n\
             export interface ShippingAddressJson {\n\
             \tzip_code: number | null;\n\
             }"
        );
    }

    #[test]
    fn zod_array_uses_custom_nested_element_type_without_recursive_validation() {
        assert_eq!(
            ts_type_to_zod("Array<GetOrdersRowOrders | null>"),
            "z.array(z.custom<GetOrdersRowOrders>().nullable())"
        );
    }

    fn column(
        name: &str,
        lang_type: &str,
        nullable: bool,
        group: Option<&str>,
        nullable_before_join: bool,
    ) -> ResolvedColumn {
        ResolvedColumn {
            name: name.to_string(),
            field_name: name.to_string(),
            lang_type: lang_type.to_string(),
            full_type: if nullable {
                format!("{lang_type} | null")
            } else {
                lang_type.to_string()
            },
            neutral_type: "string".to_string(),
            sql_type: "text".to_string(),
            nullable,
            join_group: group.map(str::to_string),
            nullable_before_join,
        }
    }

    /// The example from the issue: `orders.total` is NOT NULL so it
    /// discriminates the join, while `orders.notes` is independently nullable.
    fn user_orders_columns() -> Vec<ResolvedColumn> {
        vec![
            column("id", "number", false, None, false),
            column("name", "string", false, None, false),
            column("total", "string", true, Some("o"), false),
            column("notes", "string", true, Some("o"), true),
        ]
    }

    #[test]
    fn emits_a_union_that_ties_the_outer_join_columns_together() {
        let out = generate_ts_union_row_struct("GetUserOrdersRow", "GetUserOrders", &user_orders_columns(), None);

        assert!(out.contains("export type GetUserOrdersRow = {"), "{out}");
        // Inner-side columns stay in the base object.
        assert!(out.contains("\tid: number;"), "{out}");
        assert!(out.contains("\tname: string;"), "{out}");
        // Matched: total is non-null, notes keeps its own nullability.
        assert!(out.contains("| { total: string; notes: string | null }"), "{out}");
        // Unmatched: the whole group is null together.
        assert!(out.contains("| { total: null; notes: null }"), "{out}");
        assert!(out.ends_with(");"), "type alias must be terminated: {out}");
    }

    /// Without a NOT NULL column on the outer side there is no discriminant,
    /// so the flat shape is already exact and a union would add nothing.
    #[test]
    fn falls_back_to_the_flat_interface_when_no_column_discriminates() {
        let columns = vec![
            column("id", "number", false, None, false),
            column("notes", "string", true, Some("o"), true),
        ];

        let out = generate_ts_union_row_struct("R", "Q", &columns, None);

        assert!(out.contains("export interface R {"), "{out}");
        assert!(!out.contains(" & ("), "no union without a discriminant: {out}");
    }

    #[test]
    fn falls_back_to_the_flat_interface_when_there_is_no_outer_join() {
        let columns = vec![
            column("id", "number", false, None, false),
            column("name", "string", false, None, false),
        ];

        let out = generate_ts_union_row_struct("R", "Q", &columns, None);

        assert_eq!(out, generate_ts_interface_row_struct("R", "Q", &columns));
    }

    /// mysql2 rows must extend RowDataPacket. A union cannot use `extends`, so
    /// the base is intersected instead.
    #[test]
    fn intersects_the_base_type_when_the_target_requires_one() {
        let out = generate_ts_union_row_struct("R", "Q", &user_orders_columns(), Some("RowDataPacket"));

        assert!(out.contains("export type R = RowDataPacket & {"), "{out}");
    }

    /// Two independently outer-joined relations each get their own
    /// match/no-match alternative rather than being conflated.
    #[test]
    fn emits_one_alternative_per_join_group() {
        let columns = vec![
            column("id", "number", false, None, false),
            column("total", "string", true, Some("o"), false),
            column("addr", "string", true, Some("a"), false),
        ];

        let out = generate_ts_union_row_struct("R", "Q", &columns, None);

        assert!(out.contains("| { total: string }"), "{out}");
        assert!(out.contains("| { total: null }"), "{out}");
        assert!(out.contains("| { addr: string }"), "{out}");
        assert!(out.contains("| { addr: null }"), "{out}");
        assert_eq!(out.matches(" & (").count(), 2, "one group per relation: {out}");
    }

    /// This must fail before the fix: a join group `discriminated_join_groups`
    /// drops -- every projected column already nullable in the schema -- got
    /// no union variant, and the base-field loop filtered on
    /// `join_group.is_none()`, so its columns were declared nowhere. The
    /// query below selects four columns; the row type declared two. The
    /// whole-query case is caught by the flat-interface fallback, so only a
    /// query mixing a discriminated group with an undiscriminated one
    /// reaches it.
    #[test]
    fn keeps_columns_from_join_groups_that_carry_no_discriminant() {
        let columns = vec![
            column("id", "number", false, None, false),
            // Undiscriminated group: nullable in the schema before any join.
            column("bio", "string", true, Some("p"), true),
            column("website", "string", true, Some("p"), true),
            // Discriminated group: NOT NULL in the schema, so it can only be
            // null when the join found no row.
            column("label", "string", true, Some("b"), false),
        ];

        let out = generate_ts_union_row_struct("R", "Q", &columns, None);

        assert!(out.contains("bio: string | null;"), "{out}");
        assert!(out.contains("website: string | null;"), "{out}");
        assert!(out.contains("| { label: string }"), "{out}");
        assert!(out.contains("| { label: null }"), "{out}");
        assert_eq!(
            out.matches(" & (").count(),
            1,
            "only the discriminated group becomes a union: {out}"
        );
    }

    /// The Zod counterpart of the case above. The doc comment on
    /// `generate_zod_union_row_struct` promises its inferred type matches the
    /// interface form, so the two base-field filters have to agree; they did
    /// not, and `z.infer` produced a type missing the undiscriminated group's
    /// columns while the interface declared them.
    #[test]
    fn zod_keeps_columns_from_join_groups_that_carry_no_discriminant() {
        let columns = vec![
            column("id", "number", false, None, false),
            column("bio", "string", true, Some("p"), true),
            column("website", "string", true, Some("p"), true),
            column("label", "string", true, Some("b"), false),
        ];

        let out = generate_zod_union_row_struct("R", "Q", &columns);

        assert!(out.contains("bio:"), "{out}");
        assert!(out.contains("website:"), "{out}");
        assert!(out.contains("label:"), "{out}");
    }

    #[test]
    fn escape_ts_template_literal_escapes_backtick_dollar_brace_and_backslash() {
        let out = escape_ts_template_literal(r"a`b${c}d\e");
        assert_eq!(out, r"a\`b\${c}d\\e");
    }

    /// Backslash must be escaped first: if `${` or `` ` `` were escaped
    /// before backslash, the backslash this pass inserts ahead of them
    /// would itself get doubled by the backslash pass, corrupting the
    /// escape sequence.
    #[test]
    fn escape_ts_template_literal_does_not_double_escape_inserted_backslashes() {
        let out = escape_ts_template_literal("`${x}");
        // Exactly one backslash ahead of each special character, not two.
        assert_eq!(out, r"\`\${x}");
    }

    #[test]
    fn escape_ts_template_literal_leaves_plain_sql_untouched() {
        let out = escape_ts_template_literal("SELECT id, name FROM users WHERE id = $1");
        assert_eq!(out, "SELECT id, name FROM users WHERE id = $1");
    }

    #[test]
    fn escape_ts_double_quoted_literal_escapes_quote_and_backslash() {
        let out = escape_ts_double_quoted_literal(r#"a"b\c"#);
        assert_eq!(out, r#"a\"b\\c"#);
    }

    #[test]
    fn parse_bool_option_accepts_true_spellings_case_insensitively() {
        for value in ["true", "True", "TRUE", "1", "yes", "Yes", "YES"] {
            assert!(
                parse_bool_option("outer_join_unions", value).unwrap(),
                "expected {value} to parse as true"
            );
        }
    }

    #[test]
    fn parse_bool_option_accepts_false_spellings_case_insensitively() {
        for value in ["false", "False", "FALSE", "0", "no", "No", "NO"] {
            assert!(
                !parse_bool_option("outer_join_unions", value).unwrap(),
                "expected {value} to parse as false"
            );
        }
    }

    /// This must fail before the fix: the old `matches!(value.as_str(), "true" | "1" | "yes")`
    /// silently mapped every one of these to `false` instead of reporting an error.
    #[test]
    fn parse_bool_option_rejects_unrecognized_values_with_an_error_naming_the_option() {
        for value in ["on", "maybe", ""] {
            let err =
                parse_bool_option("outer_join_unions", value).expect_err(&format!("expected '{value}' to be rejected"));
            let message = err.to_string();
            assert!(
                message.contains("outer_join_unions"),
                "error should name the option: {message}"
            );
            assert!(message.contains(value), "error should include the bad value: {message}");
        }
    }

    fn bytes_column(name: &str, lang_type: &str, nullable: bool) -> ResolvedColumn {
        ResolvedColumn {
            name: name.to_string(),
            field_name: name.to_string(),
            lang_type: lang_type.to_string(),
            full_type: if nullable {
                format!("{lang_type} | null")
            } else {
                lang_type.to_string()
            },
            neutral_type: "bytes".to_string(),
            sql_type: "bytea".to_string(),
            nullable,
            join_group: None,
            nullable_before_join: false,
        }
    }

    /// A binary column's runtime type is backend-specific. Hardcoding `Buffer`
    /// mis-validates on the backends whose driver yields `Uint8Array`, and is
    /// unresolvable in a browser where `Buffer` does not exist.
    #[test]
    fn test_zod_bytes_schema_follows_the_backend_runtime_type() {
        let buffer_schema =
            generate_zod_row_struct("GetBlobRow", "GetBlob", &[bytes_column("payload", "Buffer", false)]);
        assert!(
            buffer_schema.contains("z.instanceof(Buffer)"),
            "Buffer backends keep Buffer; got:\n{buffer_schema}"
        );

        let uint8_schema =
            generate_zod_row_struct("GetBlobRow", "GetBlob", &[bytes_column("payload", "Uint8Array", false)]);
        assert!(
            uint8_schema.contains("z.instanceof(Uint8Array)"),
            "Uint8Array backends must not emit Buffer; got:\n{uint8_schema}"
        );
        assert!(
            !uint8_schema.contains("Buffer"),
            "Uint8Array backends must not reference Buffer at all; got:\n{uint8_schema}"
        );
    }

    #[test]
    fn test_zod_bytes_schema_preserves_nullability() {
        let schema = generate_zod_row_struct("GetBlobRow", "GetBlob", &[bytes_column("payload", "Uint8Array", true)]);
        assert!(
            schema.contains("z.instanceof(Uint8Array).nullable()"),
            "nullable bytes must stay nullable; got:\n{schema}"
        );
    }

    /// The grouped Zod emitter used to call `neutral_to_zod` directly, which
    /// has no column context — so an enum column degraded to a bare
    /// `z.string()` and a bytes column always claimed `Buffer`.
    #[test]
    fn test_grouped_zod_structs_use_column_aware_schemas() {
        let mut enum_col = column("status", "UserStatus", false, None, false);
        enum_col.neutral_type = "enum::user_status".to_string();

        let grouped = generate_zod_grouped_structs(
            "GetUsersWithOrdersChildRow",
            "GetUsersWithOrdersRow",
            &[bytes_column("avatar", "Uint8Array", false)],
            &[enum_col],
        );

        assert!(
            grouped.contains("UserStatusSchema"),
            "grouped enum must use its enum schema, not z.string(); got:\n{grouped}"
        );
        assert!(
            grouped.contains("z.instanceof(Uint8Array)"),
            "grouped bytes must follow the backend type; got:\n{grouped}"
        );
    }

    #[test]
    fn test_ts_field_case_from_option_accepts_known_values() {
        assert_eq!(TsFieldCase::from_option("snake_case").unwrap(), TsFieldCase::Snake);
        assert_eq!(TsFieldCase::from_option("camelCase").unwrap(), TsFieldCase::Camel);
    }

    #[test]
    fn test_ts_field_case_from_option_rejects_unknown_values() {
        let err = TsFieldCase::from_option("PascalCase").expect_err("PascalCase is not a valid field_case");
        assert!(err.to_string().contains("field_case"), "{err}");
    }

    #[test]
    fn test_ts_field_case_default_is_snake() {
        assert_eq!(TsFieldCase::default(), TsFieldCase::Snake);
    }

    #[test]
    fn test_generate_ts_row_object_literal_matches_grouped_fold_field_lines() {
        let columns = vec![
            column("id", "number", false, None, false),
            column("name", "string", false, None, false),
        ];
        let out = generate_ts_row_object_literal(&columns, "\t\t\t\t", TsRowShape::Flat, |name, ty| {
            format!("row.{name} as {ty}")
        });
        assert_eq!(
            out,
            "\t\t\t\tid: row.id as number,\n\t\t\t\tname: row.name as string,\n"
        );
    }

    #[test]
    fn test_generate_ts_row_object_literal_empty_columns_is_empty() {
        let out = generate_ts_row_object_literal(&[], "\t", TsRowShape::Flat, |name, ty| format!("row.{name} as {ty}"));
        assert_eq!(out, "");
    }

    /// This must fail before the fix: the remap always cast through
    /// `full_type`, but `generate_ts_union_row_struct` declares a join
    /// discriminant as `lang_type` in the matched variant and as literal
    /// `null` in the unmatched one. `string | null` is assignable to neither
    /// `{ total: string }` nor `{ total: null }`, so
    /// `field_case = "camelCase"` combined with `outer_join_unions = true`
    /// emitted a row object that does not type-check (TS2322).
    #[test]
    fn test_generate_ts_row_object_literal_union_shape_casts_discriminant_to_matched_type() {
        let columns = user_orders_columns();
        let out = generate_ts_row_object_literal(&columns, "\t", TsRowShape::Union, |name, ty| {
            format!("row['{name}'] as {ty}")
        });
        assert_eq!(
            out,
            "\tid: row['id'] as number,\n\
             \tname: row['name'] as string,\n\
             \ttotal: row['total'] as string,\n\
             \tnotes: row['notes'] as string | null,\n"
        );
    }

    /// The union shape narrows the discriminant only; `Flat` must keep the
    /// nullable cast, since a plain interface declares it as `T | null`.
    #[test]
    fn test_generate_ts_row_object_literal_flat_shape_keeps_full_type() {
        let columns = user_orders_columns();
        let out = generate_ts_row_object_literal(&columns, "\t", TsRowShape::Flat, |name, ty| {
            format!("row['{name}'] as {ty}")
        });
        assert!(
            out.contains("total: row['total'] as string | null,"),
            "flat rows declare the discriminant nullable; got:\n{out}"
        );
    }

    #[test]
    fn test_ts_row_shape_from_outer_join_unions() {
        assert_eq!(TsRowShape::from_outer_join_unions(false), TsRowShape::Flat);
        assert_eq!(TsRowShape::from_outer_join_unions(true), TsRowShape::Union);
        assert_eq!(TsRowShape::default(), TsRowShape::Flat);
    }

    /// A union row type whose group has no discriminant collapses back to a
    /// plain interface (see `discriminated_join_groups`), and the cast has
    /// to collapse with it -- a column that was already nullable in the
    /// schema is declared `T | null` in the matched variant too.
    #[test]
    fn test_ts_row_shape_union_keeps_full_type_for_non_discriminants() {
        let columns = user_orders_columns();
        let notes = columns.iter().find(|c| c.name == "notes").unwrap();
        assert_eq!(TsRowShape::Union.cast_type(notes), "string | null");
        let name = columns.iter().find(|c| c.name == "name").unwrap();
        assert_eq!(TsRowShape::Union.cast_type(name), "string");
    }

    #[test]
    fn test_generate_ts_one_row_remap_opt_null_checks_then_builds_fields() {
        let columns = vec![
            column("id", "number", false, None, false),
            column("name", "string", false, None, false),
        ];
        let out = generate_ts_one_row_remap(&columns, TsRowShape::Flat, &QueryCommand::Opt, "GetUser", |name, ty| {
            format!("row['{name}'] as {ty}")
        });
        assert_eq!(
            out,
            "\tif (!row) {\n\
             \t\treturn null;\n\
             \t}\n\
             \treturn {\n\
             \t\tid: row['id'] as number,\n\
             \t\tname: row['name'] as string,\n\
             \t};\n"
        );
    }

    /// #192: `:one` must throw, not return `null`, when no row matched --
    /// silently returning `null` is the exact defect this test guards
    /// against regressing.
    #[test]
    fn test_generate_ts_one_row_remap_one_throws_instead_of_returning_null() {
        let columns = vec![column("id", "number", false, None, false)];
        let out = generate_ts_one_row_remap(&columns, TsRowShape::Flat, &QueryCommand::One, "GetUser", |name, ty| {
            format!("row['{name}'] as {ty}")
        });
        assert_eq!(
            out,
            "\tif (!row) {\n\
             \t\tthrow new Error(\"no row found for query: GetUser\");\n\
             \t}\n\
             \treturn {\n\
             \t\tid: row['id'] as number,\n\
             \t};\n"
        );
        assert!(!out.contains("return null"), "{out}");
    }

    #[test]
    fn test_ts_row_not_found_throw_escapes_the_query_name() {
        assert_eq!(
            ts_row_not_found_throw("weird\"name"),
            "throw new Error(\"no row found for query: weird\\\"name\");"
        );
    }

    #[test]
    fn test_generate_ts_many_row_remap_maps_each_row() {
        let columns = vec![column("id", "number", false, None, false)];
        let out = generate_ts_many_row_remap(&columns, TsRowShape::Flat, |name, ty| format!("row['{name}'] as {ty}"));
        assert_eq!(
            out,
            "\treturn rows.map((row) => ({\n\
             \t\tid: row['id'] as number,\n\
             \t}));\n"
        );
    }

    /// Structural guard for #81's critical correctness rule: a nullable
    /// column must be emitted as `{T | null}`, never as JSDoc's
    /// bracket-optional (`[name]`) or `?`-suffix property syntax (which mean
    /// the property may be *absent*, not that it may be `null`).
    ///
    /// This does not check the emitted *text* (that is
    /// [`test_js_property_line_never_emits_bracket_or_question_mark_syntax`]
    /// below) -- it greps [`js_property_line`]'s own *source*, between the
    /// `jsdoc-property-line-start`/`-end` markers, for the literal
    /// characters `[`, `]`, and `?`. Since none of those characters appear
    /// anywhere in that function's body, there is no `if col.nullable { ...
    /// } else { ... }` (or any other conditional) capable of selecting a
    /// bracket/question-mark form in the first place -- not just that the
    /// current logic happens not to produce one. A future edit that tried to
    /// reintroduce optional-property syntax would have to touch those
    /// characters and would fail this test before it could reach a `cargo
    /// test` run that exercises the output.
    #[test]
    fn test_js_property_line_source_cannot_emit_optional_syntax_into_the_name_position() {
        let source = include_str!("typescript_common.rs");
        let start = source
            .find("// jsdoc-property-line-start")
            .expect("marker comment must exist in this file");
        let end = source
            .find("// jsdoc-property-line-end")
            .expect("marker comment must exist in this file");
        let body = &source[start..end];

        assert!(
            !body.contains('['),
            "js_property_line's source must contain no '[' -- a bracket-optional code path \
             would need one: {body}"
        );
        assert!(
            !body.contains(']'),
            "js_property_line's source must contain no ']' -- a bracket-optional code path \
             would need one: {body}"
        );
        assert!(
            !body.contains('?'),
            "js_property_line's source must contain no '?' -- a question-mark-optional code \
             path would need one: {body}"
        );
    }

    /// Runtime companion to the source-level guard above: for both a
    /// nullable and a non-nullable column, the emitted `@property` line
    /// carries the type only -- never a bracket or `?` around the name.
    #[test]
    fn test_js_property_line_never_emits_bracket_or_question_mark_syntax() {
        let nullable = column("bio", "string", true, None, false);
        let non_nullable = column("id", "number", false, None, false);

        let nullable_line = js_property_line(&nullable);
        let non_nullable_line = js_property_line(&non_nullable);

        assert_eq!(nullable_line, " * @property {string | null} bio");
        assert_eq!(non_nullable_line, " * @property {number} id");
        assert!(!nullable_line.contains('['), "{nullable_line}");
        assert!(!nullable_line.contains(']'), "{nullable_line}");
        assert!(!nullable_line.contains('?'), "{nullable_line}");
    }

    #[test]
    fn test_generate_js_typedef_row_struct_matches_property_lines() {
        let columns = vec![
            column("id", "number", false, None, false),
            column("bio", "string", true, None, false),
        ];
        let out = generate_js_typedef_row_struct("GetUserRow", "GetUser", &columns);

        assert!(out.starts_with("/**\n"), "{out}");
        assert!(out.contains(" * Row type for GetUser queries.\n"), "{out}");
        assert!(out.contains(" * @typedef {object} GetUserRow\n"), "{out}");
        assert!(out.contains(" * @property {number} id\n"), "{out}");
        assert!(out.contains(" * @property {string | null} bio\n"), "{out}");
        assert!(out.ends_with(" */"), "{out}");
    }

    #[test]
    fn test_js_type_cast_wraps_expr_in_a_jsdoc_type_comment() {
        assert_eq!(
            js_type_cast("GetUserRow | undefined", "stmt.get()"),
            "/** @type {GetUserRow | undefined} */ (stmt.get())"
        );
    }

    #[test]
    fn test_generate_jsdoc_fn_header_renders_params_and_return() {
        let out = generate_jsdoc_fn_header(
            "Fetch a single row.",
            &[
                ("client".to_string(), "import(\"pg\").PoolClient".to_string()),
                ("id".to_string(), "number".to_string()),
            ],
            "Promise<Row | null>",
        );

        assert_eq!(
            out,
            "/**\n * Fetch a single row.\n * @param {import(\"pg\").PoolClient} client\n * @param {number} id\n \
             * @returns {Promise<Row | null>}\n */"
        );
    }

    #[test]
    fn test_js_fn_signature_line_has_no_type_annotations() {
        let sig_params = vec![
            ("client".to_string(), "import(\"pg\").PoolClient".to_string()),
            ("id".to_string(), "number".to_string()),
        ];
        assert_eq!(
            js_fn_signature_line(true, "getUserById", &sig_params),
            "export async function getUserById(client, id) {"
        );
        assert_eq!(
            js_fn_signature_line(false, "getUserById", &sig_params),
            "export function getUserById(client, id) {"
        );
    }

    /// The three option parsers reach the same user input by a different
    /// route, so they are pinned together rather than one standing in for all.
    #[test]
    fn should_classify_bad_option_values_as_invalid_config() {
        assert_eq!(
            TsRowType::from_option("zodd").expect_err("unknown row_type").code,
            ErrorCode::InvalidConfig
        );
        assert_eq!(
            TsFieldCase::from_option("CamelCase")
                .expect_err("unknown field_case")
                .code,
            ErrorCode::InvalidConfig
        );
        assert_eq!(
            parse_bool_option("structs_only", "maybe")
                .expect_err("non-boolean bool option")
                .code,
            ErrorCode::InvalidConfig
        );
    }

    #[test]
    fn wrap_final_return_in_parse_wraps_single_and_multi_line_returns() {
        let single = "\tconst row = rows[0];\n\treturn row;\n";
        assert_eq!(
            wrap_final_return_in_parse(single, "UserSchema").unwrap(),
            "\tconst row = rows[0];\n\treturn UserSchema.parse(row);\n"
        );

        let multi = "\tif (!row) {\n\t\treturn null;\n\t}\n\treturn {\n\t\tid: row.id as number,\n\t};\n";
        assert_eq!(
            wrap_final_return_in_parse(multi, "UserSchema").unwrap(),
            "\tif (!row) {\n\t\treturn null;\n\t}\n\treturn UserSchema.parse({\n\t\tid: row.id as number,\n\t});\n"
        );

        let many = "\tconst { rows } = await client.query();\n\treturn rows;\n";
        assert_eq!(
            wrap_final_return_in_parse(many, "z.array(UserSchema)").unwrap(),
            "\tconst { rows } = await client.query();\n\treturn z.array(UserSchema).parse(rows);\n"
        );
    }

    #[test]
    fn wrap_final_return_in_parse_rejects_a_body_without_a_final_return() {
        for body in ["\tawait client.query();\n", "\tif (x) {\n\t\treturn null;\n\t}\n"] {
            let err = wrap_final_return_in_parse(body, "S").expect_err("no final return to wrap");
            assert_eq!(err.code, ErrorCode::InternalError, "{body}");
        }
    }

    #[test]
    fn limit_offset_param_positions_finds_the_bound_placeholders() {
        let cases: [(&str, Vec<i64>); 36] = [
            ("SELECT id FROM users LIMIT $1", vec![1]),
            ("SELECT id FROM users ORDER BY id LIMIT $2 OFFSET $3", vec![2, 3]),
            ("select id from users limit  $10", vec![10]),
            ("SELECT id FROM users WHERE id = $1 LIMIT 10", vec![]),
            ("SELECT id FROM users WHERE id = $1", vec![]),
            ("SELECT limited FROM t WHERE offset_id = $1", vec![]),
            ("SELECT id FROM users LIMIT LEAST($1, 100)", vec![]),
            ("SELECT id FROM users LIMIT $1::bigint", vec![1]),
            ("SELECT id FROM users LIMIT ALL OFFSET $1", vec![1]),
            ("SELECT id FROM users LIMIT ALL", vec![]),
            ("SELECT id FROM users ORDER BY id FETCH FIRST $1 ROWS ONLY", vec![1]),
            (
                "SELECT id FROM users OFFSET $2 ROWS FETCH NEXT $3 ROWS ONLY",
                vec![2, 3],
            ),
            ("SELECT id FROM users FETCH FIRST 5 ROWS ONLY", vec![]),
            ("SELECT id FROM users -- LIMIT $9\nWHERE id = $1", vec![]),
            ("SELECT id /* OFFSET $9 */ FROM users WHERE id = $1", vec![]),
            ("SELECT 'LIMIT $9' AS note, \"limit\" FROM users WHERE id = $1", vec![]),
            ("SELECT $tag$ LIMIT $9 $tag$ FROM users WHERE id = $1 LIMIT $2", vec![2]),
            ("SELECT id FROM users WHERE note = E'it\\'s' LIMIT $1", vec![1]),
            ("SELECT id FROM users WHERE note = e'a\\\\' LIMIT $1", vec![1]),
            ("SELECT id FROM users WHERE note = E'it''s LIMIT $9' LIMIT $1", vec![1]),
            ("SELECT id FROM users WHERE note = 'it\\' LIMIT $1", vec![1]),
            ("SELECT id FROM users WHERE id >= $1 LIMIT $1", vec![]),
            ("SELECT id FROM users WHERE id >= $1 LIMIT $2", vec![2]),
            ("SELECT id FROM users LIMIT $1 OFFSET $1", vec![1]),
            ("SELECT id FROM users WHERE id < $2 LIMIT $1 OFFSET $2", vec![1]),
            ("SELECT id FROM users LIMIT CAST($1 AS bigint)", vec![1]),
            (
                "SELECT id FROM users LIMIT cast($1 as INT8) OFFSET CAST($2 AS integer)",
                vec![1, 2],
            ),
            ("SELECT id FROM users FETCH FIRST CAST($1 AS bigint) ROWS ONLY", vec![1]),
            ("SELECT id FROM users WHERE id >= $1 LIMIT CAST($1 AS bigint)", vec![]),
            ("SELECT id FROM users LIMIT CAST($1 AS text)", vec![]),
            ("SELECT price$1 FROM products LIMIT $1", vec![1]),
            ("SELECT é$1 FROM products LIMIT $1", vec![1]),
            ("SELECT price$tag$ FROM products LIMIT $1", vec![1]),
            ("SELECT é$tag$ FROM products LIMIT $1", vec![1]),
            ("SELECT id FROM products WHERE id >= $1 LIMIT $1 -- é$1", vec![]),
            ("SELECT id FROM t WHERE note = E'\\' $1' LIMIT $2", vec![2]),
        ];
        for (sql, expected) in cases {
            let mut positions = limit_offset_param_positions(sql);
            positions.sort_unstable();
            assert_eq!(positions, expected, "{sql}");
        }
    }

    fn variant_query() -> AnalyzedQuery {
        AnalyzedQuery::build(|query| {
            query.name = "ListUsers".to_string();
            query.sql = "SELECT id FROM users ORDER BY {{order}} {{dir}} LIMIT $1".to_string();
            query.variants = vec![
                scythe_core::variants::VariantSpec {
                    name: "order".to_string(),
                    options: vec!["created_at".to_string(), "FOR UPDATE".to_string()],
                },
                scythe_core::variants::VariantSpec {
                    name: "dir".to_string(),
                    options: vec!["asc".to_string(), "desc".to_string()],
                },
            ];
        })
    }

    const LEAD: (&str, &str) = ("client", "Queryable");

    fn render(analyzed: &AnalyzedQuery, sql: &str, typed: bool) -> TsVariantQuery {
        ts_variant_query(
            analyzed,
            sql,
            SqlDialect::PostgreSQL,
            typed,
            LEAD,
            &postgres_manifest().naming,
        )
        .unwrap()
    }

    #[test]
    fn typescript_selectors_switch_over_the_keys_and_throw_on_anything_else() {
        assert_eq!(
            render(&variant_query(), "SELECT 1", true).selectors,
            "function LIST_USERS_ORDER(key: \"created_at\" | \"FOR UPDATE\"): string {\n\
             \tswitch (key) {\n\
             \t\tcase \"created_at\":\n\
             \t\t\treturn \"created_at\";\n\
             \t\tcase \"FOR UPDATE\":\n\
             \t\t\treturn \"FOR UPDATE\";\n\
             \t\tdefault:\n\
             \t\t\tthrow new Error(\"scythe: invalid order value\");\n\
             \t}\n\
             }\n\n\
             function LIST_USERS_DIR(key: \"asc\" | \"desc\"): string {\n\
             \tswitch (key) {\n\
             \t\tcase \"asc\":\n\
             \t\t\treturn \"asc\";\n\
             \t\tcase \"desc\":\n\
             \t\t\treturn \"desc\";\n\
             \t\tdefault:\n\
             \t\t\tthrow new Error(\"scythe: invalid dir value\");\n\
             \t}\n\
             }\n\n"
        );
    }

    #[test]
    fn javascript_selectors_carry_no_types() {
        assert_eq!(
            render(&variant_query(), "SELECT 1", false).selectors,
            "function LIST_USERS_ORDER(key) {\n\
             \tswitch (key) {\n\
             \t\tcase \"created_at\":\n\
             \t\t\treturn \"created_at\";\n\
             \t\tcase \"FOR UPDATE\":\n\
             \t\t\treturn \"FOR UPDATE\";\n\
             \t\tdefault:\n\
             \t\t\tthrow new Error(\"scythe: invalid order value\");\n\
             \t}\n\
             }\n\n\
             function LIST_USERS_DIR(key) {\n\
             \tswitch (key) {\n\
             \t\tcase \"asc\":\n\
             \t\t\treturn \"asc\";\n\
             \t\tcase \"desc\":\n\
             \t\t\treturn \"desc\";\n\
             \t\tdefault:\n\
             \t\t\tthrow new Error(\"scythe: invalid dir value\");\n\
             \t}\n\
             }\n\n"
        );
    }

    #[test]
    fn an_ordinary_query_renders_only_its_escaped_sql_and_connection() {
        let query = AnalyzedQuery::build(|query| query.name = "GetUser".to_string());
        let rendered = render(&query, "SELECT `id` FROM users WHERE id = $1", true);
        assert_eq!(rendered.selectors, "");
        assert_eq!(rendered.sql, "SELECT \\`id\\` FROM users WHERE id = $1");
        assert_eq!(
            rendered.leading_params,
            vec![("client".to_string(), "Queryable".to_string())]
        );
    }

    #[test]
    fn variant_arguments_follow_the_connection_as_unions_of_their_keys() {
        assert_eq!(
            render(&variant_query(), "SELECT 1", true).leading_params,
            vec![
                ("client".to_string(), "Queryable".to_string()),
                ("order".to_string(), "\"created_at\" | \"FOR UPDATE\"".to_string()),
                ("dir".to_string(), "\"asc\" | \"desc\"".to_string()),
            ]
        );
    }

    #[test]
    fn live_markers_become_selector_calls_and_the_rest_is_escaped_as_one_piece() {
        let rendered = render(
            &variant_query(),
            "SELECT `id` FROM users ORDER BY {{order}} {{dir}} LIMIT $1",
            true,
        );
        assert_eq!(
            rendered.sql,
            "SELECT \\`id\\` FROM users ORDER BY ${LIST_USERS_ORDER(order)} ${LIST_USERS_DIR(dir)} LIMIT $1"
        );
    }

    #[test]
    fn markers_in_string_literals_and_quoted_identifiers_stay_text() {
        let rendered = render(
            &variant_query(),
            "SELECT '{{order}}' AS \"{{dir}}\" FROM users ORDER BY {{order}}",
            false,
        );
        assert_eq!(
            rendered.sql,
            "SELECT '{{order}}' AS \"{{dir}}\" FROM users ORDER BY ${LIST_USERS_ORDER(order)}"
        );
    }

    #[test]
    fn a_variant_cannot_shadow_the_connection_argument() {
        let query = AnalyzedQuery::build(|query| {
            query.name = "ListUsers".to_string();
            query.variants = vec![VariantSpec {
                name: "client".to_string(),
                options: vec!["a".to_string(), "b".to_string()],
            }];
        });
        let error = ts_variant_query(
            &query,
            "SELECT {{client}}",
            SqlDialect::PostgreSQL,
            true,
            LEAD,
            &postgres_manifest().naming,
        )
        .unwrap_err();
        assert_eq!(error.code, ErrorCode::InvalidAnnotation);
        assert_eq!(
            error.message,
            "query \"ListUsers\": @variants client becomes the argument `client`, which the generated function \
             already uses for the database connection; rename the variant"
        );
    }

    #[test]
    fn selector_names_join_the_query_and_the_variant() {
        assert_eq!(ts_variant_selector_name("ListUsers", "order_by"), "LIST_USERS_ORDER_BY");
    }
}
