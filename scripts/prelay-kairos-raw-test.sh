#!/usr/bin/env bash
# Copyright (c) 2026 Erick Bourgeois, banlieue
# SPDX-License-Identifier: Apache-2.0
#
# Tests for scripts/prelay-kairos-raw.sh that need no root, KVM or image: the
# GRUB environment block writer, and the argument checks that run before the
# script touches anything. The build boot itself is exercised live (ADR-0113;
# roadmap 18 phase C), because only a real Kairos boot can say whether the
# reset ran.
#
# Usage: scripts/prelay-kairos-raw-test.sh
set -euo pipefail

SCRIPT="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)/prelay-kairos-raw.sh"
WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT

failures=0
ok() { echo "ok   $1"; }
fail() { echo "FAIL $1"; failures=$((failures + 1)); }
check() { # case name, then a command that must succeed
  local name=$1; shift
  if "$@"; then ok "$name"; else fail "$name"; fi
}

# shellcheck source=prelay-kairos-raw.sh
PRELAY_SOURCE_ONLY=1 source "$SCRIPT"
set +e

# ---- grubenv_set ------------------------------------------------------------

env="$WORK/grubenv"
grubenv_set "$env" timeout 0
check "a new block is exactly 1024 bytes" test "$(wc -c <"$env")" -eq 1024
check "a new block starts with GRUB's header" test "$(head -n1 "$env")" = "# GRUB Environment Block"
check "a new block carries the variable" grep -qx 'timeout=0' "$env"

# The block AuroraBoot writes to COS_OEM: next_entry, empty.
printf '# GRUB Environment Block\nnext_entry=\n' >"$env"
printf '%*s' $((1024 - $(wc -c <"$env"))) '' | tr ' ' '#' >>"$env"
grubenv_set "$env" timeout 0
check "existing variables are kept" grep -qx 'next_entry=' "$env"
check "the timeout is added" grep -qx 'timeout=0' "$env"
check "the result is still 1024 bytes" test "$(wc -c <"$env")" -eq 1024

grubenv_set "$env" timeout 0
check "setting it again does not duplicate it" test "$(grep -c '^timeout=' "$env")" -eq 1
grubenv_set "$env" timeout 5
check "setting it again replaces the value" grep -qx 'timeout=5' "$env"
check "and leaves no old value" test "$(grep -c '^timeout=' "$env")" -eq 1

if command -v grub-editenv >/dev/null; then
  grubenv_set "$env" timeout 0
  check "grub-editenv reads the block" test "$(grub-editenv "$env" list | sort | tr '\n' ' ')" = "next_entry= timeout=0 "
  # Put back the value the cases below expect.
  grubenv_set "$env" timeout 5
else
  echo "skip grub-editenv cross-check (not installed)"
fi

# ---- extra kernel command line (roadmap 18: capture the unlock failure) ----

check "a plain command line is accepted" check_extra_cmdline 'console=ttyS0 console=tty1'
check "an empty one is accepted (nothing set)" check_extra_cmdline ''
check "a newline is refused (it would end the grubenv line)" bash -c "! (PRELAY_SOURCE_ONLY=1 source '$SCRIPT'; check_extra_cmdline \$'console=ttyS0\\nextra=1') 2>/dev/null"
check "a backslash is refused (grubenv escapes with it)" bash -c "! (PRELAY_SOURCE_ONLY=1 source '$SCRIPT'; check_extra_cmdline 'console=ttyS0\\x') 2>/dev/null"
grubenv_set "$env" extra_cmdline 'console=ttyS0 console=tty1'
check "a command line with spaces is one variable" grep -qx 'extra_cmdline=console=ttyS0 console=tty1' "$env"
check "and the timeout survives beside it" grep -qx 'timeout=5' "$env"
check "and the block is still 1024 bytes" test "$(wc -c <"$env")" -eq 1024
if command -v grub-editenv >/dev/null; then
  check "grub-editenv reads the command line" bash -c "grub-editenv '$env' list | grep -qx 'extra_cmdline=console=ttyS0 console=tty1'"
fi

# ---- verify_checksum ------------------------------------------------------------

printf 'kairos' >"$WORK/blob"
good="sha256:$(sha256sum "$WORK/blob" | cut -d' ' -f1)"
check "a matching sha256 passes" bash -c "PRELAY_SOURCE_ONLY=1 source '$SCRIPT'; verify_checksum '$WORK/blob' '$good'"
check "a matching sha512 passes" bash -c "PRELAY_SOURCE_ONLY=1 source '$SCRIPT'; verify_checksum '$WORK/blob' 'sha512:$(sha512sum "$WORK/blob" | cut -d' ' -f1)'"
check "a mismatch fails" bash -c "! (PRELAY_SOURCE_ONLY=1 source '$SCRIPT'; verify_checksum '$WORK/blob' 'sha256:$(printf '0%.0s' {1..64})') 2>/dev/null"
check "md5 is refused" bash -c "! (PRELAY_SOURCE_ONLY=1 source '$SCRIPT'; verify_checksum '$WORK/blob' 'md5:0123') 2>/dev/null"
upper=$(printf '%s' "$good" | tr '[:lower:]' '[:upper:]')
check "upper-case hex is refused" bash -c "! (PRELAY_SOURCE_ONLY=1 source '$SCRIPT'; verify_checksum '$WORK/blob' '$upper') 2>/dev/null"

# ---- reset_layout ---------------------------------------------------

# AuroraBoot's 01_reset.yaml as it renders it (kairos auroraboot
# rawDiskFirstBoot_test.go, legacyResetConfig).
reset_yaml() { # state size, then optional overrides of the two parts' lines
  cat <<EOF
name: Expand disk layout and autoreset
stages:
    network:
        - commands:
            - kairos-agent --debug reset --unattended --reboot
          name: Run auto reset
    rootfs.before:
        - name: Add state partition
          layout:
            device:
                label: COS_RECOVERY
            add_partitions:
                - fsLabel: COS_STATE
                  size: $1
                  pLabel: ${2:-state}
                  filesystem: ${3:-ext2}
                - fsLabel: COS_PERSISTENT
                  pLabel: ${4:-persistent}
                  filesystem: ${5:-ext4}
EOF
}

reset_yaml 6394 >"$WORK/reset.yaml"
check "the layout is read from the reset config" test "$(reset_layout "$WORK/reset.yaml")" = "6394 ext2 ext4"
reset_yaml 3148 state ext2 persistent ext2 >"$WORK/v024.yaml"
check "AuroraBoot v0.24's ext2 COS_PERSISTENT is laid out as asked" test "$(reset_layout "$WORK/v024.yaml")" = "3148 ext2 ext2"
expect_layout_refused() { # case name, file
  if (reset_layout "$2") >/dev/null 2>&1; then fail "$1: accepted"; else ok "$1"; fi
}
reset_yaml "" >"$WORK/nosize.yaml"
expect_layout_refused "a state partition without a size is refused" "$WORK/nosize.yaml"
reset_yaml 64k >"$WORK/badsize.yaml"
expect_layout_refused "a non-numeric size is refused" "$WORK/badsize.yaml"
reset_yaml 6394 STATE >"$WORK/plabel.yaml"
expect_layout_refused "another partition name for COS_STATE is refused (yip would add it again)" "$WORK/plabel.yaml"
reset_yaml 6394 state xfs >"$WORK/statefs.yaml"
expect_layout_refused "a COS_STATE filesystem mke2fs cannot make is refused" "$WORK/statefs.yaml"
reset_yaml 6394 state ext2 data >"$WORK/pplabel.yaml"
expect_layout_refused "another partition name for COS_PERSISTENT is refused" "$WORK/pplabel.yaml"
reset_yaml 6394 state ext2 persistent xfs >"$WORK/pfs.yaml"
expect_layout_refused "a COS_PERSISTENT filesystem mke2fs cannot make is refused" "$WORK/pfs.yaml"
{ reset_yaml 6394; printf '%s\n' '                - fsLabel: COS_EXTRA' '                  pLabel: extra'; } >"$WORK/extra.yaml"
expect_layout_refused "a third partition is refused (only two are laid out)" "$WORK/extra.yaml"
printf 'name: something else\n' >"$WORK/none.yaml"
expect_layout_refused "a config without the layout is refused" "$WORK/none.yaml"

# ---- add_reset_partitions (needs sgdisk; works on a plain file) ------------

if command -v sgdisk >/dev/null; then
  disk="$WORK/disk.raw"
  truncate -s 1G "$disk"
  sgdisk -o -n 1:0:+64M -c 1:efi -n 2:0:+64M -c 2:oem -n 3:0:+128M -c 3:recovery "$disk" >/dev/null
  nums=$(add_reset_partitions "$disk" 300)
  check "the two partitions follow the last one" test "$nums" = "4 5"
  check "the state partition carries yip's name" bash -c "sgdisk -i 4 '$disk' | grep -q \"Partition name: 'state'\""
  check "the persistent partition carries yip's name" bash -c "sgdisk -i 5 '$disk' | grep -q \"Partition name: 'persistent'\""
  check "both are Linux filesystem partitions, as yip makes them" bash -c "sgdisk -i 4 '$disk' | grep -q 0FC63DAF && sgdisk -i 5 '$disk' | grep -q 0FC63DAF"
  sectors() { sgdisk -i "$1" "$disk" | sed -n 's/^Partition size: \([0-9]*\) sectors.*/\1/p'; }
  check "the state partition has the configured size" test "$(sectors 4)" -eq $((300 * 2048))
  last=$(sgdisk -p "$disk" | sed -n 's/.*last usable sector is \([0-9]*\).*/\1/p')
  check "the persistent partition fills the rest of the disk" bash -c "sgdisk -i 5 '$disk' | grep -q \"Last sector: $last \""
else
  echo "SKIP add_reset_partitions: sgdisk not installed (not counted as passed)"
fi

# ---- the architecture (ADR-0175, amendment 2026-12-03: Graviton) -----------

check "PRELAY_ARCH defaults to amd64" test "$(PRELAY_ARCH='' prelay_arch)" = amd64
check "amd64 is accepted" test "$(PRELAY_ARCH=amd64 prelay_arch)" = amd64
check "arm64 is accepted" test "$(PRELAY_ARCH=arm64 prelay_arch)" = arm64
check "an unknown architecture is refused" bash -c "! (PRELAY_SOURCE_ONLY=1 source '$SCRIPT'; PRELAY_ARCH=riscv64 prelay_arch) 2>/dev/null"
check "Debian's x86_64 spelling is refused (the Job writes amd64)" bash -c "! (PRELAY_SOURCE_ONLY=1 source '$SCRIPT'; PRELAY_ARCH=x86_64 prelay_arch) 2>/dev/null"

check "amd64 on an x86_64 host with KVM boots under KVM" test "$(accel_for amd64 x86_64 yes)" = kvm
check "amd64 on an x86_64 host without KVM is refused" bash -c "! (PRELAY_SOURCE_ONLY=1 source '$SCRIPT'; accel_for amd64 x86_64 no) 2>/dev/null"
check "arm64 on an x86_64 host is emulated, KVM or not" test "$(accel_for arm64 x86_64 yes)$(accel_for arm64 x86_64 no)" = tcgtcg
check "arm64 on an arm64 host with KVM boots under KVM" test "$(accel_for arm64 aarch64 yes)" = kvm
check "arm64 on an arm64 host without KVM is emulated" test "$(accel_for arm64 aarch64 no)" = tcg

check "amd64 boots qemu-system-x86_64" test "$(qemu_binary amd64)" = qemu-system-x86_64
check "arm64 boots qemu-system-aarch64" test "$(qemu_binary arm64)" = qemu-system-aarch64
check "an emulated boot gets the longer timeout" test "$(default_timeout tcg)" -gt "$(default_timeout kvm)"

mkdir -p "$WORK/fw"
touch "$WORK/fw/AAVMF_CODE.fd" "$WORK/fw/OVMF_CODE_4M.fd"
# The candidate arrays are read by find_firmware, in the same subshell.
# shellcheck disable=SC2034
check "arm64 takes AAVMF from its candidates" test "$(AAVMF_CODE_CANDIDATES=("$WORK/fw/AAVMF_CODE.fd"); find_firmware arm64)" = "$WORK/fw/AAVMF_CODE.fd"
# shellcheck disable=SC2034
check "amd64 takes OVMF from its candidates" test "$(OVMF_CODE_CANDIDATES=("$WORK/fw/OVMF_CODE_4M.fd"); find_firmware amd64)" = "$WORK/fw/OVMF_CODE_4M.fd"
check "OVMF_CODE overrides either" test "$(OVMF_CODE=/x/CODE.fd find_firmware arm64)" = /x/CODE.fd
check "arm64 never falls back to x86 firmware" bash -c "! (PRELAY_SOURCE_ONLY=1 source '$SCRIPT'; AAVMF_CODE_CANDIDATES=(/nope); OVMF_CODE_CANDIDATES=('$WORK/fw/OVMF_CODE_4M.fd'); find_firmware arm64) 2>/dev/null"

argv() { qemu_args "$@" | tr '\n' ' '; }
x86=$(argv amd64 kvm /c /v /d /s)
arm=$(argv arm64 tcg /c /v /d /s)
check "amd64: q35 under KVM with the host CPU" bash -c "[[ '$x86' == *'-enable-kvm -machine q35 -cpu host '* ]]"
check "arm64 emulated: the virt machine under multi-threaded TCG" bash -c "[[ '$arm' == *'-machine virt -accel tcg,thread=multi -cpu max'* ]]"
check "arm64 emulated: no -enable-kvm" bash -c "[[ '$arm' != *'-enable-kvm'* ]]"
for a in "$x86" "$arm"; do
  check "both: no network, the sandbox, no reboot, the disk on virtio" bash -c "[[ '$a' == *'-nic none -sandbox $QEMU_SANDBOX'* && '$a' == *'-no-reboot'* && '$a' == *'-drive file=/d,if=virtio,format=raw'* ]]"
  check "both: read-only firmware code, writable variables" bash -c "[[ '$a' == *'if=pflash,format=raw,readonly=on,file=/c'* && '$a' == *'if=pflash,format=raw,file=/v'* ]]"
  check "both: the console to the serial log" bash -c "[[ '$a' == *'-serial file:/s'* ]]"
done
check "arm64 under KVM uses the host CPU" bash -c "[[ '$(argv arm64 kvm /c /v /d /s)' == *'-machine virt -accel kvm -cpu host'* ]]"

# ---- argument checks (before anything is touched) ---------------------------

expect_fail() { # case name, expected message fragment, args...
  local name=$1 want=$2; shift 2
  local out
  out=$(bash "$SCRIPT" "$@" 2>&1) && { fail "$name: succeeded"; return; }
  if [[ $out == *"$want"* ]]; then ok "$name"; else fail "$name: got '$out'"; fi
}

touch "$WORK/in.raw" "$WORK/exists.raw"
expect_fail "no arguments is a usage error" "usage:"
expect_fail "too many arguments is a usage error" "usage:" a b 20 extra
expect_fail "a non-numeric size is refused" "positive number" "$WORK/in.raw" "$WORK/out.raw" big
expect_fail "a zero size is refused" "positive number" "$WORK/in.raw" "$WORK/out.raw" 0
expect_fail "a missing input is refused" "not found" "$WORK/nope.raw" "$WORK/out.raw"
expect_fail "an existing output is never overwritten" "exists" "$WORK/in.raw" "$WORK/exists.raw"

# The Job passes its arguments through the environment.
out=$(PRELAY_INPUT="$WORK/nope.raw" PRELAY_OUTPUT="$WORK/out.raw" bash "$SCRIPT" 2>&1)
if [[ $out == *"not found"* ]]; then ok "arguments can come from PRELAY_INPUT/PRELAY_OUTPUT"; else fail "env arguments: got '$out'"; fi
out=$(PRELAY_INPUT="$WORK/in.raw" bash "$SCRIPT" 2>&1)
if [[ $out == *"usage:"* ]]; then ok "PRELAY_INPUT without PRELAY_OUTPUT is a usage error"; else fail "env without output: got '$out'"; fi

if ((failures > 0)); then
  echo "$failures failure(s)"
  exit 1
fi
echo "all passed"
