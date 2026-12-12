#!/usr/bin/env bash
# fork/regen-in-container.sh — run assemble's snapshot regen on Linux.
#
#   regen-in-container.sh WORKTREE REGEN_LOG [FILTER]
#
# assemble regenerates snapshots by running the tui, core and cli suites under
# INSTA_UPDATE=always, and records whatever they render. On macOS that is not
# what CI sees: every thread start reconfigures an FSEvents watch, which can
# block for seconds, so tests miss their own deadlines and never reach the
# assertion that would rewrite their snapshot. CI runs Linux, where the same
# watch is an inotify call. This runs the regen there: in a podman container
# on ubuntu-24.04, the image ore-ci uses, as an unprivileged user with
# bubblewrap, as ore-ci does.
#
# The container persists (`ore-regen`) so its target directory and registry
# survive between assemblies. The worktree's codex-rs tree is copied in, the
# suites run one crate at a time, and every .snap file is copied back.
#
# Exit status follows nextest's: 0 green, 100 tests failed (snapshots were
# still rewritten), anything else means the suites did not build.
set -euo pipefail

WORKTREE=${1:?worktree}
REGEN_LOG=${2:?regen log}
FILTER=${3:-}
NAME=ore-regen
IMAGE=docker.io/library/ubuntu:24.04
TOOLCHAIN=1.95.0
PACKAGES=(codex-tui codex-core codex-cli)
# Same rule as assemble.sh's local loop: exec-server-cli exists from rust-v0.162.0.
[[ -d "$WORKTREE/codex-rs/exec-server-cli" ]] && PACKAGES+=(codex-exec-server-cli)

if [[ -z "${CONTAINER_HOST:-}" ]]; then
  sock=$(podman machine inspect --format '{{.ConnectionInfo.PodmanSocket.Path}}' 2>/dev/null || true)
  [[ -n "$sock" ]] && export CONTAINER_HOST="unix://$sock"
fi
if ! podman info >/dev/null 2>&1; then
  # `machine start` can report an ssh known_hosts complaint after the VM is up;
  # whether the API answers is what matters.
  podman machine start >/dev/null 2>&1 || true
  podman info >/dev/null 2>&1 || { echo "regen-in-container: podman is not reachable" >&2; exit 2; }
fi

# --init, because tests orphan processes -- code-mode hosts, MCP test servers,
# daemons -- and an orphan's parent becomes PID 1. With `sleep` as PID 1 nothing
# reaps them: a CI runner is discarded before it matters, but this container is
# reused, and three runs' zombies filled its 2048-pid cgroup until the next run's
# tests failed to spawn by the thousand ("Resource temporarily unavailable"),
# regenerating snapshots for none of them. A container made before this has no
# init and keeps its toolchain and warm target in its own layer, so rather than
# recreating it, restart it: that empties its PID namespace and keeps the disk.
if ! podman container exists "$NAME"; then
  podman run -d --init --name "$NAME" --privileged "$IMAGE" sleep infinity >/dev/null
fi
if [[ "$(podman inspect "$NAME" --format '{{.HostConfig.Init}}')" == true ]]; then
  podman start "$NAME" >/dev/null
else
  podman restart -t 0 "$NAME" >/dev/null
fi
# Setup is keyed on a marker, not on the container existing, so an
# interrupted first run is completed rather than mistaken for a ready one.
if ! podman exec "$NAME" test -f /opt/.ore-regen-ready; then
  podman exec "$NAME" bash -c "
    set -euo pipefail
    export DEBIAN_FRONTEND=noninteractive RUSTUP_HOME=/opt/rustup CARGO_HOME=/opt/cargo
    apt-get update -qq
    apt-get install -y -qq --no-install-recommends curl ca-certificates build-essential \
      pkg-config libcap-dev bubblewrap git libssl-dev cmake clang zsh python3 >/dev/null
    curl -sSf https://sh.rustup.rs | sh -s -- -y -q --default-toolchain $TOOLCHAIN \
      --profile minimal --no-modify-path >/dev/null
    arch=\$(uname -m); [[ \$arch == aarch64 ]] && nt=linux-arm || nt=linux
    curl -LsSf https://get.nexte.st/latest/\$nt | tar zxf - -C /opt/cargo/bin
    chmod -R a+rwX /opt/rustup /opt/cargo
    id t >/dev/null 2>&1 || useradd -m t
    mkdir -p /w && chown t /w
    touch /opt/.ore-regen-ready
  "
fi

# The V8 prebuilt for the container's own target, fetched once per version.
version=$(python3 "$WORKTREE/.github/scripts/rusty_v8_bazel.py" resolved-v8-crate-version)
podman exec -u t "$NAME" bash -c "
  set -euo pipefail
  [[ -f /w/v8-$version/lib.a.gz ]] && exit 0
  arch=\$(uname -m)
  target=\$arch-unknown-linux-gnu
  base=https://github.com/openai/codex/releases/download/rusty-v8-v$version
  mkdir -p /w/v8-$version
  curl -fsSL \"\$base/librusty_v8_ptrcomp_sandbox_release_\$target.a.gz\" -o /w/v8-$version/lib.a.gz
  curl -fsSL \"\$base/src_binding_ptrcomp_sandbox_release_\$target.rs\" -o /w/v8-$version/binding.rs
"

# A fresh copy of the tree each time; the target directory stays.
podman exec "$NAME" bash -c "rm -rf /w/src && mkdir -p /w/src && chown t /w/src"
COPYFILE_DISABLE=1 tar --no-xattrs -C "$WORKTREE" --exclude 'codex-rs/target' -cf - codex-rs .github/scripts fork \
  | podman exec -i -u t "$NAME" tar -C /w/src -xf -

# Debug info as ore-ci builds it, and no incremental cache: this is a one-shot
# build. With both at their defaults /w/target passed 70 GB (33 GB of it
# incremental) and filled the podman VM's disk. Jobs are capped by memory, one
# per 8 GB: the codex-cli test binaries each link most of the workspace, and
# ten concurrent links got ld OOM-killed in a 40 GB VM with no swap. ore-ci's
# 4-CPU, 16 GB runners never reach that concurrency. Snapshots depend on none
# of this.
ENV="export PATH=/opt/cargo/bin:\$PATH RUSTUP_HOME=/opt/rustup CARGO_HOME=/opt/cargo
  export CARGO_TARGET_DIR=/w/target RUST_MIN_STACK=8388608
  export CARGO_PROFILE_DEV_DEBUG=line-tables-only CARGO_PROFILE_TEST_DEBUG=line-tables-only
  export CARGO_INCREMENTAL=0
  export CARGO_BUILD_JOBS=\$(awk '/MemTotal/ { j = int(\$2 / 8388608); print (j < 1 ? 1 : j) }' /proc/meminfo)
  export RUSTY_V8_ARCHIVE=/w/v8-$version/lib.a.gz RUSTY_V8_SRC_BINDING_PATH=/w/v8-$version/binding.rs"

# Tests find sibling binaries (the CLI, the code-mode host, the MCP test
# servers) in the target directory, which a per-crate run does not build.
# ore-ci tests the whole workspace and so always has them; build them here.
podman exec -u t "$NAME" bash -c "$ENV
  cd /w/src/codex-rs && cargo build --workspace --bins --exclude codex-voice-host
" >>"$REGEN_LOG" 2>&1 || exit $?

rc=0
for pkg in "${PACKAGES[@]}"; do
  pkg_rc=0
  podman exec -u t -e FILTER="$FILTER" "$NAME" bash -c "$ENV
    export INSTA_UPDATE=always
    cd /w/src/codex-rs
    args=(--no-fail-fast -p $pkg)
    [[ -n \"\$FILTER\" ]] && args+=(-E \"not (\$FILTER)\")
    cargo nextest run \"\${args[@]}\"
  " >>"$REGEN_LOG" 2>&1 || pkg_rc=$?
  if [[ "$pkg_rc" -ne 0 && "$pkg_rc" -ne 100 ]]; then
    exit "$pkg_rc"
  fi
  if [[ "$pkg_rc" -eq 100 ]]; then rc=100; fi
done

podman exec -u t "$NAME" bash -c "cd /w/src && find codex-rs -name '*.snap' -o -name '*.pending-snap' | tar -cf - -T -" \
  | tar -C "$WORKTREE" -xf -
exit "$rc"
