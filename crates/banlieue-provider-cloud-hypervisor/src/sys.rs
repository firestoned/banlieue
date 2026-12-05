// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! The few syscalls the provider needs that `std` does not wrap: tap devices,
//! bridge membership, link state and reflink copies.
//!
//! The crate root denies `unsafe`; this module is the one exception, with
//! exactly six blocks: `ioctl_ifreq` and `ioctl_tun_int`; `extents`, the
//! `FS_IOC_FIEMAP` read of a disk's extents for a move's delta (ADR-0127), which
//! `rustix` does not wrap, into a fixed-layout buffer; and, for the packet
//! socket that hears a guest's ARP on its tap (ADR-0179), `attach_arp_filter`,
//! which installs a constant classic BPF program `rustix` does not wrap,
//! `bind_packet`, which `rustix` cannot express (it has no link-layer
//! address), and `async_reader`, which hands that socket to tokio (whose safe
//! constructor is deprecated as unsound). The ioctls and the bind take their
//! request or protocol from a closed enum, so no caller can pair one with the
//! wrong kind of argument; the filter is a constant; `async_reader` takes only
//! an `OwnedFd`. Everything else
//! goes through `rustix`'s safe wrappers (sockets, interface index, reflink,
//! ids).
//! Tap devices are created with the tun ioctls rather than `rtnetlink`
//! (ADR-0063 Decision 4 named rtnetlink): Linux has no netlink call that
//! creates a tap, and bridge membership and link state are one ioctl each.
//! No new dependency, and nothing here runs a subprocess.

// The one module allowed `unsafe` (the crate root denies it). Six blocks:
// two `ioctl` calls and one `bind`, each taking its request or protocol from a
// closed enum below, so none can be paired with the wrong kind of argument;
// the FIEMAP `ioctl`, whose request is a constant and whose buffer has an
// asserted layout; the `SO_ATTACH_FILTER` of a constant program; and the tokio
// registration of an `OwnedFd`.
#![allow(unsafe_code)]

use rustix::net::{AddressFamily, SocketFlags, SocketType};
use std::fs::{File, OpenOptions};
use std::io;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

/// Where the tun/tap clone device lives.
const TUN_DEVICE: &str = "/dev/net/tun";
/// `SIOCBRADDIF` from `<linux/sockios.h>`; `libc` does not export it.
const SIOCBRADDIF: libc::c_ulong = 0x89a2;
/// Sequence number of the one request each netlink socket carries.
const NETLINK_SEQUENCE: u32 = 1;
/// Room for the kernel's acknowledgement (an `NLMSG_ERROR` is 36 bytes).
const NETLINK_REPLY_BYTES: usize = 256;
/// Where the kernel lists network interfaces.
const SYS_CLASS_NET: &str = "/sys/class/net";
/// Bytes of `struct ifreq` after the name: the size of its union.
const IFREQ_DATA_LEN: usize = std::mem::size_of::<libc::ifreq>() - libc::IFNAMSIZ;

/// `struct ifreq`, spelled so it can be built and read without `unsafe`: the
/// name, then the union as plain bytes. Only the members this module uses
/// are read or written, each at offset 0 of the union, as the kernel lays
/// them out.
#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) struct IfReq {
    pub(crate) name: [u8; libc::IFNAMSIZ],
    pub(crate) data: [u8; IFREQ_DATA_LEN],
    // `libc::ifreq`'s union holds pointers and a `sockaddr`, so it is
    // pointer-aligned; this zero-sized field gives ours the same alignment.
    _align: [usize; 0],
}

// The kernel copies exactly `sizeof(struct ifreq)` through the pointer.
const _: () = assert!(std::mem::size_of::<IfReq>() == std::mem::size_of::<libc::ifreq>());
const _: () = assert!(std::mem::align_of::<IfReq>() == std::mem::align_of::<libc::ifreq>());

impl IfReq {
    /// `ifr_flags` (a `short`).
    pub(crate) fn flags(&self) -> i16 {
        i16::from_ne_bytes([self.data[0], self.data[1]])
    }
    pub(crate) fn set_flags(&mut self, flags: i16) {
        self.data[..2].copy_from_slice(&flags.to_ne_bytes());
    }
    /// `ifr_ifindex` (an `int`).
    pub(crate) fn set_ifindex(&mut self, index: i32) {
        self.data[..4].copy_from_slice(&index.to_ne_bytes());
    }
    /// `ifr_hwaddr` (a `struct sockaddr`): its family, then the address in `sa_data`.
    pub(crate) fn hw_addr(&self) -> [u8; 6] {
        let mut mac = [0u8; 6];
        mac.copy_from_slice(&self.data[2..8]);
        mac
    }
    pub(crate) fn set_hw_addr(&mut self, mac: [u8; 6]) {
        self.data[..2].copy_from_slice(&libc::ARPHRD_ETHER.to_ne_bytes());
        self.data[2..8].copy_from_slice(&mac);
    }
}

/// The ioctls that take a `struct ifreq *`. Closed: nothing else can be
/// issued through [`ioctl_ifreq`].
#[derive(Clone, Copy, Debug)]
enum IfreqIoctl {
    /// Attach a tun fd to (or create) the named tap.
    TunSetIff,
    /// Read `ifr_flags`.
    GetFlags,
    /// Write `ifr_flags`.
    SetFlags,
    /// Enslave the interface `ifr_ifindex` to the named bridge.
    BridgeAddIf,
    /// Read `ifr_hwaddr`.
    GetHwAddr,
    /// Write `ifr_hwaddr`.
    SetHwAddr,
}

impl IfreqIoctl {
    fn request(self) -> libc::c_ulong {
        match self {
            Self::TunSetIff => libc::TUNSETIFF,
            Self::GetFlags => libc::SIOCGIFFLAGS,
            Self::SetFlags => libc::SIOCSIFFLAGS,
            Self::BridgeAddIf => SIOCBRADDIF,
            Self::GetHwAddr => libc::SIOCGIFHWADDR,
            Self::SetHwAddr => libc::SIOCSIFHWADDR,
        }
    }
}

/// The tun ioctls that take a plain integer. Closed, as above.
#[derive(Clone, Copy, Debug)]
enum TunIntIoctl {
    /// Give the tap to this uid, so an unprivileged VMM can open it.
    Owner(u32),
    /// Keep the tap after the last fd closes (or stop keeping it).
    Persist(bool),
}

fn ioctl_ifreq(fd: BorrowedFd<'_>, op: IfreqIoctl, req: &mut IfReq) -> io::Result<()> {
    // SAFETY: `fd` is a live descriptor for the duration of the borrow.
    // Every request in `IfreqIoctl` takes a `struct ifreq *`, and `req` is an
    // exclusively borrowed `IfReq` whose size and alignment are asserted
    // equal to the kernel's, so the kernel reads and writes only memory we
    // own. Any byte pattern is a valid `IfReq`.
    // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
    let rc = unsafe { libc::ioctl(fd.as_raw_fd(), op.request(), std::ptr::from_mut(req)) };
    if rc < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn ioctl_tun_int(tun: &File, op: TunIntIoctl) -> io::Result<()> {
    let (request, value) = match op {
        TunIntIoctl::Owner(uid) => (libc::TUNSETOWNER, libc::c_ulong::from(uid)),
        TunIntIoctl::Persist(on) => (libc::TUNSETPERSIST, libc::c_ulong::from(on)),
    };
    // SAFETY: `tun` is an open `/dev/net/tun` file attached to a tap. Both
    // requests in `TunIntIoctl` take their argument by value, not as a
    // pointer, so no memory of ours is read or written.
    // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
    let rc = unsafe { libc::ioctl(tun.as_raw_fd(), request, value) };
    if rc < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Whether `name` is a name the kernel accepts for a network interface
/// (`dev_valid_name`): 1 to 15 bytes, not `.` or `..`, and no `/`, `:`,
/// whitespace or NUL. Everything here checks this before a syscall or a
/// sysfs path, so a name can never climb out of `/sys/class/net`.
#[must_use]
pub fn valid_ifname(name: &str) -> bool {
    !name.is_empty()
        && name.len() < libc::IFNAMSIZ
        && name != "."
        && name != ".."
        && name
            .bytes()
            .all(|b| b.is_ascii_graphic() && b != b'/' && b != b':')
}

/// An `ifreq` with `name` filled in, or `InvalidInput` if it is not a valid
/// interface name.
pub(crate) fn ifreq_named(name: &str) -> io::Result<IfReq> {
    if !valid_ifname(name) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{name:?} is not a valid interface name"),
        ));
    }
    let mut req = IfReq {
        name: [0; libc::IFNAMSIZ],
        data: [0; IFREQ_DATA_LEN],
        _align: [],
    };
    // Shorter than IFNAMSIZ, so the trailing NUL stays.
    req.name[..name.len()].copy_from_slice(name.as_bytes());
    Ok(req)
}

/// Open `/dev/net/tun` and attach it to the tap called `name`, creating it
/// if absent. The returned file keeps the attachment until dropped.
fn attach_tap(name: &str) -> io::Result<File> {
    let tun = OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_CLOEXEC)
        .open(TUN_DEVICE)?;
    let mut req = ifreq_named(name)?;
    let flags = libc::IFF_TAP | libc::IFF_NO_PI;
    req.set_flags(i16::try_from(flags).map_err(|_| io::Error::other("tun flags overflow"))?);
    ioctl_ifreq(tun.as_fd(), IfreqIoctl::TunSetIff, &mut req)?;
    Ok(tun)
}

/// Create a persistent tap called `name`, owned by `owner_uid` so an
/// unprivileged VMM running as that uid can open it (ADR-0063 Decision 4).
///
/// # Errors
/// The OS error, typically `EPERM` without `CAP_NET_ADMIN`.
pub fn create_persistent_tap(name: &str, owner_uid: Option<u32>) -> io::Result<()> {
    let tun = attach_tap(name)?;
    if let Some(uid) = owner_uid {
        ioctl_tun_int(&tun, TunIntIoctl::Owner(uid))?;
    }
    ioctl_tun_int(&tun, TunIntIoctl::Persist(true))
}

/// Make sure the tap `name` exists, is on `bridge` and is up — the one call
/// a reconcile pass makes, every pass.
///
/// Creates it (owned by `owner_uid`) only when absent. An existing tap is
/// never attached to: the VMM holds its only queue, so attaching would fail
/// with `EBUSY` (and must not take the queue away if it could). The bridge
/// and link state are repaired without attaching.
///
/// # Errors
/// The OS error from creating, enslaving or bringing it up.
pub fn ensure_tap(name: &str, owner_uid: Option<u32>, bridge: &str) -> io::Result<()> {
    ensure_tap_isolated(name, owner_uid, bridge, false)
}

/// [`ensure_tap`], and when `isolate` the port is also put in kernel port
/// isolation (ADR-0144 Decision 3), every pass: a tap that exists without it
/// is fixed. Isolation is set after the tap is on the bridge (the kernel
/// refuses it on anything else) and before it is brought up, so the port
/// never forwards a frame un-isolated. Not isolating leaves the port alone.
///
/// # Errors
/// As [`ensure_tap`], or the error from [`isolate_port`].
pub fn ensure_tap_isolated(
    name: &str,
    owner_uid: Option<u32>,
    bridge: &str,
    isolate: bool,
) -> io::Result<()> {
    if !interface_exists(name) {
        create_persistent_tap(name, owner_uid)?;
    }
    add_to_bridge(bridge, name)?;
    if isolate {
        isolate_port(name)?;
    }
    set_link_up(name)
}

/// Put the bridge port `name` in kernel port isolation: an isolated port
/// exchanges frames only with non-isolated ports. An `RTM_SETLINK` request
/// with `IFLA_BRPORT_ISOLATED`, so it works with `/sys` read-only and needs
/// only `CAP_NET_ADMIN`. Already isolated is success.
///
/// # Errors
/// `InvalidInput` for an invalid name, `NotFound` if the interface does not
/// exist, `InvalidInput` if it is not on a bridge (as the kernel would
/// refuse), or the OS error from the kernel (`EOPNOTSUPP` on a kernel
/// without the feature).
pub fn isolate_port(name: &str) -> io::Result<()> {
    if !valid_ifname(name) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{name:?} is not a valid interface name"),
        ));
    }
    if master_of(name).is_none() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{name:?} is not a bridge port"),
        ));
    }
    let probe = control_socket()?;
    let index = rustix::net::netdevice::name_to_index(&probe, name).map_err(|e| {
        io::Error::new(
            io::ErrorKind::NotFound,
            format!("interface {name:?} not found: {e}"),
        )
    })?;
    let index = i32::try_from(index)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "interface index overflow"))?;
    let sock = rustix::net::socket_with(
        AddressFamily::NETLINK,
        SocketType::RAW,
        SocketFlags::CLOEXEC,
        None, // NETLINK_ROUTE
    )?;
    let request = crate::netlink::set_port_isolated(NETLINK_SEQUENCE, index, true);
    rustix::net::send(&sock, &request, rustix::net::SendFlags::empty())?;
    let mut reply = [0u8; NETLINK_REPLY_BYTES];
    let (read, _) = rustix::net::recv(&sock, &mut reply, rustix::net::RecvFlags::empty())?;
    crate::netlink::parse_ack(&reply[..read.min(NETLINK_REPLY_BYTES)])
}

/// Delete the persistent tap called `name`. Absent is success.
///
/// # Errors
/// The OS error from clearing persistence.
pub fn delete_persistent_tap(name: &str) -> io::Result<()> {
    if !interface_exists(name) {
        return Ok(());
    }
    let tun = attach_tap(name)?;
    ioctl_tun_int(&tun, TunIntIoctl::Persist(false))
}

/// A packet socket that receives the ARP frames the guest on tap `name`
/// transmits, and nothing else (ADR-0179 Decision 1). Nonblocking, for an
/// async reader.
///
/// The provider's taps are bridge ports, and a frame a bridge port receives
/// is consumed by the bridge (its `rx_handler`) before any socket bound to one
/// protocol on that port is handed it. Only `ETH_P_ALL` sockets see it, so the
/// socket is bound to `ETH_P_ALL` and narrowed in the kernel by
/// [`ARP_FILTER`]: ARP only, and never `PACKET_OUTGOING`, which on a tap is
/// what goes toward the guest (from the host, or forwarded by the bridge from
/// another port). What is left is the ARP the guest itself transmits.
///
/// Order matters: the socket is created with protocol 0, which receives
/// nothing; the filter is attached; only then is it bound to the tap's index,
/// so no unfiltered frame, and none from another interface, is ever queued.
/// `live_arpwatch` proves it on a lone tap and on a bridge port. It is read,
/// never written. Needs `CAP_NET_RAW`.
///
/// # Errors
/// `InvalidInput` for an invalid name, `NotFound` if the interface does not
/// exist, or the OS error (`EPERM` without `CAP_NET_RAW`).
pub fn open_arp_socket(name: &str) -> io::Result<OwnedFd> {
    if !valid_ifname(name) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{name:?} is not a valid interface name"),
        ));
    }
    let sock = rustix::net::socket_with(
        AddressFamily::PACKET,
        SocketType::RAW,
        SocketFlags::CLOEXEC | SocketFlags::NONBLOCK,
        None, // protocol 0: nothing is received until the bind below
    )?;
    let index = rustix::net::netdevice::name_to_index(&sock, name).map_err(|e| {
        io::Error::new(
            io::ErrorKind::NotFound,
            format!("interface {name:?} not found: {e}"),
        )
    })?;
    let index = i32::try_from(index)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "interface index overflow"))?;
    attach_arp_filter(sock.as_fd())?;
    bind_packet(sock.as_fd(), index, PacketProtocol::All)?;
    Ok(sock)
}

/// The protocols a packet socket here is bound to. Closed.
#[derive(Clone, Copy, Debug)]
enum PacketProtocol {
    /// `ETH_P_ALL`: every frame, as the kernel hands it to taps before a
    /// bridge port's `rx_handler`. Only ever bound after [`ARP_FILTER`].
    All,
}

impl PacketProtocol {
    /// The protocol as `sll_protocol` wants it: network byte order.
    fn network_order(self) -> u16 {
        match self {
            Self::All => u16::try_from(libc::ETH_P_ALL).unwrap_or(0x0003).to_be(),
        }
    }
}

/// `SKF_AD_OFF + SKF_AD_PKTTYPE` (`<linux/filter.h>`): a classic BPF load from
/// this offset reads the frame's `pkttype`, not its bytes.
const SKF_AD_PKTTYPE: u32 = 0xffff_f000 + 4;
/// `PACKET_OUTGOING` (`<linux/if_packet.h>`): a frame this host transmits.
const PACKET_OUTGOING: u32 = 4;
/// The EtherType for ARP.
const ETHERTYPE_ARP: u32 = 0x0806;
/// What the filter keeps of a frame it accepts: all of it. An ARP frame is 42
/// bytes; this is the kernel's usual "whole packet".
const ARP_FILTER_KEEP: u32 = 0x0004_0000;

/// One classic BPF instruction, `struct sock_filter`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Bpf {
    code: u16,
    jt: u8,
    jf: u8,
    k: u32,
}

/// One instruction, as `BPF_STMT` / `BPF_JUMP` write it in C.
const fn bpf(code: u16, jt: u8, jf: u8, k: u32) -> Bpf {
    Bpf { code, jt, jf, k }
}

/// `BPF_LD | BPF_H | BPF_ABS`: load the 16-bit word at `k`.
const BPF_LDH_ABS: u16 = 0x28;
/// `BPF_LD | BPF_W | BPF_ABS`: load the 32-bit word at `k` (or an ancillary
/// value, for `k` at or above `SKF_AD_OFF`).
const BPF_LD_ABS: u16 = 0x20;
/// `BPF_JMP | BPF_JEQ | BPF_K`: if A == k skip `jt`, else skip `jf`.
const BPF_JEQ_K: u16 = 0x15;
/// `BPF_RET | BPF_K`: accept `k` bytes of the frame (0 drops it).
const BPF_RET_K: u16 = 0x06;

/// The kernel-side filter on the ARP socket: keep an ARP frame unless it is
/// outgoing; drop everything else. Constant, so the program is reviewed here
/// once and cannot be built from input.
const ARP_FILTER: [Bpf; 6] = [
    // 0: A = EtherType
    bpf(BPF_LDH_ABS, 0, 0, 12),
    // 1: ARP? go on : drop
    bpf(BPF_JEQ_K, 0, 3, ETHERTYPE_ARP),
    // 2: A = pkttype
    bpf(BPF_LD_ABS, 0, 0, SKF_AD_PKTTYPE),
    // 3: outgoing (toward the guest)? drop : keep
    bpf(BPF_JEQ_K, 1, 0, PACKET_OUTGOING),
    // 4: keep
    bpf(BPF_RET_K, 0, 0, ARP_FILTER_KEEP),
    // 5: drop
    bpf(BPF_RET_K, 0, 0, 0),
];

/// Attach [`ARP_FILTER`] to `fd` (`SO_ATTACH_FILTER`). The socket never
/// leaves this process and nothing here detaches it.
fn attach_arp_filter(fd: BorrowedFd<'_>) -> io::Result<()> {
    let mut program = ARP_FILTER.map(|i| libc::sock_filter {
        code: i.code,
        jt: i.jt,
        jf: i.jf,
        k: i.k,
    });
    let prog = libc::sock_fprog {
        len: libc::c_ushort::try_from(program.len())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "filter length overflow"))?,
        filter: program.as_mut_ptr(),
    };
    let len = libc::socklen_t::try_from(std::mem::size_of::<libc::sock_fprog>())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "option length overflow"))?;
    // SAFETY: `fd` is a live socket for the duration of the borrow.
    // SO_ATTACH_FILTER reads a `struct sock_fprog` whose `filter` points at
    // `len` `struct sock_filter`s; `prog` is one, and `program` (its target,
    // exactly `prog.len` entries) and `prog` both live on this frame past the
    // call. The kernel copies the program and only reads both.
    // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
    let rc = unsafe {
        libc::setsockopt(
            fd.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_ATTACH_FILTER,
            std::ptr::from_ref(&prog).cast::<libc::c_void>(),
            len,
        )
    };
    if rc < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn bind_packet(fd: BorrowedFd<'_>, ifindex: i32, protocol: PacketProtocol) -> io::Result<()> {
    let family = libc::c_ushort::try_from(libc::AF_PACKET)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "AF_PACKET overflow"))?;
    let addr = libc::sockaddr_ll {
        sll_family: family,
        sll_protocol: protocol.network_order(),
        sll_ifindex: ifindex,
        sll_hatype: 0,
        sll_pkttype: 0,
        sll_halen: 0,
        sll_addr: [0; 8],
    };
    let len = libc::socklen_t::try_from(std::mem::size_of::<libc::sockaddr_ll>())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "address length overflow"))?;
    // SAFETY: `fd` is a live descriptor for the duration of the borrow, and it
    // is an `AF_PACKET` socket (`open_arp_socket` is the only caller), for
    // which the kernel reads a `struct sockaddr_ll`. The pointer and length
    // describe `addr`, a fully initialised `sockaddr_ll` on this stack frame
    // that outlives the call; the kernel only reads it.
    // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
    let rc = unsafe {
        libc::bind(
            fd.as_raw_fd(),
            std::ptr::from_ref(&addr).cast::<libc::sockaddr>(),
            len,
        )
    };
    if rc < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Register `fd`, a nonblocking socket this process owns, with the tokio
/// reactor for reads, taking ownership of it.
///
/// # Errors
/// The reactor's error. Panics outside a tokio runtime, as tokio does.
pub fn async_reader(fd: OwnedFd) -> io::Result<tokio::io::unix::AsyncFd<OwnedFd>> {
    // SAFETY: tokio requires the descriptor to stay open and to refer to the
    // same file description for the `AsyncFd`'s lifetime. `fd` is an
    // `OwnedFd`: it owns a valid open descriptor, its `as_raw_fd` never
    // changes, and the `AsyncFd` takes it by value, so nothing else can close
    // or replace it while registered.
    // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
    let registered = unsafe {
        tokio::io::unix::AsyncFd::register_with_interest(fd, tokio::io::Interest::READABLE)
    };
    Ok(registered?)
}

/// A datagram socket, the handle `SIOC*` interface ioctls are issued on.
fn control_socket() -> io::Result<OwnedFd> {
    Ok(rustix::net::socket_with(
        AddressFamily::INET,
        SocketType::DGRAM,
        SocketFlags::CLOEXEC,
        None,
    )?)
}

/// Bring the interface `name` up.
///
/// # Errors
/// The OS error from reading or setting the flags.
pub fn set_link_up(name: &str) -> io::Result<()> {
    let sock = control_socket()?;
    let mut req = ifreq_named(name)?;
    ioctl_ifreq(sock.as_fd(), IfreqIoctl::GetFlags, &mut req)?;
    let up = i16::try_from(libc::IFF_UP).map_err(|_| io::Error::other("IFF_UP overflow"))?;
    req.set_flags(req.flags() | up);
    ioctl_ifreq(sock.as_fd(), IfreqIoctl::SetFlags, &mut req)
}

/// The interface's hardware address.
///
/// # Errors
/// The OS error, or `InvalidInput` for an invalid name.
pub fn hw_addr(name: &str) -> io::Result<[u8; 6]> {
    let sock = control_socket()?;
    let mut req = ifreq_named(name)?;
    ioctl_ifreq(sock.as_fd(), IfreqIoctl::GetHwAddr, &mut req)?;
    Ok(req.hw_addr())
}

/// Give the interface the hardware address `mac` (`CAP_NET_ADMIN`). Already that address is
/// success, without the privileged call. A move's destination gives each of its guest's taps
/// the source tap's address, which the guest's unprivileged VMM restores and cannot set
/// (ADR-0127).
///
/// # Errors
/// The OS error, or `InvalidInput` for an invalid name or a multicast address.
pub fn set_hw_addr(name: &str, mac: [u8; 6]) -> io::Result<()> {
    if mac[0] & 1 == 1 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "a multicast address is not an interface address",
        ));
    }
    if hw_addr(name)? == mac {
        return Ok(());
    }
    let sock = control_socket()?;
    let mut req = ifreq_named(name)?;
    req.set_hw_addr(mac);
    ioctl_ifreq(sock.as_fd(), IfreqIoctl::SetHwAddr, &mut req)
}

/// Enslave `port` to the Linux bridge `bridge`. Already a member is success.
///
/// # Errors
/// The OS error, `InvalidInput` for an invalid name, or `NotFound` if
/// `port` does not exist.
pub fn add_to_bridge(bridge: &str, port: &str) -> io::Result<()> {
    if master_of(port).as_deref() == Some(bridge) {
        return Ok(());
    }
    if !valid_ifname(port) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{port:?} is not a valid interface name"),
        ));
    }
    let sock = control_socket()?;
    let index = rustix::net::netdevice::name_to_index(&sock, port).map_err(|e| {
        io::Error::new(
            io::ErrorKind::NotFound,
            format!("interface {port:?} not found: {e}"),
        )
    })?;
    let mut req = ifreq_named(bridge)?;
    req.set_ifindex(
        i32::try_from(index)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "interface index overflow"))?,
    );
    ioctl_ifreq(sock.as_fd(), IfreqIoctl::BridgeAddIf, &mut req)
}

/// Whether an interface called `name` exists.
#[must_use]
pub fn interface_exists(name: &str) -> bool {
    valid_ifname(name) && Path::new(SYS_CLASS_NET).join(name).exists()
}

/// The bridge `name` is enslaved to, if any.
#[must_use]
pub fn master_of(name: &str) -> Option<String> {
    if !valid_ifname(name) {
        return None;
    }
    let link = std::fs::read_link(Path::new(SYS_CLASS_NET).join(name).join("master")).ok()?;
    link.file_name()?.to_str().map(str::to_string)
}

/// Copy `src` to a new file `dst` as a reflink (shared extents) if the
/// filesystem supports it, else as a regular copy, and return the open
/// destination.
///
/// `dst` is created `O_CREAT|O_EXCL` (which never follows a symlink) and the
/// fallback copy goes into that same open file, never back through the
/// path: the caller may be working in a directory the guest can write, and
/// the returned handle is what it should keep acting on. The fallback copy
/// keeps the source's holes.
///
/// # Errors
/// `AlreadyExists` if anything, including a symlink, is at `dst`; or the OS
/// error from copying.
pub fn clone_file(src: &Path, dst: &Path) -> io::Result<(File, CloneKind)> {
    let mut from = File::open(src)?;
    let mut to = OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .custom_flags(libc::O_CLOEXEC)
        .open(dst)?;
    if rustix::fs::ioctl_ficlone(&to, &from).is_ok() {
        return Ok((to, CloneKind::Reflink));
    }
    // No reflink support here (EOPNOTSUPP, EXDEV, EINVAL): a copy into the
    // file already open, of the data only, so the source's holes stay holes.
    sparse_copy(&mut from, &mut to)?;
    Ok((to, CloneKind::Copy))
}

/// Copy `from`'s data extents into `to` at the same offsets, and set the
/// length: holes are skipped, not written as zeros. A disk image is mostly
/// holes, and a byte-for-byte copy would allocate all of it.
///
/// `SEEK_DATA`/`SEEK_HOLE` are supported by every filesystem banlieue
/// targets; on one without them the whole file is a single data extent,
/// which is a plain copy.
fn sparse_copy(from: &mut File, to: &mut File) -> io::Result<()> {
    use std::io::{Read, Seek, SeekFrom};
    let len = from.metadata()?.len();
    let mut pos = 0;
    while pos < len {
        let data = match rustix::fs::seek(&*from, rustix::fs::SeekFrom::Data(pos)) {
            Ok(offset) => offset,
            // ENXIO: no data at or after `pos`, only a trailing hole.
            Err(rustix::io::Errno::NXIO) => break,
            Err(e) => return Err(e.into()),
        };
        let hole = rustix::fs::seek(&*from, rustix::fs::SeekFrom::Hole(data))?.min(len);
        from.seek(SeekFrom::Start(data))?;
        to.seek(SeekFrom::Start(data))?;
        io::copy(&mut Read::by_ref(from).take(hole - data), to)?;
        pos = hole;
    }
    to.set_len(len)
}

/// The extents of `file`, as `FS_IOC_FIEMAP` reports them after flushing it (ADR-0127
/// Decision 7): data ranges, with whether each is still shared with a reflink and whether it
/// was ever written.
///
/// # Errors
/// The OS error, for one on a filesystem without FIEMAP (tmpfs).
pub fn extents(file: &File) -> io::Result<Vec<crate::delta::Extent>> {
    let mut out = Vec::new();
    let mut start = 0u64;
    loop {
        let mut map = Box::new(Fiemap {
            start,
            length: u64::MAX - start,
            flags: FIEMAP_FLAG_SYNC,
            mapped_extents: 0,
            extent_count: FIEMAP_BATCH_U32,
            reserved: 0,
            extents: [FiemapExtent::default(); FIEMAP_BATCH],
        });
        // SAFETY: `map` is a `struct fiemap` followed by room for exactly `extent_count`
        // `struct fiemap_extent`s (layout asserted below), which is all the kernel writes; the
        // descriptor is borrowed from `file` for the call's duration.
        let rc = unsafe { libc::ioctl(file.as_raw_fd(), FS_IOC_FIEMAP, &raw mut *map) };
        if rc < 0 {
            return Err(io::Error::last_os_error());
        }
        let mapped = usize::try_from(map.mapped_extents)
            .unwrap_or(FIEMAP_BATCH)
            .min(FIEMAP_BATCH);
        let Some(last) = map.extents[..mapped].last().copied() else {
            break;
        };
        out.extend(map.extents[..mapped].iter().map(|e| crate::delta::Extent {
            offset: e.logical,
            length: e.length,
            shared: e.flags & FIEMAP_EXTENT_SHARED != 0,
            unwritten: e.flags & FIEMAP_EXTENT_UNWRITTEN != 0,
        }));
        if last.flags & FIEMAP_EXTENT_LAST != 0 {
            break;
        }
        start = last.logical.saturating_add(last.length);
    }
    Ok(out)
}

/// `FS_IOC_FIEMAP`: `_IOWR('f', 11, struct fiemap)`.
const FS_IOC_FIEMAP: libc::c_ulong = 0xC020_660B;
/// Flush the file before mapping it, so delayed allocations show.
const FIEMAP_FLAG_SYNC: u32 = 0x1;
/// The last extent of the file.
const FIEMAP_EXTENT_LAST: u32 = 0x1;
/// Allocated but not written: reads as zeros.
const FIEMAP_EXTENT_UNWRITTEN: u32 = 0x800;
/// Shared with another file (a reflink).
const FIEMAP_EXTENT_SHARED: u32 = 0x2000;
/// Extents read per call.
const FIEMAP_BATCH: usize = 256;
#[allow(clippy::cast_possible_truncation)] // 256 fits
const FIEMAP_BATCH_U32: u32 = FIEMAP_BATCH as u32;

/// `struct fiemap_extent`.
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct FiemapExtent {
    logical: u64,
    physical: u64,
    length: u64,
    reserved64: [u64; 2],
    flags: u32,
    reserved: [u32; 3],
}

/// `struct fiemap`, with its flexible array sized to [`FIEMAP_BATCH`].
#[repr(C)]
struct Fiemap {
    start: u64,
    length: u64,
    flags: u32,
    mapped_extents: u32,
    extent_count: u32,
    reserved: u32,
    extents: [FiemapExtent; FIEMAP_BATCH],
}

const _: () = assert!(std::mem::size_of::<FiemapExtent>() == 56);
const _: () = assert!(std::mem::size_of::<Fiemap>() == 32 + 56 * FIEMAP_BATCH);

/// Bytes written to the probe file [`supports_reflink`] clones: one block, so
/// every filesystem that can reflink at all accepts the range.
const REFLINK_PROBE_BYTES: usize = 4096;

/// Whether [`clone_file`] would reflink in `dir`, rather than copy.
///
/// Clones one block between two unnamed files (`O_TMPFILE`), so the probe
/// leaves nothing in `dir` and never touches a guest's disk. A copy is the
/// costly case: the guest boots while the copied data is still dirty in the
/// page cache, and its firmware's first disk flush waits for all of it to
/// reach the disk (roadmap 18, 2026-11-07).
///
/// # Errors
/// The OS error when `dir` cannot hold an unnamed file (missing, not
/// writable, or a filesystem without `O_TMPFILE`): the answer is unknown.
pub fn supports_reflink(dir: &Path) -> io::Result<bool> {
    use std::io::Write;
    let unnamed = || {
        OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_TMPFILE | libc::O_CLOEXEC)
            .open(dir)
    };
    let mut src = unnamed()?;
    src.write_all(&[0u8; REFLINK_PROBE_BYTES])?;
    let dst = unnamed()?;
    Ok(rustix::fs::ioctl_ficlone(&dst, &src).is_ok())
}

/// How [`clone_file`] produced the copy.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CloneKind {
    /// Shared extents; instant, no extra space until written.
    Reflink,
    /// A full copy.
    Copy,
}

/// The provider's effective gid: the group guest sockets and directories are
/// shared with (ADR-0063 Decision 5).
#[must_use]
pub fn effective_gid() -> u32 {
    rustix::process::getegid().as_raw()
}

/// The provider's effective uid.
#[must_use]
pub fn effective_uid() -> u32 {
    rustix::process::geteuid().as_raw()
}

#[cfg(test)]
#[path = "sys_tests.rs"]
mod sys_tests;
