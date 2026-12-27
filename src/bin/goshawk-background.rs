#![allow(dead_code)]

#[cfg(target_os = "linux")]
#[path = "../accounts.rs"]
mod accounts;
#[cfg(target_os = "linux")]
#[path = "../activation.rs"]
mod activation;
#[cfg(target_os = "linux")]
#[path = "../compose.rs"]
mod compose;
#[cfg(target_os = "linux")]
#[path = "../contacts.rs"]
mod contacts;
#[cfg(target_os = "linux")]
#[path = "../db.rs"]
mod db;
#[cfg(target_os = "linux")]
#[path = "../gmail_labels.rs"]
mod gmail_labels;
#[cfg(target_os = "linux")]
#[path = "../google_oauth.rs"]
mod google_oauth;
#[cfg(target_os = "linux")]
#[path = "../google_services.rs"]
mod google_services;
#[cfg(target_os = "linux")]
#[path = "../mail_rules.rs"]
mod mail_rules;
#[cfg(target_os = "linux")]
#[path = "../mail_tools.rs"]
mod mail_tools;
#[cfg(target_os = "linux")]
#[path = "../offline.rs"]
mod offline;
#[cfg(target_os = "linux")]
#[path = "../providers/mod.rs"]
mod providers;
#[cfg(target_os = "linux")]
#[path = "../recipients.rs"]
mod recipients;
#[cfg(target_os = "linux")]
#[path = "../scheduled.rs"]
mod scheduled;
#[cfg(target_os = "linux")]
#[path = "../storage.rs"]
mod storage;
#[cfg(target_os = "linux")]
#[path = "../sync.rs"]
mod sync;

#[cfg(target_os = "linux")]
mod service {
    use crate::{
        accounts::Accounts,
        providers::DemoProvider,
        sync::{SyncEvents, SyncService},
    };
    use ksni::TrayMethods;
    use std::io::{Read, Write};
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::UnixListener;
    use std::path::PathBuf;
    use std::process::{Command, Stdio};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    use std::time::Duration;

    struct Tray {
        stop: Arc<AtomicBool>,
        opening: Arc<AtomicBool>,
        desktop: PathBuf,
        data_directory: PathBuf,
    }

    impl Tray {
        fn open(&self) {
            if self.opening.swap(true, Ordering::AcqRel) {
                return;
            }
            // Okno uruchomione przez usługę musi pozostać poza jej grupą procesów.
            let mut command = if std::env::var_os("GOSHAWK_SYSTEMD_SERVICE").is_some() {
                let mut command = Command::new("systemd-run");
                command.args(["--user", "--scope", "--quiet", "--"]);
                command.arg(&self.desktop);
                command
            } else {
                Command::new(&self.desktop)
            };
            if let Some(parent) = self.data_directory.parent() {
                command.env("XDG_DATA_HOME", parent);
            }
            match command
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
            {
                Ok(mut child) => {
                    let opening = self.opening.clone();
                    std::thread::spawn(move || {
                        let _ = child.wait();
                        opening.store(false, Ordering::Release);
                    });
                }
                Err(_) => self.opening.store(false, Ordering::Release),
            }
        }
    }

    impl ksni::Tray for Tray {
        fn id(&self) -> String {
            "goshawk-background".into()
        }

        fn title(&self) -> String {
            "Goshawk".into()
        }

        fn icon_name(&self) -> String {
            "goshawk".into()
        }

        fn icon_pixmap(&self) -> Vec<ksni::Icon> {
            let decoder = png::Decoder::new(std::io::Cursor::new(include_bytes!(
                "../../icons/goshawk.png"
            )));
            let Ok(mut reader) = decoder.read_info() else {
                return Vec::new();
            };
            let mut buffer = vec![0; reader.output_buffer_size().unwrap_or_default()];
            let Ok(info) = reader.next_frame(&mut buffer) else {
                return Vec::new();
            };
            let pixels = &buffer[..info.buffer_size()];
            if info.color_type != png::ColorType::Rgba || info.bit_depth != png::BitDepth::Eight {
                return Vec::new();
            }
            let data = pixels
                .as_chunks::<4>()
                .0
                .iter()
                .flat_map(|pixel| [pixel[3], pixel[0], pixel[1], pixel[2]])
                .collect();
            vec![ksni::Icon {
                width: info.width as i32,
                height: info.height as i32,
                data,
            }]
        }

        fn activate(&mut self, _: i32, _: i32) {
            self.open();
        }

        fn watcher_offline(&self, _: ksni::OfflineReason) -> bool {
            // Gdy zasobnik znika, przywracamy dostęp do okna aplikacji.
            self.open();
            false
        }

        fn menu(&self) -> Vec<ksni::MenuItem<Self>> {
            vec![
                ksni::MenuItem::Standard(ksni::menu::StandardItem {
                    label: "Otwórz Goshawk".into(),
                    activate: Box::new(|tray: &mut Self| tray.open()),
                    ..Default::default()
                }),
                ksni::MenuItem::Standard(ksni::menu::StandardItem {
                    label: "Zakończ".into(),
                    activate: Box::new(|tray: &mut Self| tray.stop.store(true, Ordering::Release)),
                    ..Default::default()
                }),
            ]
        }
    }

    pub fn run() -> Result<(), String> {
        let mut args = std::env::args_os().skip(1);
        let mode = args.next();
        let handoff = mode.as_deref() == Some(std::ffi::OsStr::new("--handoff"));
        let explicit_directory =
            handoff || mode.as_deref() == Some(std::ffi::OsStr::new("--data-dir"));
        let directory = if explicit_directory {
            PathBuf::from(args.next().ok_or("Brak katalogu danych.")?)
        } else {
            std::env::var_os("XDG_DATA_HOME")
                .map(PathBuf::from)
                .or_else(|| {
                    std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".local/share"))
                })
                .ok_or("Brak katalogu danych.")?
                .join("io.github.zyzus.goshawk")
        };
        if !directory.is_absolute()
            || directory.file_name() != Some(std::ffi::OsStr::new("io.github.zyzus.goshawk"))
        {
            return Err("Niepoprawny katalog danych Goshawk.".into());
        }
        std::fs::create_dir_all(&directory).map_err(|error| error.to_string())?;
        std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o700))
            .map_err(|error| error.to_string())?;
        let lock = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(directory.join("background.lock"))
            .map_err(|error| error.to_string())?;
        if lock.try_lock().is_err() {
            return Ok(());
        }
        let stop = Arc::new(AtomicBool::new(false));
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .max_blocking_threads(4)
            .enable_all()
            .build()
            .map_err(|error| error.to_string())?;
        let desktop = std::env::current_exe()
            .map_err(|error| error.to_string())?
            .with_file_name("goshawk");
        let tray = Tray {
            stop: stop.clone(),
            opening: Arc::new(AtomicBool::new(false)),
            desktop,
            data_directory: directory.clone(),
        };
        let _tray = runtime
            .block_on(tray.spawn())
            .map_err(|error| error.to_string())?;
        let socket = directory.join("background.sock");
        let _ = std::fs::remove_file(&socket);
        let listener = UnixListener::bind(&socket).map_err(|error| error.to_string())?;
        std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o600))
            .map_err(|error| error.to_string())?;
        listener
            .set_nonblocking(true)
            .map_err(|error| error.to_string())?;
        let listener_stop = stop.clone();
        std::thread::spawn(move || {
            while !listener_stop.load(Ordering::Acquire) {
                if let Ok((mut stream, _)) = listener.accept() {
                    let _ = stream.set_read_timeout(Some(Duration::from_secs(1)));
                    let mut command = [0; 8];
                    if let Ok(count) = stream.read(&mut command) {
                        match &command[..count] {
                            b"stop" => listener_stop.store(true, Ordering::Release),
                            b"ping" => {}
                            _ => continue,
                        }
                        let _ = stream.write_all(b"ok");
                    }
                } else {
                    std::thread::sleep(Duration::from_millis(50));
                }
            }
        });

        // Po przekazaniu pracy czekamy, aż okno zwolni blokadę magazynu.
        loop {
            if stop.load(Ordering::Acquire) {
                let _ = std::fs::remove_file(&socket);
                return Ok(());
            }
            match crate::storage::initialize(&directory) {
                Ok(()) => break,
                Err(error) if handoff && error.contains("używany przez inną instancję") => {
                    std::thread::sleep(Duration::from_millis(200));
                }
                Err(error) if error.contains("używany przez inną instancję") => {
                    let _ = std::fs::remove_file(&socket);
                    return Ok(());
                }
                Err(error) => {
                    let _ = std::fs::remove_file(&socket);
                    return Err(error);
                }
            }
        }
        let cache = directory.join("mail-cache.sqlite3");
        crate::db::initialize_cache(&cache)?;
        let demo = Arc::new(DemoProvider::new(cache));
        let accounts = Arc::new(Accounts::load(&directory, demo)?);
        let compose = Arc::new(crate::compose::ComposeStore::new(
            directory.join("compose.sqlite3"),
        )?);
        let scheduled = Arc::new(crate::scheduled::ScheduledService::new(
            directory.join("compose.sqlite3"),
            accounts.clone(),
            compose,
        )?);
        scheduled.clone().start(runtime.handle().clone());
        let sync = Arc::new(SyncService::load(accounts, directory.clone())?);
        let events = SyncEvents::new(runtime.handle().clone(), |_, _| {});
        sync.clone().start(events);
        while !stop.load(Ordering::Acquire) {
            std::thread::sleep(Duration::from_millis(200));
        }
        sync.stop();
        scheduled.stop();
        while sync.is_busy() || scheduled.is_busy() {
            std::thread::sleep(Duration::from_millis(100));
        }
        let _ = std::fs::remove_file(socket);
        runtime.shutdown_timeout(Duration::from_secs(5));
        drop(lock);
        Ok(())
    }
}

fn main() {
    #[cfg(target_os = "linux")]
    if let Err(error) = service::run() {
        eprintln!("Goshawk w tle: {error}");
        std::process::exit(1);
    }
}
