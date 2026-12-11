# 0192 - EC2 image publishing under a static access key

- **Status:** Accepted
- **Date:** 2026-12-10
- **Proposed:** 2026-12-10
- **Deciders:** Erick Bourgeois
- **Related:** Reverses Decision 6 of [ADR-0185](0185-ec2-static-access-key-fallback-where-federation-is-unworkable.md); builds on [ADR-0162](0162-publishing-a-vmimage-into-a-cloud.md) Decision 9 and [ADR-0159](0159-cloud-provider-credentials-by-workload-identity-federation.md) Decision 3.

## Context

A `Provider` that authenticates with `credentialsRef` and `roleArn`
(ADR-0185) cannot publish a `Url` `VMImage`: the image controller reports
`StaticKeyPublishUnsupported` (`crates/banlieue-provider-ec2/src/reconciler/image.rs::static_key_url_row`),
admission refuses `spec.connection.ec2.publisher` together with `credentialsRef`
(`deploy/admission/provider-connection.yaml`), and operators publish the AMI by
hand: S3 upload of the VMDK, `ImportSnapshot` with the VM Import role, tags,
`RegisterImage` (UEFI, TPM 2.0, IMDSv2, ENA, 10 GiB gp3). The maintainer wants
the same automatic flow as a web-identity `Provider`.

### Why it was refused

The publish Job is a pod in the build namespace running as
`banlieue-ec2-publisher`. For a federated `Provider` it holds only a projected
ServiceAccount token (audience `sts.amazonaws.com`) and exchanges it for the
publisher role (`reconciler/publish_job.rs::env`, `image_publish.rs::credential_mode`).
A static-key `Provider` has no token AWS trusts, so the Job would need
credentials from somewhere else. The only way ADR-0185 saw was the access key
by `secretKeyRef`, which the `banlieue-provider-jobs` policy forbids, for a good
reason: the build namespace holds the imagebuilder's cloud-config Secrets, and
a pod reads any Secret of its namespace through a mount. A long-lived key in
that namespace would be readable by every pod there and would never expire.

### Options

The key itself never goes into the Job in any option. What differs is how the
Job obtains short-lived credentials.

- **A. Literal session credentials in the Job's `env`.** The provider, which
  already holds the key, calls `sts:AssumeRole` on `publisher.roleArn` (a
  fresh session, name `<namespace>.<name>.publish`, a duration of
  `publisher.sessionDurationSeconds`, default 3600, and an inline session
  policy narrowing it to the publish actions on the staging bucket, the
  import, the tags and `RegisterImage`), and writes `AWS_ACCESS_KEY_ID`,
  `AWS_SECRET_ACCESS_KEY` and `AWS_SESSION_TOKEN` as `value:` env entries of the
  Job. No RBAC grant and no admission rule changes (the policy already allows
  `value:`). Cost: the credentials are readable by anyone who can `get` Jobs or
  Pods in the build namespace and appear in API audit logs at `Request` level
  and above. They expire, but the Job is kept 24 hours for its logs, and a
  session cannot be refreshed inside a long upload.
- **B. A per-Job Secret in the build namespace, mounted by that Job only.** The
  provider writes `Secret/ec2-publish-<job>` with the session, owned by the Job,
  and the Job mounts it as a file. Needs: `create`, `delete` on `secrets` for
  the provider in the build namespace (a `create` cannot be limited by
  `resourceNames`, so the provider could also create other Secrets there), and
  an exception in `banlieue-provider-jobs` for a Secret volume whose name is
  that Job's own (CEL can match the prefix and the Job's name). Cost: a wider
  provider grant and a hole in a policy whose point is "no Secret in a provider
  Job"; benefit: Secret read RBAC, not `get pods`, guards the value, and it stays
  out of the Job spec and audit bodies at `Metadata` level.
- **C. The Job holds the static key and assumes the role itself.** Rejected: it
  puts the long-lived key in the build namespace, the exact exposure
  Decision 6 of ADR-0185 avoided.
- **D. Keep refusing, and ship the hand flow as a documented command.** No new
  exposure and no automation; the maintainer has asked for automation.
- **E. Publish from the provider pod.** Rejected: the disk is on the build
  volume, which only the Job mounts, and a multi-GiB upload would run inside the
  reconcile path.

## Decision

The maintainer chose **A** on 2026-12-10: web identity is not possible at this
site, so publishing must use `AssumeRole`, as the runtime does. **B** is the
recorded follow-up if the exposure of a session in the Job spec (readable by
whoever can `get` Jobs or Pods in the build namespace, and in audit logs) is
not acceptable to the cloud team: it replaces the `env` values by a per-Job
Secret and needs the provider grant and the admission exception described
above.

1. A `Provider` with `credentialsRef`, `roleArn` and `publisher` is valid.
   Admission stops refusing `publisher` with `credentialsRef`, but requires
   `roleArn` too (the key must assume a role, never publish as itself).
   `publisher.roleArn` is the role the key assumes for publishing, and its
   trust policy must name the key's user.
2. The session is minted by the provider per Job, never by the Job, so the key
   never leaves the provider pod. The session carries an inline session policy
   limiting it to the publisher's staging bucket, `ImportSnapshot` and its
   polling, `CreateTags`, `RegisterImage`, `DeregisterImage`, `DeleteSnapshot`,
   `iam:PassRole` of the VM Import role only, and its duration is
   `publisher.sessionDurationSeconds` (default 3600, bounded to STS's range and
   the role's maximum). A session that would outlive its Job is not reused: a
   retry mints a new Job and a new session.
3. The Job's environment carries the session and `AWS_REGION`; the
   `--role-arn` flag is omitted, so `image_publish` takes its existing
   "session in the environment" mode (`CredentialMode::Session`). The
   `banlieue-ec2-publisher` ServiceAccount, the read-only artifacts volume and
   every other control in `build_job` stay as they are.
4. The row reasons stay: `StaticKeyPublishUnsupported` is removed and replaced
   by `PublisherNotConfigured` when `publisher` is absent, as for federation.

## Consequences

- A static-key `Provider` publishes like a federated one; the hand-run VM Import
  flow is no longer needed.
- Defense in depth, with what exists and what is missing. Exists: the key stays
  in the provider pod; a session is 1 hour at most and scoped by the role's
  policy and the inline session policy; the Job is non-root, read-only root
  filesystem, no API token, in a policy-restricted namespace. Missing under A:
  confidentiality of the session against readers of Jobs and Pods in the build
  namespace and against audit logs; no refresh inside a Job. Under B the first is
  closed at the price of a wider provider grant and an admission exception.
- Threat model: a new row under the publish path (S, I, E: a stolen session is
  good for one hour on the staging bucket and the import), the TB-3 text that
  says "the publish Job never receives the key" is amended to "never receives
  the key, only a session", and a new accepted risk for A with *Revisit when*
  ADR-0176's pattern reaches AWS, or the cloud team objects to env-borne
  sessions.
- Implemented 2026-12-10: admission lets `publisher` with `credentialsRef` and
  `roleArn` through (`deploy/admission/provider-connection.yaml`); `banlieue-aws`
  `AssumeRole` takes an inline `Policy` and `AssumeRoleSource::assume` mints one
  uncached session; `Ec2ClientFactory::publish_session` and
  `client.rs::{publish_session_config, publisher_session_policy}` mint it
  with the key; `publish_job.rs::build_job` puts it in `env` and drops the token
  volume and `--role-arn`; `StaticKeyPublishUnsupported` is gone;
  `Ec2Publisher.sessionDurationSeconds` (default 3600) is new in the CRD.
- Residual risk (threat model section 8): a session is readable by whoever can
  `get` Jobs or Pods in the build namespace, for at most the session length.
  *Revisit when* the cloud team objects, or federation reaches this site (Option B,
  or web identity).
