# vOSTD mm

The endovisor maps a fixed grant of Linux pages into one contiguous kernel virtual address range. In `mod.rs`, a sandbox physical address (`Paddr`) is the virtual address of the same byte in that range. The [frame allocator](frame/README.md) and [Rust heap](heap/README.md) share the grant. Consecutive sandbox pages can have unrelated host physical addresses (`HostPaddr`).

`backend.rs` creates, activates, flushes and retires delegated Linux address spaces. The [page table adapter](page_table/README.md) uses OSTD's nodes and cursors to edit user mappings directly. Linux owns the kernel entries and invalidates cached translations. `io.rs` walks the intended space under a guest read guard and copies through each frame's direct-map alias.
