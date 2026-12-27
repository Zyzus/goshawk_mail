# Goshawk

Natywny klient poczty i kalendarza dla Linuksa, napisany w Rust i Tauri 2.
Obsługuje konta IMAP/SMTP, integrację Google oraz lokalny cache SQLite.
Interfejs korzysta z WebKitGTK 4.1.

## Wymagania

- Rust i Cargo w wersji co najmniej 1.92
- biblioteki GTK 3, WebKitGTK 4.1, Poppler GLib, Cairo, OpenSSL i D-Bus
- działający systemowy pęk kluczy do przechowywania danych dostępowych

## Budowanie

Na CachyOS lub Arch Linux zainstaluj zależności

```bash
sudo pacman -S --needed base-devel rust gtk3 webkit2gtk-4.1 \
  poppler-glib cairo openssl libsecret dbus pkgconf
```

Na Debianie 13 lub Ubuntu zainstaluj biblioteki deweloperskie i narzędzia

```bash
sudo apt update
sudo apt install build-essential pkg-config libgtk-3-dev \
  libwebkit2gtk-4.1-dev libpoppler-glib-dev libcairo2-dev \
  libssl-dev libsecret-1-dev libdbus-1-dev libayatana-appindicator3-dev
```

Upewnij się, że `rustc --version` i `cargo --version` pokazują wymaganą
wersję. Następnie w katalogu projektu uruchom

```bash
./scripts/build.sh
./target/release/goshawk
```

## Pakiety systemowe

```bash
./scripts/package.sh
```

Skrypt wykrywa rodzinę dystrybucji i zapisuje pakiet w `dist/arch/`,
`dist/debian/` lub `dist/rpm/`. Buduj pakiet na docelowej dystrybucji.
Dla Debiana 13 można użyć Podmana lub Dockera

```bash
./scripts/package.sh debian-container
```

Budowanie nie instaluje pakietu. Na Archu zainstaluj utworzony plik przez
`sudo pacman -U`, a na Debianie przez `sudo apt install`, podając jego ścieżkę.

## Konta

Dane kont i tokeny są przechowywane lokalnie. Integracja Google wymaga
skonfigurowanego klienta OAuth typu aplikacja desktopowa. Wydawca powinien
skonfigurować własnego klienta Google OAuth przed dystrybucją wydania.

## Licencja

Goshawk jest dostępny na licencji MIT lub Apache-2.0. Pełne teksty znajdują się
w plikach [LICENSE-MIT](LICENSE-MIT) i [LICENSE-APACHE](LICENSE-APACHE).
Biblioteka IMAP w `vendor/imap/` zawiera własne informacje licencyjne.
