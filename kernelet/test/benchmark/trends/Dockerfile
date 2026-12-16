# syntax=docker/dockerfile:1@sha256:572cebbc2b15e6f84c077742952674889cb63cd5e9b80abdffcbe587b6f19183
# SPDX-License-Identifier: MPL-2.0
ARG KERNELET_IMAGE
FROM ${KERNELET_IMAGE}
RUN apt-get update && apt-get install -y --no-install-recommends jq yq python3-yaml zstd \
    && rm -rf /var/lib/apt/lists/*
RUN curl -fsSL --retry 4 https://storage.googleapis.com/gvisor/releases/release/20261123.2/x86_64/gvisor.tar.zstd -o /tmp/gvisor.tar.zstd \
    && echo '124075661a9a40451f3e8c4ba363778a538bfb36521fbebb96a4945f261920383ccce2c6e39081f355907d4767730de48abe548f978cffe19a640353e96dd84d  /tmp/gvisor.tar.zstd' | sha512sum -c - \
    && tar --zstd -xf /tmp/gvisor.tar.zstd -C /usr/local/bin \
    && rm /tmp/gvisor.tar.zstd && runsc --version

# Each CPU group gets a fresh container. Cache the tools from this checkout
# in their shared image before any workload starts measuring.
RUN --mount=type=bind,target=/src \
    nix-build /src/test/initramfs/nix --tarball-ttl 2592000 --no-out-link -A benchmark.package
