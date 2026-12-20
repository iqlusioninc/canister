//! Build a self-contained COS cloud-config for one container per GCE VM.
//!
//! The Rust code runs at template creation time. The VM sees only ordinary
//! cloud-init files and gets the image directly from its own metadata server.
//! Generating a generic template never requires a live project or a registry.

use std::{
    collections::{BTreeMap, BTreeSet},
    fmt::Write as _,
};

use anyhow::{Result, ensure};
use declaration::{Source, Spec};
use serde::Serialize;

pub mod declaration;

const PREPARE: &str = include_str!("../templates/prepare.sh");
const PREPARE_UNIT: &str = include_str!("../templates/canister-prepare.service");
const WORKLOAD_UNIT: &str = include_str!("../templates/canister.service");
const HEADER: &str =
    "#cloud-config\n# Canister. Set the separate instance metadata key canister-image.\n";

/// Open only explicitly requested COS host ports. VPC rules are separate.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Port {
    Tcp(u16),
    Udp(u16),
}

#[derive(Default, Serialize)]
struct CloudConfig {
    write_files: Vec<File>,
    runcmd: Vec<Vec<String>>,
}

#[derive(Serialize)]
struct File {
    path: String,
    permissions: String,
    content: String,
}

impl CloudConfig {
    fn file(&mut self, path: String, content: String) {
        self.write_files.push(File {
            path,
            permissions: "0600".into(),
            content,
        });
    }

    fn unit(&mut self, name: &str, content: String) {
        self.write_files.push(File {
            path: format!("/etc/systemd/system/{name}"),
            permissions: "0644".into(),
            content,
        });
    }

    fn command(&mut self, args: &[&str]) {
        self.runcmd.push(args.iter().map(|s| (*s).into()).collect());
    }
}

/// Produce the exact value to paste into the user-data field. The original
/// image is deliberately excluded, so a tag or digest change is a one-field edit.
pub fn render(spec: &Spec, ports: &BTreeSet<Port>) -> Result<String> {
    let mut config = CloudConfig::default();
    let mut setup = PREPARE_UNIT.to_owned();
    let mut workload = WORKLOAD_UNIT.to_owned();
    writeln!(workload, "Restart={}", spec.restart)?;

    let mut plan = vec![
        "create".to_owned(),
        "--name=canister".into(),
        "--label=io.iqlusion.canister=1".into(),
        format!("--label=io.iqlusion.canister.source={}", spec.name),
        "--network=host".into(),
        "--restart=no".into(),
        "--pull=never".into(),
        "--log-driver=json-file".into(),
        "--log-opt=max-size=500m".into(),
        "--log-opt=max-file=3".into(),
    ];
    for (yes, flag) in [
        (spec.privileged, "--privileged"),
        (spec.stdin, "--interactive"),
        (spec.tty, "--tty"),
    ] {
        if yes {
            plan.push(flag.into());
        }
    }
    for (k, v) in &spec.env {
        plan.push(format!("--env={k}={v}"));
    }

    // Bind a memory-backed directory on the host so restarting just the
    // process leaves its files intact. A fresh boot discards them. A disk
    // can back several binds, but has exactly one filesystem mount.
    let mut filesystems = BTreeMap::<&str, String>::new();
    let mut dependencies = String::new();
    for (i, m) in spec.mounts.iter().enumerate() {
        let bind = match &m.source {
            Source::HostPath(path) => path.clone(),
            _ if filesystems.contains_key(m.name.as_str()) => filesystems[m.name.as_str()].clone(),
            source => {
                let (what, kind, options) = match source {
                    Source::Tmpfs => ("tmpfs".into(), "tmpfs", "mode=1777"),
                    Source::PersistentDisk {
                        name,
                        fs_type,
                        partition,
                        read_only,
                    } => {
                        let suffix = partition.map(|n| format!("-part{n}")).unwrap_or_default();
                        let dev = format!("/dev/disk/by-id/google-{name}{suffix}");
                        (
                            dev,
                            fs_type.as_str(),
                            if *read_only { "ro,noload" } else { "rw" },
                        )
                    }
                    Source::HostPath(_) => unreachable!(),
                };
                let path = format!("/mnt/disks/canister{i}");
                let unit = format!("mnt-disks-canister{i}.mount");
                config.unit(
                    &unit,
                    format!("[Mount]\nWhat={what}\nWhere={path}\nType={kind}\nOptions={options}\n"),
                );
                writeln!(setup, "ExecStartPre=systemctl start {unit}")?;
                writeln!(dependencies, "BindsTo={unit}\nAfter={unit}")?;
                filesystems.insert(&m.name, path.clone());
                path
            }
        };
        // --mount fails when a bind source is missing. Never silently
        // create a directory on the boot disk in place of an absent volume.
        let mode = if m.read_only { ",readonly" } else { "" };
        plan.push(format!(
            "--mount=type=bind,src={bind},dst={}{mode}",
            m.target
        ));
    }
    workload = workload.replacen("[Unit]\n", &format!("[Unit]\n{dependencies}"), 1);

    // Docker's CLI takes one executable in --entrypoint. All remaining
    // command words precede args, with image defaults intact when omitted.
    if let Some(entry) = spec.command.first() {
        plan.push(format!("--entrypoint={entry}"));
    }
    let mut prepare = PREPARE.to_owned();
    prepare.push_str("\n# The only variable argument is the validated image.\nid=$(docker");
    for arg in &plan {
        argument(&mut prepare, arg)?;
    }
    prepare.push_str(" \\\n    \"$image\"");
    for arg in spec.command.iter().skip(1).chain(&spec.args) {
        argument(&mut prepare, arg)?;
    }
    prepare.push_str(
        ")\n[[ \"$id\" =~ ^[a-f0-9]{64}$ ]]\nprintf 'CANISTER_ID=%s\\n' \"$id\" >container.env\n",
    );
    config.file("/etc/canister/prepare.sh".into(), prepare);
    config.unit("canister-prepare.service", setup);
    config.unit("canister.service", workload);

    for port in ports {
        let (proto, n) = match port {
            Port::Tcp(n) => ("tcp", n),
            Port::Udp(n) => ("udp", n),
        };
        ensure!(*n > 0, "invalid port 0");
        config.command(&[
            "/sbin/iptables",
            "-A",
            "INPUT",
            "-p",
            proto,
            "--dport",
            &n.to_string(),
            "-j",
            "ACCEPT",
        ]);
    }
    config.command(&["systemctl", "daemon-reload"]);
    config.command(&[
        "systemctl",
        "start",
        "--no-block",
        "canister-prepare.service",
    ]);
    let mut yaml = serde_yaml::to_string(&config)?;
    if ports.is_empty() {
        // Keep the console-only path usable for a network service. This
        // comment can be enabled without recompiling the template.
        yaml = yaml.replacen(
            "\nruncmd:\n",
            "\nruncmd:\n# Optional COS IPv4 ingress. Adjust the port and uncomment the next line.\n# - [/sbin/iptables, -A, INPUT, -p, tcp, --dport, '8080', -j, ACCEPT]\n",
            1,
        );
    }
    let data = format!("{HEADER}{yaml}");
    ensure!(
        data.len() <= 256 * 1024,
        "generated user-data exceeds the GCE metadata value limit"
    );
    Ok(data)
}

/// A shell single-quoted word is entirely literal. A quote inside it requires
/// ending the word's quoted section, escaping that quote, and reopening it.
fn argument(dst: &mut String, arg: &str) -> Result<()> {
    ensure!(!arg.contains('\0'), "invalid NUL in argument");
    write!(dst, " \\\n    '{}'", arg.replace('\'', "'\\''"))?;
    Ok(())
}
