#![no_main]

use libfuzzer_sys::fuzz_target;

// Differential target for the pull decoder, the one behind `loads`. For
// any text, it and the old decoder, kept as the oracle, must both accept it and
// build the same documents and warnings, or both reject it with the same
// error at the same position. Checked under the default options, under every
// option on, and under one combination of the full option matrix (schema,
// duplicate keys, complex keys, timestamps, single document, warnings) picked
// by a hash of the input. The only exceptions are the constructs only the
// pull parser rejects (a block sequence entry without its `-`, a flow entry
// without its `,`, a mapping key the scanner left without a mapping). See
// `_yamlrocks::fuzz::decode_differential`.
fuzz_target!(|data: &[u8]| {
    if let Ok(text) = std::str::from_utf8(data) {
        _yamlrocks::fuzz::decode_differential(text);
    }
});
