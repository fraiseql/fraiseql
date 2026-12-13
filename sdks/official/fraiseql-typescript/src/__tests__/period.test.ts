import { SchemaRegistry } from "../registry";
import { registerTypeFields } from "../decorators";

/**
 * A type's periods: the compiler adds each period's flags and the server computes them
 * when a row is read, against today in the row's time zone.
 */
describe("period authoring", () => {
  beforeEach(() => {
    SchemaRegistry.clear();
  });

  const fields = [
    { name: "id", type: "ID", nullable: false },
    { name: "startDate", type: "Date", nullable: false },
    { name: "endDate", type: "Date", nullable: true },
    { name: "timeZone", type: "String", nullable: true },
    { name: "cancelled", type: "Boolean", nullable: true },
  ];

  const booking = (): Record<string, unknown> =>
    SchemaRegistry.getSchema().types.find((t) => t.name === "Booking") as unknown as Record<
      string,
      unknown
    >;

  it("emits a type's periods in the compiler's snake_case spelling", () => {
    registerTypeFields("Booking", fields, undefined, {
      sqlSource: "tv_booking",
      periods: [
        {
          name: "stay",
          start: "startDate",
          end: "endDate",
          zone: "timeZone",
          excludeWhen: "cancelled",
          flags: { current: "isActive", past: "hasEnded", future: "isUpcoming" },
        },
      ],
    });
    expect(booking().periods).toEqual([
      {
        name: "stay",
        start: "startDate",
        end: "endDate",
        zone: "timeZone",
        exclude_when: "cancelled",
        flags: { current: "isActive", past: "hasEnded", future: "isUpcoming" },
      },
    ]);
  });

  it("emits only the keys a period declares", () => {
    registerTypeFields("Booking", fields, undefined, {
      sqlSource: "tv_booking",
      periods: [{ name: "stay", start: "startDate" }],
    });
    expect(booking().periods).toEqual([{ name: "stay", start: "startDate" }]);
  });

  it("emits no periods key for a type that declares none", () => {
    registerTypeFields("Booking", fields, undefined, { sqlSource: "tv_booking", periods: [] });
    expect(booking()).not.toHaveProperty("periods");
  });

  it.each([
    [{ name: "", start: "startDate" }, /period name/],
    [{ name: "stay", start: "" }, /'stay' start/],
    [{ name: "stay", start: "startDate", end: 3 }, /'stay' end/],
    [{ name: "stay", start: "startDate", flags: { current: "" } }, /'stay' flags\.current/],
  ])("refuses a malformed period at the declaration: %j", (period, message) => {
    expect(() =>
      registerTypeFields("Booking", fields, undefined, {
        sqlSource: "tv_booking",
        periods: [period as never],
      })
    ).toThrow(message);
  });
});
