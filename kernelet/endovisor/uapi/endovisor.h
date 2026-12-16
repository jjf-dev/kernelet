/* SPDX-License-Identifier: GPL-2.0 WITH Linux-syscall-note */
// The endovisor UAPI defines what host user space may ask of a Linux that runs kernelets.
// It has one device node, `/dev/endovisor`, and three kinds of descriptor:
//
// - The system descriptor, from `open("/dev/endovisor")`, registers kinds and creates sandboxes.
// - A sandbox descriptor, returned by `KLET_CREATE`, controls one sandbox.
//   Closing the last reference kills the sandbox and destroys it once it has exited.
//   KLET_MANAGE can retain a reference in the endovisor until KLET_RETIRE.
// - An exec descriptor, returned by `KLET_GET_VCPU_EXEC_FD`, starts one virtual CPU.
//   Executing it with `execveat` and `AT_EMPTY_PATH` makes the caller that virtual CPU's carrier.
//
// The descriptors support the ioctls defined below;
// a sandbox descriptor also supports `read`, `write`, and readiness notification.
// They return -1 with `errno` set on failure,
// and otherwise return what their comments specify, or zero when nothing is specified.
//
// An argument shown as `__u32` or `__s32` is passed by pointer, as the `_IOW` encoding specifies.
// Names follow one rule:
// operations on a kind name that object first (`KLET_KIND_REGISTER`);
// other operations are named for what they do
// (`KLET_GET_API_VERSION`, `KLET_KILL`, `KLET_SET_CONSOLE`, `KLET_GET_VCPU_EXEC_FD`).
//
// This header is shared by the endovisor and host programs such as `poc/holder.c`,
// which includes it with `-I endovisor/uapi`.
#ifndef _UAPI_LINUX_KLET_H
#define _UAPI_LINUX_KLET_H

#include <linux/ioctl.h>
#include <linux/types.h>

// Returned by `KLET_GET_API_VERSION`; a runtime refuses any other value.
#define KLET_API_VERSION 2

// The ioctl type byte is used by the endovisor.
// `0xEB` is unassigned in `Documentation/userspace-api/ioctl/ioctl-number.rst` at v6.12.
#define KLET_IOC 0xEB

#define KLET_NAME_LEN 32
#define KLET_MESSAGE_LEN 128
#define KLET_CMDLINE_MAX 4096

// ------------------------------------------------------------------
// The system descriptor
// ------------------------------------------------------------------

// The ioctl for querying the endovisor UAPI version.
//
// The ioctl takes no argument and returns `KLET_API_VERSION`.
// This operation cannot fail.
#define KLET_GET_API_VERSION _IO(KLET_IOC, 0x00)

// The ioctl for registering a new kernelet kind by providing a new image.
//
// `image_fd` is an open descriptor on a self-contained x86-64 PIE image (`ET_DYN`)
// holding the kernel proper and vOSTD, with no interpreter or external dependencies.
// Its loadable segments fix the relative layout of shared code and private data.
// Its only runtime relocations are `R_X86_64_RELATIVE` records targeting private data;
// shared pages need no runtime patches.
// `e_entry` identifies the `kernelet_entry_table` object, not an executable entry point.
// The endovisor validates the image and refuses incompatible files (`EINVAL`, `ENOEXEC`);
// it also refuses an image whose ABI version is not its own (`EPROTO`).
// It retains one copy of the shared pages for the kind's life.
// Each sandbox maps those pages at its own virtual address,
// receives fresh writable data, and relocates its pointers for that address.
//
// The name of the new kind is given in `name`, which `KLET_KIND_LIST` reports.
// This name must be unique among all registered kinds (`EEXIST` otherwise).
// Currently, `flags` must be zero (`EINVAL` otherwise).
//
// The ioctl returns the kind's identifier, a small non-negative integer.
//
// # Security
//
// An image is kernel code,
// so registering asks what loading a module asks (`EPERM` otherwise):
// `CAP_SYS_MODULE` in the initial user namespace
// and module loading not disabled (`kernel.modules_disabled`).
// Because images carry no signature,
// neither signature enforcement (`module.sig_enforce`) nor lockdown may be in force.
// The file is read as a module file is read,
// so that the host's security modules see it.
struct klet_kind_register {
	__s32 image_fd;
	__u32 flags; // must be 0 (`EINVAL`)
	char name[KLET_NAME_LEN]; // NUL-terminated
};
#define KLET_KIND_REGISTER _IOW(KLET_IOC, 0x01, struct klet_kind_register)

// The ioctl for listing registered kinds.
//
// The caller supplies an array of `capacity` entries at `kinds`.
// The endovisor fills in up to that many entries
// and sets `count` to the number of registered kinds.
// If `count` exceeds `capacity`, call again with a larger array.
//
// The ioctl returns zero on success.
struct klet_kind_info {
	__u32 id;
	__u32 nr_sandboxes; // sandboxes of this kind that exist now
	__u64 text_bytes; // the shared code's size
	char name[KLET_NAME_LEN];
};
struct klet_kind_list {
	__u64 kinds; // `struct klet_kind_info *`, user memory
	__u32 capacity; // entries available at `kinds`
	__u32 count; // out: kinds registered
};
#define KLET_KIND_LIST _IOWR(KLET_IOC, 0x02, struct klet_kind_list)

// The ioctl for unregistering a kind and returning its pages to Linux.
//
// The argument points to the kind's identifier.
// An unknown kind is refused with `ENOENT`;
// a kind with any sandbox still in existence is refused with `EBUSY`.
//
// The ioctl returns zero on success.
//
// # Security
//
// Unregistering requires the same rights as `KLET_KIND_REGISTER`.
#define KLET_KIND_UNREGISTER _IOW(KLET_IOC, 0x03, __u32)

// The ioctl for creating a sandbox of a registered kind.
//
// `kind` identifies the registered image (`ENOENT` for an unknown kind).
// `nr_vcpus` must be in the inclusive range from one through
// `min(image_max_vcpus, KLET_MAX_VCPUS)`.
// `memory_initial` is what the kernelet is given before it boots;
// `memory_max` is the ceiling for memory granted in response to the kernelet's own requests.
// Both are in bytes, rounded up to whole 2 MiB units.
// `max_tasks` bounds the kernelet's own tasks,
// each of which costs the host a kernelet stack.
// The command line at `cmdline`, of length `cmdline_len`,
// is passed to the kernel proper as a machine's boot loader would pass it.
// Currently, `flags` must be zero.
//
// The ioctl fails with `EINVAL` if `nr_vcpus` is out of range,
// `memory_initial` exceeds `memory_max`, `cmdline_len` exceeds `KLET_CMDLINE_MAX`,
// or `flags` is nonzero.
// It fails with `ENOSPC` if the endovisor's table of sandboxes is full.
//
// The ioctl returns the sandbox descriptor, marked close-on-exec.
// Nothing is allocated for the kernelet itself until its first carrier arrives.
//
// # Security
//
// The calling task's control group, on the unified (v2) hierarchy, becomes the sandbox's.
// Every later exec of one of its exec descriptors, and every `KLET_ATTACH_DEVICE`,
// must come from a task in that group.
// The root group is refused (`EPERM`).
// The calling thread's group leader is held, by a task reference,
// as the owner of every address space the kernelet will create,
// so that the memory controller charges their pages to this group.
//
// Creating needs no privilege beyond access to the device node:
// a sandbox can reach nothing its creator could not,
// since its memory is charged to the creator's group
// and the files it is given are files its creator opened.
//
// # Implementation limits
//
// The initial grant rounds up to a multiple of 2 MiB and must fit in
// `KLET_GRANT_MAX` (`EINVAL` otherwise).
#define KLET_GRANT_MAX (4ULL << 30)
struct klet_create {
	__u32 kind;
	__u32 nr_vcpus; // 1 through the smaller of the image and UAPI limits
	__u64 memory_initial;
	__u64 memory_max;
	__u64 max_tasks;
	__u64 cmdline; // `const char *`, user memory; need not be NUL-terminated
	__u32 cmdline_len;
	__u32 flags; // must be 0
};
#define KLET_MAX_VCPUS 64
#define KLET_CREATE _IOW(KLET_IOC, 0x04, struct klet_create)

// ------------------------------------------------------------------
// The sandbox descriptor
// ------------------------------------------------------------------

// Writing to a sandbox descriptor supplies console input to the guest.
// The holder can queue bytes from creation until teardown begins.
// A successful write returns the number of bytes queued, which may be a short count.
// If the queue is full, a blocking write waits interruptibly for space
// and a nonblocking write returns `EAGAIN`.
// Once teardown begins, writes fail with `EPIPE`.
// A zero-length write always returns zero.
// Poll for `POLLOUT` to wait for queue space and `POLLIN` to detect exit.

// The ioctl for obtaining a virtual CPU's exec descriptor.
//
// The argument points to the virtual CPU's index, `i`.
// The ioctl returns its exec descriptor, marked close-on-exec.
// It fails with `EINVAL` for an `i` beyond `nr_vcpus`,
// `EBUSY` for a virtual CPU already started,
// or `ESRCH` once the sandbox has been killed.
//
// The descriptor refers to a file that lives only in memory, one per virtual CPU.
// The endovisor identifies the sandbox and virtual CPU by the file's identity,
// not by its contents.
// Execute it with `execveat(fd, "", argv, envp, AT_EMPTY_PATH)`;
// the arguments and the environment are discarded.
// The process becomes the carrier of virtual CPU `i`, named `kernelet/<slot>/<i>`,
// where `slot` is the sandbox's index in the endovisor's table,
// given at `KLET_CREATE` and reported by `KLET_GET_STATS`.
//
// The sandbox starts at the first such exec,
// which loads the kind's image as this sandbox's instance
// and grants `memory_initial`, charged to the sandbox's control group.
// The kernelet boots when every virtual CPU's carrier has arrived,
// because a kernel that starts its other processors expects each of them to answer.
// Until then, `KLET_GET_STATS` reports the sandbox as `KLET_STATE_STARTING`.
// A holder that never starts one of its virtual CPUs has a sandbox that never boots;
// `KLET_KILL` ends it.
// A carrier that dies while the others are still arriving ends the sandbox,
// as any carrier's death does.
//
// # Security
//
// The file is owned by root and execute-only.
// The descriptor is an `O_PATH` descriptor, which `execveat` accepts;
// it cannot be used to read or write the file.
// A process that executes it is made non-dumpable.
//
// The exec is refused with `EPERM` unless the executing process
// is in the sandbox's control group and has no-new-privileges set,
// which guarantees that it gains nothing by the exec.
// It fails with `EBUSY` if this virtual CPU has already been started,
// by this descriptor or by another copy of it,
// and with `ESRCH` if the sandbox has been killed.
#define KLET_GET_VCPU_EXEC_FD _IOW(KLET_IOC, 0x10, __u32)

// The ioctl for attaching a virtio device backed by an open file.
//
// `type` selects the device type, and `fd` is a file the caller opened.
// The endovisor takes its own reference to the file;
// the caller may close `fd` afterwards.
// Attaching is legal until the sandbox starts (`EBUSY` after).
//
// The ioctl returns the device's index,
// which the kernelet sees as the order of devices on its command line.
//
// # Security
//
// The calling task must be in the sandbox's control group (`EPERM` otherwise).
// The device is backed by a file the caller opened under its own permissions.
//
// # Implementation limits
//
// The endovisor has no devices, so this ioctl fails with `EOPNOTSUPP`.
enum klet_device_type {
	KLET_DEVICE_BLOCK = 1, // `fd`: a regular file or a block device
	KLET_DEVICE_NET = 2, // `fd`: a TAP interface
};
#define KLET_DEVICE_READONLY 0x1
struct klet_device {
	__u32 type; // `enum klet_device_type`
	__s32 fd;
	__u32 flags; // `KLET_DEVICE_*`
	__u32 pad; // must be 0
};
#define KLET_ATTACH_DEVICE _IOW(KLET_IOC, 0x11, struct klet_device)

// The ioctls for selecting the sandbox's console and kernel log outputs.
//
// Pass a pointer to a writable file descriptor (a read-only or invalid fd yields `EBADF`).
// The endovisor takes its own reference, so the caller may close the fd on success.
// These calls return zero on success and allow replacement until the first carrier starts.
// A sandbox that has started or is being torn down yields `EBUSY`.
//
// `KLET_SET_CONSOLE` sends guest console bytes to the file as output.
// It adds no delimiters between writes.
// `KLET_SET_LOG` appends a newline to each guest kernel log record.
// The endovisor queues both outputs for a host worker.
// `KLET_GET_STATS` counts writes dropped when either output ring is full.
// A stream without a configured file goes to the host kernel log, prefixed `kernelet:`.
#define KLET_SET_CONSOLE _IOW(KLET_IOC, 0x12, __s32)
#define KLET_SET_LOG _IOW(KLET_IOC, 0x13, __s32)

// The ioctl for supplying the sandbox's immutable boot archive.
//
// Pass a pointer to a signed 32-bit fd for a readable regular file.
// The endovisor copies from offset zero and preserves the file offset.
// Keep the source stable during the copy.
// On success the caller may close or modify the source.
// The sandbox retains the copied bytes until replacement or teardown.
//
// Returns zero on success.
// An invalid or unreadable fd yields `EBADF`.
// An empty or nonregular file yields `EINVAL`.
// A file larger than `KLET_INITRAMFS_MAX` yields `EFBIG`.
// An early end of file yields `EIO`.
// A concurrent replacement, the first carrier's arrival, or teardown yields `EBUSY`.
// Allocation, read, and user-pointer errors propagate to the caller.
// A failed replacement preserves the previous archive.
#define KLET_INITRAMFS_MAX (1U << 30)
#define KLET_SET_INITRAMFS _IOW(KLET_IOC, 0x18, __s32)

// The ioctl for marking a kernelet dying and recording the reason.
//
// The argument points to the caller's reason, which the exit status carries.
// It must be below `0x80000000`;
// values with the high bit set are reserved for the endovisor and refused with `EINVAL`.
//
// The ioctl returns zero without waiting for the carriers to stop.
// Stopping is asynchronous; `read` waits for completion and reports the exit reason.
// A sandbox that has no carrier exits at once.
// The operation is idempotent: a second kill changes nothing.
//
// Closing the last copy of the sandbox descriptor also requests termination.
// The endovisor releases the sandbox's remaining memory, mappings, and records
// once both its last descriptor is closed and every carrier has stopped.
// Closing an exited sandbox releases those resources;
// closing a live sandbox arranges cleanup after exit without waiting for its carriers.
// Copies made with `dup` or inherited through `fork` keep the descriptor alive
// until they too are closed.
//
// # Security
//
// Automatic cleanup releases a crashed holder's sandbox
// once no other process holds a copy of its descriptor.
#define KLET_KILL _IOW(KLET_IOC, 0x15, __u32)

// The exit record returned by `read` on a sandbox descriptor.
//
// After a termination request, the sandbox exits when every carrier is gone;
// if it has no carriers, it exits immediately.
// A blocking `read` waits interruptibly for that state;
// with `O_NONBLOCK`, it fails with `EAGAIN` until the sandbox has exited.
// A caught signal can interrupt the wait with `EINTR`.
//
// A read buffer must hold at least one `struct klet_exit` (`EINVAL` otherwise).
// A successful read copies one complete record and returns its size in bytes.
// A zero-length read returns zero immediately.
// An invalid destination fails with `EFAULT`.
// Reads do not consume the record: repeated reads return the same result.
// The descriptor is not seekable (`ESPIPE` from `lseek`).
//
// `poll`, `select`, and `epoll` report readability once the sandbox has exited.
// `poll` reports `POLLIN | POLLRDNORM`; readiness persists after a read.
// After readiness notification, either `read` or `KLET_GET_STATS` retrieves the exit record.
// `how` identifies which of three things ended the sandbox:
//
// - `KLET_END_EXITED`: `code` is the kernel proper's exit code.
// - `KLET_END_PANICKED`: `message` is the panic message.
// - `KLET_END_KILLED`: `reason` is the caller's reason from `KLET_KILL`,
//   `KLET_KILLED_REQUESTED` if the last copy of the sandbox descriptor closed,
//   or another `KLET_KILLED_*` reason if the endovisor killed it.
//
// `message` is empty when there is no panic message.
//
// # Implementation limits
//
// The endovisor reports a panic as `KLET_END_EXITED`, as a power-off, with no message.
// Of the endovisor's own reasons, it detects only `KLET_KILLED_CARRIER_LOST`.
enum klet_end {
	KLET_END_EXITED = 1, // the kernel proper powered off
	KLET_END_PANICKED = 2, // a panic nothing in it caught
	KLET_END_KILLED = 3, // the host decided
};
// The endovisor reserves the high bit for its own termination reasons.
#define KLET_KILL_REASON_RESERVED 0x80000000u
#define KLET_KILLED_PROXY_EXITED \
	0x80000005u // the monitored host PID proxy exited
#define KLET_KILLED_REQUESTED \
	0x80000000u // the last copy of the descriptor closed
#define KLET_KILLED_CARRIER_LOST \
	0x80000001u // a carrier died: `SIGKILL`, the OOM killer
#define KLET_KILLED_FAULT 0x80000002u // a fault in kernelet code
#define KLET_KILLED_STACK 0x80000003u // a kernelet stack nearly exhausted
#define KLET_KILLED_HOST_COUNT \
	0x80000004u // reserved for compatibility, never reported
struct klet_exit {
	__u32 how; // `enum klet_end`
	__s32 code;
	__u32 reason;
	__u32 pad;
	char message[KLET_MESSAGE_LEN];
};

// The ioctl for reading a sandbox's state, exit record, counters, and virtual CPU statistics.
//
// The caller supplies an array of `capacity` rows at `vcpus`.
// The endovisor sets `nr_vcpus` to the sandbox's number of virtual CPUs
// and fills in `min(capacity, nr_vcpus)` rows.
// It also reports the sandbox's `slot`, `state`, counters, and `exit` record.
// `exit` is zero until `state` is `KLET_STATE_EXITED`;
// it then holds the same final record as `read`, without blocking.
// The rows let a tool find the sandbox's carriers without walking its control group;
// `pid` is the process identifier that `taskset` and `chrt` take.
//
// The ioctl returns zero on success.
enum klet_state {
	KLET_STATE_CREATED = 1, // no carrier yet
	KLET_STATE_STARTING = 2, // some carriers have arrived
	KLET_STATE_RUNNING = 3,
	KLET_STATE_DYING = 4, // marked; carriers being stopped
	KLET_STATE_EXITED = 5, // no carrier of the sandbox is left
};
enum klet_vcpu_state {
	KLET_VCPU_UNSTARTED = 0, // its exec descriptor has not been executed
	KLET_VCPU_WAITING =
		1, // arrived; waiting for the others, or for `vcpu_boot`
	KLET_VCPU_RUNNING = 2,
	KLET_VCPU_GONE = 3,
};
struct klet_vcpu_stat {
	__s32 pid; // the carrier's process identifier, 0 if unstarted
	__u32 state; // `enum klet_vcpu_state`
	__u64 run_ns; // time the carrier has run
	__u64 stolen_ns; // time it was runnable but not running
};
struct klet_stats {
	__u32 state; // `enum klet_state`
	__u32 nr_vcpus; // out
	__u64 memory_granted; // bytes
	__u64 service_calls;
	__u64 virqs_raised;
	__u64 log_dropped;
	__u64 vcpus; // `struct klet_vcpu_stat *`, user memory
	__u32 capacity; // rows available at `vcpus`
	__u32 slot; // out: the sandbox's index in the endovisor's table; names its carriers
	struct klet_exit exit; // out: final exit record, zero before exit
};
#define KLET_GET_STATS _IOWR(KLET_IOC, 0x17, struct klet_stats)

// The runtime chooses a fresh opaque 16-byte key with at least one nonzero byte.
struct klet_instance_id {
	__u8 bytes[16];
};
struct klet_manage {
	struct klet_instance_id id;
	__s32 control_fd; // connected Unix stream socket for lifecycle and keepalive
	__s32 io_fd; // distinct connected Unix stream socket for stdio and terminal changes
	__s32 proxy_pidfd; // process pidfd for the runtime's host PID proxy
	__u32 reserved; // must be zero
};

// Retains a sandbox under a persisted instance key before any vCPU exec descriptor is issued.
//
// The runtime provides two connected Unix stream sockets for the temporary guest transport.
// After success, it may close both descriptors and its proxy pidfd.
// The endovisor monitors that process and stops the sandbox when it exits.
// Call this before `KLET_GET_VCPU_EXEC_FD`.
// The ioctl returns zero on success.
// It returns `EBUSY` if a vCPU exec descriptor has been issued,
// the sandbox is already managed, or shutdown has started.
// It returns `EEXIST` for a key collision and `ESRCH` for an already terminated proxy.
// A closed descriptor yields `EBADF` and a non-socket stream descriptor yields `ENOTSOCK`.
// A zero key, nonzero `reserved`, invalid or thread-only pidfd, unsupported socket type or state,
// or two descriptors referring to the same socket yields `EINVAL`.
//
// # Security
//
// Requires `CAP_SYS_ADMIN` in the initial user namespace.
#define KLET_MANAGE _IOW(KLET_IOC, 0x19, struct klet_manage)

// Reopens the managed sandbox identified by `id` on the system descriptor.
//
// The ioctl returns a close-on-exec sandbox descriptor, or `ENOENT` after retirement.
//
// # Security
//
// Requires `CAP_SYS_ADMIN` in the initial user namespace.
#define KLET_REOPEN _IOW(KLET_IOC, 0x05, struct klet_instance_id)

// Retires an exited sandbox on its descriptor.
//
// The ioctl removes the key and releases the endovisor's retained reference.
// The last open reference releases the remaining resources.
// The ioctl returns zero on success, `EBUSY` while live, or `ENOENT` when an exited
// sandbox has no retained reference, including after a previous retirement.
//
// # Security
//
// Requires `CAP_SYS_ADMIN` in the initial user namespace.
#define KLET_RETIRE _IO(KLET_IOC, 0x1a)

#endif // `_UAPI_LINUX_KLET_H`
