#!/usr/bin/env bash
set -euo pipefail

CALLER_DIR="$(pwd -P)"
SCRIPT_DIR="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd -P)"
WORKING_DIR="$(cd -- "${SCRIPT_DIR}/.." && pwd -P)"
cd "${WORKING_DIR}"

die() {
  echo "🧨 Error: $*" >&2
  exit 1
}

MODE="${1:-release}"
case "${MODE}" in
  release)
    TRUNK_ARGS=(build --release)
    ;;
  debug)
    TRUNK_ARGS=(build)
    ;;
  *)
    die "Unsupported build mode '${MODE}'. Use 'release' or 'debug'."
    ;;
esac

"${SCRIPT_DIR}/build_docs.sh"

TRUNK_BIN="${TRUNK:-trunk}"
if [[ "${TRUNK_BIN}" == */* ]]; then
  if [[ "${TRUNK_BIN}" != /* ]]; then
    TRUNK_BIN="${CALLER_DIR}/${TRUNK_BIN}"
  fi
  if [ ! -f "${TRUNK_BIN}" ] || [ ! -x "${TRUNK_BIN}" ]; then
    die "'${TRUNK_BIN}' is required and must be executable. Install it with 'make trunk'."
  fi
  TRUNK_BIN="$(cd -- "$(dirname -- "${TRUNK_BIN}")" && pwd -P)/$(basename -- "${TRUNK_BIN}")"
else
  TRUNK_BIN="$(command -v "${TRUNK_BIN}" 2>/dev/null || true)"
  if [ -z "${TRUNK_BIN}" ]; then
    die "'${TRUNK:-trunk}' is required. Install it with 'make trunk'."
  fi
  if [[ "${TRUNK_BIN}" == */* && "${TRUNK_BIN}" != /* ]]; then
    TRUNK_BIN="$(cd -- "$(dirname -- "${TRUNK_BIN}")" && pwd -P)/$(basename -- "${TRUNK_BIN}")"
  fi
fi

cd "${WORKING_DIR}/frontend"
rm -rf dist
env -u NO_COLOR RUSTFLAGS="--remap-path-prefix $HOME=~" "${TRUNK_BIN}" "${TRUNK_ARGS[@]}"

if [ ! -d build/docs ]; then
  die "Documentation output directory 'frontend/build/docs' does not exist."
fi

if [ -z "$(find build/docs -mindepth 1 -maxdepth 1 -print -quit)" ]; then
  die "Documentation output directory 'frontend/build/docs' is empty."
fi

mkdir -p dist/static
rm -rf dist/static/docs
cp -R build/docs dist/static/docs

echo "✅ Web assets built into frontend/dist with docs at frontend/dist/static/docs"
