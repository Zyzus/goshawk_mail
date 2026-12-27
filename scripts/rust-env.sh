#!/usr/bin/env bash
# Wybierz dostępny toolchain bez narzucania katalogów tymczasowych.
configure_rust_environment() {
  local cargo_home candidate
  cargo_home="${CARGO_HOME:-$HOME/.cargo}"

  if [[ -x "$cargo_home/bin/cargo" && -x "$cargo_home/bin/rustc" ]]; then
    export PATH="$cargo_home/bin:$PATH"
  elif ! command -v cargo >/dev/null 2>&1 || ! command -v rustc >/dev/null 2>&1; then
    for candidate in "$HOME/.cargo/bin" /tmp/poczta-cargo/bin; do
      if [[ -x "$candidate/cargo" && -x "$candidate/rustc" ]]; then
        export PATH="$candidate:$PATH"
        export CARGO_HOME="${candidate%/bin}"
        break
      fi
    done
  fi

  if [[ -z "${RUSTUP_HOME:-}" && "${CARGO_HOME:-}" == /tmp/poczta-cargo \
    && -d /tmp/poczta-rustup ]]; then
    export RUSTUP_HOME=/tmp/poczta-rustup
  fi

  if ! command -v cargo >/dev/null 2>&1 || ! command -v rustc >/dev/null 2>&1; then
    printf '%s\n' 'Brak cargo lub rustc. Zainstaluj rustup i ustaw stable.' >&2
    return 127
  fi

  cargo --version >/dev/null && rustc --version >/dev/null
}
