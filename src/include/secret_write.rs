//! Writing edits inside the value of a `!secret` back to its `secrets.yaml`.
//!
//! An included file is one node of the tree, so it is written from that node.
//! A `secrets.yaml` is not: the tree holds a copy of each entry a `!secret`
//! asked for, and nothing of the rest. So the file is composed again from the
//! text the load read, the edited entries are put in, and the result is written
//! into that text like any other edit.

use std::collections::btree_map::{BTreeMap, Entry};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::display::{shown, shown_path};
use crate::encode::NullStyle;
use crate::fallible::OutOfMemory;
use crate::roundtrip::anchors::{alias_bindings, first_rebound_alias};
use crate::roundtrip::ast::{NodeStyle, SecretOrigin, SecretsText, YamlNode, YamlNodeKind};
use crate::roundtrip::composer::compose_with_file_id;
use crate::roundtrip::document::edited_below;
use crate::roundtrip::emit::{
    collect_secret_uses, edited_include_files, emit_changed_documents_in_place,
    emit_changed_documents_with, emit_roundtrip_all_with, in_line_break_of, with_ending_of,
    without_added_line_break, RenderedFile, SecretUse, WrittenFile,
};
use crate::roundtrip::splice::{
    first_line_break, has_marker_line, line_start_of, lines_with_offsets, replace_in_source,
};
use crate::scanner::{ScanError, ScanErrorKind};

use super::{kind_of, read_inside, unstorable_edit, IncludeError, IncludeErrorKind};

/// The `secrets.yaml` files to write, by `file_id`.
#[derive(Debug, Clone, Default)]
pub struct SecretEdits(BTreeMap<u32, EditedSecrets>);

/// One `secrets.yaml` to write.
#[derive(Debug, Clone)]
struct EditedSecrets {
    file: Arc<SecretsText>,
    /// The new value of each edited secret, by its position among the entries
    /// of the file. Empty when every edit an earlier save wrote was set back.
    values: BTreeMap<usize, YamlNode>,
    /// The uses each of those values was taken from, by
    /// [`SecretUse::place`].
    edited_at: BTreeMap<usize, Vec<(u32, usize, u64)>>,
    /// Whether an `!include` of this file was edited as well, now or when
    /// an earlier save wrote it. That include has a say in what the file
    /// holds from then on, also once its edit is set back.
    included: bool,
}

/// The secrets edits to `nodes` changed, on top of the ones in `saved`, which
/// an earlier save wrote.
///
/// A secret used in several places is written as its edited one has it: the
/// others still hold the value from before. Two edited ones have to agree.
pub fn secret_edits(
    nodes: &[YamlNode],
    file_map: &[PathBuf],
    saved: &SecretEdits,
) -> Result<SecretEdits, IncludeError> {
    let uses = collect_secret_uses(nodes).map_err(|edit| unstorable_edit(&edit))?;
    let mut edits = saved.clone();

    // A use that an earlier save took a value from says itself what the
    // secret holds now: its edit, or the value from the load once more when
    // the edit was set back. So does a use that is edited now. Any other
    // one still holds the value from the load, which is not what that save
    // wrote.
    let says_the_value = |secret: &SecretUse| {
        let origin = secret.origin;
        let saved_from_it = saved.0.get(&origin.file.file_id).is_some_and(|edited| {
            edited
                .edited_at
                .get(&origin.entry)
                .is_some_and(|places| places.contains(&secret.place()))
        });
        secret.modified() || saved_from_it
    };
    for secret in uses.iter().filter(|secret| says_the_value(secret)) {
        let origin = secret.origin;
        if let Some(edited) = edits.0.get_mut(&origin.file.file_id) {
            edited.values.remove(&origin.entry);
            edited.edited_at.remove(&origin.entry);
        }
    }

    // Each file as it was read, composed once for all the edits in it. A use
    // that was set back takes part too: it has to agree with the edited ones.
    let mut files: BTreeMap<u32, Vec<YamlNode>> = BTreeMap::new();
    for secret in uses.iter().filter(|secret| says_the_value(secret)) {
        let SecretOrigin {
            file,
            entry,
            has_alias,
        } = secret.origin;
        let path = path_of(file, file_map);
        let roots = match files.entry(file.file_id) {
            Entry::Occupied(composed) => composed.into_mut(),
            Entry::Vacant(slot) => slot.insert(compose(file, path)?),
        };
        let Some((name, loaded)) = entry_of(roots, *entry) else {
            continue;
        };
        if *has_alias {
            return Err(refusal(
                path,
                format!(
                    "the secret '{}' in '{}' is written with an alias or a merge key; \
                     write-back cannot tell which part of the file an edit to it belongs to",
                    shown(&name),
                    shown_path(path)
                ),
            ));
        }

        let value = secret.in_place_of(loaded);
        let edited = edits
            .0
            .entry(file.file_id)
            .or_insert_with(|| EditedSecrets {
                file: Arc::clone(file),
                values: BTreeMap::new(),
                edited_at: BTreeMap::new(),
                included: false,
            });
        edited
            .edited_at
            .entry(*entry)
            .or_default()
            .push(secret.place());
        if let Some(earlier) = edited.values.get(entry) {
            if rendered(earlier)? != rendered(&value)? {
                return Err(refusal(
                    path,
                    format!(
                        "the secret '{}' in '{}' is used more than once with conflicting \
                         edits; write-back cannot store two different versions of one secret",
                        shown(&name),
                        shown_path(path)
                    ),
                ));
            }
            continue;
        }
        edited.values.insert(*entry, value);
    }

    let included = edited_include_files(nodes).map_err(|edit| unstorable_edit(&edit))?;
    for edited in edits.0.values_mut() {
        let path = path_of(&edited.file, file_map);
        let is_this_file =
            |file_id: &u32| file_map.get(*file_id as usize).is_some_and(|at| at == path);
        edited.included |= included.iter().any(is_this_file);
    }
    Ok(edits)
}

impl SecretEdits {
    /// Whether there is an edit for the `secrets.yaml` at `path`.
    pub fn has_file(&self, path: &Path, file_map: &[PathBuf]) -> bool {
        self.0
            .values()
            .any(|edited| path_of(&edited.file, file_map) == path)
    }

    /// Whether an `!include` of the `secrets.yaml` at `path` has a say in
    /// what it holds: one that is edited, or was when a save wrote the file.
    pub fn heard_an_include(&self, path: &Path, file_map: &[PathBuf]) -> bool {
        self.0
            .values()
            .any(|edited| edited.included && path_of(&edited.file, file_map) == path)
    }

    /// Take over what `written` holds for the `secrets.yaml` at `path`, which
    /// was just written from it. Each file is taken over as it is written,
    /// so a write that fails further on does not leave this one behind.
    pub fn keep_written(&mut self, written: &Self, path: &Path, file_map: &[PathBuf]) {
        for (file_id, edited) in &written.0 {
            if path_of(&edited.file, file_map) == path {
                self.0.insert(*file_id, edited.clone());
            }
        }
    }

    /// Refuse to write over a `secrets.yaml` among `targets` that another
    /// program changed: it is written from the text of the load, so what was
    /// added since would be lost. `saved` is what this document wrote itself.
    ///
    /// Read the way the load does, inside `base` only.
    pub fn refuse_stale<'a>(
        &self,
        file_map: &[PathBuf],
        base: Option<&Path>,
        saved: &HashMap<PathBuf, Vec<u8>>,
        targets: impl IntoIterator<Item = &'a PathBuf>,
    ) -> Result<(), IncludeError> {
        for path in targets {
            let mut files = self.0.values().map(|edited| &edited.file);
            let Some(file) = files.find(|file| path_of(file, file_map) == path) else {
                continue;
            };
            let expected = saved.get(path).map_or(file.text.as_bytes(), Vec::as_slice);

            let on_disk = dunce::canonicalize(path)
                .ok()
                .zip(base)
                .and_then(|(canonical, base)| read_inside(&canonical, base).ok());
            if on_disk.is_none_or(|text| text.as_bytes() != expected) {
                return Err(refusal(
                    path,
                    format!(
                        "'{}' changed since it was loaded, or can no longer be read; \
                         load the document again to edit its secrets",
                        shown_path(path)
                    ),
                ));
            }
        }
        Ok(())
    }

    /// Each file with its edits in it.
    pub(super) fn written(&self, file_map: &[PathBuf]) -> Result<Vec<RenderedFile>, IncludeError> {
        self.0
            .iter()
            .map(|(file_id, edited)| {
                let bytes = edited.written(path_of(&edited.file, file_map))?;
                Ok((*file_id, WrittenFile::from_tree(bytes)))
            })
            .collect()
    }
}

impl EditedSecrets {
    /// The file with the edited secrets in it, and the rest as it was read.
    fn written(&self, path: &Path) -> Result<Vec<u8>, IncludeError> {
        let text = &self.file.text;
        let mut roots = compose(&self.file, path)?;
        for (entry, value) in &self.values {
            replace_secret(&mut roots, *entry, value, path)?;
        }

        let spliced = replace_in_source(&roots, text, 0, NullStyle::Null)?;
        let rebuilt = spliced.is_none();
        let written = match spliced {
            Some(written) => without_added_line_break(written, text, &roots),
            None => {
                let written = emit_changed_documents_in_place(&roots, NullStyle::Null)?;
                with_ending_of(written, Some(text), &roots)?
            }
        };
        let written = in_line_break_of(written, Some(text))?;

        // The document and the file order the secrets their own way, so an
        // alias made in one secret of an anchor in another can end up above
        // it. Nothing is written that would not load again.
        let written =
            String::from_utf8(written).map_err(|error| refusal(path, error.to_string()))?;
        let reread = self.compose(&written).map_err(|error| {
            if error.kind == ScanErrorKind::OutOfMemory {
                return OutOfMemory.into();
            }
            refusal(
                path,
                format!(
                    "'{}' would no longer load with the edits to its secrets: {}",
                    shown_path(path),
                    error.message
                ),
            )
        })?;

        if rebuilt {
            if let Some(kept) = self.with_other_entries_as_read(&written, &reread, path)? {
                return Ok(kept.into_bytes());
            }
        }
        Ok(written.into_bytes())
    }

    /// `rebuilt`, the file written from its tree, with every entry that was
    /// not edited as the file has it: a rebuild spaces flow collections its
    /// own way in all of them.
    ///
    /// `None` where the entries are not on lines of their own, or where the
    /// lines put together do not read as the rebuilt file does.
    fn with_other_entries_as_read(
        &self,
        rebuilt: &str,
        reread: &[YamlNode],
        path: &Path,
    ) -> Result<Option<String>, IncludeError> {
        let text = &self.file.text;
        let loaded = compose(&self.file, path)?;
        let (Some(old), Some(new)) = (entry_starts(text, &loaded), entry_starts(rebuilt, reread))
        else {
            return Ok(None);
        };
        if old.len() != new.len() {
            return Ok(None);
        }

        // What ends the document, and any other behind it, is no part of the
        // last entry.
        let old_end = document_end(text, old.last().copied());
        let new_end = document_end(rebuilt, new.last().copied());

        let mut kept = text[..old.first().copied().unwrap_or(old_end)].to_owned();
        for entry in 0..old.len() {
            let (source, starts, last_end) = if self.values.contains_key(&entry) {
                (rebuilt, &new, new_end)
            } else {
                (text.as_ref(), &old, old_end)
            };
            let end = starts.get(entry + 1).copied().unwrap_or(last_end);
            kept.push_str(&source[starts[entry]..end]);
        }

        let behind = &text[old_end..];
        if !behind.is_empty() && !kept.ends_with(['\n', '\r']) {
            kept.push_str(first_line_break(text));
        }
        kept.push_str(behind);

        let Ok(kept_roots) = self.compose(&kept) else {
            return Ok(None);
        };
        let same = emit_roundtrip_all_with(&kept_roots, NullStyle::Null)?
            == emit_roundtrip_all_with(reread, NullStyle::Null)?;
        Ok(same.then_some(kept))
    }

    /// `text`, a new version of the file, read the way the file was.
    fn compose(&self, text: &str) -> Result<Vec<YamlNode>, ScanError> {
        compose_with_file_id(text, self.file.file_id, self.file.options)
    }
}

/// Where the line of each entry of the file `text` starts, or `None` when the
/// file is not a block mapping.
fn entry_starts(text: &str, roots: &[YamlNode]) -> Option<Vec<usize>> {
    let root = roots.first()?;
    let YamlNodeKind::Mapping(pairs) = &root.kind else {
        return None;
    };
    if root.style == NodeStyle::Flow {
        return None;
    }
    let starts = pairs
        .iter()
        .map(|(key, _)| line_start_of(text, key.span.offset));
    Some(starts.collect())
}

/// Where the document whose last entry starts at `last` ends in `text`: at the
/// marker line (`...` or `---`) behind it, or at the end of the text.
fn document_end(text: &str, last: Option<usize>) -> usize {
    let start = last.unwrap_or(0);
    lines_with_offsets(&text[start..], start)
        .find(|(_, line)| line.starts_with(['-', '.']) && has_marker_line(line.as_bytes()))
        .map_or(text.len(), |(offset, _)| offset)
}

/// Put `value` in the place of the secret at `entry`, unless that takes an
/// anchor away that an alias elsewhere in the file refers to. The document
/// has no such alias to check an edit against.
fn replace_secret(
    roots: &mut [YamlNode],
    entry: usize,
    value: &YamlNode,
    path: &Path,
) -> Result<(), IncludeError> {
    let Some((name, loaded)) = entry_of(roots, entry) else {
        return Ok(());
    };
    let replaced = edited_below(loaded);
    let defined = last_definitions(loaded);
    let before = alias_bindings(&roots[0], &replaced);

    let Some((_, slot)) = entry_of(roots, entry) else {
        return Ok(());
    };
    if let Some(alias) = first_alias_of_an_anchor_outside(value) {
        return Err(refusal(
            path,
            format!(
                "the alias '*{}' inside the secret '{}' in '{}' refers to an anchor \
                 outside that secret; write-back cannot store it",
                shown(alias),
                shown(&name),
                shown_path(path)
            ),
        ));
    }
    *slot = value.clone();
    let replacing = edited_below(slot);
    let rebound = |alias: &str, line: u32| {
        refusal(
            path,
            format!(
                "the edit to the secret '{}' in '{}' changes what the alias '*{}' on \
                 line {} refers to; write-back cannot store it",
                shown(&name),
                shown_path(path),
                shown(alias),
                line + 1
            ),
        )
    };

    if let Some(alias) = first_rebound_alias(&roots[0], &replacing, &before) {
        return Err(rebound(&alias.name, alias.span.line));
    }

    // The check above takes every anchor inside the secret for the same one
    // before and after. An alias further down means the last of its name, so
    // that has to be on the same node of the file as before. A node an edit
    // made is never taken for one: nothing tells which it came in place of.
    let moved: Vec<_> = last_definitions(roots_entry(roots, entry))
        .into_iter()
        .filter(|(anchor, offset)| *offset == 0 || defined.get(anchor) != Some(offset))
        .map(|(anchor, _)| anchor)
        .collect();
    match first_alias_outside(&roots[0], entry, &moved) {
        None => Ok(()),
        Some(alias) => Err(rebound(alias.0, alias.1)),
    }
}

/// The value of the secret at `entry`, which the caller knows is there.
fn roots_entry(roots: &[YamlNode], entry: usize) -> &YamlNode {
    match &roots[0].kind {
        YamlNodeKind::Mapping(pairs) => &pairs[entry].1,
        _ => &roots[0],
    }
}

/// Where the node that the last definition of each anchor name inside
/// `value` is on starts in the file, or `0` for a node an edit made. The
/// anchor on `value` itself stays on its position, so it is left out.
fn last_definitions(value: &YamlNode) -> BTreeMap<String, usize> {
    fn collect(node: &YamlNode, found: &mut BTreeMap<String, usize>) {
        // Grow the native stack on demand. See [`crate::stack`].
        crate::stack::guard(|| {
            // An anchor names its node once the node is complete, so the one
            // on a collection comes after those inside it.
            let mut visit = |child: &YamlNode| {
                collect(child, found);
                if let Some(anchor) = child.anchor() {
                    found.insert(anchor.to_owned(), child.span.offset);
                }
            };
            match &node.kind {
                YamlNodeKind::Mapping(pairs) => {
                    for (key, value) in pairs {
                        visit(key);
                        visit(value);
                    }
                }
                YamlNodeKind::Sequence(items) => items.iter().for_each(visit),
                _ => {}
            }
        });
    }

    let mut found = BTreeMap::new();
    collect(value, &mut found);
    found
}

/// The name of the first alias inside `value` that does not mean an anchor
/// written inside it. The file reads such an alias as the last anchor of
/// that name above it, and the document as the last one in its own order.
/// The two put the secrets in a different order, so they can disagree.
fn first_alias_of_an_anchor_outside(value: &YamlNode) -> Option<&str> {
    fn find<'a>(node: &'a YamlNode, defined: &mut Vec<&'a str>) -> Option<&'a str> {
        // Grow the native stack on demand. See [`crate::stack`].
        crate::stack::guard(|| {
            let outside = match &node.kind {
                YamlNodeKind::Alias(name) => {
                    (!defined.contains(&name.as_str())).then_some(name.as_str())
                }
                YamlNodeKind::Mapping(pairs) => pairs
                    .iter()
                    .find_map(|(key, value)| find(key, defined).or_else(|| find(value, defined))),
                YamlNodeKind::Sequence(items) => items.iter().find_map(|item| find(item, defined)),
                _ => None,
            };
            defined.extend(node.anchor());
            outside
        })
    }

    find(value, &mut Vec::new())
}

/// The name and line of the first alias of one of `anchors` in the file read
/// as `root`, below the secret at `entry`. An anchor of that name written in
/// between takes the alias over, so the name is done with from there on.
fn first_alias_outside<'a>(
    root: &'a YamlNode,
    entry: usize,
    anchors: &[String],
) -> Option<(&'a str, u32)> {
    fn find<'a>(node: &'a YamlNode, anchors: &mut Vec<&str>) -> Option<(&'a str, u32)> {
        // Grow the native stack on demand. See [`crate::stack`].
        crate::stack::guard(|| {
            let found = match &node.kind {
                YamlNodeKind::Alias(name) => anchors
                    .contains(&name.as_str())
                    .then_some((name.as_str(), node.span.line)),
                YamlNodeKind::Mapping(pairs) => pairs
                    .iter()
                    .find_map(|(key, value)| find(key, anchors).or_else(|| find(value, anchors))),
                YamlNodeKind::Sequence(items) => items.iter().find_map(|item| find(item, anchors)),
                _ => None,
            };

            // An anchor names its node once the node is complete.
            if let Some(anchor) = node.anchor() {
                anchors.retain(|name| *name != anchor);
            }
            found
        })
    }

    let YamlNodeKind::Mapping(pairs) = &root.kind else {
        return None;
    };
    let mut anchors: Vec<&str> = anchors.iter().map(String::as_str).collect();

    // An alias means an anchor written before it, so one above the secret
    // never meant an anchor in it.
    pairs
        .iter()
        .skip(entry + 1)
        .find_map(|(key, value)| find(key, &mut anchors).or_else(|| find(value, &mut anchors)))
}

/// The name and the value of the secret at `entry` of a file read as `roots`.
fn entry_of(roots: &mut [YamlNode], entry: usize) -> Option<(String, &mut YamlNode)> {
    let YamlNodeKind::Mapping(pairs) = &mut roots.first_mut()?.kind else {
        return None;
    };
    let (key, value) = pairs.get_mut(entry)?;
    Some((super::scalar_text(key)?, value))
}

/// `file` as the load composed it.
fn compose(file: &SecretsText, path: &Path) -> Result<Vec<YamlNode>, IncludeError> {
    compose_with_file_id(&file.text, file.file_id, file.options).map_err(|error| IncludeError {
        kind: kind_of(&error),
        ..refusal(path, error.message)
    })
}

/// `value` written on its own, to tell whether two edits agree.
fn rendered(value: &YamlNode) -> Result<Vec<u8>, OutOfMemory> {
    emit_changed_documents_with(std::slice::from_ref(value), NullStyle::Null)
}

fn path_of<'a>(file: &SecretsText, file_map: &'a [PathBuf]) -> &'a Path {
    file_map
        .get(file.file_id as usize)
        .map_or(Path::new("secrets.yaml"), PathBuf::as_path)
}

/// The error for an edit that cannot go into the `secrets.yaml` at `path`.
fn refusal(path: &Path, message: String) -> IncludeError {
    IncludeError {
        kind: IncludeErrorKind::Invalid,
        message,
        path: Some(path.to_path_buf()),
        include_stack: Vec::new(),
        span: None,
    }
}
