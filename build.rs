fn main() {
    configure_build_identifier();

    pkg_config::Config::new()
        .atleast_version("0.82")
        .probe("poppler-glib")
        .expect("Zainstaluj bibliotekę poppler-glib");
    pkg_config::Config::new()
        .probe("cairo")
        .expect("Zainstaluj bibliotekę cairo");
    tauri_build::build()
}

fn configure_build_identifier() {
    use chrono::{DateTime, Utc};

    println!("cargo:rerun-if-changed=src");
    println!("cargo:rerun-if-changed=ui");
    println!("cargo:rerun-if-env-changed=GOSHAWK_BUILD_STAMP");
    println!("cargo:rerun-if-env-changed=SOURCE_DATE_EPOCH");

    let timestamp = std::env::var("SOURCE_DATE_EPOCH")
        .ok()
        .and_then(|value| value.parse::<i64>().ok())
        .and_then(|seconds| DateTime::<Utc>::from_timestamp(seconds, 0))
        .unwrap_or_else(Utc::now);
    let default_stamp = timestamp.format("%Y%m%d.%H%M%S").to_string();
    let stamp = std::env::var("GOSHAWK_BUILD_STAMP")
        .ok()
        .filter(|value| {
            !value.is_empty()
                && value
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'.' || byte == b'-')
        })
        .unwrap_or(default_stamp);
    let version = std::env::var("CARGO_PKG_VERSION").expect("Brak wersji pakietu");
    println!("cargo:rustc-env=GOSHAWK_BUILD_ID={version}+{stamp}");
}
