//! Resolution of the `!secret` tag (`OPT_SECRETS`).
//!
//! `!secret NAME` reads a value from a `secrets.yaml` file, searching from the
//! requesting file's directory up to (and including) the configured base
//! directory. This is a configuration convention shared by tools such as Home
//! Assistant and ESPHome, not specific to any one of them; the exact resolution
//! behavior matches home-assistant-libs/annotatedyaml, the de facto reference.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use crate::roundtrip::anchors::{expand_aliases, AnchorIndex, MAX_ALIAS_NODES};
use crate::roundtrip::ast::{IncludeSource, YamlNode, YamlNodeKind};
use crate::roundtrip::composer::compose_with_file_id;
use crate::scanner::Span;

use super::{
    directive_comments, directive_tag, scalar_text, target_style, IncludeError, IncludeErrorKind,
    IncludeResolver,
};

impl IncludeResolver {
    /// Resolve `!secret NAME` by searching `secrets.yaml` from the requesting
    /// file's directory up to (and including) the base directory.
    pub(super) fn resolve_secret(
        &mut self,
        node: &YamlNode,
        stack: &[(PathBuf, u32)],
    ) -> Result<YamlNode, IncludeError> {
        let name = scalar_text(node).unwrap_or_default();
        let requester = self.resolve_path_from_span(node.span);

        // Climb from the requesting file's directory up to the base directory, in
        // canonical space. The requester path and `base_dir` can live in different
        // path spaces (a relative or symlinked `base_dir`, a relative root path,
        // against canonicalized include paths), so the boundary is compared
        // canonical-against-canonical via `canonical_base`, never the raw
        // `base_dir`. Canonicalize the requesting file itself to resolve a
        // relative path to an absolute directory; an in-memory root (no file on
        // disk) starts the climb at the base directory.
        let start = dunce::canonicalize(&requester)
            .ok()
            .and_then(|file| file.parent().map(Path::to_path_buf))
            .unwrap_or_else(|| self.canonical_base.clone());
        let mut dir = Some(start);
        while let Some(current) = dir {
            // Stop once we climb above the config directory.
            if !current.starts_with(&self.canonical_base) {
                break;
            }
            let secrets_path = current.join("secrets.yaml");
            self.ensure_secrets_loaded(&secrets_path)?;
            let found = self
                .secrets_cache
                .get(&secrets_path)
                .and_then(|file| file.secret(&name, &secrets_path));
            if let Some(value) = found {
                let mut resolved = value?;
                resolved.span = node.span;
                resolved.source = Some(IncludeSource {
                    tag: directive_tag(node, "!secret"),
                    target: name.into_boxed_str(),
                    target_style: target_style(node),
                    target_file_id: None,
                    included: None,
                    comments: directive_comments(node),
                });
                return Ok(resolved);
            }
            if current == self.canonical_base {
                break;
            }
            dir = current.parent().map(Path::to_path_buf);
        }

        // The secret was not found in any `secrets.yaml`. By default this is a
        // hard error (never boot with a hole where a secret belongs). When the
        // caller opted in, collect the miss and resolve to null instead, so every
        // undefined secret is reported in one pass rather than one-per-rerun. Note
        // this downgrades only "name not defined": structural `secrets.yaml`
        // faults already returned via `?` above and still raise.
        if self.collect_missing_secrets {
            self.missing_secrets.push(super::MissingReference {
                name,
                file: requester,
                line: node.span.line,
            });
            return Ok(YamlNode::new(YamlNodeKind::Null, node.span));
        }

        Err(IncludeError {
            kind: IncludeErrorKind::SecretNotFound,
            message: format!("secret '{name}' is not defined in any secrets.yaml"),
            path: requester,
            include_stack: stack.to_vec(),
            span: Some(node.span),
        })
    }

    /// Load and cache a `secrets.yaml` file (see [`SecretsFile`]). A missing
    /// file caches an empty one (so the search can continue upward).
    fn ensure_secrets_loaded(&mut self, path: &Path) -> Result<(), IncludeError> {
        if self.secrets_cache.contains_key(path) {
            return Ok(());
        }
        let mut names = HashMap::new();
        let mut roots = Vec::new();
        // Only read a secrets.yaml that canonicalizes inside the base tree. A
        // symlink escaping the base (or a missing file) is treated as absent, so
        // the upward search continues without ever reading outside the config.
        // Read the canonical path, not the original: validating one inode and
        // then opening another (the symlink) would reintroduce a TOCTOU window.
        let canonical = dunce::canonicalize(path)
            .ok()
            .filter(|c| c.starts_with(&self.canonical_base));
        if let Some(canonical) = canonical {
            if let Ok(content) = std::fs::read_to_string(&canonical) {
                let file_id = self.register_file(path.to_path_buf(), Some(content.clone()));
                let nodes =
                    compose_with_file_id(&content, file_id, self.parse_options).map_err(|e| {
                        IncludeError {
                            kind: IncludeErrorKind::Invalid,
                            message: format!("invalid secrets.yaml: {}", e.message),
                            path: path.to_path_buf(),
                            include_stack: Vec::new(),
                            span: None,
                        }
                    })?;
                match nodes.first().map(|n| &n.kind) {
                    // An empty secrets.yaml (no document) is an empty secrets set.
                    None | Some(YamlNodeKind::Null) => {}
                    Some(YamlNodeKind::Mapping(pairs)) => {
                        for (index, (key, val)) in pairs.iter().enumerate() {
                            // `secrets.yaml` is plain data: a `!secret` nested
                            // inside it is rejected at load time, not honored, so
                            // secrets cannot reference other secrets.
                            if contains_secret_tag(val) {
                                return Err(IncludeError {
                                    kind: IncludeErrorKind::Invalid,
                                    message: "secrets not supported in a secrets.yaml file".into(),
                                    path: path.to_path_buf(),
                                    include_stack: Vec::new(),
                                    span: None,
                                });
                            }
                            if let Some(key_name) = scalar_text(key) {
                                // `logger` is reserved (it controls the secret
                                // logger's level), so it is never a usable secret.
                                // Its only valid value is `debug`; anything else
                                // is a non-fatal misconfiguration worth surfacing.
                                // The offending value is deliberately not echoed:
                                // it is content from `secrets.yaml`, and the warning
                                // goes to logs, which may be less protected than the
                                // secrets file itself.
                                if key_name == "logger" {
                                    let value = scalar_text(val).unwrap_or_default();
                                    if !value.eq_ignore_ascii_case("debug") {
                                        self.warn(
                                            "secrets.yaml: 'logger: debug' expected, but a \
                                             different value was found"
                                                .to_owned(),
                                        );
                                    }
                                } else {
                                    names.insert(key_name, index);
                                }
                            }
                        }
                    }
                    // A non-mapping secrets.yaml (e.g. a list) is a configuration
                    // error, not an empty secrets set.
                    Some(_) => {
                        return Err(IncludeError {
                            kind: IncludeErrorKind::Invalid,
                            message: "secrets.yaml does not contain a dictionary".into(),
                            path: path.to_path_buf(),
                            include_stack: Vec::new(),
                            span: None,
                        });
                    }
                }
                roots = nodes;
            }
        }
        self.secrets_cache
            .insert(path.to_path_buf(), SecretsFile { roots, names });
        Ok(())
    }
}

/// A loaded `secrets.yaml`: its document, and where each secret is in it.
#[derive(Default)]
pub(super) struct SecretsFile {
    /// The file's documents, kept as composed, so a secret that is an alias
    /// (`two: *pw`) resolves against the anchors of the file.
    roots: Vec<YamlNode>,
    /// Each secret's position among the entries of the root mapping. A name
    /// written twice is its last entry.
    names: HashMap<String, usize>,
}

impl SecretsFile {
    /// The secret `name` of this file at `path`, or `None` when the file
    /// does not define it.
    ///
    /// A secret is handed out on its own, away from the anchors it names, so
    /// its aliases are expanded when it is asked for, against a budget of its
    /// own. A secret past that budget raises the alias bomb error, and one
    /// that is never asked for costs nothing: it cannot keep the others from
    /// being read.
    fn secret(&self, name: &str, path: &Path) -> Option<Result<YamlNode, IncludeError>> {
        let index = *self.names.get(name)?;
        let YamlNodeKind::Mapping(pairs) = &self.roots.first()?.kind else {
            return None;
        };
        let value = &pairs.get(index)?.1;
        if !contains_alias(value) {
            return Some(Ok(value.clone()));
        }

        let anchors = AnchorIndex::build(&self.roots);
        let mut nodes_left = MAX_ALIAS_NODES;
        Some(
            expand_aliases(value, &anchors, &mut nodes_left)
                .ok_or_else(|| alias_bomb(path, value.span)),
        )
    }
}

/// The error for a secret of the `secrets.yaml` at `path` whose aliases
/// expand past the budget, at the secret's `span`: the alias bomb error a
/// root document raises, pointing into the secrets file.
fn alias_bomb(path: &Path, span: Span) -> IncludeError {
    IncludeError {
        kind: IncludeErrorKind::Parse,
        message: crate::decode::too_many_nodes(span).message,
        path: path.to_path_buf(),
        include_stack: Vec::new(),
        span: Some(span),
    }
}

/// Whether `node` (or anything nested within it) carries a `!secret` tag. Used
/// to reject a `!secret` appearing inside a `secrets.yaml` file, where secrets
/// are plain data and must not reference one another.
fn contains_secret_tag(node: &YamlNode) -> bool {
    if node.resolved_tag() == Some("!secret") {
        return true;
    }
    // Grow the native stack on demand: a secrets file nests as deep as its
    // author wrote it. See [`crate::stack`].
    match &node.kind {
        YamlNodeKind::Mapping(pairs) => crate::stack::guard(|| {
            pairs
                .iter()
                .any(|(k, v)| contains_secret_tag(k) || contains_secret_tag(v))
        }),
        YamlNodeKind::Sequence(items) => {
            crate::stack::guard(|| items.iter().any(contains_secret_tag))
        }
        _ => false,
    }
}

/// Whether `node` is or holds an alias.
fn contains_alias(node: &YamlNode) -> bool {
    // Grow the native stack on demand, as in `contains_secret_tag`.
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
