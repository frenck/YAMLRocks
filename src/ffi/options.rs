//! The `option` bitmask of `loads`, `loads_all`, `dumps` and `to_json`, read
//! once into plain structs.
//!
//! Each entry point takes its `option` as an [`OptionBits`], which checks the
//! value as it is read, and turns that into a [`LoadOptions`] or a
//! [`DumpOptions`] to hand down. Building one checks the flag rules for the
//! function it serves (see [`check_rules`]), and for a load the rules on the
//! optional arguments next to the flags (see [`check_arguments`]). So what a
//! valid `option` is, which flags a function takes and which combinations it
//! refuses, and the meaning of every bit live here and nowhere else. Both
//! structs are plain `Copy` data: building one costs a handful of mask tests,
//! no heap unless it raises.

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
/// an unsigned 64-bit int. A negative value, one past 64 bits, or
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

// -- The flag rules ----------------------------------------------------------

/// The function an `option` is passed to, which decides the flags it takes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Entry {
    Loads,
    LoadsAll,
    Dumps,
    ToJson,
}

impl Entry {
    /// Every entry point, in the order an error lists them.
    const ALL: [Entry; 4] = [Entry::Loads, Entry::LoadsAll, Entry::Dumps, Entry::ToJson];

    /// The function's Python name.
    fn name(self) -> &'static str {
        match self {
            Entry::Loads => "loads",
            Entry::LoadsAll => "loads_all",
            Entry::Dumps => "dumps",
            Entry::ToJson => "to_json",
        }
    }

    /// The flags the function takes.
    const fn accepts(self) -> u64 {
        match self {
            Entry::Loads => READ_AND_DUMPS | READ | LOADS_ONLY,
            Entry::LoadsAll => READ_AND_DUMPS | READ,
            // `OPT_INDENT_2` names the default indent on `dumps()`, which is
            // harmless; on `to_json()` it turns on pretty printing.
            Entry::Dumps => READ_AND_DUMPS | WRITE | DUMPS_ONLY,
            Entry::ToJson => WRITE,
        }
    }

    /// The function a Python wrapper names, by its Python name.
    pub fn from_name(name: &str) -> PyResult<Self> {
        Entry::ALL
            .into_iter()
            .find(|entry| entry.name() == name)
            .ok_or_else(|| PyValueError::new_err(format!("unknown function {name:?}")))
    }
}

// Which functions take which flags, by group. The groups are the spec the
// option matrix test pins.

/// The schema and the write style: every load, and `dumps()`. On a load the
/// write style is what a round-trip document writes its edits with.
const READ_AND_DUMPS: u64 =
    OPT_YAML_1_1 | OPT_PYYAML_COMPAT | OPT_SINGLE_QUOTES | OPT_NULL_AS_KEYWORD | OPT_NULL_AS_TILDE;
/// How a document is read and what a load returns: every load.
const READ: u64 = OPT_UPGRADE_1_1
    | OPT_YAML_1_1_WARN
    | OPT_ROUND_TRIP
    | OPT_ANNOTATED
    | OPT_ANNOTATE_NUMBERS
    | OPT_PASSTHROUGH_TAG
    | OPT_DUPLICATE_KEYS_ERROR
    | OPT_DUPLICATE_KEYS_WARN
    | OPT_REJECT_COMPLEX_KEYS
    | OPT_TIMESTAMPS;
/// Includes, secrets and environment variables: only `loads()`, which reads
/// one document and knows where it came from.
const LOADS_ONLY: u64 = OPT_INCLUDES
    | OPT_INCLUDE_DIR_RECURSIVE
    | OPT_SECRETS
    | OPT_ENV_VAR
    | OPT_SECRET_NOT_FOUND_WARN
    | OPT_ENV_VAR_NOT_FOUND_WARN;
/// How Python values are written: `dumps()` and `to_json()`.
const WRITE: u64 = OPT_INDENT_2
    | OPT_INDENT_4
    | OPT_SORT_KEYS
    | OPT_SERIALIZE_NUMPY
    | OPT_PASSTHROUGH_DATETIME
    | OPT_PASSTHROUGH_DATACLASS
    | OPT_OMIT_MICROSECONDS
    | OPT_NAIVE_UTC
    | OPT_UTC_Z;
/// YAML layout JSON has no use for: only `dumps()`.
const DUMPS_ONLY: u64 =
    OPT_INDENTLESS_SEQUENCES | OPT_FLOW_STYLE | OPT_EXPLICIT_START | OPT_EXPLICIT_END;

/// Pairs that ask for two answers to one question, with why. An empty reason
/// keeps the message the null pair has always had.
const CONFLICTS: [(u64, u64, &str); 9] = [
    (
        OPT_YAML_1_1,
        OPT_PYYAML_COMPAT,
        "OPT_PYYAML_COMPAT already is a variant of YAML 1.1, so drop OPT_YAML_1_1",
    ),
    (
        OPT_ROUND_TRIP,
        OPT_ANNOTATED,
        "a load returns a round-trip document or annotated values, not both",
    ),
    (
        OPT_DUPLICATE_KEYS_ERROR,
        OPT_DUPLICATE_KEYS_WARN,
        "a repeated key either raises or logs a warning",
    ),
    (OPT_INDENT_2, OPT_INDENT_4, "pick one indent"),
    (OPT_NULL_AS_KEYWORD, OPT_NULL_AS_TILDE, ""),
    (
        OPT_INDENTLESS_SEQUENCES,
        OPT_FLOW_STYLE,
        "flow style writes no block sequences",
    ),
    (
        OPT_PASSTHROUGH_DATETIME,
        OPT_OMIT_MICROSECONDS,
        PASSTHROUGH_DATETIME_REASON,
    ),
    (
        OPT_PASSTHROUGH_DATETIME,
        OPT_NAIVE_UTC,
        PASSTHROUGH_DATETIME_REASON,
    ),
    (
        OPT_PASSTHROUGH_DATETIME,
        OPT_UTC_Z,
        PASSTHROUGH_DATETIME_REASON,
    ),
];

/// Why the date and time flags refuse `OPT_PASSTHROUGH_DATETIME`.
const PASSTHROUGH_DATETIME_REASON: &str = "the default hook formats dates and times instead";

/// Flags that change what another flag does, each with that flag and, when
/// one helps, a hint for what the caller likely meant.
const MODIFIERS: [(u64, u64, &str); 5] = [
    (OPT_ANNOTATE_NUMBERS, OPT_ANNOTATED, ""),
    (OPT_INCLUDE_DIR_RECURSIVE, OPT_INCLUDES, ""),
    (OPT_SECRET_NOT_FOUND_WARN, OPT_SECRETS, ""),
    (OPT_ENV_VAR_NOT_FOUND_WARN, OPT_ENV_VAR, ""),
    // Upgrading rewrites a round-trip document; there is nothing to rewrite
    // in plain values.
    (
        OPT_UPGRADE_1_1,
        OPT_ROUND_TRIP,
        "for a plain 1.1 read, use OPT_YAML_1_1",
    ),
];

/// Load flags a round-trip document has no use for: it keeps tags and keys
/// as written.
const NOT_FOR_ROUND_TRIP: u64 = OPT_PASSTHROUGH_TAG | OPT_REJECT_COMPLEX_KEYS;
/// Load flags only a round-trip document has a use for: how its edits are
/// written.
const ROUND_TRIP_ONLY: u64 = OPT_SINGLE_QUOTES | OPT_NULL_AS_KEYWORD | OPT_NULL_AS_TILDE;

/// The `OPT_*` names of the flags set in `mask`, in definition order.
fn flag_names(mask: u64) -> Vec<&'static str> {
    OPTION_FLAGS
        .iter()
        .filter(|(_, bit)| mask & bit != 0)
        .map(|(name, _)| *name)
        .collect()
}

/// The `OPT_*` name of the single flag `bit`.
fn flag_name(bit: u64) -> &'static str {
    flag_names(bit)[0]
}

/// `items` as prose: `a`, `a and b`, `a, b and c`, with `word` for "and".
fn join(items: &[&str], word: &str) -> String {
    match items {
        [] => String::new(),
        [one] => (*one).to_owned(),
        [head @ .., last] => format!("{} {word} {last}", head.join(", ")),
    }
}

/// Check `bits` against the flag rules for `entry`, in this order: flags the
/// function does not take, then pairs that conflict, then modifiers without
/// the flag they modify, then load flags the chosen result has no use for.
/// The first rule that fails raises, naming every flag it caught.
///
/// `represent` says a `dumps()` call was given a `represent` callback, which
/// lifts the one conflict a descriptor can make sense of.
///
/// Every call with an `option` comes through here, so a passing check is a
/// few inlined mask tests. The messages are built out of line, and only once
/// a rule has failed.
#[inline]
pub(crate) fn check_rules(bits: u64, entry: Entry, represent: bool) -> PyResult<()> {
    if bits == 0 {
        return Ok(());
    }

    let inapplicable = bits & !entry.accepts();
    if inapplicable != 0 {
        return Err(inapplicable_error(inapplicable, entry));
    }

    let judged = judged_for_conflicts(bits, represent);
    if CONFLICTS
        .iter()
        .any(|conflict| conflicting(judged, conflict))
    {
        return Err(conflicts_error(judged));
    }

    if MODIFIERS.iter().any(|modifier| orphaned(bits, modifier)) {
        return Err(orphans_error(bits));
    }

    if matches!(entry, Entry::Loads | Entry::LoadsAll) {
        let round_trip = bits & OPT_ROUND_TRIP != 0;
        let inert = bits
            & if round_trip {
                NOT_FOR_ROUND_TRIP
            } else {
                ROUND_TRIP_ONLY
            };
        if inert != 0 {
            return Err(load_mode_error(inert, round_trip));
        }
    }

    Ok(())
}

/// `bits` as the conflict rule judges them. Flow style writes no block
/// sequences, so `OPT_INDENTLESS_SEQUENCES` next to it has nothing to do,
/// except under `represent`: a descriptor with `flow=False` writes a block
/// sequence in a flow-style document, and the dashes follow the flag.
#[inline]
fn judged_for_conflicts(bits: u64, represent: bool) -> u64 {
    if represent && bits & OPT_FLOW_STYLE != 0 {
        bits & !OPT_INDENTLESS_SEQUENCES
    } else {
        bits
    }
}

/// Whether `bits` sets both flags of a conflicting pair.
fn conflicting(bits: u64, &(first, second, _): &(u64, u64, &str)) -> bool {
    bits & first != 0 && bits & second != 0
}

/// Whether `bits` sets a modifier without the flag it modifies.
fn orphaned(bits: u64, &(modifier, parent, _): &(u64, u64, &str)) -> bool {
    bits & modifier != 0 && bits & parent == 0
}

/// The error for every conflicting pair `bits` sets.
#[cold]
fn conflicts_error(bits: u64) -> PyErr {
    let messages: Vec<String> = CONFLICTS
        .iter()
        .filter(|conflict| conflicting(bits, conflict))
        .map(|&(first, second, why)| conflict_message(first, second, why))
        .collect();
    errors::option_error(messages.join("; "))
}

/// The error for every modifier `bits` sets without the flag it modifies.
#[cold]
fn orphans_error(bits: u64) -> PyErr {
    let messages: Vec<String> = MODIFIERS
        .iter()
        .filter(|modifier| orphaned(bits, modifier))
        .map(|&(modifier, parent, hint)| {
            let needs = format!("{} needs {}", flag_name(modifier), flag_name(parent));
            if hint.is_empty() {
                needs
            } else {
                format!("{needs}: {hint}")
            }
        })
        .collect();
    errors::option_error(messages.join("; "))
}

/// The error for load flags the chosen result has no use for: `inert`, next
/// to `OPT_ROUND_TRIP` or without it.
#[cold]
fn load_mode_error(inert: u64, round_trip: bool) -> PyErr {
    let names = flag_names(inert);
    let one = names.len() == 1;
    let flags = join(&names, "and");

    if round_trip {
        let verb = if one { "does" } else { "do" };
        return errors::option_error(format!(
            "{flags} {verb} not apply with OPT_ROUND_TRIP: a round-trip document keeps tags and \
             keys as written"
        ));
    }

    let (verb, pronoun) = if one {
        ("applies", "it sets")
    } else {
        ("apply", "they set")
    };
    errors::option_error(format!(
        "{flags} only {verb} to a load with OPT_ROUND_TRIP, where {pronoun} how edits are written"
    ))
}

/// The error for flags `entry` does not take, saying where each one applies.
#[cold]
fn inapplicable_error(inapplicable: u64, entry: Entry) -> PyErr {
    // The functions that take `bit`, as prose.
    let applies_to = |bit: u64| {
        let entries: Vec<String> = Entry::ALL
            .into_iter()
            .filter(|other| other.accepts() & bit != 0)
            .map(|other| format!("{}()", other.name()))
            .collect();
        let entries: Vec<&str> = entries.iter().map(String::as_str).collect();
        join(&entries, "and")
    };

    let bits: Vec<u64> = OPTION_FLAGS
        .iter()
        .map(|(_, bit)| *bit)
        .filter(|bit| inapplicable & bit != 0)
        .collect();
    let mut message = match bits.as_slice() {
        [one] => format!(
            "{}() does not take {}: it only applies to {}",
            entry.name(),
            flag_name(*one),
            applies_to(*one)
        ),
        _ => {
            let reasons: Vec<String> = bits
                .iter()
                .map(|bit| format!("{} only applies to {}", flag_name(*bit), applies_to(*bit)))
                .collect();
            format!(
                "{}() does not take {}: {}",
                entry.name(),
                join(&flag_names(inapplicable), "or"),
                reasons.join("; ")
            )
        }
    };

    if entry == Entry::LoadsAll && inapplicable & LOADS_ONLY != 0 {
        message.push_str("; use loads() for include resolution");
    }

    errors::option_error(message)
}

/// The message for the conflicting pair `first` and `second`.
fn conflict_message(first: u64, second: u64, why: &str) -> String {
    let (first, second) = (flag_name(first), flag_name(second));
    if why.is_empty() {
        format!("{first} and {second} are mutually exclusive")
    } else {
        format!("{first} and {second} cannot be combined: {why}")
    }
}

/// Check what `function` (`dumps()`, or `dump()` saving in place) was given
/// next to a round-trip document, which writes its own layout. A flag is a
/// `YAMLRocksOptionError`. Any of the other emit arguments, named in
/// `arguments`, is a `TypeError`, as an argument a function does not take is.
pub(crate) fn check_document_dump(
    function: &str,
    option: Option<OptionBits>,
    arguments: &[&str],
) -> PyResult<()> {
    let flags = bits(option);
    if flags != 0 {
        return Err(errors::option_error(format!(
            "{function} does not take {} for a YAMLRocksDocument: it writes the document's own \
             layout",
            join(&flag_names(flags), "or")
        )));
    }

    if !arguments.is_empty() {
        return Err(PyTypeError::new_err(format!(
            "{function} does not take {} for a YAMLRocksDocument: it writes the document's own \
             layout",
            join(arguments, "or")
        )));
    }

    Ok(())
}

// -- The argument rules ------------------------------------------------------

/// The optional arguments of a load that the rules know, as a set: one bit
/// each, set when the call gave the argument (anything but `None`; an empty
/// `tags={}` counts). Built at the entry point, so these rules run next to
/// the flag rules, before the input is read.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct LoadArguments(u8);

impl LoadArguments {
    /// `include_dir`.
    pub const INCLUDE_DIR: u8 = 1 << 0;
    /// `on_missing_secret`.
    pub const ON_MISSING_SECRET: u8 = 1 << 1;
    /// `on_missing_env_var`.
    pub const ON_MISSING_ENV_VAR: u8 = 1 << 2;
    /// `tags`.
    pub const TAGS: u8 = 1 << 3;
    /// `tag_handler`.
    pub const TAG_HANDLER: u8 = 1 << 4;

    /// Every argument the rules know, by its Python name, in the order an
    /// error lists them.
    const NAMES: [(&'static str, u8); 5] = [
        ("include_dir", Self::INCLUDE_DIR),
        ("tags", Self::TAGS),
        ("tag_handler", Self::TAG_HANDLER),
        ("on_missing_secret", Self::ON_MISSING_SECRET),
        ("on_missing_env_var", Self::ON_MISSING_ENV_VAR),
    ];

    /// This set, with `argument` in it when `given`.
    #[inline]
    #[must_use]
    pub const fn with(self, argument: u8, given: bool) -> Self {
        if given {
            Self(self.0 | argument)
        } else {
            self
        }
    }

    /// The set a Python wrapper names, by the arguments' Python names.
    pub fn from_names(names: &[String]) -> PyResult<Self> {
        names.iter().try_fold(Self::default(), |given, name| {
            Self::NAMES
                .iter()
                .find(|(known, _)| known == name)
                .map(|&(_, argument)| given.with(argument, true))
                .ok_or_else(|| PyValueError::new_err(format!("unknown argument {name:?}")))
        })
    }
}

/// Arguments that serve a flag, each with the flags it serves: given
/// without any of them, it has nothing to do. `include_dir` is where
/// `!include` paths and `secrets.yaml` are looked up.
const ARGUMENT_NEEDS: [(u8, u64); 3] = [
    (LoadArguments::INCLUDE_DIR, NEEDS_INCLUDE_DIR),
    (LoadArguments::ON_MISSING_SECRET, OPT_SECRETS),
    (LoadArguments::ON_MISSING_ENV_VAR, OPT_ENV_VAR),
];

/// Flags that read files under a base directory, which only `include_dir`
/// names: `!include*` resolves against it and `!secret` climbs to it, and
/// nothing outside it is read. Set without `include_dir` they have no base, and
/// borrowing the current directory as one would make the confinement boundary
/// depend on where the process happens to run. `OPT_ENV_VAR` reads no file, so
/// it needs none.
const NEEDS_INCLUDE_DIR: u64 = OPT_INCLUDES | OPT_SECRETS;

/// Arguments a round-trip load has no use for: the document keeps tags as
/// written.
const NOT_FOR_ROUND_TRIP_ARGUMENTS: u8 = LoadArguments::TAGS | LoadArguments::TAG_HANDLER;

/// Check the optional arguments a load was `given` against its flags `bits`,
/// after the flag rules passed: first flags without the `include_dir` they
/// need, then arguments without the flag they serve, then arguments
/// `OPT_ROUND_TRIP` has no use for. The first rule that fails raises a
/// `TypeError`, as a missing or unexpected argument does, naming every
/// argument it caught.
///
/// A call that gives none of the arguments and sets none of the flags that
/// need one, the common case, costs one inlined test; the rules themselves
/// stay out of line.
#[inline(always)]
pub(crate) fn check_arguments(bits: u64, given: LoadArguments, entry: Entry) -> PyResult<()> {
    if given.0 == 0 && bits & NEEDS_INCLUDE_DIR == 0 {
        return Ok(());
    }

    check_given_arguments(bits, given, entry)
}

/// [`check_arguments`] for a call that gave at least one of the arguments or
/// set a flag that needs one.
fn check_given_arguments(bits: u64, given: LoadArguments, entry: Entry) -> PyResult<()> {
    if bits & NEEDS_INCLUDE_DIR != 0 && given.0 & LoadArguments::INCLUDE_DIR == 0 {
        return Err(missing_include_dir_error(bits, entry));
    }

    if ARGUMENT_NEEDS
        .iter()
        .any(|need| unserved(bits, given, need))
    {
        return Err(unserved_error(bits, given, entry));
    }

    let not_for_round_trip = given.0 & NOT_FOR_ROUND_TRIP_ARGUMENTS;
    if bits & OPT_ROUND_TRIP != 0 && not_for_round_trip != 0 {
        return Err(PyTypeError::new_err(format!(
            "{}() does not take {} with OPT_ROUND_TRIP: a round-trip document keeps tags as \
             written",
            entry.name(),
            join(&argument_names(not_for_round_trip), "or")
        )));
    }

    Ok(())
}

/// Whether `given` holds an argument without any of the flags it serves.
fn unserved(bits: u64, given: LoadArguments, &(argument, flags): &(u8, u64)) -> bool {
    given.0 & argument != 0 && bits & flags == 0
}

/// The Python names of the arguments in `arguments`, in listing order.
fn argument_names(arguments: u8) -> Vec<&'static str> {
    LoadArguments::NAMES
        .iter()
        .filter(|(_, argument)| arguments & argument != 0)
        .map(|(name, _)| *name)
        .collect()
}

/// The error for flags that need a base directory set without `include_dir`.
/// It says what to pass, and that `load()` with a path infers it.
#[cold]
fn missing_include_dir_error(bits: u64, entry: Entry) -> PyErr {
    PyTypeError::new_err(format!(
        "{}() needs include_dir with {}: pass the directory to resolve against (nothing \
         outside it is read); load() with a file path uses the file's own directory",
        entry.name(),
        join(&flag_names(bits & NEEDS_INCLUDE_DIR), "and")
    ))
}

/// The error for every argument in `given` without the flags it serves.
#[cold]
fn unserved_error(bits: u64, given: LoadArguments, entry: Entry) -> PyErr {
    // `ARGUMENT_NEEDS` keeps the listing order, so the message does too.
    let caught: Vec<(u8, u64)> = ARGUMENT_NEEDS
        .into_iter()
        .filter(|need| unserved(bits, given, need))
        .collect();

    let needs = |flags: u64| join(&flag_names(flags), "or");
    let message = match caught.as_slice() {
        [(argument, flags)] => format!(
            "{}() does not take {} without {}",
            entry.name(),
            argument_names(*argument)[0],
            needs(*flags)
        ),
        _ => {
            let arguments = caught.iter().fold(0, |all, (argument, _)| all | argument);
            let reasons: Vec<String> = caught
                .iter()
                .map(|(argument, flags)| {
                    format!("{} needs {}", argument_names(*argument)[0], needs(*flags))
                })
                .collect();
            format!(
                "{}() does not take {} without the flags they serve: {}",
                entry.name(),
                join(&argument_names(arguments), "or"),
                reasons.join("; ")
            )
        }
    };

    PyTypeError::new_err(message)
}

/// What a load does with a key that repeats in one mapping.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DuplicateKeys {
    /// Keep the last value, silently (the default).
    Allow,
    /// Keep the last value and log a warning (`OPT_DUPLICATE_KEYS_WARN`).
    Warn,
    /// Raise (`OPT_DUPLICATE_KEYS_ERROR`).
    Error,
}

/// The null style the two null flags select: `null`, `~`, or the empty
/// default (`key:`). The rules refuse both at once.
fn null_style(opts: u64) -> NullStyle {
    if opts & OPT_NULL_AS_KEYWORD != 0 {
        NullStyle::Null
    } else if opts & OPT_NULL_AS_TILDE != 0 {
        NullStyle::Tilde
    } else {
        NullStyle::Empty
    }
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
    /// Return a `YAMLRocksDocument` (`OPT_ROUND_TRIP`).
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
    pub null_style: NullStyle,
    /// Whether a round-trip document quotes an edited-in scalar with double
    /// quotes (single with `OPT_SINGLE_QUOTES`).
    pub double_quotes: bool,
}

impl LoadOptions {
    /// Read the `option` argument of `entry`, a load, raising when the flags
    /// break a rule or do not fit the optional arguments the call was
    /// `given`.
    ///
    /// Always inlined: it runs on every load, and left to itself the
    /// compiler keeps it out of line, which the fast path measurably pays
    /// for.
    #[inline(always)]
    pub fn from_option(
        option: Option<OptionBits>,
        given: LoadArguments,
        entry: Entry,
    ) -> PyResult<Self> {
        let opts = bits(option);
        check_rules(opts, entry, false)?;
        check_arguments(opts, given, entry)?;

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

        Ok(Self {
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
        })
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
    /// variant, 1.2 otherwise.
    pub schema: Schema,
    /// The YAML indent step: 4 with `OPT_INDENT_4`, else 2.
    pub indent: usize,
    /// The JSON indent: 4 with `OPT_INDENT_4`, 2 with `OPT_INDENT_2`, else 0
    /// for compact output.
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
    pub null_style: NullStyle,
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
    /// Read the `option` argument of `entry`, a dump, raising when the flags
    /// break a rule. `represent` says the call has a `represent` callback.
    #[inline]
    pub fn from_option(
        option: Option<OptionBits>,
        entry: Entry,
        represent: bool,
    ) -> PyResult<Self> {
        let opts = bits(option);
        check_rules(opts, entry, represent)?;
        let indent_4 = opts & OPT_INDENT_4 != 0;

        Ok(Self {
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
        })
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
            plain_timestamps: self.schema.is_yaml_11(),
            passthrough_datetime: self.passthrough_datetime,
            passthrough_dataclass: self.passthrough_dataclass,
            tags,
            depth: 0,
        }
    }

    /// How the output reads: under the schema it is written for, with a plain
    /// timestamp as a date where that schema has one.
    pub(crate) fn written_reading(&self) -> Reading {
        Reading {
            schema: self.schema,
            resolve_timestamps: self.schema.is_yaml_11(),
        }
    }

    /// The options of the fast emitter. `width` 0 leaves lines unwrapped.
    pub fn emit_options(&self, width: usize) -> EmitOptions {
        EmitOptions {
            indent: self.indent,
            sort_keys: self.sort_keys,
            flow_style: self.flow_style,
            explicit_start: self.explicit_start,
            explicit_end: self.explicit_end,
            null_style: self.null_style,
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

    #[test]
    fn every_flag_is_in_exactly_one_group() {
        let groups = [READ_AND_DUMPS, READ, LOADS_ONLY, WRITE, DUMPS_ONLY];
        let mut seen = 0u64;
        for group in groups {
            assert_eq!(
                seen & group,
                0,
                "{:?} is in two groups",
                flag_names(seen & group)
            );
            seen |= group;
        }
        assert_eq!(seen, KNOWN_OPTION_BITS);
    }

    #[test]
    fn every_rule_names_flags_some_function_takes_together() {
        let taken_together = |mask: u64| {
            Entry::ALL
                .into_iter()
                .any(|entry| entry.accepts() & mask == mask)
        };

        for (first, second, _) in CONFLICTS {
            assert!(taken_together(first | second), "{}", flag_name(first));
        }
        for (modifier, parent, _) in MODIFIERS {
            assert!(taken_together(modifier | parent), "{}", flag_name(modifier));
        }
        assert!(taken_together(NOT_FOR_ROUND_TRIP | OPT_ROUND_TRIP));
        assert!(taken_together(ROUND_TRIP_ONLY | OPT_ROUND_TRIP));
    }

    #[test]
    fn every_argument_rule_names_one_argument_and_flags_loads_takes() {
        let all = LoadArguments::NAMES
            .iter()
            .fold(0u8, |seen, (name, argument)| {
                assert_eq!(seen & argument, 0, "{name} shares a bit");
                seen | argument
            });

        for (argument, flags) in ARGUMENT_NEEDS {
            assert_eq!(argument_names(argument).len(), 1);
            assert_eq!(Entry::Loads.accepts() & flags, flags);
        }
        assert_eq!(NOT_FOR_ROUND_TRIP_ARGUMENTS & !all, 0);
    }

    #[test]
    fn join_reads_as_prose() {
        assert_eq!(join(&[], "and"), "");
        assert_eq!(join(&["a"], "and"), "a");
        assert_eq!(join(&["a", "b"], "or"), "a or b");
        assert_eq!(join(&["a", "b", "c"], "and"), "a, b and c");
    }
}
