// A request's admitted principal is not moved to another tenant: it has no rescoping
// method, and a context rescoped by hand is not admitted.
use fraiseql_core::security::AdmittedCaller;

fn by_method(caller: &AdmittedCaller) -> AdmittedCaller {
    caller.for_message(Some("other"))
}

fn by_hand(caller: &AdmittedCaller) -> AdmittedCaller {
    caller.context().clone().with_tenant("other")
}

fn main() {}
