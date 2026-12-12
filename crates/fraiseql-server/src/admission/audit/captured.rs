//! The records this thread wrote, for a unit test: each test runs on its own thread, and
//! the process-wide logger is set once, by whichever test logs first.

use std::cell::RefCell;

use fraiseql_auth::audit::logger::AuditEntry;

thread_local! {
    static ENTRIES: RefCell<Vec<AuditEntry>> = const { RefCell::new(Vec::new()) };
}

pub(super) fn push(entry: &AuditEntry) {
    ENTRIES.with(|entries| entries.borrow_mut().push(entry.clone()));
}

/// The records written on this thread since the last call, whole.
pub fn take_entries() -> Vec<AuditEntry> {
    ENTRIES.with(|entries| entries.borrow_mut().drain(..).collect())
}

/// The contexts of the records written on this thread since the last call.
pub fn take_contexts() -> Vec<String> {
    ENTRIES
        .with(|entries| entries.borrow_mut().drain(..).filter_map(|entry| entry.context).collect())
}

/// The records written on this thread since the last call, as `event@step/secret`.
pub fn take() -> Vec<String> {
    ENTRIES.with(|entries| {
        entries
            .borrow_mut()
            .drain(..)
            .map(|entry| {
                format!(
                    "{}@{}/{}",
                    entry.event_type.as_str(),
                    entry.operation,
                    entry.secret_type.as_str()
                )
            })
            .collect()
    })
}

/// The one record written on this thread since the last call, which must refuse a request
/// for its tenant at `step`; its context, which names the tenant.
pub fn take_the_tenant_refusal(step: &str) -> String {
    let entries = take_entries();
    assert_eq!(entries.len(), 1, "one record: {entries:?}");
    let entry = &entries[0];
    assert_eq!(entry.event_type.as_str(), "admission_refused", "{entry:?}");
    assert_eq!(entry.operation, step, "{entry:?}");
    entry.context.clone().unwrap_or_default()
}
