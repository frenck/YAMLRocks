#!/bin/bash -eu
# Compile every libFuzzer target and copy the binaries to $OUT, as
# ClusterFuzzLite/OSS-Fuzz expect. base-builder-rust supplies cargo-fuzz and the
# RUSTFLAGS for the active sanitizer.
cd "$SRC/yamlrocks"

# Compile the PyO3 layer against the standalone CPython 3.12 installed in the
# Dockerfile; the base image's default Python is too old (PyList subclassing
# needs Py_3_12).
PYO3_PYTHON="$(uv python find 3.12)"
export PYO3_PYTHON

cargo fuzz build -O

# The release directory lives under a target-triple subdirectory; there is
# exactly one, so a glob resolves it without hardcoding the triple.
for target in fuzz/fuzz_targets/*.rs; do
    name="$(basename "${target%.*}")"
    cp fuzz/target/*/release/"${name}" "$OUT/"
done

# The load_paths target runs that Python, and the image that runs the targets
# does not have it. So package it next to the target, where the target looks for
# it, with the yamlrocks package and without the parts nothing here imports.
python_home="$("$PYO3_PYTHON" -c 'import sys; print(sys.base_prefix)')"
mkdir -p "$OUT/python"
tar -C "$python_home" -c \
    --exclude='test' --exclude='idlelib' --exclude='tkinter' --exclude='turtledemo' \
    --exclude='ensurepip' --exclude='lib2to3' --exclude='config-*' \
    --exclude='site-packages/*' --exclude='__pycache__' \
    lib/python3.12 lib/libpython3.12.so.1.0 \
    | tar -C "$OUT/python" -x
cp -r pysrc/yamlrocks "$OUT/python/lib/python3.12/site-packages/"
