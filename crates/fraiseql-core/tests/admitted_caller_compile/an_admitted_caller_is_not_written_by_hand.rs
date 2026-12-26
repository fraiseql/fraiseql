// The principal admission produced cannot be written out of its field.
use fraiseql_core::security::{AdmittedCaller, SecurityContext};

fn admit(context: SecurityContext) -> AdmittedCaller {
    AdmittedCaller(context)
}

fn main() {}
