use scythe_backend::manifest::BackendManifest;
use scythe_backend::naming::{composite_type_name, enum_type_name, fn_name, to_camel_case};
use scythe_backend::types::resolve_type;
use std::collections::HashMap;
use std::fmt::Write;

use scythe_core::analyzer::{AnalyzedQuery, CompositeInfo, EnumInfo};
use scythe_core::errors::{ErrorCode, ScytheError};
use scythe_core::parser::QueryCommand;

use crate::backend_options::reject_unknown_options;
use crate::backend_trait::{CodegenBackend, GroupedQueryFn, ResolvedColumn, ResolvedParam};
use crate::backends::typescript_common::{
    TsFieldCase, TsRowShape, TsRowType, escape_ts_double_quoted_literal, escape_ts_template_literal,
    generate_grouped_interface_structs, generate_js_grouped_typedef_structs, generate_js_typedef,
    generate_js_typedef_row_struct, generate_jsdoc_fn_header, generate_ts_grouped_fold_body,
    generate_ts_interface_row_struct, generate_ts_union_row_struct, generate_zod_grouped_structs,
    generate_zod_row_struct, generate_zod_union_row_struct, js_fn_signature_line, js_type_cast, parse_bool_option,
    ts_index_access, ts_property_key, ts_row_not_found_throw,
};

const DEFAULT_MANIFEST_TOML: &str = include_str!("../../manifests/typescript-oracledb.toml");

/// The key Oracle's driver hands back for the result column named `column`
/// under `OUT_FORMAT_OBJECT`.
///
/// Oracle case-folds an *unquoted* identifier to upper case, so `SELECT id`
/// comes back as `ID` -- which is why every read path in this backend
/// uppercases. It does **not** fold a quoted one: `SELECT "first name"`
/// comes back as `first name`, exactly as written. Uppercasing
/// unconditionally therefore invented a key the row never has, and every
/// such column silently read back `undefined` (#218).
///
/// scythe does not carry "was this identifier quoted in the DDL" through the
/// analyzer, so this decides on the one thing that is decidable from the
/// name alone: a name that is not a legal *unquoted* Oracle identifier could
/// only ever have been written quoted, so its spelling is already the key.
/// Anything that could have been written unquoted keeps the existing
/// uppercase behaviour -- which is right for every such column that actually
/// was, and unchanged for the ones that were not.
pub(crate) fn oracle_row_key(column: &str) -> String {
    if is_unquoted_oracle_identifier(column) {
        column.to_uppercase()
    } else {
        column.to_string()
    }
}

/// Whether `name` could have been written without double quotes in Oracle
/// SQL: a letter followed by letters, digits, `_`, `$` or `#`.
fn is_unquoted_oracle_identifier(name: &str) -> bool {
    let mut chars = name.chars();
    match chars.next() {
        Some(c) if c.is_ascii_alphabetic() => {}
        _ => return false,
    }
    chars.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '$' || c == '#')
}

pub struct TypescriptOracledbBackend {
    manifest: BackendManifest,
    row_type: TsRowType,
    /// Emit outer-join nullability as a discriminated union instead of
    /// independent per-column optionals. Opt-in: the flat shape stays the
    /// default and the cross-target shape.
    outer_join_unions: bool,
    /// When true, only emit type definitions (interfaces, enums,
    /// composites) — no query functions, and no `oracledb` driver import
    /// (which would otherwise be unused).
    structs_only: bool,
    /// Emit plain, JSDoc-annotated `.js` instead of `.ts` -- the
    /// `javascript-oracledb` registry name (#93). See
    /// `TypescriptPgBackend::js_mode` for the shared rationale. Unlike every
    /// other `javascript-*` backend, this one keeps its driver import even in
    /// JS mode -- see `file_header` -- because the generated bodies read
    /// runtime constants (`oracledb.BIND_OUT`, `oracledb.OUT_FORMAT_OBJECT`,
    /// ...) off it, not just types.
    js_mode: bool,
}

impl TypescriptOracledbBackend {
    pub fn new(engine: &str) -> Result<Self, ScytheError> {
        match engine {
            "oracle" => {}
            _ => {
                return Err(ScytheError::new(
                    ErrorCode::InvalidConfig,
                    format!("typescript-oracledb only supports Oracle, got engine '{}'", engine),
                ));
            }
        }
        let manifest = super::parse_manifest(DEFAULT_MANIFEST_TOML)?;
        Ok(Self {
            manifest,
            row_type: TsRowType::default(),
            outer_join_unions: false,
            structs_only: false,
            js_mode: false,
        })
    }

    /// As [`Self::new`], but selecting the `javascript-oracledb` JSDoc emit mode.
    pub fn new_js(engine: &str) -> Result<Self, ScytheError> {
        let mut backend = Self::new(engine)?;
        backend.js_mode = true;
        Ok(backend)
    }
}

/// Rewrite $1, $2, ... positional params to :1, :2, ... for Oracle.
impl CodegenBackend for TypescriptOracledbBackend {
    fn name(&self) -> &str {
        if self.js_mode {
            "javascript-oracledb"
        } else {
            "typescript-oracledb"
        }
    }

    /// The manifest is shared with `typescript-oracledb` and says `ts`;
    /// JSDoc output is plain JavaScript and must land in a `.js` file to be
    /// runnable.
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
        &["oracle"]
    }

    fn apply_options(&mut self, options: &HashMap<String, String>) -> Result<(), ScytheError> {
        reject_unknown_options(
            &["row_type", "outer_join_unions", "structs_only", "field_case"],
            options,
        )?;

        if let Some(rt) = options.get("row_type") {
            self.row_type = TsRowType::from_option(rt)?;
        }
        if let Some(value) = options.get("outer_join_unions") {
            self.outer_join_unions = parse_bool_option("outer_join_unions", value)?;
        }
        if let Some(value) = options.get("structs_only") {
            self.structs_only = parse_bool_option("structs_only", value)?;
        }
        if let Some(value) = options.get("field_case") {
            // Registration only, no `TsFieldCase` field: this backend's
            // `:one`/`:many`/`:grouped` code already reconstructs every row
            // field by field unconditionally (`row["COL"] as ty`, keyed off
            // the driver's own uppercase convention, independent of
            // `field_case`), writing each into `col.field_name` -- so
            // nothing here needs to branch on Snake vs. Camel the way the
            // other backends' blind-cast paths do. What still has to
            // happen is validating and writing this, because it is the
            // only thing that makes the central rename in `resolve.rs`
            // (which reads this string) produce camelCase field names at
            // all -- accepting the option via `reject_unknown_options`
            // above and never writing it here would make it a certified
            // no-op.
            TsFieldCase::from_option(value)?;
            self.manifest.naming.field_case = value.clone();
        }

        // ~keep See `TypescriptWasmSqliteBackend::apply_options` for why
        // `row_type = "zod"` and `outer_join_unions` are rejected outright in
        // JSDoc mode rather than silently ignored: both are TS-only alias
        // syntax `generate_js_typedef_row_struct` cannot carry.
        //
        // `field_case = "camelCase"` is rejected here too, for consistency
        // with every other `javascript-*` backend, even though this
        // particular backend does not strictly need to: unlike
        // `javascript-pg`/`javascript-duckdb`, this backend has no "blind
        // driver-generic cast" fast path that a Camel remap replaces --
        // `generate_query_fn_js` below always reconstructs every field
        // individually (see `oracle_row_key`), regardless of field_case, so
        // the reconstruction itself would work unchanged under
        // `field_case = "camelCase"`. Kept rejected anyway so this backend's
        // accepted-options surface does not silently diverge from its six
        // siblings.
        if self.js_mode {
            if self.row_type == TsRowType::Zod {
                return Err(ScytheError::new(
                    ErrorCode::InternalError,
                    "javascript-oracledb does not support row_type = \"zod\": the inferred `export type X = \
                     z.infer<...>` alias is TypeScript-only syntax a plain .js file cannot carry -- use \
                     typescript-oracledb for Zod row types"
                        .to_string(),
                ));
            }
            if self.outer_join_unions {
                return Err(ScytheError::new(
                    ErrorCode::InternalError,
                    "javascript-oracledb does not support outer_join_unions: the discriminated union is a \
                     TypeScript `type X = A & (B | C)` alias, which plain .js cannot carry -- use \
                     typescript-oracledb"
                        .to_string(),
                ));
            }
            if let Some(value) = options.get("field_case")
                && TsFieldCase::from_option(value)? == TsFieldCase::Camel
            {
                return Err(ScytheError::new(
                    ErrorCode::InternalError,
                    "javascript-oracledb does not support field_case = \"camelCase\" -- use \
                     typescript-oracledb"
                        .to_string(),
                ));
            }
        }
        Ok(())
    }

    fn file_header(&self) -> String {
        // ~keep Unlike every other `javascript-*` backend, this one keeps a
        // real runtime import of its driver even in JS mode: the generated
        // query bodies read `oracledb.BIND_OUT`/`oracledb.NUMBER`/
        // `oracledb.DATE`/`oracledb.STRING`/`oracledb.OUT_FORMAT_OBJECT` as
        // *values*, not just as a JSDoc type in a `@param` tag the way
        // `javascript-pg`'s `import("pg").PoolClient` is. Dropping the
        // import the way `javascript-pg`/`javascript-duckdb` do would leave
        // those identifiers unbound at runtime, not merely untyped. The
        // JSDoc `@param {oracledb.Connection}` type position below resolves
        // through this same import (verified against real `tsc --checkJs
        // --strict`, not assumed): a default import of a CJS `export =`
        // module under `--module nodenext` carries both its value and its
        // merged namespace type, so no separate `import("oracledb").Connection`
        // type-only spelling is needed the way it is for every sibling
        // driver.
        let mut header = String::new();
        if !self.structs_only {
            header.push_str("import oracledb from 'oracledb';\n");
        }
        if !self.js_mode && self.row_type == TsRowType::Zod {
            header.push_str("import { z } from \"zod\";\n");
        }
        header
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

    fn generate_query_fn(
        &self,
        analyzed: &AnalyzedQuery,
        struct_name: &str,
        columns: &[ResolvedColumn],
        params: &[ResolvedParam],
    ) -> Result<String, ScytheError> {
        if self.js_mode {
            return self.generate_query_fn_js(analyzed, struct_name, columns, params);
        }
        if self.structs_only {
            return Ok(String::new());
        }

        let func_name = fn_name(&analyzed.name, &self.manifest.naming);
        // `sql` here goes into a double-quoted JS string, not a template
        // literal, so it needs double-quote escaping.
        let sql = escape_ts_double_quoted_literal(&super::rewrite_placeholders(
            &super::clean_sql_oneline_with_optional_dialect(
                &analyzed.sql,
                self.sql_dialect(),
                &analyzed.optional_params,
                &analyzed.params,
            )?,
            self.sql_dialect(),
            |n| format!(":{n}"),
        ));

        let param_list = params
            .iter()
            .map(|p| format!("{}: {}", p.field_name, p.full_type))
            .collect::<Vec<_>>()
            .join(", ");
        let sep = if param_list.is_empty() { "" } else { ", " };

        let bind_array = if params.is_empty() {
            "[]".to_string()
        } else {
            format!(
                "[{}]",
                params
                    .iter()
                    .map(|p| p.field_name.clone())
                    .collect::<Vec<_>>()
                    .join(", ")
            )
        };

        let has_returning = sql.to_uppercase().contains("RETURNING");

        // ~keep Every read path below reconstructs the row field by field rather
        // than blind-casting the driver's row, so each cast has to agree
        // with what `generate_row_struct` declared for that column -- and
        // `outer_join_unions` changes that for a join discriminant. See
        // [`TsRowShape::cast_type`].
        let row_shape = TsRowShape::from_outer_join_unions(self.outer_join_unions);

        let mut out = String::new();

        // ~keep Shared by the `:one`/`:opt` arms below: both read a row through the
        // same `has_returning` / `OUT_FORMAT_OBJECT` split and differ only in the
        // declared return type and in what the missing-row branch does (#192)
        // -- `missing_stmt` is `throw new Error(...)` for `:one`, `return null;`
        // for `:opt`. Extracted rather than duplicated so the two paths cannot
        // drift on the read logic itself.
        let write_one_or_opt = |out: &mut String, promise_ret: &str, missing_stmt: &str| {
            let _ = writeln!(
                out,
                "export async function {}(conn: oracledb.Connection{}{}): Promise<{}> {{",
                func_name, sep, param_list, promise_ret
            );

            if has_returning {
                let out_bind_entries: Vec<String> = columns
                    .iter()
                    .map(|col| {
                        let nt = col.neutral_type.as_str();
                        let oratype = match nt {
                            "int32" | "int64" | "float32" | "float64" | "decimal" => "oracledb.NUMBER",
                            "date" | "datetime" | "datetime_tz" | "time" | "time_tz" => "oracledb.DATE",
                            _ => "oracledb.STRING",
                        };
                        format!("{{ dir: oracledb.BIND_OUT, type: {} }}", oratype)
                    })
                    .collect();
                let into_clause = columns
                    .iter()
                    .enumerate()
                    .map(|(i, _)| format!(":{}", params.len() + i + 1))
                    .collect::<Vec<_>>()
                    .join(", ");
                let full_sql = format!("{} INTO {}", sql, into_clause);
                let all_binds = if params.is_empty() {
                    format!("[{}]", out_bind_entries.join(", "))
                } else {
                    let input_names: Vec<String> = params.iter().map(|p| p.field_name.clone()).collect();
                    format!("[{}, {}]", input_names.join(", "), out_bind_entries.join(", "))
                };
                let _ = writeln!(
                    out,
                    "\tconst result = await conn.execute(\"{}\", {});",
                    full_sql, all_binds
                );
                let _ = writeln!(out, "\tif (!result.outBinds) {{");
                let _ = writeln!(out, "\t\t{}", missing_stmt);
                let _ = writeln!(out, "\t}}");
                let _ = writeln!(out, "\tconst outBinds = result.outBinds as unknown[][];");
                let _ = writeln!(out, "\treturn {{");
                for (i, col) in columns.iter().enumerate() {
                    let _ = writeln!(
                        out,
                        "\t\t{}: (outBinds[{}] ?? [])[0] as {},",
                        ts_property_key(&col.field_name),
                        i,
                        row_shape.cast_type(col)
                    );
                }
                let _ = writeln!(out, "\t}};");
                let _ = write!(out, "}}");
            } else {
                let _ = writeln!(
                    out,
                    "\tconst result = await conn.execute(\"{}\", {}, {{ outFormat: oracledb.OUT_FORMAT_OBJECT }});",
                    sql, bind_array
                );
                let _ = writeln!(out, "\tif (!result.rows || result.rows.length === 0) {{");
                let _ = writeln!(out, "\t\t{}", missing_stmt);
                let _ = writeln!(out, "\t}}");
                let _ = writeln!(out, "\tconst row = result.rows[0] as Record<string, unknown>;");
                let _ = writeln!(out, "\treturn {{");
                for col in columns {
                    let _ = writeln!(
                        out,
                        "\t\t{}: row[\"{}\"] as {},",
                        ts_property_key(&col.field_name),
                        oracle_row_key(&col.name),
                        row_shape.cast_type(col)
                    );
                }
                let _ = writeln!(out, "\t}};");
                let _ = write!(out, "}}");
            }
        };

        match &analyzed.command {
            QueryCommand::One => {
                write_one_or_opt(&mut out, struct_name, &ts_row_not_found_throw(&analyzed.name));
            }
            QueryCommand::Opt => {
                write_one_or_opt(&mut out, &format!("{} | null", struct_name), "return null;");
            }
            QueryCommand::Many => {
                let _ = writeln!(
                    out,
                    "export async function {}(conn: oracledb.Connection{}{}): Promise<{}[]> {{",
                    func_name, sep, param_list, struct_name
                );
                let _ = writeln!(
                    out,
                    "\tconst result = await conn.execute(\"{}\", {}, {{ outFormat: oracledb.OUT_FORMAT_OBJECT }});",
                    sql, bind_array
                );
                let _ = writeln!(out, "\tif (!result.rows) {{");
                let _ = writeln!(out, "\t\treturn [];");
                let _ = writeln!(out, "\t}}");
                let _ = writeln!(out, "\treturn result.rows.map((rawRow) => {{");
                let _ = writeln!(out, "\t\tconst row = rawRow as Record<string, unknown>;");
                let _ = writeln!(out, "\t\treturn {{");
                for col in columns {
                    let _ = writeln!(
                        out,
                        "\t\t\t{}: row[\"{}\"] as {},",
                        ts_property_key(&col.field_name),
                        oracle_row_key(&col.name),
                        row_shape.cast_type(col)
                    );
                }
                let _ = writeln!(out, "\t\t}};");
                let _ = writeln!(out, "\t}});");
                let _ = write!(out, "}}");
            }
            QueryCommand::Exec => {
                let _ = writeln!(
                    out,
                    "export async function {}(conn: oracledb.Connection{}{}): Promise<void> {{",
                    func_name, sep, param_list
                );
                let _ = writeln!(out, "\tawait conn.execute(\"{}\", {});", sql, bind_array);
                let _ = write!(out, "}}");
            }
            QueryCommand::ExecResult | QueryCommand::ExecRows => {
                let _ = writeln!(
                    out,
                    "export async function {}(conn: oracledb.Connection{}{}): Promise<number> {{",
                    func_name, sep, param_list
                );
                let _ = writeln!(out, "\tconst result = await conn.execute(\"{}\", {});", sql, bind_array);
                let _ = writeln!(out, "\treturn result.rowsAffected ?? 0;");
                let _ = write!(out, "}}");
            }
            QueryCommand::Batch => {
                let batch_fn_name = format!("{}Batch", func_name);
                let items_type = if params.len() > 1 {
                    let tuple_types: Vec<String> = params.iter().map(|p| p.full_type.clone()).collect();
                    format!("[{}]", tuple_types.join(", "))
                } else if params.len() == 1 {
                    params[0].full_type.clone()
                } else {
                    "number".to_string()
                };
                let _ = writeln!(
                    out,
                    "export async function {}(conn: oracledb.Connection, items: {}[]): Promise<void> {{",
                    batch_fn_name, items_type
                );
                if params.is_empty() {
                    let _ = writeln!(out, "\tfor (let i = 0; i < items.length; i++) {{");
                    let _ = writeln!(out, "\t\tawait conn.execute(\"{}\");", sql);
                    let _ = writeln!(out, "\t}}");
                } else {
                    let _ = writeln!(
                        out,
                        "\tawait conn.executeMany(\"{}\", items.map(item => Array.isArray(item) ? item : [item]));",
                        sql
                    );
                }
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
        let params = request.params;
        let key_column = request.key_column;

        if self.structs_only {
            return Ok(String::new());
        }

        let func_name = fn_name(&analyzed.name, &self.manifest.naming);
        let sql_clean = super::clean_sql_oneline_with_optional_dialect(
            &analyzed.sql,
            self.sql_dialect(),
            &analyzed.optional_params,
            &analyzed.params,
        )?;
        // Unlike `generate_query_fn` above, this splices `sql` into a
        // backtick template literal, so it needs
        // `escape_ts_template_literal` rather than double-quote escaping.
        let sql = escape_ts_template_literal(&super::rewrite_placeholders(&sql_clean, self.sql_dialect(), |n| {
            format!(":{n}")
        }));

        let param_list = params
            .iter()
            .map(|p| format!("{}: {}", p.field_name, p.full_type))
            .collect::<Vec<_>>()
            .join(", ");
        let inline_params = if params.is_empty() {
            "conn: oracledb.Connection".to_string()
        } else {
            format!("conn: oracledb.Connection, {}", param_list)
        };
        let ret = format!("Promise<{parent_struct_name}[]>");

        let mut out = String::new();
        let oneliner = format!("export async function {func_name}({inline_params}): {ret} {{");
        if oneliner.len() <= 80 {
            let _ = writeln!(out, "/** Fetch grouped {} rows. */", analyzed.name);
            let _ = writeln!(out, "{oneliner}");
        } else {
            let _ = writeln!(out, "/** Fetch grouped {} rows. */", analyzed.name);
            let _ = writeln!(out, "export async function {func_name}(");
            let _ = writeln!(out, "\tconn: oracledb.Connection,");
            for p in params {
                let _ = writeln!(out, "\t{}: {},", p.field_name, p.full_type);
            }
            let _ = writeln!(out, "): {ret} {{");
        }

        // ~keep `queryResult`, not `result`: `generate_ts_grouped_fold_body`
        // declares its accumulator as `const result: ParentRow[] = []`, so
        // binding the driver's result to `result` here put two `const`s of
        // the same name in one function body -- TS2451, in every `:grouped`
        // function this backend has ever emitted (#218). The sibling duckdb
        // backend avoided it by naming its own `_result`.
        if params.is_empty() {
            let _ = writeln!(out, "\tconst queryResult = await conn.execute(");
            let _ = writeln!(out, "\t\t`{sql}`,");
            let _ = writeln!(out, "\t\t[],");
        } else {
            let args: Vec<String> = params.iter().map(|p| p.field_name.clone()).collect();
            let _ = writeln!(out, "\tconst queryResult = await conn.execute(");
            let _ = writeln!(out, "\t\t`{sql}`,");
            let _ = writeln!(out, "\t\t[{}],", args.join(", "));
        }
        let _ = writeln!(out, "\t\t{{ outFormat: oracledb.OUT_FORMAT_OBJECT }},");
        let _ = writeln!(out, "\t);");
        let _ = writeln!(
            out,
            "\tconst flatRows = (queryResult.rows ?? []) as unknown as Record<string, unknown>[];"
        );

        let fold = generate_ts_grouped_fold_body(
            parent_struct_name,
            child_struct_name,
            parent_columns,
            child_columns,
            key_column,
            false,
            |name, ty| format!("{} as {ty}", ts_index_access("row", &oracle_row_key(name))),
        );
        out.push_str(&fold);
        let _ = write!(out, "}}");
        Ok(out)
    }

    fn generate_enum_def(&self, enum_info: &EnumInfo) -> Result<String, ScytheError> {
        if self.js_mode {
            return self.generate_enum_def_js(enum_info);
        }
        let type_name = enum_type_name(&enum_info.sql_name, &self.manifest.naming);
        if self.row_type == TsRowType::Zod {
            return Ok(super::typescript_common::generate_zod_enum(
                &type_name,
                &enum_info.values,
                &self.manifest.naming,
            ));
        }
        let mut out = String::new();
        let values: Vec<String> = enum_info
            .values
            .iter()
            .map(|v| format!("\"{}\"", escape_ts_double_quoted_literal(v)))
            .collect();
        let _ = writeln!(out, "export type {} = {};", type_name, values.join(" | "));
        Ok(out)
    }

    fn generate_composite_def(&self, composite: &CompositeInfo) -> Result<String, ScytheError> {
        if self.js_mode {
            return self.generate_composite_def_js(composite);
        }
        let name = composite_type_name(&composite.sql_name, &self.manifest.naming);
        let mut out = String::new();
        let _ = writeln!(out, "export interface {} {{", name);
        for field in &composite.fields {
            let ts_type = resolve_type(&field.neutral_type, &self.manifest, field.nullable)
                .map(|t| t.into_owned())
                .map_err(|e| {
                    ScytheError::new(ErrorCode::InternalError, format!("composite field type error: {}", e))
                })?;
            let _ = writeln!(out, "\t{}: {};", ts_property_key(&to_camel_case(&field.name)), ts_type);
        }
        let _ = write!(out, "}}");
        Ok(out)
    }
}

impl TypescriptOracledbBackend {
    /// JSDoc-mode counterpart of `generate_query_fn` (see
    /// `CodegenBackend::generate_query_fn`). This backend has no "blind cast
    /// the whole row" fast path in either emit mode -- every read
    /// reconstructs the row field by field, case-folded through
    /// `oracle_row_key` exactly like the TS path -- so the only difference
    /// from the TS path is the cast spelling: a JSDoc inline `/** @type {T}
    /// */ (expr)` in place of `expr as T`.
    ///
    /// Both spellings are single-step here because the source is `unknown`
    /// in both modes: `conn.execute(...)` is called with no explicit type
    /// argument (verified against the real `@types/oracledb` -- see
    /// `Connection.execute<T>`, which has no default for `T`), so `T` has
    /// nothing to infer from and resolves to `unknown`; `result.rows` /
    /// `result.outBinds` are therefore `unknown[] | undefined` /
    /// `unknown | undefined`. A single-step assertion off `unknown` is
    /// always accepted by both `as` and the JSDoc inline cast -- there is no
    /// `unknown`-hop question here the way there is for a driver whose read
    /// returns a *concrete* record type (contrast
    /// `TypescriptDuckdbBackend::generate_query_fn_js`, where
    /// `getRowObjects()` returns `Record<string, DuckDBValue>[]`, not
    /// `unknown[]`).
    fn generate_query_fn_js(
        &self,
        analyzed: &AnalyzedQuery,
        struct_name: &str,
        columns: &[ResolvedColumn],
        params: &[ResolvedParam],
    ) -> Result<String, ScytheError> {
        if self.structs_only {
            return Ok(String::new());
        }

        const CONN_TYPE: &str = "oracledb.Connection";

        let func_name = fn_name(&analyzed.name, &self.manifest.naming);
        let sql = escape_ts_double_quoted_literal(&super::rewrite_placeholders(
            &super::clean_sql_oneline_with_optional_dialect(
                &analyzed.sql,
                self.sql_dialect(),
                &analyzed.optional_params,
                &analyzed.params,
            )?,
            self.sql_dialect(),
            |n| format!(":{n}"),
        ));

        let bind_array = if params.is_empty() {
            "[]".to_string()
        } else {
            format!(
                "[{}]",
                params
                    .iter()
                    .map(|p| p.field_name.clone())
                    .collect::<Vec<_>>()
                    .join(", ")
            )
        };

        let has_returning = sql.to_uppercase().contains("RETURNING");
        let row_shape = TsRowShape::from_outer_join_unions(self.outer_join_unions);

        let sig_params: Vec<(String, String)> = std::iter::once(("conn".to_string(), CONN_TYPE.to_string()))
            .chain(params.iter().map(|p| (p.field_name.clone(), p.full_type.clone())))
            .collect();

        let mut out = String::new();

        let write_signature = |out: &mut String, description: &str, ret: &str| {
            out.push_str(&generate_jsdoc_fn_header(description, &sig_params, ret));
            let _ = writeln!(out);
            let _ = writeln!(out, "{}", js_fn_signature_line(true, &func_name, &sig_params));
        };

        // ~keep Shared by the `:one`/`:opt` arms below, same split as the TS
        // path's `write_one_or_opt`: both read a row through the same
        // `has_returning` / `OUT_FORMAT_OBJECT` split and differ only in what
        // the missing-row branch does (#192).
        let write_row_read = |out: &mut String, missing_stmt: &str| {
            if has_returning {
                let out_bind_entries: Vec<String> = columns
                    .iter()
                    .map(|col| {
                        let nt = col.neutral_type.as_str();
                        let oratype = match nt {
                            "int32" | "int64" | "float32" | "float64" | "decimal" => "oracledb.NUMBER",
                            "date" | "datetime" | "datetime_tz" | "time" | "time_tz" => "oracledb.DATE",
                            _ => "oracledb.STRING",
                        };
                        format!("{{ dir: oracledb.BIND_OUT, type: {} }}", oratype)
                    })
                    .collect();
                let into_clause = columns
                    .iter()
                    .enumerate()
                    .map(|(i, _)| format!(":{}", params.len() + i + 1))
                    .collect::<Vec<_>>()
                    .join(", ");
                let full_sql = format!("{} INTO {}", sql, into_clause);
                let all_binds = if params.is_empty() {
                    format!("[{}]", out_bind_entries.join(", "))
                } else {
                    let input_names: Vec<String> = params.iter().map(|p| p.field_name.clone()).collect();
                    format!("[{}, {}]", input_names.join(", "), out_bind_entries.join(", "))
                };
                let _ = writeln!(
                    out,
                    "\tconst result = await conn.execute(\"{}\", {});",
                    full_sql, all_binds
                );
                let _ = writeln!(out, "\tif (!result.outBinds) {{");
                let _ = writeln!(out, "\t\t{}", missing_stmt);
                let _ = writeln!(out, "\t}}");
                let _ = writeln!(
                    out,
                    "\tconst outBinds = {};",
                    js_type_cast("unknown[][]", "result.outBinds")
                );
                let _ = writeln!(out, "\treturn {{");
                for (i, col) in columns.iter().enumerate() {
                    let _ = writeln!(
                        out,
                        "\t\t{}: {},",
                        ts_property_key(&col.field_name),
                        js_type_cast(row_shape.cast_type(col), &format!("(outBinds[{}] ?? [])[0]", i))
                    );
                }
                let _ = writeln!(out, "\t}};");
                let _ = write!(out, "}}");
            } else {
                let _ = writeln!(
                    out,
                    "\tconst result = await conn.execute(\"{}\", {}, {{ outFormat: oracledb.OUT_FORMAT_OBJECT }});",
                    sql, bind_array
                );
                let _ = writeln!(out, "\tif (!result.rows || result.rows.length === 0) {{");
                let _ = writeln!(out, "\t\t{}", missing_stmt);
                let _ = writeln!(out, "\t}}");
                let _ = writeln!(
                    out,
                    "\tconst row = {};",
                    js_type_cast("Record<string, unknown>", "result.rows[0]")
                );
                let _ = writeln!(out, "\treturn {{");
                for col in columns {
                    let _ = writeln!(
                        out,
                        "\t\t{}: {},",
                        ts_property_key(&col.field_name),
                        js_type_cast(
                            row_shape.cast_type(col),
                            &format!("row[\"{}\"]", oracle_row_key(&col.name))
                        )
                    );
                }
                let _ = writeln!(out, "\t}};");
                let _ = write!(out, "}}");
            }
        };

        match &analyzed.command {
            QueryCommand::One => {
                write_signature(
                    &mut out,
                    &format!("Fetch a single {}.", struct_name),
                    &format!("Promise<{}>", struct_name),
                );
                write_row_read(&mut out, &ts_row_not_found_throw(&analyzed.name));
            }
            QueryCommand::Opt => {
                write_signature(
                    &mut out,
                    &format!("Fetch a single {} or null.", struct_name),
                    &format!("Promise<{} | null>", struct_name),
                );
                write_row_read(&mut out, "return null;");
            }
            QueryCommand::Many => {
                write_signature(
                    &mut out,
                    &format!("Fetch all {} rows.", struct_name),
                    &format!("Promise<{}[]>", struct_name),
                );
                let _ = writeln!(
                    out,
                    "\tconst result = await conn.execute(\"{}\", {}, {{ outFormat: oracledb.OUT_FORMAT_OBJECT }});",
                    sql, bind_array
                );
                let _ = writeln!(out, "\tif (!result.rows) {{");
                let _ = writeln!(out, "\t\treturn [];");
                let _ = writeln!(out, "\t}}");
                let _ = writeln!(out, "\treturn result.rows.map((rawRow) => {{");
                let _ = writeln!(
                    out,
                    "\t\tconst row = {};",
                    js_type_cast("Record<string, unknown>", "rawRow")
                );
                let _ = writeln!(out, "\t\treturn {{");
                for col in columns {
                    let _ = writeln!(
                        out,
                        "\t\t\t{}: {},",
                        ts_property_key(&col.field_name),
                        js_type_cast(
                            row_shape.cast_type(col),
                            &format!("row[\"{}\"]", oracle_row_key(&col.name))
                        )
                    );
                }
                let _ = writeln!(out, "\t\t}};");
                let _ = writeln!(out, "\t}});");
                let _ = write!(out, "}}");
            }
            QueryCommand::Exec => {
                write_signature(&mut out, "Execute a query returning no rows.", "Promise<void>");
                let _ = writeln!(out, "\tawait conn.execute(\"{}\", {});", sql, bind_array);
                let _ = write!(out, "}}");
            }
            QueryCommand::ExecResult | QueryCommand::ExecRows => {
                write_signature(
                    &mut out,
                    "Execute a query and return the number of affected rows.",
                    "Promise<number>",
                );
                let _ = writeln!(out, "\tconst result = await conn.execute(\"{}\", {});", sql, bind_array);
                let _ = writeln!(out, "\treturn result.rowsAffected ?? 0;");
                let _ = write!(out, "}}");
            }
            QueryCommand::Batch => {
                let batch_fn_name = format!("{}Batch", func_name);
                let items_type = if params.len() > 1 {
                    let tuple_types: Vec<String> = params.iter().map(|p| p.full_type.clone()).collect();
                    format!("[{}]", tuple_types.join(", "))
                } else if params.len() == 1 {
                    params[0].full_type.clone()
                } else {
                    "number".to_string()
                };
                let batch_sig_params = vec![
                    ("conn".to_string(), CONN_TYPE.to_string()),
                    ("items".to_string(), format!("Array<{}>", items_type)),
                ];
                out.push_str(&generate_jsdoc_fn_header(
                    &format!("Execute {} for each item in the batch.", analyzed.name),
                    &batch_sig_params,
                    "Promise<void>",
                ));
                let _ = writeln!(out);
                let _ = writeln!(out, "{}", js_fn_signature_line(true, &batch_fn_name, &batch_sig_params));
                if params.is_empty() {
                    let _ = writeln!(out, "\tfor (let i = 0; i < items.length; i++) {{");
                    let _ = writeln!(out, "\t\tawait conn.execute(\"{}\");", sql);
                    let _ = writeln!(out, "\t}}");
                } else {
                    let _ = writeln!(
                        out,
                        "\tawait conn.executeMany(\"{}\", items.map(item => Array.isArray(item) ? item : [item]));",
                        sql
                    );
                }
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
        let params = request.params;
        let key_column = request.key_column;

        if self.structs_only {
            return Ok(String::new());
        }

        const CONN_TYPE: &str = "oracledb.Connection";

        let func_name = fn_name(&analyzed.name, &self.manifest.naming);
        let sql_clean = super::clean_sql_oneline_with_optional_dialect(
            &analyzed.sql,
            self.sql_dialect(),
            &analyzed.optional_params,
            &analyzed.params,
        )?;
        let sql = escape_ts_template_literal(&super::rewrite_placeholders(&sql_clean, self.sql_dialect(), |n| {
            format!(":{n}")
        }));

        let sig_params: Vec<(String, String)> = std::iter::once(("conn".to_string(), CONN_TYPE.to_string()))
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

        if params.is_empty() {
            let _ = writeln!(out, "\tconst queryResult = await conn.execute(");
            let _ = writeln!(out, "\t\t`{sql}`,");
            let _ = writeln!(out, "\t\t[],");
        } else {
            let args: Vec<String> = params.iter().map(|p| p.field_name.clone()).collect();
            let _ = writeln!(out, "\tconst queryResult = await conn.execute(");
            let _ = writeln!(out, "\t\t`{sql}`,");
            let _ = writeln!(out, "\t\t[{}],", args.join(", "));
        }
        let _ = writeln!(out, "\t\t{{ outFormat: oracledb.OUT_FORMAT_OBJECT }},");
        let _ = writeln!(out, "\t);");
        let _ = writeln!(
            out,
            "\tconst flatRows = {};",
            js_type_cast("Array<Record<string, unknown>>", "queryResult.rows ?? []")
        );

        let fold = generate_ts_grouped_fold_body(
            parent_struct_name,
            child_struct_name,
            parent_columns,
            child_columns,
            key_column,
            true,
            |name, _ty| ts_index_access("row", &oracle_row_key(name)),
        );
        out.push_str(&fold);
        let _ = write!(out, "}}");
        Ok(out)
    }

    /// JSDoc-mode counterpart of `generate_enum_def`. Escapes a `"` inside a
    /// variant, matching `generate_enum_def`'s own TS-mode shape above --
    /// unlike the SQLite/DuckDB family's bare (unescaped) enum backends, this
    /// one already needed the escape in TS mode, and the JSDoc `@typedef`'s
    /// union is embedded in the same double-quoted-string-literal position.
    fn generate_enum_def_js(&self, enum_info: &EnumInfo) -> Result<String, ScytheError> {
        let type_name = enum_type_name(&enum_info.sql_name, &self.manifest.naming);
        let variants: Vec<String> = enum_info
            .values
            .iter()
            .map(|v| format!("\"{}\"", escape_ts_double_quoted_literal(v)))
            .collect();
        Ok(format!("/** @typedef {{({})}} {} */", variants.join(" | "), type_name))
    }

    /// JSDoc-mode counterpart of `generate_composite_def`. Matches the TS
    /// path's plain-interface shape: this backend has no pg-style
    /// text-wire-format parser to port, so a bare `@typedef` is a complete
    /// equivalent.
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
        Ok(generate_js_typedef(
            &name,
            &format!("Composite type {}.", composite.sql_name),
            &fields,
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::TypescriptOracledbBackend;
    use crate::backend_trait::CodegenBackend;
    use crate::backends::test_support::{id_param, params_for};
    use scythe_core::analyzer::{AnalyzedColumn, AnalyzedQuery, GroupByConfig};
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

    /// oracledb splices SQL into a double-quoted JS string, not a template
    /// literal, so a literal `"` in the user's SQL must be escaped or it
    /// terminates the string early. Backtick and `${` are inert in a
    /// double-quoted string and must NOT be escaped.
    #[test]
    fn test_query_fn_escapes_user_double_quote_in_sql() {
        let backend = TypescriptOracledbBackend::new("oracle").unwrap();
        let query = make_one_query(r#"SELECT id FROM users WHERE name = "oops""#);
        let result = crate::generate_with_backend(&query, &backend).unwrap();
        let query_fn = result.query_fn.as_deref().unwrap();

        assert!(
            query_fn.contains(r#"WHERE name = \"oops\""#),
            "user double quotes must be escaped; got:\n{query_fn}"
        );
    }

    #[test]
    fn test_query_fn_escapes_user_backslash_in_sql() {
        let backend = TypescriptOracledbBackend::new("oracle").unwrap();
        let query = make_one_query(r"SELECT id FROM users WHERE name = 'a\\b'");
        let result = crate::generate_with_backend(&query, &backend).unwrap();
        let query_fn = result.query_fn.as_deref().unwrap();

        assert!(
            query_fn.contains(r"'a\\\\b'"),
            "user backslash must be doubled; got:\n{query_fn}"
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
        ];
        let all_cols = [parent_cols.clone(), child_cols.clone()].concat();
        AnalyzedQuery::build(|aq| {
            aq.name = "GetUsersWithOrders".to_string();
            aq.command = QueryCommand::Grouped;
            aq.sql = "SELECT u.id, u.name, o.id AS order_id, o.total FROM users u JOIN orders o ON o.user_id = u.id"
                .to_string();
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

    /// The grouped query fn splices SQL into a backtick template literal
    /// (unlike the plain query fn above, which uses a double-quoted
    /// string), so it needs backtick escaping instead of quote escaping.
    #[test]
    fn test_grouped_query_fn_escapes_user_backtick_in_sql() {
        let backend = TypescriptOracledbBackend::new("oracle").unwrap();
        let mut query = make_grouped_query();
        query.sql = "SELECT u.id, u.name, o.id AS order_id, o.total FROM users u JOIN orders o ON o.user_id = u.id \
                     WHERE u.name = `oops`"
            .to_string();
        let result = crate::generate_with_backend(&query, &backend).unwrap();
        let query_fn = result.query_fn.as_deref().unwrap();

        assert!(
            query_fn.contains(r"WHERE u.name = \`oops\`"),
            "user backtick must be escaped; got:\n{query_fn}"
        );
    }

    #[test]
    fn test_grouped_typescript_oracledb_structs() {
        let backend = TypescriptOracledbBackend::new("oracle").unwrap();
        let query = make_grouped_query();
        let result = crate::generate_with_backend(&query, &backend).unwrap();
        let row_struct = result.row_struct.as_deref().unwrap();

        assert!(
            row_struct.contains("interface GetUsersWithOrdersChildRow"),
            "missing child; got:\n{row_struct}"
        );
        assert!(
            row_struct.contains("interface GetUsersWithOrdersRow"),
            "missing parent; got:\n{row_struct}"
        );
        assert!(
            row_struct.contains("children: GetUsersWithOrdersChildRow[]"),
            "missing children; got:\n{row_struct}"
        );
        let child_pos = row_struct.find("GetUsersWithOrdersChildRow").unwrap();
        let parent_pos = row_struct.find("interface GetUsersWithOrdersRow").unwrap();
        assert!(child_pos < parent_pos, "child must precede parent");
    }

    #[test]
    fn test_grouped_typescript_oracledb_query_fn() {
        let backend = TypescriptOracledbBackend::new("oracle").unwrap();
        let query = make_grouped_query();
        let result = crate::generate_with_backend(&query, &backend).unwrap();
        let query_fn = result.query_fn.as_deref().unwrap();

        assert!(query_fn.contains("getUsersWithOrders"), "missing fn; got:\n{query_fn}");
        assert!(
            query_fn.contains("Promise<GetUsersWithOrdersRow[]>"),
            "wrong return type; got:\n{query_fn}"
        );
        assert!(
            query_fn.contains("conn.execute"),
            "must use conn.execute; got:\n{query_fn}"
        );
        assert!(
            query_fn.contains("OUT_FORMAT_OBJECT"),
            "must set outFormat; got:\n{query_fn}"
        );
        assert!(
            query_fn.contains("row['ID']"),
            "must use UPPERCASE key for Oracle; got:\n{query_fn}"
        );
        assert!(
            query_fn.contains("new Map<unknown, GetUsersWithOrdersRow>()"),
            "must use Map; got:\n{query_fn}"
        );
        assert!(
            query_fn.contains("parent.children.push"),
            "must fold children; got:\n{query_fn}"
        );
    }

    #[test]
    fn test_structs_only_suppresses_query_fn_and_driver_import() {
        let mut backend = TypescriptOracledbBackend::new("oracle").unwrap();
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
            !header.contains("oracledb"),
            "the unused oracledb driver import must be dropped; got:\n{header}"
        );
    }

    #[test]
    fn test_structs_only_unset_leaves_query_fn_present() {
        let backend = TypescriptOracledbBackend::new("oracle").unwrap();
        let query = make_one_query("SELECT id FROM users WHERE id = $1");
        let result = crate::generate_with_backend(&query, &backend).unwrap();

        assert!(
            !result.query_fn.as_deref().unwrap().is_empty(),
            "without structs_only the query function must still be generated"
        );
        assert!(backend.file_header().contains("import oracledb from 'oracledb';"));
    }

    #[test]
    fn test_structs_only_rejects_invalid_value() {
        let mut backend = TypescriptOracledbBackend::new("oracle").unwrap();
        let result = backend.apply_options(&std::collections::HashMap::from([(
            "structs_only".to_string(),
            "maybe".to_string(),
        )]));
        assert!(result.is_err(), "expected 'maybe' to be rejected");
    }

    /// This must fail before the fix: `apply_options` accepted `row_type =
    /// "zod"` (it is a generic parse) and `generate_struct_decl` then never
    /// looked at it, so the setting was a certified no-op -- the row struct
    /// came out as a plain `interface` and the `zod` import was never
    /// emitted, with no diagnostic anywhere (#218). Combined here with
    /// `structs_only` because the two interact on the file header: the
    /// driver import goes, the `zod` import must stay.
    #[test]
    fn test_structs_only_combined_with_zod_row_type_emits_a_zod_schema() {
        let mut backend = TypescriptOracledbBackend::new("oracle").unwrap();
        backend
            .apply_options(&std::collections::HashMap::from([
                ("structs_only".to_string(), "true".to_string()),
                ("row_type".to_string(), "zod".to_string()),
            ]))
            .unwrap();

        let query = make_one_query("SELECT id FROM users WHERE id = $1");
        let result = crate::generate_with_backend(&query, &backend).unwrap();

        assert_eq!(result.query_fn.as_deref(), Some(""));
        let row_struct = result.row_struct.as_deref().unwrap();
        assert!(
            row_struct.contains("export const GetUserByIdRowSchema = z.object({"),
            "row_type = \"zod\" must produce a Zod schema; got:\n{row_struct}"
        );
        assert!(
            row_struct.contains("export type GetUserByIdRow = z.infer<typeof GetUserByIdRowSchema>;"),
            "the inferred row type must be exported; got:\n{row_struct}"
        );
        assert!(
            !row_struct.contains("interface GetUserByIdRow"),
            "the plain interface must not also be emitted; got:\n{row_struct}"
        );

        let header = backend.file_header();
        assert!(
            !header.contains("oracledb"),
            "the unused oracledb driver import must still be dropped; got:\n{header}"
        );
        assert!(
            header.contains("import { z } from \"zod\";"),
            "a Zod schema needs the zod import; got:\n{header}"
        );
    }

    /// The `zod` import is needed whenever `row_type = "zod"`, not only
    /// under `structs_only` -- the schema references `z` either way.
    #[test]
    fn test_zod_row_type_imports_zod_alongside_the_driver() {
        let mut backend = TypescriptOracledbBackend::new("oracle").unwrap();
        backend
            .apply_options(&std::collections::HashMap::from([(
                "row_type".to_string(),
                "zod".to_string(),
            )]))
            .unwrap();

        let header = backend.file_header();
        assert!(header.contains("import oracledb from 'oracledb';"), "{header}");
        assert!(header.contains("import { z } from \"zod\";"), "{header}");
    }

    /// The Zod counterpart of `test_grouped_typescript_oracledb_structs`:
    /// `generate_grouped_structs` ignored `row_type` too, so a `:grouped`
    /// query under `row_type = "zod"` emitted plain interfaces into a file
    /// whose other rows were schemas.
    #[test]
    fn test_grouped_structs_follow_the_zod_row_type() {
        let mut backend = TypescriptOracledbBackend::new("oracle").unwrap();
        backend
            .apply_options(&std::collections::HashMap::from([(
                "row_type".to_string(),
                "zod".to_string(),
            )]))
            .unwrap();
        let result = crate::generate_with_backend(&make_grouped_query(), &backend).unwrap();
        let row_struct = result.row_struct.as_deref().unwrap();

        assert!(
            row_struct.contains("export const GetUsersWithOrdersChildRowSchema = z.object({"),
            "{row_struct}"
        );
        assert!(
            row_struct.contains("children: z.array(GetUsersWithOrdersChildRowSchema),"),
            "{row_struct}"
        );
        assert!(!row_struct.contains("interface "), "{row_struct}");
    }

    fn make_one_query_with_nullable_column() -> AnalyzedQuery {
        AnalyzedQuery::build(|q| {
            q.name = "GetUserById".to_string();
            q.command = QueryCommand::One;
            q.sql = "SELECT id, nickname FROM users WHERE id = $1".to_string();
            q.columns = vec![
                AnalyzedColumn {
                    name: "id".to_string(),
                    neutral_type: "int32".to_string(),
                    nullable: false,
                    ..Default::default()
                },
                AnalyzedColumn {
                    name: "nickname".to_string(),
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

    /// This must fail before the fix: casting through `col.lang_type`
    /// (`string`, the base type with no nullable wrapper) instead of
    /// `col.full_type` (`string | null`) asserts a nullable column as
    /// non-optional -- laundering a real `null` past `tsc` into a type that
    /// claims it can never happen.
    #[test]
    fn test_one_query_fn_casts_nullable_column_through_full_type() {
        let backend = TypescriptOracledbBackend::new("oracle").unwrap();
        let query = make_one_query_with_nullable_column();
        let result = crate::generate_with_backend(&query, &backend).unwrap();
        let query_fn = result.query_fn.as_deref().unwrap();

        assert!(
            query_fn.contains(r#"nickname: row["NICKNAME"] as string | null,"#),
            "nullable column must cast through full_type, not lang_type; got:\n{query_fn}"
        );
    }

    #[test]
    fn test_many_query_fn_casts_nullable_column_through_full_type() {
        let backend = TypescriptOracledbBackend::new("oracle").unwrap();
        let mut query = make_one_query_with_nullable_column();
        query.command = QueryCommand::Many;
        let result = crate::generate_with_backend(&query, &backend).unwrap();
        let query_fn = result.query_fn.as_deref().unwrap();

        assert!(
            query_fn.contains(r#"nickname: row["NICKNAME"] as string | null,"#),
            "nullable column must cast through full_type, not lang_type; got:\n{query_fn}"
        );
    }

    /// This must fail before the fix: `field_case` was accepted by
    /// `reject_unknown_options` but never written to
    /// `self.manifest.naming.field_case`, so a real manifest setting
    /// `field_case = "camelCase"` had no effect -- the declared row struct
    /// stayed snake_case and the per-column reconstruction (which already
    /// writes into `col.field_name` unconditionally) never saw a renamed
    /// field either.
    #[test]
    fn test_field_case_option_renames_declared_and_reconstructed_fields() {
        let mut backend = TypescriptOracledbBackend::new("oracle").unwrap();
        backend
            .apply_options(&std::collections::HashMap::from([(
                "field_case".to_string(),
                "camelCase".to_string(),
            )]))
            .unwrap();
        let query = AnalyzedQuery::build(|q| {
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
        });
        let result = crate::generate_with_backend(&query, &backend).unwrap();
        let row_struct = result.row_struct.as_deref().unwrap();
        let query_fn = result.query_fn.as_deref().unwrap();

        assert!(
            row_struct.contains("userId: number;"),
            "field_case must rename the declared struct field; got:\n{row_struct}"
        );
        assert!(
            query_fn.contains(r#"userId: row["USER_ID"] as number,"#),
            "field_case must rename the reconstructed field too, still reading Oracle's own \
             uppercase raw key; got:\n{query_fn}"
        );
    }

    #[test]
    fn test_field_case_option_rejects_invalid_value() {
        let mut backend = TypescriptOracledbBackend::new("oracle").unwrap();
        let result = backend.apply_options(&std::collections::HashMap::from([(
            "field_case".to_string(),
            "PascalCase".to_string(),
        )]));
        assert!(result.is_err(), "expected 'PascalCase' to be rejected");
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
                    name: "total".to_string(),
                    neutral_type: "string".to_string(),
                    nullable: true,
                    join_group: Some("o".to_string()),
                    nullable_before_join: false,
                    ..Default::default()
                },
                // Independently nullable, so it says nothing about the join.
                AnalyzedColumn {
                    name: "notes".to_string(),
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

    /// This must fail before the fix: this backend reconstructs every row
    /// unconditionally, and its casts moved from `lang_type` to `full_type`,
    /// so with `outer_join_unions = true` it cast a join discriminant to
    /// `string | null` while the union's matched variant declares it
    /// `string` and the unmatched one declares it `null` -- assignable to
    /// neither (TS2322). No `field_case` involved: this combination alone
    /// stopped compiling.
    #[test]
    fn test_outer_join_unions_casts_discriminant_to_the_matched_variant_type() {
        let mut backend = TypescriptOracledbBackend::new("oracle").unwrap();
        backend
            .apply_options(&std::collections::HashMap::from([(
                "outer_join_unions".to_string(),
                "true".to_string(),
            )]))
            .unwrap();
        let result = crate::generate_with_backend(&make_one_query_with_outer_join(), &backend).unwrap();
        let row_struct = result.row_struct.as_deref().unwrap();
        let query_fn = result.query_fn.as_deref().unwrap();

        assert!(
            row_struct.contains("total: string; notes: string | null"),
            "the matched variant declares the discriminant non-null; got:\n{row_struct}"
        );
        assert!(
            query_fn.contains(r#"total: row["TOTAL"] as string,"#),
            "the discriminant must be cast to the matched variant's type; got:\n{query_fn}"
        );
        assert!(
            query_fn.contains(r#"notes: row["NOTES"] as string | null,"#),
            "a column that was already nullable keeps its full_type cast; got:\n{query_fn}"
        );
    }

    /// Without `outer_join_unions` the row is a plain interface declaring
    /// `string | null`, so the cast must stay `full_type` -- the narrowing
    /// above is specific to the union shape.
    #[test]
    fn test_flat_rows_keep_the_full_type_cast_for_join_columns() {
        let backend = TypescriptOracledbBackend::new("oracle").unwrap();
        let result = crate::generate_with_backend(&make_one_query_with_outer_join(), &backend).unwrap();
        let query_fn = result.query_fn.as_deref().unwrap();

        assert!(
            query_fn.contains(r#"total: row["TOTAL"] as string | null,"#),
            "flat rows declare the column nullable, so the cast stays nullable; got:\n{query_fn}"
        );
    }

    fn js_backend() -> TypescriptOracledbBackend {
        TypescriptOracledbBackend::new_js("oracle").unwrap()
    }

    #[test]
    fn test_js_mode_name_is_javascript_oracledb() {
        assert_eq!(js_backend().name(), "javascript-oracledb");
    }

    #[test]
    fn test_js_mode_output_extension_is_js() {
        assert_eq!(js_backend().output_extension(), "js");
    }

    /// Unlike every other `javascript-*` backend, this one's header is
    /// *not* empty: the generated bodies read `oracledb.BIND_OUT`/
    /// `oracledb.OUT_FORMAT_OBJECT`/etc as runtime values, so JS mode still
    /// needs the real driver import -- only the `zod` import (unreachable in
    /// JS mode, since `row_type = "zod"` is rejected) is ever dropped.
    #[test]
    fn test_js_mode_file_header_keeps_the_driver_import() {
        let header = js_backend().file_header();
        assert!(header.contains("import oracledb from 'oracledb';"), "got:\n{header}");
        assert!(!header.contains("zod"), "got:\n{header}");
    }

    #[test]
    fn test_js_mode_structs_only_drops_the_driver_import() {
        let mut backend = js_backend();
        backend
            .apply_options(&std::collections::HashMap::from([(
                "structs_only".to_string(),
                "true".to_string(),
            )]))
            .unwrap();
        let header = backend.file_header();
        assert!(!header.contains("oracledb"), "got:\n{header}");
    }

    #[test]
    fn test_js_mode_row_struct_emits_nullable_column_as_type_or_null() {
        let backend = js_backend();
        let query = make_one_query_with_nullable_column();
        let result = crate::generate_with_backend(&query, &backend).unwrap();
        let row_struct = result.row_struct.as_deref().unwrap();

        assert!(
            row_struct.contains(" * @property {string | null} nickname"),
            "nullable column must be `{{T | null}}`, never optional; got:\n{row_struct}"
        );
        assert!(!row_struct.contains("[nickname]"), "{row_struct}");
        assert!(!row_struct.contains("nickname?"), "{row_struct}");
    }

    /// The single-step JSDoc cast on a case-folded read: `row["NICKNAME"]`
    /// (uppercased, unquoted identifier) is `unknown` (`Connection.execute`
    /// is called with no explicit type argument against the real
    /// `@types/oracledb` declaration, so `T` resolves to `unknown` and
    /// `result.rows` is `unknown[] | undefined`) -- a single-step assertion
    /// off `unknown` is always accepted, so this backend never needs the
    /// `unknown`-hop `javascript-duckdb` needs for its concrete
    /// `Record<string, DuckDBValue>[]` read.
    #[test]
    fn test_js_mode_one_query_fn_casts_case_folded_field_in_one_step() {
        let backend = js_backend();
        let query = make_one_query_with_nullable_column();
        let result = crate::generate_with_backend(&query, &backend).unwrap();
        let query_fn = result.query_fn.as_deref().unwrap();

        assert!(
            query_fn.contains("@param {oracledb.Connection} conn"),
            "got:\n{query_fn}"
        );
        assert!(
            query_fn.contains("@returns {Promise<GetUserByIdRow>}"),
            "`:one` must not be nullable; got:\n{query_fn}"
        );
        assert!(
            query_fn.contains("export async function getUserById(conn, id) {"),
            "got:\n{query_fn}"
        );
        assert!(
            query_fn.contains(r#"nickname: /** @type {string | null} */ (row["NICKNAME"]),"#),
            "must cast through full_type in a single JSDoc step, using the case-folded raw key; \
             got:\n{query_fn}"
        );
        assert!(
            !query_fn.contains(" as "),
            "must not use a TS `as` assertion; got:\n{query_fn}"
        );
    }

    #[test]
    fn test_js_mode_many_query_fn_casts_case_folded_fields_in_one_step() {
        let backend = js_backend();
        let mut query = make_one_query_with_nullable_column();
        query.command = QueryCommand::Many;
        let result = crate::generate_with_backend(&query, &backend).unwrap();
        let query_fn = result.query_fn.as_deref().unwrap();

        assert!(
            query_fn.contains("@returns {Promise<GetUserByIdRow[]>}"),
            "got:\n{query_fn}"
        );
        assert!(
            query_fn.contains(r#"nickname: /** @type {string | null} */ (row["NICKNAME"]),"#),
            "got:\n{query_fn}"
        );
        assert!(!query_fn.contains(" as "), "got:\n{query_fn}");
    }

    #[test]
    fn test_js_mode_exec_result_query_fn_returns_rows_affected_uncast() {
        let backend = js_backend();
        let mut query = make_one_query("SELECT id FROM users WHERE id = $1");
        query.command = QueryCommand::ExecResult;
        let result = crate::generate_with_backend(&query, &backend).unwrap();
        let query_fn = result.query_fn.as_deref().unwrap();

        assert!(
            query_fn.contains("return result.rowsAffected ?? 0;"),
            "got:\n{query_fn}"
        );
        assert!(!query_fn.contains(" as "), "got:\n{query_fn}");
    }

    #[test]
    fn test_js_mode_grouped_query_fn_casts_flat_rows_and_case_folds_the_fold_access() {
        let backend = js_backend();
        let query = make_grouped_query();
        let result = crate::generate_with_backend(&query, &backend).unwrap();
        let query_fn = result.query_fn.as_deref().unwrap();

        assert!(
            query_fn
                .contains("const flatRows = /** @type {Array<Record<string, unknown>>} */ (queryResult.rows ?? []);"),
            "got:\n{query_fn}"
        );
        assert!(
            query_fn.contains("row['ID']"),
            "the fold access goes through `ts_index_access`, which always brackets with single \
             quotes (unlike the non-grouped `row[\"...\"]` reconstruction above) -- the \
             case-folded uppercase key must still be present; got:\n{query_fn}"
        );
        assert!(!query_fn.contains(" as "), "got:\n{query_fn}");
    }

    #[test]
    fn test_js_mode_rejects_zod_row_type_and_outer_join_unions_and_camel_case() {
        for (key, value) in [
            ("row_type", "zod"),
            ("outer_join_unions", "true"),
            ("field_case", "camelCase"),
        ] {
            let mut backend = js_backend();
            let err = backend
                .apply_options(&std::collections::HashMap::from([(key.to_string(), value.to_string())]))
                .expect_err(&format!("javascript-oracledb must reject {key} = {value}"));
            assert!(err.to_string().contains("javascript-oracledb"), "{err}");
        }
    }
}
