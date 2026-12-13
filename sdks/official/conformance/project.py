"""Project a compiled schema onto the canonical conformance observations.

The conformance suite does not diff whole compiled schemas. A compiled schema carries
SQL templates, filter-operator metadata, content hashes and synthesized helper types —
all of it correct-by-construction and none of it an SDK's business. Diffing it would
make every compiler change break eleven SDK gates at once.

Instead each compiled schema is reduced to a set of **observations**, grouped by the
authorable *construct* that produces them. An observation is a fact an author declared
that survived the whole authoring → export → compile pipeline. That is the only property
the SDKs are being held to, and it is exactly the property the nine defects in this
suite's motivating issue set violated:

* `#849` — C# dropped `relay`/`is_error`, so the `type_relay` observation
  (`interfaces` gains `Node`, `types` gains `UserEdge`/`UserConnection`) never appears.
* `#852` — PHP wrote `invalidates`, so `mutation_invalidates_views` is empty.
* `#855` — Rust emitted a name-keyed map, so `types` is empty while the compile succeeds.

Because the observations are keyed by construct, an SDK that genuinely cannot author a
construct can declare it unsupported in `manifest.json` and have those keys dropped —
loudly, with a published reason — rather than silently failing.
"""

from __future__ import annotations

from typing import Any

# Names the canonical fixture declares. Anything else in a compiled schema is
# synthesized by the compiler (PageInfo, *WhereInput, Node, …) and is not an
# author-visible fact, except where a construct explicitly asserts its synthesis.
AUTHORED_TYPES = ("User", "Order", "UserNotFound")
AUTHORED_INPUT_TYPES = ("CreateUserInput",)
AUTHORED_ENUMS = ("OrderStatus", "Priority", "Delivery")
AUTHORED_QUERIES = ("users", "user", "tenantOrders")
AUTHORED_MUTATIONS = ("createUser", "placeOrder")
AUTHORED_SUBSCRIPTIONS = ("orderUpdated",)
AUTHORED_UNIONS = ("ActivityItem",)

# The federation constructs own these types whole, the way `vector_fields` owns
# `Document`: an SDK with no federation surface does not author them, and declaring the
# three federation constructs unsupported is then its whole gap. `Shipment` carries the
# composite key; `Money` is the keyless shareable value type.
AUTHORED_FEDERATION_ENTITIES = ("Product", "Warehouse")
AUTHORED_FEDERATION_COMPOSITE_KEYS = ("Shipment",)
AUTHORED_FEDERATION_SHAREABLE_TYPES = ("Money",)
AUTHORED_FEDERATION_TYPES = (
    *AUTHORED_FEDERATION_ENTITIES,
    *AUTHORED_FEDERATION_COMPOSITE_KEYS,
    *AUTHORED_FEDERATION_SHAREABLE_TYPES,
)

# The pgvector type is kept out of `AUTHORED_TYPES` on purpose: the `vector_fields`
# construct owns it whole. A `Vector` field without a `vector_config` is a compile
# error, so an SDK that cannot author the config cannot author the type either —
# were it listed above, declaring the gap would still leave it failing `types`,
# which reads as "this SDK's types are broken" rather than "this SDK has no vector
# surface". Owning the type makes the gap declarable in one place, the way
# `type_relay` owns the connection types the compiler synthesizes.
AUTHORED_VECTOR_TYPES = ("Document",)

# The `type_crud` construct owns `Ticket` whole, the way `vector_fields` owns `Document`:
# the type, the two input objects and the five operations an SDK's CRUD generator must
# produce from one `crud` declaration. Listing them in AUTHORED_TYPES / _QUERIES /
# _MUTATIONS instead would spread one construct across five, so an SDK with no CRUD
# surface would fail all five and read as "this SDK's queries are broken".
#
# `crud` is an authoring-time expansion — `IntermediateType` has no such member — so the
# ONLY evidence an SDK implements it is that these appear in the compiled schema. That is
# why nine SDKs drifted three separate ways behind green suites: Dart's generator had no
# caller at all and Ruby's only its own tests (#1241, #1242), Python emitted
# `create_ticket` where the other eight emitted `fn_create_ticket` (#1243), and three of
# the nine emitted flat arguments where six emitted an input object (#1246).
# Two words, deliberately. A one-word type name spells the same in snake_case and
# camelCase, so a `Ticket` fixture would have passed for the six SDKs whose generated
# operations are snake_case while every hand-authored operation beside them is camelCase
# (#1247) — a suite uniform in the dimension that selects the branch tests one branch.
#
# `due_date` does the same one level down, for the field names inside the generated input
# objects. It was named in this comment before it was in any fixture, which made the
# comment read as evidence when the fields were still `id`/`title`/`slug` and the suite
# was blind to the whole question. Ruby, Elixir and F# were each emitting a field name the
# other eight did not, and the fixture could not see it (#1249).
CRUD_TYPE = "SupportTicket"
CRUD_INPUT_TYPES = ("CreateSupportTicketInput", "UpdateSupportTicketInput")
CRUD_QUERIES = ("supportTicket", "supportTickets")
CRUD_MUTATIONS = ("createSupportTicket", "updateSupportTicket", "deleteSupportTicket")

# The `pagination_order` construct owns its three queries, the way `type_crud` owns
# `SupportTicket` and `vector_fields` owns `Document` — one query per authored state,
# because one query can demonstrate only one.
#
# The key is authorable per query (#1303) and decides the total order a `LIMIT`/`OFFSET`
# page falls back to. Losing it does not empty a result or fail a compile: it produces a
# *different total order over the same rows*, which reads as a working schema until
# someone compares two pages. Before this construct existed the key reached the compiled
# schema through every compile path with nothing holding an SDK to it, and exactly one
# SDK carried it — `fraiseql-python`, and only because `@fraiseql.query(**config_kwargs)`
# passes unknown keys through verbatim. That is coverage by accident (#1305).
#
# Owned rather than added to `AUTHORED_QUERIES` for the reason `type_crud` gives above:
# `run.py` drops a declared gap construct whole, so an SDK declaring this gap inside
# `AUTHORED_QUERIES` would also fail `queries` and `query_arguments` and read as "this
# SDK's queries are broken" rather than "this SDK cannot express this one thing".
#
# Three states, and the third is not decoration. `pagedByColumn` and `pagedSelfOrdered`
# between them catch a dropped override. `pagedDerived` catches the opposite defect — a
# builder that *invents* a value where the author declared none, defaulting the field to
# `""` or `"id"` — which only a query authoring nothing can see. `user` cannot stand in
# for it: declaring `pagination_order` on a non-paginating query is a hard compile error,
# and its absent key means "does not paginate", not "derived identity".
#
# `created_at` is deliberately two words. It is a SQL column name that must survive
# verbatim, so an SDK that case-translates config *values* as well as keys emits
# `createdAt` — and only an exact-value assertion over a multi-word value sees it (#1247).
PAGINATION_QUERIES = ("pagedByColumn", "pagedSelfOrdered", "pagedDerived")

# The `list_fields` construct owns `ReadingSeries`, and `list_arguments` the query that
# takes a list (#1586, #1608). A list position is non-null unless the author marks it
# nullable in the language's own way (`T | None`, a pointer, an `option`, `@Nullable`,
# `T?`), at every level: the item of a list, the list itself, the item of a nested list.
# The three fields cover the four positions a list has: `labels` non-null list of
# non-null items, `readings` nullable list of nullable items, and `grid` a nested list
# whose outer items are non-null and inner items nullable, which is the case an SDK that
# reads only the outermost level gets wrong. Before these constructs the fixture held no
# list at all, which is how four SDKs came to export a list as a scalar (#1608) and two to
# declare every list's items nullable (#1586) behind green suites.
#
# Two constructs because the Rust SDK authors types and no queries: one construct would
# make it declare the whole of it a gap. `ReadingSeries` is two words for #1247's reason.
LIST_TYPE = "ReadingSeries"
LIST_QUERY = "readingSeriesByIds"

# The `field_scoped_like_parent` construct owns `OrderShipment` and the query that reads it
# (#1737). `Order` is scoped by `tenantOrders`, and a scoped type inside another type's
# served document is refused by the compiler unless the embedding field declares
# `scoped_like_parent` and every query of the holding type carries the same scope. So the
# flag cannot be observed apart from the type: an SDK that cannot author it cannot author
# the embedding at all, and one that drops it emits a corpus that does not compile. Owned,
# for the reason `type_crud` gives: a gap declared inside `AUTHORED_TYPES` would fail
# `types` and `queries` too. The scope is part of the observation because the compiler
# accepted the declaration on its strength; a different column or claim is a different fact.
SCOPED_EMBEDDING_TYPE = "OrderShipment"
SCOPED_EMBEDDING_QUERY = "tenantOrderShipments"

# The `bigint_field` construct owns `LedgerEntry`, and `bigint_argument` the query that
# takes a `BigInt` (#2258). A 64-bit integer published as `Int` is refused at read time
# once its value passes 32 bits, so the scalar an SDK maps its 64-bit type to is a fact
# the author declared: a non-null field, a nullable one, and the item of a list, and on
# the query a non-null argument and a nullable list of them. Owned for `type_crud`'s
# reason, and two constructs for `list_fields`' one: the Rust SDK authors types and no
# queries.
BIGINT_TYPE = "LedgerEntry"
BIGINT_QUERY = "ledgerEntriesByAccount"

# The `localdatetime_field` construct owns `ShiftSlot`, and `localdatetime_argument` the
# query that takes a `LocalDateTime` (#2177): a date-time with no offset, a PostgreSQL
# `timestamp`. Published as `DateTime`, such a value reads as an instant it never was, so
# the scalar an SDK maps its zone-less type (or its marker) to is a fact the author
# declared: a non-null field, a nullable one and a list's item, and on the query a non-null
# argument and a nullable list of them. Owned and split for `BIGINT_TYPE`'s reasons.
LOCALDATETIME_TYPE = "ShiftSlot"

# The `type_periods` construct owns `Booking`, for `BIGINT_TYPE`'s reasons: a period's keys
# name `Date` fields, so an SDK that cannot author the period has no use for the type. The
# compiler adds the period's three flags as `Boolean!` fields carrying the period and the
# project's default zone, which is what is observed: a flag that compiled without its
# period would be a plain column read, and the read would find no such column.
PERIOD_TYPE = "Booking"
LOCALDATETIME_QUERY = "shiftSlotsStartingAfter"

# The `exact_scalar_field` construct owns `PriceQuote`, and `exact_scalar_argument` the query
# that takes its scalars (#2274): a decimal is `Decimal` and a UUID is `UUID`, the engine's
# exact scalars. Published as `Float` a decimal loses its exactness, and as `String` or `ID`
# a UUID loses its type. An `id` typed as a UUID is `ID` (ADR-0017); any other UUID field,
# a reference like `issuerId`, is `UUID`. Owned and split for `BIGINT_TYPE`'s reasons.
EXACT_SCALAR_TYPE = "PriceQuote"
EXACT_SCALAR_QUERY = "priceQuotesByRequest"

# The `function_definition` construct owns its one function (#1325). A function is not
# a GraphQL surface at all — it is an out-of-band handler the server dispatches from the
# compiled `functions` section, a *sibling* of the compiled schema rather than a field
# of it. Until #1325 no SDK could author one and no compile path could emit one, so the
# only way to ship a function was to hand-edit `schema.compiled.json` and watch the next
# compile erase it.
#
# `notify_approved` is deliberately two words in snake_case, and the assertion is on the
# exact name. Every other name an SDK emits is camelCased on the way out — that is the
# house convention — and a function name must NOT be: it is the module *file* stem, and
# the server loads `<module_dir>/<name>.<ext>`. An SDK that applies its usual recasing
# here emits `notifyApproved` and the author's `notify_approved.ts` is never found. A
# one-word name would spell the same either way and the suite would be blind to it, which
# is the `created_at` lesson from `PAGINATION_QUERIES` one construct up.
#
# `when` and `timeout_ms` ride along rather than becoming their own constructs: an SDK
# that can author a function at all has no reason to be able to author one and not the
# other, and splitting them would let a partial implementation read as three-quarters
# passing. `when` is the half that matters most — a dropped predicate does not fail, it
# fires the function on every update.
AUTHORED_FUNCTIONS = ("notify_approved",)

# The `function_backed_query` construct owns a query AND the function it names
# (#1329), because the compiler refuses each without the other: a query whose
# `function` names nothing fails the compile, and so does a `request:query`
# function no query names. They are one declaration in two sections, so they are
# one construct — splitting them would leave an SDK that declared either gap
# emitting a corpus that does not compile at all, which fails every construct at
# once and reads as "this SDK is broken".
#
# `preview_quote` is two words in snake_case for the reason `notify_approved` is:
# it is the module *file* stem the server loads, the one name an SDK must not
# recase. The query beside it is `quotePreview` — camelCase, like every other
# query — and the pair is deliberately not a rename of each other, so an SDK that
# derived one from the other would be visible here.
#
# ⚠ `preview_quote` also appears in the `function_definition` observation, which
# is deliberately unfiltered (see its projection below). An SDK declaring
# `function_backed_query` unsupported must therefore declare `function_definition`
# unsupported too — which is not a burden anyone will notice, since an SDK that can
# author a function has no reason to be unable to name one from a query. It is
# stated here because the alternative reading (a `function_definition` failure that
# is really this construct's absence) is the kind of misdirection this file exists
# to prevent.
FUNCTION_BACKED_QUERY = "quotePreview"

# The observers the canonical fixture declares, one per action kind, each on `Order`
# with an explicit `retry`, so an action construct fails only for its action.
AUTHORED_OBSERVERS = ("orderPlacedWebhook", "orderShippedSlack", "orderDeletedEmail")

# The one observer the fixture authors with no `retry`. The compiler gives it the policy
# the observer runtime runs when it is given none; an SDK that writes a default of its own
# instead compiles to that, and `observer_retry_default` sees the difference (#2145).
DEFAULT_RETRY_OBSERVER = "orderCreatedDefaultRetry"

# The observer whose actions each write their destination as a URL. An action names one
# destination; an SDK that also writes a default environment variable beside a URL it was
# given emits an action the compiler refuses, and one the runtime would send to the URL
# while the variable sat unused (#2279).
ONE_DESTINATION_OBSERVER = "orderRefundedDirect"

# The webhook keys `observer_webhook_headers` observes, and `observer_webhook` does not:
# split so an SDK that adds or drops a header fails the header construct alone, not the
# whole webhook (#2146).
WEBHOOK_HEADER_KEYS = ("headers", "headers_env")
FUNCTION_BACKED_FUNCTION = "preview_quote"

# Every construct the canonical fixture exercises. An SDK must satisfy each one or
# declare it unsupported in `manifest.json` with a reason.
#
# Adding an entry here is how the suite grows: a new construct fails every SDK that
# has not implemented it until each either implements it or declares the gap. That is
# the intended behaviour, and it follows from two places — `project()` refuses to return
# unless every listed construct produced an observation, and `diff_observations` skips a
# construct only where the SDK's manifest declares it unsupported.
#
# Both are pinned by `selftest.py`, which also covers the stale-declaration check and
# the unknown-key check (`make test-conformance-selftest`, in preflight and ShellGates).
# ⚠ That file is named here again only because it now exists: this comment previously
# cited a `selftest.py` that had never been written, so it read as evidence and was
# none (#1118). Check before citing.
CONSTRUCTS = (
    "types",
    "field_description",
    "field_scope",
    "field_deprecated",
    "field_localized",
    "field_scoped_like_parent",
    "type_relay",
    "type_is_error",
    "type_relationships",
    "type_subscription_policy",
    "type_periods",
    "type_crud",
    "input_types",
    "input_field_rules",
    "unions",
    "federation_entities",
    "federation_composite_key",
    "federation_markers",
    "enums",
    "enum_values",
    "queries",
    "query_arguments",
    "query_inject_params",
    "query_cache_ttl",
    "query_requires_role",
    "query_requires_actor",
    "query_pagination_order",
    "mutations",
    "mutation_arguments",
    "mutation_argument_localized",
    "mutation_invalidates_views",
    "mutation_invalidates_fact_tables",
    "fact_tables",
    "fact_table_hierarchy",
    "fact_table_grain",
    "fact_table_linked_grain",
    "fact_table_measure_column",
    "mutation_requires_role",
    "mutation_requires_actor",
    "mutation_retry_on_abort",
    "operation_expose",
    "subscriptions",
    "vector_fields",
    "list_fields",
    "list_arguments",
    "bigint_field",
    "bigint_argument",
    "localdatetime_field",
    "localdatetime_argument",
    "exact_scalar_field",
    "exact_scalar_argument",
    "function_definition",
    "function_operations",
    "function_backed_query",
    "observer_webhook",
    "observer_webhook_headers",
    "observer_slack",
    "observer_email",
    "observer_condition",
    "observer_retry_default",
    "observer_one_destination",
)


def _by_name(items: Any) -> dict[str, dict[str, Any]]:
    """Index a compiled schema section by `name`, tolerating absence."""
    if not isinstance(items, list):
        return {}
    return {item["name"]: item for item in items if isinstance(item, dict) and "name" in item}


def _fields(type_def: dict[str, Any]) -> list[dict[str, Any]]:
    """A type's fields reduced to (name, type, nullable) triples, in declared order."""
    return [
        {
            "name": f.get("name"),
            "type": f.get("field_type"),
            "nullable": f.get("nullable"),
        }
        for f in type_def.get("fields", [])
        if isinstance(f, dict)
    ]


def _vector_fields(type_def: dict[str, Any]) -> list[dict[str, Any]]:
    """A vector type's fields, carrying what makes them vector fields.

    `vector_distance` travels with them: it names the vector field whose search
    distance a `Float` field carries, the compiler resolves that name against the
    type's own fields, and a dangling reference is a compile error — so the pair
    only ever appears together.
    """
    return [
        {
            "name": f.get("name"),
            "type": f.get("field_type"),
            "nullable": f.get("nullable"),
            "vector_config": f.get("vector_config"),
            "vector_distance": f.get("vector_distance"),
        }
        for f in type_def.get("fields", [])
        if isinstance(f, dict)
    ]


def _operation_kind(mutation: dict[str, Any]) -> str | None:
    """The mutation's DML verb.

    The compiled form is an externally-tagged enum — `{"Insert": {"table": "..."}}` —
    so the verb is the sole key. Reduced to the bare verb because the table travels
    separately as `sql_source` and asserting it twice would double-count one fact.
    """
    operation = mutation.get("operation")
    if isinstance(operation, dict) and len(operation) == 1:
        return next(iter(operation))
    if isinstance(operation, str):
        return operation
    return None


def _observer_actions(
    observers: dict[str, dict[str, Any]], kind: str, keep: Any
) -> dict[str, Any]:
    """Each authored observer's actions of `kind`, with its entity, event and retry.

    `keep(key)` selects the action keys observed. An empty map is left out: the runtime
    reads an absent `headers` or `headers_env` as an empty one, and the compiler's own
    key check treats an empty `headers_env` as absent, so an SDK that writes `{}` and one
    that writes nothing author the same action.
    """
    projected: dict[str, Any] = {}
    for name in AUTHORED_OBSERVERS:
        observer = observers.get(name)
        if observer is None:
            continue
        actions = [
            {
                key: value
                for key, value in action.items()
                if key != "type" and keep(key) and value != {}
            }
            for action in observer.get("actions") or []
            if isinstance(action, dict) and action.get("type") == kind
        ]
        if actions:
            projected[name] = {
                "entity": observer.get("entity"),
                "event": observer.get("event"),
                "retry": observer.get("retry"),
                "actions": actions,
            }
    return projected


def _federation_key(entity: dict[str, Any]) -> str:
    """An entity's key as one field set, whitespace-normalized.

    The compiler joins `key_fields` with spaces into the one `@key` it renders, so
    `["tenantId", "id"]` and `["tenantId id"]` are the same key; only the field set the
    router sees is observed.
    """
    return " ".join(" ".join(entity.get("key_fields") or []).split())


def _federation(federation: dict[str, Any]) -> dict[str, Any]:
    """The three federation observations, from the compiled `federation` block.

    Keyed on the authored names: an SDK may make entities of other types too (Python
    keys every type that has an `id` on the default key), which no construct asserts.
    """
    entities = _by_name(federation.get("entities"))
    hidden = federation.get("inaccessible_fields") or {}
    return {
        "federation_entities": {
            name: _federation_key(entities[name])
            for name in AUTHORED_FEDERATION_ENTITIES
            if name in entities
        },
        "federation_composite_key": {
            name: _federation_key(entities[name])
            for name in AUTHORED_FEDERATION_COMPOSITE_KEYS
            if name in entities
        },
        "federation_markers": {
            "entities": {
                name: {
                    "extends": bool(entities[name].get("extends")),
                    "external_fields": sorted(entities[name].get("external_fields") or []),
                    "shareable_fields": sorted(entities[name].get("shareable_fields") or []),
                }
                for name in AUTHORED_FEDERATION_ENTITIES
                if name in entities
            },
            "shareable_types": sorted(
                name
                for name in federation.get("shareable_types") or []
                if name in AUTHORED_FEDERATION_SHAREABLE_TYPES
            ),
            "inaccessible_fields": {
                name: sorted(fields)
                for name, fields in hidden.items()
                if name in AUTHORED_FEDERATION_TYPES
            },
        },
    }


def project(compiled: dict[str, Any]) -> dict[str, Any]:
    """Reduce a compiled schema to the canonical observations, keyed by construct.

    Missing sections project to empty rather than raising: an SDK that emits no
    mutations at all must produce a *visible, diffable* absence, not a crash that
    reads the same as a harness bug.
    """
    types = _by_name(compiled.get("types"))
    input_types = _by_name(compiled.get("input_types"))
    enums = _by_name(compiled.get("enums"))
    interfaces = _by_name(compiled.get("interfaces"))
    queries = _by_name(compiled.get("queries"))
    mutations = _by_name(compiled.get("mutations"))
    subscriptions = _by_name(compiled.get("subscriptions"))
    unions = _by_name(compiled.get("unions"))

    observations: dict[str, Any] = {}

    observations["types"] = {
        name: {
            "sql_source": types[name].get("sql_source"),
            "fields": _fields(types[name]),
        }
        for name in AUTHORED_TYPES
        if name in types
    }

    # Field-level metadata is split out from `types` so an SDK that carries fields but
    # drops descriptions or scopes fails precisely that construct. Folding them into
    # `types` would make one missing scope read as "types are broken".
    observations["field_description"] = {
        f"{tname}.{f['name']}": f["description"]
        for tname in AUTHORED_TYPES
        if tname in types
        for f in types[tname].get("fields", [])
        if isinstance(f, dict) and f.get("description")
    }

    observations["field_scope"] = {
        f"{tname}.{f['name']}": f["requires_scope"]
        for tname in AUTHORED_TYPES
        if tname in types
        for f in types[tname].get("fields", [])
        if isinstance(f, dict) and f.get("requires_scope")
    }

    # The compiled key is `deprecation`, not the authored `deprecated`, and it is what
    # `isDeprecated` / `deprecationReason` resolve from — so this asserts the fact
    # reached introspection, which is the whole point of #1025 having implemented it
    # rather than dropped it. The fixture marks a field that also carries a description,
    # so neither field-level construct can pass by carrying the other.
    observations["field_deprecated"] = {
        f"{tname}.{f['name']}": f["deprecation"]
        for tname in AUTHORED_TYPES
        if tname in types
        for f in types[tname].get("fields", [])
        if isinstance(f, dict) and f.get("deprecation")
    }

    # #1513: a localized field compiles to `localized: true` on a String. The flag, not the
    # type, is the observation: an SDK that drops it still authors a String, so `types`
    # stays green and this construct alone names the loss.
    observations["field_localized"] = sorted(
        f"{tname}.{f['name']}"
        for tname in AUTHORED_TYPES
        if tname in types
        for f in types[tname].get("fields", [])
        if isinstance(f, dict) and f.get("localized")
    )

    # `relay: true` is not asserted on the authored type alone — the compiler *acts* on
    # it, and the action is the point. A schema that carried the flag but synthesized no
    # Node interface and no Connection would be a compiler defect this suite should show.
    observations["type_relay"] = {
        "flagged": sorted(name for name in AUTHORED_TYPES if types.get(name, {}).get("relay")),
        "implements_node": sorted(
            name for name in AUTHORED_TYPES if "Node" in types.get(name, {}).get("implements", [])
        ),
        "node_interface_synthesized": "Node" in interfaces,
        "connection_types_synthesized": sorted(
            name for name in ("UserEdge", "UserConnection", "PageInfo") if name in types
        ),
    }

    # A union reaches the compiled schema with its members in the order authored and its
    # description. Keyed on the authored name: the compiler synthesizes unions of its own
    # (a mutation's error union), which no SDK authored.
    observations["unions"] = {
        name: {
            "member_types": unions[name].get("member_types"),
            "description": unions[name].get("description"),
        }
        for name in AUTHORED_UNIONS
        if name in unions
    }

    observations.update(_federation(compiled.get("federation") or {}))

    observations["type_is_error"] = sorted(
        name for name in AUTHORED_TYPES if types.get(name, {}).get("is_error")
    )

    # Every key is asserted, not merely the relationship's presence, and the reason is
    # what the compiler had to do to let it through (#1266). A relationship names SQL
    # **columns**, while the fixture declares the column as the camelCase field `fkUser`;
    # the compiler resolves one to the other and refuses a join column no field on that
    # side publishes, a target type that is not declared, and a target no *list* query
    # returns. So a relationship appearing here is one the compiler resolved `fk_user`
    # against `Order.fkUser` and `User.id` and found `tenantOrders` behind — not a blob
    # it copied across.
    #
    # Both cardinalities are declared because which key is read off which side swaps with
    # them: `OneToMany` reads `referenced_key` off the declaring type, `ManyToOne` reads
    # `foreign_key`. A fixture with one direction only would be uniform in exactly the
    # dimension that selects the branch.
    observations["type_relationships"] = {
        name: [
            {
                "name": rel.get("name"),
                "target_type": rel.get("target_type"),
                "cardinality": rel.get("cardinality"),
                "foreign_key": rel.get("foreign_key"),
                "referenced_key": rel.get("referenced_key"),
            }
            for rel in types.get(name, {}).get("relationships", [])
            if isinstance(rel, dict)
        ]
        for name in AUTHORED_TYPES
        if types.get(name, {}).get("relationships")
    }

    # `subscription_policy` is threaded verbatim onto the compiled type (#1657); the
    # observation is the policy each authored type carries, absent ones omitted.
    observations["type_subscription_policy"] = {
        name: types[name]["subscription_policy"]
        for name in AUTHORED_TYPES
        if types.get(name, {}).get("subscription_policy")
    }

    # Asserted as one observation because one declaration produces all of it. The
    # `computed` half is only visible here: the flag itself is never emitted (the compiler
    # denies unknown fields), so the sole evidence an SDK honoured it is that `slug` is on
    # the type and absent from both input objects. A projection that read the type alone
    # would pass for an SDK that put a server-assigned field in `CreateTicketInput`.
    observations["type_crud"] = {
        # `{}` rather than a dict of Nones when the type is absent: `run.py::exercised`
        # asks whether ANY sub-observation is truthy, and a dict whose values are all
        # empty is still a truthy dict. Filled in, the `minimal` fixture — which declares
        # no CRUD at all — would count as exercising this construct, and every SDK that
        # declared the gap would then be reported as declaring it falsely.
        "type": (
            {"sql_source": types[CRUD_TYPE].get("sql_source"), "fields": _fields(types[CRUD_TYPE])}
            if CRUD_TYPE in types
            else {}
        ),
        "input_types": {
            name: {"fields": _fields(input_types[name])}
            for name in CRUD_INPUT_TYPES
            if name in input_types
        },
        "queries": {
            name: {
                "return_type": queries[name].get("return_type"),
                "returns_list": queries[name].get("returns_list"),
                "nullable": queries[name].get("nullable"),
                "sql_source": queries[name].get("sql_source"),
                "auto_params": queries[name].get("auto_params"),
                "arguments": [
                    {"name": a.get("name"), "type": a.get("arg_type"), "nullable": a.get("nullable")}
                    for a in queries[name].get("arguments", [])
                    if isinstance(a, dict)
                ],
            }
            for name in CRUD_QUERIES
            if name in queries
        },
        "mutations": {
            name: {
                "return_type": mutations[name].get("return_type"),
                "operation": _operation_kind(mutations[name]),
                "sql_source": mutations[name].get("sql_source"),
                "arguments": [
                    {"name": a.get("name"), "type": a.get("arg_type"), "nullable": a.get("nullable")}
                    for a in mutations[name].get("arguments", [])
                    if isinstance(a, dict)
                ],
            }
            for name in CRUD_MUTATIONS
            if name in mutations
        },
    }

    observations["input_types"] = {
        name: {"fields": _fields(input_types[name])}
        for name in AUTHORED_INPUT_TYPES
        if name in input_types
    }

    # #1635: the rules an input field declares compile onto the field, in the compiled
    # spelling; the server holds every value written at the field to them. Keyed by
    # `Input.field`, so a rule an SDK drops, reorders or misspells names its field.
    observations["input_field_rules"] = {
        f"{name}.{f['name']}": f["validation_rules"]
        for name in AUTHORED_INPUT_TYPES
        if name in input_types
        for f in input_types[name].get("fields", [])
        if isinstance(f, dict) and f.get("validation_rules")
    }

    observations["enums"] = {
        name: [v.get("name") for v in enums[name].get("values", []) if isinstance(v, dict)]
        for name in AUTHORED_ENUMS
        if name in enums
    }

    # #1611: what each member is stored as, as compiled: its value, or `None` when it is
    # stored as its name. `enums` above sees the names alone, so an SDK that dropped every
    # value (each one did but Python's) still passed it.
    observations["enum_values"] = {
        name: [
            [v.get("name"), v.get("value")]
            for v in enums[name].get("values", [])
            if isinstance(v, dict)
        ]
        for name in AUTHORED_ENUMS
        if name in enums
    }

    observations["queries"] = {
        name: {
            "return_type": queries[name].get("return_type"),
            "returns_list": queries[name].get("returns_list"),
            "nullable": queries[name].get("nullable"),
            "sql_source": queries[name].get("sql_source"),
        }
        for name in AUTHORED_QUERIES
        if name in queries
    }

    observations["query_arguments"] = {
        name: [
            {"name": a.get("name"), "type": a.get("arg_type"), "nullable": a.get("nullable")}
            for a in queries[name].get("arguments", [])
            if isinstance(a, dict)
        ]
        for name in AUTHORED_QUERIES
        if name in queries
    }

    observations["query_inject_params"] = {
        name: queries[name]["inject_params"]
        for name in AUTHORED_QUERIES
        if queries.get(name, {}).get("inject_params")
    }

    observations["query_cache_ttl"] = {
        name: queries[name]["cache_ttl_seconds"]
        for name in AUTHORED_QUERIES
        if queries.get(name, {}).get("cache_ttl_seconds") is not None
    }

    observations["query_requires_role"] = {
        name: queries[name]["requires_role"]
        for name in AUTHORED_QUERIES
        if queries.get(name, {}).get("requires_role")
    }

    # #966's actor allow-list, on both operation kinds. It is a security gate enforced in
    # the same executor arm as `requires_role`, on every transport, so an SDK that cannot
    # author it leaves the gate unwritable in that language — which is why it is asserted
    # rather than left to the `queries` / `mutations` constructs, whose absence would read
    # as "this SDK's queries are broken" instead of "this SDK cannot express the gate"
    # (#1123). The write side is included because `IntermediateMutation::requires_actor`
    # exists and is enforced identically; a query-only construct would gate the half that
    # reads and leave the half that writes undeclared.
    observations["query_requires_actor"] = {
        name: queries[name]["requires_actor"]
        for name in AUTHORED_QUERIES
        if queries.get(name, {}).get("requires_actor")
    }

    # #1305. Read as a **value**, never filtered on truthiness like the four query
    # constructs above, because this key has three meaningful states and one of them is
    # a non-empty string that means "the author declared nothing":
    #
    #   authored a column  → {"column": "created_at"}
    #   authored "none"    → key absent, so `.get` yields None
    #   authored nothing   → "identity", the identity the compiler derives
    #
    # `"identity"` is neither empty nor falsey, so a truthiness filter would show a
    # present, non-empty value for a query whose override was dropped — the one defect
    # this construct exists to see.
    #
    # An SDK that omits the queries entirely produces a short dict, which the per-construct
    # diff shows as missing keys. So "did not author the query" and "authored it but
    # dropped the value" are both visible, and distinguishable from each other.
    observations["query_pagination_order"] = {
        name: queries[name].get("pagination_order")
        for name in PAGINATION_QUERIES
        if name in queries
    }

    observations["mutations"] = {
        name: {
            "return_type": mutations[name].get("return_type"),
            "operation": _operation_kind(mutations[name]),
            "sql_source": mutations[name].get("sql_source"),
        }
        for name in AUTHORED_MUTATIONS
        if name in mutations
    }

    observations["mutation_arguments"] = {
        name: [
            {"name": a.get("name"), "type": a.get("arg_type"), "nullable": a.get("nullable")}
            for a in mutations[name].get("arguments", [])
            if isinstance(a, dict)
        ]
        for name in AUTHORED_MUTATIONS
        if name in mutations
    }

    # #1513: a localized mutation argument, which the server coerces to a locale map.
    observations["mutation_argument_localized"] = sorted(
        f"{name}({a['name']})"
        for name in AUTHORED_MUTATIONS
        if name in mutations
        for a in mutations[name].get("arguments", [])
        if isinstance(a, dict) and a.get("localized")
    )

    observations["mutation_invalidates_views"] = {
        name: mutations[name]["invalidates_views"]
        for name in AUTHORED_MUTATIONS
        if mutations.get(name, {}).get("invalidates_views")
    }

    observations["mutation_invalidates_fact_tables"] = {
        name: mutations[name]["invalidates_fact_tables"]
        for name in AUTHORED_MUTATIONS
        if mutations.get(name, {}).get("invalidates_fact_tables")
    }

    # The role gate on the write side. `query_requires_role` has been a construct since
    # this suite was written and the mutation half never was, so `requires_role` reached
    # eleven mutation builders with nothing comparing the result — which is how Go came to
    # have `QueryDefinition.RequiresRole` and no `MutationDefinition.RequiresRole` at all,
    # found by inspection rather than by a gate (#1253). The manifest's `unsupported` map
    # can only declare a gap for a construct that exists, so until this key was here the
    # gap was not even declarable.
    observations["mutation_requires_role"] = {
        name: mutations[name]["requires_role"]
        for name in AUTHORED_MUTATIONS
        if mutations.get(name, {}).get("requires_role")
    }

    # An operation only functions may call (`expose = "functions"`). The compiled schema
    # writes the key only for that audience, so an SDK that drops it compiles cleanly to an
    # operation every client is served: the one its author kept from them.
    observations["operation_expose"] = {
        f"{kind}:{name}": section[name]["expose"]
        for kind, section, names in (
            ("query", queries, AUTHORED_QUERIES),
            ("mutation", mutations, AUTHORED_MUTATIONS),
        )
        for name in names
        if section.get(name, {}).get("expose")
    }

    observations["mutation_requires_actor"] = {
        name: mutations[name]["requires_actor"]
        for name in AUTHORED_MUTATIONS
        if mutations.get(name, {}).get("requires_actor")
    }

    # A mutation that opts out of transaction retry (#1936). The compiled schema writes the
    # flag only when it is `false`, so an SDK that drops the keyword compiles cleanly to a
    # mutation the server retries: the very repeat the author opted out of.
    # Observed as the names that opt out: a map to `false` would read as unexercised.
    observations["mutation_retry_on_abort"] = sorted(
        name
        for name in AUTHORED_MUTATIONS
        if mutations.get(name, {}).get("retry_on_abort") is False
    )

    # A subscription is asserted whole rather than by presence. Every SDK that shipped one
    # emitted `entity_type`/`nullable`/`operation` against an `IntermediateSubscription`
    # that has none of them and denies unknown fields, so three SDKs failed the compile and
    # two — PHP and Java — emitted no `subscriptions` key at all and had the section
    # silently dropped from a compile that then reported success (#1024). Nothing caught
    # either, because this construct did not exist and the conformance suite is the only
    # gate that compiles SDK output.
    #
    # `filter` is projected as the compiler lowered it: the authored
    # `{conditions: [{argument, path}]}` becomes `{argument_paths: {...}}`, so an SDK that
    # emitted the authoring shape verbatim into a place the compiler does not read it
    # would show an empty map here rather than a match.
    observations["subscriptions"] = {
        name: {
            "return_type": subscriptions[name].get("return_type"),
            "description": subscriptions[name].get("description"),
            "topic": subscriptions[name].get("topic"),
            "arguments": [
                {"name": a.get("name"), "type": a.get("arg_type"), "nullable": a.get("nullable")}
                for a in subscriptions[name].get("arguments", [])
                if isinstance(a, dict)
            ],
            "argument_paths": (subscriptions[name].get("filter") or {}).get("argument_paths"),
            "fields": subscriptions[name].get("fields"),
        }
        for name in AUTHORED_SUBSCRIPTIONS
        if name in subscriptions
    }

    # Every key of `vector_config` is asserted, not just its presence, because two of
    # the three have serde defaults: an SDK that emits `dimensions` alone compiles to
    # hnsw + cosine and would pass a presence check while having silently chosen the
    # index and the metric for the author. The fixture therefore declares a non-default
    # `index_type` and `distance_metric` on every field.
    #
    # The field type is asserted here too, and not left to `types`, because it is what
    # the compiler acted on: `vector_config` is refused on a non-vector field, a binary
    # metric is refused on a float vector and vice versa, and `ivf_flat` is refused where
    # pgvector ships no operator class — so a config that survives next to its declared
    # type is a config the compiler checked against pgvector's own table.
    observations["vector_fields"] = {
        name: {
            "sql_source": types[name].get("sql_source"),
            "fields": _vector_fields(types[name]),
        }
        for name in AUTHORED_VECTOR_TYPES
        if name in types
    }

    observations["list_fields"] = (
        {"sql_source": types[LIST_TYPE].get("sql_source"), "fields": _fields(types[LIST_TYPE])}
        if LIST_TYPE in types
        else {}
    )

    # #1737: the embedding compiled, which it does only declared and borne out; the flag on
    # the compiled field is what the declaration left behind.
    observations["field_scoped_like_parent"] = (
        {
            "sql_source": types[SCOPED_EMBEDDING_TYPE].get("sql_source"),
            "fields": [
                {
                    "name": f.get("name"),
                    "type": f.get("field_type"),
                    "nullable": f.get("nullable"),
                    "scoped_like_parent": bool(f.get("scoped_like_parent")),
                }
                for f in types[SCOPED_EMBEDDING_TYPE].get("fields", [])
                if isinstance(f, dict)
            ],
            "query": {
                "return_type": queries[SCOPED_EMBEDDING_QUERY].get("return_type"),
                "returns_list": queries[SCOPED_EMBEDDING_QUERY].get("returns_list"),
                "inject_params": queries[SCOPED_EMBEDDING_QUERY].get("inject_params"),
            },
        }
        if SCOPED_EMBEDDING_TYPE in types and SCOPED_EMBEDDING_QUERY in queries
        else {}
    )

    observations["list_arguments"] = (
        {
            "return_type": queries[LIST_QUERY].get("return_type"),
            "returns_list": queries[LIST_QUERY].get("returns_list"),
            "arguments": [
                {"name": a.get("name"), "type": a.get("arg_type"), "nullable": a.get("nullable")}
                for a in queries[LIST_QUERY].get("arguments", [])
                if isinstance(a, dict)
            ],
        }
        if LIST_QUERY in queries
        else {}
    )

    observations["bigint_field"] = (
        {"sql_source": types[BIGINT_TYPE].get("sql_source"), "fields": _fields(types[BIGINT_TYPE])}
        if BIGINT_TYPE in types
        else {}
    )

    observations["bigint_argument"] = (
        {
            "return_type": queries[BIGINT_QUERY].get("return_type"),
            "returns_list": queries[BIGINT_QUERY].get("returns_list"),
            "arguments": [
                {"name": a.get("name"), "type": a.get("arg_type"), "nullable": a.get("nullable")}
                for a in queries[BIGINT_QUERY].get("arguments", [])
                if isinstance(a, dict)
            ],
        }
        if BIGINT_QUERY in queries
        else {}
    )

    observations["localdatetime_field"] = (
        {
            "sql_source": types[LOCALDATETIME_TYPE].get("sql_source"),
            "fields": _fields(types[LOCALDATETIME_TYPE]),
        }
        if LOCALDATETIME_TYPE in types
        else {}
    )

    observations["type_periods"] = (
        {
            "sql_source": types[PERIOD_TYPE].get("sql_source"),
            "fields": [
                {**field, "period": f.get("period")} if f.get("period") else field
                for field, f in zip(
                    _fields(types[PERIOD_TYPE]), types[PERIOD_TYPE]["fields"], strict=True
                )
            ],
        }
        if PERIOD_TYPE in types
        else {}
    )

    observations["localdatetime_argument"] = (
        {
            "return_type": queries[LOCALDATETIME_QUERY].get("return_type"),
            "returns_list": queries[LOCALDATETIME_QUERY].get("returns_list"),
            "arguments": [
                {"name": a.get("name"), "type": a.get("arg_type"), "nullable": a.get("nullable")}
                for a in queries[LOCALDATETIME_QUERY].get("arguments", [])
                if isinstance(a, dict)
            ],
        }
        if LOCALDATETIME_QUERY in queries
        else {}
    )

    observations["exact_scalar_field"] = (
        {
            "sql_source": types[EXACT_SCALAR_TYPE].get("sql_source"),
            "fields": _fields(types[EXACT_SCALAR_TYPE]),
        }
        if EXACT_SCALAR_TYPE in types
        else {}
    )

    observations["exact_scalar_argument"] = (
        {
            "return_type": queries[EXACT_SCALAR_QUERY].get("return_type"),
            "returns_list": queries[EXACT_SCALAR_QUERY].get("returns_list"),
            "arguments": [
                {"name": a.get("name"), "type": a.get("arg_type"), "nullable": a.get("nullable")}
                for a in queries[EXACT_SCALAR_QUERY].get("arguments", [])
                if isinstance(a, dict)
            ],
        }
        if EXACT_SCALAR_QUERY in queries
        else {}
    )

    # The compiled `functions` section is a SIBLING of the compiled schema, not one of
    # its fields — `fraiseql-core` knows nothing about functions — so it is read off the
    # top-level object rather than out of a `_by_name` index.
    #
    # Deliberately NOT filtered to `AUTHORED_FUNCTIONS`. Filtering would make an SDK that
    # camelCases the name project to `{}`, which reads as "authored no function"; keeping
    # every definition makes it project to `{"notifyApproved": …}`, which says what
    # actually happened and which `casing_hint` can then explain. The name is the module
    # file stem, so getting it wrong is not cosmetic.
    function_section = compiled.get("functions") or {}
    observations["function_definition"] = {
        definition["name"]: {
            "trigger": definition.get("trigger"),
            "runtime": definition.get("runtime"),
            "timeout_ms": definition.get("timeout_ms"),
            "when": definition.get("when"),
            "re_runnable": definition.get("re_runnable"),
        }
        for definition in (function_section.get("definitions") or [])
        if isinstance(definition, dict) and "name" in definition
    }

    # The operations each function declares it calls. Absent and empty are opposites
    # (any operation, and none), so the observation keeps the key only where the author
    # wrote it: an SDK that drops an empty list compiles cleanly to a function allowed
    # every operation, the one its author allowed none.
    observations["function_operations"] = {
        definition["name"]: definition["operations"]
        for definition in (function_section.get("definitions") or [])
        if isinstance(definition, dict) and "name" in definition and "operations" in definition
    }

    # The binding a function-backed root field declares (#1329), plus the function
    # it names, projected together because the compiler refuses either alone.
    #
    # The `function` key is asserted by exact value, not by presence: it is the
    # module file stem, so an SDK that applies its usual camelCasing to config
    # *values* publishes `previewQuote` and the author's `preview_quote.ts` is never
    # found. The argument list rides along because it is what the function is
    # invoked with — an SDK that carries the binding and drops the arguments
    # produces a field that compiles, resolves, and is handed nothing.
    #
    # `sql_source` is asserted to be absent rather than left unmentioned. A builder
    # that defaults it (from the return type, say) produces a query that reads as
    # SQL-backed to every consumer that checks `sql_source.is_some()`, and the
    # compile still succeeds — so the absence is the observation, not a non-fact.
    function_backed = queries.get(FUNCTION_BACKED_QUERY) or {}
    backing = next(
        (
            d
            for d in (function_section.get("definitions") or [])
            if isinstance(d, dict) and d.get("name") == FUNCTION_BACKED_FUNCTION
        ),
        None,
    )
    observations["function_backed_query"] = {
        "query": {
            "function": function_backed.get("function"),
            "sql_source": function_backed.get("sql_source"),
            "arguments": [
                {"name": a.get("name"), "type": a.get("arg_type"), "nullable": a.get("nullable")}
                for a in function_backed.get("arguments", [])
                if isinstance(a, dict)
            ],
        }
        if function_backed
        else {},
        "function": {"trigger": backing.get("trigger")} if backing else {},
    }

    # A fact table (AF 3, ruling AK 1): what it declares, and the type it is read as.
    #
    # `type_name` is asserted by value, not by presence, and it is the point of the
    # construct: an unlinked fact table compiles and serves aggregates with no field gate
    # (AB 1), so an SDK that drops the link produces a schema that works and is less safe.
    # Its survival is also the compiler having acted on it — `compile` loads what it writes
    # (AF 4), and the load refuses a link whose type lacks a name the table declares.
    #
    # Not filtered to the authored table, for the reason `function_definition` is not: an
    # SDK that renames the table should project to what it actually emitted.
    def _fact_table(table: dict[str, Any]) -> dict[str, Any]:
        dimensions = table.get("dimensions") or {}
        return {
            "type_name": table.get("type_name"),
            # #1799: `row_scope` is asserted by value. An SDK that drops it emits a fact
            # table the compiler refuses when its type is read per tenant.
            "row_scope": table.get("row_scope"),
            # #1800: `inject_params` is asserted by value. An SDK that drops it emits a fact
            # table whose aggregates read every caller's rows.
            "inject_params": table.get("inject_params"),
            # #1459: a measure's `additivity` is asserted by value. An SDK that drops it emits
            # a schema that compiles and sums a balance across days under a `200`.
            "measures": [
                {
                    "name": m.get("name"),
                    "sql_type": m.get("sql_type"),
                    "nullable": m.get("nullable"),
                    "additivity": m.get("additivity"),
                }
                for m in table.get("measures", [])
                if isinstance(m, dict)
            ],
            "dimensions": {
                "name": dimensions.get("name"),
                "paths": [
                    {
                        "name": p.get("name"),
                        "json_path": p.get("json_path"),
                        "data_type": p.get("data_type"),
                    }
                    for p in dimensions.get("paths", [])
                    if isinstance(p, dict)
                ],
            },
            "denormalized_filters": [
                {"name": f.get("name"), "sql_type": f.get("sql_type"), "indexed": f.get("indexed")}
                for f in table.get("denormalized_filters", [])
                if isinstance(f, dict)
            ],
        }

    # #2343: a table whose edges are read from a finer one, asserted by value, as
    # `{table: edges_from}`. The linked table is kept out of every other fact-table
    # observation, so an SDK that cannot link a grain does not author it and declares that
    # one gap. An SDK that drops the link emits a table that refuses every range splitting
    # its rows, where the author declared them answerable.
    all_fact_tables = compiled.get("fact_tables") or {}
    observations["fact_table_linked_grain"] = {
        name: table["grain"]["edges_from"]
        for name, table in sorted(all_fact_tables.items())
        if isinstance(table, dict)
        and isinstance(table.get("grain"), dict)
        and table["grain"].get("edges_from") is not None
    }
    fact_tables = {
        name: table
        for name, table in all_fact_tables.items()
        if name not in observations["fact_table_linked_grain"]
    }
    observations["fact_tables"] = {
        name: _fact_table(table)
        for name, table in sorted(fact_tables.items())
        if isinstance(table, dict)
    }

    # The column a measure is stored in, when it is not its name, asserted by value. Kept
    # out of `fact_tables` so an SDK that authors fact tables and cannot name a measure's
    # column declares that one gap. An SDK that drops it emits a measure the compiler reads
    # from a column the relation does not have.
    observations["fact_table_measure_column"] = {
        name: columns
        for name, table in sorted(fact_tables.items())
        if isinstance(table, dict)
        and (
            columns := {
                m["name"]: m["column"]
                for m in table.get("measures", [])
                if isinstance(m, dict) and m.get("column") is not None
            }
        )
    }

    # #1909: the hierarchy an `ltree` denormalized filter names, asserted by value. It is
    # kept out of `fact_tables` so an SDK that authors fact tables and cannot name a
    # hierarchy declares that one gap. Its survival is also the compiler having acted on
    # it: `compile` loads what it writes (AF 4), and the load refuses a link no
    # `[hierarchies]` table declares, which `project_toml` derives from the export.
    observations["fact_table_hierarchy"] = {
        name: links
        for name, table in sorted(fact_tables.items())
        if isinstance(table, dict)
        and (
            links := {
                f["name"]: f["hierarchy"]
                for f in table.get("denormalized_filters", [])
                if isinstance(f, dict) and f.get("hierarchy") is not None
            }
        )
    }

    # #1794: the period a rolled-up fact table's row stands for, asserted by value. It is
    # kept out of `fact_tables` so an SDK that authors fact tables and cannot declare a
    # grain declares that one gap. An SDK that drops it emits a table whose aggregates
    # answer a range that splits a row with whole-period totals, under a `200`.
    observations["fact_table_grain"] = {
        name: table["grain"]
        for name, table in sorted(fact_tables.items())
        if isinstance(table, dict) and table.get("grain") is not None
    }

    observers = _by_name(compiled.get("observers"))
    observations["observer_webhook"] = _observer_actions(
        observers, "webhook", lambda key: key not in WEBHOOK_HEADER_KEYS
    )
    observations["observer_webhook_headers"] = {
        name: entry["actions"]
        for name, entry in _observer_actions(
            observers, "webhook", lambda key: key in WEBHOOK_HEADER_KEYS
        ).items()
    }
    observations["observer_slack"] = _observer_actions(observers, "slack", lambda _key: True)
    observations["observer_email"] = _observer_actions(observers, "email", lambda _key: True)
    observations["observer_condition"] = {
        name: observers[name]["condition"]
        for name in AUTHORED_OBSERVERS
        if name in observers and observers[name].get("condition")
    }

    default_retry = observers.get(DEFAULT_RETRY_OBSERVER)
    observations["observer_retry_default"] = (
        {DEFAULT_RETRY_OBSERVER: default_retry.get("retry")} if default_retry else {}
    )

    # Every key of every action, `type` included, so a destination added beside the one
    # written is a difference. An empty map is left out, as `_observer_actions` does.
    one_destination = observers.get(ONE_DESTINATION_OBSERVER)
    observations["observer_one_destination"] = (
        {
            ONE_DESTINATION_OBSERVER: [
                {key: value for key, value in action.items() if value != {}}
                for action in one_destination.get("actions") or []
                if isinstance(action, dict)
            ]
        }
        if one_destination
        else {}
    )

    missing = set(CONSTRUCTS) - set(observations)
    if missing:
        raise AssertionError(
            f"project() declares constructs it does not emit: {sorted(missing)}. "
            "Every entry in CONSTRUCTS must produce an observation key."
        )
    return observations
