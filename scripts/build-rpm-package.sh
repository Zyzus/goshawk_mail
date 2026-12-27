#!/usr/bin/env bash
set -euo pipefail

root="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)"

if ! command -v rpmbuild >/dev/null 2>&1; then
  echo "Brak rpmbuild. Zainstaluj narzędzia rpm-build dla swojej dystrybucji." >&2
  exit 1
fi

version="$(sed -n 's/^version = "\(.*\)"/\1/p' "$root/Cargo.toml" | head -n1)"
if [[ ! "$version" =~ ^[0-9]+([.][0-9]+)*$ ]]; then
  echo "Wersja Cargo wymaga mapowania na wersję RPM: $version" >&2
  exit 1
fi

"$root/scripts/build.sh"

# rpmbuild używa ścieżek roboczych bez spacji.
work_dir="$(mktemp -d /tmp/goshawk-rpm.XXXXXXXX)"
trap 'rm -rf -- "$work_dir"' EXIT
mkdir -p "$work_dir"/{BUILD,BUILDROOT,RPMS,SOURCES,SPECS,SRPMS}
export GOSHAWK_PACKAGE_ROOT="$root"
rpmbuild -bb \
  --define "_topdir $work_dir" \
  --define "goshawk_version $version" \
  "$root/packaging/rpm/goshawk-mail.spec"

output="$root/dist/rpm"
mkdir -p "$output"
mapfile -t packages < <(find "$work_dir/RPMS" -type f -name 'goshawk-mail-*.rpm')
if (( ${#packages[@]} == 0 )); then
  echo "rpmbuild nie utworzył pakietu Goshawk." >&2
  exit 1
fi
cp -- "${packages[@]}" "$output/"
echo "Pakiet zapisano w $output"
