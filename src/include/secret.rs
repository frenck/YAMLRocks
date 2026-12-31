//! Resolution of the `!secret` tag (`OPT_SECRETS`).
//!
//! `!secret NAME` reads a value from a `secrets.yaml` file, searching from the
//! requesting file's directory up to (and including) the configured base
//! directory. This is a configuration convention shared by tools such as Home
//! Assistant and ESPHome, not specific to any one of them; the exact resolution
//! behavior matches home-assistant-libs/annotatedyaml, the de facto reference.

use std::cell::RefCell;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::decode::LoadWarning;
use crate::display::shown;
use crate::fallible::OutOfMemory;
use crate::limits::MAX_ALIAS_NODES;
use crate::roundtrip::anchors::{expand_aliases, AnchorIndex};
use crate::roundtrip::ast::{
    IncludeSource, Included, SecretOrigin, SecretsText, YamlNode, YamlNodeKind,
};
use crate::roundtrip::composer::compose_with_file_id;
use crate::scanner::{invalid_utf8_error, ScanErrorKind, Span};

use super::{
    directive_comments, directive_tag, read_inside, scalar_text, target_style, IncludeError,
    IncludeErrorKind, IncludeResolver, Inclusion, ReadError,
};

impl IncludeResolver {
    /// Resolve `!secret NAME` by searching `secrets.yaml` from the requesting
    /// file's directory up to (and including) the base directory.
    pub(super) fn resolve_secret(
        &mut self,
        node: &YamlNode,
        stack: &[Inclusion],
    ) -> Result<YamlNode, IncludeError> {
        let name = scalar_text(node).unwrap_or_default();
        let requester = self.source_file(node.span);

        // Climb from the requesting file's directory up to the base directory, in
        // canonical space. The requester path and the base can live in different
        // path spaces (a relative or symlinked base, a relative root path,
        // against canonicalized include paths), so the boundary is compared
        // canonical-against-canonical, never against the base as given.
        // Canonicalize the requesting file itself to resolve a relative path to
        // an absolute directory; an in-memory root (no file on disk) starts the
        // climb at the base directory. Without a base there is nothing to climb
        // and no `secrets.yaml` is read: the secret is undefined.
        if let Some(canonical_base) = self.canonical_base().map(Path::to_path_buf) {
            let start = requester
                .as_ref()
                .and_then(|file| dunce::canonicalize(file).ok())
                .and_then(|file| file.parent().map(Path::to_path_buf))
                .unwrap_or_else(|| canonical_base.clone());
            let mut dir = Some(start);
            while let Some(current) = dir {
                // Stop once we climb above the config directory.
                if !current.starts_with(&canonical_base) {
                    break;
                }
                let secrets_path = current.join("secrets.yaml");
                self.ensure_secrets_loaded(&secrets_path)?;
                let found = self
                    .secrets_cache
                    .get_mut(&secrets_path)
                    .and_then(|file| file.secret(&name, &secrets_path));
                if let Some(value) = found {
                    let (mut resolved, origin) = value?;

                    // A secret used again repeats its value, as an alias does.
                    let read_from = self
                        .secrets_cache
                        .get(&secrets_path)
                        .and_then(|file| file.read_from.clone())
                        .unwrap_or_else(|| secrets_path.clone());
                    self.charge_secret(read_from, &origin, &resolved, node.span, stack)?;

                    // The value stands where its directive is, and that position
                    // is what tells it apart from another item of its sequence:
                    // two directives to one aliased secret share its expanded
                    // copy, serial included.
                    resolved.take_position_of(node);
                    resolved.set_serial(0);
                    renew_item_identities(&mut resolved);
                    resolved.set_source(Some(Box::new(IncludeSource {
                        copy_id: 0,
                        tag: directive_tag(node, "!secret"),
                        target: name.into_boxed_str(),
                        target_style: target_style(node),
                        target_file_id: None,
                        included: Some(Box::new(Included::Secret(origin))),
                        comments: directive_comments(node),
                    })));
                    return Ok(resolved);
                }
                if current == canonical_base {
                    break;
                }
                dir = current.parent().map(Path::to_path_buf);
            }
        }

        // The secret was not found in any `secrets.yaml`. By default this is a
        // hard error (never boot with a hole where a secret belongs). When the
        // caller opted in, collect the miss and resolve to null instead, so every
        // undefined secret is reported in one pass rather than one-per-rerun. Note
        // this downgrades only "name not defined": structural `secrets.yaml`
        // faults already returned via `?` above and still raise.
        if self.collect_missing_secrets {
            self.missing_secrets.push(super::MissingReference {
                name: name.clone(),
                file: requester,
                span: node.span,
            });
            // The null stands for the directive, which a rebuild of the file
            // writes again: the secret can be there on the next load.
            let mut missing = YamlNode::new(YamlNodeKind::Null, node.span);
            missing.take_position_of(node);
            missing.set_source(Some(Box::new(IncludeSource {
                copy_id: 0,
                tag: directive_tag(node, "!secret"),
                target: name.into_boxed_str(),
                target_style: target_style(node),
                target_file_id: None,
                included: None,
                comments: directive_comments(node),
            })));
            return Ok(missing);
        }

        let message = format!(
            "secret '{}' is not defined in any secrets.yaml",
            shown(&name)
        );
        Err(self.error_at(IncludeErrorKind::SecretNotFound, message, node.span, stack))
    }

    /// Load and cache a `secrets.yaml` file (see [`SecretsFile`]). A missing
    /// file caches an empty one (so the search can continue upward).
    fn ensure_secrets_loaded(&mut self, path: &Path) -> Result<(), IncludeError> {
        if self.secrets_cache.contains_key(path) {
            return Ok(());
        }
        let mut names = HashMap::new();
        let mut roots = Vec::new();
        let mut file = None;
        let mut read_from = None;
        // Only read a secrets.yaml that canonicalizes inside the base tree. A
        // missing file is absent, so the upward search continues. A path that
        // is there and does not resolve, like a symlink to itself, is not
        // absent, and neither is one that leads out of the base: see below for
        // why those are errors. Nothing outside the config is ever read.
        let canonical = match dunce::canonicalize(path) {
            Ok(canonical) => Some(canonical),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => return Err(secrets_unreadable(path, &error)),
        };
        let confined = match canonical.zip(self.canonical_base()) {
            Some((file, base)) if !file.starts_with(base) => {
                return Err(secrets_outside_the_base(path));
            }
            confined => confined,
        };
        if let Some((canonical, base)) = confined {
            // A file that is there and cannot be read is another matter, as is
            // one that turns out to be outside once it is open. Taking either
            // for absent would hand out the value a `secrets.yaml` further up
            // gives the name, in place of this one's, without a word. That is
            // an error. Only a file that is gone by now is absent.
            let content = match read_inside(&canonical, base) {
                Ok(content) => Some(content),
                Err(ReadError::Outside) => return Err(secrets_outside_the_base(path)),
                Err(ReadError::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => None,
                Err(ReadError::Io(error)) => return Err(secrets_unreadable(path, &error)),
                Err(ReadError::NotUtf8(error)) => {
                    let file_id = self.register_file(path.to_path_buf(), None);
                    let invalid = invalid_utf8_error(&error, file_id);
                    return Err(invalid_secrets(
                        path,
                        format!("invalid secrets.yaml: {}", invalid.message),
                        invalid.span,
                    ));
                }
            };
            if let Some(content) = content {
                read_from = Some(canonical.clone());
                let file_id = self.register_file(path.to_path_buf(), Some(content.clone()));
                let nodes =
                    compose_with_file_id(&content, file_id, self.parse_options).map_err(|e| {
                        if e.kind == ScanErrorKind::OutOfMemory {
                            return OutOfMemory.into();
                        }
                        invalid_secrets(
                            path,
                            format!("invalid secrets.yaml: {}", e.message),
                            e.span,
                        )
                    })?;
                match nodes.first().map(|root| (&root.kind, root.span)) {
                    // An empty secrets.yaml (no document) is an empty secrets set.
                    None | Some((YamlNodeKind::Null, _)) => {}
                    Some((YamlNodeKind::Mapping(pairs), _)) => {
                        for (index, (key, val)) in pairs.iter().enumerate() {
                            // `secrets.yaml` is plain data: a `!secret` nested
                            // inside it is rejected at load time, not honored, so
                            // secrets cannot reference other secrets.
                            if let Some(secret) = first_secret_tag(val) {
                                return Err(invalid_secrets(
                                    path,
                                    "secrets not supported in a secrets.yaml file",
                                    secret.span,
                                ));
                            }
                            if let Some(key_name) = scalar_text(key) {
                                // `logger` is reserved (it controls the secret
                                // logger's level), so it is never a usable secret.
                                // Its only valid value is `debug`; anything else
                                // is a non-fatal misconfiguration worth surfacing.
                                if key_name == "logger" {
                                    let value = scalar_text(val).unwrap_or_default();
                                    if !value.eq_ignore_ascii_case("debug") {
                                        self.warn(LoadWarning::secrets_logger(val.span));
                                    }
                                } else {
                                    names.insert(key_name, index);
                                }
                            }
                        }
                    }
                    // A non-mapping secrets.yaml (e.g. a list) is a configuration
                    // error, not an empty secrets set.
                    Some((_, root)) => {
                        return Err(invalid_secrets(
                            path,
                            "secrets.yaml does not contain a dictionary",
                            root,
                        ));
                    }
                }
                file = Some(Arc::new(SecretsText {
                    file_id,
                    text: content,
                    options: self.parse_options,
                    directives: nodes
                        .first()
                        .map(YamlNode::directives)
                        .unwrap_or(&[])
                        .into(),
                }));
                roots = nodes;
            }
        }
        self.secrets_cache.insert(
            path.to_path_buf(),
            SecretsFile {
                file,
                read_from,
                roots,
                names,
                ..SecretsFile::default()
            },
        );
        Ok(())
    }
}

/// Whether a `!secret` that was found in the `secrets.yaml` at `secrets`, by a
/// lookup from the directory `from`, is found there from the directory `to` as
/// well. Both directories are canonical, as those of the lookup are.
///
/// That is certain only for a `to` the first lookup climbed past: it went
/// through every directory from there up to the secret, and none of them gave
/// the name another value. Whether one does on another way up is unknown, so
/// that is no.
pub fn finds_same_secret(secrets: &Path, from: &Path, to: &Path) -> bool {
    let found_in = secrets.parent();
    from.starts_with(to) && found_in.is_some_and(|found_in| to.starts_with(found_in))
}

/// A loaded `secrets.yaml`: its document, and where each secret is in it.
#[derive(Default)]
pub(super) struct SecretsFile {
    /// The text of the file, for write-back. `None` when there is no file.
    file: Option<Arc<SecretsText>>,
    /// The file that was read, links in its path followed. Several
    /// `secrets.yaml` can be links to one file, and its secrets are then the
    /// same secrets. `None` when there is no file.
    read_from: Option<PathBuf>,
    /// The file's documents, kept as composed, so a secret that is an alias
    /// (`two: *pw`) resolves against the anchors of the file.
    roots: Vec<YamlNode>,
    /// Each secret's position among the entries of the root mapping. A name
    /// written twice is its last entry.
    names: HashMap<String, usize>,
    /// What the aliases of the file refer to, found the first time a secret
    /// that holds one is asked for.
    aliases: Option<AliasTargets>,
    /// Each secret that holds an alias, by its position, once asked for:
    /// its expansion, or `None` when that runs past the budget.
    expanded: HashMap<usize, Option<YamlNode>>,
}

impl SecretsFile {
    /// The secret `name` of this file at `path` and where in the file it is,
    /// or `None` when the file does not define it.
    ///
    /// A secret is handed out on its own, away from the anchors it names, so
    /// its aliases are expanded when it is first asked for, against a budget
    /// of its own. A secret past that budget raises the alias bomb error, and
    /// one that is never asked for costs nothing: it cannot keep the others
    /// from being read. The file's aliases are resolved once, however many
    /// secrets are asked for, and each secret is expanded once, however often.
    fn secret(
        &mut self,
        name: &str,
        path: &Path,
    ) -> Option<Result<(YamlNode, SecretOrigin), IncludeError>> {
        let index = *self.names.get(name)?;
        let root = self.roots.first()?;
        let YamlNodeKind::Mapping(pairs) = &root.kind else {
            return None;
        };
        let value = &pairs.get(index)?.1;
        let origin = SecretOrigin {
            file: Arc::clone(self.file.as_ref()?),
            entry: index,
            has_alias: contains_alias(value),
        };
        if !origin.has_alias {
            return Some(Ok((value.clone(), origin)));
        }

        let expanded = self.expanded.entry(index).or_insert_with(|| {
            self.aliases
                .get_or_insert_with(|| AliasTargets::of(root))
                .expand(root, value)
        });
        let expanded = expanded.clone().map(|value| (value, origin));
        Some(expanded.ok_or_else(|| alias_bomb(path, value.span)))
    }
}

/// The definition each alias of a secrets document refers to. The file owns
/// its nodes and cannot also hold references into them, so a definition is
/// found by the steps that lead to it from the root: a step is a child
/// position (entry `i` of a mapping is `2i` for its key and `2i + 1` for its
/// value, item `i` of a sequence is `i`) and the step before it. Steps
/// shared by definitions are stored once, so this takes space linear in the
/// document, however deep its anchors sit.
#[derive(Default)]
struct AliasTargets {
    /// Each step on the way to an anchored node: the step before it (`None`
    /// at the root) and the child position it takes.
    steps: Vec<(Option<usize>, usize)>,
    /// Each alias, by address, to the last step to its definition (`None`
    /// for the root itself).
    of_alias: HashMap<*const YamlNode, Option<usize>>,
}

/// The walk behind [`AliasTargets::of`].
struct TargetWalk<'i, 'a> {
    index: &'i AnchorIndex<'a>,
    targets: AliasTargets,
    /// Each anchored node seen so far, by address, to its last step.
    definitions: HashMap<*const YamlNode, Option<usize>>,
    /// The child positions from the root to the node being visited, each
    /// with its step once one is stored.
    path: Vec<(usize, Option<usize>)>,
    /// How many positions at the start of `path` have their step stored: a
    /// step is stored with every step before it.
    stored: usize,
}

impl AliasTargets {
    /// Resolve every alias of the document `root`.
    fn of(root: &YamlNode) -> Self {
        let index = AnchorIndex::build(std::slice::from_ref(root));
        let mut walk = TargetWalk {
            index: &index,
            targets: AliasTargets::default(),
            definitions: HashMap::new(),
            path: Vec::new(),
            stored: 0,
        };
        walk.visit(root);
        walk.targets
    }

    /// `value`, a node of the document `root`, with its aliases expanded
    /// against a budget of its own, or `None` past it.
    fn expand(&self, root: &YamlNode, value: &YamlNode) -> Option<YamlNode> {
        // Each definition is looked up by its steps once per expansion, not
        // once per alias hop.
        let found: RefCell<HashMap<Option<usize>, Option<&YamlNode>>> = RefCell::default();
        let target = |alias: &YamlNode| {
            let last = *self.of_alias.get(&std::ptr::from_ref(alias))?;
            *found
                .borrow_mut()
                .entry(last)
                .or_insert_with(|| self.node_at(root, last))
        };
        expand_aliases(value, &target, &mut { MAX_ALIAS_NODES })
    }

    /// The node under `root` that the steps ending at `last` lead to.
    fn node_at<'r>(&self, root: &'r YamlNode, last: Option<usize>) -> Option<&'r YamlNode> {
        let mut positions = Vec::new();
        let mut step = last;
        while let Some(at) = step {
            let (before, position) = self.steps[at];
            positions.push(position);
            step = before;
        }

        positions
            .iter()
            .rev()
            .try_fold(root, |node, &position| match &node.kind {
                YamlNodeKind::Mapping(pairs) => {
                    let (key, value) = pairs.get(position / 2)?;
                    Some(if position % 2 == 0 { key } else { value })
                }
                YamlNodeKind::Sequence(items) => items.get(position),
                _ => None,
            })
    }
}

impl TargetWalk<'_, '_> {
    /// Record the anchors and aliases at and under `node`. An alias refers
    /// to a definition before it, which the walk, in document order, has
    /// already recorded.
    fn visit(&mut self, node: &YamlNode) {
        // A secrets file nests as deep as its author wrote it. See
        // [`crate::stack`].
        crate::stack::guard(|| {
            if node.anchor().is_some() {
                let last = self.store_path();
                self.definitions.insert(std::ptr::from_ref(node), last);
            }
            if let Some(&last) = self
                .index
                .target(node)
                .and_then(|target| self.definitions.get(&std::ptr::from_ref(target)))
            {
                self.targets.of_alias.insert(std::ptr::from_ref(node), last);
            }

            let children: Vec<&YamlNode> = match &node.kind {
                YamlNodeKind::Mapping(pairs) => {
                    pairs.iter().flat_map(|(key, value)| [key, value]).collect()
                }
                YamlNodeKind::Sequence(items) => items.iter().collect(),
                _ => Vec::new(),
            };
            for (position, child) in children.into_iter().enumerate() {
                self.path.push((position, None));
                self.visit(child);
                self.path.pop();
                self.stored = self.stored.min(self.path.len());
            }
        });
    }

    /// Store the steps to the node being visited that are not stored yet,
    /// and return its last one. Each position on the path is stored at most
    /// once while it is on the path, so storing takes time and space linear
    /// in the document.
    fn store_path(&mut self) -> Option<usize> {
        for at in self.stored..self.path.len() {
            let before = at.checked_sub(1).and_then(|parent| self.path[parent].1);
            self.path[at].1 = Some(self.targets.steps.len());
            self.targets.steps.push((before, self.path[at].0));
        }
        self.stored = self.path.len();
        self.path.last().and_then(|(_, step)| *step)
    }
}

/// Give each item of `value`, a secret that reads as a sequence, and each key
/// of one that reads as a mapping, an identity of its own.
///
/// Every use of a secret is a copy of the same nodes, at the same positions in
/// the secrets file. A directory include that merges lists puts the items of
/// two such copies side by side, and one that merges mappings their keys, where
/// only a serial tells them apart (see [`YamlNode::item_id`] and
/// [`YamlNode::origin`]). Write-back takes these serials off again (see
/// [`SecretUse::in_place_of`](crate::roundtrip::emit::SecretUse::in_place_of)).
fn renew_item_identities(value: &mut YamlNode) {
    match &mut value.kind {
        YamlNodeKind::Sequence(items) => {
            *items = std::mem::take(items)
                .into_iter()
                .map(YamlNode::with_fresh_serial)
                .collect();
        }
        YamlNodeKind::Mapping(pairs) => {
            *pairs = std::mem::take(pairs)
                .into_iter()
                .map(|(key, value)| (key.with_fresh_serial(), value))
                .collect();
        }
        _ => {}
    }
}

/// The error for a `secrets.yaml` at `path` that leads out of the base,
/// whether its path already does or only the file that was opened.
fn secrets_outside_the_base(path: &Path) -> IncludeError {
    IncludeError {
        kind: IncludeErrorKind::Confinement,
        message: "'secrets.yaml' resolves outside the configured include directory".into(),
        path: Some(path.to_path_buf()),
        include_stack: Vec::new(),
        span: None,
    }
}

/// The error for a `secrets.yaml` at `path` that exists and cannot be read.
fn secrets_unreadable(path: &Path, error: &std::io::Error) -> IncludeError {
    IncludeError {
        kind: IncludeErrorKind::NotFound,
        message: format!("cannot read 'secrets.yaml': {error}"),
        path: Some(path.to_path_buf()),
        include_stack: Vec::new(),
        span: None,
    }
}

/// The error for a `secrets.yaml` at `path` that is no valid set of secrets,
/// because of what it holds at `span`.
fn invalid_secrets(path: &Path, message: impl Into<String>, span: Span) -> IncludeError {
    IncludeError {
        kind: IncludeErrorKind::Invalid,
        message: message.into(),
        path: Some(path.to_path_buf()),
        include_stack: Vec::new(),
        span: Some(span),
    }
}

/// The error for a secret of the `secrets.yaml` at `path` whose aliases
/// expand past the budget, at the secret's `span`: the alias bomb error a
/// root document raises, pointing into the secrets file.
fn alias_bomb(path: &Path, span: Span) -> IncludeError {
    IncludeError {
        kind: IncludeErrorKind::Parse,
        message: crate::decode::too_many_nodes(span).message,
        path: Some(path.to_path_buf()),
        include_stack: Vec::new(),
        span: Some(span),
    }
}

/// The first node with a `!secret` tag, `node` itself or one nested within it.
/// Used to reject a `!secret` appearing inside a `secrets.yaml` file, where
/// secrets are plain data and must not reference one another.
fn first_secret_tag(node: &YamlNode) -> Option<&YamlNode> {
    if node.resolved_tag() == Some("!secret") {
        return Some(node);
    }
    // Grow the native stack on demand: a secrets file nests as deep as its
    // author wrote it. See [`crate::stack`].
    match &node.kind {
        YamlNodeKind::Mapping(pairs) => crate::stack::guard(|| {
            pairs
                .iter()
                .find_map(|(k, v)| first_secret_tag(k).or_else(|| first_secret_tag(v)))
        }),
        YamlNodeKind::Sequence(items) => {
            crate::stack::guard(|| items.iter().find_map(first_secret_tag))
        }
        _ => None,
    }
}

/// Whether `node` is or holds an alias.
fn contains_alias(node: &YamlNode) -> bool {
    // Grow the native stack on demand, as in `first_secret_tag`.
    match &node.kind {
        YamlNodeKind::Alias(_) => true,
        YamlNodeKind::Mapping(pairs) => crate::stack::guard(|| {
            pairs
                .iter()
                .any(|(key, value)| contains_alias(key) || contains_alias(value))
        }),
        YamlNodeKind::Sequence(items) => crate::stack::guard(|| items.iter().any(contains_alias)),
        _ => false,
    }
}
