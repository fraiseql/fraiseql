// A transport that skipped admission holds a bare `SecurityContext`. The executor does not
// take one.
use fraiseql_core::{runtime::Executor, security::SecurityContext};

async fn serve(executor: &Executor, context: &SecurityContext) {
    let _ = executor.execute_with_security("{ a }", None, context).await;
}

fn main() {}
