// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! Service Quotas: the account's On-Demand vCPU limit, the limit side of a
//! cloud `Provider`'s capacity (ADR-0161 Decision 1, ADR-0174 Decision 3).
//!
//! Service Quotas speaks the AWS JSON 1.1 protocol, not EC2's Query: a
//! SigV4-signed `POST /` with `Content-Type: application/x-amz-json-1.1`,
//! the operation named by `X-Amz-Target`, a JSON body, and errors as
//! `{"__type": ..., "message": ...}`. [`crate::Ec2Client`] sends it through
//! the same signer, retry and throttling tracker as its EC2 calls, to the
//! regional endpoint ([`service_quotas_endpoint`]) under the signing name
//! [`SERVICE_QUOTAS_SERVICE`].
//!
//! EC2 counts On-Demand vCPUs per instance family bucket, each its own
//! quota: [`vcpu_quota_code`] maps an instance type to its bucket's quota
//! code. Only buckets whose codes are confirmed are mapped; a type in any
//! other bucket has no known quota and the provider publishes no headroom
//! for it rather than a wrong one.
//!
//! The quota's ARN names the account; it is not read.

use serde::Deserialize;

use crate::client::validate_region;
use crate::error::{AwsFault, Error, Result, classify};

/// Service Quotas' SigV4 signing name.
pub const SERVICE_QUOTAS_SERVICE: &str = "servicequotas";
/// The AWS JSON 1.1 protocol's content type.
pub const JSON_CONTENT_TYPE: &str = "application/x-amz-json-1.1";
/// The header naming a JSON 1.1 operation.
pub const X_AMZ_TARGET: &str = "x-amz-target";
/// `GetServiceQuota`, with its service's pinned API version.
pub const TARGET_GET_SERVICE_QUOTA: &str = "ServiceQuotasV20190624.GetServiceQuota";
/// The Service Quotas code of EC2.
pub const EC2_SERVICE_CODE: &str = "ec2";

/// Running On-Demand Standard (A, C, D, H, I, M, R, T, Z) instances, in
/// vCPUs (ADR-0174 finding 8: default 5, raised to 16 in the trial).
pub const QUOTA_STANDARD: &str = "L-1216C47A";
/// Running On-Demand G and VT instances, in vCPUs.
pub const QUOTA_G_AND_VT: &str = "L-DB2E81BA";
/// Running On-Demand P instances, in vCPUs.
pub const QUOTA_P: &str = "L-417A185B";
/// Running On-Demand X instances, in vCPUs.
pub const QUOTA_X: &str = "L-7295265B";
/// Running On-Demand F instances, in vCPUs.
pub const QUOTA_F: &str = "L-74FC7D96";
/// Running On-Demand Inf instances, in vCPUs.
pub const QUOTA_INF: &str = "L-1945791B";

/// Instance family (the letters before the generation digit) to the quota
/// code of its On-Demand vCPU bucket. A family not listed has no known
/// quota.
const FAMILY_QUOTAS: [(&str, &str); 17] = [
    ("a", QUOTA_STANDARD),
    ("c", QUOTA_STANDARD),
    ("d", QUOTA_STANDARD),
    ("h", QUOTA_STANDARD),
    ("i", QUOTA_STANDARD),
    ("im", QUOTA_STANDARD),
    ("is", QUOTA_STANDARD),
    ("m", QUOTA_STANDARD),
    ("r", QUOTA_STANDARD),
    ("t", QUOTA_STANDARD),
    ("z", QUOTA_STANDARD),
    ("g", QUOTA_G_AND_VT),
    ("vt", QUOTA_G_AND_VT),
    ("p", QUOTA_P),
    ("x", QUOTA_X),
    ("f", QUOTA_F),
    ("inf", QUOTA_INF),
];

/// A quota code: `L-` and eight uppercase hex digits.
const QUOTA_CODE_PREFIX: &str = "L-";
const QUOTA_CODE_HEX_DIGITS: usize = 8;
/// A service code is short lowercase letters, digits and `-`.
const MAX_SERVICE_CODE_LEN: usize = 63;
/// The region prefix whose endpoints end in `amazonaws.com.cn`.
const CHINA_REGION_PREFIX: &str = "cn-";
const DNS_SUFFIX: &str = "amazonaws.com";
const DNS_SUFFIX_CHINA: &str = "amazonaws.com.cn";
/// `__type` may carry a namespace before this (`aws.protocol#Code`).
const ERROR_TYPE_NAMESPACE_SEPARATOR: char = '#';

/// The regional Service Quotas endpoint,
/// `https://servicequotas.<region>.amazonaws.com/` (`.com.cn` in China).
///
/// # Errors
/// [`Error::Invalid`] when `region` is not an AWS region name.
pub fn service_quotas_endpoint(region: &str) -> Result<String> {
    validate_region(region)?;
    let suffix = if region.starts_with(CHINA_REGION_PREFIX) {
        DNS_SUFFIX_CHINA
    } else {
        DNS_SUFFIX
    };
    Ok(format!(
        "https://{SERVICE_QUOTAS_SERVICE}.{region}.{suffix}/"
    ))
}

/// Whether `code` is a quota code, `L-` and eight uppercase hex digits.
#[must_use]
pub fn is_quota_code(code: &str) -> bool {
    code.strip_prefix(QUOTA_CODE_PREFIX).is_some_and(|hex| {
        hex.len() == QUOTA_CODE_HEX_DIGITS
            && hex
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'A'..=b'F').contains(&b))
    })
}

/// The family of `instance_type`: the lowercase letters before its
/// generation digit (`m7i.large` is `m`, `inf2.xlarge` is `inf`,
/// `im4gn.large` is `im`). Empty when the name does not start with one.
#[must_use]
pub fn instance_family(instance_type: &str) -> &str {
    let end = instance_type
        .find(|c: char| !c.is_ascii_lowercase())
        .unwrap_or(instance_type.len());
    &instance_type[..end]
}

/// The quota code of the On-Demand vCPU bucket `instance_type` counts
/// against, or `None` when its family's bucket is not mapped.
#[must_use]
pub fn vcpu_quota_code(instance_type: &str) -> Option<&'static str> {
    let family = instance_family(instance_type);
    FAMILY_QUOTAS
        .iter()
        .find(|(f, _)| *f == family)
        .map(|(_, code)| *code)
}

/// An AWS JSON 1.1 call: the `X-Amz-Target` operation and its JSON body.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct JsonRequest {
    /// `X-Amz-Target`, such as [`TARGET_GET_SERVICE_QUOTA`].
    pub target: &'static str,
    /// The JSON body.
    pub body: String,
}

/// `GetServiceQuota` for `quota_code` of `service_code`.
///
/// # Errors
/// [`Error::Invalid`] for an empty or oversized service code, or a quota
/// code that is not `L-` and eight uppercase hex digits, before anything is
/// sent.
pub fn get_service_quota(service_code: &str, quota_code: &str) -> Result<JsonRequest> {
    let service_ok = !service_code.is_empty()
        && service_code.len() <= MAX_SERVICE_CODE_LEN
        && service_code
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-');
    if !service_ok {
        return Err(Error::Invalid(format!(
            "{service_code:?} is not a Service Quotas service code"
        )));
    }
    if !is_quota_code(quota_code) {
        return Err(Error::Invalid(format!(
            "{quota_code:?} is not a quota code (L- and 8 uppercase hex digits)"
        )));
    }
    let body = serde_json::json!({
        "ServiceCode": service_code,
        "QuotaCode": quota_code,
    })
    .to_string();
    Ok(JsonRequest {
        target: TARGET_GET_SERVICE_QUOTA,
        body,
    })
}

/// One applied quota, from `GetServiceQuota`.
#[derive(Clone, Debug, PartialEq)]
pub struct ServiceQuota {
    /// `ServiceCode`, such as `ec2`.
    pub service_code: String,
    /// `QuotaCode`, such as [`QUOTA_STANDARD`].
    pub quota_code: String,
    /// `QuotaName`, for messages.
    pub quota_name: String,
    /// `Value`: the limit, in the quota's unit (vCPUs for the On-Demand
    /// buckets).
    pub value: f64,
}

impl ServiceQuota {
    /// [`Self::value`] as whole units, rounded down and clamped to
    /// `0..=u32::MAX` (NaN is 0).
    #[must_use]
    pub fn whole_units(&self) -> u32 {
        if self.value.is_nan() || self.value <= 0.0 {
            return 0;
        }
        // Non-negative and floored; `as` saturates at u32::MAX.
        self.value.floor() as u32
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct RawQuota {
    #[serde(default)]
    service_code: String,
    #[serde(default)]
    quota_code: String,
    #[serde(default)]
    quota_name: String,
    value: Option<f64>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct RawGetServiceQuota {
    quota: Option<RawQuota>,
}

/// The quota in a `GetServiceQuota` response.
///
/// # Errors
/// [`Error::Decode`] for malformed JSON, a response with no `Quota`, or a
/// quota with no `Value`.
pub fn parse_get_service_quota(body: &str) -> Result<ServiceQuota> {
    let raw: RawGetServiceQuota =
        serde_json::from_str(body).map_err(|e| Error::Decode(format!("GetServiceQuota: {e}")))?;
    let quota = raw
        .quota
        .ok_or_else(|| Error::Decode("GetServiceQuota returned no Quota".to_string()))?;
    let value = quota.value.ok_or_else(|| {
        Error::Decode(format!(
            "GetServiceQuota returned {} with no Value",
            quota.quota_code
        ))
    })?;
    Ok(ServiceQuota {
        service_code: quota.service_code,
        quota_code: quota.quota_code,
        quota_name: quota.quota_name,
        value,
    })
}

#[derive(Deserialize, Default)]
struct RawJsonError {
    #[serde(rename = "__type", default)]
    error_type: String,
    #[serde(default)]
    message: Option<String>,
    #[serde(rename = "Message", default)]
    message_upper: Option<String>,
}

/// The typed error for a failed JSON 1.1 call with HTTP `status` and
/// response `body`, through [`classify`]: the code is `__type` without any
/// namespace (`aws#ThrottlingException` is `ThrottlingException`). A body
/// that is not JSON still gives a classified error, decided by the status.
#[must_use]
pub fn parse_json_error(status: u16, body: &str) -> Error {
    let Ok(raw) = serde_json::from_str::<RawJsonError>(body) else {
        return classify(AwsFault::new(status, "", body.trim(), ""));
    };
    let code = raw
        .error_type
        .rsplit(ERROR_TYPE_NAMESPACE_SEPARATOR)
        .next()
        .unwrap_or_default()
        .trim()
        .to_string();
    let message = raw.message.or(raw.message_upper).unwrap_or_default();
    classify(AwsFault::new(status, &code, message.trim(), ""))
}

#[cfg(test)]
#[path = "quotas_tests.rs"]
mod quotas_tests;
