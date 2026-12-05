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
    DirectoryForm, DocumentLayout, EmptyDocument, IncludeSource, Included, IncludedDirectory,
    IncludedStream, NodeTag, YamlNode, YamlNodeKind,
};
use super::emit::local_modified;
use super::value::assigned_string_style;

/// Rewrite 1.1-only scalar spellings to canonical 1.2 across the document.
/// `schema` is the 1.1 reading schema (spec or PyYAML), so under PyYAML-compat
/// bare `y`/`n` are not booleans and are left untouched.
///
/// A document of the stream with a `%YAML` directive of its own is read under
/// the schema that directive picks instead (see [`YamlNode::document_schema`]),
/// so one already declared `%YAML 1.2` keeps its meaning and is left as is.
///
/// An included file is a stream of its own. Each of its documents is
/// upgraded the way that file reads on its own: under its own `%YAML`
/// directive, or under `schema` without one, never under the directive of
/// the document that includes it. See [`upgrade_include`].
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

/// Upgrade a value an include directive resolved to, `content`, together with
/// the rest of the file it was read from. Returns the schema `content` reads
/// under, `parent` for a source that read no file, or `None` when its entries
/// came from a directory's files and were upgraded here, each under its own.
fn upgrade_include(
    source: &mut IncludeSource,
    content: &mut YamlNode,
    parent: Schema,
    options: Schema,
) -> Option<Schema> {
    match source.included.as_deref_mut() {
        Some(Included::File(stream)) => {
            let schema = upgrade_included_stream(stream, options);
            match &mut stream.root_directive {
                // The file's root is itself an include directive, so the
                // content is the file that one reads.
                Some(inner) => upgrade_include(inner, content, schema, options),
                None => Some(schema),
            }
        }
        Some(Included::Directory(directory)) => {
            upgrade_directory(directory, content, parent, options);
            None
        }
        None => Some(parent),
    }
}

/// Upgrade the parts of an included file outside the tree, its later
/// documents, and restamp its `%YAML` directives, returning the schema its
/// first document, the one in the tree, reads under. That is the schema the
/// restamp assumes the tree's part was upgraded under, so the caller must
/// upgrade it under the one returned.
fn upgrade_included_stream(stream: &mut IncludedStream, options: Schema) -> Schema {
    // Read before the restamp rewrites the directive it comes from.
    let schema = options.for_document(declared_version(&stream.directives));

    upgrade_later_documents(stream, options);
    restamp_included_stream(stream, options);
    schema
}

/// Upgrade a directory include's content, each entry under the schema of the
/// document it came from. The members' documents own the entries by
/// position, each the next run of them (see [`IncludedDirectory`]).
fn upgrade_directory(
    directory: &mut IncludedDirectory,
    content: &mut YamlNode,
    parent: Schema,
    options: Schema,
) {
    let mut schemas = Vec::with_capacity(directory.entry_count());
    for member in &mut directory.members {
        for document in &mut member.documents {
            let mut schema = upgrade_included_stream(&mut document.stream, options);

            // A merged document whose root is an include directive takes its
            // entries from the file that directive reads.
            if let DocumentLayout::Merged { shell, .. } = &mut document.layout {
                if let Some(mut inner) = shell.source.take() {
                    schema = upgrade_include(&mut inner, shell, schema, options).unwrap_or(schema);
                    shell.source = Some(inner);
                }
            }
            schemas.extend(std::iter::repeat_n(schema, document.layout.entry_count()));
        }
    }

    // A `_named` key is the file's name, not part of its content.
    let named = matches!(directory.form, DirectoryForm::Named);
    match &mut content.kind {
        YamlNodeKind::Mapping(pairs) if pairs.len() == schemas.len() => {
            for ((key, value), schema) in pairs.iter_mut().zip(schemas) {
                upgrade_node(key, if named { parent } else { schema }, options);
                upgrade_node(value, schema, options);
            }
        }
        YamlNodeKind::Sequence(items) if items.len() == schemas.len() => {
            for (item, schema) in items.iter_mut().zip(schemas) {
                upgrade_node(item, schema, options);
            }
        }
        // Loading keeps the entries lined up with the documents, so this is
        // only a guard: without the attribution, the content goes as a whole.
        _ => upgrade_value(content, parent, options),
    }
}

/// Bring the `%YAML` directives of an included file up to date with its
/// upgraded content, marking the file for rewrite when one changed.
///
/// A document is upgraded under the schema its own directive picks (see
/// [`upgrade_included_stream`]), so a directive that picks a 1.1 schema has
/// its version rewritten to 1.2, keeping any comment on its line: the
/// document now holds canonical 1.2 content. A document that declares no
/// version is left without one: the upgraded spellings read the same under
/// either version, and stamping every included file would rewrite files that
/// never declared a version at all.
fn restamp_included_stream(stream: &mut IncludedStream, options: Schema) {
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
    stamper.directives(&mut stream.directives);
    stamper.roots(&mut stream.later_documents);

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
    /// with each document's directive picks the schema it was upgraded under.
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

    /// Whether a document declaring `version` is restamped 1.2: one already
    /// declared 1.2 is not, and in an included file only one upgraded under a
    /// 1.1 schema is.
    fn restamps(&self, version: (u32, u32)) -> bool {
        version != (1, 2)
            && self
                .included_under
                .is_none_or(|options| options.for_document(Some(version)).is_yaml_11())
    }

    /// Stamp each of `nodes`, document roots, and the empty documents around
    /// them, in stream order.
    fn roots(&mut self, nodes: &mut [YamlNode]) {
        for root in nodes {
            let mut empty_documents = root.empty_documents.take();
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
            root.empty_documents = empty_documents;
        }
    }

    fn root(&mut self, root: &mut YamlNode) {
        if self.opens_stream() {
            return;
        }

        // A directive needs the `---` after it.
        if self.directives(&mut root.directives) {
            root.explicit_start = true;
        }
    }

    /// Stamp a document's directives, as [`YamlNode::directives`] holds them,
    /// returning whether they changed.
    fn directives(&mut self, directives: &mut Vec<String>) -> bool {
        let existing = directives
            .iter()
            .position(|text| declared_version(&[text]).is_some());
        match existing {
            Some(at) => {
                let declared = declared_version(&[&directives[at]]);
                if !declared.is_some_and(|version| self.restamps(version)) {
                    return false;
                }
                directives[at] = with_version_1_2(&directives[at]);
            }
            None if self.included_under.is_none() => {
                directives.insert(0, "YAML 1.2".to_owned());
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

        let mut line_start = 0;
        while line_start < document.text.len() {
            let rest = &document.text[line_start..];
            let content_len = rest.find(['\n', '\r']).unwrap_or(rest.len());
            let line = &rest[..content_len];
            if line.starts_with("---") {
                break;
            }

            if let Some(directive) = line.strip_prefix('%') {
                if let Some(version) = declared_version(&[directive]) {
                    if self.restamps(version) {
                        let stamped = with_version_1_2(directive);
                        document
                            .text
                            .replace_range(line_start + 1..line_start + content_len, &stamped);
                        self.changed = true;
                    }
                    return;
                }
            }

            line_start += line_length(rest);
        }

        if self.included_under.is_none() {
            document.text.insert_str(0, "%YAML 1.2\n");
            document.has_directives = true;
            self.changed = true;
        }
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
    file_sources: &[Option<String>],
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
        if let Some(source) = &mut node.source {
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
                    if let Some(directive) = &mut shell.source {
                        visit_source_streams(directive, visit);
                    }
                }
            }
        }
        None => {}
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
            .source
            .as_ref()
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
    let YamlNode { source, kind, .. } = node;
    let Some(directory) = source
        .as_ref()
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
                DocumentLayout::Merged { shell, .. } => shell.source.as_ref(),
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
                if value.source.is_none() {
                    value.mark_modified();
                }
            }
        }
        YamlNodeKind::Sequence(items) => {
            for item in items.get_mut(range).unwrap_or_default() {
                if item.source.is_none() {
                    item.mark_modified();
                }
            }
        }
        _ => {}
    }
}

/// Upgrade `node` under `schema`, the one its document reads under. A value
/// an include directive resolved to is another file's content, so it goes
/// under that file's schema instead (see [`upgrade_include`]); `options` is
/// the schema the load's options select, which picks it.
fn upgrade_node(node: &mut YamlNode, schema: Schema, options: Schema) {
    let mut schema = schema;
    if let Some(mut source) = node.source.take() {
        let content_schema = upgrade_include(&mut source, node, schema, options);
        node.source = Some(source);
        match content_schema {
            Some(content_schema) => schema = content_schema,
            None => return,
        }
    }

    upgrade_value(node, schema, options);
}

/// Upgrade `node`'s own value under `schema`, see [`upgrade_node`].
fn upgrade_value(node: &mut YamlNode, schema: Schema, options: Schema) {
    match &mut node.kind {
        YamlNodeKind::Scalar(text, style) => {
            // An untagged quoted or block scalar is a string in both schemas.
            // An explicit tag types it whatever its style (`!!bool 'yes'` is
            // true under 1.1), so a tagged one is checked like a plain one.
            if *style != ScalarStyle::Plain && node.tag.is_none() {
                return;
            }
            let tag = node.tag.as_ref().map(NodeTag::resolved);
            let v11 = schema.resolve(text, *style, tag);
            let v12 = Schema::Yaml12.resolve(text, *style, tag);
            if v11 == v12 {
                return;
            }

            match canonical_1_2(&v11) {
                Some(canonical) => *text = canonical,
                // A string under 1.1 that 1.2 reads as something else, like
                // `0o17` (the integer 15 under 1.2), stays that string only
                // quoted. Left plain, the upgrade would change the value, and
                // could make two different keys one.
                None if *style == ScalarStyle::Plain && node.tag.is_none() => {
                    *style = assigned_string_style(text, true, Schema::Yaml12);
                }
                None => return,
            }
            node.comments.modified = true;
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

/// The canonical YAML 1.2 plain-scalar spelling of a resolved value, or `None`
/// when no rewrite is needed (e.g. the value is already a string).
fn canonical_1_2(value: &ResolvedValue) -> Option<String> {
    match value {
        ResolvedValue::Bool(true) => Some("true".to_owned()),
        ResolvedValue::Bool(false) => Some("false".to_owned()),
        ResolvedValue::Null => Some("null".to_owned()),
        ResolvedValue::Int(i) => Some(i.to_string()),
        // A big integer keeps its radix (C-style `0777` already reads as
        // `0o777`), except binary, which YAML 1.2 has no syntax for.
        ResolvedValue::BigInt(s) if bigint::is_binary(s) => Some(bigint::to_hex_literal(s)),
        ResolvedValue::BigInt(s) => Some(s.clone()),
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
        assert!(nodes[0].comments.modified);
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
        assert!(!nodes[0].comments.modified);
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
        assert!(nodes[0].comments.modified);

        let valid = "command: [\n  'a'\n  ]\n";
        let mut nodes = vec![plain("x")];
        mark_lenient_only_files_modified(&mut nodes, valid, &[]);
        assert!(!nodes[0].comments.modified);
    }
}
