use rusqlite::{params, Connection};
use serde::Serialize;
use std::io::Read;
use std::path::{Path, PathBuf};

const MAX_BYTES: u64 = 20 * 1024 * 1024;
const MAX_FILES: usize = 20;

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FileInfo {
    pub id: String,
    pub filename: String,
    pub mime_type: String,
    pub size_bytes: u64,
}

pub struct OutgoingFile {
    pub info: FileInfo,
    pub bytes: Vec<u8>,
}

pub struct ComposeStore {
    path: PathBuf,
}

impl ComposeStore {
    pub fn new(path: PathBuf) -> Result<Self, String> {
        let connection = crate::storage::open(&path)?;
        connection
            .execute_batch(
                "CREATE TABLE IF NOT EXISTS compose_files (
                id TEXT PRIMARY KEY,
                filename TEXT NOT NULL,
                mime_type TEXT NOT NULL,
                data BLOB NOT NULL,
                draft_id TEXT
            );
            CREATE TABLE IF NOT EXISTS draft_copies (
                draft_id TEXT PRIMARY KEY,
                recipients TEXT NOT NULL
            );
            DELETE FROM compose_files WHERE draft_id IS NULL;",
            )
            .map_err(|error| error.to_string())?;
        Ok(Self { path })
    }

    fn connect(&self) -> Result<Connection, String> {
        crate::storage::open(&self.path)
    }

    pub fn save_copies(&self, draft_id: &str, recipients: &str) -> Result<(), String> {
        self.connect()?
            .execute(
                "INSERT OR REPLACE INTO draft_copies (draft_id, recipients) VALUES (?1, ?2)",
                params![draft_id, recipients],
            )
            .map_err(|error| error.to_string())?;
        Ok(())
    }

    pub fn copies(&self, draft_id: &str) -> Result<String, String> {
        use rusqlite::OptionalExtension;
        self.connect()?
            .query_row(
                "SELECT recipients FROM draft_copies WHERE draft_id=?1",
                [draft_id],
                |row| row.get(0),
            )
            .optional()
            .map(|value| value.unwrap_or_default())
            .map_err(|error| error.to_string())
    }

    pub fn remove_copies(&self, draft_id: &str) -> Result<(), String> {
        self.connect()?
            .execute("DELETE FROM draft_copies WHERE draft_id=?1", [draft_id])
            .map_err(|error| error.to_string())?;
        Ok(())
    }

    pub fn stage(&self, paths: &[PathBuf]) -> Result<Vec<FileInfo>, String> {
        if paths.len() > MAX_FILES {
            return Err("Można dodać maksymalnie 20 plików.".into());
        }
        let mut files = Vec::new();
        let mut total = 0_u64;
        for path in paths {
            let metadata = std::fs::metadata(path).map_err(|error| error.to_string())?;
            if !metadata.is_file() {
                return Err("Wybierz plik zamiast katalogu.".into());
            }
            total = total.saturating_add(metadata.len());
            if total > MAX_BYTES {
                return Err("Załączniki przekraczają limit 20 MiB.".into());
            }
            let filename = path
                .file_name()
                .and_then(|name| name.to_str())
                .ok_or("Niepoprawna nazwa pliku.")?
                .chars()
                .filter(|character| !character.is_control())
                .collect::<String>();
            let mut bytes = Vec::new();
            std::fs::File::open(path)
                .map_err(|error| error.to_string())?
                .take(MAX_BYTES + 1)
                .read_to_end(&mut bytes)
                .map_err(|error| error.to_string())?;
            if bytes.len() as u64 != metadata.len() {
                return Err("Plik zmienił się podczas odczytu. Wybierz go ponownie.".into());
            }
            files.push((filename, mime_type(path).to_owned(), bytes));
        }
        let mut connection = self.connect()?;
        let transaction = connection
            .transaction()
            .map_err(|error| error.to_string())?;
        let mut result = Vec::new();
        for (filename, mime_type, bytes) in files {
            let id: String = transaction
                .query_row(
                    "INSERT INTO compose_files (id,filename,mime_type,data)
                 VALUES (lower(hex(randomblob(16))),?1,?2,?3) RETURNING id",
                    params![filename, mime_type, bytes],
                    |row| row.get(0),
                )
                .map_err(|error| error.to_string())?;
            result.push(FileInfo {
                id,
                filename,
                mime_type,
                size_bytes: bytes.len() as u64,
            });
        }
        transaction.commit().map_err(|error| error.to_string())?;
        Ok(result)
    }

    pub fn files(&self, ids: &[String]) -> Result<Vec<OutgoingFile>, String> {
        if ids.len() > MAX_FILES {
            return Err("Można dodać maksymalnie 20 plików.".into());
        }
        let connection = self.connect()?;
        let mut result = Vec::new();
        let mut total = 0_u64;
        let mut seen = std::collections::HashSet::new();
        for id in ids {
            if !seen.insert(id) {
                return Err("Powtórzony załącznik.".into());
            }
            let file = connection
                .query_row(
                    "SELECT filename,mime_type,data FROM compose_files WHERE id=?1",
                    [id],
                    |row| {
                        let bytes: Vec<u8> = row.get(2)?;
                        Ok(OutgoingFile {
                            info: FileInfo {
                                id: id.clone(),
                                filename: row.get(0)?,
                                mime_type: row.get(1)?,
                                size_bytes: bytes.len() as u64,
                            },
                            bytes,
                        })
                    },
                )
                .map_err(|error| format!("Nie znaleziono załącznika: {error}"))?;
            total = total.saturating_add(file.info.size_bytes);
            if total > MAX_BYTES {
                return Err("Załączniki przekraczają limit 20 MiB.".into());
            }
            result.push(file);
        }
        Ok(result)
    }

    pub fn bind(&self, draft_id: &str, ids: &[String]) -> Result<(), String> {
        self.files(ids)?;
        let mut connection = self.connect()?;
        let transaction = connection
            .transaction()
            .map_err(|error| error.to_string())?;
        let previous = {
            let mut statement = transaction
                .prepare("SELECT id FROM compose_files WHERE draft_id=?1")
                .map_err(|error| error.to_string())?;
            let rows = statement
                .query_map([draft_id], |row| row.get::<_, String>(0))
                .map_err(|error| error.to_string())?;
            rows.collect::<Result<Vec<_>, _>>()
                .map_err(|error| error.to_string())?
        };
        for id in ids {
            let changed = transaction.execute(
                "UPDATE compose_files SET draft_id=?1 WHERE id=?2 AND (draft_id IS NULL OR draft_id=?1)",
                params![draft_id, id],
            ).map_err(|error| error.to_string())?;
            if changed == 0 {
                return Err("Załącznik należy do innego szkicu.".into());
            }
        }
        for id in previous.iter().filter(|id| !ids.contains(id)) {
            transaction
                .execute("DELETE FROM compose_files WHERE id=?1", [id])
                .map_err(|error| error.to_string())?;
        }
        transaction.commit().map_err(|error| error.to_string())
    }

    pub fn for_draft(&self, draft_id: &str) -> Result<Vec<FileInfo>, String> {
        let connection = self.connect()?;
        let mut statement = connection.prepare(
            "SELECT id,filename,mime_type,length(data) FROM compose_files WHERE draft_id=?1 ORDER BY rowid"
        ).map_err(|error| error.to_string())?;
        let rows = statement
            .query_map([draft_id], |row| {
                Ok(FileInfo {
                    id: row.get(0)?,
                    filename: row.get(1)?,
                    mime_type: row.get(2)?,
                    size_bytes: row.get::<_, i64>(3)?.max(0) as u64,
                })
            })
            .map_err(|error| error.to_string())?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(|error| error.to_string())
    }

    pub fn discard_unbound(&self, ids: &[String]) -> Result<(), String> {
        let connection = self.connect()?;
        for id in ids {
            connection
                .execute(
                    "DELETE FROM compose_files WHERE id=?1 AND draft_id IS NULL",
                    [id],
                )
                .map_err(|error| error.to_string())?;
        }
        Ok(())
    }
}

fn mime_type(path: &Path) -> &'static str {
    match path
        .extension()
        .and_then(|extension| extension.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase()
        .as_str()
    {
        "pdf" => "application/pdf",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "txt" => "text/plain",
        "csv" => "text/csv",
        "ics" => "text/calendar",
        "zip" => "application/zip",
        "docx" => "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        "xlsx" => "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
        _ => "application/octet-stream",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn staged_files_survive_restart_with_draft() {
        let directory = std::env::temp_dir().join(format!(
            "goshawk-compose-{}",
            chrono::Local::now()
                .timestamp_nanos_opt()
                .unwrap_or_default()
        ));
        std::fs::create_dir_all(&directory).unwrap();
        let source = directory.join("report.pdf");
        std::fs::write(&source, b"PDF data").unwrap();
        let database = directory.join("compose.sqlite3");
        let store = ComposeStore::new(database.clone()).unwrap();
        let files = store.stage(&[source]).unwrap();
        let ids = vec![files[0].id.clone()];
        store.bind("draft-1", &ids).unwrap();
        drop(store);

        let reopened = ComposeStore::new(database).unwrap();
        assert_eq!(
            reopened.for_draft("draft-1").unwrap()[0].filename,
            "report.pdf"
        );
        assert_eq!(reopened.files(&ids).unwrap()[0].bytes, b"PDF data");
        reopened.bind("draft-1", &[]).unwrap();
        assert!(reopened.files(&ids).is_err());
        std::fs::remove_dir_all(directory).unwrap();
    }
}
