/**
 * Rules an input field holds every written value to, for a field's `rules` option.
 *
 * Each builder returns a {@link Rule}, exported in the compiled schema's spelling. The
 * server refuses a value that breaks a rule before the mutation's SQL function runs,
 * naming the field and the rule, never the value; introspection publishes the rules a
 * field declares.
 *
 * Which field types a rule applies to is checked once, by the compiler: `pattern`,
 * `length`, `oneOfValues`, `luhn`, `mod97`, `email` and `phone` apply to `String` and `ID`
 * fields; `range` to `Int` and `Float` fields. On a list field each item is held to the
 * rules.
 *
 * @example
 * ```ts
 * input("CreateUserInput", [
 *   { name: "email", type: "String", nullable: false,
 *     rules: [rule.email(), rule.length({ max: 255 })] },
 *   { name: "age", type: "Int", nullable: true, rules: [rule.range({ min: 0, max: 150 })] },
 * ]);
 * ```
 */

/** The compiled spelling of a rule: `{ type, value? }`. */
export interface CompiledRule {
  type: string;
  value?: unknown;
}

/** One rule, as a `rule` builder made it. */
export class Rule {
  private constructor(
    readonly kind: string,
    private readonly params?: Record<string, unknown>,
    private readonly rules?: readonly Rule[]
  ) {}

  /** @internal */
  static make(kind: string, params?: Record<string, unknown>, rules?: readonly Rule[]): Rule {
    return new Rule(kind, params, rules);
  }

  /** The rule in the compiled schema's spelling. */
  toCompiled(): CompiledRule {
    if (this.rules) {
      return { type: this.kind, value: this.rules.map((inner) => inner.toCompiled()) };
    }
    if (this.params) {
      return { type: this.kind, value: { ...this.params } };
    }
    return { type: this.kind };
  }
}

/** Inclusive bounds; at least one is given. */
export interface Bounds {
  min?: number;
  max?: number;
}

function bounds(name: string, given: Bounds): { min: number | null; max: number | null } {
  const min = given.min ?? null;
  const max = given.max ?? null;
  if (min === null && max === null) {
    throw new Error(`rule.${name}() needs min or max`);
  }
  for (const bound of [min, max]) {
    if (bound !== null && !Number.isInteger(bound)) {
      throw new Error(`rule.${name}({ min, max }): a bound is an integer, got ${bound}`);
    }
  }
  if (min !== null && max !== null && min > max) {
    throw new Error(`rule.${name}({ min: ${min}, max: ${max} }): min exceeds max`);
  }
  return { min, max };
}

function combined(name: string, rules: Rule[]): Rule[] {
  if (rules.length === 0) {
    throw new Error(`rule.${name}() needs at least one rule`);
  }
  for (const inner of rules) {
    if (!(inner instanceof Rule)) {
      throw new Error(
        `rule.${name}(...) takes rules built by \`rule\`, got ${JSON.stringify(inner)}`
      );
    }
  }
  return rules;
}

/** The rule builders. */
export const rule = {
  /** The value is an email address. */
  email: (): Rule => Rule.make("email"),

  /** The value is an E.164 phone number: `+`, then 2 to 15 digits, the first not 0. */
  phone: (): Rule => Rule.make("phone"),

  /**
   * The whole value matches `regex`, as if written `^(?:regex)$`. `message` is the reason
   * a refused value is given.
   */
  pattern: (regex: string, options: { message?: string } = {}): Rule => {
    if (typeof regex !== "string" || regex.length === 0) {
      throw new Error("rule.pattern(regex): regex must be a non-empty string");
    }
    return Rule.make("pattern", { pattern: regex, message: options.message ?? null });
  },

  /** The value has between `min` and `max` characters, inclusive. */
  length: (given: Bounds): Rule => Rule.make("length", bounds("length", given)),

  /** The number lies between `min` and `max`, inclusive. */
  range: (given: Bounds): Rule => Rule.make("range", bounds("range", given)),

  /** The value is one of `values`. */
  oneOfValues: (values: string[]): Rule => {
    if (values.length === 0 || !values.every((v) => typeof v === "string")) {
      throw new Error("rule.oneOfValues(values): values must be a non-empty list of strings");
    }
    return Rule.make("enum", { values: [...values] });
  },

  /** The value passes the Luhn checksum, as a payment card number does. */
  luhn: (): Rule => Rule.make("checksum", { algorithm: "luhn" }),

  /** The value passes the ISO 7064 MOD 97-10 checksum, as an IBAN does. */
  mod97: (): Rule => Rule.make("checksum", { algorithm: "mod97" }),

  /** The value keeps every one of `rules`. */
  allOf: (...rules: Rule[]): Rule => Rule.make("all", undefined, combined("allOf", rules)),

  /** The value keeps at least one of `rules`. */
  anyOf: (...rules: Rule[]): Rule => Rule.make("any", undefined, combined("anyOf", rules)),
};
