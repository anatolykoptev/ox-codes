use ox_dataflow::{Finding, FindingKind, analysis, scope_walker};

fn analyze_source(source: &str, lang: &str, file: &str) -> Vec<Finding> {
    let chain = scope_walker::walk_file(source.as_bytes(), lang).unwrap();
    analysis::analyze(&chain, file)
}

fn has(findings: &[Finding], var: &str, kind: &FindingKind) -> bool {
    findings
        .iter()
        .any(|f| f.variable == var && f.kind == *kind)
}

// --- Go tests ---

#[test]
fn go_dead_store() {
    let src = "package main\nimport \"fmt\"\nfunc foo() {\n\tx := 1\n\tx = 2\n\tfmt.Println(x)\n}";
    let f = analyze_source(src, "go", "test.go");
    assert!(
        has(&f, "x", &FindingKind::DeadStore),
        "x := 1 should be dead store, got: {f:?}"
    );
}

#[test]
fn go_unused_variable() {
    let src = "package main\nimport \"fmt\"\nfunc foo() {\n\tx := 1\n\ty := 2\n\tfmt.Println(y)\n}";
    let f = analyze_source(src, "go", "test.go");
    assert!(
        has(&f, "x", &FindingKind::DeadStore),
        "x should be dead store, got: {f:?}"
    );
    assert!(!has(&f, "y", &FindingKind::UnusedVariable), "y is used");
    assert!(!has(&f, "y", &FindingKind::DeadStore), "y is used");
}

#[test]
fn go_underscore_skip() {
    let src = "package main\nfunc foo() {\n\t_ = getValue()\n\t_unused := 1\n}";
    let f = analyze_source(src, "go", "test.go");
    let bad: Vec<_> = f
        .iter()
        .filter(|f| {
            f.variable.starts_with('_')
                && (f.kind == FindingKind::DeadStore || f.kind == FindingKind::UnusedVariable)
        })
        .collect();
    assert!(
        bad.is_empty(),
        "_ and _unused should be skipped, got: {bad:?}"
    );
}

#[test]
fn go_const_values() {
    let src = "package main\nfunc foo() {\n\tx := 42\n\ty := \"hello\"\n\tz := true\n}";
    let f = analyze_source(src, "go", "test.go");
    // All have constant values
    for var in ["x", "y", "z"] {
        assert!(
            has(&f, var, &FindingKind::ConstantValue),
            "{var} should have const value"
        );
        assert!(
            has(&f, var, &FindingKind::DeadStore),
            "{var} should be dead store"
        );
    }
}

// --- Python tests ---

#[test]
fn python_dead_store() {
    let src = "def foo():\n    x = 1\n    x = 2\n    print(x)\n";
    let f = analyze_source(src, "python", "test.py");
    assert!(
        has(&f, "x", &FindingKind::DeadStore),
        "x = 1 should be dead store, got: {f:?}"
    );
}

#[test]
fn python_unused_variable() {
    let src = "def foo():\n    x = 1\n    y = 2\n    return y\n";
    let f = analyze_source(src, "python", "test.py");
    assert!(
        has(&f, "x", &FindingKind::DeadStore),
        "x should be dead store, got: {f:?}"
    );
    assert!(!has(&f, "y", &FindingKind::UnusedVariable), "y is used");
}

// --- Edge cases ---

#[test]
fn go_empty_function() {
    let src = "package main\nfunc foo() {}";
    let f = analyze_source(src, "go", "test.go");
    let warnings: Vec<_> = f
        .iter()
        .filter(|f| f.kind == FindingKind::DeadStore || f.kind == FindingKind::UnusedVariable)
        .collect();
    assert!(
        warnings.is_empty(),
        "empty function should have no findings, got: {warnings:?}"
    );
}

#[test]
fn go_multiple_functions() {
    let src = "package main\nimport \"fmt\"\nfunc foo() {\n\tx := 1\n\tfmt.Println(x)\n}\nfunc bar() {\n\ty := 2\n}";
    let f = analyze_source(src, "go", "test.go");
    // x in foo() is used
    assert!(!has(&f, "x", &FindingKind::DeadStore), "x in foo() is used");
    assert!(
        !has(&f, "x", &FindingKind::UnusedVariable),
        "x in foo() is used"
    );
    // y in bar() is unused
    assert!(
        has(&f, "y", &FindingKind::DeadStore),
        "y in bar() should be dead store, got: {f:?}"
    );
}

// --- Go declaration binding: one binding per declared variable ---

/// (variable, 1-based line) of every "never read" finding, through the same
/// two calls the `/dataflow/analyze` handler makes.
fn go_unread(src: &str) -> Vec<(String, usize)> {
    let chain = scope_walker::walk_file_with_ext(src.as_bytes(), "go", "go").unwrap();
    let mut unread: Vec<_> = analysis::analyze(&chain, "client.go")
        .into_iter()
        .filter(|f| matches!(f.kind, FindingKind::UnusedVariable | FindingKind::DeadStore))
        .map(|f| (f.variable, f.span.start_line))
        .collect();
    unread.sort();
    unread
}

fn unread_at(expected: &[(&str, usize)]) -> Vec<(String, usize)> {
    expected.iter().map(|(v, l)| (v.to_string(), *l)).collect()
}

#[test]
fn go_explicit_var_declarations_report_only_unread() {
    let src = r#"package eval

var transientStatuses = map[int]bool{429: true}

var orphanPackageVar map[int]bool

func isTransient(key int) bool {
	return transientStatuses[key]
}

func probe(data []byte) string {
	var sp statusProbe
	var orphanLocal statusProbe
	if xml.Unmarshal(data, &sp) != nil {
		return ""
	}
	return sp.Status
}

func first(r io.Reader) string {
	var parsed Response
	json.NewDecoder(r).Decode(&parsed)
	return parsed.Content
}

func second(r io.Reader) string {
	var parsed Response
	json.NewDecoder(r).Decode(&parsed)
	return parsed.Content
}

func third() {
	var parsed Response
}

func join() string {
	var sb strings.Builder
	sb.WriteString("x")
	return sb.String()
}
"#;
    assert_eq!(
        go_unread(src),
        unread_at(&[("orphanLocal", 13), ("parsed", 33)])
    );
}

#[test]
fn go_grouped_and_multi_name_vars_bind_once() {
    let src = r#"package p

var (
	limit  int
	orphan int
)

func f() int {
	var a, b, c = 1, 2, 3
	x, y := 4, 5
	return a + b + x + limit
}
"#;
    assert_eq!(go_unread(src), unread_at(&[("c", 9), ("y", 10)]));

    // Each name keeps its own value, not its neighbour's.
    let chain = scope_walker::walk_file(src.as_bytes(), "go").unwrap();
    let constants: Vec<_> = analysis::const_values(&chain, "p.go")
        .into_iter()
        .map(|f| f.message)
        .collect();
    assert_eq!(constants.len(), 5, "got: {constants:?}");
    assert!(
        constants.contains(&"variable `b` has constant value: Int(2)".to_string()),
        "got: {constants:?}"
    );
}

#[test]
fn go_package_var_declared_below_its_reader() {
    let src = r#"package p

func f(key int) bool {
	return statuses[key]
}

func g() int {
	shadowed := 1
	return shadowed
}

var statuses map[int]bool

var shadowed int
"#;
    // The local in g() must not count as a read of the package variable.
    assert!(go_unread(src).is_empty());
    let chain = scope_walker::walk_file(src.as_bytes(), "go").unwrap();
    let package = chain
        .scopes
        .iter()
        .find(|s| s.kind == ox_dataflow::types::ScopeKind::Module)
        .unwrap();
    let is_read = |name: &str| {
        package
            .vars
            .iter()
            .find(|v| v.name == name)
            .unwrap()
            .is_read()
    };
    assert!(is_read("statuses"));
    assert!(!is_read("shadowed"));
}

#[test]
fn go_closure_locals_bind_only_in_the_closure() {
    let src = r#"package p

func f() int {
	var v int
	var run = func() int {
		var v int
		var unread int
		return v
	}
	return run()
}
"#;
    // The closure reads its own `v`; the outer one stays unread.
    assert_eq!(go_unread(src), unread_at(&[("unread", 7), ("v", 4)]));
}

// --- Svelte template edge extraction tests ---

fn var_has_use(src: &str, lang: &str, name: &str) -> bool {
    let chain = ox_dataflow::scope_walker::walk_file(src.as_bytes(), lang).unwrap();
    chain
        .scopes
        .iter()
        .any(|s| s.vars.iter().any(|v| v.name == name && !v.uses.is_empty()))
}

/// on:click={handler} — handler should be referenced in template scope.
#[test]
fn svelte_on_click_handler_resolved() {
    let src = "<script>\nfunction handleClick() {}\n</script>\n<button on:click={handleClick}>click me</button>";
    assert!(
        var_has_use(src, "svelte", "handleClick"),
        "handleClick should be referenced via on:click template directive"
    );
}

/// use:drag (no expression) — action name itself is the reference.
#[test]
fn svelte_use_action_resolved() {
    let src =
        "<script>\nfunction drag(node) { return {}; }\n</script>\n<div use:drag>draggable</div>";
    assert!(
        var_has_use(src, "svelte", "drag"),
        "drag should be referenced via use:drag directive"
    );
}

/// {compute()} template expression — compute should be referenced.
#[test]
fn svelte_template_expression_resolved() {
    let src = "<script>\nfunction compute() { return 1; }\n</script>\n<p>{compute()}</p>";
    assert!(
        var_has_use(src, "svelte", "compute"),
        "{{compute()}} should be referenced via template expression"
    );
}

/// {#each items as item} — items should be referenced as the iterable.
#[test]
fn svelte_each_iter_resolved() {
    let src = "<script>\nlet items = [1, 2, 3];\n</script>\n{#each items as item}\n  <p>{item}</p>\n{/each}";
    assert!(
        var_has_use(src, "svelte", "items"),
        "items should be referenced in each iterable expression"
    );
}

#[test]
fn go_reads_before_writes_and_conditional_updates() {
    let src = r#"package p
func f(cond bool) int {
    var n int
    n = value()
    x := 1
    x = x + n
    y := 2
    y += x
    w := output()
    if cond { w = other() }
    use(w)
    var ctx, cancel Token
    if cond { ctx, cancel = pair() } else { ctx, cancel = fallback() }
    use(ctx, cancel)
    z := 3
    z = 4
    return z + y
}
"#;
    assert_eq!(go_unread(src), unread_at(&[("z", 15)]));
}

#[test]
fn go_block_and_closure_shadowing() {
    let src = r#"package p
func f() int {
    outer := 1
    { outer := 2; use(outer) }
    shadowed := 3
    { shadowed := 4; use(shadowed) }
    var visible int
    func(visible int) { use(visible) }(0)
    var hidden int
    func(hidden int) { use(hidden) }(0)
    return outer + visible
}
"#;
    assert_eq!(go_unread(src), unread_at(&[("hidden", 9), ("shadowed", 5)]));
}

#[test]
fn go_package_uses_need_more_than_one_file() {
    let src = "package p\nvar Exported = 1\nvar internal int\nfunc write() { internal = 2 }\n";
    assert!(go_unread(src).is_empty());
}

#[test]
fn go_loop_updates_and_nested_parameters() {
    let src = r#"package p
func f(xs []int) func() int {
    prev := first()
    for _, v := range xs { use(prev); prev = v }
    var assigned int
    assigned = value()
    return func() int {
        apply(func(prev int) { use(prev) })
        return prev
    }
}
"#;
    assert_eq!(go_unread(src), unread_at(&[("assigned", 5)]));
}

#[test]
fn go_nonconstant_overwrite() {
    let src = "package p\nfunc f() int {\n x := first()\n x = second()\n return x\n}\n";
    let chain = scope_walker::walk_file(src.as_bytes(), "go").unwrap();
    let findings = analysis::analyze(&chain, "input.go");
    assert_eq!(findings.len(), 1);
    assert!(matches!(findings[0].kind, FindingKind::DeadStore));
    assert_eq!(
        (findings[0].variable.as_str(), findings[0].span.start_line),
        ("x", 3)
    );
}

#[test]
fn go_captured_overwrite_is_seen_by_the_closure() {
    let src = "package p\nfunc f() int {\n x := first()\n get := func() int { return x }\n x = second()\n return get()\n}\n";
    assert!(go_unread(src).is_empty());
}

#[test]
fn go_for_update_is_not_a_new_unread_store() {
    let src = "package p\nfunc f() { for i := 0; i < 5; i = i+1 {} }\n";
    assert!(go_unread(src).is_empty());
}

#[test]
fn go_package_binding_does_not_depend_on_filename() {
    let chain = scope_walker::walk_file(b"package p\nvar shared = 1\n", "go").unwrap();
    assert!(
        !analysis::analyze(&chain, "stdin")
            .iter()
            .any(|f| { matches!(f.kind, FindingKind::UnusedVariable | FindingKind::DeadStore) })
    );
}
