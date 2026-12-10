//! Entry points for the fuzz targets in `fuzz/`. Each one feeds arbitrary
//! bytes to a parser that reads input psbox does not control, and must
//! never panic, whatever the input.

use crate::plan::{HostEnv, Identity, Plan};
use crate::protocol::{Request, Response};
use crate::spec::Spec;

/// An evaluated sandbox config (the JSON Jsonnet evaluation yields), and
/// when it is valid, the plans built from it.
pub fn config(data: &[u8]) {
    let Ok(value) = serde_json::from_slice::<serde_json::Value>(data) else {
        return;
    };
    let tasks = value
        .get("task")
        .and_then(|t| t.as_object())
        .map(|t| {
            let mut inherited = value.clone();
            let config = inherited
                .as_object_mut()
                .expect("a config with a task table is an object");
            config.remove("app");
            config.remove("task");
            t.iter()
                .filter(|(_, v)| v.is_object())
                .map(|(k, _)| (k.clone(), inherited.clone()))
                .collect()
        })
        .unwrap_or_default();
    let host_entry = |id: &str| id == "app";
    let ctx = crate::spec::Context {
        name: Some("app"),
        storage: Some("/home/u/Sandbox/app".into()),
        host_entry: &host_entry,
    };
    let Ok(spec) = Spec::from_json(&value, &tasks, &ctx) else {
        return;
    };
    let host = HostEnv {
        uid: 1000,
        gid: 1000,
        user: "u".into(),
        home: "/home/u".into(),
        runtime_dir: "/run/user/1000".into(),
        wayland_socket: Some("/run/user/1000/wayland-0".into()),
        session_bus: Some("/run/user/1000/bus".into()),
        config_dir: "/home/u/.config/psbox".into(),
        root: "/home/u/Sandbox".into(),
        pasta: true,
        exe: "/usr/bin/psbox".into(),
    };
    let id = Identity::Instance {
        sandbox: "app".into(),
        instance: None,
    };
    let _ = Plan::build(&id, &spec, &host);
    for task in spec.task.keys() {
        let id = Identity::Task {
            sandbox: "app".into(),
            task: task.clone(),
        };
        let _ = Plan::build(&id, &spec, &host);
    }
}

/// A request or response on a supervisor socket.
pub fn protocol(data: &[u8]) {
    let _ = serde_json::from_slice::<Request>(data);
    let _ = serde_json::from_slice::<Response>(data);
}

/// Portal policy and request path rewriting for a D-Bus message.
pub fn dbus_message(data: &[u8]) {
    use crate::portal::{self, Policy, Verdict};
    use zbus::{Message, message::Type};

    let Ok(msg) = Message::from_parts(data.to_vec(), &mut Vec::new()) else {
        return;
    };
    let _ = portal::rewrite_body(&msg, None, "1_5", "1_9");
    if msg.message_type() != Type::MethodCall {
        return;
    }
    let header = msg.header();
    let dest = header.destination().map(|dest| dest.as_str()).unwrap_or_default();
    let path = header.path().map(|path| path.as_str()).unwrap_or_default();
    let Some(service) = portal::service_for(dest, ":1.0", path) else {
        return;
    };
    let policy = Policy {
        camera: true,
        realtime: true,
        ..Policy::default()
    };
    for identified in [true, false] {
        if let Verdict::Forward { args: Some(args), .. } = portal::check(&policy, identified, service, &msg) {
            let _ = portal::rewrite_body(&msg, Some(args), "1_5", "1_9");
        }
    }
}

/// A host desktop entry, rewritten the way `psbox install` does.
pub fn desktop_entry(data: &[u8]) {
    let Ok(text) = std::str::from_utf8(data) else {
        return;
    };
    let Ok(entry) = crate::desktop::Entry::parse(text) else {
        return;
    };
    let _ = entry.render("app");
    for section in entry.exec_sections() {
        if let Some(exec) = entry.get(&section, "Exec") {
            let _ = crate::desktop::launch_for(exec, &[]);
        }
    }
}

/// Requests from xwayland-satellite, as `psbox decorations` reads them:
/// parsed by the signatures of interfaces that between them take every
/// argument type, and written back.
pub fn wayland_message(data: &[u8]) {
    use wayland_client::Proxy;
    use wayland_client::protocol::{wl_registry, wl_shm, wl_surface};
    use wayland_protocols::xdg::shell::client::{xdg_positioner, xdg_toplevel};

    let interfaces = [
        wl_registry::WlRegistry::interface(),
        wl_surface::WlSurface::interface(),
        wl_shm::WlShm::interface(),
        xdg_positioner::XdgPositioner::interface(),
        xdg_toplevel::XdgToplevel::interface(),
    ];
    let mut rest = data;
    let mut fds = std::collections::VecDeque::new();
    while let Ok(Some((msg, size))) = crate::decorations::wire::parse(rest, &mut fds, |sender, opcode| {
        let iface = interfaces[sender as usize % interfaces.len()];
        Some(iface.requests.get(usize::from(opcode))?.signature)
    }) {
        let _ = crate::decorations::wire::write(msg, &mut Vec::new(), &mut Vec::new());
        rest = &rest[size..];
    }
}

/// Processed udev packets and host database records.
pub fn udev(data: &[u8]) {
    crate::devices::fuzz(data);
}
