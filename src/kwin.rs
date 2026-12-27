//! Tymczasowa integracja minimalizacji z KWin na Waylandzie.

use crate::tray;
use gtk::gio;
use gtk::glib::variant::ToVariant;
use std::cell::RefCell;
use std::path::{Path, PathBuf};
use tauri::WebviewWindow;

const PLUGIN: &str = "goshawk-window-monitor";
const OBJECT: &str = "/io/github/zyzus/goshawk/WindowMonitor";
const INTERFACE: &str = "io.github.zyzus.goshawk.WindowMonitor";
const XML: &str = r#"
<node>
  <interface name="io.github.zyzus.goshawk.WindowMonitor">
    <method name="Minimized"/>
  </interface>
</node>
"#;

thread_local! {
    static MONITOR: RefCell<Option<Monitor>> = const { RefCell::new(None) };
}

struct Monitor {
    connection: gio::DBusConnection,
    registration: gio::RegistrationId,
    script: PathBuf,
}

fn kwin_call(
    connection: &gio::DBusConnection,
    method: &str,
    arguments: Option<&gtk::glib::Variant>,
) -> Result<gtk::glib::Variant, String> {
    connection
        .call_sync(
            Some("org.kde.KWin"),
            "/Scripting",
            "org.kde.kwin.Scripting",
            method,
            arguments,
            None,
            gio::DBusCallFlags::NO_AUTO_START,
            2000,
            None::<&gio::Cancellable>,
        )
        .map_err(|error| error.to_string())
}

fn script_contents(bus_name: &str) -> String {
    let bus = serde_json::to_string(bus_name).expect("nazwa D-Bus");
    let object = serde_json::to_string(OBJECT).expect("ścieżka D-Bus");
    let interface = serde_json::to_string(INTERFACE).expect("interfejs D-Bus");
    let pid = std::process::id();
    format!(
        r#"
(function () {{
    function watch(window) {{
        if (window.pid !== {pid} || !window.normalWindow) return;
        window.minimizedChanged.connect(function () {{
            if (window.minimized) {{
                callDBus({bus}, {object}, {interface}, "Minimized");
            }}
        }});
    }}
    workspace.windowList().forEach(watch);
    workspace.windowAdded.connect(watch);
}})();
"#
    )
}

pub fn install(window: WebviewWindow, directory: &Path) -> Result<(), String> {
    let gtk_window = window.gtk_window().map_err(|error| error.to_string())?;
    use gtk::prelude::*;
    if !gtk_window.display().type_().name().contains("Wayland") {
        return Ok(());
    }
    let desktop = std::env::var("XDG_CURRENT_DESKTOP").unwrap_or_default();
    if !desktop.to_ascii_lowercase().contains("kde") {
        return Ok(());
    }
    let connection = gio::bus_get_sync(gio::BusType::Session, None::<&gio::Cancellable>)
        .map_err(|error| error.to_string())?;
    let owner = connection
        .call_sync(
            Some("org.freedesktop.DBus"),
            "/org/freedesktop/DBus",
            "org.freedesktop.DBus",
            "GetNameOwner",
            Some(&("org.kde.KWin",).to_variant()),
            None,
            gio::DBusCallFlags::NONE,
            2000,
            None::<&gio::Cancellable>,
        )
        .map_err(|error| error.to_string())?
        .get::<(String,)>()
        .ok_or("Brak właściciela KWin.")?
        .0;
    let bus_name = connection.unique_name().ok_or("Brak nazwy D-Bus.")?;
    let interface = gio::DBusNodeInfo::for_xml(XML)
        .map_err(|error| error.to_string())?
        .lookup_interface(INTERFACE)
        .ok_or("Brak interfejsu D-Bus.")?;
    let registration = connection
        .register_object(OBJECT, &interface)
        .method_call(move |_, sender, _, _, method, _, invocation| {
            if sender == Some(owner.as_str()) && method == "Minimized" {
                let window = window.clone();
                gtk::glib::idle_add_local_once(move || {
                    tray::hide_to_tray(&window);
                });
            }
            invocation.return_value(None);
        })
        .build()
        .map_err(|error| error.to_string())?;

    let script = directory.join("kwin-window-monitor.js");
    let result = (|| {
        // Nazwa jest zarezerwowana wyłącznie dla tej integracji.
        let _ = kwin_call(&connection, "unloadScript", Some(&(PLUGIN,).to_variant()));
        std::fs::write(&script, script_contents(&bus_name)).map_err(|error| error.to_string())?;
        let loaded = kwin_call(
            &connection,
            "loadScript",
            Some(&(script.to_string_lossy().as_ref(), PLUGIN).to_variant()),
        )?
        .get::<(i32,)>()
        .ok_or("KWin nie zwrócił identyfikatora skryptu.")?
        .0;
        if loaded < 0 {
            return Err("KWin nie załadował skryptu.".into());
        }
        kwin_call(&connection, "start", None)?;
        Ok(())
    })();
    if let Err(error) = result {
        let _ = connection.unregister_object(registration);
        let _ = kwin_call(&connection, "unloadScript", Some(&(PLUGIN,).to_variant()));
        let _ = std::fs::remove_file(script);
        return Err(error);
    }
    MONITOR.with(|monitor| {
        *monitor.borrow_mut() = Some(Monitor {
            connection,
            registration,
            script,
        });
    });
    Ok(())
}

pub fn uninstall() {
    MONITOR.with(|monitor| {
        if let Some(monitor) = monitor.borrow_mut().take() {
            let _ = kwin_call(
                &monitor.connection,
                "unloadScript",
                Some(&(PLUGIN,).to_variant()),
            );
            let _ = monitor.connection.unregister_object(monitor.registration);
            let _ = std::fs::remove_file(monitor.script);
        }
    });
}
