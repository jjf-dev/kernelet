# Endovisor interfaces

The endovisor is the Linux kernel module that loads and runs kernelets, exposing a user-space interface to host programs and a host-service interface to vOSTD.

The [completion window contract](completion-windows.md) defines when the host can defer preempting a carrier, how vOSTD reports completion and how the endovisor limits deferral across a sandbox's vCPUs.

<!-- TODO: Define the endovisor UAPI and host-service ABI, including image requirements and caller obligations. -->
