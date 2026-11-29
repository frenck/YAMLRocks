mod decode;
mod emit_util;
mod encode;
mod ffi;
mod include;
mod parser;
mod resolver;
mod roundtrip;
mod safe_io;
mod scanner;
mod schema;
mod stack;
mod typeref;
mod version;

/// Entry points for fuzz harnesses (see `fuzz/`). Hidden from the public surface
/// and present only so a libFuzzer target can drive the pure-Rust engine without
/// going through the Python layer. Not part of any stable API.
#[doc(hidden)]
pub mod fuzz {
    use crate::decode::decode_with;
    use crate::encode::{encode, EmitOptions, NullStyle};
    use crate::parser::ParseOptions;
    use crate::resolver::Schema;
    use crate::roundtrip::anchors::{build_anchor_map, AnchorMap};
    use crate::roundtrip::ast::{YamlNode, YamlNodeKind};
    use crate::roundtrip::composer::{compose, compose_all, compose_stream_with, ComposedStream};
    use crate::roundtrip::emit::{emit_roundtrip_all_with, emit_stream_with};

    /// Run arbitrary text through the full scanner → parser → composer pipeline.
    /// It must never panic or hang: it returns an AST or a clean parse error.
    pub fn parse(input: &str) {
        let _ = compose(input);
    }

    /// Drive the fast `loads` decode path (events → `Value` tree) under both the
    /// YAML 1.2 and 1.1 schemas, then re-emit each document through the fast
    /// emitter. This covers code distinct from [`parse`]: direct decoding, merge
    /// keys, scalar resolution, and the fast `dumps` emitter, the path most
    /// callers actually hit. The contract is the same, never panic on any input.
    pub fn decode(input: &str) {
        for schema in [Schema::Yaml12, Schema::Yaml11] {
            if let Ok(documents) = decode_with(input, schema, false, false) {
                let options = EmitOptions::default();
                for document in &documents {
                    let _ = encode(document, &options);
                }
            }
        }
    }

    /// Round-trip arbitrary text through compose → emit → re-compose, exercising
    /// the round-trip emitter (the code behind `to_yaml`/`save`) that the other
    /// targets do not reach. The contract is the never-panic/never-hang/never-UB
    /// one, the same as [`parse`] and [`decode`].
    ///
    /// It deliberately does *not* assert that the re-emitted output re-parses.
    /// Re-emitting a *modified* document can, for inputs that never occur in
    /// real YAML (CR line breaks, a bare U+FEFF, a tagged null key following a
    /// null value), produce output the composer rejects. Byte-for-byte fidelity
    /// for realistic documents is enforced instead by the YAML test suite and
    /// the real-world corpus; tightening this into a strict re-parse invariant
    /// is a tracked stretch goal once the emitter handles that exotic tail. The
    /// output is still fed back through the composer so a panic anywhere in that
    /// path is caught.
    pub fn roundtrip(input: &str) {
        let Ok(nodes) = compose(input) else { return };
        let emitted = emit_roundtrip_all_with(&nodes, NullStyle::default());
        if let Ok(text) = std::str::from_utf8(&emitted) {
            let _ = compose(text);
        }
    }

    /// Round-trip differential: re-emitting a round-trip document must never
    /// change its data. The [`roundtrip`] target only proves the emitter does
    /// not crash; this one checks what an edited document's `to_yaml` writes.
    /// For any input both the composer and the fast decoder accept, it forces
    /// the whole stream through the emitter (never the cached source), reloads
    /// the output with the fast decoder, and asserts it holds as many documents
    /// as the input, each with the same data. That is the path every untouched
    /// node takes once anything in its document changes.
    ///
    /// Two more stages mark scalars modified without changing them, as
    /// setting a comment to the one it already has would, and check again. A
    /// modified scalar is rebuilt from its value instead of replayed from its
    /// source, which exercises the emitter's quoting and fallback rules. First
    /// one scalar, picked by a hash of the input so a finding reproduces
    /// exactly, rebuilt between replayed neighbours; then every one.
    pub fn roundtrip_differential(input: &str) {
        let Ok(expected) = decode_with(input, Schema::Yaml12, false, false) else {
            return;
        };
        let Ok(mut stream) = compose_stream_with(input, ParseOptions::default()) else {
            return;
        };

        check_reemit_roundtrip(input, &stream, &expected, "unmodified");

        let mut scalars = 0;
        for root in &mut stream.roots {
            for_each_scalar(root, &mut |_| scalars += 1);
        }
        if scalars == 0 {
            return;
        }

        let pick = (fnv1a(input.as_bytes()) % scalars as u64) as usize;
        let mut index = 0;
        for root in &mut stream.roots {
            for_each_scalar(root, &mut |scalar| {
                if index == pick {
                    scalar.mark_modified();
                }
                index += 1;
            });
        }
        check_reemit_roundtrip(input, &stream, &expected, "one scalar modified");

        for root in &mut stream.roots {
            for_each_scalar(root, &mut YamlNode::mark_modified);
        }
        check_reemit_roundtrip(input, &stream, &expected, "every scalar modified");
    }

    /// Emit `stream` through the round-trip emitter, reload the output with the
    /// fast decoder, and assert it holds `expected`, document by document.
    /// `stage` names the edit in the panic message.
    fn check_reemit_roundtrip(
        input: &str,
        stream: &ComposedStream,
        expected: &[crate::decode::Value<'_>],
        stage: &str,
    ) {
        let emitted = emit_stream_with(stream, NullStyle::default());
        let text = std::str::from_utf8(&emitted).unwrap_or_else(|e| {
            panic!("round-trip re-emit wrote invalid UTF-8\n  stage:    {stage}\n  input:    {input:?}\n  error:    {e}")
        });
        let reloaded = decode_with(text, Schema::Yaml12, false, false).unwrap_or_else(|e| {
            panic!("round-trip re-emit wrote YAML that loads rejects\n  stage:    {stage}\n  input:    {input:?}\n  emitted:  {text:?}\n  error:    {e:?}")
        });
        assert_eq!(
            reloaded.len(),
            expected.len(),
            "round-trip re-emit changed the number of documents\n  stage:    {stage}\n  input:    {input:?}\n  emitted:  {text:?}"
        );
        for (document, (original, reread)) in expected.iter().zip(&reloaded).enumerate() {
            assert!(
                values_equiv(original, reread),
                "round-trip re-emit changed the data of document {document}\n  stage:    {stage}\n  input:    {input:?}\n  emitted:  {text:?}\n  original: {original:?}\n  reloaded: {reread:?}"
            );
        }
    }

    /// Call `visit` on every scalar under `node`, the node itself included, in
    /// document order. Keys are visited too, down into a collection used as
    /// a key: a block scalar key replays its source like any value does.
    fn for_each_scalar(node: &mut YamlNode, visit: &mut impl FnMut(&mut YamlNode)) {
        // The tree is as deep as the input nests, so grow the stack on demand
        // as the emitter's own walks do. See [`crate::stack`].
        crate::stack::guard(|| {
            if matches!(node.kind, YamlNodeKind::Scalar(..)) {
                visit(node);
                return;
            }

            match &mut node.kind {
                YamlNodeKind::Mapping(pairs) => {
                    for (key, value) in pairs {
                        for_each_scalar(key, visit);
                        for_each_scalar(value, visit);
                    }
                }
                YamlNodeKind::Sequence(items) => {
                    for item in items {
                        for_each_scalar(item, visit);
                    }
                }
                YamlNodeKind::Scalar(..) | YamlNodeKind::Alias(_) | YamlNodeKind::Null => {}
            }
        });
    }

    /// The 64-bit FNV-1a hash of `bytes`: a stable, dependency-free way to turn
    /// an input into the same choice on every run.
    fn fnv1a(bytes: &[u8]) -> u64 {
        bytes.iter().fold(0xcbf2_9ce4_8422_2325, |hash, &byte| {
            (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3)
        })
    }

    /// Reader differential: the fast decoder (behind `loads`) and the
    /// round-trip composer (behind `OPT_ROUND_TRIP`, `OPT_ANNOTATED`, includes,
    /// secrets and env-var loads) each read the parser's event stream on their
    /// own, and must agree on it. Either both accept the input or both reject
    /// it. When both accept, they hold as many documents, each with the same
    /// data.
    ///
    /// The composer builds a tree, not data, so [`composed_data`] reads each
    /// composed document the way the composer's consumers do (`to_dict`, the
    /// annotated path), into the decoder's own `Value` type. What that covers,
    /// and what it leaves out on purpose, is listed there.
    ///
    /// The readers are known to disagree in a few ways. Those classes, and only
    /// those, pass through [`known_reader_gap`]. Every other disagreement
    /// panics, in either direction.
    pub fn reader_differential(input: &str) {
        let decoded = decode_with(input, Schema::Yaml12, false, false);
        let composed = compose_all(input, ParseOptions::for_schema(Schema::Yaml12));

        match (decoded, composed) {
            (Ok(documents), Ok(roots)) => check_same_data(input, &documents, &roots),
            (Err(_), Err(_)) => {}
            // Not a disagreement: the decoder expands aliases as it reads and
            // gives up past its node limit, while the composer keeps an alias
            // as a node and only its consumers expand it, under limits of
            // their own. So the composer accepts every such document.
            (Err(error), Ok(_)) if is_node_limit_error(&error) => {}
            (Err(error), Ok(roots)) => {
                assert!(
                    known_reader_gap(input, Disagreement::DecoderRejects(&error)).is_some(),
                    "the composer accepts YAML the decoder rejects\n  input:    {input:?}\n  decoder:  {error}\n  composer: {} document(s)",
                    roots.len()
                );
            }
            (Ok(documents), Err(error)) => panic!(
                "the decoder accepts YAML the composer rejects\n  input:    {input:?}\n  decoder:  {} document(s)\n  composer: {error}",
                documents.len()
            ),
        }
    }

    /// Whether `error` is the decoder refusing a document that expands past its
    /// node limit (an alias bomb). The decoder has one error kind for every
    /// rejection, so the message is what names it; a test pins it.
    pub(crate) fn is_node_limit_error(error: &crate::decode::DecodeError) -> bool {
        error.message == "document expands to too many nodes (possible alias bomb)"
    }

    /// One way the two readers disagree on an input, as handed to
    /// [`known_reader_gap`].
    pub(crate) enum Disagreement<'a> {
        /// The decoder rejects the input with this error; the composer
        /// accepts it.
        DecoderRejects(&'a crate::decode::DecodeError),
        /// Both accept the input, and the composed document `root` holds other
        /// data than the decoder's `decoded`.
        DataDiffers {
            decoded: &'a crate::decode::Value<'a>,
            root: &'a YamlNode,
        },
    }

    /// A known, tracked way the readers disagree. See [`known_reader_gap`].
    ///
    /// The first three were known before this target existed (the YAML test
    /// suite pins them in `ACCEPTED_INVALID_CASES`). The rest are what the
    /// target found on top.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(crate) enum KnownReaderGap {
        /// A `%YAML` directive that is malformed (`%YAML 1.2 foo`,
        /// `%YAML 1.1#...`), repeated, or not followed by a `---` document.
        /// The composer accepts it.
        YamlDirective,
        /// A `%TAG` handle used in a later document than the one whose
        /// directive defines it. A handle is in scope for one document only.
        /// The composer accepts it.
        TagHandleOutOfScope,
        /// Content after a complete root node with no document marker between
        /// them (`- a\nb: c`). The composer reads it as a second document.
        TrailingContent,
        /// A run of directives opened by a `%TAG` or reserved directive (not
        /// `%YAML`) with no `---` document after it (`%TAG ! x:\n`, `%FOO\n`).
        /// The composer accepts it.
        DanglingDirective,
        /// A named tag handle (`!e!x`) that no `%TAG` directive in the whole
        /// input defines. The composer accepts it.
        UndefinedTagHandle,
        /// Two `%TAG` directives for the same handle before one document. The
        /// composer accepts them.
        DuplicateTagDirective,
        /// A mapping key tagged `!!merge` (`!!merge <<: {a: 1}`). Under the
        /// 1.2 schema the decoder reads it as a plain string key, while the
        /// composer's consumers (`is_ast_merge_key`) merge it, as every
        /// reader does under 1.1.
        MergeTagUnderYaml12,
        /// A tag whose handle a `%TAG` directive redefines (`%TAG !!
        /// tag:example.com,2000:` and then `!!int 5`). The decoder resolves
        /// the scalar by the tag it expands to, here a custom one, so the
        /// string `5`. The composer's consumers resolve it by its spelling,
        /// so the core int `5`.
        TagResolvedAsWritten,
    }

    /// Name the known class a disagreement belongs to, or `None` when it is a
    /// new finding.
    ///
    /// The decoder reports every rejection here as [`DecodeErrorKind::Parse`],
    /// so its message is the only thing that tells them apart. Each match is
    /// on the exact message (plus the input, where a message alone would let
    /// more through than the class covers), and each class has a test pinning
    /// both the message and the gap, so neither a reworded error nor a fixed
    /// reader goes unnoticed. A data disagreement is a known class only when
    /// the class's rule, applied on the composer side, explains it in full.
    ///
    /// Route A, a stream validator both readers share, is expected to close
    /// every class that is a rejection. This function, its enum, and their
    /// tests are then meant to shrink to the data classes, or go.
    ///
    /// [`DecodeErrorKind::Parse`]: crate::decode::DecodeErrorKind::Parse
    pub(crate) fn known_reader_gap(
        input: &str,
        disagreement: Disagreement<'_>,
    ) -> Option<KnownReaderGap> {
        use crate::decode::DecodeErrorKind;

        let error = match disagreement {
            Disagreement::DecoderRejects(error) if error.kind == DecodeErrorKind::Parse => error,
            Disagreement::DecoderRejects(_) => return None,
            Disagreement::DataDiffers { decoded, root } => {
                return known_data_gap(decoded, root);
            }
        };

        let message = error.message.as_str();
        match message {
            "invalid %YAML directive" | "duplicate %YAML directive" => {
                Some(KnownReaderGap::YamlDirective)
            }
            // The same message covers any directive run without a `---` after
            // it. The error points at the start of the run, which tells the
            // `%YAML` case apart from the rest.
            "directive must be followed by a document start (---)" => {
                let opened_by_yaml = input
                    .get(error.span.offset..)
                    .is_some_and(|run| run.starts_with("%YAML"));
                Some(if opened_by_yaml {
                    KnownReaderGap::YamlDirective
                } else {
                    KnownReaderGap::DanglingDirective
                })
            }
            "trailing content after document" => Some(KnownReaderGap::TrailingContent),
            _ if message.starts_with("duplicate %TAG directive for handle '") => {
                Some(KnownReaderGap::DuplicateTagDirective)
            }
            _ => {
                // A handle defined for an earlier document is out of scope; one
                // no `%TAG` line defines anywhere was never in scope at all.
                let handle = message.strip_prefix("undefined tag handle: ")?;
                Some(if declares_tag_handle(input, handle) {
                    KnownReaderGap::TagHandleOutOfScope
                } else {
                    KnownReaderGap::UndefinedTagHandle
                })
            }
        }
    }

    /// Name the known class that explains why the composed `root` holds other
    /// data than `decoded`, or `None`.
    ///
    /// The composed document is read again with the decoder's rules switched
    /// on, one at a time and then together, since one document can show both
    /// gaps. A class explains the difference only when the whole document then
    /// agrees. Data that already agrees has no gap to name, so a fixed reader
    /// gets `None` and fails the test of its class.
    fn known_data_gap(
        decoded: &crate::decode::Value<'_>,
        root: &YamlNode,
    ) -> Option<KnownReaderGap> {
        let agrees = |rules: DecoderRules| {
            matches!(
                composed_data(root, rules),
                ComposedData::Data(value) if values_equiv(decoded, &value)
            )
        };
        if agrees(DecoderRules::default()) {
            return None;
        }

        let merge_keys = DecoderRules {
            untagged_merge_keys: true,
            ..DecoderRules::default()
        };
        let tags = DecoderRules {
            expanded_tags: true,
            ..DecoderRules::default()
        };
        let both = DecoderRules {
            untagged_merge_keys: true,
            expanded_tags: true,
        };
        // A document that needs both rules is named by the first.
        [
            (merge_keys, KnownReaderGap::MergeTagUnderYaml12),
            (tags, KnownReaderGap::TagResolvedAsWritten),
            (both, KnownReaderGap::MergeTagUnderYaml12),
        ]
        .into_iter()
        .find_map(|(rules, class)| agrees(rules).then_some(class))
    }

    /// Whether any line of `input` is a `%TAG` directive for `handle`.
    fn declares_tag_handle(input: &str, handle: &str) -> bool {
        input.split(['\n', '\r']).any(|line| {
            line.strip_prefix("%TAG")
                .filter(|rest| rest.starts_with([' ', '\t']))
                .and_then(|rest| rest.split_whitespace().next())
                == Some(handle)
        })
    }

    /// Assert the composed `roots` hold what the decoder read into `decoded`:
    /// as many documents, each with the same data, unless a known class
    /// explains the difference.
    pub(crate) fn check_same_data(
        input: &str,
        decoded: &[crate::decode::Value<'_>],
        roots: &[YamlNode],
    ) {
        assert_eq!(
            decoded.len(),
            roots.len(),
            "the readers disagree on the number of documents\n  input:    {input:?}\n  decoder:  {decoded:?}"
        );

        for (document, (expected, root)) in decoded.iter().zip(roots).enumerate() {
            let composed = match composed_data(root, DecoderRules::default()) {
                ComposedData::Data(value) => value,
                // Nothing faithful to compare in either case; see the variants.
                ComposedData::AliasesCutShort | ComposedData::TooLarge => continue,
            };
            if values_equiv(expected, &composed) {
                continue;
            }

            let disagreement = Disagreement::DataDiffers {
                decoded: expected,
                root,
            };
            assert!(
                known_reader_gap(input, disagreement).is_some(),
                "the readers disagree on the data of document {document}\n  input:    {input:?}\n  decoder:  {expected:?}\n  composer: {composed:?}"
            );
        }
    }

    /// The rules the decoder follows and the composer's consumers do not.
    /// [`composed_data`] switches one on only to recognize the known class it
    /// names, never to compare: a comparison runs with none (the default).
    #[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
    struct DecoderRules {
        /// Under the 1.2 schema, only an untagged plain `<<` is a merge key;
        /// a `!!merge` tag is ignored. See
        /// [`KnownReaderGap::MergeTagUnderYaml12`].
        untagged_merge_keys: bool,
        /// A scalar resolves by the tag its `%TAG` handle expands to, not by
        /// its spelling. See [`KnownReaderGap::TagResolvedAsWritten`].
        expanded_tags: bool,
    }

    /// What [`composed_data`] made of a composed document.
    enum ComposedData {
        /// The document's data, comparable with the decoder's.
        Data(crate::decode::Value<'static>),
        /// An alias expansion hit the round-trip path's alias limits, which
        /// are lower than the decoder's by design, so there is nothing
        /// faithful to compare.
        AliasesCutShort,
        /// The data grew past [`MAX_COMPOSED_NODES`], the cap on what this
        /// target builds for one document. Not a disagreement: the cap counts
        /// every node, while the decoder's limit counts only the copies an
        /// alias makes, so a document the decoder accepts can be larger.
        TooLarge,
    }

    /// How many nodes this target builds for one composed document before it
    /// gives up on comparing it. It only bounds the target's own memory. The
    /// number is the decoder's node limit, but the two count differently (see
    /// [`ComposedData::TooLarge`]), so reaching it says nothing about the
    /// readers.
    const MAX_COMPOSED_NODES: usize = 10_000_000;

    /// Read a composed document root into the decoder's `Value` type, the way
    /// the composer's consumers read it into Python (`node_to_python` behind
    /// `to_dict` and the round-trip snapshot, and the annotated path), so the
    /// two readers' data can be compared without the Python layer. No such
    /// Rust-only route exists in the crate: those consumers build Python
    /// objects, and the schema validator's `resolve_deep` drops collection tags
    /// and the value of a tagged empty node.
    ///
    /// What it compares, under the YAML 1.2 core schema:
    ///
    /// - Scalar typing, through the same resolver with the node's own tag, as
    ///   `node_to_python` resolves it. A tagged empty node resolves its tag
    ///   against empty content, as both readers do.
    /// - Key order and duplicate keys: every pair is kept in source order, as
    ///   the decoder keeps it. Last-wins for a repeated key happens later, in
    ///   the Python layer, for both readers alike.
    /// - Aliases, expanded through the round-trip [`AnchorMap`], the one
    ///   `to_dict` and the annotated path use.
    /// - Merge keys: which keys are merge keys is decided by the composer
    ///   side's own rule (`is_ast_merge_key`); the merge itself then runs
    ///   through the decoder's `apply_merge_keys`. So this compares where the
    ///   readers see a merge, not two merge implementations.
    /// - Custom tags, which the decoder keeps as `Value::Tagged`. The composer
    ///   records a tag as written, so it is expanded here against the
    ///   document's `%TAG` directives with the decoder's rules, the way the
    ///   decoder names it. This compares which tag a node carries, not how the
    ///   two spell it.
    ///
    /// What it leaves out by design:
    ///
    /// - Expansions past the round-trip alias limits (one million nodes, a
    ///   hundred alias hops), which sit below the decoder's ten million on
    ///   purpose: a `YamlNode` is much heavier than a `Value`. See
    ///   `MAX_ALIAS_NODES` in `src/roundtrip/anchors.rs`. Such a document is
    ///   not compared ([`ComposedData::AliasesCutShort`]).
    /// - The schema a `%YAML 1.1` directive selects. Both readers take the
    ///   schema from their caller; picking it from the directive is the FFI
    ///   layer's job (`leading_yaml_version`), so both run under 1.2 here.
    /// - Timestamps, comments, styles and spans: not data, or off by default.
    ///
    /// [`AnchorMap`]: crate::roundtrip::anchors::AnchorMap
    ///
    /// `decoder_rules` is the default (none) when comparing; see
    /// [`DecoderRules`].
    fn composed_data(root: &YamlNode, decoder_rules: DecoderRules) -> ComposedData {
        composed_data_capped(root, decoder_rules, MAX_COMPOSED_NODES)
    }

    /// [`composed_data`], building at most `node_cap` nodes.
    fn composed_data_capped(
        root: &YamlNode,
        decoder_rules: DecoderRules,
        node_cap: usize,
    ) -> ComposedData {
        let anchors = build_anchor_map(std::slice::from_ref(root));
        let mut reader = ComposedReader {
            anchors: &anchors,
            decoder_rules,
            tag_handles: root
                .directives
                .iter()
                .filter_map(|directive| crate::decode::tag_directive_handle(directive))
                .collect(),
            nodes_left: node_cap,
            saw_merge: false,
            aliases_cut_short: false,
        };

        let mut value = reader.value(root);
        if reader.aliases_cut_short {
            return ComposedData::AliasesCutShort;
        }
        if reader.nodes_left == 0 {
            return ComposedData::TooLarge;
        }

        if reader.saw_merge {
            crate::decode::merge::apply_merge_keys(&mut value);
        }
        ComposedData::Data(value)
    }

    /// The walk behind [`composed_data`], with what it learns on the way.
    struct ComposedReader<'a> {
        anchors: &'a AnchorMap<'a>,
        decoder_rules: DecoderRules,
        /// The `%TAG` handles of the document, to name a tag as the decoder
        /// does.
        tag_handles: std::collections::HashMap<String, String>,
        /// Nodes the walk may still produce, out of the cap it was given.
        nodes_left: usize,
        /// Whether a merge key turned up, so the merge pass has work to do.
        saw_merge: bool,
        /// Whether an alias read an expansion the alias limits cut short.
        aliases_cut_short: bool,
    }

    impl ComposedReader<'_> {
        /// The data `node` holds.
        fn value(&mut self, node: &YamlNode) -> crate::decode::Value<'static> {
            use crate::decode::Value;

            // As deep as the input nests, or deeper through aliases.
            crate::stack::guard(|| {
                if self.nodes_left == 0 {
                    return Value::Null;
                }
                self.nodes_left -= 1;

                let value = match &node.kind {
                    YamlNodeKind::Alias(_) => return self.alias(node),
                    YamlNodeKind::Null => match self.resolution_tag(node) {
                        Some(tag) => resolved(Schema::Yaml12.resolve(
                            "",
                            crate::scanner::ScalarStyle::Plain,
                            Some(&tag),
                        )),
                        None => Value::Null,
                    },
                    YamlNodeKind::Scalar(text, style) => resolved(Schema::Yaml12.resolve(
                        text,
                        *style,
                        self.resolution_tag(node).as_deref(),
                    )),
                    YamlNodeKind::Sequence(items) => {
                        Value::Sequence(items.iter().map(|item| self.value(item)).collect())
                    }
                    YamlNodeKind::Mapping(pairs) => Value::Mapping(
                        pairs
                            .iter()
                            .map(|(key, value)| (self.key(key), self.value(value)))
                            .collect(),
                    ),
                };
                self.with_custom_tag(node, value)
            })
        }

        /// The tag a scalar of `node` resolves by: as written, as
        /// `node_to_python` takes it, unless the decoder's `expanded_tags`
        /// rule is switched on.
        fn resolution_tag(&self, node: &YamlNode) -> Option<String> {
            let tag = node.tag.as_deref()?;
            Some(if self.decoder_rules.expanded_tags {
                expand_tag(tag, &self.tag_handles)
            } else {
                tag.to_owned()
            })
        }

        /// The data a mapping key holds. A merge key becomes the decoder's
        /// merge marker, so the merge pass treats it as the decoder's would.
        fn key(&mut self, key: &YamlNode) -> crate::decode::Value<'static> {
            let is_merge_key = crate::roundtrip::value::is_ast_merge_key(key)
                && (key.tag.is_none() || !self.decoder_rules.untagged_merge_keys);
            if is_merge_key {
                self.saw_merge = true;
                return crate::decode::merge::merge_key_marker();
            }
            self.value(key)
        }

        /// The data an alias refers to: its definition's expansion. A node
        /// inside that expansion is alias-free.
        fn alias(&mut self, alias: &YamlNode) -> crate::decode::Value<'static> {
            // The composer rejects an alias to no anchor, so this holds.
            let Some((definition, target)) = self.anchors.resolve(alias) else {
                return crate::decode::Value::Null;
            };
            if !self.anchors.expansion_is_whole(definition) {
                self.aliases_cut_short = true;
            }
            // The alias itself is no node of its own: its target counts.
            self.nodes_left += 1;
            self.value(target)
        }

        /// Wrap `value` in the tag `node` carries when it is a custom one, as
        /// the decoder keeps it. A core tag is already reflected in the value.
        fn with_custom_tag(
            &self,
            node: &YamlNode,
            value: crate::decode::Value<'static>,
        ) -> crate::decode::Value<'static> {
            let Some(tag) = node.tag.as_deref() else {
                return value;
            };

            let tag = expand_tag(tag, &self.tag_handles);
            if crate::decode::is_custom_tag(&tag) {
                crate::decode::Value::Tagged(tag, Box::new(value))
            } else {
                value
            }
        }
    }

    /// Expand a tag as written against a document's `%TAG` handles, by the
    /// same rules as the decoder's own `expand_tag`: a verbatim `!<...>` tag
    /// stays as is, `!!` defaults to the core prefix, and a named or primary
    /// handle expands only when a directive defines it.
    fn expand_tag(tag: &str, handles: &std::collections::HashMap<String, String>) -> String {
        if tag.starts_with("!<") {
            return tag.to_owned();
        }
        if let Some(suffix) = tag.strip_prefix("!!") {
            return match handles.get("!!") {
                Some(prefix) => format!("{prefix}{suffix}"),
                None => format!("tag:yaml.org,2002:{suffix}"),
            };
        }
        if let Some(handle) = crate::decode::named_tag_handle(tag) {
            if let Some(prefix) = handles.get(handle) {
                return format!("{prefix}{}", &tag[handle.len()..]);
            }
        }
        if let Some(suffix) = tag.strip_prefix('!') {
            if let Some(prefix) = handles.get("!") {
                return format!("{prefix}{suffix}");
            }
        }
        tag.to_owned()
    }

    /// A resolved scalar as the decoder's `Value`.
    fn resolved(value: crate::resolver::ResolvedValue) -> crate::decode::Value<'static> {
        use crate::decode::Value;
        use crate::resolver::ResolvedValue;
        use std::borrow::Cow;

        match value {
            ResolvedValue::Null => Value::Null,
            ResolvedValue::Bool(boolean) => Value::Bool(boolean),
            ResolvedValue::Int(int) => Value::Int(int),
            ResolvedValue::BigInt(digits) => Value::BigInt(Cow::Owned(digits)),
            ResolvedValue::Float(float) => Value::Float(float),
            ResolvedValue::String(text) => Value::String(Cow::Owned(text)),
        }
    }

    /// Differential: the fast decoder and the fast emitter must agree on the
    /// data. Decoding `input` yields a `Value` tree; emitting that tree with
    /// `dumps` and decoding the result again must yield an *equal* tree. A
    /// divergence means `dumps` produced YAML that `loads` reads back as
    /// different data, the silent-corruption bug class that matters most for a
    /// YAML library and the one a never-panic target cannot catch (no crash,
    /// just wrong values).
    ///
    /// Restricted to the YAML 1.2 schema on purpose: the fast emitter targets
    /// 1.2 quoting rules, so re-decoding its output under 1.1 (where bare `yes`
    /// is a bool, not the string it emitted) would diverge by design, not by
    /// bug. Every other step is a hard assertion: see [`check_emit_roundtrip`].
    pub fn differential(input: &str) {
        let Ok(documents) = decode_with(input, Schema::Yaml12, false, false) else {
            return;
        };
        let options = EmitOptions::default();
        for document in &documents {
            if !tags_fast_emittable(document) {
                continue;
            }
            check_emit_roundtrip(input, document, &options);
        }
    }

    /// Like [`differential`], but emits each document under a matrix of
    /// *non-default* [`EmitOptions`]: flow style, wider indentation, indentless
    /// sequences, the alternate null styles, single-quote preference, explicit
    /// document markers, and several line widths. The emitter must preserve the
    /// decoded data under every presentation choice; width-driven line breaking
    /// (scalar folding, flow-separator breaks) and the indentless layout are the
    /// prime suspects, since each may only break where it cannot change the value.
    ///
    /// `sort_keys` is left out on purpose: it reorders mapping pairs, and the data
    /// comparison is order-sensitive (a YAML mapping is unordered, but the decoded
    /// `Value` keeps source order), so a sort would diverge by design, not by bug.
    pub fn differential_options(input: &str) {
        let Ok(documents) = decode_with(input, Schema::Yaml12, false, false) else {
            return;
        };
        let base = EmitOptions::default();
        let configs = [
            EmitOptions {
                flow_style: true,
                ..base.clone()
            },
            EmitOptions {
                indent: 4,
                ..base.clone()
            },
            EmitOptions {
                indentless_sequences: true,
                ..base.clone()
            },
            EmitOptions {
                null_style: NullStyle::Tilde,
                ..base.clone()
            },
            EmitOptions {
                null_style: NullStyle::Null,
                ..base.clone()
            },
            EmitOptions {
                double_quotes: false,
                ..base.clone()
            },
            EmitOptions {
                explicit_start: true,
                explicit_end: true,
                ..base.clone()
            },
            EmitOptions {
                width: 1,
                ..base.clone()
            },
            EmitOptions {
                width: 20,
                ..base.clone()
            },
            EmitOptions {
                width: 80,
                ..base.clone()
            },
            EmitOptions {
                flow_style: true,
                width: 20,
                ..base.clone()
            },
        ];
        for document in &documents {
            if !tags_fast_emittable(document) {
                continue;
            }
            for options in &configs {
                check_emit_roundtrip(input, document, options);
            }
        }
    }

    /// The public fast-dump API only accepts tags in directly emittable form:
    /// local/secondary tags (`!foo`, `!!str`) or verbatim tags (`!<uri>`). The
    /// decoder, however, canonicalizes verbatim tags and `%TAG` expansions to
    /// their bare URI forms (`tag:...`), and fast dumps never invents `%TAG`
    /// directives or shorthand handles on output. Skip such values here so the
    /// differential targets fuzz only inputs the fast emitter actually promises to
    /// round-trip.
    ///
    /// The rule is [`crate::encode::emittable_tag`], the one the public API
    /// enforces: checking only the leading `!` here let a `%TAG`-expanded named
    /// handle (`!h!suffix`) through, and the harness then asserted on output that
    /// `dumps` itself refuses to produce.
    fn tags_fast_emittable(value: &crate::decode::Value<'_>) -> bool {
        use crate::decode::Value::{Mapping, Sequence, Tagged};

        match value {
            Tagged(tag, inner) => {
                crate::encode::emittable_tag(tag).is_ok() && tags_fast_emittable(inner)
            }
            Sequence(items) => items.iter().all(tags_fast_emittable),
            Mapping(pairs) => pairs
                .iter()
                .all(|(key, value)| tags_fast_emittable(key) && tags_fast_emittable(value)),
            _ => true,
        }
    }

    /// Resolve `!include`, `!include_dir_*`, `!secret`, and `!env_var` over a
    /// caller-provided directory tree, driving the include engine the `parse`,
    /// `decode`, and `roundtrip` targets never reach: tag-argument parsing, path
    /// confinement, cycle detection, the diamond-lattice expansion budget, the
    /// recursive directory walk, and `secrets.yaml` lookup. All three tag families
    /// are enabled at once so their interaction is exercised too.
    ///
    /// The fuzz target (`fuzz/fuzz_targets/include.rs`) materializes the tree in a
    /// temp directory and passes its canonical path here; this must be the
    /// canonical (symlink-resolved) base so the confinement assertion below is
    /// exact. The contract is the usual never-panic/never-hang/never-UB one *plus*
    /// a hard security invariant: no file the resolver reads may escape the base
    /// directory. A traversal (`!include ../../etc/passwd`) or a symlink swap must
    /// surface as a confinement error, never as a path outside the tree.
    pub fn include(canonical_base: &std::path::Path, root: &str) {
        use crate::include::{IncludeResolver, ResolveTags};

        let tags = ResolveTags {
            includes: true,
            secrets: true,
            env_var: true,
        };
        let mut resolver = IncludeResolver::new(canonical_base, tags).with_dir_recursive(true);

        // Resolution may fail (a missing file, a cycle, a traversal attempt, a
        // blown expansion budget); those are clean errors, not crashes. The
        // property is that it returns rather than panics or hangs.
        let _ = resolver.load_str(root, None);

        // Security invariant: every file the resolver registered (read, or the
        // in-memory root placeholder) must live under the canonical base. A path
        // outside it means confinement was bypassed, the one include bug that is
        // silent rather than a crash.
        let (files, _sources) = resolver.into_parts();
        for path in &files {
            assert!(
                path.starts_with(canonical_base),
                "include escaped the base directory\n  base: {canonical_base:?}\n  path: {path:?}"
            );
        }
    }

    /// Emit `document` with `options`, re-decode the output, and assert the data
    /// survived unchanged. Shared by both differential targets so a divergence is
    /// reported identically (the panic message names the options that triggered
    /// it).
    ///
    /// Every step is a hard assertion, unlike the round-trip target's lenient
    /// re-compose. The fast emitter takes a freshly decoded `Value` tree (no user
    /// edits) and must always produce valid YAML that `loads` reads back as the
    /// *same single document*. So invalid UTF-8, output that fails to re-decode, or
    /// output that splits into several documents is itself a `dumps` bug, not a
    /// case to skip. Three such bugs were found and fixed this way: an unquoted
    /// `...`-marker string, a folded scalar breaking onto a marker line, and an
    /// indentless tagged sequence item merging into its parent.
    fn check_emit_roundtrip(
        input: &str,
        document: &crate::decode::Value<'_>,
        options: &EmitOptions,
    ) {
        let emitted = encode(document, options);
        let text = std::str::from_utf8(&emitted).unwrap_or_else(|e| {
            panic!("dumps emitted invalid UTF-8\n  options:  {options:?}\n  input:    {input:?}\n  error:    {e}")
        });
        let reparsed = decode_with(text, Schema::Yaml12, false, false).unwrap_or_else(|e| {
            panic!("dumps emitted YAML that loads rejects\n  options:  {options:?}\n  input:    {input:?}\n  emitted:  {text:?}\n  error:    {e:?}")
        });
        assert_eq!(
            reparsed.len(),
            1,
            "dumps emitted multi-document YAML\n  options:  {options:?}\n  input:    {input:?}\n  emitted:  {text:?}"
        );
        assert!(
            values_equiv(document, &reparsed[0]),
            "dumps/loads diverged on data\n  options:  {options:?}\n  input:    {input:?}\n  emitted:  {text:?}\n  original: {document:?}\n  reparsed: {:?}",
            reparsed[0]
        );
    }

    /// Structural equality of two decoded `Value` trees, identical to the
    /// derived `PartialEq` except that two NaN floats compare equal. NaN arises
    /// from `.nan` and never round-trips under `==` (`NaN != NaN`), so without
    /// this every NaN-bearing document would be a spurious differential finding.
    fn values_equiv(a: &crate::decode::Value<'_>, b: &crate::decode::Value<'_>) -> bool {
        use crate::decode::Value::{
            BigInt, Bool, Float, Int, Mapping, Null, Sequence, String as Str, Tagged,
        };
        match (a, b) {
            (Null, Null) => true,
            (Bool(x), Bool(y)) => x == y,
            (Int(x), Int(y)) => x == y,
            (BigInt(x), BigInt(y)) => x == y,
            // f64 `==` already treats +0.0 and -0.0 as equal (the right call: a
            // sign flip on zero is not data loss); only NaN needs special care.
            (Float(x), Float(y)) => x == y || (x.is_nan() && y.is_nan()),
            (Str(x), Str(y)) => x == y,
            (Sequence(x), Sequence(y)) => {
                x.len() == y.len() && x.iter().zip(y).all(|(p, q)| values_equiv(p, q))
            }
            (Mapping(x), Mapping(y)) => {
                x.len() == y.len()
                    && x.iter()
                        .zip(y)
                        .all(|((pk, pv), (qk, qv))| values_equiv(pk, qk) && values_equiv(pv, qv))
            }
            (Tagged(tx, vx), Tagged(ty, vy)) => tx == ty && values_equiv(vx, vy),
            _ => false,
        }
    }

    #[cfg(test)]
    mod tests {
        use super::{composed_data_capped, ComposedData, DecoderRules};
        use crate::roundtrip::composer::compose_all;

        #[test]
        fn a_document_past_the_node_cap_is_too_large_to_compare() {
            // The cap counts every node, the decoder's limit only alias
            // copies, so a document the decoder accepts can pass the cap.
            // Reaching it must read as "too large", never as data.
            let roots = compose_all("[a, b, c]\n", Default::default()).unwrap();
            let rules = DecoderRules::default();

            assert!(matches!(
                composed_data_capped(&roots[0], rules, 2),
                ComposedData::TooLarge
            ));
            assert!(matches!(
                composed_data_capped(&roots[0], rules, 100),
                ComposedData::Data(_)
            ));
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn differential_skips_canonicalized_tag_uris() {
        // `%TAG` expansion reaches the decoder as a bare URI, but the fast dump
        // API only accepts already-emittable tags starting with `!`.
        let input = "%TAG !e! tag:example.com,2020:\n---\nk: !e!foo bar\n";
        crate::fuzz::differential_options(input);
    }

    #[test]
    fn roundtrip_differential_keeps_multiline_flow_scalars() {
        // A blank line inside a plain or quoted scalar folds to a `\n` in its
        // value. Written raw, that break would put the rest of the value at
        // column 0, where it reads as a document marker or a new key.
        for input in [
            "a: 1\nb: text\n\n  ...\nc: 3\n",
            "a: 1\nb: text\n\n  more\n",
            "r:\n  - x\n\n    y\n",
            "f: [x\n\n  y, z]\n",
            "b: 'x\n\n  y'\n",
            "r:\n  - 'a\n\n    b'\n",
            "a:\n b: x\n\n  y\n",
        ] {
            crate::fuzz::roundtrip_differential(input);
        }
    }

    #[test]
    fn roundtrip_differential_keeps_text_off_column_0() {
        // The emitter writes a root scalar and a root mapping's keys at column
        // 0, where a leading `%` opens a directive and `---` or `...` before
        // white space is a document marker. The source had them indented.
        for input in [
            " %",
            "\t%\t\tx",
            " %z\t\n :-\n  \n\tz7#",
            "\t...\tt",
            " ---\na:- 0X6666 '6663",
            "--- \t%\"r\n-\t ",
            "a\n--- ... >\n",
            " %x: 1\n %y: 2\n",
            " ... x: 1\n",
        ] {
            crate::fuzz::roundtrip_differential(input);
        }
    }

    #[test]
    fn roundtrip_differential_keeps_streams_without_a_root() {
        // Every document of these streams is empty, so no root carries them.
        for input in [
            "---",
            "---\n---\n",
            "%YAML 1.2\n\t\n---\n",
            "---\n# only a comment\n",
            "#\r\r---\r#\r",
            "\u{feff}--- \n",
        ] {
            crate::fuzz::roundtrip_differential(input);
        }
    }

    #[test]
    fn roundtrip_differential_keeps_lone_carriage_returns() {
        // A lone `\r` breaks a line, so the empty lines a `|+` scalar keeps
        // are its own and not blank lines before the next key. And no blank
        // line may follow a `|+` scalar where an entry starts below its `-`.
        for input in [": |+\r\r:", "a: |+\r\r\rb: 1\n", "- |+\n x\n- !t\n\n  y\n"] {
            crate::fuzz::roundtrip_differential(input);
        }
    }

    #[test]
    fn roundtrip_differential_keeps_the_end_of_an_unindented_root_block_scalar() {
        // A root block scalar's lines may start at column 0. A comment after
        // its `...` would otherwise be read as one more of them.
        for input in [
            "--- >\nx\n...\n# c",
            "--- |\n...\n#",
            "a\n--- |\nb\n...\n# c\n",
        ] {
            crate::fuzz::roundtrip_differential(input);
        }
    }

    #[test]
    fn roundtrip_differential_keeps_an_empty_item_before_an_empty_key() {
        // A bare `-` right before an empty key `: v` is an item of its own,
        // and an edited re-emit must keep it, flush with its key or indented.
        for input in [
            "k:\n- a\n-\n-\n: v\n",
            ": !\n-\n:",
            "<<: !t\n-\n: v\n",
            "k:\n- a\n-\nj: v\n",
            "k:\n  - a\n  -\n: v\n",
            // Indented in its source, flush with its key once `outer` is
            // re-indented.
            "outer:\n k:\n  - a\n  -\n : v\n",
            "k:\n- a\n- !t\n: v\n",
        ] {
            crate::fuzz::roundtrip_differential(input);
        }
    }

    #[test]
    fn roundtrip_differential_modifies_scalars_in_keys() {
        // A document whose only scalars are keys still reaches the modified
        // stages: a block scalar key, and scalars inside a collection key.
        for input in ["? |\n  x\n:\n", "? [a, 'b c']\n: \n", "? {a: \"x\"}\n:\n"] {
            crate::fuzz::roundtrip_differential(input);
        }
    }

    #[test]
    fn roundtrip_differential_holds_over_the_suite_and_the_corpus() {
        // Every YAML test suite input (when the submodule is checked out) and
        // every file of the curated corpus.
        let data = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data");
        let mut inputs = Vec::new();
        collect_yaml_inputs(&data.join("yaml_test_suite/cases"), &mut inputs);
        collect_yaml_inputs(&data.join("corpus"), &mut inputs);

        for path in inputs {
            if let Ok(input) = std::fs::read_to_string(&path) {
                crate::fuzz::roundtrip_differential(&input);
            }
        }
    }

    #[test]
    fn reader_differential_agrees_on_data() {
        // Both readers accept these, and the comparison has to see the same
        // data through every feature that shapes it.
        for input in [
            "a: 1\nb: [true, null, 1.5, .nan, 0x1F, 123456789012345678901234567890]\n",
            "base: &b {x: 1, y: 2}\nuse:\n  <<: *b\n  y: 3\n",
            "<<: [{a: 1}, {a: 2, b: 2}]\n\"<<\": literal\n",
            "<<: 5\n",
            "a: &x [1, 2]\nb: *x\nc: &x three\nd: *x\n",
            "k: !custom 5\nl: !custom {a: 1}\nm: !!str 7\nn: !!int 0o17\n",
            "%TAG !e! tag:example.com,2000:\n--- !e!point {x: 1}\n",
            "- !!str\n- !custom\n- &a\n- *a\n",
            "a: 1\na: 2\n",
            "? [a, b]\n: c\n? {d: e}\n: f\n",
            "---\n---\na: 1\n--- !<tag:example.com,2000:t> x\n...\n",
        ] {
            crate::fuzz::reader_differential(input);
        }
    }

    #[test]
    #[should_panic(expected = "the readers disagree on the data of document 0")]
    fn reader_differential_reports_different_data() {
        // The comparison is not vacuous: two documents that differ in one
        // scalar are a finding.
        let decoded =
            crate::decode::decode_with("a: 1\n", crate::resolver::Schema::Yaml12, false, false)
                .unwrap();
        let composed =
            crate::roundtrip::composer::compose_all("a: 2\n", Default::default()).unwrap();
        crate::fuzz::check_same_data("a: 1\n", &decoded, &composed);
    }

    #[test]
    fn known_reader_gap_tolerates_a_malformed_yaml_directive() {
        // Known before this target: 9MMA, B63P, H7TQ, MUS6/00, SF5V.
        use crate::fuzz::KnownReaderGap::YamlDirective;
        let dangling = "directive must be followed by a document start (---)";
        assert_known_leniency("%YAML 1.2\n", YamlDirective, dangling);
        assert_known_leniency("%YAML 1.2\n...\n", YamlDirective, dangling);
        assert_known_leniency(
            "%YAML 1.2 foo\n---\n",
            YamlDirective,
            "invalid %YAML directive",
        );
        assert_known_leniency(
            "%YAML 1.1#x\n---\n",
            YamlDirective,
            "invalid %YAML directive",
        );
        assert_known_leniency(
            "%YAML 1.2\n%YAML 1.2\n---\n",
            YamlDirective,
            "duplicate %YAML directive",
        );
    }

    #[test]
    fn known_reader_gap_tolerates_a_tag_handle_out_of_scope() {
        // Known before this target: QLJ7.
        assert_known_leniency(
            "%TAG !e! tag:example.com,2000:\n--- !e!a 1\n--- !e!b 2\n",
            crate::fuzz::KnownReaderGap::TagHandleOutOfScope,
            "undefined tag handle: !e!",
        );
    }

    #[test]
    fn known_reader_gap_tolerates_trailing_content() {
        // Known before this target: BD7L, TD5N, BS4K, GT5M, KS4U.
        use crate::fuzz::KnownReaderGap::TrailingContent;
        let message = "trailing content after document";
        assert_known_leniency("- a\nb: c\n", TrailingContent, message);
        assert_known_leniency("a # note\nb\n", TrailingContent, message);
        assert_known_leniency("[a]\nb\n", TrailingContent, message);
    }

    #[test]
    fn known_reader_gap_tolerates_a_dangling_directive() {
        // Found by this target.
        use crate::fuzz::KnownReaderGap::DanglingDirective;
        let message = "directive must be followed by a document start (---)";
        assert_known_leniency(
            "%TAG !e! tag:example.com,2000:\n",
            DanglingDirective,
            message,
        );
        assert_known_leniency("%FOO\n", DanglingDirective, message);
        assert_known_leniency("a\n...\n%FOO\n", DanglingDirective, message);
    }

    #[test]
    fn known_reader_gap_tolerates_an_undefined_tag_handle() {
        // Found by this target.
        assert_known_leniency(
            "!e!x a\n",
            crate::fuzz::KnownReaderGap::UndefinedTagHandle,
            "undefined tag handle: !e!",
        );
    }

    #[test]
    fn known_reader_gap_tolerates_a_duplicate_tag_directive() {
        // Found by this target.
        assert_known_leniency(
            "%TAG !e! tag:a:\n%TAG !e! tag:b:\n--- !e!x 1\n",
            crate::fuzz::KnownReaderGap::DuplicateTagDirective,
            "duplicate %TAG directive for handle '!e!'",
        );
    }

    #[test]
    fn known_reader_gap_tolerates_a_merge_tag_under_yaml_1_2() {
        // Found by this target. The decoder keeps a `!!merge` key under 1.2 as
        // the string `<<`; the composer side merges it.
        use crate::decode::Value;

        for input in ["!!merge <<: {a: 1}\n", "b: 2\n!!merge x: {a: 1}\n"] {
            let decoded =
                crate::decode::decode_with(input, crate::resolver::Schema::Yaml12, false, false)
                    .unwrap();
            let Value::Mapping(pairs) = &decoded[0] else {
                panic!("{input:?} decodes to a mapping");
            };
            assert!(
                pairs
                    .iter()
                    .any(|(_, value)| matches!(value, Value::Mapping(_))),
                "the decoder no longer keeps the `!!merge` key of {input:?} as data, so the \
                 MergeTagUnderYaml12 allowance can go"
            );

            let roots = crate::roundtrip::composer::compose_all(input, Default::default()).unwrap();
            let disagreement = crate::fuzz::Disagreement::DataDiffers {
                decoded: &decoded[0],
                root: &roots[0],
            };
            assert_eq!(
                crate::fuzz::known_reader_gap(input, disagreement),
                Some(crate::fuzz::KnownReaderGap::MergeTagUnderYaml12),
                "{input:?}"
            );

            crate::fuzz::reader_differential(input);
        }
    }

    #[test]
    fn known_reader_gap_tolerates_a_tag_resolved_as_written() {
        // Found by this target. With its handle redefined, `!!int` is a custom
        // tag and `!int` the core int one; the decoder resolves by that, the
        // composer side by the spelling.
        use crate::decode::Value;
        use std::borrow::Cow;

        let custom = Value::Tagged(
            "tag:example.com,2000:int".to_owned(),
            Box::new(Value::String(Cow::Borrowed("5"))),
        );
        for (input, expected) in [
            ("%TAG !! tag:example.com,2000:\n--- !!int 5\n", custom),
            ("%TAG ! tag:yaml.org,2002:\n--- !int 5\n", Value::Int(5)),
        ] {
            let decoded =
                crate::decode::decode_with(input, crate::resolver::Schema::Yaml12, false, false)
                    .unwrap();
            assert_eq!(decoded, [expected], "{input:?}");

            let roots = crate::roundtrip::composer::compose_all(input, Default::default()).unwrap();
            let disagreement = crate::fuzz::Disagreement::DataDiffers {
                decoded: &decoded[0],
                root: &roots[0],
            };
            assert_eq!(
                crate::fuzz::known_reader_gap(input, disagreement),
                Some(crate::fuzz::KnownReaderGap::TagResolvedAsWritten),
                "{input:?}"
            );

            crate::fuzz::reader_differential(input);
        }
    }

    #[test]
    fn known_reader_gap_names_nothing_when_the_data_agrees() {
        // A data class explains a difference. Without one there is nothing to
        // name, which is what makes the class tests fail once a gap is closed.
        let input = "a: 1\nb: [x, y]\n";
        let decoded =
            crate::decode::decode_with(input, crate::resolver::Schema::Yaml12, false, false)
                .unwrap();
        let roots = crate::roundtrip::composer::compose_all(input, Default::default()).unwrap();
        let disagreement = crate::fuzz::Disagreement::DataDiffers {
            decoded: &decoded[0],
            root: &roots[0],
        };

        assert_eq!(crate::fuzz::known_reader_gap(input, disagreement), None);
    }

    #[test]
    fn reader_differential_tolerates_both_data_gaps_in_one_document() {
        // The `!!merge` key needs one decoder rule and the `!int` scalar the
        // other, so neither alone makes the document agree.
        let input = "%TAG ! tag:yaml.org,2002:\n---\n!!merge <<: {a: 1}\nn: !int 5\n";
        let decoded =
            crate::decode::decode_with(input, crate::resolver::Schema::Yaml12, false, false)
                .unwrap();
        let roots = crate::roundtrip::composer::compose_all(input, Default::default()).unwrap();
        let disagreement = crate::fuzz::Disagreement::DataDiffers {
            decoded: &decoded[0],
            root: &roots[0],
        };

        assert!(crate::fuzz::known_reader_gap(input, disagreement).is_some());
        crate::fuzz::reader_differential(input);
    }

    #[test]
    fn reader_differential_leaves_the_decoders_node_limit_alone() {
        // Nine levels of ten aliases expand to a billion nodes. The decoder
        // gives up at its node limit; the composer keeps the aliases as nodes
        // and accepts. That is by design, not a disagreement.
        let mut input = String::from("a0: &a0 [x, x, x, x, x, x, x, x, x, x]\n");
        for level in 1..9 {
            let aliases = vec![format!("*a{}", level - 1); 10].join(", ");
            input.push_str(&format!("a{level}: &a{level} [{aliases}]\n"));
        }

        let error =
            crate::decode::decode_with(&input, crate::resolver::Schema::Yaml12, false, false)
                .unwrap_err();
        assert!(
            crate::fuzz::is_node_limit_error(&error),
            "the decoder words its node limit differently now: {}",
            error.message
        );
        assert!(crate::roundtrip::composer::compose_all(&input, Default::default()).is_ok());

        crate::fuzz::reader_differential(&input);
    }

    #[test]
    fn known_reader_gap_names_no_other_error() {
        // A decoder error outside the known classes is never tolerated, even
        // where the composer happens to reject the input too.
        for input in ["*a\n", "[a\n", "a: 1\n a: 2\n", "&a &b c\n"] {
            let error =
                crate::decode::decode_with(input, crate::resolver::Schema::Yaml12, false, false)
                    .expect_err("the decoder rejects it");
            assert_eq!(
                crate::fuzz::known_reader_gap(
                    input,
                    crate::fuzz::Disagreement::DecoderRejects(&error)
                ),
                None,
                "{input:?}: {}",
                error.message
            );
        }

        // A duplicate key is its own error kind, never a known class.
        let error = crate::decode::decode_with(
            "a: 1\na: 2\n",
            crate::resolver::Schema::Yaml12,
            true,
            false,
        )
        .expect_err("a duplicate key is an error under the flag");
        assert_eq!(
            crate::fuzz::known_reader_gap("", crate::fuzz::Disagreement::DecoderRejects(&error)),
            None
        );
    }

    /// Assert `input` is still a gap of `class`: the decoder rejects it with
    /// exactly `message`, the composer accepts it, and the reader differential
    /// lets it through. A reworded message, or a composer that now rejects the
    /// input, fails here, so the allowance is narrowed or deleted with it.
    fn assert_known_leniency(input: &str, class: crate::fuzz::KnownReaderGap, message: &str) {
        let error =
            crate::decode::decode_with(input, crate::resolver::Schema::Yaml12, false, false)
                .expect_err("the decoder rejects it");
        assert_eq!(error.message, message, "{input:?}");
        assert_eq!(
            crate::fuzz::known_reader_gap(input, crate::fuzz::Disagreement::DecoderRejects(&error)),
            Some(class),
            "{input:?}"
        );

        let composed = crate::roundtrip::composer::compose_all(input, Default::default());
        assert!(
            composed.is_ok(),
            "the composer now rejects {input:?}, so the {class:?} allowance can go"
        );

        crate::fuzz::reader_differential(input);
    }

    #[test]
    fn reader_differential_holds_over_the_suite_and_the_corpus() {
        // Every YAML test suite input (when the submodule is checked out) and
        // every file of the curated corpus.
        let data = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data");
        let mut inputs = Vec::new();
        collect_yaml_inputs(&data.join("yaml_test_suite/cases"), &mut inputs);
        collect_yaml_inputs(&data.join("corpus"), &mut inputs);

        for path in inputs {
            if let Ok(input) = std::fs::read_to_string(&path) {
                crate::fuzz::reader_differential(&input);
            }
        }
    }

    /// Every `*.yaml` file under `dir`: for a test suite case, its input and
    /// the expected outputs, which are YAML too. The suite's `name` and `tags`
    /// directories hold the same cases again, so they are left out.
    fn collect_yaml_inputs(dir: &std::path::Path, inputs: &mut Vec<std::path::PathBuf>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };

        for path in entries.flatten().map(|entry| entry.path()) {
            let name = path.file_name().unwrap_or_default();
            if path.is_dir() {
                if name != "name" && name != "tags" {
                    collect_yaml_inputs(&path, inputs);
                }
            } else if path.extension().is_some_and(|ext| ext == "yaml") {
                inputs.push(path);
            }
        }
    }
}

use pyo3::prelude::*;

// Safe to run without the GIL on free-threaded (nogil) CPython builds: state
// lives in per-instance pyclasses guarded by PyO3. The only module-wide state
// is an atomic temp-file counter and a few write-once caches of Python classes
// (the numpy types and the annotated scalar classes), each filled race-free and
// never changed after.
#[pymodule(gil_used = false)]
fn _yamlrocks(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add_function(wrap_pyfunction!(ffi::loads, m)?)?;
    m.add_function(wrap_pyfunction!(ffi::loads_all, m)?)?;
    m.add_function(wrap_pyfunction!(ffi::dumps, m)?)?;
    m.add_function(wrap_pyfunction!(ffi::to_json, m)?)?;
    m.add_function(wrap_pyfunction!(ffi::schema_ref, m)?)?;
    m.add_function(wrap_pyfunction!(ffi::yaml_version, m)?)?;
    m.add_function(wrap_pyfunction!(ffi::dump_includes, m)?)?;
    m.add_function(wrap_pyfunction!(ffi::dump_includes_map, m)?)?;

    // Registered in the same grouped order as their definitions in `ffi`.
    // Reading: schema and YAML version.
    m.add("OPT_YAML_1_1", ffi::OPT_YAML_1_1)?;
    m.add("OPT_PYYAML_COMPAT", ffi::OPT_PYYAML_COMPAT)?;
    m.add("OPT_UPGRADE_1_1", ffi::OPT_UPGRADE_1_1)?;
    m.add("OPT_YAML_1_1_WARN", ffi::OPT_YAML_1_1_WARN)?;
    // Reading: result shape.
    m.add("OPT_ROUND_TRIP", ffi::OPT_ROUND_TRIP)?;
    m.add("OPT_ANNOTATED", ffi::OPT_ANNOTATED)?;
    m.add("OPT_ANNOTATE_NUMBERS", ffi::OPT_ANNOTATE_NUMBERS)?;
    // Reading: includes.
    m.add("OPT_INCLUDES", ffi::OPT_INCLUDES)?;
    m.add("OPT_INCLUDE_DIR_RECURSIVE", ffi::OPT_INCLUDE_DIR_RECURSIVE)?;
    // Reading: config tags (secrets and environment variables).
    m.add("OPT_SECRETS", ffi::OPT_SECRETS)?;
    m.add("OPT_ENV_VAR", ffi::OPT_ENV_VAR)?;
    m.add("OPT_SECRET_NOT_FOUND_WARN", ffi::OPT_SECRET_NOT_FOUND_WARN)?;
    m.add(
        "OPT_ENV_VAR_NOT_FOUND_WARN",
        ffi::OPT_ENV_VAR_NOT_FOUND_WARN,
    )?;
    // Reading: tags and keys.
    m.add("OPT_PASSTHROUGH_TAG", ffi::OPT_PASSTHROUGH_TAG)?;
    m.add("OPT_DUPLICATE_KEYS_ERROR", ffi::OPT_DUPLICATE_KEYS_ERROR)?;
    m.add("OPT_DUPLICATE_KEYS_WARN", ffi::OPT_DUPLICATE_KEYS_WARN)?;
    m.add("OPT_REJECT_COMPLEX_KEYS", ffi::OPT_REJECT_COMPLEX_KEYS)?;
    // Writing: layout.
    m.add("OPT_INDENT_2", ffi::OPT_INDENT_2)?;
    m.add("OPT_INDENT_4", ffi::OPT_INDENT_4)?;
    m.add("OPT_INDENTLESS_SEQUENCES", ffi::OPT_INDENTLESS_SEQUENCES)?;
    m.add("OPT_FLOW_STYLE", ffi::OPT_FLOW_STYLE)?;
    m.add("OPT_SORT_KEYS", ffi::OPT_SORT_KEYS)?;
    m.add("OPT_EXPLICIT_START", ffi::OPT_EXPLICIT_START)?;
    m.add("OPT_EXPLICIT_END", ffi::OPT_EXPLICIT_END)?;
    // Writing: scalar style.
    m.add("OPT_SINGLE_QUOTES", ffi::OPT_SINGLE_QUOTES)?;
    m.add("OPT_NULL_AS_KEYWORD", ffi::OPT_NULL_AS_KEYWORD)?;
    m.add("OPT_NULL_AS_TILDE", ffi::OPT_NULL_AS_TILDE)?;
    // Writing: type serialization.
    m.add("OPT_SERIALIZE_NUMPY", ffi::OPT_SERIALIZE_NUMPY)?;
    m.add("OPT_PASSTHROUGH_DATETIME", ffi::OPT_PASSTHROUGH_DATETIME)?;
    m.add("OPT_PASSTHROUGH_DATACLASS", ffi::OPT_PASSTHROUGH_DATACLASS)?;
    m.add("OPT_OMIT_MICROSECONDS", ffi::OPT_OMIT_MICROSECONDS)?;
    m.add("OPT_NAIVE_UTC", ffi::OPT_NAIVE_UTC)?;
    m.add("OPT_UTC_Z", ffi::OPT_UTC_Z)?;
    m.add("OPT_TIMESTAMPS", ffi::OPT_TIMESTAMPS)?;

    // The exception hierarchy is defined in pure Python (yamlrocks.exceptions) and
    // raised from Rust via pyo3::import_exception!; it is not registered here.
    m.add_class::<roundtrip::document::YAMLRocksDocument>()?;
    m.add_class::<roundtrip::tree::YAMLRocksTreeNode>()?;
    m.add_class::<roundtrip::document::YAMLRocksDocumentView>()?;
    m.add_class::<roundtrip::document::YAMLRocksNode>()?;
    m.add_class::<ffi::YAMLRocksTag>()?;
    m.add_class::<ffi::YAMLRocksAnnotatedDict>()?;
    m.add_class::<ffi::YAMLRocksAnnotatedList>()?;
    m.add_class::<ffi::YAMLRocksScalar>()?;
    m.add_class::<ffi::YAMLRocksSequence>()?;
    m.add_class::<ffi::YAMLRocksMapping>()?;

    Ok(())
}
