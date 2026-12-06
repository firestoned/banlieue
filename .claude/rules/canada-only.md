# Cloud Resources Are Created in Canada Only

> **Never create a VM, or any other cloud resource, in a United States region.**
> Every live run, e2e test, trial and manual probe that creates something in
> AWS or Azure creates it in a Canadian region. No exceptions for "it's only a
> quick test", for a cheaper or larger quota elsewhere, or for a service that
> launched in the US first.

## The regions

| Cloud | Use | Never |
| --- | --- | --- |
| AWS | `ca-central-1` (default), `ca-west-1` | any `us-*` region, including `us-east-1` and the GovCloud regions |
| Azure | `canadacentral` (default), `canadaeast` | any US location (`eastus`, `eastus2`, `westus*`, `centralus`, `northcentralus`, `southcentralus`, `westcentralus`, `usgov*`) |

A region outside both the United States and Canada is not a substitute
either: if a service is not in a Canadian region, the live run waits for it.
Say so, and record it in the roadmap as blocked on regional availability.

## What it covers

- **Creating anything:** VMs, EC2 instances, Lambda MicroVMs, images and
  snapshots, disks, buckets and storage accounts, galleries, networks,
  resource groups. If it is billed or holds data, it is in Canada.
- **Live and e2e tests:** `#[ignore]`d tests that reach a cloud are run with a
  Canadian `AWS_REGION` / `AZURE_LOCATION`. A test that defaults a region
  defaults a Canadian one.
- **What a reader copies:** commands in module docs (`//! AWS_REGION=...`),
  `docs/src/` pages, `examples/`, scripts, Makefile variables and README
  snippets use a Canadian region, so a copy-paste never creates something in
  the US.
- **Global endpoints are not regions.** IAM, STS's global endpoint,
  Organizations and other partitional services that AWS serves from
  `us-east-1` are not covered: nothing is created *in* a region there. Prefer
  the regional STS endpoint in Canada when a choice exists.

## What it does not cover

Offline fixtures and test vectors that create nothing: the AWS SigV4 suite in
`crates/banlieue-aws/tests/fixtures/sigv4/` (AWS's own published vectors,
which must stay byte for byte), recorded API responses, and unit-test strings
that check parsing of a region or ARN. These can name any region, because no
resource exists behind them. New fixtures still prefer a Canadian region.

## Before running anything live

```sh
echo "$AWS_REGION $AZURE_LOCATION"   # both Canadian, or the run does not start
```

Check the region a command will use **before** it creates anything, not
after. A resource created in the wrong region is deleted at once, and the
mistake is recorded in the run log.

## Checklist

- [ ] Every resource the run creates is in `ca-central-1`, `ca-west-1`,
      `canadacentral` or `canadaeast`
- [ ] Live-test docs, `docs/src/` examples, `examples/` and scripts name a
      Canadian region
- [ ] A service missing from Canada is recorded as blocked, not run elsewhere
