# 0190 - Host-resident providers fetch built disks from the cluster, by port-forward

- **Status:** Accepted
- **Date:** 2026-12-10
- **Deciders:** Erick Bourgeois
- **Amends:** [ADR-0064](0064-artifact-delivery-to-host-resident-providers.md) (Decisions 1 to 4: how a built disk reaches a host, and the host cache's file names), [ADR-0060](0060-cloud-hypervisor-first-class-provider-topology.md) Decision 5 (the host credential's reach), [ADR-0010](0010-vmimage-build-pipeline-imagebuilder.md) (the deferred artifact server)
- **Related:** [ADR-0189](0189-imagebuilder-names-the-storage-class-of-the-artifacts-volume.md) (the StorageClass of the artifacts volume), [ADR-0011](0011-libvirt-provider-own-client.md) (the rule, cited by ADR-0064, that bulk bytes stay out of reconcile loops)

## Context

ADR-0064 delivers a built raw disk to a Cloud Hypervisor host through an OCI
registry: the imagebuilder pushes it, the host pulls it by digest. That
decision weighed and rejected streaming the bytes through the Kubernetes API
server (Option 4) and a small artifact server (Option 2).

Running it showed the cost of the registry. A disk is built on a PVC in the
cluster, pushed to a registry, then pulled by the host: three hops, a second
credential system (a push identity in the cluster, a pull identity on every
host), and a third party's availability and permissions in the boot path. On a
real host the pull identity was rejected by the registry while the push
identity worked on another host, so a built, healthy image could not be used
for weeks. Each hop is a place for a supply chain or permission fault that has
nothing to do with the disk.

The disk already sits in the cluster, built there. The host already holds a
cluster credential (ADR-0060 Decision 5) and already reaches the API server.

Measured on a current image: the raw disk is 2,086,666,240 bytes; gzipped it
is 383,390,932 bytes, a factor of 5.4. Decompressing it on the host takes
under 14 seconds including the download from a registry in the same data
centre.

## Decision

1. **The host fetches a compressed copy of the disk from a serving pod in the
   cluster, through `pods/portforward`.** The transfer is HTTP with `Range`
   over the forwarded port. The control signal stays a CRD field (below);
   only the bytes use the API server's port-forward. No registry is involved.
2. **An artifact store.** One PersistentVolumeClaim in the build namespace,
   `banlieue-artifact-store`, `ReadWriteMany`, with the StorageClass and size
   set by the site (`--artifact-store-class`, `--artifact-store-size`; the
   manifest in `deploy/imagebuilder/` ships a placeholder class and 50Gi).
   It holds one file per built image, nothing else.
3. **A publish step in the imagebuilder.** When a `VMImage` has a host-resident
   source (or any source that sets `spec.hostDelivery`, to be fixed at
   implementation) and its build artifact is `Ready`, the imagebuilder runs a
   Job beside the existing digest and push Jobs. It mounts the artifacts PVC
   read-only and the store read-write, gzips the raw disk to
   `<vmimage-name>-<raw sha256>.raw.gz` under a temporary name, renames it
   into place, and reports through the Job's result (as the push Job does):
   `status.buildArtifact.served` with `file`, `rawSha256`, `rawSize`,
   `compressedSha256` and `compressedSize`. The raw hash is the one the
   digest Job already computes; the compressed hash is new.
4. **One fixed serving pod.** `banlieue-artifact-serve-0`, from a StatefulSet
   named `banlieue-artifact-serve` (a StatefulSet because its pod name is
   stable), mounts the store **read-only** and runs `banlieue
   artifact-serve`, a first-party subcommand: HTTP/1.1 `GET` and `HEAD` with
   single `Range`, on a plain file name matching
   `^[A-Za-z0-9._-]+\.raw\.gz$`, no directory listing, no other method. The
   pod has no ServiceAccount token, runs non-root with a read-only root
   filesystem and every capability dropped, and a NetworkPolicy denies all
   ingress (port-forward is delivered by the kubelet and does not need one).
5. **The host's reach is one pod.** The operator renders, for each
   `cloud-hypervisor` Provider, a Role in the build namespace granting
   `get` and `create` on `pods/portforward` (kube-rs opens a WebSocket `GET`, kubectl a
   `POST`) and `get` on `pods`, both with
   `resourceNames: [banlieue-artifact-serve-0]`, and a RoleBinding to the
   host's ServiceAccount. Nothing grants a port-forward to any build pod, and
   the host still reads no Secrets. The build namespace and pod name the
   provider connects to come from the host's own configuration
   (`[artifacts]` in `/etc/banlieue/cloud-hypervisor.toml`, ADR-0062 Decision
   4), never from the cluster.
6. **The host pulls, verifies, unpacks.** The existing
   `banlieue-ch-import@` unit opens the port-forward (kube-rs
   `Api::<Pod>::portforward`, no `kubectl`), requests the file with a
   `Range`-resuming retry loop, checks `compressedSha256` over what it
   received, then gunzips into the sparse writer while computing the raw
   hash, and renames the result into place only when `rawSha256` matches.
   Either mismatch fails the unit and leaves nothing behind. The hashes come
   from `VMImage.status`, so the channel (the API server, a kubelet, a pod)
   is not trusted for integrity, as the registry was not.
7. **The host cache names a file `<vmimage-name>-<rawSha256>.raw`.** The name
   is a label for people; the hash is verified, not trusted. A sidecar
   `<file>.pulled` (the owning `VMImage` UID and both hashes) marks a file
   banlieue pulled, and **only a file with that marker is ever evicted**:
   an admin-placed `BackingFile` (ADR-0064 Decision 5) never carries one, so a
   name that merely looks like a pulled file is never deleted. Files named
   `sha256-<hex>.raw` from ADR-0064 stay recognised as pulled for the
   transition. Two `VMImage`s with the same raw hash get two names; the
   second is a reflink or sparse copy of the first (`place_copy`), so
   storage is shared where the filesystem allows it. `keep_unreferenced`
   counts per name. A file name cannot exceed 255 bytes, so a
   `VMImage` whose name leaves no room for `-`, 64 hex digits, `.raw` and the
   `.partial` suffix (178 characters; `MAX_CACHED_VMIMAGE_NAME`) is refused
   with `InvalidArtifact` rather than truncated, and the image-name limit in
   `plan.rs` is 255. The host's import unit receives the two hashes as
   `RAW_DIGEST` and `COMPRESSED_DIGEST` (its environment file takes only
   letters and underscores).
8. **What the host reads from status.** `status.buildArtifact.served` when
   present, and the host ignores `ociArtifact`. The registry push and the
   `[registry]` host section remain, selected only when `served` is absent,
   for sites that still use them; a follow-up ADR removes them when none do.
   No new `VMImage` field is writable by a tenant: `served` is imagebuilder
   status.
9. **The store is garbage-collected by the imagebuilder.** A file in the
   store that no `VMImage`'s `status.buildArtifact.served.file` names is
   removed, except one younger than a grace period (so a publish in flight
   is not removed). Rebuilding an image replaces its file; deleting a
   `VMImage` removes it.
10. **Gates before this counts as implemented.**
    - Enabling `kube`'s `ws` feature must keep `cargo tree -i ring` empty and
      `cargo deny check bans` passing; if it does not, the client is written
      against `hyper` upgrade directly or this ADR is revisited.
    - The first implementation records a measured pull from a Cloud
      Hypervisor host (bytes, seconds, a deliberately interrupted and
      resumed transfer) in its changelog entry. Port-forward throughput is
      **not measured yet**; if it is too slow for the site, the fallback is
      an in-cluster mutual-TLS artifact server with the same status fields,
      a new ADR, not a silent change.

## Consequences

- No registry in the path for a Cloud Hypervisor host, and no pull credential
  on any host. A built image is usable as soon as it is published to the
  store.
- Five times fewer bytes than a raw transfer, and one gzip layer is already
  the format ADR-0064 used, so the host's gunzip and sparse writer are reused.
- **The API server now carries image bytes.** This is the Option 4 ADR-0064
  rejected, accepted here for a compressed file through one subresource, with
  the control plane's load bounded by one transfer per host at a time and
  resumed with `Range`. ADR-0011's rule stands for what it was written for:
  bytes still never flow through a reconcile loop; the import unit moves them.
- **A stolen host token can read every stored image.** Those are the images
  that host runs anyway, nothing else is reachable (no Secret, no build pod,
  no other volume), and the grant is revocable by deleting the Provider
  (ADR-0060). The threat model's TB-10 and A-13 change accordingly.
- A shared `ReadWriteMany` volume becomes infrastructure: it needs a class
  that supports it (the shared NAS class in ADR-0189 does), 50Gi is a site
  choice, and a full store fails publishes with a visible condition, not
  silently.
- A new first-party subcommand (`artifact-serve`) and a new Job shape need
  tests, an admission allowance in `deploy/admission/` and a NetworkPolicy in
  `deploy/network-policies/`.
- The registry path keeps working until a later ADR retires it, so no site is
  forced to move.
- Not decided here: signature verification of stored artifacts (ADR-0064's
  follow-up still applies), and serving anything but compressed raw disks.
