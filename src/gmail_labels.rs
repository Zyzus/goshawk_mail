use crate::google_oauth;
use crate::google_services::{api_get, api_patch, api_write};
use crate::providers::ImapSmtpProvider;
use base64::{
    engine::general_purpose::{URL_SAFE, URL_SAFE_NO_PAD},
    Engine,
};
use rusqlite::{params, OptionalExtension};
use serde::Serialize;
use serde_json::{json, Value};
use std::collections::HashSet;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use url::Url;

const PREFIX: &str = "gmail-label:";
const API: &str = "https://gmail.googleapis.com/gmail/v1/users/me";

fn lock() -> &'static Mutex<()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

static REVISION: AtomicU64 = AtomicU64::new(0);
static SYNC_LOCK: Mutex<()> = Mutex::new(());
static LOAD_LOCK: Mutex<()> = Mutex::new(());

fn history_id(value: &Value) -> Option<String> {
    value
        .get("historyId")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty() && id.bytes().all(|byte| byte.is_ascii_digit()))
        .map(str::to_owned)
}

fn incremental_labels(
    provider: &ImapSmtpProvider,
    token: &str,
    labels: &[Value],
    revision: u64,
) -> Result<Option<usize>, String> {
    let connection = crate::storage::open(&provider.path)?;
    let cursor: Option<(String, i64)> = connection
        .query_row(
            "SELECT history_id, full_sync_at FROM gmail_history_state WHERE singleton = 1",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(|error| error.to_string())?;
    let Some((cursor, full_at)) = cursor else {
        return Ok(None);
    };
    if chrono::Utc::now().timestamp() - full_at > 86400 {
        return Ok(None);
    }
    let expected: std::collections::BTreeMap<_, _> = labels
        .iter()
        .filter(|label| label.get("type").and_then(Value::as_str) == Some("user"))
        .filter_map(|label| {
            Some((
                label.get("id")?.as_str()?.to_owned(),
                label.get("name")?.as_str()?.to_owned(),
            ))
        })
        .collect();
    let actual = {
        let mut statement = connection
            .prepare("SELECT substr(id, 13), name FROM categories WHERE id LIKE 'gmail-label:%'")
            .map_err(|error| error.to_string())?;
        let rows = statement
            .query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })
            .map_err(|error| error.to_string())?;
        rows.collect::<Result<std::collections::BTreeMap<_, _>, _>>()
            .map_err(|error| error.to_string())?
    };
    drop(connection);
    if expected != actual {
        return Ok(None);
    }
    let mut changed = HashSet::new();
    let mut page_token: Option<String> = None;
    let mut next_cursor = None;
    for _ in 0..1000 {
        let mut url = endpoint("history")?;
        url.query_pairs_mut()
            .append_pair("startHistoryId", &cursor)
            .append_pair("maxResults", "500");
        if let Some(page) = &page_token {
            url.query_pairs_mut().append_pair("pageToken", page);
        }
        let page = api_get(&url, token)?;
        for entry in page
            .get("history")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            for kind in [
                "messages",
                "messagesAdded",
                "messagesDeleted",
                "labelsAdded",
                "labelsRemoved",
            ] {
                for item in entry
                    .get(kind)
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                {
                    let message = item.get("message").unwrap_or(item);
                    if let Some(id) = message
                        .get("id")
                        .and_then(Value::as_str)
                        .filter(|id| message_id(id))
                    {
                        changed.insert(id.to_owned());
                    }
                }
            }
        }
        page_token = page
            .get("nextPageToken")
            .and_then(Value::as_str)
            .map(str::to_owned);
        if page_token.is_none() {
            next_cursor = history_id(&page);
            break;
        }
    }
    let Some(next_cursor) = next_cursor else {
        return Ok(None);
    };
    let mut memberships = Vec::new();
    for id in &changed {
        let mut url = endpoint(&format!("messages/{id}"))?;
        url.query_pairs_mut().append_pair("format", "minimal");
        let message = api_get(&url, token)?;
        for label in message
            .get("labelIds")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .filter(|label| expected.contains_key(*label))
        {
            memberships.push((label.to_owned(), id.clone()));
        }
    }
    let _guard = lock()
        .lock()
        .map_err(|_| "Nie można zapisać etykiet.".to_string())?;
    if REVISION.load(Ordering::Acquire) != revision {
        return Ok(None);
    }
    let mut connection = crate::storage::open(&provider.path)?;
    let transaction = connection
        .transaction()
        .map_err(|error| error.to_string())?;
    for id in changed {
        transaction
            .execute("DELETE FROM gmail_label_members WHERE gmail_id = ?1", [&id])
            .map_err(|error| error.to_string())?;
        transaction
            .execute(
                "DELETE FROM thread_categories WHERE category_id LIKE 'gmail-label:%'
             AND (thread_id = 'gmail-' || ?1 OR thread_id IN
                 (SELECT thread_id FROM gmail_imap_ids WHERE gmail_id = ?1))",
                [&id],
            )
            .map_err(|error| error.to_string())?;
    }
    for (label, id) in memberships {
        transaction
            .execute(
                "INSERT OR IGNORE INTO gmail_label_members VALUES (?1, ?2)",
                params![label, id],
            )
            .map_err(|error| error.to_string())?;
    }
    link_cached(&transaction)?;
    transaction
        .execute(
            "UPDATE gmail_history_state SET history_id = ?1 WHERE singleton = 1",
            [&next_cursor],
        )
        .map_err(|error| error.to_string())?;
    transaction.commit().map_err(|error| error.to_string())?;
    Ok(Some(expected.len()))
}

fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
}

fn message_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 32 && id.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn endpoint(path: &str) -> Result<Url, String> {
    Url::parse(&format!("{API}/{path}")).map_err(|error| error.to_string())
}

fn token(provider: &ImapSmtpProvider) -> Result<String, String> {
    if !provider.config.google_oauth {
        return Err("Etykiety Gmail wymagają konta Google OAuth.".into());
    }
    google_oauth::access_token(&provider.config.id)
}

fn color(id: &str) -> String {
    const COLORS: [&str; 8] = [
        "#597de8", "#a46bd1", "#27977c", "#c47b32", "#c75d79", "#507d97", "#8a8b32", "#7863bb",
    ];
    let hash = id.bytes().fold(0usize, |value, byte| {
        value.wrapping_mul(31).wrapping_add(byte as usize)
    });
    COLORS[hash % COLORS.len()].into()
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LabelSyncResult {
    pub labels: usize,
}

pub fn sync(provider: &ImapSmtpProvider) -> Result<LabelSyncResult, String> {
    let _sync = SYNC_LOCK
        .try_lock()
        .map_err(|_| "Synchronizacja etykiet już trwa.".to_string())?;
    let revision = REVISION.load(Ordering::Acquire);
    let token = token(provider)?;
    let response = api_get(&endpoint("labels")?, &token)?;
    let labels = response
        .get("labels")
        .and_then(Value::as_array)
        .ok_or("Niepoprawna lista etykiet Gmail.")?;
    if let Ok(Some(count)) = incremental_labels(provider, &token, labels, revision) {
        return Ok(LabelSyncResult { labels: count });
    }
    // Kursor pobrany przed pełnym odczytem obejmie też zmiany z czasu jego trwania.
    let baseline = api_get(&endpoint("profile")?, &token)
        .ok()
        .and_then(|value| history_id(&value));
    let mut entries = Vec::new();
    let mut memberships = Vec::new();
    for label in labels {
        if label.get("type").and_then(Value::as_str) != Some("user") {
            continue;
        }
        let id = label
            .get("id")
            .and_then(Value::as_str)
            .filter(|id| valid_id(id))
            .ok_or("Niepoprawny identyfikator etykiety.")?;
        let name = label
            .get("name")
            .and_then(Value::as_str)
            .ok_or("Brak nazwy etykiety.")?;
        let details = api_get(&endpoint(&format!("labels/{id}"))?, &token).unwrap_or(Value::Null);
        let shade = details
            .pointer("/color/backgroundColor")
            .and_then(Value::as_str)
            .filter(|value| {
                value.len() == 7
                    && value.starts_with('#')
                    && value[1..].bytes().all(|byte| byte.is_ascii_hexdigit())
            })
            .map(str::to_owned)
            .unwrap_or_else(|| color(id));
        let mut page_token: Option<String> = None;
        loop {
            let mut url = endpoint("messages")?;
            url.query_pairs_mut()
                .append_pair("labelIds", id)
                .append_pair("maxResults", "500")
                .append_pair("includeSpamTrash", "true");
            if let Some(token) = &page_token {
                url.query_pairs_mut().append_pair("pageToken", token);
            }
            let page = api_get(&url, &token)?;
            if let Some(messages) = page.get("messages").and_then(Value::as_array) {
                for message in messages {
                    if let Some(message_id) = message
                        .get("id")
                        .and_then(Value::as_str)
                        .filter(|id| message_id(id))
                    {
                        memberships.push((id.to_owned(), message_id.to_owned()));
                    }
                }
            }
            let next = page.get("nextPageToken").and_then(Value::as_str);
            if next.is_none() {
                break;
            }
            if next == page_token.as_deref() {
                return Err("Gmail powtórzył token strony.".into());
            }
            page_token = next.map(str::to_owned);
        }
        entries.push((id.to_owned(), name.to_owned(), shade));
    }
    let _guard = lock()
        .lock()
        .map_err(|_| "Nie można zapisać etykiet.".to_string())?;
    if REVISION.load(Ordering::Acquire) != revision {
        return Err("Etykiety zmieniły się podczas synchronizacji. Odśwież je ponownie.".into());
    }
    let mut connection = crate::storage::open(&provider.path)?;
    connection
        .pragma_update(None, "foreign_keys", "ON")
        .map_err(|error| error.to_string())?;
    let transaction = connection
        .transaction()
        .map_err(|error| error.to_string())?;
    transaction
        .execute(
            "DELETE FROM thread_categories WHERE category_id LIKE 'gmail-label:%'",
            [],
        )
        .map_err(|error| error.to_string())?;
    transaction
        .execute("DELETE FROM categories WHERE id LIKE 'gmail-label:%'", [])
        .map_err(|error| error.to_string())?;
    transaction
        .execute("DELETE FROM gmail_label_members", [])
        .map_err(|error| error.to_string())?;
    for (id, name, shade) in &entries {
        transaction
            .execute(
                "INSERT INTO categories (id, name, color) VALUES (?1, ?2, ?3)",
                params![format!("{PREFIX}{id}"), name, shade],
            )
            .map_err(|error| error.to_string())?;
    }
    for (label, message) in &memberships {
        transaction
            .execute(
                "INSERT OR IGNORE INTO gmail_label_members VALUES (?1, ?2)",
                params![label, message],
            )
            .map_err(|error| error.to_string())?;
    }
    link_cached(&transaction)?;
    if let Some(history) = baseline {
        transaction
            .execute(
                "INSERT OR REPLACE INTO gmail_history_state (singleton, history_id, full_sync_at)
             VALUES (1, ?1, ?2)",
                params![history, chrono::Utc::now().timestamp()],
            )
            .map_err(|error| error.to_string())?;
    } else {
        transaction
            .execute("DELETE FROM gmail_history_state", [])
            .map_err(|error| error.to_string())?;
    }
    transaction.commit().map_err(|error| error.to_string())?;
    Ok(LabelSyncResult {
        labels: entries.len(),
    })
}

fn link_cached(connection: &rusqlite::Connection) -> Result<(), String> {
    connection
        .execute_batch(
            "INSERT OR IGNORE INTO thread_categories (thread_id, category_id)
         SELECT t.id, 'gmail-label:' || m.label_id
         FROM gmail_label_members m
         JOIN threads t ON t.id = 'gmail-' || m.gmail_id
         UNION
         SELECT i.thread_id, 'gmail-label:' || m.label_id
         FROM gmail_label_members m JOIN gmail_imap_ids i ON i.gmail_id = m.gmail_id;",
        )
        .map_err(|error| error.to_string())
}

fn decode_gmail_raw(raw: &str) -> Result<Vec<u8>, String> {
    let raw = raw.trim();
    URL_SAFE
        .decode(raw)
        .or_else(|_| URL_SAFE_NO_PAD.decode(raw))
        .map_err(|_| "Gmail zwrócił niepoprawne kodowanie treści wiadomości.".into())
}

fn raw_message(token: &str, id: &str) -> Result<(Vec<u8>, i64, bool, bool), String> {
    if !message_id(id) {
        return Err("Niepoprawny identyfikator wiadomości Gmail.".into());
    }
    let mut url = endpoint(&format!("messages/{id}"))?;
    url.query_pairs_mut().append_pair("format", "raw");
    let message = api_get(&url, token)?;
    let raw = message
        .get("raw")
        .and_then(Value::as_str)
        .ok_or("Brak treści Gmail.")?;
    let bytes = decode_gmail_raw(raw)?;
    let timestamp = message
        .get("internalDate")
        .and_then(Value::as_str)
        .and_then(|value| value.parse().ok())
        .unwrap_or_default();
    let labels: HashSet<_> = message
        .get("labelIds")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    Ok((
        bytes,
        timestamp,
        labels.contains("UNREAD"),
        labels.contains("STARRED"),
    ))
}

pub fn search(provider: &ImapSmtpProvider, query: &str) -> Result<HashSet<String>, String> {
    let token = token(provider)?;
    let connection = crate::storage::open(&provider.path)?;
    let mut matched = HashSet::new();
    let mut missing = Vec::new();
    let mut page_token: Option<String> = None;
    loop {
        let mut url = endpoint("messages")?;
        url.query_pairs_mut()
            .append_pair("q", query)
            .append_pair("maxResults", "500")
            .append_pair("includeSpamTrash", "true");
        if let Some(page) = &page_token {
            url.query_pairs_mut().append_pair("pageToken", page);
        }
        let page = api_get(&url, &token)?;
        for item in page
            .get("messages")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            let id = item
                .get("id")
                .and_then(Value::as_str)
                .filter(|id| message_id(id))
                .ok_or("Niepoprawny identyfikator Gmail.")?;
            let mut statement = connection
                .prepare("SELECT thread_id FROM gmail_imap_ids WHERE gmail_id = ?1")
                .map_err(|error| error.to_string())?;
            let rows = statement
                .query_map([id], |row| row.get::<_, String>(0))
                .map_err(|error| error.to_string())?;
            let mapped = rows
                .collect::<Result<Vec<_>, _>>()
                .map_err(|error| error.to_string())?;
            if !mapped.is_empty() {
                matched.extend(mapped);
                continue;
            }
            let local_id = format!("gmail-{id}");
            let exists: bool = connection
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM threads WHERE id = ?1)",
                    [&local_id],
                    |row| row.get(0),
                )
                .map_err(|error| error.to_string())?;
            if !exists {
                missing.push(id.to_owned());
            }
            matched.insert(local_id);
        }
        let next = page
            .get("nextPageToken")
            .and_then(Value::as_str)
            .map(str::to_owned);
        if next.is_none() {
            break;
        }
        if next == page_token {
            return Err("Gmail powtórzył token strony.".into());
        }
        page_token = next;
    }
    for batch in missing.chunks(4) {
        let fetched = std::thread::scope(|scope| {
            let workers = batch
                .iter()
                .map(|id| {
                    let token = &token;
                    scope.spawn(move || raw_message(token, id).map(|message| (id, message)))
                })
                .collect::<Vec<_>>();
            workers
                .into_iter()
                .map(|worker| worker.join().map_err(|_| "Błąd pobierania Gmail.")?)
                .collect::<Result<Vec<_>, String>>()
        })?;
        for (id, (raw, timestamp, unread, flagged)) in fetched {
            provider.cache_gmail_message(id, &raw, timestamp, unread, flagged)?;
        }
    }
    Ok(matched)
}

pub fn load_label(provider: &ImapSmtpProvider, category: &str) -> Result<usize, String> {
    let _guard = LOAD_LOCK
        .try_lock()
        .map_err(|_| "Pobieranie etykiet już trwa.".to_string())?;
    let label = category
        .strip_prefix(PREFIX)
        .filter(|id| valid_id(id))
        .ok_or("Niepoprawna etykieta Gmail.")?;
    let token = token(provider)?;
    let connection = crate::storage::open(&provider.path)?;
    let ids = {
        let mut statement = connection
            .prepare(
                "SELECT m.gmail_id FROM gmail_label_members m
             LEFT JOIN threads t ON t.id = 'gmail-' || m.gmail_id
             WHERE m.label_id = ?1 AND t.id IS NULL ORDER BY m.rowid LIMIT 50",
            )
            .map_err(|error| error.to_string())?;
        let rows = statement
            .query_map([label], |row| row.get::<_, String>(0))
            .map_err(|error| error.to_string())?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(|error| error.to_string())?
    };
    drop(connection);
    // Ograniczona równoległość chroni przed nadmierną liczbą żądań do Google.
    for batch in ids.chunks(4) {
        let fetched = std::thread::scope(|scope| {
            let workers = batch
                .iter()
                .map(|id| {
                    let token = &token;
                    scope.spawn(move || raw_message(token, id).map(|message| (id, message)))
                })
                .collect::<Vec<_>>();
            workers
                .into_iter()
                .map(|worker| worker.join().map_err(|_| "Błąd pobierania Gmail.")?)
                .collect::<Result<Vec<_>, String>>()
        })?;
        for (id, (raw, timestamp, unread, flagged)) in fetched {
            provider.cache_gmail_message(id, &raw, timestamp, unread, flagged)?;
        }
    }
    let connection = crate::storage::open(&provider.path)?;
    link_cached(&connection)?;
    connection
        .query_row(
            "SELECT count(*) FROM gmail_label_members m
             LEFT JOIN threads t ON t.id = 'gmail-' || m.gmail_id
             WHERE m.label_id = ?1 AND t.id IS NULL",
            [label],
            |row| row.get::<_, i64>(0),
        )
        .map(|count| count as usize)
        .map_err(|error| error.to_string())
}

fn resolve_id(provider: &ImapSmtpProvider, token: &str, thread: &str) -> Result<String, String> {
    if let Some(id) = thread.strip_prefix("gmail-").filter(|id| message_id(id)) {
        return Ok(id.into());
    }
    if !thread.starts_with("imap-") {
        return Err("Wybierz wiadomość Gmail.".into());
    }
    let connection = crate::storage::open(&provider.path)?;
    let mapped: Option<String> = connection
        .query_row(
            "SELECT gmail_id FROM gmail_imap_ids WHERE thread_id = ?1",
            [thread],
            |row| row.get(0),
        )
        .optional()
        .map_err(|error| error.to_string())?;
    if let Some(id) = mapped.filter(|id| message_id(id)) {
        return Ok(id);
    }
    let header: String = connection
        .query_row(
            "SELECT message_id FROM imap_headers WHERE thread_id = ?1",
            [thread],
            |row| row.get(0),
        )
        .map_err(|_| "Brak identyfikatora wiadomości Gmail. Odśwież pocztę.")?;
    if header.is_empty() || header.chars().any(char::is_whitespace) {
        return Err("Brak jednoznacznego Message-ID.".into());
    }
    let mut url = endpoint("messages")?;
    url.query_pairs_mut()
        .append_pair("q", &format!("rfc822msgid:{header}"))
        .append_pair("includeSpamTrash", "true")
        .append_pair("maxResults", "2");
    let response = api_get(&url, token)?;
    let messages = response
        .get("messages")
        .and_then(Value::as_array)
        .ok_or("Gmail nie znalazł wiadomości.")?;
    if messages.len() != 1 {
        return Err("Nie można jednoznacznie rozpoznać wiadomości Gmail.".into());
    }
    let id = messages[0]
        .get("id")
        .and_then(Value::as_str)
        .filter(|id| message_id(id))
        .ok_or("Niepoprawny identyfikator Gmail.")?;
    connection
        .execute(
            "INSERT OR REPLACE INTO gmail_imap_ids (thread_id, gmail_id) VALUES (?1, ?2)",
            params![thread, id],
        )
        .map_err(|error| error.to_string())?;
    Ok(id.into())
}

pub fn archive_message(
    provider: &ImapSmtpProvider,
    thread: &str,
    before_send: impl FnOnce() -> Result<(), String>,
) -> Result<(), String> {
    let token = token(provider)?;
    let id = resolve_id(provider, &token, thread)?;
    let url = endpoint(&format!("messages/{id}/modify"))?;
    // Gmail archiwizuje przez usunięcie etykiety INBOX.
    before_send()?;
    api_write(&url, &token, &json!({ "removeLabelIds": ["INBOX"] }))?;
    REVISION.fetch_add(1, Ordering::Release);
    Ok(())
}

pub fn toggle(provider: &ImapSmtpProvider, thread: &str, category: &str) -> Result<bool, String> {
    let _guard = lock()
        .try_lock()
        .map_err(|_| "Synchronizacja etykiet już trwa.".to_string())?;
    let label = category
        .strip_prefix(PREFIX)
        .filter(|id| valid_id(id))
        .ok_or("Niepoprawna etykieta Gmail.")?;
    let token = token(provider)?;
    let mut ids = Vec::new();
    let mut has_label = false;
    for member in provider.conversation_members(thread, true)? {
        let id = resolve_id(provider, &token, &member)?;
        let mut url = endpoint(&format!("messages/{id}"))?;
        url.query_pairs_mut().append_pair("format", "minimal");
        let message = api_get(&url, &token)?;
        let labels = message
            .get("labelIds")
            .and_then(Value::as_array)
            .ok_or("Brak etykiet wiadomości Gmail.")?;
        has_label |= labels.iter().any(|value| value.as_str() == Some(label));
        if !ids.contains(&id) {
            ids.push(id);
        }
    }
    if ids.is_empty() || ids.len() > 1000 {
        return Err("Niepoprawna liczba wiadomości w rozmowie.".into());
    }
    let add = !has_label;
    let body = if add {
        json!({ "ids": ids, "addLabelIds": [label] })
    } else {
        json!({ "ids": ids, "removeLabelIds": [label] })
    };
    api_write(&endpoint("messages/batchModify")?, &token, &body)?;
    REVISION.fetch_add(1, Ordering::Release);
    let mut connection = crate::storage::open(&provider.path)?;
    let transaction = connection
        .transaction()
        .map_err(|error| error.to_string())?;
    for id in &ids {
        if add {
            transaction
                .execute(
                    "INSERT OR IGNORE INTO gmail_label_members VALUES (?1, ?2)",
                    params![label, id],
                )
                .map_err(|error| error.to_string())?;
        } else {
            transaction
                .execute(
                    "DELETE FROM gmail_label_members WHERE label_id=?1 AND gmail_id=?2",
                    params![label, id],
                )
                .map_err(|error| error.to_string())?;
        }
    }
    transaction
        .execute(
            "DELETE FROM thread_categories WHERE category_id = ?1 AND thread_id NOT IN
         (SELECT 'gmail-' || gmail_id FROM gmail_label_members WHERE label_id = ?2
          UNION SELECT i.thread_id FROM gmail_imap_ids i JOIN gmail_label_members m
          ON m.gmail_id = i.gmail_id WHERE m.label_id = ?2)",
            params![category, label],
        )
        .map_err(|error| error.to_string())?;
    link_cached(&transaction)?;
    transaction.commit().map_err(|error| error.to_string())?;
    Ok(add)
}

pub fn save_label(provider: &ImapSmtpProvider, id: Option<&str>, name: &str) -> Result<(), String> {
    let _guard = lock()
        .try_lock()
        .map_err(|_| "Synchronizacja etykiet już trwa.".to_string())?;
    let name = name.trim();
    if name.is_empty() || name.len() > 225 || name.chars().any(char::is_control) {
        return Err("Podaj poprawną nazwę etykiety.".into());
    }
    let token = token(provider)?;
    let body = json!({ "name": name });
    if let Some(id) = id {
        let id = id
            .strip_prefix(PREFIX)
            .filter(|id| valid_id(id))
            .ok_or("Niepoprawna etykieta.")?;
        api_patch(&endpoint(&format!("labels/{id}"))?, &token, &body)?;
    } else {
        api_write(&endpoint("labels")?, &token, &body)?;
    }
    REVISION.fetch_add(1, Ordering::Release);
    Ok(())
}

pub fn attachment(
    provider: &ImapSmtpProvider,
    thread: &str,
    attachment: &str,
) -> Result<Vec<u8>, String> {
    let id = thread
        .strip_prefix("gmail-")
        .filter(|id| message_id(id))
        .ok_or("Niepoprawna wiadomość Gmail.")?;
    let (raw, _, _, _) = raw_message(&token(provider)?, id)?;
    provider.gmail_attachment(thread, attachment, &raw)
}

pub fn set_system_label(
    provider: &ImapSmtpProvider,
    thread: &str,
    label: &str,
    enabled: bool,
) -> Result<(), String> {
    let _guard = lock()
        .try_lock()
        .map_err(|_| "Synchronizacja etykiet już trwa.".to_string())?;
    let token = token(provider)?;
    let ids = provider
        .conversation_members(thread, true)?
        .iter()
        .map(|member| resolve_id(provider, &token, member))
        .collect::<Result<Vec<_>, _>>()?;
    if ids.is_empty() || ids.len() > 1000 {
        return Err("Niepoprawna liczba wiadomości.".into());
    }
    let body = if enabled {
        json!({ "ids": ids, "addLabelIds": [label] })
    } else {
        json!({ "ids": ids, "removeLabelIds": [label] })
    };
    api_write(&endpoint("messages/batchModify")?, &token, &body)?;
    REVISION.fetch_add(1, Ordering::Release);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_history_cursor() {
        assert_eq!(
            history_id(&json!({"historyId": "123456789012345"})).as_deref(),
            Some("123456789012345")
        );
        assert!(history_id(&json!({"historyId": ""})).is_none());
        assert!(history_id(&json!({"historyId": "../history"})).is_none());
        assert!(history_id(&json!({})).is_none());
    }

    #[test]
    fn decodes_padded_and_unpadded_gmail_messages() {
        let message = b"Subject: Test\r\n\r\n\xfb\xff";
        let padded = URL_SAFE.encode(message);
        let unpadded = URL_SAFE_NO_PAD.encode(message);
        assert_eq!(decode_gmail_raw(&padded).unwrap(), message);
        assert_eq!(decode_gmail_raw(&unpadded).unwrap(), message);
        assert!(decode_gmail_raw("invalid!").is_err());
    }

    #[test]
    fn validates_remote_identifiers_and_colors() {
        assert!(valid_id("Label_123"));
        assert!(!valid_id("../messages"));
        assert!(message_id("18d2abc"));
        assert!(!message_id("18d2/abc"));
        assert_eq!(color("Label_123"), color("Label_123"));
        assert_eq!(color("Label_123").len(), 7);
    }

    #[test]
    fn links_labels_to_cached_imap_and_gmail_messages() {
        let connection = rusqlite::Connection::open_in_memory().unwrap();
        connection
            .execute_batch(
                "CREATE TABLE threads (id TEXT PRIMARY KEY);
                 CREATE TABLE gmail_imap_ids (thread_id TEXT, gmail_id TEXT);
                 CREATE TABLE gmail_label_members (label_id TEXT, gmail_id TEXT);
                 CREATE TABLE thread_categories (
                     thread_id TEXT, category_id TEXT, PRIMARY KEY (thread_id, category_id)
                 );
                 INSERT INTO threads VALUES ('imap-inbox-1-2'), ('gmail-ab12');
                 INSERT INTO gmail_imap_ids VALUES ('imap-inbox-1-2', 'ab12');
                 INSERT INTO gmail_label_members VALUES ('Label_1', 'ab12');",
            )
            .unwrap();
        link_cached(&connection).unwrap();
        link_cached(&connection).unwrap();
        let count: i64 = connection
            .query_row("SELECT count(*) FROM thread_categories", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(count, 2);
    }
}
