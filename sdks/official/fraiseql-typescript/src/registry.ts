/**
 * Global schema registry for collecting types, queries, and mutations.
 *
 * This module maintains a singleton registry of all definitions made via decorators,
 * which is then exported to schema.json for compilation.
 */

import type { CustomScalar } from "./scalars";
import { Rule, type CompiledRule } from "./rules";

/** Index a pgvector column is searched through. `"none"` means exact search. */
export type VectorIndexType = "hnsw" | "ivf_flat" | "none";

/**
 * Distance metric a vector search orders by.
 *
 * `cosine` / `l2` / `inner_product` are defined over float vectors; `hamming` and
 * `jaccard` over `BitVector`. Which of them a given field type and index admit is
 * pgvector's business and the compiler's — it holds the operator-class table and
 * refuses a combination that has no class, naming the alternative.
 */
export type DistanceMetric = "cosine" | "l2" | "inner_product" | "hamming" | "jaccard";

/**
 * pgvector configuration for a vector field.
 *
 * @example
 * ```ts
 * registerTypeFields("Document", [
 *   { name: "embedding", type: "Vector", nullable: false,
 *     vectorConfig: { dimensions: 1536, indexType: "hnsw", distanceMetric: "cosine" } },
 * ], undefined, { sqlSource: "v_document" });
 * ```
 */
export interface VectorConfig {
  /**
   * Vector width — float components for `Vector`, `HalfVector` and `SparseVector`,
   * **bits** for `BitVector`. Required: it sizes the column, and a query vector of a
   * different width is refused rather than silently padded.
   */
  dimensions: number;
  /** Defaults to `"hnsw"`. */
  indexType?: VectorIndexType;
  /** Defaults to `"cosine"`. */
  distanceMetric?: DistanceMetric;
}

/**
 * Field metadata for access control and deprecation.
 */
export interface FieldMetadata {
  requiresScope?: string | string[];
  /**
   * A localized `String` (#1513): stored as a locale map, read as the request locale's label.
   * On an input field the value is coerced to the map. Requires `[locale]` in `fraiseql.toml`.
   */
  localized?: boolean;
  deprecated?: boolean | string;
  description?: string;
  computed?: boolean;
  /** pgvector configuration, on a `Vector` / `BitVector` / `HalfVector` / `SparseVector` field. */
  vectorConfig?: VectorConfig;
  /**
   * On a `Float` field, the vector field whose `nearest` search distance it carries.
   * Selecting it on a query that did not run that search is refused, not nulled.
   */
  vectorDistance?: string;
  /**
   * On a field that embeds a type whose own query is scoped by `inject`, declares that the
   * type holding the field is scoped by the same columns from the same sources (#1737).
   * Without it such an embedding does not compile; with it the compiler checks every query
   * of the holding type.
   */
  scopedLikeParent?: boolean;
  /**
   * On an input field, the rules every value written at it is held to, built by `rule`
   * (`[rule.email(), rule.length({ max: 255 })]`). A value that breaks one is refused
   * before the mutation's SQL function runs. Refused on an output field.
   */
  rules?: Rule[];
}

/**
 * Field definition in a GraphQL type.
 */
export interface Field extends FieldMetadata {
  name: string;
  type: string;
  nullable: boolean;
  default?: unknown;
}

/**
 * GraphQL type definition.
 */
export interface TypeDefinition {
  name: string;
  fields: Field[];
  description?: string;
  relay?: boolean;
  sql_source?: string;
  jsonb_column?: string;
  is_error?: boolean;
  requires_role?: string;
  implements?: string[];
  relationships?: Relationship[];
  subscription_policy?: { owner_path: string; identity_field: string; bypass_roles?: string[] };
  periods?: unknown[];
}

/**
 * A period of a type: a start date, an end date (or none) and the row's time zone. Each
 * key names a field of the type. The compiler adds three `Boolean!` fields, `isCurrent`,
 * `isPast` and `isFuture` (renamed with `flags`), and the server computes them when a row
 * is read, with today the date of the read's `now()` in the row's zone, inclusive at both
 * ends: current when `start <= today` and (no end, or `end >= today`) and `excludeWhen` is
 * not true; past when `end < today`; future when `start > today`. `excludeWhen` affects
 * the current flag only. A row with no zone is read in `[periods] default_zone`, which
 * `fraiseql.toml` must declare.
 *
 * @example
 * ```ts
 * registerTypeFields("Booking", fields, undefined, {
 *   sqlSource: "tv_booking",
 *   periods: [{ name: "stay", start: "startDate", end: "endDate", zone: "timeZone" }],
 * });
 * ```
 */
export interface Period {
  /** The period's name. */
  name: string;
  /** The `Date` field the period starts on. */
  start: string;
  /** The `Date` field it ends on; without one, it never ends. */
  end?: string;
  /** The `String` field naming the row's time zone (`"Europe/Paris"`). */
  zone?: string;
  /** A `Boolean` field that, when true, makes a current period not current. */
  excludeWhen?: string;
  /** The names of its flags, each defaulting to `isCurrent`, `isPast` or `isFuture`. */
  flags?: { current?: string; past?: string; future?: string };
}

/**
 * Check one type's periods and render them in the AuthoringIR's snake_case spelling. Only
 * their shape is checked here; the compiler checks them against the type's fields.
 */
function projectPeriods(typeName: string, periods: Period[]): unknown[] {
  const refuse = (what: string): never => {
    throw new Error(`registerType('${typeName}'): ${what} must be a non-empty string.`);
  };
  const named = (value: unknown, what: string, optional: boolean): void => {
    if (optional && value === undefined) return;
    if (typeof value !== "string" || value.length === 0) refuse(what);
  };
  return periods.map((period) => {
    named(period.name, "period name", false);
    const at = `period '${period.name}'`;
    named(period.start, `${at} start`, false);
    named(period.end, `${at} end`, true);
    named(period.zone, `${at} zone`, true);
    named(period.excludeWhen, `${at} excludeWhen`, true);
    for (const kind of ["current", "past", "future"] as const) {
      named(period.flags?.[kind], `${at} flags.${kind}`, true);
    }
    return {
      name: period.name,
      start: period.start,
      ...(period.end !== undefined ? { end: period.end } : {}),
      ...(period.zone !== undefined ? { zone: period.zone } : {}),
      ...(period.excludeWhen !== undefined ? { exclude_when: period.excludeWhen } : {}),
      ...(period.flags !== undefined ? { flags: { ...period.flags } } : {}),
    };
  });
}

/**
 * Per-row visibility for a type's subscription deliveries (#1657): a subscriber receives
 * a row only when the row's `ownerPath` field equals its enriched `identityField`, unless
 * it holds one of `bypassRoles`. `fraiseql compile` checks that the owner field is a
 * single-level field of the type.
 */
export interface SubscriptionPolicy {
  /** Single-level path into the row, e.g. `"$.owner_id"`. */
  ownerPath: string;
  /** The enriched-identity field compared against it, e.g. `"user_id"`. */
  identityField: string;
  /** Roles that receive every row. */
  bypassRoles?: string[];
}

/** Cardinalities a relationship may declare. */
export type Cardinality = "OneToMany" | "ManyToOne" | "OneToOne";

/**
 * A relationship to another type, followed by REST resource embedding (#1266).
 *
 * The name is what a client writes in `?select=orders(id,total)`,
 * `?select=orders.count` and `?orders.status=paid`; it is also what the generated
 * client's `relationships` module and the served OpenAPI document publish.
 *
 * `foreignKey` and `referencedKey` are SQL **column** names, and which side each is read
 * from swaps with the cardinality — `OneToMany` reads `referencedKey` off the declaring
 * type and filters `foreignKey` on the target; `ManyToOne` and `OneToOne` do the reverse.
 * Under the default `camelCase` naming convention the column `fk_user` is published as
 * the field `fkUser`, and the compiler resolves one to the other.
 *
 * Which relationships are *followable* is the compiler's business, not this SDK's: it
 * refuses a target type it does not declare, a join column no field on that side
 * publishes, and a target no list query returns. This SDK carries no second copy of
 * those rules; a copy is what drifts.
 *
 * @example
 * ```ts
 * registerTypeFields("User", [{ name: "id", type: "ID", nullable: false }], undefined, {
 *   sqlSource: "v_user",
 *   relationships: [
 *     { name: "orders", targetType: "Order", cardinality: "OneToMany",
 *       foreignKey: "fk_user", referencedKey: "id" },
 *   ],
 * });
 * ```
 */
export interface Relationship {
  /** Relationship name — the key in `?select=` and in the response. */
  name: string;
  /**
   * Target GraphQL type name. Must be a declared type that some **list** query returns:
   * an embed sources its rows from that query.
   */
  targetType: string;
  cardinality: Cardinality;
  /** Foreign key **column** on the child table, e.g. `"fk_user"`. */
  foreignKey: string;
  /** Referenced key **column** on the parent table, e.g. `"id"`. */
  referencedKey: string;
}

const CARDINALITIES: readonly Cardinality[] = ["OneToMany", "ManyToOne", "OneToOne"];

/**
 * Check one type's relationships and render them in the AuthoringIR's snake_case spelling.
 *
 * Only the shape this SDK owns is checked — a missing or mis-spelled key, and a name
 * declared twice, which no compiler diagnostic can attribute back to a call site.
 * Whether a relationship can be *followed* is checked by the compiler against the whole
 * schema, which is the only place that knows.
 */
function projectRelationships(typeName: string, relationships: Relationship[]): unknown[] {
  const seen = new Set<string>();
  return relationships.map((rel) => {
    for (const key of ["name", "targetType", "foreignKey", "referencedKey"] as const) {
      if (typeof rel[key] !== "string" || rel[key].length === 0) {
        throw new Error(
          `registerType('${typeName}'): relationship ${key} must be a non-empty string.`
        );
      }
    }
    if (!CARDINALITIES.includes(rel.cardinality)) {
      throw new Error(
        `registerType('${typeName}'): relationship '${rel.name}' cardinality must be one of ` +
          `${CARDINALITIES.join(", ")} (got ${JSON.stringify(rel.cardinality)}).`
      );
    }
    if (seen.has(rel.name)) {
      throw new Error(
        `registerType('${typeName}'): relationship '${rel.name}' is declared more than once; ` +
          `an embed resolves the first and the rest are unreachable.`
      );
    }
    seen.add(rel.name);
    return {
      name: rel.name,
      target_type: rel.targetType,
      cardinality: rel.cardinality,
      foreign_key: rel.foreignKey,
      referenced_key: rel.referencedKey,
    };
  });
}

/**
 * Argument definition for a query or mutation.
 */
export interface ArgumentDefinition {
  name: string;
  type: string;
  nullable: boolean;
  default?: unknown;
  /** A localized `String` (#1513): the server coerces the value to a locale map. */
  localized?: boolean;
  /**
   * On a query read from a function (`sql_source_kind: "function"`): the operand of the
   * request's `where` that fills this parameter, as `"<field>.<op>"` with `op` one of `eq`,
   * `gt`, `gte`, `lt`, `lte`. The argument is then a parameter of the function and
   * not a GraphQL argument: a client sets it through `where`, which still filters the rows.
   */
  from_where?: string;
}

/** The comparisons a parameter can be filled from. */
const WHERE_OPERATORS = new Set(["eq", "gt", "gte", "lt", "lte"]);

/**
 * Refuse a malformed `from_where` where it is written, and one on an operation that is not
 * a query. The compiler checks the field and its type.
 */
function validateFromWhere(args: ArgumentDefinition[], owner: string, isQuery: boolean): void {
  for (const arg of args) {
    if (arg.from_where === undefined) {
      continue;
    }
    if (!isQuery) {
      throw new Error(
        `${owner}: argument '${arg.name}' has from_where, which fills a parameter of the ` +
          "function a query reads; only a query's arguments take it"
      );
    }
    const dot = arg.from_where.indexOf(".");
    const field = dot < 0 ? "" : arg.from_where.slice(0, dot);
    const op = dot < 0 ? "" : arg.from_where.slice(dot + 1);
    if (field === "" || !WHERE_OPERATORS.has(op)) {
      throw new Error(
        `${owner}: argument '${arg.name}' has from_where '${arg.from_where}'; write ` +
          "'<field>.<op>', a top-level field of the return type and one of eq, gt, gte, lt, lte"
      );
    }
  }
}

/**
 * GraphQL query definition.
 */
export interface QueryDefinition {
  name: string;
  return_type: string;
  returns_list: boolean;
  nullable: boolean;
  arguments: ArgumentDefinition[];
  description?: string;
  [key: string]: unknown; // For additional config like sql_source
}

/**
 * GraphQL mutation definition.
 */
export interface MutationDefinition {
  name: string;
  return_type: string;
  returns_list: boolean;
  nullable: boolean;
  arguments: ArgumentDefinition[];
  description?: string;
  operation?: string;
  [key: string]: unknown; // For additional config like sql_source
}

/**
 * A typed fact a cascade mutation's payload carries next to `entity` (#1397): the function
 * returns it in its row's `result jsonb` column, keyed by the field's snake_case name. `type` is a
 * scalar or an enum.
 */
export interface SuccessField {
  name: string;
  type: string;
  nullable: boolean;
}

/**
 * How a semi-additive measure's values for one entity within one time bucket reduce to one
 * (#1459): `last` and `first` carry the last known value forward into a bucket the entity
 * has no row in; `avg`, `min` and `max` reduce the bucket's own values.
 */
export type SemiAdditiveReduction = "last" | "first" | "avg" | "min" | "max";

/**
 * How a measure aggregates over time (#1459). Omitted, a measure is additive (a flow:
 * revenue, quantity). A balance or a stock level is `semi_additive`: reduced per `entity` and
 * per bucket of `over` first, then aggregated across entities. A cumulative counter is
 * `delta` (`last - first` within the bucket). A ratio is `non_additive`: every aggregate over
 * it is refused. `over` is a denormalized time column; `entity` names denormalized columns.
 */
export type Additivity =
  | { kind: "semi_additive"; over: string; using: SemiAdditiveReduction; entity: string[] }
  | { kind: "delta"; over: string; entity: string[] }
  | { kind: "non_additive" };

/**
 * Measure definition in a fact table.
 */
export interface Measure {
  name: string;
  sql_type: string;
  nullable: boolean;
  /** How the measure aggregates over time; omitted: additive. */
  additivity?: Additivity;
  /**
   * The SQL column the measure is stored in, when it is not `name`: a pre-aggregated view
   * storing `volume` as `volume_total`. The measure is still published as `name` and typed
   * by `sql_type`. Omitted: the column of its name.
   */
  column?: string;
}

/**
 * Dimension path in a fact table.
 */
export interface DimensionPath {
  name: string;
  json_path: string;
  data_type: string;
}

/**
 * Dimension definition in a fact table.
 */
export interface Dimension {
  name: string;
  paths: DimensionPath[];
}

/**
 * Denormalized filter in a fact table.
 */
export interface DenormalizedFilter {
  name: string;
  sql_type: string;
  indexed: boolean;
  /**
   * For an `LTREE` path column: the `[hierarchies.<name>]` its paths belong to, so an
   * aggregate `where` can filter by node id (`descendant_of_id` / `ancestor_of_id`).
   */
  hierarchy?: string;
}

/**
 * Fact table definition.
 */
export interface FactTableDefinition {
  table_name: string;
  /** The type the fact table is read as (see `registerFactTable`). */
  type_name?: string;
  /** Who scopes its rows per tenant (see `registerFactTable`). */
  row_scope?: "relation";
  /** Filters the server composes into its aggregates and windows (see `registerFactTable`). */
  inject_params?: Record<string, { source: "jwt"; claim: string }>;
  measures: Measure[];
  dimensions: Dimension;
  denormalized_filters: DenormalizedFilter[];
}

// NOTE: aggregate-query authoring is removed entirely (#956, #1023). The compiler never
// read `aggregate_queries` and now refuses a schema that declares one, so this SDK was
// producing documents that `fraiseql compile` rejects outright. A fact table alone gives
// you the `<name>_aggregate` root field, and `[[analytics.queries]]` in fraiseql.toml is
// the supported way to declare a named analytics query.

/**
 * One condition of a subscription filter: which argument selects on which JSON path
 * of the event payload.
 */
export interface SubscriptionFilterCondition {
  argument: string;
  path: string;
}

/**
 * Filter configuration for subscription event matching.
 */
export interface SubscriptionFilter {
  conditions: SubscriptionFilterCondition[];
}

/**
 * Options a subscription may carry beyond its name, return type and arguments.
 *
 * Deliberately closed. The previous shape was an open `Record<string, unknown>` spread
 * into the emitted definition, so `operation: "UPDATE"` or a plain typo travelled all
 * the way to `fraiseql compile` and was refused there — against the whole document,
 * naming a key the author could not find in any SDK type. A closed set moves that
 * failure to the call site, where the author can see it (#1024).
 */
export interface SubscriptionOptions {
  topic?: string;
  filter?: SubscriptionFilter;
  fields?: string[];
  deprecated?: boolean | string;
}

/**
 * GraphQL subscription definition.
 *
 * Subscriptions in FraiseQL are compiled projections of database events.
 * They are sourced from LISTEN/NOTIFY or CDC, not resolver-based.
 *
 * This is the compiler's `IntermediateSubscription` shape, member for member. It used
 * to be a different one — `entity_type`, `nullable`, `operation`, plus an index
 * signature — and no gate compiled it, so a subscription authored through this SDK
 * failed the whole document at `fraiseql compile` (#1024).
 */
export interface SubscriptionDefinition {
  name: string;
  return_type: string;
  arguments: ArgumentDefinition[];
  description?: string;
  topic?: string;
  filter?: SubscriptionFilter;
  fields?: string[];
  deprecated?: { reason?: string };
}

/**
 * Observer action definition.
 */
export interface ObserverAction {
  type: "webhook" | "slack" | "email";
  [key: string]: unknown;
}

/**
 * Observer retry configuration.
 */
export interface ObserverRetryConfig {
  max_attempts: number;
  backoff_strategy: "exponential" | "linear" | "fixed";
  initial_delay_ms: number;
  max_delay_ms: number;
}

/**
 * Observer definition.
 */
export interface ObserverDefinition {
  name: string;
  entity: string;
  event: string;
  actions: ObserverAction[];
  condition?: string;
  /**
   * Left out when the author sets none: the compiler then gives the observer the policy
   * the server's observer runtime runs when it is given none.
   */
  retry?: ObserverRetryConfig;
}

/**
 * Enum value definition.
 */
export interface EnumValue {
  name: string;
  /** What the member is stored as, when it is not its name (#1611). */
  value?: string | number;
  deprecated?: { reason: string };
}

/**
 * GraphQL enum definition.
 */
export interface EnumDefinition {
  name: string;
  values: EnumValue[];
  description?: string;
}

/**
 * GraphQL interface definition.
 */
export interface InterfaceDefinition {
  name: string;
  fields: Field[];
  description?: string;
}

/**
 * GraphQL input type definition.
 */
export interface InputTypeDefinition {
  name: string;
  fields: Array<Field & { default?: unknown; validation_rules?: CompiledRule[] }>;
  description?: string;
}

/**
 * GraphQL union definition.
 */
export interface UnionDefinition {
  name: string;
  member_types: string[];
  description?: string;
}

/**
 * The `run_as` authority ceiling a scheduled source's background mutations run
 * under (#573). Absent ⇒ the source runs fail-closed (no roles/scopes/tenant →
 * RLS/authz deny). `tenant` scopes a single-tenant or global source; a multi-tenant
 * source leaves it unset and re-scopes each write per message at runtime.
 * `user_id` is what the identity answers to `jwt:sub` / `jwt:user_id` injects
 * (#1700): a service principal's id. `static_enriched` holds the enriched fields
 * the identity presents to `enrichment`-sourced session variables and inject
 * params (#1989). The schema must read each one, or the server refuses to boot.
 */
export interface SourceRunAs {
  roles?: string[];
  scopes?: string[];
  tenant?: string;
  user_id?: string;
  static_enriched?: Record<string, unknown>;
}

/**
 * A scheduled ingress `Source` (#573) — the dual of an observer. On its cron
 * `schedule` it fires `function` (a Deno connector) under a durable cursor and its
 * `run_as` identity. Authoring metadata only; the runtime is Rust.
 */
export interface SourceDefinition {
  name: string;
  schedule: string;
  timezone?: string;
  function: string;
  cursor?: string;
  enabled: boolean;
  options?: Record<string, unknown>;
  run_as?: SourceRunAs;
}

/**
 * A serverless function definition (#1325) — an out-of-band handler the server
 * dispatches on a trigger, run in a WASM or Deno sandbox.
 *
 * `name` is also the module **file stem**: the server loads
 * `<module_dir>/<name>.<ext>`, so unlike every other name in this registry it is
 * carried verbatim and never recased. `module_dir` and `dlq_store` are deliberately
 * absent — they are deployment settings owned by `[functions]` in `fraiseql.toml`.
 */
export interface FunctionDefinition {
  name: string;
  trigger: string;
  runtime: "Deno" | "Wasm";
  timeout_ms?: number;
  run_as?: SourceRunAs;
  when?: FunctionPredicate[];
  re_runnable?: boolean;
  retry?: Record<string, unknown>;
  timezone?: string;
  operations?: string[];
  env?: string[];
}

/**
 * A `when` predicate (#597): a conjunct the dispatcher evaluates on the row images
 * before firing. `changed_to` is UPDATE-only.
 */
export interface FunctionPredicate {
  field: string;
  eq?: unknown;
  changed_to?: unknown;
}

/**
 * Complete schema definition.
 */
/**
 * Refuse `localized` on anything but a `String` (#1527): a locale map holds strings. The
 * type-string API refuses `Localized<number>` where it is declared; the `localized: true`
 * option is checked here, at export, for every field, input field and mutation argument.
 */
function refuseLocalizedNonStrings(schema: Schema): void {
  const declared: Array<[string, { name: string; type: string; localized?: boolean }]> = [
    ...schema.types.flatMap((t) =>
      (t.fields as unknown as Array<{ name: string; type: string; localized?: boolean }>).map(
        (f) => [t.name, f] as [string, { name: string; type: string; localized?: boolean }]
      )
    ),
    ...(schema.input_types ?? []).flatMap((t) =>
      (t.fields as unknown as Array<{ name: string; type: string; localized?: boolean }>).map(
        (f) => [t.name, f] as [string, { name: string; type: string; localized?: boolean }]
      )
    ),
    ...schema.mutations.flatMap((m) =>
      m.arguments.map((a) => [m.name, a] as [string, ArgumentDefinition])
    ),
  ];
  for (const [owner, field] of declared) {
    if (field.localized === true && field.type !== "String") {
      throw new Error(
        `${owner}.${field.name} is localized but is a ${field.type}; only a String can be ` +
          "localized (a localized field is a String stored as a locale map)"
      );
    }
  }
}

export interface Schema {
  types: TypeDefinition[];
  queries: QueryDefinition[];
  mutations: MutationDefinition[];
  subscriptions: SubscriptionDefinition[];
  enums?: EnumDefinition[];
  interfaces?: InterfaceDefinition[];
  input_types?: InputTypeDefinition[];
  unions?: UnionDefinition[];
  fact_tables?: FactTableDefinition[];
  observers?: ObserverDefinition[];
  sources?: SourceDefinition[];
  functions?: FunctionDefinition[];
  /** Apollo Federation v2 metadata, included when generateSchemaJson() is used. */
  federation?: { enabled: boolean; version: string; [key: string]: unknown };
  /** Custom scalar definitions, included when scalars are registered. */
  customScalars?: Record<string, { name: string; description: string; validate: boolean }>;
}

/**
 * Normalise camelCase config keys to snake_case so the Rust compiler receives
 * the expected field names.  Handles all known camelCase keys used in decorator
 * config objects and performs structural transformations for inject and deprecated.
 */
/** Valid HTTP methods for REST annotations. */
const VALID_REST_METHODS = new Set(["GET", "POST", "PUT", "PATCH", "DELETE"]);

/** Valid `input_style` values: how the `input` arg is passed to the SQL function. */
const VALID_INPUT_STYLES = new Set(["flatten", "jsonb"]);

/** An inject param name must be a plain identifier (ports the Python SDK rule). */
const INJECT_KEY_RE = /^[A-Za-z_][A-Za-z0-9_]*$/;
/**
 * An inject source must be `jwt:<claim>` with an identifier claim, or on a mutation
 * `jwt_optional:<claim>`, which passes NULL when the token lacks the claim (#1418).
 */
const INJECT_SOURCE_RE = /^jwt(_optional)?:[A-Za-z_][A-Za-z0-9_]*$/;

function normaliseConfig(
  config: Record<string, unknown>,
  argNames?: Set<string>,
  operation: "query" | "mutation" = "query"
): Record<string, unknown> {
  const keyMap: Record<string, string> = {
    sqlSource: "sql_source",
    autoParams: "auto_params",
    jsonbColumn: "jsonb_column",
    cacheTtlSeconds: "cache_ttl_seconds",
    invalidatesViews: "invalidates_views",
    invalidatesFactTables: "invalidates_fact_tables",
    paginationOrder: "pagination_order",
    relayCursorColumn: "relay_cursor_column",
    relayCursorType: "relay_cursor_type",
    requiresRole: "requires_role",
    additionalViews: "additional_views",
    excludeInjectDefaults: "exclude_inject_defaults",
    inputStyle: "input_style",
    changelogPreImage: "changelog_pre_image",
    retryOnAbort: "retry_on_abort",
    successFields: "success_fields",
    cascadeSource: "cascade_source",
  };

  // REST annotation validation
  const hasRestPath = "restPath" in config && config.restPath != null;
  const hasRestMethod = "restMethod" in config && config.restMethod != null;

  if (hasRestMethod && !hasRestPath) {
    throw new Error("restMethod requires restPath to be set");
  }

  if (hasRestMethod) {
    const method = String(config.restMethod).toUpperCase();
    if (!VALID_REST_METHODS.has(method)) {
      throw new Error(
        `Invalid REST method '${config.restMethod}'. Must be one of: ${[...VALID_REST_METHODS].join(", ")}`
      );
    }
  }

  // changelog opt-out flag must be a real boolean so the compiler's typed field
  // deserialises; omitting it lets the compiler default it to true.
  if ("changelog" in config && typeof config.changelog !== "boolean") {
    throw new Error(`changelog must be a boolean (got ${typeof config.changelog})`);
  }

  // changelog_pre_image opt-in flag must be a real boolean; omitting it lets the
  // compiler default it to false (after-image only).
  if ("changelogPreImage" in config && typeof config.changelogPreImage !== "boolean") {
    throw new Error(`changelogPreImage must be a boolean (got ${typeof config.changelogPreImage})`);
  }

  // retry_on_abort opt-out flag must be a real boolean; omitting it lets the
  // mutation follow the server's transaction retry policy.
  if ("retryOnAbort" in config && typeof config.retryOnAbort !== "boolean") {
    throw new Error(`retryOnAbort must be a boolean (got ${typeof config.retryOnAbort})`);
  }

  // input_style controls how the `input` arg reaches the SQL function: "flatten"
  // (positional columns, the default) or "jsonb" (the whole input as one jsonb
  // arg). Orthogonal to operation; omitting it lets the compiler default it to
  // "flatten". Reject unknown values loudly at authoring time.
  if ("inputStyle" in config) {
    if (typeof config.inputStyle !== "string") {
      throw new Error(`inputStyle must be a string (got ${typeof config.inputStyle})`);
    }
    if (!VALID_INPUT_STYLES.has(config.inputStyle)) {
      throw new Error(
        `inputStyle must be one of ${[...VALID_INPUT_STYLES].join(", ")} (got '${config.inputStyle}')`
      );
    }
  }

  // successFields (#1397): typed facts a cascade mutation's payload carries next to its
  // entity, returned by the function in its row's `result jsonb` column. Only a cascade
  // mutation has a payload to carry them; the compiler checks each type.
  if ("successFields" in config) {
    const fields = config.successFields;
    if (
      operation !== "mutation" ||
      !Array.isArray(fields) ||
      fields.some(
        (f) =>
          typeof f !== "object" ||
          f === null ||
          typeof (f as SuccessField).name !== "string" ||
          (f as SuccessField).name === "" ||
          typeof (f as SuccessField).type !== "string" ||
          typeof (f as SuccessField).nullable !== "boolean"
      )
    ) {
      throw new Error(
        "successFields must be a mutation's array of { name, type, nullable } fields, " +
          `got ${JSON.stringify(fields)}`
      );
    }
    if (config.cascade !== true) {
      throw new Error(
        "successFields are served on the cascade payload; declare the mutation cascade: true"
      );
    }
  }

  // cascadeSource (#1391): "pg_tviews" merges the TVIEW rows pg_tviews reports the
  // transaction changed into the mutation's cascade, so it needs one.
  if ("cascadeSource" in config) {
    const source = config.cascadeSource;
    if (operation !== "mutation" || (source !== "function" && source !== "pg_tviews")) {
      throw new Error(
        `cascadeSource must be a mutation's "function" or "pg_tviews", got ${JSON.stringify(source)}`
      );
    }
    if (source !== "function" && config.cascade !== true) {
      throw new Error(
        'cascadeSource "pg_tviews" merges into the mutation\'s cascade; declare it cascade: true'
      );
    }
  }

  // excludeInjectDefaults opts this operation out of named [inject_defaults] keys
  // (#1383). The compiler checks each name against the defaults; here, only the shape.
  if ("excludeInjectDefaults" in config) {
    const excluded = config.excludeInjectDefaults;
    if (
      !Array.isArray(excluded) ||
      excluded.some((k) => typeof k !== "string" || !INJECT_KEY_RE.test(k))
    ) {
      throw new Error(
        "excludeInjectDefaults must be an array of parameter names (identifiers), " +
          `got ${JSON.stringify(excluded)}`
      );
    }
  }

  const result: Record<string, unknown> = {};
  for (const [key, value] of Object.entries(config)) {
    if (key === "restPath" || key === "restMethod") {
      // Handled below as a rest block
      continue;
    } else if (key === "inject" && value !== null && typeof value === "object") {
      // Transform { param: "jwt:claim" } → inject_params: { param: { source: "jwt", claim: "claim" } }
      // Malformed specs are rejected loudly rather than silently dropped, matching
      // the Python SDK's `_validate_inject` (M-ts-inject).
      const injected: Record<string, { source: string; claim: string }> = {};
      for (const [param, spec] of Object.entries(value as Record<string, unknown>)) {
        if (!INJECT_KEY_RE.test(param)) {
          throw new Error(
            `inject key '${param}' is not a valid identifier. Keys must start with a ` +
              "letter or underscore and contain only letters, digits, and underscores."
          );
        }
        if (argNames?.has(param)) {
          throw new Error(
            `inject key '${param}' conflicts with a declared GraphQL argument of the same ` +
              "name. Use a different parameter name."
          );
        }
        if (typeof spec !== "string" || !INJECT_SOURCE_RE.test(spec)) {
          throw new Error(
            `inject source '${String(spec)}' for param '${param}' is invalid. Supported ` +
              "format: 'jwt:<claim_name>' (e.g. 'jwt:org_id', 'jwt:sub'), and on a " +
              "mutation 'jwt_optional:<claim_name>'."
          );
        }
        if (operation === "query" && spec.startsWith("jwt_optional:")) {
          throw new Error(
            `inject source '${spec}' for param '${param}' is optional, but a query's ` +
              "inject params filter rows and an absent claim cannot. 'jwt_optional' is " +
              `for mutation arguments; use 'jwt:${spec.slice(spec.indexOf(":") + 1)}'.`
          );
        }
        const colonIdx = spec.indexOf(":");
        injected[param] = { source: spec.slice(0, colonIdx), claim: spec.slice(colonIdx + 1) };
      }
      result["inject_params"] = injected;
    } else if (key === "deprecated" && typeof value === "string") {
      // Transform deprecated: "reason" → deprecation: { reason: "reason" }
      result["deprecation"] = { reason: value };
    } else {
      result[keyMap[key] ?? key] = value;
    }
  }

  // Build rest block from restPath/restMethod
  // The default method is set by the caller (registerQuery/registerMutation)
  if (hasRestPath) {
    const method = hasRestMethod ? String(config.restMethod).toUpperCase() : undefined;
    result["rest"] = {
      path: config.restPath,
      method,
    };
  }

  return result;
}

/**
 * Global schema registry (singleton).
 *
 * Maintains maps of all registered types, queries, mutations, and analytics definitions.
 * These are collected during decorator evaluation and exported to schema.json.
 */
/**
 * The `ActorType` roster, snake_case as the compiler spells it
 * (`crates/fraiseql-core/src/security/actor_type.rs`).
 */
export const ACTOR_TYPES = ["human_user", "service_account", "ai_agent", "system_job"] as const;

/**
 * Validate `expose` where the author wrote it: `"public"` (the default) or `"functions"`,
 * an operation only functions call, through the query bridge. A misspelt audience refused
 * here never reaches a schema that would publish the operation.
 */
function validateExpose(value: unknown, context: string): void {
  if (value !== undefined && value !== "public" && value !== "functions") {
    throw new Error(
      `${context}: expose must be "public" (the default) or "functions" ` +
        `(got ${JSON.stringify(value)}).`
    );
  }
}

/**
 * Validate a `requires_actor` allow-list where the author wrote it.
 *
 * #966's actor gate is enforced in the same executor arm as `requires_role`, on every
 * transport, and was authorable only by hand-writing `schema.json` (#1123). The compiler
 * refuses an unknown token by name, but only at compile time — a security gate that fails
 * late fails after the author has stopped looking.
 *
 * An empty list is refused rather than passed on: the compiled schema omits the key when
 * empty, so `requires_actor: []` reads as a declared gate and compiles to none at all.
 */
function validateRequiresActor(value: unknown, context: string): void {
  if (!Array.isArray(value)) {
    throw new Error(
      `${context}: requires_actor must be an array of actor types. Valid: ${ACTOR_TYPES.join(", ")}.`
    );
  }
  if (value.length === 0) {
    throw new Error(
      `${context}: requires_actor is an empty array. An empty allow-list admits nobody ` +
        `and is dropped from the compiled schema, which admits everybody — name the ` +
        `actor types instead. Valid: ${ACTOR_TYPES.join(", ")}.`
    );
  }
  const unknown = value.filter((a) => !ACTOR_TYPES.includes(a as (typeof ACTOR_TYPES)[number]));
  if (unknown.length > 0) {
    throw new Error(
      `${context}: requires_actor names unknown actor type(s) ${JSON.stringify(unknown)}. ` +
        `Valid: ${ACTOR_TYPES.join(", ")}.`
    );
  }
}

export class SchemaRegistry {
  private static types: Map<string, TypeDefinition> = new Map();
  private static queries: Map<string, QueryDefinition> = new Map();
  private static mutations: Map<string, MutationDefinition> = new Map();
  private static subscriptions: Map<string, SubscriptionDefinition> = new Map();
  private static enums: Map<string, EnumDefinition> = new Map();
  private static interfaces: Map<string, InterfaceDefinition> = new Map();
  private static inputTypes: Map<string, InputTypeDefinition> = new Map();
  private static unions: Map<string, UnionDefinition> = new Map();
  private static factTables: Map<string, FactTableDefinition> = new Map();
  private static observers: Map<string, ObserverDefinition> = new Map();
  private static sources: Map<string, SourceDefinition> = new Map();
  private static functions: Map<string, FunctionDefinition> = new Map();
  private static customScalars: Map<string, { class: typeof CustomScalar; description?: string }> =
    new Map();

  /**
   * Register a GraphQL type.
   *
   * @param name - Type name (e.g., "User")
   * @param fields - List of field definitions
   * @param description - Optional type description
   * @param options - Additional type options
   */
  /**
   * Keep only the keys `IntermediateField` declares, dropping the authoring-only ones.
   *
   * `computed` is the reason this exists (#1183). It is an authoring-time flag —
   * `crud.ts` reads it to decide which fields to omit from the input types *it*
   * generates, and that generation happens before export. The compiler has no `crud`
   * concept and `IntermediateField` is `deny_unknown_fields`, so emitting the key made
   * `fraiseql compile` refuse **the whole document**, with an error naming a key this
   * SDK's own `FieldMetadata` interface documents. #927 fixed exactly this in the Python
   * SDK, in `registry.py::_build_field_def`, and #1025 says its closure is what made this
   * one look resolved; it was never applied here.
   *
   * An allow-list rather than `delete f.computed`, and the same allow-list Python keeps,
   * because the failure mode is a *class*: the next key added to `FieldMetadata` is
   * equally invisible until something compiles a schema that carries it. A key that
   * belongs in the compiled schema and is missing from this list shows up as a lost
   * observation in the cross-SDK conformance suite, which is the gate that compiles what
   * every SDK authors.
   *
   * The list is `IntermediateField`'s members
   * (`crates/fraiseql-cli/src/schema/intermediate/types.rs`). `default` is deliberately
   * absent: it is an input-field key, and input types are registered through
   * `registerInputType`, which does not run this.
   */
  private static readonly COMPILED_FIELD_KEYS = new Set([
    "name",
    "type",
    "nullable",
    "description",
    "directives",
    "deprecated",
    "requires_scope",
    "on_deny",
    "vector_config",
    "vector_distance",
    "authorize",
    "hierarchy",
    "localized",
    "scoped_like_parent",
  ]);

  private static projectToCompiledFields<T extends Field>(fields: T[]): T[] {
    return fields.map((f) => {
      const kept = Object.fromEntries(
        Object.entries(f).filter(([key]) => this.COMPILED_FIELD_KEYS.has(key))
      );
      return kept as unknown as T;
    });
  }

  /**
   * Enforce the entity-identity convention (ADR-0017): a field named `id` typed as a
   * wire-transparent string scalar (`String`/`UUID`) is emitted as `ID`, so the
   * `schema.json` satisfies the compiler's global-`id: ID` contract (Node /
   * CascadeNode / federation `@key(fields: "id")`) at the source. A numeric `id`
   * (`Int`) is left as-is; the compiler flags it if the type opts into a Node-style
   * interface. Applied to every type / interface / input registration sink.
   */
  private static canonicalizeIdFields<T extends Field>(fields: T[]): T[] {
    return fields.map((f) =>
      f.name === "id" && (f.type === "String" || f.type === "UUID") ? { ...f, type: "ID" } : f
    );
  }

  /**
   * Rename `requiresScope` to the key the compiler reads.
   *
   * `FieldMetadata` declares `requiresScope`, the field-metadata example documents it,
   * and nothing ever converted it — so it reached `fraiseql compile` camelCased and the
   * compile was refused by name (#925). Loud, but it made the documented spelling
   * unusable. The snake_case form is passed through untouched, since the conformance
   * fixtures and every other SDK write it directly.
   *
   * Multiple scopes are refused rather than truncated: the compiled schema and the
   * runtime field filter each represent exactly one required scope, so keeping the
   * first would serve a field to callers holding only that one. This matches the PHP
   * exporter's rule (#807).
   */
  private static canonicalizeFieldScopes<T extends Field>(fields: T[]): T[] {
    return fields.map((f) => {
      const { requiresScope, ...rest } = f as T & { requires_scope?: string };
      if (requiresScope === undefined) {
        return f;
      }
      if (Array.isArray(requiresScope)) {
        if (requiresScope.length > 1) {
          throw new Error(
            `Field '${f.name}' requires ${requiresScope.length} scopes; multiple required ` +
              `scopes are not supported — declare a single scope.`
          );
        }
        return { ...rest, requires_scope: requiresScope[0] } as unknown as T;
      }
      return { ...rest, requires_scope: requiresScope } as unknown as T;
    });
  }

  /**
   * Turn the authoring spelling of field deprecation into the compiler's shape.
   *
   * `FieldMetadata` declares `deprecated?: boolean | string`, the field-metadata example
   * documents it, and nothing ever converted it — so the field reached `fraiseql compile`
   * carrying a bare string or boolean where `IntermediateDeprecation` expects
   * `{ reason }`. Before #1025 the key was not a member of `IntermediateField` at all, so
   * the whole document was refused; now the key is accepted and the *shape* is what has to
   * be right.
   *
   * `true` means deprecated with no stated reason, which the compiler models as an absent
   * `reason`. `false` means not deprecated, so the key is dropped rather than emitted as an
   * empty deprecation.
   */
  private static canonicalizeFieldDeprecation<T extends Field>(fields: T[]): T[] {
    return fields.map((f) => {
      const { deprecated, ...rest } = f as T & { deprecated?: boolean | string };
      if (deprecated === undefined || deprecated === false) {
        return deprecated === undefined ? f : (rest as unknown as T);
      }
      const reason = typeof deprecated === "string" ? { reason: deprecated } : {};
      return { ...rest, deprecated: reason } as unknown as T;
    });
  }

  /**
   * Rename the vector keys to the ones the compiler reads, and fill the two defaults.
   *
   * Same shape as `canonicalizeFieldScopes` and for the same reason (#925): this SDK
   * documents camelCase field metadata, and a key that reaches `fraiseql compile`
   * camelCased is refused by name. `index_type` and `distance_metric` are written out
   * even when the author left them off, so the `schema.json` says which index and
   * which metric the column will get rather than leaving it to a default the author
   * cannot see.
   */
  private static canonicalizeVectorFields<T extends Field>(fields: T[]): T[] {
    return fields.map((f) => {
      const { vectorConfig, vectorDistance, ...rest } = f as T & {
        vector_config?: unknown;
        vector_distance?: string;
      };
      if (vectorConfig === undefined && vectorDistance === undefined) {
        return f;
      }
      if (vectorConfig !== undefined && vectorDistance !== undefined) {
        throw new Error(
          `Field '${f.name}' declares both vectorConfig and vectorDistance. A field is ` +
            `either an embedding or the Float reporting how far a search's result was ` +
            `from the query vector, not both.`
        );
      }
      const out = { ...rest } as unknown as T & {
        vector_config?: unknown;
        vector_distance?: string;
      };
      if (vectorConfig !== undefined) {
        if (!Number.isInteger(vectorConfig.dimensions) || vectorConfig.dimensions < 1) {
          throw new Error(
            `Field '${f.name}' declares ${vectorConfig.dimensions} vector dimensions; ` +
              `dimensions must be a whole number of at least 1.`
          );
        }
        out.vector_config = {
          dimensions: vectorConfig.dimensions,
          index_type: vectorConfig.indexType ?? "hnsw",
          distance_metric: vectorConfig.distanceMetric ?? "cosine",
        };
      }
      if (vectorDistance !== undefined) {
        out.vector_distance = vectorDistance;
      }
      return out;
    });
  }

  /**
   * Rename `scopedLikeParent` to the key the compiler reads (#1737), and emit it only when
   * declared: `false` declares nothing, so it writes no key.
   */
  private static canonicalizeScopedLikeParent<T extends Field>(fields: T[]): T[] {
    return fields.map((f) => {
      const { scopedLikeParent, ...rest } = f as T & { scopedLikeParent?: boolean };
      if (scopedLikeParent === undefined) {
        return f;
      }
      return (scopedLikeParent ? { ...rest, scoped_like_parent: true } : rest) as unknown as T;
    });
  }

  static registerType(
    name: string,
    fields: Field[],
    description?: string,
    options?: {
      relay?: boolean;
      sqlSource?: string;
      jsonbColumn?: string;
      isError?: boolean;
      requiresRole?: string;
      implements?: string[];
      relationships?: Relationship[];
      subscriptionPolicy?: SubscriptionPolicy;
      periods?: Period[];
    }
  ): void {
    // `@Type()` registers the name with no fields, because TypeScript erases field
    // types and the decorator has nothing else to record. The documented follow-up is
    // `registerTypeFields(name, [...])` — which used to hit this duplicate guard and
    // throw, so the pairing shown in `registerTypeFields`'s own docstring was
    // impossible and `@Type()` had no way to ever acquire fields (#733).
    //
    // A fieldless prior registration is therefore completed, not rejected. Two
    // registrations that both carry fields are still a genuine name collision.
    this.refuseOutputRules(name, fields);
    const existing = this.types.get(name);
    if (existing && (existing.fields.length > 0 || fields.length === 0)) {
      throw new Error(
        `Type '${name}' is already registered. Each name must be unique within a schema.`
      );
    }
    fields = this.projectToCompiledFields(
      this.canonicalizeScopedLikeParent(
        this.canonicalizeVectorFields(
          this.canonicalizeFieldDeprecation(
            this.canonicalizeFieldScopes(this.canonicalizeIdFields(fields))
          )
        )
      )
    );
    const typeDef: TypeDefinition = { name, fields, description };
    if (options?.relay) typeDef.relay = true;
    if (options?.sqlSource) typeDef.sql_source = options.sqlSource;
    if (options?.jsonbColumn) typeDef.jsonb_column = options.jsonbColumn;
    if (options?.isError) typeDef.is_error = true;
    if (options?.requiresRole) typeDef.requires_role = options.requiresRole;
    if (options?.implements) typeDef.implements = options.implements;
    // #1266: emitted only when non-empty, so a type declaring none is byte-identical
    // to pre-#1266 output.
    if (options?.relationships?.length) {
      typeDef.relationships = projectRelationships(
        name,
        options.relationships
      ) as unknown as Relationship[];
    }
    // #1657: emitted only when declared, in the compiler's snake_case spelling.
    if (options?.subscriptionPolicy) {
      const policy = options.subscriptionPolicy;
      typeDef.subscription_policy = {
        owner_path: policy.ownerPath,
        identity_field: policy.identityField,
        ...(policy.bypassRoles?.length ? { bypass_roles: policy.bypassRoles } : {}),
      };
    }
    if (options?.periods?.length) {
      typeDef.periods = projectPeriods(name, options.periods);
    }
    this.types.set(name, typeDef);
  }

  /**
   * Register a GraphQL query.
   *
   * @param name - Query name
   * @param returnType - Return type name
   * @param returnsList - Whether query returns a list
   * @param nullable - Whether result can be null
   * @param args - List of argument definitions
   * @param description - Optional query description
   * @param config - Additional configuration (sql_source, etc.)
   */
  static registerQuery(
    name: string,
    returnType: string,
    returnsList: boolean,
    nullable: boolean,
    args: ArgumentDefinition[],
    description?: string,
    config?: Record<string, unknown>
  ): void {
    if (this.queries.has(name)) {
      throw new Error(
        `Query '${name}' is already registered. Each name must be unique within a schema.`
      );
    }
    if (config?.requires_actor !== undefined) {
      validateRequiresActor(config.requires_actor, `query '${name}'`);
    }
    validateExpose(config?.expose, `query '${name}'`);
    validateFromWhere(args, `query '${name}'`, true);
    const cleanType = returnsList ? returnType.replace(/[[\]!]/g, "") : returnType;

    // Relay validation — fail fast at authoring time
    if (config?.relay) {
      if (!returnsList) {
        throw new Error(
          `registerQuery('${name}'): relay: true requires returns_list to be true. ` +
            "Relay connections only apply to list queries."
        );
      }
      if (!config.sqlSource) {
        throw new Error(
          `registerQuery('${name}'): relay: true requires sqlSource to be set. ` +
            "The compiler needs the view name to derive the cursor column."
        );
      }
      // Strip limit/offset from autoParams — relay uses first/after/last/before instead
      if (config.autoParams) {
        const ap = { ...(config.autoParams as Record<string, boolean>) };
        delete ap["limit"];
        delete ap["offset"];
        config = { ...config, autoParams: ap };
      }
    }

    // Normalise camelCase config keys to snake_case for the compiler
    const normalisedConfig = config
      ? normaliseConfig(config, new Set(args.map((a) => a.name)))
      : undefined;

    // Default REST method to GET for queries
    if (normalisedConfig?.rest) {
      const rest = normalisedConfig.rest as { path: string; method?: string };
      if (!rest.method) {
        rest.method = "GET";
      }
    }

    this.queries.set(name, {
      name,
      return_type: cleanType,
      returns_list: returnsList,
      nullable,
      arguments: args,
      description,
      ...normalisedConfig,
    });
  }

  /**
   * Register a GraphQL mutation.
   *
   * @param name - Mutation name
   * @param returnType - Return type name
   * @param returnsList - Whether mutation returns a list
   * @param nullable - Whether result can be null
   * @param args - List of argument definitions
   * @param description - Optional mutation description
   * @param config - Additional configuration (sql_source, operation, etc.)
   */
  static registerMutation(
    name: string,
    returnType: string,
    returnsList: boolean,
    nullable: boolean,
    args: ArgumentDefinition[],
    description?: string,
    config?: Record<string, unknown>
  ): void {
    if (this.mutations.has(name)) {
      throw new Error(
        `Mutation '${name}' is already registered. Each name must be unique within a schema.`
      );
    }
    if (config?.requires_actor !== undefined) {
      validateRequiresActor(config.requires_actor, `mutation '${name}'`);
    }
    validateExpose(config?.expose, `mutation '${name}'`);
    validateFromWhere(args, `mutation '${name}'`, false);
    const cleanType = returnsList ? returnType.replace(/[[\]!]/g, "") : returnType;

    // Normalise camelCase config keys to snake_case for the compiler
    const normalisedConfig = config
      ? normaliseConfig(config, new Set(args.map((a) => a.name)), "mutation")
      : undefined;

    // Default REST method to POST for mutations
    if (normalisedConfig?.rest) {
      const rest = normalisedConfig.rest as { path: string; method?: string };
      if (!rest.method) {
        rest.method = "POST";
      }
    }

    this.mutations.set(name, {
      name,
      return_type: cleanType,
      returns_list: returnsList,
      nullable,
      arguments: args,
      description,
      ...normalisedConfig,
    });
  }

  /**
   * Register a GraphQL subscription.
   *
   * Subscriptions in FraiseQL are compiled projections of database events.
   * They are sourced from LISTEN/NOTIFY or CDC, not resolver-based.
   *
   * `entityType` is the authoring spelling of the compiler's `return_type`, resolved
   * here rather than at compile time. There is no `nullable` and no `operation`: the
   * runtime subscription model has neither, so emitting them failed the document
   * instead of doing anything (#1024).
   *
   * @param name - Subscription name
   * @param entityType - Entity type name being subscribed to (the return type)
   * @param args - List of argument definitions (filters)
   * @param description - Optional subscription description
   * @param options - topic, filter, projected fields, deprecation
   */
  static registerSubscription(
    name: string,
    entityType: string,
    args: ArgumentDefinition[],
    description?: string,
    options?: SubscriptionOptions
  ): void {
    if (this.subscriptions.has(name)) {
      throw new Error(
        `Subscription '${name}' is already registered. Each name must be unique within a schema.`
      );
    }
    const { topic, filter, fields, deprecated } = options ?? {};
    const definition: SubscriptionDefinition = {
      name,
      return_type: entityType,
      arguments: args,
    };
    if (description !== undefined) {
      definition.description = description;
    }
    if (topic !== undefined) {
      definition.topic = topic;
    }
    if (filter !== undefined) {
      definition.filter = filter;
    }
    if (fields !== undefined && fields.length > 0) {
      definition.fields = fields;
    }
    if (deprecated !== undefined && deprecated !== false) {
      definition.deprecated = typeof deprecated === "string" ? { reason: deprecated } : {};
    }
    this.subscriptions.set(name, definition);
  }

  /**
   * Register a fact table definition.
   *
   * @param tableName - Fact table name
   * @param measures - List of measure definitions
   * @param dimensions - Dimension metadata
   * @param denormalizedFilters - List of denormalized filter definitions
   * @param options.typeName - The type the fact table is read as. Its measures, denormalized
   *   filters and dimension paths are then fields of that type, and an aggregate or window
   *   over the table is gated as a read of it: the type's `requires_scope` and `authorize`
   *   fields and its `requires_role`. A schema whose linked type lacks one of the names the
   *   table declares is refused when it loads. An unlinked fact table declares no field gate.
   * @param options.rowScope - `"relation"`: the relation filters its own rows by tenant, on a
   *   value the server sets per request (a `current_setting(...)` fed by a JWT-sourced session
   *   variable, never client input), and the server adds no tenant predicate to its aggregate
   *   and window roots (#1799). In a schema that scopes its reads by inject params, a fact
   *   table read as such a type, or with a column they inject, is refused at compile without
   *   it, unless `options.inject` scopes it.
   * @param options.inject - Filters the server composes into every aggregate and window over
   *   the table (#1800): `{ column: "jwt:<claim>" }`, each column one of `denormalizedFilters`,
   *   equal to the caller's claim. A caller without the claim, or without a token, is refused.
   *   Absent, the table inherits its linked type's `inject_params` when the type declares any.
   *   Not with `rowScope`.
   * @throws Error on an `inject` entry that is not `"jwt:<claim>"` on a denormalized filter, or
   *   that sits beside `rowScope`.
   */
  static registerFactTable(
    tableName: string,
    measures: Measure[],
    dimensions: Dimension,
    denormalizedFilters: DenormalizedFilter[],
    options?: { typeName?: string; rowScope?: "relation"; inject?: Record<string, string> }
  ): void {
    const injectParams = factTableInjectParams(
      tableName,
      options?.inject,
      denormalizedFilters,
      options?.rowScope
    );
    const factTable: FactTableDefinition = {
      table_name: tableName,
      measures,
      dimensions,
      denormalized_filters: denormalizedFilters,
    };
    if (options?.typeName) factTable.type_name = options.typeName;
    if (options?.rowScope) factTable.row_scope = options.rowScope;
    if (injectParams) factTable.inject_params = injectParams;
    this.factTables.set(tableName, factTable);
  }

  /**
   * Register an observer.
   *
   * @param name - Observer function name
   * @param entity - Entity type to observe
   * @param event - Event type (INSERT, UPDATE, or DELETE)
   * @param actions - List of action configurations
   * @param condition - Optional condition expression
   * @param retry - Retry configuration; left out, the server's own policy applies
   */
  static registerObserver(
    name: string,
    entity: string,
    event: string,
    actions: ObserverAction[],
    condition?: string,
    retry?: ObserverRetryConfig
  ): void {
    this.observers.set(name, {
      name,
      entity,
      event: event.toUpperCase(),
      actions,
      condition,
      ...(retry !== undefined ? { retry } : {}),
    });
  }

  /**
   * Register a scheduled ingress source (#573).
   *
   * @param name - Source name (unique) — the durable-cursor row and advisory-lease key.
   * @param schedule - POSIX cron expression (e.g. "*\/5 * * * *").
   * @param fn - The bound Deno connector function name.
   * @param cursor - Optional distinct cursor name (defaults to the source name).
   * @param enabled - Whether the source is scheduled (default true).
   * @param runAs - Optional least-privilege authority ceiling (#573).
   * @param options - Optional connector-specific options, opaque to the framework.
   * @param timezone - Optional IANA timezone the schedule is read in (default UTC).
   */
  static registerSource(
    name: string,
    schedule: string,
    fn: string,
    cursor?: string,
    enabled: boolean = true,
    runAs?: SourceRunAs,
    options?: Record<string, unknown>,
    timezone?: string
  ): void {
    const definition: SourceDefinition = { name, schedule, function: fn, enabled };
    if (timezone !== undefined) {
      definition.timezone = timezone;
    }
    if (cursor !== undefined) {
      definition.cursor = cursor;
    }
    if (runAs !== undefined) {
      definition.run_as = runAs;
    }
    if (options !== undefined) {
      definition.options = options;
    }
    this.sources.set(name, definition);
  }

  /**
   * Register a serverless function definition (#1325).
   *
   * The name is stored **verbatim**. It is the module file stem — the server loads
   * `<module_dir>/<name>.<ext>` — so the camelCase recasing this registry applies to
   * GraphQL names would make the compiler look for a file the author never wrote.
   *
   * @param definition - The function definition, already in compiled shape.
   */
  static registerFunction(definition: FunctionDefinition): void {
    this.functions.set(definition.name, definition);
  }

  /**
   * Register a GraphQL enum type.
   *
   * @param name - Enum name (e.g., "OrderStatus")
   * @param values - List of enum value definitions
   * @param description - Optional enum description
   */
  static registerEnum(name: string, values: EnumValue[], description?: string): void {
    if (this.enums.has(name)) {
      throw new Error(
        `Enum '${name}' is already registered. Each name must be unique within a schema.`
      );
    }
    this.enums.set(name, {
      name,
      values,
      description,
    });
  }

  /**
   * Register a GraphQL interface type.
   *
   * @param name - Interface name (e.g., "Node")
   * @param fields - List of field definitions
   * @param description - Optional interface description
   */
  static registerInterface(name: string, fields: Field[], description?: string): void {
    this.refuseOutputRules(name, fields);
    if (this.interfaces.has(name)) {
      throw new Error(
        `Interface '${name}' is already registered. Each name must be unique within a schema.`
      );
    }
    this.interfaces.set(name, {
      name,
      fields: this.projectToCompiledFields(
        this.canonicalizeFieldDeprecation(
          this.canonicalizeFieldScopes(this.canonicalizeIdFields(fields))
        )
      ),
      description,
    });
  }

  /**
   * Register a GraphQL input type.
   *
   * @param name - Input type name (e.g., "CreateUserInput")
   * @param fields - List of field definitions with optional defaults
   * @param description - Optional input type description
   */
  static registerInputType(
    name: string,
    fields: Array<Field & { default?: unknown }>,
    description?: string
  ): void {
    if (this.inputTypes.has(name)) {
      throw new Error(
        `Input type '${name}' is already registered. Each name must be unique within a schema.`
      );
    }
    this.inputTypes.set(name, {
      name,
      fields: this.compileFieldRules(
        name,
        this.canonicalizeFieldDeprecation(
          this.canonicalizeFieldScopes(this.canonicalizeIdFields(fields))
        )
      ),
      description,
    });
  }

  /**
   * Export each input field's `rules` under the key the compiler reads, `validation_rules`,
   * in the compiled spelling. Each must be a `Rule` a `rule` builder made.
   */
  private static compileFieldRules<T extends Field>(
    owner: string,
    fields: T[]
  ): Array<T & { validation_rules?: CompiledRule[] }> {
    return fields.map((f) => {
      const { rules, ...rest } = f;
      if (rules === undefined) {
        return f;
      }
      for (const declared of rules) {
        if (!(declared instanceof Rule)) {
          throw new Error(
            `${owner}.${f.name}: ${JSON.stringify(declared)} is not a rule; build each one ` +
              "with rule (rule.email(), rule.length({ max: 255 }), ...)"
          );
        }
      }
      return rules.length === 0
        ? (rest as T)
        : { ...(rest as T), validation_rules: rules.map((declared) => declared.toCompiled()) };
    });
  }

  /** Refuse rules on an output field: it holds no written value. */
  private static refuseOutputRules(owner: string, fields: Field[]): void {
    const declaring = fields.find((f) => f.rules !== undefined && f.rules.length > 0);
    if (declaring) {
      throw new Error(
        `${owner}.${declaring.name}: rules hold the values written at an input field; ` +
          "declare them on a field passed to input(...) " +
          "(a crud type's generated inputs carrying them: #3339)"
      );
    }
  }

  /**
   * Register a GraphQL union type.
   *
   * @param name - Union name (e.g., "SearchResult")
   * @param memberTypes - List of member type names
   * @param description - Optional union description
   */
  static registerUnion(name: string, memberTypes: string[], description?: string): void {
    if (this.unions.has(name)) {
      throw new Error(
        `Union '${name}' is already registered. Each name must be unique within a schema.`
      );
    }
    this.unions.set(name, {
      name,
      member_types: memberTypes,
      description,
    });
  }

  /**
   * Register a custom scalar.
   *
   * @param name - Scalar name (e.g., "Email")
   * @param scalarClass - The CustomScalar subclass
   * @param description - Optional scalar description
   *
   * @throws If scalar name is not unique
   */
  static registerScalar(
    name: string,
    scalarClass: typeof CustomScalar,
    description?: string
  ): void {
    if (this.customScalars.has(name)) {
      throw new Error(
        `Scalar '${name}' is already registered. Each name must be unique within a schema.`
      );
    }
    this.customScalars.set(name, { class: scalarClass, description });
  }

  /**
   * Get all registered custom scalars.
   *
   * @returns Map of scalar names to CustomScalar classes
   */
  static getCustomScalars(): Map<string, typeof CustomScalar> {
    const result = new Map<string, typeof CustomScalar>();
    for (const [name, { class: scalarClass }] of this.customScalars) {
      result.set(name, scalarClass);
    }
    return result;
  }

  /**
   * Get the complete schema as an object.
   *
   * @returns Schema object with types, queries, mutations, subscriptions, and analytics sections
   */
  static getSchema(): Schema {
    const schema: Schema = {
      types: Array.from(this.types.values()),
      queries: Array.from(this.queries.values()),
      mutations: Array.from(this.mutations.values()),
      subscriptions: Array.from(this.subscriptions.values()),
    };

    if (this.enums.size > 0) {
      schema.enums = Array.from(this.enums.values());
    }

    if (this.interfaces.size > 0) {
      schema.interfaces = Array.from(this.interfaces.values());
    }

    if (this.inputTypes.size > 0) {
      schema.input_types = Array.from(this.inputTypes.values());
    }

    if (this.unions.size > 0) {
      schema.unions = Array.from(this.unions.values());
    }

    if (this.factTables.size > 0) {
      schema.fact_tables = Array.from(this.factTables.values());
    }

    if (this.observers.size > 0) {
      schema.observers = Array.from(this.observers.values());
    }

    if (this.sources.size > 0) {
      schema.sources = Array.from(this.sources.values());
    }
    if (this.functions.size > 0) {
      schema.functions = Array.from(this.functions.values());
    }

    if (this.customScalars.size > 0) {
      const customScalars: Record<
        string,
        { name: string; description: string; validate: boolean }
      > = {};
      for (const [name, { class: scalarClass, description }] of this.customScalars) {
        customScalars[name] = {
          name,
          description: description ?? "Custom scalar",
          validate: true,
        };
        // Suppress unused variable warning — scalarClass retained for future use
        void scalarClass;
      }
      schema.customScalars = customScalars;
    }

    refuseLocalizedNonStrings(schema);
    return schema;
  }

  /**
   * Clear the registry (useful for testing).
   */
  static clear(): void {
    this.types.clear();
    this.queries.clear();
    this.mutations.clear();
    this.subscriptions.clear();
    this.enums.clear();
    this.interfaces.clear();
    this.inputTypes.clear();
    this.unions.clear();
    this.factTables.clear();
    this.observers.clear();
    this.sources.clear();
    this.functions.clear();
    this.customScalars.clear();
  }
}

/**
 * Validate `registerFactTable`'s `inject` option and return it in its structured wire form
 * (#1800), or `undefined` when none is declared.
 *
 * @throws Error on an entry the server cannot honour as a filter on the table's rows.
 */
function factTableInjectParams(
  tableName: string,
  inject: Record<string, string> | undefined,
  denormalizedFilters: DenormalizedFilter[],
  rowScope: "relation" | undefined
): Record<string, { source: "jwt"; claim: string }> | undefined {
  if (!inject || Object.keys(inject).length === 0) return undefined;
  const owner = `fact table '${tableName}'`;
  if (rowScope) {
    throw new Error(
      `${owner}: rowScope '${rowScope}' (the relation filters its own rows) and inject (the ` +
        "server filters them): declare one."
    );
  }
  const filters = denormalizedFilters.map((f) => f.name).sort();
  const injectParams: Record<string, { source: "jwt"; claim: string }> = {};
  for (const [column, spec] of Object.entries(inject)) {
    const claim = typeof spec === "string" && spec.startsWith("jwt:") ? spec.slice(4) : "";
    if (!claim) {
      throw new Error(
        `${owner}: inject source '${String(spec)}' for column '${column}' filters rows, and ` +
          "only 'jwt:<claim>' can."
      );
    }
    if (!filters.includes(column)) {
      throw new Error(
        `${owner}: inject column '${column}' is not one of its denormalized filters ` +
          `(${filters.map((f) => `'${f}'`).join(", ") || "it has none"}).`
      );
    }
    injectParams[column] = { source: "jwt", claim };
  }
  return injectParams;
}
