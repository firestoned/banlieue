# 26: Post-quantum cryptography everywhere

> **Goal.** Bring every piece of cryptography in banlieue up to
> `.claude/rules/post-quantum-crypto.md`: post-quantum key exchange on every
> link, ML-DSA on every key that banlieue both signs and verifies, P-384 (not
> RSA-2048, P-256 or Ed25519) where someone else verifies and cannot take
> ML-DSA yet, and no crypto library in the graph that cannot do ML-KEM and
> ML-DSA.
>
> **Stop condition.** `cargo tree` shows no signature or key-agreement crate
> other than aws-lc-rs, and `deny.toml` bans the rest. Every key and
> certificate banlieue mints for its own components is ML-DSA. Every
> remaining classical algorithm is in threat model §8, naming the verifier
> or peer that forces it and when to revisit it. A CI gate fails on a new
> exception.
>
> **Status (2026-12-03): phase 0 done.** [ADR-0181](../../docs/adr/0181-all-cryptography-is-post-quantum.md)
> is Accepted, with the library and verifier findings. Key exchange was
> already done (see below). Phases A to E are the rest.

Baseline when written: `f18fd26` (2026-12-03). This roadmap reserves
**ADR-0181 to ADR-0183**.

## Where banlieue stands (audit, 2026-12-03)

### Already post-quantum

- **Key exchange on every TLS client** (ADR-0170). `crates/banlieue-tls`
  installs rustls' aws-lc-rs provider with `X25519MLKEM768` first, and
  `crates/banlieue-tls/src/lib_tests.rs` asserts that order. Peers that
  accept it are protected today: a Go 1.24+ Kubernetes API server, STS, EC2,
  EBS and S3 (measured, roadmap 24).
- **The CH move link is ML-KEM only** (`move_link.rs`): TLS 1.3, one group,
  `X25519MLKEM768`, so a classical peer is refused.
- **`ring` is banned** (`deny.toml`), and `cargo tree --target all -i ring`
  is empty. kube, reqwest, rcgen and x509-parser all use aws-lc-rs.
- **No SHA-1 or MD5** in a security path. libvirt uses mutual TLS rather
  than SASL DIGEST-MD5, and `prelay-kairos-raw` refuses an `md5:` checksum.

### Not post-quantum

| # | What | Algorithm today | Who verifies or peers | Where |
| --- | --- | --- | --- | --- |
| 1 | Host attestation CA and the guest certificates it signs; with the OpenBao signer (ADR-0193) no host CA, but the guest key the signer accepts is still P-256 only and OpenBao's CA signs | ECDSA P-256 via RustCrypto `p256` and `x509-cert` (a library with no ML-DSA) | SPIRE x509pop, in the guest's mediatore | `crates/banlieue-attestation-ca` (`signer.rs`, `remote.rs`), `crates/banlieue-provider-cloud-hypervisor` |
| 2 | Firecracker per-host attestation CA | ECDSA P-256 (rcgen `PKCS_ECDSA_P256_SHA256`) | as above | `crates/banlieue-provider-firecracker/src/attest/ca.rs` |
| 3 | CH move-link certificates | Ed25519 (rcgen `PKCS_ED25519`) | banlieue, on both ends | `crates/banlieue-provider-cloud-hypervisor/src/move_link.rs` |
| 4 | Azure throwaway SSH key | Ed25519 (aws-lc-rs) | Azure, which takes RSA or Ed25519 SSH keys only | `crates/banlieue-provider-azure/src/sshkey.rs` |
| 5 | Dev OIDC certificates | RSA-2048 (`openssl req -newkey rsa:2048`) | the kind or k0s API server | `scripts/dev-oidc-kind.sh`, `scripts/dev-oidc-k0s.sh` |
| 6 | Proxmox API certificate | RSA-2048 | banlieue (the Proxmox client) | `scripts/bootstrap-proxmox-host.sh` |
| 7 | libvirt mutual-TLS CA and certificates | `certtool --generate-privkey` default (RSA) | libvirtd (GnuTLS) and banlieue | `scripts/bootstrap-libvirt-tls.sh` |
| 8 | Classical fallback to peers without ML-KEM | X25519, P-256, P-384 | Azure Resource Manager and Entra ID (measured `secp384r1`), some vCenter, Proxmox VE and libvirtd builds | `crates/banlieue-tls` order, threat model §8 |
| 9 | Links banlieue does not terminate | classical | PostgreSQL 17 (kine), GnuTLS libvirtd without ML-KEM, WireGuard | operator side, threat model §7.20 and §8 |
| 10 | Cluster PKI, SPIRE CA, OIDC tokens (RS256), WebPKI | RSA or ECDSA | Kubernetes, SPIRE, JOSE | outside banlieue, threat model §8 |
| 11 | Test fixtures | RSA-2048 and P-256 certificates | tests only | `crates/banlieue-oci/src/tls_tests.rs`, `attest/test_support.rs` |

Rows 8 to 10 are not banlieue's to fix, only to record and re-measure. Rows
1 to 7 are this roadmap's work.

## Phases

### Phase 0: decide (ADR-0181) ✅

- [x] **ADR-0181, post-quantum cryptography as a project rule**: adopt
      `.claude/rules/post-quantum-crypto.md` as the decision of record:
      the library rule (aws-lc-rs only), ML-DSA-65 as the default signature,
      P-384 as the classical floor, the hybrid-recipient rule for data at
      rest, and the CI gate.
- [x] Confirm what each library can do at the versions pinned (ADR-0181
      findings 1 to 5):
      - rcgen 0.14.10: `PKCS_ML_DSA_44/65/87` behind the `aws_lc_rs`
        feature banlieue already enables; no unstable feature.
      - rustls 0.23.47 and rustls-webpki 0.103: verify ML-DSA
        certificates, offer and sign the ML-DSA TLS 1.3 schemes.
      - x509-parser 0.18.1 `verify_signature`: RSA, ECDSA and Ed25519
        only, so no ML-DSA. Signature checks move to aws-lc-rs or webpki.
- [x] For each verifier in the table, find the version that accepts ML-DSA
      (SPIRE and Go's `crypto/x509`, GnuTLS for libvirtd, Proxmox's
      pveproxy, Azure's SSH key types). Record the answer, with its source,
      in the ADR. Found (ADR-0181 findings 6 to 9): SPIRE `x509pop` takes
      an RSA or ECDSA leaf only (its chain is Go `crypto/x509`, which has
      ML-DSA at 1.27; measure in phase B); Azure takes RSA or Ed25519 SSH
      keys only; GnuTLS signs TLS handshakes with ML-DSA from 3.8.10.
      Proxmox VE, vCenter and the Kubernetes API server are still to
      measure, so P-384 there until then.

### Phase A: guard rails

- [ ] `deny.toml` also bans `openssl`, `native-tls`, `p256`, `p384`,
      `ed25519-dalek`, `x25519-dalek` and `rsa`, with a `wrappers` or
      per-crate exception for `p256` only until phase B removes it.
- [ ] A `make check-pqc` target (the rule's `rg` checks plus `cargo tree -i
      ring`), run by CI through the existing build workflow.
- [ ] The rule and the CI gate are linked from `CONTRIBUTING.md`.

### Phase B: ML-DSA where banlieue signs and verifies (ADR-0182)

- [ ] Move-link certificates (row 3): ML-DSA-65, and the link also refuses
      a classical signature scheme, so both halves of the handshake are
      post-quantum. A test asserts a peer with an Ed25519 certificate is
      refused.
- [ ] Attestation CAs (rows 1 and 2): move `banlieue-attestation-ca` off
      RustCrypto `p256`/`x509-cert` onto rcgen with aws-lc-rs, the same
      library as Firecracker's CA. Use ML-DSA if phase 0 found that SPIRE
      x509pop accepts it, otherwise ECDSA P-384, with SPIRE named in §8.
      Existing host CAs need a rotation path that does not strand running
      guests (as in ADR-0143's CA lifecycle).
- [ ] Remove `p256` and `x509-cert` from the workspace, and drop phase A's
      exception.

### Phase C: classical floor where someone else verifies

- [ ] `bootstrap-libvirt-tls.sh` (row 7): name the key type explicitly
      (`certtool --key-type=ecdsa --curve=secp384r1`, or ML-DSA when the
      distribution's GnuTLS takes it), and say which in
      `docs/src/providers/libvirt.md`.
- [ ] `bootstrap-proxmox-host.sh` (row 6): P-384 instead of RSA-2048.
- [ ] `dev-oidc-kind.sh` and `dev-oidc-k0s.sh` (row 5): P-384.
- [ ] Azure SSH key (row 4): keep Ed25519 if phase 0 confirms Azure accepts
      only RSA and Ed25519. The key is never used to log in, so the record
      in §8 says why it doesn't matter.
- [ ] Test fixtures (row 11): regenerate with P-384 or ML-DSA, so a test
      never quietly depends on an algorithm the rule refuses.

### Phase D: a strict mode for peers (ADR-0183)

- [ ] Decide whether a `Provider` can demand post-quantum key exchange
      (refuse a classical group) for a peer the operator knows supports it,
      for example a vCenter or Proxmox VE built with OpenSSL 3.5. Measure
      first, with `live_pq_probe`, which of the supported hypervisor
      releases offer `X25519MLKEM768`.
- [ ] If yes, add the field, the condition the provider reports when the
      peer falls back, and the docs.

### Phase E: docs and threat model

- [ ] Operator guides name the post-quantum setting for each link banlieue
      doesn't terminate: PostgreSQL 18 `ssl_groups`, an ML-KEM GnuTLS for
      libvirtd, age `mlkem768x25519` for datastore backups.
- [ ] Threat model: one §8 row per remaining classical item (rows 4, 8, 9,
      10, and any of 1 and 2 left at P-384), each with its *Revisit when*.
      Then a full pass, per `rules/threat-modeling.md`.

## Out of scope

- Hardware keys banlieue does not choose: TPM EKs and AKs, Azure's vTPM
  certificate chain, NitroTPM. These are recorded in §8, not replaced.
- Crypto inside the guest image (Kairos, systemd-cryptenroll, LUKS): that
  belongs to the image and to mediatore, not to banlieue's binaries.
