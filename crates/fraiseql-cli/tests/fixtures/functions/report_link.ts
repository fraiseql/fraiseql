// Test fixture for `fraiseql functions invoke`.
//
// An `after:mutation:Order:update` function that mints a download link for the
// order's report and returns it: the harness records the call and answers with a
// placeholder link.
export default async (event: { event_kind: string; old: unknown; new: { id: string } }) => {
  const url = await Deno.core.ops.fraiseql_storage_download_url(
    "reports",
    `orders/${event.new.id}.pdf`,
    300,
    { tenant: "acme", filename: "report.pdf" },
  );
  return { url };
};
