//! What a load read for a directive: which files, how many, how deep, and what
//! was missing. A copy of the directive makes the next load read it all again.

use std::collections::HashSet;
use std::ops::AddAssign;
use std::path::PathBuf;

use crate::limits::{MAX_INCLUDE_DIR_ENTRIES, MAX_INCLUDE_EXPANSIONS};
use crate::roundtrip::ast::{
    DocumentLayout, IncludeSource, Included, IncludedStream, UnrecordedReads, YamlNode,
    YamlNodeKind,
};

/// What a load may do only so often, whatever it reads.
#[derive(Debug, Clone, Copy, Default)]
pub struct LoadCost {
    /// The number of files that were read and directories that were listed,
    /// each as often as it was.
    pub expansions: usize,
    /// The number of entries in the directories that were listed, of any kind.
    pub listed_entries: usize,
}

impl LoadCost {
    /// Whether a load may do this much.
    pub(crate) fn is_allowed(self) -> bool {
        self.expansions <= MAX_INCLUDE_EXPANSIONS && self.listed_entries <= MAX_INCLUDE_DIR_ENTRIES
    }
}

impl AddAssign for LoadCost {
    fn add_assign(&mut self, other: Self) {
        self.expansions += other.expansions;
        self.listed_entries += other.listed_entries;
    }
}

/// The number of includes that lead to the content of a directive.
struct ContentDepth {
    /// The most that lead to a part of it.
    deepest: usize,
    /// Those that lead to each of its entries, for a directory: every file in
    /// it can be the start of a chain of its own.
    entries: Vec<usize>,
}

impl ContentDepth {
    fn all_at(depth: usize) -> Self {
        Self {
            deepest: depth,
            entries: Vec::new(),
        }
    }

    /// The number of includes that lead to the entry at `position` of the
    /// `count` there are. An edit can leave another number of entries than
    /// were read, and then the most that lead to any stands for each.
    fn of_entry(&self, position: usize, count: usize) -> usize {
        if self.entries.len() == count {
            self.entries[position]
        } else {
            self.deepest
        }
    }
}

/// The address a node is told apart by while nothing moves.
pub(crate) fn address(node: &YamlNode) -> usize {
    std::ptr::from_ref(node).addr()
}

/// The files a directive read, with those the directives in them read.
#[derive(Default)]
pub(crate) struct ReadFiles<'d> {
    pub paths: HashSet<&'d PathBuf>,
    /// The directories of an `!include_dir_*` that did not exist, which reads
    /// as an empty one.
    pub missing_directories: Vec<&'d PathBuf>,
    /// Whether a `!secret` among them was not found.
    pub misses_secret: bool,
    /// Whether an `!env_var` among them was not set.
    pub misses_env_var: bool,
    /// Whether an `!include_dir_*` is among them.
    pub reads_directory: bool,
    /// The number of files in the longest chain of includes.
    pub longest_chain: usize,
    /// What reading them took of what a load allows.
    pub cost: LoadCost,
    /// The address of a node to leave out.
    pub left_out: Option<usize>,
}

impl<'d> ReadFiles<'d> {
    /// Add what `node` and every node in it read. `depth` is the number of
    /// includes that lead to it.
    pub fn add_node(&mut self, node: &'d YamlNode, file_map: &'d [PathBuf], depth: usize) {
        if self.left_out == Some(address(node)) {
            return;
        }
        // Grow the native stack on demand. See [`crate::stack`].
        crate::stack::guard(|| {
            let depth = match node.source() {
                Some(source) => {
                    // A variable that is set gives a string, an empty one too.
                    self.misses_env_var |= source.content_source().tag.resolved() == "!env_var"
                        && matches!(node.kind, YamlNodeKind::Null);
                    self.add_source(source, file_map, depth)
                }
                None => ContentDepth::all_at(depth),
            };
            match &node.kind {
                YamlNodeKind::Mapping(pairs) => {
                    for (position, (key, value)) in pairs.iter().enumerate() {
                        let depth = depth.of_entry(position, pairs.len());
                        self.add_node(key, file_map, depth);
                        self.add_node(value, file_map, depth);
                    }
                }
                YamlNodeKind::Sequence(items) => {
                    for (position, item) in items.iter().enumerate() {
                        let depth = depth.of_entry(position, items.len());
                        self.add_node(item, file_map, depth);
                    }
                }
                _ => {}
            }
        });
    }

    /// Add what `source` read. Returns the number of includes that lead to
    /// its content.
    fn add_source(
        &mut self,
        source: &'d IncludeSource,
        file_map: &'d [PathBuf],
        depth: usize,
    ) -> ContentDepth {
        self.add_file(source.target_file(), file_map);
        self.cost.expansions += usize::from(source.target_file().is_some());
        let is_secret = source.tag.resolved() == "!secret";
        self.misses_secret |= is_secret && source.secret().is_none();

        let depth = if matches!(source.tag.resolved(), "!secret" | "!env_var") {
            depth
        } else {
            depth + 1
        };
        self.longest_chain = self.longest_chain.max(depth);

        match source.included.as_deref() {
            Some(Included::File(stream)) => self.add_stream(stream, file_map, depth),
            Some(Included::Directory(directory)) => {
                self.reads_directory = true;
                self.cost.expansions += directory.members.len();
                self.add_unrecorded(&directory.unrecorded, depth);
                if directory.was_missing() {
                    self.missing_directories.push(&directory.path);
                } else {
                    self.paths.insert(&directory.path);
                }
                let mut content = ContentDepth::all_at(depth);
                for member in &directory.members {
                    self.add_file(Some(member.file_id), file_map);
                    for document in &member.documents {
                        let mut inner = self.add_stream(&document.stream, file_map, depth);
                        if let DocumentLayout::Merged { shell, .. } = &document.layout {
                            if let Some(source) = shell.source() {
                                inner = crate::stack::guard(|| {
                                    self.add_source(source, file_map, depth)
                                });
                            }
                        }

                        let count = document.layout.entry_count();
                        let entries = (0..count).map(|position| inner.of_entry(position, count));
                        content.entries.extend(entries);
                        content.deepest = content.deepest.max(inner.deepest);
                    }
                }
                content
            }
            Some(Included::Secret(origin)) => {
                self.add_file(Some(origin.file.file_id), file_map);
                ContentDepth::all_at(depth)
            }
            None => ContentDepth::all_at(depth),
        }
    }

    /// Add what a directory include read and left out of the tree. `depth` is
    /// the number of includes that lead to its content.
    fn add_unrecorded(&mut self, unrecorded: &'d UnrecordedReads, depth: usize) {
        self.paths.extend(&unrecorded.paths);
        self.missing_directories
            .extend(&unrecorded.missing_directories);
        self.misses_secret |= unrecorded.misses_secret;
        self.misses_env_var |= unrecorded.misses_env_var;
        self.longest_chain = self.longest_chain.max(depth + unrecorded.longest_chain);
        self.cost += unrecorded.cost;
    }

    fn add_stream(
        &mut self,
        stream: &'d IncludedStream,
        file_map: &'d [PathBuf],
        depth: usize,
    ) -> ContentDepth {
        for document in &stream.later_documents {
            self.add_node(document, file_map, depth);
        }
        match &stream.root_directive {
            Some(inner) => crate::stack::guard(|| self.add_source(inner, file_map, depth)),
            None => ContentDepth::all_at(depth),
        }
    }

    fn add_file(&mut self, file_id: Option<u32>, file_map: &'d [PathBuf]) {
        self.paths
            .extend(file_id.and_then(|file_id| file_map.get(file_id as usize)));
    }
}

impl UnrecordedReads {
    /// Add the file `file_id` a directory include read and then dropped, and
    /// what the directives in it read. `document` is the document that was
    /// read from it, `None` when it holds none.
    pub(crate) fn add_dropped_file(
        &mut self,
        file_id: u32,
        document: Option<(&YamlNode, &IncludedStream)>,
        file_map: &[PathBuf],
    ) {
        let mut read = ReadFiles::default();
        read.add_file(Some(file_id), file_map);
        if let Some((root, stream)) = document {
            read.add_node(root, file_map, 0);
            read.add_stream(stream, file_map, 0);
        }

        self.paths.extend(read.paths.into_iter().cloned());
        self.missing_directories
            .extend(read.missing_directories.into_iter().cloned());
        self.misses_secret |= read.misses_secret;
        self.misses_env_var |= read.misses_env_var;
        self.longest_chain = self.longest_chain.max(read.longest_chain);
        self.cost.expansions += 1;
        self.cost += read.cost;
    }
}
