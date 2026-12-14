//! Link the `load_paths` target against the Python it embeds.
//!
//! The extension module never links libpython itself, as the interpreter that
//! imports it brings the symbols. A target that is its own interpreter needs
//! the library, and needs to find it at run time.

use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-env-changed=PYO3_PYTHON");

    let python = std::env::var("PYO3_PYTHON").unwrap_or_else(|_| "python3".to_owned());
    let script = "import sys, sysconfig; \
        print(sys.base_prefix); \
        print(sysconfig.get_config_var('LIBDIR')); \
        print(sysconfig.get_config_var('LDVERSION'))";
    let output = Command::new(&python)
        .args(["-c", script])
        .output()
        .unwrap_or_else(|error| panic!("cannot run {python}: {error}"));
    assert!(output.status.success(), "{python} failed: {output:?}");

    let answers = String::from_utf8(output.stdout).expect("Python prints UTF-8");
    let [home, library_dir, version] = answers.lines().collect::<Vec<_>>()[..] else {
        panic!("unexpected answer from {python}: {answers:?}");
    };

    println!("cargo:rustc-env=FUZZ_PYTHON_HOME={home}");
    // `$ORIGIN` finds the copy `.clusterfuzzlite/build.sh` packages with the
    // target, the second path the Python it was built against.
    for argument in [
        format!("-L{library_dir}"),
        format!("-lpython{version}"),
        "-Wl,-rpath,$ORIGIN/python/lib".to_owned(),
        format!("-Wl,-rpath,{library_dir}"),
    ] {
        println!("cargo:rustc-link-arg-bin=load_paths={argument}");
    }
}
