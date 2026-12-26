//! Go identifiers that resolve to the package block, collected during the
//! scope walk. Kept apart from `VarBinding::uses`, which deliberately
//! over-counts uses to avoid false "unused" findings.

use std::collections::HashMap;

use tree_sitter::Node;

use super::text_of;
use crate::go_package::{GoPackageFile, GoRefs, MAX_READER_EXAMPLES};
use crate::types::Scope;

/// Path label of a literal whose keys are expressions, never field names.
const EXPRESSION_KEYED: &str = "expression_keyed_literal";

#[derive(Default)]
pub(super) struct GoRefTracker {
    /// Kinds of the open ancestors. `Node::parent` descends from the root on
    /// every call, which is too slow to repeat for each identifier.
    path: Vec<&'static str>,
    /// Local names the scope chain does not bind (constants, types, variadic
    /// and type parameters, range/select/type-switch names) with the depth of
    /// the scope that owns them.
    shadows: Vec<(usize, String)>,
    /// Package-level constants, types and functions.
    other_names: Vec<String>,
    refs: HashMap<String, GoRefs>,
}

impl GoRefTracker {
    /// Call before walking the children of `node`; pair with [`Self::leave`].
    pub(super) fn enter(&mut self, node: Node) {
        let label = match node.kind() {
            "composite_literal"
                if node.child_by_field_name("type").is_some_and(|t| {
                    matches!(
                        t.kind(),
                        "map_type" | "slice_type" | "array_type" | "implicit_length_array_type"
                    )
                }) =>
            {
                EXPRESSION_KEYED
            }
            "keyed_element" if self.path.ends_with(&[EXPRESSION_KEYED, "literal_value"]) => {
                "expression_key"
            }
            kind => kind,
        };
        self.path.push(label);
    }

    pub(super) fn leave(&mut self) {
        self.path.pop();
    }

    /// Track positions inside `node` where the meaning of a name changes.
    pub(super) fn before_child(&mut self, node: Node, child: Node, src: &[u8], depth: usize) {
        match (node.kind(), child.kind()) {
            // The key is behind us; what follows is an ordinary value.
            ("keyed_element", ":") => {
                if let Some(label) = self.path.last_mut() {
                    *label = "keyed_value";
                }
            }
            // `switch x := x.(type) {`: the new `x` exists only in the cases.
            ("type_switch_statement", "{") => {
                if let Some(alias) = node.child_by_field_name("alias") {
                    self.shadow(identifiers(alias, src), depth);
                }
            }
            _ => {}
        }
    }

    /// Bind the parameters of a function whose scope was just opened.
    pub(super) fn declare_params(&mut self, function: Node, src: &[u8], depth: usize) {
        for field in ["type_parameters", "parameters", "result"] {
            let Some(list) = function.child_by_field_name(field) else {
                continue;
            };
            let mut cursor = list.walk();
            for param in list.named_children(&mut cursor) {
                self.shadow(identifiers(param, src), depth);
            }
        }
    }

    /// Declare the names `node` introduces, once its own expressions have
    /// been walked: they still see the outer meaning of those names.
    pub(super) fn declare(&mut self, node: Node, src: &[u8], depth: usize) {
        let names = match node.kind() {
            "const_spec" => identifiers(node, src),
            "type_spec" | "type_alias" | "function_declaration" => node
                .child_by_field_name("name")
                .map(|n| text_of(n, src))
                .into_iter()
                .collect(),
            "range_clause" | "receive_statement" => {
                let mut cursor = node.walk();
                if !node.children(&mut cursor).any(|c| c.kind() == ":=") {
                    return;
                }
                node.child_by_field_name("left")
                    .map(|left| identifiers(left, src))
                    .unwrap_or_default()
            }
            _ => return,
        };
        self.shadow(names, depth);
    }

    fn shadow(&mut self, names: Vec<String>, depth: usize) {
        if depth <= 1 {
            self.other_names.extend(names);
        } else {
            self.shadows.extend(names.into_iter().map(|n| (depth, n)));
        }
    }

    /// Forget names owned by scopes deeper than `depth`.
    pub(super) fn close_scope(&mut self, depth: usize) {
        while self.shadows.last().is_some_and(|(d, _)| *d > depth) {
            self.shadows.pop();
        }
    }

    /// Record one identifier unless it declares or only writes a name, or
    /// resolves to a local. `stack[0]` is the package scope.
    pub(super) fn record(&mut self, name: &str, line: usize, stack: &[Scope]) {
        let parent = self.path.last().copied().unwrap_or("");
        let grandparent = self.path.iter().rev().nth(1).copied().unwrap_or("");
        let declared_or_written = matches!(
            parent,
            "function_declaration"
                | "const_spec"
                | "parameter_declaration"
                | "variadic_parameter_declaration"
                | "type_parameter_declaration"
        ) || (parent == "expression_list"
            && matches!(
                grandparent,
                "range_clause" | "receive_statement" | "type_switch_statement"
            ));
        if declared_or_written
            || name == "_"
            || self.shadows.iter().any(|(_, n)| n == name)
            || stack
                .iter()
                .skip(1)
                .any(|s| s.vars.iter().any(|v| v.name == name))
        {
            return;
        }

        let refs = self.refs.entry(name.to_string()).or_default();
        // `T{name: 1}`: a field when T is a struct, a read when T is a map.
        // Only the type checker knows, so claim neither.
        if parent == "keyed_element"
            || (parent == "literal_element" && grandparent == "keyed_element")
        {
            refs.ambiguous = true;
            return;
        }
        refs.reads += 1;
        if refs.lines.len() < MAX_READER_EXAMPLES && refs.lines.last() != Some(&line) {
            refs.lines.push(line);
        }
    }

    /// Evidence of a cleanly parsed file; `None` without a package clause.
    pub(super) fn finish(
        &mut self,
        root: Node,
        src: &[u8],
        package_scope: &Scope,
    ) -> Option<GoPackageFile> {
        let mut cursor = root.walk();
        let clause = root
            .named_children(&mut cursor)
            .find(|n| n.kind() == "package_clause")?;
        let mut cursor = clause.walk();
        let package = clause
            .named_children(&mut cursor)
            .find(|n| n.kind() == "package_identifier")?;
        Some(GoPackageFile {
            package: text_of(package, src),
            vars: package_scope
                .vars
                .iter()
                .filter(|v| v.name != "_")
                .map(|v| (v.name.clone(), v.def_site.start_line))
                .collect(),
            other_names: std::mem::take(&mut self.other_names),
            refs: std::mem::take(&mut self.refs),
        })
    }
}

fn identifiers(node: Node, src: &[u8]) -> Vec<String> {
    let mut cursor = node.walk();
    node.named_children(&mut cursor)
        .filter(|n| n.kind() == "identifier")
        .map(|n| text_of(n, src))
        .collect()
}
