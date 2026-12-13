import { FraiseFunction } from "../src/functions";
import { SchemaRegistry } from "../src/registry";

/** Register a function the way the decorator does on a member named `place`. */
function declare(config: Parameters<typeof FraiseFunction>[0]): void {
  FraiseFunction(config)({}, "place");
}

/** `env` on a function, and a mutation a `request:mutation` function answers. */
describe("function env", () => {
  beforeEach(() => SchemaRegistry.clear());

  it("carries the variables a function declares", () => {
    declare({ trigger: "cron:0 3 * * *", env: ["STRIPE_KEY", "REGION"] });
    expect(SchemaRegistry.getSchema().functions?.[0]?.env).toEqual(["STRIPE_KEY", "REGION"]);
  });

  it("writes no key for a function without env", () => {
    declare({ trigger: "cron:0 3 * * *" });
    expect(SchemaRegistry.getSchema().functions?.[0]).not.toHaveProperty("env");
  });

  it("refuses a bare string rather than reading its letters", () => {
    expect(() =>
      declare({ trigger: "cron:0 3 * * *", env: "STRIPE_KEY" as unknown as string[] })
    ).toThrow(/place.*env must be a list of environment variable names/);
  });

  it("binds a mutation to a request:mutation function", () => {
    declare({ trigger: "request:mutation", env: ["TAX_REGION"] });
    SchemaRegistry.registerMutation(
      "placeOrder",
      "Order",
      false,
      false,
      [{ name: "label", type: "String", nullable: false }],
      undefined,
      { function: "place" }
    );
    const schema = SchemaRegistry.getSchema();
    expect(schema.functions).toEqual([
      { name: "place", trigger: "request:mutation", runtime: "Deno", env: ["TAX_REGION"] },
    ]);
    const mutation = schema.mutations.find((m) => m.name === "placeOrder");
    expect(mutation).toMatchObject({ function: "place" });
    expect(mutation).not.toHaveProperty("sql_source");
  });
});
