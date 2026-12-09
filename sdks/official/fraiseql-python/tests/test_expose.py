"""`expose=` on a query or a mutation: who may call it, written as the compiler reads it."""

import pytest

import fraiseql
from fraiseql.registry import SchemaRegistry


@pytest.fixture(autouse=True)
def clear_registry() -> None:
    SchemaRegistry.clear()


@fraiseql.type
class Invoice:
    id: int


def test_a_function_only_query_and_mutation_carry_expose() -> None:
    @fraiseql.type
    class Due:
        id: int

    @fraiseql.query(sql_source="v_due", expose="functions")
    def due_invoices() -> list[Due]:
        pass

    @fraiseql.mutation(sql_source="fn_settle", operation="update", expose="functions")
    def settle_due() -> Due:
        pass

    schema = SchemaRegistry.get_schema()
    assert schema["queries"][0]["expose"] == "functions"
    assert schema["mutations"][0]["expose"] == "functions"


def test_an_operation_without_expose_writes_no_key() -> None:
    @fraiseql.type
    class Open:
        id: int

    @fraiseql.query(sql_source="v_open")
    def open_items() -> list[Open]:
        pass

    assert "expose" not in SchemaRegistry.get_schema()["queries"][0]


@pytest.mark.parametrize("decorator", ["query", "mutation"])
def test_an_unknown_audience_is_refused_naming_the_operation(decorator: str) -> None:
    @fraiseql.type
    class Odd:
        id: int

    options = {"sql_source": "v_odd", "expose": "internal"}
    if decorator == "mutation":
        options["operation"] = "update"
    with pytest.raises(ValueError, match=r"odd_items.*expose=.*'internal'"):

        @getattr(fraiseql, decorator)(**options)
        def odd_items() -> Odd:
            pass


def test_expose_on_a_subscription_is_refused() -> None:
    """A subscription is a client stream; no function consumes one."""

    @fraiseql.type
    class Tick:
        id: int

    with pytest.raises(TypeError, match="expose"):

        @fraiseql.subscription(entity_type="Tick", expose="functions")  # type: ignore[call-overload]
        def ticks() -> Tick:
            pass
