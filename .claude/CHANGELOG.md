# Changelog

Engineering log, newest entry first. Every entry carries `**Author:**`.

Rolled over every 50 entries (`make changelog-rollover`): older entries are
in [`changelog/`](changelog/), one file per rollover, named by the date it was
rolled. The last rollover moved 50 entries to
[`2027-01-01.md`](changelog/2027-01-01.md).

## [2027-01-01 21:30] - fix(libvirt): publish swtpm's ECC P-384 EK certificate as well as RSA (ADR-0045 amended)

**Author:** Erick Bourgeois

### Changed
- `crates/banlieue-provider-sdk/src/ek.rs`: `parse_ek_pems_str` keeps every
  `CERTIFICATE` block in a guest's EK report that parses as X.509, re-encoded
  from its DER, once each, at most `EK_CERTS_MAX` (2), looking at no more than
  eight blocks; more than two publishes nothing. `parse_ek_pem_str` (first
  block only) stays for the Cloud Hypervisor host's EK CA file.
- `crates/banlieue-provider-libvirt/src/guest.rs`: `EkProbe::Published` holds
  a list; `ek_probe_from_certificates` publishes it only when every
  certificate carries the domain's CN, so one foreign certificate makes the
  whole report a mismatch. The fake client applies the same gate.
- `crates/banlieue-provider-libvirt/src/reconciler/libvirtmachine.rs`: every
  published certificate is added to `tpmEndorsementCertificates`, once.
- `examples/21-cloud-config-guest-ek-certificate.yaml`: the guest exports NV
  `0x01c00002` (RSA-2048) and, when present, `0x01c00016` (ECC P-384) into
  `ek.pem`, renamed into place in one step, because the read stops once a
  certificate is recorded.
- `crates/banlieue-provider-libvirt/tests/live_ek.rs`: the seed exports both
  indices and the test requires two distinct certificates.
- ADR-0045 Decision 1 amended (the ECC index is `0x01c00016`, P-384, not
  `0x01c0000a`); ADR-0065's follow-up marked done; CALM flow
  `flow-publish-vtpm-ek-certificate` and `docs/src/architecture/flows.md`;
  roadmap 17 (A5 row and phase D note).

### Why
swtpm issues two EK certificates, but example 21 exported only the RSA index
and the reader parsed only the first PEM block, so on libvirt the list only
ever held RSA. Found in roadmap 09's phase 0 spike (2026-09-25); the fix then
sat on an unpushed branch and was redone on current main. Cloud Hypervisor
already read both host-side.

### Tests
- Unit: real `swtpm_localca` RSA and ECC P-384 fixtures (pair published in
  order, a repeat published once, three rejected, a foreign ECC certificate
  makes the report a mismatch); `build_status` publishes both once.
- Live: `live_ek.rs` against a libvirt host with swtpm 0.7.1 and a Debian 13
  guest: 1 passed (108 s), two certificates published, CN
  `<domain-name>:<domain-uuid>` on both, domain and volume removed.
  Example 21's optional ECC branch (a TPM without `0x01c00016`) is covered
  by reading, not by a live run.

### Threat model
Full pass, no boundary changes: the certificates cross the same guest to
provider boundary as before. A-6a names both indices; the substitution row
now requires every CN to match (`ek_probe_from_certificates`); the malformed
report row names `parse_ek_pems_str`, its count and block caps; the §8
guest-reported row adds that a guest may export RSA alone; §7 names example
21. Last full pass stays 2027-01-01 against ADR-0001 to ADR-0197 (no new ADR).

### Impact
- [ ] Breaking change
- [x] Requires cluster rollout (libvirt provider), and a rebuild of
  `tpmEnabled` images with the new example 21 layer; a member that recorded
  RSA alone keeps just that
- [ ] Config change only
- [ ] Documentation only
