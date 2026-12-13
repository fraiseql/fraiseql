"""Decorators for FraiseQL schema authoring (compile-time only)."""

from __future__ import annotations

__all__ = [
    "FieldConfig",
    "enum",
    "error",
    "field",
    "input",
    "interface",
    "mutation",
    "query",
    "scalar",
    "subscription",
    "type",
    "union",
]

import re
from dataclasses import dataclass
from enum import Enum as PythonEnum
from types import FunctionType
from typing import TYPE_CHECKING, Any, cast, overload

from fraiseql.period import Period
from fraiseql.registry import SchemaRegistry, _pascal_to_snake, _snake_to_camel
from fraiseql.rule import Rule
from fraiseql.scope import validate_scope
from fraiseql.types import (
    extract_field_info,
    extract_function_signature,
    python_type_to_graphql,
)

_VALID_REST_METHODS = {"GET", "POST", "PUT", "PATCH", "DELETE", "HEAD", "OPTIONS"}
_VALID_INPUT_STYLES = {"flatten", "jsonb"}
_INJECT_SOURCE_RE = re.compile(r"^jwt(_optional)?:[A-Za-z_][A-Za-z0-9_]*$")
_IDENTIFIER_RE = re.compile(r"^[A-Za-z_][A-Za-z0-9_]*$")
_SQL_IDENTIFIER_RE = re.compile(r"^[A-Za-z_][A-Za-z0-9_]*(\.[A-Za-z_][A-Za-z0-9_]*)?$")


def _validate_sql_identifier(value: str, param: str, context: str) -> None:
    """Raise ValueError if value is not a safe SQL identifier.

    Valid: 'v_user', 'public.v_user', 'create_post'
    Invalid: anything containing ; " -- spaces or SQL syntax
    """
    if not isinstance(value, str) or not _SQL_IDENTIFIER_RE.match(value):
        raise ValueError(
            f"{context}: {param}={value!r} is not a valid SQL identifier. "
            "Use only ASCII letters, digits, and underscores, with an optional "
            "schema prefix (e.g. 'v_user' or 'public.v_user')."
        )


# The `ActorType` roster, `snake_case` as the compiler and the change-log
# `actor_type TEXT` column spell it (`crates/fraiseql-core/src/security/actor_type.rs`).
# Held here rather than inferred so a typo is refused where the author typed it: the CLI
# refuses an unknown token by name, but only at compile time, and this is a security gate
# — an allow-list that silently means something else is the failure worth catching early.
ACTOR_TYPES = ("human_user", "service_account", "ai_agent", "system_job")


_AUDIENCES = ("public", "functions")


def _validate_expose(value: object, context: str) -> None:
    """Raise if `expose` is present and names no audience the compiler reads.

    `expose="functions"` keeps an operation from every client: only functions call it,
    through the query bridge. A misspelt audience caught here, rather than at
    `fraiseql compile`, never reaches a schema that would publish the operation.
    """
    if value is not None and value not in _AUDIENCES:
        msg = f'{context}: expose= must be "public" (the default) or "functions" (got {value!r}).'
        raise ValueError(msg)


def _validate_requires_actor(value: object, context: str) -> None:
    """Raise if `requires_actor` is present and not a non-empty list of known actor tokens.

    `None` — the key absent — returns quietly, so a caller is one unconditional statement
    rather than a branch. That matters: both decorators sit on ruff's PLR0912/PLR0915
    thresholds, and a validator that makes its caller grow a branch buys a `noqa` instead
    of a check.

    An empty list is refused rather than treated as "no restriction": the compiled schema
    omits the key when empty, so `requires_actor=[]` would read as a declared gate and
    compile to none at all — the fail-open shape (#1123).
    """
    if value is None:
        return
    if not isinstance(value, (list, tuple)) or isinstance(value, str):
        raise TypeError(
            f"{context}: requires_actor= must be a list of actor types "
            f"(got {value.__class__.__name__!r}). Valid: {', '.join(ACTOR_TYPES)}."
        )
    if not value:
        raise ValueError(
            f"{context}: requires_actor= is an empty list. An empty allow-list admits "
            "nobody and is dropped from the compiled schema, which admits everybody — "
            f"name the actor types instead. Valid: {', '.join(ACTOR_TYPES)}."
        )
    unknown = [a for a in value if a not in ACTOR_TYPES]
    if unknown:
        raise ValueError(
            f"{context}: requires_actor= names unknown actor type(s) {unknown!r}. "
            f"Valid: {', '.join(ACTOR_TYPES)}."
        )


def _validate_inject(
    inject: dict[str, str],
    arg_names: set[str],
    context: str,
) -> None:
    """Validate the ``inject`` mapping supplied to @query/@mutation.

    Args:
        inject: Mapping of SQL parameter name → source expression.
        arg_names: Names of the declared GraphQL arguments (must not overlap).
        context: Human-readable description of the decorator (for error messages).

    Raises:
        ValueError: If any key or value fails validation, or a name collision is found.
    """
    for param_name, source in inject.items():
        if not _IDENTIFIER_RE.match(param_name):
            msg = (
                f"{context}: inject key {param_name!r} is not a valid identifier. "
                "Keys must start with a letter or underscore and contain only "
                "letters, digits, and underscores."
            )
            raise ValueError(msg)
        if param_name in arg_names:
            msg = (
                f"{context}: inject key {param_name!r} conflicts with a declared "
                "GraphQL argument of the same name. Use a different parameter name."
            )
            raise ValueError(msg)
        if not _INJECT_SOURCE_RE.match(source):
            msg = (
                f"{context}: inject source {source!r} for param {param_name!r} is "
                "invalid. Supported format: 'jwt:<claim_name>' "
                "(e.g. 'jwt:org_id', 'jwt:sub'), and on a mutation "
                "'jwt_optional:<claim_name>'."
            )
            raise ValueError(msg)
        if source.startswith("jwt_optional:") and context.startswith("@fraiseql.query"):
            msg = (
                f"{context}: inject source {source!r} for param {param_name!r} is "
                "optional, but a query's inject params filter rows and an absent claim "
                "cannot. 'jwt_optional' is for mutation arguments; use "
                f"'jwt:{source.split(':', 1)[1]}'."
            )
            raise ValueError(msg)


def _validate_exclude_inject_defaults(value: Any, context: str) -> None:
    """Validate ``exclude_inject_defaults=`` on @query/@mutation (#1383).

    The compiler checks each name against the project's ``[inject_defaults]``; this checks
    the shape, so a bare string (``"tenant_id"``, iterated as characters) fails here.

    Raises:
        ValueError: If the value is not a list of identifier strings.
    """
    if not isinstance(value, list) or not all(
        isinstance(name, str) and _IDENTIFIER_RE.match(name) for name in value
    ):
        msg = (
            f"{context}: exclude_inject_defaults= must be a list of parameter names "
            f"(identifiers), got {value!r}."
        )
        raise ValueError(msg)


def _apply_inject_config(
    cfg: dict[str, Any], signature: dict[str, Any], decorator: str, name: str
) -> None:
    """Validate and emit ``inject=`` and ``exclude_inject_defaults=`` for @query/@mutation.

    ``inject=`` is emitted in its structured form under the canonical key, and the raw
    authoring key dropped: the intermediate wire key is ``inject_params`` — the same name
    the compiled schema uses (#806) — and the compiler refuses ``inject`` rather than
    ignoring it, so emitting both would fail the compile.

    Raises:
        TypeError: If ``inject=`` is not a dict.
        ValueError: If either key fails validation.
    """
    if inject := cfg.get("inject"):
        if not isinstance(inject, dict):
            msg = (
                f"{decorator} inject= on {name!r} must be a dict "
                f"(got {inject.__class__.__name__!r})."
            )
            raise TypeError(msg)
        arg_names = {arg["name"] for arg in signature["arguments"]}
        _validate_inject(inject, arg_names, f"{decorator} {name!r}")
        del cfg["inject"]
        cfg["inject_params"] = {
            k: {"source": v.split(":", 1)[0], "claim": v.split(":", 1)[1]}
            for k, v in inject.items()
        }
    if "exclude_inject_defaults" in cfg:
        _validate_exclude_inject_defaults(cfg["exclude_inject_defaults"], f"{decorator} {name!r}")


def _validate_rest_stream(
    cfg: dict,
    signature: dict,
    context: str,
) -> None:
    """Validate ``rest_stream`` in *cfg* against the query's return shape (#958).

    The streaming REST representations (NDJSON, CSV, XLSX) deliver a sequence of
    rows; a single-item query has no sequence. The compiler refuses this too, but
    the decorator is where the author is standing.

    Args:
        cfg: Config dict that may contain ``rest_stream``.
        signature: The extracted function signature, for the return shape.
        context: Prefix for error messages, e.g. ``"@fraiseql.query on 'users'"``.

    Raises:
        TypeError: If ``rest_stream`` is not a bool.
        ValueError: If ``rest_stream`` is True on a query that does not return a list.
    """
    rest_stream = cfg.get("rest_stream")
    if rest_stream is None:
        return
    if not isinstance(rest_stream, bool):
        msg = f"{context}: rest_stream must be a bool (got {rest_stream.__class__.__name__!r})."
        raise TypeError(msg)
    if rest_stream and not signature["return_type"]["is_list"]:
        msg = (
            f"{context}: rest_stream=True requires a list-returning query — the "
            "streaming representations deliver a sequence of rows."
        )
        raise ValueError(msg)


def _validate_rest_annotations(
    cfg: dict[str, Any],
    context: str,
    default_method: str,
) -> None:
    """Validate and normalise ``rest_path`` / ``rest_method`` in *cfg* (mutates in-place).

    Args:
        cfg: Mutable config dict that may contain ``rest_path`` and ``rest_method``.
        context: Human-readable decorator description for error messages.
        default_method: Default HTTP method when ``rest_method`` is not set
            (e.g. ``"GET"`` for queries, ``"POST"`` for mutations).

    Raises:
        ValueError: On invalid combinations or values.
    """
    rest_path = cfg.pop("rest_path", None)
    rest_method = cfg.pop("rest_method", None)

    if rest_method is not None and rest_path is None:
        msg = f"{context}: rest_method has no effect without rest_path."
        raise ValueError(msg)

    if rest_path is not None:
        if not isinstance(rest_path, str) or not rest_path:
            msg = f"{context}: rest_path must be a non-empty string."
            raise ValueError(msg)

        method = (rest_method or default_method).upper()
        if method not in _VALID_REST_METHODS:
            msg = (
                f"{context}: rest_method={rest_method!r} is not valid. "
                f"Choose from: {', '.join(sorted(_VALID_REST_METHODS))}."
            )
            raise ValueError(msg)

        cfg["rest"] = {"path": rest_path, "method": method}


def _validate_changelog(cfg: dict[str, Any], context: str) -> None:
    """Validate the ``changelog`` opt-out flag in *cfg* if present.

    The flag controls whether a successful mutation writes a Change-Spine
    change-log row; it must be a real ``bool`` so the compiler's typed field
    deserialises. Absent is fine — the compiler defaults it to ``True``.

    Args:
        cfg: Config dict that may contain ``changelog``.
        context: Human-readable decorator description for error messages.

    Raises:
        TypeError: If ``changelog`` is present but not a ``bool``.
    """
    if "changelog" in cfg and not isinstance(cfg["changelog"], bool):
        msg = f"{context}: changelog= must be a bool (got {cfg['changelog'].__class__.__name__!r})."
        raise TypeError(msg)


def _validate_retry_on_abort(cfg: dict[str, Any], context: str) -> None:
    """Validate the ``retry_on_abort`` opt-out flag in *cfg* if present.

    ``False`` makes the server run the mutation once even when its transaction retry
    policy would run an aborted transaction again: for a function with an effect outside
    its transaction. It must be a real ``bool`` so the compiler's typed field
    deserialises. Absent is fine: the mutation follows the server.

    Args:
        cfg: Config dict that may contain ``retry_on_abort``.
        context: Human-readable decorator description for error messages.

    Raises:
        TypeError: If ``retry_on_abort`` is present but not a ``bool``.
    """
    if "retry_on_abort" in cfg and not isinstance(cfg["retry_on_abort"], bool):
        msg = (
            f"{context}: retry_on_abort= must be a bool "
            f"(got {cfg['retry_on_abort'].__class__.__name__!r})."
        )
        raise TypeError(msg)


def _validate_changelog_pre_image(cfg: dict[str, Any], context: str) -> None:
    """Validate the ``changelog_pre_image`` opt-in flag in *cfg* if present.

    When ``True``, the Change Spine also records the changed entity's pre-image
    (before-state) into ``object_data_before`` alongside the after-state. It must
    be a real ``bool`` so the compiler's typed field deserialises. Absent is fine
    — the compiler defaults it to ``False`` (after-image only, today's behavior).

    Args:
        cfg: Config dict that may contain ``changelog_pre_image``.
        context: Human-readable decorator description for error messages.

    Raises:
        TypeError: If ``changelog_pre_image`` is present but not a ``bool``.
    """
    if "changelog_pre_image" in cfg and not isinstance(cfg["changelog_pre_image"], bool):
        msg = (
            f"{context}: changelog_pre_image= must be a bool "
            f"(got {cfg['changelog_pre_image'].__class__.__name__!r})."
        )
        raise TypeError(msg)


def _validate_relationships(relationships: list[Relationship] | None, context: str) -> None:
    """Validate the `relationships` list a type declares (#1266).

    `Relationship.__post_init__` already checks each entry's own fields; what it cannot
    see is the list. Two things live here: the container shape, and the one type-scoped
    rule — a name used twice, which the compiler also refuses because an embed resolves
    the first and the rest are unreachable, but which it can only report against the
    compiled type rather than against this declaration.

    Args:
        relationships: The declared relationships, or ``None``.
        context: Where to attribute the error, e.g. ``"@fraiseql.type on 'User'"``.

    Raises:
        TypeError: If it is not a list of :class:`Relationship`.
        ValueError: If one relationship name is declared more than once.
    """
    if relationships is None:
        return
    if not isinstance(relationships, list) or not all(
        isinstance(r, Relationship) for r in relationships
    ):
        msg = f"{context}: relationships must be a list of fraiseql.Relationship."
        raise TypeError(msg)
    names = [r.name for r in relationships]
    duplicates = sorted({n for n in names if names.count(n) > 1})
    if duplicates:
        msg = (
            f"{context}: relationship name(s) {duplicates} declared more than once; "
            "an embed resolves the first and the rest are unreachable."
        )
        raise ValueError(msg)


def _validate_subscribable(
    subscribable_tables: list[str] | None,
    subscribable_pre_image: bool,
    context: str,
) -> None:
    """Validate the `@subscribable` opt-in (#366) and its pre-image flag.

    ``subscribable_tables`` (if provided) must be a non-empty list of strings;
    ``subscribable_pre_image`` must be a bool and only has meaning alongside
    ``subscribable_tables``.

    Args:
        subscribable_tables: The declared base tables, or ``None``.
        subscribable_pre_image: The pre-image opt-in flag.
        context: Human-readable decorator description for error messages.

    Raises:
        TypeError: If either value has the wrong type.
        ValueError: If ``subscribable_tables`` is empty, or
            ``subscribable_pre_image`` is set without tables.
    """
    if subscribable_tables is not None:
        if not isinstance(subscribable_tables, list) or not all(
            isinstance(t, str) for t in subscribable_tables
        ):
            msg = f"{context}: subscribable_tables must be a list of strings."
            raise TypeError(msg)
        if not subscribable_tables:
            msg = f"{context}: subscribable_tables must not be empty when provided."
            raise ValueError(msg)

    if not isinstance(subscribable_pre_image, bool):
        msg = (
            f"{context}: subscribable_pre_image must be a bool "
            f"(got {subscribable_pre_image.__class__.__name__!r})."
        )
        raise TypeError(msg)
    if subscribable_pre_image and not subscribable_tables:
        msg = f"{context}: subscribable_pre_image=True has no effect without subscribable_tables."
        raise ValueError(msg)


_CASCADE_SOURCES = ("function", "pg_tviews")


def _validate_cascade_source(cfg: dict[str, Any], context: str) -> None:
    """Validate ``cascade_source`` in *cfg* if present (#1391).

    ``"pg_tviews"`` merges the TVIEW rows pg_tviews reports the transaction changed into the
    mutation's cascade, so the mutation must be ``cascade=True``.

    Raises:
        ValueError: If the value is unknown, or the mutation has no cascade.
    """
    if "cascade_source" not in cfg:
        return
    source = cfg["cascade_source"]
    if source not in _CASCADE_SOURCES:
        msg = f"{context}: cascade_source= must be one of {_CASCADE_SOURCES} (got {source!r})."
        raise ValueError(msg)
    if source != "function" and not cfg.get("cascade"):
        msg = (
            f"{context}: cascade_source={source!r} merges into the mutation's cascade; "
            "declare the mutation cascade=True."
        )
        raise ValueError(msg)


def _convert_success_fields(cfg: dict[str, Any], context: str) -> None:
    """Convert ``success_fields`` in *cfg* to the fields the compiler adds to the payload.

    A cascade mutation's payload carries typed facts about the operation next to
    ``entity`` (#1397); the function returns them in its row's ``result jsonb`` column, keyed
    by each field's snake_case name. Authored as ``{"recovered_items": int}``; exported as
    ``[{"name": "recoveredItems", "type": "Int", "nullable": false}]``.

    Raises:
        TypeError: If ``success_fields`` is not a mapping of names to types.
        ValueError: If a name is empty, or the mutation is not ``cascade=True`` (only a
            cascade mutation has a payload to carry them).
    """
    if "success_fields" not in cfg:
        return
    declared = cfg["success_fields"]
    if not isinstance(declared, dict):
        msg = (
            f"{context}: success_fields= must be a dict of field names to types "
            f"(got {declared.__class__.__name__!r})."
        )
        raise TypeError(msg)
    if not cfg.get("cascade"):
        msg = (
            f"{context}: success_fields= are served on the cascade payload; "
            "declare the mutation cascade=True."
        )
        raise ValueError(msg)
    fields = []
    for name, py_type in declared.items():
        if not isinstance(name, str) or not name:
            msg = f"{context}: success_fields= keys must be non-empty field names (got {name!r})."
            raise ValueError(msg)
        graphql_type, nullable = python_type_to_graphql(py_type)
        fields.append({"name": _snake_to_camel(name), "type": graphql_type, "nullable": nullable})
    cfg["success_fields"] = fields


def _validate_input_style(cfg: dict[str, Any], context: str) -> None:
    """Validate the ``input_style`` flag in *cfg* if present.

    Controls how the GraphQL ``input`` argument is passed to the SQL function:
    ``"flatten"`` (positional columns, the default) or ``"jsonb"`` (the whole
    input as one ``jsonb`` argument). It is orthogonal to ``operation`` — set
    ``"jsonb"`` so a backend using the single-``jsonb``-wrapper convention can
    register the real DML verb (and the Change Spine logs the true
    ``modification_type``). Absent is fine — the compiler defaults it to
    ``"flatten"``.

    Args:
        cfg: Config dict that may contain ``input_style``.
        context: Human-readable decorator description for error messages.

    Raises:
        TypeError: If ``input_style`` is present but not a ``str``.
        ValueError: If ``input_style`` is not ``"flatten"`` or ``"jsonb"``.
    """
    if "input_style" not in cfg:
        return
    value = cfg["input_style"]
    if not isinstance(value, str):
        msg = f"{context}: input_style= must be a str (got {value.__class__.__name__!r})."
        raise TypeError(msg)
    if value not in _VALID_INPUT_STYLES:
        choices = ", ".join(sorted(_VALID_INPUT_STYLES))
        msg = f"{context}: input_style= must be one of {choices} (got {value!r})."
        raise ValueError(msg)


if TYPE_CHECKING:
    # `type` is a decorator in this module, so annotations name the class type
    # `builtins.type`.
    import builtins
    from collections.abc import Callable

    from fraiseql.scalars import CustomScalar


@dataclass(frozen=True)
class VectorConfig:
    """pgvector configuration for a vector field.

    Carried by ``fraiseql.field(vector_config=...)`` on a ``Vector``,
    ``BitVector``, ``HalfVector`` or ``SparseVector`` field, and emitted as the
    ``vector_config`` object the compiler reads.

    Attributes:
        dimensions: Vector width — float components for ``Vector``, ``HalfVector``
            and ``SparseVector``, **bits** for ``BitVector``. Required: it sizes the
            column, and a query whose vector is a different width is refused rather
            than silently padded.
        index_type: ``"hnsw"`` (default), ``"ivf_flat"`` or ``"none"`` for exact search.
        distance_metric: ``"cosine"`` (default), ``"l2"`` or ``"inner_product"`` for
            float vectors; ``"hamming"`` or ``"jaccard"`` for ``BitVector``.

    Which combinations exist is pgvector's business and the compiler's: it holds the
    operator-class table (``ivf_flat`` has no class for a sparse vector at all, and
    none for jaccard) and refuses a schema that asks for one that does not, naming
    the alternative. This SDK does not carry a second copy of that table — a copy is
    what drifts.

    Examples:
        >>> from typing import Annotated
        >>> import fraiseql
        >>> from fraiseql.scalars import Vector
        >>> @fraiseql.type(sql_source="v_document")
        ... class Document:
        ...     embedding: Annotated[
        ...         Vector,
        ...         fraiseql.field(vector_config=fraiseql.VectorConfig(dimensions=1536)),
        ...     ]
    """

    dimensions: int
    index_type: str = "hnsw"
    distance_metric: str = "cosine"

    def __post_init__(self) -> None:
        if self.dimensions < 1:
            msg = f"vector dimensions must be at least 1 (got {self.dimensions})"
            raise ValueError(msg)

    def to_dict(self) -> dict[str, Any]:
        """The `vector_config` object as the AuthoringIR spells it."""
        return {
            "dimensions": self.dimensions,
            "index_type": self.index_type,
            "distance_metric": self.distance_metric,
        }


CARDINALITIES = ("OneToMany", "ManyToOne", "OneToOne")


def _declared_periods(cls: builtins.type) -> list[tuple[str, Period]]:
    """The ``fraiseql.Period`` attributes ``cls`` declares, by attribute name, in order."""
    return [(name, value) for name, value in vars(cls).items() if isinstance(value, Period)]


@dataclass(frozen=True)
class Relationship:
    """A relationship to another type, followed by REST resource embedding (#1266).

    Carried by ``fraiseql.type(relationships=[...])`` and emitted as an entry of the
    type's ``relationships`` array. The name is what a client writes in
    ``?select=orders(id,total)``, ``?select=orders.count`` and ``?orders.status=paid``;
    it is also what the generated client's ``relationships`` module and the served
    OpenAPI document publish.

    Attributes:
        name: Relationship name — the key in ``?select=`` and in the response.
        target_type: Target GraphQL type name, e.g. ``"Order"``. Must be a declared type
            that some **list** query returns: an embed sources its rows from that query.
        cardinality: ``"OneToMany"``, ``"ManyToOne"`` or ``"OneToOne"``.
        foreign_key: Foreign key **column** on the child table, e.g. ``"fk_user"``.
        referenced_key: Referenced key **column** on the parent table, e.g. ``"id"``.

    Both keys are SQL column names, and which side each is read from swaps with the
    cardinality — ``OneToMany`` reads ``referenced_key`` off the declaring type and
    filters ``foreign_key`` on the target; ``ManyToOne`` and ``OneToOne`` do the reverse.
    Under the default ``camelCase`` naming convention the column ``fk_user`` is published
    as the field ``fkUser``, and the compiler resolves one to the other.

    Which relationships are *followable* is the compiler's business, not this SDK's: it
    refuses a target type it does not declare, a join column no field on that side
    publishes, and a target no list query returns — the last three being how a relationship
    would otherwise serve an empty embed under a 200. This SDK carries no second copy of
    those rules; a copy is what drifts.

    Examples:
        >>> import fraiseql
        >>> @fraiseql.type(
        ...     sql_source="v_user",
        ...     relationships=[
        ...         fraiseql.Relationship(
        ...             name="orders",
        ...             target_type="Order",
        ...             cardinality="OneToMany",
        ...             foreign_key="fk_user",
        ...             referenced_key="id",
        ...         )
        ...     ],
        ... )
        ... class User:
        ...     id: str
    """

    name: str
    target_type: str
    cardinality: str
    foreign_key: str
    referenced_key: str

    def __post_init__(self) -> None:
        for attr in ("name", "target_type", "foreign_key", "referenced_key"):
            value = getattr(self, attr)
            if not isinstance(value, str) or not value:
                msg = f"Relationship {attr} must be a non-empty string (got {value!r})"
                raise ValueError(msg)
        if self.cardinality not in CARDINALITIES:
            msg = (
                f"Relationship cardinality must be one of {CARDINALITIES} "
                f"(got {self.cardinality!r})"
            )
            raise ValueError(msg)

    def to_dict(self) -> dict[str, Any]:
        """The relationship entry as the AuthoringIR spells it."""
        return {
            "name": self.name,
            "target_type": self.target_type,
            "cardinality": self.cardinality,
            "foreign_key": self.foreign_key,
            "referenced_key": self.referenced_key,
        }


@dataclass
class FieldConfig[T]:
    """Configuration for a GraphQL field with access control.

    This is used as a type annotation wrapper to add metadata to fields,
    particularly for field-level access control.

    Examples:
        >>> @fraiseql.type
        ... class User:
        ...     id: int
        ...     name: str
        ...     # Protected field - requires scope to access
        ...     salary: Annotated[int, fraiseql.field(requires_scope="read:User.salary")]
        ...     ssn: Annotated[str, fraiseql.field(requires_scope="hr:view_pii")]
        ...     # Protected field with masking (returns null instead of rejecting)
        ...     email: Annotated[
        ...         str, fraiseql.field(requires_scope="read:User.email", on_deny="mask")
        ...     ]

    Attributes:
        requires_scope: Scope required to access this field (e.g., "read:User.salary")
        on_deny: Policy when user lacks required scope: "reject" (default) or "mask"
        deprecated: Deprecation reason if field is deprecated
        description: Field description for GraphQL schema
        computed: When True, field is excluded from all crud=True generated input types
        vector_config: pgvector configuration, on a vector-typed field
        vector_distance: on a ``float`` field, the vector field whose search distance
            it carries
        scoped_like_parent: declares that the scoped type this field embeds is scoped
            like the type that holds it
        rules: on an input field, the rules every value written at it is held to
    """

    requires_scope: str | None = None
    on_deny: str | None = None
    deprecated: str | None = None
    description: str | None = None
    computed: bool = False
    vector_config: VectorConfig | None = None
    vector_distance: str | None = None
    scoped_like_parent: bool = False
    rules: tuple[Rule, ...] = ()
    # Federation field-level directives
    external: bool = False
    shareable: bool = False
    inaccessible: bool = False


def _validate_vector(vector_config: VectorConfig | None, vector_distance: str | None) -> None:
    """Refuse the one vector combination that is locally decidable.

    A field is either a vector or the distance a vector search produced; it cannot be
    both, and the compiler says so too. Everything else about a `vector_config` —
    which metrics a field type admits, which index types have an operator class for
    them — depends on the field's declared type and on pgvector's own tables, and is
    checked once, in the compiler, rather than copied into eleven SDKs.
    """
    if vector_config is not None and vector_distance is not None:
        msg = (
            "a field carries either vector_config or vector_distance, not both: "
            "vector_config declares an embedding, vector_distance declares the Float "
            "that reports how far a search's result was from the query vector"
        )
        raise ValueError(msg)
    if vector_distance is not None and not vector_distance:
        msg = "vector_distance must name the vector field whose distance this field carries"
        raise ValueError(msg)


def field(  # noqa: PLR0913 — public API; all parameters are meaningful
    *,
    requires_scope: str | None = None,
    on_deny: str | None = None,
    deprecated: str | None = None,
    description: str | None = None,
    computed: bool = False,
    external: bool = False,
    requires: str | None = None,
    provides: str | None = None,
    shareable: bool = False,
    inaccessible: bool = False,
    override_from: str | None = None,
    vector_config: VectorConfig | None = None,
    vector_distance: str | None = None,
    scoped_like_parent: bool = False,
    rules: list[Rule] | None = None,
) -> FieldConfig[Any]:
    """Create a field configuration for use with Annotated type hints.

    This function is used to add metadata to GraphQL fields, particularly
    for field-level access control via JWT scopes.

    Args:
        requires_scope: Scope required to access this field.
            If set, users must have this scope in their JWT to query this field.
            Supports patterns like "read:Type.field" or custom scopes like "hr:view_pii".
            See fraiseql.scope module for format documentation.
        on_deny: Policy when user lacks the required scope.
            "reject" (default): entire query fails with FORBIDDEN error.
            "mask": query succeeds, field returns null.
        deprecated: Deprecation reason if field is deprecated.
        description: Field description for GraphQL schema documentation.
        computed: When True, the field is excluded from all input types generated by
            ``crud=True``. Use this for server-computed fields (e.g. auto-generated
            slugs, view aggregations) that are never provided by the client.
        vector_config: pgvector configuration for a ``Vector``, ``BitVector``,
            ``HalfVector`` or ``SparseVector`` field. See :class:`VectorConfig`.
        vector_distance: on a ``float`` field, the name of the vector field whose
            ``nearest`` search distance this field carries. Selecting it on a query
            that did not run that search is refused rather than answered with null.
        scoped_like_parent: on a field that embeds a type whose own query is scoped by
            ``inject``, declares that the type holding the field is scoped by the same
            columns from the same sources. Without it such an embedding does not
            compile; with it the compiler checks every query of the holding type.
        external: federation ``@external``: the field is owned by another subgraph.
        shareable: federation ``@shareable``: more than one subgraph resolves the field.
        inaccessible: federation ``@inaccessible``: the field is hidden from the
            supergraph's public schema.
        requires: federation ``@requires``. Refused: the compiled schema has no carrier
            for it, so it would not reach the subgraph's SDL.
        provides: federation ``@provides``. Refused, for the same reason.
        override_from: federation ``@override(from: ...)``. Refused, for the same reason.
        rules: on an ``@fraiseql.input`` field, the rules every value written at it is
            held to, built by :mod:`fraiseql.rule` (``[rule.email(), rule.length(max=255)]``).
            A value that breaks one is refused before the mutation's SQL function runs.
            Refused on an output field.

    Returns:
        FieldConfig instance for use with Annotated[T, field(...)]

    Raises:
        ScopeValidationError: If requires_scope format is invalid
        ValueError: If on_deny is not "reject" or "mask", or if requires, provides or
            override_from is set

    Examples:
        >>> from typing import Annotated
        >>> import fraiseql

        >>> @fraiseql.type
        ... class User:
        ...     id: int
        ...     name: str
        ...     # Requires specific scope to access (default: reject)
        ...     salary: Annotated[int, fraiseql.field(requires_scope="read:User.salary")]
        ...     # Mask mode: returns null for unauthorized users
        ...     email: Annotated[
        ...         str, fraiseql.field(requires_scope="read:User.email", on_deny="mask")
        ...     ]
        ...     # Deprecated field
        ...     old_email: Annotated[str, fraiseql.field(deprecated="Use email instead")]

        >>> @fraiseql.type(crud=True, sql_source="v_order")
        ... class Order:
        ...     id: int
        ...     # Server-computed slug — excluded from CreateOrderInput and UpdateOrderInput
        ...     reference: Annotated[str, fraiseql.field(computed=True)]
        ...     quantity: int
    """
    # Validate scope format
    validate_scope(requires_scope)

    # Validate on_deny
    if on_deny is not None:
        if on_deny not in ("reject", "mask"):
            msg = (
                f"on_deny must be 'reject' or 'mask' (got {on_deny!r}). "
                "'reject' fails the query, 'mask' returns null."
            )
            raise ValueError(msg)
        if requires_scope is None:
            msg = "on_deny has no effect without requires_scope"
            raise ValueError(msg)

    # Federation markers the compiled schema has no carrier for: refused by name rather
    # than recorded and dropped on the way to the compiler.
    for name, value in (
        ("requires", requires),
        ("provides", provides),
        ("override_from", override_from),
    ):
        if value is not None:
            msg = (
                f"field({name}=...): federation @{name.removesuffix('_from')} has no carrier "
                "in the compiled schema, so it would not reach the subgraph's SDL. Remove it; "
                "the supported field markers are external, shareable and inaccessible."
            )
            raise ValueError(msg)

    _validate_vector(vector_config, vector_distance)

    for declared in rules or ():
        if not isinstance(declared, Rule):
            msg = (
                f"field(rules=...): {declared!r} is not a rule; build each one with "
                "fraiseql.rule (rule.email(), rule.length(max=255), ...)"
            )
            raise TypeError(msg)

    return FieldConfig(
        requires_scope=requires_scope,
        on_deny=on_deny,
        deprecated=deprecated,
        description=description,
        computed=computed,
        external=external,
        shareable=shareable,
        inaccessible=inaccessible,
        vector_config=vector_config,
        vector_distance=vector_distance,
        scoped_like_parent=scoped_like_parent,
        rules=tuple(rules or ()),
    )


# `@type` returns the class it decorates; `@type(...)` returns a decorator that does. One
# signature returning the union of the two made a type checker see every decorated class
# as that union.
@overload
def type[T](cls: builtins.type[T], /) -> builtins.type[T]: ...


@overload
def type[T](
    cls: None = None,
    /,
    *,
    implements: list[str] | None = None,
    relay: bool = False,
    requires_role: str | None = None,
    sql_source: str | None = None,
    crud: bool | list[str] = False,
    cascade: bool = False,
    plural_name: str | None = None,
    key_fields: list[str] | None = None,
    extends: bool = False,
    shareable: bool = False,
    subscribable_tables: list[str] | None = None,
    subscribable_pre_image: bool = False,
    embedded: bool = False,
    relationships: list[Relationship] | None = None,
    subscription_policy: dict[str, Any] | None = None,
) -> Callable[[builtins.type[T]], builtins.type[T]]: ...


def type[T](  # noqa: PLR0913 — public API; all parameters are meaningful
    cls: builtins.type[T] | None = None,
    *,
    implements: list[str] | None = None,
    relay: bool = False,
    requires_role: str | None = None,
    sql_source: str | None = None,
    crud: bool | list[str] = False,
    cascade: bool = False,
    plural_name: str | None = None,
    key_fields: list[str] | None = None,
    extends: bool = False,
    shareable: bool = False,
    subscribable_tables: list[str] | None = None,
    subscribable_pre_image: bool = False,
    embedded: bool = False,
    relationships: list[Relationship] | None = None,
    subscription_policy: dict[str, Any] | None = None,
) -> builtins.type[T] | Callable[[builtins.type[T]], builtins.type[T]]:
    """Decorator to mark a Python class as a GraphQL type.

    This decorator registers the class with the schema registry for JSON export.
    NO runtime behavior - only used for schema compilation.

    Args:
        cls: Python class with type annotations
        implements: List of interface names this type implements
        relay: Whether this type implements the Relay Node interface
        requires_role: Role required to access this type
        sql_source: Override the default SQL view name (default: ``v_{snake_case}``)
        crud: Auto-generate CRUD queries and mutations. ``True`` generates all
            operations (read, create, update, delete). Pass a list like
            ``["read", "create"]`` for selective generation.
        cascade: When ``True`` and ``crud`` is enabled, generated mutations include
            ``cascade: true`` for GraphQL Cascade support (nested atomic operations).
        plural_name: Override the auto-pluralized name for the CRUD list query.
            Only used when ``crud`` includes ``"read"``. When ``None``, the name
            is derived by pluralizing the snake_case class name.
        extends: This subgraph extends an entity owned by another subgraph
            (renders ``extend type Name @key(...)`` in the federation SDL). Mark the
            borrowed ``@key`` field(s) ``field(external=True)``.
        shareable: Mark this type a federation ``@shareable`` value type — a keyless
            type that every subgraph may define identically (e.g. a shared
            ``MutationError`` returned by mutation result unions). Mutually exclusive
            with ``key_fields``: a type is either a keyless shareable value type or a
            keyed entity. For a single shareable field on an *entity*, use
            ``field(shareable=True)`` instead.
        subscribable_tables: Physical base table(s) backing this type whose
            *external* writes (a raw ``INSERT``/``UPDATE``/``DELETE`` from psql, a
            migration, or a third-party tool) should reach GraphQL subscribers
            (#366). The compiler emits per-table capture triggers for these via
            ``fraiseql generate-capture-triggers``; writes through FraiseQL's own
            mutation executor are de-duplicated automatically. Each table must
            expose a UUID ``id`` column. When ``None`` (the default), the type's
            tables are not captured.
        subscribable_pre_image: When ``True``, the capture triggers on
            ``subscribable_tables`` also record the changed entity's pre-image
            (OLD) into ``object_data_before`` — the out-of-band parity for a
            mutation's ``changelog_pre_image``. Default ``False`` (after-image
            only). Only meaningful together with ``subscribable_tables``.
        embedded: Mark this type an embedded value object (#687) — a type with no
            independent identity that is always nested under a parent entity (e.g. a
            ``Money`` amount on an ``Order``). An embedded type declares **no**
            ``sql_source`` (the synthesized ``v_{name}`` is suppressed) and is exempt
            from cascade classification: the compiler never enforces ``id: ID!`` on it
            nor auto-implements ``CascadeNode``, so a cascade schema that embeds it
            compiles. Mutually exclusive with ``sql_source`` (a value object has no
            backing view), with ``cascade`` (a value object cannot originate a
            cascade) and with ``key_fields``/``extends`` (it has no identity to key a
            federation entity on; it is never emitted as one). Default ``False``.
        relationships: Relationships to other types, followed by REST resource embedding
            (#1266) — ``?select=orders(id,total)``, ``?select=orders.count``,
            ``?orders.status=paid`` — and published in the served OpenAPI document and
            the generated client's ``relationships`` module. A list of
            :class:`Relationship`. Emitted only when non-empty.
        subscription_policy: Per-row visibility for this type's subscription
            deliveries (#1657): ``{"owner_path": "$.owner_id", "identity_field":
            "user_id", "bypass_roles": ["admin"]}`` delivers a row only to a subscriber
            whose enriched ``identity_field`` equals the row's ``owner_path`` field,
            unless it holds a bypass role. ``fraiseql compile`` checks that the owner
            field is a single-level field of the type. Emitted only when set.

    Returns:
        The original class (unmodified)

    Examples:
        >>> @fraiseql.type
        ... class User:
        ...     id: int
        ...     name: str
        ...     email: str | None
        ...     created_at: str

        >>> @fraiseql.type(crud=True, sql_source="v_order", cascade=True)
        ... class Order:
        ...     id: str
        ...     total: float

    Notes:
        - Class must have type annotations for all fields
        - Supports nullable types via | None syntax
        - Supports nested types (other @fraiseql.type classes)
        - Supports lists via list[T] syntax
        - Use implements=["InterfaceName"] to implement interfaces
    """

    def decorator(c: builtins.type[T]) -> builtins.type[T]:
        # Mark class as a FraiseQL type (an attribute no class type declares)
        cast("Any", c).__fraiseql_type__ = True

        # Extract field information from class annotations
        fields = extract_field_info(c)
        periods = _declared_periods(c)

        # Validate key_fields if provided
        if key_fields is not None:
            if not isinstance(key_fields, list) or not all(isinstance(k, str) for k in key_fields):
                msg = f"@fraiseql.type on {c.__name__!r}: key_fields must be a list of strings."
                raise TypeError(msg)
            if not key_fields:
                msg = (
                    f"@fraiseql.type on {c.__name__!r}: key_fields must not be empty when provided."
                )
                raise ValueError(msg)

        # A type is either a keyless @shareable value type or a keyed entity, never
        # both (a type-level @shareable type is excluded from the _Entity union).
        if shareable and key_fields is not None:
            msg = (
                f"@fraiseql.type on {c.__name__!r}: shareable=True is for a keyless value "
                "type and cannot be combined with key_fields. For a shareable field on an "
                "entity, use field(shareable=True)."
            )
            raise ValueError(msg)

        # Reject embedded value-object contradictions (#687) *before* the sql_source and
        # cascade-without-crud checks, so the value-object message wins. The compiler only
        # warn!s on the hand-authored `embedded` + source form — the SDK must make it
        # unreachable, and a value object can never originate a cascade.
        if embedded and sql_source is not None:
            msg = (
                f"@fraiseql.type on {c.__name__!r}: embedded=True declares a value object with "
                f"no backing view, so it cannot be combined with sql_source={sql_source!r}. "
                "An embedded type declares no source; remove sql_source or drop embedded=True."
            )
            raise ValueError(msg)
        if embedded and (key_fields is not None or extends):
            msg = (
                f"@fraiseql.type on {c.__name__!r}: embedded=True declares a value object, which "
                "has no identity of its own, so it cannot be a federation entity "
                f"({'key_fields' if key_fields is not None else 'extends=True'}). "
                "Key the parent entity instead; the value object travels inside it."
            )
            raise ValueError(msg)
        if embedded and cascade:
            msg = (
                f"@fraiseql.type on {c.__name__!r}: embedded=True declares a value object, which "
                "cannot originate a cascade, so it cannot be combined with cascade=True. "
                "A cascade originates from a keyed entity's mutation, never a value object."
            )
            raise ValueError(msg)

        # Validate the @subscribable opt-in + its pre-image flag (#366).
        _validate_subscribable(
            subscribable_tables, subscribable_pre_image, f"@fraiseql.type on {c.__name__!r}"
        )

        # Validate sql_source if provided
        if sql_source is not None:
            _validate_sql_identifier(sql_source, "sql_source", f"@fraiseql.type on {c.__name__!r}")

        # Validate cascade without crud
        if cascade and not crud:
            msg = (
                f"@fraiseql.type on {c.__name__!r}: cascade=True has no effect "
                "without crud=True (or a list of CRUD operations)."
            )
            raise ValueError(msg)

        # Validate plural_name without crud
        if plural_name is not None and not crud:
            msg = (
                f"@fraiseql.type on {c.__name__!r}: plural_name= has no effect "
                "without crud=True (or a list of CRUD operations)."
            )
            raise ValueError(msg)

        # Validate plural_name is a valid identifier
        if plural_name is not None:
            _validate_sql_identifier(
                plural_name, "plural_name", f"@fraiseql.type on {c.__name__!r}"
            )

        _validate_relationships(relationships, f"@fraiseql.type on {c.__name__!r}")

        # Register type with schema registry
        SchemaRegistry.register_type(
            name=c.__name__,
            fields=fields,
            description=c.__doc__,
            implements=implements or [],
            relay=relay,
            requires_role=requires_role,
            sql_source=sql_source,
            key_fields=key_fields,
            extends=extends,
            shareable=shareable,
            subscribable_tables=subscribable_tables,
            subscribable_pre_image=subscribable_pre_image,
            embedded=embedded,
            relationships=relationships,
            subscription_policy=subscription_policy,
            periods=periods,
        )

        # Generate CRUD operations if requested
        if crud:
            from fraiseql.crud import generate_crud_operations  # noqa: PLC0415

            resolved_source = sql_source or f"v_{_pascal_to_snake(c.__name__)}"
            generate_crud_operations(
                type_name=c.__name__,
                fields=fields,
                crud=crud,
                sql_source=resolved_source,
                cascade=cascade,
                plural_name=plural_name,
            )

        # Return original class unmodified (no runtime behavior)
        return c

    # Support both @type and @type(...)
    if cls is None:
        # Called with arguments: @type(implements=["Node"]) or @type(relay=True)
        return decorator
    # Called without arguments: @type
    return decorator(cls)


# `@query` returns the function it decorates; `@query(...)` returns a decorator that does.
@overload
def query[F: FunctionType](func: F, /) -> F: ...


@overload
def query[F: FunctionType](func: None = None, /, **config_kwargs: Any) -> Callable[[F], F]: ...


def query[F: FunctionType](func: F | None = None, **config_kwargs: Any) -> F | Callable[[F], F]:
    """Decorator to mark a function as a GraphQL query.

    This decorator registers the function with the schema registry for JSON export.
    NO runtime behavior - only used for schema compilation.

    Args:
        func: Python function with type annotations
        **config_kwargs: Configuration options. Common keys:

            - ``sql_source``: override the default SQL view/table name.
            - ``exclude_inject_defaults``: list of ``[inject_defaults]`` keys this query
              opts out of — e.g. ``["tenant_id"]`` on global reference data. Each must
              name a default that would otherwise apply.
            - ``auto_params``: dict of ``{limit, offset, where, order_by}`` booleans,
              or ``True`` to enable all.
            - ``jsonb_column``: the column the query's rows hold their document in. The
              runtime reads ``"data"``, the default, so omit it: the compiler refuses another
              name. A view whose document column has another name exposes it as ``data``.
            - ``pagination_order``: the column that orders this query's ``LIMIT``/``OFFSET``
              pages, or ``"none"`` to keep a self-ordering view's own ``ORDER BY``. Omit it
              and the compiler derives the entity identity, which is what almost every
              query wants — see ``docs/features/pagination.md``. Validated by the compiler
              (it is interpolated into ``ORDER BY``) rather than here, so there is one
              statement of the rule rather than two.
            - ``function``: back this root field with a declared ``@fraiseql.function``
              whose trigger is ``"request:query"``, instead of a ``sql_source`` (#1329).
              The name is the function's, carried verbatim — it is the module file stem.
              Mutually exclusive with ``sql_source``, and everything that lowers into SQL
              (``relay``, ``count``, ``inject``, ``pagination_order``, ``auto_params``…)
              is refused beside it by the compiler, which is the one place both the query
              and the function declaration are visible. An invocation costs ~5-8 ms on top
              of whatever the function does, so it is for computation SQL cannot express.

    Returns:
        The original function (unmodified)

    Examples:
        >>> @fraiseql.query(sql_source="v_user")
        ... def users(limit: int = 10, offset: int = 0) -> list[User]:
        ...     '''Get all users.'''
        ...     pass

        This generates JSON:
        {
            "name": "users",
            "return_type": "User",
            "returns_list": true,
            "nullable": false,
            "arguments": [
                {"name": "limit", "type": "Int", "nullable": false, "default": 10},
                {"name": "offset", "type": "Int", "nullable": false, "default": 0}
            ],
            "sql_source": "v_user"
        }

    Notes:
        - Function must have type annotations for all parameters and return type
        - Pass configuration as decorator arguments: @query(sql_source="v_user")
        - Returns list[T] for list queries
        - Returns T | None for nullable results
    """

    def decorator(f: F) -> F:  # noqa: PLR0912 — each branch validates a distinct query config parameter
        # Extract function signature
        signature = extract_function_signature(f)

        # Work with a local copy so we can safely modify it
        cfg = dict(config_kwargs)

        # REST annotation validation — fail fast at authoring time
        _validate_rest_annotations(cfg, f"@fraiseql.query on {f.__name__!r}", "GET")

        # #966's actor allow-list, on the surface the executor gates. Validated here, not
        # passed through: `**config_kwargs` would have carried a misspelt token all the
        # way to `fraiseql compile`, and a security gate that fails late fails after the
        # author has stopped looking (#1123).
        _validate_requires_actor(cfg.get("requires_actor"), f"@fraiseql.query on {f.__name__!r}")
        _validate_expose(cfg.get("expose"), f"@fraiseql.query on {f.__name__!r}")

        # sql_source validation — block injection at authoring time
        if sql_source := cfg.get("sql_source"):
            _validate_sql_identifier(sql_source, "sql_source", f"@fraiseql.query on {f.__name__!r}")

        # Inject validation — fail fast at authoring time
        _apply_inject_config(cfg, signature, "@fraiseql.query", f.__name__)

        # cache_ttl_seconds validation — fail fast at authoring time
        if (ttl := cfg.get("cache_ttl_seconds")) is not None:
            if not isinstance(ttl, int):
                msg = (
                    f"@fraiseql.query cache_ttl_seconds= on {f.__name__!r} must be a "
                    f"non-negative integer (got {ttl!r})."
                )
                raise TypeError(msg)
            if ttl < 0:
                msg = (
                    f"@fraiseql.query cache_ttl_seconds= on {f.__name__!r} must be a "
                    f"non-negative integer (got {ttl!r})."
                )
                raise ValueError(msg)

        # additional_views validation — fail fast at authoring time
        if (av := cfg.get("additional_views")) is not None:
            if not isinstance(av, list):
                msg = (
                    f"@fraiseql.query additional_views= on {f.__name__!r} must be a list "
                    f"(got {av.__class__.__name__!r})."
                )
                raise TypeError(msg)
            for entry in av:
                if not isinstance(entry, str) or not _IDENTIFIER_RE.match(entry):
                    msg = (
                        f"@fraiseql.query additional_views= on {f.__name__!r}: "
                        f"entry {entry!r} is not a valid SQL identifier. "
                        "Use only letters, digits, and underscores (must start with a letter "
                        "or underscore)."
                    )
                    raise ValueError(msg)

        _validate_rest_stream(cfg, signature, f"@fraiseql.query on {f.__name__!r}")

        # deprecated= → deprecation={reason: ...}
        if "deprecated" in cfg:
            cfg["deprecation"] = {"reason": cfg.pop("deprecated")}

        # auto_params=True → expand to all-true dict
        if cfg.get("auto_params") is True:
            cfg["auto_params"] = {"where": True, "order_by": True, "limit": True, "offset": True}

        # Relay validation — fail fast at authoring time
        if cfg.get("relay"):
            if not signature["return_type"]["is_list"]:
                msg = (
                    f"@fraiseql.query relay=True on {f.__name__!r} requires a list return type "
                    f"(got {signature['return_type']['type']!r}). "
                    "Relay connections only apply to list queries."
                )
                raise ValueError(msg)
            if not cfg.get("sql_source"):
                msg = (
                    f"@fraiseql.query relay=True on {f.__name__!r} requires sql_source to be set. "
                    "The compiler needs the view name to derive the cursor column."
                )
                raise ValueError(msg)
            # Strip limit/offset from auto_params — relay uses first/after/last/before instead
            if "auto_params" in cfg:
                ap = dict(cfg["auto_params"])
                ap.pop("limit", None)
                ap.pop("offset", None)
                cfg["auto_params"] = ap

        # Register query with schema registry
        # description= in cfg overrides the docstring
        description = cfg.pop("description", f.__doc__)
        SchemaRegistry.register_query(
            name=f.__name__,
            return_type=signature["return_type"]["type"],
            returns_list=signature["return_type"]["is_list"],
            nullable=signature["return_type"]["nullable"],
            arguments=signature["arguments"],
            description=description,
            **cfg,
        )

        # Return original function unmodified
        return f

    # Support both @query and @query(...)
    if func is None:
        # Called with arguments: @query(sql_source="...")
        return decorator
    # Called without arguments: @query
    return decorator(func)


# `@mutation` returns the function it decorates; `@mutation(...)` returns a decorator that
# does.
@overload
def mutation[F: FunctionType](func: F, /) -> F: ...


@overload
def mutation[F: FunctionType](func: None = None, /, **config_kwargs: Any) -> Callable[[F], F]: ...


def mutation[F: FunctionType](func: F | None = None, **config_kwargs: Any) -> F | Callable[[F], F]:
    """Decorator to mark a function as a GraphQL mutation.

    This decorator registers the function with the schema registry for JSON export.
    NO runtime behavior - only used for schema compilation.

    Args:
        func: Python function with type annotations
        **config_kwargs: Configuration options (sql_source, operation, etc.)

    Returns:
        The original function (unmodified)

    Examples:
        >>> @fraiseql.mutation(sql_source="fn_create_user", operation="CREATE")
        ... def create_user(name: str, email: str) -> User:
        ...     '''Create a new user.'''
        ...     pass

        This generates JSON:
        {
            "name": "create_user",
            "return_type": "User",
            "returns_list": false,
            "nullable": false,
            "arguments": [
                {"name": "name", "type": "String", "nullable": false},
                {"name": "email", "type": "String", "nullable": false}
            ],
            "sql_source": "fn_create_user",
            "operation": "CREATE"
        }

    Notes:
        - Function must have type annotations for all parameters and return type
        - Pass configuration as decorator arguments: @mutation(sql_source="...", operation="CREATE")
        - operation: CREATE, UPDATE, DELETE, or CUSTOM
        - function: answer this mutation with a declared ``@fraiseql.function`` whose
          trigger is ``"request:mutation"``, instead of a ``sql_source``. The mutation's
          own gates run first; the function then writes through ``fraiseql_query`` as
          the caller, and its answer is the mutation's data. The compiler refuses the
          settings of a SQL write (``sql_source``, ``operation``, ``cascade``,
          ``invalidates_*``…) beside it.
        - changelog: bool (default true). Set ``changelog=False`` to opt this single
          mutation out of the Change-Spine in-transaction change-log outbox while the
          rest of the schema keeps logging. Omitting it leaves the key out of the JSON,
          and the compiler defaults it to true (a row is written only when the global
          ``[changelog]`` switch and this per-mutation flag are both on).
        - changelog_pre_image: bool (default false). Set ``changelog_pre_image=True`` to
          also record the changed entity's pre-image (before-state) into the Change-Spine
          ``object_data_before`` column, alongside the after-state in ``object_data`` —
          sourced from an optional ``entity_before`` on the mutation's
          ``app.mutation_response``. For audit-sensitive mutations that need an inline
          Debezium-style ``{before, after}``; off by default (after-image only).
        - retry_on_abort: bool (default true: follow the server). Set
          ``retry_on_abort=False`` for a function with an effect outside its transaction
          (a ``dblink`` or ``pg_background`` call, a ``nextval``, a call to another
          system): the server then runs the mutation once even when its
          ``[transaction_retry]`` policy would run an aborted transaction again, and so
          runs any batch holding it once. Omitting it leaves the key out of the JSON.
        - input_style: "flatten" (default) or "jsonb". Orthogonal to ``operation``:
          set ``input_style="jsonb"`` so a backend using the single-``jsonb``-wrapper
          convention (``fn(input_payload jsonb, …)``) can register the real DML verb
          (CREATE/DELETE/CUSTOM) instead of being forced to UPDATE purely to opt into
          single-JSONB input passing — the Change Spine then records the true
          modification_type. Omitting it leaves the key out of the JSON, and the
          compiler defaults it to "flatten" (today's positional-column behavior).

    Database support:
        - PostgreSQL: full support
        - MySQL: full support
        - SQL Server: full support
        - SQLite: NOT supported — the server returns FraiseQLError::Unsupported at runtime.
          Use PostgreSQL for any schema containing mutations.

    See Also:
        https://fraiseql.dev/docs/database-compatibility
    """

    def decorator(f: F) -> F:
        # Extract function signature
        signature = extract_function_signature(f)

        # Work with a local copy so we can safely modify it
        cfg = dict(config_kwargs)

        # REST annotation validation — fail fast at authoring time
        _validate_rest_annotations(cfg, f"@fraiseql.mutation on {f.__name__!r}", "POST")

        # #966's actor allow-list, on the surface the executor gates. Validated here, not
        # passed through: `**config_kwargs` would have carried a misspelt token all the
        # way to `fraiseql compile`, and a security gate that fails late fails after the
        # author has stopped looking (#1123).
        _validate_requires_actor(cfg.get("requires_actor"), f"@fraiseql.mutation on {f.__name__!r}")
        _validate_expose(cfg.get("expose"), f"@fraiseql.mutation on {f.__name__!r}")

        # sql_source validation — block injection at authoring time
        if sql_source := cfg.get("sql_source"):
            _validate_sql_identifier(
                sql_source, "sql_source", f"@fraiseql.mutation on {f.__name__!r}"
            )

        # Inject validation — fail fast at authoring time
        _apply_inject_config(cfg, signature, "@fraiseql.mutation", f.__name__)

        # deprecated= → deprecation={reason: ...}
        if "deprecated" in cfg:
            cfg["deprecation"] = {"reason": cfg.pop("deprecated")}

        # invalidates_fact_tables validation — fail fast at authoring time
        if (ift := cfg.get("invalidates_fact_tables")) is not None:
            if not isinstance(ift, list):
                msg = (
                    f"@fraiseql.mutation invalidates_fact_tables= on {f.__name__!r} "
                    f"must be a list (got {ift.__class__.__name__!r})."
                )
                raise TypeError(msg)
            for entry in ift:
                if not isinstance(entry, str) or not _IDENTIFIER_RE.match(entry):
                    msg = (
                        f"@fraiseql.mutation invalidates_fact_tables= on {f.__name__!r}: "
                        f"entry {entry!r} is not a valid SQL identifier. "
                        "Use only letters, digits, and underscores (must start with a "
                        "letter or underscore)."
                    )
                    raise ValueError(msg)

        # invalidates_views validation — fail fast at authoring time
        if (iv := cfg.get("invalidates_views")) is not None:
            if not isinstance(iv, list):
                msg = (
                    f"@fraiseql.mutation invalidates_views= on {f.__name__!r} "
                    f"must be a list (got {iv.__class__.__name__!r})."
                )
                raise TypeError(msg)
            for entry in iv:
                if not isinstance(entry, str) or not _IDENTIFIER_RE.match(entry):
                    msg = (
                        f"@fraiseql.mutation invalidates_views= on {f.__name__!r}: "
                        f"entry {entry!r} is not a valid SQL identifier. "
                        "Use only letters, digits, and underscores (must start with a "
                        "letter or underscore)."
                    )
                    raise ValueError(msg)

        # changelog= validation — fail fast at authoring time
        _validate_changelog(cfg, f"@fraiseql.mutation on {f.__name__!r}")

        # changelog_pre_image= validation — fail fast at authoring time
        _validate_changelog_pre_image(cfg, f"@fraiseql.mutation on {f.__name__!r}")

        # input_style= validation — fail fast at authoring time
        _validate_input_style(cfg, f"@fraiseql.mutation on {f.__name__!r}")

        # retry_on_abort= validation — fail fast at authoring time
        _validate_retry_on_abort(cfg, f"@fraiseql.mutation on {f.__name__!r}")

        # cascade_source= validation — fail fast at authoring time (#1391)
        _validate_cascade_source(cfg, f"@fraiseql.mutation on {f.__name__!r}")

        # success_fields= → the payload fields the compiler adds (#1397)
        _convert_success_fields(cfg, f"@fraiseql.mutation on {f.__name__!r}")

        # Register mutation with schema registry
        # description= in cfg overrides the docstring
        description = cfg.pop("description", f.__doc__)
        SchemaRegistry.register_mutation(
            name=f.__name__,
            return_type=signature["return_type"]["type"],
            returns_list=signature["return_type"]["is_list"],
            nullable=signature["return_type"]["nullable"],
            arguments=signature["arguments"],
            description=description,
            **cfg,
        )

        # Return original function unmodified
        return f

    # Support both @mutation and @mutation(...)
    if func is None:
        # Called with arguments: @mutation(sql_source="...")
        return decorator
    # Called without arguments: @mutation
    return decorator(func)


# `@error` returns the class it decorates; `@error(...)` returns a decorator that does.
@overload
def error[T](cls: builtins.type[T], /) -> builtins.type[T]: ...


@overload
def error[T](
    cls: None = None, /, *, shareable: bool = False
) -> Callable[[builtins.type[T]], builtins.type[T]]: ...


def error[T](
    cls: builtins.type[T] | None = None,
    *,
    shareable: bool = False,
) -> builtins.type[T] | Callable[[builtins.type[T]], builtins.type[T]]:
    """Decorator to mark a Python class as a GraphQL error type.

    Like @type, but sets is_error=True in the schema output. Error types are
    returned by mutations when an operation fails, and their fields are populated
    from the mutation_response.metadata JSONB column.

    Args:
        cls: Python class with type annotations
        shareable: Mark this error a federation ``@shareable`` value type, so two
            subgraphs can both define the identical error (e.g. a shared
            ``MutationError`` returned by every mutation result union) without an
            Apollo ``INVALID_FIELD_SHARING`` composition error. See
            ``@fraiseql.type(shareable=...)``.

    Returns:
        The original class (unmodified)

    Examples:
        >>> @fraiseql.error
        ... class UserNotFound:
        ...     '''Error when user lookup fails.'''
        ...     message: str
        ...     code: str

        >>> @fraiseql.error(shareable=True)
        ... class MutationError:
        ...     '''Shared across subgraphs.'''
        ...     message: str
    """

    def decorator(c: builtins.type[T]) -> builtins.type[T]:
        cast("Any", c).__fraiseql_type__ = True
        fields = extract_field_info(c)
        SchemaRegistry.register_type(
            name=c.__name__,
            fields=fields,
            description=c.__doc__,
            is_error=True,
            shareable=shareable,
        )
        return c

    # Support both @error and @error(shareable=True).
    if cls is None:
        return decorator
    return decorator(cls)


def enum[E: PythonEnum](cls: builtins.type[E]) -> builtins.type[E]:
    """Decorator to mark a Python enum as a GraphQL enum.

    This decorator registers the enum with the schema registry for JSON export.
    NO runtime behavior - only used for schema compilation.

    Args:
        cls: Python Enum class

    Returns:
        The original enum class (unmodified)

    Examples:
        >>> @fraiseql.enum
        ... class OrderStatus(Enum):
        ...     '''Status of an order.'''
        ...     PENDING = "pending"
        ...     PROCESSING = "processing"
        ...     SHIPPED = "shipped"
        ...     DELIVERED = "delivered"

        This generates JSON:
        {
            "name": "OrderStatus",
            "description": "Status of an order.",
            "values": [
                {"name": "PENDING", "value": "pending"},
                {"name": "PROCESSING", "value": "processing"},
                {"name": "SHIPPED", "value": "shipped"},
                {"name": "DELIVERED", "value": "delivered"}
            ]
        }

    Notes:
        - Class must inherit from enum.Enum
        - The GraphQL members are the member names, and each member is stored as its
          ``.value``, a ``str`` or an ``int``, as Python's own serializers write it: a
          request names ``SHIPPED``, the database stores and compares ``"shipped"``, and a
          stored ``"shipped"`` is served as ``SHIPPED``; ``LOW = 1`` is stored as ``1``. An
          ``auto()`` member is stored as the integer it is (``1``, ``2``), which depends on
          the members' order; a ``StrEnum`` with ``auto()`` stores the lowercase names. A
          member whose value is its name is stored as its name. Any other value (a float,
          a bool, a tuple, ``None``) is refused here.
        - Use docstrings on the class for descriptions
        - Use `deprecated` marker function for deprecated values
    """
    # Validate that cls is an Enum
    if not issubclass(cls, PythonEnum):
        raise TypeError(f"@enum can only be applied to Enum classes, got {cls.__name__}")

    # Extract enum values
    values = []
    for member in cls:
        value_info: dict[str, Any] = {"name": member.name}
        value = member.value
        # `bool` is an `int` in Python and `True` is not `1` in JSON, so it is refused too.
        if isinstance(value, bool) or not isinstance(value, (str, int)):
            raise TypeError(
                f"{cls.__name__}.{member.name} = {value!r}: an enum member is stored as its "
                "value, which must be a str or an int (SHIPPED = 'shipped', LOW = 1)"
            )
        if value != member.name:
            value_info["value"] = value

        # Check for deprecation (can be set via class attribute)
        if hasattr(member, "_deprecated"):
            deprecated_info = member._deprecated
            value_info["deprecated"] = {"reason": deprecated_info}

        values.append(value_info)

    # Register enum with schema registry
    SchemaRegistry.register_enum(
        name=cls.__name__,
        values=values,
        description=cls.__doc__,
    )

    # Return original class unmodified
    return cls


def interface[T](cls: builtins.type[T]) -> builtins.type[T]:
    """Decorator to mark a Python class as a GraphQL interface.

    This decorator registers the class with the schema registry for JSON export.
    NO runtime behavior - only used for schema compilation.

    Interfaces define a common set of fields that multiple object types can implement.
    Per GraphQL spec §3.7, interfaces enable polymorphic queries.

    Args:
        cls: Python class with type annotations

    Returns:
        The original class (unmodified)

    Examples:
        >>> @fraiseql.interface
        ... class Node:
        ...     '''An object with a globally unique ID.'''
        ...     id: str

        >>> @fraiseql.type(implements=["Node"])
        ... class User:
        ...     id: str
        ...     name: str

        This generates JSON:
        {
            "interfaces": [{
                "name": "Node",
                "fields": [{"name": "id", "type": "ID", "nullable": false}],
                "description": "An object with a globally unique ID."
            }],
            "types": [{
                "name": "User",
                "fields": [...],
                "implements": ["Node"]
            }]
        }

    Notes:
        - Class must have type annotations for all fields
        - All implementing types must have the same fields (validated at compile time)
    """
    # Extract field information from class annotations
    fields = extract_field_info(cls)

    # Register interface with schema registry
    SchemaRegistry.register_interface(
        name=cls.__name__,
        fields=fields,
        description=cls.__doc__,
    )

    # Return original class unmodified (no runtime behavior)
    return cls


_OUTPUT_ONLY_FIELD_OPTIONS = frozenset(
    {
        "requires_scope",
        "on_deny",
        "computed",
        "vector_config",
        "vector_distance",
        "scoped_like_parent",
        "federation",
    }
)


def input[T](cls: builtins.type[T]) -> builtins.type[T]:
    """Decorator to mark a Python class as a GraphQL input object.

    This decorator registers the class with the schema registry for JSON export.
    NO runtime behavior - only used for schema compilation.

    Args:
        cls: Python class with type annotations

    Returns:
        The original class (unmodified)

    Examples:
        >>> @fraiseql.input
        ... class CreateUserInput:
        ...     '''Input for creating a new user.'''
        ...     name: str
        ...     email: str
        ...     role: str = "user"

        This generates JSON:
        {
            "name": "CreateUserInput",
            "description": "Input for creating a new user.",
            "fields": [
                {"name": "name", "type": "String", "nullable": false},
                {"name": "email", "type": "String", "nullable": false},
                {"name": "role", "type": "String", "nullable": false, "default": "user"}
            ]
        }

    Notes:
        - Class must have type annotations for all fields
        - Supports nullable types via | None syntax
        - Supports default values
        - Use docstrings on the class for descriptions
    """
    if declared := _declared_periods(cls):
        msg = (
            f"@fraiseql.input {cls.__name__}.{declared[0][0]}: a period's flags are computed "
            "when a row is read; an input object takes no period"
        )
        raise TypeError(msg)

    # Extract field information from class annotations
    field_info = extract_field_info(cls, input_fields=True)

    # Convert to list format with default values
    fields = []
    for field_name, info in field_info.items():
        field: dict[str, Any] = {
            "name": field_name,
            "type": info["type"],
            "nullable": info["nullable"],
        }

        # An input field takes a deprecation and a description from its
        # Annotated fraiseql.field(...) config. Every other option configures an
        # output field; refuse it rather than export a field without it (#1447).
        unsupported = sorted(set(info) & _OUTPUT_ONLY_FIELD_OPTIONS)
        if unsupported:
            msg = (
                f"@fraiseql.input {cls.__name__}.{field_name}: "
                f"{', '.join(unsupported)} applies to output fields only; an input field "
                "takes deprecated= and description="
            )
            raise TypeError(msg)
        # `localized` (#1513) is an input option too: the value is coerced to a locale map.
        for key in ("deprecated", "description", "localized", "validation_rules"):
            if key in info:
                field[key] = info[key]

        # Check for default value
        if hasattr(cls, field_name):
            default_val = getattr(cls, field_name)
            # Only set default if it's not a descriptor or method
            if not callable(default_val) and not isinstance(default_val, property):
                field["default"] = default_val

        fields.append(field)

    # Register input with schema registry
    SchemaRegistry.register_input(
        name=cls.__name__,
        fields=fields,
        description=cls.__doc__,
    )

    # Return original class unmodified
    return cls


# `@subscription` returns the function it decorates; `@subscription(...)` returns a
# decorator that does.
@overload
def subscription[F: FunctionType](func: F, /) -> F: ...


@overload
def subscription[F: FunctionType](
    func: None = None,
    /,
    *,
    entity_type: str | None = None,
    topic: str | None = None,
    filter: dict[str, Any] | None = None,
    fields: list[str] | None = None,
    deprecated: bool | str | None = None,
) -> Callable[[F], F]: ...


def subscription[F: FunctionType](  # noqa: PLR0913 — public API; all parameters are meaningful
    func: F | None = None,
    *,
    entity_type: str | None = None,
    topic: str | None = None,
    filter: dict[str, Any] | None = None,
    fields: list[str] | None = None,
    deprecated: bool | str | None = None,
) -> F | Callable[[F], F]:
    """Decorator to mark a function as a GraphQL subscription.

    This decorator registers the function with the schema registry for JSON export.
    NO runtime behavior - only used for schema compilation.

    Subscriptions in FraiseQL are compiled projections of database events.
    They are sourced from LISTEN/NOTIFY or CDC, not resolver-based.

    An event is narrowed with ``filter``, which maps the subscription's own arguments
    onto JSON paths in the event payload. There is no ``operation`` filter and no
    ``**config_kwargs``: the runtime has no DML-verb member, so passing one used to
    fail the whole document at ``fraiseql compile`` rather than filter anything, and
    the catch-all is what carried it there (#1024).

    Args:
        func: Python function with type annotations
        entity_type: Entity type being subscribed to (defaults to return type)
        topic: Optional topic/channel name for filtering events
        filter: Optional ``{"conditions": [{"argument": ..., "path": ...}]}`` mapping
            arguments onto JSON paths in the event payload
        fields: Optional subset of event fields to project; all fields if omitted
        deprecated: ``True``, or the reason as a string

    Returns:
        The original function (unmodified)

    Examples:
        >>> @fraiseql.subscription(entity_type="Order", topic="order_created")
        ... def order_created(user_id: str | None = None) -> Order:
        ...     '''Subscribe to new orders.'''
        ...     pass

        This generates JSON:
        {
            "name": "orderCreated",
            "return_type": "Order",
            "arguments": [
                {"name": "userId", "type": "String", "nullable": true}
            ],
            "topic": "order_created"
        }

        >>> @fraiseql.subscription(
        ...     filter={"conditions": [{"argument": "userId", "path": "$.id"}]},
        ... )
        ... def user_updated(user_id: str | None = None) -> User:
        ...     '''Subscribe to updates for one user.'''
        ...     pass

    Notes:
        - Function must have type annotations for all parameters and return type
        - Return type determines the entity being subscribed to
        - Use topic to filter events to specific channels
        - Use filter to narrow events by their payload
        - Arguments become subscription filters (compiled, not resolved)
    """

    def decorator(f: F) -> F:
        # Extract function signature
        signature = extract_function_signature(f)

        # Determine entity type from return type or explicit parameter
        resolved_entity_type = entity_type or signature["return_type"]["type"]

        # Register subscription with schema registry
        SchemaRegistry.register_subscription(
            name=f.__name__,
            entity_type=resolved_entity_type,
            arguments=signature["arguments"],
            description=f.__doc__,
            topic=topic,
            filter=filter,
            fields=fields,
            deprecated=deprecated,
        )

        # Return original function unmodified
        return f

    # Support both @subscription and @subscription(...)
    if func is None:
        # Called with arguments: @subscription(entity_type="Order")
        return decorator
    # Called without arguments: @subscription
    return decorator(func)


def source[F: FunctionType](  # noqa: PLR0913 — public API; all parameters are meaningful
    *,
    schedule: str,
    timezone: str | None = None,
    function: str | None = None,
    cursor: str | None = None,
    enabled: bool = True,
    run_as: dict[str, Any] | None = None,
    **options: Any,
) -> Callable[[F], F]:
    """Decorator to register a scheduled ingress source (#573).

    A source is the dual of an observer: on a cron ``schedule`` it fires a Deno
    connector that pulls from an external system and drives results into the
    database via mutations, resuming from a durable cursor. NO runtime behavior —
    only used for schema compilation.

    The decorated function's name is the source name (the durable-cursor row and
    advisory-lease key); the bound ``function`` defaults to the same name.

    Args:
        schedule: POSIX cron expression the source polls on (e.g. ``"*/5 * * * *"``).
        timezone: The IANA timezone ``schedule`` is read in (e.g. ``"Europe/Paris"``).
            Absent: UTC.
        function: The bound Deno connector name; defaults to the source name.
        cursor: Optional distinct cursor name (defaults to the source name).
        enabled: Whether the source is scheduled (default ``True``).
        run_as: Optional least-privilege authority ceiling (#573):
            ``{"roles": [...], "scopes": [...], "tenant": "..."}``. Absent ⇒
            fail-closed (the source's mutations are RLS/authz-denied).
            ``"static_enriched": {...}`` holds the enriched fields the identity
            presents to ``enrichment``-sourced reads (#1989).
        **options: Connector-specific options, opaque to the framework.

    Returns:
        The original function (unmodified).

    Examples:
        >>> @fraiseql.source(schedule="*/5 * * * *", run_as={"roles": ["ingest_writer"]})
        ... def poll_orders() -> None:
        ...     '''Every 5 minutes, ingest new orders.'''
    """

    def decorator(f: F) -> F:
        SchemaRegistry.register_source(
            name=f.__name__,
            schedule=schedule,
            timezone=timezone,
            function=function,
            cursor=cursor,
            enabled=enabled,
            run_as=run_as,
            options=options or None,
        )
        return f

    return decorator


_ADDITIVITY_KINDS = frozenset({"additive", "semi_additive", "delta", "non_additive"})
# The periods a fact table's row can stand for, finest first (#1794).
_GRAIN_BUCKETS = ("day", "week", "half_month", "month", "quarter", "semester", "year")


def _fact_table_inject(
    table_name: str,
    inject: dict[str, str] | None,
    denormalized_filters: list[dict[str, Any]] | None,
    row_scope: str | None,
) -> dict[str, dict[str, str]]:
    """Validate ``fact_table(inject=)`` and return it in its structured wire form (#1800).

    Raises:
        TypeError: If ``inject=`` is not a dict.
        ValueError: An entry the server cannot honour: not ``jwt:<claim>``, a column that
            is not a denormalized filter, or a declaration beside ``row_scope``.
    """
    if not inject:
        return {}
    context = f"fraiseql.fact_table({table_name!r})"
    if not isinstance(inject, dict):
        msg = f"{context}: inject= must be a dict (got {inject.__class__.__name__!r})."
        raise TypeError(msg)
    if row_scope is not None:
        msg = (
            f"{context}: row_scope={row_scope!r} (the relation filters its own rows) and "
            "inject= (the server filters them): declare one."
        )
        raise ValueError(msg)
    _validate_inject(inject, set(), context)
    filters = sorted(f["name"] for f in denormalized_filters or [])
    for column, source in inject.items():
        if source.startswith("jwt_optional:"):
            msg = (
                f"{context}: inject source {source!r} for column {column!r} is optional, "
                "but it filters rows and an absent claim cannot; use "
                f"'jwt:{source.split(':', 1)[1]}'."
            )
            raise ValueError(msg)
        if column not in filters:
            msg = (
                f"{context}: inject column {column!r} is not one of its "
                f"denormalized_filters {filters!r}."
            )
            raise ValueError(msg)
    return {
        column: {"source": "jwt", "claim": source.split(":", 1)[1]}
        for column, source in inject.items()
    }


def fact_table(  # noqa: PLR0913 — public API; all parameters are meaningful
    table_name: str,
    *,
    measures: list[dict[str, Any]],
    dimensions: dict[str, Any] | None = None,
    denormalized_filters: list[dict[str, Any]] | None = None,
    type_name: str | None = None,
    row_scope: str | None = None,
    inject: dict[str, str] | None = None,
    native_dimension_mapping: dict[str, str] | None = None,
    grain: dict[str, str] | None = None,
) -> None:
    """Declare a fact table: what its ``<name>_aggregate`` and ``<name>_window`` roots read (#1797).

    The entry is the one the Go (``NewFactTable``) and TypeScript (``registerFactTable``)
    SDKs emit. NO runtime behavior — only used for schema compilation, which validates the
    rest (a linked type's fields, measure additivity, native mappings, hierarchies).

    Args:
        table_name: The relation, ``tf_<name>``; its roots are ``<name>_aggregate`` and
            ``<name>_window``.
        measures: Aggregatable columns: ``{"name", "sql_type", "nullable"}``, an optional
            ``"additivity"`` (``{"kind": "additive" | "semi_additive" | "delta" |
            "non_additive", ...}``) for a measure not additive over time, and an optional
            ``"column"``, the SQL column the measure is stored in when it is not ``name``.
            The measure is published as ``name`` and typed by its ``sql_type`` either way.
        dimensions: The JSONB dimensions column: ``{"name", "paths": [{"name", "json_path",
            "data_type"}]}``. Only declared paths are readable: a query that names any
            other key is refused. Absent: column ``data``, no declared paths, so the table
            serves its measures and flat columns only.
        denormalized_filters: Flat columns to filter and bucket by: ``{"name", "sql_type",
            "indexed"}``, and an optional ``"hierarchy"`` naming the hierarchy an ``ltree``
            path column belongs to.
        type_name: The type the fact table is read as: its measures, filters and dimension
            paths are fields of it, gated as a read of it.
        row_scope: ``"relation"`` when the relation filters its own rows by tenant, on a
            value the server sets per request (a ``current_setting(...)`` fed by a
            JWT-sourced session variable, never client input); the server then adds no
            tenant predicate. Required on a fact table read per tenant that no row policy
            scopes, unless ``inject`` scopes it.
        inject: Filters the server composes into every aggregate and window over the
            table (#1800): ``{column: "jwt:<claim>"}``, each column one of
            ``denormalized_filters``, equal to the caller's claim. Absent, the table inherits
            its linked type's ``inject_params``, when the type declares any. Not with
            ``row_scope``.
        native_dimension_mapping: Dimension paths stored as flat columns: ``{path: column}``.
            Each column must be a denormalized filter.
        grain: The period one row stands for, when the table is rolled up (#1794):
            ``{"column": "day", "bucket": "month"}``, ``column`` one of the ``date``
            ``denormalized_filters`` and ``bucket`` one of ``day``, ``week``,
            ``half_month``, ``month``, ``quarter``, ``semester`` or ``year``. A request
            that would split a row is refused: a bound on ``column`` that is not on a
            period boundary, or a ``groupBy`` bucket a row does not fall wholly inside.
            ``"edges_from": <table>`` names a fact table holding the same rows at a finer
            grain (#2343): a range that would split a row is then answered, for sums of
            additive measures, from this table's whole periods and that table's rows
            around them. The two tables must declare the same measures, filters,
            dimensions and gates, or the schema is refused when it is compiled.

    Raises:
        ValueError: A duplicate ``table_name``, a ``row_scope`` other than ``"relation"``,
            a measure whose additivity kind is unknown, an ``inject`` entry that is not
            ``"jwt:<claim>"`` on one of ``denormalized_filters``, or beside ``row_scope``,
            or a ``grain`` that is not ``{"column", "bucket"}`` with a known bucket and an
            optional non-empty ``edges_from``.

    Examples:
        >>> fraiseql.fact_table(
        ...     "tf_sales",
        ...     type_name="Sale",
        ...     measures=[{"name": "revenue", "sql_type": "numeric", "nullable": False}],
        ...     denormalized_filters=[{"name": "occurred_at", "sql_type": "date", "indexed": True}],
        ... )
    """
    if row_scope is not None and row_scope != "relation":
        raise ValueError(
            f"fraiseql.fact_table({table_name!r}): row_scope={row_scope!r} is not a mode; "
            "the only one is 'relation' (omit it to let the server scope the rows)"
        )
    inject_params = _fact_table_inject(table_name, inject, denormalized_filters, row_scope)
    if grain is not None and (
        not {"column", "bucket"} <= set(grain) <= {"column", "bucket", "edges_from"}
        or grain.get("bucket") not in _GRAIN_BUCKETS
        or (
            "edges_from" in grain
            and not (isinstance(grain["edges_from"], str) and grain["edges_from"])
        )
    ):
        raise ValueError(
            f"fraiseql.fact_table({table_name!r}): grain={grain!r} is not "
            '{"column": <date filter>, "bucket": <bucket>}, with an optional '
            '"edges_from": <fact table name>; the buckets are '
            f"{list(_GRAIN_BUCKETS)}"
        )
    for measure in measures:
        additivity = measure.get("additivity")
        if additivity is not None and additivity.get("kind") not in _ADDITIVITY_KINDS:
            raise ValueError(
                f"fraiseql.fact_table({table_name!r}): measure {measure.get('name')!r} has "
                f"additivity kind {additivity.get('kind')!r}; expected one of "
                f"{sorted(_ADDITIVITY_KINDS)}"
            )
    definition: dict[str, Any] = {"table_name": table_name}
    if type_name is not None:
        definition["type_name"] = type_name
    if row_scope is not None:
        definition["row_scope"] = row_scope
    if inject_params:
        definition["inject_params"] = inject_params
    definition["measures"] = measures
    definition["dimensions"] = (
        dimensions if dimensions is not None else {"name": "data", "paths": []}
    )
    definition["denormalized_filters"] = (
        denormalized_filters if denormalized_filters is not None else []
    )
    if native_dimension_mapping is not None:
        definition["native_dimension_mapping"] = native_dimension_mapping
    if grain is not None:
        definition["grain"] = dict(grain)
    SchemaRegistry.register_fact_table(definition)


def function[F: FunctionType](  # noqa: PLR0913 — public API; all parameters are meaningful
    *,
    trigger: str,
    runtime: str = "Deno",
    timeout_ms: int | None = None,
    run_as: dict[str, Any] | None = None,
    when: list[dict[str, Any]] | None = None,
    re_runnable: bool = False,
    retry: dict[str, Any] | None = None,
    timezone: str | None = None,
    operations: list[str] | None = None,
    env: list[str] | None = None,
) -> Callable[[F], F]:
    """Decorator to register a serverless function (#1325).

    A function runs out of band on a trigger — after a committed mutation, before
    one, on a cron schedule, or on an inbound event — in a WASM or Deno sandbox.
    NO runtime behavior here; the runtime is Rust. The decorated function's name is
    the function name **and the module file stem**: the server loads
    ``<module_dir>/<name>.<ext>``, so it is carried verbatim rather than camelCased
    like the rest of the SDK's names.

    ``module_dir`` and ``dlq_store`` are deliberately not parameters — they are
    deployment settings, owned by ``[functions]`` in ``fraiseql.toml``
    (``docs/architecture/config-vs-settings.md``).

    Args:
        trigger: e.g. ``"after:mutation:Order:update"``,
            ``"before:mutation:placeOrder"``, ``"cron:0 * * * *"``. ``after:mutation``
            matches the mutation's **return type**, not its name. ``"request:query"``
            (#1329) and ``"request:mutation"`` are the triggers that are not events: the
            function answers a root query or mutation field, and the binding is declared
            on that field (``@fraiseql.query(function=...)``,
            ``@fraiseql.mutation(function=...)``), not repeated here. A
            ``request:mutation`` function writes through ``fraiseql_query`` as its
            caller, so it takes no ``run_as``.
        runtime: ``"Deno"`` (JavaScript/TypeScript) or ``"Wasm"``.
        timeout_ms: Optional timeout override; defaults to 500ms for
            ``before:mutation`` and 5s otherwise.
        run_as: Optional authority ceiling for the function's ``fraiseql_query``
            writes (#594). Absent ⇒ fail-closed. ``{"user_id": "<uuid>"}`` sets what
            a mutation's ``jwt:sub`` inject receives (#1700), and
            ``{"static_enriched": {...}}`` the enriched fields the identity presents to
            ``enrichment``-sourced reads (#1989).
        when: Optional predicates (#597) evaluated on the row images before firing,
            e.g. ``[{"field": "status", "changed_to": "approved"}]``.
        re_runnable: Opt out of durable dispatch for work that is safe to re-run.
        retry: Optional per-function retry policy.
        timezone: The IANA timezone a ``cron:`` trigger's schedule is read in (e.g.
            ``"Europe/Paris"``). Absent: UTC. Refused on any other trigger.
        operations: The root queries and mutations the function sends through
            ``fraiseql_query``, by name. Absent: any operation. ``[]``: none. A document
            whose root field is not listed gets the answer an unknown field gets, and
            ``fraiseql compile`` refuses a name that is no query or mutation.
        env: The environment variables the function reads through ``env_var``. It
            reads one only when it declares it here **and** the operator grants it in
            ``FRAISEQL_FUNCTIONS_ALLOWED_ENV_VARS``. Absent: none. A
            ``before:mutation`` hook reads none, and ``fraiseql compile`` refuses the key
            on one.

    Returns:
        The original function (unmodified).

    Examples:
        >>> @fraiseql.function(
        ...     trigger="after:mutation:Order:update",
        ...     when=[{"field": "status", "changed_to": "approved"}],
        ... )
        ... def notify_approved() -> None:
        ...     "Runs from functions/notify_approved.ts when an order is approved."
    """

    def decorator(f: F) -> F:
        SchemaRegistry.register_function(
            name=f.__name__,
            trigger=trigger,
            runtime=runtime,
            timeout_ms=timeout_ms,
            run_as=run_as,
            when=when,
            re_runnable=re_runnable,
            retry=retry,
            timezone=timezone,
            operations=operations,
            env=env,
        )
        return f

    return decorator


def union[T](
    name: str | None = None,
    members: list[builtins.type] | None = None,
) -> Callable[[builtins.type[T]], builtins.type[T]]:
    """Decorator to mark a Python class as a GraphQL union type.

    Per GraphQL spec §3.10, unions represent a type that could be one of
    several object types. Unlike interfaces, unions don't define common fields.

    This decorator registers the union with the schema registry for JSON export.
    NO runtime behavior - only used for schema compilation.

    Args:
        name: Optional union name (defaults to class name)
        members: List of member type classes

    Returns:
        Decorator function

    Examples:
        >>> @fraiseql.type
        ... class User:
        ...     id: str
        ...     name: str

        >>> @fraiseql.type
        ... class Post:
        ...     id: str
        ...     title: str

        >>> @fraiseql.union(members=[User, Post])
        ... class SearchResult:
        ...     '''Result from a search query.'''
        ...     pass

        This generates JSON:
        {
            "name": "SearchResult",
            "description": "Result from a search query.",
            "member_types": ["User", "Post"]
        }

    Notes:
        - Union members must be @fraiseql.type decorated classes
        - The decorated class itself is just a marker (body is ignored)
        - Use docstrings on the class for descriptions
    """

    def decorator(cls: builtins.type[T]) -> builtins.type[T]:
        union_name = name if name is not None else cls.__name__

        # Extract member type names
        member_types: list[str] = [m.__name__ for m in members] if members else []

        # Register union with schema registry
        SchemaRegistry.register_union(
            name=union_name,
            member_types=member_types,
            description=cls.__doc__,
        )

        # Return original class unmodified (no runtime behavior)
        return cls

    return decorator


def scalar[S: "CustomScalar"](cls: builtins.type[S]) -> builtins.type[S]:
    """Decorator to register a custom scalar with the schema.

    This decorator registers the scalar globally so it can be:
    1. Used in type annotations
    2. Exported to schema.json
    3. Validated at runtime

    Args:
        cls: CustomScalar subclass

    Returns:
        The original class (unmodified)

    Raises:
        TypeError: If class doesn't inherit from CustomScalar
        ValueError: If scalar name is not unique or invalid

    Examples:
        >>> from fraiseql import CustomScalar, scalar

        >>> @scalar
        ... class Email(CustomScalar):
        ...     name = "Email"
        ...
        ...     def serialize(self, value):
        ...         return str(value)
        ...
        ...     def parse_value(self, value):
        ...         if "@" not in str(value):
        ...             raise ValueError("Invalid email")
        ...         return str(value)
        ...
        ...     def parse_literal(self, ast):
        ...         if hasattr(ast, 'value'):
        ...             return self.parse_value(ast.value)
        ...         raise ValueError("Invalid email literal")

    Usage in types:
        >>> @fraiseql.type
        ... class User:
        ...     id: int
        ...     email: Email  # Uses registered Email scalar
        ...     name: str

        >>> schema = fraiseql.export_schema("schema.json")
        >>> # schema contains: "custom_scalars": [{"name": "Email", ...}]

    Notes:
        - Decorator returns class unmodified (no runtime FFI)
        - Registration is global (per-process)
        - Name must be unique within schema
        - Scalar must be defined before @type that uses it
        - Classes can only be imported from fraiseql.scalars at runtime

    Validation is authoring-time only:
        ``serialize`` / ``parse_value`` / ``parse_literal`` run in *your* Python process,
        wherever you call them. They are **not** carried into ``schema.json`` and the
        FraiseQL server never runs them — it is a Rust runtime with no Python in it.

        Declarative rules are not a workaround: ``CompiledSchema.custom_scalars`` is not
        serialized, so the compiler's own scalar registry is dropped when the compiled
        schema is written, and nothing reads scalar rules back at runtime. The compiler
        refuses a scalar that declares ``validation_rules`` rather than accept a
        constraint it cannot honour.

        What registering a scalar *does* achieve is making the name known to the compiler,
        so ``email: Email`` resolves as a scalar rather than a reference to a type that
        does not exist. Enforce the constraint where the data lands — a PostgreSQL
        ``CHECK`` constraint or ``DOMAIN``, or the mutation's SQL function.
    """
    from fraiseql.scalars import (  # noqa: PLC0415 — circular import; deferred to runtime
        CustomScalar,
    )

    # Validate that cls is a CustomScalar subclass
    if not issubclass(cls, CustomScalar):
        raise TypeError(
            f"@scalar can only be applied to CustomScalar subclasses, got {cls.__name__}"
        )

    # Validate that cls has a name
    if not hasattr(cls, "name"):
        raise ValueError(f"CustomScalar {cls.__name__} must have a 'name' class attribute")

    scalar_name = cls.name
    if not isinstance(scalar_name, str) or not scalar_name:
        raise ValueError(f"CustomScalar name must be a non-empty string, got {scalar_name!r}")

    # Register with schema registry
    SchemaRegistry.register_scalar(
        name=scalar_name,
        scalar_class=cls,
        description=cls.__doc__,
    )

    return cls
