# All Cryptography Is Post-Quantum

> **Every piece of cryptography banlieue adds, generates, links or documents
> is post-quantum, or is a recorded exception with a date to revisit it.**
> This covers key exchange, signatures, encryption at rest, the libraries
> that do any of it, and the scripts and docs that tell an operator which
> keys to make. Roadmap 26 tracks bringing what already exists up to this
> rule.

## Why

Two threats, with different timing:

- **Harvest now, decrypt later.** Traffic recorded today (hypervisor and cloud
  API calls carrying credentials, a moved guest's memory, datastore traffic)
  and data stored today (backups holding every Secret) can be decrypted once
  a quantum computer exists. Classical key exchange and classical encryption
  at rest are exposed **now**, so they come first.
- **Forgery.** A classical signature can only be forged by an adversary who
  has a quantum computer at the time of the attack. That is later, but CAs
  and trust roots banlieue mints live for years, so what is issued today
  must not have to be re-issued in a hurry.

## The rule

### 1. Libraries: only ones that can do post-quantum

Use a crypto library only if it implements ML-KEM (FIPS 203) **and** ML-DSA
(FIPS 204). In this workspace that is **aws-lc-rs**, reached directly or
through rustls (`banlieue-tls`), rcgen (`aws_lc_rs` feature) and x509-parser
(`verify-aws`).

- **Never** `ring` (banned in `deny.toml`), OpenSSL bindings (`openssl`,
  `native-tls`), or a RustCrypto signature or key-agreement crate (`p256`,
  `p384`, `ed25519-dalek`, `x25519-dalek`, `rsa`) in new code. The existing
  `p256`/`x509-cert` use in `banlieue-attestation-ca` and
  `banlieue-provider-cloud-hypervisor` is roadmap 26's to replace, not a
  precedent.
- Hash-only and parsing crates (`sha2`, `x509-parser` without its `ring`
  feature) are fine: they neither agree keys nor sign.
- A new crate that brings any of the banned ones in, even through a default
  feature, is a miss. Turn the feature off or pick another crate.

### 2. Key exchange: X25519MLKEM768

- **Every TLS client and server** builds its config from `banlieue-tls`
  (`banlieue_tls::provider()`), which offers `X25519MLKEM768` first. Never
  build a rustls config from a provider of its own.
- **A link banlieue owns at both ends is post-quantum only:** TLS 1.3 with
  `X25519MLKEM768` as the single group, so a classical peer fails the
  handshake. `crates/banlieue-provider-cloud-hypervisor/src/move_link.rs` is
  the pattern.
- **A peer banlieue does not control** may negotiate a classical group, as
  long as banlieue offers the hybrid first. Each such peer is listed in threat
  model §8 with its measured group and a *Revisit when*.

### 3. Signatures: ML-DSA where banlieue verifies, P-384 otherwise

- **banlieue signs and banlieue verifies** (internal CAs, link certificates,
  tokens between banlieue components): ML-DSA (`ML-DSA-65` by default).
- **Someone else verifies** and does not accept ML-DSA yet (Kubernetes PKI,
  SPIRE, JOSE, a cloud API, an SSH server): use ECDSA P-384 or larger, never
  RSA-2048, P-256 or Ed25519 for a new key. Record the verifier in threat
  model §8. If ML-DSA is unsupported only because a library lacks it, plan
  for a composite or a switch as soon as it does.
- Hardware keys banlieue does not choose (a TPM's EK or AK, a cloud vTPM's
  certificate chain) are out of scope. Record them as accepted risks; do
  not wrap them in a weaker check.

### 4. Encryption at rest and symmetric primitives

- Anything encrypted to a public key (backups, exported key material, sealed
  bundles) uses a hybrid ML-KEM recipient: age 1.3 or later with
  `mlkem768x25519`, or GnuPG 2.5 or later composite keys. Never a classical
  OpenPGP or RSA recipient.
- Symmetric encryption is AES-256 (GCM) or ChaCha20-Poly1305. Never AES-128
  for new data.
- Hashes for integrity or identity are SHA-256 or larger. SHA-1 and MD5 are
  refused, never accepted as a fallback.

### 5. Scripts, examples and docs follow the same rule

A script that makes a key (`openssl req -newkey`, `certtool
--generate-privkey`, `ssh-keygen`) names a post-quantum or P-384 algorithm
explicitly. It never takes the tool's default and never writes `rsa:2048`.
An operator guide that tells someone to configure TLS on a datastore,
hypervisor or registry names the post-quantum setting (PostgreSQL 18
`ssl_groups`, an ML-KEM-capable GnuTLS or OpenSSL) and says what happens on
a version that cannot do it.

### 6. Never claim it without measuring it

"Post-quantum" in an ADR, doc, changelog or PR is a measured property. Measure
a link with `crates/banlieue-tls/tests/live_pq_probe.rs`
(`PQ_PROBE_HOST=bar.foo.io PQ_PROBE_EXPECT=X25519MLKEM768`), or `openssl
s_client -groups X25519MLKEM768` (OpenSSL 3.5 or later), and keep a test that
fails if the property regresses (as `crates/banlieue-tls/src/lib_tests.rs`
does for the provider's group order).

## Checks before finishing

```sh
cargo tree --workspace --target all -e normal,build -i ring      # nothing to print
cargo deny check bans                                             # ring stays banned
rg -n --glob '!target/**' 'p256|p384|ed25519-dalek|x25519-dalek|^rsa ' Cargo.toml crates/*/Cargo.toml
rg -n --glob '!target/**' 'rsa:2048|newkey rsa|PKCS_ECDSA_P256|PKCS_ED25519|PKCS_RSA' crates scripts docs/src
```

Each hit in the last two must either be in roadmap 26's inventory or be
gone. A new one is a miss.

## When the rule meets an ADR

A change that adds a key, a certificate, a TLS link, a token or an encrypted
store is architecturally significant: its ADR says which algorithm it uses
and, for any classical one, why and until when. The threat-model pass
(`rules/threat-modeling.md`) then checks the §8 entry exists.

## Checklist

- [ ] No crypto library without ML-KEM and ML-DSA added (`cargo tree -i ring` empty, `cargo deny check bans` passes)
- [ ] Every TLS config comes from `banlieue-tls`; banlieue-to-banlieue links are `X25519MLKEM768` only
- [ ] New signing keys are ML-DSA, or P-384 with the verifier recorded in threat model §8
- [ ] Data at rest encrypted to a hybrid ML-KEM recipient; AES-256 or ChaCha20-Poly1305; SHA-256 or larger
- [ ] Scripts name the key algorithm; no `rsa:2048`, no tool defaults
- [ ] Every post-quantum claim measured, with a regression test
