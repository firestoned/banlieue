# 0186 - EC2 extra tags may use banlieue- keys that banlieue does not set, and the digest tag is opt-in

- **Status:** Accepted
- **Date:** 2026-12-09
- **Deciders:** Erick Bourgeois
- **Related:** Amends [ADR-0158](0158-shape-of-a-cloud-provider-class.md) Decision 4 (ownership tags) for EC2; applies [ADR-0172](0172-azure-policy-governed-subscriptions.md) Decision 1 (configured extra tags) to EC2 with a narrower reserved set; changes how [ADR-0162](0162-publishing-a-vmimage-into-a-cloud.md) Decision 6 (the source digest) is recorded on EC2; builds on [ADR-0174](0174-ec2-inframachine-and-a-first-party-aws-client.md).

## Context

`spec.connection.ec2.tags` puts extra tags on everything a Provider creates,
for an account whose service control or tag policies require them. It refuses
every key that starts with `banlieue-`, in any case, so that a configured tag
can never pose as one of banlieue's ownership tags.

Two things in real accounts do not fit that rule.

1. **Cloud teams write IAM around their own `banlieue-` keys.** A role policy
   that allows `ec2:RunInstances`, `ec2:ImportSnapshot` and `ec2:RegisterImage`
   only when the request carries a particular tag, for example
   `aws:RequestTag/banlieue-purpose=banlieue`, is a normal way to bound a
   project role to the resources it made. banlieue sets none of those keys, and
   `ec2.tags` refuses them, so a Provider in such an account cannot launch or
   publish at all: every create call fails with `UnauthorizedOperation`, and no
   field can fix it. The prefix is wider than the thing it protects. What must
   stay out of configuration is the set of keys banlieue itself writes and reads
   back (ownership and adoption, ADR-0158 Decision 7), not every key that
   shares its prefix.
2. **The source digest tag is allowed in one account and refused in another.**
   ADR-0162 Decision 6 puts `banlieue-source-sha256` on a published image. The
   EC2 provider stopped setting it (`TODO(ccoe-tags)` in
   `crates/banlieue-aws/src/tags.rs`) because one account's tag policy lists
   only the ownership keys and `Name`: with the extra key, `CreateTags` on the
   import task is refused and the publish fails, so the digest travels in the
   description instead. The shipped policy
   (`deploy/provider-ec2/iam/runtime/publisher-ami.json`) does allow that key,
   so another account can have the tag. Hard-coding either answer is wrong for
   one of them.

## Decision

1. **The reserved set is the exact keys banlieue sets, not a prefix.** For EC2,
   `ec2.tags` refuses these five keys, compared case-insensitively:
   `banlieue-owner-uid`, `banlieue-owner-kind`, `banlieue-owner-namespace`,
   `banlieue-provider` and `banlieue-source-sha256`. Every other `banlieue-`
   key is allowed, so `banlieue-purpose` can be configured. `aws:` (any case)
   and `Name` stay refused, as do the length, count and character rules. A
   configured key still never overrides a banlieue tag, because the five are
   refused and banlieue's tags win in the merge.
   - The set lives once, as `BANLIEUE_SET_TAG_KEYS` and `is_banlieue_set_key` in
     `crates/banlieue-cloud/src/tags.rs`, with a test that fails if any `TAG_*`
     constant there is missing from it. A key banlieue starts to set later must
     be added in the same change.
   - Three places enforce it and must agree: `banlieue-aws`
     (`validate_extra_tags`), `banlieue-api` (`aws::validate_extra_tags`, run by
     admission-time validation) and the CEL rule in
     `deploy/admission/provider-ec2-governance.yaml`.
   - Azure keeps the prefix rule. Nothing here changes `banlieue-azure` or its
     admission policy; widening it is a separate decision for when an Azure
     account needs it.

2. **The digest tag is a Provider setting, off by default.**
   `spec.connection.ec2.tagSourceDigest` (boolean, default `false`). When
   `true`, the publisher also sets `banlieue-source-sha256=<64 hex>` on the
   import task, the snapshot and the AMI, in the create calls. When `false` (or
   unset) nothing changes: today's behaviour, for an account whose policy lists
   only the ownership keys and `Name`.
   - The digest stays in the description in both modes, and adoption of an
     existing image keeps reading the description
     (`digest_from_description`), so changing the setting never orphans or
     re-publishes an image.
   - The publish Job gets it as `--tag-source-digest`, next to `--tags`.
   - The extra-tag ceiling stays 44: 44 configured, four ownership tags,
     `Name` and the digest tag make 50, EC2's limit, so the setting needs no
     second count.

3. **Nothing else about ownership changes.** banlieue still deletes only a
   resource whose `banlieue-owner-uid` equals the object it acts for, adopts
   only on that tag, and treats an empty UID as foreign (ADR-0158 Decision 7).
   A configured `banlieue-purpose` is a label for the account's policy and
   carries no meaning to banlieue.

## Consequences

- A Provider in an account whose role is bounded by a `banlieue-` tag
  convention works: set that tag in `ec2.tags` and every instance, volume,
  import task, snapshot and AMI carries it from the create call.
- The new field is optional and defaults to today's behaviour, and the reserved
  set only gets smaller, so every existing Provider validates as before. CRD
  regeneration adds `tagSourceDigest`; `docs/src/providers/ec2.md` and the
  provider IAM README say when to set each.
- A Provider author can now label resources with keys a cloud team's IAM
  conditions match. That is the intended control surface, but it is not a new
  boundary: the role's policy, session and trust conditions still bound what
  the Provider can do, and choosing the role was already the Provider author's
  act. The threat model records it, with the exact-key refusal as the control
  that keeps ownership unforgeable.
- With `tagSourceDigest` on, an account whose tag policy does not list the key
  fails publishes with `UnauthorizedOperation` on `CreateTags`. The message
  names the action, so the fix (turn it off) is visible; the default avoids
  the case.
- ADR-0172 Decision 1 and ADR-0158 Decision 4 are unchanged for Azure and for
  the ownership keys everywhere. The `TODO(ccoe-tags)` notes in
  `banlieue-aws` and `banlieue-provider-ec2` are replaced by this setting.
