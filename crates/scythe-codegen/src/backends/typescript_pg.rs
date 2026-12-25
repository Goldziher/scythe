use scythe_backend::manifest::BackendManifest;
use scythe_backend::naming::{composite_type_name, enum_type_name, enum_variant_name, fn_name, to_camel_case};
use scythe_backend::types::resolve_type;
use std::fmt::Write;

use scythe_core::analyzer::{AnalyzedQuery, CompositeInfo, EnumInfo};
use scythe_core::errors::{ErrorCode, ScytheError};
use scythe_core::parser::{JSON_TYPED_PREFIX, QueryCommand};

use crate::NestedStructDef;
use crate::backend_options::reject_unknown_options;
use crate::backend_trait::GroupedQueryFn;
use crate::backend_trait::{CodegenBackend, ResolvedColumn, ResolvedParam};
use crate::backends::list_params;
use crate::backends::typescript_common::{
    TsFieldCase, TsRowShape, TsRowType, escape_ts_template_literal, generate_grouped_interface_structs,
    generate_js_grouped_typedef_structs, generate_js_typedef, generate_js_typedef_row_struct, generate_jsdoc_fn_header,
    generate_ts_grouped_fold_body, generate_ts_interface_row_struct, generate_ts_json_composite_interface,
    generate_ts_many_row_remap, generate_ts_nested_interface, generate_ts_one_row_remap, generate_ts_union_row_struct,
    generate_zod_enum, generate_zod_grouped_structs, generate_zod_row_struct, generate_zod_union_row_struct,
    js_fn_signature_line, limit_offset_param_positions, parse_bool_option, ts_member_access, ts_property_key,
    ts_row_not_found_throw, ts_variant_query, wrap_final_return_in_parse,
};

const DEFAULT_MANIFEST_TOML: &str = include_str!("../../manifests/typescript-pg.toml");
const DEFAULT_MANIFEST_REDSHIFT: &str = include_str!("../../manifests/typescript-pg.redshift.toml");

/// The handle type generated query functions accept.
///
/// `PoolClient` alone rejected a `Pool`, forcing callers to write
/// `pool.connect()` / `release()` boilerplate for one-off queries. Every
/// generated function only calls `.query`, so the structural subset accepts
/// `Pool`, `Client`, `PoolClient` and any compatible wrapper (#303).
const TS_CLIENT_TYPE: &str = "Pick<PoolClient, \"query\">";
/// The JSDoc spelling of [`TS_CLIENT_TYPE`], self-contained (no import).
const JS_CLIENT_TYPE: &str = "Pick<import(\"pg\").PoolClient, \"query\">";

/// Board #204: node-postgres (`pg`) registers no parser for a user-defined composite type, so
/// a composite column arrives as PostgreSQL's raw composite *text form* (`"(a,b,c)"`), a plain
/// `string` -- not the generated `interface`. Casting it (`row.field as WidgetAddress`, what
/// every read path here did before this fix) is a compile-time-only assertion; at runtime the
/// value is still a string, so `row.field.street` reads `undefined`, silently, because
/// TypeScript's structural typing gives no runtime check the way Python's attribute access
/// does. The fix parses the text form by hand through a generated `parse{Name}` function,
/// mirroring `java_jdbc.rs`'s `fromText`/`parseCompositeFields` (see that file's doc comment
/// for the escaping rules). Unlike Java, the field-splitting helper is named
/// `parse{Name}Fields` rather than a shared private method: TypeScript backends emit composite
/// definitions as free functions at module scope, not nested inside a class, so two composites
/// declared in the same generated file would collide on a single shared helper name.
///
/// Unlike composites, a generated TypeScript `enum::` type is a string-literal union
/// (`export type Status = "active" | "inactive"`, see `generate_enum_def`) with no runtime
/// representation distinct from the driver's raw string -- a bare `as Status` cast is already
/// correct at runtime, so enum columns need no equivalent fix here.
fn ts_parse_composite_fields_helper(name: &str) -> String {
    format!(
        "function parse{name}Fields(text: string): (string | null)[] {{\n\
\t// ~keep Splits a PostgreSQL composite's text form (\"(a,b,c)\") into its raw field\n\
\t// tokens, honoring its escaping rules: an empty unquoted field is SQL NULL (returned as\n\
\t// null); a field needing quoting (comma, paren, quote, backslash, leading/trailing\n\
\t// space, or the empty string) is wrapped in double quotes; every other field is\n\
\t// unquoted and taken literally. Inside a quoted field `record_out` writes a literal\n\
\t// '\"' as '\"\"' and a literal '\\\\' as '\\\\\\\\' -- reading '\"\"' as a closing quote both\n\
\t// truncates the value and desynchronizes every field after it. Verified against\n\
\t// PostgreSQL 16.\n\
\tconst fields: (string | null)[] = [];\n\
\tconst inner = text.slice(1, -1);\n\
\tlet i = 0;\n\
\tconst n = inner.length;\n\
\tfor (;;) {{\n\
\t\tlet chars = \"\";\n\
\t\tlet isNull = false;\n\
\t\tif (i < n && inner[i] === '\"') {{\n\
\t\t\ti++;\n\
\t\t\twhile (i < n) {{\n\
\t\t\t\tconst c = inner[i];\n\
\t\t\t\tif (c === \"\\\\\" && i + 1 < n) {{\n\
\t\t\t\t\tchars += inner[i + 1];\n\
\t\t\t\t\ti += 2;\n\
\t\t\t\t}} else if (c === '\"' && i + 1 < n && inner[i + 1] === '\"') {{\n\
\t\t\t\t\tchars += '\"';\n\
\t\t\t\t\ti += 2;\n\
\t\t\t\t}} else if (c === '\"') {{\n\
\t\t\t\t\ti++;\n\
\t\t\t\t\tbreak;\n\
\t\t\t\t}} else {{\n\
\t\t\t\t\tchars += c;\n\
\t\t\t\t\ti++;\n\
\t\t\t\t}}\n\
\t\t\t}}\n\
\t\t}} else {{\n\
\t\t\tconst start = i;\n\
\t\t\twhile (i < n && inner[i] !== \",\") {{\n\
\t\t\t\ti++;\n\
\t\t\t}}\n\
\t\t\tchars = inner.slice(start, i);\n\
\t\t\tisNull = chars.length === 0;\n\
\t\t}}\n\
\t\tfields.push(isNull ? null : chars);\n\
\t\tif (i < n && inner[i] === \",\") {{\n\
\t\t\ti++;\n\
\t\t\tcontinue;\n\
\t\t}}\n\
\t\tbreak;\n\
\t}}\n\
\treturn fields;\n\
}}"
    )
}

/// The exported `encode{Name}` function that renders a composite as PostgreSQL's record text, in
/// TypeScript or, under `js_mode`, in JSDoc-typed JavaScript. A nested composite goes through its
/// own encoder, so every composite a field names needs one too.
pub(super) fn ts_encode_composite_helper(
    composite: &CompositeInfo,
    naming: &scythe_backend::naming::NamingConfig,
    js_mode: bool,
) -> String {
    let fields = composite
        .fields
        .iter()
        .map(|field| {
            let value = ts_member_access("value", &to_camel_case(&field.name));
            let neutral = field.neutral_type.as_str();
            if let Some(element) = list_element(neutral) {
                format!("${{encode({})}}", ts_composite_list_text(&value, element, naming, 0))
            } else if neutral == "datetime" {
                format!("${{encode({value}, {TIMESTAMP_TEXT_LENGTH})}}")
            } else if neutral == "date" {
                format!("${{encode({value}, {DATE_TEXT_LENGTH})}}")
            } else {
                let text = match neutral.strip_prefix("composite::") {
                    Some(nested) => format!("encode{}({value})", composite_type_name(nested, naming)),
                    None if neutral == "json" => format!("{value} === null ? null : JSON.stringify({value})"),
                    None if neutral == "bytes" => {
                        format!("{value} === null ? null : \"\\\\x\" + {value}.toString(\"hex\")")
                    }
                    None => value,
                };
                format!("${{encode({text})}}")
            }
        })
        .collect::<Vec<_>>()
        .join(",");
    let has_list = composite
        .fields
        .iter()
        .any(|field| list_element(&field.neutral_type).is_some());
    let name = composite_type_name(&composite.sql_name, naming);
    let (signature, field_parameters) = if js_mode {
        (
            format!(
                "/**\n * @param {{{name} | null}} value\n * @returns {{string | null}}\n */\n\
export function encode{name}(value) {{"
            ),
            "/** @type {unknown} */ field, /** @type {number | undefined} */ length = undefined",
        )
    } else {
        (
            format!("export function encode{name}(value: {name} | null): string | null {{"),
            "field: unknown, length?: number",
        )
    };
    let return_type = if js_mode { "" } else { ": string" };
    let list_helpers = match (has_list, js_mode) {
        (false, _) => "",
        (true, false) => TS_LIST_HELPERS,
        (true, true) => JS_LIST_HELPERS,
    };
    format!(
        "{signature}\n\
\tif (value === null) return null;\n\
\tconst text = ({field_parameters}){return_type} => {{\n\
\t\tif (!(field instanceof Date)) return String(field);\n\
\t\tif (length === undefined) return field.toISOString();\n\
\t\t// `timestamp` and `date` hold the local wall clock, as the driver reads and binds them.\n\
\t\treturn new Date(field.getTime() - field.getTimezoneOffset() * 60000).toISOString().slice(0, length);\n\
\t}};\n\
\tconst encode = ({field_parameters}){return_type} => {{\n\
\t\tif (field === null || field === undefined) return \"\";\n\
\t\tconst raw = text(field, length);\n\
\t\tif (raw === \"\" || /[(),\\\"\\\\\\s]/.test(raw)) {{\n\
\t\t\treturn `\"${{raw.replaceAll(\"\\\\\", \"\\\\\\\\\").replaceAll('\\\"', '\\\"\\\"')}}\"`;\n\
\t\t}}\n\
\t\treturn raw;\n\
\t}};\n\
{list_helpers}\
\treturn `({fields})`;\n\
}}"
    )
}

/// `YYYY-MM-DDTHH:MM:SS.sss`, what `toISOString` writes before the zone.
const TIMESTAMP_TEXT_LENGTH: usize = 23;
/// `YYYY-MM-DD`.
const DATE_TEXT_LENGTH: usize = 10;

/// The array literal writer of a composite's list fields. Elements are quoted with backslash
/// escapes, and only an absent one is written as `NULL`.
const TS_LIST_HELPERS: &str = r#"	const quote = (raw: string): string => `"${raw.replaceAll("\\", "\\\\").replaceAll('"', '\\"')}"`;
	const list = <T>(items: ReadonlyArray<T | null> | null, item: (element: T) => string): string | null =>
		items === null ? null : `{${items.map((element) => (element === null ? "NULL" : item(element))).join(",")}}`;
"#;

const JS_LIST_HELPERS: &str = r#"	const quote = (/** @type {string} */ raw) => `"${raw.replaceAll("\\", "\\\\").replaceAll('"', '\\"')}"`;
	/**
	 * @template T
	 * @param {ReadonlyArray<T | null> | null} items
	 * @param {(element: T) => string} item
	 * @returns {string | null}
	 */
	const list = (items, item) =>
		items === null ? null : `{${items.map((element) => (element === null ? "NULL" : item(element))).join(",")}}`;
"#;

/// The neutral type of the elements of an array field, without nullability.
fn list_element(neutral_type: &str) -> Option<&str> {
    let element = neutral_type.strip_prefix("array<")?.strip_suffix('>')?;
    Some(scythe_core::analyzer::strip_nullable(element).unwrap_or(element))
}

/// The expression writing `access`, a list of `element`, as an array literal. The inner lists of a
/// multidimensional array are not quoted.
fn ts_composite_list_text(
    access: &str,
    element: &str,
    naming: &scythe_backend::naming::NamingConfig,
    depth: usize,
) -> String {
    let item = format!("e{depth}");
    let text = if let Some(inner) = list_element(element) {
        format!("String({})", ts_composite_list_text(&item, inner, naming, depth + 1))
    } else {
        let value = match element.strip_prefix("composite::") {
            Some(nested) => format!("String(encode{}({item}))", composite_type_name(nested, naming)),
            None if element == "json" => format!("JSON.stringify({item})"),
            None if element == "bytes" => format!("\"\\\\x\" + {item}.toString(\"hex\")"),
            None if element == "datetime" => format!("text({item}, {TIMESTAMP_TEXT_LENGTH})"),
            None if element == "date" => format!("text({item}, {DATE_TEXT_LENGTH})"),
            None => format!("text({item})"),
        };
        format!("quote({value})")
    };
    format!("list({access}, ({item}) => {text})")
}

/// PostgreSQL's default `bytea` text output is hex (`"\x48656c6c6f"`); decode the digits after
/// the `\x` prefix back into a `Buffer`. Emitted only when a composite has a `bytes` field.
fn ts_parse_composite_bytes_helper(name: &str) -> String {
    format!(
        "function parse{name}Bytes(hex: string): Buffer {{\n\
\t// ~keep PostgreSQL's default bytea text output is hex: \"\\x48656c6c6f\". Decode the hex\n\
\t// digits after the \"\\x\" prefix back into a Buffer.\n\
\treturn Buffer.from(hex.slice(2), \"hex\");\n\
}}"
    )
}

/// PostgreSQL's default `timestamptz` text output uses a space instead of `T` and omits the
/// offset's minutes when they are zero; normalize both before handing the text to the `Date`
/// constructor. Emitted only when a composite has a `datetime_tz` field.
fn ts_parse_composite_offset_datetime_helper(name: &str) -> String {
    format!(
        "function parse{name}OffsetDateTime(raw: string): Date {{\n\
\t// ~keep PostgreSQL's default timestamptz text output uses a space instead of \"T\"\n\
\t// (\"2024-01-15 10:30:00+00\") and omits the offset's minutes when they are zero (\"+00\"\n\
\t// rather than \"+00:00\"); normalize both before parsing.\n\
\tlet s = raw.replace(\" \", \"T\");\n\
\tconst sign = s[s.length - 3];\n\
\tif (sign === \"+\" || sign === \"-\") {{\n\
\t\ts = s + \":00\";\n\
\t}}\n\
\treturn new Date(s);\n\
}}"
    )
}

fn ts_composite_needs_bytes_helper(composite: &CompositeInfo) -> bool {
    composite.fields.iter().any(|f| f.neutral_type == "bytes")
}

fn ts_composite_needs_offset_datetime_helper(composite: &CompositeInfo) -> bool {
    composite.fields.iter().any(|f| f.neutral_type == "datetime_tz")
}

/// The TypeScript expression converting one composite field's raw text token into its declared
/// type. Nullable fields return `null` before conversion, and `field_type` is always the
/// non-null manifest spelling used by static calls and type assertions.
fn ts_composite_field_from_text(
    neutral_type: &str,
    field_type: &str,
    raw: &str,
    nullable: bool,
    composite_name: &str,
) -> String {
    let converted = if neutral_type.strip_prefix("composite::").is_some() {
        format!("parse{field_type}({raw}) as {field_type}")
    } else if neutral_type.starts_with("enum::") {
        format!("{raw} as {field_type}")
    } else {
        match neutral_type {
            "bool" => format!("{raw} === \"t\""),
            "int16" | "int32" | "int64" | "float32" | "float64" => format!("Number({raw})"),
            "bytes" => format!("parse{composite_name}Bytes({raw} as string)"),
            "datetime" => format!("new Date(({raw} as string).replace(\" \", \"T\"))"),
            "datetime_tz" => format!("parse{composite_name}OffsetDateTime({raw} as string)"),
            // "string"/"uuid"/"decimal"/"date"/"time"/"time_tz"/"interval" all resolve to a plain
            // TS `string` already, so the already-parsed text needs only a type assertion, not
            // further conversion. Any neutral type not named above (e.g. `json`, or an array-typed
            // composite field) falls through here too; the assertion is the least-wrong fallback
            // available at generate time rather than a hard error.
            _ => format!("{raw} as {field_type}"),
        }
    };
    if nullable {
        format!("{raw} === null ? null : {converted}")
    } else {
        converted
    }
}

/// The `field: value` overrides a composite-column read path must splice into an otherwise
/// spread-through row object (`{ ...row, field: parseWidgetAddress(row.field) as WidgetAddress
/// | null }`), for every `composite::` column in `columns`. Empty when the query selects no
/// composite column, so a caller can skip the spread rewrite entirely in the common case.
fn ts_composite_field_overrides(columns: &[ResolvedColumn], var: &str) -> Vec<(String, String)> {
    columns
        .iter()
        .filter(|c| c.neutral_type.starts_with("composite::"))
        .map(|c| {
            let key = ts_property_key(&c.field_name);
            let member = ts_member_access(var, &c.name);
            (key, format!("parse{}({member}) as {}", c.lang_type, c.full_type))
        })
        .collect()
}

/// Build a `row_access` closure for [`generate_ts_one_row_remap`]/[`generate_ts_many_row_remap`]/
/// [`generate_ts_grouped_fold_body`] that routes a `composite::` column through its generated
/// `parse{Name}` function instead of a bare (compile-time-only) cast -- see
/// [`ts_parse_composite_fields_helper`]'s doc comment for why the cast alone is wrong. Every
/// other column keeps the plain `row.field as T` cast these three callers already emitted.
fn ts_composite_aware_row_access(columns: &[ResolvedColumn]) -> impl Fn(&str, &str) -> String + '_ {
    move |name: &str, ty: &str| {
        let member = ts_member_access("row", name);
        if let Some(col) = columns.iter().find(|c| c.name == name)
            && col.neutral_type.starts_with("composite::")
        {
            return format!("parse{}({member}) as {ty}", col.lang_type);
        }
        format!("{member} as {ty}")
    }
}

/// How a PostgreSQL `bigint` (`int64`) is represented in TypeScript.
///
/// node-postgres returns OID 20 as a **string** by default (it does not fit
/// a JS `number` safely), so `String` is the only mapping that matches the
/// driver out of the box. `Number` and `Bigint` change only the declared type;
/// the value arrives converted only once the caller registers the parsers
/// through the generated `registerScytheTypeParsers` helper (#293, #326), which
/// is why both emit it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum TsBigint {
    #[default]
    String,
    Number,
    Bigint,
}

impl TsBigint {
    fn from_option(value: &str) -> Result<Self, ScytheError> {
        match value {
            "string" => Ok(Self::String),
            "number" => Ok(Self::Number),
            "bigint" => Ok(Self::Bigint),
            other => Err(ScytheError::new(
                ErrorCode::InvalidConfig,
                format!("bigint must be \"string\", \"number\" or \"bigint\", got '{other}'"),
            )),
        }
    }

    fn manifest_type(self) -> &'static str {
        match self {
            Self::String => "string",
            Self::Number => "number",
            Self::Bigint => "bigint",
        }
    }

    // The JS function that turns the driver's int8 text into this type, or `None` when the
    // driver's own string is already the declared type.
    fn converter(self) -> Option<&'static str> {
        match self {
            Self::String => None,
            Self::Number => Some("Number"),
            Self::Bigint => Some("BigInt"),
        }
    }
}

// Name `generate_support_defs` deduplicates the int8 parser helper under.
const TYPE_PARSER_HELPER: &str = "registerScytheTypeParsers";

// `int8` and `int8[]` OIDs `registerScytheTypeParsers` installs a parser for.
const INT8_OID: u32 = 20;
const INT8_ARRAY_OID: u32 = 1016;

// How the `registerScytheTypeParsers` helper annotates its types: TypeScript syntax in a `.ts`
// module, JSDoc in a plain `.js` one. Everything else about the helper is shared.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HelperSyntax {
    Ts,
    Js,
}

impl HelperSyntax {
    // A parameter declaration: `name: type`, or just `name` where JSDoc carries the type.
    fn param(self, name: &str, ty: &str) -> String {
        match self {
            Self::Ts => format!("{name}: {ty}"),
            Self::Js => name.to_string(),
        }
    }

    // A function-body `const`/`let` declaration with its type, at `indent` tabs.
    fn local(self, keyword: &str, name: &str, ty: &str, init: &str, indent: usize) -> Vec<String> {
        let pad = "\t".repeat(indent);
        match self {
            Self::Ts => vec![format!("{pad}{keyword} {name}: {ty} = {init};")],
            Self::Js => vec![
                format!("{pad}/** @type {{{ty}}} */"),
                format!("{pad}{keyword} {name} = {init};"),
            ],
        }
    }

    // The declaration of the `ScytheTypeParsers` registry type.
    fn registry_type(self) -> Vec<String> {
        const SUMMARY: &str =
            "The subset of `pg`'s `types` registry that `registerScytheTypeParsers` installs parsers on.";
        const SIGNATURE: &str = "setTypeParser(oid: number, parseFn: (value: string) => unknown): void";
        match self {
            Self::Ts => vec![
                format!("/** {SUMMARY} */"),
                "export interface ScytheTypeParsers {".to_string(),
                format!("\t{SIGNATURE};"),
                "}".to_string(),
            ],
            Self::Js => vec![
                "/**".to_string(),
                format!(" * {SUMMARY}"),
                format!(" * @typedef {{{{ {SIGNATURE} }}}} ScytheTypeParsers"),
                " */".to_string(),
            ],
        }
    }

    // The JSDoc tags of the exported function; TypeScript carries these in its signature.
    fn doc_tags(self) -> &'static [&'static str] {
        match self {
            Self::Ts => &[],
            Self::Js => &[
                "@param {ScytheTypeParsers} parsers The registry to install the parsers on.",
                "@returns {void}",
            ],
        }
    }

    fn signature(self) -> String {
        let parsers = self.param("parsers", "ScytheTypeParsers");
        let returns = match self {
            Self::Ts => ": void",
            Self::Js => "",
        };
        format!("export function {TYPE_PARSER_HELPER}({parsers}){returns} {{")
    }
}

// Matches one `{`, one `}` or one element of a PostgreSQL array literal. int8 elements are
// never quoted, so an element is whatever lies between braces and commas.
const ARRAY_TOKEN_PATTERN: &str = "/[{}]|[^{},]+/g";

// The body of the `int8[]` parser: a stack walk over the tokens of `{1,NULL,{3}}`-style text,
// so arrays of any dimension, negative numbers and `NULL` elements come back as nested arrays.
fn array_parser_lines(syntax: HelperSyntax, converter: &str) -> Vec<String> {
    let mut lines = syntax.local("const", "stack", "unknown[][]", "[]", 2);
    lines.extend(syntax.local("let", "result", "unknown[]", "[]", 2));
    lines.push(format!(
        "\t\tfor (const token of value.match({ARRAY_TOKEN_PATTERN}) ?? []) {{"
    ));
    lines.push("\t\t\tif (token === \"{\") {".to_string());
    lines.extend(syntax.local("const", "list", "unknown[]", "[]", 4));
    lines.extend([
        "\t\t\t\tstack[stack.length - 1]?.push(list);".to_string(),
        "\t\t\t\tstack.push(list);".to_string(),
        "\t\t\t} else if (token === \"}\") {".to_string(),
        "\t\t\t\tresult = stack.pop() ?? result;".to_string(),
        "\t\t\t} else {".to_string(),
        format!("\t\t\t\tstack[stack.length - 1]?.push(token === \"NULL\" ? null : {converter}(token));"),
        "\t\t\t}".to_string(),
        "\t\t}".to_string(),
        "\t\treturn result;".to_string(),
    ]);
    lines
}

// The `registerScytheTypeParsers` helper in `syntax`.
//
// `ScytheTypeParsers` names the one method used instead of importing `pg`'s `types`: the
// `setTypeParser` overloads in `@types/pg` take a closed `TypeId` union that does not contain
// the `int8[]` OID, so `types.setTypeParser(1016, ...)` fails `tsc`. A method signature in a
// structural interface compares its parameters bivariantly, which accepts `pg`'s own `types`
// without a cast.
//
// Nothing runs on import (#311): the parsers are installed only when the caller invokes the
// helper, on whichever registry it passes in.
fn type_parser_helper(syntax: HelperSyntax, type_name: &str, converter: &str) -> String {
    let value = syntax.param("value", "string");
    let mut lines = syntax.registry_type();
    lines.push(String::new());
    lines.push(type_parser_helper_doc(type_name, syntax.doc_tags()));
    lines.push(syntax.signature());
    lines.push(format!(
        "\tparsers.setTypeParser({INT8_OID}, ({value}) => {converter}(value));"
    ));
    lines.push(format!("\tparsers.setTypeParser({INT8_ARRAY_OID}, ({value}) => {{"));
    lines.extend(array_parser_lines(syntax, converter));
    lines.push("\t});".to_string());
    lines.push("}".to_string());
    lines.join("\n")
}

// The doc comment of `registerScytheTypeParsers`, shared by both emit modes.
//
// `type_name` is the JS type int8 values become (`bigint` or `number`); `tags` are extra
// JSDoc tag lines (`@param`, `@returns`) appended after the description.
fn type_parser_helper_doc(type_name: &str, tags: &[&str]) -> String {
    let mut lines = vec![
        format!("Install the parsers that turn PostgreSQL `int8` and `int8[]` values into `{type_name}`."),
        "node-postgres returns both as strings by default, so the `bigint` setting this module".to_string(),
        "was generated with only holds once these parsers are registered.".to_string(),
        String::new(),
        "Call it once at startup, before the first query, with the registry to change:".to_string(),
        "`import { types } from \"pg\"; registerScytheTypeParsers(types);`. `pg`'s own `types` is".to_string(),
        "process-global, so that changes how every consumer of `pg` parses int8. Importing this".to_string(),
        "module never registers anything.".to_string(),
    ];
    lines.extend(tags.iter().map(|tag| (*tag).to_string()));
    let body = lines
        .iter()
        .map(|line| format!(" * {line}").trim_end().to_string())
        .collect::<Vec<_>>()
        .join("\n");
    format!("/**\n{body}\n */")
}

/// Transaction control a `:batch` helper applies to the client it is given.
///
/// `Savepoint` is the default: it is safe inside a caller's transaction (the
/// reported bug: `BEGIN`/`COMMIT` committed the caller's open transaction) and
/// fails loudly outside one instead of silently committing. `Begin` preserves
/// the old standalone behaviour, and `None` leaves transaction control
/// entirely to the caller (#297).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum TsBatchTransaction {
    #[default]
    Savepoint,
    Begin,
    None,
}

impl TsBatchTransaction {
    fn from_option(value: &str) -> Result<Self, ScytheError> {
        match value {
            "savepoint" => Ok(Self::Savepoint),
            "begin" => Ok(Self::Begin),
            "none" => Ok(Self::None),
            other => Err(ScytheError::new(
                ErrorCode::InvalidConfig,
                format!("batch_transaction must be \"savepoint\", \"begin\" or \"none\", got '{other}'"),
            )),
        }
    }

    fn doc_phrase(self) -> &'static str {
        match self {
            Self::Savepoint => "within the caller's transaction using a savepoint",
            Self::Begin => "within its own transaction",
            Self::None => "without managing a transaction (the caller owns it)",
        }
    }
}

pub struct TypescriptPgBackend {
    manifest: BackendManifest,
    row_type: TsRowType,
    /// Emit outer-join nullability as a discriminated union instead of
    /// independent per-column optionals. Opt-in: the flat shape stays the
    /// default and the cross-target shape.
    outer_join_unions: bool,
    /// When true, only emit type definitions (interfaces/Zod schemas, enums,
    /// composites) — no query functions, and no `pg` driver import (which
    /// would otherwise be unused).
    structs_only: bool,
    /// Under `Camel`, `:one`/`:opt`/`:many` reconstruct the row field by
    /// field from the driver's raw (snake_case) keys instead of trusting the
    /// `client.query<StructName>` generic -- see
    /// [`generate_ts_one_row_remap`]/[`generate_ts_many_row_remap`]. `Snake`
    /// (the default) keeps that generic, which is sound there.
    field_case: TsFieldCase,
    /// Emit plain, JSDoc-annotated `.js` instead of `.ts` -- the
    /// `javascript-pg` registry name (#81). Selected once at construction by
    /// [`Self::new_js`]; not a backend option, since it changes the emitted
    /// file's language, not a stylistic knob within one language. `.js`
    /// output has no `interface`/`type`/`enum`/`as` syntax to carry
    /// `outer_join_unions`, Zod, or the `camelCase` remap cast, so those
    /// three options are rejected outright in this mode (see
    /// `apply_options`) rather than silently downgraded.
    js_mode: bool,
    /// How `int64` is represented (see [`TsBigint`]).
    bigint: TsBigint,
    /// Transaction control a `:batch` helper applies (see
    /// [`TsBatchTransaction`]).
    batch_transaction: TsBatchTransaction,
    /// Under `row_type = "zod"`, validate every returned row with its schema
    /// (`Schema.parse(row)`) instead of trusting the driver's row type (#325).
    /// Opt-in: the schemas describe the manifest's types, so a column whose
    /// driver value differs from them would start to throw.
    zod_parse: bool,
    /// Whether `zod_parse` added [`ZOD_IMPORT_NAME`] to the manifest's reserved bindings, so that
    /// switching it off removes exactly that reservation and leaves one the manifest brought.
    zod_binding_reserved: bool,
}

impl TypescriptPgBackend {
    pub fn new(engine: &str) -> Result<Self, ScytheError> {
        let default_toml = match engine {
            "postgresql" | "postgres" | "pg" => DEFAULT_MANIFEST_TOML,
            "redshift" => DEFAULT_MANIFEST_REDSHIFT,
            _ => {
                return Err(ScytheError::new(
                    ErrorCode::InvalidConfig,
                    format!(
                        "typescript-pg only supports PostgreSQL/Redshift, got engine '{}'",
                        engine
                    ),
                ));
            }
        };
        let manifest = super::parse_manifest(default_toml)?;
        Ok(Self {
            manifest,
            row_type: TsRowType::default(),
            outer_join_unions: false,
            structs_only: false,
            field_case: TsFieldCase::default(),
            js_mode: false,
            bigint: TsBigint::default(),
            batch_transaction: TsBatchTransaction::default(),
            zod_parse: false,
            zod_binding_reserved: false,
        })
    }

    /// As [`Self::new`], but selecting the `javascript-pg` JSDoc emit mode.
    pub fn new_js(engine: &str) -> Result<Self, ScytheError> {
        let mut backend = Self::new(engine)?;
        backend.js_mode = true;
        Ok(backend)
    }

    // Make the manifest mangle a parameter called [`ZOD_IMPORT_NAME`] while `zod_parse` is on, so
    // it cannot shadow the Zod import a parsing query function refers to, and undo exactly that
    // reservation once it is off.
    fn sync_zod_binding_reservation(&mut self) {
        let reserved = &mut self.manifest.naming.reserved_bindings;
        if self.zod_parse {
            if !reserved.iter().any(|name| name == ZOD_IMPORT_NAME) {
                reserved.push(ZOD_IMPORT_NAME.to_string());
                self.zod_binding_reserved = true;
            }
        } else if self.zod_binding_reserved {
            reserved.retain(|name| name != ZOD_IMPORT_NAME);
            self.zod_binding_reserved = false;
        }
    }

    fn write_batch_open(&self, out: &mut String) {
        match self.batch_transaction {
            TsBatchTransaction::Savepoint => out.push_str("\t\tawait client.query(\"SAVEPOINT scythe_batch\");\n"),
            TsBatchTransaction::Begin => out.push_str("\t\tawait client.query(\"BEGIN\");\n"),
            TsBatchTransaction::None => {}
        }
    }

    fn write_batch_commit(&self, out: &mut String) {
        match self.batch_transaction {
            TsBatchTransaction::Savepoint => {
                out.push_str("\t\tawait client.query(\"RELEASE SAVEPOINT scythe_batch\");\n")
            }
            TsBatchTransaction::Begin => out.push_str("\t\tawait client.query(\"COMMIT\");\n"),
            TsBatchTransaction::None => {}
        }
    }

    fn write_batch_rollback(&self, out: &mut String) {
        match self.batch_transaction {
            TsBatchTransaction::Savepoint => {
                out.push_str("\t\tawait client.query(\"ROLLBACK TO SAVEPOINT scythe_batch\");\n");
            }
            TsBatchTransaction::Begin => out.push_str("\t\tawait client.query(\"ROLLBACK\");\n"),
            TsBatchTransaction::None => {}
        }
    }

    fn batch_doc(&self, query_name: &str) -> String {
        format!(
            "/** Execute {} for each item in the batch {}. */",
            query_name,
            self.batch_transaction.doc_phrase()
        )
    }

    // Close a `:one`/`:opt`/`:many`/`:grouped` function body, first wrapping its final
    // `return` in the row schema's `.parse(...)` when `zod_parse` is on (#325). `many` selects
    // `z.array(Schema)` over `Schema`.
    fn finish_row_fn(&self, out: &mut String, schema_base: &str, many: bool) -> Result<(), ScytheError> {
        if self.zod_parse {
            let schema = format!("{schema_base}Schema");
            let parser = if many { format!("z.array({schema})") } else { schema };
            let wrapped = wrap_final_return_in_parse(out, &parser)?;
            *out = wrapped;
        }
        out.push('}');
        Ok(())
    }
}

// The identifier the generated module imports Zod as. A query function that parses its rows
// refers to it, so no parameter of that function may take the name.
const ZOD_IMPORT_NAME: &str = "z";

// Type the parameters that bound a row count (`LIMIT $N`, `OFFSET $N`, `FETCH FIRST $N ROWS`)
// as a plain `number`, whatever `bigint` is set to (#326).
//
// The analyzer types those placeholders `int64`, which this backend maps to `string` by
// default. node-postgres sends a JS number as its text form, which PostgreSQL accepts for a
// `bigint` parameter, and a page size is the one value a caller always holds as a number.
//
// Parameters are matched to the placeholders by position, never by name: `-- @param $2
// page_size` renames a parameter without changing what it binds. `params` is index-aligned
// with `analyzed.params`.
fn retype_limit_offset_params(analyzed: &AnalyzedQuery, params: &[ResolvedParam]) -> Vec<ResolvedParam> {
    let positions = limit_offset_param_positions(&analyzed.sql);
    params
        .iter()
        .enumerate()
        .map(|(index, param)| {
            let binds_row_count = analyzed
                .params
                .get(index)
                .is_some_and(|source| positions.contains(&source.position));
            if !binds_row_count || param.neutral_type != "int64" {
                return param.clone();
            }
            let full_type = if param.nullable { "number | null" } else { "number" };
            ResolvedParam {
                lang_type: "number".to_string(),
                full_type: full_type.to_string(),
                ..param.clone()
            }
        })
        .collect()
}

impl CodegenBackend for TypescriptPgBackend {
    fn name(&self) -> &str {
        if self.js_mode { "javascript-pg" } else { "typescript-pg" }
    }

    /// The manifest is shared with `typescript-pg` and says `ts`; JSDoc output
    /// is plain JavaScript and must land in a `.js` file to be runnable.
    fn output_extension(&self) -> &str {
        if self.js_mode {
            "js"
        } else {
            &self.manifest.backend.file_extension
        }
    }

    fn manifest(&self) -> &scythe_backend::manifest::BackendManifest {
        &self.manifest
    }

    fn manifest_mut(&mut self) -> &mut scythe_backend::manifest::BackendManifest {
        &mut self.manifest
    }

    fn supported_engines(&self) -> &[&str] {
        &["postgresql", "redshift"]
    }

    fn file_header(&self) -> String {
        // ~keep JSDoc types are self-contained (`{import("pg").PoolClient}`
        // written directly in the `@param` tag -- see `generate_query_fn`),
        // so `.js` output never needs a driver import at all, typed or
        // otherwise; Zod is one of the options rejected in this mode (see
        // `apply_options`), so there is no zod import to add either. That
        // leaves nothing for this header to carry: the "do not edit" notice
        // lives in the scythe:provenance line every backend now emits.
        if self.js_mode {
            return String::new();
        }
        if self.structs_only {
            if self.row_type == TsRowType::Zod {
                return "import { z } from \"zod\";\n".to_string();
            }
            return String::new();
        }
        let mut header = "import type { PoolClient } from \"pg\";\n".to_string();
        if self.row_type == TsRowType::Zod {
            header.push_str("import { z } from \"zod\";\n");
        }
        header
    }

    /// The int8 parser helper (`bigint` set to `"bigint"` or `"number"`) is a support
    /// declaration of the queries that return an int8 value, not part of the header: the file
    /// writer emits it once per file, or once in the shared module of a per-file layout (#311,
    /// #326). Parameters never need it -- a parser only converts what the driver returns.
    fn generate_support_defs(
        &self,
        _analyzed: &AnalyzedQuery,
        columns: &[ResolvedColumn],
        _params: &[ResolvedParam],
    ) -> Result<Vec<NestedStructDef>, ScytheError> {
        // No runtime exists in structs-only output, so there is nothing to install a parser
        // into.
        let Some(converter) = self.bigint.converter().filter(|_| !self.structs_only) else {
            return Ok(Vec::new());
        };
        if !columns
            .iter()
            .any(|column| crate::unwrap_containers(&column.neutral_type) == "int64")
        {
            return Ok(Vec::new());
        }
        let type_name = self.bigint.manifest_type();
        let syntax = if self.js_mode {
            HelperSyntax::Js
        } else {
            HelperSyntax::Ts
        };
        let code = type_parser_helper(syntax, type_name, converter);
        Ok(vec![NestedStructDef {
            name: TYPE_PARSER_HELPER.to_string(),
            code,
        }])
    }

    fn generate_struct_decl(
        &self,
        struct_name: &str,
        query_name: &str,
        columns: &[ResolvedColumn],
    ) -> Result<String, ScytheError> {
        if self.js_mode {
            return Ok(generate_js_typedef_row_struct(struct_name, query_name, columns));
        }
        if self.row_type == TsRowType::Zod {
            if self.outer_join_unions {
                return Ok(generate_zod_union_row_struct(struct_name, query_name, columns));
            }
            return Ok(generate_zod_row_struct(struct_name, query_name, columns));
        }
        if self.outer_join_unions {
            return Ok(generate_ts_union_row_struct(struct_name, query_name, columns, None));
        }
        Ok(generate_ts_interface_row_struct(struct_name, query_name, columns))
    }

    fn supports_sql_variants(&self) -> bool {
        true
    }

    fn generate_query_fn(
        &self,
        analyzed: &AnalyzedQuery,
        struct_name: &str,
        columns: &[ResolvedColumn],
        params: &[ResolvedParam],
    ) -> Result<String, ScytheError> {
        let params = retype_limit_offset_params(analyzed, params);
        let params = params.as_slice();
        if self.js_mode {
            return self.generate_query_fn_js(analyzed, struct_name, params);
        }
        if self.structs_only {
            return Ok(String::new());
        }

        let func_name = fn_name(&analyzed.name, &self.manifest.naming);
        let variant = ts_variant_query(
            analyzed,
            &super::clean_sql_with_optional_dialect(
                &analyzed.sql,
                scythe_core::SqlDialect::PostgreSQL,
                &analyzed.optional_params,
                &analyzed.params,
            )?,
            self.sql_dialect(),
            true,
            ("client", TS_CLIENT_TYPE),
            &self.manifest.naming,
        )?;
        let mut out = variant.selectors;
        let sql = variant.sql;

        let encode_param = |param: &ResolvedParam, member: String| {
            let Some(neutral_type) = analyzed
                .params
                .iter()
                .find(|candidate| candidate.name == param.name)
                .map(|candidate| candidate.neutral_type.as_str())
            else {
                return member;
            };
            // ~keep node-postgres's `prepareValue` treats `Array.isArray` as
            // a PostgreSQL array literal, so a JS array bound to a jsonb
            // parameter arrives as `{...}` and PostgreSQL rejects it. Stringify
            // JSON values explicitly; a string passes through untouched and
            // the server casts text to jsonb (#301).
            if matches!(neutral_type, "json" | "json_array") || neutral_type.starts_with(JSON_TYPED_PREFIX) {
                return if param.nullable {
                    format!("{member} === null ? null : JSON.stringify({member})")
                } else {
                    format!("JSON.stringify({member})")
                };
            }
            if let Some(composite) = list_params::composite_element(neutral_type) {
                let encode = format!("encode{}", composite_type_name(composite, &self.manifest.naming));
                return if param.nullable {
                    format!("{member} === null ? null : {member}.map({encode})")
                } else {
                    format!("{member}.map({encode})")
                };
            }
            neutral_type
                .strip_prefix("composite::")
                .map_or(member.clone(), |sql_name| {
                    format!(
                        "encode{}({member})",
                        composite_type_name(sql_name, &self.manifest.naming)
                    )
                })
        };
        let bind_expr = |param: &ResolvedParam, receiver: Option<&str>| {
            let member = receiver.map_or_else(
                || param.field_name.clone(),
                |value| ts_member_access(value, &param.field_name),
            );
            encode_param(param, member)
        };

        let query_sig_params: Vec<(String, String)> = variant
            .leading_params
            .into_iter()
            .chain(params.iter().map(|p| (p.field_name.clone(), p.full_type.clone())))
            .collect();

        let write_typed_query =
            |out: &mut String, prefix: &str, type_name: &str, sql: &str, params: &[ResolvedParam]| {
                let _ = writeln!(out, "{}client.query<{}>(", prefix, type_name);
                let _ = writeln!(out, "\t\t`{}`,", sql);
                if !params.is_empty() {
                    let args: Vec<String> = params.iter().map(|p| bind_expr(p, None)).collect();
                    let _ = writeln!(out, "\t\t[{}],", args.join(", "));
                }
                let _ = writeln!(out, "\t);");
            };

        let write_untyped_query = |out: &mut String, prefix: &str, sql: &str, params: &[ResolvedParam]| {
            let param_str = if params.is_empty() {
                String::new()
            } else {
                let args: Vec<String> = params.iter().map(|p| bind_expr(p, None)).collect();
                format!(", [{}]", args.join(", "))
            };
            let oneliner = format!("{}client.query(`{}`{});", prefix, sql, param_str);
            let estimated_len = oneliner.replace('\t', "    ").len();
            if estimated_len <= 80 {
                let _ = writeln!(out, "{}", oneliner);
            } else {
                let _ = writeln!(out, "{}client.query(", prefix);
                let _ = writeln!(out, "\t\t`{}`,", sql);
                if !params.is_empty() {
                    let args: Vec<String> = params.iter().map(|p| bind_expr(p, None)).collect();
                    let _ = writeln!(out, "\t\t[{}],", args.join(", "));
                }
                let _ = writeln!(out, "\t);");
            }
        };

        let write_fn_sig = |out: &mut String, name: &str, sig_params: &[(String, String)], ret: &str| {
            let params_inline = sig_params
                .iter()
                .map(|(n, t)| format!("{n}: {t}"))
                .collect::<Vec<_>>()
                .join(", ");
            let oneliner = format!("export async function {}({}): {} {{", name, params_inline, ret);
            if oneliner.len() <= 80 {
                let _ = writeln!(out, "{}", oneliner);
            } else {
                let _ = writeln!(out, "export async function {}(", name);
                for (n, t) in sig_params {
                    let _ = writeln!(out, "\t{}: {},", n, t);
                }
                let _ = writeln!(out, "): {} {{", ret);
            }
        };

        match &analyzed.command {
            QueryCommand::One => {
                let _ = writeln!(out, "/** Fetch a single {}. */", struct_name);
                let ret = format!("Promise<{}>", struct_name);
                write_fn_sig(&mut out, &func_name, &query_sig_params, &ret);
                match self.field_case {
                    TsFieldCase::Snake => {
                        write_typed_query(&mut out, "\tconst { rows } = await ", struct_name, &sql, params);
                        let _ = writeln!(out, "\tconst row = rows[0];");
                        let _ = writeln!(out, "\tif (row === undefined) {{");
                        let _ = writeln!(out, "\t\t{}", ts_row_not_found_throw(&analyzed.name));
                        let _ = writeln!(out, "\t}}");
                        let overrides = ts_composite_field_overrides(columns, "row");
                        if overrides.is_empty() {
                            let _ = writeln!(out, "\treturn row;");
                        } else {
                            let _ = writeln!(out, "\treturn {{");
                            let _ = writeln!(out, "\t\t...row,");
                            for (key, expr) in &overrides {
                                let _ = writeln!(out, "\t\t{key}: {expr},");
                            }
                            let _ = writeln!(out, "\t}};");
                        }
                    }
                    TsFieldCase::Camel => {
                        write_typed_query(
                            &mut out,
                            "\tconst { rows } = await ",
                            "Record<string, unknown>",
                            &sql,
                            params,
                        );
                        let _ = writeln!(out, "\tconst row = rows[0];");
                        out.push_str(&generate_ts_one_row_remap(
                            columns,
                            TsRowShape::from_outer_join_unions(self.outer_join_unions),
                            &analyzed.command,
                            &analyzed.name,
                            ts_composite_aware_row_access(columns),
                        ));
                    }
                }
                self.finish_row_fn(&mut out, struct_name, false)?;
            }
            QueryCommand::Opt => {
                let _ = writeln!(out, "/** Fetch a single {} or null. */", struct_name);
                let ret = format!("Promise<{} | null>", struct_name);
                write_fn_sig(&mut out, &func_name, &query_sig_params, &ret);
                match self.field_case {
                    TsFieldCase::Snake => {
                        write_typed_query(&mut out, "\tconst { rows } = await ", struct_name, &sql, params);
                        let overrides = ts_composite_field_overrides(columns, "row");
                        if overrides.is_empty() && !self.zod_parse {
                            let _ = writeln!(out, "\treturn rows[0] ?? null;");
                        } else {
                            // ~keep A schema parse needs the row bound to a name: `.parse(rows[0] ?? null)`
                            // would hand the schema a null on a miss and throw instead of returning null.
                            let _ = writeln!(out, "\tconst row = rows[0];");
                            let _ = writeln!(out, "\tif (row === undefined) {{");
                            let _ = writeln!(out, "\t\treturn null;");
                            let _ = writeln!(out, "\t}}");
                            if overrides.is_empty() {
                                let _ = writeln!(out, "\treturn row;");
                            } else {
                                let _ = writeln!(out, "\treturn {{");
                                let _ = writeln!(out, "\t\t...row,");
                                for (key, expr) in &overrides {
                                    let _ = writeln!(out, "\t\t{key}: {expr},");
                                }
                                let _ = writeln!(out, "\t}};");
                            }
                        }
                    }
                    TsFieldCase::Camel => {
                        write_typed_query(
                            &mut out,
                            "\tconst { rows } = await ",
                            "Record<string, unknown>",
                            &sql,
                            params,
                        );
                        let _ = writeln!(out, "\tconst row = rows[0];");
                        out.push_str(&generate_ts_one_row_remap(
                            columns,
                            TsRowShape::from_outer_join_unions(self.outer_join_unions),
                            &analyzed.command,
                            &analyzed.name,
                            ts_composite_aware_row_access(columns),
                        ));
                    }
                }
                self.finish_row_fn(&mut out, struct_name, false)?;
            }
            QueryCommand::Many => {
                let _ = writeln!(out, "/** Fetch all {} rows. */", struct_name);
                let ret = format!("Promise<{}[]>", struct_name);
                write_fn_sig(&mut out, &func_name, &query_sig_params, &ret);
                match self.field_case {
                    TsFieldCase::Snake => {
                        write_typed_query(&mut out, "\tconst { rows } = await ", struct_name, &sql, params);
                        let overrides = ts_composite_field_overrides(columns, "row");
                        if overrides.is_empty() {
                            let _ = writeln!(out, "\treturn rows;");
                        } else {
                            let _ = writeln!(out, "\treturn rows.map((row) => ({{");
                            let _ = writeln!(out, "\t\t...row,");
                            for (key, expr) in &overrides {
                                let _ = writeln!(out, "\t\t{key}: {expr},");
                            }
                            let _ = writeln!(out, "\t}}));");
                        }
                    }
                    TsFieldCase::Camel => {
                        write_typed_query(
                            &mut out,
                            "\tconst { rows } = await ",
                            "Record<string, unknown>",
                            &sql,
                            params,
                        );
                        out.push_str(&generate_ts_many_row_remap(
                            columns,
                            TsRowShape::from_outer_join_unions(self.outer_join_unions),
                            ts_composite_aware_row_access(columns),
                        ));
                    }
                }
                self.finish_row_fn(&mut out, struct_name, true)?;
            }
            QueryCommand::Batch => {
                let batch_fn_name = format!("{}Batch", func_name);
                if params.len() > 1 {
                    let params_type_name = format!("{}BatchParams", struct_name);
                    let _ = writeln!(out, "/** Params for {} batch operation. */", struct_name);
                    let _ = writeln!(out, "export interface {} {{", params_type_name);
                    for p in params {
                        let _ = writeln!(out, "\t{}: {};", ts_property_key(&p.field_name), p.full_type);
                    }
                    let _ = writeln!(out, "}}");
                    let _ = writeln!(out);
                    let _ = writeln!(out, "{}", self.batch_doc(&analyzed.name));
                    let batch_sig_params = vec![
                        ("client".to_string(), TS_CLIENT_TYPE.to_string()),
                        ("items".to_string(), format!("{}[]", params_type_name)),
                    ];
                    write_fn_sig(&mut out, &batch_fn_name, &batch_sig_params, "Promise<void>");
                    let _ = writeln!(out, "\ttry {{");
                    self.write_batch_open(&mut out);
                    let _ = writeln!(out, "\t\tfor (const item of items) {{");
                    let _ = writeln!(out, "\t\t\tawait client.query(");
                    let _ = writeln!(out, "\t\t\t\t`{}`,", sql);
                    let args: Vec<String> = params.iter().map(|p| bind_expr(p, Some("item"))).collect();
                    let _ = writeln!(out, "\t\t\t\t[{}],", args.join(", "));
                    let _ = writeln!(out, "\t\t\t);");
                    let _ = writeln!(out, "\t\t}}");
                    self.write_batch_commit(&mut out);
                    let _ = writeln!(out, "\t}} catch (error) {{");
                    self.write_batch_rollback(&mut out);
                    let _ = writeln!(out, "\t\tthrow error;");
                    let _ = writeln!(out, "\t}}");
                    let _ = write!(out, "}}");
                } else if params.len() == 1 {
                    let _ = writeln!(out, "{}", self.batch_doc(&analyzed.name));
                    let batch_sig_params = vec![
                        ("client".to_string(), TS_CLIENT_TYPE.to_string()),
                        ("items".to_string(), format!("{}[]", params[0].full_type)),
                    ];
                    write_fn_sig(&mut out, &batch_fn_name, &batch_sig_params, "Promise<void>");
                    let _ = writeln!(out, "\ttry {{");
                    self.write_batch_open(&mut out);
                    let _ = writeln!(out, "\t\tfor (const item of items) {{");
                    let item = encode_param(&params[0], "item".to_string());
                    let _ = writeln!(out, "\t\t\tawait client.query(`{}`, [{}]);", sql, item);
                    let _ = writeln!(out, "\t\t}}");
                    self.write_batch_commit(&mut out);
                    let _ = writeln!(out, "\t}} catch (error) {{");
                    self.write_batch_rollback(&mut out);
                    let _ = writeln!(out, "\t\tthrow error;");
                    let _ = writeln!(out, "\t}}");
                    let _ = write!(out, "}}");
                } else {
                    let _ = writeln!(out, "{}", self.batch_doc(&analyzed.name));
                    let batch_sig_params = vec![
                        ("client".to_string(), TS_CLIENT_TYPE.to_string()),
                        ("count".to_string(), "number".to_string()),
                    ];
                    write_fn_sig(&mut out, &batch_fn_name, &batch_sig_params, "Promise<void>");
                    let _ = writeln!(out, "\ttry {{");
                    self.write_batch_open(&mut out);
                    let _ = writeln!(out, "\t\tfor (let i = 0; i < count; i++) {{");
                    let _ = writeln!(out, "\t\t\tawait client.query(`{}`);", sql);
                    let _ = writeln!(out, "\t\t}}");
                    self.write_batch_commit(&mut out);
                    let _ = writeln!(out, "\t}} catch (error) {{");
                    self.write_batch_rollback(&mut out);
                    let _ = writeln!(out, "\t\tthrow error;");
                    let _ = writeln!(out, "\t}}");
                    let _ = write!(out, "}}");
                }
            }
            QueryCommand::Exec => {
                let _ = writeln!(out, "/** Execute a query returning no rows. */");
                write_fn_sig(&mut out, &func_name, &query_sig_params, "Promise<void>");
                write_untyped_query(&mut out, "\tawait ", &sql, params);
                let _ = write!(out, "}}");
            }
            QueryCommand::ExecResult | QueryCommand::ExecRows => {
                let _ = writeln!(out, "/** Execute a query and return the number of affected rows. */");
                write_fn_sig(&mut out, &func_name, &query_sig_params, "Promise<number>");
                write_untyped_query(&mut out, "\tconst result = await ", &sql, params);
                let _ = writeln!(out, "\treturn result.rowCount ?? 0;");
                let _ = write!(out, "}}");
            }
            QueryCommand::Grouped => {
                unreachable!("Grouped command is routed through generate_grouped_query_fn, not generate_query_fn")
            }
        }

        Ok(out)
    }

    fn generate_grouped_structs(
        &self,
        parent_struct_name: &str,
        child_struct_name: &str,
        parent_columns: &[ResolvedColumn],
        child_columns: &[ResolvedColumn],
        _key_column: &str,
    ) -> Result<String, ScytheError> {
        if self.js_mode {
            return Ok(generate_js_grouped_typedef_structs(
                child_struct_name,
                parent_struct_name,
                parent_columns,
                child_columns,
            ));
        }
        if self.row_type == TsRowType::Zod {
            return Ok(generate_zod_grouped_structs(
                child_struct_name,
                parent_struct_name,
                parent_columns,
                child_columns,
            ));
        }
        Ok(generate_grouped_interface_structs(
            child_struct_name,
            parent_struct_name,
            parent_columns,
            child_columns,
        ))
    }

    fn generate_grouped_query_fn(&self, request: &GroupedQueryFn<'_>) -> Result<String, ScytheError> {
        if self.js_mode {
            return self.generate_grouped_query_fn_js(request);
        }
        let analyzed = request.analyzed;
        let parent_struct_name = request.parent_struct_name;
        let child_struct_name = request.child_struct_name;
        let parent_columns = request.parent_columns;
        let child_columns = request.child_columns;
        let params = retype_limit_offset_params(request.analyzed, request.params);
        let params = params.as_slice();
        let key_column = request.key_column;

        if self.structs_only {
            return Ok(String::new());
        }

        let func_name = fn_name(&analyzed.name, &self.manifest.naming);
        let sql = escape_ts_template_literal(&super::clean_sql_with_optional_dialect(
            &analyzed.sql,
            scythe_core::SqlDialect::PostgreSQL,
            &analyzed.optional_params,
            &analyzed.params,
        )?);
        let mut out = String::new();

        let param_list = params
            .iter()
            .map(|p| format!("{}: {}", p.field_name, p.full_type))
            .collect::<Vec<_>>()
            .join(", ");
        let inline_params = if params.is_empty() {
            format!("client: {TS_CLIENT_TYPE}")
        } else {
            format!("client: {TS_CLIENT_TYPE}, {param_list}")
        };
        let ret = format!("Promise<{parent_struct_name}[]>");

        let oneliner = format!("export async function {func_name}({inline_params}): {ret} {{");
        if oneliner.len() <= 80 {
            let _ = writeln!(out, "/** Fetch grouped {} rows. */", analyzed.name);
            let _ = writeln!(out, "{oneliner}");
        } else {
            let _ = writeln!(out, "/** Fetch grouped {} rows. */", analyzed.name);
            let _ = writeln!(out, "export async function {func_name}(");
            let _ = writeln!(out, "\tclient: {TS_CLIENT_TYPE},");
            for p in params {
                let _ = writeln!(out, "\t{}: {},", p.field_name, p.full_type);
            }
            let _ = writeln!(out, "): {ret} {{");
        }

        let _ = writeln!(out, "\tconst {{ rows: flatRows }} = await client.query(");
        let _ = writeln!(out, "\t\t`{sql}`,");
        if !params.is_empty() {
            let args: Vec<String> = params.iter().map(|p| p.field_name.clone()).collect();
            let _ = writeln!(out, "\t\t[{}],", args.join(", "));
        }
        let _ = writeln!(out, "\t);");

        let all_columns: Vec<ResolvedColumn> = parent_columns.iter().chain(child_columns.iter()).cloned().collect();
        let fold = generate_ts_grouped_fold_body(
            parent_struct_name,
            child_struct_name,
            parent_columns,
            child_columns,
            key_column,
            false,
            ts_composite_aware_row_access(&all_columns),
        );
        out.push_str(&fold);
        self.finish_row_fn(&mut out, parent_struct_name, true)?;
        Ok(out)
    }

    fn generate_enum_def(&self, enum_info: &EnumInfo) -> Result<String, ScytheError> {
        if self.js_mode {
            return self.generate_enum_def_js(enum_info);
        }
        let type_name = enum_type_name(&enum_info.sql_name, &self.manifest.naming);
        if self.row_type == TsRowType::Zod {
            return Ok(generate_zod_enum(&type_name, &enum_info.values, &self.manifest.naming));
        }
        let mut out = String::new();
        let values_name = format!("{}Values", type_name);
        let _ = writeln!(out, "export const {} = {{", values_name);
        for value in &enum_info.values {
            let variant = enum_variant_name(value, &self.manifest.naming);
            let value = super::typescript_common::escape_ts_double_quoted_literal(value);
            let _ = writeln!(out, "\t{}: \"{}\",", variant, value);
        }
        let _ = writeln!(out, "}} as const;");
        let _ = writeln!(out);
        let _ = write!(
            out,
            "export type {} = typeof {}[keyof typeof {}];",
            type_name, values_name, values_name
        );
        Ok(out)
    }

    fn generate_composite_def(&self, composite: &CompositeInfo) -> Result<String, ScytheError> {
        if self.js_mode {
            return self.generate_composite_def_js(composite);
        }
        let name = composite_type_name(&composite.sql_name, &self.manifest.naming);
        let mut out = String::new();
        let _ = writeln!(out, "/** Composite type {}. */", composite.sql_name);
        let _ = writeln!(out, "export interface {} {{", name);
        // ~keep board #204: a composite with zero fields cannot exist in PostgreSQL
        // (`CREATE TYPE ... AS ()` is rejected), so there is no reachable runtime value that
        // would need `parse{name}` here.
        if composite.fields.is_empty() {
            let _ = write!(out, "}}");
            return Ok(out);
        }
        let mut field_types: Vec<String> = Vec::with_capacity(composite.fields.len());
        for field in &composite.fields {
            let ts_type = resolve_type(&field.neutral_type, &self.manifest, field.nullable)
                .map(|t| t.into_owned())
                .map_err(|e| {
                    ScytheError::new(ErrorCode::InternalError, format!("composite field type error: {}", e))
                })?;
            let _ = writeln!(out, "\t{}: {};", ts_property_key(&to_camel_case(&field.name)), ts_type);
            field_types.push(ts_type);
        }
        let _ = writeln!(out, "}}");

        let _ = writeln!(out);
        let _ = writeln!(
            out,
            "// ~keep board #204: pg has no adapter for a user-defined composite -- it hands back"
        );
        let _ = writeln!(
            out,
            "// the driver's raw text form as a plain string. Parse it here instead."
        );
        let _ = writeln!(out, "export function parse{name}(raw: unknown): {name} | null {{");
        let _ = writeln!(out, "\tif (raw === null || raw === undefined) {{");
        let _ = writeln!(out, "\t\treturn null;");
        let _ = writeln!(out, "\t}}");
        let _ = writeln!(out, "\tconst f = parse{name}Fields(raw as string);");
        let _ = writeln!(out, "\treturn {{");
        for (i, field) in composite.fields.iter().enumerate() {
            let raw = format!("f[{i}]");
            let conversion_type = resolve_type(&field.neutral_type, &self.manifest, false)
                .map(|t| t.into_owned())
                .map_err(|e| {
                    ScytheError::new(ErrorCode::InternalError, format!("composite field type error: {}", e))
                })?;
            let value_expr =
                ts_composite_field_from_text(&field.neutral_type, &conversion_type, &raw, field.nullable, &name);
            let _ = writeln!(
                out,
                "\t\t{}: {value_expr},",
                ts_property_key(&to_camel_case(&field.name))
            );
        }
        let _ = writeln!(out, "\t}};");
        let _ = writeln!(out, "}}");
        let _ = writeln!(out);
        out.push_str(&ts_parse_composite_fields_helper(&name));
        if ts_composite_needs_bytes_helper(composite) {
            let _ = writeln!(out);
            let _ = writeln!(out);
            out.push_str(&ts_parse_composite_bytes_helper(&name));
        }
        if ts_composite_needs_offset_datetime_helper(composite) {
            let _ = writeln!(out);
            let _ = writeln!(out);
            out.push_str(&ts_parse_composite_offset_datetime_helper(&name));
        }
        let _ = writeln!(out);
        let _ = writeln!(out);
        out.push_str(&ts_encode_composite_helper(composite, &self.manifest.naming, false));
        Ok(out)
    }

    fn generate_nested_struct_def(
        &self,
        nested: &scythe_core::analyzer::NestedStructInfo,
    ) -> Result<Option<String>, ScytheError> {
        if self.js_mode || !self.manifest.types.containers.contains_key("json_nested") {
            return Ok(None);
        }
        Ok(generate_ts_nested_interface(nested, &self.manifest).ok())
    }

    fn generate_composite_def_for_nested(&self, composite: &CompositeInfo) -> Result<String, ScytheError> {
        let mut out = self.generate_composite_def(composite)?;
        if !self.js_mode && self.manifest.types.containers.contains_key("json_nested") {
            out.push_str("\n\n");
            out.push_str(&generate_ts_json_composite_interface(composite, &self.manifest)?);
        }
        Ok(out)
    }

    fn apply_options(&mut self, options: &std::collections::HashMap<String, String>) -> Result<(), ScytheError> {
        reject_unknown_options(
            &[
                "row_type",
                "outer_join_unions",
                "structs_only",
                "field_case",
                "bigint",
                "zod_parse",
                "batch_transaction",
            ],
            options,
        )?;

        // Every option is parsed and checked against the others before any of them is applied, so a
        // rejected update leaves the backend exactly as it was.
        let row_type = options
            .get("row_type")
            .map(|value| TsRowType::from_option(value))
            .transpose()?
            .unwrap_or(self.row_type);
        let outer_join_unions = options
            .get("outer_join_unions")
            .map(|value| parse_bool_option("outer_join_unions", value))
            .transpose()?
            .unwrap_or(self.outer_join_unions);
        let structs_only = options
            .get("structs_only")
            .map(|value| parse_bool_option("structs_only", value))
            .transpose()?
            .unwrap_or(self.structs_only);
        let field_case = options
            .get("field_case")
            .map(|value| TsFieldCase::from_option(value))
            .transpose()?
            .unwrap_or(self.field_case);
        let bigint = options
            .get("bigint")
            .map(|value| TsBigint::from_option(value))
            .transpose()?;
        let batch_transaction = options
            .get("batch_transaction")
            .map(|value| TsBatchTransaction::from_option(value))
            .transpose()?
            .unwrap_or(self.batch_transaction);
        let zod_parse = options
            .get("zod_parse")
            .map(|value| parse_bool_option("zod_parse", value))
            .transpose()?
            .unwrap_or(self.zod_parse);
        if zod_parse && row_type != TsRowType::Zod {
            return Err(ScytheError::new(
                ErrorCode::InvalidConfig,
                "zod_parse = true needs row_type = \"zod\": there is no schema to parse rows with otherwise"
                    .to_string(),
            ));
        }

        // Plain `.js` has no `type`/`interface` alias syntax and no `as T`
        // assertion, so none of these three TypeScript-shape options has
        // anywhere to go in JSDoc mode. Rejecting outright (rather than
        // silently ignoring the option, which `reject_unknown_options`
        // exists specifically to avoid doing) keeps a `javascript-pg`
        // manifest that requests one of these an explicit, caught error
        // instead of quietly emitting `typescript-pg`'s default shape.
        if self.js_mode {
            if row_type == TsRowType::Zod {
                return Err(ScytheError::new(
                    ErrorCode::InternalError,
                    "javascript-pg does not support row_type = \"zod\": the inferred `export type X = \
                     z.infer<...>` alias is TypeScript-only syntax a plain .js file cannot carry -- use \
                     typescript-pg for Zod row types"
                        .to_string(),
                ));
            }
            if outer_join_unions {
                return Err(ScytheError::new(
                    ErrorCode::InternalError,
                    "javascript-pg does not support outer_join_unions: the discriminated union is a \
                     TypeScript `type X = A & (B | C)` alias, which plain .js cannot carry -- use \
                     typescript-pg"
                        .to_string(),
                ));
            }
            if field_case == TsFieldCase::Camel {
                return Err(ScytheError::new(
                    ErrorCode::InternalError,
                    "javascript-pg does not support field_case = \"camelCase\": the field remap needs a \
                     TypeScript `as T` assertion, which plain .js cannot carry -- use typescript-pg"
                        .to_string(),
                ));
            }
        }

        self.row_type = row_type;
        self.outer_join_unions = outer_join_unions;
        self.structs_only = structs_only;
        self.field_case = field_case;
        if let Some(value) = options.get("field_case") {
            self.manifest.naming.field_case = value.clone();
        }
        if let Some(bigint) = bigint {
            self.bigint = bigint;
            self.manifest
                .types
                .scalars
                .insert("int64".to_string(), bigint.manifest_type().to_string());
        }
        self.batch_transaction = batch_transaction;
        self.zod_parse = zod_parse;
        self.sync_zod_binding_reservation();
        Ok(())
    }
}

impl TypescriptPgBackend {
    /// JSDoc-mode counterpart of `generate_query_fn` (see `CodegenBackend::generate_query_fn`).
    ///
    /// `field_case = "camelCase"` is rejected in `apply_options` for
    /// `js_mode`, so unlike the TypeScript path this never needs the
    /// snake-to-camel remap and its columns argument -- every command reads
    /// the driver's row straight through, exactly like the TypeScript path's
    /// `TsFieldCase::Snake` arm.
    fn generate_query_fn_js(
        &self,
        analyzed: &AnalyzedQuery,
        struct_name: &str,
        params: &[ResolvedParam],
    ) -> Result<String, ScytheError> {
        if self.structs_only {
            return Ok(String::new());
        }

        const CLIENT_TYPE: &str = JS_CLIENT_TYPE;

        let func_name = fn_name(&analyzed.name, &self.manifest.naming);
        let variant = ts_variant_query(
            analyzed,
            &super::clean_sql_with_optional_dialect(
                &analyzed.sql,
                scythe_core::SqlDialect::PostgreSQL,
                &analyzed.optional_params,
                &analyzed.params,
            )?,
            self.sql_dialect(),
            false,
            ("client", CLIENT_TYPE),
            &self.manifest.naming,
        )?;
        let mut out = variant.selectors;
        let sql = variant.sql;

        let query_sig_params: Vec<(String, String)> = variant
            .leading_params
            .into_iter()
            .chain(params.iter().map(|p| (p.field_name.clone(), p.full_type.clone())))
            .collect();

        let write_query = |out: &mut String, prefix: &str, sql: &str, params: &[ResolvedParam]| {
            let param_str = if params.is_empty() {
                String::new()
            } else {
                let args: Vec<String> = params.iter().map(|p| p.field_name.clone()).collect();
                format!(", [{}]", args.join(", "))
            };
            let oneliner = format!("{}client.query(`{}`{});", prefix, sql, param_str);
            let estimated_len = oneliner.replace('\t', "    ").len();
            if estimated_len <= 80 {
                let _ = writeln!(out, "{}", oneliner);
            } else {
                let _ = writeln!(out, "{}client.query(", prefix);
                let _ = writeln!(out, "\t\t`{}`,", sql);
                if !params.is_empty() {
                    let args: Vec<String> = params.iter().map(|p| p.field_name.clone()).collect();
                    let _ = writeln!(out, "\t\t[{}],", args.join(", "));
                }
                let _ = writeln!(out, "\t);");
            }
        };

        let write_signature = |out: &mut String, description: &str, sig_params: &[(String, String)], ret: &str| {
            out.push_str(&generate_jsdoc_fn_header(description, sig_params, ret));
            let _ = writeln!(out);
            let _ = writeln!(out, "{}", js_fn_signature_line(true, &func_name, sig_params));
        };

        match &analyzed.command {
            QueryCommand::One => {
                write_signature(
                    &mut out,
                    &format!("Fetch a single {}.", struct_name),
                    &query_sig_params,
                    &format!("Promise<{}>", struct_name),
                );
                write_query(&mut out, "\tconst { rows } = await ", &sql, params);
                let _ = writeln!(out, "\tconst row = rows[0];");
                let _ = writeln!(out, "\tif (row === undefined) {{");
                let _ = writeln!(out, "\t\t{}", ts_row_not_found_throw(&analyzed.name));
                let _ = writeln!(out, "\t}}");
                let _ = writeln!(out, "\treturn row;");
                let _ = write!(out, "}}");
            }
            QueryCommand::Opt => {
                write_signature(
                    &mut out,
                    &format!("Fetch a single {} or null.", struct_name),
                    &query_sig_params,
                    &format!("Promise<{} | null>", struct_name),
                );
                write_query(&mut out, "\tconst { rows } = await ", &sql, params);
                let _ = writeln!(out, "\treturn rows[0] ?? null;");
                let _ = write!(out, "}}");
            }
            QueryCommand::Many => {
                write_signature(
                    &mut out,
                    &format!("Fetch all {} rows.", struct_name),
                    &query_sig_params,
                    &format!("Promise<{}[]>", struct_name),
                );
                write_query(&mut out, "\tconst { rows } = await ", &sql, params);
                let _ = writeln!(out, "\treturn rows;");
                let _ = write!(out, "}}");
            }
            QueryCommand::Batch => {
                let batch_fn_name = format!("{}Batch", func_name);
                if params.len() > 1 {
                    let params_type_name = format!("{}BatchParams", struct_name);
                    let fields: Vec<(String, String)> = params
                        .iter()
                        .map(|p| (p.field_name.clone(), p.full_type.clone()))
                        .collect();
                    out.push_str(&generate_js_typedef(
                        &params_type_name,
                        &format!("Params for {} batch operation.", struct_name),
                        &fields,
                    ));
                    let _ = writeln!(out);
                    let _ = writeln!(out);
                    let batch_sig_params = vec![
                        ("client".to_string(), CLIENT_TYPE.to_string()),
                        ("items".to_string(), format!("Array<{}>", params_type_name)),
                    ];
                    out.push_str(&generate_jsdoc_fn_header(
                        &format!(
                            "Execute {} for each item in the batch {}.",
                            analyzed.name,
                            self.batch_transaction.doc_phrase()
                        ),
                        &batch_sig_params,
                        "Promise<void>",
                    ));
                    let _ = writeln!(out);
                    let _ = writeln!(out, "{}", js_fn_signature_line(true, &batch_fn_name, &batch_sig_params));
                    let _ = writeln!(out, "\ttry {{");
                    self.write_batch_open(&mut out);
                    let _ = writeln!(out, "\t\tfor (const item of items) {{");
                    let _ = writeln!(out, "\t\t\tawait client.query(");
                    let _ = writeln!(out, "\t\t\t\t`{}`,", sql);
                    let args: Vec<String> = params.iter().map(|p| ts_member_access("item", &p.field_name)).collect();
                    let _ = writeln!(out, "\t\t\t\t[{}],", args.join(", "));
                    let _ = writeln!(out, "\t\t\t);");
                    let _ = writeln!(out, "\t\t}}");
                    self.write_batch_commit(&mut out);
                    let _ = writeln!(out, "\t}} catch (error) {{");
                    self.write_batch_rollback(&mut out);
                    let _ = writeln!(out, "\t\tthrow error;");
                    let _ = writeln!(out, "\t}}");
                    let _ = write!(out, "}}");
                } else if params.len() == 1 {
                    let batch_sig_params = vec![
                        ("client".to_string(), CLIENT_TYPE.to_string()),
                        ("items".to_string(), format!("Array<{}>", params[0].full_type)),
                    ];
                    out.push_str(&generate_jsdoc_fn_header(
                        &format!(
                            "Execute {} for each item in the batch {}.",
                            analyzed.name,
                            self.batch_transaction.doc_phrase()
                        ),
                        &batch_sig_params,
                        "Promise<void>",
                    ));
                    let _ = writeln!(out);
                    let _ = writeln!(out, "{}", js_fn_signature_line(true, &batch_fn_name, &batch_sig_params));
                    let _ = writeln!(out, "\ttry {{");
                    self.write_batch_open(&mut out);
                    let _ = writeln!(out, "\t\tfor (const item of items) {{");
                    let _ = writeln!(out, "\t\t\tawait client.query(`{}`, [item]);", sql);
                    let _ = writeln!(out, "\t\t}}");
                    self.write_batch_commit(&mut out);
                    let _ = writeln!(out, "\t}} catch (error) {{");
                    self.write_batch_rollback(&mut out);
                    let _ = writeln!(out, "\t\tthrow error;");
                    let _ = writeln!(out, "\t}}");
                    let _ = write!(out, "}}");
                } else {
                    let batch_sig_params = vec![
                        ("client".to_string(), CLIENT_TYPE.to_string()),
                        ("count".to_string(), "number".to_string()),
                    ];
                    out.push_str(&generate_jsdoc_fn_header(
                        &format!(
                            "Execute {} for each item in the batch {}.",
                            analyzed.name,
                            self.batch_transaction.doc_phrase()
                        ),
                        &batch_sig_params,
                        "Promise<void>",
                    ));
                    let _ = writeln!(out);
                    let _ = writeln!(out, "{}", js_fn_signature_line(true, &batch_fn_name, &batch_sig_params));
                    let _ = writeln!(out, "\ttry {{");
                    self.write_batch_open(&mut out);
                    let _ = writeln!(out, "\t\tfor (let i = 0; i < count; i++) {{");
                    let _ = writeln!(out, "\t\t\tawait client.query(`{}`);", sql);
                    let _ = writeln!(out, "\t\t}}");
                    self.write_batch_commit(&mut out);
                    let _ = writeln!(out, "\t}} catch (error) {{");
                    self.write_batch_rollback(&mut out);
                    let _ = writeln!(out, "\t\tthrow error;");
                    let _ = writeln!(out, "\t}}");
                    let _ = write!(out, "}}");
                }
            }
            QueryCommand::Exec => {
                write_signature(
                    &mut out,
                    "Execute a query returning no rows.",
                    &query_sig_params,
                    "Promise<void>",
                );
                write_query(&mut out, "\tawait ", &sql, params);
                let _ = write!(out, "}}");
            }
            QueryCommand::ExecResult | QueryCommand::ExecRows => {
                write_signature(
                    &mut out,
                    "Execute a query and return the number of affected rows.",
                    &query_sig_params,
                    "Promise<number>",
                );
                write_query(&mut out, "\tconst result = await ", &sql, params);
                let _ = writeln!(out, "\treturn result.rowCount ?? 0;");
                let _ = write!(out, "}}");
            }
            QueryCommand::Grouped => {
                unreachable!("Grouped command is routed through generate_grouped_query_fn, not generate_query_fn")
            }
        }

        Ok(out)
    }

    /// JSDoc-mode counterpart of `generate_grouped_query_fn`.
    fn generate_grouped_query_fn_js(&self, request: &GroupedQueryFn<'_>) -> Result<String, ScytheError> {
        let analyzed = request.analyzed;
        let parent_struct_name = request.parent_struct_name;
        let child_struct_name = request.child_struct_name;
        let parent_columns = request.parent_columns;
        let child_columns = request.child_columns;
        let params = retype_limit_offset_params(request.analyzed, request.params);
        let params = params.as_slice();
        let key_column = request.key_column;

        if self.structs_only {
            return Ok(String::new());
        }

        const CLIENT_TYPE: &str = JS_CLIENT_TYPE;

        let func_name = fn_name(&analyzed.name, &self.manifest.naming);
        let sql = escape_ts_template_literal(&super::clean_sql_with_optional_dialect(
            &analyzed.sql,
            scythe_core::SqlDialect::PostgreSQL,
            &analyzed.optional_params,
            &analyzed.params,
        )?);

        let sig_params: Vec<(String, String)> = std::iter::once(("client".to_string(), CLIENT_TYPE.to_string()))
            .chain(params.iter().map(|p| (p.field_name.clone(), p.full_type.clone())))
            .collect();
        let ret = format!("Promise<{parent_struct_name}[]>");

        let mut out = String::new();
        out.push_str(&generate_jsdoc_fn_header(
            &format!("Fetch grouped {} rows.", analyzed.name),
            &sig_params,
            &ret,
        ));
        let _ = writeln!(out);
        let _ = writeln!(out, "{}", js_fn_signature_line(true, &func_name, &sig_params));

        let _ = writeln!(out, "\tconst {{ rows: flatRows }} = await client.query(");
        let _ = writeln!(out, "\t\t`{sql}`,");
        if !params.is_empty() {
            let args: Vec<String> = params.iter().map(|p| p.field_name.clone()).collect();
            let _ = writeln!(out, "\t\t[{}],", args.join(", "));
        }
        let _ = writeln!(out, "\t);");

        let fold = generate_ts_grouped_fold_body(
            parent_struct_name,
            child_struct_name,
            parent_columns,
            child_columns,
            key_column,
            true,
            |name, _ty| ts_member_access("row", name),
        );
        out.push_str(&fold);
        let _ = write!(out, "}}");
        Ok(out)
    }

    /// JSDoc-mode counterpart of `generate_enum_def`. See
    /// [`super::typescript_common::generate_js_enum_def`] for the shape and
    /// why the const assertion sits on the initializer.
    fn generate_enum_def_js(&self, enum_info: &EnumInfo) -> Result<String, ScytheError> {
        let type_name = enum_type_name(&enum_info.sql_name, &self.manifest.naming);
        let variants: Vec<(String, String)> = enum_info
            .values
            .iter()
            .map(|value| {
                (
                    enum_variant_name(value, &self.manifest.naming).to_string(),
                    value.clone(),
                )
            })
            .collect();
        Ok(super::typescript_common::generate_js_enum_def(&type_name, &variants))
    }

    /// JSDoc-mode counterpart of `generate_composite_def`.
    fn generate_composite_def_js(&self, composite: &CompositeInfo) -> Result<String, ScytheError> {
        let name = composite_type_name(&composite.sql_name, &self.manifest.naming);
        let mut fields = Vec::with_capacity(composite.fields.len());
        for field in &composite.fields {
            let ts_type = resolve_type(&field.neutral_type, &self.manifest, field.nullable)
                .map(|t| t.into_owned())
                .map_err(|e| {
                    ScytheError::new(ErrorCode::InternalError, format!("composite field type error: {}", e))
                })?;
            fields.push((to_camel_case(&field.name).into_owned(), ts_type));
        }
        let typedef = generate_js_typedef(&name, &format!("Composite type {}.", composite.sql_name), &fields);
        if composite.fields.is_empty() {
            return Ok(typedef);
        }
        let encoder = ts_encode_composite_helper(composite, &self.manifest.naming, true);
        Ok(format!("{typedef}\n\n{encoder}"))
    }
}

#[cfg(test)]
mod tests {
    use super::{HelperSyntax, TypescriptPgBackend, type_parser_helper};
    use crate::backend_trait::CodegenBackend;
    use crate::backends::test_support::{id_param, params_for};
    use scythe_core::analyzer::{AnalyzedColumn, AnalyzedParam, AnalyzedQuery, GroupByConfig};
    use scythe_core::parser::QueryCommand;

    fn make_one_query(sql: &str) -> AnalyzedQuery {
        AnalyzedQuery::build(|aq| {
            aq.name = "GetUserById".to_string();
            aq.command = QueryCommand::One;
            aq.sql = sql.to_string();
            aq.columns = vec![AnalyzedColumn {
                name: "id".to_string(),
                neutral_type: "int32".to_string(),
                nullable: false,
                ..Default::default()
            }];
            aq.params = params_for(sql);
            aq.deprecated = None;
            aq.source_table = None;
            aq.composites = vec![];
            aq.enums = vec![];
            aq.optional_params = vec![];
            aq.group_by = None;
            aq.custom = vec![];
        })
    }

    fn make_one_query_with_snake_case_column() -> AnalyzedQuery {
        AnalyzedQuery::build(|q| {
            q.name = "GetSession".to_string();
            q.command = QueryCommand::One;
            q.sql = "SELECT id, user_id FROM sessions WHERE id = $1".to_string();
            q.columns = vec![
                AnalyzedColumn {
                    name: "id".to_string(),
                    neutral_type: "int32".to_string(),
                    nullable: false,
                    ..Default::default()
                },
                AnalyzedColumn {
                    name: "user_id".to_string(),
                    neutral_type: "int32".to_string(),
                    nullable: false,
                    ..Default::default()
                },
            ];
            q.params = vec![id_param()];
            q.deprecated = None;
            q.source_table = None;
            q.composites = vec![];
            q.enums = vec![];
            q.optional_params = vec![];
            q.group_by = None;
            q.custom = vec![];
        })
    }

    /// A jsonb predicate such as `attrs ? 'x'` is a nullable bool column: the TypeScript
    /// backends type it `boolean | null` and pass the driver's value through, so a NULL stays
    /// `null` instead of becoming `false`.
    #[test]
    fn test_nullable_bool_projection_is_boolean_or_null_and_is_not_decoded() {
        let query = AnalyzedQuery::build(|aq| {
            aq.name = "HasKey".to_string();
            aq.command = QueryCommand::One;
            aq.sql = "SELECT attrs ? 'x' AS hit FROM users WHERE id = $1".to_string();
            aq.columns = vec![AnalyzedColumn {
                name: "hit".to_string(),
                neutral_type: "bool".to_string(),
                nullable: true,
                ..Default::default()
            }];
            aq.params = vec![id_param()];
        });
        let backends: Vec<(&str, Box<dyn CodegenBackend>)> = vec![
            (
                "typescript-pg",
                Box::new(TypescriptPgBackend::new("postgresql").unwrap()),
            ),
            (
                "typescript-postgres",
                Box::new(crate::backends::typescript_postgres::TypescriptPostgresBackend::new("postgresql").unwrap()),
            ),
            (
                "typescript-kysely",
                Box::new(crate::backends::typescript_kysely::TypescriptKyselyBackend::new("postgresql").unwrap()),
            ),
        ];
        for (name, backend) in backends {
            let result = crate::generate_with_backend(&query, backend.as_ref()).unwrap();
            let row_struct = result.row_struct.as_deref().unwrap();
            let query_fn = result.query_fn.as_deref().unwrap();
            assert!(
                row_struct.contains("hit: boolean | null"),
                "{name}: expected `hit: boolean | null`; got:\n{row_struct}"
            );
            for text_decode in ["=== \"t\"", "=== 't'"] {
                assert!(
                    !query_fn.contains(text_decode),
                    "{name}: the driver's boolean must not be decoded from text; got:\n{query_fn}"
                );
            }
        }
    }

    /// This must fail before the fix: trusting `client.query<StructName>`'s
    /// generic is unsound once `field_case = "camelCase"` renames the
    /// declared fields -- node-postgres still returns snake_case keys.
    #[test]
    fn test_one_query_fn_remaps_fields_under_camel_case() {
        let mut backend = TypescriptPgBackend::new("postgresql").unwrap();
        backend
            .apply_options(&std::collections::HashMap::from([(
                "field_case".to_string(),
                "camelCase".to_string(),
            )]))
            .unwrap();
        let query = make_one_query_with_snake_case_column();
        let result = crate::generate_with_backend(&query, &backend).unwrap();
        let query_fn = result.query_fn.as_deref().unwrap();

        assert!(
            query_fn.contains("client.query<Record<string, unknown>>("),
            "must not trust the StructName generic; got:\n{query_fn}"
        );
        assert!(
            query_fn.contains("userId: row.user_id as number,"),
            "must remap the declared camelCase field from the driver's raw key, cast to its \
             declared type -- row is typed Record<string, unknown>, so row.user_id is `unknown` \
             and an uncast assignment to a number field fails tsc; got:\n{query_fn}"
        );
    }

    #[test]
    fn test_many_query_fn_remaps_fields_under_camel_case() {
        let mut backend = TypescriptPgBackend::new("postgresql").unwrap();
        backend
            .apply_options(&std::collections::HashMap::from([(
                "field_case".to_string(),
                "camelCase".to_string(),
            )]))
            .unwrap();
        let mut query = make_one_query_with_snake_case_column();
        query.command = QueryCommand::Many;
        let result = crate::generate_with_backend(&query, &backend).unwrap();
        let query_fn = result.query_fn.as_deref().unwrap();

        assert!(
            query_fn.contains("client.query<Record<string, unknown>>("),
            "must not trust the StructName generic; got:\n{query_fn}"
        );
        assert!(
            query_fn.contains("return rows.map((row) => ({"),
            "must map each row; got:\n{query_fn}"
        );
        assert!(
            query_fn.contains("userId: row.user_id as number,"),
            "must remap the declared camelCase field from the driver's raw key, cast to its \
             declared type -- row is typed Record<string, unknown>, so row.user_id is `unknown` \
             and an uncast assignment to a number field fails tsc; got:\n{query_fn}"
        );
    }

    #[test]
    fn test_one_query_fn_keeps_the_typed_generic_under_the_default_snake_case() {
        let backend = TypescriptPgBackend::new("postgresql").unwrap();
        let query = make_one_query_with_snake_case_column();
        let result = crate::generate_with_backend(&query, &backend).unwrap();
        let query_fn = result.query_fn.as_deref().unwrap();

        assert!(
            query_fn.contains("client.query<GetSessionRow>("),
            "default field_case must keep the original typed generic unchanged; got:\n{query_fn}"
        );
        assert!(
            !query_fn.contains("Record<string, unknown>"),
            "must not switch to the remap path under the default; got:\n{query_fn}"
        );
    }

    /// node-postgres passes the SQL text through as a plain template
    /// literal (parameters are bound separately via the array argument), but
    /// a literal backtick in the user's SQL would still terminate that
    /// literal early and corrupt the generated file.
    #[test]
    fn test_query_fn_escapes_user_backtick_in_sql() {
        let backend = TypescriptPgBackend::new("postgresql").unwrap();
        let query = make_one_query("SELECT id FROM users WHERE name = `oops`");
        let result = crate::generate_with_backend(&query, &backend).unwrap();
        let query_fn = result.query_fn.as_deref().unwrap();

        assert!(
            query_fn.contains(r"WHERE name = \`oops\`"),
            "user backtick must be escaped; got:\n{query_fn}"
        );
    }

    /// A literal `${` in the user's SQL must not become a live JS
    /// interpolation of an undeclared identifier.
    #[test]
    fn test_query_fn_escapes_user_dollar_brace_in_sql() {
        let backend = TypescriptPgBackend::new("postgresql").unwrap();
        let query = make_one_query("SELECT id FROM users WHERE name = 'literal ${evil}'");
        let result = crate::generate_with_backend(&query, &backend).unwrap();
        let query_fn = result.query_fn.as_deref().unwrap();

        assert!(
            query_fn.contains(r"'literal \${evil}'"),
            "user's literal ${{}} must be escaped; got:\n{query_fn}"
        );
    }

    /// A literal backslash in the user's SQL must be doubled so it stays a
    /// single literal backslash in the generated JS template literal.
    #[test]
    fn test_query_fn_escapes_user_backslash_in_sql() {
        let backend = TypescriptPgBackend::new("postgresql").unwrap();
        let query = make_one_query(r"SELECT id FROM users WHERE name = E'a\\b'");
        let result = crate::generate_with_backend(&query, &backend).unwrap();
        let query_fn = result.query_fn.as_deref().unwrap();

        assert!(
            query_fn.contains(r"E'a\\\\b'"),
            "user backslash must be doubled; got:\n{query_fn}"
        );
    }

    fn discriminated_join_columns() -> Vec<crate::backend_trait::ResolvedColumn> {
        use crate::backend_trait::ResolvedColumn;
        vec![
            ResolvedColumn {
                name: "id".to_string(),
                field_name: "id".to_string(),
                lang_type: "number".to_string(),
                full_type: "number".to_string(),
                neutral_type: "int32".to_string(),
                sql_type: "int4".to_string(),
                nullable: false,
                join_group: None,
                nullable_before_join: false,
            },
            ResolvedColumn {
                name: "total".to_string(),
                field_name: "total".to_string(),
                lang_type: "string".to_string(),
                full_type: "string | null".to_string(),
                neutral_type: "decimal".to_string(),
                sql_type: "numeric".to_string(),
                nullable: true,
                join_group: Some("o".to_string()),
                nullable_before_join: false,
            },
        ]
    }

    /// Before the fix, `row_type = "zod"` returned before the
    /// `outer_join_unions` branch was ever reached, silently discarding the
    /// discriminated union.
    #[test]
    fn test_zod_row_type_combined_with_outer_join_unions_emits_a_real_union_schema() {
        let mut backend = TypescriptPgBackend::new("postgresql").unwrap();
        backend
            .apply_options(&std::collections::HashMap::from([
                ("row_type".to_string(), "zod".to_string()),
                ("outer_join_unions".to_string(), "true".to_string()),
            ]))
            .unwrap();

        let row_struct = backend
            .generate_row_struct("GetUserOrders", &discriminated_join_columns())
            .unwrap();

        assert!(
            row_struct.contains(".and(z.union(["),
            "must emit a real discriminated union; got:\n{row_struct}"
        );
    }

    /// Zod without `outer_join_unions` must be byte-identical to the flat
    /// schema — no regression from adding union support.
    #[test]
    fn test_zod_row_type_without_outer_join_unions_is_unchanged() {
        let mut backend = TypescriptPgBackend::new("postgresql").unwrap();
        backend
            .apply_options(&std::collections::HashMap::from([(
                "row_type".to_string(),
                "zod".to_string(),
            )]))
            .unwrap();

        let row_struct = backend
            .generate_row_struct("GetUserOrders", &discriminated_join_columns())
            .unwrap();

        assert_eq!(
            row_struct,
            crate::backends::typescript_common::generate_zod_row_struct(
                "GetUserOrdersRow",
                "GetUserOrders",
                &discriminated_join_columns()
            )
        );
    }

    fn make_one_query_with_outer_join() -> AnalyzedQuery {
        AnalyzedQuery::build(|q| {
            q.name = "GetUserOrder".to_string();
            q.command = QueryCommand::One;
            q.sql = "SELECT u.id, o.total, o.notes FROM users u LEFT JOIN orders o ON u.id = o.user_id".to_string();
            q.columns = vec![
                AnalyzedColumn {
                    name: "id".to_string(),
                    neutral_type: "int32".to_string(),
                    nullable: false,
                    ..Default::default()
                },
                // NOT NULL in the schema, so it discriminates the join.
                AnalyzedColumn {
                    name: "order_total".to_string(),
                    neutral_type: "decimal".to_string(),
                    nullable: true,
                    join_group: Some("o".to_string()),
                    nullable_before_join: false,
                    ..Default::default()
                },
                // Independently nullable, so it says nothing about the join.
                AnalyzedColumn {
                    name: "order_notes".to_string(),
                    neutral_type: "string".to_string(),
                    nullable: true,
                    join_group: Some("o".to_string()),
                    nullable_before_join: true,
                    ..Default::default()
                },
            ];
            q.params = vec![];
            q.deprecated = None;
            q.source_table = None;
            q.composites = vec![];
            q.enums = vec![];
            q.optional_params = vec![];
            q.group_by = None;
            q.custom = vec![];
        })
    }

    /// This must fail before the fix: the remap cast every field to
    /// `col.full_type`, but the union's matched variant declares a join
    /// discriminant as `lang_type` and the unmatched one declares it `null`.
    /// `string | null` is assignable to neither, so `field_case =
    /// "camelCase"` and `outer_join_unions = true` — both accepted by the
    /// same `apply_options` allowlist, with no mutual exclusion — produced a
    /// row object that does not type-check (TS2322).
    #[test]
    fn test_camel_case_combined_with_outer_join_unions_type_checks() {
        let mut backend = TypescriptPgBackend::new("postgresql").unwrap();
        backend
            .apply_options(&std::collections::HashMap::from([
                ("field_case".to_string(), "camelCase".to_string()),
                ("outer_join_unions".to_string(), "true".to_string()),
            ]))
            .unwrap();

        let result = crate::generate_with_backend(&make_one_query_with_outer_join(), &backend).unwrap();
        let row_struct = result.row_struct.as_deref().unwrap();
        let query_fn = result.query_fn.as_deref().unwrap();

        // The matched variant of the union, spelled with the renamed fields.
        assert!(
            row_struct.contains("orderTotal: string; orderNotes: string | null"),
            "the matched variant declares the discriminant non-null; got:\n{row_struct}"
        );
        assert!(
            query_fn.contains("orderTotal: row.order_total as string,"),
            "the remap must cast the discriminant to the matched variant's type; got:\n{query_fn}"
        );
        assert!(
            query_fn.contains("orderNotes: row.order_notes as string | null,"),
            "a column that was already nullable keeps its full_type cast; got:\n{query_fn}"
        );
    }

    /// The narrowing above is specific to the union shape: with
    /// `outer_join_unions` off the row is a flat interface declaring
    /// `string | null`, so the remap must keep casting to `full_type`.
    #[test]
    fn test_camel_case_without_outer_join_unions_keeps_the_full_type_cast() {
        let mut backend = TypescriptPgBackend::new("postgresql").unwrap();
        backend
            .apply_options(&std::collections::HashMap::from([(
                "field_case".to_string(),
                "camelCase".to_string(),
            )]))
            .unwrap();

        let result = crate::generate_with_backend(&make_one_query_with_outer_join(), &backend).unwrap();
        let query_fn = result.query_fn.as_deref().unwrap();

        assert!(
            query_fn.contains("orderTotal: row.order_total as string | null,"),
            "flat rows declare the column nullable, so the cast stays nullable; got:\n{query_fn}"
        );
    }

    fn make_grouped_query() -> AnalyzedQuery {
        let parent_cols = vec![
            AnalyzedColumn {
                name: "id".to_string(),
                neutral_type: "int32".to_string(),
                nullable: false,
                ..Default::default()
            },
            AnalyzedColumn {
                name: "name".to_string(),
                neutral_type: "string".to_string(),
                nullable: false,
                ..Default::default()
            },
            AnalyzedColumn {
                name: "email".to_string(),
                neutral_type: "string".to_string(),
                nullable: false,
                ..Default::default()
            },
        ];
        let child_cols = vec![
            AnalyzedColumn {
                name: "order_id".to_string(),
                neutral_type: "int32".to_string(),
                nullable: false,
                ..Default::default()
            },
            AnalyzedColumn {
                name: "total".to_string(),
                neutral_type: "decimal".to_string(),
                nullable: true,
                ..Default::default()
            },
            AnalyzedColumn {
                name: "order_date".to_string(),
                neutral_type: "datetime".to_string(),
                nullable: false,
                ..Default::default()
            },
        ];
        let all_cols = [parent_cols.clone(), child_cols.clone()].concat();
        AnalyzedQuery::build(|aq| {
            aq.name = "GetUsersWithOrders".to_string();
            aq.command = QueryCommand::Grouped;
            aq.sql = "SELECT u.id, u.name, u.email, o.id AS order_id, o.total, o.created_at AS order_date\nFROM users u\nJOIN orders o ON o.user_id = u.id".to_string();
            aq.columns = all_cols;
            aq.params = vec![];
            aq.deprecated = None;
            aq.source_table = None;
            aq.composites = vec![];
            aq.enums = vec![];
            aq.optional_params = vec![];
            aq.group_by = Some(GroupByConfig {
                table: "users".to_string(),
                key_column: "id".to_string(),
                parent_columns: parent_cols,
                child_columns: child_cols,
            });
            aq.custom = vec![];
        })
    }

    #[test]
    fn test_grouped_typescript_pg_structs() {
        let backend = TypescriptPgBackend::new("postgresql").unwrap();
        let query = make_grouped_query();
        let result = crate::generate_with_backend(&query, &backend).unwrap();
        let row_struct = result.row_struct.as_deref().unwrap();

        assert!(
            row_struct.contains("interface GetUsersWithOrdersChildRow"),
            "missing child; got:\n{row_struct}"
        );
        assert!(
            row_struct.contains("order_id: number"),
            "child missing order_id; got:\n{row_struct}"
        );
        assert!(
            row_struct.contains("interface GetUsersWithOrdersRow"),
            "missing parent; got:\n{row_struct}"
        );
        assert!(
            row_struct.contains("id: number"),
            "parent missing id; got:\n{row_struct}"
        );
        assert!(
            row_struct.contains("children: GetUsersWithOrdersChildRow[]"),
            "missing children; got:\n{row_struct}"
        );
        let child_pos = row_struct.find("GetUsersWithOrdersChildRow").unwrap();
        let parent_pos = row_struct.find("interface GetUsersWithOrdersRow").unwrap();
        assert!(child_pos < parent_pos, "child must precede parent");
        assert!(result.model_struct.is_none(), "grouped must not produce model_struct");
    }

    #[test]
    fn test_grouped_typescript_pg_query_fn() {
        let backend = TypescriptPgBackend::new("postgresql").unwrap();
        let query = make_grouped_query();
        let result = crate::generate_with_backend(&query, &backend).unwrap();
        let query_fn = result.query_fn.as_deref().unwrap();

        assert!(
            query_fn.contains("getUsersWithOrders"),
            "missing fn name; got:\n{query_fn}"
        );
        assert!(
            query_fn.contains("Promise<GetUsersWithOrdersRow[]>"),
            "wrong return type; got:\n{query_fn}"
        );
        assert!(
            query_fn.contains("client.query("),
            "must use client.query; got:\n{query_fn}"
        );
        assert!(
            query_fn.contains("new Map<unknown, GetUsersWithOrdersRow>()"),
            "must use Map; got:\n{query_fn}"
        );
        assert!(
            query_fn.contains("parent.children.push"),
            "must fold children; got:\n{query_fn}"
        );
        assert!(
            query_fn.contains("return result"),
            "must return result; got:\n{query_fn}"
        );
    }

    #[test]
    fn test_structs_only_suppresses_query_fn_and_driver_import() {
        let mut backend = TypescriptPgBackend::new("postgresql").unwrap();
        backend
            .apply_options(&std::collections::HashMap::from([(
                "structs_only".to_string(),
                "true".to_string(),
            )]))
            .unwrap();

        let query = make_one_query("SELECT id FROM users WHERE id = $1");
        let result = crate::generate_with_backend(&query, &backend).unwrap();

        assert_eq!(
            result.query_fn.as_deref(),
            Some(""),
            "structs_only must suppress the query function"
        );
        assert!(
            result
                .row_struct
                .as_deref()
                .unwrap()
                .contains("interface GetUserByIdRow"),
            "row struct must still be emitted"
        );

        let header = backend.file_header();
        assert!(
            !header.contains("pg"),
            "the unused pg driver import must be dropped; got:\n{header}"
        );
    }

    #[test]
    fn test_structs_only_unset_leaves_query_fn_present() {
        let backend = TypescriptPgBackend::new("postgresql").unwrap();
        let query = make_one_query("SELECT id FROM users WHERE id = $1");
        let result = crate::generate_with_backend(&query, &backend).unwrap();

        assert!(
            !result.query_fn.as_deref().unwrap().is_empty(),
            "without structs_only the query function must still be generated"
        );
        assert!(
            backend
                .file_header()
                .contains("import type { PoolClient } from \"pg\";")
        );
    }

    #[test]
    fn test_structs_only_rejects_invalid_value() {
        let mut backend = TypescriptPgBackend::new("postgresql").unwrap();
        let result = backend.apply_options(&std::collections::HashMap::from([(
            "structs_only".to_string(),
            "maybe".to_string(),
        )]));
        assert!(result.is_err(), "expected 'maybe' to be rejected");
    }

    #[test]
    fn test_structs_only_combined_with_zod_row_type_keeps_zod_import_and_schema() {
        let mut backend = TypescriptPgBackend::new("postgresql").unwrap();
        backend
            .apply_options(&std::collections::HashMap::from([
                ("structs_only".to_string(), "true".to_string()),
                ("row_type".to_string(), "zod".to_string()),
            ]))
            .unwrap();

        let query = make_one_query("SELECT id FROM users WHERE id = $1");
        let result = crate::generate_with_backend(&query, &backend).unwrap();

        assert_eq!(result.query_fn.as_deref(), Some(""));
        assert!(
            result.row_struct.as_deref().unwrap().contains("z.object({"),
            "zod schema must still be emitted"
        );

        let header = backend.file_header();
        assert!(header.contains("import { z } from \"zod\";"), "got:\n{header}");
        assert!(!header.contains("pg"), "got:\n{header}");
    }

    fn make_batch_query(name: &str, sql: &str, params: Vec<AnalyzedParam>) -> AnalyzedQuery {
        AnalyzedQuery::build(|aq| {
            aq.name = name.to_string();
            aq.command = QueryCommand::Batch;
            aq.sql = sql.to_string();
            aq.columns = vec![];
            aq.params = params;
            aq.deprecated = None;
            aq.source_table = None;
            aq.composites = vec![];
            aq.enums = vec![];
            aq.optional_params = vec![];
            aq.group_by = None;
            aq.custom = vec![];
        })
    }

    /// Regression test: `write_fn_sig`'s wrapped (>80 char) branch used to
    /// discard the `params_inline`/`sig_params` it was given and rebuild the
    /// signature from the outer per-column `params` slice instead. For a
    /// `:batch` function that slice is wrong -- the actual signature takes
    /// `items: XBatchParams[]`, not the raw columns -- so the emitted
    /// function declared parameters that didn't match its body (which
    /// references `items`). This must fail if that fallback is reinstated.
    #[test]
    fn test_batch_signature_wrap_declares_items_not_raw_columns() {
        let backend = TypescriptPgBackend::new("postgresql").unwrap();
        let query = make_batch_query(
            "CreateUserAccountRecord",
            "INSERT INTO user_account_record (name, email) VALUES ($1, $2)",
            vec![
                AnalyzedParam {
                    name: "name".to_string(),
                    neutral_type: "string".to_string(),
                    nullable: false,
                    position: 1,
                    source_relation: None,
                    sql_type: None,
                },
                AnalyzedParam {
                    name: "email".to_string(),
                    neutral_type: "string".to_string(),
                    nullable: false,
                    position: 2,
                    source_relation: None,
                    sql_type: None,
                },
            ],
        );

        let result = crate::generate_with_backend(&query, &backend).unwrap();
        let query_fn = result.query_fn.as_deref().unwrap();

        assert!(
            query_fn.contains("\titems: CreateUserAccountRecordRowBatchParams[],"),
            "wrapped batch signature must declare items with the batch params type; got:\n{query_fn}"
        );
        assert!(
            !query_fn.contains("\tname: string,") && !query_fn.contains("\temail: string,"),
            "wrapped batch signature must not fall back to the raw per-column params; got:\n{query_fn}"
        );
        assert!(
            query_fn.contains("for (const item of items)"),
            "every identifier the body references (items) must be declared in the signature; got:\n{query_fn}"
        );
    }

    /// Guards the batch signature wrapper: the json param's resolved TS type
    /// must survive intact on the `items` line rather than being rebuilt from
    /// the flattened signature string. (The comma-splitting hazard itself is
    /// still covered for the backends whose json mapping contains a comma.)
    #[test]
    fn test_batch_signature_wrap_preserves_json_param_type_intact() {
        let backend = TypescriptPgBackend::new("postgresql").unwrap();
        let query = make_batch_query(
            "CreateUserAccountRecordPayload",
            "INSERT INTO user_account_record_payload (payload) VALUES ($1)",
            vec![AnalyzedParam {
                name: "payload".to_string(),
                neutral_type: "json".to_string(),
                nullable: false,
                position: 1,
                source_relation: None,
                sql_type: None,
            }],
        );

        let result = crate::generate_with_backend(&query, &backend).unwrap();
        let query_fn = result.query_fn.as_deref().unwrap();

        assert!(
            query_fn.contains("\titems: unknown[],"),
            "the json param's type must survive intact on the items line; got:\n{query_fn}"
        );
        assert!(
            query_fn.contains("JSON.stringify(item)"),
            "a json param must be stringified before binding (#301); got:\n{query_fn}"
        );
    }

    // -- javascript-pg (JSDoc emit mode, #81) --------------------------------

    fn js_backend() -> TypescriptPgBackend {
        TypescriptPgBackend::new_js("postgresql").unwrap()
    }

    fn query_with_nullable_and_non_nullable_columns(command: QueryCommand) -> AnalyzedQuery {
        AnalyzedQuery::build(|q| {
            q.name = "GetUserById".to_string();
            q.command = command;
            q.sql = "SELECT id, bio FROM users WHERE id = $1".to_string();
            q.columns = vec![
                AnalyzedColumn {
                    name: "id".to_string(),
                    neutral_type: "int32".to_string(),
                    nullable: false,
                    ..Default::default()
                },
                AnalyzedColumn {
                    name: "bio".to_string(),
                    neutral_type: "string".to_string(),
                    nullable: true,
                    ..Default::default()
                },
            ];
            q.params = vec![id_param()];
            q.deprecated = None;
            q.source_table = None;
            q.composites = vec![];
            q.enums = vec![];
            q.optional_params = vec![];
            q.group_by = None;
            q.custom = vec![];
        })
    }

    #[test]
    fn test_js_mode_name_is_javascript_pg() {
        assert_eq!(js_backend().name(), "javascript-pg");
    }

    #[test]
    fn test_js_mode_file_header_has_no_ts_only_imports() {
        let header = js_backend().file_header();
        assert_eq!(header, "");
    }

    /// The critical correctness rule for #81: a nullable column is a
    /// property that is always present and may hold `null` -- `{T | null}`
    /// -- never JSDoc's bracket-optional (`[name]`) or `?`-suffix syntax,
    /// which mean the property may be *absent*.
    fn resolved_columns_with_a_nullable_and_a_non_nullable_field() -> Vec<crate::backend_trait::ResolvedColumn> {
        use crate::backend_trait::ResolvedColumn;
        vec![
            ResolvedColumn {
                name: "id".to_string(),
                field_name: "id".to_string(),
                lang_type: "number".to_string(),
                full_type: "number".to_string(),
                neutral_type: "int32".to_string(),
                sql_type: "int4".to_string(),
                nullable: false,
                join_group: None,
                nullable_before_join: false,
            },
            ResolvedColumn {
                name: "bio".to_string(),
                field_name: "bio".to_string(),
                lang_type: "string".to_string(),
                full_type: "string | null".to_string(),
                neutral_type: "string".to_string(),
                sql_type: "text".to_string(),
                nullable: true,
                join_group: None,
                nullable_before_join: false,
            },
        ]
    }

    #[test]
    fn test_js_mode_row_struct_emits_nullable_column_as_type_or_null() {
        let backend = js_backend();
        let row_struct = backend
            .generate_row_struct(
                "GetUserById",
                &resolved_columns_with_a_nullable_and_a_non_nullable_field(),
            )
            .unwrap();

        assert!(
            row_struct.contains(" * @property {string | null} bio"),
            "nullable column must be `{{T | null}}`, never optional; got:\n{row_struct}"
        );
        assert!(
            row_struct.contains(" * @property {number} id"),
            "non-nullable column keeps its bare type; got:\n{row_struct}"
        );
        assert!(
            !row_struct.contains("[bio]"),
            "must never use bracket-optional syntax: {row_struct}"
        );
        assert!(
            !row_struct.contains("bio?"),
            "must never use `?`-suffix optional syntax: {row_struct}"
        );
    }

    #[test]
    fn test_js_mode_one_query_fn_is_plain_js_with_jsdoc_types() {
        let backend = js_backend();
        let query = query_with_nullable_and_non_nullable_columns(QueryCommand::One);
        let result = crate::generate_with_backend(&query, &backend).unwrap();
        let query_fn = result.query_fn.as_deref().unwrap();

        assert!(
            query_fn.contains("@param {Pick<import(\"pg\").PoolClient, \"query\">} client"),
            "got:\n{query_fn}"
        );
        assert!(query_fn.contains("@param {number} id"), "got:\n{query_fn}");
        assert!(
            query_fn.contains("@returns {Promise<GetUserByIdRow>}"),
            "`:one` must not be nullable; got:\n{query_fn}"
        );
        assert!(
            query_fn.contains("export async function getUserById(client, id) {"),
            "signature line must have no type annotations; got:\n{query_fn}"
        );
        assert!(
            !query_fn.contains("client.query<"),
            "must not use a TS generic type argument; got:\n{query_fn}"
        );
        assert!(
            !query_fn.contains(" as "),
            "must not use a TS `as` assertion; got:\n{query_fn}"
        );
        assert!(
            query_fn.contains(
                "const { rows } = await client.query(\n\t\t`SELECT id, bio FROM users WHERE id = $1`,\n\t\t[id],\n\t);"
            ),
            "got:\n{query_fn}"
        );
        assert!(
            query_fn.contains(
                "const row = rows[0];\n\tif (row === undefined) {\n\t\tthrow new Error(\"no row found for query: GetUserById\");\n\t}\n\treturn row;"
            ),
            "`:one` must throw on a missing row, not return null; got:\n{query_fn}"
        );
        assert!(
            !query_fn.contains("?? null"),
            "`:one` must not return null; got:\n{query_fn}"
        );
    }

    #[test]
    fn test_js_mode_many_query_fn_returns_promise_array() {
        let backend = js_backend();
        let query = query_with_nullable_and_non_nullable_columns(QueryCommand::Many);
        let result = crate::generate_with_backend(&query, &backend).unwrap();
        let query_fn = result.query_fn.as_deref().unwrap();

        assert!(
            query_fn.contains("@returns {Promise<GetUserByIdRow[]>}"),
            "got:\n{query_fn}"
        );
        assert!(
            query_fn.contains("export async function getUserById(client, id) {"),
            "got:\n{query_fn}"
        );
        assert!(query_fn.contains("return rows;"), "got:\n{query_fn}");
        assert!(
            !query_fn.contains(" as "),
            "must not use a TS `as` assertion; got:\n{query_fn}"
        );
    }

    #[test]
    fn test_js_mode_exec_query_fn_returns_promise_void() {
        let backend = js_backend();
        let mut query = query_with_nullable_and_non_nullable_columns(QueryCommand::Exec);
        query.sql = "UPDATE users SET bio = $1 WHERE id = $2".to_string();
        query.params = vec![
            AnalyzedParam {
                name: "bio".to_string(),
                neutral_type: "string".to_string(),
                nullable: true,
                position: 1,
                source_relation: None,
                sql_type: None,
            },
            AnalyzedParam {
                name: "id".to_string(),
                neutral_type: "int32".to_string(),
                nullable: false,
                position: 2,
                source_relation: None,
                sql_type: None,
            },
        ];
        let result = crate::generate_with_backend(&query, &backend).unwrap();
        let query_fn = result.query_fn.as_deref().unwrap();

        assert!(query_fn.contains("@returns {Promise<void>}"), "got:\n{query_fn}");
        assert!(
            query_fn.contains("export async function getUserById(client, bio, id) {"),
            "got:\n{query_fn}"
        );
        assert!(
            !query_fn.contains("return "),
            "an :exec function returns nothing; got:\n{query_fn}"
        );
    }

    #[test]
    fn test_js_mode_exec_result_query_fn_returns_row_count() {
        let backend = js_backend();
        let mut query = query_with_nullable_and_non_nullable_columns(QueryCommand::ExecResult);
        query.sql = "DELETE FROM users WHERE id = $1".to_string();
        query.params = vec![id_param()];
        let result = crate::generate_with_backend(&query, &backend).unwrap();
        let query_fn = result.query_fn.as_deref().unwrap();

        assert!(query_fn.contains("@returns {Promise<number>}"), "got:\n{query_fn}");
        assert!(query_fn.contains("return result.rowCount ?? 0;"), "got:\n{query_fn}");
    }

    #[test]
    fn test_js_mode_grouped_typedef_and_query_fn_have_no_ts_generics() {
        let backend = js_backend();
        let query = make_grouped_query();
        let result = crate::generate_with_backend(&query, &backend).unwrap();
        let row_struct = result.row_struct.as_deref().unwrap();
        let query_fn = result.query_fn.as_deref().unwrap();

        assert!(
            row_struct.contains("@typedef {object} GetUsersWithOrdersChildRow"),
            "got:\n{row_struct}"
        );
        assert!(
            row_struct.contains("@typedef {object} GetUsersWithOrdersRow"),
            "got:\n{row_struct}"
        );
        assert!(
            row_struct.contains("@property {GetUsersWithOrdersChildRow[]} children"),
            "got:\n{row_struct}"
        );
        assert!(
            query_fn.contains("const result = [];"),
            "must not carry a `: Type[]` annotation; got:\n{query_fn}"
        );
        assert!(
            query_fn.contains("const index = new Map();"),
            "must not carry a `<unknown, Type>` generic; got:\n{query_fn}"
        );
        assert!(
            !query_fn.contains(" as "),
            "must not use a TS `as` assertion; got:\n{query_fn}"
        );
    }

    #[test]
    fn test_js_mode_rejects_zod_row_type() {
        let mut backend = js_backend();
        let err = backend
            .apply_options(&std::collections::HashMap::from([(
                "row_type".to_string(),
                "zod".to_string(),
            )]))
            .expect_err("javascript-pg must reject row_type = zod");
        assert!(err.to_string().contains("javascript-pg"), "{err}");
    }

    #[test]
    fn test_js_mode_rejects_outer_join_unions() {
        let mut backend = js_backend();
        let err = backend
            .apply_options(&std::collections::HashMap::from([(
                "outer_join_unions".to_string(),
                "true".to_string(),
            )]))
            .expect_err("javascript-pg must reject outer_join_unions");
        assert!(err.to_string().contains("javascript-pg"), "{err}");
    }

    #[test]
    fn test_js_mode_rejects_camel_case_field_case() {
        let mut backend = js_backend();
        let err = backend
            .apply_options(&std::collections::HashMap::from([(
                "field_case".to_string(),
                "camelCase".to_string(),
            )]))
            .expect_err("javascript-pg must reject field_case = camelCase");
        assert!(err.to_string().contains("javascript-pg"), "{err}");
    }

    #[test]
    fn test_js_mode_batch_fn_uses_jsdoc_typedef_not_interface() {
        let backend = js_backend();
        let query = make_batch_query(
            "CreateUserAccountRecord",
            "INSERT INTO user_account_record (name, email) VALUES ($1, $2)",
            vec![
                AnalyzedParam {
                    name: "name".to_string(),
                    neutral_type: "string".to_string(),
                    nullable: false,
                    position: 1,
                    source_relation: None,
                    sql_type: None,
                },
                AnalyzedParam {
                    name: "email".to_string(),
                    neutral_type: "string".to_string(),
                    nullable: false,
                    position: 2,
                    source_relation: None,
                    sql_type: None,
                },
            ],
        );
        let result = crate::generate_with_backend(&query, &backend).unwrap();
        let query_fn = result.query_fn.as_deref().unwrap();

        assert!(
            query_fn.contains("@typedef {object} CreateUserAccountRecordRowBatchParams"),
            "got:\n{query_fn}"
        );
        assert!(!query_fn.contains("export interface"), "got:\n{query_fn}");
        assert!(
            query_fn.contains("export async function createUserAccountRecordBatch(client, items) {"),
            "got:\n{query_fn}"
        );
    }

    fn probe_query(column_neutral: &str) -> AnalyzedQuery {
        AnalyzedQuery::build(|q| {
            q.name = "Probe".to_string();
            q.command = QueryCommand::One;
            q.sql = "SELECT value FROM t".to_string();
            q.columns = vec![AnalyzedColumn {
                name: "value".to_string(),
                neutral_type: column_neutral.to_string(),
                nullable: false,
                ..Default::default()
            }];
            q.params = vec![];
            q.deprecated = None;
            q.source_table = None;
            q.composites = vec![];
            q.enums = vec![];
            q.optional_params = vec![];
            q.group_by = None;
            q.custom = vec![];
        })
    }

    fn backend_with(options: &[(&str, &str)]) -> TypescriptPgBackend {
        let mut backend = TypescriptPgBackend::new("postgresql").unwrap();
        let options: std::collections::HashMap<String, String> = options
            .iter()
            .map(|(key, value)| ((*key).to_string(), (*value).to_string()))
            .collect();
        backend.apply_options(&options).unwrap();
        backend
    }

    /// #293: node-postgres returns int8 as a string by default.
    #[test]
    fn test_int64_maps_to_string_by_default() {
        let backend = TypescriptPgBackend::new("postgresql").unwrap();
        let result = crate::generate_with_backend(&probe_query("int64"), &backend).unwrap();
        let row = result.row_struct.as_deref().unwrap();
        assert!(row.contains("value: string;"), "got:\n{row}");

        let result = crate::generate_with_backend(&probe_query("array<int64>"), &backend).unwrap();
        let row = result.row_struct.as_deref().unwrap();
        assert!(row.contains("value: Array<string>;"), "got:\n{row}");
    }

    /// A function only reads its arguments, so an array parameter is a
    /// `ReadonlyArray` (a `readonly string[]` is not assignable to `Array`).
    /// The value reaches the driver unchanged, and a row field stays `Array`.
    #[test]
    fn test_array_parameters_are_readonly_arrays_and_row_fields_are_not() {
        let backend = TypescriptPgBackend::new("postgresql").unwrap();
        let mut query = probe_query("array<string>");
        query.sql = "SELECT value FROM t WHERE tag = ANY($1::text[]) AND other = ANY($2::text[])".to_string();
        query.params = vec![
            AnalyzedParam {
                name: "tags".to_string(),
                neutral_type: "array<string>".to_string(),
                nullable: false,
                position: 1,
                source_relation: None,
                sql_type: None,
            },
            AnalyzedParam {
                name: "others".to_string(),
                neutral_type: "array<nullable<string>>".to_string(),
                nullable: true,
                position: 2,
                source_relation: None,
                sql_type: None,
            },
        ];

        let result = crate::generate_with_backend(&query, &backend).unwrap();

        let query_fn = result.query_fn.as_deref().unwrap();
        assert!(query_fn.contains("tags: ReadonlyArray<string>"), "got:\n{query_fn}");
        assert!(
            query_fn.contains("others: ReadonlyArray<string | null> | null"),
            "got:\n{query_fn}"
        );
        assert!(query_fn.contains("[tags, others]"), "got:\n{query_fn}");
        assert!(!query_fn.contains(" Array<"), "got:\n{query_fn}");
        let row = result.row_struct.as_deref().unwrap();
        assert!(row.contains("value: Array<string>;"), "got:\n{row}");
    }

    /// A `@json` parameter is serialised, not passed as an array, so the
    /// user-written type inside it is left as written.
    #[test]
    fn test_json_parameter_type_is_not_made_readonly() {
        let backend = TypescriptPgBackend::new("postgresql").unwrap();
        let mut query = probe_query("int32");
        query.sql = "SELECT value FROM t WHERE payload = $1".to_string();
        query.params = vec![AnalyzedParam {
            name: "payload".to_string(),
            neutral_type: "json_typed<Array<Item>>".to_string(),
            nullable: false,
            position: 1,
            source_relation: None,
            sql_type: None,
        }];

        let result = crate::generate_with_backend(&query, &backend).unwrap();

        let query_fn = result.query_fn.as_deref().unwrap();
        assert!(query_fn.contains("payload: Array<Item>"), "got:\n{query_fn}");
    }

    #[test]
    fn test_bigint_option_number_restores_number_mapping() {
        let backend = backend_with(&[("bigint", "number")]);
        let result = crate::generate_with_backend(&probe_query("int64"), &backend).unwrap();
        let row = result.row_struct.as_deref().unwrap();
        assert!(row.contains("value: number;"), "got:\n{row}");
    }

    // The exact helper emitted for `bigint = "bigint"` in a `.ts` module.
    const TS_BIGINT_PARSER_HELPER: &str = r#"/** The subset of `pg`'s `types` registry that `registerScytheTypeParsers` installs parsers on. */
export interface ScytheTypeParsers {
	setTypeParser(oid: number, parseFn: (value: string) => unknown): void;
}

/**
 * Install the parsers that turn PostgreSQL `int8` and `int8[]` values into `bigint`.
 * node-postgres returns both as strings by default, so the `bigint` setting this module
 * was generated with only holds once these parsers are registered.
 *
 * Call it once at startup, before the first query, with the registry to change:
 * `import { types } from "pg"; registerScytheTypeParsers(types);`. `pg`'s own `types` is
 * process-global, so that changes how every consumer of `pg` parses int8. Importing this
 * module never registers anything.
 */
export function registerScytheTypeParsers(parsers: ScytheTypeParsers): void {
	parsers.setTypeParser(20, (value: string) => BigInt(value));
	parsers.setTypeParser(1016, (value: string) => {
		const stack: unknown[][] = [];
		let result: unknown[] = [];
		for (const token of value.match(/[{}]|[^{},]+/g) ?? []) {
			if (token === "{") {
				const list: unknown[] = [];
				stack[stack.length - 1]?.push(list);
				stack.push(list);
			} else if (token === "}") {
				result = stack.pop() ?? result;
			} else {
				stack[stack.length - 1]?.push(token === "NULL" ? null : BigInt(token));
			}
		}
		return result;
	});
}"#;

    // The exact helper emitted for `bigint = "bigint"` in a `.js` module.
    const JS_BIGINT_PARSER_HELPER: &str = r#"/**
 * The subset of `pg`'s `types` registry that `registerScytheTypeParsers` installs parsers on.
 * @typedef {{ setTypeParser(oid: number, parseFn: (value: string) => unknown): void }} ScytheTypeParsers
 */

/**
 * Install the parsers that turn PostgreSQL `int8` and `int8[]` values into `bigint`.
 * node-postgres returns both as strings by default, so the `bigint` setting this module
 * was generated with only holds once these parsers are registered.
 *
 * Call it once at startup, before the first query, with the registry to change:
 * `import { types } from "pg"; registerScytheTypeParsers(types);`. `pg`'s own `types` is
 * process-global, so that changes how every consumer of `pg` parses int8. Importing this
 * module never registers anything.
 * @param {ScytheTypeParsers} parsers The registry to install the parsers on.
 * @returns {void}
 */
export function registerScytheTypeParsers(parsers) {
	parsers.setTypeParser(20, (value) => BigInt(value));
	parsers.setTypeParser(1016, (value) => {
		/** @type {unknown[][]} */
		const stack = [];
		/** @type {unknown[]} */
		let result = [];
		for (const token of value.match(/[{}]|[^{},]+/g) ?? []) {
			if (token === "{") {
				/** @type {unknown[]} */
				const list = [];
				stack[stack.length - 1]?.push(list);
				stack.push(list);
			} else if (token === "}") {
				result = stack.pop() ?? result;
			} else {
				stack[stack.length - 1]?.push(token === "NULL" ? null : BigInt(token));
			}
		}
		return result;
	});
}"#;

    fn support_def_names(code: &crate::GeneratedCode) -> Vec<&str> {
        code.support_defs.iter().map(|def| def.name.as_str()).collect()
    }

    // #311: the parsers are installed by an exported helper the caller invokes, never as a
    // side effect of importing the generated module.
    #[test]
    fn test_bigint_option_bigint_emits_an_explicit_parser_helper() {
        let backend = backend_with(&[("bigint", "bigint")]);
        let result = crate::generate_with_backend(&probe_query("int64"), &backend).unwrap();
        assert!(
            result.row_struct.as_deref().unwrap().contains("value: bigint;"),
            "got:\n{:?}",
            result.row_struct
        );
        assert_eq!(support_def_names(&result), ["registerScytheTypeParsers"]);

        assert_eq!(result.support_defs[0].code, TS_BIGINT_PARSER_HELPER);
    }

    #[test]
    fn test_bigint_option_bigint_no_longer_touches_the_file_header() {
        let backend = backend_with(&[("bigint", "bigint")]);
        let result = crate::generate_with_backend(&probe_query("int64"), &backend).unwrap();
        let header = backend.file_header_for_results(&[result]);
        assert_eq!(header, backend.file_header());
        assert!(!header.contains("setTypeParser"), "got:\n{header}");
        assert!(!header.contains("import { types }"), "got:\n{header}");
    }

    // #326: `bigint = "number"` only retyped the column before, so the declared `number` was
    // a string at runtime.
    #[test]
    fn test_bigint_option_number_emits_a_number_parser_helper() {
        let backend = backend_with(&[("bigint", "number")]);
        let result = crate::generate_with_backend(&probe_query("int64"), &backend).unwrap();
        assert_eq!(support_def_names(&result), ["registerScytheTypeParsers"]);

        let helper = &result.support_defs[0].code;
        assert!(
            helper.contains("\tparsers.setTypeParser(20, (value: string) => Number(value));"),
            "got:\n{helper}"
        );
        assert!(
            helper.contains("token === \"NULL\" ? null : Number(token)"),
            "got:\n{helper}"
        );
        assert!(helper.contains("into `number`"), "got:\n{helper}");
    }

    // A value of the emitted `int8[]` parser's result: an element or a nested array.
    #[derive(Debug, PartialEq)]
    enum Parsed {
        Null,
        Number(i64),
        List(Vec<Parsed>),
    }

    // The tokens `ARRAY_TOKEN_PATTERN` (`/[{}]|[^{},]+/g`) matches in `text`.
    fn array_tokens(text: &str) -> Vec<&str> {
        let mut tokens = Vec::new();
        let mut rest = text;
        while let Some(first) = rest.chars().next() {
            let len = match first {
                '{' | '}' => 1,
                ',' => {
                    rest = &rest[1..];
                    continue;
                }
                _ => rest.find(['{', '}', ',']).unwrap_or(rest.len()),
            };
            tokens.push(&rest[..len]);
            rest = &rest[len..];
        }
        tokens
    }

    // The emitted `int8[]` parser, step for step: the same tokens and stack walk, with a `NULL`
    // token becoming `null` and any other the number the converter would build.
    fn model_int8_array_parser(text: &str) -> Parsed {
        let mut stack: Vec<Vec<Parsed>> = Vec::new();
        let mut result = Parsed::List(Vec::new());
        for token in array_tokens(text) {
            match token {
                "{" => stack.push(Vec::new()),
                "}" => {
                    if let Some(list) = stack.pop() {
                        match stack.last_mut() {
                            Some(parent) => parent.push(Parsed::List(list)),
                            None => result = Parsed::List(list),
                        }
                    }
                }
                element => {
                    let value = if element == "NULL" {
                        Parsed::Null
                    } else {
                        Parsed::Number(element.parse().unwrap())
                    };
                    stack.last_mut().expect("an element lies inside braces").push(value);
                }
            }
        }
        result
    }

    #[test]
    fn test_int8_array_parser_algorithm_handles_empty_null_nested_and_negative_arrays() {
        use Parsed::{List, Null, Number};
        let cases = [
            ("{}", List(vec![])),
            ("{NULL}", List(vec![Null])),
            (
                "{{1,2},{3,4}}",
                List(vec![List(vec![Number(1), Number(2)]), List(vec![Number(3), Number(4)])]),
            ),
            ("{-1}", List(vec![Number(-1)])),
            ("{1,NULL,-3}", List(vec![Number(1), Null, Number(-3)])),
        ];
        for (text, expected) in cases {
            assert_eq!(model_int8_array_parser(text), expected, "{text}");
        }
    }

    // The model above mirrors the emitted walk; this pins the emitted lines it mirrors.
    #[test]
    fn test_int8_array_parser_emits_the_walk_the_model_follows() {
        let helper = type_parser_helper(HelperSyntax::Ts, "number", "Number");

        for line in [
            "value.match(/[{}]|[^{},]+/g) ?? []",
            "stack[stack.length - 1]?.push(list);",
            "result = stack.pop() ?? result;",
            "token === \"NULL\" ? null : Number(token)",
        ] {
            assert!(helper.contains(line), "missing `{line}` in:\n{helper}");
        }
    }

    #[test]
    fn test_parser_helper_follows_the_int8_columns_of_the_query() {
        let cases = [
            ("string", "int64", false),
            ("number", "int32", false),
            ("bigint", "string", false),
            ("number", "int64", true),
            ("bigint", "array<int64>", true),
            ("bigint", "nullable<int64>", true),
            ("bigint", "array<nullable<int64>>", true),
        ];
        for (bigint, neutral, expects_helper) in cases {
            let backend = backend_with(&[("bigint", bigint)]);
            let result = crate::generate_with_backend(&probe_query(neutral), &backend).unwrap();
            assert_eq!(
                !result.support_defs.is_empty(),
                expects_helper,
                "bigint = {bigint}, column {neutral}"
            );
        }
    }

    #[test]
    fn test_parser_helper_is_omitted_from_structs_only_output() {
        let backend = backend_with(&[("bigint", "bigint"), ("structs_only", "true")]);
        let result = crate::generate_with_backend(&probe_query("int64"), &backend).unwrap();
        assert!(result.support_defs.is_empty());
    }

    #[test]
    fn test_js_mode_parser_helper_is_plain_javascript_with_jsdoc_types() {
        let mut backend = js_backend();
        backend
            .apply_options(&std::collections::HashMap::from([(
                "bigint".to_string(),
                "bigint".to_string(),
            )]))
            .unwrap();
        let result = crate::generate_with_backend(&probe_query("int64"), &backend).unwrap();
        assert_eq!(support_def_names(&result), ["registerScytheTypeParsers"]);

        let helper = &result.support_defs[0].code;
        assert_eq!(helper, JS_BIGINT_PARSER_HELPER);
        let code_lines: Vec<&str> = helper
            .lines()
            .map(str::trim_start)
            .filter(|line| !(line.starts_with("/**") || line.starts_with('*')))
            .collect();
        for annotation in ["(value: ", ": unknown", ": void", ": ScytheTypeParsers", "interface "] {
            assert!(
                code_lines.iter().all(|line| !line.contains(annotation)),
                "TypeScript annotation `{annotation}` outside a comment in a .js file; got:\n{code_lines:?}"
            );
        }
    }

    // A `:many` query with three `int64` parameters, in positions 1 to 3, named `names`.
    fn paged_query(sql: &str, names: [&str; 3]) -> AnalyzedQuery {
        AnalyzedQuery::build(|q| {
            q.name = "PageUsers".to_string();
            q.command = QueryCommand::Many;
            q.sql = sql.to_string();
            q.columns = vec![AnalyzedColumn {
                name: "id".to_string(),
                neutral_type: "int32".to_string(),
                nullable: false,
                ..Default::default()
            }];
            q.params = names
                .iter()
                .enumerate()
                .map(|(index, name)| AnalyzedParam {
                    name: (*name).to_string(),
                    neutral_type: "int64".to_string(),
                    nullable: false,
                    position: i64::try_from(index).unwrap() + 1,
                    source_relation: None,
                    sql_type: None,
                })
                .collect();
        })
    }

    fn limit_query() -> AnalyzedQuery {
        paged_query(
            "SELECT id FROM users WHERE id > $1 ORDER BY id LIMIT $2 OFFSET $3",
            ["after_id", "limit_val", "offset_val"],
        )
    }

    // #326: a page size is always a JS number, whatever `bigint` is set to; an int8 value
    // compared in a `WHERE` keeps the configured type.
    #[test]
    fn test_limit_and_offset_params_are_numbers_under_every_bigint_setting() {
        for (bigint, other_type) in [("string", "string"), ("number", "number"), ("bigint", "bigint")] {
            let backend = backend_with(&[("bigint", bigint)]);
            let result = crate::generate_with_backend(&limit_query(), &backend).unwrap();
            let query_fn = result.query_fn.as_deref().unwrap();
            assert!(
                query_fn.contains(&format!("after_id: {other_type}")),
                "bigint = {bigint}; got:\n{query_fn}"
            );
            assert!(
                query_fn.contains("limit_val: number"),
                "bigint = {bigint}; got:\n{query_fn}"
            );
            assert!(
                query_fn.contains("offset_val: number"),
                "bigint = {bigint}; got:\n{query_fn}"
            );
        }
    }

    #[test]
    fn test_limit_param_is_a_number_in_js_mode() {
        let result = crate::generate_with_backend(&limit_query(), &js_backend()).unwrap();
        let query_fn = result.query_fn.as_deref().unwrap();
        assert!(query_fn.contains("@param {number} limit_val"), "got:\n{query_fn}");
        assert!(query_fn.contains("@param {string} after_id"), "got:\n{query_fn}");
    }

    // `-- @param $2 page_size` renames a parameter without changing what it binds.
    #[test]
    fn test_row_count_params_are_matched_by_position_not_name() {
        let query = paged_query(
            "SELECT id FROM users WHERE id > $1 LIMIT $2 OFFSET $3",
            ["limit_val", "page_size", "skip"],
        );
        let query_fn = crate::generate_with_backend(&query, &TypescriptPgBackend::new("postgresql").unwrap())
            .unwrap()
            .query_fn
            .unwrap();

        assert!(query_fn.contains("limit_val: string"), "got:\n{query_fn}");
        assert!(query_fn.contains("page_size: number"), "got:\n{query_fn}");
        assert!(query_fn.contains("skip: number"), "got:\n{query_fn}");
    }

    #[test]
    fn test_only_parameters_that_bind_a_row_count_become_numbers() {
        let cases = [
            (
                "SELECT id FROM users WHERE id > $1 LIMIT ALL OFFSET $3",
                [false, false, true],
            ),
            (
                "SELECT id FROM users WHERE id > $1 -- LIMIT $2\nLIMIT $3",
                [false, false, true],
            ),
            (
                "SELECT id FROM users WHERE note = 'LIMIT $2' AND id > $1 LIMIT $3",
                [false, false, true],
            ),
            (
                "SELECT id FROM users WHERE id > $1 /* OFFSET $2 */ LIMIT $3",
                [false, false, true],
            ),
            (
                "SELECT id FROM users WHERE id > $1 OFFSET $2 ROWS FETCH FIRST $3 ROWS ONLY",
                [false, true, true],
            ),
            (
                "SELECT id FROM users WHERE id > $1 AND id < $2 AND id <> $3",
                [false, false, false],
            ),
            ("SELECT id FROM users WHERE id >= $1 LIMIT $1", [false, false, false]),
            (
                "SELECT id FROM users WHERE id >= $1 LIMIT $2 OFFSET $3",
                [false, true, true],
            ),
            (
                "SELECT id FROM users WHERE id > $1 LIMIT CAST($2 AS bigint) OFFSET CAST($3 AS int8)",
                [false, true, true],
            ),
            (
                "SELECT id FROM users WHERE id >= $1 LIMIT CAST($1 AS bigint)",
                [false, false, false],
            ),
            ("SELECT price$1 FROM products LIMIT $1", [true, false, false]),
        ];
        let backend = TypescriptPgBackend::new("postgresql").unwrap();
        for (sql, are_numbers) in cases {
            let query = paged_query(sql, ["first", "second", "third"]);
            let query_fn = crate::generate_with_backend(&query, &backend)
                .unwrap()
                .query_fn
                .unwrap();
            for (name, is_number) in ["first", "second", "third"].into_iter().zip(are_numbers) {
                let expected = format!("{name}: {}", if is_number { "number" } else { "string" });
                assert!(
                    query_fn.contains(&expected),
                    "{sql}: expected `{expected}`; got:\n{query_fn}"
                );
            }
        }
    }

    // A placeholder that also feeds an int8 comparison keeps the configured type, so a caller
    // passing an exact `bigint` is not narrowed to a `number`.
    #[test]
    fn test_a_placeholder_shared_by_a_predicate_and_a_row_count_keeps_the_int8_type() {
        let backend = backend_with(&[("bigint", "bigint")]);
        let query = paged_query(
            "SELECT id FROM users WHERE id >= $1 LIMIT $1",
            ["bound", "unused", "other"],
        );
        let query_fn = crate::generate_with_backend(&query, &backend)
            .unwrap()
            .query_fn
            .unwrap();

        assert!(query_fn.contains("bound: bigint"), "got:\n{query_fn}");
        assert!(!query_fn.contains("bound: number"), "got:\n{query_fn}");
    }

    #[test]
    fn test_bigint_option_rejects_unknown_value() {
        let mut backend = TypescriptPgBackend::new("postgresql").unwrap();
        let error = backend
            .apply_options(&std::collections::HashMap::from([(
                "bigint".to_string(),
                "int".to_string(),
            )]))
            .expect_err("an invalid bigint value must be rejected");
        assert_eq!(error.code, scythe_core::errors::ErrorCode::InvalidConfig);
    }

    /// #294: node-postgres parses `date` (OID 1082) into a JS `Date`.
    #[test]
    fn test_date_maps_to_date() {
        let backend = TypescriptPgBackend::new("postgresql").unwrap();
        let result = crate::generate_with_backend(&probe_query("date"), &backend).unwrap();
        let row = result.row_struct.as_deref().unwrap();
        assert!(row.contains("value: Date;"), "got:\n{row}");
    }

    /// #301: jsonb can be an object, array, or scalar.
    #[test]
    fn test_json_maps_to_unknown() {
        let backend = TypescriptPgBackend::new("postgresql").unwrap();
        let result = crate::generate_with_backend(&probe_query("json"), &backend).unwrap();
        let row = result.row_struct.as_deref().unwrap();
        assert!(row.contains("value: unknown;"), "got:\n{row}");
    }

    /// #301: a JS array bound to a jsonb parameter must be JSON-encoded, not
    /// sent as a PostgreSQL array literal.
    #[test]
    fn test_json_param_is_stringified() {
        let backend = TypescriptPgBackend::new("postgresql").unwrap();
        let query = AnalyzedQuery::build(|q| {
            q.name = "SetDoc".to_string();
            q.command = QueryCommand::Exec;
            q.sql = "UPDATE items SET doc = $1".to_string();
            q.columns = vec![];
            q.params = vec![AnalyzedParam {
                name: "doc".to_string(),
                neutral_type: "json".to_string(),
                nullable: false,
                position: 1,
                source_relation: None,
                sql_type: None,
            }];
            q.deprecated = None;
            q.source_table = None;
            q.composites = vec![];
            q.enums = vec![];
            q.optional_params = vec![];
            q.group_by = None;
            q.custom = vec![];
        });
        let result = crate::generate_with_backend(&query, &backend).unwrap();
        let query_fn = result.query_fn.as_deref().unwrap();
        assert!(query_fn.contains("JSON.stringify(doc)"), "got:\n{query_fn}");
    }

    fn batch_query() -> AnalyzedQuery {
        make_batch_query(
            "InsertItem",
            "INSERT INTO items (id) VALUES ($1)",
            vec![AnalyzedParam {
                name: "id".to_string(),
                neutral_type: "string".to_string(),
                nullable: false,
                position: 1,
                source_relation: None,
                sql_type: None,
            }],
        )
    }

    /// #297: the default never commits a caller's open transaction.
    #[test]
    fn test_batch_default_uses_a_savepoint() {
        let backend = TypescriptPgBackend::new("postgresql").unwrap();
        let result = crate::generate_with_backend(&batch_query(), &backend).unwrap();
        let query_fn = result.query_fn.as_deref().unwrap();
        assert!(query_fn.contains("SAVEPOINT scythe_batch"), "got:\n{query_fn}");
        assert!(query_fn.contains("RELEASE SAVEPOINT scythe_batch"), "got:\n{query_fn}");
        assert!(
            query_fn.contains("ROLLBACK TO SAVEPOINT scythe_batch"),
            "got:\n{query_fn}"
        );
        assert!(!query_fn.contains("\"BEGIN\""), "got:\n{query_fn}");
        assert!(!query_fn.contains("\"COMMIT\""), "got:\n{query_fn}");
    }

    #[test]
    fn test_batch_transaction_begin_preserves_standalone_behaviour() {
        let backend = backend_with(&[("batch_transaction", "begin")]);
        let result = crate::generate_with_backend(&batch_query(), &backend).unwrap();
        let query_fn = result.query_fn.as_deref().unwrap();
        assert!(query_fn.contains("\"BEGIN\""), "got:\n{query_fn}");
        assert!(query_fn.contains("\"COMMIT\""), "got:\n{query_fn}");
        assert!(!query_fn.contains("SAVEPOINT"), "got:\n{query_fn}");
    }

    #[test]
    fn test_batch_transaction_none_emits_no_transaction_control() {
        let backend = backend_with(&[("batch_transaction", "none")]);
        let result = crate::generate_with_backend(&batch_query(), &backend).unwrap();
        let query_fn = result.query_fn.as_deref().unwrap();
        assert!(!query_fn.contains("SAVEPOINT"), "got:\n{query_fn}");
        assert!(!query_fn.contains("\"BEGIN\""), "got:\n{query_fn}");
        assert!(!query_fn.contains("\"COMMIT\""), "got:\n{query_fn}");
        assert!(!query_fn.contains("\"ROLLBACK\""), "got:\n{query_fn}");
    }

    /// #303: accept a `Pool` as well as a `PoolClient`.
    #[test]
    fn test_query_handle_accepts_any_queryable() {
        let backend = TypescriptPgBackend::new("postgresql").unwrap();
        let result = crate::generate_with_backend(&make_one_query("SELECT 1"), &backend).unwrap();
        let query_fn = result.query_fn.as_deref().unwrap();
        assert!(
            query_fn.contains("client: Pick<PoolClient, \"query\">"),
            "got:\n{query_fn}"
        );
    }

    fn users_query(name: &str, command: QueryCommand) -> AnalyzedQuery {
        AnalyzedQuery::build(|q| {
            q.name = name.to_string();
            q.command = command;
            q.sql = "SELECT id, email FROM users".to_string();
            q.columns = ["id", "email"]
                .iter()
                .zip(["int32", "string"])
                .map(|(column, neutral)| AnalyzedColumn {
                    name: (*column).to_string(),
                    neutral_type: neutral.to_string(),
                    nullable: false,
                    ..Default::default()
                })
                .collect();
        })
    }

    fn query_fn_for(backend: &TypescriptPgBackend, name: &str, command: QueryCommand) -> String {
        crate::generate_with_backend(&users_query(name, command), backend)
            .unwrap()
            .query_fn
            .unwrap()
    }

    // #325: the generated schemas used to be documentation only.
    #[test]
    fn test_zod_parse_validates_every_row_command() {
        let backend = backend_with(&[("row_type", "zod"), ("zod_parse", "true")]);

        let one = query_fn_for(&backend, "GetUser", QueryCommand::One);
        assert!(
            one.ends_with("\tconst row = rows[0];\n\tif (row === undefined) {\n\t\tthrow new Error(\"no row found for query: GetUser\");\n\t}\n\treturn GetUserRowSchema.parse(row);\n}"),
            "got:\n{one}"
        );

        let opt = query_fn_for(&backend, "FindUser", QueryCommand::Opt);
        assert!(
            opt.ends_with("\tconst row = rows[0];\n\tif (row === undefined) {\n\t\treturn null;\n\t}\n\treturn FindUserRowSchema.parse(row);\n}"),
            "a miss must return null, not feed undefined to the schema; got:\n{opt}"
        );

        let many = query_fn_for(&backend, "ListUsers", QueryCommand::Many);
        assert!(
            many.ends_with("\treturn z.array(ListUsersRowSchema).parse(rows);\n}"),
            "got:\n{many}"
        );
    }

    #[test]
    fn test_zod_row_type_without_zod_parse_keeps_returning_the_driver_rows() {
        let backend = backend_with(&[("row_type", "zod")]);
        for (name, command) in [
            ("GetUser", QueryCommand::One),
            ("FindUser", QueryCommand::Opt),
            ("ListUsers", QueryCommand::Many),
        ] {
            let query_fn = query_fn_for(&backend, name, command);
            assert!(!query_fn.contains(".parse("), "{name}; got:\n{query_fn}");
        }
    }

    #[test]
    fn test_zod_parse_wraps_the_camel_case_remap() {
        let backend = backend_with(&[("row_type", "zod"), ("zod_parse", "true"), ("field_case", "camelCase")]);

        let one = query_fn_for(&backend, "GetUser", QueryCommand::One);
        assert!(one.contains("\treturn GetUserRowSchema.parse({\n"), "got:\n{one}");
        assert!(one.ends_with("\t});\n}"), "got:\n{one}");

        let many = query_fn_for(&backend, "ListUsers", QueryCommand::Many);
        assert!(
            many.contains("\treturn z.array(ListUsersRowSchema).parse(rows.map((row) => ({\n"),
            "got:\n{many}"
        );
        assert!(many.ends_with("\t})));\n}"), "got:\n{many}");
    }

    #[test]
    fn test_zod_parse_validates_grouped_rows() {
        let backend = backend_with(&[("row_type", "zod"), ("zod_parse", "true")]);
        let result = crate::generate_with_backend(&make_grouped_query(), &backend).unwrap();
        let query_fn = result.query_fn.as_deref().unwrap();
        assert!(
            query_fn.ends_with("\treturn z.array(GetUsersWithOrdersRowSchema).parse(result);\n}"),
            "got:\n{query_fn}"
        );
    }

    #[test]
    fn test_zod_parse_requires_the_zod_row_type() {
        for options in [
            vec![("zod_parse", "true")],
            vec![("row_type", "interface"), ("zod_parse", "true")],
        ] {
            let mut backend = TypescriptPgBackend::new("postgresql").unwrap();
            let options: std::collections::HashMap<String, String> = options
                .into_iter()
                .map(|(key, value)| (key.to_string(), value.to_string()))
                .collect();
            let err = backend
                .apply_options(&options)
                .expect_err("zod_parse without row_type = zod must be rejected");
            assert_eq!(err.code, scythe_core::errors::ErrorCode::InvalidConfig);
            assert!(err.message.contains("row_type"), "{err}");
        }
    }

    // A parameter called `z` would shadow the Zod import the parse call goes through.
    #[test]
    fn test_zod_parse_keeps_a_parameter_called_z_from_shadowing_the_zod_import() {
        let query = paged_query("SELECT id FROM users WHERE id = $1", ["z", "b", "c"]);
        let parsing = backend_with(&[("row_type", "zod"), ("zod_parse", "true")]);
        let query_fn = crate::generate_with_backend(&query, &parsing)
            .unwrap()
            .query_fn
            .unwrap();

        assert!(query_fn.contains("z_: string"), "got:\n{query_fn}");
        assert!(!query_fn.contains("z: string"), "got:\n{query_fn}");
        assert!(
            query_fn.contains("z.array(PageUsersRowSchema).parse(rows)"),
            "got:\n{query_fn}"
        );

        let plain = backend_with(&[("row_type", "zod")]);
        let query_fn = crate::generate_with_backend(&query, &plain).unwrap().query_fn.unwrap();
        assert!(query_fn.contains("z: string"), "got:\n{query_fn}");
    }

    // A rejected configuration leaves the backend as it was.
    #[test]
    fn test_a_rejected_zod_parse_is_not_retained() {
        let mut backend = TypescriptPgBackend::new("postgresql").unwrap();
        backend
            .apply_options(&std::collections::HashMap::from([(
                "zod_parse".to_string(),
                "true".to_string(),
            )]))
            .expect_err("zod_parse without row_type = zod must be rejected");

        backend
            .apply_options(&std::collections::HashMap::from([(
                "row_type".to_string(),
                "zod".to_string(),
            )]))
            .unwrap();

        let many = query_fn_for(&backend, "ListUsers", QueryCommand::Many);
        assert!(!many.contains(".parse("), "got:\n{many}");
    }

    fn option_map(options: &[(&str, &str)]) -> std::collections::HashMap<String, String> {
        options
            .iter()
            .map(|(key, value)| ((*key).to_string(), (*value).to_string()))
            .collect()
    }

    // A rejected update leaves every option as it was, not only the ones checked first.
    #[test]
    fn test_a_rejected_options_update_changes_nothing() {
        let mut backend = backend_with(&[("row_type", "zod"), ("zod_parse", "true")]);
        backend
            .apply_options(&option_map(&[("row_type", "interface")]))
            .expect_err("zod_parse is still on, so the interface row type must be rejected");

        let row = crate::generate_with_backend(&users_query("GetUser", QueryCommand::One), &backend)
            .unwrap()
            .row_struct
            .unwrap();
        assert!(row.contains("z.object("), "the zod row type must be kept, got:\n{row}");

        let mut backend = TypescriptPgBackend::new("postgresql").unwrap();
        let field_case = backend.manifest().naming.field_case.clone();
        backend
            .apply_options(&option_map(&[("field_case", "camelCase"), ("zod_parse", "true")]))
            .expect_err("zod_parse needs the zod row type");
        assert_eq!(backend.manifest().naming.field_case, field_case);
    }

    #[test]
    fn test_switching_the_row_type_and_zod_parse_together_is_accepted() {
        let mut backend = backend_with(&[("row_type", "zod"), ("zod_parse", "true")]);

        backend
            .apply_options(&option_map(&[("row_type", "interface"), ("zod_parse", "false")]))
            .unwrap();

        let result = crate::generate_with_backend(&users_query("GetUser", QueryCommand::One), &backend).unwrap();
        assert!(result.row_struct.unwrap().contains("export interface"));
        assert!(!result.query_fn.unwrap().contains(".parse("));
    }

    // Turning `zod_parse` off again leaves a parameter called `z` alone, exactly as a backend that
    // never turned it on, and keeps a reservation the manifest itself brought.
    #[test]
    fn test_turning_zod_parse_off_undoes_only_its_own_reservation() {
        let query = paged_query("SELECT id FROM users WHERE id = $1", ["z", "b", "c"]);
        for (manifest_reserves_z, expected, rejected) in
            [(false, "z: string", "z_: string"), (true, "z_: string", "z: string")]
        {
            let mut backend = TypescriptPgBackend::new("postgresql").unwrap();
            if manifest_reserves_z {
                backend.manifest_mut().naming.reserved_bindings.push("z".to_string());
            }
            backend
                .apply_options(&option_map(&[("row_type", "zod"), ("zod_parse", "true")]))
                .unwrap();
            backend.apply_options(&option_map(&[("zod_parse", "false")])).unwrap();

            let query_fn = crate::generate_with_backend(&query, &backend)
                .unwrap()
                .query_fn
                .unwrap();
            assert!(
                query_fn.contains(expected),
                "manifest reserves z: {manifest_reserves_z}\n{query_fn}"
            );
            assert!(
                !query_fn.contains(rejected),
                "manifest reserves z: {manifest_reserves_z}\n{query_fn}"
            );
        }
    }

    #[test]
    fn test_zod_parse_false_needs_no_zod_row_type() {
        let backend = backend_with(&[("zod_parse", "false")]);
        let query_fn = query_fn_for(&backend, "GetUser", QueryCommand::One);
        assert!(!query_fn.contains(".parse("), "got:\n{query_fn}");
    }

    #[test]
    fn test_zod_parse_rejects_a_non_boolean_value() {
        let mut backend = TypescriptPgBackend::new("postgresql").unwrap();
        let err = backend
            .apply_options(&std::collections::HashMap::from([
                ("row_type".to_string(), "zod".to_string()),
                ("zod_parse".to_string(), "sometimes".to_string()),
            ]))
            .expect_err("a non-boolean zod_parse must be rejected");
        assert_eq!(err.code, scythe_core::errors::ErrorCode::InvalidConfig);
        assert!(err.message.contains("zod_parse"), "{err}");
    }

    #[test]
    fn test_js_mode_rejects_zod_parse() {
        let mut backend = js_backend();
        let err = backend
            .apply_options(&std::collections::HashMap::from([(
                "zod_parse".to_string(),
                "true".to_string(),
            )]))
            .expect_err("javascript-pg has no zod schemas to parse with");
        assert_eq!(err.code, scythe_core::errors::ErrorCode::InvalidConfig);
    }

    fn named_users_query(name: &str, row_name: &str) -> AnalyzedQuery {
        let mut query = users_query(name, QueryCommand::One);
        query.row_name = Some(row_name.to_string());
        query
    }

    #[test]
    fn test_named_row_type_rejects_names_typescript_cannot_declare() {
        let backend = TypescriptPgBackend::new("postgresql").unwrap();
        for name in ["class", "enum", "await", "string", "number", "unknown"] {
            let err = crate::generate_with_backend(&named_users_query("GetUser", name), &backend)
                .expect_err("a reserved word cannot name an interface");
            assert_eq!(err.code, scythe_core::errors::ErrorCode::InvalidAnnotation, "{name}");
            assert!(
                err.message.starts_with(&format!("@row '{name}' (query 'GetUser')")),
                "{err}"
            );
        }
        for name in ["UserRow", "Type", "Class_"] {
            let result = crate::generate_with_backend(&named_users_query("GetUser", name), &backend).unwrap();
            assert!(
                result
                    .row_struct
                    .as_deref()
                    .unwrap()
                    .contains(&format!("export interface {name} {{")),
                "{name}"
            );
        }
    }

    // #324: queries naming one row type share a single declaration, and the functions use it.
    #[test]
    fn test_named_row_type_is_shared_and_used_by_the_query_fns() {
        let backend = TypescriptPgBackend::new("postgresql").unwrap();
        let get = crate::generate_with_backend(&named_users_query("GetUser", "UserRow"), &backend).unwrap();
        let insert = crate::generate_with_backend(&named_users_query("CreateUser", "UserRow"), &backend).unwrap();

        let row = get.row_struct.as_deref().unwrap();
        assert!(row.contains("export interface UserRow {"), "got:\n{row}");
        assert_eq!(
            get.row_struct, insert.row_struct,
            "one declaration, rendered identically"
        );
        assert!(get.query_fn.as_deref().unwrap().contains("Promise<UserRow>"));
        assert!(insert.query_fn.as_deref().unwrap().contains("Promise<UserRow>"));
        assert!(!row.contains("GetUserRow"), "got:\n{row}");
    }

    #[test]
    fn test_named_row_type_renders_a_zod_schema_under_the_shared_name() {
        let backend = backend_with(&[("row_type", "zod"), ("zod_parse", "true")]);
        let result = crate::generate_with_backend(&named_users_query("GetUser", "UserRow"), &backend).unwrap();
        let row = result.row_struct.as_deref().unwrap();
        assert!(row.contains("export const UserRowSchema = z.object({"), "got:\n{row}");
        assert!(
            row.contains("export type UserRow = z.infer<typeof UserRowSchema>;"),
            "got:\n{row}"
        );
        assert!(
            result
                .query_fn
                .as_deref()
                .unwrap()
                .contains("return UserRowSchema.parse(row);")
        );
    }

    #[test]
    fn test_named_row_type_applies_to_javascript_pg_too() {
        let result = crate::generate_with_backend(&named_users_query("GetUser", "UserRow"), &js_backend()).unwrap();
        assert!(
            result
                .row_struct
                .as_deref()
                .unwrap()
                .contains("@typedef {object} UserRow"),
            "got:\n{:?}",
            result.row_struct
        );
        assert!(
            result
                .query_fn
                .as_deref()
                .unwrap()
                .contains("@returns {Promise<UserRow>}")
        );
    }
}
