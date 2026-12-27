#!/usr/bin/env bash
set -euo pipefail

project_root="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)"
source "$project_root/scripts/rust-env.sh"
configure_rust_environment

if [[ "$EUID" -eq 0 ]]; then
  echo "Uruchom makepkg jako zwykły użytkownik." >&2
  exit 1
fi

if ! command -v makepkg >/dev/null 2>&1; then
  echo "Brak makepkg. Ten skrypt wymaga Arch Linux lub CachyOS." >&2
  exit 1
fi

package_dir="$project_root/dist/arch"
mkdir -p "$package_dir"

export GOSHAWK_LOCAL_SOURCE="$project_root"
export PKGDEST="$package_dir"
cd "$project_root/packaging/arch"

# Pakiet zawiera bieżące źródła, również zmiany bez commita.
makepkg --force

printf '\nPakiet zapisano w %s\n' "$package_dir"
printf 'Instalacja ręczna wymaga polecenia sudo pacman -U <plik-pakietu>.\n'
