use std::fmt::Write;

use scythe_backend::manifest::BackendManifest;
use scythe_backend::naming::{composite_type_name, enum_type_name, enum_variant_name, fn_name};

use scythe_core::analyzer::{AnalyzedQuery, CompositeInfo, EnumInfo};
use scythe_core::errors::{ErrorCode, ScytheError};
use scythe_core::parser::QueryCommand;

use crate::backend_trait::{CodegenBackend, GroupedQueryFn, RbsGenerationContext, ResolvedColumn, ResolvedParam};

const DEFAULT_MANIFEST_TOML: &str = include_str!("../../manifests/ruby-tiny-tds.toml");

/// `sql` with each placeholder (`$N` or `?`) named `@pN` for TinyTDS. Bracketed
/// identifiers (`[a?b]`) are SQL Server syntax, so they are left alone.
fn named_placeholder_sql(sql: &str) -> String {
    super::rewrite_placeholders_indexed(sql, scythe_core::SqlDialect::MsSql, |n| format!("@p{n}")).0
}

/// The Ruby expression for a numeric or boolean parameter's SQL literal, or
/// `None` for a type that is spliced as a quoted string. Only a number can reach
/// the SQL text through a numeric type: `Integer(x)`, `Float(x)` and
/// `BigDecimal(x.to_s)` raise on anything else.
fn numeric_inline_expr(neutral_type: &str, var_access: &str) -> Option<String> {
    let base_type = neutral_type.split('<').next().unwrap_or("");
    match base_type {
        "bool" => Some(format!("({var_access} ? 1 : 0)")),
        "int16" | "int32" | "int64" => Some(format!("Integer({var_access})")),
        "float32" | "float64" => Some(format!("Float({var_access})")),
        "decimal" => Some(format!("BigDecimal({var_access}.to_s).to_s('F')")),
        _ => None,
    }
}

/// Generate the inline SQL interpolation for a parameter value.
/// Returns the string that replaces `@pN` directly in the SQL body.
/// - Booleans: `#{(var ? 1 : 0)}`
/// - Numeric types: `#{Integer(var)}`, `#{Float(var)}` or `#{BigDecimal(var.to_s).to_s('F')}`
/// - Strings: `'#{client.escape(var)}'`
/// - Nullable parameters of every type: `#{var.nil? ? 'NULL' : <value>}`
/// - `var_access` is used to reference the variable (e.g., "id" or "item[:id]")
fn generate_inline_value(neutral_type: &str, var_access: &str, nullable: bool) -> String {
    let numeric = numeric_inline_expr(neutral_type, var_access);
    match (numeric, nullable) {
        (Some(expr), false) => format!("#{{{expr}}}"),
        (Some(expr), true) => format!("#{{{var_access}.nil? ? 'NULL' : {expr}}}"),
        (None, false) => format!("'#{{client.escape({var_access})}}'"),
        (None, true) => format!("#{{{var_access}.nil? ? 'NULL' : \"'#{{client.escape({var_access})}}'\"}}"),
    }
}

/// Escape the cleaned SQL for a Ruby double-quoted string and splice each
/// `$N` / `?` placeholder in as its inline Ruby interpolation, in one
/// lexer-aware pass so a `@p1` inside a string literal or a bracketed
/// identifier is left as the text it is.
fn inline_params(sql: &str, params: &[(String, String, bool)]) -> String {
    super::map_sql_text_and_placeholders(
        sql,
        scythe_core::SqlDialect::MsSql,
        crate::sql_literal::escape_ruby_double_quoted,
        |position| {
            usize::try_from(position)
                .ok()
                .and_then(|n| n.checked_sub(1))
                .and_then(|index| params.get(index))
                .map_or_else(
                    || format!("@p{position}"),
                    |(neutral_type, var_access, nullable)| generate_inline_value(neutral_type, var_access, *nullable),
                )
        },
    )
}

pub struct RubyTinyTdsBackend {
    manifest: BackendManifest,
}

impl RubyTinyTdsBackend {
    pub fn new(engine: &str) -> Result<Self, ScytheError> {
        match engine {
            "mssql" => {}
            _ => {
                return Err(ScytheError::new(
                    ErrorCode::InvalidConfig,
                    format!("ruby-tiny-tds only supports MSSQL, got engine '{}'", engine),
                ));
            }
        }
        let manifest = super::parse_manifest(DEFAULT_MANIFEST_TOML)?;
        Ok(Self { manifest })
    }
}

/// Rewrite $1, $2, ... to @p1, @p2, ... for MSSQL.
impl CodegenBackend for RubyTinyTdsBackend {
    fn name(&self) -> &str {
        "ruby-tiny-tds"
    }

    fn manifest(&self) -> &scythe_backend::manifest::BackendManifest {
        &self.manifest
    }

    fn manifest_mut(&mut self) -> &mut scythe_backend::manifest::BackendManifest {
        &mut self.manifest
    }

    fn supported_engines(&self) -> &[&str] {
        &["mssql"]
    }

    fn generate_rbs_file(&self, context: &RbsGenerationContext) -> Option<String> {
        Some(super::ruby_rbs::generate_rbs_content(
            context,
            "TinyTds::Client",
            &self.manifest,
        ))
    }

    fn file_preamble(&self) -> String {
        "# frozen_string_literal: true\n".to_string()
    }

    fn file_header(&self) -> String {
        format!(
            "require \"tiny_tds\"\nrequire \"bigdecimal\"\n\nmodule Queries\n{}",
            super::ruby_rbs::RECORD_NOT_FOUND_CLASS
        )
    }

    fn file_footer(&self) -> String {
        "end".to_string()
    }

    fn generate_struct_decl(
        &self,
        struct_name: &str,
        _query_name: &str,
        columns: &[ResolvedColumn],
    ) -> Result<String, ScytheError> {
        let fields = columns
            .iter()
            .map(|c| format!(":{}", c.field_name))
            .collect::<Vec<_>>()
            .join(", ");
        let mut out = String::new();
        let _ = writeln!(out, "  {} = Data.define({})", struct_name, fields);
        Ok(out)
    }

    fn generate_query_fn(
        &self,
        analyzed: &AnalyzedQuery,
        struct_name: &str,
        columns: &[ResolvedColumn],
        params: &[ResolvedParam],
    ) -> Result<String, ScytheError> {
        let func_name = fn_name(&analyzed.name, &self.manifest.naming);
        let clean_sql = super::clean_sql_with_optional_dialect(
            &analyzed.sql,
            self.sql_dialect(),
            &analyzed.optional_params,
            &analyzed.params,
        )?;
        let sql = crate::sql_literal::escape_ruby_double_quoted(&named_placeholder_sql(&clean_sql));
        let mut out = String::new();

        let param_list = params
            .iter()
            .map(|p| p.field_name.clone())
            .collect::<Vec<_>>()
            .join(", ");
        let sep = if param_list.is_empty() { "" } else { ", " };

        // WARNING: TinyTDS does not support native parameterized queries.
        if !matches!(analyzed.command, QueryCommand::Batch) {
            let _ = writeln!(out, "  def self.{}(client{}{})", func_name, sep, param_list);
        }

        match &analyzed.command {
            QueryCommand::One => {
                if params.is_empty() {
                    let _ = writeln!(out, "    result = client.execute(\"{}\").first", sql);
                } else {
                    let params_info: Vec<(String, String, bool)> = params
                        .iter()
                        .map(|p| (p.neutral_type.clone(), p.field_name.clone(), p.nullable))
                        .collect();
                    let inlined_sql = inline_params(&clean_sql, &params_info);
                    let _ = writeln!(out, "    sql = \"{}\"", inlined_sql);
                    let _ = writeln!(out, "    result = client.execute(sql).first");
                }
                let _ = writeln!(
                    out,
                    "    raise RecordNotFound, \"{}: no row found\" if result.nil?",
                    func_name
                );

                let fields = columns
                    .iter()
                    .map(|c| format!("{}: result[\"{}\"]", c.field_name, c.name))
                    .collect::<Vec<_>>()
                    .join(", ");
                let _ = writeln!(out, "    {}.new({})", struct_name, fields);
            }
            QueryCommand::Opt => {
                if params.is_empty() {
                    let _ = writeln!(out, "    result = client.execute(\"{}\").first", sql);
                } else {
                    let params_info: Vec<(String, String, bool)> = params
                        .iter()
                        .map(|p| (p.neutral_type.clone(), p.field_name.clone(), p.nullable))
                        .collect();
                    let inlined_sql = inline_params(&clean_sql, &params_info);
                    let _ = writeln!(out, "    sql = \"{}\"", inlined_sql);
                    let _ = writeln!(out, "    result = client.execute(sql).first");
                }
                let _ = writeln!(out, "    return nil if result.nil?");

                let fields = columns
                    .iter()
                    .map(|c| format!("{}: result[\"{}\"]", c.field_name, c.name))
                    .collect::<Vec<_>>()
                    .join(", ");
                let _ = writeln!(out, "    {}.new({})", struct_name, fields);
            }
            QueryCommand::Batch => {
                let batch_fn_name = format!("{}_batch", func_name);
                let _ = writeln!(out, "  def self.{}(client, items)", batch_fn_name);
                let _ = writeln!(out, "    items.each do |item|");
                if params.is_empty() {
                    let _ = writeln!(out, "      client.execute(\"{}\").do", sql);
                } else {
                    let params_info: Vec<(String, String, bool)> = params
                        .iter()
                        .map(|p| {
                            let var_access = if params.len() == 1 {
                                "item".to_string()
                            } else {
                                format!("item[:{}]", p.field_name)
                            };
                            (p.neutral_type.clone(), var_access, p.nullable)
                        })
                        .collect();
                    let inlined_sql = inline_params(&clean_sql, &params_info);
                    let _ = writeln!(out, "      sql = \"{}\"", inlined_sql);
                    let _ = writeln!(out, "      client.execute(sql).do");
                }
                let _ = writeln!(out, "    end");
                let _ = write!(out, "  end");
                return Ok(out);
            }
            QueryCommand::Many => {
                if params.is_empty() {
                    let _ = writeln!(out, "    results = client.execute(\"{}\")", sql);
                } else {
                    let params_info: Vec<(String, String, bool)> = params
                        .iter()
                        .map(|p| (p.neutral_type.clone(), p.field_name.clone(), p.nullable))
                        .collect();
                    let inlined_sql = inline_params(&clean_sql, &params_info);
                    let _ = writeln!(out, "    sql = \"{}\"", inlined_sql);
                    let _ = writeln!(out, "    results = client.execute(sql)");
                }
                let _ = writeln!(out, "    results.map do |row|");
                let fields = columns
                    .iter()
                    .map(|c| format!("{}: row[\"{}\"]", c.field_name, c.name))
                    .collect::<Vec<_>>()
                    .join(", ");
                let _ = writeln!(out, "      {}.new({})", struct_name, fields);
                let _ = writeln!(out, "    end");
            }
            QueryCommand::Exec => {
                if params.is_empty() {
                    let _ = writeln!(out, "    client.execute(\"{}\").do", sql);
                } else {
                    let params_info: Vec<(String, String, bool)> = params
                        .iter()
                        .map(|p| (p.neutral_type.clone(), p.field_name.clone(), p.nullable))
                        .collect();
                    let inlined_sql = inline_params(&clean_sql, &params_info);
                    let _ = writeln!(out, "    sql = \"{}\"", inlined_sql);
                    let _ = writeln!(out, "    client.execute(sql).do");
                }
                let _ = writeln!(out, "    nil");
            }
            QueryCommand::ExecResult | QueryCommand::ExecRows => {
                if params.is_empty() {
                    let _ = writeln!(out, "    client.execute(\"{}\").affected_rows", sql);
                } else {
                    let params_info: Vec<(String, String, bool)> = params
                        .iter()
                        .map(|p| (p.neutral_type.clone(), p.field_name.clone(), p.nullable))
                        .collect();
                    let inlined_sql = inline_params(&clean_sql, &params_info);
                    let _ = writeln!(out, "    sql = \"{}\"", inlined_sql);
                    let _ = writeln!(out, "    client.execute(sql).affected_rows");
                }
            }
            QueryCommand::Grouped => unreachable!("handled by generate_grouped_query_fn"),
        }

        let _ = write!(out, "  end");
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
        Ok(super::ruby_rbs::generate_grouped_structs_ruby(
            parent_struct_name,
            child_struct_name,
            parent_columns,
            child_columns,
        ))
    }

    fn generate_grouped_query_fn(&self, request: &GroupedQueryFn<'_>) -> Result<String, ScytheError> {
        let analyzed = request.analyzed;
        let parent_struct_name = request.parent_struct_name;
        let child_struct_name = request.child_struct_name;
        let parent_columns = request.parent_columns;
        let child_columns = request.child_columns;
        let params = request.params;
        let key_column = request.key_column;

        let func_name = fn_name(&analyzed.name, &self.manifest.naming);
        let sql = crate::sql_literal::escape_ruby_double_quoted(&named_placeholder_sql(
            &super::clean_sql_with_optional_dialect(
                &analyzed.sql,
                self.sql_dialect(),
                &analyzed.optional_params,
                &analyzed.params,
            )?,
        ));

        let param_list = params
            .iter()
            .map(|p| p.field_name.clone())
            .collect::<Vec<_>>()
            .join(", ");
        let sep = if param_list.is_empty() { "" } else { ", " };

        let mut out = String::new();
        let _ = writeln!(out, "  def self.{}(client{}{})", func_name, sep, param_list);
        if params.is_empty() {
            let _ = writeln!(out, "    results = client.execute(\"{}\")", sql);
        } else {
            let _ = writeln!(out, "    sql = \"{}\"", sql);
            let params_hash = params
                .iter()
                .enumerate()
                .map(|(i, p)| format!("\"@p{}\": {}", i + 1, p.field_name))
                .collect::<Vec<_>>()
                .join(", ");
            let _ = writeln!(out, "    results = client.execute(sql, {{{}}})", params_hash);
        }
        let _ = writeln!(out, "    _index = {{}}");
        let _ = writeln!(out, "    _entries = []");
        let _ = writeln!(out, "    results.each do |row|");
        let _ = writeln!(out, "      key = row[\"{}\"]", key_column);
        let _ = writeln!(out, "      unless _index.key?(key)");
        let _ = writeln!(out, "        _index[key] = _entries.size");
        let _ = writeln!(out, "        _entries << {{");
        for col in parent_columns {
            let _ = writeln!(out, "          {}: row[\"{}\"],", col.field_name, col.name);
        }
        let _ = writeln!(out, "          children: []");
        let _ = writeln!(out, "        }}");
        let _ = writeln!(out, "      end");
        let _ = writeln!(
            out,
            "      _entries[_index[key]][:children] << {}.new(",
            child_struct_name
        );
        for col in child_columns {
            let _ = writeln!(out, "        {}: row[\"{}\"],", col.field_name, col.name);
        }
        let _ = writeln!(out, "      )");
        let _ = writeln!(out, "    end");
        let _ = writeln!(out, "    _entries.map {{ |e| {}.new(**e) }}", parent_struct_name);
        let _ = write!(out, "  end");

        Ok(out)
    }

    fn generate_enum_def(&self, enum_info: &EnumInfo) -> Result<String, ScytheError> {
        let type_name = enum_type_name(&enum_info.sql_name, &self.manifest.naming);
        let mut out = String::new();
        let _ = writeln!(out, "  module {}", type_name);
        for value in &enum_info.values {
            let variant = enum_variant_name(value, &self.manifest.naming);
            let _ = writeln!(out, "    {} = \"{}\"", variant, value);
        }
        let all_values = enum_info
            .values
            .iter()
            .map(|v| enum_variant_name(v, &self.manifest.naming))
            .collect::<Vec<_>>()
            .join(", ");
        let _ = writeln!(out, "    ALL = [{}].freeze", all_values);
        let _ = write!(out, "  end");
        Ok(out)
    }

    fn generate_composite_def(&self, composite: &CompositeInfo) -> Result<String, ScytheError> {
        let name = composite_type_name(&composite.sql_name, &self.manifest.naming);
        let mut out = String::new();
        if composite.fields.is_empty() {
            let _ = writeln!(out, "  {} = Data.define()", name);
        } else {
            let fields = composite
                .fields
                .iter()
                .map(|f| format!(":{}", f.name))
                .collect::<Vec<_>>()
                .join(", ");
            let _ = writeln!(out, "  {} = Data.define({})", name, fields);
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use scythe_core::analyzer::{AnalyzedColumn, AnalyzedParam, AnalyzedQuery, GroupByConfig};
    use scythe_core::parser::QueryCommand;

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
    fn test_grouped_ruby_tiny_tds_structs() {
        let backend = RubyTinyTdsBackend::new("mssql").unwrap();
        let query = make_grouped_query();
        let result = crate::generate_with_backend(&query, &backend).unwrap();

        let row_struct = result.row_struct.as_deref().unwrap();
        assert!(
            row_struct.contains("GetUsersWithOrdersChildRow = Data.define(:order_id, :total, :order_date)"),
            "missing child struct; got:\n{row_struct}"
        );
        assert!(
            row_struct.contains("GetUsersWithOrdersRow = Data.define(:id, :name, :email, :children)"),
            "missing parent struct; got:\n{row_struct}"
        );
        let child_pos = row_struct.find("GetUsersWithOrdersChildRow").unwrap();
        let parent_pos = row_struct.find("GetUsersWithOrdersRow = Data.define").unwrap();
        assert!(child_pos < parent_pos, "child struct must appear before parent struct");
    }

    #[test]
    fn test_grouped_ruby_tiny_tds_query_fn() {
        let backend = RubyTinyTdsBackend::new("mssql").unwrap();
        let query = make_grouped_query();
        let result = crate::generate_with_backend(&query, &backend).unwrap();

        let query_fn = result.query_fn.as_deref().unwrap();
        assert!(
            query_fn.contains("def self.get_users_with_orders(client)"),
            "missing fn; got:\n{query_fn}"
        );
        assert!(
            query_fn.contains("client.execute("),
            "must use client.execute; got:\n{query_fn}"
        );
        assert!(
            query_fn.contains("key = row[\"id\"]"),
            "must access key by string; got:\n{query_fn}"
        );
        assert!(query_fn.contains("_index = {}"), "must use _index; got:\n{query_fn}");
        assert!(
            query_fn.contains("GetUsersWithOrdersChildRow.new("),
            "must construct child struct; got:\n{query_fn}"
        );
        assert!(
            query_fn.contains("GetUsersWithOrdersRow.new(**e)"),
            "must fold into parent; got:\n{query_fn}"
        );
    }

    #[test]
    fn should_name_placeholders_without_touching_bracketed_identifiers() {
        let cases = [
            (
                "SELECT o.[a?b] AS value FROM orders o",
                "SELECT o.[a?b] AS value FROM orders o",
            ),
            (
                "SELECT [a $1] FROM t WHERE x = $2 AND y = $1",
                "SELECT [a $1] FROM t WHERE x = @p2 AND y = @p1",
            ),
        ];
        for (sql, expected) in cases {
            assert_eq!(named_placeholder_sql(sql), expected, "{sql}");
        }
    }

    #[test]
    fn test_grouped_ruby_tiny_tds_query_fn_keeps_bracketed_identifiers() {
        let backend = RubyTinyTdsBackend::new("mssql").unwrap();
        let mut query = make_grouped_query();
        query.sql = "SELECT u.id, u.name, u.email, o.id AS order_id, o.[a?b] AS value, o.created_at AS order_date\nFROM users u\nJOIN orders o ON o.user_id = u.id".to_string();
        query.params = Vec::new();
        let result = crate::generate_with_backend(&query, &backend).unwrap();

        let query_fn = result.query_fn.as_deref().unwrap();
        assert!(query_fn.contains("o.[a?b] AS value"), "got:\n{query_fn}");
        assert!(!query_fn.contains("@p"), "got:\n{query_fn}");
    }

    #[test]
    fn test_grouped_ruby_tiny_tds_query_fn_rewrites_only_placeholders() {
        let backend = RubyTinyTdsBackend::new("mssql").unwrap();
        let mut query = make_grouped_query();
        query.sql = "SELECT u.id, u.name, u.email, o.id AS order_id, o.total, o.created_at AS order_date, u.c$1 AS tagged\nFROM users u\nJOIN orders o ON o.user_id = u.id WHERE u.id = $2 AND o.id = $1".to_string();
        query.params = vec![
            AnalyzedParam {
                name: "order_id".to_string(),
                neutral_type: "int32".to_string(),
                position: 1,
                ..Default::default()
            },
            AnalyzedParam {
                name: "user_id".to_string(),
                neutral_type: "int32".to_string(),
                position: 2,
                ..Default::default()
            },
        ];
        let result = crate::generate_with_backend(&query, &backend).unwrap();

        let query_fn = result.query_fn.as_deref().unwrap();
        assert!(
            query_fn.contains("u.c$1 AS tagged"),
            "a `$1` after an identifier character is not a placeholder; got:\n{query_fn}"
        );
        assert!(
            query_fn.contains("WHERE u.id = @p2 AND o.id = @p1"),
            "placeholders keep their own numbers; got:\n{query_fn}"
        );
    }

    #[test]
    fn should_inline_every_parameter_type_as_a_nil_safe_coerced_literal() {
        let cases = [
            ("int32", false, "#{Integer(x)}"),
            ("int64", false, "#{Integer(x)}"),
            ("float64", false, "#{Float(x)}"),
            ("decimal", false, "#{BigDecimal(x.to_s).to_s('F')}"),
            ("bool", false, "#{(x ? 1 : 0)}"),
            ("string", false, "'#{client.escape(x)}'"),
            ("int32", true, "#{x.nil? ? 'NULL' : Integer(x)}"),
            ("decimal", true, "#{x.nil? ? 'NULL' : BigDecimal(x.to_s).to_s('F')}"),
            ("bool", true, "#{x.nil? ? 'NULL' : (x ? 1 : 0)}"),
            ("string", true, "#{x.nil? ? 'NULL' : \"'#{client.escape(x)}'\"}"),
        ];
        for (neutral_type, nullable, expected) in cases {
            assert_eq!(
                generate_inline_value(neutral_type, "x", nullable),
                expected,
                "{neutral_type} nullable={nullable}"
            );
        }
    }

    #[test]
    fn should_inline_params_only_at_real_placeholders() {
        let params = vec![
            ("int32".to_string(), "id".to_string(), false),
            ("string".to_string(), "name".to_string(), false),
        ];
        let cases = [
            (
                "SELECT * FROM t WHERE note = '@p1' AND id = $1",
                "SELECT * FROM t WHERE note = '@p1' AND id = #{Integer(id)}",
            ),
            (
                "SELECT [@p1] FROM t WHERE id = $1 AND name = $2",
                "SELECT [@p1] FROM t WHERE id = #{Integer(id)} AND name = '#{client.escape(name)}'",
            ),
            (
                "SELECT 'a#{x}' FROM t WHERE id = $1",
                "SELECT 'a\\#{x}' FROM t WHERE id = #{Integer(id)}",
            ),
            (
                "SELECT 1 FROM t WHERE name = $2 AND id = $1",
                "SELECT 1 FROM t WHERE name = '#{client.escape(name)}' AND id = #{Integer(id)}",
            ),
        ];
        for (sql, expected) in cases {
            assert_eq!(inline_params(sql, &params), expected, "{sql}");
        }
    }

    #[test]
    fn should_render_a_nullable_bool_parameter_as_null_in_the_generated_query() {
        let backend = RubyTinyTdsBackend::new("mssql").unwrap();
        let mut query = make_grouped_query();
        query.command = QueryCommand::Exec;
        query.group_by = None;
        query.sql = "UPDATE t SET active = $1".to_string();
        query.params = vec![AnalyzedParam {
            name: "flag".to_string(),
            neutral_type: "bool".to_string(),
            nullable: true,
            position: 1,
            ..Default::default()
        }];
        let result = crate::generate_with_backend(&query, &backend).unwrap();

        let query_fn = result.query_fn.as_deref().unwrap();
        assert!(
            query_fn.contains("SET active = #{flag.nil? ? 'NULL' : (flag ? 1 : 0)}"),
            "got:\n{query_fn}"
        );
    }
}
