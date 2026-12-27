use crate::providers::{ImapSmtpProvider, InboxNotice};
use rusqlite::{params, Connection};
use serde::{Deserialize, Serialize};

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MailRule {
    pub id: String,
    pub field: String,
    pub contains: String,
    pub destination: String,
    pub enabled: bool,
}

fn connection(provider: &ImapSmtpProvider) -> Result<Connection, String> {
    let connection = crate::storage::open(&provider.path)?;
    connection
        .execute_batch(
            "CREATE TABLE IF NOT EXISTS mail_rules (
                id TEXT PRIMARY KEY,
                field TEXT NOT NULL,
                needle TEXT NOT NULL,
                destination TEXT NOT NULL,
                enabled INTEGER NOT NULL
            );",
        )
        .map_err(|error| error.to_string())?;
    Ok(connection)
}

pub fn list(provider: &ImapSmtpProvider) -> Result<Vec<MailRule>, String> {
    let connection = connection(provider)?;
    let mut statement = connection
        .prepare("SELECT id, field, needle, destination, enabled FROM mail_rules ORDER BY rowid")
        .map_err(|error| error.to_string())?;
    let rows = statement
        .query_map([], |row| {
            Ok(MailRule {
                id: row.get(0)?,
                field: row.get(1)?,
                contains: row.get(2)?,
                destination: row.get(3)?,
                enabled: row.get(4)?,
            })
        })
        .map_err(|error| error.to_string())?;
    rows.collect::<Result<Vec<_>, _>>()
        .map_err(|error| error.to_string())
}

pub fn save(provider: &ImapSmtpProvider, mut rule: MailRule) -> Result<(), String> {
    rule.contains = rule.contains.trim().to_owned();
    if !valid_rule(&rule) {
        return Err("Podaj warunek i obsługiwany folder docelowy.".into());
    }
    if rule.id.is_empty() {
        let mut bytes = [0u8; 16];
        getrandom::fill(&mut bytes).map_err(|error| error.to_string())?;
        rule.id = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
    }
    connection(provider)?
        .execute(
            "INSERT INTO mail_rules (id, field, needle, destination, enabled)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(id) DO UPDATE SET field=excluded.field, needle=excluded.needle,
             destination=excluded.destination, enabled=excluded.enabled",
            params![
                rule.id,
                rule.field,
                rule.contains,
                rule.destination,
                rule.enabled
            ],
        )
        .map_err(|error| error.to_string())?;
    Ok(())
}

pub fn delete(provider: &ImapSmtpProvider, id: &str) -> Result<(), String> {
    connection(provider)?
        .execute("DELETE FROM mail_rules WHERE id = ?1", [id])
        .map_err(|error| error.to_string())?;
    Ok(())
}

fn valid_rule(rule: &MailRule) -> bool {
    ["sender", "subject"].contains(&rule.field.as_str())
        && !rule.contains.is_empty()
        && rule.contains.chars().count() <= 200
        && ["archive", "junk"].contains(&rule.destination.as_str())
}

fn matches(rule: &MailRule, notice: &InboxNotice) -> bool {
    if !rule.enabled || !valid_rule(rule) {
        return false;
    }
    let value = match rule.field.as_str() {
        "sender" => &notice.sender_email,
        "subject" => &notice.subject,
        _ => return false,
    };
    value.to_lowercase().contains(&rule.contains.to_lowercase())
}

pub fn apply(provider: &ImapSmtpProvider, notices: &[InboxNotice]) -> Result<(), String> {
    let rules = list(provider)?;
    for notice in notices {
        if let Some(rule) = rules.iter().find(|rule| matches(rule, notice)) {
            crate::offline::enqueue_move(provider, &notice.id, &rule.destination)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::providers::AccountConfig;

    #[test]
    fn rules_persist_and_can_be_disabled_and_deleted() {
        let path = std::env::temp_dir().join(format!(
            "goshawk-rules-{}.sqlite3",
            chrono::Utc::now().timestamp_nanos_opt().unwrap_or_default()
        ));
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
        let rule = MailRule {
            id: String::new(),
            field: "sender".into(),
            contains: "  example.org  ".into(),
            destination: "archive".into(),
            enabled: true,
        };
        save(&provider, rule).unwrap();
        let mut stored = list(&provider).unwrap().remove(0);
        assert_eq!(stored.contains, "example.org");
        stored.enabled = false;
        save(&provider, stored.clone()).unwrap();
        assert!(!list(&provider).unwrap()[0].enabled);
        delete(&provider, &stored.id).unwrap();
        assert!(list(&provider).unwrap().is_empty());
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn matches_only_enabled_valid_rules() {
        let mut rule = MailRule {
            id: String::new(),
            field: "subject".into(),
            contains: "Faktura".into(),
            destination: "archive".into(),
            enabled: true,
        };
        let notice = InboxNotice {
            id: "imap-inbox-1-2".into(),
            sender: "Test".into(),
            sender_email: "test@example.org".into(),
            subject: "Nowa faktura".into(),
            received_at: String::new(),
        };
        assert!(matches(&rule, &notice));
        rule.enabled = false;
        assert!(!matches(&rule, &notice));
        rule.enabled = true;
        rule.destination = "deleted".into();
        assert!(!matches(&rule, &notice));
    }
}
