//! Lokalne kategorie i przypomnienia. Etykiety Gmail pozostają u dostawcy.

use crate::providers::{MailCategory, MailThread};
use rusqlite::{params, Connection};
use std::collections::HashSet;
use std::path::Path;

fn priority_keys(id: &str, identities: &std::collections::HashMap<String, String>) -> Vec<String> {
    let mut keys = vec![format!("local:{id}")];
    if let Some(message_id) = identities.get(id).filter(|value| !value.is_empty()) {
        keys.push(format!("message:{message_id}"));
    }
    keys
}

pub fn set_priority(path: &Path, id: &str, priority: bool) -> Result<(), String> {
    let mut connection = crate::storage::open(path)?;
    let in_inbox: bool = connection
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM threads WHERE id = ?1 AND folder = 'inbox')",
            [id],
            |row| row.get(0),
        )
        .map_err(|error| error.to_string())?;
    if !in_inbox {
        return Err("Rozmowa nie znajduje się w Odebranych.".into());
    }
    let groups = crate::providers::threads::groups(&connection)?;
    let identities = crate::providers::threads::identities(&connection)?;
    let members = groups
        .get(id)
        .map(|group| group.to_vec())
        .unwrap_or_else(|| vec![id.to_owned()]);
    let transaction = connection
        .transaction()
        .map_err(|error| error.to_string())?;
    for member in members {
        for key in priority_keys(&member, &identities) {
            if priority {
                transaction
                    .execute("INSERT OR IGNORE INTO local_priorities VALUES (?1)", [key])
                    .map_err(|error| error.to_string())?;
            } else {
                transaction
                    .execute("DELETE FROM local_priorities WHERE message_key = ?1", [key])
                    .map_err(|error| error.to_string())?;
            }
        }
    }
    transaction.commit().map_err(|error| error.to_string())
}

fn decorate_priorities(connection: &Connection, threads: &mut [MailThread]) -> Result<(), String> {
    let mut statement = connection
        .prepare("SELECT message_key FROM local_priorities")
        .map_err(|error| error.to_string())?;
    let priorities = statement
        .query_map([], |row| row.get::<_, String>(0))
        .map_err(|error| error.to_string())?
        .collect::<Result<HashSet<_>, _>>()
        .map_err(|error| error.to_string())?;
    if priorities.is_empty() {
        for thread in threads {
            thread.focused = false;
        }
        return Ok(());
    }

    let groups = crate::providers::threads::groups(connection)?;
    let identities = crate::providers::threads::identities(connection)?;
    for thread in threads {
        let members = groups.get(&thread.id);
        let is_priority = |id: &str| {
            priority_keys(id, &identities)
                .iter()
                .any(|key| priorities.contains(key))
        };
        thread.focused = is_priority(&thread.id)
            || members.is_some_and(|group| group.iter().any(|id| is_priority(id)));
    }
    Ok(())
}

pub fn create_category(path: &Path, name: &str, color: &str) -> Result<(), String> {
    let (name, color) = validate_category(name, color)?;
    let id = format!(
        "local-cat:{}",
        chrono::Utc::now().timestamp_nanos_opt().unwrap_or_default()
    );
    crate::storage::open(path)?
        .execute(
            "INSERT INTO local_categories (id, name, color) VALUES (?1, ?2, ?3)",
            params![id, name, color],
        )
        .map_err(|error| error.to_string())?;
    Ok(())
}

fn validate_category<'a>(name: &'a str, color: &'a str) -> Result<(&'a str, &'a str), String> {
    let name = name.trim();
    if name.is_empty() || name.chars().count() > 60 || name.chars().any(char::is_control) {
        return Err("Podaj nazwę kategorii do 60 znaków.".into());
    }
    if color.len() != 7
        || !color.starts_with('#')
        || !color[1..].bytes().all(|byte| byte.is_ascii_hexdigit())
    {
        return Err("Niepoprawny kolor kategorii.".into());
    }
    Ok((name, color))
}

pub fn update_category(path: &Path, id: &str, name: &str, color: &str) -> Result<(), String> {
    let (name, color) = validate_category(name, color)?;
    let changed = crate::storage::open(path)?
        .execute(
            "UPDATE local_categories SET name = ?1, color = ?2 WHERE id = ?3",
            params![name, color, id],
        )
        .map_err(|error| error.to_string())?;
    if changed == 0 {
        return Err("Nie znaleziono kategorii.".into());
    }
    Ok(())
}

pub fn delete_category(path: &Path, id: &str) -> Result<(), String> {
    let mut connection = crate::storage::open(path)?;
    let transaction = connection
        .transaction()
        .map_err(|error| error.to_string())?;
    transaction
        .execute(
            "DELETE FROM local_thread_categories WHERE category_id = ?1",
            [id],
        )
        .map_err(|error| error.to_string())?;
    let changed = transaction
        .execute("DELETE FROM local_categories WHERE id = ?1", [id])
        .map_err(|error| error.to_string())?;
    if changed == 0 {
        return Err("Nie znaleziono kategorii.".into());
    }
    transaction.commit().map_err(|error| error.to_string())?;
    Ok(())
}

pub fn categories(path: &Path) -> Result<Vec<MailCategory>, String> {
    let connection = crate::storage::open(path)?;
    let mut statement = connection
        .prepare("SELECT id, name, color FROM local_categories ORDER BY name")
        .map_err(|error| error.to_string())?;
    let rows = statement
        .query_map([], |row| {
            Ok(MailCategory {
                id: row.get(0)?,
                name: row.get(1)?,
                color: row.get(2)?,
            })
        })
        .map_err(|error| error.to_string())?;
    rows.collect::<Result<Vec<_>, _>>()
        .map_err(|error| error.to_string())
}

pub fn toggle_category(path: &Path, members: &[String], category: &str) -> Result<bool, String> {
    let mut connection = crate::storage::open(path)?;
    let transaction = connection
        .transaction()
        .map_err(|error| error.to_string())?;
    let exists: bool = transaction
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM local_categories WHERE id = ?1)",
            [category],
            |row| row.get(0),
        )
        .map_err(|error| error.to_string())?;
    if !exists || members.is_empty() {
        return Err("Nie znaleziono kategorii lub rozmowy.".into());
    }
    let mut active = false;
    for member in members {
        let found: bool = transaction
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM local_thread_categories
                 WHERE thread_id = ?1 AND category_id = ?2)",
                params![member, category],
                |row| row.get(0),
            )
            .map_err(|error| error.to_string())?;
        active |= found;
    }
    for member in members {
        if active {
            transaction
                .execute(
                    "DELETE FROM local_thread_categories WHERE thread_id = ?1 AND category_id = ?2",
                    params![member, category],
                )
                .map_err(|error| error.to_string())?;
        } else {
            transaction
                .execute(
                    "INSERT OR IGNORE INTO local_thread_categories VALUES (?1, ?2)",
                    params![member, category],
                )
                .map_err(|error| error.to_string())?;
        }
    }
    transaction.commit().map_err(|error| error.to_string())?;
    Ok(!active)
}

fn decorate(connection: &Connection, threads: &mut [MailThread]) -> Result<(), String> {
    let mut statement = connection
        .prepare(
            "SELECT c.id, c.name, c.color FROM local_categories c
             JOIN local_thread_categories t ON t.category_id = c.id WHERE t.thread_id = ?1",
        )
        .map_err(|error| error.to_string())?;
    for thread in threads {
        let rows = statement
            .query_map([&thread.id], |row| {
                Ok(MailCategory {
                    id: row.get(0)?,
                    name: row.get(1)?,
                    color: row.get(2)?,
                })
            })
            .map_err(|error| error.to_string())?;
        thread.categories.extend(
            rows.collect::<Result<Vec<_>, _>>()
                .map_err(|error| error.to_string())?,
        );
    }
    Ok(())
}

pub fn prepare_threads(
    path: &Path,
    threads: Vec<MailThread>,
    folder: &str,
    category: Option<&str>,
) -> Result<Vec<MailThread>, String> {
    let connection = crate::storage::open(path)?;
    let mut threads = threads;
    decorate(&connection, &mut threads)?;
    decorate_priorities(&connection, &mut threads)?;
    let now = chrono::Utc::now().timestamp();
    let mut statement = connection
        .prepare("SELECT due_at FROM mail_reminders WHERE thread_id = ?1")
        .map_err(|error| error.to_string())?;
    let mut pending = connection
        .prepare(
            "SELECT EXISTS(SELECT 1 FROM offline_moves
             WHERE thread_id = ?1 AND undo_token IS NOT NULL AND state = 'pending')",
        )
        .map_err(|error| error.to_string())?;
    let mut result = Vec::new();
    use rusqlite::OptionalExtension;
    for thread in threads {
        let moving: bool = pending
            .query_row([&thread.id], |row| row.get(0))
            .map_err(|error| error.to_string())?;
        if !folder.is_empty() && moving {
            continue;
        }
        let due: Option<i64> = statement
            .query_row([&thread.id], |row| row.get(0))
            .optional()
            .map_err(|error| error.to_string())?;
        let snoozed = due.is_some_and(|time| time > now);
        if (folder == "inbox" && snoozed) || (folder == "snoozed" && !snoozed) {
            continue;
        }
        if category.is_some_and(|id| !thread.categories.iter().any(|entry| entry.id == id)) {
            continue;
        }
        result.push(thread);
    }
    Ok(result)
}

pub fn set_reminder(path: &Path, members: &[String], due: Option<i64>) -> Result<(), String> {
    let now = chrono::Utc::now().timestamp();
    if due.is_some_and(|time| time <= now || time > now + 366 * 86400) {
        return Err("Wybierz przyszły termin w ciągu roku.".into());
    }
    let mut connection = crate::storage::open(path)?;
    let transaction = connection
        .transaction()
        .map_err(|error| error.to_string())?;
    for member in members {
        if let Some(time) = due {
            transaction
                .execute(
                    "INSERT INTO mail_reminders (thread_id, due_at, notified) VALUES (?1, ?2, 0)
                     ON CONFLICT(thread_id) DO UPDATE SET due_at = excluded.due_at, notified = 0",
                    params![member, time],
                )
                .map_err(|error| error.to_string())?;
        } else {
            transaction
                .execute("DELETE FROM mail_reminders WHERE thread_id = ?1", [member])
                .map_err(|error| error.to_string())?;
        }
    }
    transaction.commit().map_err(|error| error.to_string())
}

pub fn notify_due(path: &Path) -> Result<bool, String> {
    if !path.exists() {
        return Ok(false);
    }
    let mut connection = crate::storage::open(path)?;
    let transaction = connection
        .transaction()
        .map_err(|error| error.to_string())?;
    let subjects = {
        let mut statement = transaction
            .prepare(
                "SELECT DISTINCT t.subject FROM mail_reminders r
                 JOIN threads t ON t.id = r.thread_id
                 WHERE r.notified = 0 AND r.due_at <= ?1 AND t.folder = 'inbox'",
            )
            .map_err(|error| error.to_string())?;
        let rows = statement
            .query_map([chrono::Utc::now().timestamp()], |row| {
                row.get::<_, String>(0)
            })
            .map_err(|error| error.to_string())?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(|error| error.to_string())?
    };
    transaction
        .execute(
            "UPDATE mail_reminders SET notified = 1 WHERE due_at <= ?1 AND notified = 0",
            [chrono::Utc::now().timestamp()],
        )
        .map_err(|error| error.to_string())?;
    transaction.commit().map_err(|error| error.to_string())?;
    let any = !subjects.is_empty();
    for subject in subjects {
        let clean = crate::sync::notification_text(&subject, 120);
        let _ = notify_rust::Notification::new()
            .summary("Goshawk — przypomnienie o wiadomości")
            .body(&crate::sync::escape_notification_markup(&clean))
            .show();
    }
    Ok(any)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn priority_is_local_persistent_and_follows_conversation_headers() {
        use crate::providers::{DemoProvider, MailProvider};

        let path = std::env::temp_dir().join(format!(
            "goshawk-priority-{}.sqlite3",
            chrono::Utc::now().timestamp_nanos_opt().unwrap_or_default()
        ));
        crate::db::initialize(&path).unwrap();
        let connection = crate::storage::open(&path).unwrap();
        connection
            .execute_batch(
                "INSERT INTO imap_headers VALUES ('m-101', '<first@example.org>', '[]', '[]');
                 INSERT INTO imap_headers VALUES
                   ('m-102', '<second@example.org>', '[\"<first@example.org>\"]', '[]');",
            )
            .unwrap();
        drop(connection);
        set_priority(&path, "m-101", true).unwrap();

        let provider = DemoProvider::new(path.clone());
        let mut threads = provider
            .list_threads("inbox", "", None, &Default::default())
            .unwrap();
        decorate_priorities(&crate::storage::open(&path).unwrap(), &mut threads).unwrap();
        assert!(
            threads
                .iter()
                .find(|thread| thread.id == "m-101")
                .unwrap()
                .focused
        );
        assert!(
            threads
                .iter()
                .find(|thread| thread.id == "m-102")
                .unwrap()
                .focused
        );
        assert!(
            !threads
                .iter()
                .find(|thread| thread.id == "m-103")
                .unwrap()
                .focused
        );

        set_priority(&path, "m-102", false).unwrap();
        decorate_priorities(&crate::storage::open(&path).unwrap(), &mut threads).unwrap();
        assert!(threads.iter().all(|thread| !thread.focused));
        assert!(set_priority(&path, "missing", true).is_err());
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn local_categories_and_reminders_are_persistent() {
        let path = std::env::temp_dir().join(format!(
            "goshawk-tools-{}.sqlite3",
            chrono::Utc::now().timestamp_nanos_opt().unwrap_or_default()
        ));
        crate::db::initialize_cache(&path).unwrap();
        assert!(create_category(&path, "Faktury", "red").is_err());
        create_category(&path, "Faktury", "#3974dc").unwrap();
        let category = categories(&path).unwrap().remove(0);
        let members = vec!["imap-inbox-42-7".to_string()];
        assert!(toggle_category(&path, &members, &category.id).unwrap());
        update_category(&path, &category.id, "Praca", "#24905c").unwrap();
        let updated = categories(&path).unwrap().remove(0);
        assert_eq!(updated.name, "Praca");
        assert_eq!(updated.color, "#24905c");
        assert!(!toggle_category(&path, &members, &category.id).unwrap());
        assert!(toggle_category(&path, &members, &category.id).unwrap());
        delete_category(&path, &category.id).unwrap();
        assert!(categories(&path).unwrap().is_empty());
        assert!(toggle_category(&path, &members, &category.id).is_err());
        assert!(set_reminder(&path, &members, Some(1)).is_err());
        let due = chrono::Utc::now().timestamp() + 3600;
        set_reminder(&path, &members, Some(due)).unwrap();
        let connection = crate::storage::open(&path).unwrap();
        let stored: i64 = connection
            .query_row("SELECT due_at FROM mail_reminders", [], |row| row.get(0))
            .unwrap();
        assert_eq!(stored, due);
        drop(connection);
        set_reminder(&path, &members, None).unwrap();
        let _ = std::fs::remove_file(path);
    }
}
