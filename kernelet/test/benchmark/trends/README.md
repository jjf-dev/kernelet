# Benchmark trends

From the repository root, run `python3 kernelet/test/benchmark/trends/collect.py plan evidence/run.json` to create a measurement plan. Use `--help` for collection options. The publication step builds the static dashboard from recorded runs.

`collect.py`, `machine.py` and `systems.py` define the records and measured systems. `measure-ci.sh` collects measurements using the benchmark `Dockerfile`, `osdk-cargo.toml` and `run-gvisor.sh`. `publish.py` appends records to `benchmark-data`; `build.py` generates the site from those records, grouping them by branch. The site root contains main's dashboard, and each encoded branch directory contains its own dashboard. The output directory is replaced on each build and must be separate from the input records.

`site/` contains the dashboard assets. `test_build.py` checks branch isolation, migration from mixed history, and branch URL collisions. `test_collect.py` checks that recorded VM settings match the QEMU launch arguments. From `kernelet/`, run `make test-benchmark-trends`. See the [benchmark guide](../README.md) for CI dispatch and URL examples.

The CI image inherits the Linux 6.16.0 binary from the Asterinas development image.
Run `make -C kernelet benchmark-linux-host` with that image at
`/opt/linux_binary_cache/vmlinuz` or set `BENCHMARK_LINUX_IMAGE`.
The build extracts its configuration, enables Kernelet, disables vsyscall
emulation and checks the resolved settings for drift.
The host VM masks LA57 and runs with IBT off because vOSTD needs four-level
paging and the guest image lacks indirect branch landing pads.
The benchmark matches the Linux comparator's mitigation and huge-page arguments.
