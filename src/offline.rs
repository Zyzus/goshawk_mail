use crate::providers::ImapSmtpProvider;
use rusqlite::{params, Connection, OptionalExtension};
use serde::Serialize;

#[derive(Serialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct QueueStatus {
    pub pending: usize,
    pub blocked: usize,
    pub error: Option<String>,
    pub thread_ids: Vec<String>,
}

fn update_cache(connection: &Connection, id: &str, kind: &str, value: bool) -> Result<(), String> {
    let column = match kind {
        "unread" => "unread",
        "flagged" => "flagged",
        _ => return Err("Nieznany rodzaj operacji.".into()),
    };
    connection
        .execute(
            &format!("UPDATE threads SET {column} = ?1 WHERE id = ?2"),
            params![value, id],
        )
        .map_err(|error| error.to_string())?;
    if kind == "unread" {
        connection
            .execute(
                "UPDATE messages SET unread = ?1 WHERE thread_id = ?2",
                params![value, id],
            )
            .map_err(|error| error.to_string())?;
    }
    Ok(())
}

pub fn enqueue(
    provider: &ImapSmtpProvider,
    id: &str,
    kind: &str,
    value: bool,
) -> Result<(), String> {
    let members = provider.conversation_members(id, true)?;
    if members.is_empty() || members.iter().any(|member| !member.starts_with("imap-")) {
        return Err("Ta rozmowa nie obsługuje jeszcze kolejki offline.".into());
    }
    let column = match kind {
        "unread" => "unread",
        "flagged" => "flagged",
        _ => return Err("Nieznany rodzaj operacji.".into()),
    };
    let mut connection = crate::storage::open(&provider.path)?;
    let transaction = connection
        .transaction()
        .map_err(|error| error.to_string())?;
    for member in members {
        let moving: bool = transaction
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM offline_moves WHERE thread_id = ?1)",
                [&member],
                |row| row.get(0),
            )
            .map_err(|error| error.to_string())?;
        if moving {
            return Err("Najpierw rozwiąż oczekujące przeniesienie rozmowy.".into());
        }
        let original: bool = transaction
            .query_row(
                &format!("SELECT {column} FROM threads WHERE id = ?1"),
                [&member],
                |row| row.get(0),
            )
            .map_err(|error| error.to_string())?;
        transaction
            .execute(
                "INSERT INTO offline_flags (thread_id, kind, value, original_value)
                 VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT(thread_id, kind) DO UPDATE SET
                   value = excluded.value, revision = revision + 1,
                   state = 'pending', error = NULL",
                params![member, kind, value, original],
            )
            .map_err(|error| error.to_string())?;
        update_cache(&transaction, &member, kind, value)?;
    }
    transaction.commit().map_err(|error| error.to_string())
}

pub fn enqueue_move(
    provider: &ImapSmtpProvider,
    id: &str,
    destination: &str,
) -> Result<(), String> {
    enqueue_move_with_undo(provider, id, destination, None, 0)
}

pub fn enqueue_move_with_undo(
    provider: &ImapSmtpProvider,
    id: &str,
    destination: &str,
    token: Option<&str>,
    not_before: i64,
) -> Result<(), String> {
    if !["archive", "junk", "deleted"].contains(&destination) {
        return Err("Nieobsługiwany folder docelowy.".into());
    }
    let members = provider.conversation_members(id, true)?;
    if members.is_empty() || members.iter().any(|member| !member.starts_with("imap-")) {
        return Err("Ta rozmowa nie obsługuje jeszcze kolejki offline.".into());
    }
    let mut connection = crate::storage::open(&provider.path)?;
    let transaction = connection
        .transaction()
        .map_err(|error| error.to_string())?;
    for member in members {
        let existing: Option<(String, String)> = transaction
            .query_row(
                "SELECT destination, state FROM offline_moves WHERE thread_id = ?1",
                [&member],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
            .map_err(|error| error.to_string())?;
        if let Some((target, state)) = existing {
            if token.is_none() && target == destination && state == "pending" {
                continue;
            }
            return Err("Najpierw rozwiąż oczekujące przeniesienie rozmowy.".into());
        }
        transaction
            .execute(
                "INSERT INTO offline_moves (thread_id, destination, undo_token, not_before)
                 VALUES (?1, ?2, ?3, ?4)",
                params![member, destination, token, not_before],
            )
            .map_err(|error| error.to_string())?;
    }
    transaction.commit().map_err(|error| error.to_string())
}

pub fn undo_move(provider: &ImapSmtpProvider, token: &str) -> Result<(), String> {
    let mut connection = crate::storage::open(&provider.path)?;
    let transaction = connection
        .transaction()
        .map_err(|error| error.to_string())?;
    let unavailable: bool = transaction
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM offline_moves WHERE undo_token = ?1
             AND (state != 'pending' OR not_before <= ?2))",
            params![token, chrono::Utc::now().timestamp()],
            |row| row.get(0),
        )
        .map_err(|error| error.to_string())?;
    if unavailable {
        return Err("Czas na cofnięcie minął. Sprawdź folder docelowy.".into());
    }
    let removed = transaction
        .execute("DELETE FROM offline_moves WHERE undo_token = ?1", [token])
        .map_err(|error| error.to_string())?;
    if removed == 0 {
        return Err("Tej operacji nie można już cofnąć.".into());
    }
    transaction.commit().map_err(|error| error.to_string())
}

pub fn status(provider: &ImapSmtpProvider) -> Result<QueueStatus, String> {
    let connection = crate::storage::open(&provider.path)?;
    let (pending, blocked, error) = connection
        .query_row(
            "SELECT count(CASE WHEN state IN ('pending', 'running') THEN 1 END),
                    count(CASE WHEN state = 'blocked' THEN 1 END), max(error)
             FROM (
                 SELECT state, error FROM offline_flags
                 UNION ALL
                 SELECT state, error FROM offline_moves
             )",
            [],
            |row| {
                Ok((
                    row.get::<_, i64>(0)? as usize,
                    row.get::<_, i64>(1)? as usize,
                    row.get(2)?,
                ))
            },
        )
        .map_err(|error| error.to_string())?;
    let mut statement = connection
        .prepare("SELECT thread_id FROM offline_moves")
        .map_err(|error| error.to_string())?;
    let rows = statement
        .query_map([], |row| row.get(0))
        .map_err(|error| error.to_string())?;
    let thread_ids = rows
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| error.to_string())?;
    Ok(QueueStatus {
        pending,
        blocked,
        error,
        thread_ids,
    })
}

pub fn ensure_no_flags(provider: &ImapSmtpProvider, id: &str) -> Result<(), String> {
    let members = provider.conversation_members(id, true)?;
    let connection = crate::storage::open(&provider.path)?;
    for member in members {
        let exists: bool = connection
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM offline_flags WHERE thread_id = ?1
                 UNION ALL SELECT 1 FROM offline_moves WHERE thread_id = ?1)",
                [&member],
                |row| row.get(0),
            )
            .map_err(|error| error.to_string())?;
        if exists {
            return Err("Najpierw zsynchronizuj lub rozwiąż operacje offline tej rozmowy.".into());
        }
    }
    Ok(())
}

fn process_flags(provider: &ImapSmtpProvider) -> Result<(), String> {
    let connection = crate::storage::open(&provider.path)?;
    let operations = {
        let mut statement = connection
            .prepare(
                "SELECT thread_id, kind, value, revision FROM offline_flags
                 WHERE state = 'pending' ORDER BY rowid LIMIT 100",
            )
            .map_err(|error| error.to_string())?;
        let rows = statement
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, bool>(2)?,
                    row.get::<_, i64>(3)?,
                ))
            })
            .map_err(|error| error.to_string())?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(|error| error.to_string())?
    };
    drop(connection);
    for (id, kind, value, revision) in operations {
        let result = provider.apply_offline_flag(&id, &kind, value);
        let connection = crate::storage::open(&provider.path)?;
        match result {
            Ok(()) => {
                connection
                    .execute(
                        "DELETE FROM offline_flags WHERE thread_id = ?1 AND kind = ?2
                         AND revision = ?3",
                        params![id, kind, revision],
                    )
                    .map_err(|error| error.to_string())?;
            }
            Err(error) => {
                let state = if error.starts_with("Konflikt:") {
                    "blocked"
                } else {
                    "pending"
                };
                connection
                    .execute(
                        "UPDATE offline_flags SET state = ?1, error = ?2
                         WHERE thread_id = ?3 AND kind = ?4 AND revision = ?5",
                        params![state, error, id, kind, revision],
                    )
                    .map_err(|error| error.to_string())?;
                if state == "pending" {
                    return Err(error);
                }
            }
        }
    }
    Ok(())
}

pub fn process(provider: &ImapSmtpProvider) -> Result<(), String> {
    recover_interrupted(&provider.path)?;
    process_flags(provider)?;
    let connection = crate::storage::open(&provider.path)?;
    let flags_left: bool = connection
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM offline_flags WHERE state = 'pending')",
            [],
            |row| row.get(0),
        )
        .map_err(|error| error.to_string())?;
    if flags_left {
        return Ok(());
    }
    let operations = {
        let mut statement = connection
            .prepare(
                "SELECT thread_id, destination FROM offline_moves
                 WHERE state = 'pending' AND not_before <= unixepoch() ORDER BY rowid LIMIT 25",
            )
            .map_err(|error| error.to_string())?;
        let rows = statement
            .query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })
            .map_err(|error| error.to_string())?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(|error| error.to_string())?
    };
    drop(connection);
    for (id, destination) in operations {
        let connection = crate::storage::open(&provider.path)?;
        let blocked_flag: bool = connection
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM offline_flags
                 WHERE thread_id = ?1 AND state = 'blocked')",
                [&id],
                |row| row.get(0),
            )
            .map_err(|error| error.to_string())?;
        if blocked_flag {
            connection
                .execute(
                    "UPDATE offline_moves SET state = 'blocked',
                     error = 'Najpierw rozwiąż konflikt flagi tej wiadomości.'
                     WHERE thread_id = ?1",
                    [&id],
                )
                .map_err(|error| error.to_string())?;
            continue;
        }
        drop(connection);
        let result = provider.apply_offline_move(&id, &destination, || {
            let connection = crate::storage::open(&provider.path)?;
            let changed = connection
                .execute(
                    "UPDATE offline_moves SET state = 'running', error = NULL
                     WHERE thread_id = ?1 AND state = 'pending'",
                    [&id],
                )
                .map_err(|error| error.to_string())?;
            if changed != 1 {
                return Err("Operacja została zmieniona.".into());
            }
            Ok(())
        });
        let mut connection = crate::storage::open(&provider.path)?;
        match result {
            Ok(()) => {
                connection
                    .execute_batch("PRAGMA foreign_keys = ON;")
                    .map_err(|error| error.to_string())?;
                let transaction = connection
                    .transaction()
                    .map_err(|error| error.to_string())?;
                transaction
                    .execute("DELETE FROM thread_search WHERE id = ?1", [&id])
                    .map_err(|error| error.to_string())?;
                transaction
                    .execute("DELETE FROM threads WHERE id = ?1", [&id])
                    .map_err(|error| error.to_string())?;
                transaction
                    .execute("DELETE FROM offline_moves WHERE thread_id = ?1", [&id])
                    .map_err(|error| error.to_string())?;
                transaction.commit().map_err(|error| error.to_string())?;
            }
            Err(error) => {
                let state: String = connection
                    .query_row(
                        "SELECT state FROM offline_moves WHERE thread_id = ?1",
                        [&id],
                        |row| row.get(0),
                    )
                    .map_err(|error| error.to_string())?;
                let uncertain = state == "running";
                let blocked = uncertain || error.starts_with("Konflikt:");
                let message = if uncertain {
                    format!(
                        "Nieznany wynik przeniesienia. Sprawdź foldery przed odrzuceniem: {error}"
                    )
                } else {
                    error.clone()
                };
                connection
                    .execute(
                        "UPDATE offline_moves SET state = ?1, error = ?2 WHERE thread_id = ?3",
                        params![if blocked { "blocked" } else { "pending" }, message, id],
                    )
                    .map_err(|error| error.to_string())?;
                if !blocked {
                    return Err(error);
                }
            }
        }
    }
    Ok(())
}

pub fn recover_interrupted(path: &std::path::Path) -> Result<(), String> {
    let connection = crate::storage::open(path)?;
    connection
        .execute(
            "UPDATE offline_moves SET state = 'blocked',
             error = 'Przerwano przeniesienie. Sprawdź foldery przed odrzuceniem.'
             WHERE state = 'running'",
            [],
        )
        .map_err(|error| error.to_string())?;
    Ok(())
}

pub fn restore_pending(provider: &ImapSmtpProvider) -> Result<(), String> {
    let mut connection = crate::storage::open(&provider.path)?;
    let transaction = connection
        .transaction()
        .map_err(|error| error.to_string())?;
    let operations = {
        let mut statement = transaction
            .prepare("SELECT thread_id, kind, value FROM offline_flags WHERE state = 'pending'")
            .map_err(|error| error.to_string())?;
        let rows = statement
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, bool>(2)?,
                ))
            })
            .map_err(|error| error.to_string())?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(|error| error.to_string())?
    };
    for (id, kind, value) in operations {
        update_cache(&transaction, &id, &kind, value)?;
    }
    transaction.commit().map_err(|error| error.to_string())
}

pub fn discard_blocked(provider: &ImapSmtpProvider) -> Result<(), String> {
    let mut connection = crate::storage::open(&provider.path)?;
    let transaction = connection
        .transaction()
        .map_err(|error| error.to_string())?;
    let operations = {
        let mut statement = transaction
            .prepare(
                "SELECT thread_id, kind, original_value FROM offline_flags WHERE state = 'blocked'",
            )
            .map_err(|error| error.to_string())?;
        let rows = statement
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, bool>(2)?,
                ))
            })
            .map_err(|error| error.to_string())?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(|error| error.to_string())?
    };
    for (id, kind, value) in operations {
        update_cache(&transaction, &id, &kind, value)?;
    }
    transaction
        .execute("DELETE FROM offline_flags WHERE state = 'blocked'", [])
        .map_err(|error| error.to_string())?;
    transaction
        .execute("DELETE FROM offline_moves WHERE state = 'blocked'", [])
        .map_err(|error| error.to_string())?;
    transaction.commit().map_err(|error| error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::providers::AccountConfig;

    #[test]
    fn queue_persists_coalesces_and_restores_flags() {
        let directory = std::env::temp_dir().join(format!(
            "goshawk-offline-{}",
            chrono::Local::now()
                .timestamp_nanos_opt()
                .unwrap_or_default()
        ));
        std::fs::create_dir_all(&directory).unwrap();
        let path = directory.join("mail.sqlite3");
        crate::db::initialize_cache(&path).unwrap();
        let connection = crate::storage::open(&path).unwrap();
        connection
            .execute(
                "INSERT INTO threads
                 (id, folder, sender, sender_email, initials, color, subject, preview,
                  body_html, received_at, time_label, unread, flagged)
                 VALUES ('imap-inbox-42-7', 'inbox', '', '', '', '', '', '', '', '', '', 1, 0)",
                [],
            )
            .unwrap();
        drop(connection);
        let provider = ImapSmtpProvider::new(
            AccountConfig {
                id: "test".into(),
                email: "test@example.org".into(),
                imap_host: "localhost".into(),
                imap_port: 993,
                smtp_host: "localhost".into(),
                smtp_port: 465,
                smtp_starttls: false,
                google_oauth: false,
            },
            path.clone(),
        );
        enqueue(&provider, "imap-inbox-42-7", "unread", false).unwrap();
        enqueue(&provider, "imap-inbox-42-7", "unread", true).unwrap();
        enqueue(&provider, "imap-inbox-42-7", "flagged", true).unwrap();
        assert_eq!(status(&provider).unwrap().pending, 2);
        assert!(ensure_no_flags(&provider, "imap-inbox-42-7").is_err());
        let connection = crate::storage::open(&path).unwrap();
        let revision: i64 = connection
            .query_row(
                "SELECT revision FROM offline_flags WHERE kind = 'unread'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(revision, 2);
        connection
            .execute("UPDATE threads SET flagged = 0", [])
            .unwrap();
        drop(connection);
        restore_pending(&provider).unwrap();
        let connection = crate::storage::open(&path).unwrap();
        let flagged: bool = connection
            .query_row("SELECT flagged FROM threads", [], |row| row.get(0))
            .unwrap();
        assert!(flagged);
        connection
            .execute("UPDATE offline_flags SET state = 'blocked'", [])
            .unwrap();
        drop(connection);
        assert_eq!(status(&provider).unwrap().blocked, 2);
        discard_blocked(&provider).unwrap();
        assert_eq!(status(&provider).unwrap().blocked, 0);
        enqueue_move(&provider, "imap-inbox-42-7", "deleted").unwrap();
        enqueue_move(&provider, "imap-inbox-42-7", "deleted").unwrap();
        assert!(enqueue_move(&provider, "imap-inbox-42-7", "archive").is_err());
        assert!(enqueue(&provider, "imap-inbox-42-7", "flagged", true).is_err());
        assert_eq!(status(&provider).unwrap().pending, 1);
        let connection = crate::storage::open(&path).unwrap();
        connection
            .execute("UPDATE offline_moves SET state = 'running'", [])
            .unwrap();
        drop(connection);
        recover_interrupted(&path).unwrap();
        assert_eq!(status(&provider).unwrap().blocked, 1);
        discard_blocked(&provider).unwrap();
        assert_eq!(status(&provider).unwrap().blocked, 0);
        enqueue_move_with_undo(
            &provider,
            "imap-inbox-42-7",
            "archive",
            Some("test-undo"),
            chrono::Utc::now().timestamp() + 8,
        )
        .unwrap();
        assert!(undo_move(&provider, "wrong-token").is_err());
        undo_move(&provider, "test-undo").unwrap();
        assert_eq!(status(&provider).unwrap().pending, 0);
        std::fs::remove_dir_all(directory).unwrap();
    }
}
