#!/usr/bin/env bash
set -euo pipefail

REPO_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
BUN_VERSION="1.3.14"
RUST_VERSION="1.100.1"
CACHE_ROOT="$HOME/.cache/open-compute/runtime-inputs"

# 1. Configure shell exports idempotently for non-interactive and interactive shells.
touch "$HOME/.bashrc"
if grep -q 'case \$- in' "$HOME/.bashrc"; then
  sed -i.bak '/case \$- in/,/esac/d' "$HOME/.bashrc"
  rm -f "$HOME/.bashrc.bak"
fi
for line in \
  'export BUN_INSTALL="$HOME/.bun"' \
  'export PATH="$HOME/.bun/bin:$PATH"' \
  'export TMPDIR="/tmp"' \
  '[ -f "$HOME/.cache/open-compute/runtime-inputs/env.sh" ] && . "$HOME/.cache/open-compute/runtime-inputs/env.sh"'
do
  grep -qxF "$line" "$HOME/.bashrc" || echo "$line" >> "$HOME/.bashrc"
done

export BUN_INSTALL="$HOME/.bun"
export PATH="$HOME/.bun/bin:$PATH"
export TMPDIR="/tmp"

# 2. Ensure git-lfs is installed.
if ! git lfs version >/dev/null 2>&1; then
  if command -v apt-get >/dev/null 2>&1; then
    if [ "$(id -u)" -eq 0 ]; then
      DEBIAN_FRONTEND=noninteractive apt-get update
      DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends git-lfs
    else
      sudo DEBIAN_FRONTEND=noninteractive apt-get update
      sudo DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends git-lfs
    fi
  elif command -v brew >/dev/null 2>&1; then
    brew install git-lfs
  else
    echo "git-lfs is required and neither apt-get nor brew is available" >&2
    exit 1
  fi
fi

# 3. Ensure pinned Bun version is installed in $HOME/.bun/bin.
if [ "$(bun --version 2>/dev/null || true)" != "$BUN_VERSION" ]; then
  case "$(uname -s):$(uname -m)" in
    Linux:x86_64) bun_target="linux-x64" ;;
    Linux:aarch64 | Linux:arm64) bun_target="linux-aarch64" ;;
    Darwin:arm64) bun_target="darwin-aarch64" ;;
    Darwin:x86_64) bun_target="darwin-x64" ;;
    *) echo "Unsupported host for Bun install: $(uname -s):$(uname -m)" >&2; exit 1 ;;
  esac
  mkdir -p "$HOME/.bun/bin"
  bun_tmp="$(mktemp -d /tmp/bun-install.XXXXXX)"
  trap 'rm -rf "$bun_tmp"' EXIT
  curl --fail --location --silent --show-error \
    "https://github.com/oven-sh/bun/releases/download/bun-v${BUN_VERSION}/bun-${bun_target}.zip" \
    -o "$bun_tmp/bun.zip"
  unzip -q "$bun_tmp/bun.zip" -d "$bun_tmp"
  install -m 0755 "$bun_tmp/bun-${bun_target}/bun" "$HOME/.bun/bin/bun"
  ln -sfn bun "$HOME/.bun/bin/bunx"
  if [ "$bun_target" = "linux-x64" ] && ! "$HOME/.bun/bin/bun" --version >/dev/null 2>&1; then
    curl --fail --location --silent --show-error \
      "https://github.com/oven-sh/bun/releases/download/bun-v${BUN_VERSION}/bun-linux-x64-baseline.zip" \
      -o "$bun_tmp/bun-baseline.zip"
    unzip -q -o "$bun_tmp/bun-baseline.zip" -d "$bun_tmp"
    install -m 0755 "$bun_tmp/bun-linux-x64-baseline/bun" "$HOME/.bun/bin/bun"
  fi
  rm -rf "$bun_tmp"
  trap - EXIT
fi
test "$(bun --version)" = "$BUN_VERSION"

# 4. Ensure pinned Rust toolchain and required components are installed.
rust_ready=true
if ! rustc "+${RUST_VERSION}" --version >/dev/null 2>&1 \
  || ! cargo "+${RUST_VERSION}" --version >/dev/null 2>&1 \
  || ! cargo "+${RUST_VERSION}" fmt --version >/dev/null 2>&1 \
  || ! cargo "+${RUST_VERSION}" clippy --version >/dev/null 2>&1 \
  || ! rustup component list --toolchain "$RUST_VERSION" --installed 2>/dev/null | grep -q '^llvm-tools'; then
  rust_ready=false
fi
if [ "$rust_ready" = false ]; then
  if ! cargo "+${RUST_VERSION}" --version >/dev/null 2>&1; then
    rustup toolchain uninstall "$RUST_VERSION" >/dev/null 2>&1 || true
  fi
  rustup toolchain install "$RUST_VERSION" \
    --profile minimal \
    --component rustfmt \
    --component clippy \
    --component llvm-tools-preview
fi

cd "$REPO_DIR"

# 5. Initialize required submodules and fetch pinned workerd commits.
git submodule update --init --depth 1 third_party/gitserver third_party/workerd
revisions="$(bun -e '
  const lock = await Bun.file("packages/runtime/workerd.lock.json").json();
  const revisions = [lock.revision, lock.workersTypes.gitHead];
  if (!revisions.every(r => typeof r === "string" && /^[0-9a-f]{40}$/.test(r)))
    throw new Error("invalid pinned workerd or workers-types revision");
  console.log([...new Set(revisions)].join("\n"));
')"
while IFS= read -r revision; do
  if ! git -C third_party/workerd cat-file -e "${revision}^{commit}" 2>/dev/null; then
    git -C third_party/workerd fetch --depth 1 origin "$revision"
  fi
  git -C third_party/workerd cat-file -e "${revision}^{commit}"
done <<< "$revisions"

# 6. Pull Git LFS build inputs.
git lfs install --local >/dev/null
git lfs pull --include="share/pyodide/**,share/tessdata/**,share/xberg-tesseract-cache/**"

# 7. Install locked JavaScript workspace dependencies.
bun install --frozen-lockfile --ignore-scripts

# 8. Prepare and cache pinned workerd and Caddy binaries keyed by lock digests.
host_target="$(bun -e 'import { hostTarget } from "./scripts/workerd-archive.ts"; console.log(hostTarget());')"
read -r workerd_archive_name workerd_archive_sha256 caddy_release caddy_binary_sha256 < <(bun -e '
  const target = process.argv[1];
  const workerdLock = await Bun.file("packages/runtime/workerd.lock.json").json();
  const caddyLock = await Bun.file("packages/runtime/caddy.lock.json").json();
  const w = workerdLock.targets[target];
  const c = caddyLock.targets[target];
  console.log(w.archiveName, w.archiveSha256, caddyLock.release, c.binarySha256);
' "$host_target")

mkdir -p "$CACHE_ROOT"
workerd_dir="$CACHE_ROOT/workerd-$workerd_archive_sha256"
caddy_dir="$CACHE_ROOT/caddy-$caddy_binary_sha256"

if [ ! -f "$workerd_dir/workerd" ] || [ ! -f "$workerd_dir/$workerd_archive_name" ]; then
  rm -rf "$workerd_dir"
  bun scripts/prepare-workerd.ts --dest "$workerd_dir" --download >/dev/null
fi
if [ ! -f "$caddy_dir/caddy" ]; then
  rm -rf "$caddy_dir"
  bun scripts/prepare-caddy.ts --dest "$caddy_dir" --download >/dev/null
fi

# 9. On Linux with Docker available, build and cache P23 container fixture images.
containers_input=""
if [ "$(uname -s)" = "Linux" ] && command -v docker >/dev/null 2>&1 && docker info >/dev/null 2>&1; then
  case "$(uname -m)" in
    x86_64) docker_arch=amd64 ;;
    aarch64 | arm64) docker_arch=arm64 ;;
    *) echo "Unsupported Linux architecture for P23 container fixtures: $(uname -m)" >&2; exit 1 ;;
  esac
  p23_hash="$(python3 - "$docker_arch" <<'PY'
import hashlib, pathlib, sys
arch = sys.argv[1]
h = hashlib.sha256()
h.update(arch.encode() + b"\0")
files = [
    pathlib.Path("apps/container-sidecar/upstream.lock.json"),
    pathlib.Path("apps/container-sidecar/upstream.patch"),
    *sorted(pathlib.Path("apps/container-sidecar").glob("*.go")),
    pathlib.Path("test/containers-fixture/Dockerfile.base"),
    pathlib.Path("test/containers-fixture/Dockerfile.sidecar"),
    pathlib.Path("test/applications/containers/Dockerfile"),
    pathlib.Path("test/applications/containers/serve.sh"),
]
for p in files:
    h.update(str(p).encode() + b"\0")
    h.update(p.read_bytes() + b"\0")
print(h.hexdigest())
PY
  )"
  p23_dir="$CACHE_ROOT/p23-images-$p23_hash"
  if [ ! -s "$p23_dir/build-input.json" ] || [ ! -f "$p23_dir/images.json" ]; then
    chmod -R u+w .temp/container-sidecar-source 2>/dev/null || true
    rm -rf "$p23_dir" .temp/container-sidecar-source
    ./scripts/build-container-sidecar-source.sh
    docker_socket="$(python3 -c 'import os; print(os.path.realpath("/var/run/docker.sock"))')"
    python3 -I -B test/containers-fixture/build-images.py \
      --docker-host "unix://$docker_socket" \
      --sidecar "$REPO_DIR/.temp/container-sidecar-source/container-sidecar" \
      --output "$p23_dir"
    (umask 077 && python3 -I -B test/containers-fixture/consume-images.py \
      --directory "$p23_dir" --architecture "$docker_arch" > "$p23_dir/build-input.json")
    chmod -R u+w .temp/container-sidecar-source 2>/dev/null || true
    rm -rf .temp/container-sidecar-source
  fi
  containers_input="$p23_dir/build-input.json"
fi

env_tmp="$(mktemp "$CACHE_ROOT/env.sh.XXXXXX")"
{
  printf 'export OPEN_COMPUTE_BUILD_WORKERD_ARCHIVE="%s"\n' "$workerd_dir/$workerd_archive_name"
  printf 'export OPEN_COMPUTE_TEST_WORKERD="%s"\n' "$workerd_dir/workerd"
  printf 'export OPEN_COMPUTE_BUILD_CADDY="%s"\n' "$caddy_dir/caddy"
  printf 'export OPEN_COMPUTE_CADDY_RELEASE="%s"\n' "$caddy_release"
  if [ -n "$containers_input" ]; then
    printf 'export OPEN_COMPUTE_TEST_CONTAINERS_INPUT="%s"\n' "$containers_input"
  fi
} > "$env_tmp"
mv -f "$env_tmp" "$CACHE_ROOT/env.sh"
# shellcheck disable=SC1090
. "$CACHE_ROOT/env.sh"

# 10. Build JavaScript/TypeScript assets and fetch locked Rust crates for offline Gates.
if [ -n "${OPEN_COMPUTE_TEST_CONTAINERS_INPUT:-}" ]; then
  bun run build
else
  bun scripts/build-workerd.ts
  bun run --filter @open-compute/sdk typecheck
  bun run --filter @open-compute/sdk build
  bun run --filter @open-compute/dashboard build
  bun run --filter @open-compute/runtime build
  echo "Note: skipped @open-compute/containers-fixture build (requires OPEN_COMPUTE_TEST_CONTAINERS_INPUT on a Linux Docker host)."
fi
bun run check:generated
cargo fetch --locked
