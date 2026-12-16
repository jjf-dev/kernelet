# Kernelet

[![Test](https://github.com/TongmingLAIC/kernelet/actions/workflows/test_kernelet.yml/badge.svg?branch=main)](https://github.com/TongmingLAIC/kernelet/actions/workflows/test_kernelet.yml)
[![Benchmark](https://github.com/TongmingLAIC/kernelet/actions/workflows/kernelet-benchmark-trends.yml/badge.svg?branch=main)](https://tongminglaic.github.io/kernelet/benchmarks/)

Kernelet runs kernels written in safe Rust inside Linux. A kernel uses the Rust APIs in [vOSTD](/kernelet/vostd/README.md). The [endovisor](/kernelet/endovisor/README.md) loads the kernel image, and a [host program](/kernelet/endovisor/userspace/README.md) creates and runs each sandbox.

The guest kernel adaptations for running Asterinas as a kernelet are in [asterinas/](/kernelet/asterinas/README.md).

[Read the book online](https://tongminglaic.github.io/kernelet/) for the design and a walkthrough of the Hello World kernel.

[View the benchmark summary](https://tongminglaic.github.io/kernelet/benchmarks/) for all workloads in one CI run, or [explore performance trends](https://tongminglaic.github.io/kernelet/benchmarks/trends/) across runs on Kernelet, standalone Asterinas, Linux and gVisor.

## Building and running

From the repository root on an x86-64 Linux host with KVM, give Docker a terminal and run the Asterinas target:

```sh
docker run --rm -it --device /dev/kvm --network none \
    -v "$PWD:/workspace" \
    "$(cat kernelet/DOCKER_IMAGE)" make asterinas
```

At the guest shell prompt, try `ls /` or `cat /proc/version`. Ctrl-C interrupts the foreground job. Type `exit` to shut down the sandbox and return to your terminal.

Use `make test` for Asterinas and runkl integration. The [early proof of concept](/kernelet/poc/README.md) has its own teaching kernels, functional suite and measurements.
Asterinas requires KVM to expose an invariant TSC with synchronized counters across CPUs, including when the build host is itself a VM.
The image includes the Rust toolchain, Cargo dependencies, QEMU, guest build tools, and Linux 6.16 sources. Build artifacts and serial logs appear in the mounted checkout under `kernelet/.build/`.

Tests pull the development image pinned by digest in `kernelet/DOCKER_IMAGE` and run against the mounted checkout. To change the environment, open a dedicated image PR and apply the `release-kernelet-image` label before merging it into `main`. The [release workflow](/.github/workflows/kernelet-image.yml) builds that merged revision and publishes it as `asterinas/kernelet:git-<merge SHA>`. After publication, copy the image reference from the workflow summary into `kernelet/DOCKER_IMAGE` in a follow-up PR. Its tests will pull the new digest. The top-level `DOCKER_IMAGE_VERSION` selects the upstream Asterinas base for the build.

### Running the native Asterinas userspace

From the repository root in the Asterinas development environment, build the [kernelet test tree](/kernelet/test/README.md) with the Asterinas Nix recipes and boot the resulting initramfs inside a kernelet. With no selection the packaged `/init` starts a shell. Supply `ASTER_INITRAMFS=/absolute/path/to/initramfs.cpio.gz` to reuse an existing archive.

```sh
make -C kernelet asterinas
make -C kernelet asterinas AUTO_TEST=regression
make -C kernelet asterinas AUTO_TEST=conformance CONFORMANCE_TEST_SUITE=ltp
make -C kernelet asterinas AUTO_TEST=conformance CONFORMANCE_TEST_SUITE=gvisor
make -C kernelet asterinas BENCHMARK=lmbench/process_exec_lat
```

Use `ASTER_NATIVE_RUN` to keep each run’s archive hash, configuration and serial log in a separate directory. An automated command returns failure when its guest result or sandbox teardown fails. The conformance runner accepts the upstream suite and case selectors. For filesystem coverage on the in-memory guest, select `PJDFSTEST_FS_TYPE=ramfs` or `XFSTESTS_FS_TYPE=tmpfs` with the corresponding suite.

With Python 3 and PyYAML, run the benchmark inventory once and save each workload’s metrics, units, logs and skip reason. Repeat the command with the same output directory to resume. Append an individual workload name to rerun it.

```sh
python3 kernelet/test/benchmark/run-asterinas-benchmarks.py kernelet/.build/native-benchmarks
```

### Running directly on the host

From the repository root, `make -C kernelet asterinas` builds and opens the interactive shell. The build-only target `make kernelet` builds the Asterinas guest image at `kernelet/.build/asterinas.image`. Run `make -C kernelet asterinas-test` to exercise that image with one and two vCPUs.

Run these commands from `kernelet/` on an x86-64 Linux host with QEMU and access to `/dev/kvm`. The first build needs network access and at least 6 GiB free on the filesystem containing `.build/`.

Install rustup, GCC with static libc and pthread support, GNU Make, binutils, flex, bison, bc, Perl, libelf headers, Python 3, curl, patch, tar, xz, gzip, and `qemu-system-x86_64`. Rustup selects the toolchain in the repository root’s `rust-toolchain.toml`.
The one- and two-vCPU fixture (`make asterinas-test`) uses a static x86-64 BusyBox with job-control-enabled `ash` and the host's `script` utility to check it. Set `ASTER_BUSYBOX=/path/to/busybox` to select the fixture binary. The fixture prefers `musl-gcc` for its static test programs.

```sh
make test     # Run the Asterinas and runkl integration suites
```

The first boot downloads Linux 6.16, applies the patches in `linux/patches/`, and builds the guest kernel. Build products and serial logs are in `.build/`.

Run `make check-format clippy` from this directory to check the Rust and C sources with rustfmt, Clippy, and clang-format 18.

## Building the book

Use mdBook 0.5.2 and mdbook-mermaid 0.17.0. Run `make check build` to check the source references and generate `book/build/index.html`, or `make serve` for a local preview. See the [book README](/kernelet/book/README.md) for publishing instructions.
