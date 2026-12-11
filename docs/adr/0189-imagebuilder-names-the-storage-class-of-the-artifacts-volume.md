# 0189 - The imagebuilder names the StorageClass of the artifacts volume

- **Status:** Accepted
- **Date:** 2026-12-10
- **Deciders:** Erick Bourgeois
- **Related:** Extends [ADR-0010](0010-vmimage-build-pipeline-imagebuilder.md) (the artifacts PVC is the only channel from the build to a provider) and [ADR-0115](0115-rebuild-an-artifact-whose-node-local-volume-was-lost.md) (what happens to a node-local artifacts volume)

## Context

Every `VMImage` build ends in a volume: kairos-operator creates a
PersistentVolumeClaim (`<build>-artifacts`, `ReadWriteOnce`, 10Gi) for the
`OSArtifact` the imagebuilder applies, and each provider's import, digest and
push Job mounts it. The imagebuilder never says which StorageClass that claim
uses, so it takes the cluster's default. On a cluster whose default class is
node-local (`local-path`), a built disk lives on one node: a node replacement
loses it (ADR-0115 exists for that), a Job can only run where the volume is,
and the data is not on storage anyone backs up.

A site that has shared network storage (NetApp Trident, here) wants the
artifacts there, **without** changing the default class for every other
workload in the cluster, which would put unrelated claims on that storage too.
The `OSArtifact` CRD already carries the knob: `spec.volume` is a
PersistentVolumeClaim spec, including `storageClassName`. Only banlieue never
sets it.

## Decision

1. **A new imagebuilder setting names the class:** `--build-storage-class`
   (`BANLIEUE_BUILD_STORAGE_CLASS`). Unset or empty means today's behaviour:
   no `spec.volume`, so the cluster default applies.
2. **When set, every `OSArtifact` the imagebuilder applies carries
   `spec.volume`** with that `storageClassName`, `accessModes:
   [ReadWriteOnce]` and `resources.requests.storage: 10Gi`. The last two are
   what kairos-operator creates by default; they are written out so the claim
   is the same whether the operator merges `spec.volume` with its defaults or
   uses it as given.
3. **Changing the setting never rebuilds anything.** A PVC's class cannot be
   changed, and kairos-operator does not rebuild a changed `OSArtifact`, so an
   existing build keeps its volume until its `VMImage` is rebuilt for another
   reason or an operator deletes the `OSArtifact` and its claim. The setting
   is deliberately **not** part of the staleness check
   (`spec_matches`, `bundles_match`): rolling it out must not rebuild every
   image at once.
4. **The rebuild gate is unchanged.** A volume on network storage has no
   `nodeAffinity`, so `pinned_hostname` returns `None` and the volume is never
   judged lost (ADR-0115 Decision 3). That is the correct reading: the data
   survives the node.
5. **No new permission and no new boundary.** The imagebuilder already writes
   `OSArtifact`; the class name is a field of that write. The setting lives in
   the imagebuilder's own configuration (`deploy/imagebuilder/configmap.yaml`),
   not in any `VMImage`, so a tenant cannot pick the class.

## Consequences

- A site moves new builds onto shared storage with one setting and a restart,
  and leaves every other claim where it is.
- Retain-policy classes (Trident's shared classes here) leave the volume
  behind when a build's claim is deleted; the operator who deletes a build
  also removes the released PV. Recorded in the how-to, not automated.
- A class name that does not exist leaves the claim `Pending` and the build
  waiting; the `VMImage` reports the build as not ready. The flag is not
  validated against the cluster at startup (the imagebuilder has no
  StorageClass permission and gains none).
- Pods that mount a shared `ReadWriteOnce` claim from different nodes still
  need the class to support it; the site picks a class that does.
