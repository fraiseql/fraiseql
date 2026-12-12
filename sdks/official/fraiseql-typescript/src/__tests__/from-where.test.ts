import { SchemaRegistry } from "../registry";

/**
 * A parameter of the function a query reads, filled from the request's `where`:
 * emitted as `"from_where": "<field>.<op>"` on the argument.
 */
describe("from_where authoring", () => {
  beforeEach(() => {
    SchemaRegistry.clear();
  });

  const eventsArgs = () => [
    { name: "grain", type: "String", nullable: true },
    { name: "dateFrom", type: "Date", nullable: true, from_where: "date.gte" },
    { name: "dateTo", type: "Date", nullable: true, from_where: "date.lte" },
  ];

  it("emits the operand on the argument, in declaration order", () => {
    SchemaRegistry.registerQuery("events", "Event", true, false, eventsArgs(), undefined, {
      sqlSource: "fn_events",
      sql_source_kind: "function",
    });
    const events = SchemaRegistry.getSchema().queries.find((q) => q.name === "events")!;
    expect(events.arguments.map((a) => [a.name, a.from_where])).toEqual([
      ["grain", undefined],
      ["dateFrom", "date.gte"],
      ["dateTo", "date.lte"],
    ]);
  });

  it.each(["date", "date.between", ".gte", "date.in", ""])(
    "refuses the malformed operand %p where it is written",
    (operand) => {
      expect(() =>
        SchemaRegistry.registerQuery(
          "events",
          "Event",
          true,
          false,
          [{ name: "dateFrom", type: "Date", nullable: true, from_where: operand }],
          undefined,
          { sqlSource: "fn_events" }
        )
      ).toThrow("'<field>.<op>'");
    }
  );

  it("refuses it on a mutation's argument", () => {
    expect(() =>
      SchemaRegistry.registerMutation(
        "createEvent",
        "Event",
        false,
        false,
        [{ name: "date", type: "Date", nullable: false, from_where: "date.eq" }],
        undefined,
        { sqlSource: "fn_create_event", operation: "create" }
      )
    ).toThrow("only a query's arguments take it");
  });
});
