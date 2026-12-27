use serde::{Deserialize, Serialize};

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OpenMessage {
    pub account_id: String,
    pub thread_id: String,
}

pub fn take() -> Option<OpenMessage> {
    None
}
