# runkl: an OCI runtime for Asterinas kernelets

## Goals

`runkl` is a proposed Linux host runtime for running OCI workloads inside an Asterinas kernelet. A caller can create a container from a bundle, inspect its state, and start the application later. The compatibility target is the Linux lifecycle in OCI Runtime Specification v1.3.0 and runc v1.3.0 commands for launching and monitoring noninteractive applications and interactive terminals through containerd, Docker Engine, and Podman. Namespace and backend requirements that remain unresolved are identified below. The [limitations index](limitation.md) collects current omissions and temporary behavior.

## OCI Runtime Specification

### The bundle and its configuration

<div class="background">

**OCI: bundles and runtimes.** The Open Container Initiative defines separate formats for distributing an image and for running an unpacked workload. An OCI runtime takes a local *runtime bundle* as input. On Linux it contains a top-level `config.json` and identifies an existing root filesystem directory through `root.path`. A caller such as a container manager prepares the bundle. The container manager pulls registry images and unpacks their layers before invoking the runtime. [OCI filesystem bundle](https://github.com/opencontainers/runtime-spec/blob/v1.3.0/bundle.md)

</div>

The example bundle runs a statically linked server, `/bin/server`. It reads `MODE` at startup and handles `SIGTERM` before exiting. Its read-only root filesystem includes a writable host bind mount at `/data`.

```text
/bundles/demo/
├── config.json
└── rootfs/
    ├── bin/server
    ├── data/
    └── dev/
```

The comments below explain the example. The on-disk `config.json` contains plain JSON.

```jsonc
{
  "ociVersion": "1.3.0",
  // The runtime resolves this path to /bundles/demo/rootfs on the host.
  "root": { "path": "rootfs", "readonly": true },
  "mounts": [
    // /data stays writable on the read-only root. Writes go to /srv/demo/data on the host.
    { "destination": "/data", "type": "bind", "source": "/srv/demo/data", "options": ["bind", "rw"] }
  ],
  "process": {
    // The server uses separate stdin, stdout, and stderr. A value of true requests a pseudoterminal.
    "terminal": false,
    "user": { "uid": 1000, "gid": 1000 },
    // The runtime resolves the program and working directory inside the container root.
    "args": ["/bin/server", "--foreground"],
    "env": ["MODE=test"],
    "cwd": "/"
  },
  "linux": {
    // The bundle requests private mount and PID namespaces for the container.
    "namespaces": [{ "type": "mount" }, { "type": "pid" }]
  },
  "hooks": {
    // During create, this host program reads OCI state on stdin and writes it to the system log.
    "createRuntime": [{ "path": "/usr/bin/logger", "args": ["logger", "-t", "demo"] }]
  }
}
```

The example assumes that `/srv/demo/data` exists on the host and is writable by UID 1000, and that `/usr/bin/logger` is installed on the host. The runtime applies mounts in the listed order, sets up the required Linux `/dev` symlinks, and includes any caller-supplied annotations in OCI state.

### Lifecycle and hooks

OCI defines the runtime's create, query state, start, kill, and delete operations. [OCI runtime and lifecycle](https://github.com/opencontainers/runtime-spec/blob/v1.3.0/runtime.md)

[![OCI lifecycle from create to delete, including hook ordering, early exit before start, signaling, and state queries.](../images/runkl-oci-lifecycle.svg)](../images/runkl-oci-lifecycle.svg)

The diagram shows the OCI requirements; [runkl compatibility](oci-compatibility.md) defines the deliberate adaptations.

The [compatibility contract](oci-compatibility.md#lifecycle-and-process-identity) defines operation results and state fields. Its [hook contract](oci-compatibility.md#lifecycle-hooks) specifies execution environments, ordering and failure handling. The example below shows how a caller uses those operations; the runtime flow later explains how the components implement them.

### From create to delete

```sh
runkl create --bundle /bundles/demo demo
runkl state demo
```

```json
{"ociVersion":"1.3.0","id":"demo","status":"created","pid":4120,"bundle":"/bundles/demo"}
```

```sh
# The caller can instead create and start another container in one command.
runkl run --detach --bundle /bundles/demo demo-run
```

<details>
<summary>Lifecycle behavior and restart semantics</summary>

The caller supplies the bundle path and chooses the container ID `demo`. This example shows the target behavior for the bundle above.

The state output above shows `demo` immediately after `create`, with an illustrative PID. The alternative `run --detach` command creates and starts `demo-run`, then returns after startup; the caller later invokes `delete` to clean it up.

The caller then runs `runkl start demo` to release the prepared process. Once the server reports that its TERM handler is installed, the caller can issue `runkl kill demo TERM`. The command returns when signal delivery is accepted. After the server exits, `runkl state demo` reports `stopped` and `"pid": 0`, following runc v1.3.0. The caller can then run `runkl delete demo` and reuse the OCI container ID. An ordinary delete while the server is still running fails. [runc state output](https://github.com/opencontainers/runc/blob/v1.3.0/state.go#L35-L59)

OCI allows `start` only in the `created` state. Docker can nevertheless restart a stopped container because Docker retains its own container record, removes the exited task, and creates a new task for the next run. Each run has its own OCI lifecycle. [Docker task cleanup](https://github.com/moby/moby/blob/v28.5.2/daemon/monitor.go#L55-L72) · [Docker task creation](https://github.com/moby/moby/blob/v28.5.2/daemon/start.go#L197-L239)

</details>

## runkl design

### Architecture

The common integration uses one `runkl` executable. Docker Engine and standalone containerd reach it through `containerd-shim-runc-v2`; Podman uses conmon to launch and monitor the workload. A dedicated Kernelet shim is an alternative for containerd. Both paths use the same host code to manage the sandbox.

[![Layered architecture of two kernelet sandboxes sharing a Linux host. Each sandbox has separate carriers, an Asterinas kernel, a guest agent, and workload processes.](../images/runkl-architecture.svg)](../images/runkl-architecture.svg)

The endovisor owns each sandbox and Linux schedules its *carriers*, one host task per virtual CPU. Inside the sandbox, the host-supplied Asterinas kernel schedules the workload, and a runtime-supplied guest agent prepares and supervises it independently of the workload bundle.

Each host CLI invocation is short-lived. It contacts a persistent PID proxy through a Unix socket; the proxy and guest agent exchange lifecycle messages and workload I/O. Their target transport is TypedIO vsock or VirtIO vsock. A separate filesystem backend exposes the root and mount sources to Asterinas. The operation flow below describes these control and data paths.

**Isolation boundary.** The kernelet provides a VM-like boundary between the guest and the host or other sandboxes. The guest agent and workload are inside that same boundary. The runtime does not add a special process marker to protect the agent from a workload with sufficient guest credentials, and it does not reject `CAP_SYS_PTRACE` solely for agent isolation. Ordinary Asterinas process and procfs permission checks still apply. Exec completion is tracked separately so a child killed before exec cannot be reported as successfully started.

[![The CLI launches the PID proxy, which forwards start, signal, and I/O requests to the guest agent. The agent reports workload exit, and the shared host runtime records the result and wakes waiters.](../images/runkl-guest-protocol.svg)](../images/runkl-guest-protocol.svg)

The diagram follows one container across separate CLI invocations. Input and output proceed independently: stdin reaches the child through the proxy and agent, while stdout and stderr return to their respective host endpoints. The exit notification originates in the guest.

### Why a PID proxy?

Host monitors need a Linux PID whose signal and exit behavior represents the initial guest workload.

A carrier PID cannot provide this process identity: one carrier can run several tenant threads, and a tenant task can move between vCPUs. A host signal or namespace lookup using a carrier PID targets that Linux carrier. The proxy separates the host identity expected by the CLI from the handle identifying the process inside Asterinas. [Carriers and tenant threads](../design/tasks-and-virtual-cpus.md#one-carrier-many-threads)

The proxy's PID is the stable host identity written to the pidfile and reported in OCI state. It has its own host process group for manager signaling. The agent retains the corresponding guest identity, whose namespace view is defined by the [PID namespace design](pid-namespaces.md).

Workload exit and sandbox teardown have different lifetimes. The shared host runtime records the guest exit result independently of the process that receives it: a proxy exits so its host monitor can reap it, while a dedicated shim continues serving requests. The endovisor monitors the proxy through a pidfd and retains the sandbox until explicit retirement. The [exit and delete flow](#exit-and-delete-retain-the-result-then-reclaim-resources) defines the ordering and ownership; [manager integration](#integration-and-code-organization) explains why the two host interfaces differ.

The runtime uses the following names consistently in the pseudocode:

| Identifier | Pseudocode name | Object and use |
|---|---|---|
| OCI container ID | `oci_container_id` | The caller names a container, and each CLI invocation looks up its saved container record under this ID. The caller can reuse the name after deletion. |
| Sandbox instance ID | `saved_instance_key` | The bridge generates a 16-byte key and saves it in the private instance directory before sandbox creation. The endovisor registers it with `KLET_MANAGE` so a later command can reopen the exact sandbox. |
| Host proxy PID | `host_proxy_pid` | Host monitors use this Linux PID to signal and reap the proxy representing the initial workload. The CLI reports it through the pidfile and OCI state. |
| Guest process handle | `guest_process_handle` | The design uses a process handle when describing start and signal requests. In the initial single-process protocol, a private control stream identifies the one workload prepared by that agent. |
| Guest process PID | `guest_process_pid` | The agent uses this Asterinas PID for guest `kill` and `wait4` calls, resolving it from the guest process handle. |
| Host carrier PID | `carrier_host_pid[vcpu_index]` | The create CLI obtains this Linux PID from `fork` in the parent; the child becomes the carrier for the indexed vCPU. |

<details>
<summary>Index, pidfd, and API field names</summary>

`vcpu_index` is a zero-based index within one sandbox. `host_proxy_pidfd` is a host process descriptor. The bridge passes the persisted key in `klet_manage.id` and the proxy pidfd in `klet_manage.proxy_pidfd`. OCI `state.id` and `state.pid` retain their standard meanings.

</details>

### Accessing the bundle's filesystem

The host supplies the Asterinas kernel; the bundle supplies the application's filesystem and program. The host runtime prepares filesystem sources, an endovisor backend transports access, and an Asterinas driver exposes them to the guest agent. The agent then constructs the workload's root and mounts.

For the example bundle, the read-only root and writable `/data` are separate mounts. Making `/data/result` update `/srv/demo/data/result` requires the sharing backend; copying the source into a guest image cannot provide that effect. The [filesystem backend design](host-bind-mounts.md) owns backend selection, mount semantics and resource lifetime. [Cgroup mounts](cgroup-mounts.md) separately define the guest hierarchy exposed by that filesystem type.

**TODO — implementation:** see [filesystem and guest-kernel limitations](limitation.md#filesystems-and-guest-kernel-limitations).

### Runtime operation flow

The CLI reserves the container ID and starts the host PID proxy. The proxy retains the host workload streams and launches `runkl-sandbox`, called the **bridge** below. The bridge issues endovisor ioctls and starts the carrier. The agent prepares the workload inside Asterinas. Each pseudocode line names the actor performing the step. The implementation uses endovisor UAPI v2 with `KLET_MANAGE`, `KLET_REOPEN`, and `KLET_RETIRE` for the managed sandbox lifetime.

#### Create: establish the sandbox and prepare the workload

`CLI: container_record = reserve_oci_container_id(oci_container_id); config = snapshot_and_validate(bundle)`

The create CLI atomically reserves the OCI container ID and snapshots the accepted configuration. It records ownership of mounts, cgroups, and endpoints so a later cleanup CLI can preserve caller-owned resources. Each reuse of an OCI container ID addresses a new instance; pending requests remain bound to the original instance.

During `create`, `runkl` checks that it can honor the requested configuration. A requested mount or access mode that the backend cannot enforce causes creation to fail. The CLI handles a supplied syscall filter according to the [OCI seccomp policy](oci-linux-settings.md#linuxseccomp). It ignores unknown JSON properties and annotation keys when configuring execution. [OCI configuration and extensibility](https://github.com/opencontainers/runtime-spec/blob/v1.3.0/config.md) · [Linux runtime requirements](https://github.com/opencontainers/runtime-spec/blob/v1.3.0/runtime-linux.md)

`CLI: host_proxy_pid = launch_proxy(host_io)`

The CLI records the proxy PID and its process start time. The proxy opens its command socket and creates two Unix stream socket pairs. It retains one end of each pair and passes the peer descriptors to its bridge child.

`bridge: host_proxy_pidfd = pidfd_open(host_proxy_pid, 0)`

The bridge verifies that the process identified by the pidfd is its parent. The pidfd remains bound to that process across numeric PID reuse.

`bridge: endovisor_fd = open("/dev/endovisor", O_RDWR | O_CLOEXEC)`

The bridge checks `KLET_GET_API_VERSION` and looks up the registered Asterinas image with `KLET_KIND_LIST`. It uses `KLET_KIND_REGISTER` with the host-supplied image when installing the shared kind for the first time. [Endovisor UAPI](../design/the-endovisor-uapi.md)

`bridge: persist_new_instance_key(); enter_sandbox_cgroup(); sandbox_fd = ioctl(endovisor_fd, KLET_CREATE, &create)`

The bridge records a fresh 16-byte random key before requesting any retained sandbox resources. The bridge enters the requested absolute cgroup v2 path or creates a private child beneath its inherited cgroup. It supplies the image ID, vCPU count, memory and task limits, and boot command line in `struct klet_create`. The endovisor returns a close-on-exec sandbox descriptor. The bridge requests one vCPU.

`bridge: ioctl(sandbox_fd, KLET_SET_INITRAMFS, &archive_fd)`

**Temporary filesystem interface.** The host supplies the agent, a copy of the workload root, and the accepted process configuration in the boot archive. A future filesystem backend needs its own attachment interface. Live host bind mounts require that backend.

`bridge: ioctl(sandbox_fd, KLET_MANAGE, &manage)`

The bridge supplies the saved key, the process pidfd, and the two peer sockets. The control socket carries lifecycle requests and replies, keepalives, terminal resizes and per-stream output acknowledgements. The data socket carries workload input, output and EOF notifications. The guest sends at most one unacknowledged data frame per output so a slow stdout reader leaves stderr and the control socket usable. The endovisor retains its own references and watches the pidfd. Later CLI invocations can reopen the same sandbox by key even after the proxy or the bridge exits.

**Temporary transport ABI.** The guest image requires `KLET_BOOT_AGENT_XFER` to access the two sockets through the nonblocking `agent_xfer` service. Inside Asterinas, PID 1 uses `/dev/runkl-control` and `/dev/runkl-io`. These endpoints and the two socket fields of `KLET_MANAGE` can be replaced when vsock becomes available. [Kernelet ABI](../design/the-kernelet-abi.md)

`bridge: vcpu_exec_fd = ioctl(sandbox_fd, KLET_GET_VCPU_EXEC_FD, &vcpu_index); carrier_host_pid = fork()`

The endovisor returns a close-on-exec `O_PATH` descriptor identifying the sandbox and vCPU. The bridge forks the carrier and moves itself back to its original cgroup. The carrier remains in the sandbox's cgroup.

`carrier[vcpu_index]: prctl(PR_SET_NO_NEW_PRIVS, 1); execveat(vcpu_exec_fd, "", argv, envp, AT_EMPTY_PATH)`

The Linux child becomes the carrier when `execveat` succeeds. The bridge waits for it and holds its sandbox descriptor during execution. Asterinas boots the guest agent as PID 1.

`agent: read_boot_configuration(); prepare_waiting_child(); send(READY)`

PID 1 unshares any requested mount, UTS, IPC and cgroup namespaces before preparing the root and forking the workload. It saves namespace descriptors so it can return to its own view and enter the child's view for guest hooks. The child applies its process settings and waits on a private start gate. Each managed sandbox currently serves a single OCI process. Its private control socket identifies that instance. The proxy receives `READY` before the CLI reports successful creation. A bundle without a process can reach `created`, and its subsequent start fails.

`CLI: publish_created(container_record, host_proxy_pid); write_pidfile_if_requested(host_proxy_pid)`

The create CLI publishes `created` and writes the requested pidfile after preparation and the required creation hooks have completed. The create CLI coordinates the creation hooks at the points defined by the [hook contract](oci-compatibility.md#lifecycle-hooks). The CLI can now return; the proxy, agent, and carriers remain available, but the application has not executed.

The [hook compatibility contract](oci-compatibility.md#lifecycle-hooks) defines the host/guest split. Following Kata's Rust VM path, the create CLI runs `createContainer` in the sandbox's host network namespace; the guest agent runs `startContainer` in the workload's prepared root and namespace view. Host hooks do not enter Asterinas. Their filesystem effects reach the workload only through the selected backend.

**TODO — implementation:** see [hook adaptation and snapshot limits](limitation.md#hooks-process-management-and-transport).

`CLI: on_create_failure: terminate_created_work(); wait_for_sandbox_exit(); cleanup_owned_resources()`

On failure, the create CLI initiates termination of any sandbox or waiting child from this attempt and waits before releasing resources the guest could still access. A later cleanup CLI uses the saved instance and ownership records to resume interrupted cleanup through the deletion steps below. Both preserve the bundle, host kernel image, and caller-owned mounts and cgroups.

#### Start: release the prepared process

`CLI: container_record = lookup_container(oci_container_id); proxy_connection = connect(container_record.proxy_socket)`

The start CLI looks up the container record by `oci_container_id` and connects to its persistent proxy. It uses the accepted configuration rather than rereading an edited bundle.

`CLI: serialize_transition(container_record.sandbox_instance_id); require_created(container_record); require_process(container_record.config)`

The start CLI uses the shared runtime library to serialize the instance transition, allowing only one start to release the child. It rejects a container outside `created` or a bundle without `process`. Concurrent state CLI invocations, including those launched by hooks, must still be able to query state during the transition.

`proxy: authorize(caller); send(start(container_record.guest_process_handle))`

The start CLI requests startup through the proxy socket. The proxy checks the caller's authority and sends `start` to the agent for this instance's prepared guest process.

`agent: run_hooks(startContainer); release_waiting_child()`

The agent runs the guest-side start hooks before releasing the child. If a hook fails, the agent reports the failure through the proxy to the start CLI, which initiates the OCI stop-and-destroy sequence described above.

`guest_child: execve(program, args, env)`

The prepared guest child calls `execve` to execute the configured application. The child reports setup or exec errors on a close-on-exec descriptor. After EOF, PID 1 queries its unreaped child through a temporary, guest-only ioctl on the control device. Asterinas records whether the child committed exec, so a fatal signal before exec and an immediate exit after exec produce distinct start outcomes.

`agent: reply(started_or_start_failed)`

The agent reports exec failure to the proxy and preserves or restores the prepared state when OCI requires rollback. On success, the agent sends `started` before any exit notification for this child, buffering an immediate exit until then. The proxy retains the exec result through the shared runtime library so an interrupted caller can query the outcome.

`CLI: on_exec_success: run_hooks(poststart); return_start_result()`

The start CLI runs `poststart` before returning success. If a hook fails, the CLI initiates OCI cleanup even though the application has already executed.

`runkl` follows OCI hook ordering; runc v1.3.0 differs by invoking `poststart` during its split `create` path. [runc poststart handling](https://github.com/opencontainers/runc/blob/v1.3.0/libcontainer/container_linux.go#L344-L375)

#### State and signals: address the workload instance

`CLI: container_record = lookup_container(oci_container_id); oci_state = runtime.state(container_record.sandbox_instance_id)`

The state CLI looks up `oci_container_id` and builds OCI state for `container_record.sandbox_instance_id` from the recorded lifecycle results. It reports the host proxy PID while the container is created or running.

A diagnostic client with the instance key and the required privilege can use `KLET_REOPEN` followed by `KLET_GET_STATS` to inspect the sandbox and its Linux carriers. The proxy tracks the workload's OCI state through agent lifecycle reports.

`proxy: authorize(caller); send(signal(container_record.guest_process_handle, signo))`

The kill CLI looks up the container record by `oci_container_id` and sends the requested signal to its proxy. The proxy checks the caller's authority and asks the agent to signal the initial guest process in `created` or `running`. The proxy forwards catchable workload signals received directly from host monitors through the same path.

`agent: kill(guest_process_pid, signo); reply_delivery_result()`

The agent resolves `guest_process_handle` to `guest_process_pid` and calls `kill` inside Asterinas; the guest kernel applies the child's signal disposition. The agent replies with delivery success or failure; it reports process exit separately.

`endovisor: on_proxy_exit: request_sandbox_termination()`

The proxy cannot forward a direct `SIGKILL` because Linux terminates the proxy itself. The endovisor observes the registered proxy's exit, requests sandbox termination, and retains the instance and its exit record for cleanup.

#### Exit and delete: retain the result, then reclaim resources

`agent: wait4(guest_process_pid, &guest_exit_status, ...); send(exited(guest_process_handle, guest_exit_status))`

The agent waits for the guest child and reports its exit code or terminating signal to the proxy asynchronously, even without an active CLI invocation.

`proxy: runtime.record_exit(guest_process_handle, guest_exit_status, guest_exit_time); wake_waiters(); publish_stopped()`

The proxy uses the shared runtime library to retain the result for `guest_process_handle` in this sandbox instance, wake waiters, and publish `stopped`, even if carriers are still shutting down.

`proxy: drain_output(); exit(normal_workload_exit_code)`

For a normal workload exit, the proxy drains output and exits with the workload's code so conmon or the runc shim can reap it. The endovisor observes proxy exit and requests sandbox termination. In the alternative dedicated-shim integration, the shim uses the retained result for `Wait` and `TaskExit` and continues serving `State` and `Delete`.

`CLI: container_record = lookup_container(oci_container_id); check_delete_state(container_record, force)`

The delete CLI looks up the container record by `oci_container_id` and checks its state. For a created container, it initiates termination of the waiting process before deletion. For a running container, it rejects deletion unless the caller supplies `--force`, in which case it initiates termination before cleanup.

`bridge: cleanup_sandbox_fd = ioctl(endovisor_fd, KLET_REOPEN, &saved_instance_key)`

The delete CLI launches the bridge in cleanup mode. The bridge opens `/dev/endovisor` and reopens the saved instance. The system descriptor returns a close-on-exec sandbox descriptor even if the proxy has exited.

`bridge: ioctl(cleanup_sandbox_fd, KLET_KILL, &reason); read(cleanup_sandbox_fd, &sandbox_exit_record, sizeof(sandbox_exit_record))`

The bridge asks the endovisor to stop any remaining carriers. The blocking read returns the final `struct klet_exit` after all carriers have stopped. The application exit status comes from the separate guest process report.

`bridge: ioctl(cleanup_sandbox_fd, KLET_RETIRE); close(cleanup_sandbox_fd)`

The endovisor removes the instance key and drops its retained reference. Other holders can finish an outstanding read through a descriptor they already own. The last close releases the remaining sandbox resources. A retry sees `ENOENT` when it tries to reopen a retired key and can continue removing runtime-owned resources. An unmanaged sandbox follows the original last-close rule.

`bridge: release_sandbox_cgroup(); CLI: cleanup_owned_resources(container_record)`

The bridge releases the instance’s cgroup membership and removes runtime-owned groups on their last use. The CLI releases its remaining instance files and endpoints, preserving the caller's bundle and mount sources.

`CLI: run_hooks(poststop); remove_container_record(oci_container_id)`

The delete CLI runs the remaining `poststop` hooks and removes the container record, releasing the OCI container ID for reuse. Delayed requests remain bound to the retired instance and must not reach a replacement container under the same ID.

<details>
<summary>Host–guest communication and I/O</summary>

#### Control transport and failure handling

The target design carries lifecycle messages and workload I/O over TypedIO vsock or VirtIO vsock, through a host backend and matching Asterinas frontend. The proxy and agent must continue processing lifecycle requests and keepalive while standard-stream forwarding is blocked. Both frame their messages to handle partial reads and writes, identify each stream and its EOF, and forward data using bounded chunks, buffering, and readiness notification. The proxy and agent use the two host Unix stream sockets installed by `KLET_MANAGE` and the PID 1 character devices described above.

The proxy periodically sends `ping`, and the agent responds with a matching `pong`. The agent must answer while lifecycle operations are pending, including while waiting for the child's exec result. After consecutive missed probes reach a threshold, the proxy requests sandbox termination through `KLET_KILL` and waits for the sandbox exit record before releasing workload resources. Probe timing remains an implementation parameter; a pending `start` can still complete normally while the agent continues to answer probes.

When the control channel closes, the proxy immediately wakes pending callers with a channel failure. If the channel is lost before a process exit report arrives, the sandbox exit record can establish whether the sandbox stopped, but cannot replace the application's exit status. Recovering that status requires a surviving per-process record; recovery after a lost reply on an otherwise healthy channel remains to be designed.

#### Standard streams and terminals

With `terminal: false`, the workload receives independent stdin, stdout, and stderr streams. The CLI obtains host endpoints from the caller of `create` or `run`; a containerd shim receives them through `Create`. The proxy, or the dedicated shim in that integration, retains those endpoints after creation and preserves the bytes on each stream. A stderr redirection such as `2>server.log` must remain effective when the workload starts later.

The agent and proxy forward the streams over vsock in the proposed I/O path. In an alternative path, a host backend such as TypedIO byte pipes connects host endpoints to a guest stream driver; the final I/O backend choice remains open and is independent of the host PID proxy's role.

With `terminal: true`, the workload needs a controlling terminal that supports terminal settings, foreground process-group signals, and window resizing. The create CLI sends a host PTY master fd to the caller through `--console-socket`. In the guest PTY proposal, the proxy forwards bytes from the host slave in raw mode to the agent, which manages a guest PTY; the proxy and agent also relay window-size changes. Asterinas handles echo and control characters. An alternative is to expose a bidirectional sandbox console as the controlling terminal; terminal backend selection and guest console-log routing remain open.

For either I/O path, the proxy and agent, or the corresponding backend and guest driver, drain buffered output before closing its endpoint and deliver input bytes before EOF. They apply backpressure when an output reader is slow. The proxy or dedicated shim can record process exit while final output is still draining.

</details>

### Integration and code organization

<details>
<summary>Container manager integration</summary>

Docker Engine and standalone containerd can use `containerd-shim-runc-v2` to invoke `runkl` with runc-style arguments. The shim reads a host PID from the pidfile and uses host process exit to track the workload. Docker selects this path when the operator registers `runkl` by executable path. [Shim pidfile handling](https://github.com/containerd/containerd/blob/v2.2.0/cmd/containerd-shim-runc-v2/process/init.go#L129-L170) · [Docker runtime configuration](https://docs.docker.com/reference/cli/dockerd/#configure-runc-drop-in-replacements)

Podman selects `runkl` as its OCI runtime. Conmon invokes commands such as `create --bundle DIR --pid-file FILE`, reads the pidfile, and monitors the reported host process. It can also signal that PID or its process group directly, including with `SIGKILL` for a timeout. The reported PID must therefore provide both signal and exit behavior for the workload. [conmon runtime arguments](https://github.com/containers/conmon/blob/d37a16cc6801e4f8d06c1a1f476c2e8a11a66d2e/src/runtime_args.c#L13-L40) · [conmon timeout handling](https://github.com/containers/conmon/blob/d37a16cc6801e4f8d06c1a1f476c2e8a11a66d2e/src/conmon.c#L518-L530)

A dedicated Kernelet shim could serve containerd's Task API directly. It would map task and exec IDs to guest process handles, deliver signals through the guest agent, and use the shared runtime's per-process exit record to answer `Wait` and publish `TaskExit` with the recorded status and exit time. The shim remains available after workload exit for subsequent `State` and `Delete` requests. Those operations need no host proxy per guest process. Its choice of reported PID remains open because clients may use that field outside `Kill` and `Wait`. [containerd Task API](https://github.com/containerd/containerd/blob/v2.2.0/api/runtime/task/v3/shim.proto)

The Task API's state differs from OCI state: it retains the bundle path, status, and PID, omits the OCI version and annotations, and adds I/O endpoints and exit information. It has no `creating` status, so preparation can remain internal until `Create` succeeds. [Task State response](https://github.com/containerd/containerd/blob/v2.2.0/api/runtime/task/v3/shim.proto#L99-L111) · [Task statuses](https://github.com/containerd/containerd/blob/v2.2.0/api/types/task/task.proto#L23-L30)

Kata illustrates the two PID contracts. Its 1.12 standalone CLI exposed a host shim PID that a monitor could signal and reap. Its 4.4.0 Go containerd shim can report the same hypervisor PID for two containers in one VM. If one guest process exits with code 7, the shim answers `Wait` for that task from the guest exit report while the other process and the hypervisor keep running. [Kata CLI pidfile](https://github.com/kata-containers/runtime/blob/1.12.0/cli/create.go#L148-L160) · [Kata shim PID selection](https://github.com/kata-containers/kata-containers/blob/4.4.0/src/runtime/pkg/containerd-shim-v2/create.go#L199-L209) · [Kata task exit handling](https://github.com/kata-containers/kata-containers/blob/4.4.0/src/runtime/pkg/containerd-shim-v2/wait.go#L48-L98)

</details>

#### Command line

The proposed CLI exposes the lifecycle commands and manager-facing options below. Hook ordering follows OCI v1.3.0 as described above; additional-process support is deferred. Compatibility covers option names and aliases, argument order, defaults, output formats, exit status, and effects such as pidfile creation. The CLI returns an explicit error for unsupported commands and options. [runc global options](https://github.com/opencontainers/runc/blob/v1.3.0/main.go) · [runc create](https://github.com/opencontainers/runc/blob/v1.3.0/create.go)

```text
$ runkl --help
Usage: runkl [GLOBAL OPTIONS] COMMAND [COMMAND OPTIONS] [ARGUMENTS...]

Global options:
  --root DIR              runkl stores and looks up container state under DIR.
  --log FILE              runkl writes runtime logs to FILE (default: stderr).
  --log-format FORMAT     runkl formats logs as text (default) or json.
  --debug                 runkl enables debug logging.
  --version               runkl prints runtime version information.

Commands:
  create [OPTIONS] CONTAINER_ID
      runkl prepares the bundle and leaves the initial process waiting for start.
  start CONTAINER_ID
      runkl starts the prepared program and returns after the poststart hooks.
  state CONTAINER_ID
      runkl prints the container's OCI state as JSON.
  list [--format FORMAT] [--quiet]
      runkl lists containers under the selected --root in table format
      (default) or json. With --quiet (-q), it prints one ID per line.
  kill CONTAINER_ID [SIGNAL]
      runkl asks the guest agent to signal the initial process. SIGNAL
      defaults to TERM and can be a name (TERM or SIGTERM) or a number.
  delete [--force] CONTAINER_ID
      runkl removes a stopped container, or terminates and removes one
      still in created state. With --force (-f), it also kills a running
      container and succeeds if the ID is already absent.
  run [OPTIONS] CONTAINER_ID
      runkl creates and starts the container. In the foreground, it waits
      for the workload, cleans up, and returns its exit status. With
      --detach (-d), it returns after startup; the caller later runs delete.
  features
      runkl prints its supported OCI features as JSON.

Common command options:
  -b, --bundle DIR         create, run        Bundle directory (default: cwd).
      --pid-file FILE      create, run        runkl writes the proxy PID to FILE.
      --console-socket S   create, run        runkl sends the PTY master fd to S.
  -d, --detach             run                runkl returns after startup.
```

The caller uses the same OCI container ID and `--root` on subsequent commands. For a runc-compatible deletion of a created container, the runtime first terminates the waiting process and then deletes the stopped container. [runc delete](https://github.com/opencontainers/runc/blob/v1.3.0/delete.go)

Additional-process support through runc-compatible `exec` is deferred; it will require a guest process handle and independently observable host PID and exit for each process exposed through `--pid-file`.

#### Source layout

The Rust workspace builds three binaries. The CLI and PID proxy use the same executable. The bridge and guest agent each have their own entry point.

```text
kernelet/runkl/
├── host/
│   ├── src/
│   │   ├── main.rs           CLI and PID proxy entry points
│   │   ├── lifecycle.rs      Create, start, state, signal and delete
│   │   ├── ipc.rs            CLI-to-proxy requests and replies
│   │   ├── proxy.rs          Lifecycle requests, signals and guest exit reports
│   │   ├── proxy/streams.rs  Stdin, separate outputs and terminal resize
│   │   ├── state.rs          Instance records and recovery
│   │   ├── config.rs         Validate the supported OCI configuration
│   │   ├── snapshot.rs       Build the temporary initramfs
│   │   ├── hooks.rs          Host-side hooks
│   │   └── unix.rs           Host descriptor and Unix socket operations
│   └── sandbox/src/
│       ├── main.rs           Image registration, sandbox creation and carrier launch
│       ├── placement.rs      Host cgroup selection, membership and cleanup
│       └── uapi.rs           Typed endovisor ioctl wrappers
├── agent/src/
│   ├── main.rs               Guest PID 1, start gate and stream forwarding
│   ├── namespaces.rs         Prepare workload namespaces and enter them for hooks
│   ├── filesystem.rs         Mount the workload filesystems and prepare /dev
│   ├── workload.rs           Credentials, guest hooks and exec
│   ├── spec.rs               Read the trusted guest boot configuration
│   └── root_metadata.rs      Restore metadata in the private root snapshot
├── protocol/src/
│   ├── lib.rs                Typed lifecycle and I/O frames
│   ├── memory.rs             Bounds on the per-instance grant
│   └── spec.rs               Host and guest boot configuration types
└── tests/                    CLI and manager acceptance drivers
```

The Linux implementation of the sandbox ioctls lives in `kernelet/endovisor/`. For example, a start request enters `runkl/host/src/lifecycle.rs`, reaches the proxy through the container's command socket, and travels over the control stream to `runkl/agent/src/main.rs`, where PID 1 releases the waiting child.

## Acceptance criteria

The following checks describe observable behavior. The CLI lifecycle tests can use a bundle without live host mounts. The filesystem and native-shim checks below identify the backends they exercise.

### OCI lifecycle and hooks

The driver creates `demo`, queries `state`, edits the bundle configuration, and confirms that the application has produced no output. After `start`, the server reports the arguments, environment, and UID captured at creation. Once its TERM handler is ready, the driver sends TERM, collects the last line of output and the exit status, deletes the container, and reuses its OCI ID.

The driver checks hook order and queries state from a hook. Host hooks receive the proxy PID; guest hooks receive the workload PID in their execution namespace. For the deliberate `createContainer` adaptation, verify the sandbox host network namespace and host filesystem view rather than claiming OCI container-namespace execution. A failing create or start hook triggers cleanup and `poststop`. The upstream OCI runtime tests can supplement these checks. [OCI runtime validation tools](https://github.com/opencontainers/runtime-tools)

### Container managers and host process identity

The driver starts the same workload through `ctr` with the runc shim, Docker Engine with the registered runtime path, and Podman/conmon. Each manager can deliver TERM, observe the exit code, collect the last output, and remove the container. The driver compares the pidfile with `state.pid`, signals that PID directly, and exercises process-group signaling with `podman run --timeout`. A second container continues running throughout cleanup of the first.

### Standard streams and interactive terminals

With `process.terminal` set to false, the driver supplies distinct host endpoints for stdin, stdout, and stderr. It writes input and closes stdin. The workload receives every byte before EOF, and each output stream reaches its designated endpoint, including the last bytes written before exit.

With `podman run -it`, the driver starts a shell, checks that it has a controlling terminal, resizes the host terminal, and verifies the new size with `stty size`. It interrupts a foreground `sleep` with Ctrl-C and confirms the shell accepts the next command.

### Concurrent requests and failure recovery

- Two concurrent starts execute the program once. An immediate exit after successful exec reaches the proxy after the start reply, with the correct exit status. A fatal signal before start leaves the container stopped.
- A delayed signal bound to a deleted sandbox cannot reach a new sandbox using the same OCI ID. If the proxy dies, a fresh cleanup CLI reopens the saved instance and waits for termination before releasing resources. Closing an ordinary descriptor leaves the instance available, and explicit destruction prevents further reopen.
- With the control channel open, missed keepalive replies trigger sandbox termination at the configured threshold. Closing the channel wakes pending callers. Cleanup waits for the sandbox exit record before releasing resources the guest could still access.

### Filesystem access

With an initramfs snapshot, `create` rejects the example bundle's live bind mount. With a sharing backend, the same bundle starts, writes under its read-only root fail, and writing `/data/result` updates `/srv/demo/data/result` on the host. The host file survives deletion. The driver also checks that creation rejects a requested access mode the selected backend cannot enforce.

### Native containerd shim, if implemented

The driver signals one of two running tasks by ID. That task's TERM handler exits with code 7. The shim answers `Wait` and publishes `TaskExit` with the same exit status and time. The driver can still query and delete the stopped task while the second task continues running.
