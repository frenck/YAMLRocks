use std::sync::OnceLock;

use pyo3::prelude::*;
use pyo3::types::{PyDict, PyFloat, PyList};

use crate::ffi::types::{YAMLRocksAnnotatedDict, YAMLRocksAnnotatedList};
use crate::resolver::{ResolvedValue, Schema};
use crate::roundtrip::anchors::AnchorMap;
use crate::roundtrip::value::{
    is_ast_merge_key, is_literal_merge_key_text, key_is_collection, mapping_has_merge_key,
    merge_converted_into, node_to_python_cached, node_to_python_key, store_preserved_merge,
    MergeBudget, ObjectCache,
};
use crate::roundtrip::{YamlNode, YamlNodeKind};
use crate::scanner::ScalarStyle;

use super::decode::resolve_tagged;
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

/// Build an annotated number (`YAMLRocksAnnotatedInt`/`Float`) from an already
/// resolved Python `value`, carrying the same source metadata as an annotated
/// string. Used only when `OPT_ANNOTATE_NUMBERS` is set.
#[allow(clippy::too_many_arguments)]
fn annotated_number(
    py: Python<'_>,
    cell: &OnceLock<Py<PyAny>>,
    class_name: &str,
    value: Py<PyAny>,
    line: u32,
    column: u32,
    config_file: Option<&str>,
    end_line: u32,
    end_column: u32,
    style: &str,
    source_tag: Option<&str>,
    source_target: Option<&str>,
    offset: usize,
    end_offset: usize,
) -> PyResult<Py<PyAny>> {
    if cell.get().is_none() {
        let cls = py.import("yamlrocks")?.getattr(class_name)?.unbind();
        let _ = cell.set(cls);
    }
    let cls = cell.get().expect("annotated number class cached");
    Ok(cls
        .bind(py)
        .call1((
            value,
            line,
            column,
            config_file,
            end_line,
            end_column,
            style,
            source_tag,
            source_target,
            offset,
            end_offset,
        ))?
        .unbind())
}

#[allow(clippy::too_many_arguments)]
fn annotated_str(
    py: Python<'_>,
    value: &str,
    line: u32,
    column: u32,
    config_file: Option<&str>,
    end_line: u32,
    end_column: u32,
    style: &str,
    source_tag: Option<&str>,
    source_target: Option<&str>,
    offset: usize,
    end_offset: usize,
) -> PyResult<Py<PyAny>> {
    if ANNOTATED_STR.get().is_none() {
        let cls = py
            .import("yamlrocks")?
            .getattr("YAMLRocksAnnotatedStr")?
            .unbind();
        let _ = ANNOTATED_STR.set(cls);
    }
    let cls = ANNOTATED_STR.get().expect("YAMLRocksAnnotatedStr cached");
    Ok(cls
        .bind(py)
        .call1((
            value,
            line,
            column,
            config_file,
            end_line,
            end_column,
            style,
            source_tag,
            source_target,
            offset,
            end_offset,
        ))?
        .unbind())
}

// -- AST -> annotated Python --

/// Recursively convert a round-trip AST node into annotated Python objects.
/// Mappings and sequences become `YAMLRocksAnnotatedDict`/`YAMLRocksAnnotatedList` carrying their
/// source line/column and originating file; scalars resolve to plain values.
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
    let mut cache = ObjectCache::new();
    annotate_node_cached(
        py,
        node,
        paths,
        schema,
        tags,
        anchors,
        annotate_numbers,
        &mut cache,
    )
}

#[allow(clippy::too_many_arguments)]
fn annotate_node_cached(
    py: Python<'_>,
    node: &YamlNode,
    paths: &[String],
    schema: Schema,
    tags: TagPolicy<'_, '_>,
    anchors: &AnchorMap<'_>,
    annotate_numbers: bool,
    cache: &mut ObjectCache,
) -> PyResult<Py<PyAny>> {
    // Grow the native stack on demand so a deeply nested document (bounded by the
    // parser's `MAX_DEPTH`) cannot overflow a small thread stack during the
    // annotated walk; the recursion re-enters here at each level. See
    // [`crate::stack`].
    crate::stack::guard(|| {
        annotate_node_cached_inner(
            py,
            node,
            paths,
            schema,
            tags,
            anchors,
            annotate_numbers,
            cache,
        )
    })
}

#[allow(clippy::too_many_arguments)]
fn annotate_node_cached_inner(
    py: Python<'_>,
    node: &YamlNode,
    paths: &[String],
    schema: Schema,
    tags: TagPolicy<'_, '_>,
    anchors: &AnchorMap<'_>,
    annotate_numbers: bool,
    cache: &mut ObjectCache,
) -> PyResult<Py<PyAny>> {
    // An alias resolves to its anchor's existing object (the same instance),
    // never a fresh one. The cache usually holds it by the time the alias is
    // reached; the expanded definition is the fallback for when it does not (a
    // value converted before its key, or an invalid forward reference).
    if let YamlNodeKind::Alias(_) = &node.kind {
        let Some((definition, target)) = anchors.resolve(node) else {
            return Ok(py.None());
        };
        if let Some(obj) = cache.get(&definition) {
            return Ok(obj.clone_ref(py));
        }
        // The expansion is a clone, which `definition_of` does not recognise for a
        // redefined name. Record the object here, so the next alias of this
        // definition gets the same instance and a tag handler runs once.
        let obj = annotate_node_cached(
            py,
            target,
            paths,
            schema,
            tags,
            anchors,
            annotate_numbers,
            cache,
        )?;
        cache.insert(definition, obj.clone_ref(py));
        return Ok(obj);
    }

    // A definition an alias already converted (a key anchored after the value
    // that refers to it) is that same object, not a second one.
    // Unless an alias limit cut its expansion short: what the alias left behind
    // may then be truncated, and the definition is built whole instead.
    let definition = anchors.definition_of(node);
    let reusable = definition.filter(|&id| anchors.expansion_is_whole(id));
    if let Some(obj) = reusable.and_then(|id| cache.get(&id)) {
        return Ok(obj.clone_ref(py));
    }

    // Borrow the file path and provenance tags: the scalar branch only needs a
    // `&str`, so cloning per node would heap-allocate a filename for every
    // scalar just to borrow it. Only the two container branches store an owned
    // `String` in their pyclass, and they clone locally.
    let config_file = paths.get(node.span.file_id as usize).map(String::as_str);
    let line = node.span.line + 1;
    let column = node.span.column + 1;
    // 1-based end position (just past the node's last character), mirroring
    // PyYAML's `end_mark`, so consumers can report a full source span. Exact for
    // quoted and escaped scalars (the composer derives it from the true end byte
    // offset), unlike the comment walk's approximate end.
    let end_line = node.end_line + 1;
    let end_column = node.end_column + 1;
    // 0-based source byte range. Exact (the scanner records each scalar's true
    // end), so a consumer can slice the verbatim source bytes of a node.
    let offset = node.span.offset;
    let end_offset = node.end_offset;
    // The config/custom tag that produced this node (`!secret`, `!env_var`,
    // `!include*`, or a custom `!mytag`), and the directive argument it carried,
    // for provenance.
    let source_tag = node.source_tag();
    let source_target = node.source_target();

    let obj = match &node.kind {
        YamlNodeKind::Mapping(pairs) => {
            let init = PyClassInitializer::from(YAMLRocksAnnotatedDict {
                __line__: line,
                __column__: column,
                __file__: config_file.map(str::to_owned),
                __end_line__: end_line,
                __end_column__: end_column,
                __offset__: offset,
                __end_offset__: end_offset,
                __source_tag__: source_tag.map(str::to_owned),
                __source_target__: source_target.map(str::to_owned),
            });
            let obj = Bound::new(py, init)?;
            let dict = obj.as_any().cast::<PyDict>()?;
            let has_merge = mapping_has_merge_key(pairs, anchors);
            let mut preserved_merge = false;
            for (key, val) in pairs {
                let py_val = annotate_node_cached(
                    py,
                    val,
                    paths,
                    schema,
                    tags,
                    anchors,
                    annotate_numbers,
                    cache,
                )?;
                // Apply a `<<` merge like the fast path, so annotated data reads
                // the same as `loads()`. The merged-in entries keep their own
                // annotations (they come from the source mapping's nodes).
                // No budget: annotated mode holds the document to the
                // decoder's data rules, which already bound what a merge can
                // copy.
                if has_merge && is_ast_merge_key(key, anchors) {
                    if let Some(preserve) = merge_converted_into(dict, py_val.bind(py), None)? {
                        let py_key = annotate_node_cached(
                            py,
                            key,
                            paths,
                            schema,
                            tags,
                            anchors,
                            annotate_numbers,
                            cache,
                        )?;
                        store_preserved_merge(
                            dict,
                            py_key.into_bound(py),
                            preserve,
                            &mut preserved_merge,
                        )?;
                    }
                    continue;
                }
                // Annotate keys too, not just values: a string key becomes an
                // `YAMLRocksAnnotatedStr` carrying its own line/column/file, so callers can
                // point an error at the exact key. `YAMLRocksAnnotatedStr` is a `str`
                // subclass (hashable, equal to the plain string), so dict lookups
                // with a plain `str` keep working; non-string keys stay plain.
                // A collection key cannot be an (unhashable) annotated container;
                // render it as a hashable tuple (of tuples), matching the fast path.
                let py_key = if key_is_collection(key, anchors) {
                    // With a cache of its own: a key is converted plain, and a
                    // plain object must not stand in for a definition that is
                    // annotated or handed to a tag handler elsewhere.
                    node_to_python_key(
                        py,
                        key,
                        schema,
                        schema == Schema::Yaml11PyYaml,
                        anchors,
                        &mut ObjectCache::new(),
                    )?
                } else {
                    annotate_node_cached(
                        py,
                        key,
                        paths,
                        schema,
                        tags,
                        anchors,
                        annotate_numbers,
                        cache,
                    )?
                };
                dict.set_item(py_key, py_val)?;
                // An explicit `"<<"` overwrote the preserved slot; it is plain
                // data now, so later merges must not collect into it.
                if preserved_merge && is_literal_merge_key_text(key, anchors) {
                    preserved_merge = false;
                }
            }
            Ok(obj.into_any().unbind())
        }
        YamlNodeKind::Sequence(items) => {
            let init = PyClassInitializer::from(YAMLRocksAnnotatedList {
                __line__: line,
                __column__: column,
                __file__: config_file.map(str::to_owned),
                __end_line__: end_line,
                __end_column__: end_column,
                __offset__: offset,
                __end_offset__: end_offset,
                __source_tag__: source_tag.map(str::to_owned),
                __source_target__: source_target.map(str::to_owned),
            });
            let obj = Bound::new(py, init)?;
            let list = obj.as_any().cast::<PyList>()?;
            for item in items {
                list.append(annotate_node_cached(
                    py,
                    item,
                    paths,
                    schema,
                    tags,
                    anchors,
                    annotate_numbers,
                    cache,
                )?)?;
            }
            Ok(obj.into_any().unbind())
        }
        // String scalars become YAMLRocksAnnotatedStr (with the source location).
        // With OPT_ANNOTATE_NUMBERS, ints/floats are likewise annotated
        // (YAMLRocksAnnotatedInt/Float); otherwise, and for bool/null, they resolve
        // to plain Python values.
        YamlNodeKind::Scalar(value, style) => {
            // Under PyYAML compat, a plain untagged timestamp resolves to a plain
            // `date`/`datetime`. It is deliberately not annotated: `date`/
            // `datetime` cannot carry `__line__`, and the value matters more than
            // the location here (documented behavior).
            if schema == Schema::Yaml11PyYaml && *style == ScalarStyle::Plain && node.tag.is_none()
            {
                if let Some(ts) = crate::resolver::timestamp::parse(value) {
                    return crate::ffi::convert::timestamp_to_py(py, &ts);
                }
            }
            let resolved = schema.resolve(value, *style, node.resolved_tag());
            match resolved {
                ResolvedValue::String(s) => annotated_str(
                    py,
                    &s,
                    line,
                    column,
                    config_file,
                    end_line,
                    end_column,
                    style.name(),
                    source_tag,
                    source_target,
                    offset,
                    end_offset,
                ),
                ResolvedValue::Int(i) if annotate_numbers => annotated_number(
                    py,
                    &ANNOTATED_INT,
                    "YAMLRocksAnnotatedInt",
                    i.into_pyobject(py)?.into_any().unbind(),
                    line,
                    column,
                    config_file,
                    end_line,
                    end_column,
                    style.name(),
                    source_tag,
                    source_target,
                    offset,
                    end_offset,
                ),
                ResolvedValue::BigInt(literal) if annotate_numbers => annotated_number(
                    py,
                    &ANNOTATED_INT,
                    "YAMLRocksAnnotatedInt",
                    crate::ffi::py_int_from_literal(py, &literal)?,
                    line,
                    column,
                    config_file,
                    end_line,
                    end_column,
                    style.name(),
                    source_tag,
                    source_target,
                    offset,
                    end_offset,
                ),
                ResolvedValue::Float(f) if annotate_numbers => annotated_number(
                    py,
                    &ANNOTATED_FLOAT,
                    "YAMLRocksAnnotatedFloat",
                    PyFloat::new(py, f).into_any().unbind(),
                    line,
                    column,
                    config_file,
                    end_line,
                    end_column,
                    style.name(),
                    source_tag,
                    source_target,
                    offset,
                    end_offset,
                ),
                _ => node_to_python_cached(
                    py,
                    node,
                    schema,
                    schema == Schema::Yaml11PyYaml,
                    anchors,
                    cache,
                ),
            }
        }
        _ => node_to_python_cached(
            py,
            node,
            schema,
            schema == Schema::Yaml11PyYaml,
            anchors,
            cache,
        ),
    }?;

    let obj = apply_tag_policy(py, node, obj, tags)?;
    // Record this anchor's object so a later alias yields the same instance.
    if let Some(definition) = definition {
        cache.insert(definition, obj.clone_ref(py));
    }
    Ok(obj)
}

/// Recursively convert an AST node into plain Python objects, applying custom
/// tag handling along the way. `anchors` resolves `*alias` nodes, which share
/// object identity with their anchor (see [`annotate_node`]).
pub fn node_to_python_with_tags(
    py: Python<'_>,
    node: &YamlNode,
    schema: Schema,
    tags: TagPolicy<'_, '_>,
    anchors: &AnchorMap<'_>,
) -> PyResult<Py<PyAny>> {
    let mut cache = ObjectCache::new();
    node_to_python_with_tags_cached(py, node, schema, tags, anchors, &mut cache)
}

fn node_to_python_with_tags_cached(
    py: Python<'_>,
    node: &YamlNode,
    schema: Schema,
    tags: TagPolicy<'_, '_>,
    anchors: &AnchorMap<'_>,
    cache: &mut ObjectCache,
) -> PyResult<Py<PyAny>> {
    // Grow the native stack on demand so a deeply nested tree cannot overflow a
    // small thread stack; the recursion re-enters here per level. See
    // [`crate::stack`].
    crate::stack::guard(|| {
        node_to_python_with_tags_cached_inner(py, node, schema, tags, anchors, cache)
    })
}

fn node_to_python_with_tags_cached_inner(
    py: Python<'_>,
    node: &YamlNode,
    schema: Schema,
    tags: TagPolicy<'_, '_>,
    anchors: &AnchorMap<'_>,
    cache: &mut ObjectCache,
) -> PyResult<Py<PyAny>> {
    if let YamlNodeKind::Alias(_) = &node.kind {
        // The cache first, as `to_dict()` does: an expansion is drawn from the
        // read's alias budget, which a `<<` walk shares, and a converted
        // definition needs none.
        let Some(definition) = anchors.definition_id(node) else {
            return Ok(py.None());
        };
        if let Some(obj) = cache.get(&definition) {
            return Ok(obj.clone_ref(py));
        }
        let Some((_, target)) = anchors.resolve(node) else {
            return Ok(py.None());
        };
        // See `annotate_node_cached_inner`: record the fallback object under its
        // definition, so a tag handler runs once per definition.
        let obj = node_to_python_with_tags_cached(py, target, schema, tags, anchors, cache)?;
        cache.insert(definition, obj.clone_ref(py));
        return Ok(obj);
    }

    let definition = anchors.definition_of(node);
    let reusable = definition.filter(|&id| anchors.expansion_is_whole(id));
    if let Some(obj) = reusable.and_then(|id| cache.get(&id)) {
        return Ok(obj.clone_ref(py));
    }

    let obj = match &node.kind {
        YamlNodeKind::Sequence(items) => {
            let list = PyList::empty(py);
            for item in items {
                list.append(node_to_python_with_tags_cached(
                    py, item, schema, tags, anchors, cache,
                )?)?;
            }
            list.into_any().unbind()
        }
        YamlNodeKind::Mapping(pairs) => {
            let dict = PyDict::new(py);
            let has_merge = mapping_has_merge_key(pairs, anchors);
            let mut preserved_merge = false;
            for (key, val) in pairs {
                let py_val =
                    node_to_python_with_tags_cached(py, val, schema, tags, anchors, cache)?;
                if has_merge && is_ast_merge_key(key, anchors) {
                    // Charged as `to_dict()` charges it: unlike annotated
                    // mode, a tag-resolving load is only held to the
                    // decoder's data rules when it rejects complex keys.
                    let budget = MergeBudget { anchors, at: val };
                    if let Some(preserve) =
                        merge_converted_into(&dict, py_val.bind(py), Some(budget))?
                    {
                        let py_key =
                            node_to_python_with_tags_cached(py, key, schema, tags, anchors, cache)?;
                        store_preserved_merge(
                            &dict,
                            py_key.into_bound(py),
                            preserve,
                            &mut preserved_merge,
                        )?;
                    }
                    continue;
                }
                let py_key = if key_is_collection(key, anchors) {
                    // With a cache of its own: a key is converted plain, and a
                    // plain object must not stand in for a definition that is
                    // annotated or handed to a tag handler elsewhere.
                    node_to_python_key(
                        py,
                        key,
                        schema,
                        schema == Schema::Yaml11PyYaml,
                        anchors,
                        &mut ObjectCache::new(),
                    )?
                } else {
                    node_to_python_with_tags_cached(py, key, schema, tags, anchors, cache)?
                };
                dict.set_item(py_key, py_val)?;
                // An explicit `"<<"` overwrote the preserved slot; it is plain
                // data now, so later merges must not collect into it.
                if preserved_merge && is_literal_merge_key_text(key, anchors) {
                    preserved_merge = false;
                }
            }
            dict.into_any().unbind()
        }
        _ => node_to_python_cached(
            py,
            node,
            schema,
            schema == Schema::Yaml11PyYaml,
            anchors,
            cache,
        )?,
    };

    let obj = apply_tag_policy(py, node, obj, tags)?;
    if let Some(definition) = definition {
        cache.insert(definition, obj.clone_ref(py));
    }
    Ok(obj)
}

fn apply_tag_policy(
    py: Python<'_>,
    node: &YamlNode,
    obj: Py<PyAny>,
    tags: TagPolicy<'_, '_>,
) -> PyResult<Py<PyAny>> {
    let Some(tag) = node
        .resolved_tag()
        .filter(|tag| crate::decode::is_custom_tag(tag))
    else {
        return Ok(obj);
    };

    resolve_tagged(py, tag, obj, tags)
}
