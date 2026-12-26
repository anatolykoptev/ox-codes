//! Positive evidence that a Python module variable is read from another file.
//!
//! Works on already parsed trees. A read is reported only when its import, its
//! lexical scope and the variable's final binding all resolve to one answer;
//! anything ambiguous yields no evidence, which never means "unused".

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use tree_sitter::Node;

/// Longest chain of `from x import NAME` re-exports that is followed.
const MAX_REEXPORTS: usize = 8;

/// The first read of one variable binding in one other file.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Read {
    pub name: String,
    /// File and 1-based line of the variable's binding.
    pub file: String,
    pub line: usize,
    pub start_byte: usize,
    /// File and 1-based line of the read.
    pub reader_file: String,
    pub reader_line: usize,
}

/// Accumulates per-file facts; the order of `collect` calls does not matter.
#[derive(Debug, Default)]
pub struct PythonReads {
    files: BTreeMap<String, Module>,
}

#[derive(Debug, Default)]
struct Module {
    /// Parse errors or a star import: missing names prove nothing.
    opaque: bool,
    exports: HashMap<String, Kind>,
    reads: BTreeMap<Candidate, usize>,
    stores: BTreeSet<Candidate>,
}

/// A slash-separated module path without its `.py` suffix.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum ModRef {
    /// Relative import, already anchored at the repository root.
    Repo(String),
    /// Absolute import, anchored once all files are known.
    Abs(String),
}

impl ModRef {
    fn join(&self, name: &str) -> Self {
        match self {
            Self::Repo(p) => Self::Repo(join(p, name)),
            Self::Abs(p) => Self::Abs(join(p, name)),
        }
    }
}

/// What an import statement binds a local name to.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum Target {
    /// `import a.b as m`
    Module(String),
    /// `import a.b`, which binds `a`
    Dotted(String),
    /// `from m import name`
    Member(ModRef, String),
}

#[derive(Debug, Clone)]
enum Kind {
    Var(usize, usize),
    Import(Target),
    Other,
}

/// `name` read from `module`. The last `attr_steps` path segments were reached
/// through package attributes, which the package may have rebound.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct Candidate {
    module: ModRef,
    attr_steps: usize,
    name: String,
}

impl PythonReads {
    /// Records the bindings and import-backed reads of one `.py` file.
    pub fn collect(&mut self, file: &str, root: Node<'_>, src: &[u8]) {
        if !file.ends_with(".py") {
            return;
        }
        let module = if root.has_error() {
            Module {
                opaque: true,
                ..Module::default()
            }
        } else {
            let mut walker = Walker::new(file, src);
            walker.run(root);
            walker.into_module()
        };
        self.files.insert(file.to_owned(), module);
    }

    /// Resolves everything collected, sorted and with one entry per binding
    /// and reader file.
    pub fn finish(self) -> Vec<Read> {
        let mut found = BTreeMap::new();
        for (reader, module) in &self.files {
            // Aliases and relative imports can identify the same module.
            let stores: BTreeSet<_> = module
                .stores
                .iter()
                .filter_map(|candidate| self.attribute_key(candidate, reader))
                .collect();
            for (candidate, &reader_line) in &module.reads {
                let Some(key) = self.attribute_key(candidate, reader) else {
                    continue;
                };
                let Some(binding) = self.resolve(key, &stores) else {
                    continue;
                };
                if &binding.0 == reader {
                    continue;
                }
                found
                    .entry((binding, reader.clone()))
                    .and_modify(|l: &mut usize| *l = (*l).min(reader_line))
                    .or_insert(reader_line);
            }
        }
        found
            .into_iter()
            .map(
                |(((file, line, start_byte, name), reader_file), reader_line)| Read {
                    name,
                    file,
                    line,
                    start_byte,
                    reader_file,
                    reader_line,
                },
            )
            .collect()
    }

    // A write replaces the immediate module attribute, not its re-export source.
    fn attribute_key(&self, candidate: &Candidate, reader: &str) -> Option<(String, String)> {
        let path = self.locate(&candidate.module, reader)?;
        let mut step = path.as_str();
        for _ in 0..candidate.attr_steps {
            let (package, child) = step.rsplit_once('/').unwrap_or(("", step));
            if !self.is_submodule_attr(package, child) {
                return None;
            }
            step = package;
        }
        Some((path, candidate.name.clone()))
    }

    fn resolve(
        &self,
        mut key: (String, String),
        stores: &BTreeSet<(String, String)>,
    ) -> Option<(String, usize, usize, String)> {
        for _ in 0..MAX_REEXPORTS {
            // Any overwritten link makes this path unreliable. A different
            // alias may still reach the original through an independent path.
            if stores.contains(&key) {
                return None;
            }
            let (path, name) = key;
            let file = self.module_file(&path)?;
            match self.files.get(&file)?.exports.get(&name)? {
                // A submodule of the same name may replace the variable.
                Kind::Var(..) if self.module_exists(&join(&path, &name)) => return None,
                Kind::Var(line, byte) => return Some((file, *line, *byte, name)),
                Kind::Import(Target::Member(module, original)) => {
                    key = (self.locate(module, &file)?, original.clone());
                }
                _ => return None,
            }
        }
        None
    }

    /// Whether `package.child` still denotes the submodule `package/child`.
    fn is_submodule_attr(&self, package: &str, child: &str) -> bool {
        let init = join(package, "__init__.py");
        let Some(module) = self.files.get(&init) else {
            return true;
        };
        if module.opaque {
            return false;
        }
        let bound = match module.exports.get(child) {
            None => return true,
            Some(Kind::Import(Target::Module(path))) => ModRef::Abs(path.clone()),
            Some(Kind::Import(Target::Member(module, name))) => module.join(name),
            Some(_) => return false,
        };
        self.locate(&bound, &init) == Some(join(package, child))
    }

    /// Anchors a module path; `None` unless exactly one root contains it.
    fn locate(&self, module: &ModRef, importer: &str) -> Option<String> {
        let path = match module {
            ModRef::Repo(path) => return self.module_file(path).map(|_| path.clone()),
            ModRef::Abs(path) => path,
        };
        let mut roots = BTreeSet::from([""]);
        roots.extend(self.package_root(importer));
        let mut hits = roots
            .into_iter()
            .map(|root| join(root, path))
            .filter(|p| self.module_exists(p));
        let hit = hits.next()?;
        (hits.next().is_none() && self.module_file(&hit).is_some()).then_some(hit)
    }

    /// Directory holding the importer's outermost package, if it is in one.
    fn package_root<'a>(&self, importer: &'a str) -> Option<&'a str> {
        let mut dir = parent(importer);
        if !self.files.contains_key(&join(dir, "__init__.py")) {
            return None;
        }
        while !dir.is_empty() && self.files.contains_key(&join(dir, "__init__.py")) {
            dir = parent(dir);
        }
        Some(dir)
    }

    fn module_exists(&self, path: &str) -> bool {
        self.files.contains_key(&join(path, "__init__.py"))
            || self.files.contains_key(&format!("{path}.py"))
    }

    /// The file behind a module path; `None` when missing or when a package
    /// and a plain module compete for it.
    fn module_file(&self, path: &str) -> Option<String> {
        let init = join(path, "__init__.py");
        let plain = format!("{path}.py");
        match (
            self.files.contains_key(&init),
            self.files.contains_key(&plain),
        ) {
            (true, false) => Some(init),
            (false, true) => Some(plain),
            _ => None,
        }
    }
}

fn join(base: &str, name: &str) -> String {
    match (base.is_empty(), name.is_empty()) {
        (true, _) => name.to_owned(),
        (_, true) => base.to_owned(),
        _ => format!("{base}/{name}"),
    }
}

fn parent(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(dir, _)| dir)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ScopeKind {
    /// Module, function or lambda.
    Function,
    Class,
    /// Comprehension or type parameters: enclosing class names stay visible.
    Inline,
}

struct Binding {
    pos: usize,
    conditional: bool,
    kind: Kind,
}

struct Scope {
    parent: Option<usize>,
    kind: ScopeKind,
    bindings: HashMap<String, Vec<Binding>>,
    globals: HashSet<String>,
}

/// `parts[0]` is a plain name, the rest are attributes, each with its line.
struct Access {
    scope: usize,
    pos: usize,
    parts: Vec<(String, usize)>,
    store: bool,
}

enum Work<'t> {
    Visit(Node<'t>, usize, bool),
    /// Assignment target; the last flag marks a plain variable assignment.
    Bind(Node<'t>, usize, bool, bool),
}

struct Walker<'s, 't> {
    file: &'s str,
    src: &'s [u8],
    scopes: Vec<Scope>,
    accesses: Vec<Access>,
    last_star: Option<usize>,
    stack: Vec<Work<'t>>,
}

fn children(node: Node<'_>) -> Vec<Node<'_>> {
    let mut cursor = node.walk();
    node.named_children(&mut cursor).collect()
}

fn line(node: Node<'_>) -> usize {
    node.start_position().row + 1
}

impl<'s, 't> Walker<'s, 't> {
    fn new(file: &'s str, src: &'s [u8]) -> Self {
        let mut walker = Self {
            file,
            src,
            scopes: Vec::new(),
            accesses: Vec::new(),
            last_star: None,
            stack: Vec::new(),
        };
        walker.scope(None, ScopeKind::Function);
        walker
    }

    /// Pre-order walk on an explicit stack, so nesting cannot overflow it.
    fn run(&mut self, root: Node<'t>) {
        self.stack.push(Work::Visit(root, 0, false));
        while let Some(work) = self.stack.pop() {
            match work {
                Work::Visit(node, scope, cond) => self.visit(node, scope, cond),
                Work::Bind(node, scope, cond, var) => self.bind_target(node, scope, cond, var),
            }
        }
    }

    fn text(&self, node: Node<'_>) -> String {
        node.utf8_text(self.src).unwrap_or_default().to_owned()
    }

    fn scope(&mut self, parent: Option<usize>, kind: ScopeKind) -> usize {
        self.scopes.push(Scope {
            parent,
            kind,
            bindings: HashMap::new(),
            globals: HashSet::new(),
        });
        self.scopes.len() - 1
    }

    fn bind(&mut self, scope: usize, name: String, pos: usize, conditional: bool, kind: Kind) {
        // A `global` write can run at any time, so it competes with every binding.
        let (scope, binding) = if scope != 0 && self.scopes[scope].globals.contains(&name) {
            let binding = Binding {
                pos: usize::MAX,
                conditional: true,
                kind: Kind::Other,
            };
            (0, binding)
        } else {
            let binding = Binding {
                pos,
                conditional,
                kind,
            };
            (scope, binding)
        };
        let bindings = &mut self.scopes[scope].bindings;
        bindings.entry(name).or_default().push(binding);
    }

    fn bind_other(&mut self, node: Node<'_>, scope: usize, cond: bool) {
        self.bind(scope, self.text(node), node.start_byte(), cond, Kind::Other);
    }

    fn visit_field(&mut self, node: Node<'t>, field: &str, scope: usize, cond: bool) {
        if let Some(child) = node.child_by_field_name(field) {
            self.stack.push(Work::Visit(child, scope, cond));
        }
    }

    fn visit_children(&mut self, node: Node<'t>, scope: usize, cond: bool) {
        let nodes = children(node).into_iter().rev();
        self.stack
            .extend(nodes.map(|n| Work::Visit(n, scope, cond)));
    }

    fn visit(&mut self, node: Node<'t>, scope: usize, cond: bool) {
        match node.kind() {
            "identifier" => self.accesses.push(Access {
                scope,
                pos: node.start_byte(),
                parts: vec![(self.text(node), line(node))],
                store: false,
            }),
            "attribute" => self.attribute(node, scope, cond, false),
            "import_statement" => self.import(node, scope, cond),
            "import_from_statement" => self.import_from(node, scope, cond),
            "future_import_statement" => {}
            "global_statement" => {
                for name in children(node) {
                    let name = self.text(name);
                    self.scopes[scope].globals.insert(name);
                }
            }
            "nonlocal_statement" => {
                // The owning function is not known yet: give up on all of them.
                for name in children(node) {
                    let mut current = Some(scope);
                    while let Some(s) = current.filter(|&s| s != 0) {
                        self.bind_other(name, s, true);
                        current = self.scopes[s].parent;
                    }
                }
            }
            "function_definition" | "lambda" => self.function(node, scope, cond),
            "class_definition" => {
                let outer = self.definition_scope(node, scope, cond);
                let inner = self.scope(Some(outer), ScopeKind::Class);
                self.visit_field(node, "body", inner, false);
                self.visit_field(node, "superclasses", outer, cond);
            }
            "list_comprehension"
            | "set_comprehension"
            | "dictionary_comprehension"
            | "generator_expression" => {
                let inner = self.scope(Some(scope), ScopeKind::Inline);
                self.visit_children(node, inner, cond);
            }
            "for_statement" | "for_in_clause" => self.visit_binding(node, "left", scope),
            "except_clause" | "except_group_clause" => self.visit_binding(node, "alias", scope),
            "assignment" => {
                let right = node.child_by_field_name("right");
                if let Some(left) = node.child_by_field_name("left") {
                    // A bare annotation assigns nothing, but makes a name local.
                    if right.is_some() || scope != 0 {
                        let var = right.is_some();
                        self.stack.push(Work::Bind(left, scope, cond, var));
                    }
                }
                self.visit_field(node, "right", scope, cond);
                self.visit_field(node, "type", scope, cond);
            }
            "augmented_assignment" => {
                if let Some(left) = node.child_by_field_name("left") {
                    self.stack.push(Work::Bind(left, scope, true, false));
                }
                self.visit_field(node, "right", scope, cond);
            }
            "named_expression" => {
                let mut owner = scope;
                while self.scopes[owner].kind == ScopeKind::Inline {
                    owner = self.scopes[owner].parent.unwrap_or(0);
                }
                if let Some(name) = node.child_by_field_name("name") {
                    self.bind_other(name, owner, true);
                }
                self.visit_field(node, "value", scope, cond);
            }
            "as_pattern_target" | "delete_statement" => {
                let nodes = children(node).into_iter();
                self.stack
                    .extend(nodes.map(|n| Work::Bind(n, scope, cond, false)));
            }
            "keyword_argument" => self.visit_field(node, "value", scope, cond),
            "case_pattern" | "type_alias_statement" => self.bind_identifiers(node, scope),
            kind => {
                let branches = matches!(
                    kind,
                    "if_statement"
                        | "while_statement"
                        | "try_statement"
                        | "with_statement"
                        | "match_statement"
                );
                self.visit_children(node, scope, cond || branches);
            }
        }
    }

    /// Visits a conditional construct whose `field` child is a binding target.
    fn visit_binding(&mut self, node: Node<'t>, field: &str, scope: usize) {
        let target = node.child_by_field_name(field);
        for child in children(node).into_iter().rev() {
            // `except E as e` may parse as an `as_pattern`, which binds itself.
            self.stack
                .push(if Some(child) == target && child.kind() != "as_pattern" {
                    Work::Bind(child, scope, true, false)
                } else {
                    Work::Visit(child, scope, true)
                });
        }
    }

    /// Binds every name in a match pattern or type alias. Dotted values and
    /// class names are not captures; binding too much only loses evidence.
    fn bind_identifiers(&mut self, node: Node<'_>, scope: usize) {
        let mut stack = vec![node];
        while let Some(node) = stack.pop() {
            let nested = children(node);
            match node.kind() {
                "identifier" => self.bind_other(node, scope, true),
                "dotted_name" if nested.len() > 1 => {}
                "class_pattern" => {
                    stack.extend(nested.into_iter().filter(|n| n.kind() != "dotted_name"));
                }
                _ => stack.extend(nested),
            }
        }
    }

    /// Binds a definition's name and returns the scope of its header, which
    /// is separate when the definition has type parameters.
    fn definition_scope(&mut self, node: Node<'t>, scope: usize, cond: bool) -> usize {
        if let Some(name) = node.child_by_field_name("name") {
            self.bind_other(name, scope, cond);
        }
        let Some(params) = node.child_by_field_name("type_parameters") else {
            return scope;
        };
        let outer = self.scope(Some(scope), ScopeKind::Inline);
        self.bind_identifiers(params, outer);
        outer
    }

    fn function(&mut self, node: Node<'t>, scope: usize, cond: bool) {
        let outer = self.definition_scope(node, scope, cond);
        let inner = self.scope(Some(outer), ScopeKind::Function);
        self.visit_field(node, "body", inner, false);
        // Annotations and defaults are evaluated outside the function.
        self.visit_field(node, "return_type", outer, cond);
        let Some(params) = node.child_by_field_name("parameters") else {
            return;
        };
        for param in children(params) {
            let outside = [
                param.child_by_field_name("type"),
                param.child_by_field_name("value"),
            ];
            if !param.kind().starts_with("typed_") && param.kind() != "default_parameter" {
                self.stack.push(Work::Bind(param, inner, false, false));
                continue;
            }
            for child in children(param) {
                self.stack.push(if outside.contains(&Some(child)) {
                    Work::Visit(child, outer, cond)
                } else {
                    Work::Bind(child, inner, false, false)
                });
            }
        }
    }

    fn bind_target(&mut self, node: Node<'t>, scope: usize, cond: bool, var: bool) {
        match node.kind() {
            "identifier" => {
                let kind = if var {
                    Kind::Var(line(node), node.start_byte())
                } else {
                    Kind::Other
                };
                self.bind(scope, self.text(node), node.start_byte(), cond, kind);
            }
            "attribute" => self.attribute(node, scope, cond, true),
            "pattern_list"
            | "tuple_pattern"
            | "list_pattern"
            | "list_splat_pattern"
            | "dictionary_splat_pattern"
            | "expression_list"
            | "tuple"
            | "list"
            | "list_splat"
            | "parenthesized_expression" => {
                let nodes = children(node).into_iter();
                self.stack
                    .extend(nodes.map(|n| Work::Bind(n, scope, cond, var)));
            }
            // `x[i] = v` loads `x`.
            _ => self.stack.push(Work::Visit(node, scope, cond)),
        }
    }

    fn attribute(&mut self, node: Node<'t>, scope: usize, cond: bool, store: bool) {
        let mut parts = Vec::new();
        let mut base = node;
        while base.kind() == "attribute" {
            let (Some(object), Some(name)) = (
                base.child_by_field_name("object"),
                base.child_by_field_name("attribute"),
            ) else {
                return;
            };
            parts.push((self.text(name), line(name)));
            base = object;
        }
        if base.kind() != "identifier" {
            self.stack.push(Work::Visit(base, scope, cond));
            return;
        }
        parts.push((self.text(base), line(base)));
        parts.reverse();
        let pos = node.start_byte();
        if store {
            // Everything before the stored attribute is still loaded.
            self.accesses.push(Access {
                scope,
                pos,
                parts: parts[..parts.len() - 1].to_vec(),
                store: false,
            });
        }
        self.accesses.push(Access {
            scope,
            pos,
            parts,
            store,
        });
    }

    fn dotted(&self, node: Node<'_>) -> String {
        let names: Vec<_> = children(node)
            .into_iter()
            .filter(|n| n.kind() == "identifier")
            .map(|n| self.text(n))
            .collect();
        names.join("/")
    }

    /// The `(path, alias)` pairs of an import statement.
    fn imported(&self, node: Node<'_>) -> Vec<(String, Option<String>)> {
        let mut cursor = node.walk();
        node.children_by_field_name("name", &mut cursor)
            .filter_map(|item| {
                if item.kind() != "aliased_import" {
                    return Some((self.dotted(item), None));
                }
                let name = item.child_by_field_name("name")?;
                let alias = item.child_by_field_name("alias")?;
                Some((self.dotted(name), Some(self.text(alias))))
            })
            .collect()
    }

    fn import(&mut self, node: Node<'_>, scope: usize, cond: bool) {
        for (path, alias) in self.imported(node) {
            let (name, target) = match alias {
                Some(alias) => (alias, Target::Module(path)),
                None => {
                    let first = path.split('/').next().unwrap_or_default().to_owned();
                    (first, Target::Dotted(path))
                }
            };
            self.bind(scope, name, node.start_byte(), cond, Kind::Import(target));
        }
    }

    fn import_from(&mut self, node: Node<'_>, scope: usize, cond: bool) {
        if children(node).iter().any(|n| n.kind() == "wildcard_import") {
            self.last_star = self.last_star.max(Some(node.start_byte()));
            return;
        }
        let module = node
            .child_by_field_name("module_name")
            .and_then(|m| self.module_ref(m));
        for (name, alias) in self.imported(node) {
            // An unresolvable import still shadows outer names.
            let kind = match &module {
                Some(module) => Kind::Import(Target::Member(module.clone(), name.clone())),
                None => Kind::Other,
            };
            let local = alias.unwrap_or(name);
            self.bind(scope, local, node.start_byte(), cond, kind);
        }
    }

    fn module_ref(&self, node: Node<'_>) -> Option<ModRef> {
        if node.kind() != "relative_import" {
            return Some(ModRef::Abs(self.dotted(node)));
        }
        let mut dots = 0;
        let mut path = String::new();
        for child in children(node) {
            match child.kind() {
                "import_prefix" => dots = self.text(child).matches('.').count(),
                "dotted_name" => path = self.dotted(child),
                _ => {}
            }
        }
        let mut base = parent(self.file);
        for _ in 1..dots {
            if base.is_empty() {
                return None;
            }
            base = parent(base);
        }
        Some(ModRef::Repo(join(base, &path)))
    }

    /// Reads require an unambiguous import. A possible write through any
    /// visible alias is enough to withhold evidence for that attribute.
    fn targets(&self, access: &Access) -> Option<BTreeSet<&Target>> {
        let name = &access.parts.first()?.0;
        let mut current = access.scope;
        let mut same_scope = true;
        let mut possible = BTreeSet::new();
        loop {
            let scope = &self.scopes[current];
            if current != 0 && scope.globals.contains(name) {
                current = 0;
                same_scope = false;
                continue;
            }
            let visible = scope.kind != ScopeKind::Class || same_scope;
            if visible && let Some(bindings) = scope.bindings.get(name) {
                if !access.store {
                    break;
                }
                possible.extend(bindings.iter().filter_map(|b| match &b.kind {
                    Kind::Import(target) => Some(target),
                    _ => None,
                }));
                // Class bodies can fall back to a global before a local import
                // runs, or when a conditional binding is skipped.
                if scope.kind != ScopeKind::Class {
                    return Some(possible);
                }
            }
            same_scope &= scope.kind == ScopeKind::Inline;
            let Some(parent) = scope.parent else {
                return Some(possible);
            };
            current = parent;
        }
        let bindings = &self.scopes[current].bindings[name];
        let first = bindings.iter().map(|b| b.pos).min()?;
        if (same_scope && access.pos < first) || (current == 0 && Some(first) < self.last_star) {
            return None;
        }
        let targets = bindings
            .iter()
            .map(|b| match &b.kind {
                Kind::Import(target) if !b.conditional => Some(target),
                _ => None,
            })
            .collect::<Option<BTreeSet<_>>>()?;
        // `import a.b` and `import a.c` extend one binding of `a`.
        let dotted = targets.iter().all(|t| matches!(t, Target::Dotted(_)));
        (targets.len() == 1 || dotted).then_some(targets)
    }

    fn into_module(mut self) -> Module {
        let mut reads: BTreeMap<Candidate, usize> = BTreeMap::new();
        let mut stores = BTreeSet::new();
        for access in &self.accesses {
            for target in self.targets(access).into_iter().flatten() {
                for (index, candidate) in candidates(target, &access.parts) {
                    if !access.store {
                        let at = access.parts[index].1;
                        reads
                            .entry(candidate)
                            .and_modify(|l| *l = (*l).min(at))
                            .or_insert(at);
                    } else if index + 1 == access.parts.len() {
                        stores.insert(candidate);
                    }
                }
            }
        }

        let star = self.last_star;
        let exports = std::mem::take(&mut self.scopes[0].bindings)
            .into_iter()
            .map(|(name, bindings)| (name, final_binding(bindings, star)))
            .collect();
        Module {
            opaque: star.is_some(),
            exports,
            stores,
            reads,
        }
    }
}

/// What importers see: the last unconditional binding, unless something
/// conditional or a star import may have replaced it.
fn final_binding(mut bindings: Vec<Binding>, star: Option<usize>) -> Kind {
    bindings.sort_by_key(|b| b.pos);
    if bindings.last().map(|b| b.pos) < star {
        return Kind::Other;
    }
    let mut last = None;
    for binding in bindings {
        last = Some(if binding.conditional {
            Kind::Other
        } else {
            binding.kind
        });
    }
    last.unwrap_or(Kind::Other)
}

/// Module members an access may read, with the index of the part naming each.
fn candidates(target: &Target, parts: &[(String, usize)]) -> Vec<(usize, Candidate)> {
    let mut out = Vec::new();
    let mut push = |module: ModRef, attr_steps: usize, index: usize, name: &str| {
        let name = name.to_owned();
        out.push((
            index,
            Candidate {
                module,
                attr_steps,
                name,
            },
        ));
    };
    match target {
        Target::Module(path) => {
            if let Some((name, _)) = parts.get(1) {
                let steps = path.matches('/').count();
                push(ModRef::Abs(path.clone()), steps, 1, name);
            }
        }
        Target::Member(module, member) => {
            push(module.clone(), 0, 0, member);
            if let Some((name, _)) = parts.get(1) {
                push(module.join(member), 1, 1, name);
            }
        }
        Target::Dotted(path) => {
            let mut prefix = String::new();
            for (depth, segment) in path.split('/').enumerate() {
                if parts.get(depth).is_none_or(|(name, _)| name != segment) {
                    break;
                }
                prefix = join(&prefix, segment);
                if let Some((name, _)) = parts.get(depth + 1) {
                    push(ModRef::Abs(prefix.clone()), depth, depth + 1, name);
                }
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reads(files: &[(&str, &str)]) -> Vec<Read> {
        let mut parser = tree_sitter::Parser::new();
        parser
            .set_language(&tree_sitter_python::LANGUAGE.into())
            .unwrap();
        let mut reads = PythonReads::default();
        for (file, src) in files {
            let tree = parser.parse(src, None).unwrap();
            assert!(!tree.root_node().has_error(), "bad fixture: {src}");
            reads.collect(file, tree.root_node(), src.as_bytes());
        }
        reads.finish()
    }

    #[test]
    fn aliased_overwrite_is_not_an_external_read() {
        let src = "from . import mod\nimport pkg.mod as m\nmod.X = 2\nprint(m.X)\n";
        assert!(reader_lines(src).is_empty());
    }

    #[test]
    fn conditional_class_import_is_ambiguous() {
        let src = "from settings import X\nclass C:\n    if flag:\n        from other import X\n    value = X\n";
        assert!(
            reads(&[
                ("settings.py", "X = 1"),
                ("other.py", "X = 2"),
                ("use.py", src)
            ])
            .is_empty()
        );
    }

    #[test]
    fn conditional_alias_writes_exclude_possible_sources() {
        for src in [
            "import settings\nif True:\n    import settings as cfg\n    cfg.X = 2\nprint(settings.X)\n",
            "import settings\nimport settings as cfg\nif flag:\n    cfg = other\ncfg.X = 2\nprint(settings.X)\n",
            "import settings\nimport settings as cfg\nclass C:\n    if flag:\n        import other as cfg\n    cfg.X = 2\nprint(settings.X)\n",
        ] {
            assert!(
                reads(&[("settings.py", "X = 1"), ("use.py", src)]).is_empty(),
                "{src}"
            );
        }
    }

    #[test]
    fn facade_write_only_shadows_the_facade_attribute() {
        for (name, count) in [("settings", 1), ("facade", 0)] {
            let src = format!("import facade\nimport settings\nfacade.X = 2\nprint({name}.X)\n");
            let got = reads(&[
                ("settings.py", "X = 1"),
                ("facade.py", "from settings import X"),
                ("use.py", &src),
            ]);
            assert_eq!(got.len(), count, "{name}");
        }
    }

    #[test]
    fn reexport_chain_checks_each_attribute_in_the_reader() {
        let original = ("settings.py", "X = 1");
        let middle = ("middle.py", "from settings import X as Y");
        let facade = ("facade.py", "from middle import Y as Z");
        for write in [
            "import settings as cfg\ncfg.X = 2",
            "import middle as cfg\ncfg.Y = 2",
            "if flag:\n    import middle as cfg\n    cfg.Y = 2",
        ] {
            let src = format!("{write}\nimport facade\nprint(facade.Z)\n");
            let got = reads(&[
                original,
                middle,
                facade,
                ("use.py", &src),
                ("independent.py", "import facade\nprint(facade.Z)"),
            ]);
            assert_eq!(got.len(), 1, "{write}: {got:?}");
            let read = &got[0];
            assert_eq!(
                (
                    read.file.as_str(),
                    read.name.as_str(),
                    read.start_byte,
                    read.reader_file.as_str()
                ),
                ("settings.py", "X", 0, "independent.py")
            );
        }
    }

    #[test]
    fn reexport_write_preserves_independent_source_access() {
        let got = reads(&[
            ("settings.py", "X = 1"),
            ("middle.py", "from settings import X as Y"),
            ("facade.py", "from middle import Y as Z"),
            (
                "use.py",
                "import middle\nmiddle.Y = 2\nimport facade\nprint(facade.Z)\nimport settings\nprint(settings.X)",
            ),
        ]);
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].reader_line, 6);
    }

    /// Reader lines of `X`, bound on line 2 of `pkg/mod.py`.
    fn reader_lines(reader: &str) -> Vec<usize> {
        let found = reads(&[("pkg/mod.py", "# X\nX = 1\n"), ("pkg/use.py", reader)]);
        for read in &found {
            assert_eq!((read.name.as_str(), read.line), ("X", 2));
            assert_eq!(read.file, "pkg/mod.py");
            assert_eq!(read.reader_file, "pkg/use.py");
        }
        found.iter().map(|r| r.reader_line).collect()
    }

    #[test]
    fn import_forms_yield_the_first_read() {
        for src in [
            "from pkg.mod import X\nprint(X)\nprint(X)\n",
            "from pkg.mod import X as Y\ndef f(a=Y): pass\n",
            "import pkg.mod\nprint(pkg.mod.X)\n",
            "import pkg.mod as m\nprint(m.X.real)\n",
            "from pkg import mod\nprint(f'{mod.X}')\n",
            "from .mod import X\ny = [X for _ in '']\n",
            "from . import mod as m\nm.X[0] = 1\n",
            "from ..pkg.mod import X\ndef f(): return lambda: X\n",
            "from .mod import X\nclass A(X): pass\n",
        ] {
            assert_eq!(reader_lines(src), [2], "{src}");
        }
    }

    #[test]
    fn non_reads_and_shadows_yield_nothing() {
        for src in [
            "from pkg.mod import X\n",
            "from pkg.mod import X\n# X\ny = 'X'\nf(X=1)\n",
            "from pkg.mod import *\nprint(X)\n",
            "from pkg.mod import X\nfrom other import *\nprint(X)\n",
            "from pkg.mod import X\ndef f(X): return X\n",
            "from pkg.mod import X\ndef f(*X): return X\n",
            "from pkg.mod import X\ndef f(X: int = 1): return X\n",
            "from pkg.mod import X\ndef f():\n    print(X)\n    X = 2\n",
            "from pkg.mod import X\nX = 2\nprint(X)\n",
            "from pkg.mod import X\ndef f():\n    global X\n    X = 2\nprint(X)\n",
            "from pkg.mod import X\ny = [X for X in '']\n",
            "from pkg.mod import X\ng = lambda X: X\n",
            "from pkg.mod import X\ndef f():\n    with g() as X: print(X)\n",
            "from pkg.mod import X\ndef f():\n    try: pass\n    except E as X: print(X)\n",
            "from pkg.mod import X\ndef f(a):\n    match a:\n        case X: print(X)\n",
            "import pkg.mod as m\nm.X = 2\nprint(m.X)\n",
            "import pkg.mod as m\ndef f(m): return m.X\n",
            "import pkg.model as m\nprint(m.X)\n",
            "from mod import X\nprint(X)\n",
            "from ...pkg.mod import X\nprint(X)\n",
            "print(X)\nfrom pkg.mod import X\n",
        ] {
            assert!(reader_lines(src).is_empty(), "{src}");
        }
    }

    #[test]
    fn class_names_are_hidden_from_methods() {
        let src = "from .mod import X\nclass A:\n    X = 2\n    def f(self): return X\n";
        assert_eq!(reader_lines(src), [4]);
    }

    #[test]
    fn evidence_names_the_final_variable_binding() {
        let lines = |module: &str| -> Vec<usize> {
            let user = ("use.py", "from mod import X\nprint(X)\n");
            let found = reads(&[("mod.py", module), user]);
            found.iter().map(|r| r.line).collect()
        };
        assert_eq!(lines("X = 1\nX = 2\n"), [2]);
        assert_eq!(lines("X: int\nX, Y = 1, 2\n"), [2]);
        assert!(lines("X = 1\nif c:\n    X = 2\n").is_empty());
        assert!(lines("X = 1\ndef X(): pass\n").is_empty());
        assert!(lines("class X: pass\n").is_empty());
        assert!(lines("def f():\n    X = 1\n").is_empty());
        assert!(lines("X = 1\nfrom other import *\n").is_empty());
    }

    #[test]
    fn packages_reexport_and_shadow() {
        let module = ("src/pkg/mod.py", "X = 1\n");
        let user = "import pkg\nfrom pkg.mod import X\nprint(pkg.X)\nprint(X)\n";
        let found = reads(&[
            ("src/pkg/use.py", user),
            ("src/pkg/__init__.py", "from .mod import X\n"),
            module,
        ]);
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].file, "src/pkg/mod.py");
        assert_eq!(found[0].reader_line, 3);

        // The package replaces its submodule attribute.
        let found = reads(&[
            ("pkg/mod.py", "X = 1\nmod = object()\n"),
            ("pkg/__init__.py", "from .mod import mod\n"),
            ("use.py", "import pkg.mod as m\nprint(m.X)\n"),
        ]);
        assert!(found.is_empty(), "{found:?}");
    }

    #[test]
    fn competing_modules_and_cycles_yield_nothing() {
        let user = ("use.py", "from a import X\nprint(X)\n");
        assert!(reads(&[("a.py", "X = 1\n"), ("a/__init__.py", "X = 1\n"), user]).is_empty());
        let cycle = [
            ("a.py", "from b import X\n"),
            ("b.py", "from a import X\n"),
            user,
        ];
        assert!(reads(&cycle).is_empty());
    }
}
