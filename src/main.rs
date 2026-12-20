//! Offline compiler for GCE template metadata. No Google account is needed.

use std::{
    collections::BTreeSet,
    env, fs,
    io::{self, Read, Write},
    path::Path,
};

use anyhow::{Context, Result, bail, ensure};
use canister::{Port, declaration, render};

const HELP: &str = concat!(
    "canister ",
    env!("CARGO_PKG_VERSION"),
    "

  canister render [--tcp PORT] [--udp PORT]
  canister image IMAGE NEW_DIRECTORY [--tcp PORT] [--udp PORT]
  canister migrate FILE NEW_DIRECTORY [--tcp PORT] [--udp PORT]

render prints the reusable COS user-data. The other commands create a new
directory with files named user-data and canister-image. FILE can be an
old declaration, a GCE template or instance metadata export, or - for
stdin. Port flags may be repeated and affect only the
COS IPv4 host firewall. Nothing is sent to Google Cloud."
);

fn main() -> Result<()> {
    let mut args = env::args().skip(1);
    let mut positional = Vec::new();
    let mut ports = BTreeSet::new();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--help" | "-h" => {
                println!("{HELP}");
                return Ok(());
            }
            "--tcp" | "--udp" => {
                let n = args
                    .next()
                    .context("missing port")?
                    .parse::<u16>()
                    .context("invalid port")?;
                ensure!(n != 0, "port must be between 1 and 65535");
                ports.insert(if arg == "--tcp" {
                    Port::Tcp(n)
                } else {
                    Port::Udp(n)
                });
            }
            _ => positional.push(arg),
        }
    }
    let (spec, directory) = match positional.as_slice() {
        [action] if action == "render" => {
            let spec = declaration::from_image("placeholder")?;
            io::stdout().write_all(render(&spec, &ports)?.as_bytes())?;
            return Ok(());
        }
        [action, image, dir] if action == "image" => (declaration::from_image(image)?, dir),
        [action, path, dir] if action == "migrate" => {
            let input: Box<dyn Read> = if path == "-" {
                Box::new(io::stdin().lock())
            } else {
                Box::new(fs::File::open(path).context("opening declaration")?)
            };
            let mut yaml = String::new();
            input.take(4 * 1024 * 1024 + 1).read_to_string(&mut yaml)?;
            (declaration::import(&yaml)?, dir)
        }
        _ => bail!("{HELP}"),
    };
    let yaml = render(&spec, &ports)?;
    if spec.privileged {
        eprintln!("Warning: this declaration requests privileged Docker access to the VM.");
    }
    if !spec.env.is_empty() {
        eprintln!("Review the environment before uploading. Metadata must not contain secrets.");
    }
    let dir = Path::new(directory);
    let mut builder = fs::DirBuilder::new();
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder
        .create(dir)
        .context("creating a new output directory (never overwrite an existing one)")?;
    fs::write(dir.join("user-data"), yaml)?;
    fs::write(dir.join("canister-image"), spec.image)?;
    eprintln!("Created user-data and canister-image in {}", dir.display());
    Ok(())
}
