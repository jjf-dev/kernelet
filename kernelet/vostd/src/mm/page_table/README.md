# Delegated user page tables

Linux lends vOSTD access to the user entries of one hardware PML4. The Linux software page table has no user mappings. Each occupied user entry owns a grant-backed PUD. `mod.rs` converts between full addresses and offsets in that 512 GiB subtree. Only full user addresses go to Linux for invalidation.

`common.rs`, `node/` and `cursor/` link to the native OSTD sources. `UserPtConfig` translates grant addresses to hardware addresses for table links and leaves. The x86 entry implementation in `../../arch/entry.rs` is shared too. An inaccessible leaf retains its frame and contributes to the node's child count.

The public cursor in `../vm_space.rs` holds the range reservation across calls. Native walks take the space's table lock shared. Removal takes it exclusively while unlinking nodes. It releases the lock before flushing the owning mm and waiting for the lockless copies in `../rcu.rs`. An aligned 2 MiB removal detaches a whole leaf table. A partial removal retains at most 64 leaf references per batch. Neither path needs free grant pages to reclaim memory.

Fault-around batches use an L1 cursor per table. Fork stages up to 32 cloned references at a time and releases the source node lock before acquiring destination locks. A full-space unmap detaches up to 256 PUDs and drains the whole tree in one batch.
