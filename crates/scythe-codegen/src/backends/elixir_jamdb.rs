use scythe_backend::manifest::BackendManifest;
use scythe_backend::naming::{composite_type_name, enum_type_name, enum_variant_name, fn_name, to_snake_case};
use scythe_core::analyzer::{AnalyzedQuery, CompositeInfo, EnumInfo};
use scythe_core::errors::{ErrorCode, ScytheError};
use scythe_core::parser::QueryCommand;
use std::fmt::Write;

use crate::backend_trait::{CodegenBackend, ResolvedColumn, ResolvedParam};

const DEFAULT_MANIFEST_TOML: &str = include_str!("../../manifests/elixir-jamdb.toml");

pub struct ElixirJamdbBackend {
    manifest: BackendManifest,
}

impl ElixirJamdbBackend {
    pub fn new(engine: &str) -> Result<Self, ScytheError> {
        match engine {
            "oracle" => {}
            _ => {
                return Err(ScytheError::new(
                    ErrorCode::InvalidConfig,
                    format!("elixir-jamdb only supports Oracle, got engine '{}'", engine),
                ));
            }
        }
        let manifest = super::parse_manifest(DEFAULT_MANIFEST_TOML)?;
        Ok(Self { manifest })
    }
}

/// The Elixir expression converting one column's raw jamdb value into the type the generated
/// struct declares.
///
/// jamdb hands back an Oracle NUMBER as an Elixir **float**, whatever its scale -- probed against
/// Oracle 21c, a NUMBER primary key arrives as `1.0` and a NUMBER(10,2) as `99.99`. The manifest
/// declares those columns `integer()` and `Decimal.t()`, so assigning the raw value through
/// leaves the struct holding a float its own `@type` says is impossible. `Decimal.equal?/2`
/// refuses it outright ("implicit conversion of 99.99 to Decimal is not allowed"), which is how
/// this surfaced; the integer case is quieter and merely wrong.
///
/// `Decimal.from_float/1` rather than `Decimal.new/1`: `new` rejects a float argument for the
/// same reason `equal?` does. Both arms guard nil, since a nullable column arrives as nil.
fn jamdb_column_value_expr(neutral_type: &str, var: &str) -> String {
    match neutral_type {
        "int16" | "int32" | "int64" => format!("(if is_float({var}), do: trunc({var}), else: {var})"),
        "decimal" => format!("(if is_float({var}), do: Decimal.from_float({var}), else: {var})"),
        _ => var.to_string(),
    }
}

impl CodegenBackend for ElixirJamdbBackend {
    fn name(&self) -> &str {
        "elixir-jamdb"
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

    fn query_class_header(&self) -> String {
        "defmodule Scythe.Queries do".to_string()
    }

    fn file_footer(&self) -> String {
        "end".to_string()
    }

    fn generate_struct_decl(
        &self,
        struct_name: &str,
        query_name: &str,
        columns: &[ResolvedColumn],
    ) -> Result<String, ScytheError> {
        let mut out = String::new();
        let _ = writeln!(out, "defmodule {} do", struct_name);
        let _ = writeln!(out, "  @moduledoc \"Row type for {} queries.\"", query_name);
        let _ = writeln!(out);

        let _ = writeln!(out, "  @type t :: %__MODULE__{{");
        for (i, c) in columns.iter().enumerate() {
            let sep = if i + 1 < columns.len() { "," } else { "" };
            let _ = writeln!(out, "    {}: {}{}", c.field_name, c.full_type, sep);
        }
        let _ = writeln!(out, "  }}");

        let fields = columns
            .iter()
            .map(|c| format!(":{}", c.field_name))
            .collect::<Vec<_>>()
            .join(", ");
        let _ = writeln!(out, "  defstruct [{}]", fields);
        let _ = write!(out, "end");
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
        let sql = crate::sql_literal::escape_elixir_double_quoted(&super::rewrite_placeholders(
            &super::clean_sql_with_optional_dialect(
                &analyzed.sql,
                self.sql_dialect(),
                &analyzed.optional_params,
                &analyzed.params,
            )?,
            self.sql_dialect(),
            |n| format!(":{n}"),
        ));
        let mut out = String::new();

        let param_list = params
            .iter()
            .map(|p| p.field_name.clone())
            .collect::<Vec<_>>()
            .join(", ");
        let sep = if param_list.is_empty() { "" } else { ", " };

        let param_args = if params.is_empty() {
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

        let param_specs = if params.is_empty() {
            String::new()
        } else {
            let specs: Vec<String> = params
                .iter()
                .map(super::elixir_common::elixir_param_spec_type)
                .collect();
            format!(", {}", specs.join(", "))
        };

        let has_returning = sql.to_uppercase().contains("RETURNING");

        match &analyzed.command {
            QueryCommand::One | QueryCommand::Opt => {
                // ~keep :one keeps erroring on a missing row ({:error, :not_found});
                // :opt returns it as an absent value instead of an error (#192).
                let return_type = if matches!(analyzed.command, QueryCommand::Opt) {
                    format!("{{:ok, %{}{{}} | nil}} | {{:error, term()}}", struct_name)
                } else {
                    format!(
                        "{{:ok, %{}{{}}}} | {{:error, :not_found}} | {{:error, term()}}",
                        struct_name
                    )
                };
                let _ = writeln!(
                    out,
                    "@spec {}(DBConnection.conn(){}) :: {}",
                    func_name, param_specs, return_type
                );
            }
            QueryCommand::Many => {
                let _ = writeln!(
                    out,
                    "@spec {}(DBConnection.conn(){}) :: {{:ok, [%{}{{}}]}} | {{:error, term()}}",
                    func_name, param_specs, struct_name
                );
            }
            QueryCommand::Batch => {
                let batch_fn_name = format!("{}_batch", func_name);
                let _ = writeln!(
                    out,
                    "@spec {}(DBConnection.conn(), list()) :: :ok | {{:error, term()}}",
                    batch_fn_name
                );
                let _ = writeln!(out, "def {}(conn, items) do", batch_fn_name);
                let _ = writeln!(out, "  DBConnection.transaction(conn, fn tx_conn ->");
                let _ = writeln!(out, "    Enum.each(items, fn item ->");
                if params.len() > 1 {
                    let _ = writeln!(
                        out,
                        "      DBConnection.execute(tx_conn, %Jamdb.Oracle.Query{{statement: \"{}\"}}, Tuple.to_list(item))",
                        sql
                    );
                } else if params.len() == 1 {
                    let _ = writeln!(
                        out,
                        "      DBConnection.execute(tx_conn, %Jamdb.Oracle.Query{{statement: \"{}\"}}, [item])",
                        sql
                    );
                } else {
                    let _ = writeln!(
                        out,
                        "      DBConnection.execute(tx_conn, %Jamdb.Oracle.Query{{statement: \"{}\"}}, [])",
                        sql
                    );
                }
                let _ = writeln!(out, "    end)");
                let _ = writeln!(out, "  end)");
                let _ = write!(out, "end");
                return Ok(out);
            }
            QueryCommand::Exec => {
                let _ = writeln!(
                    out,
                    "@spec {}(DBConnection.conn(){}) :: :ok | {{:error, term()}}",
                    func_name, param_specs
                );
            }
            QueryCommand::ExecResult | QueryCommand::ExecRows => {
                let _ = writeln!(
                    out,
                    "@spec {}(DBConnection.conn(){}) :: {{:ok, non_neg_integer()}} | {{:error, term()}}",
                    func_name, param_specs
                );
            }
            QueryCommand::Grouped => {
                unreachable!("grouped queries are routed to generate_grouped_query_fn")
            }
        }
        let _ = writeln!(out, "def {}(conn{}{}) do", func_name, sep, param_list);

        let not_found_arm = if matches!(analyzed.command, QueryCommand::Opt) {
            "    {:ok, _query, %{rows: []}} -> {:ok, nil}"
        } else {
            "    {:ok, _query, %{rows: []}} -> {:error, :not_found}"
        };

        match &analyzed.command {
            QueryCommand::One | QueryCommand::Opt => {
                if has_returning {
                    let out_type_atoms: Vec<&str> = columns
                        .iter()
                        .map(|col| match col.neutral_type.as_str() {
                            "int32" | "int64" => ":integer",
                            "string" | "uuid" | "bytes" => ":varchar",
                            "date" | "datetime" | "datetime_tz" => ":date",
                            _ => ":number",
                        })
                        .collect();
                    let out_tuples: Vec<String> = out_type_atoms.iter().map(|t| format!("{{:out, {}}}", t)).collect();

                    let into_placeholders: Vec<String> = (0..columns.len())
                        .map(|i| format!(":{}", params.len() + i + 1))
                        .collect();
                    let full_sql = format!("{} INTO {}", sql, into_placeholders.join(", "));

                    let all_args = if params.is_empty() {
                        format!("[{}]", out_tuples.join(", "))
                    } else {
                        let input_args: Vec<String> = params.iter().map(|p| p.field_name.clone()).collect();
                        format!("[{}, {}]", input_args.join(", "), out_tuples.join(", "))
                    };

                    let _ = writeln!(
                        out,
                        "  case DBConnection.execute(conn, %Jamdb.Oracle.Query{{statement: \"{}\"}}, {}) do",
                        full_sql, all_args
                    );
                    // ~keep board #223: `RETURNING ... INTO` comes back COLUMN-wise, one
                    // single-element list per OUT parameter -- probed against Oracle 21c,
                    // `INSERT ... RETURNING id, name INTO :2, :3` yields
                    // `%{rows: [[1], ["Alice"]], num_rows: 2}`, not `[[1, "Alice"]]`. Matching
                    // `[row | _]` here would bind `row` to `[id]` and destructure the first
                    // column into every field. A plain SELECT *is* row-wise, which is why only
                    // this branch transposes.
                    let _ = writeln!(out, "    {{:ok, _query, %{{rows: rows}}}} when rows != [] ->");
                    let field_vars = columns
                        .iter()
                        .map(|c| c.field_name.clone())
                        .collect::<Vec<_>>()
                        .join(", ");
                    let _ = writeln!(out, "      [{}] = Enum.map(rows, &hd/1)", field_vars);
                    let struct_fields = columns
                        .iter()
                        .map(|c| {
                            format!(
                                "{}: {}",
                                c.field_name,
                                jamdb_column_value_expr(&c.neutral_type, &c.field_name)
                            )
                        })
                        .collect::<Vec<_>>()
                        .join(", ");
                    let _ = writeln!(out, "      {{:ok, %{}{{{}}}}}", struct_name, struct_fields);
                    let _ = writeln!(out, "{}", not_found_arm);
                    let _ = writeln!(out, "    {{:error, err}} -> {{:error, err}}");
                    let _ = writeln!(out, "  end");
                } else {
                    let _ = writeln!(
                        out,
                        "  case DBConnection.execute(conn, %Jamdb.Oracle.Query{{statement: \"{}\"}}, {}) do",
                        sql, param_args
                    );
                    let _ = writeln!(out, "    {{:ok, _query, %{{rows: [row | _]}}}} ->");

                    let field_vars = columns
                        .iter()
                        .map(|c| c.field_name.clone())
                        .collect::<Vec<_>>()
                        .join(", ");
                    let _ = writeln!(out, "      [{}] = row", field_vars);

                    let struct_fields = columns
                        .iter()
                        .map(|c| {
                            format!(
                                "{}: {}",
                                c.field_name,
                                jamdb_column_value_expr(&c.neutral_type, &c.field_name)
                            )
                        })
                        .collect::<Vec<_>>()
                        .join(", ");
                    let _ = writeln!(out, "      {{:ok, %{}{{{}}}}}", struct_name, struct_fields);
                    let _ = writeln!(out, "{}", not_found_arm);
                    let _ = writeln!(out, "    {{:error, err}} -> {{:error, err}}");
                    let _ = writeln!(out, "  end");
                }
            }
            QueryCommand::Many => {
                let _ = writeln!(
                    out,
                    "  case DBConnection.execute(conn, %Jamdb.Oracle.Query{{statement: \"{}\"}}, {}) do",
                    sql, param_args
                );
                let _ = writeln!(out, "    {{:ok, _query, %{{rows: rows}}}} when is_list(rows) ->");

                let field_vars = columns
                    .iter()
                    .map(|c| c.field_name.clone())
                    .collect::<Vec<_>>()
                    .join(", ");
                let struct_fields = columns
                    .iter()
                    .map(|c| {
                        format!(
                            "{}: {}",
                            c.field_name,
                            jamdb_column_value_expr(&c.neutral_type, &c.field_name)
                        )
                    })
                    .collect::<Vec<_>>()
                    .join(", ");

                let _ = writeln!(out, "      results = Enum.map(rows, fn row ->");
                let _ = writeln!(out, "        [{}] = row", field_vars);
                let _ = writeln!(out, "        %{}{{{}}}", struct_name, struct_fields);
                let _ = writeln!(out, "      end)");
                let _ = writeln!(out, "      {{:ok, results}}");
                let _ = writeln!(out, "    {{:error, err}} -> {{:error, err}}");
                let _ = writeln!(out, "  end");
            }
            QueryCommand::Exec => {
                let _ = writeln!(
                    out,
                    "  case DBConnection.execute(conn, %Jamdb.Oracle.Query{{statement: \"{}\"}}, {}) do",
                    sql, param_args
                );
                let _ = writeln!(out, "    {{:ok, _query, _result}} -> :ok");
                let _ = writeln!(out, "    {{:error, err}} -> {{:error, err}}");
                let _ = writeln!(out, "  end");
            }
            QueryCommand::ExecResult | QueryCommand::ExecRows => {
                let _ = writeln!(
                    out,
                    "  case DBConnection.execute(conn, %Jamdb.Oracle.Query{{statement: \"{}\"}}, {}) do",
                    sql, param_args
                );
                let _ = writeln!(out, "    {{:ok, _query, %{{num_rows: n}}}} -> {{:ok, n}}");
                let _ = writeln!(out, "    {{:error, err}} -> {{:error, err}}");
                let _ = writeln!(out, "  end");
            }
            QueryCommand::Batch | QueryCommand::Grouped => unreachable!(),
        }

        let _ = write!(out, "end");
        Ok(out)
    }

    fn generate_enum_def(&self, enum_info: &EnumInfo) -> Result<String, ScytheError> {
        let type_name = enum_type_name(&enum_info.sql_name, &self.manifest.naming);
        let mut out = String::new();
        let _ = writeln!(out, "defmodule {} do", type_name);
        let _ = writeln!(out, "  @moduledoc \"Enum type for {}.\"", enum_info.sql_name);
        let _ = writeln!(out);
        let _ = writeln!(out, "  @type t :: String.t()");
        let _ = writeln!(out);
        for value in &enum_info.values {
            let variant = enum_variant_name(value, &self.manifest.naming);
            let _ = writeln!(out, "  @spec {}() :: String.t()", to_snake_case(&variant));
            let _ = writeln!(out, "  def {}(), do: \"{}\"", to_snake_case(&variant), value);
        }
        let values_list = enum_info
            .values
            .iter()
            .map(|v| format!("\"{}\"", v))
            .collect::<Vec<_>>()
            .join(", ");
        let _ = writeln!(out, "  @spec values() :: [String.t()]");
        let _ = writeln!(out, "  def values, do: [{}]", values_list);
        let _ = write!(out, "end");
        Ok(out)
    }

    fn generate_composite_def(&self, composite: &CompositeInfo) -> Result<String, ScytheError> {
        let name = composite_type_name(&composite.sql_name, &self.manifest.naming);
        let mut out = String::new();
        let _ = writeln!(out, "defmodule {} do", name);
        let _ = writeln!(out, "  @moduledoc \"Composite type for {}.\"", composite.sql_name);
        let _ = writeln!(out);
        if composite.fields.is_empty() {
            let _ = writeln!(out, "  @type t :: %__MODULE__{{}}");
            let _ = writeln!(out);
            let _ = writeln!(out, "  defstruct []");
        } else {
            let _ = writeln!(out, "  @type t :: %__MODULE__{{");
            for (i, f) in composite.fields.iter().enumerate() {
                let sep = if i + 1 < composite.fields.len() { "," } else { "" };
                let _ = writeln!(out, "    {}: term(){}", to_snake_case(&f.name), sep);
            }
            let _ = writeln!(out, "  }}");
            let _ = writeln!(out);
            let fields = composite
                .fields
                .iter()
                .map(|f| format!(":{}", to_snake_case(&f.name)))
                .collect::<Vec<_>>()
                .join(", ");
            let _ = writeln!(out, "  defstruct [{}]", fields);
        }
        let _ = write!(out, "end");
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
        let mut out = String::new();

        let _ = writeln!(out, "defmodule {} do", child_struct_name);
        let _ = writeln!(out, "  @moduledoc \"Child row type for grouped query.\"");
        let _ = writeln!(out);
        let _ = writeln!(out, "  @type t :: %__MODULE__{{");
        for (i, c) in child_columns.iter().enumerate() {
            let sep = if i + 1 < child_columns.len() { "," } else { "" };
            let _ = writeln!(out, "    {}: {}{}", c.field_name, c.full_type, sep);
        }
        let _ = writeln!(out, "  }}");
        let child_fields = child_columns
            .iter()
            .map(|c| format!(":{}", c.field_name))
            .collect::<Vec<_>>()
            .join(", ");
        let _ = writeln!(out, "  defstruct [{}]", child_fields);
        let _ = writeln!(out, "end");
        let _ = writeln!(out);

        let _ = writeln!(out, "defmodule {} do", parent_struct_name);
        let _ = writeln!(out, "  @moduledoc \"Parent row type for grouped query.\"");
        let _ = writeln!(out);
        let _ = writeln!(out, "  @type t :: %__MODULE__{{");
        for c in parent_columns.iter() {
            let _ = writeln!(out, "    {}: {},", c.field_name, c.full_type);
        }
        let _ = writeln!(out, "    children: [{}.t()]", child_struct_name);
        let _ = writeln!(out, "  }}");
        let parent_fields = parent_columns
            .iter()
            .map(|c| format!(":{}", c.field_name))
            .collect::<Vec<_>>()
            .join(", ");
        // ~keep an alias-qualified `@group_by` (e.g. `u.id`) is accepted by the
        // core parser but can resolve to zero parent columns; without this guard
        // the join above produces an empty string and this line becomes the
        // syntactically invalid `defstruct [, :children]` (#202).
        let defstruct_fields = if parent_fields.is_empty() {
            ":children".to_string()
        } else {
            format!("{}, :children", parent_fields)
        };
        let _ = writeln!(out, "  defstruct [{}]", defstruct_fields);
        let _ = write!(out, "end");
        Ok(out)
    }

    fn generate_grouped_query_fn(
        &self,
        request: &crate::backend_trait::GroupedQueryFn<'_>,
    ) -> Result<String, ScytheError> {
        let analyzed = request.analyzed;
        let parent_struct_name = request.parent_struct_name;
        let child_struct_name = request.child_struct_name;
        let all_columns = request.all_columns;
        let parent_columns = request.parent_columns;
        let child_columns = request.child_columns;
        let params = request.params;
        let key_column = request.key_column;

        let func_name = fn_name(&analyzed.name, &self.manifest.naming);
        let key_field = to_snake_case(key_column);
        let sql = crate::sql_literal::escape_elixir_double_quoted(&super::rewrite_placeholders(
            &super::clean_sql_with_optional_dialect(
                &analyzed.sql,
                self.sql_dialect(),
                &analyzed.optional_params,
                &analyzed.params,
            )?,
            self.sql_dialect(),
            |n| format!(":{n}"),
        ));
        let mut out = String::new();

        let param_list = params
            .iter()
            .map(|p| p.field_name.clone())
            .collect::<Vec<_>>()
            .join(", ");
        let sep = if param_list.is_empty() { "" } else { ", " };
        let param_args = if params.is_empty() {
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
        let param_specs = if params.is_empty() {
            String::new()
        } else {
            format!(
                ", {}",
                params
                    .iter()
                    .map(super::elixir_common::elixir_param_spec_type)
                    .collect::<Vec<_>>()
                    .join(", ")
            )
        };

        let all_field_vars = all_columns
            .iter()
            .map(|c| c.field_name.clone())
            .collect::<Vec<_>>()
            .join(", ");
        let child_struct_fields = child_columns
            .iter()
            .map(|c| {
                format!(
                    "{}: {}",
                    c.field_name,
                    jamdb_column_value_expr(&c.neutral_type, &c.field_name)
                )
            })
            .collect::<Vec<_>>()
            .join(", ");
        let parent_struct_fields = parent_columns
            .iter()
            .map(|c| {
                format!(
                    "{}: {}",
                    c.field_name,
                    jamdb_column_value_expr(&c.neutral_type, &c.field_name)
                )
            })
            .collect::<Vec<_>>()
            .join(", ");

        let child_init = format!("%{}{{{}}}", child_struct_name, child_struct_fields);
        let parent_init = format!("%{}{{{}, children: [child]}}", parent_struct_name, parent_struct_fields);

        let _ = writeln!(
            out,
            "@spec {}(DBConnection.conn(){}) :: {{:ok, [%{}{{}}]}} | {{:error, term()}}",
            func_name, param_specs, parent_struct_name
        );
        let _ = writeln!(out, "def {}(conn{}{}) do", func_name, sep, param_list);
        let _ = writeln!(
            out,
            "  case DBConnection.execute(conn, %Jamdb.Oracle.Query{{statement: \"{}\"}}, {}) do",
            sql, param_args
        );
        let _ = writeln!(out, "    {{:ok, _query, %{{rows: rows}}}} when is_list(rows) ->");
        let _ = writeln!(
            out,
            "      {{order, acc}} = Enum.reduce(rows, {{[], %{{}}}}, fn row, {{order, acc}} ->"
        );
        let _ = writeln!(out, "        [{}] = row", all_field_vars);
        let _ = writeln!(out, "        child = {}", child_init);
        let _ = writeln!(out, "        if Map.has_key?(acc, {}) do", key_field);
        let _ = writeln!(
            out,
            "          {{order, Map.update!(acc, {}, fn p -> %{{p | children: [child | p.children]}} end)}}",
            key_field
        );
        let _ = writeln!(out, "        else");
        let _ = writeln!(out, "          parent = {}", parent_init);
        let _ = writeln!(
            out,
            "          {{[{} | order], Map.put(acc, {}, parent)}}",
            key_field, key_field
        );
        let _ = writeln!(out, "        end");
        let _ = writeln!(out, "      end)");
        let _ = writeln!(out, "      result = Enum.map(Enum.reverse(order), fn key ->");
        let _ = writeln!(out, "        parent = Map.fetch!(acc, key)");
        let _ = writeln!(out, "        %{{parent | children: Enum.reverse(parent.children)}}");
        let _ = writeln!(out, "      end)");
        let _ = writeln!(out, "      {{:ok, result}}");
        let _ = writeln!(out, "    {{:error, err}} -> {{:error, err}}");
        let _ = writeln!(out, "  end");
        let _ = write!(out, "end");
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use scythe_core::analyzer::{AnalyzedColumn, AnalyzedQuery, GroupByConfig};
    use scythe_core::parser::QueryCommand;

    use super::ElixirJamdbBackend;
    use crate::generate_with_backend;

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
            aq.sql = "SELECT u.id, u.name, u.email, o.id AS order_id, o.total, o.created_at AS order_date\n\
                  FROM users u JOIN orders o ON o.user_id = u.id"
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

    #[test]
    fn test_grouped_jamdb_structs() {
        let backend = ElixirJamdbBackend::new("oracle").unwrap();
        let query = make_grouped_query();
        let result = generate_with_backend(&query, &backend).unwrap();

        let row_struct = result.row_struct.as_deref().unwrap();

        assert!(
            row_struct.contains("defmodule GetUsersWithOrdersChildRow do"),
            "missing child defmodule; got:\n{row_struct}"
        );
        assert!(
            row_struct.contains("order_id: integer()"),
            "child struct missing order_id; got:\n{row_struct}"
        );
        assert!(
            row_struct.contains("total: Decimal.t() | nil"),
            "child struct missing nullable total; got:\n{row_struct}"
        );
        assert!(
            row_struct.contains("defmodule GetUsersWithOrdersRow do"),
            "missing parent defmodule; got:\n{row_struct}"
        );
        assert!(
            row_struct.contains("children: [GetUsersWithOrdersChildRow.t()]"),
            "parent struct missing children field; got:\n{row_struct}"
        );
        let child_pos = row_struct.find("GetUsersWithOrdersChildRow do").unwrap();
        let parent_pos = row_struct.find("GetUsersWithOrdersRow do").unwrap();
        assert!(child_pos < parent_pos, "child struct must appear before parent struct");
    }

    #[test]
    fn test_grouped_jamdb_query_fn() {
        let backend = ElixirJamdbBackend::new("oracle").unwrap();
        let query = make_grouped_query();
        let result = generate_with_backend(&query, &backend).unwrap();

        let query_fn = result.query_fn.as_deref().unwrap();

        assert!(
            query_fn.contains("def get_users_with_orders(conn) do"),
            "missing fn head; got:\n{query_fn}"
        );
        // ~keep board #223: `Jamdb.Oracle.query/3` wraps `sql_query/3`, which sends a
        // `{:sql_query, ...}` GenServer call only a raw connection process answers. What
        // `Jamdb.Oracle.start_link/1` returns is a DBConnection *pool*, which has no matching
        // `handle_call/3` clause, so every generated function raised FunctionClauseError on
        // first use. This assertion pinned the broken call, so it had to change with the fix.
        assert!(
            query_fn.contains("DBConnection.execute(conn, %Jamdb.Oracle.Query{statement:"),
            "fn must execute through the DBConnection pool; got:\n{query_fn}"
        );
        assert!(
            query_fn.contains("Enum.reduce(rows,"),
            "fn must use Enum.reduce for fold; got:\n{query_fn}"
        );
        assert!(
            query_fn.contains("Map.update!"),
            "fn must use Map.update! to append children; got:\n{query_fn}"
        );
        assert!(
            query_fn.contains("{:ok, result}"),
            "fn must return {{:ok, result}}; got:\n{query_fn}"
        );
    }
}
