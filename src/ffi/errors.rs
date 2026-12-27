//! Build the Python exception hierarchy (defined in `yamlrocks.exceptions`) from
//! the core's internal error types, populating the structured `file`/`line`/
//! `column` attributes (and `include_stack`/`schema_path` where relevant).

use std::path::{Path, PathBuf};
use std::string::FromUtf8Error;

use pyo3::exceptions::{PyMemoryError, PyTypeError, PyValueError};
use pyo3::import_exception;
use pyo3::prelude::*;
use pyo3::types::PyList;
use pyo3::PyErrArguments;

use crate::decode::{DecodeError, DecodeErrorKind, LoadWarning};
use crate::display::shown_path;
use crate::fallible::OutOfMemory;
use crate::include::{IncludeError, IncludeErrorKind, ROOT_FILE_ID};
use crate::scanner::{invalid_utf8_error, ScanError, ScanErrorKind, Span};
use crate::schema::{MalformedSchema, SchemaError};

import_exception!(yamlrocks.exceptions, YAMLRocksError);
import_exception!(yamlrocks.exceptions, YAMLRocksDecodeError);
import_exception!(yamlrocks.exceptions, YAMLRocksParseError);
import_exception!(yamlrocks.exceptions, YAMLRocksDuplicateKeyError);
import_exception!(yamlrocks.exceptions, YAMLRocksComplexKeyError);
import_exception!(yamlrocks.exceptions, YAMLRocksSchemaError);
import_exception!(yamlrocks.exceptions, YAMLRocksIncludeError);
import_exception!(yamlrocks.exceptions, YAMLRocksIncludeNotFoundError);
import_exception!(yamlrocks.exceptions, YAMLRocksCircularIncludeError);
import_exception!(yamlrocks.exceptions, YAMLRocksIncludeDepthError);
import_exception!(yamlrocks.exceptions, YAMLRocksIncludeConfinementError);
import_exception!(yamlrocks.exceptions, YAMLRocksSecretNotFoundError);
import_exception!(yamlrocks.exceptions, YAMLRocksEnvVarError);
import_exception!(yamlrocks.exceptions, YAMLRocksEncodeError);
import_exception!(yamlrocks.exceptions, YAMLRocksUnserializableError);
import_exception!(yamlrocks.exceptions, YAMLRocksOptionError);

/// Emit a non-fatal diagnostic through Python's standard `logging`, on the
/// `yamlrocks` logger at WARNING level. Unlike a raised exception this never
/// interrupts a load: the caller keeps the (last-wins) result and continues.
///
/// Logging is chosen over `warnings.warn` deliberately: a log record is trivial
/// to route or silence with the standard logging configuration, whereas a
/// warning category obliges every caller to manage `warnings` filters. Any
/// failure to log is swallowed, since a diagnostic must never become fatal.
pub fn log_warning(py: Python<'_>, message: &str) {
    let _ = (|| -> PyResult<()> {
        let logger = py
            .import("logging")?
            .call_method1("getLogger", ("yamlrocks",))?;
        logger.call_method1("warning", (message,))?;
        Ok(())
    })();
}

/// Log each of the `warnings` of a load, naming the file its position is in.
/// `files` are the load's, see [`locate`]. The root document is `root`, or goes
/// unnamed without one: nothing names a warning's file afterwards.
pub fn log_load_warnings(
    py: Python<'_>,
    warnings: &[LoadWarning],
    root: Option<&Path>,
    files: &[PathBuf],
) {
    for warning in warnings {
        let file = match warning.span.file_id {
            ROOT_FILE_ID => root,
            file_id => files.get(file_id as usize).map(PathBuf::as_path),
        };
        log_warning(py, &warning.text(file));
    }
}

/// Put `file` and the position of `span`, which is in it, on a fresh error. The
/// scanner counts from 0 and the attributes from 1, as editors do. The error
/// renders its location itself, in `YAMLRocksError.__str__`, so no message
/// spells it out.
fn set_location(py: Python<'_>, err: &PyErr, file: Option<&Path>, span: Option<Span>) {
    let value = err.value(py);
    let _ = value.setattr("file", file.map(Path::to_string_lossy));
    let _ = value.setattr("line", span.map(|span| span.line + 1));
    let _ = value.setattr("column", span.map(|span| span.column + 1));
}

/// Locate a fresh error at `span`. `files` are the paths of the files the load
/// read, by `file_id`, so the file named is the one the position is in: a
/// caller passes them all, never the name of one file.
///
/// The root document is left unnamed. [`name_root_file`] names it on the way
/// out, and a string has no name.
fn locate(py: Python<'_>, err: PyErr, span: Span, files: &[PathBuf]) -> PyErr {
    let file = (span.file_id != ROOT_FILE_ID)
        .then(|| files.get(span.file_id as usize))
        .flatten();
    if crate::stack::on_grown_segment() {
        let file = file.cloned();
        return YAMLRocksError::new_err(LocateLater { err, file, span });
    }

    set_location(py, &err, file.map(PathBuf::as_path), Some(span));
    err
}

/// An error to locate once it is raised.
///
/// Setting an attribute makes the exception, whose `__init__` is Python code,
/// which must not run on a grown stack segment (see
/// [`crate::stack::on_grown_segment`]). PyO3 asks for the arguments of an
/// error only when something looks at it, which is after the descent. The
/// "argument" is then the finished exception, which Python raises as it is,
/// with its own class.
struct LocateLater {
    err: PyErr,
    file: Option<PathBuf>,
    span: Span,
}

impl PyErrArguments for LocateLater {
    fn arguments(self, py: Python<'_>) -> Py<PyAny> {
        set_location(py, &self.err, self.file.as_deref(), Some(self.span));
        self.err.into_value(py).into_any()
    }
}

/// Name `root`, the file a load read its text from, on an error that names no
/// file: every other file is named where the error is made. Without a `root`,
/// and for an error that is not one of YAMLRocks, `err` stays as it is.
pub fn name_root_file(py: Python<'_>, err: PyErr, root: Option<&Path>) -> PyErr {
    let Some(root) = root else {
        return err;
    };
    // Checked first: reading `file` can run code of a foreign exception.
    if !err.is_instance_of::<YAMLRocksError>(py) {
        return err;
    }

    let value = err.value(py);
    let names_a_file = value.getattr("file").is_ok_and(|file| !file.is_none());
    if !names_a_file {
        // As an `OsStr`, so a name that is not UTF-8 reaches Python unchanged.
        let _ = value.setattr("file", root.as_os_str());
    }
    err
}

/// Place an error a callback of the caller raised (a tag handler,
/// `on_missing_secret`, `on_missing_env_var`, `schema_resolver`) at `start`,
/// where the text it was called for starts, which is what someone has to open
/// and fix. `files` are the load's, see [`locate`].
///
/// Only a YAMLRocks error that names no file is placed. A callback that loads
/// another file raises one that does. One that parses the text it is given
/// raises an error with a position in that text, or with the include
/// directives in it that lead to the error. Those move to the message: the
/// line of an error is always one of its file.
pub fn place_callback_error(
    py: Python<'_>,
    err: PyErr,
    start: Option<Span>,
    files: &[PathBuf],
) -> PyErr {
    let Some(start) = start else {
        return err;
    };
    let value = err.value(py);
    let is_known = |name| value.getattr(name).is_ok_and(|known| !known.is_none());
    if !err.is_instance_of::<YAMLRocksError>(py) || is_known("file") {
        return err;
    }

    let has_directives = value
        .getattr("include_stack")
        .is_ok_and(|stack| stack.is_truthy().unwrap_or(false));
    if is_known("line") || has_directives {
        if let Ok(text) = value.str() {
            let _ = value.setattr("message", text);
            if has_directives {
                let _ = value.setattr("include_stack", PyList::empty(py));
            }
        }
    }
    locate(py, err, start, files)
}

/// No memory left for what a call builds. A bare `MemoryError`, as Python
/// raises itself: a message would only take more.
impl From<OutOfMemory> for PyErr {
    fn from(_: OutOfMemory) -> Self {
        PyMemoryError::new_err(())
    }
}

/// A malformed-YAML error from the composer/parser (round-trip and AST paths).
/// `files` are the load's, see [`locate`].
pub fn parse_error(py: Python<'_>, e: &ScanError, files: &[PathBuf]) -> PyErr {
    if e.kind == ScanErrorKind::OutOfMemory {
        return OutOfMemory.into();
    }

    let err = YAMLRocksParseError::new_err(e.message.clone());
    locate(py, err, e.span, files)
}

/// A malformed-YAML error from the fast decode path. Duplicate keys surface here
/// too; route them to their own class so callers can catch them specifically.
/// `files` are the load's, see [`locate`].
pub fn decode_error(py: Python<'_>, e: &DecodeError, files: &[PathBuf]) -> PyErr {
    let message = e.message.clone();
    let err = match e.kind {
        DecodeErrorKind::DuplicateKey => YAMLRocksDuplicateKeyError::new_err(message),
        DecodeErrorKind::ComplexKey => YAMLRocksComplexKeyError::new_err(message),
        DecodeErrorKind::Parse | DecodeErrorKind::ExtraDocument => {
            YAMLRocksParseError::new_err(message)
        }
        DecodeErrorKind::OutOfMemory => return OutOfMemory.into(),
    };
    locate(py, err, e.span, files)
}

/// A duplicate mapping key reported by the dedicated round-trip check.
/// `files` are the load's, see [`locate`].
pub fn duplicate_key_error(py: Python<'_>, e: &ScanError, files: &[PathBuf]) -> PyErr {
    if e.kind == ScanErrorKind::OutOfMemory {
        return OutOfMemory.into();
    }

    let err = YAMLRocksDuplicateKeyError::new_err(e.message.clone());
    locate(py, err, e.span, files)
}

/// A JSON Schema validation failure. `schema_path` is the JSON-path of the node.
/// `files` are the load's, see [`locate`].
pub fn schema_error(py: Python<'_>, e: &SchemaError, files: &[PathBuf]) -> PyErr {
    // `schema_path` keeps the path as it is, for a program to use.
    let message = format!(
        "schema validation failed: {} at {}",
        e.message,
        shown_path(&e.path)
    );
    let err = YAMLRocksSchemaError::new_err(message);
    let _ = err.value(py).setattr("schema_path", &e.path);
    locate(py, err, e.span, files)
}

/// A `schema` argument the validator cannot use. The caller got the schema
/// wrong, no document failed it, so this is a builtin and not a
/// `YAMLRocksSchemaError`.
pub fn malformed_schema(e: MalformedSchema) -> PyErr {
    match e {
        MalformedSchema::NotASchema(message) => PyTypeError::new_err(message),
        MalformedSchema::Keyword(message) => PyValueError::new_err(message),
    }
}

/// An `!include`/`!secret`/`!env_var` resolution failure, mapped to the precise
/// subclass and carrying the file plus the include chain.
pub fn include_error(py: Python<'_>, e: &IncludeError) -> PyErr {
    let message = e.message.clone();
    let err = match e.kind {
        // A malformed included file is a parse error that happens to live
        // behind an include, so it is the class the same content raises as a
        // root.
        IncludeErrorKind::Parse => YAMLRocksParseError::new_err(message),
        IncludeErrorKind::Encoding => YAMLRocksDecodeError::new_err(message),
        IncludeErrorKind::NotFound => YAMLRocksIncludeNotFoundError::new_err(message),
        IncludeErrorKind::Circular => YAMLRocksCircularIncludeError::new_err(message),
        IncludeErrorKind::Depth => YAMLRocksIncludeDepthError::new_err(message),
        IncludeErrorKind::Confinement => YAMLRocksIncludeConfinementError::new_err(message),
        IncludeErrorKind::SecretNotFound => YAMLRocksSecretNotFoundError::new_err(message),
        IncludeErrorKind::EnvVarUndefined => YAMLRocksEnvVarError::new_err(message),
        IncludeErrorKind::Invalid => YAMLRocksIncludeError::new_err(message),
        IncludeErrorKind::OutOfMemory => return OutOfMemory.into(),
    };
    set_location(py, &err, e.path.as_deref(), e.span);

    let stack: Vec<_> = e
        .include_stack
        .iter()
        .map(|(file, line)| (file.as_deref().map(Path::to_string_lossy), line + 1))
        .collect();
    let _ = err.value(py).setattr("include_stack", stack);
    err
}

/// Input nested so deep that reading it left the thread's own stack, at a value
/// that takes Python code to read. That code must not run there (see
/// [`crate::stack::on_grown_segment`]).
///
/// The value starts at `start`, when that is known. `files` are the load's, see
/// [`locate`].
pub fn too_deep_to_read(py: Python<'_>, start: Option<Span>, files: &[PathBuf]) -> PyErr {
    let err = YAMLRocksParseError::new_err(
        "maximum nesting depth for this thread exceeded: \
         its stack has no room left to call Python code",
    );
    match start {
        Some(start) => locate(py, err, start, files),
        None => err,
    }
}

/// [`too_deep_to_read`] for an object to write.
pub fn too_deep_to_write() -> PyErr {
    unserializable_error(
        "object is too deeply nested to serialize on this thread: \
         its stack has no room left to call Python code"
            .to_string(),
    )
}

/// [`too_deep_to_read`] for an object to assign into a round-trip document.
pub fn too_deep_to_assign() -> PyErr {
    PyValueError::new_err(
        "value is too deeply nested to assign on this thread: \
         its stack has no room left to call Python code",
    )
}

/// A value that cannot be serialized to YAML (no `default` handled it).
pub fn unserializable_error(message: String) -> PyErr {
    YAMLRocksUnserializableError::new_err(message)
}

/// A general write-side failure.
pub fn encode_error(message: String) -> PyErr {
    YAMLRocksEncodeError::new_err(message)
}

/// A read-side failure with no specific category or source location.
pub fn decode_message(message: impl Into<String>) -> PyErr {
    YAMLRocksDecodeError::new_err(message.into())
}

/// Input that is not valid UTF-8, located at its first bad byte.
pub fn invalid_utf8(py: Python<'_>, e: &FromUtf8Error) -> PyErr {
    // Finding the position reads everything before it, which touches no Python
    // objects, so release the GIL around it as a load does around its parse.
    let invalid = py.detach(|| invalid_utf8_error(e, ROOT_FILE_ID));
    locate(py, decode_message(invalid.message), invalid.span, &[])
}

/// An `option` value that is no combination of `OPT_*` flags.
pub fn option_error(message: String) -> PyErr {
    YAMLRocksOptionError::new_err(message)
}
