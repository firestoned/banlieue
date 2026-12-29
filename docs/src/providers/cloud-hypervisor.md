# Cloud Hypervisor Provider

Cloud Hypervisor is banlieue's reference backend: a small Rust VMM on a
plain KVM host, driven by a provider that runs on the host itself (roadmap
09; more details [here](https://github.com/firestoned/banlieue/blob/main/docs/adr/0060-cloud-hypervisor-first-class-provider-topology.md)).
What it gives you that the other backends do not:

- **No hypervisor daemon and no hypervisor credential.** Each guest is one
  VMM process in its own systemd unit. The provider holds only a
  self-renewing ServiceAccount token, and reads no Secret.
- **One identity per guest.** Every guest runs as its own uid and private
  group, sandboxed by systemd, seccomp and Landlock.
- **A budget for guests, and placement that respects it.** All guests share
  `banlieue-guests.slice`, capped by the limits you declare; the
  provider publishes what they may use, and the scheduler places a VM only
  where it fits.
- **Images from the cluster, verified.** A host fetches a built disk from
  the cluster it was built in, checks two SHA-256 values and keeps it under
  the image's name, or uses one you placed. A registry is still supported as a
  fallback.
- **A vTPM per guest, with its EK certificate read on the host** where it was
  minted.
- **Fast warm pools.** Three `GuestReady` members reach `Warm` in about
  108 s, against 130 s for two on vSphere
  ([Pool Timings](../reference/cloud-hypervisor-pool-timings.md)).

This guide takes a bare-metal Linux machine running systemd to a host
banlieue schedules VMs onto: prepare the host (Steps 1 to 3), then
[connect it to a cluster](#connect-it-to-a-cluster). How it compares with
vSphere, libvirt and Proxmox, row by row, is the
[Provider Comparison](comparison.md).

!!! tip "Many hosts, unattended"
    Every flag below has an environment variable and `install` is
    idempotent, so the same run works from cloud-init, a systemd unit or
    configuration management. [Automating the Install](cloud-hypervisor-automation.md)
    covers that, plus connecting a host, upgrades and decommissioning.

!!! info "The provider starts once the host is connected"
    `install` prepares everything (VMM, firmware, vTPM tooling, the `banlieue`
    account, storage, the host config and the provider's systemd unit) but
    leaves the unit **installed, not enabled**, until the host has its
    cluster credential. Before that, you can
    [smoke-boot a guest by hand](#smoke-boot-a-guest-by-hand) to prove the
    host works.

A Cloud Hypervisor host differs from a [libvirt host](../guides/host-bootstrap.md) in
three ways that shape everything below:

| | libvirt | Cloud Hypervisor |
| --- | --- | --- |
| Daemon on the host | `libvirtd`, reached over mTLS | none: one VMM process per guest |
| Where the provider runs | a Deployment in the cluster | **on the host**, as a systemd service |
| Emulator in the guest's trust base | QEMU | Cloud Hypervisor (Rust, virtio only) |

Because the provider runs on the host, the host carries a cluster credential,
and a guest that escapes its VMM lands next to it. The bootstrap is built
around keeping both small: guests run as their own unprivileged uids, the
provider is not root, and the credential can read no Secrets.

---

## Requirements

- **Bare metal.** An x86_64 Linux distribution running systemd, with VT-x
  or AMD-V enabled in firmware. Debian 13 (trixie) is what
  `make ch-host-install-test` exercises; nothing in the installer is
  specific to it. Nested virtualization is unsupported; `preflight` refuses
  a host that is itself a VM.
- **The host's own packages.** banlieue installs no OS packages.
  Install these first, with whatever your OS uses (`apt-get`, `dnf`,
  `zypper`, a Kairos image build):

    | Needed for | Debian / Ubuntu / Kairos (Debian base) | Fedora / RHEL |
    | --- | --- | --- |
    | Guests are systemd units, guest uids resolve through NSS | `systemd`, `libnss-systemd`, `dbus` | `systemd`, `dbus` |
    | The provider starts its own units | `polkitd` | `polkit` |
    | vTPMs | `swtpm`, `swtpm-tools` | `swtpm`, `swtpm-tools` |
    | HTTPS downloads | `ca-certificates` | `ca-certificates` |

    `preflight` checks for `systemctl`, `systemd-tmpfiles`, `swtpm`,
    `swtpm_setup` and `swtpm_localca` on `PATH`, and names every one that is
    missing.
- **Ubuntu: an AppArmor rule for `swtpm`.** Ubuntu's `swtpm` package ships
  an AppArmor profile, `/etc/apparmor.d/usr.bin.swtpm`, written for
  libvirt's paths. Under it, `install` fails at the EK CA stage with
  `swtpm_setup ... --tpmstate /var/lib/banlieue/.host-scratch ... failed`
  (`/usr/bin/swtpm exit with status 256`), and the kernel log shows
  `apparmor="DENIED" ... profile="swtpm" name="/var/lib/banlieue/.host-scratch/.lock"`.
  The profile includes `local/usr.bin.swtpm`, so allow banlieue's state and
  runtime roots there instead of editing the packaged file. That file may
  already hold your own rules (libvirt's swtpm paths, for one), so add these
  two lines to it rather than replacing it. This appends each line only if
  it is not there yet, so it is safe to re-run:

    ```sh
    f=/etc/apparmor.d/local/usr.bin.swtpm
    for rule in '/var/lib/banlieue/** rwk,' '/run/banlieue/** rwk,'; do
      sudo grep -qxF "$rule" "$f" 2>/dev/null || echo "$rule" | sudo tee -a "$f" >/dev/null
    done
    sudo apparmor_parser -r /etc/apparmor.d/usr.bin.swtpm
    ```

    With it, `install` and `selftest` pass on Ubuntu 24.04. Guest vTPMs
    have not been exercised under it: a guest's TPM state lives in its
    machine directory under its storage class's path, so a storage class
    outside `/var/lib/banlieue` likely needs its path added the same way.
- **systemd, D-Bus and polkit.** Guests are systemd units.
- **cgroup v2** (the unified hierarchy at `/sys/fs/cgroup`, the default on
  Debian 12 and later, Fedora and current Ubuntu). VM slices and
  `overhead` read it; `stat -fc %T /sys/fs/cgroup` prints `cgroup2fs`.
- **A Linux bridge** for guest networking. banlieue never creates one; see
  [Step 1](#step-1-a-bridge-for-guests).
- **Root on the host**, directly or through `sudo`.
- **Outbound HTTPS** to `github.com` to fetch the VMM and firmware, or to a
  mirror you name for each file (see [Choosing the VMM](#choosing-the-vmm-version-and-where-it-comes-from)),
  or the release assets in a local directory (`--artifacts-dir`).
- **The `banlieue` binary.** It prepares the host (`banlieue host cloud-hypervisor`)
  and then runs on it as the provider.

    !!! warning "RHEL 8 needs the el8 build of the binary"
        `banlieue-linux-amd64` links the glibc of the machine that built it
        (2.39) and does not start on RHEL 8 (glibc 2.28): `GLIBC_2.39 not
        found`. From v0.6.2 each release also ships
        **`banlieue-linux-amd64-el8.tar.gz`**, built against glibc 2.28 in an
        AlmaLinux 8 container. It is signed and attested like the
        other binaries: verify it the same way, then hand the `banlieue` inside
        to `install --provider-binary`. RHEL 9 and later run the ordinary
        `banlieue-linux-amd64` as it is.

        To build it yourself (an older release, or a mirror), `make build-el8`
        vendors the crates, builds in an el8 container, refuses a binary that
        needs a glibc newer than 2.28, and leaves `target/el8/banlieue`. The
        container runtime needs at least 12 GiB of memory (the `vim_rs` crate
        is OOM-killed in 8; Colima: `colima start --memory 16`). Behind a proxy
        that intercepts TLS, set `EL8_PROXY` (as the container sees it) and
        `EL8_CA_FILE`; to build from a mirror, set `EL8_IMAGE`.

---

## The whole chain

=== "On the host"

    ```sh
    # 0. the host's own packages (see Requirements), e.g. on Debian:
    sudo apt-get install -y --no-install-recommends \
        systemd libnss-systemd dbus polkitd swtpm swtpm-tools ca-certificates
    # 1. a bridge (once; see Step 1)
    # 2. everything else, from the binary the host will run
    sudo banlieue host cloud-hypervisor install \
        --provider-name bar --network-class default=br0
    ```

=== "Air-gapped host (Artifactory)"

    ```sh
    # 0. packages from your internal OS mirror; 1. a bridge (see Step 1)
    # 2. the three Cloud Hypervisor files from your GitHub proxy
    MIRROR=https://internal.example.com/artifactory/vcs-github
    sudo banlieue host cloud-hypervisor install \
        --provider-name bar --network-class default=br0 \
        --vmm-url       "$MIRROR/cloud-hypervisor/cloud-hypervisor/v53.0/cloud-hypervisor-static" \
        --ch-remote-url "$MIRROR/cloud-hypervisor/cloud-hypervisor/v53.0/ch-remote-static" \
        --firmware-url  "$MIRROR/cloud-hypervisor/edk2/ch-97eeb7b09/CLOUDHV.fd"
    ```

    The URL layout is your Artifactory's; write each one exactly as your
    repository serves it. For the pinned release (v53.0 and `ch-97eeb7b09`
    here) the sha256 compiled into banlieue still applies, so the mirror
    decides only where the bytes come from. See
    [Choosing the VMM](#choosing-the-vmm-version-and-where-it-comes-from)
    for another release.

=== "From a workstation (remote host)"

    ```sh
    # 1. a bridge on the host (once; see Step 1 — do this with a console
    #    or the rollback timer, never blind over SSH)
    # 2. settings, kept on the workstation
    ./scripts/bootstrap-cloud-hypervisor-host.sh --print-env-template \
        > ~/.config/banlieue/hosts/bar.env      # then edit it
    # 3. copy the binary, run it under sudo on the host, clean up
    BANLIEUE_BINARY=target/release/banlieue \
    BANLIEUE_ENV_FILE=~/.config/banlieue/hosts/bar.env \
      ./scripts/bootstrap-cloud-hypervisor-host.sh --remote admin@bar.foo.io all
    ```

    The script is a thin wrapper: `--remote` copies the binary to a private
    temporary directory on the host, turns the env file into `banlieue host cloud-hypervisor`
    flags, runs `sudo banlieue host cloud-hypervisor install` there (it asks
    for your password in the terminal), installs the same binary as the
    provider, and removes the copy whether the step succeeded or not.

**Never commit an env file.** It names real hosts. Keep it under
`~/.config/banlieue/hosts/`, as the [host bootstrap](../guides/host-bootstrap.md#configuration-lives-outside-this-repository)
guide explains.

---

## Step 1: a bridge for guests

Each guest gets a tap device enslaved to a bridge that its **network class**
names. The bootstrap only checks that the bridge exists.

!!! danger "Re-bridging the uplink over SSH is how you lose a remote host"
    Moving the host's address from its NIC onto a new bridge drops the
    connection you are typing into. If the new configuration is wrong, nothing
    brings it back. Do it from an out-of-band console (IPMI, iDRAC, iLO), or use
    the rollback timer below so a mistake reverts itself.

Pick one:

=== "Bridge the uplink (guests on the LAN)"

    Debian's server install uses `ifupdown`. Install the bridge helper, then
    replace the uplink's stanza. Names and addresses here are placeholders:
    `enp1s0` for your NIC, `192.0.2.0/24` for your network.

    ```sh
    sudo apt-get install -y bridge-utils
    sudo cp -a /etc/network/interfaces /etc/network/interfaces.pre-bridge
    ```

    `/etc/network/interfaces`:

    ```text
    auto lo
    iface lo inet loopback

    # The NIC carries no address of its own any more.
    iface enp1s0 inet manual

    auto br0
    iface br0 inet static
        address 192.0.2.10/24
        gateway 192.0.2.1
        bridge_ports enp1s0
        bridge_stp off
        bridge_fd 0
    ```

    Use `iface br0 inet dhcp` instead if the host takes its address from DHCP.
    The bridge then gets the NIC's MAC, so the lease usually follows.

    **Apply with a rollback timer.** This schedules a revert in five minutes,
    then applies. If you can still reach the host afterwards, cancel the
    revert:

    ```sh
    sudo systemd-run --unit=bridge-rollback --on-active=5min /bin/sh -c \
      'cp -a /etc/network/interfaces.pre-bridge /etc/network/interfaces && systemctl restart networking'
    sudo systemctl restart networking

    # still connected? keep the bridge:
    sudo systemctl stop bridge-rollback.timer
    ```

=== "Reuse libvirt's NAT bridge"

    If the host already runs libvirt (for example after
    [`bootstrap-libvirt-host.sh`](../guides/host-bootstrap.md)), its `virbr0` bridge
    works as it is: guests get a NAT address from libvirt's `dnsmasq`. With
    no `--network-class`, `banlieue host cloud-hypervisor` uses `virbr0` as the `default`
    class automatically.

    Guests on a NAT bridge are reachable only from the host. That is fine for
    trying things out, and usually not what a pool of sandboxes wants.

Check it:

```sh
ip -br link show type bridge
```

---

## Step 2: settings

Every setting is a flag, and each flag has a `BANLIEUE_HOST_*` environment
variable, so a cloud-init payload needs no file of its own
(`banlieue host cloud-hypervisor install --help` lists them all):

| Flag | Default | Meaning |
| --- | --- | --- |
| `--provider-name` | the host's short name | The `Provider` this host is. One `Provider` is one host. |
| `--provider-namespace` | `banlieue-system` | The `Provider`'s namespace: the operator's install namespace, where External Providers live. |
| `--storage-class name=path` | `default=<roomiest of /srv, /data, /home, /opt, /var/lib>/banlieue/ch` | Where guest disks and the image cache live. Repeat, or comma-separate. |
| `--network-class name=bridge` | `default=virbr0` if it exists | Each bridge must exist. Repeat, or comma-separate. |
| `--isolate-ports NAME` | none | Mark the declared network class `NAME` isolated: the provider puts each guest's tap on it in kernel port isolation. Repeat, or set `BANLIEUE_HOST_ISOLATE_PORTS` (comma-separated). See [Isolated network classes](#isolated-network-classes). |
| `--guest-uid-base`, `--guest-uid-count` | `2000000`, `1024` | One unprivileged uid per guest. Must not overlap real accounts or `/etc/subuid`. |
| `--tpm-uid-base` | `2100000` | First uid of the vTPM range: guest uid `g`'s swtpm runs as this plus `g` minus `--guest-uid-base`, account `banlieue-t<g>`. As many uids as guests; must not overlap the guest range, real accounts or `/etc/subuid`. Kept once written. |
| `--registry-repository` | none | The one repository `Url` images are pulled from, by digest. |
| `--registry-plain-http` | off | Speak `http://` to that registry (a private network or a test only). |
| `--registry-keep-unreferenced` | the provider's default | Superseded pulls kept on disk for a rollback. |
| `--vmm-version`, `--firmware-tag` | the pinned release | Which Cloud Hypervisor release and edk2 firmware tag to install. See [Choosing the VMM](#choosing-the-vmm-version-and-where-it-comes-from). |
| `--vmm-url`, `--ch-remote-url`, `--firmware-url` | the GitHub release asset | Where each file is downloaded from, for a mirror. HTTPS only. |
| `--vmm-sha256`, `--ch-remote-sha256`, `--firmware-sha256` | the pin, or GitHub's digest | The sha256 of a file that is not the pinned release. |
| `--artifacts-dir` | none (download) | Take `cloud-hypervisor-static`, `ch-remote-static` and `CLOUDHV.fd` from here, verified the same way. |
| `--guest-cpus`, `--guest-cpu-weight`, `--guest-cpu-quota`, `--guest-memory-max`, `--guest-tasks-max` | none (unbounded) | The budget all guests share on a host that runs other workloads: `banlieue-guests.slice` ([details](cloud-hypervisor-host-systemd.md#the-guests-slice)). |
| `--guest-accounts userdb\|files` | derived from the host | How guest uids become accounts: systemd userdb records, or `useradd`/`groupadd` in the host's own databases for a host without userdb (systemd before 245). It prints the choice and the reason ([details](cloud-hypervisor-host-systemd.md#hosts-without-userdb-guest-accounts-files)). |
| `--accept-reduced-hardening=PrivateIPC` | none | Required on a systemd older than 248, which cannot enforce `PrivateIPC=`: it must name exactly what the host lacks, and is recorded in the host config ([details](cloud-hypervisor-host-systemd.md#directives-an-old-systemd-cannot-enforce)). |
| `--allow-virtualized-host` | off | Lab use only: run on a host that is itself a VM. |
| `--attestation-ca-name NAME` (`BANLIEUE_HOST_ATTESTATION_CA_NAME`) | none (not opted in) | Opt in to x509pop attestation: create this host's attestation CA with this common name (letters, digits, dots, dashes, underscores; refused, never replaced, otherwise). See [Attesting with x509pop](#attesting-with-x509pop). |
| `--attestation` (`BANLIEUE_HOST_ATTESTATION`) | off | Opt in with the host's short name as the CA name. Refused when that name has other characters and no `--attestation-ca-name` is given. |
| `--attestation-certificate-ttl DURATION` (`BANLIEUE_HOST_ATTESTATION_CERTIFICATE_TTL`) | the kept host config's, else `1h` | How long a certificate the host signs is valid: `30m`, `1h`, `12h`. Bounded to 5 minutes through 7 days. |
| `--rotate-attestation-ca` (`BANLIEUE_HOST_ROTATE_ATTESTATION_CA`) | off | Replace the attestation CA with a new one. Needs a new `--attestation-ca-name`, different from the current one. `--force` never does this. |
| `--attestation-ca-csr` (`BANLIEUE_HOST_ATTESTATION_CA_CSR`) | off | Make the CA's key here and a request for an upstream PKI to sign, instead of a self-signed CA. Needs a name. Writes no `[attestation]` section until the signed certificate is imported. |
| `--attestation-ca-import FILE` (`BANLIEUE_HOST_ATTESTATION_CA_IMPORT`) | none | Install the certificate the PKI signed for the pending request (the host CA first, then any chain above it). Checked before anything is written. Replacing a live CA also needs `--rotate-attestation-ca`. |
| `--attestation-ca-openbao-addr URL`, `--attestation-ca-openbao-mount MOUNT`, `--attestation-ca-openbao-auth-mount MOUNT`, `--attestation-ca-openbao-role ROLE` (env `BANLIEUE_HOST_ATTESTATION_CA_OPENBAO_*`) | none | Have OpenBao sign the request in this run, logging in as the host's own ServiceAccount. `URL` is a bare `https` origin. |
| `--attestation-ca-openbao-token-file FILE` | none | The same, with a one-use token an administrator minted, for a host with no cluster identity. The file is read once and removed. Instead of the role flags. |
| `--attestation-ca-openbao-ca-ttl DURATION` | `8760h` | The CA's lifetime as the OpenBao policy pins it. Sent exactly as written, so it must equal the policy's. |

### Isolated network classes

A network class may isolate the ports of its guests, so guests on it reach
only non-isolated ports (a gateway) and never each other. `--isolate-ports
NAME` declares that for a class named by `--network-class` in the same run;
the config then records it as a sub-table instead of a plain bridge string:

```toml
[network_classes]
default = "br0"

[network_classes.sandbox]
bridge = "br-sbx"
isolate_ports = true
```

(The inline form `sandbox = { bridge = "br-sbx", isolate_ports = true }`
parses identically.) A class given as a plain string never isolates. `preflight`
refuses an isolated class on a kernel without `brport/isolated`, and when its
bridge has no member port to probe. A re-run without the flag keeps the
recorded isolation; a flag that contradicts it is refused unless `--force`. The
full recipe, including the second, non-isolated class the gateways need on the
same bridge and the host firewall rules, is in
[the sandbox segment](cloud-hypervisor-sandbox-segment.md).

On a host `install` has already prepared, `/etc/banlieue/cloud-hypervisor.toml`
is kept (only `--force` regenerates it), so it decides the settings it
records: the provider name and namespace, the storage and network classes,
the guest uid range and the registry. Leave those flags out and the values
come from the file; give one that says something else and `install` refuses,
naming the flag, rather than render units that disagree with what the
provider reads. The guests' slice budget is not in that file: pass its flags
again on every run, or the slice loses its limits.

By default the VMM is the release pinned in the binary, the one its client
is written against, downloaded from GitHub and checked against the
sha256 compiled in.

The release flags, their variables, and the names the `--remote` script reads
from its env file (`--print-env-template` prints them all). `install` takes
every one; `selftest` takes all but `--artifacts-dir`, so it checks the
release you installed:

| Flag | Variable | Env file |
| --- | --- | --- |
| `--vmm-version` | `BANLIEUE_HOST_VMM_VERSION` | `VMM_VERSION` |
| `--firmware-tag` | `BANLIEUE_HOST_FIRMWARE_TAG` | `FIRMWARE_TAG` |
| `--vmm-url` | `BANLIEUE_HOST_VMM_URL` | `VMM_URL` |
| `--ch-remote-url` | `BANLIEUE_HOST_CH_REMOTE_URL` | `CH_REMOTE_URL` |
| `--firmware-url` | `BANLIEUE_HOST_FIRMWARE_URL` | `FIRMWARE_URL` |
| `--vmm-sha256` | `BANLIEUE_HOST_VMM_SHA256` | `VMM_SHA256` |
| `--ch-remote-sha256` | `BANLIEUE_HOST_CH_REMOTE_SHA256` | `CH_REMOTE_SHA256` |
| `--firmware-sha256` | `BANLIEUE_HOST_FIRMWARE_SHA256` | `FIRMWARE_SHA256` |
| `--artifacts-dir` | `BANLIEUE_HOST_ARTIFACTS_DIR` | `ARTIFACTS_DIR` |

`--artifacts-dir` cannot be combined with a URL flag: the files come from one
place or the other.

Storage and network classes are the only things a machine gets to choose.
Machines name a class; the host alone knows the path or bridge behind it. A
stolen cluster credential can therefore choose among what you declare here,
and nothing else on the host.

---

## Step 3: run it

```sh
sudo banlieue host cloud-hypervisor install --network-class default=br0
```

`ch` is a short alias for the backend: `banlieue host ch install` is the same
command. The backend is part of the command because
`host` only says *this machine*, not what it is being prepared for.

Every stage also runs on its own (`--only <stage>`, which refuses if a stage
it builds on has not run), and a second `install` changes nothing.
`--dry-run` prints what would change and changes nothing. Re-running is how
the guests' slice budget and the release change; a setting the host config
records (name, namespace, classes, uid range, registry) is kept, and a flag
that contradicts it is refused. Running this unattended, on many hosts:
[Automating the Install](cloud-hypervisor-automation.md).

| Stage | Does |
| --- | --- |
| `preflight` | Bare metal, `/dev/kvm`, the `kvm` group, x86_64, the commands the host supplies (`systemctl`, `systemd-tmpfiles`, `swtpm`, `swtpm_setup`, `swtpm_localca`), every declared bridge exists, the guest uid range is free, NSS has its `systemd` module. Changes nothing (also `banlieue host cloud-hypervisor preflight`). |
| `vmm` | Downloads `cloud-hypervisor`, `ch-remote` and `CLOUDHV.fd`, checks each against its sha256, and installs nothing, leaving the previous release as it was, on any mismatch. |
| `host` | The `banlieue` system user (not in the `kvm` group; an earlier install's membership is removed), one userdb user and private group per guest uid, state, storage and run directories, the tmpfiles.d entry (applied whenever it changes; it also creates `/dev/net/tun` if missing), and `/etc/banlieue/cloud-hypervisor.toml` (rendered from the provider's own config type and parsed back before it is written). An existing file is kept, except that its `[vmm]` section follows the release just installed. |
| `tpm` | A per-host EK certificate authority for `swtpm_localca`, created as `banlieue`, readable by `banlieue` only. |
| `polkit` | A rule letting `banlieue` manage instances of its own templates, for uids in the guest range, and nothing else. |
| `provider` | The four template units, `banlieue-guests.slice` and the provider unit. The provider is enabled only once its binary and kubeconfig exist, and a running provider is restarted when its unit or binary changed (guests keep running). A running guest keeps the sandbox it started with until its next start. |
| `selftest` | The VMM runs, the firmware matches its sha256, guest uids resolve, `/dev/net/tun` exists, `banlieue` is not in the `kvm` group, the provider's own host checks pass, and a test vTPM gets an EK certificate with a `<name>:<uid>` CN. Boots nothing (also `banlieue host cloud-hypervisor selftest`). |

`banlieue host cloud-hypervisor status` reports what is installed and changes nothing.
`banlieue host cloud-hypervisor overhead` measures what the VMs cost the host and changes nothing; see [Measuring VM overhead](#measuring-vm-overhead).

### What ends up where

| Path | Owner, mode | What |
| --- | --- | --- |
| `/opt/banlieue/cloud-hypervisor/<version>/` | root, 0755 | `cloud-hypervisor` and `ch-remote`, one directory per release, the current one linked from `/usr/local/bin` |
| `/opt/banlieue/firmware/<tag>/CLOUDHV.fd` | root, 0644 | Firmware, one directory per tag |
| `/etc/banlieue/cloud-hypervisor.toml` | root:banlieue, 0640 | Host config: classes, paths, uid range, firmware |
| `/etc/banlieue/swtpm/` | root, 0644 | `swtpm_setup` and `swtpm_localca` configuration |
| `/var/lib/banlieue/swtpm-localca/` | banlieue, 0700 | The EK CA. Keys 0600; only `issuercert.pem` is 0644 |
| `/var/lib/banlieue/` | banlieue, 0751 | Provider state: `ek/` and `units/` (0700), `tpm/` (0711, one guest-owned directory per guest) |
| `/etc/userdb/` | root, 0644 files | One user and one private group per guest uid, for NSS |
| `<storage class path>/` | banlieue, 0711 | Per-guest directories (2770, the guest's uid and banlieue's group) and `images/` (0750, banlieue only) |
| `/run/banlieue/ch/` | banlieue, 0711 | Per-guest sockets, recreated at boot by `tmpfiles.d` |
| `/etc/polkit-1/rules.d/60-banlieue-cloud-hypervisor.rules` | root, 0644 | Unit rule |
| `/etc/systemd/system/banlieue-{ch,swtpm,swtpm-setup,ch-import}@.service` | root, 0644 | Template units the provider starts instances of |
| `/etc/systemd/system/banlieue-provider-cloud-hypervisor.service` | root, 0644 | Provider unit |
| `/etc/systemd/system/banlieue-guests.slice` | root, 0644 | The slice every guest's VMM and vTPM runs in, with the budget from the `--guest-*` flags; a child of `banlieue.slice` ([VM resource limits](#vm-resource-limits-banlieueslice)) |
| `/etc/systemd/system.control/banlieue*.slice.d/` | root | **Yours, not `install`'s:** limits you set with `systemctl set-property` on `banlieue.slice` or `banlieue-nodes.slice`. `install` never writes or removes them |

### Why the EK CA key is `banlieue`-only

Each guest's vTPM carries an endorsement key certificate signed by this host's
CA, and a verifier trusts a guest's attestation through it.
Manufacturing a vTPM means signing with that CA's key. So vTPMs are
manufactured by a one-shot unit running as `banlieue`, never as the guest's
uid: a guest uid that could read the key could mint certificates the host
vouches for.

!!! danger "`--force` rotates the EK CA"
    `--force` regenerates the host config **and the EK CA**. Every EK
    certificate already issued on this host stops verifying. Don't use it to
    change a setting: the host config is only rewritten if you delete it
    first, or edit it by hand.

---

## Verifying

```sh
sudo banlieue host cloud-hypervisor status
```

```text
--- host ---
  arch               x86_64
  virtualization     none
  systemd            running
--- vmm ---
  cloud-hypervisor   cloud-hypervisor v53.0
  pinned             v53.0
  firmware           present
  swtpm              TPM emulator version 0.7.1, ...
--- config ---
  host-config        present
  ek-ca              present
  polkit-rule        present
  kubeconfig         absent (banlieue bootstrap cloud-hypervisor-host)
--- provider ---
  unit               inactive
--- guests ---
```

Without `sudo`, files in directories only `banlieue` can enter show as
`unknown (run as root)` rather than missing.

`provider: inactive` and `kubeconfig: absent` are expected until you
[connect the host to a cluster](#connect-it-to-a-cluster).

Check that guests land in their slice (any guest running, or after the next
one starts):

```sh
systemctl status banlieue-guests.slice      # loaded; lists running guests once there are any
systemd-cgls -u banlieue.slice              # the tree: banlieue-guests.slice/banlieue-ch@<uid>.service ...
# each guest and the slice it is in
for u in $(systemctl list-units --plain --no-legend 'banlieue-ch@*' | awk '{print $1}'); do
  echo "$u $(systemctl show -P Slice "$u")"
done
```

---

## VM resource limits (`banlieue.slice`)

Every VM a banlieue component runs on this host is placed under one systemd
slice, `banlieue.slice`: banlieue's guests in `banlieue-guests.slice`
and management-cluster nodes in `banlieue-nodes.slice`. That gives the
host's VMs a single cgroup tree: one place to read
what they use, and the place to cap them so the host's own services (sshd,
the provider, a database, a Kubernetes worker, backup or security agents)
cannot be starved by a burst of guests.

| Slice | Holds | Created by |
| --- | --- | --- |
| `banlieue-guests.slice` | each guest's VMM (`banlieue-ch@<uid>`) and vTPM (`banlieue-swtpm@<uid>`) | `install` (`provider` stage), named in the root-owned templates |
| `banlieue-nodes.slice` | management-cluster nodes on Cloud Hypervisor (`k0s-vm-<name>`, `-swtpm`), if this host runs any | `scripts/bootstrap-k0s-cluster.sh` ([Nodes on Cloud Hypervisor](../guides/end-to-end-setup.md#nodes-on-cloud-hypervisor)) |
| `banlieue.slice` | both of the above | systemd, implicitly: a parent slice exists as soon as a child does; there is no unit file for it |

The one-shot helpers (`banlieue-swtpm-setup@`, `banlieue-ch-import@`) are
not VMs and stay in `system.slice`. The provider cannot change any of this:
`Slice=` is fixed in the root-owned templates, systemd does not accept it as
a runtime property, and the polkit rule gives the provider no rights on any
slice.

### See what the VMs use

```sh
systemd-cgtop banlieue.slice                       # live CPU, memory, tasks per guest
systemctl status banlieue.slice                    # memory and CPU totals
cat /sys/fs/cgroup/banlieue.slice/cpu.stat         # cumulative CPU (usage_usec)
cat /sys/fs/cgroup/banlieue.slice/memory.current   # bytes in use by every VM
```

For the per-VM split between guest work and host-side overhead, use
[`overhead`](#measuring-vm-overhead).

### Set a budget

banlieue never guesses how much of a host it may take: an unset budget is
unbounded, and `install` says so.

**Guests: declare it to `install`**. The flags are rendered into
`banlieue-guests.slice`, validated first so a value cannot inject a directive,
and re-applied by every later `install`:

```sh
# A 96-core, 256 GiB host that also runs other workloads: guests get cores
# 16 to 95, a lower share under contention, and at most 200 GiB together.
sudo banlieue host cloud-hypervisor install --network-class default=br0 \
    --guest-cpus 16-95 --guest-cpu-weight 50 --guest-memory-max 200G --guest-tasks-max 30000
```

| Flag (each also a `BANLIEUE_HOST_*` variable) | Slice setting | Effect on the guests |
| --- | --- | --- |
| `--guest-cpus 16-95` | `AllowedCPUs=` | Confined to those CPUs. A ceiling, not a reservation: other workloads may still use them unless their own cpuset keeps them off. |
| `--guest-cpu-quota 4800%` | `CPUQuota=` | A share of CPU **time** (48 CPUs' worth), not a set of cores: the only CPU ceiling on a cgroup v1 host, where `--guest-cpus` is refused. The provider publishes the tighter of this and `AllowedCPUs=` as the Provider's `cpus`, so a host split between two VMMs advertises each half and not the whole machine twice. |
| `--guest-cpu-weight 50` | `CPUWeight=` (1 to 10000, default 100) | A share **under contention only**: idle CPU is still theirs. At 50 the guests together get half the CPU time of an equally busy peer. Almost always the right CPU control. |
| `--guest-memory-max 200G` (or `75%`) | `MemoryMax=` | A **hard cap** on all guests together. Exceeding it makes the kernel **OOM-kill a VMM**, which is that guest crashing. Size it from the guests (below). |
| `--guest-tasks-max 30000` | `TasksMax=` | Processes and threads, all guests together. |
| `--guest-cpu-quota 4800%` | `CPUQuota=` | A ceiling on CPU **time**, 48 CPUs' worth: a share, not cores. Works on cgroup v1 and v2; on a cgroup v1 host (RHEL 8) it is the CPU ceiling, because `--guest-cpus` is refused there (it would not be enforced). |

To change a guest budget, run `install` again with new values. Do **not** use
`systemctl set-property` on `banlieue-guests.slice`: its drop-in silently
overrides the declared value, and `install` never removes it.

**Every VM together, or the management nodes: `systemctl set-property`**.
`banlieue.slice` and `banlieue-nodes.slice` have no flags. The
command writes a drop-in under `/etc/systemd/system.control/`, applies at
once, survives reboots, and neither `install` nor the bootstrap script
touches it:

```sh
# Guests and management nodes together: a lower share under contention,
# at most 224 GiB.
sudo systemctl set-property banlieue.slice CPUWeight=50 MemoryMax=224G
# Or the management nodes only.
sudo systemctl set-property banlieue-nodes.slice CPUWeight=200
```

`CPUQuota=` (percent of one core, e.g. `6400%` = 64 cores) is also available
here: a **hard cap** enforced even when the host is idle, so the VMs simply
run slower. Prefer `CPUWeight=` unless you must guarantee cores to something
else. `MemoryHigh=` (reclaim pressure) mostly stalls guests; prefer a
correctly sized `MemoryMax=`.

**Size every `MemoryMax` from the guests, not the other way round.** Each
guest's VMM already has its own `MemoryMax` (its memory plus 512 MiB, set by
the provider). Where two caps apply (the guests' slice and `banlieue.slice`),
the tighter one wins. If a cap is below the sum of the VMs running under it,
the kernel kills one of their VMMs to make room.

banlieue's scheduler keeps that from happening through placement.
The provider publishes what guests may use on this host as its failure
domain's `capacity`: CPUs and memory, each the host's or the slice budget's
(the tighter of `banlieue-guests.slice` and `banlieue.slice`, read from
systemd), whichever is smaller, and the 512 MiB per-VM overhead. A new VM is
placed here only if its memory plus overhead fits beside the guests already
scheduled here, and its vCPUs fit the published CPUs times the Provider's
`spec.scheduling.cpuOvercommitRatio` (default 4). It also publishes measured
figures: `memoryAvailableMiB` (the host's `MemAvailable`, or the
slices' `MemoryMax` less `MemoryCurrent` when smaller, in whole GiB) and, for
each available storage class, `storage[]` with the filesystem's `totalGiB`
and `freeGiB`. A new VM must fit those too, after the Provider's
`storageReservePercent` (default 10%) of each filesystem. See it with:

```sh
kubectl get providers.banlieue.io <name> -n banlieue-system \
  -o jsonpath='{.status.failureDomains[0].attributes.capacity}'
```

The refusal messages, the settings and a test plan are in
[Capacity-Aware Scheduling](../guides/capacity-scheduling.md).

Two limits remain. Memory used by anything that is not a banlieue guest (the
host's own services, management nodes in `banlieue-nodes.slice`) is caught
only by the measured `memoryAvailableMiB`, which refreshes every 30 s; on a
shared host still declare a guests' budget. And capacity is checked at
placement, not reserved: VMs scheduled within one reconcile of each other
can both fit against the same free memory. Two storage classes on one
filesystem are checked separately, so give each filesystem one class.

Check and undo:

```sh
systemctl show banlieue-guests.slice -p AllowedCPUs -p CPUWeight -p MemoryMax -p TasksMax
systemctl show banlieue.slice -p CPUWeight -p CPUQuotaPerSecUSec -p MemoryMax
sudo rm -r /etc/systemd/system.control/banlieue.slice.d && sudo systemctl daemon-reload   # undo set-property
# guests: re-run install with your usual flags and no --guest-*
```

### Hosts installed before the guests slice

Re-running `install` adds `banlieue-guests.slice` and the updated templates.
A guest that is **already running** stays in `system.slice` until its unit
next starts: when its machine is recreated, or the host reboots. A reboot
inside the guest does not restart its VMM unit. Nothing is lost meanwhile:
`overhead` finds a guest wherever it runs, and `systemctl show -P Slice
banlieue-ch@<uid>.service` says where one is (the loop under
[Verifying](#verifying) lists them all).

## Measuring VM overhead

`banlieue host cloud-hypervisor overhead` samples every VM on the
host twice, `--seconds` apart (default 60), and splits the CPU each used into
guest work and what running it cost the host. It changes nothing and needs no
root.

```sh
banlieue host cloud-hypervisor overhead                 # 60 s window
banlieue host ch overhead --seconds 300                 # steadier, for a comparison
ssh admin@bar.foo.io banlieue host ch overhead          # from a workstation
```

| Flag | Default | Meaning |
| --- | --- | --- |
| `--seconds` | `60` | The sampling window. Longer smooths bursts; one minute settles a busy guest. |

Run it as any user: `/proc/*/task/*/stat` and cgroup files are
world-readable, and the verb opens files only. There is no reason to run it
as root.

```text
interval 60.0s; values are % of ONE host core (100 = one core busy)
vm                               guest vcpu-host       vmm     swtpm     total  overhead
guest:2000017                     12.4       7.9       0.1       0.0      20.4     64.5%
libvirt:node-a                    51.3      33.8       1.0       0.0      86.1     67.8%
node:node-b                       46.5      29.0       0.4       0.0      75.9     63.3%
overhead = (vcpu-host + vmm + swtpm) / guest
banlieue.slice total: 96.3 (every VM running in a banlieue slice)
```

| Column | Is |
| --- | --- |
| `guest` | The vCPU threads' time running guest code (`guest_time` in `/proc/<pid>/task/<tid>/stat`). |
| `vcpu-host` | The rest of the vCPU threads' time: KVM exits, **halt polling**, in-kernel emulation. |
| `vmm` | The VMM's other threads: virtio devices, I/O queues, the API. |
| `swtpm` | The vTPM emulator. |

VMs are found by cgroup name wherever they run: banlieue guests
(`guest:<uid>`, the VMM and swtpm units together), management-cluster nodes
from `scripts/bootstrap-k0s-cluster.sh` (`node:<name>`), and libvirt domains
(`libvirt:<name>`), so a host part-way through a move from libvirt compares
both VMMs side by side.

Reading the numbers:

- **Compare like with like.** An idle guest pays proportionally more host
  time (its vCPUs wake, poll and halt), so its overhead ratio looks worse than
  a busy one's. Put the same workload on both sides of a comparison.
- **`vcpu-host` is mostly the kernel, not the VMM.** In banlieue's own
  measurement, most of it was KVM halt polling: a KVM setting
  (`/sys/module/kvm/parameters/halt_poll_ns`), the same for QEMU and Cloud
  Hypervisor.
- **`vmm` is the part a VMM choice changes.** Cloud Hypervisor's was about a
  tenth of QEMU's there (0.1% against 1.0 to 1.2% of a core per VM).
- **The slice line is the kernel's own total** for `banlieue.slice` over the
  same window. It covers only VMs in the slice (a guest started before
  the slice existed is in the rows but not in it) and includes the short-lived
  processes the per-thread rows can miss. It is absent until a VM has
  started in the slice.
- **Values are percent of one core**, so a host's total capacity is its core
  count times 100 (9600 on a 96-core host).

How it attributes time: it reads each thread's `utime + stime` and
`guest_time` twice. vCPU threads are recognised by name (`vcpu<N>` for Cloud
Hypervisor, `CPU <N>/KVM` for QEMU); every thread of a `swtpm` process counts
as swtpm. A VMM that renamed its threads would shift time between columns, so
treat the split as a diagnostic, not an accounting record (the slice line
cannot be renamed).

## Smoke-boot a guest by hand

This proves the host can run the kind of guest banlieue will run: the
firmware boots a Kairos raw disk, the guest takes user-data from a NoCloud seed
on a virtio disk, and the network works. It is the roadmap 09 phase 0 check,
condensed. Run it as root, in a scratch directory.

```sh
mkdir -p /root/ch-smoke && cd /root/ch-smoke

# 1. A guest disk. Any Kairos cloudImage raw disk works; grow it first.
#    A Kairos cloudImage is exactly its payload size, and its first boot
#    creates a ~9 GiB state partition. Without room it stays in recovery.
cp --sparse=always /path/to/kairos.raw os.raw
truncate -s 20G os.raw

# 2. A NoCloud seed. The label must be CIDATA: there is no CD-ROM on this
#    VMM, so the guest finds the seed by filesystem label only.
cat > user-data <<'EOF'
#cloud-config
hostname: ch-smoke
users:
  - name: kairos
    groups: [admin]
    ssh_authorized_keys:
      - ssh-ed25519 AAAA... you@workstation
EOF
printf 'instance-id: ch-smoke-1\nlocal-hostname: ch-smoke\n' > meta-data
apt-get install -y genisoimage
genisoimage -quiet -output seed.iso -volid CIDATA -joliet -rock user-data meta-data

# 3. A tap on the bridge (br0 here; use your network class's bridge).
ip tuntap add dev chsmoke0 mode tap
ip link set chsmoke0 master br0 up

# 4. Boot. image_type=raw and nested=off are not optional; see Gotchas.
cloud-hypervisor \
  --api-socket path=/root/ch-smoke/api.sock \
  --firmware /opt/banlieue/firmware/ch-97eeb7b09/CLOUDHV.fd \
  --cpus boot=2,nested=off \
  --memory size=4G \
  --disk path=os.raw,image_type=raw path=seed.iso,readonly=on,image_type=raw \
  --net tap=chsmoke0,mac=52:54:00:00:00:51 \
  --rng src=/dev/urandom \
  --serial file=/root/ch-smoke/serial.log \
  --console off &
```

Watch `serial.log` for `ch-smoke login:`. The first boot installs the system
and reboots in place, which takes about two minutes. Find the guest's address
from the host's neighbour table and log in with your key:

```sh
ip neigh show dev br0 | grep 52:54:00:00:00:51
ssh kairos@<address> hostname      # prints ch-smoke if the seed was applied
```

Clean up:

```sh
ch-remote --api-socket /root/ch-smoke/api.sock shutdown-vmm
ip link del chsmoke0
rm -rf /root/ch-smoke
```

---

## What gets installed, and why

Every systemd unit setting, the polkit rule, the tmpfiles entry, the guest
identities in `/etc/userdb` and the directory permissions are explained,
setting by setting, in
[Cloud Hypervisor host: systemd, polkit, identities](cloud-hypervisor-host-systemd.md).
The files themselves are templates in `deploy/provider-cloud-hypervisor/host/`,
which this script renders; running it against a remote host (`--remote`)
copies them along.

## Connect it to a cluster

The host is a `Provider` whose `ProviderClass` is **External**:
the operator gives it an identity in the cluster but runs nothing, and the
process runs here. Three steps, in order.

1. **In the cluster**, install banlieue if you have not: `banlieue bootstrap
   operator` installs the `cloud-hypervisor` ProviderClass (`deployment:
   External`) and its ClusterRole alongside everything else. Then apply the
   host's `Provider` and what its VMs use: example 02 is a complete set.
   The Provider names **no** `credentialsRef` (this provider reads no
   Secret; one set is refused) and its name must be the host's
   `PROVIDER_NAME`:

    ```sh
    kubectl apply -f examples/02-virtualmachine-cloud-hypervisor.yaml
    ```

    Example 02 keeps its Provider minimal. For a production host,
    `examples/01-provider-cloud-hypervisor.yaml` is the same Provider in
    full, each field explained: several storage and network classes mapped
    to host classes, the `vtpm` feature, the EK trust bundle, and
    `scheduling.cpuOvercommitRatio`, with the status capacity the host
    publishes back.

    The operator creates the Provider's ServiceAccount and a Role scoped to
    that one Provider, its machines, its Lease and renewing its own token.
    External Providers live in the operator's install namespace
    (`banlieue-system`): that is the only namespace where it may grant token
    renewal.

    It also grants the host, in the build namespace only, a Role that lets it
    open a port-forward to the one artifact-serving pod
    (`banlieue-artifact-serve-0`) and read that pod, so a host can fetch a
    built disk from the cluster. The Role names the pod and nothing else: no
    `exec`, no logs, no other pod, no Secret. The operator must hold the same
    two rules in the build namespace to grant them: `banlieue bootstrap
    imagebuilder` installs that Role with the build namespace, and a GitOps
    install applies `deploy/operator/rbac/build-role.yaml`.

    To let one host serve VMs in tenant namespaces, set
    `spec.namespaceSelector` on its `Provider`. The
    operator then also binds the opt-in
    `banlieue-provider-cloud-hypervisor-shared` ClusterRole (machine access in
    the matching namespaces, no Secrets or ConfigMaps) to the host's
    ServiceAccount. The host reads the selector once, at startup: restart
    `banlieue-provider-cloud-hypervisor` after changing it. See
    [Multi-tenancy](../guides/multi-tenancy.md).

2. **Issue the host its first credential**, as a cluster admin, anywhere
   your kubeconfig works:

    ```sh
    banlieue bootstrap cloud-hypervisor-host --provider <PROVIDER_NAME> --output-dir /tmp/creds
    ```

    This writes `kubeconfig` (your cluster's server and CA, reading its token
    from `/etc/banlieue/credentials/token` on the host) and `token`, both
    `0600`. Copy the directory to the host.

3. **On the host, as root**, in one step: bootstrap, install the
   credentials, seed the image cache, start the provider.

    ```sh
    sudo PROVIDER_CREDENTIALS=/tmp/creds \
         BASE_IMAGE=/var/lib/libvirt/images/kairos-ubuntu-2404.raw \
         STORAGE_CLASSES="default=/srv/banlieue/ch" \
         NETWORK_CLASSES="default=virbr0" \
         scripts/ch-host-provider-up.sh
    ```

From then on the provider **renews its own token** at half its lifetime
(24 h by default) and replaces the token file in place; the kubeconfig
never changes. A host down for longer than one lifetime comes back with an
expired token — run step 2 again. To **revoke** a host's credential, delete
its ServiceAccount: every token issued for it stops working at once, and
the operator recreates the account for a fresh step 2.

Within seconds the `Provider` reports its failure domain and the `VMImage`
row for this host turns ready:

```sh
kubectl get providers.banlieue.io -n banlieue-system -o yaml   # status.failureDomains, status.workload.mode: External
kubectl get vmimage kairos-ubuntu-2404-ch -o jsonpath='{.status.perProvider}'
```

The failure domain's `attributes.raw` also carries what the host has to
give: `cpus`, `cpuModel`, `memoryMiB`, `hugepagesMiB` (reserved, so not
free memory), and
`nestedVirtualization: "false"`, which this class never offers.

Upgrading the provider is re-running `install` with
`--provider-binary <new build>`, which replaces `/usr/local/bin/banlieue` and
the unit files and restarts `banlieue-provider-cloud-hypervisor` (see
[Choosing the VMM version](#choosing-the-vmm-version-and-where-it-comes-from)):
guests are their own `banlieue-ch@` units and keep running, and the new
process adopts them. `make ch-restart-e2e` checks exactly that on a host.

## Guest addresses (DHCP)

A guest on a DHCP interface has no address until it takes a lease, and it runs
no agent to ask. The provider learns it two ways and publishes both in
`status.addresses` with `addressSource: Neighbour`
(more details [here](https://github.com/firestoned/banlieue/blob/main/docs/adr/0179-cloud-hypervisor-learns-a-bridged-guests-address-from-its-own-arp.md)):

1. **The guest's own ARP on its tap**, listed first. Every ARP a guest sends
   names its own address, and every frame it sends crosses its tap. The provider
   keeps one packet socket per tap, bound to that tap, with a kernel filter that
   keeps only the ARP the guest transmits (so it works on a bridge port, which is
   every tap the provider makes), opened before the VMM starts, so the ARP the guest sends while it takes its lease is
   heard. A frame counts only when both its Ethernet source and its ARP sender
   are the NIC's MAC. The provider sends nothing.
2. **The host's neighbour table** for the NIC's MAC on its bridge, which knows a
   guest once it has talked to the host.

The first is what makes a **bridged class** work: a class on a bridge over the
physical NIC, whose guests take their address and gateway from the LAN. Such a
guest never talks to the host, so the table alone never learns it. On a NAT
bridge, where the host is the gateway, both sources agree.

The first needs `CAP_NET_RAW`, which the provider unit grants. A host whose unit
predates it logs `cannot read guests' ARP on their taps without CAP_NET_RAW`
once and falls back to the table; re-run `install` to update the unit. A running
guest keeps the addresses last published while the provider restarts, and a
guest that renumbers shows its new address first.

## Static addresses

A guest on a static interface (`ipam.static`, `networkOverrides`, or a pool's
`spec.addressing`) gets its address from the NoCloud seed: the provider writes
a cloud-init `network-config` matched by the NIC's derived MAC, and writes a
seed for that even when the machine has no user-data
(more details [here](https://github.com/firestoned/banlieue/blob/main/docs/adr/0114-static-addressing-in-the-nocloud-seed.md)).
Kairos guests apply no `network-config`; they take the address from the
`${IP}`/`${PREFIX}` placeholders in their user-data. Both cases, with
examples: [cloud-init on libvirt, Static addresses](cloud-init-on-libvirt.md#static-addresses).
Until the provider observes the guest (its ARP on its tap, or the host's
neighbour table), a running static machine reports its declared address with
`addressSource: Static`; the first observation replaces it.

## Images from the cluster (`Url` sources)

A `BackingFile` source names a file you copied into a storage class's
`images/` directory yourself. A `Url` source is built in the cluster by
banlieue-imagebuilder like any other. The host cannot mount the cluster's
artifacts volume, so the imagebuilder also keeps a gzipped copy of each
finished disk in an **artifact store** beside it, and the host fetches that
copy through the Kubernetes API from one read-only serving pod. No registry
is involved and the host holds no pull credential
(more details [here](https://github.com/firestoned/banlieue/blob/main/docs/adr/0190-artifact-delivery-to-host-resident-providers-from-the-cluster-by-port-forward.md)).

1. **In the cluster**, create the store and the serving pod, then point the
   imagebuilder at the store. The store is a `ReadWriteMany` volume, so pick
   a StorageClass that supports it, and size it for the compressed disks of
   the images you keep (a disk is roughly a fifth of its raw size):

    ```sh
    # Set storageClassName in artifact-store.yaml first (for example shared-nas).
    kubectl apply -f deploy/imagebuilder/artifact-store.yaml   # 50Gi PVC banlieue-artifact-store
    kubectl apply -f deploy/imagebuilder/artifact-serve.yaml   # banlieue-artifact-serve-0, read-only
    ```

    In `banlieue-imagebuilder-config`, then restart the imagebuilder:

    ```yaml
    BANLIEUE_ARTIFACT_STORE_CLAIM: "banlieue-artifact-store"
    ```

    Once a `VMImage` with a `cloud-hypervisor` `Url` source finishes building,
    a publish Job writes `<vmimage-name>-<raw sha256>.raw.gz` into the store
    and `status.buildArtifact.served` names it and carries both hashes. With
    the store configured the registry push is skipped; see
    [using the imagebuilder](../guides/using-banlieue-imagebuilder.md#cloud-hypervisor-hosts-served-from-the-cluster).

2. **On the host**, name the build namespace and the serving pod in the host
   config. The installer does not write this section: add it by hand, and add
   it again after any `install --only host --force`, which regenerates the
   file from its flags.

    ```toml
    # /etc/banlieue/cloud-hypervisor.toml
    [artifacts]
    namespace = "banlieue-imagebuild"
    pod = "banlieue-artifact-serve-0"
    port = 8080                 # the default
    keep_unreferenced = 1       # superseded images kept per name, for a rollback
    ```

    ```sh
    sudo systemctl restart banlieue-provider-cloud-hypervisor
    ```

    **The host fetches only from that pod.** `VMImage` status is written in
    the cluster; which pod a host trusts is the host owner's decision, so the
    namespace and pod name come from this file and never from status. The
    operator grants the host's ServiceAccount `get` and `create` on
    `pods/portforward` and `get` on `pods`, each limited to that one pod name
    in the build namespace, and nothing else there.

The provider then starts `banlieue-ch-import-<vmimage uid>.service`, which
opens a port-forward to the serving pod, requests the file with an HTTP
`Range` (an interrupted transfer resumes where it stopped), checks the
compressed file against `compressedSha256`, unpacks it sparse while hashing,
and renames the result into place only when it matches `rawSha256`. A
mismatch fails the unit and leaves nothing behind. The file is written as
`images/<vmimage-name>-<raw sha256>.raw` with a small `.pulled` marker
beside it, in one storage class, and reflinked (or sparse-copied) into the
others. The row turns ready when every storage class holds it, and
`resolvedRef` is the file name:

```sh
kubectl get vmimage <name> -o jsonpath='{.status.buildArtifact.served}'
kubectl get vmimage <name> -o jsonpath='{.status.perProvider}'   # reason: Importing, then Reconciled
systemctl status 'banlieue-ch-import-*'                           # while it runs
```

The `perProvider[].reason` values are those in the table in the next
section, with the same meaning.

**Cache housekeeping.** A file carries the `.pulled` marker only if banlieue
fetched it, and **only a file with the marker is ever deleted**. After an
import the host removes fetched images nothing uses any more (a rebuild's
previous digest), keeping the newest `keep_unreferenced` per image name.
Files you placed yourself for `BackingFile` sources have no marker and are
never touched, whatever they are called. Files from older releases named
`sha256-<digest>.raw` are still recognised as fetched. Two images with the
same disk content get two names, and the second shares the first's blocks
where the filesystem allows (a reflink), so the extra space is small.

## Images from a registry (`Url` sources)

This is the fallback for sites without an artifact store. A `served` status
takes precedence on a host that has an `[artifacts]` section, and the
imagebuilder skips the push when its store is configured.

A `BackingFile` source names a file you copied into a storage class's
`images/` directory yourself. A `Url` source is built in the cluster by
banlieue-imagebuilder like any other, and reaches this host through an OCI
registry, since the host cannot mount the cluster's artifacts volume:

1. **In the cluster**, give the imagebuilder a repository to push to. In
   `banlieue-imagebuilder-config`:

    ```yaml
    BANLIEUE_REGISTRY_REPOSITORY: "registry.internal:5000/banlieue/disks"
    BANLIEUE_REGISTRY_CREDENTIALS_SECRET: "banlieue-registry-push"
    ```

    If the registry is served by a private CA, also set
    `BANLIEUE_REGISTRY_CA_BUNDLE_CONFIG_MAP` (or `…_SECRET`) to a bundle in
    that namespace, and on a cluster that mirrors images set
    `BANLIEUE_PUSH_IMAGE` to the mirrored banlieue image; see
    [using the imagebuilder](../guides/using-banlieue-imagebuilder.md#cloud-hypervisor-hosts-pushed-to-a-registry).

    The Secret is `kubernetes.io/basic-auth`, in the build namespace
    (`banlieue-imagebuild`). Once a `VMImage` with a `cloud-hypervisor`
    `Url` source finishes building, a push Job uploads it and
    `status.buildArtifact.ociArtifact.reference` names it by digest.

2. **On the host**, name the same repository, and give pull credentials if
   the registry needs them:

    ```sh
    # Regenerates the host config with the registry section. Repeat the
    # storage and network classes you installed with: the file is rewritten
    # from these flags. Only the host stage runs, so the EK CA is untouched.
    sudo banlieue host cloud-hypervisor install --only host --force \
         --network-class default=br0 \
         --registry-repository registry.internal:5000/banlieue/disks
    # only if the registry needs credentials:
    sudo install -m 0640 -o root -g banlieue /dev/stdin /etc/banlieue/registry/username <<<'robot'
    sudo install -m 0640 -o root -g banlieue /dev/stdin /etc/banlieue/registry/password <<<'…'
    sudo systemctl restart banlieue-provider-cloud-hypervisor
    ```

    This writes a `[registry]` section into the host config. **The host
    pulls only from that repository, only by digest.** `VMImage` status is
    written in the cluster; which registry a host trusts is the host
    owner's decision, so a reference naming anything else is refused
    (`ForeignReference`).

The provider then starts `banlieue-ch-import-<vmimage uid>.service`, which
pulls the image once, verifies it, writes it sparse as
`images/sha256-<digest>.raw` in one storage class, and reflinks (or
sparse-copies) it into the others. The row turns ready when every storage
class holds it:

```sh
kubectl get vmimage <name> -o jsonpath='{.status.buildArtifact.ociArtifact}'
kubectl get vmimage <name> -o jsonpath='{.status.perProvider}'   # reason: Importing, then Reconciled
systemctl status 'banlieue-ch-import-*'                           # while it runs
```

| `perProvider[].reason` | Meaning |
| --- | --- |
| `RegistryNotConfigured` | This host's config has no `[registry]` |
| `AwaitingArtifact` | The build is not pushed yet; see `status.buildArtifact.ociArtifact` |
| `ForeignReference` | The pushed reference is not a digest in this host's repository |
| `Importing` | The import unit is running |
| `ImportFailed` | The unit failed; the message carries systemd's reason. It is retried on the next reconcile |
| `Released` | The `VMImage` is being deleted and this host has let go of it |

**Cache housekeeping.** After each import the host deletes pulled images
nothing uses any more (a rebuild's previous digest), keeping the newest
`keep_unreferenced` of them (`REGISTRY_KEEP_UNREFERENCED`, default 1).
Files you placed yourself for `BackingFile` sources are never touched.
Deleting a `VMImage` removes its file from every host (reason `Released`)
unless another image or a machine there still uses it; running guests are
unaffected either way, because each OS disk is its own file. The image
stays in `Terminating` until every Cloud Hypervisor host with a row has
released it. For a host that is gone for good, delete its `Provider` or
remove the finalizer by hand:

```sh
kubectl patch vmimage <name> --type json \
  -p '[{"op":"remove","path":"/metadata/finalizers/0"}]'   # check the index first
```

## vTPM, Deferred install and first-boot sealing

A `VMClass` with `tpmEnabled: true` needs a host that offers `vtpm`, and an
image whose disk ends up sealed to that guest's own TPM. Two ways get there:
an image installed `Deferred`, which runs the installer
in each guest, or an `Immediate` image that **seals itself on first boot**
([below](#first-boot-sealing)), which runs no installer.
For a `Deferred` image:

1. **Host:** the bootstrap's `tpm` step creates the host's EK CA; the host
   config's `[tpm]` section points at it. Declare the feature on the
   `Provider`:

    ```yaml
    spec:
      capabilities:
        features: [vtpm]
    ```

    The provider publishes `vtpm` only if the host can really run one, and
    publishes its EK CA on `status.ekCaCertificates`.

2. **Image:** `spec.template.installMode: Deferred`. For a `Url` source the
   imagebuilder builds the installer ISO; for `BackingFile`, put the ISO in
   the image cache yourself. Add example 17's
   `banlieue-guest-phase-cloud-hypervisor` stage, so the installed system
   reports over vsock (`systemd-notify`, systemd 256 or later; `socat` on
   older images).

What happens per machine: `swtpm_setup` manufactures the TPM once, as
`banlieue`, and writes the EK certificate to `/var/lib/banlieue/ek/<uid>/`;
the guest's own `swtpm` starts; the provider copies the installer into the
machine's directory (guests cannot read the cache), and the VMM boots it
from an empty disk; the installed system reports `phase=installed`; the
provider hot-unplugs the installer, deletes the copy and marks
`GuestReady`:

```sh
kubectl get cloudhypervisormachine <m> -o jsonpath='{.status.tpmEndorsementCertificates[0]}' \
  | openssl x509 -noout -subject -issuer        # CN=<machine>:<uid>, issuer swtpm-localca
kubectl get cloudhypervisormachine <m> -o jsonpath='{.status.guestInstalled} {.status.installMediaDetached}'
systemctl status 'banlieue-swtpm@*'
```

`make ch-vtpm-e2e` checks the vTPM half on a host (it creates a
`tpmEnabled` machine directly, since the controller refuses `tpmEnabled`
with an `Immediate` image that does not seal itself). `make ch-deferred-e2e` checks the whole path
with a Kairos installer ISO in the cache: install, sealing, the vsock
report, the eject, and a clean delete. It runs its test binary as root,
since it reads the guest's disk and the provider's state.

### First-boot sealing

Verified on a real host (2026-10-28): a sealed `GuestReady` pool
of two `tpmEnabled` members warmed in 125 s and refilled in 110 s, against
341 s for one `Deferred` install, and a machine with no vTPM halted in its
initramfs and reported `FirstBootSealingTimeout`.

A `VMImage` with `firstBootSealing` (Kairos v4.4.0 or later) is cloned as an
ordinary `Immediate` image: each guest's `os.raw` is a reflink (or a copy)
of the cached image, and the guest gets a freshly manufactured swtpm. On its
first boot Kairos seals `COS_PERSISTENT` (or the partitions the image lists)
to that vTPM, inside the guest's own copy; the cached image is never written.

The guest then has to say it is sealed. With no guest agent on this backend,
it reports over the same vsock as `phase=installed`, one more line:

```sh
NOTIFY_SOCKET=vsock-stream:2:1024 systemd-notify "sealed=COS_PERSISTENT"
```

A `Url` image gets this from banlieue's sealing layer, which reports on every
backend's channel at once. An image you built yourself (`BackingFile`,
recorded `firstBootSealing: Asserted`) must send it.

The provider records the reported partitions on
`status.sealedPartitions` (sticky) and holds `GuestReady` until every listed
partition is there:

| `GuestReady` | Means |
| --- | --- |
| `False`, `FirstBootSealingUnverified` | the guest reported `phase=installed` but not every partition sealed yet |
| `False`, `FirstBootSealingTimeout` | `firstBootSealing.timeoutSeconds` (600 by default) passed since `Ready` with no complete report (checked every 30 s while the report is due). A clone that cannot seal halts in its initramfs and says nothing; read `serial.log` in its machine directory |
| `True` | every listed partition is reported sealed, and the EK certificate is published |

```sh
kubectl get cloudhypervisormachine <m> -o jsonpath='{.spec.firstBootSealing} {.status.sealedPartitions}{"\n"}'
```

### Pre-laid images: sealed clones in about 40 s

For a `Url` image the imagebuilder pre-lays it when the `VMImage` sets
`spec.prelay`, with the pre-lay image banlieue publishes (see the
imagebuilder guide); for a `BackingFile` image you run the
script yourself, as below.

A Kairos raw image (AuroraBoot `disk.raw`) makes every clone run a recovery
boot, a reset that lays out `COS_STATE` and `COS_PERSISTENT`, and a reboot,
before the system it laid out seals and reports: **106 s** to `GuestReady`
on a Cloud Hypervisor host, over half of it that recovery path, plus 10 s of
GRUB menu countdown on each boot. A **pre-laid** image has had that reset
done once, at build time: a clone boots straight into the installed system,
seals `COS_PERSISTENT` to its own vTPM and reports, in **about 39 s**.

```sh
# On any Linux host with KVM, as root. 20 = the clones' OS disk size in GiB.
sudo scripts/prelay-kairos-raw.sh kairos-build.raw kairos-build-prelaid.raw 20
sudo cp --sparse=always kairos-build-prelaid.raw /srv/banlieue/ch/images/
```

For a test image whose boot you want to read, add kernel arguments with
`PRELAY_EXTRA_CMDLINE` (written to `COS_OEM`'s `grubenv` as `extra_cmdline`).
Kairos's own command line ends `console=ttyS0 console=tty1` and the last
`console=` is the one the initramfs writes to, so
`PRELAY_EXTRA_CMDLINE=console=ttyS0` puts the installed boot, unlock
included, in the machine's `serial.log`.

The script boots the image once under QEMU with no TPM and no network,
running none of the image's own configuration (only AuroraBoot's reset and a
throwaway admin user), so nothing is sealed and no stage of yours runs at
build time. It then empties `COS_PERSISTENT`, puts your configuration back,
sets GRUB's menu timeout to 0, and refuses the result unless the reset
really ran, nothing is LUKS and `COS_PERSISTENT` is empty. It takes about
three minutes.

What changes for you:

- The image is laid out for one disk size, and `COS_PERSISTENT` does not
  grow on a larger disk. Pre-lay at the clones' class disk size
  (`hardware.disks[0].sizeGiB`): a smaller disk is refused, and a larger one
  works but its extra space goes unused.
- It is 20 GiB apparent but sparse (about 3.3 GiB of data); copy it with
  `cp --sparse=always`, as above.
- Stages bound to the reset (`before-reset`, `after-reset`,
  `after-reset-chroot`) no longer run on clones; move anything they do to a
  `boot` stage.
- There is no GRUB menu to pick from on the console; automatic fallback after
  a failed boot still works.

Each clone still seals its own copy of the plaintext partition:
`make ch-sealing-isolation-e2e` passes against a pre-laid image.

### Put guest storage on a filesystem with reflinks

Each guest's `os.raw` is a **reflink** of the cached image where the
storage class's filesystem supports one (XFS with `reflink=1`, the default
for current `mkfs.xfs`, or btrfs), and a full copy where it does not (ext4).
A copy is not only slower to make: the guest boots while the copied data is
still dirty in the host's page cache, and the firmware's first disk flush
waits until all of it has reached the disk. Measured on one host with an
SATA SSD, with a pre-laid Kairos image of 2.5 GB of data
(roadmap 18, 2026-11-07):

| `os.raw` | Firmware hands over to GRUB |
| --- | --- |
| Copy on ext4 (the clone the provider makes there) | 7.4 s |
| Reflink on XFS | 0.96 s |

The wait is silent on the console, so it looks like a slow firmware. It
grows with the image's data and shrinks with the disk's write speed, and a
pool warming several members at once pays it for every clone. Put the
directories your `storage_classes` name (`/srv/banlieue/ch` by default) on
XFS or btrfs. To check a host:

```sh
findmnt -no FSTYPE -T /srv/banlieue/ch           # xfs or btrfs
sudo xfs_info /srv/banlieue/ch | grep -o 'reflink=[01]'   # XFS: reflink=1
```

When that directory is on a partition of its own (a `/srv` partition, say),
`scripts/ch-storage-to-xfs.sh` moves it in place: it checks that no guest is
running and that the copy fits elsewhere, copies the data aside, formats the
partition `mkfs.xfs -m reflink=1`, rewrites its `/etc/fstab` line (keeping a
backup, and only if `findmnt --verify` accepts the result), restores and
compares the data, and leaves the copy for you to delete. Without `--apply`
it only checks and prints the plan:

```sh
sudo scripts/ch-storage-to-xfs.sh /srv            # plan only
sudo scripts/ch-storage-to-xfs.sh --apply /srv
```

It refuses `/`, `/home`, `/var` and the like: storage that shares a system
partition needs a partition of its own. When the host has a swap partition
and enough memory, `scripts/ch-storage-swap-to-xfs.sh` makes one from it with
no downtime: it enables a swap file first, retires the swap partition (and
its hibernation `RESUME=` entry, rebuilding the initramfs), formats it XFS,
copies the storage directory onto it, and mounts it there, keeping the old
directory aside:

```sh
sudo scripts/ch-storage-swap-to-xfs.sh --swapfile /home/swapfile /dev/sdXN /srv/banlieue/ch           # plan only
sudo scripts/ch-storage-swap-to-xfs.sh --apply --swapfile /home/swapfile /dev/sdXN /srv/banlieue/ch
```

Otherwise, shrink a filesystem from a console and add a partition.

The provider checks too, by cloning one block between two unnamed files in
each storage class's directory, and names every class that cannot reflink in
its failure domain. It is not a gap: the Provider stays `Ready` and guests
still run there.

```sh
kubectl get providers.banlieue.io <name> -n banlieue-system \
  -o jsonpath='{.status.failureDomains[0].attributes.raw.storageWithoutReflink}'
```

## Attesting with x509pop

A guest normally attests with its vTPM: SPIRE's TPM attestor, an endorsement
key whose certificate this host's `swtpm_localca` issued. On a **shared** host
that anchor is only as good as everyone with root on the machine, because the
`swtpm-localca` state is readable and replaceable by the host's other tenants.

The alternative is SPIRE's `x509pop` attestor. The guest makes its own key, the
host signs a certificate for it with a dedicated **attestation CA** that
banlieue created and only the provider's user can read, and the SPIRE server
trusts a bundle of those per-host CAs. The vTPM path is untouched: a host may
serve guests that attest either way, and the guest image chooses.

```mermaid
sequenceDiagram
    participant G as Guest (key, CSR)
    participant V as vsock.sock_1025
    participant S as Provider signer
    participant P as SPIRE agent and server
    G->>V: one PEM CSR, then half-close
    V->>S: bounded request, EC P-256 public key only
    S->>S: CA:FALSE, no SAN, bounded validity, rate limit
    S-->>G: one PEM certificate (CN of the CA in the agent ID)
    G->>P: x509pop attestation with that certificate
    P->>P: verify against the bundle of per-host CAs
```

### When to opt in

Opt in on a shared host whose TPM tooling you cannot vouch for. A host you
fully control, whose vTPM path you already trust, gains little. Opting in is
deliberate and blunt: an opted-in host is `Ready=False` until the CA is
asserted on the `Provider` (below).

### Install

```sh
sudo banlieue host cloud-hypervisor install --attestation-ca-name bar.foo.io
# or, naming the CA after the host's short name:
sudo banlieue host cloud-hypervisor install --attestation
# a shorter certificate lifetime:
sudo banlieue host cloud-hypervisor install --attestation --attestation-certificate-ttl 30m
```

The `attestation` stage creates the CA once, as the provider's user, at
`/var/lib/banlieue/attestation-ca/` (directory `0700`, `ca.key` `0600`,
`ca.crt` `0644`) and writes this section into the host config:

```toml
[attestation]
ca_dir = "/var/lib/banlieue/attestation-ca"
certificate_ttl_secs = 3600
```

It also runs with `install --only host`. A re-run never overwrites the CA: it
reports the existing name. A host that did not opt in gets no section, and an
existing section is kept like the rest of the config. `--dry-run` prints the
plan and changes nothing. `preflight` and `status` report the CA's name and
expiry, and refuse a key that is not `0600`, a directory open to group or
world, or a key or directory the provider's user does not own. The key is
never printed.

### The administrator step

The installer prints the path of `ca.crt`, its common name and one action. Do
it once per host:

1. Copy that single certificate into `Provider.spec.attestation.hostCa`.
2. Add the same certificate to the SPIRE server's x509pop bundle. The common
   name must be **unique across the bundle**; banlieue does not check this.

banlieue never discovers or verifies the certificate: you assert it.

### `HostCaMissing`

If the host config has `[attestation]` and the `Provider` has no
`spec.attestation.hostCa`, the provider sets `Ready=False` with reason
`HostCaMissing` (or `HostCaUnreadable`), names the field, and creates no guest
while it holds. Assert the certificate and the condition clears. A host that
must keep running vTPM guests without the assertion should not opt in.

### Rotation

```sh
sudo banlieue host cloud-hypervisor install --rotate-attestation-ca \
  --attestation-ca-name bar.foo.io-2
```

Rotation creates a **new** CA and requires a **new name**: a name must never be
reused for a different key. It is refused when the name equals the current one,
when no name is given, or when there is no CA to rotate. Then re-assert: put
the new `ca.crt` in `Provider.spec.attestation.hostCa` and in the SPIRE bundle
(keep the old one in the bundle until its certificates have expired), and
restart the provider unit so the signer loads the new CA. `--force` never
rotates this CA, although it rotates the EK CA.

### Having a PKI sign the CA

The default CA signs itself, so each host's `ca.crt` goes into the SPIRE bundle
one host at a time. If your organisation runs a PKI (here, OpenBao), it can sign
the host's CA instead: every host CA then chains to **one root**, the bundle
holds that root alone, and each signing is in the PKI's audit log. **The key is
still made on the host and never leaves it**; only a certificate request does.

Use a PKI mount of its own for this, with its root key inside the PKI, **never
the root whose CAs sign SVIDs**: the `x509pop` bundle trusts everything that
chains to it, so trusting the SVID root would let each SPIRE server's own CA vouch
for a node.

#### In one run, with OpenBao

After `banlieue bootstrap cloud-hypervisor-host` and the copy of its output to
`/etc/banlieue/credentials`, the host holds a ServiceAccount token of its own.
The installer logs in to OpenBao with it, has the request signed, imports the
result and writes the section:

```sh
sudo banlieue host cloud-hypervisor install --only attestation \
  --attestation-ca-name bar.foo.io \
  --attestation-ca-openbao-addr https://bao.example.com:8200 \
  --attestation-ca-openbao-mount pki-ch-attestation \
  --attestation-ca-openbao-auth-mount computefabric-example-v2 \
  --attestation-ca-openbao-role ch-ca-bar.foo.io
```

It makes the key and request first (a request that is already pending is reused,
so a failed signing never wastes a key), then asks OpenBao. Whatever comes back
goes through the same checks as a certificate you carried over by hand, so a wrong
answer installs nothing. Add `--dry-run` to see the plan with no network call. The
installer prints the path of `ca.crt` and the one administrator action of
[the administrator step](#the-administrator-step).

What the installer will and will not do: it talks only to an `https` address with
the host's own trust store (there is no flag to skip verification); it sends the
ServiceAccount token only to the login endpoint; it never puts a token in argv, the
environment or a log; it never prints a reply (an error names the step and the HTTP
status); and it revokes the OpenBao token when it is done.

#### What OpenBao must enforce

The OpenBao side is built and owned by the OpenBao repository
(`scripts/attestation-ca.sh`: `init` once, then `host` before and `done` after each
install, an administrator's step). The installer only works inside what that script
sets up, so this is the contract, layer by layer. It is **tested there against a real
OpenBao** (a throwaway server, real JWT logins, the exact five parameters the installer
sends): every row below is a test, not an assumption. Nothing has been run on a live
server yet.

| Layer | What | Why |
| --- | --- | --- |
| Identity | A JWT role on the cluster's mount bound to this host's exact ServiceAccount and the cluster's audience | No other host's token logs in to it |
| Authorization | A policy on `<mount>/root/sign-intermediate` and nothing else, requiring all five parameters (`csr`, `common_name`, `max_path_length`, `ttl`, `use_csr_values`) and pinning `common_name` to this host's CA name, `max_path_length` to `0`, `ttl` and `use_csr_values` to `false` | The request cannot ask for more; a host can only get a CA under its own name |
| The token | `token_ttl` of five minutes at most, `token_num_uses` of `1`, `token_bound_cidrs` set to the host's address (a login from another address is refused too), no `default` policy | A stolen token is spent, expired, or unusable from anywhere else, and can do the one signing and nothing else |
| Uniqueness | The script lists the certificates already on the mount and refuses a name that has been issued | The issuer CN is in every agent ID, so two hosts with one name lose the confinement |
| Lifetime | The script deletes the role and its policy after a successful import; a rotation makes a new pair under a new name | A JWT role cannot count logins |
| The mount | A dedicated mount, root key generated inside OpenBao, `max-lease-ttl` set to the longest CA you accept | The installer's own cap (ten years) is only a second check |
| Detection | OpenBao's audit log, and an alert on a `sign-intermediate` call outside an onboarding | Notice the lifetime layer failing |

An example, with placeholder names, of what the script writes for one host (a
specification for that repository, not something to paste):

```hcl
path "pki-ch-attestation/root/sign-intermediate" {
  capabilities        = ["update"]
  required_parameters = ["csr", "common_name", "max_path_length", "ttl", "use_csr_values"]
  allowed_parameters  = {
    "csr"             = []
    "common_name"     = ["bar.foo.io"]
    "max_path_length" = ["0"]
    "ttl"             = ["8760h"]
    "use_csr_values"  = [false]
  }
}
```

and a JWT login role on `computefabric-example-v2` named `ch-ca-bar.foo.io`,
bound to the host's ServiceAccount subject, with that policy, `token_ttl=5m`,
`token_num_uses=1`, `token_bound_cidrs=["192.0.2.10/32"]` and no default policy.

**OpenBao's ACL compares a pinned value together with its JSON type**, found by
testing against a real server: a string pin matches a string, a boolean pin a boolean,
and an integer pin never matches a JSON number. So the policy pins `max_path_length`
as the string `"0"` and `use_csr_values` as the boolean `false`, and the installer
sends exactly those types (the path length as `"0"`, not `0`). A client that sends the
integer is refused, which fails closed.

The `ttl` the installer sends is `--attestation-ca-openbao-ca-ttl` (default `8760h`),
written exactly as the policy pins it: a value the policy does not list is refused.

!!! warning "One residual risk"
    Until the script deletes the role, a compromised host can log in again and
    obtain more CAs **under its own name**, each valid for the pinned lifetime. The
    pins, the one-use token and the address binding bound it, and the audit log makes
    it visible. Delete the role as soon as the import has succeeded.

#### A host with no cluster identity

Mint a token with the same pins (five minutes, one use, the policy above) and give
the installer the file, owned by root:

```sh
sudo banlieue host cloud-hypervisor install --only attestation \
  --attestation-ca-name bar.foo.io \
  --attestation-ca-openbao-addr https://bao.example.com:8200 \
  --attestation-ca-openbao-mount pki-ch-attestation \
  --attestation-ca-openbao-token-file /root/bao.token
```

The file is read once and **removed whether or not the signing worked**: a spent
token is useless and a leftover one is a lure.

#### By hand, without OpenBao

```sh
# 1. Make the key and the request (no certificate yet, no [attestation] section).
sudo banlieue host cloud-hypervisor install --only attestation \
  --attestation-ca-csr --attestation-ca-name bar.foo.io
# 2. Have /var/lib/banlieue/attestation-ca-pending/ca.csr signed as an
#    intermediate (CA:TRUE, path length 0, keyCertSign only), after checking the
#    name has not been used on that mount. Save the certificate, then any chain.
# 3. Install it. Every check runs before anything is written.
sudo banlieue host cloud-hypervisor install --only attestation \
  --attestation-ca-import /root/signed.pem
```

The signed certificate must carry the pending key, be named by the request, be a CA
that signs leaves and nothing else, be valid now and expire within ten years, and
join its chain. Anything else is refused and the request stays. `ca.crt` is the host
CA alone, so `hostCa` is still one certificate; `ca-chain.pem` beside it holds the
host CA and its intermediates (never the root), and the signer answers each request
with the guest certificate followed by that chain, so the SPIRE bundle can hold the
root alone. Until you import, a live CA keeps serving, and `preflight` and `status`
show the pending request.

Rotation works the same way: add `--rotate-attestation-ca` with a **new** name to
make the request, and again to import, which replaces the live CA only after every
check has passed.

#### `HostCaExpired`

A self-signed CA lives ten years; a signed one lives what its signer chose, and the
provider does not renew it. Once the CA is past its `notAfter` the provider sets
`Ready=False` with reason `HostCaExpired` and creates no guest, rather than sign
certificates no verifier accepts. `status` shows the days left, and `preflight`
refuses an expired CA. Renewal is rotation, under a new name.

| Symptom | Likely cause |
| --- | --- |
| `signed CA certificate rejected: ...` | The text names the failed check: wrong key, wrong name, not a CA, path length not zero, no `keyCertSign`, expired, not yet valid, valid too long, a broken chain. Fix the signing and import again; the request is kept. |
| `OpenBao: login refused (HTTP 403)` | The role is not bound to this ServiceAccount, the audience differs, the address is not the bound one, or the role was already deleted. |
| `OpenBao: sign refused (HTTP 400/403)` | The request asked for something the policy does not list, or the name differs from the pinned one. Check `--attestation-ca-name` and `--attestation-ca-openbao-ca-ttl` against the policy. |
| `the host's ServiceAccount token: ...` | Run `banlieue bootstrap cloud-hypervisor-host` and copy its output to `/etc/banlieue/credentials` first. The request is kept. |
| `a request is already pending` | Import its certificate, or remove `/var/lib/banlieue/attestation-ca-pending` to start again. |

### OpenBao signs every guest certificate (no CA on the host)

With many hosts, a CA on each one makes revoking a host a CA operation. The
alternative is to keep no CA on the host at all: the provider still answers
each guest on `vsock.sock_1025` and still checks the request (size, EC P-256
key, the CSR's own signature, the per-guest rate limit), but it has **OpenBao
sign** the certificate, under the provider's own identity, and checks what comes
back before the guest sees it. There is no `ca_dir`, no `ca.crt` to assert on
the `Provider`, and no `HostCaMissing` or `HostCaExpired` hold.

Write the section by hand (the installer does not write this one yet):

```toml
[attestation]
certificate_ttl_secs = 86400          # default one day; 300 to 604800

[attestation.openbao]
address = "https://bao.example.com:8200"   # a bare https origin
auth_mount = "kubernetes"                  # OpenBao's Kubernetes auth mount
auth_role = "banlieue-node-certificates"   # the login role on it
pki_mount = "pki-x509pop"                  # the PKI mount that signs node certificates
pki_role = "x509pop-node"                  # its role
trust_domain = "sandbox.example.com"       # the SPIFFE trust domain in the SAN
audience = "openbao"                       # default; the audience OpenBao's role pins
```

`ca_dir` and `[attestation.openbao]` are exclusive: a section with both, or with
neither, stops the provider at start, as does any value out of shape (an `http`
address or one with a path, a mount or role with characters other than letters,
digits, `.`, `-`, `_`, a trust domain with uppercase letters). Restart the
provider unit after editing the file.

Re-running `install` (all stages, `--only host`, or `--force`) keeps this
section as it is and makes no CA on the host. A flag about a host CA
(`--attestation`, `--attestation-ca-name`, `--attestation-certificate-ttl`,
`--rotate-attestation-ca`, `--attestation-ca-csr`, `--attestation-ca-import` or
any `--attestation-ca-openbao-*`) is refused on such a host before anything is
changed: to change the signer or the certificate lifetime, edit the section.
`banlieue host cloud-hypervisor status` names the OpenBao address that signs.

For each guest request the provider:

1. asks the API server for a **new token for its own ServiceAccount**, scoped to
   `audience` and valid ten minutes. It never sends its API token
   (`/etc/banlieue/credentials/token`) to OpenBao, and never writes the new one
   anywhere;
2. logs in at `auth/<auth_mount>/login` with `auth_role` and that token;
3. posts the request to `<pki_mount>/sign/<pki_role>` with exactly `csr`,
   `common_name` (the machine's UID), `uri_sans`, `exclude_cn_from_sans = true`
   and `ttl`;
4. revokes the OpenBao token.

The certificate carries one URI SAN,
`x509pop://<trust_domain>/provider/<ServiceAccount>`, where the ServiceAccount is
the provider's own (`banlieue-provider-cloud-hypervisor-<Provider name>`). The
provider refuses to start if its token belongs to another ServiceAccount. The
answer is verified: the certificate must certify the guest's key, carry the
machine's UID as its only common name and that URI as its only SAN, and must not
be a CA. The guest gets the certificate and the chain above it, without the root
and without repeats. Anything else answers the guest nothing, and the signer's
counters record it (`upstream` when OpenBao did not sign, `bad_issued` when its
certificate was refused).

What OpenBao must enforce, on its side: the login role binds the provider
ServiceAccounts' namespace and name pattern and pins `audience`, and issues
tokens with one use, a short TTL and no default policy; the PKI role sets the
URI SAN from the login's ServiceAccount name (templated `allowed_uri_sans`) and
refuses any other, fixes the key type and usage, and caps the TTL. The
ServiceAccount's existing permission to request tokens for itself is all the
provider needs from the cluster.

### The honest limit

This is not a claim that x509pop is stronger than a trusted TPM. The signer
still trusts the host it runs on: a compromised host mints certificates for its
own guests. What changes is custody and blast radius. The signing key is made
by banlieue, owned by the provider's user alone, and never readable by a guest
uid; and its common name is in every agent ID it signs, so a compromised host
speaks only for its own guests.
## PCI passthrough (VFIO): a whole GPU for a guest

PCI passthrough gives a guest a whole host PCI device, typically a GPU,
with its VMM still sandboxed: it runs as the guest's own uid, with Landlock
on, and can open only the one IOMMU group root granted it (more details
[here](https://github.com/firestoned/banlieue/blob/main/docs/adr/0136-cloud-hypervisor-guests-get-whole-pci-devices-through-vfio.md)).
The host declares which devices may be used; a machine names a class; a
device belongs to one guest at a time and goes back to the host when that
guest is deleted. Only Cloud Hypervisor hosts serve devices: on every other
backend a `VMClass` with `spec.hardware.devices` is refused
(`Unsupported`), so a VM never comes up without the device its class
promised.

It needs Cloud Hypervisor v55.0 or later, the release `install` pins: older
releases cannot open a device with the VMM's sandbox on.

### Prepare the host (yours, not banlieue's)

banlieue never edits the bootloader or binds drivers: both need a reboot,
which an idempotent installer must not do.

1. **IOMMU on.** VT-d or AMD-Vi in firmware, and on the kernel command line
   `intel_iommu=on iommu=pt` (Intel) or `amd_iommu=on iommu=pt` (AMD).
2. **The devices on `vfio-pci` at boot**, before any host driver claims
   them. With a GPU, bind all its functions (video, audio, USB, UCSI): they
   share its IOMMU group. For example, by `vendor:device` (`lspci -nn`):

    ```sh
    # /etc/modprobe.d/vfio.conf
    options vfio-pci ids=10de:2684,10de:22ba
    softdep nvidia pre: vfio-pci
    softdep snd_hda_intel pre: vfio-pci
    ```

    then rebuild the initramfs and reboot.
3. **Leave isolation alone.** Do not use `pcie_acs_override` or
   `vfio_iommu_type1 allow_unsafe_interrupts=1`, which many passthrough
   guides suggest: both make an IOMMU group stop confining what the device
   can reach, and preflight refuses a host with either.
4. **Leave `/dev/vfio` alone.** No udev rule that re-owns group nodes (a
   `root:kvm 0660` rule opens every group to every guest), and do not use
   the same devices from libvirt (`<hostdev>` re-owns nodes itself).

Check what you have:

```sh
ls /sys/kernel/iommu_groups/                       # not empty
readlink /sys/bus/pci/devices/0000:01:00.0/driver   # .../vfio-pci
ls /sys/bus/pci/devices/0000:01:00.0/iommu_group/devices/
cat /sys/bus/pci/devices/0000:01:00.0/reset_method  # e.g. "flr bus"
ls -l /dev/vfio/                                    # vfio, and one node per group, root 0600
```

### Declare the devices

```sh
sudo banlieue host cloud-hypervisor install \
  --device-class gpu=0000:01:00.0 \
  --guest-memory-max 48G \
  <your usual flags>
```

`--device-class name=address[,address...]` names whole PCI functions by
address; repeat it for more classes. Run `preflight` with the same flags
first: it changes nothing. It writes `[device_classes]` in the
host config. A device guest pins all of its memory, which the host can
never reclaim, so a device class needs `--guest-memory-max`: the ceiling on
all guests together (above).

On a host whose config `install` keeps, a `--device-class` that differs
from the config is refused like any other class flag: add the class to
`[device_classes]` in `/etc/banlieue/cloud-hypervisor.toml` and re-run.

Preflight (and so `install`) and `selftest` refuse, naming the device and
what is wrong:

| Refused | Why |
| --- | --- |
| No IOMMU (`/sys/kernel/iommu_groups` empty) | Nothing would confine the device's DMA |
| `pcie_acs_override` on the kernel command line | It splits groups the hardware does not isolate |
| `allow_unsafe_interrupts` set | VFIO without interrupt remapping |
| No `/dev/vfio/vfio` | The `vfio` module is not loaded |
| A device that does not exist, is not on `vfio-pci`, or has no `reset_method` | It could not be handed out, or reset between guests |
| Another endpoint in its IOMMU group on a host driver (PCI bridges excepted) | The group is not viable: the device's DMA could reach it |
| A group node that is not `root:root 0600` or a guest uid's `0600` | Something else (udev, libvirt) manages it |
| Two declared devices in one IOMMU group, or one device in two classes | A group is assigned whole, to one guest |
| A device class without `--guest-memory-max` | Pinned memory needs a ceiling |

Install also prints each declared device's IOMMU group members. **A guest
given a device can reach every function in its group**, attached or not:
declaring a device declares its group.

### Publish them

Map an abstract class to the host's on the `Provider`, and declare the
feature:

```yaml
spec:
  capabilities:
    deviceClasses:
      - name: gpu                 # what a VMClass will name
        target: {hostClass: gpu}  # a class in [device_classes]
        # namespaceSelector: ...  # which served namespaces may use it (absent: the Provider's own)
        # maxPerNamespace: 1      # how many one namespace may hold together (absent: no limit)
    features: [gpuPassthrough]
```

The provider checks the devices the same way every pass and publishes each
host class's count on its failure domain. `gpuPassthrough` is published only
while at least one device class is usable, as `vtpm` is:

```sh
kubectl -n banlieue-system get provider <host> \
  -o jsonpath='{.status.failureDomains[0].attributes.capacity.devices}'
# [{"deviceClass":"gpu","total":1,"free":1,"vendorDevice":"10de:2684"}]
```

A mapped class the host cannot serve keeps the `Provider` not `Ready`
(`CapabilitiesIncomplete`), with the first reason in the message.

### Give a guest a device

A `VMClass` names the abstract class:

```yaml
spec:
  hardware:
    cpus: 4
    memoryMiB: 8192     # pinned in full while the guest holds the device
    devices:
      - name: gpu0      # the guest's device id
        deviceClass: gpu
```

The scheduler places a `VirtualMachine` of that class only on a host whose
`Provider` maps the class and publishes a free device of it, counting VMs
already placed there and not yet running. A VM that is already placed keeps
its host. `examples/36-vmclass-gpu.yaml` is a whole example.

A Cluster API worker names the **host's** class on its template, as it names
the host's storage and network classes:

```yaml
spec:
  template:
    spec:
      devices:
        - name: gpu0
          deviceClass: gpu
```

No scheduler runs for a Cluster API machine, so the host itself assigns the
device and never gives one to two machines. With one GPU per worker, set the
`MachineDeployment`'s `rollout.strategy.rollingUpdate` to `maxSurge: 0,
maxUnavailable: 1`: with a surge, the new worker waits forever for the GPU
the old one holds. See `examples/35-capi-gpu-workers-cloud-hypervisor.yaml`.

`spec.devices` cannot be changed once the machine exists: delete and
recreate it. Likewise, editing a `VMClass`'s devices or the `Provider`'s
`deviceClasses` changes nothing for machines that already exist; it applies
to machines created afterwards. A device's `name` is its id in the VM, so it
may not be `os`, `seed`, `install`, one of the machine's NIC names, or
another device's name. A VM with a device cannot be moved
(`VirtualMachineMove` is rejected with `DevicesNotMovable`).

Each host class may be mapped by at most one entry of `deviceClasses`, and
entry names are unique: the `namespaceSelector` and `maxPerNamespace` the
host enforces are then always the ones of the class a VM named.

### What the host does

1. **Reserve.** One machine at a time, the provider picks the lowest free
   address of the class, and records it in the machine's `status.devices`.
   That record, across every machine the host serves, is what says who holds
   a device; a device another machine has reserved, or whose group node a
   guest uid owns, is not free.
2. **Grant.** Before every start of the VMM it starts root's
   `banlieue-vfio@<guest uid>.service`, which reads the reserved address,
   checks it again against the host config and the host as it is now, and
   makes `/dev/vfio/<group>` the guest uid's (`0600`). The node's owner is
   the host-side lock: root never gives a group another uid holds.
3. **Attach.** The VMM is created with the device by its sysfs path. Its
   unit may open VFIO devices and lock memory, but a group node opens only
   for its owner, so a guest without a device can open none.
4. **Release.** Deleting the machine stops the VMM, then the grant, whose
   stop returns the group node to root; the finalizer stays until it has.
   A machine waiting for the class is woken.

Powering a machine off keeps its reservation and its grant: no other
machine can take the device meanwhile. A provider restart changes nothing.
After a host reboot the group nodes are root's again until each machine's
next start re-grants it.

The `DevicesAssigned` condition says where a machine is:

| Reason | Meaning |
| --- | --- |
| `DeviceGranted` (`True`) | The guest holds its device's group |
| `GrantPending` | Reserved; root's grant has not finished |
| `NoFreeDevice` | Every device of the class is reserved; the machine waits and starts when one is released |
| `NamespaceDeviceLimit` | Its namespace already holds the class's `maxPerNamespace`; it waits |
| `DeviceClassNotAllowed` | Its namespace may not use the class (`namespaceSelector`) |
| `UnknownDeviceClass` | The host declares no such class |
| `DeviceNotUsable` | The device fails a host check now (the message says which); it waits, keeping its reservation |
| `GrantFailed` | Root's grant or release did not take; retried. `journalctl -u banlieue-vfio@<uid>` says why |

On the host:

```sh
ls -l /dev/vfio/                              # a held group is <guest uid> 0600
systemctl list-units 'banlieue-vfio@*'        # one active grant per guest holding a device
journalctl -u banlieue-vfio@2000003           # what root granted or refused
```

A host publishes a device as free only when no machine has reserved it, so a
powered-off machine's GPU is never offered to another VM. If the provider
logs that an orphaned grant cannot be released (a guest uid still owns a
group node that no machine records and no declared device matches), release
it as root with the command the log names:

```sh
sudo banlieue host cloud-hypervisor vfio-release --uid 2000003
```

## Moving guests between hosts

A running guest can move to another host of its zone with its disk, its MAC, its addresses and
its identity, paused only for the handover ([ADR-0127](https://github.com/firestoned/banlieue/blob/main/docs/adr/0127-move-a-cloud-hypervisor-vm-between-hosts-in-a-zone.md)).
A `VirtualMachineMove` asks for one; faubourg creates them when it drains a host
(`examples/35-virtualmachinemove.yaml`).

> **Status:** Stage 1, guests without a vTPM. The host side is built and unit tested; the
> two-host live tier is still open, and Stage 1 is not released before it. Guests with a vTPM move from Stage 2.

```mermaid
sequenceDiagram
    participant C as banlieue-controller
    participant S as Source host provider
    participant D as Destination host provider
    C->>S: spec.moveOut
    C->>D: destination machine with spec.moveIn
    S-->>C: certificate (status.moveOut)
    D-->>C: certificate and endpoint (status.moveIn, Listening)
    C->>S: peer (the destination's)
    C->>D: peer (the source's)
    S->>S: pause, flush, reflink clone, resume
    S->>D: precopy over TLS 1.3, X25519MLKEM768, both sides pinned
    S-->>C: Precopied
    C->>S: cutover
    S->>D: pause, delta, then the VMM's migration stream
    S-->>C: Sent (its VMM stopped)
    D-->>C: Received (the guest paused)
    C->>D: commit
    D->>D: resume
```

### What a host needs

Both hosts must:

- carry the same `banlieue.io/zone` label on their `Provider`s, and run the same VMM version on
  the same CPU model (the controller checks both);
- keep guest storage on a filesystem with reflinks
  ([Put guest storage on a filesystem with reflinks](#put-guest-storage-on-a-filesystem-with-reflinks)).
  A host with any storage class that cannot reflink does not advertise `move`: the precopy clone
  is taken with the guest paused, and a full copy would hold it there;
- list `move` in the `Provider`'s `spec.capabilities.features`;
- have a `[move]` section, written by the installer:

```sh
sudo banlieue host cloud-hypervisor install --move-listen 192.0.2.12:7443
```

```toml
[move]
listen = "192.0.2.12:7443"   # an address on the zone network, port 1024 or above
idle_timeout_secs = 120      # each wait for the peer; the paused cutover is bounded at 30 min
```

A re-run keeps the section, and a `--move-listen` that contradicts it is refused. The host
publishes this address on its `Provider` (`raw.moveEndpoint`), and a source connects there and
nowhere else ([ADR-0180](https://github.com/firestoned/banlieue/blob/main/docs/adr/0180-a-moves-endpoint-comes-from-the-destination-hosts-own-provider-status.md)). Open that TCP
port between the hosts of the zone, and only between them. The provider listens on it only
while a move expects a link and closes it once none does.

### What you see

`kubectl get virtualmachinemoves -n <namespace>` shows the move's phase: `Preparing`, `Copying`,
`HandingOver`, `Succeeded`, or `Failed` with the reason in its `Admitted` condition. Each
machine's `status.moveOut` or `status.moveIn` shows its host's side:

| Source (`moveOut.phase`) | Destination (`moveIn.phase`) |
| --- | --- |
| `Preparing`: key made, certificate published | `Preparing`: directories, an empty disk and an empty VMM |
| `Copying`: the precopy streams | `Listening`: certificate and endpoint published |
| `Precopied`: waiting for the cutover | `Received`: the guest is here, paused |
| `Sent`: the guest left, its VMM stopped | `Running`: committed and resumed |
| `Resumed` or `Failed`: the guest runs here | `Failed`: the controller aborts |

Before `commit`, every failure leaves the guest running on the source. A provider restarted in
the middle of a move fails it, and the controller aborts it: start a new move.

## Gotchas

Found in the roadmap 09 phase 0 investigation, and handled by banlieue's provider so
that a `VirtualMachine` never trips them. They matter when you run the VMM by
hand.

| Gotcha | What happens | Do |
| --- | --- | --- |
| Disk image type left to auto-detect | v53 warns that auto-detection is deprecated and **disables sector-0 writes**, which breaks anything that rewrites the partition table | Always `image_type=raw` |
| `nested` left at its default | Nested virtualization is **on** by default | Always `nested=off` |
| Kairos disk not grown | The first boot fails to add its state partition and stays in recovery, with no user-data applied | Grow the disk before first boot |
| Relative swtpm paths | Daemonized swtpm changes directory to `/`; the VMM then dies with `CmdInit returned error code : 0x9` | Absolute paths only |
| Reading `serial.log` for boot history | The VMM truncates it on every guest reboot | Treat it as the current boot only |
| A vsock socket under `--landlock` | The guest's own reboot recreates the vsock device, which cannot unlink its socket where the VMM may only create one: the VMM exits with `Address in use (os error 98)` | Put the socket in a directory of its own and allow the VMM to write to it (`--landlock-rules path=<dir>,access=w`) |
| Addressing guest disks as `/dev/vdX` | Names shift once a disk is unplugged | Use filesystem labels |
| Looking for guests in `virsh` | Cloud Hypervisor guests are processes, not libvirt domains | `pgrep -a cloud-hypervisor`, or `status` |

One gotcha the provider cannot handle for you, because it lives in your
user-data: a **`Deferred` Kairos install whose `#cloud-config` has no
`users:` entry never starts**. The installer ISO boots, auto-logs in as root
on the serial console, and waits; `GuestReady` never comes, and a pool stays
at zero warm members until `provisioningTimeoutSeconds`. Observed with Kairos
Hadron v0.4.0 in the roadmap 17 phase G runs (2026-09-28): four of four
members idle without a `users:` entry, fifteen of seventeen installed with
one. Give the install at least one user, as the host-side smoke test above
does; a login is also the only way to read the installer's journal when an
install does stall.

---

## Image-based hosts (Kairos)

!!! warning "Not yet exercised by banlieue's tests"
    `make ch-host-install-test` runs on Debian 13. This recipe follows from
    Kairos's documented layout and from what `install` writes; try it on one
    host, reboot it, and run `banlieue host cloud-hypervisor selftest` before relying on it.

Nothing in `banlieue host cloud-hypervisor install` is Debian-specific, but an image-based OS
changes **what survives a reboot**. On Kairos, `/etc`, `/var` and `/srv` are
ephemeral; `/opt`, `/usr/local`, `/etc/systemd` and a fixed list of other
paths are bind-mounted from the persistent partition
([Kairos: immutable](https://kairos.io/docs/architecture/immutable/)).
`install` writes into both kinds:

| Path | On Kairos | Consequence if left ephemeral |
| --- | --- | --- |
| `/opt/banlieue/` (VMM, firmware), `/usr/local/bin/` (links, provider binary) | persistent | none |
| `/etc/systemd/system/` (units, `banlieue-guests.slice`) | persistent | none |
| `/etc/systemd/system.control/` (limits from `systemctl set-property`) | persistent | none |
| `/var/lib/banlieue/` (EK CA, vTPM state, provider state) | **ephemeral** | a new EK CA every boot: every guest's EK certificate stops verifying |
| `/etc/banlieue/` (host config, kubeconfig, credentials) | **ephemeral** | the provider loses its cluster credential at every boot |
| the default storage class (`/srv/banlieue/ch`, if `/srv` is roomiest) | **ephemeral** | every guest disk is lost at reboot |
| `/etc/userdb/`, `/etc/polkit-1/rules.d/`, `/etc/tmpfiles.d/`, the `banlieue` user | ephemeral | recreated by re-running `install`, which is idempotent |

So, on Kairos:

1. **Build the packages and the `banlieue` user into the image.** The user
   must have the same uid on every boot, or the persistent state it owns
   stops being its own. In the image's Dockerfile (Debian-based Kairos):

    ```dockerfile
    RUN apt-get update && apt-get install -y --no-install-recommends \
          systemd libnss-systemd dbus polkitd swtpm swtpm-tools ca-certificates \
     && useradd --system --home-dir /var/lib/banlieue --no-create-home \
          --shell /usr/sbin/nologin --user-group banlieue
    ```

    `install` keeps an existing `banlieue` user. It does not add it to
    `kvm`: the provider only checks that `/dev/kvm` exists.

2. **Make banlieue's state persistent**, with a file under `/oem`
   ([Kairos: persistent paths](https://kairos.io/docs/examples/extra_persistent_paths_after_install/)),
   then reboot once:

    ```yaml
    # /oem/91_banlieue_paths.yaml
    stages:
      rootfs:
        - name: "banlieue persistent paths"
          environment_file: /run/cos/cos-layout.env
          environment:
            CUSTOM_BIND_MOUNTS: "/var/lib/banlieue /etc/banlieue"
    ```

3. **Put storage classes on a persistent path**, never the default:
   `--storage-class default=/usr/local/banlieue/ch`.

4. **Re-run `install` at every boot**, so the ephemeral pieces come back.
   A second `install` changes nothing that is already right: the EK CA, the
   host config and the guest records are kept.

    ```yaml
    # /oem/92_banlieue_host.yaml
    stages:
      network:
        - name: "banlieue host cloud-hypervisor install"
          commands:
            - >-
              /usr/local/bin/banlieue host cloud-hypervisor install
              --provider-name bar
              --network-class default=br0
              --storage-class default=/usr/local/banlieue/ch
    ```

    Add the release flags here too (`--vmm-url` and the rest) for an
    air-gapped host, or the `--vmm-version` you chose: a boot-time install
    without them puts the host back on the pinned release.

The first time, run the same command by hand and copy the provider's
kubeconfig into `/etc/banlieue/credentials` (see
[Connect it to a cluster](#connect-it-to-a-cluster)); from then on the boot
stage keeps the host as it is.

---

## Choosing the VMM version and where it comes from

`install` places three files banlieue does not build: `cloud-hypervisor-static`
and `ch-remote-static` from a
[cloud-hypervisor release](https://github.com/cloud-hypervisor/cloud-hypervisor/releases),
and `CLOUDHV.fd` from an
[edk2 release](https://github.com/cloud-hypervisor/edk2/releases).
By default they are the release pinned in banlieue, downloaded
from github.com and checked against the sha256 compiled into the binary.

**A newer release.** Name it, and `install` takes GitHub's published sha256
for each file:

```sh
sudo banlieue host cloud-hypervisor install --only vmm --vmm-version v54.0
```

A release older than the pinned one is refused before anything is
downloaded: the provider would refuse to drive it (`VmmVersionUnsupported`).
A newer one is accepted, but banlieue's client is checked against
the pinned release's API, so try a new major version on one host first.

**An air-gapped host.** Name a mirror for each file, for example an
Artifactory remote repository proxying GitHub. The URL is used exactly as
written:

```sh
MIRROR=https://internal.example.com/artifactory/vcs-github
sudo banlieue host cloud-hypervisor install \
    --vmm-url       "$MIRROR/cloud-hypervisor/cloud-hypervisor/v53.0/cloud-hypervisor-static" \
    --ch-remote-url "$MIRROR/cloud-hypervisor/cloud-hypervisor/v53.0/ch-remote-static" \
    --firmware-url  "$MIRROR/cloud-hypervisor/edk2/ch-97eeb7b09/CLOUDHV.fd" \
    --network-class default=br0
```

For the pinned release the compiled sha256 still applies, so the mirror
only decides where the bytes come from. For any other release, a host that
cannot reach `api.github.com` needs the digests too:

```sh
sudo banlieue host cloud-hypervisor install --only vmm --vmm-version v54.0 \
    --vmm-url "$MIRROR/…/cloud-hypervisor-static" --vmm-sha256 <64 hex digits> \
    --ch-remote-url "$MIRROR/…/ch-remote-static" --ch-remote-sha256 <64 hex digits>
```

Take the digests from the release page on a machine that can reach GitHub
(each asset lists its `sha256:`), not from the mirror. Every flag has a
`BANLIEUE_HOST_*` variable (`BANLIEUE_HOST_VMM_URL`,
`BANLIEUE_HOST_VMM_SHA256`, …), and the `--remote` script reads
`VMM_VERSION`, `VMM_URL`, `VMM_SHA256` and the rest from its env file.

**How it lands.** Every file is downloaded and verified before any is
installed. On any mismatch nothing is installed and the links stay where
they were. Each release gets its own `/opt/banlieue/cloud-hypervisor/<version>/`
(and firmware `/opt/banlieue/firmware/<tag>/`); only the `cloud-hypervisor`
and `ch-remote` links move, and old releases stay until you remove them, so
rolling back is `install --only vmm --vmm-version <old>`. A running guest
keeps the VMM process it started with. The host config's `[vmm]` section
is updated to name the new release, and the rest of the file is kept;
restart `banlieue-provider-cloud-hypervisor.service` so the provider reads
it. Run `selftest` with the same `--vmm-version`/`--firmware-tag` flags, so
it checks the firmware you installed.

Upgrading the provider itself is re-running `install` with
`--provider-binary <new build>`: it replaces `/usr/local/bin/banlieue`
**and** the unit files, and restarts the provider when either changed.
Guests keep running (`make ch-restart-e2e`). The settings the host config
records come from it (see [Step 2](#step-2-settings)), so only the guests'
slice flags need repeating. To change nothing but the provider, run the one
stage, with `--dry-run` first:

```sh
sudo banlieue host cloud-hypervisor install --only provider \
  --provider-binary ./banlieue --guest-memory-max 20G --dry-run
```

A full `install` also re-runs the VMM stage, which links the VMM release
it is given (the pinned one by default) and names it in `[vmm]`: on a host
running a VMM build of its own, pass `--vmm-version` for that build, or use
`--only provider`. Replacing the binary by hand and restarting the unit
keeps the old unit file, and with it the old sandbox.

---

## Troubleshooting

| Symptom | Cause |
| --- | --- |
| `kubectl get providers.banlieue.io` shows `HEARTBEAT` `Stale` for this host | The provider stopped renewing its Lease: it is down, or cannot reach the API server. `systemctl status banlieue-provider-cloud-hypervisor` and its journal say which; a crash loop of `Network is unreachable` means the `server:` in `/etc/banlieue/credentials/kubeconfig` no longer answers. No new VM is scheduled onto the host until it renews. |
| `running inside a VM (kvm)` in `preflight` | The host is a VM. Supported only for labs, with `--allow-virtualized-host`. |
| `/dev/kvm missing` | VT-x/AMD-V disabled in firmware, or the `kvm_intel`/`kvm_amd` module is not loaded. |
| The provider does not start: `Assertion failed ... AssertPathExists=/dev/net/tun`, or `selftest` says `/dev/net/tun is missing` | The tun node did not exist when the provider started, so its `DeviceAllow=` would have allowed nothing. Run `systemd-tmpfiles --create /etc/tmpfiles.d/banlieue-cloud-hypervisor.conf` (or re-run `install`), then start the provider. |
| `selftest`: `banlieue is in the kvm group` | Left over from an install before 2026-11-16, or added by hand. Re-run `install`, which removes it; the provider needs no access to `/dev/kvm`. |
| `network class default -> br0: not a bridge on this host` | The bridge does not exist yet, or has a different name. See [Step 1](#step-1-a-bridge-for-guests). |
| `no network class, and no virbr0 bridge` | No bridge was named and libvirt's isn't present. Create one and pass `--network-class`. |
| `account ... uses uid ..., inside the guest range` or `... overlaps guest uids` | Move `--guest-uid-base` to a free range, clear of `/etc/subuid` and `/etc/subgid` (rootless containers). |
| `account ... uses uid ..., inside the vTPM range` or `the vTPM range ... overlaps the guest range` | Give `--tpm-uid-base` a free range of `--guest-uid-count` uids, clear of the guests, `/etc/subuid` and `/etc/subgid`. |
| `vTPM: the host config has no guests.tpm_uid_base` | The provider is newer than the host's install: re-run `banlieue host cloud-hypervisor install` (0.7.8 or later adds the key to a kept host config). |
| `--attestation...: OpenBao signs for this host ([attestation.openbao] ...)` | The host has no CA, so CA flags do not apply: drop the flag, or edit the `[attestation]` section to change the signer. |
| `...: sha256 ..., expected ...; nothing was installed` | The download (or the file in `--artifacts-dir`) is not the file its digest names: a wrong mirror URL, or a wrong `--*-sha256`. Nothing was installed. |
| `... is not on PATH: install it with this host's package manager` in `preflight` | banlieue installs no packages. Install `systemd`, `swtpm` and `swtpm-tools` (see [Requirements](#requirements)). |
| `invalid --vmm-version: ... is older than v53.0` | The provider cannot drive that release. Pick the pinned one or newer. |
| `invalid --vmm-sha256: ... GitHub's digest for it could not be read` | A non-pinned release on a host that cannot reach `api.github.com`. Pass `--vmm-sha256` (and `--ch-remote-sha256`, `--firmware-sha256` as needed). |
| `invalid --vmm-sha256: ... is the pinned release; its sha256 is compiled in` | Digest flags are only for other releases. Drop the flag. |
| `swtpm_setup as banlieue: ...` in `selftest` | The EK CA directory has the wrong owner, often after copying `/var/lib/banlieue` by hand. Re-run `install --only tpm`. |
| `sudo: a terminal is required to read the password` with `--remote` | The workstation side ran without a terminal (piped, or from CI). Run it in an interactive terminal. |
| Provider unit `inactive` | Expected until the provider binary and `/etc/banlieue/kubeconfig` exist. |
| A guest is not under `banlieue.slice` in `systemd-cgls` | It started before `install` added the slice. It moves when its unit next starts (the machine is recreated or the host reboots); see [Hosts installed before the guests slice](#hosts-installed-before-the-guests-slice). |
| A guest died, and `journalctl -u banlieue-ch@<uid>` says the OOM killer ended it, though it was within its own memory | A slice's `MemoryMax` (`--guest-memory-max` on `banlieue-guests.slice`, or one set on `banlieue.slice`) is below what the running VMs use together. Raise it, or run fewer guests here; see [Set a budget](#set-a-budget). |
| Guests are slow while the host is not busy | A `CPUQuota` set on `banlieue.slice` caps them even when the host is idle (`systemctl show banlieue.slice -p CPUQuotaPerSecUSec`); use `CPUWeight` instead. Or `--guest-cpus` confines them to too few CPUs (`systemctl show banlieue-guests.slice -p AllowedCPUs`). |
| `overhead` prints `no VMs found` with guests running | The host is on cgroup v1 (`stat -fc %T /sys/fs/cgroup` is not `cgroup2fs`), or the guests are not systemd units banlieue knows (`banlieue-ch@`, `k0s-vm-`, libvirt `machine-qemu`). |
| `overhead` shows no `banlieue.slice total` line | No VM has started in the slice yet. |
| A VM stays `Scheduled=False`, `NoFailureDomainMatched`, with `insufficient capacity: memory … > … MiB` (or `vCPUs … > … CPUs x …`) | Every host it may use is full for its class. Raise the budget (`--guest-memory-max`, or `spec.scheduling.cpuOvercommitRatio` for CPU), add a host, or use a smaller class. Read what a host offers with `kubectl get providers.banlieue.io <name> -o jsonpath='{.status.failureDomains[0].attributes.capacity}'`. |
| A new VM stays `Scheduled=False` with `insufficient capacity: memory available … MiB < … MiB (measured, less in-flight VMs)` or `storage class '…': … GiB > … GiB` | The host has the budget, but not the free memory or disk right now: something outside banlieue uses memory, or the filesystem is filling. Free memory or disk on the host, lower `spec.scheduling.storageReservePercent`, or add a host. VMs already placed are never moved for this. |
