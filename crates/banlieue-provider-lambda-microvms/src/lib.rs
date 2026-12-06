// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! # banlieue-provider-lambda-microvms
//!
//! The banlieue provider for AWS Lambda MicroVMs (ADR-0168, ADR-0169).
//!
//! Watches [`banlieue_api::banlieue::Provider`] CRs whose
//! `spec.providerClassRef.name == "lambda-microvms"` and publishes one
//! failure domain, the region, with the baseline-memory quota headroom as its
//! capacity (ADR-0169 Decision 6). It realises `LambdaMicrovmMachine`s as
//! MicroVMs through the Lambda MicroVMs API: one `RunMicrovm` with a client
//! token derived from the machine's UID, observed by polling (the service
//! has no watch), suspended and resumed on `desiredPowerState`, and
//! terminated on delete. A MicroVM cannot be tagged, so the orphan sweep
//! lists the MicroVMs of the `Provider`'s own (tagged) images and terminates
//! those no live machine records.
//!
//! The only credential is the provider's own ServiceAccount token, exchanged
//! at STS by `AssumeRoleWithWebIdentity` for a fifteen-minute session
//! (ADR-0159): no Secret is read. All protocol work lives in the first-party
//! `banlieue-aws` crate, which has no call that mints a MicroVM token.
//!
//! Communication with `banlieue-controller` is **CRD-only**.
//!
//! This crate is a library: the unified `banlieue` binary calls [`run`] for
//! the `banlieue provider lambda-microvms` subcommand (ADR-0004). It has no
//! `main`.

pub mod app;
pub mod client;
pub mod context;
pub mod error;
pub mod image_publish;
pub mod metrics;
pub mod pacer;
pub mod publish;
pub mod reconciler;

#[cfg(test)]
mod test_support;

pub use app::{Cli, run, run_with_factory};
pub use context::Context;
pub use error::{Error, Result};
pub use image_publish::{ProviderCli, run_cli};
