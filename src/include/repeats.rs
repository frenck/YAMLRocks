//! The node budget of files a load includes, and secrets it uses, more than
//! once.
//!
//! A file included many times is an alias used many times: a few bytes of
//! input repeat everything the file holds. So it is charged like one, to the
//! same [`MAX_NODES`] budget. The first time a load expands a file is free, as
//! an anchor's definition is: that is real input. Every time after that is
//! charged all it expands to, its own includes and aliases written out.
//!
//! A secret used many times is no different, and is charged the same way.

use std::collections::hash_map::Entry;
use std::path::{Path, PathBuf};

use crate::decode::too_many_nodes;
use crate::display::shown_path;
use crate::limits::MAX_NODES;
use crate::roundtrip::anchors::build_anchor_map;
use crate::roundtrip::ast::{SecretOrigin, YamlNode};
use crate::scanner::Span;

use super::{IncludeError, IncludeErrorKind, IncludeResolver, Inclusion};

/// How many nodes the document `root` expands to, its includes resolved and
/// every alias written out.
///
/// A read of the tree charges the aliases it meets once more. Taking them out
/// here for that would need to know which documents a read comes by, and the
/// ones it skips (a later document that is only kept, a root a directory
/// drops) would then go uncharged. So a repeat is charged in full.
fn expanded_nodes(root: &YamlNode) -> usize {
    build_anchor_map(std::slice::from_ref(root)).expanded_size(root)
}

/// What a file expands to, once a repeat of it was counted: when only its
/// first document is resolved, and when all of them are.
pub(super) type FileCounts = [Option<usize>; 2];

/// One expansion of a file, from before it is read until it is resolved.
pub(super) struct FileExpansion {
    /// Whether the load expanded the file before. The first time is free.
    repeat: bool,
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
                repeat: false,
                every_document,
            });
        };

        let known = counts[usize::from(every_document)].unwrap_or_default();
        self.check_node_budget(self.repeated.saturating_add(known), path, span, stack)?;
        Ok(FileExpansion {
            repeat: true,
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
        if !expansion.repeat {
            return Ok(());
        }

        // Counted at the first repeat and kept for the next ones, so a file
        // included once never pays for a count.
        let counts = self.expanded_files.entry(path.to_path_buf()).or_default();
        let count = counts[usize::from(expansion.every_document)]
            .get_or_insert_with(|| documents.map(expanded_nodes).fold(0, usize::saturating_add));

        // A file included inside this one charged itself already, and most of
        // it is in this count again. It is charged twice on purpose: what it
        // keeps next to its root, and what a directory drops of it, is not in
        // this count, and taking the overlap out exactly is easy to get wrong
        // in the direction that lets a load through.
        self.repeated = self.repeated.saturating_add(*count);
        self.check_node_budget(self.repeated, path, span, stack)
    }

    /// Charge a use of the secret at `origin` in the `secrets.yaml` read from
    /// `file`, which resolved to `value`, at the `!secret` directive at
    /// `directive`. A secret is an alias in all but name, so one past the
    /// budget raises what an alias past it does.
    pub(super) fn charge_secret(
        &mut self,
        file: PathBuf,
        origin: &SecretOrigin,
        value: &YamlNode,
        directive: Span,
        stack: &[Inclusion],
    ) -> Result<(), IncludeError> {
        let repeated = match self.used_secrets.entry((file, origin.entry)) {
            // The first use of a secret is real input, but for what its
            // aliases repeat: other secrets can name the same anchors, each
            // of them for the first time. So a secret that holds an alias is
            // charged in full from its first use on.
            Entry::Vacant(first_use) => {
                let charged = origin.has_alias.then(|| expanded_nodes(value));
                first_use.insert(charged);
                charged.unwrap_or_default()
            }
            // Counted at the second use and kept for the next ones, so a
            // secret used once never pays for a count.
            Entry::Occupied(used) => *used.into_mut().get_or_insert_with(|| expanded_nodes(value)),
        };

        self.repeated = self.repeated.saturating_add(repeated);
        if self.repeated <= MAX_NODES {
            return Ok(());
        }

        Err(self.error_at(
            IncludeErrorKind::Parse,
            too_many_nodes(directive).message,
            directive,
            stack,
        ))
    }

    /// The nodes the repeats of a file or a secret were charged, for a read of
    /// the resolved tree to continue the budget from (see
    /// [`AnchorMap::with_expanded`](crate::roundtrip::anchors::AnchorMap::with_expanded)).
    pub fn repeated_nodes(&self) -> usize {
        self.repeated
    }

    /// Refuse the file at `path` when it brings the nodes charged to `charged`,
    /// past [`MAX_NODES`].
    fn check_node_budget(
        &self,
        charged: usize,
        path: &Path,
        span: Span,
        stack: &[Inclusion],
    ) -> Result<(), IncludeError> {
        if charged <= MAX_NODES {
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

    use super::IncludeResolver;
    use crate::include::ResolveTags;

    /// What loading `root` next to `files` charges for repeats, its includes
    /// and secrets resolved. `test` names the directory the files are written
    /// to.
    fn charged(test: &str, files: &[(&str, &str)], root: &str) -> usize {
        let dir: PathBuf =
            std::env::temp_dir().join(format!("yamlrocks-repeats-{test}-{}", std::process::id()));
        for (name, content) in files {
            let path = dir.join(name);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, content).unwrap();
        }

        let tags = ResolveTags {
            includes: true,
            secrets: true,
            ..ResolveTags::default()
        };
        let mut resolver = IncludeResolver::new(&dir, tags);
        let loaded = resolver.load_str(root, None);
        fs::remove_dir_all(&dir).ok();
        loaded.unwrap();
        resolver.repeated
    }

    #[test]
    fn only_the_repeats_of_a_file_are_charged() {
        // The sequence and its three items.
        let files = [("four.yaml", "[1, 2, 3]\n"), ("other.yaml", "[1, 2]\n")];

        let once = "a: !include four.yaml\nb: !include other.yaml\n";
        assert_eq!(charged("once", &files, once), 0);

        let thrice = "[!include four.yaml, !include four.yaml, !include four.yaml]\n";
        assert_eq!(charged("thrice", &files, thrice), 8);
    }

    #[test]
    fn only_the_repeats_of_a_secret_are_charged() {
        // `list` is a sequence and its three items, `text` a single node.
        // `both` is the three nodes of `&a` and its alias written out.
        let secrets = "list: [1, 2, 3]\ntext: hunter2\nboth: [&a [1, 2], *a]\n";
        let files = [("secrets.yaml", secrets)];

        let once = "a: !secret list\nb: !secret text\n";
        assert_eq!(charged("secret-once", &files, once), 0);

        let thrice = "[!secret list, !secret list, !secret list, !secret text]\n";
        assert_eq!(charged("secret-thrice", &files, thrice), 8);

        // A secret that holds an alias is charged from its first use on.
        let aliased = "[!secret both, !secret both]\n";
        assert_eq!(charged("secret-aliased", &files, aliased), 14);
    }

    #[test]
    fn secrets_that_name_one_anchor_are_each_charged() {
        // Each of them is the sequence and its three items, for an alias.
        let secrets = "base: &a [1, 2, 3]\none: *a\ntwo: *a\n";
        let files = [("secrets.yaml", secrets)];

        let each_once = "[!secret one, !secret two, !secret base]\n";
        assert_eq!(charged("secret-anchor", &files, each_once), 8);
    }

    #[cfg(unix)]
    #[test]
    fn links_to_one_secrets_file_hold_the_same_secrets() {
        let dir =
            std::env::temp_dir().join(format!("yamlrocks-repeats-links-{}", std::process::id()));
        fs::create_dir_all(dir.join("a")).unwrap();
        fs::write(dir.join("secrets.yaml"), "list: [1, 2, 3]\n").unwrap();
        fs::write(dir.join("a/uses.yaml"), "x: !secret list\n").unwrap();
        std::os::unix::fs::symlink("../secrets.yaml", dir.join("a/secrets.yaml")).unwrap();

        let tags = ResolveTags {
            includes: true,
            secrets: true,
            ..ResolveTags::default()
        };
        let mut resolver = IncludeResolver::new(&dir, tags);
        let loaded = resolver.load_str("[!secret list, !include a/uses.yaml]\n", None);
        fs::remove_dir_all(&dir).ok();
        loaded.unwrap();

        // The file is read through the link and by its own name: one secret,
        // used twice.
        assert_eq!(resolver.repeated, 4);
    }

    #[test]
    fn a_secret_in_a_repeated_file_is_charged_on_top() {
        let files = [
            ("secrets.yaml", "list: [1, 2, 3]\n"),
            ("uses.yaml", "x: !secret list\n"),
        ];

        // The repeat of the file is its mapping, its key and the four nodes of
        // the secret. The second use of the secret is charged its four as well.
        let twice = "[!include uses.yaml, !include uses.yaml]\n";
        assert_eq!(charged("secret-in-file", &files, twice), 10);
    }

    #[test]
    fn an_alias_in_a_repeat_is_charged_what_it_expands_to() {
        // Six nodes are written next to the two aliases, which bring in four
        // each. A read charges those eight once more, which errs on the side
        // of refusing.
        let files = [("alias.yaml", "- &a [1, 2, 3]\n- 4\n- *a\n- *a\n")];
        let twice = "- !include alias.yaml\n- !include alias.yaml\n";

        assert_eq!(charged("alias", &files, twice), 14);
    }

    #[test]
    fn a_file_inside_a_repeat_is_charged_on_top() {
        // The outer file is a mapping, its key, and the four nodes of the
        // inner one, which is a repeat of its own there.
        let files = [
            ("outer.yaml", "x: !include four.yaml\n"),
            ("four.yaml", "[1, 2, 3]\n"),
        ];

        // The inner file charges its four, and the outer one its six on top.
        let twice = "- !include outer.yaml\n- !include outer.yaml\n";
        assert_eq!(charged("nested", &files, twice), 10);

        let another_route = "- !include outer.yaml\n- !include four.yaml\n";
        assert_eq!(charged("route", &files, another_route), 4);
    }

    #[test]
    fn a_file_a_directory_reads_as_well_is_a_repeat() {
        let files = [("dir/four.yaml", "[1, 2, 3]\n"), ("dir/two.yaml", "[1]\n")];

        let both = "- !include dir/four.yaml\n- !include_dir_merge_list dir\n";
        assert_eq!(charged("directory", &files, both), 4);
    }

    #[test]
    fn an_alias_in_a_document_that_is_only_kept_stays_charged() {
        // One node, and a later document of nine with its alias written out.
        // No read comes by that document, so its alias is charged here or not
        // at all.
        let files = [("kept.yaml", "1\n---\n- &a [1, 2, 3]\n- *a\n")];
        let twice = "- !include kept.yaml\n- !include kept.yaml\n";

        assert_eq!(charged("kept", &files, twice), 10);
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
        assert_eq!(charged("later", &files, as_file), 4);

        // The file in it has charged its own four by then.
        let as_directory = "- !include_dir_list dir\n- !include_dir_list dir\n";
        assert_eq!(charged("documents", &files, as_directory), 10);
    }
}
