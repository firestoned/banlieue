# Using banlieue from Rust: the `banlieue-api` crate

Every banlieue custom resource is generated from the Rust types in
`crates/banlieue-api`. The crate is not on crates.io: take it from this
repository at a release tag (more details [here](https://github.com/firestoned/banlieue/blob/main/docs/adr/0198-banlieue-api-by-git-tag-not-crates-io.md)).
A program that creates, reads or watches banlieue objects can use the same
types the API server's schema came from, instead of re-deriving them from
the CRD YAML.

## Add it

```toml
[dependencies]
# The release whose CRDs your cluster runs.
banlieue-api = { git = "https://github.com/firestoned/banlieue", tag = "v0.8.0" }
k8s-openapi = { version = "0.29", features = ["latest"] }
kube = { version = "5.3", features = ["client", "runtime"] }
```

- **Rust 1.95 or newer.** `banlieue-api` 0.8.0 requires kube `~5.3`, whose
  minimum Rust version is 1.95 (kube 5.2 carried the RUSTSEC-2026-0600 fix).
- **Match the installed release.** The tag `v0.8.0` holds the types of the
  `v0.8.0` CRDs. The API groups are `v1alpha1`, so any minor version may
  change them. Pin a tag, never a branch, and move it when you upgrade the
  cluster; cargo does not pick a newer release for you.
- **Earlier releases.** Releases up to the first of the 0.8 series were also
  published to crates.io, and stay there. Later ones are not.
- **Choose the Kubernetes version yourself.** Like any library built on
  k8s-openapi, the crate enables no Kubernetes version feature; your binary
  enables exactly one.
- **The crate is types only.** It brings no client, credential or TLS stack.
  Your program talks to the API server with its own identity, so give that
  identity only the RBAC its calls need; the same admission policies apply
  to it as to `kubectl`.

## Example

```rust
use banlieue_api::banlieue::VirtualMachine;
use kube::{Api, Client, api::ListParams};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let client = Client::try_default().await?;
    let vms: Api<VirtualMachine> = Api::namespaced(client, "default");
    for vm in vms.list(&ListParams::default()).await? {
        println!("{}", vm.metadata.name.unwrap_or_default());
    }
    Ok(())
}
```

`banlieue_api::prelude::*` brings in every kind from both API groups.

## Features

| Feature | What it adds |
| --- | --- |
| `yaml` | `banlieue_api::yaml`: YAML output as banlieue writes it |
| `crdgen` | The `crdgen` and `crddoc` binaries that write banlieue's CRDs and the [API reference](../reference/api.md). It enables k8s-openapi's `latest` version, so a library must not turn it on |

## Working on the crate

`cargo build -p banlieue-api` on its own fails in k8s-openapi's build
script, because nothing has chosen a Kubernetes version. Use the workspace
build, the tests (the dev-dependency chooses one), or
`K8S_OPENAPI_ENABLED_VERSION=1.36 cargo build -p banlieue-api`.
