#!/bin/bash
# SPDX-License-Identifier: MPL-2.0
if [ "${1:-}" = "--help" ]; then
    printf '%s\n' "Usage: $0" \
        "Collect the planned benchmark groups from evidence/run.json on the CI runner."
    exit 0
fi

set -euo pipefail

image="kernelet-bench:$GITHUB_RUN_ID"
options=(--rm --privileged --cgroupns=host --device /dev/kvm
    -v "$GITHUB_WORKSPACE:/root/asterinas" -w /root/asterinas
    -v /proc/sys/kernel/random/boot_id:/run/benchmark-boot-id:ro
    -e RUNNER_BOOT_ID_FILE=/run/benchmark-boot-id
    # Build the initramfs locally when a Nix binary cache is unavailable.
    -e 'NIX_CONFIG=fallback = true'
    -e CARGO_INSTALL_ROOT=/root/asterinas/kernelet/.build/benchmark-osdk
    -e RUNNER_NAME -e BENCH_IMAGE_ID -e RUNSC_PLATFORM -e RUNSC_PROBE_OUTCOME)
jq -r '"Measurement plan: " + (.workloads | length | tostring) + " workloads on " + (.systems | join(", "))' evidence/run.json
docker run "${options[@]}" "$image" bash -ec '
    git config --global --add safe.directory /root/asterinas
    echo "Building OSDK for this run"
    make install_osdk
    # The generated standalone kernel has its own workspace under target/osdk.
    # Give Cargo a writable copy of the revisions cached in the development image.
    install -D kernelet/test/benchmark/trends/osdk-cargo.toml target/osdk/.cargo/config.toml
    cp Cargo.lock target/osdk/Cargo.lock
    echo "Preparing the Kernelet host kernel and checking the cached Linux baseline configuration"
    make -C kernelet benchmark-linux-host JOBS="$(nproc)"
'
# All groups run in this one Actions job. Restrict the whole process tree, including
# QEMU and runsc helpers, through Docker before starting any measured process.
groups=$(jq -r '[.workloads[].host_cpus | select(length > 0) | join(",")] | unique[]' evidence/run.json)
for mask in $groups; do
    echo "Starting workloads assigned to host CPUs $mask"
    docker run "${options[@]}" --cpuset-cpus "$mask" "$image" bash -ec '
        git config --global --add safe.directory /root/asterinas
        umask 022
        export PATH="$CARGO_INSTALL_ROOT/bin:$PATH"
        export MAKEFLAGS="CARGO_OSDK=$CARGO_INSTALL_ROOT/bin/cargo-osdk"
        /usr/bin/python3 kernelet/test/benchmark/trends/collect.py collect evidence/run.json \
            --host-cpus "$1" --logs evidence/logs
    ' bash "$mask"
done
