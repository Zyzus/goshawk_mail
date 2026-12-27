use super::{
    CalendarEvent, CalendarProvider, MailAttachment, MailCategory, MailConversation, MailMessage,
    MailProvider, MailQuickFilters, MailThread,
};
use chrono::{Duration, Local, NaiveDate};
use rusqlite::{params, Connection, OptionalExtension, Row};
use std::collections::HashMap;
use std::path::PathBuf;

pub struct DemoProvider {
    path: PathBuf,
}

impl DemoProvider {
    pub fn new(path: PathBuf) -> Self {
        Self { path }
    }

    pub(super) fn thread_from_connection(
        connection: &Connection,
        id: &str,
    ) -> Result<Option<MailConversation>, String> {
        let sql = format!("SELECT {THREAD_COLUMNS} FROM threads WHERE id = ?1");
        let Some(mut thread) = connection
            .query_row(&sql, [id], map_thread)
            .optional()
            .map_err(|error| error.to_string())?
        else {
            return Ok(None);
        };
        enrich_thread(connection, &mut thread)?;
        let messages = load_messages(connection, id)?;
        Ok(Some(MailConversation { thread, messages }))
    }

    pub fn set_local_cc(&self, id: &str, cc: &str) -> Result<(), String> {
        self.connect()?
            .execute(
                "UPDATE messages SET cc=?1 WHERE thread_id=?2",
                params![cc, id],
            )
            .map_err(|error| error.to_string())?;
        Ok(())
    }

    fn connect(&self) -> Result<Connection, String> {
        let connection = crate::storage::open(&self.path)?;
        connection
            .pragma_update(None, "foreign_keys", "ON")
            .map_err(|error| error.to_string())?;
        Ok(connection)
    }
}

fn map_thread(row: &Row<'_>) -> rusqlite::Result<MailThread> {
    let attachments: String = row.get(13)?;
    Ok(MailThread {
        id: row.get(0)?,
        folder: row.get(1)?,
        sender: row.get(2)?,
        sender_email: row.get(3)?,
        initials: row.get(4)?,
        color: row.get(5)?,
        subject: row.get(6)?,
        preview: row.get(7)?,
        body_html: row.get(8)?,
        received_at: row.get(9)?,
        time_label: row.get(10)?,
        unread: row.get::<_, i64>(11)? != 0,
        attachment: row.get::<_, i64>(12)? != 0,
        attachments: serde_json::from_str(&attachments).unwrap_or_default(),
        flagged: row.get::<_, i64>(14)? != 0,
        focused: row.get::<_, i64>(15)? != 0,
        message_count: 0,
        conversation_count: None,
        categories: Vec::new(),
    })
}

const THREAD_COLUMNS: &str = concat!(
    "id,folder,sender,sender_email,initials,color,subject,preview,",
    "body_html,received_at,time_label,unread,attachment,attachments,",
    "flagged,focused",
);

// Lista nie potrzebuje pełnej treści. Zachowujemy pozycje kolumn dla map_thread.
const THREAD_LIST_COLUMNS: &str = concat!(
    "id,folder,sender,sender_email,initials,color,subject,preview,",
    "'' AS body_html,received_at,time_label,unread,attachment,attachments,",
    "flagged,focused",
);

fn categories_for(connection: &Connection, thread_id: &str) -> Result<Vec<MailCategory>, String> {
    let mut statement = connection
        .prepare(concat!(
            "SELECT c.id,c.name,c.color FROM categories c
             JOIN ",
            "thread_categories tc ON tc.category_id=c.id WHERE tc.thread_id=?1 ",
            "ORDER BY c.name",
        ))
        .map_err(|error| error.to_string())?;
    let rows = statement
        .query_map([thread_id], |row| {
            Ok(MailCategory {
                id: row.get(0)?,
                name: row.get(1)?,
                color: row.get(2)?,
            })
        })
        .map_err(|error| error.to_string())?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| error.to_string());
    rows
}

fn enrich_thread(connection: &Connection, thread: &mut MailThread) -> Result<(), String> {
    thread.message_count = connection
        .query_row(
            "SELECT COUNT(*) FROM messages WHERE thread_id=?1",
            [&thread.id],
            |row| row.get::<_, i64>(0).map(|count| count as usize),
        )
        .map_err(|error| error.to_string())?;
    thread.categories = categories_for(connection, &thread.id)?;
    Ok(())
}

fn enrich_thread_list(
    connection: &Connection,
    threads: &mut [MailThread],
    folder: &str,
) -> Result<(), String> {
    if threads.is_empty() {
        return Ok(());
    }

    let positions: HashMap<_, _> = threads
        .iter()
        .enumerate()
        .map(|(index, thread)| (thread.id.clone(), index))
        .collect();
    let mut statement = connection
        .prepare(
            "SELECT tc.thread_id, c.id, c.name, c.color
             FROM thread_categories tc
             JOIN categories c ON c.id = tc.category_id
             JOIN threads t ON t.id = tc.thread_id
             WHERE (?1 = '' OR t.folder = ?1)
             ORDER BY c.name",
        )
        .map_err(|error| error.to_string())?;
    let rows = statement
        .query_map([folder], |row| {
            Ok((
                row.get::<_, String>(0)?,
                MailCategory {
                    id: row.get(1)?,
                    name: row.get(2)?,
                    color: row.get(3)?,
                },
            ))
        })
        .map_err(|error| error.to_string())?;
    for row in rows {
        let (id, category) = row.map_err(|error| error.to_string())?;
        if let Some(index) = positions.get(&id) {
            threads[*index].categories.push(category);
        }
    }
    Ok(())
}

fn load_attachments(
    connection: &Connection,
    message_id: &str,
) -> Result<Vec<MailAttachment>, String> {
    let mut statement = connection
        .prepare(concat!(
            "SELECT id,filename,mime_type,size_bytes,inline FROM attachments WHERE ",
            "message_id=?1 ORDER BY filename",
        ))
        .map_err(|error| error.to_string())?;
    let rows = statement
        .query_map([message_id], |row| {
            Ok(MailAttachment {
                id: row.get(0)?,
                filename: row.get(1)?,
                mime_type: row.get(2)?,
                size_bytes: row.get::<_, i64>(3)?.max(0) as u64,
                inline: row.get::<_, i64>(4)? != 0,
            })
        })
        .map_err(|error| error.to_string())?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| error.to_string());
    rows
}

fn load_messages(connection: &Connection, thread_id: &str) -> Result<Vec<MailMessage>, String> {
    let mut statement = connection
        .prepare(concat!(
            "SELECT id,sender,sender_email,recipient,cc,initials,color,received_at,",
            "body_html,unread,read_receipt_requested,read_receipt_sent
            ",
            " FROM messages WHERE thread_id=?1 ORDER BY received_at,id",
        ))
        .map_err(|error| error.to_string())?;
    let mut messages = statement
        .query_map([thread_id], |row| {
            Ok(MailMessage {
                id: row.get(0)?,
                sender: row.get(1)?,
                sender_email: row.get(2)?,
                to: row.get(3)?,
                cc: row.get(4)?,
                initials: row.get(5)?,
                color: row.get(6)?,
                received_at: row.get(7)?,
                body_html: row.get(8)?,
                unread: row.get::<_, i64>(9)? != 0,
                attachments: Vec::new(),
                read_receipt_requested: row.get::<_, i64>(10)? != 0,
                read_receipt_sent: row.get::<_, i64>(11)? != 0,
            })
        })
        .map_err(|error| error.to_string())?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| error.to_string())?;
    drop(statement);
    for message in &mut messages {
        message.attachments = load_attachments(connection, &message.id)?;
    }
    Ok(messages)
}

impl MailProvider for DemoProvider {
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
        let id = self.save_reply_draft(draft_id, reply_to_id, to, subject, body)?;
        self.set_local_cc(&id, cc)?;
        self.send_with_files(Some(&id), reply_to_id, to, subject, body, files)
    }

    fn send_with_files(
        &self,
        draft_id: Option<&str>,
        reply_to_id: Option<&str>,
        to: &str,
        subject: &str,
        body: &str,
        _files: &[crate::compose::OutgoingFile],
    ) -> Result<(), String> {
        self.send_reply(draft_id, reply_to_id, to, subject, body)
    }

    fn record_sent_files(
        &self,
        id: &str,
        files: &[crate::compose::OutgoingFile],
    ) -> Result<(), String> {
        let mut connection = self.connect()?;
        let transaction = connection
            .transaction()
            .map_err(|error| error.to_string())?;
        let message_id: String = transaction
            .query_row(
                "SELECT id FROM messages WHERE thread_id=?1 ORDER BY received_at DESC LIMIT 1",
                [id],
                |row| row.get(0),
            )
            .map_err(|error| error.to_string())?;
        for file in files {
            transaction
                .execute(
                    "INSERT OR REPLACE INTO attachments
                 (id,message_id,filename,mime_type,size_bytes,inline) VALUES (?1,?2,?3,?4,?5,0)",
                    params![
                        format!("outgoing-{}", file.info.id),
                        message_id,
                        file.info.filename,
                        file.info.mime_type,
                        file.info.size_bytes as i64,
                    ],
                )
                .map_err(|error| error.to_string())?;
        }
        let names = files
            .iter()
            .map(|file| &file.info.filename)
            .collect::<Vec<_>>();
        transaction
            .execute(
                "UPDATE threads SET attachment=?1, attachments=?2 WHERE id=?3",
                params![
                    !files.is_empty(),
                    serde_json::to_string(&names).map_err(|error| error.to_string())?,
                    id,
                ],
            )
            .map_err(|error| error.to_string())?;
        transaction.commit().map_err(|error| error.to_string())
    }

    fn list_threads(
        &self,
        folder: &str,
        query: &str,
        focused: Option<bool>,
        filters: &MailQuickFilters,
    ) -> Result<Vec<MailThread>, String> {
        let connection = self.connect()?;
        // Each word becomes a quoted FTS5 prefix query ("atl"* matches "Atlas"),
        // so search-as-you-type finds partial words. Quotes are stripped to keep
        // user input from changing the FTS5 query syntax.
        let fts_query = query
            .split_whitespace()
            .map(|term| term.replace('"', ""))
            .filter(|term| !term.is_empty())
            .map(|term| format!("\"{term}\"*"))
            .collect::<Vec<_>>()
            .join(" AND ");
        let focused_filter = focused.map(i64::from);
        let sql = format!(
            concat!(
                "SELECT {THREAD_COLUMNS},
                 (SELECT COUNT(*) FROM messages WHERE thread_id = threads.id)
                 FROM threads
             WHERE (?1 = '' OR ",
                "folder = ?1)
               AND (?2 = '' OR id IN (SELECT id FROM ",
                "thread_search WHERE thread_search MATCH ?2))
               AND (?3 ",
                "IS NULL OR focused = ?3)
               AND (?4 = 0 OR unread = 1)
   ",
                "            AND (?5 = 0 OR flagged = 1)
               AND (?6 = 0 OR ",
                "attachment = 1)
               AND (?7 = 0 OR substr(received_at,1,10)",
                "=date('now','localtime'))
               AND (?8 = '' OR EXISTS (
    ",
                "                SELECT 1 FROM thread_categories tc WHERE tc.thread_id=",
                "threads.id AND tc.category_id=?8
               ))
             ORDER ",
                "BY received_at DESC",
            ),
            THREAD_COLUMNS = THREAD_LIST_COLUMNS,
        );
        let mut statement = connection
            .prepare(&sql)
            .map_err(|error| error.to_string())?;
        let rows = statement
            .query_map(
                params![
                    folder,
                    fts_query,
                    focused_filter,
                    filters.unread,
                    filters.flagged,
                    filters.has_attachments,
                    filters.today,
                    filters.category_id.as_deref().unwrap_or(""),
                ],
                |row| {
                    let mut thread = map_thread(row)?;
                    thread.message_count = row.get::<_, i64>(16)?.max(0) as usize;
                    Ok(thread)
                },
            )
            .map_err(|error| error.to_string())?;
        let mut threads = rows
            .collect::<Result<Vec<_>, _>>()
            .map_err(|error| error.to_string())?;
        drop(statement);
        enrich_thread_list(&connection, &mut threads, folder)?;
        Ok(threads)
    }

    fn get_thread(&self, id: &str) -> Result<Option<MailConversation>, String> {
        let connection = self.connect()?;
        Self::thread_from_connection(&connection, id)
    }

    fn list_categories(&self) -> Result<Vec<MailCategory>, String> {
        let connection = self.connect()?;
        let mut statement = connection
            .prepare("SELECT id,name,color FROM categories ORDER BY name")
            .map_err(|error| error.to_string())?;
        let rows = statement
            .query_map([], |row| {
                Ok(MailCategory {
                    id: row.get(0)?,
                    name: row.get(1)?,
                    color: row.get(2)?,
                })
            })
            .map_err(|error| error.to_string())?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|error| error.to_string());
        rows
    }

    fn toggle_category(&self, thread_id: &str, category_id: &str) -> Result<bool, String> {
        let connection = self.connect()?;
        let exists: bool = connection
            .query_row(
                concat!(
                    "SELECT EXISTS(SELECT 1 FROM thread_categories ",
                    "WHERE thread_id=?1 AND category_id=?2)",
                ),
                params![thread_id, category_id],
                |row| row.get(0),
            )
            .map_err(|error| error.to_string())?;
        if exists {
            connection
                .execute(
                    "DELETE FROM thread_categories WHERE thread_id=?1 AND category_id=?2",
                    params![thread_id, category_id],
                )
                .map_err(|error| error.to_string())?;
        } else {
            connection
                .execute(
                    "INSERT INTO thread_categories (thread_id,category_id) VALUES (?1,?2)",
                    params![thread_id, category_id],
                )
                .map_err(|error| error.to_string())?;
        }
        Ok(!exists)
    }

    fn mark_read_receipt_sent(&self, message_id: &str) -> Result<(), String> {
        let changed = self
            .connect()?
            .execute(
                "UPDATE messages SET read_receipt_sent=1 WHERE id=?1 AND read_receipt_requested=1",
                [message_id],
            )
            .map_err(|error| error.to_string())?;
        if changed == 0 {
            return Err("Wiadomość nie prosi o potwierdzenie odczytu".into());
        }
        Ok(())
    }

    fn set_unread(&self, id: &str, unread: bool) -> Result<(), String> {
        let connection = self.connect()?;
        connection
            .execute(
                "UPDATE threads SET unread = ?1 WHERE id = ?2",
                params![unread, id],
            )
            .map_err(|error| error.to_string())?;
        connection
            .execute(
                "UPDATE messages SET unread = ?1 WHERE thread_id = ?2",
                params![unread, id],
            )
            .map(|_| ())
            .map_err(|error| error.to_string())
    }

    fn move_thread(&self, id: &str, folder: &str) -> Result<(), String> {
        if !["inbox", "drafts", "sent", "archive", "junk", "deleted"].contains(&folder) {
            return Err("Nieznany folder poczty".into());
        }
        self.connect()?
            .execute(
                "UPDATE threads SET folder = ?1 WHERE id = ?2",
                params![folder, id],
            )
            .map(|_| ())
            .map_err(|error| error.to_string())
    }

    fn delete_permanently(&self, id: &str) -> Result<(), String> {
        let mut connection = self.connect()?;
        let transaction = connection
            .transaction()
            .map_err(|error| error.to_string())?;
        let changed = transaction
            .execute("DELETE FROM threads WHERE id=?1 AND folder='deleted'", [id])
            .map_err(|error| error.to_string())?;
        if changed == 0 {
            return Err("Wiadomość nie znajduje się w Koszu.".into());
        }
        transaction
            .execute("DELETE FROM thread_search WHERE id=?1", [id])
            .map_err(|error| error.to_string())?;
        transaction.commit().map_err(|error| error.to_string())
    }

    fn toggle_flag(&self, id: &str) -> Result<bool, String> {
        let connection = self.connect()?;
        let current: Option<bool> = connection
            .query_row("SELECT flagged FROM threads WHERE id = ?1", [id], |row| {
                row.get(0)
            })
            .optional()
            .map_err(|error| error.to_string())?;
        let next = !current.ok_or_else(|| "Nie znaleziono wiadomości".to_string())?;
        connection
            .execute(
                "UPDATE threads SET flagged = ?1 WHERE id = ?2",
                params![next, id],
            )
            .map_err(|error| error.to_string())?;
        Ok(next)
    }

    fn send_demo_message(
        &self,
        draft_id: Option<&str>,
        to: &str,
        subject: &str,
        body: &str,
    ) -> Result<(), String> {
        if let Some(id) = draft_id {
            self.save_draft(Some(id), to, subject, body)?;
            let changed = self
                .connect()?
                .execute(
                    "UPDATE threads SET folder='sent' WHERE id=?1 AND folder='drafts'",
                    [id],
                )
                .map_err(|error| error.to_string())?;
            if changed == 0 {
                return Err("Nie znaleziono szkicu".into());
            }
            Ok(())
        } else {
            self.insert_outgoing("sent", to, subject, body).map(|_| ())
        }
    }

    fn save_draft(
        &self,
        id: Option<&str>,
        to: &str,
        subject: &str,
        body: &str,
    ) -> Result<String, String> {
        match id {
            Some(id) => {
                self.update_draft(id, to, subject, body)?;
                Ok(id.to_string())
            }
            None => self.insert_outgoing("drafts", to, subject, body),
        }
    }

    fn delete_draft(&self, id: &str) -> Result<(), String> {
        let changed = self
            .connect()?
            .execute(
                "UPDATE threads SET folder='deleted' WHERE id=?1 AND folder='drafts'",
                [id],
            )
            .map_err(|error| error.to_string())?;
        if changed == 0 {
            return Err("Nie znaleziono szkicu".into());
        }
        Ok(())
    }

    fn unread_count(&self, folder: &str) -> Result<usize, String> {
        self.connect()?
            .query_row(
                "SELECT COUNT(*) FROM threads WHERE folder = ?1 AND unread = 1",
                [folder],
                |row| row.get::<_, i64>(0).map(|count| count as usize),
            )
            .map_err(|error| error.to_string())
    }

    fn unread_counts(&self, folders: &[&str]) -> Result<Vec<usize>, String> {
        let connection = self.connect()?;
        let mut statement = connection
            .prepare("SELECT folder, COUNT(*) FROM threads WHERE unread = 1 GROUP BY folder")
            .map_err(|error| error.to_string())?;
        let rows = statement
            .query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)? as usize))
            })
            .map_err(|error| error.to_string())?;
        let counts = rows
            .collect::<Result<HashMap<_, _>, _>>()
            .map_err(|error| error.to_string())?;
        Ok(folders
            .iter()
            .map(|folder| counts.get(*folder).copied().unwrap_or_default())
            .collect())
    }
}

impl DemoProvider {
    fn update_draft(&self, id: &str, to: &str, subject: &str, body: &str) -> Result<(), String> {
        let mut connection = self.connect()?;
        let transaction = connection
            .transaction()
            .map_err(|error| error.to_string())?;
        let subject = if subject.trim().is_empty() {
            "(bez tematu)"
        } else {
            subject
        };
        let preview: String = body.chars().take(120).collect();
        let recipient_preview = if to.trim().is_empty() {
            preview.clone()
        } else {
            format!("Do: {to} · {preview}")
        };
        let body_html = format!("<p>{}</p>", escape_html(body).replace('\n', "<br>"));
        let changed = transaction
            .execute(
                "UPDATE threads SET subject=?1, preview=?2, body_html=?3
             WHERE id=?4 AND folder='drafts'",
                params![subject, recipient_preview, body_html, id],
            )
            .map_err(|error| error.to_string())?;
        if changed == 0 {
            return Err("Nie znaleziono szkicu".into());
        }
        transaction
            .execute(
                "UPDATE messages SET recipient=?1, body_html=?2 WHERE thread_id=?3",
                params![to, body_html, id],
            )
            .map_err(|error| error.to_string())?;
        transaction
            .execute("DELETE FROM thread_search WHERE id=?1", [id])
            .map_err(|error| error.to_string())?;
        transaction
            .execute(
                "INSERT INTO thread_search (id,subject,sender,preview,body)
             VALUES (?1,?2,'Alex Morgan',?3,?4)",
                params![id, subject, preview, body],
            )
            .map_err(|error| error.to_string())?;
        transaction.commit().map_err(|error| error.to_string())
    }

    fn insert_outgoing(
        &self,
        folder: &str,
        to: &str,
        subject: &str,
        body: &str,
    ) -> Result<String, String> {
        let mut connection = self.connect()?;
        let transaction = connection
            .transaction()
            .map_err(|error| error.to_string())?;
        let id = format!(
            "local-{}",
            Local::now().timestamp_nanos_opt().unwrap_or_default()
        );
        let message_id = format!("{id}-message");
        let now = Local::now();
        let safe_body = escape_html(body).replace('\n', "<br>");
        let body_html = format!("<p>{safe_body}</p>");
        let preview = body.chars().take(120).collect::<String>();
        let recipient_preview = if to.trim().is_empty() {
            preview.clone()
        } else {
            format!("Do: {to} · {preview}")
        };
        let actual_subject = if subject.trim().is_empty() {
            "(bez tematu)"
        } else {
            subject
        };
        let received_at = now.to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
        transaction
            .execute(
                concat!(
                    "INSERT INTO threads (id,folder,sender,sender_email,initials,color,",
                    "subject,preview,body_html,received_at,time_label,unread,attachment,",
                    "attachments,flagged,focused)
                 VALUES (?1,?2,'Alex ",
                    "Morgan','alex@northstar.example','AM','#5b7cfa',?3,?4,?5,?6,?7,0,0,",
                    "'[]',0,1)",
                ),
                params![
                    id,
                    folder,
                    actual_subject,
                    recipient_preview,
                    body_html,
                    received_at,
                    now.format("%-H:%M").to_string(),
                ],
            )
            .map_err(|error| error.to_string())?;
        transaction
            .execute(
                concat!(
                    "INSERT INTO messages (id,thread_id,sender,sender_email,recipient,",
                    "initials,color,received_at,body_html)
                 VALUES (?1,?2,",
                    "'Alex Morgan','alex@northstar.example',?3,'AM','#5b7cfa',?4,?5)",
                ),
                params![message_id, id, to, received_at, body_html],
            )
            .map_err(|error| error.to_string())?;
        transaction
            .execute(
                concat!(
                    "INSERT INTO thread_search (id,subject,sender,preview,body) ",
                    "VALUES (?1,?2,'Alex Morgan',?3,?4)",
                ),
                params![id, actual_subject, preview, body],
            )
            .map_err(|error| error.to_string())?;
        transaction.commit().map_err(|error| error.to_string())?;
        Ok(id)
    }
}

impl CalendarProvider for DemoProvider {
    fn list_events(&self, start: &str, days: i64) -> Result<Vec<CalendarEvent>, String> {
        let start_date = NaiveDate::parse_from_str(start, "%Y-%m-%d")
            .map_err(|error| format!("Nieprawidłowa data kalendarza: {error}"))?;
        let end_date = start_date + Duration::days(days.max(1));
        let connection = self.connect()?;
        let mut statement = connection
            .prepare(concat!(
                "SELECT id,title,starts_at,ends_at,location,color,description,",
                "organizer,attendees_json,rsvp_status,recurrence_rule,reminder_minutes,all_day
",
                "                 FROM events WHERE starts_at >= ?1 AND starts_at < ?2 ",
                "ORDER BY starts_at",
            ))
            .map_err(|error| error.to_string())?;
        let start_timestamp = start_date
            .and_hms_opt(0, 0, 0)
            .unwrap()
            .format("%Y-%m-%dT%H:%M:%S")
            .to_string();
        let end_timestamp = end_date
            .and_hms_opt(0, 0, 0)
            .unwrap()
            .format("%Y-%m-%dT%H:%M:%S")
            .to_string();
        let rows = statement
            .query_map(params![start_timestamp, end_timestamp], |row| {
                let attendees_json: String = row.get(8)?;
                Ok(CalendarEvent {
                    id: row.get(0)?,
                    title: row.get(1)?,
                    starts_at: row.get(2)?,
                    ends_at: row.get(3)?,
                    location: row.get(4)?,
                    color: row.get(5)?,
                    description: row.get(6)?,
                    organizer: row.get(7)?,
                    attendees: serde_json::from_str(&attendees_json).unwrap_or_default(),
                    rsvp_status: row.get(9)?,
                    recurrence_rule: row.get(10)?,
                    reminder_minutes: row.get(11)?,
                    all_day: row.get(12)?,
                })
            })
            .map_err(|error| error.to_string())?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|error| error.to_string());
        rows
    }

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
    ) -> Result<(), String> {
        let connection = self.connect()?;
        let id = format!(
            "event-{}",
            Local::now().timestamp_nanos_opt().unwrap_or_default()
        );
        connection
            .execute(
                concat!(
                    "INSERT INTO events (id,title,starts_at,ends_at,location,color,",
                    "description,organizer,attendees_json,rsvp_status,recurrence_rule,",
                    "reminder_minutes,all_day)
                 VALUES (?1,?2,?3,?4,?5,'#5b7cfa',",
                    "?6,'Alex Morgan <alex@northstar.example>','[]','',?7,?8,?9)",
                ),
                params![
                    id,
                    title,
                    starts_at,
                    ends_at,
                    location,
                    description,
                    recurrence_rule,
                    reminder_minutes,
                    all_day,
                ],
            )
            .map(|_| ())
            .map_err(|error| error.to_string())
    }

    fn respond_to_invite(&self, event_id: &str, status: &str) -> Result<(), String> {
        if !["accepted", "tentative", "declined"].contains(&status) {
            return Err("Nieznany status odpowiedzi na zaproszenie".into());
        }
        let changed = self
            .connect()?
            .execute(
                "UPDATE events SET rsvp_status=?1 WHERE id=?2",
                params![status, event_id],
            )
            .map_err(|error| error.to_string())?;
        if changed == 0 {
            return Err("Nie znaleziono wydarzenia".into());
        }
        Ok(())
    }
}

pub(super) fn escape_html(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db;

    fn enrichment_fixture() -> (Connection, Vec<MailThread>) {
        let connection = Connection::open_in_memory().unwrap();
        connection
            .execute_batch(
                "CREATE TABLE threads (id TEXT PRIMARY KEY, folder TEXT);
                 CREATE TABLE messages (thread_id TEXT);
                 CREATE INDEX messages_thread ON messages(thread_id);
                 CREATE TABLE categories (id TEXT PRIMARY KEY, name TEXT, color TEXT);
                 CREATE TABLE thread_categories (thread_id TEXT, category_id TEXT);
                 CREATE INDEX categories_thread ON thread_categories(thread_id);
                 INSERT INTO categories VALUES ('work', 'Praca', '#123456');",
            )
            .unwrap();
        let mut threads = Vec::new();
        let transaction = connection.unchecked_transaction().unwrap();
        for index in 0..2000 {
            let id = format!("thread-{index}");
            transaction
                .execute("INSERT INTO threads VALUES (?1, 'inbox')", [&id])
                .unwrap();
            transaction
                .execute("INSERT INTO messages VALUES (?1)", [&id])
                .unwrap();
            transaction
                .execute("INSERT INTO thread_categories VALUES (?1, 'work')", [&id])
                .unwrap();
            threads.push(MailThread {
                id,
                folder: "inbox".into(),
                sender: String::new(),
                sender_email: String::new(),
                initials: String::new(),
                color: String::new(),
                subject: String::new(),
                preview: String::new(),
                body_html: String::new(),
                received_at: String::new(),
                time_label: String::new(),
                unread: false,
                attachment: false,
                attachments: Vec::new(),
                flagged: false,
                focused: false,
                message_count: 0,
                conversation_count: None,
                categories: Vec::new(),
            });
        }
        transaction.commit().unwrap();
        (connection, threads)
    }

    fn enrich_fixture_batch(connection: &Connection, threads: &mut [MailThread]) {
        let mut statement = connection
            .prepare(
                "SELECT (SELECT COUNT(*) FROM messages WHERE thread_id = threads.id)
                 FROM threads ORDER BY rowid",
            )
            .unwrap();
        let counts = statement.query_map([], |row| row.get::<_, i64>(0)).unwrap();
        for (thread, count) in threads.iter_mut().zip(counts) {
            thread.message_count = count.unwrap().max(0) as usize;
        }
        enrich_thread_list(connection, threads, "inbox").unwrap();
    }

    #[test]
    fn batch_enrichment_matches_individual_queries() {
        let (connection, threads) = enrichment_fixture();
        let mut individual = threads.clone();
        let mut batch = threads;
        for thread in &mut individual {
            enrich_thread(&connection, thread).unwrap();
        }
        enrich_fixture_batch(&connection, &mut batch);
        for (old, new) in individual.iter().zip(batch.iter()) {
            assert_eq!(old.message_count, new.message_count);
            assert_eq!(old.categories[0].id, new.categories[0].id);
        }
    }

    #[test]
    #[ignore = "Pomiar porównawczy na sztucznym cache"]
    fn benchmark_list_enrichment() {
        use std::time::Instant;

        let (connection, threads) = enrichment_fixture();
        let mut individual_times = Vec::new();
        let mut batch_times = Vec::new();
        for _ in 0..7 {
            let mut individual = threads.clone();
            let start = Instant::now();
            for thread in &mut individual {
                enrich_thread(&connection, thread).unwrap();
            }
            individual_times.push(start.elapsed().as_secs_f64());
            let mut batch = threads.clone();
            let start = Instant::now();
            enrich_fixture_batch(&connection, &mut batch);
            batch_times.push(start.elapsed().as_secs_f64());
        }
        individual_times.sort_by(f64::total_cmp);
        batch_times.sort_by(f64::total_cmp);
        let before = individual_times[3];
        let after = batch_times[3];
        println!(
            "Mediana 7 prób: osobno {:.2} ms, zbiorczo {:.2} ms, czas krótszy o {:.1}%",
            before * 1000.0,
            after * 1000.0,
            (1.0 - after / before) * 100.0,
        );
    }

    #[test]
    fn drafts_persist_update_search_and_move() {
        let path = std::env::temp_dir().join(format!(
            "goshawk-test-{}.sqlite3",
            Local::now().timestamp_nanos_opt().unwrap_or_default()
        ));
        db::initialize(&path).unwrap();
        let provider = DemoProvider::new(path.clone());
        let id = provider
            .save_draft(None, "test@example.org", "Pierwszy", "Treść")
            .unwrap();
        provider
            .save_draft(Some(&id), "test@example.org", "Drugi", "Unikalny tekst")
            .unwrap();

        let reopened = DemoProvider::new(path.clone());
        let conversation = reopened.get_thread(&id).unwrap().unwrap();
        assert_eq!(conversation.thread.subject, "Drugi");
        assert_eq!(conversation.messages.len(), 1);
        assert_eq!(conversation.messages[0].to, "test@example.org");
        let matches = reopened
            .list_threads("drafts", "Unikalny", None, &MailQuickFilters::default())
            .unwrap();
        assert!(matches.iter().any(|thread| thread.id == id));
        assert!(matches.iter().all(|thread| thread.body_html.is_empty()));
        assert!(conversation.thread.body_html.contains("Unikalny tekst"));
        reopened
            .send_demo_message(Some(&id), "test@example.org", "Drugi", "Unikalny tekst")
            .unwrap();
        assert_eq!(
            reopened.get_thread(&id).unwrap().unwrap().thread.folder,
            "sent"
        );
        let deleted = reopened.save_draft(None, "", "Usunąć", "").unwrap();
        reopened.delete_draft(&deleted).unwrap();
        assert_eq!(
            reopened
                .get_thread(&deleted)
                .unwrap()
                .unwrap()
                .thread
                .folder,
            "deleted"
        );
        assert!(reopened.delete_permanently(&id).is_err());
        reopened.delete_permanently(&deleted).unwrap();
        assert!(reopened.get_thread(&deleted).unwrap().is_none());
        drop(reopened);
        drop(provider);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn calendar_response_survives_reopen() {
        let path = std::env::temp_dir().join(format!(
            "goshawk-calendar-test-{}.sqlite3",
            Local::now().timestamp_nanos_opt().unwrap_or_default()
        ));
        db::initialize(&path).unwrap();
        let provider = DemoProvider::new(path.clone());
        provider.respond_to_invite("ev-0", "accepted").unwrap();
        let events = DemoProvider::new(path.clone())
            .list_events(&Local::now().date_naive().to_string(), 7)
            .unwrap();
        assert_eq!(
            events
                .iter()
                .find(|event| event.id == "ev-0")
                .unwrap()
                .rsvp_status,
            "accepted"
        );
        drop(provider);
        let _ = std::fs::remove_file(path);
    }
}
