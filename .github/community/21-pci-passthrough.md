# 21: PCI passthrough for Cloud Hypervisor guests

> **Goal.** A `VirtualMachine`, or a Cluster API `MachineDeployment` over a
> `CloudHypervisorMachineTemplate`, gets a whole host PCI device, typically
> a GPU, through VFIO, with the VMM still sandboxed as the guest's own uid
> under Landlock. The host declares which devices may be used; a machine
> names a class; a device belongs to one guest at a time and is released
> when that guest is deleted.
>
> **Stop condition.** On a real Cloud Hypervisor host with one GPU in its
> own IOMMU group: a `VirtualMachine` whose `VMClass` names a device class
> is scheduled, its guest sees the GPU and the vendor driver works, while
> its VMM runs as its uid with Landlock on; a second VM of the same class
> waits; deleting the first releases the GPU to the second; a power cycle
> and a provider restart keep the assignment. A Cluster API
> `MachineDeployment` of one GPU worker (`maxSurge: 0`) joins its cluster,
> and a replacement `Machine` gets the GPU too.
>
> **Status (2026-12-01): done.** ADR-0136 is Accepted and implemented; every
> phase is done, and the stop condition was met on a real GPU host (phase D).

Baseline when written: ADRs 0001 to 0135 exist or are reserved. **This
roadmap reserves ADR-0136.** Issue #190.

## Why

GPU worker nodes as VMs: a `MachineDeployment` of GPU workers on Cloud
Hypervisor hosts, with upgrades and MachineHealthCheck replacement. The
pinned VMM can already pass a GPU through (#190); what is missing is the
API, the host inventory, the scheduling, and a way to give a sandboxed VMM
exactly one device.

## Phases

| Phase | What | Status |
| --- | --- | --- |
| A | API (`VMClass.spec.hardware.devices`, `CloudHypervisorMachine(Template).spec.devices`, `status.devices`, `DevicesAssigned`), host config `[device_classes]` and `--device-class`, install / preflight / selftest checks, per-class device capacity, `gpuPassthrough` published only when served | ✅ 2026-12-01: the API types (CRDs regenerated); `[device_classes]` and `--device-class`; the Decision 2 checks in `vfio.rs`, run by preflight, selftest, the provider and root's grant; per-class `capacity.devices`; `gpuPassthrough` withheld unless a class is usable and the guests slice has a memory ceiling |
| B | Boot the Landlock symlink layout on the pinned VMM first (else move the pin to a build with cloud-hypervisor#9405); `banlieue-vfio@<uid>` root grant (`vfio-grant`/`vfio-release`, no env file, request read as data, hardened unit), polkit, guest unit `LimitMEMLOCK` and VFIO `DeviceAllow`, serialised assignment with `status.devices` as the record, release, orphan release from a synced list only, wire format and the Landlock symlink layout (cloud-hypervisor#9399) | ✅ 2026-12-01: the pin moved to Cloud Hypervisor v55.0 (the first release with cloud-hypervisor#9405) instead of the layout, which was never built; the grant (`vfio_grant.rs`, `banlieue-vfio@.service`), polkit, the guest unit's `LimitMEMLOCK` and VFIO `DeviceAllow`; assignment and release (`devices.rs`, `reconciler.rs`, `machine.rs`) with `status.devices` as the record; the device in `vm.create` |
| C | Scheduler device step, controller class resolution, moves of device guests refused, Cluster API guide and example (`maxSurge: 0`) | ✅ 2026-12-01: the scheduler's device step (new placements only), class resolution for Cloud Hypervisor, every other backend refusing; no move controller exists to refuse a move (ADR-0136 amendment); the provider guide and `examples/35-capi-gpu-workers-cloud-hypervisor.yaml`, `examples/36-vmclass-gpu.yaml` |
| D | Live test on a real GPU host, both paths (not committed: no host details in the repo); nested-VFIO e2e attempted, or documented as manual | ✅ 2026-12-01, on a host with one GPU alone in its IOMMU group, Cloud Hypervisor v55.0: `make ch-gpu-e2e`'s two tests passed (the provider path: grant, `nvidia-smi` in the guest, a second machine waiting `NoFreeDevice`, power cycle, provider restart, hand-over on delete, release to root; the `VirtualMachine` path: class resolution, the scheduler refusing a second VM with no free device). The Cluster API path by hand: a one-GPU-worker `MachineDeployment` joined its workload cluster, and a template rollout with `maxSurge: 0` deleted the old worker first and gave its GPU to the replacement. Nested VFIO not attempted: the live host covers what it would |
| E | Drop the Landlock symlink layout once banlieue pins a Cloud Hypervisor release containing cloud-hypervisor#9405 | ✅ superseded: the pin moved to v55.0 first, so the layout was never built |

## Out of scope (later ADRs)

SR-IOV virtual functions, mdev / vGPU and MIG; GPUDirect P2P and
multi-device NUMA topology; hotplug; moving a guest that holds a device;
passing a pre-opened device FD instead of a path; libvirt (`<hostdev>`),
vSphere (DirectPath I/O) and Proxmox (`hostpci`).

## Read first

ADR-0136, then ADR-0062 Decision 4, ADR-0063 (Decisions 1, 3 and 6),
ADR-0065 Decision 2, ADR-0107 and ADR-0128.
