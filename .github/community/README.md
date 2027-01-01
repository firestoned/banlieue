# banlieue Roadmap Index

This directory holds the roadmap docs for building banlieue.

## Reading order

| # | File | What | When to read |
|---|---|---|---|
| 00 | `00-overview.md` | The shape of the project, principles, phases | First |
| 01 | `01-decisions.md` | Locked design decisions with rationale | Before any phase |
| 02 | `02-conventions.md` | Code style, error handling, testing, observability | Before writing code |
| 03 | `03-availability-zones-and-datastore-tiering.md` | AZ model: uniform tiering, local-only datastores, no cross-datastore access | Before failure-domain / scheduler work |
| 04 | `04-phase-1a-controller-and-sdk.md` | Main controller + provider SDK | Phase 1A |
| 05 | `05-phase-1b-vsphere-provider.md` | vSphere provider (`vim_rs`) | Phase 1B |
| 06 | `06-phase-1c-proxmox-provider.md` | Proxmox provider | Phase 1C |
| 07 | `07-phase-1d-libvirt-provider.md` | Libvirt provider | Phase 1D |
| 08 | `08-phase-1e-docs.md` | MkDocs Material site scaffold (mirrors 5-spot) | Parallel with 1A–1D |
| 09 | `09-phase-1f-cloud-hypervisor-provider.md` | Cloud Hypervisor provider: daemonless VMM, host-resident provider vs libvirt `ch` driver gate | After 07; read with 17 (its first consumer) |
| 10 | `10-phase-2-snapshots.md` | Snapshots + GFS scheduling | Phase 2 |
| 11 | `11-phase-3-provider-lifecycle.md` | ProviderClass + auto-Deployment | Phase 3 |
| 12 | `12-phase-4-finos-ready.md` | Polish, governance, CAPI integration, release | Phase 4 |
| 13 | `13-ipam-pool-integration.md` | CAPI IPAM pool integration (ADR-0033) — deferred, not started | After the virtrigaud migration; needs a decision from the existing IPAM system's owning team first |
| 14 | `14-live-migration.md` | Same-class live migration, e.g. vSphere relocate (ADR-0036), not started; Cloud Hypervisor moves within a zone proposed as ADR-0127 | After ADR-0035's placement-drift watch made `Recreate` fire more often; cross-class migration explicitly out of scope |
| 15 | `15-vsphere-disk-image-import.md` | vSphere import from a raw disk as VMDK, next to the ISO path; first-party VMDK writer | Before touching `import.rs` or `BuildArtifactKind`; read ADR-0010, 0020, 0021, 0040 first |
| 16 | `16-scorecard-remediation.md` | OSSF Scorecard: what to click, and which checks are deliberately capped | Before touching repo settings or "fixing" a Scorecard alert |
| 17 | `17-ephemeral-vm-pools.md` | `VirtualMachinePool` + `VirtualMachineClaim`: warm, never-reused, TPM-sealed single-use VMs | Largest open initiative; read after 07 (libvirt is its first live target) |
| 18 | `18-fast-sealed-clones.md` | Fast sealed clones: prove no member's sealed disk opens under another's vTPM, cut clone → `GuestReady` to seconds, verify the base; no memory forking (ADR-0052 stands) | After 17 (its first consumer); read ADR-0052, 0088 and 0112 first; phase C's split option needs 15 |
| 19 | `19-port-groups.md` | Declared port groups: `VMNetwork` realized per backend (vSphere DVPortgroup, libvirt network, Proxmox SDN VNet, CH bridge VLAN), VLAN allowlist, ownership + in-use safety | Before touching network-class resolution; read ADR-0019, 0030, 0031, 0032 first |
| 20 | `20-firecracker-provider.md` | Firecracker provider for sandbox pools: host-resident like 09, direct kernel boot, no vTPM, cold boot only; shared host-provider layer with Cloud Hypervisor | After 09 and 17; read ADR-0052, 0060, 0063, 0105 first |
| 21 | `21-pci-passthrough.md` | PCI passthrough (VFIO) for Cloud Hypervisor guests: host-declared device classes, a root grant of one IOMMU group per guest uid, device capacity in scheduling, GPU workers through Cluster API | After 09; read ADR-0136, 0062, 0063, 0065, 0107 and 0128 first |
| 22 | `22-public-cloud-foundation.md` | Public-cloud foundation: provider shape, workload identity federation, instance-size mapping, quota as capacity, ownership tags, and publishing `VMImage`s into each cloud | Before 23, 24 or 25; read ADR-0010, 0064, 0101, 0128 and roadmap 15 first |
| 23 | `23-azure-provider.md` | Azure VMs: first-party ARM client, gallery images, Trusted Launch vTPM | After 22; read ADR-0011, 0045, 0088 first |
| 24 | `24-ec2-provider.md` | EC2 instances: `EC2Machine`, AMIs, IMDSv2, NitroTPM and its EK public key | After 22 (recommended before 23); read ADR-0045, 0049, 0088 first |
| 25 | `25-lambda-microvms-provider.md` | Lambda MicroVMs as a managed sandbox backend; go/no-go first | After 20 and 22; read ADR-0052, 0097, 0108 first |
| 26 | `26-post-quantum-cryptography.md` | Post-quantum cryptography everywhere: ML-DSA signatures, aws-lc-rs as the only crypto library, a CI gate | Any time; read ADR-0170, ADR-0143 and `.claude/rules/post-quantum-crypto.md` first |
| 27 | `27-nitro-enclaves.md` | AWS Nitro Enclaves as a capability of the `ec2` class: enclave-capable instance types in scheduling, CPUs and memory carved from the parent, a digest-pinned enclave image with published PCRs | After 24; read ADR-0167, 0174, 0175, 0097 and 0181 first |
| 28 | `28-ec2-mac.md` | macOS on EC2 Mac instances, for building iOS apps, as a capability of the `ec2` class: Dedicated Hosts as capacity, macOS AMIs, `ec2-macos-init` user data; why Azure cannot | After 24; read ADR-0161, 0163, 0174 and 0175 first |
| 29 | `29-deferred-dependency-upgrades.md` | Semver-breaking dependency bumps that release prep deferred, each with what it waits on and the check that says it is unblocked | At each release prep |

Status for every row above lives in [`ROADMAPS.md`](../../ROADMAPS.md) at the
repo root — this table is the reading order, that one is the status board.

## Using these with Claude Code / Windsurf

A suggested working pattern:

1. **Start a Claude Code session** with these three files always in context:
   - `00-overview.md`
   - `01-decisions.md`
   - `02-conventions.md`
2. **Open the phase doc** for the current work and pin it.
3. **Don't let Claude Code re-litigate locked decisions.** If it
   suggests changing an architectural call, redirect it to write an
   ADR in `docs/adr/NNNN-title.md` instead — and note that `docs/adr/`,
   not `01-decisions.md`, is now the canonical decision log.
4. **Treat task lists as the source of truth.** When something is
   done, check it off in the file.
5. **Record a resolved open question as an ADR** in `docs/adr/`, then
   annotate the `01-decisions.md` entry to point at it. The ADR is the
   durable record; the entry is the breadcrumb.

## Phase dependencies

```
Phase 1A (controller + SDK)  ✅
   ├─→ Phase 1B (vSphere)    ✅
   ├─→ Phase 1C (Proxmox)    🔶   implemented; cluster e2e and the comparison column remain
   ├─→ Phase 1D (libvirt)    ✅
   ├─→ Phase 1F (Cloud Hyp.) ✅   after 1D; reuses its seed + import patterns
   └─→ Phase 1E (MkDocs)     ✅   no preconditions
         │
         ▼
   Phase 2 (snapshots)       ⛔   needs at least one provider
         │
         ▼
   Phase 3 (lifecycle)       ✅   ProviderClass + banlieue-operator
         │
         ▼
   Phase 4 (FINOS-ready)     ✅   closed 2026-10-09; nightly real-backend CI and cargo publish deferred

   17 (ephemeral VM pools)   🔶   phases A, B, D, F and G landed; live vSphere claim run, upstream CH vTPM fix, phase E (Proxmox) left
         │
         ▼
   18 (fast sealed clones)   🔶   phase A via ADR-0088/0112; isolation test green on CH; boot speed, verified base, Proxmox left

   19 (port groups)          ⛔   after 1B/1D; phase E builds on 1C/1F

   20 (Firecracker)          🔶   API and two libraries in the tree, no provider; the GuestReady gate is still open

   21 (PCI passthrough)      ✅   after 1F; ADR-0136 implemented, run live

   22 (public-cloud base)    🔶   provider shape, federation, cloud image publishing; AWS and Azure halves live
         ├─→ 24 (EC2)        ✅   run live; first-class from the release after v0.7.4 (ADR-0186)
         │     ├─→ 27 (Nitro Enclaves) ⛔   a capability of the ec2 class (ADR-0187)
         │     └─→ 28 (EC2 Mac) ⛔   a capability of the ec2 class; AWS only
         ├─→ 23 (Azure)      🔶   alpha; sealed pool, zone move and governed live run left
         └─→ 25 (Lambda MicroVMs) 🔶   go (ADR-0168); run live, alpha until ADR-0186's L1 to L4

   26 (post-quantum crypto)  🔶   phase 0 done (ADR-0181); key exchange already done (ADR-0170)

   29 (deferred dep upgrades) ⛔  jiff 1.x waits on k8s-openapi and kube releases
```

## Updates to these docs

These roadmaps are living documents. Update them as design evolves
during implementation. Significant changes that affect architecture
land as ADRs in **`docs/adr/NNNN-title.md`** (lowercase-hyphen,
zero-padded, one decision per ADR) and are cross-linked from the relevant
phase doc.

Two rules that are easy to miss:

- **Update the status row in [`ROADMAPS.md`](../../ROADMAPS.md) in the same
  commit** that changes an item's state. It is a status board, not a
  description of intent.
- **ADRs, not `01-decisions.md`, are the canonical record.** That file is
  the pre-ADR log, kept and annotated for history; a new decision goes in
  `docs/adr/`.
