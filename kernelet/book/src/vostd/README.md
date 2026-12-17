# vOSTD API

vOSTD exposes an OSTD-shaped Rust API to kernelet kernel code, using endovisor host services to provide its execution environment.

- [vCPU-local state](vcpu-local-state.md) explains how static cells, preemption guards and virtual interrupt guards follow a vCPU as it moves between host CPUs.

## Panic handling

vOSTD exposes OSTD's `panic` module and `#[ostd::panic_handler]` attribute with the same API. Kernel code can use the same thread-entry wrapper with either panic strategy. `make -C kernelet image KLET_KERNEL=asterinas KLET_PANIC=abort` selects the default strategy; `KLET_PANIC=unwind` enables stack unwinding.

- `panic::catch_unwind(f)` returns `Ok(f())` on normal completion. An unwind build can return an error containing the panic payload when the kernel's handler calls `panic::begin_panic`. An abort build cannot recover a panic through this wrapper.
- `#[ostd::panic_handler]` replaces the default handler. The default prints a backtrace and aborts; selecting `unwind` alone does not change this policy. Asterinas likewise retains its own panic-on-oops policy.
- `panic::print_stack_trace()` prints the current guest stack's backtrace in either build. It does not unwind the stack or execute destructors.
- `panic::abort()` powers off the sandbox with a failure status through the vOSTD power interface. It does not return or unwind the current stack. Host-forced sandbox teardown also does not run guest destructors.

Recovery applies within a guest Rust call stack. It does not allow unwinding through host services, task switches, or virtual-interrupt entry boundaries. `make -C kernelet/poc panic-test` checks both strategies, including normal returns, panic payloads, destructors and sandbox termination.

<!-- TODO: Specify the Rust API exposed to kernelet kernels, including supported OSTD interfaces, behavioral contracts, and compatibility limits. -->
