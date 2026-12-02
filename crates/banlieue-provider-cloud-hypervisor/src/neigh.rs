// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! Guest addresses from the host's IPv4 neighbour table (ADR-0062 Decision 5).
//!
//! A DHCP guest's address is not known in advance, and there is no guest
//! agent to ask. The host learns it anyway: once the guest transmits, the
//! kernel records its MAC against its IP on the bridge. The roadmap 09 investigation
//! confirmed this for a Cloud Hypervisor guest on a libvirt NAT bridge.
//!
//! `/proc/net/arp` is that table as text, so no netlink dependency is needed
//! (ADR-0062 named netlink). It is IPv4 only; IPv6 guests need the netlink
//! route: a follow-up, recorded in the changelog.
//!
//! The table only knows a guest that has talked to the host. On a bridged
//! class whose gateway is the LAN's router, it never does (ADR-0179). So the
//! guest's own ARP, read from its tap (`arpwatch`), is the other source:
//! [`arp_sender`] decides whether a frame is the guest naming its address,
//! and [`remember`] keeps what each NIC has named.

use std::net::Ipv4Addr;
use std::path::Path;

/// Where the kernel exposes the IPv4 neighbour table.
pub const PROC_NET_ARP: &str = "/proc/net/arp";
/// `ATF_COM`: the entry is complete (resolved), from `<net/if_arp.h>`.
const ATF_COM: u32 = 0x2;
/// Columns in a `/proc/net/arp` data row.
const ARP_COLUMNS: usize = 6;

/// One resolved neighbour.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Neighbour {
    /// Its IPv4 address.
    pub ip: Ipv4Addr,
    /// Its MAC, lowercase.
    pub mac: String,
    /// The interface it was seen on (the bridge, for a guest).
    pub device: String,
}

/// Parse `/proc/net/arp` text, keeping complete entries only.
///
/// An incomplete entry (flags without `ATF_COM`) is an address the kernel
/// asked about and got no answer for; reporting it would publish an address
/// that does not belong to the guest.
#[must_use]
pub fn parse_arp(text: &str) -> Vec<Neighbour> {
    text.lines()
        .skip(1)
        .filter_map(|line| {
            let cols: Vec<&str> = line.split_whitespace().collect();
            if cols.len() != ARP_COLUMNS {
                return None;
            }
            let flags = u32::from_str_radix(cols[2].trim_start_matches("0x"), 16).ok()?;
            if flags & ATF_COM == 0 {
                return None;
            }
            Some(Neighbour {
                ip: cols[0].parse().ok()?,
                mac: cols[3].to_ascii_lowercase(),
                device: cols[5].to_string(),
            })
        })
        .collect()
}

/// The IPv4 addresses seen for `mac` on `bridge`, in table order, deduplicated.
#[must_use]
pub fn addresses_for(neighbours: &[Neighbour], mac: &str, bridge: &str) -> Vec<Ipv4Addr> {
    let mac = mac.to_ascii_lowercase();
    let mut out: Vec<Ipv4Addr> = Vec::new();
    for n in neighbours {
        if n.mac == mac && n.device == bridge && !out.contains(&n.ip) {
            out.push(n.ip);
        }
    }
    out
}

/// At most this many addresses are kept per NIC (ADR-0179 Decision 2).
pub const MAX_ADDRESSES_PER_NIC: usize = 4;
/// Ethernet header: destination, source, type.
const ETH_HEADER: usize = 14;
/// The ARP payload for Ethernet and IPv4 (RFC 826): 28 bytes.
const ARP_PAYLOAD: usize = 28;
/// `ETH_P_ARP`, the Ethernet type of an ARP frame.
const ETHERTYPE_ARP: u16 = 0x0806;
/// ARP hardware type Ethernet.
const ARP_HTYPE_ETHERNET: u16 = 1;
/// ARP protocol type IPv4.
const ARP_PTYPE_IPV4: u16 = 0x0800;
/// ARP request and reply opcodes.
const ARP_OP_REQUEST: u16 = 1;
const ARP_OP_REPLY: u16 = 2;

/// The IPv4 address the guest with `mac` claims in `frame`, an Ethernet frame
/// it sent on its tap; `None` when the frame does not count (ADR-0179 Decision 2).
///
/// It counts only when it is Ethernet/IPv4 ARP, a request or a reply, whose
/// Ethernet source and ARP sender hardware address are both `mac`, and whose
/// sender address is unicast: an RFC 5227 probe (`0.0.0.0`) names no address
/// yet, and broadcast, multicast or loopback is nobody's. A tap carries
/// untagged frames, so a VLAN tag is not unwrapped. Never panics on any input.
#[must_use]
pub fn arp_sender(frame: &[u8], mac: &[u8; 6]) -> Option<Ipv4Addr> {
    let frame = frame.get(..ETH_HEADER + ARP_PAYLOAD)?;
    let be16 = |at: usize| u16::from_be_bytes([frame[at], frame[at + 1]]);
    let eth_src = &frame[6..12];
    let arp = &frame[ETH_HEADER..];
    let (htype, ptype, hlen, plen, op) = (be16(14), be16(16), arp[4], arp[5], be16(20));
    let sha = &arp[8..14];
    let spa = Ipv4Addr::new(arp[14], arp[15], arp[16], arp[17]);
    let counts = be16(12) == ETHERTYPE_ARP
        && htype == ARP_HTYPE_ETHERNET
        && ptype == ARP_PTYPE_IPV4
        && hlen == 6
        && plen == 4
        && (op == ARP_OP_REQUEST || op == ARP_OP_REPLY)
        && eth_src == mac
        && sha == mac
        && !spa.is_unspecified()
        && !spa.is_broadcast()
        && !spa.is_multicast()
        && !spa.is_loopback();
    counts.then_some(spa)
}

/// `02:7d:4e:2a:9c:00`, in either case, as bytes; `None` for anything else.
#[must_use]
pub fn parse_mac(text: &str) -> Option<[u8; 6]> {
    let mut out = [0_u8; 6];
    let mut parts = text.split(':');
    for byte in &mut out {
        let part = parts.next()?;
        // Two hex digits exactly: `from_str_radix` alone would take "+f".
        if part.len() != 2 || !part.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        *byte = u8::from_str_radix(part, 16).ok()?;
    }
    parts.next().is_none().then_some(out)
}

/// Fold `ip` into a NIC's addresses, most recent first, without duplicates,
/// keeping at most [`MAX_ADDRESSES_PER_NIC`]. `true` when that changed them:
/// a guest repeating its current address is not news.
pub fn remember(seen: &mut Vec<Ipv4Addr>, ip: Ipv4Addr) -> bool {
    if seen.first() == Some(&ip) {
        return false;
    }
    seen.retain(|known| *known != ip);
    seen.insert(0, ip);
    seen.truncate(MAX_ADDRESSES_PER_NIC);
    true
}

/// Read and parse the host's table.
///
/// # Errors
/// The I/O error from reading `path`.
pub fn read_arp(path: &Path) -> std::io::Result<Vec<Neighbour>> {
    Ok(parse_arp(&std::fs::read_to_string(path)?))
}

#[cfg(test)]
#[path = "neigh_tests.rs"]
mod neigh_tests;
