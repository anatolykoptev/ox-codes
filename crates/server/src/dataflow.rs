use std::hash::{DefaultHasher, Hash, Hasher};
use std::path::Path;
use std::sync::Arc;
use std::time::{Instant, UNIX_EPOCH};

use anyhow::Result;
use axum::Json;
use axum::extract::State;
use axum::http::StatusCode;

use ox_core::grep_filter::build_globset;
use ox_core::walk::{WalkBudget, filtered_walk};
use ox_dataflow::go_package::{GoPackageIndex, MAX_PACKAGE_VARIABLES, MAX_READER_EXAMPLES};
use ox_dataflow::python_reads::PythonReads;
use ox_dataflow::{DataflowInput, DataflowResponse, Finding, analysis, scope_walker};
use ox_dataflow::{FindingKind, PackageVariable, PackageVariableReader, PackageVariableStatus};
use ox_langs::{get_language, language_id};

use crate::dataflow_cache::{DataflowCache, DataflowCacheKey};
use crate::walk_guard::guarded_walk;

/// Server-side maximum for caller-supplied `max_results`. An explicit
/// oversized value (or the default 100) is clamped to this — without it, a
/// caller can request unbounded findings, producing huge cache entries.
const MAX_MAX_RESULTS: usize = 1000;

/// Server-side maximum for caller-supplied `max_files`. An explicit JSON
/// `null` deserializes to `None` (walks everything) — clamped to this. An
/// explicit oversized value is also clamped. Without this, a caller can
/// force a full-repo walk on arbitrarily large repos.
const MAX_MAX_FILES: usize = 10_000;

/// Clamp caller-supplied `max_results` and `max_files` to server-side maximums.
///
/// Without this, an explicit JSON `null` for `max_files` deserializes to `None`
/// (walks everything) and an oversized `max_results` passes through unclamped —
/// only ABSENT fields get a serde default. This produces unbounded cache entries
/// and multi-minute walks on large repos.
fn clamp_input(mut input: DataflowInput) -> DataflowInput {
    input.max_results = input.max_results.min(MAX_MAX_RESULTS);
    input.max_files = clamp_max_files(input.max_files);
    input
}

/// Clamp caller-supplied `max_files` to the server-side transport maximum.
///
/// An explicit JSON `null` deserializes to `None` (walks everything) — clamped
/// to `MAX_MAX_FILES`. An explicit oversized value is also clamped. Shared by
/// `/dataflow/analyze`, `/search/scoped`, `/search/structural`, and
/// `/dataflow/taint` so every walk-based endpoint applies the same ceiling.
pub fn clamp_max_files(max_files: Option<usize>) -> Option<usize> {
    Some(max_files.unwrap_or(MAX_MAX_FILES).min(MAX_MAX_FILES))
}

/// Analyze a local tree with the HTTP input limits, skipping the cache and
/// its fingerprint walk. The caller owns scheduling for this blocking call.
pub fn analyze_once(input: DataflowInput) -> Result<DataflowResponse> {
    analyze_uncached(clamp_input(input))
}

pub async fn handle(
    State(state): State<crate::AppState>,
    Json(input): Json<DataflowInput>,
) -> Result<Json<DataflowResponse>, (StatusCode, String)> {
    // Clamp caller-supplied limits to server-side maximums before any analysis
    // or caching — prevents unbounded walks and oversized cache entries.
    let input = clamp_input(input);

    let dataflow_cache = state.dataflow_cache.clone();
    let result = guarded_walk(move || analyze_directory(input, &dataflow_cache)).await?;
    Ok(Json(result))
}

pub(crate) fn analyze_directory(
    input: DataflowInput,
    cache: &DataflowCache,
) -> Result<DataflowResponse> {
    let start = Instant::now();
    let mut input = input;
    let canonical_root = match std::fs::canonicalize(&input.root) {
        Ok(p) => p,
        // Canonicalization failed: preserve the cache-cold path and skip caching.
        Err(_) => return analyze_uncached(input),
    };
    input.root = canonical_root.to_string_lossy().into_owned();

    let key = match build_key(&input, &canonical_root) {
        Ok(k) => k,
        // Key construction failed (e.g. unsupported language or bad glob):
        // fall back to the cache-cold path.
        Err(_) => return analyze_uncached(input),
    };

    let (response, is_hit) =
        cache.get_or_insert(key, move || Ok(Arc::new(analyze_uncached(input)?)))?;
    let mut response = (*response).clone();
    response.is_hit = is_hit;
    if is_hit {
        response.duration_ms = start.elapsed().as_millis() as u64;
    }
    Ok(response)
}

fn build_key(input: &DataflowInput, canonical_root: &Path) -> Result<DataflowCacheKey> {
    let lang_cfg = get_language(&input.language)
        .ok_or_else(|| anyhow::anyhow!("unsupported language: {}", input.language))?;
    // Normalize the language alias to its canonical id (parity with the scope
    // cache) so `go`/`golang` (or `ts`/`typescript`) share one cache entry
    // instead of producing duplicate recompute + double memory.
    let canonical_lang = language_id(&input.language)
        .ok_or_else(|| anyhow::anyhow!("unsupported language: {}", input.language))?;
    let include = input.file_glob.as_deref().map(build_globset).transpose()?;
    let exclude = input
        .exclude_glob
        .as_deref()
        .map(build_globset)
        .transpose()?;

    let aggregate_fingerprint = compute_fingerprint(
        canonical_root,
        &lang_cfg,
        include.as_ref(),
        exclude.as_ref(),
        input.max_files,
    )?;

    Ok(DataflowCacheKey {
        canonical_root: canonical_root.to_path_buf(),
        language: canonical_lang.to_string(),
        file_glob: input.file_glob.clone(),
        exclude_glob: input.exclude_glob.clone(),
        max_results: input.max_results,
        aggregate_fingerprint,
    })
}

fn compute_fingerprint(
    root: &Path,
    lang_cfg: &ox_langs::LangConfig,
    include: Option<&globset::GlobSet>,
    exclude: Option<&globset::GlobSet>,
    max_files: Option<usize>,
) -> Result<u64> {
    let mut aggregate: u64 = 0;

    let budget = WalkBudget {
        max_files,
        // PR1: no byte-cap (None = no behavior change). PR2 flips this to
        // Some(ox_core::walk::DEFAULT_MAX_FILE_BYTES).
        max_file_bytes: None,
    };
    let mut walk = filtered_walk(root, Some(lang_cfg.extensions), include, exclude, budget);
    for (_path, rel, metadata) in walk.by_ref() {
        let mtime_nanos = metadata
            .modified()
            .unwrap_or(UNIX_EPOCH)
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let file_len = metadata.len();

        let mut hasher = DefaultHasher::new();
        rel.as_bytes().hash(&mut hasher);
        mtime_nanos.hash(&mut hasher);
        file_len.hash(&mut hasher);
        aggregate ^= hasher.finish();
    }

    // A file added or removed beyond the cap changes no hash above, yet it
    // decides whether the result is complete.
    let mut hasher = DefaultHasher::new();
    aggregate.hash(&mut hasher);
    walk.truncated().hash(&mut hasher);
    Ok(hasher.finish())
}

fn analyze_uncached(input: DataflowInput) -> Result<DataflowResponse> {
    let start = Instant::now();

    let lang_cfg = get_language(&input.language)
        .ok_or_else(|| anyhow::anyhow!("unsupported language: {}", input.language))?;

    let include = input.file_glob.as_deref().map(build_globset).transpose()?;
    let exclude = input
        .exclude_glob
        .as_deref()
        .map(build_globset)
        .transpose()?;

    let root = Path::new(&input.root);
    let mut all_findings: Vec<Finding> = Vec::new();
    let mut files_analyzed: usize = 0;

    let budget = WalkBudget {
        max_files: input.max_files,
        // PR1: no byte-cap (None = no behavior change). PR2 flips this to
        // Some(ox_core::walk::DEFAULT_MAX_FILE_BYTES).
        max_file_bytes: None,
    };
    let mut walk = filtered_walk(
        root,
        Some(lang_cfg.extensions),
        include.as_ref(),
        exclude.as_ref(),
        budget,
    );
    let mut go_packages = (language_id(&input.language) == Some("go"))
        .then(|| GoPackageIndex::new(input.max_results, include.is_some() || exclude.is_some()));
    let mut python = (language_id(&input.language) == Some("python")).then(PythonReads::default);
    let mut partial = include.is_some() || exclude.is_some();
    let mut broke_early = false;
    for (path, rel, _metadata) in walk.by_ref() {
        let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("");
        let mut chain = std::fs::read(&path).ok().and_then(|source| {
            scope_walker::walk_with_observer(&source, &input.language, ext, |node| {
                if let Some(index) = &mut python {
                    partial |= node.has_error();
                    index.collect(&rel, node, &source);
                }
            })
            .ok()
        });
        if let Some(index) = &mut go_packages {
            index.add_file(&rel, chain.as_mut().and_then(|c| c.go_package.take()));
        }
        let Some(chain) = chain else {
            partial = true;
            continue;
        };

        let findings = analysis::analyze(&chain, &rel);
        all_findings.extend(findings);
        files_analyzed += 1;

        if all_findings.len() >= input.max_results * 5 {
            broke_early = true;
            break;
        }
    }
    // `walk.truncated()` is the sole source of truth: it is true iff a
    // qualifying file existed beyond position cap (checked after pulling, not
    // before). The old `|| files_analyzed >= cap` disjunct fired at exact-cap
    // even when nothing was skipped — removed.
    let mut files_truncated = walk.truncated();
    // Early-break edge case: if the findings budget (`max_results * 5`) fired
    // at exactly `files_analyzed == cap`, the walk never got a chance to run
    // its cap check (which fires on the NEXT pull, not the current one). So
    // `walk.truncated()` is still false even though a qualifying file exists
    // beyond cap — a real truncation is silently missed. Probe one more pull:
    // if the cap is hit, `FilteredWalk::next` sets `truncated` internally and
    // returns `None`; we re-read `walk.truncated()` to capture it. If the walk
    // naturally exhausts (no more qualifying files), `truncated` stays false —
    // no false positive (parity with the exact-cap boundary fix in #50).
    if broke_early && input.max_files.is_some() && !files_truncated {
        let _ = walk.next();
        files_truncated = walk.truncated();
    }

    let (package_variables, package_variables_truncated) = if let Some(index) = python {
        let (variables, cut) = resolve_python(index, &mut all_findings, input.max_results);
        (
            Some(variables),
            partial || cut || broke_early || files_truncated,
        )
    } else if let Some(index) = go_packages {
        let (variables, cut) = index.finish(broke_early || files_truncated);
        (Some(variables), cut)
    } else {
        (None, false)
    };

    let total = all_findings.len();
    let truncated = total > input.max_results;
    if truncated {
        all_findings.truncate(input.max_results);
    }

    Ok(DataflowResponse {
        findings: all_findings,
        total_findings: total,
        files_analyzed,
        truncated,
        files_truncated,
        duration_ms: start.elapsed().as_millis() as u64,
        is_hit: false,
        package_variables,
        package_variables_truncated,
    })
}

// Resolve before truncating findings. Match the exact definition so a
// shadowed binding in a function can still produce a warning.
fn resolve_python(
    index: PythonReads,
    findings: &mut Vec<Finding>,
    limit: usize,
) -> (Vec<PackageVariable>, bool) {
    use std::collections::BTreeMap;
    let reads = index.finish();
    let mut by_binding = BTreeMap::new();
    for r in &reads {
        let readers = by_binding
            .entry((r.file.as_str(), r.line, r.start_byte, r.name.as_str()))
            .or_insert_with(Vec::new);
        if readers.len() < MAX_READER_EXAMPLES {
            readers.push(PackageVariableReader {
                file: r.reader_file.clone(),
                line: r.reader_line,
            });
        }
    }
    findings.retain(|f| {
        !matches!(f.kind, FindingKind::UnusedVariable | FindingKind::DeadStore)
            || !by_binding.contains_key(&(
                f.file.as_str(),
                f.span.start_line,
                f.span.start_byte,
                f.variable.as_str(),
            ))
    });
    let cap = limit.min(MAX_PACKAGE_VARIABLES);
    let truncated = by_binding.len() > cap;
    let vars = by_binding
        .into_iter()
        .take(cap)
        .map(|((file, line, _byte, name), readers)| PackageVariable {
            file: file.into(),
            line,
            name: name.into(),
            readers,
            local_reads: 0,
            status: PackageVariableStatus::CrossFile,
        })
        .collect();
    (vars, truncated)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dataflow_cache::DataflowCache;
    use ox_dataflow::DataflowInput;
    use tempfile::tempdir;

    /// clamp_input must cap oversized caller-supplied max_results and convert
    /// explicit null max_files (None → walks everything) to a server-side max.
    /// Reverting clamp_input (passing values through unclamped) REDS this test.
    #[test]
    fn test_clamp_input_caps_oversized_values() {
        let input = DataflowInput {
            root: "/tmp".into(),
            language: "typescript".into(),
            max_results: 100_000,
            max_files: None,
            file_glob: None,
            exclude_glob: None,
        };
        let clamped = clamp_input(input);
        assert_eq!(
            clamped.max_results, MAX_MAX_RESULTS,
            "oversized max_results should be clamped to server-side max"
        );
        assert_eq!(
            clamped.max_files,
            Some(MAX_MAX_FILES),
            "null max_files (None) should be clamped to Some(MAX_MAX_FILES)"
        );
    }

    /// clamp_input must leave already-in-range values unchanged.
    #[test]
    fn test_clamp_input_passes_through_in_range_values() {
        let input = DataflowInput {
            root: "/tmp".into(),
            language: "typescript".into(),
            max_results: 50,
            max_files: Some(500),
            file_glob: None,
            exclude_glob: None,
        };
        let clamped = clamp_input(input);
        assert_eq!(clamped.max_results, 50);
        assert_eq!(clamped.max_files, Some(500));
    }

    #[test]
    fn python_read_suppresses_only_the_imported_definition() {
        let dir = tempdir().unwrap();
        std::fs::write(
            dir.path().join("settings.py"),
            "shared = 1\ndef local():\n    shared = 2\n",
        )
        .unwrap();
        let reader = dir.path().join("reader.py");
        std::fs::write(
            &reader,
            "from settings import shared as value\nprint(value)\n",
        )
        .unwrap();
        let input = DataflowInput {
            root: dir.path().to_string_lossy().into_owned(),
            language: "python".into(),
            max_results: 100,
            max_files: None,
            file_glob: None,
            exclude_glob: None,
        };
        let cache = DataflowCache::new();
        let run = || analyze_directory(input.clone(), &cache).unwrap();
        let warnings = |r: &DataflowResponse| {
            r.findings
                .iter()
                .filter(|f| {
                    f.file == "settings.py"
                        && f.variable == "shared"
                        && matches!(f.kind, FindingKind::UnusedVariable | FindingKind::DeadStore)
                })
                .map(|f| f.span.start_line)
                .collect::<Vec<_>>()
        };
        let result = run();
        let vars = result.package_variables.as_ref().unwrap();
        assert_eq!(vars.len(), 1);
        assert_eq!(
            (
                &*vars[0].file,
                vars[0].line,
                &*vars[0].readers[0].file,
                vars[0].readers[0].line
            ),
            ("settings.py", 1, "reader.py", 2)
        );
        assert!(warnings(&result).contains(&3));
        assert!(!warnings(&result).contains(&1));
        std::fs::write(
            reader,
            "from settings import shared as value\ndef f(value):\n    return value\n",
        )
        .unwrap();
        let result = run();
        assert!(result.package_variables.as_ref().unwrap().is_empty());
        assert!(warnings(&result).contains(&1));
    }

    #[test]
    fn python_conditional_store_preserves_warning() {
        let dir = tempdir().unwrap();
        std::fs::write(dir.path().join("settings.py"), "shared = 1\n").unwrap();
        std::fs::write(dir.path().join("use.py"), "import settings\nif True:\n    import settings as cfg\n    cfg.shared = 2\nprint(settings.shared)\n").unwrap();
        let mut input = go_input(dir.path());
        input.language = "python".into();
        let result = analyze_directory(input, &DataflowCache::new()).unwrap();
        assert!(result.findings.iter().any(|f| f.file == "settings.py"
            && f.variable == "shared"
            && matches!(f.kind, FindingKind::UnusedVariable | FindingKind::DeadStore)));
        assert!(result.package_variables.unwrap().is_empty());
    }

    #[test]
    fn python_reexport_store_preserves_source_warning() {
        let dir = tempdir().unwrap();
        for (file, src) in [
            ("settings.py", "shared = 1\n"),
            ("facade.py", "from settings import shared as value\n"),
            (
                "use.py",
                "import settings\nsettings.shared = 2\nimport facade\nprint(facade.value)\n",
            ),
        ] {
            std::fs::write(dir.path().join(file), src).unwrap();
        }
        let mut input = go_input(dir.path());
        input.language = "python".into();
        let result = analyze_directory(input, &DataflowCache::new()).unwrap();
        assert!(result.findings.iter().any(|f| f.file == "settings.py"
            && f.variable == "shared"
            && matches!(f.kind, FindingKind::UnusedVariable | FindingKind::DeadStore)));
        assert!(result.package_variables.unwrap().is_empty());
    }

    #[test]
    fn python_same_line_rebinding_preserves_the_first_warning() {
        let dir = tempdir().unwrap();
        std::fs::write(dir.path().join("settings.py"), "shared = 1; shared = 2\n").unwrap();
        std::fs::write(
            dir.path().join("use.py"),
            "from settings import shared\nprint(shared)\n",
        )
        .unwrap();
        let mut input = go_input(dir.path());
        input.language = "python".into();
        let result = analyze_directory(input, &DataflowCache::new()).unwrap();
        let unread: Vec<_> = result
            .findings
            .iter()
            .filter(|f| {
                f.variable == "shared"
                    && matches!(f.kind, FindingKind::UnusedVariable | FindingKind::DeadStore)
            })
            .map(|f| f.span.start_byte)
            .collect();
        assert!(
            !unread.is_empty() && unread.iter().all(|&b| b == 0),
            "{unread:?}"
        );
    }

    #[test]
    fn go_array_length_is_a_package_reference() {
        let response = analyze_go(&[
            ("a.go", "package p\nvar shared [8]byte\n"),
            ("b.go", "package p\nvar buffer [len(shared)]byte\n"),
        ]);
        assert_eq!(go_variable(&response, "shared"), ["a.go CrossFile b.go:2"]);
    }

    #[test]
    fn go_package_reads_outside_the_file_are_not_local_warnings() {
        let dir = tempdir().unwrap();
        std::fs::write(
            dir.path().join("a.go"),
            "package p\nvar shared int\nfunc f(){ var unused int }\n",
        )
        .unwrap();
        std::fs::write(
            dir.path().join("b.go"),
            "package p\nfunc g() int { return shared }\n",
        )
        .unwrap();
        let input = DataflowInput {
            root: dir.path().to_string_lossy().into_owned(),
            language: "go".to_string(),
            max_results: 100,
            max_files: None,
            file_glob: None,
            exclude_glob: None,
        };
        let result = analyze_directory(input, &DataflowCache::new()).unwrap();
        assert_eq!(result.files_analyzed, 2);
        let warnings: Vec<_> = result
            .findings
            .iter()
            .map(|f| f.variable.as_str())
            .collect();
        assert_eq!(warnings, ["unused"]);
    }

    fn write_go(dir: &Path, files: &[(&str, &str)]) {
        for (rel, src) in files {
            let path = dir.join(rel);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, src).unwrap();
        }
    }

    fn go_input(dir: &Path) -> DataflowInput {
        DataflowInput {
            root: dir.to_string_lossy().into_owned(),
            language: "go".to_string(),
            max_results: 100,
            max_files: None,
            file_glob: None,
            exclude_glob: None,
        }
    }

    /// `name status [reader:line ...]` of every reported variable `name`.
    fn go_variable(response: &DataflowResponse, name: &str) -> Vec<String> {
        response
            .package_variables
            .iter()
            .flatten()
            .filter(|v| v.name == name)
            .map(|v| {
                let mut line = format!("{} {:?}", v.file, v.status);
                for r in &v.readers {
                    line.push_str(&format!(" {}:{}", r.file, r.line));
                }
                line
            })
            .collect()
    }

    fn analyze_go(files: &[(&str, &str)]) -> DataflowResponse {
        let dir = tempdir().unwrap();
        write_go(dir.path(), files);
        analyze_directory(go_input(dir.path()), &DataflowCache::new()).unwrap()
    }

    const DECL: (&str, &str) = ("a.go", "package p\nvar shared int\n");

    #[tokio::test]
    async fn go_package_variables_response_contract() {
        let dir = tempdir().unwrap();
        write_go(
            dir.path(),
            &[
                (
                    "a.go",
                    "package p\n\nvar shared int\nvar orphan int\nvar sameFile int\n\
                     func f() int { sameFile = 2; return sameFile }\n\
                     func h() int { return shared }\n",
                ),
                ("b.go", "package p\nfunc g() int { return shared }\n"),
            ],
        );
        let state = crate::AppState {
            scope_cache: ox_core::ScopeCache::new(),
            dataflow_cache: DataflowCache::new(),
        };
        let Json(response) = handle(State(state), Json(go_input(dir.path())))
            .await
            .unwrap();
        let json = serde_json::to_value(&response).unwrap();
        assert_eq!(
            json["package_variables"],
            serde_json::json!([
                {"name": "shared", "file": "a.go", "line": 3, "local_reads": 1,
                 "readers": [{"file": "b.go", "line": 2}], "status": "cross_file"},
                {"name": "orphan", "file": "a.go", "line": 4, "local_reads": 0,
                 "readers": [], "status": "unobserved"},
            ])
        );
        assert!(json.get("package_variables_truncated").is_none());
        assert_eq!(json["total_findings"], 0);
        assert_eq!(json["findings"], serde_json::json!([]));
    }

    #[test]
    fn package_variables_are_absent_for_other_languages() {
        let dir = tempdir().unwrap();
        std::fs::write(dir.path().join("a.ts"), "const x = 1;").unwrap();
        let input = DataflowInput {
            language: "typescript".into(),
            ..go_input(dir.path())
        };
        let response = analyze_directory(input, &DataflowCache::new()).unwrap();
        let json = serde_json::to_value(&response).unwrap();
        assert!(json.get("package_variables").is_none());
        assert!(json.get("package_variables_truncated").is_none());
    }

    #[test]
    fn go_names_that_do_not_read_the_package_variable() {
        for body in [
            "func g() { shared = 1 }",
            "func g() { shared := 1; _ = shared }",
            "func g() { if shared := 1; shared > 0 { _ = shared } }",
            "func g(shared int) int { return shared }",
            "func g(shared ...int) int { return len(shared) }",
            "func g[shared int](v int) { _ = shared(v) }",
            "func g(xs []int) { for _, shared := range xs { _ = shared } }",
            "func g(xs []int) { for shared = range xs { g(nil) } }",
            "func g() { const shared = 1; _ = shared }",
            "func g() { type shared int; _ = shared(1) }",
            "func g(v any) { switch shared := v.(type) { case int: _ = shared } }",
            "func g(c chan int) { select { case shared := <-c: _ = shared } }",
            "func g(t T) int { return t.shared }",
            "func (t T) shared() {}",
            "type H func(shared int)",
            "// shared\nfunc g() string { return \"shared\" }",
        ] {
            let response = analyze_go(&[DECL, ("b.go", &format!("package p\n{body}\n"))]);
            assert_eq!(
                go_variable(&response, "shared"),
                ["a.go Unobserved"],
                "{body}"
            );
            assert!(!response.package_variables_truncated, "{body}");
        }
    }

    #[test]
    fn go_reads_around_shadows_count_and_examples_are_capped() {
        let response = analyze_go(&[
            DECL,
            (
                "b.go",
                "package p\n\
                 func g() int { shared := shared; return shared }\n\
                 func h() { if true { shared := 1; _ = shared }; shared++ }\n\
                 func k() { for _, shared := range shared { _ = shared } }\n\
                 var copied = shared\n",
            ),
        ]);
        assert_eq!(
            go_variable(&response, "shared"),
            ["a.go CrossFile b.go:2 b.go:3 b.go:4"]
        );
    }

    /// `T{shared: 1}` names a field or reads a map key; a map literal reads.
    #[test]
    fn go_composite_literal_keys() {
        let field = analyze_go(&[DECL, ("b.go", "package p\nvar t = T{shared: 1}\n")]);
        assert_eq!(go_variable(&field, "shared"), ["a.go Partial"]);

        let value = analyze_go(&[DECL, ("b.go", "package p\nvar t = T{x: shared}\n")]);
        assert_eq!(go_variable(&value, "shared"), ["a.go CrossFile b.go:2"]);

        let map = analyze_go(&[
            DECL,
            ("b.go", "package p\nvar t = map[int]int{shared: 1}\n"),
        ]);
        assert_eq!(go_variable(&map, "shared"), ["a.go CrossFile b.go:2"]);
    }

    #[test]
    fn go_package_is_directory_and_name() {
        let reader = "package p\nfunc g() int { return shared }\n";
        let apart = analyze_go(&[
            ("a/a.go", DECL.1),
            (
                "a/a_test.go",
                "package p_test\nfunc g() int { return shared + p.shared }\n",
            ),
            ("b/b.go", reader),
        ]);
        assert_eq!(go_variable(&apart, "shared"), ["a/a.go Unobserved"]);

        // The walk visits a/m/ between the two files of package a.
        let nested = analyze_go(&[("a/a.go", DECL.1), ("a/m/m.go", DECL.1), ("a/z.go", reader)]);
        assert_eq!(
            go_variable(&nested, "shared"),
            ["a/a.go CrossFile a/z.go:2", "a/m/m.go Unobserved"]
        );
    }

    #[test]
    fn go_incomplete_evidence_is_partial() {
        let dir = tempdir().unwrap();
        let reader = "package p\nfunc g() int { return shared }\n";
        write_go(dir.path(), &[DECL, ("b.go", reader)]);
        let run = |file_glob: Option<&str>, max_files| {
            let input = DataflowInput {
                file_glob: file_glob.map(String::from),
                max_files,
                ..go_input(dir.path())
            };
            analyze_directory(input, &DataflowCache::new()).unwrap()
        };
        for response in [run(Some("a.go"), None), run(None, Some(1))] {
            assert_eq!(go_variable(&response, "shared"), ["a.go Partial"]);
            assert!(response.package_variables_truncated);
        }
        // A glob cannot invalidate a read that was seen.
        let seen = run(Some("*.go"), None);
        assert_eq!(go_variable(&seen, "shared"), ["a.go CrossFile b.go:2"]);
        assert!(seen.package_variables_truncated);

        let malformed = analyze_go(&[DECL, ("b.go", "package p\nfunc g( { return shared\n")]);
        assert_eq!(go_variable(&malformed, "shared"), ["a.go Partial"]);
        assert!(malformed.package_variables_truncated);

        // Which build-tagged declaration b.go reads is unknown.
        let variants = analyze_go(&[
            ("a_darwin.go", DECL.1),
            ("a_linux.go", DECL.1),
            ("b.go", reader),
        ]);
        assert_eq!(
            go_variable(&variants, "shared"),
            ["a_darwin.go Partial", "a_linux.go Partial"]
        );
    }

    #[test]
    fn go_findings_budget_stop_leaves_variables_partial() {
        let dir = tempdir().unwrap();
        write_go(
            dir.path(),
            &[
                (
                    "a.go",
                    "package p\nvar shared int\nfunc f() { x := 1; y := 2; z := 3 }\n",
                ),
                ("b.go", "package p\nfunc g() int { return shared }\n"),
            ],
        );
        let input = DataflowInput {
            max_results: 1,
            ..go_input(dir.path())
        };
        let response = analyze_directory(input, &DataflowCache::new()).unwrap();
        assert_eq!(response.files_analyzed, 1);
        assert_eq!(go_variable(&response, "shared"), ["a.go Partial"]);
        assert!(response.package_variables_truncated);
    }

    #[test]
    fn go_variable_cap_keeps_observed_reads_first() {
        let dir = tempdir().unwrap();
        write_go(
            dir.path(),
            &[
                ("a.go", "package p\nvar alpha int\nvar shared int\n"),
                ("b.go", "package p\nfunc g() int { return shared }\n"),
            ],
        );
        let input = DataflowInput {
            max_results: 1,
            ..go_input(dir.path())
        };
        let response = analyze_directory(input, &DataflowCache::new()).unwrap();
        assert_eq!(response.package_variables.as_ref().unwrap().len(), 1);
        assert_eq!(go_variable(&response, "shared"), ["a.go CrossFile b.go:2"]);
        assert!(response.package_variables_truncated);
    }

    #[test]
    fn go_package_variables_follow_edits_through_the_cache() {
        let dir = tempdir().unwrap();
        let reader = "package p\nfunc g() int { return shared }\n";
        write_go(dir.path(), &[DECL, ("b.go", reader)]);
        let cache = DataflowCache::with_capacity(64 * 1024 * 1024);
        let input = DataflowInput {
            max_files: Some(2),
            ..go_input(dir.path())
        };
        let run = || analyze_directory(input.clone(), &cache).unwrap();

        assert_eq!(go_variable(&run(), "shared"), ["a.go CrossFile b.go:2"]);
        assert!(run().is_hit);

        write_go(dir.path(), &[("b.go", "package p\nfunc g() {}\n")]);
        let edited = run();
        assert!(!edited.is_hit);
        assert_eq!(go_variable(&edited, "shared"), ["a.go Unobserved"]);

        // Beyond the cap: not analyzed, but the evidence is now incomplete.
        write_go(dir.path(), &[("c.go", reader)]);
        let capped = run();
        assert!(!capped.is_hit);
        assert_eq!(go_variable(&capped, "shared"), ["a.go Partial"]);
    }

    /// `clamp_max_files` is the shared helper used by `/dataflow/analyze`,
    /// `/search/scoped`, `/search/structural`, and `/dataflow/taint`. It must
    /// clamp both `None` (explicit JSON `null`) and oversized values to
    /// `MAX_MAX_FILES`, and pass in-range values through unchanged.
    /// Reverting the clamp (returning the input unchanged) REDS this test.
    #[test]
    fn test_clamp_max_files_shared_helper() {
        // Explicit null → None → clamped to MAX_MAX_FILES.
        assert_eq!(clamp_max_files(None), Some(MAX_MAX_FILES));
        // Oversized → clamped to MAX_MAX_FILES.
        assert_eq!(clamp_max_files(Some(50_000)), Some(MAX_MAX_FILES));
        assert_eq!(clamp_max_files(Some(MAX_MAX_FILES)), Some(MAX_MAX_FILES));
        // In-range → passed through.
        assert_eq!(clamp_max_files(Some(500)), Some(500));
        assert_eq!(clamp_max_files(Some(1)), Some(1));
    }

    /// Verifies that analyze_directory stops at max_files even when the
    /// directory contains more matching files.
    #[test]
    fn test_analyze_directory_respects_max_files() {
        let dir = tempdir().unwrap();
        // Create 10 .ts files.
        for i in 0..10 {
            let path = dir.path().join(format!("file{i}.ts"));
            std::fs::write(&path, b"const x = 1;").unwrap();
        }

        let input = DataflowInput {
            root: dir.path().to_string_lossy().into_owned(),
            language: "typescript".to_string(),
            max_results: 100,
            max_files: Some(3),
            file_glob: None,
            exclude_glob: None,
        };

        let cache = DataflowCache::new();
        let result = analyze_directory(input, &cache).unwrap();
        assert_eq!(
            result.files_analyzed, 3,
            "expected exactly 3 files, got {}",
            result.files_analyzed
        );
        assert!(
            result.files_truncated,
            "files_truncated should be true when cap is hit"
        );
    }

    /// Verifies that a directory with EXACTLY `max_files` qualifying files is NOT
    /// falsely flagged as truncated. `files_truncated` must mean "a qualifying
    /// file existed BEYOND position cap", not "count == cap".
    /// Reverting the cap check to the top of `FilteredWalk::next` (or restoring
    /// the `files_analyzed >= cap` OR-disjunct) REDS this test.
    #[test]
    fn test_analyze_directory_exact_cap_boundary() {
        let dir = tempdir().unwrap();
        // Create exactly 3 .ts files — the cap is also 3.
        for i in 0..3 {
            let path = dir.path().join(format!("file{i}.ts"));
            std::fs::write(&path, b"const x = 1;").unwrap();
        }

        let input = DataflowInput {
            root: dir.path().to_string_lossy().into_owned(),
            language: "typescript".to_string(),
            max_results: 100,
            max_files: Some(3),
            file_glob: None,
            exclude_glob: None,
        };

        let cache = DataflowCache::new();
        let result = analyze_directory(input, &cache).unwrap();
        assert_eq!(result.files_analyzed, 3, "all 3 files should be analyzed");
        assert!(
            !result.files_truncated,
            "files_truncated must be false when the walk naturally exhausted at exactly the cap \
             (no qualifying file was skipped)"
        );
    }

    /// Verifies that a findings-budget early-break at exactly `files_analyzed
    /// == cap` still reports `files_truncated = true` when more qualifying
    /// files exist beyond cap. Without the probe in `analyze_uncached`, the
    /// walk's cap check never fires (it runs on the NEXT pull, which we
    /// skipped by breaking) and `walk.truncated()` is false — a real
    /// truncation is silently missed.
    /// Reverting the `broke_early` probe (deleting the `walk.next()` call)
    /// REDS this test: `files_truncated` reverts to false.
    #[test]
    fn test_analyze_directory_early_break_at_cap_reports_truncated() {
        let dir = tempdir().unwrap();
        // 10 .go files, each producing >=2 findings (unused_var + const_value).
        // With max_results=1, the findings budget is 1*5=5. After 3 files
        // (each producing >=2 findings → >=6 total), the early-break fires at
        // exactly files_analyzed == 3 == cap. 7 more qualifying files exist
        // beyond cap.
        for i in 0..10 {
            let path = dir.path().join(format!("file{i}.go"));
            std::fs::write(&path, "package main\nfunc f() { x := 1 }\n").unwrap();
        }

        let input = DataflowInput {
            root: dir.path().to_string_lossy().into_owned(),
            language: "go".to_string(),
            max_results: 1,
            max_files: Some(3),
            file_glob: None,
            exclude_glob: None,
        };

        let cache = DataflowCache::new();
        let result = analyze_directory(input, &cache).unwrap();
        // The early-break should fire at or before 3 files (the cap).
        assert!(
            result.files_analyzed <= 3,
            "early-break should fire by cap=3, got {}",
            result.files_analyzed
        );
        assert!(
            result.files_truncated,
            "files_truncated must be true when early-break fires at cap with more \
             qualifying files beyond cap; got files_analyzed={}",
            result.files_analyzed
        );
    }

    /// Verifies that max_files=None disables the cap (all files walked).
    #[test]
    fn test_analyze_directory_no_cap() {
        let dir = tempdir().unwrap();
        for i in 0..5 {
            let path = dir.path().join(format!("file{i}.ts"));
            std::fs::write(&path, b"const x = 1;").unwrap();
        }

        let input = DataflowInput {
            root: dir.path().to_string_lossy().into_owned(),
            language: "typescript".to_string(),
            max_results: 100,
            max_files: None,
            file_glob: None,
            exclude_glob: None,
        };

        let cache = DataflowCache::new();
        let result = analyze_directory(input, &cache).unwrap();
        assert_eq!(result.files_analyzed, 5);
    }

    /// Verifies that .svelte files are NOT silently skipped — files_analyzed >= 1.
    #[test]
    fn test_analyze_svelte_not_skipped() {
        let dir = tempdir().unwrap();
        let svelte_src = br#"<script lang="ts">
function leaks() {
    let x = secret();
    return x;
}
</script>
<div>{x}</div>"#;
        let path = dir.path().join("component.svelte");
        std::fs::write(&path, svelte_src).unwrap();

        let input = DataflowInput {
            root: dir.path().to_string_lossy().into_owned(),
            language: "svelte".to_string(),
            max_results: 100,
            max_files: None,
            file_glob: None,
            exclude_glob: None,
        };

        let cache = DataflowCache::new();
        let result = analyze_directory(input, &cache).unwrap();
        assert!(
            result.files_analyzed >= 1,
            "svelte file should not be skipped; files_analyzed={}",
            result.files_analyzed
        );
    }

    /// Regression test for the cap-counting divergence between fingerprint and
    /// analysis. An unreadable middle file must still count toward the max_files
    /// cap so the shared filtered walk cuts both callers at the same file.
    #[cfg(unix)]
    #[test]
    fn test_filtered_walk_counts_read_failures_toward_cap() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempdir().unwrap();
        let f1 = dir.path().join("file1.ts");
        let f2 = dir.path().join("file2.ts");
        let f3 = dir.path().join("file3.ts");
        std::fs::write(&f1, b"const x = 1;").unwrap();
        std::fs::write(&f2, b"const y = 2;").unwrap();
        std::fs::write(&f3, b"const z = 3;").unwrap();

        std::fs::set_permissions(&f2, std::fs::Permissions::from_mode(0o000)).unwrap();

        // If reading the file still succeeds, the test is running in an
        // environment (e.g. as root) where permissions cannot be dropped.
        if std::fs::read(&f2).is_ok() {
            std::fs::set_permissions(&f2, std::fs::Permissions::from_mode(0o644)).unwrap();
            return;
        }

        let lang_cfg = get_language("typescript").unwrap();
        let root = dir.path();
        let mut walk = filtered_walk(
            root,
            Some(lang_cfg.extensions),
            None,
            None,
            WalkBudget {
                max_files: Some(2),
                max_file_bytes: None,
            },
        );
        let paths: Vec<_> = walk.by_ref().map(|(_, rel, _)| rel).collect();
        let truncated = walk.truncated();
        assert_eq!(paths, vec!["file1.ts", "file2.ts"]);
        assert!(
            truncated,
            "shared walk should truncate at the cap after file2"
        );

        let input = DataflowInput {
            root: root.to_string_lossy().into_owned(),
            language: "typescript".to_string(),
            max_results: 100,
            max_files: Some(2),
            file_glob: None,
            exclude_glob: None,
        };
        let cache = DataflowCache::new();
        let result = analyze_directory(input, &cache).unwrap();
        assert_eq!(
            result.files_analyzed, 1,
            "only file1 should be analyzed; file2 is unreadable and consumes the second cap slot"
        );
        assert!(
            result.files_truncated,
            "analysis should be truncated at the cap after file2"
        );

        std::fs::set_permissions(&f2, std::fs::Permissions::from_mode(0o644)).unwrap();
    }

    /// Verifies the cache hit contract: first call is a miss + one analysis,
    /// second call on the same repo is a hit + zero additional analyses.
    #[test]
    fn test_dataflow_cache_hit_contract() {
        let dir = tempdir().unwrap();
        for i in 0..3 {
            let path = dir.path().join(format!("file{i}.ts"));
            std::fs::write(&path, b"const x = 1;").unwrap();
        }

        let input = DataflowInput {
            root: dir.path().to_string_lossy().into_owned(),
            language: "typescript".to_string(),
            max_results: 100,
            max_files: None,
            file_glob: None,
            exclude_glob: None,
        };

        let cache = DataflowCache::with_capacity(64 * 1024 * 1024);

        let r1 = analyze_directory(input.clone(), &cache).unwrap();
        let (h1, m1, a1) = cache.stats();
        assert_eq!(m1, 1, "first call should be a miss");
        assert_eq!(a1, 1, "first call should run one analysis");
        assert_eq!(h1, 0, "first call should have no hits");

        let r2 = analyze_directory(input, &cache).unwrap();
        let (h2, m2, a2) = cache.stats();
        assert_eq!(h2, 1, "second call should be a hit");
        assert_eq!(m2, 1, "second call should have no additional misses");
        assert_eq!(a2, 1, "second call should run no additional analyses");
        assert!(
            r2.duration_ms < 100,
            "hit path should report a small duration_ms, got {}",
            r2.duration_ms
        );

        let mut r1 = r1;
        r1.duration_ms = 0;
        r1.is_hit = false;
        let mut r2 = r2;
        r2.duration_ms = 0;
        r2.is_hit = false;
        assert_eq!(
            serde_json::to_value(&r1).unwrap(),
            serde_json::to_value(&r2).unwrap(),
            "warm result must equal cold result (modulo is_hit + duration_ms)"
        );
    }

    /// Verifies the `is_hit` observability signal (#48): a first/fresh call
    /// reports `is_hit == false` (miss), and a second call on the same repo
    /// reports `is_hit == true` (cache hit). Reverting the `is_hit` wiring
    /// (always false) REDS this test: the second-call assertion fails.
    #[test]
    fn test_dataflow_response_is_hit_signal() {
        let dir = tempdir().unwrap();
        for i in 0..3 {
            let path = dir.path().join(format!("file{i}.ts"));
            std::fs::write(&path, b"const x = 1;").unwrap();
        }

        let input = DataflowInput {
            root: dir.path().to_string_lossy().into_owned(),
            language: "typescript".to_string(),
            max_results: 100,
            max_files: None,
            file_glob: None,
            exclude_glob: None,
        };

        let cache = DataflowCache::with_capacity(64 * 1024 * 1024);

        let r1 = analyze_directory(input.clone(), &cache).unwrap();
        assert!(
            !r1.is_hit,
            "first call (miss) must report is_hit=false, got {}",
            r1.is_hit
        );

        let r2 = analyze_directory(input, &cache).unwrap();
        assert!(
            r2.is_hit,
            "second call (hit) must report is_hit=true, got {}",
            r2.is_hit
        );
    }

    /// Verifies cache invalidation: modifying a file changes the aggregate
    /// fingerprint and causes a re-analysis.
    #[test]
    fn test_dataflow_cache_invalidation() {
        let dir = tempdir().unwrap();
        for i in 0..3 {
            let path = dir.path().join(format!("file{i}.ts"));
            std::fs::write(&path, b"const x = 1;").unwrap();
        }

        let input = DataflowInput {
            root: dir.path().to_string_lossy().into_owned(),
            language: "typescript".to_string(),
            max_results: 100,
            max_files: None,
            file_glob: None,
            exclude_glob: None,
        };

        let cache = DataflowCache::with_capacity(64 * 1024 * 1024);

        let r1 = analyze_directory(input.clone(), &cache).unwrap();
        let (_h1, m1, a1) = cache.stats();
        assert_eq!(m1, 1, "first call should be a miss");
        assert_eq!(a1, 1);

        let r2 = analyze_directory(input.clone(), &cache).unwrap();
        let (h2, m2, a2) = cache.stats();
        assert_eq!(h2, 1, "second call should be a hit");
        assert_eq!(m2, 1);
        assert_eq!(a2, 1);

        let mut r1 = r1;
        r1.duration_ms = 0;
        r1.is_hit = false;
        let mut r2 = r2;
        r2.duration_ms = 0;
        r2.is_hit = false;
        assert_eq!(
            serde_json::to_value(&r1).unwrap(),
            serde_json::to_value(&r2).unwrap()
        );

        // Append a byte to one file, changing mtime + len.
        let a_path = dir.path().join("file0.ts");
        let mut content = std::fs::read_to_string(&a_path).unwrap();
        content.push_str("\nconst y = 2;\n");
        std::fs::write(&a_path, content).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(10));

        let r3 = analyze_directory(input, &cache).unwrap();
        let (h3, m3, a3) = cache.stats();
        assert_eq!(m3, 2, "modified file should be a miss");
        assert_eq!(h3, 1, "previous calls should still be hits");
        assert_eq!(a3, 2, "modified file should trigger re-analysis");

        let mut r3 = r3;
        r3.duration_ms = 0;
        r3.is_hit = false;
        assert_ne!(
            serde_json::to_value(&r2).unwrap(),
            serde_json::to_value(&r3).unwrap(),
            "modified repo should produce a different result"
        );
    }

    /// Verifies that a cached response is byte-identical to the uncached one.
    #[test]
    fn test_dataflow_cache_result_equivalence() {
        let dir = tempdir().unwrap();
        for i in 0..3 {
            let path = dir.path().join(format!("file{i}.ts"));
            std::fs::write(&path, b"const x = 1;").unwrap();
        }

        let input = DataflowInput {
            root: dir.path().to_string_lossy().into_owned(),
            language: "typescript".to_string(),
            max_results: 100,
            max_files: None,
            file_glob: None,
            exclude_glob: None,
        };

        let cache = DataflowCache::with_capacity(64 * 1024 * 1024);

        let cold = analyze_directory(input.clone(), &DataflowCache::new()).unwrap();
        let warm1 = analyze_directory(input.clone(), &cache).unwrap();
        let warm2 = analyze_directory(input, &cache).unwrap();

        let mut cold = cold;
        cold.duration_ms = 0;
        cold.is_hit = false;
        let mut warm1 = warm1;
        warm1.duration_ms = 0;
        warm1.is_hit = false;
        let mut warm2 = warm2;
        warm2.duration_ms = 0;
        warm2.is_hit = false;
        assert_eq!(
            serde_json::to_value(&cold).unwrap(),
            serde_json::to_value(&warm1).unwrap(),
            "first warm result must equal cold result"
        );
        assert_eq!(
            serde_json::to_value(&warm1).unwrap(),
            serde_json::to_value(&warm2).unwrap(),
            "second warm result must equal the cached one"
        );

        let (hits, misses, analyses) = cache.stats();
        assert_eq!(misses, 1, "shared cache should have exactly one miss");
        assert_eq!(hits, 1, "second shared-cache call should be a hit");
        assert_eq!(analyses, 1, "only one analysis should run");
    }

    /// Parity with the scope-cache alias test: `go` and `golang` are the same
    /// grammar, so the dataflow cache key must normalize to the canonical id
    /// and share one entry — no duplicate analysis, no double memory.
    #[test]
    fn test_dataflow_cache_alias_key() {
        let dir = tempdir().unwrap();
        for i in 0..3 {
            let path = dir.path().join(format!("file{i}.go"));
            std::fs::write(&path, "package main\n\nfunc F() {}\n").unwrap();
        }

        let root = dir.path().to_string_lossy().into_owned();
        let input = DataflowInput {
            root: root.clone(),
            language: "go".to_string(),
            max_results: 100,
            max_files: None,
            file_glob: None,
            exclude_glob: None,
        };

        let cache = DataflowCache::with_capacity(64 * 1024 * 1024);

        let _ = analyze_directory(input.clone(), &cache).unwrap();
        let (_, m1, a1) = cache.stats();
        assert_eq!(m1, 1, "first call with canonical 'go' should be a miss");
        assert_eq!(a1, 1, "first call should run one analysis");

        let alias_input = DataflowInput {
            language: "golang".to_string(),
            ..input
        };
        let _ = analyze_directory(alias_input, &cache).unwrap();
        let (h2, m2, a2) = cache.stats();
        assert_eq!(m2, 1, "alias 'golang' should not create an additional miss");
        assert_eq!(h2, 1, "alias 'golang' should hit the canonical 'go' entry");
        assert_eq!(a2, 1, "alias 'golang' should not trigger a second analysis");
    }
}
