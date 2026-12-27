use crate::contacts::Contact;
use crate::providers::CalendarEvent;
use chrono::{DateTime, Duration, Local, NaiveDate, NaiveDateTime, SecondsFormat, TimeZone};
use rusqlite::{params, Connection, OptionalExtension};
use serde::Serialize;
use serde_json::Value;
use std::io::{Read, Write};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::Mutex;
use url::Url;

pub struct GoogleServices {
    path: PathBuf,
    syncing: Mutex<()>,
}

#[derive(Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ServiceStatus {
    pub calendar_error: Option<String>,
    pub contacts_error: Option<String>,
}

pub(crate) fn api_get(url: &Url, token: &str) -> Result<Value, String> {
    api_request(url, token, None)
}

pub(crate) fn api_write(url: &Url, token: &str, body: &Value) -> Result<Value, String> {
    api_request(url, token, Some(("POST", body)))
}

pub(crate) fn api_patch(url: &Url, token: &str, body: &Value) -> Result<Value, String> {
    api_request(url, token, Some(("PATCH", body)))
}

fn api_delete(url: &Url, token: &str) -> Result<Value, String> {
    api_request(url, token, Some(("DELETE", &Value::Null)))
}

fn api_request(url: &Url, token: &str, body: Option<(&str, &Value)>) -> Result<Value, String> {
    if token.is_empty() || token.chars().any(|character| character.is_control()) {
        return Err("Niepoprawny token Google.".into());
    }
    let mut command = Command::new("curl");
    command.args([
        "-q",
        "--silent",
        "--show-error",
        "--proto",
        "=https",
        "--max-time",
        "45",
        "--max-filesize",
        "41943040",
        "--header",
        "@-",
    ]);
    if let Some((method, body)) = body {
        command.args(["--request", method]);
        if method != "DELETE" {
            command.args([
                "--header",
                "Content-Type: application/json",
                "--data-binary",
                &body.to_string(),
            ]);
        }
    }
    let mut child = command
        .arg(url.as_str())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|_| "Synchronizacja Google wymaga programu curl.".to_string())?;
    let header = format!("Authorization: Bearer {token}\n");
    let written = child
        .stdin
        .take()
        .ok_or("Brak wejścia curl.")?
        .write_all(header.as_bytes());
    if written.is_err() {
        let _ = child.kill();
        let _ = child.wait();
        return Err("Nie można przekazać tokenu do curl.".into());
    }
    let mut body = Vec::new();
    let read = child
        .stdout
        .take()
        .ok_or("Brak odpowiedzi curl.")?
        .take(41943041)
        .read_to_end(&mut body);
    if read.is_err() || body.len() > 41943040 {
        let _ = child.kill();
        let _ = child.wait();
        return Err("Odpowiedź Google jest zbyt duża lub niepełna.".into());
    }
    if !child
        .wait()
        .map_err(|_| "Błąd połączenia Google.")?
        .success()
    {
        return Err("Nie udało się połączyć z Google.".into());
    }
    if body.is_empty() {
        return Ok(Value::Null);
    }
    let value: Value =
        serde_json::from_slice(&body).map_err(|_| "Niepoprawna odpowiedź Google.".to_string())?;
    if let Some(error) = value.get("error") {
        let code = error
            .get("code")
            .and_then(Value::as_i64)
            .unwrap_or_default();
        let reasons = error
            .get("details")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .chain(
                error
                    .get("errors")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten(),
            )
            .filter_map(|detail| detail.get("reason").and_then(Value::as_str))
            .collect::<Vec<_>>();
        let message = if reasons.iter().any(|reason| {
            matches!(
                *reason,
                "SERVICE_DISABLED" | "accessNotConfigured" | "serviceDisabled"
            )
        }) {
            "API Google jest wyłączone. Włącz odpowiednie API w projekcie Google Cloud."
        } else if reasons.contains(&"ACCESS_TOKEN_SCOPE_INSUFFICIENT") {
            "Brak wymaganej zgody Google. Połącz konto ponownie przez Google."
        } else {
            match code {
                401 => "Sesja Google wygasła. Połącz konto ponownie.",
                403 => "Google odmówił dostępu. Sprawdź włączenie API i ponów zgodę OAuth.",
                _ => "Google odrzucił żądanie synchronizacji.",
            }
        };
        return Err(message.into());
    }
    Ok(value)
}

fn pages(
    base: &str,
    parameters: &[(&str, String)],
    token: &str,
    key: &str,
) -> Result<Vec<Value>, String> {
    let mut result = Vec::new();
    let mut next: Option<String> = None;
    for _ in 0..100 {
        let mut url = Url::parse(base).map_err(|_| "Niepoprawny adres API.")?;
        {
            let mut query = url.query_pairs_mut();
            for (name, value) in parameters {
                query.append_pair(name, value);
            }
            if let Some(page) = &next {
                query.append_pair("pageToken", page);
            }
        }
        let response = api_get(&url, token)?;
        if let Some(items) = response.get(key).and_then(Value::as_array) {
            result.extend(items.iter().cloned());
        }
        next = response
            .get("nextPageToken")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .map(str::to_owned);
        if next.is_none() {
            return Ok(result);
        }
    }
    Err("Przekroczono limit stron Google. Zachowano poprzednią kopię.".into())
}

fn text(value: &Value, key: &str) -> String {
    value
        .get(key)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .into()
}

fn event_time(value: &Value) -> Option<String> {
    if let Some(timestamp) = value.get("dateTime").and_then(Value::as_str) {
        return DateTime::parse_from_rfc3339(timestamp).ok().map(|date| {
            date.with_timezone(&Local)
                .format("%Y-%m-%dT%H:%M:%S")
                .to_string()
        });
    }
    let date = NaiveDate::parse_from_str(value.get("date")?.as_str()?, "%Y-%m-%d").ok()?;
    Some(format!("{date}T00:00:00"))
}

fn map_event(value: &Value) -> Option<CalendarEvent> {
    if text(value, "status") == "cancelled" {
        return None;
    }
    let id = text(value, "id");
    if id.is_empty() {
        return None;
    }
    let attendees = value
        .get("attendees")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .map(|item| text(item, "email"))
        .filter(|email| !email.is_empty())
        .collect();
    Some(CalendarEvent {
        id: format!("google:{id}"),
        title: value
            .get("summary")
            .and_then(Value::as_str)
            .unwrap_or("(Bez tytułu)")
            .into(),
        starts_at: event_time(value.get("start")?)?,
        ends_at: event_time(value.get("end")?)?,
        location: text(value, "location"),
        color: "#4967e9".into(),
        description: text(value, "description"),
        organizer: value
            .get("organizer")
            .map(|item| text(item, "email"))
            .unwrap_or_default(),
        attendees,
        rsvp_status: if value.pointer("/organizer/self") == Some(&Value::Bool(true)) {
            "own".into()
        } else {
            value
                .get("attendees")
                .and_then(Value::as_array)
                .and_then(|items| {
                    items
                        .iter()
                        .find(|item| item.get("self") == Some(&Value::Bool(true)))
                })
                .map(|item| match text(item, "responseStatus").as_str() {
                    "needsAction" => "needs-action".into(),
                    status => status.to_owned(),
                })
                .filter(|status| !status.is_empty())
                .unwrap_or_default()
        },
        recurrence_rule: value
            .get("recurrence")
            .and_then(Value::as_array)
            .and_then(|items| items.first())
            .and_then(Value::as_str)
            .unwrap_or_default()
            .into(),
        reminder_minutes: value
            .pointer("/reminders/overrides/0/minutes")
            .and_then(Value::as_i64),
        all_day: value.pointer("/start/date").is_some(),
    })
}

fn map_contact(value: &Value) -> Option<Contact> {
    let resource = text(value, "resourceName");
    if resource.is_empty() {
        return None;
    }
    let email = value
        .get("emailAddresses")
        .and_then(Value::as_array)
        .and_then(|items| items.first())
        .map(|item| text(item, "value"))
        .filter(|email| email.parse::<lettre::Address>().is_ok())
        .unwrap_or_default();
    let name = value
        .get("names")
        .and_then(Value::as_array)
        .and_then(|items| items.first())
        .map(|item| text(item, "displayName"))
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| {
            if email.is_empty() {
                "(Bez nazwy)".into()
            } else {
                email.clone()
            }
        });
    let phone = value
        .get("phoneNumbers")
        .and_then(Value::as_array)
        .and_then(|items| items.first())
        .map(|item| text(item, "value"))
        .unwrap_or_default();
    Some(Contact {
        id: format!("google:{resource}"),
        name,
        email,
        phone,
        notes: String::new(),
    })
}

impl GoogleServices {
    fn contact_url(id: &str) -> Result<Url, String> {
        let resource = id
            .strip_prefix("google:people/")
            .ok_or("Niepoprawny kontakt Google.")?;
        if resource.is_empty()
            || !resource
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-'))
        {
            return Err("Niepoprawny identyfikator kontaktu.".into());
        }
        Url::parse(&format!(
            "https://people.googleapis.com/v1/people/{resource}"
        ))
        .map_err(|error| error.to_string())
    }

    fn update_cached_contact(
        &self,
        account: &str,
        id: &str,
        contact: Option<Contact>,
    ) -> Result<(), String> {
        let mut contacts: Vec<Contact> = self.load(account, "contacts")?.unwrap_or_default();
        contacts.retain(|item| item.id != id);
        if let Some(contact) = contact {
            contacts.push(contact);
        }
        self.save(account, "contacts", &contacts)
    }

    pub fn save_contact(
        &self,
        account: &str,
        contact: &Contact,
        original: Option<&Contact>,
    ) -> Result<(), String> {
        if contact.name.trim().is_empty()
            || (!contact.email.trim().is_empty()
                && contact.email.parse::<lettre::Address>().is_err())
        {
            return Err("Podaj nazwę i poprawny adres e-mail, jeśli jest dostępny.".into());
        }
        let _guard = self.syncing.lock().map_err(|error| error.to_string())?;
        let token = crate::google_oauth::access_token(account)?;
        let body = serde_json::json!({
            "names": [{"givenName": contact.name.trim()}],
            "emailAddresses": if contact.email.trim().is_empty() { Vec::new() }
                else { vec![serde_json::json!({"value": contact.email.trim()})] },
            "phoneNumbers": if contact.phone.is_empty() { Vec::new() }
                else { vec![serde_json::json!({"value": contact.phone})] }
        });
        let response = if contact.id.is_empty() {
            let mut url = Url::parse("https://people.googleapis.com/v1/people:createContact")
                .map_err(|error| error.to_string())?;
            url.query_pairs_mut()
                .append_pair("personFields", "names,emailAddresses,phoneNumbers,metadata");
            api_write(&url, &token, &body)?
        } else {
            let mut url = Self::contact_url(&contact.id)?;
            url.query_pairs_mut()
                .append_pair("personFields", "names,emailAddresses,phoneNumbers,metadata");
            let current = api_get(&url, &token)?;
            let sources = current
                .pointer("/metadata/sources")
                .cloned()
                .ok_or("Brak metadanych kontaktu. Odśwież kontakty.")?;
            let previous = map_contact(&current).ok_or("Odśwież kontakt Google.")?;
            let original = original.ok_or("Odśwież kontakt przed edycją.")?;
            let mut fields = Vec::new();
            if original.name != contact.name.trim() {
                if previous.name != original.name {
                    return Err("Kontakt zmienił się w Google. Odśwież listę.".into());
                }
                fields.push("names");
            }
            if original.email != contact.email.trim() {
                if previous.email != original.email {
                    return Err("Kontakt zmienił się w Google. Odśwież listę.".into());
                }
                fields.push("emailAddresses");
            }
            if original.phone != contact.phone {
                if previous.phone != original.phone {
                    return Err("Kontakt zmienił się w Google. Odśwież listę.".into());
                }
                fields.push("phoneNumbers");
            }
            if fields.is_empty() {
                return Ok(());
            }
            let mut body = body;
            for field in ["emailAddresses", "phoneNumbers"] {
                if !fields.contains(&field) {
                    continue;
                }
                let mut values = current
                    .get(field)
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                let replacement = body
                    .get(field)
                    .and_then(Value::as_array)
                    .and_then(|items| items.first())
                    .cloned();
                if !values.is_empty() {
                    values.remove(0);
                }
                if let Some(value) = replacement {
                    values.insert(0, value);
                }
                body[field] = Value::Array(values);
            }
            let object = body.as_object_mut().ok_or("Niepoprawny kontakt.")?;
            for field in ["names", "emailAddresses", "phoneNumbers"] {
                if !fields.contains(&field) {
                    object.remove(field);
                }
            }
            body["metadata"] = serde_json::json!({"sources": sources});
            let mut url = Self::contact_url(&contact.id)?;
            url.set_path(&format!("{}:updateContact", url.path()));
            url.query_pairs_mut()
                .append_pair("updatePersonFields", &fields.join(","))
                .append_pair("personFields", "names,emailAddresses,phoneNumbers,metadata");
            api_patch(&url, &token, &body)?
        };
        let saved = map_contact(&response).ok_or("Google nie zwrócił kontaktu. Odśwież listę.")?;
        self.update_cached_contact(account, &saved.id.clone(), Some(saved))
    }

    pub fn delete_contact(&self, account: &str, id: &str) -> Result<(), String> {
        let _guard = self.syncing.lock().map_err(|error| error.to_string())?;
        let mut url = Self::contact_url(id)?;
        url.set_path(&format!("{}:deleteContact", url.path()));
        let token = crate::google_oauth::access_token(account)?;
        api_delete(&url, &token)?;
        self.update_cached_contact(account, id, None)
    }

    fn calendar_url(event_id: Option<&str>) -> Result<Url, String> {
        let mut url = Url::parse("https://www.googleapis.com/calendar/v3/calendars/primary/events")
            .map_err(|error| error.to_string())?;
        if let Some(id) = event_id {
            let id = id
                .strip_prefix("google:")
                .ok_or("Niepoprawne wydarzenie Google.")?;
            if id.is_empty()
                || !id
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-'))
            {
                return Err("Niepoprawny identyfikator wydarzenia.".into());
            }
            url.path_segments_mut()
                .map_err(|_| "Niepoprawny adres API.")?
                .push(id);
        }
        Ok(url)
    }

    fn event_datetime(value: &str) -> Result<String, String> {
        let date = NaiveDateTime::parse_from_str(value, "%Y-%m-%dT%H:%M:%S")
            .map_err(|_| "Niepoprawna data wydarzenia.")?;
        Local
            .from_local_datetime(&date)
            .single()
            .map(|date| date.to_rfc3339())
            .ok_or_else(|| "Godzina jest niejednoznaczna ze względu na zmianę czasu.".into())
    }

    fn update_cached_event(
        &self,
        account: &str,
        id: &str,
        event: Option<CalendarEvent>,
    ) -> Result<(), String> {
        let mut events: Vec<CalendarEvent> = self.load(account, "calendar")?.unwrap_or_default();
        events.retain(|item| item.id != id);
        if let Some(event) = event {
            events.push(event);
        }
        self.save(account, "calendar", &events)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn save_event(
        &self,
        account: &str,
        id: Option<&str>,
        title: &str,
        start: &str,
        end: &str,
        location: &str,
        description: &str,
        recurrence: &str,
        reminder: Option<i64>,
        all_day: bool,
    ) -> Result<(), String> {
        let _guard = self.syncing.lock().map_err(|error| error.to_string())?;
        let (start_value, end_value, valid_order) = if all_day {
            let parse = |value: &str| {
                NaiveDate::parse_from_str(value.get(..10).unwrap_or_default(), "%Y-%m-%d")
                    .map_err(|_| "Niepoprawna data wydarzenia.".to_string())
            };
            let start = parse(start)?;
            let end = parse(end)?;
            (
                serde_json::json!({"date": start.to_string()}),
                serde_json::json!({"date": end.to_string()}),
                end > start,
            )
        } else {
            let start = Self::event_datetime(start)?;
            let end = Self::event_datetime(end)?;
            let start_time =
                DateTime::parse_from_rfc3339(&start).map_err(|error| error.to_string())?;
            let end_time = DateTime::parse_from_rfc3339(&end).map_err(|error| error.to_string())?;
            (
                serde_json::json!({"dateTime": start}),
                serde_json::json!({"dateTime": end}),
                end_time > start_time,
            )
        };
        if title.trim().is_empty() || !valid_order {
            return Err("Podaj nazwę i poprawny czas wydarzenia.".into());
        }
        let mut url = Self::calendar_url(id)?;
        url.query_pairs_mut().append_pair("sendUpdates", "all");
        let mut body = serde_json::json!({
            "summary": title.trim(), "start": start_value,
            "end": end_value, "location": location, "description": description
        });
        if id.is_none() {
            body["reminders"] = serde_json::json!({"useDefault": reminder.is_none(),
                "overrides": reminder.map(|minutes| vec![serde_json::json!({
                    "method": "popup", "minutes": minutes.clamp(0, 40320)
                })]).unwrap_or_default()});
        }
        if id.is_none() && !recurrence.is_empty() {
            if !["FREQ=DAILY", "FREQ=WEEKLY", "FREQ=MONTHLY"].contains(&recurrence) {
                return Err("Nieobsługiwane powtarzanie wydarzenia.".into());
            }
            let zone = iana_time_zone::get_timezone()
                .map_err(|_| "Nie można ustalić strefy czasowej dla powtarzania.")?;
            if !all_day {
                body["start"]["timeZone"] = Value::String(zone.clone());
                body["end"]["timeZone"] = Value::String(zone);
            }
            body["recurrence"] = serde_json::json!([format!("RRULE:{recurrence}")]);
        }
        let token = crate::google_oauth::access_token(account)?;
        let response = if id.is_some() {
            api_patch(&url, &token, &body)?
        } else {
            api_write(&url, &token, &body)?
        };
        let event =
            map_event(&response).ok_or("Google nie zwrócił wydarzenia. Odśwież kalendarz.")?;
        self.update_cached_event(account, &event.id.clone(), Some(event))
    }

    pub fn delete_event(&self, account: &str, id: &str) -> Result<(), String> {
        let _guard = self.syncing.lock().map_err(|error| error.to_string())?;
        let mut url = Self::calendar_url(Some(id))?;
        url.query_pairs_mut().append_pair("sendUpdates", "all");
        let token = crate::google_oauth::access_token(account)?;
        api_delete(&url, &token)?;
        self.update_cached_event(account, id, None)
    }

    pub fn respond_event(&self, account: &str, id: &str, status: &str) -> Result<(), String> {
        if !["accepted", "tentative", "declined"].contains(&status) {
            return Err("Niepoprawna odpowiedź na zaproszenie.".into());
        }
        let _guard = self.syncing.lock().map_err(|error| error.to_string())?;
        let mut url = Self::calendar_url(Some(id))?;
        let token = crate::google_oauth::access_token(account)?;
        let event = api_get(&url, &token)?;
        let attendees = event
            .get("attendees")
            .and_then(Value::as_array)
            .cloned()
            .ok_or("Wydarzenie nie zawiera uczestników.")?;
        let attendee = attendees
            .iter()
            .find(|item| item.get("self") == Some(&Value::Bool(true)))
            .ok_or("Brak Twojego zaproszenia w wydarzeniu.")?;
        let email = attendee
            .get("email")
            .and_then(Value::as_str)
            .ok_or("Brak adresu uczestnika.")?;
        url.query_pairs_mut().append_pair("sendUpdates", "all");
        let response = api_patch(
            &url,
            &token,
            &serde_json::json!({
                "attendeesOmitted": true,
                "attendees": [{"email": email, "responseStatus": status}]
            }),
        )?;
        let event = map_event(&response).ok_or("Odśwież kalendarz Google.")?;
        self.update_cached_event(account, &event.id.clone(), Some(event))
    }

    pub fn clear_account(&self, account: &str) -> Result<(), String> {
        let _guard = self.syncing.lock().map_err(|error| error.to_string())?;
        self.connection()?
            .execute("DELETE FROM google_cache WHERE account_id = ?1", [account])
            .map_err(|error| error.to_string())?;
        Ok(())
    }

    pub fn new(path: PathBuf) -> Result<Self, String> {
        let store = Self {
            path,
            syncing: Mutex::new(()),
        };
        store
            .connection()?
            .execute_batch(
                "CREATE TABLE IF NOT EXISTS google_cache (
                account_id TEXT NOT NULL,
                service TEXT NOT NULL,
                data TEXT NOT NULL,
                PRIMARY KEY(account_id, service)
            );",
            )
            .map_err(|error| error.to_string())?;
        Ok(store)
    }

    fn connection(&self) -> Result<Connection, String> {
        crate::storage::open(&self.path)
    }

    fn save<T: Serialize>(&self, account: &str, service: &str, data: &T) -> Result<(), String> {
        let json = serde_json::to_string(data).map_err(|error| error.to_string())?;
        self.connection()?.execute(
            "INSERT OR REPLACE INTO google_cache(account_id, service, data) VALUES (?1, ?2, ?3)",
            params![account, service, json],
        ).map_err(|error| error.to_string())?;
        Ok(())
    }

    fn load<T: serde::de::DeserializeOwned>(
        &self,
        account: &str,
        service: &str,
    ) -> Result<Option<T>, String> {
        let json: Option<String> = self
            .connection()?
            .query_row(
                "SELECT data FROM google_cache WHERE account_id=?1 AND service=?2",
                params![account, service],
                |row| row.get(0),
            )
            .optional()
            .map_err(|error| error.to_string())?;
        json.map(|value| serde_json::from_str(&value).map_err(|error| error.to_string()))
            .transpose()
    }

    pub fn sync(&self, account: &str) -> Result<ServiceStatus, String> {
        self.sync_checked(account, || Ok(()))
    }

    pub fn sync_checked(
        &self,
        account: &str,
        check_account: impl FnOnce() -> Result<(), String>,
    ) -> Result<ServiceStatus, String> {
        let _guard = self
            .syncing
            .try_lock()
            .map_err(|_| "Synchronizacja Google już trwa.")?;
        check_account()?;
        let token = crate::google_oauth::access_token(account)?;
        let now = Local::now();
        let start = (now - Duration::days(90)).to_rfc3339_opts(SecondsFormat::Secs, true);
        let end = (now + Duration::days(365)).to_rfc3339_opts(SecondsFormat::Secs, true);
        let calendar = pages(
            "https://www.googleapis.com/calendar/v3/calendars/primary/events",
            &[
                ("timeMin", start),
                ("timeMax", end),
                ("singleEvents", "true".into()),
                ("maxResults", "2500".into()),
            ],
            &token,
            "items",
        )
        .and_then(|items| {
            self.save(
                account,
                "calendar",
                &items.iter().filter_map(map_event).collect::<Vec<_>>(),
            )
        });
        let contacts = pages(
            "https://people.googleapis.com/v1/people/me/connections",
            &[
                ("personFields", "names,emailAddresses,phoneNumbers".into()),
                ("pageSize", "1000".into()),
            ],
            &token,
            "connections",
        )
        .and_then(|items| {
            self.save(
                account,
                "contacts",
                &items.iter().filter_map(map_contact).collect::<Vec<_>>(),
            )
        });
        Ok(ServiceStatus {
            calendar_error: calendar.err(),
            contacts_error: contacts.err(),
        })
    }

    pub fn counts(&self, account: &str) -> Result<(usize, usize), String> {
        let calendar: Vec<CalendarEvent> = self.load(account, "calendar")?.unwrap_or_default();
        let contacts: Vec<Contact> = self.load(account, "contacts")?.unwrap_or_default();
        Ok((calendar.len(), contacts.len()))
    }

    pub fn contacts(&self, account: &str) -> Result<Vec<Contact>, String> {
        Ok(self.load(account, "contacts")?.unwrap_or_default())
    }

    pub fn events(
        &self,
        account: &str,
        start: &str,
        days: i64,
    ) -> Result<Vec<CalendarEvent>, String> {
        let start = NaiveDate::parse_from_str(start, "%Y-%m-%d")
            .map_err(|_| "Niepoprawna data kalendarza.")?;
        let end = start
            .checked_add_signed(Duration::days(days.clamp(1, 366)))
            .ok_or("Niepoprawny zakres kalendarza.")?;
        let events: Vec<CalendarEvent> = self.load(account, "calendar")?.unwrap_or_default();
        let start = format!("{start}T00:00:00");
        let end = format!("{end}T00:00:00");
        Ok(events
            .into_iter()
            .filter(|event| event.starts_at < end && event.ends_at > start)
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn validates_google_resource_urls() {
        assert!(GoogleServices::contact_url("google:people/c123").is_ok());
        assert!(GoogleServices::contact_url("google:people/../other").is_err());
        assert!(GoogleServices::calendar_url(Some("google:event_123")).is_ok());
        assert!(GoogleServices::calendar_url(Some("google:../other")).is_err());
    }

    #[test]
    fn maps_contacts_and_all_day_events() {
        let contact = map_contact(&json!({
            "resourceName": "people/123",
            "names": [{"displayName": "Anna"}],
            "emailAddresses": [{"value": "anna@example.org"}],
            "phoneNumbers": [{"value": "+48123"}]
        }))
        .expect("contact");
        assert_eq!(contact.name, "Anna");
        assert_eq!(contact.email, "anna@example.org");

        let phone_only = map_contact(&json!({
            "resourceName": "people/456",
            "names": [{"displayName": "Jan"}],
            "phoneNumbers": [{"value": "+48123"}]
        }))
        .expect("contact without email");
        assert_eq!(phone_only.name, "Jan");
        assert!(phone_only.email.is_empty());
        assert_eq!(phone_only.phone, "+48123");
        assert!(map_contact(&json!({"names": [{"displayName": "Brak ID"}]})).is_none());

        let event = map_event(&json!({
            "id": "event-1",
            "summary": "Spotkanie",
            "start": {"date": "2026-12-19"},
            "end": {"date": "2026-12-20"}
        }))
        .expect("event");
        assert_eq!(event.starts_at, "2026-12-19T00:00:00");
        assert_eq!(event.ends_at, "2026-12-20T00:00:00");
        assert!(event.all_day);
        assert!(map_event(&json!({"id": "cancelled", "status": "cancelled"})).is_none());
    }

    #[test]
    fn cache_is_separate_per_account_and_filters_ranges() {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        let path = std::env::temp_dir().join(format!("goshawk-google-{stamp}.sqlite3"));
        let store = GoogleServices::new(path.clone()).expect("store");
        let event = map_event(&json!({
            "id": "one",
            "start": {"date": "2026-12-19"},
            "end": {"date": "2026-12-20"}
        }))
        .expect("event");
        store.save("first", "calendar", &vec![event]).expect("save");
        assert_eq!(
            store
                .events("first", "2026-12-19", 1)
                .expect("events")
                .len(),
            1
        );
        assert!(store
            .events("first", "2026-12-20", 1)
            .expect("events")
            .is_empty());
        assert!(store
            .events("second", "2026-12-19", 1)
            .expect("events")
            .is_empty());
        drop(store);
        std::fs::remove_file(path).expect("remove database");
    }
}
