// A request's admitted principal does not become a declared job identity, the one kind
// that is rescoped per message.
use fraiseql_core::security::{AdmittedCaller, DeclaredCaller};

fn by_from(caller: AdmittedCaller) -> DeclaredCaller {
    DeclaredCaller::from(caller)
}

fn by_into(caller: AdmittedCaller) -> DeclaredCaller {
    caller.into()
}

fn main() {}
