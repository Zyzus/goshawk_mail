#!/usr/bin/env bash
set -euo pipefail

root="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)"

usage() {
  cat <<'HELP'
Użycie: ./scripts/package.sh [auto|arch|debian|debian-container|rpm]
  auto              wykrywa rodzinę systemu (domyślnie)
  arch              pakiet pacman w dist/arch/
  debian            pakiet APT budowany na Debianie/Ubuntu w dist/debian/
  debian-container  Debian 13 w Podmanie lub Dockerze, wynik w dist/debian/
  rpm               pakiet RPM w dist/rpm/
  --detect          wypisuje wykryty format

Skrypt nie instaluje pakietów.
HELP
}

detect_target() {
  local os_file="${GOSHAWK_OS_RELEASE:-/etc/os-release}"
  local ID="" ID_LIKE="" family
  if [[ ! -r "$os_file" ]]; then
    return 1
  fi
  source "$os_file"
  for family in $ID $ID_LIKE; do
    case "$family" in
      arch|cachyos) echo arch; return ;;
      debian|ubuntu) echo debian; return ;;
      fedora|rhel|centos|suse|opensuse*|sles|rocky|almalinux)
        echo rpm
        return
        ;;
    esac
  done
  return 1
}

if (( $# > 1 )); then
  usage >&2
  exit 2
fi

target="${1:-auto}"
case "$target" in
  -h|--help) usage; exit 0 ;;
  --detect)
    detect_target || { echo "Nieznana dystrybucja." >&2; exit 1; }
    exit 0
    ;;
  auto)
    if ! target="$(detect_target)"; then
      echo "Nieznana dystrybucja. Wybierz format, np. debian-container." >&2
      exit 1
    fi
    ;;
esac

printf 'Wybrany format pakietu: %s\n' "$target"
case "$target" in
  arch)
    "$root/scripts/build-arch-package.sh"
    ;;
  debian)
    if [[ "$(detect_target || true)" != debian ]]; then
      echo "Buduj pakiet APT na Debianie/Ubuntu lub wybierz debian-container." >&2
      exit 1
    fi
    for tool in dpkg-deb dpkg-shlibdeps file; do
      if ! command -v "$tool" >/dev/null 2>&1; then
        printf 'Brak wymaganego narzędzia: %s\n' "$tool" >&2
        exit 1
      fi
    done
    "$root/scripts/build.sh"
    GOSHAWK_REQUIRE_DEB_SHLIBDEPS=1 "$root/packaging/debian/build-deb.sh"
    ;;
  debian-container)
    "$root/scripts/build-debian-container.sh"
    ;;
  rpm)
    "$root/scripts/build-rpm-package.sh"
    ;;
  *)
    usage >&2
    exit 2
    ;;
esac
