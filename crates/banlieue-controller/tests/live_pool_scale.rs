// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! Pool scaling and the spread report, against a **real API server**
//! (ADR-0046 Decisions 12 and 13, ADR-0182).
//!
//! `pool_plan_tests.rs`, `pool_tests.rs` and `scheduler_tests.rs` prove the
//! decisions as pure functions. What only an API server can show:
//!
//! 1. **The scale subresource exists and maps where the CRD says.** `kubectl
//!    scale vmpool` answered NotFound before ADR-0046 Decision 13; the
//!    mapping (`.spec.warmReplicas`, `.status.available`) is a fact about
//!    the installed CRD, not about Rust.
//! 2. **A scale-down deletes provisioning members at once**, unplaced ones
//!    first, through the real pool reconciler and the real VM scheduler,
//!    instead of keeping them for `provisioningTimeoutSeconds` (1800 s by
//!    default).
//! 3. **`status.failureDomains` and the `Spread` condition persist.** A
//!    status field the CRD schema does not know is pruned silently: the patch
//!    answers 200 and the field is gone. Only reading it back proves it.
//!
//! The live findings these came from were on a three-host Cloud Hypervisor
//! pool. Here three `libvirt`-class `Provider`s with hand-written status
//! stand in for the three hosts (one failure domain each); nothing runs
//! behind them. Members are placed by `virtualmachine::reconcile` itself, so
//! `status.scheduled` is what the scheduler really writes.
//!
//! ```sh
//! kind create cluster --name banlieue-pool-scale-test
//! kubectl --context kind-banlieue-pool-scale-test apply -f deploy/crds/
//! make pool-scale-live-test
//! ```
//!
//! Needs the banlieue CRDs installed and **no controller running**: the test
//! drives the reconcilers itself, and a live controller would race it. Each
//! test works in a generated namespace and cluster-scoped objects with a
//! random suffix, and removes them on the way out, including on failure.

mod common;

use std::sync::Arc;

use banlieue_api::banlieue::{
    LABEL_POOL, LABEL_UNSCHEDULABLE, PoolFailureDomain, Provider, VMClass, VMImage, VirtualMachine,
    VirtualMachinePool, pool_condition_reasons, pool_condition_types,
};
use banlieue_controller::context::Context;
use banlieue_controller::reconciler::{pool, virtualmachine};
use kube::api::{Api, DeleteParams, ListParams, Patch, PatchParams, PostParams};
use kube::{Client, ResourceExt};
use serde_json::{Value, json};

use common::nonce;

const NETWORK_CLASS: &str = "lan";
const STORAGE_CLASS: &str = "gold";
const INTERFACE: &str = "eth0";
const POOL: &str = "p";
/// Three hosts, one failure domain each, named alike (the Cloud Hypervisor
/// shape the live findings came from).
const HOSTS: [&str; 3] = ["host-a", "host-b", "host-c"];
/// The class's OS disk.
const DISK_GIB: u64 = 10;
/// The live case's measured store: 432 GiB, of which the default 10 %
/// reserve keeps 43 GiB, so 45 GiB free leaves under 2 GiB for a 10 GiB disk.
const STORE_TOTAL_GIB: u64 = 432;
const STORE_FREE_FULL_GIB: u64 = 45;
const STORE_FREE_ROOMY_GIB: u64 = 400;
/// Warm members the spread test places: one per host when all three can
/// take one.
const WARM: u32 = 3;

/// Connect, or fail loudly: an `#[ignore]`d test being run at all is a
/// request to talk to a cluster, so an unreachable one is a failure, never
/// a silent pass (see `live_claim.rs`).
async fn client() -> Client {
    let client = Client::try_default()
        .await
        .expect("no kubeconfig; point KUBECONFIG at a cluster with the banlieue CRDs");
    let api: Api<VirtualMachinePool> = Api::all(client.clone());
    api.list(&Default::default()).await.unwrap_or_else(|e| {
        panic!(
            "cannot list VirtualMachinePools: {e}\n\
             This suite needs the banlieue CRDs installed (kubectl apply -f deploy/crds/) \
             and no controller running."
        )
    });
    client
}

/// One test's world: a namespace holding three single-domain `Provider`s,
/// plus a cluster-scoped `VMClass` and `VMImage` ready on all three.
struct World {
    client: Client,
    ns: String,
    class: String,
    image: String,
}

impl World {
    async fn new(client: &Client) -> Self {
        let id = nonce();
        let world = Self {
            client: client.clone(),
            ns: format!("banlieue-pool-scale-{id}"),
            class: format!("pool-scale-test-{id}"),
            image: format!("pool-scale-test-{id}"),
        };
        world.create_namespace().await;
        world.create_class().await;
        world.create_image().await;
        for host in HOSTS {
            world.create_provider(host).await;
            world.set_free_disk(host, STORE_FREE_ROOMY_GIB).await;
        }
        world
    }

    async fn create_namespace(&self) {
        let api: Api<k8s_openapi::api::core::v1::Namespace> = Api::all(self.client.clone());
        api.create(
            &PostParams::default(),
            &serde_json::from_value(json!({
                "apiVersion": "v1", "kind": "Namespace", "metadata": { "name": self.ns },
            }))
            .unwrap(),
        )
        .await
        .expect("create namespace");
    }

    async fn create_class(&self) {
        let api: Api<VMClass> = Api::all(self.client.clone());
        let class: VMClass = serde_json::from_value(json!({
            "apiVersion": "banlieue.io/v1alpha1", "kind": "VMClass",
            "metadata": { "name": self.class },
            "spec": {
                "hardware": {
                    "cpus": 1, "memoryMiB": 512,
                    "disks": [{ "name": "os", "sizeGiB": DISK_GIB, "storageClass": STORAGE_CLASS }],
                },
                "network": { "interfaces": [
                    { "name": INTERFACE, "networkClass": NETWORK_CLASS, "ipam": {} },
                ]},
            },
        }))
        .expect("class fixture");
        api.create(&PostParams::default(), &class)
            .await
            .expect("create VMClass");
    }

    /// A `BackingFile` image reported ready for every host. The status is
    /// written by hand because no image controller is running.
    async fn create_image(&self) {
        let api: Api<VMImage> = Api::all(self.client.clone());
        let image: VMImage = serde_json::from_value(json!({
            "apiVersion": "banlieue.io/v1alpha1", "kind": "VMImage",
            "metadata": { "name": self.image },
            "spec": {
                "osFamily": "linux", "osDistribution": "test", "osVersion": "1",
                "architecture": "amd64",
                "sources": [{ "providerClass": "libvirt", "kind": "BackingFile", "ref": "base.qcow2" }],
            },
        }))
        .expect("image fixture");
        api.create(&PostParams::default(), &image)
            .await
            .expect("create VMImage");
        let per_provider: Vec<Value> = HOSTS
            .iter()
            .map(|h| {
                json!({
                    "providerName": h, "providerNamespace": self.ns,
                    "ready": true, "resolvedRef": "base.qcow2",
                })
            })
            .collect();
        api.patch_status(
            &self.image,
            &PatchParams::default(),
            &Patch::Merge(json!({ "status": { "perProvider": per_provider } })),
        )
        .await
        .expect("patch VMImage status");
    }

    /// A libvirt-class `Provider` labelled `host=<name>`. Nothing runs
    /// behind it.
    async fn create_provider(&self, host: &str) {
        let provider: Provider = serde_json::from_value(json!({
            "apiVersion": "banlieue.io/v1alpha1", "kind": "Provider",
            "metadata": { "name": host, "namespace": self.ns, "labels": { "host": host } },
            "spec": {
                "providerClassRef": { "name": "libvirt" },
                "connection": { "endpoint": "qemu+tls://bar.foo.io/system" },
                "capabilities": {
                    "storageClasses": [{ "name": STORAGE_CLASS, "target": { "pool": "default" } }],
                    "networkClasses": [{ "name": NETWORK_CLASS, "target": { "network": "default" } }],
                },
            },
        }))
        .expect("provider fixture");
        self.providers()
            .create(&PostParams::default(), &provider)
            .await
            .expect("create Provider");
    }

    /// The host's one failure domain, with a measured store of
    /// [`STORE_TOTAL_GIB`] and `free_gib` free, as a provider publishes it.
    async fn set_free_disk(&self, host: &str, free_gib: u64) {
        let domain = json!({
            "name": host,
            "labels": { "host": host },
            "attributes": {
                "availableStorageClasses": [STORAGE_CLASS],
                "availableNetworkClasses": [NETWORK_CLASS],
                "capacity": { "storage": [{
                    "storageClass": STORAGE_CLASS,
                    "totalGiB": STORE_TOTAL_GIB,
                    "freeGiB": free_gib,
                }]},
            },
        });
        self.providers()
            .patch_status(
                host,
                &PatchParams::default(),
                &Patch::Merge(json!({ "status": { "failureDomains": [domain] } })),
            )
            .await
            .expect("patch Provider status");
    }

    /// Cordon or uncordon a host, as `kubectl label` would.
    async fn set_cordon(&self, host: &str, cordoned: bool) {
        let value = if cordoned { json!("true") } else { Value::Null };
        self.providers()
            .patch(
                host,
                &PatchParams::default(),
                &Patch::Merge(json!({ "metadata": { "labels": { LABEL_UNSCHEDULABLE: value } } })),
            )
            .await
            .expect("label Provider");
    }

    /// A pool whose members stay provisioning: no provider runs, so nothing
    /// ever reports them ready.
    async fn create_pool(&self, warm: u32, max: u32, surge: u32) {
        let pool: VirtualMachinePool = serde_json::from_value(json!({
            "apiVersion": "banlieue.io/v1alpha1", "kind": "VirtualMachinePool",
            "metadata": { "name": POOL, "namespace": self.ns },
            "spec": {
                "warmReplicas": warm,
                "maxReplicas": max,
                "maxSurge": surge,
                "readiness": "InfrastructureReady",
                "template": { "spec": {
                    "classRef": { "name": self.class },
                    "imageRef": { "name": self.image },
                }},
            },
        }))
        .expect("pool fixture");
        self.pools()
            .create(&PostParams::default(), &pool)
            .await
            .expect("create pool");
    }

    fn ctx(&self) -> Arc<Context> {
        Arc::new(Context::new(self.client.clone(), Some(self.ns.clone())))
    }

    /// One pool reconcile, read fresh so it sees what the apiserver holds.
    async fn reconcile_pool(&self) {
        let p = self.pools().get(POOL).await.expect("get pool");
        pool::reconcile(Arc::new(p), self.ctx())
            .await
            .unwrap_or_else(|e| panic!("reconcile pool {}/{POOL}: {e}", self.ns));
    }

    /// One reconcile of a member: the scheduler places it and records
    /// `status.scheduled`.
    async fn place(&self, member: &str) {
        let vm = self.vms().get(member).await.expect("get member");
        virtualmachine::reconcile(Arc::new(vm), self.ctx())
            .await
            .unwrap_or_else(|e| panic!("reconcile member {}/{member}: {e}", self.ns));
    }

    /// The pool's members, sorted by name: `(name, deleting, placed on)`.
    async fn members(&self) -> Vec<(String, bool, Option<String>)> {
        let mut out: Vec<_> = self
            .vms()
            .list(&ListParams::default().labels(&format!("{LABEL_POOL}={POOL}")))
            .await
            .expect("list members")
            .items
            .into_iter()
            .map(|vm| {
                (
                    vm.name_any(),
                    vm.metadata.deletion_timestamp.is_some(),
                    vm.status
                        .and_then(|s| s.scheduled)
                        .map(|s| s.failure_domain),
                )
            })
            .collect();
        out.sort();
        out
    }

    /// Members not being deleted.
    async fn live_members(&self) -> Vec<(String, Option<String>)> {
        self.members()
            .await
            .into_iter()
            .filter(|(_, deleting, _)| !deleting)
            .map(|(name, _, placed)| (name, placed))
            .collect()
    }

    /// `kubectl scale vmpool p --replicas=<n>`: a merge patch on the scale
    /// subresource, which is what kubectl sends.
    async fn scale(&self, replicas: u32) {
        self.pools()
            .patch_scale(
                POOL,
                &PatchParams::default(),
                &Patch::Merge(json!({ "spec": { "replicas": replicas } })),
            )
            .await
            .unwrap_or_else(|e| panic!("scale {}/{POOL} to {replicas}: {e}", self.ns));
    }

    async fn pool_status(&self) -> banlieue_api::banlieue::VirtualMachinePoolStatus {
        self.pools()
            .get(POOL)
            .await
            .expect("get pool")
            .status
            .expect("the pool has a status")
    }

    /// The `Spread` condition: `(status, reason, message)`.
    async fn spread(&self) -> (String, String, String) {
        let c = self
            .pool_status()
            .await
            .conditions
            .into_iter()
            .find(|c| c.type_ == pool_condition_types::SPREAD)
            .expect("a Spread condition");
        (c.status, c.reason, c.message)
    }

    async fn failure_domains(&self) -> Vec<PoolFailureDomain> {
        self.pool_status().await.failure_domains
    }

    fn vms(&self) -> Api<VirtualMachine> {
        Api::namespaced(self.client.clone(), &self.ns)
    }

    fn pools(&self) -> Api<VirtualMachinePool> {
        Api::namespaced(self.client.clone(), &self.ns)
    }

    fn providers(&self) -> Api<Provider> {
        Api::namespaced(self.client.clone(), &self.ns)
    }

    /// Best-effort teardown: strip every member's finalizers (no provider
    /// will), then delete the namespace and the cluster-scoped fixtures.
    async fn teardown(&self) {
        let strip = Patch::Merge(json!({ "metadata": { "finalizers": [] } }));
        if let Ok(list) = self.vms().list(&ListParams::default()).await {
            for vm in list.items {
                let _ = self
                    .vms()
                    .patch(&vm.name_any(), &PatchParams::default(), &strip)
                    .await;
            }
        }
        let infra: Api<banlieue_api::infrastructure::LibvirtMachine> =
            Api::namespaced(self.client.clone(), &self.ns);
        if let Ok(list) = infra.list(&ListParams::default()).await {
            for m in list.items {
                let _ = infra
                    .patch(&m.name_any(), &PatchParams::default(), &strip)
                    .await;
            }
        }
        let api: Api<k8s_openapi::api::core::v1::Namespace> = Api::all(self.client.clone());
        let _ = api.delete(&self.ns, &DeleteParams::background()).await;
        let _ = Api::<VMClass>::all(self.client.clone())
            .delete(&self.class, &DeleteParams::default())
            .await;
        let _ = Api::<VMImage>::all(self.client.clone())
            .delete(&self.image, &DeleteParams::default())
            .await;
    }
}

/// Run `body` against a fresh world, tearing it down even when it panics.
async fn with_world<F, Fut>(body: F)
where
    F: FnOnce(Arc<World>) -> Fut,
    Fut: std::future::Future<Output = ()> + Send + 'static,
{
    let world = Arc::new(World::new(&client().await).await);
    let result = tokio::spawn(body(world.clone())).await;
    world.teardown().await;
    if let Err(e) = result {
        std::panic::resume_unwind(e.into_panic());
    }
}

/// The scale subresource reads `spec.warmReplicas` and `status.available`,
/// and a write to it lands in `spec.warmReplicas` (ADR-0046 Decision 13).
#[tokio::test]
#[ignore = "needs a cluster with the banlieue CRDs and no controller running"]
async fn the_scale_subresource_maps_to_warm_replicas_and_available() {
    with_world(|w| async move {
        w.create_pool(2, 4, 2).await;
        w.reconcile_pool().await;

        let scale = w.pools().get_scale(POOL).await.expect("GET .../scale");
        assert_eq!(scale.spec.and_then(|s| s.replicas), Some(2));
        let status = scale.status.expect("scale status");
        assert_eq!(status.replicas, 0, "nothing is available: no provider runs");

        w.scale(1).await;
        let pool = w.pools().get(POOL).await.expect("get pool");
        assert_eq!(pool.spec.warm_replicas, 1);
        assert_eq!(pool.spec.max_replicas, 4, "only warmReplicas moves");
    })
    .await;
}

/// Scaled down, the surplus provisioning members go in the same pass,
/// unplaced ones before a placed one; scaled to zero, the rest go too.
/// Before ADR-0046 Decision 12 they stayed until `provisioningTimeoutSeconds`.
#[tokio::test]
#[ignore = "needs a cluster with the banlieue CRDs and no controller running"]
async fn a_scale_down_deletes_provisioning_members_at_once_unplaced_first() {
    with_world(|w| async move {
        w.create_pool(WARM, WARM, WARM).await;
        w.reconcile_pool().await;
        let created = w.live_members().await;
        assert_eq!(created.len(), WARM as usize, "{created:?}");

        // Place the youngest-by-name member: the scheduler writes
        // `status.scheduled`. The other two stay unplaced.
        let placed = created[0].0.clone();
        w.place(&placed).await;
        let after_place = w.live_members().await;
        let placed_on = after_place
            .iter()
            .find(|(n, _)| *n == placed)
            .and_then(|(_, fd)| fd.clone());
        assert!(
            placed_on.is_some(),
            "the scheduler placed it: {after_place:?}"
        );

        w.scale(1).await;
        w.reconcile_pool().await;
        let kept = w.live_members().await;
        assert_eq!(
            kept,
            vec![(placed.clone(), placed_on)],
            "the two unplaced members go first, in one pass"
        );

        w.scale(0).await;
        w.reconcile_pool().await;
        assert!(
            w.live_members().await.is_empty(),
            "scaled to zero, the placed provisioning member goes too: {:?}",
            w.members().await
        );

        // Nothing is re-created, and the status says so.
        w.reconcile_pool().await;
        assert!(w.live_members().await.is_empty());
        let status = w.pool_status().await;
        assert_eq!((status.provisioning, status.available), (0, 0));
    })
    .await;
}

/// The live case: three hosts selected, one under its measured disk reserve.
/// The members go to the other two, and the pool now says why, then a
/// cordon is reported too, and fixing both returns `Spread=True`.
#[tokio::test]
#[ignore = "needs a cluster with the banlieue CRDs and no controller running"]
async fn a_host_out_of_disk_or_cordoned_is_reported_on_the_pool() {
    with_world(|w| async move {
        w.set_free_disk(HOSTS[1], STORE_FREE_FULL_GIB).await;
        w.create_pool(WARM, WARM, WARM).await;
        w.reconcile_pool().await;
        for (member, _) in w.live_members().await {
            w.place(&member).await;
        }
        let placements: Vec<Option<String>> = w
            .live_members()
            .await
            .into_iter()
            .map(|(_, fd)| fd)
            .collect();
        assert!(
            placements
                .iter()
                .all(|fd| fd.as_deref().is_some_and(|d| d != HOSTS[1])),
            "nothing lands on the full host: {placements:?}"
        );

        // The next pass reports what the placements show.
        w.reconcile_pool().await;
        let domains = w.failure_domains().await;
        let summary: Vec<(&str, u32, bool)> = domains
            .iter()
            .map(|d| (d.name.as_str(), d.members, d.schedulable))
            .collect();
        assert_eq!(
            summary.len(),
            HOSTS.len(),
            "every selected domain: {summary:?}"
        );
        assert_eq!(summary[1], (HOSTS[1], 0, false), "{summary:?}");
        assert_eq!(
            summary.iter().map(|s| s.1).sum::<u32>(),
            WARM,
            "every member is counted where it was placed: {summary:?}"
        );
        assert!(summary[0].2 && summary[2].2, "{summary:?}");
        let why = domains[1].message.as_deref().unwrap_or_default();
        assert!(
            why.contains(&format!("storage class '{STORAGE_CLASS}'")),
            "the reason names the store: {why}"
        );
        let (status, reason, message) = w.spread().await;
        assert_eq!(status, "False");
        assert_eq!(reason, pool_condition_reasons::DOMAINS_EXCLUDED);
        assert!(message.starts_with("1/3 failure domain(s)"), "{message}");

        // A cordon is reported the same way.
        w.set_cordon(HOSTS[2], true).await;
        w.reconcile_pool().await;
        let domains = w.failure_domains().await;
        assert!(!domains[2].schedulable, "{domains:?}");
        assert!(
            domains[2]
                .message
                .as_deref()
                .is_some_and(|m| m.contains("cordoned")),
            "{domains:?}"
        );
        assert!(
            w.spread().await.2.starts_with("2/3"),
            "{:?}",
            w.spread().await
        );

        // Free the disk and lift the cordon: every domain can take a member.
        w.set_free_disk(HOSTS[1], STORE_FREE_ROOMY_GIB).await;
        w.set_cordon(HOSTS[2], false).await;
        w.reconcile_pool().await;
        assert!(w.failure_domains().await.iter().all(|d| d.schedulable));
        let (status, reason, _) = w.spread().await;
        assert_eq!(status, "True");
        assert_eq!(reason, pool_condition_reasons::ALL_DOMAINS_SCHEDULABLE);
    })
    .await;
}
