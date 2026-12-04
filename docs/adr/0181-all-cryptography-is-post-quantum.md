<!--
Copyright (c) 2026 Erick Bourgeois, banlieue
SPDX-License-Identifier: Apache-2.0
-->
# 0181: All cryptography is post-quantum

- **Status:** Accepted
- **Date:** 2026-12-03
- **Deciders:** Erick Bourgeois
- **Related:** Extends [ADR-0170](0170-post-quantum-tls-with-aws-lc-rs.md)
  (post-quantum key exchange in TLS) from key exchange to every primitive;
  [ADR-0143](0143-firecracker-host-attestation-ca-and-guest-signer.md) (the attestation CAs it
  changes); [ADR-0127](0127-move-a-cloud-hypervisor-vm-between-hosts-in-a-zone.md)
  Decision 10 (the move link); [ADR-0164](0164-azure-inframachine-and-a-first-party-arm-client.md)
  (the Azure SSH key); roadmap 26 phase 0; threat model §7.20 and §8.

Not implemented. Roadmap 26 phases A to E implement it; this ADR records
the decision and phase 0's findings.

## Context

ADR-0170 made key exchange post-quantum: every TLS client in banlieue uses
rustls with the aws-lc-rs provider, offering `X25519MLKEM768` first, and
`ring` is banned. That closed the "harvest now, decrypt later" exposure for
every peer that accepts the hybrid. It left the rest of banlieue's
cryptography alone. ADR-0170's Consequences said so: signatures stay
classical everywhere, and whether the other crypto crates must move "is a
separate decision". This is that decision.

The maintainer's requirement (2026-10-03, strengthened 2026-11-25): all
cryptography is post-quantum, and no library anywhere in banlieue may be
one that cannot do post-quantum cryptography.

A roadmap 26 audit of the tree on 2026-12-03 found:

| What | Today | Who verifies |
| --- | --- | --- |
| `banlieue-attestation-ca`, the CH host CA and the guest certificates it signs | ECDSA P-256 through RustCrypto `p256` and `x509-cert`, which have no ML-DSA | SPIRE's `x509pop` attestor, through mediatore |
| Firecracker's per-host attestation CA | ECDSA P-256 (rcgen `PKCS_ECDSA_P256_SHA256`) | as above |
| Firecracker's guest CSR check | `x509-parser`'s `verify_signature` | banlieue |
| CH move-link certificates | Ed25519 (rcgen `PKCS_ED25519`) | banlieue, at both ends |
| Azure provider's throwaway SSH key | Ed25519 (aws-lc-rs) | Azure |
| `scripts/bootstrap-libvirt-tls.sh` | certtool's default key type | libvirtd (GnuTLS) and banlieue |
| `scripts/bootstrap-proxmox-host.sh`, `scripts/dev-oidc-{kind,k0s}.sh` | RSA-2048 | pveproxy, the Kubernetes API server |

Phase 0 asked what each library and each verifier can do.

### Findings: the libraries banlieue already links

1. **aws-lc-rs 1.19** signs and verifies ML-DSA-44, -65 and -87 in its
   stable API (`signature::ML_DSA_65_SIGNING`, `PqdsaKeyPair`). No
   `unstable` feature is needed.
2. **rcgen 0.14.10** has `PKCS_ML_DSA_44`, `PKCS_ML_DSA_65` and
   `PKCS_ML_DSA_87` behind its `aws_lc_rs` feature, the one banlieue already
   enables. It issues ML-DSA certificates today.
3. **rustls 0.23.47's aws-lc-rs provider** verifies ML-DSA certificates and
   offers the ML-DSA TLS 1.3 signature schemes (`0x0904` to `0x0906`), and
   loads an ML-DSA private key as a signer. **rustls-webpki 0.103** verifies
   ML-DSA through aws-lc-rs. A TLS 1.3 link whose two ends are banlieue can
   therefore be ML-DSA end to end with the dependencies already in the tree.
4. **x509-parser 0.18.1's `verify_signature`** knows RSA, ECDSA and Ed25519
   only. It cannot verify an ML-DSA signature, so it cannot be the
   signature check anywhere that ML-DSA must be accepted. Its parsing is
   unaffected.
5. **RustCrypto `p256` and `x509-cert`** have no ML-DSA. They are the
   crates the library rule forbids.

### Findings: the verifiers banlieue does not control

6. **SPIRE `x509pop`** (v1.16.0, the latest release, built with Go 1.27.4):
   its proof-of-possession challenge accepts an RSA or ECDSA leaf key only
   (`pkg/common/plugin/x509pop/x509pop.go`, `case *rsa.PublicKey` and
   `case *ecdsa.PublicKey`). The **guest's leaf key** must stay classical.
   The **chain** above the leaf is verified by Go's `crypto/x509`, which
   lists `*mldsa.PublicKey` among its supported keys at Go 1.27 (Go's
   `crypto/mldsa` exists from 1.26). Whether SPIRE's chain verification
   accepts an ML-DSA-signed intermediate is not yet measured.
7. **Azure** accepts RSA (2048 bits or more) and Ed25519 SSH keys for a
   Linux VM, and not ECDSA (Microsoft's "Create and manage SSH keys"
   guide). Neither is post-quantum, and P-384 is not an option there.
8. **GnuTLS**, which libvirtd uses: ML-DSA certificates and certtool support
   arrived in 3.8.9 (experimental); 3.8.10 is the first release that signs
   TLS 1.3 handshakes with ML-DSA. A libvirtd host's ML-DSA readiness
   therefore depends on its distribution's GnuTLS version, host by host.
9. **Proxmox VE, vCenter and the Kubernetes API server:** not yet measured.

Sources: [Go `crypto/mldsa`](https://pkg.go.dev/crypto/mldsa),
[Go `crypto/x509` 1.27](https://pkg.go.dev/crypto/x509@go1.27.0),
[SPIRE `x509pop.go`](https://github.com/spiffe/spire/blob/main/pkg/common/plugin/x509pop/x509pop.go),
[Azure SSH key types](https://learn.microsoft.com/azure/virtual-machines/linux/create-ssh-keys-detailed),
[GnuTLS 3.8.9](https://lists.gnupg.org/pipermail/gnutls-help/2025-February/004875.html),
[GnuTLS 3.8.10](https://lists.gnupg.org/pipermail/gnutls-help/2025-July/004883.html).
The Rust findings were read from the crate sources at the versions pinned
in `Cargo.lock`.

## Decision

1. **The rule is `.claude/rules/post-quantum-crypto.md`.** This ADR is its
   record. Every change that adds a key, certificate, TLS link, token or
   encrypted store follows it, and its ADR names the algorithm used.

2. **aws-lc-rs is banlieue's only cryptographic library.** It is reached
   directly, through rustls (built from `banlieue-tls`), through rcgen
   (`aws_lc_rs`) or through rustls-webpki. Hash and parsing crates (`sha2`,
   `x509-parser` for parsing) stay. No crate that signs, verifies or agrees
   keys is allowed unless it can do ML-KEM and ML-DSA. That rules out
   `ring`, `openssl`, `native-tls`, `p256`, `p384`, `ed25519-dalek`,
   `x25519-dalek` and `rsa`. Signature *verification* goes through aws-lc-rs
   or rustls-webpki, never `x509-parser`'s `verify_signature` (finding 4).

3. **Key exchange is ADR-0170, tightened.** `X25519MLKEM768` first on every
   link. A link whose two ends are banlieue offers `X25519MLKEM768` alone
   and refuses a classical peer, as the move link already does. Classical
   fallback stays only for peers banlieue does not control, each one
   measured and listed in threat model §8.

4. **Signatures: ML-DSA-65 where banlieue verifies.** Every key and
   certificate that only banlieue components verify is pure ML-DSA-65
   (FIPS 204, NIST category 3, matching ML-KEM-768). It is not a composite
   ML-DSA plus ECDSA: the composite certificate drafts are not final and
   none of the libraries above implements them. A TLS link of that kind
   also restricts its signature schemes to ML-DSA, so both the handshake
   and the certificate are post-quantum.

5. **Classical floor: ECDSA P-384, where someone else verifies and cannot
   take ML-DSA.** Never RSA, P-256 or Ed25519 for a new key, with one
   exception: a verifier that takes neither ML-DSA nor P-384. There the
   strongest key it accepts is used and the exception is recorded. Each
   classical key is listed in threat model §8 with its verifier and a
   *Revisit when*. Applied to the findings:
   - **Attestation:** the guest's leaf key moves to P-384 (finding 6). The
     host CA moves to rcgen on aws-lc-rs. It signs with ML-DSA-65 if SPIRE
     verifies an ML-DSA-signed chain, measured in roadmap 26 phase B, and
     with P-384 otherwise.
   - **Move link:** ML-DSA-65 certificates and schemes (Decision 4).
   - **Azure SSH key:** stays Ed25519, the recorded exception (finding 7).
     The key is generated per VM, never written down and never used to log
     in, so forging it gains nothing. Revisit when Azure accepts a
     post-quantum or P-384 SSH key.
   - **libvirt:** `bootstrap-libvirt-tls.sh` names its key type. It uses
     ML-DSA-65 where the host's GnuTLS is 3.8.10 or later, and P-384
     otherwise (finding 8).
   - **Proxmox VE, the dev OIDC scripts and test fixtures:** P-384 until a
     measurement shows the verifier takes ML-DSA.

6. **Encryption at rest and symmetric primitives.** Anything encrypted to a
   public key uses a hybrid ML-KEM recipient (age 1.3 or later with
   `mlkem768x25519`, or GnuPG 2.5 or later composite keys). Symmetric
   encryption is AES-256-GCM or ChaCha20-Poly1305. Integrity and identity
   hashes are SHA-256 or larger, and SHA-1 and MD5 are refused.

7. **Hardware and guest-image keys are out of scope.** TPM endorsement and
   attestation keys, Azure's vTPM chain and NitroTPM are chosen by the
   hardware or the cloud. LUKS and systemd-cryptenroll inside the guest
   belong to the image and mediatore. They are recorded in §8, not
   replaced.

8. **It is enforced by the build, not by memory.** `deny.toml` bans every
   crate Decision 2 rules out. A `make check-pqc` target adds
   `cargo tree -i ring` and the rule's source checks (`rsa:2048`,
   `PKCS_ECDSA_P256`, `PKCS_ED25519`, `PKCS_RSA`), and CI runs it. A known
   exception is listed in the target, with a link to its §8 row, so a new
   one fails the build.

9. **A post-quantum claim is a measurement.** A link is called post-quantum
   only after `crates/banlieue-tls/tests/live_pq_probe.rs` or `openssl
   s_client -groups X25519MLKEM768` (OpenSSL 3.5 or later) has shown it. A
   key is called ML-DSA only with a test that fails if it becomes
   classical.

## Consequences

- Every new key, link and dependency has a decided algorithm. An ADR or PR
  that adds classical cryptography has to name the verifier that forces it,
  and the threat model has to carry it.
- RustCrypto `p256` and `x509-cert` leave the workspace. `banlieue-attestation-ca`
  loses its "pure Rust, no FFI" property (ADR-0143 Decision 6): it will
  link AWS-LC, as every banlieue binary already does since ADR-0170.
- Host attestation CAs need a rotation path. Existing P-256 CAs keep
  signing for running guests until the new CA has been in every trust
  bundle. Roadmap 26 phase B designs it, following ADR-0143's CA lifecycle.
- ML-DSA certificates and signatures are much larger than ECDSA ones
  (ML-DSA-65: 1,952-byte public key, 3,309-byte signature). A move-link
  handshake grows by a few kilobytes, which is negligible next to the
  guest memory it carries. Guest attestation keeps its classical leaf, so
  its CSR size does not change.
- Some exposure remains, and it is recorded rather than hidden: the Azure
  SSH key, the guest leaf key, the peers that negotiate a classical group,
  the links banlieue does not terminate (PostgreSQL 17, GnuTLS libvirtd,
  WireGuard), and the PKI of Kubernetes, SPIRE and OIDC. Each one is listed
  in threat model §8 and revisited when its verifier changes.
- Choosing pure ML-DSA rather than a composite means a flaw found in
  ML-DSA would leave no classical signature to fall back on. That is
  accepted: it holds only where banlieue verifies, and a re-issue there is
  one release.
