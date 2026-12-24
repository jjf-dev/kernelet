# Threat model and trust boundaries

Suppose a tenant's program finds a bug in its kernel's file system and takes control of the kernel proper. It can now ask vOSTD to change the mappings of any process the kernel serves. What keeps it from mapping a page of another tenant's private memory?

**The unit of isolation is the sandbox.** Even in this case, the host must keep its own memory and the resources of other sandboxes out of reach, except for access the operator has explicitly granted. It must also be able to take a processor back and reclaim the sandbox's resources when the kernel proper stops cooperating. Protecting processes inside a sandbox from their own kernel is outside this model.

## Who has to be trusted?

The [two layers of a kernelet](why-a-kernel-of-your-own.md#a-kernel-in-two-layers) run in the same processor mode as Linux. The trust boundary runs *through* the kernelet, between the kernel proper and vOSTD.

| Component | What the design assumes |
|---|---|
| Tenant programs | They can supply hostile inputs and run arbitrary user-mode code. |
| Kernel proper | It can do anything expressible in safe Rust through the interfaces available to it. Its logic can be wrong or malicious. |
| vOSTD | Its safe interfaces must preserve memory safety and confine the kernel proper to its sandbox for every such caller. |
| Linux and the endovisor | They must enforce the sandbox's resource limits, serve requests safely and retain control over termination. |
| Operator and build chain | The operator controls host configuration and [which images may run](../design/the-endovisor-uapi.md#why-it-is-shaped-so). Isolation depends on the compiler and on the soundness of the libraries linked into the image. |

The **trusted computing base** consists of the software we rely on for isolation. It includes vOSTD, Linux, the endovisor, the compiler and the `unsafe` code in linked libraries. The operator must ensure that the kernel proper uses only safe Rust and that no dependency exposes a safe way around vOSTD. This is why the operator controls the build. Checking an image's file format alone cannot establish either condition.

## What can vOSTD assume about a caller?

**The kernel proper is untrusted, but constrained by safe Rust.** The isolation argument must hold for every sequence of calls the safe interfaces allow, including concurrent calls from different virtual CPUs.

Consider the page the tenant wants to map. The kernel proper must give vOSTD a `UFrame`, a handle to a physical frame that may be mapped into user space. Safe Rust prevents the caller from filling in the handle's private fields. vOSTD must ensure that every way of obtaining such a handle leads to a live frame in the sandbox's grant. The [page table adapter](../design/tenant-memory-on-linux-page-tables.md#the-four-edits) accepts only these frames as leaves. It keeps table frames in a separate type and restricts writes to the user entries.

The same caller can pass an arbitrary integer as an address or length. The trusted code must check the whole range, including whether computing its end would overflow. A check in the kernel proper's system call handler cannot establish that condition for vOSTD. The kernel proper can call vOSTD directly.

There is a similar distinction when *removing* a mapping. Safe Rust lets the caller skip an explicit flush, abandon an operation or use `core::mem::forget` to skip a destructor. If a frame is to be reused, trusted code must first make sure that accesses through the old mapping have ended. vOSTD clears the entry, asks Linux to flush cached translations and [vOSTD waits for copies already in progress](../design/what-vostd-adds-on-top.md#freeing-a-frame-a-copy-may-be-reading) before dropping the mapping's reference. Other mappings can still hold their own references.

## What if the kernel never returns?

Safe Rust allows an infinite loop. The host has to [take the processor back](../endovisor/carrier-scheduling.md#1-scheduling-isolation) even if the kernel proper never yields. When the operator [stops a kernelet](../design/stopping-a-kernelet.md), the endovisor stops its carriers and reclaims the resources it recorded, without running a destructor in the image.

## Limits of the model and the prototype

The model excludes side channels, such as learning another tenant's data from timing or speculative execution.

Keeping the host running is a design goal that the prototype only partly meets. As [Two stacks](../design/two-stacks.md#where-the-stacks-come-from) explains, unbounded recursion in safe Rust can exhaust the kernel stack and halt the host. The teaching kernels avoid recursion, but safe Rust alone gives no such guarantee.

<div class="recap">

**Recap.** When reviewing a safe vOSTD interface, ask what keeps the host and other sandboxes safe if the kernel proper makes any call the types allow and then never calls again.

</div>
