#!/usr/bin/env bash
# Assemble a .deb from an already built release binary, without root and
# without touching the running system. Output: dist/debian/*.deb
#
#   ./scripts/build.sh                       # or cargo build --release --locked
#   ./packaging/debian/build-deb.sh          # BINARY=... to override the input
#
# The package is staged in packaging/debian/build/ (git-ignored). Runtime
# dependencies come from dpkg-shlibdeps when it is available (Debian/Ubuntu
# host with dpkg-dev); otherwise a conservative list for Debian 13 / Ubuntu
# 24.04 is used.
set -euo pipefail

root="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/../.." && pwd)"
pkg=goshawk-mail
bin=goshawk
appid=io.github.zyzus.goshawk
version="${VERSION:-$(sed -n 's/^version = "\(.*\)"/\1/p' "$root/Cargo.toml" | head -n1)}"
revision="${REVISION:-1}"
binary="${BINARY:-$root/target/release/$bin}"
if [[ -n "${ARCH:-}" ]]; then
  arch="$ARCH"
elif command -v dpkg >/dev/null 2>&1; then
  arch="$(dpkg --print-architecture)"
else
  case "$(uname -m)" in
    x86_64) arch=amd64 ;;
    aarch64) arch=arm64 ;;
    *) echo "Nieobsługiwana architektura hosta: $(uname -m)" >&2; exit 1 ;;
  esac
fi
out="${GOSHAWK_DEB_OUTPUT_DIR:-$root/dist/debian}"
mkdir -p "$out"
stage="$root/packaging/debian/build/${pkg}_${version}-${revision}_${arch}"

[[ -x "$binary" ]] || { echo "Brak binarium: $binary (najpierw zbuduj release)" >&2; exit 1; }
[[ -n "$version" ]] || { echo "Nie odczytano wersji z Cargo.toml" >&2; exit 1; }
if [[ ! "$version" =~ ^[0-9][A-Za-z0-9.+:~-]*$ ]]; then
  echo "Nieprawidłowa wersja Debian: $version" >&2
  exit 1
fi
if [[ ! "$revision" =~ ^[0-9][A-Za-z0-9.+~-]*$ ]]; then
  echo "Nieprawidłowa rewizja Debian: $revision" >&2
  exit 1
fi
if [[ ! "$arch" =~ ^(amd64|arm64)$ ]]; then
  echo "Nieobsługiwana architektura Debian: $arch" >&2
  exit 1
fi
if command -v file >/dev/null 2>&1; then
  machine="$(file -b "$binary")"
elif command -v readelf >/dev/null 2>&1; then
  machine="$(readelf -h "$binary" | sed -n 's/^[[:space:]]*Machine:[[:space:]]*//p')"
else
  echo "Wymagane file lub readelf do sprawdzenia architektury binarium" >&2
  exit 1
fi
case "$arch:$machine" in
  amd64:*x86-64*|amd64:*x86_64*|amd64:*X86-64*|arm64:*AArch64*|arm64:*aarch64*) ;;
  *) echo "Binarium nie pasuje do architektury $arch: $machine" >&2; exit 1 ;;
esac

rm -rf "$stage"
install -d "$stage/DEBIAN"
install -Dm755 "$binary" "$stage/usr/bin/$bin"
background_binary="${BACKGROUND_BINARY:-$(dirname "$binary")/goshawk-background}"
[[ -x "$background_binary" ]] || { echo "Brak procesu tła: $background_binary" >&2; exit 1; }
install -Dm755 "$background_binary" "$stage/usr/bin/goshawk-background"
install -Dm644 "$root/packaging/$appid.desktop" "$stage/usr/share/applications/$appid.desktop"
install -Dm644 "$root/icons/$bin.png" "$stage/usr/share/icons/hicolor/256x256/apps/$bin.png"
install -Dm644 "$root/icons/$bin.svg" "$stage/usr/share/icons/hicolor/scalable/apps/$bin.svg"
install -Dm644 "$root/packaging/debian/copyright" "$stage/usr/share/doc/$pkg/copyright"
install -Dm644 "$root/LICENSE-MIT" "$root/LICENSE-APACHE" -t "$stage/usr/share/doc/$pkg/"
strip --strip-unneeded "$stage/usr/bin/$bin" 2>/dev/null || true
strip --strip-unneeded "$stage/usr/bin/goshawk-background" 2>/dev/null || true

fallback_packages=(
  "libc6"
  "libgcc-s1"
  "libstdc++6"
  "libgtk-3-0t64 | libgtk-3-0"
  "libwebkit2gtk-4.1-0"
  "libjavascriptcoregtk-4.1-0"
  "libsoup-3.0-0"
  "libglib2.0-0t64 | libglib2.0-0"
  "libcairo2"
  "libpoppler-glib8t64 | libpoppler-glib8"
  "libpango-1.0-0"
  "libgdk-pixbuf-2.0-0"
  "libdbus-1-3"
  "libsecret-1-0"
  "libssl3t64 | libssl3"
  "hicolor-icon-theme"
  "curl"
  "xdg-utils"
)
printf -v fallback_depends '%s, ' "${fallback_packages[@]}"
fallback_depends="${fallback_depends%, }"
depends="$fallback_depends"
if command -v dpkg-shlibdeps >/dev/null; then
  tmp="$(mktemp -d)"
  mkdir -p "$tmp/debian"
  printf 'Source: %s\n\nPackage: %s\nArchitecture: any\n' "$pkg" "$pkg" > "$tmp/debian/control"
  if detected="$(cd "$tmp" && dpkg-shlibdeps -O -e"$stage/usr/bin/$bin" -e"$stage/usr/bin/goshawk-background" 2>/dev/null)"; then
    depends="${detected#shlibs:Depends=}, hicolor-icon-theme, curl, xdg-utils"
  else
    if [[ "${GOSHAWK_REQUIRE_DEB_SHLIBDEPS:-0}" == 1 ]]; then
      rm -rf "$tmp"
      echo "Nie udało się wykryć zależności pakietu przez dpkg-shlibdeps." >&2
      exit 1
    fi
    printf '%s%s\n' \
      "Uwaga: dpkg-shlibdeps nie wykrył zależności (biblioteki spoza dpkg?) — " \
      "użyto listy domyślnej." >&2
  fi
  rm -rf "$tmp"
elif [[ "${GOSHAWK_REQUIRE_DEB_SHLIBDEPS:-0}" == 1 ]]; then
  echo "Brak dpkg-shlibdeps wymaganego do budowania pakietu." >&2
  exit 1
fi

size="$(du -sk --exclude=DEBIAN "$stage" | cut -f1)"
sed_escape() { printf '%s' "$1" | sed -e 's/[\\&|]/\\&/g'; }
sed -e "s|@VERSION@|$(sed_escape "${version}-${revision}")|" -e "s|@ARCH@|$(sed_escape "$arch")|" \
    -e "s|@DEPENDS@|$(sed_escape "$depends")|" -e "s|@SIZE@|${size}|" \
    "$root/packaging/debian/control.in" > "$stage/DEBIAN/control"

package_file="$out/${pkg}_${version}-${revision}_${arch}.deb"
rm -f "$package_file"
if command -v dpkg-deb >/dev/null 2>&1; then
  dpkg-deb --root-owner-group --build "$stage" "$package_file" >/dev/null
else
  for tool in ar tar gzip; do
    if ! command -v "$tool" >/dev/null 2>&1; then
      echo "Brak narzędzia $tool do rootless składania .deb" >&2
      exit 1
    fi
  done
  tmp="$(mktemp -d "$out/.deb-build.XXXXXXXX")"
  trap 'rm -rf "$tmp"' EXIT
  printf '2.0\n' > "$tmp/debian-binary"
  tar --sort=name --mtime="@${SOURCE_DATE_EPOCH:-0}" --owner=0 --group=0 --numeric-owner \
      -C "$stage/DEBIAN" -cf - control | gzip -n > "$tmp/control.tar.gz"
  tar --sort=name --mtime="@${SOURCE_DATE_EPOCH:-0}" --owner=0 --group=0 --numeric-owner \
      -C "$stage" -cf - usr | gzip -n > "$tmp/data.tar.gz"
  (cd "$tmp" && ar rcD "$package_file" debian-binary control.tar.gz data.tar.gz)
fi
echo "$package_file"
