# syntax=docker/dockerfile:1
# SPDX-License-Identifier: MPL-2.0

# From the repository root, set BASE_VERSION and build with docker buildx bake -f kernelet/tools/docker/bake.hcl --load.
ARG BASE_VERSION

# Seed the public amd64 bases used by the offline Dockerfile demos.
FROM ubuntu:24.04 AS demo-image
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates skopeo \
    && rm -rf /var/lib/apt/lists/*
RUN mkdir -p /out && skopeo copy --override-arch amd64 \
    docker://docker.io/library/alpine@sha256:9db2934886712d877c932e07249c75a59e6ca27adfbccc05261987a17bef2d63 \
    docker-archive:/out/alpine-3.22.8.tar:docker.io/library/alpine:3.22.8
RUN skopeo copy --override-arch amd64 \
    docker://docker.io/library/busybox@sha256:42a9ff19af33811ee466b24c66384461d37c32dcc28d1d27d49b8aca816bd5ee \
    docker-archive:/out/busybox-1.37.0-glibc.tar:docker.io/library/busybox:1.37.0-glibc

# This filesystem is booted by the patched Linux kernel in the runkl guide.
FROM ubuntu:24.04 AS manager-root
RUN apt-get update \
    && DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends \
        ca-certificates conmon containerd=1.7.12-0ubuntu4 crun docker.io=24.0.7-0ubuntu4 \
        iproute2 kmod netavark openssh-server python3 \
        podman=4.9.3+ds1-1build2 systemd-resolved systemd-sysv udev util-linux \
    && apt-get clean \
    && rm -rf /var/lib/apt/lists/*

# Only the workflow's private disk enables its local SSH control service.
RUN systemctl disable ssh.socket ssh.service && rm -f /etc/ssh/ssh_host_*_key*
COPY kernelet/tools/docker/manager-daemon.json /etc/docker/daemon.json
COPY --from=demo-image /out/ /opt/runkl/images/

# Automatically log in as root on the local QEMU serial console.
RUN mkdir -p /etc/systemd/system/serial-getty@ttyS0.service.d \
    && printf '%s\n' '[Service]' 'ExecStart=' \
        'ExecStart=-/sbin/agetty --autologin root --noclear - $TERM' \
        > /etc/systemd/system/serial-getty@ttyS0.service.d/autologin.conf

# Let Ubuntu configure the VM's virtio NIC and start the manager on boot.
RUN printf '%s\n' '[Match]' 'Driver=virtio_net' '[Network]' 'DHCP=ipv4' \
        > /etc/systemd/network/10-manager.network \
    && printf '%s\n' 'L+ /etc/resolv.conf - - - - /run/systemd/resolve/stub-resolv.conf' \
        > /etc/tmpfiles.d/manager-dns.conf \
    && systemctl enable systemd-networkd systemd-resolved containerd docker

# Podman's boot services and the guide use the same native overlay storage.
COPY kernelet/runkl/host/examples/podman/storage.conf /etc/containers/storage.conf

# Let each boot disk acquire its own machine ID on first boot.
RUN truncate -s 0 /etc/machine-id && ln -sf /etc/machine-id /var/lib/dbus/machine-id

FROM asterinas/dev:${BASE_VERSION}
# Bake supplies these contexts from the examples' own dependency stages.
COPY --from=deepseek-deps / /opt/kernelet/runkl/examples/deepseek-harness/dependencies/
COPY --from=openclaw-deps / /opt/kernelet/runkl/examples/openclaw/dependencies/
COPY --from=codex-deps / /opt/kernelet/runkl/examples/codex/dependencies/
COPY --from=redis-deps / /opt/kernelet/runkl/examples/redis/dependencies/
COPY --from=sqlite-deps / /opt/kernelet/runkl/examples/sqlite/dependencies/
COPY kernelet/examples/deepseek-harness/Dockerfile kernelet/examples/deepseek-harness/package*.json kernelet/examples/deepseek-harness/runtime-files.txt /opt/kernelet/runkl/examples/deepseek-harness/source/
COPY kernelet/examples/openclaw/Dockerfile kernelet/examples/openclaw/package*.json kernelet/examples/openclaw/runtime-files.txt /opt/kernelet/runkl/examples/openclaw/source/
COPY kernelet/examples/codex/Dockerfile /opt/kernelet/runkl/examples/codex/source/
COPY kernelet/examples/redis/Dockerfile /opt/kernelet/runkl/examples/redis/source/
COPY kernelet/examples/sqlite/Dockerfile /opt/kernelet/runkl/examples/sqlite/source/

# The runkl workflow tests and gVisor probe use a full static BusyBox.
RUN --mount=type=bind,source=kernelet/tools/find-busybox.sh,target=/tmp/find-busybox.sh \
    apt-get update \
    && DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends \
        bc bison build-essential busybox-static ca-certificates curl docker-buildx e2fsprogs findutils flex \
        gzip libelf-dev musl-tools openssh-client patch perl python3 tar util-linux xz-utils \
    && /tmp/find-busybox.sh --interactive \
    && apt-get clean \
    && rm -rf /var/lib/apt/lists/*

ADD --checksum=sha256:1a4be2fe6b5246aa4ac8987a8a4af34c42a8dd7d08b46ab48516bcc1befbcd83 \
    --chmod=0644 https://cdn.kernel.org/pub/linux/kernel/v6.x/linux-6.16.tar.xz /opt/kernelet/linux/linux-6.16.tar.xz
ENV LINUX_MIRROR=file:///opt/kernelet/linux

COPY kernelet/Makefile /opt/kernelet-build/Makefile
COPY kernelet/linux/ /opt/kernelet-build/linux/
RUN make -C /opt/kernelet-build cache-linux BUILD=/tmp/kernelet-linux \
        FRAGMENT=/opt/kernelet-build/linux/runkl.config.fragment \
    && rm -rf /tmp/kernelet-linux /opt/kernelet-build

RUN --mount=type=bind,target=/src --mount=type=tmpfs,target=/tmp/kernelet-fetch \
    cd /src/kernelet && rustup show active-toolchain \
    && make crates BUILD=/tmp/kernelet-fetch \
    && make -C poc crates BUILD=/tmp/kernelet-fetch \
    && make -C runkl crates

# Bind the finished stage so only its compressed archive enters the development image.
RUN --mount=type=bind,from=manager-root,target=/mnt/manager-root \
    mkdir -p /opt/kernelet/runkl \
    && tar --numeric-owner -C /mnt/manager-root -czf /opt/kernelet/runkl/ubuntu24.04-manager-rootfs.tar.gz .

WORKDIR /workspace/kernelet
