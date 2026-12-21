//! Python-facing value types exposed by the module: [`YAMLRocksTag`] for
//! custom-tagged values, and the [`YAMLRocksAnnotatedDict`]/[`YAMLRocksAnnotatedList`]
//! subclasses that carry source locations in annotated mode.

use pyo3::gc::{PyTraverseError, PyVisit};
use pyo3::prelude::*;
use pyo3::types::{PyDict, PyList, PyMapping, PyTuple};
use pyo3::{intern, PyTypeInfo};

use crate::roundtrip::ast::is_include_tag;

/// The pickled source-annotation state shared by `YAMLRocksAnnotatedDict` and
/// `YAMLRocksAnnotatedList`: `(line, column, file, end_line, end_column,
/// source_tag, source_target, offset, end_offset)`. Factored into an alias so
/// the `__setstate__` signature stays legible.
///
/// A Python subclass instance with attributes of its own appends its
/// `__dict__` as a tenth element; see [`reduce_state`] and [`restore_state`].
type AnnotationState = (
    u32,
    u32,
    Option<String>,
    u32,
    u32,
    Option<String>,
    Option<String>,
    usize,
    usize,
);

/// Number of fields in [`AnnotationState`], which is also the index of the
/// optional subclass `__dict__` that follows them in a pickled state.
const ANNOTATION_FIELDS: usize = 9;

/// The callable and arguments an annotated container reduces to: a rebuild
/// through `cls.__new__`, which never runs `__init__`.
///
/// Reducing to the type itself would call a subclass's `__init__` on every
/// copy and unpickle. An initializer that fills in defaults would then put
/// back an entry the original had deleted, or double the items of a list, and
/// one that needs arguments could not be rebuilt at all.
///
/// A subclass whose `__new__` takes arguments names them the way `pickle`
/// expects, with `__getnewargs_ex__` or `__getnewargs__`; both are honored, as
/// `object.__reduce_ex__` does. Our own classes define neither, and the
/// exact-type check spares them the two lookups.
fn rebuild_without_init<'py, T: PyTypeInfo>(
    slf: &Bound<'py, T>,
) -> PyResult<(Bound<'py, PyAny>, Bound<'py, PyTuple>)> {
    let py = slf.py();
    let copyreg = py.import(intern!(py, "copyreg"))?;
    let cls = slf.as_any().get_type();
    let subclass = !slf.as_any().is_exact_instance_of::<T>();

    if subclass {
        if let Some(hook) = slf.as_any().getattr_opt(intern!(py, "__getnewargs_ex__"))? {
            let (args, kwargs) = hook
                .call0()?
                .extract::<(Bound<'py, PyTuple>, Bound<'py, PyDict>)>()?;
            return Ok((
                copyreg.getattr(intern!(py, "__newobj_ex__"))?,
                (cls, args, kwargs).into_pyobject(py)?,
            ));
        }

        if let Some(hook) = slf.as_any().getattr_opt(intern!(py, "__getnewargs__"))? {
            let args = hook.call0()?.cast_into::<PyTuple>()?;
            let mut with_cls: Vec<Bound<'py, PyAny>> = vec![cls.into_any()];
            with_cls.extend(args.iter());
            return Ok((
                copyreg.getattr(intern!(py, "__newobj__"))?,
                PyTuple::new(py, with_cls)?,
            ));
        }
    }

    Ok((
        copyreg.getattr(intern!(py, "__newobj__"))?,
        (cls,).into_pyobject(py)?,
    ))
}

/// Build the `__reduce__` state for an annotated container: the annotation
/// fields, plus the instance `__dict__` when a Python subclass has put
/// attributes there.
///
/// Our own classes have no `__dict__`, so their state stays the plain
/// nine-tuple. The exact-type check keeps the common case free of a failing
/// attribute lookup.
fn reduce_state<'py, T: PyTypeInfo>(
    slf: &Bound<'py, T>,
    annotations: AnnotationState,
) -> PyResult<Bound<'py, PyTuple>> {
    let py = slf.py();
    let state = annotations.into_pyobject(py)?;
    if slf.as_any().is_exact_instance_of::<T>() {
        return Ok(state);
    }

    match slf.as_any().getattr_opt(intern!(py, "__dict__"))? {
        Some(instance_dict) if instance_dict.is_truthy()? => {
            let mut fields: Vec<Bound<'py, PyAny>> = state.iter().collect();
            fields.push(instance_dict);
            PyTuple::new(py, fields)
        }
        _ => Ok(state),
    }
}

/// Split a pickled state into the annotation fields and, when present, copy
/// the subclass attributes that [`reduce_state`] appended back into the
/// instance `__dict__`. A plain nine-tuple (our own classes, and every state
/// an older release pickled) restores the annotation fields alone.
fn restore_state(slf: &Bound<'_, PyAny>, state: &Bound<'_, PyTuple>) -> PyResult<AnnotationState> {
    let annotations = state
        .get_slice(0, ANNOTATION_FIELDS)
        .extract::<AnnotationState>()?;

    if state.len() > ANNOTATION_FIELDS {
        let instance_dict = slf.getattr(intern!(slf.py(), "__dict__"))?;
        instance_dict.cast::<PyDict>()?.update(
            &state
                .get_item(ANNOTATION_FIELDS)?
                .cast_into::<PyMapping>()?,
        )?;
    }
    Ok(annotations)
}

/// A custom-tagged YAML value, returned when `OPT_PASSTHROUGH_TAG` is set and
/// accepted by `dumps` to emit a `!tag value` back out.
///
/// Holds the original tag (e.g. `!mytag`) and the resolved inner `value`.
/// Neither changes after construction, so the class is frozen and reading it
/// never needs a borrow that could conflict.
#[pyclass(name = "YAMLRocksTag", frozen)]
#[derive(Debug, Clone)]
pub struct YAMLRocksTag {
    #[pyo3(get)]
    pub tag: String,
    #[pyo3(get)]
    pub value: Py<PyAny>,
}

#[pymethods]
impl YAMLRocksTag {
    #[new]
    fn new(tag: String, value: Py<PyAny>) -> Self {
        Self { tag, value }
    }

    fn __repr__(&self) -> String {
        format!("YAMLRocksTag('{}', ...)", self.tag)
    }

    /// Report the held value to the garbage collector, so a reference cycle
    /// through a tag (a value that reaches back to it, like a list the tag was
    /// later appended to) is collectable instead of leaking.
    ///
    /// No `__clear__` is needed, for the same reason a `tuple` has none: the tag
    /// is frozen and its value exists before the tag does, so any cycle through
    /// it also passes through a mutable object that the collector can clear.
    fn __traverse__(&self, visit: PyVisit<'_>) -> Result<(), PyTraverseError> {
        visit.call(&self.value)
    }
}

/// A `dict` subclass carrying source-location metadata (`__line__`,
/// `__column__`, `__file__`). Returned for mappings in annotated mode,
/// mirroring Home Assistant's `NodeDictClass`.
///
/// It is a genuine `dict` subclass: constructible (`YAMLRocksAnnotatedDict()`),
/// and round-trips through `copy`/`deepcopy`/`pickle` like any plain subclass,
/// so consumers (voluptuous's `data.__class__()`, `copy`, serializers) can use it
/// directly without converting to a built-in `dict` first. `module` is set so
/// pickle can locate the class by reference.
///
/// Every position attribute is writable, so code that builds a node by hand
/// can stamp a location on it, and the class is subclassable, so a consumer
/// can use its own named class (Home Assistant's `NodeDictClass`) on top of
/// it. A load always returns this class itself, never a subclass.
#[pyclass(
    name = "YAMLRocksAnnotatedDict",
    extends = PyDict,
    module = "yamlrocks",
    subclass
)]
#[derive(Debug, Clone)]
pub struct YAMLRocksAnnotatedDict {
    #[pyo3(get, set)]
    pub __line__: u32,
    #[pyo3(get, set)]
    pub __column__: u32,
    #[pyo3(get, set)]
    pub __file__: Option<String>,
    /// 1-based end position (just past the block's last character), mirroring
    /// PyYAML's `end_mark`. See [`crate::roundtrip::ast::YamlNode::end_line`].
    #[pyo3(get, set)]
    pub __end_line__: u32,
    #[pyo3(get, set)]
    pub __end_column__: u32,
    /// 0-based byte offset of this node's first source character. With
    /// [`__end_offset__`](Self::__end_offset__) it gives the exact source byte
    /// range, so the original bytes can be sliced directly.
    #[pyo3(get, set)]
    pub __offset__: usize,
    /// 0-based byte offset just past this node's last source character (exact,
    /// from the scanner's recorded end). See [`crate::roundtrip::ast::YamlNode`].
    #[pyo3(get, set)]
    pub __end_offset__: usize,
    /// The config/custom tag that produced this node (`!secret`, `!env_var`,
    /// `!include*`, or a custom `!mytag`), or `None`. See
    /// [`crate::roundtrip::ast::YamlNode::source_tag`].
    #[pyo3(get, set)]
    pub __source_tag__: Option<String>,
    /// The directive argument that produced this node (the secret name, include
    /// path, or env-var spec), or `None`. See
    /// [`crate::roundtrip::ast::YamlNode::source_target`].
    #[pyo3(get, set)]
    pub __source_target__: Option<String>,
}

#[pymethods]
impl YAMLRocksAnnotatedDict {
    /// Construct an empty annotated dict with default (zero) source locations.
    /// Extra arguments are accepted and ignored here; the inherited `dict`
    /// initializer populates the contents from them, so `type(d)(items)` works
    /// like any `dict` subclass, while voluptuous's no-argument
    /// `data.__class__()` yields an empty container with default annotations.
    #[new]
    #[pyo3(signature = (*_args, **_kwargs))]
    fn new(_args: &Bound<'_, PyTuple>, _kwargs: Option<&Bound<'_, PyDict>>) -> Self {
        Self {
            __line__: 0,
            __column__: 0,
            __file__: None,
            __end_line__: 0,
            __end_column__: 0,
            __offset__: 0,
            __end_offset__: 0,
            __source_tag__: None,
            __source_target__: None,
        }
    }

    /// A second name for [`__file__`](Self::__file__), matching the attribute
    /// Home Assistant's own node classes use. Reading or writing either name
    /// reads or writes the same value.
    #[getter(__config_file__)]
    fn config_file(&self) -> Option<String> {
        self.__file__.clone()
    }

    #[setter(__config_file__)]
    fn set_config_file(&mut self, config_file: Option<String>) {
        self.__file__ = config_file;
    }

    /// Whether this node's value was produced by a `!secret` directive.
    #[getter]
    fn is_secret(&self) -> bool {
        self.__source_tag__.as_deref() == Some("!secret")
    }

    /// Whether this node's value was produced by an `!env_var` directive.
    #[getter]
    fn is_env_var(&self) -> bool {
        self.__source_tag__.as_deref() == Some("!env_var")
    }

    /// Whether this node's value was produced by any `!include` directive.
    #[getter]
    fn is_include(&self) -> bool {
        is_include_tag(self.__source_tag__.as_deref())
    }

    /// Restore the source-location fields (and a subclass's own attributes)
    /// when unpickling or copying. The items are repopulated separately by the
    /// reduce protocol's dict-items iterator.
    fn __setstate__(slf: &Bound<'_, Self>, state: &Bound<'_, PyTuple>) -> PyResult<()> {
        let state = restore_state(slf.as_any(), state)?;
        let mut me = slf.try_borrow_mut()?;
        me.__line__ = state.0;
        me.__column__ = state.1;
        me.__file__ = state.2;
        me.__end_line__ = state.3;
        me.__end_column__ = state.4;
        me.__source_tag__ = state.5;
        me.__source_target__ = state.6;
        me.__offset__ = state.7;
        me.__end_offset__ = state.8;
        Ok(())
    }

    /// Drive `pickle` and, by fallback, `copy`/`deepcopy`: rebuild an empty
    /// object of the same type without running `__init__` (so a subclass comes
    /// back as that subclass, see [`rebuild_without_init`]), repopulate the entries through the dict-items
    /// iterator (so `copy` reuses values and `deepcopy` recurses into them), and
    /// restore the annotations via `__setstate__`.
    fn __reduce__(slf: &Bound<'_, Self>) -> PyResult<Py<PyAny>> {
        let py = slf.py();
        let annotations = {
            let me = slf.try_borrow()?;
            (
                me.__line__,
                me.__column__,
                me.__file__.clone(),
                me.__end_line__,
                me.__end_column__,
                me.__source_tag__.clone(),
                me.__source_target__.clone(),
                me.__offset__,
                me.__end_offset__,
            )
        };
        let state = reduce_state(slf, annotations)?;
        let items = slf.as_any().cast::<PyDict>()?.call_method0("items")?;
        let (rebuild, arguments) = rebuild_without_init(slf)?;
        let reduced = (rebuild, arguments, state, py.None(), items.try_iter()?);
        Ok(reduced.into_pyobject(py)?.into_any().unbind())
    }
}

/// A `list` subclass carrying source-location metadata, mirroring Home
/// Assistant's `NodeListClass`. Like [`YAMLRocksAnnotatedDict`], it is a genuine
/// `list` subclass: constructible, `copy`/`deepcopy`/`pickle`-able, writable,
/// and subclassable.
#[pyclass(
    name = "YAMLRocksAnnotatedList",
    extends = PyList,
    module = "yamlrocks",
    subclass
)]
#[derive(Debug, Clone)]
pub struct YAMLRocksAnnotatedList {
    #[pyo3(get, set)]
    pub __line__: u32,
    #[pyo3(get, set)]
    pub __column__: u32,
    #[pyo3(get, set)]
    pub __file__: Option<String>,
    /// 1-based end position (just past the block's last character), mirroring
    /// PyYAML's `end_mark`. See [`crate::roundtrip::ast::YamlNode::end_line`].
    #[pyo3(get, set)]
    pub __end_line__: u32,
    #[pyo3(get, set)]
    pub __end_column__: u32,
    /// 0-based byte offset of this node's first source character. With
    /// [`__end_offset__`](Self::__end_offset__) it gives the exact source byte
    /// range, so the original bytes can be sliced directly.
    #[pyo3(get, set)]
    pub __offset__: usize,
    /// 0-based byte offset just past this node's last source character (exact,
    /// from the scanner's recorded end). See [`crate::roundtrip::ast::YamlNode`].
    #[pyo3(get, set)]
    pub __end_offset__: usize,
    /// The config/custom tag that produced this node, or `None`. See
    /// [`crate::roundtrip::ast::YamlNode::source_tag`].
    #[pyo3(get, set)]
    pub __source_tag__: Option<String>,
    /// The directive argument that produced this node, or `None`. See
    /// [`crate::roundtrip::ast::YamlNode::source_target`].
    #[pyo3(get, set)]
    pub __source_target__: Option<String>,
}

#[pymethods]
impl YAMLRocksAnnotatedList {
    /// Construct an empty annotated list with default source locations. Extra
    /// arguments are accepted and ignored; the inherited `list` initializer
    /// populates from them.
    #[new]
    #[pyo3(signature = (*_args, **_kwargs))]
    fn new(_args: &Bound<'_, PyTuple>, _kwargs: Option<&Bound<'_, PyDict>>) -> Self {
        Self {
            __line__: 0,
            __column__: 0,
            __file__: None,
            __end_line__: 0,
            __end_column__: 0,
            __offset__: 0,
            __end_offset__: 0,
            __source_tag__: None,
            __source_target__: None,
        }
    }

    /// A second name for [`__file__`](Self::__file__), matching the attribute
    /// Home Assistant's own node classes use. Reading or writing either name
    /// reads or writes the same value.
    #[getter(__config_file__)]
    fn config_file(&self) -> Option<String> {
        self.__file__.clone()
    }

    #[setter(__config_file__)]
    fn set_config_file(&mut self, config_file: Option<String>) {
        self.__file__ = config_file;
    }

    /// Whether this node's value was produced by a `!secret` directive.
    #[getter]
    fn is_secret(&self) -> bool {
        self.__source_tag__.as_deref() == Some("!secret")
    }

    /// Whether this node's value was produced by an `!env_var` directive.
    #[getter]
    fn is_env_var(&self) -> bool {
        self.__source_tag__.as_deref() == Some("!env_var")
    }

    /// Whether this node's value was produced by any `!include` directive.
    #[getter]
    fn is_include(&self) -> bool {
        is_include_tag(self.__source_tag__.as_deref())
    }

    /// Restore the source-location fields (and a subclass's own attributes)
    /// when unpickling or copying.
    fn __setstate__(slf: &Bound<'_, Self>, state: &Bound<'_, PyTuple>) -> PyResult<()> {
        let state = restore_state(slf.as_any(), state)?;
        let mut me = slf.try_borrow_mut()?;
        me.__line__ = state.0;
        me.__column__ = state.1;
        me.__file__ = state.2;
        me.__end_line__ = state.3;
        me.__end_column__ = state.4;
        me.__source_tag__ = state.5;
        me.__source_target__ = state.6;
        me.__offset__ = state.7;
        me.__end_offset__ = state.8;
        Ok(())
    }

    /// Drive `pickle`/`copy`/`deepcopy`: rebuild empty as the object's own
    /// type without running `__init__`, repopulate through the list-items iterator, restore annotations
    /// via `__setstate__`.
    fn __reduce__(slf: &Bound<'_, Self>) -> PyResult<Py<PyAny>> {
        let py = slf.py();
        let annotations = {
            let me = slf.try_borrow()?;
            (
                me.__line__,
                me.__column__,
                me.__file__.clone(),
                me.__end_line__,
                me.__end_column__,
                me.__source_tag__.clone(),
                me.__source_target__.clone(),
                me.__offset__,
                me.__end_offset__,
            )
        };
        let state = reduce_state(slf, annotations)?;
        let (rebuild, arguments) = rebuild_without_init(slf)?;
        let reduced = (
            rebuild,
            arguments,
            state,
            slf.as_any().cast::<PyList>()?.try_iter()?,
            py.None(),
        );
        Ok(reduced.into_pyobject(py)?.into_any().unbind())
    }
}
