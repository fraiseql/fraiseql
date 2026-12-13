"""The `full` conformance fixture, authored with the Python SDK's public API.

Every declaration here exists to survive `fraiseql compile` and be observable in the
compiled artifact — see `sdks/official/conformance/canonical.md` for the construct-by-
construct rationale and `sdks/official/conformance/project.py` for what is asserted.

The module opens with `from __future__ import annotations` deliberately. It is what
modern Python does, it is what this repository's own `TCH` lint rules push authors
towards, and under it every annotation the decorators see is a *string*. The function
path used to hand those strings straight through, so `name: str | None` exported as a
required argument of a nonexistent type `str | None` (#924) — silent until the compiler
rejected the return type. Removing this line does not weaken a test; it removes the only
place the deferred-annotation path is exercised end to end.
"""

from __future__ import annotations

import decimal
import uuid
from enum import Enum
from typing import Annotated

import fraiseql
from fraiseql.scalars import (
    ID,
    BigInt,
    BitVector,
    Date,
    HalfVector,
    LocalDateTime,
    SparseVector,
    Vector,
)


# The relationship pair is declared in both directions on purpose (#1266): which join
# column is read off which side swaps with the cardinality, so a fixture carrying only
# `OneToMany` would be uniform in exactly the dimension that selects the branch. The keys
# name SQL **columns** (`fk_user`) while `Order` publishes the field as `fkUser`, so an
# SDK that emitted the declared field name instead would compile to nothing the executor
# can follow — and the compiler refuses it rather than serving an empty embed on a 200.
@fraiseql.type(
    sql_source="v_user",
    relay=True,
    relationships=[
        fraiseql.Relationship(
            name="orders",
            target_type="Order",
            cardinality="OneToMany",
            foreign_key="fk_user",
            referenced_key="id",
        )
    ],
)
class User:
    id: ID
    email: str
    # Localized (#1513): a String stored as a locale map. Field metadata still applies.
    name: Annotated[
        fraiseql.Localized[str] | None,
        fraiseql.field(description='The user\'s "display" name', deprecated="use displayName"),
    ] = None
    salary: Annotated[float | None, fraiseql.field(requires_scope="read:User.salary")] = None
    # Two words and a digit segment, deliberately (#1249). A one-word name spells the same
    # in every convention, so a fixture made only of them cannot tell an SDK that
    # translates snake_case to camelCase from one that emits the identifier verbatim —
    # uniform in the dimension that selects the branch. `phone_1` is the second, narrower
    # question: the reference collapses a digit segment onto the previous word
    # (`phone_1` → `phone1`, `dns_1_id` → `dns1Id`), and a helper written `/_([a-z])/`
    # silently does not.
    last_login_at: str | None = None
    phone_1: str | None = None


@fraiseql.type(
    sql_source="v_order",
    relationships=[
        fraiseql.Relationship(
            name="user",
            target_type="User",
            cardinality="ManyToOne",
            foreign_key="fk_user",
            referenced_key="id",
        )
    ],
    subscription_policy={"owner_path": "$.fk_user", "identity_field": "user_id"},
)
class Order:
    id: ID
    total: float
    status: str
    # The column `User.orders` joins on, published under the naming convention. Its
    # presence is what lets the compiler resolve `fk_user` to a declared field of the
    # child side; without it the pair above is a compile error.
    fk_user: ID


# `crud=True` is an authoring-time expansion, not a compiled key: the compiler has no
# `crud` concept, so the only evidence an SDK implements it is that the operations and
# input objects it should produce are IN the compiled schema. Nothing asserted that, and
# what the nine generating SDKs produced had drifted three ways — Dart's generator had no
# caller and Ruby's only its own tests (#1241, #1242), Python pointed the mutations at
# `create_ticket` where the other eight wrote `fn_create_ticket` (#1243), and three SDKs
# emitted flat arguments where six emitted an input object (#1246).
#
# `slug` is computed, which is authoring-time too and observable only here: a client
# cannot supply a server-assigned field, so it must be absent from both input objects
# while remaining present on the type. Emitting the flag itself makes the whole document
# uncompilable — `IntermediateField` has no `computed` member and denies unknown fields
# (#927, #1183, #1244).
# The type name is two words on purpose. `Ticket` cannot tell `ticket` from `ticket`, so a
# fixture using it would have passed for the six SDKs that name generated operations in
# snake_case while every hand-authored operation beside them is camelCase (#1247).
# `SupportTicket` makes `supportTicket` and `support_ticket` different strings.
#
# `due_date` is two words for the same reason, and it is here rather than only on `User`
# because the generated input objects are built from the type's fields: Ruby camelCased
# them in `crud_generator` and not in `TypeBuilder`, so one schema emitted `due_date` on
# the type and `dueDate` in `CreateSupportTicketInput` (#1249). Only a two-word field on
# a `crud` type can see that disagreement.
@fraiseql.type(sql_source="v_support_ticket", crud=True)
class SupportTicket:
    id: int
    title: str
    due_date: str
    slug: Annotated[str, fraiseql.field(computed=True)]


@fraiseql.error
class UserNotFound:
    message: str
    code: str


@fraiseql.type(sql_source="v_document")
class Document:
    id: ID
    embedding: Annotated[
        Vector,
        fraiseql.field(
            vector_config=fraiseql.VectorConfig(
                dimensions=1536, index_type="ivf_flat", distance_metric="l2"
            )
        ),
    ]
    fingerprint: Annotated[
        BitVector,
        fraiseql.field(
            vector_config=fraiseql.VectorConfig(
                dimensions=768, index_type="hnsw", distance_metric="hamming"
            )
        ),
    ]
    compact: Annotated[
        HalfVector | None,
        fraiseql.field(
            vector_config=fraiseql.VectorConfig(
                dimensions=1536, index_type="hnsw", distance_metric="inner_product"
            )
        ),
    ] = None
    terms: Annotated[
        SparseVector | None,
        fraiseql.field(
            vector_config=fraiseql.VectorConfig(
                dimensions=30000, index_type="none", distance_metric="cosine"
            )
        ),
    ] = None
    similarity: Annotated[float, fraiseql.field(vector_distance="embedding")]


# Lists (#1586, #1608): every position non-null unless written `| None`, at every level.
@fraiseql.type(sql_source="v_reading_series")
class ReadingSeries:
    id: ID
    labels: list[str]
    readings: list[float | None] | None = None
    grid: list[list[float | None]]


# #2258: a 64-bit integer is `fraiseql.BigInt`; a plain `int` stays `Int`.
@fraiseql.type(sql_source="v_ledger_entry")
class LedgerEntry:
    id: ID
    amount: BigInt
    balance: BigInt | None = None
    transfer_ids: list[BigInt]


# #2177: a date and time with no offset is `fraiseql.LocalDateTime`; a `datetime` stays
# `DateTime`.
@fraiseql.type(sql_source="v_shift_slot")
class ShiftSlot:
    id: ID
    starts_at: LocalDateTime
    ends_at: LocalDateTime | None = None
    breaks_at: list[LocalDateTime]


# A period: the compiler adds its flags, `isActive` (renamed), `isPast` and `isFuture`.
@fraiseql.type(sql_source="v_booking")
class Booking:
    id: ID
    start_date: Date
    end_date: Date | None = None
    time_zone: str | None = None
    cancelled: bool | None = None
    stay = fraiseql.Period(
        start="start_date",
        end="end_date",
        zone="time_zone",
        exclude_when="cancelled",
        flags=("is_active", "is_past", "is_future"),
    )


# #2274: the stdlib's `decimal.Decimal` and `uuid.UUID` are `Decimal` and `UUID`; an `id`
# of a UUID is `ID`.
@fraiseql.type(sql_source="v_price_quote")
class PriceQuote:
    id: uuid.UUID
    amount: decimal.Decimal
    fx_rate: decimal.Decimal | None = None
    deltas: list[decimal.Decimal]
    request_id: uuid.UUID
    issuer_id: uuid.UUID | None = None


# #1737: `Order` is scoped by `tenant_orders`, so a type that embeds it says it is scoped
# alike, and its own query bears that out.
@fraiseql.type(sql_source="v_order_shipment")
class OrderShipment:
    id: ID
    order: Annotated[Order, fraiseql.field(scoped_like_parent=True)]


# The federation constructs own these four types (`project.AUTHORED_FEDERATION_TYPES`):
# an entity with a shareable field and a hidden one, an extended entity whose key is
# owned elsewhere, an entity on a composite key, and a keyless shareable value type.
@fraiseql.type(sql_source="v_product", key_fields=["id"])
class Product:
    id: ID
    name: Annotated[str, fraiseql.field(shareable=True)]
    internal_code: Annotated[str, fraiseql.field(inaccessible=True)]


@fraiseql.type(sql_source="v_warehouse", key_fields=["id"], extends=True)
class Warehouse:
    id: Annotated[ID, fraiseql.field(external=True)]
    stock: int | None


@fraiseql.type(sql_source="v_shipment", key_fields=["tenant_id", "id"])
class Shipment:
    tenant_id: ID
    id: ID
    carrier: str


@fraiseql.type(shareable=True)
class Money:
    amount: float
    currency: str


@fraiseql.union(members=[User, Order])
class ActivityItem:
    """A user or an order on the activity feed."""


@fraiseql.enum
class OrderStatus(Enum):
    PENDING = "PENDING"
    SHIPPED = "SHIPPED"
    CANCELLED = "CANCELLED"


@fraiseql.enum
class Priority(Enum):
    LOW = 1
    HIGH = 3


@fraiseql.enum
class Delivery(Enum):
    IN_TRANSIT = "transit"
    ARRIVED = "ARRIVED"


@fraiseql.input
class CreateUserInput:
    email: Annotated[
        str, fraiseql.field(rules=[fraiseql.rule.email(), fraiseql.rule.length(max=255)])
    ]
    name: str | None = None
    # A hand-authored input type's field names are a third registration path, distinct
    # from a type's fields and from the input objects a `crud` type generates (#1249
    # covered those two). `display_name` is two words so the path is exercised at all.
    display_name: Annotated[
        str | None,
        fraiseql.field(
            rules=[
                fraiseql.rule.all_of(
                    fraiseql.rule.length(min=1, max=64),
                    fraiseql.rule.pattern("[A-Za-z ]+", message="letters and spaces"),
                )
            ]
        ),
    ] = None


@fraiseql.query(sql_source="v_user")
def users() -> list[User]:
    pass


@fraiseql.query(sql_source="v_user", expose="functions")
def user(id: ID) -> User | None:
    pass


@fraiseql.query(sql_source="v_order_shipment", inject={"tenant_id": "jwt:tenant_id"})
def tenant_order_shipments() -> list[OrderShipment]:
    pass


@fraiseql.query(sql_source="v_ledger_entry")
def ledger_entries_by_account(
    account_number: BigInt, transfer_ids: list[BigInt] | None = None
) -> list[LedgerEntry]:
    pass


@fraiseql.query(sql_source="v_shift_slot")
def shift_slots_starting_after(
    starts_after: LocalDateTime, except_at: list[LocalDateTime] | None = None
) -> list[ShiftSlot]:
    pass


@fraiseql.query(sql_source="v_price_quote")
def price_quotes_by_request(
    request_id: uuid.UUID, min_amount: decimal.Decimal | None = None
) -> list[PriceQuote]:
    pass


@fraiseql.query(sql_source="v_reading_series")
def reading_series_by_ids(ids: list[ID]) -> list[ReadingSeries]:
    pass


@fraiseql.query(
    sql_source="v_order",
    inject={"tenant_id": "jwt:tenant_id"},
    cache_ttl_seconds=300,
    requires_role="admin",
    # #966's actor allow-list, enforced in the same executor gate as `requires_role` on
    # every transport. It was authorable only by hand-writing `schema.json`, which is the
    # thing every SDK exists to avoid — and a security gate that eleven authoring
    # languages cannot express is a gate nobody can turn on (#1123).
    requires_actor=["human_user", "service_account"],
)
def tenant_orders(include_archived: bool | None = None) -> list[Order]:
    pass


# #1305: the three authored states of `pagination_order`, one query each, because one
# query can demonstrate only one. The key decides the total order a `LIMIT`/`OFFSET` page
# falls back to; losing it does not empty a result or fail a compile, it produces a
# different total order over the same rows.
#
# In this SDK the key reaches `schema.json` through `@fraiseql.query(**config_kwargs)`,
# which passes unknown keys verbatim. That is what made Python the only SDK carrying it
# before #1305 — coverage by accident. Authoring it here is what turns the passthrough
# into a contract: the compiled value is now compared, so a passthrough that stopped
# working would fail this gate instead of silently re-ordering someone's pages.


@fraiseql.query(sql_source="v_user", pagination_order="created_at")
def paged_by_column() -> list[User]:
    pass


# `"none"` keeps a self-ordering view's own ORDER BY. It compiles to *no* key at all,
# which is the sharp case: an SDK that drops it emits the derived `"identity"`
# instead, and the view's own ordering is silently replaced.
@fraiseql.query(sql_source="v_user", pagination_order="none")
def paged_self_ordered() -> list[User]:
    pass


# Authors nothing, so the compiler derives `"identity"`. This is the state that
# catches a builder inventing a value where the author declared none — defaulting the
# field to `""` or `"id"` — which no query that authors something can see.
@fraiseql.query(sql_source="v_user")
def paged_derived() -> list[User]:
    pass


@fraiseql.mutation(
    sql_source="fn_create_user",
    operation="insert",
    invalidates_views=["v_user", "v_user_summary"],
    invalidates_fact_tables=["tf_signup"],
    # #1253: the role gate on the write side. `query_requires_role` has been a construct
    # since this suite was written and the mutation half never was, so eleven mutation
    # builders grew `requires_role` with nothing comparing the result — which is how Go
    # came to have it on queries and not on mutations, found by inspection.
    requires_role="admin",
    # The write side carries it too. `IntermediateMutation::requires_actor` exists and is
    # enforced identically, so a query-only rollout would leave the more consequential
    # half of the gate unauthorable with nothing saying so (#1123).
    requires_actor=["service_account"],
)
def create_user(email: str, name: str | None, display_name: fraiseql.Localized[str] | None) -> User:
    pass


@fraiseql.mutation(
    sql_source="fn_place_order",
    operation="insert",
    inject={"user_id": "jwt:sub"},
    invalidates_views=["v_order_summary"],
    invalidates_fact_tables=["tf_sale"],
    retry_on_abort=False,
    expose="functions",
)
def place_order() -> Order:
    pass


@fraiseql.subscription(
    entity_type="Order",
    topic="order_events",
    filter={"conditions": [{"argument": "order_id", "path": "$.id"}]},
    fields=["id", "total"],
)
def order_updated(order_id: ID | None = None) -> Order:
    # No trailing period: the description travels from this docstring, and the canonical
    # fixture's string is what every other SDK passes explicitly.
    """Stream of order update events"""


# #1325: the function authoring path. The name is two words in snake_case on purpose —
# it is the module file stem (`functions/notify_approved.ts`), so it must survive the
# camelCase recasing this SDK applies to every other name it emits.
@fraiseql.function(
    trigger="after:mutation:Order:update",
    timeout_ms=2000,
    when=[{"field": "status", "changed_to": "approved"}],
    operations=["users", "createUser"],
)
def notify_approved() -> None:
    pass


# #1329: a function-backed root query field. The query and the function are one
# declaration in two sections — the compiler refuses a query naming no function and a
# `request:query` function no query names — so they are authored together here.
#
# In this SDK `function=` reaches `schema.json` through `@fraiseql.query(**config_kwargs)`,
# the same verbatim passthrough that carried `pagination_order` before #1305 made it a
# contract. Authoring it here is what turns the passthrough into one again: the compiled
# value is compared, so a passthrough that stopped working fails this gate instead of
# silently producing a field that resolves to nothing.
@fraiseql.function(trigger="request:query", operations=[])
def preview_quote() -> None:
    pass


@fraiseql.query(function="preview_quote")
def quote_preview(sku: str) -> Order | None:
    pass


# AF 3 / ruling AK: a fact table read as `Order`. The link is what gates an aggregate over
# the table as a read of the type; every name it declares is a field of `Order`.
# `tenant_orders` reads `Order` per tenant, so the relation declares that it filters its
# own rows (#1799).
fraiseql.fact_table(
    "tf_sale",
    type_name="Order",
    row_scope="relation",
    # A measure stored under another column: published as `total`, read from `order_total`.
    measures=[{"name": "total", "sql_type": "numeric", "nullable": False, "column": "order_total"}],
    dimensions={
        "name": "data",
        "paths": [{"name": "status", "json_path": "data->>'status'", "data_type": "text"}],
    },
    denormalized_filters=[{"name": "fk_user", "sql_type": "uuid", "indexed": True}],
)

# #1459: an unlinked fact table of balances. A balance is reduced per account and per
# bucket (its last known value) before it is summed across accounts. #1800: a caller reads
# only the balances of the account its token names, a filter the server composes in.
fraiseql.fact_table(
    "tf_account_day",
    inject={"account_id": "jwt:account_id"},
    measures=[
        {
            "name": "closing_balance",
            "sql_type": "numeric",
            "nullable": False,
            "additivity": {
                "kind": "semi_additive",
                "over": "day",
                "using": "last",
                "entity": ["account_id"],
            },
        }
    ],
    denormalized_filters=[
        {"name": "account_id", "sql_type": "bigint", "indexed": True},
        {"name": "day", "sql_type": "date", "indexed": True},
        # #1909: a path column naming its hierarchy.
        {"name": "org_path", "sql_type": "ltree", "indexed": True, "hierarchy": "org"},
    ],
    # #1794: one row per day of `day`.
    grain={"column": "day", "bucket": "day"},
)

# #2343: the same rows rolled up per month. A range that splits a month is answered from
# the whole months and `tf_account_day`'s rows around them: the two tables are one table
# at two grains, so every declaration but the grain is `tf_account_day`'s.
fraiseql.fact_table(
    "tf_account_month",
    inject={"account_id": "jwt:account_id"},
    measures=[
        {
            "name": "closing_balance",
            "sql_type": "numeric",
            "nullable": False,
            "additivity": {
                "kind": "semi_additive",
                "over": "day",
                "using": "last",
                "entity": ["account_id"],
            },
        }
    ],
    denormalized_filters=[
        {"name": "account_id", "sql_type": "bigint", "indexed": True},
        {"name": "day", "sql_type": "date", "indexed": True},
        {"name": "org_path", "sql_type": "ltree", "indexed": True, "hierarchy": "org"},
    ],
    grain={"column": "day", "bucket": "month", "edges_from": "tf_account_day"},
)


# #2147: one observer per action kind. Every observer but the last sets its retry; the
# last runs on the server's own policy, so it writes no retry block.
@fraiseql.observer(
    entity="Order",
    event="INSERT",
    actions=[
        fraiseql.webhook(
            url_env="CONFORMANCE_HOOK_URL",
            method="PUT",
            body_template='{"total": {{ total }}}',
            signing_secret_env="CONFORMANCE_HOOK_KEY",
            headers={"X-Source": "conformance"},
            headers_env={"Authorization": "CONFORMANCE_HOOK_TOKEN"},
        )
    ],
    retry=fraiseql.ObserverRetry(
        max_attempts=5, backoff_strategy="linear", initial_delay_ms=200, max_delay_ms=5000
    ),
)
def order_placed_webhook() -> None:
    pass


@fraiseql.observer(
    entity="Order",
    event="UPDATE",
    condition="status == 'shipped'",
    actions=[
        fraiseql.slack("#orders", "Order {{ id }} shipped", webhook_url_env="CONFORMANCE_SLACK_URL")
    ],
    retry=fraiseql.ObserverRetry(
        max_attempts=4, backoff_strategy="exponential", initial_delay_ms=250, max_delay_ms=8000
    ),
)
def order_shipped_slack() -> None:
    pass


@fraiseql.observer(
    entity="Order",
    event="DELETE",
    actions=[fraiseql.email("ops@example.com", "Order deleted", "Order {{ id }} was deleted")],
    retry=fraiseql.ObserverRetry(
        max_attempts=2, backoff_strategy="fixed", initial_delay_ms=500, max_delay_ms=500
    ),
)
def order_deleted_email() -> None:
    pass


@fraiseql.observer(
    entity="Order",
    event="INSERT",
    actions=[fraiseql.email("ops@example.com", "Order created", "Order {{ id }} was created")],
)
def order_created_default_retry() -> None:
    pass


# One destination per action, written as a URL: no default environment variable beside it (#2279).
@fraiseql.observer(
    entity="Order",
    event="UPDATE",
    condition="status == 'refunded'",
    actions=[
        fraiseql.webhook(url="https://hooks.example.com/conformance/refunds"),
        fraiseql.slack(
            "#refunds",
            "Order {{ id }} refunded",
            webhook_url="https://hooks.slack.example.com/services/conformance",
        ),
    ],
)
def order_refunded_direct() -> None:
    pass
