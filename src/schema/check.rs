//! The up-front check of a schema's own shape, before any document is read.
//!
//! The validator reads a keyword by its shape: a `required` list, a numeric
//! `minimum`. A value of any other shape would match nothing and turn that
//! check off without a word, so a typo in a schema would let every document
//! through. [`CheckedSchema`] is the only kind of schema the validator takes,
//! and making one refuses a supported keyword with a value it cannot use, also
//! in a subschema no document reaches.
//!
//! The walk covers every subschema under a supported keyword, and whatever a
//! `$ref` points at, wherever in the schema that sits. A schema is walked once,
//! however many references lead to it, so a cycle of references ends and the
//! work stays in step with the size of the schema. Keywords the validator does not support are
//! ignored, with everything under them that no `$ref` leads to.
//!
//! Two mistakes are left to the validator, which fails any document that
//! reaches them: a `$ref` that does not resolve and a `pattern` the regex
//! engine cannot compile. Neither lets a document through, and schemas written
//! for other validators hold both (a remote `$ref`, a lookahead) in parts a
//! document may never touch.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::fmt;

use super::{as_count_bound, as_f64, get, resolve_ref_with};
use crate::decode::Value;

/// The type names JSON Schema defines, all of which the validator knows.
const TYPE_NAMES: [&str; 7] = [
    "array", "boolean", "integer", "null", "number", "object", "string",
];

/// A schema in which every supported keyword has a shape the validator can use.
pub struct CheckedSchema<'v>(Value<'v>);

/// Why a value is not a usable schema. This is a mistake of the caller, not of
/// the document.
#[derive(Debug, PartialEq)]
pub enum MalformedSchema {
    /// The value is no schema at all: neither a mapping nor a boolean.
    NotASchema(String),
    /// A keyword, or a subschema, has the wrong shape.
    Keyword(String),
}

impl<'v> CheckedSchema<'v> {
    /// Check `schema`, reporting the first problem in it.
    pub fn new(schema: Value<'v>) -> Result<Self, MalformedSchema> {
        // Wrapped before the check, so a refused schema is freed by `Drop` too.
        let schema = Self(schema);
        let root = schema.value();
        if !matches!(root, Value::Mapping(_) | Value::Bool(_)) {
            return Err(MalformedSchema::NotASchema(format!(
                "schema must be a mapping or a boolean, found {}",
                describe(root)
            )));
        }

        let walk = Walk {
            root,
            walked: RefCell::new(HashSet::new()),
            indexes: RefCell::new(HashMap::new()),
        };
        check_schema(root, &walk, &SchemaPath::ROOT).map_err(MalformedSchema::Keyword)?;
        Ok(schema)
    }

    /// The schema itself.
    pub(super) fn value(&self) -> &Value<'v> {
        &self.0
    }
}

impl Drop for CheckedSchema<'_> {
    fn drop(&mut self) {
        // The schema nests as deep as the caller built it; free it without
        // recursing. See [`crate::stack`].
        crate::stack::drop_value_tree(std::mem::replace(&mut self.0, Value::Null));
    }
}

/// What the check of one whole schema shares between its steps.
struct Walk<'a, 'v> {
    /// The whole schema, which a `$ref` points into.
    root: &'a Value<'v>,
    /// The address of every schema walked so far. A `$ref` can lead to one
    /// again, or to one above it; walking each once ends a cycle and keeps
    /// overlapping targets from being checked over and over.
    walked: RefCell<HashSet<usize>>,
    /// The entries of each large mapping a `$ref` was looked up in, by key
    /// and by the address of the mapping. See [`Walk::resolve`].
    indexes: RefCell<HashMap<usize, HashMap<&'a str, &'a Value<'v>>>>,
}

/// A mapping with more entries than this is indexed when a `$ref` is looked
/// up in it. A smaller one is quicker to scan.
const INDEXED_FROM: usize = 16;

impl<'a, 'v> Walk<'a, 'v> {
    /// What a `$ref` points at, as the validator resolves it. The validator
    /// scans a mapping for each step of a pointer. Done here for every
    /// reference of a schema with thousands of definitions, that is
    /// quadratic, so a large mapping is indexed the first time it is used.
    fn resolve(&self, reference: &str) -> Option<&'a Value<'v>> {
        resolve_ref_with(self.root, reference, |mapping, key| {
            let Value::Mapping(pairs) = mapping else {
                return None;
            };
            if pairs.len() <= INDEXED_FROM {
                return get(mapping, key);
            }

            let mut indexes = self.indexes.borrow_mut();
            let index = indexes.entry(address(mapping)).or_insert_with(|| {
                let mut index = HashMap::with_capacity(pairs.len());
                for (name, value) in pairs {
                    if let Value::String(name) = name {
                        // The first of two equal keys, as a scan finds it.
                        index.entry(name.as_ref()).or_insert(value);
                    }
                }
                index
            });
            index.get(key).copied()
        })
    }
}

/// The address of a value in the schema, which identifies it during a walk.
fn address(value: &Value) -> usize {
    std::ptr::from_ref(value) as usize
}

/// Where a value sits in the schema, as a chain back to the root. A step costs
/// no allocation, so the path is only written out for an error.
struct SchemaPath<'a> {
    parent: Option<&'a SchemaPath<'a>>,
    step: Step<'a>,
}

/// One step of a [`SchemaPath`].
enum Step<'a> {
    Root,
    /// The target of a `$ref`, which is written as the reference itself.
    Reference(&'a str),
    Key(&'a str),
    Index(usize),
}

impl<'a> SchemaPath<'a> {
    const ROOT: SchemaPath<'static> = SchemaPath {
        parent: None,
        step: Step::Root,
    };

    fn reference(reference: &'a str) -> Self {
        Self {
            parent: None,
            step: Step::Reference(reference),
        }
    }

    fn key(&'a self, key: &'a str) -> Self {
        Self {
            parent: Some(self),
            step: Step::Key(key),
        }
    }

    fn index(&'a self, index: usize) -> Self {
        Self {
            parent: Some(self),
            step: Step::Index(index),
        }
    }
}

/// Written as the JSON Pointer a `$ref` would use, like `#/properties/port`.
impl fmt::Display for SchemaPath<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut steps = Vec::new();
        let mut current = Some(self);
        while let Some(path) = current {
            steps.push(&path.step);
            current = path.parent;
        }

        for step in steps.into_iter().rev() {
            match step {
                Step::Root => f.write_str("#")?,
                Step::Reference(reference) => f.write_str(reference)?,
                Step::Key(key) => write!(f, "/{}", key.replace('~', "~0").replace('/', "~1"))?,
                Step::Index(index) => write!(f, "/{index}")?,
            }
        }
        Ok(())
    }
}

/// A supported keyword of one schema.
struct Keyword<'k, 'a, 'v> {
    name: &'a str,
    value: &'a Value<'v>,
    /// The schema that holds the keyword.
    schema: &'k SchemaPath<'k>,
    walk: &'k Walk<'a, 'v>,
}

/// Check one schema and every subschema in it, unless the walk has been here.
fn check_schema<'a, 'v>(
    schema: &'a Value<'v>,
    walk: &Walk<'a, 'v>,
    path: &SchemaPath,
) -> Result<(), String> {
    let pairs = match schema {
        Value::Bool(_) => return Ok(()),
        Value::Mapping(pairs) => pairs,
        other => {
            return Err(format!(
                "schema at {path} must be a mapping or a boolean, found {}",
                describe(other)
            ))
        }
    };

    let first_visit = walk.walked.borrow_mut().insert(address(schema));
    if !first_visit {
        return Ok(());
    }

    // Schemas nest as deep as the caller built them, and the recursion
    // re-enters here per level. See [`crate::stack`].
    crate::stack::guard(|| {
        for (key, value) in pairs {
            // Only a string names a keyword; any other key is an unknown one.
            if let Value::String(name) = key {
                let keyword = Keyword {
                    name,
                    value,
                    schema: path,
                    walk,
                };
                keyword.check()?;
            }
        }
        Ok(())
    })
}

impl<'a, 'v> Keyword<'_, 'a, 'v> {
    /// Check the value against what the validator reads for this keyword.
    /// Every keyword it reads is listed here; one that is not is ignored.
    fn check(&self) -> Result<(), String> {
        match self.name {
            "type" => self.check_type(),
            "enum" => self.list("a list of allowed values").map(|_| ()),
            "required" => self.check_required(),
            "pattern" => self.check_pattern(),
            "$ref" => self.check_ref(),

            "minimum" | "maximum" | "exclusiveMinimum" | "exclusiveMaximum" => {
                // Nothing compares to NaN, so such a bound would never fail.
                self.check_number("a number", |number| !number.is_nan())
            }
            "multipleOf" => self.check_number("a number greater than 0", |number| number > 0.0),
            "minLength" | "maxLength" | "minItems" | "maxItems" | "minProperties"
            | "maxProperties" => match as_count_bound(self.value) {
                Some(count) if count >= 0 => Ok(()),
                _ => Err(self.must_be("a non-negative integer")),
            },
            "uniqueItems" => match self.value {
                Value::Bool(_) => Ok(()),
                _ => Err(self.must_be("a boolean")),
            },

            "properties" | "patternProperties" | "$defs" | "definitions" => {
                self.check_schemas_by_name()
            }
            "dependencies" => self.check_dependencies(),

            "items" => match self.value {
                Value::Sequence(_) => self.check_schema_list(),
                _ => self.check_subschema(),
            },
            "allOf" | "anyOf" | "oneOf" => self.check_schema_list(),
            "not" | "contains" | "propertyNames" | "additionalProperties" | "additionalItems" => {
                self.check_subschema()
            }

            // `const` takes any value, so there is no wrong shape to report.
            _ => Ok(()),
        }
    }

    /// The error for a value that is not what the keyword takes.
    fn must_be(&self, expected: &str) -> String {
        self.must_be_but_found(expected, &describe(self.value))
    }

    /// [`must_be`](Self::must_be), with the offending part spelled out by the
    /// caller.
    fn must_be_but_found(&self, expected: &str, found: &str) -> String {
        format!(
            "schema keyword '{}' at {} must be {expected}, found {found}",
            self.name, self.schema
        )
    }

    fn list(&self, expected: &str) -> Result<&'a [Value<'v>], String> {
        match self.value {
            Value::Sequence(items) => Ok(items),
            _ => Err(self.must_be(expected)),
        }
    }

    /// The entries of a mapping keyword, by name. The validator looks a name up
    /// as a string, so an entry under any other key would never apply.
    fn entries(&self, expected: &str) -> Result<Vec<(&'a str, &'a Value<'v>)>, String> {
        let Value::Mapping(pairs) = self.value else {
            return Err(self.must_be(expected));
        };

        pairs
            .iter()
            .map(|(key, value)| match key {
                Value::String(name) => Ok((name.as_ref(), value)),
                _ => Err(self.must_be_but_found(
                    expected,
                    &format!("{} as a key, which must be a string", describe(key)),
                )),
            })
            .collect()
    }

    fn check_type(&self) -> Result<(), String> {
        let expected = || format!("one of {}, or a list of those", TYPE_NAMES.join(", "));
        let check_name = |name: &Value| match name {
            Value::String(name) if TYPE_NAMES.contains(&name.as_ref()) => Ok(()),
            Value::String(name) => Err(self.must_be_but_found(&expected(), &format!("'{name}'"))),
            other => Err(self.must_be_but_found(&expected(), &describe(other))),
        };

        match self.value {
            Value::Sequence(names) => names.iter().try_for_each(check_name),
            name => check_name(name),
        }
    }

    fn check_required(&self) -> Result<(), String> {
        let expected = "a list of strings";
        match first_non_string(self.list(expected)?) {
            Some(found) => Err(self.must_be_but_found(expected, &found)),
            None => Ok(()),
        }
    }

    fn check_number(&self, expected: &str, accepts: fn(f64) -> bool) -> Result<(), String> {
        match as_f64(self.value) {
            Some(number) if accepts(number) => Ok(()),
            _ => Err(self.must_be(expected)),
        }
    }

    /// Whether the pattern compiles is left to the validator, see the module
    /// documentation.
    fn check_pattern(&self) -> Result<(), String> {
        match self.value {
            Value::String(_) => Ok(()),
            _ => Err(self.must_be("a string")),
        }
    }

    /// Check what a `$ref` leads to. The target can sit under a keyword the
    /// walk skips (like `components`), so it is walked from here.
    fn check_ref(&self) -> Result<(), String> {
        let Value::String(reference) = self.value else {
            return Err(self.must_be("a string"));
        };

        // One that does not resolve is left to the validator, see the module
        // documentation.
        let Some(target) = self.walk.resolve(reference) else {
            return Ok(());
        };

        if !matches!(target, Value::Mapping(_) | Value::Bool(_)) {
            return Err(self.must_be_but_found(
                "a pointer to a schema",
                &format!("'{reference}', which is {}", describe(target)),
            ));
        }

        check_schema(target, self.walk, &SchemaPath::reference(reference))
    }

    fn check_subschema(&self) -> Result<(), String> {
        check_schema(self.value, self.walk, &self.schema.key(self.name))
    }

    fn check_schema_list(&self) -> Result<(), String> {
        let schemas = self.list("a list of schemas")?;
        let path = self.schema.key(self.name);

        for (index, schema) in schemas.iter().enumerate() {
            check_schema(schema, self.walk, &path.index(index))?;
        }
        Ok(())
    }

    fn check_schemas_by_name(&self) -> Result<(), String> {
        let schemas = self.entries("a mapping of names to schemas")?;
        let path = self.schema.key(self.name);

        for (name, schema) in schemas {
            check_schema(schema, self.walk, &path.key(name))?;
        }
        Ok(())
    }

    fn check_dependencies(&self) -> Result<(), String> {
        let expected = "a mapping of names to schemas or lists of strings";
        let path = self.schema.key(self.name);

        for (name, dependency) in self.entries(expected)? {
            let wrong = match dependency {
                Value::Sequence(names) => first_non_string(names),
                Value::Mapping(_) | Value::Bool(_) => {
                    check_schema(dependency, self.walk, &path.key(name))?;
                    None
                }
                other => Some(describe(other)),
            };
            if let Some(found) = wrong {
                return Err(self.must_be_but_found(expected, &format!("{found} for '{name}'")));
            }
        }
        Ok(())
    }
}

/// The first item of a list of names that is no string, for the "found" part of
/// a message.
fn first_non_string(names: &[Value]) -> Option<String> {
    names
        .iter()
        .enumerate()
        .find(|(_, name)| !matches!(name, Value::String(_)))
        .map(|(index, name)| format!("{} at index {index}", describe(name)))
}

/// What a value is, for the "found" part of a message. A number is written out:
/// it can be of the right type and still be out of range.
fn describe(value: &Value) -> String {
    match value {
        Value::Null => "null".to_owned(),
        Value::Bool(_) => "a boolean".to_owned(),
        Value::Int(number) => format!("the number {number}"),
        Value::Float(number) => format!("the number {number}"),
        // As long as the caller made it, so it is not written out.
        Value::BigInt(_) => "a number beyond 64 bits".to_owned(),
        Value::String(_) | Value::PlainTimestamp(_) | Value::Timestamp(_) => "a string".to_owned(),
        Value::Sequence(_) => "a list".to_owned(),
        Value::Mapping(_) => "a mapping".to_owned(),
        Value::Tagged(..) => "a tagged value".to_owned(),
        Value::Shared(shared) => describe(shared.value()),
    }
}

#[cfg(test)]
mod tests {
    use super::{CheckedSchema, MalformedSchema};
    use crate::decode::Value;

    fn text(value: &str) -> Value<'static> {
        Value::String(value.to_owned().into())
    }

    fn mapping(pairs: Vec<(&str, Value<'static>)>) -> Value<'static> {
        Value::Mapping(
            pairs
                .into_iter()
                .map(|(key, value)| (text(key), value))
                .collect(),
        )
    }

    /// The message `schema` is refused with, for a problem inside it.
    fn refusal(schema: Value<'static>) -> String {
        match CheckedSchema::new(schema) {
            Err(MalformedSchema::Keyword(message)) => message,
            Err(MalformedSchema::NotASchema(message)) => panic!("refused as a whole: {message}"),
            Ok(_) => panic!("the schema was accepted"),
        }
    }

    #[test]
    fn a_malformed_keyword_is_named_with_its_place() {
        let user = mapping(vec![("required", text("admin"))]);
        let schema = mapping(vec![("properties", mapping(vec![("user", user)]))]);
        assert_eq!(
            refusal(schema),
            "schema keyword 'required' at #/properties/user must be a list of strings, \
             found a string"
        );
    }

    #[test]
    fn a_path_is_escaped_as_a_json_pointer() {
        let schema = mapping(vec![(
            "properties",
            mapping(vec![(
                "a/b~c",
                mapping(vec![("allOf", Value::Sequence(vec![text("x")]))]),
            )]),
        )]);
        assert_eq!(
            refusal(schema),
            "schema at #/properties/a~1b~0c/allOf/0 must be a mapping or a boolean, \
             found a string"
        );
    }

    #[test]
    fn a_value_that_is_no_schema_is_refused_as_a_whole() {
        for value in [
            Value::Null,
            Value::Int(1),
            text("x"),
            Value::Sequence(vec![]),
        ] {
            assert!(matches!(
                CheckedSchema::new(value),
                Err(MalformedSchema::NotASchema(_))
            ));
        }
        assert!(CheckedSchema::new(Value::Bool(true)).is_ok());
        assert!(CheckedSchema::new(mapping(vec![])).is_ok());
    }

    #[test]
    fn a_reference_is_followed_into_an_unsupported_keyword() {
        let port = mapping(vec![("type", text("integr"))]);
        let schema = mapping(vec![
            ("$ref", text("#/components/port")),
            ("components", mapping(vec![("port", port)])),
        ]);
        assert!(refusal(schema).starts_with("schema keyword 'type' at #/components/port must be"));
    }

    #[test]
    fn a_reference_finds_its_target_in_a_large_mapping() {
        // More definitions than a mapping is scanned for, so the index is used.
        let names: Vec<String> = (0..40).map(|number| format!("d{number}")).collect();
        let mut definitions: Vec<(&str, Value<'static>)> = names
            .iter()
            .map(|name| (name.as_str(), mapping(vec![])))
            .collect();
        definitions.push(("wrong", mapping(vec![("type", text("integr"))])));
        // A second entry under the same key is not the one a `$ref` finds.
        definitions.push(("wrong", mapping(vec![])));

        let schema = mapping(vec![
            ("$ref", text("#/components/wrong")),
            ("components", mapping(definitions)),
        ]);
        assert!(refusal(schema).starts_with("schema keyword 'type' at #/components/wrong must be"));
    }

    #[test]
    fn a_reference_cycle_does_not_loop() {
        let itself = || mapping(vec![("$ref", text("#/$defs/a"))]);
        let schema = mapping(vec![
            ("$ref", text("#")),
            ("$defs", mapping(vec![("a", itself())])),
        ]);
        assert!(CheckedSchema::new(schema).is_ok());
    }

    #[test]
    fn a_deep_schema_is_checked_on_a_small_stack() {
        // Deeper than any schema from Python, which stops at 1000 levels.
        let deep = |innermost: Value<'static>| {
            (0..50_000).fold(innermost, |schema, _| mapping(vec![("not", schema)]))
        };

        std::thread::Builder::new()
            .stack_size(128 * 1024)
            .spawn(move || {
                assert!(CheckedSchema::new(deep(Value::Bool(true))).is_ok());
                let message = refusal(deep(Value::Int(1)));
                assert!(message.ends_with("must be a mapping or a boolean, found the number 1"));
            })
            .expect("a thread")
            .join()
            .expect("no overflow");
    }
}
