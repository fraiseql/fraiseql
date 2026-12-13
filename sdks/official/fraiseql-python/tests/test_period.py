"""`fraiseql.Period`: a type's period, whose flags the compiler adds and the server computes
when a row is read, against today in the row's time zone."""

import datetime

import pytest

import fraiseql
from fraiseql.registry import SchemaRegistry
from fraiseql.scalars import ID


@pytest.fixture(autouse=True)
def clear_registry():
    """Clear the registry around each test."""
    SchemaRegistry.clear()
    yield
    SchemaRegistry.clear()


def _type(name: str) -> dict:
    return next(t for t in SchemaRegistry.get_schema()["types"] if t["name"] == name)


def test_a_period_is_emitted_by_its_attribute_name_with_its_keys_recased():
    @fraiseql.type(sql_source="tv_booking")
    class Booking:
        id: ID
        start_date: datetime.date
        end_date: datetime.date | None
        time_zone: str | None
        cancelled: bool | None
        stay = fraiseql.Period(
            start="start_date", end="end_date", zone="time_zone", exclude_when="cancelled"
        )

    booking = _type("Booking")
    assert booking["periods"] == [
        {
            "name": "stay",
            "start": "startDate",
            "end": "endDate",
            "zone": "timeZone",
            "exclude_when": "cancelled",
        }
    ]
    # The period is not a field: the compiler adds its flags.
    assert [f["name"] for f in booking["fields"]] == [
        "id",
        "startDate",
        "endDate",
        "timeZone",
        "cancelled",
    ]


def test_a_period_needs_only_its_start_and_may_name_its_flags():
    @fraiseql.type(sql_source="tv_offer")
    class Offer:
        id: ID
        opens_on: datetime.date
        window = fraiseql.Period(start="opens_on", flags=("is_open", "has_closed", "is_upcoming"))

    assert _type("Offer")["periods"] == [
        {
            "name": "window",
            "start": "opensOn",
            "flags": {"current": "isOpen", "past": "hasClosed", "future": "isUpcoming"},
        }
    ]


def test_a_type_without_a_period_emits_no_periods_key():
    @fraiseql.type(sql_source="tv_plain")
    class Plain:
        id: ID

    assert "periods" not in _type("Plain")


@pytest.mark.parametrize(
    ("kwargs", "word"),
    [
        ({"start": ""}, "start"),
        ({"start": 3}, "start"),
        ({"start": "s", "end": 4}, "end"),
        ({"start": "s", "zone": ["tz"]}, "zone"),
        ({"start": "s", "exclude_when": True}, "exclude_when"),
        ({"start": "s", "flags": ("a", "b")}, "flags"),
        ({"start": "s", "flags": "abc"}, "flags"),
    ],
)
def test_a_malformed_period_is_refused_where_it_is_written(kwargs, word):
    with pytest.raises((TypeError, ValueError), match=word):
        fraiseql.Period(**kwargs)


def test_an_input_object_takes_no_period():
    with pytest.raises(TypeError, match=r"BookingInput\.stay"):

        @fraiseql.input
        class BookingInput:
            start_date: datetime.date
            stay = fraiseql.Period(start="start_date")
