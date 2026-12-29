// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! A first-party AWS client for the EC2 provider (ADR-0174) and the Lambda
//! MicroVMs provider (ADR-0169).
//!
//! Protocol only: no `kube`, no banlieue API types. The only credential is a
//! Kubernetes ServiceAccount token exchanged at STS by
//! `AssumeRoleWithWebIdentity` for a short session (ADR-0159, ADR-0174
//! Decision 6).
//!
//! This first increment holds the pure pieces, each tested against what AWS
//! did in the roadmap 24 phase 0 investigation or against AWS's own published
//! vectors:
//!
//! - [`error`]: AWS faults, from any of its error shapes, as typed errors.
//! - [`sigv4`]: Signature Version 4, on aws-lc-rs's HMAC-SHA-256.
//! - [`query`]: the EC2 Query protocol's form encoding.
//! - [`tags`]: ownership tags under EC2's rules (ADR-0158).
//! - [`retry`]: back-off with full jitter for throttling.
//! - [`instance`]: the `RunInstances` request, hardened (ADR-0174 Decision 3).
//! - [`types`]: what EC2 returns, read into the facts the provider decides on.
//! - [`console`]: the guest's `GuestReady` line on the serial console
//!   (ADR-0175).
//! - [`api`]: [`Ec2Api`], the interface reconcilers depend on, and
//!   [`fake`]: [`FakeEc2`], an in-memory EC2 that refuses what EC2 refuses.
//! - [`sts`]: `AssumeRoleWithWebIdentity`'s request and response.
//! - [`volume`]: `DescribeVolumes` and `DeleteVolume`, the leftover-volume
//!   check after a terminate.
//! - [`host`]: Dedicated Hosts, which Macs run on: allocate, describe,
//!   release, and point a stopped instance at one (ADR-0196).
//! - [`quotas`]: Service Quotas `GetServiceQuota` over AWS JSON 1.1, and
//!   the instance family to vCPU quota code mapping (ADR-0161).
//!
//! The network layer:
//!
//! - [`auth`]: [`CredentialSource`], with [`WebIdentitySource`] (the
//!   ServiceAccount token exchanged at STS for a fifteen-minute session,
//!   cached and refreshed at ten minutes), [`StaticSource`] (ADR-0185's
//!   static key) and [`AssumeRoleSource`] (a static key that calls
//!   `sts:AssumeRole`, ADR-0185 Decision 2).
//! - [`client`]: [`Ec2Client`], [`Ec2Api`] over HTTPS: signed Query POSTs,
//!   throttling retried with jittered back-off, `nextToken` followed; and
//!   Service Quotas' JSON 1.1 calls through the same signer.
//!
//! Lambda MicroVMs (roadmap 25, ADR-0169), REST-JSON beside the Query
//! surface, through the same signer, credentials, TLS and retry loop:
//!
//! - [`lambda_microvms`]: each operation's request and response.
//! - [`lambda_api`]: [`LambdaMicrovmsApi`], the interface the provider and
//!   the publisher depend on; [`lambda_client`]: [`LambdaMicrovmsClient`]
//!   over HTTPS; [`fake_lambda_microvms`]: [`FakeLambdaMicrovms`], an
//!   in-memory service that refuses what the service refuses.
//!
//! TLS is the process's rustls provider, which the binary installs:
//! `banlieue-tls`'s aws-lc-rs build, offering X25519MLKEM768 first
//! (ADR-0170). STS, EC2 and S3 accept it.

pub mod api;
pub mod auth;
pub mod client;
pub mod console;
pub mod error;
pub mod fake;
pub mod fake_images;
pub mod fake_lambda_microvms;
pub mod fake_s3;
pub mod host;
pub mod instance;
pub mod lambda_api;
pub mod lambda_client;
pub mod lambda_microvms;
pub mod publish;
pub mod query;
pub mod quotas;
pub mod retry;
pub mod s3;
pub mod sigv4;
pub mod sts;
pub mod tags;
#[cfg(test)]
mod test_server;
pub mod types;
pub mod volume;

pub use api::Ec2Api;
pub use auth::{
    AssumeRoleConfig, AssumeRoleSource, CredentialSource, StaticSource, WebIdentityConfig,
    WebIdentitySource,
};
pub use client::Ec2Client;
pub use error::{AwsFault, Error, Result, classify};
pub use fake::FakeEc2;
pub use fake_lambda_microvms::FakeLambdaMicrovms;

pub use lambda_api::LambdaMicrovmsApi;
pub use lambda_client::LambdaMicrovmsClient;
