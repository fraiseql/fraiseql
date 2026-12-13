import { SchemaRegistry } from "../registry";
import { input, registerTypeFields } from "../decorators";
import { rule } from "../index";

/**
 * Rules an input field declares: the `rules` option.
 *
 * The server holds every value written at an input field to the rules it declares. The
 * SDK's part is to carry each rule in the compiled spelling, only on an input field;
 * whether a rule applies to the field's type is checked once, by the compiler.
 */
describe("input field rules", () => {
  beforeEach(() => SchemaRegistry.clear());

  const inputFields = (name: string): Record<string, Record<string, unknown>> => {
    const declared = SchemaRegistry.getSchema().input_types!.find((t) => t.name === name)!;
    return Object.fromEntries(
      declared.fields.map((f) => [f.name, f as unknown as Record<string, unknown>])
    );
  };

  it("exports each rule in the compiled spelling", () => {
    input("CreateContactInput", [
      { name: "email", type: "String", nullable: false, rules: [rule.email()] },
      { name: "phone", type: "String", nullable: false, rules: [rule.phone()] },
      {
        name: "code",
        type: "String",
        nullable: false,
        rules: [rule.pattern("[a-z]+", { message: "lower" })],
      },
      {
        name: "name",
        type: "String",
        nullable: false,
        rules: [rule.length({ min: 1, max: 255 })],
      },
      { name: "age", type: "Int", nullable: false, rules: [rule.range({ min: 0 })] },
      {
        name: "tier",
        type: "String",
        nullable: false,
        rules: [rule.oneOfValues(["gold", "silver"])],
      },
      { name: "card", type: "String", nullable: false, rules: [rule.luhn()] },
      { name: "iban", type: "String", nullable: false, rules: [rule.mod97()] },
      {
        name: "handle",
        type: "String",
        nullable: false,
        rules: [rule.allOf(rule.length({ max: 8 }), rule.pattern("[a-z]+"))],
      },
      {
        name: "reach",
        type: "String",
        nullable: false,
        rules: [rule.anyOf(rule.email(), rule.phone())],
      },
      { name: "plain", type: "String", nullable: false },
    ]);

    const fields = inputFields("CreateContactInput");
    const expected: Record<string, unknown> = {
      email: [{ type: "email" }],
      phone: [{ type: "phone" }],
      code: [{ type: "pattern", value: { pattern: "[a-z]+", message: "lower" } }],
      name: [{ type: "length", value: { min: 1, max: 255 } }],
      age: [{ type: "range", value: { min: 0, max: null } }],
      tier: [{ type: "enum", value: { values: ["gold", "silver"] } }],
      card: [{ type: "checksum", value: { algorithm: "luhn" } }],
      iban: [{ type: "checksum", value: { algorithm: "mod97" } }],
      handle: [
        {
          type: "all",
          value: [
            { type: "length", value: { min: null, max: 8 } },
            { type: "pattern", value: { pattern: "[a-z]+", message: null } },
          ],
        },
      ],
      reach: [{ type: "any", value: [{ type: "email" }, { type: "phone" }] }],
    };
    for (const [name, rules] of Object.entries(expected)) {
      expect([name, fields[name]?.validation_rules]).toEqual([name, rules]);
      expect(fields[name]).not.toHaveProperty("rules");
    }
    expect(fields.plain).not.toHaveProperty("validation_rules");
  });

  it("keeps the declared order", () => {
    input("SignupInput", [
      {
        name: "email",
        type: "String",
        nullable: false,
        rules: [rule.length({ max: 3 }), rule.email()],
      },
    ]);
    const kinds = (
      inputFields("SignupInput").email?.validation_rules as Array<{ type: string }>
    ).map((r) => r.type);
    expect(kinds).toEqual(["length", "email"]);
  });

  it("refuses rules on an output type's field, naming it", () => {
    expect(() =>
      registerTypeFields(
        "Contact",
        [
          { name: "id", type: "ID", nullable: false },
          { name: "email", type: "String", nullable: false, rules: [rule.email()] },
        ],
        undefined,
        { sqlSource: "v_contact" }
      )
    ).toThrow(/Contact\.email.*rules.*input.*#3339/);
  });

  it("refuses rules on an interface's field, naming it", () => {
    expect(() =>
      SchemaRegistry.registerInterface("Named", [
        { name: "email", type: "String", nullable: false, rules: [rule.email()] },
      ])
    ).toThrow(/Named\.email.*rules.*input.*#3339/);
  });

  it("refuses a rule the rule builders did not make", () => {
    expect(() =>
      input("I", [
        {
          name: "email",
          type: "String",
          nullable: false,
          rules: [{ type: "email" } as unknown as ReturnType<typeof rule.email>],
        },
      ])
    ).toThrow(/rule\./);
  });

  it("refuses an empty composite, and a length or range with no bound", () => {
    expect(() => rule.allOf()).toThrow(/at least one rule/);
    expect(() => rule.anyOf()).toThrow(/at least one rule/);
    expect(() => rule.length({})).toThrow(/min or max/);
    expect(() => rule.range({})).toThrow(/min or max/);
  });
});
