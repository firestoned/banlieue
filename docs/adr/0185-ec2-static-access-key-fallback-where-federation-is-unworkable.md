# 0185 - EC2 static access key fallback where federation is unworkable

- **Status:** Accepted
- **Date:** 2026-12-08
- **Deciders:** Erick Bourgeois
- **Amended:** 2026-12-08 (Decisions 1, 2 and 5: the key may assume a configured role; `AssumeRole` returns to `banlieue-aws`, signed by the key)
- **Amended:** 2026-12-10 (Decision 6: a static-key `Provider` with `roleArn` publishes on a per-Job session, [ADR-0192](0192-ec2-image-publish-under-a-static-access-key.md))
- **Related:** Uses the exception in [ADR-0159](0159-cloud-provider-credentials-by-workload-identity-federation.md) Decision 4; reverses the "no static access key mode" amendment of 2026-12-01 in [ADR-0174](0174-ec2-inframachine-and-a-first-party-aws-client.md); follows the Secret authorization of ADR-0157.

## Context

ADR-0159 makes workload identity federation the only way a cloud provider
authenticates, and allows one exception (Decision 4): a static key "where
federation is shown to be unworkable for a specific deployment", documented
as a fallback and never used in examples. ADR-0174's amendment of 2026-12-01
removed the EC2 provider's experimental access key path because no deployment
had shown that. The amendment named the way out for a cluster without a
public ServiceAccount issuer: ADR-0176's pattern (OpenBao signs the
assertion), "once extended to AWS", and said that until then such a cluster
could not run an EC2 provider.

That deployment now exists. The on-premises management cluster has no public
issuer, its AWS account sits inside an organisation that provides IAM
identities rather than letting banlieue create them (no IAM OIDC provider
and no role that trusts this cluster), and nothing in ADR-0176's pattern
exists for AWS. The cloud team issues an access key for the project's IAM
identity. Waiting for federation means no EC2 provider at all, so this is the
case Decision 4 was written for. The maintainer has stated it unworkable
here.

What stays true from the removal: the key path was dead code that the
controls neutralised. The fallback must therefore be explicit per `Provider`,
not a flag on the binary, and must reuse the controls that exist rather than
add a second way to read a Secret.

## Decision

1. **A `Provider` opts in, in its spec.**
   `spec.connection.credentialsRef` names a Secret in the Provider's namespace
   with `accessKeyId` and `secretAccessKey` (and an optional `sessionToken`,
   for a key the cloud team issues as a session). That is the only thing that
   selects this mode; nothing else does. `spec.connection.ec2.roleArn` keeps
   its meaning of "the role to act as", and what it means depends on the mode:
   - **No `credentialsRef`:** web identity (ADR-0159). `roleArn` is required.
   - **`credentialsRef`, no `roleArn`:** the key signs requests directly and
     the key's own identity is the runtime identity.
   - **`credentialsRef` and `roleArn`:** the key calls `sts:AssumeRole` on
     `roleArn` and the session signs requests. This is the shape for an
     account whose cloud team issues a user key that may only assume the
     project's role.
   Neither `credentialsRef` nor `roleArn` is `ConnectionInvalid`, refused at
   admission. `roleArn` is optional in the CRD for this reason.

2. **AssumeRole is configurable, per Provider, and signed by the key.** With
   both set, `banlieue-aws` calls `sts:AssumeRole` signed by the key (an
   `AssumeRoleSource` over `StaticSource`; it replaces the removed
   `AssumeRole` of 2026-12-01 and takes the shape of the deleted code,
   `git show 2252dc3`). The session lasts 900 seconds (STS's floor) and is
   refreshed before it ends, so a copied session is good for at most fifteen
   minutes while the key stays the long-lived secret. Configurable fields,
   all on `spec.connection.ec2` and all optional: `roleSessionName` (default
   `<namespace>.<name>` of the Provider, so CloudTrail names who acted),
   `externalId` (sent when set; the role's trust policy may require it; it is
   not a secret and is never logged as one), `sessionDurationSeconds` (default
   900; bounded to STS's range; the role's maximum session duration applies),
   and `stsEndpoint` (the region's own STS name or a VPC endpoint of it, as
   for web identity; admission pins it, since the signed call goes there).
   Without `roleArn` there is no STS call at all. `publisher` stays refused
   with `credentialsRef` (Decision 6).

3. **The Secret is read through the existing, narrow path.** The operator
   renders a `Role` whose `resourceNames` is the one Secret the Provider
   names, as it already does for the other backends' `credentialsRef`
   (`crates/banlieue-operator/src/workload.rs`). The shared `ClusterRole`
   (`deploy/provider-ec2/rbac/clusterrole.yaml`) keeps granting no Secret
   access. Admission authorizes the reference as for every `credentialsRef`
   (`deploy/admission/provider-credentialsref-authorization.yaml`, ADR-0157):
   whoever sets it must be able to `get` or `reference` that Secret.

4. **Memory only, re-read on rotation.** The provider holds the key in memory,
   never logs it, never writes it to a file or an environment variable, and
   re-reads the Secret when it builds a client, so a rotated key takes effect
   without a restart. (Since 2026-12-27 the client, and with it the assumed
   session, is kept while the key and the connection are unchanged; it was
   built anew on every reconcile, one `AssumeRole` each time.) A malformed connection, a missing Secret or key, or a
   bad session name or ExternalId is `ConnectionInvalid`. A key that AWS
   refuses, or an `AssumeRole` AWS denies, fails on the first AWS call and is
   `Unauthorized`, the same as web identity; either message carries the AWS
   error code and no key material.

5. **The request destination stays pinned.** Every request carries a
   signature, and a key can be replayed against a host that is not AWS. The
   endpoint pins of ADR-0174 (the region's own EC2 and Service Quotas names,
   or a VPC endpoint of them) apply unchanged in this mode, and the STS
   endpoint is pinned the same way whenever `roleArn` is set with
   `credentialsRef`, so a signed request goes only to AWS.

6. **No image publishing in this mode.** The publish Job would need the key
   through `secretKeyRef`, which admission refuses for a provider's Job, and
   widening that is a separate decision. A static-key Provider serves
   `Template` VMImages (a hand-published AMI ID) and not `Url` ones; the
   VMImage controller reports that plainly.

7. **Documented as a fallback, never the example.** `docs/src/providers/ec2.md`
   and `deploy/provider-ec2/README.md` present federation first and this mode
   under "When federation is not possible", with the key-handling rules:
   the Secret is created by hand or by an ExternalSecret, never committed,
   never in a flux repository; rotate it on the cloud team's schedule.

## Consequences

- An EC2 provider runs on a cluster without a public issuer today, without
  waiting for ADR-0176's pattern to reach AWS. That pattern remains the
  better answer; when it exists, this mode is removed or kept only for the
  clusters that still need it.
- A long-lived credential sits in a Kubernetes Secret, so etcd encryption at
  rest and the Secret's RBAC now matter for AWS. This is an accepted risk in
  the threat model with a *Revisit when* of ADR-0176's pattern reaching AWS,
  and a key rotation expectation.
- Blast radius is the key's policy. banlieue cannot narrow it, so the cloud
  team's policy is the control; the runtime policy files say what the
  provider needs and nothing more.
- No session expiry bounds a stolen key the way fifteen-minute sessions
  bound a stolen token. Revocation is the cloud team deactivating the key.
- The 2026-12-01 removal stays right for the binary: there is still no flag,
  no environment variable and no hidden path. The mode is a field of the
  CRD, visible to admission, audit and `kubectl get`.
- CRD change: `Ec2Connection.roleArn` becomes optional, and `roleSessionName`,
  `externalId` and `sessionDurationSeconds` are added. Existing Providers that
  set `roleArn` are unaffected.
- `AssumeRole` returns to `banlieue-aws` for this one case, signed by a key
  from a Secret. The long-lived key now only calls STS and is not used to
  sign EC2 calls when a role is named, so the role's policy, session limit and
  trust conditions (including an ExternalId) bound what a stolen key can do
  beyond assuming that one role.
