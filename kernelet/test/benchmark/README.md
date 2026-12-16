# Asterinas benchmarks

## Comparing Asterinas kernelets, standalone Asterinas and Linux

Setting `BENCHMARK` to a workload selects the workspace's `release-lto`
profile (full LTO and one codegen unit) for both the Asterinas kernelet and
standalone Asterinas. Both builds enable `+ermsb` on x86-64.
For a ThinLTO comparison, pass `RELEASE_LTO=0` to
`make -C kernelet asterinas`, or `RELEASE=1 RELEASE_LTO=0` to the
standalone `make run_kernel`.

Setting `BENCHMARK` also selects the Linux 6.16 host configuration derived
from the comparator at `/opt/linux_binary_cache/vmlinuz`. Both local and CI
runs enable `CONFIG_KERNELET` and disable `CONFIG_X86_VSYSCALL_EMULATION`.
The build checks for other changes after Kconfig resolves dependencies.
Run `make -C kernelet benchmark-linux-host` to build the host in advance.

The local comparison and CI collectors use the same QEMU CPU for the
Asterinas kernelet, standalone Asterinas and Linux.
The default is `Icelake-Server,-pcid,+x2apic,-la57,+invtsc`.
Disabling LA57 keeps Linux on four-level page tables.
The invariant TSC provides the stable counter that vOSTD requires.
The collectors pass the CPU selected by the Kernelet Makefile to both
baselines through `BENCHMARK_QEMU_CPU`.
An explicit `QEMU_CPU` override applies to all three VMs.
Running the standalone benchmark script directly retains its original defaults.

The three benchmark VMs use `q35,kernel-irqchip=split`, 8 GiB of RAM and the
workload's vCPU count.
For a single-vCPU workload, the outer Linux kernel and the Asterinas kernelet
share one vCPU.
The endovisor reserves no separate CPU.
The outer Linux kernel preallocates 4 GiB of the VM's RAM for the Asterinas
kernelet, the maximum supported grant.
The remaining memory is available to Linux and the endovisor.
Each Kernelet result records both the grant and the outer VM settings.

Run the three-system comparison from the repository root on a quiet x86-64 KVM
host in the project development container. The collection tool needs Python
3.11 or later, PyYAML, the project build dependencies, and the native benchmark
runner's `jq`, Python `yq` and TAP networking. The reporting tool also uses
Matplotlib. Use a dedicated checkout because the upstream paired runner
reformats its test disk between systems. Set `source_tree` to that checkout and
`results` to an absolute output path.

```bash
source_tree=/path/to/benchmark-checkout
results=/path/to/comparison-results
export CARGO_INSTALL_ROOT="$source_tree/.local"
export PATH="$CARGO_INSTALL_ROOT/bin:$PATH"
export MAKEFLAGS="CARGO_OSDK=$CARGO_INSTALL_ROOT/bin/cargo-osdk"
make -C "$source_tree" install_osdk
# Populate the pinned benchmark Linux kernel if the container cache is empty.
(
    cd "$source_tree"
    source test/initramfs/src/benchmark/common/prepare_host.sh
    WGET_SCRIPT="$PWD/tools/atomic_wget.sh"
    prepare_libs
)
python3 kernelet/test/benchmark/measure-asterinas-comparison.py "$results" --source "$source_tree"
python3 kernelet/test/benchmark/report-asterinas-comparison.py "$results" --tree "$source_tree"
```

The collector freezes the eligible workload list and Git revision, then runs
three passes serially. If a runner exits unsuccessfully, the collector saves
its output under `failed-attempts/` and retries it after the other workloads.
Repeating the collection command resumes from successful runs. A separate build or test can run between complete workloads by wrapping
the entire command in `flock "$results/.workload.lock" ...`.

After the first workload, `environment.json` records the host CPU topology,
KVM guest configurations and kernel/module SHA-256 hashes. Each system's
`pass-N/<system>/<suite>/<job>/result.json` records the actual guest memory and
vCPU count. The adjacent `serial.log` contains the workload output. The
`pass-N/baselines` tree retains the upstream paired logs and result files.
After all passes, open `summary.md` for the medians, ratios, speedup figures
and links to individual samples. To inspect a collection in progress, pass
`--partial` to the reporting tool. Its `partial-summary.md` lists completed
and pending samples and displays a median once all three samples are available.

## CI performance trends

The [Trends page](https://tongminglaic.github.io/kernelet/benchmarks/trends/) plots
one observation per workload and system per Actions run. Select a workload,
metric and run to inspect the output, source revision and hardware. Click a
system in the legend to toggle its curve. The comparison table retains all measured
systems, including missing measurements and their reasons.

The [run summary](https://tongminglaic.github.io/kernelet/benchmarks/)
shows every metric from one run, grouped by benchmark suite. A score above 1×
means faster than the Linux VM in that run. Throughput uses system / Linux,
and latency uses Linux / system. Geometric means are shown separately for each
suite, using metrics with positive, finite results on all four systems. Metrics
are combined within each workload, then workloads receive equal weight within
their suite. There is no combined score across suites. Select a suite name in
the score table to see which metrics count toward its score; a suite with no
shared metrics shows N/A.

The `Kernelet benchmark trends` workflow runs nightly at 02:17 UTC on the
default branch and supports manual dispatch for any branch in this repository.
Select the workflow branch in Actions, or set the optional `branch` input to
benchmark a different branch using the workflow on main:

```bash
gh workflow run kernelet-benchmark-trends.yml --ref main -f branch=my-branch
```

The book deployment workflow also accepts `operation=measure` and the same
`branch` input. With no `branch` input, CI benchmarks the workflow branch.
Each run uses the code and benchmark inventory from the tested revision.
Workloads run serially on one x86-64 KVM runner.
GitHub selects an online runner with the `self-hosted`, `linux` and `x64`
labels. The host needs Docker, KVM, jq and Python 3 with PyYAML. The run record identifies
the runner by name. Before measuring, CI boots a gVisor KVM sandbox and
runs a command inside it.

Every workload compares its systems sequentially on the same runner boot. CI freezes
the allowed CPU topology before collection and grants all runtimes the same
Docker cpuset, using one logical CPU per distinct core reported by the runner.
A one-vCPU workload gets two host cores, including its runtime helpers. An
eight-vCPU workload gets eight. A runner with too few distinct cores records an
unsupported result. QEMU keeps the workload’s guest vCPU count, and runsc uses
the common host cpuset with the workload's affinity set inside the sandbox.
The runner's kernel, OS and image version, CPU identification and flags, socket,
core, SMT and NUMA topology, memory, disk characteristics and hashed boot ID are
stored in the run JSON on `benchmark-data`. Identical hardware profiles across
runs can come from different runner boots. The dashboard identifies each boot.
Guest-uptime boot metrics have no comparable start event on gVisor.

The workflow appends `runs/<run_id>.json` and the dashboard to the
`benchmark-data` branch. Open **View JSON** for settings, metric definitions,
the inventory and individual samples. Raw logs are Actions artifacts for 14 days.
Publication uses the dashboard generator on main and refreshes the shared Pages
site from main. Each branch has its own summary, run selector and trends at
`https://tongminglaic.github.io/kernelet/benchmarks/<branch>/`.
Both `/benchmarks/` and `/benchmarks/main/` show only main's runs. Publishing a
branch keeps the other branches' history available.

Branch names are encoded as one URL segment: `/` becomes `~2F`, `~` becomes
`~7E`, and other URL-escaped bytes use `~HH` instead of `%HH`. For example,
`feature/foo` is published at `/benchmarks/feature~2Ffoo/`. Names that collide
with dashboard files or directories also escape their first byte, so the
branch `trends` uses `/benchmarks/~74rends/`; `/benchmarks/trends/` remains the
main trends page.

To rebuild the dashboard from the data branch using a source checkout:

```bash
git worktree add --detach /tmp/kernelet-history origin/benchmark-data
python3 kernelet/test/benchmark/trends/build.py /tmp/kernelet-history /tmp/kernelet-site
python3 -m http.server --directory /tmp/kernelet-site 8000
```
