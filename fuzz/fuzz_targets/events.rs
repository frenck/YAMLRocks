#![no_main]

use libfuzzer_sys::fuzz_target;

// Target for the parser's events, the ones every load path reads. For any
// text, the events must be well-formed (every collection closes, a document
// holds one root, keys and values pair up, a `-` sits on a block sequence
// entry and nowhere else) under the strict reading and under PyYAML's lenient
// flow indentation, and an input the strict reading accepts must read as the
// same events under the lenient one. The fast decoder behind `loads` must
// accept what the events accept and reject the rest with the same error at the
// same position, except for an alias bomb, which only the decoder refuses at
// its node limit. See `_yamlrocks::fuzz::events`.
fuzz_target!(|data: &[u8]| {
    if let Ok(text) = std::str::from_utf8(data) {
        _yamlrocks::fuzz::events(text);
    }
});
