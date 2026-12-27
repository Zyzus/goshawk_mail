use crate::accounts::Accounts;
use crate::providers::IdleWatchResult;
use crate::providers::InboxNotice;
use chrono::Local;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::Notify;

type EventEmitter = dyn Fn(&str, serde_json::Value) + Send + Sync;

/// Zdarzenia silnika mogą być przekazane do okna lub pominięte w procesie tła.
#[derive(Clone)]
pub struct SyncEvents {
    runtime: tokio::runtime::Handle,
    emit: Arc<EventEmitter>,
}

impl SyncEvents {
    pub fn new(
        runtime: tokio::runtime::Handle,
        emit: impl Fn(&str, serde_json::Value) + Send + Sync + 'static,
    ) -> Self {
        Self {
            runtime,
            emit: Arc::new(emit),
        }
    }

    fn emit<T: Serialize>(&self, name: &str, payload: T) -> Result<(), String> {
        let value = serde_json::to_value(payload).map_err(|error| error.to_string())?;
        (self.emit)(name, value);
        Ok(())
    }
}

pub(crate) fn notification_text(value: &str, max_chars: usize) -> String {
    let clean: String = value
        .chars()
        .filter(|character| {
            !character.is_control()
                && !matches!(character, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
        })
        .collect();
    let normalized = clean.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut chars = normalized.chars();
    let shortened: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{shortened}…")
    } else {
        shortened
    }
}

fn notice_sender(notice: &InboxNotice) -> String {
    let sender = notification_text(&notice.sender, 80);
    if sender.is_empty() {
        let email = notification_text(&notice.sender_email, 100);
        if email.is_empty() {
            "Nieznany nadawca".into()
        } else {
            email
        }
    } else {
        sender
    }
}

fn notice_time(received_at: &str) -> String {
    let Ok(date) = chrono::DateTime::parse_from_rfc3339(received_at) else {
        return "godzina nieznana".into();
    };
    let local = date.with_timezone(&Local);
    if local.date_naive() == Local::now().date_naive() {
        local.format("%H:%M").to_string()
    } else {
        local.format("%d.%m.%Y %H:%M").to_string()
    }
}

pub(crate) fn escape_notification_markup(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

fn show_mail_notification(notices: &[InboxNotice], account_email: &str, account_id: &str) {
    let Some(first) = notices.first() else {
        return;
    };
    let (title, body) = if notices.len() == 1 {
        let sender = notice_sender(first);
        let subject = notification_text(&first.subject, 140);
        let subject = if subject.is_empty() {
            "(bez tematu)".into()
        } else {
            subject
        };
        (
            format!("Goshawk — {sender}"),
            format!("{} · {}", notice_time(&first.received_at), subject),
        )
    } else {
        let mut lines: Vec<String> = notices
            .iter()
            .take(3)
            .map(|notice| {
                let subject = notification_text(&notice.subject, 100);
                let subject = if subject.is_empty() {
                    "(bez tematu)".into()
                } else {
                    subject
                };
                format!(
                    "{} · {} — {}",
                    notice_time(&notice.received_at),
                    notice_sender(notice),
                    subject
                )
            })
            .collect();
        if notices.len() > 3 {
            lines.push(format!("Pozostałe wiadomości: {}", notices.len() - 3));
        }
        (
            format!("Goshawk — nowe wiadomości ({})", notices.len()),
            lines.join("\n"),
        )
    };
    let account = notification_text(account_email, 100);
    let title = format!("{title} · {account}");
    let body = escape_notification_markup(&body);
    #[cfg(target_os = "linux")]
    {
        let message = crate::activation::OpenMessage {
            account_id: account_id.to_owned(),
            thread_id: first.id.clone(),
        };
        // Oczekiwanie na kliknięcie nie może zatrzymać synchronizacji.
        std::thread::spawn(move || {
            let result = notify_rust::Notification::new()
                .summary(&title)
                .body(&body)
                .action("default", "Otwórz")
                .show();
            if let Ok(handle) = result {
                handle.wait_for_action(|action: &str| {
                    if action == "default" {
                        crate::activation::launch(&message);
                    }
                });
            }
        });
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = account_id;
        let _ = notify_rust::Notification::new()
            .summary(&title)
            .body(&body)
            .show();
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct SyncPreferences {
    pub enabled: bool,
    pub notifications: bool,
    pub interval_seconds: u64,
}

impl Default for SyncPreferences {
    fn default() -> Self {
        Self {
            enabled: true,
            notifications: true,
            interval_seconds: 120,
        }
    }
}

#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct SavedSync {
    preferences: SyncPreferences,
    last_success: Option<String>,
    account_id: Option<String>,
    account_last_success: std::collections::BTreeMap<String, String>,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncStatus {
    pub phase: String,
    pub error: Option<String>,
    pub last_success: Option<String>,
    pub account_id: Option<String>,
    pub retry_seconds: Option<u64>,
    pub push_state: String,
    pub preferences: SyncPreferences,
    pub account_last_success: std::collections::BTreeMap<String, String>,
}

struct RuntimeState {
    saved: SavedSync,
    status_account: Option<String>,
    account_errors: HashMap<String, (String, Option<u64>)>,
    push_state: String,
}

pub struct SyncService {
    accounts: Arc<Accounts>,
    path: PathBuf,
    state: Mutex<RuntimeState>,
    running: AtomicBool,
    stopped: AtomicBool,
    wake: Notify,
    idle_wake: Notify,
    requested: Mutex<HashSet<String>>,
}

struct RunningGuard<'a>(&'a AtomicBool);

impl Drop for RunningGuard<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

fn sync_phases<T>(
    push: impl FnOnce() -> Result<(), String>,
    pull: impl FnOnce() -> Result<T, String>,
    restore: impl FnOnce() -> Result<(), String>,
) -> Result<(Result<T, String>, Option<String>), String> {
    // Nawet przy awarii kolejki pobieramy pocztę i odtwarzamy lokalne flagi.
    let queue_error = push().err();
    let result = pull();
    restore()?;
    Ok((result, queue_error))
}

fn update_schedule(
    due: &mut HashMap<String, Instant>,
    ids: &HashSet<String>,
    requested: &mut HashSet<String>,
    now: Instant,
) {
    due.retain(|id, _| ids.contains(id));
    for id in ids {
        due.entry(id.clone()).or_insert(now);
    }
    for id in requested.drain() {
        if ids.contains(&id) {
            due.insert(id, now);
        }
    }
}

impl SyncService {
    pub fn forget_account_history(&self, id: &str) -> Result<(), String> {
        let mut state = self.state.lock().map_err(|error| error.to_string())?;
        state.account_errors.remove(id);
        state.saved.account_last_success.remove(id);
        if state.saved.account_id.as_deref() == Some(id) {
            state.saved.account_id = None;
            state.saved.last_success = None;
        }
        self.persist(&state.saved)
    }

    pub fn maintenance<T>(
        &self,
        operation: impl FnOnce() -> Result<T, String>,
    ) -> Result<T, String> {
        if self
            .running
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return Err("Poczekaj na zakończenie synchronizacji i spróbuj ponownie.".into());
        }
        let _guard = RunningGuard(&self.running);
        operation()
    }

    pub fn stop(&self) {
        self.stopped.store(true, Ordering::Release);
        self.wake.notify_one();
        self.idle_wake.notify_one();
    }

    pub fn is_busy(&self) -> bool {
        self.running.load(Ordering::Acquire)
    }

    pub fn request_account_sync(&self, id: String) {
        if let Ok(mut requested) = self.requested.lock() {
            requested.insert(id);
        }
        self.wake.notify_one();
    }

    pub fn request_sync(&self) {
        if let Ok(settings) = self.accounts.settings() {
            if let Some(account) = settings.account {
                if let Ok(mut requested) = self.requested.lock() {
                    requested.insert(account.id);
                }
            }
        }
        self.wake.notify_one();
    }

    pub fn load(accounts: Arc<Accounts>, directory: PathBuf) -> Result<Self, String> {
        let path = directory.join("sync-settings.json");
        let mut saved: SavedSync = if path.exists() {
            let bytes = std::fs::read(&path).map_err(|error| error.to_string())?;
            serde_json::from_slice(&bytes).map_err(|error| error.to_string())?
        } else {
            SavedSync::default()
        };
        if !(60..=3600).contains(&saved.preferences.interval_seconds) {
            saved.preferences.interval_seconds = SyncPreferences::default().interval_seconds;
        }
        Ok(Self {
            accounts,
            path,
            state: Mutex::new(RuntimeState {
                saved,
                status_account: None,
                account_errors: HashMap::new(),
                push_state: "disabled".into(),
            }),
            running: AtomicBool::new(false),
            stopped: AtomicBool::new(false),
            wake: Notify::new(),
            idle_wake: Notify::new(),
            requested: Mutex::new(HashSet::new()),
        })
    }

    fn persist(&self, saved: &SavedSync) -> Result<(), String> {
        let bytes = serde_json::to_vec_pretty(saved).map_err(|error| error.to_string())?;
        let temporary = self.path.with_extension("json.tmp");
        std::fs::write(&temporary, bytes).map_err(|error| error.to_string())?;
        std::fs::rename(temporary, &self.path).map_err(|error| error.to_string())
    }

    pub fn status(&self) -> Result<SyncStatus, String> {
        let settings = self.accounts.settings()?;
        let account_id = if settings.active {
            settings.account.map(|account| account.id)
        } else {
            None
        };
        let state = self.state.lock().map_err(|error| error.to_string())?;
        let syncing = account_id.is_some() && account_id == state.status_account;
        let account_error = account_id
            .as_ref()
            .and_then(|id| state.account_errors.get(id));
        Ok(SyncStatus {
            phase: if account_id.is_none() {
                "inactive".into()
            } else if syncing {
                "syncing".into()
            } else if account_error.is_some() {
                "error".into()
            } else {
                "idle".into()
            },
            error: if syncing {
                None
            } else {
                account_error.map(|(error, _)| error.clone())
            },
            last_success: account_id
                .as_ref()
                .and_then(|id| state.saved.account_last_success.get(id).cloned())
                .or_else(|| {
                    (account_id.is_some() && account_id == state.saved.account_id)
                        .then(|| state.saved.last_success.clone())
                        .flatten()
                }),
            account_id: account_id.clone(),
            retry_seconds: if syncing {
                None
            } else {
                account_error.and_then(|(_, retry)| *retry)
            },
            push_state: if account_id.is_some() && state.saved.preferences.enabled {
                state.push_state.clone()
            } else {
                "disabled".into()
            },
            preferences: state.saved.preferences.clone(),
            account_last_success: state.saved.account_last_success.clone(),
        })
    }

    pub fn set_preferences(
        &self,
        app: &SyncEvents,
        preferences: SyncPreferences,
    ) -> Result<SyncStatus, String> {
        if !(60..=3600).contains(&preferences.interval_seconds) {
            return Err("Odstęp synchronizacji musi wynosić od 60 do 3600 sekund.".into());
        }
        {
            let mut state = self.state.lock().map_err(|error| error.to_string())?;
            let mut saved = state.saved.clone();
            saved.preferences = preferences;
            self.persist(&saved)?;
            state.saved = saved;
        }
        if let Ok(mut requested) = self.requested.lock() {
            if let Ok(settings) = self.accounts.settings() {
                requested.extend(settings.accounts.into_iter().map(|account| account.id));
            }
        }
        self.wake.notify_one();
        self.idle_wake.notify_one();
        let status = self.status()?;
        let _ = app.emit("mail-sync-status", &status);
        Ok(status)
    }

    pub fn account_changed(&self, app: &SyncEvents) {
        if let Ok(mut state) = self.state.lock() {
            state.push_state = "disabled".into();
        }
        self.request_sync();
        self.idle_wake.notify_one();
        if let Ok(status) = self.status() {
            let _ = app.emit("mail-sync-status", status);
        }
        let _ = app.emit("offline-queue-changed", ());
    }

    pub async fn run(self: &Arc<Self>, app: SyncEvents, automatic: bool) -> Result<usize, String> {
        let account_id = self.accounts.imap()?.config.id;
        self.run_account(app, automatic, &account_id).await
    }

    pub async fn run_account(
        self: &Arc<Self>,
        app: SyncEvents,
        automatic: bool,
        account_id: &str,
    ) -> Result<usize, String> {
        if self.stopped.load(Ordering::Acquire) {
            return Err("Synchronizacja została zatrzymana.".into());
        }
        if self
            .running
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return Err("Synchronizacja już trwa.".into());
        }
        let _guard = RunningGuard(&self.running);
        if self.stopped.load(Ordering::Acquire) {
            return Err("Synchronizacja została zatrzymana.".into());
        }
        let config = self.accounts.account(account_id)?;
        let account_email = config.email.clone();
        let provider = self.accounts.provider_for_config(config)?;
        let account_id = account_id.to_owned();
        let rules_ready = {
            let mut state = self.state.lock().map_err(|error| error.to_string())?;
            state.status_account = Some(account_id.clone());
            state.saved.account_last_success.contains_key(&account_id)
        };
        if let Ok(status) = self.status() {
            let _ = app.emit("mail-sync-status", status);
        }
        eprintln!("[sync] Rozpoczęto synchronizację poczty.");
        let progress_app = app.clone();
        let progress_account = account_id.clone();
        let cancellation = self.clone();
        let result =
            app.runtime
                .spawn_blocking(move || {
                    if !provider.path.exists() {
                        crate::db::initialize_cache(&provider.path)?;
                    }
                    let before = provider.cached_inbox_ids()?;
                    let (sync_result, queue_error) =
                        sync_phases(
                            || crate::offline::process(&provider),
                            || {
                                provider.synchronize_with_progress(
                        |folder, index, folders, completed, total| {
                            eprintln!("[sync] {folder} ({index}/{folders}) {completed}/{total}");
                            let _ = progress_app.emit(
                                "mail-sync-progress",
                                (&progress_account, folder, index, folders, completed, total),
                            );
                                    },
                                    move || !cancellation.stopped.load(Ordering::Acquire),
                    )
                            },
                            || crate::offline::restore_pending(&provider),
                        )?;
                    let count = sync_result?;
                    let notices = provider.new_inbox_notices(&before)?;
                    if rules_ready {
                        if let Err(error) = crate::mail_rules::apply(&provider, &notices) {
                            eprintln!("[rules] Nie zastosowano części reguł: {error}");
                        }
                    }
                    Ok::<_, String>((count, notices, before.is_empty(), queue_error))
                })
                .await
                .map_err(|error| error.to_string())
                .and_then(|result| result);
        if matches!(&result, Ok((_, _, _, None))) {
            eprintln!("[sync] Synchronizacja zakończona.");
        } else if result.is_ok() {
            eprintln!("[sync] Poczta odświeżona, kolejka zmian wymaga ponowienia.");
        } else {
            eprintln!("[sync] Synchronizacja nie powiodła się. Szczegóły w aplikacji.");
        }

        let mut notices = Vec::new();
        {
            let mut state = self.state.lock().map_err(|error| error.to_string())?;
            state.status_account = None;
            match &result {
                Ok((_, new_notices, empty_before, queue_error)) => {
                    let has_baseline = state.saved.account_last_success.contains_key(&account_id)
                        || state.saved.account_id.as_ref() == Some(&account_id);
                    if automatic
                        && state.saved.preferences.notifications
                        && (has_baseline || !empty_before)
                    {
                        notices = new_notices.clone();
                    }
                    state.saved.account_id = Some(account_id.clone());
                    let timestamp = Local::now().to_rfc3339();
                    state.saved.last_success = Some(timestamp.clone());
                    state
                        .saved
                        .account_last_success
                        .insert(account_id.clone(), timestamp);
                    let _ = self.persist(&state.saved);
                    if let Some(error) = queue_error {
                        state.account_errors.insert(
                            account_id.clone(),
                            (
                                format!(
                                    "Poczta została odświeżona, ale nie wysłano zmian: {error}"
                                ),
                                None,
                            ),
                        );
                    } else {
                        state.account_errors.remove(&account_id);
                    }
                }
                Err(error) => {
                    state
                        .account_errors
                        .insert(account_id.clone(), (error.clone(), None));
                }
            }
        }
        if let Ok(status) = self.status() {
            let _ = app.emit("mail-sync-status", status);
        }
        if result.is_ok() {
            let _ = app.emit("mail-sync-complete", &account_id);
        }
        let _ = app.emit("offline-queue-changed", ());
        if matches!(&result, Ok((_, _, _, None)))
            && self
                .accounts
                .account(&account_id)
                .and_then(|config| self.accounts.provider_for_config(config))
                .ok()
                .and_then(|provider| crate::offline::status(&provider).ok())
                .is_some_and(|status| status.pending > 0)
        {
            if let Ok(mut requested) = self.requested.lock() {
                requested.insert(account_id.clone());
            }
            self.wake.notify_one();
        }
        show_mail_notification(&notices, &account_email, &account_id);
        result.and_then(|(count, _, _, queue_error)| match queue_error {
            Some(error) => Err(format!(
                "Poczta została odświeżona, ale nie wysłano zmian: {error}"
            )),
            None => Ok(count),
        })
    }

    fn set_push_state(&self, app: &SyncEvents, account_id: &str, phase: &str) {
        let Ok(status) = self.status() else { return };
        if status.account_id.as_deref() != Some(account_id) || !status.preferences.enabled {
            return;
        }
        if let Ok(mut state) = self.state.lock() {
            if state.push_state == phase {
                return;
            }
            state.push_state = phase.into();
        }
        if let Ok(status) = self.status() {
            let _ = app.emit("mail-sync-status", status);
        }
    }

    fn start_idle(self: Arc<Self>, app: SyncEvents) {
        app.runtime.clone().spawn(async move {
            let mut failures = 0_u32;
            loop {
                if self.stopped.load(Ordering::Acquire) {
                    break;
                }
                let Ok(status) = self.status() else {
                    tokio::time::sleep(Duration::from_secs(30)).await;
                    continue;
                };
                let Some(account_id) = status.account_id.filter(|_| status.preferences.enabled)
                else {
                    failures = 0;
                    self.idle_wake.notified().await;
                    continue;
                };
                let Ok(provider) = self.accounts.imap() else {
                    tokio::time::sleep(Duration::from_secs(5)).await;
                    continue;
                };
                self.set_push_state(&app, &account_id, "connecting");
                let worker = self.clone();
                let ready_service = self.clone();
                let ready_app = app.clone();
                let worker_id = account_id.clone();
                let ready_id = account_id.clone();
                let result = app
                    .runtime
                    .spawn_blocking(move || {
                        provider.watch_inbox(
                            || {
                                !worker.stopped.load(Ordering::Acquire)
                                    && worker.status().ok().is_some_and(|status| {
                                        status.preferences.enabled
                                            && status.account_id.as_ref() == Some(&worker_id)
                                    })
                            },
                            || ready_service.set_push_state(&ready_app, &ready_id, "active"),
                        )
                    })
                    .await;

                let delay = match result {
                    Ok(Ok(IdleWatchResult::Changed)) => {
                        failures = 0;
                        self.request_sync();
                        2
                    }
                    Ok(Ok(IdleWatchResult::Unsupported)) => {
                        failures = 0;
                        self.set_push_state(&app, &account_id, "unsupported");
                        300
                    }
                    Ok(Ok(IdleWatchResult::Stopped)) => {
                        failures = 0;
                        1
                    }
                    _ => {
                        failures = failures.saturating_add(1);
                        self.set_push_state(&app, &account_id, "disconnected");
                        [5, 15, 30, 60, 120][(failures - 1).min(4) as usize]
                    }
                };
                let _ = tokio::time::timeout(Duration::from_secs(delay), self.idle_wake.notified())
                    .await;
            }
        });
    }

    pub fn start(self: Arc<Self>, app: SyncEvents) {
        let reminder_accounts = self.accounts.clone();
        let reminder_worker = self.clone();
        let reminder_events = app.clone();
        app.runtime.clone().spawn(async move {
            loop {
                if reminder_worker.stopped.load(Ordering::Acquire) {
                    break;
                }
                let accounts = reminder_accounts.clone();
                let changed = tokio::task::spawn_blocking(move || {
                    let mut changed = Vec::new();
                    if let Ok(settings) = accounts.settings() {
                        for account in settings.accounts {
                            let path = accounts.account_cache_path(&account);
                            if crate::mail_tools::notify_due(&path).unwrap_or(false) {
                                changed.push(account.id);
                            }
                        }
                    }
                    changed
                })
                .await
                .unwrap_or_default();
                if !changed.is_empty() {
                    let _ = reminder_events.emit("mail-reminders-due", changed);
                }
                tokio::time::sleep(Duration::from_secs(15)).await;
            }
        });
        self.clone().start_idle(app.clone());
        app.runtime.clone().spawn(async move {
            let mut due: HashMap<String, Instant> = HashMap::new();
            let mut failures: HashMap<String, u32> = HashMap::new();
            loop {
                if self.stopped.load(Ordering::Acquire) {
                    break;
                }
                let status = match self.status() {
                    Ok(status) => status,
                    Err(_) => {
                        tokio::time::sleep(Duration::from_secs(120)).await;
                        continue;
                    }
                };
                let settings = match self.accounts.settings() {
                    Ok(settings) => settings,
                    Err(_) => {
                        tokio::time::sleep(Duration::from_secs(30)).await;
                        continue;
                    }
                };
                if !status.preferences.enabled || settings.accounts.is_empty() {
                    self.wake.notified().await;
                    continue;
                }
                let ids: HashSet<_> = settings
                    .accounts
                    .iter()
                    .map(|account| account.id.clone())
                    .collect();
                failures.retain(|id, _| ids.contains(id));
                let now = Instant::now();
                if let Ok(mut requested) = self.requested.lock() {
                    update_schedule(&mut due, &ids, &mut requested, now);
                }
                if self.running.load(Ordering::Acquire) {
                    let _ =
                        tokio::time::timeout(Duration::from_secs(5), self.wake.notified()).await;
                    continue;
                }
                let Some((id, next)) = due.iter().min_by_key(|(_, time)| **time) else {
                    continue;
                };
                if *next > now {
                    let _ = tokio::time::timeout(*next - now, self.wake.notified()).await;
                    continue;
                }
                let id = id.clone();
                let seconds = match self.run_account(app.clone(), true, &id).await {
                    Ok(_) => {
                        failures.remove(&id);
                        status.preferences.interval_seconds
                    }
                    Err(error) => {
                        let attempts = failures.entry(id.clone()).or_default();
                        *attempts = attempts.saturating_add(1);
                        let lower = error.to_ascii_lowercase();
                        let credentials_error = lower.contains("authentication failed")
                            || lower.contains("invalid credentials")
                            || lower.contains("access_denied");
                        let delay = if credentials_error {
                            900
                        } else if error == "Synchronizacja już trwa." {
                            5
                        } else {
                            [5, 15, 30, 60, 120, 300][(*attempts - 1).min(5) as usize]
                        };
                        if error != "Synchronizacja już trwa." {
                            if let Ok(mut state) = self.state.lock() {
                                if let Some((_, retry)) = state.account_errors.get_mut(&id) {
                                    *retry = Some(delay);
                                }
                            }
                            if let Ok(status) = self.status() {
                                let _ = app.emit("mail-sync-status", status);
                            }
                        }
                        delay
                    }
                };
                // Każde konto ma własny termin i własne opóźnienie po błędzie.
                due.insert(id, Instant::now() + Duration::from_secs(seconds));
            }
        });
    }
}

#[cfg(test)]
mod sync_phase_tests {
    use super::{
        escape_notification_markup, notice_sender, notice_time, notification_text, sync_phases,
        update_schedule, HashMap, HashSet, InboxNotice,
    };
    use std::cell::RefCell;
    use std::time::{Duration, Instant};

    #[test]
    fn schedules_all_accounts_without_resetting_other_retry_times() {
        let now = Instant::now();
        let retry = now + Duration::from_secs(60);
        let mut due = HashMap::from([("first".into(), retry), ("removed".into(), now)]);
        let ids = HashSet::from(["first".into(), "second".into()]);
        let mut requested = HashSet::new();
        update_schedule(&mut due, &ids, &mut requested, now);
        assert_eq!(due.get("first"), Some(&retry));
        assert_eq!(due.get("second"), Some(&now));
        assert!(!due.contains_key("removed"));

        requested.insert("first".into());
        update_schedule(&mut due, &ids, &mut requested, now);
        assert_eq!(due.get("first"), Some(&now));
        assert!(requested.is_empty());
    }

    #[test]
    fn notification_fields_are_bounded_and_safe() {
        assert_eq!(notification_text("  Ala\n Kot  ", 20), "Ala Kot");
        assert_eq!(notification_text("Zażółć", 3), "Zaż…");
        assert_eq!(escape_notification_markup("<A&B>"), "&lt;A&amp;B&gt;");
        assert_eq!(notice_time("invalid"), "godzina nieznana");
        let notice = InboxNotice {
            id: "imap-inbox-1-2".into(),
            sender: "".into(),
            sender_email: "test@example.org".into(),
            subject: "".into(),
            received_at: "".into(),
        };
        assert_eq!(notice_sender(&notice), "test@example.org");
    }

    #[test]
    fn failed_queue_does_not_block_incoming_mail() {
        let steps = RefCell::new(Vec::new());
        let result = sync_phases(
            || {
                steps.borrow_mut().push("push");
                Err("MOVE rejected".into())
            },
            || {
                steps.borrow_mut().push("pull");
                Ok(12)
            },
            || {
                steps.borrow_mut().push("restore");
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(*steps.borrow(), ["push", "pull", "restore"]);
        assert_eq!(result, (Ok(12), Some("MOVE rejected".into())));
    }

    #[test]
    fn failed_pull_still_restores_local_flags() {
        let restored = std::cell::Cell::new(false);
        let result = sync_phases(
            || Ok(()),
            || Err::<usize, _>("offline".into()),
            || {
                restored.set(true);
                Ok(())
            },
        )
        .unwrap();
        assert!(restored.get());
        assert_eq!(result, (Err("offline".into()), None));
    }
}
