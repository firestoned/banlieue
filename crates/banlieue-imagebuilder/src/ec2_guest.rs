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
//!      every stage of user data) and only on an active or passive boot.
//!
//! The layer sets no top-level key but `stages`: users, `install` and
//! `kcrypt` stay the site's. Pure: no I/O, so every decision is unit tested.

use banlieue_api::banlieue::ImageSource;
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

#[cfg(test)]
#[path = "ec2_guest_tests.rs"]
mod ec2_guest_tests;
