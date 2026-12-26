// A request's admitted principal does not become a declared job identity, the one kind
// that is rescoped per message: no `From` or `Into` conversion turns one into the other.
use fraiseql_core::security::{AdmittedCaller, DeclaredCaller};

fn by_into(caller: AdmittedCaller) -> DeclaredCaller {
    caller.into()
}

fn main() {}
