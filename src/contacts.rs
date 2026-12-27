use lettre::Address;
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Contact {
    pub id: String,
    pub name: String,
    pub email: String,
    pub phone: String,
    pub notes: String,
}

pub struct ContactStore {
    path: PathBuf,
}

impl ContactStore {
    pub fn new(path: PathBuf) -> Result<Self, String> {
        let connection = crate::storage::open(&path)?;
        connection
            .execute_batch(
                "CREATE TABLE IF NOT EXISTS contacts (
                id TEXT PRIMARY KEY,
                name TEXT NOT NULL,
                email TEXT NOT NULL,
                email_key TEXT NOT NULL UNIQUE,
                phone TEXT NOT NULL,
                notes TEXT NOT NULL
            );
            CREATE TABLE IF NOT EXISTS recipient_history (
                account_id TEXT NOT NULL,
                email_key TEXT NOT NULL,
                email TEXT NOT NULL,
                name TEXT NOT NULL,
                last_used INTEGER NOT NULL,
                PRIMARY KEY (account_id, email_key)
            );",
            )
            .map_err(|error| error.to_string())?;
        Ok(Self { path })
    }

    fn connect(&self) -> Result<Connection, String> {
        crate::storage::open(&self.path)
    }

    pub fn remember(
        &self,
        account_id: &str,
        recipients: &[lettre::message::Mailbox],
    ) -> Result<(), String> {
        let mut connection = self.connect()?;
        let transaction = connection
            .transaction()
            .map_err(|error| error.to_string())?;
        let now = chrono::Utc::now().timestamp();
        for recipient in recipients {
            let email = recipient.email.to_string();
            let name = recipient.name.as_deref().unwrap_or(&email);
            transaction
                .execute(
                    "INSERT INTO recipient_history (account_id,email_key,email,name,last_used)
                     VALUES (?1,?2,?3,?4,?5)
                     ON CONFLICT(account_id,email_key) DO UPDATE SET
                       email=excluded.email, name=excluded.name, last_used=excluded.last_used",
                    params![account_id, email.to_lowercase(), email, name, now],
                )
                .map_err(|error| error.to_string())?;
        }
        transaction.commit().map_err(|error| error.to_string())
    }

    pub fn recipient_history(&self, account_id: &str) -> Result<Vec<Contact>, String> {
        let connection = self.connect()?;
        let mut statement = connection
            .prepare(
                "SELECT email,name FROM recipient_history WHERE account_id=?1
                 ORDER BY last_used DESC LIMIT 500",
            )
            .map_err(|error| error.to_string())?;
        let rows = statement
            .query_map([account_id], |row| {
                let email: String = row.get(0)?;
                Ok(Contact {
                    id: format!("history:{email}"),
                    name: row.get(1)?,
                    email,
                    phone: String::new(),
                    notes: String::new(),
                })
            })
            .map_err(|error| error.to_string())?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(|error| error.to_string())
    }

    pub fn clear_recipient_history(&self, account_id: &str) -> Result<(), String> {
        self.connect()?
            .execute(
                "DELETE FROM recipient_history WHERE account_id=?1",
                [account_id],
            )
            .map_err(|error| error.to_string())?;
        Ok(())
    }

    pub fn list(&self, query: &str) -> Result<Vec<Contact>, String> {
        let connection = self.connect()?;
        let mut statement = connection
            .prepare(
                "SELECT id,name,email,phone,notes FROM contacts ORDER BY name COLLATE NOCASE,email",
            )
            .map_err(|error| error.to_string())?;
        let rows = statement
            .query_map([], |row| {
                Ok(Contact {
                    id: row.get(0)?,
                    name: row.get(1)?,
                    email: row.get(2)?,
                    phone: row.get(3)?,
                    notes: row.get(4)?,
                })
            })
            .map_err(|error| error.to_string())?;
        let query = query.trim().to_lowercase();
        let mut contacts = Vec::new();
        for row in rows {
            let contact = row.map_err(|error| error.to_string())?;
            if query.is_empty()
                || contact.name.to_lowercase().contains(&query)
                || contact.email.to_lowercase().contains(&query)
                || contact.phone.contains(&query)
            {
                contacts.push(contact);
            }
        }
        Ok(contacts)
    }

    pub fn save(&self, contact: Contact) -> Result<Contact, String> {
        let name = contact.name.trim().to_owned();
        let email = contact.email.trim().to_owned();
        if email.parse::<Address>().is_err() || email.contains(['\r', '\n']) {
            return Err("Podaj poprawny adres e-mail.".into());
        }
        if name.is_empty() || name.chars().count() > 200 {
            return Err("Podaj nazwę kontaktu do 200 znaków.".into());
        }
        let connection = self.connect()?;
        let email_key = email.to_lowercase();
        let duplicate: Option<String> = connection
            .query_row(
                "SELECT id FROM contacts WHERE email_key=?1",
                [&email_key],
                |row| row.get(0),
            )
            .optional()
            .map_err(|error| error.to_string())?;
        if duplicate.as_ref().is_some_and(|id| id != &contact.id) {
            return Err("Kontakt z tym adresem już istnieje.".into());
        }
        let id = if contact.id.is_empty() {
            connection
                .query_row(
                    "INSERT INTO contacts (id,name,email,email_key,phone,notes)
                 VALUES (lower(hex(randomblob(16))),?1,?2,?3,?4,?5) RETURNING id",
                    params![
                        name,
                        email,
                        email_key,
                        contact.phone.trim(),
                        contact.notes.trim()
                    ],
                    |row| row.get::<_, String>(0),
                )
                .map_err(|error| error.to_string())?
        } else {
            let changed = connection.execute(
                "UPDATE contacts SET name=?1,email=?2,email_key=?3,phone=?4,notes=?5 WHERE id=?6",
                params![name, email, email_key, contact.phone.trim(), contact.notes.trim(), contact.id],
            ).map_err(|error| error.to_string())?;
            if changed == 0 {
                return Err("Nie znaleziono kontaktu.".into());
            }
            contact.id
        };
        Ok(Contact {
            id,
            name,
            email,
            phone: contact.phone.trim().into(),
            notes: contact.notes.trim().into(),
        })
    }

    pub fn delete(&self, id: &str) -> Result<(), String> {
        let changed = self
            .connect()?
            .execute("DELETE FROM contacts WHERE id=?1", [id])
            .map_err(|error| error.to_string())?;
        if changed == 0 {
            return Err("Nie znaleziono kontaktu.".into());
        }
        Ok(())
    }

    pub fn import_vcard(&self, text: &str) -> Result<(usize, usize), String> {
        let cards = parse_vcards(text)?;
        let mut imported = 0;
        let mut skipped = 0;
        for contact in cards {
            match self.save(contact) {
                Ok(_) => imported += 1,
                Err(error) if error == "Kontakt z tym adresem już istnieje." => skipped += 1,
                Err(error) => return Err(format!("Zaimportowano {imported} kontaktów. {error}")),
            }
        }
        Ok((imported, skipped))
    }

    pub fn export_vcard(&self) -> Result<String, String> {
        let mut result = String::new();
        for contact in self.list("")? {
            result.push_str("BEGIN:VCARD\r\nVERSION:4.0\r\n");
            append_line(&mut result, &format!("FN:{}", escape(&contact.name)));
            append_line(&mut result, &format!("N:{};;;;", escape(&contact.name)));
            append_line(&mut result, &format!("EMAIL:{}", escape(&contact.email)));
            if !contact.phone.is_empty() {
                append_line(
                    &mut result,
                    &format!("TEL;VALUE=text:{}", escape(&contact.phone)),
                );
            }
            if !contact.notes.is_empty() {
                append_line(&mut result, &format!("NOTE:{}", escape(&contact.notes)));
            }
            result.push_str("END:VCARD\r\n");
        }
        Ok(result)
    }
}

fn escape(value: &str) -> String {
    value
        .replace('\\', "\\\\")
        .replace('\r', "")
        .replace('\n', "\\n")
        .replace(';', "\\;")
        .replace(',', "\\,")
}

fn unescape(value: &str) -> String {
    let mut result = String::new();
    let mut characters = value.chars();
    while let Some(character) = characters.next() {
        if character == '\\' {
            if let Some(next) = characters.next() {
                result.push(if next == 'n' || next == 'N' {
                    '\n'
                } else {
                    next
                });
            }
        } else {
            result.push(character);
        }
    }
    result
}

fn append_line(output: &mut String, line: &str) {
    let mut length = 0;
    for character in line.chars() {
        if length + character.len_utf8() > 75 {
            output.push_str("\r\n ");
            length = 1;
        }
        output.push(character);
        length += character.len_utf8();
    }
    output.push_str("\r\n");
}

fn parse_vcards(text: &str) -> Result<Vec<Contact>, String> {
    let mut lines: Vec<String> = Vec::new();
    for line in text.trim_start_matches('\u{feff}').lines() {
        if line.starts_with([' ', '\t']) {
            if let Some(previous) = lines.last_mut() {
                previous.push_str(&line[1..]);
            }
        } else {
            lines.push(line.trim_end_matches('\r').to_owned());
        }
    }
    let mut cards = Vec::new();
    let mut current: Option<Contact> = None;
    for line in lines {
        if line.eq_ignore_ascii_case("BEGIN:VCARD") {
            current = Some(Contact {
                id: String::new(),
                name: String::new(),
                email: String::new(),
                phone: String::new(),
                notes: String::new(),
            });
        } else if line.eq_ignore_ascii_case("END:VCARD") {
            if let Some(mut contact) = current.take() {
                if contact.name.is_empty() {
                    contact.name = contact.email.clone();
                }
                if contact.email.parse::<Address>().is_err() {
                    return Err("Karta vCard nie zawiera poprawnego adresu e-mail.".into());
                }
                cards.push(contact);
            }
        } else if let Some(contact) = current.as_mut() {
            let Some((property, value)) = line.split_once(':') else {
                continue;
            };
            let property = property
                .split(';')
                .next()
                .unwrap_or_default()
                .rsplit('.')
                .next()
                .unwrap_or_default()
                .to_ascii_uppercase();
            let value = unescape(value);
            match property.as_str() {
                "FN" => contact.name = value,
                "EMAIL" if contact.email.is_empty() => contact.email = value,
                "TEL" if contact.phone.is_empty() => {
                    contact.phone = value.strip_prefix("tel:").unwrap_or(&value).into();
                }
                "NOTE" => contact.notes = value,
                _ => {}
            }
        }
    }
    if current.is_some() || cards.is_empty() {
        return Err("Nie znaleziono pełnych kart vCard.".into());
    }
    Ok(cards)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn test_store() -> (ContactStore, PathBuf) {
        let timestamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "goshawk-contacts-{}-{timestamp}.sqlite3",
            std::process::id()
        ));
        let store = ContactStore::new(path.clone()).expect("create store");
        (store, path)
    }

    fn sample_contact() -> Contact {
        Contact {
            id: String::new(),
            name: "Łucja, Nowak".into(),
            email: "lucja@example.org".into(),
            phone: "+48 123 456 789".into(),
            notes: "Pierwsza linia\nDruga; linia".into(),
        }
    }

    #[test]
    fn recipient_history_is_deduplicated_and_scoped_to_account() {
        let (store, path) = test_store();
        let first = crate::recipients::parse("Anna <anna@example.org>").unwrap();
        let duplicate = crate::recipients::parse("ANNA@example.org").unwrap();
        store.remember("account-a", &first).unwrap();
        store.remember("account-a", &duplicate).unwrap();
        store.remember("account-b", &first).unwrap();
        assert_eq!(store.recipient_history("account-a").unwrap().len(), 1);
        store.clear_recipient_history("account-a").unwrap();
        assert!(store.recipient_history("account-a").unwrap().is_empty());
        assert_eq!(store.recipient_history("account-b").unwrap().len(), 1);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn contact_crud_and_duplicate_addresses() {
        let (store, path) = test_store();
        let saved = store.save(sample_contact()).expect("save");
        assert_eq!(store.list("ŁUCJA").expect("search").len(), 1);

        let mut duplicate = sample_contact();
        duplicate.email = "LUCJA@example.org".into();
        assert!(store.save(duplicate).is_err());

        let mut updated = saved.clone();
        updated.name = "Łucja Nowak".into();
        store.save(updated).expect("update");

        let reopened = ContactStore::new(path.clone()).expect("reopen");
        assert_eq!(reopened.list("").expect("list")[0].name, "Łucja Nowak");
        reopened.delete(&saved.id).expect("delete");
        assert!(reopened.list("").expect("list").is_empty());
        std::fs::remove_file(path).expect("remove test database");
    }

    #[test]
    fn vcard_round_trip_and_duplicate_import() {
        let (source, source_path) = test_store();
        let mut contact = sample_contact();
        contact.name = "Ł".repeat(90);
        source.save(contact.clone()).expect("save");
        let text = source.export_vcard().expect("export");

        let (destination, destination_path) = test_store();
        assert_eq!(destination.import_vcard(&text).expect("import"), (1, 0));
        assert_eq!(
            destination.import_vcard(&text).expect("repeat import"),
            (0, 1)
        );
        let imported = destination.list("").expect("list").remove(0);
        assert_eq!(imported.name, contact.name);
        assert_eq!(imported.email, contact.email);
        assert_eq!(imported.phone, contact.phone);
        assert_eq!(imported.notes, contact.notes);

        std::fs::remove_file(source_path).expect("remove source database");
        std::fs::remove_file(destination_path).expect("remove destination database");
    }
}
