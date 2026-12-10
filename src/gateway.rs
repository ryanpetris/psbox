//! The D-Bus gateway between a sandbox's private bus and the host bus.
//!
//! The gateway owns the portal and notification names on the private bus.
//! Each sandbox client that calls one gets its own connection to the host
//! bus, so host services see per-client lifetimes (inhibitors, portal
//! sessions) and the portal request paths it derives from the caller map
//! one-to-one onto the paths the client predicted from its own name. That
//! connection, opened by the connector (see `connector.rs`) in the
//! sandbox's PID namespace, registers the client's portal identity (see
//! `identity.rs`) with the host portal before anything else is sent on it,
//! and its portal calls then go to the portal instance that accepted that.
//! A portal that restarts knows nothing of the registration, so the next
//! portal call registers again (activating the new portal) and calls wait
//! for the answer. A connection without an identity, or whose registration
//! fails, gets the portals that need none (see `portal.rs`).
//!
//! Each `dbus.talk` name gets its own private-bus connection that owns it,
//! so calls addressed to that connection's unique name (as GDBus proxies
//! do) are unambiguous, and replies come from the connection the bus
//! expects them from. Calls to those names are forwarded unfiltered through
//! the same per-client host connection; signals from them are not.

use std::collections::{HashMap, HashSet, VecDeque};
use std::io;
use std::net::Shutdown;
use std::num::NonZeroU32;
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result, bail};
use zbus::fdo::ConnectionCredentials;
use zbus::message::{Flags, Sequence, Type};
use zbus::{Connection, Message, ObjectPath, OwnedVariant, Signature, Structure, Variant, block_on};

use crate::portal::{self, FileRequest, GATEWAY_NAMES, Policy, Verdict};
use connection::{BUS_NAME, BUS_PATH, Incoming};

mod connection;

const REQUEST: &str = "org.freedesktop.portal.Request";
const NO_REPLY: &str = "org.freedesktop.DBus.Error.NoReply";
const FAILED: &str = "org.freedesktop.DBus.Error.Failed";

/// What the gateway needs from the supervisor.
pub trait Host: Send + Sync {
    /// The portal identity of the process behind `pidfd`, if it has one.
    fn identity(&self, pidfd: OwnedFd) -> Option<String>;
    /// What may reach the host, from the sandbox's current config.
    fn policy(&self) -> Policy;
    /// A new socket connected to the host bus, opened from inside the
    /// sandbox's PID namespace, so host services read the process ids a
    /// client passes (Realtime) in that namespace.
    fn connect_host(&self) -> io::Result<OwnedFd>;
    /// Makes a host path the user chose in a file dialog visible in the
    /// sandbox and returns its sandbox path. `create` makes an empty file
    /// first (save dialogs).
    fn expose(&self, host_path: &Path, create: bool) -> Result<PathBuf>;
    fn log(&self, message: &str);
}

/// The private-bus connection a call came in on, and its reply goes out
/// on: the portal connection, or the connection of one `dbus.talk` name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Via {
    Portal,
    Talk(usize),
}

struct Pending {
    caller_serial: Option<NonZeroU32>,
    file: Option<FileRequest>,
    via: Via,
    opens: bool,
    closes: Option<String>,
}

#[derive(Default)]
struct PortalState {
    closed: bool,
    app_id: Option<String>,
    /// The unique name of the portal instance that accepted the registration.
    owner: Option<String>,
    registering: Option<NonZeroU32>,
    /// Calls arriving while held calls are forwarded join the end of the queue.
    draining: bool,
    held: VecDeque<Message>,
}

#[derive(Default)]
struct Requests {
    pending: HashMap<NonZeroU32, Pending>,
    files: HashMap<String, FileRequest>,
    /// The host portal cancels these OpenURI requests if its caller leaves.
    open: HashSet<String>,
}

impl Requests {
    fn retire(&mut self, path: &str) -> Option<FileRequest> {
        self.open.remove(path);
        self.files.remove(path)
    }
}

struct Talk {
    name: String,
    conn: Connection,
}

struct ServiceOwner {
    /// The GetNameOwner reply sets the point from which this owner is known.
    snapshot: Sequence,
    unique: Option<String>,
}

impl ServiceOwner {
    fn lookup(incoming: &mut Incoming, name: &str) -> Result<Self> {
        let reply = incoming.call_raw(connection::bus_method("GetNameOwner").build(&name)?)?;
        let snapshot = reply.recv_position();
        let unique = if reply.message_type() == Type::Error {
            match zbus::Error::from(reply) {
                zbus::Error::FDO(e) if matches!(*e, zbus::fdo::Error::NameHasNoOwner(_)) => None,
                e => return Err(e.into()),
            }
        } else {
            Some(reply.body().deserialize()?)
        };
        Ok(Self { snapshot, unique })
    }

    fn sent(&self, msg: &Message) -> bool {
        msg.recv_position() > self.snapshot
            && msg
                .header()
                .sender()
                .is_some_and(|s| self.unique.as_deref() == Some(s.as_str()))
    }
}

struct Client {
    name: String,
    host: Connection,
    /// Interrupts host I/O even while a send holds the connection writer lock.
    socket: UnixStream,
    private_seg: String,
    host_seg: String,
    requests: Mutex<Requests>,
    gone: AtomicBool,
    owners: Mutex<HashMap<&'static str, ServiceOwner>>,
    portal: Mutex<PortalState>,
}

impl Client {
    fn close(&self) {
        let _ = self.socket.shutdown(Shutdown::Both);
    }

    fn close_if_done(&self) {
        if self.gone.load(Ordering::Acquire) {
            let r = self.requests.lock().unwrap();
            if r.open.is_empty() && !r.pending.values().any(|p| p.opens) {
                self.close();
            }
        }
    }
}

#[derive(Default)]
struct Clients {
    active: HashMap<String, Arc<Client>>,
    /// A departure also interrupts authentication and the initial Register.
    opening: Option<(String, UnixStream)>,
}

pub struct Gateway {
    private: Connection,
    talk: Vec<Talk>,
    control: Connection,
    host: Arc<dyn Host>,
    clients: Mutex<Clients>,
    /// Serializes setup for calls arriving on different gateway connections.
    creating: Mutex<()>,
}

impl Gateway {
    pub fn start(bus_socket: &Path, talk: &[String], host: Arc<dyn Host>) -> Result<()> {
        let connect = || Incoming::connect(UnixStream::connect(bus_socket)?).context("connect to sandbox bus");
        let mut control = connect()?;
        control.bus_call(
            "AddMatch",
            "type='signal',sender='org.freedesktop.DBus',interface='org.freedesktop.DBus',member='NameOwnerChanged'",
        )?;
        let mut private = connect()?;
        for name in GATEWAY_NAMES {
            private.own(name)?;
        }
        let portal_conn = private.conn.clone();
        let mut readers = vec![(Via::Portal, private)];
        let mut names = Vec::new();
        for (i, name) in talk.iter().enumerate() {
            let mut incoming = connect()?;
            incoming.own(name)?;
            names.push(Talk {
                name: name.clone(),
                conn: incoming.conn.clone(),
            });
            readers.push((Via::Talk(i), incoming));
        }
        let gw = Arc::new(Self {
            private: portal_conn,
            talk: names,
            control: control.conn.clone(),
            host,
            clients: Mutex::default(),
            creating: Mutex::new(()),
        });
        for (via, incoming) in readers {
            let gw = gw.clone();
            std::thread::Builder::new()
                .name("dbus-gateway".into())
                .spawn(move || gw.serve(via, incoming))?;
        }
        std::thread::Builder::new()
            .name("dbus-departures".into())
            .spawn(move || gw.watch_clients(control))?;
        Ok(())
    }

    fn conn(&self, via: Via) -> &Connection {
        match via {
            Via::Portal => &self.private,
            Via::Talk(i) => &self.talk[i].conn,
        }
    }

    /// Observes departures even while a private-bus reader is blocked sending
    /// a call to the host. Closing the private bus also ends retained requests.
    fn watch_clients(&self, incoming: Incoming) {
        for msg in incoming.messages() {
            let Ok(msg) = msg else { break };
            let Some((name, _, new)) = owner_change(&msg) else {
                continue;
            };
            if !name.starts_with(':') || !new.is_empty() {
                continue;
            }
            let clients = self.clients.lock().unwrap();
            if let Some((sender, socket)) = &clients.opening
                && sender == &name
            {
                let _ = socket.shutdown(Shutdown::Both);
            }
            if let Some(c) = clients.active.get(&name) {
                c.gone.store(true, Ordering::Release);
                c.close_if_done();
            }
        }
        let clients = self.clients.lock().unwrap();
        if let Some((_, socket)) = &clients.opening {
            let _ = socket.shutdown(Shutdown::Both);
        }
        for c in clients.active.values() {
            c.gone.store(true, Ordering::Release);
            c.close();
        }
    }

    fn serve(self: Arc<Self>, via: Via, incoming: Incoming) {
        for msg in incoming.messages() {
            let msg = match msg {
                Ok(msg) => msg,
                Err(e) => {
                    self.host.log(&format!("dbus gateway stopped: {e}"));
                    return;
                }
            };
            if msg.message_type() != Type::MethodCall {
                continue;
            }
            if let Err(e) = msg.body().validate() {
                self.host
                    .log(&format!("dbus gateway: skipped a message with an invalid body: {e}"));
                self.reply_error(
                    via,
                    &msg,
                    "org.freedesktop.DBus.Error.InvalidArgs",
                    "undecodable message",
                );
                continue;
            }
            let h = msg.header();
            let dest = match via {
                Via::Portal => portal::service_for(
                    h.destination().map_or("", |n| n.as_str()),
                    self.private
                        .unique_name()
                        .expect("a bus assigns a unique name")
                        .as_str(),
                    h.path().map_or("", |p| p.as_str()),
                ),
                Via::Talk(i) => Some(self.talk[i].name.as_str()),
            };
            let Some(dest) = dest else {
                self.reply_error(via, &msg, "org.freedesktop.DBus.Error.UnknownObject", "no such object");
                continue;
            };
            let result = h
                .sender()
                .context("call without sender")
                .and_then(|s| self.client(s.as_str()))
                .and_then(|client| self.forward(&client, &msg, via, dest, false));
            if let Err(e) = result {
                self.host.log(&format!("dbus gateway: {e:#}"));
                self.reply_error(via, &msg, FAILED, &format!("{e:#}"));
            }
        }
    }

    fn reply_error(&self, via: Via, msg: &Message, name: &str, text: &str) {
        if expects_reply(msg) {
            let _ = block_on(self.conn(via).reply_error(&msg.header(), name, &text));
        }
    }

    fn forward(&self, client: &Client, msg: &Message, via: Via, service: &str, from_held: bool) -> Result<()> {
        let mut dest = service.to_owned();
        let mut state = client.portal.lock().unwrap();
        if state.closed {
            bail!("the host bus connection closed");
        }
        if client.gone.load(Ordering::Acquire) {
            return Ok(());
        }
        if via == Via::Portal && service == portal::PORTAL_NAME {
            if !from_held && (state.registering.is_some() || state.draining) {
                state.held.push_back(msg.clone());
                return Ok(());
            }
            if let Some(app_id) = &state.app_id {
                if let Some(owner) = &state.owner
                    && client.owners.lock().unwrap()[service].unique.as_ref() == Some(owner)
                {
                    dest.clone_from(owner);
                } else {
                    let call = register(app_id)?;
                    state.registering = Some(call.primary_header().serial_num());
                    if from_held {
                        state.held.push_front(msg.clone());
                        state.draining = false;
                    } else {
                        state.held.push_back(msg.clone());
                    }
                    drop(state);
                    if let Err(e) = block_on(client.host.send(&call)) {
                        self.host.log(&format!("dbus gateway: send portal registration: {e}"));
                        // Closing the connection answers all held calls together.
                        client.close();
                    }
                    return Ok(());
                }
            }
        }
        let identified = state.app_id.is_some();
        drop(state);
        let h = msg.header();
        let path = h.path().context("call without path")?.as_str();
        let member = h.member().context("call without member")?.as_str();
        let interface = h.interface().map(|i| i.as_str());
        let (args, file) = match via {
            Via::Talk(_) => (None, None),
            Via::Portal => match portal::check(&self.host.policy(), identified, service, msg) {
                Verdict::Forward { args, file } => (args, file),
                Verdict::Deny(why) => {
                    self.host.log(&format!(
                        "dbus denied {}.{member} on {path} for {}: {why}",
                        interface.unwrap_or("?"),
                        client.name
                    ));
                    self.reply_error(via, msg, "org.freedesktop.DBus.Error.AccessDenied", &why);
                    return Ok(());
                }
                Verdict::Missing(why) => {
                    self.reply_error(via, msg, "org.freedesktop.DBus.Error.UnknownInterface", &why);
                    return Ok(());
                }
                Verdict::Introspect => {
                    if expects_reply(msg) {
                        block_on(self.private.reply(&h, &portal::UNIDENTIFIED_INTROSPECTION))?;
                    }
                    return Ok(());
                }
            },
        };
        let (rewritten_path, args) = if via == Via::Portal {
            (
                portal::swap_sender(path, &client.private_seg, &client.host_seg),
                portal::rewrite_body(msg, args, &client.private_seg, &client.host_seg)?,
            )
        } else {
            (None, args)
        };
        let path = rewritten_path.as_deref().unwrap_or(path);
        let mut builder = Message::method_call(path, member).destination(dest.as_str());
        if let Some(i) = interface {
            builder = builder.interface(i);
        }
        let expects = expects_reply(msg);
        let closes = via == Via::Portal
            && interface == Some(REQUEST)
            && member == "Close"
            && msg.body().signature() == &Signature::Unit;
        let out = if closes && !expects {
            // The host's Close reply orders retirement after any preceding Response.
            let flags = h.primary().flags() - Flags::NO_REPLY_EXPECTED;
            builder
                .endian(h.primary().endian_sig().into())
                .with_flags(flags)
                .build(&())?
        } else {
            connection::relay(builder, msg, args)?
        };
        let serial = out.primary_header().serial_num();
        // Install reply routing before the send so an immediate reply can
        // find it, and release the lock so departure can interrupt the send.
        if expects || closes {
            client.requests.lock().unwrap().pending.insert(
                serial,
                Pending {
                    caller_serial: expects.then(|| h.primary().serial_num()),
                    file,
                    via,
                    opens: via == Via::Portal && interface == Some(portal::OPEN_URI_IFACE),
                    closes: closes.then(|| path.to_owned()),
                },
            );
        }
        if let Err(e) = block_on(client.host.send(&out)) {
            let removed = client.requests.lock().unwrap().pending.remove(&serial);
            client.close_if_done();
            if !expects || removed.is_some() {
                return Err(e.into());
            }
        }
        Ok(())
    }

    fn client(self: &Arc<Self>, sender: &str) -> Result<Arc<Client>> {
        if let Some(c) = self.clients.lock().unwrap().active.get(sender) {
            return Ok(c.clone());
        }
        let _creating = self.creating.lock().unwrap();
        if let Some(c) = self.clients.lock().unwrap().active.get(sender) {
            return Ok(c.clone());
        }
        let socket = UnixStream::from(self.host.connect_host().context("open host bus socket")?);
        self.clients.lock().unwrap().opening = Some((sender.into(), socket.try_clone()?));
        let result = self.connect_client(sender, socket);
        let mut clients = self.clients.lock().unwrap();
        clients.opening.take();
        let (client, incoming) = result?;
        clients.active.insert(sender.into(), client.clone());
        drop(clients);
        let gw = self.clone();
        let c = client.clone();
        if let Err(e) = std::thread::Builder::new()
            .name("dbus-host".into())
            .spawn(move || gw.serve_host(&c, incoming))
        {
            self.clients.lock().unwrap().active.remove(sender);
            client.close();
            return Err(e.into());
        }
        Ok(client)
    }

    fn connect_client(&self, sender: &str, socket: UnixStream) -> Result<(Arc<Client>, Incoming)> {
        // The departure watcher can interrupt setup from this point. A
        // departure that preceded setup is already visible on the bus.
        let on_bus = self
            .control_call("NameHasOwner", sender)?
            .body()
            .deserialize::<bool>()?;
        if !on_bus {
            bail!("{sender} has left the sandbox bus");
        }
        let mut incoming = Incoming::connect(socket.try_clone()?).context("connect to host bus")?;
        let mut state = PortalState::default();
        if let Some(app_id) = self.identity(sender) {
            // The portal identifies this connection on its first call.
            match incoming.call(register(&app_id)?) {
                Ok(reply) => {
                    state.owner = reply.header().sender().map(|n| n.as_str().to_owned());
                    state.app_id = Some(app_id);
                }
                Err(e) => self.host.log(&format!(
                    "dbus gateway: registering {app_id} with the host portal failed ({e}); {sender} gets the portals that need no identity"
                )),
            }
        }
        let mut owners = HashMap::new();
        for name in GATEWAY_NAMES {
            incoming.bus_call("AddMatch", &format!("type='signal',sender='{name}'"))?;
            incoming.bus_call("AddMatch", &format!(
                "type='signal',sender='org.freedesktop.DBus',interface='org.freedesktop.DBus',member='NameOwnerChanged',arg0='{name}'"
            ))?;
            // Subscribe before taking the snapshot so an activation or exit
            // between the two cannot leave the gateway with a stale owner.
            owners.insert(name, ServiceOwner::lookup(&mut incoming, name)?);
        }
        let unique = incoming.conn.unique_name().context("host bus did not assign a name")?;
        let client = Arc::new(Client {
            name: sender.into(),
            private_seg: portal::escape_unique(sender),
            host_seg: portal::escape_unique(unique.as_str()),
            host: incoming.conn.clone(),
            socket,
            requests: Mutex::default(),
            gone: AtomicBool::new(false),
            owners: Mutex::new(owners),
            portal: Mutex::new(state),
        });
        Ok((client, incoming))
    }

    fn control_call(&self, member: &str, name: &str) -> zbus::Result<Message> {
        let reply = block_on(
            self.control
                .call_method(Some(BUS_NAME), BUS_PATH, Some(BUS_NAME), member, &name),
        )?;
        if !reply.header().sender().is_some_and(|s| s.as_str() == BUS_NAME) {
            return Err(zbus::Error::InvalidReply);
        }
        reply.body().validate()?;
        Ok(reply)
    }

    fn identity(&self, sender: &str) -> Option<String> {
        let reply = self.control_call("GetConnectionCredentials", sender).ok()?;
        let creds: ConnectionCredentials = reply.body().deserialize().ok()?;
        self.host.identity(creds.into_process_fd()?.into())
    }

    fn registered(&self, client: &Client, owner: Option<&str>) {
        {
            let mut state = client.portal.lock().unwrap();
            state.registering = None;
            state.draining = true;
            state.owner = owner.map(str::to_owned);
            if owner.is_none()
                && let Some(app_id) = state.app_id.take()
            {
                self.host.log(&format!(
                    "dbus gateway: registering {app_id} again with the host portal failed; {} gets the portals that need no identity",
                    client.name
                ));
            }
        }
        loop {
            let msg = {
                let mut state = client.portal.lock().unwrap();
                if state.registering.is_some() {
                    return;
                }
                let Some(msg) = state.held.pop_front() else {
                    state.draining = false;
                    return;
                };
                msg
            };
            if let Err(e) = self.forward(client, &msg, Via::Portal, portal::PORTAL_NAME, true) {
                self.host.log(&format!("dbus gateway: {e:#}"));
                self.reply_error(Via::Portal, &msg, FAILED, &format!("{e:#}"));
            }
        }
    }

    fn serve_host(&self, client: &Client, incoming: Incoming) {
        for msg in incoming.messages() {
            let msg = match msg {
                Ok(msg) => msg,
                Err(e) => {
                    if !client.gone.load(Ordering::Acquire) {
                        self.host.log(&format!("dbus gateway: host connection stopped: {e}"));
                    }
                    break;
                }
            };
            let h = msg.header();
            let validation = msg.body().validate();
            if let Err(e) = &validation {
                self.host.log(&format!("dbus gateway: skipped a host message: {e}"));
            }
            let r = match msg.message_type() {
                Type::MethodReturn | Type::Error => {
                    let serial = h.reply_serial().expect("zbus validates reply headers");
                    if client.portal.lock().unwrap().registering == Some(serial) {
                        let owner = h
                            .sender()
                            .filter(|_| validation.is_ok() && msg.message_type() == Type::MethodReturn);
                        self.registered(client, owner.map(|n| n.as_str()));
                        Ok(())
                    } else {
                        self.relay_reply(client, serial, &msg, validation.is_ok())
                    }
                }
                _ if validation.is_err() => continue,
                Type::Signal if h.sender().is_some_and(|n| n.as_str() == BUS_NAME) => {
                    if let Some((name, old, new)) = owner_change(&msg) {
                        let mut owners = client.owners.lock().unwrap();
                        let Some(owner) = owners.get_mut(name.as_str()) else {
                            continue;
                        };
                        if msg.recv_position() <= owner.snapshot {
                            continue;
                        }
                        owner.unique = (!new.is_empty()).then_some(new);
                        drop(owners);
                        if name == portal::PORTAL_NAME && !old.is_empty() {
                            self.end_requests(client);
                            client.close_if_done();
                        }
                    }
                    Ok(())
                }
                Type::Signal => self.relay_signal(client, &msg),
                Type::MethodCall => {
                    if expects_reply(&msg) {
                        let _ = block_on(client.host.reply_error(
                            &h,
                            "org.freedesktop.DBus.Error.UnknownMethod",
                            &"not supported",
                        ));
                    }
                    Ok(())
                }
            };
            if let Err(e) = r {
                self.host.log(&format!("dbus gateway: {e:#}"));
            }
        }
        client.close();
        self.clients.lock().unwrap().active.remove(&client.name);
        let pending = std::mem::take(&mut client.requests.lock().unwrap().pending);
        let held = {
            let mut state = client.portal.lock().unwrap();
            state.closed = true;
            std::mem::take(&mut state.held)
        };
        if !client.gone.load(Ordering::Acquire) {
            for p in pending.into_values() {
                let _ = self.error_for_call(client, &p, NO_REPLY, "the host bus connection closed");
            }
            for msg in held {
                self.reply_error(Via::Portal, &msg, NO_REPLY, "the host bus connection closed");
            }
        }
        self.end_requests(client);
    }

    fn error_for_call(&self, client: &Client, p: &Pending, name: &str, text: &str) -> Result<()> {
        if let Some(serial) = p.caller_serial {
            let out = Message::error_for_serial(client.name.as_str(), serial, name).build(&text)?;
            block_on(self.conn(p.via).send(&out))?;
        }
        Ok(())
    }

    fn relay_reply(&self, client: &Client, serial: NonZeroU32, msg: &Message, valid: bool) -> Result<()> {
        let mut r = client.requests.lock().unwrap();
        let Some(p) = r.pending.remove(&serial) else {
            return Ok(());
        };
        let mut stale_handle = false;
        let mut tracked = None;
        let body = msg.body();
        if valid && msg.message_type() == Type::MethodReturn {
            if (p.opens || p.file.is_some())
                && let Ok(handle) = body.deserialize::<ObjectPath<'_>>()
            {
                if client.owners.lock().unwrap()[portal::PORTAL_NAME].sent(msg) {
                    if let Some(kind) = p.file {
                        r.files.insert(handle.as_str().into(), kind);
                    }
                    if p.opens {
                        r.open.insert(handle.as_str().into());
                    }
                    tracked = Some(handle);
                } else {
                    stale_handle = true;
                }
            } else if let Some(path) = &p.closes
                && body.signature() == &Signature::Unit
                && client.owners.lock().unwrap()[portal::PORTAL_NAME].sent(msg)
            {
                r.retire(path);
            }
        }
        drop(r);
        if client.gone.load(Ordering::Acquire) {
            client.close_if_done();
            return Ok(());
        }
        let Some(caller_serial) = p.caller_serial else {
            return Ok(());
        };
        if stale_handle {
            return self.error_for_call(
                client,
                &p,
                FAILED,
                "the host portal changed before returning the request",
            );
        }
        let result = (|| -> Result<()> {
            if !valid {
                bail!("undecodable host reply");
            }
            let h = msg.header();
            let builder = match msg.message_type() {
                Type::Error => Message::error(&h, h.error_name().context("host error has no name")?),
                _ => Message::method_return(&h),
            }
            .reply_serial(Some(caller_serial))
            .destination(client.name.as_str());
            let args = if p.via == Via::Portal {
                portal::rewrite_body(msg, None, &client.host_seg, &client.private_seg)?
            } else {
                None
            };
            let out = connection::relay(builder, msg, args)?;
            // The private bus accepts the reply from the connection that was called.
            block_on(self.conn(p.via).send(&out))?;
            Ok(())
        })();
        if let Err(e) = &result {
            if let Some(handle) = tracked {
                client.requests.lock().unwrap().retire(handle.as_str());
                client.close_if_done();
            }
            let _ = self.error_for_call(client, &p, FAILED, &format!("{e:#}"));
        }
        result
    }

    fn end_requests(&self, client: &Client) {
        let ended = {
            let mut r = client.requests.lock().unwrap();
            let mut ended = std::mem::take(&mut r.open);
            ended.extend(r.files.drain().map(|(path, _)| path));
            ended
        };
        if client.gone.load(Ordering::Acquire) {
            return;
        }
        for path in ended {
            let path = portal::swap_sender(&path, &client.host_seg, &client.private_seg).unwrap_or(path);
            let out = Message::signal(path.as_str(), REQUEST, "Response")
                .destination(client.name.as_str())
                .build(&(2u32, HashMap::<&str, Variant<'_>>::new()));
            if let Ok(msg) = out {
                let _ = block_on(self.private.send(&msg));
            }
        }
    }

    fn relay_signal(&self, client: &Client, msg: &Message) -> Result<()> {
        let h = msg.header();
        let path = h.path().context("signal without path")?.as_str();
        let iface = h.interface().context("signal without interface")?.as_str();
        let member = h.member().context("signal without member")?.as_str();
        let Some(service) = portal::signal_service(path, iface) else {
            return Ok(());
        };
        if !client.owners.lock().unwrap()[service].sent(msg) {
            return Ok(());
        }
        let file = if iface == REQUEST && member == "Response" {
            client.requests.lock().unwrap().retire(path)
        } else {
            None
        };
        if client.gone.load(Ordering::Acquire) {
            client.close_if_done();
            return Ok(());
        }
        let args = match file {
            Some(kind) => map_file_results(self.host.as_ref(), msg, kind)?,
            None => None,
        };
        let args = portal::rewrite_body(msg, args, &client.host_seg, &client.private_seg)?;
        let rewritten = portal::swap_sender(path, &client.host_seg, &client.private_seg);
        let builder =
            Message::signal(rewritten.as_deref().unwrap_or(path), iface, member).destination(client.name.as_str());
        let out = connection::relay(builder, msg, args)?;
        block_on(self.private.send(&out))?;
        Ok(())
    }
}

fn register(app_id: &str) -> zbus::Result<Message> {
    Message::method_call(portal::PORTAL_PATH, "Register")
        .interface(portal::REGISTRY_IFACE)
        .destination(portal::PORTAL_NAME)
        .build(&(app_id, HashMap::<&str, Variant<'_>>::new()))
}

fn expects_reply(msg: &Message) -> bool {
    msg.message_type() == Type::MethodCall && !msg.primary_header().flags().contains(Flags::NO_REPLY_EXPECTED)
}

fn owner_change(msg: &Message) -> Option<(String, String, String)> {
    let h = msg.header();
    if msg.message_type() != Type::Signal
        || h.sender()?.as_str() != BUS_NAME
        || h.interface()?.as_str() != BUS_NAME
        || h.member()?.as_str() != "NameOwnerChanged"
        || h.path()?.as_str() != BUS_PATH
    {
        return None;
    }
    msg.body().deserialize().ok()
}

/// Replaces the file URIs in a successful chooser or screenshot response.
fn map_file_results(host: &dyn Host, msg: &Message, kind: FileRequest) -> Result<Option<Structure<'static>>> {
    let (code, mut results): (u32, HashMap<String, OwnedVariant>) = msg.body().deserialize()?;
    if code != 0 {
        return Ok(None);
    }
    let expose = |uri: &str| {
        let path = portal::uri_to_path(uri)?;
        match host.expose(&path, kind == FileRequest::Save) {
            Ok(path) => Some(portal::path_to_uri(&path)),
            Err(e) => {
                host.log(&format!("dbus gateway: expose {}: {e:#}", path.display()));
                None
            }
        }
    };
    if kind == FileRequest::Screenshot {
        if let Some(uri) = results.remove("uri")
            && let Some(mapped) = <&str>::try_from(&uri).ok().and_then(expose)
        {
            results.insert("uri".into(), Variant::from(mapped).try_into_owned()?);
        }
    } else if let Some(uris) = results.remove("uris") {
        let mapped: Vec<_> = Vec::<String>::try_from(uris)
            .unwrap_or_default()
            .iter()
            .filter_map(|uri| expose(uri))
            .collect();
        results.insert("uris".into(), Variant::from(mapped).try_into_owned()?);
    }
    Ok(Some((code, results).into()))
}

/// The host bus address: `PSBOX_HOST_BUS`, else the session bus.
pub fn host_bus_address() -> io::Result<String> {
    for var in ["PSBOX_HOST_BUS", "DBUS_SESSION_BUS_ADDRESS"] {
        if let Ok(v) = std::env::var(var)
            && !v.is_empty()
        {
            return Ok(v);
        }
    }
    let rt = std::env::var("XDG_RUNTIME_DIR").map_err(|_| io::Error::other("no session bus address"))?;
    Ok(format!("unix:path={rt}/bus"))
}

#[cfg(test)]
mod tests {
    use super::*;

    struct FakeHost;

    impl Host for FakeHost {
        fn identity(&self, _: OwnedFd) -> Option<String> {
            None
        }
        fn policy(&self) -> Policy {
            Policy::default()
        }
        fn connect_host(&self) -> io::Result<OwnedFd> {
            Err(io::ErrorKind::Unsupported.into())
        }
        fn expose(&self, host_path: &Path, create: bool) -> Result<PathBuf> {
            if host_path.starts_with("/forbidden") {
                bail!("access denied");
            }
            let dir = if create { "/sandbox/save" } else { "/sandbox/open" };
            Ok(Path::new(dir).join(host_path.file_name().unwrap()))
        }
        fn log(&self, _: &str) {}
    }

    fn response(code: u32, key: &str, value: Variant<'_>) -> Message {
        Message::signal("/request", REQUEST, "Response")
            .build(&(code, HashMap::from([(key, value), ("other", Variant::from(23u32))])))
            .unwrap()
    }

    fn mapped(msg: &Message, kind: FileRequest) -> HashMap<String, OwnedVariant> {
        let args = map_file_results(&FakeHost, msg, kind).unwrap().unwrap();
        let out = Message::signal("/request", REQUEST, "Response").build(&args).unwrap();
        let (code, results): (u32, HashMap<String, OwnedVariant>) = out.body().deserialize().unwrap();
        assert_eq!(code, 0);
        assert_eq!(u32::try_from(&results["other"]).unwrap(), 23);
        results
    }

    #[test]
    fn maps_chosen_files_and_preserves_path_bytes() {
        let uris = vec![
            "file:///home/u/My%20Notes.txt",
            "file://localhost/home/u/a%FF%23%25.txt",
            "file:///forbidden/x",
            "https://not-a-file",
            "file://remote/home/u/secret.txt",
            "file:///home/u/%2E%2E/secret.txt",
            "file:///home/u/a%2Fb",
            "file:///home/u/a?query",
        ];
        let msg = response(0, "uris", Variant::from(uris));
        let mut open = mapped(&msg, FileRequest::Open);
        assert_eq!(
            Vec::<String>::try_from(open.remove("uris").unwrap()).unwrap(),
            [
                "file:///sandbox/open/My%20Notes.txt",
                "file:///sandbox/open/a%FF%23%25.txt"
            ]
        );
        let msg = response(0, "uris", Variant::from(vec!["file:/home/u/a%FF%23%25.txt"]));
        let mut saved = mapped(&msg, FileRequest::Save);
        assert_eq!(
            Vec::<String>::try_from(saved.remove("uris").unwrap()).unwrap(),
            ["file:///sandbox/save/a%FF%23%25.txt"]
        );
    }

    #[test]
    fn screenshots_are_exposed_or_withheld() {
        let shot = |uri: &str| mapped(&response(0, "uri", Variant::from(uri)), FileRequest::Screenshot);
        assert_eq!(
            <&str>::try_from(&shot("file:///home/u/Pictures/shot.png")["uri"]).unwrap(),
            "file:///sandbox/open/shot.png"
        );
        assert!(!shot("file:///forbidden/shot.png").contains_key("uri"));
        assert!(!shot("file:///home/u/shot.png#fragment").contains_key("uri"));
    }

    #[test]
    fn leaves_cancelled_responses_alone() {
        let msg = response(1, "uris", Variant::from(vec!["file:///home/u/a"]));
        assert!(map_file_results(&FakeHost, &msg, FileRequest::Open).unwrap().is_none());
    }

    #[test]
    fn relays_big_endian_arguments_flags_and_descriptors() {
        use std::io::{Read, Write};
        use zbus::wire::Endian;

        let (read, mut write) = UnixStream::pair().unwrap();
        let flags = Flags::NO_REPLY_EXPECTED | Flags::NO_AUTO_START | Flags::ALLOW_INTERACTIVE_AUTH;
        let call = Message::method_call("/test", "Read")
            .endian(Endian::Big)
            .with_flags(flags)
            .build(&(0xaabb_ccddu32, zbus::Fd::from(&read)))
            .unwrap();
        let out = connection::relay(Message::method_call("/test", "Read"), &call, None).unwrap();
        assert_ne!(out.primary_header().serial_num(), call.primary_header().serial_num());
        assert_eq!(out.primary_header().flags(), flags);
        assert_eq!(out.primary_header().endian_sig(), zbus::message::EndianSig::Big);
        assert_eq!(out.body().data().bytes(), call.body().data().bytes());
        let (n, fd): (u32, zbus::OwnedFd) = out.body().deserialize().unwrap();
        drop((call, out, read));
        write.write_all(b"ok").unwrap();
        let mut bytes = [0; 2];
        UnixStream::from(OwnedFd::from(fd)).read_exact(&mut bytes).unwrap();
        assert_eq!(&bytes, b"ok");
        assert_eq!(n, 0xaabb_ccdd);
    }

    #[test]
    fn only_the_bus_reports_owner_changes() {
        let change = |sender: &str| {
            Message::signal(BUS_PATH, BUS_NAME, "NameOwnerChanged")
                .sender(sender)
                .build(&(portal::PORTAL_NAME, ":1.40", ":1.41"))
                .unwrap()
        };
        assert_eq!(
            owner_change(&change(BUS_NAME)),
            Some((portal::PORTAL_NAME.into(), ":1.40".into(), ":1.41".into()))
        );
        assert_eq!(owner_change(&change(":1.99")), None);
    }
}

#[cfg(test)]
mod integration;
