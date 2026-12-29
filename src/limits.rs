//! The hard limits on what one call may read, expand or write.
//!
//! Every cap that untrusted input can run into lives here, so the numbers can
//! be read and weighed against each other in one place. The modules that
//! enforce them own the check and its error message.
//!
//! Limits that are part of how a scalar resolves, rather than a guard on size,
//! stay with the resolver (see `resolver::bigint`).

// -- Nesting --

/// Maximum nesting depth of a document, a level per collection. Bounds
/// recursion so pathological input such as `[[[[...` is refused with an error
/// instead of overflowing the stack. The scanner holds flow collections to it
/// as it opens them, the parser every collection.
pub(crate) const MAX_DEPTH: usize = 1000;

/// Maximum nesting depth of a Python object that is written: serialized by
/// `dumps()`, lowered from a `represent` tree, or assigned into a round-trip
/// document. A deeply nested or cyclic (self-referential) object would
/// otherwise recurse without bound; past this depth the call raises instead.
/// The same number as [`MAX_DEPTH`], so what is written can be read back.
pub(crate) const MAX_OBJECT_DEPTH: u32 = MAX_DEPTH as u32;

// -- Keys --

/// The longest an implicit mapping key may be, in characters (YAML 1.2.2,
/// sections 7.4.2 and 8.2.2). Like libyaml, the count runs from the key's
/// first character, a property in front of it included, up to the `:` value
/// indicator, so blanks between the key and the `:` count too. An explicit
/// `? key` has no limit.
pub(crate) const MAX_IMPLICIT_KEY_CHARS: usize = 1024;

// -- Alias expansion --

/// Maximum number of value nodes a single document may expand to. Bounds alias
/// expansion ("billion laughs") so untrusted input cannot exhaust memory. Ten
/// million nodes is far more than any real document yet caps memory at a few
/// hundred megabytes. The composer holds a document it reads as data to the
/// same budget (see `roundtrip::data_rules`).
///
/// A file included more than once repeats its nodes the same way, so every
/// expansion of it after the first is charged to this budget as well (see
/// `include::repeats`), and so is every use of a secret after its first.
/// Unlike an alias, such a repeat is built in full, so a load that uses up
/// the budget this way holds a few gigabytes.
pub(crate) const MAX_NODES: usize = 10_000_000;

/// Total nodes a copy that expands aliases may hold: a detached alias, or a
/// secret of `secrets.yaml`. Such a copy is written out node by node, and a
/// round-trip `YamlNode` is much heavier than a `Value`, so this sits below
/// the fast path's [`MAX_NODES`]. Set far above any real round-trip document
/// (config-sized, not bulk data). A copy past it is refused, never cut short.
///
/// Reads are held to the fast path's [`MAX_NODES`] instead. They convert each
/// definition once and share the object, so memory is no concern there, but
/// the data they hand out expands to what the aliases repeat, and every
/// encoder writes it out in full. So a read charges each alias the way the
/// decoder does (see `AnchorMap::charge_alias`), and what it does copy
/// (merges, collection keys) as well (see `AnchorMap::spend_on_copies`).
pub(crate) const MAX_ALIAS_NODES: usize = 1_000_000;

// -- Includes --

/// Maximum depth of a chain of (acyclic) `!include`/`!include_dir_*` directives.
/// Cycle detection already rejects self-referential chains; this bounds a long
/// linear chain of distinct files so it cannot exhaust the stack or memory.
pub(crate) const MAX_INCLUDE_DEPTH: usize = 50;

/// Maximum number of file expansions a single load may perform across all
/// `!include`/`!include_dir_*` directives. Depth and cycle detection only bound a
/// single path through the include graph; neither stops a *diamond* lattice from
/// re-expanding a shared subtree once per route to it. A handful of tiny files
/// that each include the *next one twice* (`a.yaml`: `x: !include b.yaml` and
/// `y: !include b.yaml`; `b.yaml` likewise includes `c.yaml` twice; and so on)
/// then expand the deepest file `2^depth` times, a billion-laughs amplification
/// that depth alone cannot catch. This total-work budget caps the whole expansion
/// regardless of shape; 10,000 is far above any real configuration (the real-world
/// corpus expands a few hundred) yet trips the doubling attack in well under a
/// second. What the files that are read again hold is charged to [`MAX_NODES`].
pub(crate) const MAX_INCLUDE_EXPANSIONS: usize = 10_000;

/// Maximum number of directory entries a single load may look at across all
/// `!include_dir_*` directives, whatever they are: files of any kind and
/// subdirectories. Listing a directory costs time per entry, also for the
/// entries that are not YAML and are never read, and symlinks can lead a
/// recursive walk through one large directory many times. A million is far
/// above a configuration tree with a few big asset directories in it, and is
/// listed in seconds.
pub(crate) const MAX_INCLUDE_DIR_ENTRIES: usize = 1_000_000;

// -- Schema references --

/// Maximum chain of `$ref` follows before validation gives up, fast-failing a
/// straight cyclic reference (`#/$defs/a` whose schema is `{"$ref": "#/$defs/a"}`).
/// Counts only consecutive `$ref` hops at one node; descending into a child node
/// resets it, so a legitimately deep document with many refs is not truncated.
pub(crate) const MAX_REF_DEPTH: usize = 128;

/// Total `$ref` follows allowed across the whole validation, shared through the
/// walk. The per-chain [`MAX_REF_DEPTH`] cannot catch a *branching* cycle (a
/// `$ref` reached twice from one node through `allOf`, which doubles the work at
/// every level for `2^depth` total calls); this budget does. Set far above any
/// real schema.
pub(crate) const MAX_REF_FOLLOWS: usize = 100_000;
