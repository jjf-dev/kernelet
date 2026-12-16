# PoC drivers and measurements

The measurements arrive in the serial log as one line per measurement, the
samples already summarised, in cycles of the time-stamp counter: `SCHED-PERF`
and `MEM-PERF` lines are printed inside the kernelet by the sched and mem
kernels (median, 99th percentile and minimum, and for `MEM-PERF` the maximum
too); `NATIVE-PERF` lines are printed in user space by `run-sched.c`, for the
same measurements on native Linux (median, 99th percentile and minimum). These
scripts aggregate them over several boots and print the tables; the
Makefile's check targets run them.

| file | what it does | run by |
|---|---|---|
| `sched/sched-model.py` | the reference model of the sched kernel's policy: replays the scenario from the kernel's own `SCHED-TASK` and `SCHED-EV` lines, and the trace from its `SCHED: sw` lines between the `SCHED-TRACE` begin and end markers, and checks every switch the kernelet made against what strict priority with round robin would have done | `make -C poc sched-policy` |
| `sched/sched-perf.py` | the median of the per-boot medians and the worst p99 of a kernelet task switch, a wake-up on the same and on the other vCPU, a round trip between two tenant processes, and the native Linux comparisons, with a note on which comparisons are fair; it fails if any of the four kernelet measurements has no samples in a boot | `make -C poc sched-perf` |
| `mem/mem-perf.py` | the same aggregation for the memory costs: first touch, map, protect, read after protect, copies, fork, the child's reads, munmap; and the counters printed beside them | `make -C poc mem-perf` |

`make -C poc sched-fair`, `sched-perf` and `mem-perf` are measurements, not tests:
`make -C poc bench` runs all three and prints their tables, and never fails, because
their assertions depend on the host being quiet. The book discusses the
numbers in [What it costs](../../book/src/design/what-it-costs.md).
