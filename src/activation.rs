use serde::{Deserialize, Serialize};
use std::io::{Read, Write};
use std::net::Shutdown;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::process::Command;
use std::sync::Mutex;
use std::time::Duration;

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OpenMessage {
    pub account_id: String,
    pub thread_id: String,
}

static PENDING: Mutex<Option<OpenMessage>> = Mutex::new(None);

fn valid(message: &OpenMessage) -> bool {
    !message.account_id.is_empty()
        && message.account_id.len() <= 100
        && message
            .account_id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
        && message.thread_id.starts_with("imap-")
        && message.thread_id.len() <= 200
        && message
            .thread_id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
}

pub fn directory() -> Option<PathBuf> {
    std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".local/share")))
        .map(|path| path.join("io.github.zyzus.goshawk"))
}

pub fn take() -> Option<OpenMessage> {
    PENDING.lock().ok()?.take()
}

pub fn queue(message: OpenMessage) {
    if valid(&message) {
        if let Ok(mut pending) = PENDING.lock() {
            *pending = Some(message);
        }
    }
}

pub fn deliver(message: &OpenMessage) -> bool {
    if !valid(message) {
        return false;
    }
    let Some(directory) = directory() else {
        return false;
    };
    let Ok(mut stream) = UnixStream::connect(directory.join("activate.sock")) else {
        return false;
    };
    let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
    let Ok(bytes) = serde_json::to_vec(message) else {
        return false;
    };
    if stream.write_all(&bytes).is_err() || stream.shutdown(Shutdown::Write).is_err() {
        return false;
    }
    let mut reply = [0; 2];
    stream.read_exact(&mut reply).is_ok() && reply == *b"ok"
}

pub fn listen(directory: PathBuf, on_message: impl Fn() + Send + 'static) -> Result<(), String> {
    let path = directory.join("activate.sock");
    // Blokada magazynu gwarantuje, że stary serwer okna już nie działa.
    if path.exists() {
        std::fs::remove_file(&path).map_err(|error| error.to_string())?;
    }
    let listener = UnixListener::bind(&path).map_err(|error| error.to_string())?;
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))
        .map_err(|error| error.to_string())?;
    std::thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
            let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
            let mut bytes = Vec::new();
            if (&stream).take(1024).read_to_end(&mut bytes).is_err() {
                continue;
            }
            if let Ok(message) = serde_json::from_slice::<OpenMessage>(&bytes) {
                if valid(&message) {
                    queue(message);
                    on_message();
                    let _ = stream.write_all(b"ok");
                }
            }
        }
    });
    Ok(())
}

pub fn launch(message: &OpenMessage) {
    if !valid(message) {
        return;
    }
    if deliver(message) {
        return;
    }
    let Ok(current) = std::env::current_exe() else {
        return;
    };
    let executable = current.with_file_name("goshawk");
    let from_service = std::env::var_os("GOSHAWK_SYSTEMD_SERVICE").is_some();
    let mut command = desktop_command(executable, from_service);
    match command
        .arg("--open-message")
        .arg(&message.account_id)
        .arg(&message.thread_id)
        .spawn()
    {
        Ok(mut child) => {
            std::thread::spawn(move || {
                let _ = child.wait();
            });
        }
        Err(error) => eprintln!("Nie udało się otworzyć wiadomości: {error}"),
    }
}

fn desktop_command(executable: PathBuf, from_service: bool) -> Command {
    if from_service {
        // Zatrzymanie usługi poczty nie może zakończyć otwartego okna.
        let mut command = Command::new("systemd-run");
        command.args(["--user", "--scope", "--quiet", "--"]);
        command.arg(executable);
        command.env_remove("GOSHAWK_SYSTEMD_SERVICE");
        command
    } else {
        Command::new(executable)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsStr;

    #[test]
    fn service_launch_uses_a_separate_scope() {
        let command = desktop_command(PathBuf::from("/opt/goshawk"), true);
        assert_eq!(command.get_program(), OsStr::new("systemd-run"));
        let arguments: Vec<_> = command.get_args().collect();
        assert_eq!(
            arguments,
            ["--user", "--scope", "--quiet", "--", "/opt/goshawk"].map(OsStr::new)
        );
    }

    #[test]
    fn desktop_launch_runs_the_application_directly() {
        let command = desktop_command(PathBuf::from("/opt/goshawk"), false);
        assert_eq!(command.get_program(), OsStr::new("/opt/goshawk"));
    }

    #[test]
    fn rejects_invalid_notification_targets() {
        let mut message = OpenMessage {
            account_id: "account-1".into(),
            thread_id: "imap-inbox-42-7".into(),
        };
        assert!(valid(&message));
        message.thread_id = "../other".into();
        assert!(!valid(&message));
    }
}
