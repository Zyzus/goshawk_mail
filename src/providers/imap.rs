use super::threads::{self, Headers};
use super::{
    DemoProvider, MailAttachment, MailCategory, MailConversation, MailProvider, MailQuickFilters,
    MailThread,
};
use chrono::{DateTime, Local};
use imap::types::NameAttribute;
use lettre::message::{header::ContentType, Attachment, MultiPart, SinglePart};
use lettre::transport::smtp::authentication::Credentials;
use lettre::{Message, SmtpTransport, Transport};
use mailparse::{MailAddr, MailHeaderMap, ParsedMail};
use rusqlite::{params, OptionalExtension};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::net::{TcpStream, ToSocketAddrs};
use std::path::PathBuf;
use std::sync::{mpsc, Arc};
use std::thread::JoinHandle;
use std::time::Duration;

// Przerwanie odczytu IMAP pozwala szybko przekazać magazyn do okna.
// Zamykamy wyłącznie gniazdo synchronizacji, nigdy połączenie wysyłające pocztę.
struct SyncSocketGuard {
    stop: mpsc::Sender<()>,
    thread: Option<JoinHandle<()>>,
}

type ImapSession = imap::Session<native_tls::TlsStream<TcpStream>>;
type GuardedConnection = (ImapSession, TcpStream, Option<SyncSocketGuard>);

impl SyncSocketGuard {
    fn new(
        interrupt: impl FnOnce() + Send + 'static,
        should_continue: Arc<dyn Fn() -> bool + Send + Sync>,
    ) -> Self {
        let (stop, receiver) = mpsc::channel();
        let thread = std::thread::spawn(move || loop {
            match receiver.recv_timeout(Duration::from_millis(50)) {
                Ok(()) | Err(mpsc::RecvTimeoutError::Disconnected) => break,
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    if !should_continue() {
                        interrupt();
                        break;
                    }
                }
            }
        });
        Self {
            stop,
            thread: Some(thread),
        }
    }
}

impl Drop for SyncSocketGuard {
    fn drop(&mut self) {
        let _ = self.stop.send(());
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AccountConfig {
    pub id: String,
    pub email: String,
    pub imap_host: String,
    pub imap_port: u16,
    pub smtp_host: String,
    pub smtp_port: u16,
    pub smtp_starttls: bool,
    #[serde(default)]
    pub google_oauth: bool,
}

impl AccountConfig {
    pub fn validate(&self) -> Result<(), String> {
        if self.email.parse::<lettre::Address>().is_err()
            || self.imap_host.is_empty()
            || self.smtp_host.is_empty()
            || self.imap_port == 0
            || self.smtp_port == 0
            || !self.imap_host.chars().all(valid_host_character)
            || !self.smtp_host.chars().all(valid_host_character)
        {
            return Err("Podaj poprawny adres e-mail, hosty i porty.".into());
        }
        if self.google_oauth
            && (self.imap_host != "imap.gmail.com" || self.smtp_host != "smtp.gmail.com")
        {
            return Err("OAuth Google wymaga serwerów Gmail.".into());
        }
        Ok(())
    }

    fn keyring_entry(&self) -> Result<keyring::Entry, String> {
        keyring::Entry::new("goshawk-mail", &self.id).map_err(|error| error.to_string())
    }

    pub fn store_password(&self, password: &str) -> Result<(), String> {
        self.keyring_entry()?
            .set_password(password)
            .map_err(|error| format!("Pęk kluczy: {error}"))
    }

    pub fn forget_password(&self) -> Result<(), String> {
        match self.keyring_entry()?.delete_credential() {
            Ok(()) | Err(keyring::Error::NoEntry) => {
                crate::google_oauth::invalidate(&self.id);
                Ok(())
            }
            Err(error) => Err(format!("Nie można usunąć wpisu z pęku kluczy: {error}")),
        }
    }

    fn password(&self) -> Result<String, String> {
        if self.google_oauth {
            return crate::google_oauth::access_token(&self.id);
        }
        self.keyring_entry()?
            .get_password()
            .map_err(|error| format!("Pęk kluczy: {error}"))
    }
}

fn valid_host_character(character: char) -> bool {
    character.is_ascii_alphanumeric() || matches!(character, '.' | '-' | ':')
}

struct GoogleAuthenticator {
    response: String,
    sent: std::sync::atomic::AtomicBool,
}

impl imap::Authenticator for GoogleAuthenticator {
    type Response = String;

    fn process(&self, _challenge: &[u8]) -> Self::Response {
        if self.sent.swap(true, std::sync::atomic::Ordering::AcqRel) {
            String::new()
        } else {
            self.response.clone()
        }
    }
}

pub struct ImapSmtpProvider {
    pub config: AccountConfig,
    pub path: PathBuf,
    cache: DemoProvider,
    #[cfg(test)]
    test_root: Option<Vec<u8>>,
    #[cfg(test)]
    test_password: Option<String>,
}

pub enum IdleWatchResult {
    Changed,
    Unsupported,
    Stopped,
}

impl ImapSmtpProvider {
    pub fn cached_sent_recipients(&self) -> Result<Vec<lettre::message::Mailbox>, String> {
        let connection = crate::storage::open(&self.path)?;
        let mut statement = connection
            .prepare(
                "SELECT m.recipient, m.cc FROM messages m
                 JOIN threads t ON t.id=m.thread_id WHERE t.folder='sent'
                 ORDER BY m.received_at DESC LIMIT 500",
            )
            .map_err(|error| error.to_string())?;
        let rows = statement
            .query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })
            .map_err(|error| error.to_string())?;
        let mut recipients = Vec::new();
        for row in rows {
            let (to, cc) = row.map_err(|error| error.to_string())?;
            for value in [to, cc] {
                if let Ok(mut addresses) = crate::recipients::parse(&value) {
                    recipients.append(&mut addresses);
                }
            }
        }
        Ok(recipients)
    }

    pub fn new_inbox_notices(
        &self,
        previous_ids: &HashSet<String>,
    ) -> Result<Vec<super::InboxNotice>, String> {
        let connection = crate::storage::open(&self.path)?;
        let mut statement = connection
            .prepare(
                "SELECT id, sender, sender_email, subject, received_at
                 FROM threads
                 WHERE folder = 'inbox' AND unread = 1 AND id LIKE 'imap-inbox-%'
                 ORDER BY received_at DESC",
            )
            .map_err(|error| error.to_string())?;
        let rows = statement
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    super::InboxNotice {
                        id: row.get(0)?,
                        sender: row.get(1)?,
                        sender_email: row.get(2)?,
                        subject: row.get(3)?,
                        received_at: row.get(4)?,
                    },
                ))
            })
            .map_err(|error| error.to_string())?;
        let mut notices = Vec::new();
        for row in rows {
            let (id, notice) = row.map_err(|error| error.to_string())?;
            if !previous_ids.contains(&id) {
                notices.push(notice);
            }
        }
        Ok(notices)
    }

    pub fn cache_gmail_message(
        &self,
        gmail_id: &str,
        raw: &[u8],
        timestamp: i64,
        unread: bool,
        flagged: bool,
    ) -> Result<(), String> {
        let date =
            chrono::DateTime::from_timestamp_millis(timestamp).map(|date| date.fixed_offset());
        let mut record = parse_record("gmail-labels", 0, 0, raw, date, unread, flagged)?;
        let old_id = record.id.clone();
        record.id = format!("gmail-{gmail_id}");
        for attachment in &mut record.attachments {
            attachment.id = attachment.id.replacen(&old_id, &record.id, 1);
        }
        self.write_remote_cache(&[record], &[])
    }

    pub fn gmail_attachment(
        &self,
        thread_id: &str,
        attachment_id: &str,
        raw: &[u8],
    ) -> Result<Vec<u8>, String> {
        let mail = mailparse::parse_mail(raw).map_err(|error| error.to_string())?;
        extract_attachment(&mail, thread_id, attachment_id, &mut 0)?
            .ok_or_else(|| "Nie znaleziono załącznika Gmail.".into())
    }

    pub(crate) fn conversation_members(
        &self,
        id: &str,
        same_folder: bool,
    ) -> Result<Vec<String>, String> {
        let connection = crate::storage::open(&self.path)?;
        let groups = threads::groups(&connection)?;
        let Some(members) = groups.get(id) else {
            return Ok(vec![id.into()]);
        };
        if !same_folder {
            return Ok(members.to_vec());
        }
        let mut statement = connection
            .prepare("SELECT id FROM threads WHERE folder=(SELECT folder FROM threads WHERE id=?1)")
            .map_err(|error| error.to_string())?;
        let in_folder = statement
            .query_map([id], |row| row.get::<_, String>(0))
            .map_err(|error| error.to_string())?
            .collect::<Result<HashSet<_>, _>>()
            .map_err(|error| error.to_string())?;
        Ok(members
            .iter()
            .filter(|member| in_folder.contains(*member))
            .cloned()
            .collect())
    }

    fn grouped_threads(
        &self,
        folder: &str,
        query: &str,
        focused: Option<bool>,
        filters: &MailQuickFilters,
        remote_matches: Option<&HashSet<String>>,
    ) -> Result<Vec<MailThread>, String> {
        let all = self
            .cache
            .list_threads(folder, "", None, &MailQuickFilters::default())?;
        let matching = if let Some(matches) = remote_matches {
            Some(matches.clone())
        } else if query.is_empty() {
            None
        } else {
            let matches =
                self.cache
                    .list_threads(folder, query, None, &MailQuickFilters::default())?;
            Some(
                matches
                    .into_iter()
                    .map(|thread| thread.id)
                    .collect::<HashSet<_>>(),
            )
        };
        let connection = crate::storage::open(&self.path)?;
        let groups = threads::groups(&connection)?;
        let identities = threads::identities(&connection)?;
        let by_id: HashMap<_, _> = all
            .iter()
            .map(|thread| (thread.id.as_str(), thread))
            .collect();
        let mut consumed = HashSet::new();
        let mut result = Vec::new();
        for mut thread in all.iter().cloned() {
            if consumed.contains(&thread.id) {
                continue;
            }
            let members: HashSet<_> = groups
                .get(&thread.id)
                .map(|members| members.to_vec())
                .unwrap_or_else(|| vec![thread.id.clone()])
                .into_iter()
                .collect();
            let unique_messages: HashSet<_> = members
                .iter()
                .map(|id| {
                    identities
                        .get(id)
                        .filter(|identity| !identity.is_empty())
                        .map(|identity| format!("message:{identity}"))
                        .unwrap_or_else(|| format!("local:{id}"))
                })
                .collect();
            let mut related: Vec<_> = members
                .iter()
                .filter_map(|id| by_id.get(id.as_str()).copied())
                .collect();
            related.sort_by(|left, right| {
                right
                    .received_at
                    .cmp(&left.received_at)
                    .then_with(|| left.id.cmp(&right.id))
            });
            consumed.extend(members);
            if matching
                .as_ref()
                .is_some_and(|ids| !related.iter().any(|item| ids.contains(&item.id)))
            {
                continue;
            }
            thread.message_count = related.len();
            thread.conversation_count = Some(unique_messages.len());
            thread.unread = related.iter().any(|item| item.unread);
            thread.flagged = related.iter().any(|item| item.flagged);
            thread.attachment = related.iter().any(|item| item.attachment);
            thread.focused = related.iter().any(|item| item.focused);
            thread.attachments = related
                .iter()
                .flat_map(|item| item.attachments.clone())
                .collect();
            thread.categories.clear();
            for category in related.iter().flat_map(|item| &item.categories) {
                if !thread
                    .categories
                    .iter()
                    .any(|existing| existing.id == category.id)
                {
                    thread.categories.push(category.clone());
                }
            }
            if focused.is_some_and(|value| value != thread.focused)
                || (filters.unread && !thread.unread)
                || (filters.flagged && !thread.flagged)
                || (filters.has_attachments && !thread.attachment)
                || (filters.today
                    && !related.iter().any(|item| {
                        item.received_at
                            .starts_with(&Local::now().date_naive().to_string())
                    }))
                || filters
                    .category_id
                    .as_ref()
                    .is_some_and(|id| !thread.categories.iter().any(|category| &category.id == id))
            {
                continue;
            }
            result.push(thread);
        }
        Ok(result)
    }

    pub fn new(config: AccountConfig, path: PathBuf) -> Self {
        Self {
            config,
            cache: DemoProvider::new(path.clone()),
            path,
            #[cfg(test)]
            test_root: None,
            #[cfg(test)]
            test_password: None,
        }
    }

    fn connect_with_password(
        &self,
        password: &str,
    ) -> Result<imap::Session<native_tls::TlsStream<TcpStream>>, String> {
        self.connect_with_password_and_socket(password)
            .map(|(session, _)| session)
    }

    fn connect_with_password_and_socket(
        &self,
        password: &str,
    ) -> Result<(imap::Session<native_tls::TlsStream<TcpStream>>, TcpStream), String> {
        self.connect_with_password_guarded(password, None)
            .map(|(session, socket, _)| (session, socket))
    }

    fn connect_with_password_guarded(
        &self,
        password: &str,
        cancellation: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
    ) -> Result<GuardedConnection, String> {
        let addresses = (self.config.imap_host.as_str(), self.config.imap_port)
            .to_socket_addrs()
            .map_err(|error| format!("Adres IMAP: {error}"))?;
        let timeout = Duration::from_secs(20);
        let mut last_error = "Brak adresu IMAP".to_string();
        let mut connection = None;
        for address in addresses {
            match TcpStream::connect_timeout(&address, timeout) {
                Ok(stream) => {
                    connection = Some(stream);
                    break;
                }
                Err(error) => last_error = format!("Połączenie IMAP: {error}"),
            }
        }
        let stream = connection.ok_or(last_error)?;
        let watchdog_socket = stream.try_clone().map_err(|error| error.to_string())?;
        let guard = if let Some(should_continue) = cancellation {
            let socket = stream.try_clone().map_err(|error| error.to_string())?;
            Some(SyncSocketGuard::new(
                move || {
                    let _ = socket.shutdown(std::net::Shutdown::Both);
                },
                should_continue,
            ))
        } else {
            None
        };
        stream
            .set_read_timeout(Some(timeout))
            .map_err(|error| error.to_string())?;
        stream
            .set_write_timeout(Some(timeout))
            .map_err(|error| error.to_string())?;
        let mut tls_builder = native_tls::TlsConnector::builder();
        tls_builder.use_sni(true);
        #[cfg(test)]
        if let Some(root) = &self.test_root {
            tls_builder.add_root_certificate(
                native_tls::Certificate::from_pem(root).map_err(|error| error.to_string())?,
            );
        }
        let tls = tls_builder.build().map_err(|error| error.to_string())?;
        let stream = tls
            .connect(&self.config.imap_host, stream)
            .map_err(|error| format!("TLS IMAP: {error}"))?;
        let mut client = imap::Client::new(stream);
        client
            .read_greeting()
            .map_err(|error| format!("IMAP: {error}"))?;
        let session = if self.config.google_oauth {
            let authenticator = GoogleAuthenticator {
                response: format!(
                    "user={}\x01auth=Bearer {}\x01\x01",
                    self.config.email, password
                ),
                sent: std::sync::atomic::AtomicBool::new(false),
            };
            client
                .authenticate("XOAUTH2", &authenticator)
                .map_err(|(error, _)| format!("OAuth IMAP: {error}"))
        } else {
            client
                .login(&self.config.email, password)
                .map_err(|(error, _)| format!("Logowanie IMAP: {error}"))
        }?;
        Ok((session, watchdog_socket, guard))
    }

    fn connect(&self) -> Result<imap::Session<native_tls::TlsStream<TcpStream>>, String> {
        #[cfg(test)]
        if let Some(password) = &self.test_password {
            return self.connect_with_password(password);
        }
        self.connect_with_password(&self.config.password()?)
    }

    pub fn watch_inbox(
        &self,
        active: impl Fn() -> bool + Sync,
        ready: impl FnOnce(),
    ) -> Result<IdleWatchResult, String> {
        self.watch_inbox_with_password(
            &self.config.password()?,
            active,
            ready,
            Duration::from_secs(30),
        )
    }

    fn watch_inbox_with_password(
        &self,
        password: &str,
        active: impl Fn() -> bool + Sync,
        ready: impl FnOnce(),
        wait_interval: Duration,
    ) -> Result<IdleWatchResult, String> {
        use imap::extensions::idle::WaitOutcome;
        use std::net::Shutdown;
        use std::sync::mpsc;

        let (mut session, watchdog_socket) = self.connect_with_password_and_socket(password)?;
        let supports_idle = session
            .capabilities()
            .map_err(|error| format!("CAPABILITY IMAP: {error}"))?
            .has_str("IDLE");
        if !supports_idle {
            let _ = session.logout();
            return Ok(IdleWatchResult::Unsupported);
        }
        examine_mailbox(&mut session, "INBOX", false)?;
        ready();
        let started = std::time::Instant::now();
        while active() && started.elapsed() < Duration::from_secs(20 * 60) {
            // Biblioteka wyłącza timeout przed DONE. Nadzorca zamyka gniazdo,
            // jeżeli serwer przestał odpowiadać także na zakończenie IDLE.
            let socket = watchdog_socket
                .try_clone()
                .map_err(|error| error.to_string())?;
            let (stop, receiver) = mpsc::channel::<()>();
            let outcome = std::thread::scope(|scope| {
                let active = &active;
                scope.spawn(move || {
                    let deadline = std::time::Instant::now() + Duration::from_secs(55);
                    loop {
                        match receiver.recv_timeout(Duration::from_millis(100)) {
                            Ok(()) | Err(mpsc::RecvTimeoutError::Disconnected) => break,
                            Err(mpsc::RecvTimeoutError::Timeout) => {
                                if !active() || std::time::Instant::now() >= deadline {
                                    let _ = socket.shutdown(Shutdown::Both);
                                    break;
                                }
                            }
                        }
                    }
                });
                let outcome = session
                    .idle()
                    .and_then(|handle| handle.wait_with_timeout(wait_interval));
                let _ = stop.send(());
                outcome
            });
            let outcome = match outcome {
                Ok(outcome) => outcome,
                // Nadzorca zamyka gniazdo, aby przerwać oczekiwanie po zatrzymaniu.
                Err(_) if !active() => return Ok(IdleWatchResult::Stopped),
                Err(error) => return Err(format!("IDLE IMAP: {error}")),
            };
            match outcome {
                WaitOutcome::MailboxChanged => return Ok(IdleWatchResult::Changed),
                WaitOutcome::TimedOut => {}
            }
        }
        let _ = session.logout();
        Ok(IdleWatchResult::Stopped)
    }

    fn smtp_mechanisms(&self) -> Vec<lettre::transport::smtp::authentication::Mechanism> {
        use lettre::transport::smtp::authentication::Mechanism;
        if self.config.google_oauth {
            vec![Mechanism::Xoauth2]
        } else {
            vec![Mechanism::Plain, Mechanism::Login]
        }
    }

    fn smtp(&self, password: &str) -> Result<SmtpTransport, String> {
        #[cfg(test)]
        if let Some(root) = &self.test_root {
            use lettre::transport::smtp::client::{Certificate, Tls, TlsParameters};
            let parameters = TlsParameters::builder(self.config.smtp_host.clone())
                .add_root_certificate(
                    Certificate::from_pem(root).map_err(|error| error.to_string())?,
                )
                .build()
                .map_err(|error| error.to_string())?;
            let tls = if self.config.smtp_starttls {
                Tls::Required(parameters)
            } else {
                Tls::Wrapper(parameters)
            };
            return Ok(SmtpTransport::builder_dangerous(&self.config.smtp_host)
                .tls(tls)
                .port(self.config.smtp_port)
                .timeout(Some(Duration::from_secs(20)))
                .credentials(Credentials::new(self.config.email.clone(), password.into()))
                .authentication(self.smtp_mechanisms())
                .build());
        }
        let builder = if self.config.smtp_starttls {
            SmtpTransport::starttls_relay(&self.config.smtp_host)
        } else {
            SmtpTransport::relay(&self.config.smtp_host)
        }
        .map_err(|error| format!("TLS SMTP: {error}"))?;
        Ok(builder
            .port(self.config.smtp_port)
            .timeout(Some(Duration::from_secs(20)))
            .credentials(Credentials::new(self.config.email.clone(), password.into()))
            .authentication(self.smtp_mechanisms())
            .build())
    }

    pub fn check_connections(&self) -> Result<(bool, bool), String> {
        let password = self.config.password()?;
        let imap = self
            .connect_with_password(&password)
            .and_then(|mut session| {
                let result = examine_mailbox(&mut session, "INBOX", false).map(|_| ());
                let _ = session.logout();
                result
            })
            .is_ok();
        let smtp = self
            .smtp(&password)
            .and_then(|transport| {
                transport
                    .test_connection()
                    .map_err(|error| error.to_string())
            })
            .unwrap_or(false);
        Ok((imap, smtp))
    }

    pub fn test_connection(&self, password: &str) -> Result<(), String> {
        let mut session = self.connect_with_password(password)?;
        examine_mailbox(&mut session, "INBOX", false)?;
        let _ = session.logout();
        let connected = self
            .smtp(password)?
            .test_connection()
            .map_err(|error| format!("Połączenie SMTP: {error}"))?;
        if !connected {
            return Err("Serwer SMTP nie potwierdził połączenia.".into());
        }
        Ok(())
    }

    pub fn synchronize_with_progress(
        &self,
        progress: impl FnMut(&str, usize, usize, usize, usize),
        should_continue: impl Fn() -> bool + Send + Sync + 'static,
    ) -> Result<usize, String> {
        self.synchronize_with_password_and_progress(
            &self.config.password()?,
            progress,
            should_continue,
        )
    }

    #[cfg(test)]
    pub fn synchronize_with_password(&self, password: &str) -> Result<usize, String> {
        self.synchronize_with_password_and_progress(password, |_, _, _, _, _| {}, || true)
    }

    fn synchronize_with_password_and_progress(
        &self,
        password: &str,
        mut progress: impl FnMut(&str, usize, usize, usize, usize),
        should_continue: impl Fn() -> bool + Send + Sync + 'static,
    ) -> Result<usize, String> {
        let cached = self.cached_remote_ids()?;
        let should_continue: Arc<dyn Fn() -> bool + Send + Sync> = Arc::new(should_continue);
        if !should_continue() {
            return Err("Synchronizacja została przerwana.".into());
        }
        let (mut session, _socket, _socket_guard) =
            self.connect_with_password_guarded(password, Some(should_continue.clone()))?;
        let (condstore, gmail_extensions) = session
            .capabilities()
            .map(|caps| {
                (
                    caps.has_str("CONDSTORE") || caps.has_str("QRESYNC"),
                    self.config.google_oauth && caps.has_str("X-GM-EXT-1"),
                )
            })
            .map_err(|error| format!("Możliwości serwera IMAP: {error}"))?;
        let mapped_gmail_ids = if gmail_extensions {
            self.mapped_gmail_ids()?
        } else {
            HashSet::new()
        };
        let folders = self.remote_folders(&mut session)?;
        let folder_count = folders.len();
        let mut processed = 0;

        for (folder_index, (folder, mailbox_name)) in folders.into_iter().enumerate() {
            if !should_continue() {
                return Err("Synchronizacja została przerwana.".into());
            }
            let index = folder_index + 1;
            progress(&folder, index, folder_count, 0, 0);
            let (validity, highest) = examine_mailbox(&mut session, &mailbox_name, condstore)
                .map_err(|error| format!("Wybór folderu {folder}: {error}"))?;
            let previous = self.load_modseq(&folder)?;
            let mut incremental_flags = false;
            if let (Some(highest), Some((old_validity, previous))) = (highest, previous) {
                if old_validity == validity && previous <= highest {
                    let query = format!("(UID FLAGS) (CHANGEDSINCE {previous})");
                    let changes = match session.uid_fetch_response("1:*", &query) {
                        Ok(response) => Some(parse_fetch_response(&response)?),
                        Err(imap::Error::No(_)) => None,
                        Err(error) => {
                            return Err(format!("CONDSTORE w folderze {folder}: {error}"));
                        }
                    };
                    if let Some(changes) = changes {
                        let flags = changes
                            .iter()
                            .filter_map(|item| {
                                let uid = item.uid;
                                let id = format!("imap-{folder}-{validity}-{uid}");
                                cached.contains(&id).then(|| CachedFlags {
                                    id,
                                    folder: folder.clone(),
                                    unread: item.unread,
                                    flagged: item.flagged,
                                })
                            })
                            .collect::<Vec<_>>();
                        self.write_remote_cache(&[], &flags)?;
                        incremental_flags = true;
                    }
                }
            }
            let search = self.folder_search(&folder, "UNDELETED");
            let remote_uids: HashSet<u32> = session
                .uid_search(search)
                .map_err(|error| format!("Lista UID w folderze {folder}: {error}"))?
                .into_iter()
                .collect();
            let mut uids: Vec<u32> = remote_uids.iter().copied().collect();
            uids.sort_unstable_by(|left, right| right.cmp(left));
            uids.truncate(200);
            let history_before = uids.iter().copied().min().unwrap_or(1);
            if !incremental_flags {
                // Starsze pozycje cache także wymagają aktualizacji flag bez CHANGEDSINCE.
                let prefix = format!("imap-{folder}-{validity}-");
                let mut selected: HashSet<u32> = uids.iter().copied().collect();
                for id in &cached {
                    let Some(uid) = id
                        .strip_prefix(&prefix)
                        .and_then(|uid| uid.parse::<u32>().ok())
                    else {
                        continue;
                    };
                    if remote_uids.contains(&uid) && selected.insert(uid) {
                        uids.push(uid);
                    }
                }
            }
            let message_count = uids.len();
            progress(&folder, index, folder_count, 0, message_count);

            for (chunk_index, chunk) in uids.chunks(25).enumerate() {
                if !should_continue() {
                    return Err("Synchronizacja została przerwana.".into());
                }
                let set = chunk
                    .iter()
                    .map(u32::to_string)
                    .collect::<Vec<_>>()
                    .join(",");
                let mut missing = Vec::new();
                let mut existing = Vec::new();
                if incremental_flags {
                    missing.extend(chunk.iter().copied().filter(|uid| {
                        !cached.contains(&format!("imap-{folder}-{validity}-{uid}"))
                    }));
                } else {
                    let response = session
                        .uid_fetch_response(&set, "(UID FLAGS)")
                        .map_err(|error| format!("Metadane IMAP w folderze {folder}: {error}"))?;
                    let metadata = parse_fetch_response(&response)?;
                    let mut received = HashSet::new();
                    for item in metadata.iter() {
                        let uid = item.uid;
                        if !chunk.contains(&uid) || !received.insert(uid) {
                            continue;
                        }
                        let id = format!("imap-{folder}-{validity}-{uid}");
                        if cached.contains(&id) {
                            existing.push(CachedFlags {
                                id,
                                folder: folder.clone(),
                                unread: item.unread,
                                flagged: item.flagged,
                            });
                        } else {
                            missing.push(uid);
                        }
                    }
                    if received.len() != chunk.len() {
                        return Err(
                            "Skrzynka zmieniła się podczas pobierania. Ponów synchronizację."
                                .into(),
                        );
                    }
                }

                let mut records = Vec::new();
                if !missing.is_empty() {
                    let set = missing
                        .iter()
                        .map(u32::to_string)
                        .collect::<Vec<_>>()
                        .join(",");
                    let response = session
                        .uid_fetch_response(
                            &set,
                            "(UID FLAGS INTERNALDATE RFC822.SIZE BODY.PEEK[])",
                        )
                        .map_err(|error| format!("Pobieranie IMAP w folderze {folder}: {error}"))?;
                    let fetched = parse_fetch_response(&response)?;
                    for item in fetched.iter() {
                        let uid = item.uid;
                        let Some(body) = item.body.as_deref() else {
                            continue;
                        };
                        if !missing.contains(&uid) {
                            continue;
                        }
                        records.push(parse_record(
                            &folder,
                            validity,
                            uid,
                            body,
                            item.date,
                            item.unread,
                            item.flagged,
                        )?);
                    }
                    if records.len() != missing.len() {
                        return Err(
                            "Skrzynka zmieniła się podczas pobierania. Ponów synchronizację."
                                .into(),
                        );
                    }
                }

                // Każda kompletna partia jest od razu dostępna w lokalnej bazie.
                self.write_remote_cache(&records, &existing)?;
                if gmail_extensions {
                    // Gmail identyfikuje tę samą wiadomość wspólnym X-GM-MSGID
                    // niezależnie od folderu i UID IMAP.
                    let unmapped: Vec<_> = chunk
                        .iter()
                        .filter(|uid| {
                            !mapped_gmail_ids.contains(&format!("imap-{folder}-{validity}-{uid}"))
                        })
                        .copied()
                        .collect();
                    if unmapped.is_empty() {
                        processed += chunk.len();
                        let completed = ((chunk_index + 1) * 25).min(message_count);
                        progress(&folder, index, folder_count, completed, message_count);
                        continue;
                    }
                    let set = unmapped
                        .iter()
                        .map(u32::to_string)
                        .collect::<Vec<_>>()
                        .join(",");
                    match session.uid_fetch_response(&set, "(UID X-GM-MSGID)") {
                        Ok(response) => {
                            let ids = gmail_ids_from_fetch(&response);
                            self.save_gmail_ids(&folder, validity, &ids)?;
                        }
                        Err(imap::Error::No(_)) => {}
                        Err(error) => {
                            return Err(format!(
                                "Identyfikatory Gmail w folderze {folder}: {error}"
                            ));
                        }
                    }
                }
                processed += chunk.len();
                let completed = ((chunk_index + 1) * 25).min(message_count);
                progress(&folder, index, folder_count, completed, message_count);
            }

            // Usuwamy brakujące UID dopiero po udanym odczycie całego folderu.
            self.prune_remote_folder(&folder, validity, &remote_uids)?;
            self.save_modseq(&folder, validity, highest)?;
            let complete = !remote_uids.iter().any(|uid| *uid < history_before);
            let connection = crate::storage::open(&self.path)?;
            connection
                .execute(
                    "INSERT INTO imap_history (folder, uid_validity, before_uid, complete)
                 VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT(folder) DO UPDATE SET
                   uid_validity = excluded.uid_validity,
                   before_uid = excluded.before_uid, complete = excluded.complete
                 WHERE imap_history.uid_validity != excluded.uid_validity",
                    params![folder, validity, history_before, complete],
                )
                .map_err(|error| error.to_string())?;
        }
        let _ = session.logout();
        Ok(processed)
    }

    pub fn load_older(&self, folder: &str) -> Result<bool, String> {
        if !["inbox", "sent", "archive", "junk", "deleted"].contains(&folder) {
            return Err("Ten folder nie ma historii IMAP.".into());
        }
        let connection = crate::storage::open(&self.path)?;
        let cursor: Option<(u32, u32, bool)> = connection
            .query_row(
                "SELECT uid_validity, before_uid, complete FROM imap_history WHERE folder = ?1",
                [folder],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()
            .map_err(|error| error.to_string())?;
        drop(connection);
        let Some((validity, before, complete)) = cursor else {
            return Ok(false);
        };
        if complete || before <= 1 {
            return Ok(false);
        }
        let mut session = self.connect()?;
        let mailbox = self.source_mailbox(&mut session, folder)?;
        let selected = session
            .select_response_lines(&mailbox)
            .map_err(|error| error.to_string())?;
        if response_number(&String::from_utf8_lossy(&selected), "[UIDVALIDITY ")
            != Some(u64::from(validity))
        {
            return Err("Historia skrzynki zmieniła się. Odśwież pocztę.".into());
        }
        // Szukamy od najnowszych UID w rosnących zakresach, aby nie pobierać
        // całej listy UID dużej skrzynki przy każdej stronie historii.
        let (ids, more) = older_uids(before, |start, end| {
            let search = self.folder_search(folder, &format!("UNDELETED UID {start}:{end}"));
            session
                .uid_search(search)
                .map_err(|error| format!("Historia IMAP: {error}"))
        })?;
        let connection = crate::storage::open(&self.path)?;
        let cached = {
            let mut statement = connection
                .prepare("SELECT EXISTS(SELECT 1 FROM threads WHERE id = ?1)")
                .map_err(|error| error.to_string())?;
            let mut cached = HashSet::new();
            for uid in &ids {
                let id = format!("imap-{folder}-{validity}-{uid}");
                let exists: bool = statement
                    .query_row([&id], |row| row.get(0))
                    .map_err(|error| error.to_string())?;
                if exists {
                    cached.insert(id);
                }
            }
            cached
        };
        drop(connection);
        for chunk in ids.chunks(25) {
            let missing: Vec<_> = chunk
                .iter()
                .copied()
                .filter(|uid| !cached.contains(&format!("imap-{folder}-{validity}-{uid}")))
                .collect();
            if missing.is_empty() {
                continue;
            }
            let set = missing
                .iter()
                .map(u32::to_string)
                .collect::<Vec<_>>()
                .join(",");
            let response = session
                .uid_fetch_response(&set, "(UID FLAGS INTERNALDATE RFC822.SIZE BODY.PEEK[])")
                .map_err(|error| format!("Pobieranie historii: {error}"))?;
            let fetched = parse_fetch_response(&response)?;
            let mut records = Vec::new();
            for item in fetched {
                if !missing.contains(&item.uid) {
                    continue;
                }
                if let Some(body) = item.body.as_deref() {
                    records.push(parse_record(
                        folder,
                        validity,
                        item.uid,
                        body,
                        item.date,
                        item.unread,
                        item.flagged,
                    )?);
                }
            }
            if records.len() != missing.len() {
                return Err("Historia zmieniła się podczas pobierania. Spróbuj ponownie.".into());
            }
            self.write_remote_cache(&records, &[])?;
            if self.config.google_oauth {
                if let Ok(response) = session.uid_fetch_response(&set, "(UID X-GM-MSGID)") {
                    self.save_gmail_ids(folder, validity, &gmail_ids_from_fetch(&response))?;
                }
            }
        }
        let next = ids.last().copied().unwrap_or(1);
        crate::storage::open(&self.path)?
            .execute(
                "UPDATE imap_history SET before_uid = ?1, complete = ?2
             WHERE folder = ?3 AND uid_validity = ?4",
                params![next, !more, folder, validity],
            )
            .map_err(|error| error.to_string())?;
        let _ = session.logout();
        Ok(more)
    }

    pub fn has_older(&self, folder: &str) -> Result<bool, String> {
        let connection = crate::storage::open(&self.path)?;
        connection
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM imap_history WHERE folder = ?1 AND complete = 0)",
                [folder],
                |row| row.get(0),
            )
            .map_err(|error| error.to_string())
    }

    pub fn search_mailbox(&self, query: &str) -> Result<Vec<MailThread>, String> {
        let query = query.trim();
        if query.is_empty() || query.len() > 200 || query.chars().any(char::is_control) {
            return Err("Podaj krótką frazę wyszukiwania.".into());
        }
        if self.config.google_oauth {
            let matches = crate::gmail_labels::search(self, query)?;
            return self.grouped_threads(
                "",
                "",
                None,
                &MailQuickFilters::default(),
                Some(&matches),
            );
        }
        let mut session = self.connect()?;
        let mut folders = self.remote_folders(&mut session)?;
        let known: HashSet<_> = folders.iter().map(|(_, mailbox)| mailbox.clone()).collect();
        let mailboxes = session
            .list(None, Some("*"))
            .map_err(|error| format!("Lista folderów IMAP: {error}"))?;
        for mailbox in &mailboxes {
            let name = mailbox.name();
            if known.contains(name)
                || name.eq_ignore_ascii_case("INBOX")
                || mailbox.attributes().contains(&NameAttribute::NoSelect)
                || name.is_empty()
                || name.len() > 512
                || name.chars().any(char::is_control)
            {
                continue;
            }
            let encoded: String = name
                .as_bytes()
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect();
            folders.push((format!("custom{encoded}"), name.to_owned()));
        }
        let cached = self.cached_remote_ids()?;
        let mut matches = HashSet::new();
        for (folder, mailbox) in folders {
            let selected = session
                .select_response_lines(&mailbox)
                .map_err(|error| format!("Wybór folderu: {error}"))?;
            let validity = response_number(&String::from_utf8_lossy(&selected), "[UIDVALIDITY ")
                .and_then(|value| u32::try_from(value).ok())
                .ok_or("Brak UIDVALIDITY folderu.")?;
            let uids = session
                .uid_search_text(query)
                .map_err(|error| format!("Wyszukiwanie w folderze {folder}: {error}"))?;
            let mut missing = Vec::new();
            for uid in uids {
                let id = format!("imap-{folder}-{validity}-{uid}");
                if !cached.contains(&id) {
                    missing.push(uid);
                }
                matches.insert(id);
            }
            for chunk in missing.chunks(25) {
                let set = chunk
                    .iter()
                    .map(u32::to_string)
                    .collect::<Vec<_>>()
                    .join(",");
                let response = session
                    .uid_fetch_response(&set, "(UID FLAGS INTERNALDATE RFC822.SIZE BODY.PEEK[])")
                    .map_err(|error| format!("Pobieranie wyników: {error}"))?;
                let mut records = Vec::new();
                for item in parse_fetch_response(&response)? {
                    if !chunk.contains(&item.uid) {
                        continue;
                    }
                    if let Some(body) = item.body.as_deref() {
                        records.push(parse_record(
                            &folder,
                            validity,
                            item.uid,
                            body,
                            item.date,
                            item.unread,
                            item.flagged,
                        )?);
                    }
                }
                if records.len() != chunk.len() {
                    return Err("Skrzynka zmieniła się podczas wyszukiwania. Ponów próbę.".into());
                }
                self.write_remote_cache(&records, &[])?;
                if self.config.google_oauth {
                    if let Ok(response) = session.uid_fetch_response(&set, "(UID X-GM-MSGID)") {
                        self.save_gmail_ids(&folder, validity, &gmail_ids_from_fetch(&response))?;
                    }
                }
            }
        }
        let _ = session.logout();
        self.grouped_threads("", "", None, &MailQuickFilters::default(), Some(&matches))
    }

    pub fn cached_inbox_ids(&self) -> Result<HashSet<String>, String> {
        let connection = crate::storage::open(&self.path)?;
        let mut statement = connection
            .prepare("SELECT id FROM threads WHERE folder='inbox' AND id LIKE 'imap-inbox-%'")
            .map_err(|error| error.to_string())?;
        let ids = statement
            .query_map([], |row| row.get::<_, String>(0))
            .map_err(|error| error.to_string())?
            .collect::<Result<HashSet<_>, _>>()
            .map_err(|error| error.to_string())?;
        Ok(ids)
    }

    fn cached_remote_ids(&self) -> Result<HashSet<String>, String> {
        let connection = crate::storage::open(&self.path)?;
        let mut statement = connection
            .prepare(
                "SELECT t.id FROM threads t JOIN imap_headers h ON h.thread_id=t.id
                 WHERE t.id LIKE 'imap-%'",
            )
            .map_err(|error| error.to_string())?;
        let ids = statement
            .query_map([], |row| row.get::<_, String>(0))
            .map_err(|error| error.to_string())?
            .collect::<Result<HashSet<_>, _>>()
            .map_err(|error| error.to_string())?;
        Ok(ids)
    }

    fn mapped_gmail_ids(&self) -> Result<HashSet<String>, String> {
        let connection = crate::storage::open(&self.path)?;
        let mut statement = connection
            .prepare("SELECT thread_id FROM gmail_imap_ids")
            .map_err(|error| error.to_string())?;
        let ids = statement
            .query_map([], |row| row.get::<_, String>(0))
            .map_err(|error| error.to_string())?
            .collect::<Result<HashSet<_>, _>>()
            .map_err(|error| error.to_string())?;
        Ok(ids)
    }

    fn save_gmail_ids(
        &self,
        folder: &str,
        validity: u32,
        ids: &[(u32, String)],
    ) -> Result<(), String> {
        let mut connection = crate::storage::open(&self.path)?;
        let transaction = connection
            .transaction()
            .map_err(|error| error.to_string())?;
        for (uid, gmail_id) in ids {
            let id = format!("imap-{folder}-{validity}-{uid}");
            transaction
                .execute(
                    "INSERT OR REPLACE INTO gmail_imap_ids (thread_id, gmail_id)
                 SELECT id, ?2 FROM threads WHERE id = ?1",
                    params![id, gmail_id],
                )
                .map_err(|error| error.to_string())?;
            transaction
                .execute(
                    "INSERT OR IGNORE INTO thread_categories (thread_id, category_id)
                     SELECT i.thread_id, 'gmail-label:' || m.label_id
                     FROM gmail_imap_ids i JOIN gmail_label_members m
                     ON m.gmail_id = i.gmail_id WHERE i.thread_id = ?1",
                    [&id],
                )
                .map_err(|error| error.to_string())?;
        }
        transaction.commit().map_err(|error| error.to_string())
    }

    fn load_modseq(&self, folder: &str) -> Result<Option<(u32, u64)>, String> {
        let connection = crate::storage::open(&self.path)?;
        let state: Option<(u32, String)> = connection
            .query_row(
                "SELECT uid_validity, highest_modseq FROM imap_sync_state WHERE folder = ?1",
                [folder],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
            .map_err(|error| error.to_string())?;
        Ok(state.and_then(|(validity, value)| value.parse().ok().map(|seq| (validity, seq))))
    }

    fn save_modseq(&self, folder: &str, validity: u32, highest: Option<u64>) -> Result<(), String> {
        let connection = crate::storage::open(&self.path)?;
        if let Some(highest) = highest {
            connection
                .execute(
                    "INSERT OR REPLACE INTO imap_sync_state (folder, uid_validity, highest_modseq)
                 VALUES (?1, ?2, ?3)",
                    params![folder, validity, highest.to_string()],
                )
                .map_err(|error| error.to_string())?;
        } else {
            connection
                .execute("DELETE FROM imap_sync_state WHERE folder = ?1", [folder])
                .map_err(|error| error.to_string())?;
        }
        Ok(())
    }

    fn remote_folders(
        &self,
        session: &mut imap::Session<native_tls::TlsStream<TcpStream>>,
    ) -> Result<Vec<(String, String)>, String> {
        let mailboxes = session
            .list(None, Some("*"))
            .map_err(|error| format!("Lista folderów IMAP: {error}"))?;
        let mut folders = vec![("inbox".into(), "INBOX".into())];
        for (folder, attribute) in [
            ("sent", "\\Sent"),
            ("archive", "\\Archive"),
            ("junk", "\\Junk"),
            ("deleted", "\\Trash"),
        ] {
            if let Some(mailbox) = mailboxes.iter().find(|mailbox| {
                mailbox.attributes().iter().any(|value| {
                    matches!(value, NameAttribute::Custom(name) if name.eq_ignore_ascii_case(attribute))
                })
            }) {
                folders.push((folder.into(), mailbox.name().into()));
            }
        }
        if self.config.google_oauth && !folders.iter().any(|(folder, _)| folder == "archive") {
            if let Some(mailbox) = mailboxes.iter().find(|mailbox| {
                mailbox.attributes().iter().any(|attribute| {
                    matches!(attribute, NameAttribute::Custom(name) if name.eq_ignore_ascii_case("\\All"))
                })
            }) {
                folders.push(("archive".into(), mailbox.name().into()));
            }
        }
        Ok(folders)
    }

    fn folder_search(&self, folder: &str, criteria: &str) -> String {
        if self.config.google_oauth && folder == "archive" {
            // All Mail zawiera również Odebrane. Archiwum wyklucza je oraz Spam i Kosz.
            format!("{criteria} X-GM-RAW \"-in:inbox -in:spam -in:trash\"")
        } else {
            criteria.into()
        }
    }

    fn source_mailbox(
        &self,
        session: &mut imap::Session<native_tls::TlsStream<TcpStream>>,
        folder: &str,
    ) -> Result<String, String> {
        if let Some(encoded) = folder.strip_prefix("custom") {
            if encoded.is_empty()
                || encoded.len() % 2 != 0
                || !encoded.bytes().all(|c| c.is_ascii_hexdigit())
            {
                return Err("Niepoprawny folder IMAP.".into());
            }
            let bytes = (0..encoded.len())
                .step_by(2)
                .map(|index| u8::from_str_radix(&encoded[index..index + 2], 16))
                .collect::<Result<Vec<_>, _>>()
                .map_err(|_| "Niepoprawny folder IMAP.")?;
            let name = String::from_utf8(bytes).map_err(|_| "Niepoprawny folder IMAP.")?;
            if name.chars().any(char::is_control) {
                return Err("Niepoprawny folder IMAP.".into());
            }
            return Ok(name);
        }
        self.remote_folders(session)?
            .into_iter()
            .find(|(name, _)| name == folder)
            .map(|(_, mailbox)| mailbox)
            .ok_or_else(|| {
                "Konflikt: Serwer nie wskazał folderu specjalnego dla tej operacji.".into()
            })
    }

    fn write_remote_cache(
        &self,
        records: &[RemoteRecord],
        existing: &[CachedFlags],
    ) -> Result<(), String> {
        let mut connection = crate::storage::open(&self.path)?;
        connection
            .pragma_update(None, "foreign_keys", "ON")
            .map_err(|error| error.to_string())?;
        let transaction = connection
            .transaction()
            .map_err(|error| error.to_string())?;
        for item in existing {
            transaction
                .execute(
                    "UPDATE threads SET folder=?1, unread=?2, flagged=?3 WHERE id=?4",
                    params![item.folder, item.unread, item.flagged, item.id],
                )
                .map_err(|error| error.to_string())?;
            transaction
                .execute(
                    "UPDATE messages SET unread=?1 WHERE thread_id=?2",
                    params![item.unread, item.id],
                )
                .map_err(|error| error.to_string())?;
        }
        for record in records {
            transaction
                .execute(
                    "INSERT INTO threads
                 (id,folder,sender,sender_email,initials,color,subject,preview,body_html,
                  received_at,time_label,unread,attachment,attachments,flagged,focused)
                 VALUES (?1,?14,?2,?3,?4,'#7181d9',?5,?6,?7,?8,?9,?10,?11,?12,?13,1)
                 ON CONFLICT(id) DO UPDATE SET
                   folder=excluded.folder,sender=excluded.sender,sender_email=excluded.sender_email,
                   subject=excluded.subject,preview=excluded.preview,body_html=excluded.body_html,
                   received_at=excluded.received_at,unread=excluded.unread,
                   flagged=excluded.flagged,attachment=excluded.attachment,
                   attachments=excluded.attachments",
                    params![
                        record.id,
                        record.sender,
                        record.email,
                        record.initials,
                        record.subject,
                        record.preview,
                        record.html,
                        record.date,
                        record.time,
                        record.unread,
                        !record.attachments.is_empty(),
                        serde_json::to_string(&record.attachments)
                            .map_err(|error| error.to_string())?,
                        record.flagged,
                        record.folder,
                    ],
                )
                .map_err(|error| error.to_string())?;
            transaction
                .execute(
                    "INSERT OR REPLACE INTO imap_headers
                     (thread_id,message_id,in_reply_to,references_json) VALUES (?1,?2,?3,?4)",
                    params![
                        record.id,
                        record.headers.message_id,
                        serde_json::to_string(&record.headers.in_reply_to)
                            .map_err(|error| error.to_string())?,
                        serde_json::to_string(&record.headers.references)
                            .map_err(|error| error.to_string())?,
                    ],
                )
                .map_err(|error| error.to_string())?;
            let message_id = format!("{}-message", record.id);
            transaction
                .execute(
                    "INSERT INTO messages
                 (id,thread_id,sender,sender_email,recipient,cc,initials,color,
                  received_at,body_html,unread)
                 VALUES (?1,?2,?3,?4,?5,?6,?7,'#7181d9',?8,?9,?10)
                 ON CONFLICT(id) DO UPDATE SET
                   recipient=excluded.recipient,cc=excluded.cc,
                   body_html=excluded.body_html,unread=excluded.unread",
                    params![
                        message_id,
                        record.id,
                        record.sender,
                        record.email,
                        record.to,
                        record.cc,
                        record.initials,
                        record.date,
                        record.html,
                        record.unread,
                    ],
                )
                .map_err(|error| error.to_string())?;
            transaction
                .execute("DELETE FROM attachments WHERE message_id=?1", [&message_id])
                .map_err(|error| error.to_string())?;
            for attachment in &record.attachments {
                transaction.execute(
                    "INSERT INTO attachments (id,message_id,filename,mime_type,size_bytes,inline)
                     VALUES (?1,?2,?3,?4,?5,?6)",
                    params![
                        attachment.id, message_id, attachment.filename, attachment.mime_type,
                        attachment.size_bytes as i64, attachment.inline,
                    ],
                ).map_err(|error| error.to_string())?;
            }
            transaction
                .execute("DELETE FROM thread_search WHERE id=?1", [&record.id])
                .map_err(|error| error.to_string())?;
            transaction
                .execute(
                    "INSERT INTO thread_search (id,subject,sender,preview,body)
                 VALUES (?1,?2,?3,?4,?5)",
                    params![
                        record.id,
                        record.subject,
                        record.sender,
                        record.preview,
                        record.text
                    ],
                )
                .map_err(|error| error.to_string())?;
        }
        transaction.commit().map_err(|error| error.to_string())
    }

    fn prune_remote_folder(
        &self,
        folder: &str,
        validity: u32,
        remote_uids: &HashSet<u32>,
    ) -> Result<(), String> {
        let mut connection = crate::storage::open(&self.path)?;
        connection
            .pragma_update(None, "foreign_keys", "ON")
            .map_err(|error| error.to_string())?;
        let transaction = connection
            .transaction()
            .map_err(|error| error.to_string())?;
        let ids = {
            let mut statement = transaction
                .prepare(
                    "SELECT t.id FROM threads t
                     JOIN imap_headers h ON h.thread_id = t.id
                     WHERE t.folder = ?1 AND t.id LIKE 'imap-%'",
                )
                .map_err(|error| error.to_string())?;
            let rows = statement
                .query_map([folder], |row| row.get::<_, String>(0))
                .map_err(|error| error.to_string())?;
            rows.collect::<Result<Vec<_>, _>>()
                .map_err(|error| error.to_string())?
        };
        let prefix = format!("imap-{folder}-");
        for id in ids {
            let Some(remainder) = id.strip_prefix(&prefix) else {
                continue;
            };
            let Some((cached_validity, uid)) = remainder.split_once('-') else {
                continue;
            };
            let (Ok(cached_validity), Ok(uid)) =
                (cached_validity.parse::<u32>(), uid.parse::<u32>())
            else {
                continue;
            };
            if cached_validity == validity && remote_uids.contains(&uid) {
                continue;
            }
            transaction
                .execute("DELETE FROM thread_search WHERE id = ?1", [&id])
                .map_err(|error| error.to_string())?;
            transaction
                .execute("DELETE FROM threads WHERE id = ?1", [&id])
                .map_err(|error| error.to_string())?;
        }
        transaction.commit().map_err(|error| error.to_string())
    }

    fn remote_uid(&self, id: &str) -> Result<(String, u32, u32), String> {
        let parts: Vec<_> = id.split('-').collect();
        if parts.len() != 4
            || parts[0] != "imap"
            || !(["inbox", "sent", "archive", "junk", "deleted"].contains(&parts[1])
                || parts[1].starts_with("custom"))
        {
            return Err("Wiadomość nie pochodzi z IMAP.".into());
        }
        let validity = parts[2].parse().map_err(|_| "Niepoprawne UIDVALIDITY")?;
        let uid = parts[3].parse().map_err(|_| "Niepoprawne UID")?;
        let cached = self
            .cache
            .get_thread(id)?
            .ok_or("Brak wiadomości w cache")?;
        if cached.thread.folder != parts[1] {
            return Err("Odśwież skrzynkę, aby pobrać nowy identyfikator wiadomości.".into());
        }
        Ok((parts[1].into(), validity, uid))
    }

    fn change_flag(&self, id: &str, flag: &str, enabled: bool) -> Result<(), String> {
        let (folder, validity, uid) = self.remote_uid(id)?;
        let mut session = self.connect()?;
        let source = self.source_mailbox(&mut session, &folder)?;
        let mailbox = session.select(source).map_err(|error| error.to_string())?;
        if mailbox.uid_validity != Some(validity) {
            return Err("UIDVALIDITY zmieniło się. Odśwież skrzynkę.".into());
        }
        let operation = if enabled {
            "+FLAGS.SILENT"
        } else {
            "-FLAGS.SILENT"
        };
        session
            .uid_store(uid.to_string(), format!("{operation} ({flag})"))
            .map_err(|error| error.to_string())?;
        let _ = session.logout();
        Ok(())
    }

    pub fn apply_offline_flag(&self, id: &str, kind: &str, value: bool) -> Result<(), String> {
        let (folder, validity, uid) = self
            .remote_uid(id)
            .map_err(|error| format!("Konflikt: {error}"))?;
        let (flag, enabled) = match kind {
            "unread" => ("\\Seen", !value),
            "flagged" => ("\\Flagged", value),
            _ => return Err("Konflikt: Nieznany rodzaj operacji.".into()),
        };
        let mut session = self.connect()?;
        let mailbox = self.source_mailbox(&mut session, &folder)?;
        let selected = session
            .select_response_lines(&mailbox)
            .map_err(|error| format!("Wybór folderu: {error}"))?;
        let selected = String::from_utf8_lossy(&selected);
        if response_number(&selected, "[UIDVALIDITY ") != Some(u64::from(validity)) {
            return Err("Konflikt: UIDVALIDITY zmieniło się. Odśwież skrzynkę.".into());
        }
        let response = session
            .uid_fetch_response(&uid.to_string(), "(UID FLAGS)")
            .map_err(|error| format!("Kontrola UID: {error}"))?;
        if !parse_fetch_response(&response)?
            .iter()
            .any(|item| item.uid == uid)
        {
            return Err("Konflikt: Wiadomość nie istnieje w źródłowym folderze.".into());
        }
        match session.uid_store_system_flag(uid, flag, enabled) {
            Ok(()) => {}
            Err(imap::Error::No(_)) => {
                return Err("Konflikt: Serwer odrzucił zmianę flagi.".into());
            }
            Err(error) => return Err(format!("Zapis flagi IMAP: {error}")),
        }
        let _ = session.logout();
        Ok(())
    }

    pub fn apply_offline_move(
        &self,
        id: &str,
        destination: &str,
        before_send: impl FnOnce() -> Result<(), String>,
    ) -> Result<(), String> {
        if !["archive", "junk", "deleted"].contains(&destination) {
            return Err("Konflikt: Nieznany folder docelowy.".into());
        }
        let (folder, validity, uid) = self
            .remote_uid(id)
            .map_err(|error| format!("Konflikt: {error}"))?;
        if folder == destination {
            return Err("Konflikt: Wiadomość jest już w folderze docelowym.".into());
        }
        if self.config.google_oauth && destination == "archive" {
            return crate::gmail_labels::archive_message(self, id, before_send);
        }
        let mut session = self.connect()?;
        self.move_in_session(
            &mut session,
            &folder,
            validity,
            uid,
            destination,
            before_send,
        )?;
        let _ = session.logout();
        Ok(())
    }

    fn move_in_session(
        &self,
        session: &mut imap::Session<native_tls::TlsStream<TcpStream>>,
        folder: &str,
        validity: u32,
        uid: u32,
        destination: &str,
        before_send: impl FnOnce() -> Result<(), String>,
    ) -> Result<(), String> {
        let target = self.source_mailbox(session, destination)?;
        let source = self.source_mailbox(session, folder)?;
        let selected = session
            .select_response_lines(&source)
            .map_err(|error| format!("Wybór folderu: {error}"))?;
        if response_number(&String::from_utf8_lossy(&selected), "[UIDVALIDITY ")
            != Some(u64::from(validity))
        {
            return Err("Konflikt: UIDVALIDITY zmieniło się. Odśwież skrzynkę.".into());
        }
        let response = session
            .uid_fetch_response(&uid.to_string(), "(UID FLAGS)")
            .map_err(|error| format!("Kontrola UID: {error}"))?;
        if !parse_fetch_response(&response)?
            .iter()
            .any(|item| item.uid == uid)
        {
            return Err("Konflikt: Wiadomość nie istnieje w źródłowym folderze.".into());
        }
        let capabilities = session.capabilities().map_err(|error| error.to_string())?;
        let supports_move = capabilities.has_str("MOVE");
        let supports_uidplus = capabilities.has_str("UIDPLUS");
        drop(capabilities);
        if !supports_move && !supports_uidplus {
            return Err("Konflikt: Serwer nie obsługuje bezpiecznego MOVE ani UIDPLUS.".into());
        }
        if target.contains(['\r', '\n']) {
            return Err("Konflikt: Niepoprawna nazwa folderu docelowego.".into());
        }
        // Zapis przed MOVE/COPY pozwala wykryć przerwanie procesu w trakcie.
        before_send()?;
        if supports_move {
            session
                .uid_mv(uid.to_string(), &target)
                .map_err(|error| format!("MOVE IMAP: {error}"))?;
        } else {
            let quoted = format!("\"{}\"", target.replace('\\', "\\\\").replace('"', "\\\""));
            session
                .uid_copy(uid.to_string(), quoted)
                .map_err(|error| format!("COPY IMAP: {error}"))?;
            session
                .uid_store(uid.to_string(), "+FLAGS.SILENT (\\Deleted)")
                .map_err(|error| format!("STORE IMAP: {error}"))?;
            session
                .uid_expunge(uid.to_string())
                .map_err(|error| format!("UID EXPUNGE: {error}"))?;
        }
        Self::verify_source_removed(session, uid)?;
        Ok(())
    }

    fn move_remote(&self, id: &str, folder: &str) -> Result<(), String> {
        if !["archive", "junk", "deleted"].contains(&folder) {
            return Err("Nieobsługiwany folder docelowy IMAP.".into());
        }
        let (source_folder, validity, uid) = self.remote_uid(id)?;
        if source_folder == folder {
            return Err("Wiadomość znajduje się już w tym folderze.".into());
        }
        let mut session = self.connect()?;
        let destination = self.source_mailbox(&mut session, folder)?;
        let source = self.source_mailbox(&mut session, &source_folder)?;
        let mailbox = session.select(source).map_err(|error| error.to_string())?;
        if mailbox.uid_validity != Some(validity) {
            return Err("UIDVALIDITY zmieniło się. Odśwież skrzynkę.".into());
        }
        Self::move_selected(&mut session, uid, &destination)?;
        let _ = session.logout();
        Ok(())
    }

    fn move_selected(
        session: &mut imap::Session<native_tls::TlsStream<TcpStream>>,
        uid: u32,
        destination: &str,
    ) -> Result<(), String> {
        let capabilities = session.capabilities().map_err(|error| error.to_string())?;
        let supports_move = capabilities.has_str("MOVE");
        let supports_uidplus = capabilities.has_str("UIDPLUS");
        drop(capabilities);

        if supports_move {
            match session.uid_mv(uid.to_string(), destination) {
                Ok(()) => return Self::verify_source_removed(session, uid),
                Err(imap::Error::No(_)) => {
                    // MOVE może częściowo się udać. Sprawdź źródłowy UID przed COPY.
                    let remaining = session
                        .uid_search(format!("UID {uid}"))
                        .map_err(|error| format!("Kontrola po MOVE: {error}"))?;
                    if !remaining.contains(&uid) {
                        return Err("MOVE zmieniło stan skrzynki. Odśwież wiadomości.".into());
                    }
                }
                Err(error) => return Err(format!("MOVE IMAP: {error}")),
            }
        }

        if destination.contains(['\r', '\n']) {
            return Err("Niepoprawna nazwa folderu IMAP.".into());
        }
        let quoted_destination = format!(
            "\"{}\"",
            destination.replace('\\', "\\\\").replace('"', "\\\"")
        );
        session
            .uid_copy(uid.to_string(), quoted_destination)
            .map_err(|error| format!("COPY IMAP: {error}"))?;
        session
            .uid_store(uid.to_string(), "+FLAGS.SILENT (\\Deleted)")
            .map_err(|error| {
                format!(
                    "Kopia powstała, oznaczenie źródła nie powiodło się. Odśwież skrzynkę: {error}"
                )
            })?;
        // Bez UIDPLUS źródło pozostaje oznaczone jako usunięte do czasu expunge serwera.
        if supports_uidplus {
            session.uid_expunge(uid.to_string()).map_err(|error| {
                format!(
                    "Kopia powstała, usunięcie źródła nie powiodło się. Odśwież skrzynkę: {error}"
                )
            })?;
        }
        Self::verify_source_removed(session, uid)
    }

    fn verify_source_removed(
        session: &mut imap::Session<native_tls::TlsStream<TcpStream>>,
        uid: u32,
    ) -> Result<(), String> {
        let remaining = session
            .uid_search(format!("UNDELETED UID {uid}"))
            .map_err(|error| format!("Kontrola źródła po przeniesieniu: {error}"))?;
        if remaining.contains(&uid) {
            return Err(
                "Serwer nadal pokazuje wiadomość w źródle. Odśwież skrzynkę przed ponowieniem."
                    .into(),
            );
        }
        Ok(())
    }

    fn delete_remote_from_trash(&self, id: &str) -> Result<(), String> {
        let (folder, validity, uid) = self.remote_uid(id)?;
        if folder != "deleted" {
            return Err("Wiadomość nie znajduje się w Koszu.".into());
        }
        let mut session = self.connect()?;
        let source = self.source_mailbox(&mut session, &folder)?;
        let mailbox = session.select(source).map_err(|error| error.to_string())?;
        if mailbox.uid_validity != Some(validity) {
            return Err("UIDVALIDITY zmieniło się. Odśwież skrzynkę.".into());
        }
        let capabilities = session.capabilities().map_err(|error| error.to_string())?;
        let supports_uidplus = capabilities.has_str("UIDPLUS");
        drop(capabilities);
        session
            .uid_store(uid.to_string(), "+FLAGS.SILENT (\\Deleted)")
            .map_err(|error| format!("Oznaczenie do usunięcia: {error}"))?;
        if supports_uidplus {
            session.uid_expunge(uid.to_string()).map_err(|error| {
                format!("Wiadomość oznaczono do usunięcia. Odśwież skrzynkę: {error}")
            })?;
        }
        let _ = session.logout();
        Ok(())
    }

    fn send_smtp(&self, to: &str, subject: &str, body: &str) -> Result<(), String> {
        self.send_smtp_with_password(to, subject, body, &self.config.password()?)
    }

    fn send_smtp_with_password(
        &self,
        to: &str,
        subject: &str,
        body: &str,
        password: &str,
    ) -> Result<(), String> {
        self.send_smtp_with_headers(to, subject, body, password, None)
    }

    fn reply_headers(&self, id: &str) -> Result<Headers, String> {
        let connection = crate::storage::open(&self.path)?;
        let headers = connection.query_row(
            "SELECT message_id, in_reply_to, references_json FROM imap_headers WHERE thread_id=?1",
            [id],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                ))
            },
        ).map_err(|error| format!("Brak nagłówków odpowiedzi. Odśwież skrzynkę: {error}"))?;
        Ok(Headers {
            message_id: threads::message_ids(&headers.0)
                .into_iter()
                .next()
                .unwrap_or_default(),
            in_reply_to: serde_json::from_str(&headers.1).unwrap_or_default(),
            references: serde_json::from_str(&headers.2).unwrap_or_default(),
        })
    }

    fn send_smtp_with_headers(
        &self,
        to: &str,
        subject: &str,
        body: &str,
        password: &str,
        headers: Option<Headers>,
    ) -> Result<(), String> {
        self.send_smtp_with_files(to, subject, body, password, headers, &[])
    }

    fn send_smtp_with_files(
        &self,
        to: &str,
        subject: &str,
        body: &str,
        password: &str,
        headers: Option<Headers>,
        files: &[crate::compose::OutgoingFile],
    ) -> Result<(), String> {
        self.send_smtp_with_recipients(to, "", subject, body, password, headers, files)
    }

    #[allow(clippy::too_many_arguments)]
    fn send_smtp_with_recipients(
        &self,
        to: &str,
        cc: &str,
        subject: &str,
        body: &str,
        password: &str,
        headers: Option<Headers>,
        files: &[crate::compose::OutgoingFile],
    ) -> Result<(), String> {
        let from = self
            .config
            .email
            .parse()
            .map_err(|error| format!("Nadawca: {error}"))?;
        let mut builder = Message::builder()
            .from(from)
            .subject(subject)
            .message_id(None);
        if let Some(headers) = headers {
            if !headers.message_id.is_empty() {
                let mut references = headers.references;
                if references.is_empty() && headers.in_reply_to.len() == 1 {
                    references = headers.in_reply_to;
                }
                references.retain(|id| threads::message_ids(id).as_slice() == [id.as_str()]);
                references.push(headers.message_id.clone());
                builder = builder
                    .in_reply_to(headers.message_id)
                    .references(references.join(" "));
            }
        }
        let (to, cc) = crate::recipients::recipients(to, cc)?;
        for recipient in to {
            builder = builder.to(recipient);
        }
        for recipient in cc {
            builder = builder.cc(recipient);
        }
        let message = if files.is_empty() {
            builder.body(body.to_owned())
        } else {
            let mut multipart = MultiPart::mixed().singlepart(SinglePart::plain(body.to_owned()));
            for file in files {
                let content_type =
                    ContentType::parse(&file.info.mime_type).map_err(|error| error.to_string())?;
                let attachment = Attachment::new(file.info.filename.clone())
                    .body(file.bytes.clone(), content_type);
                multipart = multipart.singlepart(attachment);
            }
            builder.multipart(multipart)
        }
        .map_err(|error| error.to_string())?;
        self.smtp(password)?
            .send(&message)
            .map_err(|error| format!("Wysyłka SMTP: {error}"))?;
        Ok(())
    }

    fn identify_local_message(&self, id: &str) -> Result<(), String> {
        let mut connection = crate::storage::open(&self.path)?;
        let transaction = connection
            .transaction()
            .map_err(|error| error.to_string())?;
        let initials = self
            .config
            .email
            .chars()
            .take(2)
            .collect::<String>()
            .to_uppercase();
        transaction
            .execute(
                "UPDATE threads SET sender=?1, sender_email=?1, initials=?2 WHERE id=?3",
                params![self.config.email, initials, id],
            )
            .map_err(|error| error.to_string())?;
        transaction
            .execute(
                "UPDATE messages SET sender=?1, sender_email=?1, initials=?2 WHERE thread_id=?3",
                params![self.config.email, initials, id],
            )
            .map_err(|error| error.to_string())?;
        transaction
            .execute(
                "UPDATE thread_search SET sender=?1 WHERE id=?2",
                params![self.config.email, id],
            )
            .map_err(|error| error.to_string())?;
        transaction.commit().map_err(|error| error.to_string())
    }
}

struct FetchedMessage {
    uid: u32,
    unread: bool,
    flagged: bool,
    date: Option<DateTime<chrono::FixedOffset>>,
    body: Option<Vec<u8>>,
}

fn older_uids(
    before: u32,
    mut search: impl FnMut(u32, u32) -> Result<HashSet<u32>, String>,
) -> Result<(Vec<u32>, bool), String> {
    let mut end = before.saturating_sub(1);
    let mut window = 4096_u32;
    let mut found = Vec::new();
    while end > 0 && found.len() <= 50 {
        let start = end.saturating_sub(window - 1).max(1);
        let matches = search(start, end)?;
        found.extend(
            matches
                .into_iter()
                .filter(|uid| *uid >= start && *uid <= end),
        );
        end = start - 1;
        window = window.saturating_mul(2).min(65536);
    }
    found.sort_unstable_by(|left, right| right.cmp(left));
    let more = found.len() > 50;
    found.truncate(50);
    Ok((found, more))
}

fn parse_fetch_response(response: &[u8]) -> Result<Vec<FetchedMessage>, String> {
    let mut messages = Vec::new();
    let mut header = String::new();
    let mut body = None;
    let mut position = 0;

    while position < response.len() {
        let newline = response[position..]
            .iter()
            .position(|byte| *byte == b'\n')
            .ok_or("Niepełna odpowiedź FETCH.")?
            + position;
        let line = &response[position..=newline];
        position = newline + 1;
        let text = String::from_utf8_lossy(line);
        if text.starts_with("* ") {
            if let Some(message) = fetched_header(&header, body.take()) {
                messages.push(message);
            }
            header.clear();
            let words = text.split_whitespace().take(3).collect::<Vec<_>>();
            if words.len() == 3 && words[2].eq_ignore_ascii_case("FETCH") {
                header.push_str(&text);
            }
        } else if !header.is_empty() {
            header.push_str(&text);
        }

        let line = line.strip_suffix(b"\r\n").unwrap_or(line);
        if let Some(prefix) = line.strip_suffix(b"}") {
            if let Some(start) = prefix.iter().rposition(|byte| *byte == b'{') {
                let length = &prefix[start + 1..];
                if !length.is_empty() && length.iter().all(u8::is_ascii_digit) {
                    let length = std::str::from_utf8(length)
                        .ok()
                        .and_then(|value| value.parse::<usize>().ok())
                        .ok_or("Niepoprawna długość literału IMAP.")?;
                    let end = position
                        .checked_add(length)
                        .filter(|end| *end <= response.len())
                        .ok_or("Niepełny literał IMAP.")?;
                    if !header.is_empty() && text.to_ascii_uppercase().contains("BODY[] {") {
                        body = Some(response[position..end].to_vec());
                    }
                    position = end;
                }
            }
        }
    }
    if let Some(message) = fetched_header(&header, body) {
        messages.push(message);
    }
    Ok(messages)
}

fn fetched_header(header: &str, body: Option<Vec<u8>>) -> Option<FetchedMessage> {
    let upper = header.to_ascii_uppercase();
    let words = upper
        .split(|character: char| character.is_whitespace() || matches!(character, '(' | ')'))
        .filter(|word| !word.is_empty())
        .collect::<Vec<_>>();
    let uid = words
        .iter()
        .position(|word| *word == "UID")
        .and_then(|index| words.get(index + 1))?
        .parse()
        .ok()?;
    let flags = upper
        .split_once("FLAGS (")
        .and_then(|(_, rest)| rest.split_once(')').map(|(flags, _)| flags))?;
    let flags = flags.split_whitespace().collect::<Vec<_>>();
    let date = upper
        .find("INTERNALDATE \"")
        .and_then(|index| {
            let start = index + "INTERNALDATE \"".len();
            header[start..].split('"').next()
        })
        .and_then(|value| DateTime::parse_from_str(value.trim(), "%d-%b-%Y %H:%M:%S %z").ok());
    Some(FetchedMessage {
        uid,
        unread: !flags.contains(&"\\SEEN"),
        flagged: flags.contains(&"\\FLAGGED"),
        date,
        body,
    })
}

fn gmail_ids_from_fetch(response: &[u8]) -> Vec<(u32, String)> {
    String::from_utf8_lossy(response)
        .lines()
        .filter_map(|line| {
            let words = line
                .split(|character: char| {
                    character.is_whitespace() || matches!(character, '(' | ')')
                })
                .filter(|word| !word.is_empty())
                .collect::<Vec<_>>();
            let value_after = |key: &str| {
                words
                    .iter()
                    .position(|word| word.eq_ignore_ascii_case(key))
                    .and_then(|index| words.get(index + 1).copied())
            };
            let uid = value_after("UID")?.parse::<u32>().ok()?;
            let gmail_id = value_after("X-GM-MSGID")?.parse::<u64>().ok()?;
            Some((uid, format!("{gmail_id:x}")))
        })
        .collect()
}

fn response_number(response: &str, code: &str) -> Option<u64> {
    response.lines().find_map(|line| {
        let upper = line.to_ascii_uppercase();
        let start = upper.find(code)? + code.len();
        let end = upper[start..].find(']')? + start;
        upper[start..end].trim().parse().ok()
    })
}

fn examine_mailbox(
    session: &mut imap::Session<native_tls::TlsStream<TcpStream>>,
    mailbox: &str,
    condstore: bool,
) -> Result<(u32, Option<u64>), String> {
    if mailbox.contains(['\r', '\n']) {
        return Err("Niepoprawna nazwa folderu IMAP.".into());
    }
    // Odczytujemy kody odpowiedzi bez parsera całej skrzynki. Serwery mogą
    // dodawać własne niezamówione odpowiedzi, których starszy parser nie zna.
    let response = if condstore {
        match session.examine_response_lines(mailbox, true) {
            Err(imap::Error::No(_)) => session.examine_response_lines(mailbox, false),
            result => result,
        }
    } else {
        session.examine_response_lines(mailbox, false)
    }
    .map_err(|error| error.to_string())?;
    let response = String::from_utf8_lossy(&response);
    let validity = response_number(&response, "[UIDVALIDITY ")
        .and_then(|value| u32::try_from(value).ok())
        .ok_or("Serwer nie podał poprawnego UIDVALIDITY.")?;
    let highest = response_number(&response, "[HIGHESTMODSEQ ").filter(|value| *value > 0);
    Ok((validity, highest))
}

struct CachedFlags {
    id: String,
    folder: String,
    unread: bool,
    flagged: bool,
}

struct RemoteRecord {
    id: String,
    folder: String,
    sender: String,
    email: String,
    to: String,
    cc: String,
    initials: String,
    subject: String,
    preview: String,
    html: String,
    text: String,
    date: String,
    time: String,
    unread: bool,
    flagged: bool,
    attachments: Vec<MailAttachment>,
    headers: Headers,
}

fn parse_record(
    folder: &str,
    validity: u32,
    uid: u32,
    bytes: &[u8],
    internal_date: Option<DateTime<chrono::FixedOffset>>,
    unread: bool,
    flagged: bool,
) -> Result<RemoteRecord, String> {
    let mail = mailparse::parse_mail(bytes).map_err(|error| error.to_string())?;
    let header_ids =
        |name| threads::message_ids(&mail.headers.get_first_value(name).unwrap_or_default());
    let headers = Headers {
        message_id: header_ids("Message-ID")
            .into_iter()
            .next()
            .unwrap_or_default(),
        in_reply_to: header_ids("In-Reply-To"),
        references: header_ids("References"),
    };
    let id = format!("imap-{folder}-{validity}-{uid}");
    let from = mail.headers.get_first_value("From").unwrap_or_default();
    let (sender, email) = match mailparse::addrparse(&from) {
        Ok(addresses) => match addresses.first() {
            Some(MailAddr::Single(address)) => (
                address
                    .display_name
                    .clone()
                    .unwrap_or_else(|| address.addr.clone()),
                address.addr.clone(),
            ),
            _ => (from.clone(), from),
        },
        Err(_) => (from.clone(), from),
    };
    let subject = mail
        .headers
        .get_first_value("Subject")
        .unwrap_or_else(|| "(bez tematu)".into());
    let to = mail.headers.get_first_value("To").unwrap_or_default();
    let cc = mail.headers.get_first_value("Cc").unwrap_or_default();
    let date = internal_date
        .map(|date| date.with_timezone(&Local))
        .unwrap_or_else(Local::now);
    let mut plain = Vec::new();
    let mut html = Vec::new();
    let mut attachments = Vec::new();
    collect_parts(&mail, &id, &mut plain, &mut html, &mut attachments);
    let text = plain.join("\n");
    let body_html = if html.is_empty() {
        format!(
            "<p>{}</p>",
            super::demo::escape_html(&text).replace('\n', "<br>")
        )
    } else {
        html.join("\n")
    };
    let preview = if text.is_empty() {
        "(wiadomość HTML)".into()
    } else {
        text.split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .chars()
            .take(120)
            .collect()
    };
    let initials = sender
        .split_whitespace()
        .take(2)
        .filter_map(|word| word.chars().next())
        .collect::<String>()
        .to_uppercase();
    Ok(RemoteRecord {
        id,
        folder: folder.into(),
        sender,
        email,
        to,
        cc,
        initials,
        subject,
        preview,
        html: body_html,
        text,
        date: date.to_rfc3339(),
        time: date.format("%H:%M").to_string(),
        unread,
        flagged,
        attachments,
        headers,
    })
}

fn is_attachment(part: &ParsedMail<'_>) -> bool {
    let disposition = part.get_content_disposition();
    disposition.params.contains_key("filename")
        || part.ctype.params.contains_key("name")
        || disposition.disposition == mailparse::DispositionType::Attachment
}

fn extract_attachment(
    part: &ParsedMail<'_>,
    thread_id: &str,
    attachment_id: &str,
    index: &mut usize,
) -> Result<Option<Vec<u8>>, String> {
    if is_attachment(part) {
        let current_id = format!("{thread_id}-attachment-{index}");
        *index += 1;
        if current_id == attachment_id {
            return part
                .get_body_raw()
                .map(Some)
                .map_err(|error| error.to_string());
        }
        return Ok(None);
    }

    for child in &part.subparts {
        if let Some(bytes) = extract_attachment(child, thread_id, attachment_id, index)? {
            return Ok(Some(bytes));
        }
    }
    Ok(None)
}

fn collect_parts(
    part: &ParsedMail<'_>,
    id: &str,
    plain: &mut Vec<String>,
    html: &mut Vec<String>,
    attachments: &mut Vec<MailAttachment>,
) {
    let disposition = part.get_content_disposition();
    let filename = disposition
        .params
        .get("filename")
        .or_else(|| part.ctype.params.get("name"));
    if is_attachment(part) {
        let size = part
            .get_body_raw()
            .map(|body| body.len())
            .unwrap_or_default();
        attachments.push(MailAttachment {
            id: format!("{id}-attachment-{}", attachments.len()),
            filename: filename.cloned().unwrap_or_else(|| "załącznik".into()),
            mime_type: part.ctype.mimetype.clone(),
            size_bytes: size as u64,
            inline: disposition.disposition == mailparse::DispositionType::Inline,
        });
        return;
    }
    if !part.subparts.is_empty() {
        for child in &part.subparts {
            collect_parts(child, id, plain, html, attachments);
        }
    } else if let Ok(body) = part.get_body() {
        match part.ctype.mimetype.as_str() {
            "text/plain" => plain.push(body),
            "text/html" => html.push(body),
            _ => {}
        }
    }
}

impl ImapSmtpProvider {
    fn attachment_data_with_password(
        &self,
        thread_id: &str,
        attachment_id: &str,
        password: &str,
    ) -> Result<Vec<u8>, String> {
        let conversation = self
            .cache
            .get_thread(thread_id)?
            .ok_or("Nie znaleziono wiadomości.")?;
        let attachment_exists = conversation.messages.iter().any(|message| {
            message
                .attachments
                .iter()
                .any(|file| file.id == attachment_id)
        });
        if !attachment_exists {
            return Err("Załącznik nie należy do tej wiadomości.".into());
        }

        let (folder, validity, uid) = self.remote_uid(thread_id)?;
        let mut session = self.connect_with_password(password)?;
        let mailbox_name = self.source_mailbox(&mut session, &folder)?;
        let (selected_validity, _) = examine_mailbox(&mut session, &mailbox_name, false)?;
        if selected_validity != validity {
            return Err("UIDVALIDITY zmieniło się. Odśwież skrzynkę.".into());
        }

        let response = session
            .uid_fetch_response(&uid.to_string(), "(UID FLAGS BODY.PEEK[])")
            .map_err(|error| format!("Pobieranie załącznika IMAP: {error}"))?;
        let fetched = parse_fetch_response(&response)?;
        let bytes = fetched
            .iter()
            .find(|item| item.uid == uid)
            .and_then(|item| item.body.as_deref())
            .ok_or("Serwer nie zwrócił wiadomości.")?
            .to_vec();
        drop(fetched);
        let _ = session.logout();

        let mail = mailparse::parse_mail(&bytes).map_err(|error| error.to_string())?;
        let mut index = 0;
        extract_attachment(&mail, thread_id, attachment_id, &mut index)?
            .ok_or_else(|| "Załącznik zmienił się na serwerze. Odśwież skrzynkę.".into())
    }
}

impl MailProvider for ImapSmtpProvider {
    fn record_sent_files(
        &self,
        id: &str,
        files: &[crate::compose::OutgoingFile],
    ) -> Result<(), String> {
        self.cache.record_sent_files(id, files)
    }

    fn attachment_data(&self, thread_id: &str, attachment_id: &str) -> Result<Vec<u8>, String> {
        let members = self.conversation_members(thread_id, false)?;
        let owner = members
            .iter()
            .find(|id| attachment_id.starts_with(&format!("{id}-attachment-")))
            .ok_or("Załącznik nie należy do rozmowy.")?;
        if owner.starts_with("gmail-") {
            return crate::gmail_labels::attachment(self, owner, attachment_id);
        }
        self.attachment_data_with_password(owner, attachment_id, &self.config.password()?)
    }

    fn list_threads(
        &self,
        folder: &str,
        query: &str,
        focused: Option<bool>,
        filters: &MailQuickFilters,
    ) -> Result<Vec<MailThread>, String> {
        self.grouped_threads(folder, query, focused, filters, None)
    }

    fn get_thread(&self, id: &str) -> Result<Option<MailConversation>, String> {
        let connection = crate::storage::open(&self.path)?;
        let Some(mut conversation) = DemoProvider::thread_from_connection(&connection, id)? else {
            return Ok(None);
        };
        let mut all_members = self.conversation_members(id, false)?;
        all_members.sort_by_key(|member| member != id);
        let mut seen_message_ids = HashSet::new();
        conversation.thread.message_count = 0;
        conversation.thread.unread = false;
        conversation.thread.flagged = false;
        conversation.thread.categories.clear();
        conversation.messages.clear();
        for member in all_members {
            if let Some(item) = DemoProvider::thread_from_connection(&connection, &member)? {
                if item.thread.folder == conversation.thread.folder {
                    conversation.thread.message_count += 1;
                    conversation.thread.unread |= item.thread.unread;
                    conversation.thread.flagged |= item.thread.flagged;
                    for category in item.thread.categories {
                        if !conversation
                            .thread
                            .categories
                            .iter()
                            .any(|entry| entry.id == category.id)
                        {
                            conversation.thread.categories.push(category);
                        }
                    }
                }
                let message_id: Option<String> = connection
                    .query_row(
                        "SELECT message_id FROM imap_headers WHERE thread_id=?1",
                        [&member],
                        |row| row.get(0),
                    )
                    .optional()
                    .map_err(|error| error.to_string())?;
                let duplicate = message_id
                    .is_some_and(|value| !value.is_empty() && !seen_message_ids.insert(value));
                if !duplicate {
                    conversation.messages.extend(item.messages);
                }
            }
        }
        conversation.messages.sort_by(|left, right| {
            left.received_at
                .cmp(&right.received_at)
                .then_with(|| left.id.cmp(&right.id))
        });
        conversation.thread.conversation_count = Some(conversation.messages.len());
        Ok(Some(conversation))
    }

    fn list_categories(&self) -> Result<Vec<MailCategory>, String> {
        self.cache.list_categories()
    }

    fn toggle_category(&self, thread_id: &str, category_id: &str) -> Result<bool, String> {
        let members = self.conversation_members(thread_id, true)?;
        let mut states = Vec::new();
        for member in members {
            let item = self
                .cache
                .get_thread(&member)?
                .ok_or("Nie znaleziono wiadomości.")?;
            let active = item
                .thread
                .categories
                .iter()
                .any(|category| category.id == category_id);
            states.push((member, active));
        }
        let next = !states.iter().any(|(_, active)| *active);
        for (member, active) in states {
            if active != next {
                self.cache.toggle_category(&member, category_id)?;
            }
        }
        Ok(next)
    }

    fn mark_read_receipt_sent(&self, _message_id: &str) -> Result<(), String> {
        Err("Potwierdzenia odczytu IMAP nie są jeszcze obsługiwane.".into())
    }

    fn set_unread(&self, id: &str, unread: bool) -> Result<(), String> {
        for member in self.conversation_members(id, true)? {
            if member.starts_with("imap-") {
                self.change_flag(&member, "\\Seen", !unread)?;
            }
            self.cache.set_unread(&member, unread)?;
        }
        Ok(())
    }

    fn delete_batch(
        &self,
        ids: &[String],
        permanent: bool,
        progress: &mut dyn FnMut(usize, usize),
    ) -> super::BulkDeleteResult {
        let mut result = super::BulkDeleteResult::default();
        let mut connection = None;
        let mut folders = Vec::new();

        for (index, id) in ids.iter().enumerate() {
            let operation = (|| {
                if permanent {
                    let thread = self.cache.get_thread(id)?.ok_or("Brak konwersacji.")?;
                    if thread.thread.folder != "deleted" {
                        return Err("Konwersacja nie znajduje się w Koszu.".into());
                    }
                }
                let members = self.conversation_members(id, true)?;
                if members.iter().any(|member| member.starts_with("gmail-")) {
                    return Err("Przenieś wiadomość z jej folderu pocztowego.".into());
                }
                for member in members {
                    if member.starts_with("imap-") {
                        if connection.is_none() {
                            let mut session = self.connect()?;
                            folders = self.remote_folders(&mut session)?;
                            connection = Some(session);
                        }
                        let session = connection.as_mut().ok_or("Brak sesji IMAP.")?;
                        let (folder, validity, uid) = self.remote_uid(&member)?;
                        if permanent && folder != "deleted" {
                            return Err("Wiadomość nie znajduje się w Koszu.".into());
                        }
                        if !permanent && folder == "deleted" {
                            return Err("Wiadomość znajduje się już w Koszu.".into());
                        }
                        let mailbox_name = |name: &str| {
                            folders
                                .iter()
                                .find(|(key, _)| key == name)
                                .map(|(_, mailbox)| mailbox.clone())
                                .ok_or_else(|| "Serwer nie wskazał folderu Kosz.".to_string())
                        };
                        let source = mailbox_name(&folder)?;
                        let mailbox = session.select(source).map_err(|error| error.to_string())?;
                        if mailbox.uid_validity != Some(validity) {
                            return Err("UIDVALIDITY zmieniło się. Odśwież skrzynkę.".into());
                        }
                        if permanent {
                            let capabilities =
                                session.capabilities().map_err(|error| error.to_string())?;
                            let uidplus = capabilities.has_str("UIDPLUS");
                            drop(capabilities);
                            session
                                .uid_store(uid.to_string(), "+FLAGS.SILENT (\\Deleted)")
                                .map_err(|error| format!("Oznaczenie do usunięcia: {error}"))?;
                            if uidplus {
                                session.uid_expunge(uid.to_string()).map_err(|error| {
                                    format!("Oznaczono do usunięcia. Odśwież skrzynkę: {error}")
                                })?;
                            }
                        } else {
                            let destination = mailbox_name("deleted")?;
                            Self::move_selected(session, uid, &destination)?;
                        }
                    }
                    if permanent {
                        self.cache.delete_permanently(&member)?;
                    } else {
                        self.cache.move_thread(&member, "deleted")?;
                    }
                }
                Ok::<_, String>(())
            })();
            match operation {
                Ok(()) => result.succeeded.push(id.clone()),
                Err(error) => {
                    result.failed.push((id.clone(), error));
                    // Po błędzie sesja może być zamknięta. Następna operacja otworzy nową.
                    connection = None;
                }
            }
            progress(index + 1, ids.len());
        }
        if let Some(mut session) = connection {
            let _ = session.logout();
        }
        result
    }

    fn move_thread(&self, id: &str, folder: &str) -> Result<(), String> {
        let members = self.conversation_members(id, true)?;
        if members.iter().any(|member| member.starts_with("gmail-")) {
            return Err("Przenieś wiadomość z jej folderu pocztowego.".into());
        }
        for member in members {
            if member.starts_with("imap-") {
                self.move_remote(&member, folder)
                    .map_err(|error| format!("Przeniesiono część rozmowy lub operacja się nie udała. Odśwież skrzynkę: {error}"))?;
            }
            self.cache.move_thread(&member, folder)?;
        }
        Ok(())
    }

    fn delete_permanently(&self, id: &str) -> Result<(), String> {
        if id.starts_with("gmail-") {
            return Err("Usuń wiadomość z folderu Kosz.".into());
        }
        for member in self.conversation_members(id, true)? {
            if member.starts_with("imap-") {
                self.delete_remote_from_trash(&member)?;
            }
            self.cache.delete_permanently(&member)?;
        }
        Ok(())
    }

    fn toggle_flag(&self, id: &str) -> Result<bool, String> {
        let members = self.conversation_members(id, true)?;
        let mut current = Vec::new();
        for member in members {
            let thread = self
                .cache
                .get_thread(&member)?
                .ok_or("Nie znaleziono wiadomości")?;
            current.push((member, thread.thread.flagged));
        }
        let next = !current.iter().any(|(_, flagged)| *flagged);
        for (member, flagged) in current {
            if flagged == next {
                continue;
            }
            if member.starts_with("imap-") {
                self.change_flag(&member, "\\Flagged", next)?;
            }
            self.cache.toggle_flag(&member)?;
        }
        Ok(next)
    }

    fn send_demo_message(
        &self,
        draft_id: Option<&str>,
        to: &str,
        subject: &str,
        body: &str,
    ) -> Result<(), String> {
        self.send_reply(draft_id, None, to, subject, body)
    }

    fn send_reply(
        &self,
        draft_id: Option<&str>,
        reply_to_id: Option<&str>,
        to: &str,
        subject: &str,
        body: &str,
    ) -> Result<(), String> {
        self.send_with_files(draft_id, reply_to_id, to, subject, body, &[])
    }

    fn send_with_files(
        &self,
        draft_id: Option<&str>,
        reply_to_id: Option<&str>,
        to: &str,
        subject: &str,
        body: &str,
        files: &[crate::compose::OutgoingFile],
    ) -> Result<(), String> {
        self.send_with_cc(draft_id, reply_to_id, to, "", subject, body, files)
    }

    fn send_with_cc(
        &self,
        draft_id: Option<&str>,
        reply_to_id: Option<&str>,
        to: &str,
        cc: &str,
        subject: &str,
        body: &str,
        files: &[crate::compose::OutgoingFile],
    ) -> Result<(), String> {
        let headers = reply_to_id.map(|id| self.reply_headers(id)).transpose()?;
        if !cc.trim().is_empty() {
            self.send_smtp_with_recipients(
                to,
                cc,
                subject,
                body,
                &self.config.password()?,
                headers,
                files,
            )?;
        } else if headers.is_some() || !files.is_empty() {
            self.send_smtp_with_files(to, subject, body, &self.config.password()?, headers, files)?;
        } else {
            self.send_smtp(to, subject, body)?;
        }
        // Po udanym SMTP błąd zapisu lokalnego nie może powodować ponownej wysyłki.
        let saved = (|| {
            let id = self.cache.save_draft(draft_id, to, subject, body)?;
            self.cache.send_demo_message(Some(&id), to, subject, body)?;
            self.cache.set_local_cc(&id, cc)?;
            self.identify_local_message(&id)
        })();
        saved.map_err(|error| {
            format!(
                "Wysłano przez SMTP. Nie zapisano lokalnej kopii. Nie wysyłaj ponownie: {error}"
            )
        })
    }

    fn save_draft(
        &self,
        id: Option<&str>,
        to: &str,
        subject: &str,
        body: &str,
    ) -> Result<String, String> {
        let id = self.cache.save_draft(id, to, subject, body)?;
        self.identify_local_message(&id)?;
        Ok(id)
    }

    fn save_reply_draft(
        &self,
        id: Option<&str>,
        reply_to_id: Option<&str>,
        to: &str,
        subject: &str,
        body: &str,
    ) -> Result<String, String> {
        let id = self.save_draft(id, to, subject, body)?;
        let connection = crate::storage::open(&self.path)?;
        if let Some(reply_to_id) = reply_to_id {
            connection.execute(
                "INSERT OR REPLACE INTO draft_reply_links (draft_id, reply_to_id) VALUES (?1, ?2)",
                params![id, reply_to_id],
            ).map_err(|error| error.to_string())?;
        } else {
            connection
                .execute("DELETE FROM draft_reply_links WHERE draft_id=?1", [&id])
                .map_err(|error| error.to_string())?;
        }
        Ok(id)
    }

    fn draft_reply_to(&self, id: &str) -> Result<Option<String>, String> {
        let connection = crate::storage::open(&self.path)?;
        connection
            .query_row(
                "SELECT reply_to_id FROM draft_reply_links WHERE draft_id=?1",
                [id],
                |row| row.get(0),
            )
            .optional()
            .map_err(|error| error.to_string())
    }

    fn delete_draft(&self, id: &str) -> Result<(), String> {
        self.cache.delete_draft(id)
    }

    fn unread_count(&self, folder: &str) -> Result<usize, String> {
        self.cache.unread_count(folder)
    }

    fn unread_counts(&self, folders: &[&str]) -> Result<Vec<usize>, String> {
        self.cache.unread_counts(folders)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sync_socket_guard_interrupts_when_stopping() {
        use std::sync::atomic::{AtomicBool, Ordering};

        let (interrupted, received) = mpsc::channel();
        let continuing = Arc::new(AtomicBool::new(true));
        let signal = continuing.clone();
        let _guard = SyncSocketGuard::new(
            move || {
                let _ = interrupted.send(());
            },
            Arc::new(move || signal.load(Ordering::Acquire)),
        );
        continuing.store(false, Ordering::Release);
        assert!(received.recv_timeout(Duration::from_secs(3)).is_ok());
    }

    #[test]
    fn history_search_uses_bounded_ranges_and_keeps_newest_uids() {
        let mut ranges = Vec::new();
        let (uids, more) = older_uids(1_000_000, |start, end| {
            ranges.push((start, end));
            Ok((end - 70..=end).collect())
        })
        .unwrap();
        assert_eq!(ranges.len(), 1);
        assert!(ranges[0].0 > 990_000);
        assert_eq!(uids.len(), 50);
        assert_eq!(uids[0], 999_999);
        assert!(more);
    }

    #[test]
    fn history_search_handles_sparse_and_empty_mailboxes() {
        let (uids, more) = older_uids(9000, |start, end| {
            Ok([1, 25, 8500]
                .into_iter()
                .filter(|uid| *uid >= start && *uid <= end)
                .collect())
        })
        .unwrap();
        assert_eq!(uids, vec![8500, 25, 1]);
        assert!(!more);
        assert_eq!(
            older_uids(1, |_, _| panic!("Unexpected search")).unwrap(),
            (Vec::new(), false)
        );
    }
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpListener;
    use std::process::Command;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::thread;

    #[test]
    fn unexpected_imap_tag_returns_error_without_panicking() {
        #[derive(Debug)]
        struct ScriptedStream(std::io::Cursor<Vec<u8>>);

        impl std::io::Read for ScriptedStream {
            fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
                std::io::Read::read(&mut self.0, buffer)
            }
        }

        impl std::io::Write for ScriptedStream {
            fn write(&mut self, buffer: &[u8]) -> std::io::Result<usize> {
                Ok(buffer.len())
            }

            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        let response = b"a1 OK login\r\na1 OK late response\r\n".to_vec();
        let stream = ScriptedStream(std::io::Cursor::new(response));
        let client = imap::Client::new(stream);
        let mut session = client.login("test", "test").unwrap();
        assert!(session.run_command_and_read_response("NOOP").is_err());
    }

    #[test]
    fn parses_fetch_with_literals_and_extension_fields() {
        let body = b"Subject: Test\r\n\r\n* 9 FETCH fake\r\n";
        let mut response = format!(
            "* OK [X-UNKNOWN extension] notice\r\n* 2 FETCH (BODY[] {{{}}}\r\n",
            body.len()
        )
        .into_bytes();
        response.extend_from_slice(body);
        response.extend_from_slice(
            b" UID 42 FLAGS (\\Seen \\Flagged) INTERNALDATE \"25-Dec-2026 12:00:00 +0000\" X-EXTRA 7)\r\n",
        );
        response.extend_from_slice(b"* 3 FETCH (UID 43 FLAGS ())\r\n");
        let messages = parse_fetch_response(&response).unwrap();
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0].uid, 42);
        assert!(!messages[0].unread);
        assert!(messages[0].flagged);
        assert!(messages[0].date.is_some());
        assert_eq!(messages[0].body.as_deref(), Some(body.as_slice()));
        assert!(messages[1].unread);
    }

    #[test]
    fn parses_gmail_message_ids_from_imap_metadata() {
        let response = b"* 4 FETCH (UID 42 X-GM-MSGID 18446744073709551615)\r\n";
        assert_eq!(
            gmail_ids_from_fetch(response),
            vec![(42, "ffffffffffffffff".into())]
        );
        assert!(gmail_ids_from_fetch(b"* 1 FETCH (UID 2 FLAGS ())\r\n").is_empty());
    }

    #[test]
    fn parses_multipart_mail_and_escapes_plain_text() {
        let bytes = b"From: Anna <anna@example.org>\r\n\
Subject: Test\r\nContent-Type: multipart/mixed; boundary=abc\r\n\r\n\
--abc\r\nContent-Type: text/plain\r\n\r\nHello <world>\r\n\
--abc\r\nContent-Type: application/pdf\r\n\
Content-Disposition: attachment; filename=report.pdf\r\n\r\nPDF\r\n--abc--\r\n";
        let record = parse_record("inbox", 42, 7, bytes, None, true, false).unwrap();
        assert_eq!(record.id, "imap-inbox-42-7");
        assert_eq!(record.email, "anna@example.org");
        assert!(record.html.contains("&lt;world&gt;"));
        assert_eq!(record.attachments[0].filename, "report.pdf");
    }

    #[test]
    fn groups_replies_per_folder_and_reads_across_folders() {
        let path = std::env::temp_dir().join(format!(
            "goshawk-threads-{}.sqlite3",
            Local::now().timestamp_nanos_opt().unwrap_or_default()
        ));
        crate::db::initialize_cache(&path).unwrap();
        let config = AccountConfig {
            id: "test".into(),
            email: "me@example.org".into(),
            imap_host: "localhost".into(),
            imap_port: 993,
            smtp_host: "localhost".into(),
            smtp_port: 465,
            smtp_starttls: false,
            google_oauth: false,
        };
        let provider = ImapSmtpProvider::new(config, path.clone());
        let messages = [
            ("inbox", 1, "Message-ID: <a@example.org>"),
            (
                "inbox",
                2,
                "Message-ID: <b@example.org>\r\nIn-Reply-To: <a@example.org>",
            ),
            (
                "sent",
                3,
                "Message-ID: <c@example.org>\r\nReferences: <a@example.org> <b@example.org>",
            ),
            ("inbox", 4, "Message-ID: <d@example.org>"),
        ];
        let records = messages
            .iter()
            .map(|(folder, uid, headers)| {
                let raw = format!(
                    "From: Anna <anna@example.org>\r\nSubject: Test\r\n{headers}\r\n\r\nHello"
                );
                parse_record(folder, 42, *uid, raw.as_bytes(), None, true, false).unwrap()
            })
            .collect::<Vec<_>>();
        provider.write_remote_cache(&records, &[]).unwrap();
        let inbox = provider
            .list_threads("inbox", "", None, &MailQuickFilters::default())
            .unwrap();
        assert_eq!(inbox.len(), 2);
        assert!(inbox.iter().any(|thread| thread.message_count == 2));
        let grouped = inbox
            .iter()
            .find(|thread| thread.message_count == 2)
            .unwrap();
        assert_eq!(grouped.conversation_count, Some(3));
        let conversation = provider.get_thread(&grouped.id).unwrap().unwrap();
        assert_eq!(conversation.messages.len(), 3);
        assert_eq!(
            provider
                .conversation_members(&grouped.id, true)
                .unwrap()
                .len(),
            2
        );
        let draft = provider
            .save_reply_draft(
                None,
                Some(&grouped.id),
                "anna@example.org",
                "Re: Test",
                "Hello",
            )
            .unwrap();
        assert_eq!(
            provider.draft_reply_to(&draft).unwrap(),
            Some(grouped.id.clone())
        );
        provider
            .prune_remote_folder("inbox", 42, &HashSet::from([1, 4]))
            .unwrap();
        let cached = provider.cached_remote_ids().unwrap();
        assert!(cached.contains("imap-inbox-42-1"));
        assert!(!cached.contains("imap-inbox-42-2"));
        assert!(cached.contains("imap-sent-42-3"));
        assert!(provider.cache.get_thread(&draft).unwrap().is_some());
        provider
            .prune_remote_folder("inbox", 43, &HashSet::from([1, 4]))
            .unwrap();
        assert!(!provider
            .cached_remote_ids()
            .unwrap()
            .contains("imap-inbox-42-1"));
        std::fs::remove_file(path).unwrap();
    }

    fn serve_imap(
        stream: native_tls::TlsStream<TcpStream>,
        uidplus: &AtomicBool,
        body_fetches: &AtomicUsize,
        batch_mode: &AtomicBool,
        idle_mode: &AtomicUsize,
        modseq: &AtomicUsize,
        changed_fetches: &AtomicUsize,
    ) {
        let mut reader = BufReader::new(stream);
        reader.get_mut().write_all(b"* OK test IMAP\r\n").unwrap();
        let message = b"From: Anna <anna@example.org>\r\nSubject: Test\r\n\
Content-Type: multipart/mixed; boundary=test\r\n\r\n\
--test\r\nContent-Type: text/plain\r\n\r\nLocal test\r\n\
--test\r\nContent-Type: application/pdf\r\n\
Content-Disposition: attachment; filename=report.pdf\r\n\
Content-Transfer-Encoding: base64\r\n\r\nUERG\r\n--test--\r\n";
        let mut copied = false;
        let mut marked = false;
        let mut idle_tag: Option<String> = None;
        loop {
            let mut line = String::new();
            if reader.read_line(&mut line).unwrap_or_default() == 0 {
                break;
            }
            if line.trim() == "DONE" {
                let tag = idle_tag.take().expect("IDLE tag");
                write!(reader.get_mut(), "{tag} OK IDLE done\r\n").unwrap();
                continue;
            }
            let mut words = line.split_whitespace();
            let tag = words.next().unwrap();
            let command = words.next().unwrap_or("").to_uppercase();
            let response = match command.as_str() {
                "IDLE" if idle_mode.load(Ordering::Relaxed) > 0 => {
                    idle_tag = Some(tag.to_owned());
                    reader.get_mut().write_all(b"+ idling\r\n").unwrap();
                    if idle_mode.load(Ordering::Relaxed) == 1 {
                        reader.get_mut().write_all(b"* 2 EXISTS\r\n").unwrap();
                    }
                    continue;
                }
                "CAPABILITY" if idle_mode.load(Ordering::Relaxed) == 4 => {
                    "* CAPABILITY IMAP4rev1 UIDPLUS\r\n".into()
                }
                "CAPABILITY" if idle_mode.load(Ordering::Relaxed) > 0 => {
                    "* CAPABILITY IMAP4rev1 IDLE MOVE UIDPLUS\r\n".into()
                }
                "CAPABILITY" if modseq.load(Ordering::Relaxed) > 0 => {
                    "* CAPABILITY IMAP4rev1 CONDSTORE MOVE UIDPLUS\r\n".into()
                }
                "CAPABILITY" if uidplus.load(Ordering::Relaxed) => {
                    "* CAPABILITY IMAP4rev1 MOVE UIDPLUS\r\n".into()
                }
                "CAPABILITY" => "* CAPABILITY IMAP4rev1 MOVE\r\n".into(),
                "LIST" if batch_mode.load(Ordering::Relaxed) => {
                    "* LIST (\\Sent) \"/\" \"Sent\"\r\n* LIST (\\Trash) \"/\" \"Trash\"\r\n".into()
                }
                "LIST" => "* LIST (\\Sent) \"/\" \"Sent\"\r\n".into(),
                "EXAMINE" if line.contains("CONDSTORE") => format!(
                    "* OK [X-UNKNOWN extension] extension\r\n* 9 FETCH (BODY[HEADER] {{4}}\r\ntest)\r\n* 1 EXISTS\r\n* OK [UIDVALIDITY 42] valid\r\n* OK [HIGHESTMODSEQ {}] highest\r\n",
                    modseq.load(Ordering::Relaxed)
                ),
                "EXAMINE" => "* OK [X-UNKNOWN extension] extension\r\n* 9 FETCH (BODY[HEADER] {4}\r\ntest)\r\n* 1 EXISTS\r\n* OK [UIDVALIDITY 42] valid\r\n".to_string(),
                "SELECT" if idle_mode.load(Ordering::Relaxed) == 6 => break,
                "SELECT" => "* 1 EXISTS\r\n* OK [UIDVALIDITY 42] valid\r\n".to_string(),
                "UID" if line.contains("SEARCH") && line.contains("TEXT {") => {
                    let length = line.split('{').nth(1).unwrap()
                        .trim_end_matches(['}', '\r', '\n']).parse::<usize>().unwrap();
                    reader.get_mut().write_all(b"+ literal ready\r\n").unwrap();
                    let mut literal = vec![0; length + 2];
                    reader.read_exact(&mut literal).unwrap();
                    assert_eq!(&literal[..length], "faktura łąka".as_bytes());
                    assert_eq!(&literal[length..], b"\r\n");
                    "* SEARCH 7\r\n".into()
                }
                "UID" if line.contains("SEARCH") && line.contains("UNDELETED") && marked => {
                    "* SEARCH\r\n".into()
                }
                "UID" if line.contains("SEARCH") => "* SEARCH 7\r\n".into(),
                // Serwer może zerwać połączenie po przyjęciu MOVE, przed odpowiedzią.
                "UID" if line.contains("MOVE") && idle_mode.load(Ordering::Relaxed) == 5 => break,
                "UID" if line.contains("MOVE") && idle_mode.load(Ordering::Relaxed) == 3 => {
                    marked = true;
                    String::new()
                }
                "UID" if line.contains("MOVE") => {
                    write!(reader.get_mut(), "{tag} NO Operation forbidden\r\n").unwrap();
                    continue;
                }
                "UID" if line.contains("COPY") => {
                    copied = true;
                    String::new()
                }
                "UID" if line.contains("STORE") && idle_mode.load(Ordering::Relaxed) == 7 => break,
                "UID" if line.contains("STORE") &&
                    (line.contains("\\Seen") || line.contains("\\Flagged")) => String::new(),
                "UID" if line.contains("STORE") => {
                    assert!(copied);
                    marked = true;
                    String::new()
                }
                "UID" if line.contains("EXPUNGE") => {
                    assert!(uidplus.load(Ordering::Relaxed));
                    assert!(marked);
                    "* 1 EXPUNGE\r\n".into()
                }
                "UID" if line.contains("CHANGEDSINCE") => {
                    changed_fetches.fetch_add(1, Ordering::Relaxed);
                    "* 1 FETCH (UID 7 FLAGS (\\Seen) MODSEQ (101))\r\n".into()
                }
                "UID" if line.contains("FETCH") && !line.contains("BODY.PEEK") => {
                    "* OK [X-UNKNOWN extension] extension\r\n* 1 FETCH (UID 7 FLAGS () X-EXTRA 7)\r\n".into()
                }
                "UID" if line.contains("FETCH") => {
                    body_fetches.fetch_add(1, Ordering::Relaxed);
                    let mut response = format!(
                        "* 1 FETCH (UID 7 FLAGS () INTERNALDATE \"25-Dec-2026 12:00:00 +0000\" BODY[] {{{}}}\r\n",
                        message.len()
                    ).into_bytes();
                    response.extend_from_slice(message);
                    response.extend_from_slice(b")\r\n");
                    reader.get_mut().write_all(&response).unwrap();
                    String::new()
                }
                "LOGOUT" => {
                    write!(reader.get_mut(), "* BYE done\r\n{tag} OK logout\r\n").unwrap();
                    break;
                }
                _ => String::new(),
            };
            write!(reader.get_mut(), "{response}{tag} OK done\r\n").unwrap();
            reader.get_mut().flush().unwrap();
        }
    }

    fn serve_smtp(stream: native_tls::TlsStream<TcpStream>, messages: &Mutex<Vec<String>>) {
        let mut reader = BufReader::new(stream);
        reader
            .get_mut()
            .write_all(b"220 localhost ready\r\n")
            .unwrap();
        let mut data = false;
        let mut message = String::new();
        loop {
            let mut line = String::new();
            if reader.read_line(&mut line).unwrap_or_default() == 0 {
                break;
            }
            if data {
                if line == ".\r\n" {
                    messages.lock().unwrap().push(std::mem::take(&mut message));
                    data = false;
                    reader.get_mut().write_all(b"250 queued\r\n").unwrap();
                } else {
                    message.push_str(&line);
                }
                continue;
            }
            let command = line.split_whitespace().next().unwrap_or("").to_uppercase();
            let response = match command.as_str() {
                "EHLO" => "250-localhost\r\n250 AUTH PLAIN\r\n",
                "AUTH" => "235 authenticated\r\n",
                "DATA" => {
                    data = true;
                    "354 continue\r\n"
                }
                "QUIT" => {
                    reader.get_mut().write_all(b"221 bye\r\n").unwrap();
                    break;
                }
                _ => "250 OK\r\n",
            };
            reader.get_mut().write_all(response.as_bytes()).unwrap();
        }
    }

    #[test]
    #[ignore = "Wymaga openssl CLI i lokalnych portów TCP"]
    fn local_tls_imap_smtp_roundtrip() {
        let directory = std::env::temp_dir().join(format!(
            "goshawk-protocol-test-{}",
            Local::now().timestamp_nanos_opt().unwrap_or_default()
        ));
        std::fs::create_dir_all(&directory).unwrap();
        let run = |arguments: &[&str]| {
            assert!(Command::new("openssl")
                .current_dir(&directory)
                .args(arguments)
                .output()
                .unwrap()
                .status
                .success());
        };
        run(&[
            "req",
            "-x509",
            "-newkey",
            "rsa:2048",
            "-nodes",
            "-days",
            "1",
            "-subj",
            "/CN=localhost",
            "-addext",
            "subjectAltName=DNS:localhost",
            "-keyout",
            "key.pem",
            "-out",
            "cert.pem",
        ]);
        run(&[
            "pkcs12",
            "-export",
            "-inkey",
            "key.pem",
            "-in",
            "cert.pem",
            "-passout",
            "pass:test",
            "-out",
            "identity.p12",
        ]);
        let root = std::fs::read(directory.join("cert.pem")).unwrap();
        let identity = native_tls::Identity::from_pkcs12(
            &std::fs::read(directory.join("identity.p12")).unwrap(),
            "test",
        )
        .unwrap();
        let acceptor = native_tls::TlsAcceptor::new(identity).unwrap();
        let imap = TcpListener::bind("127.0.0.1:0").unwrap();
        let smtp = TcpListener::bind("127.0.0.1:0").unwrap();
        let imap_port = imap.local_addr().unwrap().port();
        let smtp_port = smtp.local_addr().unwrap().port();
        imap.set_nonblocking(true).unwrap();
        smtp.set_nonblocking(true).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let uidplus = Arc::new(AtomicBool::new(true));
        let body_fetches = Arc::new(AtomicUsize::new(0));
        let imap_connections = Arc::new(AtomicUsize::new(0));
        let batch_mode = Arc::new(AtomicBool::new(false));
        let idle_mode = Arc::new(AtomicUsize::new(0));
        let modseq = Arc::new(AtomicUsize::new(0));
        let changed_fetches = Arc::new(AtomicUsize::new(0));
        let messages = Arc::new(Mutex::new(Vec::new()));
        let mut servers = Vec::new();
        for (listener, is_imap) in [(imap, true), (smtp, false)] {
            let stop = stop.clone();
            let acceptor = acceptor.clone();
            let messages = messages.clone();
            let uidplus = uidplus.clone();
            let body_fetches = body_fetches.clone();
            let imap_connections = imap_connections.clone();
            let batch_mode = batch_mode.clone();
            let idle_mode = idle_mode.clone();
            let modseq = modseq.clone();
            let changed_fetches = changed_fetches.clone();
            servers.push(thread::spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    if let Ok((stream, _)) = listener.accept() {
                        stream
                            .set_read_timeout(Some(Duration::from_secs(5)))
                            .unwrap();
                        let stream = acceptor.accept(stream).unwrap();
                        if is_imap {
                            imap_connections.fetch_add(1, Ordering::Relaxed);
                            serve_imap(
                                stream,
                                &uidplus,
                                &body_fetches,
                                &batch_mode,
                                &idle_mode,
                                &modseq,
                                &changed_fetches,
                            );
                        } else {
                            serve_smtp(stream, &messages);
                        }
                    } else {
                        thread::sleep(Duration::from_millis(5));
                    }
                }
            }));
        }
        let path = directory.join("cache.sqlite3");
        crate::db::initialize_cache(&path).unwrap();
        let config = AccountConfig {
            id: "test".into(),
            email: "me@example.org".into(),
            imap_host: "localhost".into(),
            imap_port,
            smtp_host: "localhost".into(),
            smtp_port,
            smtp_starttls: false,
            google_oauth: false,
        };
        let mut provider = ImapSmtpProvider::new(config, path);
        provider.test_root = Some(root);
        assert!(matches!(
            provider.watch_inbox_with_password("test", || true, || {}, Duration::from_millis(100)),
            Ok(IdleWatchResult::Unsupported)
        ));
        idle_mode.store(1, Ordering::Relaxed);
        assert!(matches!(
            provider.watch_inbox_with_password("test", || true, || {}, Duration::from_millis(100)),
            Ok(IdleWatchResult::Changed)
        ));
        assert!(matches!(
            provider.watch_inbox_with_password("test", || false, || {}, Duration::from_millis(100)),
            Ok(IdleWatchResult::Stopped)
        ));
        idle_mode.store(2, Ordering::Relaxed);
        let checks = AtomicUsize::new(0);
        assert!(matches!(
            provider.watch_inbox_with_password(
                "test",
                || checks.fetch_add(1, Ordering::Relaxed) == 0,
                || {},
                Duration::from_millis(100),
            ),
            Ok(IdleWatchResult::Stopped)
        ));
        idle_mode.store(0, Ordering::Relaxed);
        provider.test_connection("test").unwrap();
        let mut session = provider.connect_with_password("test").unwrap();
        assert!(session
            .uid_search_text("faktura łąka")
            .unwrap()
            .contains(&7));
        session.select("INBOX").unwrap();
        ImapSmtpProvider::move_selected(&mut session, 7, "Trash").unwrap();
        session.logout().unwrap();
        uidplus.store(false, Ordering::Relaxed);
        let mut session = provider.connect_with_password("test").unwrap();
        session.select("INBOX").unwrap();
        ImapSmtpProvider::move_selected(&mut session, 7, "Trash").unwrap();
        session.logout().unwrap();
        uidplus.store(true, Ordering::Relaxed);
        assert_eq!(provider.synchronize_with_password("test").unwrap(), 2);
        assert_eq!(body_fetches.load(Ordering::Relaxed), 2);
        batch_mode.store(true, Ordering::Relaxed);
        let mut session = provider.connect_with_password("test").unwrap();
        let mut started = false;
        let result = provider.move_in_session(&mut session, "inbox", 42, 7, "deleted", || {
            started = true;
            Ok(())
        });
        assert!(started, "Preflight: {result:?}");
        assert!(result.unwrap_err().contains("MOVE IMAP"));
        session.logout().unwrap();
        for mode in [3, 4] {
            idle_mode.store(mode, Ordering::Relaxed);
            let mut session = provider.connect_with_password("test").unwrap();
            let mut started = false;
            provider
                .move_in_session(&mut session, "inbox", 42, 7, "deleted", || {
                    started = true;
                    Ok(())
                })
                .unwrap();
            assert!(started);
            session.logout().unwrap();
        }
        idle_mode.store(0, Ordering::Relaxed);
        batch_mode.store(false, Ordering::Relaxed);
        modseq.store(100, Ordering::Relaxed);
        provider.synchronize_with_password("test").unwrap();
        assert_eq!(provider.load_modseq("inbox").unwrap(), Some((42, 100)));
        modseq.store(101, Ordering::Relaxed);
        provider.synchronize_with_password("test").unwrap();
        assert_eq!(changed_fetches.load(Ordering::Relaxed), 2);
        assert_eq!(provider.load_modseq("inbox").unwrap(), Some((42, 101)));
        assert_eq!(provider.unread_count("inbox").unwrap(), 0);
        assert_eq!(body_fetches.load(Ordering::Relaxed), 2);
        modseq.store(0, Ordering::Relaxed);
        assert_eq!(provider.synchronize_with_password("test").unwrap(), 2);
        assert_eq!(body_fetches.load(Ordering::Relaxed), 2);
        crate::storage::open(&provider.path)
            .unwrap()
            .execute(
                "DELETE FROM imap_headers WHERE thread_id='imap-inbox-42-7'",
                [],
            )
            .unwrap();
        assert_eq!(provider.synchronize_with_password("test").unwrap(), 2);
        assert_eq!(body_fetches.load(Ordering::Relaxed), 3);
        assert_eq!(
            provider
                .attachment_data_with_password(
                    "imap-inbox-42-7",
                    "imap-inbox-42-7-attachment-0",
                    "test"
                )
                .unwrap(),
            b"PDF"
        );
        assert!(provider
            .attachment_data_with_password("imap-inbox-42-7", "imap-sent-42-7-attachment-0", "test")
            .is_err());
        let threads = provider
            .list_threads("inbox", "Local", None, &MailQuickFilters::default())
            .unwrap();
        assert_eq!(threads.len(), 1);
        assert_eq!(
            provider
                .list_threads("sent", "", None, &MailQuickFilters::default())
                .unwrap()
                .len(),
            1
        );
        provider
            .send_smtp_with_password("anna@example.org", "Reply", "Hello", "test")
            .unwrap();
        assert!(messages.lock().unwrap()[0].contains("Hello"));
        provider
            .send_smtp_with_headers(
                "anna@example.org",
                "Re: Test",
                "Reply",
                "test",
                Some(Headers {
                    message_id: "<parent@example.org>".into(),
                    references: vec!["<root@example.org>".into()],
                    ..Headers::default()
                }),
            )
            .unwrap();
        let sent = messages.lock().unwrap();
        assert!(sent[1].contains("In-Reply-To: <parent@example.org>"));
        assert!(sent[1].contains("References: <root@example.org> <parent@example.org>"));
        drop(sent);
        let files = vec![crate::compose::OutgoingFile {
            info: crate::compose::FileInfo {
                id: "test".into(),
                filename: "report.pdf".into(),
                mime_type: "application/pdf".into(),
                size_bytes: 4,
            },
            bytes: vec![0, 1, 2, 255],
        }];
        provider
            .send_smtp_with_files("anna@example.org", "Plik", "Treść", "test", None, &files)
            .unwrap();
        let sent = messages.lock().unwrap();
        let mail = mailparse::parse_mail(sent[2].as_bytes()).unwrap();
        assert_eq!(mail.ctype.mimetype, "multipart/mixed");
        assert_eq!(mail.subparts[1].get_body_raw().unwrap(), files[0].bytes);
        assert_eq!(
            mail.subparts[1]
                .get_content_disposition()
                .params
                .get("filename"),
            Some(&"report.pdf".to_string())
        );
        drop(sent);
        provider
            .send_smtp_with_recipients(
                "anna@example.org",
                "ola@example.org; jan@example.org",
                "Kopia",
                "Treść",
                "test",
                None,
                &[],
            )
            .unwrap();
        let sent = messages.lock().unwrap();
        assert!(sent[3].contains("Cc: ola@example.org, jan@example.org"));
        drop(sent);
        provider.test_password = Some("test".into());
        crate::offline::enqueue(&provider, "imap-inbox-42-7", "flagged", true).unwrap();
        assert_eq!(crate::offline::status(&provider).unwrap().pending, 1);
        crate::offline::process(&provider).unwrap();
        assert_eq!(crate::offline::status(&provider).unwrap().pending, 0);
        // Zapis flagi jest idempotentny i może zostać ponowiony po utracie odpowiedzi.
        idle_mode.store(7, Ordering::Relaxed);
        crate::offline::enqueue(&provider, "imap-inbox-42-7", "flagged", false).unwrap();
        assert!(crate::offline::process(&provider).is_err());
        assert_eq!(crate::offline::status(&provider).unwrap().pending, 1);
        idle_mode.store(0, Ordering::Relaxed);
        crate::offline::process(&provider).unwrap();
        assert_eq!(crate::offline::status(&provider).unwrap().pending, 0);
        batch_mode.store(true, Ordering::Relaxed);
        crate::offline::enqueue_move(&provider, "imap-inbox-42-7", "deleted").unwrap();
        crate::offline::process(&provider).unwrap();
        assert_eq!(crate::offline::status(&provider).unwrap().blocked, 1);
        crate::offline::discard_blocked(&provider).unwrap();
        // Awaria przed wysłaniem MOVE pozwala bezpiecznie ponowić operację.
        idle_mode.store(6, Ordering::Relaxed);
        crate::offline::enqueue_move(&provider, "imap-inbox-42-7", "deleted").unwrap();
        assert!(crate::offline::process(&provider).is_err());
        assert_eq!(crate::offline::status(&provider).unwrap().pending, 1);
        // Brak odpowiedzi po wysłaniu MOVE wymaga ręcznego sprawdzenia.
        idle_mode.store(5, Ordering::Relaxed);
        crate::offline::process(&provider).unwrap();
        assert_eq!(crate::offline::status(&provider).unwrap().blocked, 1);
        let connections = imap_connections.load(Ordering::Relaxed);
        crate::offline::process(&provider).unwrap();
        assert_eq!(imap_connections.load(Ordering::Relaxed), connections);
        crate::offline::discard_blocked(&provider).unwrap();
        idle_mode.store(3, Ordering::Relaxed);
        crate::offline::enqueue_move(&provider, "imap-inbox-42-7", "deleted").unwrap();
        crate::offline::process(&provider).unwrap();
        assert_eq!(crate::offline::status(&provider).unwrap().pending, 0);
        assert!(provider.get_thread("imap-inbox-42-7").unwrap().is_none());
        idle_mode.store(0, Ordering::Relaxed);
        provider.synchronize_with_password("test").unwrap();
        let before = imap_connections.load(Ordering::Relaxed);
        let mut progress = Vec::new();
        let result = provider.delete_batch(
            &["imap-inbox-42-7".into(), "imap-sent-42-7".into()],
            false,
            &mut |done, total| progress.push((done, total)),
        );
        assert!(result.failed.is_empty(), "{:?}", result.failed);
        assert_eq!(result.succeeded.len(), 2);
        assert_eq!(progress, vec![(1, 2), (2, 2)]);
        assert_eq!(imap_connections.load(Ordering::Relaxed) - before, 1);
        stop.store(true, Ordering::Relaxed);
        for server in servers {
            server.join().unwrap();
        }
        std::fs::remove_dir_all(directory).unwrap();
    }
}

#[cfg(test)]
mod oauth_tests {
    use super::*;
    use imap::Authenticator;
    use std::sync::atomic::AtomicBool;

    #[test]
    fn xoauth2_sends_token_once_then_empty_error_response() {
        let authenticator = GoogleAuthenticator {
            response: "user=test@gmail.com\x01auth=Bearer token\x01\x01".into(),
            sent: AtomicBool::new(false),
        };
        assert_eq!(
            authenticator.process(b""),
            "user=test@gmail.com\x01auth=Bearer token\x01\x01"
        );
        assert!(authenticator.process(b"error").is_empty());
    }
}
