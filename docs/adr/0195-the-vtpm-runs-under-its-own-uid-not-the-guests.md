<!--
Copyright (c) 2026 Erick Bourgeois, banlieue
SPDX-License-Identifier: Apache-2.0
-->
# 0195: A Cloud Hypervisor guest's vTPM runs under its own uid, not the guest's

- **Status:** Proposed
- **Date:** 2026-12-19
- **Deciders:** Erick Bourgeois
- **Amends (when accepted):** [ADR-0065](0065-cloud-hypervisor-vtpm-and-deferred-install.md) Decision 1 (swtpm runs as the guest's uid) and [ADR-0063](0063-cloud-hypervisor-host-supervision.md) Decisions 3 and 5 (identities, directory ownership)
- **Related:** [ADR-0194](0194-cloud-hypervisor-guest-vmm-has-no-host-network.md) (the VMM and swtpm sandbox); [ADR-0045](0045-vtpm-endorsement-key-certificate.md) (the EK certificate); [ADR-0088](0088-first-boot-sealing-for-immediate-images.md) (secrets sealed in the vTPM); [ADR-0105](0105-cloud-hypervisor-guests-slice.md) (the guests slice); [ADR-0127](0127-move-a-cloud-hypervisor-vm-between-hosts-in-a-zone.md) (moves, Stage 2 carries the vTPM); [ADR-0139](0139-hosts-without-systemd-userdb-or-cgroup-v2.md) (guest accounts without userdb)

## Context

ADR-0065 runs each `tpmEnabled` guest's swtpm as `banlieue-swtpm@<guest uid>.service`,
**as the guest's own uid and private group**, with its state in
`<state_root>/tpm/<guest uid>/` (`plan.rs::TPM_STATE_ROOT`) and its control
socket in the guest's run directory. Manufacture runs as the provider's user
(`banlieue-swtpm-setup@.service`, it reads the host CA key); then the provider
hands every state file to the guest uid, `guest:banlieue 0660` in a
`2770 guest:banlieue` directory (`hostfs.rs::adopt_tpm_state`), and starts swtpm.

The state holds the vTPM's persistent secrets: the EK and platform private keys,
the storage hierarchy's seeds, and NV, where first-boot sealing keeps the disk's
passphrase (ADR-0088). Because swtpm shares the VMM's uid, a guest that escapes
into its VMM reads all of it, two ways:

- the state files, which are its uid's;
- swtpm's memory, through `ptrace` or `/proc/<pid>/mem`: both processes are the
  same uid, swtpm is dumpable, and Debian ships `kernel.yama.ptrace_scope = 0`.

With the EK private key copied off the host, the attacker can complete
SPIRE's TPM attestation (credential activation against the host-minted EK
certificate) **from anywhere, as that node**, until the node entry is withdrawn,
and can decrypt anything sealed to that TPM without the guest. The escape is
already the worst event on a host; what this adds is that its effect outlives
the VMM and leaves the host. The threat model records the EK *certificate*
(provider-only, TB-9) and the CA key, not the EK private key.

What separating the uid does **not** change: while it runs, an escaped VMM is the
only client of its swtpm (swtpm accepts one control client, ADR-0127 Context)
and can send it any TPM command, including replaying the PCR extends a seal
policy expects. It can therefore use its vTPM as an oracle, from this host, for
as long as the escape lasts. Key material that cannot be copied bounds the
damage to that window and that host.

## Decision (proposed)

### 1. Each guest uid gets a parallel vTPM uid

For every guest uid `g` in `[uid_base, uid_base + uid_count)` the installer
registers a second account, **`banlieue-t<g>`**, with uid and private gid
`t = tpm_uid_base + (g - uid_base)`, the same way it registers `banlieue-g<g>`
(userdb records from `render.rs::guest_records`, or files-database accounts on a
host without userdb, ADR-0139: `accounts.rs`). `tpm_uid_base` is a new
`[guests]` key in the host config and an `install --tpm-uid-base` flag
(default `2_100_000`, with the guest default of `2_000_000` and 1024 uids). The
installer and the provider refuse a range that overlaps the guest range, the
provider's user or an account the installer did not create, as they do for the
guest range (`accounts.rs`, `settings.rs`).

The account is named after the **guest** uid so the root-owned template can
derive it from the instance, which stays the guest uid:

```ini
# banlieue-swtpm@.service
User=banlieue-t%i
Group=banlieue-t%i
UMask=0007
ExecStart=@SWTPM@ socket --tpm2 --tpmstate dir=@STATE_ROOT@/tpm/%i --ctrl type=unixio,path=@RUN_ROOT@/tpm/%i/swtpm.sock
ReadWritePaths=@STATE_ROOT@/tpm/%i @RUN_ROOT@/tpm/%i
```

The polkit rule (`60-banlieue-cloud-hypervisor.rules`) does not change: the
provider still names only a guest-range instance, and the template, not the
provider, decides the user. The unit stays in `banlieue-guests.slice`
(ADR-0105) with ADR-0194's sandbox; the budget is unchanged, the vTPM uid runs
nothing else.

### 2. Only the vTPM uid and the provider can reach the state

`<state_root>/tpm/<g>/` becomes `2770 banlieue-t<g>:banlieue`, its files
`0660 banlieue-t<g>:banlieue` (`hostfs.rs::adopt_tpm_state` changes the owner it
hands the files to, nothing else; `reset_tpm_state` and manufacture are
unchanged). The guest uid is neither the owner nor in the `banlieue` group, so
the state is closed to the VMM. The provider keeps group access: it manufactures
the TPM and so already holds everything in it. The EK certificate directory
(`<state_root>/ek/<machine UID>/`, `0700 banlieue`) is unchanged.

A distinct uid also closes the memory route: an escaped VMM cannot `ptrace` or
read the memory of a process of another uid without `CAP_SYS_PTRACE`.

### 3. The socket is reachable by the guest's group only

swtpm cannot create its socket in the guest's run directory (`2770 g:banlieue`),
and must not be in either group. So the socket moves to its own directory,
`<run_root>/tpm/<g>/`, under a `0711` root the tmpfiles entry creates:

```text
/run/banlieue/ch/tpm/          banlieue                   0711
/run/banlieue/ch/tpm/<g>/      banlieue-t<g>:banlieue-g<g> 2751   setgid
/run/banlieue/ch/tpm/<g>/swtpm.sock  banlieue-t<g>:banlieue-g<g> 0770
```

The provider creates the directory (`O_NOFOLLOW`, re-owned through its handle,
as `hostfs.rs` does everywhere) with the guest's private group and the setgid
bit, so the socket swtpm binds there inherits that group, and `UMask=0007` makes
it `0770`: the VMM connects through its group, swtpm needs no membership in it,
and no other uid can connect. `o+x` on the directory lets the provider check the
socket exists (`hostfs.rs::tpm_socket_ready`) without being its group; other
guests cannot reach it because they cannot traverse a name they cannot list
under the `0711` root, and the socket's mode refuses them anyway. The VMM is
given the new path in its VM config (`plan.rs::TpmPlan::socket`); Cloud
Hypervisor adds the socket to its own Landlock rules.

### 4. Upgrade keeps running guests and moves the rest at their next start

- `install` registers the `banlieue-t*` accounts, adds the tmpfiles line,
  writes `tpm_uid_base` and installs the new template. A running swtpm keeps the
  uid and socket it started with (systemd does not restart it on reload) and its
  VMM keeps its connection.
- The provider recognises a **legacy vTPM**: the swtpm unit active, the new
  socket absent and `<run dir>/swtpm.sock` present. While the guest's VMM runs,
  it is ready as it is. The provider never starts a VMM against it: with the VMM
  down it stops the legacy swtpm, adopts the state (which re-owns every file to
  `banlieue-t<g>` through its handles, whatever the old owner) and starts swtpm
  under the new template. A stopped guest takes the same path at its next start.
- A provider rolled back to an older release re-owns the state to the guest uid
  at the next start (its adopt does the same thing with the old owner), so a
  rollback of provider and templates together works. `install` writes both
  together; a new provider with the old template would start swtpm as the guest
  uid on the new socket path, so the provider must refuse a vTPM when the host
  config has no `tpm_uid_base` (step 1 below), which only the new `install`
  writes.
- **Moves (ADR-0127):** a `tpmEnabled` VM is not movable today
  (`VTPMNotMovable`). Stage 2 restores the VM config the source sends, which
  names the source's socket path; it must re-point the destination's vTPM socket
  the way `plan.rs::following_live_vsock` handles the vsock path, and the
  destination provider adopts the received state to its own `banlieue-t<g'>`.

### 5. Implementation plan

In this order, tests first in each step (`rules/testing.md`):

1. `host_config.rs`: `GuestsSection::tpm_uid_base` (optional on parse, so an
   older host config still loads, and a vTPM is then refused with "re-run install"
   rather than run as the guest uid), `GuestsSection::tpm_uid(g)`.
2. `banlieue-host`: `settings.rs` (flag, default, kept value, overlap checks),
   `accounts.rs` and `stages.rs` (register `banlieue-t<g>`, the files-mode path,
   the collision check for `banlieue-t` names), `render.rs` (the tmpfiles line,
   the new template), `render_tests.rs` and `stages_tests.rs`.
3. `plan.rs`: `TpmPlan { uid, socket_dir, socket }` with the socket under
   `<run_root>/tpm/<g>/`; `plan_tests.rs`.
4. `hostfs.rs`: create and own the socket directory, adopt to the vTPM uid,
   remove the socket directory with the machine; symlink tests in
   `hostfs_tests.rs` as for every other privileged change.
5. `machine.rs::ensure_tpm`: the legacy-vTPM branch of Decision 4;
   `machine_tests.rs` with a fake that keeps a legacy socket.
6. Docs (`docs/src/providers/cloud-hypervisor-host-systemd.md`, the upgrade
   guide), CALM, and the threat model pass: TB-9's EK row becomes a control and
   the §8 entry goes.
7. Proven live before it is accepted as implemented: `tests/e2e_vtpm.rs` on a
   host, plus an upgrade of a host with a running `tpmEnabled` guest (it keeps
   running, then restarts onto the new uid with its sealed disk still opening).

The mechanism of Decisions 2 and 3 was measured on 2026-12-19 (systemd 257, Cloud
Hypervisor v55.0) with transient units and throwaway uids: swtpm as one uid with
its state `0700` and its socket in a `2751` setgid directory of the other uid's
group, `UMask=0007`, the socket came up `0770` in that group; a VMM as the other
uid, under ADR-0194's sandbox, booted a guest that saw `/dev/tpm0`; the same uid
was refused reading the state directory and its files.

## Consequences

- When implemented, an escaped VMM can no longer copy its vTPM's EK, platform key
  or sealed NV off the host; it keeps oracle use of its own vTPM while the
  escape lasts (Context). A swtpm compromised through the TPM command stream
  (a second bug) reads only its own guest's state, as today.
- Each host carries twice the guest accounts, and the vTPM range is a second
  range an operator must keep free of other accounts.
- Until implemented, the risk is recorded in the threat model's accepted risks,
  with this ADR as its way out.

### Alternatives considered

- **One `banlieue-swtpm` user for every guest**, per-guest directories `0700`:
  simpler accounts, but one swtpm compromised through its command parser (which
  every guest's VMM can feed) would read every guest's EK on the host.
- **`DynamicUser=` on the swtpm unit:** the uid is not stable, so the provider
  could not own or adopt the state, and the state would move under
  `/var/lib/private`, outside what moves and teardown handle.
- **Encrypting the state (`swtpm --key`):** the key must be readable by swtpm's
  uid, which is the VMM's, so it protects nothing against this actor. A systemd
  credential has the same problem: its directory belongs to the unit's user.

### Threat model (STRIDE)

- **Spoofing** (TB-9, TB-4): a node identity attested from off the host with a
  copied EK. Controlled by Decisions 1 to 3 once implemented; until then §8.
- **Information disclosure** (TB-9): sealed secrets and hierarchy seeds read from
  the state or swtpm's memory. Same.
- **Elevation of privilege**: none added; polkit and the templates still decide
  every user, and the provider's `CAP_CHOWN` acts through handles as before.

### Post-quantum posture

No algorithm changes. The vTPM's EK is the classical TPM 2.0 key that the
EK certificate (ADR-0045) and the far end's TPM attestation impose; keeping it
on the host is what this ADR improves, not its algorithm.
