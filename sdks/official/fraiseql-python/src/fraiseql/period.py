"""`fraiseql.Period`: a period a type's rows carry, whose flags are computed when a row is
read, against today in the row's own time zone."""

from __future__ import annotations

from typing import Any

_FLAG_KINDS = ("current", "past", "future")


def _key(argument: str, value: object, *, required: bool) -> str | None:
    """`value` as a field name, refused here unless it is a non-empty string."""
    if value is None and not required:
        return None
    if not isinstance(value, str) or not value:
        msg = f"fraiseql.Period: `{argument}` names a field of the type, as a non-empty string"
        raise TypeError(msg)
    return value


class Period:
    """A period of a type: a start date, an end date (or none) and the row's time zone.

    Declared as a class attribute of a ``@fraiseql.type``; the attribute's name is the
    period's name. Each argument names a field of the type, as written in the class. The
    compiler adds three ``Boolean!`` fields, ``isCurrent``, ``isPast`` and ``isFuture``
    (renamed with ``flags``), and the server computes them when a row is read, with today
    the date of the read's ``now()`` in the row's zone, inclusive at both ends:

    - current: ``start <= today`` and (no end, or ``end >= today``), and ``exclude_when``
      is not true;
    - past: ``end < today``;
    - future: ``start > today``.

    ``exclude_when`` affects the current flag only. A row with no zone is read in
    ``[periods] default_zone``, which ``fraiseql.toml`` must declare.

        >>> @fraiseql.type(sql_source="tv_booking")
        ... class Booking:
        ...     id: ID
        ...     start_date: datetime.date
        ...     end_date: datetime.date | None
        ...     time_zone: str | None
        ...     stay = fraiseql.Period(start="start_date", end="end_date", zone="time_zone")

    Args:
        start: The ``date`` field the period starts on.
        end: The ``date`` field it ends on; ``None``, it never ends.
        zone: The ``str`` field naming the row's time zone (``"Europe/Paris"``); ``None``,
            every row is read in the project's default zone.
        exclude_when: A ``bool`` field that, when true, makes a current period not current.
        flags: The names of the current, past and future flags, in that order.
    """

    __slots__ = ("end", "exclude_when", "flags", "start", "zone")

    def __init__(
        self,
        *,
        start: str,
        end: str | None = None,
        zone: str | None = None,
        exclude_when: str | None = None,
        flags: tuple[str, str, str] | None = None,
    ) -> None:
        self.start = _key("start", start, required=True)
        self.end = _key("end", end, required=False)
        self.zone = _key("zone", zone, required=False)
        self.exclude_when = _key("exclude_when", exclude_when, required=False)
        if flags is not None and (
            not isinstance(flags, tuple)
            or len(flags) != len(_FLAG_KINDS)
            or not all(isinstance(name, str) and name for name in flags)
        ):
            msg = (
                "fraiseql.Period: `flags` names the current, past and future flags, as a "
                "tuple of three non-empty strings"
            )
            raise TypeError(msg)
        self.flags = flags

    def to_dict(self, name: str, recase: Any) -> dict[str, Any]:
        """The period as the authored schema carries it, its field names passed through
        ``recase`` as the type's own fields are."""
        period: dict[str, Any] = {"name": name, "start": recase(self.start)}
        for key in ("end", "zone", "exclude_when"):
            value = getattr(self, key)
            if value is not None:
                period[key] = recase(value)
        if self.flags is not None:
            period["flags"] = {
                kind: recase(flag) for kind, flag in zip(_FLAG_KINDS, self.flags, strict=True)
            }
        return period
