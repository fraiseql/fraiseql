"""Rules an input field declares: `fraiseql.field(rules=[...])`.

The server holds every value written at an input field to the rules it declares. The SDK's
part is to carry each rule in the compiled spelling, only on an input field; whether a rule
applies to the field's type is checked once, by the compiler.
"""

from typing import Annotated

import pytest

import fraiseql
from fraiseql import rule
from fraiseql.registry import SchemaRegistry
from fraiseql.schema import get_schema_dict


@pytest.fixture(autouse=True)
def clear_registry():
    SchemaRegistry.clear()
    yield
    SchemaRegistry.clear()


def _input_fields(name: str) -> dict[str, dict]:
    inputs = {t["name"]: t for t in get_schema_dict()["input_types"]}
    return {f["name"]: f for f in inputs[name]["fields"]}


def test_each_rule_is_exported_in_the_compiled_spelling():
    @fraiseql.input
    class CreateContactInput:
        email: Annotated[str, fraiseql.field(rules=[rule.email()])]
        phone: Annotated[str, fraiseql.field(rules=[rule.phone()])]
        code: Annotated[str, fraiseql.field(rules=[rule.pattern("[a-z]+", message="lower")])]
        name: Annotated[str, fraiseql.field(rules=[rule.length(min=1, max=255)])]
        age: Annotated[int, fraiseql.field(rules=[rule.range(min=0)])]
        tier: Annotated[str, fraiseql.field(rules=[rule.one_of_values(["gold", "silver"])])]
        card: Annotated[str, fraiseql.field(rules=[rule.luhn()])]
        iban: Annotated[str, fraiseql.field(rules=[rule.mod97()])]
        handle: Annotated[
            str, fraiseql.field(rules=[rule.all_of(rule.length(max=8), rule.pattern("[a-z]+"))])
        ]
        reach: Annotated[str, fraiseql.field(rules=[rule.any_of(rule.email(), rule.phone())])]
        plain: str

    fields = _input_fields("CreateContactInput")
    expected = {
        "email": [{"type": "email"}],
        "phone": [{"type": "phone"}],
        "code": [{"type": "pattern", "value": {"pattern": "[a-z]+", "message": "lower"}}],
        "name": [{"type": "length", "value": {"min": 1, "max": 255}}],
        "age": [{"type": "range", "value": {"min": 0, "max": None}}],
        "tier": [{"type": "enum", "value": {"values": ["gold", "silver"]}}],
        "card": [{"type": "checksum", "value": {"algorithm": "luhn"}}],
        "iban": [{"type": "checksum", "value": {"algorithm": "mod97"}}],
        "handle": [
            {
                "type": "all",
                "value": [
                    {"type": "length", "value": {"min": None, "max": 8}},
                    {"type": "pattern", "value": {"pattern": "[a-z]+", "message": None}},
                ],
            }
        ],
        "reach": [{"type": "any", "value": [{"type": "email"}, {"type": "phone"}]}],
    }
    for name, rules in expected.items():
        assert fields[name].get("validation_rules") == rules, name
    assert "validation_rules" not in fields["plain"]


def test_rules_keep_their_declared_order():
    @fraiseql.input
    class SignupInput:
        email: Annotated[str, fraiseql.field(rules=[rule.length(max=3), rule.email()])]

    kinds = [r["type"] for r in _input_fields("SignupInput")["email"]["validation_rules"]]
    assert kinds == ["length", "email"]


@pytest.mark.parametrize(
    ("decorator", "options"),
    [
        ("type", {"sql_source": "v_contact"}),
        ("type", {"sql_source": "v_contact", "crud": True}),
        ("interface", None),
        ("error", None),
    ],
)
def test_an_output_field_cannot_declare_rules(decorator, options):
    def declare():
        class Contact:
            id: int
            email: Annotated[str, fraiseql.field(rules=[rule.email()])]

        return Contact

    apply = getattr(fraiseql, decorator)
    if options is not None:
        apply = apply(**options)
    with pytest.raises(TypeError, match=r"Contact\.email.*rules.*input.*#3339"):
        apply(declare())


def test_a_rule_is_built_by_the_rule_helpers_only():
    with pytest.raises(TypeError, match=r"fraiseql\.rule"):
        fraiseql.field(rules=[{"type": "email"}])


def test_a_composite_needs_a_rule():
    with pytest.raises(ValueError, match="at least one rule"):
        rule.all_of()
    with pytest.raises(ValueError, match="at least one rule"):
        rule.any_of()


def test_a_length_or_range_needs_a_bound():
    with pytest.raises(ValueError, match="min or max"):
        rule.length()
    with pytest.raises(ValueError, match="min or max"):
        rule.range()
