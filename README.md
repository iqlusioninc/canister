# canister 🛢️ <a href="https://www.iqlusion.io"><img src="https://storage.googleapis.com/iqlusion-production-web/img/logo/iqlusion-rings-sm.png" alt="iqlusion" width="32" height="32"></a>

[![crates.io][crate-badge]][crate]
[![docs.rs][docs-badge]][docs]
[![Build status][ci-badge]][ci]
[![Apache-2.0 license][license-badge]][license]
![Rust 1.88 or later][rustc-badge]

Run one container per VM on Google's stock Container-Optimized OS (COS).
Put the boot configuration and the Docker image in two separate instance
template metadata fields. Changing the image takes one edit in a new template.
Canister needs no custom OS image, agent download, container declaration API,
or nested virtualization. The Rust converter runs on your workstation.

## Start in the Google Cloud console

1. Create a new Compute Engine instance template. Select a clean
   **Container-Optimized OS** boot disk from the **cos-stable** family.
   Choose the workload's usual machine architecture, VPC, subnet, and service
   account. Leave the old container deployment UI unused.
2. Under **Advanced options > Management > Metadata**, add these two rows.
   Paste the whole YAML as plain text, including the first line.
   Do not use the Startup script field.

   | Key | Value |
   | --- | --- |
   | `user-data` | Contents of [canister-user-data.yaml][user-data] |
   | `canister-image` | `docker.io/library/nginx:alpine` for a disposable test, or your image reference |

3. Remove any `gce-container-declaration` from the new template. If you
   already use `user-data`, merge the cloud-config sections and review
   duplicate keys first. Keep existing unrelated metadata and boot tasks.
4. Create a single disposable VM. Check the service locally before opening
   ingress or adding it to a load balancer.

```sh
sudo systemctl status canister-prepare.service canister.service
sudo journalctl -b -u canister-prepare.service -u canister.service --no-pager
sudo docker inspect --format '{{.Config.Image}} {{.Image}} {{.State.Status}}' canister
curl -fsS http://127.0.0.1/
```

The curl check assumes the nginx example. Expect the preparation unit to be
active (exited), the application unit to be running, and the nginx welcome
page to be reachable. Check again after a controlled reboot. The application
unit can be inactive after a successful one-shot job.

**Incoming traffic.** Host networking gives the container the VM's ports.
COS blocks most incoming traffic by default. To allow a port, edit and
uncomment the example under `runcmd`, or use the converter's repeatable
`--tcp PORT` and `--udp PORT` flags. Each opens that IPv4 port on the host
for all sources that the VPC allows. Restrict VPC ingress to intended
clients and health checks. Configure IPv6 separately if used.

**Private images.** Use a fully qualified reference such as
`us-central1-docker.pkg.dev/PROJECT/REPOSITORY/APP@sha256:DIGEST`. The COS
credential helper uses the attached VM service account for standard
Artifact Registry Docker hosts, `gcr.io`, and its regional hosts. Grant
`roles/artifactregistry.reader` on the repository in its owning project,
including when the host and build projects differ. Check the VM access
scope (storage read-only or cloud-platform) and network path to the registry.
Public images use Docker's ordinary anonymous pull. Other private registries
need their own credential helper.

**Access.** Treat template and instance metadata writers as workload
deployers. The boot configuration runs as root. Workloads can reach the
VM's metadata server, so scope the attached identity accordingly. Keep
secrets, private keys, and registry passwords out of both metadata fields.
Use a digest for repeatable production rollouts. For COS Cloud Logging,
preserve `google-logging-enabled=true` and the appropriate log-writer access.

## Convert existing deployments

The ready-to-paste YAML covers the image-only case. To carry over a
Konlet deployment's arguments, environment, or volumes, run the offline
CLI on your workstation. Only the two generated metadata values go on the VM.

On Debian 13, download `SHA256SUMS` and the `.deb` for your architecture
from the same [GitHub Release][releases]. In the download directory, run

```sh
sha256sum --check --ignore-missing SHA256SUMS
sudo apt install "./canister-debian13-$(dpkg --print-architecture).deb"
canister render
```

Each release also includes standalone static Linux binaries for x86_64
and ARM64. Verify the download with the same checksum command, then use
`chmod +x` on the binary. The examples below build from source with Rust
1.88 or later on macOS or Linux. If you installed the package, skip
`cargo build` and use `canister` in place of `./target/release/canister`.

Canister 0.1 deployed binaries directly on the host. The 0.2 CLI replaces
the old `deploy` and `run` commands. It reads Konlet declarations and
metadata exports. It cannot import an old `canister.toml` file.

```sh
cargo build --locked --release
./target/release/canister migrate examples/konlet.yaml example-output
```

The input may be the original YAML value (starting with `spec:`), or the
JSON metadata projection of an existing instance or template. The following
pipeline reads one global template and writes two local files. For a regional
template use `--region=REGION` in place of `--global`.

```bash
set -o pipefail
gcloud compute instance-templates describe "$OLD_TEMPLATE" \
  --project="$PROJECT" --global --format='json(properties.metadata.items)' |
  ./target/release/canister migrate - migrated
```

Alternatively, read the effective instance configuration for one VM.

```bash
gcloud compute instances describe "$VM" --project="$PROJECT" --zone="$ZONE" \
  --format='json(metadata.items)' |
  ./target/release/canister migrate - migrated-vm
```

Review the output locally. A migration carries over the container settings,
including literal environment values. Remove any secrets before deployment.
The converter refuses existing output directories and conflicts with existing
`user-data` or `canister-image` in an export. It doesn't copy unrelated
metadata, disk attachments, firewall policy, identities, instance groups,
or network configuration. Preserve those when copying the template.

For a new deployment, use `canister image` to generate both files, or
`canister render` to print only the shared boot configuration.

```sh
./target/release/canister image docker.io/library/nginx:alpine nginx-output --tcp 80
./target/release/canister render > user-data
```

Use the two output values in the console. With an existing
`gcloud compute instance-templates create` command, replace its container
settings with the following flags and keep the other required options.
This example uses the first migration directory.

```sh
--image-project=cos-cloud --image-family=cos-stable \
--metadata-from-file=user-data=migrated/user-data,canister-image=migrated/canister-image
```

## Behavior and limits

| Setting | Canister behavior |
| --- | --- |
| Image selection | Each COS boot reads only the instance attribute `canister-image` through the link-local metadata API. A missing or invalid value prevents launch. No project-level or baked-in fallback. |
| Pull and restart | Preparation pulls before replacing the previous stopped Canister container. A failed preparation retries after 15 seconds. An application restart reuses the same container ID without pulling. |
| Restart policy | systemd maps Always (default), OnFailure, and Never to always, on-failure, and no. Docker's own automatic restart is off so an old image cannot race preparation during boot. |
| Docker options | Host networking, original command and args, environment, stdin, TTY, explicit privileged mode, and rotating JSON logs (three 500 MB files). Review privileged mode and host mounts before use. |
| Container identity | One container named `canister`. The original name becomes a label. Existing monitoring that selects `klt-*` names needs updating. |
| Host bind | Absolute paths must exist. Canister uses Docker bind mounts and fails on missing sources. Check any external mount ordering. |
| Memory volume | A host tmpfs per named memory volume persists across application restarts. VM reboot clears it. |
| Persistent disk | Attach an already formatted ext4 disk under the expected device name. A positive partition selects that partition. All-read-only mounts use `ro,noload` and require a clean filesystem. Canister never formats or repairs disks. |
| Unsupported input | The converter targets single-container Konlet declarations. Multiple containers, unknown workload fields, other filesystems, and unsupported volume types fail conversion. |

The service uses the COS behavior of running cloud-init on every boot.
Do not assume Debian or Ubuntu repeats this setup. Use a fresh boot disk
during migration. An existing Docker container with its own restart policy
could start independently of Canister. The preparation step removes only a
stopped container with the exact Canister name and ownership label. It does
not prune old images or anonymous volumes. Monitor disk use and put durable
state on a separately managed disk.

## Roll out and recover

1. Rehearse creation, application restart, VM reboot, and a bad pull on a
   disposable service. Check the image ID, logs, health check, and persistent
   data. Never test a second writer against the live data disk.
2. Keep a working **Canister** template pinned to the last good image for
   rollback. Recreation from an old Konlet template may already fail.
3. Copy the template, change `canister-image`, and roll out one canary.
   Templates are immutable. Existing VMs keep their own metadata. For an
   individually managed VM, a change to the instance attribute takes effect
   on the next boot. Restarting only `canister.service` reuses the old image.
4. On failure, halt the rollout and return traffic to the healthy instances.
   Recreate using the tested previous template only when its software is
   compatible with the current data. Fence the old writer before moving a
   writable disk.

## Local verification

```sh
cargo fmt --all --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked --all-targets
typos .
```

The tests compare the shipped cloud-config with the Rust output, run its
preparation script with real Bash and curl against a local metadata server,
and capture Docker and credential-helper arguments using test doubles.
Linux tests use systemd-analyze when available to check units in an isolated
filesystem. These checks do not boot COS or contact a remote project.

The offline converter uses the deprecated `serde_yaml` 0.9 release locked
in Cargo.lock. Use it on your own exports. The ready-to-paste configuration
has no runtime dependency on that crate.

## Publishing

Configure the `canister` crate's GitHub trusted publisher with repository
`iqlusioninc/canister`, workflow `publish.yml`, and environment `publish`.
Push a tag matching `v` followed by the exact version in `Cargo.toml`,
including any prerelease suffix. The [publish workflow][publish] checks
the tag, builds both musl binaries, and tests each package on Debian 13
before requesting a short-lived crates.io token. Pull requests that change
the workflow run only the build and package checks.

Once `cargo publish --locked` succeeds, a separate job creates the GitHub
Release with both binaries, both packages, and `SHA256SUMS`. A tag such as
`v0.2.0-pre` produces a GitHub prerelease and Debian version `0.2.0~pre-1`.
If only the release job fails, re-run the failed job to reuse the tested
artifacts without publishing the crate again.

## References

- [Google's container migration guide](https://docs.cloud.google.com/compute/docs/containers/migrate-containers)
- [COS cloud-init and boot behavior](https://docs.cloud.google.com/container-optimized-os/docs/how-to/create-configure-instance)
- [Registry access on COS](https://docs.cloud.google.com/container-optimized-os/docs/how-to/run-container-instance)
- [COS host firewall](https://docs.cloud.google.com/container-optimized-os/docs/how-to/firewall)
- [Instance templates](https://docs.cloud.google.com/compute/docs/instance-templates/create-instance-templates)
- [Konlet container runtime](https://github.com/GoogleCloudPlatform/konlet/blob/master/gce-containers-startup/runtime/runtime.go)

## License

Copyright © 2018-2026 iqlusion

Licensed under the Apache License, Version 2.0 (the "License");
you may not use this file except in compliance with the License.
You may obtain a copy of the License at:

    https://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software
distributed under the License is distributed on an "AS IS" BASIS,
WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
See the License for the specific language governing permissions and
limitations under the License.

[crate-badge]: https://img.shields.io/crates/v/canister?logo=rust
[crate]: https://crates.io/crates/canister
[docs-badge]: https://img.shields.io/docsrs/canister
[docs]: https://docs.rs/canister/
[ci-badge]: https://github.com/iqlusioninc/canister/actions/workflows/ci.yml/badge.svg?branch=main&event=push
[ci]: https://github.com/iqlusioninc/canister/actions/workflows/ci.yml
[license-badge]: https://img.shields.io/badge/license-Apache--2.0-blue.svg
[license]: https://github.com/iqlusioninc/canister/blob/main/LICENSE
[rustc-badge]: https://img.shields.io/badge/rustc-1.88+-blue.svg
[user-data]: https://github.com/iqlusioninc/canister/blob/main/canister-user-data.yaml
[publish]: https://github.com/iqlusioninc/canister/blob/main/.github/workflows/publish.yml
[releases]: https://github.com/iqlusioninc/canister/releases
