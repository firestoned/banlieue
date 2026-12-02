// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! A guest's address from the ARP it sends on its tap (ADR-0179).
//!
//! The host's neighbour table (`neigh`) knows only guests that talk to the
//! host. A guest on a bridged class, whose gateway is the LAN's router, never
//! does. It still names its own address in every ARP it sends, and every frame
//! it sends crosses its tap. So the provider keeps one packet socket per tap
//! (`sys::open_arp_socket`: ARP only, frames the guest transmits only) and
//! keeps the addresses those frames name (`neigh::arp_sender`,
//! `neigh::remember`). It sends nothing.
//!
//! Without `CAP_NET_RAW` the socket cannot be opened: the provider warns once
//! and the neighbour table is all there is, as before.

use crate::neigh;
use crate::report::Wake;
use std::collections::HashMap;
use std::io;
use std::net::Ipv4Addr;
use std::os::fd::OwnedFd;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::task::JoinHandle;
use tracing::{debug, info, warn};

/// At most one wake per tap in this interval. A wake reconciles every
/// machine on the host, so a guest naming a new address in every frame must
/// not set the host's pace; what it names in between is still kept, and the
/// periodic pass publishes it.
pub const WAKE_INTERVAL: Duration = Duration::from_secs(5);

/// Room for one frame: an ARP frame is 42 bytes, 60 with Ethernet padding.
/// A longer frame is truncated, which no ARP frame is.
const FRAME_BYTES: usize = 256;

/// Opens the socket for a tap. `sys::open_arp_socket` on a host; tests pass
/// their own.
type Opener = Arc<dyn Fn(&str) -> io::Result<OwnedFd> + Send + Sync>;

struct Entry {
    task: JoinHandle<()>,
    seen: Arc<Mutex<Vec<Ipv4Addr>>>,
}

/// One watch per tap, keyed by tap name.
pub struct Watchers {
    inner: Mutex<HashMap<String, Entry>>,
    wake: Option<Wake>,
    wake_interval: Duration,
    open: Opener,
    /// Set once opening failed with `EPERM`: the unit lacks `CAP_NET_RAW`,
    /// and asking again on every pass would only repeat the warning.
    unavailable: AtomicBool,
}

impl Default for Watchers {
    fn default() -> Self {
        Self {
            inner: Mutex::default(),
            wake: None,
            wake_interval: WAKE_INTERVAL,
            open: Arc::new(crate::sys::open_arp_socket),
            unavailable: AtomicBool::new(false),
        }
    }
}

impl Watchers {
    /// Watchers that send on `wake` when a guest names a new address, so the
    /// machine reconciler publishes it now rather than on its next pass.
    #[must_use]
    pub fn waking(wake: Wake) -> Self {
        Self {
            wake: Some(wake),
            ..Self::default()
        }
    }

    /// Wake at most once per `interval` per tap, instead of [`WAKE_INTERVAL`].
    #[must_use]
    pub fn with_wake_interval(mut self, interval: Duration) -> Self {
        self.wake_interval = interval;
        self
    }

    /// Open sockets with `open` instead of `sys::open_arp_socket`.
    #[must_use]
    pub fn with_opener(
        mut self,
        open: impl Fn(&str) -> io::Result<OwnedFd> + Send + Sync + 'static,
    ) -> Self {
        self.open = Arc::new(open);
        self
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, Entry>> {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Watch `tap` for ARP from the guest NIC with `mac`, unless already
    /// watching it. A host without `CAP_NET_RAW` is not an error: it is
    /// skipped, with one warning for the provider's lifetime.
    ///
    /// # Errors
    /// `InvalidInput` for a MAC that is not one (before any socket is
    /// opened), or the error from opening the socket.
    pub fn ensure(&self, tap: &str, mac: &str) -> io::Result<()> {
        let Some(mac) = neigh::parse_mac(mac) else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("{mac:?} is not a MAC address"),
            ));
        };
        if self.unavailable.load(Ordering::SeqCst) || self.is_watching(tap) {
            return Ok(());
        }
        match (self.open)(tap) {
            Ok(fd) => self.watch_fd(tap, mac, fd),
            Err(e) if e.raw_os_error() == Some(libc::EPERM) => {
                if !self.unavailable.swap(true, Ordering::SeqCst) {
                    warn!(
                        %tap,
                        "cannot read guests' ARP on their taps without CAP_NET_RAW; \
                         addresses come from the neighbour table only (ADR-0179)"
                    );
                }
                Ok(())
            }
            Err(e) => Err(e),
        }
    }

    /// Read frames for `tap` from `fd`, a nonblocking datagram socket, and
    /// keep the addresses the guest with `mac` names. What was heard before
    /// is kept when a dead watch is replaced.
    ///
    /// # Errors
    /// Registering `fd` with the runtime.
    pub fn watch_fd(&self, tap: &str, mac: [u8; 6], fd: OwnedFd) -> io::Result<()> {
        let fd = crate::sys::async_reader(fd)?;
        let seen = self
            .lock()
            .get(tap)
            .map_or_else(Arc::default, |e| e.seen.clone());
        let heard = seen.clone();
        let name = tap.to_string();
        let wake = self.wake.clone();
        let wake_interval = self.wake_interval;
        let task = tokio::spawn(async move {
            let mut buf = [0_u8; FRAME_BYTES];
            let mut last_wake: Option<tokio::time::Instant> = None;
            loop {
                let Ok(mut ready) = fd.readable().await else {
                    return;
                };
                let read = ready.try_io(|inner| {
                    rustix::net::recv(inner.get_ref(), &mut buf, rustix::net::RecvFlags::empty())
                        .map_err(io::Error::from)
                });
                let len = match read {
                    // Spurious readiness: wait again.
                    Err(_would_block) => continue,
                    Ok(Ok((len, _))) => len.min(FRAME_BYTES),
                    // Bound while the tap was down: the kernel reports it
                    // once, and delivers frames once the tap is up.
                    Ok(Err(e)) if e.raw_os_error() == Some(libc::ENETDOWN) => continue,
                    Ok(Err(e)) => {
                        debug!(tap = %name, error = %e, "ARP watch ended");
                        return;
                    }
                };
                let Some(ip) = neigh::arp_sender(&buf[..len], &mac) else {
                    continue;
                };
                let news = neigh::remember(
                    &mut heard
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner),
                    ip,
                );
                if !news {
                    continue;
                }
                // Paced like the wake, so a guest rotating addresses cannot
                // flood the provider's log either.
                if !last_wake.is_none_or(|at| at.elapsed() >= wake_interval) {
                    debug!(tap = %name, %ip, "guest named another address in its ARP");
                    continue;
                }
                info!(tap = %name, %ip, "guest named its address in its ARP");
                last_wake = Some(tokio::time::Instant::now());
                if let Some(wake) = &wake {
                    // A closed channel means the controller is gone; the
                    // periodic pass is all that is left.
                    let _ = wake.send(());
                }
            }
        });
        if let Some(old) = self.lock().insert(tap.to_string(), Entry { task, seen }) {
            old.task.abort();
        }
        Ok(())
    }

    /// Whether `tap` has a live watch.
    #[must_use]
    pub fn is_watching(&self, tap: &str) -> bool {
        self.lock().get(tap).is_some_and(|e| !e.task.is_finished())
    }

    /// The addresses the guest on `tap` has named, most recent first.
    #[must_use]
    pub fn addresses(&self, tap: &str) -> Vec<Ipv4Addr> {
        self.lock().get(tap).map_or_else(Vec::new, |e| {
            e.seen
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone()
        })
    }

    /// Stop watching `tap` and forget what it named: a guest booted again may
    /// take another lease.
    pub fn stop(&self, tap: &str) {
        if let Some(e) = self.lock().remove(tap) {
            e.task.abort();
        }
    }
}

#[cfg(test)]
#[path = "arpwatch_tests.rs"]
mod arpwatch_tests;
