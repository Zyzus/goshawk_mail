use lettre::message::Mailbox;
use std::collections::HashSet;

pub fn parse(value: &str) -> Result<Vec<Mailbox>, String> {
    if value.contains(['\r', '\n']) {
        return Err("Adres nie może zawierać znaków nowej linii.".into());
    }

    let mut parts = Vec::new();
    let mut start = 0;
    let mut quoted = false;
    let mut escaped = false;
    let mut angle = false;
    for (index, character) in value.char_indices() {
        if escaped {
            escaped = false;
        } else if quoted && character == '\\' {
            escaped = true;
        } else if character == '"' {
            quoted = !quoted;
        } else if !quoted {
            match character {
                '<' => angle = true,
                '>' => angle = false,
                ',' | ';' if !angle => {
                    parts.push(&value[start..index]);
                    start = index + character.len_utf8();
                }
                _ => {}
            }
        }
    }
    parts.push(&value[start..]);
    let mailboxes = parts
        .into_iter()
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .map(|part| {
            part.parse::<Mailbox>()
                .map_err(|_| format!("Niepoprawny adres: {part}"))
        })
        .collect::<Result<Vec<_>, _>>()?;
    if mailboxes.len() > 100 {
        return Err("Można podać maksymalnie 100 odbiorców.".into());
    }
    Ok(mailboxes)
}

pub fn recipients(to: &str, cc: &str) -> Result<(Vec<Mailbox>, Vec<Mailbox>), String> {
    let mut seen = HashSet::new();
    let mut unique = |value: &str| -> Result<Vec<Mailbox>, String> {
        Ok(parse(value)?
            .into_iter()
            .filter(|mailbox| seen.insert(mailbox.email.to_string().to_lowercase()))
            .collect())
    };
    let to = unique(to)?;
    let cc = unique(cc)?;
    if to.is_empty() || to.len() + cc.len() > 100 {
        return Err("Podaj adresata Do i maksymalnie 100 odbiorców łącznie.".into());
    }
    Ok((to, cc))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn handles_names_separators_and_duplicates() {
        let (to, cc) = recipients(
            r#""Kowalski, Jan" <jan@example.org>; anna@example.org"#,
            "JAN@example.org, ola@example.org",
        )
        .unwrap();
        assert_eq!(to.len(), 2);
        assert_eq!(cc.len(), 1);
        assert!(recipients("invalid", "").is_err());
        assert!(recipients("a@example.org\nBcc: b@example.org", "").is_err());
    }
}
