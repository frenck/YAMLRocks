//! Upgrade a round-trip AST from YAML 1.1 to canonical YAML 1.2.
//!
//! Scalars whose type differs between the two schemas (the classic cases being
//! `yes`/`no`/`on`/`off` booleans and `0777`-style octals) are rewritten to
//! their canonical 1.2 spelling and marked modified, so re-emitting the document
//! produces valid 1.2 while preserving comments, layout, and everything that did
//! not need changing.

use std::collections::HashSet;
use std::ops::Range;

use crate::emit_util::canonical_float;
use crate::parser::{EventKind, Parser};
use crate::resolver::{bigint, ResolvedValue, Schema};
use crate::scanner::ScalarStyle;
use crate::version::declared_version;

use super::ast::{
    DocumentLayout, DocumentText, EmptyDocument, IncludeSource, Included, IncludedDirectory,
    IncludedStream, NodeTag, SourcePlace, YamlNode, YamlNodeKind,
};
use super::emit::local_modified;
use super::source_text::FileSources;
use super::value::assigned_string_style;

/// Rewrite 1.1-only scalar spellings to canonical 1.2 across the document.
/// `schema` is the 1.1 reading schema (spec or PyYAML), so under PyYAML-compat
/// bare `y`/`n` are not booleans and are left untouched.
///
/// A document of the stream with a `%YAML` directive of its own is read under
/// the schema that directive picks instead (see [`YamlNode::document_schema`]),
/// so one already declared `%YAML 1.2` keeps its meaning and is left as is.
///
/// Included content is upgraded under the schema of the document that
/// includes it, the one it is read under, and its file's `%YAML` directive is
/// restamped only when that schema is 1.1 (see [`restamp_included_stream`]).
pub fn upgrade_to_yaml_1_2(nodes: &mut [YamlNode], schema: Schema) {
    for node in nodes {
        let document_schema = node.document_schema(schema);
        upgrade_node(node, document_schema, schema);
    }
}

/// Declare every document of an upgraded stream `%YAML 1.2`, returning
/// whether any document changed. `nodes` are the stream's roots, carrying
/// the empty documents around them, and `rootless` the empty documents of a
/// stream without a root.
///
/// A `%YAML` directive covers only the document it opens, so stamping the
/// stream's first document leaves a later one to be read under the caller's
/// options, which for an upgraded file are often still 1.1. Each document
/// that does not already declare 1.2 gets the directive: an existing `%YAML`
/// has its version rewritten in place, keeping any comment on its line, and
/// otherwise `%YAML 1.2` goes first. The emitter closes the document before
/// it with `...`.
///
/// The document that opens the stream is skipped: the byte-level stamp on
/// the whole output (see `stamp_yaml_1_2`) declares it, keeping the comments
/// and byte order mark above it where they are.
pub fn stamp_documents_yaml_1_2(nodes: &mut [YamlNode], rootless: &mut [EmptyDocument]) -> bool {
    let mut stamper = Stamper {
        opened: false,
        included_under: None,
        changed: false,
    };

    for document in rootless {
        stamper.empty_document(document);
    }
    stamper.roots(nodes);
    stamper.changed
}

/// Upgrade the parts of the files an include directive read that are not in
/// the tree, and restamp their `%YAML` directives: every file along a chain
/// of includes, and every document of every file a directory include read.
/// The content in the tree is upgraded by the caller under `parent`, the
/// schema of the document that includes it.
fn upgrade_include_streams(source: &mut IncludeSource, parent: Schema, options: Schema) {
    match source.included.as_deref_mut() {
        Some(Included::File(stream)) => {
            upgrade_included_stream(stream, parent, options);
            if let Some(inner) = &mut stream.root_directive {
                upgrade_include_streams(inner, parent, options);
            }
        }
        Some(Included::Directory(directory)) => {
            for member in &mut directory.members {
                for document in &mut member.documents {
                    upgrade_included_stream(&mut document.stream, parent, options);

                    let DocumentLayout::Merged { shell, .. } = &mut document.layout else {
                        continue;
                    };
                    if let Some(inner) = shell.source_mut() {
                        upgrade_include_streams(inner, parent, options);
                    }
                }
            }
        }
        Some(Included::Secret(_)) | None => {}
    }
}

/// Upgrade an included file's later documents and restamp its `%YAML`
/// directives, see [`restamp_included_stream`].
fn upgrade_included_stream(stream: &mut IncludedStream, parent: Schema, options: Schema) {
    upgrade_later_documents(stream, options);
    restamp_included_stream(stream, parent, options);
}

/// Bring the `%YAML` directives of an included file up to date with its
/// upgraded content, marking the file for rewrite when one changed. A
/// directive is rewritten to 1.2 only for a document upgraded under a 1.1
/// schema, keeping any comment on its line, so a file is never declared 1.2
/// with content it does not hold.
///
/// The first document is the one in the tree, read and upgraded under
/// `parent`, the schema of the document that includes it, whatever the file
/// declares. The rest of the file is not in the tree: each of its documents
/// is upgraded under its own directive, or under `options` without one (see
/// [`upgrade_later_documents`]).
///
/// A document that declares no version is left without one: the upgraded
/// spellings read the same under either version, and stamping every included
/// file would rewrite files that never declared a version at all.
fn restamp_included_stream(stream: &mut IncludedStream, parent: Schema, options: Schema) {
    // No byte-level stamp covers an included file, so its first document is
    // handled here too.
    let mut stamper = Stamper {
        opened: true,
        included_under: Some(options),
        changed: false,
    };

    if let Some(empty) = stream.empty_documents.as_deref_mut() {
        for document in empty.before.iter_mut().chain(&mut empty.after) {
            stamper.empty_document(document);
        }
    }
    if parent.is_yaml_11() {
        stamper.first_directives(stream);
    }
    stamper.roots(&mut stream.later_documents);
    // A file with no root keeps all of its text as written, directives
    // included. Without content, every `%` line in it is a directive.
    if let Some(text) = &mut stream.rootless_text {
        stamper.text_directives(text, false);
    }

    if stamper.changed {
        stream.rewrite = true;
    }
}

/// Walks a stream's documents in order for [`stamp_documents_yaml_1_2`] and
/// [`restamp_included_stream`].
struct Stamper {
    /// Whether the document that opens the stream has gone by.
    opened: bool,
    /// For an included file, the schema the load's options select, which
    /// with its directive picks the schema a document outside the tree was
    /// upgraded under.
    /// `None` for the upgraded stream itself, every document of which is
    /// declared 1.2, with a directive added where it has none.
    included_under: Option<Schema>,
    /// Whether a document was stamped.
    changed: bool,
}

impl Stamper {
    /// Whether the next document is the one that opens the stream, which the
    /// byte-level stamp covers.
    fn opens_stream(&mut self) -> bool {
        !std::mem::replace(&mut self.opened, true)
    }

    /// Whether a document whose `%YAML` directive is `directive` (its text
    /// after the `%`) is restamped 1.2: one already declared 1.2 is not, and
    /// in an included file only one upgraded under a 1.1 schema is.
    fn restamps(&self, directive: &str) -> bool {
        let declared = declared_version(&[directive]);
        declared != Some((1, 2))
            && self
                .included_under
                .is_none_or(|options| options.for_document(declared).is_yaml_11())
    }

    /// Restamp the directives of an included file's first document, upgraded
    /// under a 1.1 schema: a version other than 1.2 becomes 1.2.
    fn first_directives(&mut self, stream: &mut IncludedStream) {
        let directives = &mut stream.directives;
        let Some(at) = directives
            .iter()
            .position(|text| declared_version(&[text]).is_some())
        else {
            return;
        };
        if declared_version(&[&directives[at]]) == Some((1, 2)) {
            return;
        }

        directives[at] = with_version_1_2(&directives[at]);
        if let Some(text) = stream.document_text.as_deref_mut() {
            stamp_document_text(text, stream.explicit_start);
        }
        self.changed = true;
    }

    /// Stamp each of `nodes`, document roots, and the empty documents around
    /// them, in stream order.
    fn roots(&mut self, nodes: &mut [YamlNode]) {
        for root in nodes {
            let mut empty_documents = root.take_empty_documents();
            if let Some(empty) = empty_documents.as_deref_mut() {
                for document in &mut empty.before {
                    self.empty_document(document);
                }
            }

            self.root(root);

            if let Some(empty) = empty_documents.as_deref_mut() {
                for document in &mut empty.after {
                    self.empty_document(document);
                }
            }
            root.set_empty_documents(empty_documents);
        }
    }

    fn root(&mut self, root: &mut YamlNode) {
        if self.opens_stream() {
            return;
        }

        // A directive needs the `---` after it.
        let had_marker = root.explicit_start;
        let mut directives = root.take_directives();
        let stamped = self.directives(&mut directives);
        root.set_directives(directives);
        if stamped {
            root.explicit_start = true;
            if let Some(text) = root.document_text_mut() {
                stamp_document_text(text, had_marker);
            }
        }
    }

    /// Stamp a document's directives, as [`YamlNode::directives`] holds them,
    /// returning whether they changed.
    fn directives(&mut self, directives: &mut Box<[String]>) -> bool {
        let existing = directives
            .iter()
            .position(|text| declared_version(&[text]).is_some());
        match existing {
            Some(at) => {
                if !self.restamps(&directives[at]) {
                    return false;
                }
                directives[at] = with_version_1_2(&directives[at]);
            }
            None if self.included_under.is_none() => {
                let stamp = std::iter::once("YAML 1.2".to_owned());
                *directives = stamp.chain(std::mem::take(directives)).collect();
            }
            None => return false,
        }

        self.changed = true;
        true
    }

    /// Stamp an empty document, kept as its verbatim text. A document that is
    /// not the first starts at its first directive or its `---`, so its
    /// directives are the `%` lines before the `---`, with comment and blank
    /// lines between them.
    fn empty_document(&mut self, document: &mut EmptyDocument) {
        if self.opens_stream() {
            return;
        }

        if self.text_directives(&mut document.text, true) {
            return;
        }

        if self.included_under.is_none() {
            // A byte order mark stays the first thing in the stream.
            document
                .text
                .insert_str(bom_length(&document.text), "%YAML 1.2\n");
            document.has_directives = true;
            self.changed = true;
        }
    }

    /// Restamp the `%YAML` directives in `text`, kept verbatim, returning
    /// whether it holds one. See [`restamp_text`].
    fn text_directives(&mut self, text: &mut String, first_only: bool) -> bool {
        let mut changed = false;
        let found = restamp_text(text, first_only, |directive| {
            let restamps = self.restamps(directive);
            changed |= restamps;
            restamps
        });

        self.changed |= changed;
        found
    }
}

/// Rewrite to 1.2 the version of each `%YAML` directive in `text`, kept
/// verbatim, that `restamps` picks, and return whether `text` holds one.
/// Directives are the `%` lines that start a line; with `first_only`, the
/// scan ends at the first `---` or `%YAML`, the one document's directives,
/// or at its first content line.
fn restamp_text(
    text: &mut String,
    first_only: bool,
    mut restamps: impl FnMut(&str) -> bool,
) -> bool {
    let mut found = false;
    // A byte order mark is not part of the first line's content, so a
    // `%YAML` right after one still starts that line.
    let mut line_start = bom_length(text);
    while line_start < text.len() {
        let rest = &text[line_start..];
        let content_len = rest.find(['\n', '\r']).unwrap_or(rest.len());
        let line = &rest[..content_len];
        if first_only && line.starts_with("---") {
            break;
        }

        // A bare document has no `---`, so its content follows the
        // directives directly. A `%` line inside that content, like one in a
        // multi-line quoted scalar, is text and not a directive. A line of
        // only spaces or tabs cannot start content, so it does not end the
        // scan, and neither does a stray `...` opening the stream.
        let directive_prefix = line.trim_matches([' ', '\t']).is_empty()
            || line.starts_with('%')
            || line.trim_start_matches([' ', '\t']).starts_with('#')
            || is_document_end_line(line);
        if first_only && !directive_prefix {
            break;
        }

        if let Some(directive) = line.strip_prefix('%') {
            if declared_version(&[directive]).is_some() {
                found = true;
                if restamps(directive) {
                    let stamped = with_version_1_2(directive);
                    text.replace_range(line_start + 1..line_start + content_len, &stamped);
                }
                if first_only {
                    break;
                }
            }
        }

        line_start += line_length(&text[line_start..]);
    }
    found
}

/// Bring the source text of a document the stamper declared 1.2 in line with
/// its directives, so the document can still be written as its text. The
/// `%YAML` it has is rewritten in place, keeping any comment on its line;
/// without one, `%YAML 1.2` goes first, past any stray `...` opening the
/// stream, with the `---` it needs when the document had none (`had_marker`).
fn stamp_document_text(text: &mut DocumentText, had_marker: bool) {
    if restamp_text(&mut text.own, true, |_| true) {
        return;
    }

    let stamp = if had_marker {
        "%YAML 1.2\n"
    } else {
        "%YAML 1.2\n---\n"
    };
    let at = past_opening_end_markers(&text.own);
    text.own.insert_str(at, stamp);
}

/// Where the document in `text` starts past the stray `...` markers that
/// open it, with the comment and blank lines among them. A directive only
/// opens a document after such a marker, never ahead of it.
fn past_opening_end_markers(text: &str) -> usize {
    let mut past_marker = 0;
    let mut line_start = 0;
    while line_start < text.len() {
        let line_len = line_length(&text[line_start..]);
        let line = text[line_start..line_start + line_len].trim_end_matches(['\n', '\r']);
        let blank_or_comment = line
            .trim_start_matches([' ', '\t'])
            .chars()
            .next()
            .is_none_or(|first| first == '#');
        if is_document_end_line(line) {
            past_marker = line_start + line_len;
        } else if !blank_or_comment {
            break;
        }

        line_start += line_len;
    }
    past_marker
}

/// Whether `line`, without its line break, is a `...` document end marker,
/// alone or before a comment.
fn is_document_end_line(line: &str) -> bool {
    line.strip_prefix("...")
        .is_some_and(|rest| rest.is_empty() || rest.starts_with([' ', '\t']))
}

/// The length of the byte order mark that opens `text`, if it has one.
fn bom_length(text: &str) -> usize {
    if text.starts_with('\u{feff}') {
        '\u{feff}'.len_utf8()
    } else {
        0
    }
}

/// The length of the first line of `text`, its line break included: `\n`,
/// `\r\n`, or a lone `\r`, which YAML also reads as a line break.
fn line_length(text: &str) -> usize {
    match text.find(['\n', '\r']) {
        Some(at) if text[at..].starts_with("\r\n") => at + 2,
        Some(at) => at + 1,
        None => text.len(),
    }
}

/// A `%YAML` directive's text (after its `%`) with its version replaced by
/// `1.2`, and everything around it, a comment included, kept as written.
fn with_version_1_2(directive: &str) -> String {
    let rest = directive.strip_prefix("YAML").unwrap_or(directive);
    let start = directive.len() - rest.trim_start().len();
    let token = &directive[start..];
    let end = start + token.find(char::is_whitespace).unwrap_or(token.len());

    let mut stamped = directive.to_owned();
    stamped.replace_range(start..end, "1.2");
    stamped
}

/// Upgrade the later documents of an included file (see
/// [`IncludedStream::later_documents`]). They are not part of the tree, but
/// they are written back with the file, so the file is rewritten when one
/// of them changed. Each reads under its own `%YAML` directive, if it has
/// one, and under `options_schema`, the one the load's options select,
/// otherwise.
fn upgrade_later_documents(stream: &mut IncludedStream, options_schema: Schema) {
    for document in &mut stream.later_documents {
        let schema = document.document_schema(options_schema);
        upgrade_node(document, schema, options_schema);
        if local_modified(document) {
            stream.rewrite = true;
        }
    }
}

/// Mark every file whose layout only the lenient PyYAML-compat reader accepts as
/// modified, so the upgrade rewrites it.
///
/// Under PyYAML compatibility a file can lay out a flow collection at its
/// block's indent, which strict YAML rejects. An upgrade stamps `%YAML 1.2` and
/// promises output the strict reader loads, so such a file needs rewriting just
/// like a 1.1-only scalar: marked modified, it re-emits canonically from the AST
/// and `save()` writes it. A file that is valid YAML anyway keeps its bytes.
///
/// `root_source` is the document's own text. `file_sources` holds each included
/// file's original text by `file_id`; index 0 is the root, which `root_source`
/// already covers.
pub fn mark_lenient_only_files_modified(
    nodes: &mut [YamlNode],
    root_source: &str,
    file_sources: &FileSources,
) {
    if !parses_strictly(root_source) {
        for node in nodes.iter_mut() {
            node.mark_modified();
        }
    }

    let lenient_files: HashSet<u32> = file_sources
        .iter()
        .enumerate()
        .skip(1)
        .filter(|(_, source)| source.as_deref().is_some_and(|text| !parses_strictly(text)))
        .filter_map(|(file_id, _)| u32::try_from(file_id).ok())
        .collect();
    if lenient_files.is_empty() {
        return;
    }

    for node in nodes {
        mark_include_boundaries(node, &lenient_files);

        // The lenient layout can sit in a document no node of the tree holds:
        // a later document, or a file whose root is a directive. The file's
        // own record asks for the rewrite then.
        for_each_included_stream(node, &mut |file_id, stream| {
            if lenient_files.contains(&file_id) {
                stream.rewrite = true;
                stream
                    .later_documents
                    .iter_mut()
                    .for_each(YamlNode::mark_modified);
            }
        });
    }
}

/// Call `visit` with the stream record of every file included below `node`,
/// and the `file_id` of the file it belongs to: along each include chain,
/// for every file a directory read, and behind a merged document whose root
/// is a directive.
fn for_each_included_stream(node: &mut YamlNode, visit: &mut impl FnMut(u32, &mut IncludedStream)) {
    // Recurses once per nesting level over attacker-controlled depth.
    crate::stack::guard(|| {
        if let Some(source) = node.source_mut() {
            visit_source_streams(source, visit);
        }

        match &mut node.kind {
            YamlNodeKind::Mapping(pairs) => {
                for (key, value) in pairs {
                    for_each_included_stream(key, visit);
                    for_each_included_stream(value, visit);
                }
            }
            YamlNodeKind::Sequence(items) => {
                for item in items {
                    for_each_included_stream(item, visit);
                }
            }
            _ => {}
        }
    });
}

/// Call `visit` with the stream records `source` holds. See
/// [`for_each_included_stream`].
fn visit_source_streams(
    source: &mut IncludeSource,
    visit: &mut impl FnMut(u32, &mut IncludedStream),
) {
    let file_id = source.target_file();
    match source.included.as_deref_mut() {
        Some(Included::File(stream)) => {
            if let Some(file_id) = file_id {
                visit(file_id, stream);
            }
            if let Some(inner) = &mut stream.root_directive {
                visit_source_streams(inner, visit);
            }
        }
        Some(Included::Directory(directory)) => {
            for member in &mut directory.members {
                for document in &mut member.documents {
                    visit(member.file_id, &mut document.stream);

                    let DocumentLayout::Merged { shell, .. } = &mut document.layout else {
                        continue;
                    };
                    if let Some(directive) = shell.source_mut() {
                        visit_source_streams(directive, visit);
                    }
                }
            }
        }
        Some(Included::Secret(_)) | None => {}
    }
}

/// Whether `source` reads under the strict reading, the one `loads` uses
/// without PyYAML compatibility. It already read under the lenient one, so
/// only the layout the lenient reading allows can fail here.
fn parses_strictly(source: &str) -> bool {
    let mut parser = Parser::new(source);
    loop {
        match parser.next_event() {
            Ok(event) if matches!(event.kind, EventKind::StreamEnd) => return true,
            Ok(_) => {}
            Err(_) => return false,
        }
    }
}

/// Mark each include boundary whose content file is in `files` as modified. The
/// boundary owns its file, so this re-emits that file and leaves the rest alone.
/// Behind a chain of includes the content sits in the last file, not in the
/// one the boundary's own directive names.
fn mark_include_boundaries(node: &mut YamlNode, files: &HashSet<u32>) {
    // Recurses once per nesting level over attacker-controlled depth.
    crate::stack::guard(|| {
        let target = node
            .source()
            .and_then(|source| source.content_source().target_file());
        if target.is_some_and(|file_id| files.contains(&file_id)) {
            node.mark_modified();
        }
        mark_directory_entries(node, files);

        match &mut node.kind {
            YamlNodeKind::Mapping(pairs) => {
                for (key, value) in pairs {
                    mark_include_boundaries(key, files);
                    mark_include_boundaries(value, files);
                }
            }
            YamlNodeKind::Sequence(items) => {
                for item in items {
                    mark_include_boundaries(item, files);
                }
            }
            _ => {}
        }
    });
}

/// Mark the entries a directory include took from a file in `files` as
/// modified, so that file is rewritten. A directory's content comes from many
/// files, so it has no single boundary to mark: the entries are attributed to
/// their files by position, as write-back attributes them.
///
/// A value that is an include boundary of its own is left alone. Marking it
/// would rewrite the file it includes, which is not the lenient one.
fn mark_directory_entries(node: &mut YamlNode, files: &HashSet<u32>) {
    let (source, kind) = node.source_and_kind_mut();
    let Some(directory) = source
        .map(IncludeSource::content_source)
        .and_then(IncludeSource::directory)
    else {
        return;
    };

    mark_member_entries(directory, kind, 0, files);
}

/// Mark the entries of `kind` that `directory` took from a file in `files`,
/// its entries starting at `offset`.
fn mark_member_entries(
    directory: &IncludedDirectory,
    kind: &mut YamlNodeKind,
    offset: usize,
    files: &HashSet<u32>,
) {
    let mut position = offset;
    for member in &directory.members {
        for document in &member.documents {
            let entries = document.layout.entry_count();

            // Behind a merged document whose root is a directive, the entries
            // are the content of what the directive includes: one file, or a
            // directory of its own that attributes them further.
            let directive = match &document.layout {
                DocumentLayout::Merged { shell, .. } => shell.source(),
                DocumentLayout::Whole | DocumentLayout::Removed => None,
            };
            let content_file = match directive.map(IncludeSource::content_source) {
                Some(content) => {
                    if let Some(inner) = content.directory() {
                        mark_member_entries(inner, kind, position, files);
                    }
                    content.target_file()
                }
                None => Some(member.file_id),
            };
            if content_file.is_some_and(|file_id| files.contains(&file_id)) {
                mark_entries(kind, position..position + entries);
            }

            position += entries;
        }
    }
}

/// Mark the entries of `kind` in `range` as modified.
fn mark_entries(kind: &mut YamlNodeKind, range: Range<usize>) {
    match kind {
        YamlNodeKind::Mapping(pairs) => {
            for (key, value) in pairs.get_mut(range).unwrap_or_default() {
                key.mark_modified();
                if value.source().is_none() {
                    value.mark_modified();
                }
            }
        }
        YamlNodeKind::Sequence(items) => {
            for item in items.get_mut(range).unwrap_or_default() {
                if item.source().is_none() {
                    item.mark_modified();
                }
            }
        }
        _ => {}
    }
}

/// Upgrade `node` under `schema`, the one its document reads under. A value
/// an include directive resolved to is read under that schema too, so it is
/// upgraded under it, and the files it came from are restamped to match (see
/// [`upgrade_include_streams`]); `options` is the schema the load's options
/// select, which the parts of those files outside the tree read under.
fn upgrade_node(node: &mut YamlNode, schema: Schema, options: Schema) {
    if let Some(source) = node.source_mut() {
        upgrade_include_streams(source, schema, options);
    }

    upgrade_value(node, schema, options);

    // The upgrade rewrites no `secrets.yaml`, as other documents read it too,
    // and an `!env_var` has no file. So a new spelling is no edit to what they
    // resolved to, which is written back.
    if node
        .source()
        .is_some_and(IncludeSource::is_secret_or_env_var)
    {
        unmark_upgraded(node);
    }
}

/// Take the marks an upgrade left on `node` and everything in it off again.
fn unmark_upgraded(node: &mut YamlNode) {
    node.modified = false;
    node.set_source_place(None);

    // Recurses once per nesting level over attacker-controlled depth.
    match &mut node.kind {
        YamlNodeKind::Mapping(pairs) => crate::stack::guard(|| {
            for (key, value) in pairs {
                unmark_upgraded(key);
                unmark_upgraded(value);
            }
        }),
        YamlNodeKind::Sequence(items) => crate::stack::guard(|| {
            items.iter_mut().for_each(unmark_upgraded);
        }),
        _ => {}
    }
}

/// Upgrade `node`'s own value under `schema`, see [`upgrade_node`].
fn upgrade_value(node: &mut YamlNode, schema: Schema, options: Schema) {
    // The text a rewritten scalar was loaded from, which it is written over,
    // so the rest of the source stays as it is. Only a scalar is rewritten,
    // and finding the end of a collection walks down its last entries.
    let loaded_text = match node.kind {
        YamlNodeKind::Scalar(..) => node.unedited_text(),
        _ => None,
    };
    // Read up front: the scalar's text is borrowed from the node below.
    let own_tag = node.tag().cloned();

    match &mut node.kind {
        YamlNodeKind::Scalar(text, style) => {
            // An untagged quoted or block scalar is a string in both schemas.
            // An explicit tag types it whatever its style (`!!bool 'yes'` is
            // true under 1.1), so a tagged one is checked like a plain one.
            if *style != ScalarStyle::Plain && own_tag.is_none() {
                return;
            }
            let tag = own_tag.as_ref().map(NodeTag::resolved);
            let v11 = schema.resolve(text, *style, tag);
            let v12 = Schema::Yaml12.resolve(text, *style, tag);
            if v11 == v12 {
                return;
            }

            // A new tag is not in the text the value is written over, which
            // keeps the old one, so the document is rebuilt for it.
            let mut loaded_text = loaded_text;
            match canonical_1_2(&v11) {
                Some(canonical) => *text = canonical,
                // A string under 1.1 that 1.2 reads as something else, like
                // `0o17` (the integer 15 under 1.2), stays that string only
                // quoted. Left plain, the upgrade would change the value, and
                // could make two different keys one.
                None if own_tag.is_none() => {
                    *style = assigned_string_style(text, true, Schema::Yaml12, false);
                }
                // A core tag whose content does not fit it under 1.1 is that
                // content as a string: `!!int 0o17` is the string "0o17",
                // `0o` not being a 1.1 octal. Under 1.2 it is the integer 15,
                // and no spelling under `!!int` reads as that string there.
                // `!!str` does, under both, whatever the scalar's style.
                None => {
                    node.set_tag(own_tag.as_ref().map(string_tag));
                    loaded_text = None;
                }
            }
            node.modified = true;
            // The scalar holds another text than the source now, so it is
            // never as it was loaded again (see `restore_if_unedited`).
            node.set_source_place(loaded_text.map(|mut text| {
                text.style = None;
                Box::new(SourcePlace::Replacing(text))
            }));
        }
        // Grow the native stack on demand: a collection recurses once per
        // nesting level over attacker-controlled depth. A scalar is a leaf and
        // skips the check. See [`crate::stack`].
        YamlNodeKind::Mapping(pairs) => crate::stack::guard(|| {
            for (key, val) in pairs.iter_mut() {
                upgrade_node(key, schema, options);
                upgrade_node(val, schema, options);
            }
        }),
        YamlNodeKind::Sequence(items) => crate::stack::guard(|| {
            for item in items.iter_mut() {
                upgrade_node(item, schema, options);
            }
        }),
        _ => {}
    }
}

/// The core string tag, spelled for a scalar that carried the core `tag`.
/// `!!str` when `tag` is written with a `!!` that names the core types, as it
/// does unless a `%TAG` directive gives it another meaning. Any other spelling
/// goes to the verbatim `!<tag:yaml.org,2002:str>`, which names the core
/// string tag under every directive.
fn string_tag(tag: &NodeTag) -> NodeTag {
    let core_handle = tag.written().strip_prefix("!!").is_some_and(|name| {
        tag.resolved() == tag.written()
            || tag.resolved().strip_prefix("tag:yaml.org,2002:") == Some(name)
    });
    if core_handle {
        return NodeTag::from("!!str");
    }

    NodeTag::resolving(
        "!<tag:yaml.org,2002:str>".to_owned(),
        &crate::parser::TagHandles::new(),
    )
}

/// The canonical YAML 1.2 plain-scalar spelling of a resolved value, or `None`
/// when no rewrite is needed (the value is already a string, for one).
///
/// Every spelling reads as the same value under 1.1 too. A file without a
/// `%YAML 1.2` of its own, like an included file that never declared a
/// version, is read as 1.1 again the next time, and must not change then.
fn canonical_1_2(value: &ResolvedValue) -> Option<String> {
    match value {
        ResolvedValue::Bool(true) => Some("true".to_owned()),
        ResolvedValue::Bool(false) => Some("false".to_owned()),
        ResolvedValue::Null => Some("null".to_owned()),
        ResolvedValue::Int(i) => Some(i.to_string()),
        // A big integer keeps a decimal spelling. Any other goes to hex, the
        // one prefixed radix both versions read: 1.2 has no binary, and 1.1
        // reads a `0o` octal as a string.
        ResolvedValue::BigInt(s) if bigint::is_decimal(s) => Some(s.clone()),
        ResolvedValue::BigInt(s) => Some(bigint::to_hex_literal(s)),
        ResolvedValue::Float(f) => Some(canonical_float(*f)),
        ResolvedValue::String(_) => None,
    }
}

#[cfg(test)]
mod tests {
    use super::{mark_lenient_only_files_modified, upgrade_to_yaml_1_2, with_version_1_2};

    #[test]
    fn restamping_a_directive_replaces_only_its_version() {
        assert_eq!(with_version_1_2("YAML 1.1"), "YAML 1.2");
        assert_eq!(with_version_1_2("YAML 1.1 # note"), "YAML 1.2 # note");
        assert_eq!(with_version_1_2("YAML   1.1\r"), "YAML   1.2\r");
    }
    use crate::emit_util::canonical_float;
    use crate::roundtrip::ast::{YamlNode, YamlNodeKind};
    use crate::scanner::{ScalarStyle, Span};

    fn span() -> Span {
        Span {
            file_id: 0,
            line: 0,
            column: 0,
            offset: 0,
        }
    }
    fn plain(text: &str) -> YamlNode {
        YamlNode::new(
            YamlNodeKind::Scalar(text.to_owned(), ScalarStyle::Plain),
            span(),
        )
    }
    fn text(node: &YamlNode) -> &str {
        let YamlNodeKind::Scalar(t, _) = &node.kind else {
            panic!("expected a scalar");
        };
        t
    }

    /// The upgrade walks every level of the tree; a tree far deeper than the
    /// nesting cap still upgrades on a small thread stack.
    #[test]
    fn upgrades_a_deep_tree_on_a_small_stack() {
        let upgraded = std::thread::Builder::new()
            .stack_size(128 * 1024)
            .spawn(|| {
                let mut node = plain("yes");
                for level in 0..20_000 {
                    let kind = if level % 2 == 0 {
                        YamlNodeKind::Sequence(vec![node])
                    } else {
                        YamlNodeKind::Mapping(vec![(plain("k"), node)])
                    };
                    node = YamlNode::new(kind, span());
                }
                let mut nodes = vec![node];
                upgrade_to_yaml_1_2(&mut nodes, crate::resolver::Schema::Yaml11);

                let mut node = &nodes[0];
                loop {
                    node = match &node.kind {
                        YamlNodeKind::Sequence(items) => &items[0],
                        YamlNodeKind::Mapping(pairs) => &pairs[0].1,
                        _ => break,
                    };
                }
                text(node).to_owned()
            })
            .unwrap()
            .join()
            .unwrap();
        assert_eq!(upgraded, "true");
    }

    #[test]
    fn rewrites_yes_to_true() {
        let mut nodes = vec![plain("yes")];
        upgrade_to_yaml_1_2(&mut nodes, crate::resolver::Schema::Yaml11);
        assert_eq!(text(&nodes[0]), "true");
        assert!(nodes[0].modified);
    }

    #[test]
    fn rewrites_octal_to_decimal() {
        let mut nodes = vec![plain("0777")];
        upgrade_to_yaml_1_2(&mut nodes, crate::resolver::Schema::Yaml11);
        assert_eq!(text(&nodes[0]), "511");
    }

    #[test]
    fn leaves_plain_strings_untouched() {
        let mut nodes = vec![plain("hello")];
        upgrade_to_yaml_1_2(&mut nodes, crate::resolver::Schema::Yaml11);
        assert_eq!(text(&nodes[0]), "hello");
        assert!(!nodes[0].modified);
    }

    #[test]
    fn ignores_quoted_scalars() {
        let mut nodes = vec![YamlNode::new(
            YamlNodeKind::Scalar("yes".to_owned(), ScalarStyle::SingleQuoted),
            span(),
        )];
        upgrade_to_yaml_1_2(&mut nodes, crate::resolver::Schema::Yaml11);
        assert_eq!(text(&nodes[0]), "yes");
    }

    #[test]
    fn upgrades_nested_values() {
        let mut nodes = vec![YamlNode::new(
            YamlNodeKind::Mapping(vec![(plain("k"), plain("on"))]),
            span(),
        )];
        upgrade_to_yaml_1_2(&mut nodes, crate::resolver::Schema::Yaml11);
        let YamlNodeKind::Mapping(pairs) = &nodes[0].kind else {
            panic!("mapping");
        };
        assert_eq!(text(&pairs[0].1), "true");
    }

    #[test]
    fn canonical_float_spellings() {
        assert_eq!(canonical_float(f64::INFINITY), ".inf");
        assert_eq!(canonical_float(f64::NEG_INFINITY), "-.inf");
        assert_eq!(canonical_float(f64::NAN), ".nan");
        assert_eq!(canonical_float(1.5), "1.5");
        assert_eq!(canonical_float(3.0), "3.0");
    }

    #[test]
    fn only_a_lenient_only_root_is_marked_for_rewrite() {
        let lenient = "command: [\n  'a'\n]\n";
        let mut nodes = vec![plain("x")];
        mark_lenient_only_files_modified(&mut nodes, lenient, &[]);
        assert!(nodes[0].modified);

        let valid = "command: [\n  'a'\n  ]\n";
        let mut nodes = vec![plain("x")];
        mark_lenient_only_files_modified(&mut nodes, valid, &[]);
        assert!(!nodes[0].modified);
    }
}
