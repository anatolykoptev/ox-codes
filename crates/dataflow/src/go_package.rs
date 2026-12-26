//! Cross-file reads of Go package variables.
//!
//! A package is the files sharing one directory AND one package name.
//! Importers, assembly, reflection and files the walk skipped are not seen,
//! so a variable without observed reads is never reported as unused.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use serde::Serialize;

use crate::types::{PackageVariable, PackageVariableReader, PackageVariableStatus};

/// Read locations listed per variable.
pub const MAX_READER_EXAMPLES: usize = 3;

/// Variables listed per response, whatever `max_results` allows.
pub const MAX_PACKAGE_VARIABLES: usize = 64;

/// What one Go file contributes to its package.
#[derive(Debug, Clone, Default, Serialize)]
pub struct GoPackageFile {
    pub package: String,
    /// Package variables declared here, with their 1-based line.
    pub vars: Vec<(String, usize)>,
    /// Package-level constants, types and functions declared here.
    pub other_names: Vec<String>,
    /// References that resolve to the package block, by name.
    pub refs: HashMap<String, GoRefs>,
}

/// References to one package-block name within one file.
#[derive(Debug, Clone, Default, Serialize)]
pub struct GoRefs {
    pub reads: usize,
    /// First [`MAX_READER_EXAMPLES`] distinct lines with a read.
    pub lines: Vec<usize>,
    /// The name is also a composite literal key: a read or a field name.
    pub ambiguous: bool,
}

struct OpenDir {
    path: PathBuf,
    files: Vec<(String, GoPackageFile)>,
    incomplete: bool,
}

#[derive(Default)]
struct Declaration<'a> {
    count: usize,
    is_var: bool,
    refs: Vec<(usize, &'a GoRefs)>,
}

/// Joins per-file evidence while a sorted depth-first walk is running. Only
/// the directories on the current path are held in memory.
pub struct GoPackageIndex {
    limit: usize,
    restricted: bool,
    incomplete: bool,
    open: Vec<OpenDir>,
    variables: Vec<PackageVariable>,
}

impl GoPackageIndex {
    /// `restricted`: globs may hide files of any package from the walk.
    pub fn new(max_results: usize, restricted: bool) -> Self {
        Self {
            limit: max_results.min(MAX_PACKAGE_VARIABLES),
            restricted,
            incomplete: restricted,
            open: Vec::new(),
            variables: Vec::new(),
        }
    }

    /// Add the next walked file. `None` means it could not be read or parsed
    /// cleanly, which leaves its whole directory incomplete.
    pub fn add_file(&mut self, rel: &str, evidence: Option<GoPackageFile>) {
        let path = Path::new(rel).parent().unwrap_or(Path::new(""));
        while let Some(dir) = self.open.pop_if(|dir| !path.starts_with(&dir.path)) {
            self.close(dir);
        }
        if self.open.last().is_none_or(|dir| dir.path != path) {
            self.open.push(OpenDir {
                path: path.to_path_buf(),
                files: Vec::new(),
                incomplete: self.restricted,
            });
        }
        let Some(dir) = self.open.last_mut() else {
            return;
        };
        match evidence {
            Some(file) => dir.files.push((rel.to_string(), file)),
            None => {
                dir.incomplete = true;
                self.incomplete = true;
            }
        }
    }

    /// Returns the ranked variables and whether evidence or list is partial.
    /// `cut_short`: the walk stopped early, so open directories may continue.
    pub fn finish(mut self, cut_short: bool) -> (Vec<PackageVariable>, bool) {
        self.incomplete |= cut_short;
        while let Some(mut dir) = self.open.pop() {
            dir.incomplete |= cut_short;
            self.close(dir);
        }
        self.rank_and_cap();
        (self.variables, self.incomplete)
    }

    fn close(&mut self, dir: OpenDir) {
        let mut declarations: HashMap<(&str, &str), Declaration> = HashMap::new();
        for (_, file) in &dir.files {
            for (name, _) in &file.vars {
                let decl = declarations.entry((&file.package, name)).or_default();
                decl.count += 1;
                decl.is_var = true;
            }
            for name in &file.other_names {
                declarations.entry((&file.package, name)).or_default().count += 1;
            }
        }
        for (index, (_, file)) in dir.files.iter().enumerate() {
            for (name, refs) in &file.refs {
                if let Some(decl) = declarations.get_mut(&(file.package.as_str(), name.as_str()))
                    && decl.is_var
                {
                    decl.refs.push((index, refs));
                }
            }
        }

        for (index, (rel, file)) in dir.files.iter().enumerate() {
            for (name, line) in &file.vars {
                let Some(decl) = declarations.get(&(file.package.as_str(), name.as_str())) else {
                    continue;
                };
                // Build-tagged variants declare a name more than once; which
                // of them another file reads is unknown.
                let unique = decl.count == 1;
                let mut uncertain = dir.incomplete || !unique;
                let mut local_reads = 0;
                let mut readers = Vec::new();
                for (reader, refs) in &decl.refs {
                    uncertain |= refs.ambiguous;
                    if *reader == index {
                        local_reads = refs.reads;
                    } else if unique {
                        let room = MAX_READER_EXAMPLES - readers.len();
                        readers.extend(refs.lines.iter().take(room).map(|line| {
                            PackageVariableReader {
                                file: dir.files[*reader].0.clone(),
                                line: *line,
                            }
                        }));
                    }
                }
                let status = if !readers.is_empty() {
                    PackageVariableStatus::CrossFile
                } else if local_reads > 0 {
                    continue;
                } else if uncertain {
                    PackageVariableStatus::Partial
                } else {
                    PackageVariableStatus::Unobserved
                };
                self.variables.push(PackageVariable {
                    name: name.clone(),
                    file: rel.clone(),
                    line: *line,
                    local_reads,
                    readers,
                    status,
                });
            }
        }
        if self.variables.len() > self.limit * 2 {
            self.rank_and_cap();
        }
    }

    fn rank_and_cap(&mut self) {
        self.variables.sort_by(|a, b| {
            (a.status, &a.file, a.line, &a.name).cmp(&(b.status, &b.file, b.line, &b.name))
        });
        if self.variables.len() > self.limit {
            self.variables.truncate(self.limit);
            self.incomplete = true;
        }
    }
}
