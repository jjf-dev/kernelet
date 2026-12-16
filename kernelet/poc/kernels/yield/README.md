# Host preemption during guest computation

The tenant requests a long computation. The guest holds a preemption guard
throughout the mixer and makes no host calls in its loop. A Linux process
pinned to the same CPU reports progress and computes an independent checksum.

`make -C poc yield` runs the same computation under `preempt=none`,
`preempt=voluntary` and `preempt=full`. Each boot checks the active model,
the competitor's progress, the carrier's off-CPU time, the checksum and clean
teardown. Only the first two modes should need the host yield stub.
See [Sharing a processor politely](../../../book/src/design/sharing-a-processor-politely.md).

## Files

| file | what it is |
|---|---|
| `src/lib.rs` | the kernel proper and its computation |
| `yield.S` | the tenant program: ask for the computation, then exit |
| `Cargo.toml` | the crate (`yieldk`) |
