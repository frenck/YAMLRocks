use std::sync::OnceLock;

use pyo3::prelude::*;
use pyo3::types::{PyDict, PyFloat, PyList};

use crate::ffi::types::{YAMLRocksAnnotatedDict, YAMLRocksAnnotatedList};
use crate::resolver::{ResolvedValue, Schema};
use crate::roundtrip::anchors::AnchorMap;
use crate::roundtrip::read::{
    plain_timestamp, resolved_to_py, NodeReader, ObjectCache, Plain, Scalar, Sink,
};
use crate::roundtrip::YamlNode;
use crate::scanner::ScalarStyle;

use super::TagPolicy;

/// Cached references to the pure-Python annotated-scalar classes.
///
/// Filled with a check, then an import, then `set`, never `get_or_init`: the
/// import runs Python, and a thread blocked on a `OnceLock` initializer while
/// attached to the interpreter would deadlock against the thread doing the
/// import. Two threads may both import on first use; the first `set` wins.
static ANNOTATED_STR: OnceLock<Py<PyAny>> = OnceLock::new();
static ANNOTATED_INT: OnceLock<Py<PyAny>> = OnceLock::new();
static ANNOTATED_FLOAT: OnceLock<Py<PyAny>> = OnceLock::new();

/// Where a node was written, as the annotated objects carry it.
struct Location<'n> {
    /// 1-based start line and column.
    line: u32,
    column: u32,
    /// The file the node was read from, for an include-aware load.
    config_file: Option<&'n str>,
    /// 1-based end position (just past the node's last character), mirroring
    /// PyYAML's `end_mark`, so consumers can report a full source span. Exact
    /// for quoted and escaped scalars (the composer derives it from the true
    /// end byte offset), unlike the comment walk's approximate end.
    end_line: u32,
    end_column: u32,
    /// 0-based source byte range. Exact (the scanner records each scalar's
    /// true end), so a consumer can slice the verbatim source bytes of a node.
    offset: usize,
    end_offset: usize,
    /// The config/custom tag that produced this node (`!secret`, `!env_var`,
    /// `!include*`, or a custom `!mytag`), and the directive argument it
    /// carried, for provenance.
    source_tag: Option<&'n str>,
    source_target: Option<&'n str>,
}

impl<'n> Location<'n> {
    /// Where `node` was written, naming its file from `paths`. Borrowed: a
    /// scalar only needs a `&str`, so the file path is cloned only by the two
    /// container classes, which store an owned `String`.
    fn of(node: &'n YamlNode, paths: &'n [String]) -> Self {
        Self {
            line: node.span.line + 1,
            column: node.span.column + 1,
            config_file: paths.get(node.span.file_id as usize).map(String::as_str),
            end_line: node.end_line + 1,
            end_column: node.end_column + 1,
            offset: node.span.offset,
            end_offset: node.end_offset,
            source_tag: node.source_tag(),
            source_target: node.source_target(),
        }
    }
}

/// Build an instance of the annotated scalar class `class_name` (cached in
/// `cell`) from `value`, the scalar's text or its already resolved number,
/// written at `at` in `style`.
fn annotated_scalar<'py>(
    py: Python<'py>,
    cell: &OnceLock<Py<PyAny>>,
    class_name: &str,
    value: impl IntoPyObject<'py>,
    at: &Location<'_>,
    style: ScalarStyle,
) -> PyResult<Py<PyAny>> {
    if cell.get().is_none() {
        let cls = py.import("yamlrocks")?.getattr(class_name)?.unbind();
        let _ = cell.set(cls);
    }
    let cls = cell.get().expect("annotated scalar class cached");
    Ok(cls
        .bind(py)
        .call1((
            value,
            at.line,
            at.column,
            at.config_file,
            at.end_line,
            at.end_column,
            style.name(),
            at.source_tag,
            at.source_target,
            at.offset,
            at.end_offset,
        ))?
        .unbind())
}

// -- AST -> annotated Python --

/// Annotated Python objects: mappings and sequences become
/// `YAMLRocksAnnotatedDict`/`YAMLRocksAnnotatedList` carrying their source
/// line/column and originating file, string scalars `YAMLRocksAnnotatedStr`,
/// and with `annotate_numbers` (`OPT_ANNOTATE_NUMBERS`) ints and floats
/// `YAMLRocksAnnotatedInt`/`Float`. Booleans and nulls stay plain.
struct Annotated<'p> {
    /// The files of the load, by file id.
    paths: &'p [String],
    annotate_numbers: bool,
}

impl Sink for Annotated<'_> {
    // Annotated mode holds the document to the decoder's data rules, which
    // already bound what a merge can copy.
    const CHARGES_MERGES: bool = false;

    fn mapping<'py>(&self, py: Python<'py>, node: &YamlNode) -> PyResult<Bound<'py, PyDict>> {
        let at = Location::of(node, self.paths);
        let init = PyClassInitializer::from(YAMLRocksAnnotatedDict {
            __line__: at.line,
            __column__: at.column,
            __file__: at.config_file.map(str::to_owned),
            __end_line__: at.end_line,
            __end_column__: at.end_column,
            __offset__: at.offset,
            __end_offset__: at.end_offset,
            __source_tag__: at.source_tag.map(str::to_owned),
            __source_target__: at.source_target.map(str::to_owned),
        });
        Ok(Bound::new(py, init)?.into_any().cast_into::<PyDict>()?)
    }

    fn sequence<'py>(&self, py: Python<'py>, node: &YamlNode) -> PyResult<Bound<'py, PyList>> {
        let at = Location::of(node, self.paths);
        let init = PyClassInitializer::from(YAMLRocksAnnotatedList {
            __line__: at.line,
            __column__: at.column,
            __file__: at.config_file.map(str::to_owned),
            __end_line__: at.end_line,
            __end_column__: at.end_column,
            __offset__: at.offset,
            __end_offset__: at.end_offset,
            __source_tag__: at.source_tag.map(str::to_owned),
            __source_target__: at.source_target.map(str::to_owned),
        });
        Ok(Bound::new(py, init)?.into_any().cast_into::<PyList>()?)
    }

    fn scalar(
        &self,
        py: Python<'_>,
        node: &YamlNode,
        value: &str,
        style: ScalarStyle,
        schema: Schema,
        resolve_timestamps: bool,
    ) -> PyResult<Scalar> {
        // Under PyYAML compat, a plain untagged timestamp resolves to a plain
        // `date`/`datetime`. It is deliberately not annotated: `date`/
        // `datetime` cannot carry `__line__`, and the value matters more than
        // the location here (documented behavior).
        if let Some(ts) = plain_timestamp(value, style, node.resolved_tag(), resolve_timestamps) {
            return super::timestamp_to_py(py, &ts).map(Scalar::Unshared);
        }

        let annotated = match schema.resolve(value, style, node.resolved_tag()) {
            ResolvedValue::String(text) => annotated_scalar(
                py,
                &ANNOTATED_STR,
                "YAMLRocksAnnotatedStr",
                text,
                &Location::of(node, self.paths),
                style,
            ),
            ResolvedValue::Int(int) if self.annotate_numbers => annotated_scalar(
                py,
                &ANNOTATED_INT,
                "YAMLRocksAnnotatedInt",
                int,
                &Location::of(node, self.paths),
                style,
            ),
            ResolvedValue::BigInt(literal) if self.annotate_numbers => annotated_scalar(
                py,
                &ANNOTATED_INT,
                "YAMLRocksAnnotatedInt",
                crate::ffi::py_int_from_literal(py, &literal)?,
                &Location::of(node, self.paths),
                style,
            ),
            ResolvedValue::Float(float) if self.annotate_numbers => annotated_scalar(
                py,
                &ANNOTATED_FLOAT,
                "YAMLRocksAnnotatedFloat",
                PyFloat::new(py, float),
                &Location::of(node, self.paths),
                style,
            ),
            plain => resolved_to_py(py, plain),
        };
        annotated.map(Scalar::Object)
    }
}

/// Convert a round-trip AST node into annotated Python objects (see
/// [`Annotated`]), applying custom tag handling along the way.
///
/// Aliases share object identity with their anchor (PyYAML's behavior): a
/// `*alias` yields the same Python object the `&anchor` produced, so mutating
/// one is seen through all references.
pub fn annotate_node(
    py: Python<'_>,
    node: &YamlNode,
    paths: &[String],
    schema: Schema,
    tags: TagPolicy<'_, '_>,
    anchors: &AnchorMap<'_>,
    annotate_numbers: bool,
) -> PyResult<Py<PyAny>> {
    let sink = Annotated {
        paths,
        annotate_numbers,
    };
    let mut cache = ObjectCache::new();
    NodeReader::with_tags(py, sink, schema, tags, anchors, &mut cache).read(node)
}

/// Convert an AST node into plain Python objects, applying custom tag
/// handling along the way. `anchors` resolves `*alias` nodes, which share
/// object identity with their anchor (see [`annotate_node`]).
pub fn node_to_python_with_tags(
    py: Python<'_>,
    node: &YamlNode,
    schema: Schema,
    tags: TagPolicy<'_, '_>,
    anchors: &AnchorMap<'_>,
) -> PyResult<Py<PyAny>> {
    let mut cache = ObjectCache::new();
    NodeReader::with_tags(py, Plain, schema, tags, anchors, &mut cache).read(node)
}
