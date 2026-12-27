//! Ustawienia i komunikacja z procesem poczty działającym bez okna.

use serde::{Deserialize, Serialize};
use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

#[derive(Clone, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct BackgroundPreferences {
    pub keep_running: bool,
    pub save_memory: bool,
    pub autostart: bool,
}

impl Default for BackgroundPreferences {
    fn default() -> Self {
        Self {
            keep_running: true,
            save_memory: true,
            autostart: false,
        }
    }
}

pub fn load_preferences(directory: &Path) -> Result<BackgroundPreferences, String> {
    let path = directory.join("background.json");
    match std::fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes).map_err(|error| error.to_string()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            Ok(BackgroundPreferences::default())
        }
        Err(error) => Err(error.to_string()),
    }
}

pub fn background_binary() -> Result<PathBuf, String> {
    let executable = std::env::current_exe().map_err(|error| error.to_string())?;
    let binary = executable.with_file_name("goshawk-background");
    if !binary.is_file() {
        return Err("Brak programu goshawk-background obok Goshawk.".into());
    }
    Ok(binary)
}

fn systemctl(arguments: &[&str]) -> Result<(), String> {
    let output = Command::new("systemctl")
        .arg("--user")
        .args(arguments)
        .output()
        .map_err(|error| error.to_string())?;
    if output.status.success() {
        Ok(())
    } else {
        Err(String::from_utf8_lossy(&output.stderr).trim().to_owned())
    }
}

fn systemd_argument(path: &Path) -> String {
    path.to_string_lossy()
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('$', "$$")
        .replace('%', "%%")
}

fn configure_autostart(enabled: bool, data_directory: &Path) -> Result<(), String> {
    let config = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".config")))
        .ok_or("Brak katalogu konfiguracji użytkownika.")?;
    let directory = config.join("systemd/user");
    let unit = directory.join("goshawk-background.service");
    if enabled {
        let binary = background_binary()?;
        let executable = systemd_argument(&binary);
        let data = systemd_argument(data_directory);
        std::fs::create_dir_all(&directory).map_err(|error| error.to_string())?;
        let contents = format!(
            "[Unit]\nDescription=Goshawk background mail\n\n[Service]\nType=simple\nEnvironment=GOSHAWK_SYSTEMD_SERVICE=1\nExecStart=\"{executable}\" --data-dir \"{data}\"\nRestart=on-failure\nRestartSec=10\n\n[Install]\nWantedBy=default.target\n"
        );
        std::fs::write(&unit, contents).map_err(|error| error.to_string())?;
        systemctl(&["daemon-reload"])?;
        systemctl(&["enable", "goshawk-background.service"])?;
    } else if unit.exists() {
        systemctl(&["disable", "goshawk-background.service"])?;
        std::fs::remove_file(unit).map_err(|error| error.to_string())?;
        systemctl(&["daemon-reload"])?;
    }
    Ok(())
}

pub fn save_preferences(
    directory: &Path,
    preferences: &BackgroundPreferences,
) -> Result<(), String> {
    let previous = load_preferences(directory)?;
    if previous.autostart != preferences.autostart {
        configure_autostart(preferences.autostart, directory)?;
    }
    let bytes = serde_json::to_vec_pretty(preferences).map_err(|error| error.to_string())?;
    let temporary = directory.join("background.json.tmp");
    std::fs::write(&temporary, bytes).map_err(|error| error.to_string())?;
    std::fs::rename(temporary, directory.join("background.json")).map_err(|error| error.to_string())
}

pub fn request(directory: &Path, command: &str) -> bool {
    let Ok(mut stream) = UnixStream::connect(directory.join("background.sock")) else {
        return false;
    };
    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
    if stream.write_all(command.as_bytes()).is_err() {
        return false;
    }
    let mut reply = [0; 2];
    stream.read_exact(&mut reply).is_ok() && reply == *b"ok"
}

pub fn initialize_desktop(directory: &Path) -> Result<(), String> {
    let stopping = request(directory, "stop");
    let deadline = std::time::Instant::now() + Duration::from_secs(180);
    loop {
        match crate::storage::initialize(directory) {
            Ok(()) => return Ok(()),
            Err(error)
                if stopping
                    && error.contains("używany przez inną instancję")
                    && std::time::Instant::now() < deadline =>
            {
                std::thread::sleep(Duration::from_millis(200));
            }
            Err(error) => return Err(error),
        }
    }
}

pub fn spawn_background(directory: &Path) -> Result<std::process::Child, String> {
    Command::new(background_binary()?)
        .arg("--handoff")
        .arg(directory)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map_err(|error| error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preferences_default_and_persist_without_autostart() {
        let directory = std::env::temp_dir().join(format!(
            "goshawk-background-prefs-{}-{}",
            std::process::id(),
            chrono::Local::now()
                .timestamp_nanos_opt()
                .unwrap_or_default()
        ));
        std::fs::create_dir_all(&directory).unwrap();
        let mut preferences = load_preferences(&directory).unwrap();
        assert!(preferences.keep_running);
        assert!(preferences.save_memory);
        assert!(!preferences.autostart);
        preferences.save_memory = false;
        save_preferences(&directory, &preferences).unwrap();
        assert!(!load_preferences(&directory).unwrap().save_memory);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn systemd_paths_escape_special_characters() {
        assert_eq!(systemd_argument(Path::new("/a%/$b")), "/a%%/$$b");
    }
}
