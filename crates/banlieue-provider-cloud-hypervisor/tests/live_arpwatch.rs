// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! Live test of the packet socket that hears a guest's ARP on its tap
//! (ADR-0179): `sys::open_arp_socket` and `arpwatch::Watchers` against real
//! taps, alone and as ports of a bridge, which is how the provider runs them
//! (`sys::ensure_tap` joins every tap to its Network's bridge). On a bridge
//! port the bridge consumes what the guest transmits before any socket bound
//! to one protocol sees it, so the bridged cases are the ones that matter.
//!
//! The test plays the guest: it attaches to the tap through `/dev/net/tun`, as
//! the VMM does, and what it writes there is what a guest transmits. Needs
//! `CAP_NET_ADMIN` and `CAP_NET_RAW`, which a user + network namespace grants
//! without root and without touching the host's interfaces (sysfs remounted, as
//! for `live_sys`):
//!
//! ```sh
//! unshare --user --map-root-user --net --mount sh -c \
//!   'mount -t sysfs sysfs /sys && cargo test -p banlieue-provider-cloud-hypervisor --test live_arpwatch -- --ignored --test-threads=1'
//! ```
//!
//! `#[ignore]`d, so running it is an explicit request: without the
//! capabilities it fails, it does not pass quietly.

#![deny(clippy::undocumented_unsafe_blocks)]

use banlieue_provider_cloud_hypervisor::{arpwatch::Watchers, sys};
use std::fs::File;
use std::io::Write as _;
use std::net::Ipv4Addr;
use std::os::fd::{AsRawFd, OwnedFd};
use std::time::{Duration, Instant};

const GUEST_MAC: [u8; 6] = [0x02, 0x7d, 0x4e, 0x2a, 0x9c, 0x00];
const GUEST: &str = "02:7d:4e:2a:9c:00";
const ROUTER_MAC: [u8; 6] = [0x02, 0x00, 0x5e, 0x00, 0x00, 0x01];
const OTHER_MAC: [u8; 6] = [0x02, 0x7d, 0x4e, 0x2a, 0x9c, 0x01];

/// `SIOCBRADDBR` from `<linux/sockios.h>`: create a bridge. Test-only; the
/// provider never creates bridges (the host owner does, see the guide).
const SIOCBRADDBR: libc::c_ulong = 0x89a0;

/// A bridge, up, as the host owner would have made it.
fn bridge(name: &str) {
    let sock = std::net::UdpSocket::bind("127.0.0.1:0").expect("socket");
    let c = std::ffi::CString::new(name).unwrap();
    // SAFETY: `sock` is a live socket; SIOCBRADDBR takes a pointer to a
    // NUL-terminated name, and `c` is one, alive for the call.
    // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
    let rc = unsafe { libc::ioctl(sock.as_raw_fd(), SIOCBRADDBR, c.as_ptr()) };
    assert_eq!(rc, 0, "SIOCBRADDBR: {}", std::io::Error::last_os_error());
    sys::set_link_up(name).expect("bridge up");
}

fn arp(src: [u8; 6], spa: [u8; 4], tpa: [u8; 4]) -> Vec<u8> {
    let mut f = vec![0xff; 6];
    f.extend_from_slice(&src);
    f.extend_from_slice(&[0x08, 0x06, 0x00, 0x01, 0x08, 0x00, 6, 4, 0x00, 0x01]);
    f.extend_from_slice(&src);
    f.extend_from_slice(&spa);
    f.extend_from_slice(&[0; 6]);
    f.extend_from_slice(&tpa);
    f.resize(60, 0);
    f
}

/// An IPv4 frame from the guest: not ARP, whatever it carries.
fn ipv4(src: [u8; 6]) -> Vec<u8> {
    let mut f = vec![0xff; 6];
    f.extend_from_slice(&src);
    f.extend_from_slice(&[0x08, 0x00]);
    f.resize(60, 0x45);
    f
}

/// A tap brought up, with the guest's end attached through `/dev/net/tun`.
fn tap_with_guest(name: &str) -> File {
    sys::set_link_up("lo").unwrap();
    sys::create_persistent_tap(name, Some(sys::effective_uid())).expect("create tap");
    sys::set_link_up(name).expect("tap up");
    let guest = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/net/tun")
        .unwrap();
    // SAFETY: `ifreq` is plain old data (arrays and a union of integers,
    // pointers and sockaddrs); all-zero is a valid value of every field.
    // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
    let mut req: libc::ifreq = unsafe { std::mem::zeroed() };
    assert!(name.len() < libc::IFNAMSIZ, "name must leave room for NUL");
    for (d, s) in req.ifr_name.iter_mut().zip(name.bytes()) {
        *d = s as libc::c_char;
    }
    req.ifr_ifru.ifru_flags = (libc::IFF_TAP | libc::IFF_NO_PI) as libc::c_short;
    // SAFETY: `guest` is an open /dev/net/tun; TUNSETIFF takes a pointer to a
    // `struct ifreq`, and `req` is one we own exclusively for the call.
    // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
    let rc = unsafe { libc::ioctl(guest.as_raw_fd(), libc::TUNSETIFF, &raw mut req) };
    assert_eq!(rc, 0, "attach: {}", std::io::Error::last_os_error());
    guest
}

/// Every frame queued on `sock` within `wait`.
fn drain(sock: &OwnedFd, wait: Duration) -> Vec<Vec<u8>> {
    let mut frames = Vec::new();
    let deadline = Instant::now() + wait;
    let mut buf = [0_u8; 256];
    while Instant::now() < deadline {
        match rustix::net::recv(sock, &mut buf, rustix::net::RecvFlags::empty()) {
            Ok((n, _)) => frames.push(buf[..n].to_vec()),
            Err(e) if e == rustix::io::Errno::AGAIN => {
                std::thread::sleep(Duration::from_millis(10))
            }
            Err(e) => panic!("recv: {e}"),
        }
    }
    frames
}

/// Every frame the guest's end of the tap receives within `wait`.
fn guest_reads(guest: &File, wait: Duration) -> Vec<Vec<u8>> {
    rustix::fs::fcntl_setfl(
        guest,
        rustix::fs::OFlags::NONBLOCK | rustix::fs::OFlags::RDWR,
    )
    .unwrap();
    let mut frames = Vec::new();
    let deadline = Instant::now() + wait;
    let mut buf = [0_u8; 2048];
    while Instant::now() < deadline {
        match rustix::io::read(guest, &mut buf) {
            Ok(n) => frames.push(buf[..n].to_vec()),
            Err(e) if e == rustix::io::Errno::AGAIN => {
                std::thread::sleep(Duration::from_millis(10))
            }
            Err(e) => panic!("read: {e}"),
        }
    }
    frames
}

/// Send `frame` out of interface `name` from the host, toward its guest.
fn host_sends(name: &str, frame: &[u8]) {
    let sock = rustix::net::socket(
        rustix::net::AddressFamily::PACKET,
        rustix::net::SocketType::RAW,
        None,
    )
    .unwrap();
    let index = rustix::net::netdevice::name_to_index(&sock, name).unwrap();
    let addr = libc::sockaddr_ll {
        sll_family: libc::AF_PACKET as u16,
        sll_protocol: (libc::ETH_P_ARP as u16).to_be(),
        sll_ifindex: index as i32,
        sll_hatype: 0,
        sll_pkttype: 0,
        sll_halen: 6,
        sll_addr: [0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0, 0],
    };
    // SAFETY: `sock` is a live AF_PACKET socket; the pointers and lengths
    // describe `frame` and `addr`, both alive for the call, read only.
    // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
    let rc = unsafe {
        libc::sendto(
            sock.as_raw_fd(),
            frame.as_ptr().cast(),
            frame.len(),
            0,
            std::ptr::from_ref(&addr).cast(),
            std::mem::size_of::<libc::sockaddr_ll>() as libc::socklen_t,
        )
    };
    assert!(rc >= 0, "sendto: {}", std::io::Error::last_os_error());
}

/// The guest on `tap` transmits an IPv4 frame and one ARP request; the guest
/// on `other_tap` transmits an ARP request from another MAC; the host sends an
/// ARP toward the first guest. The socket on `tap` must queue the first
/// guest's ARP and nothing else. On a bridge, the other guest's broadcast is
/// also forwarded out of `tap` toward the first guest, and must not be heard.
fn hears_only_its_guests_arp(tap: &str, other_tap: &str, bridged: Option<&str>) {
    let mut guest = tap_with_guest(tap);
    let mut other_guest = tap_with_guest(other_tap);
    if let Some(br) = bridged {
        bridge(br);
        sys::add_to_bridge(br, tap).expect("join the bridge");
        sys::add_to_bridge(br, other_tap).expect("join the bridge");
    }
    let sock = sys::open_arp_socket(tap).expect("open the ARP socket");

    let gateway_request = arp(GUEST_MAC, [198, 51, 100, 23], [198, 51, 100, 1]);
    guest.write_all(&ipv4(GUEST_MAC)).unwrap();
    guest.write_all(&gateway_request).unwrap();
    let other_request = arp(OTHER_MAC, [198, 51, 100, 99], [198, 51, 100, 1]);
    other_guest.write_all(&other_request).unwrap();
    let toward_guest = arp(ROUTER_MAC, [198, 51, 100, 1], [198, 51, 100, 23]);
    host_sends(tap, &toward_guest);
    // The host's frame really went out: the guest received it (and, bridged,
    // so did the other guest's broadcast). Without this the assertion below
    // could pass on a frame that was never sent.
    let received = guest_reads(&guest, Duration::from_millis(300));
    assert!(
        received.contains(&toward_guest),
        "the guest received the host's ARP"
    );
    if bridged.is_some() {
        assert!(
            received.contains(&other_request),
            "the bridge forwarded the other guest's ARP to this guest"
        );
    }

    let frames = drain(&sock, Duration::from_millis(300));
    assert_eq!(
        frames,
        vec![gateway_request],
        "only the guest's own ARP on this tap: not IPv4, not another tap, not what goes toward the guest"
    );
    assert_eq!(
        banlieue_provider_cloud_hypervisor::neigh::arp_sender(&frames[0], &GUEST_MAC),
        Some(Ipv4Addr::new(198, 51, 100, 23))
    );

    drop((guest, other_guest, sock));
    sys::delete_persistent_tap(tap).unwrap();
    sys::delete_persistent_tap(other_tap).unwrap();
    // The bridge stays: it is up, so SIOCBRDELBR would refuse it, and it
    // goes with the namespace.
}

#[test]
#[ignore = "needs CAP_NET_ADMIN, CAP_NET_RAW and a fresh sysfs: see the module docs"]
fn the_socket_hears_only_the_arp_its_guest_transmits() {
    hears_only_its_guests_arp("bchtestarp0", "bchtestarp1", None);
}

#[test]
#[ignore = "needs CAP_NET_ADMIN, CAP_NET_RAW and a fresh sysfs: see the module docs"]
fn on_a_bridge_port_the_socket_still_hears_its_guests_arp() {
    hears_only_its_guests_arp("bchtestarp3", "bchtestarp4", Some("bchtestarpbr"));
}

#[test]
#[ignore = "needs CAP_NET_ADMIN, CAP_NET_RAW and a fresh sysfs: see the module docs"]
fn the_watcher_learns_the_address_a_guest_announces_on_a_bridge_port() {
    const TAP: &str = "bchtestarp2";
    const BRIDGE: &str = "bchtestarpbr2";
    let mut guest = tap_with_guest(TAP);
    bridge(BRIDGE);
    sys::add_to_bridge(BRIDGE, TAP).expect("join the bridge");
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let watchers = Watchers::default();
        watchers.ensure(TAP, GUEST).expect("watch");
        assert!(watchers.is_watching(TAP));
        // DHCP first probes with no address, then asks for its gateway.
        guest
            .write_all(&arp(GUEST_MAC, [0, 0, 0, 0], [198, 51, 100, 23]))
            .unwrap();
        guest
            .write_all(&arp(GUEST_MAC, [198, 51, 100, 23], [198, 51, 100, 1]))
            .unwrap();
        let heard = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let a = watchers.addresses(TAP);
                if !a.is_empty() {
                    return a;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("heard within 5s");
        assert_eq!(heard, vec![Ipv4Addr::new(198, 51, 100, 23)]);
        watchers.stop(TAP);
    });
    drop(guest);
    sys::delete_persistent_tap(TAP).unwrap();
}
