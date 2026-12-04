#!/usr/bin/env bash
# Copyright (c) 2026 Erick Bourgeois, banlieue
# SPDX-License-Identifier: Apache-2.0
#
# prelay-kairos-raw.sh: turn a Kairos raw image (AuroraBoot `disk.raw`) into a
# PRE-LAID raw image, so a clone boots straight into the installed system
# instead of a recovery boot, a reset and a reboot (ADR-0113).
#
# A raw image has only EFI, COS_OEM and COS_RECOVERY. Every clone's first
# boot runs recovery, whose reset lays out COS_STATE and COS_PERSISTENT, then
# reboots. That is over half of a sealed clone's time to GuestReady (roadmap
# 18 phase C: 57.8 s of 106 s). This script does that reset ONCE, at build
# time, and keeps the result:
#
#   1. copy the image (sparse) and grow it to the clones' disk size;
#   2. move the image's own cloud-configs off COS_OEM, keeping only
#      AuroraBoot's 01_reset.yaml, plus a throwaway admin user with a random
#      password that is never stored (with no admin user Kairos runs none of
#      the configured stages, so the reset never starts). The build-time boot
#      runs no operator stage and has no kcrypt section: first-boot sealing
#      must happen in each clone, with its own vTPM, never here;
#   3. lay out COS_STATE and COS_PERSISTENT on the host, exactly as
#      01_reset.yaml asks (names, sizes, filesystems), so the guest's yip
#      finds them and adds none. Adding them in the guest races
#      systemd-udevd, which can take a just-added partition away before
#      mkfs runs, leaving the build boot in recovery (kairos-io/kairos#6239,
#      mudler/yip#364: about half of QEMU boots of an affected image). The
#      reset formats both again; this step only takes the race away;
#   4. boot it once in QEMU with -no-reboot, no TPM and no network:
#      01_reset.yaml runs the reset in its `network` stage (after networkd's
#      120 s wait for a network that is not there), and QEMU exits at the
#      reboot that follows. Starting the reset from the `boot` stage instead
#      was tried and hangs;
#   5. give COS_PERSISTENT a fresh, empty filesystem (the build boot logged
#      into it, including a journal directory named after its machine-id);
#   6. put the image's own cloud-configs back on COS_OEM (01_reset.yaml
#      stays gone, so a clone never resets), and set GRUB's menu timeout to 0
#      in COS_OEM's grubenv (GRUB waits 10 s per boot otherwise);
#   7. check the result: COS_STATE and an empty, plaintext COS_PERSISTENT
#      exist, nothing is LUKS, no build boot failure.
#
# Every clone of the result boots once, seals COS_PERSISTENT to its OWN vTPM
# (kcrypt encrypt_on_boot from the restored config) and reports. The image
# itself is never sealed: never clone a sealed disk (ADR-0040).
#
# Usage (as root, on a host with KVM):
#   scripts/prelay-kairos-raw.sh <input.raw> <output.raw> [disk-size-GiB]
#
#   disk-size-GiB  the clones' OS disk size (default 20). COS_PERSISTENT
#                  fills it and does not grow on a larger disk; give the
#                  clones' class exactly this size (ADR-0113 Decision 4).
#
# With no arguments, the three come from PRELAY_INPUT, PRELAY_OUTPUT and
# PRELAY_DISK_SIZE_GIB: that is how banlieue-imagebuilder's pre-lay Job runs
# it (ADR-0113, Amendment 2026-11-01).
#
# Environment:
#   PRELAY_ARCH    the image's architecture, amd64 (default) or arm64
#                  (ADR-0175, amendment 2026-12-03: Graviton). arm64 boots in
#                  qemu-system-aarch64 (the virt machine, AAVMF firmware):
#                  under KVM on an arm64 host, else emulated (TCG), which
#                  needs no /dev/kvm and is several times slower
#   OVMF_CODE      UEFI firmware code (default: first of the usual paths for
#                  the architecture, OVMF or AAVMF)
#   OVMF_VARS      UEFI variable template (default: next to OVMF_CODE)
#   PRELAY_TIMEOUT seconds the build boot may take (default 900, or 3600
#                  when emulated)
#   PRELAY_VERIFY_CHECKSUM  <alg>:<hex> (sha256 or sha512) the input must
#                  match before anything is done to it (SEC-004)
#   PRELAY_RESULT_FILE  where to write the output's sha256:<hex> when done
#                  (the Job's /dev/termination-log)
#   PRELAY_EXTRA_CMDLINE  kernel arguments added to every boot of the image,
#                  as COS_OEM's grubenv `extra_cmdline`: for a test image,
#                  `console=ttyS0` puts the installed system's kernel and
#                  initramfs (where Kairos unlocks COS_PERSISTENT) on the
#                  serial console (roadmap 18). No newline, no backslash.
#
# Needs: qemu-system-x86_64 (amd64) or qemu-system-aarch64 (arm64), sgdisk,
# losetup, blkid, mke2fs, mount, truncate.
set -euo pipefail

readonly DEFAULT_DISK_SIZE_GIB=20
readonly DEFAULT_TIMEOUT_SECS=900
# An emulated boot (an arm64 image on an x86_64 build node) runs the same
# steps several times slower, including networkd's 120 s wait.
readonly DEFAULT_TIMEOUT_SECS_EMULATED=3600
readonly GRUBENV_BLOCK_BYTES=1024
readonly GRUBENV_HEADER="# GRUB Environment Block"
readonly RESET_CONFIG="01_reset.yaml"
readonly BUILD_CONFIG="00_banlieue_prelay.yaml"
readonly BUILD_USER="banlieue-prelay"
readonly BUILD_PASSWORD_BYTES=24
readonly ACTIVE_IMAGE="cOS/active.img"
# sgdisk's code for GPT's Linux filesystem type, the type yip's layout plugin
# gives the partitions it adds.
readonly LINUX_FS_PARTITION_TYPE=8300
# QEMU's seccomp sandbox: the guest is the image being built, run once with
# no network and no TPM; it has no business spawning, escalating or
# reconfiguring anything on the build node.
readonly QEMU_SANDBOX="on,obsolete=deny,elevateprivileges=deny,spawn=deny,resourcecontrol=deny"
readonly BUILD_VCPUS=2
# Multi-threaded TCG runs one host thread per vCPU, so an emulated boot gets
# more of them.
readonly BUILD_VCPUS_EMULATED=4
readonly BUILD_MEMORY_MIB=4096
# Not readonly: the tests point them at their own files.
OVMF_CODE_CANDIDATES=(
  /usr/share/OVMF/OVMF_CODE_4M.fd
  /usr/share/OVMF/OVMF_CODE.fd
  /usr/share/edk2/ovmf/OVMF_CODE.fd
  /usr/share/qemu/ovmf-x86_64-code.bin
)
# Debian's qemu-efi-aarch64 (both files padded to the virt machine's 64 MiB
# flash), then Fedora's edk2-aarch64.
AAVMF_CODE_CANDIDATES=(
  /usr/share/AAVMF/AAVMF_CODE.fd
  /usr/share/edk2/aarch64/QEMU_EFI-pflash.raw
)

die() { echo "prelay: $*" >&2; exit 1; }
say() { echo "prelay: $*" >&2; }

# grubenv_set <file> <key> <value>: set one variable in a GRUB environment
# block, keeping the others, padded with '#' to exactly 1024 bytes as GRUB's
# load_env requires. Pure file edit; no grub-editenv needed.
grubenv_set() {
  local file=$1 key=$2 value=$3 body
  body=$(
    if [[ -f $file ]]; then
      grep -v '^#' "$file" | tr -d '\0' | grep -v "^${key}=" | grep '=' || true
    fi
    printf '%s=%s\n' "$key" "$value"
  )
  # Command substitution strips trailing newlines; put the last one back,
  # or the '#' padding would run on into the last value.
  local content
  content="$(printf '%s\n%s' "$GRUBENV_HEADER" "$body")"$'\n'
  local len=${#content}
  ((len < GRUBENV_BLOCK_BYTES)) || die "grubenv content exceeds ${GRUBENV_BLOCK_BYTES} bytes"
  {
    printf '%s' "$content"
    printf '%*s' $((GRUBENV_BLOCK_BYTES - len)) '' | tr ' ' '#'
  } >"$file"
}

# check_extra_cmdline <value>: refuse a kernel command line that would corrupt
# the grubenv line it is written to: a newline ends the variable early and a
# backslash is grubenv's escape character. Empty is fine (nothing is set).
check_extra_cmdline() {
  local value=$1
  [[ $value != *$'\n'* ]] || die "PRELAY_EXTRA_CMDLINE must not contain a newline"
  [[ $value != *\\* ]] || die "PRELAY_EXTRA_CMDLINE must not contain a backslash"
}

# ensure_part_nodes <loopdev>: make sure /dev has a node for each partition
# the kernel created for <loopdev>. On a host udev adds them; inside a
# container (the imagebuilder's pre-lay Job) /dev is a snapshot from container
# start and nothing adds them, so make the missing ones from sysfs.
ensure_part_nodes() {
  local dev=$1 base sys name majmin
  base=$(basename "$dev")
  for sys in /sys/block/"$base"/"$base"p*; do
    [[ -e $sys/dev ]] || continue
    name=$(basename "$sys")
    [[ -b /dev/$name ]] && continue
    majmin=$(<"$sys/dev")
    mknod "/dev/$name" b "${majmin%%:*}" "${majmin##*:}"
  done
}

# part_by_label <loopdev> <label>: the partition device carrying <label>.
part_by_label() {
  local dev=$1 label=$2 p
  for p in "$dev"p*; do
    [[ $(blkid -s LABEL -o value "$p" 2>/dev/null) == "$label" ]] && { echo "$p"; return 0; }
  done
  return 1
}

# reset_parts <01_reset.yaml>: one line per partition in the config's
# add_partitions lists, "fsLabel|size|pLabel|filesystem". Pure.
reset_parts() {
  awk '
    function flush() { if (have) print label "|" size "|" plabel "|" fs; have = 0; label = size = plabel = fs = "" }
    function indent(s) { match(s, /^ */); return RLENGTH }
    /add_partitions:/ { flush(); inblock = 1; base = indent($0); next }
    inblock && NF && indent($0) <= base { flush(); inblock = 0 }
    !inblock { next }
    /^ *- / { flush(); have = 1; sub(/^ *- /, "    ") }
    {
      line = $0; sub(/^ */, "", line)
      key = line; sub(/:.*/, "", key)
      val = line; sub(/^[^:]*: */, "", val)
      if (key == "fsLabel") label = val
      else if (key == "size") size = val
      else if (key == "pLabel") plabel = val
      else if (key == "filesystem") fs = val
    }
    END { flush() }
  ' "$1"
}

# reset_layout <01_reset.yaml>: "<state-MiB> <state-fs> <persistent-fs>",
# the layout AuroraBoot's first-boot reset asks for. Refuses any layout but
# the one main lays out itself: exactly COS_STATE (partition name "state",
# a size) then COS_PERSISTENT ("persistent", the rest of the disk), each an
# ext filesystem (AuroraBoot v0.24 asks ext2 for both; later releases ext4
# for COS_PERSISTENT). yip skips a partition whose name already exists and
# then never formats it, so a name that differed would leave the guest a
# partition it cannot use.
reset_layout() {
  local parts state persistent size sfs pfs
  parts=$(reset_parts "$1")
  [[ $(echo "$parts" | wc -l) -eq 2 ]] || die "unexpected partition layout in $(basename "$1"): '$(echo "$parts" | tr '\n' ' ')'"
  state=$(echo "$parts" | sed -n 1p) persistent=$(echo "$parts" | sed -n 2p)
  IFS='|' read -r _ size _ sfs <<<"$state"
  IFS='|' read -r _ _ _ pfs <<<"$persistent"
  # shellcheck disable=SC2053 # globs on purpose
  [[ $state == "COS_STATE|$size|state|$sfs" && $persistent == "COS_PERSISTENT||persistent|$pfs" ]] ||
    die "unexpected partition layout in $(basename "$1"): '$(echo "$parts" | tr '\n' ' ')'"
  [[ $size =~ ^[0-9]+$ ]] && ((size > 0)) || die "COS_STATE size '$size' in $(basename "$1") is not a number of MiB"
  [[ $sfs =~ ^ext[234]$ && $pfs =~ ^ext[234]$ ]] || die "filesystems '$sfs' and '$pfs' in $(basename "$1"): only ext2, ext3 or ext4 are laid out"
  echo "$size $sfs $pfs"
}

# add_reset_partitions <disk> <state-MiB>: append the two partitions the
# first-boot reset would add (partition names and type as yip's layout
# plugin makes them): COS_STATE of <state-MiB>, then COS_PERSISTENT to the
# end of the disk. Prints their numbers. Partitions only, no filesystem.
add_reset_partitions() {
  local disk=$1 state_mib=$2 last state persistent
  last=$(sgdisk -p "$disk" | awk '$1 ~ /^[0-9]+$/ { n = $1 } END { print n + 0 }')
  state=$((last + 1)) persistent=$((last + 2))
  sgdisk -n "$state:0:+${state_mib}M" -t "$state:$LINUX_FS_PARTITION_TYPE" -c "$state:state" \
    -n "$persistent:0:0" -t "$persistent:$LINUX_FS_PARTITION_TYPE" -c "$persistent:persistent" \
    "$disk" >/dev/null
  echo "$state $persistent"
}

# verify_checksum <file> <alg>:<hex>: fail unless <file> matches.
verify_checksum() {
  local file=$1 expected=$2 alg hex actual
  alg=${expected%%:*}
  hex=${expected#*:}
  case $alg in
    sha256 | sha512) ;;
    *) die "unsupported checksum algorithm '$alg' (sha256 or sha512)" ;;
  esac
  [[ $hex =~ ^[0-9a-f]+$ ]] || die "checksum '$expected' is not <alg>:<lowercase hex>"
  actual=$("${alg}sum" "$file" | cut -d' ' -f1)
  [[ $actual == "$hex" ]] || die "checksum mismatch for $file: expected $expected, computed $alg:$actual"
}

# prelay_arch: the image's architecture from PRELAY_ARCH, amd64 when unset.
# The Job always sets it from the VMImage's spec.architecture.
prelay_arch() {
  local arch=${PRELAY_ARCH:-amd64}
  case $arch in
    amd64 | arm64) echo "$arch" ;;
    *) die "PRELAY_ARCH must be amd64 or arm64, not '$arch'" ;;
  esac
}

# accel_for <arch> <host machine (uname -m)> <yes|no: /dev/kvm exists>: kvm
# when the host can run the image natively, tcg (emulation) for an arm64
# image anywhere else. An amd64 image is never emulated: KVM is required.
accel_for() {
  local arch=$1 host=$2 kvm=$3
  case $arch in
    amd64)
      [[ $host == x86_64 && $kvm == yes ]] || die "/dev/kvm missing on an x86_64 host: an amd64 build boot needs KVM"
      echo kvm ;;
    arm64)
      if [[ $host == aarch64 && $kvm == yes ]]; then echo kvm; else echo tcg; fi ;;
  esac
}

# qemu_binary <arch>
qemu_binary() {
  case $1 in
    amd64) echo qemu-system-x86_64 ;;
    arm64) echo qemu-system-aarch64 ;;
  esac
}

# default_timeout <accel>
default_timeout() {
  if [[ $1 == tcg ]]; then echo "$DEFAULT_TIMEOUT_SECS_EMULATED"; else echo "$DEFAULT_TIMEOUT_SECS"; fi
}

# find_firmware <arch>: OVMF_CODE, else the first candidate for the
# architecture. Never the other architecture's firmware.
find_firmware() {
  if [[ -n ${OVMF_CODE:-} ]]; then echo "$OVMF_CODE"; return; fi
  local c candidates
  if [[ $1 == arm64 ]]; then candidates=("${AAVMF_CODE_CANDIDATES[@]}"); else candidates=("${OVMF_CODE_CANDIDATES[@]}"); fi
  for c in "${candidates[@]}"; do [[ -f $c ]] && { echo "$c"; return; }; done
  die "no UEFI firmware for $1 found; set OVMF_CODE"
}

# qemu_args <arch> <accel> <firmware code> <variables> <disk> <serial log>:
# the build boot's QEMU arguments after the binary, one per line. The same
# boot for both architectures: firmware, the disk on virtio, no network, the
# seccomp sandbox, the console to a file, and QEMU exits at the reboot.
qemu_args() {
  local arch=$1 accel=$2 code=$3 vars=$4 disk=$5 serial=$6 vcpus=$BUILD_VCPUS
  [[ $accel == tcg ]] && vcpus=$BUILD_VCPUS_EMULATED
  local -a a=(-name prelay)
  if [[ $arch == amd64 ]]; then
    a+=(-enable-kvm -machine q35 -cpu host)
  elif [[ $accel == kvm ]]; then
    a+=(-machine virt -accel kvm -cpu host)
  else
    # pauth-impdef: QEMU's cheap pointer authentication, far faster to
    # emulate than the architected algorithm. The commas are QEMU's option
    # syntax, one array element each.
    # shellcheck disable=SC2054
    a+=(-machine virt -accel tcg,thread=multi -cpu max,pauth-impdef=on)
  fi
  a+=(-smp "$vcpus" -m "$BUILD_MEMORY_MIB" -no-reboot
    -drive "if=pflash,format=raw,readonly=on,file=$code"
    -drive "if=pflash,format=raw,file=$vars"
    -drive "file=$disk,if=virtio,format=raw"
    -nic none -sandbox "$QEMU_SANDBOX"
    -display none -serial "file:$serial" -monitor none)
  printf '%s\n' "${a[@]}"
}

main() {
  if [[ $# -eq 0 && -n ${PRELAY_INPUT:-} ]]; then
    set -- "$PRELAY_INPUT" "${PRELAY_OUTPUT:-}" "${PRELAY_DISK_SIZE_GIB:-}"
  fi
  [[ $# -ge 2 && $# -le 3 && -n $2 ]] || die "usage: $0 <input.raw> <output.raw> [disk-size-GiB]"
  # Globals, not locals: the EXIT trap runs after main returns.
  input=$1 out=$2
  local size_gib=${3:-$DEFAULT_DISK_SIZE_GIB}
  [[ $size_gib =~ ^[0-9]+$ ]] && ((size_gib > 0)) || die "disk size must be a positive number of GiB"
  [[ -f $input ]] || die "input $input not found"
  [[ ! -e $out ]] || die "output $out exists; remove it first"
  ((EUID == 0)) || die "run as root (loop devices, mounts)"
  local arch accel qemu kvm=no
  arch=$(prelay_arch)
  [[ -e /dev/kvm ]] && kvm=yes
  accel=$(accel_for "$arch" "$(uname -m)" "$kvm")
  qemu=$(qemu_binary "$arch")
  local t
  for t in "$qemu" sgdisk losetup blkid mke2fs mount truncate; do
    command -v "$t" >/dev/null || die "$t not found"
  done
  say "architecture $arch, build boot under $accel ($qemu)"
  local code vars timeout=${PRELAY_TIMEOUT:-$(default_timeout "$accel")}
  code=$(find_firmware "$arch")
  vars=${OVMF_VARS:-${code/CODE/VARS}}
  [[ -f $vars ]] || die "no UEFI variable template at $vars; set OVMF_VARS"

  loop="" done=0
  work=$(mktemp -d)
  mnt="$work/mnt"; mkdir "$mnt"
  # On any failure, leave nothing that could be mistaken for a good image.
  cleanup() {
    mountpoint -q "$mnt" && umount "$mnt"
    [[ -n $loop ]] && losetup -d "$loop" 2>/dev/null
    if ((done == 0)); then
      [[ -f $work/serial.log ]] && cp "$work/serial.log" "$out.failed-console.log" 2>/dev/null
      rm -f "$out"
    fi
    rm -rf "$work"
  }
  trap cleanup EXIT

  check_extra_cmdline "${PRELAY_EXTRA_CMDLINE:-}"
  if [[ -n ${PRELAY_VERIFY_CHECKSUM:-} ]]; then
    say "verifying $input against $PRELAY_VERIFY_CHECKSUM"
    verify_checksum "$input" "$PRELAY_VERIFY_CHECKSUM"
  fi
  say "copying $input to $out, grown to ${size_gib} GiB"
  cp --sparse=always "$input" "$out"
  truncate -s "${size_gib}G" "$out"
  sgdisk -e "$out" >/dev/null

  loop=$(losetup -fP --show "$out")
  ensure_part_nodes "$loop"
  local oem
  oem=$(part_by_label "$loop" COS_OEM) || die "no COS_OEM partition: not a Kairos raw image"
  [[ -z $(part_by_label "$loop" COS_STATE || true) ]] || die "input already has COS_STATE: already laid out"
  mount "$oem" "$mnt"
  [[ -f $mnt/$RESET_CONFIG ]] || die "no $RESET_CONFIG on COS_OEM: not an AuroraBoot raw image"
  mkdir "$work/oem"
  local f
  for f in "$mnt"/*.yaml "$mnt"/*.yml; do
    [[ -e $f && $(basename "$f") != "$RESET_CONFIG" ]] || continue
    cp -p "$f" "$work/oem/" && rm -f "$f"
  done
  # Kairos runs no configured stage without an admin user, and the reset is
  # one. This one lives only in the recovery boot's in-memory /etc, and its
  # config is deleted below.
  printf '%s\n' '#cloud-config' 'users:' "  - name: $BUILD_USER" \
    "    passwd: \"$(head -c "$BUILD_PASSWORD_BYTES" /dev/urandom | base64 | tr -d '/+=\n')\"" \
    '    groups: [admin]' >"$mnt/$BUILD_CONFIG"
  chmod 0600 "$mnt/$BUILD_CONFIG"
  say "build boot runs with only $RESET_CONFIG and $BUILD_CONFIG; kept aside: $(ls "$work/oem" | tr '\n' ' ')"
  local layout state_mib state_fs persistent_fs
  layout=$(reset_layout "$mnt/$RESET_CONFIG")
  read -r state_mib state_fs persistent_fs <<<"$layout"
  umount "$mnt"; losetup -d "$loop"; loop=""

  # Step 3: the guest's yip adds nothing, so udev has nothing to take away.
  local nums
  nums=$(add_reset_partitions "$out" "$state_mib")
  loop=$(losetup -fP --show "$out")
  ensure_part_nodes "$loop"
  mke2fs -q -F -t "$state_fs" -L COS_STATE "${loop}p${nums% *}"
  mke2fs -q -F -t "$persistent_fs" -L COS_PERSISTENT "${loop}p${nums#* }"
  say "laid out COS_STATE ($state_fs, ${state_mib} MiB, partition ${nums% *}) and COS_PERSISTENT ($persistent_fs, partition ${nums#* }) on the host"
  losetup -d "$loop"; loop=""

  cp "$vars" "$work/vars.fd"
  say "build boot (recovery, reset; QEMU exits at the reboot)"
  local started=$SECONDS rc=0
  local -a qargs
  mapfile -t qargs < <(qemu_args "$arch" "$accel" "$code" "$work/vars.fd" "$out" "$work/serial.log")
  timeout "$timeout" "$qemu" "${qargs[@]}" || rc=$?
  ((rc == 0)) || die "build boot failed or timed out (rc=$rc); console kept as $out.failed-console.log"
  if grep -aq 'KAIROS BOOT FAILED' "$work/serial.log"; then
    grep -a -A12 'KAIROS BOOT FAILED' "$work/serial.log" | sed 's/\x1b\[[0-9;?]*[A-Za-z]//g' >&2
    die "the build boot failed"
  fi
  say "build boot done in $((SECONDS - started)) s"

  loop=$(losetup -fP --show "$out")
  ensure_part_nodes "$loop"
  local state persistent fstype
  state=$(part_by_label "$loop" COS_STATE) || die "no COS_STATE after the build boot: the reset did not run"
  persistent=$(part_by_label "$loop" COS_PERSISTENT) || die "no COS_PERSISTENT after the build boot"
  # The partitions alone prove nothing: step 3 made them, empty, before the
  # boot. Only the reset writes the system.
  mount -o ro "$state" "$mnt"
  [[ -s $mnt/$ACTIVE_IMAGE ]] || die "COS_STATE has no $ACTIVE_IMAGE: the reset did not run (console kept as $out.failed-console.log)"
  umount "$mnt"
  fstype=$(blkid -s TYPE -o value "$persistent")
  [[ $fstype != crypto_LUKS ]] || die "COS_PERSISTENT is LUKS after the build boot: it must never be sealed here"
  say "COS_STATE is $state; giving COS_PERSISTENT ($persistent) a fresh, empty $fstype filesystem"
  mke2fs -q -F -t "$fstype" -L COS_PERSISTENT "$persistent"

  oem=$(part_by_label "$loop" COS_OEM)
  mount "$oem" "$mnt"
  rm -f "$mnt"/*.yaml "$mnt"/*.yml "$mnt/grubcustom"
  cp -p "$work/oem"/* "$mnt/" 2>/dev/null || true
  grubenv_set "$mnt/grubenv" timeout 0
  if [[ -n ${PRELAY_EXTRA_CMDLINE:-} ]]; then
    grubenv_set "$mnt/grubenv" extra_cmdline "$PRELAY_EXTRA_CMDLINE"
    say "extra kernel arguments on every boot: $PRELAY_EXTRA_CMDLINE"
  fi
  say "COS_OEM now: $(ls "$mnt" | tr '\n' ' ')"
  umount "$mnt"

  local p
  for p in "$loop"p*; do
    [[ $(blkid -s TYPE -o value "$p" 2>/dev/null) != crypto_LUKS ]] || die "$p is LUKS: refusing a sealed image"
  done
  mount -o ro "$persistent" "$mnt"
  [[ -z $(find "$mnt" -mindepth 1 -not -name lost+found -print -quit) ]] || die "COS_PERSISTENT is not empty"
  umount "$mnt"
  losetup -d "$loop"; loop=""
  if [[ -n ${PRELAY_RESULT_FILE:-} ]]; then
    printf 'sha256:%s\n' "$(sha256sum "$out" | cut -d' ' -f1)" >"$PRELAY_RESULT_FILE"
  fi
  done=1
  say "pre-laid image written: $out"
}

# Sourced by the test with PRELAY_SOURCE_ONLY=1, for its pure functions.
if [[ ${PRELAY_SOURCE_ONLY:-} != 1 ]]; then
  main "$@"
fi
