<!--
Copyright (c) 2026 Erick Bourgeois, banlieue
SPDX-License-Identifier: Apache-2.0
-->
# A sample Lambda MicroVMs build context

The smallest build context that a `lambda-microvms` `VMImage` can publish
and that a `VirtualMachine` or a `VirtualMachinePool` can run: a
`Dockerfile` at the root and `server.py`, a Python standard-library HTTP
server. It is what
[`../38-virtualmachine-lambda-microvms.yaml`](../38-virtualmachine-lambda-microvms.yaml)
points at, and it is enough for the e2e suites (`make lambda-microvms-e2e`,
`make lambda-microvms-pool-e2e`): it answers the run hook with 200 for any
payload, a cloud-config included.

| File | What it does |
| --- | --- |
| `Dockerfile` | `FROM public.ecr.aws/lambda/microvms:al2023-minimal`, installs `python3` from the Amazon Linux repository (the minimal base has no interpreter), copies `server.py`, and starts it |
| `server.py` | The application on port **8080** (where the service's HTTPS proxy sends requests) and the runtime hooks on port **9000** (the `VMImage`'s `microvm.port`) |

The hooks, which the service calls as a `POST` on the hook port
(`/aws/lambda-microvms/runtime/v1/<hook>`; the server answers by the last
path segment, so a bare `/ready` or `/run` works too):

- `ready`: 200 once the application listener is up. The service snapshots
  memory and disk after it.
- `run`: 200 for any body, valid JSON or not. It makes this MicroVM's own
  key here and nowhere earlier: every MicroVM of an image version restores
  the same snapshot, so anything made before it is shared by all of them.
  `GET /` on the application port shows the key's fingerprint, never the
  key, so two MicroVMs can be seen to differ.
- `validate`, `suspend`, `resume`, `terminate`: 200.

The `VMImage` source for it, with `port: 9000` and the hooks it serves:

```yaml
sources:
  - providerClass: lambda-microvms
    kind: BuildContext
    ref: https://artifacts.example.com/banlieue/lambda-microvms-context.zip
    checksum: sha256:<the digest printed below>
    microvm:
      baseImage: al2023-1
      baseImageVersion: "4"   # a major version the region lists; never latest
      port: 9000
      hooks:
        run: true
        suspend: true
        resume: true
      readyTimeoutSeconds: 120
```

## 1. Zip it

The checksum is of the zip's bytes, so zip it the same way every time:
fixed modes and modification times, a fixed file order, no extra fields.
From the repository root:

```sh
make lambda-microvms-context-zip
# .../target/lambda-microvms-context.zip
# checksum: sha256:<64 hex>
```

`LAMBDA_MICROVMS_CONTEXT_ZIP` names another output, and
`LAMBDA_MICROVMS_CONTEXT_DIR` with `LAMBDA_MICROVMS_CONTEXT_FILES` another
context. By hand, the target does this:

```sh
work=$(mktemp -d)
cp examples/lambda-microvms-context/Dockerfile examples/lambda-microvms-context/server.py "$work/"
(cd "$work" && chmod 0644 Dockerfile server.py \
  && TZ=UTC touch -t 198001010000.00 Dockerfile server.py \
  && TZ=UTC zip -X -D -q "$PWD/lambda-microvms-context.zip" Dockerfile server.py)
shasum -a 256 lambda-microvms-context.zip     # or sha256sum
rm -rf "$work"
```

The same files zipped this way give the same digest on Linux and macOS
with Info-ZIP 3.0. Whatever you do, compute the checksum over the file you
upload: the publish Job checks it before anything is staged, and a
mismatch is `ChecksumMismatch`. This README stays out of the zip.

## 2. Host it on an `https://` URL

The publish Job fetches the zip itself, with a plain `GET` and no
credentials of its own: `https://` only, redirects only to `https://`, at most
512 MiB. Any host the Job's pod can reach works: a release asset, an
artifact server, or an object store. A presigned object-store URL works
too, but it lands in the `VMImage`'s spec and it expires; the Job needs it
only until the context is staged (`s3://<stagingBucket>/<provider>/sha256-<hex>.zip`
is reused while it exists), so a new digest needs a fresh URL.

## 3. Name it from a `VMImage`

Put the URL in `ref` and the digest in `checksum`, as above, or edit
[`../38-virtualmachine-lambda-microvms.yaml`](../38-virtualmachine-lambda-microvms.yaml).
`baseImageVersion` must be one the region lists for the `Provider`'s
architecture:

```sh
aws lambda-microvms list-managed-microvm-image-versions \
  --image-identifier arn:aws:lambda:ca-central-1:aws:microvm-image:al2023-1 --region ca-central-1
```

A new context is a new digest and so a new **version** of each image,
never an overwrite. The guide,
[`docs/src/providers/lambda-microvms.md`](../../docs/src/providers/lambda-microvms.md),
has the rest of the image contract.

## Changing it

- Keep per-instance identity, keys and entropy in the `run` hook.
- The server runs as `nobody` (`USER 65534:65534`): nothing in it needs
  root. Keep a non-root `USER` as the last one unless your own content
  needs root.
- Install nothing from the network at run time: a MicroVM leaves only
  through the egress connectors its `Provider` maps, which for an isolated
  sandbox reach nothing but your proxy. Builds have internet egress.
