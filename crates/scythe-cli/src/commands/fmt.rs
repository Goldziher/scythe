use std::path::{Path, PathBuf};

use scythe_lint::sqruff_adapter;
use scythe_lint::types::SqruffConfig;

use super::shared::{
    config_dir, dialect_from_config, engine_to_sqruff_dialect, rebase_pattern, resolve_globs, resolves_outside_base,
    validate_dialect,
};

/// Run the `fmt` command: format SQL files using sqruff.
///
/// - If `files` is non-empty, format those files directly.
/// - If `files` is empty, read query file paths from the scythe config.
/// - `check_only`: report what would change without modifying files. Exits 2
///   if any file needs formatting, 1 on operational failure (unreadable
///   file, invalid `[lint.sqruff]` config) -- previously "needs formatting"
///   was reported as a plain `Err`, which fell through to `main`'s generic
///   exit(1) path and made that indistinguishable from an operational
///   failure. `lint`/`check` already draw this line at exit 2 for findings
///   vs. exit 1 for operational failure (#212); `fmt --check` now matches.
/// - `diff`: show a unified diff of changes.
/// - `exclude`: glob patterns (joined with `[fmt] exclude` from the config)
///   naming files to leave untouched, e.g. applied migrations listed under
///   `schema` (#316). They apply to explicit `files` too, so a pre-commit hook
///   that passes every staged filename honours them.
/// - Otherwise: write formatted SQL back to files. Files that come from the
///   config's globs must lie inside the config's directory once symlinks are
///   resolved; one that does not is an error naming it, and nothing is written.
///   Files named on the command line are the caller's own choice and are not checked.
pub fn run_fmt(
    config_path: &str,
    check_only: bool,
    diff: bool,
    dialect: Option<&str>,
    files: &[String],
    exclude: &[String],
) -> Result<(), Box<dyn std::error::Error>> {
    let (candidates, config_dialect, sqruff_config, config_exclude) = if files.is_empty() {
        let resolved = resolve_files_from_config(config_path)?;
        (
            resolved.files,
            resolved.dialect,
            resolved.sqruff_config,
            resolved.exclude,
        )
    } else {
        let config_dialect = dialect_from_config(config_path)?;
        // Explicit-file mode used to hardcode `None` here, which silently
        // dropped a user's `[lint.sqruff]` table -- only the *dialect* half
        // of #206 was fixed. `explicit_mode_settings` mirrors
        // `dialect_from_config`'s own tolerance for a missing config file
        // (explicit-file mode with no `scythe.toml` at all remains valid
        // and unaffected), so the real config is threaded through exactly
        // as the config-file path already does via `resolve_files_from_config`.
        let settings = explicit_mode_settings(config_path)?;
        (files.to_vec(), config_dialect, settings.sqruff_config, settings.exclude)
    };

    let cwd = std::env::current_dir().map_err(|e| format!("failed to read the current directory: {e}"))?;
    let patterns: Vec<String> = config_exclude.iter().chain(exclude).cloned().collect();
    let matcher = ExcludeMatcher::new(&patterns, config_dir(config_path), &cwd)?;
    let file_paths = matcher.retain(candidates);
    if files.is_empty() && !check_only && !diff {
        ensure_files_inside_project(&file_paths, config_dir(config_path))?;
    }

    // `--dialect` is validated before it can reach sqruff-lib, which panics
    // (exit 101) on a value `DialectKind::from_str` does not recognize --
    // see #205. `config_dialect` is already a sqruff-native name (produced
    // by `engine_to_sqruff_dialect`), so it does not need re-validation.
    let dialect = match dialect {
        Some(raw) => validate_dialect(raw)?,
        None => config_dialect.unwrap_or_else(|| "ansi".to_string()),
    };

    if file_paths.is_empty() {
        eprintln!("No SQL files found to format.");
        return Ok(());
    }

    // One linter for the whole run, built before any file is read. The two
    // reasons are the same reason:
    //
    // - Construction is the expensive part. It compiles the dialect's
    //   lexer, which dominates a multi-file run (#130); the per-file
    //   `format_sql` this replaces rebuilt it for every single file.
    // - Construction is also the validation: `SqruffLinter::new` probes the
    //   assembled configuration as it builds it, so an unusable
    //   `[lint.sqruff]` is reported as the configuration error it is,
    //   instead of as an error against whichever file was read first. That
    //   is the #206 behaviour a separate `validate_config` call used to
    //   provide, now inseparable from the thing it validates.
    //
    // `new`, not `for_linting`: `fmt` formats regardless of
    // `[lint.sqruff].enabled`, so it must reject a rules table it will act
    // on even when sqruff-based *linting* is switched off.
    let linter = sqruff_adapter::SqruffLinter::new(&dialect, sqruff_config.as_ref())
        .map_err(|e| format!("invalid [lint.sqruff] configuration: {}", e))?;

    let mut needs_formatting = false;

    for path in &file_paths {
        let original = std::fs::read_to_string(path).map_err(|e| format!("failed to read '{}': {}", path, e))?;

        let formatted = linter
            .format(&original)
            .map_err(|e| format!("sqruff error on '{}': {}", path, e))?;

        if original == formatted {
            continue;
        }

        needs_formatting = true;

        if check_only {
            eprintln!("{} needs formatting", path);
        } else if diff {
            print_diff(path, &original, &formatted);
        } else {
            std::fs::write(path, &formatted).map_err(|e| format!("failed to write '{}': {}", path, e))?;
            eprintln!("formatted {}", path);
        }
    }

    if check_only && needs_formatting {
        // Exit 2, not a plain `Err` (which `main` turns into exit 1) -- see
        // this function's doc comment. `fmt --check` has no `--exit-zero`
        // escape hatch (unlike `lint`/`check`), so this is unconditional:
        // "some file(s) need formatting" always moves the exit code once
        // `check_only` is set.
        eprintln!("fmt: some file(s) need formatting");
        std::process::exit(2);
    }

    if !check_only && !diff && !needs_formatting {
        eprintln!("All files already formatted.");
    }

    Ok(())
}

// A file matched by the config's globs is only rewritten when it lies inside the project, so a
// pattern such as `../../shared/*.sql` or a symlink in the tree cannot make `fmt` write elsewhere.
fn ensure_files_inside_project(files: &[String], project: &Path) -> Result<(), String> {
    match files
        .iter()
        .find(|file| resolves_outside_base(project, Path::new(file)))
    {
        Some(file) => Err(format!(
            "'{file}' resolves outside the project root '{}' (a glob that leaves it, or a symlink); \
             scythe fmt only rewrites files inside the project",
            project.display()
        )),
        None => Ok(()),
    }
}

/// Resolved files, dialect, and `[lint.sqruff]` config from the scythe config.
struct ResolvedConfig {
    files: Vec<String>,
    /// The sqruff dialect derived from the first sql block's engine.
    dialect: Option<String>,
    /// `[lint.sqruff]`, shared with `scythe lint`'s own config struct.
    sqruff_config: Option<SqruffConfig>,
    /// `[fmt] exclude` glob patterns, relative to the config's directory.
    exclude: Vec<String>,
}

// Unknown keys are rejected so a misspelled `excludes` cannot silently format everything.
#[derive(Default, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct MinFmtConfig {
    #[serde(default)]
    exclude: Vec<String>,
}

// Patterns resolve relative to the config file's directory; `*` does not cross
// `/` and `**` does, so `migrations/*.sql` skips one directory level while
// `migrations/**` skips the whole tree.
struct ExcludeMatcher {
    patterns: Vec<glob::Pattern>,
    cwd: PathBuf,
}

impl ExcludeMatcher {
    const OPTIONS: glob::MatchOptions = glob::MatchOptions {
        case_sensitive: true,
        require_literal_separator: true,
        require_literal_leading_dot: false,
    };

    fn new(patterns: &[String], config_dir: &Path, cwd: &Path) -> Result<Self, String> {
        let base = normalize_lexically(&cwd.join(config_dir).to_string_lossy());
        let patterns = patterns
            .iter()
            .map(|pattern| {
                let normalized = normalize_lexically(pattern);
                let rebased = rebase_pattern(&normalized, Path::new(&base));
                glob::Pattern::new(&normalize_lexically(&rebased))
                    .map_err(|e| format!("invalid fmt exclude pattern '{pattern}': {e}"))
            })
            .collect::<Result<Vec<_>, _>>()?;
        Ok(Self {
            patterns,
            cwd: cwd.to_path_buf(),
        })
    }

    fn excludes(&self, file: &str) -> bool {
        let absolute = normalize_lexically(&self.cwd.join(file).to_string_lossy());
        self.patterns
            .iter()
            .any(|pattern| pattern.matches_with(&absolute, Self::OPTIONS))
    }

    fn retain(&self, files: Vec<String>) -> Vec<String> {
        files.into_iter().filter(|file| !self.excludes(file)).collect()
    }
}

// Resolves `.` and `x/..` without touching the filesystem. Every segment is a
// plain name, glob metacharacters included: `a/*/../b` collapses to `a/b` even
// though `*` could match more than one directory.
fn normalize_lexically(path: &str) -> String {
    let absolute = path.starts_with('/');
    let mut segments: Vec<&str> = Vec::new();
    for segment in path.split('/').filter(|s| !s.is_empty() && *s != ".") {
        match (segment, segments.last()) {
            ("..", Some(last)) if *last != ".." => {
                segments.pop();
            }
            ("..", None) if absolute => {}
            _ => segments.push(segment),
        }
    }
    let joined = segments.join("/");
    if absolute { format!("/{joined}") } else { joined }
}

// The slice of `scythe.toml` that `fmt` reads, shared by config and
// explicit-file mode.
#[derive(serde::Deserialize)]
struct MinConfig {
    #[serde(default)]
    sql: Vec<MinSqlConfig>,
    #[serde(default)]
    lint: Option<scythe_lint::types::LintConfig>,
    #[serde(default)]
    fmt: MinFmtConfig,
}

#[derive(serde::Deserialize)]
struct MinSqlConfig {
    // Falls back to the block's array index when the block has no `name`.
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    engine: Option<String>,
    #[serde(default)]
    queries: Vec<String>,
    #[serde(default)]
    schema: Vec<String>,
}

fn parse_min_config(config_str: &str, config_path: &str) -> Result<MinConfig, String> {
    toml::from_str(config_str).map_err(|e| format!("failed to parse config '{config_path}': {e}"))
}

/// Resolve SQL query files and dialect from the scythe config.
fn resolve_files_from_config(config_path: &str) -> Result<ResolvedConfig, Box<dyn std::error::Error>> {
    let config_str =
        std::fs::read_to_string(config_path).map_err(|e| format!("failed to read config '{}': {}", config_path, e))?;
    let config = parse_min_config(&config_str, config_path)?;

    let dialect = config
        .sql
        .first()
        .and_then(|s| s.engine.as_deref())
        .map(|e| engine_to_sqruff_dialect(e).to_string());

    let sqruff_config = config.lint.and_then(|lc| lc.sqruff);

    let base_dir = config_dir(config_path);

    let mut all_files = Vec::new();
    for (idx, sql_config) in config.sql.iter().enumerate() {
        let label = sql_config.name.clone().unwrap_or_else(|| format!("sql[{idx}]"));
        all_files.extend(resolve_globs(
            &sql_config.queries,
            base_dir,
            &format!("[{label}] queries"),
        )?);
        all_files.extend(resolve_globs(
            &sql_config.schema,
            base_dir,
            &format!("[{label}] schema"),
        )?);
    }

    Ok(ResolvedConfig {
        files: all_files,
        dialect,
        sqruff_config,
        exclude: config.fmt.exclude,
    })
}

#[derive(Default)]
struct ExplicitModeSettings {
    sqruff_config: Option<SqruffConfig>,
    exclude: Vec<String>,
}

// A missing config file yields the defaults rather than an error, so
// `scythe fmt some/file.sql` works without a `scythe.toml`; an existing one is
// parsed like in config mode, so a misspelled `[fmt]` key fails here too.
fn explicit_mode_settings(config_path: &str) -> Result<ExplicitModeSettings, String> {
    let config_str = match std::fs::read_to_string(config_path) {
        Ok(s) => s,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(ExplicitModeSettings::default()),
        Err(e) => return Err(format!("failed to read config '{config_path}': {e}")),
    };
    let config = parse_min_config(&config_str, config_path)?;

    Ok(ExplicitModeSettings {
        sqruff_config: config.lint.and_then(|lc| lc.sqruff),
        exclude: config.fmt.exclude,
    })
}

/// Print a simple unified diff between original and formatted content.
fn print_diff(path: &str, original: &str, formatted: &str) {
    eprintln!("--- {}", path);
    eprintln!("+++ {} (formatted)", path);

    let orig_lines: Vec<&str> = original.lines().collect();
    let fmt_lines: Vec<&str> = formatted.lines().collect();

    let max_lines = orig_lines.len().max(fmt_lines.len());
    let mut in_hunk = false;
    for i in 0..max_lines {
        let orig = orig_lines.get(i).copied().unwrap_or("");
        let fmt = fmt_lines.get(i).copied().unwrap_or("");
        if orig != fmt {
            if !in_hunk {
                eprintln!("@@ line {} @@", i + 1);
                in_hunk = true;
            }
            if i < orig_lines.len() {
                eprintln!("-{}", orig);
            }
            if i < fmt_lines.len() {
                eprintln!("+{}", fmt);
            }
        } else {
            in_hunk = false;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CWD: &str = "/work";

    fn strings(paths: &[&str]) -> Vec<String> {
        paths.iter().map(|p| p.to_string()).collect()
    }

    fn matcher(patterns: &[&str], config_dir: &str) -> ExcludeMatcher {
        ExcludeMatcher::new(&strings(patterns), Path::new(config_dir), Path::new(CWD)).unwrap()
    }

    #[test]
    fn matcher_with_no_patterns_keeps_everything() {
        let input = strings(&["migrations/0001_init.sql", "queries/users.sql"]);
        assert_eq!(matcher(&[], ".").retain(input.clone()), input);
    }

    #[test]
    fn matcher_matches_patterns_relative_to_the_config_directory() {
        const FILES: [&str; 4] = [
            "migrations/0001_init.sql",
            "migrations/nested/0002_add.sql",
            "queries/users.sql",
            "queries/nested/orders.sql",
        ];
        let cases: [(&str, &[&str], &[&str]); 5] = [
            (
                "proj",
                &["migrations/*.sql"],
                &[
                    "proj/migrations/nested/0002_add.sql",
                    "proj/queries/users.sql",
                    "proj/queries/nested/orders.sql",
                ],
            ),
            (
                "proj",
                &["migrations/**"],
                &["proj/queries/users.sql", "proj/queries/nested/orders.sql"],
            ),
            (
                ".",
                &["migrations/*.sql"],
                &[
                    "migrations/nested/0002_add.sql",
                    "queries/users.sql",
                    "queries/nested/orders.sql",
                ],
            ),
            (
                "proj",
                &["queries/nested/*.sql", "migrations/**"],
                &["proj/queries/users.sql"],
            ),
            (
                "a[b]",
                &["migrations/**"],
                &["a[b]/queries/users.sql", "a[b]/queries/nested/orders.sql"],
            ),
        ];
        for (base, patterns, expected) in cases {
            let input: Vec<String> = FILES
                .iter()
                .map(|p| {
                    if base == "." {
                        p.to_string()
                    } else {
                        format!("{base}/{p}")
                    }
                })
                .collect();
            let kept = matcher(patterns, base).retain(input);
            assert_eq!(kept, strings(expected), "base {base:?} patterns {patterns:?}");
        }
    }

    #[test]
    fn matcher_compares_lexically_normalized_absolute_paths() {
        let cases: [(&str, &str, &str, bool); 10] = [
            (".", "./migrations/*.sql", "migrations/0001_init.sql", true),
            ("proj", "./migrations/*.sql", "proj/./migrations/0001_init.sql", true),
            (".", "migrations/**", "./migrations/nested/0002_add.sql", true),
            (".", "../shared/**", "../shared/common.sql", true),
            ("proj", "../shared/**", "proj/../shared/common.sql", true),
            ("proj", "../shared/*.sql", "proj/queries/users.sql", false),
            ("proj", "migrations/*.sql", "/work/proj/migrations/0001_init.sql", true),
            ("proj", "migrations/*.sql", "/work/migrations/0001_init.sql", false),
            (
                "proj",
                "/work/proj/migrations/*.sql",
                "proj/migrations/0001_init.sql",
                true,
            ),
            (".", "migrations/**", "/elsewhere/migrations/0001_init.sql", false),
        ];
        for (base, pattern, file, excluded) in cases {
            let kept = matcher(&[pattern], base).retain(strings(&[file]));
            let expected = if excluded { Vec::new() } else { strings(&[file]) };
            assert_eq!(kept, expected, "base {base:?} pattern {pattern:?} file {file:?}");
        }
    }

    #[test]
    fn matcher_rejects_invalid_pattern() {
        let err = ExcludeMatcher::new(&strings(&["[unclosed"]), Path::new("."), Path::new(CWD))
            .err()
            .expect("invalid pattern must fail");
        assert!(err.starts_with("invalid fmt exclude pattern '[unclosed'"), "{err}");
    }

    #[test]
    fn normalize_lexically_resolves_dots_and_parents() {
        let cases = [
            ("./a/b.sql", "a/b.sql"),
            ("a/./b.sql", "a/b.sql"),
            ("a//b.sql", "a/b.sql"),
            ("a/x/../b.sql", "a/b.sql"),
            ("../shared/a.sql", "../shared/a.sql"),
            ("a/../../b.sql", "../b.sql"),
            ("/abs/./x/../y.sql", "/abs/y.sql"),
            ("/../a.sql", "/a.sql"),
            ("/a/../../b.sql", "/b.sql"),
            ("/..", "/"),
            ("migrations/**", "migrations/**"),
            ("a/*/../b.sql", "a/b.sql"),
            ("**/../b.sql", "b.sql"),
            ("a/../**/b.sql", "**/b.sql"),
        ];
        for (input, expected) in cases {
            assert_eq!(normalize_lexically(input), expected, "input {input:?}");
        }
    }

    #[test]
    fn fmt_config_rejects_unknown_keys_naming_the_key() {
        let err = toml::from_str::<MinFmtConfig>("excludes = [\"migrations/**\"]")
            .err()
            .expect("unknown key must fail")
            .to_string();
        assert!(err.contains("unknown field `excludes`"), "{err}");
        assert!(err.contains("expected `exclude`"), "{err}");
    }

    #[test]
    fn fmt_config_accepts_exclude() {
        let config = toml::from_str::<MinFmtConfig>("exclude = [\"migrations/**\"]").unwrap();
        assert_eq!(config.exclude, vec!["migrations/**".to_string()]);
    }

    #[test]
    fn explicit_mode_settings_without_a_config_file_are_the_defaults() {
        let settings = explicit_mode_settings("/nonexistent-dir/scythe.toml").unwrap();
        assert!(settings.sqruff_config.is_none());
        assert!(settings.exclude.is_empty());
    }

    #[test]
    fn parse_min_config_reads_sql_lint_and_fmt_in_one_pass() {
        let config = parse_min_config(
            "[[sql]]\nname = \"main\"\nengine = \"postgresql\"\nqueries = [\"q/*.sql\"]\n\n\
             [fmt]\nexclude = [\"migrations/**\"]\n",
            "scythe.toml",
        )
        .unwrap();
        assert_eq!(config.sql.len(), 1);
        assert_eq!(config.sql[0].name.as_deref(), Some("main"));
        assert_eq!(config.sql[0].queries, vec!["q/*.sql".to_string()]);
        assert!(config.lint.is_none());
        assert_eq!(config.fmt.exclude, vec!["migrations/**".to_string()]);
    }

    #[test]
    fn parse_min_config_names_the_file_and_the_unknown_fmt_key() {
        let err = parse_min_config("[fmt]\nexcludes = []\n", "proj/scythe.toml")
            .err()
            .expect("unknown key must fail");
        assert!(err.starts_with("failed to parse config 'proj/scythe.toml':"), "{err}");
        assert!(err.contains("unknown field `excludes`"), "{err}");
    }
}
