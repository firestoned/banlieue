// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! A sealed disk opens only with its own vTPM, on Azure Trusted Launch: the
//! cross-member negative test (roadmap 18 invariant 2; ADR-0088, ADR-0165
//! Decision 4; roadmap 23 phase F), the Azure port of
//! `banlieue-provider-cloud-hypervisor/tests/e2e_sealing_isolation.rs`.
//!
//! Every clone of one sealed image formats the same partition, so isolation
//! rests on each member's volume key being sealed to its own vTPM. On Azure a
//! Trusted Launch VM's vTPM state lives in its **VM guest state (VMGS)**,
//! whose lifecycle Microsoft ties to the OS disk, and a VM can be created
//! from a snapshot that carries it. So this suite copies a sealed member's
//! disk two ways:
//!
//! 1. member A is created through banlieue from a sealed image on a
//!    `tpmEnabled` class, reaches `GuestReady`, and its probe (below) shows
//!    `COS_PERSISTENT` mounted from a device-mapper device: unlocked;
//! 2. A is powered off through banlieue (deallocated) and its OS disk
//!    snapshotted;
//! 3. **fresh vTPM**: the snapshot's bytes, and nothing else, are copied into
//!    a new upload disk and booted as a Trusted Launch VM. Azure gives it a
//!    new VMGS, so this is "another member's vTPM". It **must never unlock**:
//!    the run fails if its probe shows an unlocked partition, and passes only
//!    when Kairos prints its unlock failure;
//! 4. **snapshot route**: a managed disk created from the snapshot, which may
//!    carry A's VMGS, is booted the same way. Its outcome is **recorded, not
//!    asserted**: it answers whether a principal allowed to snapshot disks in
//!    the resource group can clone a member's vTPM along with its disk (the
//!    threat model's accepted risk on Azure sealing). Inconclusive (neither
//!    an unlocked probe nor an unlock failure) fails the run;
//! 5. A is powered on again through banlieue and unlocks: so step 3 failed
//!    because of the vTPM, not because the disk was damaged.
//!
//! **Two identities.** A is banlieue's: created, powered and deleted only
//! through Kubernetes. Steps 2 to 4 are what a subscription principal can do
//! by hand, so they run as the `az` CLI's signed-in principal (`az login`),
//! which needs snapshot, disk and VM write and NIC create on the
//! `Provider`'s resource group and join on its subnet. banlieue's own roles
//! can do none of it: the provider role holds no snapshot or disk write, and
//! the publisher's is scoped to the gallery's resource group. `azcopy` copies
//! the bytes for step 3, server to server, through two SAS URLs that live
//! only for the copy and are revoked after it.
//!
//! ```sh
//! export KUBECONFIG=~/.kube/<cluster>.yaml
//! az login                              # a principal that may snapshot (see above)
//! BANLIEUE_E2E_PROVIDER=<provider>      # an azure Provider
//! BANLIEUE_E2E_IMAGE=<vmimage>          # firstBootSealing, with the probe below
//! BANLIEUE_E2E_CLASS=<vmclass>          # tpmEnabled
//!   make azure-sealing-isolation-e2e
//! ```
//!
//! **The image needs a signed boot chain** (Trusted Launch always runs
//! Secure Boot; Kairos Hadron is refused, see the Azure guide) **and one probe
//! stage**, so the console says whether the guest unlocked its persistent
//! partition. Add this layer to the image's cloud configs (test-only;
//! production images do not need it). It writes to `/dev/kmsg`, which Azure's
//! serial log keeps (a line written to `/dev/ttyS0` is lost once `agetty`
//! starts, ADR-0163 finding 6):
//!
//! ```yaml
//! #cloud-config
//! stages:
//!   boot:
//!     - name: banlieue-e2e-persistent-probe
//!       if: "[ -f /run/cos/active_mode ] || [ -f /run/cos/passive_mode ]"
//!       commands:
//!         - echo "banlieue-e2e-persistent=$(findmnt -no SOURCE /usr/local || echo none)" > /dev/kmsg
//! ```
//!
//! The serial log is read with `az vm boot-diagnostics get-boot-log`; the
//! VMs this suite creates enable managed boot diagnostics and restart once,
//! so their whole boot is in it.
//!
//! Optional: `BANLIEUE_E2E_NAMESPACE` (default `banlieue-system`; must be
//! the Provider's namespace).
//!
//! Every run names its objects and Azure resources with a unique prefix,
//! removes exactly those including after a failure, and reports anything
//! left in the resource group.
//!
//! **Cost guard** (ADR-0158 Decision 8): before it creates anything, a run
//! lists the resource group and fails, naming each one, on what an earlier
//! run left: a resource carrying this suite's own `e2e-run` tag with an
//! `e2e-az-iso-` value (the copies it makes with `az`), or a VM, NIC or
//! disk the `Provider` made for an `AzureVirtualMachine` in the suite's
//! namespace that no longer exists (ARM names those from the owner's UID,
//! so the `Provider`'s own tags are the marker). It never deletes them. Unset variables, a missing `az` or `azcopy`,
//! or an `az` that cannot read the resource group fail the run: this suite
//! never skips. Not yet run live (written 2026-12-02, waiting on a signed
//! sealed image).

use std::process::Command;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use banlieue_api::banlieue::{Provider, VMImage, VirtualMachine};
use banlieue_api::infrastructure::AzureVirtualMachine;
use std::collections::{BTreeMap, BTreeSet};

use banlieue_azure::vm::{os_disk_name, vm_name};
use banlieue_cloud::leftovers::{Leftover, ensure_none_left, orphaned, tagged_with_prefix};
use banlieue_cloud::sweep::Tagged;
use banlieue_provider_azure::reconciler::provider::LABEL_NAME;
use banlieue_provider_azure::reconciler::resources::OWNER_KIND;
use futures::FutureExt as _;
use k8s_openapi::apimachinery::pkg::apis::meta::v1::Condition;
use kube::api::{Api, DeleteParams, ListParams, Patch, PatchParams, PostParams};
use kube::{Client, ResourceExt};
use serde_json::{Value, json};

/// A sealed member to `GuestReady`: a create took 61 s unsealed on
/// 2026-11-26 and up to 330 s in the trial; sealing adds a reboot.
const PROVISION_TIMEOUT: Duration = Duration::from_secs(25 * 60);
/// Deallocate, start, VM delete: a minute or two each at ARM.
const TRANSITION_TIMEOUT: Duration = Duration::from_secs(10 * 60);
/// How long a copy gets to either unlock or say it cannot: a boot, Kairos's
/// unlock retries, and the serial log trailing the console by a minute.
const COPY_VERDICT_TIMEOUT: Duration = Duration::from_secs(15 * 60);
/// Every poll is an ARM read (or an `az` call that makes several).
const POLL: Duration = Duration::from_secs(15);
/// A SAS lives only for the copy; a 30 GiB server-side copy takes minutes.
const SAS_SECONDS: u32 = 3600;
/// A managed disk exported as a page blob is a fixed VHD: its bytes plus the
/// 512-byte footer, which an upload disk's size must include.
const VHD_FOOTER_BYTES: u64 = 512;
/// The probe line the image prints on every installed boot.
const PROBE_PREFIX: &str = "banlieue-e2e-persistent=";
/// What an unlocked `COS_PERSISTENT` is mounted from.
const MAPPED_SOURCE_PREFIX: &str = "/dev/mapper/";
/// What Kairos's initramfs prints when it cannot unlock a sealed partition
/// (immucore, Kairos v4.4), seen under Cloud Hypervisor and QEMU.
const UNLOCK_FAILED: &str = "failed to unlock partition COS_PERSISTENT";
/// Serial-log lines worth showing when a boot did not go as expected.
const CONSOLE_HINTS: [&str; 7] = [
    "KAIROS BOOT FAILED",
    "IMMUCORE BOOT FAILED",
    UNLOCK_FAILED,
    "unlock",
    "TPM",
    "kcrypt",
    PROBE_PREFIX,
];
const CONSOLE_HINT_LINES: usize = 20;
const DEFAULT_NAMESPACE: &str = "banlieue-system";
/// Tag on every Azure resource this suite creates by hand.
const RUN_TAG: &str = "e2e-run";
/// What every run's prefix, and so every `RUN_TAG` value, starts with.
const RUN_PREFIX: &str = "e2e-az-iso-";
/// This suite's name, in the cost guard's failure.
const SUITE: &str = "e2e_sealing_isolation";
const DEALLOCATED: &str = "PowerState/deallocated";

// ---------------------------------------------------------------------------
// Settings and small helpers
// ---------------------------------------------------------------------------

struct Settings {
    provider: String,
    image: String,
    class: String,
    namespace: String,
}

fn required(name: &str) -> String {
    std::env::var(name).unwrap_or_else(|_| {
        panic!("{name} is not set; see the module docs of tests/e2e_sealing_isolation.rs")
    })
}

fn settings() -> Settings {
    Settings {
        provider: required("BANLIEUE_E2E_PROVIDER"),
        image: required("BANLIEUE_E2E_IMAGE"),
        class: required("BANLIEUE_E2E_CLASS"),
        namespace: std::env::var("BANLIEUE_E2E_NAMESPACE")
            .unwrap_or_else(|_| DEFAULT_NAMESPACE.into()),
    }
}

fn condition_true(conditions: &[Condition], kind: &str) -> bool {
    conditions
        .iter()
        .any(|c| c.type_ == kind && c.status == "True")
}

async fn wait_for<T, F, Fut>(what: &str, timeout: Duration, mut check: F) -> T
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Option<T>>,
{
    let start = Instant::now();
    loop {
        if let Some(v) = check().await {
            eprintln!("  ✓ {what} ({}s)", start.elapsed().as_secs());
            return v;
        }
        assert!(
            start.elapsed() < timeout,
            "timed out after {}s waiting for {what}",
            timeout.as_secs()
        );
        tokio::time::sleep(POLL).await;
    }
}

/// Every probe value printed in `text`, in order.
fn probes(text: &str) -> Vec<String> {
    text.lines()
        .filter_map(|l| {
            l.split_once(PROBE_PREFIX)
                .map(|(_, v)| v.split_whitespace().next().unwrap_or("").to_string())
        })
        .collect()
}

fn unlocked(probe: &str) -> bool {
    probe.starts_with(MAPPED_SOURCE_PREFIX)
}

/// The console lines that explain a boot, for a failure message.
fn hints(text: &str) -> String {
    let lines: Vec<&str> = text
        .lines()
        .filter(|l| CONSOLE_HINTS.iter().any(|h| l.contains(h)))
        .collect();
    let from = lines.len().saturating_sub(CONSOLE_HINT_LINES);
    lines[from..].join("\n    ")
}

/// What a copy's boot showed.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Verdict {
    /// The probe printed a device-mapper source.
    Unlocked(String),
    /// Kairos printed its unlock failure, or the probe printed a plain device.
    DidNotUnlock(String),
}

/// The verdict `text` already holds, if any. An unlocked probe wins over an
/// unlock failure: a guest that unlocked on a retry did unlock.
fn verdict(text: &str) -> Option<Verdict> {
    let seen = probes(text);
    if let Some(p) = seen.iter().find(|p| unlocked(p)) {
        return Some(Verdict::Unlocked(p.clone()));
    }
    if text.contains(UNLOCK_FAILED) {
        return Some(Verdict::DidNotUnlock(UNLOCK_FAILED.to_string()));
    }
    seen.last()
        .map(|p| Verdict::DidNotUnlock(format!("{PROBE_PREFIX}{p}")))
}

// ---------------------------------------------------------------------------
// The az CLI, as the signed-in principal
// ---------------------------------------------------------------------------

/// `az` against the Provider's subscription. Every call is logged without its
/// output, which may hold a SAS.
struct Az {
    subscription: String,
    resource_group: String,
    location: String,
}

impl Az {
    fn run(&self, args: &[&str]) -> Result<String, String> {
        let out = Command::new("az")
            .args(args)
            .args(["--subscription", &self.subscription, "--only-show-errors"])
            .output()
            .map_err(|e| format!("running az: {e}"))?;
        if !out.status.success() {
            return Err(format!(
                "az {}: {}",
                args.iter().take(3).copied().collect::<Vec<_>>().join(" "),
                String::from_utf8_lossy(&out.stderr).trim()
            ));
        }
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    }

    fn must(&self, args: &[&str]) -> String {
        self.run(args).unwrap_or_else(|e| panic!("{e}"))
    }

    fn json(&self, args: &[&str]) -> Value {
        let mut with = args.to_vec();
        with.extend(["--output", "json"]);
        serde_json::from_str(&self.must(&with)).expect("az JSON output")
    }

    /// Fail in seconds if `az` or `azcopy` is missing or cannot read the
    /// resource group.
    fn require_access(&self) {
        let azcopy = Command::new("azcopy").arg("--version").output();
        assert!(
            azcopy.is_ok_and(|o| o.status.success()),
            "azcopy is not installed: step 3 copies the disk with it"
        );
        self.run(&["group", "show", "--name", &self.resource_group])
            .unwrap_or_else(|e| {
                panic!("az cannot read resource group {}: {e}", self.resource_group)
            });
        eprintln!(
            "  ✓ az: resource group {} readable as the signed-in principal",
            self.resource_group
        );
    }

    fn power_state(&self, vm: &str) -> Option<String> {
        let v = self
            .run(&[
                "vm",
                "get-instance-view",
                "--resource-group",
                &self.resource_group,
                "--name",
                vm,
                "--query",
                "instanceView.statuses[?starts_with(code, 'PowerState/')].code | [0]",
                "--output",
                "tsv",
            ])
            .ok()?;
        Some(v.trim().to_string())
    }

    /// The VM's serial log; empty while there is none.
    fn boot_log(&self, vm: &str) -> String {
        self.run(&[
            "vm",
            "boot-diagnostics",
            "get-boot-log",
            "--resource-group",
            &self.resource_group,
            "--name",
            vm,
        ])
        .unwrap_or_default()
    }

    /// A full snapshot of `disk_id`, tagged with the run.
    fn snapshot(&self, name: &str, disk_id: &str, run: &str) -> Value {
        self.json(&[
            "snapshot",
            "create",
            "--resource-group",
            &self.resource_group,
            "--location",
            &self.location,
            "--name",
            name,
            "--source",
            disk_id,
            "--incremental",
            "false",
            "--tags",
            &format!("{RUN_TAG}={run}"),
        ])
    }

    /// A managed disk from the snapshot: whatever the snapshot carries.
    fn disk_from_snapshot(&self, name: &str, snapshot_id: &str, zone: &str, sku: &str, run: &str) {
        self.must(&[
            "disk",
            "create",
            "--resource-group",
            &self.resource_group,
            "--location",
            &self.location,
            "--name",
            name,
            "--source",
            snapshot_id,
            "--zone",
            zone,
            "--sku",
            sku,
            "--tags",
            &format!("{RUN_TAG}={run}"),
        ]);
    }

    /// A new upload disk holding the snapshot's bytes and nothing else, so
    /// Azure gives a VM booted from it a fresh guest state.
    fn disk_bytes_only(
        &self,
        name: &str,
        snapshot: &str,
        size_bytes: u64,
        zone: &str,
        sku: &str,
        run: &str,
    ) {
        let rg = self.resource_group.as_str();
        let upload_bytes = (size_bytes + VHD_FOOTER_BYTES).to_string();
        let sas_seconds = SAS_SECONDS.to_string();
        self.must(&[
            "disk",
            "create",
            "--resource-group",
            rg,
            "--location",
            &self.location,
            "--name",
            name,
            "--upload-type",
            "Upload",
            "--upload-size-bytes",
            &upload_bytes,
            "--hyper-v-generation",
            "V2",
            "--security-type",
            "TrustedLaunch",
            "--zone",
            zone,
            "--sku",
            sku,
            "--tags",
            &format!("{RUN_TAG}={run}"),
        ]);
        let read = self.must(&[
            "snapshot",
            "grant-access",
            "--resource-group",
            rg,
            "--name",
            snapshot,
            "--duration-in-seconds",
            &sas_seconds,
            "--query",
            "accessSas",
            "--output",
            "tsv",
        ]);
        let write = self.must(&[
            "disk",
            "grant-access",
            "--resource-group",
            rg,
            "--name",
            name,
            "--access-level",
            "Write",
            "--duration-in-seconds",
            &sas_seconds,
            "--query",
            "accessSas",
            "--output",
            "tsv",
        ]);
        let copied = Command::new("azcopy")
            .args(["copy", read.trim(), write.trim(), "--blob-type", "PageBlob"])
            .args(["--log-level", "ERROR", "--output-level", "quiet"])
            .status();
        // Revoke both before judging the copy, so a failed copy leaves no SAS.
        let _ = self.run(&[
            "disk",
            "revoke-access",
            "--resource-group",
            rg,
            "--name",
            name,
        ]);
        let _ = self.run(&[
            "snapshot",
            "revoke-access",
            "--resource-group",
            rg,
            "--name",
            snapshot,
        ]);
        assert!(
            copied.is_ok_and(|s| s.success()),
            "azcopy could not copy the snapshot into the upload disk"
        );
    }

    /// A Trusted Launch VM booting `disk`, no public IP, deleting its disk and
    /// NIC with it; then managed boot diagnostics and one restart, so the
    /// serial log holds a whole boot.
    fn boot_disk(&self, vm: &str, disk: &str, copy: &CopyTarget, run: &str) {
        let rg = self.resource_group.as_str();
        self.must(&[
            "vm",
            "create",
            "--resource-group",
            rg,
            "--location",
            &self.location,
            "--name",
            vm,
            "--attach-os-disk",
            disk,
            "--os-type",
            "linux",
            "--security-type",
            "TrustedLaunch",
            "--enable-secure-boot",
            "true",
            "--enable-vtpm",
            "true",
            "--size",
            &copy.size,
            "--zone",
            &copy.zone,
            "--subnet",
            &copy.subnet_id,
            "--public-ip-address",
            "",
            "--nsg",
            "",
            "--os-disk-delete-option",
            "Delete",
            "--nic-delete-option",
            "Delete",
            "--tags",
            &format!("{RUN_TAG}={run}"),
        ]);
        self.must(&[
            "vm",
            "boot-diagnostics",
            "enable",
            "--resource-group",
            rg,
            "--name",
            vm,
        ]);
        self.must(&["vm", "restart", "--resource-group", rg, "--name", vm]);
    }

    /// Delete `vm` (with its disk and NIC) and then, by name, whatever is
    /// left of it; ignores what is already gone.
    fn delete_vm(&self, vm: &str) {
        let rg = self.resource_group.as_str();
        let _ = self.run(&[
            "vm",
            "delete",
            "--resource-group",
            rg,
            "--name",
            vm,
            "--yes",
            "--force-deletion",
            "true",
        ]);
    }

    fn delete(&self, kind: &str, name: &str) {
        let _ = self.run(&[
            kind,
            "delete",
            "--resource-group",
            &self.resource_group,
            "--name",
            name,
            "--yes",
        ]);
    }

    /// Every resource in the group, with its tags, as `az resource list`
    /// returns it.
    fn resources(&self) -> Vec<Listed> {
        let listed = self.json(&["resource", "list", "--resource-group", &self.resource_group]);
        listed
            .as_array()
            .map(|all| all.iter().map(Listed::from_json).collect())
            .unwrap_or_default()
    }

    /// The cost guard (ADR-0158 Decision 8, see the module docs): fails,
    /// naming each one, on what an earlier run left. Never deletes it.
    fn refuse_leftovers(&self, provider_tag: &str, namespace: &str, live: &BTreeSet<String>) {
        let listed = self.resources();
        let mut found: Vec<Leftover> = tagged_with_prefix(&listed, RUN_TAG, RUN_PREFIX)
            .into_iter()
            .map(|r| {
                Leftover::new(
                    &r.kind,
                    &r.name,
                    &format!("{RUN_TAG}={}", r.tag(RUN_TAG).unwrap_or("")),
                )
            })
            .collect();
        found.extend(
            orphaned(&listed, provider_tag, OWNER_KIND, namespace, live)
                .into_iter()
                .map(|r| Leftover::new(&r.kind, &r.name, "owner gone")),
        );
        let marker = format!(
            "{RUN_TAG}={RUN_PREFIX}*, or banlieue-provider={provider_tag} for an {OWNER_KIND} in {namespace} that is gone"
        );
        if let Err(message) = ensure_none_left(SUITE, &marker, &found) {
            panic!("{message}");
        }
    }

    /// Resources in the group whose name starts with `prefix`.
    fn leftovers(&self, prefix: &str) -> Vec<String> {
        let query = format!("[?starts_with(name, '{prefix}')].[type, name]");
        match self.run(&[
            "resource",
            "list",
            "--resource-group",
            &self.resource_group,
            "--query",
            &query,
            "--output",
            "tsv",
        ]) {
            Ok(out) => out.lines().map(|l| l.replace('\t', " ")).collect(),
            Err(e) => vec![format!("resource listing failed: {e}")],
        }
    }
}

/// One resource of `az resource list`: its name, type and tags.
struct Listed {
    name: String,
    kind: String,
    tags: BTreeMap<String, String>,
}

impl Listed {
    /// Reads one element of `az resource list --output json`.
    fn from_json(v: &Value) -> Self {
        let text = |key: &str| v[key].as_str().unwrap_or_default().to_string();
        let tags = v["tags"]
            .as_object()
            .map(|t| {
                t.iter()
                    .map(|(k, v)| (k.clone(), v.as_str().unwrap_or_default().to_string()))
                    .collect()
            })
            .unwrap_or_default();
        Self {
            name: text("name"),
            kind: text("type"),
            tags,
        }
    }
}

impl Tagged for Listed {
    fn tags(&self) -> &BTreeMap<String, String> {
        &self.tags
    }

    fn created(&self) -> Option<jiff::Timestamp> {
        None
    }
}

/// Where and how a copy boots: A's own zone, size, subnet and disk SKU.
struct CopyTarget {
    zone: String,
    size: String,
    subnet_id: String,
    disk_sku: String,
}

// ---------------------------------------------------------------------------
// One run's objects
// ---------------------------------------------------------------------------

struct Scratch {
    client: Client,
    s: Settings,
    prefix: String,
    az: Az,
    failure_domains: Vec<String>,
}

impl Scratch {
    async fn new() -> Self {
        let s = settings();
        let client = Client::try_default()
            .await
            .expect("no reachable cluster: set KUBECONFIG");
        let provider = Api::<Provider>::namespaced(client.clone(), &s.namespace)
            .get_opt(&s.provider)
            .await
            .expect("reading Providers")
            .unwrap_or_else(|| panic!("Provider {} not found", s.provider));
        let azure = provider
            .spec
            .connection
            .azure
            .clone()
            .unwrap_or_else(|| panic!("Provider {} has no spec.connection.azure", s.provider));
        assert!(
            provider
                .status
                .as_ref()
                .is_some_and(|st| condition_true(&st.conditions, "Ready")),
            "Provider {} is not Ready",
            s.provider
        );
        let failure_domains: Vec<String> = provider
            .status
            .as_ref()
            .map(|st| st.failure_domains.iter().map(|f| f.name.clone()).collect())
            .unwrap_or_default();
        assert!(
            !failure_domains.is_empty(),
            "Provider {} publishes no failure domains",
            s.provider
        );
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock after the epoch")
            .subsec_nanos();
        let prefix = format!("{RUN_PREFIX}{:x}{nanos:x}", std::process::id());
        eprintln!("  namespace: {}, prefix: {prefix}", s.namespace);
        let az = Az {
            subscription: azure.subscription_id,
            resource_group: azure.resource_group,
            location: azure.location,
        };
        az.require_access();
        let live: BTreeSet<String> =
            Api::<AzureVirtualMachine>::namespaced(client.clone(), &s.namespace)
                .list(&ListParams::default())
                .await
                .unwrap_or_else(|e| panic!("{SUITE}: listing AzureVirtualMachines: {e}"))
                .items
                .iter()
                .filter_map(ResourceExt::uid)
                .collect();
        az.refuse_leftovers(
            &format!("{}.{}", s.namespace, s.provider),
            &s.namespace,
            &live,
        );
        Self {
            client,
            s,
            prefix,
            az,
            failure_domains,
        }
    }

    fn name(&self, what: &str) -> String {
        format!("{}-{what}", self.prefix)
    }

    fn vms(&self) -> Api<VirtualMachine> {
        Api::namespaced(self.client.clone(), &self.s.namespace)
    }

    fn machines(&self) -> Api<AzureVirtualMachine> {
        Api::namespaced(self.client.clone(), &self.s.namespace)
    }

    async fn require_image(&self) {
        let image = Api::<VMImage>::all(self.client.clone())
            .get(&self.s.image)
            .await
            .unwrap_or_else(|e| panic!("VMImage {}: {e}", self.s.image));
        assert!(
            image.spec.first_boot_sealing.is_some(),
            "VMImage {} declares no firstBootSealing: nothing would seal",
            self.s.image
        );
        assert!(
            image.status.as_ref().is_some_and(|st| st
                .per_provider
                .iter()
                .any(|r| r.provider_name == self.s.provider && r.ready)),
            "VMImage {} is not ready for Provider {}",
            self.s.image,
            self.s.provider
        );
        eprintln!(
            "  ✓ VMImage {} seals and is ready for {}",
            self.s.image, self.s.provider
        );
    }

    async fn make_vm(&self, vm: &str) {
        let obj: VirtualMachine = serde_json::from_value(json!({
            "apiVersion": "banlieue.io/v1alpha1",
            "kind": "VirtualMachine",
            "metadata": { "name": vm },
            "spec": {
                "classRef": { "name": self.s.class },
                "imageRef": { "name": self.s.image },
                "placement": {
                    "failureDomainSelector": {
                        "matchExpressions": [{
                            "key": LABEL_NAME,
                            "operator": "In",
                            "values": self.failure_domains,
                        }]
                    }
                },
                "desiredPowerState": "PoweredOn",
                "migrationPolicy": "never",
            },
        }))
        .expect("VirtualMachine fixture");
        self.vms()
            .create(&PostParams::default(), &obj)
            .await
            .unwrap_or_else(|e| panic!("create VirtualMachine {vm}: {e}"));
    }

    async fn set_power(&self, vm: &str, state: &str) {
        self.vms()
            .patch(
                vm,
                &PatchParams::default(),
                &Patch::Merge(json!({ "spec": { "desiredPowerState": state } })),
            )
            .await
            .unwrap_or_else(|e| panic!("power {vm} {state}: {e}"));
    }

    async fn machine(&self, vm: &str) -> Option<AzureVirtualMachine> {
        self.machines().get_opt(vm).await.ok()?
    }

    async fn wait_guest_ready(&self, vm: &str) -> AzureVirtualMachine {
        wait_for(&format!("{vm} GuestReady"), PROVISION_TIMEOUT, || async {
            let m = self.machine(vm).await?;
            let st = m.status.as_ref()?;
            condition_true(&st.conditions, "GuestReady").then_some(m)
        })
        .await
    }

    /// Wait for a probe in `vm`'s serial log, past the first `since` probes
    /// (all of them when the log was reset), and return it.
    async fn wait_probe(&self, what: &str, vm: &str, since: usize) -> String {
        wait_for(what, PROVISION_TIMEOUT, || async {
            let seen = probes(&self.az.boot_log(vm));
            let fresh = if seen.len() < since { 0 } else { since };
            seen.get(fresh..)?.last().cloned()
        })
        .await
    }

    async fn wait_power(&self, vm: &str, code: &str) {
        wait_for(&format!("{vm} {code}"), TRANSITION_TIMEOUT, || async {
            (self.az.power_state(vm)? == code).then_some(())
        })
        .await;
    }

    /// Wait for a copy's verdict from its serial log.
    async fn wait_verdict(&self, what: &str, vm: &str) -> (Verdict, String) {
        wait_for(what, COPY_VERDICT_TIMEOUT, || async {
            let text = self.az.boot_log(vm);
            verdict(&text).map(|v| (v, hints(&text)))
        })
        .await
    }

    /// Delete this run's objects and Azure resources; report anything left.
    async fn teardown(&self, a: &str) {
        eprintln!("  tearing down {}", self.prefix);
        for vm in [self.name("fresh"), self.name("snap")] {
            self.az.delete_vm(&vm);
        }
        for disk in [self.name("fresh-disk"), self.name("snap-disk")] {
            self.az.delete("disk", &disk);
        }
        self.az.delete("snapshot", &self.name("a-snap"));
        let _ = self.vms().delete(a, &DeleteParams::background()).await;
        let deadline = Instant::now() + TRANSITION_TIMEOUT;
        while self.machine(a).await.is_some() && Instant::now() < deadline {
            tokio::time::sleep(POLL).await;
        }
        let left = self.az.leftovers(&self.prefix);
        if !left.is_empty() {
            eprintln!("  ⚠ LEFT AT ARM: {}", left.join(", "));
        }
    }
}

// ---------------------------------------------------------------------------
// The test
// ---------------------------------------------------------------------------

/// A sealed member's disk does not open under a fresh vTPM; the snapshot
/// route's outcome is recorded.
#[tokio::test]
#[ignore = "needs an Azure subscription, banlieue serving it, az and azcopy: see the module docs"]
async fn a_sealed_disk_does_not_open_with_another_vtpm() {
    let s = Scratch::new().await;
    s.require_image().await;
    let a = s.name("a");

    let outcome = std::panic::AssertUnwindSafe(isolation_case(&s, &a))
        .catch_unwind()
        .await;
    s.teardown(&a).await;
    if let Err(p) = outcome {
        std::panic::resume_unwind(p);
    }
}

async fn isolation_case(s: &Scratch, a: &str) {
    let rg = s.az.resource_group.clone();

    // 1. A seals through banlieue and unlocks with its own vTPM.
    s.make_vm(a).await;
    let machine = s.wait_guest_ready(a).await;
    let uid = machine.uid().expect("A's AzureVirtualMachine has a UID");
    let a_vm = vm_name(&uid);
    let probe = s
        .wait_probe(
            "A's serial log to report its persistent partition",
            &a_vm,
            0,
        )
        .await;
    assert!(
        unlocked(&probe),
        "member A is GuestReady but its persistent partition is not unlocked \
         ({PROBE_PREFIX}{probe}); the image's probe or its sealing is wrong:\n    {}",
        hints(&s.az.boot_log(&a_vm))
    );
    eprintln!("  ✓ A unlocked COS_PERSISTENT with its own vTPM ({probe})");
    let target = CopyTarget {
        zone: machine.spec.zone.clone(),
        size: machine.spec.size.clone(),
        subnet_id: machine.spec.subnet_id.clone(),
        disk_sku: machine.spec.os_disk_sku.clone(),
    };

    // 2. A off (deallocated); its OS disk snapshotted.
    let probes_before = probes(&s.az.boot_log(&a_vm)).len();
    s.set_power(a, "PoweredOff").await;
    s.wait_power(&a_vm, DEALLOCATED).await;
    let disk_id = s.az.json(&[
        "disk",
        "show",
        "--resource-group",
        &rg,
        "--name",
        &os_disk_name(&uid),
    ])["id"]
        .as_str()
        .expect("A's OS disk ID")
        .to_string();
    let snap_name = s.name("a-snap");
    let snap = s.az.snapshot(&snap_name, &disk_id, &s.prefix);
    let snap_id = snap["id"].as_str().expect("snapshot ID").to_string();
    let snap_bytes = snap["diskSizeBytes"].as_u64().expect("snapshot size");
    eprintln!(
        "  ✓ A's sealed OS disk snapshotted ({} GiB; securityProfile {})",
        snap_bytes >> 30,
        snap.get("securityProfile").unwrap_or(&Value::Null)
    );

    // 3. Fresh vTPM: the bytes alone, in a new disk.
    let fresh_disk = s.name("fresh-disk");
    let fresh_vm = s.name("fresh");
    s.az.disk_bytes_only(
        &fresh_disk,
        &snap_name,
        snap_bytes,
        &target.zone,
        &target.disk_sku,
        &s.prefix,
    );
    s.az.boot_disk(&fresh_vm, &fresh_disk, &target, &s.prefix);
    // 4. Snapshot route, booted alongside: whatever the snapshot carries.
    let snap_disk = s.name("snap-disk");
    let snap_vm = s.name("snap");
    s.az.disk_from_snapshot(
        &snap_disk,
        &snap_id,
        &target.zone,
        &target.disk_sku,
        &s.prefix,
    );
    s.az.boot_disk(&snap_vm, &snap_disk, &target, &s.prefix);

    let (fresh, fresh_hints) = s
        .wait_verdict("the fresh-vTPM copy's verdict", &fresh_vm)
        .await;
    if let Verdict::Unlocked(p) = &fresh {
        panic!(
            "ISOLATION BROKEN: A's sealed disk unlocked under a fresh vTPM \
             ({PROBE_PREFIX}{p}):\n    {fresh_hints}"
        );
    }
    eprintln!("  ✓ the fresh-vTPM copy did not unlock ({fresh:?})\n    {fresh_hints}");

    let (snapshot, snap_hints) = s
        .wait_verdict("the snapshot copy's verdict", &snap_vm)
        .await;
    match &snapshot {
        Verdict::Unlocked(p) => eprintln!(
            "  RESULT snapshot route: UNLOCKED ({PROBE_PREFIX}{p}). A snapshot of a member's OS \
             disk carries its vTPM: whoever may snapshot disks in resource group {rg} can open \
             a sealed member's data.\n    {snap_hints}"
        ),
        Verdict::DidNotUnlock(why) => eprintln!(
            "  RESULT snapshot route: did not unlock ({why}). The snapshot did not carry A's \
             vTPM.\n    {snap_hints}"
        ),
    }
    s.az.delete_vm(&fresh_vm);
    s.az.delete_vm(&snap_vm);

    // 5. A again, with its own vTPM: the disk was not damaged.
    s.set_power(a, "PoweredOn").await;
    let again = s
        .wait_probe(
            "A's serial log after power-on, with its own vTPM",
            &a_vm,
            probes_before,
        )
        .await;
    assert!(
        unlocked(&again),
        "A no longer unlocks with its own vTPM ({PROBE_PREFIX}{again}): the snapshot, not \
         the vTPM, may explain step 3.\n    {}",
        hints(&s.az.boot_log(&a_vm))
    );
    eprintln!("  ✓ A unlocked again with its own vTPM ({again})");
    eprintln!(
        "  RESULT a sealed disk opens under a fresh vTPM: no; through a snapshot: {}",
        if matches!(snapshot, Verdict::Unlocked(_)) {
            "yes"
        } else {
            "no"
        }
    );
}

// ---------------------------------------------------------------------------
// Offline checks of the verdict logic (these run in `cargo test`)
// ---------------------------------------------------------------------------

#[test]
fn an_unlocked_probe_is_a_verdict_even_after_an_unlock_failure() {
    let log = format!(
        "[ 3.1] {UNLOCK_FAILED}_LUKS: passphrase does not match\n\
         [ 9.2] {PROBE_PREFIX}/dev/mapper/luks-1234\n"
    );
    assert_eq!(
        verdict(&log),
        Some(Verdict::Unlocked("/dev/mapper/luks-1234".into()))
    );
}

#[test]
fn an_unlock_failure_without_a_probe_did_not_unlock() {
    let log = format!("[ 3.1] {UNLOCK_FAILED}_LUKS: passphrase does not match\n");
    assert!(matches!(verdict(&log), Some(Verdict::DidNotUnlock(_))));
}

#[test]
fn a_plain_device_probe_did_not_unlock() {
    let log = format!("[ 9.2] {PROBE_PREFIX}/dev/sda5\n");
    assert_eq!(
        verdict(&log),
        Some(Verdict::DidNotUnlock(format!("{PROBE_PREFIX}/dev/sda5")))
    );
}

#[test]
fn a_log_without_either_line_has_no_verdict_yet() {
    assert_eq!(verdict("[ 1.0] Linux version 6.12\n"), None);
}

#[test]
fn a_probe_keeps_only_its_value_from_a_kernel_log_line() {
    let line = format!("[   12.345678] {PROBE_PREFIX}/dev/mapper/x trailing\n");
    assert_eq!(probes(&line), vec!["/dev/mapper/x".to_string()]);
}
