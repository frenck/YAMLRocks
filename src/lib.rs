mod decode;
mod emit_util;
mod encode;
mod ffi;
mod include;
mod key_text;
mod merge_plan;
mod parser;
mod resolver;
mod roundtrip;
mod safe_io;
mod scalar_key;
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
    use crate::decode::{DecodeError, Value, WarnOptions};
    use crate::encode::{encode, EmitOptions, NullStyle};
    use crate::parser::test_event::read_events;
    use crate::parser::ParseOptions;
    use crate::resolver::Schema;
    use crate::roundtrip::anchors::{build_anchor_map, AnchorMap};
    use crate::roundtrip::ast::{YamlNode, YamlNodeKind};
    use crate::roundtrip::composer::{
        compose, compose_all, compose_all_data, compose_stream_with, ComposedStream,
    };
    use crate::roundtrip::data_rules::DataRules;
    use crate::roundtrip::emit::{emit_roundtrip_all_with, emit_stream_with};

    /// Decode `input` the way `loads` does, with every opt-in check off.
    pub(crate) fn loads_decode(input: &str, schema: Schema) -> Result<Vec<Value<'_>>, DecodeError> {
        loads_decode_rejecting(input, schema, false)
    }

    /// [`loads_decode`], rejecting complex keys when `reject_complex_keys` is
    /// set.
    fn loads_decode_rejecting(
        input: &str,
        schema: Schema,
        reject_complex_keys: bool,
    ) -> Result<Vec<Value<'_>>, DecodeError> {
        crate::decode::decode_collecting(
            input,
            schema,
            false,
            reject_complex_keys,
            false,
            false,
            WarnOptions::default(),
            crate::decode::HandledTags::None,
        )
        .map(|(documents, _)| documents)
    }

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
            if let Ok(documents) = loads_decode(input, schema) {
                let options = EmitOptions::default();
                for document in &documents {
                    // The emitter takes trees built from Python, which share
                    // no node, so the aliases are written out first.
                    let expanded = crate::stack::expand_value_tree(document);
                    let _ = encode(&expanded, &options);
                    crate::stack::drop_value_tree(expanded);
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
        let Ok(expected) = loads_decode(input, Schema::Yaml12) else {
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
        let reloaded = loads_decode(text, Schema::Yaml12).unwrap_or_else(|e| {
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
    /// The grammar and the stream-level rules are the parser's, so any
    /// disagreement panics, in either direction, with one exception: the
    /// decoder refusing an alias bomb at its node limit, which the plain
    /// composer accepts (see [`is_node_limit_error`]).
    ///
    /// Composed under the decoder's data rules, as an annotated load composes
    /// (see [`DataRules`]), the composer has no exception left: it must reject
    /// exactly what the decoder rejects, with the same error at the same
    /// position, with complex keys allowed and rejected alike.
    pub fn reader_differential(input: &str) {
        for reject_complex_keys in [false, true] {
            check_same_verdict_under_data_rules(input, reject_complex_keys);
        }

        let decoded = loads_decode(input, Schema::Yaml12);
        let composed = compose_all(input, ParseOptions::for_schema(Schema::Yaml12));

        match (decoded, composed) {
            (Ok(documents), Ok(roots)) => {
                check_same_data(input, &documents, &roots);
                // As deep as the input nests, or deeper once aliases expand,
                // so freed without recursing.
                documents
                    .into_iter()
                    .for_each(crate::stack::drop_value_tree);
            }
            (Err(_), Err(_)) => {}
            // Not a disagreement: the decoder expands aliases as it reads and
            // gives up past its node limit, while the composer keeps an alias
            // as a node and only its consumers read through it, under limits of
            // their own. So the composer accepts every such document.
            (Err(error), Ok(_)) if is_node_limit_error(&error) => {}
            (Err(error), Ok(roots)) => panic!(
                "the composer accepts YAML the decoder rejects\n  input:    {input:?}\n  decoder:  {error}\n  composer: {} document(s)",
                roots.len()
            ),
            (Ok(documents), Err(error)) => panic!(
                "the decoder accepts YAML the composer rejects\n  input:    {input:?}\n  decoder:  {} document(s)\n  composer: {error}",
                documents.len()
            ),
        }
    }

    /// Assert the composer, under the decoder's data rules, accepts what the
    /// decoder accepts and rejects the rest with the decoder's own error: the
    /// same kind and message at the same position.
    fn check_same_verdict_under_data_rules(input: &str, reject_complex_keys: bool) {
        let decoded = loads_decode_rejecting(input, Schema::Yaml12, reject_complex_keys);
        let rules = DataRules {
            reject_complex_keys,
        };
        let composed = compose_all_data(input, ParseOptions::for_schema(Schema::Yaml12), rules);

        match (decoded, composed) {
            // The decoded documents nest as deep as the input does, or deeper
            // once aliases expand, so they are freed without recursing.
            (Ok(documents), Ok(_)) => documents
                .into_iter()
                .for_each(crate::stack::drop_value_tree),
            (Err(decoded), Err(composed)) => assert!(
                decoded.kind == composed.kind
                    && decoded.message == composed.message
                    && decoded.span == composed.span,
                "the readers reject with different errors under the data rules\n  input:    {input:?}\n  complex keys rejected: {reject_complex_keys}\n  decoder:  {:?} {decoded}\n  composer: {:?} {composed}",
                decoded.kind,
                composed.kind,
            ),
            (Err(error), Ok(roots)) => panic!(
                "the composer accepts under the data rules what the decoder rejects\n  input:    {input:?}\n  complex keys rejected: {reject_complex_keys}\n  decoder:  {error}\n  composer: {} document(s)",
                roots.len()
            ),
            (Ok(documents), Err(error)) => panic!(
                "the decoder accepts what the composer rejects under the data rules\n  input:    {input:?}\n  complex keys rejected: {reject_complex_keys}\n  decoder:  {} document(s)\n  composer: {error}",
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

    /// Assert the composed `roots` hold what the decoder read into `decoded`:
    /// as many documents, each with the same data.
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
            let composed = match composed_data(root) {
                ComposedData::Data(value) => value,
                // Nothing faithful to compare; see the variant.
                ComposedData::TooLarge => continue,
            };
            assert!(
                values_equiv(expected, &composed),
                "the readers disagree on the data of document {document}\n  input:    {input:?}\n  decoder:  {expected:?}\n  composer: {composed:?}"
            );
            // Aliases nest it deeper than the input; free it without
            // recursing.
            crate::stack::drop_value_tree(composed);
        }
    }

    /// What [`composed_data`] made of a composed document.
    enum ComposedData {
        /// The document's data, comparable with the decoder's.
        Data(crate::decode::Value<'static>),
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
    /// What it compares, under the YAML 1.2 core schema, or the schema the
    /// document's own `%YAML` directive picks, as the decoder picks it per
    /// document:
    ///
    /// - Scalar typing, through the same resolver with the tag the node
    ///   resolves to, as `node_to_python` resolves it. A tagged empty node
    ///   resolves its tag against empty content, as both readers do.
    /// - Key order and duplicate keys: every pair is kept in source order, as
    ///   the decoder keeps it. Last-wins for a repeated key happens later, in
    ///   the Python layer, for both readers alike.
    /// - Aliases, resolved through the round-trip [`AnchorMap`], the one
    ///   `to_dict` and the annotated path use, and written out in full.
    /// - Merge keys: which keys are merge keys is decided by the composer
    ///   side's own rule (`is_ast_merge_key`); the merge itself then runs
    ///   through the decoder's `apply_merge_keys`. So this compares where the
    ///   readers see a merge, not two merge implementations.
    /// - Custom tags, which the decoder keeps as `Value::Tagged`, named by
    ///   what they resolve to under the document's `%TAG` directives, as the
    ///   decoder names them. This compares which tag a node carries, not how
    ///   the source spells it.
    ///
    /// What it leaves out by design:
    ///
    /// - Documents past [`MAX_COMPOSED_NODES`] ([`ComposedData::TooLarge`]).
    /// - Timestamps, comments, styles and spans: not data, or off by default.
    ///
    /// [`AnchorMap`]: crate::roundtrip::anchors::AnchorMap
    fn composed_data(root: &YamlNode) -> ComposedData {
        composed_data_capped(root, MAX_COMPOSED_NODES)
    }

    /// [`composed_data`], building at most `node_cap` nodes.
    fn composed_data_capped(root: &YamlNode, node_cap: usize) -> ComposedData {
        let anchors = build_anchor_map(std::slice::from_ref(root));
        let mut reader = ComposedReader {
            anchors: &anchors,
            schema: root.document_schema(Schema::Yaml12),
            nodes_left: node_cap,
            saw_merge: false,
        };

        let mut value = reader.value(root);
        if reader.nodes_left == 0 {
            // What was read up to the cap can nest as deep as aliases took
            // it; free it without recursing.
            crate::stack::drop_value_tree(value);
            return ComposedData::TooLarge;
        }

        if reader.saw_merge {
            crate::decode::merge::apply_merge_keys(&mut value, crate::decode::HandledTags::None);
        }
        ComposedData::Data(value)
    }

    /// The walk behind [`composed_data`], with what it learns on the way.
    struct ComposedReader<'a> {
        anchors: &'a AnchorMap<'a>,
        /// The schema the document reads under.
        schema: Schema,
        /// Nodes the walk may still produce, out of the cap it was given.
        nodes_left: usize,
        /// Whether a merge key turned up, so the merge pass has work to do.
        saw_merge: bool,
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
                    YamlNodeKind::Null => match node.resolved_tag() {
                        Some(tag) => resolved(self.schema.resolve(
                            "",
                            crate::scanner::ScalarStyle::Plain,
                            Some(tag),
                        )),
                        None => Value::Null,
                    },
                    YamlNodeKind::Scalar(text, style) => {
                        resolved(self.schema.resolve(text, *style, node.resolved_tag()))
                    }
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

        /// The data a mapping key holds. A merge key becomes the decoder's
        /// merge marker, so the merge pass treats it as the decoder's would.
        fn key(&mut self, key: &YamlNode) -> crate::decode::Value<'static> {
            if crate::roundtrip::value::is_ast_merge_key(key, self.anchors) {
                self.saw_merge = true;
                return crate::decode::merge::merge_key_marker();
            }
            self.value(key)
        }

        /// The data an alias refers to: its definition's, written out again.
        /// The node cap bounds an alias bomb.
        fn alias(&mut self, alias: &YamlNode) -> crate::decode::Value<'static> {
            // The composer rejects an alias to no anchor, so this holds.
            let Some(target) = self.anchors.definition(alias) else {
                return crate::decode::Value::Null;
            };
            // The alias itself is no node of its own: its target counts.
            self.nodes_left += 1;
            self.value(target)
        }

        /// Wrap `value` in the tag `node` resolves to when it is a custom one,
        /// as the decoder keeps it. A core tag is already reflected in the
        /// value.
        fn with_custom_tag(
            &self,
            node: &YamlNode,
            value: crate::decode::Value<'static>,
        ) -> crate::decode::Value<'static> {
            match node.resolved_tag() {
                Some(tag) if crate::decode::is_custom_tag(tag) => {
                    crate::decode::Value::Tagged(tag.to_owned(), Box::new(value))
                }
                _ => value,
            }
        }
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

    /// Event check: the parser's events for `input` must be well-formed
    /// under both readings (see [`read_events`] for what is checked), and
    /// the reading must change nothing but what is let through. PyYAML's
    /// lenient flow indentation only switches off a few scanner errors, so an
    /// input the strict reading accepts reads as the same events under it.
    ///
    /// The decoder behind `loads` must accept what the events accept, and
    /// reject the rest with the same error at the same position. The one
    /// exception is an alias bomb, which only the decoder counts (see
    /// [`is_node_limit_error`]).
    pub fn events(input: &str) {
        let strict = read_events(input, ParseOptions::default());
        let lenient = read_events(input, ParseOptions::for_schema(Schema::Yaml11PyYaml));
        if let Ok(events) = &strict {
            match lenient {
                Ok(lenient) => assert_eq!(
                    events, &lenient,
                    "the readings read different events\n  input: {input:?}"
                ),
                Err(error) => panic!(
                    "the lenient reading rejects what the strict one accepts\n  input: {input:?}\n  lenient: {error}"
                ),
            }
        }

        match (strict, loads_decode(input, Schema::Yaml12)) {
            // The documents nest as deep as the input does, or deeper once
            // aliases expand, so they are freed without recursing.
            (Ok(_), Ok(documents)) => documents
                .into_iter()
                .for_each(crate::stack::drop_value_tree),
            (_, Err(decoded)) if is_node_limit_error(&decoded) => {}
            (Err(read), Err(decoded)) => assert!(
                read.message == decoded.message && read.span == decoded.span,
                "the events and the decoder reject differently\n  input:   {input:?}\n  events:  {read}\n  decoder: {decoded}"
            ),
            (Err(read), Ok(documents)) => panic!(
                "the decoder accepts what the events reject\n  input:   {input:?}\n  events:  {read}\n  decoder: {} document(s)",
                documents.len()
            ),
            (Ok(_), Err(decoded)) => panic!(
                "the decoder rejects what the events accept\n  input:   {input:?}\n  decoder: {decoded}"
            ),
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
        let Ok(documents) = loads_decode(input, Schema::Yaml12) else {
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
        let Ok(documents) = loads_decode(input, Schema::Yaml12) else {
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

        match value.resolved() {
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
        // The emitter takes trees built from Python, which share no node, so
        // the aliases are written out first.
        let expanded = crate::stack::expand_value_tree(document);
        let emitted = encode(&expanded, options);
        crate::stack::drop_value_tree(expanded);
        let text = std::str::from_utf8(&emitted).unwrap_or_else(|e| {
            panic!("dumps emitted invalid UTF-8\n  options:  {options:?}\n  input:    {input:?}\n  error:    {e}")
        });
        let reparsed = loads_decode(text, Schema::Yaml12).unwrap_or_else(|e| {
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

    /// Structural equality of two decoded `Value` trees, identical to its
    /// `PartialEq` except that two NaN floats compare equal. NaN arises
    /// from `.nan` and never round-trips under `==` (`NaN != NaN`), so without
    /// this every NaN-bearing document would be a spurious differential finding.
    fn values_equiv(a: &crate::decode::Value<'_>, b: &crate::decode::Value<'_>) -> bool {
        use crate::decode::Value::{
            BigInt, Bool, Float, Int, Mapping, Null, Sequence, String as Str, Tagged,
        };
        // A shared node (an anchor or an alias) is the node it shares.
        match (a.resolved(), b.resolved()) {
            (Null, Null) => true,
            (Bool(x), Bool(y)) => x == y,
            (Int(x), Int(y)) => x == y,
            (BigInt(x), BigInt(y)) => x == y,
            // f64 `==` already treats +0.0 and -0.0 as equal (the right call: a
            // sign flip on zero is not data loss); only NaN needs special care.
            (Float(x), Float(y)) => x == y || (x.is_nan() && y.is_nan()),
            (Str(x), Str(y)) => x == y,
            // Collections nest as deep as the input does, or deeper once
            // aliases expand, so each level grows the stack on demand. See
            // [`crate::stack`].
            (Sequence(x), Sequence(y)) => crate::stack::guard(|| {
                x.len() == y.len() && x.iter().zip(y).all(|(p, q)| values_equiv(p, q))
            }),
            (Mapping(x), Mapping(y)) => crate::stack::guard(|| {
                x.len() == y.len()
                    && x.iter()
                        .zip(y)
                        .all(|((pk, pv), (qk, qv))| values_equiv(pk, qk) && values_equiv(pv, qv))
            }),
            (Tagged(tx, vx), Tagged(ty, vy)) => {
                tx == ty && crate::stack::guard(|| values_equiv(vx, vy))
            }
            _ => false,
        }
    }

    #[cfg(test)]
    mod tests {
        use super::{composed_data_capped, ComposedData};
        use crate::roundtrip::composer::compose_all;

        #[test]
        fn a_document_past_the_node_cap_is_too_large_to_compare() {
            // The cap counts every node, the decoder's limit only alias
            // copies, so a document the decoder accepts can pass the cap.
            // Reaching it must read as "too large", never as data.
            let roots = compose_all("[a, b, c]\n", Default::default()).unwrap();

            assert!(matches!(
                composed_data_capped(&roots[0], 2),
                ComposedData::TooLarge
            ));
            assert!(matches!(
                composed_data_capped(&roots[0], 100),
                ComposedData::Data(_)
            ));
        }

        #[test]
        fn a_deep_document_cut_at_the_node_cap_is_freed_on_a_small_stack() {
            // Each anchor nests the one before, so the cap is reached some
            // 1,400 levels into the data: what was read up to there is
            // freed without recursing.
            let mut input = String::from("a0: &a0 [x]\n");
            for level in 1..2000 {
                input.push_str(&format!("a{level}: &a{level} [*a{}]\n", level - 1));
            }
            let roots = compose_all(&input, Default::default()).unwrap();

            std::thread::Builder::new()
                .stack_size(128 * 1024)
                .spawn(move || {
                    assert!(matches!(
                        composed_data_capped(&roots[0], 1_000_000),
                        ComposedData::TooLarge
                    ));
                })
                .unwrap()
                .join()
                .unwrap();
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
    fn reader_differential_compares_a_deep_alias_chain_on_a_small_stack() {
        // Each anchor nests the one before, so the data nests 1,000 levels
        // deep from a document that nests two: comparing and freeing it must
        // not recurse per level.
        let mut input = String::from("a0: &a0 [x]\n");
        for level in 1..1000 {
            input.push_str(&format!("a{level}: &a{level} [*a{}]\n", level - 1));
        }

        std::thread::Builder::new()
            .stack_size(256 * 1024)
            .spawn(move || crate::fuzz::reader_differential(&input))
            .unwrap()
            .join()
            .unwrap();
    }

    #[test]
    #[should_panic(expected = "the readers disagree on the data of document 0")]
    fn reader_differential_reports_different_data() {
        // The comparison is not vacuous: two documents that differ in one
        // scalar are a finding.
        let decoded = crate::fuzz::loads_decode("a: 1\n", crate::resolver::Schema::Yaml12).unwrap();
        let composed =
            crate::roundtrip::composer::compose_all("a: 2\n", Default::default()).unwrap();
        crate::fuzz::check_same_data("a: 1\n", &decoded, &composed);
    }

    #[test]
    fn readers_reject_a_broken_stream_rule_alike() {
        // Each was once a class the composer accepted and the decoder did not.
        // With the rules shared, both readers reject each input with the same
        // message at the same position, on every composer entry point.
        use crate::roundtrip::composer::{
            compose_all, compose_all_with_source, compose_stream_with, compose_with_file_id,
        };

        for (input, message, line, column) in [
            // A malformed, repeated or dangling `%YAML` (9MMA, B63P, H7TQ,
            // MUS6/00, SF5V).
            (
                "%YAML 1.2\n",
                "directive must be followed by a document start (---)",
                0,
                0,
            ),
            (
                "%YAML 1.2\n...\n",
                "directive must be followed by a document start (---)",
                0,
                0,
            ),
            ("%YAML 1.2 foo\n---\n", "invalid %YAML directive", 0, 0),
            ("%YAML 1.1#x\n---\n", "invalid %YAML directive", 0, 0),
            (
                "%YAML 1.2\n%YAML 1.2\n---\n",
                "duplicate %YAML directive",
                1,
                0,
            ),
            // A run of other directives with no document after it.
            (
                "%TAG !e! tag:example.com,2000:\n",
                "directive must be followed by a document start (---)",
                0,
                0,
            ),
            (
                "%FOO\n",
                "directive must be followed by a document start (---)",
                0,
                0,
            ),
            (
                "a\n...\n%FOO\n",
                "directive must be followed by a document start (---)",
                2,
                0,
            ),
            // A `%TAG` handle used past its document (QLJ7), or never defined.
            (
                "%TAG !e! tag:example.com,2000:\n--- !e!a 1\n--- !e!b 2\n",
                "undefined tag handle: !e!",
                2,
                4,
            ),
            ("!e!x a\n", "undefined tag handle: !e!", 0, 0),
            (
                "%TAG !e! tag:a:\n%TAG !e! tag:b:\n--- !e!x 1\n",
                "duplicate %TAG directive for handle '!e!'",
                1,
                0,
            ),
            // Content after a complete root (BD7L, TD5N, BS4K, GT5M, KS4U).
            ("- a\nb: c\n", "trailing content after document", 1, 0),
            ("a # note\nb\n", "trailing content after document", 1, 0),
            ("[a]\nb\n", "trailing content after document", 1, 0),
            ("--- [a]\nb\n", "trailing content after document", 1, 0),
            ("[a]\n: v\n", "trailing content after document", 1, 0),
            // A directive after document content with no `...` before it, which
            // the scanner already rejects for both readers.
            (
                "{a: 1}\n%FOO\n---\nb\n",
                "a directive must start the stream or follow a document-end marker (...)",
                1,
                0,
            ),
        ] {
            let decoded = crate::fuzz::loads_decode(input, crate::resolver::Schema::Yaml12)
                .expect_err("the decoder rejects it");
            assert_eq!(
                (
                    decoded.message.as_str(),
                    decoded.span.line,
                    decoded.span.column
                ),
                (message, line, column),
                "decoder, {input:?}"
            );

            let options = crate::parser::ParseOptions::default();
            for (entry_point, composed) in [
                ("compose_all", compose_all(input, options).map(|_| ())),
                (
                    "compose_stream_with",
                    compose_stream_with(input, options).map(|_| ()),
                ),
                (
                    "compose_all_with_source",
                    compose_all_with_source(input, options).map(|_| ()),
                ),
                (
                    "compose_with_file_id",
                    compose_with_file_id(input, 1, options).map(|_| ()),
                ),
            ] {
                let error = composed.expect_err("the composer rejects it");
                assert_eq!(
                    (error.message.as_str(), error.span.line, error.span.column),
                    (message, line, column),
                    "{entry_point}, {input:?}"
                );
            }

            crate::fuzz::reader_differential(input);
        }
    }

    /// A billion laughs: `levels` anchors, each a flow sequence of `width`
    /// aliases to the one before.
    fn alias_bomb(levels: usize, width: usize) -> String {
        let mut input = String::from("a0: &a0 lol\n");
        for level in 1..=levels {
            let aliases = vec![format!("*a{}", level - 1); width].join(", ");
            input.push_str(&format!("a{level}: &a{level} [{aliases}]\n"));
        }
        input
    }

    #[test]
    fn readers_refuse_an_alias_bomb_alike_under_the_data_rules() {
        // The plain composer keeps each alias as a reference and accepts these;
        // under the data rules it refuses them at the alias where the decoder
        // does, before anything is expanded.
        use crate::roundtrip::composer::{compose_all_data, compose_data};
        use crate::roundtrip::data_rules::DataRules;

        let in_a_key = alias_bomb(9, 9) + "? *a9\n: v\n";
        let in_a_second_document = String::from("ok: 1\n---\n") + &alias_bomb(9, 9);
        let doubling = (1..=40).fold(String::from("l0: &l0 {x: 1}\n"), |input, level| {
            input
                + &format!(
                    "l{level}: &l{level} {{a: *l{}, b: *l{}}}\n",
                    level - 1,
                    level - 1
                )
        });
        for input in [alias_bomb(9, 9), in_a_key, in_a_second_document, doubling] {
            let decoded = crate::fuzz::loads_decode(&input, crate::resolver::Schema::Yaml12)
                .expect_err("the decoder refuses it");
            assert!(crate::fuzz::is_node_limit_error(&decoded), "{input:?}");

            let options = crate::parser::ParseOptions::default();
            let rules = DataRules::default();
            for composed in [
                compose_data(&input, options, rules).map(|_| ()),
                compose_all_data(&input, options, rules).map(|_| ()),
            ] {
                let error = composed.expect_err("the composer refuses it");
                assert_eq!(
                    (error.kind, error.message.as_str(), error.span),
                    (decoded.kind, decoded.message.as_str(), decoded.span),
                    "{input:?}"
                );
            }
        }
    }

    #[test]
    fn readers_draw_the_alias_budget_at_the_same_node() {
        // The decoder accepts an expansion of exactly `MAX_NODES` and refuses
        // one node more, so the composer must count every node the decoder
        // counts. This one counts a custom tag (a node of its own in the
        // decoder's value) and an alias whose name is defined again inside the
        // same anchored node (the alias keeps meaning the first definition).
        // Padded with plain scalars, so few aliases reach the budget.
        let padding = 9_990;
        let unit = format!("u: &u [*x, &x !t [1, 2], *x{}]\n", ", 0".repeat(padding));
        // The first `*x` charges 1, the second 4 (`!t`, its sequence, and two
        // scalars), and the anchored sequence `u` holds 1 + 1 + 4 + 4 nodes and
        // its padding.
        let (charged, unit_nodes) = (1 + 4, 10 + padding);
        let aliases = (crate::decode::MAX_NODES - charged) / unit_nodes;
        let ones = crate::decode::MAX_NODES - charged - aliases * unit_nodes;

        let stream = |extra: usize| {
            // `*o` charges a single node; `x` holds four by the end of `u`.
            let mut input = String::from("x: &x 1\no: &o 1\n");
            input.push_str(&unit);
            input.push_str("all:\n");
            input.push_str(&"- *u\n".repeat(aliases));
            input.push_str(&"- *o\n".repeat(ones + extra));
            input
        };

        let at_the_budget = stream(0);
        crate::fuzz::loads_decode(&at_the_budget, crate::resolver::Schema::Yaml12)
            .expect("the decoder accepts exactly the budget");
        crate::fuzz::reader_differential(&at_the_budget);

        let past_the_budget = stream(1);
        crate::fuzz::loads_decode(&past_the_budget, crate::resolver::Schema::Yaml12)
            .expect_err("the decoder refuses one node more");
        crate::fuzz::reader_differential(&past_the_budget);
    }

    #[test]
    fn readers_count_a_merge_marker_as_two_nodes() {
        // A plain `<<` or a scalar tagged `!!merge` is a merge marker wherever
        // it stands, and the decoder holds it as a tagged value: two nodes. An
        // anchored sequence of markers makes the difference add up quickly.
        let pairs = 4_999;
        let unit = format!("m: &m [{}]\n", vec!["<<, !!merge x"; pairs].join(", "));
        // The sequence itself, and two nodes for each of its markers.
        let unit_nodes = 1 + 2 * 2 * pairs;
        let aliases = crate::decode::MAX_NODES / unit_nodes;
        let ones = crate::decode::MAX_NODES - aliases * unit_nodes;

        let stream = |extra: usize| {
            let mut input = String::from("o: &o 1\n");
            input.push_str(&unit);
            input.push_str("all:\n");
            input.push_str(&"- *m\n".repeat(aliases));
            input.push_str(&"- *o\n".repeat(ones + extra));
            input
        };

        let at_the_budget = stream(0);
        crate::fuzz::loads_decode(&at_the_budget, crate::resolver::Schema::Yaml12)
            .expect("the decoder accepts exactly the budget");
        crate::fuzz::reader_differential(&at_the_budget);

        let past_the_budget = stream(1);
        crate::fuzz::loads_decode(&past_the_budget, crate::resolver::Schema::Yaml12)
            .expect_err("the decoder refuses one node more");
        crate::fuzz::reader_differential(&past_the_budget);
    }

    #[test]
    fn readers_refuse_a_complex_key_alike_under_the_data_rules() {
        // The decoder judges a key by the value it reads: an alias stands for
        // what its anchor held when the alias was read, and a custom tag is
        // transparent, so a tagged collection is refused too. The error points
        // at the key's first event, its anchor or tag when it has one.
        use crate::decode::DecodeErrorKind;
        use crate::roundtrip::composer::compose_data;
        use crate::roundtrip::data_rules::DataRules;

        for (input, rejected_at) in [
            ("{a: 1}: b\n", Some((0, 0))),
            ("a: 1\n? [1, 2]\n: v\n", Some((1, 0))),
            ("[{a: 1}: v]\n", Some((0, 1))),
            ("[&x {a: 1}: v]\n", Some((0, 1))),
            ("[? [1] : v]\n", Some((0, 1))),
            ("a: &a [1]\n? *a\n: v\n", Some((1, 0))),
            ("a: &a [1]\n? *a\n: &a 1\n", Some((1, 0))),
            ("a: &a 1\n? *a\n: &a [1]\n", None),
            ("!!map {a: 1}: v\n", Some((0, 0))),
            ("!t {a: 1}: v\n", Some((0, 0))),
            ("a: &a !t [1]\n? *a\n: v\n", Some((1, 0))),
            ("!t k: v\n", None),
            (
                "%TAG !e! tag:yaml.org,2002:\n--- {!e!map {a: 1}: v}\n",
                Some((1, 5)),
            ),
            ("a: 1\n", None),
        ] {
            let options = crate::parser::ParseOptions::default();
            let rejected = DataRules {
                reject_complex_keys: true,
            };
            let composed = compose_data(input, options, rejected);
            match rejected_at {
                Some((line, column)) => {
                    let error = composed.expect_err(input);
                    assert_eq!(error.kind, DecodeErrorKind::ComplexKey, "{input:?}");
                    assert_eq!(
                        (error.span.line, error.span.column),
                        (line, column),
                        "{input:?}"
                    );
                    // So does the offset, where the key starts, not at its
                    // `:` (`{a: 1}: b` is reported at 0, not 6).
                    let line_start: usize = input
                        .split_inclusive('\n')
                        .take(line as usize)
                        .map(str::len)
                        .sum();
                    assert_eq!(error.span.offset, line_start + column as usize, "{input:?}");
                }
                None => assert!(composed.is_ok(), "{input:?}: {composed:?}"),
            }

            // Allowed, every complex key composes.
            assert!(
                compose_data(input, options, DataRules::default()).is_ok(),
                "{input:?}"
            );
            crate::fuzz::reader_differential(input);
        }
    }

    #[test]
    fn reader_differential_agrees_on_a_merge_tag_under_yaml_1_2() {
        // Found by this target, and closed. An explicit `!!merge` key merges
        // under the 1.2 schema in both readers, as a plain `<<` does.
        use crate::decode::Value;
        use std::borrow::Cow;

        let key = |text: &'static str| Value::String(Cow::Borrowed(text));
        for (input, expected) in [
            (
                "!!merge <<: {a: 1}\n",
                Value::Mapping(vec![(key("a"), Value::Int(1))]),
            ),
            (
                "b: 2\n!!merge x: {a: 1}\n",
                Value::Mapping(vec![(key("b"), Value::Int(2)), (key("a"), Value::Int(1))]),
            ),
        ] {
            let decoded =
                crate::fuzz::loads_decode(input, crate::resolver::Schema::Yaml12).unwrap();
            assert_eq!(decoded, [expected], "{input:?}");

            crate::fuzz::reader_differential(input);
        }
    }

    #[test]
    fn reader_differential_agrees_that_a_tagged_collection_is_not_a_merge_key() {
        // Found by this target once no data class was left to hide it. A
        // `!!merge` tag on a collection key does not make it a merge key.
        for input in ["!!merge { 1:}:\na: b 2\n", "!!merge [x]: {a: 1}\nb: 2\n"] {
            crate::fuzz::reader_differential(input);
        }
    }

    #[test]
    fn reader_differential_agrees_on_an_alias_to_a_merge_key() {
        // An alias key is the node it refers to, so `? *m` merges when `&m`
        // anchors a merge key, written plain or by tag.
        for input in [
            "k: &m <<\n? *m\n: {a: 1}\n",
            "k: &m !!merge x\n? *m\n: {a: 1}\n",
        ] {
            crate::fuzz::reader_differential(input);
        }
    }

    #[test]
    fn reader_differential_agrees_on_a_tag_whose_handle_a_directive_redefines() {
        // Found by this target, and closed. With its handle redefined, `!!int`
        // is a custom tag and `!int` or `!e!int` the core int one. Both readers
        // resolve a tag by what it expands to, not by its spelling.
        use crate::decode::Value;
        use std::borrow::Cow;

        let custom = Value::Tagged(
            "tag:example.com,2000:int".to_owned(),
            Box::new(Value::String(Cow::Borrowed("5"))),
        );
        for (input, expected) in [
            ("%TAG !! tag:example.com,2000:\n--- !!int 5\n", custom),
            ("%TAG ! tag:yaml.org,2002:\n--- !int 5\n", Value::Int(5)),
            ("%TAG !e! tag:yaml.org,2002:\n--- !e!int 5\n", Value::Int(5)),
        ] {
            let decoded =
                crate::fuzz::loads_decode(input, crate::resolver::Schema::Yaml12).unwrap();
            assert_eq!(decoded, [expected], "{input:?}");

            crate::fuzz::reader_differential(input);
        }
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
    // Private test hooks that skip the cached source of an unmodified
    // round-trip document, so the test suite exercises the emitter.
    m.add_function(wrap_pyfunction!(ffi::dumps_from_tree, m)?)?;
    m.add_function(wrap_pyfunction!(ffi::dump_includes_map_from_tree, m)?)?;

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
