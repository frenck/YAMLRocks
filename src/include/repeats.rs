//! The node budget of files a load includes more than once.
//!
//! A file included many times is an alias used many times: a few bytes of
//! input repeat everything the file holds. So it is charged like one, to the
//! same [`MAX_NODES`] budget. The first time a load expands a file is free, as
//! an anchor's definition is: that is real input. Every time after that is
//! charged all it expands to, its own includes and aliases written out.

use std::path::Path;

use crate::display::shown_path;
use crate::limits::MAX_NODES;
use crate::roundtrip::anchors::build_anchor_map;
use crate::roundtrip::ast::YamlNode;
use crate::roundtrip::read::aliased_size;
use crate::scanner::Span;

use super::{IncludeError, IncludeErrorKind, IncludeResolver, Inclusion};

/// How many nodes something expands to.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct NodeCount {
    /// With every alias written out. This is what the budget is held to.
    expanded: usize,
    /// Without what aliases bring in. A read of the tree charges each alias it
    /// meets itself, so this is the part it has to be told about.
    written: usize,
}

impl NodeCount {
    /// What the document `root` holds, its includes resolved.
    fn of(root: &YamlNode) -> Self {
        let anchors = build_anchor_map(std::slice::from_ref(root));
        let expanded = anchors.expanded_size(root);
        Self {
            expanded,
            written: expanded.saturating_sub(aliased_size(root, &anchors)),
        }
    }

    fn plus(self, other: Self) -> Self {
        Self {
            expanded: self.expanded.saturating_add(other.expanded),
            written: self.written.saturating_add(other.written),
        }
    }

    fn at_least(self, other: Self) -> Self {
        Self {
            expanded: self.expanded.max(other.expanded),
            written: self.written.max(other.written),
        }
    }
}

/// What a file expands to, once a repeat of it was counted: when only its
/// first document is resolved, and when all of them are.
pub(super) type FileCounts = [Option<NodeCount>; 2];

/// One expansion of a file, from before it is read until it is resolved.
pub(super) struct FileExpansion {
    /// What was charged before a repeat started, or `None` for the first
    /// expansion of the file, which is free.
    charged_before: Option<NodeCount>,
    /// Whether every document of the file is resolved, not only the first.
    every_document: bool,
}

impl IncludeResolver {
    /// Start an expansion of the file at `path`. A repeat already known not to
    /// fit in the budget is refused here, before the file is read again.
    pub(super) fn start_expansion(
        &mut self,
        path: &Path,
        every_document: bool,
        span: Span,
        stack: &[Inclusion],
    ) -> Result<FileExpansion, IncludeError> {
        let Some(counts) = self.expanded_files.get(path) else {
            self.expanded_files
                .insert(path.to_path_buf(), FileCounts::default());
            return Ok(FileExpansion {
                charged_before: None,
                every_document,
            });
        };

        let known = counts[usize::from(every_document)].unwrap_or_default();
        self.check_node_budget(self.repeated.plus(known), path, span, stack)?;
        Ok(FileExpansion {
            charged_before: Some(self.repeated),
            every_document,
        })
    }

    /// Charge `expansion` of the file at `path`, now that `documents`, the
    /// documents of the file, are resolved.
    pub(super) fn finish_expansion<'a>(
        &mut self,
        expansion: &FileExpansion,
        documents: impl Iterator<Item = &'a YamlNode>,
        path: &Path,
        span: Span,
        stack: &[Inclusion],
    ) -> Result<(), IncludeError> {
        let Some(before) = expansion.charged_before else {
            return Ok(());
        };

        // Counted at the first repeat and kept for the next ones, so a file
        // included once never pays for a count.
        let counts = self.expanded_files.entry(path.to_path_buf()).or_default();
        let count = counts[usize::from(expansion.every_document)].get_or_insert_with(|| {
            documents
                .map(NodeCount::of)
                .fold(NodeCount::default(), NodeCount::plus)
        });

        // The count covers the files included inside this one, and those have
        // charged themselves already. So it replaces their charges instead of
        // adding to them.
        self.repeated = before.plus(*count).at_least(self.repeated);
        self.check_node_budget(self.repeated, path, span, stack)
    }

    /// The nodes in the resolved tree that repeat a file, for a read of that
    /// tree to continue the budget from (see
    /// [`AnchorMap::with_expanded`](crate::roundtrip::anchors::AnchorMap::with_expanded)).
    pub fn repeated_nodes(&self) -> usize {
        self.repeated.written
    }

    /// Refuse the file at `path` when it brings the nodes charged to `charged`,
    /// past [`MAX_NODES`].
    fn check_node_budget(
        &self,
        charged: NodeCount,
        path: &Path,
        span: Span,
        stack: &[Inclusion],
    ) -> Result<(), IncludeError> {
        if charged.expanded <= MAX_NODES {
            return Ok(());
        }

        Err(self.error_about(
            IncludeErrorKind::Depth,
            format!(
                "include expansion exceeded the maximum of {MAX_NODES} nodes, \
                 at '{}' (files included more than once)",
                shown_path(path)
            ),
            path,
            span,
            stack,
        ))
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::PathBuf;

    use super::{IncludeResolver, NodeCount};
    use crate::include::ResolveTags;

    /// What loading `root` next to `files` charges for repeats. `test` names
    /// the directory the files are written to.
    fn charged(test: &str, files: &[(&str, &str)], root: &str) -> NodeCount {
        let dir: PathBuf =
            std::env::temp_dir().join(format!("yamlrocks-repeats-{test}-{}", std::process::id()));
        for (name, content) in files {
            let path = dir.join(name);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, content).unwrap();
        }

        let tags = ResolveTags {
            includes: true,
            ..ResolveTags::default()
        };
        let mut resolver = IncludeResolver::new(&dir, tags);
        let loaded = resolver.load_str(root, None);
        fs::remove_dir_all(&dir).ok();
        loaded.unwrap();
        resolver.repeated
    }

    /// The count of a file without aliases.
    fn plain(nodes: usize) -> NodeCount {
        NodeCount {
            expanded: nodes,
            written: nodes,
        }
    }

    #[test]
    fn only_the_repeats_of_a_file_are_charged() {
        // The sequence and its three items.
        let files = [("four.yaml", "[1, 2, 3]\n"), ("other.yaml", "[1, 2]\n")];

        let once = "a: !include four.yaml\nb: !include other.yaml\n";
        assert_eq!(charged("once", &files, once), plain(0));

        let thrice = "[!include four.yaml, !include four.yaml, !include four.yaml]\n";
        assert_eq!(charged("thrice", &files, thrice), plain(8));
    }

    #[test]
    fn an_alias_in_a_repeat_is_charged_what_it_expands_to() {
        // Six nodes are written next to the aliases, which bring in four each.
        let files = [("alias.yaml", "- &a [1, 2, 3]\n- 4\n- *a\n- *a\n")];
        let twice = "- !include alias.yaml\n- !include alias.yaml\n";

        let count = NodeCount {
            expanded: 14,
            written: 6,
        };
        assert_eq!(charged("alias", &files, twice), count);
    }

    #[test]
    fn a_file_inside_a_repeat_is_charged_once() {
        // The outer file is a mapping, its key, and the four nodes of the
        // inner one, which is a repeat of its own there.
        let files = [
            ("outer.yaml", "x: !include four.yaml\n"),
            ("four.yaml", "[1, 2, 3]\n"),
        ];

        let twice = "- !include outer.yaml\n- !include outer.yaml\n";
        assert_eq!(charged("nested", &files, twice), plain(6));

        let another_route = "- !include outer.yaml\n- !include four.yaml\n";
        assert_eq!(charged("route", &files, another_route), plain(4));
    }

    #[test]
    fn a_file_a_directory_reads_as_well_is_a_repeat() {
        let files = [("dir/four.yaml", "[1, 2, 3]\n"), ("dir/two.yaml", "[1]\n")];

        let both = "- !include dir/four.yaml\n- !include_dir_merge_list dir\n";
        assert_eq!(charged("directory", &files, both), plain(4));
    }

    #[test]
    fn a_later_document_is_charged_however_it_is_read() {
        // The first document is one node. The second is a sequence and what is
        // in it: for the one a directive as written, which is a tagged node and
        // counts as two, for the other the file.
        let files = [
            ("dir/two.yaml", "1\n---\n[!include ../four.yaml]\n"),
            ("four.yaml", "[1, 2, 3]\n"),
        ];

        let as_file = "- !include dir/two.yaml\n- !include dir/two.yaml\n";
        assert_eq!(charged("later", &files, as_file), plain(4));

        let as_directory = "- !include_dir_list dir\n- !include_dir_list dir\n";
        assert_eq!(charged("documents", &files, as_directory), plain(6));
    }
}
