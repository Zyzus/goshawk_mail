use rusqlite::Connection;
use std::collections::HashMap;
use std::sync::Arc;

#[derive(Clone, Debug, Default)]
pub struct Headers {
    pub message_id: String,
    pub in_reply_to: Vec<String>,
    pub references: Vec<String>,
}

// Akceptujemy wyłącznie identyfikatory w nawiasach ostrych bez znaków sterujących.
pub fn message_ids(value: &str) -> Vec<String> {
    let mut ids = Vec::new();
    let mut rest = value;
    while let Some(start) = rest.find('<') {
        rest = &rest[start + 1..];
        let Some(end) = rest.find('>') else { break };
        let candidate = &rest[..end];
        if candidate.contains('@')
            && !candidate.chars().any(|character| {
                character.is_whitespace() || character.is_control() || character == '<'
            })
        {
            ids.push(format!("<{candidate}>"));
        }
        rest = &rest[end + 1..];
    }
    ids
}

fn root(parents: &mut [usize], mut index: usize) -> usize {
    while parents[index] != index {
        let next = parents[index];
        parents[index] = parents[next];
        index = next;
    }
    index
}

// Łączymy także przez brakującego przodka, np. gdy dostępne są tylko dwie odpowiedzi.
pub fn groups(connection: &Connection) -> Result<HashMap<String, Arc<[String]>>, String> {
    let mut statement = connection
        .prepare("SELECT thread_id, message_id, in_reply_to, references_json FROM imap_headers")
        .map_err(|error| error.to_string())?;
    let rows = statement
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
            ))
        })
        .map_err(|error| error.to_string())?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| error.to_string())?;
    let mut parents: Vec<usize> = (0..rows.len()).collect();
    let mut seen: HashMap<String, usize> = HashMap::new();
    for (index, (_, message_id, reply, references)) in rows.iter().enumerate() {
        let reply_ids: Vec<String> = serde_json::from_str(reply).unwrap_or_default();
        let reference_ids: Vec<String> = serde_json::from_str(references).unwrap_or_default();
        let ids = message_ids(message_id)
            .into_iter()
            .chain(reply_ids)
            .chain(reference_ids);
        for id in ids {
            if let Some(previous) = seen.get(&id) {
                let left = root(&mut parents, index);
                let right = root(&mut parents, *previous);
                parents[left] = right;
            } else {
                seen.insert(id, index);
            }
        }
    }
    let mut components: HashMap<usize, Vec<String>> = HashMap::new();
    for (index, (id, _, _, _)) in rows.iter().enumerate() {
        let component = root(&mut parents, index);
        components.entry(component).or_default().push(id.clone());
    }
    let mut result = HashMap::new();
    for members in components.into_values() {
        let members: Arc<[String]> = members.into();
        for id in members.iter() {
            result.insert(id.clone(), members.clone());
        }
    }
    Ok(result)
}

pub fn identities(connection: &Connection) -> Result<HashMap<String, String>, String> {
    let mut statement = connection
        .prepare("SELECT thread_id, message_id FROM imap_headers")
        .map_err(|error| error.to_string())?;
    let rows = statement
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .map_err(|error| error.to_string())?
        .collect::<Result<HashMap<_, _>, _>>()
        .map_err(|error| error.to_string())?;
    Ok(rows)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_only_valid_message_ids() {
        assert_eq!(
            message_ids("junk <one@example.org> <bad id> <two@example.org>"),
            vec!["<one@example.org>", "<two@example.org>"]
        );
    }

    #[test]
    fn joins_transitive_references_without_parent_message() {
        let connection = Connection::open_in_memory().unwrap();
        connection
            .execute_batch(
                r#"CREATE TABLE imap_headers (
                thread_id TEXT, message_id TEXT, in_reply_to TEXT, references_json TEXT
             );
             INSERT INTO imap_headers VALUES
               ('a', '<a@x>', '[]', '["<missing@x>"]'),
               ('b', '<b@x>', '["<a@x>"]', '[]'),
               ('c', '<c@x>', '[]', '["<missing@x>"]'),
               ('d', '<d@x>', '[]', '[]');"#,
            )
            .unwrap();
        let groups = groups(&connection).unwrap();
        assert_eq!(groups["a"].len(), 3);
        assert_eq!(groups["d"].len(), 1);
    }
}
