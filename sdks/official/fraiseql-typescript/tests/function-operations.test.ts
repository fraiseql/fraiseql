import { FraiseFunction } from "../src/functions";
import { SchemaRegistry } from "../src/registry";

/** Register a function the way the decorator does on a member named `nightly_invoices`. */
function declare(config: Parameters<typeof FraiseFunction>[0]): void {
  FraiseFunction(config)({}, "nightly_invoices");
}

/** `operations` on a function: the root queries and mutations it calls, by name. */
describe("function operations", () => {
  beforeEach(() => SchemaRegistry.clear());

  it("carries the operations a function declares", () => {
    declare({ trigger: "cron:0 3 * * *", operations: ["invoicesDue", "enqueueDueInvoices"] });
    expect(SchemaRegistry.getSchema().functions?.[0]).toMatchObject({
      operations: ["invoicesDue", "enqueueDueInvoices"],
    });
  });

  it("writes an empty list, because it means no operation", () => {
    declare({ trigger: "cron:0 3 * * *", operations: [] });
    expect(SchemaRegistry.getSchema().functions?.[0]?.operations).toEqual([]);
  });

  it("writes no key for a function without operations", () => {
    declare({ trigger: "cron:0 3 * * *" });
    expect(SchemaRegistry.getSchema().functions?.[0]).not.toHaveProperty("operations");
  });

  it("refuses a bare string rather than reading its letters", () => {
    expect(() =>
      declare({ trigger: "cron:0 3 * * *", operations: "invoicesDue" as unknown as string[] })
    ).toThrow(/nightly_invoices.*operations must be a list of operation names/);
  });

  it("refuses a name that is not a string", () => {
    expect(() =>
      declare({ trigger: "cron:0 3 * * *", operations: ["invoicesDue", 3] as unknown as string[] })
    ).toThrow(/nightly_invoices.*operations must be a list of operation names/);
  });
});
