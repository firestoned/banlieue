<!--
Copyright (c) 2026 Erick Bourgeois, banlieue
SPDX-License-Identifier: Apache-2.0
-->
# Provider comparison

> **Living document.** One column per provider, Cloud Hypervisor (the
> reference backend) first. The performance table is complete when every
> implemented class is measured: Cloud Hypervisor ✅ · vSphere ⏳ ·
> libvirt ✅ · Proxmox ⏳ (implemented; its column is roadmap 06's last
> item) · Azure ⏳ (alpha, roadmap 23) · Amazon EC2 ✅ (roadmap 24;
> control plane and `GuestReady` only, no guest rows) · AWS Lambda
> MicroVMs ✅ (roadmap 25; control plane and `GuestReady` only, on
> a smaller shape than the others). Last updated
> **2027-01-01**.
> The open columns are tracked as tasks in roadmaps 05 (vSphere), 06
> (Proxmox), 23 (Azure), 24 (Amazon EC2) and 25 (AWS Lambda MicroVMs).
> To add or refresh a column, see [Adding a column](#adding-a-column).
> Firecracker (roadmap 20) has no column yet: nothing runs a guest there
> today ([Firecracker](firecracker.md)).

banlieue runs the same `VirtualMachine` on any backend. This page answers
two questions for someone choosing one: *what does each backend support*,
and *how does it perform through banlieue*. Performance is measured with
one harness through banlieue's own API, so the numbers include everything a
user waits for: scheduling, the provider, the hypervisor and the guest.

## Capabilities

| | Cloud Hypervisor | vSphere | libvirt | Proxmox | Azure (alpha) | Amazon EC2 | AWS Lambda MicroVMs |
| --- | --- | --- | --- | --- | --- | --- | --- |
| Status | Implemented (roadmap 09) | Implemented (roadmap 05) | Implemented (roadmap 07) | Implemented; cluster end-to-end test and this column pending (roadmap 06) | **Alpha**, in progress (roadmap 23): ARM client, API, provider and controller builder in the tree; ARM client verified live, VM lifecycle not yet | Implemented (roadmap 24): instance lifecycle, publishing, pools and sealed pools verified live 2026-11-30, sealing isolation 2026-12-02, Graviton by hand 2026-12-03; the static access key fallback 2026-12-27. [macOS](ec2.md#11-macos-on-ec2-mac-instances) is alpha: run by hand 2026-12-28, no e2e run yet | Implemented (roadmap 25): machines, pools, image publishing, pruning and deletion verified live in-cluster (v0.7.8 and v0.7.9, 2026-12-27 and 2026-12-29), the 8-hour lifetime 2026-12-30, provider restart, orphan sweep and a customer managed KMS key 2026-12-31; OCI build contexts refused |
| Where the provider runs | **On the KVM host**, as a systemd service; `External` ProviderClass | In the cluster, one Deployment per Provider | In the cluster, one Deployment per Provider | In the cluster, one Deployment per Provider | In the cluster, one Deployment per Provider | In the cluster, one Deployment per Provider | In the cluster, one Deployment per Provider |
| Talks to | The local VMM's REST API on a Unix socket | vCenter VI JSON API via `vim_rs` | Remote `libvirtd`, native RPC over mutual TLS | Proxmox VE REST API with an API token | Azure Resource Manager REST, first-party client `banlieue-azure` | EC2 Query API, STS and S3, first-party client `banlieue-aws` with its own SigV4 | Lambda MicroVMs REST-JSON API, STS and Service Quotas, first-party client `banlieue-aws` with its own SigV4 |
| Credential it holds | A bound ServiceAccount token on the host, self-renewing; **no hypervisor credential and no Secret reads** | vCenter username/password (Secret) | mTLS client key (Secret) | API token (Secret) | A projected ServiceAccount token, exchanged at Entra ID by **workload identity federation**; **no Secret** | A projected ServiceAccount token, exchanged at STS by `AssumeRoleWithWebIdentity` for a 900 s session, bound to the site's egress by default; **no Secret** | As Amazon EC2: a projected ServiceAccount token exchanged at STS for a 900 s session; **no Secret**, and no grant to mint a MicroVM access token |
| Hypervisor | Cloud Hypervisor v53 (Rust, KVM) | ESXi | QEMU/KVM (C) via libvirt | Proxmox VE (QEMU/KVM) | Azure (Hyper-V) | AWS Nitro | Firecracker, operated by AWS |
| macOS guests | No | No | No | No | No | [Alpha](ec2.md#11-macos-on-ec2-mac-instances): `mac2-m2.metal` on Dedicated Hosts banlieue allocates and releases | No |
| One VM is | A systemd unit (`banlieue-ch@<uid>`) running one VMM process | A vSphere VM | A libvirt domain | A Proxmox VM, a full clone of a template | An Azure VM with its NIC and OS disk, deleted with it | An EC2 instance with its root EBS volume, deleted with it. A Mac also takes a whole Dedicated Host, billed for at least 24 hours | A MicroVM restored from its image's memory and disk snapshot; ends at most 8 hours after it starts |
| Failure domain | The host | A `(datacenter, cluster)` pair | The host | The node | An availability zone the subscription can use for the mapped sizes | An availability zone offering a mapped instance type; zone ID published beside the name. Macs: only a zone offering `mac2-m2.metal`, and within the `Provider`'s `maxHosts` | The region (the service has no zones) |
| Guest isolation on the host | **Own uid and private group per guest**, systemd sandbox, seccomp and Landlock in the VMM | ESXi | Host-configured: `libvirt-qemu` user, per-domain AppArmor/SELinux (sVirt) | Not recorded yet | Azure's | AWS's (Nitro) | AWS's (Firecracker). Every MicroVM of one image version shares the snapshot's pre-launch state |
| Image delivery | Admin-placed file in the host cache, or **OCI registry pull by digest** | Per-zone ISO import, templates | Admin-placed pool volume, or import Job into each pool | Template VM (`Template` source) | Hand-published Compute Gallery image version, by resource ID (`Template`); publishing by banlieue not yet | Hand-published AMI by ID (`Template`), or a `Url` source published as an AMI by a Job through VM Import | A MicroVM image per size, built by the service from a Dockerfile build context (published by banlieue's Job), or an existing image by ARN (`Template`) |
| `Immediate` install (clone) | Reflink, or sparse copy | Template clone | Backing-volume overlay | Full clone | VM created from the gallery image version | Instance launched from the AMI | Snapshot restore |
| `Deferred` install | Installer as a read-only virtio disk, hot-unplugged when installed | Installer CD-ROM | Installer CD-ROM, ejected when installed | Not recorded yet | Not supported: no install media in a cloud | Not supported: no install media in a cloud | Not supported: no install media |
| vTPM | swtpm per guest | vTPM, needs a KMS | swtpm via libvirt | Not recorded yet | Trusted Launch vTPM | NitroTPM 2.0, on a UEFI `TpmSupport=v2.0` AMI and a type that supports it. None on a Mac | None (`tpmEnabled` refused) |
| EK certificate source | **Read on the host**, where it was minted | Read from vCenter | Reported by the guest | Not recorded yet | **None**: an Azure AK certificate instead, chaining to Microsoft's vTPM root | **None**: the EK **public keys** (RSA-2048, ECC P-384) read host-side with `GetInstanceTpmEkPub` | None: no vTPM |
| Confidential enclave (`nitroEnclave`) | No (refused) | No (refused) | No (refused) | No (refused) | No (refused) | One [Nitro Enclave](ec2.md#10-nitro-enclaves) per instance, EIF built in and measured by banlieue; verified live 2026-12-28 (`amd64`, single machines and pools) | No (refused) |
| `GuestReady` signal | vsock report | `guestinfo` | `qemu-guest-agent` file read | Not recorded yet | The VM's provisioning state, which the image itself reports ready | A `/dev/kmsg` line naming the instance, read from the serial console with `GetConsoleOutput`. A Mac has no readable console: EC2's instance status check, which does not show that user data ran | The service's `RUNNING` state, reached only after the image's `/run` hook answered |
| UEFI Secure Boot | **No**: no persistent UEFI variables | Yes | Yes (OVMF secboot, SMM) | Not recorded yet | Yes, with Trusted Launch | No (`trustedBoot` refused) | No (`trustedBoot` refused) |
| Live migration | No: a move between hosts of one zone has its API, no controller yet (roadmap 14) | No | No | No | No | No | No (a move is refused) |
| Snapshots | No (roadmap 10 not started) | No | No | Not recorded yet | No | No | No (the image snapshot is the service's, not a VM snapshot) |
| Warm pools | Yes | Yes | Yes | Not yet (roadmap 17 phase E) | Not yet (roadmap 23 phase F) | Yes, verified live 2026-11-30, sealed pools included (roadmap 24 phase F). Not tested with Macs | Yes, verified live 2026-12-10 (roadmap 25 phase F); warm members may sleep suspended, and members are recycled before their 8 hours end |

## Performance through banlieue

Measured with `make provider-bench`
(`crates/banlieue-controller/tests/bench_provider.rs`): create a
`VirtualMachine`, time each stage from the API, log in over SSH, wait for
the guest to **settle** (its boot unchanged for 60 s and systemd up), run
one fixed workload as root, delete it. Each cell is the median, with the
min–max range, over the runs. Times are from `VirtualMachine` creation.

<!-- provider-bench:begin (scripts/provider-bench-table.py output) -->
| Metric | `cloud-hypervisor` | `libvirt` | `cloud-hypervisor-kairos` | `ec2` | `lambda-microvms` |
| --- | --- | --- | --- | --- | --- |
| VirtualMachine created → scheduled (s, lower is better) | 0.5 (0.5–0.6) | 0.5 (0.5–0.6) | 0.5 (0.5–0.6) | 0.5 (0.5–0.5) | 0.5 (0.5–0.5) |
| → infrastructure provisioned (s, lower is better) | 4.7 (4.1–4.7) | 2.1 (2.1–2.1) | 5.2 (4.6–5.7) | 7.2 (6.6–7.2) | 4.1 (1.5–4.6) |
| → `Ready` (s, lower is better) | 4.7 (4.1–4.7) | 2.1 (2.1–2.1) | 5.2 (4.6–5.7) | 7.2 (6.7–7.2) | 4.1 (1.5–4.6) |
| → first address (s, lower is better) | 34.7 (34.4–34.8) | 32.3 (32.1–32.3) | 65.2 (65.0–66.5) | 7.2 (6.7–7.2) | 4.1 (1.6–4.6) |
| → `GuestReady` (the guest reports, no SSH) (s, lower is better) | n/a | n/a | n/a | 42.8 (41.8–79.6) | 4.1 (1.6–4.6) |
| → sshd answers (s, lower is better) | 34.7 (34.4–34.8) | 32.3 (32.1–32.3) | 65.2 (65.0–66.5) | n/a | n/a |
| → SSH login (s, lower is better) | 35.3 (34.9–35.3) | 32.7 (32.6–32.8) | 65.9 (65.8–71.5) | n/a | n/a |
| → settled (boot stable 60 s, systemd up) (s, lower is better) | 35.0 (35.0–35.0) | 33.0 (33.0–33.0) | 151 (148–159) | n/a | n/a |
| Boots before settled (count, lower is better) | 1 (1–1) | 1 (1–1) | 2 (2–2) | n/a | n/a |
| delete → VirtualMachine gone (s, lower is better) | 5.7 (5.7–7.9) | 6.6 (1.1–8.1) | 6.8 (6.6–7.2) | 24.0 (23.5–26.0) | 5.8 (5.6–6.1) |
| CPU: sha256 of 4 GiB (s, lower is better) | 14.1 (14.1–14.2) | 12.3 (11.5–13.2) | 14.4 (14.0–14.5) | n/a | n/a |
| CPU: shell loop, 300k (s, lower is better) | 0.5 (0.5–0.5) | 0.4 (0.4–0.4) | 0.5 (0.5–0.5) | n/a | n/a |
| Memory: copy 32 GiB (MB/s, higher is better) | 16100 (15600–16200) | 22300 (22200–22300) | 16200 (15900–16400) | n/a | n/a |
| Disk: sequential write, 1 GiB, direct (MB/s, higher is better) | 541 (530–643) | 969 (901–1100) | 259 (188–420) | n/a | n/a |
| Disk: sequential read, 1 GiB, direct (MB/s, higher is better) | 1400 (1300–2100) | 2200 (2000–3400) | 1500 (1200–1700) | n/a | n/a |
| Disk: 4 KiB writes, 64 MiB, direct (MB/s, higher is better) | 8.2 (7.6–15.0) | 53.7 (26.4–70.9) | 50.2 (14.2–56.3) | n/a | n/a |
| Disk: 4 KiB reads, 64 MiB, direct (MB/s, higher is better) | 101 (96–124) | 35.7 (7.7–93.0) | 87.1 (78.4–92.0) | n/a | n/a |
| Runs | 3 | 3 | 3 | 3 | 4 |

- `cloud-hypervisor`: guest CPU Intel(R) Xeon(R) CPU E5-2630 v3 @ 2.40GHz; class ch-small; measured 2026-09-27.
- `libvirt`: guest CPU Intel(R) Core(TM) i5-9400 CPU @ 2.90GHz; class bench-small; measured 2026-09-27.
- `cloud-hypervisor-kairos`: guest CPU Intel(R) Xeon(R) CPU E5-2630 v3 @ 2.40GHz; class ch-small; measured 2026-09-27.
- `ec2`: no SSH (`BANLIEUE_BENCH_GUEST=none`), so no guest rows; class ec2-small; measured 2026-12-02.
- `lambda-microvms`: no SSH (`BANLIEUE_BENCH_GUEST=none`), so no guest rows; guest CPU unknown; class lmvm-small; 4 of 5 runs (one timed out on a client bug since fixed); measured 2026-12-10.
<!-- provider-bench:end -->

**Environment.**

- `cloud-hypervisor`: Debian 13 generic cloud image (the same image the
  libvirt column uses), 2 vCPU, 4 GiB, 20 GiB OS disk; two 8-core Intel
  Xeon E5-2630 v3 (32 threads), one Samsung 860 EVO SSD, ext4; bridge
  `virbr0`.
- `cloud-hypervisor-kairos`: the same host and shape, with a Kairos Ubuntu
  24.04 image, which reboots once after its first boot (it grows its
  persistent partition). *Settled* therefore includes a second boot, and
  the disk rows measure Kairos's `COS_PERSISTENT` (ext2) rather than an
  ext4 root.
- `libvirt`: the same Debian 13 image and shape, on a **different
  host**: one 6-core Intel Core i5-9400 (no SMT), one WD SN530 NVMe SSD,
  ext4; QEMU/KVM via libvirt. The provider talks to `libvirtd`
  over mutual TLS from outside the host, as it does in a cluster.
- `ec2`: one region, `t3.small` (2 vCPU, **2 GiB**), 10 GiB `gp3` root, a
  pre-laid Kairos image published by banlieue; the provider in the
  cluster, the guests on private addresses only. The runner cannot reach
  them, so the run used `BANLIEUE_BENCH_GUEST=none`: no login, no settle,
  no workload, and its timings stop at `GuestReady`, the guest's own report
  that its user data applied.
- `lambda-microvms`: `ca-central-1`, a `Provider` rendered by the operator
  in the cluster, a MicroVM image built by banlieue from the sample build
  context. **Not the standard shape:** class `lmvm-small` is 1 vCPU and
  1 GiB on the service's size 512, the size the image was built for. A
  MicroVM has no SSH, so the run used `BANLIEUE_BENCH_GUEST=none` and its
  timings stop at `GuestReady`, the service's `RUNNING` after the image's
  `/run` hook answered. Five runs, four counted: the first timed out on a
  client bug (the status of a just-launched MicroVM could not be read),
  fixed in the next release.

**Reading it.** *Ready* is when the provider reports the machine running;
*first address* and *login* are what a user waits for. CPU and memory rows
mostly measure the host CPU. The 4 KiB write row depends heavily on the
guest's filesystem (Debian's ext4 root and journal against Kairos's ext2
persistent partition, on the same host and hypervisor: 8 MB/s against
50 MB/s), which is why columns should use the same image.

**Cloud Hypervisor against libvirt, through banlieue.** The two columns
ran on different hardware, so only the control-plane rows compare the
providers; the CPU, memory and disk rows mostly compare the hosts (a newer
desktop CPU with faster memory, and NVMe against SATA), and the same-host
table below is the fair comparison of the hypervisors.

- *Ready* comes about 2.5 s sooner on libvirt (2.1 s against 4.7 s). The
  Cloud Hypervisor provider does more before it reports: it creates a tap,
  writes the seed, starts a systemd unit and waits for the VMM's API
  socket, where libvirt defines and starts a domain in two RPCs.
- A user waits about the same on both: login at 32.7 s and 35.3 s. Almost
  all of it is the guest's firmware, GRUB and cloud-init, which the
  provider does not affect.
- Both guests settle on their first boot, and deletion takes 6–7 s on both.
- libvirt's 4 KiB direct reads varied from 7.7 to 93 MB/s across its three
  runs; treat that row as noise until it is rerun.

**Reading the EC2 column.** EC2 assigns the private address at launch, so
*first address* comes with *Ready* (7 s), and the useful number is
`GuestReady` at 42.8 s (one run took 79.6 s, likely EBS loading a fresh
snapshot's blocks on first read). Deletion takes about 24 s, the time EC2
takes to terminate the instance and delete its volume, which the provider
waits for. These rows compare with the other columns; the guest rows do not
exist for it.

**Amazon EC2: pool numbers through banlieue (2026-11-30).** From roadmap 24's
e2e suites against a real account, through the provider and controller, one
suite at a time:

| Suite | Readiness | Warm-up | Claim bound | Refill (1 member) |
| --- | --- | --- | --- | --- |
| `make ec2-pool-e2e` | `GuestReady`, unsealed | 140 s (2 members, 2 zones) | 5 s | 135 s |
| `make ec2-sealed-pool-e2e` | `GuestReady`, sealed (`tpmEnabled`) | 145 s (2 members, 2 zones) | bound | 115 s |

A single machine (`make ec2-e2e`) reached `GuestReady`, provisioned and an
address 145 s after scheduling, powered off in 10 s, on in 5 s, and deleted
in 65 s. In the same runs, 2 of about 20 first boots failed in the guest and
were replaced by the pool, an upstream Kairos race fixed since 2026-12-01 by
publishing EC2 images pre-laid (20 of 20 first boots since). These are e2e
timings, not the harness's rows above, so they do not compare row for row.

**Amazon EC2: trial measurement.** Before banlieue had its own guest layer,
the roadmap 24 investigation measured `RunInstances` to `GuestReady` outside
the harness, with the trial's guest layer: **144 to 156 s** for the first
unsealed images' first boot, **49.9 s** for a sealed image from a pre-laid
8 GiB template that grows on first boot, and **40 s** for a restart. They do
not compare row for row with the column above.

**Reading the Lambda MicroVMs column.** A MicroVM restores a snapshot,
so there is no boot: the address (the endpoint) arrives with `Ready`, and
`GuestReady` with it, about 4 s after creation. Deletion takes about 6 s,
until the provider sees the MicroVM `TERMINATED`. The shape is smaller than
the other columns' (1 vCPU, 1 GiB), so the rows compare control planes,
not guests of the same size.

**AWS Lambda MicroVMs: phase 0 measurement.** Measured by hand against the
service in `ca-central-1` before banlieue drove it (512 MiB, `arm64`), not
through the harness: an image build took **169 s** from create to `CREATED`;
`RunMicrovm` to `RUNNING` (after the image's `/run` hook answered) **1.2 to
2.0 s**; suspend and resume about **1.1 s** each, memory kept; the first
authenticated request 1.9 s cold, then 0.8 s and 0.13 s. They do not compare
row for row with the columns above.

**Sandbox pools.** Stage-by-stage timings for a `tpmEnabled`, `Deferred`
`VirtualMachinePool` on Cloud Hypervisor, from pool creation through claim,
refill and release, are in
[Cloud Hypervisor pool timings](../reference/cloud-hypervisor-pool-timings.md).

## The hypervisors alone, same host

Before banlieue drove either, the two KVM hypervisors were compared directly
on the same host, disk image and guest (roadmap 09, 2026-09-26), five runs
each: Cloud Hypervisor v53 against QEMU (q35 + OVMF), with the guest's own
firmware and bootloader, and with direct kernel boot (`dkb`).

| Metric | Cloud Hypervisor | QEMU | CH, direct kernel boot | QEMU, direct kernel boot |
| --- | --- | --- | --- | --- |
| Start → kernel (s) | 13.6 | 14.2 | 0.4 | 0.5 |
| Start → login prompt (s) | 39.6 | 41.6 | 32.0 | 28.4 |
| VMM memory at login (RSS, MiB) | 1397 | 1905 | 1301 | 1950 |
| CPU: sha256 of 4 GiB (s) | 13.7 | 13.8 | 13.7 | 14.0 |
| Memory: copy 32 GiB (MB/s) | 15900 | 16100 | 16600 | 15700 |
| Disk: sequential write, direct (MB/s) | 611 | 538 | 581 | 535 |
| Disk: sequential read, direct (MB/s) | 1600 | 1600 | 1600 | 1500 |
| Disk: 4 KiB writes, direct (MB/s) | **53.2** | 38.2 | 57.8 | 40.3 |
| Disk: 4 KiB reads, direct (MB/s) | **90.7** | 51.2 | 84.1 | 45.0 |

Compute is the same (it is the same CPU); Cloud Hypervisor uses about a
quarter less memory per guest, and does about 40 % more 4 KiB direct writes
and 75 % more 4 KiB direct reads. Most of a boot is firmware and GRUB (about 15 s on both), which direct
kernel boot removes.

## Adding a column

The harness needs only banlieue's API and SSH to the guests, so the same
command measures any provider:

```sh
export KUBECONFIG=~/.kube/<cluster>.yaml
BANLIEUE_BENCH_PROVIDER=<Provider name> \
BANLIEUE_BENCH_IMAGE=<VMImage ready for it> \
BANLIEUE_BENCH_CLASS=<VMClass: 2 vCPU, 4 GiB, 20 GiB disk> \
BANLIEUE_BENCH_LABEL=vsphere \
  make provider-bench                       # 3 runs by default
scripts/provider-bench-table.py target/provider-bench/*.jsonl
```

- Use the same shape (2 vCPU, 4 GiB, 20 GiB) and, where the backend allows,
  the same Kairos image; say so in the environment notes if not.
- The machine running it must reach the guests' addresses on port 22. The
  user-data creates a `bench` user with the run's own SSH key and sudo
  (cloud-init's `sudo:` and Kairos's `admin` group).
- `BANLIEUE_BENCH_PLACEMENT=any` drops the placement selector, for a
  provider too old to label its failure domain `name=<Provider>`, on a
  cluster where it is the only one.
- Paste the table between the `provider-bench` markers above, add the
  environment line, move the column's status mark at the top, and bump the
  date. Results never include host names or addresses; the harness records
  only the CPU model the guest sees.
