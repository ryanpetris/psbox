//! The systemd user manager, over the session bus, and the host systemd
//! version.

use std::collections::BTreeMap;
use std::io::{self, Read};
use std::os::fd::AsRawFd;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};

use crate::dbus::conn::BUS_NAME;
use crate::dbus::message::{Message, SIGNAL};
use crate::dbus::{Conn, Value};

const DEST: &str = "org.freedesktop.systemd1";
const PATH: &str = "/org/freedesktop/systemd1";
const MANAGER: &str = "org.freedesktop.systemd1.Manager";

pub struct Systemd(Conn);

/// The unit name prefix for psbox supervisors (`psbox@<key>`).
pub const UNIT_PREFIX: &str = "psbox@";

pub fn socket_unit(key: &str) -> String {
    format!("{UNIT_PREFIX}{key}.socket")
}

pub fn service_unit(key: &str) -> String {
    format!("{UNIT_PREFIX}{key}.service")
}

impl Systemd {
    fn address() -> Result<String> {
        match std::env::var("DBUS_SESSION_BUS_ADDRESS") {
            Ok(a) if !a.is_empty() => Ok(a),
            _ => {
                let rt = std::env::var("XDG_RUNTIME_DIR").context("no session bus: XDG_RUNTIME_DIR is not set")?;
                Ok(format!("unix:path={rt}/bus"))
            }
        }
    }

    /// Connects to the session bus the user manager is on.
    pub fn connect() -> Result<Self> {
        Ok(Self(
            Conn::connect(&Self::address()?).context("connect to the session bus")?,
        ))
    }

    fn call(&self, member: &str, args: &[Value]) -> Result<Message> {
        self.0
            .call(&Message::method_call(DEST, PATH, MANAGER, member, args))
            .with_context(|| format!("systemd {member}"))
    }

    fn subscribe_jobs() -> Result<(Self, String)> {
        // A job can finish before its method returns. Only this receiver
        // subscribes, so calls on the other connection cannot consume signals.
        let receiver = Self::connect()?;
        for rule in [
            format!("type='signal',sender='{DEST}',path='{PATH}',interface='{MANAGER}',member='JobRemoved'"),
            format!("type='signal',sender='{BUS_NAME}',interface='{BUS_NAME}',member='NameOwnerChanged',arg0='{DEST}'"),
        ] {
            receiver.0.bus_call("AddMatch", &[Value::Str(rule)])?;
        }
        let owner = receiver
            .call("Subscribe", &[])?
            .sender
            .context("systemd Subscribe returned no sender")?;
        Ok((receiver, owner))
    }

    /// Returns the job path assigned by the user manager.
    fn submit_job(&self, owner: &str, member: &str, unit: &str) -> Result<String> {
        let request = Message::method_call(
            owner,
            PATH,
            MANAGER,
            member,
            &[Value::Str(unit.into()), Value::Str("replace".into())],
        );
        let reply = self
            .0
            .call(&request)
            .with_context(|| format!("systemd {member} {unit}"))?;
        let args = reply.args()?;
        let [Value::Path(job)] = args.as_slice() else {
            bail!("systemd {member} returned no job for {unit}");
        };
        Ok(job.clone())
    }

    /// Submits every unit before waiting for the jobs.
    fn wait_jobs<'a>(
        &self,
        member: &str,
        units: impl IntoIterator<Item = &'a str>,
    ) -> Result<BTreeMap<&'a str, Result<()>>> {
        let (receiver, owner) = Self::subscribe_jobs()?;
        let mut pending = BTreeMap::new();
        let mut results = BTreeMap::new();
        for unit in units {
            match self.submit_job(&owner, member, unit) {
                Ok(job) => {
                    pending.insert(job, unit);
                }
                Err(e) => {
                    results.insert(unit, Err(e));
                }
            }
        }

        while !pending.is_empty() {
            let event = receiver
                .0
                .recv()
                .context("wait for systemd jobs")
                .and_then(|(signal, _)| job_removed(&signal, &owner));
            match event {
                Ok(Some((job, result))) => {
                    if let Some(unit) = pending.remove(&job) {
                        let outcome = if result != "done" {
                            Err(anyhow!("systemd job for {unit} finished with result {result}"))
                        } else if member == "StopUnit" {
                            self.confirm_inactive(unit)
                        } else {
                            Ok(())
                        };
                        results.insert(unit, outcome);
                    }
                }
                Ok(None) => {}
                Err(e) => {
                    for unit in pending.into_values() {
                        results.insert(unit, Err(anyhow!("waiting for {unit}: {e:#}")));
                    }
                    break;
                }
            }
        }
        Ok(results)
    }

    pub fn start_and_wait(&self, unit: &str) -> Result<()> {
        self.wait_jobs("StartUnit", [unit])?
            .remove(unit)
            .expect("the submitted unit has a result")?;
        Ok(())
    }

    pub fn stop_units<'a>(&self, units: &'a [String]) -> Result<BTreeMap<&'a str, Result<()>>> {
        self.wait_jobs("StopUnit", units.iter().map(String::as_str))
    }

    /// Enqueues a stop. An unnamed supervisor must exit before its socket's stop job can finish.
    pub fn stop(&self, unit: &str) -> Result<()> {
        self.call("StopUnit", &[Value::Str(unit.into()), Value::Str("replace".into())])?;
        Ok(())
    }

    /// Names of active units matching `pattern`.
    pub fn active_units(&self, pattern: &str) -> Result<Vec<String>> {
        Ok(self
            .units(&["active"], &[pattern])?
            .into_iter()
            .map(|(name, _)| name)
            .collect())
    }

    pub fn up_units(&self, patterns: &[&str]) -> Result<Vec<String>> {
        Ok(self
            .units(&[], patterns)?
            .into_iter()
            .filter(|(_, state)| !matches!(state.as_str(), "inactive" | "failed"))
            .map(|(name, _)| name)
            .collect())
    }

    /// Names and active states of loaded units matching the filters.
    fn units(&self, states: &[&str], patterns: &[&str]) -> Result<Vec<(String, String)>> {
        let reply = self.call(
            "ListUnitsByPatterns",
            &[
                Value::Array("s".into(), states.iter().map(|s| Value::Str(s.to_string())).collect()),
                Value::Array("s".into(), patterns.iter().map(|p| Value::Str(p.to_string())).collect()),
            ],
        )?;
        let args = reply.args()?;
        let [Value::Array(sig, units)] = args.as_slice() else {
            bail!("invalid systemd unit list");
        };
        if sig != "(ssssssouso)" {
            bail!("invalid systemd unit list");
        }
        units
            .iter()
            .map(|u| {
                if let Value::Struct(fields) = u
                    && let [Value::Str(name), _, _, Value::Str(state), ..] = fields.as_slice()
                {
                    return Ok((name.clone(), state.clone()));
                }
                bail!("invalid systemd unit entry")
            })
            .collect()
    }

    /// The state of a unit file (`static`, `enabled`, ...), or an error when
    /// systemd has no such unit file.
    pub fn unit_file_state(&self, unit: &str) -> Result<String> {
        let reply = self.call("GetUnitFileState", &[Value::Str(unit.into())])?;
        Ok(reply
            .args()?
            .first()
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string())
    }

    fn active_state(&self, unit: &str) -> Result<Option<String>> {
        Ok(self
            .units(&[], &[unit])?
            .into_iter()
            .find(|(name, _)| name == unit)
            .map(|(_, state)| state))
    }

    fn confirm_inactive(&self, unit: &str) -> Result<()> {
        if let Some(state) = self.active_state(unit)?
            && state != "inactive"
        {
            bail!("{unit} finished its stop job with ActiveState={state}");
        }
        Ok(())
    }

    /// A supervisor shuts itself down without a systemd job to wait for.
    pub fn wait_inactive(unit: &str) -> Result<()> {
        let timeout = Duration::from_secs(5);
        let deadline = Instant::now() + timeout;
        let systemd = Self(Conn::connect_timeout(&Self::address()?, timeout).context("connect to the session bus")?);
        loop {
            let state = systemd
                .active_state(unit)
                .with_context(|| format!("waiting for {unit} to stop"))?;
            if state.as_deref() == Some("failed") {
                bail!("{unit} failed during shutdown");
            }
            if matches!(state.as_deref(), None | Some("inactive")) {
                return Ok(());
            }
            if Instant::now() >= deadline {
                bail!("timed out waiting for {unit} to stop");
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    pub fn is_active(&self, unit: &str) -> Result<bool> {
        Ok(self.active_units(unit)?.iter().any(|u| u == unit))
    }
}

fn job_removed(signal: &Message, owner: &str) -> Result<Option<(String, String)>> {
    if signal.kind != SIGNAL {
        return Ok(None);
    }
    if signal.sender.as_deref() == Some(BUS_NAME)
        && signal.is(BUS_NAME, "NameOwnerChanged")
        && matches!(signal.args()?.as_slice(), [Value::Str(name), Value::Str(old), _] if name == DEST && old == owner)
    {
        bail!("systemd went away while waiting for jobs");
    }
    if signal.sender.as_deref() != Some(owner)
        || signal.path.as_deref() != Some(PATH)
        || !signal.is(MANAGER, "JobRemoved")
    {
        return Ok(None);
    }
    let args = signal.args()?;
    let [Value::U32(_), Value::Path(path), Value::Str(_), Value::Str(result)] = args.as_slice() else {
        bail!("invalid systemd JobRemoved signal");
    };
    Ok(Some((path.clone(), result.clone())))
}

/// How long `systemctl --version` may take, counted from its start.
const VERSION_DEADLINE: Duration = Duration::from_millis(250);
/// Far more than `systemctl --version` prints.
const VERSION_LIMIT: usize = 16 * 1024;

/// The major version reported by `/usr/bin/systemctl --version`, if available.
pub fn version_major() -> Option<u32> {
    let out = bounded_output(
        Command::new("/usr/bin/systemctl").arg("--version"),
        VERSION_LIMIT,
        VERSION_DEADLINE,
    )?;
    parse_major(&out)
}

/// The leading number of the version on the first line of
/// `systemctl --version`, such as 257 in `systemd 257 (257.9-1-arch)`.
fn parse_major(out: &[u8]) -> Option<u32> {
    let line = std::str::from_utf8(out.split(|&b| b == b'\n').next()?).ok()?;
    let mut words = line.split_whitespace();
    if words.next()? != "systemd" {
        return None;
    }
    let major = words.next()?.split(['.', '-', '+', '~']).next()?;
    major.parse().ok()
}

/// Captures up to `limit` bytes and requires a successful exit within `timeout` of spawning.
fn bounded_output(cmd: &mut Command, limit: usize, timeout: Duration) -> Option<Vec<u8>> {
    let mut child = cmd
        .env_clear()
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let deadline = Instant::now() + timeout;
    let mut stdout = child.stdout.take();
    let mut out = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            break;
        }

        let Some(pipe) = stdout.as_mut() else {
            // A child can close stdout before exiting.
            match child.try_wait() {
                Ok(Some(status)) => return status.success().then_some(out),
                Ok(None) => std::thread::sleep(left.min(Duration::from_millis(5))),
                Err(_) => break,
            }
            continue;
        };
        let mut fd = libc::pollfd {
            fd: pipe.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: fd is a valid pollfd for the single open pipe.
        let ready = unsafe { libc::poll(&mut fd, 1, left.as_millis().max(1) as i32) };
        if ready <= 0 {
            if ready == 0 || io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                continue;
            }
            break;
        }
        match pipe.read(&mut chunk) {
            Ok(0) => stdout = None,
            Ok(n) if out.len() + n <= limit => out.extend_from_slice(&chunk[..n]),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Ok(_) | Err(_) => break,
        }
    }
    if matches!(child.try_wait(), Ok(None)) {
        let _ = child.kill();
        let _ = child.wait();
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn job_signals_must_come_from_the_subscribed_manager() {
        let owner = ":1.4";
        let job = "/org/freedesktop/systemd1/job/13";
        let unit = "example.service";
        let mut signal = Message {
            kind: SIGNAL,
            sender: Some(owner.into()),
            path: Some(PATH.into()),
            interface: Some(MANAGER.into()),
            member: Some("JobRemoved".into()),
            ..Message::default()
        };
        for (path, result) in [
            ("/another", "failed"),
            (job, "done"),
            (job, "canceled"),
            (job, "timeout"),
        ] {
            signal.set_body(&[
                Value::U32(13),
                Value::Path(path.into()),
                Value::Str(unit.into()),
                Value::Str(result.into()),
            ]);
            assert_eq!(job_removed(&signal, owner).unwrap(), Some((path.into(), result.into())));
            assert_eq!(job_removed(&signal, ":1.5").unwrap(), None);
        }
        signal.sender = Some(BUS_NAME.into());
        signal.interface = Some(BUS_NAME.into());
        signal.member = Some("NameOwnerChanged".into());
        signal.set_body(&[
            Value::Str(DEST.into()),
            Value::Str(owner.into()),
            Value::Str(String::new()),
        ]);
        assert!(job_removed(&signal, owner).is_err());
    }

    fn next_call(manager: &Conn, member: &str) -> Result<Message> {
        loop {
            let (call, _) = manager.recv()?;
            if call.expects_reply() {
                assert!(call.is(MANAGER, member), "expected {member}, got {:?}", call.member);
                return Ok(call);
            }
        }
    }

    fn reply_units<'a>(
        manager: &Conn,
        call: &Message,
        states: impl IntoIterator<Item = (&'a str, &'a str)>,
    ) -> Result<()> {
        let rows = states
            .into_iter()
            .map(|(name, state)| {
                Value::Struct(vec![
                    Value::Str(name.into()),
                    Value::Str(name.into()),
                    Value::Str("loaded".into()),
                    Value::Str(state.into()),
                    Value::Str(String::new()),
                    Value::Str(String::new()),
                    Value::Path("/unit".into()),
                    Value::U32(0),
                    Value::Str(String::new()),
                    Value::Path("/".into()),
                ])
            })
            .collect();
        let mut reply = Message::method_return(call);
        reply.set_body(&[Value::Array("(ssssssouso)".into(), rows)]);
        manager.send(&reply, &[])?;
        Ok(())
    }

    fn send_job_removed(manager: &Conn, id: u32, unit: &str, result: &str) -> Result<()> {
        let mut signal = Message {
            kind: SIGNAL,
            path: Some(PATH.into()),
            interface: Some(MANAGER.into()),
            member: Some("JobRemoved".into()),
            ..Default::default()
        };
        signal.set_body(&[
            Value::U32(id),
            Value::Path(format!("/job/{id}")),
            Value::Str(unit.into()),
            Value::Str(result.into()),
        ]);
        manager.send(&signal, &[])?;
        Ok(())
    }

    fn serve_stops(manager: Conn) -> Result<()> {
        let units = [
            "psbox@sandbox.0000000000000001.socket",
            "psbox@slow.service",
            "psbox@canceled.service",
            "psbox@sandbox.0000000000000003.socket",
            "psbox@broken.service",
            "psbox@sandbox.0000000000000001.service",
            "psbox@sandbox.0000000000000002.socket",
        ];
        let list = next_call(&manager, "ListUnitsByPatterns")?;
        assert_eq!(
            list.args()?[1],
            Value::Array(
                "s".into(),
                vec![
                    Value::Str("psbox@*.service".into()),
                    Value::Str("psbox@sandbox.*.socket".into()),
                ]
            )
        );
        reply_units(&manager, &list, units.map(|unit| (unit, "active")))?;
        let subscribe = next_call(&manager, "Subscribe")?;
        manager.send(&Message::method_return(&subscribe), &[])?;

        let mut remaining = std::collections::BTreeSet::from(units);
        let mut jobs = Vec::new();
        for i in 0..units.len() {
            let stop = next_call(&manager, "StopUnit")?;
            let args = stop.args()?;
            let unit = remaining
                .take(args[0].as_str().unwrap())
                .expect("one stop per listed unit");
            if let Some(base) = unit.strip_suffix(".socket") {
                assert!(!remaining.contains(format!("{base}.service").as_str()));
            }
            let reply = match unit {
                "psbox@sandbox.0000000000000003.socket" => {
                    Message::error(&stop, "org.freedesktop.DBus.Error.AccessDenied", "denied")
                }
                _ => {
                    let mut reply = Message::method_return(&stop);
                    reply.set_body(&[Value::Path(format!("/job/{i}"))]);
                    if unit == "psbox@canceled.service" {
                        send_job_removed(&manager, i as u32, unit, "canceled")?;
                    } else {
                        jobs.push((i as u32, unit));
                    }
                    reply
                }
            };
            manager.send(&reply, &[])?;
        }

        // A different job for the same unit can finish while its submitted job is pending.
        send_job_removed(&manager, 100, "psbox@slow.service", "canceled")?;
        let mut done = std::collections::BTreeSet::new();
        for (id, unit) in jobs.into_iter().rev() {
            send_job_removed(&manager, id, unit, "done")?;
            done.insert(unit);
        }
        while !done.is_empty() {
            let list = next_call(&manager, "ListUnitsByPatterns")?;
            let args = list.args()?;
            let [_, Value::Array(_, names)] = args.as_slice() else {
                bail!("expected unit patterns");
            };
            let unit = names[0].as_str().unwrap();
            assert!(done.remove(unit));
            let state = match unit {
                "psbox@broken.service" => Some("failed"),
                "psbox@slow.service" => Some("inactive"),
                _ => None,
            };
            reply_units(&manager, &list, state.map(|state| (unit, state)))?;
        }
        Ok(())
    }

    #[test]
    #[ignore = "requires dbus-run-session"]
    fn bulk_stop_on_private_manager() -> Result<()> {
        const TEST: &str = "systemd::tests::bulk_stop_on_private_manager";
        if std::env::var_os("PSBOX_TEST_STOP_MANAGER").is_some() {
            let manager = Systemd::connect()?.0;
            let ownership = manager.bus_call("RequestName", &[Value::Str(DEST.into()), Value::U32(4)])?;
            assert_eq!(ownership.args()?, [Value::U32(1)]);
            let server = std::thread::spawn(move || serve_stops(manager));
            assert_eq!(crate::cli::stop_all()?, 1);
            return server.join().expect("fixture manager exits");
        }

        let output = Command::new("timeout")
            .args(["15", "dbus-run-session", "--"])
            .arg(std::env::current_exe()?)
            .args(["--exact", TEST, "--ignored", "--nocapture"])
            .env("PSBOX_TEST_STOP_MANAGER", "1")
            .env("NO_COLOR", "1")
            .output()?;
        let report = String::from_utf8(output.stderr)?;
        assert!(output.status.success(), "{report}");
        assert!(report.contains("stopped slow"), "{report}");
        assert!(report.contains("stopped unnamed sandbox 0000000000000001"), "{report}");
        assert!(
            report.contains("removed 1 socket unit left by unnamed sandboxes"),
            "{report}"
        );
        assert!(
            report.contains("psbox@broken.service finished its stop job with ActiveState=failed"),
            "{report}"
        );
        assert!(
            report.contains("psbox@canceled.service finished with result canceled"),
            "{report}"
        );
        assert!(report.contains("couldn't stop broken:"), "{report}");
        assert!(
            report.contains("couldn't stop psbox@sandbox.0000000000000003.socket:"),
            "{report}"
        );
        assert!(report.contains("AccessDenied"), "{report}");
        assert_eq!(report.matches("couldn't stop").count(), 3, "{report}");
        Ok(())
    }

    #[test]
    fn version_major_takes_the_leading_number() {
        for (out, major) in [
            ("systemd 257 (257.9-1-arch)\n+PAM +AUDIT\n", Some(257)),
            ("systemd 252 (252.39-1~deb12u1)\n", Some(252)),
            ("systemd 249 (249.11-0ubuntu3.16)", Some(249)),
            ("systemd 255.4-1ubuntu8\n", Some(255)),
            ("systemd 258~rc2\n", Some(258)),
            ("systemd (unknown)\n", None),
            ("systemd v257\n", None),
            ("systemd 257invalid\n", None),
            ("systemd 99999999999\n", None),
            ("systemctl 257\n", None),
            ("\nsystemd 257\n", None),
            ("", None),
        ] {
            assert_eq!(parse_major(out.as_bytes()), major, "{out:?}");
        }
        assert_eq!(parse_major(b"systemd 251 (251)\n\xff\xfe\n"), Some(251));
    }

    #[test]
    fn bounded_output_reads_what_fits() {
        let out = bounded_output(
            Command::new("/usr/bin/echo").arg("systemd 251"),
            64,
            Duration::from_secs(5),
        );
        assert_eq!(out.as_deref(), Some(&b"systemd 251\n"[..]));
    }

    #[test]
    fn bounded_output_accepts_a_successful_exit_after_stdout_closes() {
        let out = bounded_output(
            Command::new("/bin/sh").args(["-c", "printf 'systemd 251\\n'; exec 1>&-; exec /usr/bin/sleep 0.05"]),
            64,
            Duration::from_secs(5),
        );
        assert_eq!(out.as_deref(), Some(&b"systemd 251\n"[..]));
    }

    #[test]
    fn bounded_output_rejects_output_from_a_failed_child() {
        let out = bounded_output(
            Command::new("/bin/sh").args(["-c", "printf 'systemd 251\\n'; exit 1"]),
            64,
            Duration::from_secs(5),
        );
        assert_eq!(out, None);
    }

    #[test]
    fn bounded_output_stops_a_stalled_child() {
        let start = Instant::now();
        assert_eq!(
            bounded_output(Command::new("/usr/bin/sleep").arg("30"), 64, Duration::from_millis(50)),
            None
        );
        assert!(start.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn bounded_output_stops_a_stalled_child_after_stdout_closes() {
        let start = Instant::now();
        let out = bounded_output(
            Command::new("/bin/sh").args(["-c", "printf 'systemd 251\\n'; exec 1>&-; exec /usr/bin/sleep 30"]),
            64,
            Duration::from_millis(250),
        );
        assert_eq!(out, None);
        assert!(start.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn bounded_output_stops_an_oversized_child() {
        assert_eq!(
            bounded_output(&mut Command::new("/usr/bin/yes"), 64, Duration::from_secs(5)),
            None
        );
    }
}
