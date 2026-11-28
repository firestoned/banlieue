// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! A developer's own ARM access token, read from a file.
//!
//! **Development only.** It lets the provider run on a workstation as the
//! signed-in developer (`az account get-access-token`) while the managed
//! identity and its federated credential are not yet usable. It bypasses
//! workload identity federation: the calls to ARM are made with whatever the
//! developer holds, not with the provider's least-privilege role, so a missing
//! RBAC action will not show up. The file is read again on every call, so a
//! refreshed token (they last about an hour) is picked up without a restart.
//! The token is never logged.

use std::path::PathBuf;
use std::time::Instant;

use async_trait::async_trait;

use crate::auth::TokenProvider;
use crate::error::{Error, Result};
use crate::token::{AccessToken, parse_token_response};

const CODE_DEV_TOKEN: &str = "DevTokenUnreadable";
/// How long one read is trusted: short, so the next call reads the file again.
const READ_LIFETIME_SECS: u64 = 60;

/// An ARM access token read from a file on every call.
#[derive(Debug)]
pub struct FileAccessToken {
    path: PathBuf,
}

impl FileAccessToken {
    /// A source reading the token from `path`.
    #[must_use]
    pub fn new(path: PathBuf) -> Self {
        Self { path }
    }

    fn refused(&self, why: &str) -> Error {
        Error::TokenExchange {
            code: CODE_DEV_TOKEN.to_string(),
            message: format!("developer ARM token {}: {why}", self.path.display()),
        }
    }
}

#[async_trait]
impl TokenProvider for FileAccessToken {
    async fn token(&self) -> Result<AccessToken> {
        let contents = tokio::fs::read_to_string(&self.path)
            .await
            .map_err(|e| self.refused(&e.kind().to_string()))?;
        let secret = contents.trim();
        if secret.is_empty() {
            return Err(self.refused("empty"));
        }
        let body = serde_json::json!({
            "access_token": secret,
            "expires_in": READ_LIFETIME_SECS,
        });
        parse_token_response(body.to_string().as_bytes(), Instant::now())
    }
}

#[cfg(test)]
#[path = "dev_token_tests.rs"]
mod dev_token_tests;
