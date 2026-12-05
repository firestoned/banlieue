// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! The in-guest half of a Kairos image on EC2 (ADR-0163, ADR-0175).
//!
//! `banlieue-imagebuilder` adds this binary and a cloud-config layer to
//! every image built for an `ec2` source. The layer does the declarative
//! parts; this binary does the three imperative ones:
//!
//! - [`userdata`]: read user data through IMDSv2 (a session token, then the
//!   read) and write it to `/oem/91_ec2_userdata.yaml` (mode 0600,
//!   atomically) in the initramfs stage, so the same boot applies it.
//! - [`grow`]: grow `COS_PERSISTENT` (its GPT entry, the kernel's view, its
//!   LUKS mapping and its ext4 filesystem) to fill the volume, online, with
//!   the grow `banlieue-guest-disk` shares with the Azure helper (ADR-0184).
//! - [`ready`]: write `banlieue-ec2-guest: GuestReady instance=<id>` to
//!   `/dev/kmsg` at level 3 once user data applied, which the provider reads
//!   from the serial console.
//!
//! All three do nothing and succeed off EC2 ([`ec2::gate`]: both DMI vendor
//! fields `Amazon EC2`) and on a recovery or live boot. They log to
//! `/dev/kmsg` ([`kmsg`]) and never log user data.
//!
//! IMDS, block devices, programs and the clock are behind traits
//! ([`imds::Imds`], `banlieue_guest_disk::system::System`, [`clock::Clock`]),
//! so every decision is unit tested without root or a network.

pub mod cli;
pub mod clock;
pub mod ec2;
pub mod grow;
pub mod http;
pub mod imds;
pub mod kmsg;
pub mod oemfile;
pub mod ready;
pub mod state;
pub mod userdata;

#[cfg(test)]
mod test_support;
