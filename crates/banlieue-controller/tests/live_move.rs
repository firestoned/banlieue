// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! A `VirtualMachineMove` against a **real API server** (ADR-0127, Stage 1, controller side).
//!
//! `move_admission_tests.rs` and `move_plan_tests.rs` prove the decisions as pure functions.
//! What only an API server shows is that the two reconcilers act on them together, through the
//! real objects: the move is admitted and recorded, the source machine is marked, the
//! destination machine is created with the source's identity past the move-fields admission
//! policy, each host's report moves the move on, the VM is held (and shown paused at cutover),
//! and at commit the VM reconciler switches the VM in its own status write. Then a normal pass
//! of the VM reconciler leaves it on the destination, and its apply of the destination machine
//! keeps the identity the move wrote.
//!
//! No host provider runs: the test writes each machine's status the way a host would. The
//! reconcilers run as the controller's ServiceAccount, impersonated, so its RBAC and the
//! move-fields policy's exemption are the real ones.
//!
//! ```sh
//! kind create cluster --name banlieue-move-test
//! kubectl apply --server-side -f deploy/crds/
//! kubectl create namespace banlieue-system
//! kubectl -n banlieue-system create serviceaccount banlieue-controller
//! kubectl apply -f deploy/controller/rbac/clusterrole.yaml -f deploy/controller/rbac/clusterrolebinding.yaml
//! kubectl apply -f deploy/admission/cloudhypervisormachine-move-fields.yaml
//! make move-live-test
//! ```
//!
//! Needs **no controller running** (the test drives the reconcilers itself) and an identity that
//! may impersonate. One test removes the policy's binding and restores it, so run with
//! `--test-threads=1`, which the Makefile target does.

mod common;

use std::sync::Arc;

use banlieue_api::banlieue::{
    MovePhase, Provider, VMClass, VMImage, VirtualMachine, VirtualMachineMove,
};
use banlieue_api::common::{condition_reasons, condition_types};
use banlieue_api::infrastructure::CloudHypervisorMachine;
use banlieue_controller::context::Context;
use banlieue_controller::reconciler::move_plan::destination_machine_name;
use banlieue_controller::reconciler::virtualmachine;
use banlieue_controller::reconciler::virtualmachinemove::{self, MOVE_FIELDS_POLICY};
use k8s_openapi::api::admissionregistration::v1::ValidatingAdmissionPolicyBinding;
use kube::api::{Api, DeleteParams, Patch, PatchParams, PostParams};
use kube::{Client, ResourceExt};
use serde_json::{Value, json};

use common::{admin, impersonating, nonce};

const CONTROLLER: &str = "system:serviceaccount:banlieue-system:banlieue-controller";
const VM: &str = "web-0";
const MOVE: &str = "drain-web-0";
const SOURCE: &str = "src";
const DESTINATION: &str = "dst";
const STORAGE_CLASS: &str = "ssd";
const NETWORK_CLASS: &str = "zone";
const VMM: &str = "cloud-hypervisor v53.0";
/// The guest's running VMM as its machine reports it: the host's, so the move admits.
const GUEST_VMM: &str = "53.0.0";
const CPU: &str = "Intel(R) Xeon(R) CPU E5-2630 v3 @ 2.40GHz";
/// Passes allowed for one step to settle.
const MAX_PASSES: usize = 4;

async fn controller_client() -> Client {
    impersonating(
        CONTROLLER,
        vec![
            "system:serviceaccounts".into(),
            "system:serviceaccounts:banlieue-system".into(),
            "system:authenticated".into(),
        ],
    )
    .await
}

struct World {
    admin: Client,
    controller: Client,
    ns: String,
    class: String,
    image: String,
}

impl World {
    async fn new() -> Self {
        let admin = admin().await;
        let id = nonce();
        let w = Self {
            controller: controller_client().await,
            admin,
            ns: format!("banlieue-move-{id}"),
            class: format!("move-test-{id}"),
            image: format!("move-test-{id}"),
        };
        w.create(
            &Api::<k8s_openapi::api::core::v1::Namespace>::all(w.admin.clone()),
            json!({ "apiVersion": "v1", "kind": "Namespace", "metadata": { "name": w.ns } }),
        )
        .await;
        w.create(
            &Api::<VMClass>::all(w.admin.clone()),
            json!({
                "apiVersion": "banlieue.io/v1alpha1", "kind": "VMClass",
                "metadata": { "name": w.class },
                "spec": {
                    "hardware": { "cpus": 1, "memoryMiB": 512,
                        "disks": [{ "name": "os", "sizeGiB": 10, "storageClass": STORAGE_CLASS }] },
                    "network": { "interfaces": [
                        { "name": "eth0", "networkClass": NETWORK_CLASS, "ipam": {} }] },
                },
            }),
        )
        .await;
        let images: Api<VMImage> = Api::all(w.admin.clone());
        w.create(
            &images,
            json!({
                "apiVersion": "banlieue.io/v1alpha1", "kind": "VMImage",
                "metadata": { "name": w.image },
                "spec": {
                    "osFamily": "linux", "osDistribution": "test", "osVersion": "1",
                    "architecture": "amd64",
                    "sources": [{ "providerClass": "cloud-hypervisor", "kind": "BackingFile",
                                  "ref": "base.raw" }],
                },
            }),
        )
        .await;
        // Ready on the source only: the disk travels with a move.
        images
            .patch_status(
                &w.image,
                &PatchParams::default(),
                &Patch::Merge(json!({ "status": { "perProvider": [{
                    "providerName": SOURCE, "providerNamespace": w.ns,
                    "ready": true, "resolvedRef": "/srv/banlieue/images/base.raw",
                }]}})),
            )
            .await
            .expect("image status");
        w.create_host(SOURCE).await;
        w
    }

    async fn create<K>(&self, api: &Api<K>, body: Value)
    where
        K: kube::Resource
            + Clone
            + serde::de::DeserializeOwned
            + serde::Serialize
            + std::fmt::Debug,
    {
        let obj: K = serde_json::from_value(body).expect("fixture");
        api.create(&PostParams::default(), &obj)
            .await
            .unwrap_or_else(|e| panic!("create fixture: {e}"));
    }

    /// A Cloud Hypervisor host in zone `z1`, Ready with an Alive heartbeat, advertising `move`.
    async fn create_host(&self, name: &str) {
        let providers = self.providers(&self.admin);
        self.create(
            &providers,
            json!({
                "apiVersion": "banlieue.io/v1alpha1", "kind": "Provider",
                "metadata": { "name": name, "namespace": self.ns,
                              "labels": { "banlieue.io/zone": "z1" } },
                "spec": {
                    "providerClassRef": { "name": "cloud-hypervisor" },
                    "connection": { "endpoint": format!("ch://{name}.home.example") },
                    "capabilities": {
                        "storageClasses": [{ "name": STORAGE_CLASS, "target": { "path": "/srv/banlieue/ch" } }],
                        "networkClasses": [{ "name": NETWORK_CLASS, "target": { "bridge": "br-zone" } }],
                    },
                },
            }),
        )
        .await;
        providers
            .patch_status(
                name,
                &PatchParams::default(),
                &Patch::Merge(json!({ "status": {
                    "failureDomains": [{ "name": name, "attributes": {
                        "availableStorageClasses": [STORAGE_CLASS],
                        "availableNetworkClasses": [NETWORK_CLASS],
                        "features": ["move"],
                        "raw": { "vmm": VMM, "cpuModel": CPU, "moveEndpoint": "192.0.2.12:7443" },
                        "capacity": { "cpus": 8, "memoryMiB": 16384, "memoryAvailableMiB": 12000 },
                    }}],
                    "conditions": [{ "type": "Ready", "status": "True", "reason": "Test",
                                     "message": "", "lastTransitionTime": "2026-12-03T00:00:00Z" }],
                    "workload": { "mode": "External", "namespace": self.ns, "heartbeat": "Alive" },
                }})),
            )
            .await
            .expect("provider status");
    }

    fn providers(&self, c: &Client) -> Api<Provider> {
        Api::namespaced(c.clone(), &self.ns)
    }
    fn vms(&self) -> Api<VirtualMachine> {
        Api::namespaced(self.admin.clone(), &self.ns)
    }
    fn machines(&self) -> Api<CloudHypervisorMachine> {
        Api::namespaced(self.admin.clone(), &self.ns)
    }
    fn moves(&self) -> Api<VirtualMachineMove> {
        Api::namespaced(self.admin.clone(), &self.ns)
    }

    fn ctx(&self) -> Arc<Context> {
        Arc::new(Context::new(self.controller.clone(), Some(self.ns.clone())))
    }

    async fn reconcile_vm(&self) {
        let vm = self.vms().get(VM).await.expect("get VM");
        virtualmachine::reconcile(Arc::new(vm), self.ctx())
            .await
            .unwrap_or_else(|e| panic!("reconcile VM: {e}"));
    }

    async fn reconcile_move(&self) {
        let mv = self.moves().get(MOVE).await.expect("get move");
        virtualmachinemove::reconcile(Arc::new(mv), self.ctx())
            .await
            .unwrap_or_else(|e| panic!("reconcile move: {e}"));
    }

    /// The VM placed and running on the source, as its host would report it.
    async fn running_vm_on_source(&self) {
        self.create(
            &self.vms(),
            json!({
                "apiVersion": "banlieue.io/v1alpha1", "kind": "VirtualMachine",
                "metadata": { "name": VM, "namespace": self.ns },
                "spec": { "classRef": { "name": self.class }, "imageRef": { "name": self.image } },
            }),
        )
        .await;
        for _ in 0..MAX_PASSES {
            self.reconcile_vm().await;
            if self
                .machines()
                .get_opt(VM)
                .await
                .expect("get machine")
                .is_some()
            {
                break;
            }
        }
        // A host reports the guest's running VMM; a move is refused without it.
        self.host_reports(
            VM,
            json!({ "observedPowerState": "PoweredOn", "vmmVersion": GUEST_VMM }),
        )
        .await;
        self.reconcile_vm().await;
        let vm = self.vms().get(VM).await.unwrap();
        let s = vm.status.unwrap();
        assert_eq!(
            s.scheduled.unwrap().provider_name,
            SOURCE,
            "the VM starts on the source"
        );
        assert_eq!(
            s.observed_power_state.map(|p| format!("{p:?}")).as_deref(),
            Some("PoweredOn")
        );
    }

    /// A host writing its machine's status.
    async fn host_reports(&self, machine: &str, status: Value) {
        self.machines()
            .patch_status(
                machine,
                &PatchParams::default(),
                &Patch::Merge(json!({ "status": status })),
            )
            .await
            .unwrap_or_else(|e| panic!("host status on {machine}: {e}"));
    }

    async fn create_move(&self) -> String {
        self.create(
            &self.moves(),
            json!({
                "apiVersion": "banlieue.io/v1alpha1", "kind": "VirtualMachineMove",
                "metadata": { "name": MOVE, "namespace": self.ns },
                "spec": { "vmRef": { "name": VM } },
            }),
        )
        .await;
        self.moves().get(MOVE).await.unwrap().uid().unwrap()
    }

    async fn phase(&self) -> MovePhase {
        self.moves()
            .get(MOVE)
            .await
            .unwrap()
            .status
            .unwrap_or_default()
            .phase
    }

    async fn vm_condition(&self, t: &str) -> Option<(String, String)> {
        self.vms()
            .get(VM)
            .await
            .unwrap()
            .status
            .unwrap_or_default()
            .conditions
            .into_iter()
            .find(|c| c.type_ == t)
            .map(|c| (c.status, c.reason))
    }

    async fn teardown(&self) {
        let strip = Patch::Merge(json!({ "metadata": { "finalizers": [] } }));
        let pp = PatchParams::default();
        let _ = self.moves().patch(MOVE, &pp, &strip).await;
        let _ = self.vms().patch(VM, &pp, &strip).await;
        if let Ok(list) = self.machines().list(&Default::default()).await {
            for m in list {
                let _ = self.machines().patch(&m.name_any(), &pp, &strip).await;
            }
        }
        let dp = DeleteParams::default();
        let _ = Api::<k8s_openapi::api::core::v1::Namespace>::all(self.admin.clone())
            .delete(&self.ns, &dp)
            .await;
        let _ = Api::<VMClass>::all(self.admin.clone())
            .delete(&self.class, &dp)
            .await;
        let _ = Api::<VMImage>::all(self.admin.clone())
            .delete(&self.image, &dp)
            .await;
    }
}

/// Admitted, moved and switched: the whole controller side of a move.
#[tokio::test]
#[ignore = "needs a real API server: see the module docs"]
async fn live_a_move_runs_from_admission_to_switch() {
    let w = World::new().await;
    w.running_vm_on_source().await;
    w.create_host(DESTINATION).await;
    let id = w.create_move().await;
    let dest = destination_machine_name(VM, &id);

    // Admitted, with the destination and its placement recorded.
    w.reconcile_move().await;
    let status = w.moves().get(MOVE).await.unwrap().status.unwrap();
    assert_eq!(status.phase, MovePhase::Preparing, "{status:?}");
    assert_eq!(status.destination.as_deref(), Some(DESTINATION));
    assert_eq!(
        status.destination_placement.unwrap().provider_name,
        DESTINATION
    );

    // The VM is held, and shows it.
    w.reconcile_vm().await;
    assert_eq!(
        w.vm_condition(condition_types::MIGRATING).await,
        Some(("True".into(), condition_reasons::MOVING.into()))
    );

    // The source is marked, then the destination machine is created with its identity.
    w.reconcile_move().await;
    let src = w.machines().get(VM).await.unwrap();
    assert_eq!(src.spec.move_out.as_ref().unwrap().move_id, id);
    w.reconcile_move().await;
    let d = w
        .machines()
        .get(&dest)
        .await
        .expect("the destination machine");
    let identity = d.spec.identity.as_ref().unwrap();
    assert_eq!(
        (identity.name.as_str(), identity.uid.as_str()),
        (VM, src.uid().unwrap().as_str())
    );
    assert_eq!(d.spec.move_in.as_ref().unwrap().move_id, id);
    assert_eq!(d.spec.provider_ref.name, DESTINATION);
    assert_eq!(
        d.owner_references()[0].name,
        VM,
        "the VM owns the destination too"
    );

    // Each host publishes its certificate; the controller pins each to the other.
    w.host_reports(
        VM,
        json!({ "moveOut": { "moveId": id, "phase": "Preparing", "certificate": "SRC" } }),
    )
    .await;
    w.host_reports(
        &dest,
        json!({ "moveIn": { "moveId": id, "phase": "Listening",
        "certificate": "DST", "endpoint": "192.0.2.12:7443" } }),
    )
    .await;
    w.reconcile_move().await;
    let peer = w
        .machines()
        .get(VM)
        .await
        .unwrap()
        .spec
        .move_out
        .unwrap()
        .peer
        .unwrap();
    assert_eq!(
        (peer.certificate.as_str(), peer.endpoint.as_deref()),
        ("DST", Some("192.0.2.12:7443"))
    );
    assert_eq!(
        w.machines()
            .get(&dest)
            .await
            .unwrap()
            .spec
            .move_in
            .unwrap()
            .peer
            .unwrap()
            .certificate,
        "SRC"
    );

    // Copying, then the cutover once the precopy is done.
    w.host_reports(
        VM,
        json!({ "moveOut": { "moveId": id, "phase": "Copying" } }),
    )
    .await;
    w.reconcile_move().await;
    assert_eq!(w.phase().await, MovePhase::Copying);
    w.host_reports(
        VM,
        json!({ "moveOut": { "moveId": id, "phase": "Precopied" } }),
    )
    .await;
    w.reconcile_move().await;
    assert!(
        w.machines()
            .get(VM)
            .await
            .unwrap()
            .spec
            .move_out
            .unwrap()
            .cutover
    );
    assert_eq!(w.phase().await, MovePhase::HandingOver);
    w.reconcile_vm().await;
    assert_eq!(
        w.vm_condition(condition_types::READY).await,
        Some(("False".into(), condition_reasons::MOVING.into())),
        "the guest is paused at cutover"
    );

    // Commit only once the source has sent and the destination received.
    w.host_reports(VM, json!({ "moveOut": { "moveId": id, "phase": "Sent" } }))
        .await;
    w.reconcile_move().await;
    assert!(
        !w.machines()
            .get(&dest)
            .await
            .unwrap()
            .spec
            .move_in
            .unwrap()
            .commit
    );
    w.host_reports(
        &dest,
        json!({ "moveIn": { "moveId": id, "phase": "Received" } }),
    )
    .await;
    w.reconcile_move().await;
    assert!(
        w.machines()
            .get(&dest)
            .await
            .unwrap()
            .spec
            .move_in
            .unwrap()
            .commit
    );

    // The destination runs the guest: the VM reconciler switches the VM, in one write.
    w.host_reports(
        &dest,
        json!({ "moveIn": { "moveId": id, "phase": "Running" },
                                  "observedPowerState": "PoweredOn" }),
    )
    .await;
    w.reconcile_move().await;
    w.reconcile_vm().await;
    let s = w.vms().get(VM).await.unwrap().status.unwrap();
    assert_eq!(s.scheduled.unwrap().provider_name, DESTINATION);
    assert_eq!(s.infrastructure_ref.unwrap().name, dest);

    // The source goes, and the move succeeds.
    w.reconcile_move().await;
    assert!(
        w.machines().get_opt(VM).await.unwrap().is_none(),
        "the source machine is deleted"
    );
    w.reconcile_move().await;
    assert_eq!(w.phase().await, MovePhase::Succeeded);

    // A normal pass keeps the VM where it went, and keeps the identity the move wrote.
    for _ in 0..MAX_PASSES {
        w.reconcile_vm().await;
    }
    let s = w.vms().get(VM).await.unwrap().status.unwrap();
    assert_eq!(
        s.scheduled.unwrap().provider_name,
        DESTINATION,
        "no drift, no recreate"
    );
    assert_eq!(s.infrastructure_ref.unwrap().name, dest);
    assert!(w.vm_condition(condition_types::MIGRATING).await.is_none());
    let d = w.machines().get(&dest).await.unwrap();
    assert!(d.metadata.deletion_timestamp.is_none());
    assert_eq!(
        d.spec.identity.unwrap().name,
        VM,
        "the VM reconciler's apply keeps the identity"
    );
    w.teardown().await;
}

/// A failure before commit aborts: the source resumes, the destination goes, the VM stays.
#[tokio::test]
#[ignore = "needs a real API server: see the module docs"]
async fn live_a_failure_before_commit_aborts_and_leaves_the_vm_where_it_was() {
    let w = World::new().await;
    w.running_vm_on_source().await;
    w.create_host(DESTINATION).await;
    let id = w.create_move().await;
    let dest = destination_machine_name(VM, &id);
    for _ in 0..3 {
        w.reconcile_move().await;
    }
    assert!(w.machines().get_opt(&dest).await.unwrap().is_some());
    w.host_reports(
        &dest,
        json!({ "moveIn": { "moveId": id, "phase": "Failed",
        "message": "no space left on the destination" } }),
    )
    .await;
    w.reconcile_move().await;
    let status = w.moves().get(MOVE).await.unwrap().status.unwrap();
    assert_eq!(status.phase, MovePhase::Failed);
    let failed = status
        .conditions
        .iter()
        .find(|c| c.type_ == "Failed")
        .unwrap();
    assert_eq!(failed.reason, "Aborted");
    assert!(
        failed.message.contains("no space left"),
        "{}",
        failed.message
    );
    assert!(
        w.machines()
            .get(VM)
            .await
            .unwrap()
            .spec
            .move_out
            .unwrap()
            .abort,
        "the source resumes"
    );
    let d = w.machines().get_opt(&dest).await.unwrap();
    assert!(
        d.is_none_or(|d| d.metadata.deletion_timestamp.is_some()),
        "the destination goes"
    );
    for _ in 0..MAX_PASSES {
        w.reconcile_vm().await;
    }
    let s = w.vms().get(VM).await.unwrap().status.unwrap();
    assert_eq!(s.scheduled.unwrap().provider_name, SOURCE);
    assert!(w.vm_condition(condition_types::MIGRATING).await.is_none());
    w.teardown().await;
}

/// Without the move-fields policy bound in Deny, nothing moves.
#[tokio::test]
#[ignore = "needs a real API server: see the module docs"]
async fn live_without_the_policy_binding_nothing_moves() {
    let w = World::new().await;
    w.running_vm_on_source().await;
    w.create_host(DESTINATION).await;
    let bindings: Api<ValidatingAdmissionPolicyBinding> = Api::all(w.admin.clone());
    let saved = bindings
        .get(MOVE_FIELDS_POLICY)
        .await
        .expect("this suite needs the move-fields policy and its binding installed");
    bindings
        .delete(MOVE_FIELDS_POLICY, &DeleteParams::default())
        .await
        .expect("remove the binding");
    w.create_move().await;
    w.reconcile_move().await;
    let mut restore = saved.clone();
    restore.metadata.resource_version = None;
    restore.metadata.uid = None;
    restore.metadata.creation_timestamp = None;
    restore.metadata.managed_fields = None;
    bindings
        .create(&PostParams::default(), &restore)
        .await
        .expect("restore the binding");
    let status = w.moves().get(MOVE).await.unwrap().status.unwrap();
    assert_eq!(status.phase, MovePhase::Rejected);
    let admitted = status
        .conditions
        .iter()
        .find(|c| c.type_ == "Admitted")
        .unwrap();
    assert_eq!(admitted.reason, "MoveFieldsUnguarded");
    assert!(w.machines().get(VM).await.unwrap().spec.move_out.is_none());
    w.teardown().await;
}
