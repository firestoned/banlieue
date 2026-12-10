// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! Typed errors for the Azure provider's reconcilers.

/// Error returned from `banlieue-provider-azure` reconcile loops.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// Underlying SDK error (client construction, SSA, ...).
    #[error("sdk: {0}")]
    Sdk(#[from] banlieue_provider_sdk::Error),

    /// Underlying `kube` client / API error not wrapped by the SDK.
    #[error("kube api: {0}")]
    Kube(#[from] kube::Error),

    /// JSON serialization or deserialization failure.
    #[error("serde: {0}")]
    Serde(#[from] serde_json::Error),

    /// Azure Resource Manager or Entra ID refused, failed or was unreachable.
    #[error("azure: {0}")]
    Azure(#[from] banlieue_azure::Error),

    /// A required field on the resource being reconciled was missing.
    #[error("missing required field: {0}")]
    Missing(&'static str),

    /// A configuration value or spec was present but unusable.
    #[error("invalid {what}: {detail}")]
    Invalid {
        /// What was invalid.
        what: &'static str,
        /// Why.
        detail: String,
    },
}

/// The `kind` label of `banlieue_reconcile_errors_total` (ADR-0091): the
/// variant name, never the message.
impl banlieue_provider_sdk::metrics::ErrorKind for Error {
    fn kind(&self) -> &'static str {
        match self {
            Self::Sdk(_) => "Sdk",
            Self::Kube(_) => "Kube",
            Self::Serde(_) => "Serde",
            Self::Azure(_) => "Azure",
            Self::Missing(_) => "Missing",
            Self::Invalid { .. } => "Invalid",
        }
    }
}

impl Error {
    /// This error as a status condition message: `Display` without
    /// Entra ID's per-request identifiers ([`banlieue_azure::Error::status_message`]).
    ///
    /// Every status a reconciler writes from an error takes this, so the
    /// same failure twice is the same status: a message that changed on each
    /// call would wake the reconciler through its own watch and retry a
    /// persistent failure in a hot loop. Logs keep `Display`.
    #[must_use]
    pub fn status_message(&self) -> String {
        let full = self.to_string();
        let Self::Azure(inner) = self else {
            return full;
        };
        full.replacen(&inner.to_string(), &inner.status_message(), 1)
    }
}

/// Convenient alias.
pub type Result<T> = std::result::Result<T, Error>;

#[cfg(test)]
#[path = "error_tests.rs"]
mod error_tests;
