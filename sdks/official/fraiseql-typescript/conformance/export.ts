/**
 * Author the cross-SDK conformance fixture with the TypeScript SDK's public API.
 *
 * Driven by sdks/official/conformance/run.py; see sdks/official/conformance/README.md.
 *
 * The one rule for every SDK's copy of this file: author through the SDK, never
 * hand-assemble the JSON.
 *
 * The imperative `registerTypeFields` / `registerQuery` / `registerMutation` functions
 * are the authoring surface. `@Query`/`@Mutation`/`@Subscription` cannot be: TypeScript
 * erases the types they would need, so they refuse rather than register the placeholders
 * they used to (#733).
 */

import {
  FraiseFunction,
  Observer,
  SchemaRegistry,
  registerTypeFields,
  registerQuery,
  registerMutation,
  registerSubscription,
  enum_,
  union,
  input,
  rule,
  exportSchema,
  webhook,
  slack,
  email,
  extractFieldInfo,
  Type,
  Key,
  Extends,
  External,
  Shareable,
  Inaccessible,
  Requires,
  Provides,
  Override,
  type FederatedClass,
} from "../src/index";

/** `extractFieldInfo`'s map as the `{name, type, nullable}` list the registry takes. */
function asFields(
  declared: Record<string, unknown>
): { name: string; type: string; nullable: boolean }[] {
  return Object.entries(extractFieldInfo(declared)).map(([name, info]) => ({
    name,
    type: info.type,
    nullable: info.nullable,
  }));
}

function authorMinimal(): void {
  registerTypeFields(
    "User",
    [
      { name: "id", type: "ID", nullable: false },
      { name: "email", type: "String", nullable: false },
    ],
    undefined,
    { sqlSource: "v_user" }
  );

  registerQuery("users", "User", true, false, [], undefined, { sql_source: "v_user" });
}

/**
 * The federation constructs' four types (`project.AUTHORED_FEDERATION_TYPES`): an entity
 * with a shareable field and a hidden one, an extended entity whose key is owned
 * elsewhere, an entity on a composite key, and a keyless shareable value type. Returns
 * the classes, which the export is given as the subgraph's federated types.
 */
function authorFederation(): FederatedClass[] {
  @Key("id")
  @Type({ sqlSource: "v_product" })
  class Product {
    id = "";
    @Shareable() name = "";
    @Inaccessible() internalCode = "";
  }
  registerTypeFields(
    "Product",
    [
      { name: "id", type: "ID", nullable: false },
      { name: "name", type: "String", nullable: false },
      { name: "internalCode", type: "String", nullable: false },
    ],
    undefined,
    { sqlSource: "v_product" }
  );

  @Extends()
  @Key("id")
  @Type({ sqlSource: "v_warehouse" })
  class Warehouse {
    @External() id = "";
    stock: number | null = null;
  }
  registerTypeFields(
    "Warehouse",
    [
      { name: "id", type: "ID", nullable: false },
      { name: "stock", type: "Int", nullable: true },
    ],
    undefined,
    { sqlSource: "v_warehouse" }
  );

  @Key("tenantId id")
  @Type({ sqlSource: "v_shipment" })
  class Shipment {
    tenantId = "";
    id = "";
    carrier = "";
  }
  registerTypeFields(
    "Shipment",
    [
      { name: "tenantId", type: "ID", nullable: false },
      { name: "id", type: "ID", nullable: false },
      { name: "carrier", type: "String", nullable: false },
    ],
    undefined,
    { sqlSource: "v_shipment" }
  );

  @Shareable()
  @Type()
  class Money {
    amount = 0;
    currency = "";
  }
  registerTypeFields("Money", [
    { name: "amount", type: "Float", nullable: false },
    { name: "currency", type: "String", nullable: false },
  ]);

  return [Product, Warehouse, Shipment, Money];
}

/**
 * The conformance refusals (`sdks/official/conformance/refusals.py`): each declares one
 * thing the compiled schema has no carrier for, which the SDK must refuse by name.
 */
const REFUSALS: Record<string, () => unknown> = {
  federation_refuses_requires: () => Requires("weight"),
  federation_refuses_provides: () => Provides("name"),
  federation_refuses_override: () => Override("legacy-pricing"),
  federation_refuses_second_key: () => {
    @Key("email")
    @Key("id")
    @Type()
    class Account {
      id = "";
      email = "";
    }
    return Account;
  },
};

function authorFull(): void {
  registerTypeFields(
    "User",
    [
      { name: "id", type: "ID", nullable: false },
      { name: "email", type: "String", nullable: false },
      {
        name: "name",
        type: "String",
        nullable: true,
        description: 'The user\'s "display" name',
        deprecated: "use displayName",
        // A String stored as a locale map (#1513).
        localized: true,
      },
      { name: "salary", type: "Float", nullable: true, requires_scope: "read:User.salary" },
      // Two words and a digit segment (#1249). A one-word name spells the same in every
      // convention, so a fixture made only of them cannot tell an SDK that translates
      // snake_case identifiers from one that emits them verbatim. Here the author writes
      // the wire name, so these are already camelCase — the discrimination happens in
      // Python, Ruby, Elixir, C# and F#, whose identifiers are idiomatic instead.
      { name: "lastLoginAt", type: "String", nullable: true },
      { name: "phone1", type: "String", nullable: true },
    ],
    undefined,
    {
      sqlSource: "v_user",
      relay: true,
      // Both directions, deliberately (#1266): which join column is read off which side
      // swaps with the cardinality, so a fixture carrying only `OneToMany` would be
      // uniform in exactly the dimension that selects the branch. The keys name SQL
      // **columns** (`fk_user`) while `Order` publishes the field as `fkUser`.
      relationships: [
        {
          name: "orders",
          targetType: "Order",
          cardinality: "OneToMany",
          foreignKey: "fk_user",
          referencedKey: "id",
        },
      ],
    }
  );

  registerTypeFields(
    "Order",
    [
      { name: "id", type: "ID", nullable: false },
      { name: "total", type: "Float", nullable: false },
      { name: "status", type: "String", nullable: false },
      // The column `User.orders` joins on, published under the naming convention.
      { name: "fkUser", type: "ID", nullable: false },
    ],
    undefined,
    {
      sqlSource: "v_order",
      relationships: [
        {
          name: "user",
          targetType: "User",
          cardinality: "ManyToOne",
          foreignKey: "fk_user",
          referencedKey: "id",
        },
      ],
      subscriptionPolicy: { ownerPath: "$.fk_user", identityField: "user_id" },
    }
  );

  // `crud` is an authoring-time expansion the compiler has no concept of, so the only
  // evidence this SDK implements it is that the operations and input objects appear in
  // the compiled schema. `computed` is the same: emitting the flag makes the document
  // uncompilable, so the sole evidence it was honoured is `slug` on the type and absent
  // from both input objects.
  registerTypeFields(
    "SupportTicket",
    [
      { name: "id", type: "Int", nullable: false },
      { name: "title", type: "String", nullable: false },
      { name: "dueDate", type: "String", nullable: false },
      { name: "slug", type: "String", nullable: false, computed: true },
    ],
    undefined,
    { sqlSource: "v_support_ticket", crud: true }
  );

  registerTypeFields(
    "UserNotFound",
    [
      { name: "message", type: "String", nullable: false },
      { name: "code", type: "String", nullable: false },
    ],
    undefined,
    { sqlSource: "v_user_not_found", isError: true }
  );

  registerTypeFields(
    "Document",
    [
      { name: "id", type: "ID", nullable: false },
      {
        name: "embedding",
        type: "Vector",
        nullable: false,
        vectorConfig: { dimensions: 1536, indexType: "ivf_flat", distanceMetric: "l2" },
      },
      {
        name: "fingerprint",
        type: "BitVector",
        nullable: false,
        vectorConfig: { dimensions: 768, indexType: "hnsw", distanceMetric: "hamming" },
      },
      {
        name: "compact",
        type: "HalfVector",
        nullable: true,
        vectorConfig: { dimensions: 1536, indexType: "hnsw", distanceMetric: "inner_product" },
      },
      {
        name: "terms",
        type: "SparseVector",
        nullable: true,
        vectorConfig: { dimensions: 30000, indexType: "none", distanceMetric: "cosine" },
      },
      { name: "similarity", type: "Float", nullable: false, vectorDistance: "embedding" },
    ],
    undefined,
    { sqlSource: "v_document" }
  );

  // #2258: a `bigint` is `BigInt`, read off TypeScript's own type names.
  registerTypeFields(
    "LedgerEntry",
    asFields({ id: "ID", amount: "bigint", balance: "bigint | null", transferIds: "bigint[]" }),
    undefined,
    { sqlSource: "v_ledger_entry" }
  );

  // #2177: a date and time with no offset is `LocalDateTime`, by name; a `Date` is an instant.
  registerTypeFields(
    "ShiftSlot",
    asFields({
      id: "ID",
      startsAt: "LocalDateTime",
      endsAt: "LocalDateTime | null",
      breaksAt: "LocalDateTime[]",
    }),
    undefined,
    { sqlSource: "v_shift_slot" }
  );

  // A period: the compiler adds its flags, `isActive` (renamed), `isPast` and `isFuture`.
  registerTypeFields(
    "Booking",
    asFields({
      id: "ID",
      startDate: "Date",
      endDate: "Date | null",
      timeZone: "string | null",
      cancelled: "boolean | null",
    }),
    undefined,
    {
      sqlSource: "v_booking",
      periods: [
        {
          name: "stay",
          start: "startDate",
          end: "endDate",
          zone: "timeZone",
          excludeWhen: "cancelled",
          flags: { current: "isActive" },
        },
      ],
    }
  );

  // #2274: the exact scalars are `Decimal` and `UUID`, by name; an `id` is `ID`.
  registerTypeFields(
    "PriceQuote",
    asFields({
      id: "ID",
      amount: "Decimal",
      fxRate: "Decimal | null",
      deltas: "Decimal[]",
      requestId: "UUID",
      issuerId: "UUID | null",
    }),
    undefined,
    { sqlSource: "v_price_quote" }
  );

  // Lists (#1586, #1608): the GraphQL type string, every level as written.
  registerTypeFields(
    "ReadingSeries",
    [
      { name: "id", type: "ID", nullable: false },
      { name: "labels", type: "[String!]", nullable: false },
      { name: "readings", type: "[Float]", nullable: true },
      { name: "grid", type: "[[Float]!]", nullable: false },
    ],
    undefined,
    { sqlSource: "v_reading_series" }
  );

  // #1737: `Order` is scoped by `tenantOrders`, so a type that embeds it says it is scoped
  // alike, and its own query bears that out.
  registerTypeFields(
    "OrderShipment",
    [
      { name: "id", type: "ID", nullable: false },
      { name: "order", type: "Order", nullable: false, scopedLikeParent: true },
    ],
    undefined,
    { sqlSource: "v_order_shipment" }
  );

  union("ActivityItem", ["User", "Order"], {
    description: "A user or an order on the activity feed.",
  });

  enum_("OrderStatus", { PENDING: "PENDING", SHIPPED: "SHIPPED", CANCELLED: "CANCELLED" });
  enum Priority {
    LOW = 1,
    HIGH = 3,
  }
  enum_("Priority", Priority);
  enum_("Delivery", { IN_TRANSIT: "transit", ARRIVED: "ARRIVED" });

  input("CreateUserInput", [
    {
      name: "email",
      type: "String",
      nullable: false,
      rules: [rule.email(), rule.length({ max: 255 })],
    },
    { name: "name", type: "String", nullable: true },
    // Two words: a hand-authored input type's field names are a third registration path,
    // distinct from a type's fields and from a `crud` type's generated input objects
    // (#1249 covered those two), and no fixture name reached it (#1255).
    {
      name: "displayName",
      type: "String",
      nullable: true,
      rules: [
        rule.allOf(
          rule.length({ min: 1, max: 64 }),
          rule.pattern("[A-Za-z ]+", { message: "letters and spaces" })
        ),
      ],
    },
  ]);

  registerQuery("users", "User", true, false, [], undefined, { sql_source: "v_user" });

  registerQuery(
    "user",
    "User",
    false,
    true,
    [{ name: "id", type: "ID", nullable: false }],
    undefined,
    { sql_source: "v_user", expose: "functions" }
  );

  registerQuery("tenantOrderShipments", "OrderShipment", true, false, [], undefined, {
    sql_source: "v_order_shipment",
    inject_params: { tenant_id: "jwt:tenant_id" },
  });

  registerQuery(
    "ledgerEntriesByAccount",
    "LedgerEntry",
    true,
    false,
    asFields({ accountNumber: BigInt, transferIds: "[BigInt!] | null" }),
    undefined,
    { sql_source: "v_ledger_entry" }
  );

  registerQuery(
    "shiftSlotsStartingAfter",
    "ShiftSlot",
    true,
    false,
    asFields({ startsAfter: "LocalDateTime", exceptAt: "[LocalDateTime!] | null" }),
    undefined,
    { sql_source: "v_shift_slot" }
  );

  registerQuery(
    "priceQuotesByRequest",
    "PriceQuote",
    true,
    false,
    asFields({ requestId: "UUID", minAmount: "Decimal | null" }),
    undefined,
    { sql_source: "v_price_quote" }
  );

  registerQuery(
    "readingSeriesByIds",
    "ReadingSeries",
    true,
    false,
    [{ name: "ids", type: "[ID!]", nullable: false }],
    undefined,
    { sql_source: "v_reading_series" }
  );

  // The argument is two words on purpose (#1255): every argument in this fixture used
  // to be `id`, `email` or `name`, which spell the same in every convention, so no SDK's
  // argument-name translation was exercised and three did not have one.
  registerQuery(
    "tenantOrders",
    "Order",
    true,
    false,
    [{ name: "includeArchived", type: "Boolean", nullable: true }],
    undefined,
    {
      sql_source: "v_order",
      inject_params: { tenant_id: "jwt:tenant_id" },
      cache_ttl_seconds: 300,
      requires_role: "admin",
      // #966's actor allow-list, enforced in the same executor gate as `requires_role` on
      // every transport, and authorable in no SDK until #1123.
      requires_actor: ["human_user", "service_account"],
    }
  );

  // #1305: the three authored states of `pagination_order`, one query each, because one
  // query can demonstrate only one. The key decides the total order a `LIMIT`/`OFFSET`
  // page falls back to; losing it does not empty a result or fail a compile, it produces
  // a different total order over the same rows.
  //
  // Authored in this SDK's own camelCase, unlike the snake_case keys above, and that is
  // the point: `normaliseConfig` translates a known camelCase key and passes an unknown
  // one through verbatim, where the compiler's `deny_unknown_fields` rejects it. So the
  // camelCase spelling here exercises the SDK's translation table rather than a
  // passthrough that would prove nothing about this SDK.
  registerQuery("pagedByColumn", "User", true, false, [], undefined, {
    sqlSource: "v_user",
    paginationOrder: "created_at",
  });

  // `"none"` keeps a self-ordering view's own ORDER BY, and compiles to no key at all.
  // The sharp case: an SDK that drops it emits the derived `"identity"` instead and
  // the view's own ordering is silently replaced.
  registerQuery("pagedSelfOrdered", "User", true, false, [], undefined, {
    sqlSource: "v_user",
    paginationOrder: "none",
  });

  // Authors nothing, so the compiler derives `"identity"`. This is the state that
  // catches a builder inventing a value where the author declared none.
  registerQuery("pagedDerived", "User", true, false, [], undefined, {
    sqlSource: "v_user",
  });

  // #1329: a function-backed root query field. `function` is the one config key whose
  // VALUE must survive verbatim — it is the module file stem the server loads — so an
  // SDK that recases config values as well as keys publishes `previewQuote` and the
  // author's `preview_quote.ts` is never found. Spelled in this SDK's camelCase style
  // for the key (it has none to translate) and snake_case for the value, deliberately.
  registerQuery(
    "quotePreview",
    "Order",
    false,
    true,
    [{ name: "sku", type: "String", nullable: false }],
    undefined,
    {
      function: "preview_quote",
    }
  );

  registerMutation(
    "createUser",
    "User",
    false,
    false,
    [
      { name: "email", type: "String", nullable: false },
      { name: "name", type: "String", nullable: true },
      { name: "displayName", type: "String", nullable: true, localized: true },
    ],
    undefined,
    {
      sql_source: "fn_create_user",
      operation: "insert",
      invalidates_views: ["v_user", "v_user_summary"],
      invalidates_fact_tables: ["tf_signup"],
      // #1253: the role gate on the write side, which was implemented in all eleven
      // mutation builders and compared in none.
      requires_role: "admin",
      requires_actor: ["service_account"],
    }
  );

  registerMutation("placeOrder", "Order", false, false, [], undefined, {
    sql_source: "fn_place_order",
    operation: "insert",
    inject_params: { user_id: "jwt:sub" },
    invalidates_views: ["v_order_summary"],
    invalidates_fact_tables: ["tf_sale"],
    retryOnAbort: false,
    expose: "functions",
  });

  registerSubscription(
    "orderUpdated",
    "Order",
    [{ name: "orderId", type: "ID", nullable: true }],
    "Stream of order update events",
    {
      topic: "order_events",
      filter: { conditions: [{ argument: "orderId", path: "$.id" }] },
      fields: ["id", "total"],
    }
  );

  // AF 3 / ruling AK: a fact table read as `Order`. The link is what gates an aggregate
  // over the table as a read of the type; every name it declares is a field of `Order`.
  // `tenantOrders` reads `Order` per tenant, so the relation declares that it filters its
  // own rows (#1799).
  SchemaRegistry.registerFactTable(
    "tf_sale",
    // A measure stored under another column: published as `total`, read from `order_total`.
    [{ name: "total", sql_type: "numeric", nullable: false, column: "order_total" }],
    { name: "data", paths: [{ name: "status", json_path: "data->>'status'", data_type: "text" }] },
    [{ name: "fk_user", sql_type: "uuid", indexed: true }],
    { typeName: "Order", rowScope: "relation" }
  );

  // #1459: an unlinked fact table of balances. A balance is reduced per account and per
  // bucket (its last known value) before it is summed across accounts. #1800: a caller reads
  // only the balances of the account its token names, a filter the server composes in.
  SchemaRegistry.registerFactTable(
    "tf_account_day",
    [
      {
        name: "closing_balance",
        sql_type: "numeric",
        nullable: false,
        additivity: { kind: "semi_additive", over: "day", using: "last", entity: ["account_id"] },
      },
    ],
    { name: "data", paths: [] },
    [
      { name: "account_id", sql_type: "bigint", indexed: true },
      { name: "day", sql_type: "date", indexed: true },
      // #1909: a path column naming its hierarchy.
      { name: "org_path", sql_type: "ltree", indexed: true, hierarchy: "org" },
    ],
    { inject: { account_id: "jwt:account_id" } }
  );

  // #1325: the function authoring path, through the decorator — the documented
  // surface. It is declared INSIDE this function on purpose: a class at module scope
  // would run its decorators at import time, before `SchemaRegistry.clear()` below,
  // and the registration would be wiped before the export.
  //
  // The member name is two words in snake_case because it is the module file stem
  // (`functions/notify_approved.ts`), not a GraphQL name — it must survive verbatim.
  class ConformanceFunctions {
    @FraiseFunction({
      trigger: "after:mutation:Order:update",
      timeoutMs: 2000,
      when: [{ field: "status", changed_to: "approved" }],
      operations: ["users", "createUser"],
    })
    // eslint-disable-next-line @typescript-eslint/naming-convention -- module file stem, not a GraphQL name
    notify_approved(): void {}

    // #1329: the function half of a function-backed root query field. The query
    // half is `quotePreview` above — the compiler refuses either alone, so they
    // are one declaration in two sections.
    @FraiseFunction({ trigger: "request:query", operations: [] })
    // eslint-disable-next-line @typescript-eslint/naming-convention -- module file stem, not a GraphQL name
    preview_quote(): void {}
  }
  // Reference the class so the decorator is not elided as dead code.
  void ConformanceFunctions;

  // Observers, one per action kind, through the `@Observer` decorator and the action
  // factories. Declared inside this function for the reason `ConformanceFunctions` is.
  // Every observer sets its retry: the default differs between SDKs.
  class ConformanceObservers {
    @Observer({
      entity: "Order",
      event: "INSERT",
      actions: [
        webhook(undefined, {
          url_env: "CONFORMANCE_HOOK_URL",
          method: "PUT",
          body_template: '{"total": {{ total }}}',
          signing_secret_env: "CONFORMANCE_HOOK_KEY",
          headers: { "X-Source": "conformance" },
          headers_env: { Authorization: "CONFORMANCE_HOOK_TOKEN" },
        }),
      ],
      retry: {
        max_attempts: 5,
        backoff_strategy: "linear",
        initial_delay_ms: 200,
        max_delay_ms: 5000,
      },
    })
    orderPlacedWebhook(): void {}

    @Observer({
      entity: "Order",
      event: "UPDATE",
      condition: "status == 'shipped'",
      actions: [
        slack("#orders", "Order {{ id }} shipped", { webhook_url_env: "CONFORMANCE_SLACK_URL" }),
      ],
      retry: {
        max_attempts: 4,
        backoff_strategy: "exponential",
        initial_delay_ms: 250,
        max_delay_ms: 8000,
      },
    })
    orderShippedSlack(): void {}

    @Observer({
      entity: "Order",
      event: "DELETE",
      actions: [email("ops@example.com", "Order deleted", "Order {{ id }} was deleted")],
      retry: {
        max_attempts: 2,
        backoff_strategy: "fixed",
        initial_delay_ms: 500,
        max_delay_ms: 500,
      },
    })
    orderDeletedEmail(): void {}

    // No retry: the observer runs on the server's own policy.
    @Observer({
      entity: "Order",
      event: "INSERT",
      actions: [email("ops@example.com", "Order created", "Order {{ id }} was created")],
    })
    orderCreatedDefaultRetry(): void {}

    // One destination per action, written as a URL: no default environment variable beside it (#2279).
    @Observer({
      entity: "Order",
      event: "UPDATE",
      condition: "status == 'refunded'",
      actions: [
        webhook("https://hooks.example.com/conformance/refunds"),
        slack("#refunds", "Order {{ id }} refunded", {
          webhook_url: "https://hooks.slack.example.com/services/conformance",
        }),
      ],
    })
    orderRefundedDirect(): void {}
  }
  void ConformanceObservers;
}

const fixture = process.env.FRAISEQL_CONFORMANCE_FIXTURE;
const out = process.env.FRAISEQL_CONFORMANCE_OUT;
if (!fixture || !out) {
  console.error("FRAISEQL_CONFORMANCE_FIXTURE and FRAISEQL_CONFORMANCE_OUT must be set");
  process.exit(2);
}

SchemaRegistry.clear();
let federated: FederatedClass[] | undefined;
if (fixture === "minimal") {
  authorMinimal();
} else if (fixture === "full") {
  authorFull();
  federated = authorFederation();
} else if (fixture in REFUSALS) {
  // A refusal: declaring it must throw, naming what was refused. Reaching the export
  // below would write a schema, which the harness reports as not refused.
  REFUSALS[fixture]();
} else {
  console.error(`unknown fixture ${fixture}`);
  process.exit(2);
}

exportSchema(
  out,
  federated ? { federation: { types: federated, serviceName: "conformance" } } : {}
);
