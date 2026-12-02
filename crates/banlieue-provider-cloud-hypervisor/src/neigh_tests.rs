// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! Unit tests for `neigh.rs`.

#[cfg(test)]
mod tests {
    use super::super::*;
    use std::net::Ipv4Addr;

    /// The shape of `/proc/net/arp` on a Debian 13 host, with documentation
    /// and RFC 1918 addresses: a complete guest entry, an incomplete one, one
    /// on another interface, and an uppercase MAC.
    const TABLE: &str = "\
IP address       HW type     Flags       HW address            Mask     Device
192.168.122.106  0x1         0x2         52:54:00:c4:00:01     *        br0
192.168.122.107  0x1         0x0         00:00:00:00:00:00     *        br0
192.0.2.1        0x1         0x2         aa:bb:cc:dd:ee:ff     *        enp1s0
192.168.122.108  0x1         0x2         02:7D:4E:2A:9C:00     *        br0
";

    #[test]
    fn complete_entries_parse_and_incomplete_ones_are_dropped() {
        let n = parse_arp(TABLE);
        assert_eq!(n.len(), 3, "{n:?}");
        assert!(n.iter().all(|e| e.mac != "00:00:00:00:00:00"));
    }

    #[test]
    fn the_guest_address_is_found_by_mac_on_its_bridge() {
        let n = parse_arp(TABLE);
        assert_eq!(
            addresses_for(&n, "52:54:00:c4:00:01", "br0"),
            vec![Ipv4Addr::new(192, 168, 122, 106)]
        );
    }

    /// Derived MACs are lowercase; the kernel may print either case.
    #[test]
    fn mac_matching_ignores_case() {
        let n = parse_arp(TABLE);
        assert_eq!(
            addresses_for(&n, "02:7d:4e:2a:9c:00", "br0"),
            vec![Ipv4Addr::new(192, 168, 122, 108)]
        );
    }

    /// The same MAC on another interface is not this guest's NIC.
    #[test]
    fn an_entry_on_another_interface_does_not_count() {
        let n = parse_arp(TABLE);
        assert!(addresses_for(&n, "aa:bb:cc:dd:ee:ff", "br0").is_empty());
    }

    #[test]
    fn nothing_known_yet_is_an_empty_list() {
        assert!(addresses_for(&parse_arp(TABLE), "02:00:00:00:00:01", "br0").is_empty());
        assert!(parse_arp("").is_empty());
        assert!(parse_arp("IP address HW type Flags HW address Mask Device\n").is_empty());
    }

    #[test]
    fn malformed_rows_are_skipped_not_fatal() {
        let text = "header\nnot an arp row\n999.1.1.1 0x1 0x2 aa:bb:cc:dd:ee:ff * br0\n";
        assert!(parse_arp(text).is_empty());
    }

    #[test]
    fn the_real_table_is_readable_here() {
        assert!(read_arp(std::path::Path::new(PROC_NET_ARP)).is_ok());
    }

    // ------------------------------------------------------------------
    // ARP frames the guest sends on its tap (ADR-0179)
    // ------------------------------------------------------------------

    const GUEST: [u8; 6] = [0x02, 0x7d, 0x4e, 0x2a, 0x9c, 0x00];
    const OTHER: [u8; 6] = [0x02, 0x7d, 0x4e, 0x2a, 0x9c, 0x01];
    const BROADCAST: [u8; 6] = [0xff; 6];

    /// An Ethernet frame carrying ARP: `op` 1 is a request, 2 a reply.
    fn arp_frame(eth_src: [u8; 6], sha: [u8; 6], spa: [u8; 4], tpa: [u8; 4], op: u16) -> Vec<u8> {
        let mut f = Vec::new();
        f.extend_from_slice(&BROADCAST);
        f.extend_from_slice(&eth_src);
        f.extend_from_slice(&0x0806_u16.to_be_bytes());
        f.extend_from_slice(&1_u16.to_be_bytes()); // htype Ethernet
        f.extend_from_slice(&0x0800_u16.to_be_bytes()); // ptype IPv4
        f.push(6);
        f.push(4);
        f.extend_from_slice(&op.to_be_bytes());
        f.extend_from_slice(&sha);
        f.extend_from_slice(&spa);
        f.extend_from_slice(&[0; 6]);
        f.extend_from_slice(&tpa);
        f
    }

    /// The guest resolving its gateway: what every DHCP guest sends first.
    fn gateway_request() -> Vec<u8> {
        arp_frame(GUEST, GUEST, [198, 51, 100, 23], [198, 51, 100, 1], 1)
    }

    #[test]
    fn a_request_the_guest_sends_names_its_address() {
        assert_eq!(
            arp_sender(&gateway_request(), &GUEST),
            Some(Ipv4Addr::new(198, 51, 100, 23))
        );
    }

    #[test]
    fn a_reply_the_guest_sends_names_its_address() {
        let f = arp_frame(GUEST, GUEST, [198, 51, 100, 23], [198, 51, 100, 1], 2);
        assert_eq!(
            arp_sender(&f, &GUEST),
            Some(Ipv4Addr::new(198, 51, 100, 23))
        );
    }

    /// Ethernet pads a short frame to 60 bytes; the padding is ignored.
    #[test]
    fn padding_after_the_arp_payload_is_ignored() {
        let mut f = gateway_request();
        f.resize(60, 0);
        assert_eq!(
            arp_sender(&f, &GUEST),
            Some(Ipv4Addr::new(198, 51, 100, 23))
        );
    }

    /// RFC 5227: a probe's sender address is 0.0.0.0, the guest has none yet.
    #[test]
    fn a_probe_names_no_address() {
        let f = arp_frame(GUEST, GUEST, [0, 0, 0, 0], [198, 51, 100, 23], 1);
        assert_eq!(arp_sender(&f, &GUEST), None);
    }

    /// The frame must be the guest speaking for itself, at both layers.
    #[test]
    fn a_frame_from_another_mac_does_not_count() {
        let spa = [198, 51, 100, 23];
        let gw = [198, 51, 100, 1];
        assert_eq!(
            arp_sender(&arp_frame(OTHER, OTHER, spa, gw, 1), &GUEST),
            None
        );
        assert_eq!(
            arp_sender(&arp_frame(OTHER, GUEST, spa, gw, 1), &GUEST),
            None
        );
        assert_eq!(
            arp_sender(&arp_frame(GUEST, OTHER, spa, gw, 1), &GUEST),
            None
        );
    }

    #[test]
    fn a_sender_that_is_no_unicast_address_does_not_count() {
        let gw = [198, 51, 100, 1];
        for spa in [[255, 255, 255, 255], [224, 0, 0, 1], [127, 0, 0, 1]] {
            assert_eq!(
                arp_sender(&arp_frame(GUEST, GUEST, spa, gw, 1), &GUEST),
                None,
                "{spa:?}"
            );
        }
    }

    #[test]
    fn anything_but_ethernet_ipv4_arp_is_ignored() {
        let base = gateway_request();
        let cases: [(usize, u8); 6] = [
            (13, 0x00), // ethertype 0x0800: IPv4, not ARP
            (15, 6),    // htype 6 (IEEE 802)
            (17, 0xdd), // ptype 0x08dd
            (18, 8),    // hlen
            (19, 16),   // plen
            (21, 3),    // op 3 (RARP request)
        ];
        for (at, byte) in cases {
            let mut f = base.clone();
            f[at] = byte;
            assert_eq!(arp_sender(&f, &GUEST), None, "byte {at} = {byte:#x}");
        }
    }

    /// A tap carries untagged frames; a VLAN tag is not unwrapped.
    #[test]
    fn a_vlan_tagged_frame_is_ignored() {
        let mut f = gateway_request();
        f.splice(12..12, [0x81, 0x00, 0x00, 0x0a]);
        assert_eq!(arp_sender(&f, &GUEST), None);
    }

    #[test]
    fn a_truncated_frame_is_ignored_not_fatal() {
        let f = gateway_request();
        for len in 0..f.len() {
            assert_eq!(arp_sender(&f[..len], &GUEST), None, "length {len}");
        }
    }

    #[test]
    fn macs_parse_in_either_case_and_nothing_else_does() {
        assert_eq!(parse_mac("02:7d:4e:2a:9c:00"), Some(GUEST));
        assert_eq!(parse_mac("02:7D:4E:2A:9C:00"), Some(GUEST));
        for bad in [
            "",
            "02:7d:4e:2a:9c",
            "02:7d:4e:2a:9c:00:11",
            "02-7d-4e-2a-9c-00",
            "zz:7d:4e:2a:9c:00",
            "2:7d:4e:2a:9c:0",
            "+2:7d:4e:2a:9c:00",
        ] {
            assert_eq!(parse_mac(bad), None, "{bad}");
        }
    }

    // ------------------------------------------------------------------
    // What a NIC remembers
    // ------------------------------------------------------------------

    fn ip(last: u8) -> Ipv4Addr {
        Ipv4Addr::new(198, 51, 100, last)
    }

    #[test]
    fn the_most_recent_address_comes_first() {
        let mut seen = Vec::new();
        assert!(remember(&mut seen, ip(1)));
        assert!(remember(&mut seen, ip(2)));
        assert_eq!(seen, vec![ip(2), ip(1)]);
    }

    /// The guest ARPs for its gateway again and again: that is not news.
    #[test]
    fn hearing_the_current_address_again_changes_nothing() {
        let mut seen = vec![ip(2), ip(1)];
        assert!(!remember(&mut seen, ip(2)));
        assert_eq!(seen, vec![ip(2), ip(1)]);
    }

    /// An older address heard again moves to the front: the guest went back.
    #[test]
    fn an_older_address_heard_again_moves_to_the_front() {
        let mut seen = vec![ip(2), ip(1)];
        assert!(remember(&mut seen, ip(1)));
        assert_eq!(seen, vec![ip(1), ip(2)]);
    }

    #[test]
    fn a_nic_keeps_at_most_four_addresses() {
        let mut seen = Vec::new();
        for last in 1..=6 {
            remember(&mut seen, ip(last));
        }
        assert_eq!(seen, vec![ip(6), ip(5), ip(4), ip(3)]);
        assert_eq!(MAX_ADDRESSES_PER_NIC, 4);
    }
}
