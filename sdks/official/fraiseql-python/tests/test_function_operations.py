"""Tests for the ``operations`` a function declares it calls."""

import pytest

import fraiseql
from fraiseql.registry import SchemaRegistry


@pytest.fixture(autouse=True)
def _clear_registry():
    SchemaRegistry.clear()
    yield
    SchemaRegistry.clear()


def test_a_function_carries_the_operations_it_declares():
    @fraiseql.function(trigger="cron:0 3 * * *", operations=["invoicesDue", "enqueueDueInvoices"])
    def nightly_invoices() -> None:
        pass

    function = SchemaRegistry.get_schema()["functions"][0]
    assert function["operations"] == ["invoicesDue", "enqueueDueInvoices"]


def test_an_empty_list_is_written_because_it_means_no_operation():
    @fraiseql.function(trigger="cron:0 3 * * *", operations=[])
    def nightly_invoices() -> None:
        pass

    assert SchemaRegistry.get_schema()["functions"][0]["operations"] == []


def test_a_function_without_operations_omits_the_key():
    @fraiseql.function(trigger="cron:0 3 * * *")
    def nightly_invoices() -> None:
        pass

    assert "operations" not in SchemaRegistry.get_schema()["functions"][0]


def test_a_bare_string_is_refused_rather_than_read_as_its_letters():
    with pytest.raises(TypeError, match="operations must be a list of operation names"):

        @fraiseql.function(trigger="cron:0 3 * * *", operations="invoicesDue")  # type: ignore[arg-type]
        def nightly_invoices() -> None:
            pass


def test_a_name_that_is_not_a_string_is_refused():
    with pytest.raises(TypeError, match="operations must be a list of operation names"):

        @fraiseql.function(trigger="cron:0 3 * * *", operations=["invoicesDue", 3])  # type: ignore[list-item]
        def nightly_invoices() -> None:
            pass
