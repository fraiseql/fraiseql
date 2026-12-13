"""Type mapping and introspection for GraphQL schema generation."""

from __future__ import annotations

__all__ = [
    "LOCALIZED",
    "Localized",
    "extract_field_config",
    "extract_field_info",
    "extract_function_signature",
    "python_type_to_graphql",
]

import datetime as _dt
import functools
import inspect
import sys
import typing
from typing import TYPE_CHECKING, Annotated, Any, TypeVar, Union, get_args, get_origin

if TYPE_CHECKING:
    from fraiseql.decorators import FieldConfig

_NULLABLE_UNION_ARG_COUNT = 2

_T = TypeVar("_T")


class _LocalizedMarker:
    """The `Annotated` metadata `Localized[...]` carries."""

    def __repr__(self) -> str:
        return "LOCALIZED"


LOCALIZED = _LocalizedMarker()

Localized = Annotated[_T, LOCALIZED]
"""A localized string (#1513): stored as a map of locale to label, returned to each client
as the label of its request locale.

    >>> @fraiseql.type(sql_source="tv_product")
    ... class Product:
    ...     name: fraiseql.Localized[str]
    ...     description: fraiseql.Localized[str] | None

The field is a GraphQL ``String``; the project's ``fraiseql.toml`` must declare
``[locale]``. On a mutation argument or input field, the value is written as a label for the
request locale, a list of translations, or a map, and the SQL function receives the map.
Only ``str`` can be localized.
"""


def localized_base(py_type: Any) -> Any | None:
    """The type ``Localized[...]`` wraps in ``py_type`` (through ``| None``), or ``None``
    when ``py_type`` is not localized."""
    origin = get_origin(py_type)
    is_union = origin is Union or (hasattr(origin, "__name__") and origin.__name__ == "UnionType")
    if is_union:
        for member in get_args(py_type):
            if member is not type(None):
                found = localized_base(member)
                if found is not None:
                    return found
        return None
    if origin is Annotated:
        args = get_args(py_type)
        if any(meta is LOCALIZED for meta in args[1:]):
            return args[0]
        # `Annotated[Localized[str] | None, field(...)]`: the marker is inside.
        return localized_base(args[0])
    return None


#: The comparisons a parameter can be filled from (#1744).
_WHERE_OPERATORS = ("eq", "gt", "gte", "lt", "lte")


class FromWhere:
    """The ``Annotated`` metadata :func:`from_where` returns."""

    __slots__ = ("operand",)

    def __init__(self, operand: str) -> None:
        field, dot, op = operand.partition(".")
        if not dot or not field or op not in _WHERE_OPERATORS:
            msg = (
                f"from_where({operand!r}): write '<field>.<op>', a top-level field of the "
                f"query's return type and one of {', '.join(_WHERE_OPERATORS)}"
            )
            raise ValueError(msg)
        self.operand = operand

    def __repr__(self) -> str:
        return f"from_where({self.operand!r})"


def from_where(operand: str) -> FromWhere:
    """Fill a parameter of the function a query reads from the request's ``where`` (#1744).

    On a query read from a function (``sql_source_kind="function"``), an argument annotated
    with it is a parameter of the function filled from that operand of the request's
    ``where``, and not a GraphQL argument: a client sets it through ``where``, which still
    filters the rows the function returns.

        >>> @fraiseql.query(sql_source="fn_events", sql_source_kind="function", auto_params=True)
        ... def events(
        ...     grain: str | None = None,
        ...     date_from: Annotated[date | None, fraiseql.from_where("date.gte")] = None,
        ...     date_to: Annotated[date | None, fraiseql.from_where("date.lte")] = None,
        ... ) -> list[Event]: ...

    ``operand`` is ``"<field>.<op>"``, ``op`` one of ``eq``, ``gt``, ``gte``, ``lt``,
    ``lte``. The compiler checks the field and its type.
    """
    return FromWhere(operand)


def _from_where_operand(py_type: Any) -> str | None:
    """The operand ``py_type``'s ``Annotated`` metadata fills its parameter from, if any."""
    if get_origin(py_type) is not Annotated:
        return None
    found = [meta.operand for meta in get_args(py_type)[1:] if isinstance(meta, FromWhere)]
    return found[0] if found else None


def _localized_flag(name: str, py_type: Any) -> bool:
    """Whether ``py_type`` is ``Localized[str]``; refuses ``Localized`` of anything else at
    the author's line rather than at compile."""
    base = localized_base(py_type)
    if base is None:
        return False
    if base is not str:
        raise TypeError(
            f"{name}: Localized[{getattr(base, '__name__', base)}] is not supported; only "
            "Localized[str] can be localized (a localized field is a String stored as a "
            "locale map)"
        )
    return True


#: The stdlib date and time types, as the engine's scalar names (#1530). Matched by identity:
#: ``datetime.datetime`` is a subclass of ``datetime.date``, and a user's own subclass is not a
#: stdlib date. They used to export as their class names (``"date"``), which the compiler did
#: not know.
_STDLIB_SCALARS: tuple[tuple[type, str], ...] = (
    (_dt.datetime, "DateTime"),
    (_dt.date, "Date"),
    (_dt.time, "Time"),
)


@functools.cache
def _engine_scalar_names() -> frozenset[str]:
    """The names of ``fraiseql.scalars``' own NewTypes: every one is a scalar the engine knows."""
    from fraiseql import scalars  # noqa: PLC0415 — scalars imports nothing from here

    return frozenset(
        value.__name__ for value in vars(scalars).values() if hasattr(value, "__supertype__")
    )


def _scalar_name(py_type: Any) -> str | None:
    """The scalar a NewType or a stdlib date type names, or ``None`` for anything else.

    A NewType (``ID``, ``DateTime``, ``Email``, a custom ``NewType("Shade", str)``) is a
    callable with ``__name__`` and ``__supertype__``, and its ``__name__`` is the GraphQL type
    name. One the engine does not know is declared as a custom scalar (#1530): the compiler
    refuses a field type declared nowhere.
    """
    if callable(py_type) and hasattr(py_type, "__supertype__"):
        type_name = getattr(py_type, "__name__", None)
        if type_name:
            if type_name not in _engine_scalar_names():
                from fraiseql.registry import SchemaRegistry  # noqa: PLC0415 — circular

                SchemaRegistry.declare_newtype_scalar(type_name)
            return type_name
    for stdlib_type, name in _STDLIB_SCALARS:
        if py_type is stdlib_type:
            return name
    return None


def python_type_to_graphql(py_type: Any) -> tuple[str, bool]:  # noqa: PLR0911 — each return handles a distinct type branch
    """Convert Python type hint to GraphQL type string.

    Args:
        py_type: Python type annotation (int, str, list[User], ID, DateTime, etc.)

    Returns:
        Tuple of (graphql_type, is_nullable)

    Examples:
        >>> python_type_to_graphql(int)
        ('Int', False)
        >>> python_type_to_graphql(str | None)
        ('String', True)
        >>> python_type_to_graphql(list[int])
        ('[Int!]', False)
        >>> python_type_to_graphql(list[float | None])
        ('[Float]', False)
        >>> from fraiseql.scalars import ID, DateTime
        >>> python_type_to_graphql(ID)
        ('ID', False)
        >>> python_type_to_graphql(DateTime)
        ('DateTime', False)
    """
    # Handle string forward references (e.g., "Order" from list["Order"])
    if isinstance(py_type, str):
        return (py_type, False)

    origin = get_origin(py_type)
    args = get_args(py_type)

    # Handle Annotated types - extract the base type
    if origin is Annotated:
        # First arg is the actual type, rest are metadata
        base_type = args[0]
        return python_type_to_graphql(base_type)

    # Handle Union types (including | None for nullable)
    # This handles both typing.Union and the | operator (UnionType in Python 3.10+)
    is_union = origin is Union or (hasattr(origin, "__name__") and origin.__name__ == "UnionType")
    if is_union:
        # Check if it's a nullable type (T | None)
        if len(args) == _NULLABLE_UNION_ARG_COUNT and type(None) in args:
            # Get the non-None type
            non_none_type = args[0] if args[1] is type(None) else args[1]
            base_type, _ = python_type_to_graphql(non_none_type)
            return (base_type, True)
        # Other unions not supported in GraphQL
        raise ValueError(f"Union types other than | None are not supported: {py_type}")

    # Handle list types
    if origin is list:
        if not args:
            raise ValueError("List type must have element type: list[T]")
        element_type, element_nullable = python_type_to_graphql(args[0])
        if element_nullable:
            return (f"[{element_type}]", False)
        return (f"[{element_type}!]", False)

    scalar_name = _scalar_name(py_type)
    if scalar_name is not None:
        return (scalar_name, False)

    # Handle basic Python types
    type_map = {
        int: "Int",
        float: "Float",
        str: "String",
        bool: "Boolean",
    }

    if py_type in type_map:
        return (type_map[py_type], False)

    # Custom types (classes decorated with @fraiseql.type)
    if isinstance(py_type, type):
        return (py_type.__name__, False)

    raise ValueError(f"Unsupported type: {py_type}")


def extract_field_config(field_type: Any) -> FieldConfig | None:
    """Extract FieldConfig from an Annotated type hint.

    Args:
        field_type: Python type annotation, possibly Annotated[T, FieldConfig(...)]

    Returns:
        FieldConfig if found in annotations, None otherwise
    """
    from fraiseql.decorators import FieldConfig  # noqa: PLC0415, I001 — circular import; deferred to runtime

    origin = get_origin(field_type)
    if origin is not Annotated:
        return None

    args = get_args(field_type)
    # args[0] is the type, args[1:] are metadata
    for arg in args[1:]:
        if isinstance(arg, FieldConfig):
            return arg

    return None


def _extract_federation_directives(
    config: FieldConfig,  # type: ignore[name-defined]
) -> dict[str, Any]:
    """Build federation directive dict from a FieldConfig, if any are set."""
    fed: dict[str, Any] = {}
    for key in ("external", "shareable", "inaccessible"):
        if getattr(config, key):
            fed[key] = True
    return fed


def _get_class_annotations(cls: type) -> dict[str, Any]:
    """Resolve class annotations to their actual types.

    With ``from __future__ import annotations``, ``cls.__annotations__`` stores
    annotations as strings. This helper evaluates them against the class's
    defining-module globals (and not class-local names) so that field names
    shadowing imported types — e.g. ``date: date | None`` — resolve correctly
    (issue #233). ``Annotated[...]`` metadata is preserved so callers can
    still extract field configuration. Falls back to the raw annotation map
    if type resolution fails (e.g. for unresolvable forward references).
    """
    module = sys.modules.get(cls.__module__)
    globalns = getattr(module, "__dict__", None)
    try:
        return typing.get_type_hints(cls, globalns=globalns, localns={}, include_extras=True)
    except NameError, TypeError:
        return dict(getattr(cls, "__annotations__", {}))


def _get_function_annotations(func: Any) -> dict[str, Any]:
    """Resolve a function's annotations to their actual types.

    The function counterpart of :func:`_get_class_annotations`, and for the same
    reason: with ``from __future__ import annotations`` — idiomatic modern Python,
    and what this repository's own ``TCH`` lint rules push authors towards —
    ``func.__annotations__`` holds *strings*. Handed to
    :func:`python_type_to_graphql` unresolved they map to nothing, so every argument
    took the Python source text as its GraphQL type and ``nullable: False``: an
    author's ``tag: str | None`` was exported as a required argument of a type that
    does not exist (issue #924).

    Annotations are evaluated against the defining module's globals with an empty
    local namespace, so a parameter named after an imported type resolves to the
    type rather than to itself (the function-side shape of issue #233). Falls back
    to the raw annotation map when resolution fails, keeping an unresolvable forward
    reference a downstream compile error rather than an authoring traceback.
    """
    module = sys.modules.get(getattr(func, "__module__", "") or "")
    globalns = getattr(module, "__dict__", None)
    try:
        return typing.get_type_hints(func, globalns=globalns, localns={}, include_extras=True)
    except NameError, TypeError:
        return dict(getattr(func, "__annotations__", {}))


# Wire-transparent string representations of an identity: `str` → "String",
# and the explicit `UUID` scalar both serialize as a JSON string, identical to
# GraphQL `ID`.
_STRING_SHAPED_ID_TYPES = frozenset({"String", "UUID"})


def _canonicalize_id_type(field_name: str, graphql_type: str) -> str:
    """Enforce the entity-identity convention: a field named ``id`` is emitted as ``ID``.

    A global ``id: ID!`` is the identity contract the FraiseQL compiler enforces
    (Node / CascadeNode / federation ``@key(fields: "id")`` — see fraiseql-core
    ADR-0017). ``str`` and the explicit ``UUID`` scalar are wire-identical string
    representations of an identity, so an ``id`` typed either way is canonicalized to
    ``ID`` **at authoring time** — keeping the emitted ``schema.json`` honest instead
    of leaking ``id: String`` that the compiler would then reject. A numeric ``id:
    int`` is left as ``Int`` (not wire-compatible with ``ID``); the compiler flags it
    if the type opts into a Node-style interface, prompting a real ``ID`` identity.
    """
    if field_name == "id" and graphql_type in _STRING_SHAPED_ID_TYPES:
        return "ID"
    return graphql_type


def _field_config_info(config: FieldConfig[Any]) -> dict[str, Any]:
    """The exported keys a field's `fraiseql.field(...)` configuration declares."""
    info: dict[str, Any] = {}
    if config.requires_scope:
        info["requires_scope"] = config.requires_scope
    if config.on_deny:
        info["on_deny"] = config.on_deny
    if config.deprecated:
        info["deprecated"] = {"reason": config.deprecated}
    if config.description:
        info["description"] = config.description
    if config.computed:
        info["computed"] = True
    if config.vector_config is not None:
        info["vector_config"] = config.vector_config.to_dict()
    if config.vector_distance:
        info["vector_distance"] = config.vector_distance
    if config.scoped_like_parent:
        info["scoped_like_parent"] = True
    federation = _extract_federation_directives(config)
    if federation:
        info["federation"] = federation
    return info


def extract_field_info(cls: type, *, input_fields: bool = False) -> dict[str, dict[str, Any]]:
    """Extract field information from a class with type annotations.

    Args:
        cls: Python class with type annotations
        input_fields: whether the fields are an input object's. Only an input field
            declares ``rules``; on any other field they are refused.

    Raises:
        TypeError: if a field of a class that is not an input object declares rules.

    Returns:
        Dictionary of field_name -> {"type": graphql_type, "nullable": bool, ...}

    Examples:
        >>> @fraiseql.type
        ... class User:
        ...     id: int
        ...     name: str
        ...     email: str | None
        >>> extract_field_info(User)
        {
            "id": {"type": "Int", "nullable": False},
            "name": {"type": "String", "nullable": False},
            "email": {"type": "String", "nullable": True}
        }

        >>> from typing import Annotated
        >>> @fraiseql.type
        ... class Employee:
        ...     id: int
        ...     salary: Annotated[int, fraiseql.field(requires_scope="hr:compensation")]
        >>> extract_field_info(Employee)
        {
            "id": {"type": "Int", "nullable": False},
            "salary": {"type": "Int", "nullable": False, "requires_scope": "hr:compensation"}
        }
    """
    annotations = _get_class_annotations(cls)
    if not annotations:
        return {}

    fields = {}
    for field_name, field_type in annotations.items():
        graphql_type, nullable = python_type_to_graphql(field_type)
        graphql_type = _canonicalize_id_type(field_name, graphql_type)
        field_info: dict[str, Any] = {
            "type": graphql_type,
            "nullable": nullable,
        }
        if _localized_flag(field_name, field_type):
            field_info["localized"] = True

        # Check for FieldConfig metadata in Annotated types
        config = extract_field_config(field_type)
        if config is not None:
            field_info.update(_field_config_info(config))
            if config.rules and not input_fields:
                msg = (
                    f"{cls.__name__}.{field_name}: rules hold the values written at an "
                    "input field; declare them on a field of an @fraiseql.input class "
                    "(a crud type's generated inputs carrying them: #3339)"
                )
                raise TypeError(msg)
            if config.rules:
                field_info["validation_rules"] = [declared.to_dict() for declared in config.rules]

        fields[field_name] = field_info

    return fields


def extract_function_signature(func: Any) -> dict[str, Any]:
    """Extract GraphQL-relevant information from function signature.

    Args:
        func: Python function with type annotations

    Returns:
        Dictionary with "arguments" and "return_type" information

    Examples:
        >>> @fraiseql.query
        ... def users(limit: int = 10, offset: int = 0) -> list[User]:
        ...     ...
        >>> extract_function_signature(users)
        {
            "arguments": [
                {"name": "limit", "type": "Int", "nullable": False, "default": 10},
                {"name": "offset", "type": "Int", "nullable": False, "default": 0}
            ],
            "return_type": {"type": "[User!]", "nullable": False, "is_list": True}
        }
    """
    sig = inspect.signature(func)
    annotations = _get_function_annotations(func)

    # Extract arguments
    arguments = []
    for param_name, param in sig.parameters.items():
        if param_name in {"self", "info"}:
            continue

        if param_name not in annotations:
            raise ValueError(f"Parameter {param_name} missing type annotation in {func.__name__}")

        param_type = annotations[param_name]
        graphql_type, nullable = python_type_to_graphql(param_type)

        arg_info: dict[str, Any] = {
            "name": param_name,
            "type": graphql_type,
            "nullable": nullable,
        }
        if _localized_flag(param_name, param_type):
            arg_info["localized"] = True
        if (operand := _from_where_operand(param_type)) is not None:
            arg_info["from_where"] = operand

        # Add default value if present
        if param.default is not inspect.Parameter.empty:
            arg_info["default"] = param.default

        arguments.append(arg_info)

    # Extract return type
    if "return" not in annotations:
        raise ValueError(f"Function {func.__name__} missing return type annotation")

    return_type_annotation = annotations["return"]
    return_type, return_nullable = python_type_to_graphql(return_type_annotation)

    # Check if return type is a list
    is_list = return_type.startswith("[") and return_type.endswith("]")

    return {
        "arguments": arguments,
        "return_type": {
            "type": return_type,
            "nullable": return_nullable,
            "is_list": is_list,
        },
    }
