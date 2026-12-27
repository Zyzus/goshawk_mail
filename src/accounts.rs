use crate::providers::{AccountConfig, DemoProvider, ImapSmtpProvider, MailProvider};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};

#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct AccountSettings {
    // Ostatnio wybrane konto pozostaje zgodne ze starszym accounts.json.
    pub account: Option<AccountConfig>,
    pub accounts: Vec<AccountConfig>,
    pub active: bool,
    pub default_account_id: Option<String>,
}

pub struct MailSession {
    pub settings: AccountSettings,
    pub provider: Arc<dyn MailProvider>,
}

pub struct Accounts {
    directory: PathBuf,
    demo: Arc<DemoProvider>,
    session: RwLock<MailSession>,
}

impl Accounts {
    pub fn account(&self, id: &str) -> Result<AccountConfig, String> {
        self.settings()?
            .accounts
            .into_iter()
            .find(|account| account.id == id)
            .ok_or_else(|| "Nie znaleziono konta.".into())
    }

    pub fn remove(&self, id: &str) -> Result<(), String> {
        self.update(|settings| {
            if !settings.accounts.iter().any(|account| account.id == id) {
                return Err("Nie znaleziono konta.".into());
            }
            settings.accounts.retain(|account| account.id != id);
            if settings.default_account_id.as_deref() == Some(id) {
                settings.default_account_id =
                    settings.accounts.first().map(|account| account.id.clone());
            }
            if settings
                .account
                .as_ref()
                .is_some_and(|account| account.id == id)
            {
                settings.account = settings.accounts.first().cloned();
                settings.active = settings.account.is_some();
            }
            Ok(())
        })
    }

    pub fn clear_mail_cache(&self, id: &str, allow_local_changes: bool) -> Result<(), String> {
        self.account(id)?;
        let path = self.directory.join(format!("mail-{id}.sqlite3"));
        if path.exists() && !allow_local_changes {
            let connection = crate::storage::open(&path)?;
            let local_changes: i64 = connection
                .query_row(
                    "SELECT (SELECT count(*) FROM offline_flags)
                          + (SELECT count(*) FROM offline_moves)
                          + (SELECT count(*) FROM threads WHERE folder = 'drafts')",
                    [],
                    |row| row.get(0),
                )
                .map_err(|error| error.to_string())?;
            if local_changes > 0 {
                return Err(
                    "Konto ma lokalne szkice lub oczekujące operacje. Najpierw je rozwiąż.".into(),
                );
            }
        }
        self.delete_mail_cache(id)
    }

    pub fn delete_mail_cache(&self, id: &str) -> Result<(), String> {
        if id.is_empty()
            || !id
                .chars()
                .all(|character| character.is_ascii_alphanumeric() || character == '-')
        {
            return Err("Niepoprawny identyfikator konta.".into());
        }
        for suffix in ["", "-wal", "-shm", "-journal"] {
            let file = self.directory.join(format!("mail-{id}.sqlite3{suffix}"));
            match std::fs::remove_file(file) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(format!("Nie można usunąć lokalnego cache: {error}")),
            }
        }
        Ok(())
    }

    pub fn load(directory: &Path, demo: Arc<DemoProvider>) -> Result<Self, String> {
        let path = directory.join("accounts.json");
        let mut settings: AccountSettings = if path.exists() {
            let bytes = std::fs::read(&path).map_err(|error| error.to_string())?;
            serde_json::from_slice(&bytes).map_err(|error| error.to_string())?
        } else {
            AccountSettings::default()
        };
        if let Some(account) = settings.account.as_ref() {
            if !settings.accounts.iter().any(|item| item.id == account.id) {
                settings.accounts.push(account.clone());
            }
        }
        // Starsze profile mogły być przełączone na demo mimo zapisanych kont.
        if !settings.active && !settings.accounts.is_empty() {
            if settings.account.is_none() {
                settings.account = settings.accounts.first().cloned();
            }
            settings.active = true;
        }
        for account in &settings.accounts {
            let valid_id = account
                .id
                .chars()
                .all(|character| character.is_ascii_alphanumeric() || character == '-');
            if !valid_id {
                return Err("Niepoprawny identyfikator konta".into());
            }
            let path = directory.join(format!("mail-{}.sqlite3", account.id));
            if path.exists() {
                crate::db::initialize_cache(&path)?;
                crate::offline::recover_interrupted(&path)?;
            }
        }
        if !settings
            .default_account_id
            .as_ref()
            .is_some_and(|id| settings.accounts.iter().any(|account| &account.id == id))
        {
            settings.default_account_id =
                settings.accounts.first().map(|account| account.id.clone());
        }
        let provider = Self::provider_for(directory, &demo, &settings)?;
        Ok(Self {
            directory: directory.to_owned(),
            demo,
            session: RwLock::new(MailSession { settings, provider }),
        })
    }

    fn provider_for(
        directory: &Path,
        demo: &Arc<DemoProvider>,
        settings: &AccountSettings,
    ) -> Result<Arc<dyn MailProvider>, String> {
        if settings.active {
            let config = settings.account.clone().ok_or("Brak konfiguracji konta")?;
            config.validate()?;
            if !config
                .id
                .chars()
                .all(|character| character.is_ascii_alphanumeric() || character == '-')
            {
                return Err("Niepoprawny identyfikator konta".into());
            }
            let path = directory.join(format!("mail-{}.sqlite3", config.id));
            crate::db::initialize_cache(&path)?;
            let provider = ImapSmtpProvider::new(config, path);
            crate::offline::restore_pending(&provider)?;
            Ok(Arc::new(provider))
        } else {
            Ok(demo.clone())
        }
    }

    pub fn active_cache_path(&self) -> Result<PathBuf, String> {
        let settings = self.settings()?;
        if let Some(account) = settings.account.filter(|_| settings.active) {
            return Ok(self.directory.join(format!("mail-{}.sqlite3", account.id)));
        }
        Ok(self.directory.join("mail-cache.sqlite3"))
    }

    pub fn account_cache_path(&self, account: &AccountConfig) -> PathBuf {
        self.directory.join(format!("mail-{}.sqlite3", account.id))
    }

    pub fn mail(&self) -> Result<Arc<dyn MailProvider>, String> {
        let session = self.session.read().map_err(|error| error.to_string())?;
        Ok(session.provider.clone())
    }

    pub fn settings(&self) -> Result<AccountSettings, String> {
        let session = self.session.read().map_err(|error| error.to_string())?;
        Ok(session.settings.clone())
    }

    fn update(
        &self,
        change: impl FnOnce(&mut AccountSettings) -> Result<(), String>,
    ) -> Result<(), String> {
        let mut session = self.session.write().map_err(|error| error.to_string())?;
        let mut settings = session.settings.clone();
        change(&mut settings)?;
        let provider = Self::provider_for(&self.directory, &self.demo, &settings)?;
        let bytes = serde_json::to_vec_pretty(&settings).map_err(|error| error.to_string())?;
        let temporary = self.directory.join("accounts.json.tmp");
        std::fs::write(&temporary, bytes).map_err(|error| error.to_string())?;
        std::fs::rename(temporary, self.directory.join("accounts.json"))
            .map_err(|error| error.to_string())?;
        *session = MailSession { settings, provider };
        Ok(())
    }

    pub fn add(&self, config: AccountConfig) -> Result<(), String> {
        self.update(|settings| {
            if settings
                .accounts
                .iter()
                .any(|account| account.email.eq_ignore_ascii_case(&config.email))
            {
                return Err("To konto jest już dodane.".into());
            }
            settings.accounts.push(config.clone());
            if settings.default_account_id.is_none() {
                settings.default_account_id = Some(config.id.clone());
            }
            settings.account = Some(config);
            settings.active = true;
            Ok(())
        })
    }

    pub fn replace_or_add(&self, config: AccountConfig) -> Result<(), String> {
        self.update(|settings| {
            if let Some(existing) = settings
                .accounts
                .iter_mut()
                .find(|item| item.id == config.id)
            {
                *existing = config.clone();
            } else {
                if settings
                    .accounts
                    .iter()
                    .any(|item| item.email.eq_ignore_ascii_case(&config.email))
                {
                    return Err("To konto jest już dodane.".into());
                }
                settings.accounts.push(config.clone());
            }
            if settings.default_account_id.is_none() {
                settings.default_account_id = Some(config.id.clone());
            }
            settings.account = Some(config);
            settings.active = true;
            Ok(())
        })
    }

    pub fn select(&self, online: bool, id: Option<&str>) -> Result<(), String> {
        if !online {
            return Err("Tryb demo jest niedostępny. Wybierz konto pocztowe.".into());
        }
        self.update(|settings| {
            if let Some(id) = id {
                let account = settings
                    .accounts
                    .iter()
                    .find(|account| account.id == id)
                    .ok_or("Nie znaleziono konta.")?;
                settings.account = Some(account.clone());
            }
            if settings.account.is_none() {
                return Err("Najpierw skonfiguruj konto IMAP.".into());
            }
            settings.active = true;
            Ok(())
        })
    }

    pub fn set_default(&self, id: &str) -> Result<(), String> {
        self.update(|settings| {
            if !settings.accounts.iter().any(|account| account.id == id) {
                return Err("Nie znaleziono konta.".into());
            }
            settings.default_account_id = Some(id.to_owned());
            Ok(())
        })
    }

    pub fn activate_default(&self) -> Result<(), String> {
        let settings = self.settings()?;
        if let Some(id) = settings.default_account_id {
            if settings.account.as_ref().map(|account| &account.id) != Some(&id) {
                self.select(true, Some(&id))?;
            }
        }
        Ok(())
    }

    pub fn mail_for_sender(&self, id: Option<&str>) -> Result<Arc<dyn MailProvider>, String> {
        match id {
            Some(id) => Ok(Arc::new(self.provider_for_config(self.account(id)?)?)),
            None => self.mail(),
        }
    }

    pub fn imap(&self) -> Result<ImapSmtpProvider, String> {
        let settings = self.settings()?;
        if !settings.active {
            return Err("Konto IMAP nie jest aktywne.".into());
        }
        let config = settings.account.ok_or("Brak konfiguracji konta")?;
        let path = self.directory.join(format!("mail-{}.sqlite3", config.id));
        Ok(ImapSmtpProvider::new(config, path))
    }

    pub fn provider_for_config(&self, config: AccountConfig) -> Result<ImapSmtpProvider, String> {
        config.validate()?;
        if config.id.is_empty()
            || !config
                .id
                .chars()
                .all(|character| character.is_ascii_alphanumeric() || character == '-')
        {
            return Err("Niepoprawny identyfikator konta.".into());
        }
        let path = self.directory.join(format!("mail-{}.sqlite3", config.id));
        Ok(ImapSmtpProvider::new(config, path))
    }

    pub fn new_account(&self, mut config: AccountConfig) -> Result<ImapSmtpProvider, String> {
        config.id = format!(
            "account-{}",
            chrono::Local::now()
                .timestamp_nanos_opt()
                .unwrap_or_default()
        );
        config.validate()?;
        let path = self.directory.join(format!("mail-{}.sqlite3", config.id));
        Ok(ImapSmtpProvider::new(config, path))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn config(id: &str, email: &str) -> AccountConfig {
        AccountConfig {
            id: id.into(),
            email: email.into(),
            imap_host: "imap.example.org".into(),
            imap_port: 993,
            smtp_host: "smtp.example.org".into(),
            smtp_port: 465,
            smtp_starttls: false,
            google_oauth: false,
        }
    }

    #[test]
    fn removes_account_and_protects_local_changes_when_clearing_cache() {
        let timestamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let directory = std::env::temp_dir().join(format!(
            "goshawk-account-maintenance-{}-{timestamp}",
            std::process::id()
        ));
        std::fs::create_dir_all(&directory).unwrap();
        let demo_path = directory.join("demo.sqlite3");
        crate::db::initialize(&demo_path).unwrap();
        let demo = Arc::new(DemoProvider::new(demo_path));
        let accounts = Accounts::load(&directory, demo).unwrap();
        accounts
            .add(config("account-1", "first@example.org"))
            .unwrap();
        accounts
            .add(config("account-2", "second@example.org"))
            .unwrap();
        let path = directory.join("mail-account-2.sqlite3");
        let connection = crate::storage::open(&path).unwrap();
        connection
            .execute(
                "INSERT INTO offline_moves (thread_id, destination) VALUES ('imap-inbox-42-7', 'deleted')",
                [],
            )
            .unwrap();
        drop(connection);
        assert!(accounts.clear_mail_cache("account-2", false).is_err());
        assert!(path.exists());
        let connection = crate::storage::open(&path).unwrap();
        connection.execute("DELETE FROM offline_moves", []).unwrap();
        drop(connection);
        accounts.clear_mail_cache("account-2", false).unwrap();
        assert!(!path.exists());
        accounts.remove("account-2").unwrap();
        assert_eq!(
            accounts.settings().unwrap().account.unwrap().id,
            "account-1"
        );
        assert!(accounts.remove("missing").is_err());
        accounts.remove("account-1").unwrap();
        assert!(!accounts.settings().unwrap().active);
        drop(accounts);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn default_account_is_persisted_and_used_on_start() {
        let directory = std::env::temp_dir().join(format!(
            "goshawk-default-account-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&directory).unwrap();
        let demo_path = directory.join("demo.sqlite3");
        crate::db::initialize(&demo_path).unwrap();
        let demo = Arc::new(DemoProvider::new(demo_path));
        let accounts = Accounts::load(&directory, demo.clone()).unwrap();
        accounts.add(config("first", "first@example.org")).unwrap();
        accounts
            .add(config("second", "second@example.org"))
            .unwrap();
        accounts.set_default("first").unwrap();
        assert!(accounts.set_default("missing").is_err());
        drop(accounts);

        let reopened = Accounts::load(&directory, demo).unwrap();
        reopened.activate_default().unwrap();
        let settings = reopened.settings().unwrap();
        assert_eq!(settings.default_account_id.as_deref(), Some("first"));
        assert_eq!(settings.account.unwrap().id, "first");
        reopened.remove("first").unwrap();
        assert_eq!(
            reopened.settings().unwrap().default_account_id.as_deref(),
            Some("second")
        );
        drop(reopened);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn migrates_legacy_account_and_switches_without_losing_accounts() {
        let timestamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        let directory = std::env::temp_dir().join(format!(
            "goshawk-accounts-{}-{timestamp}",
            std::process::id()
        ));
        std::fs::create_dir_all(&directory).expect("create directory");
        let demo_path = directory.join("demo.sqlite3");
        crate::db::initialize(&demo_path).expect("initialize demo");
        let demo = Arc::new(DemoProvider::new(demo_path));
        let first = config("account-1", "first@example.org");
        let legacy = serde_json::json!({ "account": first, "active": true });
        std::fs::write(
            directory.join("accounts.json"),
            serde_json::to_vec(&legacy).expect("serialize"),
        )
        .expect("write legacy settings");

        let accounts = Accounts::load(&directory, demo.clone()).expect("load legacy");
        assert_eq!(accounts.settings().expect("settings").accounts.len(), 1);
        accounts
            .add(config("account-2", "second@example.org"))
            .expect("add second");
        assert!(accounts
            .add(config("account-3", "FIRST@example.org"))
            .is_err());
        accounts
            .select(true, Some("account-1"))
            .expect("select first");
        assert!(accounts.select(false, None).is_err());

        let reopened = Accounts::load(&directory, demo).expect("reopen");
        let settings = reopened.settings().expect("settings");
        assert!(settings.active);
        assert_eq!(settings.accounts.len(), 2);
        assert_eq!(settings.account.expect("selected").id, "account-1");
        reopened
            .select(true, Some("account-2"))
            .expect("select second");
        assert_eq!(
            reopened.imap().expect("active provider").config.id,
            "account-2"
        );
        assert!(reopened.select(true, Some("missing")).is_err());
        drop(reopened);
        drop(accounts);
        std::fs::remove_dir_all(directory).expect("remove test directory");
    }
}
