pub mod backend_options;
pub mod backend_trait;
pub mod backends;
pub mod overrides;
pub mod provenance;
pub mod resolve;
mod result_names;
pub mod sql_literal;
mod system_types;
pub mod validation;

pub use backend_trait::{
    CodegenBackend, RbsEnumInfo, RbsGenerationContext, RbsQueryInfo, ResolvedColumn, ResolvedParam,
};
pub use backends::get_backend;
pub use overrides::TypeOverride;

use ahash::AHashSet;
use scythe_backend::manifest::BackendManifest;
use scythe_backend::naming::{NamingConfig, apply_case, row_struct_name, sanitize_for_identifier, to_pascal_case};

use scythe_core::analyzer::{AnalyzedColumn, AnalyzedQuery, CompositeInfo, EnumInfo, NestedStructInfo};
use scythe_core::errors::{ErrorCode, ScytheError};
use scythe_core::parser::QueryCommand;

/// SQL-level name of the field every `generate_grouped_structs`
/// implementation synthesizes on a `:grouped` query's parent struct to hold
/// the folded child rows. Named once here so the collision guard in
/// [`generate_with_backend_and_overrides`] and each backend's synthesized
/// field agree on what name they're both talking about (#188).
const GROUPED_CHILDREN_FIELD: &str = "children";

#[derive(Debug, Clone, Default)]
#[non_exhaustive]
pub struct GeneratedCode {
    pub query_fn: Option<String>,
    pub row_struct: Option<String>,
    pub model_struct: Option<String>,
    pub enum_def: Option<String>,
    /// Nested-aggregate struct definitions this query needs, one entry per
    /// [`scythe_core::analyzer::NestedStructInfo`] the backend opted into.
    ///
    /// Kept out of `model_struct` (where composites go) because these have
    /// to be deduplicated *across* the queries written into one file: two
    /// queries can legitimately derive the same struct name, and emitting
    /// the definition twice is E0428 in Rust and a redeclaration in every
    /// other target. `model_struct` is already a rendered blob with no
    /// identity attached, so the name has to survive alongside the code for
    /// the writer to dedupe on. See `scythe-cli`'s `generate_for_backend`.
    pub nested_struct_defs: Vec<NestedStructDef>,
    /// One entry per column [`degrade_unsupported_nested_structs`] rewrote
    /// because `backend` did not opt the referenced struct into
    /// [`CodegenBackend::generate_nested_struct_def`] (GH #147).
    ///
    /// Populated even though the rewrite itself is not an error. Counting by
    /// all 102 manifests overstates the reach: `catalog_has_nested_aggregates`
    /// (`scythe-core`, `analyzer/expressions.rs`) only infers a nested
    /// aggregate for the PostgreSQL dialect on a postgresql-family engine --
    /// Redshift and DuckDB are excluded by name even though `SqlDialect`
    /// maps them onto PostgreSQL -- so only the **19** postgresql-engine
    /// manifests can reach this code at all. Of those, 4 build a real struct
    /// (`generate_nested_struct_def`), 9 keep the array shape via
    /// `json_array` (including `ruby-pg`, as of GH #147's fix -- its
    /// `ruby_coercion` now genuinely decodes JSON, so the `json_array`
    /// marker is honest there too), and **6** collapse to plain `json`:
    /// csharp-npgsql, java-jdbc, java-r2dbc, kotlin-exposed, kotlin-jdbc and
    /// kotlin-r2dbc. Failing those 6 by default would break working setups.
    /// But the rewrite is a
    /// silent narrowing (a structured row collapses to an opaque JSON
    /// string or array scalar a caller must parse itself), and before this
    /// field existed nothing told the caller it happened at all: `scythe
    /// generate` exited 0 either way. A caller (`scythe-cli`) is expected to
    /// turn each entry into a reported finding; see
    /// [`degrade_unsupported_nested_structs`]'s doc comment for exactly what
    /// each field means.
    pub degraded_nested_structs: Vec<NestedStructDegradation>,
    /// Backend support declarations this query needs (a runtime helper function, for
    /// example), from [`CodegenBackend::generate_support_defs`].
    ///
    /// Deduplicated by [`NestedStructDef::name`] across the queries written into one
    /// file, exactly like `nested_struct_defs`, so every query that needs the same helper
    /// can carry it and the file still declares it once.
    pub support_defs: Vec<NestedStructDef>,
    /// The composite declarations `model_struct` ends with, one per type, named
    /// by its SQL name. A file writer declares each once across its queries and
    /// takes the rest of `model_struct` from [`Self::table_model`].
    pub composite_defs: Vec<NestedStructDef>,
}

impl GeneratedCode {
    /// `model_struct` without the composite declarations in `composite_defs`:
    /// the `SELECT *` model of a table, if the query has one.
    #[must_use]
    pub fn table_model(&self) -> Option<&str> {
        let model = self.model_struct.as_deref()?;
        if self.composite_defs.is_empty() {
            return Some(model);
        }
        let composites = join_defs(&self.composite_defs);
        if model == composites {
            return None;
        }
        Some(
            model
                .strip_suffix(composites.as_str())
                .and_then(|rest| rest.strip_suffix("\n\n"))
                .unwrap_or(model),
        )
    }

    /// Build a `GeneratedCode` from [`Default`], assigning fields inside
    /// `init`.
    ///
    /// `#[non_exhaustive]` forbids a struct literal outside this crate --
    /// including with `..Default::default()` -- so downstream crates
    /// (`scythe-cli`, and anyone embedding the generator) have no other way
    /// to construct one. Mirrors
    /// [`scythe_core::analyzer::AnalyzedQuery::build`], and keeping
    /// construction a single expression avoids clippy's
    /// `field_reassign_with_default`.
    ///
    /// ```
    /// use scythe_codegen::GeneratedCode;
    ///
    /// let code = GeneratedCode::build(|c| {
    ///     c.query_fn = Some("fn get_user() {}".to_string());
    /// });
    /// assert!(code.row_struct.is_none());
    /// ```
    #[must_use]
    pub fn build(init: impl FnOnce(&mut Self)) -> Self {
        let mut code = Self::default();
        init(&mut code);
        code
    }
}

/// One rendered nested-aggregate struct definition, paired with the name it
/// declares so file writers can deduplicate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NestedStructDef {
    /// snake_case name from [`scythe_core::analyzer::NestedStructInfo::name`],
    /// which is unique per (name, shape) within one query.
    pub name: String,
    /// The backend's rendered definition.
    pub code: String,
}

/// One nested-aggregate column [`degrade_unsupported_nested_structs`]
/// rewrote to a scalar JSON fallback because `backend` could not construct
/// a real struct for it. See [`GeneratedCode::degraded_nested_structs`] for
/// why this is surfaced at all rather than left as an internal rewrite
/// (GH #147).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NestedStructDegradation {
    /// SQL-level name of the rewritten column
    /// ([`scythe_core::analyzer::AnalyzedColumn::name`]).
    pub column: String,
    /// PascalCase name of the struct that could not be generated -- matches
    /// [`nested_struct_shape`]'s decoded `name`, not the snake_case
    /// [`scythe_core::analyzer::NestedStructInfo::name`] it was cased from.
    pub struct_name: String,
    /// The neutral type the column was rewritten to: `"json"` or, when the
    /// manifest declares the `json_array` scalar and the shape was an
    /// array, `"json_array"`.
    pub fallback_type: &'static str,
    /// [`scythe_backend::manifest::BackendManifest::name`] of the backend
    /// that declined the struct.
    pub backend: String,
}

/// Simple singularization: remove trailing 's'.
pub fn singularize(name: &str) -> String {
    if let Some(stem) = name.strip_suffix("ies") {
        format!("{stem}y")
    } else if name.ends_with("sses")
        || name.ends_with("shes")
        || name.ends_with("ches")
        || name.ends_with("xes")
        || name.ends_with("zes")
        || name.ends_with("ses")
    {
        name[..name.len() - 2].to_string()
    } else if name.ends_with('s') && !name.ends_with("ss") {
        name[..name.len() - 1].to_string()
    } else {
        name.to_string()
    }
}

/// Get the manifest for a backend. Defaults to PostgreSQL engine.
pub fn get_manifest_for_backend(backend_name: &str) -> Result<BackendManifest, ScytheError> {
    let backend = get_backend(backend_name, "postgresql")?;
    Ok(backend.manifest().clone())
}

/// The type name a `SELECT *` model is declared under *and* referenced by.
///
/// The single source of truth for #164. Both sides of that defect now call
/// this: [`determine_struct_name`] below, which decides what the generated
/// query function references, and [`CodegenBackend::generate_model_struct`],
/// which decides what gets declared. There is no longer a second derivation
/// for them to drift apart from.
///
/// Deliberately does not apply [`row_struct_name`]'s `row_suffix`. The
/// suffix exists to keep a per-query row type (`GetActiveUsersRow`) from
/// colliding with the query function that returns it; a table model is not
/// a per-query type, and suffixing it would make `SELECT * FROM users`
/// declare `UserRow` — the very name a query named `User` already claims.
///
/// `table_name` reaches here from `analyzed.source_table`, which is not
/// guaranteed to already be an identifier: `SELECT * FROM app.widgets`
/// carries the schema-qualifying `.` straight through
/// `detect_select_star_source` (unlike a query's `@name`, which the parser
/// already validates as letters/digits/underscore only), and `apply_case`
/// alone does not remove it -- the same shape as `enum_type_name`'s #136,
/// just for a model struct instead of an enum. Routed through the same
/// [`sanitize_for_identifier`] before singularizing and casing, so the `.`
/// becomes `_` before either runs.
pub fn model_struct_name(table_name: &str, naming: &NamingConfig) -> String {
    let sanitized = sanitize_for_identifier(table_name);
    apply_case(&singularize(&sanitized), &naming.struct_case).into_owned()
}

/// The row type a query shares with other queries through `-- @row <TypeName>`, when the
/// backend supports named row types.
///
/// Only the TypeScript backends honour `@row` today (`manifest.backend.language ==
/// "typescript"`). For every other backend the annotation is ignored and the query keeps its
/// own per-query row type, so a project generating several languages from one query file
/// still generates all of them.
///
/// The name is used verbatim: it was spelled out by the user, so no case conversion or row
/// suffix is applied, unlike a name derived from `@name`.
pub fn named_row_type(analyzed: &AnalyzedQuery, manifest: &BackendManifest) -> Option<String> {
    if !honours_named_rows(manifest) {
        return None;
    }
    analyzed.row_name.clone()
}

/// Whether a backend with `manifest` generates the row type a query names with `-- @row`.
pub fn honours_named_rows(manifest: &BackendManifest) -> bool {
    manifest.backend.language == "typescript"
}

// Names TypeScript reserves for its predefined types: `interface string {}` is a compile error
// (TS2427) although `string` is no reserved word.
const TS_PREDEFINED_TYPE_NAMES: [&str; 12] = [
    "any",
    "bigint",
    "boolean",
    "never",
    "null",
    "number",
    "object",
    "string",
    "symbol",
    "undefined",
    "unknown",
    "void",
];

// Contextual keywords of TypeScript. They are legal type names, but the generated modules use
// them as modifiers and clause keywords (`export async function`, `import type { .. } from`,
// `as const`), so a shared type of the same name would make the module-level scan for the
// shared types a module references mistake those uses for references.
const TS_CONTEXTUAL_KEYWORDS: [&str; 20] = [
    "abstract",
    "accessor",
    "as",
    "asserts",
    "assert",
    "async",
    "constructor",
    "declare",
    "from",
    "get",
    "global",
    "infer",
    "keyof",
    "of",
    "readonly",
    "satisfies",
    "set",
    "type",
    "unique",
    "using",
];

// Global types the TypeScript backends name in emitted signatures and row types. An
// `export interface` of the same name shadows the global throughout the module (`Promise` makes
// `Promise<Row>` fail with TS2315).
const TS_EMITTED_GLOBAL_TYPE_NAMES: [&str; 8] = [
    "Array",
    "Buffer",
    "Date",
    "Map",
    "Pick",
    "Promise",
    "Record",
    "Uint8Array",
];

// Reject a `-- @row` name the target language cannot declare a type under, or that a name the
// generated module already binds or uses would shadow.
//
// The name is emitted verbatim (see [`named_row_type`]), so `@row class` would otherwise write
// `export interface class` and fail only when the generated file is compiled. A TypeScript
// manifest lists its reserved words in `[naming] reserved_bindings`; the predefined type names
// are rejected as well, and so is any name the backend's file header imports or declares
// (`@row PoolClient` against `import type { PoolClient } from "pg"`).
fn check_named_row_type_name(analyzed: &AnalyzedQuery, backend: &dyn CodegenBackend) -> Result<(), ScytheError> {
    let manifest = backend.manifest();
    let Some(name) = named_row_type(analyzed, manifest) else {
        return Ok(());
    };
    let is_reserved = manifest.naming.reserved_bindings.contains(&name)
        || TS_PREDEFINED_TYPE_NAMES.contains(&name.as_str())
        || TS_CONTEXTUAL_KEYWORDS.contains(&name.as_str());
    if is_reserved {
        return Err(ScytheError::invalid_annotation(format!(
            "@row '{name}' (query '{}') is a reserved or contextual keyword in TypeScript and cannot name a type; \
             choose another name, \
             e.g. `{}Row`",
            analyzed.name,
            to_pascal_case(&name)
        )));
    }
    if TS_EMITTED_GLOBAL_TYPE_NAMES.contains(&name.as_str()) {
        return Err(ScytheError::invalid_annotation(format!(
            "@row '{name}' (query '{}') would shadow the global `{name}` type that the generated signatures use; \
             choose another name, e.g. `{}Row`",
            analyzed.name,
            to_pascal_case(&name)
        )));
    }
    if header_bindings(&backend.file_header()).contains(&name) {
        return Err(ScytheError::invalid_annotation(format!(
            "@row '{name}' (query '{}') is a name the generated module already imports or declares; choose \
             another name, e.g. `{}Row`",
            analyzed.name,
            to_pascal_case(&name)
        )));
    }
    Ok(())
}

// The names a generated file header binds: what its `import` statements bring in (named,
// default and namespace imports, after any `as`) and what its top-level `function`, `const`,
// `class`, `interface` and `type` declarations declare.
fn header_bindings(header: &str) -> AHashSet<String> {
    let identifier = |text: &str| -> String {
        text.trim()
            .chars()
            .take_while(|c| c.is_alphanumeric() || matches!(c, '_' | '$'))
            .collect()
    };
    let mut bindings = AHashSet::new();
    for line in header.lines() {
        if let Some(import) = line.strip_prefix("import ") {
            let import = import.strip_prefix("type ").unwrap_or(import);
            let clause = import.split(" from ").next().unwrap_or(import);
            if let Some((_, rest)) = clause.split_once('{')
                && let Some((named, _)) = rest.split_once('}')
            {
                for entry in named.split(',') {
                    let entry = entry.trim().strip_prefix("type ").unwrap_or(entry.trim());
                    bindings.insert(identifier(entry.rsplit(" as ").next().unwrap_or(entry)));
                }
            }
            let default = clause.split('{').next().unwrap_or(clause).trim().trim_end_matches(',');
            if !default.is_empty() {
                bindings.insert(identifier(default.rsplit(" as ").next().unwrap_or(default)));
            }
            continue;
        }
        let declaration = line.strip_prefix("export ").unwrap_or(line);
        let declaration = declaration.strip_prefix("async ").unwrap_or(declaration);
        if let Some((keyword, rest)) = declaration.split_once(' ')
            && matches!(keyword, "function" | "const" | "let" | "class" | "interface" | "type")
        {
            bindings.insert(identifier(rest));
        }
    }
    bindings.remove("");
    bindings
}

// Determine the struct name for a query (named row, model struct or row struct).
fn determine_struct_name(analyzed: &AnalyzedQuery, manifest: &BackendManifest) -> String {
    if let Some(named) = named_row_type(analyzed, manifest) {
        named
    } else if let Some(ref table_name) = analyzed.source_table {
        model_struct_name(table_name, &manifest.naming)
    } else {
        row_struct_name(&analyzed.name, &manifest.naming)
    }
}

/// Generate code using a specific backend.
pub fn generate_with_backend(
    analyzed: &AnalyzedQuery,
    backend: &dyn CodegenBackend,
) -> Result<GeneratedCode, ScytheError> {
    generate_with_backend_and_overrides(analyzed, backend, &[])
}

/// Generate code using a specific backend with type overrides.
pub fn generate_with_backend_and_overrides(
    analyzed: &AnalyzedQuery,
    backend: &dyn CodegenBackend,
    overrides: &[TypeOverride],
) -> Result<GeneratedCode, ScytheError> {
    generate_with_backend_and_overrides_and_nested_composites(analyzed, backend, overrides, &AHashSet::new())
}

/// Generate code while promoting the named composites to their nested-capable form.
pub fn generate_with_backend_and_overrides_and_nested_composites(
    analyzed: &AnalyzedQuery,
    backend: &dyn CodegenBackend,
    overrides: &[TypeOverride],
    nested_composite_names: &AHashSet<String>,
) -> Result<GeneratedCode, ScytheError> {
    backends::reject_unbindable_optional(analyzed, backend)?;
    backends::reject_unsupported_variants(analyzed, backend)?;
    let typed = backends::with_typed_optional_placeholders(analyzed, backend)?;
    let analyzed = typed.as_ref().unwrap_or(analyzed);
    let composites = backends::with_typed_composite_placeholders(analyzed, backend);
    let analyzed = composites.as_ref().unwrap_or(analyzed);
    let named = result_names::with_named_result_columns(analyzed, backend)?;
    let analyzed = named.as_ref().unwrap_or(analyzed);

    let manifest = backend.manifest();
    let source_table = analyzed.source_table.as_deref().unwrap_or("");

    // ~keep Degradation pass: must run before any resolve_columns call. A backend
    // that doesn't opt into a nested struct (generate_nested_struct_def
    // returns Ok(None)) never sees json_nested<...> referencing it -- the
    // column is rewritten to a manifest-supported fallback first: plain
    // json by default, or the distinct json_array scalar for an array-shaped
    // document when the manifest explicitly declares that representation.
    //
    // Skipped entirely when nested_structs is empty (the overwhelming
    // majority of queries) so the common path stays the zero-copy
    // `&analyzed.columns` it always was -- degrade_unsupported_nested_structs
    // would otherwise clone every column, String fields included, on every
    // call regardless of whether the feature is in use.
    let (degraded_columns, nested_struct_defs, nested_degradations) = if analyzed.nested_structs.is_empty() {
        (None, Vec::new(), Vec::new())
    } else {
        let (cols, defs, degradations) =
            degrade_unsupported_nested_structs(&analyzed.columns, &analyzed.nested_structs, backend)?;
        (Some(cols), defs, degradations)
    };
    let nested_refs = NestedTypeRefs::collect(analyzed, &nested_struct_defs);

    let columns = resolve::resolve_columns(
        degraded_columns.as_deref().unwrap_or(&analyzed.columns),
        manifest,
        overrides,
    )?;
    backends::check_positional_placeholder_count(analyzed, backend.sql_dialect())?;
    backends::check_numbered_placeholders_resolve(analyzed, backend.sql_dialect())?;
    let params = resolve::resolve_params(&analyzed.params, manifest, overrides, source_table)?;

    let mut result = GeneratedCode::default();

    // Computed here, ahead of enum generation, so the collision check below
    // can compare an enum's generated name against the same row/model type
    // name the rest of this function later declares -- not a second,
    // independent derivation of it.
    let struct_name = determine_struct_name(analyzed, manifest);
    let needs_row_struct = matches!(
        analyzed.command,
        QueryCommand::One | QueryCommand::Opt | QueryCommand::Many
    );
    // `:grouped` declares its own parent/child struct names below and never
    // reaches this one, so passing it into the enum collision check when
    // `analyzed.columns` is empty (or the command has no row struct at all)
    // would compare against a name this query never actually declares.
    let declared_struct_name = (needs_row_struct && !analyzed.columns.is_empty()).then_some(struct_name.as_str());

    let enum_def = generate_enum_defs_via_backend(analyzed, backend, &nested_refs, declared_struct_name)?;
    if !enum_def.is_empty() {
        result.enum_def = Some(enum_def);
    }

    if needs_row_struct && !analyzed.columns.is_empty() {
        if named_row_type(analyzed, manifest).is_some() {
            check_named_row_type_name(analyzed, backend)?;
            // The doc name is the shared type's own name, not this query's: two queries
            // declaring one row type must render byte-identical declarations, or the file
            // assembler would see a conflict where there is none.
            result.row_struct = Some(backend.generate_struct_decl(&struct_name, &struct_name, &columns)?);
        } else if let Some(ref table_name) = analyzed.source_table {
            result.model_struct = Some(backend.generate_model_struct(table_name, &columns)?);
        } else {
            result.row_struct = Some(backend.generate_row_struct(&analyzed.name, &columns)?);
        }
    }

    let reachable_composites = reachable_composite_names(analyzed, &nested_refs);
    for comp in composites_in_dependency_order(&analyzed.composites) {
        // `analyzed.composites` covers types reachable from the top-level
        // columns, from nested-aggregate fields, and (recursively) from
        // another reachable composite's own field list --
        // `reachable_composite_names` walks that last edge, which neither
        // `nested_refs` nor `type_referenced_by_columns` follows on its own
        // (unfiled). A composite reachable only through a nested struct this
        // backend degraded away would be an unused definition that did not
        // exist before nested-aggregate inference, even though the degraded
        // output has no generated type that could reference it.
        if !reachable_composites.contains(comp.sql_name.as_str()) {
            continue;
        }
        let from_nested = nested_refs.composites.contains(comp.sql_name.as_str())
            || nested_composite_names.contains(comp.sql_name.as_str());
        let code = if from_nested {
            backend.generate_composite_def_for_nested(comp)?
        } else {
            backend.generate_composite_def(comp)?
        };
        if !code.is_empty() {
            result.composite_defs.push(NestedStructDef {
                name: comp.sql_name.clone(),
                code,
            });
        }
    }
    if !result.composite_defs.is_empty() {
        let extra_defs = join_defs(&result.composite_defs);
        if let Some(ref mut existing) = result.model_struct {
            existing.push_str("\n\n");
            existing.push_str(&extra_defs);
        } else {
            result.model_struct = Some(extra_defs);
        }
    }
    result.nested_struct_defs = nested_struct_defs;
    result.degraded_nested_structs = nested_degradations;
    result.support_defs = backend.generate_support_defs(analyzed, &columns, &params)?;

    if analyzed.command == QueryCommand::Grouped {
        let group_by = analyzed.group_by.as_ref().ok_or_else(|| {
            ScytheError::new(
                ErrorCode::InternalError,
                format!(
                    "query '{}' is :grouped but is missing @group_by annotation",
                    analyzed.name
                ),
            )
        })?;

        let parent_struct_name = scythe_backend::naming::row_struct_name(&analyzed.name, &manifest.naming);
        let child_struct_name = {
            let suffix = &manifest.naming.row_suffix;
            let base = parent_struct_name.trim_end_matches(suffix.as_str());
            format!("{}Child{}", base, suffix)
        };

        // Same degradation pass as the flat-column path above, and the same
        // empty-nested_structs skip to keep the common case zero-copy: a
        // :grouped query's parent/child split is a distinct copy of the
        // analyzed columns, so an unsupported nested reference there needs
        // its own rewrite before resolution -- but only when there is one.
        let (degraded_parent, degraded_child) = if analyzed.nested_structs.is_empty() {
            (None, None)
        } else {
            let (dp, _, parent_degradations) =
                degrade_unsupported_nested_structs(&group_by.parent_columns, &analyzed.nested_structs, backend)?;
            let (dc, _, child_degradations) =
                degrade_unsupported_nested_structs(&group_by.child_columns, &analyzed.nested_structs, backend)?;
            result.degraded_nested_structs.extend(parent_degradations);
            result.degraded_nested_structs.extend(child_degradations);
            (Some(dp), Some(dc))
        };
        let parent_cols = resolve::resolve_columns(
            degraded_parent.as_deref().unwrap_or(&group_by.parent_columns),
            manifest,
            overrides,
        )?;
        let child_cols = resolve::resolve_columns(
            degraded_child.as_deref().unwrap_or(&group_by.child_columns),
            manifest,
            overrides,
        )?;

        // Every `generate_grouped_structs` implementation injects one more
        // field into the parent struct beyond `parent_cols`: `children`
        // (`GROUPED_CHILDREN_FIELD`), holding the folded child rows. That
        // field is synthesized here, not resolved from SQL, so it never
        // passes through `resolve::resolve_columns` -- which is exactly why
        // `check_field_name_collisions` inside it never sees it. Running the
        // same collision check again here, against the parent columns plus
        // this synthesized field, is the single rule that also catches a
        // real `u.children` column colliding with it (#188) instead of a
        // second, independent "no collisions" check that only ever covers
        // SQL-derived columns.
        let children_field_name = scythe_backend::naming::field_name(GROUPED_CHILDREN_FIELD, &manifest.naming);
        resolve::check_field_name_collisions(
            parent_cols
                .iter()
                .map(|c| (c.name.as_str(), c.field_name.as_str()))
                .chain(std::iter::once((
                    "<synthesized :grouped children field>",
                    children_field_name.as_ref(),
                ))),
            "parent columns",
            &manifest.naming,
        )?;

        result.row_struct = Some(backend.generate_grouped_structs(
            &parent_struct_name,
            &child_struct_name,
            &parent_cols,
            &child_cols,
            &group_by.key_column,
        )?);
        result.query_fn = Some(
            backend.generate_grouped_query_fn(&crate::backend_trait::GroupedQueryFn {
                analyzed,
                parent_struct_name: &parent_struct_name,
                child_struct_name: &child_struct_name,
                all_columns: &columns,
                parent_columns: &parent_cols,
                child_columns: &child_cols,
                params: &params,
                key_column: &group_by.key_column,
            })?,
        );
    } else {
        result.query_fn = Some(backend.generate_query_fn(analyzed, &struct_name, &columns, &params)?);
    }

    Ok(result)
}

fn join_defs(defs: &[NestedStructDef]) -> String {
    let code: Vec<&str> = defs.iter().map(|def| def.code.as_str()).collect();
    code.join("\n\n")
}

/// Catalog types reachable from a nested-aggregate struct the backend
/// actually opted into.
///
/// A nested struct is decoded from JSON, so every type appearing in one of
/// its fields must be decodable that way too — which for the Rust backends
/// means an extra `serde::Deserialize`/`Serialize` the plain
/// `generate_enum_def`/`generate_composite_def` output does not carry (those
/// derive only the driver's own `sqlx::Type` / `postgres_types` traits). The
/// requirement is a property of *where the type is used*, not of the type,
/// so it cannot live in `EnumInfo`/`CompositeInfo`; it is computed here and
/// routed to the `*_for_nested` variants of those two trait methods.
///
/// Built from the definitions the backend returned rather than from
/// `analyzed.nested_structs`, so a backend that degraded the nested column
/// to `json` or `json_array` does not emit an otherwise unused enum.
#[derive(Debug, Default)]
struct NestedTypeRefs {
    enums: ahash::AHashSet<String>,
    composites: ahash::AHashSet<String>,
}

impl NestedTypeRefs {
    fn collect(analyzed: &AnalyzedQuery, supported: &[NestedStructDef]) -> Self {
        let mut refs = Self::default();
        for nested in &analyzed.nested_structs {
            if !supported.iter().any(|def| def.name == nested.name) {
                continue;
            }
            for field in &nested.fields {
                let unwrapped = unwrap_containers(&field.neutral_type);
                if let Some(name) = unwrapped.strip_prefix("enum::") {
                    refs.enums.insert(name.to_string());
                } else if let Some(name) = unwrapped.strip_prefix("composite::") {
                    refs.composites.insert(name.to_string());
                }
            }
        }
        refs
    }
}

/// Order composite definitions so a composite is emitted *after* every
/// composite its own fields name.
///
/// `analyzed.composites` arrives in the analyzer's breadth-first discovery
/// order: types reached from the query's columns go in first, and a type
/// reached only through another composite's field list is appended behind the
/// composite that named it. That is exactly backwards for any target language
/// where a type reference is resolved at definition time. `CREATE TYPE outer
/// AS (inner_field inner_type)`, selected as a column, yields
/// `[outer, inner]` -- and python's `@dataclass` annotations are evaluated
/// when the class body runs, so the emitted module raised `NameError: name
/// 'Inner' is not defined` on import. The languages whose declarations hoist
/// (TypeScript types, Java/Kotlin classes, Rust items) never noticed, which is
/// why this survived: it is invisible unless the generated file is executed.
///
/// A post-order depth-first walk puts dependencies first. Ties and unreachable
/// entries keep their original relative order, so this only ever moves a
/// composite earlier than something that references it -- it is a no-op for
/// the flat case that has no nested composites at all.
///
/// PostgreSQL rejects a genuine composite cycle at `CREATE TYPE` time, but the
/// `visiting` set does not assume that has been enforced against every catalog
/// this runs against: a cycle degrades to "emit in discovery order" rather
/// than recursing forever.
fn composites_in_dependency_order(composites: &[CompositeInfo]) -> Vec<&CompositeInfo> {
    let by_name: ahash::AHashMap<&str, &CompositeInfo> = composites.iter().map(|c| (c.sql_name.as_str(), c)).collect();
    let mut ordered: Vec<&CompositeInfo> = Vec::with_capacity(composites.len());
    let mut emitted: ahash::AHashSet<&str> = ahash::AHashSet::new();
    let mut visiting: ahash::AHashSet<&str> = ahash::AHashSet::new();

    fn visit<'a>(
        comp: &'a CompositeInfo,
        by_name: &ahash::AHashMap<&'a str, &'a CompositeInfo>,
        emitted: &mut ahash::AHashSet<&'a str>,
        visiting: &mut ahash::AHashSet<&'a str>,
        ordered: &mut Vec<&'a CompositeInfo>,
    ) {
        let name = comp.sql_name.as_str();
        if emitted.contains(name) || !visiting.insert(name) {
            return;
        }
        for field in &comp.fields {
            if let Some(dep) = unwrap_containers(&field.neutral_type).strip_prefix("composite::")
                && let Some(dep) = by_name.get(dep)
            {
                visit(dep, by_name, emitted, visiting, ordered);
            }
        }
        visiting.remove(name);
        if emitted.insert(name) {
            ordered.push(comp);
        }
    }

    for comp in composites {
        visit(comp, &by_name, &mut emitted, &mut visiting, &mut ordered);
    }
    ordered
}

/// Strip any number of `array<...>` / `nullable<...>` container wrappers
/// from a neutral type, returning the innermost type.
///
/// These are the only two generic container names the analyzer emits around
/// an arbitrary inner neutral type (see `sql_type_to_neutral` and the outer
/// -join nullable-widening path in `scythe-core`); `json_nested<...>` is
/// deliberately not one of them -- see [`nested_struct_shape`]'s doc comment
/// -- so it is never unwrapped here.
///
/// The single point every "is `enum::x` / `composite::x` reachable"
/// question in this file must go through: matching only the bare
/// `"enum::x"` / `"composite::x"` string, as every call site here used to,
/// misses `array<enum::x>` and `array<nullable<composite::x>>` entirely --
/// the type is inferred correctly by `resolve.rs` -> `types.rs`, which
/// *does* recurse into containers, but the definition-emission side stayed
/// an exact-match check, so the row struct referenced a type whose
/// definition was never emitted (#187).
pub(crate) fn unwrap_containers(neutral: &str) -> &str {
    let mut current = neutral;
    loop {
        if let Some(inner) = current.strip_prefix("array<").and_then(|r| r.strip_suffix('>')) {
            current = inner.trim();
        } else if let Some(inner) = scythe_core::analyzer::strip_nullable(current) {
            current = inner;
        } else {
            return current;
        }
    }
}

/// Whether a query's top-level columns or params reference `sql_name` under
/// `prefix` (`"enum::"` or `"composite::"`), directly or through any number
/// of `array<...>` / `nullable<...>` wrappers.
///
/// Matches the `prefix + sql_name` neutral type after [`unwrap_containers`],
/// the same rule `generate_enum_defs_via_backend` uses, so "reachable from
/// columns" means the same thing in both places.
pub fn type_referenced_by_columns(analyzed: &AnalyzedQuery, prefix: &str, sql_name: &str) -> bool {
    let neutral = format!("{prefix}{sql_name}");
    analyzed
        .columns
        .iter()
        .any(|col| unwrap_containers(&col.neutral_type) == neutral)
        || analyzed
            .params
            .iter()
            .any(|param| unwrap_containers(&param.neutral_type) == neutral)
}

/// Every composite `sql_name` this query's generated output actually needs a
/// definition for: reached directly from a column/param neutral type, from a
/// nested-aggregate struct's field list (`nested_refs`), or transitively
/// through another reachable composite's own field list.
///
/// `CREATE TYPE outer AS (inner_field inner_type)` selected only as `outer`
/// needs `inner`'s definition too, but neither `type_referenced_by_columns`
/// nor `NestedTypeRefs::collect` looks inside a composite's own fields --
/// without this walk `inner` stays in `analyzed.composites` (scythe-core
/// recurses to collect it) with its definition silently skipped here
/// (unfiled, found alongside the JVM composite `fromText` fix in ddb7bb00).
/// `analyzed.composites` already holds at most one entry per name (deduped by
/// the analyzer), so this only decides which of those entries are reachable
/// -- it does not need its own diamond guard beyond that.
fn reachable_composite_names<'a>(
    analyzed: &'a AnalyzedQuery,
    nested_refs: &NestedTypeRefs,
) -> ahash::AHashSet<&'a str> {
    let mut reachable: ahash::AHashSet<&str> = ahash::AHashSet::new();
    let mut worklist: Vec<&str> = analyzed
        .composites
        .iter()
        .filter(|comp| {
            nested_refs.composites.contains(comp.sql_name.as_str())
                || type_referenced_by_columns(analyzed, "composite::", &comp.sql_name)
        })
        .map(|comp| comp.sql_name.as_str())
        .collect();

    while let Some(name) = worklist.pop() {
        if !reachable.insert(name) {
            continue;
        }
        let Some(comp) = analyzed.composites.iter().find(|c| c.sql_name == name) else {
            continue;
        };
        for field in &comp.fields {
            if let Some(nested_name) = unwrap_containers(&field.neutral_type).strip_prefix("composite::") {
                worklist.push(nested_name);
            }
        }
    }
    reachable
}

/// Whether `sql_name` is reachable from a nested-aggregate struct the
/// backend actually emitted a definition for.
///
/// The `supported` filter keeps degraded output self-contained: a type
/// reachable only through a nested struct rewritten to `json` or
/// `json_array` must not be emitted at all.
pub fn nested_type_is_emitted(
    analyzed: &AnalyzedQuery,
    supported: &[NestedStructDef],
    prefix: &str,
    sql_name: &str,
) -> bool {
    let neutral = format!("{prefix}{sql_name}");
    analyzed
        .nested_structs
        .iter()
        .filter(|nested| supported.iter().any(|def| def.name == nested.name))
        .any(|nested| {
            nested
                .fields
                .iter()
                .any(|field| unwrap_containers(&field.neutral_type) == neutral)
        })
}

/// Generate enum definitions via the backend trait.
///
/// `declared_struct_name` is the query's own row/model type name when this
/// query actually declares one (`None` for `:grouped`, `:exec`, and any
/// command with no row struct at all -- see the call site) -- checked
/// alongside every enum name so a collision with the query's own type is
/// caught the same way two enums colliding with each other is (#136).
fn generate_enum_defs_via_backend(
    analyzed: &AnalyzedQuery,
    backend: &dyn CodegenBackend,
    nested_refs: &NestedTypeRefs,
    declared_struct_name: Option<&str>,
) -> Result<String, ScytheError> {
    use ahash::AHashSet;
    use std::fmt::Write;

    let naming = &backend.manifest().naming;

    let enum_sources: Vec<&str> = analyzed
        .columns
        .iter()
        .filter_map(|col| unwrap_containers(&col.neutral_type).strip_prefix("enum::"))
        .chain(
            analyzed
                .params
                .iter()
                .filter_map(|p| unwrap_containers(&p.neutral_type).strip_prefix("enum::")),
        )
        .chain(nested_refs.enums.iter().map(String::as_str))
        .collect();

    let mut seen_enums: AHashSet<&str> = AHashSet::new();
    let unique_sources: Vec<&str> = enum_sources
        .into_iter()
        .filter(|name| seen_enums.insert(*name))
        .collect();

    // Every enum this query renders, paired with the type name it generates
    // under `struct_case`, plus the query's own row/model type when it
    // declares one -- checked against each other before anything is
    // rendered, the same `ErrorCode::DuplicateAlias` mechanism
    // `resolve::check_field_name_collisions` applies to columns and params.
    let generated_names: Vec<(&str, String)> = unique_sources
        .iter()
        .map(|sql_name| (*sql_name, scythe_backend::naming::enum_type_name(sql_name, naming)))
        .collect();
    let query_type_entry = declared_struct_name.map(|name| ("<query row/model type>", name.to_string()));
    resolve::check_type_name_collisions(
        generated_names
            .iter()
            .chain(query_type_entry.iter())
            .map(|(source, name)| (*source, name.as_str())),
        "enum and query type names",
    )?;

    let mut out = String::new();
    for sql_name in unique_sources {
        if !out.is_empty() {
            let _ = writeln!(out);
        }

        let stub_info;
        let enum_info = match analyzed.enums.iter().find(|e| e.sql_name == sql_name) {
            Some(info) => info,
            None => {
                stub_info = EnumInfo {
                    sql_name: sql_name.to_string(),
                    values: vec![],
                };
                &stub_info
            }
        };
        // Checked once per enum, before either rendering path below: both
        // `generate_enum_def` and `generate_enum_def_for_nested` iterate the
        // same `enum_info.values`, so a collision would otherwise reach
        // whichever one runs (#136).
        let variant_names: Vec<(&str, String)> = enum_info
            .values
            .iter()
            .map(|value| (value.as_str(), scythe_backend::naming::enum_variant_name(value, naming)))
            .collect();
        resolve::check_enum_variant_collisions(
            variant_names.iter().map(|(source, name)| (*source, name.as_str())),
            sql_name,
        )?;

        if nested_refs.enums.contains(sql_name) {
            out.push_str(&backend.generate_enum_def_for_nested(enum_info)?);
        } else {
            out.push_str(&backend.generate_enum_def(enum_info)?);
        }
    }

    Ok(out)
}

/// The decomposed form of a `json_nested<...>` neutral type.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct NestedColumnShape<'a> {
    /// `json_agg` produces an array of objects; `row_to_json` a single one.
    pub(crate) is_array: bool,
    /// Only ever true for an array: `json_agg` over an outer join emits
    /// `[null]` when nothing matched, so the *element* is optional. See
    /// `Analyzer::infer_nested_aggregate_type`.
    pub(crate) element_nullable: bool,
    /// PascalCase name of the generated struct.
    pub(crate) name: &'a str,
}

/// Decompose a `json_nested<...>` neutral type, or `None` for anything else.
///
/// `json_nested` is the container the analyzer emits for a nested aggregate,
/// deliberately distinct from `json_typed`, which is what a user's own
/// `@json` annotation produces (`analyzer/mod.rs`). Keeping them apart is
/// what lets this function -- and every backend decision keyed off it --
/// mean "a struct *scythe* synthesized and knows the field-by-field shape
/// of", rather than "some type the user named". Matching `json_typed` here
/// would make a user's `@json EventData` mapping (which may be a
/// `TypedDict`, a JSON array shape, or not constructible from a mapping at
/// all) take the nested-construction path.
///
/// ```text
/// "json_nested<array<nullable<GetUserPostsRowPosts>>>" -> array, nullable elements
/// "json_nested<array<GetUserPostsRowPosts>>"           -> array, non-null elements
/// "json_nested<GetPostAsJsonRowPost>"                  -> single object
/// "json_typed<EventData>", "int32", "json", "array<int32>" -> None
/// ```
pub(crate) fn nested_struct_shape(neutral_type: &str) -> Option<NestedColumnShape<'_>> {
    let inner = neutral_type.strip_prefix("json_nested<")?.strip_suffix('>')?;
    let Some(element) = inner.strip_prefix("array<").and_then(|r| r.strip_suffix('>')) else {
        return Some(NestedColumnShape {
            is_array: false,
            element_nullable: false,
            name: inner,
        });
    };
    match scythe_core::analyzer::strip_nullable(element) {
        Some(name) => Some(NestedColumnShape {
            is_array: true,
            element_nullable: true,
            name,
        }),
        None => Some(NestedColumnShape {
            is_array: true,
            element_nullable: false,
            name: element,
        }),
    }
}

/// Degradation pass for nested-aggregate columns (`json_agg(o.*)`,
/// `row_to_json(u.*)`). Must run before `resolve::resolve_columns` -- every
/// caller that resolves `AnalyzedColumn`s into a backend's types needs this,
/// not just [`generate_with_backend_and_overrides`]: `scythe-cli`'s RBS
/// signature generation (`generate_rbs_if_supported`) calls
/// `resolve::resolve_columns` directly on a second, independent path, so it
/// must run this pass too or it silently bypasses the byte-identity
/// guarantee for any backend that hasn't opted in.
///
/// For each entry in `nested_structs`, asks the backend whether it opts in
/// via [`CodegenBackend::generate_nested_struct_def`]:
/// - `Ok(Some(def))`: the struct is supported. Its definition is collected
///   to append to the backend's output (the same channel
///   `generate_composite_def` output goes through), and columns
///   referencing it are left as `json_nested<...>`.
/// - `Ok(None)` (the default): not supported. Every column referencing it
///   is rewritten to plain `json`, unless an array-shaped result targets a
///   manifest that explicitly defines the `json_array` scalar marker. That
///   marker means "one JSON document whose top level is an array"; it is
///   deliberately distinct from `array<json>`, which means a SQL `json[]`
///   column and may select a typed SQL-array reader.
/// - `Err(_)`: a genuine failure, propagated rather than degraded.
///
/// Returns the (possibly rewritten) columns, one [`NestedStructDef`] per
/// struct the backend supports, and one [`NestedStructDegradation`] per
/// column that was rewritten instead (GH #147). The third element is the
/// only channel that says a rewrite happened at all: before it existed, a
/// column silently lost its structured shape and nothing -- not the return
/// value, not a log line -- told the caller. Every caller is expected to
/// surface it; [`GeneratedCode::degraded_nested_structs`] is where
/// [`generate_with_backend_and_overrides`] threads it for its own calls
/// below, and any other direct caller must do the same rather than drop it.
///
/// Skip calling this entirely when `nested_structs` is empty (the common
/// case) to keep that path zero-copy -- see the callers in this file for
/// the pattern.
/// What [`degrade_unsupported_nested_structs`] returns: the columns after any
/// rewrite, the struct definitions the backend did produce, and one record per
/// column that lost its shape (GH #147).
pub type DegradedNestedStructs = (Vec<AnalyzedColumn>, Vec<NestedStructDef>, Vec<NestedStructDegradation>);

pub fn degrade_unsupported_nested_structs(
    columns: &[AnalyzedColumn],
    nested_structs: &[NestedStructInfo],
    backend: &dyn CodegenBackend,
) -> Result<DegradedNestedStructs, ScytheError> {
    if nested_structs.is_empty() {
        return Ok((columns.to_vec(), Vec::new(), Vec::new()));
    }

    use ahash::AHashSet;

    let mut unsupported: AHashSet<String> = AHashSet::new();
    let mut defs: Vec<NestedStructDef> = Vec::new();
    for nested in nested_structs {
        match backend.generate_nested_struct_def(nested)? {
            Some(def) => defs.push(NestedStructDef {
                name: nested.name.clone(),
                code: def,
            }),
            None => {
                unsupported.insert(to_pascal_case(&nested.name).into_owned());
            }
        }
    }

    if unsupported.is_empty() {
        return Ok((columns.to_vec(), defs, Vec::new()));
    }

    let supports_json_array = backend.manifest().types.scalars.contains_key("json_array");
    let backend_name = backend.name().to_string();

    let mut degradations: Vec<NestedStructDegradation> = Vec::new();
    let degraded = columns
        .iter()
        .cloned()
        .map(|mut col| {
            if let Some(shape) = nested_struct_shape(&col.neutral_type)
                && unsupported.contains(shape.name)
            {
                let fallback_type = if shape.is_array && supports_json_array {
                    "json_array"
                } else {
                    "json"
                };
                degradations.push(NestedStructDegradation {
                    column: col.name.clone(),
                    struct_name: shape.name.to_string(),
                    fallback_type,
                    backend: backend_name.clone(),
                });
                col.neutral_type = fallback_type.to_string();
            }
            col
        })
        .collect();

    Ok((degraded, defs, degradations))
}

/// Backward-compatible: generate code using the default sqlx backend.
pub fn generate(analyzed: &AnalyzedQuery) -> Result<GeneratedCode, ScytheError> {
    let backend = get_backend("rust-sqlx", "postgresql")?;
    generate_with_backend(analyzed, &*backend)
}

/// Generate a single enum definition using a specific backend.
///
/// `reachable_from_nested` selects [`CodegenBackend::generate_enum_def_for_nested`]
/// instead of the plain form. A file writer that emits enums once for the
/// whole file must pass `true` when *any* query in that file reaches the
/// enum from a nested-aggregate field: one definition serves every use, and
/// the nested-capable form is a superset (extra derives), so widening is
/// safe where narrowing is not.
pub fn generate_single_enum_def_with_backend(
    enum_info: &EnumInfo,
    backend: &dyn CodegenBackend,
    reachable_from_nested: bool,
) -> Result<String, ScytheError> {
    if reachable_from_nested {
        backend.generate_enum_def_for_nested(enum_info)
    } else {
        backend.generate_enum_def(enum_info)
    }
}

/// Backward-compatible: generate a single enum definition (sqlx backend).
/// Uses the manifest directly for backward compatibility with existing callers.
pub fn generate_single_enum_def(enum_info: &EnumInfo, manifest: &BackendManifest) -> String {
    use scythe_backend::naming::{enum_type_name, enum_variant_name};
    use std::fmt::Write;

    let mut out = String::with_capacity(256);
    let type_name = enum_type_name(&enum_info.sql_name, &manifest.naming);

    let _ = writeln!(out, "#[derive(Debug, Clone, PartialEq, Eq, sqlx::Type)]");
    let _ = writeln!(
        out,
        "#[sqlx(type_name = \"{}\", rename_all = \"snake_case\")]",
        enum_info.sql_name
    );
    let _ = writeln!(out, "pub enum {type_name} {{");

    for value in &enum_info.values {
        let variant = enum_variant_name(value, &manifest.naming);
        let _ = writeln!(out, "    {variant},");
    }

    let _ = write!(out, "}}");
    out
}

/// Backward-compatible: load the default sqlx manifest.
pub fn load_or_default_manifest() -> Result<BackendManifest, ScytheError> {
    let b = backends::sqlx::SqlxBackend::new("postgresql")?;
    Ok(b.manifest().clone())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use scythe_core::analyzer::{AnalyzedColumn, AnalyzedParam, AnalyzedQuery, GroupByConfig, NestedFieldInfo};
    use scythe_core::parser::QueryCommand;

    fn make_query(
        name: &str,
        command: QueryCommand,
        sql: &str,
        columns: Vec<AnalyzedColumn>,
        params: Vec<AnalyzedParam>,
    ) -> AnalyzedQuery {
        AnalyzedQuery::build(|aq| {
            aq.name = name.to_string();
            aq.command = command;
            aq.sql = sql.to_string();
            aq.columns = columns;
            aq.params = params;
            aq.deprecated = None;
            aq.source_table = None;
            aq.composites = Vec::new();
            aq.enums = Vec::new();
            aq.optional_params = Vec::new();
            aq.group_by = None;
            aq.custom = Vec::new();
        })
    }

    fn test_naming() -> NamingConfig {
        NamingConfig {
            struct_case: "PascalCase".to_string(),
            fn_case: "snake_case".to_string(),
            enum_variant_case: "PascalCase".to_string(),
            row_suffix: "Row".to_string(),
            field_case: "snake_case".to_string(),
            reserved: Vec::new(),
            reserved_bindings: Vec::new(),
            sanitize_field_names: false,
        }
    }

    /// Regression for board #199: a schema-qualified table's `.` must not
    /// reach the generated model struct name, exactly as #136 already fixed
    /// for `enum_type_name`. Before the fix, `model_struct_name("app.widgets",
    /// ..)` under `struct_case = "PascalCase"` returned `"App.widget"` --
    /// `pub struct App.widget` does not parse in any target language, since
    /// neither `singularize` nor `apply_case` ever removes a character an
    /// identifier cannot hold.
    #[test]
    fn model_struct_name_sanitizes_a_schema_qualified_dot() {
        assert_eq!(model_struct_name("app.widgets", &test_naming()), "AppWidget");
    }

    #[test]
    fn test_generate_select_many() {
        let query = make_query(
            "ListUsers",
            QueryCommand::Many,
            "SELECT id, name, email FROM users",
            vec![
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
                    nullable: true,
                    ..Default::default()
                },
            ],
            vec![],
        );

        let result = generate(&query).unwrap();

        let row_struct = result.row_struct.unwrap();
        assert!(row_struct.contains("pub struct ListUsersRow"));
        assert!(row_struct.contains("pub id: i32"));
        assert!(row_struct.contains("pub name: String"));
        assert!(row_struct.contains("pub email: Option<String>"));

        let query_fn = result.query_fn.unwrap();
        assert!(query_fn.contains("pub async fn list_users("));
        assert!(query_fn.contains("-> Result<Vec<ListUsersRow>, sqlx::Error>"));
        assert!(query_fn.contains(".fetch_all(pool)"));
    }

    #[test]
    fn test_generate_select_one_with_param() {
        let query = make_query(
            "GetUser",
            QueryCommand::One,
            "SELECT id, name FROM users WHERE id = $1",
            vec![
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
            ],
            vec![AnalyzedParam {
                name: "id".to_string(),
                neutral_type: "int32".to_string(),
                nullable: false,
                position: 1,
                source_relation: None,
                sql_type: None,
            }],
        );

        let result = generate(&query).unwrap();

        let query_fn = result.query_fn.unwrap();
        assert!(query_fn.contains("pub async fn get_user("));
        assert!(query_fn.contains("id: i32"));
        assert!(query_fn.contains("-> Result<GetUserRow, sqlx::Error>"));
        assert!(query_fn.contains(".fetch_one(pool)"));
    }

    #[test]
    fn test_generate_exec() {
        let query = make_query(
            "DeleteUser",
            QueryCommand::Exec,
            "DELETE FROM users WHERE id = $1",
            vec![],
            vec![AnalyzedParam {
                name: "id".to_string(),
                neutral_type: "int32".to_string(),
                nullable: false,
                position: 1,
                source_relation: None,
                sql_type: None,
            }],
        );

        let result = generate(&query).unwrap();

        assert!(result.row_struct.is_none());

        let query_fn = result.query_fn.unwrap();
        assert!(query_fn.contains("pub async fn delete_user("));
        assert!(query_fn.contains("-> Result<(), sqlx::Error>"));
        assert!(query_fn.contains(".execute(pool)"));
    }

    #[test]
    fn test_generate_with_enum_column() {
        let query = make_query(
            "GetUserStatus",
            QueryCommand::One,
            "SELECT id, status FROM users WHERE id = $1",
            vec![
                AnalyzedColumn {
                    name: "id".to_string(),
                    neutral_type: "int32".to_string(),
                    nullable: false,
                    ..Default::default()
                },
                AnalyzedColumn {
                    name: "status".to_string(),
                    neutral_type: "enum::user_status".to_string(),
                    nullable: false,
                    ..Default::default()
                },
            ],
            vec![AnalyzedParam {
                name: "id".to_string(),
                neutral_type: "int32".to_string(),
                nullable: false,
                position: 1,
                source_relation: None,
                sql_type: None,
            }],
        );

        let result = generate(&query).unwrap();

        assert!(result.enum_def.is_some());
        let enum_def = result.enum_def.unwrap();
        assert!(enum_def.contains("pub enum UserStatus"));
        assert!(enum_def.contains("type_name = \"user_status\""));

        let row_struct = result.row_struct.unwrap();
        assert!(row_struct.contains("pub status: UserStatus"));
    }

    #[test]
    fn test_singularize_basic() {
        assert_eq!(singularize("users"), "user");
        assert_eq!(singularize("orders"), "order");
        assert_eq!(singularize("posts"), "post");
    }

    #[test]
    fn test_singularize_ies() {
        assert_eq!(singularize("categories"), "category");
        assert_eq!(singularize("entries"), "entry");
    }

    #[test]
    fn test_singularize_sses() {
        assert_eq!(singularize("addresses"), "address");
        assert_eq!(singularize("classes"), "class");
    }

    #[test]
    fn test_singularize_no_change() {
        assert_eq!(singularize("status"), "statu");
        assert_eq!(singularize("boss"), "boss");
        assert_eq!(singularize("address"), "address");
    }

    #[test]
    fn test_singularize_shes_ches_xes() {
        assert_eq!(singularize("batches"), "batch");
        assert_eq!(singularize("boxes"), "box");
        assert_eq!(singularize("wishes"), "wish");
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
            aq.sql = "-- @name GetUsersWithOrders\n-- @returns :grouped\n-- @group_by users.id\n\
                  SELECT u.id, u.name, u.email, o.id AS order_id, o.total, o.created_at AS order_date\n\
                  FROM users u\n\
                  JOIN orders o ON o.user_id = u.id"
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
    fn test_grouped_sqlx_structs() {
        let backend = get_backend("rust-sqlx", "postgresql").unwrap();
        let query = make_grouped_query();
        let result = generate_with_backend(&query, &*backend).unwrap();

        let row_struct = result.row_struct.as_deref().unwrap();
        assert!(
            row_struct.contains("pub struct GetUsersWithOrdersChildRow"),
            "missing child struct; got:\n{row_struct}"
        );
        assert!(
            row_struct.contains("pub order_id: i32"),
            "child struct missing order_id field; got:\n{row_struct}"
        );
        assert!(
            row_struct.contains("pub struct GetUsersWithOrdersRow"),
            "missing parent struct; got:\n{row_struct}"
        );
        assert!(
            row_struct.contains("pub id: i32"),
            "parent struct missing id field; got:\n{row_struct}"
        );
        assert!(
            row_struct.contains("pub name: String"),
            "parent struct missing name field; got:\n{row_struct}"
        );
        assert!(
            row_struct.contains("pub email: String"),
            "parent struct missing email field; got:\n{row_struct}"
        );
        assert!(
            row_struct.contains("pub children: Vec<GetUsersWithOrdersChildRow>"),
            "parent struct missing children field; got:\n{row_struct}"
        );
        let child_pos = row_struct.find("GetUsersWithOrdersChildRow").unwrap();
        let parent_pos = row_struct.find("pub struct GetUsersWithOrdersRow").unwrap();
        assert!(
            child_pos < parent_pos,
            "child struct must be defined before parent struct"
        );

        assert!(
            result.model_struct.is_none(),
            "grouped should not produce a model_struct"
        );
    }

    #[test]
    fn test_grouped_sqlx_query_fn() {
        let backend = get_backend("rust-sqlx", "postgresql").unwrap();
        let query = make_grouped_query();
        let result = generate_with_backend(&query, &*backend).unwrap();

        let query_fn = result.query_fn.as_deref().unwrap();
        assert!(
            query_fn.contains("pub async fn get_users_with_orders("),
            "missing fn; got:\n{query_fn}"
        );
        assert!(
            query_fn.contains("-> Result<Vec<GetUsersWithOrdersRow>, sqlx::Error>"),
            "wrong return type; got:\n{query_fn}"
        );
        assert!(
            query_fn.contains("sqlx::query!("),
            "grouped fn must use sqlx::query!; got:\n{query_fn}"
        );
        assert!(
            query_fn.contains("GetUsersWithOrdersChildRow {"),
            "fn must construct child struct; got:\n{query_fn}"
        );
        assert!(
            query_fn.contains("children: vec![child]"),
            "fn must initialize children vec; got:\n{query_fn}"
        );
        assert!(
            query_fn.contains("parent.children.push(child)"),
            "fn must fold child into existing parent; got:\n{query_fn}"
        );
        assert!(
            query_fn.contains("Ok(result)"),
            "fn must return result; got:\n{query_fn}"
        );
    }

    #[test]
    fn test_grouped_python_asyncpg_structs() {
        let backend = get_backend("python-asyncpg", "postgresql").unwrap();
        let query = make_grouped_query();
        let result = generate_with_backend(&query, &*backend).unwrap();

        let row_struct = result.row_struct.as_deref().unwrap();
        assert!(
            row_struct.contains("class GetUsersWithOrdersChildRow"),
            "missing child class; got:\n{row_struct}"
        );
        assert!(
            row_struct.contains("order_id: int"),
            "child class missing order_id field; got:\n{row_struct}"
        );
        assert!(
            row_struct.contains("class GetUsersWithOrdersRow"),
            "missing parent class; got:\n{row_struct}"
        );
        assert!(
            row_struct.contains("id: int"),
            "parent class missing id field; got:\n{row_struct}"
        );
        assert!(
            row_struct.contains("name: str"),
            "parent class missing name field; got:\n{row_struct}"
        );
        assert!(
            row_struct.contains("children: list[GetUsersWithOrdersChildRow]"),
            "parent class missing children field; got:\n{row_struct}"
        );
        let child_pos = row_struct.find("GetUsersWithOrdersChildRow").unwrap();
        let parent_pos = row_struct.find("class GetUsersWithOrdersRow").unwrap();
        assert!(
            child_pos < parent_pos,
            "child class must be defined before parent class"
        );
    }

    #[test]
    fn test_grouped_python_asyncpg_query_fn() {
        let backend = get_backend("python-asyncpg", "postgresql").unwrap();
        let query = make_grouped_query();
        let result = generate_with_backend(&query, &*backend).unwrap();

        let query_fn = result.query_fn.as_deref().unwrap();
        assert!(
            query_fn.contains("async def get_users_with_orders(conn: Connection)"),
            "missing fn; got:\n{query_fn}"
        );
        assert!(
            query_fn.contains("-> list[GetUsersWithOrdersRow]:"),
            "wrong return type; got:\n{query_fn}"
        );
        assert!(
            query_fn.contains("conn.fetch("),
            "fn must use conn.fetch; got:\n{query_fn}"
        );
        assert!(
            query_fn.contains("GetUsersWithOrdersChildRow("),
            "fn must construct child class; got:\n{query_fn}"
        );
        assert!(
            query_fn.contains("GetUsersWithOrdersRow(**parent_kwargs, children=children)"),
            "fn must construct parent with **kwargs; got:\n{query_fn}"
        );
        assert!(
            query_fn.contains("_index"),
            "fn must use index dict for O(1) lookup; got:\n{query_fn}"
        );
    }

    /// Minimal backend that implements only the required trait methods and
    /// leaves the grouped methods as their default (erroring) impl. Every
    /// shipped backend now supports grouped codegen, so the "not yet supported"
    /// path can only be exercised by a backend that has not opted in — this stub
    /// stands in for such a backend so the contract stays covered.
    struct StubBackend {
        manifest: BackendManifest,
    }

    impl CodegenBackend for StubBackend {
        fn name(&self) -> &str {
            "stub-backend"
        }
        fn manifest(&self) -> &BackendManifest {
            &self.manifest
        }
        fn manifest_mut(&mut self) -> &mut BackendManifest {
            &mut self.manifest
        }
        fn generate_row_struct(&self, _query_name: &str, _columns: &[ResolvedColumn]) -> Result<String, ScytheError> {
            Ok(String::new())
        }
        fn generate_model_struct(&self, _table_name: &str, _columns: &[ResolvedColumn]) -> Result<String, ScytheError> {
            Ok(String::new())
        }
        fn generate_query_fn(
            &self,
            _analyzed: &AnalyzedQuery,
            _struct_name: &str,
            _columns: &[ResolvedColumn],
            _params: &[ResolvedParam],
        ) -> Result<String, ScytheError> {
            Ok(String::new())
        }
        fn generate_enum_def(&self, _enum_info: &scythe_core::analyzer::EnumInfo) -> Result<String, ScytheError> {
            Ok(String::new())
        }
        fn generate_composite_def(
            &self,
            _composite: &scythe_core::analyzer::CompositeInfo,
        ) -> Result<String, ScytheError> {
            Ok(String::new())
        }
    }

    #[test]
    fn test_grouped_unsupported_backend_returns_clear_error() {
        let manifest = get_backend("rust-sqlx", "postgresql").unwrap().manifest().clone();
        let backend = StubBackend { manifest };
        let query = make_grouped_query();
        let result = generate_with_backend(&query, &backend);
        assert!(
            result.is_err(),
            "stub backend should return an error for grouped queries"
        );
        let err = result.unwrap_err();
        assert!(
            err.message.contains("not yet supported"),
            "error should contain 'not yet supported', got: {}",
            err.message
        );
        assert!(
            err.message.contains("stub-backend"),
            "error should name the backend, got: {}",
            err.message
        );
    }

    #[test]
    fn test_tokio_postgres_backend_basic() {
        let backend = get_backend("tokio-postgres", "postgresql").unwrap();

        let query = make_query(
            "ListUsers",
            QueryCommand::Many,
            "SELECT id, name FROM users",
            vec![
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
            ],
            vec![],
        );

        let result = generate_with_backend(&query, &*backend).unwrap();

        let row_struct = result.row_struct.unwrap();
        assert!(row_struct.contains("pub struct ListUsersRow"));
        assert!(row_struct.contains("pub id: i32"));
        assert!(row_struct.contains("pub name: String"));
        assert!(row_struct.contains("from_row"));
        assert!(row_struct.contains("tokio_postgres::Row"));
        assert!(!row_struct.contains("sqlx"));

        let query_fn = result.query_fn.unwrap();
        assert!(query_fn.contains("pub async fn list_users("));
        assert!(query_fn.contains("tokio_postgres::GenericClient"));
        assert!(query_fn.contains("tokio_postgres::Error"));
        assert!(!query_fn.contains("sqlx"));
    }

    #[test]
    fn test_tokio_postgres_enum() {
        let backend = get_backend("tokio-postgres", "postgresql").unwrap();

        let enum_info = scythe_core::analyzer::EnumInfo {
            sql_name: "user_status".to_string(),
            values: vec!["active".to_string(), "inactive".to_string()],
        };

        let def = backend.generate_enum_def(&enum_info).unwrap();
        assert!(def.contains("pub enum UserStatus"));
        assert!(def.contains("Active"));
        assert!(def.contains("Inactive"));
        assert!(def.contains("impl std::fmt::Display"));
        assert!(def.contains("impl std::str::FromStr"));
        assert!(!def.contains("sqlx"));
    }

    #[test]
    fn test_sql_with_least_coalesce_sum_preserved() {
        let backend = get_backend("tokio-postgres", "postgresql").unwrap();

        let query = make_query(
            "GetBillingAggregates",
            QueryCommand::One,
            "SELECT LEAST(COALESCE(SUM(ba.free_pages_remaining), 0), 10000) as aggregated_free_pages FROM billing_aggregates ba WHERE ba.customer_id = $1",
            vec![AnalyzedColumn {
                name: "aggregated_free_pages".to_string(),
                neutral_type: "int64".to_string(),
                nullable: false,
                ..Default::default()
            }],
            vec![AnalyzedParam {
                name: "customer_id".to_string(),
                neutral_type: "uuid".to_string(),
                nullable: false,
                position: 1,
                source_relation: None,
                sql_type: None,
            }],
        );

        let result = generate_with_backend(&query, &*backend).unwrap();
        let query_fn = result.query_fn.unwrap();

        assert!(
            query_fn.contains("LEAST(COALESCE(SUM(ba.free_pages_remaining), 0), 10000)"),
            "SQL should preserve original LEAST/COALESCE/SUM function names and casing"
        );
        assert!(
            query_fn.contains("as aggregated_free_pages"),
            "SQL should preserve alias keyword (as)"
        );
    }

    #[test]
    fn test_generated_rust_code_structure() {
        let backend = get_backend("tokio-postgres", "postgresql").unwrap();

        let query = make_query(
            "GetUser",
            QueryCommand::One,
            "SELECT id, name FROM users WHERE id = $1",
            vec![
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
            ],
            vec![AnalyzedParam {
                name: "id".to_string(),
                neutral_type: "int32".to_string(),
                nullable: false,
                position: 1,
                source_relation: None,
                sql_type: None,
            }],
        );

        let result = generate_with_backend(&query, &*backend).unwrap();
        let query_fn = result.query_fn.unwrap();

        assert!(query_fn.contains("pub async fn get_user("));
        assert!(query_fn.contains("tokio_postgres::GenericClient"));
        assert!(query_fn.contains("GetUserRow"));

        assert!(query_fn.contains("SELECT id, name FROM users"));
    }

    // -----------------------------------------------------------------
    // Nested-aggregate degradation pass (degrade_unsupported_nested_structs).
    // -----------------------------------------------------------------

    fn a_nested_struct() -> NestedStructInfo {
        NestedStructInfo {
            name: "get_user_posts_row_posts".to_string(),
            fields: vec![NestedFieldInfo {
                name: "title".to_string(),
                neutral_type: "string".to_string(),
                nullable: false,
            }],
        }
    }

    #[test]
    fn test_nested_struct_shape_unwraps_array() {
        let shape = nested_struct_shape("json_nested<array<GetUserPostsRowPosts>>").unwrap();
        assert!(shape.is_array);
        assert!(!shape.element_nullable);
        assert_eq!(shape.name, "GetUserPostsRowPosts");
    }

    /// The LEFT JOIN form: `json_agg` emits `[null]` for a non-matching row,
    /// so the analyzer wraps the element in `nullable<>`.
    #[test]
    fn test_nested_struct_shape_unwraps_nullable_array_element() {
        let shape = nested_struct_shape("json_nested<array<nullable<GetUserPostsRowPosts>>>").unwrap();
        assert!(shape.is_array);
        assert!(shape.element_nullable);
        assert_eq!(shape.name, "GetUserPostsRowPosts");
    }

    #[test]
    fn test_nested_struct_shape_bare() {
        let shape = nested_struct_shape("json_nested<GetPostAsJsonRowPost>").unwrap();
        assert!(!shape.is_array);
        assert_eq!(shape.name, "GetPostAsJsonRowPost");
    }

    /// The N9 regression: a user's own `@json` mapping resolves to
    /// `json_typed<...>`, a type scythe knows nothing about. It must not be
    /// mistaken for a struct scythe synthesized, or backends keyed off this
    /// (python-psycopg3's row construction) start calling constructors on a
    /// type that may not have one.
    #[test]
    fn test_nested_struct_shape_ignores_user_json_typed_mapping() {
        assert!(nested_struct_shape("json_typed<EventData>").is_none());
    }

    #[test]
    fn test_nested_struct_shape_none_for_ordinary_types() {
        assert!(nested_struct_shape("int32").is_none());
        assert!(nested_struct_shape("json").is_none());
        assert!(nested_struct_shape("array<int32>").is_none());
    }

    #[test]
    fn test_degrade_unsupported_nested_structs_defaults_to_plain_json() {
        let manifest = get_backend("rust-sqlx", "postgresql").unwrap().manifest().clone();
        let backend = StubBackend { manifest };
        let nested = a_nested_struct();
        let columns = vec![
            AnalyzedColumn {
                name: "id".to_string(),
                neutral_type: "int32".to_string(),
                nullable: false,
                ..Default::default()
            },
            AnalyzedColumn {
                name: "posts".to_string(),
                neutral_type: "json_nested<array<GetUserPostsRowPosts>>".to_string(),
                nullable: true,
                ..Default::default()
            },
            AnalyzedColumn {
                name: "profile".to_string(),
                neutral_type: "json_nested<GetUserPostsRowPosts>".to_string(),
                nullable: true,
                ..Default::default()
            },
        ];

        let (degraded, defs, degradations) = degrade_unsupported_nested_structs(&columns, &[nested], &backend).unwrap();

        assert_eq!(
            degraded[0].neutral_type, "int32",
            "an unrelated column must be untouched"
        );
        assert_eq!(
            degraded[1].neutral_type, "json",
            "a backend without an explicit JSON-array mapping must keep the safe plain-json fallback"
        );
        assert_eq!(
            degraded[2].neutral_type, "json",
            "an unsupported row_to_json result must remain a single object"
        );
        assert!(
            defs.is_empty(),
            "an unsupported backend must not emit a struct definition"
        );

        // ~keep GH #147: the rewrite above must not be silent. Every column it
        // touched must produce a diagnostic naming the column, the struct
        // that could not be generated, the fallback it got instead, and the
        // backend responsible -- an unrelated column ("id") must not.
        assert_eq!(degradations.len(), 2, "only the two nested columns were rewritten");
        assert_eq!(degradations[0].column, "posts");
        assert_eq!(degradations[0].struct_name, "GetUserPostsRowPosts");
        assert_eq!(degradations[0].fallback_type, "json");
        assert_eq!(
            degradations[0].backend, "stub-backend",
            "the backend the user configured, from CodegenBackend::name -- not the manifest it borrows"
        );
        assert_eq!(degradations[1].column, "profile");
        assert_eq!(degradations[1].struct_name, "GetUserPostsRowPosts");
        assert_eq!(degradations[1].fallback_type, "json");
        assert_eq!(degradations[1].backend, "stub-backend");
    }

    #[test]
    fn test_degrade_unsupported_nested_structs_uses_explicit_json_array_marker() {
        let backend = get_backend("python-asyncpg", "postgresql").unwrap();
        let nested = a_nested_struct();
        let columns = vec![
            AnalyzedColumn {
                name: "posts".to_string(),
                neutral_type: "json_nested<array<GetUserPostsRowPosts>>".to_string(),
                nullable: true,
                ..Default::default()
            },
            AnalyzedColumn {
                name: "profile".to_string(),
                neutral_type: "json_nested<GetUserPostsRowPosts>".to_string(),
                nullable: true,
                ..Default::default()
            },
        ];

        let (degraded, defs, degradations) =
            degrade_unsupported_nested_structs(&columns, &[nested], &*backend).unwrap();

        assert_eq!(degraded[0].neutral_type, "json_array");
        assert_eq!(degraded[1].neutral_type, "json");
        assert!(defs.is_empty());

        // ~keep The `json_array` marker path must be reported with the fallback it
        // actually used, not a hardcoded "json" -- a caller reporting this
        // finding needs to say what the column *became*.
        assert_eq!(degradations.len(), 2);
        assert_eq!(degradations[0].fallback_type, "json_array");
        assert_eq!(degradations[0].backend, "python-asyncpg");
        assert_eq!(degradations[1].fallback_type, "json");
    }

    /// Minimal backend that opts into nested-struct support, to prove the
    /// degradation pass leaves a supported column and definition alone.
    struct NestedSupportingBackend {
        manifest: BackendManifest,
    }

    impl CodegenBackend for NestedSupportingBackend {
        fn name(&self) -> &str {
            "nested-supporting-backend"
        }
        fn manifest(&self) -> &BackendManifest {
            &self.manifest
        }
        fn manifest_mut(&mut self) -> &mut BackendManifest {
            &mut self.manifest
        }
        fn generate_row_struct(&self, _query_name: &str, _columns: &[ResolvedColumn]) -> Result<String, ScytheError> {
            Ok(String::new())
        }
        fn generate_model_struct(&self, _table_name: &str, _columns: &[ResolvedColumn]) -> Result<String, ScytheError> {
            Ok(String::new())
        }
        fn generate_query_fn(
            &self,
            _analyzed: &AnalyzedQuery,
            _struct_name: &str,
            _columns: &[ResolvedColumn],
            _params: &[ResolvedParam],
        ) -> Result<String, ScytheError> {
            Ok(String::new())
        }
        fn generate_enum_def(&self, _enum_info: &scythe_core::analyzer::EnumInfo) -> Result<String, ScytheError> {
            Ok(String::new())
        }
        fn generate_composite_def(
            &self,
            _composite: &scythe_core::analyzer::CompositeInfo,
        ) -> Result<String, ScytheError> {
            Ok(String::new())
        }
        fn generate_nested_struct_def(&self, nested: &NestedStructInfo) -> Result<Option<String>, ScytheError> {
            Ok(Some(format!("struct {} {{}}", to_pascal_case(&nested.name))))
        }
    }

    #[test]
    fn test_degrade_unsupported_nested_structs_keeps_supported_column_and_collects_def() {
        let manifest = get_backend("rust-sqlx", "postgresql").unwrap().manifest().clone();
        let backend = NestedSupportingBackend { manifest };
        let nested = a_nested_struct();
        let columns = vec![AnalyzedColumn {
            name: "posts".to_string(),
            neutral_type: "json_nested<array<GetUserPostsRowPosts>>".to_string(),
            nullable: true,
            ..Default::default()
        }];

        let (degraded, defs, degradations) = degrade_unsupported_nested_structs(&columns, &[nested], &backend).unwrap();

        assert_eq!(
            degraded[0].neutral_type, "json_nested<array<GetUserPostsRowPosts>>",
            "a supported backend must leave the nested reference untouched"
        );
        assert_eq!(defs.len(), 1);
        assert_eq!(defs[0].name, "get_user_posts_row_posts");
        assert_eq!(defs[0].code, "struct GetUserPostsRowPosts {}");
        assert!(
            degradations.is_empty(),
            "a supported struct must not be reported as degraded"
        );
    }

    /// Backends whose drivers expose a JSON document as a structural value
    /// may explicitly map the distinct `json_array` marker. This marker is
    /// deliberately not `array<json>`: the latter means a PostgreSQL
    /// `json[]` value and can select a typed SQL-array reader.
    #[test]
    fn test_structural_backends_match_json_array_baseline() {
        for backend_name in ["python-asyncpg", "elixir-postgrex", "ruby-pg"] {
            let backend = get_backend(backend_name, "postgresql").unwrap();

            let baseline = make_query(
                "GetUserPosts",
                QueryCommand::Many,
                "SELECT json_agg(p.*) AS posts FROM users u JOIN posts p ON u.id = p.user_id",
                vec![AnalyzedColumn {
                    name: "posts".to_string(),
                    neutral_type: "json_array".to_string(),
                    nullable: true,
                    ..Default::default()
                }],
                vec![],
            );

            let mut nested_query = baseline.clone();
            nested_query.columns[0].neutral_type = "json_nested<array<GetUserPostsRowPosts>>".to_string();
            nested_query.nested_structs = vec![a_nested_struct()];

            let baseline_result = generate_with_backend(&baseline, &*backend).unwrap();
            let nested_result = generate_with_backend(&nested_query, &*backend).unwrap();

            assert_eq!(
                baseline_result.row_struct, nested_result.row_struct,
                "{backend_name} row struct output must match the JSON array baseline"
            );
            assert_eq!(
                baseline_result.query_fn, nested_result.query_fn,
                "{backend_name} query output must match the JSON array baseline"
            );
            assert_eq!(baseline_result.model_struct, nested_result.model_struct);
        }
    }

    #[test]
    fn test_php_backends_keep_native_nested_json_rows() {
        for backend_name in ["php-pdo", "php-amphp"] {
            let backend = get_backend(backend_name, "postgresql").unwrap();
            let baseline = make_query(
                "GetUserPosts",
                QueryCommand::Many,
                "SELECT json_agg(p.*) AS posts FROM users u JOIN posts p ON u.id = p.user_id",
                vec![AnalyzedColumn {
                    name: "posts".to_string(),
                    neutral_type: "json_array".to_string(),
                    nullable: true,
                    ..Default::default()
                }],
                vec![],
            );
            let mut nested_query = baseline.clone();
            nested_query.columns[0].neutral_type = "json_nested<array<GetUserPostsRowPosts>>".to_string();
            let mut nested = a_nested_struct();
            nested.fields.push(NestedFieldInfo {
                name: "high_precision_total".to_string(),
                neutral_type: "decimal".to_string(),
                nullable: false,
            });
            nested_query.nested_structs = vec![nested];

            let baseline_result = generate_with_backend(&baseline, &*backend).unwrap();
            let nested_result = generate_with_backend(&nested_query, &*backend).unwrap();

            assert_ne!(
                baseline_result.row_struct, nested_result.row_struct,
                "{backend_name} must retain its typed nested JSON row instead of degrading"
            );
            assert_eq!(nested_result.nested_struct_defs.len(), 1);
            let nested_def = &nested_result.nested_struct_defs[0].code;
            assert!(
                nested_def.contains("public float $high_precision_total,")
                    && nested_def.contains("high_precision_total: (float) $value['high_precision_total']")
                    && !nested_def.contains("@var string"),
                "{backend_name} must expose JSON numeric values as floats instead of pretending the decoded value is an exact string:\n{nested_def}"
            );
            assert!(
                nested_result.degraded_nested_structs.is_empty(),
                "{backend_name} must not report native nested JSON support as degraded"
            );
        }
    }

    /// A typed SQL-array backend must retain the old plain-JSON path. If a
    /// nested aggregate were degraded to `array<json>`, C# would declare a
    /// `List<string>` but read it through the untyped `GetValue` accessor.
    #[test]
    fn test_csharp_nested_aggregate_matches_plain_json_baseline() {
        let backend = get_backend("csharp-npgsql", "postgresql").unwrap();
        let baseline = make_query(
            "GetUserPosts",
            QueryCommand::Many,
            "SELECT json_agg(p.*) AS posts FROM users u JOIN posts p ON u.id = p.user_id",
            vec![AnalyzedColumn {
                name: "posts".to_string(),
                neutral_type: "json".to_string(),
                nullable: true,
                ..Default::default()
            }],
            vec![],
        );

        let mut nested_query = baseline.clone();
        nested_query.columns[0].neutral_type = "json_nested<array<GetUserPostsRowPosts>>".to_string();
        nested_query.nested_structs = vec![a_nested_struct()];

        let baseline_result = generate_with_backend(&baseline, &*backend).unwrap();
        let nested_result = generate_with_backend(&nested_query, &*backend).unwrap();

        assert_eq!(baseline_result.row_struct, nested_result.row_struct);
        assert_eq!(baseline_result.query_fn, nested_result.query_fn);
        assert_eq!(baseline_result.model_struct, nested_result.model_struct);
        assert_eq!(baseline_result.enum_def, nested_result.enum_def);
        assert_eq!(baseline_result.nested_struct_defs, nested_result.nested_struct_defs);
        assert!(
            nested_result
                .row_struct
                .as_deref()
                .is_some_and(|row| row.contains("string? Posts"))
        );
        assert!(
            nested_result
                .query_fn
                .as_deref()
                .is_some_and(|query_fn| query_fn.contains("reader.GetString(0)"))
        );
    }

    // -----------------------------------------------------------------
    // #187: an enum or composite inside `array<...>` must be both
    // referenced *and* defined, not just referenced.
    // -----------------------------------------------------------------

    #[test]
    fn test_enum_inside_array_is_emitted_not_just_referenced() {
        let backend = get_backend("rust-sqlx", "postgresql").unwrap();
        let mut query = make_query(
            "GetMany",
            QueryCommand::Many,
            "SELECT id, many_status FROM t",
            vec![
                AnalyzedColumn {
                    name: "id".to_string(),
                    neutral_type: "int32".to_string(),
                    nullable: false,
                    ..Default::default()
                },
                AnalyzedColumn {
                    name: "many_status".to_string(),
                    neutral_type: "array<enum::user_status>".to_string(),
                    nullable: false,
                    ..Default::default()
                },
            ],
            vec![],
        );
        query.enums = vec![EnumInfo {
            sql_name: "user_status".to_string(),
            values: vec!["active".to_string(), "banned".to_string()],
        }];

        let result = generate_with_backend(&query, &*backend).unwrap();

        let enum_def = result
            .enum_def
            .expect("an enum reached only through array<enum::...> must still get a definition emitted");
        assert!(
            enum_def.contains("pub enum UserStatus"),
            "expected a UserStatus enum definition; got:\n{enum_def}"
        );

        let row_struct = result.row_struct.unwrap();
        assert!(
            row_struct.contains("Vec<UserStatus>"),
            "row struct must reference the array of the enum; got:\n{row_struct}"
        );
    }

    #[test]
    fn test_composite_inside_array_is_emitted_not_just_referenced() {
        use scythe_core::analyzer::{CompositeFieldInfo, CompositeInfo};

        let backend = get_backend("rust-sqlx", "postgresql").unwrap();
        let mut query = make_query(
            "GetManyAddrs",
            QueryCommand::Many,
            "SELECT id, addrs FROM t",
            vec![
                AnalyzedColumn {
                    name: "id".to_string(),
                    neutral_type: "int32".to_string(),
                    nullable: false,
                    ..Default::default()
                },
                AnalyzedColumn {
                    name: "addrs".to_string(),
                    neutral_type: "array<composite::address>".to_string(),
                    nullable: false,
                    ..Default::default()
                },
            ],
            vec![],
        );
        query.composites = vec![CompositeInfo {
            sql_name: "address".to_string(),
            fields: vec![CompositeFieldInfo {
                name: "street".to_string(),
                neutral_type: "string".to_string(),
                nullable: false,
            }],
        }];

        let result = generate_with_backend(&query, &*backend).unwrap();

        let model = result
            .model_struct
            .expect("a composite reached only through array<composite::...> must still get a definition emitted");
        assert!(
            model.contains("pub struct Address"),
            "expected an Address composite definition; got:\n{model}"
        );
    }

    // -----------------------------------------------------------------
    // Unfiled: a composite reachable only as another composite's field --
    // found alongside the JVM composite `fromText` fix in ddb7bb00.
    // -----------------------------------------------------------------

    /// Must fail before the fix: `outer_shape` is selected directly (so its own definition was
    /// already emitted before this fix), but `inner_point` -- the type of `outer_shape`'s own
    /// `origin` field -- is referenced by no column or param directly. Before the reachability
    /// walk, `reachable_composite_names` didn't exist and the loop only checked
    /// `type_referenced_by_columns`/`nested_refs`, so `inner_point`'s definition was silently
    /// skipped even though `analyzed.composites` already carried it.
    #[test]
    fn test_composite_reachable_only_through_another_composites_field_is_emitted() {
        use scythe_core::analyzer::{CompositeFieldInfo, CompositeInfo};

        let backend = get_backend("rust-sqlx", "postgresql").unwrap();
        let mut query = make_query(
            "GetShape",
            QueryCommand::One,
            "SELECT id, bounds FROM shapes",
            vec![
                AnalyzedColumn {
                    name: "id".to_string(),
                    neutral_type: "int32".to_string(),
                    nullable: false,
                    ..Default::default()
                },
                AnalyzedColumn {
                    name: "bounds".to_string(),
                    neutral_type: "composite::outer_shape".to_string(),
                    nullable: false,
                    ..Default::default()
                },
            ],
            vec![],
        );
        query.composites = vec![
            CompositeInfo {
                sql_name: "outer_shape".to_string(),
                fields: vec![CompositeFieldInfo {
                    name: "origin".to_string(),
                    neutral_type: "composite::inner_point".to_string(),
                    nullable: false,
                }],
            },
            CompositeInfo {
                sql_name: "inner_point".to_string(),
                fields: vec![CompositeFieldInfo {
                    name: "x".to_string(),
                    neutral_type: "int32".to_string(),
                    nullable: false,
                }],
            },
        ];

        let result = generate_with_backend(&query, &*backend).unwrap();
        let model = result
            .model_struct
            .expect("outer_shape, selected directly, must get a definition emitted");

        assert!(
            model.contains("pub struct OuterShape"),
            "expected an OuterShape composite definition; got:\n{model}"
        );
        assert!(
            model.contains("pub struct InnerPoint"),
            "inner_point, reachable only through outer_shape's own field list, must also get a \
             definition emitted; got:\n{model}"
        );
    }

    #[test]
    fn file_wide_nested_composite_promotion_uses_nested_capable_definition() {
        use scythe_core::analyzer::{CompositeFieldInfo, CompositeInfo};

        let backend = get_backend("rust-sqlx", "postgresql").unwrap();
        let mut query = make_query(
            "RoundTripAddress",
            QueryCommand::One,
            "SELECT $1::user_address AS address",
            vec![AnalyzedColumn {
                name: "address".to_string(),
                neutral_type: "composite::user_address".to_string(),
                nullable: false,
                ..Default::default()
            }],
            vec![AnalyzedParam {
                name: "address".to_string(),
                neutral_type: "composite::user_address".to_string(),
                nullable: false,
                position: 1,
                source_relation: None,
                sql_type: None,
            }],
        );
        query.composites = vec![CompositeInfo {
            sql_name: "user_address".to_string(),
            fields: vec![CompositeFieldInfo {
                name: "street".to_string(),
                neutral_type: "string".to_string(),
                nullable: false,
            }],
        }];
        let nested_names = AHashSet::from_iter(["user_address".to_string()]);

        let result =
            generate_with_backend_and_overrides_and_nested_composites(&query, backend.as_ref(), &[], &nested_names)
                .unwrap();
        let definition = result.model_struct.unwrap();

        assert!(definition.contains("serde::Serialize"), "{definition}");
        assert!(definition.contains("serde::Deserialize"), "{definition}");
        assert_eq!(definition.matches("pub struct UserAddress").count(), 1);
    }

    /// Must fail before the fix: `analyzed.composites` arrives in the analyzer's
    /// breadth-first discovery order, which puts a composite *before* the nested
    /// composite its own field names -- so the emission loop, which walked that
    /// vector directly, wrote `OuterShape` ahead of `InnerPoint`. Rust, TypeScript
    /// and the JVM backends hoist declarations and never noticed; python's
    /// `@dataclass` annotations are evaluated when the class body runs, so the
    /// generated module raised `NameError` on import. Found by
    /// `python_composite_enum_read_regression.rs`, whose `poly` pass runs ruff over
    /// the emitted file and reported `F821 Undefined name`.
    #[test]
    fn composites_are_emitted_after_the_composites_their_fields_reference() {
        use scythe_core::analyzer::{CompositeFieldInfo, CompositeInfo};

        let composites = vec![
            CompositeInfo {
                sql_name: "outer_shape".to_string(),
                fields: vec![CompositeFieldInfo {
                    name: "origin".to_string(),
                    neutral_type: "array<composite::inner_point>".to_string(),
                    nullable: false,
                }],
            },
            CompositeInfo {
                sql_name: "inner_point".to_string(),
                fields: vec![CompositeFieldInfo {
                    name: "unit".to_string(),
                    neutral_type: "composite::scale".to_string(),
                    nullable: false,
                }],
            },
            CompositeInfo {
                sql_name: "scale".to_string(),
                fields: vec![CompositeFieldInfo {
                    name: "factor".to_string(),
                    neutral_type: "int32".to_string(),
                    nullable: false,
                }],
            },
        ];

        let ordered: Vec<&str> = composites_in_dependency_order(&composites)
            .iter()
            .map(|c| c.sql_name.as_str())
            .collect();

        // Two levels deep, and the outer edge is wrapped in `array<...>` -- the
        // dependency has to be found through `unwrap_containers`, not by an exact
        // `composite::` prefix match on the raw field type.
        assert_eq!(ordered, vec!["scale", "inner_point", "outer_shape"]);
    }

    /// A cycle cannot arise from a catalog PostgreSQL accepted, but the walk must
    /// still terminate and still emit every composite exactly once rather than
    /// recursing forever on a catalog assembled some other way.
    #[test]
    fn composites_in_dependency_order_terminates_on_a_cycle() {
        use scythe_core::analyzer::{CompositeFieldInfo, CompositeInfo};

        let composites = vec![
            CompositeInfo {
                sql_name: "a".to_string(),
                fields: vec![CompositeFieldInfo {
                    name: "b".to_string(),
                    neutral_type: "composite::b".to_string(),
                    nullable: false,
                }],
            },
            CompositeInfo {
                sql_name: "b".to_string(),
                fields: vec![CompositeFieldInfo {
                    name: "a".to_string(),
                    neutral_type: "composite::a".to_string(),
                    nullable: false,
                }],
            },
        ];

        let ordered: Vec<&str> = composites_in_dependency_order(&composites)
            .iter()
            .map(|c| c.sql_name.as_str())
            .collect();

        assert_eq!(ordered.len(), 2, "every composite must still be emitted exactly once");
        assert!(ordered.contains(&"a") && ordered.contains(&"b"));
    }

    #[test]
    fn test_unwrap_containers() {
        assert_eq!(unwrap_containers("enum::user_status"), "enum::user_status");
        assert_eq!(unwrap_containers("array<enum::user_status>"), "enum::user_status");
        assert_eq!(unwrap_containers("array<composite::address>"), "composite::address");
        assert_eq!(
            unwrap_containers("array<nullable<enum::user_status>>"),
            "enum::user_status"
        );
        assert_eq!(unwrap_containers("nullable<array<int32>>"), "int32");
        assert_eq!(unwrap_containers("int32"), "int32");
    }

    // -----------------------------------------------------------------
    // #188: a `:grouped` parent column named `children` must not silently
    // collide with the synthesized `children` field.
    // -----------------------------------------------------------------

    #[test]
    fn test_grouped_parent_column_named_children_collides_with_synthesized_field() {
        let backend = get_backend("rust-sqlx", "postgresql").unwrap();
        let parent_cols = vec![
            AnalyzedColumn {
                name: "id".to_string(),
                neutral_type: "int32".to_string(),
                nullable: false,
                ..Default::default()
            },
            AnalyzedColumn {
                name: "children".to_string(),
                neutral_type: "string".to_string(),
                nullable: false,
                ..Default::default()
            },
        ];
        let child_cols = vec![AnalyzedColumn {
            name: "order_id".to_string(),
            neutral_type: "int32".to_string(),
            nullable: false,
            ..Default::default()
        }];
        let all_cols = [parent_cols.clone(), child_cols.clone()].concat();

        let query = AnalyzedQuery::build(|aq| {
            aq.name = "GetUsersWithOrders".to_string();
            aq.command = QueryCommand::Grouped;
            aq.sql = "-- @name GetUsersWithOrders\n-- @returns :grouped\n-- @group_by users.id\n\
                  SELECT u.id, u.children, o.id AS order_id\n\
                  FROM users u\n\
                  JOIN orders o ON o.user_id = u.id"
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
        });

        let result = generate_with_backend(&query, &*backend);
        let err = result.expect_err(
            "a parent column literally named 'children' must be rejected, not silently \
             produce two `children` fields on the generated struct",
        );
        assert_eq!(err.code, ErrorCode::DuplicateAlias);
        assert!(
            err.message.contains("children"),
            "error should name the colliding field, got: {}",
            err.message
        );
    }

    // -----------------------------------------------------------------
    // #164: `SELECT *` must declare and reference the same struct name,
    // across every registered backend -- not just the two (rust-sqlx,
    // rust-tokio-postgres) that used to get it right by hand.
    // -----------------------------------------------------------------

    /// Strip line comments (`//`, `#`), block comments (`/* ... */`), and
    /// triple-quoted docstrings (`"""..."""`, `'''...'''`) from generated
    /// source.
    ///
    /// Every backend's doc comment for a `SELECT *` query says something
    /// like "Row type for User query" / "Fetch all User rows" -- the *SQL*
    /// entity name in prose, which is a whole-word match for `struct_name`
    /// that has nothing to do with whether the code actually declares or
    /// references that identifier. Without stripping these first,
    /// [`contains_identifier`] finds "User" in that prose and reports a
    /// backend as correct when its actual declaration says `UserRow`.
    fn strip_comments(source: &str) -> String {
        let mut out = String::with_capacity(source.len());
        let mut i = 0;
        while i < source.len() {
            let rest = &source[i..];
            if rest.starts_with("//") || rest.starts_with('#') {
                match rest.find('\n') {
                    Some(nl) => i += nl,
                    None => i = source.len(),
                }
                continue;
            }
            if rest.starts_with("/*") {
                match rest.find("*/") {
                    Some(end) => i += end + 2,
                    None => i = source.len(),
                }
                continue;
            }
            if let Some(quote) = ["\"\"\"", "'''"].into_iter().find(|q| rest.starts_with(q)) {
                match rest[quote.len()..].find(quote) {
                    Some(end) => i += quote.len() + end + quote.len(),
                    None => i = source.len(),
                }
                continue;
            }
            let ch = rest.chars().next().expect("i < source.len()");
            out.push(ch);
            i += ch.len_utf8();
        }
        out
    }

    /// Whether `needle` appears in `haystack` as a whole identifier --
    /// bounded by a non-identifier character (or a string edge) on both
    /// sides.
    ///
    /// The 50+ backends here don't share one declaration/reference syntax
    /// (`pub struct X {`, `export interface X {`, `type X struct {`,
    /// `class X:`, `record X(...)`, `object XTable : IntIdTable(...)`, ...),
    /// so this test cannot parse each one's grammar and still be a single
    /// check "worth more than a per-backend one". What every one of them
    /// does share is spelling the struct/class/record name as one
    /// identifier token -- so a boundary-aware substring search is enough
    /// to tell "declares/references `User`" apart from "declares/references
    /// `UserRow`" without knowing any backend's actual syntax.
    fn contains_identifier(haystack: &str, needle: &str) -> bool {
        if needle.is_empty() {
            return false;
        }
        let is_ident_char = |c: char| c.is_alphanumeric() || c == '_';
        let mut start = 0;
        while let Some(rel) = haystack[start..].find(needle) {
            let idx = start + rel;
            let before_ok = haystack[..idx].chars().next_back().is_none_or(|c| !is_ident_char(c));
            let after_ok = haystack[idx + needle.len()..]
                .chars()
                .next()
                .is_none_or(|c| !is_ident_char(c));
            if before_ok && after_ok {
                return true;
            }
            start = idx + 1;
            if start >= haystack.len() {
                break;
            }
        }
        false
    }

    /// Every backend `get_backend` recognizes, keyed by its canonical
    /// (first-listed) name in `backends::get_backend`'s match arms.
    pub(crate) const ALL_BACKEND_NAMES: &[&str] = &[
        "rust-sqlx",
        "rust-tokio-postgres",
        "python-psycopg3",
        "python-asyncpg",
        "python-aiomysql",
        "python-aiosqlite",
        "python-duckdb",
        "typescript-postgres",
        "javascript-postgres",
        "typescript-pg",
        "javascript-pg",
        "typescript-mysql2",
        "javascript-mysql2",
        "typescript-better-sqlite3",
        "javascript-better-sqlite3",
        "typescript-duckdb",
        "javascript-duckdb",
        "typescript-node-sqlite",
        "javascript-node-sqlite",
        "typescript-wasm-sqlite",
        "javascript-wasm-sqlite",
        "typescript-kysely",
        "go-database-sql",
        "go-pgx",
        "java-jdbc",
        "java-r2dbc",
        "kotlin-exposed",
        "kotlin-jdbc",
        "kotlin-r2dbc",
        "csharp-npgsql",
        "csharp-mysqlconnector",
        "csharp-microsoft-sqlite",
        "elixir-postgrex",
        "elixir-ecto",
        "elixir-myxql",
        "elixir-exqlite",
        "ruby-pg",
        "ruby-mysql2",
        "ruby-sqlite3",
        "ruby-trilogy",
        "php-pdo",
        "php-amphp",
        "rust-tiberius",
        "python-pyodbc",
        "typescript-mssql",
        "javascript-mssql",
        "csharp-sqlclient",
        "ruby-tiny-tds",
        "elixir-tds",
        "rust-sibyl",
        "python-oracledb",
        "typescript-oracledb",
        "javascript-oracledb",
        "go-godror",
        "csharp-oracle",
        "ruby-oci8",
        "elixir-jamdb",
        "python-snowflake",
        "typescript-snowflake",
        "javascript-snowflake",
        "go-gosnowflake",
        "csharp-snowflake",
    ];

    /// `get_backend(name, engine)` rejects an engine the backend's manifest
    /// doesn't cover (e.g. `go-database-sql` has no PostgreSQL manifest at
    /// all); try engines in order and use whichever one the backend
    /// actually accepts, since this test cares about naming consistency,
    /// not which engine.
    fn backend_for_select_star(name: &str) -> Box<dyn CodegenBackend> {
        const ENGINES: &[&str] = &[
            "postgresql",
            "mysql",
            "sqlite",
            "mssql",
            "mariadb",
            "duckdb",
            "oracle",
            "snowflake",
            "redshift",
        ];
        for engine in ENGINES {
            if let Ok(backend) = get_backend(name, engine) {
                return backend;
            }
        }
        panic!("no known engine works for backend '{name}'");
    }

    fn select_star_query() -> AnalyzedQuery {
        let mut query = make_query(
            "GetAllUsers",
            QueryCommand::Many,
            "SELECT * FROM users",
            vec![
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
            ],
            vec![],
        );
        query.source_table = Some("users".to_string());
        query
    }

    /// One entry in [`KNOWN_DIVERGENT_BACKENDS`] or [`NOT_APPLICABLE_BACKENDS`]:
    /// a backend name paired with why it is listed, so the list doubles as
    /// its own documentation.
    struct BackendNote {
        backend: &'static str,
        reason: &'static str,
    }

    /// Ratcheting allowlist for
    /// [`test_select_star_declares_and_references_the_same_struct_name_across_all_backends`],
    /// matching the pattern established by `scripts/torture-expected-failures.txt`
    /// / `scripts/check-generated-backends.py`: the test fails in *both*
    /// directions --
    /// - a backend not listed here that diverges is a regression: investigate,
    ///   don't just add a line.
    /// - a backend listed here that now agrees means this entry is stale: the
    ///   underlying defect was fixed, delete the line.
    ///
    /// No percentage, no tolerance, no `#[ignore]`: every entry names one
    /// backend and one reason, and the list is forced to shrink to empty as
    /// backends get fixed instead of silently rotting.
    ///
    /// It started at 50 entries. The 49 that shared the `row_suffix`
    /// delegation bug are gone: `generate_model_struct` and
    /// `generate_row_struct` are now both provided methods that name the
    /// type once — through [`model_struct_name`] and [`row_struct_name`]
    /// respectively — and hand that final name to the backend's
    /// `generate_struct_decl`, which is contractually forbidden from
    /// deriving another one (#164). There is no per-backend name derivation
    /// left for a 50th backend to get wrong.
    ///
    /// It is now empty. The last entry was `kotlin-exposed`, whose
    /// `generate_model_struct` emitted an Exposed `object XTable :
    /// IntIdTable(...)` in place of a row type entirely, so the shared naming
    /// fix could not reach it. It now emits both — the table object, because
    /// that genuinely is the Exposed idiom, and the row `data class`, because
    /// `determine_struct_name` constructs that type regardless and leaving it
    /// undeclared is what #214 was about.
    const KNOWN_DIVERGENT_BACKENDS: &[BackendNote] = &[];

    /// Backends this check cannot render a verdict on at all -- distinct
    /// from [`KNOWN_DIVERGENT_BACKENDS`], which lists backends the check
    /// *did* run and found broken. The `javascript-*` backends type
    /// their generated functions entirely through JSDoc comments (see
    /// `generate_js_typedef_row_struct` / the `js_mode` branches in
    /// `backends/typescript_*.rs`): both the struct name they declare and
    /// the one they reference live only inside comment text, which
    /// [`strip_comments`] deliberately removes before matching (see its own
    /// doc comment for why -- otherwise unrelated prose like "Fetch all User
    /// rows" reads as a match). After stripping there is no runtime
    /// identifier left to check either way, so this check always reports
    /// both sides as absent regardless of whether the row_suffix bug is
    /// fixed. Excluding these from the pass/fail logic entirely, but
    /// listing them here by name and reason, is what keeps that exclusion
    /// visible instead of reading as a quiet, unexplained pass -- the same
    /// defect shape (a skip that looks like a pass) this whole effort exists
    /// to catch.
    const NOT_APPLICABLE_BACKENDS: &[BackendNote] = &[
        BackendNote {
            backend: "javascript-postgres",
            reason: "js_mode types via JSDoc comments only; no runtime identifier for either side of \
                      the check to find once comments are stripped",
        },
        BackendNote {
            backend: "javascript-pg",
            reason: "js_mode types via JSDoc comments only; no runtime identifier for either side of \
                      the check to find once comments are stripped",
        },
        BackendNote {
            backend: "javascript-mysql2",
            reason: "js_mode types via JSDoc comments only; no runtime identifier for either side of \
                      the check to find once comments are stripped",
        },
        BackendNote {
            backend: "javascript-better-sqlite3",
            reason: "js_mode types via JSDoc comments only; no runtime identifier for either side of \
                      the check to find once comments are stripped",
        },
        BackendNote {
            backend: "javascript-node-sqlite",
            reason: "js_mode types via JSDoc comments only; no runtime identifier for either side of \
                      the check to find once comments are stripped",
        },
        BackendNote {
            backend: "javascript-wasm-sqlite",
            reason: "js_mode types via JSDoc comments only; no runtime identifier for either side of \
                      the check to find once comments are stripped",
        },
        BackendNote {
            backend: "javascript-snowflake",
            reason: "js_mode types via JSDoc comments only; no runtime identifier for either side of \
                      the check to find once comments are stripped",
        },
        BackendNote {
            backend: "javascript-duckdb",
            reason: "js_mode types via JSDoc comments only; no runtime identifier for either side of \
                      the check to find once comments are stripped",
        },
        BackendNote {
            backend: "javascript-oracledb",
            reason: "js_mode types via JSDoc comments only; no runtime identifier for either side of \
                      the check to find once comments are stripped",
        },
        BackendNote {
            backend: "javascript-mssql",
            reason: "js_mode types via JSDoc comments only; no runtime identifier for either side of \
                      the check to find once comments are stripped",
        },
    ];

    /// The placeholder count check lexes under `backend.sql_dialect()`, so it
    /// must be the dialect of the engine the backend was requested for. The
    /// expectation is written out here, not derived from the engine name the
    /// way the implementation does, so a wrong mapping fails.
    #[test]
    fn test_sql_dialect_matches_the_requested_engine_for_every_backend() {
        use scythe_core::SqlDialect::{MsSql, MySQL, Oracle, PostgreSQL, SQLite, Snowflake};
        const ENGINE_DIALECTS: &[(&str, scythe_core::SqlDialect)] = &[
            ("postgresql", PostgreSQL),
            ("cockroachdb", PostgreSQL),
            ("mysql", MySQL),
            ("mariadb", MySQL),
            ("sqlite", SQLite),
            ("duckdb", PostgreSQL),
            ("redshift", PostgreSQL),
            ("mssql", MsSql),
            ("oracle", Oracle),
            ("snowflake", Snowflake),
        ];
        let expected_dialect = |engine: &str| {
            ENGINE_DIALECTS
                .iter()
                .find_map(|(name, dialect)| (*name == engine).then_some(*dialect))
                .unwrap_or_else(|| panic!("engine {engine} has no expected dialect in ENGINE_DIALECTS"))
        };
        for &name in ALL_BACKEND_NAMES {
            let mut engines: Vec<String> = ENGINE_DIALECTS
                .iter()
                .map(|(engine, _)| *engine)
                .filter(|engine| get_backend(name, engine).is_ok())
                .map(str::to_string)
                .collect();
            assert!(
                !engines.is_empty(),
                "{name}: no engine in ENGINE_DIALECTS builds this backend"
            );
            for engine in &engines.clone() {
                let backend = get_backend(name, engine).unwrap();
                engines.extend(backend.supported_engines().iter().map(|e| (*e).to_string()));
            }
            for engine in engines {
                let backend = get_backend(name, &engine)
                    .unwrap_or_else(|err| panic!("{name} advertises engine {engine} but cannot build it: {err}"));
                assert_eq!(
                    backend.sql_dialect(),
                    expected_dialect(&engine),
                    "{name} built for {engine}"
                );
            }
        }
    }

    /// Ratcheting guard for #164: `SELECT *` must declare and reference the
    /// same struct name. Every backend not in [`KNOWN_DIVERGENT_BACKENDS`]
    /// or [`NOT_APPLICABLE_BACKENDS`] must agree; every backend in
    /// `KNOWN_DIVERGENT_BACKENDS` must currently disagree (a stale entry
    /// fails the test exactly as loudly as a regression does -- see that
    /// const's doc comment). This makes the list impossible to forget about:
    /// it can only shrink, never quietly rot.
    #[test]
    fn test_select_star_declares_and_references_the_same_struct_name_across_all_backends() {
        let query = select_star_query();

        let mut regressions = Vec::new();
        let mut stale_entries = Vec::new();
        let mut seen_not_applicable: Vec<&str> = Vec::new();

        for &name in ALL_BACKEND_NAMES {
            if let Some(note) = NOT_APPLICABLE_BACKENDS.iter().find(|n| n.backend == name) {
                seen_not_applicable.push(note.backend);
                continue;
            }

            let backend = backend_for_select_star(name);
            let struct_name = determine_struct_name(&query, backend.manifest());

            let agrees = match generate_with_backend(&query, &*backend) {
                Err(_) => false,
                Ok(result) => match (result.model_struct, result.query_fn) {
                    (Some(model_struct), Some(query_fn)) => {
                        let declared = contains_identifier(&strip_comments(&model_struct), &struct_name);
                        let referenced = contains_identifier(&strip_comments(&query_fn), &struct_name);
                        declared && referenced
                    }
                    _ => false,
                },
            };

            let listed = KNOWN_DIVERGENT_BACKENDS.iter().find(|n| n.backend == name);
            match (agrees, listed) {
                (true, Some(_)) => stale_entries.push(name),
                (false, None) => regressions.push(name),
                // Confirmed still divergent for the reason on file -- print
                // it (visible with `--nocapture`) so `reason` is more than
                // documentation nobody's code path ever reads.
                (false, Some(note)) => eprintln!("expected divergence, {name}: {}", note.reason),
                (true, None) => {}
            }
        }

        // NOT_APPLICABLE_BACKENDS naming a backend ALL_BACKEND_NAMES doesn't
        // know about would silently exclude nothing (the `if let` above
        // never matches it) -- catch that the same way a stale
        // KNOWN_DIVERGENT_BACKENDS entry is caught, rather than let the
        // exclusion quietly fail to apply.
        let unknown_not_applicable: Vec<&str> = NOT_APPLICABLE_BACKENDS
            .iter()
            .map(|n| n.backend)
            .filter(|b| !seen_not_applicable.contains(b))
            .collect();

        let mut failures = Vec::new();
        for name in &regressions {
            let reason = "diverges on SELECT * struct naming and is not in KNOWN_DIVERGENT_BACKENDS";
            failures.push(format!(
                "REGRESSION: {name}: {reason} -- investigate before adding a line"
            ));
        }
        for name in &stale_entries {
            failures.push(format!(
                "STALE ALLOWLIST: {name}: listed in KNOWN_DIVERGENT_BACKENDS but now agrees -- delete its entry"
            ));
        }
        for name in &unknown_not_applicable {
            failures.push(format!(
                "STALE ALLOWLIST: {name}: listed in NOT_APPLICABLE_BACKENDS but is not in ALL_BACKEND_NAMES"
            ));
        }

        assert!(
            failures.is_empty(),
            "{} of {} backends need attention:\n{}",
            failures.len(),
            ALL_BACKEND_NAMES.len(),
            failures.join("\n")
        );
    }

    /// A `?` glued to an operator is a placeholder followed by that operator
    /// outside PostgreSQL, so every backend that targets another engine rewrites
    /// it under its own dialect, in agreement with the placeholder count check.
    #[test]
    fn non_postgresql_backends_rewrite_a_question_mark_glued_to_an_operator_as_a_placeholder() {
        let cases = [
            (
                "python-aiomysql",
                "mysql",
                "SELECT id FROM t WHERE c = ?-1",
                "WHERE c = %s-1",
            ),
            (
                "python-aiomysql",
                "mysql",
                "SELECT id FROM t WHERE c LIKE ?||'%'",
                "WHERE c LIKE %s||'%%'",
            ),
            (
                "python-aiosqlite",
                "sqlite",
                "SELECT id FROM t WHERE c = ?-1",
                "WHERE c = ?-1",
            ),
            (
                "python-aiosqlite",
                "sqlite",
                "SELECT id FROM t WHERE c LIKE ?||'%'",
                "WHERE c LIKE ?||'%'",
            ),
            (
                "csharp-microsoft-sqlite",
                "sqlite",
                "SELECT id FROM t WHERE c = ?-1",
                "WHERE c = ?1-1",
            ),
            (
                "csharp-microsoft-sqlite",
                "sqlite",
                "SELECT id FROM t WHERE c LIKE ?||'%'",
                "WHERE c LIKE ?1||'%'",
            ),
        ];
        for (name, engine, sql, expected) in cases {
            let query = make_query(
                "FindT",
                QueryCommand::Many,
                sql,
                vec![AnalyzedColumn {
                    name: "id".to_string(),
                    neutral_type: "int32".to_string(),
                    nullable: false,
                    ..Default::default()
                }],
                vec![AnalyzedParam {
                    name: "c".to_string(),
                    neutral_type: "int32".to_string(),
                    nullable: false,
                    position: 1,
                    source_relation: None,
                    sql_type: None,
                }],
            );
            let backend = get_backend(name, engine).unwrap();
            let query_fn = generate_with_backend(&query, &*backend)
                .unwrap_or_else(|err| panic!("{name} ({engine}): {sql}: {err}"))
                .query_fn
                .unwrap();
            assert!(query_fn.contains(expected), "{name} ({engine}): {sql}\n{query_fn}");
        }
    }

    fn named_row_query(row_name: &str) -> AnalyzedQuery {
        let mut query = make_query(
            "GetUser",
            QueryCommand::One,
            "SELECT id FROM users LIMIT 1",
            vec![AnalyzedColumn {
                name: "id".to_string(),
                neutral_type: "int32".to_string(),
                nullable: false,
                ..Default::default()
            }],
            vec![],
        );
        query.row_name = Some(row_name.to_string());
        query
    }

    #[test]
    fn named_row_may_not_shadow_a_name_the_generated_module_imports() {
        for (backend_name, engine, row_name) in [
            ("typescript-pg", "postgresql", "PoolClient"),
            ("typescript-better-sqlite3", "sqlite", "Database"),
            ("typescript-mysql2", "mysql", "RowDataPacket"),
        ] {
            let backend = get_backend(backend_name, engine).unwrap();
            let message = generate_with_backend(&named_row_query(row_name), &*backend)
                .expect_err(&format!("{backend_name}: @row {row_name} must be rejected"))
                .to_string();
            assert!(
                message.contains(&format!("@row '{row_name}' (query 'GetUser')")),
                "{backend_name}: {message}"
            );
            assert!(
                message.contains("already imports or declares") && message.contains(&format!("`{row_name}Row`")),
                "{backend_name}: {message}"
            );
        }
    }

    #[test]
    fn named_row_may_not_shadow_a_global_type_or_reuse_a_contextual_keyword() {
        let backend = get_backend("typescript-pg", "postgresql").unwrap();
        for (row_name, expected) in [
            ("Promise", "would shadow the global `Promise` type"),
            ("Array", "would shadow the global `Array` type"),
            ("Record", "would shadow the global `Record` type"),
            ("Date", "would shadow the global `Date` type"),
            ("Buffer", "would shadow the global `Buffer` type"),
            ("async", "reserved or contextual keyword"),
            ("type", "reserved or contextual keyword"),
            ("from", "reserved or contextual keyword"),
        ] {
            let message = generate_with_backend(&named_row_query(row_name), &*backend)
                .expect_err(&format!("@row {row_name} must be rejected"))
                .to_string();
            assert!(
                message.contains(&format!("@row '{row_name}' (query 'GetUser')")) && message.contains(expected),
                "{row_name}: {message}"
            );
        }
    }

    #[test]
    fn named_row_keeps_names_that_only_resemble_an_import() {
        let backend = get_backend("typescript-pg", "postgresql").unwrap();
        for row_name in ["UserRow", "PoolClientRow", "poolClient"] {
            let generated = generate_with_backend(&named_row_query(row_name), &*backend).unwrap();
            assert!(
                generated.row_struct.unwrap().starts_with(&format!(
                    "/** Row type for {row_name} queries. */\nexport interface {row_name} {{"
                )),
                "{row_name}"
            );
        }
    }

    #[test]
    fn header_bindings_lists_imported_and_declared_names() {
        let header = "import type { PoolClient, Other as Renamed, type Typed } from \"pg\";\n\
                      import type Database from \"better-sqlite3\";\n\
                      import * as zod from \"zod\";\n\
                      import { z } from \"zod\";\n\
                      function normalizeRow(row: unknown) {}\n\
                      export const Helper = 1;\n\
                      type Local = string;\n";

        let mut bindings: Vec<String> = header_bindings(header).into_iter().collect();
        bindings.sort();

        assert_eq!(
            bindings,
            [
                "Database",
                "Helper",
                "Local",
                "PoolClient",
                "Renamed",
                "Typed",
                "normalizeRow",
                "z",
                "zod"
            ]
        );
    }
}
