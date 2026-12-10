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

use std::path::{Path, PathBuf};

use crate::dbus::message::Message;
use crate::dbus::value::Value;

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

/// Whether a signal arriving on a client's host connection is passed to the
/// client: only portal and notification signals, on their own objects. A
/// host process can send a signal straight to any connection, so this is
/// what keeps other services (including `dbus.talk` ones, whose signals
/// are not forwarded) out.
pub fn signal_forwarded(path: &str, iface: &str) -> bool {
    let portal_object = path == PORTAL_PATH || path.starts_with(&format!("{PORTAL_PATH}/"));
    let notifications_object = path == NOTIFICATIONS_PATH;
    match iface {
        "org.freedesktop.DBus.Properties" => portal_object || notifications_object,
        NOTIFICATIONS_NAME => notifications_object,
        i => portal_object && i.starts_with("org.freedesktop.portal."),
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
        args: Option<Vec<Value>>,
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

fn deny(why: impl Into<String>) -> Verdict {
    Verdict::Deny(why.into())
}

fn introspection(iface: &str) -> bool {
    iface == "org.freedesktop.DBus.Introspectable" || iface == "org.freedesktop.DBus.Peer"
}

/// Decides what to do with a method call addressed to a gateway name, on a
/// connection with a portal identity (`identified`) or without.
pub fn check(policy: &Policy, identified: bool, msg: &Message) -> Verdict {
    let dest = msg.destination.as_deref().unwrap_or_default();
    let path = msg.path.as_deref().unwrap_or_default();
    let iface = msg.interface.as_deref().unwrap_or_default();
    let member = msg.member.as_deref().unwrap_or_default();
    match dest {
        PORTAL_NAME if path == PORTAL_PATH => check_portal(policy, identified, msg, iface, member),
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
            "org.freedesktop.Notifications" if member == "Notify" => strip_notify_paths(msg),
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

fn check_portal(policy: &Policy, identified: bool, msg: &Message, iface: &str, member: &str) -> Verdict {
    if iface == "org.freedesktop.DBus.Introspectable" && !identified {
        return Verdict::Introspect;
    }
    if introspection(iface) {
        return forward();
    }
    if iface == "org.freedesktop.DBus.Properties" {
        let target = msg
            .args()
            .ok()
            .and_then(|a| a.first().and_then(|v| v.as_str().map(str::to_string)));
        return match (member, target) {
            ("Get" | "GetAll", Some(t)) if portal_methods(policy, identified, &t).is_some() => forward(),
            ("Get" | "GetAll", Some(t)) if !identified => Verdict::Missing(format!("no interface {t}")),
            _ => deny("property access not allowed"),
        };
    }
    match portal_methods(policy, identified, iface) {
        None if !identified => return Verdict::Missing(format!("no interface {iface}")),
        None => return deny(format!("{iface} is not forwarded")),
        Some(methods) if !methods.contains(&member) => return deny(format!("{iface}.{member} is not forwarded")),
        Some(_) => {}
    }
    let Ok(mut args) = msg.args() else {
        return deny("malformed arguments");
    };
    match (iface, member) {
        ("org.freedesktop.portal.OpenURI", "OpenURI") => {
            let uri = args.get(1).and_then(Value::as_str).unwrap_or_default();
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
            match args.get_mut(1) {
                Some(opts @ Value::Dict(..)) if msg.signature == "sa{sv}" => {
                    opts.dict_set("interactive", Value::Bool(true));
                }
                _ => return deny("malformed arguments"),
            }
            Verdict::Forward {
                args: Some(args),
                file: Some(FileRequest::Screenshot),
            }
        }
        // OpenFile(parent_window, fd, options): the host always asks which
        // app opens the file, so a sandbox cannot launch a host handler on
        // a file it wrote without the user choosing to.
        ("org.freedesktop.portal.OpenURI", "OpenFile") => {
            match args.get_mut(2) {
                Some(opts @ Value::Dict(..)) if msg.signature == "sha{sv}" => {
                    opts.dict_set("ask", Value::Bool(true));
                }
                _ => return deny("malformed arguments"),
            }
            Verdict::Forward {
                args: Some(args),
                file: None,
            }
        }
        // No remembered selections: every screen cast asks.
        ("org.freedesktop.portal.ScreenCast", "SelectSources") => {
            if let Some(opts) = args.get_mut(1) {
                opts.dict_remove("persist_mode");
                opts.dict_remove("restore_token");
            }
            Verdict::Forward {
                args: Some(args),
                file: None,
            }
        }
        // MakeThreadRealtimeWithPID(process, thread, priority) and
        // MakeThreadHighPriorityWithPID(process, thread, nice): the ids are
        // the sandbox's, and the host portal finds them in the PID namespace
        // of the process that opened the host connection, which is the
        // sandbox's.
        ("org.freedesktop.portal.Realtime", "MakeThreadRealtimeWithPID") if msg.signature == "ttu" => forward(),
        ("org.freedesktop.portal.Realtime", "MakeThreadHighPriorityWithPID") if msg.signature == "tti" => forward(),
        ("org.freedesktop.portal.Realtime", _) => deny("malformed arguments"),
        ("org.freedesktop.portal.FileChooser", "OpenFile" | "SaveFile" | "SaveFiles") => {
            // Sandbox paths mean nothing to the host dialog. SaveFiles'
            // `files` are the names to save in the folder the user picks.
            if let Some(opts) = args.get_mut(2) {
                opts.dict_remove("current_folder");
                opts.dict_remove("current_file");
                if opts.dict_get("files").is_some_and(|f| !plain_file_names(f)) {
                    return deny("SaveFiles takes plain file names");
                }
            }
            let file = if member == "OpenFile" {
                FileRequest::Open
            } else {
                FileRequest::Save
            };
            Verdict::Forward {
                args: Some(args),
                file: Some(file),
            }
        }
        _ => forward(),
    }
}

/// Whether `files` (the `SaveFiles` option) is a list of plain file names:
/// byte strings, NUL-terminated as GLib sends them, with no `/` and not `.`
/// or `..`, so each stays inside the folder the user picks.
fn plain_file_names(files: &Value) -> bool {
    let Value::Array(sig, names) = files else { return false };
    let plain = |name: &Value| {
        let Value::Array(_, bytes) = name else { return false };
        let Some(bytes) = bytes
            .iter()
            .map(|b| match b {
                Value::Byte(b) => Some(*b),
                _ => None,
            })
            .collect::<Option<Vec<u8>>>()
        else {
            return false;
        };
        let name = bytes.strip_suffix(b"\0").unwrap_or(&bytes);
        !name.is_empty() && name != b"." && name != b".." && !name.contains(&b'/') && !name.contains(&0)
    };
    sig == "ay" && names.iter().all(plain)
}

/// Image and sound hints name files by path, which only make sense inside
/// the sandbox; drop them rather than have the host read its own files.
fn strip_notify_paths(msg: &Message) -> Verdict {
    let Ok(mut args) = msg.args() else {
        return deny("malformed arguments");
    };
    if let Some(hints) = args.get_mut(6) {
        hints.dict_remove("image-path");
        hints.dict_remove("image_path");
        hints.dict_remove("sound-file");
    }
    Verdict::Forward {
        args: Some(args),
        file: None,
    }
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

/// Rewrites request and session paths in the header and body of `msg`.
pub fn rewrite_paths(msg: &mut Message, from: &str, to: &str) {
    if let Some(p) = msg.path.as_deref().and_then(|p| swap_sender(p, from, to)) {
        msg.path = Some(p);
    }
    if !msg.signature.contains(['o', 'v']) {
        return;
    }
    let Ok(mut args) = msg.args() else { return };
    let mut changed = false;
    for a in &mut args {
        a.map_paths(&mut |p| {
            let r = swap_sender(p, from, to);
            changed |= r.is_some();
            r
        });
    }
    if changed {
        msg.set_body(&args);
    }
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

    fn call(dest: &str, path: &str, iface: &str, member: &str, args: &[Value]) -> Message {
        let mut m = Message::method_call(dest, path, iface, member, args);
        m.sender = Some(":1.5".into());
        m
    }

    fn opts() -> Value {
        Value::Dict("s".into(), "v".into(), vec![])
    }

    fn portal(iface: &str, member: &str, args: &[Value]) -> Verdict {
        check(
            &Policy::default(),
            true,
            &call(PORTAL_NAME, PORTAL_PATH, iface, member, args),
        )
    }

    #[test]
    fn plain_interfaces_forward() {
        let args = [
            Value::Str("org.freedesktop.appearance".into()),
            Value::Str("color-scheme".into()),
        ];
        assert_eq!(portal("org.freedesktop.portal.Settings", "ReadOne", &args), forward());
    }

    #[test]
    fn only_listed_methods_forward() {
        let fd = [Value::Str("".into()), Value::Fd(0), opts()];
        assert_eq!(
            portal("org.freedesktop.portal.OpenURI", "OpenDirectory", &fd),
            forward()
        );
        assert!(matches!(
            portal("org.freedesktop.portal.OpenURI", "OpenEverything", &fd),
            Verdict::Deny(_)
        ));
        assert!(matches!(
            portal("org.freedesktop.portal.Settings", "Write", &[]),
            Verdict::Deny(_)
        ));
        let on = |path: String, iface: &str, member: &str| {
            check(&Policy::default(), true, &call(PORTAL_NAME, &path, iface, member, &[]))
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
            check(
                &Policy::default(),
                true,
                &call(
                    NOTIFICATIONS_NAME,
                    NOTIFICATIONS_PATH,
                    "org.freedesktop.Notifications",
                    member,
                    &[],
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
            assert!(matches!(portal(iface, "Anything", &[]), Verdict::Deny(_)), "{iface}");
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
            &[opts()],
        );
        assert_eq!(check(&with_camera, true, &m), forward());
    }

    #[test]
    fn realtime_needs_the_policy() {
        let with_realtime = Policy {
            realtime: true,
            ..Policy::default()
        };
        let rt = |member: &str, args: &[Value]| {
            check(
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
        let args = [Value::U64(12), Value::U64(13), Value::U32(5)];
        assert_eq!(rt("MakeThreadRealtimeWithPID", &args), forward());
        let nice = [Value::U64(12), Value::U64(13), Value::I32(-5)];
        assert_eq!(rt("MakeThreadHighPriorityWithPID", &nice), forward());
        // Wrong argument types, other members, and no policy are refused.
        assert!(matches!(rt("MakeThreadRealtimeWithPID", &nice), Verdict::Deny(_)));
        assert!(matches!(rt("MakeThreadRealtime", &[Value::U64(13)]), Verdict::Deny(_)));
        let without = call(
            PORTAL_NAME,
            PORTAL_PATH,
            "org.freedesktop.portal.Realtime",
            "MakeThreadRealtimeWithPID",
            &args,
        );
        assert!(matches!(check(&Policy::default(), true, &without), Verdict::Deny(_)));
        // Its properties are readable when it is forwarded.
        let prop = call(
            PORTAL_NAME,
            PORTAL_PATH,
            "org.freedesktop.DBus.Properties",
            "Get",
            &[
                Value::Str("org.freedesktop.portal.Realtime".into()),
                Value::Str("MaxRealtimePriority".into()),
            ],
        );
        assert_eq!(check(&with_realtime, true, &prop), forward());
        assert!(matches!(check(&Policy::default(), true, &prop), Verdict::Deny(_)));
    }

    #[test]
    fn open_uri_schemes() {
        let open = |uri: &str| {
            portal(
                "org.freedesktop.portal.OpenURI",
                "OpenURI",
                &[Value::Str("".into()), Value::Str(uri.into()), opts()],
            )
        };
        assert_eq!(open("https://example.com"), forward());
        assert_eq!(open("MAILTO:a@b"), forward());
        assert!(matches!(open("file:///home/u/.ssh/id_ed25519"), Verdict::Deny(_)));
        assert!(matches!(open("steam://run/1"), Verdict::Deny(_)));
    }

    #[test]
    fn screenshots_are_forced_interactive() {
        let Verdict::Forward { args: Some(args), .. } = portal(
            "org.freedesktop.portal.Screenshot",
            "Screenshot",
            &[Value::Str("".into()), {
                let mut o = opts();
                o.dict_set("interactive", Value::Bool(false));
                o
            }],
        ) else {
            panic!("expected forward with new args")
        };
        assert_eq!(args[1].dict_get("interactive"), Some(&Value::Bool(true)));
        // The old three-argument shape is not a valid call.
        let bad = portal(
            "org.freedesktop.portal.Screenshot",
            "Screenshot",
            &[Value::Str("".into()), opts(), opts()],
        );
        assert!(matches!(bad, Verdict::Deny(_)));
    }

    #[test]
    fn open_file_always_asks() {
        let Verdict::Forward { args: Some(args), .. } = portal(
            "org.freedesktop.portal.OpenURI",
            "OpenFile",
            &[Value::Str("".into()), Value::Fd(0), {
                let mut o = opts();
                o.dict_set("ask", Value::Bool(false));
                o
            }],
        ) else {
            panic!("expected forward with new args")
        };
        assert_eq!(args[2].dict_get("ask"), Some(&Value::Bool(true)));
    }

    #[test]
    fn screencast_restore_tokens_are_dropped() {
        let mut o = opts();
        o.dict_set("persist_mode", Value::U32(2));
        o.dict_set("restore_token", Value::Str("abc".into()));
        o.dict_set("types", Value::U32(1));
        let session = Value::Path(format!("{SESSION_PREFIX}1_5/s1"));
        let Verdict::Forward { args: Some(args), .. } =
            portal("org.freedesktop.portal.ScreenCast", "SelectSources", &[session, o])
        else {
            panic!("expected forward")
        };
        assert_eq!(args[1].dict_get("persist_mode"), None);
        assert_eq!(args[1].dict_get("restore_token"), None);
        assert_eq!(args[1].dict_get("types"), Some(&Value::U32(1)));
    }

    #[test]
    fn file_chooser_drops_sandbox_paths_and_tags_requests() {
        let mut o = opts();
        o.dict_set(
            "current_folder",
            Value::Array("y".into(), b"/home/u\0".iter().map(|b| Value::Byte(*b)).collect()),
        );
        o.dict_set("current_name", Value::Str("notes.txt".into()));
        let v = portal(
            "org.freedesktop.portal.FileChooser",
            "SaveFile",
            &[Value::Str("".into()), Value::Str("Save".into()), o],
        );
        let Verdict::Forward { args: Some(args), file } = v else {
            panic!("expected forward")
        };
        assert_eq!(file, Some(FileRequest::Save));
        assert_eq!(args[2].dict_get("current_folder"), None);
        assert_eq!(
            args[2].dict_get("current_name").and_then(Value::as_str),
            Some("notes.txt")
        );
    }

    #[test]
    fn save_files_keeps_only_plain_file_names() {
        let names = |names: &[&[u8]]| {
            let mut o = opts();
            o.dict_set(
                "files",
                Value::Array(
                    "ay".into(),
                    names
                        .iter()
                        .map(|n| Value::Array("y".into(), n.iter().map(|b| Value::Byte(*b)).collect()))
                        .collect(),
                ),
            );
            portal(
                "org.freedesktop.portal.FileChooser",
                "SaveFiles",
                &[Value::Str("".into()), Value::Str("Save".into()), o],
            )
        };
        let Verdict::Forward { args: Some(args), file } = names(&[b"a.txt\0", b"b.txt"]) else {
            panic!("expected forward")
        };
        assert_eq!(file, Some(FileRequest::Save));
        assert!(args[2].dict_get("files").is_some());
        for bad in [&b"../x\0"[..], b"a/b\0", b"..\0", b".\0", b"\0", b"a\0b\0"] {
            assert!(matches!(names(&[b"ok\0", bad]), Verdict::Deny(_)), "{bad:?}");
        }
    }

    #[test]
    fn properties_only_for_allowed_interfaces() {
        let get = |iface: &str| {
            portal(
                "org.freedesktop.DBus.Properties",
                "Get",
                &[Value::Str(iface.into()), Value::Str("version".into())],
            )
        };
        assert_eq!(get("org.freedesktop.portal.Settings"), forward());
        assert!(matches!(get("org.freedesktop.portal.Background"), Verdict::Deny(_)));
        let set = portal(
            "org.freedesktop.DBus.Properties",
            "Set",
            &[Value::Str("org.freedesktop.portal.Settings".into())],
        );
        assert!(matches!(set, Verdict::Deny(_)));
    }

    #[test]
    fn requests_sessions_and_other_objects() {
        let p = Policy::default();
        let req = call(
            PORTAL_NAME,
            &format!("{REQUEST_PREFIX}1_5/t"),
            "org.freedesktop.portal.Request",
            "Close",
            &[],
        );
        assert_eq!(check(&p, true, &req), forward());
        let bad = call(
            PORTAL_NAME,
            "/org/freedesktop/portal/documents",
            "org.freedesktop.portal.Documents",
            "Add",
            &[],
        );
        assert!(matches!(check(&p, true, &bad), Verdict::Deny(_)));
        let other = call(
            "org.freedesktop.systemd1",
            "/org/freedesktop/systemd1",
            "x",
            "StartTransientUnit",
            &[],
        );
        assert!(matches!(check(&p, true, &other), Verdict::Deny(_)));
    }

    #[test]
    fn notify_drops_path_hints() {
        let mut hints = opts();
        hints.dict_set("image-path", Value::Str("/home/u/.ssh/id".into()));
        hints.dict_set("urgency", Value::Byte(1));
        let args = [
            Value::Str("app".into()),
            Value::U32(0),
            Value::Str("".into()),
            Value::Str("Hi".into()),
            Value::Str("Body".into()),
            Value::Array("s".into(), vec![]),
            hints,
            Value::I32(-1),
        ];
        let m = call(
            NOTIFICATIONS_NAME,
            NOTIFICATIONS_PATH,
            "org.freedesktop.Notifications",
            "Notify",
            &args,
        );
        let Verdict::Forward { args: Some(a), .. } = check(&Policy::default(), true, &m) else {
            panic!("expected forward")
        };
        assert_eq!(a[6].dict_get("image-path"), None);
        assert_eq!(a[6].dict_get("urgency"), Some(&Value::Byte(1)));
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
    fn rewrites_header_and_body_paths() {
        let mut m = call(
            PORTAL_NAME,
            &format!("{SESSION_PREFIX}1_5/s"),
            "org.freedesktop.portal.ScreenCast",
            "Start",
            &[
                Value::Path(format!("{SESSION_PREFIX}1_5/s")),
                Value::Str("".into()),
                opts(),
            ],
        );
        rewrite_paths(&mut m, "1_5", "1_9");
        assert_eq!(m.path.as_deref(), Some(format!("{SESSION_PREFIX}1_9/s").as_str()));
        assert_eq!(m.args().unwrap()[0], Value::Path(format!("{SESSION_PREFIX}1_9/s")));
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
        assert!(signal_forwarded(&request, "org.freedesktop.portal.Request"));
        assert!(signal_forwarded(PORTAL_PATH, "org.freedesktop.portal.Settings"));
        assert!(signal_forwarded(PORTAL_PATH, "org.freedesktop.DBus.Properties"));
        assert!(signal_forwarded(NOTIFICATIONS_PATH, "org.freedesktop.Notifications"));
        assert!(!signal_forwarded(
            "/org/freedesktop/secrets",
            "org.freedesktop.Secret.Prompt"
        ));
        assert!(!signal_forwarded(
            "/org/freedesktop/secrets",
            "org.freedesktop.DBus.Properties"
        ));
        assert!(!signal_forwarded(PORTAL_PATH, "org.freedesktop.Secret.Prompt"));
        assert!(!signal_forwarded(
            "/org/freedesktop/portal/desktopX",
            "org.freedesktop.portal.Settings"
        ));
        assert!(!signal_forwarded(PORTAL_PATH, "org.freedesktop.Notifications"));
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
        let unidentified = |iface: &str, member: &str, args: &[Value]| {
            check(
                &Policy {
                    realtime: true,
                    ..Policy::default()
                },
                false,
                &call(PORTAL_NAME, PORTAL_PATH, iface, member, args),
            )
        };
        let settings = [
            Value::Str("org.freedesktop.appearance".into()),
            Value::Str("color-scheme".into()),
        ];
        assert_eq!(
            unidentified("org.freedesktop.portal.Settings", "ReadOne", &settings),
            forward()
        );
        let open = [Value::Str("".into()), Value::Str("https://example.com".into()), opts()];
        assert_eq!(
            unidentified("org.freedesktop.portal.OpenURI", "OpenURI", &open),
            forward()
        );
        let fd = [Value::Str("".into()), Value::Fd(0), opts()];
        assert!(matches!(
            unidentified("org.freedesktop.portal.OpenURI", "OpenFile", &fd),
            Verdict::Deny(_)
        ));
        assert_eq!(
            unidentified(
                "org.freedesktop.portal.Inhibit",
                "Inhibit",
                &[Value::Str("".into()), Value::U32(8), opts()]
            ),
            forward()
        );
        // To it the file chooser does not exist, properties and all.
        assert!(matches!(
            unidentified("org.freedesktop.portal.FileChooser", "OpenFile", &[]),
            Verdict::Missing(_)
        ));
        let version = [
            Value::Str("org.freedesktop.portal.FileChooser".into()),
            Value::Str("version".into()),
        ];
        assert!(matches!(
            unidentified("org.freedesktop.DBus.Properties", "Get", &version),
            Verdict::Missing(_)
        ));
        assert_eq!(
            unidentified("org.freedesktop.DBus.Introspectable", "Introspect", &[]),
            Verdict::Introspect
        );
        assert!(UNIDENTIFIED_INTROSPECTION.contains("org.freedesktop.portal.Settings"));
        assert!(!UNIDENTIFIED_INTROSPECTION.contains("FileChooser"));
        assert!(matches!(
            unidentified("org.freedesktop.portal.Notification", "AddNotification", &[]),
            Verdict::Missing(_)
        ));
    }
}
