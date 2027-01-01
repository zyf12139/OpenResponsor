pub mod error;
pub mod model;
pub mod model_catalog;

pub use error::{classify_http_status, ErrorClass};
pub use model::*;
pub use model_catalog::*;

use chrono::{DateTime, Utc};
use uuid::Uuid;

pub fn now() -> DateTime<Utc> {
    Utc::now()
}

pub fn new_id() -> String {
    Uuid::now_v7().to_string()
}
