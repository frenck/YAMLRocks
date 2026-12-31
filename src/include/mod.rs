use std::collections::{HashMap, HashSet};
use std::io;
use std::num::NonZeroU32;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use crate::decode::LoadWarning;
use crate::display::{shown, shown_path};
use crate::fallible::{self, OutOfMemory};
use crate::limits::{MAX_INCLUDE_DEPTH, MAX_INCLUDE_DIR_ENTRIES, MAX_INCLUDE_EXPANSIONS};
use crate::parser::ParseOptions;
use crate::roundtrip::ast::{
    is_include_tag, Comments, DirectoryChange, DirectoryForm, DirectoryMember, DocumentLayout,
    IncludeSource, Included, IncludedDirectory, IncludedStream, MemberDocument, NodeTag,
    UnrecordedReads, YamlNode, YamlNodeKind,
};
use crate::roundtrip::composer::compose_with_file_id;
use crate::roundtrip::emit::{RenderedFile, UnstorableEdit, WrittenFile};
use crate::roundtrip::read_files::LoadCost;
use crate::roundtrip::source_text::{FileSources, SourceText};
use crate::scanner::{invalid_utf8_error, ScalarStyle, ScanError, ScanErrorKind, Span};

// `!env_var` and `!secret` are two distinct, independently gated tag features;
// each lives in its own module with its own resolver. Both extend
// `IncludeResolver` with `pub(super)` methods that the dispatch below calls.
mod env_var;
mod secret;
mod secret_write;

// The budget for files that are included more than once.
mod repeats;

// Every file an include or a secret is read from goes through `confined_read`,
// which checks the file it opened and not only the path.
mod confined_read;
mod real_path;

use confined_read::{read_inside, ReadError};
use repeats::{FileCounts, FileExpansion};
pub use secret::finds_same_secret;
pub use secret_write::{secret_edits, SecretEdits};

/// The text of the file at `path` when the file that opens there is inside the
/// directory `base`, and `None` when it is outside.
///
/// A load refuses most outside paths before it opens anything, so only a swap
/// at the right moment reaches the check of the opened file. This gives the
/// tests a way to reach it on every platform, through a private hook.
pub fn read_when_inside(path: &Path, base: &Path) -> io::Result<Option<String>> {
    let Some(base) = canonical_boundary(base) else {
        return Ok(None);
    };

    match read_inside(path, &base) {
        Ok(content) => Ok(Some(content)),
        Err(ReadError::Outside) => Ok(None),
        Err(ReadError::Io(error)) => Err(error),
        Err(ReadError::NotUtf8(error)) => Err(io::Error::new(io::ErrorKind::InvalidData, error)),
    }
}

/// The `file_id` of the root document: the first file a load registers.
pub const ROOT_FILE_ID: u32 = 0;

/// Which application tag families the resolver should expand. Each tag crosses
/// a different trust boundary (`!include` reads files, `!secret` reads a secrets
/// file, `!env_var` reads the process environment), so each is opt-in on its
/// own. A tag whose flag is off is left intact and handled downstream as an
/// ordinary custom tag.
#[derive(Debug, Clone, Copy, Default)]
pub struct ResolveTags {
    pub includes: bool,
    pub secrets: bool,
    pub env_var: bool,
}

impl ResolveTags {
    /// Whether any tag family is enabled (i.e. the resolver needs to run).
    pub fn any(&self) -> bool {
        self.includes || self.secrets || self.env_var
    }
}

/// A file being resolved because a directive included it.
///
/// A load carries the files it is inside of as a stack of these, outermost
/// first. The directive is a whole span, which knows the file it is in: a bare
/// line would read as a line of `path`, the file it leads to.
#[derive(Debug, Clone)]
struct Inclusion {
    path: PathBuf,
    directive: Span,
}

/// The directory includes and secrets resolve against, which is also the
/// boundary: nothing outside it is ever read.
struct Base {
    /// The directory as the caller gave it.
    dir: PathBuf,
    /// `dir` resolved to a canonical, symlink-free path. Every resolved
    /// include/secret path must stay under this boundary.
    canonical: PathBuf,
}

/// Resolves `!include` and `!include_dir_*` tags into their target content.
///
/// Produces an AST where include tags are replaced by the included content,
/// with each node's span stamped with the `file_id` it came from. The
/// `file_id` → path mapping ([`into_parts`](Self::into_parts)) drives
/// write-back to the correct source files.
pub struct IncludeResolver {
    /// The base directory, or `None` for a resolver that reads no file: one
    /// made [`without_base`](Self::without_base), or one whose base has no
    /// absolute boundary.
    base: Option<Base>,
    file_map: Vec<PathBuf>,
    /// Whether the root document has a path of its own. An in-memory one is
    /// registered under a placeholder, which no error may pass off as a file.
    root_is_a_file: bool,
    /// Original source text of each registered file, indexed by `file_id`
    /// (parallel to `file_map`). Lets the writable-include path re-emit an
    /// unmodified included file byte-for-byte instead of from the AST.
    file_sources: Vec<Option<Arc<SourceText>>>,
    /// Cache of loaded `secrets.yaml` files, by path.
    secrets_cache: HashMap<PathBuf, secret::SecretsFile>,
    tags: ResolveTags,
    /// Whether `!include_dir_*` descends into subdirectories (`os.walk`-style).
    /// Off by default (top level only); enabled via `OPT_INCLUDE_DIR_RECURSIVE`.
    dir_recursive: bool,
    /// How to read every file this load composes: the root document, each
    /// included file, and any `secrets.yaml`, so they all follow one dialect.
    parse_options: ParseOptions,
    /// Running count of file expansions this load has performed, bounded by
    /// [`MAX_INCLUDE_EXPANSIONS`] to stop a diamond-lattice fan-out (see that
    /// constant). Incremented once per included-file read in `read_and_compose`.
    expansions: usize,
    /// Running count of the directories this load has listed for
    /// `!include_dir_*` directives. They share the budget of `expansions`.
    listed_directories: usize,
    /// Running count of the entries found in those directories, bounded by
    /// [`MAX_INCLUDE_DIR_ENTRIES`].
    listed_entries: usize,
    /// Every file this load has expanded, by its canonical path, with what a
    /// repeat of it expands to.
    expanded_files: HashMap<PathBuf, FileCounts>,
    /// What the repeats of those files, and of secrets, have charged so far
    /// (see [`repeats`]).
    repeated: usize,
    /// Each secret the load used, by the file it was read from and its
    /// position there (see [`repeats`]).
    used_secrets: HashSet<(PathBuf, usize)>,
    /// Non-fatal diagnostics gathered during resolution (e.g. a non-`debug`
    /// `logger:` value in a `secrets.yaml`), surfaced to the caller to emit
    /// through Python logging.
    warnings: Vec<LoadWarning>,
    /// When set, an undefined `!secret` is collected in `missing_secrets` and
    /// resolved to null rather than raising, so the caller can gather every miss
    /// in one pass (`OPT_SECRET_NOT_FOUND_WARN` or an `on_missing_secret`
    /// callback). Structural `secrets.yaml` faults still raise regardless.
    collect_missing_secrets: bool,
    /// Undefined `!secret` references gathered when `collect_missing_secrets` is
    /// set, in resolution (document) order, for the caller to report.
    missing_secrets: Vec<MissingReference>,
    /// When set, an undefined `!env_var` with no default is collected in
    /// `missing_env_vars` and resolved to null rather than raising
    /// (`OPT_ENV_VAR_NOT_FOUND_WARN` or an `on_missing_env_var` callback).
    collect_missing_env_vars: bool,
    /// Undefined `!env_var` references gathered when `collect_missing_env_vars`
    /// is set, in resolution order.
    missing_env_vars: Vec<MissingReference>,
}

/// An undefined config-tag reference (`!secret NAME` or a bare `!env_var NAME`),
/// collected (instead of raised) when the caller opted into gathering misses.
/// Carries what a diagnostic needs: the referenced name and the location of the
/// requesting tag. Never carries a resolved value.
pub struct MissingReference {
    pub name: String,
    /// The file containing the reference, or `None` in an in-memory root, which
    /// has none.
    pub file: Option<PathBuf>,
    /// Where the name is written, as in the error an undefined one raises
    /// without the opt-in. Counted from 0.
    pub span: Span,
}

impl IncludeResolver {
    /// A resolver rooted at `base_dir`: includes and secrets resolve against
    /// it, and nothing outside it is read.
    pub fn new(base_dir: impl Into<PathBuf>, tags: ResolveTags) -> Self {
        let dir = base_dir.into();
        let base = canonical_boundary(&dir).map(|canonical| Base { dir, canonical });
        Self::with_base(base, tags)
    }

    /// A resolver without a base directory, for a load that resolves only
    /// `!env_var`, which reads no file. Rather than borrowing the current
    /// directory as a base, it reads nothing from disk: an include is refused
    /// as outside the include directory, and a `!secret` finds no
    /// `secrets.yaml`.
    pub fn without_base(tags: ResolveTags) -> Self {
        Self::with_base(None, tags)
    }

    fn with_base(base: Option<Base>, tags: ResolveTags) -> Self {
        Self {
            base,
            file_map: Vec::new(),
            root_is_a_file: false,
            file_sources: Vec::new(),
            secrets_cache: HashMap::new(),
            tags,
            dir_recursive: false,
            parse_options: ParseOptions::default(),
            expansions: 0,
            listed_directories: 0,
            listed_entries: 0,
            expanded_files: HashMap::new(),
            repeated: 0,
            used_secrets: HashSet::new(),
            warnings: Vec::new(),
            collect_missing_secrets: false,
            missing_secrets: Vec::new(),
            collect_missing_env_vars: false,
            missing_env_vars: Vec::new(),
        }
    }

    /// Take the non-fatal diagnostics gathered during resolution, leaving the
    /// resolver's list empty. Call before consuming the resolver to surface them.
    pub fn take_warnings(&mut self) -> Vec<LoadWarning> {
        std::mem::take(&mut self.warnings)
    }

    /// Record a non-fatal diagnostic for the caller to log.
    pub(super) fn warn(&mut self, warning: LoadWarning) {
        self.warnings.push(warning);
    }

    /// Enable recursive directory walking for the `!include_dir_*` tags, so they
    /// descend into subdirectories instead of reading only the top level.
    pub fn with_dir_recursive(mut self, recursive: bool) -> Self {
        self.dir_recursive = recursive;
        self
    }

    /// Read every composed file with `options` (see [`ParseOptions`]).
    pub fn with_parse_options(mut self, options: ParseOptions) -> Self {
        self.parse_options = options;
        self
    }

    /// Collect undefined `!secret` references instead of raising on the first, so
    /// the caller can report every miss in one pass. Resolves each missing secret
    /// to null and continues; structural `secrets.yaml` faults still raise.
    pub fn with_collect_missing_secrets(mut self, collect: bool) -> Self {
        self.collect_missing_secrets = collect;
        self
    }

    /// Take the undefined-secret references gathered during resolution, leaving
    /// the resolver's list empty. Call before consuming the resolver.
    pub fn take_missing_secrets(&mut self) -> Vec<MissingReference> {
        std::mem::take(&mut self.missing_secrets)
    }

    /// Collect undefined `!env_var` references (a bare variable with no default
    /// that is unset) instead of raising on the first. Resolves each to null and
    /// continues.
    pub fn with_collect_missing_env_vars(mut self, collect: bool) -> Self {
        self.collect_missing_env_vars = collect;
        self
    }

    /// Take the undefined-env-var references gathered during resolution.
    pub fn take_missing_env_vars(&mut self) -> Vec<MissingReference> {
        std::mem::take(&mut self.missing_env_vars)
    }

    /// The path of each file read so far, by `file_id`.
    pub fn files(&self) -> &[PathBuf] {
        &self.file_map
    }

    /// Register a file (with its original source, when known) and return its
    /// `file_id`.
    fn register_file(&mut self, path: PathBuf, source: Option<String>) -> u32 {
        let id = self.file_map.len() as u32;
        self.file_map.push(path);
        self.file_sources.push(source.map(SourceText::new));
        id
    }

    /// Consume the resolver and return both the `file_id` → path map and the
    /// `file_id` → original-source map, for byte-exact include write-back and
    /// for validating each included file's source.
    pub fn into_parts(self) -> (Vec<PathBuf>, Vec<Option<Arc<SourceText>>>) {
        (self.file_map, self.file_sources)
    }

    /// Resolve includes in an in-memory document. The content is registered as
    /// the root file (`file_id` 0); includes resolve relative to the base directory.
    pub fn load_str(
        &mut self,
        content: &str,
        root_path: Option<PathBuf>,
    ) -> Result<Vec<YamlNode>, IncludeError> {
        self.register_root(content, root_path)?;
        let nodes = compose_with_file_id(content, ROOT_FILE_ID, self.parse_options)
            .map_err(|e| self.error_at(kind_of(&e), e.message, e.span, &[]))?;

        self.resolve_roots(nodes)
    }

    /// Like [`load_str`](Self::load_str), for a root document the caller has
    /// already composed from `content` itself, under rules of its own (such as
    /// the decoder's data rules of an annotated load). Its nodes must carry the
    /// root's `file_id`, [`ROOT_FILE_ID`], which a plain composition does.
    pub fn load_composed(
        &mut self,
        content: &str,
        root_path: Option<PathBuf>,
        nodes: Vec<YamlNode>,
    ) -> Result<Vec<YamlNode>, IncludeError> {
        self.register_root(content, root_path)?;
        self.resolve_roots(nodes)
    }

    /// Register the root document under its real path when the caller knows
    /// it (for example `load(path)`), so root nodes report that path and
    /// includes in the root resolve relative to its own directory. When there is
    /// no path (in-memory `loads(bytes)`), fall back to a placeholder *inside*
    /// the base directory so includes still resolve relative to the base.
    fn register_root(
        &mut self,
        content: &str,
        root_path: Option<PathBuf>,
    ) -> Result<(), OutOfMemory> {
        self.root_is_a_file = root_path.is_some();
        let root = root_path.unwrap_or_else(|| self.base_dir().join("<root>"));
        let file_id = self.register_file(root, Some(fallible::copy_text(content)?));
        debug_assert_eq!(
            file_id, ROOT_FILE_ID,
            "the root is the first file a load registers"
        );
        Ok(())
    }

    /// Resolve the tags of the root document's composed `nodes`.
    fn resolve_roots(&mut self, nodes: Vec<YamlNode>) -> Result<Vec<YamlNode>, IncludeError> {
        let mut resolved = Vec::new();
        for mut node in nodes {
            // Resolving a tag on a root (`!include`, `!secret`, `!env_var`)
            // replaces the node with the resolved value. The empty documents
            // around the root belong to this stream, not to the value, so they
            // move over to whatever the root resolves to.
            let empty_documents = node.take_empty_documents();
            let directives = node.take_directives();
            let explicit_start = node.explicit_start;
            let document_text = node.take_document_text();
            let document_spacing = node.take_document_spacing();
            let mut root = self.resolve_node(node, &[])?;
            root.set_empty_documents(empty_documents);

            // So do the root's `%YAML` and `%TAG` directives, its `---` and the
            // blank lines at the document's edges: without the directives a `!e!secret` root is written back with a handle
            // nothing defines. An included file's own are on its include
            // source, so they do not collide.
            root.set_directives(directives);
            root.explicit_start = explicit_start;
            root.set_document_spacing(document_spacing);

            // And the document's own text, which writes the directive as the
            // source does while the document is left alone.
            root.set_document_text(document_text);
            resolved.push(root);
        }
        Ok(resolved)
    }

    /// Resolve every directive in `node`, the root of a document a file
    /// holds.
    fn resolve_node(
        &mut self,
        mut node: YamlNode,
        stack: &[Inclusion],
    ) -> Result<YamlNode, IncludeError> {
        self.refuse_directive_keys(&node, stack)?;
        self.resolve_in_place(&mut node, stack)?;
        Ok(node)
    }

    /// Resolve every directive in `node`'s tree where it stands. Working in
    /// place keeps each node where the composer put it, instead of moving every
    /// node of every included file out of its parent and back in.
    fn resolve_in_place(
        &mut self,
        node: &mut YamlNode,
        stack: &[Inclusion],
    ) -> Result<(), IncludeError> {
        // Grow the native stack on demand so resolving tags/includes over a
        // deeply nested document cannot overflow a small thread stack. See
        // [`crate::stack`].
        crate::stack::guard(|| self.resolve_in_place_inner(node, stack))
    }

    fn resolve_in_place_inner(
        &mut self,
        node: &mut YamlNode,
        stack: &[Inclusion],
    ) -> Result<(), IncludeError> {
        if let Some(resolved) = self.resolve_directive(node, stack) {
            let mut resolved = resolved?;

            // An anchor written on the directive (`a: &a !include x.yaml`)
            // names the value it resolves to, in the file that holds the
            // directive: `*a` there means that value. Whatever anchor the
            // value had where it was read from is not this file's.
            resolved.set_anchor(node.take_anchor());

            // So is the line the directive was written on: that of the key or
            // dash, or one below it, with the blank lines in between. One with
            // only its argument below (`a: !include`, then the name) is
            // written on one line, where its tag is.
            let below = node.properties_below_introducer();
            resolved.set_starts_below_introducer(node.starts_below_introducer() && below);
            resolved.set_properties_below_introducer(below);
            resolved.set_blank_below_introducer(node.blank_run_below_introducer());
            resolved.set_blanks_behind_introducer(node.blanks_behind_introducer().into());
            resolved.take_flow_place_of(node);
            *node = resolved;
            return Ok(());
        }

        match &mut node.kind {
            YamlNodeKind::Mapping(pairs) => {
                for (_, value) in pairs.iter_mut() {
                    self.resolve_in_place(value, stack)?;
                }
            }
            YamlNodeKind::Sequence(items) => {
                for item in items.iter_mut() {
                    self.resolve_in_place(item, stack)?;
                }
            }
            _ => {}
        }
        Ok(())
    }

    /// Whether `tag` is an application tag this load expands: one whose flag
    /// is enabled. A disabled one is left intact, to be handled later as a
    /// custom tag.
    fn expands(&self, tag: &str) -> bool {
        match tag {
            "!env_var" => self.tags.env_var,
            "!secret" => self.tags.secrets,
            tag => self.tags.includes && is_include_tag(Some(tag)),
        }
    }

    /// The value of the directive `node` is, or `None` when it is no
    /// directive this load expands (see [`expands`](Self::expands)).
    fn resolve_directive(
        &mut self,
        node: &YamlNode,
        stack: &[Inclusion],
    ) -> Option<Result<YamlNode, IncludeError>> {
        let tag = node.resolved_tag().filter(|tag| self.expands(tag))?;
        let resolved = match tag {
            "!include" => self.resolve_include(node, stack),
            "!include_dir_named" => self.resolve_include_dir_named(node, stack),
            "!include_dir_list" => self.resolve_include_dir_list(node, stack),
            "!include_dir_merge_named" => self.resolve_include_dir_merge_named(node, stack),
            "!include_dir_merge_list" => self.resolve_include_dir_merge_list(node, stack),
            "!env_var" => self.resolve_env_var(node, stack),
            "!secret" => self.resolve_secret(node, stack),
            // `expands` names no other tag.
            _ => return None,
        };
        Some(resolved)
    }

    /// Refuse a directive this load expands in a mapping key of the document
    /// `root`, written in the key or reached through an alias in it. A
    /// directive stands for a value read from elsewhere, and a key is not
    /// where one goes: an included mapping or sequence cannot be a key, and a
    /// scalar read from a file, a secret, or the environment would make the
    /// key say something its file does not. Left alone, the directive's
    /// argument would load as the key, and an edit would write it back as a
    /// directive again, so a mistake would pass unnoticed.
    ///
    /// Checked on the document as composed, before anything in it resolves:
    /// an alias then still names the anchor its own file defines, not one an
    /// included file brought along.
    fn refuse_directive_keys(
        &self,
        root: &YamlNode,
        stack: &[Inclusion],
    ) -> Result<(), IncludeError> {
        let mut anchors = HashMap::new();
        let Err(in_key) = self.first_directive(root, &mut anchors) else {
            return Ok(());
        };

        let ReachedDirective { tag, at } = in_key;
        let message = match &at.kind {
            YamlNodeKind::Alias(name) => {
                format!(
                    "the alias *{} stands for {tag}, which cannot be used in a mapping key",
                    shown(name)
                )
            }
            _ => format!("{tag} cannot be used in a mapping key"),
        };
        Err(self.error_at(IncludeErrorKind::Invalid, message, at.span, stack))
    }

    /// The first directive this load expands that `node`'s tree reaches, in
    /// source order: written in it, or through an alias. `anchors` holds what
    /// each anchor defined so far reaches, and the anchors in `node` are
    /// added as the walk passes them, so an alias finds the nearest
    /// definition before it, as YAML binds it. A mapping key that reaches a
    /// directive is the error, carrying where it does.
    fn first_directive<'a>(
        &self,
        node: &'a YamlNode,
        anchors: &mut HashMap<&'a str, ReachedDirective<'a>>,
    ) -> Result<Option<ReachedDirective<'a>>, ReachedDirective<'a>> {
        // A document is as deep as the input makes it. See [`crate::stack`].
        crate::stack::guard(|| {
            let directive = node.resolved_tag().filter(|tag| self.expands(tag));
            let reached = match (directive, &node.kind) {
                (Some(tag), _) => Some(ReachedDirective { tag, at: node }),
                (None, YamlNodeKind::Alias(name)) => {
                    anchors.get(name.as_str()).map(|anchored| ReachedDirective {
                        tag: anchored.tag,
                        at: node,
                    })
                }
                (None, YamlNodeKind::Mapping(pairs)) => {
                    let mut first = None;
                    for (key, value) in pairs {
                        if let Some(in_key) = self.first_directive(key, anchors)? {
                            return Err(in_key);
                        }
                        let in_value = self.first_directive(value, anchors)?;
                        first = first.or(in_value);
                    }
                    first
                }
                (None, YamlNodeKind::Sequence(items)) => {
                    let mut first = None;
                    for item in items {
                        first = first.or(self.first_directive(item, anchors)?);
                    }
                    first
                }
                (None, _) => None,
            };

            // A redefined anchor replaces the earlier definition from here on.
            if let Some(anchor) = node.anchor() {
                match reached {
                    Some(reached) => anchors.insert(anchor, reached),
                    None => anchors.remove(anchor),
                };
            }
            Ok(reached)
        })
    }

    fn resolve_include(
        &mut self,
        node: &YamlNode,
        stack: &[Inclusion],
    ) -> Result<YamlNode, IncludeError> {
        let filename = self.scalar_arg(node, "!include", stack)?;

        self.check_include_depth(node.span, stack)?;
        let include_path = self.resolve_path(&filename, node.span, stack)?;

        // Detect include cycles (a.yaml -> b.yaml -> a.yaml) before recursing.
        if stack.iter().any(|inclusion| inclusion.path == include_path) {
            return Err(self.error_about(
                IncludeErrorKind::Circular,
                format!("circular include detected: '{}'", shown_path(&filename)),
                &include_path,
                node.span,
                stack,
            ));
        }

        let IncludedFile {
            file_id,
            nodes,
            rootless_text,
            expansion,
        } = self.read_and_compose(&include_path, &filename, false, node.span, stack)?;

        let mut new_stack = stack.to_vec();
        new_stack.push(Inclusion {
            path: include_path.clone(),
            directive: node.span,
        });

        // The file's empty documents, directives and `---` belong to the
        // file's own stream. They move to the include source, so the resolved
        // node is free to carry those of the stream it lands in.
        let mut file_stream = IncludedStream {
            rootless_text,
            ..IncludedStream::default()
        };
        let mut roots = nodes.into_iter();
        let mut resolved = if let Some(mut first) = roots.next() {
            file_stream = IncludedStream::take_from(&mut first);
            self.resolve_node(first, &new_stack)?
        } else {
            // An empty included file normalizes to an empty mapping, matching
            // annotatedyaml (a missing value is configuration absence, not null).
            let mut empty = YamlNode::new(YamlNodeKind::Mapping(Vec::new()), node.span);
            empty.take_position_of(node);
            empty
        };

        // Only the first document is read. The rest are kept as written, so
        // writing the file back does not lose them.
        file_stream.later_documents = roots.collect();

        let documents = std::iter::once(&resolved).chain(&file_stream.later_documents);
        self.finish_expansion(&expansion, documents, &include_path, node.span, stack)?;

        // A file whose root is a directive of its own (`!include leaf.yaml`)
        // resolved to a node that already carries that directive. It belongs
        // to this file, so it moves to this file's stream rather than being
        // overwritten: otherwise write-back puts the content here and never
        // reaches the file it came from.
        file_stream.root_directive = resolved.take_source().map(|source| *source);

        // So does the anchor on the file's root. The node takes the one
        // written on this directive instead (see `resolve_in_place_inner`).
        file_stream.root_anchor = resolved.take_anchor();

        // Remember the directive so it can be rewritten into its parent file.
        resolved.set_source(Some(Box::new(IncludeSource {
            copy_id: 0,
            tag: directive_tag(node, "!include"),
            target: filename.into_boxed_str(),
            target_style: target_style(node),
            target_file_id: NonZeroU32::new(file_id),
            // Replayed when the included file itself is written back.
            included: Included::file(file_stream),
            comments: directive_comments(node),
        })));
        Ok(resolved)
    }

    fn resolve_include_dir_named(
        &mut self,
        node: &YamlNode,
        stack: &[Inclusion],
    ) -> Result<YamlNode, IncludeError> {
        let (directory, files) = self.read_directory(node, DirectoryForm::Named, stack)?;
        let mut pairs = Vec::new();
        let mut members = Vec::new();

        for file in files {
            // An empty file contributes an empty mapping, matching the single
            // `!include` normalization rather than a bare null.
            let rootless_text = file.rootless_text;
            let (value, stream) = file.documents.into_iter().next().unwrap_or_else(|| {
                let mut empty = YamlNode::new(YamlNodeKind::Mapping(Vec::new()), node.span);
                empty.take_position_of(node);
                let stream = IncludedStream {
                    rootless_text,
                    ..IncludedStream::default()
                };
                (empty, stream)
            });

            // Annotate the synthetic stem key with the included file's own
            // location (its line 1), not the `!include_dir_named` directive
            // site, so an error in the file is attributed to the file.
            let key_span = Span::new(file.file_id, 0, 0, 0);
            let key = YamlNode::new(
                YamlNodeKind::Scalar(file.stem, ScalarStyle::Plain),
                key_span,
            );
            pairs.push((key, value));

            members.push(DirectoryMember {
                file_id: file.file_id,
                documents: vec![MemberDocument {
                    stream,
                    layout: DocumentLayout::Whole,
                }],
            });
        }

        Ok(directory.into_node(node, YamlNodeKind::Mapping(pairs), members))
    }

    fn resolve_include_dir_list(
        &mut self,
        node: &YamlNode,
        stack: &[Inclusion],
    ) -> Result<YamlNode, IncludeError> {
        let (directory, files) = self.read_directory(node, DirectoryForm::List, stack)?;
        let mut items = Vec::new();
        let mut members = Vec::new();

        // Every document of every file is one item. An empty file has none,
        // so it contributes nothing to the list (matching annotatedyaml).
        for file in files {
            let mut documents = Vec::new();
            for (root, stream) in file.documents {
                items.push(root);
                documents.push(MemberDocument {
                    stream,
                    layout: DocumentLayout::Whole,
                });
            }

            members.push(DirectoryMember {
                file_id: file.file_id,
                documents,
            });
        }

        Ok(directory.into_node(node, YamlNodeKind::Sequence(items), members))
    }

    /// Read the files in the directory a `!include_dir_*` directive names,
    /// each resolved as an `!include` of it would be: nested `!include`,
    /// `!secret` and `!env_var` directives inside it are expanded too.
    ///
    /// The list forms read every document of a file. The named forms read the
    /// first, as `!include` does, so a later document that would not resolve
    /// cannot fail the load.
    fn read_directory(
        &mut self,
        node: &YamlNode,
        form: DirectoryForm,
        stack: &[Inclusion],
    ) -> Result<(DirectoryTarget, Vec<DirectoryFile>), IncludeError> {
        let dirname = self.scalar_arg(node, form.directive(), stack)?;

        self.check_include_depth(node.span, stack)?;
        let path = self.resolve_path(&dirname, node.span, stack)?;
        let mut files = Vec::new();
        let mut unrecorded = UnrecordedReads::default();

        if path.is_dir() {
            let every_document = matches!(form, DirectoryForm::List | DirectoryForm::MergeList);

            let entries_before = self.listed_entries;
            let mut subdirectories = Vec::new();
            let found = self.collect_dir_files(&path, node.span, stack, &mut subdirectories)?;
            unrecorded.cost = LoadCost {
                expansions: 1 + subdirectories.len(),
                listed_entries: self.listed_entries - entries_before,
            };
            unrecorded.paths = subdirectories;

            for (stem, file_path) in found {
                let IncludedFile {
                    file_id,
                    nodes,
                    rootless_text,
                    expansion,
                } = self.read_and_compose(
                    &file_path,
                    &file_path.to_string_lossy(),
                    every_document,
                    node.span,
                    stack,
                )?;

                let mut new_stack = stack.to_vec();
                new_stack.push(Inclusion {
                    path: file_path.clone(),
                    directive: node.span,
                });

                let mut roots = nodes.into_iter();
                let mut documents = Vec::new();
                while let Some(mut root) = roots.next() {
                    // Taken before resolving, which may replace the root.
                    let mut stream = IncludedStream::take_from(&mut root);
                    if !every_document {
                        // The rest are kept as written, as `!include` keeps
                        // them, so writing the file back does not lose them.
                        stream.later_documents = roots.by_ref().collect();
                    }
                    documents.push((self.resolve_node(root, &new_stack)?, stream));
                }

                let resolved = documents.iter().flat_map(|(root, stream)| {
                    std::iter::once(root).chain(&stream.later_documents)
                });
                self.finish_expansion(&expansion, resolved, &file_path, node.span, stack)?;

                files.push(DirectoryFile {
                    stem,
                    file_id,
                    documents,
                    rootless_text,
                });
            }
        }

        let target = DirectoryTarget {
            form,
            dirname,
            target_style: target_style(node),
            path,
            unrecorded,
        };
        Ok((target, files))
    }

    /// Enumerate the YAML files a `!include_dir_*` tag should load from `dir`,
    /// returning each as `(stem, confined_path)` where `stem` is the file's base
    /// name without extension (the mapping key for the `*_named` forms).
    ///
    /// Mirrors annotatedyaml's `_find_files`: results are sorted, hidden entries
    /// (names beginning with `.`) are skipped, and `secrets.yaml` is skipped when
    /// the `!secret` feature is active (it is configuration, not content). When
    /// recursion is enabled, subdirectories are walked top-down with each
    /// directory's files and subdirectories visited in sorted order, so a stable
    /// top-level-then-deeper ordering results regardless of filesystem order.
    ///
    /// A symlink back to a directory the walk is already inside is skipped, as
    /// following it would never end. A symlink to any other directory is
    /// followed, so a directory two links lead to is listed twice.
    ///
    /// Directories that link to each other are no loop on any single route,
    /// yet the routes through a handful of them outnumber any real tree, and
    /// no file needs to be read for that work to pile up. So a listed
    /// directory is charged to the budget of the whole load that the files
    /// read share ([`MAX_INCLUDE_EXPANSIONS`]), and every entry looked at to
    /// one of its own ([`MAX_INCLUDE_DIR_ENTRIES`]).
    ///
    /// Every directory listed below `dir` is added to `subdirectories`.
    fn collect_dir_files(
        &mut self,
        dir: &Path,
        span: Span,
        stack: &[Inclusion],
        subdirectories: &mut Vec<PathBuf>,
    ) -> Result<Vec<(String, PathBuf)>, IncludeError> {
        // At most `limit` entries are collected, so a directory far beyond
        // the budget is not read to its end first.
        let read = |path: &Path, limit: usize| -> io::Result<Vec<std::fs::DirEntry>> {
            let mut entries: Vec<_> = std::fs::read_dir(path)?
                .filter_map(Result::ok)
                .take(limit)
                .collect();
            entries.sort_by_key(std::fs::DirEntry::file_name);
            Ok(entries)
        };

        let mut out = Vec::new();
        // An explicit work stack keeps the walk iterative (no recursion limit of
        // its own) and preserves top-down, sorted order: a directory's files are
        // emitted before its subdirectories are descended into.
        // Each directory carries its depth below `dir`.
        let mut dirs = vec![(dir.to_path_buf(), 0)];
        // The directories the walk went through to reach the current one, which
        // is last, as canonical paths. A symlink can lead anywhere in the base,
        // so the parents in a path do not tell which these are.
        let mut chain: Vec<PathBuf> = Vec::new();

        while let Some((current, depth)) = dirs.pop() {
            // Everything below the previous directory is done, so what is left
            // of the chain up to this depth leads to this one.
            chain.truncate(depth);
            chain.push(current.clone());
            if depth > 0 {
                subdirectories.push(current.clone());
            }

            self.listed_directories += 1;
            self.check_walk_budget(out.len() + dirs.len(), &current, span, stack)?;

            // One more than is left, so that going over shows.
            let entries_left = MAX_INCLUDE_DIR_ENTRIES - self.listed_entries;
            let entries = read(&current, entries_left + 1).map_err(|e| {
                let message = format!("cannot read directory '{}': {e}", shown_path(&current));
                self.error_about(IncludeErrorKind::NotFound, message, &current, span, stack)
            })?;
            if entries.len() > entries_left {
                return Err(self.error_about(
                    IncludeErrorKind::Depth,
                    format!(
                        "directory includes listed more than the maximum of \
                         {MAX_INCLUDE_DIR_ENTRIES} directory entries, at '{}'",
                        shown_path(&current)
                    ),
                    &current,
                    span,
                    stack,
                ));
            }
            self.listed_entries += entries.len();

            let mut subdirs = Vec::new();
            for entry in entries {
                let name = entry.file_name();
                let name = name.to_string_lossy();
                // Skip hidden files and directories (dotfiles), like os.walk
                // filtered by annotatedyaml's `_is_file_valid`.
                if name.starts_with('.') {
                    continue;
                }
                let entry_path = entry.path();
                if entry_path.is_dir() {
                    if self.dir_recursive {
                        // Confine subdirectories too, so a symlinked directory
                        // cannot redirect the walk outside the base tree.
                        let subdir = self.confine(
                            entry_path.clone(),
                            &entry_path.to_string_lossy(),
                            span,
                            stack,
                        )?;

                        if !chain.contains(&subdir) {
                            subdirs.push(subdir);

                            let waiting = out.len() + dirs.len() + subdirs.len();
                            self.check_walk_budget(waiting, &current, span, stack)?;
                        }
                    }
                    continue;
                }
                // Only YAML files participate.
                if !entry_path
                    .extension()
                    .is_some_and(|ext| ext == "yaml" || ext == "yml")
                {
                    continue;
                }
                // `secrets.yaml` is configuration for the `!secret` feature, not
                // content to include; skip it only when that feature is enabled.
                if self.tags.secrets && name == "secrets.yaml" {
                    continue;
                }
                // Confine each entry (following symlinks) before reading, so a
                // symlink inside the directory cannot escape the base tree. Key
                // on the entry's own stem, not the resolved target, so a
                // symlinked entry keeps its name.
                let confined = self.confine(
                    entry_path.clone(),
                    &entry_path.to_string_lossy(),
                    span,
                    stack,
                )?;
                let stem = entry_path
                    .file_stem()
                    .map(|s| s.to_string_lossy().into_owned())
                    .unwrap_or_default();
                out.push((stem, confined));

                let waiting = out.len() + dirs.len() + subdirs.len();
                self.check_walk_budget(waiting, &current, span, stack)?;
            }
            // Push subdirectories in reverse so the `pop()` above visits them in
            // ascending (sorted) order, immediately after the current directory.
            for subdir in subdirs.into_iter().rev() {
                dirs.push((subdir, depth + 1));
            }
        }
        Ok(out)
    }

    /// Refuse a directory walk that has found more than the load may expand.
    ///
    /// A file is charged to `expansions` when it is read, and a directory to
    /// `listed_directories` when it is listed. `waiting` are the files and
    /// directories a walk has found and not come to yet. They count from the
    /// moment they are found, or a walk could collect them without end before
    /// either charge is made.
    fn check_walk_budget(
        &self,
        waiting: usize,
        directory: &Path,
        span: Span,
        stack: &[Inclusion],
    ) -> Result<(), IncludeError> {
        if self.expansions + self.listed_directories + waiting <= MAX_INCLUDE_EXPANSIONS {
            return Ok(());
        }

        Err(self.error_about(
            IncludeErrorKind::Depth,
            format!(
                "include expansion exceeded the maximum of {MAX_INCLUDE_EXPANSIONS} \
                 files and directories, at '{}' (symlinked directories that lead to each other?)",
                shown_path(directory)
            ),
            directory,
            span,
            stack,
        ))
    }

    fn resolve_include_dir_merge_named(
        &mut self,
        node: &YamlNode,
        stack: &[Inclusion],
    ) -> Result<YamlNode, IncludeError> {
        let (mut directory, files) = self.read_directory(node, DirectoryForm::MergeNamed, stack)?;
        let mut pairs = Vec::new();
        let mut members = Vec::new();

        for file in files {
            // Only a file whose root is a mapping has pairs to merge. Any
            // other file contributes nothing, so nothing is written back to it.
            let mut dropped = |document| {
                directory
                    .unrecorded
                    .add_dropped_file(file.file_id, document, &self.file_map);
            };
            let Some((mut root, stream)) = file.documents.into_iter().next() else {
                dropped(None);
                continue;
            };
            let YamlNodeKind::Mapping(file_pairs) = &mut root.kind else {
                dropped(Some((&root, &stream)));
                continue;
            };

            let file_pairs = std::mem::take(file_pairs);
            let layout = DocumentLayout::Merged {
                entries: file_pairs.len(),
                shell: Box::new(root),
            };
            members.push(DirectoryMember {
                file_id: file.file_id,
                documents: vec![MemberDocument { stream, layout }],
            });
            pairs.extend(file_pairs);
        }

        Ok(directory.into_node(node, YamlNodeKind::Mapping(pairs), members))
    }

    fn resolve_include_dir_merge_list(
        &mut self,
        node: &YamlNode,
        stack: &[Inclusion],
    ) -> Result<YamlNode, IncludeError> {
        let (directory, files) = self.read_directory(node, DirectoryForm::MergeList, stack)?;
        let mut items = Vec::new();
        let mut members = Vec::new();

        // A document that is a sequence contributes its items; any other
        // document is one item itself.
        for file in files {
            let mut documents = Vec::new();
            for (mut root, stream) in file.documents {
                let layout = if let YamlNodeKind::Sequence(file_items) = &mut root.kind {
                    let file_items = std::mem::take(file_items);
                    let layout = DocumentLayout::Merged {
                        entries: file_items.len(),
                        shell: Box::new(root),
                    };
                    items.extend(file_items);
                    layout
                } else {
                    items.push(root);
                    DocumentLayout::Whole
                };
                documents.push(MemberDocument { stream, layout });
            }

            members.push(DirectoryMember {
                file_id: file.file_id,
                documents,
            });
        }

        Ok(directory.into_node(node, YamlNodeKind::Sequence(items), members))
    }

    /// Reject an include chain that has grown past [`MAX_INCLUDE_DEPTH`], even if
    /// it is acyclic. Bounds stack/memory use against a long linear chain.
    fn check_include_depth(&self, span: Span, stack: &[Inclusion]) -> Result<(), IncludeError> {
        if stack.len() >= MAX_INCLUDE_DEPTH {
            let message = format!("include chain exceeds the maximum depth of {MAX_INCLUDE_DEPTH}");
            return Err(self.error_at(IncludeErrorKind::Depth, message, span, stack));
        }
        Ok(())
    }

    /// Join an include argument to the requesting file's directory and confine
    /// the result to the configured base directory. Rejects absolute targets,
    /// `..` traversal, and symlink escapes that leave the base tree.
    fn resolve_path(
        &self,
        filename: &str,
        span: Span,
        stack: &[Inclusion],
    ) -> Result<PathBuf, IncludeError> {
        let file_dir = self
            .file_map
            .get(span.file_id as usize)
            .and_then(|p| p.parent())
            .unwrap_or_else(|| self.base_dir());
        let candidate = file_dir.join(filename);
        self.confine(candidate, filename, span, stack)
    }

    /// Reject a path that resolves outside the base directory, returning the
    /// path to read or walk. Without a base every path is outside.
    ///
    /// This is the check before anything is opened. A directory on the path can
    /// still be swapped after it, so a file is checked once more when it is open
    /// (see [`confined_read`]).
    ///
    /// An existing path is canonicalized (fully symlink-resolved) and checked
    /// against the base. When canonicalization fails the path is checked
    /// lexically instead, which distinguishes a traversal attempt (reported as
    /// confinement) from an in-base path that simply does not exist (returned so
    /// the caller can treat a missing file as not-found and a missing directory
    /// as empty, matching Home Assistant). The one case that is refused outright
    /// is a *symlink* that does not canonicalize: its target is dangling or
    /// untrusted, and re-following it at read time could escape the base after
    /// this check, so it is reported as not-found rather than opened.
    fn confine(
        &self,
        candidate: PathBuf,
        filename: &str,
        span: Span,
        stack: &[Inclusion],
    ) -> Result<PathBuf, IncludeError> {
        let confinement = || self.outside_error(filename, span, stack);
        let Some(base) = &self.base else {
            return Err(confinement());
        };

        match dunce::canonicalize(&candidate) {
            Ok(resolved) => {
                if !resolved.starts_with(&base.canonical) {
                    return Err(confinement());
                }
                Ok(resolved)
            }
            Err(_) => {
                // The path does not canonicalize (it is missing, or a dangling
                // symlink), so it is checked lexically. The canonical base is
                // absolute, so a relative candidate must be anchored to the
                // current directory first (the same directory the canonical
                // base was resolved against). Otherwise a relative `include_dir` like
                // "." leaves the candidate relative, and a missing in-tree file
                // (`missing.yaml`) fails `starts_with` and is misreported as a
                // confinement escape instead of a plain not-found.
                let lexical = lexical_normalize(&anchored_to_current_dir(&candidate));
                if !lexical.starts_with(&base.canonical) {
                    return Err(confinement());
                }
                // The candidate may have failed to canonicalize only for a
                // missing segment it steps back out of (`missing/../link.yaml`),
                // while the path it comes down to exists. That path is what a
                // read opens, so it gets the full check: a symlink in it that
                // leaves the base is an escape like any other.
                if let Ok(resolved) = dunce::canonicalize(&lexical) {
                    if !resolved.starts_with(&base.canonical) {
                        return Err(confinement());
                    }
                    return Ok(resolved);
                }
                // A symlink whose target does not canonicalize must not be
                // returned: `read_to_string` would re-follow it, and the target
                // could be swapped to point outside the base after this check.
                // `symlink_metadata` does not follow the final component, so it
                // detects exactly this dangling-symlink case.
                let is_symlink = lexical
                    .symlink_metadata()
                    .map(|m| m.file_type().is_symlink())
                    .unwrap_or(false);
                if is_symlink {
                    return Err(self.error_about(
                        IncludeErrorKind::NotFound,
                        format!(
                            "cannot read included file '{}': not found",
                            shown_path(filename)
                        ),
                        &lexical,
                        span,
                        stack,
                    ));
                }
                // A genuinely-missing, non-symlink path: safe to return. Opening
                // it as a file fails cleanly (not-found); a directory include
                // finds nothing (`is_dir()` is false) and resolves to empty.
                Ok(lexical)
            }
        }
    }

    /// The error for the target `filename` of the directive at `span`, which
    /// resolves outside the base directory.
    fn outside_error(&self, filename: &str, span: Span, stack: &[Inclusion]) -> IncludeError {
        let message = format!(
            "'{}' resolves outside the configured include directory",
            shown_path(filename)
        );
        self.error_at(IncludeErrorKind::Confinement, message, span, stack)
    }

    /// An error at `span`, in the file that holds it.
    fn error_at(
        &self,
        kind: IncludeErrorKind,
        message: impl Into<String>,
        span: Span,
        stack: &[Inclusion],
    ) -> IncludeError {
        IncludeError {
            kind,
            message: message.into(),
            path: self.source_file(span),
            include_stack: self.directives(stack),
            span: Some(span),
        }
    }

    /// An error about `path`, the file or directory the directive at
    /// `directive` leads to. The position to look at is the directive's, which
    /// is not in `path`, so it goes last on the include stack. The rendered
    /// error leaves `path` out, so `message` has to name it.
    fn error_about(
        &self,
        kind: IncludeErrorKind,
        message: impl Into<String>,
        path: &Path,
        directive: Span,
        stack: &[Inclusion],
    ) -> IncludeError {
        let mut include_stack = self.directives(stack);
        include_stack.push((self.source_file(directive), directive.line));

        IncludeError {
            kind,
            message: message.into(),
            path: Some(path.to_path_buf()),
            include_stack,
            span: None,
        }
    }

    /// The error for what is wrong in `path`, the file the directive at
    /// `directive` includes. It has a position in that file, on top of the
    /// directive.
    fn error_inside(
        &self,
        kind: IncludeErrorKind,
        error: ScanError,
        path: &Path,
        directive: Span,
        stack: &[Inclusion],
    ) -> IncludeError {
        IncludeError {
            span: Some(error.span),
            ..self.error_about(kind, error.message, path, directive, stack)
        }
    }

    /// Where each directive that led into `stack` is written.
    fn directives(&self, stack: &[Inclusion]) -> Vec<(Option<PathBuf>, u32)> {
        stack
            .iter()
            .map(|Inclusion { directive, .. }| (self.source_file(*directive), directive.line))
            .collect()
    }

    /// The file `span` is in, for an error or a report of a miss to name:
    /// `None` in an in-memory root, which has none.
    fn source_file(&self, span: Span) -> Option<PathBuf> {
        if span.file_id == ROOT_FILE_ID && !self.root_is_a_file {
            return None;
        }
        self.file_map.get(span.file_id as usize).cloned()
    }

    /// The base directory as the caller gave it, or an empty path without one,
    /// so the in-memory root is named `<root>` rather than placed in a
    /// directory nothing resolves against.
    fn base_dir(&self) -> &Path {
        self.base.as_ref().map_or(Path::new(""), |base| &base.dir)
    }

    /// The canonical base directory, the boundary of every read, when there is
    /// a base. A document keeps it, to hold its write-back to the same boundary
    /// (see [`confine_write_back`]).
    pub fn canonical_base(&self) -> Option<&Path> {
        self.base.as_ref().map(|base| base.canonical.as_path())
    }

    /// Read a confined file, register it for write-back, and compose it to AST
    /// nodes. These three steps always occur together at an include boundary;
    /// `display` names the file in the read error, `every_document` says whether
    /// the caller resolves more than the first document, and `span` is the
    /// directive that includes it. The caller hands the expansion to
    /// [`finish_expansion`](Self::finish_expansion) once the file is resolved.
    fn read_and_compose(
        &mut self,
        path: &Path,
        display: &str,
        every_document: bool,
        span: Span,
        stack: &[Inclusion],
    ) -> Result<IncludedFile, IncludeError> {
        // Bound the total number of file expansions, not just the chain depth: a
        // diamond lattice re-expands a shared subtree once per route and would
        // otherwise blow up as `2^depth` from a few tiny files (see
        // [`MAX_INCLUDE_EXPANSIONS`]). Every include/dir file read funnels through
        // here, so this single check covers all directive families.
        // The directories listed for `!include_dir_*` share the budget (see
        // `check_walk_budget`).
        self.expansions += 1;
        if self.expansions + self.listed_directories > MAX_INCLUDE_EXPANSIONS {
            return Err(self.error_about(
                IncludeErrorKind::Depth,
                format!(
                    "include expansion exceeded the maximum of {MAX_INCLUDE_EXPANSIONS} files, \
                     at '{}' (a fan-out of nested includes)",
                    shown_path(path)
                ),
                path,
                span,
                stack,
            ));
        }
        let expansion = self.start_expansion(path, every_document, span, stack)?;

        let content = self
            .canonical_base()
            .ok_or(ReadError::Outside)
            .and_then(|base| read_inside(path, base))
            .map_err(|error| match error {
                ReadError::Outside => self.outside_error(display, span, stack),
                ReadError::Io(e) => {
                    let message =
                        format!("cannot read included file '{}': {e}", shown_path(display));
                    self.error_about(IncludeErrorKind::NotFound, message, path, span, stack)
                }
                ReadError::NotUtf8(e) => {
                    let file_id = self.register_file(path.to_path_buf(), None);
                    let invalid = invalid_utf8_error(&e, file_id);
                    self.error_inside(IncludeErrorKind::Encoding, invalid, path, span, stack)
                }
            })?;
        let source = fallible::copy_text(&content)?;
        let file_id = self.register_file(path.to_path_buf(), Some(source));
        let nodes = compose_with_file_id(&content, file_id, self.parse_options)
            .map_err(|e| self.error_inside(kind_of(&e), e, path, span, stack))?;
        // A file without a root has nothing of its own in the tree, so its
        // text is kept whole to write new content after.
        let rootless_text = nodes.is_empty().then_some(content);
        Ok(IncludedFile {
            file_id,
            nodes,
            rootless_text,
            expansion,
        })
    }

    /// Extract the non-empty string argument of an include tag, or a structured
    /// "needs an argument" error naming `tag`. A missing argument (the tag with
    /// no scalar) and a blank or whitespace-only argument are both rejected, so
    /// `!include` / `!include_dir_*` always carry a real target.
    fn scalar_arg(
        &self,
        node: &YamlNode,
        tag: &str,
        stack: &[Inclusion],
    ) -> Result<String, IncludeError> {
        match &node.kind {
            YamlNodeKind::Scalar(s, _) if !s.trim().is_empty() => Ok(s.clone()),
            _ => {
                let message = format!("{tag} needs an argument");
                Err(self.error_at(IncludeErrorKind::Invalid, message, node.span, stack))
            }
        }
    }
}

/// The boundary for the base directory `dir`: its canonical, symlink-free
/// path. `None` when no absolute boundary can be told, and then nothing is
/// read at all.
///
/// An empty `dir` is the current directory, as it is for `pathlib`. A base
/// that does not exist yet falls back to a lexical normalization, so
/// confinement still rejects `..` escapes. That path is anchored to the
/// current directory first: normalized on its own, a relative base such as
/// `missing/..` (or the empty one) collapses to an empty path, and every path
/// starts with that, which would leave no boundary at all.
/// `dunce::canonicalize` avoids Windows' `\\?\` verbatim prefix, so the
/// boundary compares equal to lexically normalized candidates on every OS.
fn canonical_boundary(dir: &Path) -> Option<PathBuf> {
    let dir = if dir.as_os_str().is_empty() {
        Path::new(".")
    } else {
        dir
    };
    let canonical = dunce::canonicalize(dir)
        .unwrap_or_else(|_| lexical_normalize(&anchored_to_current_dir(dir)));

    canonical.is_absolute().then_some(canonical)
}

/// Why a write-back was refused before anything was written.
#[derive(Debug)]
pub enum WriteBackError {
    /// A file would land outside the include base.
    Outside(IncludeError),
    /// Where the file at `path` would land cannot be told.
    Unresolvable { path: PathBuf, error: io::Error },
}

/// Check that every included file in `targets` would still be written inside
/// `base`, the canonical include base its document was loaded with.
///
/// Each target was inside the base when it was read, but a directory above it
/// may have become a symlink since, and a write follows that. Call this with
/// every target before the first write, so a refusal leaves the tree as it was.
///
/// This tells where a write lands at the time of the check. A directory
/// swapped between the check and the write is not caught.
pub fn confine_write_back<'a>(
    base: Option<&Path>,
    targets: impl IntoIterator<Item = &'a PathBuf>,
) -> Result<(), WriteBackError> {
    for target in targets {
        let directory = write_directory(target).map_err(|error| WriteBackError::Unresolvable {
            path: target.clone(),
            error,
        })?;

        // Without a base nothing was included, so there is no file to allow.
        if !base.is_some_and(|base| directory.starts_with(base)) {
            return Err(WriteBackError::Outside(outside_the_base(target)));
        }
    }
    Ok(())
}

/// The real directory a write to `target` lands in. The file itself is not
/// resolved: a write replaces it, also when it is a symlink (see
/// [`crate::safe_io`]).
///
/// For a directory that is missing this is its nearest ancestor that exists.
/// The write then fails by itself, and says what is missing, unless that
/// ancestor already leads out of the base. Any other failure to resolve the
/// directory is returned, since the write might get past it.
fn write_directory(target: &Path) -> io::Result<PathBuf> {
    // A bare file name has an empty parent, which does not resolve: anchored,
    // it is the current directory, where the write puts it.
    let target = anchored_to_current_dir(target);

    for directory in target.ancestors().skip(1) {
        match dunce::canonicalize(directory) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            resolved => return resolved,
        }
    }
    Err(io::ErrorKind::NotFound.into())
}

/// The error for an included file whose write-back would leave the base.
fn outside_the_base(target: &Path) -> IncludeError {
    IncludeError {
        kind: IncludeErrorKind::Confinement,
        message: format!(
            "'{}' now resolves outside the configured include directory; \
             refusing to write it back",
            shown_path(target)
        ),
        path: Some(target.to_path_buf()),
        include_stack: Vec::new(),
        span: None,
    }
}

/// `path` as an absolute path: a relative one is joined to the current
/// directory. When that directory cannot be told, the path stays relative.
fn anchored_to_current_dir(path: &Path) -> PathBuf {
    if path.is_absolute() {
        return path.to_path_buf();
    }

    std::env::current_dir().map_or_else(|_| path.to_path_buf(), |cwd| cwd.join(path))
}

/// Normalize a path lexically (without touching the filesystem): collapse `.`
/// and resolve `..` by popping the previous component. Used for confinement
/// checks on paths that do not yet exist.
fn lexical_normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// The tag of the directive `node` holds, for the [`IncludeSource`] that
/// records it: the source's own spelling, which resolves to `name`, so
/// write-back keeps a `!e!include` written that way. Resolution only reaches
/// a directive through its tag, so `name` is a fallback that never applies.
fn directive_tag(node: &YamlNode, name: &str) -> NodeTag {
    node.tag().cloned().unwrap_or_else(|| NodeTag::from(name))
}

/// How the argument of the directive `node` holds is written, for the
/// [`IncludeSource`] that records it, so write-back spells it the same way.
fn target_style(node: &YamlNode) -> ScalarStyle {
    match node.kind {
        YamlNodeKind::Scalar(_, style) => style,
        _ => ScalarStyle::Plain,
    }
}

/// The comments around the directive `node` holds, for the [`IncludeSource`]
/// that records it. The resolved node carries the comments of its content,
/// so these would be lost with the directive's own node. Only the trivia of
/// the directive's place is kept, the same that an edit replacing a value
/// keeps, and the blanks its line ends in; `None` when there is none of it.
fn directive_comments(node: &YamlNode) -> Option<Box<Comments>> {
    let mut comments = Comments::default();
    comments.adopt_position_from(node.to_comments());
    comments.blanks_behind_value = node.comments().blanks_behind_value.into();

    let has_any = comments.blank_before > 0
        || !comments.head.is_empty()
        || comments.inline.is_some()
        || !comments.blanks_behind_value.is_empty()
        || !comments.foot.is_empty();
    has_any.then(|| Box::new(comments))
}

/// Extract the scalar text of a node (the argument of an include directive).
fn scalar_text(node: &YamlNode) -> Option<String> {
    match &node.kind {
        YamlNodeKind::Scalar(s, _) => Some(s.clone()),
        _ => None,
    }
}

/// Compute the write-back changes for a resolved include tree.
///
/// Returns a map of source-file path → new file contents. Each included file
/// is written from its resolved subtree, a plain `!include` as its own text
/// with the edits in it where that holds them, with any nested includes
/// restored to their `!include` directive form. The root file is intentionally
/// omitted: callers retain the original root document, and only modified
/// includes need to be written. So is a `secrets.yaml`, unless `secrets`, the
/// edits to write into those, has any for it: nothing else in a load hands
/// its text out.
pub fn compute_include_changes(
    nodes: &[YamlNode],
    file_map: &[PathBuf],
    file_sources: &FileSources,
    secrets: &SecretEdits,
) -> Result<HashMap<PathBuf, Vec<u8>>, IncludeError> {
    let mut collected = crate::roundtrip::emit::collect_include_changes(nodes, file_sources)
        .map_err(|edit| unstorable_edit(&edit))?;
    yield_to_secret_edits(&mut collected, file_map, secrets);
    collected.extend(secrets.written(file_map)?);
    one_version_of_each(collected, file_map, |_| true)
}

/// Every included file rendered from the tree, whether it changed or not.
///
/// What [`compute_include_changes`] gives for a file that has to be rebuilt,
/// for all of them: the check that a rebuild writes a file back as it was.
pub fn compute_include_renderings(
    nodes: &[YamlNode],
    file_map: &[PathBuf],
    file_sources: &FileSources,
) -> Result<HashMap<PathBuf, Vec<u8>>, IncludeError> {
    let collected = crate::roundtrip::emit::collect_include_renderings(nodes, file_sources)
        .map_err(|edit| unstorable_edit(&edit))?;
    one_version_of_each(collected, file_map, |_| true)
}

/// The contents of the included files at `paths` only, as
/// [`compute_include_changes`] gives them.
///
/// The occurrences of every other file are left out before any are compared:
/// a file included twice, of which one occurrence is edited, is no conflict
/// for a save that does not write it.
pub fn compute_include_contents(
    nodes: &[YamlNode],
    file_map: &[PathBuf],
    file_sources: &FileSources,
    secrets: &SecretEdits,
    paths: &[&PathBuf],
) -> Result<HashMap<PathBuf, Vec<u8>>, IncludeError> {
    let mut collected = crate::roundtrip::emit::collect_include_changes(nodes, file_sources)
        .map_err(|edit| unstorable_edit(&edit))?;
    yield_to_secret_edits(&mut collected, file_map, secrets);
    collected.extend(secrets.written(file_map)?);
    one_version_of_each(collected, file_map, |path| paths.contains(&path))
}

/// Drop the files in `collected` that are a `secrets.yaml` with a secret edit
/// in `secrets`, where the include that read them left them as they were. A
/// file read both by an `!include` and by a `!secret` is in the tree twice,
/// and only an edit through the include is one to hold against the secret's.
fn yield_to_secret_edits(
    collected: &mut Vec<RenderedFile>,
    file_map: &[PathBuf],
    secrets: &SecretEdits,
) {
    collected.retain(|(file_id, written)| {
        // The include registered the file on its own, so the two meet in
        // its path.
        let path = file_map.get(*file_id as usize);
        if !path.is_some_and(|path| secrets.has_file(path, file_map)) {
            return true;
        }
        // An edit that was set back gives the text of the load too, and
        // still says what the file has to hold. So does one a save wrote
        // that leaves no trace once it is set back, like a comment.
        written.as_ref().map_or(true, |written| written.edited)
            || path.is_some_and(|path| secrets.heard_an_include(path, file_map))
    });
}

/// The contents of every included file `wanted` takes, each from all its
/// occurrences in `collected`.
fn one_version_of_each(
    collected: Vec<RenderedFile>,
    file_map: &[PathBuf],
    wanted: impl Fn(&PathBuf) -> bool,
) -> Result<HashMap<PathBuf, Vec<u8>>, IncludeError> {
    let mut occurrences: HashMap<PathBuf, Vec<WrittenFile>> = HashMap::new();
    for (file_id, written) in collected {
        if let Some(path) = file_map.get(file_id as usize).filter(|path| wanted(path)) {
            occurrences.entry(path.clone()).or_default().push(written?);
        }
    }
    occurrences
        .into_iter()
        .map(|(path, written)| {
            let bytes = one_version(written, &path)?;
            Ok((path, bytes))
        })
        .collect()
}

/// The one version to write of the file at `path`, from all its occurrences.
///
/// The same physical file can be included more than once. If two of its
/// occurrences hold different content (one was edited, the other not, or
/// both edited differently), there is no single correct content to write:
/// refuse rather than silently dropping one edit.
///
/// Two occurrences hold the same content when they write the same bytes, or
/// render the same from the tree: one may keep the file's text where the
/// other is rendered anew, and an untouched one renders as the file's text.
/// All of them must be linked that way, in whatever order they were found.
/// The one written is one that keeps the file's text, when there is one.
fn one_version(occurrences: Vec<WrittenFile>, path: &Path) -> Result<Vec<u8>, IncludeError> {
    // Link each occurrence to the first one found with the same bytes, and
    // to the first with the same rendering. A file can be included hundreds
    // of times, so no occurrence is compared with every other one.
    let mut links = Links::new(occurrences.len());
    let mut by_bytes: HashMap<&[u8], usize> = HashMap::new();
    let mut by_rendering: HashMap<&[u8], usize> = HashMap::new();
    for (index, occurrence) in occurrences.iter().enumerate() {
        let first = *by_bytes.entry(&occurrence.bytes).or_insert(index);
        links.join(first, index);
        let first = *by_rendering.entry(&occurrence.from_tree).or_insert(index);
        links.join(first, index);
    }
    if !links.all_joined() {
        return Err(conflicting_edits(path));
    }

    let keeping = occurrences.iter().position(WrittenFile::keeps_its_text);
    let chosen = keeping.unwrap_or(0);
    Ok(occurrences
        .into_iter()
        .nth(chosen)
        .map(|written| written.bytes)
        .unwrap_or_default())
}

/// Which occurrences of a file are linked, as groups that grow by joining.
struct Links {
    /// For each occurrence, one it is linked to, up to the one that stands
    /// for its group, which points at itself.
    toward: Vec<usize>,
}

impl Links {
    fn new(count: usize) -> Self {
        Self {
            toward: (0..count).collect(),
        }
    }

    /// The occurrence that stands for the group `index` is in.
    fn group_of(&mut self, mut index: usize) -> usize {
        while self.toward[index] != index {
            // Point past the next one on the way, so the next walk is shorter.
            self.toward[index] = self.toward[self.toward[index]];
            index = self.toward[index];
        }
        index
    }

    fn join(&mut self, one: usize, other: usize) {
        let one = self.group_of(one);
        let other = self.group_of(other);
        self.toward[other] = one;
    }

    /// Whether every occurrence is in one group.
    fn all_joined(&mut self) -> bool {
        let Some(first) = (!self.toward.is_empty()).then(|| self.group_of(0)) else {
            return true;
        };
        (1..self.toward.len()).all(|index| self.group_of(index) == first)
    }
}

/// The included files whose own content changed, each with its new contents,
/// in document order: what `YAMLRocksDocument.save` writes.
///
/// A file included more than once is written once. When two of its edited
/// occurrences differ there is no single content to write, and writing one
/// after the other would drop an edit without a word, so that is an error
/// before anything is written. An edit to one occurrence alone is written.
pub fn compute_changed_include_changes(
    nodes: &[YamlNode],
    file_map: &[PathBuf],
    file_sources: &FileSources,
    secrets: &SecretEdits,
) -> Result<Vec<(PathBuf, Vec<u8>)>, IncludeError> {
    let mut changes: Vec<(PathBuf, Vec<WrittenFile>)> = Vec::new();
    // Where each path sits in `changes`, so a document with many changed
    // files looks an occurrence up without scanning them all.
    let mut position: HashMap<&Path, usize> = HashMap::new();

    let mut collected =
        crate::roundtrip::emit::collect_changed_include_changes(nodes, file_sources, |file_id| {
            let path = file_map.get(file_id as usize);
            path.is_some_and(|path| secrets.heard_an_include(path, file_map))
        })
        .map_err(|edit| unstorable_edit(&edit))?;
    yield_to_secret_edits(&mut collected, file_map, secrets);
    collected.extend(secrets.written(file_map)?);
    for (file_id, written) in collected {
        let Some(path) = file_map.get(file_id as usize) else {
            continue;
        };
        let written = written?;

        match position.get(path.as_path()) {
            Some(&index) => changes[index].1.push(written),
            None => {
                position.insert(path, changes.len());
                changes.push((path.clone(), vec![written]));
            }
        }
    }
    changes
        .into_iter()
        .map(|(path, written)| {
            let bytes = one_version(written, &path)?;
            Ok((path, bytes))
        })
        .collect()
}

/// The error for a file whose occurrences would be written back differently.
fn conflicting_edits(path: &Path) -> IncludeError {
    IncludeError {
        kind: IncludeErrorKind::Invalid,
        message: format!(
            "'{}' is included more than once with conflicting edits; \
             write-back cannot store two different versions of one file",
            shown_path(path)
        ),
        path: Some(path.to_path_buf()),
        include_stack: Vec::new(),
        span: None,
    }
}

/// The error for an edit to a directory include's content that none of the
/// files it read can store.
fn unstorable_edit(edit: &UnstorableEdit) -> IncludeError {
    let (what, consequence) = match (edit.change, edit.form) {
        (DirectoryChange::Added, DirectoryForm::Named) => (
            "has a key that none of its files holds",
            "cannot create a file for it",
        ),
        (DirectoryChange::Removed, DirectoryForm::Named) => {
            ("lost a key", "cannot delete the file it came from")
        }
        (DirectoryChange::Added | DirectoryChange::Removed, DirectoryForm::List) => (
            "had an item added or removed",
            "cannot tell which file holds which document anymore",
        ),
        (DirectoryChange::Added, DirectoryForm::MergeNamed) => (
            "has a key that none of its files holds",
            "cannot choose a file for it",
        ),
        (DirectoryChange::Added, DirectoryForm::MergeList) => (
            "has an item that none of its files holds",
            "cannot choose a file for it",
        ),
        // A merge form takes a removed entry off the file it came from instead
        // of recording `Removed`, so that pairing never happens.
        (DirectoryChange::Replaced, _)
        | (DirectoryChange::Removed, DirectoryForm::MergeNamed | DirectoryForm::MergeList) => (
            "was replaced as a whole",
            "cannot split the new value over its files",
        ),
    };

    IncludeError {
        kind: IncludeErrorKind::Invalid,
        message: format!(
            "the directory '{}' ({}) {what}; write-back {consequence}",
            shown_path(&edit.path),
            edit.form.directive(),
        ),
        path: Some(edit.path.clone()),
        include_stack: Vec::new(),
        span: None,
    }
}

/// What kind of include-resolution failure occurred, so the FFI layer can raise
/// a precise Python exception (e.g. a missing file versus an escape attempt).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum IncludeErrorKind {
    /// An included file or directory does not exist or could not be read.
    NotFound,
    /// An include refers back to a file already in the chain.
    Circular,
    /// The include chain grew past [`MAX_INCLUDE_DEPTH`], or the load expands
    /// to more files or nodes than it may.
    Depth,
    /// A target resolves outside the configured base directory.
    Confinement,
    /// A `!secret` name is not defined in any `secrets.yaml`.
    SecretNotFound,
    /// An `!env_var` references an undefined variable with no default.
    EnvVarUndefined,
    /// An included file is not valid YAML (the composer rejected it). Carries the
    /// failing span so it surfaces as a located `YAMLRocksParseError` pointing at
    /// the included file, identical to how the same content errors as a root.
    Parse,
    /// An included file is not valid UTF-8. Raises the same class as a root
    /// with the same content, like [`Self::Parse`].
    Encoding,
    /// A malformed argument or other resolution failure. The catch-all.
    #[default]
    Invalid,
    /// There was no memory left to load the files into. Has no message or place.
    OutOfMemory,
}

/// The kind of failure `error`, from composing a file, is.
fn kind_of(error: &ScanError) -> IncludeErrorKind {
    match error.kind {
        ScanErrorKind::Syntax => IncludeErrorKind::Parse,
        ScanErrorKind::OutOfMemory => IncludeErrorKind::OutOfMemory,
    }
}

impl From<OutOfMemory> for IncludeError {
    fn from(_: OutOfMemory) -> Self {
        Self {
            kind: IncludeErrorKind::OutOfMemory,
            message: String::new(),
            path: None,
            include_stack: Vec::new(),
            span: None,
        }
    }
}

/// A file read for an include, composed to its document roots.
///
/// An included root becomes a value inside the including document, so the
/// parts of its own file's stream around it (its empty documents, directives
/// and `---`) must not travel with it: the including stream would replay them
/// as its own. Whoever uses a root moves them off it with
/// [`IncludedStream::take_from`], to replay when the file is written back.
struct IncludedFile {
    /// The id the file was registered under, for write-back.
    file_id: u32,
    /// The file's document roots, each still holding its stream parts.
    nodes: Vec<YamlNode>,
    /// The file's text, when it holds no document root. See
    /// [`IncludedStream::rootless_text`].
    rootless_text: Option<String>,
    /// What to charge the file by, once it is resolved.
    expansion: FileExpansion,
}

/// A directive a node reaches: written on it, or through an alias it is.
#[derive(Clone, Copy)]
struct ReachedDirective<'a> {
    /// The directive's tag, resolved (`!include` for a `!e!` written under
    /// `%TAG !e! !include`).
    tag: &'a str,
    /// Where the node reaches it: the directive itself, or the alias.
    at: &'a YamlNode,
}

/// The directory a `!include_dir_*` directive names.
struct DirectoryTarget {
    form: DirectoryForm,
    /// The directive's argument, as written.
    dirname: String,
    /// How the argument is written. See [`IncludeSource::target_style`].
    target_style: ScalarStyle,
    /// The directory it resolved to.
    path: PathBuf,
    /// See [`IncludedDirectory::unrecorded`].
    unrecorded: UnrecordedReads,
}

impl DirectoryTarget {
    /// The node the directive resolves to: `content`, recording the directive
    /// and which entries of the content came from which of `members`, so an
    /// edit is written back to the file it belongs to.
    fn into_node(
        self,
        directive: &YamlNode,
        content: YamlNodeKind,
        members: Vec<DirectoryMember>,
    ) -> YamlNode {
        let directory = IncludedDirectory {
            form: self.form,
            path: self.path,
            members,
            change: None,
            added_entries: 0,
            unrecorded: self.unrecorded,
        };

        let mut node = YamlNode::new(content, directive.span);
        node.take_position_of(directive);
        node.set_source(Some(Box::new(IncludeSource {
            copy_id: 0,
            tag: directive_tag(directive, self.form.directive()),
            target: self.dirname.into_boxed_str(),
            target_style: self.target_style,
            target_file_id: None,
            included: Some(Box::new(Included::Directory(directory))),
            comments: directive_comments(directive),
        })));
        node
    }
}

/// One file in a directory a `!include_dir_*` directive read.
struct DirectoryFile {
    /// The file's name without its extension: its key in the `_named` forms.
    stem: String,
    /// The id the file was registered under, for write-back.
    file_id: u32,
    /// The documents that were read, each resolved, with the stream parts
    /// that sat around it.
    documents: Vec<(YamlNode, IncludedStream)>,
    /// The file's text, when it holds no document root. See
    /// [`IncludedStream::rootless_text`].
    rootless_text: Option<String>,
}

/// Error during include resolution.
#[derive(Debug)]
pub struct IncludeError {
    pub kind: IncludeErrorKind,
    pub message: String,
    /// The file the error is in, or the file or directory it is about. `None`
    /// for one in an in-memory root.
    pub path: Option<PathBuf>,
    /// The include directives that lead to `path`, outermost first, each as
    /// the file it is written in (`None` for an in-memory root) and its line.
    pub include_stack: Vec<(Option<PathBuf>, u32)>,
    /// Where in `path` the error is. `None` when it is about `path` as a
    /// whole, such as a file that is missing: the directive to look at is then
    /// the last of `include_stack`.
    pub span: Option<Span>,
}

#[cfg(all(test, unix))]
mod tests {
    use super::{
        canonical_boundary, confine_write_back, lexical_normalize, one_version, IncludeErrorKind,
        IncludeResolver, ResolveTags, WriteBackError,
    };
    use crate::roundtrip::emit::WrittenFile;
    use crate::scanner::Span;
    use std::ffi::CString;
    use std::fs;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::symlink;
    use std::path::{Path, PathBuf};
    use std::sync::mpsc;
    use std::time::Duration;

    /// What `work` returns, or a failed test when it takes too long. It runs on
    /// a thread of its own, so work that never ends does not hold up the suite.
    pub(super) fn finish_in_time<T: Send + 'static>(
        work: impl FnOnce() -> T + Send + 'static,
    ) -> T {
        let (sender, receiver) = mpsc::channel();
        std::thread::spawn(move || sender.send(work()));

        receiver
            .recv_timeout(Duration::from_secs(10))
            .expect("the work did not finish in time")
    }

    /// Create a named pipe at `path`.
    pub(super) fn make_fifo(path: &Path) {
        let path = CString::new(path.as_os_str().as_bytes()).unwrap();
        // SAFETY: `path` is a string that ends in a null byte, and it lives
        // until after the call.
        let status = unsafe { libc::mkfifo(path.as_ptr(), 0o600) };
        assert_eq!(status, 0, "{}", std::io::Error::last_os_error());
    }

    /// An empty directory for a walk test `name`, as its canonical path.
    fn walk_tree(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("yamlrocks-walk-{name}-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        dunce::canonicalize(&dir).unwrap()
    }

    /// Write an empty YAML file at `path`, with the directories above it.
    fn touch(path: &Path) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, "").unwrap();
    }

    /// The stems of the files a recursive walk of `dir` finds, in order.
    fn walked(dir: &Path) -> Vec<String> {
        let dir = dir.to_path_buf();
        finish_in_time(move || {
            let tags = ResolveTags {
                includes: true,
                secrets: false,
                env_var: false,
            };
            let files = IncludeResolver::new(dir.clone(), tags)
                .with_dir_recursive(true)
                .collect_dir_files(&dir, Span::new(0, 0, 0, 0), &[], &mut Vec::new())
                .unwrap();
            files.into_iter().map(|(stem, _)| stem).collect()
        })
    }

    /// A link back to the directory it is in, or to one above it, is skipped,
    /// and everything else is still found, top-down and sorted.
    #[test]
    fn a_walk_skips_a_link_to_a_directory_it_is_inside() {
        let dir = walk_tree("loop");
        for file in ["zero.yaml", "a/one.yaml", "a/deep/two.yaml", "b/three.yaml"] {
            touch(&dir.join(file));
        }
        symlink(".", dir.join("a/again")).unwrap();
        symlink("../..", dir.join("a/deep/top")).unwrap();

        assert_eq!(walked(&dir), ["zero", "one", "two", "three"]);
        fs::remove_dir_all(&dir).ok();
    }

    /// Two directories that link to each other are each walked once from either
    /// side. Neither path is a prefix of the other, so only the way the walk
    /// came tells that it is a loop.
    #[test]
    fn a_walk_skips_the_loop_of_two_siblings() {
        let dir = walk_tree("siblings");
        touch(&dir.join("a/one.yaml"));
        touch(&dir.join("b/two.yaml"));
        symlink("../b", dir.join("a/link")).unwrap();
        symlink("../a", dir.join("b/link")).unwrap();

        assert_eq!(walked(&dir), ["one", "two", "two", "one"]);
        fs::remove_dir_all(&dir).ok();
    }

    /// Directories that all link to each other are no loop on any one route,
    /// but the routes through them outnumber the limit of one walk.
    #[test]
    fn a_walk_through_directories_that_all_link_to_each_other_is_cut_off() {
        let dir = walk_tree("mesh");
        let names = ["a", "b", "c", "d", "e", "f", "g", "h", "i"];
        for name in names {
            fs::create_dir_all(dir.join(name)).unwrap();
            for other in names.iter().filter(|other| **other != name) {
                symlink(format!("../{other}"), dir.join(name).join(other)).unwrap();
            }
        }

        let walk = dir.clone();
        let error = finish_in_time(move || {
            let tags = ResolveTags {
                includes: true,
                secrets: false,
                env_var: false,
            };
            IncludeResolver::new(walk.clone(), tags)
                .with_dir_recursive(true)
                .collect_dir_files(&walk, Span::new(0, 0, 0, 0), &[], &mut Vec::new())
                .unwrap_err()
        });
        assert!(error
            .message
            .starts_with("include expansion exceeded the maximum of"));
        fs::remove_dir_all(&dir).ok();
    }

    /// A directory that several links lead to is walked for each of them, also
    /// after the walk has been in it and left again.
    #[test]
    fn a_walk_follows_every_link_that_is_not_a_loop() {
        let dir = walk_tree("twice");
        touch(&dir.join("shared/deep/one.yaml"));
        symlink("shared", dir.join("link")).unwrap();
        symlink("shared/deep", dir.join("zlink")).unwrap();

        assert_eq!(walked(&dir), ["one", "one", "one"]);
        fs::remove_dir_all(&dir).ok();
    }

    /// A resolver for every tag family, without a base directory.
    fn without_base() -> IncludeResolver {
        IncludeResolver::without_base(ResolveTags {
            includes: true,
            secrets: true,
            env_var: true,
        })
    }

    /// Without a base, an include is outside it, wherever the process runs:
    /// nothing on disk is read.
    #[test]
    fn an_include_without_a_base_is_refused() {
        let error = without_base()
            .load_str("a: !include Cargo.toml\n", None)
            .unwrap_err();
        assert_eq!(error.kind, IncludeErrorKind::Confinement);
    }

    /// Without a base no `secrets.yaml` is searched, so a secret is undefined.
    #[test]
    fn a_secret_without_a_base_is_undefined() {
        let error = without_base()
            .load_str("a: !secret password\n", None)
            .unwrap_err();
        assert_eq!(error.kind, IncludeErrorKind::SecretNotFound);
    }

    /// The in-memory root of a resolver without a base is not placed in a
    /// directory.
    #[test]
    fn the_root_without_a_base_is_named_on_its_own() {
        let mut resolver = without_base();
        resolver.load_str("a: 1\n", None).unwrap();
        let (files, _) = resolver.into_parts();
        assert_eq!(files[0], Path::new("<root>"));
    }

    /// An empty base is the current directory, not an empty boundary every
    /// path would be inside of.
    #[test]
    fn an_empty_base_is_the_current_directory() {
        let current = dunce::canonicalize(".").unwrap();
        assert_eq!(canonical_boundary(Path::new("")), Some(current));
    }

    /// A missing relative base that climbs back out keeps an absolute
    /// boundary: the directory it names, under the current one.
    #[test]
    fn a_missing_relative_base_keeps_an_absolute_boundary() {
        let current = std::env::current_dir().unwrap();
        assert_eq!(
            canonical_boundary(Path::new("no-such-directory/..")),
            Some(lexical_normalize(&current))
        );
        assert_eq!(
            canonical_boundary(Path::new("no-such-directory/nested")),
            Some(current.join("no-such-directory").join("nested"))
        );
    }

    /// A directory for the test `name` with a `base` and an `outside` in it,
    /// as its canonical path.
    fn write_back_tree(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("yamlrocks-{name}-{}", std::process::id()));
        fs::create_dir_all(dir.join("base/sub")).unwrap();
        fs::create_dir_all(dir.join("outside")).unwrap();
        dunce::canonicalize(&dir).unwrap()
    }

    /// A target under a symlink out of the base is refused, also when the
    /// directory it names there does not exist.
    #[test]
    fn a_write_back_through_a_symlink_out_of_the_base_is_refused() {
        let dir = write_back_tree("write-outside");
        let base = dir.join("base");
        symlink(dir.join("outside"), base.join("link")).unwrap();

        for target in ["link/inc.yaml", "link/missing/inc.yaml"] {
            let target = base.join(target);
            let refused = confine_write_back(Some(&base), [&base.join("sub/inc.yaml"), &target]);

            let Err(WriteBackError::Outside(error)) = refused else {
                panic!("{} was not refused: {refused:?}", target.display());
            };
            assert_eq!(error.kind, IncludeErrorKind::Confinement);
            assert_eq!(error.path, Some(target));
        }
        fs::remove_dir_all(&dir).ok();
    }

    /// A missing directory inside the base is left to the write to report, and
    /// a symlink that stays inside the base is followed.
    #[test]
    fn a_write_back_inside_the_base_is_allowed() {
        let dir = write_back_tree("write-inside");
        let base = dir.join("base");
        symlink(base.join("sub"), base.join("link")).unwrap();

        for target in ["inc.yaml", "missing/inc.yaml", "link/inc.yaml"] {
            let allowed = confine_write_back(Some(&base), [&base.join(target)]);
            assert!(allowed.is_ok(), "{target} was refused: {allowed:?}");
        }
        fs::remove_dir_all(&dir).ok();
    }

    /// A directory that cannot be resolved for another reason than being
    /// missing is refused, not taken to be inside the base.
    #[test]
    fn a_write_back_that_cannot_be_resolved_is_refused() {
        let dir = write_back_tree("write-loop");
        let base = dir.join("base");
        symlink(base.join("loop"), base.join("loop")).unwrap();

        let refused = confine_write_back(Some(&base), [&base.join("loop/inc.yaml")]);
        assert!(matches!(refused, Err(WriteBackError::Unresolvable { .. })));
        fs::remove_dir_all(&dir).ok();
    }

    /// Without a base there is no included file to write back.
    #[test]
    fn a_write_back_without_a_base_is_refused() {
        let target = std::env::temp_dir().join("inc.yaml");
        let refused = confine_write_back(None, [&target]);
        assert!(matches!(refused, Err(WriteBackError::Outside(_))));
    }

    fn written(bytes: &str, from_tree: &str) -> WrittenFile {
        WrittenFile {
            bytes: bytes.into(),
            from_tree: from_tree.into(),
            edited: true,
        }
    }

    /// Occurrences of one file that are linked through the same bytes or the
    /// same rendering agree, in whatever order they come: an untouched one,
    /// one with an edit that changed nothing kept in the file's text, and one
    /// rendered anew with the same edit.
    #[test]
    fn occurrences_agree_in_any_order() {
        let untouched = || written("x:   1\n", "x:   1\n");
        let kept = || written("x:   1\n", "x: 1\n");
        let rendered = || written("x: 1\n", "x: 1\n");
        let orders = [
            vec![untouched(), kept(), rendered()],
            vec![untouched(), rendered(), kept()],
            vec![rendered(), untouched(), kept()],
            vec![rendered(), kept(), untouched()],
        ];
        for order in orders {
            let bytes = one_version(order, Path::new("one.yaml")).unwrap();
            assert_eq!(bytes, b"x:   1\n");
        }
    }

    /// Occurrences with different content are refused, in whatever order.
    #[test]
    fn different_occurrences_conflict_in_any_order() {
        let one = || written("x: 1\n", "x: 1\n");
        let two = || written("x: 2\n", "x: 2\n");
        assert!(one_version(vec![one(), two()], Path::new("one.yaml")).is_err());
        assert!(one_version(vec![two(), one(), one()], Path::new("one.yaml")).is_err());
    }

    fn norm(path: &str) -> String {
        lexical_normalize(Path::new(path))
            .to_string_lossy()
            .into_owned()
    }

    #[test]
    fn collapses_current_dir_segments() {
        assert_eq!(norm("config/./sub/file.yaml"), "config/sub/file.yaml");
    }

    #[test]
    fn resolves_parent_dir_segments() {
        assert_eq!(norm("config/sub/../other.yaml"), "config/other.yaml");
    }

    #[test]
    fn leaves_plain_relative_paths_untouched() {
        assert_eq!(norm("a/b/c.yaml"), "a/b/c.yaml");
    }

    #[test]
    fn dotdot_escape_is_surfaced_for_confinement_to_reject() {
        // Lexical normalization does not keep a leading `..` pair, so an escape
        // collapses to a path that no longer starts with the base directory;
        // confine() then rejects it.
        assert_eq!(norm("base/../../etc/passwd"), "etc/passwd");
    }

    #[test]
    fn preserves_absolute_root() {
        assert_eq!(norm("/srv/./config/app.yaml"), "/srv/config/app.yaml");
    }

    /// A file that is only a directive renders from the tree as that directive,
    /// with its own header, when there is no cached source to replay: the
    /// content behind it renders into the file that holds it.
    #[test]
    fn include_chain_renders_each_file_from_the_tree() {
        use super::{IncludeResolver, ResolveTags};
        use crate::roundtrip::emit::collect_include_changes;
        use std::fs;

        let dir = std::env::temp_dir().join(format!("yamlrocks-chain-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("mid.yaml"), "%YAML 1.2\n---\n!include leaf.yaml\n").unwrap();
        fs::write(dir.join("leaf.yaml"), "x: 1\n").unwrap();

        let tags = ResolveTags {
            includes: true,
            secrets: false,
            env_var: false,
        };
        let mut resolver = IncludeResolver::new(&dir, tags);
        let nodes = resolver.load_str("a: !include mid.yaml\n", None).unwrap();
        let (file_map, _) = resolver.into_parts();

        let written: Vec<(String, String)> = collect_include_changes(&nodes, &[])
            .unwrap()
            .into_iter()
            .map(|(file_id, written)| {
                let path = &file_map[file_id as usize];
                let name = path.file_name().unwrap().to_string_lossy().into_owned();
                (name, String::from_utf8(written.unwrap().bytes).unwrap())
            })
            .collect();
        fs::remove_dir_all(&dir).ok();

        assert_eq!(
            written,
            [
                (
                    "mid.yaml".to_owned(),
                    "%YAML 1.2\n---\n!include leaf.yaml\n".to_owned()
                ),
                ("leaf.yaml".to_owned(), "x: 1\n".to_owned()),
            ]
        );
    }
}
