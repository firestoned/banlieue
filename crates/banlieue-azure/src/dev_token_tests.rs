// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! Unit tests for `dev_token.rs`: the developer's own ARM token, read from a file.

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::super::*;
    use crate::error::Error;

    /// A fresh token file. `tempfile` creates it exclusively under a random
    /// name, so no other process can pre-create or guess the path; `keep`
    /// stops the delete-on-drop so the source can read it for the whole test.
    fn token_file(contents: &str) -> PathBuf {
        let mut file = tempfile::Builder::new()
            .prefix("banlieue-azure-dev-")
            .tempfile()
            .unwrap();
        std::io::Write::write_all(&mut file, contents.as_bytes()).unwrap();
        let (_, path) = file.keep().unwrap();
        path
    }

    #[tokio::test]
    async fn the_token_is_the_file_contents_without_the_trailing_newline() {
        let source = FileAccessToken::new(token_file("eyJ.arm-token.sig\n"));
        let token = source.token().await.expect("token");
        assert_eq!(token.secret(), "eyJ.arm-token.sig");
    }

    #[tokio::test]
    async fn a_refreshed_file_is_read_again_on_the_next_call() {
        let path = token_file("eyJ.first.sig");
        let source = FileAccessToken::new(path.clone());
        assert_eq!(source.token().await.unwrap().secret(), "eyJ.first.sig");
        std::fs::write(&path, "eyJ.second.sig").unwrap();
        assert_eq!(source.token().await.unwrap().secret(), "eyJ.second.sig");
    }

    #[tokio::test]
    async fn an_empty_file_is_refused_and_names_the_file_not_the_token() {
        let path = token_file("  \n");
        let Err(err) = FileAccessToken::new(path.clone()).token().await else {
            panic!("an empty file must be refused");
        };
        assert!(matches!(err, Error::TokenExchange { .. }), "{err}");
        assert!(
            err.to_string().contains(&path.display().to_string()),
            "{err}"
        );
    }

    #[tokio::test]
    async fn a_missing_file_is_refused() {
        let Err(err) = FileAccessToken::new("/nonexistent/banlieue-dev-token".into())
            .token()
            .await
        else {
            panic!("a missing file must be refused");
        };
        assert!(matches!(err, Error::TokenExchange { .. }), "{err}");
    }
}
