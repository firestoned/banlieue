// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! The banlieue-generated EC2 guest layer (ADR-0175).
//!
//! A `VMImage` with any `ec2` source gets two things in its build, so any
//! Kairos source image boots, seals and reports on EC2 without the site
//! writing a line of it, exactly as ADR-0171 does for Azure:
//!
//! 1. **The helper binary**, `banlieue-ec2-guest`, unpacked onto the build
//!    root filesystem from a digest-pinned OCI image through kairos-operator's
//!    `spec.artifacts.bundles` (Decision 3). Nothing is fetched at boot but
//!    user data.
//! 2. **A cloud-config layer** (Decision 4), merged **last**, after the
//!    operator layers, the first-boot sealing layer and any Azure layer, so
//!    no operator layer can drop it. Every step is gated on EC2's DMI
//!    identity (`sys_vendor` and `board_vendor` both `Amazon EC2`), so the
//!    same image is unchanged on any other backend:
//!    - `initramfs`: mask `systemd-networkd-wait-online.service` for this
//!      boot (the ENA interface is reported unmanaged and wait-online holds
//!      the boot until its timeout, finding 6);
//!    - `initramfs`: `banlieue-ec2-guest userdata`, so the `boot`, `network`
//!      and `network.after` stages of the same boot apply user data
//!      (finding 2);
//!    - `initramfs`: install `banlieue-ec2-ready.service`;
//!    - `boot`: `banlieue-ec2-guest grow`, filling the volume with
//!      `COS_PERSISTENT` (Decision 2);
//!    - `banlieue-ec2-ready.service`: `banlieue-ec2-guest ready`, ordered
//!      after `cos-setup-network.service` (Kairos's last boot stage, so after
//!      every stage of user data) and only on an active or passive boot;
//!    - `initramfs`, only when the enclave request
//!      (`/oem/.banlieue-enclave-request`, written by `userdata` from
//!      banlieue's user data envelope, ADR-0197 Decision 1) exists: install
//!      `banlieue-ec2-enclave.service` (`banlieue-ec2-guest enclave`, a
//!      oneshot ordered on the `/dev/nitro_enclaves` device, with the udev
//!      rule that gives the device a systemd unit) and
//!      `banlieue-ec2-enclave-run.service` (`banlieue-ec2-guest enclave-run`,
//!      long-running, reporting its own death through `ExecStopPost=` and
//!      `banlieue-ec2-guest enclave-stopped`), both ordered before the ready unit
//!      (ADR-0187 Decisions 3 and 5). Without the request nothing is
//!      installed, so a machine without an enclave boots exactly as before.
//!
//! The layer sets no top-level key but `stages`: users, `install` and
//! `kcrypt` stay the site's. Pure: no I/O, so every decision is unit tested.

use banlieue_api::banlieue::{Architecture, ImageSource};
use serde_json::{Value, json};

/// The provider class whose sources trigger this layer.
pub const PROVIDER_CLASS_EC2: &str = "ec2";

/// Where the helper is installed in the image, by the bundle.
pub const HELPER_PATH: &str = "/usr/bin/banlieue-ec2-guest";

/// What EC2 puts in both DMI vendor fields.
pub const EC2_DMI_VENDOR: &str = "Amazon EC2";

/// The guard on every step: the machine is an EC2 instance. Both fields,
/// whole-line matches, as the helper checks them.
pub const EC2_GUARD: &str = "grep -qxF 'Amazon EC2' /sys/class/dmi/id/sys_vendor 2>/dev/null && grep -qxF 'Amazon EC2' /sys/class/dmi/id/board_vendor 2>/dev/null";

/// The unit masked for this boot (finding 6).
pub const WAIT_ONLINE_UNIT: &str = "systemd-networkd-wait-online.service";

/// The ready unit's name.
pub const READY_UNIT_NAME: &str = "banlieue-ec2-ready.service";

/// Where the ready unit is written (each boot: `/etc` is ephemeral on
/// Kairos).
pub const READY_UNIT_FILE: &str = "/etc/systemd/system/banlieue-ec2-ready.service";

/// The `multi-user.target.wants` directory the unit is linked into.
const WANTS_DIR: &str = "/etc/systemd/system/multi-user.target.wants";

/// The unit. Ordered after `cos-setup-network.service`, the unit that runs
/// Kairos's `network.before`, `network` and `network.after` stages, so it
/// starts after every stage of the image's and user data's configuration
/// (Decision 6). The conditions repeat the helper's own check: never from
/// recovery. The helper writes one line and exits; it does not wait.
pub const READY_UNIT_CONTENT: &str = "[Unit]\n\
Description=banlieue: report GuestReady on the EC2 serial console (ADR-0163, ADR-0175)\n\
After=cos-setup-network.service\n\
ConditionPathExists=|/run/cos/active_mode\n\
ConditionPathExists=|/run/cos/passive_mode\n\
ConditionPathExists=!/run/cos/recovery_mode\n\
\n\
[Service]\n\
Type=oneshot\n\
RemainAfterExit=yes\n\
ExecStart=/usr/bin/banlieue-ec2-guest ready\n\
\n\
[Install]\n\
WantedBy=multi-user.target\n";

/// The enclave request `userdata` writes from banlieue's user data envelope
/// (ADR-0197 Decision 1). The enclave units are installed only when it
/// exists.
pub const ENCLAVE_REQUEST_PATH: &str = "/oem/.banlieue-enclave-request";

/// The carving unit's name.
pub const ENCLAVE_UNIT_NAME: &str = "banlieue-ec2-enclave.service";

/// Where the carving unit is written.
pub const ENCLAVE_UNIT_FILE: &str = "/etc/systemd/system/banlieue-ec2-enclave.service";

/// The carving unit (ADR-0187 Decision 3): a oneshot, run as early as the
/// driver's device exists (udev loads the module by PCI alias, so it is
/// ordered on the device, not on `systemd-modules-load.service`), before
/// the enclave is started and before the ready report. `Wants=` rather than
/// `Requires=`: on an instance without enclaves the device never appears,
/// and the helper itself refuses with a named reason. The conditions repeat
/// the ready unit's (never from recovery) and the request's presence.
pub const ENCLAVE_UNIT_CONTENT: &str = "[Unit]\n\
Description=banlieue: carve CPUs and memory for the Nitro Enclave (ADR-0187, ADR-0197)\n\
Wants=dev-nitro_enclaves.device\n\
After=dev-nitro_enclaves.device\n\
Before=banlieue-ec2-enclave-run.service banlieue-ec2-ready.service\n\
ConditionPathExists=/oem/.banlieue-enclave-request\n\
ConditionPathExists=|/run/cos/active_mode\n\
ConditionPathExists=|/run/cos/passive_mode\n\
ConditionPathExists=!/run/cos/recovery_mode\n\
\n\
[Service]\n\
Type=oneshot\n\
RemainAfterExit=yes\n\
ExecStart=/usr/bin/banlieue-ec2-guest enclave\n\
\n\
[Install]\n\
WantedBy=multi-user.target\n";

/// The enclave unit's name.
pub const ENCLAVE_RUN_UNIT_NAME: &str = "banlieue-ec2-enclave-run.service";

/// Where the enclave unit is written.
pub const ENCLAVE_RUN_UNIT_FILE: &str = "/etc/systemd/system/banlieue-ec2-enclave-run.service";

/// The enclave unit (ADR-0187 Decision 5, ADR-0197 Decision 3): starts the
/// EIF and holds the enclave's descriptor for as long as it runs, after the
/// carving succeeded (`Requires=`) and before the ready report, which waits
/// for its running marker. The enclave is never restarted behind the
/// consumer's back: `enclave-run` never starts a second enclave on a boot
/// where one already ran. If `enclave-run` itself dies, the enclave goes
/// with its descriptor, so `ExecStopPost=` runs `enclave-stopped`, which
/// writes the `EnclaveStopped` line (never during a shutdown or reboot), and
/// `Restart=on-abnormal` brings back an `enclave-run` that only repeats that
/// line. `OOMScoreAdjust=-1000` keeps the OOM killer off the holder.
pub const ENCLAVE_RUN_UNIT_CONTENT: &str = "[Unit]\n\
Description=banlieue: start the Nitro Enclave and report it on the EC2 serial console (ADR-0187, ADR-0197)\n\
Requires=banlieue-ec2-enclave.service\n\
After=banlieue-ec2-enclave.service\n\
Before=banlieue-ec2-ready.service\n\
ConditionPathExists=/oem/.banlieue-enclave-request\n\
ConditionPathExists=|/run/cos/active_mode\n\
ConditionPathExists=|/run/cos/passive_mode\n\
ConditionPathExists=!/run/cos/recovery_mode\n\
\n\
[Service]\n\
Type=simple\n\
Restart=on-abnormal\n\
OOMScoreAdjust=-1000\n\
ExecStart=/usr/bin/banlieue-ec2-guest enclave-run\n\
ExecStopPost=/usr/bin/banlieue-ec2-guest enclave-stopped\n\
\n\
[Install]\n\
WantedBy=multi-user.target\n";

/// The udev rule that gives `/dev/nitro_enclaves` a systemd device unit
/// (`dev-nitro_enclaves.device`), so the carving unit can be ordered on it:
/// systemd's own rules tag only some `misc` devices.
pub const NE_UDEV_RULE_FILE: &str = "/etc/udev/rules.d/90-banlieue-nitro-enclaves.rules";

/// The rule's content.
pub const NE_UDEV_RULE_CONTENT: &str =
    "SUBSYSTEM==\"misc\", KERNEL==\"nitro_enclaves\", TAG+=\"systemd\"\n";

/// `files[].permissions` of the unit (0644).
const PUBLIC_FILE_MODE: u32 = 0o644;

/// Step names, greppable in the boot log.
pub const STEP_NO_WAIT_ONLINE: &str = "banlieue-ec2-no-wait-online";
/// The user data read.
pub const STEP_USER_DATA: &str = "banlieue-ec2-userdata";
/// The ready unit install.
pub const STEP_READY_UNIT: &str = "banlieue-ec2-ready-unit";
/// The persistent partition grow.
pub const STEP_GROW: &str = "banlieue-ec2-grow";
/// The carving unit install (with its udev rule).
pub const STEP_ENCLAVE_UNIT: &str = "banlieue-ec2-enclave-unit";
/// The enclave unit install.
pub const STEP_ENCLAVE_RUN_UNIT: &str = "banlieue-ec2-enclave-run-unit";

/// The guard on the enclave steps: [`EC2_GUARD`], and the enclave request
/// exists (on the first boot `userdata`, the step before, has just written
/// it; on later boots it is read from `COS_OEM`).
#[must_use]
pub fn enclave_guard() -> String {
    format!("{EC2_GUARD} && test -f {ENCLAVE_REQUEST_PATH}")
}

/// True when any of `sources` is for the `ec2` provider class, whatever its
/// kind: the build is shared, so an image also built for another class
/// carries the layer too, inert off EC2 (ADR-0175 Decision 1).
#[must_use]
pub fn has_ec2_source(sources: &[ImageSource]) -> bool {
    sources
        .iter()
        .any(|s| s.provider_class == PROVIDER_CLASS_EC2)
}

/// The helper image must be pinned by digest, as the Azure helper's is
/// (ADR-0175 Decision 3, ADR-0171 Decision 2).
///
/// # Errors
/// A message naming what is wrong.
pub fn validate_helper_image(reference: &str) -> Result<(), String> {
    crate::azure_guest::validate_helper_image(reference)
}

/// The cloud-config layer, to be merged after every other layer.
#[must_use]
pub fn ec2_guest_layer() -> String {
    let layer = json!({
        "stages": {
            "initramfs": [
                {
                    "name": STEP_NO_WAIT_ONLINE,
                    "if": EC2_GUARD,
                    "commands": [format!("systemctl mask --runtime {WAIT_ONLINE_UNIT} 2>/dev/null || true")],
                },
                {
                    "name": STEP_USER_DATA,
                    "if": EC2_GUARD,
                    "commands": [format!("{HELPER_PATH} userdata")],
                },
                enclave_unit_step(),
                enclave_run_unit_step(),
                ready_unit_step(),
            ],
            "boot": [{
                "name": STEP_GROW,
                "if": EC2_GUARD,
                "commands": [format!("{HELPER_PATH} grow")],
            }],
        },
    });
    let yaml = banlieue_api::yaml::to_string(&layer).unwrap_or_default();
    yaml.strip_prefix("---\n").unwrap_or(&yaml).to_string()
}

/// The image builder flag naming the `amd64` bundle.
pub const FLAG_GUEST_IMAGE_AMD64: &str = "--ec2-guest-image";
/// Its environment variable.
pub const ENV_GUEST_IMAGE_AMD64: &str = "BANLIEUE_EC2_GUEST_IMAGE";
/// The image builder flag naming the `arm64` bundle (ADR-0175, amendment
/// 2026-12-03).
pub const FLAG_GUEST_IMAGE_ARM64: &str = "--ec2-guest-image-arm64";
/// Its environment variable.
pub const ENV_GUEST_IMAGE_ARM64: &str = "BANLIEUE_EC2_GUEST_IMAGE_ARM64";

/// The digest-pinned helper bundles, one per architecture (ADR-0175
/// Decision 3, amendment 2026-12-03). An `ec2` build takes the one of its
/// `spec.architecture`, never the other: an `x86_64` helper in an `arm64`
/// image would never report `GuestReady`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Ec2GuestImages {
    /// `--ec2-guest-image`: the `amd64` bundle.
    pub amd64: Option<String>,
    /// `--ec2-guest-image-arm64`: the `arm64` bundle.
    pub arm64: Option<String>,
}

impl Ec2GuestImages {
    /// The bundle for `architecture`, or `None` when its flag is unset.
    #[must_use]
    pub fn for_architecture(&self, architecture: &Architecture) -> Option<&str> {
        match architecture {
            Architecture::Amd64 => self.amd64.as_deref(),
            Architecture::Arm64 => self.arm64.as_deref(),
        }
    }
}

/// The flag that sets the bundle for `architecture`.
#[must_use]
pub fn guest_image_flag(architecture: &Architecture) -> &'static str {
    match architecture {
        Architecture::Amd64 => FLAG_GUEST_IMAGE_AMD64,
        Architecture::Arm64 => FLAG_GUEST_IMAGE_ARM64,
    }
}

/// The environment variable that sets the bundle for `architecture`.
#[must_use]
pub fn guest_image_env(architecture: &Architecture) -> &'static str {
    match architecture {
        Architecture::Amd64 => ENV_GUEST_IMAGE_AMD64,
        Architecture::Arm64 => ENV_GUEST_IMAGE_ARM64,
    }
}

fn ready_unit_step() -> Value {
    json!({
        "name": STEP_READY_UNIT,
        "if": EC2_GUARD,
        "files": [{
            "path": READY_UNIT_FILE,
            "permissions": PUBLIC_FILE_MODE,
            "owner": 0,
            "group": 0,
            "content": READY_UNIT_CONTENT,
        }],
        "commands": [format!(
            "mkdir -p {WANTS_DIR} && ln -sf {READY_UNIT_FILE} {WANTS_DIR}/{READY_UNIT_NAME}"
        )],
    })
}

/// A unit file entry of a step: root-owned, 0644.
fn unit_file(path: &str, content: &str) -> Value {
    json!({
        "path": path,
        "permissions": PUBLIC_FILE_MODE,
        "owner": 0,
        "group": 0,
        "content": content,
    })
}

/// The command that enables a unit for this boot (`/etc` is ephemeral).
fn enable_command(unit_file: &str, unit_name: &str) -> String {
    format!("mkdir -p {WANTS_DIR} && ln -sf {unit_file} {WANTS_DIR}/{unit_name}")
}

fn enclave_unit_step() -> Value {
    json!({
        "name": STEP_ENCLAVE_UNIT,
        "if": enclave_guard(),
        "files": [
            unit_file(NE_UDEV_RULE_FILE, NE_UDEV_RULE_CONTENT),
            unit_file(ENCLAVE_UNIT_FILE, ENCLAVE_UNIT_CONTENT),
        ],
        "commands": [enable_command(ENCLAVE_UNIT_FILE, ENCLAVE_UNIT_NAME)],
    })
}

fn enclave_run_unit_step() -> Value {
    json!({
        "name": STEP_ENCLAVE_RUN_UNIT,
        "if": enclave_guard(),
        "files": [unit_file(ENCLAVE_RUN_UNIT_FILE, ENCLAVE_RUN_UNIT_CONTENT)],
        "commands": [enable_command(ENCLAVE_RUN_UNIT_FILE, ENCLAVE_RUN_UNIT_NAME)],
    })
}

#[cfg(test)]
#[path = "ec2_guest_tests.rs"]
mod ec2_guest_tests;
