# Delegated user page tables

Linux lends vOSTD access to the user entries of one hardware PML4. The Linux software page table has no user mappings. Each occupied user entry owns a grant-backed PUD. `mod.rs` converts between full addresses and offsets in that 512 GiB subtree. Only full user addresses go to Linux for invalidation.

`common.rs`, `node/` and `cursor/` link to the native OSTD sources. Private helpers in `mod.rs` translate addresses for table links. `UserPtConfig` translates addresses for mapped frames. The x86 entry implementation in `../../arch/entry.rs` is shared too. An inaccessible leaf retains its frame and contributes to the node's child count.

The public cursor in `../vm_space.rs` holds the range reservation across calls. Native walks take the space's table lock shared. Removal takes it exclusively while unlinking nodes. It releases the lock before flushing the owning mm and waiting for the lockless copies in `../rcu.rs`. An aligned 2 MiB removal detaches a whole leaf table. A partial removal retains at most 64 leaf references per batch. Neither path needs free grant pages to reclaim memory.

Fault-around and fork lock an existing L1 once per batch and operate on its OSTD entries. A native cursor allocates a missing path only for a nonempty batch. Fork stages up to 32 cloned references at a time, write-protects only writable leaves and releases the source node lock before acquiring destination locks. Partial removal skips holes and checks ancestors only when the L1 becomes empty. A full-space unmap detaches up to 256 PUDs and drains the whole tree in one batch.
