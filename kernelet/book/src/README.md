# How to read this book

**Building Kernelets on Linux** explains the design and implementation of the **kernelet**: a complete OS kernel that runs *inside* another kernel, and does so *safely*.

The book is organized around an introduction, system design, and the interfaces exposed by the three main components:

| Part | What it covers |
|---|---|
| [Introduction](introduction/README.md) | Motivation, terminology, the threat model, and the Hello World kernel |
| [Design](design/README.md) | The accepted design and implementation, including mechanisms that require several components to cooperate |
| [Endovisor](endovisor/README.md) | Carrier scheduling, the UAPI exposed to host programs and the host services exposed to vOSTD |
| [runkl](runkl/README.md) | The command-line interface exposed to users |
| [vOSTD](vostd/README.md) | The Rust API exposed to kernelet kernel code |

[Design proposals](design/proposals/README.md) live within Design. They develop and review optimizations, alternatives, and new material. A proposal is not a promise about the accepted design or the implementation's behavior. Accepted proposals are incorporated into the relevant chapters and, where applicable, the implementation. Declined or withdrawn proposals remain available with the reasons for the decision.

Start with [Why a kernel of your own](introduction/why-a-kernel-of-your-own.md) for the motivation. [Threat model and trust boundaries](introduction/threat-model.md) explains which parts of a kernelet the host trusts. Read [The first kernel we will run](introduction/the-first-kernel-we-will-run.md) before moving on to [System design](design/README.md). To suggest a change, read [Contributing a design proposal](design/proposals/README.md) and use the [proposal template](design/proposals/template.md). Each proposal's title and filename begin with its original submission date, such as `2026-10-27 Improve syscall performance` and `2026-10-27-improve-syscall-performance.md`.

To build and boot the example kernel, follow [Building and running](https://github.com/TongmingLAIC/kernelet/blob/main/kernelet/README.md#building-and-running).

## Design explanations and interface specifications

**Design explains how and why the system works:** principles, tradeoffs, implementation mechanisms, and cooperation between components. Its UAPI and ABI chapters explain interface design through selected details and simplified examples; they are not complete specifications.

**Endovisor, runkl, and vOSTD define the interfaces each component exposes.** Their API references and specifications state the contract: operations, types, behavior, errors, caller requirements, and compatibility limits, including binary layouts and calling conventions for ABIs. These specifications stand on their own; design chapters provide supporting rationale.

## Who this is for

The book assumes three things: what one operating-systems course teaches, the ability to read C, and a fair command of Rust. From the course you know what a process is, what virtual memory and a page table are, what a system call does, and what an interrupt and a context switch are, in the abstract.

It assumes nothing about the Linux source. Background knowledge beyond the course, whether about Linux, ELF, compiler behavior or processor details, is explained the first time it is needed in a **background box**. Each box begins with a subject and a topic, such as **Linux: control groups** or **ELF: relocations**. It explains the concept, the names used for it in the relevant code or format, and why it matters to the kernelet design.

<div class="background">

**Linux: control groups.** A control group is a set of tasks that Linux accounts and limits together. The host runtime puts a sandbox's carrier tasks in one group so that Linux can account for their resource use together.

</div>

If you already know a box's topic, you can continue with the main text. The same box style is used for every subject; the label tells you which background knowledge it introduces.

## Code excerpts

Source paths in code captions are relative to `kernelet/`. Design proposals may also show proposed code; they must distinguish it from code already in the implementation.

A caption under each excerpt names the file it comes from and, for a simplified excerpt, the functions it shows, like this:

*Simplified from `endovisor/switch.S`: `klet_switch`.*

The caption's first word says how the block differs from the file. "Simplified" means that logging, counters, error paths and comments have been cut so that the mechanism fits on the page. "Unchanged" means that the block is copied from the file verbatim.

## The Accepted Design chapters

Each chapter uses only what the ones before it have built.

The terminology used below is introduced in [Why a kernel of your own](introduction/why-a-kernel-of-your-own.md#the-words). [The first kernel we will run](introduction/the-first-kernel-we-will-run.md) walks through the hundred-line example kernel used by the design chapters.

- [System design](design/README.md) introduces the scope and reading order of the design chapters.
- [The endovisor UAPI](design/the-endovisor-uapi.md), its user-space interface, is what a program on the host may ask of the endovisor: the image as a file, the device node and its descriptors, and how user space creates the carriers.
- [The kernelet ABI](design/the-kernelet-abi.md), its binary interface, is how a kernelet talks to its host from the inside: the tables passed between host and kernelet, the grant, and the first services.
- [Carrier hooks and patch overview](design/carrier-hooks.md) covers syscall entry, return to user mode and interrupt return to guest kernel code.
- [Carriers](design/carriers.md) puts a kernelet on the Linux tasks it runs on.
- [Two stacks](design/two-stacks.md) is how a kernelet keeps its own stacks on a Linux task.
- [Into user mode and back](design/into-user-mode-and-back.md) is the round trip of a system call, after which the hundred-line kernel prints its greeting.
- [Tasks and virtual CPUs](design/tasks-and-virtual-cpus.md) gives the kernelet its own tasks and its own scheduler.
- [Virtual interrupts](design/virtual-interrupts.md) gives it a timer.
- [Sharing a processor politely](design/sharing-a-processor-politely.md) explains how a spinning vCPU can help a preempted lock holder run again.
- [Stopping a kernelet](design/stopping-a-kernelet.md) removes it, even when it will not cooperate.
- [Delegating tenant memory to vOSTD](design/tenant-memory-on-linux-page-tables.md) explains how Linux manages the hardware context while vOSTD owns the user mappings.
- [What vOSTD adds on top](design/what-vostd-adds-on-top.md) is the bookkeeping that keeps that arrangement memory-safe, or *sound*, as introduced in [Why a kernel of your own](introduction/why-a-kernel-of-your-own.md#a-kernel-in-two-layers).
- [What it costs](design/what-it-costs.md) gives the numbers.

The design builds up to two questions. How can a tenant [use hardware translation inside a Linux address space](design/tenant-memory-on-linux-page-tables.md)? How does [vOSTD keep that arrangement sound](design/what-vostd-adds-on-top.md)?

## Conventions

The book uses the following conventions.

- Link to a chapter or section by name or topic. Let mdBook number the chapters.
- The [introductory word table](introduction/why-a-kernel-of-your-own.md#the-words) defines the main terms and links to the chapters that explain them in detail.
- Linux functions are linked to the version 6.12 source on `elixir.bootlin.com` the first time they are named, so that you can read the real code.
- Most figures are diagrams written as text in the page source; a few are drawings.
- Comparison sections, such as **Kata comparison**, focus on differences. When behavior is the same, state that briefly instead of repeating the shared behavior. Explain only the differences and their consequences, with source links where needed.
