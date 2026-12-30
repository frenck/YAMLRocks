"""JSON Schema validation via the ``schema=`` argument to ``loads``."""

from __future__ import annotations

import math
import threading
import time

import pytest

import yamlrocks

SCHEMA = {
    "type": "object",
    "required": ["name", "port"],
    "properties": {
        "name": {"type": "string", "minLength": 1},
        "port": {"type": "integer", "minimum": 1, "maximum": 65535},
        "tags": {"type": "array", "items": {"type": "string"}, "minItems": 1},
        "mode": {"enum": ["dev", "prod"]},
    },
    "additionalProperties": False,
}


def test_valid_document_passes():
    """A document matching the schema loads successfully."""
    data = yamlrocks.loads(b"name: app\nport: 8080\ntags:\n  - web\n", schema=SCHEMA)
    assert data == {"name": "app", "port": 8080, "tags": ["web"]}


def test_missing_required_property():
    """A missing required property raises YAMLRocksDecodeError."""
    with pytest.raises(
        yamlrocks.YAMLRocksDecodeError, match="required property 'port'"
    ):
        yamlrocks.loads(b"name: app\n", schema=SCHEMA)


def test_type_mismatch_reports_location():
    """A type mismatch reports the offending path and line."""
    with pytest.raises(yamlrocks.YAMLRocksDecodeError, match=r"\$\.port .*line 2"):
        yamlrocks.loads(b"name: app\nport: not-a-number\n", schema=SCHEMA)


def test_minimum_violation():
    """A value exceeding the maximum raises YAMLRocksDecodeError."""
    with pytest.raises(yamlrocks.YAMLRocksDecodeError, match="greater than maximum"):
        yamlrocks.loads(b"name: app\nport: 70000\n", schema=SCHEMA)


def test_min_length_violation():
    """A string shorter than minLength raises YAMLRocksDecodeError."""
    with pytest.raises(yamlrocks.YAMLRocksDecodeError, match="minLength"):
        yamlrocks.loads(b"name: ''\nport: 80\n", schema=SCHEMA)


def test_array_item_type():
    """A wrongly-typed array item reports its indexed path."""
    with pytest.raises(yamlrocks.YAMLRocksDecodeError, match=r"\$\.tags\[1\]"):
        yamlrocks.loads(b"name: app\nport: 80\ntags:\n  - ok\n  - 5\n", schema=SCHEMA)


def test_enum_violation():
    """A value outside the enum raises YAMLRocksDecodeError."""
    with pytest.raises(yamlrocks.YAMLRocksDecodeError, match="enum"):
        yamlrocks.loads(b"name: app\nport: 80\nmode: staging\n", schema=SCHEMA)


def test_const_object_compares_full_structure():
    """`const` on an object matches by full contents, not as an empty mapping.

    The resolver previously collapsed every mapping to empty, so `const {}`
    accepted any mapping and a non-empty `const` accepted none.
    """
    schema = {"properties": {"a": {"const": {"k": 1}}}}
    # An equal object passes; order does not matter.
    assert yamlrocks.loads(b"a:\n  k: 1\n", schema=schema) == {"a": {"k": 1}}
    assert yamlrocks.loads(
        b"a:\n  k: 1\n  j: 2\n",
        schema={"properties": {"a": {"const": {"j": 2, "k": 1}}}},
    ) == {"a": {"k": 1, "j": 2}}
    # A different value, and a non-empty object against `const {}`, both fail.
    with pytest.raises(yamlrocks.YAMLRocksDecodeError, match="const"):
        yamlrocks.loads(b"a:\n  k: 2\n", schema=schema)
    with pytest.raises(yamlrocks.YAMLRocksDecodeError, match="const"):
        yamlrocks.loads(b"a:\n  k: 1\n", schema={"properties": {"a": {"const": {}}}})


def test_enum_array_compares_full_structure():
    """`enum` options that are arrays match by full contents."""
    schema = {"properties": {"a": {"enum": [[1, 2], [3, 4]]}}}
    assert yamlrocks.loads(b"a: [3, 4]\n", schema=schema) == {"a": [3, 4]}
    with pytest.raises(yamlrocks.YAMLRocksDecodeError, match="enum"):
        yamlrocks.loads(b"a: [1, 3]\n", schema=schema)
    # An empty-array enum option must not match a non-empty array.
    with pytest.raises(yamlrocks.YAMLRocksDecodeError, match="enum"):
        yamlrocks.loads(b"a: [1]\n", schema={"properties": {"a": {"enum": [[]]}}})


def test_ref_resolves_against_defs():
    """A `$ref` to `#/$defs/...` validates against the referenced subschema."""
    schema = {"$ref": "#/$defs/port", "$defs": {"port": {"type": "integer"}}}
    assert yamlrocks.loads(b"42", schema=schema) == 42
    with pytest.raises(yamlrocks.YAMLRocksDecodeError, match="integer"):
        yamlrocks.loads(b"not_int", schema=schema)


def test_ref_resolves_against_definitions():
    """A `$ref` to the draft-7 `#/definitions/...` location works too."""
    schema = {
        "properties": {"p": {"$ref": "#/definitions/p"}},
        "definitions": {"p": {"type": "string"}},
    }
    assert yamlrocks.loads(b"p: hello\n", schema=schema) == {"p": "hello"}
    with pytest.raises(yamlrocks.YAMLRocksDecodeError, match="string"):
        yamlrocks.loads(b"p: 5\n", schema=schema)


def test_ref_resolves_a_deep_json_pointer():
    """A `$ref` may point at any path within the schema, not just $defs."""
    schema = {
        "$ref": "#/$defs/a/properties/b",
        "$defs": {"a": {"properties": {"b": {"type": "boolean"}}}},
    }
    assert yamlrocks.loads(b"true", schema=schema) is True
    with pytest.raises(yamlrocks.YAMLRocksDecodeError, match="boolean"):
        yamlrocks.loads(b"5", schema=schema)


def test_ref_recurses_over_a_finite_document():
    """A recursive schema validates a finite nested document (no false cycle)."""
    schema = {
        "$ref": "#/$defs/node",
        "$defs": {
            "node": {
                "type": "object",
                "properties": {"child": {"$ref": "#/$defs/node"}},
            }
        },
    }
    assert yamlrocks.loads(b"child:\n  child:\n    x: 1\n", schema=schema) == {
        "child": {"child": {"x": 1}}
    }


def test_unresolvable_ref_is_an_error():
    """An unresolvable `$ref` is reported, never silently treated as permissive."""
    # A missing local pointer.
    with pytest.raises(yamlrocks.YAMLRocksDecodeError, match="unresolvable schema"):
        yamlrocks.loads(b"1", schema={"$ref": "#/$defs/nope", "$defs": {}})
    # A remote reference, which would need an external resolver.
    with pytest.raises(yamlrocks.YAMLRocksDecodeError, match="unresolvable schema"):
        yamlrocks.loads(b"1", schema={"$ref": "https://example.com/s.json"})


def test_an_unresolvable_ref_no_document_reaches_is_no_error():
    """A schema may hold a remote `$ref` in a part the document does not touch."""
    schema = {"properties": {"other": {"$ref": "https://example.com/s.json"}}}
    assert yamlrocks.loads(b"port: 1\n", schema=schema) == {"port": 1}


def test_cyclic_ref_is_bounded():
    """A `$ref` cycle is cut by the depth bound rather than looping forever."""
    schema = {"$ref": "#/$defs/a", "$defs": {"a": {"$ref": "#/$defs/a"}}}
    with pytest.raises(yamlrocks.YAMLRocksDecodeError, match="nesting too deep"):
        yamlrocks.loads(b"1", schema=schema)


def test_branching_ref_cycle_is_bounded():
    """A `$ref` cycle that branches through a combinator is bounded by a budget.

    `allOf` reaches the same `$ref` twice, doubling the work at each level; a
    per-chain depth cap alone would allow ~2^depth calls (an effective hang). A
    shared total-follow budget cuts it.
    """
    inner = {"allOf": [{"$ref": "#/$defs/a"}, {"$ref": "#/$defs/a"}]}
    schema = {"$ref": "#/$defs/a", "$defs": {"a": inner}}
    with pytest.raises(yamlrocks.YAMLRocksDecodeError, match="nesting too deep"):
        yamlrocks.loads(b"1", schema=schema)


def test_deeply_nested_value_under_enum_does_not_overflow():
    """A deep document under a container enum/const tears down without crashing.

    `enum`/`const` build a fully resolved copy of the value; that deep tree must
    be dropped iteratively, or a near-MAX_DEPTH document could overflow the stack
    on teardown (and abort under `panic = "abort"`).
    """
    depth = 900
    doc = (b"[" * depth) + b"1" + (b"]" * depth)
    # The exact verdict does not matter; the point is no crash on teardown.
    with pytest.raises(yamlrocks.YAMLRocksDecodeError):
        yamlrocks.loads(doc, schema={"enum": [[]]})
    with pytest.raises(yamlrocks.YAMLRocksDecodeError):
        yamlrocks.loads(doc, schema={"const": []})


def test_additional_property_rejected():
    """An undeclared property is rejected when additionalProperties is false."""
    with pytest.raises(
        yamlrocks.YAMLRocksDecodeError, match="additional property 'extra'"
    ):
        yamlrocks.loads(b"name: app\nport: 80\nextra: 1\n", schema=SCHEMA)


def test_min_items_violation():
    """An array shorter than minItems raises YAMLRocksDecodeError."""
    with pytest.raises(yamlrocks.YAMLRocksDecodeError, match="minItems"):
        yamlrocks.loads(b"name: app\nport: 80\ntags: []\n", schema=SCHEMA)


def test_nested_schema():
    """Validation recurses into nested object schemas."""
    schema = {
        "type": "object",
        "properties": {
            "server": {
                "type": "object",
                "required": ["host"],
                "properties": {"host": {"type": "string"}},
            }
        },
    }
    assert yamlrocks.loads(b"server:\n  host: localhost\n", schema=schema) == {
        "server": {"host": "localhost"}
    }
    with pytest.raises(
        yamlrocks.YAMLRocksDecodeError, match="required property 'host'"
    ):
        yamlrocks.loads(b"server:\n  port: 5432\n", schema=schema)


def test_combinator_any_of():
    """An anyOf combinator accepts matching values and rejects others."""
    schema = {"anyOf": [{"type": "string"}, {"type": "integer"}]}
    assert yamlrocks.loads(b"42", schema=schema) == 42
    assert yamlrocks.loads(b"hello", schema=schema) == "hello"
    with pytest.raises(yamlrocks.YAMLRocksDecodeError, match="anyOf"):
        yamlrocks.loads(b"3.14", schema=schema)


def test_number_accepts_int_and_float():
    """The number type accepts both int and float values."""
    schema = {"type": "object", "properties": {"x": {"type": "number"}}}
    assert yamlrocks.loads(b"x: 1\n", schema=schema) == {"x": 1}
    assert yamlrocks.loads(b"x: 1.5\n", schema=schema) == {"x": 1.5}


def test_schema_validates_annotated_mode():
    """Schema validation still runs when annotated mode uses the AST path."""
    with pytest.raises(
        yamlrocks.YAMLRocksDecodeError, match="required property 'port'"
    ):
        yamlrocks.loads(b"name: app\n", option=yamlrocks.OPT_ANNOTATED, schema=SCHEMA)


def test_schema_validates_round_trip_mode():
    """Schema validation still runs when round-trip mode returns a YAMLRocksDocument."""
    with pytest.raises(
        yamlrocks.YAMLRocksDecodeError, match="required property 'port'"
    ):
        yamlrocks.loads(b"name: app\n", option=yamlrocks.OPT_ROUND_TRIP, schema=SCHEMA)


def test_schema_validates_included_nodes(tmp_path):
    """Schema validation sees include-resolved values on the AST path."""
    (tmp_path / "port.yaml").write_text("not-a-number\n")
    with pytest.raises(yamlrocks.YAMLRocksDecodeError, match=r"\$\.port"):
        yamlrocks.loads(
            b"name: app\nport: !include port.yaml\n",
            option=yamlrocks.OPT_INCLUDES,
            include_dir=tmp_path,
            schema=SCHEMA,
        )


def test_schema_honors_yaml_1_1_resolution():
    """Schema validation uses YAML 1.1 scalar rules when requested."""
    schema = {"type": "object", "properties": {"flag": {"type": "boolean"}}}
    assert yamlrocks.loads(
        b"flag: yes\n", option=yamlrocks.OPT_YAML_1_1, schema=schema
    ) == {"flag": True}


def test_schema_validates_alias_as_referenced_value():
    """An aliased node validates as the value its anchor refers to."""
    schema = {
        "type": "object",
        "properties": {"b": {"type": "string", "enum": ["hello"]}},
    }
    assert yamlrocks.loads("a: &x hello\nb: *x\n", schema=schema) == {
        "a": "hello",
        "b": "hello",
    }


def test_schema_rejects_alias_violating_type():
    """An aliased value is validated, not silently treated as null."""
    schema = {"type": "object", "properties": {"b": {"type": "integer"}}}
    with pytest.raises(yamlrocks.YAMLRocksDecodeError):
        yamlrocks.loads("a: &x hello\nb: *x\n", schema=schema)


# -- In-file yaml-language-server schema directive ---------------------------

DIRECTIVE = b"# yaml-language-server: $schema=https://example.com/schema.json\n"


def test_schema_ref_detects_first_line_directive():
    """schema_ref returns the declared reference from the leading comment."""
    assert (
        yamlrocks.schema_ref(DIRECTIVE + b"name: app\n")
        == "https://example.com/schema.json"
    )


def test_schema_ref_returns_none_without_directive():
    """schema_ref returns None when no directive is present."""
    assert yamlrocks.schema_ref(b"name: app\n") is None


def test_schema_ref_ignores_plain_comments():
    """A plain comment is not mistaken for a schema directive."""
    assert yamlrocks.schema_ref(b"# just a note\nname: app\n") is None


def test_schema_ref_allows_leading_blank_and_comment_lines():
    """schema_ref scans the whole leading comment block, not only line one."""
    data = b"\n# copyright\n" + DIRECTIVE + b"name: app\n"
    assert yamlrocks.schema_ref(data) == "https://example.com/schema.json"


def test_schema_ref_stops_at_document_body():
    """A directive appearing after content is not detected."""
    assert yamlrocks.schema_ref(b"name: app\n" + DIRECTIVE) is None


def test_schema_ref_accepts_str_input():
    """schema_ref accepts str input as well as bytes."""
    assert (
        yamlrocks.schema_ref("# yaml-language-server: $schema=urn:x\na: 1\n") == "urn:x"
    )


def test_schema_auto_resolves_and_validates():
    """schema='auto' resolves the in-file ref and validates against it."""
    schema = {"type": "object", "properties": {"port": {"type": "integer"}}}
    seen = []

    def resolver(ref):
        seen.append(ref)
        return schema

    data = DIRECTIVE + b"port: not-a-number\n"
    with pytest.raises(yamlrocks.YAMLRocksDecodeError, match=r"\$\.port"):
        yamlrocks.loads(data, schema="auto", schema_resolver=resolver)
    assert seen == ["https://example.com/schema.json"]


def test_schema_auto_passes_for_valid_document():
    """schema='auto' returns the parsed value when the document conforms."""
    schema = {"type": "object", "properties": {"port": {"type": "integer"}}}
    data = DIRECTIVE + b"port: 8080\n"
    assert yamlrocks.loads(data, schema="auto", schema_resolver=lambda ref: schema) == {
        "port": 8080
    }


def test_schema_auto_skips_when_no_directive():
    """schema='auto' skips validation when the document has no directive."""
    called = False

    def resolver(ref):
        nonlocal called
        called = True
        return {"type": "integer"}

    assert yamlrocks.loads(
        b"port: text\n", schema="auto", schema_resolver=resolver
    ) == {"port": "text"}
    assert called is False


def test_schema_auto_skips_when_resolver_returns_none():
    """schema='auto' skips validation when the resolver declines the ref."""
    data = DIRECTIVE + b"port: not-a-number\n"
    assert yamlrocks.loads(data, schema="auto", schema_resolver=lambda ref: None) == {
        "port": "not-a-number"
    }


def test_schema_auto_requires_resolver():
    """schema='auto' without a resolver is a usage error."""
    with pytest.raises(ValueError, match="schema_resolver"):
        yamlrocks.loads(DIRECTIVE + b"port: 1\n", schema="auto")


def test_schema_resolver_requires_auto():
    """A resolver without schema='auto' is a usage error."""
    with pytest.raises(ValueError, match='schema="auto"'):
        yamlrocks.loads(
            DIRECTIVE + b"port: 1\n", schema_resolver=lambda ref: {"type": "object"}
        )


def test_schema_resolver_next_to_a_schema_dict_is_refused():
    """A resolver next to a schema dict is a usage error, not silently ignored."""
    with pytest.raises(ValueError, match='schema="auto"'):
        yamlrocks.loads(
            DIRECTIVE + b"port: 1\n",
            schema={"type": "object"},
            schema_resolver=lambda ref: {"type": "object"},
        )


def test_schema_auto_propagates_resolver_error():
    """An exception raised by the resolver surfaces to the caller."""

    def resolver(ref):
        raise RuntimeError("offline")

    with pytest.raises(RuntimeError, match="offline"):
        yamlrocks.loads(
            DIRECTIVE + b"port: 1\n", schema="auto", schema_resolver=resolver
        )


def test_schema_dict_path_still_works():
    """The explicit schema dict path is unchanged by the directive feature."""
    schema = {"type": "object", "required": ["port"]}
    with pytest.raises(
        yamlrocks.YAMLRocksDecodeError, match="required property 'port'"
    ):
        yamlrocks.loads(b"name: app\n", schema=schema)


# -- Additional validation keyword and combinator branches -------------------


def test_const_violation():
    """A value not equal to const raises with the const message."""
    schema = {"type": "object", "properties": {"x": {"const": 7}}}
    with pytest.raises(yamlrocks.YAMLRocksDecodeError, match="required const"):
        yamlrocks.loads(b"x: 5\n", schema=schema)


def test_const_passes_for_match():
    """A value equal to const validates successfully."""
    schema = {"type": "object", "properties": {"x": {"const": 7}}}
    assert yamlrocks.loads(b"x: 7\n", schema=schema) == {"x": 7}


def test_minimum_below_bound():
    """A value below minimum reports the minimum message."""
    schema = {"type": "object", "properties": {"x": {"minimum": 1}}}
    with pytest.raises(yamlrocks.YAMLRocksDecodeError, match="less than minimum"):
        yamlrocks.loads(b"x: 0\n", schema=schema)


def test_exclusive_minimum_violation():
    """A value equal to exclusiveMinimum is rejected."""
    schema = {"type": "object", "properties": {"x": {"exclusiveMinimum": 1}}}
    with pytest.raises(yamlrocks.YAMLRocksDecodeError, match="not greater than"):
        yamlrocks.loads(b"x: 1\n", schema=schema)


def test_exclusive_maximum_violation():
    """A value equal to exclusiveMaximum is rejected."""
    schema = {"type": "object", "properties": {"x": {"exclusiveMaximum": 5}}}
    with pytest.raises(yamlrocks.YAMLRocksDecodeError, match="not less than"):
        yamlrocks.loads(b"x: 5\n", schema=schema)


def test_max_length_violation():
    """A string longer than maxLength is rejected."""
    schema = {"type": "object", "properties": {"x": {"maxLength": 3}}}
    with pytest.raises(yamlrocks.YAMLRocksDecodeError, match="maxLength"):
        yamlrocks.loads(b"x: hello\n", schema=schema)


def test_max_items_violation():
    """An array longer than maxItems is rejected."""
    schema = {"type": "object", "properties": {"x": {"maxItems": 2}}}
    with pytest.raises(yamlrocks.YAMLRocksDecodeError, match="maxItems"):
        yamlrocks.loads(b"x: [1, 2, 3]\n", schema=schema)


def test_type_as_list_accepts_any_listed():
    """A type given as a list accepts any of the listed types."""
    schema = {"type": "object", "properties": {"x": {"type": ["string", "integer"]}}}
    assert yamlrocks.loads(b"x: 5\n", schema=schema) == {"x": 5}


def test_type_as_list_rejects_unlisted():
    """A type given as a list rejects a value of an unlisted type."""
    schema = {"type": "object", "properties": {"x": {"type": ["string", "integer"]}}}
    with pytest.raises(yamlrocks.YAMLRocksDecodeError, match=r"string \| integer"):
        yamlrocks.loads(b"x: 1.5\n", schema=schema)


def test_boolean_false_schema_rejects_everything():
    """A boolean schema of false rejects any value."""
    schema = {"type": "object", "properties": {"x": False}}
    with pytest.raises(yamlrocks.YAMLRocksDecodeError, match="schema is false"):
        yamlrocks.loads(b"x: 1\n", schema=schema)


def test_boolean_true_schema_accepts_everything():
    """A boolean schema of true accepts any value."""
    schema = {"type": "object", "properties": {"x": True}}
    assert yamlrocks.loads(b"x: anything\n", schema=schema) == {"x": "anything"}


def test_additional_properties_subschema_validates():
    """An additionalProperties subschema validates undeclared properties."""
    schema = {"type": "object", "additionalProperties": {"type": "string"}}
    assert yamlrocks.loads(b"a: hello\n", schema=schema) == {"a": "hello"}
    with pytest.raises(yamlrocks.YAMLRocksDecodeError, match="expected type string"):
        yamlrocks.loads(b"a: 1\n", schema=schema)


def test_all_of_combinator():
    """An allOf combinator enforces every subschema."""
    schema = {"allOf": [{"type": "integer"}, {"minimum": 10}]}
    assert yamlrocks.loads(b"42", schema=schema) == 42
    with pytest.raises(yamlrocks.YAMLRocksDecodeError, match="less than minimum"):
        yamlrocks.loads(b"5", schema=schema)


def test_one_of_combinator():
    """A oneOf combinator requires exactly one subschema to match."""
    schema = {"oneOf": [{"type": "string"}, {"type": "integer"}]}
    assert yamlrocks.loads(b"hello", schema=schema) == "hello"
    with pytest.raises(yamlrocks.YAMLRocksDecodeError, match="oneOf"):
        yamlrocks.loads(
            b"5", schema={"oneOf": [{"type": "integer"}, {"type": "number"}]}
        )


def test_not_combinator():
    """A not combinator rejects values matching its subschema."""
    schema = {"not": {"type": "integer"}}
    assert yamlrocks.loads(b"hello", schema=schema) == "hello"
    with pytest.raises(yamlrocks.YAMLRocksDecodeError, match="must not match"):
        yamlrocks.loads(b"5", schema=schema)


@pytest.mark.parametrize(
    ("schema", "found"),
    [
        ([1, 2, 3], "a list"),
        (5, "the number 5"),
        ("Auto", "a string"),
    ],
)
def test_a_schema_that_is_no_schema_is_a_type_error(schema, found):
    """A schema that is neither a mapping nor a boolean raises TypeError."""
    with pytest.raises(TypeError, match=f"^schema must be .*, found {found}$"):
        yamlrocks.loads(b"x: 1\n", schema=schema)


def test_a_boolean_schema_is_valid_at_the_top():
    """A whole schema of `True` accepts any document, and `False` none."""
    assert yamlrocks.loads(b"x: 1\n", schema=True) == {"x": 1}
    with pytest.raises(yamlrocks.YAMLRocksSchemaError, match="schema is false"):
        yamlrocks.loads(b"x: 1\n", schema=False)


def test_schema_bigint_is_integer_and_bounded():
    """An integer beyond i64 (Value::BigInt) still validates as type integer and
    is checked against numeric bounds."""
    big = b"n: 100000000000000000000000000\n"
    assert (
        yamlrocks.loads(
            big, schema={"type": "object", "properties": {"n": {"type": "integer"}}}
        )
        is not None
    )
    with pytest.raises(yamlrocks.YAMLRocksSchemaError):
        yamlrocks.loads(
            big,
            schema={
                "type": "object",
                "properties": {"n": {"type": "integer", "maximum": 100}},
            },
        )


TWO_TO_53 = 2**53
TWO_TO_64 = 2**64
TWO_TO_200 = 2**200


@pytest.mark.parametrize(
    ("value", "schema"),
    [
        (TWO_TO_53 + 1, {"maximum": TWO_TO_53}),
        (TWO_TO_53 + 1, {"maximum": float(TWO_TO_53)}),
        (TWO_TO_53 + 1, {"exclusiveMaximum": TWO_TO_53 + 1}),
        (TWO_TO_53 + 1, {"minimum": TWO_TO_53 + 2}),
        (-TWO_TO_53 - 1, {"minimum": -TWO_TO_53}),
        (-TWO_TO_53 - 1, {"exclusiveMinimum": -TWO_TO_53 - 1}),
        (TWO_TO_64 + 1, {"maximum": TWO_TO_64}),
        (TWO_TO_200 + 1, {"maximum": TWO_TO_200}),
        (TWO_TO_200 + 1, {"maximum": float(TWO_TO_200)}),
        (-TWO_TO_200 - 1, {"minimum": -TWO_TO_200}),
        (TWO_TO_200, {"maximum": TWO_TO_64}),
        (TWO_TO_200, {"exclusiveMaximum": float(TWO_TO_200)}),
        (-(2**127) - 1, {"minimum": float(-(2**127))}),
        (2**127, {"exclusiveMaximum": float(2**127)}),
    ],
)
def test_a_bound_compares_a_large_integer_exactly(value, schema):
    """An integer past what a float holds is not rounded onto its bound."""
    with pytest.raises(yamlrocks.YAMLRocksSchemaError, match=f"value {value} "):
        yamlrocks.loads(str(value).encode(), schema=schema)


@pytest.mark.parametrize(
    ("value", "schema"),
    [
        (TWO_TO_53 + 1, {"maximum": TWO_TO_53 + 1, "minimum": TWO_TO_53 + 1}),
        (TWO_TO_53 + 1, {"exclusiveMaximum": TWO_TO_53 + 2}),
        (TWO_TO_53 + 1, {"exclusiveMinimum": TWO_TO_53}),
        (TWO_TO_200 + 1, {"minimum": TWO_TO_200 + 1, "maximum": TWO_TO_200 + 1}),
        (TWO_TO_200, {"maximum": float(TWO_TO_200), "minimum": float(TWO_TO_200)}),
        (TWO_TO_200 + 1, {"exclusiveMinimum": float(TWO_TO_200)}),
        (-TWO_TO_200, {"maximum": 0, "minimum": -math.inf}),
        (5, {"maximum": 5.5, "exclusiveMinimum": 4.5}),
        (-(2**127), {"maximum": float(-(2**127)), "minimum": float(-(2**127))}),
        (2**127, {"maximum": float(2**127), "minimum": float(2**127)}),
    ],
)
def test_a_large_integer_within_its_bounds_passes(value, schema):
    """The exact comparison lets through what is within the bounds."""
    assert yamlrocks.loads(str(value).encode(), schema=schema) == value


@pytest.mark.parametrize(
    "keyword", ["minimum", "maximum", "exclusiveMinimum", "exclusiveMaximum"]
)
@pytest.mark.parametrize("option", [0, yamlrocks.OPT_ROUND_TRIP])
def test_a_nan_is_within_no_bound(keyword, option):
    """A NaN is neither below nor above a bound, so it fails each of them."""
    message = f"value NaN cannot be compared with {keyword} 0"
    with pytest.raises(yamlrocks.YAMLRocksSchemaError, match=message):
        yamlrocks.loads(b".nan", option=option, schema={keyword: 0})


def test_an_infinity_is_checked_against_a_bound():
    """An infinity is past every bound on its side, and within one on the other."""
    schema = {"minimum": 0}
    assert yamlrocks.loads(b".inf", schema=schema) == math.inf
    with pytest.raises(yamlrocks.YAMLRocksSchemaError, match="value -inf is less"):
        yamlrocks.loads(b"-.inf", schema=schema)


def test_schema_accepts_integer_valued_float_bounds():
    """A count bound written as an integer-valued float (minItems: 2.0) is
    honored, as JSON Schema permits either spelling."""
    schema = {"type": "object", "properties": {"a": {"type": "array", "minItems": 2.0}}}
    assert yamlrocks.loads(b"a: [1, 2]\n", schema=schema) == {"a": [1, 2]}
    with pytest.raises(yamlrocks.YAMLRocksSchemaError):
        yamlrocks.loads(b"a: [1]\n", schema=schema)


def test_merge_key_violation_in_merged_value_is_caught():
    """A `<<` merge is applied before validation, so a type violation carried in
    through the merge is caught (validation sees what `loads()` returns)."""
    schema = {
        "type": "object",
        "properties": {"prod": {"properties": {"port": {"type": "integer"}}}},
    }
    src = b"d: &d\n  port: not_a_number\nprod:\n  <<: *d\n"
    with pytest.raises(yamlrocks.YAMLRocksSchemaError):
        yamlrocks.loads(src, schema=schema)


def test_merge_key_satisfies_required_and_is_not_an_extra_property():
    """`required` met only through a `<<` merge passes, and the literal `<<` key
    is consumed so it is not flagged by additionalProperties: false."""
    schema = {
        "properties": {
            "prod": {
                "required": ["a", "b"],
                "additionalProperties": False,
                "properties": {
                    "a": {"type": "integer"},
                    "b": {"type": "integer"},
                },
            }
        }
    }
    assert yamlrocks.loads(
        b"d: &d\n  a: 1\n  b: 2\nprod:\n  <<: *d\n", schema=schema
    ) == {
        "d": {"a": 1, "b": 2},
        "prod": {"a": 1, "b": 2},
    }


def test_explicit_key_overrides_merged_value_in_validation():
    """An explicit key wins over the merged one, so the explicit (valid) value is
    what gets validated."""
    schema = {"properties": {"prod": {"properties": {"port": {"type": "integer"}}}}}
    src = b"d: &d\n  port: not_a_number\nprod:\n  <<: *d\n  port: 5\n"
    assert yamlrocks.loads(src, schema=schema) == {
        "d": {"port": "not_a_number"},
        "prod": {"port": 5},
    }


def test_merge_sequence_preserves_all_leftovers_for_validation():
    """A `<<` sequence mixing a mapping and several non-mergeable elements merges
    the mapping and preserves every leftover (not just the first) under one
    literal `<<`, so the validator sees the same shape `loads()` returns."""
    # `loads()` keeps both scalars under `<<` as a two-element list.
    src = b"base: &b\n  x: 1\no:\n  <<: [*b, p, q]\n"
    assert yamlrocks.loads(src)["o"] == {"x": 1, "<<": ["p", "q"]}
    # The validator must see the same two-element `<<`; before, it saw only `[p]`.
    passing = {"properties": {"o": {"properties": {"<<": {"minItems": 2}}}}}
    assert yamlrocks.loads(src, schema=passing)["o"]["<<"] == ["p", "q"]
    # minItems: 3 correctly fails (there are only two leftovers).
    failing = {"properties": {"o": {"properties": {"<<": {"minItems": 3}}}}}
    with pytest.raises(yamlrocks.YAMLRocksSchemaError):
        yamlrocks.loads(src, schema=failing)


def test_tuple_form_items_validates_positionally():
    """`items` as an array of schemas validates each element against its position
    (draft-07 tuple validation), instead of accepting anything."""
    schema = {"type": "array", "items": [{"type": "integer"}, {"type": "string"}]}
    assert yamlrocks.loads(b"[1, two]\n", schema=schema) == [1, "two"]
    with pytest.raises(yamlrocks.YAMLRocksSchemaError):
        yamlrocks.loads(b"[one, two]\n", schema=schema)


def test_tuple_form_items_additional_items_false_forbids_extras():
    """`additionalItems: false` rejects elements past the declared tuple."""
    schema = {
        "type": "array",
        "items": [{"type": "integer"}],
        "additionalItems": False,
    }
    assert yamlrocks.loads(b"[1]\n", schema=schema) == [1]
    with pytest.raises(yamlrocks.YAMLRocksSchemaError):
        yamlrocks.loads(b"[1, 2]\n", schema=schema)


@pytest.mark.parametrize("size", [3, 15, 16, 17, 200])
def test_unique_items_compares_mappings_of_any_size_in_any_order(size):
    """Two mappings with the same pairs are equal items however they are ordered."""
    forward = ", ".join(f"k{index}: {index}" for index in range(size))
    backward = ", ".join(f"k{index}: {index}.0" for index in reversed(range(size)))
    other_value = backward.replace("k0: 0.0", "k0: 1")
    other_key = backward.replace("k0: 0.0", "j0: 0")
    schema = {"uniqueItems": True}

    with pytest.raises(yamlrocks.YAMLRocksSchemaError, match="not unique"):
        yamlrocks.loads(f"[{{{forward}}}, {{{backward}}}]", schema=schema)
    for different in (other_value, other_key):
        yamlrocks.loads(f"[{{{forward}}}, {{{different}}}]", schema=schema)


@pytest.mark.parametrize("padding", [0, 20])
def test_unique_items_counts_a_pair_a_mapping_key_repeats(padding):
    """A mapping in a key keeps a repeated pair, and equals one that repeats it too."""
    more = "".join(f", k{index}: {index}" for index in range(padding))
    twice_a = f"? {{a: 1, a: 1, b: 2{more}}}\n  : x\n"
    twice_b = f"? {{a: 1, b: 2, b: 2{more}}}\n  : x\n"
    reordered = f"? {{b: 2, a: 1, a: 1{more}}}\n  : x\n"
    schema = {"uniqueItems": True}

    yamlrocks.loads(f"- {twice_a}- {twice_b}", schema=schema)
    yamlrocks.loads(f"- {twice_b}- {twice_a}", schema=schema)
    with pytest.raises(yamlrocks.YAMLRocksSchemaError, match="not unique"):
        yamlrocks.loads(f"- {twice_a}- {reordered}", schema=schema)


def test_unique_items_finds_a_key_that_repeats_a_pair_in_a_large_mapping():
    """A large mapping finds a key that is a mapping with a repeated pair by its pairs."""
    others = "".join(f"  k{index}: {index}\n" for index in range(20))
    twice_a = "{a: 1, a: 1, b: 2}"
    schema = {"uniqueItems": True}

    def items(first_key: str, second_key: str) -> str:
        return (
            f"-\n{others}  ? {first_key}\n  : x\n-\n  ? {second_key}\n  : x\n{others}"
        )

    for different in ("{a: 1, b: 2, b: 2}", "{a: 1, b: 2}", "{a: 1, a: 1, a: 1, b: 2}"):
        yamlrocks.loads(items(twice_a, different), schema=schema)
        yamlrocks.loads(items(different, twice_a), schema=schema)
    for same in (twice_a, "{b: 2, a: 1, a: 1}", "{a: 1, b: 2, a: 1.0}"):
        with pytest.raises(yamlrocks.YAMLRocksSchemaError, match="not unique"):
            yamlrocks.loads(items(twice_a, same), schema=schema)


def test_unique_items_finds_a_repeat_among_many_items():
    """A repeat is found wherever it is in a long sequence, and only a repeat."""
    items = [f"- item {index}\n" for index in range(3000)]
    schema = {"uniqueItems": True}

    yamlrocks.loads("".join(items), schema=schema)
    for position in (0, 1500, 2999):
        repeated = [*items, items[position]]
        with pytest.raises(yamlrocks.YAMLRocksSchemaError, match="not unique"):
            yamlrocks.loads("".join(repeated), schema=schema)


@pytest.mark.parametrize(
    ("doc", "schema", "valid"),
    [
        (b"6", {"type": "integer", "multipleOf": 2}, True),
        (b"7", {"type": "integer", "multipleOf": 2}, False),
        (b"[1, 2, 3]", {"type": "array", "uniqueItems": True}, True),
        (b"[1, 1, 2]", {"type": "array", "uniqueItems": True}, False),
        # uniqueItems uses value equality: 1 == 1.0, and objects compare
        # order-independently, so these are duplicates.
        (b"[1, 1.0]", {"uniqueItems": True}, False),
        (b"[{a: 1, b: 2}, {b: 2, a: 1}]", {"uniqueItems": True}, False),
        (b"[{a: 1, b: 2}, {b: 2, a: 3}]", {"uniqueItems": True}, True),
        (b"[0, -0.0]", {"uniqueItems": True}, False),
        (b"[.nan, .nan]", {"uniqueItems": True}, True),
        (b"[[.nan], [.nan]]", {"uniqueItems": True}, True),
        (b"[[1, 2], [1.0, 2.0]]", {"uniqueItems": True}, False),
        (b"[[1, 2], [2, 1]]", {"uniqueItems": True}, True),
        (b'[1, "1", true, null, [1], {1: 1}]', {"uniqueItems": True}, True),
        (b"[18446744073709551616, 0x10000000000000000]", {"uniqueItems": True}, False),
        (b"[18446744073709551616, 18446744073709551617]", {"uniqueItems": True}, True),
        # An integer equals a float only when they are the same number, also
        # where a float cannot hold every integer any more.
        (b"[9007199254740992, 9007199254740992.0]", {"uniqueItems": True}, False),
        (b"[9007199254740993, 9007199254740992.0]", {"uniqueItems": True}, True),
        (b"[9223372036854775807, 9223372036854775808.0]", {"uniqueItems": True}, True),
        (
            b"[-4611686018427387904, -4611686018427387904.0]",
            {"uniqueItems": True},
            False,
        ),
        (
            b"[-4611686018427387905, -4611686018427387904.0]",
            {"uniqueItems": True},
            True,
        ),
        # The lowest 64-bit integer is read as a big integer.
        (
            b"[-9223372036854775808, -9223372036854775808.0]",
            {"uniqueItems": True},
            False,
        ),
        (
            b"[-9223372036854775809, -9223372036854775808.0]",
            {"uniqueItems": True},
            True,
        ),
        (b"9007199254740993", {"const": 9007199254740992.0}, False),
        (b"9007199254740992", {"const": 9007199254740992.0}, True),
        (b"9007199254740993", {"enum": [9007199254740992.0, 1]}, False),
        (b'[1, "x"]', {"type": "array", "contains": {"type": "string"}}, True),
        (b"[1, 2]", {"type": "array", "contains": {"type": "string"}}, False),
        (b"{a: 1, b: 2}", {"minProperties": 2, "maxProperties": 2}, True),
        (b"{a: 1}", {"minProperties": 2}, False),
        (b"{a: 1, b: 2, c: 3}", {"maxProperties": 2}, False),
        (b"{a: 1, b: 2}", {"dependencies": {"a": ["b"]}}, True),
        (b"{a: 1}", {"dependencies": {"a": ["b"]}}, False),
        (b"{ab: 1}", {"propertyNames": {"maxLength": 3}}, True),
        (b"{abcd: 1}", {"propertyNames": {"maxLength": 3}}, False),
        # A property name is always a string, even a numeric-looking key: `123`
        # is the name "123", so `type: string` passes and a `pattern` applies.
        (b"{123: x}", {"propertyNames": {"type": "string"}}, True),
        (b"{123: x}", {"propertyNames": {"pattern": "^[a-z]+$"}}, False),
        (b'v: "12345"', {"properties": {"v": {"pattern": "^[0-9]+$"}}}, True),
        (b'v: "12a"', {"properties": {"v": {"pattern": "^[0-9]+$"}}}, False),
        (b"{s_x: 1}", {"patternProperties": {"^s_": {"type": "integer"}}}, True),
        (b"{s_x: hi}", {"patternProperties": {"^s_": {"type": "integer"}}}, False),
        (b"1.0", {"type": "integer"}, True),  # integral float is an integer (draft-07)
        (b"2.5", {"type": "integer"}, False),
    ],
)
def test_extended_schema_keywords(doc, schema, valid):
    """The extended keyword set (multipleOf, uniqueItems, contains,
    min/maxProperties, dependencies, propertyNames, pattern, patternProperties,
    and integral-float integers) is enforced, not silently ignored."""
    if valid:
        yamlrocks.loads(doc, schema=schema)
    else:
        with pytest.raises(yamlrocks.YAMLRocksSchemaError):
            yamlrocks.loads(doc, schema=schema)


def test_schema_invalid_pattern_is_reported_not_ignored():
    """A malformed regex in a schema pattern surfaces as a schema error rather
    than being silently skipped."""
    with pytest.raises(yamlrocks.YAMLRocksSchemaError, match="regex"):
        yamlrocks.loads(
            b'v: "x"', schema={"properties": {"v": {"pattern": "[unclosed"}}}
        )


@pytest.mark.parametrize(
    "fault",
    [
        {"$ref": "#/$defs/nope"},
        {"$ref": "https://example.com/s.json"},
        {"pattern": "(?!x)y"},
        {"patternProperties": {"[unclosed": {}}},
    ],
    ids=["missing-ref", "remote-ref", "pattern", "pattern-properties"],
)
@pytest.mark.parametrize(
    "wrap",
    [
        lambda fault: {"not": fault},
        lambda fault: {"not": {"not": fault}},
        lambda fault: {"anyOf": [fault, True]},
        lambda fault: {"oneOf": [fault, True]},
        lambda fault: {"contains": fault},
        lambda fault: {"not": {"allOf": [fault]}},
    ],
    ids=["not", "not-not", "anyOf", "oneOf", "contains", "not-allOf"],
)
def test_a_fault_in_the_schema_is_not_read_as_a_mismatch(wrap, fault):
    """A branch the validator cannot use fails the document, also under `not`."""
    # A pattern is only compiled for a value it applies to: a string, or the
    # keys of a mapping.
    value = "{a: 1}" if "patternProperties" in fault else "text"
    source = f"[{value}]" if "contains" in wrap(fault) else value

    with pytest.raises(yamlrocks.YAMLRocksSchemaError, match=r"\$ref|regex"):
        yamlrocks.loads(source, schema=wrap(fault))


def test_an_invalid_pattern_no_document_reaches_is_no_error():
    """A schema may hold a regex the engine lacks in a part the document does not touch."""
    schema = {"properties": {"other": {"pattern": "(?!x)y"}}}
    assert yamlrocks.loads(b"port: 1\n", schema=schema) == {"port": 1}


def test_multiple_of_is_exact_for_integers():
    """`multipleOf` on integers is exact, not a lossy float check: a large odd
    integer is not mistaken for a multiple of an even one after `f64` rounding.
    Big integers beyond `i64` are handled exactly too (via `i128`)."""
    # Regression: this large odd integer used to pass `multipleOf: 2` because it
    # lost precision as an f64.
    with pytest.raises(yamlrocks.YAMLRocksSchemaError):
        yamlrocks.loads(b"10000000000000001\n", schema={"multipleOf": 2})
    with pytest.raises(yamlrocks.YAMLRocksSchemaError):
        yamlrocks.loads(b"10000000000000002\n", schema={"multipleOf": 4})
    # A big integer past i64 is still checked exactly.
    with pytest.raises(yamlrocks.YAMLRocksSchemaError):
        yamlrocks.loads(b"100000000000000000000000001\n", schema={"multipleOf": 2})
    # Genuine multiples still pass.
    assert yamlrocks.loads(b"9\n", schema={"multipleOf": 3}) == 9
    assert yamlrocks.loads(
        b"100000000000000000000000000\n", schema={"multipleOf": 2}
    ) == (100000000000000000000000000)
    # A clearly non-integral float multiple is rejected.
    with pytest.raises(yamlrocks.YAMLRocksSchemaError):
        yamlrocks.loads(b"3.0000001\n", schema={"multipleOf": 1.0})


def test_numeric_checks_handle_yaml_1_1_underscore_big_ints():
    """A YAML 1.1 big-int literal keeps its `_` separators in the resolved value,
    so the numeric checks must strip them before parsing. Otherwise the parse
    failed and the whole numeric check (multipleOf, minimum, ...) was silently
    skipped, letting an odd big integer pass `multipleOf: 2`."""
    opt = yamlrocks.OPT_YAML_1_1
    # Odd big int with separators is not a multiple of 2; even one is.
    with pytest.raises(yamlrocks.YAMLRocksSchemaError):
        yamlrocks.loads(
            b"20_000_000_000_000_000_001\n", option=opt, schema={"multipleOf": 2}
        )
    assert (
        yamlrocks.loads(
            b"20_000_000_000_000_000_000\n", option=opt, schema={"multipleOf": 2}
        )
        == 20000000000000000000
    )
    # A bound check on the same literal is enforced, not skipped.
    with pytest.raises(yamlrocks.YAMLRocksSchemaError):
        yamlrocks.loads(
            b"20_000_000_000_000_000_001\n",
            option=opt,
            schema={"minimum": 99999999999999999999999},
        )


@pytest.mark.parametrize(
    ("src", "valid_type"),
    [
        pytest.param("a: !!str\n", "string", id="str-tag"),
        pytest.param("a: !custom\n", "string", id="custom-tag"),
        pytest.param(
            "%TAG !! tag:example.com,2000:\n---\na: !!null\n",
            "string",
            id="handle-redefined",
        ),
        pytest.param("a: !!null\n", "null", id="null-tag"),
        pytest.param("a:\n", "null", id="untagged"),
    ],
)
def test_a_tagged_empty_value_validates_as_what_it_loads_as(src, valid_type):
    """An empty value under a tag is checked as the value loading gives it."""
    other_type = "null" if valid_type == "string" else "string"
    for option in (0, yamlrocks.OPT_ROUND_TRIP):
        schema = {"type": "object", "properties": {"a": {"type": valid_type}}}
        yamlrocks.loads(src, option=option, schema=schema)

        schema["properties"]["a"]["type"] = other_type
        with pytest.raises(yamlrocks.YAMLRocksDecodeError):
            yamlrocks.loads(src, option=option, schema=schema)


STRING_VALUES = {"type": "object", "additionalProperties": {"type": "string"}}


@pytest.mark.parametrize(
    ("source", "valid"),
    [
        (b"<<: {1: ok, 1.0: 0}\n", False),
        (b"<<: {1: 0, 1.0: ok}\n", True),
        (b"a: s\n<<: {b: 1, b: y}\n", True),
        (b"1: e\n<<: {1: ok, 1.0: 0}\n", True),
    ],
    ids=[
        "equal-keys-last-bad",
        "equal-keys-last-good",
        "repeat-last-good",
        "explicit-wins",
    ],
)
def test_a_key_a_merge_source_repeats_is_validated_with_its_last_value(source, valid):
    """A key a merge source repeats is validated with the value it loads as, its last one."""
    if valid:
        yamlrocks.loads(source, schema=STRING_VALUES)
        return

    with pytest.raises(yamlrocks.YAMLRocksSchemaError):
        yamlrocks.loads(source, schema=STRING_VALUES)


def test_empty_value_error_reports_the_value_position():
    """A schema error on a value left out (`key:`) points just past its `:`."""
    schema = {"type": "object", "properties": {"a": {"type": "string"}}}

    with pytest.raises(
        yamlrocks.YAMLRocksSchemaError, match=r"\$\.a \(line 2, column 3\)"
    ):
        yamlrocks.loads(b"x: 1\na:\nb: 2\n", schema=schema)


@pytest.mark.parametrize("option", [0, yamlrocks.OPT_ROUND_TRIP])
@pytest.mark.parametrize(
    "source",
    [
        b"src: &s\n  ? {<<: {x: 1}}\n  : a\nm:\n  <<: *s\n  ? {x: 1}\n  : b\n",
        b"src: &s\n  ? [{<<: {x: 1}}]\n  : a\nm:\n  <<: *s\n  ? [{x: 1}]\n  : b\n",
    ],
    ids=["mapping-key", "sequence-key"],
)
def test_a_merge_key_inside_a_collection_key_is_a_literal_key(source, option):
    """A `<<` inside a collection key does not merge, so that key differs from one written without it."""
    assert len(yamlrocks.loads(source)["m"]) == 2
    schema = {"properties": {"m": {"minProperties": 2}}}

    yamlrocks.loads(source, option=option, schema=schema)


@pytest.mark.parametrize("option", [0, yamlrocks.OPT_ROUND_TRIP])
@pytest.mark.parametrize(
    ("source", "kept"),
    [
        (b'm: {<<: other, "<<": literal}\n', "literal"),
        (b'm: {"<<": literal, <<: other}\n', "literal"),
        (b"s: &s {'<<': from_source}\nm: {<<: [*s, x]}\n", "from_source"),
        (b"s: &s {'<<': from_source}\nm: {<<: [x, *s]}\n", "from_source"),
        (b"m:\n  <<: a\n  <<: [b, c]\n  k: 1\n", ["a", "b", "c"]),
    ],
    ids=[
        "explicit-after",
        "explicit-before",
        "merged-in-first",
        "merged-in-last",
        "leftovers-join",
    ],
)
def test_merge_leftovers_share_the_one_literal_merge_key(source, kept, option):
    """What merges leave over is validated under one `<<` key, which a written or merged-in `"<<"` wins."""
    loaded = yamlrocks.loads(source)["m"]
    assert loaded["<<"] == kept
    schema = {
        "properties": {
            "m": {
                "required": ["<<"],
                "maxProperties": len(loaded),
                "properties": {"<<": {"const": kept}},
            }
        }
    }

    yamlrocks.loads(source, option=option, schema=schema)


@pytest.mark.parametrize("option", [0, yamlrocks.OPT_ROUND_TRIP])
@pytest.mark.parametrize(
    ("source", "kept"),
    [
        (b"m: {<<: !!str , a: 1}\n", True),
        (b"m: {<<: !custom , a: 1}\n", True),
        (b"m: {<<: !!null , a: 1}\n", False),
        (b"m: {<<: , a: 1}\n", False),
    ],
    ids=["str", "custom", "null", "untagged"],
)
def test_a_tagged_empty_merge_value_is_kept_as_loads_keeps_it(source, kept, option):
    """An empty `<<` value a tag makes a value stays under `<<`; an untagged or null one is dropped."""
    assert ("<<" in yamlrocks.loads(source)["m"]) is kept
    schema = {
        "properties": {"m": {"required": ["<<"]} if kept else {"maxProperties": 1}}
    }

    yamlrocks.loads(source, option=option, schema=schema)


@pytest.mark.parametrize("option", [0, yamlrocks.OPT_ROUND_TRIP])
@pytest.mark.parametrize("directive", ["", "%YAML 1.1\n---\n"], ids=["1.2", "1.1"])
@pytest.mark.parametrize(
    ("value", "kept"),
    [
        ("null", "keep"),
        ("~", "keep"),
        ("Null", "keep"),
        ("NULL", "keep"),
        ('"null"', ["null", "keep"]),
        ("!t null", ["null", "keep"]),
    ],
)
def test_a_null_merge_value_is_dropped_as_loads_drops_it(
    value, kept, directive, option
):
    """A `<<` value that reads as null merges nothing and leaves nothing over; a quoted `"null"` stays."""
    source = f"{directive}m:\n  <<: {value}\n  <<: keep\n"
    assert yamlrocks.loads(source)["m"] == {"<<": kept}
    schema = {
        "properties": {"m": {"required": ["<<"], "properties": {"<<": {"const": kept}}}}
    }

    yamlrocks.loads(source, option=option, schema=schema)


LOADS_THAT_VALIDATE = pytest.mark.parametrize(
    "option",
    [
        0,
        yamlrocks.OPT_ROUND_TRIP,
        yamlrocks.OPT_ANNOTATED,
        yamlrocks.OPT_INCLUDES,
    ],
    ids=["plain", "round-trip", "annotated", "includes"],
)


def _validating(option, directory):
    """The `loads` arguments for one of `LOADS_THAT_VALIDATE`.

    The includes path resolves against a directory, so it gets an empty one:
    these documents include nothing.
    """
    if option & yamlrocks.OPT_INCLUDES:
        return {"option": option, "include_dir": directory}
    return {"option": option}


def _is_valid(source, schema, **kwargs):
    """Whether `source` passes `schema`."""
    try:
        yamlrocks.loads(source, schema=schema, **kwargs)
    except yamlrocks.YAMLRocksSchemaError:
        return False
    return True


@LOADS_THAT_VALIDATE
@pytest.mark.parametrize(
    ("source", "schema", "valid"),
    [
        ("a: text\na: 2\n", {"properties": {"a": {"type": "integer"}}}, True),
        ("a: 2\na: text\n", {"properties": {"a": {"type": "integer"}}}, False),
        ("a: 1\na: 2\n", {"const": {"a": 2}}, True),
        ("a: 1\na: 2\n", {"enum": [{"a": 2}]}, True),
        ("a: 1\na: 2\n", {"maxProperties": 1}, True),
        ("a: 1\na: 2\n", {"minProperties": 2}, False),
        ("- {a: 1, a: 2}\n- {a: 2}\n", {"uniqueItems": True}, False),
        ("<<: {a: 1}\na: x\na: 3\n", {"const": {"a": 3}}, True),
    ],
    ids=[
        "value-last-good",
        "value-last-bad",
        "const",
        "enum",
        "maxProperties",
        "minProperties",
        "uniqueItems",
        "next-to-a-merge",
    ],
)
def test_a_repeated_key_is_validated_once_with_its_last_value(
    source, schema, valid, option, tmp_path
):
    """A schema sees a repeated key as the data has it: one entry, with the last value."""
    assert _is_valid(source, schema, **_validating(option, tmp_path)) is valid


@LOADS_THAT_VALIDATE
@pytest.mark.parametrize(
    ("source", "name", "gone"),
    [
        ("1: x\n1.0: y\n", "1", "1.0"),
        ("1.0: x\n1: y\n", "1.0", "1"),
        # A written key takes over the value of a merged-in one, not its place
        # or its spelling, as in the `dict`.
        ("<<: {1.0: x}\n1: y\n", "1.0", "1"),
        ("1: y\n<<: {1.0: x}\n", "1", "1.0"),
    ],
    ids=["int-first", "float-first", "merged-first", "written-first"],
)
def test_equal_keys_go_by_the_name_the_data_keeps(source, name, gone, option, tmp_path):
    """Two spellings of one key are one property, under the first spelling."""
    (key,) = yamlrocks.loads(source)
    assert str(key) == name

    schema = {
        "required": [name],
        "properties": {name: {"const": "y"}, gone: False},
        "propertyNames": {"enum": [name]},
    }

    load = _validating(option, tmp_path)
    assert _is_valid(source, schema, **load)
    assert not _is_valid(source, {"required": [gone]}, **load)


def test_two_spellings_of_a_moment_are_one_property():
    """With OPT_TIMESTAMPS, keys that load as one datetime count as one."""
    source = "2020-01-01T00:00:00Z: x\n2020-01-01 00:00:00Z: y\n"

    assert _is_valid(source, {"maxProperties": 1}, option=yamlrocks.OPT_TIMESTAMPS)
    assert not _is_valid(source, {"maxProperties": 1})


def test_a_repeated_key_error_points_at_the_last_value():
    """A schema error on a repeated key is reported where its last value is."""
    schema = {"properties": {"a": {"type": "integer"}}}

    with pytest.raises(
        yamlrocks.YAMLRocksSchemaError, match=r"\$\.a \(line 3, column 4\)"
    ):
        yamlrocks.loads("a: 1\nb: 2\na: text\n", schema=schema)


HANDLED_TAGS = pytest.mark.parametrize(
    "handling",
    [
        {"tags": {"!t": lambda value: ("t", value)}},
        {"tag_handler": lambda tag, value: (tag, value)},
        {"option": yamlrocks.OPT_PASSTHROUGH_TAG},
    ],
    ids=["tags", "tag_handler", "passthrough"],
)


@HANDLED_TAGS
@pytest.mark.parametrize(
    "source",
    ["!t a: text\na: 2\n", "<<: {!t a: text}\na: 2\n", "a: 2\n<<: {!t a: text}\n"],
    ids=["written", "merged-first", "merged-last"],
)
def test_a_key_under_a_handled_tag_is_a_property_of_its_own(source, handling):
    """A value under `!t a` is checked next to `a` when the data has both."""
    schema = {"properties": {"a": {"type": "integer"}}}
    assert len(yamlrocks.loads(source, **handling)) == 2
    assert len(yamlrocks.loads(source)) == 1

    assert not _is_valid(source, schema, **handling)
    assert _is_valid(source, schema)


@pytest.mark.parametrize("extra", ["", "<<: {b: 1}\n"], ids=["alone", "with-a-merge"])
@pytest.mark.parametrize("key", ["!t a", "[!t a]", "{!t a: 1}"])
def test_a_repeated_passthrough_key_is_checked_every_time(key, extra):
    """Passthrough keeps two equal tagged keys apart on annotated loads, so neither goes unchecked."""
    option = yamlrocks.OPT_PASSTHROUGH_TAG | yamlrocks.OPT_ANNOTATED
    source = f"{extra}{key}: 1\n{key}: 2\n"
    count = len(yamlrocks.loads(source, option=option))
    assert count == (3 if extra else 2)

    assert _is_valid(source, {"minProperties": count}, option=option)


@LOADS_THAT_VALIDATE
@pytest.mark.parametrize(
    "source",
    [
        ".nan: text\n.nan: 2\n",
        "[.nan]: text\n[.nan]: 2\n",
        "{a: .nan}: text\n{a: .nan}: 2\n",
        "<<: {.nan: text}\n.nan: 2\n",
        "<<: {.nan: text, .nan: 2}\n",
        "<<: [{.nan: 2}, {.nan: text}]\n",
    ],
    ids=["scalar", "sequence", "mapping", "over-a-merge", "in-a-merge", "two-merges"],
)
def test_every_nan_key_is_checked(source, option, tmp_path):
    """Two NaN keys stay two keys in a `dict`, so the values of both are checked."""
    load = _validating(option, tmp_path)
    assert _is_valid(source, {"minProperties": 2}, **load)
    if "[.nan]" not in source and "{a:" not in source:
        schema = {"additionalProperties": {"type": "integer"}}
        assert not _is_valid(source, schema, **load)


@pytest.mark.parametrize(
    "option",
    [
        pytest.param(0, id="loads"),
        pytest.param(yamlrocks.OPT_ANNOTATED, id="annotated"),
        pytest.param(yamlrocks.OPT_SECRETS, id="secrets"),
    ],
)
def test_schema_checks_the_document_the_load_returns(option, tmp_path):
    """An empty first document loads as None, without validating the one after it."""
    schema = {"type": "object", "properties": {"a": {"type": "string"}}}
    # The secrets path resolves against a directory; an empty one does here.
    include_dir = tmp_path if option & yamlrocks.OPT_SECRETS else None

    assert (
        yamlrocks.loads(
            "---\n---\na: 1\n", option=option, schema=schema, include_dir=include_dir
        )
        is None
    )
    with pytest.raises(yamlrocks.YAMLRocksSchemaError, match="expected type string"):
        yamlrocks.loads(
            "---\na: 1\n---\n", option=option, schema=schema, include_dir=include_dir
        )


def test_round_trip_schema_checks_the_first_document_with_content():
    """A round-trip document skips its empty documents, and so does the schema."""
    schema = {"type": "object", "properties": {"a": {"type": "string"}}}

    with pytest.raises(yamlrocks.YAMLRocksSchemaError, match="expected type string"):
        yamlrocks.loads(
            "---\n---\na: 1\n", option=yamlrocks.OPT_ROUND_TRIP, schema=schema
        )


@pytest.mark.parametrize(
    ("source", "line"),
    [
        pytest.param("a: x\n---\na: 1\n", 3, id="second"),
        pytest.param("a: x\n---\na: y\n---\n[a]\n", 5, id="third"),
        pytest.param("a: x\n---\n---\na: 1\n", 4, id="behind-an-empty-one"),
        pytest.param("a: &v x\n---\nb: &v 1\na: *v\n", 4, id="own-anchors"),
    ],
)
def test_round_trip_schema_checks_every_document(source, line):
    """A round-trip document holds the whole stream, so the schema checks all of it."""
    schema = {"type": "object", "properties": {"a": {"type": "string"}}}

    with pytest.raises(yamlrocks.YAMLRocksSchemaError) as raised:
        yamlrocks.loads(source, option=yamlrocks.OPT_ROUND_TRIP, schema=schema)
    assert raised.value.line == line

    # A plain load returns the first document only, and checks that one.
    assert yamlrocks.loads(source, schema=schema) == {"a": "x"}


def test_round_trip_schema_passes_a_stream_that_fits_it():
    """Every document fits, empty ones included, and the stream stays as written."""
    schema = {"type": "object", "properties": {"a": {"type": "string"}}}
    source = "a: x\n---\n---\na: y\n...\n---\n"

    doc = yamlrocks.loads(source, option=yamlrocks.OPT_ROUND_TRIP, schema=schema)
    assert doc.to_yaml().decode() == source


def test_round_trip_schema_checks_every_document_of_a_file(tmp_path):
    """A file is checked the same way, and the error names it."""
    schema = {"type": "object", "properties": {"a": {"type": "string"}}}
    path = tmp_path / "stream.yaml"
    path.write_text("a: x\n---\na: 1\n", newline="\n")

    with pytest.raises(yamlrocks.YAMLRocksSchemaError) as raised:
        yamlrocks.load(path, option=yamlrocks.OPT_ROUND_TRIP, schema=schema)
    assert raised.value.line == 3
    assert raised.value.file == str(path)


# -- Malformed schemas -------------------------------------------------------


def _refusal(source, schema, **kwargs):
    """The message a malformed `schema` is refused with.

    `YAMLRocksSchemaError` is a `ValueError` too, but means the document
    failed, so the exact type counts.
    """
    with pytest.raises(ValueError, match=r"^schema ") as caught:
        yamlrocks.loads(source, schema=schema, **kwargs)
    assert caught.type is ValueError
    return str(caught.value)


@pytest.mark.parametrize(
    ("keyword", "value", "expected", "found"),
    [
        ("type", "integr", "one of array, ", "'integr'"),
        ("type", 5, "one of array, ", "the number 5"),
        ("type", ["string", "nul"], "one of array, ", "'nul'"),
        ("type", [None], "one of array, ", "null"),
        ("enum", "a", "a list of allowed values", "a string"),
        ("required", "admin", "a list of strings", "a string"),
        ("required", ["a", 1], "a list of strings", "the number 1 at index 1"),
        ("minimum", "1", "a number", "a string"),
        ("maximum", True, "a number", "a boolean"),
        ("maximum", float("nan"), "a number", "the number NaN"),
        ("exclusiveMinimum", True, "a number", "a boolean"),
        ("exclusiveMaximum", None, "a number", "null"),
        ("multipleOf", "2", "a number greater than 0", "a string"),
        ("multipleOf", 0, "a number greater than 0", "the number 0"),
        ("multipleOf", -2, "a number greater than 0", "the number -2"),
        ("minLength", "1", "a non-negative integer", "a string"),
        ("maxLength", 2.5, "a non-negative integer", "the number 2.5"),
        ("minItems", -1, "a non-negative integer", "the number -1"),
        ("maxItems", -(2**64), "a non-negative integer", "a number beyond 64 bits"),
        ("minProperties", True, "a non-negative integer", "a boolean"),
        ("maxProperties", [], "a non-negative integer", "a list"),
        ("uniqueItems", "true", "a boolean", "a string"),
        ("pattern", 5, "a string", "the number 5"),
        ("properties", ["a"], "a mapping of names to schemas", "a list"),
        (
            "properties",
            {8080: {}},
            "a mapping of names to schemas",
            "the number 8080 as a key, which must be a string",
        ),
        ("$defs", "a", "a mapping of names to schemas", "a string"),
        ("definitions", 1, "a mapping of names to schemas", "the number 1"),
        ("patternProperties", [], "a mapping of names to schemas", "a list"),
        (
            "dependencies",
            ["a"],
            "a mapping of names to schemas or lists of strings",
            "a list",
        ),
        (
            "dependencies",
            {"a": "b"},
            "a mapping of names to schemas or lists of strings",
            "a string for 'a'",
        ),
        (
            "dependencies",
            {"a": ["b", 2]},
            "a mapping of names to schemas or lists of strings",
            "the number 2 at index 1 for 'a'",
        ),
        ("allOf", {}, "a list of schemas", "a mapping"),
        ("anyOf", "x", "a list of schemas", "a string"),
        ("oneOf", True, "a list of schemas", "a boolean"),
        ("$ref", 5, "a string", "the number 5"),
    ],
)
def test_a_malformed_keyword_is_refused(keyword, value, expected, found):
    """A supported keyword of the wrong shape names itself, its place, and what it takes."""
    message = _refusal(b"x: 1\n", {"properties": {"port": {keyword: value}}})

    assert message.startswith(
        f"schema keyword '{keyword}' at #/properties/port must be {expected}"
    )
    assert message.endswith(f", found {found}")


def test_a_ref_to_something_that_is_no_schema_is_refused():
    """A `$ref` to a string in the schema would check nothing, so it is refused."""
    message = _refusal(b"1", {"$ref": "#/title", "title": "x"})
    assert message.endswith("found '#/title', which is a string")


def test_a_ref_is_followed_into_an_unsupported_keyword():
    """What a `$ref` points at is checked, also under a keyword that is ignored."""
    schema = {
        "properties": {"port": {"$ref": "#/components/port"}},
        "components": {"port": {"type": "integr"}},
    }
    message = _refusal(b"other: 1\n", schema)
    assert message.startswith("schema keyword 'type' at #/components/port must be ")


def test_references_to_overlapping_parts_find_a_mistake_once():
    """`$ref`s to every level of one nested schema still reach its deepest part."""
    depth = 900

    def schema_around(innermost):
        nested = innermost
        for _ in range(depth):
            nested = {"items": nested}

        # One reference to every level: each target holds all the levels below.
        pointers = ["#/components/nested" + "/items" * level for level in range(depth)]
        return {
            "components": {"nested": nested},
            "anyOf": [{"$ref": pointer} for pointer in pointers],
        }

    assert yamlrocks.loads(b"x: 1\n", schema=schema_around({})) == {"x": 1}

    message = _refusal(b"x: 1\n", schema_around({"type": "integr"}))
    assert message.startswith("schema keyword 'type' at #/components/nested/items")


def test_many_references_into_many_definitions_stay_quick():
    """Looking up every `$ref` of a schema with many definitions is not quadratic."""
    # A scan per reference takes seconds at this size, an index milliseconds.
    count = 60_000
    schema = {
        "$defs": {f"d{number}": {"type": "string"} for number in range(count)},
        "properties": {
            f"p{number}": {"$ref": f"#/$defs/d{number}"} for number in range(count)
        },
    }

    started = time.perf_counter()
    assert yamlrocks.loads(b"x: 1\n", schema=schema) == {"x": 1}
    assert time.perf_counter() - started < 2


@pytest.mark.parametrize(
    ("wrap", "path"),
    [
        (lambda schema: {"properties": {"a/b": schema}}, "#/properties/a~1b"),
        (
            lambda schema: {"patternProperties": {"^a": schema}},
            "#/patternProperties/^a",
        ),
        (lambda schema: {"additionalProperties": schema}, "#/additionalProperties"),
        (lambda schema: {"propertyNames": schema}, "#/propertyNames"),
        (lambda schema: {"dependencies": {"a": schema}}, "#/dependencies/a"),
        (lambda schema: {"items": schema}, "#/items"),
        (lambda schema: {"items": [{}, schema]}, "#/items/1"),
        (lambda schema: {"additionalItems": schema}, "#/additionalItems"),
        (lambda schema: {"contains": schema}, "#/contains"),
        (lambda schema: {"allOf": [schema]}, "#/allOf/0"),
        (lambda schema: {"anyOf": [schema]}, "#/anyOf/0"),
        (lambda schema: {"oneOf": [{}, schema]}, "#/oneOf/1"),
        (lambda schema: {"not": schema}, "#/not"),
        (lambda schema: {"$defs": {"a": schema}}, "#/$defs/a"),
        (lambda schema: {"definitions": {"a": schema}}, "#/definitions/a"),
        (lambda schema: {"$ref": "#", "$defs": {"a": schema}}, "#/$defs/a"),
    ],
)
def test_a_subschema_the_document_never_reaches_is_checked(wrap, path):
    """Every subschema is checked, also when nothing in the document leads to it."""
    message = _refusal(b"text", wrap({"type": "integr"}))
    assert message.startswith(f"schema keyword 'type' at {path} must be ")

    if "dependencies" not in path:
        message = _refusal(b"text", wrap(5))
        assert message == (
            f"schema at {path} must be a mapping or a boolean, found the number 5"
        )


@pytest.mark.parametrize(
    "schema",
    [
        {"type": ["array", "boolean", "integer", "null", "number", "object", "string"]},
        {"minimum": -1.5, "maximum": float("inf"), "exclusiveMinimum": -(2**70)},
        {"minLength": 0, "maxLength": 2.0, "maxItems": 2**64, "multipleOf": 0.1},
        {"items": [True, {}], "additionalItems": False},
        {"items": False, "contains": True, "not": False, "uniqueItems": False},
        {"additionalProperties": True, "propertyNames": True},
        {"dependencies": {"a": [], "b": {"required": ["c"]}, "c": True}},
        {"required": ("a",), "enum": [], "const": None},
        {"properties": {"type": {"const": 1}, "required": True, "$ref": {}}},
        {"$defs": {"a": {"$ref": "#/$defs/a"}}, "definitions": {}},
    ],
)
def test_a_well_formed_schema_is_accepted(schema):
    """Every shape draft-07 gives a supported keyword passes the check."""
    # A `$ref` to a schema that rejects everything means no document has to
    # pass: a refused schema would raise a plain ValueError instead.
    schema = {"$ref": "#/$defs/never", "definitions": {"case": schema}}
    schema["$defs"] = {"never": False, "a": True}
    with pytest.raises(yamlrocks.YAMLRocksSchemaError, match="schema is false"):
        yamlrocks.loads(b"x", schema=schema)


def test_unsupported_keywords_take_any_value():
    """A keyword the validator does not know stays ignored, whatever is in it."""
    schema = {
        "$schema": 1,
        "$id": [],
        "title": None,
        "description": {"type": "integr"},
        "default": {"required": "a"},
        "examples": "x",
        "format": 5,
        "if": {"type": 5},
        "then": 5,
        "else": [],
        "custom": {"properties": []},
        5: "x",
    }
    assert yamlrocks.loads(b"x: 1\n", schema=schema) == {"x": 1}


def test_a_count_beyond_64_bits_is_enforced():
    """A huge count is a valid bound: no list is that long."""
    assert yamlrocks.loads(b"[1]", schema={"maxItems": 2**64}) == [1]
    with pytest.raises(yamlrocks.YAMLRocksSchemaError, match="minItems"):
        yamlrocks.loads(b"[1]", schema={"minItems": 2**64})


@LOADS_THAT_VALIDATE
@pytest.mark.parametrize(
    "source",
    ["a: 1\n", "", "# note\n", "---\n---\na: 1\n", "a: [\n"],
    ids=["content", "empty", "comment", "empty-first", "invalid"],
)
def test_a_malformed_schema_is_refused_on_every_load(source, option, tmp_path):
    """The schema is checked before the document, so what that holds does not matter."""
    kwargs = _validating(option, tmp_path)
    assert "'required'" in _refusal(source, {"required": "a"}, **kwargs)


def test_load_refuses_a_malformed_schema(tmp_path):
    """`load` checks the schema as `loads` does."""
    path = tmp_path / "config.yaml"
    path.write_text("a: 1\n")

    with pytest.raises(ValueError, match="'required'") as caught:
        yamlrocks.load(path, schema={"required": "a"})
    assert caught.type is ValueError


def test_schema_auto_refuses_a_malformed_schema():
    """A schema from the resolver is checked as one passed directly."""
    data = DIRECTIVE + b"port: 1\n"
    message = _refusal(
        data, "auto", schema_resolver=lambda ref: {"properties": {"port": 5}}
    )
    assert "#/properties/port" in message

    with pytest.raises(TypeError, match="found a list"):
        yamlrocks.loads(data, schema="auto", schema_resolver=lambda ref: [])


def test_a_deeply_nested_schema_is_checked_on_a_small_stack():
    """A schema nested close to the depth limit is checked without overflowing."""
    schema = {"type": "integr"}
    for _ in range(900):
        schema = {"not": schema}

    messages = []
    previous = threading.stack_size(256 * 1024)
    try:
        thread = threading.Thread(
            target=lambda: messages.append(_refusal(b"x", schema))
        )
        thread.start()
        thread.join()
    finally:
        threading.stack_size(previous)

    assert len(messages) == 1
    assert "'type' at #/not/not" in messages[0]
