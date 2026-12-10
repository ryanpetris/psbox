//! Client/supervisor messages: one JSON object per `SOCK_SEQPACKET` packet.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::io;
use std::os::fd::{BorrowedFd, OwnedFd};
use std::path::PathBuf;

use serde::{Deserialize, Serialize, de::DeserializeOwned};

use crate::spec::{MountMode, Network};
use crate::sys::fd::Seqpacket;

/// An app to start (the default app when `None`). With `exec`, `args` is
/// the whole command line; the app only supplies its environment and portal
/// identity.
#[derive(Debug, Serialize, Deserialize)]
pub struct Spawn {
    pub app: Option<String>,
    pub args: Vec<String>,
    pub env: BTreeMap<String, String>,
    /// The client's working directory, used when the sandbox has it.
    pub cwd: PathBuf,
    pub exec: bool,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "kebab-case")]
pub enum Request {
    /// Start a command. Carries stdin, stdout, and stderr as descriptors.
    Spawn(Spawn),
    /// Deliver a signal to the process started on this connection.
    Signal {
        signal: i32,
    },
    /// Attach a host path into the running sandbox.
    Mount {
        host: String,
        at: String,
        mode: MountMode,
    },
    /// Detach a mount added with `Mount`.
    Umount {
        at: OsString,
    },
    /// Replace the overlays whose source overlaps these host paths with
    /// fresh ones, after a task could write to them: an overlay does not
    /// reliably show changes made to its lower directory while it is
    /// mounted.
    Refresh {
        hosts: Vec<String>,
    },
    Status,
    Stop,
}

/// An app id a launch could not use as its portal identity, and why.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Unidentified {
    pub id: String,
    pub reason: NoIdentity,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum NoIdentity {
    /// The host portal has no application entry with the id.
    Unknown,
    /// Another sandbox's installed entry has the id.
    Claimed { by: String },
    /// No portal runs on the host bus.
    NoPortal,
}

impl NoIdentity {
    /// Why `id` is not a portal identity, as a sentence fragment.
    pub fn describe(&self, id: &str) -> String {
        match self {
            NoIdentity::Unknown => format!("the host portal doesn't accept {id}, since it has no {id}.desktop"),
            NoIdentity::Claimed { by } => format!("{id}.desktop belongs to the sandbox {by}"),
            NoIdentity::NoPortal => "no portal runs on the host bus".into(),
        }
    }
}

/// Why apps in a sandbox with device classes backed by `/dev` nodes may not
/// be told when the supervisor publishes or removes a device. libudev
/// learns about devices from netlink messages the supervisor sends in the
/// sandbox's own network namespace.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Hotplug {
    /// The sandbox shares the host network, where the supervisor sends
    /// nothing.
    HostNetwork,
    /// The supervisor has no sender in the sandbox's network.
    NoSender,
    /// `/run/udev/control` is not visible in the sandbox, and libudev
    /// monitors need it to subscribe.
    NoControl,
    /// The detected host systemd version predates libudev's support for
    /// notifications from the same user.
    OldSystemd { major: u32 },
}

impl Hotplug {
    /// What keeps device notifications from apps: `nodes` says whether a
    /// device class backed by `/dev` nodes is on, `sender` and `control`
    /// what the sandbox init reported, and `systemd` gives the host's
    /// systemd major version, asked for only when it matters.
    pub fn gaps(
        nodes: bool,
        network: Network,
        sender: bool,
        control: bool,
        systemd: impl FnOnce() -> Option<u32>,
    ) -> Vec<Hotplug> {
        if !nodes {
            return Vec::new();
        }
        if network == Network::Host {
            return vec![Hotplug::HostNetwork];
        }
        if !sender {
            return vec![Hotplug::NoSender];
        }
        let mut gaps = Vec::new();
        if !control {
            gaps.push(Hotplug::NoControl);
        }
        if let Some(major) = systemd().filter(|&major| major < 252) {
            gaps.push(Hotplug::OldSystemd { major });
        }
        gaps
    }

    /// Why apps may miss device changes, as a sentence fragment.
    pub fn describe(self) -> String {
        match self {
            Hotplug::HostNetwork => "it shares the host network".into(),
            Hotplug::NoSender => "its device event sender couldn't be set up".into(),
            Hotplug::NoControl => "/run/udev/control isn't visible in the sandbox".into(),
            Hotplug::OldSystemd { major } => format!("the host's systemd {major} is older than 252"),
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "kebab-case")]
pub enum Response {
    /// `restart_pending` lists what waits for a restart (config changes that
    /// cannot apply live, and mounts that could not be changed);
    /// `network_fallback` is set when the sandbox uses the host network
    /// only because pasta is not installed; `unidentified` is set when a
    /// launch with an app id runs without a portal identity; `hotplug`
    /// says why apps may miss device changes.
    Spawned {
        pid: i32,
        restart_pending: Vec<String>,
        network_fallback: bool,
        unidentified: Option<Unidentified>,
        hotplug: Vec<Hotplug>,
    },
    Exited {
        code: Option<i32>,
        signal: Option<i32>,
        /// The task's writable share sources, or why they could not be sent.
        task_hosts: Result<Vec<String>, String>,
    },
    Done,
    Status(Status),
    Error {
        message: String,
    },
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Status {
    pub name: String,
    /// When the supervisor started, in seconds since the Unix epoch.
    pub started: u64,
    pub restart_pending: Vec<String>,
    pub init_pid: i32,
    pub network: Network,
    /// `network` is `host` only because pasta is not installed.
    pub network_fallback: bool,
    /// The X display number, when the sandbox has Xwayland.
    pub display: Option<u32>,
    /// Processes started for clients that are still running.
    pub processes: Vec<Process>,
    /// Every process in the sandbox's workload, including children.
    pub process_count: usize,
    pub clients: usize,
    pub mounts: Vec<LiveMount>,
    pub devices: Vec<PublishedDevice>,
}

/// A process started for a client (host pid).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Process {
    pub pid: i32,
    pub command: String,
    pub argv: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LiveMount {
    pub host: String,
    pub at: String,
    pub mode: MountMode,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PublishedDevice {
    pub node: String,
    pub links: Vec<String>,
    pub classes: Vec<String>,
}

pub fn send<T: Serialize>(sock: &Seqpacket, msg: &T, fds: &[BorrowedFd<'_>]) -> io::Result<()> {
    let data = serde_json::to_vec(msg).map_err(io::Error::other)?;
    sock.send(&data, fds)
}

/// Reports the exit status even if the list of task shares exceeds a packet.
pub fn send_exit(sock: &Seqpacket, code: Option<i32>, signal: Option<i32>, task_hosts: &[String]) -> io::Result<()> {
    let response = |task_hosts| Response::Exited {
        code,
        signal,
        task_hosts,
    };
    match send(sock, &response(Ok(task_hosts.to_vec())), &[]) {
        Err(e) if e.raw_os_error() == Some(libc::EMSGSIZE) => send(
            sock,
            &response(Err("the task's writable share list is too large".into())),
            &[],
        ),
        r => r,
    }
}

/// Receives one message. The socket must have a single reader. Returns
/// `Ok(None)` at EOF or after consuming an empty packet without descriptors.
pub fn recv<T: DeserializeOwned>(sock: &Seqpacket) -> io::Result<Option<(T, Vec<OwnedFd>)>> {
    let mut buf = vec![0; sock.peek_len()?];
    let Some((n, fds)) = sock.recv(&mut buf)? else {
        return Ok(None);
    };
    let msg = serde_json::from_slice(&buf[..n]).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    Ok(Some((msg, fds)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::os::fd::{AsFd, AsRawFd};
    use std::os::unix::ffi::OsStringExt;

    const LARGE_MESSAGE: usize = 80 * 1024;

    #[test]
    fn umount_round_trips_destination_bytes() {
        let (a, b) = Seqpacket::pair().unwrap();
        let at = OsString::from_vec(b"/doc/1/notes-\xff".to_vec());
        send(&a, &Request::Umount { at: at.clone() }, &[]).unwrap();
        let (request, _) = recv::<Request>(&b).unwrap().unwrap();
        assert!(matches!(request, Request::Umount { at: got } if got == at));
    }

    #[test]
    fn exit_reports_task_shares_that_fit_in_the_socket() {
        let (a, b) = Seqpacket::pair().unwrap();
        let name = "x".repeat(LARGE_MESSAGE / 1024);
        let hosts = (0..1024).map(|i| format!("/srv/{i}/{name}")).collect::<Vec<_>>();
        send_exit(&a, Some(7), None, &hosts).unwrap();
        assert!(matches!(
            recv::<Response>(&b).unwrap().unwrap().0,
            Response::Exited { code: Some(7), signal: None, task_hosts: Ok(sent) } if sent == hosts
        ));
    }

    #[test]
    fn exit_keeps_status_when_the_socket_rejects_the_packet_size() {
        let (a, b) = Seqpacket::pair().unwrap();
        let size: libc::c_int = 4096;
        // SAFETY: setsockopt reads a c_int from a pointer valid for the call.
        assert_eq!(
            unsafe {
                libc::setsockopt(
                    a.as_raw_fd(),
                    libc::SOL_SOCKET,
                    libc::SO_SNDBUF,
                    (&raw const size).cast(),
                    std::mem::size_of_val(&size) as libc::socklen_t,
                )
            },
            0
        );
        let hosts = vec![format!("/{}", "x".repeat(LARGE_MESSAGE))];
        let response = Response::Exited {
            code: Some(17),
            signal: None,
            task_hosts: Ok(hosts.clone()),
        };
        assert_eq!(
            send(&a, &response, &[]).unwrap_err().raw_os_error(),
            Some(libc::EMSGSIZE)
        );

        send_exit(&a, Some(17), None, &hosts).unwrap();
        assert!(matches!(
            recv::<Response>(&b).unwrap().unwrap().0,
            Response::Exited { code: Some(17), signal: None, task_hosts: Err(why) } if why.contains("too large")
        ));
    }

    #[test]
    fn hotplug_gaps_need_node_classes_and_name_the_first_cause() {
        let probed = std::cell::Cell::new(false);
        let gaps = |nodes, network, sender, control, major: Option<u32>| {
            Hotplug::gaps(nodes, network, sender, control, || {
                probed.set(true);
                major
            })
        };

        assert!(gaps(false, Network::Host, false, false, Some(249)).is_empty());
        assert_eq!(
            gaps(true, Network::Host, false, false, Some(249)),
            [Hotplug::HostNetwork]
        );
        assert_eq!(
            gaps(true, Network::Isolated, false, false, Some(249)),
            [Hotplug::NoSender]
        );
        assert!(!probed.get());

        assert_eq!(
            gaps(true, Network::Loopback, true, false, Some(251)),
            [Hotplug::NoControl, Hotplug::OldSystemd { major: 251 }]
        );
        assert_eq!(gaps(true, Network::Isolated, true, false, None), [Hotplug::NoControl]);
        assert!(gaps(true, Network::Isolated, true, true, Some(252)).is_empty());
        assert!(gaps(true, Network::Isolated, true, true, None).is_empty());
        assert!(probed.get());
    }

    #[test]
    fn large_request_round_trip_with_a_descriptor_then_eof() {
        let (a, b) = Seqpacket::pair().unwrap();
        let (reader, mut writer) = io::pipe().unwrap();
        writer.write_all(b"pipe content").unwrap();
        drop(writer);

        let arg = "x".repeat(LARGE_MESSAGE);
        let req = Request::Spawn(Spawn {
            app: None,
            args: vec![arg.clone()],
            env: BTreeMap::new(),
            cwd: "/".into(),
            exec: false,
        });
        send(&a, &req, &[reader.as_fd()]).unwrap();
        drop(reader);
        drop(a);

        let (got, fds) = recv::<Request>(&b).unwrap().unwrap();
        assert!(matches!(got, Request::Spawn(Spawn { args, .. }) if args == [arg]));
        let [fd]: [OwnedFd; 1] = fds.try_into().expect("one descriptor");
        // SAFETY: F_GETFD reads flags from the open descriptor.
        let flags = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_GETFD) };
        assert!(flags >= 0 && flags & libc::FD_CLOEXEC != 0);

        let mut content = String::new();
        std::fs::File::from(fd).read_to_string(&mut content).unwrap();
        assert_eq!(content, "pipe content");
        assert!(recv::<Request>(&b).unwrap().is_none());
    }

    #[test]
    fn recv_consumes_empty_packets_with_or_without_descriptors() {
        let (a, b) = Seqpacket::pair().unwrap();
        a.send(&[], &[]).unwrap();
        a.send(&[], &[b.as_fd()]).unwrap();
        send(&a, &Request::Status, &[]).unwrap();
        drop(a);

        assert!(recv::<Request>(&b).unwrap().is_none());
        assert_eq!(recv::<Request>(&b).unwrap_err().kind(), io::ErrorKind::InvalidData);
        assert!(matches!(recv::<Request>(&b).unwrap().unwrap().0, Request::Status));
        assert!(recv::<Request>(&b).unwrap().is_none());
    }
}
