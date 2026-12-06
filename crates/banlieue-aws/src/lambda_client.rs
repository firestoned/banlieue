// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! The HTTPS client for Lambda MicroVMs (ADR-0169, roadmap 25 phase B).
//!
//! [`LambdaMicrovmsClient`] implements [`LambdaMicrovmsApi`] over the same
//! machinery as [`crate::Ec2Client`]: the one SigV4 signer
//! ([`crate::sigv4`]), the credential sources ([`crate::auth`]), the
//! process's rustls provider (`banlieue-tls`, aws-lc-rs, X25519MLKEM768
//! offered first, ADR-0170), and the one retry loop: throttling, and only
//! throttling, is retried, waiting the service's own `retryAfterSeconds`
//! when it gives one ([`crate::retry::RetryPolicy::delay_for`]), and every
//! throttled answer is counted for [`LambdaMicrovmsClient::throttling_sustained`].
//!
//! Phase 0 measured the regional Lambda endpoint negotiating classical
//! X25519 in most regions: the hybrid is offered, and the service picks.
//! That is threat model §8's to record, not this client's to refuse.
//!
//! Lists follow `nextToken` to the end, up to [`MAX_PAGES`] pages. The
//! baseline-memory quota is read from Service Quotas over AWS JSON 1.1
//! through the same signer.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Instant;

use async_trait::async_trait;

use crate::auth::CredentialSource;
use crate::client::{Outgoing, build_http, check_endpoint, host_header, send_signed, with_retries};
use crate::error::{Error, Result};
use crate::lambda_api::LambdaMicrovmsApi;
use crate::lambda_microvms::{
    CreateMicrovmImageRequest, ERROR_TYPE_HEADER, ErrorHeaders, LAMBDA_SERVICE,
    ManagedMicrovmImageVersion, Microvm, MicrovmFilter, MicrovmImage, MicrovmImageVersion,
    MicrovmItem, Page, REQUEST_ID_HEADER, REST_JSON_CONTENT_TYPE, RETRY_AFTER_HEADER, RestRequest,
    RunMicrovmRequest, UpdateMicrovmImageRequest, create_microvm_image, delete_microvm_image,
    delete_microvm_image_version, get_microvm, get_microvm_image, get_microvm_image_version,
    lambda_endpoint, list_managed_microvm_image_versions, list_microvm_image_versions,
    list_microvm_images, list_microvms, list_tags, parse_managed_image_version_page, parse_microvm,
    parse_microvm_image, parse_microvm_image_page, parse_microvm_image_version,
    parse_microvm_image_version_page, parse_microvm_page, parse_rest_json_error, parse_tags,
    resume_microvm, run_microvm, suspend_microvm, tag_resource, terminate_microvm, untag_resource,
    update_microvm_image,
};
use crate::quotas::{
    JSON_CONTENT_TYPE, SERVICE_QUOTAS_SERVICE, ServiceQuota, X_AMZ_TARGET, get_service_quota,
    parse_get_service_quota, parse_json_error, service_quotas_endpoint,
};
use crate::retry::{Draw, RetryPolicy, Throttling, system_draw};

/// A list stops with an error past this many pages, rather than loop on a
/// `nextToken` that never ends.
pub const MAX_PAGES: usize = 200;
/// A page of fifty items, or one image version, is well under this.
const MAX_RESPONSE_BYTES: usize = 4 * 1024 * 1024;
const CONTENT_TYPE_HEADER: &str = "content-type";
const POST: &str = "POST";
const ROOT_PATH: &str = "/";

/// A Lambda MicroVMs client for one region.
pub struct LambdaMicrovmsClient {
    http: reqwest::Client,
    scheme: String,
    host: String,
    endpoint: reqwest::Url,
    quotas_endpoint: reqwest::Url,
    quotas_host: String,
    region: String,
    credentials: Arc<dyn CredentialSource>,
    retry: RetryPolicy,
    draw: Draw,
    throttling: Mutex<Throttling>,
}

impl std::fmt::Debug for LambdaMicrovmsClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LambdaMicrovmsClient")
            .field("endpoint", &self.endpoint.as_str())
            .field("quotas_endpoint", &self.quotas_endpoint.as_str())
            .field("region", &self.region)
            .finish_non_exhaustive()
    }
}

impl LambdaMicrovmsClient {
    /// A client for `region`'s public endpoints. Makes no request.
    ///
    /// # Errors
    /// [`Error::Invalid`] if `region` is not a region name;
    /// [`Error::Transport`] if the HTTP client cannot be built.
    pub fn new(region: &str, credentials: Arc<dyn CredentialSource>) -> Result<Self> {
        let endpoint = check_endpoint(&lambda_endpoint(region)?)?;
        let quotas_endpoint = check_endpoint(&service_quotas_endpoint(region)?)?;
        Ok(Self {
            http: build_http(true)?,
            scheme: endpoint.scheme().to_string(),
            host: host_header(&endpoint)?,
            endpoint,
            quotas_host: host_header(&quotas_endpoint)?,
            quotas_endpoint,
            region: region.to_string(),
            credentials,
            retry: RetryPolicy::default(),
            draw: system_draw,
            throttling: Mutex::new(Throttling::default()),
        })
    }

    /// The same client sending Lambda MicroVMs calls to `url`: an interface
    /// VPC endpoint for Lambda (the `Provider`'s `connection.endpoint`), or a
    /// local server in tests. `http://` is refused unless the host is a
    /// loopback address.
    ///
    /// # Errors
    /// [`Error::Invalid`] per [`check_endpoint`].
    pub fn with_endpoint(mut self, url: &str) -> Result<Self> {
        let endpoint = check_endpoint(url)?;
        self.scheme = endpoint.scheme().to_string();
        self.host = host_header(&endpoint)?;
        self.endpoint = endpoint;
        Ok(self)
    }

    /// The same client sending Service Quotas calls to `url`. The same
    /// rules as [`Self::with_endpoint`].
    ///
    /// # Errors
    /// [`Error::Invalid`] per [`check_endpoint`].
    pub fn with_service_quotas_endpoint(mut self, url: &str) -> Result<Self> {
        let endpoint = check_endpoint(url)?;
        self.quotas_host = host_header(&endpoint)?;
        self.quotas_endpoint = endpoint;
        Ok(self)
    }

    /// The same client with another retry budget.
    #[must_use]
    pub fn with_retry_policy(mut self, retry: RetryPolicy) -> Self {
        self.retry = retry;
        self
    }

    /// Tests on tokio's paused clock: no reqwest timers.
    #[cfg(test)]
    pub(crate) fn without_timeouts(mut self) -> Result<Self> {
        self.http = build_http(false)?;
        Ok(self)
    }

    /// The Lambda endpoint in use.
    #[must_use]
    pub fn endpoint(&self) -> &str {
        self.endpoint.as_str()
    }

    /// The Service Quotas endpoint in use.
    #[must_use]
    pub fn service_quotas_endpoint(&self) -> &str {
        self.quotas_endpoint.as_str()
    }

    /// The region requests are signed for.
    #[must_use]
    pub fn region(&self) -> &str {
        &self.region
    }

    /// Whether the service has throttled this client persistently (as
    /// [`crate::Ec2Client::throttling_sustained`]).
    #[must_use]
    pub fn throttling_sustained(&self) -> bool {
        self.throttling
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_sustained(Instant::now())
    }

    /// Sends `request` and returns the response body (empty for an
    /// operation that answers nothing). A throttled answer is retried per
    /// the [`RetryPolicy`]; any other error is returned at once.
    ///
    /// # Errors
    /// The typed error ([`parse_rest_json_error`]) for a non-2xx answer, the
    /// credential source's error, or [`Error::Transport`].
    pub async fn send(&self, request: &RestRequest) -> Result<String> {
        with_retries(&self.retry, self.draw, &self.throttling, || {
            self.send_once(request)
        })
        .await
    }

    async fn send_once(&self, request: &RestRequest) -> Result<String> {
        let headers: Vec<(String, String)> = request
            .body
            .as_ref()
            .map(|_| {
                vec![(
                    CONTENT_TYPE_HEADER.to_string(),
                    REST_JSON_CONTENT_TYPE.to_string(),
                )]
            })
            .unwrap_or_default();
        let answer = send_signed(
            &self.http,
            self.credentials.as_ref(),
            &Outgoing {
                method: request.method,
                scheme: &self.scheme,
                host: &self.host,
                path: &request.path,
                query: &request.query,
                headers: &headers,
                body: request.body.clone().unwrap_or_default().into_bytes(),
                region: &self.region,
                service: LAMBDA_SERVICE,
            },
            MAX_RESPONSE_BYTES,
        )
        .await?;
        if answer.is_success() {
            return Ok(answer.body);
        }
        Err(parse_rest_json_error(
            answer.status,
            ErrorHeaders {
                error_type: answer.header(ERROR_TYPE_HEADER),
                request_id: answer.header(REQUEST_ID_HEADER),
                retry_after: answer.header(RETRY_AFTER_HEADER),
            },
            &answer.body,
        ))
    }

    /// Every page of a list, built by `request` from the previous page's
    /// token.
    async fn all_pages<T>(
        &self,
        request: impl Fn(Option<&str>) -> Result<RestRequest>,
        parse: impl Fn(&str) -> Result<Page<T>>,
    ) -> Result<Vec<T>> {
        let mut items = Vec::new();
        let mut next: Option<String> = None;
        for _ in 0..MAX_PAGES {
            let page_request = request(next.as_deref())?;
            let page = parse(&self.send(&page_request).await?)?;
            items.extend(page.items);
            next = page.next_token;
            if next.is_none() {
                return Ok(items);
            }
        }
        let operation = request(None).map(|r| r.operation).unwrap_or_default();
        Err(Error::Decode(format!(
            "{operation} returned more than {MAX_PAGES} pages"
        )))
    }

    /// Sends `request`; not-found is `Ok(None)`.
    async fn send_unless_gone(&self, request: &RestRequest) -> Result<Option<String>> {
        match self.send(request).await {
            Ok(body) => Ok(Some(body)),
            Err(e) if e.is_not_found() => Ok(None),
            Err(e) => Err(e),
        }
    }

    async fn send_quota(&self, body: String, target: &str) -> Result<String> {
        let headers = vec![
            (
                CONTENT_TYPE_HEADER.to_string(),
                JSON_CONTENT_TYPE.to_string(),
            ),
            (X_AMZ_TARGET.to_string(), target.to_string()),
        ];
        with_retries(&self.retry, self.draw, &self.throttling, || async {
            let answer = send_signed(
                &self.http,
                self.credentials.as_ref(),
                &Outgoing {
                    method: POST,
                    scheme: self.quotas_endpoint.scheme(),
                    host: &self.quotas_host,
                    path: ROOT_PATH,
                    query: &[],
                    headers: &headers,
                    body: body.clone().into_bytes(),
                    region: &self.region,
                    service: SERVICE_QUOTAS_SERVICE,
                },
                MAX_RESPONSE_BYTES,
            )
            .await?;
            if !answer.is_success() {
                return Err(parse_json_error(answer.status, &answer.body));
            }
            Ok(answer.body)
        })
        .await
    }
}

#[async_trait]
impl LambdaMicrovmsApi for LambdaMicrovmsClient {
    async fn run_microvm(&self, request: &RunMicrovmRequest) -> Result<Microvm> {
        let body = self.send(&run_microvm(request)?).await?;
        parse_microvm(&body)
    }

    async fn get_microvm(&self, microvm_id: &str) -> Result<Option<Microvm>> {
        self.send_unless_gone(&get_microvm(microvm_id)?)
            .await?
            .map(|body| parse_microvm(&body))
            .transpose()
    }

    async fn list_microvms(&self, filter: &MicrovmFilter) -> Result<Vec<MicrovmItem>> {
        self.all_pages(|next| list_microvms(filter, next), parse_microvm_page)
            .await
    }

    async fn suspend_microvm(&self, microvm_id: &str) -> Result<()> {
        self.send(&suspend_microvm(microvm_id)?).await?;
        Ok(())
    }

    async fn resume_microvm(&self, microvm_id: &str) -> Result<()> {
        self.send(&resume_microvm(microvm_id)?).await?;
        Ok(())
    }

    async fn terminate_microvm(&self, microvm_id: &str) -> Result<()> {
        self.send_unless_gone(&terminate_microvm(microvm_id)?)
            .await?;
        Ok(())
    }

    async fn list_microvm_images(&self, name_filter: Option<&str>) -> Result<Vec<MicrovmImage>> {
        self.all_pages(
            |next| list_microvm_images(name_filter, next),
            parse_microvm_image_page,
        )
        .await
    }

    async fn list_managed_microvm_image_versions(
        &self,
        base_image_arn: &str,
    ) -> Result<Vec<ManagedMicrovmImageVersion>> {
        self.all_pages(
            |next| list_managed_microvm_image_versions(base_image_arn, next),
            parse_managed_image_version_page,
        )
        .await
    }

    async fn create_microvm_image(
        &self,
        request: &CreateMicrovmImageRequest,
    ) -> Result<MicrovmImage> {
        let body = self.send(&create_microvm_image(request)?).await?;
        parse_microvm_image(&body)
    }

    async fn update_microvm_image(
        &self,
        request: &UpdateMicrovmImageRequest,
    ) -> Result<MicrovmImage> {
        let body = self.send(&update_microvm_image(request)?).await?;
        parse_microvm_image(&body)
    }

    async fn get_microvm_image(&self, image_arn: &str) -> Result<Option<MicrovmImage>> {
        self.send_unless_gone(&get_microvm_image(image_arn)?)
            .await?
            .map(|body| parse_microvm_image(&body))
            .transpose()
    }

    async fn get_microvm_image_version(
        &self,
        image_arn: &str,
        image_version: &str,
    ) -> Result<Option<MicrovmImageVersion>> {
        self.send_unless_gone(&get_microvm_image_version(image_arn, image_version)?)
            .await?
            .map(|body| parse_microvm_image_version(&body))
            .transpose()
    }

    async fn list_microvm_image_versions(
        &self,
        image_arn: &str,
    ) -> Result<Vec<MicrovmImageVersion>> {
        self.all_pages(
            |next| list_microvm_image_versions(image_arn, next),
            parse_microvm_image_version_page,
        )
        .await
    }

    async fn delete_microvm_image_version(
        &self,
        image_arn: &str,
        image_version: &str,
    ) -> Result<()> {
        self.send_unless_gone(&delete_microvm_image_version(image_arn, image_version)?)
            .await?;
        Ok(())
    }

    async fn delete_microvm_image(&self, image_arn: &str) -> Result<()> {
        self.send_unless_gone(&delete_microvm_image(image_arn)?)
            .await?;
        Ok(())
    }

    async fn tag_resource(&self, image_arn: &str, tags: &BTreeMap<String, String>) -> Result<()> {
        self.send(&tag_resource(image_arn, tags)?).await?;
        Ok(())
    }

    async fn untag_resource(&self, image_arn: &str, keys: &[String]) -> Result<()> {
        self.send(&untag_resource(image_arn, keys)?).await?;
        Ok(())
    }

    async fn list_tags(&self, image_arn: &str) -> Result<BTreeMap<String, String>> {
        let body = self.send(&list_tags(image_arn)?).await?;
        parse_tags(&body)
    }

    async fn service_quota(
        &self,
        service_code: &str,
        quota_code: &str,
    ) -> Result<Option<ServiceQuota>> {
        let request = get_service_quota(service_code, quota_code)?;
        match self.send_quota(request.body, request.target).await {
            Ok(body) => Ok(Some(parse_get_service_quota(&body)?)),
            Err(e) if e.is_not_found() => Ok(None),
            Err(e) => Err(e),
        }
    }

    fn throttling_sustained(&self) -> bool {
        LambdaMicrovmsClient::throttling_sustained(self)
    }
}

#[cfg(test)]
#[path = "lambda_client_tests.rs"]
mod lambda_client_tests;
