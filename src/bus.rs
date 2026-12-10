//! Files for a sandbox's private session bus.
//!
//! The supervisor writes them into the sandbox runtime directory through a
//! descriptor for the sandbox root, never following a symlink inside it,
//! then starts `dbus-daemon` inside the sandbox.

use std::fs;
use std::os::fd::{AsFd, BorrowedFd};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

use crate::desktop::{group_name, unescape};
use crate::portal::activation_allowed;
use crate::sys::mount::{PointKind, make_point, symlink_at, write_at};

const TEMPLATE: &str = include_str!("assets/session-bus.conf");

/// Paths of the bus as seen inside the sandbox.
#[derive(Debug, Clone)]
pub struct BusPaths {
    pub config: PathBuf,
    pub socket: PathBuf,
}

impl BusPaths {
    pub fn new(runtime_dir: &Path) -> Self {
        Self {
            config: runtime_dir.join("psbox/dbus/session.conf"),
            socket: runtime_dir.join("bus"),
        }
    }

    /// The D-Bus address clients in the sandbox use.
    pub fn address(&self) -> String {
        format!("unix:path={}", self.socket.display())
    }
}

/// A sandbox path relative to the sandbox root.
pub fn in_root(sandbox_path: &Path) -> &Path {
    sandbox_path.strip_prefix("/").unwrap_or(sandbox_path)
}

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

/// Reads the first `Name` and `Exec` in the first service group.
/// The daemon validates the rest of the file.
fn service_name(text: &str) -> Option<String> {
    if text.contains('\0') {
        return None;
    }
    let mut lines = text.split(['\r', '\n']);
    lines.find(|line| group_name(line) == Some("D-BUS Service"))?;
    let pairs = lines
        .take_while(|line| group_name(line).is_none())
        .filter_map(|line| line.split_once('='));
    let value = |key| {
        let (_, raw) = pairs.clone().find(|(k, _)| k.trim_end_matches(' ') == key)?;
        unescape(raw.trim_start_matches(' ')).ok()
    };
    value("Exec")?;
    value("Name")
}

fn service_allowed(text: &str, talk: &[String]) -> bool {
    service_name(text).is_some_and(|name| activation_allowed(&name) && !talk.contains(&name))
}

/// Writes the configuration and filtered service directories, through
/// `root`, a descriptor for the sandbox root. Names in `talk` belong to the
/// host (through the gateway) and are never activated inside.
pub fn prepare(root: BorrowedFd<'_>, paths: &BusPaths, home: &Path, talk: &[String]) -> Result<()> {
    prepare_from_host(root, paths, home, talk, Path::new("/"))
}

fn prepare_from_host(root: BorrowedFd<'_>, paths: &BusPaths, home: &Path, talk: &[String], host: &Path) -> Result<()> {
    let config_dir = paths.config.parent().expect("config has a parent");
    let services = config_dir.join("services");
    for (name, source) in [
        ("local", "usr/local/share/dbus-1/services"),
        ("system", "usr/share/dbus-1/services"),
    ] {
        let destination = services.join(name);
        let dir = make_point(root, in_root(&destination), PointKind::Dir)
            .with_context(|| format!("create {}", destination.display()))?;
        let Ok(entries) = fs::read_dir(host.join(source)) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("service") {
                continue;
            }
            let Ok(text) = fs::read_to_string(&path) else { continue };
            if service_allowed(&text, talk) {
                symlink_at(&path, dir.as_fd(), &entry.file_name())
                    .with_context(|| format!("link {}", destination.join(entry.file_name()).display()))?;
            }
        }
    }
    let config = TEMPLATE
        .replace("@SOCKET@", &xml_escape(&paths.socket.to_string_lossy()))
        .replace("@SERVICES@", &xml_escape(&services.to_string_lossy()))
        .replace(
            "@HOME_SERVICES@",
            &xml_escape(&home.join(".local/share/dbus-1/services").to_string_lossy()),
        );
    let dir = make_point(root, in_root(config_dir), PointKind::Dir).context("create the bus config directory")?;
    let name = paths
        .config
        .file_name()
        .and_then(|n| n.to_str())
        .expect("config has a file name");
    write_at(dir.as_fd(), name, config.as_bytes()).context("write bus config")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::io::{BufRead, BufReader};
    use std::os::unix::fs::symlink;
    use std::process::{Command, Stdio};

    use anyhow::ensure;

    use super::*;
    use crate::sys::mount::open_dir;

    const LOCAL: &str = "org.example.Local";
    const SYSTEM: &str = "org.example.System";
    const OVERRIDE: &str = "org.example.Override";
    const HOME: &str = "org.example.Home";
    const TALK: &str = "org.example.Host";

    struct TestBus {
        dir: PathBuf,
        paths: BusPaths,
    }

    impl TestBus {
        fn new(tag: &str, sender: &Path) -> Result<Self> {
            let dir = Path::new("/tmp").join(format!("psbox-bus-{tag}-{}", std::process::id()));
            fs::create_dir(&dir)?;
            let bus = Self {
                paths: BusPaths::new(&dir.join("run")),
                dir,
            };
            let host = bus.dir.join("host");
            let home = bus.dir.join("home");
            let local = host.join("usr/local/share/dbus-1/services");
            let system = host.join("usr/share/dbus-1/services");
            let home_services = home.join(".local/share/dbus-1/services");
            for dir in [&local, &system, &home_services] {
                fs::create_dir_all(dir)?;
            }

            let service = |dir: &Path, file: &str, name: &str, activates| {
                let exec = if activates {
                    format!(
                        "\"{}\" --session --sender={name} --type=method_call \
                         --dest=org.freedesktop.DBus /org/freedesktop/DBus org.freedesktop.DBus.GetId",
                        sender.display()
                    )
                } else {
                    "/bin/false".into()
                };
                fs::write(dir.join(file), format!("[D-BUS Service]\nName={name}\nExec={exec}\n"))
            };

            service(&local, "same.service", LOCAL, true)?;
            service(&system, "same.service", SYSTEM, true)?;
            service(&local, "local-override.service", OVERRIDE, true)?;
            service(&system, "system-override.service", OVERRIDE, false)?;
            service(&home_services, "system.service", SYSTEM, false)?;
            service(&home_services, "home.service", HOME, true)?;
            for dir in [&local, &system] {
                service(dir, "portal.service", "org.freedesktop.portal.Desktop", false)?;
                service(dir, "talk.service", TALK, false)?;
            }

            let root = open_dir(Path::new("/"))?;
            prepare_from_host(root.as_fd(), &bus.paths, &home, &[TALK.into()], &host)?;
            Ok(bus)
        }
    }

    impl Drop for TestBus {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.dir);
        }
    }

    #[test]
    fn parses_service_names() {
        let text = "[Other]\r\nName=org.example.Other\r\n[D-BUS Service]\r\n\x0c\r\n\
                    Name[de]\r\nName  =  org.example.First\r\nName=org.example.Second\r\nExec=/bin/false\r\n\
                    [D-BUS Service]\r\nName=org.example.Third\r\nExec=/bin/false\r\n";
        assert_eq!(service_name(text).as_deref(), Some("org.example.First"));
        let mixed = "[Other]\nName=org.example.Other\r[D-BUS Service]\rName=org.example.Mixed\nExec=/bin/false";
        assert_eq!(service_name(mixed).as_deref(), Some("org.example.Mixed"));
        assert_eq!(
            service_name("[D-BUS Service]\nName=\torg.example.App\\s \nExec=/bin/false\n").as_deref(),
            Some("\torg.example.App  ")
        );
    }

    #[test]
    fn skips_service_files_without_usable_required_fields() {
        for text in [
            "[Other]\nName=org.example.App\nExec=/bin/false\n",
            "[D-BUS Service] \nName=org.example.App\nExec=/bin/false\n",
            "[D-BUS Service]\n\"Name\"=org.example.App\nExec=/bin/false\n",
            "[D-BUS Service]\nName=org.example.App\n",
            "[D-BUS Service]\nName=org.example.App\\q\nExec=/bin/false\n",
            "[D-BUS Service]\nName=org.example.App\nExec=\\q\n",
            "[D-BUS Service]\nExec=/bin/false\n[D-BUS Service]\nName=org.example.App\nExec=/bin/false\n",
        ] {
            assert_eq!(service_name(text), None, "{text:?}");
        }
    }

    #[test]
    fn filters_by_the_name_the_daemon_uses() {
        let service = "[D-BUS Service]\nName=org.example.App\nExec=/bin/false\n";
        assert!(service_allowed(service, &[]));
        assert!(!service_allowed(service, &["org.example.App".into()]));
        let portal = "Name=org.freedesktop.portal.Desktop\n";
        assert!(!service_allowed(
            &service.replace("Name=", &format!("{portal}Name=")),
            &[]
        ));
        assert!(service_allowed(&format!("{service}{portal}"), &[]));
    }

    #[test]
    fn prepares_filtered_services_and_config() -> Result<()> {
        let bus = TestBus::new("prepare", Path::new("/bin/true"))?;
        let config = fs::read_to_string(&bus.paths.config)?;
        assert!(config.contains(&format!("<listen>{}</listen>", bus.paths.address())));
        assert!(!config.contains("standard_session_servicedirs"));
        let services = bus.dir.join("run/psbox/dbus/services");
        assert_eq!(
            config
                .lines()
                .map(str::trim)
                .filter(|line| line.starts_with("<servicedir>"))
                .collect::<Vec<_>>(),
            [
                format!("<servicedir>{}/local</servicedir>", services.display()),
                format!("<servicedir>{}/system</servicedir>", services.display()),
                format!(
                    "<servicedir>{}/home/.local/share/dbus-1/services</servicedir>",
                    bus.dir.display()
                ),
            ]
        );
        for (name, source) in [("local", "usr/local/share"), ("system", "usr/share")] {
            let dir = services.join(name);
            let original = bus.dir.join("host").join(source).join("dbus-1/services");
            assert_eq!(fs::read_dir(&dir)?.count(), 2);
            for file in ["same.service".into(), format!("{name}-override.service")] {
                assert_eq!(fs::read_link(dir.join(&file))?, original.join(&file));
            }
        }

        let planted = bus.dir.join("planted");
        fs::create_dir_all(planted.join("run/psbox/dbus/services"))?;
        symlink(&bus.dir, planted.join("run/psbox/dbus/services/local"))?;
        let root = open_dir(&planted)?;
        let paths = BusPaths::new(Path::new("/run"));
        assert!(prepare(root.as_fd(), &paths, Path::new("/home/test"), &[]).is_err());
        Ok(())
    }

    #[test]
    #[ignore = "requires dbus-daemon and dbus-send"]
    fn activates_services_in_directory_order() -> Result<()> {
        let sender = crate::plan::find_in_path("dbus-send")
            .context("find dbus-send")?
            .canonicalize()?;
        let bus = TestBus::new("activate", &sender)?;
        let mut daemon = Command::new("dbus-daemon")
            .args(["--nofork", "--print-address=1", "--config-file"])
            .arg(&bus.paths.config)
            .stdout(Stdio::piped())
            .spawn()
            .context("start a disposable session bus")?;
        let mut ready = BufReader::new(daemon.stdout.take().expect("stdout is piped"));
        let result = (|| {
            let mut address = String::new();
            ready.read_line(&mut address)?;
            ensure!(address.starts_with(&bus.paths.address()), "session bus did not start");
            for name in [LOCAL, SYSTEM, OVERRIDE, HOME] {
                let reply = Command::new(&sender)
                    .arg(format!("--bus={}", address.trim_end()))
                    .args([
                        "--print-reply",
                        "--reply-timeout=5000",
                        "--dest=org.freedesktop.DBus",
                        "/org/freedesktop/DBus",
                        "org.freedesktop.DBus.StartServiceByName",
                        &format!("string:{name}"),
                        "uint32:0",
                    ])
                    .output()?;
                ensure!(
                    reply.status.success() && String::from_utf8_lossy(&reply.stdout).trim_end().ends_with("uint32 1"),
                    "activate {name}: {}",
                    String::from_utf8_lossy(&reply.stderr)
                );
            }
            Ok(())
        })();
        let _ = daemon.kill();
        daemon.wait()?;
        result
    }
}
