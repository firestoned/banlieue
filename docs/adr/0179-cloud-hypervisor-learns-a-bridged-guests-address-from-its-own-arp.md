<!--
Copyright (c) 2026 Erick Bourgeois, banlieue
SPDX-License-Identifier: Apache-2.0
-->
# 0179: Cloud Hypervisor learns a bridged guest's address from the guest's own ARP on its tap

- **Status:** Accepted
- **Date:** 2026-12-01
- **Deciders:** Erick Bourgeois
- **Amended:** 2026-12-04 (Decisions 1 and 4: the socket is bound to
  `ETH_P_ALL` behind a kernel filter, because a bridge port hands its guest's
  frames to the bridge before any socket bound to `ETH_P_ARP`; see
  *Amendment: bridge ports*)
- **Amends:** [ADR-0062](0062-cloudhypervisormachine-inframachine-contract.md)
  Decision 5 (where a DHCP guest's address comes from) and
  [ADR-0063](0063-cloud-hypervisor-host-supervision.md) Decision 6 (the
  provider's capabilities gain `CAP_NET_RAW`).
- **Related:** Contrasts with [ADR-0123](0123-provider-side-duplicate-address-check.md)
  (Rejected), which would have sent ARP probes. Keeps
  [ADR-0083](0083-block-duplicate-static-address.md)'s rule that ownership never
  comes from a reported address.

## Context

A DHCP guest's address is not known before it boots, and a Cloud Hypervisor guest
has no agent to ask. ADR-0062 Decision 5 reads it from the host's neighbour
table (`/proc/net/arp`) for the NIC's MAC on its bridge. The kernel records a
neighbour only when it talks to it or is asked for its own address.

That holds on a NAT bridge, where the host is the guest's gateway: the guest's
first packet out goes to the host. It fails on a bridged class whose guests take
their address and their gateway from the LAN (a class on a host bridge over the
physical NIC). Such a guest never addresses the host, the host never learns it,
and `status.addresses` stays empty for as long as the guest runs. A consumer
that waits for an address waits forever. quartier, the first such consumer, met
it on its first lab run: its instance sat at `WaitingForAddress` until someone
swept the subnet from the host so that the guest answered the host's ARP.

The guest does announce its address, to the router: every ARP it sends carries
its own IPv4 address as the sender. Those frames cross its tap, which the
provider created and which carries that one guest's traffic and nothing else.

The alternatives, and why not:

- **Sweep the subnet from the host** (what the lab did by hand). Traffic on every
  network banlieue serves, the class's subnet in host config, up to one neighbour
  entry per address (a /22 is about the default `gc_thresh3` of 1024), and the
  costs ADR-0123 rejected an active probe for.
- **The guest reports it**, through vendor-data in the NoCloud seed sending its
  address over the vsock report channel. banlieue would run code in every guest,
  and it depends on what the image carries.
- **Static addresses only** (ADR-0114). Works, and stays available; it is an
  operational answer, not discovery.

## Decision

1. **The provider listens on each NIC's tap for the ARP the guest sends.** One
   packet socket per tap (`AF_PACKET`, `SOCK_RAW`), created with protocol 0, so it
   receives nothing, then bound to the tap's interface index and `ETH_P_ARP`: no
   frame from any other interface reaches it. A socket bound to one protocol is
   handed only the frames its interface receives, which on a tap are the frames
   the guest transmits; what the host sends toward the guest reaches only
   `ETH_P_ALL` sockets. A live test proves both, with a frame the guest is shown
   to receive. (Amended 2026-12-04: on a bridge port that socket hears nothing;
   it is now bound to `ETH_P_ALL` behind a filter, see *Amendment: bridge
   ports*.) It is opened with the tap, before the VMM starts, so the ARP a
   guest sends while it takes its DHCP lease is not missed. It sends nothing.
2. **A frame counts only when it is the guest speaking for itself.** The
   Ethernet source and the ARP sender hardware address are both the NIC's MAC;
   hardware type Ethernet, protocol IPv4, lengths 6 and 4, a request or a reply;
   and the sender address is a unicast IPv4 address (not `0.0.0.0`, an RFC 5227
   probe; not broadcast, multicast or loopback). The sender address is the
   address the guest claims. Each NIC keeps at most four, most recent first,
   without duplicates, so a renumbered guest shows its new address first. They
   live in memory and are dropped when the machine stops.
3. **Status lists the tap's addresses first, then the neighbour table's.** The
   table still applies (a NAT bridge, a guest that has talked to the host). The
   `addressSource` value stays `Neighbour`, so the API does not change; its
   meaning becomes "observed from the guest's own ARP, on its tap or in the
   host's neighbour table". A running guest keeps the addresses the provider last
   published until it observes new ones (as before), so restarting the provider
   does not blank `status.addresses` while a guest is quiet.
4. **The provider gains `CAP_NET_RAW`**, in its unit's `AmbientCapabilities` and
   `CapabilityBoundingSet`. Binding a packet socket to an interface has no safe
   wrapper (`rustix` has no link-layer address), and tokio's safe way to
   register a raw descriptor is deprecated as unsound, so `sys.rs` gains two
   `unsafe` blocks, `bind_packet` and `async_reader`, each with its `SAFETY`
   note, beside the two `ioctl`s. A unit without the capability makes the socket fail
   with `EPERM`; the provider then warns once and keeps today's behaviour (the
   neighbour table alone). Discovery is not a gate, so this is not a permissive
   default: without it, nothing is published, exactly as now.
5. **A new address wakes the machine reconciler**, as the guest's vsock report
   does, so status follows within a pass rather than at the next periodic one;
   at most once per tap every five seconds. A wake reconciles every machine on
   the host, so a guest naming a new address in every frame must not set the
   host's pace: what it names in between is kept, and the periodic pass
   publishes it. Its log line is paced the same way. A guest repeating its
   current address, which is most of its ARP, is not news and wakes nothing.

## Consequences

**A DHCP guest on a bridged class gets an address**, within a pass of its first
ARP, from any image, with no agent, no seed change and no traffic. Consumers no
longer stall at "running, no address".

**The provider holds `CAP_NET_RAW`.** With it a compromised provider can read
frames and send raw frames on every interface of the host, not only its taps.
It already holds `CAP_NET_ADMIN`, with which it can reconfigure interfaces and
bridges, so it could already redirect guest traffic; the new capability adds
passive reading of everything the host sees. The threat model's provider
boundary records it. The code uses the capability only through the one socket
per tap described above.

**The address is the guest's claim.** A guest can put any IPv4 address in its
ARP, and status shows it, exactly as a guest's ARP already fills the neighbour
table. Nothing uses a reported address as ownership (ADR-0083 holds addresses
from what the controller wrote). A frame claiming another NIC's MAC is not
counted, and a frame from another port never reaches this socket.

**IPv4 only.** IPv6 neighbour discovery on the tap is the follow-up, with the
netlink route ADR-0062 left open.

**Not libvirt.** The libvirt provider reads libvirtd's sources, and libvirtd owns
its taps; a libvirt guest on a host bridge keeps its best-effort ARP source.

**Firecracker gets it with the host layer.** `arpwatch` is host-generic, so it
moves with the neighbour table into the shared host library (ADR-0141), and the
Firecracker provider (roadmap 20) observes addresses the same way.

**Unlike ADR-0123's probe**, this sends nothing, makes no machine wait, cannot
be blocked by another host answering, and does not trip ARP inspection.

## Amendment: bridge ports (2026-12-04)

Decision 1 as shipped in v0.7.0 does not work on the taps the provider actually
makes. `sys::ensure_tap` joins every tap to its Network's bridge, and a frame a
bridge port receives is handed to the bridge (the port's `rx_handler`) before
the kernel delivers it to sockets bound to one protocol on that port. Only
`ETH_P_ALL` sockets (`ptype_all`) see it, because they are served first. The
socket bound to `ETH_P_ARP` therefore heard nothing from a bridged guest, and
v0.7.0 and v0.7.1 published no address from the tap. The live test used a lone
tap, which is not how the provider runs one, so it passed.

1. **The socket is bound to `ETH_P_ALL`, narrowed by a classic BPF filter.**
   It is still created with protocol 0, so it receives nothing; the filter is
   attached (`SO_ATTACH_FILTER`); only then is it bound to the tap's index. No
   unfiltered frame and no frame from another interface is ever queued. The
   filter is a constant six-instruction program (`sys.rs::ARP_FILTER`): keep
   the frame if its EtherType is ARP and its `pkttype` is not
   `PACKET_OUTGOING`; drop everything else. On a tap, outgoing is what goes
   toward the guest: from the host, or forwarded by the bridge from another
   port. What is left is the ARP the guest transmits, which is what Decision 1
   asked for. Decision 2's checks still apply to every frame.
2. **Decision 4 gains one `unsafe` block**, `attach_arp_filter`, which passes
   the constant program to `setsockopt` (`rustix` does not wrap it), with its
   `SAFETY` note. The capability does not change: `CAP_NET_RAW` already allows
   an `ETH_P_ALL` socket.
3. **The tests now model the bridge.** `tests/live_arpwatch.rs` runs the socket
   test on a lone tap and on a bridge port, where another port's broadcast ARP
   is forwarded to the guest and must not be heard, and runs the watcher test
   on a bridge port. Both bridged cases failed against the v0.7.1 socket and
   pass with the filter; dropping the outgoing check from the filter fails both
   socket cases. `sys_tests.rs` runs the program through a small interpreter
   (keep the guest's ARP for every incoming `pkttype`; drop outgoing ARP and
   every other EtherType; a well-formed program), so a bad edit fails without
   privilege.

The cost: the kernel now runs the filter on every frame crossing the tap, in
both directions, before dropping it. It is six instructions and copies nothing
it drops.
