//! Text handling for the TypeScript modules of `output_layout = "per_file"`.
//!
//! A backend's file header names the imports its *whole* file may need, and its declarations
//! assume they all share one file. Splitting that file means dropping the imports a module no
//! longer uses and importing what moved to the shared module. Both are done on the generated
//! text, so every scan here ignores comments and string literals (a name inside either is not a
//! use) and reads an import statement whether it spans one line or several.

use std::collections::{BTreeMap, BTreeSet};

use scythe_backend::manifest::BackendManifest;
use scythe_core::parser::{JSON_TYPED_PREFIX, is_json_type_name};

/// A top-level declaration a TypeScript module exports: its name and whether it is a type
/// (`interface`/`type`, erased at runtime) rather than a value.
pub(super) type ExportedName = (String, bool);

/// The names a TypeScript module exports at its top level.
///
/// Comments and the contents of string and template literals are ignored, so a line inside a
/// multi-line SQL literal that reads like a declaration exports nothing.
pub(super) fn exported_names(module: &str) -> Vec<ExportedName> {
    mask_code(module)
        .lines()
        .filter_map(|line| {
            let declaration = line.strip_prefix("export ")?;
            let declaration = declaration.strip_prefix("async ").unwrap_or(declaration);
            let (keyword, rest) = declaration.split_once(' ')?;
            let is_type = match keyword {
                "interface" | "type" => true,
                "const" | "let" | "function" | "class" | "enum" => false,
                _ => return None,
            };
            let name: String = rest.chars().take_while(|c| is_identifier_char(*c)).collect();
            (!name.is_empty()).then_some((name, is_type))
        })
        .collect()
}

/// Drop from every import statement of `module` the names nothing else in the module uses, and
/// the statement itself when none is left.
///
/// A name counts as used when it occurs in code outside every import statement. A statement that
/// keeps all its names is left byte-for-byte as it was; one that loses some is rewritten on a
/// single line. Blank lines an import block leaves at the top once it is gone are removed with it.
pub(super) fn prune_unused_imports(module: &str) -> String {
    let lines: Vec<&str> = module.lines().collect();
    let masked_text = mask_code(module);
    let masked: Vec<&str> = masked_text.lines().collect();

    let statements = import_statements(&lines, &masked);
    let rest: String = masked
        .iter()
        .enumerate()
        .filter(|(index, _)| {
            !statements
                .iter()
                .any(|statement| (statement.start..statement.end).contains(index))
        })
        .map(|(_, line)| *line)
        .collect::<Vec<_>>()
        .join("\n");

    let mut kept: Vec<String> = Vec::new();
    let mut next = 0;
    for statement in &statements {
        kept.extend(lines[next..statement.start].iter().map(|line| (*line).to_string()));
        next = statement.end;
        match statement.retain_used(&rest) {
            Retained::Unchanged => kept.extend(lines[statement.start..statement.end].iter().map(|l| (*l).to_string())),
            Retained::Rewritten(rewritten) => kept.push(rewritten),
            Retained::Dropped => {}
        }
    }
    kept.extend(lines[next..].iter().map(|line| (*line).to_string()));

    let mut pruned = kept.join("\n").trim_start_matches('\n').to_string();
    if module.ends_with('\n') {
        pruned.push('\n');
    }
    pruned
}

/// Insert one import from `specifier` after `module`'s leading import block, naming every
/// `shared_exports` entry the module's code uses. Returns `module` unchanged when it uses none.
///
/// The statement is `import type { ... }` when every name is a type, and otherwise an `import`
/// whose type names carry an inline `type` modifier -- both stay valid under
/// `verbatimModuleSyntax`. A name exported as both a type and a value (a schema library's
/// `const Status` with `type Status`) is imported once, as the value, which brings the type along. A name
/// that only appears in a comment, a string or as a property key (see [`references_name`]) is not imported.
pub(super) fn import_shared_declarations(module: &str, shared_exports: &[ExportedName], specifier: &str) -> String {
    let code = mask_code(module);
    let mut used: BTreeMap<&str, bool> = BTreeMap::new();
    for (name, is_type) in shared_exports.iter().filter(|(name, _)| references_name(&code, name)) {
        let only_types = used.entry(name).or_insert(true);
        *only_types &= *is_type;
    }
    if used.is_empty() {
        return module.to_string();
    }
    let all_types = used.values().all(|is_type| *is_type);
    let names = used
        .iter()
        .map(|(name, is_type)| {
            if *is_type && !all_types {
                format!("type {name}")
            } else {
                (*name).to_string()
            }
        })
        .collect::<Vec<_>>()
        .join(", ");
    let keyword = if all_types { "import type" } else { "import" };
    insert_after_imports(module, &code, &format!("{keyword} {{ {names} }} from \"{specifier}\";"))
}

/// Insert `import type { ... } from "<specifier>";` after `module`'s leading import block, naming
/// the user-written types of every `@json` mapping the module's queries reference. Returns `module`
/// unchanged when `names` is empty.
///
/// A name that the module already declares or imports would be a duplicate identifier in the
/// generated code: it is an error naming the type, so the user can rename it.
pub(super) fn import_json_types(module: &str, names: &BTreeSet<String>, specifier: &str) -> Result<String, String> {
    if names.is_empty() {
        return Ok(module.to_string());
    }
    let code = mask_code(module);
    let taken = declared_names(module, &code);
    if let Some(name) = names.iter().find(|name| taken.contains(name.as_str())) {
        return Err(format!(
            "the @json type '{name}' imported from \"{specifier}\" has the same name as a declaration or import \
             of the generated module; rename the type, or the enum, row type or query it collides with"
        ));
    }
    let names = names.iter().map(String::as_str).collect::<Vec<_>>().join(", ");
    let import = format!("import type {{ {names} }} from \"{specifier}\";");
    Ok(insert_after_imports(module, &code, &import))
}

// Every name `module` exports or binds with an import. `code` is `module` masked.
fn declared_names(module: &str, code: &str) -> BTreeSet<String> {
    let lines: Vec<&str> = module.lines().collect();
    let masked: Vec<&str> = code.lines().collect();
    let mut taken: BTreeSet<String> = exported_names(module).into_iter().map(|(name, _)| name).collect();
    for statement in import_statements(&lines, &masked) {
        taken.extend(statement.default);
        taken.extend(statement.namespace);
        taken.extend(statement.named.into_iter().map(|specifier| specifier.local));
    }
    taken
}

/// The identifiers a TypeScript module has to import to use the `@json` types named by
/// `neutral_type`: the root identifier of every type path written inside `json_typed<...>` that the
/// backend's `manifest` does not resolve and TypeScript does not provide.
///
/// Left out are the neutral names the resolver maps (`[types.scalars]` and `[types.containers]`
/// keys, `enum::` and `composite::` references, which a `json_typed<...>` argument may mix with
/// user types) and the TypeScript globals (`Array`, `Record`, `Date`, `Awaited`, ...). A user type
/// that shares a global's name is therefore never imported. `Vec<Item>` yields `Vec` and `Item`,
/// `models.Payload` yields `models`, `Item[]` yields `Item`. Empty for a neutral type that holds no
/// `json_typed<...>`.
pub(super) fn json_typed_import_names(neutral_type: &str, manifest: &BackendManifest) -> Vec<String> {
    json_typed_arguments(neutral_type)
        .into_iter()
        .flat_map(|argument| type_path_roots(argument, manifest))
        .collect()
}

/// Reject a `json_typed<...>` argument in `neutral_type` that is not a type name, since the
/// import is computed from the identifiers of its type paths and cannot read any other spelling
/// (`typeof thing`, `Foo | null`).
pub(super) fn reject_unparsable_json_typed(neutral_type: &str) -> Result<(), String> {
    match json_typed_arguments(neutral_type)
        .into_iter()
        .find(|argument| !is_json_type_name(argument))
    {
        Some(argument) => Err(format!(
            "the json_typed<...> argument must be a type name when json_types_import is set (identifiers \
             joined by `.` or `::`, with optional generic arguments and `[]` array markers), got '{argument}'"
        )),
        None => Ok(()),
    }
}

// The text between the brackets of every `json_typed<...>` in `neutral_type`.
fn json_typed_arguments(neutral_type: &str) -> Vec<&str> {
    let mut arguments = Vec::new();
    let mut rest = neutral_type;
    while let Some(start) = rest.find(JSON_TYPED_PREFIX) {
        let body = &rest[start + JSON_TYPED_PREFIX.len()..];
        let end = matching_angle_end(body);
        arguments.push(&body[..end]);
        rest = &body[end..];
    }
    arguments
}

// Names TypeScript resolves without an import (primitives, literals, utility types and the
// standard library's global types), so a `@json` type naming one needs none.
const TYPESCRIPT_GLOBAL_NAMES: &[&str] = &[
    "any",
    "Array",
    "ArrayBuffer",
    "ArrayLike",
    "AsyncIterable",
    "AsyncIterableIterator",
    "AsyncIterator",
    "Awaited",
    "bigint",
    "BigInt",
    "BigInt64Array",
    "BigUint64Array",
    "boolean",
    "Boolean",
    "Buffer",
    "Capitalize",
    "ConstructorParameters",
    "DataView",
    "Date",
    "Error",
    "Exclude",
    "Extract",
    "false",
    "Float32Array",
    "Float64Array",
    "Function",
    "InstanceType",
    "Int16Array",
    "Int32Array",
    "Int8Array",
    "Iterable",
    "IterableIterator",
    "Iterator",
    "Lowercase",
    "Map",
    "never",
    "NonNullable",
    "null",
    "number",
    "Number",
    "object",
    "Object",
    "Omit",
    "Parameters",
    "Partial",
    "Pick",
    "Promise",
    "PromiseLike",
    "Readonly",
    "ReadonlyArray",
    "ReadonlyMap",
    "ReadonlySet",
    "Record",
    "RegExp",
    "Required",
    "ReturnType",
    "Set",
    "SharedArrayBuffer",
    "string",
    "String",
    "symbol",
    "Symbol",
    "true",
    "Uint16Array",
    "Uint32Array",
    "Uint8Array",
    "Uint8ClampedArray",
    "Uncapitalize",
    "undefined",
    "unknown",
    "Uppercase",
    "void",
    "WeakMap",
    "WeakSet",
];

// The byte offset of the `>` closing the argument list `body` starts in, or its length when the
// list is not closed.
fn matching_angle_end(body: &str) -> usize {
    let mut depth = 1usize;
    for (index, c) in body.char_indices() {
        match c {
            '<' => depth += 1,
            '>' => {
                depth -= 1;
                if depth == 0 {
                    return index;
                }
            }
            _ => {}
        }
    }
    body.len()
}

// The first identifier of every type path in `expression` that is neither a name the manifest
// resolves nor a TypeScript global. A path (`models.Payload`, `crate::models::Payload`) is a run
// of identifier characters, `.` and `:`; its later segments are reached through its first.
fn type_path_roots(expression: &str, manifest: &BackendManifest) -> Vec<String> {
    expression
        .split(|c: char| !is_identifier_char(c) && c != '.' && c != ':')
        .filter(|path| !is_neutral_path(path, manifest))
        .filter_map(|path| path.split(['.', ':']).next())
        .filter(|root| !root.is_empty() && !TYPESCRIPT_GLOBAL_NAMES.contains(root))
        .map(str::to_string)
        .collect()
}

// Whether the resolver maps `path` itself: a scalar or container name, or an `enum::` or
// `composite::` reference.
fn is_neutral_path(path: &str, manifest: &BackendManifest) -> bool {
    path.starts_with("enum::")
        || path.starts_with("composite::")
        || manifest.types.scalars.contains_key(path)
        || manifest.types.containers.contains_key(path)
}

// `module` with `import` inserted after its leading import block, followed by a blank line when the
// module had no import before. `code` is `module` masked (see [`mask_code`]).
fn insert_after_imports(module: &str, code: &str, import: &str) -> String {
    let mut lines: Vec<&str> = module.lines().collect();
    let insert_at = leading_import_block_end(&code.lines().collect::<Vec<_>>());
    lines.insert(insert_at, import);
    if insert_at == 0 {
        lines.insert(1, "");
    }
    let mut out = lines.join("\n");
    out.push('\n');
    out
}

// Whether `c` can be part of a TypeScript identifier. Unicode letters and digits count: enum and
// type names derived from non-ASCII SQL names (`"état"` -> `État`) are emitted as written.
fn is_identifier_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_' || c == '$'
}

// Whether `word` occurs in `code` as a reference to the binding of that name, rather than as a
// property key (`{ word: 1 }`, `interface X { word?: T }`, a parameter `(word: T)`) or as a member
// of another expression (`row.word`, `row?.word`). A spread (`...word`) and a shorthand property
// (`{ word }`) do reference it.
//
// `code` is masked (see [`mask_code`]). The two exclusions are read from the characters around the
// occurrence, which is exact for the declarations scythe generates: a key follows `{`, `,`, `;` or
// `(` and is followed by `:` or `?:`, whereas the `:` after a ternary's consequent follows a `?`.
fn references_name(code: &str, word: &str) -> bool {
    code.match_indices(word).any(|(start, _)| {
        let before = &code[..start];
        let after = &code[start + word.len()..];
        let is_whole_word = before.chars().next_back().is_none_or(|c| !is_identifier_char(c))
            && after.chars().next().is_none_or(|c| !is_identifier_char(c));
        is_whole_word && !is_member_access(before) && !is_property_key(before, after)
    })
}

// Whether text ending in `before` leaves the next identifier a member of an expression (`a.`), as
// opposed to a spread (`...`).
fn is_member_access(before: &str) -> bool {
    let before = before.trim_end();
    before.ends_with('.') && !before.ends_with("...")
}

// Whether an identifier between `before` and `after` is a property key or parameter name: it
// opens a member (after `{`, `,`, `;`, `(` or at the start) and is followed by `:` or `?:`.
fn is_property_key(before: &str, after: &str) -> bool {
    let opens_member = before
        .trim_end()
        .chars()
        .next_back()
        .is_none_or(|c| matches!(c, '{' | ',' | ';' | '('));
    let after = after.trim_start();
    opens_member && (after.starts_with(':') || after.starts_with("?:"))
}

// One name an import statement binds.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Specifier {
    // The source text of the specifier: `Name`, `type Name` or `Name as Local`.
    text: String,
    // The identifier the specifier binds in the importing module.
    local: String,
}

// A parsed `import ... from "...";` statement and the lines it spans (`start..end`).
#[derive(Debug, Clone, PartialEq, Eq)]
struct ImportStatement {
    start: usize,
    end: usize,
    // `import type ...`
    type_only: bool,
    // The default import's local name.
    default: Option<String>,
    // The `* as ns` namespace import's local name.
    namespace: Option<String>,
    named: Vec<Specifier>,
    // Everything from the `from` keyword's operand on: `"pg";`.
    source: String,
}

// What pruning does to one import statement.
enum Retained {
    /// Every name is used: keep the statement as written.
    Unchanged,
    /// Some names are unused: the statement rewritten without them.
    Rewritten(String),
    /// No name is used: drop the statement.
    Dropped,
}

impl ImportStatement {
    fn retain_used(&self, rest: &str) -> Retained {
        let used = |local: &str| references_name(rest, local);
        let default = self.default.clone().filter(|name| used(name));
        let namespace = self.namespace.clone().filter(|name| used(name));
        let named: Vec<&Specifier> = self.named.iter().filter(|specifier| used(&specifier.local)).collect();

        let before = usize::from(self.default.is_some()) + usize::from(self.namespace.is_some()) + self.named.len();
        let after = usize::from(default.is_some()) + usize::from(namespace.is_some()) + named.len();
        if after == before {
            return Retained::Unchanged;
        }
        if after == 0 {
            return Retained::Dropped;
        }

        let mut clause: Vec<String> = Vec::new();
        clause.extend(default);
        clause.extend(namespace.map(|name| format!("* as {name}")));
        if !named.is_empty() {
            let specifiers: Vec<&str> = named.iter().map(|specifier| specifier.text.as_str()).collect();
            clause.push(format!("{{ {} }}", specifiers.join(", ")));
        }
        let keyword = if self.type_only { "import type" } else { "import" };
        Retained::Rewritten(format!("{keyword} {} from {}", clause.join(", "), self.source))
    }
}

// The line index just past the statement that starts at `lines[start]`: the first line from there
// that ends in `;`, or the end of the module when none does. `lines` are masked (see
// [`mask_code`]), so a trailing comment does not hide the `;`.
fn statement_end(lines: &[&str], start: usize) -> usize {
    lines[start..]
        .iter()
        .position(|line| line.trim_end().ends_with(';'))
        .map_or(lines.len(), |offset| start + offset + 1)
}

// Every import statement in `lines`, in order. A statement runs from a line starting with
// `import ` to the first line ending in `;`. `masked` is `lines` with comments and literals
// blanked: statements are located in it, so an `import`-looking line inside a multi-line string
// or template literal is not one, and are parsed from `lines`, which still holds their specifiers.
fn import_statements(lines: &[&str], masked: &[&str]) -> Vec<ImportStatement> {
    let mut statements = Vec::new();
    let mut index = 0;
    while index < lines.len() {
        if !masked[index].starts_with("import ") {
            index += 1;
            continue;
        }
        let end = statement_end(masked, index);
        if let Some(statement) = parse_import(&lines[index..end].join(" "), index, end) {
            statements.push(statement);
        }
        index = end;
    }
    statements
}

// Parse the text of one import statement, joined onto a single line.
//
// Returns `None` for a side-effect import (`import "polyfill";`), which binds nothing and so is
// never pruned.
fn parse_import(text: &str, start: usize, end: usize) -> Option<ImportStatement> {
    let normalized = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let body = normalized.strip_prefix("import ")?;
    let (clause, source) = body.split_once(" from ")?;
    let (type_only, clause) = match clause.strip_prefix("type ") {
        Some(rest) => (true, rest),
        None => (false, clause),
    };

    let (head, braced) = match clause.split_once('{') {
        Some((head, rest)) => (head, Some(rest.split_once('}')?.0)),
        None => (clause, None),
    };
    let mut default = None;
    let mut namespace = None;
    for part in head.split(',').map(str::trim).filter(|part| !part.is_empty()) {
        match part.strip_prefix("* as ") {
            Some(name) => namespace = Some(name.to_string()),
            None => default = Some(part.to_string()),
        }
    }
    let named = braced
        .into_iter()
        .flat_map(|inner| inner.split(','))
        .map(str::trim)
        .filter(|item| !item.is_empty())
        .map(|item| Specifier {
            text: item.to_string(),
            local: item.rsplit(' ').next().map(str::to_string).unwrap_or_default(),
        })
        .collect();

    Some(ImportStatement {
        start,
        end,
        type_only,
        default,
        namespace,
        named,
        source: source.to_string(),
    })
}

// The line index just past the module's leading import block: after the last import statement
// (named, side-effect or `import x = require()`) that precedes all other code. Leading comments
// and blank lines may sit between statements. `lines` are masked (see [`mask_code`]).
fn leading_import_block_end(lines: &[&str]) -> usize {
    let mut insert_at = 0;
    let mut index = 0;
    while index < lines.len() {
        let trimmed = lines[index].trim();
        if lines[index].starts_with("import ") {
            index = statement_end(lines, index);
            insert_at = index;
        } else if trimmed.is_empty() {
            index += 1;
        } else {
            break;
        }
    }
    insert_at
}

// `text` with comments and the contents of string and template literals replaced by spaces,
// newlines kept so line numbers still match. The expressions of a template literal's `${...}`
// are code: they stay, and are masked in turn, so strings and templates nested in them are blanked.
//
// The scan does not tokenize regular expression literals: one holding a quote, a backtick or `//`
// can desynchronize the masking for the rest of the file. The generated modules contain none.
fn mask_code(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len());
    mask_into(&chars, 0, &mut out, false);
    out
}

// Mask `chars` from `start` into `out` and return the index where the scan stopped. With
// `in_expression` the scan is inside a template's `${`: it stops just past the matching `}`
// (blanked), otherwise at the end of `chars`.
fn mask_into(chars: &[char], start: usize, out: &mut String, in_expression: bool) -> usize {
    let mut depth = 0usize;
    let mut index = start;
    while index < chars.len() {
        let end = match (chars[index], chars.get(index + 1).copied()) {
            ('/', Some('/')) => line_comment_end(chars, index),
            ('/', Some('*')) => block_comment_end(chars, index),
            (quote @ ('"' | '\''), _) => string_end(chars, index, quote),
            ('`', _) => {
                index = mask_template(chars, index, out);
                continue;
            }
            ('}', _) if in_expression && depth == 0 => {
                out.push(' ');
                return index + 1;
            }
            (brace @ ('{' | '}'), _) => {
                depth = if brace == '{' {
                    depth + 1
                } else {
                    depth.saturating_sub(1)
                };
                out.push(brace);
                index += 1;
                continue;
            }
            (other, _) => {
                out.push(other);
                index += 1;
                continue;
            }
        };
        push_blanked(out, &chars[index..end]);
        index = end;
    }
    index
}

fn push_blanked(out: &mut String, span: &[char]) {
    out.extend(span.iter().map(|c| if *c == '\n' { '\n' } else { ' ' }));
}

fn line_comment_end(chars: &[char], start: usize) -> usize {
    chars[start..]
        .iter()
        .position(|c| *c == '\n')
        .map_or(chars.len(), |offset| start + offset)
}

fn block_comment_end(chars: &[char], start: usize) -> usize {
    (start + 2..chars.len().saturating_sub(1))
        .find(|&index| chars[index] == '*' && chars[index + 1] == '/')
        .map_or(chars.len(), |index| index + 2)
}

// End of the `quote`-delimited string starting at `start`; a backslash escapes the next
// character, and a string never runs past its line.
fn string_end(chars: &[char], start: usize, quote: char) -> usize {
    let mut index = start + 1;
    while index < chars.len() {
        match chars[index] {
            '\\' => index += 2,
            '\n' => return index,
            c if c == quote => return index + 1,
            _ => index += 1,
        }
    }
    chars.len()
}

// Mask the template literal starting at `start` into `out`, keeping its `${...}` expressions.
// Returns the index just past it.
fn mask_template(chars: &[char], start: usize, out: &mut String) -> usize {
    out.push(' ');
    let mut index = start + 1;
    while index < chars.len() {
        match (chars[index], chars.get(index + 1).copied()) {
            ('\\', _) => {
                let end = (index + 2).min(chars.len());
                push_blanked(out, &chars[index..end]);
                index = end;
            }
            ('`', _) => {
                out.push(' ');
                return index + 1;
            }
            ('$', Some('{')) => {
                out.push_str("  ");
                index = mask_into(chars, index + 2, out, true);
            }
            (c, _) => {
                push_blanked(out, &[c]);
                index += 1;
            }
        }
    }
    index
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shared_declarations_are_imported_only_where_the_module_references_them() {
        let shared = [("UserRow".to_string(), true)];
        let import = "import type { UserRow } from \"./_common.js\";";
        let cases = [
            ("interface A {\n\tUserRow: number;\n}\n", false),
            ("interface A {\n\tid: number;\n\tUserRow?: number;\n}\n", false),
            ("const a = { UserRow: 1, other: 2 };\n", false),
            ("function f(UserRow: number) {}\n", false),
            ("const b = row.UserRow;\nconst c = row?.UserRow;\n", false),
            ("interface A {\n\tUserRow: UserRow;\n}\n", true),
            ("const a = flag ? UserRow : other;\n", true),
            ("const a = { UserRow };\nconst b = { ...UserRow };\n", true),
            ("function f(): Promise<UserRow> {}\n", true),
            ("// UserRow\nconst a = \"UserRow\";\n", false),
        ];
        for (module, imported) in cases {
            let result = import_shared_declarations(module, &shared, "./_common.js");
            assert_eq!(result.contains(import), imported, "{module}");
            if !imported {
                assert_eq!(result, module, "{module}");
            }
        }
    }

    #[test]
    fn pruning_drops_an_import_whose_name_only_appears_as_a_property_key() {
        let module = "import type { PoolClient } from \"pg\";\n\ninterface A {\n\tPoolClient: number;\n}\n";

        assert_eq!(
            prune_unused_imports(module),
            "interface A {\n\tPoolClient: number;\n}\n"
        );
    }

    #[test]
    fn exported_names_marks_types_and_values() {
        let module = "export interface UserRow {\n}\nexport type Id = string;\nexport const Ids = {};\n\
                      export async function getUser() {}\nconst hidden = 1;\n";

        assert_eq!(
            exported_names(module),
            vec![
                ("UserRow".to_string(), true),
                ("Id".to_string(), true),
                ("Ids".to_string(), false),
                ("getUser".to_string(), false),
            ]
        );
    }

    #[test]
    fn mask_code_blanks_comments_and_literals_but_keeps_template_expressions() {
        let text = "const a = \"Hidden\"; // Hidden\n/* Hidden\nHidden */ const b = 'Hidden';\nconst c = `Hidden ${Shown} Hidden`;\n";

        let masked = mask_code(text);

        assert_eq!(masked.lines().count(), text.lines().count());
        assert!(!references_name(&masked, "Hidden"), "{masked}");
        assert!(references_name(&masked, "Shown"), "{masked}");
        assert!(references_name(&masked, "const"), "{masked}");
    }

    #[test]
    fn mask_code_keeps_division_and_escaped_quotes_in_order() {
        let masked = mask_code("const r = a / b; const s = \"say \\\"Hidden\\\"\"; const t = Kept;\n");

        assert!(masked.contains("a / b"), "{masked}");
        assert!(!references_name(&masked, "Hidden"), "{masked}");
        assert!(references_name(&masked, "Kept"), "{masked}");
    }

    #[test]
    fn prune_unused_imports_drops_only_names_nothing_uses() {
        let cases = [
            (
                "import type { PoolClient } from \"pg\";\nimport { z } from \"zod\";\n\nexport function f(c: PoolClient) {}\n",
                "import type { PoolClient } from \"pg\";\n\nexport function f(c: PoolClient) {}\n",
            ),
            (
                "import type { Pool, RowDataPacket } from \"mysql2/promise\";\n\nexport function f(p: Pool) {}\n",
                "import type { Pool } from \"mysql2/promise\";\n\nexport function f(p: Pool) {}\n",
            ),
            (
                "import { type Kysely, type QueryExecutorProvider, sql } from \"kysely\";\n\nexport function f(k: Kysely<unknown>) {\n\treturn sql`x`;\n}\n",
                "import { type Kysely, sql } from \"kysely\";\n\nexport function f(k: Kysely<unknown>) {\n\treturn sql`x`;\n}\n",
            ),
            (
                "import Database, { type Options, Statement as Stmt } from \"db\";\n\nexport const s: Stmt = new Database();\n",
                "import Database, { Statement as Stmt } from \"db\";\n\nexport const s: Stmt = new Database();\n",
            ),
            (
                "import * as ns from \"lib\";\nimport { a } from \"a\";\n\nexport const x = a;\n",
                "import { a } from \"a\";\n\nexport const x = a;\n",
            ),
        ];
        for (module, expected) in cases {
            assert_eq!(prune_unused_imports(module), expected, "{module}");
        }
    }

    #[test]
    fn prune_unused_imports_leaves_a_fully_used_multi_line_import_untouched() {
        let module = "import {\n\ttype Pool,\n\ttype RowDataPacket,\n} from \"mysql2/promise\";\n\nexport function f(p: Pool, r: RowDataPacket) {}\n";

        assert_eq!(prune_unused_imports(module), module);
    }

    #[test]
    fn prune_unused_imports_rewrites_a_multi_line_import_that_loses_a_name() {
        let module = "import {\n\ttype Pool,\n\ttype RowDataPacket,\n} from \"mysql2/promise\";\n\nexport function f(p: Pool) {}\n";

        assert_eq!(
            prune_unused_imports(module),
            "import { type Pool } from \"mysql2/promise\";\n\nexport function f(p: Pool) {}\n"
        );
    }

    #[test]
    fn prune_unused_imports_ignores_names_in_strings_and_comments() {
        let module = "import type { PoolClient } from \"pg\";\nimport { z } from \"zod\";\n\n// z.object() builds the schema\nexport const note = \"uses z and PoolClient\";\n";

        assert_eq!(
            prune_unused_imports(module),
            "// z.object() builds the schema\nexport const note = \"uses z and PoolClient\";\n"
        );
    }

    #[test]
    fn prune_unused_imports_keeps_a_name_used_only_inside_a_template_expression() {
        let module = "import { quote } from \"./q\";\n\nexport const f = (v: string) => `${quote(v)}`;\n";

        assert_eq!(prune_unused_imports(module), module);
    }

    #[test]
    fn prune_unused_imports_keeps_side_effect_imports() {
        let module = "import \"reflect-metadata\";\n\nexport const x = 1;\n";

        assert_eq!(prune_unused_imports(module), module);
    }

    #[test]
    fn import_shared_declarations_imports_only_the_names_the_module_uses() {
        let module =
            "import type { PoolClient } from \"pg\";\n\nexport async function f(c: PoolClient): Promise<UserRow> {}\n";
        let shared = vec![("UserRow".to_string(), true), ("Other".to_string(), true)];

        assert_eq!(
            import_shared_declarations(module, &shared, "./_common.js"),
            "import type { PoolClient } from \"pg\";\nimport type { UserRow } from \"./_common.js\";\n\nexport async function f(c: PoolClient): Promise<UserRow> {}\n"
        );
        assert_eq!(
            import_shared_declarations(module, &[("Unused".to_string(), true)], "./_common.js"),
            module
        );
    }

    #[test]
    fn import_shared_declarations_marks_types_inline_when_a_value_is_imported_too() {
        let module = "import type { PoolClient } from \"pg\";\n\nexport function f(c: PoolClient): UserRow {\n\treturn parseUser(c);\n}\n";
        let shared = vec![("UserRow".to_string(), true), ("parseUser".to_string(), false)];

        assert_eq!(
            import_shared_declarations(module, &shared, "../_common.js"),
            "import type { PoolClient } from \"pg\";\nimport { type UserRow, parseUser } from \"../_common.js\";\n\nexport function f(c: PoolClient): UserRow {\n\treturn parseUser(c);\n}\n"
        );
    }

    #[test]
    fn import_shared_declarations_inserts_after_a_multi_line_import_block() {
        let module = "// header\nimport {\n\ttype Pool,\n\ttype RowDataPacket,\n} from \"mysql2/promise\";\nimport { sql } from \"kysely\";\n\nexport async function f(p: Pool): Promise<UserRow> {\n\treturn sql`x`;\n}\n";
        let shared = vec![("UserRow".to_string(), true)];

        assert_eq!(
            import_shared_declarations(module, &shared, "./_common.js"),
            "// header\nimport {\n\ttype Pool,\n\ttype RowDataPacket,\n} from \"mysql2/promise\";\nimport { sql } from \"kysely\";\nimport type { UserRow } from \"./_common.js\";\n\nexport async function f(p: Pool): Promise<UserRow> {\n\treturn sql`x`;\n}\n"
        );
    }

    #[test]
    fn import_shared_declarations_ignores_names_in_strings_and_comments() {
        let module = "import type { PoolClient } from \"pg\";\n\n/** Returns a UserRow. */\nexport function f(c: PoolClient): string {\n\treturn \"UserRow\"; // UserRow\n}\n";
        let shared = vec![("UserRow".to_string(), true)];

        assert_eq!(import_shared_declarations(module, &shared, "./_common.js"), module);
    }

    #[test]
    fn import_shared_declarations_without_imports_puts_the_import_first() {
        let module = "export function f(): UserRow {}\n";
        let shared = vec![("UserRow".to_string(), true)];

        assert_eq!(
            import_shared_declarations(module, &shared, "./_common.js"),
            "import type { UserRow } from \"./_common.js\";\n\nexport function f(): UserRow {}\n"
        );
    }

    #[test]
    fn mask_code_masks_strings_and_templates_nested_in_template_expressions() {
        let text = "const c = `a ${cond ? `Hidden ${Shown}` : \"Hidden }\"} ${ {k: Kept}.k } b`; const d = After;\n";

        let masked = mask_code(text);

        assert_eq!(masked.lines().count(), text.lines().count());
        assert!(!references_name(&masked, "Hidden"), "{masked}");
        for kept in ["Shown", "Kept", "cond", "After"] {
            assert!(references_name(&masked, kept), "{kept} in {masked}");
        }
    }

    #[test]
    fn prune_unused_imports_ignores_names_other_import_statements_mention() {
        let module =
            "import { Pool } from \"./pool\";\nimport { Pool as PgPool } from \"pg\";\n\nexport const x = PgPool;\n";

        assert_eq!(
            prune_unused_imports(module),
            "import { Pool as PgPool } from \"pg\";\n\nexport const x = PgPool;\n"
        );
    }

    #[test]
    fn import_shared_declarations_imports_a_name_exported_as_type_and_value_once() {
        let module = "import { z } from \"zod\";\n\nexport const Row = z.object({ status: Status });\nexport type Row2 = z.infer<typeof Row> & { s: Status };\n";
        let shared = vec![
            ("Status".to_string(), true),
            ("Status".to_string(), false),
            ("Other".to_string(), true),
        ];

        assert_eq!(
            import_shared_declarations(module, &shared, "./_common.js"),
            "import { z } from \"zod\";\nimport { Status } from \"./_common.js\";\n\nexport const Row = z.object({ status: Status });\nexport type Row2 = z.infer<typeof Row> & { s: Status };\n"
        );
    }

    #[test]
    fn import_shared_declarations_inserts_after_side_effect_and_require_imports() {
        let cases = [
            "import { sql } from \"kysely\";\nimport \"reflect-metadata\";\n\nexport function f(): UserRow {}\n",
            "import { sql } from \"kysely\";\nimport fs = require(\"fs\");\n\nexport function f(): UserRow {}\n",
        ];
        let shared = vec![("UserRow".to_string(), true)];

        for module in cases {
            let (head, tail) = module.split_once("\n\n").unwrap();
            assert_eq!(
                import_shared_declarations(module, &shared, "./_common.js"),
                format!("{head}\nimport type {{ UserRow }} from \"./_common.js\";\n\n{tail}"),
                "{module}"
            );
        }
    }

    #[test]
    fn exported_names_ignores_declaration_lookalikes_inside_literals_and_comments() {
        let module = "export const sql = `SELECT '\nexport interface Phantom {\n' AS text`;\n\
                      /*\nexport const Ghost = 1;\n*/\nexport interface Real {\n}\n";

        assert_eq!(
            exported_names(module),
            vec![("sql".to_string(), false), ("Real".to_string(), true)]
        );
    }

    #[test]
    fn exported_names_keeps_non_ascii_identifiers_whole() {
        let module =
            "export type \u{c9}tat = \"a\" | \"b\";\nexport const \u{c9}tatValues = [\"a\", \"b\"] as const;\n";

        assert_eq!(
            exported_names(module),
            vec![("\u{c9}tat".to_string(), true), ("\u{c9}tatValues".to_string(), false)]
        );
    }

    #[test]
    fn references_name_treats_non_ascii_letters_as_part_of_the_identifier() {
        let cases = [
            ("let x: \u{c9}tat;", "\u{c9}tat", true),
            ("let x: Pr\u{e9}\u{c9}tat;", "\u{c9}tat", false),
            ("let x: \u{c9}tats;", "\u{c9}tat", false),
        ];
        for (text, word, expected) in cases {
            assert_eq!(references_name(text, word), expected, "{text}");
        }
    }

    #[test]
    fn import_shared_declarations_imports_a_non_ascii_shared_name() {
        let module = "export function f(): \u{c9}tat {}\n";
        let shared = vec![("\u{c9}tat".to_string(), true)];

        assert_eq!(
            import_shared_declarations(module, &shared, "./_common.js"),
            "import type { \u{c9}tat } from \"./_common.js\";\n\nexport function f(): \u{c9}tat {}\n"
        );
    }

    #[test]
    fn prune_unused_imports_leaves_import_lookalikes_inside_a_template_literal() {
        let module = "import type { PoolClient } from \"pg\";\n\nexport const sql = `SELECT '\nimport { Ghost } from \"ghost\";\n' AS text`;\nexport function f(c: PoolClient) {}\n";

        assert_eq!(prune_unused_imports(module), module);
    }

    fn typescript_manifest() -> BackendManifest {
        scythe_codegen::get_backend("typescript-pg", "postgresql")
            .expect("typescript-pg should load")
            .manifest()
            .clone()
    }

    #[test]
    fn json_typed_import_names_keep_the_root_of_every_user_written_type_path() {
        let manifest = typescript_manifest();
        let cases: [(&str, &[&str]); 11] = [
            ("json_typed<SourceThread>", &["SourceThread"]),
            ("json_typed<models.Payload>", &["models"]),
            ("json_typed<Item[]>", &["Item"]),
            ("json_typed<[]Item>", &["Item"]),
            ("json_typed<Array<Item>>", &["Item"]),
            ("json_typed<Record<string, Item>>", &["Item"]),
            ("json_typed<Map<Key, Array<Item>>>", &["Key", "Item"]),
            ("json_typed<string>", &[]),
            ("json_typed<Date[]>", &[]),
            ("array<json_typed<Item>>", &["Item"]),
            ("array<string>", &[]),
        ];
        for (neutral_type, expected) in cases {
            assert_eq!(
                json_typed_import_names(neutral_type, &manifest),
                expected,
                "{neutral_type}"
            );
        }
    }

    #[test]
    fn json_typed_import_names_skip_typescript_globals_and_neutral_names() {
        let manifest = typescript_manifest();
        let cases = [
            "json_typed<Awaited<Promise<Item>>>",
            "json_typed<Uppercase<string>>",
            "json_typed<Error>",
            "json_typed<RegExp>",
            "json_typed<WeakMap<object, Item>>",
            "json_typed<WeakSet<object>>",
            "json_typed<Float64Array>",
            "json_typed<ArrayBuffer>",
            "json_typed<Iterable<Item>>",
            "json_typed<AsyncIterable<Item>>",
            "json_typed<PromiseLike<Item>>",
            "json_typed<Function>",
            "json_typed<true>",
            "json_typed<false>",
            "json_typed<int32>",
            "json_typed<bool>",
            "json_typed<uuid>",
            "json_typed<datetime>",
            "json_typed<json>",
            "json_typed<bytes>",
            "json_typed<decimal>",
            "json_typed<array<int32>>",
            "json_typed<enum::status>",
            "json_typed<composite::address>",
            "json_typed<Record<string, enum::status>>",
        ];
        for neutral_type in cases {
            let expected: &[&str] = if neutral_type.contains("Item") { &["Item"] } else { &[] };
            assert_eq!(
                json_typed_import_names(neutral_type, &manifest),
                expected,
                "{neutral_type}"
            );
        }
    }

    #[test]
    fn json_typed_import_names_treat_a_manifest_scalar_key_as_neutral() {
        let mut manifest = typescript_manifest();
        manifest.types.scalars.insert("money".to_string(), "string".to_string());

        assert!(json_typed_import_names("json_typed<money>", &manifest).is_empty());
        assert_eq!(json_typed_import_names("json_typed<cash>", &manifest), ["cash"]);
    }

    #[test]
    fn reject_unparsable_json_typed_accepts_type_names_and_rejects_other_spellings() {
        for accepted in [
            "json_typed<Payload>",
            "json_typed<models.Payload>",
            "json_typed<Record<string, Item>>",
            "array<json_typed<Item[]>>",
            "string",
        ] {
            assert_eq!(reject_unparsable_json_typed(accepted), Ok(()), "{accepted}");
        }
        for (rejected, argument) in [
            ("json_typed<typeof thing>", "typeof thing"),
            ("json_typed<Foo | null>", "Foo | null"),
            ("json_typed<A & B>", "A & B"),
            ("json_typed<Optional[Foo]>", "Optional[Foo]"),
            ("array<json_typed<Foo?>>", "Foo?"),
        ] {
            let error = reject_unparsable_json_typed(rejected).unwrap_err();
            assert!(
                error.contains("the json_typed<...> argument must be a type name"),
                "{error}"
            );
            assert!(error.ends_with(&format!("got '{argument}'")), "{error}");
        }
    }

    #[test]
    fn import_json_types_inserts_one_sorted_type_import_after_the_leading_imports() {
        let module = "// header\nimport type { PoolClient } from \"pg\";\n\nexport const x = 1;\n";
        let names: BTreeSet<String> = ["Zeta", "Alpha"].iter().map(|name| (*name).to_string()).collect();

        assert_eq!(
            import_json_types(module, &names, "../types/json").unwrap(),
            "// header\nimport type { PoolClient } from \"pg\";\nimport type { Alpha, Zeta } from \"../types/json\";\n\nexport const x = 1;\n"
        );
    }

    #[test]
    fn import_json_types_adds_a_blank_line_when_the_module_has_no_imports() {
        let names: BTreeSet<String> = std::iter::once("Alpha".to_string()).collect();

        assert_eq!(
            import_json_types("export const x = 1;\n", &names, "./json").unwrap(),
            "import type { Alpha } from \"./json\";\n\nexport const x = 1;\n"
        );
    }

    #[test]
    fn import_json_types_leaves_a_module_alone_when_no_type_is_referenced() {
        let module = "import type { PoolClient } from \"pg\";\n";

        assert_eq!(import_json_types(module, &BTreeSet::new(), "./json").unwrap(), module);
    }

    #[test]
    fn import_json_types_rejects_a_name_the_module_declares_or_imports() {
        let module = "import type { Pool, PoolClient as Client } from \"pg\";\nimport { z } from \"zod\";\n\n\
                      export enum Status {}\nexport interface UserRow {}\n";
        for name in ["Status", "UserRow", "Pool", "Client", "z"] {
            let names: BTreeSet<String> = std::iter::once(name.to_string()).collect();

            let err = import_json_types(module, &names, "./json").unwrap_err();

            assert!(err.contains(&format!("the @json type '{name}'")), "{name}: {err}");
            assert!(err.contains("rename"), "{name}: {err}");
        }
    }
}
