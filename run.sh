#!/usr/bin/env bash
# run.sh — launch Spark from the project root.
#
#   ./run.sh              rebuild if sources changed, then launch the release app
#   ./run.sh --rebuild    force a release rebuild, then launch
#   ./run.sh --no-build   launch the existing release binary without building
#   ./run.sh --dev        run in dev mode (Vite + hot reload)
#
# Extra arguments (e.g. --capture) are forwarded to the Spark binary.
set -euo pipefail

cd -- "$(dirname -- "${BASH_SOURCE[0]}")"

if [[ -n "${CARGO:-}" ]]; then :; elif command -v cargo >/dev/null 2>&1; then CARGO="$(command -v cargo)"; else CARGO="$HOME/.cargo/bin/cargo"; fi
BIN="src-tauri/target/release/spark"
MODE=run
ARGS=()

usage() {
  sed -n '2,9p' "$0" | sed 's/^# \{0,1\}//'
}

while [[ $# -gt 0 ]]; do
  case "$1" in
    --dev) MODE=dev; shift ;;
    --rebuild) MODE=rebuild; shift ;;
    --no-build) MODE=no-build; shift ;;
    -h|--help) usage; exit 0 ;;
    --) shift; ARGS+=("$@"); break ;;
    *) ARGS+=("$1"); shift ;;
  esac
done

ensure_deps() {
  if [[ ! -d node_modules || ! -f node_modules/.spark-lock-hash || "$(cat node_modules/.spark-lock-hash)" != "$(sha256sum package-lock.json)" ]]; then
    echo "spark: installing npm dependencies..."
    npm ci
    sha256sum package-lock.json > node_modules/.spark-lock-hash
  fi
}

build_release() {
  ensure_deps
  echo "spark: building frontend..."
  npm run build
  echo "spark: building release binary..."
  ( cd src-tauri && RUSTUP_TOOLCHAIN=stable "$CARGO" build --locked --release )
}

# True when the release binary is missing or older than any build input.
needs_build() {
  [[ -x "$BIN" ]] || return 0
  local newer
  newer=$(find index.html package.json package-lock.json vite.config.ts tsconfig.json \
    src src-tauri/src src-tauri/capabilities src-tauri/icons \
    src-tauri/Cargo.toml src-tauri/Cargo.lock src-tauri/build.rs src-tauri/tauri.conf.json \
    -type f -newer "$BIN" -print -quit 2>/dev/null || true)
  [[ -n "$newer" ]]
}

case "$MODE" in
  dev)
    ensure_deps
    export RUSTUP_TOOLCHAIN="${RUSTUP_TOOLCHAIN:-stable}"
    export PATH="$HOME/.cargo/bin:$PATH"
    exec ./node_modules/.bin/tauri dev "${ARGS[@]}"
    ;;
  rebuild)
    build_release
    exec "$BIN" "${ARGS[@]}"
    ;;
  no-build)
    if [[ ! -x "$BIN" ]]; then
      echo "spark: no release binary at $BIN (run ./run.sh --rebuild)" >&2
      exit 1
    fi
    exec "$BIN" "${ARGS[@]}"
    ;;
  *)
    if needs_build; then
      build_release
    fi
    exec "$BIN" "${ARGS[@]}"
    ;;
esac
