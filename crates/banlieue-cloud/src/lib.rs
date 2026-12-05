// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! # banlieue-cloud
//!
//! The rules every banlieue cloud provider applies, written once (ADR-0158
//! Decision 7). Each cloud keeps what is its own: the calls, the error
//! codes, the tag syntax and limits, how a resource is listed.
//!
//! | Module | Holds | Each cloud supplies |
//! | --- | --- | --- |
//! | [`tags`] | the tag keys of ADR-0158 Decision 4, [`tags::OwnershipTags`], [`tags::owned_by`], merging extra tags under the cloud's [`tags::TagRules`], the [`tags::Ownership`] verdict | its tag validator and wire encoding |
//! | [`sweep`] | Decision 5's cadence, grace and per-pass cap, the candidate filter over any [`sweep::Tagged`] resource, the report, the clock and its metric | the `Tagged` view and the list and delete calls |
//! | [`capacity`] | headroom as `limit - used` and a zone's capacity as the least headroom over its usable sizes | reading the quota and mapping a size to its bucket |
//! | [`create_retry`] | the create back-off, recording a failure, the zone refusal of ADR-0178 with its `Provider.status.zoneSkips` write | a [`create_retry::CreateFailure`] classifier on its error |
//! | [`leftovers`] | the failure a live or e2e run reports for what an earlier run left (Decision 8) | the listing, by the suite's own tag |
//!
//! Depends on neither cloud client. With default features off it is pure
//! (std and jiff), so the clients can depend on it; the `provider` feature
//! adds what needs banlieue-api, kube and the metrics registry.

pub mod capacity;
pub mod create_retry;
pub mod leftovers;
pub mod sweep;
pub mod tags;
