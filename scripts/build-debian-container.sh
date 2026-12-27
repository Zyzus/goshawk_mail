#!/usr/bin/env bash
# Buduje pakiet na Debianie bez instalowania zależności na hoście.
set -euo pipefail

root="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)"
engine="${GOSHAWK_CONTAINER_ENGINE:-}"

if [[ -z "$engine" ]]; then
  for candidate in podman docker; do
    if command -v "$candidate" >/dev/null 2>&1; then
      engine="$candidate"
      break
    fi
  done
fi

if [[ "$engine" != podman && "$engine" != docker ]]; then
  echo "Zainstaluj Podman lub Docker i uruchom skrypt ponownie." >&2
  exit 1
fi

image="goshawk-debian-build:trixie-$$"
container=""
cleanup_debian_build() {
  if [[ -n "$container" ]]; then
    "$engine" rm "$container" >/dev/null 2>&1 || true
  fi
  "$engine" image rm "$image" >/dev/null 2>&1 || true
}
trap cleanup_debian_build EXIT

mkdir -p "$root/dist/debian"
"$engine" build --file "$root/packaging/debian/Dockerfile" \
  --target export --tag "$image" "$root"
container="$("$engine" create "$image")"
"$engine" cp "$container:/out/." "$root/dist/debian/"
echo "Pakiet zapisano w $root/dist/debian"
