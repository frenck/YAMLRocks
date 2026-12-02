#![no_main]

use libfuzzer_sys::fuzz_target;

// Differential target for the pull parser, which no load path uses yet. For
// any text, the parser and today's pipeline behind `loads` (the old parser,
// the shared stream rules and the fast decoder) must both accept it, or both
// reject it with the same message at the same position, and the parser's
// events must be well-formed. Where both accept, they must read the same
// events (nodes, scalar styles and text, anchors, tags, aliases and document
// markers, compared in the YAML test suite's `test.event` format). The only
// exceptions are the constructs the decoder lets through and the parser
// rejects (a block sequence entry without its `-`, a flow entry without its
// `,`, a mapping key the scanner left without a mapping), and an alias bomb,
// which the decoder refuses at its node limit. See
// `_yamlrocks::fuzz::parser_differential`.
fuzz_target!(|data: &[u8]| {
    if let Ok(text) = std::str::from_utf8(data) {
        _yamlrocks::fuzz::parser_differential(text);
    }
});
