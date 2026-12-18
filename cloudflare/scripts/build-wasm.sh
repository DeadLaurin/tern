#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
CLOUDFLARE_DIR="$(cd "${SCRIPT_DIR}/.." && pwd)"
REPO_ROOT="$(cd "${CLOUDFLARE_DIR}/.." && pwd)"

TARGET="wasm32-unknown-unknown"
WASM_INPUT="${REPO_ROOT}/target/${TARGET}/release/tern_wasm.wasm"
OUT_DIR="${CLOUDFLARE_DIR}/public/pkg"
WASM_OUT="${OUT_DIR}/tern_wasm_bg.wasm"

if ! command -v cargo >/dev/null 2>&1; then
  echo "error: 'cargo' not found in PATH. Install Rust from https://rustup.rs" >&2
  exit 1
fi

if ! command -v wasm-bindgen >/dev/null 2>&1; then
  echo "error: 'wasm-bindgen' not found in PATH. Install with: cargo install wasm-bindgen-cli" >&2
  exit 1
fi

echo "==> Building tern-wasm (${TARGET}, release)..."
(
  cd "${REPO_ROOT}"
  cargo build -p tern-wasm --target "${TARGET}" --release
)

if [[ ! -f "${WASM_INPUT}" ]]; then
  echo "error: expected WASM artifact at ${WASM_INPUT}" >&2
  exit 1
fi

echo "==> Generating JS/TS bindings into ${OUT_DIR}..."
mkdir -p "${OUT_DIR}"
wasm-bindgen \
  --target web \
  --out-dir "${OUT_DIR}" \
  "${WASM_INPUT}"

if command -v wasm-opt >/dev/null 2>&1; then
  echo "==> Optimizing WASM binary with wasm-opt -Oz..."
  wasm-opt -Oz -o "${WASM_OUT}" "${WASM_OUT}"
else
  echo "==> Skipping wasm-opt (install binaryen for smaller .wasm bundles)"
fi

if [[ -f "${WASM_OUT}" ]]; then
  BYTES="$(wc -c < "${WASM_OUT}" | tr -d '[:space:]')"
  KIB="$(awk -v b="${BYTES}" 'BEGIN { printf "%.1f", b / 1024 }')"
  echo "==> Built ${WASM_OUT} (${KIB} KiB)"
fi
