//! Bus setup and message forwarding on the gateway's connections.

use std::os::fd::AsFd;
use std::os::unix::net::UnixStream;

use anyhow::{Context, Result, bail};
use zbus::export::ordered_stream::OrderedStreamExt;
use zbus::fdo::{RequestNameFlags, RequestNameReply};
use zbus::message::{Builder, Flags, Type};
use zbus::{Connection, Message, MessageStream, Structure, block_on};

pub(super) const BUS_NAME: &str = "org.freedesktop.DBus";
pub(super) const BUS_PATH: &str = "/org/freedesktop/DBus";

pub(super) struct Incoming {
    pub conn: Connection,
    stream: MessageStream,
    backlog: Vec<Message>,
}

impl Incoming {
    pub fn connect(socket: UnixStream) -> Result<Self> {
        let stream = block_on(zbus::connection::Builder::unix_stream(socket).build_message_stream())?;
        Ok(Self {
            conn: Connection::from(&stream),
            stream,
            backlog: Vec::new(),
        })
    }

    pub fn call(&mut self, call: Message) -> Result<Message> {
        let reply = self.call_raw(call)?;
        if reply.message_type() == Type::Error {
            return Err(zbus::Error::from(reply).into());
        }
        Ok(reply)
    }

    /// Drains the stream while waiting for a setup reply. Calls and signals
    /// arriving during setup go to the serving loop in their original order.
    pub fn call_raw(&mut self, call: Message) -> Result<Message> {
        let serial = call.primary_header().serial_num();
        let to_bus = call.header().destination().is_some_and(|n| n.as_str() == BUS_NAME);
        block_on(self.conn.send(&call))?;
        while let Some(reply) = block_on(self.stream.next()) {
            let reply = reply?;
            match reply.message_type() {
                Type::MethodReturn | Type::Error
                    if reply.header().reply_serial() == Some(serial)
                        && (!to_bus || reply.header().sender().is_some_and(|s| s.as_str() == BUS_NAME)) =>
                {
                    reply.body().validate()?;
                    return Ok(reply);
                }
                Type::MethodCall | Type::Signal => self.backlog.push(reply),
                _ => {}
            }
        }
        bail!("bus closed the connection")
    }

    pub fn bus_call(&mut self, member: &str, body: &str) -> Result<Message> {
        self.call(bus_method(member).build(&body)?)
    }

    pub fn own(&mut self, name: &str) -> Result<()> {
        let call = bus_method("RequestName").build(&(name, RequestNameFlags::DO_NOT_QUEUE))?;
        let reply = self.call(call)?;
        if reply.body().deserialize::<RequestNameReply>()? != RequestNameReply::PrimaryOwner {
            bail!("could not own {name} on the sandbox bus");
        }
        Ok(())
    }

    pub fn messages(self) -> impl Iterator<Item = zbus::Result<Message>> {
        let mut stream = self.stream;
        self.backlog
            .into_iter()
            .map(Ok)
            .chain(std::iter::from_fn(move || block_on(stream.next())))
    }
}

pub(super) fn bus_method(member: &str) -> Builder<'_> {
    Message::method_call(BUS_PATH, member)
        .interface(BUS_NAME)
        .destination(BUS_NAME)
}

/// Copies a validated body to a new header, retaining its descriptor indexes
/// and byte order. A policy rewrite supplies the replacement arguments.
pub(super) fn relay(builder: Builder<'_>, msg: &Message, args: Option<Structure<'_>>) -> Result<Message> {
    let h = msg.primary_header();
    let mut flags = h.flags();
    // zbus accepts NO_REPLY_EXPECTED only on calls. Other message types
    // never expect a reply, regardless of the incoming bit.
    if msg.message_type() != Type::MethodCall {
        flags.remove(Flags::NO_REPLY_EXPECTED);
    }
    let builder = builder.endian(h.endian_sig().into()).with_flags(flags);
    if let Some(args) = args {
        return Ok(builder.build(&args)?);
    }
    let body = msg.body();
    let fds = msg
        .data()
        .fds()
        .iter()
        .map(|fd| fd.as_fd().try_clone_to_owned().map(zbus::OwnedFd::from))
        .collect::<std::io::Result<_>>()
        .context("duplicate forwarded descriptors")?;
    // SAFETY: Both receive loops validate the body. Its bytes, signature,
    // endianness, and ordered descriptor list are copied together.
    Ok(unsafe { builder.build_raw_body(body.data().bytes(), body.signature().clone(), fds)? })
}
