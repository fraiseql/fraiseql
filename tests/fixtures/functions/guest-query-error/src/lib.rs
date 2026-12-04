//! A guest that fails three ways, chosen by its event's `data.mode`:
//!
//! - `propagate`: run a query and return its error as the guest's own;
//! - `fabricate`: return `data.text` as its error, having run no query;
//! - `swallow`: run a query, drop its error, and fail with an unrelated one.

wit_bindgen::generate!({
    path: "wit/fraiseql-host.wit",
    world: "fraiseql-function",
});

struct GuestQueryError;

impl Guest for GuestQueryError {
    fn handle(event_json: String) -> Result<String, String> {
        use fraiseql::host::io;

        let event: serde_json::Value = serde_json::from_str(&event_json).map_err(|e| e.to_string())?;
        let data = &event["data"];
        match data["mode"].as_str() {
            Some("propagate") => io::query("{ users { id } }", "{}").map(|_| "{}".to_string()),
            Some("fabricate") => Err(data["text"].as_str().unwrap_or_default().to_string()),
            Some("swallow") => {
                let _ = io::query("{ users { id } }", "{}");
                Err("the guest failed on its own".to_string())
            },
            _ => Err("unknown mode".to_string()),
        }
    }
}

export!(GuestQueryError);
