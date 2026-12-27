#!/usr/bin/env bash
set -euo pipefail
project_root="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)"
source "$project_root/scripts/rust-env.sh"
configure_rust_environment
cd "$project_root"
export CARGO_TARGET_DIR="$project_root/target"
if [[ -z "${GOSHAWK_BUILD_STAMP:-}" && -z "${SOURCE_DATE_EPOCH:-}" ]]; then
  GOSHAWK_BUILD_STAMP="$(date -u +%Y%m%d.%H%M%S)"
  export GOSHAWK_BUILD_STAMP
fi
# --locked: never rewrite Cargo.lock implicitly (PKGBUILD uses --frozen too).
cargo build --release --locked --features custom-protocol
