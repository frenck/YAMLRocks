//! The `option` bitmask of `loads`, `loads_all`, `dumps` and `to_json`, read
//! once into plain structs.
//!
//! Each entry point takes its `option` as an [`OptionBits`], which checks the
//! value as it is read, and turns that into a [`LoadOptions`] or a
//! [`DumpOptions`] to hand down. So what a valid `option` is, the meaning of
//! every bit, and which flag wins when two share one choice, live here and
//! nowhere else. Both structs are plain `Copy` data: building one costs a
//! handful of bit tests, no heap.

use pyo3::exceptions::{PyOverflowError, PyTypeError, PyValueError};
use pyo3::prelude::*;
use pyo3::types::{PyBool, PyDict, PyInt};

use super::convert::EncodeCtx;
use super::*;
use crate::decode;
use crate::encode::json::JsonOptions;
use crate::encode::{EmitOptions, NullStyle};
use crate::include::ResolveTags;
use crate::key_text::Reading;
use crate::resolver::Schema;
use crate::roundtrip::emit::DumpConfig;

/// The `option` argument of an entry point: an int made of `OPT_*` flags.
///
/// Extracted with the other arguments, so its checks run before the entry
/// point reads anything else. A bool is a `TypeError`: `True` is the int 1,
/// which would silently mean `OPT_YAML_1_1`. Any other int, int subclass
/// (`IntFlag`, `IntEnum`) or object with `__index__` (a numpy int) is read as
/// an unsigned 64-bit int, as before. A negative value, one past 64 bits, or
/// one with a bit no flag uses is a `YAMLRocksOptionError`. Other types keep
/// the `TypeError` the int conversion gives them.
#[derive(Debug, Clone, Copy)]
pub(crate) struct OptionBits(u64);

impl OptionBits {
    /// The checked value.
    pub fn bits(self) -> u64 {
        self.0
    }
}

impl FromPyObject<'_, '_> for OptionBits {
    type Error = PyErr;

    fn extract(obj: Borrowed<'_, '_, PyAny>) -> PyResult<Self> {
        // `bool` cannot be subclassed, so an exact check is the whole check.
        if obj.is_exact_instance_of::<PyBool>() {
            return Err(PyTypeError::new_err(format!(
                "option must be an int made of OPT_* flags, not the bool {}",
                obj.repr()?
            )));
        }

        // Read a non-int through `__index__` exactly once, so the value that
        // is checked is also the one an error reports.
        let value = match obj.cast::<PyInt>() {
            Ok(value) => value.to_owned(),
            Err(_) => obj
                .py()
                .import("operator")?
                .call_method1("index", (obj,))?
                .cast_into::<PyInt>()?,
        };

        let bits = match value.extract::<u64>() {
            Ok(bits) => bits,
            Err(error) if error.is_instance_of::<PyOverflowError>(obj.py()) => {
                return Err(out_of_range(&value)?);
            }
            Err(error) => return Err(error),
        };

        let unknown = bits & !KNOWN_OPTION_BITS;
        if unknown != 0 {
            return Err(errors::option_error(format!(
                "option {bits:#x} sets bits no OPT_* flag uses: {unknown:#x}"
            )));
        }

        Ok(Self(bits))
    }
}

/// The error for an int `option` that is negative or does not fit in 64
/// bits.
fn out_of_range(value: &Bound<'_, PyInt>) -> PyResult<PyErr> {
    let py = value.py();

    // A subclass can override the comparison, the operators and the text
    // used below. `int.__index__` gives its plain value.
    let value = py
        .get_type::<PyInt>()
        .call_method1("__index__", (value,))?
        .cast_into::<PyInt>()?;

    let hex = py.import("builtins")?.getattr("hex")?;

    if value.lt(0)? {
        // Python refuses to write a very long int in decimal; hex has no
        // such limit.
        let shown = match value.str() {
            Ok(decimal) => decimal.into_any(),
            Err(_) => hex.call1((&value,))?,
        };
        return Ok(errors::option_error(format!(
            "option must not be negative, got {shown}"
        )));
    }

    // Clearing the known bits leaves exactly the ones no flag uses, also
    // past bit 63, where a `u64` mask cannot reach.
    let unknown = value.bitand(!i128::from(KNOWN_OPTION_BITS))?;
    Ok(errors::option_error(format!(
        "option {} sets bits no OPT_* flag uses: {}",
        hex.call1((&value,))?,
        hex.call1((&unknown,))?
    )))
}

/// The raw bits of an `option` argument, 0 when it was not given.
fn bits(option: Option<OptionBits>) -> u64 {
    option.map_or(0, OptionBits::bits)
}

/// What a load does with a key that repeats in one mapping.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DuplicateKeys {
    /// Keep the last value, silently (the default).
    Allow,
    /// Keep the last value and log a warning (`OPT_DUPLICATE_KEYS_WARN`).
    Warn,
    /// Raise (`OPT_DUPLICATE_KEYS_ERROR`, which wins over the warning).
    Error,
}

/// Both null style flags were set. Kept as data, not raised on the spot, so
/// each entry point reports it at the same point in its checks as it always
/// has (and `to_json`, which has no null style, never does).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct NullStyleConflict;

/// The null style the two null flags select: `null`, `~`, or the empty
/// default (`key:`). Setting both is a conflict.
fn null_style(opts: u64) -> Result<NullStyle, NullStyleConflict> {
    match (
        opts & OPT_NULL_AS_KEYWORD != 0,
        opts & OPT_NULL_AS_TILDE != 0,
    ) {
        (true, true) => Err(NullStyleConflict),
        (true, false) => Ok(NullStyle::Null),
        (false, true) => Ok(NullStyle::Tilde),
        (false, false) => Ok(NullStyle::Empty),
    }
}

/// The null style, or the `ValueError` for setting both null flags.
fn null_style_or_error(style: Result<NullStyle, NullStyleConflict>) -> PyResult<NullStyle> {
    style.map_err(|NullStyleConflict| {
        PyValueError::new_err("OPT_NULL_AS_KEYWORD and OPT_NULL_AS_TILDE are mutually exclusive")
    })
}

/// The option flags of `loads` and `loads_all`.
#[derive(Debug, Clone, Copy)]
pub(crate) struct LoadOptions {
    /// The schema the flags select, for a document without a `%YAML`
    /// directive of its own. A document's own directive overrides it, for
    /// that document alone (see `YamlNode::document_schema`).
    pub schema: Schema,
    /// PyYAML's variant of 1.1 (`OPT_PYYAML_COMPAT`). Besides the schema it
    /// makes `loads` reject a stream of more than one document.
    pub pyyaml_compat: bool,
    /// Read as 1.1 and rewrite a round-trip document as canonical 1.2
    /// (`OPT_UPGRADE_1_1`).
    pub upgrade: bool,
    /// Read a plain timestamp as a `date` or `datetime` (`OPT_TIMESTAMPS`, or
    /// implied by `OPT_PYYAML_COMPAT`).
    pub resolve_timestamps: bool,
    /// Log every scalar 1.1 and 1.2 read differently (`OPT_YAML_1_1_WARN`).
    pub yaml_11_warn: bool,
    /// Return a `YAMLRocksDocument` (`OPT_ROUND_TRIP`, which wins over
    /// annotated).
    pub round_trip: bool,
    /// Return annotated containers and strings (`OPT_ANNOTATED`).
    pub annotated: bool,
    /// Annotate ints and floats too (`OPT_ANNOTATE_NUMBERS`).
    pub annotate_numbers: bool,
    /// The application tags to resolve: `!include*` (`OPT_INCLUDES`),
    /// `!secret` (`OPT_SECRETS`) and `!env_var` (`OPT_ENV_VAR`).
    pub resolve_tags: ResolveTags,
    /// Walk subdirectories in `!include_dir_*` (`OPT_INCLUDE_DIR_RECURSIVE`).
    pub include_dir_recursive: bool,
    /// Log an undefined `!secret` instead of raising
    /// (`OPT_SECRET_NOT_FOUND_WARN`).
    pub secret_not_found_warn: bool,
    /// Log an undefined `!env_var` instead of raising
    /// (`OPT_ENV_VAR_NOT_FOUND_WARN`).
    pub env_var_not_found_warn: bool,
    /// Wrap a custom-tagged value in a `YAMLRocksTag` (`OPT_PASSTHROUGH_TAG`).
    pub passthrough_tags: bool,
    /// What a repeated key does.
    pub duplicate_keys: DuplicateKeys,
    /// Reject a collection used as a mapping key
    /// (`OPT_REJECT_COMPLEX_KEYS`).
    pub reject_complex_keys: bool,
    /// The null style a round-trip document writes an edited-in null with.
    pub null_style: Result<NullStyle, NullStyleConflict>,
    /// Whether a round-trip document quotes an edited-in scalar with double
    /// quotes (single with `OPT_SINGLE_QUOTES`).
    pub double_quotes: bool,
}

impl LoadOptions {
    /// Read the `option` argument of a load, already checked.
    pub fn from_option(option: Option<OptionBits>) -> Self {
        let opts = bits(option);
        let pyyaml_compat = opts & OPT_PYYAML_COMPAT != 0;
        let upgrade = opts & OPT_UPGRADE_1_1 != 0;

        // PyYAML's variant is 1.1 with its own booleans, and upgrading reads
        // the source as 1.1 before it rewrites it, so both imply the 1.1
        // schema.
        let yaml_11 = opts & OPT_YAML_1_1 != 0 || upgrade || pyyaml_compat;

        let duplicate_keys = if opts & OPT_DUPLICATE_KEYS_ERROR != 0 {
            DuplicateKeys::Error
        } else if opts & OPT_DUPLICATE_KEYS_WARN != 0 {
            DuplicateKeys::Warn
        } else {
            DuplicateKeys::Allow
        };

        Self {
            schema: Schema::new(yaml_11, pyyaml_compat),
            pyyaml_compat,
            upgrade,
            // Strict 1.1 alone does not resolve timestamps; PyYAML does.
            resolve_timestamps: pyyaml_compat || opts & OPT_TIMESTAMPS != 0,
            yaml_11_warn: opts & OPT_YAML_1_1_WARN != 0,
            round_trip: opts & OPT_ROUND_TRIP != 0,
            annotated: opts & OPT_ANNOTATED != 0,
            annotate_numbers: opts & OPT_ANNOTATE_NUMBERS != 0,
            resolve_tags: ResolveTags {
                includes: opts & OPT_INCLUDES != 0,
                secrets: opts & OPT_SECRETS != 0,
                env_var: opts & OPT_ENV_VAR != 0,
            },
            include_dir_recursive: opts & OPT_INCLUDE_DIR_RECURSIVE != 0,
            secret_not_found_warn: opts & OPT_SECRET_NOT_FOUND_WARN != 0,
            env_var_not_found_warn: opts & OPT_ENV_VAR_NOT_FOUND_WARN != 0,
            passthrough_tags: opts & OPT_PASSTHROUGH_TAG != 0,
            duplicate_keys,
            reject_complex_keys: opts & OPT_REJECT_COMPLEX_KEYS != 0,
            null_style: null_style(opts),
            double_quotes: opts & OPT_SINGLE_QUOTES == 0,
        }
    }

    /// The null style for a round-trip document, or the `ValueError` for
    /// setting both null flags.
    pub fn null_style(&self) -> PyResult<NullStyle> {
        null_style_or_error(self.null_style)
    }

    /// How a scalar reads under the flags, in a document without a `%YAML`
    /// directive of its own.
    pub fn reading(&self) -> Reading {
        Reading {
            schema: self.schema,
            resolve_timestamps: self.resolve_timestamps,
        }
    }

    /// The warnings the fast-path decoder logs.
    pub fn warn_options(&self) -> decode::WarnOptions {
        decode::WarnOptions {
            duplicate_keys: self.duplicate_keys == DuplicateKeys::Warn,
            yaml_1_1: self.yaml_11_warn,
        }
    }
}

/// The option flags of `dumps` and `to_json`.
#[derive(Debug, Clone, Copy)]
pub(crate) struct DumpOptions {
    /// The YAML version the output targets, which governs quoting:
    /// `OPT_YAML_1_1` for strict 1.1, `OPT_PYYAML_COMPAT` for PyYAML's
    /// variant (which wins when both are set), 1.2 otherwise.
    pub schema: Schema,
    /// The YAML indent step: 4 with `OPT_INDENT_4`, else 2.
    pub indent: usize,
    /// The JSON indent: 4 with `OPT_INDENT_4` (which wins), 2 with
    /// `OPT_INDENT_2`, else 0 for compact output.
    pub json_indent: usize,
    /// Write a block sequence under a key at the key's column
    /// (`OPT_INDENTLESS_SEQUENCES`).
    pub indentless_sequences: bool,
    /// Write every collection in flow style (`OPT_FLOW_STYLE`).
    pub flow_style: bool,
    /// Sort mapping keys (`OPT_SORT_KEYS`).
    pub sort_keys: bool,
    /// Write a `---` start marker (`OPT_EXPLICIT_START`).
    pub explicit_start: bool,
    /// Write a `...` end marker (`OPT_EXPLICIT_END`).
    pub explicit_end: bool,
    /// Quote with double quotes, or single with `OPT_SINGLE_QUOTES`.
    pub double_quotes: bool,
    /// The null style the two null flags select.
    pub null_style: Result<NullStyle, NullStyleConflict>,
    /// Serialize numpy arrays and scalars natively (`OPT_SERIALIZE_NUMPY`).
    pub serialize_numpy: bool,
    /// Hand dates, times and datetimes to `default`
    /// (`OPT_PASSTHROUGH_DATETIME`).
    pub passthrough_datetime: bool,
    /// Hand dataclass instances to `default` (`OPT_PASSTHROUGH_DATACLASS`).
    pub passthrough_dataclass: bool,
    /// Drop microseconds from datetimes and times (`OPT_OMIT_MICROSECONDS`).
    pub omit_microseconds: bool,
    /// Treat a naive datetime as UTC (`OPT_NAIVE_UTC`).
    pub naive_utc: bool,
    /// Write a UTC offset as `Z` (`OPT_UTC_Z`).
    pub utc_z: bool,
}

impl DumpOptions {
    /// Read the `option` argument of a dump, already checked.
    pub fn from_option(option: Option<OptionBits>) -> Self {
        let opts = bits(option);
        let indent_4 = opts & OPT_INDENT_4 != 0;

        Self {
            schema: Schema::new(opts & OPT_YAML_1_1 != 0, opts & OPT_PYYAML_COMPAT != 0),
            indent: if indent_4 { 4 } else { 2 },
            json_indent: if indent_4 {
                4
            } else if opts & OPT_INDENT_2 != 0 {
                2
            } else {
                0
            },
            indentless_sequences: opts & OPT_INDENTLESS_SEQUENCES != 0,
            flow_style: opts & OPT_FLOW_STYLE != 0,
            sort_keys: opts & OPT_SORT_KEYS != 0,
            explicit_start: opts & OPT_EXPLICIT_START != 0,
            explicit_end: opts & OPT_EXPLICIT_END != 0,
            double_quotes: opts & OPT_SINGLE_QUOTES == 0,
            null_style: null_style(opts),
            serialize_numpy: opts & OPT_SERIALIZE_NUMPY != 0,
            passthrough_datetime: opts & OPT_PASSTHROUGH_DATETIME != 0,
            passthrough_dataclass: opts & OPT_PASSTHROUGH_DATACLASS != 0,
            omit_microseconds: opts & OPT_OMIT_MICROSECONDS != 0,
            naive_utc: opts & OPT_NAIVE_UTC != 0,
            utc_z: opts & OPT_UTC_Z != 0,
        }
    }

    /// The null style, or the `ValueError` for setting both null flags.
    pub fn null_style(&self) -> PyResult<NullStyle> {
        null_style_or_error(self.null_style)
    }

    /// The context that turns Python objects into a value tree, with the
    /// `default` hook and the `serializers` registry of the call.
    pub fn encode_ctx<'a>(
        &self,
        default: Option<&'a Py<PyAny>>,
        tags: Option<&'a Py<PyDict>>,
    ) -> EncodeCtx<'a> {
        EncodeCtx {
            default,
            serialize_numpy: self.serialize_numpy,
            omit_microseconds: self.omit_microseconds,
            naive_utc: self.naive_utc,
            utc_z: self.utc_z,
            passthrough_datetime: self.passthrough_datetime,
            passthrough_dataclass: self.passthrough_dataclass,
            tags,
            depth: 0,
        }
    }

    /// The options of the fast emitter. `width` 0 leaves lines unwrapped.
    pub fn emit_options(&self, null_style: NullStyle, width: usize) -> EmitOptions {
        EmitOptions {
            indent: self.indent,
            sort_keys: self.sort_keys,
            flow_style: self.flow_style,
            explicit_start: self.explicit_start,
            explicit_end: self.explicit_end,
            null_style,
            double_quotes: self.double_quotes,
            indentless_sequences: self.indentless_sequences,
            width,
            schema: self.schema,
        }
    }

    /// The options of the round-trip emitter, for the tree a `represent`
    /// callback builds. `width` 0 leaves lines unwrapped.
    pub fn dump_config(&self, width: usize) -> DumpConfig {
        DumpConfig {
            // Synthetic sequences have no source column; indent them a step
            // under their key (the PyYAML dump style) rather than flush.
            indent_sequences: true,
            explicit_end: self.explicit_end,
            indent: self.indent,
            indentless: self.indentless_sequences,
            single_quotes: !self.double_quotes,
            width,
            ..Default::default()
        }
    }

    /// The options of the JSON encoder.
    pub fn json_options(&self) -> JsonOptions {
        JsonOptions {
            indent: self.json_indent,
            sort_keys: self.sort_keys,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_flag_is_one_distinct_bit_of_the_known_mask() {
        let mut seen = 0u64;
        for (name, bit) in OPTION_FLAGS {
            assert!(name.starts_with("OPT_"), "{name}");
            assert_eq!(bit.count_ones(), 1, "{name}");
            assert_eq!(seen & bit, 0, "{name} reuses a bit");
            seen |= bit;
        }
        assert_eq!(seen, KNOWN_OPTION_BITS);
    }

    #[test]
    fn flag_names_are_unique() {
        let mut names: Vec<&str> = OPTION_FLAGS.iter().map(|(name, _)| *name).collect();
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), OPTION_FLAGS.len());
    }
}
