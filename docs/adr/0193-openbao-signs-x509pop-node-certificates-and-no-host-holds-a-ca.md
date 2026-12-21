<!--
Copyright (c) 2026 Erick Bourgeois, banlieue
SPDX-License-Identifier: Apache-2.0
-->
# 0193: OpenBao signs every x509pop node certificate, and no Cloud Hypervisor host holds a CA

- **Status:** Accepted
- **Date:** 2026-12-16
- **Deciders:** Erick Bourgeois
- **Supersedes:** [ADR-0146](0146-cloud-hypervisor-guests-may-attest-with-x509pop-and-a-certificate-their-host-signs.md) Decisions 7 and 8, for a host that chooses the OpenBao signer (they stay as written for every other host)
- **Related:** mediatore ADR-0104 ("OpenBao signs every `x509pop` node certificate, and no host holds a CA"), whose Decision 3 is this ADR's subject; [ADR-0146](0146-cloud-hypervisor-guests-may-attest-with-x509pop-and-a-certificate-their-host-signs.md) Decisions 1 to 6 (the opt-in, the per-guest signer, its socket and framing), which stand; [ADR-0143](0143-firecracker-host-attestation-ca-and-guest-signer.md) (the local-CA signer, kept); [ADR-0060](0060-cloud-hypervisor-first-class-provider-topology.md) Decision 5 (the provider's own ServiceAccount and its renewed token); [ADR-0003](0003-provider-deployment-topology.md) (the per-Provider names); [ADR-0181](0181-all-cryptography-is-post-quantum.md)

## Context

ADR-0146 gives each Cloud Hypervisor host that opts in to x509pop its own
attestation CA: the provider holds the key, signs each guest's CSR on vsock port
1025, and SPIRE's `x509pop` bundle trusts the host CA (Decision 2) or, through
Decisions 7 and 8, an upstream root that signed it. Either way every host is a CA.

mediatore ADR-0104 (accepted 2026-12-16) removes that for the deployment it serves,
two to three thousand hosts: revoking one host must not be a CA operation, and no
host may hold an issuer or an intermediate. OpenBao becomes the only CA. The
provider on each host keeps the guest's half exactly as it is (the socket, the
framing, the guest-side checks) and, instead of signing, has OpenBao sign each
request under the provider's own identity. The SPIRE server's template names the
agent after the leaf's URI SAN, `x509pop://<trust domain>/provider/<name>`, which
OpenBao's PKI role fixes from the login, so a host can obtain certificates only
under its own name.

That leaves banlieue four things to decide: which name, how the provider logs in,
what it asks for and checks, and how a host chooses this signer.

## Decision

### 1. The host config chooses the signer; the local CA stays

`[attestation]` (ADR-0146 Decision 1) now chooses exactly one signer:

- `ca_dir = "<dir>"`: the host's own CA, as today (ADR-0146, and the Firecracker
  design of ADR-0143). Nothing changes for an existing host.
- `[attestation.openbao]`: OpenBao signs; the host holds no CA and needs no
  `ca_dir`. Fields: `address` (a bare `https` origin), `auth_mount` (the Kubernetes
  auth mount), `auth_role`, `pki_mount`, `pki_role`, `trust_domain` and `audience`
  (Decision 4, default `openbao`).

Both, or neither, is refused at parse time, as is any value outside its rule:
mounts are `/`-separated segments of letters, digits, dots, dashes and underscores
(the installer's existing `valid_path`), roles are one such segment
(`valid_segment`), the trust domain is a SPIFFE trust domain (lowercase letters,
digits, dots, dashes, underscores, at most 255 characters), and the address passes
the same origin checks as the client (Decision 6). The provider never starts with a
half-configured section. `certificate_ttl_secs` serves both signers, within the
signer's existing bounds (5 minutes to 7 days); it now defaults to one day, which
only matters for a hand-written section, since the installer always writes it.

### 2. The certificate names the provider's own ServiceAccount

The leaf carries exactly one URI SAN,
`x509pop://<trust domain>/provider/<ServiceAccount>`, where the ServiceAccount is
the provider's own: `workload_name(<ProviderClass>, <Provider>)`, for example
`banlieue-provider-cloud-hypervisor-host-a`. The subject CN is the machine's
`metadata.uid`, as with the local CA (`signer_subject`).

mediatore's broker computes the same name from a machine's placement, so the
`naming` module (`workload_name`, `cluster_scoped_name`, `truncate_with_hash`,
`MAX_NAME_LEN`, `WORKLOAD_NAME_PREFIX`, the FNV-1a hash) moves from
`banlieue-provider-sdk` to `banlieue-api`, the crate mediatore already depends on
(with `default-features = false`). The functions are pure over `&str`, so the move
adds no dependency to `banlieue-api`. `banlieue-provider-sdk` re-exports it
(`pub use banlieue_api::naming;`), so no other caller changes. Tests in
`banlieue-api` pin exact names, a truncated one included: the strings are a
contract with mediatore.

At start the provider reads its own token's claims and refuses to run when the
ServiceAccount there is not the one its certificates would name: OpenBao stamps the
token's name, so every signing would otherwise fail verification.

### 3. One login, one signing, one revoke, per guest request

For each request that passed the guest-side checks:

1. a fresh token for the provider's own ServiceAccount, scoped to the configured
   audience (Decision 4);
2. `POST /v1/auth/<auth_mount>/login` with `{"role": <auth_role>, "jwt": <that token>}`;
3. `POST /v1/<pki_mount>/sign/<pki_role>` with exactly
   `{"csr", "common_name": <machine uid>, "uri_sans": <the SAN>,
   "exclude_cn_from_sans": true, "ttl": "<certificate_ttl_secs>s"}`, under the
   token from step 2;
4. `POST /v1/auth/token/revoke-self`, best effort, whether or not step 3 worked.

The role side this relies on (OpenBao's configuration, not banlieue's): the login
role binds the namespace and the name pattern and pins the audience, issues tokens
with `token_num_uses` 1, a short TTL and no default policy; the PKI role templates
`allowed_uri_sans` on the login alias metadata `service_account_name`, so the SAN
in step 3 is the only one it will sign for this host.

### 4. The login uses an audience-scoped token, never the host's API token

The provider does **not** send its API token (`/etc/banlieue/credentials/token`,
audience the API server). For each login it requests a new token for its own
ServiceAccount through the TokenRequest API, with `audiences: [<audience>]`
(default `openbao`) and `expirationSeconds: 600`, the API server's floor. The token
is held in memory for the one login, never written and never logged.

Why: a token's audience says who may accept it. The API token is accepted by the
API server; sent to OpenBao, anyone who can read OpenBao's requests (its audit
device, a proxy, a compromised OpenBao) could replay it against the cluster with
the provider's permissions. An OpenBao-audience token is refused by the API server,
and OpenBao's role pinning `audience=openbao` refuses an API token, so each
credential is useless at the other end. It also lives ten minutes, not the API
token's renewal period, and is minted per login, so a leaked one expires before it
is worth much.

This is the same call the provider already makes to renew its API token
(`token.rs`), with an audience. The Role the operator renders for the provider
already allows `create` on `serviceaccounts/token` for its own ServiceAccount alone
(`resourceNames`, `crates/banlieue-operator/src/workload.rs`), so no RBAC changes.

### 5. The answer is evidence, not authority

The guest-side checks of ADR-0143 Decision 4 run first and unchanged, before any
OpenBao call: the size cap, the subject's alphabet, the per-subject rate limit, a
PEM CSR, an EC P-256 key, the CSR's own signature. The CSR forwarded is the one
parsed, re-encoded.

What OpenBao returns is checked before the guest sees any of it: the leaf parses as
exactly one certificate; its public key is the CSR's; its subject has exactly one
CN and it is the machine UID; its SubjectAltName holds exactly one name, the
requested URI; it is not a CA (no `CA:TRUE`, no `keyCertSign` or `cRLSign`). The
reply is the leaf, then the chain from `ca_chain` (or `issuing_ca` when there is no
`ca_chain`), without any self-signed certificate and without a repeat of the leaf or
of an earlier entry, every certificate re-encoded from what was parsed. A chain entry
that does not parse refuses the whole answer. Any failure answers the guest nothing
(fail closed) and is counted in `Outcomes`: `upstream` when OpenBao did not sign,
`bad_issued` when its certificate was refused.

### 6. Where the code lives

- `banlieue-attestation-ca` keeps all certificate logic and gains no network code:
  a `GuestSigner` trait (async) that the serve loop takes instead of the concrete
  `Signer`, implemented by `Signer` (unchanged, synchronous inside) and by a new
  `RemoteSigner<I: Issuer>`, which runs the guest-side checks, calls the issuer and
  verifies its answer. Existing callers pass `Arc<Signer>` as before.
- The OpenBao HTTPS client moves from `banlieue-host` to
  `banlieue-provider-cloud-hypervisor::openbao` (`Client`: a bare `https` origin
  only, the host's own trust store through the process's aws-lc-rs provider, no
  redirects, connect and request timeouts, a 1 MiB response cap, errors that name
  the step and the HTTP status and never a body, token or request). The installer
  depends on the provider crate already and the provider must never depend on the
  installer (ADR-0067 Decision 3), so the provider crate is the one place both can
  use; the installer's `OpenBao` now wraps that client. The provider's
  `OpenBaoIssuer` (Decisions 3 and 4) sits beside it. The loopback-HTTP constructor
  tests need exists only under `cfg(test)` or the crate's `testing` feature, which
  only the installer's dev-dependency enables.
- A host on the OpenBao signer is never held `Ready=False` for a missing or expired
  `spec.attestation.hostCa` (ADR-0146 Decision 4 and the `HostCaExpired` hold): it
  has no host CA. Those holds stay for the local CA.

## Consequences

- A host on the OpenBao signer holds no CA key and no PKI credential at rest. Its
  standing credential is the ServiceAccount token it already had; what it can obtain
  from OpenBao is one ten-minute audience token per login, one one-use OpenBao token
  per signing, and certificates under its own name only, until its OpenBao entity is
  disabled (mediatore ADR-0104 Decision 5). Revoking a host is an OpenBao and SPIRE
  operation; nothing on the host changes.
- OpenBao is on the path of every guest's first certificate and every renewal. An
  OpenBao outage refuses those requests (counted as `upstream`); a guest's agent keeps
  its SVID for one SVID lifetime, as mediatore ADR-0104 records.
- Each request costs one TokenRequest against the API server and three OpenBao
  calls. With renewal at half a 24-hour TTL this is a few requests a second across
  thousands of hosts; the per-guest rate limit bounds a misbehaving guest.
- ADR-0146 Decisions 7 and 8 (an upstream-signed host CA; the installer's one-time
  OpenBao signing of it) are superseded for a host on this signer and kept, with their
  code, for every other host. `Provider.spec.attestation.hostCa` is not used by such a
  host.
- `banlieue-api` gains the `naming` module, a public contract: changing a name now
  breaks mediatore's agent IDs as well as banlieue's own objects.
- No installer flag writes `[attestation.openbao]` yet: an operator writes the
  section (documented in the Cloud Hypervisor guide). Adding it to
  `banlieue host cloud-hypervisor install` is follow-up work.
- Proven against a real OpenBao (2026-12-19, OpenBao 2.7.1 and again on 2.7.4): the
  templated `allowed_uri_sans` on Kubernetes auth alias metadata (the leaf's one URI SAN
  is the provider's own name; another provider's name is refused), the `audience` pin on
  the login role (a token for another audience is refused), and the reply shape of
  `sign/<role>` (`certificate`, `issuing_ca`, `ca_chain` and `serial_number`). The unit
  tests drive the client against a loopback server and a fake PKI that signs with real
  keys.
- Live on three Cloud Hypervisor hosts (2026-12-19 and 2026-12-20, banlieue v0.7.7):
  the provider logged `attestation signer ready (OpenBao signs, no CA on this host)`, a
  CSR written to a running VM's signer socket came back with the machine UID as CN, not
  the CSR's, and twelve pool guests and three gateway VMs with no vTPM attested to SPIRE
  with certificates signed this way.

### Post-quantum posture

The node certificate is EC P-256, because SPIRE's `x509pop` attestor does not
accept ML-DSA (mediatore ADR-0104's posture, roadmap 26's register of classical
exceptions): the signer still accepts only a P-256 CSR, as with the local CA, and
names no algorithm for OpenBao, whose CA and role choose the issuing key. When
`x509pop` accepts ML-DSA, the CSR check and OpenBao's role move together. The TLS
session to OpenBao is a far end banlieue does not run: the client offers
X25519MLKEM768 first through `banlieue-tls`'s aws-lc-rs provider (ADR-0181), and a
classical fallback is OpenBao's listener's choice. No symmetric cryptography is
added.
