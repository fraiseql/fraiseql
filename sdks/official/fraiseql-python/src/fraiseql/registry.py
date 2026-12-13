"""Global schema registry for collecting types, queries, and mutations."""

from __future__ import annotations

import re
from typing import TYPE_CHECKING, Any, ClassVar

if TYPE_CHECKING:
    # `decorators` imports this module, so a runtime import here would be a cycle.
    # Only the annotation and `.to_dict()` are needed, the same arrangement `types.py`
    # uses for `FieldConfig`.
    from fraiseql.decorators import Relationship
    from fraiseql.period import Period

type SchemaElement = dict[str, Any]


def _subscribable_keys(tables: list[str] | None, pre_image: bool) -> dict[str, Any]:
    """The `@subscribable` keys a type emits, or nothing (#366).

    One concern, two nested conditions, lifted out of `register_type` so that adding a
    key there does not push the function past its branch budget — which is what it did
    when `relationships` arrived (#1266).

    Emitted only when there are tables, and `subscribable_pre_image` only when opted in,
    so a type using neither produces byte-identical JSON to a pre-#366 schema.
    """
    if not tables:
        return {}
    keys: dict[str, Any] = {"subscribable_tables": tables}
    if pre_image:
        keys["subscribable_pre_image"] = True
    return keys


def _period_keys(periods: list[tuple[str, Period]] | None) -> dict[str, Any]:
    """A type's ``periods`` key, its field names recased as the fields are; nothing when the
    type declares none."""
    if not periods:
        return {}
    return {
        "periods": [period.to_dict(attribute, _snake_to_camel) for attribute, period in periods]
    }


_CAMEL_RE = re.compile(r"(?<!^)(?=[A-Z])")
# Underscore boundary = `_` + any alphanumeric. Digits are included so a digit
# segment collapses too (`phone_1` → `phone1`), matching the engine's canonical
# `fraiseql_core::utils::casing::to_camel_case` and FraiseQL v1. The inverse,
# `fraiseql_db::utils::to_snake_case`, reinserts the boundary (`phone1` → `phone_1`)
# so the round trip is bijective.
_SNAKE_WORD_RE = re.compile(r"_([a-zA-Z0-9])")

# The naming convention the SDK advertises in its exported schema. Every emitted
# identifier (type fields, operation/argument names) is unconditionally recased to
# camelCase via `_snake_to_camel`, so the schema must declare that convention — the
# compiler then injects built-in surfaces (the #149 change-log's EntityChangeLog /
# TransportCheckpoint) with matching casing instead of defaulting to `Preserve` →
# snake_case in an otherwise camelCase schema (#500). The literal is the exact wire
# value the engine's `NamingConvention::CamelCase` deserializes from
# (`crates/fraiseql-core/src/schema/config_types.rs`).
_NAMING_CONVENTION = "camelCase"


def _pascal_to_snake(name: str) -> str:
    """Convert PascalCase to snake_case (e.g. OrderItem → order_item)."""
    return _CAMEL_RE.sub("_", name).lower()


def _snake_to_camel(name: str) -> str:
    """Convert snake_case to camelCase (e.g. create_user → createUser).

    A digit segment is collapsed onto the previous word: `phone_1` → `phone1`,
    `dns_1_id` → `dns1Id`. Idempotent: already-camelCase strings are returned
    unchanged.
    """
    return _SNAKE_WORD_RE.sub(lambda m: m.group(1).upper(), name)


def _recase_filter_arguments(filter_spec: dict[str, Any]) -> dict[str, Any]:
    """Recase each filter condition's `argument` reference to match the argument it names.

    Only the `argument` key is touched: `path` is a JSON pointer into the event payload,
    which is the database's spelling and must not be recased.
    """
    conditions = filter_spec.get("conditions")
    if not isinstance(conditions, list):
        return filter_spec
    return {
        **filter_spec,
        "conditions": [
            {**c, "argument": _snake_to_camel(c["argument"])}
            if isinstance(c, dict) and isinstance(c.get("argument"), str)
            else c
            for c in conditions
        ],
    }


def _recase_argument(argument: dict[str, Any]) -> dict[str, Any]:
    """A query argument recased like every exported name: its name, and the field of the
    operand it is filled from (#1744), which names a field of the return type and so takes
    that field's exported spelling."""
    recased = {**argument, "name": _snake_to_camel(argument["name"])}
    operand = argument.get("from_where")
    if isinstance(operand, str):
        field, _, op = operand.partition(".")
        recased["from_where"] = f"{_snake_to_camel(field)}.{op}"
    return recased


class SchemaRegistry:
    """Global registry for schema definitions.

    This class maintains a singleton registry of all types, queries, and mutations
    defined via decorators. The registry is used to generate the final schema.json.
    """

    # Class-level storage (singleton pattern)
    _types: ClassVar[dict[str, SchemaElement]] = {}
    _enums: ClassVar[dict[str, SchemaElement]] = {}
    _input_types: ClassVar[dict[str, SchemaElement]] = {}
    _interfaces: ClassVar[dict[str, SchemaElement]] = {}
    _unions: ClassVar[dict[str, SchemaElement]] = {}
    _queries: ClassVar[dict[str, SchemaElement]] = {}
    _mutations: ClassVar[dict[str, SchemaElement]] = {}
    _subscriptions: ClassVar[dict[str, SchemaElement]] = {}
    # Scheduled ingress sources (#573) — the dual of observers.
    _sources: ClassVar[dict[str, SchemaElement]] = {}
    # Serverless function definitions (#1325).
    _functions: ClassVar[dict[str, SchemaElement]] = {}
    # Observers, by name (#2147): actions run on an entity's row changes.
    _observers: ClassVar[dict[str, SchemaElement]] = {}
    # Fact tables, by table name (#1797): what `<name>_aggregate` / `<name>_window` read.
    _fact_tables: ClassVar[dict[str, SchemaElement]] = {}
    # Maps scalar name -> (CustomScalar class, optional description)
    # A NewType declared as a custom scalar (#1530) has no CustomScalar class: ``None``.
    _custom_scalars: ClassVar[dict[str, tuple[type | None, str | None]]] = {}
    # Inject defaults: base applies to all operations; queries/mutations are per-operation-type
    _inject_defaults: ClassVar[dict[str, dict[str, str]]] = {}

    @staticmethod
    def _build_field_def(field_name: str, field_info: SchemaElement) -> SchemaElement:
        """Build a single field definition dict from a field name and info mapping."""
        field_def: dict[str, Any] = {
            "name": _snake_to_camel(field_name),
            "type": field_info["type"],
            "nullable": field_info["nullable"],
        }
        # `computed` is deliberately absent. It is an authoring-time flag: `crud.py` reads
        # it to decide which fields to omit from the input types *it* generates, and that
        # generation happens here, before export. The compiler has no `crud` concept and
        # `IntermediateField` has no `computed` member, so emitting it produced a
        # `schema.json` the compiler refuses outright — `@fraiseql.field(computed=True)`
        # made a schema uncompilable, with the error naming a key the author had every
        # reason to think was supported.
        optional_keys = (
            "requires_scope",
            "on_deny",
            "deprecated",
            "description",
            "federation",
            "vector_config",
            "vector_distance",
            "localized",
            "scoped_like_parent",
        )
        for key in optional_keys:
            if key in field_info:
                field_def[key] = field_info[key]
        # `vector_distance` names a sibling *field*, and field names are camelCased on
        # the way out — so the reference has to be too, or an author who declares
        # `my_embedding` and points at it by the name they wrote gets a compile error
        # naming a field that no longer exists under that spelling. `_snake_to_camel` is
        # idempotent, so pointing at it in either casing works.
        if "vector_distance" in field_def:
            field_def["vector_distance"] = _snake_to_camel(field_def["vector_distance"])
        return field_def

    @classmethod
    def register_type(  # noqa: PLR0913 — public API; all parameters are meaningful
        cls,
        name: str,
        fields: dict[str, dict[str, Any]],
        description: str | None = None,
        implements: list[str] | None = None,
        relay: bool = False,
        requires_role: str | None = None,
        is_error: bool = False,
        sql_source: str | None = None,
        key_fields: list[str] | None = None,
        extends: bool = False,
        shareable: bool = False,
        subscribable_tables: list[str] | None = None,
        subscribable_pre_image: bool = False,
        embedded: bool = False,
        relationships: list[Relationship] | None = None,
        subscription_policy: dict[str, Any] | None = None,
        periods: list[tuple[str, Period]] | None = None,
    ) -> None:
        """Register a GraphQL type.

        Args:
            name: Type name (e.g., "User")
            fields: Dictionary of field_name -> {"type": str, "nullable": bool}
            description: Optional type description from docstring
            implements: List of interface names this type implements
            relay: Whether this type implements the Relay Node interface. When True,
                the compiler generates global node IDs and validates pk_{entity} exists
                in the view's data JSONB.
            requires_role: Role required to access this type. If set, only users with
                this role can see or query this type.
            sql_source: Override the default SQL view name. When None, defaults to
                ``v_{snake_case(name)}``.
            key_fields: Federation entity key fields (e.g., ``["id", "region"]``).
            extends: Whether this type extends a type from another subgraph.
            subscribable_tables: Physical base table(s) whose external writes feed
                this type's subscriptions (#366). Emitted as ``subscribable_tables``
                only when non-empty; the compiler aggregates these into the
                compiled schema's capture-trigger declarations.
            subscribable_pre_image: Whether the capture triggers on those tables
                also record the pre-image (OLD) into ``object_data_before`` (the
                ``changelog_pre_image`` out-of-band parity). Emitted only when
                ``True`` and there are tables to subscribe.
            embedded: Whether the author declared this an embedded value object
                (``@fraiseql.type(embedded=True)``, #687). When ``True`` the type
                declares **no** ``sql_source`` — the synthesized ``v_{name}`` is
                suppressed, since that source is exactly what would misclassify a value
                object as a cascade entity — and ``embedded: true`` is emitted so the
                compiler exempts it from the ``CascadeNode`` ``id: ID!`` contract.
            relationships: Relationships to other types, followed by REST resource
                embedding (#1266). Emitted as ``relationships`` only when non-empty,
                so a type that declares none is byte-identical to pre-#1266 output.
            periods: The type's ``fraiseql.Period`` attributes, by attribute name. Emitted
                as ``periods``, their field names recased as the fields are, only when
                non-empty; the compiler adds each period's flags.
        """
        field_list = [cls._build_field_def(k, v) for k, v in fields.items()]

        # An embedded value object (#687) declares no backing view: suppress the
        # synthesized ``v_{name}`` source and mark it embedded. Every other type keeps
        # its synthesized source and carries no ``embedded`` key (byte-identical to
        # pre-#687 output).
        type_def: dict[str, Any] = {"name": name}
        if embedded:
            type_def["embedded"] = True
        else:
            type_def["sql_source"] = sql_source or f"v_{_pascal_to_snake(name)}"
        type_def["fields"] = field_list
        type_def["description"] = description

        if name in cls._types:
            raise ValueError(
                f"Type {name!r} is already registered. Each name must be unique within a schema."
            )

        # Add implements if specified
        if implements:
            type_def["implements"] = implements

        if relay:
            type_def["relay"] = True

        if requires_role:
            type_def["requires_role"] = requires_role

        if is_error:
            type_def["is_error"] = True

        if key_fields:
            type_def["key_fields"] = key_fields

        if extends:
            type_def["extends"] = True

        # #496: type-level @shareable marks a keyless value type that every subgraph
        # may define identically (e.g. a shared MutationError). The compiler lifts
        # these into the federation block's `shareable_types`; emitted only when set.
        if shareable:
            type_def["shareable"] = True

        type_def.update(_subscribable_keys(subscribable_tables, subscribable_pre_image))

        # #1266: emit only when non-empty, like `subscribable_tables` above. The
        # compiler threads these verbatim onto `TypeDefinition.relationships` and
        # refuses any it could not follow.
        if relationships:
            type_def["relationships"] = [r.to_dict() for r in relationships]

        # #1657: threaded verbatim onto `TypeDefinition.subscription_policy`; the compiler
        # checks the owner field. Emitted only when set.
        if subscription_policy is not None:
            type_def["subscription_policy"] = dict(subscription_policy)

        type_def.update(_period_keys(periods))

        cls._types[name] = type_def

    @classmethod
    def register_interface(
        cls,
        name: str,
        fields: dict[str, dict[str, Any]],
        description: str | None = None,
    ) -> None:
        """Register a GraphQL interface type.

        Args:
            name: Interface name (e.g., "Node")
            fields: Dictionary of field_name -> {"type": str, "nullable": bool, ...metadata}
            description: Optional interface description from docstring
        """
        field_list = [cls._build_field_def(k, v) for k, v in fields.items()]

        if name in cls._interfaces:
            raise ValueError(
                f"Interface {name!r} is already registered. "
                "Each name must be unique within a schema."
            )

        cls._interfaces[name] = {
            "name": name,
            "fields": field_list,
            "description": description,
        }

    @classmethod
    def register_enum(
        cls,
        name: str,
        values: list[dict[str, Any]],
        description: str | None = None,
    ) -> None:
        """Register a GraphQL enum type.

        Args:
            name: Enum name (e.g., "OrderStatus")
            values: List of enum value definitions
            description: Optional enum description from docstring
        """
        if name in cls._enums:
            raise ValueError(
                f"Enum {name!r} is already registered. Each name must be unique within a schema."
            )
        cls._enums[name] = {
            "name": name,
            "values": values,
            "description": description,
        }

    @classmethod
    def register_input(
        cls,
        name: str,
        fields: list[dict[str, Any]],
        description: str | None = None,
    ) -> None:
        """Register a GraphQL input object type.

        Args:
            name: Input type name (e.g., "UserFilter")
            fields: List of field definitions
            description: Optional input type description from docstring
        """
        if name in cls._input_types:
            raise ValueError(
                f"Input type {name!r} is already registered. "
                "Each name must be unique within a schema."
            )
        cls._input_types[name] = {
            "name": name,
            "fields": [{**f, "name": _snake_to_camel(f["name"])} for f in fields],
            "description": description,
        }

    @classmethod
    def register_union(
        cls,
        name: str,
        member_types: list[str],
        description: str | None = None,
    ) -> None:
        """Register a GraphQL union type.

        Per GraphQL spec §3.10, unions represent a type that could be one of
        several object types.

        Args:
            name: Union name (e.g., "SearchResult")
            member_types: List of object type names that belong to this union
            description: Optional union description from docstring
        """
        if name in cls._unions:
            raise ValueError(
                f"Union {name!r} is already registered. Each name must be unique within a schema."
            )
        cls._unions[name] = {
            "name": name,
            "member_types": member_types,
            "description": description,
        }

    @classmethod
    def register_query(  # noqa: PLR0913 — public API; all parameters are meaningful
        cls,
        name: str,
        return_type: str,
        returns_list: bool,
        nullable: bool,
        arguments: list[dict[str, Any]],
        description: str | None = None,
        **config: Any,
    ) -> None:
        """Register a GraphQL query.

        Args:
            name: Query name (e.g., "users")
            return_type: Return type name (e.g., "User" or "[User]")
            returns_list: True if query returns a list
            nullable: True if result can be null
            arguments: List of argument definitions
            description: Optional query description from docstring
            **config: Additional configuration (sql_source, etc.)
        """
        camel_name = _snake_to_camel(name)
        if camel_name in cls._queries:
            raise ValueError(
                f"Query {camel_name!r} is already registered. "
                "Each name must be unique within a schema."
            )

        # Clean return type (remove list brackets for returns_list queries)
        clean_type = return_type.strip("[]!") if returns_list else return_type

        cls._queries[camel_name] = {
            "name": camel_name,
            "return_type": clean_type,
            "returns_list": returns_list,
            "nullable": nullable,
            "arguments": [_recase_argument(a) for a in arguments],
            "description": description,
            **config,
        }

    @classmethod
    def register_mutation(  # noqa: PLR0913 — public API; all parameters are meaningful
        cls,
        name: str,
        return_type: str,
        returns_list: bool,
        nullable: bool,
        arguments: list[dict[str, Any]],
        description: str | None = None,
        **config: Any,
    ) -> None:
        """Register a GraphQL mutation.

        Args:
            name: Mutation name (e.g., "createUser")
            return_type: Return type name (e.g., "User")
            returns_list: True if mutation returns a list
            nullable: True if result can be null
            arguments: List of argument definitions
            description: Optional mutation description from docstring
            **config: Additional configuration (sql_source, operation, etc.)
        """
        camel_name = _snake_to_camel(name)
        if camel_name in cls._mutations:
            raise ValueError(
                f"Mutation {camel_name!r} is already registered. "
                "Each name must be unique within a schema."
            )

        # Clean return type (remove list brackets for returns_list mutations)
        clean_type = return_type.strip("[]!") if returns_list else return_type

        cls._mutations[camel_name] = {
            "name": camel_name,
            "return_type": clean_type,
            "returns_list": returns_list,
            "nullable": nullable,
            "arguments": [{**a, "name": _snake_to_camel(a["name"])} for a in arguments],
            "description": description,
            **config,
        }

    @classmethod
    def register_subscription(  # noqa: PLR0913 — public API; all parameters are meaningful
        cls,
        name: str,
        entity_type: str,
        arguments: list[dict[str, Any]],
        description: str | None = None,
        topic: str | None = None,
        filter: dict[str, Any] | None = None,
        fields: list[str] | None = None,
        deprecated: bool | str | None = None,
    ) -> None:
        """Register a GraphQL subscription.

        Subscriptions in FraiseQL are compiled projections of database events.
        They are sourced from LISTEN/NOTIFY or CDC, not resolver-based.

        The emitted mapping is ``IntermediateSubscription``, member for member.
        ``entity_type`` is the authoring spelling of the compiler's ``return_type`` and
        is resolved here. There is no ``nullable`` and no ``operation``: the runtime
        subscription model has neither, and emitting them failed the whole document at
        ``fraiseql compile`` rather than doing anything (#1024). Nor is there a
        ``**config`` catch-all — that is how ``operation`` reached the compiler in the
        first place, and how a typo would.

        Args:
            name: Subscription name (e.g., "orderCreated")
            entity_type: Entity type name being subscribed to (e.g., "Order")
            arguments: List of argument definitions (filters)
            description: Optional subscription description from docstring
            topic: Optional LISTEN/NOTIFY channel or CDC topic
            filter: Optional ``{"conditions": [{"argument": ..., "path": ...}]}``
                mapping arguments onto JSON paths in the event payload
            fields: Optional subset of event fields to project; all fields if omitted
            deprecated: ``True`` for deprecated with no stated reason, a string for the
                reason, ``False``/``None`` for not deprecated
        """
        camel_name = _snake_to_camel(name)
        if camel_name in cls._subscriptions:
            raise ValueError(
                f"Subscription {camel_name!r} is already registered. "
                "Each name must be unique within a schema."
            )
        subscription: SchemaElement = {
            "name": camel_name,
            "return_type": entity_type,
            "arguments": [{**a, "name": _snake_to_camel(a["name"])} for a in arguments],
        }
        if description is not None:
            subscription["description"] = description
        if topic is not None:
            subscription["topic"] = topic
        if filter is not None:
            # A condition's `argument` is a *reference* to one of the arguments above,
            # and those were just recased. Passing the reference through verbatim made an
            # author who spells it the way they spelled the parameter — the only spelling
            # that reads as correct — emit `argument_paths: {"order_id": …}` against an
            # argument named `orderId`. The compiler accepts that dangling reference and
            # the runtime fails OPEN on it, skipping the condition and delivering every
            # event on the topic (#1262). Recasing here keeps the reference pointing at
            # the argument it names.
            subscription["filter"] = _recase_filter_arguments(filter)
        if fields:
            subscription["fields"] = fields
        if deprecated:
            subscription["deprecated"] = (
                {"reason": deprecated} if isinstance(deprecated, str) else {}
            )
        cls._subscriptions[camel_name] = subscription

    @classmethod
    def register_observer(  # noqa: PLR0913 — public API; all parameters are meaningful
        cls,
        name: str,
        entity: str,
        event: str,
        actions: list[dict[str, Any]],
        condition: str | None = None,
        retry: dict[str, Any] | None = None,
    ) -> None:
        """Register an observer (#2147); its name is camelCased like other SDK names.

        Metadata only; the runtime is Rust. ``retry`` absent leaves the block out, and
        the observer runs on the server's own policy.
        """
        camel_name = _snake_to_camel(name)
        if camel_name in cls._observers:
            raise ValueError(
                f"Observer {camel_name!r} is already registered. "
                "Each name must be unique within a schema."
            )
        definition: dict[str, Any] = {"name": camel_name, "entity": entity, "event": event}
        if condition is not None:
            definition["condition"] = condition
        definition["actions"] = list(actions)
        if retry is not None:
            definition["retry"] = retry
        cls._observers[camel_name] = definition

    @classmethod
    def register_source(  # noqa: PLR0913 — public API; all parameters are meaningful
        cls,
        name: str,
        schedule: str,
        function: str | None = None,
        cursor: str | None = None,
        timezone: str | None = None,
        enabled: bool = True,
        run_as: dict[str, Any] | None = None,
        options: dict[str, Any] | None = None,
    ) -> None:
        """Register a scheduled ingress source (#573) — the dual of an observer.

        Metadata only; the runtime is Rust. Emits a `sources` entry matching the
        compiled ``SourceDefinition``.

        Args:
            name: Source name (unique); camelCased like other SDK names.
            schedule: POSIX cron expression (e.g. ``"*/5 * * * *"``).
            function: The bound Deno connector name; defaults to the source name.
            cursor: Optional distinct cursor name (defaults to the source name).
            enabled: Whether the source is scheduled (default ``True``).
            run_as: Optional least-privilege authority ceiling (#573):
                ``{"roles": [...], "scopes": [...], "tenant": "...", "user_id": "..."}``.
                ``user_id`` is what ``jwt:sub`` injects receive (#1700).
                ``"static_enriched": {...}`` holds the enriched fields the identity
                presents to ``enrichment``-sourced reads (#1989); the schema must read
                each one, or the server refuses to boot.
            options: Optional connector-specific options, opaque to the framework.
            timezone: The IANA timezone ``schedule`` is read in. Absent: UTC.
        """
        camel_name = _snake_to_camel(name)
        if camel_name in cls._sources:
            raise ValueError(
                f"Source {camel_name!r} is already registered. "
                "Each name must be unique within a schema."
            )
        definition: dict[str, Any] = {
            "name": camel_name,
            "schedule": schedule,
            "function": function or camel_name,
            "enabled": enabled,
        }
        if timezone is not None:
            definition["timezone"] = timezone
        if cursor is not None:
            definition["cursor"] = cursor
        if run_as is not None:
            definition["run_as"] = run_as
        if options:
            definition["options"] = options
        cls._sources[camel_name] = definition

    @classmethod
    def register_fact_table(cls, definition: SchemaElement) -> None:
        """Register a fact table, as the compiler's ``IntermediateFactTable`` reads it (#1797).

        Raises:
            ValueError: A fact table of the same ``table_name`` is already registered.
        """
        table_name = definition["table_name"]
        if table_name in cls._fact_tables:
            raise ValueError(
                f"Fact table {table_name!r} is already registered. "
                "Each table name must be unique within a schema."
            )
        cls._fact_tables[table_name] = definition

    @classmethod
    def register_function(  # noqa: PLR0913 — public API; all parameters are meaningful
        cls,
        name: str,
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
    ) -> None:
        """Register a serverless function definition (#1325).

        Metadata only; the runtime is Rust. Emits a ``functions`` entry matching the
        compiled ``FunctionDefinition``.

        **The name is NOT recased**, unlike every other registration here. It is the
        module *file* name — the server loads ``<module_dir>/<name>.<ext>`` — so
        camelCasing ``notify_approved`` would make the compiler look for
        ``notifyApproved.ts`` and fail on a file the author wrote correctly.

        Args:
            name: Function name; also the module file stem. Verbatim.
            trigger: Trigger string, e.g. ``"after:mutation:Order:update"``.
            runtime: ``"Deno"`` or ``"Wasm"``.
            timeout_ms: Optional timeout override in milliseconds.
            run_as: Optional least-privilege authority ceiling (#594):
                ``{"roles": [...], "scopes": [...], "tenant": "...", "user_id": "..."}``.
                ``user_id`` is what ``jwt:sub`` injects receive (#1700).
                ``"static_enriched": {...}`` holds the enriched fields the identity
                presents to ``enrichment``-sourced reads (#1989); the schema must read
                each one, or the server refuses to boot. Absent ⇒ fail-closed.
            when: Optional ``when`` predicates (#597), each ``{"field": ..., <op>: ...}``.
            re_runnable: Fire-and-forget opt-out of durable dispatch (ADR 0015).
            retry: Optional per-function retry policy.
            timezone: The IANA timezone a ``cron:`` trigger is read in. Absent: UTC.
            operations: The root queries and mutations the function calls, by name.
                Absent: any. ``[]``: none.
            env: The environment variables the function reads through ``env_var``.
                It reads one only when it declares it here **and** the operator grants
                it in ``FRAISEQL_FUNCTIONS_ALLOWED_ENV_VARS``. Absent: none.

        Raises:
            TypeError: If ``operations`` or ``env`` is not a list of strings.
            ValueError: If the name is already registered.
        """
        for key, names, what in (
            ("operations", operations, "operation names"),
            ("env", env, "environment variable names"),
        ):
            if names is not None and (
                isinstance(names, str)
                or not isinstance(names, list | tuple)
                or not all(isinstance(n, str) for n in names)
            ):
                raise TypeError(f"Function {name!r}: {key} must be a list of {what}, got {names!r}")
        if name in cls._functions:
            raise ValueError(
                f"Function {name!r} is already registered. "
                "Each name must be unique within a schema."
            )
        definition: dict[str, Any] = {
            "name": name,
            "trigger": trigger,
            "runtime": runtime,
        }
        if timeout_ms is not None:
            definition["timeout_ms"] = timeout_ms
        if run_as is not None:
            definition["run_as"] = run_as
        if when:
            definition["when"] = when
        if re_runnable:
            definition["re_runnable"] = re_runnable
        if retry is not None:
            definition["retry"] = retry
        if timezone is not None:
            definition["timezone"] = timezone
        if operations is not None:
            definition["operations"] = list(operations)
        if env:
            definition["env"] = list(env)
        cls._functions[name] = definition

    @classmethod
    def register_scalar(
        cls,
        name: str,
        scalar_class: type,
        description: str | None = None,
    ) -> None:
        """Register a custom scalar.

        Args:
            name: Scalar name (e.g., "Email")
            scalar_class: The CustomScalar subclass
            description: Optional scalar description from docstring

        Raises:
            ValueError: If scalar name is not unique
        """
        existing = cls._custom_scalars.get(name)
        # A NewType of the same name may have declared it first (#1530): the class replaces
        # that declaration. Two classes of one name are still refused.
        if existing is not None and existing[0] is not None:
            raise ValueError(f"Scalar {name!r} is already registered")

        cls._custom_scalars[name] = (scalar_class, description)

    @classmethod
    def set_inject_defaults(
        cls,
        base: dict[str, str],
        queries: dict[str, str] | None = None,
        mutations: dict[str, str] | None = None,
    ) -> None:
        """Set inject_defaults loaded from ``fraiseql.toml``.

        Args:
            base: Defaults applied to all operations (top-level ``[inject_defaults]``).
            queries: Per-query overrides (``[inject_defaults.queries]``).
            mutations: Per-mutation overrides (``[inject_defaults.mutations]``).
        """
        cls._inject_defaults = {
            "base": base,
            "queries": queries or {},
            "mutations": mutations or {},
        }

    @classmethod
    def declare_newtype_scalar(cls, name: str) -> None:
        """Declare a ``NewType``'s name as a custom scalar, once however often it is used.

        A ``NewType`` whose name the engine does not know (``NewType("Shade", str)``) used to
        export its name undeclared, and the compiler compiled it as an object reference the
        server answered with no value; it now refuses one (#1530). Declaring it here makes it
        a scalar. A name already registered, by ``@scalar`` or an earlier field, is left as is.
        """
        cls._custom_scalars.setdefault(name, (None, None))

    @classmethod
    def get_custom_scalars(cls) -> dict[str, type]:
        """Get all registered ``CustomScalar`` classes.

        Returns:
            Dictionary mapping scalar names to CustomScalar classes (a ``NewType`` declared by
            :meth:`declare_newtype_scalar` has none and is not listed)
        """
        return {
            name: scalar_class
            for name, (scalar_class, _) in cls._custom_scalars.items()
            if scalar_class is not None
        }

    @classmethod
    def get_schema(cls) -> dict[str, Any]:
        """Get the complete schema as a dictionary.

        Returns:
            Dictionary with "types", "enums", "input_types", "interfaces", "unions",
            "queries", "mutations", "subscriptions", "naming_convention", and
            "custom_scalars"
        """
        schema: dict[str, Any] = {
            "types": list(cls._types.values()),
            "enums": list(cls._enums.values()),
            "input_types": list(cls._input_types.values()),
            "interfaces": list(cls._interfaces.values()),
            "unions": list(cls._unions.values()),
            "queries": list(cls._queries.values()),
            "mutations": list(cls._mutations.values()),
            "subscriptions": list(cls._subscriptions.values()),
            # Declare the camelCase recasing the SDK always applies, so the compiler's
            # change-log injection follows the same convention (#500).
            "naming_convention": _NAMING_CONVENTION,
        }

        # Include sources only when present (matches the Rust skip-if-empty and the
        # TypeScript SDK; the source *definitions* live here, the runtime is Rust).
        if cls._sources:
            schema["sources"] = list(cls._sources.values())

        # Observers only when present, as the other SDKs emit them (#2147).
        if cls._observers:
            schema["observers"] = list(cls._observers.values())

        # Include function definitions only when present (#1325). The compiler pairs
        # them with the `[functions]` TOML table to emit the compiled section.
        if cls._functions:
            schema["functions"] = list(cls._functions.values())

        # Fact tables only when present, as the Go and TypeScript SDKs emit them (#1797).
        if cls._fact_tables:
            schema["fact_tables"] = list(cls._fact_tables.values())

        # Include inject_defaults if any are set
        if cls._inject_defaults:
            schema["inject_defaults"] = cls._inject_defaults

        # Include custom scalars if any are registered.
        #
        # The key is `custom_scalars` and the value is a **list**, matching the compiler's
        # `IntermediateSchema.custom_scalars: Vec<IntermediateScalar>`. This used to emit
        # `customScalars` as an object keyed by name, with a `validate: True` flag — three
        # mismatches at once (key, container, element shape), so no Python-declared custom
        # scalar had ever reached a compiled schema.
        #
        # No `validate` flag and no `validation_rules` are emitted, and adding a regex or
        # bounds parameter to `@scalar` would not help: `CompiledSchema.custom_scalars` is
        # `#[serde(skip)]`, so the compiler's own registry is dropped when the schema is
        # written, and no part of the server reads scalar rules back. The compiler now
        # refuses a scalar that declares `validation_rules` rather than accepting a
        # constraint nothing can enforce.
        #
        # What a custom scalar *does* do is make the name known to the compiler, so a field
        # typed with it resolves as a scalar rather than an object reference. Enforcement
        # belongs in the database (a CHECK constraint or a domain type) or in the mutation's
        # SQL function.
        if cls._custom_scalars:
            schema["custom_scalars"] = [
                {
                    "name": name,
                    "description": description
                    or (scalar_class.__doc__ if scalar_class is not None else None),
                }
                for name, (scalar_class, description) in cls._custom_scalars.items()
            ]

        return schema

    @classmethod
    def clear(cls) -> None:
        """Clear the registry (useful for testing)."""
        cls._types.clear()
        cls._enums.clear()
        cls._input_types.clear()
        cls._interfaces.clear()
        cls._unions.clear()
        cls._queries.clear()
        cls._mutations.clear()
        cls._subscriptions.clear()
        cls._sources.clear()
        cls._functions.clear()
        cls._observers.clear()
        cls._fact_tables.clear()
        cls._custom_scalars.clear()
        cls._inject_defaults.clear()


def generate_schema_json(_types: list[type] | None = None) -> dict[str, Any]:
    """Generate schema JSON from current registry (convenience function).

    Args:
        _types: Unused; accepted for compatibility, full registry is always used.

    Returns:
        Schema dictionary with federation metadata if applicable.
    """
    return SchemaRegistry.get_schema()
