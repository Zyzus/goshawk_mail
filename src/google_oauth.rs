use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::process::{Command, Stdio};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};
use url::Url;

const SCOPE: &str = concat!(
    "https://mail.google.com/ ",
    "https://www.googleapis.com/auth/calendar.events ",
    "https://www.googleapis.com/auth/contacts"
);
const TOKEN_URL: &str = "https://oauth2.googleapis.com/token";

#[derive(Serialize, Deserialize)]
struct ClientConfiguration {
    client_id: String,
    client_secret: Option<String>,
}

fn valid_client_id(client_id: &str) -> bool {
    client_id.ends_with(".apps.googleusercontent.com")
        && !client_id.chars().any(char::is_whitespace)
}

fn client_entry() -> Result<keyring::Entry, String> {
    keyring::Entry::new("goshawk-oauth-client", "google-desktop")
        .map_err(|error| format!("Pęk kluczy: {error}"))
}

pub fn save_client_configuration(
    client_id: &str,
    client_secret: Option<&str>,
) -> Result<(), String> {
    let client_id = client_id.trim();
    if !valid_client_id(client_id) {
        return Err("Podaj identyfikator klienta OAuth typu Desktop app.".into());
    }
    let configuration = ClientConfiguration {
        client_id: client_id.to_owned(),
        client_secret: client_secret
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned),
    };
    let serialized = serde_json::to_string(&configuration).map_err(|error| error.to_string())?;
    client_entry()?
        .set_password(&serialized)
        .map_err(|error| format!("Pęk kluczy: {error}"))
}

pub fn client_configuration() -> Option<(String, Option<String>)> {
    if let Some(configuration) = client_entry()
        .ok()
        .and_then(|entry| entry.get_password().ok())
        .and_then(|stored| serde_json::from_str::<ClientConfiguration>(&stored).ok())
        .filter(|configuration| valid_client_id(&configuration.client_id))
    {
        return Some((configuration.client_id, configuration.client_secret));
    }
    // Starsze wydania mogą mieć konfigurację wkompilowaną podczas budowania.
    let client_id = option_env!("GOSHAWK_GOOGLE_CLIENT_ID")?.trim();
    if !valid_client_id(client_id) {
        return None;
    }
    let secret = option_env!("GOSHAWK_GOOGLE_CLIENT_SECRET")
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned);
    Some((client_id.to_owned(), secret))
}

pub fn migrate_client_configuration(
    account_ids: impl Iterator<Item = String>,
) -> Result<(), String> {
    let entry = client_entry()?;
    match entry.get_password() {
        Ok(_) => return Ok(()),
        Err(keyring::Error::NoEntry) => {}
        Err(error) => return Err(format!("Pęk kluczy: {error}")),
    }
    let configuration = client_configuration().or_else(|| {
        account_ids
            .filter_map(|id| saved_client_configuration(&id).ok())
            .find(|(id, _)| valid_client_id(id))
    });
    if let Some((id, secret)) = configuration {
        save_client_configuration(&id, secret.as_deref())?;
    }
    Ok(())
}

pub fn saved_client_configuration(account_id: &str) -> Result<(String, Option<String>), String> {
    let entry = keyring::Entry::new("goshawk-mail", account_id)
        .map_err(|error| format!("Pęk kluczy: {error}"))?;
    let stored = entry
        .get_password()
        .map_err(|error| format!("Pęk kluczy: {error}"))?;
    let credential: GoogleCredential = serde_json::from_str(&stored)
        .map_err(|_| "Niepoprawna konfiguracja klienta Google.".to_string())?;
    Ok((credential.client_id, credential.client_secret))
}

#[derive(Serialize, Deserialize)]
pub struct GoogleCredential {
    client_id: String,
    client_secret: Option<String>,
    refresh_token: String,
}

#[derive(Deserialize)]
struct TokenResponse {
    access_token: Option<String>,
    refresh_token: Option<String>,
    expires_in: Option<u64>,
    error: Option<String>,
}

struct CachedToken {
    value: String,
    expires: Instant,
}

fn cache() -> &'static Mutex<HashMap<String, CachedToken>> {
    static CACHE: OnceLock<Mutex<HashMap<String, CachedToken>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn random_string() -> Result<String, String> {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).map_err(|_| "Nie można wygenerować bezpiecznego klucza.")?;
    Ok(URL_SAFE_NO_PAD.encode(bytes))
}

fn challenge(verifier: &str) -> String {
    URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()))
}

fn token_request(fields: &[(&str, &str)]) -> Result<TokenResponse, String> {
    let body = url::form_urlencoded::Serializer::new(String::new())
        .extend_pairs(fields.iter().copied())
        .finish();
    // Dane autoryzacji trafiają na stdin, poza listą argumentów procesu.
    let mut child = Command::new("curl")
        .args([
            "-q",
            "--silent",
            "--show-error",
            "--proto",
            "=https",
            "--max-time",
            "30",
            "--max-filesize",
            "65536",
            "--header",
            "Content-Type: application/x-www-form-urlencoded",
            "--data-binary",
            "@-",
            TOKEN_URL,
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|_| "Logowanie Google wymaga programu curl.")?;
    let write_result = child
        .stdin
        .take()
        .ok_or("Brak wejścia curl.")?
        .write_all(body.as_bytes());
    if write_result.is_err() {
        let _ = child.kill();
        let _ = child.wait();
        return Err("Nie udało się przekazać żądania Google.".into());
    }
    let mut output = Vec::new();
    let result = child
        .stdout
        .take()
        .ok_or("Brak odpowiedzi curl.")?
        .take(65537)
        .read_to_end(&mut output);
    if result.is_err() || output.len() > 65536 {
        let _ = child.kill();
        let _ = child.wait();
        return Err("Niepoprawna odpowiedź Google.".into());
    }
    if !child
        .wait()
        .map_err(|_| "Błąd połączenia z Google.")?
        .success()
    {
        return Err("Nie udało się połączyć z Google przez HTTPS.".into());
    }
    let response: TokenResponse =
        serde_json::from_slice(&output).map_err(|_| "Niepoprawna odpowiedź Google.".to_string())?;
    if let Some(error) = &response.error {
        return Err(if error == "invalid_grant" {
            "Autoryzacja wygasła lub została cofnięta. Zaloguj się ponownie.".into()
        } else {
            "Google odrzucił autoryzację. Sprawdź konfigurację klienta OAuth.".into()
        });
    }
    Ok(response)
}

fn receive_code(
    listener: TcpListener,
    expected_state: &str,
    browser_status: std::sync::mpsc::Receiver<bool>,
) -> Result<String, String> {
    listener
        .set_nonblocking(true)
        .map_err(|error| error.to_string())?;
    let deadline = Instant::now() + Duration::from_secs(180);
    while Instant::now() < deadline {
        if browser_status.try_recv().is_ok_and(|success| !success) {
            return Err("Nie można otworzyć przeglądarki przez xdg-open.".into());
        }
        match listener.accept() {
            Ok((mut stream, _)) => {
                let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
                let mut request = Vec::new();
                let mut byte = [0u8; 1];
                while request.len() < 8192 {
                    if stream.read_exact(&mut byte).is_err() {
                        break;
                    }
                    request.push(byte[0]);
                    if request.ends_with(b"\r\n\r\n") {
                        break;
                    }
                }
                let line = String::from_utf8_lossy(&request);
                let mut parts = line.split_whitespace();
                let method = parts.next().unwrap_or_default();
                let target = parts.next().unwrap_or_default();
                let parsed = Url::parse(&format!("http://127.0.0.1{target}")).ok();
                let params: HashMap<String, String> = parsed
                    .as_ref()
                    .map(|url| url.query_pairs().into_owned().collect())
                    .unwrap_or_default();
                let valid = method == "GET"
                    && parsed.as_ref().is_some_and(|url| url.path() == "/")
                    && params
                        .get("state")
                        .is_some_and(|state| state == expected_state);
                let message = if valid {
                    "Wróć do Goshawk. Możesz zamknąć tę kartę."
                } else {
                    "Nieprawidłowe żądanie."
                };
                let response = format!(
                    "HTTP/1.1 {}\r\nContent-Type: text/plain; charset=utf-8\r\nCache-Control: no-store\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{}",
                    if valid { "200 OK" } else { "400 Bad Request" },
                    message.len(), message
                );
                let _ = stream.write_all(response.as_bytes());
                if valid {
                    if params.contains_key("error") {
                        return Err("Anulowano logowanie Google.".into());
                    }
                    return params
                        .get("code")
                        .filter(|code| !code.is_empty())
                        .cloned()
                        .ok_or_else(|| "Google nie zwrócił kodu autoryzacji.".into());
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(100));
            }
            Err(error) => return Err(format!("Odbiór autoryzacji: {error}")),
        }
    }
    Err("Upłynął czas oczekiwania na logowanie Google.".into())
}

pub fn authorize(
    email: &str,
    client_id: &str,
    client_secret: Option<&str>,
    on_code_received: impl FnOnce(),
) -> Result<(GoogleCredential, String), String> {
    if !client_id.ends_with(".apps.googleusercontent.com")
        || client_id.chars().any(char::is_whitespace)
    {
        return Err("Podaj identyfikator klienta OAuth typu Desktop app.".into());
    }
    let domain = email
        .rsplit_once('@')
        .map(|(_, domain)| domain.to_ascii_lowercase());
    if !matches!(domain.as_deref(), Some("gmail.com" | "googlemail.com")) {
        return Err("Logowanie Google w tej wersji obsługuje adresy Gmail.".into());
    }
    let verifier = random_string()?;
    let state = random_string()?;
    let listener =
        TcpListener::bind("127.0.0.1:0").map_err(|error| format!("Lokalny port OAuth: {error}"))?;
    let redirect = format!(
        "http://{}/",
        listener.local_addr().map_err(|e| e.to_string())?
    );
    let mut url = Url::parse("https://accounts.google.com/o/oauth2/v2/auth")
        .map_err(|error| error.to_string())?;
    url.query_pairs_mut()
        .append_pair("client_id", client_id)
        .append_pair("redirect_uri", &redirect)
        .append_pair("response_type", "code")
        .append_pair("scope", SCOPE)
        .append_pair("access_type", "offline")
        .append_pair("prompt", "consent")
        .append_pair("state", &state)
        .append_pair("code_challenge", &challenge(&verifier))
        .append_pair("code_challenge_method", "S256")
        .append_pair("login_hint", email);
    let mut browser = Command::new("xdg-open")
        .arg(url.as_str())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|_| "Nie można otworzyć przeglądarki przez xdg-open.".to_string())?;
    let (sender, receiver) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let success = browser.wait().is_ok_and(|status| status.success());
        let _ = sender.send(success);
    });
    let code = receive_code(listener, &state, receiver)?;
    on_code_received();
    let mut fields = vec![
        ("client_id", client_id),
        ("code", code.as_str()),
        ("code_verifier", verifier.as_str()),
        ("redirect_uri", redirect.as_str()),
        ("grant_type", "authorization_code"),
    ];
    if let Some(secret) = client_secret.filter(|value| !value.is_empty()) {
        fields.push(("client_secret", secret));
    }
    let response = token_request(&fields)?;
    let access = response.access_token.ok_or("Brak tokenu dostępu Google.")?;
    let refresh_token = response
        .refresh_token
        .ok_or("Brak tokenu odświeżania. Ponów zgodę w Google.")?;
    Ok((
        GoogleCredential {
            client_id: client_id.into(),
            client_secret: client_secret
                .filter(|value| !value.is_empty())
                .map(str::to_owned),
            refresh_token,
        },
        access,
    ))
}

pub fn invalidate(account_id: &str) {
    if let Ok(mut tokens) = cache().lock() {
        tokens.remove(account_id);
    }
}

pub fn access_token(account_id: &str) -> Result<String, String> {
    let mut tokens = cache().lock().map_err(|_| "Błąd pamięci tokenów.")?;
    if let Some(token) = tokens.get(account_id) {
        if token.expires > Instant::now() {
            return Ok(token.value.clone());
        }
    }
    let entry = keyring::Entry::new("goshawk-mail", account_id)
        .map_err(|error| format!("Pęk kluczy: {error}"))?;
    let stored = entry
        .get_password()
        .map_err(|error| format!("Pęk kluczy: {error}"))?;
    let mut credential: GoogleCredential = serde_json::from_str(&stored)
        .map_err(|_| "Niepoprawne zapisane dane OAuth. Dodaj konto ponownie.")?;
    let mut fields = vec![
        ("client_id", credential.client_id.as_str()),
        ("refresh_token", credential.refresh_token.as_str()),
        ("grant_type", "refresh_token"),
    ];
    if let Some(secret) = credential.client_secret.as_deref() {
        fields.push(("client_secret", secret));
    }
    let response = token_request(&fields)?;
    let value = response.access_token.ok_or("Brak tokenu dostępu Google.")?;
    if let Some(refresh) = response.refresh_token {
        credential.refresh_token = refresh;
        let serialized = serde_json::to_string(&credential).map_err(|error| error.to_string())?;
        entry
            .set_password(&serialized)
            .map_err(|error| format!("Pęk kluczy: {error}"))?;
    }
    let lifetime = response
        .expires_in
        .unwrap_or(3600)
        .min(86400)
        .saturating_sub(60);
    tokens.insert(
        account_id.into(),
        CachedToken {
            value: value.clone(),
            expires: Instant::now() + Duration::from_secs(lifetime),
        },
    );
    Ok(value)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pkce_uses_s256_without_padding() {
        assert_eq!(
            challenge("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk"),
            "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
        );
        assert_eq!(random_string().expect("random").len(), 43);
    }
}
