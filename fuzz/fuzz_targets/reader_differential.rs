#![no_main]

use libfuzzer_sys::fuzz_target;

// Differential target for the two readers. The fast decoder (behind `loads`)
// and the round-trip composer (behind round-trip, annotated, include, secret
// and env-var loads) each read the event stream on their own. For any text, it
// asserts both accept it or both reject it, and that when both accept, every
// document holds the same data. The one exception is an alias bomb: the
// decoder refuses it at its node limit, the composer keeps the aliases as
// references and accepts it. See `_yamlrocks::fuzz::reader_differential`.
fuzz_target!(|data: &[u8]| {
    if let Ok(text) = std::str::from_utf8(data) {
        _yamlrocks::fuzz::reader_differential(text);
    }
});
