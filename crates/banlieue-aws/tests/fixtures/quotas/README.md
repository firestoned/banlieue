<!--
Copyright (c) 2026 Erick Bourgeois, banlieue
SPDX-License-Identifier: Apache-2.0
-->
# Service Quotas response fixtures

Loaded by `src/quotas_tests.rs` and `src/client_tests.rs` with
`include_str!`. Service Quotas speaks AWS JSON 1.1; neither page below shows
a complete sample response, so both files are built from the documented
member names, with the documentation placeholder account `111122223333`.

| File | Member names from |
| --- | --- |
| `get-service-quota.json` | [GetServiceQuota](https://docs.aws.amazon.com/servicequotas/2019-06-24/apireference/API_GetServiceQuota.html) (`Quota`), [ServiceQuota](https://docs.aws.amazon.com/servicequotas/2019-06-24/apireference/API_ServiceQuota.html) (`ServiceCode`, `ServiceName`, `QuotaArn`, `QuotaCode`, `QuotaName`, `Value`, `Unit`, `Adjustable`, `GlobalQuota`, `UsageMetric`), [MetricInfo](https://docs.aws.amazon.com/servicequotas/2019-06-24/apireference/API_MetricInfo.html). The value 16 is the trial account's raised quota (ADR-0174 finding 8). To be confirmed against a live response (`live_ec2.rs::reads_the_vcpu_quota_and_its_usage`). |
| `error-no-such-resource.json` | The JSON 1.1 error shape (`__type`, `Message`) and the [GetServiceQuota](https://docs.aws.amazon.com/servicequotas/2019-06-24/apireference/API_GetServiceQuota.html) error `NoSuchResourceException`. |
