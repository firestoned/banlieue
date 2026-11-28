// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! An in-memory EC2 for the publisher's calls, for unit tests (ADR-0162
//! Decision 9; the counterpart of [`crate::fake::FakeEc2`]).
//!
//! It refuses what EC2 refuses (rules/testing.md, rule 1), each refusal the
//! fault EC2 answers run through [`classify`]:
//!
//! - **A reused client token with other parameters** on `ImportSnapshot`:
//!   `IdempotentParameterMismatch` (400); the same token and parameters
//!   return the same task.
//! - **The task's tags do not reach its snapshot** (seen in the roadmap 24
//!   spike): a snapshot is untagged until `CreateTags`, so the Job must tag
//!   it.
//! - **A snapshot VM Import produces is encrypted** (`Encrypted=true`).
//! - **`RegisterImage` from a snapshot that does not exist**:
//!   `InvalidSnapshot.NotFound` (400). **A name already in use** among the
//!   account's AMIs: `InvalidAMIName.Duplicated` (400), which the Job reads
//!   as "adopt the existing AMI".
//! - **`DeleteSnapshot` of one an AMI still uses**: `InvalidSnapshot.InUse`
//!   (400). Deregister first.
//! - **`CreateTags` on a resource that does not exist**: a `.NotFound`
//!   (400).
//! - **Throttling**: `RequestLimitExceeded` (503) for the next calls of any
//!   method ([`FakeEc2Images::throttle_next`]).
//!
//! What EC2 allows, the fake allows: deregistering an AMI and deleting a
//! snapshot that are already gone succeed.
//!
//! An import is `active` until a test calls
//! [`FakeEc2Images::complete_task`] or [`FakeEc2Images::fail_task`].

use std::collections::BTreeMap;
use std::sync::{Mutex, PoisonError};

use async_trait::async_trait;

use crate::error::{AwsFault, Error, Result, classify};
use crate::publish::{
    Ec2ImageApi, ImageSummary, ImportSnapshotRequest, ImportSnapshotTask, ImportTaskState,
    RegisterImageRequest, SnapshotInfo, SnapshotState, import_snapshot, register_image,
};

const STATUS_BAD_REQUEST: u16 = 400;
const STATUS_THROTTLED: u16 = 503;
const FAKE_REQUEST_ID: &str = "fake-request";
/// Hex digits of a generated resource ID (the current 17-digit form).
const ID_HEX_DIGITS: usize = 17;
const COMPLETE_PERCENT: u8 = 100;
/// Gibibytes VM Import reports for a snapshot, when nothing says otherwise.
const FAKE_SNAPSHOT_GIB: u32 = 8;

struct Task {
    detail: ImportSnapshotTask,
    fingerprint: Vec<(String, String)>,
}

/// How an import ends on its own, after some polls.
#[derive(Clone)]
struct AutoEnd {
    polls_left: u32,
    failure: Option<String>,
}

struct Image {
    name: String,
    description: String,
    snapshot_id: String,
    tags: BTreeMap<String, String>,
    /// Reads by tag that still answer `pending`.
    pending_reads: u32,
}

#[derive(Default)]
struct State {
    next_id: u64,
    tasks: BTreeMap<String, Task>,
    tokens: BTreeMap<String, String>,
    snapshots: BTreeMap<String, SnapshotInfo>,
    images: BTreeMap<String, Image>,
    /// How many reads a new AMI answers `pending` for.
    pending_reads: u32,
    /// Polls an import stays `active` for before it ends by itself.
    auto_end: Option<AutoEnd>,
    /// Percentages successive polls of an import report, the last one
    /// completing it.
    progress_steps: Vec<u8>,
    progress_next: usize,
    throttle: u32,
}

impl State {
    fn new_id(&mut self, prefix: &str) -> String {
        self.next_id += 1;
        format!("{prefix}{:0width$x}", self.next_id, width = ID_HEX_DIGITS)
    }
}

/// An in-memory EC2 for publishing images.
#[derive(Default)]
pub struct FakeEc2Images {
    state: Mutex<State>,
}

fn fault(code: &str, message: &str) -> Error {
    classify(AwsFault::new(
        STATUS_BAD_REQUEST,
        code,
        message,
        FAKE_REQUEST_ID,
    ))
}

impl FakeEc2Images {
    /// An empty account.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The next `n` calls, of any method, answer `RequestLimitExceeded`.
    pub fn throttle_next(&self, n: u32) {
        self.state().throttle = n;
    }

    fn check_throttle(&self) -> Result<()> {
        let mut state = self.state();
        if state.throttle == 0 {
            return Ok(());
        }
        state.throttle -= 1;
        Err(classify(AwsFault::new(
            STATUS_THROTTLED,
            "RequestLimitExceeded",
            "Request limit exceeded.",
            FAKE_REQUEST_ID,
        )))
    }

    /// One poll under [`Self::set_import_progress_steps`]; whether it applied.
    fn tick_scripted_progress(&self, task_id: &str) -> bool {
        let finished = {
            let mut state = self.state();
            if state.progress_steps.is_empty() {
                return false;
            }
            let active = state
                .tasks
                .get(task_id)
                .is_some_and(|t| t.detail.state == ImportTaskState::Active);
            if !active {
                return true;
            }
            let index = state.progress_next;
            let Some(percent) = state.progress_steps.get(index).copied() else {
                return true;
            };
            state.progress_next += 1;
            if let Some(task) = state.tasks.get_mut(task_id) {
                task.detail.progress = Some(percent);
            }
            state.progress_next >= state.progress_steps.len()
        };
        if finished {
            self.complete_task(task_id);
        }
        true
    }

    /// One poll of an `active` import under an auto-end knob: counts down,
    /// then ends it.
    fn tick_import(&self, task_id: &str) {
        if self.tick_scripted_progress(task_id) {
            return;
        }
        let end = {
            let mut state = self.state();
            let Some(end) = state.auto_end.clone() else {
                return;
            };
            let active = state
                .tasks
                .get(task_id)
                .is_some_and(|t| t.detail.state == ImportTaskState::Active);
            if !active {
                return;
            }
            if end.polls_left > 0 {
                state.auto_end = Some(AutoEnd {
                    polls_left: end.polls_left - 1,
                    failure: end.failure,
                });
                return;
            }
            end
        };
        match end.failure {
            Some(message) => self.fail_task(task_id, &message),
            None => {
                self.complete_task(task_id);
            }
        }
    }

    /// Finishes an import: the task is `completed` and an encrypted, untagged
    /// snapshot exists. Returns its ID.
    ///
    /// # Panics
    /// If `task_id` is not a task of this fake.
    pub fn complete_task(&self, task_id: &str) -> String {
        let mut state = self.state();
        let snapshot_id = state.new_id("snap-");
        let task = state.tasks.get_mut(task_id).expect("a task of this fake");
        task.detail.state = ImportTaskState::Completed;
        task.detail.progress = Some(COMPLETE_PERCENT);
        task.detail.snapshot_id = Some(snapshot_id.clone());
        state.snapshots.insert(
            snapshot_id.clone(),
            SnapshotInfo {
                snapshot_id: snapshot_id.clone(),
                state: SnapshotState::Completed,
                progress: "100%".to_string(),
                encrypted: true,
                volume_size_gib: Some(FAKE_SNAPSHOT_GIB),
                tags: BTreeMap::new(),
            },
        );
        snapshot_id
    }

    /// Fails an import: the task is `deleted` with `message`, and no snapshot
    /// appears.
    ///
    /// # Panics
    /// If `task_id` is not a task of this fake.
    pub fn fail_task(&self, task_id: &str, message: &str) {
        let mut state = self.state();
        let task = state.tasks.get_mut(task_id).expect("a task of this fake");
        task.detail.state = ImportTaskState::Deleted;
        task.detail.status_message = message.to_string();
    }

    /// A newly registered AMI answers `pending` for its next `n` reads by
    /// tag, then `available`, as EC2's does for a few seconds.
    pub fn set_pending_reads(&self, n: u32) {
        self.state().pending_reads = n;
    }

    /// Imports finish by themselves: each stays `active` for `polls` reads of
    /// its task, then `completed`.
    pub fn complete_imports_after(&self, polls: u32) {
        self.state().auto_end = Some(AutoEnd {
            polls_left: polls,
            failure: None,
        });
    }

    /// Imports fail by themselves: each stays `active` for `polls` reads of
    /// its task, then `deleted` with `message`.
    pub fn fail_imports_after(&self, polls: u32, message: &str) {
        self.state().auto_end = Some(AutoEnd {
            polls_left: polls,
            failure: Some(message.to_string()),
        });
    }

    /// Scripts what successive polls of an import report: each is `active`
    /// with the next percentage, and the poll that reports the last one is
    /// `completed` with its snapshot.
    pub fn set_import_progress_steps(&self, steps: &[u8]) {
        let mut state = self.state();
        state.progress_steps = steps.to_vec();
        state.progress_next = 0;
    }

    /// How many snapshots exist.
    #[must_use]
    pub fn snapshot_count(&self) -> usize {
        self.state().snapshots.len()
    }

    /// How many AMIs are registered.
    #[must_use]
    pub fn image_count(&self) -> usize {
        self.state().images.len()
    }

    /// The tags of AMI `image_id`, `None` when it does not exist.
    #[must_use]
    pub fn image_tags(&self, image_id: &str) -> Option<BTreeMap<String, String>> {
        self.state().images.get(image_id).map(|i| i.tags.clone())
    }

    /// The description of AMI `image_id`, `None` when it does not exist.
    #[must_use]
    pub fn image_description(&self, image_id: &str) -> Option<String> {
        self.state()
            .images
            .get(image_id)
            .map(|i| i.description.clone())
    }

    /// The snapshot AMI `image_id` was registered from.
    #[must_use]
    pub fn image_snapshot(&self, image_id: &str) -> Option<String> {
        self.state()
            .images
            .get(image_id)
            .map(|i| i.snapshot_id.clone())
    }
}

#[async_trait]
impl Ec2ImageApi for FakeEc2Images {
    async fn import_snapshot(&self, request: &ImportSnapshotRequest) -> Result<String> {
        self.check_throttle()?;
        let fingerprint = import_snapshot(request)?.params;
        let mut state = self.state();
        if let Some(task_id) = state.tokens.get(&request.client_token).cloned() {
            let same = state
                .tasks
                .get(&task_id)
                .is_some_and(|t| t.fingerprint == fingerprint);
            if !same {
                return Err(fault(
                    "IdempotentParameterMismatch",
                    "The client token was used with different parameters.",
                ));
            }
            return Ok(task_id);
        }
        let task_id = state.new_id("import-snap-");
        state
            .tokens
            .insert(request.client_token.clone(), task_id.clone());
        state.tasks.insert(
            task_id.clone(),
            Task {
                detail: ImportSnapshotTask {
                    task_id: task_id.clone(),
                    state: ImportTaskState::Active,
                    status_message: "pending".to_string(),
                    progress: Some(0),
                    snapshot_id: None,
                    tags: request.tags.clone(),
                    description: request.description.clone(),
                },
                fingerprint,
            },
        );
        Ok(task_id)
    }

    async fn import_snapshot_tasks(&self) -> Result<Vec<ImportSnapshotTask>> {
        self.check_throttle()?;
        let ids: Vec<String> = self.state().tasks.keys().cloned().collect();
        for id in &ids {
            self.tick_import(id);
        }
        Ok(self
            .state()
            .tasks
            .values()
            .map(|t| t.detail.clone())
            .collect())
    }

    async fn import_snapshot_task(&self, task_id: &str) -> Result<Option<ImportSnapshotTask>> {
        self.check_throttle()?;
        self.tick_import(task_id);
        Ok(self.state().tasks.get(task_id).map(|t| t.detail.clone()))
    }

    async fn create_tags(
        &self,
        resource_ids: &[String],
        tags: &BTreeMap<String, String>,
    ) -> Result<()> {
        self.check_throttle()?;
        crate::publish::create_tags(resource_ids, tags)?;
        let mut state = self.state();
        for id in resource_ids {
            if let Some(snapshot) = state.snapshots.get_mut(id) {
                snapshot.tags.extend(tags.clone());
            } else if let Some(image) = state.images.get_mut(id) {
                image.tags.extend(tags.clone());
            } else if let Some(task) = state.tasks.get_mut(id) {
                task.detail.tags.extend(tags.clone());
            } else if id.starts_with("snap-") {
                return Err(fault(
                    "InvalidSnapshot.NotFound",
                    "The snapshot does not exist.",
                ));
            } else {
                return Err(fault("InvalidAMIID.NotFound", "The image does not exist."));
            }
        }
        Ok(())
    }

    async fn find_snapshots_by_tag(&self, key: &str, value: &str) -> Result<Vec<SnapshotInfo>> {
        self.check_throttle()?;
        crate::publish::describe_snapshots_by_tag(key, value)?;
        Ok(self
            .state()
            .snapshots
            .values()
            .filter(|s| s.tags.get(key).is_some_and(|v| v == value))
            .cloned()
            .collect())
    }

    async fn find_images_by_tag(&self, key: &str, value: &str) -> Result<Vec<ImageSummary>> {
        self.check_throttle()?;
        crate::publish::describe_images_by_tag(key, value)?;
        let mut state = self.state();
        let mut found = Vec::new();
        for (id, image) in &mut state.images {
            if image.tags.get(key).is_none_or(|v| v != value) {
                continue;
            }
            let pending = image.pending_reads > 0;
            image.pending_reads = image.pending_reads.saturating_sub(1);
            found.push(ImageSummary {
                image_id: id.clone(),
                name: image.name.clone(),
                state: if pending { "pending" } else { "available" }.to_string(),
                snapshot_id: Some(image.snapshot_id.clone()),
                tags: image.tags.clone(),
                description: image.description.clone(),
            });
        }
        Ok(found)
    }

    async fn find_images_by_name(&self, name: &str) -> Result<Vec<ImageSummary>> {
        self.check_throttle()?;
        crate::publish::describe_images_by_name(name)?;
        let mut state = self.state();
        let mut found = Vec::new();
        for (id, image) in &mut state.images {
            if image.name != name {
                continue;
            }
            let pending = image.pending_reads > 0;
            image.pending_reads = image.pending_reads.saturating_sub(1);
            found.push(ImageSummary {
                image_id: id.clone(),
                name: image.name.clone(),
                state: if pending { "pending" } else { "available" }.to_string(),
                snapshot_id: Some(image.snapshot_id.clone()),
                tags: image.tags.clone(),
                description: image.description.clone(),
            });
        }
        Ok(found)
    }

    async fn register_image(&self, request: &RegisterImageRequest) -> Result<String> {
        self.check_throttle()?;
        register_image(request)?;
        let mut state = self.state();
        if !state.snapshots.contains_key(&request.snapshot_id) {
            return Err(fault(
                "InvalidSnapshot.NotFound",
                "The snapshot does not exist.",
            ));
        }
        if state.images.values().any(|i| i.name == request.name) {
            return Err(fault(
                "InvalidAMIName.Duplicated",
                "AMI names must be unique within an account for a region.",
            ));
        }
        let pending = state.pending_reads;
        let image_id = state.new_id("ami-");
        state.images.insert(
            image_id.clone(),
            Image {
                name: request.name.clone(),
                description: request.description.clone(),
                snapshot_id: request.snapshot_id.clone(),
                tags: request.tags.clone(),
                pending_reads: pending,
            },
        );
        Ok(image_id)
    }

    async fn deregister_image(&self, image_id: &str) -> Result<()> {
        self.check_throttle()?;
        crate::publish::deregister_image(image_id)?;
        self.state().images.remove(image_id);
        Ok(())
    }

    async fn delete_snapshot(&self, snapshot_id: &str) -> Result<()> {
        self.check_throttle()?;
        crate::publish::delete_snapshot(snapshot_id)?;
        let mut state = self.state();
        if state.images.values().any(|i| i.snapshot_id == snapshot_id) {
            return Err(fault(
                "InvalidSnapshot.InUse",
                "The snapshot is currently in use by an image.",
            ));
        }
        state.snapshots.remove(snapshot_id);
        Ok(())
    }
}

#[cfg(test)]
#[path = "fake_images_tests.rs"]
mod fake_images_tests;
