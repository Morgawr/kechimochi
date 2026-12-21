#!/usr/bin/env bash
#
# Run the Linux desktop Tauri + WebdriverIO e2e suite inside Docker from macOS
# (or Linux), backed by the Firebase Auth + Firestore emulators.
#
# Usage:
#   ./scripts/e2e-desktop-docker.sh [extra wdio args...]
#
# Examples:
#   ./scripts/e2e-desktop-docker.sh --spec e2e/specs/shared/content-lifecycle.spec.ts
#   ./scripts/e2e-desktop-docker.sh --spec e2e/specs/desktop/cloud-sync.spec.ts
#   E2E_SKIP_BUILD=1 ./scripts/e2e-desktop-docker.sh --spec e2e/specs/desktop/cloud-sync.spec.ts
#
# Environment overrides:
#   E2E_DOCKER_IMAGE    Image tag (default: kechimochi-e2e-desktop:latest)
#   E2E_REBUILD_IMAGE=1 Force rebuilding the Docker image
#   E2E_SKIP_BUILD=1    Skip `npm run e2e:build` if the debug binary is already built
#   E2E_MAX_INSTANCES   WDIO worker concurrency (default: 2)

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"
DOCKERFILE="$SCRIPT_DIR/e2e-desktop.Dockerfile"

IMAGE_NAME="${E2E_DOCKER_IMAGE:-kechimochi-e2e-desktop:latest}"
VOL_CARGO_TARGET="kechimochi-e2e-cargo-target"
VOL_NODE_MODULES="kechimochi-e2e-node-modules"
VOL_CARGO_REGISTRY="kechimochi-e2e-cargo-registry"
VOL_CARGO_GIT="kechimochi-e2e-cargo-git"
VOL_FIREBASE_CACHE="kechimochi-e2e-firebase-cache"

if ! command -v docker >/dev/null 2>&1; then
  echo "Error: docker is not installed or not on PATH." >&2
  exit 1
fi

if ! docker info >/dev/null 2>&1; then
  echo "Error: Docker daemon is not running. Start Docker Desktop and try again." >&2
  exit 1
fi

if [[ "${E2E_REBUILD_IMAGE:-0}" == "1" ]] || ! docker image inspect "$IMAGE_NAME" >/dev/null 2>&1; then
  echo "[e2e-docker] Building image $IMAGE_NAME..."
  docker build -f "$DOCKERFILE" -t "$IMAGE_NAME" "$SCRIPT_DIR"
fi

# Pass all extra args through to `npx wdio run e2e/wdio/wdio.desktop.conf.ts`.
exec docker run --rm \
  --init \
  --shm-size=2g \
  -v "$REPO_ROOT:/workspace" \
  -v "$VOL_CARGO_TARGET:/workspace/src-tauri/target" \
  -v "$VOL_NODE_MODULES:/workspace/node_modules" \
  -v "$VOL_CARGO_REGISTRY:/usr/local/cargo/registry" \
  -v "$VOL_CARGO_GIT:/usr/local/cargo/git" \
  -v "$VOL_FIREBASE_CACHE:/root/.cache/firebase" \
  -e "E2E_ISOLATE_DISPLAY=1" \
  -e "E2E_MAX_INSTANCES=${E2E_MAX_INSTANCES:-2}" \
  -e "E2E_SKIP_BUILD=${E2E_SKIP_BUILD:-0}" \
  -e "KECHIMOCHI_FIREBASE_PROJECT_ID=demo-kechimochi" \
  -e "KECHIMOCHI_FIREBASE_API_KEY=demo-api-key" \
  -e "WEBKIT_DISABLE_DMABUF_RENDERER=1" \
  -e "CARGO_TERM_COLOR=always" \
  "$IMAGE_NAME" \
  bash -c '
    set -euo pipefail
    cd /workspace

    # Install Linux node_modules into the named volume when missing or when
    # package-lock.json changed (mirrors CI: --ignore-scripts + rebuild better-sqlite3).
    lock_hash="$(sha256sum package-lock.json | awk "{print \$1}")"
    stamp_file="/workspace/node_modules/.e2e-lock-hash"
    if [[ ! -f "$stamp_file" ]] || [[ "$(cat "$stamp_file")" != "$lock_hash" ]] || [[ ! -x /workspace/node_modules/.bin/wdio ]]; then
      echo "[e2e-docker] Installing Linux node_modules into container volume..."
      npm ci --ignore-scripts
      npm rebuild better-sqlite3
      echo "$lock_hash" > "$stamp_file"
    fi

    if [[ "${E2E_SKIP_BUILD:-0}" != "1" ]] || [[ ! -x /workspace/src-tauri/target/debug/kechimochi ]]; then
      echo "[e2e-docker] Building desktop e2e debug binary..."
      npm run e2e:build
    else
      echo "[e2e-docker] Skipping e2e:build (E2E_SKIP_BUILD=1 and binary present)."
    fi

    echo "[e2e-docker] Seeding e2e databases..."
    npm run e2e:seed

    wdio_cmd="npx wdio run e2e/wdio/wdio.desktop.conf.ts"
    for arg in "$@"; do
      wdio_cmd+=" $(printf "%q" "$arg")"
    done

    echo "[e2e-docker] Running: firebase emulators:exec --project demo-kechimochi --only auth,firestore \"$wdio_cmd\""
    exec firebase emulators:exec --project demo-kechimochi --only auth,firestore "$wdio_cmd"
  ' -- "$@"
