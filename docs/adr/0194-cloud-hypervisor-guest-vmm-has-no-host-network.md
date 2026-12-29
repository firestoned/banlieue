<!--
Copyright (c) 2026 Erick Bourgeois, banlieue
SPDX-License-Identifier: Apache-2.0
-->
# 0194: A Cloud Hypervisor guest's VMM, and its vTPM, have no host network

- **Status:** Accepted
- **Date:** 2026-12-19
- **Deciders:** Erick Bourgeois
- **Amends:** [ADR-0063](0063-cloud-hypervisor-host-supervision.md) Decision 3 (the guest unit's sandbox) and [ADR-0065](0065-cloud-hypervisor-vtpm-and-deferred-install.md) Decision 1 (the swtpm unit's sandbox)
- **Related:** [ADR-0144](0144-sandbox-segment-and-egress-gateways-on-a-cloud-hypervisor-host.md) (the sandbox segment and its egress gateways, which this closes a way around); [ADR-0127](0127-move-a-cloud-hypervisor-vm-between-hosts-in-a-zone.md) (moves, whose migration stream the provider relays); [ADR-0136](0136-cloud-hypervisor-guests-get-whole-pci-devices-through-vfio.md) (VFIO devices); [ADR-0139](0139-hosts-without-systemd-userdb-or-cgroup-v2.md) (directives and the systemd 239 baseline); [ADR-0195](0195-the-vtpm-runs-under-its-own-uid-not-the-guests.md) (the vTPM's own uid)

## Context

Each Cloud Hypervisor guest runs as `banlieue-ch@<guest uid>.service`
(`deploy/provider-cloud-hypervisor/host/banlieue-ch@.service`): its own uid, no
capabilities, `NoNewPrivileges`, `ProtectSystem=strict`, `ProtectHome`,
`PrivateTmp`, `PrivateIPC`, a read-only `/dev` and `DevicePolicy=closed` with
`/dev/kvm`, `/dev/net/tun` and the VFIO nodes. The unit sets nothing about the
network. A guest that escapes into its VMM therefore holds an ordinary process
on the host that may open TCP, UDP, netlink, packet and vsock sockets, from the
host's own addresses, limited only by Cloud Hypervisor's own seccomp filters and
Landlock (`landlock: true`, `crates/banlieue-provider-cloud-hypervisor/src/plan.rs`).
Neither is a network policy: the VMM's seccomp filter allows `socket` and
`connect` for its own needs, and Landlock's network rules cover TCP bind and
connect only on recent kernels and are not configured by banlieue.

That reaches around two decisions. ADR-0144 isolates a sandbox's tap on the
sandbox bridge and sends its traffic through the egress gateways, and the host
drops sandbox-bridge traffic to itself; an escaped VMM never touches the bridge,
it speaks from the host's addresses, to the host's own services (the provider's
listeners, SSH, the libvirt and move listeners, a cluster API reachable from the
host) and to anything the host can route to. The threat model's TB-9 records the
file, device and IPC containment of an escaped VMM and not this. The
`banlieue-vfio@.service` grant unit already shows the intended shape:
`PrivateNetwork=yes`, `RestrictAddressFamilies=AF_UNIX`.

What a VMM actually needs from the network stack, read from Cloud Hypervisor's
source (v55, `net_util/src/tap.rs`, `net_util/src/open_tap.rs`) and banlieue's:

- **The tap.** The provider creates each tap, persistent, owned by the guest uid,
  joined to its bridge and up (`host.rs::ensure_taps`,
  `sys.rs::ensure_tap_isolated`), and names it in the VM config. Cloud
  Hypervisor opens `/dev/net/tun` and attaches by name with `TUNSETIFF`; the
  interface ioctls it then issues (`SIOCGIFFLAGS`/`SIOCSIFFLAGS`, `SIOCGIFMTU`,
  `SIOCGIFHWADDR`) go through an unbound `AF_UNIX` datagram socket
  (`create_unix_socket`). It opens an `AF_INET` or `AF_INET6` socket only to set
  an address on the tap (`set_ip_addr`), which happens only when the VM config
  carries `ip=`; banlieue's NIC plan has no such field (`PlannedNic`: id, tap,
  MAC). Guest frames are `read`/`write` on the tun fd, not on a socket.
- **The API socket, the vsock backend, the vTPM.** Unix sockets: the API socket in
  the run directory, the vsock device's host socket and the guest's
  `<socket>_<port>` connections, swtpm's control socket.
- **Moves (ADR-0127).** The VMM's `send-migration` and `receive-migration` use
  `unix:` URLs in the guest's run directory (`moving.rs`); the provider, not the
  VMM, holds the TCP and TLS connection to the other host and relays the stream.
- **VFIO, hugepages.** No socket. Cloud Hypervisor reads `/proc/self/*` and a few
  `/sys` paths, and writes neither.

`PrivateNetwork=` is not an option for the VMM: the tap is in the host's network
namespace and is attached by name, so a private namespace would hide it (a
`TUNSETIFF` there would create a new, unconnected tap).

## Decision

### 1. The VMM may create unix sockets only, and no IP traffic leaves its cgroup

`banlieue-ch@.service` gains:

```ini
RestrictAddressFamilies=AF_UNIX
IPAddressDeny=any
```

`RestrictAddressFamilies=` is a seccomp filter on `socket(2)`: every family but
`AF_UNIX` fails with `EAFNOSUPPORT`, including `AF_INET`, `AF_INET6`,
`AF_NETLINK`, `AF_PACKET` and `AF_VSOCK`. A seccomp filter cannot be removed by
the process it confines, so it holds after an escape into the VMM, and it is
inherited by anything the VMM could exec. `IPAddressDeny=any` is the second,
independent layer: a cgroup BPF filter that drops every IP packet sent or
received by a socket of the unit, should any IP socket exist. Neither affects
the guest's traffic, which the VMM moves on the tun fd and which the cgroup
filter does not see.

No `IPAddressAllow=` is set, and no address family is added for a future need:
a change that needs one (an `ip=` on a tap, a TCP migration URL) changes this
ADR first.

### 2. The VMM keeps the host network namespace

No `PrivateNetwork=` (Context). The tap, `/dev/kvm` and the VFIO nodes stay the
only devices (`DevicePolicy=closed`, unchanged), and `PrivateUsers=` stays out:
a user namespace would cut the VMM off from `kvm`'s group and the guest-owned
VFIO group node.

### 3. The rest of the cheap sandbox, on the VMM and on swtpm

Both `banlieue-ch@.service` and `banlieue-swtpm@.service` gain options that
remove kernel surface neither process uses, all known to systemd 239 so ADR-0139's
baseline is unchanged:

| Option | What an escaped VMM loses |
| --- | --- |
| `CapabilityBoundingSet=` (empty) | Any capability, ever, even through a file capability (`NoNewPrivileges` already blocks setuid) |
| `RestrictNamespaces=yes` | Creating namespaces: the first step of most unprivileged-user-namespace kernel exploits |
| `ProtectKernelModules=yes` | Explicit module loading (`init_module`, `finit_module`), and the module tree |
| `LockPersonality=yes` | Changing the execution domain |
| `RestrictRealtime=yes` | Realtime scheduling, with which it could starve the host's CPUs |
| `MemoryDenyWriteExecute=yes` | Writable-and-executable mappings: shellcode needs one; the VMM never makes one |
| `SystemCallArchitectures=native` | The 32-bit and x32 syscall entry points, a historical source of filter bypasses |

swtpm also gains `RestrictAddressFamilies=AF_UNIX`, `IPAddressDeny=any` and
`PrivateNetwork=yes`: its one channel is the control socket in the filesystem,
which a network namespace does not affect.

Considered and left out:

- `ProtectKernelTunables=` and `ProtectControlGroups=`: both imply
  `MountAPIVFS=yes`, which mounts `/dev` afresh over `ReadOnlyPaths=/dev`.
  Measured on systemd 257: with either one, a process in the unit could create
  files in `/dev/shm` again, undoing the control that keeps two escaped VMMs
  from sharing files there (ADR-0063, amended 2026-11-16); with neither,
  `/dev/shm` stayed read-only. What they would add is small for a process with
  no capabilities: `/proc/sys`, `/sys` and the cgroup tree are root's to write.
  The provider unit leaves them out for the same reason.
- `ProtectClock=`: it implies `DeviceAllow=char-rtc r`, widening the device list,
  and an unprivileged process cannot set the clock.
- `ProtectKernelLogs=` (systemd 244), `ProtectProc=invisible` and `ProcSubset=pid`
  (247), `RestrictSUIDSGID=` (242): each booted a guest in the first round of
  the live test below, but each is
  above ADR-0139's 239 baseline, so it would be a versioned directive every RHEL 8
  host must accept by name. What each adds is small next to what is set
  (`DevicePolicy=closed` already denies `/dev/kmsg`; other users' `/proc`
  entries show only command lines; `NoNewPrivileges` already defeats setuid). A
  later change may add them with the versioned entries ADR-0139 requires.
- `SystemCallFilter=`: Cloud Hypervisor installs its own per-thread seccomp
  filters, tighter than any systemd group; a second filter would have to track
  every VMM release.
- `PrivateDevices=`: would remove `/dev/kvm` and `/dev/net/tun`.

### 4. Pinned by tests, proven on a host

`crates/banlieue-host/src/render_tests.rs` pins the rendered units:
`the_guest_vmm_opens_unix_sockets_only`,
`the_guest_vmm_keeps_the_host_network_namespace_and_its_devices`,
`the_vtpm_opens_unix_sockets_only` and
`the_guest_units_set_nothing_that_undoes_the_read_only_dev`. `crates/banlieue-host/src/hardening.rs`
lists the three new baseline directives (`IPAddressDeny`, `RestrictNamespaces`,
`RestrictRealtime`).

Measured on a Debian 13 host (systemd 257, kernel 6.12, Cloud Hypervisor v55.0
as installed there), with transient units carrying exactly the guest unit's
properties plus this ADR's, a throwaway uid outside the guest range and a tap
of its own:

- A guest (the host's kernel and a busybox initramfs) booted with `--landlock`,
  a persistent tap owned by the uid, a vsock device and a vTPM. From inside it
  pinged the host end of the tap (three of three replies), opened a vsock
  connection to a host listener on port 1025 (the message arrived), and saw
  `/dev/tpm0`; the VMM exited cleanly when the guest powered off. The same boot
  under the old property set behaved identically.
- A probe with the same properties: TCP to `127.0.0.1` and to the host's tap
  address, UDP to an off-host documentation address, and `socket()` for
  `AF_INET6`, `AF_NETLINK`, `AF_PACKET` and `AF_VSOCK` were all refused
  (`EAFNOSUPPORT`); `AF_UNIX` was allowed. Under the old set the TCP and UDP
  probes succeeded and every family but `AF_PACKET` opened. With
  `IPAddressDeny=any` alone (no family filter) the TCP probes timed out and the
  UDP send was refused (`EPERM`), and the guest's network still worked.
- Two VMMs under the new set migrated a running guest from one to the other
  over a `unix:` socket, the way a move does; the destination reported
  `Running`.
- swtpm under its new set served the VMM above.
- Inside the unit, `/dev/shm` stayed read-only under the final set (and became
  writable when `ProtectKernelTunables=` or `ProtectControlGroups=` was added,
  which is why they are not in it).

Not proven live: a guest with a VFIO device (no device on the test host) and
hugepages. The source review in Context covers both; `tests/e2e_gpu.rs` on a
device host is the check.

## Consequences

- An escaped VMM has no network of its own: it can reach the host and the
  network only through what its guest could already reach on its tap, so
  ADR-0144's isolation and the gateways hold even after an escape. Local
  services listening on unix sockets remain reachable as far as file
  permissions allow, as before.
- On a host with a v1 cgroup hierarchy `IPAddressDeny=` is not enforced (systemd
  logs that BPF firewalling is unavailable); `RestrictAddressFamilies=` carries
  the restriction alone there.
- Installing the change rewrites the two templates. A running VMM or swtpm keeps
  the sandbox it started with; each picks up the new one at its next start
  (power cycle, restart, move). Nothing else changes for the provider.
- A future feature that needs an IP socket in the VMM (an `ip=` on a tap, a TCP
  migration URL, a vhost-user backend over TCP) fails closed with
  `EAFNOSUPPORT` and needs this ADR amended.

### Threat model (STRIDE)

- **Elevation of privilege, Information disclosure** (TB-9): an escaped VMM
  reaching host services or the network from the host's addresses. Controlled
  by Decision 1.
- **Tampering, Spoofing** (TB-19): an escaped sandbox VMM sending traffic that
  bypasses port isolation and the gateways. Controlled by Decision 1.
- **Elevation of privilege** (TB-9): kernel attack surface reachable from the
  VMM (namespaces, 32-bit syscalls, writable mappings). Reduced by Decision 3.
- **Denial of service**: realtime scheduling from an escaped VMM. Controlled by
  Decision 3.

### Post-quantum posture

No cryptography is added or changed. The move link stays the provider's TLS
connection with `X25519MLKEM768` as its only key exchange (ADR-0127); this ADR
only confirms the VMM never holds that connection.
