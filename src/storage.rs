use rusqlite::Connection;
use sha2::{Digest, Sha256};
use std::fs::{self, File, OpenOptions};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::Duration;

const SQLITE_HEADER: &[u8; 16] = b"SQLite format 3\0";
static DATABASE_KEY: OnceLock<String> = OnceLock::new();
static STORAGE_LOCK: OnceLock<File> = OnceLock::new();

fn random_key() -> Result<String, String> {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).map_err(|error| error.to_string())?;
    Ok(bytes.iter().map(|byte| format!("{byte:02x}")).collect())
}

fn database_files(directory: &Path) -> Result<Vec<PathBuf>, String> {
    let mut files = Vec::new();
    for entry in fs::read_dir(directory).map_err(|error| error.to_string())? {
        let entry = entry.map_err(|error| error.to_string())?;
        let name = entry.file_name().to_string_lossy().into_owned();
        let known = matches!(
            name.as_str(),
            "mail-cache.sqlite3"
                | "compose.sqlite3"
                | "contacts.sqlite3"
                | "google-services.sqlite3"
                | "demo.sqlite3"
        ) || (name.starts_with("mail-account-") && name.ends_with(".sqlite3"));
        if known
            && entry
                .file_type()
                .map_err(|error| error.to_string())?
                .is_file()
        {
            files.push(entry.path());
        }
    }
    Ok(files)
}

fn is_plaintext(path: &Path) -> Result<bool, String> {
    let mut header = [0u8; 16];
    let mut file = File::open(path).map_err(|error| error.to_string())?;
    match file.read_exact(&mut header) {
        Ok(()) => Ok(&header == SQLITE_HEADER),
        Err(error) if error.kind() == std::io::ErrorKind::UnexpectedEof => Ok(false),
        Err(error) => Err(error.to_string()),
    }
}

pub fn initialize(directory: &Path) -> Result<(), String> {
    initialize_with_wait(directory, false)
}

pub fn initialize_with_wait(directory: &Path, wait: bool) -> Result<(), String> {
    let mut options = OpenOptions::new();
    options.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let lock = options
        .open(directory.join(".goshawk-storage.lock"))
        .map_err(|error| error.to_string())?;
    if wait {
        lock.lock().map_err(|error| error.to_string())?;
    } else {
        lock.try_lock()
            .map_err(|_| "Magazyn jest używany przez inną instancję Goshawk.".to_string())?;
    }
    STORAGE_LOCK
        .set(lock)
        .map_err(|_| "Magazyn już zablokowany.".to_string())?;
    let files = database_files(directory)?;
    let canonical = directory
        .canonicalize()
        .map_err(|error| error.to_string())?;
    let digest = Sha256::digest(canonical.as_os_str().as_encoded_bytes());
    let key_id: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
    let entry = keyring::Entry::new("goshawk-database", &key_id)
        .map_err(|error| format!("Pęk kluczy: {error}"))?;
    let key = match entry.get_password() {
        Ok(key) => key,
        Err(keyring::Error::NoEntry) => {
            for path in &files {
                if fs::metadata(path).map_err(|error| error.to_string())?.len() > 0
                    && !is_plaintext(path)?
                {
                    return Err(
                        "Brak klucza do istniejącej bazy. Przywróć wpis Goshawk w pęku kluczy."
                            .into(),
                    );
                }
            }
            let key = random_key()?;
            entry
                .set_password(&key)
                .map_err(|error| format!("Pęk kluczy: {error}"))?;
            key
        }
        Err(error) => {
            return Err(format!(
                "Nie można otworzyć systemowego pęku kluczy. Sprawdź, czy działa \
                 usługa Secret Service i czy istnieje odblokowany domyślny pęk. \
                 Szczegóły: {error}"
            ));
        }
    };
    validate_key(&key)?;
    for path in files {
        if is_plaintext(&path)? {
            migrate(&path, &key)?;
        } else if fs::metadata(&path)
            .map_err(|error| error.to_string())?
            .len()
            > 0
        {
            open_with_key(&path, &key)?;
        }
    }
    DATABASE_KEY
        .set(key)
        .map_err(|_| "Magazyn już zainicjalizowany.".into())
}

fn validate_key(key: &str) -> Result<(), String> {
    if key.len() != 64 || !key.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err("Niepoprawny klucz bazy w pęku kluczy.".into());
    }
    Ok(())
}

fn open_with_key(path: &Path, key: &str) -> Result<Connection, String> {
    validate_key(key)?;
    let connection = Connection::open(path).map_err(|error| error.to_string())?;
    let pragma = format!("PRAGMA key = \"x'{key}'\";");
    connection
        .execute_batch(&pragma)
        .map_err(|error| error.to_string())?;
    let version: String = connection
        .query_row("PRAGMA cipher_version", [], |row| row.get(0))
        .map_err(|_| "Brak obsługi SQLCipher.".to_string())?;
    if version.is_empty() {
        return Err("Brak obsługi SQLCipher.".into());
    }
    connection
        .execute_batch("PRAGMA temp_store = MEMORY;")
        .map_err(|error| error.to_string())?;
    connection
        .query_row("SELECT count(*) FROM sqlite_master", [], |row| {
            row.get::<_, i64>(0)
        })
        .map_err(|_| {
            "Nie można odszyfrować bazy. Sprawdź pęk kluczy i kopię zapasową.".to_string()
        })?;
    Ok(connection)
}

pub fn open(path: impl AsRef<Path>) -> Result<Connection, String> {
    #[cfg(test)]
    let key = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    #[cfg(not(test))]
    let key = DATABASE_KEY
        .get()
        .ok_or("Magazyn szyfrowany nie został otwarty.")?;
    open_with_key(path.as_ref(), key)
}

fn migrate(path: &Path, key: &str) -> Result<(), String> {
    validate_key(key)?;
    let temporary = path.with_extension(format!("encrypted-{}.tmp", random_key()?));
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    drop(
        options
            .open(&temporary)
            .map_err(|error| error.to_string())?,
    );
    let result = (|| {
        let connection = Connection::open(path).map_err(|error| error.to_string())?;
        connection
            .busy_timeout(Duration::from_secs(5))
            .map_err(|error| error.to_string())?;
        connection
            .execute_batch("PRAGMA temp_store = MEMORY; PRAGMA locking_mode = EXCLUSIVE;")
            .map_err(|error| error.to_string())?;
        let (busy, _, _): (i64, i64, i64) = connection
            .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?))
            })
            .map_err(|error| error.to_string())?;
        if busy != 0 {
            return Err("Zamknij inne uruchomione instancje Goshawk przed migracją.".into());
        }
        let mode: String = connection
            .query_row("PRAGMA journal_mode = DELETE", [], |row| row.get(0))
            .map_err(|error| error.to_string())?;
        if !mode.eq_ignore_ascii_case("delete") {
            return Err("Nie można zablokować bazy do migracji.".into());
        }
        let version: i64 = connection
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .map_err(|error| error.to_string())?;
        let target = temporary.to_str().ok_or("Niepoprawna ścieżka bazy.")?;
        let raw_key = format!("x'{key}'");
        connection
            .execute("ATTACH DATABASE ?1 AS encrypted KEY ?2", (target, raw_key))
            .map_err(|error| error.to_string())?;
        connection
            .execute_batch("BEGIN EXCLUSIVE; SELECT sqlcipher_export('encrypted');")
            .map_err(|error| error.to_string())?;
        connection
            .execute_batch(&format!(
                "PRAGMA encrypted.user_version = {version}; COMMIT; DETACH DATABASE encrypted;"
            ))
            .map_err(|error| error.to_string())?;
        let encrypted = open_with_key(&temporary, key)?;
        let check: String = encrypted
            .query_row("PRAGMA integrity_check", [], |row| row.get(0))
            .map_err(|error| error.to_string())?;
        if check != "ok" {
            return Err("Weryfikacja zaszyfrowanej bazy nie powiodła się.".into());
        }
        drop(encrypted);
        File::open(&temporary)
            .and_then(|file| file.sync_all())
            .map_err(|error| error.to_string())?;
        fs::rename(&temporary, path).map_err(|error| error.to_string())?;
        drop(connection);
        if let Some(parent) = path.parent() {
            File::open(parent)
                .and_then(|file| file.sync_all())
                .map_err(|error| error.to_string())?;
        }
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    const TEST_KEY: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    const WRONG_KEY: &str = "abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789";

    #[test]
    fn encrypted_database_rejects_wrong_key() {
        let path = std::env::temp_dir().join(format!(
            "goshawk-encrypted-{}.sqlite3",
            random_key().unwrap()
        ));
        let connection = open_with_key(&path, TEST_KEY).unwrap();
        connection
            .execute_batch(
                "CREATE TABLE mail(body TEXT); INSERT INTO mail VALUES ('private message');",
            )
            .unwrap();
        drop(connection);
        assert!(!is_plaintext(&path).unwrap());
        assert!(open_with_key(&path, WRONG_KEY).is_err());
        let connection = open_with_key(&path, TEST_KEY).unwrap();
        let body: String = connection
            .query_row("SELECT body FROM mail", [], |row| row.get(0))
            .unwrap();
        assert_eq!(body, "private message");
        drop(connection);
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn migrates_plaintext_with_fts_and_schema_version() {
        let path =
            std::env::temp_dir().join(format!("goshawk-migrate-{}.sqlite3", random_key().unwrap()));
        let connection = Connection::open(&path).unwrap();
        connection
            .execute_batch(
                "PRAGMA journal_mode=WAL;
             CREATE TABLE mail(body TEXT);
             CREATE VIRTUAL TABLE search USING fts5(body);
             INSERT INTO mail VALUES ('private message');
             INSERT INTO search VALUES ('private message');
             PRAGMA user_version=7;",
            )
            .unwrap();
        drop(connection);
        assert!(is_plaintext(&path).unwrap());
        migrate(&path, TEST_KEY).unwrap();
        assert!(!is_plaintext(&path).unwrap());
        let connection = open_with_key(&path, TEST_KEY).unwrap();
        let version: i64 = connection
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .unwrap();
        let count: i64 = connection
            .query_row(
                "SELECT count(*) FROM search WHERE search MATCH 'private'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(version, 7);
        assert_eq!(count, 1);
        drop(connection);
        fs::remove_file(path).unwrap();
    }
}
