// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! Runs the EC2 provider on a developer machine against a real account, for
//! the local e2e (roadmap 24). **Not a deployment path.**
//!
//! The released `banlieue provider ec2` only takes AWS credentials through a
//! projected ServiceAccount token exchanged at STS (ADR-0159, ADR-0174
//! Decision 6). A kind cluster has no issuer STS trusts, so this runner
//! supplies an operator's own temporary session through
//! [`banlieue_provider_ec2::run_with_factory`] instead. That session is not
//! refreshed, and it is more privilege than production uses: a run proves the
//! reconcilers against real EC2, and does not prove the token exchange.
//!
//! ```sh
//! export AWS_REGION=ca-central-1
//! eval "$(aws configure export-credentials --profile <profile> --format env)"
//! KUBECONFIG=<kind kubeconfig> \
//!   cargo run -p banlieue-provider-ec2 --example local_provider -- \
//!   --namespace banlieue-system --no-leader-elect
//! ```
//!
//! It accepts the provider's own flags. `AWS_REGION`, `AWS_ACCESS_KEY_ID`,
//! `AWS_SECRET_ACCESS_KEY` and `AWS_SESSION_TOKEN` must all be set.

use std::sync::Arc;

use anyhow::{Context as _, Result};
use banlieue_aws::{Ec2Api, Ec2Client, StaticSource};
use banlieue_provider_ec2::client::StaticClientFactory;
use banlieue_provider_ec2::{Cli, run_with_factory};
use clap::Parser;

const ENV_REGION: &str = "AWS_REGION";

#[derive(Parser)]
struct Wrapper {
    #[command(flatten)]
    cli: Cli,
}

/// Environment variables that route HTTP clients through a proxy.
const PROXY_VARS: [&str; 6] = [
    "http_proxy",
    "https_proxy",
    "all_proxy",
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "ALL_PROXY",
];

/// The runner builds the AWS client while the proxy variables are set, so
/// EC2 is reached through the site's proxy, then clears them, because the
/// kube client refuses to start with a proxy in its environment and the kind
/// API server is on localhost anyway.
fn main() -> Result<()> {
    let cli = Wrapper::parse().cli;
    let region = std::env::var(ENV_REGION).with_context(|| format!("set {ENV_REGION}"))?;
    let source = StaticSource::from_lookup(|name| std::env::var(name).ok()).context(
        "an operator session: AWS_ACCESS_KEY_ID, AWS_SECRET_ACCESS_KEY, AWS_SESSION_TOKEN",
    )?;
    // Before any TLS: the client's own handshake.
    banlieue_provider_ec2::client::install_default_crypto_provider();
    let api: Arc<dyn Ec2Api> = Arc::new(Ec2Client::new(&region, Arc::new(source))?);
    for name in PROXY_VARS {
        // SAFETY: still single-threaded: no runtime has started and no other
        // thread reads the environment.
        unsafe { std::env::remove_var(name) };
    }
    tokio::runtime::Runtime::new()
        .context("starting the runtime")?
        .block_on(run_with_factory(cli, move |_| {
            Arc::new(StaticClientFactory::new(api))
        }))
}
