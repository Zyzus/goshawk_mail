mod accounts;
#[cfg(target_os = "linux")]
mod activation;
#[cfg(not(target_os = "linux"))]
#[path = "activation_stub.rs"]
mod activation;
mod autodiscovery;
#[cfg(target_os = "linux")]
mod background;
mod compose;
mod contacts;
mod db;
mod gmail_labels;
mod google_oauth;
mod google_services;
#[cfg(target_os = "linux")]
mod kwin;
mod mail_rules;
mod mail_tools;
mod offline;
mod preview;
mod providers;
mod recipients;
mod scheduled;
mod storage;
mod sync;
#[cfg(target_os = "linux")]
mod tray;

use accounts::Accounts;
use compose::{ComposeStore, FileInfo};
use contacts::{Contact, ContactStore};
use gtk::prelude::*;
use providers::{
    AccountConfig, CalendarEvent, CalendarProvider, DemoProvider, MailCategory, MailConversation,
    MailProvider, MailQuickFilters, MailThread,
};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use sync::{SyncEvents, SyncPreferences, SyncService, SyncStatus};
use tauri::{AppHandle, Emitter, Manager, State};

#[tauri::command]
fn get_build_identifier() -> &'static str {
    env!("GOSHAWK_BUILD_ID")
}

#[cfg(target_os = "linux")]
#[tauri::command]
fn take_open_message() -> Option<activation::OpenMessage> {
    activation::take()
}

#[tauri::command]
fn list_mail_rules(state: State<'_, AppState>) -> Result<Vec<mail_rules::MailRule>, String> {
    mail_rules::list(&state.accounts.imap()?)
}

#[tauri::command]
fn save_mail_rule(state: State<'_, AppState>, rule: mail_rules::MailRule) -> Result<(), String> {
    mail_rules::save(&state.accounts.imap()?, rule)
}

#[tauri::command]
fn delete_mail_rule(state: State<'_, AppState>, id: String) -> Result<(), String> {
    mail_rules::delete(&state.accounts.imap()?, &id)
}

struct AppState {
    previews: Arc<preview::PreviewStore>,
    demo: Arc<DemoProvider>,
    accounts: Arc<Accounts>,
    sync: Arc<SyncService>,
    events: SyncEvents,
    #[cfg(target_os = "linux")]
    directory: PathBuf,
    compose: Arc<ComposeStore>,
    contacts: Arc<ContactStore>,
    google_services: Arc<google_services::GoogleServices>,
    scheduled: Arc<scheduled::ScheduledService>,
    compose_active: AtomicBool,
    configuring_account: AtomicBool,
}

#[cfg(target_os = "linux")]
#[tauri::command]
fn get_background_preferences(
    state: State<'_, AppState>,
) -> Result<background::BackgroundPreferences, String> {
    background::load_preferences(&state.directory)
}

#[cfg(target_os = "linux")]
#[tauri::command]
async fn set_background_preferences(
    state: State<'_, AppState>,
    preferences: background::BackgroundPreferences,
) -> Result<(), String> {
    let directory = state.directory.clone();
    blocking(move || background::save_preferences(&directory, &preferences)).await
}

#[derive(Serialize)]
struct BootstrapData {
    account: AccountSummary,
    saved_account: Option<AccountConfig>,
    saved_accounts: Vec<AccountConfig>,
    default_account_id: Option<String>,
    google_oauth_configured: bool,
    google_services_available: bool,
    online: bool,
    folders: Vec<FolderSummary>,
    threads: Vec<MailThread>,
    categories: Vec<MailCategory>,
    events: Vec<CalendarEvent>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct AccountThread {
    account_id: String,
    account_email: String,
    thread: MailThread,
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct CachedSearch {
    query: String,
    sender: String,
    subject: String,
    after: String,
    before: String,
    account_id: Option<String>,
    has_attachments: bool,
}

#[tauri::command]
async fn search_cached(
    state: State<'_, AppState>,
    search: CachedSearch,
) -> Result<Vec<AccountThread>, String> {
    let accounts = state.accounts.clone();
    blocking(move || {
        let filters = MailQuickFilters {
            has_attachments: search.has_attachments,
            ..Default::default()
        };
        let mut results = Vec::new();
        for account in accounts.settings()?.accounts {
            if search
                .account_id
                .as_ref()
                .is_some_and(|id| id != &account.id)
            {
                continue;
            }
            let provider = accounts.provider_for_config(account.clone())?;
            for thread in provider.list_threads("", &search.query, None, &filters)? {
                let date = thread.received_at.get(..10).unwrap_or_default();
                if (!search.sender.is_empty()
                    && !format!("{} {}", thread.sender, thread.sender_email)
                        .to_lowercase()
                        .contains(&search.sender.to_lowercase()))
                    || (!search.subject.is_empty()
                        && !thread
                            .subject
                            .to_lowercase()
                            .contains(&search.subject.to_lowercase()))
                    || (!search.after.is_empty() && date < search.after.as_str())
                    || (!search.before.is_empty() && date > search.before.as_str())
                {
                    continue;
                }
                results.push(AccountThread {
                    account_id: account.id.clone(),
                    account_email: account.email.clone(),
                    thread,
                });
            }
        }
        results.sort_by(|left, right| right.thread.received_at.cmp(&left.thread.received_at));
        Ok(results)
    })
    .await
}

#[tauri::command]
async fn unified_inbox(
    state: State<'_, AppState>,
    query: String,
    focused: Option<bool>,
    filters: MailQuickFilters,
) -> Result<Vec<AccountThread>, String> {
    let accounts = state.accounts.clone();
    blocking(move || {
        let mut threads = Vec::new();
        for account in accounts.settings()?.accounts {
            let provider = accounts.provider_for_config(account.clone())?;
            let path = accounts.account_cache_path(&account);
            for thread in
                list_with_tools(&provider, &path, "inbox", &query, focused, filters.clone())?
            {
                threads.push(AccountThread {
                    account_id: account.id.clone(),
                    account_email: account.email.clone(),
                    thread,
                });
            }
        }
        threads.sort_by(|left, right| right.thread.received_at.cmp(&left.thread.received_at));
        Ok(threads)
    })
    .await
}

#[derive(Serialize)]
struct AccountSummary {
    id: String,
    name: String,
    email: String,
    provider: String,
}

#[derive(Serialize)]
struct FolderSummary {
    id: String,
    unread: usize,
}

fn database_path(app: &tauri::AppHandle) -> Result<PathBuf, Box<dyn std::error::Error>> {
    let data_dir = app.path().app_data_dir()?;
    std::fs::create_dir_all(&data_dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&data_dir, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(data_dir.join("mail-cache.sqlite3"))
}

fn folder_counts(accounts: &Accounts) -> Result<Vec<FolderSummary>, String> {
    let folders = ["inbox", "drafts", "sent", "archive", "junk", "deleted"];
    let settings = accounts.settings()?;
    let counts = if settings.active {
        let mut counts = accounts.mail()?.unread_counts(&folders)?;
        let connection = storage::open(accounts.active_cache_path()?)?;
        let hidden: i64 = connection
            .query_row(
                "SELECT count(*) FROM threads t WHERE t.folder = 'inbox' AND t.unread = 1
                 AND (EXISTS(SELECT 1 FROM mail_reminders r
                     WHERE r.thread_id = t.id AND r.due_at > unixepoch())
                  OR EXISTS(SELECT 1 FROM offline_moves m WHERE m.thread_id = t.id
                     AND m.undo_token IS NOT NULL AND m.state = 'pending'))",
                [],
                |row| row.get(0),
            )
            .map_err(|error| error.to_string())?;
        counts[0] = counts[0].saturating_sub(hidden.max(0) as usize);
        counts
    } else {
        vec![0; folders.len()]
    };
    Ok(folders
        .iter()
        .zip(counts)
        .map(|(id, unread)| FolderSummary {
            id: (*id).into(),
            unread,
        })
        .collect())
}

#[tauri::command]
async fn get_folder_counts(state: State<'_, AppState>) -> Result<Vec<FolderSummary>, String> {
    let accounts = state.accounts.clone();
    blocking(move || folder_counts(&accounts)).await
}

#[tauri::command]
async fn bootstrap(state: State<'_, AppState>) -> Result<BootstrapData, String> {
    let accounts = state.accounts.clone();
    blocking(move || bootstrap_data(&accounts)).await
}

fn bootstrap_data(accounts: &Accounts) -> Result<BootstrapData, String> {
    let provider = accounts.mail()?;
    let settings = accounts.settings()?;
    let folders = folder_counts(accounts)?;
    let threads = if settings.active {
        list_with_tools(
            provider.as_ref(),
            &accounts.active_cache_path()?,
            "inbox",
            "",
            None,
            MailQuickFilters::default(),
        )?
    } else {
        Vec::new()
    };
    let mut categories = if settings.active {
        provider.list_categories()?
    } else {
        Vec::new()
    };
    categories.extend(mail_tools::categories(&accounts.active_cache_path()?)?);
    let events = Vec::new();

    Ok(BootstrapData {
        account: if settings.active {
            let config = settings.account.as_ref().ok_or("Brak konfiguracji konta")?;
            AccountSummary {
                id: config.id.clone(),
                name: config
                    .email
                    .split('@')
                    .next()
                    .unwrap_or(&config.email)
                    .into(),
                email: config.email.clone(),
                provider: "IMAP / SMTP".into(),
            }
        } else {
            AccountSummary {
                id: String::new(),
                name: "Brak konta".into(),
                email: String::new(),
                provider: "Połącz konto pocztowe".into(),
            }
        },
        google_services_available: settings.active
            && settings
                .account
                .as_ref()
                .is_some_and(|account| account.google_oauth),
        google_oauth_configured: google_oauth::client_configuration().is_some()
            || settings.accounts.iter().any(|account| account.google_oauth),
        saved_account: settings.account,
        saved_accounts: settings.accounts,
        default_account_id: settings.default_account_id,
        online: settings.active,
        folders,
        threads,
        categories,
        events,
    })
}

async fn blocking<T: Send + 'static>(
    operation: impl FnOnce() -> Result<T, String> + Send + 'static,
) -> Result<T, String> {
    tauri::async_runtime::spawn_blocking(operation)
        .await
        .map_err(|error| error.to_string())?
}

#[tauri::command]
async fn discover_account(email: String) -> Result<autodiscovery::Discovery, String> {
    blocking(move || autodiscovery::discover(email.trim())).await
}

struct ConfigureGuard<'a>(&'a AtomicBool);

impl Drop for ConfigureGuard<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

#[tauri::command]
async fn configure_account(
    state: State<'_, AppState>,
    config: AccountConfig,
    password: String,
    account_id: Option<String>,
) -> Result<(), String> {
    if state.configuring_account.swap(true, Ordering::AcqRel) {
        return Err("Dodawanie konta już trwa.".into());
    }
    let _guard = ConfigureGuard(&state.configuring_account);
    if config.google_oauth {
        return Err("Użyj logowania przez Google.".into());
    }
    let existing = state
        .accounts
        .settings()?
        .accounts
        .iter()
        .find(|account| account.email.eq_ignore_ascii_case(&config.email))
        .cloned();
    if existing.as_ref().map(|account| &account.id) != account_id.as_ref() {
        return Err("To konto jest już dodane.".into());
    }
    let reconnecting = account_id.is_some();
    let provider = if let Some(id) = account_id {
        if existing
            .as_ref()
            .is_some_and(|account| account.google_oauth)
        {
            return Err("Połącz to konto przez Google.".into());
        }
        state
            .accounts
            .provider_for_config(AccountConfig { id, ..config })?
    } else {
        state.accounts.new_account(config)?
    };
    let config = provider.config.clone();
    blocking(move || {
        provider.test_connection(&password)?;
        db::initialize_cache(&provider.path)?;
        provider.config.store_password(&password)
    })
    .await?;
    let account_id = config.id.clone();
    if reconnecting {
        state.accounts.replace_or_add(config)?;
    } else {
        state.accounts.add(config)?;
    }
    state.sync.account_changed(&state.events);
    start_initial_sync(
        state.events.clone(),
        state.sync.clone(),
        state.accounts.clone(),
        account_id,
    );
    Ok(())
}

#[derive(Serialize)]
struct AccountMaintenanceResult {
    warnings: Vec<String>,
}

#[derive(Serialize)]
struct AccountConnectionCheck {
    imap: bool,
    smtp: bool,
}

#[tauri::command]
async fn check_account_connection(
    state: State<'_, AppState>,
    id: String,
) -> Result<AccountConnectionCheck, String> {
    if state.configuring_account.swap(true, Ordering::AcqRel) {
        return Err("Trwa konfiguracja konta.".into());
    }
    let _guard = ConfigureGuard(&state.configuring_account);
    let config = state.accounts.account(&id)?;
    let provider = state.accounts.provider_for_config(config)?;
    blocking(move || {
        let (imap, smtp) = provider.check_connections()?;
        Ok(AccountConnectionCheck { imap, smtp })
    })
    .await
}

#[tauri::command]
async fn remove_account(
    state: State<'_, AppState>,
    id: String,
) -> Result<AccountMaintenanceResult, String> {
    if state.configuring_account.swap(true, Ordering::AcqRel) {
        return Err("Trwa konfiguracja konta.".into());
    }
    let _guard = ConfigureGuard(&state.configuring_account);
    let accounts = state.accounts.clone();
    let services = state.google_services.clone();
    let contacts = state.contacts.clone();
    let sync = state.sync.clone();
    let scheduled = state.scheduled.clone();
    let result = blocking(move || {
        sync.maintenance(|| {
            let config = accounts.account(&id)?;
            scheduled.clear_account(&id)?;
            accounts.remove(&id)?;
            let mut warnings = Vec::new();
            for result in [
                config.forget_password(),
                accounts.delete_mail_cache(&id),
                services.clear_account(&id),
                contacts.clear_recipient_history(&id),
                sync.forget_account_history(&id),
            ] {
                if let Err(error) = result {
                    warnings.push(error);
                }
            }
            Ok(AccountMaintenanceResult { warnings })
        })
    })
    .await?;
    state.sync.account_changed(&state.events);
    Ok(result)
}

#[tauri::command]
async fn clear_account_cache(state: State<'_, AppState>, id: String) -> Result<(), String> {
    if state.configuring_account.swap(true, Ordering::AcqRel) {
        return Err("Trwa konfiguracja konta.".into());
    }
    let _guard = ConfigureGuard(&state.configuring_account);
    let accounts = state.accounts.clone();
    let services = state.google_services.clone();
    let sync = state.sync.clone();
    blocking(move || {
        sync.maintenance(|| {
            let config = accounts.account(&id)?;
            let provider = accounts.provider_for_config(config)?;
            accounts.clear_mail_cache(&id, false)?;
            db::initialize_cache(&provider.path)?;
            services.clear_account(&id)?;
            sync.forget_account_history(&id)
        })
    })
    .await?;
    state.sync.account_changed(&state.events);
    Ok(())
}

#[tauri::command]
async fn authorize_google(
    app: AppHandle,
    state: State<'_, AppState>,
    email: String,
) -> Result<(), String> {
    if state.configuring_account.swap(true, Ordering::AcqRel) {
        return Err("Dodawanie konta już trwa.".into());
    }
    let _guard = ConfigureGuard(&state.configuring_account);
    let email = email.trim().to_owned();
    let existing = state
        .accounts
        .settings()?
        .accounts
        .into_iter()
        .find(|account| account.email.eq_ignore_ascii_case(&email));
    let settings = state.accounts.settings()?;
    let (client_id, client_secret) =
        if let Some((id, secret)) = google_oauth::client_configuration() {
            (id, secret)
        } else {
            let saved = settings
                .accounts
                .iter()
                .find(|account| account.google_oauth)
                .ok_or("Logowanie Google wymaga konfiguracji klienta OAuth w wydaniu Goshawk.")?;
            let configuration = google_oauth::saved_client_configuration(&saved.id)?;
            google_oauth::save_client_configuration(&configuration.0, configuration.1.as_deref())?;
            configuration
        };
    let config = AccountConfig {
        id: existing
            .as_ref()
            .map(|account| account.id.clone())
            .unwrap_or_default(),
        email: email.clone(),
        imap_host: "imap.gmail.com".into(),
        imap_port: 993,
        smtp_host: "smtp.gmail.com".into(),
        smtp_port: 465,
        smtp_starttls: false,
        google_oauth: true,
    };
    let provider = if existing.is_some() {
        state.accounts.provider_for_config(config)?
    } else {
        state.accounts.new_account(config)?
    };
    let config = provider.config.clone();
    let progress_app = app.clone();
    blocking(move || {
        let callback_app = progress_app.clone();
        let (credential, token) =
            google_oauth::authorize(&email, &client_id, client_secret.as_deref(), move || {
                let _ = callback_app.emit(
                    "google-auth-progress",
                    "Google potwierdził zgodę. Wymiana kodu na token…",
                );
            })?;
        let _ = progress_app.emit(
            "google-auth-progress",
            "Sprawdzanie połączenia IMAP i SMTP…",
        );
        provider.test_connection(&token)?;
        db::initialize_cache(&provider.path)?;
        let _ = progress_app.emit("google-auth-progress", "Zapisywanie konta…");
        let stored = serde_json::to_string(&credential).map_err(|error| error.to_string())?;
        provider.config.store_password(&stored)?;
        google_oauth::invalidate(&provider.config.id);
        Ok(())
    })
    .await?;
    let account_id = config.id.clone();
    state.accounts.replace_or_add(config)?;
    state.sync.account_changed(&state.events);

    start_initial_sync(
        state.events.clone(),
        state.sync.clone(),
        state.accounts.clone(),
        account_id,
    );
    Ok(())
}

fn start_initial_sync(
    events: SyncEvents,
    sync: Arc<SyncService>,
    accounts: Arc<Accounts>,
    account_id: String,
) {
    // Pierwsze pobranie może trwać długo. Konto jest już zapisane, więc działa w tle.
    tauri::async_runtime::spawn(async move {
        loop {
            if accounts.account(&account_id).is_err() {
                break;
            }
            match sync.run_account(events.clone(), true, &account_id).await {
                Err(error) if error == "Synchronizacja już trwa." => {
                    tokio::time::sleep(std::time::Duration::from_secs(2)).await;
                }
                _ => break,
            }
        }
    });
}

#[tauri::command]
fn switch_account(
    state: State<'_, AppState>,
    online: bool,
    account_id: Option<String>,
) -> Result<(), String> {
    if state.configuring_account.swap(true, Ordering::AcqRel) {
        return Err("Trwa konfiguracja konta.".into());
    }
    let _guard = ConfigureGuard(&state.configuring_account);
    state.accounts.select(online, account_id.as_deref())?;
    state.sync.account_changed(&state.events);
    Ok(())
}

#[tauri::command]
fn set_default_account(state: State<'_, AppState>, id: String) -> Result<(), String> {
    state.accounts.set_default(&id)
}

#[tauri::command]
fn schedule_message(
    state: State<'_, AppState>,
    request: scheduled::ScheduleRequest,
) -> Result<(), String> {
    state.scheduled.schedule(request)
}

#[tauri::command]
fn list_scheduled_messages(
    state: State<'_, AppState>,
) -> Result<Vec<scheduled::ScheduledMessage>, String> {
    state.scheduled.list()
}

#[tauri::command]
fn cancel_scheduled_message(state: State<'_, AppState>, id: String) -> Result<(), String> {
    state.scheduled.cancel(&id)
}

#[tauri::command]
async fn sync_account(state: State<'_, AppState>) -> Result<usize, String> {
    state.sync.run(state.events.clone(), false).await
}

fn attachment_suggested_name(filename: &str) -> String {
    let name: String = filename
        .chars()
        .filter(|character| !character.is_control() && !matches!(character, '/' | '\\'))
        .take(180)
        .collect();
    let name = name.trim().trim_matches('.');
    if name.is_empty() {
        "zalacznik".into()
    } else {
        name.into()
    }
}

#[tauri::command]
fn list_contacts(state: State<'_, AppState>, query: String) -> Result<Vec<Contact>, String> {
    state.contacts.list(&query)
}

fn recipient_account(settings: &accounts::AccountSettings) -> String {
    settings
        .account
        .as_ref()
        .filter(|_| settings.active)
        .map(|account| account.id.clone())
        .unwrap_or_else(|| "demo".into())
}

#[tauri::command]
async fn recipient_history(
    state: State<'_, AppState>,
    sender_account_id: Option<String>,
) -> Result<Vec<Contact>, String> {
    let settings = state.accounts.settings()?;
    let account = sender_account_id.unwrap_or_else(|| recipient_account(&settings));
    let provider = state
        .accounts
        .account(&account)
        .and_then(|config| state.accounts.provider_for_config(config))
        .ok();
    let contacts = state.contacts.clone();
    blocking(move || {
        let history = contacts.recipient_history(&account)?;
        if let Some(provider) = provider.filter(|provider| provider.config.id == account) {
            let existing: std::collections::HashSet<_> = history
                .iter()
                .map(|contact| contact.email.to_lowercase())
                .collect();
            let mut seen = existing;
            let missing: Vec<_> = provider
                .cached_sent_recipients()?
                .into_iter()
                .filter(|recipient| seen.insert(recipient.email.to_string().to_lowercase()))
                .collect();
            if !missing.is_empty() {
                contacts.remember(&account, &missing)?;
                return contacts.recipient_history(&account);
            }
        }
        Ok(history)
    })
    .await
}

#[tauri::command]
fn save_contact(state: State<'_, AppState>, contact: Contact) -> Result<Contact, String> {
    state.contacts.save(contact)
}

#[tauri::command]
fn delete_contact(state: State<'_, AppState>, id: String) -> Result<(), String> {
    state.contacts.delete(&id)
}

async fn pick_vcard(window: tauri::WebviewWindow, save: bool) -> Result<Option<PathBuf>, String> {
    let (sender, receiver) = tokio::sync::oneshot::channel();
    let dialog_window = window.clone();
    window
        .run_on_main_thread(move || {
            let result = (|| {
                let parent = dialog_window
                    .gtk_window()
                    .map_err(|error| error.to_string())?;
                let action = if save {
                    gtk::FileChooserAction::Save
                } else {
                    gtk::FileChooserAction::Open
                };
                let dialog = gtk::FileChooserNative::new(
                    Some(if save {
                        "Eksport kontaktów"
                    } else {
                        "Import kontaktów"
                    }),
                    Some(&parent),
                    action,
                    Some(if save { "Zapisz" } else { "Importuj" }),
                    Some("Anuluj"),
                );
                dialog.set_modal(true);
                let filter = gtk::FileFilter::new();
                filter.set_name(Some("Kontakty vCard (*.vcf)"));
                filter.add_pattern("*.vcf");
                dialog.add_filter(filter);
                if save {
                    dialog.set_do_overwrite_confirmation(true);
                    dialog.set_current_name("kontakty.vcf");
                }
                let path = if dialog.run() == gtk::ResponseType::Accept {
                    dialog.filename()
                } else {
                    None
                };
                dialog.destroy();
                Ok::<_, String>(path)
            })();
            let _ = sender.send(result);
        })
        .map_err(|error| error.to_string())?;
    receiver.await.map_err(|error| error.to_string())?
}

#[tauri::command]
async fn import_contacts(
    window: tauri::WebviewWindow,
    state: State<'_, AppState>,
) -> Result<Option<(usize, usize)>, String> {
    let Some(path) = pick_vcard(window, false).await? else {
        return Ok(None);
    };
    let contacts = state.contacts.clone();
    blocking(move || {
        let metadata = std::fs::metadata(&path).map_err(|error| error.to_string())?;
        if !metadata.is_file() || metadata.len() > 10 * 1024 * 1024 {
            return Err("Plik vCard może mieć maksymalnie 10 MiB.".into());
        }
        let text = std::fs::read_to_string(path).map_err(|error| error.to_string())?;
        contacts.import_vcard(&text).map(Some)
    })
    .await
}

#[tauri::command]
async fn export_contacts(
    window: tauri::WebviewWindow,
    state: State<'_, AppState>,
) -> Result<bool, String> {
    let Some(path) = pick_vcard(window, true).await? else {
        return Ok(false);
    };
    let contacts = state.contacts.clone();
    blocking(move || {
        let text = contacts.export_vcard()?;
        std::fs::write(path, text).map_err(|error| error.to_string())?;
        Ok(true)
    })
    .await
}

#[tauri::command]
fn set_compose_active(state: State<'_, AppState>, active: bool) {
    state.compose_active.store(active, Ordering::Release);
}

#[tauri::command]
async fn choose_compose_files(
    window: tauri::WebviewWindow,
    state: State<'_, AppState>,
) -> Result<Vec<FileInfo>, String> {
    let (sender, receiver) = tokio::sync::oneshot::channel();
    let dialog_window = window.clone();
    window
        .run_on_main_thread(move || {
            let result = (|| {
                let parent = dialog_window
                    .gtk_window()
                    .map_err(|error| error.to_string())?;
                let dialog = gtk::FileChooserNative::new(
                    Some("Dodaj załączniki"),
                    Some(&parent),
                    gtk::FileChooserAction::Open,
                    Some("Dodaj"),
                    Some("Anuluj"),
                );
                dialog.set_modal(true);
                dialog.set_select_multiple(true);
                let paths = if dialog.run() == gtk::ResponseType::Accept {
                    dialog.filenames()
                } else {
                    Vec::new()
                };
                dialog.destroy();
                Ok::<_, String>(paths)
            })();
            let _ = sender.send(result);
        })
        .map_err(|error| error.to_string())?;
    let paths = receiver.await.map_err(|error| error.to_string())??;
    let store = state.compose.clone();
    blocking(move || store.stage(&paths)).await
}

#[tauri::command]
fn get_draft_files(state: State<'_, AppState>, id: String) -> Result<Vec<FileInfo>, String> {
    state.compose.for_draft(&id)
}

#[tauri::command]
fn discard_compose_files(state: State<'_, AppState>, ids: Vec<String>) -> Result<(), String> {
    state.compose.discard_unbound(&ids)
}

#[tauri::command]
async fn open_attachment_preview(
    state: State<'_, AppState>,
    thread_id: String,
    attachment_id: String,
) -> Result<preview::PreviewPage, String> {
    let provider = state.accounts.mail()?;
    let conversation = provider
        .get_thread(&thread_id)?
        .ok_or("Nie znaleziono wiadomości.")?;
    let attachment = conversation
        .messages
        .iter()
        .flat_map(|message| &message.attachments)
        .find(|file| file.id == attachment_id)
        .ok_or("Nie znaleziono załącznika.")?;
    if attachment.size_bytes > 12 * 1024 * 1024 {
        return Err("Podgląd jest dostępny dla plików do 12 MiB.".into());
    }
    let outgoing_id = attachment.id.strip_prefix("outgoing-").map(str::to_owned);
    let compose = state.compose.clone();
    let previews = state.previews.clone();
    blocking(move || {
        let bytes = if let Some(id) = outgoing_id {
            compose.files(&[id])?.remove(0).bytes
        } else {
            provider.attachment_data(&thread_id, &attachment_id)?
        };
        previews.open(bytes)
    })
    .await
}

#[tauri::command]
async fn preview_pdf_page(
    state: State<'_, AppState>,
    id: String,
    page: i32,
) -> Result<preview::PreviewPage, String> {
    let previews = state.previews.clone();
    blocking(move || previews.get(&id, page)).await
}

#[tauri::command]
fn close_attachment_preview(state: State<'_, AppState>, id: String) -> Result<(), String> {
    state.previews.close(&id)
}

#[tauri::command]
async fn save_attachment(
    window: tauri::WebviewWindow,
    state: State<'_, AppState>,
    thread_id: String,
    attachment_id: String,
) -> Result<bool, String> {
    let provider = state.accounts.mail()?;
    let conversation = provider
        .get_thread(&thread_id)?
        .ok_or("Nie znaleziono wiadomości.")?;
    let attachment = conversation
        .messages
        .iter()
        .flat_map(|message| &message.attachments)
        .find(|file| file.id == attachment_id)
        .ok_or("Nie znaleziono załącznika.")?;
    let filename = attachment_suggested_name(&attachment.filename);
    let outgoing_id = attachment.id.strip_prefix("outgoing-").map(str::to_owned);
    let store = state.compose.clone();

    let (sender, receiver) = tokio::sync::oneshot::channel();
    let dialog_window = window.clone();
    window
        .run_on_main_thread(move || {
            let result = (|| {
                let parent = dialog_window
                    .gtk_window()
                    .map_err(|error| error.to_string())?;
                let dialog = gtk::FileChooserNative::new(
                    Some("Zapisz załącznik"),
                    Some(&parent),
                    gtk::FileChooserAction::Save,
                    Some("Zapisz"),
                    Some("Anuluj"),
                );
                dialog.set_modal(true);
                dialog.set_do_overwrite_confirmation(true);
                dialog.set_current_name(&filename);
                let response = dialog.run();
                let path = if response == gtk::ResponseType::Accept {
                    dialog.filename()
                } else {
                    None
                };
                dialog.destroy();
                Ok::<_, String>(path)
            })();
            let _ = sender.send(result);
        })
        .map_err(|error| error.to_string())?;
    let path = receiver.await.map_err(|error| error.to_string())??;
    let Some(path) = path else {
        return Ok(false);
    };

    blocking(move || {
        let bytes = if let Some(id) = outgoing_id {
            store.files(&[id])?.remove(0).bytes
        } else {
            provider.attachment_data(&thread_id, &attachment_id)?
        };
        std::fs::write(path, bytes).map_err(|error| format!("Zapis pliku: {error}"))
    })
    .await?;
    Ok(true)
}

#[tauri::command]
fn get_sync_status(state: State<'_, AppState>) -> Result<SyncStatus, String> {
    state.sync.status()
}

#[tauri::command]
fn set_sync_preferences(
    state: State<'_, AppState>,
    preferences: SyncPreferences,
) -> Result<SyncStatus, String> {
    state.sync.set_preferences(&state.events, preferences)
}

#[tauri::command]
async fn search_mailbox(
    state: State<'_, AppState>,
    query: String,
) -> Result<Vec<MailThread>, String> {
    let provider = state.accounts.imap()?;
    let sync = state.sync.clone();
    blocking(move || sync.maintenance(|| provider.search_mailbox(&query))).await
}

#[tauri::command]
fn history_available(state: State<'_, AppState>, folder: String) -> Result<bool, String> {
    match state.accounts.imap() {
        Ok(provider) => provider.has_older(&folder),
        Err(_) => Ok(false),
    }
}

#[tauri::command]
async fn load_older_mail(state: State<'_, AppState>, folder: String) -> Result<bool, String> {
    let provider = state.accounts.imap()?;
    let sync = state.sync.clone();
    blocking(move || sync.maintenance(|| provider.load_older(&folder))).await
}

fn list_with_tools(
    provider: &dyn MailProvider,
    path: &std::path::Path,
    folder: &str,
    query: &str,
    focused: Option<bool>,
    mut filters: MailQuickFilters,
) -> Result<Vec<MailThread>, String> {
    let local_category = filters
        .category_id
        .as_ref()
        .filter(|id| id.starts_with("local-cat:"))
        .cloned();
    if local_category.is_some() {
        filters.category_id = None;
    }
    if folder == "all-mail" {
        let mut threads = Vec::new();
        for source in ["inbox", "drafts", "sent", "archive", "junk", "deleted"] {
            let items = provider.list_threads(source, query, None, &filters)?;
            threads.extend(mail_tools::prepare_threads(
                path,
                items,
                folder,
                local_category.as_deref(),
            )?);
        }
        threads.sort_by(|left, right| right.received_at.cmp(&left.received_at));
        return Ok(threads);
    }
    let source_folder = match folder {
        "snoozed" => "inbox",
        _ => folder,
    };
    let threads = provider.list_threads(source_folder, query, None, &filters)?;
    let mut threads =
        mail_tools::prepare_threads(path, threads, folder, local_category.as_deref())?;
    if folder == "inbox" {
        if let Some(priority) = focused {
            threads.retain(|thread| thread.focused == priority);
        }
    }
    Ok(threads)
}

#[tauri::command]
async fn set_local_priority(
    state: State<'_, AppState>,
    id: String,
    priority: bool,
) -> Result<(), String> {
    let path = state.accounts.active_cache_path()?;
    blocking(move || mail_tools::set_priority(&path, &id, priority)).await
}

#[tauri::command]
async fn list_threads(
    state: State<'_, AppState>,
    folder: String,
    query: String,
    focused: Option<bool>,
    filters: MailQuickFilters,
) -> Result<Vec<MailThread>, String> {
    let provider = state.accounts.mail()?;
    let path = state.accounts.active_cache_path()?;
    blocking(move || list_with_tools(provider.as_ref(), &path, &folder, &query, focused, filters))
        .await
}

fn tool_members(accounts: &Accounts, id: &str) -> Result<Vec<String>, String> {
    if id.starts_with("imap-") || id.starts_with("gmail-") {
        return accounts.imap()?.conversation_members(id, true);
    }
    Ok(vec![id.to_owned()])
}

#[tauri::command]
async fn create_local_category(
    state: State<'_, AppState>,
    name: String,
    color: String,
) -> Result<(), String> {
    let path = state.accounts.active_cache_path()?;
    blocking(move || mail_tools::create_category(&path, &name, &color)).await
}

#[tauri::command]
async fn update_local_category(
    state: State<'_, AppState>,
    id: String,
    name: String,
    color: String,
) -> Result<(), String> {
    let path = state.accounts.active_cache_path()?;
    blocking(move || mail_tools::update_category(&path, &id, &name, &color)).await
}

#[tauri::command]
async fn delete_local_category(state: State<'_, AppState>, id: String) -> Result<(), String> {
    let path = state.accounts.active_cache_path()?;
    blocking(move || mail_tools::delete_category(&path, &id)).await
}

#[tauri::command]
async fn set_mail_reminder(
    state: State<'_, AppState>,
    id: String,
    due: Option<i64>,
) -> Result<(), String> {
    let path = state.accounts.active_cache_path()?;
    let members = tool_members(&state.accounts, &id)?;
    blocking(move || mail_tools::set_reminder(&path, &members, due)).await
}

#[tauri::command]
async fn get_thread(
    state: State<'_, AppState>,
    id: String,
) -> Result<Option<MailConversation>, String> {
    let provider = state.accounts.mail()?;
    let path = state.accounts.active_cache_path()?;
    blocking(move || {
        let Some(mut conversation) = provider.get_thread(&id)? else {
            return Ok(None);
        };
        let mut threads = mail_tools::prepare_threads(&path, vec![conversation.thread], "", None)?;
        conversation.thread = threads.remove(0);
        Ok(Some(conversation))
    })
    .await
}

#[tauri::command]
fn list_categories(state: State<'_, AppState>) -> Result<Vec<MailCategory>, String> {
    let mut categories = state.accounts.mail()?.list_categories()?;
    categories.extend(mail_tools::categories(
        &state.accounts.active_cache_path()?,
    )?);
    Ok(categories)
}

#[tauri::command]
async fn sync_gmail_labels(
    state: State<'_, AppState>,
) -> Result<gmail_labels::LabelSyncResult, String> {
    let provider = state.accounts.imap()?;
    blocking(move || gmail_labels::sync(&provider)).await
}

#[tauri::command]
async fn load_gmail_label(
    state: State<'_, AppState>,
    category_id: String,
) -> Result<usize, String> {
    let provider = state.accounts.imap()?;
    blocking(move || gmail_labels::load_label(&provider, &category_id)).await
}

#[tauri::command]
async fn save_gmail_label(
    state: State<'_, AppState>,
    category_id: Option<String>,
    name: String,
) -> Result<(), String> {
    let provider = state.accounts.imap()?;
    blocking(move || gmail_labels::save_label(&provider, category_id.as_deref(), &name)).await
}

#[tauri::command]
async fn toggle_category(
    state: State<'_, AppState>,
    thread_id: String,
    category_id: String,
) -> Result<bool, String> {
    if category_id.starts_with("local-cat:") {
        let path = state.accounts.active_cache_path()?;
        let members = tool_members(&state.accounts, &thread_id)?;
        return blocking(move || mail_tools::toggle_category(&path, &members, &category_id)).await;
    }
    if category_id.starts_with("gmail-label:") {
        let provider = state.accounts.imap()?;
        return blocking(move || gmail_labels::toggle(&provider, &thread_id, &category_id)).await;
    }
    let provider = state.accounts.mail()?;
    blocking(move || provider.toggle_category(&thread_id, &category_id)).await
}

#[tauri::command]
fn send_read_receipt(state: State<'_, AppState>, message_id: String) -> Result<(), String> {
    state.accounts.mail()?.mark_read_receipt_sent(&message_id)?;
    let _ = notify_rust::Notification::new()
        .summary("Potwierdzenie odczytu zapisane")
        .body("W trybie demo odpowiedź nie została wysłana do sieci.")
        .show();
    Ok(())
}

#[tauri::command]
async fn set_read(
    app: AppHandle,
    state: State<'_, AppState>,
    id: String,
    unread: bool,
) -> Result<(), String> {
    if id.starts_with("imap-") {
        let provider = state.accounts.imap()?;
        blocking(move || offline::enqueue(&provider, &id, "unread", unread)).await?;
        state.sync.request_sync();
        let _ = app.emit("offline-queue-changed", ());
        return Ok(());
    }
    if id.starts_with("gmail-") {
        let provider = state.accounts.imap()?;
        return blocking(move || {
            gmail_labels::set_system_label(&provider, &id, "UNREAD", unread)?;
            provider.set_unread(&id, unread)
        })
        .await;
    }
    let provider = state.accounts.mail()?;
    blocking(move || provider.set_unread(&id, unread)).await
}

#[tauri::command]
async fn delete_threads(
    app: AppHandle,
    state: State<'_, AppState>,
    ids: Vec<String>,
    permanent: bool,
    operation_id: String,
) -> Result<providers::BulkDeleteResult, String> {
    if ids.len() > 1000 {
        return Err("Zaznacz maksymalnie 1000 konwersacji.".into());
    }
    let provider = state.accounts.mail()?;
    let imap = state.accounts.imap().ok();
    let compose = state.compose.clone();
    let queue_app = app.clone();
    let result = blocking(move || {
        let mut seen = std::collections::HashSet::new();
        let ids = ids
            .into_iter()
            .filter(|id| seen.insert(id.clone()))
            .collect::<Vec<_>>();
        let mut result = providers::BulkDeleteResult::default();
        let mut online_ids = Vec::new();
        let total = ids.len();
        let progress = |done: usize, total: usize| {
            let _ = app.emit("bulk-delete-progress", (&operation_id, done, total));
        };
        progress(0, total);
        for id in ids {
            let queue_move = !permanent && id.starts_with("imap-") && imap.is_some();
            if queue_move {
                let provider = imap.as_ref().unwrap();
                match offline::enqueue_move(provider, &id, "deleted") {
                    Ok(()) => {
                        result.queued.push(id.clone());
                        result.succeeded.push(id);
                    }
                    Err(error) => result.failed.push((id, error)),
                }
            } else if let Some(provider) = imap.as_ref().filter(|_| id.starts_with("imap-")) {
                match offline::ensure_no_flags(provider, &id) {
                    Ok(()) => online_ids.push(id),
                    Err(error) => result.failed.push((id, error)),
                }
            } else {
                online_ids.push(id);
            }
        }
        let completed = total - online_ids.len();
        progress(completed, total);
        if !online_ids.is_empty() {
            let mut online_progress = |done: usize, _: usize| progress(completed + done, total);
            let online_result = provider.delete_batch(&online_ids, permanent, &mut online_progress);
            result.succeeded.extend(online_result.succeeded);
            result.failed.extend(online_result.failed);
        }
        if permanent {
            for id in &result.succeeded {
                let _ = compose.bind(id, &[]);
            }
        }
        Ok(result)
    })
    .await?;
    if !result.queued.is_empty() {
        state.sync.request_sync();
        let _ = queue_app.emit("offline-queue-changed", ());
    }
    Ok(result)
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct MoveUndo {
    token: String,
    account_id: Option<String>,
    id: String,
    original: String,
}

#[tauri::command]
async fn move_thread_undoable(
    state: State<'_, AppState>,
    id: String,
    folder: String,
) -> Result<MoveUndo, String> {
    if !["archive", "deleted", "junk"].contains(&folder.as_str()) {
        return Err("Nieobsługiwany folder docelowy.".into());
    }
    let provider = state.accounts.mail()?;
    let account = state.accounts.settings()?.account.filter(|_| {
        state
            .accounts
            .settings()
            .is_ok_and(|settings| settings.active)
    });
    let original = provider
        .get_thread(&id)?
        .ok_or("Brak wiadomości.")?
        .thread
        .folder;
    let token = format!(
        "move:{}",
        chrono::Utc::now().timestamp_nanos_opt().unwrap_or_default()
    );
    if id.starts_with("imap-") {
        let config = account.ok_or("Brak konta.")?;
        let imap = state.accounts.provider_for_config(config.clone())?;
        let operation = token.clone();
        let thread_id = id.clone();
        blocking(move || {
            offline::enqueue_move_with_undo(
                &imap,
                &thread_id,
                &folder,
                Some(&operation),
                chrono::Utc::now().timestamp() + 8,
            )
        })
        .await?;
        let sync = state.sync.clone();
        let events = state.events.clone();
        let account_id = config.id.clone();
        tauri::async_runtime::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_secs(9)).await;
            sync.request_account_sync(account_id.clone());
            if sync
                .status()
                .is_ok_and(|status| !status.preferences.enabled)
            {
                let _ = sync.run_account(events, false, &account_id).await;
            }
        });
        return Ok(MoveUndo {
            token,
            account_id: Some(config.id),
            id,
            original,
        });
    }
    if id.starts_with("gmail-") {
        return Err("Otwórz folder pocztowy, aby przenieść wiadomość.".into());
    }
    let demo = state.demo.clone();
    let thread_id = id.clone();
    blocking(move || demo.move_thread(&thread_id, &folder)).await?;
    Ok(MoveUndo {
        token,
        account_id: None,
        id,
        original,
    })
}

#[tauri::command]
async fn undo_thread_move(state: State<'_, AppState>, operation: MoveUndo) -> Result<(), String> {
    if let Some(account_id) = operation.account_id {
        let config = state.accounts.account(&account_id)?;
        let provider = state.accounts.provider_for_config(config)?;
        return blocking(move || offline::undo_move(&provider, &operation.token)).await;
    }
    let demo = state.demo.clone();
    blocking(move || demo.move_thread(&operation.id, &operation.original)).await
}

#[tauri::command]
async fn move_thread(
    app: AppHandle,
    state: State<'_, AppState>,
    id: String,
    folder: String,
) -> Result<bool, String> {
    let provider = state.accounts.mail()?;
    let imap = state.accounts.imap().ok();
    let queued = blocking(move || {
        if let Some(imap) = imap.filter(|_| id.starts_with("imap-")) {
            offline::enqueue_move(&imap, &id, &folder)?;
            return Ok(true);
        }
        provider.move_thread(&id, &folder)?;
        Ok(false)
    })
    .await?;
    if queued {
        state.sync.request_sync();
        let _ = app.emit("offline-queue-changed", ());
    }
    Ok(queued)
}

#[tauri::command]
async fn delete_permanently(state: State<'_, AppState>, id: String) -> Result<(), String> {
    let provider = state.accounts.mail()?;
    let imap = state.accounts.imap().ok();
    let store = state.compose.clone();
    blocking(move || {
        if let Some(imap) = imap.filter(|_| id.starts_with("imap-")) {
            offline::ensure_no_flags(&imap, &id)?;
        }
        provider.delete_permanently(&id)?;
        let _ = store.bind(&id, &[]);
        Ok(())
    })
    .await
}

#[tauri::command]
async fn toggle_flag(
    app: AppHandle,
    state: State<'_, AppState>,
    id: String,
) -> Result<bool, String> {
    if id.starts_with("imap-") {
        let provider = state.accounts.imap()?;
        let next = blocking(move || {
            let conversation = provider.get_thread(&id)?.ok_or("Brak wiadomości.")?;
            let next = !conversation.thread.flagged;
            offline::enqueue(&provider, &id, "flagged", next)?;
            Ok(next)
        })
        .await?;
        state.sync.request_sync();
        let _ = app.emit("offline-queue-changed", ());
        return Ok(next);
    }
    if id.starts_with("gmail-") {
        let provider = state.accounts.imap()?;
        return blocking(move || {
            let conversation = provider.get_thread(&id)?.ok_or("Brak wiadomości.")?;
            let next = !conversation.thread.flagged;
            gmail_labels::set_system_label(&provider, &id, "STARRED", next)?;
            provider.toggle_flag(&id)?;
            Ok(next)
        })
        .await;
    }
    let provider = state.accounts.mail()?;
    blocking(move || provider.toggle_flag(&id)).await
}

#[tauri::command]
fn offline_queue_status(state: State<'_, AppState>) -> Result<offline::QueueStatus, String> {
    match state.accounts.imap() {
        Ok(provider) => offline::status(&provider),
        Err(_) => Ok(offline::QueueStatus::default()),
    }
}

#[tauri::command]
async fn discard_blocked_offline_flags(
    app: AppHandle,
    state: State<'_, AppState>,
) -> Result<(), String> {
    let provider = state.accounts.imap()?;
    blocking(move || offline::discard_blocked(&provider)).await?;
    state.sync.request_sync();
    let _ = app.emit("offline-queue-changed", ());
    Ok(())
}

#[tauri::command]
#[allow(clippy::too_many_arguments)]
async fn send_demo_message(
    state: State<'_, AppState>,
    draft_id: Option<String>,
    reply_to_id: Option<String>,
    file_ids: Option<Vec<String>>,
    sender_account_id: Option<String>,
    to: String,
    cc: Option<String>,
    subject: String,
    body: String,
) -> Result<(), String> {
    let provider = state
        .accounts
        .mail_for_sender(sender_account_id.as_deref())?;
    let settings = state.accounts.settings()?;
    let online = settings.active;
    let account = sender_account_id
        .clone()
        .unwrap_or_else(|| recipient_account(&settings));
    let cc = cc.unwrap_or_default();
    let (to_recipients, cc_recipients) = recipients::recipients(&to, &cc)?;
    let mut recipients = to_recipients;
    recipients.extend(cc_recipients);
    let contacts = state.contacts.clone();
    let compose = state.compose.clone();
    let file_ids = file_ids.unwrap_or_default();
    if !file_ids.is_empty() && draft_id.is_none() {
        return Err("Najpierw zapisz szkic z załącznikami.".into());
    }
    if let Some(id) = draft_id.as_ref() {
        state.scheduled.cancel_draft(id)?;
        state.compose.bind(id, &file_ids)?;
    }
    let files = state.compose.files(&file_ids)?;
    let notification_to = to.clone();
    let notification_subject = subject.clone();
    blocking(move || {
        provider.send_with_cc(
            draft_id.as_deref(),
            reply_to_id.as_deref(),
            &to,
            &cc,
            &subject,
            &body,
            &files,
        )?;
        if contacts.remember(&account, &recipients).is_err() {
            eprintln!("Nie udało się zapisać historii odbiorców.");
        }
        if let Some(id) = draft_id.as_ref() {
            let _ = compose.remove_copies(id);
        }
        if !files.is_empty() {
            let id = draft_id.as_deref().ok_or("Brak identyfikatora szkicu.")?;
            provider.record_sent_files(id, &files).map_err(|error| {
                format!("Wysłano wiadomość. Nie zapisano metadanych załączników. Nie wysyłaj ponownie: {error}")
            })?;
        }
        Ok(())
    })
    .await?;
    let _ = notify_rust::Notification::new()
        .summary(if online {
            "Wiadomość wysłana przez SMTP"
        } else {
            "Wiadomość zapisana w trybie demo"
        })
        .body(&format!("Do: {notification_to} · {notification_subject}"))
        .show();
    Ok(())
}

#[tauri::command]
#[allow(clippy::too_many_arguments)]
fn save_draft(
    state: State<'_, AppState>,
    id: Option<String>,
    reply_to_id: Option<String>,
    file_ids: Option<Vec<String>>,
    sender_account_id: Option<String>,
    to: String,
    cc: Option<String>,
    subject: String,
    body: String,
) -> Result<String, String> {
    let id = state
        .accounts
        .mail_for_sender(sender_account_id.as_deref())?
        .save_reply_draft(id.as_deref(), reply_to_id.as_deref(), &to, &subject, &body)?;
    state
        .compose
        .save_copies(&id, cc.as_deref().unwrap_or_default())?;
    if let Some(files) = file_ids {
        state.compose.bind(&id, &files)?;
    }
    Ok(id)
}

#[tauri::command]
fn get_draft_reply(state: State<'_, AppState>, id: String) -> Result<Option<String>, String> {
    state.accounts.mail()?.draft_reply_to(&id)
}

#[tauri::command]
fn get_draft_cc(state: State<'_, AppState>, id: String) -> Result<String, String> {
    state.compose.copies(&id)
}

#[tauri::command]
fn delete_draft(state: State<'_, AppState>, id: String) -> Result<(), String> {
    state.scheduled.cancel_draft(&id)?;
    state.accounts.mail()?.delete_draft(&id)?;
    state.compose.remove_copies(&id)?;
    state.compose.bind(&id, &[])
}

fn active_google_account(state: &AppState) -> Result<Option<String>, String> {
    let settings = state.accounts.settings()?;
    Ok(settings
        .account
        .filter(|account| settings.active && account.google_oauth)
        .map(|account| account.id))
}

#[tauri::command]
async fn sync_google_services(
    state: State<'_, AppState>,
) -> Result<google_services::ServiceStatus, String> {
    let account = active_google_account(&state)?.ok_or("Brak aktywnego konta Google.")?;
    let services = state.google_services.clone();
    let accounts = state.accounts.clone();
    blocking(move || services.sync_checked(&account, || accounts.account(&account).map(|_| ())))
        .await
}

#[tauri::command]
fn list_google_contacts(state: State<'_, AppState>) -> Result<Vec<Contact>, String> {
    let Some(account) = active_google_account(&state)? else {
        return Ok(Vec::new());
    };
    state.google_services.contacts(&account)
}

#[tauri::command]
fn list_events(
    state: State<'_, AppState>,
    start: String,
    days: i64,
) -> Result<Vec<CalendarEvent>, String> {
    if let Some(account) = active_google_account(&state)? {
        return state.google_services.events(&account, &start, days);
    }
    if state.accounts.settings()?.active {
        return Ok(Vec::new());
    }
    state.demo.list_events(&start, days)
}

#[tauri::command]
#[allow(clippy::too_many_arguments)]
async fn create_event(
    state: State<'_, AppState>,
    title: String,
    starts_at: String,
    ends_at: String,
    location: String,
    description: String,
    recurrence_rule: String,
    reminder_minutes: Option<i64>,
    all_day: Option<bool>,
) -> Result<(), String> {
    let all_day = all_day.unwrap_or(false);
    if let Some(account) = active_google_account(&state)? {
        let services = state.google_services.clone();
        return blocking(move || {
            services.save_event(
                &account,
                None,
                &title,
                &starts_at,
                &ends_at,
                &location,
                &description,
                &recurrence_rule,
                reminder_minutes,
                all_day,
            )
        })
        .await;
    }
    if state.accounts.settings()?.active {
        return Err("Kalendarz tego konta nie ma skonfigurowanej synchronizacji.".into());
    }
    state.demo.create_event(
        &title,
        &starts_at,
        &ends_at,
        &location,
        &description,
        &recurrence_rule,
        reminder_minutes,
        all_day,
    )
}

#[tauri::command]
#[allow(clippy::too_many_arguments)]
async fn update_google_event(
    state: State<'_, AppState>,
    id: String,
    title: String,
    starts_at: String,
    ends_at: String,
    location: String,
    description: String,
    recurrence_rule: String,
    reminder_minutes: Option<i64>,
    all_day: Option<bool>,
) -> Result<(), String> {
    let account = active_google_account(&state)?.ok_or("Brak konta Google.")?;
    let services = state.google_services.clone();
    blocking(move || {
        services.save_event(
            &account,
            Some(&id),
            &title,
            &starts_at,
            &ends_at,
            &location,
            &description,
            &recurrence_rule,
            reminder_minutes,
            all_day.unwrap_or(false),
        )
    })
    .await
}

#[tauri::command]
async fn delete_google_event(state: State<'_, AppState>, id: String) -> Result<(), String> {
    let account = active_google_account(&state)?.ok_or("Brak konta Google.")?;
    let services = state.google_services.clone();
    blocking(move || services.delete_event(&account, &id)).await
}

#[tauri::command]
async fn save_google_contact(
    state: State<'_, AppState>,
    contact: Contact,
    original: Option<Contact>,
) -> Result<(), String> {
    let account = active_google_account(&state)?.ok_or("Brak konta Google.")?;
    let services = state.google_services.clone();
    blocking(move || services.save_contact(&account, &contact, original.as_ref())).await
}

#[tauri::command]
async fn delete_google_contact(state: State<'_, AppState>, id: String) -> Result<(), String> {
    let account = active_google_account(&state)?.ok_or("Brak konta Google.")?;
    let services = state.google_services.clone();
    blocking(move || services.delete_contact(&account, &id)).await
}

#[tauri::command]
async fn respond_to_invite(
    state: State<'_, AppState>,
    event_id: String,
    status: String,
) -> Result<(), String> {
    if let Some(account) = active_google_account(&state)? {
        let services = state.google_services.clone();
        return blocking(move || services.respond_event(&account, &event_id, &status)).await;
    }
    if state.accounts.settings()?.active {
        return Err("Synchronizacja odpowiedzi kalendarzowych jest niedostępna.".into());
    }
    state.demo.respond_to_invite(&event_id, &status)
}

#[tauri::command]
fn store_credential(account: String, secret: String) -> Result<(), String> {
    let entry = keyring::Entry::new("goshawk", &account).map_err(|error| error.to_string())?;
    entry
        .set_password(&secret)
        .map_err(|error| error.to_string())
}

fn diagnose_google_services(directory: PathBuf) -> Result<(), String> {
    storage::initialize(&directory)?;
    let settings: accounts::AccountSettings = serde_json::from_slice(
        &std::fs::read(directory.join("accounts.json")).map_err(|error| error.to_string())?,
    )
    .map_err(|error| error.to_string())?;
    let account = settings
        .account
        .filter(|account| settings.active && account.google_oauth)
        .ok_or("Brak aktywnego konta Google OAuth.")?;
    let services = google_services::GoogleServices::new(directory.join("google-services.sqlite3"))?;
    let status = services.sync(&account.id)?;
    let (events, contacts) = services.counts(&account.id)?;
    println!(
        "Kalendarz: {} Cache: {events}",
        status.calendar_error.as_deref().unwrap_or("OK")
    );
    println!(
        "Kontakty: {} Cache: {contacts}",
        status.contacts_error.as_deref().unwrap_or("OK")
    );
    Ok(())
}

fn main() {
    let mut arguments = std::env::args_os().skip(1);
    if arguments.next().as_deref() == Some(std::ffi::OsStr::new("--preview-pdf-worker")) {
        let index = arguments
            .next()
            .and_then(|value| value.to_str().and_then(|text| text.parse::<i32>().ok()));
        let result = index
            .ok_or_else(|| "Niepoprawna strona PDF.".to_string())
            .and_then(preview::worker);
        if result.is_err() {
            std::process::exit(1);
        }
        return;
    }
    let mut args = std::env::args_os().skip(1);
    let command = args.next();
    #[cfg(target_os = "linux")]
    if command.as_deref() == Some(std::ffi::OsStr::new("--open-message")) {
        let account_id = args.next().and_then(|value| value.into_string().ok());
        let thread_id = args.next().and_then(|value| value.into_string().ok());
        if let (Some(account_id), Some(thread_id)) = (account_id, thread_id) {
            let message = activation::OpenMessage {
                account_id,
                thread_id,
            };
            if activation::deliver(&message) {
                return;
            }
            activation::queue(message);
        } else {
            return;
        }
    }
    if command.as_deref() == Some(std::ffi::OsStr::new("--configure-google-oauth")) {
        use std::io::Read;
        let mut input = String::new();
        let result = std::io::stdin()
            .read_to_string(&mut input)
            .map_err(|error| error.to_string())
            .and_then(|_| {
                let mut lines = input.lines();
                let id = lines.next().ok_or("Brak Client ID.")?;
                google_oauth::save_client_configuration(id, lines.next())
            });
        if let Err(error) = result {
            eprintln!("Konfiguracja Google: {error}");
            std::process::exit(1);
        }
        println!("Konfiguracja Google zapisana w pęku kluczy.");
        return;
    }
    if command.as_deref() == Some(std::ffi::OsStr::new("--diagnose-google-services")) {
        let result = args
            .next()
            .ok_or("Podaj katalog danych Goshawk.".to_string())
            .and_then(|path| diagnose_google_services(PathBuf::from(path)));
        if let Err(error) = result {
            eprintln!("Diagnostyka Google: {error}");
            std::process::exit(1);
        }
        return;
    }
    #[cfg(target_os = "linux")]
    {
        // GTK używa nazwy procesu jako identyfikatora powierzchni Wayland.
        // Musi odpowiadać nazwie pliku .desktop, aby KDE znalazło ikonę.
        gtk::glib::set_prgname(Some("io.github.zyzus.goshawk"));
    }

    tauri::Builder::default()
        .setup(|app| {
            let path = database_path(app.handle())?;
            let directory = path
                .parent()
                .ok_or_else(|| std::io::Error::other("Brak katalogu danych"))?
                .to_owned();
            #[cfg(target_os = "linux")]
            if let Err(error) = background::initialize_desktop(&directory) {
                use gtk::prelude::*;

                eprintln!("Uruchamianie Goshawk: {error}");
                let dialog = gtk::MessageDialog::builder()
                    .message_type(gtk::MessageType::Error)
                    .buttons(gtk::ButtonsType::Close)
                    .text("Nie można otworzyć magazynu Goshawk")
                    .secondary_text(&error)
                    .build();
                dialog.run();
                dialog.close();
                std::process::exit(1);
            }
            #[cfg(not(target_os = "linux"))]
            storage::initialize(&directory).map_err(std::io::Error::other)?;
            db::initialize_cache(&path).map_err(std::io::Error::other)?;
            let demo = Arc::new(DemoProvider::new(path));
            let compose = Arc::new(
                ComposeStore::new(directory.join("compose.sqlite3"))
                    .map_err(std::io::Error::other)?,
            );
            let contacts = Arc::new(
                ContactStore::new(directory.join("contacts.sqlite3"))
                    .map_err(std::io::Error::other)?,
            );
            let google_services = Arc::new(
                google_services::GoogleServices::new(directory.join("google-services.sqlite3"))
                    .map_err(std::io::Error::other)?,
            );
            let accounts =
                Arc::new(Accounts::load(&directory, demo.clone()).map_err(std::io::Error::other)?);
            accounts.activate_default().map_err(std::io::Error::other)?;
            let google_accounts = accounts
                .settings()
                .map_err(std::io::Error::other)?
                .accounts
                .into_iter()
                .filter(|account| account.google_oauth)
                .map(|account| account.id);
            if let Err(error) = google_oauth::migrate_client_configuration(google_accounts) {
                eprintln!("Konfiguracja klienta Google: {error}");
            }
            let sync = Arc::new(
                SyncService::load(accounts.clone(), directory.clone())
                    .map_err(std::io::Error::other)?,
            );
            let runtime =
                tauri::async_runtime::block_on(async { tokio::runtime::Handle::current() });
            let scheduled = Arc::new(
                scheduled::ScheduledService::new(
                    directory.join("compose.sqlite3"),
                    accounts.clone(),
                    compose.clone(),
                )
                .map_err(std::io::Error::other)?,
            );
            scheduled.clone().start(runtime.clone());
            let event_app = app.handle().clone();
            let events = SyncEvents::new(runtime, move |name, payload| {
                let _ = event_app.emit(name, payload);
            });
            sync.clone().start(events.clone());
            app.manage(AppState {
                previews: Arc::new(preview::PreviewStore::default()),
                demo,
                accounts,
                sync,
                events,
                #[cfg(target_os = "linux")]
                directory,
                compose,
                contacts,
                google_services,
                scheduled,
                compose_active: AtomicBool::new(false),
                configuring_account: AtomicBool::new(false),
            });
            #[cfg(target_os = "linux")]
            if let Err(error) = tray::install(app.handle()) {
                eprintln!("Zasobnik niedostępny, zwykła minimalizacja pozostaje aktywna: {error}");
            }
            #[cfg(target_os = "linux")]
            {
                let handle = app.handle().clone();
                if let Err(error) =
                    activation::listen(app.state::<AppState>().directory.clone(), move || {
                        tray::restore_window(&handle);
                        let _ = handle.emit("open-message-requested", ());
                    })
                {
                    eprintln!("Otwieranie wiadomości z powiadomień niedostępne: {error}");
                }
            }
            #[cfg(target_os = "linux")]
            if let Some(window) = app.get_webview_window("main") {
                let directory = &app.state::<AppState>().directory;
                if let Err(error) = kwin::install(window, directory) {
                    eprintln!("Integracja minimalizacji KWin niedostępna: {error}");
                }
            }
            if let Some(window) = app.get_webview_window("main") {
                window.show().map_err(std::io::Error::other)?;
            }
            Ok(())
        })
        .on_window_event(|window, event| {
            if !matches!(event, tauri::WindowEvent::DragDrop(_)) {
                return;
            }
            let app = window.app_handle().clone();
            let Some(state) = app.try_state::<AppState>() else {
                return;
            };
            if !state.compose_active.load(Ordering::Acquire) {
                return;
            }
            match event {
                tauri::WindowEvent::DragDrop(tauri::DragDropEvent::Enter { .. }) => {
                    let _ = app.emit("compose-drag-state", true);
                }
                tauri::WindowEvent::DragDrop(tauri::DragDropEvent::Leave) => {
                    let _ = app.emit("compose-drag-state", false);
                }
                _ => {}
            }
            let tauri::WindowEvent::DragDrop(tauri::DragDropEvent::Drop { paths, .. }) = event
            else {
                return;
            };
            let _ = app.emit("compose-drag-state", false);
            if paths.is_empty() {
                let _ = app.emit("compose-files-error", "Nie otrzymano plików z pulpitu.");
                return;
            }
            let store = state.compose.clone();
            let paths = paths.clone();
            tauri::async_runtime::spawn(async move {
                match blocking(move || store.stage(&paths)).await {
                    Ok(files) => {
                        let _ = app.emit("compose-files-added", files);
                    }
                    Err(error) => {
                        let _ = app.emit("compose-files-error", error);
                    }
                }
            });
        })
        .invoke_handler(tauri::generate_handler![
            #[cfg(target_os = "linux")]
            take_open_message,
            list_mail_rules,
            save_mail_rule,
            delete_mail_rule,
            get_build_identifier,
            get_background_preferences,
            set_background_preferences,
            bootstrap,
            get_folder_counts,
            discover_account,
            authorize_google,
            configure_account,
            check_account_connection,
            remove_account,
            clear_account_cache,
            switch_account,
            set_default_account,
            schedule_message,
            list_scheduled_messages,
            cancel_scheduled_message,
            sync_account,
            save_attachment,
            open_attachment_preview,
            preview_pdf_page,
            close_attachment_preview,
            set_compose_active,
            choose_compose_files,
            get_draft_files,
            discard_compose_files,
            list_contacts,
            recipient_history,
            save_contact,
            delete_contact,
            import_contacts,
            export_contacts,
            get_sync_status,
            set_sync_preferences,
            list_threads,
            set_local_priority,
            unified_inbox,
            search_cached,
            history_available,
            load_older_mail,
            search_mailbox,
            get_thread,
            list_categories,
            create_local_category,
            update_local_category,
            delete_local_category,
            set_mail_reminder,
            sync_gmail_labels,
            load_gmail_label,
            save_gmail_label,
            toggle_category,
            send_read_receipt,
            set_read,
            delete_threads,
            move_thread,
            move_thread_undoable,
            undo_thread_move,
            delete_permanently,
            toggle_flag,
            offline_queue_status,
            discard_blocked_offline_flags,
            send_demo_message,
            save_draft,
            get_draft_reply,
            get_draft_cc,
            delete_draft,
            sync_google_services,
            list_google_contacts,
            list_events,
            create_event,
            update_google_event,
            delete_google_event,
            save_google_contact,
            delete_google_contact,
            respond_to_invite,
            store_credential
        ])
        .build(tauri::generate_context!())
        .expect("Nie udało się uruchomić okna Goshawk")
        .run(|_, event| {
            #[cfg(target_os = "linux")]
            if matches!(event, tauri::RunEvent::Exit) {
                kwin::uninstall();
            }
        });
}
