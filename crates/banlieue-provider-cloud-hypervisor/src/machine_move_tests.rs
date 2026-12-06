// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! Unit tests for [`super::machine_move`]: the run's VMM, bound to one machine's plan.

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::super::*;
    use crate::fake::FakeHost;
    use crate::host::HostOps;
    use crate::plan::plan_machine;
    use crate::test_fixtures::{config, spec};

    const UID: &str = "0f3c9a1e-5b7d-4e2a-9c11-3f2b7a5d9e01";

    async fn bound() -> (Arc<FakeHost>, HostVmm) {
        let plan = plan_machine(UID, "m1", "ch-a", &spec(), &config(), 2_000_000).unwrap();
        let host = Arc::new(FakeHost::new(&["br0"], &[plan.image.as_path()]));
        host.prepare_dirs(&plan).await.unwrap();
        host.ensure_taps(&plan).await.unwrap();
        (host.clone(), HostVmm { host, plan })
    }

    /// The destination sets the source tap's MAC on this guest's own tap.
    #[tokio::test]
    async fn a_tap_of_this_guest_takes_the_sources_mac() {
        let (host, vmm) = bound().await;
        let tap = vmm.plan.nics[0].tap.clone();
        let mac = [0xca, 0xb6, 0x76, 0xca, 0xfc, 0xc6];
        vmm.set_tap_mac(&tap, mac).await.unwrap();
        assert_eq!(host.state.lock().unwrap().tap_macs.get(&tap), Some(&mac));
    }

    /// The peer names the taps; a pinned peer is still not allowed to re-address any other
    /// interface on this host.
    #[tokio::test]
    async fn a_tap_that_is_not_this_guests_is_refused() {
        let (host, vmm) = bound().await;
        for other in ["eth0", "br0", "bch000000000000"] {
            assert!(
                vmm.set_tap_mac(other, [2, 0, 0, 0, 0, 1]).await.is_err(),
                "{other}"
            );
        }
        assert!(host.state.lock().unwrap().tap_macs.is_empty());
    }

    /// The destination's VMM receives over a vsock socket an earlier VMM on
    /// this run directory left behind: it is cleared first, so the restore
    /// can bind it.
    #[tokio::test]
    async fn a_receive_clears_a_stale_vsock_first() {
        let (host, vmm) = bound().await;
        host.start_unit(&crate::plan::vmm_unit(&vmm.plan))
            .await
            .unwrap();
        let vsock = vmm.plan.guest.vsock_socket.clone().unwrap();
        host.state.lock().unwrap().vsock_sockets.insert(vsock);

        vmm.receive_migration("unix:/nowhere").await.unwrap();

        let calls = host.state.lock().unwrap().calls.clone();
        let cleared = calls
            .iter()
            .position(|c| c == "remove_stale_vsock_socket")
            .expect("cleared");
        let received = calls
            .iter()
            .position(|c| c == "vm_receive_migration")
            .expect("received");
        assert!(cleared < received, "{calls:?}");
    }
}
