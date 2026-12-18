pub(crate) mod convert;
pub(crate) mod errors;
mod represent;
mod types;

use std::collections::HashMap;
use std::path::PathBuf;

use pyo3::buffer::PyBuffer;
use pyo3::exceptions::{PyTypeError, PyValueError};
use pyo3::prelude::*;
use pyo3::types::{PyByteArray, PyBytes, PyDict, PyList, PyString};

use crate::decode;
use crate::encode::{self, EmitOptions, NullStyle};
use crate::include::{IncludeResolver, ResolveTags};
use crate::key_text::Reading;
use crate::parser::ParseOptions;
use crate::resolver::Schema;
use crate::roundtrip::data_rules::DataRules;
use crate::roundtrip::document::{read_document, YAMLRocksDocument, YAMLRocksDocumentView};
use crate::roundtrip::{composer, YamlNode};

use convert::{
    annotate_node, node_to_python_with_tags, python_to_value, value_to_python_stream,
    value_to_python_with, EncodeCtx, TagPolicy,
};
pub(crate) use convert::{int_literal, py_int_from_literal};
pub(crate) use represent::{descriptor_tag, parse_style, scalar_node, style_lossiness};
pub use represent::{YAMLRocksMapping, YAMLRocksScalar, YAMLRocksSequence};
pub use types::{YAMLRocksAnnotatedDict, YAMLRocksAnnotatedList, YAMLRocksTag};

#[derive(Clone, Copy)]
struct AstConvertOptions<'a, 'py> {
    /// The schema the load's options select, for a document without a
    /// `%YAML` directive of its own. The checks that cover every document
    /// of the stream start from it, and so does the conversion of the first
    /// document, which reads under its own directive when it has one.
    options_schema: Schema,
    /// Read a plain timestamp as a `date`/`datetime` (`OPT_TIMESTAMPS`, or
    /// implied by `OPT_PYYAML_COMPAT`).
    resolve_timestamps: bool,
    tag_policy: TagPolicy<'a, 'py>,
    /// Annotate numeric scalars (int/float) too, not just strings
    /// (`OPT_ANNOTATE_NUMBERS`).
    annotate_numbers: bool,
    /// Reject a collection used as a mapping key instead of converting it
    /// (`OPT_REJECT_COMPLEX_KEYS`).
    reject_complex_keys: bool,
}

/// How to handle an undefined config-tag reference (`!secret` or `!env_var`): by
/// default neither field is active and the resolver raises. `warn` (from the
/// `*_NOT_FOUND_WARN` flag) logs each miss and continues; `callback` (the
/// `on_missing_*` argument) is invoked per miss as `(name, file, line)`. Either
/// makes the resolver collect misses rather than raise; both can be active.
struct MissingRefPolicy<'py> {
    warn: bool,
    callback: Option<Bound<'py, PyAny>>,
}

impl MissingRefPolicy<'_> {
    /// Whether the resolver should collect (not raise on) the misses this policy
    /// governs.
    fn collect(&self) -> bool {
        self.warn || self.callback.is_some()
    }
}

/// The missing-reference policies for a single load, one per config tag that can
/// be downgraded from a hard error to a collected miss.
struct MissingPolicies<'py> {
    secret: MissingRefPolicy<'py>,
    env_var: MissingRefPolicy<'py>,
}

/// Report each gathered miss: invoke the callback (if any) and log a WARNING (if
/// the flag is set), in resolution order, with 1-based locations. `warn_message`
/// builds the log text for the specific tag kind from `(name, file, line)`.
fn dispatch_missing(
    py: Python<'_>,
    misses: Vec<crate::include::MissingReference>,
    policy: &MissingRefPolicy<'_>,
    warn_message: impl Fn(&str, &str, u32) -> String,
) -> PyResult<()> {
    for miss in misses {
        let file = miss.file.to_string_lossy();
        let line = miss.line + 1;
        if let Some(callback) = &policy.callback {
            callback.call1((&miss.name, file.as_ref(), line))?;
        }
        if policy.warn {
            errors::log_warning(py, &warn_message(&miss.name, &file, line));
        }
    }
    Ok(())
}

/// Drain and report both kinds of collected misses from a resolver: undefined
/// secrets, then undefined environment variables, each through its own policy.
fn report_missing_refs(
    py: Python<'_>,
    resolver: &mut IncludeResolver,
    missing: &MissingPolicies<'_>,
) -> PyResult<()> {
    dispatch_missing(
        py,
        resolver.take_missing_secrets(),
        &missing.secret,
        |name, file, line| {
            format!("secret '{name}' is not defined in any secrets.yaml at {file}:{line}")
        },
    )?;
    dispatch_missing(
        py,
        resolver.take_missing_env_vars(),
        &missing.env_var,
        |name, file, line| format!("environment variable '{name}' is not defined at {file}:{line}"),
    )
}

// Option flags for `loads`/`dumps`, grouped by concern. The values form a
// contiguous bit set, so a new flag simply appends at the next free bit. The
// mask is `u64` because there are more than 32 flags.

// -- Reading: schema and YAML version --

pub const OPT_YAML_1_1: u64 = 1 << 0;
/// Use PyYAML's deliberately off-spec boolean set instead of the literal YAML
/// 1.1 spec: `yes/no/on/off/true/false` (and their case variants) are booleans,
/// but bare `y`/`Y`/`n`/`N` stay plain strings. The real 1.1 spec makes `y`/`n`
/// booleans; PyYAML's resolver drops them, and the PyYAML-based ecosystem (Home
/// Assistant, ESPHoME, Ansible) relies on that. Implies the YAML 1.1 schema, so
/// it works on its own, and it carries through the migration paths
/// (`OPT_YAML_1_1_WARN`, `OPT_UPGRADE_1_1`) so they agree on what is a boolean.
pub const OPT_PYYAML_COMPAT: u64 = 1 << 1;
pub const OPT_UPGRADE_1_1: u64 = 1 << 2;
/// Log a diagnostic (on the `yamlrocks` logger) for every plain scalar that
/// resolves to a different type under YAML 1.1 than under 1.2 (yes/no booleans,
/// `0777` octals, sexagesimals, ...). A migration aid: only meaningful alongside
/// `OPT_YAML_1_1` or `OPT_UPGRADE_1_1`, and a no-op without them.
pub const OPT_YAML_1_1_WARN: u64 = 1 << 3;

// -- Reading: result shape --

pub const OPT_ROUND_TRIP: u64 = 1 << 4;
pub const OPT_ANNOTATED: u64 = 1 << 5;
/// In annotated mode (`OPT_ANNOTATED`), also annotate numeric scalars: integers
/// become `YAMLRocksAnnotatedInt` and floats `YAMLRocksAnnotatedFloat`, carrying the
/// same `__line__`/`__column__`/`__file__`/`__end_line__`/`__end_column__`/
/// `__style__` as annotated strings, so a validation error on a number can point
/// at its exact line. Off by default and a no-op without `OPT_ANNOTATED`.
///
/// The trade-off: an annotated number is a `int`/`float` *subclass*, so
/// `isinstance(x, int)`, equality, and arithmetic all behave normally, but
/// `type(x) is int` is no longer `True`, and each number carries a small boxing
/// cost. Booleans and `None` are never annotated (`bool`/`NoneType` cannot be
/// subclassed in Python), which matches PyYAML.
pub const OPT_ANNOTATE_NUMBERS: u64 = 1 << 6;

// -- Reading: includes --

pub const OPT_INCLUDES: u64 = 1 << 7;
/// Make the `!include_dir_*` tags descend into subdirectories (`os.walk`-style)
/// instead of reading only the top level. Off by default.
pub const OPT_INCLUDE_DIR_RECURSIVE: u64 = 1 << 8;

// -- Reading: config tags (secrets and environment variables) --

pub const OPT_SECRETS: u64 = 1 << 9;
pub const OPT_ENV_VAR: u64 = 1 << 10;
/// Downgrade an undefined `!secret` from a hard error to a logged, non-fatal
/// event: instead of raising `YAMLRocksSecretNotFoundError` on the first missing
/// secret, log a `WARNING` on the `yamlrocks` logger (with the secret name and
/// requesting file/line) and resolve that node to `None`, so a single pass
/// reports every miss. Off by default (real loading stays fail-fast), requires
/// `OPT_SECRETS`, and is the zero-code counterpart to the `on_missing_secret`
/// callback. Only "name not defined" downgrades; a malformed, non-mapping, or
/// recursive `secrets.yaml` still raises.
pub const OPT_SECRET_NOT_FOUND_WARN: u64 = 1 << 11;
/// Downgrade an undefined `!env_var` (a bare variable, with no default, that is
/// unset) from a hard error to a logged, non-fatal event: instead of raising
/// `YAMLRocksEnvVarError`, log a `WARNING` on the `yamlrocks` logger and resolve
/// that node to `None`, so one pass reports every miss. Off by default, requires
/// `OPT_ENV_VAR`, and is the counterpart to the `on_missing_env_var` callback. A
/// variable that supplies a default (`!env_var NAME fallback`) is never a miss.
pub const OPT_ENV_VAR_NOT_FOUND_WARN: u64 = 1 << 12;

// -- Reading: tags and keys --

pub const OPT_PASSTHROUGH_TAG: u64 = 1 << 13;
pub const OPT_DUPLICATE_KEYS_ERROR: u64 = 1 << 14;
/// Log a non-fatal diagnostic (on the `yamlrocks` logger) for every duplicate
/// mapping key, while still keeping the last value. The non-fatal counterpart to
/// `OPT_DUPLICATE_KEYS_ERROR`; ignored when that fatal flag is also set.
pub const OPT_DUPLICATE_KEYS_WARN: u64 = 1 << 15;
/// Reject a collection (mapping or sequence) used as a mapping key, raising
/// `YAMLRocksComplexKeyError` instead of converting it to a hashable Python value
/// (a `tuple`/`frozenset`). Off by default: a complex key is valid YAML (spec
/// Example 2.11), so the spec-compliant accept-and-convert behavior is the
/// default, and this flag is for a consumer whose data model is scalar-keyed (a
/// config loader, say) that wants to catch one early with a precise location. The
/// common trigger is an unquoted whole-value template, `key: {{ x }}`, which YAML
/// reads as a mapping used as a key. Applies to every load-to-Python path (fast,
/// annotated, tag-resolving) and inside `!include`d files; `OPT_ROUND_TRIP` is
/// unaffected, as it models source bytes rather than Python containers.
pub const OPT_REJECT_COMPLEX_KEYS: u64 = 1 << 16;

// -- Writing: layout --

pub const OPT_INDENT_2: u64 = 1 << 17;
pub const OPT_INDENT_4: u64 = 1 << 18;
/// Emit a block sequence that is a mapping value at its key's column (`key:` then
/// `- item` aligned with the key) instead of indenting it one level. The
/// "indentless" style of `kubectl` and much of the Kubernetes ecosystem.
/// yamlrocks indents by default, matching the dominant configuration style.
/// Affects `dumps()`; the round-trip path preserves each sequence's source layout.
pub const OPT_INDENTLESS_SEQUENCES: u64 = 1 << 19;
pub const OPT_FLOW_STYLE: u64 = 1 << 20;
pub const OPT_SORT_KEYS: u64 = 1 << 21;
pub const OPT_EXPLICIT_START: u64 = 1 << 22;
pub const OPT_EXPLICIT_END: u64 = 1 << 23;

// -- Writing: scalar style --

/// When a scalar must be quoted, use single quotes (`'...'`) instead of the
/// default double quotes (`"..."`). yamlrocks double-quotes by default, matching
/// the recommended style; single quotes avoid backslash escaping for values with
/// many backslashes (a regex or a Windows path, say). A value that cannot be
/// single-quoted (it contains a line break) still falls back to double quotes.
pub const OPT_SINGLE_QUOTES: u64 = 1 << 24;
/// Emit null values as the explicit `null` keyword instead of the default empty
/// node (`key:`). yamlrocks leaves nulls blank by default, matching the dominant
/// real-world configuration style; this flag opts into the explicit spelling,
/// which suits data/spec formats (OpenAPI, for instance) where `null` is idiomatic.
/// Affects `dumps()` and the round-trip emitter's edited-in nulls.
pub const OPT_NULL_AS_KEYWORD: u64 = 1 << 25;
/// Emit null values as the `~` indicator instead of the default empty node. `~`
/// is unambiguous in every position, so it is used verbatim everywhere. Affects
/// `dumps()` and the round-trip emitter's edited-in nulls. Mutually exclusive with
/// `OPT_NULL_AS_KEYWORD` (setting both is a `ValueError`).
pub const OPT_NULL_AS_TILDE: u64 = 1 << 26;

// -- Writing: type serialization --

pub const OPT_SERIALIZE_NUMPY: u64 = 1 << 27;
pub const OPT_PASSTHROUGH_DATETIME: u64 = 1 << 28;
pub const OPT_PASSTHROUGH_DATACLASS: u64 = 1 << 29;
pub const OPT_OMIT_MICROSECONDS: u64 = 1 << 30;
pub const OPT_NAIVE_UTC: u64 = 1 << 31;
pub const OPT_UTC_Z: u64 = 1 << 32;

/// Resolve a plain, untagged scalar matching a timestamp shape (`2024-01-15`,
/// `2024-01-15T13:30:45Z`) to a Python `date`/`datetime`, the way PyYAML does.
/// Off by default (YAML 1.2's core schema has no implicit timestamp type, so a
/// timestamp is a string). `OPT_PYYAML_COMPAT` implies this. Only plain scalars
/// resolve: a quoted `"2024-01-15"` stays a string.
pub const OPT_TIMESTAMPS: u64 = 1 << 33;

// -- Core functions --

#[pyfunction]
#[pyo3(signature = (data, /, *, option=None, include_dir=None, schema=None, schema_resolver=None, tag_handler=None, tags=None, root_path=None, on_missing_secret=None, on_missing_env_var=None))]
#[allow(clippy::too_many_arguments)]
pub fn loads(
    py: Python<'_>,
    data: &Bound<'_, PyAny>,
    option: Option<u64>,
    include_dir: Option<PathBuf>,
    schema: Option<Py<PyAny>>,
    schema_resolver: Option<Py<PyAny>>,
    tag_handler: Option<Py<PyAny>>,
    tags: Option<Py<PyAny>>,
    // The on-disk path the content was read from, when known (`load(path)`
    // passes it). Root nodes report it as their source file in annotated and
    // round-trip modes; `None` for genuinely in-memory input.
    root_path: Option<PathBuf>,
    // Called once per undefined `!secret` as `on_missing_secret(name, file, line)`
    // instead of raising, so the caller can gather every miss in one pass. The
    // node resolves to `None` and the load continues. Observe-only.
    on_missing_secret: Option<Py<PyAny>>,
    // The `!env_var` counterpart: called per undefined variable (no default) as
    // `on_missing_env_var(name, file, line)` instead of raising.
    on_missing_env_var: Option<Py<PyAny>>,
) -> PyResult<Py<PyAny>> {
    // `schema` is reserved for JSON Schema validation (see `validate_schema`,
    // applied below when provided). It is either a schema `dict` or the string
    // `"auto"`, in which case the in-file `# yaml-language-server: $schema=...`
    // directive is detected and resolved via `schema_resolver`.
    let input = extract_input(data)?;
    let schema = resolve_schema_arg(py, &input, schema.as_ref(), schema_resolver.as_ref())?;
    let opts = option.unwrap_or(0);

    let upgrade = opts & OPT_UPGRADE_1_1 != 0;
    // PyYAML-compat is a 1.1 variant (it changes only the bool set), so it
    // implies the 1.1 schema. Upgrading also reads with the 1.1 schema first.
    let pyyaml_compat = opts & OPT_PYYAML_COMPAT != 0;
    let options_yaml_11 = opts & OPT_YAML_1_1 != 0 || upgrade || pyyaml_compat;
    // The schema the options select, for a document without a `%YAML`
    // directive of its own. A document's own directive is authoritative and
    // overrides the flags, so a file stamped `%YAML 1.2` (by `upgrade`, for
    // one) is read as 1.2 even under `OPT_UPGRADE_1_1`/`OPT_YAML_1_1`. Every
    // reader below takes that directive from the parse, each document's for
    // that document alone (see `YamlNode::document_schema`), never from a scan
    // of the text, so a check and the value it checks cannot disagree.
    let options_schema = Schema::new(options_yaml_11, pyyaml_compat);
    let round_trip = opts & OPT_ROUND_TRIP != 0;
    let annotated = opts & OPT_ANNOTATED != 0;
    let resolve = resolve_tags(opts);
    let registry = bind_registry(py, tags.as_ref())?;
    // Duplicate-key rejection applies on every load path, not just the fast one.
    let dup_error = opts & OPT_DUPLICATE_KEYS_ERROR != 0;
    // Non-fatal duplicate-key logging (ignored when the fatal flag wins).
    let dup_warn = !dup_error && opts & OPT_DUPLICATE_KEYS_WARN != 0;
    // Log 1.1-only syntax as a migration aid. Only a document read as 1.1 has
    // any, so each reader checks document by document.
    let yaml_11_warn = opts & OPT_YAML_1_1_WARN != 0;
    // Whether `!include_dir_*` walks subdirectories (off by default).
    let dir_recursive = opts & OPT_INCLUDE_DIR_RECURSIVE != 0;
    // Reject a collection used as a mapping key instead of converting it.
    let reject_complex_keys = opts & OPT_REJECT_COMPLEX_KEYS != 0;
    // PyYAML compat implies timestamp resolution; `OPT_TIMESTAMPS` opts in under
    // any schema. Strict YAML 1.1 alone does not resolve timestamps.
    let resolve_timestamps = pyyaml_compat || opts & OPT_TIMESTAMPS != 0;
    // How to handle an undefined `!secret`/`!env_var` (default: raise).
    let missing = MissingPolicies {
        secret: MissingRefPolicy {
            warn: opts & OPT_SECRET_NOT_FOUND_WARN != 0,
            callback: on_missing_secret.as_ref().map(|c| c.bind(py).clone()),
        },
        env_var: MissingRefPolicy {
            warn: opts & OPT_ENV_VAR_NOT_FOUND_WARN != 0,
            callback: on_missing_env_var.as_ref().map(|c| c.bind(py).clone()),
        },
    };

    if round_trip {
        let schema = schema.as_ref().map(|s| s.bind(py));
        return loads_roundtrip(
            py,
            &input,
            resolve,
            include_dir,
            root_path,
            upgrade,
            schema,
            options_schema,
            resolve_timestamps,
            dup_error,
            dup_warn,
            yaml_11_warn,
            dir_recursive,
            &missing,
            null_style_from_opts(opts)?,
            opts & OPT_SINGLE_QUOTES == 0,
        );
    }

    // Annotated mode and any application-tag resolution need source spans, so
    // they route through the rich AST rather than the fast-path Value tree.
    if annotated || resolve.any() {
        let schema = schema.as_ref().map(|s| s.bind(py));
        let handler = tag_handler.as_ref().map(|h| h.bind(py));
        let tag_policy = TagPolicy {
            registry: registry.as_ref(),
            handler,
            passthrough: opts & OPT_PASSTHROUGH_TAG != 0,
        };
        let convert = AstConvertOptions {
            options_schema,
            resolve_timestamps,
            tag_policy,
            annotate_numbers: opts & OPT_ANNOTATE_NUMBERS != 0,
            reject_complex_keys,
        };
        return loads_via_ast(
            py,
            &input,
            annotated,
            resolve,
            include_dir,
            root_path,
            schema,
            convert,
            dup_error,
            dup_warn,
            yaml_11_warn,
            dir_recursive,
            pyyaml_compat,
            &missing,
        );
    }

    let handler = tag_handler.as_ref().map(|h| h.bind(py));
    let tag_policy = TagPolicy {
        registry: registry.as_ref(),
        handler,
        passthrough: opts & OPT_PASSTHROUGH_TAG != 0,
    };
    let registry_lookup = tag_policy.registry_lookup();
    let handled_tags = tag_policy.handled_tags(registry_lookup.as_ref());

    // The scan/parse/resolve work touches no Python objects, so release the GIL
    // around it. This is what lets `async_loads` run off the event loop thread
    // without blocking it (and gives true parallelism on free-threaded builds).
    let warn = decode::WarnOptions {
        duplicate_keys: dup_warn,
        yaml_1_1: yaml_11_warn,
    };
    let (documents, warnings) = py
        .detach(|| {
            decode::decode_collecting(
                &input,
                options_schema,
                dup_error,
                reject_complex_keys,
                resolve_timestamps,
                // `loads` returns one document. PyYAML's `safe_load` raises on a
                // stream with more, so compat mode does too rather than silently
                // dropping the rest.
                pyyaml_compat,
                warn,
                handled_tags,
            )
        })
        .map_err(|e| errors::decode_error(py, &e, None))?;
    for warning in &warnings {
        errors::log_warning(py, warning);
    }

    if documents.is_empty() {
        return Ok(py.None());
    }

    if let Some(schema) = schema.as_ref() {
        let validated = validate_schema(
            py,
            &input,
            schema.bind(py),
            Reading {
                schema: options_schema,
                resolve_timestamps,
            },
            handled_tags,
        );
        if let Err(error) = validated {
            // Free the decoded tree without recursing, as the success path
            // below does.
            documents
                .into_iter()
                .for_each(crate::stack::drop_value_tree);
            return Err(error);
        }
    }

    let result = value_to_python_with(py, &documents[0], tag_policy);
    // Drop the decoded value tree iteratively so a deeply nested document cannot
    // overflow the stack on teardown. See [`crate::stack`].
    for doc in documents {
        crate::stack::drop_value_tree(doc);
    }
    result
}

#[pyfunction]
#[pyo3(signature = (data, /, *, option=None, tag_handler=None, tags=None))]
pub fn loads_all(
    py: Python<'_>,
    data: &Bound<'_, PyAny>,
    option: Option<u64>,
    tag_handler: Option<Py<PyAny>>,
    tags: Option<Py<PyAny>>,
) -> PyResult<Py<PyAny>> {
    let input = extract_input(data)?;
    let opts = option.unwrap_or(0);
    // Includes and external config resolution still require `loads()`.
    const UNSUPPORTED: u64 = OPT_INCLUDES | OPT_SECRETS | OPT_ENV_VAR;
    if opts & UNSUPPORTED != 0 {
        return Err(PyValueError::new_err(
            "loads_all() does not support OPT_INCLUDES, OPT_SECRETS, or OPT_ENV_VAR; \
             use loads() for include resolution",
        ));
    }
    let pyyaml_compat = opts & OPT_PYYAML_COMPAT != 0;
    // The schema the options select. A `%YAML` directive overrides it (see
    // `loads`), but only for the one document it opens, so every reader below
    // picks the schema document by document. A document without a directive
    // reads under this one, whatever the documents before it declared.
    let options_schema = Schema::new(
        opts & (OPT_YAML_1_1 | OPT_UPGRADE_1_1) != 0 || pyyaml_compat,
        pyyaml_compat,
    );
    let annotated = opts & OPT_ANNOTATED != 0;
    let annotate_numbers = opts & OPT_ANNOTATE_NUMBERS != 0;
    let dup_error = opts & OPT_DUPLICATE_KEYS_ERROR != 0;
    let dup_warn = !dup_error && opts & OPT_DUPLICATE_KEYS_WARN != 0;
    // Only a document read as 1.1 has 1.1-only syntax to log; the readers
    // check document by document.
    let yaml_11_warn = opts & OPT_YAML_1_1_WARN != 0;
    let reject_complex_keys = opts & OPT_REJECT_COMPLEX_KEYS != 0;
    // PyYAML compat implies timestamp resolution; `OPT_TIMESTAMPS` opts in under
    // any schema. Strict YAML 1.1 alone does not resolve timestamps.
    let resolve_timestamps = pyyaml_compat || opts & OPT_TIMESTAMPS != 0;

    let registry = bind_registry(py, tags.as_ref())?;
    let handler = tag_handler.as_ref().map(|h| h.bind(py));
    let tag_policy = TagPolicy {
        registry: registry.as_ref(),
        handler,
        passthrough: opts & OPT_PASSTHROUGH_TAG != 0,
    };

    if opts & OPT_ROUND_TRIP != 0 {
        let parse_options = ParseOptions::for_schema(options_schema);
        let documents = composer::compose_all_with_source(&input, parse_options)
            .map_err(|e| errors::parse_error(py, &e, None))?;
        let list = PyList::empty(py);
        for (node, source, source_start) in documents {
            let document_schema = node.document_schema(options_schema);
            let mut nodes = vec![node];
            let upgrade = opts & OPT_UPGRADE_1_1 != 0;
            prepare_roundtrip_nodes(
                py,
                &mut nodes,
                options_schema,
                resolve_timestamps,
                upgrade,
                dup_error,
                dup_warn,
                yaml_11_warn,
            )?;
            if upgrade && parse_options.lenient_flow_indent {
                crate::roundtrip::upgrade::mark_lenient_only_files_modified(
                    &mut nodes,
                    &source,
                    &[],
                );
            }
            let doc = YAMLRocksDocument::new(nodes)
                .with_source(source, source_start)
                .with_null_style(null_style_from_opts(opts)?)
                .with_double_quotes(opts & OPT_SINGLE_QUOTES == 0)
                .with_upgraded(upgrade)
                .with_schema(if upgrade {
                    Schema::Yaml12
                } else {
                    document_schema
                })
                .with_resolve_timestamps(resolve_timestamps);
            list.append(Py::new(py, doc)?)?;
        }
        return Ok(list.into_any().unbind());
    }

    // Annotated mode needs source spans, so each document routes through the
    // rich AST rather than the fast-path `Value` tree. Empty `---` documents are
    // kept (as null) so the document count matches the fast path and PyYAML.
    if annotated {
        // Reject exactly what the default path rejects, with its message, by
        // holding every document to the decoder's data rules; see
        // `loads_via_ast`.
        let rules = DataRules {
            reject_complex_keys,
        };
        let nodes =
            composer::compose_all_data(&input, ParseOptions::for_schema(options_schema), rules)
                .map_err(|e| errors::decode_error(py, &e, None))?;
        let registry_lookup = tag_policy.registry_lookup();
        let handled = tag_policy.handled_tags(registry_lookup.as_ref());
        if dup_error {
            composer::check_duplicate_keys(&nodes, options_schema, resolve_timestamps, handled)
                .map_err(|e| errors::duplicate_key_error(py, &e, None))?;
        } else if dup_warn {
            for warning in composer::collect_duplicate_keys(
                &nodes,
                options_schema,
                resolve_timestamps,
                handled,
            ) {
                errors::log_warning(py, &warning);
            }
        }
        if yaml_11_warn {
            for warning in composer::collect_yaml_11_divergences(&nodes, options_schema) {
                errors::log_warning(py, &warning);
            }
        }
        let list = PyList::empty(py);
        for node in &nodes {
            // Anchors do not cross document boundaries, so resolve each
            // document's aliases against only its own anchor map.
            let anchors = crate::roundtrip::anchors::build_anchor_map(std::slice::from_ref(node));
            list.append(annotate_node(
                py,
                node,
                &[],
                Reading {
                    schema: node.document_schema(options_schema),
                    resolve_timestamps,
                },
                tag_policy,
                &anchors,
                annotate_numbers,
            )?)?;
        }
        return Ok(list.into_any().unbind());
    }

    let warn = decode::WarnOptions {
        duplicate_keys: dup_warn,
        yaml_1_1: yaml_11_warn,
    };
    let registry_lookup = tag_policy.registry_lookup();
    let handled_tags = tag_policy.handled_tags(registry_lookup.as_ref());
    // GIL-free scan/parse/resolve (see `loads`); materialization below re-takes it.
    let (documents, warnings) = py
        .detach(|| {
            decode::decode_collecting(
                &input,
                options_schema,
                dup_error,
                reject_complex_keys,
                resolve_timestamps,
                false,
                warn,
                handled_tags,
            )
        })
        .map_err(|e| errors::decode_error(py, &e, None))?;
    for warning in &warnings {
        errors::log_warning(py, warning);
    }

    let result = value_to_python_stream(py, &documents, tag_policy).and_then(|objects| {
        let list = PyList::empty(py);
        for obj in objects {
            list.append(obj)?;
        }
        Ok(list.into_any().unbind())
    });
    // Drop the decoded value tree iteratively so a deeply nested document cannot
    // overflow the stack on teardown. See [`crate::stack`]. A conversion error
    // (a decimal past Python's digit limit) waits until the trees are gone.
    for doc in documents {
        crate::stack::drop_value_tree(doc);
    }
    result
}

#[pyfunction]
#[pyo3(signature = (data, /))]
pub fn schema_ref(py: Python<'_>, data: &Bound<'_, PyAny>) -> PyResult<Py<PyAny>> {
    // Pure, I/O-free detection of the in-file schema directive. The scan reads
    // only the leading comment block and never touches the network.
    let input = extract_input(data)?;
    match crate::schema::schema_ref(&input) {
        Some(reference) => Ok(PyString::new(py, &reference).into_any().unbind()),
        None => Ok(py.None()),
    }
}

#[pyfunction]
#[pyo3(signature = (data, /))]
pub fn yaml_version(py: Python<'_>, data: &Bound<'_, PyAny>) -> PyResult<Py<PyAny>> {
    // Pure, I/O-free detection of the document's `%YAML` version directive. The
    // scan reads only the stream prefix. Returns the declared `"major.minor"`
    // (e.g. `"1.1"`/`"1.2"`), or `None` when the document declares no version.
    let input = extract_input(data)?;
    match crate::version::leading_yaml_version(&input) {
        Some((major, minor)) => Ok(PyString::new(py, &format!("{major}.{minor}"))
            .into_any()
            .unbind()),
        None => Ok(py.None()),
    }
}

#[pyfunction]
#[pyo3(signature = (obj, /, *, default=None, option=None, serializers=None, width=None, represent=None))]
pub fn dumps(
    py: Python<'_>,
    obj: &Bound<'_, PyAny>,
    default: Option<Py<PyAny>>,
    option: Option<u64>,
    serializers: Option<Py<PyDict>>,
    width: Option<usize>,
    represent: Option<Py<PyAny>>,
) -> PyResult<Py<PyAny>> {
    let opts = option.unwrap_or(0);

    // A round-trip document re-emits from its own preserved layout, so the
    // emit-shaping arguments (option, width, serializers, default, represent)
    // do not apply here and are intentionally ignored; round-trip styles win.
    if let Ok(doc) = obj.cast::<YAMLRocksDocument>() {
        return read_document(doc)?.to_yaml(py);
    }

    // A `YAMLRocksDocumentView` is a sub-view with no document-level layout to
    // preserve, so it is resolved to its plain value (aliases expanded) and
    // serialized like any object, matching `to_json`.
    let resolved;
    let obj = if obj.is_instance_of::<YAMLRocksDocumentView>() {
        resolved = obj.call_method0("to_dict")?;
        &resolved
    } else {
        obj
    };

    // The encode context is shared by the represent branch and the plain path
    // below, built once so a new encode option cannot be wired into one and
    // silently missed in the other (which would break the deferred byte-for-byte
    // parity between the two).
    let ctx = EncodeCtx {
        default: default.as_ref(),
        serialize_numpy: opts & OPT_SERIALIZE_NUMPY != 0,
        omit_microseconds: opts & OPT_OMIT_MICROSECONDS != 0,
        naive_utc: opts & OPT_NAIVE_UTC != 0,
        utc_z: opts & OPT_UTC_Z != 0,
        passthrough_datetime: opts & OPT_PASSTHROUGH_DATETIME != 0,
        passthrough_dataclass: opts & OPT_PASSTHROUGH_DATACLASS != 0,
        tags: serializers.as_ref(),
        depth: 0,
    };

    // A `represent` callback shapes how the host's own objects emit, including
    // builtins, with per-value style and tags. Lower the object into a synthetic
    // round-trip node tree and emit it through the round-trip emitter, which
    // speaks per-node style/tag/flow; the fast `Value` emitter does not. See
    // ADR-021.
    if let Some(represent) = represent {
        let double_quotes = opts & OPT_SINGLE_QUOTES == 0;
        let schema = Schema::new(opts & OPT_YAML_1_1 != 0, opts & OPT_PYYAML_COMPAT != 0);
        let null_style = null_style_from_opts(opts)?;
        let mut node = represent::represent_to_node(
            py,
            obj,
            represent.bind(py),
            ctx,
            opts & OPT_SORT_KEYS != 0,
            opts & OPT_FLOW_STYLE != 0,
            double_quotes,
            schema,
        )?;
        // The `---` start marker rides on the root node; the `...` end marker is
        // appended by the emitter.
        node.explicit_start = opts & OPT_EXPLICIT_START != 0;
        let dump = crate::roundtrip::emit::DumpConfig {
            // Synthetic sequences have no source column; indent them a step under
            // their key (the PyYAML dump style) rather than flush.
            indent_sequences: true,
            explicit_end: opts & OPT_EXPLICIT_END != 0,
            indent: if opts & OPT_INDENT_4 != 0 { 4 } else { 2 },
            indentless: opts & OPT_INDENTLESS_SEQUENCES != 0,
            single_quotes: opts & OPT_SINGLE_QUOTES != 0,
            width: width.unwrap_or(0),
            ..Default::default()
        };
        let bytes = py.detach(|| {
            let bytes = crate::roundtrip::emit::emit_roundtrip_dump(&node, null_style, dump);
            // Free the synthetic AST while the GIL is still detached.
            drop(node);
            bytes
        });
        return Ok(PyBytes::new(py, &bytes).into_any().unbind());
    }

    let mut emit_options = build_emit_options(opts);
    // The null style comes from the option flags (OPT_NULL_AS_KEYWORD / _TILDE).
    emit_options.null_style = null_style_from_opts(opts)?;
    // Best-effort line wrapping; 0 (the default) leaves lines unwrapped.
    emit_options.width = width.unwrap_or(0);
    let value = python_to_value(py, obj, ctx)?;
    // Emission is pure Rust over an owned value tree, so release the GIL for it;
    // this is what makes `async_dumps` non-blocking on the event loop.
    let bytes = py.detach(|| {
        let bytes = encode::encode(&value, &emit_options);
        // Drop the value tree iteratively (still GIL-free) so a deeply nested
        // object cannot overflow the stack on teardown. See [`crate::stack`].
        crate::stack::drop_value_tree(value);
        bytes
    });
    Ok(PyBytes::new(py, &bytes).into_any().unbind())
}

#[pyfunction]
#[pyo3(signature = (obj, /, *, default=None, option=None))]
pub fn to_json(
    py: Python<'_>,
    obj: &Bound<'_, PyAny>,
    default: Option<Py<PyAny>>,
    option: Option<u64>,
) -> PyResult<Py<PyAny>> {
    let opts = option.unwrap_or(0);

    // An empty round-trip document (no nodes) projects to `null`, matching the
    // fast path where empty input loads as `None`.
    if let Ok(doc) = obj.cast::<YAMLRocksDocument>() {
        if read_document(doc)?.nodes.is_empty() {
            return Ok(PyBytes::new(py, b"null").into_any().unbind());
        }
    }

    // A round-trip `YAMLRocksDocument`/`YAMLRocksDocumentView` is resolved to its plain value
    // (aliases expanded) before projecting to JSON; everything else is encoded
    // straight from the Python object.
    let resolved;
    let target = if obj.is_instance_of::<YAMLRocksDocument>()
        || obj.is_instance_of::<YAMLRocksDocumentView>()
    {
        resolved = obj.call_method0("to_dict")?;
        &resolved
    } else {
        obj
    };

    let ctx = EncodeCtx {
        default: default.as_ref(),
        serialize_numpy: opts & OPT_SERIALIZE_NUMPY != 0,
        omit_microseconds: opts & OPT_OMIT_MICROSECONDS != 0,
        naive_utc: opts & OPT_NAIVE_UTC != 0,
        utc_z: opts & OPT_UTC_Z != 0,
        passthrough_datetime: opts & OPT_PASSTHROUGH_DATETIME != 0,
        passthrough_dataclass: opts & OPT_PASSTHROUGH_DATACLASS != 0,
        // Custom tags carry no JSON meaning; `Value::Tagged` emits its inner
        // value and the tag is dropped, so no registry is consulted here.
        tags: None,
        depth: 0,
    };
    let value = python_to_value(py, target, ctx)?;

    // JSON is compact by default; OPT_INDENT_2/4 pretty-print, OPT_SORT_KEYS sorts.
    let json_options = encode::json::JsonOptions {
        indent: if opts & OPT_INDENT_4 != 0 {
            4
        } else if opts & OPT_INDENT_2 != 0 {
            2
        } else {
            0
        },
        sort_keys: opts & OPT_SORT_KEYS != 0,
    };
    let bytes = py.detach(|| {
        let bytes = encode::json::encode_json(&value, &json_options);
        // Drop the value tree iteratively (still GIL-free) so a deeply nested
        // object cannot overflow the stack on teardown. See [`crate::stack`].
        crate::stack::drop_value_tree(value);
        bytes
    });
    let bytes = bytes.map_err(errors::encode_error)?;
    Ok(PyBytes::new(py, &bytes).into_any().unbind())
}

#[pyfunction]
#[pyo3(signature = (doc, /, *, include_dir = None))]
pub fn dump_includes(
    py: Python<'_>,
    doc: &YAMLRocksDocument,
    include_dir: Option<PathBuf>,
) -> PyResult<()> {
    // Write-back always targets the document's tracked source paths (recorded
    // when it was loaded). `include_dir` is optional and ignored (it does not
    // rebase writes), so it is accepted only for call-site symmetry with `load`.
    let _ = include_dir;
    let changes = get_include_changes(py, doc, &doc.file_sources)?;
    for (path, content) in changes {
        // Atomic, symlink-safe write: a tracked source file swapped for a symlink
        // between load and write-back must not redirect the write out of the tree.
        crate::safe_io::atomic_write(&path, &content)
            .map_err(|e| PyValueError::new_err(format!("cannot write {}: {e}", path.display())))?;
    }
    Ok(())
}

#[pyfunction]
#[pyo3(signature = (doc, /))]
pub fn dump_includes_map(py: Python<'_>, doc: &YAMLRocksDocument) -> PyResult<Py<PyAny>> {
    let changes = get_include_changes(py, doc, &doc.file_sources)?;
    include_changes_to_dict(py, changes)
}

/// Private test hook: `dumps(doc)` for a round-trip document, but rendered
/// from the tree even when the document is unmodified.
///
/// An unmodified document normally re-emits its cached source, so a test that
/// asserts byte-for-byte fidelity on it never reaches the emitter. This makes
/// it run the emitter. Not part of the public API.
#[pyfunction]
#[pyo3(name = "_dumps_from_tree", signature = (doc, /))]
pub fn dumps_from_tree(py: Python<'_>, doc: &YAMLRocksDocument) -> Py<PyAny> {
    PyBytes::new(py, &doc.root_bytes_from_tree())
        .into_any()
        .unbind()
}

/// Private test hook: `dump_includes_map(doc)`, but with every included file
/// rendered from the tree, even one whose content is unmodified and whose
/// cached source would otherwise come back. Not part of the public API.
#[pyfunction]
#[pyo3(name = "_dump_includes_map_from_tree", signature = (doc, /))]
pub fn dump_includes_map_from_tree(py: Python<'_>, doc: &YAMLRocksDocument) -> PyResult<Py<PyAny>> {
    // With no cached sources to fall back on, every file is emitted.
    let changes = get_include_changes(py, doc, &[])?;
    include_changes_to_dict(py, changes)
}

/// The write-back `changes` as a Python dict of path string to bytes.
fn include_changes_to_dict(
    py: Python<'_>,
    changes: HashMap<PathBuf, Vec<u8>>,
) -> PyResult<Py<PyAny>> {
    let dict = PyDict::new(py);
    for (path, content) in changes {
        dict.set_item(path.to_string_lossy().as_ref(), PyBytes::new(py, &content))?;
    }
    Ok(dict.into_any().unbind())
}

// -- Internal helpers --

fn extract_input(data: &Bound<'_, PyAny>) -> PyResult<String> {
    if let Ok(s) = data.cast::<PyString>() {
        // `to_str` rejects a string carrying lone surrogates (not valid UTF-8)
        // instead of silently replacing them with U+FFFD, matching the strict
        // handling of `bytes` input and keeping any data loss visible.
        return Ok(s.to_str()?.to_owned());
    }
    if let Ok(b) = data.cast::<PyBytes>() {
        return bytes_to_string(b.as_bytes());
    }
    if let Ok(ba) = data.cast::<PyByteArray>() {
        // `to_vec` copies under the bytearray's critical section, so on a
        // free-threaded build another thread cannot resize or free the buffer
        // mid-copy (the GIL alone protects that only on a regular build).
        return owned_bytes_to_string(ba.to_vec());
    }
    // memoryview and other buffer-protocol objects.
    if let Ok(buffer) = PyBuffer::<u8>::get(data) {
        return owned_bytes_to_string(buffer.to_vec(data.py())?);
    }
    Err(PyTypeError::new_err(
        "loads() requires str, bytes, bytearray, or a buffer (e.g. memoryview)",
    ))
}

/// The Unicode encoding of a YAML byte stream, detected per YAML 1.2 §5.2.
enum Encoding {
    Utf8,
    Utf16Le,
    Utf16Be,
    Utf32Le,
    Utf32Be,
}

/// Detect the encoding of a YAML byte stream from a leading byte order mark or,
/// failing that, the null-byte pattern of the first characters. YAML 1.2 §5.2
/// requires a stream to begin with an ASCII character (a directive, indicator,
/// or printable), so the placement of null bytes among the first few bytes is a
/// reliable signal for a BOM-less UTF-16/UTF-32 stream.
fn detect_encoding(b: &[u8]) -> Encoding {
    // Check the UTF-32 BOMs before the UTF-16 ones: a UTF-32 little-endian BOM
    // (`FF FE 00 00`) begins with the UTF-16 little-endian BOM (`FF FE`).
    if b.starts_with(&[0x00, 0x00, 0xFE, 0xFF]) {
        Encoding::Utf32Be
    } else if b.starts_with(&[0xFF, 0xFE, 0x00, 0x00]) {
        Encoding::Utf32Le
    } else if b.starts_with(&[0xFE, 0xFF]) {
        Encoding::Utf16Be
    } else if b.starts_with(&[0xFF, 0xFE]) {
        Encoding::Utf16Le
    } else {
        // No (UTF-16/32) BOM: infer from null-byte placement. A leading UTF-8 BOM
        // is left for the reader to strip.
        match b {
            [0x00, 0x00, 0x00, _, ..] => Encoding::Utf32Be,
            [_, 0x00, 0x00, 0x00, ..] => Encoding::Utf32Le,
            [0x00, _, ..] => Encoding::Utf16Be,
            [_, 0x00, ..] => Encoding::Utf16Le,
            _ => Encoding::Utf8,
        }
    }
}

/// Decode YAML input bytes to a UTF-8 `String`, accepting UTF-8, UTF-16, and
/// UTF-32 (with or without a BOM) as the spec requires. A non-UTF-8 stream is
/// transcoded; any leading byte order mark survives as U+FEFF for the reader to
/// strip. Invalid input raises a clear, encoding-specific `YAMLRocksDecodeError`
/// (inside the library's exception hierarchy, so `except YAMLRocksError` catches
/// it) rather than a bare `ValueError` leaking from Rust, or, worse, silently
/// mis-parsing UTF-16 as Latin-1.
fn bytes_to_string(bytes: &[u8]) -> PyResult<String> {
    match detect_encoding(bytes) {
        Encoding::Utf8 => String::from_utf8(bytes.to_vec())
            .map_err(|e| errors::decode_message(format!("invalid UTF-8: {e}"))),
        Encoding::Utf16Le => decode_utf16(bytes, false),
        Encoding::Utf16Be => decode_utf16(bytes, true),
        Encoding::Utf32Le => decode_utf32(bytes, false),
        Encoding::Utf32Be => decode_utf32(bytes, true),
    }
}

/// Like [`bytes_to_string`], but for a buffer that was already copied out of a
/// Python object: UTF-8 input (the common case) reuses the allocation instead of
/// copying the bytes a second time.
fn owned_bytes_to_string(bytes: Vec<u8>) -> PyResult<String> {
    match detect_encoding(&bytes) {
        Encoding::Utf8 => String::from_utf8(bytes)
            .map_err(|e| errors::decode_message(format!("invalid UTF-8: {e}"))),
        _ => bytes_to_string(&bytes),
    }
}

fn decode_utf16(bytes: &[u8], big_endian: bool) -> PyResult<String> {
    if !bytes.len().is_multiple_of(2) {
        return Err(errors::decode_message(
            "invalid UTF-16: byte count is not a multiple of 2",
        ));
    }
    // The length check above means `as_chunks` leaves no remainder.
    let (pairs, _) = bytes.as_chunks::<2>();
    let units: Vec<u16> = pairs
        .iter()
        .map(|&pair| {
            if big_endian {
                u16::from_be_bytes(pair)
            } else {
                u16::from_le_bytes(pair)
            }
        })
        .collect();
    String::from_utf16(&units)
        .map_err(|_| errors::decode_message("invalid UTF-16: unpaired surrogate"))
}

fn decode_utf32(bytes: &[u8], big_endian: bool) -> PyResult<String> {
    if !bytes.len().is_multiple_of(4) {
        return Err(errors::decode_message(
            "invalid UTF-32: byte count is not a multiple of 4",
        ));
    }
    // The length check above means `as_chunks` leaves no remainder.
    let (quads, _) = bytes.as_chunks::<4>();
    quads
        .iter()
        .map(|&quad| {
            let code = if big_endian {
                u32::from_be_bytes(quad)
            } else {
                u32::from_le_bytes(quad)
            };
            char::from_u32(code)
                .ok_or_else(|| errors::decode_message("invalid UTF-32: not a Unicode scalar value"))
        })
        .collect()
}

/// Resolve the `schema` argument to a concrete schema object (or `None`).
///
/// - A schema `dict` (or any non-string value) is returned unchanged.
/// - The string `"auto"` triggers in-file detection: the
///   `# yaml-language-server: $schema=...` directive is read from `input` and,
///   if present, passed to `schema_resolver` (a caller-supplied callable
///   `ref -> dict | None`). Validation is skipped when there is no directive or
///   the resolver returns `None`.
///
/// YAMLRocks never fetches the reference itself; resolution (including any
/// network or filesystem access) is entirely the caller's responsibility. This
/// keeps parsing free of surprise I/O and avoids SSRF and performance hazards.
fn resolve_schema_arg(
    py: Python<'_>,
    input: &str,
    schema: Option<&Py<PyAny>>,
    schema_resolver: Option<&Py<PyAny>>,
) -> PyResult<Option<Py<PyAny>>> {
    let Some(schema) = schema else {
        if schema_resolver.is_some() {
            return Err(PyValueError::new_err(
                "schema_resolver requires schema=\"auto\"",
            ));
        }
        return Ok(None);
    };

    let bound = schema.bind(py);
    let is_auto = bound
        .cast::<PyString>()
        .is_ok_and(|s| s.to_str().is_ok_and(|s| s == "auto"));

    if !is_auto {
        return Ok(Some(schema.clone_ref(py)));
    }

    let Some(resolver) = schema_resolver else {
        return Err(PyValueError::new_err(
            "schema=\"auto\" requires a schema_resolver callable to resolve the in-file reference",
        ));
    };

    let Some(reference) = crate::schema::schema_ref(input) else {
        return Ok(None);
    };

    let resolved = resolver.bind(py).call1((reference,))?;
    if resolved.is_none() {
        return Ok(None);
    }
    Ok(Some(resolved.unbind()))
}

/// Validate `input` against a JSON Schema (a Python dict). Re-parses to the
/// rich AST so that errors carry an accurate source location.
fn validate_schema(
    py: Python<'_>,
    input: &str,
    schema: &Bound<'_, PyAny>,
    options: Reading,
    handled: decode::HandledTags<'_>,
) -> PyResult<()> {
    let nodes = composer::compose_with(input, ParseOptions::for_schema(options.schema))
        .map_err(|e| errors::parse_error(py, &e, None))?;
    validate_schema_root(
        py,
        first_document(&nodes),
        Some(schema),
        options,
        handled,
        &[],
    )
}

/// The root of the first document of a stream, the one a load returns as data.
/// `None` when that document is empty, also when a later one is not.
///
/// The composer gives an empty document no root of its own: the next root
/// carries it. So the first of `nodes` is the first document only when no
/// empty one comes before it.
fn first_document(nodes: &[YamlNode]) -> Option<&YamlNode> {
    let root = nodes.first()?;
    let follows_empty = root
        .empty_documents
        .as_deref()
        .is_some_and(|empty| !empty.before.is_empty());
    (!follows_empty).then_some(root)
}

/// Validate the document `root` is the root of against `schema`, reading its
/// scalars as `options`, the load's, say, though under its own `%YAML`
/// directive when it has one. `handled` are the custom tags the load hands to
/// the caller. `files` are the paths of the files the load read, by
/// `file_id`, to name the one an error is in. An empty document has no root,
/// and nothing to validate.
fn validate_schema_root(
    py: Python<'_>,
    root: Option<&YamlNode>,
    schema: Option<&Bound<'_, PyAny>>,
    options: Reading,
    handled: decode::HandledTags<'_>,
    files: &[PathBuf],
) -> PyResult<()> {
    let (Some(root), Some(schema)) = (root, schema) else {
        return Ok(());
    };
    let reading = Reading {
        schema: root.document_schema(options.schema),
        ..options
    };
    validate_schema_node(py, root, schema, reading, handled, files)
}

fn validate_schema_node(
    py: Python<'_>,
    root: &YamlNode,
    schema: &Bound<'_, PyAny>,
    reading: Reading,
    handled: decode::HandledTags<'_>,
    files: &[PathBuf],
) -> PyResult<()> {
    let schema_value = python_to_value(py, schema, EncodeCtx::default())?;
    let validated = crate::schema::validate(root, &schema_value, reading, handled);
    // The schema nests as deep as the caller built it; free it without
    // recursing. See [`crate::stack`].
    crate::stack::drop_value_tree(schema_value);
    // An alias bomb can sit in an included file, and is then reported in it.
    // The root document is left unnamed: a `load(path)` names it on the way
    // out, and a string has no name.
    let schema_errors = validated.map_err(|e| {
        let file = (e.span.file_id != crate::include::ROOT_FILE_ID)
            .then(|| files.get(e.span.file_id as usize))
            .flatten()
            .map(|path| path.to_string_lossy());
        errors::decode_error(py, &e, file.as_deref())
    })?;
    if let Some(e) = schema_errors.first() {
        return Err(errors::schema_error(
            py,
            format!(
                "schema validation failed: {} at {} (line {}, column {})",
                e.message,
                e.path,
                e.span.line + 1,
                e.span.column + 1,
            ),
            &e.path,
            e.span.line,
            e.span.column,
        ));
    }
    Ok(())
}

/// Map the option bits to the set of application tags to resolve.
fn resolve_tags(opts: u64) -> ResolveTags {
    ResolveTags {
        includes: opts & OPT_INCLUDES != 0,
        secrets: opts & OPT_SECRETS != 0,
        env_var: opts & OPT_ENV_VAR != 0,
    }
}

/// Bind the optional `tags` argument as a `{tag: callable}` dict.
///
/// `YAMLRocksTags` is a `dict` subclass, so both a plain mapping and a `YAMLRocksTags` registry
/// arrive here as a `PyDict`. Anything else is a usage error.
fn bind_registry<'py>(
    py: Python<'py>,
    tags: Option<&Py<PyAny>>,
) -> PyResult<Option<Bound<'py, PyDict>>> {
    match tags {
        Some(obj) => {
            let dict = obj.bind(py).cast::<PyDict>().map_err(|_| {
                PyTypeError::new_err(
                    "tags must be a dict (or Tags) mapping each tag name to a callable",
                )
            })?;
            Ok(Some(dict.clone()))
        }
        None => Ok(None),
    }
}

/// The checks and rewrites every round-trip document goes through after
/// composing, shared by `loads` and `loads_all` so the two cannot drift apart.
///
/// Every check reads the nodes as written, before an upgrade rewrites them to
/// canonical 1.2, so each reads them under the schema they were written for:
/// 1.1-only syntax is flagged and duplicate keys are found in what the user
/// wrote. The upgrade keeps every scalar's value (see
/// [`upgrade_to_yaml_1_2`](crate::roundtrip::upgrade::upgrade_to_yaml_1_2)),
/// so it can neither make two keys one nor split a duplicate apart.
///
/// `options_schema` is the schema the load's options select. Each root of
/// `nodes` with a `%YAML` directive of its own is checked and upgraded under
/// the schema that directive picks instead, so a document already declared
/// `%YAML 1.2` is never read as 1.1.
#[allow(clippy::too_many_arguments)]
fn prepare_roundtrip_nodes(
    py: Python<'_>,
    nodes: &mut [YamlNode],
    options_schema: Schema,
    resolve_timestamps: bool,
    upgrade: bool,
    dup_error: bool,
    dup_warn: bool,
    yaml_11_warn: bool,
) -> PyResult<()> {
    if yaml_11_warn {
        for warning in composer::collect_yaml_11_divergences(nodes, options_schema) {
            errors::log_warning(py, &warning);
        }
    }

    // A round-trip document runs no tag handler, so every custom tag is
    // transparent to a key's identity, as `to_dict()` drops it.
    let handled = decode::HandledTags::None;
    if dup_error {
        composer::check_duplicate_keys(nodes, options_schema, resolve_timestamps, handled)
            .map_err(|e| errors::duplicate_key_error(py, &e, None))?;
    } else if dup_warn {
        for warning in
            composer::collect_duplicate_keys(nodes, options_schema, resolve_timestamps, handled)
        {
            errors::log_warning(py, &warning);
        }
    }

    if upgrade {
        crate::roundtrip::upgrade::upgrade_to_yaml_1_2(nodes, options_schema);
    }
    Ok(())
}

/// Load `input` as a round-trip document. `options_schema` is the schema the
/// load's options select, which each document without a `%YAML` directive of
/// its own reads under.
#[allow(clippy::too_many_arguments)]
fn loads_roundtrip(
    py: Python<'_>,
    input: &str,
    tags: ResolveTags,
    include_dir: Option<PathBuf>,
    root_path: Option<PathBuf>,
    upgrade: bool,
    schema: Option<&Bound<'_, PyAny>>,
    options_schema: Schema,
    resolve_timestamps: bool,
    dup_error: bool,
    dup_warn: bool,
    yaml_11_warn: bool,
    dir_recursive: bool,
    missing: &MissingPolicies<'_>,
    null_style: NullStyle,
    double_quotes: bool,
) -> PyResult<Py<PyAny>> {
    let parse_options = ParseOptions::for_schema(options_schema);
    let (mut nodes, file_map, file_sources) = if tags.any() {
        let base_dir = include_dir.unwrap_or_else(|| PathBuf::from("."));
        let mut resolver = IncludeResolver::new(base_dir, tags)
            .with_dir_recursive(dir_recursive)
            .with_parse_options(parse_options)
            .with_collect_missing_secrets(missing.secret.collect())
            .with_collect_missing_env_vars(missing.env_var.collect());
        let nodes = resolver
            .load_str(input, root_path)
            .map_err(|e| errors::include_error(py, &e))?;
        // Surface any non-fatal diagnostics gathered during resolution.
        for warning in resolver.take_warnings() {
            errors::log_warning(py, &warning);
        }
        report_missing_refs(py, &mut resolver, missing)?;
        let (file_map, file_sources) = resolver.into_parts();
        (nodes, file_map, file_sources)
    } else {
        let nodes = composer::compose_with(input, parse_options)
            .map_err(|e| errors::parse_error(py, &e, None))?;
        (nodes, Vec::new(), Vec::new())
    };

    // A stream that is a single document never writes it as its own text:
    // unmodified it is the cached source, edited it is rebuilt, and the
    // upgrade stamps its directive on the bytes. The text would only double
    // the memory a large file holds.
    if let [root] = nodes.as_mut_slice() {
        if root.empty_documents.is_none() {
            root.document_text = None;
        }
    }

    // A stream of only empty documents (`---\n`, `--- # note\n`) has no root
    // to carry them, and the roots are all either branch above hands back. The
    // document keeps them itself, so its tree still holds every document. Such
    // a stream is nothing but markers, directives and comments, so composing it
    // once more costs next to nothing, and a stream with a root never pays.
    let rootless = if nodes.is_empty() {
        composer::compose_stream_with(input, parse_options)
            .map_err(|e| errors::parse_error(py, &e, None))?
    } else {
        composer::ComposedStream::default()
    };

    // Round-trip intentionally returns a `YAMLRocksDocument` even for empty or
    // comment-only input: the fast and annotated paths drop to `None` because
    // there is no value, but round-trip must keep the source and comments so it
    // can re-emit them byte-for-byte.
    prepare_roundtrip_nodes(
        py,
        &mut nodes,
        options_schema,
        resolve_timestamps,
        upgrade,
        dup_error,
        dup_warn,
        yaml_11_warn,
    )?;
    // Upgrading promises output the strict reader loads; under compat, rewrite
    // any file (root or include) whose layout only the lenient reader accepts.
    if upgrade && parse_options.lenient_flow_indent {
        crate::roundtrip::upgrade::mark_lenient_only_files_modified(
            &mut nodes,
            input,
            &file_sources,
        );
    }
    // A round-trip document runs no tag handler (see
    // [`prepare_roundtrip_nodes`]).
    let options = Reading {
        schema: options_schema,
        resolve_timestamps,
    };
    let handled = decode::HandledTags::None;
    // The document's root is its first one with content, so that is the one
    // validated, also behind an empty document.
    validate_schema_root(py, nodes.first(), schema, options, handled, &file_map)?;
    // The schema governs how an edited-in scalar is quoted, so it must match what
    // the document re-emits as. An upgraded document is rewritten to canonical
    // YAML 1.2 (and stamped `%YAML 1.2`), so its edits quote by 1.2 rules even
    // though it was read as 1.1; otherwise edits follow the loaded schema, the
    // one the first document reads under. A stream of only empty documents
    // has no root to read the directive from, so its text is scanned.
    let emit_schema = match nodes.first() {
        _ if upgrade => Schema::Yaml12,
        Some(root) => root.document_schema(options_schema),
        None => options_schema.for_document(crate::version::leading_yaml_version(input)),
    };
    let doc = YAMLRocksDocument::with_file_map(nodes, file_map, file_sources)
        .with_source(input.to_owned(), 0)
        .with_rootless_stream(rootless.empty_documents, rootless.leading_bom)
        .with_null_style(null_style)
        .with_double_quotes(double_quotes)
        .with_upgraded(upgrade)
        .with_schema(emit_schema)
        // A later document of the stream reads under its own `%YAML`
        // directive, as the checks above read it, not under the first one's.
        .with_options_schema(options_schema)
        .with_resolve_timestamps(resolve_timestamps)
        .with_resolve_tags(tags);
    Ok(Py::new(py, doc)?.into_any())
}

/// Load via the rich AST, used for annotated mode and application-tag
/// resolution. Both need source spans that the fast-path `Value` tree omits.
#[allow(clippy::too_many_arguments)]
fn loads_via_ast(
    py: Python<'_>,
    input: &str,
    annotated: bool,
    tags: ResolveTags,
    include_dir: Option<PathBuf>,
    root_path: Option<PathBuf>,
    schema: Option<&Bound<'_, PyAny>>,
    convert: AstConvertOptions<'_, '_>,
    dup_error: bool,
    dup_warn: bool,
    yaml_11_warn: bool,
    dir_recursive: bool,
    single_document: bool,
    missing: &MissingPolicies<'_>,
) -> PyResult<Py<PyAny>> {
    // Annotated mode must reject exactly what the default (fast) path rejects,
    // with the same error at the same position, and so must a tag-resolving
    // load that rejects complex keys. The composer shares the grammar and the
    // stream rules with the decoder; for such a load it also holds the root
    // document to the decoder's data rules (the alias expansion budget, and
    // complex keys when rejected), reporting the decoder's own errors. Round-trip
    // and plain tag-resolution loads keep aliases and complex keys as written.
    let data_rules = (annotated || convert.reject_complex_keys).then_some(DataRules {
        reject_complex_keys: convert.reject_complex_keys,
    });

    // The single-document rule (see `loads`) needs the decoder: the composer
    // keeps no marker positions and drops an empty trailing document, so it
    // cannot tell. A stream without a document marker holds one document, so
    // only a stream with one pays for the check. Only the extra-document
    // verdict counts here: an error the decoder hits before the second document
    // starts is the composer's to report, and under the data rules it reports
    // the same one. The decoder checks complex keys when the load rejects
    // them, so a rejected key in the first document still wins over the second.
    //
    // This is the decoder behind `loads`: the composer reads the same
    // parser, so the check and the composer agree on the grammar and on where
    // a document ends. Neither reads past a construct the other rejects.
    if single_document && decode::has_document_marker(input) {
        let checked = py.detach(|| {
            decode::decode_collecting(
                input,
                convert.options_schema,
                false,
                convert.reject_complex_keys,
                false,
                true,
                decode::WarnOptions::default(),
                decode::HandledTags::None,
            )
        });
        if let Err(error) = checked {
            if error.kind == decode::DecodeErrorKind::ExtraDocument {
                return Err(errors::decode_error(py, &error, None));
            }
        }
    }

    let parse_options = ParseOptions::for_schema(convert.options_schema);
    let (nodes, file_map, file_sources) = if tags.any() {
        let base_dir = include_dir.unwrap_or_else(|| PathBuf::from("."));
        let mut resolver = IncludeResolver::new(base_dir, tags)
            .with_dir_recursive(dir_recursive)
            .with_parse_options(parse_options)
            .with_collect_missing_secrets(missing.secret.collect())
            .with_collect_missing_env_vars(missing.env_var.collect());
        let resolved = match data_rules {
            // Under the data rules the root is composed here, so its error is
            // the decoder's, reported like `loads` reports it (no `.file`).
            Some(rules) => {
                let roots = composer::compose_data(input, parse_options, rules)
                    .map_err(|e| errors::decode_error(py, &e, None))?;
                resolver.load_composed(input, root_path, roots)
            }
            None => resolver.load_str(input, root_path),
        };
        let nodes = resolved.map_err(|e| errors::include_error(py, &e))?;
        // Surface any non-fatal diagnostics gathered during resolution.
        for warning in resolver.take_warnings() {
            errors::log_warning(py, &warning);
        }
        report_missing_refs(py, &mut resolver, missing)?;
        let (file_map, file_sources) = resolver.into_parts();
        (nodes, file_map, file_sources)
    } else {
        let nodes = match data_rules {
            Some(rules) => composer::compose_data(input, parse_options, rules)
                .map_err(|e| errors::decode_error(py, &e, None))?,
            None => composer::compose_with(input, parse_options)
                .map_err(|e| errors::parse_error(py, &e, None))?,
        };
        // Register the root document's path (from `load(path)`, passed as
        // `root_path`) so annotated nodes report `__file__` even without
        // `!include` resolution. The composer stamps root nodes with file_id 0,
        // which lines up with index 0 of the file map. The source is unused here
        // (only includes, skipped below, read it), so keep it `None`.
        match root_path {
            Some(path) => (nodes, vec![path], vec![None]),
            None => (nodes, Vec::new(), Vec::new()),
        }
    };

    // The data rules above apply to the root document only. An included file
    // is composed while its include resolves, and goes through the same
    // decoder once every include has resolved, so an alias bomb or a rejected
    // complex key in it surfaces as the error it would raise as a root
    // document, with `.file` set to that file, and only after any resolution
    // error. Index 0 is the root, already checked; skip it.
    if data_rules.is_some() {
        for (path, source) in file_map.iter().zip(&file_sources).skip(1) {
            if let Some(content) = source {
                let (documents, _) = decode::decode_collecting(
                    content,
                    convert.options_schema,
                    false,
                    convert.reject_complex_keys,
                    false,
                    false,
                    decode::WarnOptions::default(),
                    decode::HandledTags::None,
                )
                .map_err(|e| errors::decode_error(py, &e, Some(&path.to_string_lossy())))?;
                // Only the check matters. The decoded documents nest as deep
                // as the file does, so free them without recursing.
                documents
                    .into_iter()
                    .for_each(crate::stack::drop_value_tree);
            }
        }
    }

    // These checks cover every document of the stream, as the fast path's do,
    // each under its own schema.
    let registry_lookup = convert.tag_policy.registry_lookup();
    let handled = convert.tag_policy.handled_tags(registry_lookup.as_ref());
    if dup_error {
        composer::check_duplicate_keys(
            &nodes,
            convert.options_schema,
            convert.resolve_timestamps,
            handled,
        )
        .map_err(|e| errors::duplicate_key_error(py, &e, None))?;
    } else if dup_warn {
        for warning in composer::collect_duplicate_keys(
            &nodes,
            convert.options_schema,
            convert.resolve_timestamps,
            handled,
        ) {
            errors::log_warning(py, &warning);
        }
    }
    if yaml_11_warn {
        for warning in composer::collect_yaml_11_divergences(&nodes, convert.options_schema) {
            errors::log_warning(py, &warning);
        }
    }

    let options = Reading {
        schema: convert.options_schema,
        resolve_timestamps: convert.resolve_timestamps,
    };
    let root = first_document(&nodes);
    validate_schema_root(py, root, schema, options, handled, &file_map)?;

    // The first document is the one returned. An empty one reads as `None`.
    let Some(root) = root else {
        return Ok(py.None());
    };

    let paths: Vec<String> = file_map
        .iter()
        .map(|p| p.to_string_lossy().into_owned())
        .collect();

    // It is read under its own directive, as the checks above read it.
    let reading = Reading {
        schema: root.document_schema(convert.options_schema),
        resolve_timestamps: convert.resolve_timestamps,
    };
    let anchors = crate::roundtrip::anchors::build_anchor_map(&nodes);
    if annotated {
        annotate_node(
            py,
            root,
            &paths,
            reading,
            convert.tag_policy,
            &anchors,
            convert.annotate_numbers,
        )
    } else {
        node_to_python_with_tags(py, root, reading, convert.tag_policy, &anchors)
    }
}

/// Re-emit each source file touched by an include-aware document, returning the
/// new bytes keyed by path. An unmodified file with a cached source in
/// `file_sources` comes back as that source. Errors if the document was not
/// loaded with `OPT_INCLUDES`, since there is then no file map to write back to.
fn get_include_changes(
    py: Python<'_>,
    doc: &YAMLRocksDocument,
    file_sources: &[Option<String>],
) -> PyResult<HashMap<PathBuf, Vec<u8>>> {
    if doc.file_map.is_empty() {
        return Err(PyValueError::new_err(
            "document was not loaded with OPT_INCLUDES; nothing to write back",
        ));
    }
    crate::include::compute_include_changes(&doc.nodes, &doc.file_map, file_sources)
        .map_err(|e| errors::include_error(py, &e))
}

fn build_emit_options(opts: u64) -> EmitOptions {
    let indent = if opts & OPT_INDENT_4 != 0 { 4 } else { 2 };

    EmitOptions {
        indent,
        sort_keys: opts & OPT_SORT_KEYS != 0,
        flow_style: opts & OPT_FLOW_STYLE != 0,
        explicit_start: opts & OPT_EXPLICIT_START != 0,
        explicit_end: opts & OPT_EXPLICIT_END != 0,
        // The null style is resolved separately (it can fail) and assigned by the
        // caller; default it here so this stays infallible.
        null_style: NullStyle::Empty,
        double_quotes: opts & OPT_SINGLE_QUOTES == 0,
        indentless_sequences: opts & OPT_INDENTLESS_SEQUENCES != 0,
        // Resolved separately from the `width=` argument by the caller.
        width: 0,
        // The target YAML version governs quoting. `OPT_YAML_1_1` selects strict
        // 1.1 (which quotes bare `y`/`n` and sexagesimal so they survive a 1.1
        // reader); `OPT_PYYAML_COMPAT` selects the off-spec 1.1 variant; neither
        // gives the 1.2 default. Same mapping as the load side.
        schema: Schema::new(opts & OPT_YAML_1_1 != 0, opts & OPT_PYYAML_COMPAT != 0),
    }
}

/// Resolve the null style from the option flags. The default is an empty node
/// (`key:`), matching the dominant real-world configuration style; the two flags
/// opt into the alternatives and are mutually exclusive (setting both is a
/// `ValueError`). Shared by `dumps` and the round-trip emitter's edited-in nulls.
pub fn null_style_from_opts(opts: u64) -> PyResult<NullStyle> {
    match (
        opts & OPT_NULL_AS_KEYWORD != 0,
        opts & OPT_NULL_AS_TILDE != 0,
    ) {
        (true, true) => Err(PyValueError::new_err(
            "OPT_NULL_AS_KEYWORD and OPT_NULL_AS_TILDE are mutually exclusive",
        )),
        (true, false) => Ok(NullStyle::Null),
        (false, true) => Ok(NullStyle::Tilde),
        (false, false) => Ok(NullStyle::Empty),
    }
}
