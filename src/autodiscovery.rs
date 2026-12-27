use quick_xml::events::Event;
use quick_xml::Reader;
use serde::Serialize;
use std::ffi::{CStr, CString};
use std::io::Read;
use std::process::{Command, Stdio};

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Discovery {
    pub imap_host: String,
    pub imap_port: u16,
    pub smtp_host: String,
    pub smtp_port: u16,
    pub smtp_starttls: bool,
    pub source: String,
}

fn valid_domain(domain: &str) -> bool {
    domain.len() <= 253
        && domain.contains('.')
        && domain.split('.').all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
        })
        && domain.bytes().any(|byte| byte.is_ascii_alphabetic())
        && !domain.ends_with(".localhost")
}

fn email_domain(email: &str) -> Result<String, String> {
    email
        .parse::<lettre::Address>()
        .map_err(|_| "Podaj poprawny adres e-mail.".to_string())?;
    let domain = email
        .rsplit_once('@')
        .map(|(_, domain)| domain.to_ascii_lowercase())
        .filter(|domain| valid_domain(domain))
        .ok_or("Podaj poprawną domenę pocztową.")?;
    Ok(domain)
}

// Korzystamy z systemowego resolvera DNS, również przy konfiguracji split DNS.
#[link(name = "resolv")]
extern "C" {
    fn res_query(
        name: *const std::ffi::c_char,
        class: std::ffi::c_int,
        kind: std::ffi::c_int,
        answer: *mut u8,
        length: std::ffi::c_int,
    ) -> std::ffi::c_int;
    fn dn_expand(
        message: *const u8,
        end: *const u8,
        compressed: *const u8,
        expanded: *mut std::ffi::c_char,
        length: std::ffi::c_int,
    ) -> std::ffi::c_int;
}

#[derive(Debug)]
struct SrvRecord {
    priority: u16,
    weight: u16,
    port: u16,
    host: String,
}

fn read_u16(bytes: &[u8], offset: usize) -> Option<u16> {
    let pair = bytes.get(offset..offset + 2)?;
    Some(u16::from_be_bytes([pair[0], pair[1]]))
}

fn expand_name(bytes: &[u8], offset: usize) -> Option<(String, usize)> {
    if offset >= bytes.len() {
        return None;
    }
    let mut buffer = [0 as std::ffi::c_char; 256];
    // Wskaźniki odnoszą się do jednego bufora odpowiedzi DNS.
    let consumed = unsafe {
        dn_expand(
            bytes.as_ptr(),
            bytes.as_ptr().add(bytes.len()),
            bytes.as_ptr().add(offset),
            buffer.as_mut_ptr(),
            buffer.len() as i32,
        )
    };
    if consumed <= 0 {
        return None;
    }
    let name = unsafe { CStr::from_ptr(buffer.as_ptr()) }
        .to_str()
        .ok()?
        .trim_end_matches('.')
        .to_ascii_lowercase();
    Some((name, consumed as usize))
}

fn parse_srv(bytes: &[u8]) -> Option<Vec<SrvRecord>> {
    let questions = read_u16(bytes, 4)?;
    let answers = read_u16(bytes, 6)?;
    let mut offset = 12;
    for _ in 0..questions {
        let (_, consumed) = expand_name(bytes, offset)?;
        offset = offset.checked_add(consumed + 4)?;
        bytes.get(..offset)?;
    }
    let mut records = Vec::new();
    for _ in 0..answers {
        let (_, consumed) = expand_name(bytes, offset)?;
        offset = offset.checked_add(consumed)?;
        let kind = read_u16(bytes, offset)?;
        let class = read_u16(bytes, offset + 2)?;
        let length = read_u16(bytes, offset + 8)? as usize;
        let data = offset.checked_add(10)?;
        let end = data.checked_add(length)?;
        bytes.get(data..end)?;
        if kind == 33 && class == 1 && length >= 7 {
            let priority = read_u16(bytes, data)?;
            let weight = read_u16(bytes, data + 2)?;
            let port = read_u16(bytes, data + 4)?;
            let (host, name_length) = expand_name(bytes, data + 6)?;
            if name_length <= length - 6 && port != 0 && valid_domain(&host) {
                records.push(SrvRecord {
                    priority,
                    weight,
                    port,
                    host,
                });
            }
        }
        offset = end;
    }
    Some(records)
}

fn lookup_srv(service: &str, domain: &str) -> Option<SrvRecord> {
    let name = CString::new(format!("{service}._tcp.{domain}")).ok()?;
    let mut answer = [0u8; 8192];
    let length = unsafe {
        res_query(
            name.as_ptr(),
            1,
            33,
            answer.as_mut_ptr(),
            answer.len() as i32,
        )
    };
    if length <= 0 || length as usize > answer.len() {
        return None;
    }
    let mut records = parse_srv(&answer[..length as usize])?;
    records.sort_by_key(|record| (record.priority, std::cmp::Reverse(record.weight)));
    records.into_iter().next()
}

#[derive(Default)]
struct Server {
    kind: String,
    host: String,
    port: u16,
    socket: String,
    username: String,
    authentication: String,
}

fn parse_autoconfig(xml: &str, email: &str) -> Option<Discovery> {
    let mut reader = Reader::from_str(xml);
    let mut server: Option<Server> = None;
    let mut field = String::new();
    let mut imap = None;
    let mut smtp = None;
    loop {
        match reader.read_event().ok()? {
            Event::Start(element) => {
                let name = element.name().as_ref().to_owned();
                if name == "incomingServer" || name == "outgoingServer" {
                    let mut kind = String::new();
                    for attribute in element.attributes() {
                        let attribute = attribute.ok()?;
                        if attribute.key.as_ref() == "type" {
                            kind = attribute.value.into_owned();
                        }
                    }
                    server = Some(Server {
                        kind,
                        ..Server::default()
                    });
                }
                field = name;
            }
            Event::Text(text) if server.is_some() => {
                let value = text.as_ref().trim().to_owned();
                let current = server.as_mut()?;
                match field.as_str() {
                    "hostname" => current.host.push_str(&value),
                    "port" => current.port = value.parse().ok()?,
                    "socketType" => current.socket.push_str(&value),
                    "username" => current.username.push_str(&value),
                    "authentication" if current.authentication.is_empty() => {
                        current.authentication = value;
                    }
                    _ => {}
                }
            }
            Event::End(element) => {
                let name = element.name();
                if name.as_ref() == "incomingServer" || name.as_ref() == "outgoingServer" {
                    let current = server.take()?;
                    let username_ok = current.username.is_empty()
                        || current.username == "%EMAILADDRESS%"
                        || current.username.eq_ignore_ascii_case(email);
                    let auth_ok = current.authentication.is_empty()
                        || current.authentication == "password-cleartext";
                    if username_ok && auth_ok && valid_domain(&current.host) && current.port != 0 {
                        if current.kind == "imap" && current.socket == "SSL" && imap.is_none() {
                            imap = Some((current.host, current.port));
                        } else if current.kind == "smtp"
                            && matches!(current.socket.as_str(), "SSL" | "STARTTLS")
                            && smtp.is_none()
                        {
                            smtp = Some((current.host, current.port, current.socket == "STARTTLS"));
                        }
                    }
                }
                field.clear();
            }
            Event::DocType(_) => return None,
            Event::Eof => break,
            _ => {}
        }
    }
    let (imap_host, imap_port) = imap?;
    let (smtp_host, smtp_port, smtp_starttls) = smtp?;
    Some(Discovery {
        imap_host,
        imap_port,
        smtp_host,
        smtp_port,
        smtp_starttls,
        source: "Mozilla Autoconfig".into(),
    })
}

fn fetch_xml(url: &str) -> Option<String> {
    // Bez przekierowań i bez adresu użytkownika w żądaniu HTTPS.
    let mut child = Command::new("curl")
        .args([
            "-q",
            "--fail",
            "--silent",
            "--show-error",
            "--proto",
            "=https",
            "--max-time",
            "6",
            "--max-filesize",
            "262144",
            url,
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let mut bytes = Vec::new();
    let read = child.stdout.take()?.take(262145).read_to_end(&mut bytes);
    if read.is_err() || bytes.len() > 262144 {
        let _ = child.kill();
        let _ = child.wait();
        return None;
    }
    if !child.wait().ok()?.success() {
        return None;
    }
    String::from_utf8(bytes).ok()
}

pub fn discover(email: &str) -> Result<Discovery, String> {
    let domain = email_domain(email)?;
    // Ustawienia znanych dostawców działających z hasłem aplikacji.
    let known = match domain.as_str() {
        "wp.pl" => Some(("imap.wp.pl", 993, "smtp.wp.pl", 465, false)),
        "gmail.com" | "googlemail.com" => {
            Some(("imap.gmail.com", 993, "smtp.gmail.com", 465, false))
        }
        _ => None,
    };
    if let Some((imap_host, imap_port, smtp_host, smtp_port, smtp_starttls)) = known {
        return Ok(Discovery {
            imap_host: imap_host.into(),
            imap_port,
            smtp_host: smtp_host.into(),
            smtp_port,
            smtp_starttls,
            source: "Wbudowana baza dostawców".into(),
        });
    }
    for url in [
        format!("https://autoconfig.{domain}/mail/config-v1.1.xml"),
        format!("https://{domain}/.well-known/autoconfig/mail/config-v1.1.xml"),
    ] {
        if let Some(config) = fetch_xml(&url).and_then(|xml| parse_autoconfig(&xml, email)) {
            return Ok(config);
        }
    }
    let imap = lookup_srv("_imaps", &domain);
    let smtp = lookup_srv("_submissions", &domain)
        .map(|record| (record, false))
        .or_else(|| lookup_srv("_submission", &domain).map(|record| (record, true)));
    if let (Some(imap), Some((smtp, starttls))) = (imap, smtp) {
        return Ok(Discovery {
            imap_host: imap.host,
            imap_port: imap.port,
            smtp_host: smtp.host,
            smtp_port: smtp.port,
            smtp_starttls: starttls,
            source: "DNS SRV".into(),
        });
    }
    Err("Nie wykryto pełnej konfiguracji TLS. Uzupełnij ustawienia ręcznie.".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    const XML: &str = r#"
        <clientConfig version="1.1">
          <emailProvider id="example.org">
            <incomingServer type="imap">
              <hostname>imap.example.org</hostname>
              <port>993</port>
              <socketType>SSL</socketType>
              <username>%EMAILADDRESS%</username>
              <authentication>password-cleartext</authentication>
            </incomingServer>
            <outgoingServer type="smtp">
              <hostname>smtp.example.org</hostname>
              <port>587</port>
              <socketType>STARTTLS</socketType>
              <username>%EMAILADDRESS%</username>
              <authentication>password-cleartext</authentication>
            </outgoingServer>
          </emailProvider>
        </clientConfig>
    "#;

    #[test]
    fn parses_encrypted_password_configuration() {
        let config = parse_autoconfig(XML, "user@example.org").expect("configuration");
        assert_eq!(config.imap_host, "imap.example.org");
        assert_eq!(config.smtp_port, 587);
        assert!(config.smtp_starttls);
    }

    #[test]
    fn rejects_insecure_or_unsupported_configuration() {
        let insecure = XML.replace("STARTTLS", "plain");
        let oauth = XML.replace("password-cleartext", "OAuth2");
        assert!(parse_autoconfig(&insecure, "user@example.org").is_none());
        assert!(parse_autoconfig(&oauth, "user@example.org").is_none());
        assert!(email_domain("user@127.0.0.1").is_err());
    }

    #[test]
    fn known_provider_needs_no_network() {
        let config = discover("user@WP.PL").expect("known provider");
        assert_eq!(config.imap_host, "imap.wp.pl");
        assert_eq!(config.smtp_port, 465);
    }

    #[test]
    fn parses_compressed_srv_answer() {
        let mut packet = vec![0, 1, 0x81, 0x80, 0, 1, 0, 1, 0, 0, 0, 0];
        packet.extend_from_slice(b"\x06_imaps\x04_tcp\x07example\x03org\x00");
        packet.extend_from_slice(&[0, 33, 0, 1]);
        packet.extend_from_slice(&[0xc0, 0x0c, 0, 33, 0, 1, 0, 0, 0, 60, 0, 13]);
        packet.extend_from_slice(&[0, 0, 0, 5, 3, 0xe1, 4]);
        packet.extend_from_slice(b"mail\xc0\x18");
        let records = parse_srv(&packet).expect("DNS response");
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].host, "mail.example.org");
        assert_eq!(records[0].port, 993);
        assert!(parse_srv(&packet[..packet.len() - 1]).is_none());
    }
}
