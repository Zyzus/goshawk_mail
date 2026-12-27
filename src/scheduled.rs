//! Trwała kolejka zaplanowanych wiadomości w szyfrowanym magazynie.

use crate::accounts::Accounts;
use crate::compose::ComposeStore;
use rusqlite::{params, OptionalExtension, TransactionBehavior};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ScheduledMessage {
    pub id: String,
    pub account_id: String,
    pub draft_id: String,
    pub subject: String,
    pub recipients: String,
    pub send_at: i64,
    pub status: String,
    pub error: Option<String>,
}

struct Job {
    message: ScheduledMessage,
    reply_to_id: Option<String>,
    cc: String,
    body: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ScheduleRequest {
    pub account_id: String,
    pub draft_id: String,
    pub reply_to_id: Option<String>,
    pub recipients: String,
    pub cc: String,
    pub subject: String,
    pub body: String,
    pub send_at: i64,
}

pub struct ScheduledService {
    path: PathBuf,
    accounts: Arc<Accounts>,
    compose: Arc<ComposeStore>,
    stopped: AtomicBool,
    busy: AtomicBool,
}

struct BusyGuard<'a>(&'a AtomicBool);

impl Drop for BusyGuard<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

impl ScheduledService {
    pub fn new(
        path: PathBuf,
        accounts: Arc<Accounts>,
        compose: Arc<ComposeStore>,
    ) -> Result<Self, String> {
        let connection = crate::storage::open(&path)?;
        connection
            .execute_batch(
                "CREATE TABLE IF NOT EXISTS scheduled_messages (
                    id TEXT PRIMARY KEY,
                    account_id TEXT NOT NULL,
                    draft_id TEXT NOT NULL UNIQUE,
                    reply_to_id TEXT,
                    recipients TEXT NOT NULL,
                    cc TEXT NOT NULL,
                    subject TEXT NOT NULL,
                    body TEXT NOT NULL,
                    send_at INTEGER NOT NULL,
                    status TEXT NOT NULL,
                    error TEXT
                );
                UPDATE scheduled_messages SET status='review',
                    error='Przerwano wysyłkę. Sprawdź folder Wysłane przed ponowieniem.'
                    WHERE status='sending';",
            )
            .map_err(|error| error.to_string())?;
        Ok(Self {
            path,
            accounts,
            compose,
            stopped: AtomicBool::new(false),
            busy: AtomicBool::new(false),
        })
    }

    pub fn schedule(&self, job: ScheduleRequest) -> Result<(), String> {
        self.accounts.account(&job.account_id)?;
        if job.send_at <= chrono::Utc::now().timestamp() {
            return Err("Wybierz przyszłą datę i godzinę.".into());
        }
        crate::recipients::recipients(&job.recipients, &job.cc)?;
        let connection = crate::storage::open(&self.path)?;
        let changed = connection
            .execute(
                "INSERT INTO scheduled_messages
             (id,account_id,draft_id,reply_to_id,recipients,cc,subject,body,send_at,status)
             VALUES (lower(hex(randomblob(16))),?1,?2,?3,?4,?5,?6,?7,?8,'pending')
             ON CONFLICT(draft_id) DO UPDATE SET account_id=excluded.account_id,
                reply_to_id=excluded.reply_to_id, recipients=excluded.recipients,
                cc=excluded.cc,subject=excluded.subject,body=excluded.body,
                send_at=excluded.send_at,error=NULL
                WHERE scheduled_messages.status='pending'",
                params![
                    job.account_id,
                    job.draft_id,
                    job.reply_to_id,
                    job.recipients,
                    job.cc,
                    job.subject,
                    job.body,
                    job.send_at
                ],
            )
            .map_err(|error| error.to_string())?;
        if changed == 0 {
            return Err("Ten szkic ma już wysyłkę wymagającą sprawdzenia.".into());
        }
        Ok(())
    }

    pub fn list(&self) -> Result<Vec<ScheduledMessage>, String> {
        let connection = crate::storage::open(&self.path)?;
        let mut statement = connection
            .prepare(
                "SELECT id,account_id,draft_id,subject,recipients,send_at,status,error
             FROM scheduled_messages WHERE status != 'sent' ORDER BY send_at",
            )
            .map_err(|error| error.to_string())?;
        let rows = statement
            .query_map([], |row| {
                Ok(ScheduledMessage {
                    id: row.get(0)?,
                    account_id: row.get(1)?,
                    draft_id: row.get(2)?,
                    subject: row.get(3)?,
                    recipients: row.get(4)?,
                    send_at: row.get(5)?,
                    status: row.get(6)?,
                    error: row.get(7)?,
                })
            })
            .map_err(|error| error.to_string())?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(|error| error.to_string())
    }

    pub fn cancel(&self, id: &str) -> Result<(), String> {
        let changed = crate::storage::open(&self.path)?
            .execute(
                "DELETE FROM scheduled_messages WHERE id=?1 AND status IN ('pending','review')",
                [id],
            )
            .map_err(|error| error.to_string())?;
        if changed == 0 {
            return Err("Wiadomość jest wysyłana lub już została wysłana.".into());
        }
        Ok(())
    }

    pub fn cancel_draft(&self, draft_id: &str) -> Result<(), String> {
        let mut connection = crate::storage::open(&self.path)?;
        let transaction = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| error.to_string())?;
        let status: Option<String> = transaction
            .query_row(
                "SELECT status FROM scheduled_messages WHERE draft_id=?1 AND status != 'sent'",
                [draft_id],
                |row| row.get(0),
            )
            .optional()
            .map_err(|error| error.to_string())?;
        if status.as_deref() == Some("sending") {
            return Err("Trwa wysyłanie tego szkicu.".into());
        }
        transaction
            .execute(
                "DELETE FROM scheduled_messages WHERE draft_id=?1 AND status != 'sent'",
                [draft_id],
            )
            .map_err(|error| error.to_string())?;
        transaction.commit().map_err(|error| error.to_string())
    }

    pub fn clear_account(&self, account_id: &str) -> Result<(), String> {
        let mut connection = crate::storage::open(&self.path)?;
        let transaction = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| error.to_string())?;
        let sending: bool = transaction
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM scheduled_messages
                 WHERE account_id=?1 AND status='sending')",
                [account_id],
                |row| row.get(0),
            )
            .map_err(|error| error.to_string())?;
        if sending {
            return Err("Poczekaj na zakończenie wysyłki z tego konta.".into());
        }
        transaction
            .execute(
                "DELETE FROM scheduled_messages WHERE account_id=?1",
                [account_id],
            )
            .map_err(|error| error.to_string())?;
        transaction.commit().map_err(|error| error.to_string())
    }

    fn process_one(&self) -> Result<(), String> {
        let mut connection = crate::storage::open(&self.path)?;
        let transaction = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| error.to_string())?;
        let job = transaction
            .query_row(
                "SELECT id,account_id,draft_id,subject,recipients,send_at,status,error,
                    reply_to_id,cc,body FROM scheduled_messages
             WHERE status='pending' AND send_at<=?1 ORDER BY send_at LIMIT 1",
                [chrono::Utc::now().timestamp()],
                |row| {
                    Ok(Job {
                        message: ScheduledMessage {
                            id: row.get(0)?,
                            account_id: row.get(1)?,
                            draft_id: row.get(2)?,
                            subject: row.get(3)?,
                            recipients: row.get(4)?,
                            send_at: row.get(5)?,
                            status: row.get(6)?,
                            error: row.get(7)?,
                        },
                        reply_to_id: row.get(8)?,
                        cc: row.get(9)?,
                        body: row.get(10)?,
                    })
                },
            )
            .optional()
            .map_err(|error| error.to_string())?;
        let Some(job) = job else {
            return Ok(());
        };
        transaction
            .execute(
                "UPDATE scheduled_messages SET status='sending' WHERE id=?1",
                [&job.message.id],
            )
            .map_err(|error| error.to_string())?;
        transaction.commit().map_err(|error| error.to_string())?;

        let result = (|| {
            let provider = self
                .accounts
                .mail_for_sender(Some(&job.message.account_id))?;
            let ids = self
                .compose
                .for_draft(&job.message.draft_id)?
                .into_iter()
                .map(|file| file.id)
                .collect::<Vec<_>>();
            let files = self.compose.files(&ids)?;
            provider.send_with_cc(
                Some(&job.message.draft_id),
                job.reply_to_id.as_deref(),
                &job.message.recipients,
                &job.cc,
                &job.message.subject,
                &job.body,
                &files,
            )?;
            // Po wysłaniu błędy zapisu kopii nie mogą wywołać ponownej wysyłki.
            if let Err(error) = provider.record_sent_files(&job.message.draft_id, &files) {
                eprintln!("Nie zapisano metadanych wysłanych plików: {error}");
            }
            Ok::<_, String>(())
        })();
        let (status, error) = match result {
            Ok(()) => ("sent", None),
            Err(error) => ("review", Some(error)),
        };
        if status == "sent" {
            connection
                .execute(
                    "DELETE FROM scheduled_messages WHERE id=?1",
                    [&job.message.id],
                )
                .map_err(|error| error.to_string())?;
        } else {
            connection
                .execute(
                    "UPDATE scheduled_messages SET status=?1,error=?2 WHERE id=?3",
                    params![status, error, job.message.id],
                )
                .map_err(|error| error.to_string())?;
        }
        let subject = crate::sync::notification_text(&job.message.subject, 140);
        let _ = notify_rust::Notification::new()
            .summary(if status == "sent" {
                "Goshawk — wiadomość wysłana"
            } else {
                "Goshawk — zaplanowana wiadomość wymaga sprawdzenia"
            })
            .body(&crate::sync::escape_notification_markup(&subject))
            .show();
        Ok(())
    }

    pub fn start(self: Arc<Self>, runtime: tokio::runtime::Handle) {
        let executor = runtime.clone();
        runtime.spawn(async move {
            loop {
                if self.stopped.load(Ordering::Acquire) {
                    break;
                }
                self.busy.store(true, Ordering::Release);
                if self.stopped.load(Ordering::Acquire) {
                    self.busy.store(false, Ordering::Release);
                    break;
                }
                let service = self.clone();
                let _ = executor
                    .spawn_blocking(move || {
                        let _guard = BusyGuard(&service.busy);
                        if let Err(error) = service.process_one() {
                            eprintln!("Kolejka wysyłki: {error}");
                        }
                    })
                    .await;
                tokio::time::sleep(Duration::from_secs(5)).await;
            }
        });
    }

    pub fn stop(&self) {
        self.stopped.store(true, Ordering::Release);
    }

    pub fn is_busy(&self) -> bool {
        self.busy.load(Ordering::Acquire)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::providers::{AccountConfig, DemoProvider};

    #[test]
    fn schedules_cancels_and_recovers_interrupted_jobs() {
        let directory = std::env::temp_dir().join(format!(
            "goshawk-scheduled-test-{}-{}",
            std::process::id(),
            chrono::Utc::now().timestamp_nanos_opt().unwrap_or_default()
        ));
        std::fs::create_dir_all(&directory).unwrap();
        let demo_path = directory.join("demo.sqlite3");
        crate::db::initialize(&demo_path).unwrap();
        let accounts =
            Arc::new(Accounts::load(&directory, Arc::new(DemoProvider::new(demo_path))).unwrap());
        accounts
            .add(AccountConfig {
                id: "test".into(),
                email: "test@example.org".into(),
                imap_host: "imap.example.org".into(),
                imap_port: 993,
                smtp_host: "smtp.example.org".into(),
                smtp_port: 465,
                smtp_starttls: false,
                google_oauth: false,
            })
            .unwrap();
        let path = directory.join("compose.sqlite3");
        let compose = Arc::new(ComposeStore::new(path.clone()).unwrap());
        let service =
            ScheduledService::new(path.clone(), accounts.clone(), compose.clone()).unwrap();
        let request = || ScheduleRequest {
            account_id: "test".into(),
            draft_id: "draft-test".into(),
            reply_to_id: None,
            recipients: "recipient@example.org".into(),
            cc: String::new(),
            subject: "Test".into(),
            body: "Treść".into(),
            send_at: chrono::Utc::now().timestamp() + 3600,
        };
        service.schedule(request()).unwrap();
        let messages = service.list().unwrap();
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].status, "pending");
        service.cancel(&messages[0].id).unwrap();
        assert!(service.list().unwrap().is_empty());
        service.schedule(request()).unwrap();
        let mut second_account = accounts.account("test").unwrap();
        second_account.id = "second".into();
        second_account.email = "second@example.org".into();
        accounts.add(second_account).unwrap();
        let mut updated = request();
        updated.account_id = "second".into();
        updated.reply_to_id = Some("message-2".into());
        service.schedule(updated).unwrap();
        assert_eq!(service.list().unwrap()[0].account_id, "second");
        let reply: String = crate::storage::open(&path)
            .unwrap()
            .query_row("SELECT reply_to_id FROM scheduled_messages", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(reply, "message-2");
        crate::storage::open(&path)
            .unwrap()
            .execute("UPDATE scheduled_messages SET status='sending'", [])
            .unwrap();
        drop(service);
        let reopened = ScheduledService::new(path, accounts, compose).unwrap();
        assert_eq!(reopened.list().unwrap()[0].status, "review");
        drop(reopened);
        std::fs::remove_dir_all(directory).unwrap();
    }
}
