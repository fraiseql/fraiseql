/**
 * Serverless function authoring API (#1325).
 *
 * A function is an out-of-band handler the server dispatches on a trigger — after a
 * committed mutation, before one, on a cron schedule, or on an inbound event — and
 * runs in a WASM or Deno sandbox. NO runtime behavior here; the runtime is Rust.
 *
 * The decorated member's name is the function name **and the module file stem**: the
 * server loads `<module_dir>/<name>.<ext>`, so it is carried verbatim rather than
 * recased like every other name this SDK emits.
 *
 * `moduleDir` and `dlqStore` are deliberately not options — they are deployment
 * settings, owned by `[functions]` in `fraiseql.toml`
 * (`docs/architecture/config-vs-settings.md`).
 *
 * @example
 * ```typescript
 * import { FraiseFunction } from "fraiseql";
 *
 * class Functions {
 *   // Runs functions/notify_approved.ts when an order transitions to approved.
 *   @FraiseFunction({
 *     trigger: "after:mutation:Order:update",
 *     when: [{ field: "status", changed_to: "approved" }],
 *   })
 *   notify_approved() {}
 * }
 * ```
 */

import { decoratedMemberName } from "./decorator-name";
import { FunctionPredicate, SchemaRegistry, SourceRunAs } from "./registry";

/**
 * Configuration for the `@FraiseFunction` decorator.
 */
interface FunctionConfig {
  /**
   * Trigger string, e.g. `"after:mutation:Order:update"`,
   * `"before:mutation:placeOrder"`, `"cron:0 * * * *"`.
   *
   * `after:mutation` matches the mutation's **return type**, not its name.
   * `"request:query"` and `"request:mutation"` are not events: the function answers the
   * root field whose `function` names it. A `request:mutation` function writes through
   * `fraiseql_query` as its caller, so it takes no `runAs`.
   */
  trigger: string;
  /** Which sandbox runs the module. Default `"Deno"`. */
  runtime?: "Deno" | "Wasm";
  /** Timeout override; defaults to 500ms for `before:mutation` and 5s otherwise. */
  timeoutMs?: number;
  /** Authority ceiling for the function's `fraiseql_query` writes (#594). Absent ⇒ fail-closed. */
  runAs?: SourceRunAs;
  /** Predicates (#597) evaluated on the row images before firing. */
  when?: FunctionPredicate[];
  /** Opt out of durable dispatch for work that is safe to re-run (ADR 0015). */
  reRunnable?: boolean;
  /** Per-function retry policy for durable dispatch. */
  retry?: Record<string, unknown>;
  /**
   * The IANA timezone a `cron:` trigger's schedule is read in (e.g. `"Europe/Paris"`).
   * Absent: UTC. Refused on any other trigger.
   */
  timezone?: string;
  /**
   * The root queries and mutations the function sends through `fraiseql_query`, by
   * name. Absent: any operation. `[]`: none. A document whose root field is not listed
   * gets the answer an unknown field gets, and `fraiseql compile` refuses a name that is
   * no query or mutation.
   */
  operations?: string[];
  /**
   * The environment variables the function reads through `env_var`. It reads one only
   * when it declares it here **and** the operator grants it in
   * `FRAISEQL_FUNCTIONS_ALLOWED_ENV_VARS`. Absent: none. A `before:mutation` hook reads
   * none, and `fraiseql compile` refuses the key on one.
   */
  env?: string[];
}

/**
 * Method decorator registering a serverless function with the schema registry.
 *
 * Named `FraiseFunction` rather than `Function` because `Function` is a global type
 * in TypeScript: a decorator with that name shadows it inside any module importing
 * this one, and the resulting errors point everywhere except here.
 *
 * @param config - Function configuration
 * @returns Method decorator
 */
export function FraiseFunction(config: FunctionConfig) {
  return function (
    // eslint-disable-next-line @typescript-eslint/no-explicit-any -- method decorator target
    _target: any,
    propertyKeyOrContext: unknown,
    _descriptor?: PropertyDescriptor
  ): void {
    const name = decoratedMemberName(propertyKeyOrContext, "FraiseFunction");
    const lists: [string, unknown, string][] = [
      ["operations", config.operations, "operation names"],
      ["env", config.env, "environment variable names"],
    ];
    for (const [key, names, what] of lists) {
      if (
        names !== undefined &&
        (!Array.isArray(names) || !names.every((n) => typeof n === "string"))
      ) {
        throw new TypeError(
          `Function '${name}': ${key} must be a list of ${what}, got ${JSON.stringify(names)}`
        );
      }
    }
    SchemaRegistry.registerFunction({
      name,
      trigger: config.trigger,
      runtime: config.runtime ?? "Deno",
      ...(config.timeoutMs !== undefined ? { timeout_ms: config.timeoutMs } : {}),
      ...(config.runAs !== undefined ? { run_as: config.runAs } : {}),
      ...(config.when !== undefined ? { when: config.when } : {}),
      ...(config.reRunnable !== undefined ? { re_runnable: config.reRunnable } : {}),
      ...(config.retry !== undefined ? { retry: config.retry } : {}),
      ...(config.timezone !== undefined ? { timezone: config.timezone } : {}),
      ...(config.operations !== undefined ? { operations: [...config.operations] } : {}),
      ...(config.env !== undefined && config.env.length > 0 ? { env: [...config.env] } : {}),
    });
  };
}
