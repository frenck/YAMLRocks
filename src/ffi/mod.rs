pub(crate) mod convert;
pub(crate) mod errors;
mod options;
mod represent;
mod types;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use pyo3::buffer::PyBuffer;
use pyo3::exceptions::{PyTypeError, PyValueError};
use pyo3::prelude::*;
use pyo3::types::{PyByteArray, PyBytes, PyDict, PyList, PyString};

use crate::decode;
use crate::display::{shown, shown_path};
use crate::encode::{self, json::JsonError};
use crate::fallible::{self, OutOfMemory};
use crate::include::{IncludeResolver, SecretEdits, WriteBackError, ROOT_FILE_ID};
use crate::key_text::Reading;
use crate::parser::ParseOptions;
use crate::resolver::Schema;
use crate::roundtrip::data_rules::DataRules;
use crate::roundtrip::document::{
    read_document, write_document, YAMLRocksDocument, YAMLRocksDocumentView,
};
use crate::roundtrip::source_text::{FileSources, SourceText};
use crate::roundtrip::{composer, YamlNode};
use crate::schema::{Budget as SchemaBudget, CheckedSchema};

use convert::{
    annotate_node, node_to_python_with_tags, python_to_value, value_to_python_stream,
    value_to_python_with, EncodeCtx, ObjectArena, TagPolicy,
};
pub(crate) use convert::{int_literal, py_int_from_literal};
use options::{DumpOptions, DuplicateKeys, Entry, LoadArguments, LoadOptions, OptionBits};
pub(crate) use represent::{descriptor_tag, parse_style, scalar_node, style_lossiness};
pub use represent::{YAMLRocksMapping, YAMLRocksScalar, YAMLRocksSequence};
pub use types::{YAMLRocksAnnotatedDict, YAMLRocksAnnotatedList, YAMLRocksTag};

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

/// What a `loads` reads besides its text and its flags: the directory includes
/// resolve against, the file the text came from, and how an undefined
/// `!secret` or `!env_var` is reported.
struct LoadSource<'py> {
    include_dir: Option<PathBuf>,
    /// The on-disk path of the text, when known. Root nodes report it as their
    /// source file in annotated and round-trip modes.
    root_path: Option<PathBuf>,
    missing: MissingPolicies<'py>,
}

/// Report each gathered miss: invoke the callback (if any) and log a WARNING (if
/// the flag is set), in resolution order, with 1-based locations. `undefined`
/// says for the specific tag kind that a name has no value. In text that came
/// from no file, the callback gets `None` for the file and the log gives the
/// line alone. An error the callback raises is placed at the reference, in one
/// of `files` (see [`errors::place_callback_error`]).
fn dispatch_missing(
    py: Python<'_>,
    misses: Vec<crate::include::MissingReference>,
    policy: &MissingRefPolicy<'_>,
    files: &[PathBuf],
    undefined: impl Fn(&str) -> String,
) -> PyResult<()> {
    for miss in misses {
        let file = miss.file.as_deref().map(Path::to_string_lossy);
        let line = miss.span.line + 1;
        if let Some(callback) = &policy.callback {
            callback
                .call1((&miss.name, file.as_deref(), line))
                .map_err(|error| errors::place_callback_error(py, error, Some(miss.span), files))?;
        }
        if policy.warn {
            let place = match &file {
                Some(file) => format!("{}:{line}", shown_path(file.as_ref())),
                None => format!("line {line}"),
            };
            errors::log_warning(py, &format!("{} at {place}", undefined(&shown(&miss.name))));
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
    let secrets = resolver.take_missing_secrets();
    let env_vars = resolver.take_missing_env_vars();
    let files = resolver.files();

    dispatch_missing(py, secrets, &missing.secret, files, |name| {
        format!("secret '{name}' is not defined in any secrets.yaml")
    })?;
    dispatch_missing(py, env_vars, &missing.env_var, files, |name| {
        format!("environment variable '{name}' is not defined")
    })
}

// Option flags for `loads`/`dumps`, in sections by concern. The values form a
// contiguous bit set in definition order, so a new flag takes the next free bit
// at the end, whatever its concern (which is why `OPT_TIMESTAMPS`, a reading
// flag, comes last). It then joins `OPTION_FLAGS` below, which exports it and
// makes `option` accept it. The mask is `u64` because there are more than 32
// flags.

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
/// `OPT_DUPLICATE_KEYS_ERROR`, and setting both raises.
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

// -- Reading: scalar types --

/// Resolve a plain, untagged scalar matching a timestamp shape (`2024-01-15`,
/// `2024-01-15T13:30:45Z`) to a Python `date`/`datetime`, the way PyYAML does.
/// Off by default (YAML 1.2's core schema has no implicit timestamp type, so a
/// timestamp is a string). `OPT_PYYAML_COMPAT` implies this. Only plain scalars
/// resolve: a quoted `"2024-01-15"` stays a string.
pub const OPT_TIMESTAMPS: u64 = 1 << 33;

/// Every option flag by its Python name, in definition order. The module
/// registers the `OPT_*` constants from this list, and [`KNOWN_OPTION_BITS`]
/// is built from it, so a flag cannot be exported without being accepted in
/// `option`, or the reverse.
pub const OPTION_FLAGS: [(&str, u64); 34] = [
    ("OPT_YAML_1_1", OPT_YAML_1_1),
    ("OPT_PYYAML_COMPAT", OPT_PYYAML_COMPAT),
    ("OPT_UPGRADE_1_1", OPT_UPGRADE_1_1),
    ("OPT_YAML_1_1_WARN", OPT_YAML_1_1_WARN),
    ("OPT_ROUND_TRIP", OPT_ROUND_TRIP),
    ("OPT_ANNOTATED", OPT_ANNOTATED),
    ("OPT_ANNOTATE_NUMBERS", OPT_ANNOTATE_NUMBERS),
    ("OPT_INCLUDES", OPT_INCLUDES),
    ("OPT_INCLUDE_DIR_RECURSIVE", OPT_INCLUDE_DIR_RECURSIVE),
    ("OPT_SECRETS", OPT_SECRETS),
    ("OPT_ENV_VAR", OPT_ENV_VAR),
    ("OPT_SECRET_NOT_FOUND_WARN", OPT_SECRET_NOT_FOUND_WARN),
    ("OPT_ENV_VAR_NOT_FOUND_WARN", OPT_ENV_VAR_NOT_FOUND_WARN),
    ("OPT_PASSTHROUGH_TAG", OPT_PASSTHROUGH_TAG),
    ("OPT_DUPLICATE_KEYS_ERROR", OPT_DUPLICATE_KEYS_ERROR),
    ("OPT_DUPLICATE_KEYS_WARN", OPT_DUPLICATE_KEYS_WARN),
    ("OPT_REJECT_COMPLEX_KEYS", OPT_REJECT_COMPLEX_KEYS),
    ("OPT_INDENT_2", OPT_INDENT_2),
    ("OPT_INDENT_4", OPT_INDENT_4),
    ("OPT_INDENTLESS_SEQUENCES", OPT_INDENTLESS_SEQUENCES),
    ("OPT_FLOW_STYLE", OPT_FLOW_STYLE),
    ("OPT_SORT_KEYS", OPT_SORT_KEYS),
    ("OPT_EXPLICIT_START", OPT_EXPLICIT_START),
    ("OPT_EXPLICIT_END", OPT_EXPLICIT_END),
    ("OPT_SINGLE_QUOTES", OPT_SINGLE_QUOTES),
    ("OPT_NULL_AS_KEYWORD", OPT_NULL_AS_KEYWORD),
    ("OPT_NULL_AS_TILDE", OPT_NULL_AS_TILDE),
    ("OPT_SERIALIZE_NUMPY", OPT_SERIALIZE_NUMPY),
    ("OPT_PASSTHROUGH_DATETIME", OPT_PASSTHROUGH_DATETIME),
    ("OPT_PASSTHROUGH_DATACLASS", OPT_PASSTHROUGH_DATACLASS),
    ("OPT_OMIT_MICROSECONDS", OPT_OMIT_MICROSECONDS),
    ("OPT_NAIVE_UTC", OPT_NAIVE_UTC),
    ("OPT_UTC_Z", OPT_UTC_Z),
    ("OPT_TIMESTAMPS", OPT_TIMESTAMPS),
];

/// The bits some option flag uses. An `option` value with any other bit set
/// is rejected.
pub const KNOWN_OPTION_BITS: u64 = {
    let mut mask = 0;
    let mut index = 0;
    while index < OPTION_FLAGS.len() {
        mask |= OPTION_FLAGS[index].1;
        index += 1;
    }
    mask
};

// -- Core functions --

#[pyfunction]
#[pyo3(signature = (data, /, *, option=None, include_dir=None, schema=None, schema_resolver=None, tag_handler=None, tags=None, root_path=None, on_missing_secret=None, on_missing_env_var=None))]
#[allow(clippy::too_many_arguments)]
pub fn loads(
    py: Python<'_>,
    data: &Bound<'_, PyAny>,
    option: Option<OptionBits>,
    include_dir: Option<PathBuf>,
    schema: Option<Py<PyAny>>,
    schema_resolver: Option<Py<PyAny>>,
    tag_handler: Option<Py<PyAny>>,
    tags: Option<Py<PyAny>>,
    // The on-disk path the content was read from, when known (`load(path)`
    // passes it). Root nodes report it as their source file in annotated and
    // round-trip modes, and so does an error; `None` for genuinely in-memory
    // input.
    root_path: Option<PathBuf>,
    // Called once per undefined `!secret` as `on_missing_secret(name, file, line)`
    // instead of raising, so the caller can gather every miss in one pass. The
    // node resolves to `None` and the load continues. Observe-only.
    on_missing_secret: Option<Py<PyAny>>,
    // The `!env_var` counterpart: called per undefined variable (no default) as
    // `on_missing_env_var(name, file, line)` instead of raising.
    on_missing_env_var: Option<Py<PyAny>>,
) -> PyResult<Py<PyAny>> {
    // The flag and argument rules run before the input is read, so a rejected
    // option never costs a parse (or a file read).
    let given = LoadArguments::default()
        .with(LoadArguments::INCLUDE_DIR, include_dir.is_some())
        .with(LoadArguments::TAGS, tags.is_some())
        .with(LoadArguments::TAG_HANDLER, tag_handler.is_some())
        .with(
            LoadArguments::ON_MISSING_SECRET,
            on_missing_secret.is_some(),
        )
        .with(
            LoadArguments::ON_MISSING_ENV_VAR,
            on_missing_env_var.is_some(),
        );
    let options = LoadOptions::from_option(option, given, Entry::Loads)?;

    // A rejected option is about the call, not about the file, so only what
    // comes after names it.
    let root = root_path.clone();
    load_document(
        py,
        data,
        &options,
        include_dir,
        schema,
        schema_resolver,
        tag_handler,
        tags,
        root_path,
        on_missing_secret,
        on_missing_env_var,
    )
    .map_err(|error| errors::name_root_file(py, error, root.as_deref()))
}

/// The one document of `data`, for [`loads`], which documents the arguments and
/// checked the `options`.
#[allow(clippy::too_many_arguments)]
fn load_document(
    py: Python<'_>,
    data: &Bound<'_, PyAny>,
    options: &LoadOptions,
    include_dir: Option<PathBuf>,
    schema: Option<Py<PyAny>>,
    schema_resolver: Option<Py<PyAny>>,
    tag_handler: Option<Py<PyAny>>,
    tags: Option<Py<PyAny>>,
    root_path: Option<PathBuf>,
    on_missing_secret: Option<Py<PyAny>>,
    on_missing_env_var: Option<Py<PyAny>>,
) -> PyResult<Py<PyAny>> {
    // `schema` is reserved for JSON Schema validation (see `validate_schema`,
    // applied below when provided). It is either a schema `dict` or the string
    // `"auto"`, in which case the in-file `# yaml-language-server: $schema=...`
    // directive is detected and resolved via `schema_resolver`.
    let input = extract_input(data)?;
    let schema = resolve_schema_arg(py, &input, schema.as_ref(), schema_resolver.as_ref())?;
    // Checked here, once for every path below, so a malformed schema raises
    // whatever the document holds, also when that is nothing.
    let schema_objects = ObjectArena::new();
    let schema = schema
        .as_ref()
        .map(|schema| check_schema_arg(py, schema.bind(py), &schema_objects))
        .transpose()?;
    let registry = bind_registry(py, tags.as_ref())?;
    // How to handle an undefined `!secret`/`!env_var` (default: raise).
    let source = LoadSource {
        include_dir,
        root_path,
        missing: MissingPolicies {
            secret: MissingRefPolicy {
                warn: options.secret_not_found_warn,
                callback: on_missing_secret.as_ref().map(|c| c.bind(py).clone()),
            },
            env_var: MissingRefPolicy {
                warn: options.env_var_not_found_warn,
                callback: on_missing_env_var.as_ref().map(|c| c.bind(py).clone()),
            },
        },
    };

    if options.round_trip {
        return loads_roundtrip(py, &input, options, source, schema.as_ref());
    }

    // Annotated mode and any application-tag resolution need source spans, so
    // they route through the rich AST rather than the fast-path Value tree.
    if options.annotated || options.resolve_tags.any() {
        let handler = tag_handler.as_ref().map(|h| h.bind(py));
        let tag_policy = TagPolicy {
            registry: registry.as_ref(),
            handler,
            passthrough: options.passthrough_tags,
        };
        return loads_via_ast(py, &input, options, tag_policy, source, schema.as_ref());
    }

    let handler = tag_handler.as_ref().map(|h| h.bind(py));
    let tag_policy = TagPolicy {
        registry: registry.as_ref(),
        handler,
        passthrough: options.passthrough_tags,
    };
    let registry_lookup = tag_policy.registry_lookup();
    let handled_tags = tag_policy.handled_tags(registry_lookup.as_ref());

    // The scan/parse/resolve work touches no Python objects, so release the GIL
    // around it. This is what lets `async_loads` run off the event loop thread
    // without blocking it (and gives true parallelism on free-threaded builds).
    let (documents, warnings) = py
        .detach(|| {
            decode::decode_collecting(
                &input,
                options.schema,
                options.duplicate_keys == DuplicateKeys::Error,
                options.reject_complex_keys,
                options.resolve_timestamps,
                // `loads` returns one document. PyYAML's `safe_load` raises on a
                // stream with more, so compat mode does too rather than silently
                // dropping the rest.
                options.pyyaml_compat,
                options.warn_options(),
                handled_tags,
            )
        })
        .map_err(|e| errors::decode_error(py, &e, &[]))?;
    errors::log_load_warnings(py, &warnings, source.root_path.as_deref(), &[]);

    if documents.is_empty() {
        return Ok(py.None());
    }

    if let Some(schema) = schema.as_ref() {
        let validated = validate_schema(py, &input, schema, options.reading(), handled_tags);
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
    option: Option<OptionBits>,
    tag_handler: Option<Py<PyAny>>,
    tags: Option<Py<PyAny>>,
) -> PyResult<Py<PyAny>> {
    load_documents(py, data, None, option, tag_handler, tags)
}

/// Private hook for `load_all`: `loads_all(data)` for the content of the file
/// at `path`, which an error or a logged warning then names. Not part of the
/// public API.
#[pyfunction]
#[pyo3(name = "_loads_all_from", signature = (data, path, /, *, option=None, tag_handler=None, tags=None))]
pub fn loads_all_from(
    py: Python<'_>,
    data: &Bound<'_, PyAny>,
    path: Option<PathBuf>,
    option: Option<OptionBits>,
    tag_handler: Option<Py<PyAny>>,
    tags: Option<Py<PyAny>>,
) -> PyResult<Py<PyAny>> {
    load_documents(py, data, path.as_deref(), option, tag_handler, tags)
        .map_err(|error| errors::name_root_file(py, error, path.as_deref()))
}

/// Every document of `data`, for `loads_all`. `path` is the file it was read
/// from, when known.
fn load_documents(
    py: Python<'_>,
    data: &Bound<'_, PyAny>,
    path: Option<&Path>,
    option: Option<OptionBits>,
    tag_handler: Option<Py<PyAny>>,
    tags: Option<Py<PyAny>>,
) -> PyResult<Py<PyAny>> {
    let given = LoadArguments::default()
        .with(LoadArguments::TAGS, tags.is_some())
        .with(LoadArguments::TAG_HANDLER, tag_handler.is_some());
    let options = LoadOptions::from_option(option, given, Entry::LoadsAll)?;
    let input = extract_input(data)?;
    // A `%YAML` directive overrides the schema the options select (see
    // `loads`), but only for the one document it opens, so every reader below
    // picks the schema document by document. A document without a directive
    // reads under the options' one, whatever the documents before it declared.
    let options_schema = options.schema;

    let registry = bind_registry(py, tags.as_ref())?;
    let handler = tag_handler.as_ref().map(|h| h.bind(py));
    let tag_policy = TagPolicy {
        registry: registry.as_ref(),
        handler,
        passthrough: options.passthrough_tags,
    };

    if options.round_trip {
        let parse_options = ParseOptions::for_schema(options_schema);
        let documents = composer::compose_all_with_source(&input, parse_options)
            .map_err(|e| errors::parse_error(py, &e, &[]))?;
        let list = PyList::empty(py);
        // The documents share the text of the stream: their positions count from
        // its start, and one index of its characters serves them all.
        let stream = SourceText::new(fallible::copy_text(&input)?);
        for (node, own_text) in documents {
            let document_schema = node.document_schema(options_schema);
            let mut nodes = vec![node];
            prepare_roundtrip_nodes(py, &mut nodes, &options, path, &[])?;
            if options.upgrade && parse_options.lenient_flow_indent {
                crate::roundtrip::upgrade::mark_lenient_only_files_modified(
                    &mut nodes,
                    &stream[own_text.clone()],
                    &[],
                );
            }
            let doc = YAMLRocksDocument::new(nodes)
                .with_source(Arc::clone(&stream), own_text)?
                .with_null_style(options.null_style)
                .with_double_quotes(options.double_quotes)
                .with_upgraded(options.upgrade)
                .with_schema(if options.upgrade {
                    Schema::Yaml12
                } else {
                    document_schema
                })
                .with_resolve_timestamps(options.resolve_timestamps);
            list.append(Py::new(py, doc)?)?;
        }
        return Ok(list.into_any().unbind());
    }

    // Annotated mode needs source spans, so each document routes through the
    // rich AST rather than the fast-path `Value` tree. Empty `---` documents are
    // kept (as null) so the document count matches the fast path and PyYAML.
    if options.annotated {
        // Reject exactly what the default path rejects, with its message, by
        // holding every document to the decoder's data rules; see
        // `loads_via_ast`.
        let rules = DataRules {
            reject_complex_keys: options.reject_complex_keys,
        };
        let nodes =
            composer::compose_all_data(&input, ParseOptions::for_schema(options_schema), rules)
                .map_err(|e| errors::decode_error(py, &e, &[]))?;
        let registry_lookup = tag_policy.registry_lookup();
        let handled = tag_policy.handled_tags(registry_lookup.as_ref());
        match options.duplicate_keys {
            DuplicateKeys::Error => composer::check_duplicate_keys(
                &nodes,
                options_schema,
                options.resolve_timestamps,
                handled,
            )
            .map_err(|e| errors::duplicate_key_error(py, &e, &[]))?,
            DuplicateKeys::Warn => {
                let warnings = composer::collect_duplicate_keys(
                    &nodes,
                    options_schema,
                    options.resolve_timestamps,
                    handled,
                )?;
                errors::log_load_warnings(py, &warnings, path, &[]);
            }
            DuplicateKeys::Allow => {}
        }
        if options.yaml_11_warn {
            let warnings = composer::collect_yaml_11_divergences(&nodes, options_schema);
            errors::log_load_warnings(py, &warnings, path, &[]);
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
                    resolve_timestamps: options.resolve_timestamps,
                },
                tag_policy,
                &anchors,
                options.annotate_numbers,
            )?)?;
        }
        return Ok(list.into_any().unbind());
    }

    let registry_lookup = tag_policy.registry_lookup();
    let handled_tags = tag_policy.handled_tags(registry_lookup.as_ref());
    // GIL-free scan/parse/resolve (see `loads`); materialization below re-takes it.
    let (documents, warnings) = py
        .detach(|| {
            decode::decode_collecting(
                &input,
                options_schema,
                options.duplicate_keys == DuplicateKeys::Error,
                options.reject_complex_keys,
                options.resolve_timestamps,
                false,
                options.warn_options(),
                handled_tags,
            )
        })
        .map_err(|e| errors::decode_error(py, &e, &[]))?;
    errors::log_load_warnings(py, &warnings, path, &[]);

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
    match crate::schema::find_schema_ref(&input) {
        Some((reference, _)) => Ok(PyString::new(py, reference).into_any().unbind()),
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
    option: Option<OptionBits>,
    serializers: Option<Py<PyDict>>,
    width: Option<usize>,
    represent: Option<Py<PyAny>>,
) -> PyResult<Py<PyAny>> {
    let options = DumpOptions::from_option(option, Entry::Dumps, represent.is_some())?;

    // A round-trip document re-emits from its own preserved layout, so none of
    // the emit-shaping arguments apply to it. Passing one is a mistake worth
    // hearing about, not something to drop on the floor.
    if let Ok(doc) = obj.cast::<YAMLRocksDocument>() {
        let given: Vec<&str> = [
            ("width", width.is_some()),
            ("serializers", serializers.is_some()),
            ("default", default.is_some()),
            ("represent", represent.is_some()),
        ]
        .into_iter()
        .filter_map(|(name, given)| given.then_some(name))
        .collect();
        options::check_document_dump("dumps()", option, &given)?;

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
    // below. It comes from `DumpOptions::encode_ctx`, which `to_json` calls as
    // well, so a new encode option is wired in one place and cannot be silently
    // missed by one path (which would break the deferred byte-for-byte parity
    // between the represent branch and the plain path).
    let ctx = options.encode_ctx(default.as_ref(), serializers.as_ref());

    // A `represent` callback shapes how the host's own objects emit, including
    // builtins, with per-value style and tags. Lower the object into a synthetic
    // round-trip node tree and emit it through the round-trip emitter, which
    // speaks per-node style/tag/flow; the fast `Value` emitter does not. See
    // ADR-021.
    if let Some(represent) = represent {
        let null_style = options.null_style;
        let mut node = represent::represent_to_node(py, obj, represent.bind(py), ctx, &options)?;
        // The `---` start marker rides on the root node; the `...` end marker is
        // appended by the emitter.
        node.explicit_start = options.explicit_start;
        let dump = options.dump_config(width.unwrap_or(0));
        let bytes = py.detach(|| {
            let bytes = crate::roundtrip::emit::emit_roundtrip_dump(&node, null_style, dump);
            // Free the synthetic AST while the GIL is still detached.
            drop(node);
            bytes
        });
        return Ok(output_bytes(py, &bytes?)?.into_any().unbind());
    }

    // Best-effort line wrapping; 0 (the default) leaves lines unwrapped.
    let emit_options = options.emit_options(width.unwrap_or(0));
    let arena = ObjectArena::with_unique_keys(options.written_reading(), options.sort_keys);
    let value = python_to_value(py, obj, &arena, ctx)?;
    // Emission is pure Rust over the value tree, so release the GIL for it; this
    // is what makes `async_dumps` non-blocking on the event loop. The tree's
    // strings point into `str` objects `arena` holds a reference to, and a `str`
    // never changes, so other threads running meanwhile cannot free or alter
    // them. `arena` itself is dropped only once this thread is attached again.
    let bytes = py.detach(|| {
        let bytes = encode::encode(&value, &emit_options);
        // Drop the value tree iteratively (still GIL-free) so a deeply nested
        // object cannot overflow the stack on teardown. See [`crate::stack`].
        crate::stack::drop_value_tree(value);
        bytes
    });
    Ok(output_bytes(py, &bytes?)?.into_any().unbind())
}

#[pyfunction]
#[pyo3(signature = (obj, /, *, default=None, option=None))]
pub fn to_json(
    py: Python<'_>,
    obj: &Bound<'_, PyAny>,
    default: Option<Py<PyAny>>,
    option: Option<OptionBits>,
) -> PyResult<Py<PyAny>> {
    let options = DumpOptions::from_option(option, Entry::ToJson, false)?;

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

    // Custom tags carry no JSON meaning; `Value::Tagged` emits its inner
    // value and the tag is dropped, so no registry is consulted here.
    let ctx = options.encode_ctx(default.as_ref(), None);
    let arena = ObjectArena::new();
    let value = python_to_value(py, target, &arena, ctx)?;

    // JSON is compact by default; OPT_INDENT_2/4 pretty-print, OPT_SORT_KEYS sorts.
    let json_options = options.json_options();
    let bytes = py.detach(|| {
        let bytes = encode::json::encode_json(&value, &json_options);
        // Drop the value tree iteratively (still GIL-free) so a deeply nested
        // object cannot overflow the stack on teardown. See [`crate::stack`].
        crate::stack::drop_value_tree(value);
        bytes
    });
    let bytes = bytes.map_err(|error| match error {
        JsonError::Unsupported(message) => errors::encode_error(message.to_owned()),
        JsonError::RepeatedKey(key) => errors::encode_error(format!(
            "two keys of a mapping are written as the same JSON key: {key}"
        )),
        JsonError::OutOfMemory => OutOfMemory.into(),
    })?;
    Ok(output_bytes(py, &bytes)?.into_any().unbind())
}

#[pyfunction]
#[pyo3(signature = (doc, /, *, include_dir = None))]
pub fn dump_includes(
    py: Python<'_>,
    doc: &Bound<'_, YAMLRocksDocument>,
    include_dir: Option<PathBuf>,
) -> PyResult<()> {
    // Write-back always targets the document's tracked source paths (recorded
    // when it was loaded). `include_dir` is optional and ignored (it does not
    // rebase writes), so it is accepted only for call-site symmetry with `load`.
    let _ = include_dir;
    let mut doc = write_document(doc)?;
    let (mut changes, secrets) = get_include_changes(py, &doc, &doc.file_sources)?;
    changes.retain(|path, content| !doc.is_written_secrets(path, content));
    let cannot_write = |path: &Path, error: &std::io::Error| {
        PyValueError::new_err(format!("cannot write {}: {error}", shown_path(path)))
    };

    // Every file is checked before the first write, so one that would land
    // outside the include base leaves the others unwritten too.
    doc.confine_write_back(changes.keys())
        .map_err(|error| match error {
            WriteBackError::Outside(error) => errors::include_error(py, &error),
            WriteBackError::Unresolvable { path, error } => cannot_write(&path, &error),
        })?;
    doc.refuse_stale_secrets(&secrets, changes.keys())
        .map_err(|error| errors::include_error(py, &error))?;

    for (path, content) in changes {
        // Replaces a tracked file that was swapped for a symlink since the
        // load, instead of writing through the link.
        crate::safe_io::atomic_write(&path, &content)
            .map_err(|error| cannot_write(&path, &error))?;
        doc.note_written_secrets(&secrets, &path, content);
    }
    doc.saved_secrets = secrets;
    Ok(())
}

#[pyfunction]
#[pyo3(signature = (doc, /))]
pub fn dump_includes_map(py: Python<'_>, doc: &YAMLRocksDocument) -> PyResult<Py<PyAny>> {
    let (changes, _) = get_include_changes(py, doc, &doc.file_sources)?;
    include_changes_to_dict(py, changes)
}

/// Check an `option` argument and return it as a plain int (`None` stays
/// `None`). For a Python wrapper that must reject an invalid value before it
/// reaches a function that reads it (`load` before it reads its source). The
/// wrapper passes the returned int on, so an int-like is asked for its value
/// once.
///
/// `function` names the function the option is for (`"loads"`, `"loads_all"`,
/// `"dumps"` or `"to_json"`), so the flag rules it will apply run here too,
/// with the same messages. A load wrapper also names the optional arguments
/// it was given in `arguments`, for the argument rules; `dump` names
/// `represent` there, which lifts the one conflict it can make sense of.
#[pyfunction]
#[pyo3(name = "_check_option", signature = (option, function=None, arguments=None, /))]
pub fn check_option(
    option: Option<OptionBits>,
    function: Option<&str>,
    arguments: Option<Vec<String>>,
) -> PyResult<Option<u64>> {
    if let Some(function) = function {
        let bits = option.map_or(0, OptionBits::bits);
        let entry = Entry::from_name(function)?;
        let arguments = arguments.unwrap_or_default();

        if matches!(entry, Entry::Dumps) {
            let represent = arguments.iter().any(|name| name == "represent");
            options::check_rules(bits, entry, represent)?;
        } else {
            options::check_rules(bits, entry, false)?;
            options::check_arguments(bits, LoadArguments::from_names(&arguments)?, entry)?;
        }
    }

    Ok(option.map(OptionBits::bits))
}

/// Check what `dump(doc)` was given before it saves a round-trip document in
/// place. That writes the document's own layout, so an option flag or any
/// emit argument (named in `arguments`) raises, as it does for `dumps(doc)`.
#[pyfunction]
#[pyo3(name = "_check_document_save", signature = (option, arguments, /))]
pub fn check_document_save(option: Option<OptionBits>, arguments: Vec<String>) -> PyResult<()> {
    let arguments: Vec<&str> = arguments.iter().map(String::as_str).collect();
    options::check_document_dump("dump()", option, &arguments)
}

/// Private test hook: `dumps(doc)` for a round-trip document, but rendered
/// from the tree even when the document is unmodified.
///
/// An unmodified document normally re-emits its cached source, so a test that
/// asserts byte-for-byte fidelity on it never reaches the emitter. This makes
/// it run the emitter. Not part of the public API.
#[pyfunction]
#[pyo3(name = "_dumps_from_tree", signature = (doc, /))]
pub fn dumps_from_tree(py: Python<'_>, doc: &YAMLRocksDocument) -> PyResult<Py<PyAny>> {
    let bytes = output_bytes(py, &doc.root_bytes_from_tree()?)?;
    Ok(bytes.into_any().unbind())
}

/// Private test hook: the text of the file at `path` when the file that opens
/// there is inside the directory `base`, and `None` when it is outside.
///
/// This is the check an include makes on the file it opened. A load refuses
/// most outside paths before it opens anything, so the tests reach the check
/// here, on every platform. Not part of the public API.
#[pyfunction]
#[pyo3(name = "_read_when_inside", signature = (path, base, /))]
pub fn read_when_inside(path: PathBuf, base: PathBuf) -> PyResult<Option<String>> {
    Ok(crate::include::read_when_inside(&path, &base)?)
}

/// Private test hook: `dump_includes_map(doc)`, but with every included file
/// rendered from the tree, even one whose content is unmodified and whose
/// cached source would otherwise come back. Not part of the public API.
#[pyfunction]
#[pyo3(name = "_dump_includes_map_from_tree", signature = (doc, /))]
pub fn dump_includes_map_from_tree(py: Python<'_>, doc: &YAMLRocksDocument) -> PyResult<Py<PyAny>> {
    if doc.file_map.is_empty() {
        return Err(PyValueError::new_err(
            "document was not loaded with OPT_INCLUDES; nothing to write back",
        ));
    }

    let renderings =
        crate::include::compute_include_renderings(&doc.nodes, &doc.file_map, &doc.file_sources)
            .map_err(|e| errors::include_error(py, &e))?;
    include_changes_to_dict(py, renderings)
}

/// What a dump wrote, as `bytes`. `PyBytes::new` panics when Python has no
/// memory for it, and this is as large as the output is.
pub(crate) fn output_bytes<'py>(py: Python<'py>, output: &[u8]) -> PyResult<Bound<'py, PyBytes>> {
    PyBytes::new_with(py, output.len(), |bytes| {
        bytes.copy_from_slice(output);
        Ok(())
    })
}

/// The write-back `changes` as a Python dict of path string to bytes.
fn include_changes_to_dict(
    py: Python<'_>,
    changes: HashMap<PathBuf, Vec<u8>>,
) -> PyResult<Py<PyAny>> {
    let dict = PyDict::new(py);
    for (path, content) in changes {
        dict.set_item(path.to_string_lossy().as_ref(), output_bytes(py, &content)?)?;
    }
    Ok(dict.into_any().unbind())
}

// -- Internal helpers --

fn extract_input(data: &Bound<'_, PyAny>) -> PyResult<String> {
    if let Ok(s) = data.cast::<PyString>() {
        // `to_str` rejects a string carrying lone surrogates (not valid UTF-8)
        // instead of silently replacing them with U+FFFD, matching the strict
        // handling of `bytes` input and keeping any data loss visible.
        return Ok(fallible::copy_text(s.to_str()?)?);
    }
    if let Ok(b) = data.cast::<PyBytes>() {
        return bytes_to_string(data.py(), b.as_bytes());
    }
    if let Ok(ba) = data.cast::<PyByteArray>() {
        // `to_vec` copies under the bytearray's critical section, so on a
        // free-threaded build another thread cannot resize or free the buffer
        // mid-copy (the GIL alone protects that only on a regular build).
        return owned_bytes_to_string(data.py(), ba.to_vec());
    }
    // memoryview and other buffer-protocol objects.
    if let Ok(buffer) = PyBuffer::<u8>::get(data) {
        let bytes = buffer.to_vec(data.py())?;
        // An object cannot be resized while its buffer is in use, and decoding
        // may release the GIL, so let go of the buffer before that.
        drop(buffer);
        return owned_bytes_to_string(data.py(), bytes);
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
fn bytes_to_string(py: Python<'_>, bytes: &[u8]) -> PyResult<String> {
    match detect_encoding(bytes) {
        Encoding::Utf8 => String::from_utf8(fallible::copy_bytes(bytes)?)
            .map_err(|e| errors::invalid_utf8(py, &e)),
        Encoding::Utf16Le => decode_utf16(bytes, false),
        Encoding::Utf16Be => decode_utf16(bytes, true),
        Encoding::Utf32Le => decode_utf32(bytes, false),
        Encoding::Utf32Be => decode_utf32(bytes, true),
    }
}

/// Like [`bytes_to_string`], but for a buffer that was already copied out of a
/// Python object: UTF-8 input (the common case) reuses the allocation instead of
/// copying the bytes a second time.
fn owned_bytes_to_string(py: Python<'_>, bytes: Vec<u8>) -> PyResult<String> {
    match detect_encoding(&bytes) {
        Encoding::Utf8 => String::from_utf8(bytes).map_err(|e| errors::invalid_utf8(py, &e)),
        _ => bytes_to_string(py, &bytes),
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
    let units = pairs.iter().map(|&pair| {
        if big_endian {
            u16::from_be_bytes(pair)
        } else {
            u16::from_le_bytes(pair)
        }
    });

    let mut text = String::new();
    for character in char::decode_utf16(units) {
        let character =
            character.map_err(|_| errors::decode_message("invalid UTF-16: unpaired surrogate"))?;
        fallible::push_char(&mut text, character)?;
    }
    Ok(text)
}

fn decode_utf32(bytes: &[u8], big_endian: bool) -> PyResult<String> {
    if !bytes.len().is_multiple_of(4) {
        return Err(errors::decode_message(
            "invalid UTF-32: byte count is not a multiple of 4",
        ));
    }
    // The length check above means `as_chunks` leaves no remainder.
    let (quads, _) = bytes.as_chunks::<4>();

    let mut text = String::new();
    for &quad in quads {
        let code = if big_endian {
            u32::from_be_bytes(quad)
        } else {
            u32::from_le_bytes(quad)
        };
        let character = char::from_u32(code)
            .ok_or_else(|| errors::decode_message("invalid UTF-32: not a Unicode scalar value"))?;
        fallible::push_char(&mut text, character)?;
    }
    Ok(text)
}

/// Resolve the `schema` argument to a concrete schema object (or `None`).
///
/// - A schema `dict` (or any non-string value) is returned unchanged. Passing
///   a `schema_resolver` next to it is an error, as it is with no schema.
/// - The string `"auto"` triggers in-file detection: the
///   `# yaml-language-server: $schema=...` directive is read from `input` and,
///   if present, passed to `schema_resolver` (a caller-supplied callable
///   `ref -> dict | None`). Validation is skipped when there is no directive or
///   the resolver returns `None`. An error the resolver raises is placed at the
///   reference (see [`errors::place_callback_error`]).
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
    let is_auto = schema.is_some_and(|schema| {
        schema
            .bind(py)
            .cast::<PyString>()
            .is_ok_and(|s| s.to_str().is_ok_and(|s| s == "auto"))
    });

    if !is_auto {
        // A resolver next to a schema of the caller's own would be two
        // sources for one schema, with the resolver the one never asked.
        if schema_resolver.is_some() {
            return Err(PyValueError::new_err(
                "schema_resolver requires schema=\"auto\"",
            ));
        }

        return Ok(schema.map(|schema| schema.clone_ref(py)));
    }

    let Some(resolver) = schema_resolver else {
        return Err(PyValueError::new_err(
            "schema=\"auto\" requires a schema_resolver callable to resolve the in-file reference",
        ));
    };

    let Some((reference, span)) = crate::schema::find_schema_ref(input) else {
        return Ok(None);
    };

    let resolved = resolver
        .bind(py)
        .call1((reference,))
        .map_err(|error| errors::place_callback_error(py, error, Some(span), &[]))?;
    if resolved.is_none() {
        return Ok(None);
    }
    Ok(Some(resolved.unbind()))
}

/// Convert the resolved `schema` argument and check that the validator can use
/// all of it. The result borrows its strings from the objects `arena` keeps.
fn check_schema_arg<'a, 'py>(
    py: Python<'py>,
    schema: &'a Bound<'py, PyAny>,
    arena: &'a ObjectArena<'py>,
) -> PyResult<CheckedSchema<'a>> {
    let schema = python_to_value(py, schema, arena, EncodeCtx::default())?;
    CheckedSchema::new(schema).map_err(errors::malformed_schema)
}

/// Validate `input` against a JSON Schema. Re-parses to the rich AST so that
/// errors carry an accurate source location.
fn validate_schema(
    py: Python<'_>,
    input: &str,
    schema: &CheckedSchema<'_>,
    options: Reading,
    handled: decode::HandledTags<'_>,
) -> PyResult<()> {
    let nodes = composer::compose_with(input, ParseOptions::for_schema(options.schema))
        .map_err(|e| errors::parse_error(py, &e, &[]))?;
    validate_schema_root(
        py,
        first_document(&nodes),
        Some(schema),
        options,
        handled,
        &[],
        &mut SchemaBudget::new(),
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
        .empty_documents()
        .is_some_and(|empty| !empty.before.is_empty());
    (!follows_empty).then_some(root)
}

/// Validate the document `root` is the root of against `schema`, reading its
/// scalars as `options`, the load's, say, though under its own `%YAML`
/// directive when it has one. `handled` are the custom tags the load hands to
/// the caller. `files` are the paths of the files the load read, by
/// `file_id`, to name the one an error is in. An empty document has no root,
/// and nothing to validate. `budget` is the load's: a load that validates
/// several documents passes the same one for each.
fn validate_schema_root(
    py: Python<'_>,
    root: Option<&YamlNode>,
    schema: Option<&CheckedSchema<'_>>,
    options: Reading,
    handled: decode::HandledTags<'_>,
    files: &[PathBuf],
    budget: &mut SchemaBudget,
) -> PyResult<()> {
    let (Some(root), Some(schema)) = (root, schema) else {
        return Ok(());
    };
    let reading = Reading {
        schema: root.document_schema(options.schema),
        ..options
    };
    validate_schema_node(py, root, schema, reading, handled, files, budget)
}

fn validate_schema_node(
    py: Python<'_>,
    root: &YamlNode,
    schema: &CheckedSchema<'_>,
    reading: Reading,
    handled: decode::HandledTags<'_>,
    files: &[PathBuf],
    budget: &mut SchemaBudget,
) -> PyResult<()> {
    let validated = crate::schema::validate(root, schema, reading, handled, budget);
    let schema_errors = validated.map_err(|e| errors::decode_error(py, &e, files))?;
    if let Some(e) = schema_errors.first() {
        return Err(errors::schema_error(py, e, files));
    }
    Ok(())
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
/// `options.schema` is the schema the load's options select. Each root of
/// `nodes` with a `%YAML` directive of its own is checked and upgraded under
/// the schema that directive picks instead, so a document already declared
/// `%YAML 1.2` is never read as 1.1.
///
/// `files` are the paths of the files the load read, by `file_id`, to name the
/// one an error or a warning is in. `root_path` is the root document's, when it
/// was read from a file.
fn prepare_roundtrip_nodes(
    py: Python<'_>,
    nodes: &mut [YamlNode],
    options: &LoadOptions,
    root_path: Option<&Path>,
    files: &[PathBuf],
) -> PyResult<()> {
    let options_schema = options.schema;
    if options.yaml_11_warn {
        let warnings = composer::collect_yaml_11_divergences(nodes, options_schema);
        errors::log_load_warnings(py, &warnings, root_path, files);
    }

    // A round-trip document runs no tag handler, so every custom tag is
    // transparent to a key's identity, as `to_dict()` drops it.
    let handled = decode::HandledTags::None;
    let resolve_timestamps = options.resolve_timestamps;
    match options.duplicate_keys {
        DuplicateKeys::Error => {
            composer::check_duplicate_keys(nodes, options_schema, resolve_timestamps, handled)
                .map_err(|e| errors::duplicate_key_error(py, &e, files))?;
        }
        DuplicateKeys::Warn => {
            let warnings = composer::collect_duplicate_keys(
                nodes,
                options_schema,
                resolve_timestamps,
                handled,
            )?;
            errors::log_load_warnings(py, &warnings, root_path, files);
        }
        DuplicateKeys::Allow => {}
    }

    if options.upgrade {
        crate::roundtrip::upgrade::upgrade_to_yaml_1_2(nodes, options_schema);
    }
    Ok(())
}

/// The resolver for a load's tags, rooted at the load's `include_dir`.
///
/// There is no fallback base: the argument rules refuse `OPT_INCLUDES` and
/// `OPT_SECRETS` without an `include_dir`, so a load gets here without one only
/// when it resolves `!env_var` alone, which reads no file. That resolver has no
/// base at all and reads nothing from disk, rather than borrowing the current
/// directory.
fn include_resolver(
    options: &LoadOptions,
    include_dir: Option<&Path>,
    missing: &MissingPolicies<'_>,
    parse_options: ParseOptions,
) -> IncludeResolver {
    let tags = options.resolve_tags;
    let resolver = match include_dir {
        Some(include_dir) => IncludeResolver::new(include_dir, tags),
        None => IncludeResolver::without_base(tags),
    };

    resolver
        .with_dir_recursive(options.include_dir_recursive)
        .with_parse_options(parse_options)
        .with_collect_missing_secrets(missing.secret.collect())
        .with_collect_missing_env_vars(missing.env_var.collect())
}

/// Load `input` as a round-trip document. `options.schema` is the schema the
/// load's options select, which each document without a `%YAML` directive of
/// its own reads under.
fn loads_roundtrip(
    py: Python<'_>,
    input: &str,
    options: &LoadOptions,
    source: LoadSource<'_>,
    schema: Option<&CheckedSchema<'_>>,
) -> PyResult<Py<PyAny>> {
    let null_style = options.null_style;
    let options_schema = options.schema;
    let upgrade = options.upgrade;
    let tags = options.resolve_tags;
    let parse_options = ParseOptions::for_schema(options_schema);
    let (mut nodes, file_map, file_sources, include_base) = if tags.any() {
        let mut resolver = include_resolver(
            options,
            source.include_dir.as_deref(),
            &source.missing,
            parse_options,
        );
        let nodes = resolver
            .load_str(input, source.root_path.clone())
            .map_err(|e| errors::include_error(py, &e))?;
        // Surface any non-fatal diagnostics gathered during resolution.
        let warnings = resolver.take_warnings();
        errors::log_load_warnings(py, &warnings, source.root_path.as_deref(), resolver.files());
        report_missing_refs(py, &mut resolver, &source.missing)?;
        let include_base = resolver.canonical_base().map(Path::to_path_buf);
        let (file_map, file_sources) = resolver.into_parts();
        (nodes, file_map, file_sources, include_base)
    } else {
        let nodes = composer::compose_with(input, parse_options)
            .map_err(|e| errors::parse_error(py, &e, &[]))?;
        (nodes, Vec::new(), Vec::new(), None)
    };

    // A stream that is a single document never writes it as its own text:
    // unmodified it is the cached source, edited it is rebuilt, and the
    // upgrade stamps its directive on the bytes. The text would only double
    // the memory a large file holds.
    if let [root] = nodes.as_mut_slice() {
        if root.empty_documents().is_none() {
            root.set_document_text(None);
        }
    }

    // A stream of only empty documents (`---\n`, `--- # note\n`) has no root
    // to carry them, and the roots are all either branch above hands back. The
    // document keeps them itself, so its tree still holds every document. Such
    // a stream is nothing but markers, directives and comments, so composing it
    // once more costs next to nothing, and a stream with a root never pays.
    let rootless = if nodes.is_empty() {
        composer::compose_stream_with(input, parse_options)
            .map_err(|e| errors::parse_error(py, &e, &[]))?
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
        options,
        source.root_path.as_deref(),
        &file_map,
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
    let handled = decode::HandledTags::None;
    // A round-trip document holds every document of the stream, and writes
    // them all back, so the schema checks each of them. An empty document has
    // no root, and nothing to check. They share one budget, or a stream of
    // documents that each take long to check would take that long each.
    let mut schema_budget = SchemaBudget::new();

    for root in &nodes {
        validate_schema_root(
            py,
            Some(root),
            schema,
            options.reading(),
            handled,
            &file_map,
            &mut schema_budget,
        )?;
    }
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
        .with_root_is_a_file(source.root_path.is_some())
        .with_include_base(include_base)
        .with_source(SourceText::new(input.to_owned()), 0..input.len())?
        .with_rootless_stream(
            rootless.empty_documents,
            rootless.text_without_documents,
            rootless.leading_bom,
        )
        .with_null_style(null_style)
        .with_double_quotes(options.double_quotes)
        .with_upgraded(upgrade)
        .with_schema(emit_schema)
        // A later document of the stream reads under its own `%YAML`
        // directive, as the checks above read it, not under the first one's.
        .with_options_schema(options_schema)
        .with_resolve_timestamps(options.resolve_timestamps)
        .with_include_dir_recursive(options.include_dir_recursive)
        .with_missing_kept(
            source.missing.secret.collect(),
            source.missing.env_var.collect(),
        )
        .with_resolve_tags(tags);
    Ok(Py::new(py, doc)?.into_any())
}

/// Load via the rich AST, used for annotated mode and application-tag
/// resolution. Both need source spans that the fast-path `Value` tree omits.
fn loads_via_ast(
    py: Python<'_>,
    input: &str,
    options: &LoadOptions,
    tag_policy: TagPolicy<'_, '_>,
    source: LoadSource<'_>,
    schema: Option<&CheckedSchema<'_>>,
) -> PyResult<Py<PyAny>> {
    let options_schema = options.schema;
    let annotated = options.annotated;
    let reject_complex_keys = options.reject_complex_keys;
    // Annotated mode must reject exactly what the default (fast) path rejects,
    // with the same error at the same position, and so must a tag-resolving
    // load that rejects complex keys. The composer shares the grammar and the
    // stream rules with the decoder; for such a load it also holds the root
    // document to the decoder's data rules (the alias expansion budget, and
    // complex keys when rejected), reporting the decoder's own errors. Round-trip
    // and plain tag-resolution loads keep aliases and complex keys as written.
    let data_rules = (annotated || reject_complex_keys).then_some(DataRules {
        reject_complex_keys,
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
    // PyYAML compat is what makes `loads` hold a stream to one document.
    if options.pyyaml_compat && decode::has_document_marker(input) {
        let checked = py.detach(|| {
            decode::decode_collecting(
                input,
                options_schema,
                false,
                reject_complex_keys,
                false,
                true,
                decode::WarnOptions::default(),
                decode::HandledTags::None,
            )
        });
        if let Err(error) = checked {
            // Without the memory to finish the check, the rule is not known to
            // hold, so that is an error too and not a pass.
            if matches!(
                error.kind,
                decode::DecodeErrorKind::ExtraDocument | decode::DecodeErrorKind::OutOfMemory
            ) {
                return Err(errors::decode_error(py, &error, &[]));
            }
        }
    }

    let parse_options = ParseOptions::for_schema(options_schema);
    let tags = options.resolve_tags;
    let root_path = source.root_path;
    let mut repeated_nodes = 0;
    let (nodes, file_map, file_sources) = if tags.any() {
        let mut resolver = include_resolver(
            options,
            source.include_dir.as_deref(),
            &source.missing,
            parse_options,
        );
        let resolved = match data_rules {
            // Under the data rules the root is composed here, so its error is
            // the decoder's, reported like `loads` reports it (no `.file`).
            Some(rules) => {
                let roots = composer::compose_data(input, parse_options, rules)
                    .map_err(|e| errors::decode_error(py, &e, &[]))?;
                resolver.load_composed(input, root_path.clone(), roots)
            }
            None => resolver.load_str(input, root_path.clone()),
        };
        let nodes = resolved.map_err(|e| errors::include_error(py, &e))?;
        // Surface any non-fatal diagnostics gathered during resolution.
        let warnings = resolver.take_warnings();
        errors::log_load_warnings(py, &warnings, root_path.as_deref(), resolver.files());
        report_missing_refs(py, &mut resolver, &source.missing)?;
        repeated_nodes = resolver.repeated_nodes();
        let (file_map, file_sources) = resolver.into_parts();
        (nodes, file_map, file_sources)
    } else {
        let nodes = match data_rules {
            Some(rules) => composer::compose_data(input, parse_options, rules)
                .map_err(|e| errors::decode_error(py, &e, &[]))?,
            None => composer::compose_with(input, parse_options)
                .map_err(|e| errors::parse_error(py, &e, &[]))?,
        };
        // Register the root document's path (from `load(path)`, passed as
        // `root_path`) so annotated nodes report `__file__` even without
        // `!include` resolution. The composer stamps root nodes with file_id 0,
        // which lines up with index 0 of the file map. The source is unused here
        // (only includes, skipped below, read it), so keep it `None`.
        match &root_path {
            Some(path) => (nodes, vec![path.clone()], vec![None]),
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
        for (file_id, source) in file_sources.iter().enumerate().skip(1) {
            if let Some(content) = source {
                let (documents, _) = decode::decode_collecting(
                    content,
                    options_schema,
                    false,
                    reject_complex_keys,
                    false,
                    false,
                    decode::WarnOptions::default(),
                    decode::HandledTags::None,
                )
                .map_err(|mut e| {
                    // The decoder reads one text and knows no other.
                    e.span.file_id = file_id as u32;
                    errors::decode_error(py, &e, &file_map)
                })?;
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
    let registry_lookup = tag_policy.registry_lookup();
    let handled = tag_policy.handled_tags(registry_lookup.as_ref());
    let resolve_timestamps = options.resolve_timestamps;
    match options.duplicate_keys {
        DuplicateKeys::Error => {
            composer::check_duplicate_keys(&nodes, options_schema, resolve_timestamps, handled)
                .map_err(|e| errors::duplicate_key_error(py, &e, &file_map))?;
        }
        DuplicateKeys::Warn => {
            let warnings = composer::collect_duplicate_keys(
                &nodes,
                options_schema,
                resolve_timestamps,
                handled,
            )?;
            errors::log_load_warnings(py, &warnings, root_path.as_deref(), &file_map);
        }
        DuplicateKeys::Allow => {}
    }
    if options.yaml_11_warn {
        let warnings = composer::collect_yaml_11_divergences(&nodes, options_schema);
        errors::log_load_warnings(py, &warnings, root_path.as_deref(), &file_map);
    }

    let root = first_document(&nodes);
    validate_schema_root(
        py,
        root,
        schema,
        options.reading(),
        handled,
        &file_map,
        &mut SchemaBudget::new(),
    )?;

    // The first document is the one returned. An empty one reads as `None`.
    let Some(root) = root else {
        return Ok(py.None());
    };

    // Text that came from no file has a placeholder for a path in the file map,
    // which is not one to show.
    let mut paths: Vec<Option<String>> = file_map
        .iter()
        .map(|path| Some(path.to_string_lossy().into_owned()))
        .collect();
    if root_path.is_none() {
        if let Some(root) = paths.get_mut(ROOT_FILE_ID as usize) {
            *root = None;
        }
    }

    // It is read under its own directive, as the checks above read it.
    let reading = Reading {
        schema: root.document_schema(options_schema),
        resolve_timestamps,
    };
    // The aliases this read meets and the files the load repeated share one
    // budget.
    let anchors = crate::roundtrip::anchors::build_anchor_map(&nodes)
        .with_files(&file_map)
        .with_expanded(repeated_nodes);
    if annotated {
        annotate_node(
            py,
            root,
            &paths,
            reading,
            tag_policy,
            &anchors,
            options.annotate_numbers,
        )
    } else {
        node_to_python_with_tags(py, root, reading, tag_policy, &anchors)
    }
}

/// Re-emit each source file touched by an include-aware document, returning the
/// new bytes keyed by path. An unmodified file with a cached source in
/// `file_sources` comes back as that source. A `secrets.yaml` is only among
/// them when an edit changed a secret in it; those edits come along. Errors if the document was not
/// loaded with `OPT_INCLUDES`, since there is then no file map to write back to.
fn get_include_changes(
    py: Python<'_>,
    doc: &YAMLRocksDocument,
    file_sources: &FileSources,
) -> PyResult<(HashMap<PathBuf, Vec<u8>>, SecretEdits)> {
    if doc.file_map.is_empty() {
        return Err(PyValueError::new_err(
            "document was not loaded with OPT_INCLUDES; nothing to write back",
        ));
    }
    crate::include::secret_edits(&doc.nodes, &doc.file_map, &doc.saved_secrets)
        .and_then(|secrets| {
            crate::include::compute_include_changes(
                &doc.nodes,
                &doc.file_map,
                file_sources,
                &secrets,
            )
            .map(|changes| (changes, secrets))
        })
        .map_err(|e| errors::include_error(py, &e))
}
