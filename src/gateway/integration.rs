//! Runs the gateway between two disposable session buses.
//!
//! Run `cargo test gateway::integration::two_private_buses -- --ignored --exact`.

use std::io::{self, BufRead, BufReader, Write};
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;

use anyhow::{Context, Result, ensure};

use super::{Gateway, Host};
use crate::portal::Policy;

struct TestHost(PathBuf);

impl Host for TestHost {
    fn identity(&self, _: OwnedFd) -> Option<String> {
        Some("org.example.GatewayTest".into())
    }

    fn policy(&self) -> Policy {
        Policy::default()
    }

    fn connect_host(&self) -> io::Result<OwnedFd> {
        Ok(UnixStream::connect(&self.0)?.into())
    }

    fn expose(&self, path: &Path, create: bool) -> Result<PathBuf> {
        ensure!(
            path == Path::new("/host/selected file") && !create,
            "unexpected file exposure"
        );
        Ok("/sandbox/selected file".into())
    }

    fn log(&self, message: &str) {
        eprintln!("{message}");
    }
}

#[test]
#[ignore = "requires dbus-daemon with ProcessFD, python3, dbus-python, and PyGObject"]
fn two_private_buses() -> Result<()> {
    let mut peers = Command::new("python3")
        .arg(concat!(env!("CARGO_MANIFEST_DIR"), "/src/gateway/peer.py"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .context("start the D-Bus peers")?;
    let result = start_gateway(&mut peers);
    let status = peers.wait()?;
    result?;
    ensure!(status.success(), "D-Bus peers exited with {status}");
    Ok(())
}

fn start_gateway(peers: &mut Child) -> Result<()> {
    let mut ready = String::new();
    BufReader::new(peers.stdout.take().expect("stdout is piped")).read_line(&mut ready)?;
    ensure!(!ready.is_empty(), "peers exited before starting the buses");
    let dir = Path::new(ready.trim_end());
    Gateway::start(
        &dir.join("private"),
        &["org.example.GatewayTalk".into()],
        Arc::new(TestHost(dir.join("host"))),
    )?;
    writeln!(peers.stdin.as_mut().expect("stdin is piped"), "ready")?;
    Ok(())
}
