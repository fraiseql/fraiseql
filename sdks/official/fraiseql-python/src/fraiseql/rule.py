"""Rules an input field holds every written value to, for ``fraiseql.field(rules=[...])``.

Each builder returns a :class:`Rule`, exported in the compiled schema's spelling. The server
refuses a value that breaks a rule before the mutation's SQL function runs, naming the
field and the rule, never the value; introspection publishes the rules a field declares.

Which field types a rule applies to is checked once, by the compiler: ``pattern``,
``length``, ``one_of_values``, ``luhn``, ``mod97``, ``email`` and ``phone`` apply to
``String`` and ``ID`` fields; ``range`` to ``Int`` and ``Float`` fields. On a list field
each item is held to the rules.

Examples:
    >>> from typing import Annotated
    >>> import fraiseql
    >>> from fraiseql import rule

    >>> @fraiseql.input
    ... class CreateUserInput:
    ...     email: Annotated[str, fraiseql.field(rules=[rule.email(), rule.length(max=255)])]
    ...     age: Annotated[int, fraiseql.field(rules=[rule.range(min=0, max=150)])]
"""

from dataclasses import dataclass
from typing import Any

__all__ = [
    "Rule",
    "all_of",
    "any_of",
    "email",
    "length",
    "luhn",
    "mod97",
    "one_of_values",
    "pattern",
    "phone",
    "range",
]


@dataclass(frozen=True)
class Rule:
    """One rule, as a ``fraiseql.rule`` builder made it.

    A leaf rule carries its parameters in ``params``; ``all_of`` and ``any_of`` carry the
    rules they combine in ``rules``.
    """

    kind: str
    params: tuple[tuple[str, Any], ...] = ()
    rules: tuple[Rule, ...] = ()

    def to_dict(self) -> dict[str, Any]:
        """The rule in the compiled schema's spelling: ``{"type": ..., "value": ...}``."""
        if self.rules:
            return {"type": self.kind, "value": [inner.to_dict() for inner in self.rules]}
        if self.params:
            value = {key: list(v) if isinstance(v, tuple) else v for key, v in self.params}
            return {"type": self.kind, "value": value}
        return {"type": self.kind}


def email() -> Rule:
    """The value is an email address."""
    return Rule("email")


def phone() -> Rule:
    """The value is an E.164 phone number: ``+``, then 2 to 15 digits, the first not 0."""
    return Rule("phone")


def pattern(regex: str, *, message: str | None = None) -> Rule:
    """The whole value matches ``regex``, as if written ``^(?:regex)$``.

    ``message`` is the reason a refused value is given.
    """
    if not isinstance(regex, str) or not regex:
        msg = "rule.pattern(regex): regex must be a non-empty string"
        raise TypeError(msg)
    return Rule("pattern", params=(("pattern", regex), ("message", message)))


def _bounds(name: str, low: int | None, high: int | None) -> tuple[tuple[str, int | None], ...]:
    if low is None and high is None:
        msg = f"rule.{name}() needs min or max"
        raise ValueError(msg)
    for bound in (low, high):
        if bound is not None and (isinstance(bound, bool) or not isinstance(bound, int)):
            msg = f"rule.{name}(min=..., max=...): a bound is an int, got {bound!r}"
            raise TypeError(msg)
    if low is not None and high is not None and low > high:
        msg = f"rule.{name}(min={low}, max={high}): min exceeds max"
        raise ValueError(msg)
    return (("min", low), ("max", high))


def length(*, min: int | None = None, max: int | None = None) -> Rule:
    """The value has between ``min`` and ``max`` characters, inclusive."""
    return Rule("length", params=_bounds("length", min, max))


def range(*, min: int | None = None, max: int | None = None) -> Rule:
    """The number lies between ``min`` and ``max``, inclusive."""
    return Rule("range", params=_bounds("range", min, max))


def one_of_values(values: list[str]) -> Rule:
    """The value is one of ``values``."""
    if not values or not all(isinstance(v, str) for v in values):
        msg = "rule.one_of_values(values): values must be a non-empty list of strings"
        raise ValueError(msg)
    return Rule("enum", params=(("values", tuple(values)),))


def luhn() -> Rule:
    """The value passes the Luhn checksum, as a payment card number does."""
    return Rule("checksum", params=(("algorithm", "luhn"),))


def mod97() -> Rule:
    """The value passes the ISO 7064 MOD 97-10 checksum, as an IBAN does."""
    return Rule("checksum", params=(("algorithm", "mod97"),))


def _combined(name: str, rules: tuple[Rule, ...]) -> tuple[Rule, ...]:
    if not rules:
        msg = f"rule.{name}() needs at least one rule"
        raise ValueError(msg)
    for inner in rules:
        if not isinstance(inner, Rule):
            msg = f"rule.{name}(...) takes rules built by fraiseql.rule, got {inner!r}"
            raise TypeError(msg)
    return rules


def all_of(*rules: Rule) -> Rule:
    """The value keeps every one of ``rules``."""
    return Rule("all", rules=_combined("all_of", rules))


def any_of(*rules: Rule) -> Rule:
    """The value keeps at least one of ``rules``."""
    return Rule("any", rules=_combined("any_of", rules))
