//! Exercise the rendered boot commands with real Bash and curl. There is no
//! connection to Google, a Docker daemon, or a real registry in this test.

#![cfg(unix)]

use std::{
    fs,
    io::{BufRead, BufReader, Write},
    net::TcpListener,
    os::unix::fs::PermissionsExt,
    path::Path,
    process::{Command, Output},
    thread,
    time::Duration,
};

use canister::{declaration, render};
use serde::Deserialize;
use tempfile::{TempDir, tempdir};

#[derive(Deserialize)]
struct Cloud {
    write_files: Vec<File>,
    runcmd: Vec<Vec<String>>,
}

#[derive(Deserialize)]
struct File {
    path: String,
    content: String,
    permissions: String,
}

impl Cloud {
    fn parse(data: &str) -> Self {
        assert!(data.starts_with("#cloud-config\n"));
        let config: Self = serde_yaml::from_str(data).unwrap();
        assert!(config.write_files.iter().all(|file| file.permissions
            == if file.path.ends_with(".sh") {
                "0600"
            } else {
                "0644"
            }));
        config
    }

    fn file(&self, name: &str) -> &str {
        &self
            .write_files
            .iter()
            .find(|f| f.path.ends_with(name))
            .unwrap()
            .content
    }
}

const GENERIC: &str = include_str!("../canister-user-data.yaml");
const TEST_IMAGE: &str = "us-east1-docker.pkg.dev/example/repository/service:beta";
const IMAGE_ENDPOINT: &str =
    "http://169.254.169.254/computeMetadata/v1/instance/attributes/canister-image";

fn executable(path: &Path, body: &str) {
    fs::write(path, body).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
}

fn stub_commands(dir: &Path) {
    executable(
        &dir.join("docker-credential-gcr"),
        r#"#!/bin/bash
printf '%s\n' "$@" >helper
"#,
    );
    executable(
        &dir.join("docker"),
        r#"#!/bin/bash
set -eu
printf '%s\n' "$1" >>calls
case "$1" in
    pull) printf '%s' "$2" >pulled; exit "$PULL_STATUS" ;;
    container)
        case "$2" in
            ls) printf '%s\n' "$@" >filters; echo "$PREVIOUS" ;;
            rm) printf '%s\n' "$@" >removed ;;
            *) exit 90 ;;
        esac ;;
    create) printf '%s\0' "$@" >argv; echo "$NEW_ID" ;;
    *) exit 91 ;;
esac
"#,
    );
}

struct Run {
    dir: TempDir,
    output: Output,
}

impl Run {
    fn read(&self, file: &str) -> String {
        fs::read_to_string(self.dir.path().join(file)).unwrap()
    }

    fn ok(&self) {
        assert!(
            self.output.status.success(),
            "{}",
            String::from_utf8_lossy(&self.output.stderr)
        );
    }

    fn missing(&self, file: &str) {
        assert!(!self.dir.path().join(file).exists());
    }
}

fn boot(cloud: &Cloud, status: u16, flavor: &str, body: &[u8], old: bool, pull_ok: bool) -> Run {
    let dir = tempdir().unwrap();
    stub_commands(dir.path());
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let address = listener.local_addr().unwrap();
    let path = IMAGE_ENDPOINT
        .strip_prefix("http://169.254.169.254")
        .unwrap();
    let prepare = cloud
        .file("prepare.sh")
        .replace(IMAGE_ENDPOINT, &format!("http://{address}{path}"));
    assert!(!prepare.contains("169.254.169.254"));
    let output = thread::scope(|scope| {
        let serve = scope.spawn(|| {
            let start = std::time::Instant::now();
            let mut conn = loop {
                if let Ok((stream, _)) = listener.accept() {
                    break stream;
                }
                assert!(start.elapsed() < Duration::from_secs(8), "no request");
                thread::sleep(Duration::from_millis(5));
            };
            conn.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
            let headers = BufReader::new(&conn).lines().map(Result::unwrap)
                .take_while(|line| !line.is_empty()).collect::<Vec<_>>();
            assert_eq!(headers[0], format!("GET {path} HTTP/1.1"));
            assert!(headers.iter().any(|h| h == "Metadata-Flavor: Google"));
            write!(conn, "HTTP/1.1 {status} Response\r\nMetadata-Flavor: {flavor}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len()).unwrap();
            conn.write_all(body).unwrap();
        });
        fs::write(dir.path().join("prepare.sh"), prepare).unwrap();
        let result = Command::new("/bin/bash")
            .current_dir(dir.path())
            .env_clear()
            .env("HOME", dir.path())
            .env(
                "PATH",
                format!(
                    "{}:/usr/bin:/bin:/usr/local/bin:/opt/homebrew/bin",
                    dir.path().display()
                ),
            )
            .env("http_proxy", "http://127.0.0.1:1")
            .env("PULL_STATUS", if pull_ok { "0" } else { "1" })
            .env("PREVIOUS", if old { "b".repeat(64) } else { String::new() })
            .env("NEW_ID", "a".repeat(64))
            .arg("prepare.sh")
            .output()
            .unwrap();
        serve.join().unwrap();
        result
    });
    Run { dir, output }
}

#[test]
fn default_is_reusable_and_reads_only_the_custom_key() {
    let spec = declaration::from_image("other:tag").unwrap();
    assert_eq!(GENERIC, render(&spec, &Default::default()).unwrap());
    assert!(!GENERIC.contains("gce-container-declaration"));
    assert!(!GENERIC.contains("other:tag"));
    let config = Cloud::parse(GENERIC);
    let run = boot(&config, 200, "Google", TEST_IMAGE.as_bytes(), false, true);
    run.ok();
    assert_eq!(run.read("pulled"), TEST_IMAGE);
    assert_eq!(
        run.read("helper"),
        "configure-docker\n--registries\nus-east1-docker.pkg.dev\n"
    );
    assert_eq!(run.read("calls"), "pull\ncontainer\ncreate\n");
    assert_eq!(
        run.read("container.env"),
        format!("CANISTER_ID={}\n", "a".repeat(64))
    );
    let args = run.read("argv");
    assert_eq!(args.split_terminator('\0').next_back(), Some(TEST_IMAGE));
    assert!(args.contains("--network=host\0"));
    assert!(args.contains("--restart=no\0"));
    assert!(!args.contains("--privileged"));
    assert!(
        config
            .file("/canister.service")
            .contains("Restart=always\n")
    );
    assert_eq!(config.runcmd.len(), 2);
    assert_eq!(
        config.runcmd[1],
        [
            "systemctl",
            "start",
            "--no-block",
            "canister-prepare.service"
        ]
    );
}

#[test]
fn console_edit_matches_cli_and_image_changes_leave_user_data_intact() {
    let root = tempdir().unwrap();
    let edited = Cloud::parse(&GENERIC.replace("# - [/sbin/iptables", "- [/sbin/iptables"));
    assert_eq!(edited.runcmd.len(), 3);
    let mut configs = vec![];
    for (index, image) in ["docker.io/library/nginx:alpine", TEST_IMAGE]
        .iter()
        .enumerate()
    {
        let dest = root.path().join(index.to_string());
        let out = Command::new(env!("CARGO_BIN_EXE_canister"))
            .args(["image", image])
            .arg(&dest)
            .args(["--tcp", "8080"])
            .output()
            .unwrap();
        assert!(out.status.success());
        let data = fs::read_to_string(dest.join("user-data")).unwrap();
        assert!(!data.contains(*image));
        let config = Cloud::parse(&data);
        assert_eq!(config.runcmd, edited.runcmd);
        assert_eq!(config.file("prepare.sh"), edited.file("prepare.sh"));
        let reference = fs::read(dest.join("canister-image")).unwrap();
        let run = boot(&config, 200, "Google", &reference, index > 0, true);
        run.ok();
        assert_eq!(&run.read("pulled"), image);
        configs.push(data);
    }
    assert_eq!(configs[0], configs[1]);
}

#[test]
fn stopped_container_is_replaced_only_after_pull() {
    let config = Cloud::parse(GENERIC);
    let run = boot(&config, 200, "Google", b"nginx:alpine\n", true, true);
    run.ok();
    assert_eq!(run.read("calls"), "pull\ncontainer\ncontainer\ncreate\n");
    assert!(run.read("filters").contains("label=io.iqlusion.canister=1"));
    assert!(run.read("filters").contains("name=^/canister$"));
    assert_eq!(
        run.read("removed"),
        format!("container\nrm\n{}\n", "b".repeat(64))
    );
    assert_eq!(run.read("pulled"), "nginx:alpine");
    run.missing("helper");
    let failed = boot(
        &config,
        200,
        "Google",
        b"foo.gcr.io.example.org/a:1",
        true,
        false,
    );
    assert!(!failed.output.status.success());
    assert_eq!(failed.read("calls"), "pull\n");
    failed.missing("removed");
    failed.missing("container.env");
    failed.missing("helper");
}

#[test]
fn rejects_bad_metadata_before_docker() {
    let config = Cloud::parse(GENERIC);
    for (status, flavor, value) in [
        (404, "Google", "missing"),
        (500, "Google", "error"),
        (302, "Google", "some-image"),
        (200, "wrong", "image"),
        (200, "Google", ""),
        (200, "Google", "--privileged"),
        (200, "Google", "image\n--privileged"),
        (200, "Google", "image\0injected"),
        (200, "Google", "image;touch SHOULD_NOT_EXIST"),
        (200, "Google", "$(touch SHOULD_NOT_EXIST)"),
        (200, "Google", "gcr.io/example/img@sha256:bad"),
    ] {
        let failed = boot(&config, status, flavor, value.as_bytes(), true, true);
        assert!(!failed.output.status.success(), "accepted {value:?}");
        for name in ["calls", "helper", "container.env", "SHOULD_NOT_EXIST"] {
            failed.missing(name);
        }
    }
}

#[test]
fn declaration_is_literal_data_and_never_overrides_the_template_image() {
    let s = declaration::parse_yaml(
        r#"
spec:
  containers:
  - name: demo
    image: old.invalid/repo:v1
    command: ["/usr/bin/printf", "%s"]
    args: ["one 'two'", "$(touch SHOULD_NOT_EXIST)", "", "--flag", "row\ntwo"]
    env:
    - {name: A, value: "a'b $HOME ;touch SHOULD_NOT_EXIST"}
    tty: true
    stdin: true
    securityContext: {privileged: true}
    volumeMounts:
    - {name: data, mountPath: /archive, readOnly: true}
    - {name: mem, mountPath: /tmp}
  volumes:
  - {name: data, hostPath: {path: "/mnt/disks/owner's files"}}
  - {name: mem, emptyDir: {medium: Memory}}
  restartPolicy: OnFailure
"#,
    )
    .unwrap();
    let data = render(&s, &Default::default()).unwrap();
    assert!(!data.contains("old.invalid"));
    let config = Cloud::parse(&data);
    let reference = format!("gcr.io/project/repository@sha256:{}", "d".repeat(64));
    let run = boot(&config, 200, "Google", reference.as_bytes(), false, true);
    run.ok();
    run.missing("SHOULD_NOT_EXIST");
    let args = run.read("argv");
    let args = args.split_terminator('\0').collect::<Vec<_>>();
    for expected in [
        "--mount=type=bind,src=/mnt/disks/owner's files,dst=/archive,readonly",
        "--mount=type=bind,src=/mnt/disks/canister1,dst=/tmp",
        "--env=A=a'b $HOME ;touch SHOULD_NOT_EXIST",
        "--privileged",
        "--tty",
        "--interactive",
        "--entrypoint=/usr/bin/printf",
    ] {
        assert!(args.contains(&expected), "{args:?}");
    }
    assert_eq!(
        &args[args.len() - 7..],
        [
            reference.as_str(),
            "%s",
            "one 'two'",
            "$(touch SHOULD_NOT_EXIST)",
            "",
            "--flag",
            "row\ntwo"
        ]
    );
    assert!(config.file("canister1.mount").contains("Type=tmpfs"));
    assert!(
        config
            .file("/canister.service")
            .contains("Restart=on-failure\n")
    );
}

#[test]
fn cli_migrates_without_clobbering_existing_files() {
    let root = tempdir().unwrap();
    let dir = root.path().join("service");
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_canister"));
    cmd.args(["migrate", "examples/disk.yaml"])
        .arg(&dir)
        .args(["--tcp", "8080", "--udp", "53"]);
    assert!(cmd.output().unwrap().status.success());
    assert!(!cmd.output().unwrap().status.success());
    let data = fs::read_to_string(dir.join("user-data")).unwrap();
    let config = Cloud::parse(&data);
    assert_eq!(
        fs::read_to_string(dir.join("canister-image")).unwrap(),
        "docker.io/library/busybox:1.37"
    );
    assert!(
        config
            .file("canister0.mount")
            .contains("/dev/disk/by-id/google-records")
    );
    assert!(config.file("canister0.mount").contains("Options=ro,noload"));
    assert!(
        config
            .file("/canister.service")
            .contains("BindsTo=mnt-disks-canister0.mount")
    );
    assert!(config.file("/canister.service").contains("Restart=no\n"));
    assert_eq!(
        config.runcmd[0],
        [
            "/sbin/iptables",
            "-A",
            "INPUT",
            "-p",
            "tcp",
            "--dport",
            "8080",
            "-j",
            "ACCEPT"
        ]
    );
    assert_eq!(config.runcmd[1][4], "udp");
    assert!(!data.contains("mkfs"));
    assert!(
        !Command::new(env!("CARGO_BIN_EXE_canister"))
            .args(["image", "test:tag"])
            .arg(root.path().join("other"))
            .args(["--tcp", "0"])
            .output()
            .unwrap()
            .status
            .success()
    );
}

#[test]
#[cfg(target_os = "linux")]
fn check_systemd_units_with_stub_host() {
    use std::path::PathBuf;

    if Command::new("systemd-analyze")
        .arg("--version")
        .output()
        .is_err()
    {
        eprintln!("systemd-analyze unavailable");
        return;
    }
    let s = declaration::parse_yaml(include_str!("../examples/disk.yaml")).unwrap();
    let data = render(&s, &Default::default()).unwrap();
    let root = tempdir().unwrap();
    let units = root.path().join("etc/systemd/system");
    for path in ["usr/bin", "bin", "etc/systemd/system"] {
        fs::create_dir_all(root.path().join(path)).unwrap();
    }
    for bin in ["usr/bin/docker", "usr/bin/systemctl", "bin/bash"] {
        executable(&root.path().join(bin), "#!/bin/sh\nexit 0\n");
    }
    for target in [
        "sysinit",
        "basic",
        "network-online",
        "shutdown",
        "local-fs",
        "local-fs-pre",
        "umount",
        "swap",
        "slices",
        "paths",
        "timers",
        "sockets",
    ] {
        fs::write(
            units.join(format!("{target}.target")),
            "[Unit]\nDefaultDependencies=no\n",
        )
        .unwrap();
    }
    fs::write(
        units.join("docker.service"),
        "[Service]\nExecStart=/usr/bin/docker\n",
    )
    .unwrap();
    for cloud in [Cloud::parse(GENERIC), Cloud::parse(&data)] {
        let mut paths = Vec::<PathBuf>::new();
        for f in cloud.write_files {
            let path = root.path().join(f.path.trim_start_matches('/'));
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, f.content).unwrap();
            if f.path.ends_with(".service") || f.path.ends_with(".mount") {
                paths.push(PathBuf::from(f.path));
            }
        }
        let out = Command::new("systemd-analyze")
            .arg("verify")
            .arg("--root")
            .arg(root.path())
            .arg("--man=no")
            .args(&paths)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

#[test]
fn template_and_instance_metadata_exports_only_supply_the_workload() {
    let instance = r#"{"metadata":{"items":[
        {"key":"gce-container-declaration","value":"spec:\n  containers:\n    - image: registry.example/org/app:3\n  restartPolicy: Never\n"},
        {"key":"example","value":"must not migrate"}
    ]}}"#;
    let template = format!(r#"{{"properties":{instance}}}"#);
    for export in [instance, template.as_str()] {
        let spec = declaration::import(export).unwrap();
        assert_eq!(spec.image, "registry.example/org/app:3");
        let data = render(&spec, &Default::default()).unwrap();
        assert!(!data.contains("must not migrate"));
        assert!(data.contains("Restart=no\n"));
        for conflict in ["user-data", "canister-image", "gce-container-declaration"] {
            assert!(
                declaration::import(&export.replace("\"example\"", &format!("\"{conflict}\"")))
                    .is_err()
            );
        }
        assert!(
            declaration::import(&export.replace("gce-container-declaration", "other")).is_err()
        );
    }
}

#[test]
fn one_filesystem_per_volume_across_multiple_binds() {
    let spec = declaration::import(
        r#"
spec:
  containers:
  - image: busybox
    volumeMounts:
    - {name: scratch, mountPath: /cache}
    - {name: scratch, mountPath: /mirror, readOnly: true}
    - {name: archive, mountPath: /archive}
    - {name: archive, mountPath: /old, readOnly: true}
  volumes:
  - {name: scratch, emptyDir: {medium: Memory}}
  - {name: archive, gcePersistentDisk: {pdName: archive, partition: 2}}
"#,
    )
    .unwrap();
    let cloud = Cloud::parse(&render(&spec, &Default::default()).unwrap());
    assert_eq!(
        cloud
            .write_files
            .iter()
            .filter(|f| f.path.ends_with(".mount"))
            .count(),
        2
    );
    assert!(
        cloud
            .file("canister2.mount")
            .contains("google-archive-part2\n")
    );
    let script = cloud.file("prepare.sh");
    assert_eq!(script.matches("src=/mnt/disks/canister0,").count(), 2);
    assert_eq!(script.matches("src=/mnt/disks/canister2,").count(), 2);
    assert!(
        cloud
            .file("canister-prepare.service")
            .contains("ExecStartPre=systemctl start mnt-disks-canister2.mount")
    );
}
