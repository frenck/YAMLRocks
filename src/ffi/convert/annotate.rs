use std::cell::RefCell;
use std::sync::atomic::{AtomicPtr, Ordering};
use std::sync::OnceLock;

use pyo3::prelude::*;
use pyo3::types::{PyDict, PyFloat, PyList, PyString, PyTuple, PyType};
use pyo3::{ffi, intern, IntoPyObjectExt};

use crate::ffi::types::{YAMLRocksAnnotatedDict, YAMLRocksAnnotatedList};
use crate::key_text::Reading;
use crate::resolver::{ResolvedValue, Schema};
use crate::roundtrip::anchors::AnchorMap;
use crate::roundtrip::read::{
    plain_timestamp, resolved_to_py, NodeReader, ObjectCache, Plain, Scalar, Sink,
};
use crate::roundtrip::YamlNode;
use crate::scanner::ScalarStyle;

use super::TagPolicy;

/// The annotated scalar classes, each cached with what the loader needs to
/// build an instance (see [`ScalarClass`]).
///
/// Filled with a check, then an import, then `set`, never `get_or_init`: the
/// import runs Python, and a thread blocked on a `OnceLock` initializer while
/// attached to the interpreter would deadlock against the thread doing the
/// import. Two threads may both import on first use; the first `set` wins.
static ANNOTATED_STR: OnceLock<ScalarClass> = OnceLock::new();
static ANNOTATED_INT: OnceLock<ScalarClass> = OnceLock::new();
static ANNOTATED_FLOAT: OnceLock<ScalarClass> = OnceLock::new();

/// The ten attributes every annotated scalar carries, in the order
/// [`ScalarClass::build`] takes their values. They are the slot names of
/// `YAMLRocksAnnotatedStr` and the instance `__dict__` keys of the int and
/// float classes.
const ATTRIBUTE_NAMES: [&str; 10] = [
    "__line__",
    "__column__",
    "__file__",
    "__end_line__",
    "__end_column__",
    "__style__",
    "__source_tag__",
    "__source_target__",
    "__offset__",
    "__end_offset__",
];

/// Where one annotated scalar class keeps its ten attributes.
enum AttributeStorage {
    /// In `__slots__`, the string class's layout. Each entry is the byte
    /// offset of the slot for the matching [`ATTRIBUTE_NAMES`] entry inside
    /// an instance, read from the class's own member descriptors.
    Slots([ffi::Py_ssize_t; 10]),
    /// In the instance `__dict__`, the layout of the int and float classes
    /// (CPython allows no `__slots__` on an `int` subclass). The names are
    /// the [`ATTRIBUTE_NAMES`], interned once.
    Dict([Py<PyString>; 10]),
}

/// One annotated scalar class, cached with what the loader needs to build an
/// instance without calling the class.
///
/// Calling the class runs its Python `__new__`, which costs a frame, an
/// eleven-argument tuple and ten attribute stores per value: several times
/// the price of the value itself, and the bulk of an annotated load. The
/// loader instead makes the bare value with the builtin base's `tp_new` and
/// stores the attributes itself, which is all that `__new__` does. The public
/// constructor stays as it is for hand-built values.
struct ScalarClass {
    /// The class, `YAMLRocksAnnotatedStr`, `YAMLRocksAnnotatedInt` or
    /// `YAMLRocksAnnotatedFloat`.
    class: Py<PyType>,
    /// `tp_new` of the builtin the class extends (`str`, `int` or `float`),
    /// which makes the bare value as an instance of the subclass it is given.
    base_new: ffi::newfunc,
    /// Where the class keeps the attributes.
    storage: AttributeStorage,
}

impl ScalarClass {
    /// The cached entry for `class_name`, importing it into `cell` on first use.
    fn cached<'c>(
        py: Python<'_>,
        cell: &'c OnceLock<ScalarClass>,
        class_name: &str,
    ) -> PyResult<&'c ScalarClass> {
        if cell.get().is_none() {
            let _ = cell.set(Self::import(py, class_name)?);
        }
        Ok(cell.get().expect("annotated scalar class cached"))
    }

    /// Look the class up in the `yamlrocks` package and work out its layout.
    fn import(py: Python<'_>, class_name: &str) -> PyResult<Self> {
        let class = py
            .import(intern!(py, "yamlrocks"))?
            .getattr(class_name)?
            .cast_into::<PyType>()?;

        let no_base_constructor = || {
            pyo3::exceptions::PyTypeError::new_err(format!("{class_name} has no base constructor"))
        };

        // SAFETY: `class` is a live type object. Its `tp_base` is null only
        // for `object` itself (someone replaced the class), which the check
        // refuses before the read of `tp_new`.
        let base_new = unsafe {
            let base = (*class.as_type_ptr()).tp_base;
            if base.is_null() {
                return Err(no_base_constructor());
            }
            (*base).tp_new
        }
        .ok_or_else(no_base_constructor)?;

        // A class that declares the attributes as `__slots__` holds a member
        // descriptor for each in its own `__dict__`; one that keeps them in
        // the instance `__dict__` holds none.
        let own_attributes = class.getattr(intern!(py, "__dict__"))?;
        let storage = if own_attributes.contains(ATTRIBUTE_NAMES[0])? {
            let mut offsets = [0; 10];
            for (offset, name) in offsets.iter_mut().zip(ATTRIBUTE_NAMES) {
                *offset = slot_offset(&own_attributes.get_item(name)?, &class, name)?;
            }
            AttributeStorage::Slots(offsets)
        } else {
            AttributeStorage::Dict(ATTRIBUTE_NAMES.map(|name| PyString::intern(py, name).unbind()))
        };

        Ok(Self {
            class: class.unbind(),
            base_new,
            storage,
        })
    }

    /// A new instance holding `value` (the text or the resolved number),
    /// with `attributes` in [`ATTRIBUTE_NAMES`] order.
    fn build<'py>(
        &self,
        py: Python<'py>,
        value: Bound<'py, PyAny>,
        attributes: [Bound<'py, PyAny>; 10],
    ) -> PyResult<Bound<'py, PyAny>> {
        let args = PyTuple::new(py, [value])?;

        // SAFETY: `base_new` is the `tp_new` of a base of `class`, which
        // accepts any subtype of its own type and returns a new reference
        // (or null with an exception set, which `from_owned_ptr_or_err`
        // turns into the error).
        let instance = unsafe {
            Bound::from_owned_ptr_or_err(
                py,
                (self.base_new)(
                    self.class.as_ptr().cast(),
                    args.as_ptr(),
                    std::ptr::null_mut(),
                ),
            )?
        };

        match &self.storage {
            AttributeStorage::Slots(offsets) => {
                // The offsets are those of `class`. A replaced class whose
                // base constructor hands back some other type would get them
                // written into an object they do not describe.
                if !instance.is_exact_instance(self.class.bind(py)) {
                    return Err(pyo3::exceptions::PyTypeError::new_err(format!(
                        "the base constructor of {} returned a {}",
                        self.class.bind(py).name()?,
                        instance.get_type().name()?,
                    )));
                }

                for (&offset, attribute) in offsets.iter().zip(attributes) {
                    // SAFETY: `offset` is the offset of an object slot that
                    // `class` declared itself (checked by `slot_offset`), and
                    // `instance` is an instance of exactly `class` (checked
                    // above), so the slot lies inside it. Storing the new
                    // reference hands its ownership to the instance. The slot
                    // is empty on a fresh allocation; releasing what it held
                    // only matters when a replaced class filled it already.
                    //
                    // The instance is tracked by the garbage collector from
                    // its allocation, so on a free-threaded build another
                    // thread can find it through `gc.get_objects()` and read
                    // a slot while this runs. CPython reads slots atomically,
                    // so the store is atomic too.
                    unsafe {
                        let slot = AtomicPtr::from_ptr(
                            instance
                                .as_ptr()
                                .cast::<u8>()
                                .offset(offset)
                                .cast::<*mut ffi::PyObject>(),
                        );
                        let previous = slot.load(Ordering::Relaxed);
                        slot.store(attribute.into_ptr(), Ordering::Release);
                        ffi::Py_XDECREF(previous);
                    }
                }
            }
            AttributeStorage::Dict(names) => {
                // Straight into the instance `__dict__`: the same result as
                // ten `setattr` calls (the class has no descriptor for any of
                // the names), without looking each name up on the class.
                let instance_dict = instance
                    .getattr(intern!(py, "__dict__"))?
                    .cast_into::<PyDict>()?;
                for (name, attribute) in names.iter().zip(attributes) {
                    instance_dict.set_item(name.bind(py), attribute)?;
                }
            }
        }
        Ok(instance)
    }
}

/// The byte offset of the object slot `name` inside an instance of `class`,
/// from `descriptor`, the member descriptor the class keeps for it. Refuses
/// anything but a writable object slot that `class` itself declared under
/// that name, so [`ScalarClass::build`] can store into the offset blindly.
fn slot_offset(
    descriptor: &Bound<'_, PyAny>,
    class: &Bound<'_, PyType>,
    name: &str,
) -> PyResult<ffi::Py_ssize_t> {
    let py = descriptor.py();
    let not_a_slot = || {
        let class_name = class
            .name()
            .map_or_else(|_| String::from("class"), |name| name.to_string());

        pyo3::exceptions::PyTypeError::new_err(format!(
            "{class_name}.{name} is not a writable object slot"
        ))
    };

    // A descriptor borrowed from another class carries that class's offset,
    // which may lie outside an instance of this one. Only a slot this class
    // declared itself, under this name, is known to fit.
    let declared_here = descriptor
        .getattr(intern!(py, "__objclass__"))
        .is_ok_and(|owner| owner.is(class))
        && descriptor
            .getattr(intern!(py, "__name__"))
            .and_then(|declared| declared.eq(name))
            .unwrap_or(false);

    if !declared_here {
        return Err(not_a_slot());
    }

    // SAFETY: the type check comes first, so the cast only ever reads a real
    // member descriptor, whose `d_member` points to the static definition
    // `type_new` made for the slot.
    unsafe {
        if ffi::Py_TYPE(descriptor.as_ptr()) != &raw mut ffi::PyMemberDescr_Type {
            return Err(not_a_slot());
        }
        let member = &*(*descriptor.as_ptr().cast::<ffi::PyMemberDescrObject>()).d_member;
        if member.type_code != ffi::Py_T_OBJECT_EX || member.flags & ffi::Py_READONLY != 0 {
            return Err(not_a_slot());
        }
        Ok(member.offset)
    }
}

/// The interned name of `style`, shared by every scalar written in it.
fn style_name(py: Python<'_>, style: ScalarStyle) -> &Bound<'_, PyString> {
    match style {
        ScalarStyle::Plain => intern!(py, "plain"),
        ScalarStyle::SingleQuoted => intern!(py, "single"),
        ScalarStyle::DoubleQuoted => intern!(py, "double"),
        ScalarStyle::Literal => intern!(py, "literal"),
        ScalarStyle::Folded => intern!(py, "folded"),
    }
}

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
    /// end byte offset).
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
    /// Where `node` was written, naming its file from `paths`. Borrowed: the
    /// file path is cloned only by the two container classes, which store an
    /// owned `String`; scalars share one Python string per file instead (see
    /// [`Annotated::file_name`]).
    fn of(node: &'n YamlNode, paths: &'n [Option<String>]) -> Self {
        Self {
            line: node.span.line + 1,
            column: node.span.column + 1,
            config_file: paths
                .get(node.span.file_id as usize)
                .and_then(Option::as_deref),
            end_line: node.end_line + 1,
            end_column: node.end_column + 1,
            offset: node.span.offset,
            end_offset: node.end_offset,
            source_tag: node.source_tag(),
            source_target: node.source_target(),
        }
    }
}

// -- AST -> annotated Python --

/// Annotated Python objects: mappings and sequences become
/// `YAMLRocksAnnotatedDict`/`YAMLRocksAnnotatedList` carrying their source
/// line/column and originating file, string scalars `YAMLRocksAnnotatedStr`,
/// and with `annotate_numbers` (`OPT_ANNOTATE_NUMBERS`) ints and floats
/// `YAMLRocksAnnotatedInt`/`Float`. Booleans and nulls stay plain.
struct Annotated<'p> {
    /// The files of the load, by file id. `None` for text that came from no
    /// file.
    paths: &'p [Option<String>],
    /// The Python string for each file of the load, by file id, made the
    /// first time a scalar from that file needs it. Every scalar of a file
    /// then shares one `__file__` object instead of carrying a copy.
    file_names: RefCell<Vec<Option<Py<PyString>>>>,
    /// The last line number handed out, with its Python int. Scalars arrive
    /// in document order and a key, its value and both their end lines are
    /// mostly on one line, so reusing that int spares most line allocations
    /// (CPython caches only the ints up to 256).
    last_line: RefCell<Option<(u32, Py<PyAny>)>>,
    annotate_numbers: bool,
}

impl Annotated<'_> {
    /// The shared `__file__` string of the file `node` was read from, or
    /// `None` when it came from none.
    fn file_name<'py>(&self, py: Python<'py>, node: &YamlNode) -> Option<Bound<'py, PyString>> {
        let file_id = node.span.file_id as usize;
        let path = self.paths.get(file_id)?.as_deref()?;
        let mut file_names = self.file_names.borrow_mut();
        if file_names.len() <= file_id {
            file_names.resize(file_id + 1, None);
        }
        let name = file_names[file_id].get_or_insert_with(|| PyString::new(py, path).unbind());
        Some(name.bind(py).clone())
    }

    /// The Python int for the 1-based line number `line`, shared with the
    /// previous call when that asked for the same line.
    fn line_number<'py>(&self, py: Python<'py>, line: u32) -> PyResult<Bound<'py, PyAny>> {
        let mut last_line = self.last_line.borrow_mut();
        if let Some((cached, number)) = last_line.as_ref() {
            if *cached == line {
                return Ok(number.bind(py).clone());
            }
        }
        let number = line.into_bound_py_any(py)?;
        *last_line = Some((line, number.clone().unbind()));
        Ok(number)
    }

    /// An instance of the annotated scalar class `class_name` (cached in
    /// `cell`) holding `value`, the scalar's text or its resolved number,
    /// for `node` written in `style`.
    fn annotated_scalar<'py>(
        &self,
        py: Python<'py>,
        cell: &OnceLock<ScalarClass>,
        class_name: &str,
        value: Bound<'py, PyAny>,
        node: &YamlNode,
        style: ScalarStyle,
    ) -> PyResult<Py<PyAny>> {
        let class = ScalarClass::cached(py, cell, class_name)?;
        let at = Location::of(node, self.paths);
        let attributes = [
            self.line_number(py, at.line)?,
            at.column.into_bound_py_any(py)?,
            self.file_name(py, node).into_bound_py_any(py)?,
            self.line_number(py, at.end_line)?,
            at.end_column.into_bound_py_any(py)?,
            style_name(py, style).clone().into_any(),
            at.source_tag.into_bound_py_any(py)?,
            at.source_target.into_bound_py_any(py)?,
            at.offset.into_bound_py_any(py)?,
            at.end_offset.into_bound_py_any(py)?,
        ];
        Ok(class.build(py, value, attributes)?.unbind())
    }
}

impl Sink for Annotated<'_> {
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
        // Where timestamps resolve, a plain untagged one is a plain
        // `date`/`datetime`. It is deliberately not annotated: `date`/
        // `datetime` cannot carry `__line__`, and the value matters more than
        // the location here (documented behavior).
        if let Some(ts) = plain_timestamp(value, style, node.resolved_tag(), resolve_timestamps) {
            return super::timestamp_to_py(py, &ts).map(Scalar::Unshared);
        }

        let annotated = match schema.resolve(value, style, node.resolved_tag()) {
            ResolvedValue::String(text) => self.annotated_scalar(
                py,
                &ANNOTATED_STR,
                "YAMLRocksAnnotatedStr",
                PyString::new(py, &text).into_any(),
                node,
                style,
            ),
            ResolvedValue::Int(int) if self.annotate_numbers => self.annotated_scalar(
                py,
                &ANNOTATED_INT,
                "YAMLRocksAnnotatedInt",
                int.into_bound_py_any(py)?,
                node,
                style,
            ),
            ResolvedValue::BigInt(literal) if self.annotate_numbers => self.annotated_scalar(
                py,
                &ANNOTATED_INT,
                "YAMLRocksAnnotatedInt",
                crate::ffi::py_int_from_literal(py, &literal)?.into_bound(py),
                node,
                style,
            ),
            ResolvedValue::Float(float) if self.annotate_numbers => self.annotated_scalar(
                py,
                &ANNOTATED_FLOAT,
                "YAMLRocksAnnotatedFloat",
                PyFloat::new(py, float).into_any(),
                node,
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
    paths: &[Option<String>],
    reading: Reading,
    tags: TagPolicy<'_, '_>,
    anchors: &AnchorMap<'_>,
    annotate_numbers: bool,
) -> PyResult<Py<PyAny>> {
    // The first use of a class imports it, which runs Python code. A scalar
    // can sit too deep for that (see `crate::stack::on_grown_segment`).
    ScalarClass::cached(py, &ANNOTATED_STR, "YAMLRocksAnnotatedStr")?;
    if annotate_numbers {
        ScalarClass::cached(py, &ANNOTATED_INT, "YAMLRocksAnnotatedInt")?;
        ScalarClass::cached(py, &ANNOTATED_FLOAT, "YAMLRocksAnnotatedFloat")?;
    }

    let sink = Annotated {
        paths,
        file_names: RefCell::new(Vec::new()),
        last_line: RefCell::new(None),
        annotate_numbers,
    };
    let mut cache = ObjectCache::new();
    NodeReader::with_tags(py, sink, reading, tags, anchors, &mut cache).read(node)
}

/// Convert an AST node into plain Python objects, applying custom tag
/// handling along the way. `anchors` resolves `*alias` nodes, which share
/// object identity with their anchor (see [`annotate_node`]).
pub fn node_to_python_with_tags(
    py: Python<'_>,
    node: &YamlNode,
    reading: Reading,
    tags: TagPolicy<'_, '_>,
    anchors: &AnchorMap<'_>,
) -> PyResult<Py<PyAny>> {
    let mut cache = ObjectCache::new();
    NodeReader::with_tags(py, Plain, reading, tags, anchors, &mut cache).read(node)
}
