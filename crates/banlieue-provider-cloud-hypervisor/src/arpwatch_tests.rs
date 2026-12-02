// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! Unit tests for `arpwatch.rs`. A Unix datagram socketpair stands in for the
//! tap's packet socket: it keeps frame boundaries and needs no privilege.

#[cfg(test)]
mod tests {
    use super::super::*;
    use crate::neigh::MAX_ADDRESSES_PER_NIC;
    use std::net::Ipv4Addr;
    use std::os::fd::OwnedFd;
    use std::os::unix::net::UnixDatagram;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    const TAP: &str = "bch0f3c9a1e5b70";
    const GUEST: &str = "02:7d:4e:2a:9c:00";
    const GUEST_BYTES: [u8; 6] = [0x02, 0x7d, 0x4e, 0x2a, 0x9c, 0x00];
    const OTHER_BYTES: [u8; 6] = [0x02, 0x7d, 0x4e, 0x2a, 0x9c, 0x01];

    fn frame(src: [u8; 6], spa: [u8; 4]) -> Vec<u8> {
        let mut f = vec![0xff; 6];
        f.extend_from_slice(&src);
        f.extend_from_slice(&[0x08, 0x06, 0x00, 0x01, 0x08, 0x00, 6, 4, 0x00, 0x01]);
        f.extend_from_slice(&src);
        f.extend_from_slice(&spa);
        f.extend_from_slice(&[0; 6]);
        f.extend_from_slice(&[198, 51, 100, 1]);
        f
    }

    /// A watcher fed through a socketpair: the test writes frames to the
    /// returned end.
    fn watching(w: &Watchers) -> UnixDatagram {
        let (ours, theirs) = UnixDatagram::pair().unwrap();
        theirs.set_nonblocking(true).unwrap();
        w.watch_fd(TAP, GUEST_BYTES, OwnedFd::from(theirs)).unwrap();
        ours
    }

    async fn until_heard(w: &Watchers, n: usize) -> Vec<Ipv4Addr> {
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let a = w.addresses(TAP);
                if a.len() >= n {
                    return a;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the watcher heard the frame")
    }

    #[tokio::test]
    async fn the_address_in_the_guests_arp_is_learned() {
        let w = Watchers::default();
        let tx = watching(&w);
        tx.send(&frame(GUEST_BYTES, [198, 51, 100, 23])).unwrap();
        assert_eq!(
            until_heard(&w, 1).await,
            vec![Ipv4Addr::new(198, 51, 100, 23)]
        );
    }

    /// Frames that do not count are skipped, and the watcher keeps going.
    #[tokio::test]
    async fn frames_that_do_not_count_are_skipped() {
        let w = Watchers::default();
        let tx = watching(&w);
        tx.send(&frame(OTHER_BYTES, [198, 51, 100, 99])).unwrap();
        tx.send(&frame(GUEST_BYTES, [0, 0, 0, 0])).unwrap();
        tx.send(b"not a frame").unwrap();
        tx.send(&frame(GUEST_BYTES, [198, 51, 100, 23])).unwrap();
        assert_eq!(
            until_heard(&w, 1).await,
            vec![Ipv4Addr::new(198, 51, 100, 23)]
        );
    }

    /// The reconciler is woken by news, not by the guest's routine ARP.
    #[tokio::test]
    async fn a_new_address_wakes_the_reconciler_and_a_repeat_does_not() {
        let (wake, mut woken) = tokio::sync::mpsc::unbounded_channel();
        let w = Watchers::waking(wake).with_wake_interval(Duration::ZERO);
        let tx = watching(&w);
        tx.send(&frame(GUEST_BYTES, [198, 51, 100, 23])).unwrap();
        tokio::time::timeout(Duration::from_secs(5), woken.recv())
            .await
            .expect("woken")
            .expect("open");
        tx.send(&frame(GUEST_BYTES, [198, 51, 100, 23])).unwrap();
        tx.send(&frame(GUEST_BYTES, [198, 51, 100, 24])).unwrap();
        assert_eq!(
            until_heard(&w, 2).await,
            vec![
                Ipv4Addr::new(198, 51, 100, 24),
                Ipv4Addr::new(198, 51, 100, 23)
            ]
        );
        tokio::time::timeout(Duration::from_secs(5), woken.recv())
            .await
            .expect("woken by the second address")
            .expect("open");
        assert!(woken.try_recv().is_err(), "the repeat woke nobody");
    }

    /// A wake reconciles every machine on the host, so a guest naming a new
    /// address in every frame must not set the pace: within the interval the
    /// addresses are still kept, and the periodic pass publishes them.
    #[tokio::test]
    async fn a_guest_rotating_addresses_wakes_the_reconciler_once_per_interval() {
        let (wake, mut woken) = tokio::sync::mpsc::unbounded_channel();
        let w = Watchers::waking(wake).with_wake_interval(Duration::from_secs(3600));
        let tx = watching(&w);
        for last in 1..=20 {
            tx.send(&frame(GUEST_BYTES, [198, 51, 100, last])).unwrap();
        }
        let heard = until_heard(&w, MAX_ADDRESSES_PER_NIC).await;
        tokio::time::timeout(Duration::from_secs(5), async {
            while w.addresses(TAP).first() != Some(&Ipv4Addr::new(198, 51, 100, 20)) {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("every frame read");
        assert_eq!(heard.len(), MAX_ADDRESSES_PER_NIC);
        assert!(woken.try_recv().is_ok(), "the first address woke it");
        assert!(woken.try_recv().is_err(), "the other 19 did not");
    }

    #[test]
    fn the_default_wake_interval_is_five_seconds() {
        assert_eq!(WAKE_INTERVAL, Duration::from_secs(5));
    }

    #[tokio::test]
    async fn stopping_forgets_what_was_heard() {
        let w = Watchers::default();
        let tx = watching(&w);
        tx.send(&frame(GUEST_BYTES, [198, 51, 100, 23])).unwrap();
        until_heard(&w, 1).await;
        w.stop(TAP);
        assert!(w.addresses(TAP).is_empty());
        assert!(!w.is_watching(TAP));
    }

    #[tokio::test]
    async fn a_tap_never_watched_has_no_addresses() {
        assert!(Watchers::default().addresses(TAP).is_empty());
    }

    // ------------------------------------------------------------------
    // Opening the socket
    // ------------------------------------------------------------------

    /// An opener that counts its calls and fails with `errno`.
    fn failing(errno: i32) -> (Arc<AtomicUsize>, impl Fn(&str) -> std::io::Result<OwnedFd>) {
        let calls = Arc::new(AtomicUsize::new(0));
        let counted = calls.clone();
        (calls, move |_tap: &str| {
            counted.fetch_add(1, Ordering::SeqCst);
            Err(std::io::Error::from_raw_os_error(errno))
        })
    }

    /// A unit without `CAP_NET_RAW`: no error, no watch, and no retry on
    /// every pass. The neighbour table is all there is, as before ADR-0179.
    #[tokio::test]
    async fn without_the_capability_the_watch_is_skipped_once_and_for_all() {
        let (calls, open) = failing(libc::EPERM);
        let w = Watchers::default().with_opener(open);
        w.ensure(TAP, GUEST).unwrap();
        w.ensure(TAP, GUEST).unwrap();
        w.ensure("bch0f3c9a1e5b71", GUEST).unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(!w.is_watching(TAP));
        assert!(w.addresses(TAP).is_empty());
    }

    /// Any other failure is the caller's to report, and is tried again.
    #[tokio::test]
    async fn another_failure_is_returned_and_retried() {
        let (calls, open) = failing(libc::ENODEV);
        let w = Watchers::default().with_opener(open);
        for _ in 0..2 {
            assert_eq!(
                w.ensure(TAP, GUEST).unwrap_err().raw_os_error(),
                Some(libc::ENODEV)
            );
        }
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn a_live_watch_is_not_opened_again() {
        let calls = Arc::new(AtomicUsize::new(0));
        let counted = calls.clone();
        let w = Watchers::default().with_opener(move |_tap: &str| {
            counted.fetch_add(1, Ordering::SeqCst);
            let (a, b) = UnixDatagram::pair()?;
            b.set_nonblocking(true)?;
            // Keep the other end open, as a tap stays while its guest runs.
            std::mem::forget(a);
            Ok(OwnedFd::from(b))
        });
        w.ensure(TAP, GUEST).unwrap();
        w.ensure(TAP, GUEST).unwrap();
        assert!(w.is_watching(TAP));
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn a_mac_that_is_no_mac_is_refused_before_any_socket() {
        let (calls, open) = failing(libc::EPERM);
        let w = Watchers::default().with_opener(open);
        let err = w.ensure(TAP, "not-a-mac").unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
        assert_eq!(calls.load(Ordering::SeqCst), 0);
    }
}
