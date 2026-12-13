"""Tests for the environment variables a function declares, and request-served mutations."""

import pytest

import fraiseql
from fraiseql.registry import SchemaRegistry


@pytest.fixture(autouse=True)
def _clear_registry():
    SchemaRegistry.clear()
    yield
    SchemaRegistry.clear()


def test_a_function_carries_the_variables_it_declares():
    @fraiseql.function(trigger="cron:0 3 * * *", env=["STRIPE_KEY", "REGION"])
    def nightly_invoices() -> None:
        pass

    assert SchemaRegistry.get_schema()["functions"][0]["env"] == ["STRIPE_KEY", "REGION"]


def test_a_function_without_env_omits_the_key():
    @fraiseql.function(trigger="cron:0 3 * * *")
    def nightly_invoices() -> None:
        pass

    assert "env" not in SchemaRegistry.get_schema()["functions"][0]


def test_a_bare_string_env_is_refused_rather_than_read_as_its_letters():
    with pytest.raises(TypeError, match="env must be a list of environment variable names"):

        @fraiseql.function(trigger="cron:0 3 * * *", env="STRIPE_KEY")  # type: ignore[arg-type]
        def nightly_invoices() -> None:
            pass


def test_a_mutation_answered_by_a_request_mutation_function():
    @fraiseql.type
    class Order:
        id: str
        label: str

    @fraiseql.function(trigger="request:mutation", env=["TAX_REGION"])
    def place() -> None:
        pass

    @fraiseql.mutation(function="place")
    def place_order(label: str) -> Order:
        pass

    schema = SchemaRegistry.get_schema()
    assert schema["functions"] == [
        {"name": "place", "trigger": "request:mutation", "runtime": "Deno", "env": ["TAX_REGION"]}
    ]
    mutation = next(m for m in schema["mutations"] if m["name"] == "placeOrder")
    assert mutation["function"] == "place"
    assert "sql_source" not in mutation
