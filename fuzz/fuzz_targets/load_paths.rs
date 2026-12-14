#![no_main]

use std::path::PathBuf;

use libfuzzer_sys::fuzz_target;

#[cfg(leak_sanitizer)]
extern "C" {
    fn __lsan_disable();
    fn __lsan_enable();
}

// Differential target for the ways to load data. It runs the real
// `yamlrocks.loads` and `loads_all` in an embedded Python: plain, annotated,
// with secrets on, and round-trip. Each builds its Python objects with code of
// its own, which no other target reaches. For any text, they must accept and
// reject alike, and read the same data. What it compares, and which known
// differences it leaves out, is in `load_paths.py`.
fuzz_target!(
    init: {
        // PyO3 and Python keep some memory they allocate while starting for
        // good. Only what a load leaks is a finding.
        #[cfg(leak_sanitizer)]
        unsafe {
            __lsan_disable()
        };
        _yamlrocks::fuzz::start_python(include_str!("../load_paths.py"), &python_home());
        #[cfg(leak_sanitizer)]
        unsafe {
            __lsan_enable()
        };
    },
    |data: &[u8]| {
        if let Ok(text) = std::str::from_utf8(data) {
            _yamlrocks::fuzz::load_paths(text);
        }
    }
);

/// The Python the target runs: the one packaged next to it, where
/// ClusterFuzzLite runs it, or else the one it was built against.
fn python_home() -> PathBuf {
    let packaged = std::env::current_exe()
        .ok()
        .and_then(|target| Some(target.parent()?.join("python")))
        .filter(|home| home.is_dir());
    packaged.unwrap_or_else(|| PathBuf::from(env!("FUZZ_PYTHON_HOME")))
}
