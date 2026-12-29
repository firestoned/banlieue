#!/usr/bin/env bash
# Copyright (c) 2026 Erick Bourgeois, banlieue
# SPDX-License-Identifier: Apache-2.0
#
# Tests for scripts/bootstrap-k0s-cluster.sh: the pure parts of the Cloud
# Hypervisor node support and of the `join` step (ADR-0099), workers and
# controllers, cloud image checksums and the image pool's default
# directory. The script is
# sourced, not run, so nothing here touches libvirt, systemd, sudo or SSH.
#
# Usage: scripts/bootstrap-k0s-cluster-test.sh

# Variables set here are read by the sourced script's functions, which the
# linter cannot follow through a computed path; the expect_* helpers are
# deliberate A && B || C one-liners; stubs that replace the script's
# functions are called by those functions. Kept before the first command,
# so these apply to the whole file.
# shellcheck disable=SC2034,SC2015,SC2016,SC1091,SC2329
set -euo pipefail

SCRIPT="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)/bootstrap-k0s-cluster.sh"
TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT

# Keep sourcing side-effect free: no virsh lookup, no osinfo probe, scratch dirs.
export WORKDIR="$TMP/work" POOL_DIR="$TMP/pool" OS_VARIANT=generic
export SSH_PUBKEY="$TMP/id.pub"
echo "ssh-ed25519 AAAATEST test@bar.foo.io" >"$SSH_PUBKEY"

# shellcheck source=bootstrap-k0s-cluster.sh
source "$SCRIPT"
set +e
SOURCED_DEFAULT_VMM="$DEFAULT_VMM"
SOURCED_NESTED_VIRT="$NESTED_VIRT"
SOURCED_CH_OOM_SCORE_ADJUST="${CH_OOM_SCORE_ADJUST:-unset}"

failures=0
ok()   { echo "ok   $1"; }
fail() { echo "FAIL $1${2:+: $2}"; failures=$((failures + 1)); }

# expect_eq <case> <actual> <expected>
expect_eq() { [[ "$2" == "$3" ]] && ok "$1" || fail "$1" "got '$2', want '$3'"; }
# expect_has <case> <haystack> <needle>
expect_has() { [[ "$2" == *"$3"* ]] && ok "$1" || fail "$1" "missing '$3'"; }
# expect_lacks <case> <haystack> <needle>
expect_lacks() { [[ "$2" != *"$3"* ]] && ok "$1" || fail "$1" "unexpected '$3'"; }
# expect_refused <case> <command...>: the command must exit non-zero.
expect_refused() {
  local name="$1"; shift
  if ( "$@" ) >/dev/null 2>&1; then fail "$name" "was accepted"; else ok "$name"; fi
}
# expect_accepted <case> <command...>
expect_accepted() {
  local name="$1"; shift
  if ( "$@" ) >/dev/null 2>&1; then ok "$name"; else fail "$name" "was refused"; fi
}

# --- per-node VMM ------------------------------------------------------------
expect_eq "the default VMM is cloud-hypervisor" "$SOURCED_DEFAULT_VMM" "cloud-hypervisor"
VM_COUNT=4 NODE_VMMS="" DEFAULT_VMM=cloud-hypervisor
expect_eq "an empty list takes the default VMM" "$(node_vmm 3)" "cloud-hypervisor"
DEFAULT_VMM=libvirt
expect_eq "DEFAULT_VMM=libvirt keeps the old default" "$(node_vmm 3)" "libvirt"
NODE_VMMS="libvirt libvirt libvirt cloud-hypervisor"
expect_eq "VMM read per node" "$(node_vmm 3)" "cloud-hypervisor"
expect_eq "VMM of an earlier node" "$(node_vmm 0)" "libvirt"
expect_accepted "a node uses cloud-hypervisor" any_node_vmm cloud-hypervisor
NODE_VMMS="libvirt"
expect_eq "missing entries take DEFAULT_VMM" "$(node_vmm 3)" "libvirt"
expect_refused "no node uses cloud-hypervisor" any_node_vmm cloud-hypervisor
DEFAULT_VMM=cloud-hypervisor
expect_eq "missing entries take DEFAULT_VMM (cloud-hypervisor)" "$(node_vmm 3)" "cloud-hypervisor"
NODE_VMMS="libvirt qemu"
expect_refused "unknown VMM refused" validate_node_vmms
NODE_VMMS="" DEFAULT_VMM=qemu
expect_refused "unknown DEFAULT_VMM refused" validate_node_vmms
DEFAULT_VMM=cloud-hypervisor
NODE_VMMS="libvirt libvirt libvirt libvirt cloud-hypervisor"
expect_refused "more VMMs than nodes refused" validate_node_vmms
NODE_VMMS="libvirt libvirt libvirt cloud-hypervisor"
expect_accepted "valid VMM list accepted" validate_node_vmms

# --- a node's VMM must match what already exists on the host -----------------
# A cluster built when libvirt was the default must not be doubled by `vms`
# (a CH node beside the libvirt domain, same MAC) or half-removed by `destroy`.
# Stubs: DOMAINS and CH_UNITS name what exists on the "host".
fake_vmm_host() {
  libvirt_domain_defined() { [[ " $DOMAINS " == *" $1 "* ]]; }
  ch_node_defined() { [[ " $CH_UNITS " == *" $1 "* ]]; }
}
# on_host <domains> <ch-units>: run check_vmm_matches_host against that host.
on_host() { DOMAINS="$1" CH_UNITS="$2"; fake_vmm_host; check_vmm_matches_host; }
VM_COUNT=3 VM_PREFIX=core NODE_VMMS="" DEFAULT_VMM=cloud-hypervisor RETIRED_NODES=""
expect_refused "a libvirt domain under a CH default is refused" on_host "core-01 core-02 core-03" ""
expect_has "the refusal names the way out" "$( on_host core-01 "" 2>&1 )" "DEFAULT_VMM=libvirt"
expect_accepted "CH nodes that are CH units pass" on_host "" "core-01 core-02"
expect_accepted "nothing built yet passes" on_host "" ""
NODE_VMMS="libvirt libvirt libvirt"
expect_refused "a CH unit under a libvirt node is refused" on_host "" "core-02"
expect_accepted "libvirt nodes that are libvirt domains pass" on_host "core-01 core-02 core-03" ""
NODE_VMMS="" RETIRED_NODES="core-01"
expect_accepted "a retired node is not checked" on_host "core-01" ""
RETIRED_NODES=""
out="$( DOMAINS='core-01' CH_UNITS=''; fake_vmm_host; destroy_ch_node() { echo "DESTROYED $1"; }; destroy_libvirt 2>&1 )"
expect_lacks "destroy refuses before touching a mismatched cluster" "$out" "DESTROYED"

# --- the CH bridge defaults to the libvirt network's bridge -----------------
out="$( CH_BRIDGE="" LIBVIRT_NETWORK=default
  virsh() { [[ "$*" == *"net-dumpxml default"* ]] && echo "<network><name>default</name><bridge name='virbr0' stp='on'/></network>"; }
  resolve_ch_bridge; echo "$CH_BRIDGE" )"
expect_eq "no bridge given: the libvirt network's bridge" "$out" "virbr0"
out="$( CH_BRIDGE=br0; virsh() { echo "<bridge name='virbr9'/>"; }; resolve_ch_bridge; echo "$CH_BRIDGE" )"
expect_eq "an explicit bridge is kept" "$out" "br0"
no_bridge() { CH_BRIDGE=""; LIBVIRT_NETWORK=default; virsh() { return 1; }; resolve_ch_bridge; }
expect_refused "no bridge and no network bridge is refused" no_bridge

# --- tap name and MAC ----------------------------------------------------------
expect_eq "tap name for a short node name" "$(ch_tap_name core-04)" "kv-core-04"
long="$(ch_tap_name a-very-long-node-name-01)"
[[ ${#long} -le 15 ]] && ok "long tap name fits IFNAMSIZ" || fail "long tap name fits IFNAMSIZ" "$long"
expect_eq "long tap name is stable" "$(ch_tap_name a-very-long-node-name-01)" "$long"
[[ "$(ch_tap_name a-very-long-node-name-01)" != "$(ch_tap_name a-very-long-node-name-02)" ]] \
  && ok "long tap names differ" || fail "long tap names differ"

VM_MACS="52:54:00:00:00:01 52:54:00:00:00:02 52:54:00:00:00:03 52:54:00:00:00:04"
expect_eq "MAC taken from VM_MACS" "$(ch_node_mac 3 core-04)" "52:54:00:00:00:04"
VM_MACS="" CLUSTER_NAME=core
derived="$(ch_node_mac 3 core-04)"
[[ "$derived" =~ ^52:54:00(:[0-9a-f]{2}){3}$ ]] && ok "derived MAC is well formed" || fail "derived MAC is well formed" "$derived"
expect_eq "derived MAC is stable" "$(ch_node_mac 3 core-04)" "$derived"
[[ "$(ch_node_mac 4 core-05)" != "$derived" ]] && ok "derived MACs differ per node" || fail "derived MACs differ per node"

# --- neighbour table -----------------------------------------------------------
neigh='192.0.2.20 lladdr 52:54:00:aa:bb:01 REACHABLE
192.0.2.21 lladdr 52:54:00:AA:BB:04 STALE
192.0.2.22 FAILED
192.0.2.23 lladdr 52:54:00:aa:bb:05 FAILED'
expect_eq "neighbour IP found by MAC, any case" "$(parse_neigh_ip 52:54:00:aa:bb:04 <<<"$neigh")" "192.0.2.21"
expect_eq "failed neighbour entry ignored" "$(parse_neigh_ip 52:54:00:aa:bb:05 <<<"$neigh")" ""
expect_eq "unknown MAC yields nothing" "$(parse_neigh_ip 52:54:00:aa:bb:99 <<<"$neigh")" ""
# A reinstalled node keeps its MAC, so the installer's old lease can linger as
# a STALE entry beside the live one: the live one wins, wherever it sits.
neigh='192.0.2.30 lladdr 52:54:00:aa:bb:06 STALE
192.0.2.31 lladdr 52:54:00:aa:bb:06 REACHABLE
192.0.2.32 lladdr 52:54:00:aa:bb:07 STALE
192.0.2.33 lladdr 52:54:00:aa:bb:07 DELAY'
expect_eq "live entry beats a stale one listed first" "$(parse_neigh_ip 52:54:00:aa:bb:06 <<<"$neigh")" "192.0.2.31"
expect_eq "DELAY counts as live" "$(parse_neigh_ip 52:54:00:aa:bb:07 <<<"$neigh")" "192.0.2.33"

# --- unit rendering ------------------------------------------------------------
CH_VM_USER=k0s-vm CH_BRIDGE=br0 CH_VM_DIR=/srv/k0s-ch CH_TPM=true VCPUS=8 MEM_MB=10240
CH_BINARY=/usr/local/bin/cloud-hypervisor CH_REMOTE=/usr/local/bin/ch-remote
CH_FIRMWARE=/opt/fw/CLOUDHV.fd SWTPM=/usr/bin/swtpm
VM_MACS="52:54:00:00:00:01 52:54:00:00:00:02 52:54:00:00:00:03 52:54:00:00:00:04"

vm_unit="$(render_ch_vm_unit core-04 3)"
expect_has "VMM runs as the VM user" "$vm_unit" "User=k0s-vm"
expect_has "VMM in the kvm group" "$vm_unit" "SupplementaryGroups=kvm"
expect_has "vCPUs from VCPUS" "$vm_unit" "--cpus boot=8"
expect_has "memory from MEM_MB" "$vm_unit" "--memory size=10240M"
expect_has "firmware from CH_FIRMWARE" "$vm_unit" "--firmware /opt/fw/CLOUDHV.fd"
expect_has "OS disk typed qcow2" "$vm_unit" "path=/srv/k0s-ch/core-04/disk.qcow2,image_type=qcow2"
expect_has "seed attached read-only raw" "$vm_unit" "path=/srv/k0s-ch/core-04/seed.iso,readonly=on,image_type=raw"
expect_has "installer disk is an unbraced env word" "$vm_unit" ' $K0S_VM_INSTALL_DISK '
expect_has "tap and fixed MAC" "$vm_unit" "--net tap=kv-core-04,mac=52:54:00:00:00:04"
expect_has "NIC pinned to PCI slot 2, so the guest names it ens2" "$vm_unit" "mac=52:54:00:00:00:04,pci_device_id=2 "
expect_has "vTPM socket" "$vm_unit" "--tpm socket=/run/k0s-vm-core-04/swtpm.sock"
expect_has "needs the swtpm unit" "$vm_unit" "Requires=k0s-vm-core-04-swtpm.service"
expect_has "bound to its tap unit" "$vm_unit" "BindsTo=k0s-vm-core-04-net.service"
expect_has "starts at boot" "$vm_unit" "WantedBy=multi-user.target"
expect_has "no new privileges" "$vm_unit" "NoNewPrivileges=yes"
expect_has "devices closed" "$vm_unit" "DevicePolicy=closed"
expect_has "kvm device allowed" "$vm_unit" "DeviceAllow=/dev/kvm rw"
expect_has "writes only its own dirs" "$vm_unit" "ReadWritePaths=/srv/k0s-ch/core-04 /run/k0s-vm-core-04"
expect_has "Landlock on" "$vm_unit" "--landlock"
expect_has "Landlock reads only its own tap in sysfs" "$vm_unit" "--landlock-rules path=/sys/class/net/kv-core-04,access=r"
expect_has "restarts are paced" "$vm_unit" "RestartSec=5s"
expect_has "runtime dir private" "$vm_unit" "RuntimeDirectoryMode=0700"
expect_has "sockets private" "$vm_unit" "UMask=0077"
expect_has "stop presses the power button" "$vm_unit" "power-button"
expect_has "stop waits for the guest" "$vm_unit" 'while kill -0 $MAINPID'
CH_TPM=false
vm_unit="$(render_ch_vm_unit core-04 3)"
expect_lacks "no vTPM when CH_TPM=false" "$vm_unit" "--tpm"
expect_lacks "no swtpm dependency when CH_TPM=false" "$vm_unit" "swtpm.service"
CH_TPM=true

net_unit="$(render_ch_net_unit core-04)"
expect_has "tap owned by the VM user" "$net_unit" "tuntap add dev kv-core-04 mode tap user k0s-vm group k0s-vm"
expect_has "tap enslaved to the bridge" "$net_unit" "link set kv-core-04 master br0 up"
expect_has "tap removed on stop" "$net_unit" "link del kv-core-04"
expect_has "waits for the bridge device" "$net_unit" "BindsTo=sys-subsystem-net-devices-br0.device"
expect_has "ordered after the network is online" "$net_unit" "After=network-online.target"

swtpm_unit="$(render_ch_swtpm_unit core-04)"
expect_has "swtpm runs as the VM user" "$swtpm_unit" "User=k0s-vm"
expect_has "swtpm state in the node dir" "$swtpm_unit" "--tpmstate dir=/srv/k0s-ch/core-04/tpm"
expect_has "swtpm stops with the VM" "$swtpm_unit" "PartOf=k0s-vm-core-04.service"
expect_has "swtpm runtime dir private" "$swtpm_unit" "RuntimeDirectoryMode=0700"
expect_has "swtpm socket private" "$swtpm_unit" "UMask=0077"

# --- every node VM is in banlieue-nodes.slice (ADR-0106) ----------------------
CH_TPM=true
vm_unit="$(render_ch_vm_unit core-04 3)"
swtpm_unit="$(render_ch_swtpm_unit core-04)"
net_unit="$(render_ch_net_unit core-04)"
expect_has "the VMM runs in the nodes' slice" "$vm_unit" "Slice=banlieue-nodes.slice"
expect_has "the vTPM runs in the nodes' slice" "$swtpm_unit" "Slice=banlieue-nodes.slice"
expect_lacks "the tap oneshot is not a VM" "$net_unit" "Slice="
expect_has "an older node moves in by drop-in" "$(render_ch_slice_dropin)" "Slice=banlieue-nodes.slice"
expect_has "the drop-in is a [Service] setting" "$(render_ch_slice_dropin)" "[Service]"
slice_unit="$(render_ch_slice_unit)"
expect_has "the slice unit is a slice" "$slice_unit" "[Slice]"
expect_eq "the slice is a child of banlieue.slice" "${CH_SLICE%%-*}" "banlieue"
for limit in CPUQuota= CPUWeight= MemoryMax= MemoryHigh=; do
  expect_lacks "the slice ships no $limit" "$(grep -v '^#' <<<"$slice_unit")" "$limit"
done

# --- node VMs are the last the OOM killer picks (ADR-0106, amended) ------------
expect_eq "the default OOM score adjustment" "$SOURCED_CH_OOM_SCORE_ADJUST" "-900"
CH_OOM_SCORE_ADJUST=-900
vm_unit="$(render_ch_vm_unit core-04 3)"
swtpm_unit="$(render_ch_swtpm_unit core-04)"
net_unit="$(render_ch_net_unit core-04)"
expect_has "the VMM is shielded from the OOM killer" "$vm_unit" "OOMScoreAdjust=-900"
expect_has "the vTPM is shielded from the OOM killer" "$swtpm_unit" "OOMScoreAdjust=-900"
expect_lacks "the tap oneshot has no OOM setting" "$net_unit" "OOMScoreAdjust="
CH_OOM_SCORE_ADJUST=-500
expect_has "the setting is the operator's" "$(render_ch_vm_unit core-04 3)" "OOMScoreAdjust=-500"
expect_has "an older node gets it by drop-in" "$(render_ch_oom_dropin)" "OOMScoreAdjust=-500"
expect_has "the OOM drop-in is a [Service] setting" "$(render_ch_oom_dropin)" "[Service]"
CH_FIRMWARE=/opt/fw/CLOUDHV.fd CH_BRIDGE=br0 LIBVIRT_URI=qemu:///system
for v in -1000 -900 0 1000; do
  CH_OOM_SCORE_ADJUST="$v"
  expect_accepted "OOM score adjustment $v accepted" validate_ch_node core-04
done
for v in -1001 1001 abc "" "-9 00" "--900" "+5"; do
  CH_OOM_SCORE_ADJUST="$v"
  expect_refused "OOM score adjustment '$v' refused" validate_ch_node core-04
done
CH_OOM_SCORE_ADJUST=-900

# --- the CH binary can pin the NIC's PCI slot ---------------------------------
printf '#!/bin/sh\necho "--net tap=<if_name>,pci_segment=<segment_id>,pci_device_id=<pci_slot>"\n' >"$TMP/ch-new"
printf '#!/bin/sh\necho "--net tap=<if_name>,pci_segment=<segment_id>"\n' >"$TMP/ch-old"
chmod +x "$TMP/ch-new" "$TMP/ch-old"
pins_with() { CH_BINARY="$1"; ch_pins_nic_slot; }
expect_accepted "a CH that takes pci_device_id is accepted" pins_with "$TMP/ch-new"
expect_refused "a CH without pci_device_id is refused" pins_with "$TMP/ch-old"

# --- Cloud Hypervisor settings guard -------------------------------------------
LIBVIRT_URI=qemu:///system
expect_accepted "complete CH settings accepted" validate_ch_node core-04
CH_FIRMWARE=""
expect_refused "no firmware refused" validate_ch_node core-04
CH_FIRMWARE=/opt/fw/CLOUDHV.fd
CH_BRIDGE=""
expect_refused "no bridge refused" validate_ch_node core-04
CH_BRIDGE=br0
LIBVIRT_URI=qemu+tls://bar.foo.io/system
expect_refused "remote libvirt URI refused for CH nodes" validate_ch_node core-04
LIBVIRT_URI=qemu:///system
expect_refused "unsafe node name refused" validate_ch_node 'core 04;rm'

# --- join targets ----------------------------------------------------------------
NODE_TABLE=("core-01|controller+worker|192.0.2.11" "core-02|controller+worker|192.0.2.12" "core-04|worker|192.0.2.14")
JOIN_NODES="core-04"
expect_eq "join picks the named worker" "$(join_targets)" "core-04|worker|192.0.2.14"
JOIN_NODES="core-01"
expect_eq "join picks a controller" "$(join_targets)" "core-01|controller+worker|192.0.2.11"
JOIN_NODES="core-04 core-01"
expect_eq "join keeps JOIN_NODES order" "$(join_targets | cut -d'|' -f1 | tr '\n' ' ')" "core-04 core-01 "
JOIN_NODES="core-09"
expect_refused "join refuses an unknown node" join_targets
JOIN_NODES=""
expect_refused "join needs JOIN_NODES" join_targets
JOIN_CONTROLLER=""
expect_eq "token from the first controller" "$(join_controller_ip)" "192.0.2.11"
JOIN_CONTROLLER=192.0.2.12
expect_eq "JOIN_CONTROLLER overrides" "$(join_controller_ip)" "192.0.2.12"

# --- controller join: flags cloned from the running controller ---------------
src="/usr/local/bin/k0s controller --config=/etc/k0s/k0s.yaml --data-dir=/var/lib/k0s --enable-worker=true --no-taints=true --disable-components=konnectivity-server"
NO_TAINTS=true
expect_eq "controller+worker keeps the source's flags" "$(controller_install_flags "$src" controller+worker)" \
  "--config=/etc/k0s/k0s.yaml --data-dir=/var/lib/k0s --disable-components=konnectivity-server --enable-worker --no-taints"
expect_eq "a plain controller runs no kubelet" "$(controller_install_flags "$src" controller)" \
  "--config=/etc/k0s/k0s.yaml --data-dir=/var/lib/k0s --disable-components=konnectivity-server"
NO_TAINTS=false
expect_eq "NO_TAINTS=false keeps the taint" "$(controller_install_flags "$src" controller+worker)" \
  "--config=/etc/k0s/k0s.yaml --data-dir=/var/lib/k0s --disable-components=konnectivity-server --enable-worker"
NO_TAINTS=true
expect_eq "the source's own token file is dropped, both spellings" \
  "$(controller_install_flags "/opt/k0s/k0s-v1-amd64 controller --token-file /etc/k0s/t --token-file=/etc/k0s/t -c /etc/k0s/k0s.yaml" controller)" \
  "-c /etc/k0s/k0s.yaml"
expect_eq "worker flags of another spelling are dropped" \
  "$(controller_install_flags "k0s controller --enable-worker --no-taints" controller+worker)" "--enable-worker --no-taints"
expect_refused "a --single controller cannot be joined" controller_install_flags "k0s controller --single" controller
expect_refused "a unit that is not a controller is refused" controller_install_flags "k0s worker --token-file=/x" controller
expect_refused "quoted flags are refused" controller_install_flags "k0s controller --labels='a=b c'" controller
# A converted worker's Node outlives its reset, and kubelet sets a Node's
# labels only when it registers it: the controller would come up unlabelled.
fake_cluster() {
  ssh_run() {
    case "$2" in
      *is-active*) return 1 ;;
      *"systemctl cat k0scontroller"*) echo "ExecStart=/usr/local/bin/k0s controller --config=/etc/k0s/k0s.yaml" ;;
      *"get node core-04"*) [[ -n "$NODE_EXISTS" ]] ;;
      *) return 1 ;;
    esac
  }
  stage_k0s_binary() { echo STAGED; exit 0; }
}
staged="$( NODE_EXISTS=1; fake_cluster; join_controller_node 192.0.2.11 core-04 controller+worker 192.0.2.14 /opt/k0s/k0s 2>/dev/null )"
expect_lacks "a controller is not joined over an existing Node" "$staged" "STAGED"
staged="$( NODE_EXISTS=""; fake_cluster; join_controller_node 192.0.2.11 core-04 controller+worker 192.0.2.14 /opt/k0s/k0s 2>/dev/null )"
expect_has "a controller with no Node yet goes ahead" "$staged" "STAGED"
expect_has "the clone skips token files" "$K0S_CONFIG_CLONE_EXCLUDES" "--exclude=*token-file"
expect_has "the clone skips the worker's generated containerd config" "$K0S_CONFIG_CLONE_EXCLUDES" "--exclude=containerd.toml"

# --- an interrupted CH install is cleared and redone ---------------------------
# Stubs: units exist; the installed marker exists only when INSTALLED is set.
# The run stops at the VM user (ensure_ch_vm_user), after the decision under
# test and before anything is built.
fake_ch_host() {
  sudo() { case "$*" in *"$CH_INSTALLED_MARKER"*) [[ -n "$INSTALLED" ]] ;; "test -f "*) return 0 ;; *) echo "SUDO $*" ;; esac; }
  destroy_ch_node() { echo "DESTROYED $1"; }
  ch_bridge_addr() { echo 192.0.2.1; }
  ensure_ch_vm_user() { echo "REBUILT"; exit 0; }
}
VM_PREFIX=core
out="$( INSTALLED=""; fake_ch_host; create_vm_ch 0 2>/dev/null )"
expect_has "a half-installed node is destroyed" "$out" "DESTROYED 0"
expect_has "and built again" "$out" "REBUILT"
out="$( INSTALLED=1; fake_ch_host; create_vm_ch 0 2>/dev/null )"
expect_lacks "an installed node is not destroyed" "$out" "DESTROYED"
expect_has "an installed node is started" "$out" "systemctl start"

# --- retired nodes keep their position but are skipped ----------------------
VM_COUNT=4 VM_PREFIX=core NODE_VMMS="" DEFAULT_VMM=libvirt NODE_ROLES="controller+worker controller+worker controller+worker controller+worker"
RETIRED_NODES="core-01"
expect_accepted "a retired node is retired" node_retired 0
expect_refused "other nodes are not" node_retired 1
created="$( ensure_pool() { :; }; create_vm() { vm_name "$1"; echo; }; create_vms_libvirt | tr '\n' ' ' )"
expect_eq "vms does not recreate a retired node" "$created" "core-02 core-03 core-04 "
table="$( wait_for_ip_libvirt() { echo "192.0.2.$((10 + ${1##*-}))"; }; wait_for_ssh() { :; }
  NODE_TABLE=(); populate_node_table; printf '%s ' "${NODE_TABLE[@]}" )"
expect_lacks "the node table skips a retired node" "$table" "core-01"
expect_has "the node table keeps the others" "$table" "core-02|controller+worker|192.0.2.12"
expect_eq "label sees no retired node" "$(node_name_roles | cut -d' ' -f1 | tr '\n' ' ')" "core-02 core-03 core-04 "
RETIRED_NODES=""

# --- seed: announce to the host ------------------------------------------------
SSH_USER=admin TAILSCALE_AUTHKEY="" LIBVIRT_IMAGE_KIND=kairos
make_cloud_init_kairos core-04 "$TMP/seed-k" 192.0.2.1
ud="$(cat "$TMP/seed-k/user-data")"
expect_has "kairos seed pings the host" "$ud" "ping -c 3 -W 1 192.0.2.1"
TAILSCALE_AUTHKEY=tskey-test
make_cloud_init_kairos core-04 "$TMP/seed-kt" 192.0.2.1
ud="$(cat "$TMP/seed-kt/user-data")"
[[ "$(grep -c '^  network:' <<<"$ud")" == 1 ]] && ok "one network stage with tailscale too" || fail "one network stage with tailscale too"
expect_has "tailscale still joins" "$ud" "tailscale up"
# The live installer boot runs the same seed; joining there leaves an
# offline device on the tailnet and pushes the node's name to <name>-1.
ts_stage="$(sed -n '/Install and join Tailscale/,/^write_files:/p' <<<"$ud")"
expect_has "tailscale skips the live installer" "$ts_stage" "[ ! -f /run/cos/live_mode ]"
expect_has "and the UKI installer" "$ts_stage" "[ ! -f /run/cos/uki_install_mode ]"
TAILSCALE_AUTHKEY=""
make_cloud_init_kairos core-01 "$TMP/seed-kl"
expect_lacks "libvirt seed has no announce" "$(cat "$TMP/seed-kl/user-data")" "ping -c 3"
make_cloud_init_cloud core-04 "$TMP/seed-c" 192.0.2.1
expect_has "cloud seed announces every boot" "$(cat "$TMP/seed-c/user-data")" "k0s-vm-announce.service"

# --- cloud image checksums: SHA-512 first, SHA-256 where that is all there is ---
# Debian publishes SHA512SUMS beside its cloud images; Ubuntu publishes only
# SHA256SUMS, in `<digest> *<file>` form. Stub: curl serves SUMS512 for
# .../SHA512SUMS and SUMS256 for .../SHA256SUMS; an empty one is a 404.
img_name=ubuntu-24.04-server-cloudimg-amd64.img
img_bytes='cloud image bytes'
img_sha512="$(printf '%s\n' "$img_bytes" | sha512sum | awk '{print $1}')"
img_sha256="$(printf '%s\n' "$img_bytes" | sha256sum | awk '{print $1}')"
bad_sha256="$(printf 'tampered\n' | sha256sum | awk '{print $1}')"
bad_sha512="$(printf 'tampered\n' | sha512sum | awk '{print $1}')"
mkdir -p "$TMP/img"
# check_image <SHA512SUMS body> <SHA256SUMS body>: write a fresh image (a
# mismatch deletes it), then verify it against whatever the stub serves.
check_image() {
  printf '%s\n' "$img_bytes" >"$TMP/img/$img_name"
  CLOUD_IMAGE="$TMP/img/$img_name" BASE_IMAGE_PATH="" IMAGE_VERIFY=auto
  CLOUD_IMAGE_URL="https://cloud-images.example.com/noble/current/$img_name"
  SUMS512="$1" SUMS256="$2"
  curl() {
    local url; for url; do :; done
    case "$url" in
      */SHA512SUMS) [[ -n "$SUMS512" ]] && printf '%b\n' "$SUMS512" || return 22 ;;
      */SHA256SUMS) [[ -n "$SUMS256" ]] && printf '%b\n' "$SUMS256" || return 22 ;;
      *) return 22 ;;
    esac
  }
  verify_cloud_image
}
# pinned <sha512 pin> <sha256 pin>: verify with pins and nothing published.
pinned() { CLOUD_IMAGE_SHA512="$1" CLOUD_IMAGE_SHA256="$2"; check_image "" ""; }
published() { CLOUD_IMAGE_SHA512="" CLOUD_IMAGE_SHA256=""; check_image "$1" "$2"; }
expect_accepted "a SHA-256 pin verifies a cloud image" pinned "" "$img_sha256"
expect_has "and says it checked sha256" "$( pinned "" "$img_sha256" 2>&1 )" "sha256 verified"
expect_refused "a wrong SHA-256 pin is refused" pinned "" "$bad_sha256"
expect_accepted "a SHA-512 pin still verifies" pinned "$img_sha512" ""
expect_accepted "the SHA-512 pin wins over a SHA-256 pin" pinned "$img_sha512" "$bad_sha256"
expect_refused "a wrong SHA-512 pin is not rescued by a SHA-256 pin" pinned "$bad_sha512" "$img_sha256"
expect_accepted "Debian's SHA512SUMS still verifies" published "$img_sha512  $img_name" ""
expect_accepted "Ubuntu's SHA256SUMS, binary marker and all, verifies" \
  published "" "$bad_sha256 *other.img\n$img_sha256 *$img_name"
expect_accepted "a text-mode SHA256SUMS line verifies too" published "" "$img_sha256  $img_name"
expect_accepted "SHA512SUMS is used when both are published" \
  published "$img_sha512  $img_name" "$bad_sha256 *$img_name"
expect_refused "a SHA512SUMS mismatch does not fall back to SHA256SUMS" \
  published "$bad_sha512  $img_name" "$img_sha256 *$img_name"
expect_accepted "a SHA512SUMS that does not list the image falls back to SHA256SUMS" \
  published "$img_sha512  other.img" "$img_sha256 *$img_name"
expect_refused "a SHA256SUMS line for another file does not match" \
  published "" "$img_sha256 *$img_name.manifest"
expect_refused "no checksum anywhere is refused" published "" ""
expect_has "the refusal names the SHA-256 pin" "$( published "" "" 2>&1 )" "CLOUD_IMAGE_SHA256"
expect_accepted "IMAGE_VERIFY=off still skips verification" \
  bash -c "$(declare -f log verify_cloud_image); IMAGE_VERIFY=off; verify_cloud_image"
# The env-file template names both cloud image pins, commented out: it is a
# vSphere file, and cloud images belong to the libvirt backend.
template="$(print_env_template)"
expect_has "the env template names the SHA-256 pin" "$template" "# CLOUD_IMAGE_SHA256="
expect_has "the env template names the SHA-512 pin" "$template" "# CLOUD_IMAGE_SHA512="
expect_eq "sourcing the template sets no cloud image pin" \
  "$(CLOUD_IMAGE_SHA256="" CLOUD_IMAGE_SHA512=""; eval "$template" 2>/dev/null
     echo "${CLOUD_IMAGE_SHA256}${CLOUD_IMAGE_SHA512}")" ""

# --- the image pool's default directory ----------------------------------------
# virsh's default pool decides it whenever it names one. A host with no
# libvirt pool and no libvirt node gets a directory outside libvirt's tree.
expect_eq "the libvirt-free pool directory" "$CH_ONLY_POOL_DIR" "/var/lib/k0s-bootstrap/images"
expect_eq "libvirt's stock image directory" "$LIBVIRT_STOCK_IMAGES_DIR" "/var/lib/libvirt/images"
# pool_default <backend> <default vmm> <node vmms> <pool path or "">
pool_default() {
  BACKEND="$1" DEFAULT_VMM="$2" NODE_VMMS="$3" POOL_PATH="$4"
  LIBVIRT_STOCK_IMAGES_DIR="$TMP/stock"
  virsh() { [[ -n "$POOL_PATH" ]] && echo "<pool><target><path>$POOL_PATH</path></target></pool>"; }
  _default_pool_dir
}
expect_eq "virsh's default pool decides, on a CH host" \
  "$(pool_default libvirt cloud-hypervisor "" /srv/pool)" "/srv/pool/k0s-bootstrap"
expect_eq "virsh's default pool decides, on a libvirt host" \
  "$(pool_default libvirt libvirt "" /srv/pool)" "/srv/pool/k0s-bootstrap"
expect_eq "no libvirt pool and only CH nodes: outside libvirt's tree" \
  "$(pool_default libvirt cloud-hypervisor "" "")" "$CH_ONLY_POOL_DIR"
expect_eq "no libvirt pool but DEFAULT_VMM=libvirt: the stock path, as before" \
  "$(pool_default libvirt libvirt "" "")" "$TMP/stock/k0s-bootstrap"
expect_eq "no libvirt pool but a libvirt node: the stock path, as before" \
  "$(pool_default libvirt cloud-hypervisor "cloud-hypervisor libvirt" "")" "$TMP/stock/k0s-bootstrap"
expect_eq "the vSphere backend: the stock path, as before" \
  "$(pool_default vsphere cloud-hypervisor "" "")" "$TMP/stock/k0s-bootstrap"
mkdir -p "$TMP/stock/k0s-bootstrap"
expect_eq "a stock-path pool already in use is kept" \
  "$(pool_default libvirt cloud-hypervisor "" "")" "$TMP/stock/k0s-bootstrap"

# ensure_pool_dir creates POOL_DIR; only the libvirt-free default may use sudo.
expect_accepted "a creatable POOL_DIR is created" \
  bash -c "$(declare -f log ensure_pool_dir); POOL_DIR='$TMP/new/pool'; ensure_pool_dir"
[[ -d "$TMP/new/pool" ]] && ok "and exists afterwards" || fail "and exists afterwards"
# no_mkdir <pool dir> <sudo exit status>: mkdir fails; sudo records its args.
no_mkdir() {
  POOL_DIR="$1" SUDO_STATUS="$2" CH_VM_DIR="/srv/k0s-ch"
  mkdir() { return 1; }
  sudo() { echo "SUDO $*"; return "$SUDO_STATUS"; }
  ensure_pool_dir
}
out="$( no_mkdir /srv/elsewhere/pool 0 2>&1 )"
expect_lacks "a POOL_DIR you chose is never created through sudo" "$out" "SUDO"
expect_has "its refusal names POOL_DIR" "$out" "POOL_DIR=/srv/elsewhere/pool"
expect_has "and CH_VM_DIR" "$out" "CH_VM_DIR"
expect_refused "an uncreatable POOL_DIR is refused" no_mkdir /srv/elsewhere/pool 0
out="$( no_mkdir "$CH_ONLY_POOL_DIR" 0 2>&1 )"
expect_has "the libvirt-free default is created through sudo, owned by this user" \
  "$out" "install -d -m 0755 -o $(id -un) -g $(id -gn) $CH_ONLY_POOL_DIR"
expect_accepted "and then accepted" no_mkdir "$CH_ONLY_POOL_DIR" 0
expect_refused "without sudo it is refused" no_mkdir "$CH_ONLY_POOL_DIR" 1
expect_has "naming POOL_DIR" "$( no_mkdir "$CH_ONLY_POOL_DIR" 1 2>&1 )" "POOL_DIR=$CH_ONLY_POOL_DIR"

# --- nested virtualization on CH nodes --------------------------------------------
# Which nodes get `nested=on` (so the guest has /dev/kvm for the pre-lay Job)
# and the banlieue.io/kvm=true label.
expect_eq "nested virtualization defaults to the imagebuild nodes" "$SOURCED_NESTED_VIRT" "imagebuild"
BACKEND=libvirt VM_COUNT=4 VM_PREFIX=kube DEFAULT_VMM=cloud-hypervisor NODE_VMMS="" RETIRED_NODES=""
NODE_ROLES="controller+worker controller+worker controller+worker worker" IMAGEBUILD_NODE=""
nested_list() { nested_virt_nodes | tr '\n' ' '; }
NESTED_VIRT=imagebuild
expect_eq "imagebuild: the pure worker" "$(nested_list)" "kube-04 "
IMAGEBUILD_NODE="kube-02"
expect_eq "imagebuild follows IMAGEBUILD_NODE" "$(nested_list)" "kube-02 "
IMAGEBUILD_NODE=""
NESTED_VIRT=all
expect_eq "all: every node" "$(nested_list)" "kube-01 kube-02 kube-03 kube-04 "
RETIRED_NODES="kube-01"
expect_eq "all skips a retired node" "$(nested_list)" "kube-02 kube-03 kube-04 "
RETIRED_NODES=""
NESTED_VIRT=none
expect_eq "none: no node" "$(nested_list)" ""
NESTED_VIRT="kube-01 kube-03"
expect_eq "a list names the nodes" "$(nested_list)" "kube-01 kube-03 "
expect_accepted "a list of known nodes is accepted" validate_nested_virt
NESTED_VIRT="kube-09"
expect_refused "an unknown node is refused" validate_nested_virt
NESTED_VIRT="kube-01" RETIRED_NODES="kube-01"
expect_refused "a retired node is refused" validate_nested_virt
RETIRED_NODES=""
# libvirt nodes: virt-install's CPU model is not ours to change, so a node
# named outright is refused and the selectors pass over it, saying so.
NODE_VMMS="cloud-hypervisor cloud-hypervisor libvirt libvirt"
NESTED_VIRT="kube-03"
expect_refused "a libvirt node named outright is refused" validate_nested_virt
expect_has "the refusal says why" "$( validate_nested_virt 2>&1 )" "Cloud Hypervisor"
NESTED_VIRT=all
expect_eq "all passes over libvirt nodes" "$(nested_list)" "kube-01 kube-02 "
expect_accepted "all on a mixed cluster is accepted" validate_nested_virt
expect_has "and names what it passed over" "$( validate_nested_virt 2>&1 )" "kube-03"
NESTED_VIRT=imagebuild
expect_eq "imagebuild on a libvirt pure worker: no node" "$(nested_list)" ""
expect_accepted "and is accepted" validate_nested_virt
NODE_VMMS=""
BACKEND=vsphere NESTED_VIRT=all
expect_eq "vSphere: no node" "$(nested_list)" ""
BACKEND=libvirt
# The script runs under errexit and pipefail: a selection whose last node is
# not chosen must still succeed.
NODE_ROLES="worker controller+worker" VM_COUNT=2 NODE_VMMS="cloud-hypervisor libvirt" NESTED_VIRT=all
expect_accepted "selection ending on a libvirt node succeeds under errexit" bash -c "set -euo pipefail; $(declare -f nested_virt_nodes nested_virt_candidates node_index node_retired vm_name node_vmm node_name_roles log); BACKEND=libvirt VM_COUNT=2 VM_PREFIX=kube RETIRED_NODES='' NODE_ROLES='worker controller+worker' NODE_VMMS='cloud-hypervisor libvirt' DEFAULT_VMM=cloud-hypervisor NESTED_VIRT=all; nested_virt_nodes >/dev/null"
expect_accepted "imagebuild nodes ending on a controller succeed under errexit" bash -c "set -euo pipefail; $(declare -f imagebuild_nodes node_retired vm_name node_name_roles); BACKEND=libvirt VM_COUNT=2 VM_PREFIX=kube RETIRED_NODES='' NODE_ROLES='worker controller+worker' IMAGEBUILD_NODE=''; x=\"\$(imagebuild_nodes | tr '\\n' ' ')\""
NODE_ROLES="controller+worker controller+worker controller+worker worker" VM_COUNT=4 NODE_VMMS=""

# The VMM unit carries the setting explicitly, both ways: CH before v54 exposes
# VMX/SVM unless told nested=off, v54 and later hides it unless told nested=on.
NESTED_VIRT="kube-04"
vm_unit="$(render_ch_vm_unit kube-04 3)"
expect_has "a nested node's --cpus says nested=on" "$vm_unit" "--cpus boot=8,nested=on \\"
vm_unit="$(render_ch_vm_unit kube-01 0)"
expect_has "any other node's says nested=off" "$vm_unit" "--cpus boot=8,nested=off \\"

# An existing node's unit is edited in place: only the --cpus token changes, so
# the node keeps the sizing it was built with.
old_unit=$'  --firmware /opt/fw/CLOUDHV.fd \\\n  --cpus boot=6 \\\n  --memory size=4096M \\'
expect_eq "nested=on added to a unit without it" "$(ch_unit_set_nested on <<<"$old_unit" | sed -n 2p)" "  --cpus boot=6,nested=on \\"
on_unit="$(ch_unit_set_nested on <<<"$old_unit")"
expect_eq "nested=on turned off" "$(ch_unit_set_nested off <<<"$on_unit" | sed -n 2p)" "  --cpus boot=6,nested=off \\"
expect_eq "setting the same value is a no-op" "$(ch_unit_set_nested on <<<"$on_unit")" "$on_unit"
expect_eq "the other lines are untouched" "$(ch_unit_set_nested on <<<"$old_unit" | sed -n 3p)" "  --memory size=4096M \\"

# ensure_ch_nested: writes only when the unit differs, never restarts, and
# warns about a hand-written drop-in whose ExecStart would win.
fake_unit_host() {
  sudo() {
    case "$1" in
      cat) printf '%s\n' "$UNIT_TEXT" ;;
      tee) echo "WROTE $2" >&2; cat >/dev/null ;;
      grep) [[ -n "$OVERRIDE" ]] && echo "$CH_UNIT_DIR/k0s-vm-kube-04.service.d/override.conf" ;;
      *) echo "SUDO $*" ;;
    esac
  }
}
CH_UNIT_DIR=/etc/systemd/system
out="$( UNIT_TEXT="$old_unit" OVERRIDE=""; fake_unit_host; ensure_ch_nested kube-04 2>&1 )"
expect_has "an old unit is rewritten" "$out" "WROTE /etc/systemd/system/k0s-vm-kube-04.service"
expect_has "and reloaded" "$out" "daemon-reload"
expect_lacks "but the node is not restarted" "$out" "SUDO systemctl restart"
expect_has "the log says when it applies" "$out" "next restart"
out="$( UNIT_TEXT="$(ch_unit_set_nested on <<<"$old_unit")" OVERRIDE=""; fake_unit_host; ensure_ch_nested kube-04 2>&1 )"
expect_lacks "a unit already right is left alone" "$out" "WROTE"
out="$( UNIT_TEXT="$(ch_unit_set_nested on <<<"$old_unit")" OVERRIDE=1; fake_unit_host; ensure_ch_nested kube-04 2>&1 )"
expect_has "a drop-in overriding ExecStart is named" "$out" "override.conf"

# The host must allow nested virtualization itself (kvm_intel/kvm_amd nested).
fake_module() { rm -rf "$TMP/mod"; mkdir -p "$TMP/mod/$1/parameters"; echo "$2" >"$TMP/mod/$1/parameters/nested"; }
SYS_MODULE_DIR="$TMP/mod"
fake_module kvm_intel Y
expect_accepted "kvm_intel nested=Y is accepted" check_host_nested_virt
fake_module kvm_intel N
expect_refused "kvm_intel nested=N is refused" check_host_nested_virt
expect_has "the refusal says how to turn it on" "$( check_host_nested_virt 2>&1 )" "options kvm_intel nested=1"
fake_module kvm_amd 1
expect_accepted "kvm_amd nested=1 is accepted" check_host_nested_virt
fake_module kvm_amd 0
expect_refused "kvm_amd nested=0 is refused" check_host_nested_virt
rm -rf "$TMP/mod"; mkdir -p "$TMP/mod"
expect_refused "no KVM module loaded is refused" check_host_nested_virt
NESTED_VIRT=none
expect_accepted "nothing to check when no node asks for it" check_host_nested_virt
SYS_MODULE_DIR=/sys/module

# The label step: banlieue.io/kvm=true on the nested nodes, removed from the
# other CH nodes, no taint, never touching a libvirt node.
fake_kube() { kubectl() { echo "KUBECTL $*"; }; wait_for_apiserver() { :; }; }
NESTED_VIRT="kube-01" NODE_VMMS="cloud-hypervisor cloud-hypervisor cloud-hypervisor libvirt"
out="$( fake_kube; label_nested_virt_nodes 2>&1 )"
expect_has "the nested node is labelled" "$out" "label node kube-01 banlieue.io/kvm=true --overwrite"
expect_has "another CH node loses the label" "$out" "label node kube-02 banlieue.io/kvm-"
expect_lacks "a libvirt node is not touched" "$out" "kube-04"
expect_lacks "no taint" "$out" "taint"
out="$( BACKEND=vsphere; fake_kube; label_nested_virt_nodes 2>&1 )"
expect_lacks "vSphere: no label written" "$out" "KUBECTL"
NODE_VMMS="" NESTED_VIRT=imagebuild

# --- usage -------------------------------------------------------------------------
expect_has "usage lists join" "$(main bogus 2>&1)" "join"
expect_has "usage says join takes controllers" "$(main bogus 2>&1)" "controllers"
expect_has "usage names the default VMM" "$(main bogus 2>&1)" "DEFAULT_VMM=cloud-hypervisor (default)"
expect_has "usage names nested virtualization" "$(main bogus 2>&1)" "NESTED_VIRT=imagebuild (default)"
expect_has "the env template names nested virtualization" "$(print_env_template)" "NESTED_VIRT="

if ((failures)); then
  echo "$failures failure(s)"
  exit 1
fi
echo "all passed"
