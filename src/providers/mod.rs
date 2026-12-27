mod adapters;
mod demo;
mod imap;
pub(crate) mod threads;

#[allow(unused_imports)]
pub use adapters::GraphProvider;
pub use demo::DemoProvider;
pub use imap::{AccountConfig, IdleWatchResult, ImapSmtpProvider};

use serde::{Deserialize, Serialize};

#[derive(Clone)]
pub struct InboxNotice {
    pub id: String,
    pub sender: String,
    pub sender_email: String,
    pub subject: String,
    pub received_at: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct MailThread {
    pub id: String,
    pub folder: String,
    pub sender: String,
    pub sender_email: String,
    pub initials: String,
    pub color: String,
    pub subject: String,
    pub preview: String,
    pub body_html: String,
    pub received_at: String,
    pub time_label: String,
    pub unread: bool,
    pub attachment: bool,
    pub attachments: Vec<String>,
    pub flagged: bool,
    pub focused: bool,
    pub message_count: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub conversation_count: Option<usize>,
    pub categories: Vec<MailCategory>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MailCategory {
    pub id: String,
    pub name: String,
    pub color: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MailAttachment {
    pub id: String,
    pub filename: String,
    pub mime_type: String,
    pub size_bytes: u64,
    pub inline: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MailMessage {
    pub id: String,
    pub sender: String,
    pub sender_email: String,
    pub to: String,
    pub cc: String,
    pub initials: String,
    pub color: String,
    pub received_at: String,
    pub body_html: String,
    pub unread: bool,
    pub attachments: Vec<MailAttachment>,
    pub read_receipt_requested: bool,
    pub read_receipt_sent: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MailConversation {
    pub thread: MailThread,
    pub messages: Vec<MailMessage>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct MailQuickFilters {
    pub unread: bool,
    pub flagged: bool,
    pub has_attachments: bool,
    pub today: bool,
    pub category_id: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CalendarEvent {
    pub id: String,
    pub title: String,
    pub starts_at: String,
    pub ends_at: String,
    pub location: String,
    pub color: String,
    pub description: String,
    pub organizer: String,
    pub attendees: Vec<String>,
    pub rsvp_status: String,
    pub recurrence_rule: String,
    pub reminder_minutes: Option<i64>,
    #[serde(default)]
    pub all_day: bool,
}

#[derive(Default, Serialize)]
pub struct BulkDeleteResult {
    pub queued: Vec<String>,
    pub succeeded: Vec<String>,
    pub failed: Vec<(String, String)>,
}

pub trait MailProvider: Send + Sync {
    #[allow(clippy::too_many_arguments)]
    fn send_with_cc(
        &self,
        draft_id: Option<&str>,
        reply_to_id: Option<&str>,
        to: &str,
        cc: &str,
        subject: &str,
        body: &str,
        files: &[crate::compose::OutgoingFile],
    ) -> Result<(), String> {
        if !cc.trim().is_empty() {
            return Err("Ten dostawca nie obsługuje kopii wiadomości.".into());
        }
        self.send_with_files(draft_id, reply_to_id, to, subject, body, files)
    }

    fn send_with_files(
        &self,
        draft_id: Option<&str>,
        reply_to_id: Option<&str>,
        to: &str,
        subject: &str,
        body: &str,
        files: &[crate::compose::OutgoingFile],
    ) -> Result<(), String> {
        if !files.is_empty() {
            return Err("Dostawca nie obsługuje wysyłania załączników.".into());
        }
        self.send_reply(draft_id, reply_to_id, to, subject, body)
    }

    fn record_sent_files(
        &self,
        _id: &str,
        _files: &[crate::compose::OutgoingFile],
    ) -> Result<(), String> {
        Ok(())
    }

    fn attachment_data(&self, _thread_id: &str, _attachment_id: &str) -> Result<Vec<u8>, String> {
        Err("Ten dostawca nie udostępnia zawartości załączników.".into())
    }

    fn list_threads(
        &self,
        folder: &str,
        query: &str,
        focused: Option<bool>,
        filters: &MailQuickFilters,
    ) -> Result<Vec<MailThread>, String>;
    fn get_thread(&self, id: &str) -> Result<Option<MailConversation>, String>;
    fn list_categories(&self) -> Result<Vec<MailCategory>, String>;
    fn toggle_category(&self, thread_id: &str, category_id: &str) -> Result<bool, String>;
    fn mark_read_receipt_sent(&self, message_id: &str) -> Result<(), String>;
    fn set_unread(&self, id: &str, unread: bool) -> Result<(), String>;
    fn delete_batch(
        &self,
        ids: &[String],
        permanent: bool,
        progress: &mut dyn FnMut(usize, usize),
    ) -> BulkDeleteResult {
        let mut result = BulkDeleteResult::default();
        for (index, id) in ids.iter().enumerate() {
            let operation = if permanent {
                match self.get_thread(id) {
                    Ok(Some(conversation)) if conversation.thread.folder == "deleted" => {
                        self.delete_permanently(id)
                    }
                    Ok(_) => Err("Konwersacja nie znajduje się w Koszu.".into()),
                    Err(error) => Err(error),
                }
            } else {
                self.move_thread(id, "deleted")
            };
            match operation {
                Ok(()) => result.succeeded.push(id.clone()),
                Err(error) => result.failed.push((id.clone(), error)),
            }
            progress(index + 1, ids.len());
        }
        result
    }

    fn move_thread(&self, id: &str, folder: &str) -> Result<(), String>;
    fn delete_permanently(&self, id: &str) -> Result<(), String>;
    fn toggle_flag(&self, id: &str) -> Result<bool, String>;
    fn send_demo_message(
        &self,
        draft_id: Option<&str>,
        to: &str,
        subject: &str,
        body: &str,
    ) -> Result<(), String>;
    fn send_reply(
        &self,
        draft_id: Option<&str>,
        _reply_to_id: Option<&str>,
        to: &str,
        subject: &str,
        body: &str,
    ) -> Result<(), String> {
        self.send_demo_message(draft_id, to, subject, body)
    }
    fn save_draft(
        &self,
        id: Option<&str>,
        to: &str,
        subject: &str,
        body: &str,
    ) -> Result<String, String>;
    fn save_reply_draft(
        &self,
        id: Option<&str>,
        _reply_to_id: Option<&str>,
        to: &str,
        subject: &str,
        body: &str,
    ) -> Result<String, String> {
        self.save_draft(id, to, subject, body)
    }
    fn draft_reply_to(&self, _id: &str) -> Result<Option<String>, String> {
        Ok(None)
    }
    fn delete_draft(&self, id: &str) -> Result<(), String>;
    fn unread_count(&self, folder: &str) -> Result<usize, String>;
    fn unread_counts(&self, folders: &[&str]) -> Result<Vec<usize>, String> {
        folders
            .iter()
            .map(|folder| self.unread_count(folder))
            .collect()
    }
}

pub trait CalendarProvider: Send + Sync {
    fn list_events(&self, start: &str, days: i64) -> Result<Vec<CalendarEvent>, String>;
    #[allow(clippy::too_many_arguments)]
    fn create_event(
        &self,
        title: &str,
        starts_at: &str,
        ends_at: &str,
        location: &str,
        description: &str,
        recurrence_rule: &str,
        reminder_minutes: Option<i64>,
        all_day: bool,
    ) -> Result<(), String>;
    fn respond_to_invite(&self, event_id: &str, status: &str) -> Result<(), String>;
}
