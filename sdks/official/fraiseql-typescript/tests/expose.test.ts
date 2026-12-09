import { SchemaRegistry } from "../src/registry";

/** `expose` on a query or a mutation: who may call it, written as the compiler reads it. */
describe("expose", () => {
  beforeEach(() => {
    SchemaRegistry.clear();
    SchemaRegistry.registerType("Due", [{ name: "id", type: "Int", nullable: false }]);
  });

  it("carries a function-only query and mutation to the schema", () => {
    SchemaRegistry.registerQuery("dueInvoices", "Due", true, false, [], undefined, {
      sqlSource: "v_due",
      expose: "functions",
    });
    SchemaRegistry.registerMutation("settleDue", "Due", false, false, [], undefined, {
      sqlSource: "fn_settle_due",
      operation: "UPDATE",
      expose: "functions",
    });
    const schema = SchemaRegistry.getSchema();
    expect(schema.queries[0]).toMatchObject({ expose: "functions" });
    expect(schema.mutations[0]).toMatchObject({ expose: "functions" });
  });

  it("writes no key for an operation without one", () => {
    SchemaRegistry.registerQuery("open", "Due", true, false, [], undefined, { sqlSource: "v_due" });
    expect(SchemaRegistry.getSchema().queries[0]).not.toHaveProperty("expose");
  });

  it.each(["query", "mutation"] as const)(
    "refuses an unknown audience on a %s, naming it",
    (kind) => {
      const config = { sqlSource: "v_due", operation: "UPDATE", expose: "internal" };
      const register = () =>
        kind === "query"
          ? SchemaRegistry.registerQuery("oddOne", "Due", false, false, [], undefined, config)
          : SchemaRegistry.registerMutation("oddOne", "Due", false, false, [], undefined, config);
      expect(register).toThrow(/oddOne.*expose.*internal/);
    }
  );
});
