<!--
Copyright (c) 2026 Erick Bourgeois, banlieue
SPDX-License-Identifier: Apache-2.0
-->
# 0063 — Host supervision: systemd units over D-Bus

- **Status:** Accepted
- **Date:** 2026-09-27
- **Proposed:** 2026-09-25
- **Deciders:** Erick Bourgeois
- **Amended by:** [ADR-0139](0139-hosts-without-systemd-userdb-or-cgroup-v2.md): Decision 3 (guest accounts may be files-database accounts on a host without userdb); [ADR-0195](0195-the-vtpm-runs-under-its-own-uid-not-the-guests.md): Decisions 3 and 5: a vTPM account per guest uid, and the vTPM's state and socket directory owned by it
- **Amended:** 2026-09-26 (Decision 4: taps by tun/bridge ioctls, not
  `rtnetlink`, and one digit longer for the NIC index; Decision 5: machine
  and run directories are `2770` guest-uid:banlieue under `0711` roots;
  Decision 3: guest uids are registered with NSS as userdb records, each
  with a private group; all found while implementing, the last two on the
  first live run); 2026-09-27 (Decision 1: **root-owned template units, not transient
  units**, a security fix; see *Amendment 2026-09-27*); 2026-11-15
  (Decision 6: `/dev` is read-only to the provider, and its only device
  beyond the standard pseudo-devices is `/dev/net/tun`); 2026-11-16
  (Decision 6: `/sys` and `/proc` read-only to the provider too, without
  `ProtectKernelTunables=`/`ProtectControlGroups=`, and it leaves the kvm
  group; Decision 3: every template gets a read-only `/dev` and a private
  IPC namespace); 2026-12-07 (Decisions 4 and 5: the guest's vsock has a
  directory of its own, the one directory Landlock lets the VMM write to,
  so a guest-initiated reboot no longer kills the VMM; see *Amendment
  2026-12-07*)
- **Related:** [ADR-0060](0060-cloud-hypervisor-first-class-provider-topology.md)
  (host-resident provider), [ADR-0061](0061-banlieue-cloud-hypervisor-vmm-client.md)
  (the socket this ADR places), [ADR-0062](0062-cloudhypervisormachine-inframachine-contract.md)
  (machine identity and deletion order),
  [ADR-0065](0065-cloud-hypervisor-vtpm-and-deferred-install.md) (the swtpm
  unit); roadmap 09 phase 3.

## Context

Something on the host must start one `cloud-hypervisor` process per guest,
and one `swtpm` per `tpmEnabled` guest. It must also keep them running,
limit their resources, create their tap devices, and tear everything down
on delete. Roadmap 09's stop condition adds a hard requirement: **restarting
or upgrading the provider must not disturb a running guest.**

Options:

1. **Child processes of the provider.** They die with the provider, and an
   upgrade restarts every guest. Fails the stop condition outright.
2. **`systemd-run`.** A subprocess in the reconcile path (ADR-0011), and its
   output is text to parse.
3. **Unit files written to `/etc/systemd/system`.** The provider writes to
   system configuration, a crash can leave stale files, and units then
   survive a host reboot on their own, disagreeing with the cluster's
   desired state.
4. **Transient units created with `StartTransientUnit` over D-Bus.** systemd
   owns the processes; the provider asks for them by name, with typed
   properties, over an API. They vanish on host reboot, and the reconciler
   recreates what the cluster says should run.

## Amendment 2026-09-27: root-owned template units, not transient units

**Why.** polkit's `manage-units` action tells a rule only the unit name and
the verb. With transient units, the provider *describes* the unit it
starts, so whoever holds the provider's user could call
`StartTransientUnit` with an allowed name (`banlieue-ch-<uuid>.service`)
and `User=root`, `ExecStart=` anything: the `banlieue` user was root on the
host. Found by review during roadmap 09, before any release; verified
closed on a host (below).

**Decision.** The provider starts instances of four **template units**
that the bootstrap installs root-owned in `/etc/systemd/system`
(`deploy/provider-cloud-hypervisor/host/`):

| Template | Instance | Runs as |
| --- | --- | --- |
| `banlieue-ch@.service` | guest host uid | `User=%i`, `Group=%i`, `kvm` |
| `banlieue-swtpm@.service` | guest host uid | `User=%i`, `Group=%i` |
| `banlieue-swtpm-setup@.service` | guest host uid | `banlieue` (reads the EK CA key) |
| `banlieue-ch-import@.service` | `VMImage` UID | `banlieue` |

What runs, as whom, and in which sandbox is in the file; the provider
chooses only the instance. Per-guest paths are therefore keyed by the
guest's host uid, which the template derives from `%i`: the run directory
is `<run root>/<uid>/`, TPM state `<state root>/tpm/<uid>/`. The machine
directory stays `<storage class>/<machine UID>/`, reached through
`ReadWritePaths=` on the storage roots and confined by its `2770` mode. The
two templates that run as the provider's own user read their
machine-specific arguments (`--vmid`, the image reference) from an
`EnvironmentFile=` the provider writes in `<state root>/units/` (`0700`);
values are refused unless they are single safe words. That grants nothing
the provider's user does not already have.

The polkit rule allows `start`, `stop` and `reset-failed` on
`banlieue-(ch|swtpm|swtpm-setup)@<uid>.service` **only for a uid inside the
guest range** (rendered from the host's `[guests]`), and on
`banlieue-ch-import@<uuid>.service`, plus `set-property` on VMM instances
for their runtime `MemoryMax`. Two systemd behaviours make this sound,
both checked on a host: `StartTransientUnit` refuses a name that has a unit
file ("already loaded or has a fragment file"), so an allowed name cannot
be reused for a transient unit; and `SetUnitProperties` on a unit with a
file accepts only resource-control properties (`User`, `ExecStart`,
`Environment`, `ReadWritePaths` are refused).

Option 3 was rejected for files *the provider* writes. These are written by
the bootstrap, as root, once; the provider cannot write
`/etc/systemd/system`.

**Verified 2026-09-27, as the `banlieue` user on a bootstrapped host:** a
transient unit under the old name with `User=root`, a transient unit under
a template instance name, `banlieue-ch@0.service`, `set-property User=root`,
`set-property` on a swtpm instance and stopping `cron.service` are all
refused; `set-property MemoryMax` on a guest instance is allowed. The
policy is also exercised by `scripts/test-cloud-hypervisor-polkit.js` (22
cases), and `make ch-e2e` and `make ch-vtpm-e2e` pass on the templates.

**Consequences.** Adding a unit kind means a new template in the
bootstrap, not only code. Host-reboot behaviour is unchanged: instances
are not enabled, so nothing starts on boot until the provider starts it.
`BindsTo=` between the VMM and swtpm (Decision 1) was never implemented;
the provider orders them (swtpm, then its socket, then the VMM) and stops
the VMM first.

## Amendment 2026-12-07: the vsock gets a directory the VMM may write to

**What broke.** Every new `Deferred` guest lost its VMM once, at the
installer's own reboot: `VmReboot(... CreateVsockBackend(UnixBind(Address
in use)))`, then the unit failed and the provider recreated the VM. Cloud
Hypervisor (v55.0 measured) reboots by recreating the VM in the same
process. The old vsock device unlinks its socket when it shuts down, and
the new one binds it again. With Landlock on, the VMM's own rule gives the
socket's directory `MakeSock` only, not `RemoveFile`, so the unlink is
denied, the error is ignored and the bind fails. A reboot without Landlock,
on the same guest, works. The upstream fix (grant `RemoveFile` there too)
is proposed to Cloud Hypervisor; until a release carries it, banlieue
grants the right itself.

**Decision.** The vsock socket moves from `<run dir>/vsock.sock` to
`<run dir>/vsock/vsock.sock`, with its port listeners (`vsock.sock_1024`,
`vsock.sock_1025`) beside it. The provider creates that directory with the
run directory, same owner and mode, and `vm.create` adds one Landlock rule,
write on that directory and nothing wider (`types.rs`). Write is the
narrowest grant that includes `RemoveFile`, and Landlock grants it per
directory, never per file, so the socket needs a directory of its own:
granted on the run directory itself, it would also let the VMM unlink or
replace `api.sock` and `swtpm.sock`. In the vsock directory the VMM can
reach only its own socket and the listeners the provider made for it.

**A VM created before this keeps the old path** until it is next created:
the VMM holds its configuration in memory, and a move carries it to the
destination unchanged. The provider therefore reads the vsock socket from
`vm.info` and puts the listeners beside it (`MachinePlan::following_live_vsock`).
It follows only `<run dir>/vsock.sock`, the one path an earlier provider
used: the VMM runs as the guest, and the provider never binds a socket
where a guest asked it to. Listeners now start once the VMM answers,
before `vm.create` and `vm.boot`, rather than before the VMM starts; a
guest still cannot connect before they exist. Such a VM still loses its
VMM on its next reboot, and comes back on the new path for good.

## Decision

### 1. Option 4, with `zbus`

> **Amended 2026-09-27: superseded by template units** — see *Amendment
> 2026-09-27* below. The text of this decision is kept as the record of
> what was built first.

One transient unit per guest, **`banlieue-ch-<machine-uid>.service`**,
created with `org.freedesktop.systemd1.Manager.StartTransientUnit` through
`zbus` (pure Rust, no libsystemd). For `tpmEnabled`, a sibling
**`banlieue-swtpm-<machine-uid>.service`**. The VMM unit carries
`BindsTo=` and `After=` on it, so the TPM is up before the VMM and a dead
swtpm takes the VMM down with it rather than leaving a guest with no TPM.

The unit set lives only in systemd's runtime state, so a host reboot clears
it. After a reboot the provider starts the machines whose
`desiredPowerState` is `On`, from the CRs. Kubernetes, not the host, is the
source of truth.

### 2. The provider re-adopts and never trusts its memory

On start, and on every resync, the provider lists units matching
`banlieue-ch-*` and `banlieue-swtpm-*` (`ListUnitsByPatterns`) and matches
them to machines by UID.

- A unit whose machine exists is **adopted**: no restart, no reconfigure.
- A unit whose machine is confirmed gone (a `404` from the API server, not
  a cache miss) is torn down through the normal deletion path
  (ADR-0062 Decision 8).
- A machine with no unit is started if it should be running.

It keeps no list of its own of what is running.

### 3. Each guest runs as its own unprivileged uid

Both units run as a per-guest uid from a range declared in the host config
(ADR-0062 Decision 4), recorded on `status.hostUid` and re-derived from the
unit's `User=` on adoption. They get `SupplementaryGroups=kvm` and no
capabilities.

*Amended 2026-09-26, from the first live run.* systemd refuses `User=` and
`Group=` for a numeric id that NSS cannot resolve: the unit fails before
exec with status 217/USER. The bootstrap therefore registers the whole
range as systemd userdb drop-ins in `/etc/userdb` (`nss-systemd`), one user
`banlieue-g<uid>` and one private group with the same number per guest. The
unit's primary group is that private group (`Group=<uid>`), never the
provider's: with a shared group every guest could open every other guest's
files. The default range shrinks to 1024, a realistic ceiling per host, so
the registration stays small.

Unit hardening, each property a named constant with a test:
`NoNewPrivileges=yes`, `ProtectSystem=strict`, `ProtectHome=yes`,
`PrivateTmp=yes`, `ReadWritePaths=` limited to the machine's own directory
under its storage target and its run directory,
`DeviceAllow=/dev/kvm rw` and `DeviceAllow=/dev/net/tun rw`. (`UMask=0007`
was listed here; it was removed on 2026-09-26 because the VMM overrides its
umask — see Decision 5.) Every setting, and why it is needed, is in
`docs/src/guides/cloud-hypervisor-host-systemd.md`; the unit is rendered to
`deploy/provider-cloud-hypervisor/host/banlieue-ch-guest.example.service`,
which a test keeps equal to what the provider sends.

*Amended 2026-11-16.* Every template (VMM, swtpm, swtpm-setup, image
import) also sets `ReadOnlyPaths=/dev` and `PrivateIPC=yes`.
`ProtectSystem=strict` leaves `/dev` writable, including `/dev/shm`, which
every uid on the host shares: an escaped VMM could leave files there or
pass data to another guest's escaped VMM around the per-uid isolation.
Device nodes still open read-write on a read-only mount, so `/dev/kvm` and
`/dev/net/tun` work as before. POSIX message queues do not go through
`/dev/mqueue` at all, so the private IPC namespace, not the read-only
mount, is what separates them (and SysV IPC). Both were checked on
systemd 257 by booting the firmware in a VMM, and running `swtpm_setup`
and `swtpm`, under exactly these settings.

cgroup limits come from the spec: `MemoryMax` is guest memory plus a named
overhead constant, `TasksMax` is bounded, and hugepages are accounted
separately. The VMM runs with `--seccomp true` and `--landlock`.

### 4. Taps are created by the provider, with the tun and bridge ioctls

The provider creates each tap persistent (`TUNSETIFF`, `TUNSETOWNER` to the
guest uid, `TUNSETPERSIST`), enslaves it to the bridge the network class
resolves to (`SIOCBRADDIF`) and brings it up (`SIOCSIFFLAGS`). The VMM opens
the tap by name and never holds `CAP_NET_ADMIN`.

*Amended 2026-09-26.* This originally said `rtnetlink`. Netlink cannot set
a tap's owner or make it persistent — those are `/dev/net/tun` ioctls — so
the provider needed the ioctls regardless, and the remaining two operations
are one ioctl each. Doing all four the same way drops a dependency tree
(`rtnetlink`, `netlink-*`) for about forty lines of `libc`, confined to
`crates/banlieue-provider-cloud-hypervisor/src/sys.rs`, the crate's only
`unsafe`, and exercised in a user+network namespace by `tests/live_sys.rs`.

*Also amended 2026-09-26, from the first live run.* The provider creates a
tap only when it is absent and never attaches to an existing one
(`sys::ensure_tap`): the VMM holds a single-queue tap's only queue, so a
per-pass re-attach fails with `EBUSY` once a guest is running. Bridge
membership and link state are still repaired every pass, without attaching.

With `--landlock` on, Cloud Hypervisor v53 cannot open a tap at all: it
reads the tap's flags from sysfs and Landlock denies that, so the network
device silently fails and drops out of the VM's configuration (the guest
boots with no NIC). `vm.create` therefore adds one read-only Landlock rule
per tap, on `/sys/devices/virtual/net/<tap>` — the resolved path, since
Landlock does not match through the `/sys/class/net` symlink — and nothing
wider (`banlieue-cloud-hypervisor` `types.rs`). Landlock stays on. It also
adds write on the vsock's own directory, so a reboot can replace the
socket (*Amendment 2026-12-07*).

Tap names are `bch<10 hex digits from the UID><NIC index>`, 14 characters,
under Linux's 15-character interface name limit. (The original 13 had no
room for a second NIC.)

### 5. Sockets and files: the layout is the access control

```text
/run/banlieue/ch/                banlieue:banlieue 0711
/run/banlieue/ch/<uid>/          guest-uid:banlieue 2770
    api.sock                     guest-uid:banlieue 0660  (VMM API, ADR-0061)
    swtpm.sock                   guest-uid:guest-uid 0600 (ADR-0065)
    vsock/                       guest-uid:banlieue 2770  (amendment 2026-12-07)
        vsock.sock               the VMM's (ADR-0065)
        vsock.sock_<port>        guest-uid:banlieue 0660, the provider's listeners
<storage-target>/                banlieue:banlieue 0711
<storage-target>/images/         banlieue:banlieue 0750   (image cache)
<storage-target>/<uid>/          guest-uid:banlieue 2770
    os.raw  seed.iso  data-N.raw  install.iso (Deferred only)
    tpm/                         swtpm state (ADR-0065)
    serial.log                   0600
```

Only the guest's own uid and the `banlieue` group (the provider) can reach
the API socket. Another guest's uid cannot traverse the directory.

*Amended 2026-09-26.* The directories were `0750` and `0700`
guest-uid:guest-uid. Neither lets the provider tear a machine down: removing
a file needs write on its directory, and the provider is not the guest's
uid. `2770` with the `banlieue` group gives the provider exactly that and
still shuts out every other guest, since a guest's groups are its own
private group and `kvm`, never `banlieue` (Decision 3). The setgid bit puts
what the VMM creates — the API socket, the serial log — in the `banlieue`
group, and the provider opens the socket to that group (below), so it
reaches it without sharing a group with the guest. The roots are `0711`: a guest
traverses to its own directory and cannot list the others.

*Also found on the first live run:* Cloud Hypervisor v53 sets its own umask
to `0077`, overriding `UMask=`, so its API socket is always `0700` and the
provider cannot connect as the group. The provider, which holds
`CAP_FOWNER`, sets it to `0660` itself — but only after checking, on the
inode it opened with `O_PATH | O_NOFOLLOW`, that it is a socket owned by the
guest uid, in the `banlieue` group, granting nothing to others, and it
changes that same inode through `/proc/self/fd`. The guest owns the run
directory and could plant a symlink there; with `CAP_FOWNER` a path-based
chmod would let it retarget the change at any file on the host.
(`hostfs::grant_api_socket`.) The same rule governs every file the
provider changes inside a guest's directory (security audit, 2026-09-26):
disks and seeds are created `O_CREAT|O_EXCL`, then grown, owned and
re-moded through that open handle (`fchown`, `fchmod`, `set_len`), never
by path; directories are opened `O_NOFOLLOW|O_DIRECTORY` before being
re-owned; and an existing seed is read `O_NOFOLLOW`. The serial log is likewise `0600` to the
guest; the provider does not read it and removes it through its directory
write. The
client checks ownership and mode before every connect (ADR-0061
Decision 6).

### 6. The provider's own privileges

The provider runs as a dedicated `banlieue` system user, not root, with:

- `AmbientCapabilities=CAP_NET_ADMIN CAP_CHOWN CAP_FOWNER` — taps, handing
  files to guest uids, and re-moding guest-owned files (the API socket,
  Decision 5);
- a **polkit rule** that lets the `banlieue` user start, stop and
  reset-failed only instances of its own root-owned templates, for uids in
  the guest range (*amended 2026-09-27*, see the amendment above; listing
  needs no authorization). Originally: units named
  `banlieue-ch-<uuid>.service`. *Amended 2026-09-26:* this said `banlieue-swtpm-` too;
  the rule now allows only what the provider uses, and each feature widens
  it in the change that needs it;
- read-only access to the host config and kubeconfig, and write access only
  to the run root and the storage targets;
- *amended 2026-11-15:* a read-only `/dev` (`ReadOnlyPaths=/dev`), which
  `ProtectSystem=strict` leaves writable, and `DevicePolicy=closed` with
  `DeviceAllow=/dev/net/tun rw`: it changes no device node, and its only
  device beyond the pseudo-devices `DevicePolicy=closed` always allows
  (`/dev/null`, `zero`, `full`, `random`, `urandom`, `tty`, `ptmx`, `pts`)
  is the tun device it creates taps with. It only checks that `/dev/kvm`
  exists;
- *amended 2026-11-16:* `/sys` and `/proc` read-only as well
  (`ReadOnlyPaths=/dev /sys /proc`). `ProtectSystem=strict` leaves them
  writable, and the provider's own capabilities reach them: `CAP_CHOWN`
  could re-own the root cgroup's `cgroup.procs`, move the provider out of
  its cgroup and so out from under the `DevicePolicy=` filter (or move a
  guest's VMM out of `banlieue-guests.slice`), or re-own a sysfs attribute
  such as `/sys/power/state` and then write it; `CAP_NET_ADMIN` alone
  writes every `/proc/sys/net` sysctl. The provider only reads `/sys` and
  `/proc`. Not `ProtectKernelTunables=` or `ProtectControlGroups=`: both
  imply `MountAPIVFS=yes`, and on systemd 257 that mounts `/dev` and
  `/sys` afresh over `ReadOnlyPaths=`, leaving both writable (measured, and
  pinned by a test). `DeviceAllow=` resolves `/dev/net/tun` once, at start,
  so the installer's tmpfiles.d entry creates the node at boot and the unit
  asserts it exists. The `banlieue` user is no longer in the `kvm` group:
  checking that `/dev/kvm` exists needs no access, and the membership would
  have been a working grant to `/dev/kvm` for any `banlieue` process
  outside the device filter. `install` removes it from earlier installs,
  and restarts a running provider whose unit or binary changed.

The unit, the rule and the tmpfiles entry are files in
`deploy/provider-cloud-hypervisor/host/`, explained setting by setting in
`docs/src/guides/cloud-hypervisor-host-systemd.md`.

Anything else a bug or a stolen credential might try — another unit, a
file outside those roots — needs privileges the process does not have.

### 7. Stopping a guest

`vm.power-button`, a bounded wait for the guest to shut down, then
`vm.shutdown` and `vmm.shutdown`, then stop the unit. The swtpm unit stops
through `BindsTo=` or explicitly. Each step is verified: the unit is
inactive and the process has gone.

## Consequences

**Positive**

- Guests outlive provider restarts and upgrades. That meets roadmap 09's
  stop condition by construction.
- No subprocess anywhere in the reconcile path, and no files in
  `/etc/systemd`.
- Every guest is isolated by uid, cgroup, seccomp and Landlock. A VMM
  escape lands as an unprivileged uid, not as the provider.
- The provider itself is not root, and its polkit grant covers only its
  own units.

**Negative / accepted costs**

- A new host-level dependency: systemd with D-Bus and polkit. Accepted: the
  target hosts are systemd distributions, and the bootstrap script checks.
- `zbus` is a new dependency (`rtnetlink` was, before the Decision 4
  amendment). It must pass `cargo deny`
  and the maintenance check before landing.
- A uid range per host is one more host config value that has to be
  managed.
- Transient units do not restart on host boot until the provider has
  started. Accepted: the cluster decides what runs.

**Follow-ups**

- The trial checks the whole hardened property set against a real Kairos
  boot, since some of it may be too strict for the VMM.
- The threat model: the host trust boundary (ADR-0060), the polkit rule,
  and uid-per-guest isolation.
- Bootstrap script: the `banlieue` user, the polkit rule, the uid range and
  the provider's own systemd unit.
