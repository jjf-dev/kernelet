# Endovisor interfaces

The endovisor is the Linux kernel module that loads and runs kernelets, exposing a user-space interface to host programs and a host-service interface to vOSTD.

For the per-CPU pointer the endovisor maintains when Linux switches carriers, see [vCPU-local state](../vostd/vcpu-local-state.md#what-changes-on-a-switch).

<!-- TODO: Define the endovisor UAPI and host-service ABI, including image requirements and caller obligations. -->
