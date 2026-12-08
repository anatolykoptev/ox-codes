use std::borrow::Cow;
use std::path::Path;
use std::time::Instant;

use anyhow::{Result, bail};
use ast_grep_core::matcher::{Pattern, PatternBuilder, PatternError};
use ast_grep_core::tree_sitter::{LanguageExt, StrDoc, TSLanguage};
use ast_grep_core::{AstGrep, Language as AstLang, Matcher};
use ox_langs::detect_language;

use crate::grep_filter::build_globset;
use crate::types::{ExpandMode, ExpandedMatch, ExpandedSearchResponse, StructuralSearchInput};
use crate::walk::{DEFAULT_MAX_FILE_BYTES, WalkBudget, filtered_walk};

// ── Language wrapper ──────────────────────────────────────────────────────────

/// Wraps a tree-sitter language for use with ast-grep-core.
#[derive(Clone)]
pub(crate) struct LangWrapper {
    ts_lang: TSLanguage,
    /// Languages that don't accept `$` as identifier start need a different
    /// expando char so that `$VAR` patterns parse correctly.
    expando: char,
}

impl LangWrapper {
    fn new(ts_lang: TSLanguage, expando: char) -> Self {
        Self { ts_lang, expando }
    }
}

impl AstLang for LangWrapper {
    fn meta_var_char(&self) -> char {
        '$'
    }

    fn expando_char(&self) -> char {
        self.expando
    }

    /// When expando != '$', replace `$VAR` with `<expando>VAR` so that the
    /// language parser can treat it as a valid identifier.
    fn pre_process_pattern<'q>(&self, query: &'q str) -> Cow<'q, str> {
        if self.expando == '$' {
            return Cow::Borrowed(query);
        }
        let expando = self.expando;
        let mut out = Vec::with_capacity(query.len());
        let mut dollar_count = 0usize;
        for c in query.chars() {
            if c == '$' {
                dollar_count += 1;
                continue;
            }
            // `$VAR`, `$$VAR`, `$$$VAR` (ellipsis), `$$$` (anonymous multi)
            let needs_replace = matches!(c, 'A'..='Z' | '_') || dollar_count == 3;
            let sigil = if needs_replace { expando } else { '$' };
            for _ in 0..dollar_count {
                out.push(sigil);
            }
            dollar_count = 0;
            out.push(c);
        }
        // trailing `$$$`
        let sigil = if dollar_count == 3 { expando } else { '$' };
        for _ in 0..dollar_count {
            out.push(sigil);
        }
        Cow::Owned(out.into_iter().collect())
    }

    fn kind_to_id(&self, kind: &str) -> u16 {
        self.ts_lang.id_for_node_kind(kind, true)
    }

    fn field_to_id(&self, field: &str) -> Option<u16> {
        self.ts_lang.field_id_for_name(field).map(|f| f.get())
    }

    fn build_pattern(&self, builder: &PatternBuilder) -> Result<Pattern, PatternError> {
        builder.build(|src| StrDoc::try_new(src, self.clone()))
    }
}

impl LanguageExt for LangWrapper {
    fn get_ts_language(&self) -> TSLanguage {
        self.ts_lang.clone()
    }
}

// ── Language selection ────────────────────────────────────────────────────────

/// Returns a LangWrapper for the given (already lower-cased) language name.
/// `µ` is used as the expando char for languages that don't accept `$` in
/// identifiers; TypeScript/JS use `$` natively.
pub(crate) fn lang_wrapper(name: &str) -> Option<LangWrapper> {
    const EXPANDO: char = 'µ';
    match name {
        "go" | "golang" => Some(LangWrapper::new(tree_sitter_go::LANGUAGE.into(), EXPANDO)),
        "rust" | "rs" => Some(LangWrapper::new(tree_sitter_rust::LANGUAGE.into(), EXPANDO)),
        "python" | "py" => Some(LangWrapper::new(
            tree_sitter_python::LANGUAGE.into(),
            EXPANDO,
        )),
        "typescript" | "ts" | "javascript" | "js" => Some(LangWrapper::new(
            tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into(),
            '$',
        )),
        "tsx" => Some(LangWrapper::new(
            tree_sitter_typescript::LANGUAGE_TSX.into(),
            '$',
        )),
        "java" => Some(LangWrapper::new(tree_sitter_java::LANGUAGE.into(), EXPANDO)),
        "c" => Some(LangWrapper::new(tree_sitter_c::LANGUAGE.into(), EXPANDO)),
        "cpp" | "c++" | "cxx" => Some(LangWrapper::new(tree_sitter_cpp::LANGUAGE.into(), EXPANDO)),
        "ruby" | "rb" => Some(LangWrapper::new(tree_sitter_ruby::LANGUAGE.into(), EXPANDO)),
        "csharp" | "c#" | "cs" => Some(LangWrapper::new(
            tree_sitter_c_sharp::LANGUAGE.into(),
            EXPANDO,
        )),
        "php" => Some(LangWrapper::new(
            tree_sitter_php::LANGUAGE_PHP.into(),
            EXPANDO,
        )),
        "bash" | "sh" => Some(LangWrapper::new(tree_sitter_bash::LANGUAGE.into(), EXPANDO)),
        "lua" => Some(LangWrapper::new(tree_sitter_lua::LANGUAGE.into(), EXPANDO)),
        "swift" => Some(LangWrapper::new(
            tree_sitter_swift::LANGUAGE.into(),
            EXPANDO,
        )),
        "kotlin" | "kt" => Some(LangWrapper::new(
            tree_sitter_kotlin_ng::LANGUAGE.into(),
            EXPANDO,
        )),
        "zig" => Some(LangWrapper::new(tree_sitter_zig::LANGUAGE.into(), EXPANDO)),
        _ => None,
    }
}

// ── Helpers ───────────────────────────────────────────────────────────────────

/// Returns the file extension mapped to its canonical language name, or None.
/// Used to compare against the requested language (including aliases).
pub(crate) fn file_matches_lang(path: &Path, lang_name: &str) -> bool {
    let detected = path.to_str().and_then(detect_language).unwrap_or_default();
    if detected == lang_name {
        return true;
    }
    // #56: `detect_language` labels `.tsx`/`.jsx` files as `"typescript"`
    // (it collapses the whole TS family into one id), so a `language="tsx"`
    // request — which `lang_wrapper` DOES dispatch to the JSX-aware TSX
    // grammar — never matched any `.tsx`/`.jsx` file (label `"typescript"` ≠
    // requested `"tsx"`), yielding zero results silently.  Distinguish by
    // file extension so only `.tsx`/`.jsx` files match a `"tsx"` request;
    // `.ts`/`.js` files (also labelled `"typescript"`) must NOT, since they
    // are not JSX and the TSX grammar would mis-handle them.
    if lang_name == "tsx"
        && let Some(ext) = path.extension().and_then(|e| e.to_str())
        && (ext.eq_ignore_ascii_case("tsx") || ext.eq_ignore_ascii_case("jsx"))
    {
        return true;
    }
    // Handle aliases
    matches!(
        (lang_name, detected),
        ("golang", "go")
            | ("rs", "rust")
            | ("py", "python")
            | ("ts", "typescript")
            | ("js", "typescript")
            | ("javascript", "typescript")
            | ("c++", "cpp")
            | ("cxx", "cpp")
            | ("rb", "ruby")
            | ("c#", "csharp")
            | ("cs", "csharp")
            | ("sh", "bash")
            | ("kt", "kotlin")
    )
}

// ── Public API ────────────────────────────────────────────────────────────────

/// Build an ast-grep `Pattern` for a Go query, handling the Go-specific
/// ambiguity where `X.Y(args)` at file scope is parsed as
/// `type_conversion_expression` (package.Type(value)) instead of a
/// `call_expression`.  We detect this by checking `potential_kinds()` after a
/// first parse attempt, and if the result is a type-conversion we re-parse
/// using `Pattern::contextual` with a function-body wrapper so that the
/// fragment is unambiguously an expression statement.
///
/// Patterns that do NOT mis-parse (ERROR nodes, plain function calls, etc.)
/// are returned as-is from the first attempt.
fn build_pattern_for_go(query: &str, wrapper: &LangWrapper) -> Result<Pattern> {
    let pattern = Pattern::try_new(query, wrapper.clone())
        .map_err(|e| anyhow::anyhow!("invalid pattern '{query}': {e}"))?;

    // `type_conversion_expression` is the tell: Go misparses `X.Y(args)` as
    // `package.Type(value)`.  If the pattern anchors on that kind, it will
    // never match call_expression nodes in real code.
    let tc_kind = wrapper.kind_to_id("type_conversion_expression") as usize;
    let is_misparse = pattern
        .potential_kinds()
        .map(|k| k.contains(tc_kind))
        .unwrap_or(false);

    if !is_misparse {
        return Ok(pattern);
    }

    // Re-parse inside a function body so the fragment is an expression
    // statement.  Pattern::contextual handles pre_process_pattern internally.
    let wrapped = format!("func _() {{ {query} }}");
    Pattern::contextual(&wrapped, "call_expression", wrapper.clone())
        .map_err(|e| anyhow::anyhow!("invalid pattern '{query}': {e}"))
}

pub fn structural_search(input: StructuralSearchInput) -> Result<ExpandedSearchResponse> {
    let start = Instant::now();

    let lang_name = input.language.to_lowercase();
    let wrapper = match lang_wrapper(&lang_name) {
        Some(w) => w,
        None => bail!("unsupported language: {}", input.language),
    };

    // Pre-compile the pattern once; fail fast on invalid patterns.
    // For Go, use a specialised builder that handles selector-expression
    // ambiguity (X.Y(args) misparses as type_conversion_expression at file scope).
    let pattern = if matches!(lang_name.as_str(), "go" | "golang") {
        build_pattern_for_go(&input.pattern, &wrapper)
    } else {
        Pattern::try_new(&input.pattern, wrapper.clone())
            .map_err(|e| anyhow::anyhow!("invalid pattern '{}': {e}", input.pattern))
    }?;

    let include = input.file_glob.as_deref().map(build_globset).transpose()?;
    let exclude = input
        .exclude_glob
        .as_deref()
        .map(build_globset)
        .transpose()?;

    let root = Path::new(&input.root);
    let mut all_matches: Vec<ExpandedMatch> = Vec::new();
    let request_language_id = ox_langs::language_id(&lang_name);
    let mut tsx_pattern: Option<(LangWrapper, Pattern)> = None;

    // Get tree-sitter language for expand (if needed).
    let ts_lang = if !matches!(input.expand, ExpandMode::None) {
        ox_langs::get_language(&lang_name).map(|cfg| cfg.language)
    } else {
        None
    };

    // #52: files >20MB are skipped pre-read by `ignore`'s `max_filesize`.
    // `exts=None` here because structural filters via `file_matches_lang`
    // (which uses `detect_language` + case-insensitive tsx/jsx matching) —
    // passing a static extension set would diverge on uppercase extensions.
    // The byte-cap still applies via `max_filesize` regardless of `exts`.
    let budget = WalkBudget {
        max_files: input.max_files,
        max_file_bytes: Some(DEFAULT_MAX_FILE_BYTES),
    };
    let walker = filtered_walk(root, None, include.as_ref(), exclude.as_ref(), budget);

    'files: for (path, rel_path, _metadata) in walker {
        if !file_matches_lang(&path, &lang_name) {
            continue;
        }

        let src = match std::fs::read_to_string(&path) {
            Ok(s) => s,
            Err(_) => continue, // skip binary / unreadable files
        };

        let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("");
        let use_tsx = request_language_id == Some("typescript")
            && ox_langs::effective_language_id(&lang_name, ext) == Some("tsx");
        let (file_wrapper, file_pattern) = if use_tsx {
            let (tsx_wrapper, tsx_pattern_compiled) = match tsx_pattern.take() {
                Some(cached) => cached,
                None => {
                    let Some(tsx_wrapper) = lang_wrapper("tsx") else {
                        bail!("unsupported language: tsx");
                    };
                    let tsx_pattern_compiled =
                        Pattern::try_new(&input.pattern, tsx_wrapper.clone()).map_err(|e| {
                            anyhow::anyhow!("invalid pattern '{}': {e}", input.pattern)
                        })?;
                    (tsx_wrapper, tsx_pattern_compiled)
                }
            };
            let selected = (tsx_wrapper.clone(), tsx_pattern_compiled.clone());
            tsx_pattern = Some((tsx_wrapper, tsx_pattern_compiled));
            selected
        } else {
            (wrapper.clone(), pattern.clone())
        };

        // Expansion parses the file again, so it must use the grammar this
        // file was matched with: take it from the selected wrapper itself (a
        // JSX file's TSX grammar), not from a second registry lookup.
        let file_ts_lang = if use_tsx && ts_lang.is_some() {
            Some(file_wrapper.get_ts_language())
        } else {
            ts_lang.clone()
        };
        let ast: AstGrep<StrDoc<LangWrapper>> = AstGrep::new(&src, file_wrapper);

        for node_match in ast.root().find_all(file_pattern.clone()) {
            // start_pos().line() is 0-based; convert to 1-based for output.
            let line = node_match.start_pos().line() + 1;
            // Only include the first line of multi-line matches for readability.
            let text = match node_match.text() {
                Cow::Borrowed(s) => first_line(s),
                Cow::Owned(ref s) => first_line(s),
            };

            // Compute byte offset for expand.
            let byte_pos = node_match.range().start;

            // Optionally expand to enclosing symbol.
            let expanded = if let Some(ref lang) = file_ts_lang {
                let block = crate::expand::find_enclosing_symbol(
                    src.as_bytes(),
                    lang,
                    byte_pos,
                    &input.expand,
                );
                // If max_tokens is set, skip matches whose expanded body is too large.
                if let (Some(b), Some(max_tok)) = (&block, input.max_tokens) {
                    let estimated_tokens = b.body.len() / 4;
                    if estimated_tokens > max_tok {
                        continue;
                    }
                }
                block.map(|blk| crate::types::ExpandedBlock {
                    body: crate::expand::wrap_body(blk.body, input.format, Some(&input.language)),
                    ..blk
                })
            } else {
                None
            };

            all_matches.push(ExpandedMatch {
                file: rel_path.clone(),
                line,
                text,
                context: vec![],
                expanded,
            });
            if all_matches.len() >= input.max_results {
                break 'files;
            }
        }
    }

    let total_matches = all_matches.len();
    let truncated = total_matches >= input.max_results;

    Ok(ExpandedSearchResponse {
        matches: all_matches,
        total_matches,
        truncated,
        duration_ms: start.elapsed().as_millis() as u64,
    })
}

fn first_line(s: &str) -> String {
    s.lines().next().unwrap_or("").to_string()
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::ExpandMode;
    use std::fs;
    use tempfile::TempDir;

    #[test]
    fn test_structural_go_error_pattern() {
        let dir = TempDir::new().unwrap();
        fs::write(
            dir.path().join("main.go"),
            r#"package main

func foo() error {
    val, err := doSomething()
    if err != nil {
        return err
    }
    if val == nil {
        return nil
    }
    return nil
}
"#,
        )
        .unwrap();
        let input = StructuralSearchInput {
            root: dir.path().to_string_lossy().into(),
            pattern: "if $ERR != nil { return $ERR }".into(),
            language: "go".into(),
            max_results: 50,
            file_glob: None,
            exclude_glob: None,
            expand: ExpandMode::default(),
            max_tokens: None,
            format: crate::types::Format::Plain,
            max_files: Some(crate::walk::DEFAULT_FILE_COUNT_CAP),
        };
        let result = structural_search(input).unwrap();
        assert!(
            !result.matches.is_empty(),
            "should find error check pattern, got: {:?}",
            result.matches
        );
    }

    #[test]
    fn test_structural_no_match() {
        let dir = TempDir::new().unwrap();
        fs::write(
            dir.path().join("main.go"),
            "package main\n\nfunc main() {}\n",
        )
        .unwrap();
        let input = StructuralSearchInput {
            root: dir.path().to_string_lossy().into(),
            pattern: "if $X != nil { return $X }".into(),
            language: "go".into(),
            max_results: 50,
            file_glob: None,
            exclude_glob: None,
            expand: ExpandMode::default(),
            max_tokens: None,
            format: crate::types::Format::Plain,
            max_files: Some(crate::walk::DEFAULT_FILE_COUNT_CAP),
        };
        let result = structural_search(input).unwrap();
        assert_eq!(result.matches.len(), 0);
    }

    #[test]
    fn test_structural_with_expand_function() {
        let dir = TempDir::new().unwrap();
        fs::write(
            dir.path().join("main.go"),
            r#"package main

func handler() error {
    val, err := db.Query()
    if err != nil {
        return err
    }
    return nil
}

func other() {
    fmt.Println("hello")
}
"#,
        )
        .unwrap();
        let input = StructuralSearchInput {
            root: dir.path().to_string_lossy().into(),
            pattern: "if $ERR != nil { return $ERR }".into(),
            language: "go".into(),
            max_results: 50,
            file_glob: None,
            exclude_glob: None,
            expand: ExpandMode::Function,
            max_tokens: None,
            format: crate::types::Format::Plain,
            max_files: Some(crate::walk::DEFAULT_FILE_COUNT_CAP),
        };
        let result = structural_search(input).unwrap();
        assert_eq!(result.matches.len(), 1);
        let m = &result.matches[0];
        assert!(m.expanded.is_some());
        let block = m.expanded.as_ref().unwrap();
        assert_eq!(block.symbol_name, "handler");
        assert!(block.body.contains("db.Query()"));
        assert!(block.body.contains("return err"));
    }

    /// Regression test: `$RECV.Method($$$)` matches `s.BulkCopyInsert(ctx, a, b)`.
    ///
    /// Previously this returned 0 matches because the Go grammar mis-parsed
    /// `X.Y(args)` at file scope as `type_conversion_expression` (package.Type(value))
    /// instead of `call_expression`.  `build_pattern_for_go` detects this and
    /// re-parses via `Pattern::contextual` inside a function-body wrapper.
    #[test]
    fn test_structural_go_method_call_limitation() {
        let dir = TempDir::new().unwrap();
        fs::write(
            dir.path().join("main.go"),
            "package main\nfunc f(s *Store) { s.BulkCopyInsert(ctx, a, b) }\n",
        )
        .unwrap();
        let input = StructuralSearchInput {
            root: dir.path().to_string_lossy().into(),
            pattern: "$RECV.BulkCopyInsert($$$)".into(),
            language: "go".into(),
            max_results: 5,
            file_glob: None,
            exclude_glob: None,
            expand: ExpandMode::default(),
            max_tokens: None,
            format: crate::types::Format::Plain,
            max_files: Some(crate::walk::DEFAULT_FILE_COUNT_CAP),
        };
        let result = structural_search(input).unwrap();
        assert!(
            !result.matches.is_empty(),
            "$RECV.Method($$$) should match multi-arg method call"
        );
    }

    /// Additional regression: `$RECV.BulkInsert($$$)` matches `s.BulkInsert(ctx, a, b)`.
    #[test]
    fn test_structural_go_method_call_with_ellipsis() {
        let dir = TempDir::new().unwrap();
        fs::write(
            dir.path().join("main.go"),
            "package main\nfunc f(s *Store) { s.BulkInsert(ctx, a, b) }\n",
        )
        .unwrap();
        let input = StructuralSearchInput {
            root: dir.path().to_string_lossy().into(),
            pattern: "$RECV.BulkInsert($$$)".into(),
            language: "go".into(),
            max_results: 5,
            file_glob: None,
            exclude_glob: None,
            expand: ExpandMode::default(),
            max_tokens: None,
            format: crate::types::Format::Plain,
            max_files: Some(crate::walk::DEFAULT_FILE_COUNT_CAP),
        };
        let result = structural_search(input).unwrap();
        assert!(
            !result.matches.is_empty(),
            "method call with ellipsis should match"
        );
    }

    /// Verify that plain function calls with ellipsis work correctly.
    /// `foo($$$)` matches `foo(ctx, a, b)` — ellipsis in plain (non-method) calls is fine.
    #[test]
    fn test_structural_go_plain_func_ellipsis() {
        let dir = TempDir::new().unwrap();
        fs::write(
            dir.path().join("main.go"),
            "package main\nfunc f() { foo(ctx, a, b) }\n",
        )
        .unwrap();
        let input = StructuralSearchInput {
            root: dir.path().to_string_lossy().into(),
            pattern: "foo($$$)".into(),
            language: "go".into(),
            max_results: 5,
            file_glob: None,
            exclude_glob: None,
            expand: ExpandMode::default(),
            max_tokens: None,
            format: crate::types::Format::Plain,
            max_files: Some(crate::walk::DEFAULT_FILE_COUNT_CAP),
        };
        let result = structural_search(input).unwrap();
        assert!(
            !result.matches.is_empty(),
            "foo($$$) should match foo(ctx, a, b)"
        );
    }

    /// Verify that `$RECV.Method()` (no-arg call) works despite the selector_expression issue.
    #[test]
    fn test_structural_go_method_no_args() {
        let dir = TempDir::new().unwrap();
        fs::write(
            dir.path().join("main.go"),
            "package main\nfunc f(s *Store) { s.Close() }\n",
        )
        .unwrap();
        let input = StructuralSearchInput {
            root: dir.path().to_string_lossy().into(),
            pattern: "$RECV.Close()".into(),
            language: "go".into(),
            max_results: 5,
            file_glob: None,
            exclude_glob: None,
            expand: ExpandMode::default(),
            max_tokens: None,
            format: crate::types::Format::Plain,
            max_files: Some(crate::walk::DEFAULT_FILE_COUNT_CAP),
        };
        let result = structural_search(input).unwrap();
        assert!(
            !result.matches.is_empty(),
            "$RECV.Method() should match no-arg method call"
        );
    }

    /// Workaround test: `$RECV.Method($X, $$$)` matches method calls with 1+ arguments.
    /// This is the recommended pattern when you need to match multi-arg method calls.
    #[test]
    fn test_structural_go_method_call_one_plus_args() {
        let dir = TempDir::new().unwrap();
        fs::write(
            dir.path().join("main.go"),
            "package main\nfunc f(s *Store) { s.Insert(ctx, a, b) }\n",
        )
        .unwrap();
        // Method + at least 1 arg pattern: $RECV.Method($X, $$$) matches multi-arg calls
        let input = StructuralSearchInput {
            root: dir.path().to_string_lossy().into(),
            pattern: "$RECV.Insert($X, $$$)".into(),
            language: "go".into(),
            max_results: 5,
            file_glob: None,
            exclude_glob: None,
            expand: ExpandMode::default(),
            max_tokens: None,
            format: crate::types::Format::Plain,
            max_files: Some(crate::walk::DEFAULT_FILE_COUNT_CAP),
        };
        let result = structural_search(input).unwrap();
        assert!(
            !result.matches.is_empty(),
            "$RECV.Method($X, $$$) should match multi-arg method call"
        );
    }

    /// Regression for #56: `/search/structural` with `language="tsx"` over a
    /// directory containing a `.tsx` file must return matches.  Previously
    /// `detect_language(.tsx)` returned `"typescript"`, which never equalled a
    /// `"tsx"` request, so zero `.tsx` files were ever scanned.
    #[test]
    fn test_structural_tsx_matches_tsx_file() {
        let dir = TempDir::new().unwrap();
        fs::write(
            dir.path().join("App.tsx"),
            "const App = () => <div>hello</div>;\n",
        )
        .unwrap();
        let input = StructuralSearchInput {
            root: dir.path().to_string_lossy().into(),
            pattern: "const $NAME = $$$".into(),
            language: "tsx".into(),
            max_results: 50,
            file_glob: None,
            exclude_glob: None,
            expand: ExpandMode::default(),
            max_tokens: None,
            format: crate::types::Format::Plain,
            max_files: Some(crate::walk::DEFAULT_FILE_COUNT_CAP),
        };
        let result = structural_search(input).unwrap();
        assert!(
            !result.matches.is_empty(),
            "language=tsx should match .tsx file, got: {:?}",
            result.matches
        );
    }

    /// #56 companion: `.jsx` files must also be matched by `language="tsx"`
    /// (the TSX grammar covers JSX).
    #[test]
    fn test_structural_tsx_matches_jsx_file() {
        let dir = TempDir::new().unwrap();
        fs::write(
            dir.path().join("Card.jsx"),
            "const Card = () => <span>x</span>;\n",
        )
        .unwrap();
        let input = StructuralSearchInput {
            root: dir.path().to_string_lossy().into(),
            pattern: "const $NAME = $$$".into(),
            language: "tsx".into(),
            max_results: 50,
            file_glob: None,
            exclude_glob: None,
            expand: ExpandMode::default(),
            max_tokens: None,
            format: crate::types::Format::Plain,
            max_files: Some(crate::walk::DEFAULT_FILE_COUNT_CAP),
        };
        let result = structural_search(input).unwrap();
        assert!(
            !result.matches.is_empty(),
            "language=tsx should match .jsx file, got: {:?}",
            result.matches
        );
    }

    // Mutation: building the grammar once from the request language (not per file) makes this fail by assertion.
    #[test]
    fn test_structural_typescript_request_parses_tsx_file_with_jsx() {
        let dir = TempDir::new().unwrap();
        fs::write(
            dir.path().join("App.tsx"),
            "const handler = () => {};\nconst App = () => <div onClick={handler}>hi</div>;\nconst afterJsx = computeValue();\n",
        )
        .unwrap();
        let input = StructuralSearchInput {
            root: dir.path().to_string_lossy().into(),
            pattern: "const afterJsx = $$$".into(),
            language: "typescript".into(),
            max_results: 50,
            file_glob: None,
            exclude_glob: None,
            expand: ExpandMode::default(),
            max_tokens: None,
            format: crate::types::Format::Plain,
            max_files: Some(crate::walk::DEFAULT_FILE_COUNT_CAP),
        };
        let result = structural_search(input).unwrap();
        assert!(
            result.matches.iter().any(|m| m.file == "App.tsx"),
            "language=typescript should parse .tsx with the JSX-aware grammar, got: {:?}",
            result.matches
        );
    }

    // Mutation: expanding with the request-language (non-JSX) grammar instead of the per-file TSX one makes this fail by assertion.
    #[test]
    fn test_structural_typescript_request_expands_enclosing_function_in_tsx_file() {
        let dir = TempDir::new().unwrap();
        fs::write(
            dir.path().join("Page.tsx"),
            "function Page() {\n  const view = <div onClick={() => {}}>hi</div>;\n  const afterJsx = computeValue();\n  return view;\n}\n",
        )
        .unwrap();
        let input = StructuralSearchInput {
            root: dir.path().to_string_lossy().into(),
            pattern: "const afterJsx = $$$".into(),
            language: "typescript".into(),
            max_results: 50,
            file_glob: None,
            exclude_glob: None,
            expand: ExpandMode::Function,
            max_tokens: None,
            format: crate::types::Format::Plain,
            max_files: Some(crate::walk::DEFAULT_FILE_COUNT_CAP),
        };
        let result = structural_search(input).unwrap();
        let block = result
            .matches
            .iter()
            .find(|m| m.file == "Page.tsx")
            .and_then(|m| m.expanded.as_ref())
            .expect("the JSX file's match must expand to its enclosing function");
        assert_eq!(block.symbol_name, "Page");
    }

    #[test]
    fn test_structural_typescript_request_still_matches_plain_ts_file() {
        let dir = TempDir::new().unwrap();
        fs::write(
            dir.path().join("App.tsx"),
            "const App = () => <div>hi</div>;\n",
        )
        .unwrap();
        fs::write(dir.path().join("util.ts"), "const answer = 42;\n").unwrap();
        let input = StructuralSearchInput {
            root: dir.path().to_string_lossy().into(),
            pattern: "const answer = $$$".into(),
            language: "typescript".into(),
            max_results: 50,
            file_glob: None,
            exclude_glob: None,
            expand: ExpandMode::default(),
            max_tokens: None,
            format: crate::types::Format::Plain,
            max_files: Some(crate::walk::DEFAULT_FILE_COUNT_CAP),
        };
        let result = structural_search(input).unwrap();
        assert!(
            result.matches.iter().any(|m| m.file == "util.ts"),
            "language=typescript should still match a plain .ts file, got: {:?}",
            result.matches
        );
    }

    #[test]
    fn test_structural_js_request_parses_jsx_file_with_jsx() {
        let dir = TempDir::new().unwrap();
        fs::write(
            dir.path().join("App.jsx"),
            "const handler = () => {};\nconst App = () => <div onClick={handler}>hi</div>;\nconst afterJsx = computeValue();\n",
        )
        .unwrap();
        let input = StructuralSearchInput {
            root: dir.path().to_string_lossy().into(),
            pattern: "const afterJsx = $$$".into(),
            language: "js".into(),
            max_results: 50,
            file_glob: None,
            exclude_glob: None,
            expand: ExpandMode::default(),
            max_tokens: None,
            format: crate::types::Format::Plain,
            max_files: Some(crate::walk::DEFAULT_FILE_COUNT_CAP),
        };
        let result = structural_search(input).unwrap();
        assert!(
            result.matches.iter().any(|m| m.file == "App.jsx"),
            "language=js should parse .jsx with the JSX-aware grammar, got: {:?}",
            result.matches
        );
    }

    /// #56 regression guard: a `language="typescript"` request over a `.ts`
    /// file is unaffected by the tsx-labelling fix.
    #[test]
    fn test_structural_typescript_matches_ts_file_unaffected() {
        let dir = TempDir::new().unwrap();
        fs::write(dir.path().join("util.ts"), "const answer = 42;\n").unwrap();
        let input = StructuralSearchInput {
            root: dir.path().to_string_lossy().into(),
            pattern: "const $NAME = $$$".into(),
            language: "typescript".into(),
            max_results: 50,
            file_glob: None,
            exclude_glob: None,
            expand: ExpandMode::default(),
            max_tokens: None,
            format: crate::types::Format::Plain,
            max_files: Some(crate::walk::DEFAULT_FILE_COUNT_CAP),
        };
        let result = structural_search(input).unwrap();
        assert!(
            !result.matches.is_empty(),
            "language=typescript should still match .ts file, got: {:?}",
            result.matches
        );
    }

    // ── PR2: filtered_walk adoption tests ───────────────────────────────

    /// Golden / result-identity test: adopting `filtered_walk` + `WalkBudget`
    /// did NOT change what `/search/structural` returns for a normal request.
    /// The match count and line must be exactly what they were before.
    #[test]
    fn test_structural_golden_result_identity() {
        let dir = TempDir::new().unwrap();
        fs::write(
            dir.path().join("main.go"),
            r#"package main

func foo() error {
    val, err := doSomething()
    if err != nil {
        return err
    }
    return nil
}
"#,
        )
        .unwrap();
        let input = StructuralSearchInput {
            root: dir.path().to_string_lossy().into(),
            pattern: "if $ERR != nil { return $ERR }".into(),
            language: "go".into(),
            max_results: 50,
            file_glob: None,
            exclude_glob: None,
            expand: ExpandMode::default(),
            max_tokens: None,
            format: crate::types::Format::Plain,
            max_files: Some(crate::walk::DEFAULT_FILE_COUNT_CAP),
        };
        let result = structural_search(input).unwrap();
        assert_eq!(
            result.matches.len(),
            1,
            "golden: exactly 1 structural match, got {:?}",
            result.matches
        );
        // The `if err != nil { return err }` is on line 5.
        assert_eq!(result.matches[0].line, 5);
    }

    /// Byte-cap test (#52): a file >20MB is skipped pre-read by `ignore`'s
    /// `max_filesize`. The big file contains a pattern that would match if
    /// read — asserting its absence proves the byte-cap is active.
    /// Reverting `max_file_bytes` to `None` REDS this test.
    #[test]
    fn test_structural_skips_file_over_20mb() {
        let dir = TempDir::new().unwrap();
        // Normal file with a matchable pattern.
        fs::write(
            dir.path().join("small.go"),
            "package main\nfunc small() error {\n    err := f()\n    if err != nil { return err }\n    return nil\n}\n",
        )
        .unwrap();
        // Big file (>20MB) with the same pattern, padded with a long comment.
        let padding = " ".repeat(21 * 1024 * 1024);
        let big_content = format!(
            "package main\nfunc big() error {{\n    err := f()\n    if err != nil {{ return err }}\n    return nil\n}}\n/* {padding} */\n"
        );
        fs::write(dir.path().join("big.go"), big_content).unwrap();

        let input = StructuralSearchInput {
            root: dir.path().to_string_lossy().into(),
            pattern: "if $ERR != nil { return $ERR }".into(),
            language: "go".into(),
            max_results: 50,
            file_glob: None,
            exclude_glob: None,
            expand: ExpandMode::default(),
            max_tokens: None,
            format: crate::types::Format::Plain,
            max_files: Some(crate::walk::DEFAULT_FILE_COUNT_CAP),
        };
        let result = structural_search(input).unwrap();
        // Exactly 1 match — from the small file only. The big file is skipped.
        assert_eq!(
            result.matches.len(),
            1,
            "big file (>20MB) must be skipped; expected 1 match from small file only, got {:?}",
            result.matches
        );
        assert_eq!(result.matches[0].file, "small.go");
    }

    /// Serde default: an absent `max_files` field deserializes to
    /// `Some(DEFAULT_FILE_COUNT_CAP)` (2000), not `None`.
    #[test]
    fn test_structural_max_files_default_is_2000() {
        let json = r#"{"root":"/tmp","pattern":"$X","language":"go"}"#;
        let input: StructuralSearchInput = serde_json::from_str(json).unwrap();
        assert_eq!(input.max_files, Some(crate::walk::DEFAULT_FILE_COUNT_CAP));
        assert_eq!(input.max_files, Some(2000));
    }
}
