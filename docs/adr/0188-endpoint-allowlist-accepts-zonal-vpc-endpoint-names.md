# 0188 - The endpoint allowlist accepts zonal VPC endpoint names

- **Status:** Accepted
- **Date:** 2026-12-10
- **Deciders:** Erick Bourgeois
- **Related:** Extends the endpoint pinning of [ADR-0159](0159-cloud-provider-credentials-by-workload-identity-federation.md) and [ADR-0185](0185-ec2-static-access-key-fallback-where-federation-is-unworkable.md) (Decision 1: the hosts a signed request or token goes to)

## Context

A `Provider` names the hosts its cloud calls go to: `connection.endpoint`,
`connection.ec2.stsEndpoint`, `connection.ec2.serviceQuotasEndpoint` and their
`lambdaMicrovms` equivalents. Those hosts receive a session token, a signed
request or a ServiceAccount token, so admission and the Rust check
(`banlieue_api::aws::is_service_endpoint`) accept only the region's own name
or the DNS name of an interface VPC endpoint for the same service in the same
region, and refuse every other host.

The VPC-endpoint form accepted today is the **regional** name,
`vpce-<17 hex>-<8 lowercase alphanumerics>.<service>.<region>.vpce.<dns suffix>`.
AWS gives each interface endpoint a second family of names, **zonal**:
`vpce-<17 hex>-<8 alphanumerics>-<az>.<service>.<region>.vpce.<dns suffix>`,
where `<az>` is the availability zone's name (`ca-central-1a`). A site that
must keep traffic in one zone, or whose resolver only serves the zonal name,
cannot set it: both checks refuse the extra label. This was found on a real
account, where the zonal STS and EC2 endpoints answered `AssumeRole` and
`DescribeInstances` and the Provider could not be pointed at them.

## Decision

1. **The label gains one optional part:** after the 8-character suffix,
   `-<az>`, where `<az>` is **the Provider's own region followed by exactly
   one lowercase letter** (`ca-central-1a`, never `us-east-1a` on a
   `ca-central-1` Provider, no digit, no uppercase, no second letter).
2. **Nothing else loosens.** https only, at most one trailing slash, no
   userinfo, port or path, the service and region labels as before, the
   17-hex ID and the 8-character suffix as before. The regional form keeps
   working unchanged.
3. **One rule, three places, one test each:** `is_service_endpoint` in
   `crates/banlieue-api/src/aws.rs` (the Rust check, run by every provider
   before it connects), the regular expressions in
   `deploy/admission/provider-connection.yaml` (admission, for ec2 and
   lambda-microvms alike), and the structural assertions in
   `crates/banlieue-operator/tests/admission_policies.rs`. The offline CEL run
   `scripts/test-provider-connection-policy.py` evaluates the same cases.
4. **No new field.** The zonal name is a value of the existing fields.

## Consequences

- **Security posture is unchanged.** The allowlist's job is that a credential
  is never sent to a host banlieue was not told about by an operator who may
  edit the `Provider`. A zonal name is still a name in AWS's own
  `vpce.<dns suffix>` zone for this region and service, so the set of hosts an
  attacker could name widens only by the endpoints AWS itself issues for the
  same service in the same region (which the regional form already allowed).
  Tying `<az>` to the region closes the one new way to spell a wrong region.
- **Local zones and Outposts** (`ca-central-1-tor-1a` style names) are not
  accepted: they have no interface VPC endpoints of their own. Revisit if AWS
  issues them.
- The zone letter is not checked against the account's real zones (admission
  has no AWS access); a zone that does not exist fails at DNS, not at
  admission.
- Azure is unaffected (its endpoints are pinned by another rule).
