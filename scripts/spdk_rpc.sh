#!/usr/bin/env bash

set -euo pipefail

if [[ -z "$(command -v toml)" ]]; then
    cargo install toml
fi

GITROOT="$(git rev-parse --show-toplevel)"
SPDK_SYS_MANIFEST="$(cargo metadata --format-version 1 | jq -r '.packages[] | select(.name=="spdk-sys") | .manifest_path')"
SPDK_SYS_CONFIG="$(dirname "${SPDK_SYS_MANIFEST}")/config.toml"
SPDK_VERSION="$(toml get --raw "${SPDK_SYS_CONFIG}" spdk.version)"
SPDK_RPC="${SPDK_SRC_DIR:-"/usr/local/src/spdk-${SPDK_VERSION}"}/scripts/rpc.py"
SCRIPTS_DIR="${GITROOT}/scripts"

PYTHONPATH="${PYTHONPATH:-}:${SCRIPTS_DIR}" "${SPDK_RPC}" "${@}"
