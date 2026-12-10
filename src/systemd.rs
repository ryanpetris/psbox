//! The systemd user manager, over the session bus, and the host systemd
//! version.

use std::collections::BTreeMap;
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use serde::Serialize;
use zbus::export::ordered_stream::{OrderedStreamExt, join};
use zbus::message::Type as Kind;
use zbus::{Connection, DynamicType, MatchRule, Message, MessageStream, OwnedObjectPath, block_on};

const DEST: &str = "org.freedesktop.systemd1";
const PATH: &str = "/org/freedesktop/systemd1";
const MANAGER: &str = "org.freedesktop.systemd1.Manager";
const BUS: &str = "org.freedesktop.DBus";

/// A `ListUnitsByPatterns` entry: name, description, load state, active
/// state, sub state, follower, unit path, job id, job type, and job path.
type Unit = (
    String,
    String,
    String,
    String,
    String,
    String,
    OwnedObjectPath,
    u32,
    String,
    OwnedObjectPath,
);

pub struct Systemd(Connection);

/// The unit name prefix for psbox supervisors (`psbox@<key>`).
pub const UNIT_PREFIX: &str = "psbox@";

pub fn socket_unit(key: &str) -> String {
    format!("{UNIT_PREFIX}{key}.socket")
}

pub fn service_unit(key: &str) -> String {
    format!("{UNIT_PREFIX}{key}.service")
}

/// Opens a connection to the session bus the user manager is on.
async fn session() -> Result<Connection> {
    let address = match std::env::var("DBUS_SESSION_BUS_ADDRESS") {
        Ok(a) if !a.is_empty() => a,
        _ => {
            let rt = std::env::var("XDG_RUNTIME_DIR").context("no session bus: XDG_RUNTIME_DIR is not set")?;
            format!("unix:path={rt}/bus")
        }
    };
    crate::dbus::connect(&address)
        .await
        .context("connect to the session bus")
}

impl Systemd {
    /// Connects to the session bus the user manager is on.
    pub fn connect() -> Result<Self> {
        block_on(session()).map(Self)
    }

    /// Calls `member` on the manager at `destination`. A zbus error converts
    /// to its `fdo::Error`, which reads the same but has no source, so the
    /// error chain names the D-Bus error once.
    async fn call(
        &self,
        destination: &str,
        member: &str,
        body: &(impl Serialize + DynamicType),
    ) -> zbus::fdo::Result<Message> {
        Ok(self
            .0
            .call_method(Some(destination), PATH, Some(MANAGER), member, body)
            .await?)
    }

    async fn manager_call(&self, member: &str, body: &(impl Serialize + DynamicType)) -> Result<Message> {
        self.call(DEST, member, body)
            .await
            .with_context(|| format!("systemd {member}"))
    }

    /// Returns the job path assigned by the user manager.
    async fn submit_job(&self, owner: &str, member: &str, unit: &str) -> Result<String> {
        let reply = self
            .call(owner, member, &(unit, "replace"))
            .await
            .with_context(|| format!("systemd {member} {unit}"))?;
        let job: OwnedObjectPath = reply
            .body()
            .deserialize()
            .with_context(|| format!("systemd {member} returned no job for {unit}"))?;
        Ok(job.to_string())
    }

    /// Submits every unit before waiting for the jobs.
    fn wait_jobs<'a>(
        &self,
        member: &str,
        units: impl IntoIterator<Item = &'a str>,
    ) -> Result<BTreeMap<&'a str, Result<()>>> {
        block_on(async {
            // A job can finish before its method returns, so the signals
            // are subscribed first. They queue on a connection of their
            // own, so signals not yet read never hold up the calls' replies.
            let receiver = session().await?;
            let jobs = MatchRule::builder()
                .msg_type(Kind::Signal)
                .sender(DEST)
                .path(PATH)
                .interface(MANAGER)
                .member("JobRemoved")
                .build()?;
            let owners = MatchRule::builder()
                .msg_type(Kind::Signal)
                .sender(BUS)
                .interface(BUS)
                .member("NameOwnerChanged")
                .add_arg(DEST)
                .build()?;
            let mut signals = join(
                MessageStream::for_match_rule(jobs, &receiver, None).await?,
                MessageStream::for_match_rule(owners, &receiver, None).await?,
            );
            let subscribed = self.manager_call("Subscribe", &()).await?;
            let owner = subscribed
                .header()
                .sender()
                .context("systemd Subscribe returned no sender")?
                .to_string();

            let mut pending = BTreeMap::new();
            let mut results = BTreeMap::new();
            for unit in units {
                match self.submit_job(&owner, member, unit).await {
                    Ok(job) => {
                        pending.insert(job, unit);
                    }
                    Err(e) => {
                        results.insert(unit, Err(e));
                    }
                }
            }

            while !pending.is_empty() {
                let event = match signals.next().await {
                    Some(signal) => signal
                        .context("wait for systemd jobs")
                        .and_then(|signal| job_removed(&signal, &owner)),
                    None => Err(anyhow!("the session bus closed the connection")),
                };
                match event {
                    Ok(Some((job, result))) => {
                        if let Some(unit) = pending.remove(&job) {
                            let outcome = if result != "done" {
                                Err(anyhow!("systemd job for {unit} finished with result {result}"))
                            } else if member == "StopUnit" {
                                self.confirm_inactive(unit).await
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
        })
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
        block_on(self.manager_call("StopUnit", &(unit, "replace")))?;
        Ok(())
    }

    /// Names of active units matching `pattern`.
    pub fn active_units(&self, pattern: &str) -> Result<Vec<String>> {
        Ok(block_on(self.units(&["active"], &[pattern]))?
            .into_iter()
            .map(|(name, _)| name)
            .collect())
    }

    pub fn up_units(&self, patterns: &[&str]) -> Result<Vec<String>> {
        Ok(block_on(self.units(&[], patterns))?
            .into_iter()
            .filter(|(_, state)| !matches!(state.as_str(), "inactive" | "failed"))
            .map(|(name, _)| name)
            .collect())
    }

    /// Names and active states of loaded units matching the filters.
    async fn units(&self, states: &[&str], patterns: &[&str]) -> Result<Vec<(String, String)>> {
        let reply = self.manager_call("ListUnitsByPatterns", &(states, patterns)).await?;
        let units: Vec<Unit> = reply.body().deserialize().context("invalid systemd unit list")?;
        Ok(units.into_iter().map(|(name, _, _, state, ..)| (name, state)).collect())
    }

    /// The state of a unit file (`static`, `enabled`, ...), or an error when
    /// systemd has no such unit file.
    pub fn unit_file_state(&self, unit: &str) -> Result<String> {
        let reply = block_on(self.manager_call("GetUnitFileState", &unit))?;
        Ok(reply.body().deserialize()?)
    }

    async fn active_state(&self, unit: &str) -> Result<Option<String>> {
        Ok(self
            .units(&[], &[unit])
            .await?
            .into_iter()
            .find(|(name, _)| name == unit)
            .map(|(_, state)| state))
    }

    async fn confirm_inactive(&self, unit: &str) -> Result<()> {
        if let Some(state) = self.active_state(unit).await?
            && state != "inactive"
        {
            bail!("{unit} finished its stop job with ActiveState={state}");
        }
        Ok(())
    }

    /// A supervisor shuts itself down without a systemd job to wait for.
    pub fn wait_inactive(unit: &str) -> Result<()> {
        let rt = zruntime::SharedRuntime::current()?;
        let wait = async {
            let systemd = Self(session().await?);
            loop {
                let state = systemd
                    .active_state(unit)
                    .await
                    .with_context(|| format!("waiting for {unit} to stop"))?;
                match state.as_deref() {
                    Some("failed") => bail!("{unit} failed during shutdown"),
                    None | Some("inactive") => return Ok(()),
                    _ => rt.sleep(Duration::from_millis(50)).await,
                }
            }
        };
        rt.block_on(rt.timeout(Duration::from_secs(5), wait))
            .unwrap_or_else(|_| Err(anyhow!("timed out waiting for {unit} to stop")))
    }

    pub fn is_active(&self, unit: &str) -> Result<bool> {
        Ok(self.active_units(unit)?.iter().any(|u| u == unit))
    }
}

/// The job path and result of a `JobRemoved` from `owner`, the user
/// manager's unique name, or an error once `owner` leaves the bus.
fn job_removed(signal: &Message, owner: &str) -> Result<Option<(String, String)>> {
    let header = signal.header();
    if header.message_type() != Kind::Signal {
        return Ok(None);
    }
    let sender = header.sender().map(|s| s.as_str());
    let is = |interface: &str, member: &str| {
        header.interface().is_some_and(|i| i.as_str() == interface)
            && header.member().is_some_and(|m| m.as_str() == member)
    };
    let body = signal.body();
    if sender == Some(BUS) && is(BUS, "NameOwnerChanged") {
        let (name, old, _): (&str, &str, &str) = body.deserialize()?;
        if name == DEST && old == owner {
            bail!("systemd went away while waiting for jobs");
        }
        return Ok(None);
    }
    if sender != Some(owner) || header.path().is_none_or(|p| p.as_str() != PATH) || !is(MANAGER, "JobRemoved") {
        return Ok(None);
    }
    let (_, job, _, result): (u32, OwnedObjectPath, &str, String) =
        body.deserialize().context("invalid systemd JobRemoved signal")?;
    Ok(Some((job.to_string(), result)))
}

/// The major version reported by `/usr/bin/systemctl --version`, if available.
pub fn version_major() -> Option<u32> {
    let mut systemctl = Command::new("/usr/bin/systemctl");
    systemctl.arg("--version").env_clear().stderr(Stdio::null());
    // SAFETY: the hook makes one raw syscall on scalar arguments.
    unsafe { systemctl.pre_exec(crate::sys::process::close_fds_on_exec) };
    let out = systemctl.output().ok()?;
    if !out.status.success() {
        return None;
    }
    parse_major(&out.stdout)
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

#[cfg(test)]
mod tests {
    use super::*;

    fn signal(sender: &str, interface: &str, member: &str, body: &(impl Serialize + DynamicType)) -> Message {
        let path = if interface == BUS {
            "/org/freedesktop/DBus"
        } else {
            PATH
        };
        Message::signal(path, interface, member)
            .sender(sender)
            .build(body)
            .unwrap()
    }

    #[test]
    fn job_signals_must_come_from_the_subscribed_manager() {
        let owner = ":1.4";
        let job = "/org/freedesktop/systemd1/job/13";
        let unit = "example.service";
        for (path, result) in [
            ("/another", "failed"),
            (job, "done"),
            (job, "canceled"),
            (job, "timeout"),
        ] {
            let body = (13u32, OwnedObjectPath::try_from(path).unwrap(), unit, result);
            let removed = signal(owner, MANAGER, "JobRemoved", &body);
            assert_eq!(
                job_removed(&removed, owner).unwrap(),
                Some((path.into(), result.into()))
            );
            assert_eq!(job_removed(&removed, ":1.5").unwrap(), None);
        }
        let gone = signal(BUS, BUS, "NameOwnerChanged", &(DEST, owner, ""));
        assert!(job_removed(&gone, owner).is_err());
        let other = signal(BUS, BUS, "NameOwnerChanged", &(DEST, ":1.5", ""));
        assert_eq!(job_removed(&other, owner).unwrap(), None);
    }

    async fn next_call(calls: &mut MessageStream, member: &str) -> Result<Message> {
        loop {
            let call = calls.next().await.context("the bus closed the connection")??;
            if call.message_type() == Kind::MethodCall {
                let header = call.header();
                assert!(
                    header.interface().is_some_and(|i| i.as_str() == MANAGER)
                        && header.member().is_some_and(|m| m.as_str() == member),
                    "expected {member}, got {:?}",
                    header.member()
                );
                drop(header);
                return Ok(call);
            }
        }
    }

    async fn reply_units<'a>(
        manager: &Connection,
        call: &Message,
        states: impl IntoIterator<Item = (&'a str, &'a str)>,
    ) -> Result<()> {
        let rows: Vec<Unit> = states
            .into_iter()
            .map(|(name, state)| {
                (
                    name.into(),
                    name.into(),
                    "loaded".into(),
                    state.into(),
                    String::new(),
                    String::new(),
                    OwnedObjectPath::try_from("/unit").unwrap(),
                    0,
                    String::new(),
                    OwnedObjectPath::try_from("/").unwrap(),
                )
            })
            .collect();
        manager.reply(&call.header(), &rows).await?;
        Ok(())
    }

    async fn send_job_removed(manager: &Connection, id: u32, unit: &str, result: &str) -> Result<()> {
        let job = OwnedObjectPath::try_from(format!("/job/{id}"))?;
        manager
            .emit_signal(None::<&str>, PATH, MANAGER, "JobRemoved", &(id, job, unit, result))
            .await?;
        Ok(())
    }

    async fn serve_stops(manager: Connection, mut calls: MessageStream) -> Result<()> {
        let units = [
            "psbox@sandbox.0000000000000001.socket",
            "psbox@slow.service",
            "psbox@canceled.service",
            "psbox@sandbox.0000000000000003.socket",
            "psbox@broken.service",
            "psbox@sandbox.0000000000000001.service",
            "psbox@sandbox.0000000000000002.socket",
        ];
        let list = next_call(&mut calls, "ListUnitsByPatterns").await?;
        let (_, patterns): (Vec<String>, Vec<String>) = list.body().deserialize()?;
        assert_eq!(patterns, ["psbox@*.service", "psbox@sandbox.*.socket"]);
        reply_units(&manager, &list, units.map(|unit| (unit, "active"))).await?;
        let subscribe = next_call(&mut calls, "Subscribe").await?;
        manager.reply(&subscribe.header(), &()).await?;

        let mut remaining = std::collections::BTreeSet::from(units);
        let mut jobs = Vec::new();
        for i in 0..units.len() {
            let stop = next_call(&mut calls, "StopUnit").await?;
            let (unit, _): (String, String) = stop.body().deserialize()?;
            let unit = remaining.take(unit.as_str()).expect("one stop per listed unit");
            if let Some(base) = unit.strip_suffix(".socket") {
                assert!(!remaining.contains(format!("{base}.service").as_str()));
            }
            if unit == "psbox@sandbox.0000000000000003.socket" {
                let denied = zbus::fdo::Error::AccessDenied("denied".into());
                manager.reply_dbus_error(&stop.header(), denied).await?;
                continue;
            }
            if unit == "psbox@canceled.service" {
                send_job_removed(&manager, i as u32, unit, "canceled").await?;
            } else {
                jobs.push((i as u32, unit));
            }
            let job = OwnedObjectPath::try_from(format!("/job/{i}"))?;
            manager.reply(&stop.header(), &job).await?;
        }

        // A different job for the same unit can finish while its submitted job is pending.
        send_job_removed(&manager, 100, "psbox@slow.service", "canceled").await?;
        let mut done = std::collections::BTreeSet::new();
        for (id, unit) in jobs.into_iter().rev() {
            send_job_removed(&manager, id, unit, "done").await?;
            done.insert(unit);
        }
        while !done.is_empty() {
            let list = next_call(&mut calls, "ListUnitsByPatterns").await?;
            let (_, names): (Vec<String>, Vec<String>) = list.body().deserialize()?;
            let unit = names[0].as_str();
            assert!(done.remove(unit));
            let state = match unit {
                "psbox@broken.service" => Some("failed"),
                "psbox@slow.service" => Some("inactive"),
                _ => None,
            };
            reply_units(&manager, &list, state.map(|state| (unit, state))).await?;
        }
        Ok(())
    }

    #[test]
    #[ignore = "requires dbus-run-session"]
    fn bulk_stop_on_private_manager() -> Result<()> {
        const TEST: &str = "systemd::tests::bulk_stop_on_private_manager";
        if std::env::var_os("PSBOX_TEST_STOP_MANAGER").is_some() {
            let manager = Systemd::connect()?.0;
            block_on(manager.request_name(DEST))?;
            let calls = MessageStream::from(&manager);
            let server = std::thread::spawn(move || block_on(serve_stops(manager, calls)));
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
}
