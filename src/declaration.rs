//! Convert the GCE container startup agent's declaration into one launch plan.
//!
//! The wire format follows [Konlet's types](https://github.com/GoogleCloudPlatform/konlet/blob/master/gce-containers-startup/types/api.go).
//! Keep the two command vectors separate. Docker inherits the image entrypoint
//! when the declaration supplies only arguments.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Result, anyhow, bail, ensure};
use serde::Deserialize;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Spec {
    pub name: String,
    pub image: String,
    pub command: Vec<String>,
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
    pub privileged: bool,
    pub stdin: bool,
    pub tty: bool,
    pub restart: String,
    pub mounts: Vec<Mount>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mount {
    pub name: String,
    pub source: Source,
    pub target: String,
    pub read_only: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Source {
    HostPath(String),
    Tmpfs,
    PersistentDisk {
        name: String,
        fs_type: String,
        partition: Option<u32>,
        read_only: bool,
    },
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Declaration {
    spec: Pod,
    #[serde(rename = "apiVersion")]
    _api_version: Option<String>,
    #[serde(rename = "kind")]
    _kind: Option<String>,
    #[serde(rename = "metadata")]
    _metadata: Option<serde::de::IgnoredAny>,
    #[serde(rename = "annotations")]
    _annotations: Option<serde::de::IgnoredAny>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct Pod {
    containers: Vec<Container>,
    volumes: Option<Vec<Volume>>,
    restart_policy: Option<String>,
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct Container {
    name: Option<String>,
    image: String,
    command: Option<Vec<String>>,
    args: Option<Vec<String>>,
    env: Option<Vec<Env>>,
    volume_mounts: Option<Vec<VolumeMount>>,
    security_context: Option<SecurityContext>,
    #[serde(default, alias = "stdIn")]
    stdin: bool,
    #[serde(default)]
    tty: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Env {
    name: String,
    value: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SecurityContext {
    #[serde(default)]
    privileged: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct VolumeMount {
    name: String,
    mount_path: String,
    #[serde(default)]
    read_only: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct Volume {
    name: String,
    host_path: Option<HostPath>,
    empty_dir: Option<EmptyDir>,
    gce_persistent_disk: Option<Disk>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct HostPath {
    path: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EmptyDir {
    medium: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct Disk {
    pd_name: String,
    fs_type: Option<String>,
    partition: Option<u32>,
    #[serde(default)]
    read_only: bool,
}

/// Apply identical defaults to a plain image reference and to a minimal YAML spec.
pub fn from_image(image: &str) -> Result<Spec> {
    Container {
        image: image.trim().to_owned(),
        ..Container::default()
    }
    .into_spec(None, vec![])
}

/// Accept a raw declaration or the metadata projection of a gcloud JSON
/// export. Other instance fields are intentionally outside this conversion.
pub fn import(input: &str) -> Result<Spec> {
    #[derive(Deserialize)]
    struct Template {
        properties: Properties,
    }
    #[derive(Deserialize)]
    struct Properties {
        metadata: Metadata,
    }
    #[derive(Deserialize)]
    struct Metadata {
        items: Vec<Item>,
    }
    #[derive(Deserialize)]
    struct Item {
        key: String,
        value: String,
    }

    ensure!(input.len() <= 4 * 1024 * 1024, "export exceeds 4 MiB");
    let metadata = if let Ok(template) = serde_yaml::from_str::<Template>(input) {
        template.properties.metadata
    } else if let Ok(instance) = serde_yaml::from_str::<Properties>(input) {
        instance.metadata
    } else {
        return parse_yaml(input);
    };
    let mut declaration = None;
    for item in metadata.items {
        match item.key.as_str() {
            "gce-container-declaration" => {
                ensure!(declaration.is_none(), "duplicate container declaration");
                declaration = Some(item.value);
            }
            "user-data" | "canister-image" => bail!(
                "existing user-data or canister-image needs manual review. Extract the declaration separately and merge the configurations"
            ),
            _ => (),
        }
    }
    parse_yaml(&declaration.ok_or_else(|| anyhow!("no container declaration in metadata"))?)
}

pub fn parse_yaml(input: &str) -> Result<Spec> {
    ensure!(input.len() <= 256 * 1024, "declaration exceeds 256 KiB");
    // A serde error can quote the input, including environment values. Only
    // propagate its source location to the operator's terminal.
    let Declaration { spec, .. } = serde_yaml::from_str(input).map_err(|e| match e.location() {
        Some(pos) => anyhow!(
            "invalid container declaration at line {}, column {}",
            pos.line(),
            pos.column()
        ),
        None => anyhow!("invalid container declaration"),
    })?;
    let [container]: [Container; 1] = spec
        .containers
        .try_into()
        .map_err(|_| anyhow!("expected exactly one entry in spec.containers"))?;
    container.into_spec(spec.restart_policy, spec.volumes.unwrap_or_default())
}

impl Container {
    fn into_spec(self, restart: Option<String>, volumes: Vec<Volume>) -> Result<Spec> {
        let name = self.name.unwrap_or_else(|| "canister".into());
        ensure!(valid_name(&name), "invalid container name");
        check_image(&self.image)?;

        let command = self.command.unwrap_or_default();
        let args = self.args.unwrap_or_default();
        ensure!(
            command.first().is_none_or(|arg| !arg.is_empty()),
            "empty entrypoint"
        );
        ensure!(
            !command.iter().chain(&args).any(|arg| arg.contains('\0')),
            "NUL in command or arguments"
        );

        let mut keys = BTreeSet::new();
        let mut env = vec![];
        for entry in self.env.unwrap_or_default() {
            ensure!(
                !entry.name.is_empty()
                    && !entry.name.contains('=')
                    && !entry.name.contains(char::is_control),
                "invalid environment variable name"
            );
            ensure!(
                keys.insert(entry.name.clone()),
                "duplicate environment variable"
            );
            let value = entry.value.unwrap_or_default();
            ensure!(!value.contains('\0'), "NUL in environment value");
            env.push((entry.name, value));
        }

        // Konlet defaults to Always. Docker alone would default to no restart.
        let restart = match restart.as_deref() {
            None | Some("Always") => "always",
            Some("OnFailure") => "on-failure",
            Some("Never") => "no",
            _ => bail!("restartPolicy must be Always, OnFailure, or Never"),
        };

        Ok(Spec {
            name,
            image: self.image,
            command,
            args,
            env,
            privileged: self.security_context.is_some_and(|c| c.privileged),
            stdin: self.stdin,
            tty: self.tty,
            restart: restart.into(),
            mounts: resolve_mounts(volumes, self.volume_mounts.unwrap_or_default())?,
        })
    }
}

fn valid_name(name: &str) -> bool {
    name.as_bytes()
        .first()
        .is_some_and(u8::is_ascii_alphanumeric)
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
}

fn check_image(image: &str) -> Result<()> {
    ensure!(image.len() < 4096, "image reference too long");
    // Constrain the operand passed to Docker, especially the leading byte.
    // Leave the final repository/registry grammar to Docker during pull.
    let (reference, digest) = image
        .split_once('@')
        .map_or((image, None), |(r, d)| (r, Some(d)));
    if let Some(digest) = digest {
        ensure!(
            digest.strip_prefix("sha256:").is_some_and(|hash| {
                hash.len() == 64 && hash.bytes().all(|b| matches!(b,b'0'..=b'9' | b'a'..=b'f'))
            }),
            "expected a sha256 image digest"
        );
    }
    ensure!(
        reference
            .as_bytes()
            .first()
            .is_some_and(|b| b.is_ascii_alphanumeric() || *b == b'[')
            && reference
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"/._-:[]".contains(&b))
            && !reference.contains("//")
            && !reference.ends_with(['/', ':']),
        "invalid Docker image reference"
    );
    Ok(())
}

fn mount_path(path: &str) -> Result<String> {
    // Docker's CLI parses CSV for --mount and colons for --volume/--tmpfs.
    // A metadata path must remain one field. Reject ambiguous destinations
    // before comparing mount points, including aliases through '.' or '..'.
    ensure!(
        path.starts_with('/')
            && !path.contains([',', '"', ':'])
            && !path.contains(char::is_control),
        "expected an absolute mount path without Docker delimiters or control characters"
    );
    let path = path.trim_end_matches('/');
    ensure!(
        !path.is_empty()
            && !path.contains("//")
            && !path.split('/').any(|p| matches!(p, "." | "..")),
        "root and ambiguous mount paths are unsupported"
    );
    Ok(path.to_owned())
}

fn resolve_mounts(volumes: Vec<Volume>, mounts: Vec<VolumeMount>) -> Result<Vec<Mount>> {
    let mut sources = BTreeMap::new();
    let mut disks = BTreeSet::new();
    for volume in volumes {
        ensure!(valid_name(&volume.name), "invalid volume name");
        let source = match (
            volume.host_path,
            volume.empty_dir,
            volume.gce_persistent_disk,
        ) {
            (Some(host), None, None) => Source::HostPath(mount_path(&host.path)?),
            (None, Some(tmp), None) => {
                ensure!(
                    tmp.medium == "Memory",
                    "only emptyDir.medium: Memory is supported"
                );
                Source::Tmpfs
            }
            (None, None, Some(disk)) => {
                ensure!(
                    valid_name(&disk.pd_name),
                    "invalid persistent disk device name"
                );
                ensure!(
                    matches!(disk.fs_type.as_deref(), None | Some("" | "ext4")),
                    "expected an ext4 persistent disk"
                );
                let partition = disk.partition.filter(|p| *p != 0);
                ensure!(
                    disks.insert((disk.pd_name.clone(), partition)),
                    "duplicate persistent disk source"
                );
                Source::PersistentDisk {
                    name: disk.pd_name,
                    partition,
                    fs_type: "ext4".into(),
                    read_only: disk.read_only,
                }
            }
            _ => bail!("each volume needs exactly one hostPath, emptyDir, or gcePersistentDisk"),
        };
        ensure!(
            sources.insert(volume.name, source).is_none(),
            "duplicate volume name"
        );
    }

    // For one disk bound multiple times, the host only needs write access
    // when at least one of the container's mounts needs it.
    let mut writable = BTreeSet::new();
    let mut used = BTreeSet::new();
    let mut targets = BTreeSet::new();
    let mut resolved = vec![];
    for m in &mounts {
        ensure!(
            sources.contains_key(&m.name),
            "mount references an undefined volume"
        );
        used.insert(&m.name);
        if !m.read_only {
            writable.insert(&m.name);
        }
    }
    ensure!(used.len() == sources.len(), "unused volume definition");
    for m in &mounts {
        let target = mount_path(&m.mount_path)?;
        ensure!(
            targets.insert(target.clone()),
            "duplicate mount destination"
        );
        let mut source = sources[&m.name].clone();
        if let Source::PersistentDisk { read_only, .. } = &mut source {
            ensure!(
                !*read_only || m.read_only,
                "writable mount of a read-only persistent disk"
            );
            *read_only = !writable.contains(&m.name);
        }
        resolved.push(Mount {
            name: m.name.clone(),
            source,
            target,
            read_only: m.read_only,
        });
    }
    Ok(resolved)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn image_and_minimal_templates_share_defaults() {
        let image = from_image("registry.example:5000/team/web:v7\n").unwrap();
        let template = parse_yaml(
            "spec: {containers: [{image: 'registry.example:5000/team/web:v7'}], volumes: null}",
        )
        .unwrap();
        assert_eq!(image, template);
        assert_eq!(image.restart, "always");
        assert!(!image.privileged && !image.tty && !image.stdin);
        assert!(image.command.is_empty() && image.args.is_empty() && image.env.is_empty());
    }

    #[test]
    fn gcloud_declaration_preserves_argv_and_environment() {
        let spec = parse_yaml(
            r#"
apiVersion: v1
kind: Pod
metadata:
  annotations: {owner: example}
spec:
  containers:
  - image: us-central1-docker.pkg.dev/demo/repo/service:rc1
    name: service
    command: [/bin/echo, 'a quoted argument']
    args: ['hello, world', '$(literal)', '']
    stdin: true
    tty: true
    securityContext: {privileged: true}
    env:
    - {name: COUNT, value: '001'}
    - {name: EMPTY, value: ''}
    - {name: SEP, value: 'a=b'}
  restartPolicy: OnFailure
# This container declaration format is not public API.
"#,
        )
        .unwrap();
        assert_eq!(spec.name, "service");
        assert_eq!(spec.command, ["/bin/echo", "a quoted argument"]);
        assert_eq!(spec.args, ["hello, world", "$(literal)", ""]);
        assert!(spec.privileged && spec.tty && spec.stdin);
        assert_eq!(spec.restart, "on-failure");
        assert_eq!(
            spec.env,
            [
                ("COUNT".into(), "001".into()),
                ("EMPTY".into(), "".into()),
                ("SEP".into(), "a=b".into())
            ]
        );
    }

    #[test]
    fn named_volumes_preserve_mode_and_device() {
        let spec = parse_yaml(
            r#"
spec:
  restartPolicy: Never
  containers:
    - image: busybox
      volumeMounts:
        - {name: cfg, mountPath: /etc/demo, readOnly: true}
        - {name: ram, mountPath: /scratch}
        - {name: data, mountPath: /data, readOnly: true}
        - {name: data, mountPath: /output}
        - {name: archive, mountPath: /old, readOnly: true}
  volumes:
    - {name: data, gcePersistentDisk: {pdName: db, partition: 3}}
    - {name: archive, gcePersistentDisk: {pdName: archive, partition: 0}}
    - {name: cfg, hostPath: {path: /mnt/config}}
    - {name: ram, emptyDir: {medium: Memory}}
"#,
        )
        .unwrap();
        assert_eq!(spec.restart, "no");
        assert_eq!(
            spec.mounts[0].source,
            Source::HostPath("/mnt/config".into())
        );
        assert_eq!(spec.mounts[1].source, Source::Tmpfs);
        assert!(spec.mounts[2].read_only && !spec.mounts[3].read_only);
        assert_eq!(
            spec.mounts[2].source,
            Source::PersistentDisk {
                name: "db".into(),
                fs_type: "ext4".into(),
                partition: Some(3),
                read_only: false
            }
        );
        assert!(matches!(
            spec.mounts[4].source,
            Source::PersistentDisk {
                partition: None,
                read_only: true,
                ..
            }
        ));
    }

    #[test]
    fn malformed_metadata_rejected_without_logging_payloads() {
        for bad in [
            "spec: {containers: []}",
            "spec: {containers: [{image: a}, {image: b}]}",
            "spec: {containers: [{image: a}], restartPolicy: keep-going}",
            "spec: {containers: [{image: a, env: [{name: A}, {name: A}]}]}",
            "spec: {containers: [{image: a, env: [{name: 'a=b'}]}]}",
            "spec: {containers: [{image: a, args: SECRET}]}",
            "spec: {containers: [{image: a, securityContext: {privileged: SECRET}}]}",
            "spec: {containers: [{image: a, ports: [8080]}]}",
            "spec: {containers: [{image: a, image: b}]}",
            "spec: {containers: [{image: a}]}\n---\nspec: {containers: [{image: b}]}",
        ] {
            let error = parse_yaml(bad).unwrap_err();
            assert!(!format!("{error:#}").contains("SECRET"));
        }
    }

    #[test]
    fn check_mount_references_and_types() {
        let build = |volume: &str, target: &str| {
            format!(
                "spec:\n  containers:\n  - image: busybox\n    volumeMounts:\n    - name: v\n      mountPath: '{target}'\n  volumes:\n  - {volume}\n"
            )
        };
        for volume in [
            "{name: other, hostPath: {path: /tmp}}",
            "{name: v, hostPath: {path: relative}}",
            "{name: v, hostPath: {path: /ok}, emptyDir: {medium: Memory}}",
            "{name: v, emptyDir: {medium: Disk}}",
            "{name: v, gcePersistentDisk: {pdName: ../etc}}",
            "{name: v, gcePersistentDisk: {pdName: db, fsType: xfs}}",
            "{name: v, gcePersistentDisk: {pdName: db, readOnly: true}}",
        ] {
            assert!(parse_yaml(&build(volume, "/data")).is_err());
        }
        for target in ["/", "relative", "/tmp,src=/", "/tmp:ro", "/a/../b"] {
            assert!(parse_yaml(&build("{name: v, hostPath: {path: /tmp}}", target)).is_err());
        }
    }

    #[test]
    fn image_is_a_single_docker_operand() {
        for image in [
            "",
            "--help",
            "https://example",
            "a b",
            "a@sha256:abc",
            "a\0b",
            "a\nb",
        ] {
            assert!(from_image(image).is_err());
        }
        let digest = format!("gcr.io/example/api@sha256:{}", "a1".repeat(32));
        assert_eq!(from_image(&digest).unwrap().image, digest);
    }
}
