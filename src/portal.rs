//! What the D-Bus gateway forwards to the host, and how forwarded messages
//! are rewritten. Everything here is pure so it can be tested directly.
//!
//! The host's portal treats psbox as an unsandboxed host application, so the
//! gateway is the place that keeps portal access sandbox-appropriate: only
//! listed interfaces pass, interfaces that could run host commands or act
//! silently are refused or forced interactive, and host file paths are
//! never handed to the sandbox as-is.
//!
//! A connection without a portal identity (see `identity.rs`) reaches only
//! the portals that need none: settings, opening links, realtime
//! priority, inhibiting, and the monitors. To it the others, the file
//! chooser among them, do not exist, so toolkits use their own dialogs.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use zbus::message::Body;
use zbus::{
    Array, Dict, Fd, Message, ObjectPath, OwnedFd, OwnedObjectPath, OwnedVariant, Signature, Structure, Type, Variant,
};

pub const PORTAL_NAME: &str = "org.freedesktop.portal.Desktop";
pub const PORTAL_PATH: &str = "/org/freedesktop/portal/desktop";
pub const NOTIFICATIONS_NAME: &str = "org.freedesktop.Notifications";
pub const NOTIFICATIONS_PATH: &str = "/org/freedesktop/Notifications";
pub const REGISTRY_IFACE: &str = "org.freedesktop.host.portal.Registry";
pub const OPEN_URI_IFACE: &str = "org.freedesktop.portal.OpenURI";

/// Names the gateway owns on the sandbox bus.
pub const GATEWAY_NAMES: [&str; 2] = [PORTAL_NAME, NOTIFICATIONS_NAME];

const REQUEST_PREFIX: &str = "/org/freedesktop/portal/desktop/request/";
const SESSION_PREFIX: &str = "/org/freedesktop/portal/desktop/session/";

/// The portal interfaces the gateway forwards and the methods of each it
/// passes on, from xdg-desktop-portal's interface definitions. Any other
/// method, including one a later portal version adds, is refused.
const METHODS: [(&str, &[&str]); 19] = [
    ("org.freedesktop.portal.Account", &["GetUserInformation"]),
    ("org.freedesktop.portal.Email", &["ComposeEmail"]),
    (
        "org.freedesktop.portal.FileChooser",
        &["OpenFile", "SaveFile", "SaveFiles"],
    ),
    (
        "org.freedesktop.portal.GlobalShortcuts",
        &["CreateSession", "BindShortcuts", "ListShortcuts", "ConfigureShortcuts"],
    ),
    (
        "org.freedesktop.portal.Inhibit",
        &["Inhibit", "CreateMonitor", "QueryEndResponse"],
    ),
    ("org.freedesktop.portal.MemoryMonitor", &[]),
    (
        "org.freedesktop.portal.NetworkMonitor",
        &["GetAvailable", "GetMetered", "GetConnectivity", "GetStatus", "CanReach"],
    ),
    (
        "org.freedesktop.portal.Notification",
        &["AddNotification", "RemoveNotification"],
    ),
    ("org.freedesktop.portal.PowerProfileMonitor", &[]),
    ("org.freedesktop.portal.Print", &["PreparePrint", "Print"]),
    ("org.freedesktop.portal.ProxyResolver", &["Lookup"]),
    ("org.freedesktop.portal.Secret", &["RetrieveSecret"]),
    ("org.freedesktop.portal.Settings", &["ReadAll", "Read", "ReadOne"]),
    ("org.freedesktop.portal.Trash", &["TrashFile"]),
    (
        "org.freedesktop.portal.OpenURI",
        &["OpenURI", "OpenFile", "OpenDirectory", "SchemeSupported"],
    ),
    ("org.freedesktop.portal.Screenshot", &["Screenshot", "PickColor"]),
    (
        "org.freedesktop.portal.ScreenCast",
        &["CreateSession", "SelectSources", "Start", "OpenPipeWireRemote"],
    ),
    ("org.freedesktop.portal.Camera", &["AccessCamera", "OpenPipeWireRemote"]),
    (
        "org.freedesktop.portal.Realtime",
        &["MakeThreadRealtimeWithPID", "MakeThreadHighPriorityWithPID"],
    ),
];

/// The portals a connection without a portal identity reaches, and their
/// forwarded methods.
const UNIDENTIFIED: [(&str, &[&str]); 7] = [
    ("org.freedesktop.portal.Settings", &["ReadAll", "Read", "ReadOne"]),
    ("org.freedesktop.portal.OpenURI", &["OpenURI", "SchemeSupported"]),
    (
        "org.freedesktop.portal.Realtime",
        &["MakeThreadRealtimeWithPID", "MakeThreadHighPriorityWithPID"],
    ),
    (
        "org.freedesktop.portal.Inhibit",
        &["Inhibit", "CreateMonitor", "QueryEndResponse"],
    ),
    (
        "org.freedesktop.portal.NetworkMonitor",
        &["GetAvailable", "GetMetered", "GetConnectivity", "GetStatus", "CanReach"],
    ),
    ("org.freedesktop.portal.MemoryMonitor", &[]),
    ("org.freedesktop.portal.PowerProfileMonitor", &[]),
];

/// The portal object as a connection without a portal identity sees it.
pub const UNIDENTIFIED_INTROSPECTION: &str = include_str!("assets/portal-unidentified.xml");

/// The methods of `org.freedesktop.Notifications` that are forwarded.
const NOTIFICATIONS_METHODS: [&str; 4] = ["Notify", "CloseNotification", "GetCapabilities", "GetServerInformation"];

/// Whether `name` may be D-Bus activated inside the sandbox. Portals belong
/// to the host (through the gateway); started inside, they would act on the
/// sandbox's view instead. systemd's session-bus stub only fails there.
pub fn activation_allowed(name: &str) -> bool {
    !GATEWAY_NAMES.contains(&name)
        && name != "org.freedesktop.systemd1"
        && !name.starts_with("org.freedesktop.portal.")
        && !name.starts_with("org.freedesktop.impl.portal.")
}

#[derive(Debug, Clone)]
pub struct Policy {
    /// Allow the Camera portal (the `camera` device class).
    pub camera: bool,
    /// Allow the Realtime portal (the `audio` device class).
    pub realtime: bool,
    /// URI schemes `OpenURI.OpenURI` may open on the host.
    pub uri_schemes: Vec<String>,
}

impl Default for Policy {
    fn default() -> Self {
        Self {
            camera: false,
            realtime: false,
            uri_schemes: vec!["http".into(), "https".into(), "mailto".into()],
        }
    }
}

/// The gateway service a call is for. GDBus proxies address the owner's
/// unique name instead of the well-known name, so calls to the gateway's own
/// unique name are attributed by object path.
pub fn service_for(dest: &str, gateway_unique: &str, path: &str) -> Option<&'static str> {
    if let Some(name) = GATEWAY_NAMES.iter().find(|n| **n == dest) {
        return Some(name);
    }
    if dest != gateway_unique {
        return None;
    }
    if path == PORTAL_PATH || path.starts_with(REQUEST_PREFIX) || path.starts_with(SESSION_PREFIX) {
        Some(PORTAL_NAME)
    } else if path == NOTIFICATIONS_PATH {
        Some(NOTIFICATIONS_NAME)
    } else {
        None
    }
}

/// The service whose owner may send signals on this object and interface.
pub fn signal_service(path: &str, iface: &str) -> Option<&'static str> {
    let properties = iface == "org.freedesktop.DBus.Properties";
    if path == NOTIFICATIONS_PATH && (properties || iface == NOTIFICATIONS_NAME) {
        Some(NOTIFICATIONS_NAME)
    } else if path
        .strip_prefix(PORTAL_PATH)
        .is_some_and(|suffix| suffix.is_empty() || suffix.starts_with('/'))
        && (properties || iface.starts_with("org.freedesktop.portal."))
    {
        Some(PORTAL_NAME)
    } else {
        None
    }
}

/// The kind of file-chooser request, for mapping its results.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileRequest {
    Open,
    Save,
    /// A screenshot: the response's single `uri` is the new image.
    Screenshot,
}

#[derive(Debug, PartialEq)]
pub enum Verdict {
    /// Forward, with these replacement arguments when present.
    Forward {
        args: Option<Structure<'static>>,
        file: Option<FileRequest>,
    },
    Deny(String),
    /// Answer as if the interface did not exist.
    Missing(String),
    /// Answer an introspection with [`UNIDENTIFIED_INTROSPECTION`].
    Introspect,
}

fn forward() -> Verdict {
    Verdict::Forward { args: None, file: None }
}

fn replace(args: impl Into<Structure<'static>>, file: Option<FileRequest>) -> Verdict {
    Verdict::Forward {
        args: Some(args.into()),
        file,
    }
}

fn deny(why: impl Into<String>) -> Verdict {
    Verdict::Deny(why.into())
}

fn introspection(iface: &str) -> bool {
    iface == "org.freedesktop.DBus.Introspectable" || iface == "org.freedesktop.DBus.Peer"
}

/// Decides what to do with a method call addressed to a gateway name, on a
/// connection with a portal identity (`identified`) or without.
pub fn check(policy: &Policy, identified: bool, dest: &str, msg: &Message) -> Verdict {
    let body = msg.body();
    if body.validate().is_err() {
        return deny("malformed arguments");
    }
    let header = msg.header();
    let path = header.path().map(|p| p.as_str()).unwrap_or_default();
    let iface = header.interface().map(|i| i.as_str()).unwrap_or_default();
    let member = header.member().map(|m| m.as_str()).unwrap_or_default();
    match dest {
        PORTAL_NAME if path == PORTAL_PATH => check_portal(policy, identified, &body, iface, member),
        PORTAL_NAME if path.starts_with(REQUEST_PREFIX) => match (iface, member) {
            ("org.freedesktop.portal.Request", "Close") => forward(),
            _ => deny("only org.freedesktop.portal.Request.Close on request objects"),
        },
        PORTAL_NAME if path.starts_with(SESSION_PREFIX) => match (iface, member) {
            ("org.freedesktop.portal.Session", "Close") => forward(),
            ("org.freedesktop.DBus.Properties", "Get" | "GetAll") => forward(),
            _ => deny("only org.freedesktop.portal.Session.Close on session objects"),
        },
        NOTIFICATIONS_NAME if path == NOTIFICATIONS_PATH => match iface {
            "org.freedesktop.Notifications" if member == "Notify" => strip_notify_paths(&body),
            "org.freedesktop.Notifications" if NOTIFICATIONS_METHODS.contains(&member) => forward(),
            "org.freedesktop.DBus.Properties" if member == "Get" || member == "GetAll" => forward(),
            i if introspection(i) => forward(),
            _ => deny("interface not allowed"),
        },
        _ => deny("object not allowed"),
    }
}

/// The forwarded methods of `iface` under `policy`, or `None` when the
/// interface is not forwarded at all.
fn portal_methods(policy: &Policy, identified: bool, iface: &str) -> Option<&'static [&'static str]> {
    let gated = match iface {
        "org.freedesktop.portal.Camera" => policy.camera,
        "org.freedesktop.portal.Realtime" => policy.realtime,
        _ => true,
    };
    let list: &[(&str, &[&str])] = if identified { &METHODS } else { &UNIDENTIFIED };
    list.iter()
        .find(|(name, _)| *name == iface)
        .filter(|_| gated)
        .map(|(_, methods)| *methods)
}

type Options = BTreeMap<String, OwnedVariant>;

fn arguments<'a, T: Type + serde::Deserialize<'a>>(body: &'a Body) -> zbus::Result<T> {
    // The wire signature must specify separate arguments, not a single struct.
    if body.signature() != T::SIGNATURE {
        return Err(zbus::Error::IncorrectType);
    }
    body.deserialize()
}

fn check_portal(policy: &Policy, identified: bool, body: &Body, iface: &str, member: &str) -> Verdict {
    if iface == "org.freedesktop.DBus.Introspectable" && !identified {
        return Verdict::Introspect;
    }
    if introspection(iface) {
        return forward();
    }
    if iface == "org.freedesktop.DBus.Properties" {
        let target = match member {
            "Get" => arguments::<(&str, &str)>(body).map(|(target, _)| target).ok(),
            "GetAll" => arguments::<&str>(body).ok(),
            _ => None,
        };
        return match target {
            Some(t) if portal_methods(policy, identified, t).is_some() => forward(),
            Some(t) if !identified => Verdict::Missing(format!("no interface {t}")),
            _ => deny("property access not allowed"),
        };
    }
    match portal_methods(policy, identified, iface) {
        None if !identified => return Verdict::Missing(format!("no interface {iface}")),
        None => return deny(format!("{iface} is not forwarded")),
        Some(methods) if !methods.contains(&member) => return deny(format!("{iface}.{member} is not forwarded")),
        Some(_) => {}
    }
    match (iface, member) {
        ("org.freedesktop.portal.OpenURI", "OpenURI") => {
            let Ok((_, uri, _)) = arguments::<(&str, &str, BTreeMap<&str, Variant<'_>>)>(body) else {
                return deny("malformed arguments");
            };
            let scheme = uri
                .split_once(':')
                .map(|(s, _)| s.to_ascii_lowercase())
                .unwrap_or_default();
            if policy.uri_schemes.contains(&scheme) {
                forward()
            } else {
                deny(format!("opening {scheme:?} URIs on the host is not allowed"))
            }
        }
        // Without this the host may take screenshots for a "host app"
        // without asking.
        // Screenshot(parent_window, options): the image is made visible in
        // the sandbox like a file-chooser result.
        ("org.freedesktop.portal.Screenshot", "Screenshot") => {
            let Ok((window, mut opts)) = arguments::<(String, Options)>(body) else {
                return deny("malformed arguments");
            };
            opts.insert("interactive".into(), true.into());
            replace((window, opts), Some(FileRequest::Screenshot))
        }
        // OpenFile(parent_window, fd, options): the host always asks which
        // app opens the file, so a sandbox cannot launch a host handler on
        // a file it wrote without the user choosing to.
        ("org.freedesktop.portal.OpenURI", "OpenFile") => {
            let Ok((window, fd, mut opts)) = arguments::<(String, OwnedFd, Options)>(body) else {
                return deny("malformed arguments");
            };
            opts.insert("ask".into(), true.into());
            replace((window, Fd::from(fd), opts), None)
        }
        // No remembered selections: every screen cast asks.
        ("org.freedesktop.portal.ScreenCast", "SelectSources") => {
            let Ok((session, mut opts)) = arguments::<(OwnedObjectPath, Options)>(body) else {
                return deny("malformed arguments");
            };
            opts.remove("persist_mode");
            opts.remove("restore_token");
            replace((session, opts), None)
        }
        // MakeThreadRealtimeWithPID(process, thread, priority) and
        // MakeThreadHighPriorityWithPID(process, thread, nice): the ids are
        // the sandbox's, and the host portal finds them in the PID namespace
        // of the process that opened the host connection, which is the
        // sandbox's.
        ("org.freedesktop.portal.Realtime", "MakeThreadRealtimeWithPID")
            if body.signature() == <(u64, u64, u32)>::SIGNATURE =>
        {
            forward()
        }
        ("org.freedesktop.portal.Realtime", "MakeThreadHighPriorityWithPID")
            if body.signature() == <(u64, u64, i32)>::SIGNATURE =>
        {
            forward()
        }
        ("org.freedesktop.portal.Realtime", _) => deny("malformed arguments"),
        ("org.freedesktop.portal.FileChooser", "OpenFile" | "SaveFile" | "SaveFiles") => {
            let Ok((window, title, mut opts)) = arguments::<(String, String, Options)>(body) else {
                return deny("malformed arguments");
            };
            // Sandbox paths mean nothing to the host dialog. SaveFiles'
            // `files` are the names to save in the folder the user picks.
            opts.remove("current_folder");
            opts.remove("current_file");
            if opts.get("files").is_some_and(|files| !plain_file_names(files)) {
                return deny("SaveFiles takes plain file names");
            }
            let file = if member == "OpenFile" {
                FileRequest::Open
            } else {
                FileRequest::Save
            };
            replace((window, title, opts), Some(file))
        }
        _ => forward(),
    }
}

/// Whether `files` (the `SaveFiles` option) is a list of plain file names:
/// byte strings, NUL-terminated as GLib sends them, with no `/` and not `.`
/// or `..`, so each stays inside the folder the user picks.
fn plain_file_names(files: &OwnedVariant) -> bool {
    if files.value_signature() != <Vec<Vec<u8>>>::SIGNATURE {
        return false;
    }
    let Ok(names) = files.try_clone().and_then(Vec::<Vec<u8>>::try_from) else {
        return false;
    };
    names.iter().all(|bytes| {
        let name = bytes.strip_suffix(b"\0").unwrap_or(bytes);
        !name.is_empty() && name != b"." && name != b".." && !name.contains(&b'/') && !name.contains(&0)
    })
}

/// Image and sound hints name files by path, which only make sense inside
/// the sandbox; drop them rather than have the host read its own files.
fn strip_notify_paths(body: &Body) -> Verdict {
    type Notify = (String, u32, String, String, String, Vec<String>, Options, i32);
    let Ok((app, id, icon, summary, text, actions, mut hints, timeout)) = arguments::<Notify>(body) else {
        return deny("malformed arguments");
    };
    for name in ["image-path", "image_path", "sound-file"] {
        hints.remove(name);
    }
    replace((app, id, icon, summary, text, actions, hints, timeout), None)
}

/// The path segment portals derive from a unique name (`:1.42` -> `1_42`).
pub fn escape_unique(name: &str) -> String {
    name.trim_start_matches(':').replace('.', "_")
}

/// Swaps the sender segment of a portal request or session path.
pub fn swap_sender(path: &str, from: &str, to: &str) -> Option<String> {
    for prefix in [REQUEST_PREFIX, SESSION_PREFIX] {
        if let Some(rest) = path.strip_prefix(prefix) {
            let (seg, tail) = rest.split_once('/').unwrap_or((rest, ""));
            if seg == from {
                return Some(if tail.is_empty() {
                    format!("{prefix}{to}")
                } else {
                    format!("{prefix}{to}/{tail}")
                });
            }
        }
    }
    None
}

/// Rewrites request and session paths in the replacement arguments, or in the message body.
pub fn rewrite_body(
    msg: &Message,
    args: Option<Structure<'static>>,
    from: &str,
    to: &str,
) -> anyhow::Result<Option<Structure<'static>>> {
    let mut changed = false;
    let mut swap = |path: &str| {
        let replacement = swap_sender(path, from, to);
        changed |= replacement.is_some();
        replacement
    };
    if let Some(args) = args {
        return Ok(Some(map_structure(args, &mut swap)?));
    }

    let body = msg.body();
    body.validate()?;
    if !can_contain_paths(body.signature()) {
        return Ok(None);
    }
    let args = map_structure(body.deserialize()?, &mut swap)?;
    if !changed {
        return Ok(None);
    }
    let owned = Variant::Structure(args).try_into_owned()?;
    Ok(Some(Structure::try_from(owned)?))
}

fn can_contain_paths(signature: &Signature) -> bool {
    match signature {
        Signature::ObjectPath | Signature::Variant => true,
        Signature::Array(child) => can_contain_paths(child.signature()),
        Signature::Dict { key, value } => can_contain_paths(key.signature()) || can_contain_paths(value.signature()),
        Signature::Structure(fields) => fields.iter().any(can_contain_paths),
        _ => false,
    }
}

fn map_structure<'a>(
    args: Structure<'a>,
    swap: &mut impl FnMut(&str) -> Option<String>,
) -> zbus::Result<Structure<'a>> {
    if !can_contain_paths(args.signature()) {
        return Ok(args);
    }
    let mut out = Structure::builder();
    for value in args.into_fields() {
        out.push_value(map_value(value, swap)?);
    }
    out.build()
}

fn map_value<'a>(value: Variant<'a>, swap: &mut impl FnMut(&str) -> Option<String>) -> zbus::Result<Variant<'a>> {
    Ok(match value {
        Variant::ObjectPath(path) => Variant::ObjectPath(
            swap(path.as_str())
                .map(ObjectPath::try_from)
                .transpose()?
                .unwrap_or(path),
        ),
        Variant::Variant(inner) => Variant::Variant(Box::new(map_value(*inner, swap)?)),
        Variant::Structure(fields) => Variant::Structure(map_structure(fields, swap)?),
        Variant::Array(array) if can_contain_paths(array.element_signature()) => {
            let mut out = Array::new(array.element_signature());
            for item in array.inner() {
                out.append(map_value(item.try_clone()?, swap)?)?;
            }
            Variant::Array(out)
        }
        Variant::Dict(dict) if can_contain_paths(dict.signature()) => {
            let Signature::Dict { key, value } = dict.signature() else {
                unreachable!("zbus dictionaries have a dictionary signature");
            };
            let mut out = Dict::new(key.signature(), value.signature());
            for (key, value) in dict {
                out.append(map_value(key, swap)?, map_value(value, swap)?)?;
            }
            Variant::Dict(out)
        }
        value => value,
    })
}

/// Decodes a `file://` URI into a path.
pub fn uri_to_path(uri: &str) -> Option<PathBuf> {
    use std::os::unix::ffi::OsStringExt;

    if !uri.is_ascii() {
        return None;
    }
    let parsed = oxiri::Iri::parse(uri).ok()?;
    let authority = parsed.authority().unwrap_or_default();
    if !parsed.scheme().eq_ignore_ascii_case("file")
        || !(authority.is_empty() || authority.eq_ignore_ascii_case("localhost"))
        || parsed.query().is_some()
        || parsed.fragment().is_some()
    {
        return None;
    }
    let path = parsed.path();
    if !path.starts_with('/') {
        return None;
    }
    let mut out = Vec::with_capacity(path.len());
    for (i, segment) in path.split('/').enumerate() {
        if i > 0 {
            out.push(b'/');
        }
        let bytes = percent_encoding::percent_decode_str(segment).collect::<Vec<_>>();
        if bytes == b".." || bytes.contains(&b'/') || bytes.contains(&0) {
            return None;
        }
        out.extend(bytes);
    }
    Some(PathBuf::from(std::ffi::OsString::from_vec(out)))
}

/// Encodes a path as a `file://` URI.
pub fn path_to_uri(path: &Path) -> String {
    use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, percent_encode};
    use std::os::unix::ffi::OsStrExt;

    const PATH: &AsciiSet = &NON_ALPHANUMERIC
        .remove(b'/')
        .remove(b'-')
        .remove(b'_')
        .remove(b'.')
        .remove(b'~');
    format!("file://{}", percent_encode(path.as_os_str().as_bytes(), PATH))
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::fs::File;
    use std::io::{Read, Write};
    use std::os::unix::net::UnixStream;

    fn call(
        dest: &str,
        path: &str,
        iface: &str,
        member: &str,
        args: &(impl serde::Serialize + zbus::DynamicType),
    ) -> Message {
        Message::method_call(path, member)
            .destination(dest)
            .interface(iface)
            .sender(":1.5")
            .build(args)
            .unwrap()
    }

    fn verdict(policy: &Policy, identified: bool, msg: &Message) -> Verdict {
        let header = msg.header();
        check(policy, identified, header.destination().unwrap().as_str(), msg)
    }

    fn portal(iface: &str, member: &str, args: &(impl serde::Serialize + zbus::DynamicType)) -> Verdict {
        verdict(
            &Policy::default(),
            true,
            &call(PORTAL_NAME, PORTAL_PATH, iface, member, args),
        )
    }

    fn option<'a>(args: &'a Structure<'static>, field: usize, name: &str) -> Option<&'a Variant<'static>> {
        let Variant::Dict(dict) = &args.fields()[field] else {
            panic!("expected options dictionary");
        };
        dict.iter().find_map(|(key, value)| match (key, value) {
            (Variant::Str(key), Variant::Variant(value)) if key.as_str() == name => Some(value.as_ref()),
            _ => None,
        })
    }

    #[test]
    fn plain_interfaces_forward() {
        let args = ("org.freedesktop.appearance", "color-scheme");
        assert_eq!(portal("org.freedesktop.portal.Settings", "ReadOne", &args), forward());
    }

    #[test]
    fn only_listed_methods_forward() {
        let file = File::open("/dev/null").unwrap();
        let fd = ("", Fd::from(&file), Options::new());
        assert_eq!(
            portal("org.freedesktop.portal.OpenURI", "OpenDirectory", &fd),
            forward()
        );
        assert!(matches!(
            portal("org.freedesktop.portal.OpenURI", "OpenEverything", &fd),
            Verdict::Deny(_)
        ));
        assert!(matches!(
            portal("org.freedesktop.portal.Settings", "Write", &()),
            Verdict::Deny(_)
        ));
        let on = |path: String, iface: &str, member: &str| {
            verdict(&Policy::default(), true, &call(PORTAL_NAME, &path, iface, member, &()))
        };
        let request = format!("{REQUEST_PREFIX}1_5/t");
        assert_eq!(
            on(request.clone(), "org.freedesktop.portal.Request", "Close"),
            forward()
        );
        assert!(matches!(
            on(request, "org.freedesktop.portal.Request", "Respond"),
            Verdict::Deny(_)
        ));
        let session = format!("{SESSION_PREFIX}1_5/s");
        assert_eq!(
            on(session.clone(), "org.freedesktop.portal.Session", "Close"),
            forward()
        );
        assert!(matches!(
            on(session, "org.freedesktop.portal.Session", "Rename"),
            Verdict::Deny(_)
        ));
        let notifications = |member: &str| {
            verdict(
                &Policy::default(),
                true,
                &call(
                    NOTIFICATIONS_NAME,
                    NOTIFICATIONS_PATH,
                    "org.freedesktop.Notifications",
                    member,
                    &(),
                ),
            )
        };
        assert_eq!(notifications("GetCapabilities"), forward());
        assert!(matches!(notifications("Inject"), Verdict::Deny(_)));
    }

    #[test]
    fn dangerous_interfaces_are_denied() {
        for iface in [
            "org.freedesktop.portal.Background",
            "org.freedesktop.portal.DynamicLauncher",
            "org.freedesktop.portal.RemoteDesktop",
            "org.freedesktop.portal.Realtime",
            "org.freedesktop.portal.Location",
            "org.freedesktop.portal.Camera",
            "org.freedesktop.portal.Wallpaper",
            "org.freedesktop.portal.Usb",
        ] {
            assert!(matches!(portal(iface, "Anything", &()), Verdict::Deny(_)), "{iface}");
        }
        let with_camera = Policy {
            camera: true,
            ..Policy::default()
        };
        let m = call(
            PORTAL_NAME,
            PORTAL_PATH,
            "org.freedesktop.portal.Camera",
            "AccessCamera",
            &Options::new(),
        );
        assert_eq!(verdict(&with_camera, true, &m), forward());
    }

    #[test]
    fn realtime_needs_the_policy() {
        let with_realtime = Policy {
            realtime: true,
            ..Policy::default()
        };
        let rt = |member: &str, args: &Structure<'_>| {
            verdict(
                &with_realtime,
                true,
                &call(
                    PORTAL_NAME,
                    PORTAL_PATH,
                    "org.freedesktop.portal.Realtime",
                    member,
                    args,
                ),
            )
        };
        let args = Structure::from((12u64, 13u64, 5u32));
        assert_eq!(rt("MakeThreadRealtimeWithPID", &args), forward());
        let nice = Structure::from((12u64, 13u64, -5i32));
        assert_eq!(rt("MakeThreadHighPriorityWithPID", &nice), forward());
        assert!(matches!(rt("MakeThreadRealtimeWithPID", &nice), Verdict::Deny(_)));
        assert!(matches!(
            rt("MakeThreadRealtime", &Structure::from((13u64,))),
            Verdict::Deny(_)
        ));
        assert!(matches!(
            portal("org.freedesktop.portal.Realtime", "MakeThreadRealtimeWithPID", &args),
            Verdict::Deny(_)
        ));
        let prop = call(
            PORTAL_NAME,
            PORTAL_PATH,
            "org.freedesktop.DBus.Properties",
            "Get",
            &("org.freedesktop.portal.Realtime", "MaxRealtimePriority"),
        );
        assert_eq!(verdict(&with_realtime, true, &prop), forward());
        assert!(matches!(verdict(&Policy::default(), true, &prop), Verdict::Deny(_)));
    }

    #[test]
    fn open_uri_schemes() {
        let open = |uri: &str| portal(OPEN_URI_IFACE, "OpenURI", &("", uri, Options::new()));
        assert_eq!(open("https://example.com"), forward());
        assert_eq!(open("MAILTO:a@b"), forward());
        assert!(matches!(open("file:///home/u/.ssh/id_ed25519"), Verdict::Deny(_)));
        assert!(matches!(open("steam://run/1"), Verdict::Deny(_)));
    }

    #[test]
    fn screenshots_are_forced_interactive() {
        let screenshot = "org.freedesktop.portal.Screenshot";
        let args = ("", Options::from([("interactive".into(), false.into())]));
        let Verdict::Forward { args: Some(args), file } = portal(screenshot, "Screenshot", &args) else {
            panic!("expected forward with new args")
        };
        assert_eq!(option(&args, 1, "interactive"), Some(&Variant::Bool(true)));
        assert_eq!(file, Some(FileRequest::Screenshot));
        let bad = portal(screenshot, "Screenshot", &("", Options::new(), Options::new()));
        assert!(matches!(bad, Verdict::Deny(_)));
        let wrapped = portal(screenshot, "Screenshot", &(("", Options::new()),));
        assert!(matches!(wrapped, Verdict::Deny(_)));
    }

    #[test]
    fn open_file_always_asks() {
        for endian in [zbus::wire::LE, zbus::wire::BE] {
            let (read, mut write) = UnixStream::pair().unwrap();
            write.write_all(b"opened").unwrap();
            drop(write);
            let builder = || {
                Message::method_call(PORTAL_PATH, "OpenFile")
                    .interface(OPEN_URI_IFACE)
                    .destination(PORTAL_NAME)
                    .endian(endian)
            };
            let msg = builder()
                .build(&("", Fd::from(&read), Options::from([("ask".into(), false.into())])))
                .unwrap();
            let Verdict::Forward { args: Some(args), .. } = verdict(&Policy::default(), true, &msg) else {
                panic!("expected forward with new args")
            };
            drop(msg);
            drop(read);
            let out = builder().build(&args).unwrap();
            let (_, fd, mut options): (String, OwnedFd, Options) = out.body().deserialize().unwrap();
            assert!(bool::try_from(options.remove("ask").unwrap()).unwrap());
            let mut text = String::new();
            UnixStream::from(std::os::fd::OwnedFd::from(fd))
                .read_to_string(&mut text)
                .unwrap();
            assert_eq!(text, "opened");
        }
    }

    #[test]
    fn screencast_restore_tokens_are_dropped() {
        let opts = Options::from([
            ("persist_mode".into(), 2u32.into()),
            ("restore_token".into(), zbus::Str::from("abc").into()),
            ("types".into(), 1u32.into()),
        ]);
        let session = ObjectPath::try_from(format!("{SESSION_PREFIX}1_5/s1")).unwrap();
        let msg = call(
            PORTAL_NAME,
            PORTAL_PATH,
            "org.freedesktop.portal.ScreenCast",
            "SelectSources",
            &(session, opts),
        );
        let Verdict::Forward { args: Some(args), .. } = verdict(&Policy::default(), true, &msg) else {
            panic!("expected forward")
        };
        assert_eq!(option(&args, 1, "persist_mode"), None);
        assert_eq!(option(&args, 1, "restore_token"), None);
        assert_eq!(option(&args, 1, "types"), Some(&Variant::U32(1)));
        let mapped = rewrite_body(&msg, Some(args), "1_5", "1_9").unwrap().unwrap();
        assert_eq!(option(&mapped, 1, "restore_token"), None);
        assert_eq!(
            mapped.fields()[0],
            Variant::ObjectPath(ObjectPath::try_from(format!("{SESSION_PREFIX}1_9/s1")).unwrap())
        );
    }

    #[test]
    fn file_chooser_drops_sandbox_paths_and_tags_requests() {
        let opts = Options::from([
            (
                "current_folder".into(),
                Variant::new(b"/home/u\0".to_vec()).try_into().unwrap(),
            ),
            (
                "current_file".into(),
                Variant::new(b"/home/u/notes.txt\0".to_vec()).try_into().unwrap(),
            ),
            ("current_name".into(), zbus::Str::from("notes.txt").into()),
        ]);
        let v = portal("org.freedesktop.portal.FileChooser", "SaveFile", &("", "Save", opts));
        let Verdict::Forward { args: Some(args), file } = v else {
            panic!("expected forward")
        };
        assert_eq!(file, Some(FileRequest::Save));
        assert_eq!(option(&args, 2, "current_folder"), None);
        assert_eq!(option(&args, 2, "current_file"), None);
        assert_eq!(option(&args, 2, "current_name"), Some(&Variant::new("notes.txt")));
    }

    #[test]
    fn save_files_keeps_only_plain_file_names() {
        let names = |names: &[&[u8]]| {
            let files = Variant::new(names.iter().map(|name| name.to_vec()).collect::<Vec<_>>());
            portal(
                "org.freedesktop.portal.FileChooser",
                "SaveFiles",
                &("", "Save", Options::from([("files".into(), files.try_into().unwrap())])),
            )
        };
        let Verdict::Forward { args: Some(args), file } = names(&[b"a.txt\0", b"b.txt"]) else {
            panic!("expected forward")
        };
        assert_eq!(file, Some(FileRequest::Save));
        assert!(option(&args, 2, "files").is_some());
        for bad in [&b"../x\0"[..], b"a/b\0", b"..\0", b".\0", b"\0", b"a\0b\0"] {
            assert!(matches!(names(&[b"ok\0", bad]), Verdict::Deny(_)), "{bad:?}");
        }
    }

    #[test]
    fn properties_only_for_allowed_interfaces() {
        let get = |iface: &str| portal("org.freedesktop.DBus.Properties", "Get", &(iface, "version"));
        assert_eq!(get("org.freedesktop.portal.Settings"), forward());
        assert!(matches!(get("org.freedesktop.portal.Background"), Verdict::Deny(_)));
        let set = portal(
            "org.freedesktop.DBus.Properties",
            "Set",
            &"org.freedesktop.portal.Settings",
        );
        assert!(matches!(set, Verdict::Deny(_)));
    }

    #[test]
    fn requests_sessions_and_other_objects() {
        let p = Policy::default();
        let req = call(
            ":1.7",
            &format!("{REQUEST_PREFIX}1_5/t"),
            "org.freedesktop.portal.Request",
            "Close",
            &(),
        );
        assert_eq!(check(&p, true, PORTAL_NAME, &req), forward());
        let bad = call(
            PORTAL_NAME,
            "/org/freedesktop/portal/documents",
            "org.freedesktop.portal.Documents",
            "Add",
            &(),
        );
        assert!(matches!(verdict(&p, true, &bad), Verdict::Deny(_)));
        let other = call(
            "org.freedesktop.systemd1",
            "/org/freedesktop/systemd1",
            "org.freedesktop.systemd1.Manager",
            "StartTransientUnit",
            &(),
        );
        assert!(matches!(verdict(&p, true, &other), Verdict::Deny(_)));
    }

    #[test]
    fn notify_drops_path_hints() {
        let hints = Options::from([
            ("image-path".into(), zbus::Str::from("/home/u/.ssh/id").into()),
            ("image_path".into(), zbus::Str::from("/home/u/image").into()),
            ("sound-file".into(), zbus::Str::from("/home/u/sound").into()),
            ("urgency".into(), 1u8.into()),
        ]);
        let m = call(
            NOTIFICATIONS_NAME,
            NOTIFICATIONS_PATH,
            NOTIFICATIONS_NAME,
            "Notify",
            &("app", 0u32, "", "Hi", "Body", Vec::<String>::new(), hints, -1i32),
        );
        let Verdict::Forward { args: Some(args), .. } = verdict(&Policy::default(), true, &m) else {
            panic!("expected forward")
        };
        assert_eq!(option(&args, 6, "image-path"), None);
        assert_eq!(option(&args, 6, "image_path"), None);
        assert_eq!(option(&args, 6, "sound-file"), None);
        assert_eq!(option(&args, 6, "urgency"), Some(&Variant::U8(1)));
    }

    #[test]
    fn swaps_request_paths_both_ways() {
        let p = format!("{REQUEST_PREFIX}1_5/token");
        let host = swap_sender(&p, "1_5", "1_987").unwrap();
        assert_eq!(host, format!("{REQUEST_PREFIX}1_987/token"));
        assert_eq!(swap_sender(&host, "1_987", "1_5").unwrap(), p);
        assert_eq!(swap_sender(&format!("{REQUEST_PREFIX}1_6/t"), "1_5", "1_9"), None);
        assert_eq!(swap_sender("/org/freedesktop/portal/desktop", "1_5", "1_9"), None);
        assert_eq!(escape_unique(":1.42"), "1_42");
    }

    #[test]
    fn rewrites_returned_request_path() {
        let request = call(PORTAL_NAME, PORTAL_PATH, OPEN_URI_IFACE, "OpenURI", &());
        let reply = || Message::method_return(&request.header());
        let host = ObjectPath::try_from(format!("{REQUEST_PREFIX}1_9/token")).unwrap();
        let msg = reply().build(&host).unwrap();
        let mapped = rewrite_body(&msg, None, "1_9", "1_5").unwrap().unwrap();
        let out = reply().build(&mapped).unwrap();
        assert_eq!(
            out.body().deserialize::<ObjectPath<'_>>().unwrap().as_str(),
            format!("{REQUEST_PREFIX}1_5/token")
        );
    }

    #[test]
    fn rewrites_nested_paths_and_keeps_descriptors() {
        for endian in [zbus::wire::LE, zbus::wire::BE] {
            let (read, mut write) = UnixStream::pair().unwrap();
            write.write_all(b"nested fd").unwrap();
            drop(write);
            let original = ObjectPath::try_from(format!("{SESSION_PREFIX}1_5/s")).unwrap();
            let paths = BTreeMap::from([(original.clone(), vec![original.clone()])]);
            let payload = Variant::new(Variant::new((paths, Fd::from(&read), original.as_str())));
            let builder = || Message::signal(PORTAL_PATH, "org.freedesktop.portal.Test", "Changed").endian(endian);
            let msg = builder().build(&payload).unwrap();
            assert!(rewrite_body(&msg, None, "1_6", "1_9").unwrap().is_none());
            let mapped = rewrite_body(&msg, None, "1_5", "1_9").unwrap().unwrap();
            drop(msg);
            drop(payload);
            drop(read);
            let outgoing = builder().build(&mapped).unwrap();
            outgoing.body().validate().unwrap();
            let body = outgoing.body();
            let value: Variant<'_> = body.deserialize().unwrap();
            let Variant::Variant(inner) = value else {
                panic!("expected nested variant")
            };
            type Paths<'a> = BTreeMap<ObjectPath<'a>, Vec<ObjectPath<'a>>>;
            let (paths, fd, string): (Paths<'_>, Fd<'_>, zbus::Str<'_>) = (*inner).try_into().unwrap();
            let mapped = ObjectPath::try_from(format!("{SESSION_PREFIX}1_9/s")).unwrap();
            assert_eq!(paths, BTreeMap::from([(mapped.clone(), vec![mapped])]));
            assert_eq!(string.as_str(), original.as_str());
            let mut text = String::new();
            UnixStream::from(std::os::fd::OwnedFd::try_from(fd).unwrap())
                .read_to_string(&mut text)
                .unwrap();
            assert_eq!(text, "nested fd");
        }
    }

    #[test]
    fn rejects_malformed_body_even_without_paths() {
        for endian in [zbus::wire::LE, zbus::wire::BE] {
            let builder = Message::method_call(PORTAL_PATH, "ReadOne")
                .interface("org.freedesktop.portal.Settings")
                .destination(PORTAL_NAME)
                .endian(endian);
            let good = builder
                .clone()
                .build(&("org.freedesktop.appearance", "color-scheme"))
                .unwrap();
            let body = good.body();
            let mut bytes = body.data().bytes().to_vec();
            *bytes.last_mut().unwrap() = b'X';
            // SAFETY: The malformed message is used only to test validation and is never sent.
            let msg = unsafe { builder.build_raw_body(&bytes, body.signature().clone(), Vec::new()) }.unwrap();
            assert!(matches!(verdict(&Policy::default(), true, &msg), Verdict::Deny(_)));
            assert!(rewrite_body(&msg, None, "1_5", "1_9").is_err());
        }
    }

    #[test]
    fn uris_round_trip() {
        let p = Path::new("/home/u/My Docs/ünï.txt");
        let uri = path_to_uri(p);
        assert_eq!(uri, "file:///home/u/My%20Docs/%C3%BCn%C3%AF.txt");
        assert_eq!(uri_to_path(&uri).unwrap(), p);
        assert_eq!(uri_to_path("file://localhost/tmp/x").unwrap(), Path::new("/tmp/x"));
        assert_eq!(uri_to_path("https://x/y"), None);
        assert_eq!(
            path_to_uri(&uri_to_path("file:///tmp//./a").unwrap()),
            "file:///tmp//./a"
        );

        use std::os::unix::ffi::OsStrExt;
        let bytes = Path::new(std::ffi::OsStr::from_bytes(b"/tmp/a\xff#%.txt"));
        assert_eq!(path_to_uri(bytes), "file:///tmp/a%FF%23%25.txt");
        assert_eq!(uri_to_path(&path_to_uri(bytes)).as_deref(), Some(bytes));
        assert_eq!(
            uri_to_path("file://LOCALHOST/tmp/a%FF%23%25.txt").as_deref(),
            Some(bytes)
        );
    }

    #[test]
    fn rejects_file_uris_that_change_the_host_path() {
        for uri in [
            "file://remote/tmp/a",
            "file://user@localhost/tmp/a",
            "file://localhost:80/tmp/a",
            "file://localhost",
            "file://",
            "file:tmp/a",
            "file://relative",
            "file:///tmp/a?query",
            "file:///tmp/a#fragment",
            "file:///tmp/a%00b",
            "file:///tmp/a%2Fb",
            "file:///tmp/%2E%2E/etc/passwd",
            "file:///tmp/a%",
            "file:///tmp/a%GG",
            "file:///tmp/é",
        ] {
            assert_eq!(uri_to_path(uri), None, "{uri}");
        }
    }

    #[test]
    fn calls_to_the_unique_name_are_attributed_by_path() {
        assert_eq!(service_for(PORTAL_NAME, ":1.0", "/anything"), Some(PORTAL_NAME));
        assert_eq!(service_for(":1.0", ":1.0", PORTAL_PATH), Some(PORTAL_NAME));
        assert_eq!(
            service_for(":1.0", ":1.0", &format!("{REQUEST_PREFIX}1_5/t")),
            Some(PORTAL_NAME)
        );
        assert_eq!(
            service_for(":1.0", ":1.0", NOTIFICATIONS_PATH),
            Some(NOTIFICATIONS_NAME)
        );
        assert_eq!(service_for(":1.0", ":1.0", "/org/freedesktop/systemd1"), None);
        assert_eq!(service_for(":1.7", ":1.0", PORTAL_PATH), None);
    }

    #[test]
    fn only_portal_and_notification_signals_reach_clients() {
        let request = format!("{REQUEST_PREFIX}1_5/t");
        for (path, iface, expected) in [
            (request.as_str(), "org.freedesktop.portal.Request", Some(PORTAL_NAME)),
            (PORTAL_PATH, "org.freedesktop.portal.Settings", Some(PORTAL_NAME)),
            (PORTAL_PATH, "org.freedesktop.DBus.Properties", Some(PORTAL_NAME)),
            (NOTIFICATIONS_PATH, NOTIFICATIONS_NAME, Some(NOTIFICATIONS_NAME)),
            (
                NOTIFICATIONS_PATH,
                "org.freedesktop.DBus.Properties",
                Some(NOTIFICATIONS_NAME),
            ),
            ("/org/freedesktop/secrets", "org.freedesktop.Secret.Prompt", None),
            ("/org/freedesktop/secrets", "org.freedesktop.DBus.Properties", None),
            (PORTAL_PATH, "org.freedesktop.Secret.Prompt", None),
            (
                "/org/freedesktop/portal/desktopX",
                "org.freedesktop.portal.Settings",
                None,
            ),
            (PORTAL_PATH, NOTIFICATIONS_NAME, None),
        ] {
            assert_eq!(signal_service(path, iface), expected);
        }
    }

    #[test]
    fn activation_blocks_portals() {
        assert!(!activation_allowed("org.freedesktop.portal.Desktop"));
        assert!(!activation_allowed("org.freedesktop.impl.portal.desktop.gtk"));
        assert!(!activation_allowed("org.freedesktop.Notifications"));
        assert!(!activation_allowed("org.freedesktop.systemd1"));
        assert!(activation_allowed("ca.desrt.dconf"));
        assert!(activation_allowed("org.gtk.vfs.Daemon"));
    }

    #[test]
    fn unidentified_connections_reach_only_portals_needing_no_identity() {
        let policy = Policy {
            realtime: true,
            ..Policy::default()
        };
        let unidentified = |iface: &str, member: &str, args: &Structure<'_>| {
            verdict(&policy, false, &call(PORTAL_NAME, PORTAL_PATH, iface, member, args))
        };
        let settings = Structure::from(("org.freedesktop.appearance", "color-scheme"));
        assert_eq!(
            unidentified("org.freedesktop.portal.Settings", "ReadOne", &settings),
            forward()
        );
        let open = Structure::from(("", "https://example.com", Options::new()));
        assert_eq!(unidentified(OPEN_URI_IFACE, "OpenURI", &open), forward());
        let file = File::open("/dev/null").unwrap();
        let fd = Structure::from(("", Fd::from(&file), Options::new()));
        assert!(matches!(
            unidentified(OPEN_URI_IFACE, "OpenFile", &fd),
            Verdict::Deny(_)
        ));
        assert_eq!(
            unidentified(
                "org.freedesktop.portal.Inhibit",
                "Inhibit",
                &Structure::from(("", 8u32, Options::new())),
            ),
            forward()
        );
        let empty = |iface, member| verdict(&policy, false, &call(PORTAL_NAME, PORTAL_PATH, iface, member, &()));
        assert!(matches!(
            empty("org.freedesktop.portal.FileChooser", "OpenFile"),
            Verdict::Missing(_)
        ));
        let version = Structure::from(("org.freedesktop.portal.FileChooser", "version"));
        assert!(matches!(
            unidentified("org.freedesktop.DBus.Properties", "Get", &version),
            Verdict::Missing(_)
        ));
        assert_eq!(
            empty("org.freedesktop.DBus.Introspectable", "Introspect"),
            Verdict::Introspect
        );
        assert!(UNIDENTIFIED_INTROSPECTION.contains("org.freedesktop.portal.Settings"));
        assert!(!UNIDENTIFIED_INTROSPECTION.contains("FileChooser"));
        assert!(matches!(
            empty("org.freedesktop.portal.Notification", "AddNotification"),
            Verdict::Missing(_)
        ));
    }
}
