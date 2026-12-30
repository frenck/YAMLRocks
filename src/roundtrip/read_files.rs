//! What a load read for a directive: which files, how many, how deep, and what
//! was missing. A copy of the directive makes the next load read it all again.

use std::collections::HashSet;
use std::path::PathBuf;

use crate::roundtrip::ast::{
    DocumentLayout, IncludeSource, Included, IncludedStream, UnrecordedReads, YamlNode,
    YamlNodeKind,
};

/// The address a node is told apart by while nothing moves.
pub(crate) fn address(node: &YamlNode) -> usize {
    std::ptr::from_ref(node).addr()
}

/// The files a directive read, with those the directives in them read.
#[derive(Default)]
pub(crate) struct ReadFiles<'d> {
    pub paths: HashSet<&'d PathBuf>,
    /// Whether a `!secret` among them was not found.
    pub misses_secret: bool,
    /// Whether an `!env_var` among them was not set.
    pub misses_env_var: bool,
    /// Whether an `!include_dir_*` is among them.
    pub reads_directory: bool,
    /// The number of files in the longest chain of includes.
    pub longest_chain: usize,
    /// The number of files that were read and directories that were listed,
    /// each as often as it was. [`crate::limits::MAX_INCLUDE_EXPANSIONS`] bounds it.
    pub expansions: usize,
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
                None => depth,
            };
            match &node.kind {
                YamlNodeKind::Mapping(pairs) => {
                    for (key, value) in pairs {
                        self.add_node(key, file_map, depth);
                        self.add_node(value, file_map, depth);
                    }
                }
                YamlNodeKind::Sequence(items) => {
                    for item in items {
                        self.add_node(item, file_map, depth);
                    }
                }
                _ => {}
            }
        });
    }

    /// Add what `source` read. Returns the number of includes that lead to
    /// its content, for a directory the most that lead to a part of it.
    fn add_source(
        &mut self,
        source: &'d IncludeSource,
        file_map: &'d [PathBuf],
        depth: usize,
    ) -> usize {
        self.add_file(source.target_file(), file_map);
        self.expansions += usize::from(source.target_file().is_some());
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
                self.expansions += 1 + directory.members.len();
                self.add_unrecorded(&directory.unrecorded, depth);
                self.paths.insert(&directory.path);
                let mut deepest = depth;
                for member in &directory.members {
                    self.add_file(Some(member.file_id), file_map);
                    for document in &member.documents {
                        deepest = deepest.max(self.add_stream(&document.stream, file_map, depth));
                        let DocumentLayout::Merged { shell, .. } = &document.layout else {
                            continue;
                        };
                        if let Some(inner) = shell.source() {
                            let inner =
                                crate::stack::guard(|| self.add_source(inner, file_map, depth));
                            deepest = deepest.max(inner);
                        }
                    }
                }
                deepest
            }
            Some(Included::Secret(origin)) => {
                self.add_file(Some(origin.file.file_id), file_map);
                depth
            }
            None => depth,
        }
    }

    /// Add what a directory include read and left out of the tree. `depth` is
    /// the number of includes that lead to its content.
    fn add_unrecorded(&mut self, unrecorded: &'d UnrecordedReads, depth: usize) {
        self.paths.extend(&unrecorded.paths);
        self.misses_secret |= unrecorded.misses_secret;
        self.misses_env_var |= unrecorded.misses_env_var;
        self.longest_chain = self.longest_chain.max(depth + unrecorded.longest_chain);
        self.expansions += unrecorded.expansions;
    }

    fn add_stream(
        &mut self,
        stream: &'d IncludedStream,
        file_map: &'d [PathBuf],
        depth: usize,
    ) -> usize {
        for document in &stream.later_documents {
            self.add_node(document, file_map, depth);
        }
        match &stream.root_directive {
            Some(inner) => crate::stack::guard(|| self.add_source(inner, file_map, depth)),
            None => depth,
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
        self.misses_secret |= read.misses_secret;
        self.misses_env_var |= read.misses_env_var;
        self.longest_chain = self.longest_chain.max(read.longest_chain);
        self.expansions += 1 + read.expansions;
    }
}
