"""`fraiseql.from_where` (#1744): a parameter of the function a query reads, filled from `where`."""

import re
from datetime import date
from typing import Annotated

import pytest

import fraiseql
from fraiseql.registry import SchemaRegistry


@pytest.fixture(autouse=True)
def _clear_registry() -> None:
    SchemaRegistry.clear()


def _events_query() -> dict:
    @fraiseql.type
    class Event:
        date: date
        amount: int

    @fraiseql.query(sql_source="fn_events", sql_source_kind="function", auto_params=True)
    def events(
        grain: str | None = None,
        date_from: Annotated[date | None, fraiseql.from_where("date.gte")] = None,
        date_to: Annotated[date | None, fraiseql.from_where("date.lte")] = None,
    ) -> list[Event]: ...

    schema = SchemaRegistry.get_schema()
    return next(q for q in schema["queries"] if q["name"] == "events")


def test_an_annotated_argument_exports_its_operand() -> None:
    arguments = {a["name"]: a for a in _events_query()["arguments"]}
    assert arguments["dateFrom"]["from_where"] == "date.gte"
    assert arguments["dateTo"]["from_where"] == "date.lte"
    assert arguments["dateFrom"]["type"] == "Date"
    assert arguments["dateFrom"]["nullable"] is True
    assert "from_where" not in arguments["grain"]


def test_the_arguments_keep_their_order() -> None:
    names = [a["name"] for a in _events_query()["arguments"]]
    assert names == ["grain", "dateFrom", "dateTo"]


def test_the_operands_field_takes_the_fields_exported_spelling() -> None:
    @fraiseql.type
    class Booking:
        starts_on: date

    @fraiseql.query(sql_source="fn_bookings", sql_source_kind="function", auto_params=True)
    def bookings(
        starts_from: Annotated[date | None, fraiseql.from_where("starts_on.gte")] = None,
    ) -> list[Booking]: ...

    schema = SchemaRegistry.get_schema()
    booking = next(t for t in schema["types"] if t["name"] == "Booking")
    query = next(q for q in schema["queries"] if q["name"] == "bookings")
    assert [f["name"] for f in booking["fields"]] == ["startsOn"]
    assert query["arguments"][0]["from_where"] == "startsOn.gte"


@pytest.mark.parametrize("operand", ["date", "date.between", ".gte", "date.in", ""])
def test_a_malformed_operand_is_refused_where_it_is_written(operand: str) -> None:
    with pytest.raises(ValueError, match=re.escape("<field>.<op>")):
        fraiseql.from_where(operand)
