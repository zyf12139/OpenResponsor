pub mod error;
pub mod model;
pub mod model_catalog;

pub use error::{classify_http_status, ErrorClass};
pub use model::*;
pub use model_catalog::*;

use chrono::{DateTime, Utc};
use uuid::Uuid;

/// The single application version comes from the workspace package metadata.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
pub const AZURE_DEFAULT_API_VERSION: &str = "2024-02-01";
pub const BUILD_PROFILE: &str = if cfg!(debug_assertions) {
    "debug"
} else {
    "release"
};
pub const BUILD_COMMIT: Option<&str> = option_env!("OPENRESPONSOR_BUILD_COMMIT");
pub const BUILD_TIMESTAMP: Option<&str> = option_env!("OPENRESPONSOR_BUILD_TIMESTAMP");

pub fn now() -> DateTime<Utc> {
    Utc::now()
}

pub fn new_id() -> String {
    Uuid::now_v7().to_string()
}

/// Keep credential health messages useful without retaining upstream response bodies.
pub fn sanitize_credential_error(message: &str) -> String {
    let trimmed = message.trim();
    if let Some(rest) = trimmed.strip_prefix("upstream HTTP ") {
        let digits = rest
            .chars()
            .take_while(|character| character.is_ascii_digit())
            .count();
        if digits > 0 {
            return format!("upstream HTTP {}", &rest[..digits]);
        }
    }
    if trimmed.starts_with("error sending request")
        || trimmed.contains("timed out")
        || trimmed.contains("deadline has elapsed")
    {
        return "upstream transport failure".to_string();
    }
    trimmed
        .chars()
        .filter(|character| !character.is_control())
        .take(300)
        .collect()
}

pub const MAX_JSON_NESTING_DEPTH: usize = 64;

pub fn json_exceeds_nesting_depth(value: &serde_json::Value, max_depth: usize) -> bool {
    let mut stack = vec![(value, 0usize)];
    while let Some((value, depth)) = stack.pop() {
        if depth > max_depth {
            return true;
        }
        match value {
            serde_json::Value::Array(items) => {
                stack.extend(items.iter().map(|item| (item, depth + 1)));
            }
            serde_json::Value::Object(items) => {
                stack.extend(items.values().map(|item| (item, depth + 1)));
            }
            _ => {}
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::{json_exceeds_nesting_depth, sanitize_credential_error, VERSION};
    use serde_json::json;

    #[test]
    fn exposes_workspace_version() {
        assert_eq!(VERSION, env!("CARGO_PKG_VERSION"));
        assert!(!VERSION.is_empty());
    }

    #[test]
    fn sanitizes_upstream_body_and_transport_details() {
        assert_eq!(
            sanitize_credential_error("upstream HTTP 429: secret response body"),
            "upstream HTTP 429"
        );
        assert_eq!(
            sanitize_credential_error("error sending request for url (https://example.test)"),
            "upstream transport failure"
        );
        assert_eq!(sanitize_credential_error("rate limited"), "rate limited");
    }

    #[test]
    fn rejects_excessive_json_nesting() {
        let mut value = json!({});
        for _ in 0..3 {
            value = json!({ "nested": value });
        }
        assert!(!json_exceeds_nesting_depth(&value, 3));
        assert!(json_exceeds_nesting_depth(&value, 2));
    }
}
