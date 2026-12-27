//! Integracja zasobnika i stanu okna na pulpicie Linux.

use gtk::glib::variant::ToVariant;
use gtk::prelude::*;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tauri::menu::{Menu, MenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{AppHandle, Manager, WebviewWindow};

static HIDDEN_TO_TRAY: AtomicBool = AtomicBool::new(false);
static RESTORING: AtomicBool = AtomicBool::new(false);
static HANDOFF_PENDING: AtomicBool = AtomicBool::new(false);

fn tray_host_available() -> bool {
    let Ok(connection) =
        gtk::gio::bus_get_sync(gtk::gio::BusType::Session, None::<&gtk::gio::Cancellable>)
    else {
        return false;
    };
    let result = connection.call_sync(
        Some("org.kde.StatusNotifierWatcher"),
        "/StatusNotifierWatcher",
        "org.freedesktop.DBus.Properties",
        "Get",
        Some(
            &(
                "org.kde.StatusNotifierWatcher",
                "IsStatusNotifierHostRegistered",
            )
                .to_variant(),
        ),
        None,
        gtk::gio::DBusCallFlags::NO_AUTO_START,
        500,
        None::<&gtk::gio::Cancellable>,
    );
    result
        .ok()
        .and_then(|value| value.get::<(gtk::glib::Variant,)>())
        .and_then(|(value,)| value.get::<bool>())
        .unwrap_or(false)
}

pub(crate) fn restore_window(app: &AppHandle) {
    let Some(window) = app.get_webview_window("main") else {
        return;
    };
    RESTORING.store(true, Ordering::Release);
    HIDDEN_TO_TRAY.store(false, Ordering::Release);
    if let Err(error) = window.show() {
        eprintln!("Nie udało się pokazać okna: {error}");
        RESTORING.store(false, Ordering::Release);
        return;
    }
    if let Err(error) = window.unminimize() {
        eprintln!("Nie udało się przywrócić okna: {error}");
    }
    if let Err(error) = window.set_focus() {
        eprintln!("Nie udało się ustawić fokusu okna: {error}");
    }
    // GTK może zgłosić stan zminimalizowany podczas ponownego mapowania okna.
    gtk::glib::timeout_add_once(Duration::from_millis(750), || {
        RESTORING.store(false, Ordering::Release);
    });
}

fn watch_tray_host(app: AppHandle) {
    tauri::async_runtime::spawn(async move {
        while HIDDEN_TO_TRAY.load(Ordering::Acquire) {
            tokio::time::sleep(Duration::from_secs(5)).await;
            if !HIDDEN_TO_TRAY.load(Ordering::Acquire) {
                break;
            }
            let available = tauri::async_runtime::spawn_blocking(tray_host_available)
                .await
                .unwrap_or(false);
            if !available {
                restore_window(&app);
                break;
            }
        }
    });
}

pub(crate) fn hide_to_tray(window: &WebviewWindow) -> bool {
    if HIDDEN_TO_TRAY.load(Ordering::Acquire) {
        return true;
    }
    if !tray_host_available() || window.hide().is_err() {
        return false;
    }
    HIDDEN_TO_TRAY.store(true, Ordering::Release);
    watch_tray_host(window.app_handle().clone());
    schedule_background(window.app_handle().clone());
    true
}

fn schedule_background(app: AppHandle) {
    if HANDOFF_PENDING.swap(true, Ordering::AcqRel) {
        return;
    }
    tauri::async_runtime::spawn(async move {
        let Some(state) = app.try_state::<crate::AppState>() else {
            HANDOFF_PENDING.store(false, Ordering::Release);
            return;
        };
        let preferences = crate::background::load_preferences(&state.directory).unwrap_or_default();
        if preferences.keep_running && !preferences.save_memory {
            HANDOFF_PENDING.store(false, Ordering::Release);
            return;
        }
        // Otwarte okno tworzenia wiadomości może zawierać niezapisany tekst.
        // Zachowujemy je w pamięci do czasu zamknięcia przez użytkownika.
        while HIDDEN_TO_TRAY.load(Ordering::Acquire)
            && (state.compose_active.load(Ordering::Acquire)
                || state.sync.is_busy()
                || state.scheduled.is_busy())
        {
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
        if !HIDDEN_TO_TRAY.load(Ordering::Acquire) {
            HANDOFF_PENDING.store(false, Ordering::Release);
            return;
        }
        if !preferences.keep_running {
            state.sync.stop();
            state.scheduled.stop();
            while state.sync.is_busy() || state.scheduled.is_busy() {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            app.exit(0);
            return;
        }
        let Ok(mut child) = crate::background::spawn_background(&state.directory) else {
            notify_background_unavailable();
            HANDOFF_PENDING.store(false, Ordering::Release);
            return;
        };
        let mut ready = false;
        for _ in 0..50 {
            if !HIDDEN_TO_TRAY.load(Ordering::Acquire) {
                break;
            }
            let directory = state.directory.clone();
            ready = tauri::async_runtime::spawn_blocking(move || {
                crate::background::request(&directory, "ping")
            })
            .await
            .unwrap_or(false);
            if ready || child.try_wait().ok().flatten().is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        if !ready || !HIDDEN_TO_TRAY.load(Ordering::Acquire) {
            let _ = child.kill();
            let _ = child.wait();
            if !ready && HIDDEN_TO_TRAY.load(Ordering::Acquire) {
                notify_background_unavailable();
            }
            HANDOFF_PENDING.store(false, Ordering::Release);
            return;
        }
        state.sync.stop();
        state.scheduled.stop();
        while state.sync.is_busy() || state.scheduled.is_busy() {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        app.exit(0);
    });
}

fn notify_background_unavailable() {
    let _ = notify_rust::Notification::new()
        .summary("Goshawk")
        .body("Tryb oszczędny jest niedostępny. Synchronizacja działa w ukrytym oknie.")
        .show();
}

fn install_wayland_titlebar(window: &WebviewWindow) -> Result<(), String> {
    let gtk_window = window.gtk_window().map_err(|error| error.to_string())?;
    if !gtk_window.display().type_().name().contains("Wayland") {
        return Ok(());
    }

    // Wayland nie zgłasza aplikacji minimalizacji wykonanej przez kompozytor.
    // Własny przycisk pozwala obsłużyć tę czynność bezpośrednio.
    let header = gtk::HeaderBar::new();
    header.set_title(Some("Goshawk"));
    header.set_show_close_button(true);
    header.set_decoration_layout(Some(":close"));

    if let Ok(pixbuf) = gtk::gdk_pixbuf::Pixbuf::from_read(std::io::Cursor::new(include_bytes!(
        "../icons/goshawk.png"
    ))) {
        if let Some(icon) = pixbuf.scale_simple(20, 20, gtk::gdk_pixbuf::InterpType::Bilinear) {
            header.pack_start(&gtk::Image::from_pixbuf(Some(&icon)));
        }
    }

    let minimize =
        gtk::Button::from_icon_name(Some("window-minimize-symbolic"), gtk::IconSize::Button);
    minimize.set_relief(gtk::ReliefStyle::None);
    minimize.set_tooltip_text(Some("Zminimalizuj do zasobnika"));
    if let Some(accessible) = minimize.accessible() {
        gtk::atk::prelude::AtkObjectExt::set_name(&accessible, "Zminimalizuj do zasobnika");
    }
    let minimize_window = window.clone();
    let minimize_gtk = gtk_window.clone();
    minimize.connect_clicked(move |_| {
        if !hide_to_tray(&minimize_window) {
            minimize_gtk.iconify();
        }
    });

    let maximize =
        gtk::Button::from_icon_name(Some("window-maximize-symbolic"), gtk::IconSize::Button);
    maximize.set_relief(gtk::ReliefStyle::None);
    maximize.set_tooltip_text(Some("Maksymalizuj lub przywróć okno"));
    let maximize_gtk = gtk_window.clone();
    maximize.connect_clicked(move |_| {
        if maximize_gtk.is_maximized() {
            maximize_gtk.unmaximize();
        } else {
            maximize_gtk.maximize();
        }
    });
    header.pack_end(&maximize);
    header.pack_end(&minimize);
    gtk_window.set_titlebar(Some(&header));
    header.show_all();
    Ok(())
}

fn hide_when_minimized(window: WebviewWindow) -> Result<(), String> {
    let gtk_window = window.gtk_window().map_err(|error| error.to_string())?;
    gtk_window.connect_window_state_event(move |_, event| {
        let iconified = event
            .new_window_state()
            .contains(gtk::gdk::WindowState::ICONIFIED);
        let changed = event
            .changed_mask()
            .contains(gtk::gdk::WindowState::ICONIFIED);
        if iconified && changed && !RESTORING.load(Ordering::Acquire) && tray_host_available() {
            let window = window.clone();
            gtk::glib::idle_add_local_once(move || {
                hide_to_tray(&window);
            });
        }
        gtk::glib::Propagation::Proceed
    });
    Ok(())
}

pub fn install(app: &AppHandle) -> Result<(), String> {
    let open = MenuItem::with_id(app, "tray-open", "Otwórz Goshawk", true, None::<&str>)
        .map_err(|error| error.to_string())?;
    let quit = MenuItem::with_id(app, "tray-quit", "Zakończ", true, None::<&str>)
        .map_err(|error| error.to_string())?;
    let menu = Menu::with_items(app, &[&open, &quit]).map_err(|error| error.to_string())?;
    let icon = app
        .default_window_icon()
        .cloned()
        .ok_or("Brak ikony Goshawk")?;
    TrayIconBuilder::with_id("goshawk-tray")
        .icon(icon)
        .tooltip("Goshawk")
        .menu(&menu)
        .on_menu_event(|app, event| match event.id().as_ref() {
            "tray-open" => restore_window(app),
            "tray-quit" => app.exit(0),
            _ => {}
        })
        .on_tray_icon_event(|tray, event| {
            if matches!(
                event,
                TrayIconEvent::Click {
                    button: MouseButton::Left,
                    button_state: MouseButtonState::Up,
                    ..
                }
            ) {
                restore_window(tray.app_handle());
            }
        })
        .build(app)
        .map_err(|error| error.to_string())?;
    let window = app.get_webview_window("main").ok_or("Brak głównego okna")?;
    install_wayland_titlebar(&window)?;
    hide_when_minimized(window)
}
