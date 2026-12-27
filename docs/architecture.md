# Architecture

psbox is one binary. The same `psbox` is the client (`run`, `status`,
`install`, ...) and, as `psbox supervise <key>`, the supervisor of one
sandbox.

## Process model

```
psbox run <name>  --seqpacket + SCM_RIGHTS-->  psbox@<key>.service (socket-activated, Delegate=yes)
                                               supervisor: owns user + mount namespaces and the cgroup subtree
                                                 |- forker thread  (joined to the sandbox PID namespace)
                                                 |- infra/init/       init (PID 1)
                                                 |- infra/bus/        the private dbus-daemon and the services it activates
                                                 |- infra/display/    xwayland-satellite and Xwayland, psbox decorations
                                                 |- infra/connector/  the host bus connector
                                                 '- workload/launch-<n>/  one launch: what `run` or `task` started, and its children
```

- The supervisor creates its user and mount namespaces as it starts, before
  any thread exists, maps only the caller's uid and gid, and restricts itself
  to a Landlock domain that handles no filesystem rights and only sets the
  abstract-socket and signal scopes. Because no filesystem access is
  handled, Landlock does not block its mount syscalls. Everything started
  later inherits the scopes.
- The supervisor itself (with `pasta`) runs in `supervisor/`.
- `init` is cloned with `CLONE_NEWPID | CLONE_INTO_CGROUP | CLONE_PIDFD`. It
  unshares mount and IPC namespaces (and network, unless the sandbox uses the host's),
  builds the root on a detached tmpfs with `open_tree`, `fsopen`/`fsmount`,
  `move_mount`, and `mount_setattr`, pivots, hands the supervisor writable
  clones of the read-only root and `/dev` mounts, drops every capability,
  and reaps.
- A process that unshares its PID namespace can no longer create threads,
  so only the forker thread joins the sandbox PID namespace. Spawns are
  cloned there with `CLONE_INTO_CGROUP | CLONE_PIDFD`. The child joins the
  mount, IPC, and network namespaces through the init pidfd, starts a
  session, applies seccomp, and execs. The supervisor is the real parent of
  every app, so exit codes and signals pass straight through.
- Each launch gets a cgroup of its own, `workload/launch-<n>`. The launch,
  the bus, and the display helpers unshare a cgroup namespace right after
  they are cloned, so their cgroup is the root of what they see. psbox
  requires the cgroup2 hierarchy to be mounted with `nsdelegate` (systemd's
  default), which makes a cgroup namespace a delegation boundary: no
  process in it can move itself or a child into another cgroup. So a
  process's cgroup tells which launch it belongs to, which is how the
  gateway finds its [portal identity](#portal-identity). A finished
  launch's cgroup is removed.
- The sandbox is idle when no launch cgroup is populated and no client is
  connected; after `idle-timeout` seconds of that, the supervisor stops.

## Supervisors and units

Supervisors are started by systemd socket activation through two template
user units: `psbox@.socket`, listening on
`$XDG_RUNTIME_DIR/psbox/<key>.sock`, and `psbox@.service`
(`ExecStart=/usr/bin/psbox supervise %i`, `Delegate=yes`, `KillMode=mixed`).
`run` starts the socket unit over D-Bus when needed, and the first
connection starts the service. When a sandbox stops for being idle, its
socket keeps listening, so the next launch starts it again. `status`,
`mount`, and `stop` ask systemd whether the service is active first, so they
never start a sandbox.

Supervisor keys name sockets, units (`psbox@<key>`), and logs:

| Key | Supervisor of |
| --- | --- |
| `<sandbox>` | The sandbox's default instance |
| `<sandbox>.instance-<name>` | A named instance (`-i`) |
| `<sandbox>.task-<task>` | A task |
| `sandbox.<16 hex digits>` | An unnamed sandbox |

Supervisors get the user manager's environment (for example
`WAYLAND_DISPLAY`, imported by GNOME). Logs: `journalctl --user -u
psbox@<key>`.

Clients and supervisors talk over the `SOCK_SEQPACKET` socket: one JSON
message per packet, sized from the kernel on receive, with file descriptors
(the command's stdio) passed as `SCM_RIGHTS`. If a task's exit reply hits the
kernel's packet limit (`EMSGSIZE`), the supervisor resends the exit status
with a warning in place of the writable share list. A launch client sends
only allowlisted environment variables (see
[configuration.md](configuration.md#environment)), and the supervisor checks
them on receipt.

## Plans and the startup check

A sandbox config, evaluated (see below), and the host's facts (paths,
sockets, whether `pasta` is installed) make a plan: the mounts,
environment, apps, bus, display, and network the sandbox gets. The client builds the plan before starting a
sandbox and runs the [startup check](cli.md#the-startup-check) on it; the
supervisor builds it again from the same config and repeats the check
before creating anything.

Configs are Jsonnet, evaluated in process with `rsjsonnet-lang`: psbox's
library (`import 'psbox'`) composes its base, the profiles, the file, and
any `-c` settings into one object, and each task's config is that object
with the task's overrides added. Rust gets the manifested JSON and
validates it strictly, filling in defaults. Every file the evaluation reads
is opened once, checked to be a regular file outside the places the sandbox
can write, and read through the descriptor that was checked; after
evaluating, the files are checked again against the places the result
makes writable (see [configuration.md](configuration.md#what-a-config-may-read)).

The supervisor watches the directories of the files the config read, and
the nearest existing parent of an import that was missing, with inotify.
A change re-evaluates the config; an unchanged result does nothing.

When the config changes, the supervisor builds a new plan and compares it
with the running one: mounts that can change live are attached and
detached, and anything else marks the sandbox for a restart when idle (see
[configuration.md](configuration.md#live-changes)).

## Live mounts

The supervisor clones the host tree (`open_tree`), creates the mount point
through the sandbox's own view (`/proc/<init>/root`) or the writable clones
of the root, and a short-lived helper joins the mount namespace and attaches
it with `move_mount`. The helper resolves every path it attaches to,
replaces, or detaches inside the sandbox's root without following symlinks,
so an app cannot redirect it by renaming directories. Detaching a mount
detaches what is mounted beneath it, so mounts beneath a changed one,
including live ones, are attached again with it. `umount` matches the exact
Unix destination path (even with invalid UTF-8 bytes) and detaches the top
live mount recorded there.

Forwarded host sockets (Wayland, `pipewire-0`, `pulse/native`) are attached
when they first appear, and re-attached when their server creates them
again, with `MOVE_MOUNT_BENEATH` so the swap is atomic.

An overlay's upper and work directories live on a detached tmpfs that only
the overlay holds. When a task finishes, its supervisor returns the writable
share paths from the task's startup config, and `psbox task` sends those
paths in a refresh request to each running instance of the sandbox. Each
instance's supervisor refreshes its current overlays whose lower directories
overlap those paths: each matching overlay is prepared in a detached tree
with its child mounts, and either attached for the first time if optional
and previously absent or swapped atomically for its existing tree. A failure
to refresh one overlay does not stop the rest.

## Devices

The supervisor subscribes to processed host udev events on
`NETLINK_KOBJECT_UEVENT` multicast group 2 before entering its user
namespace or enumerating devices. The monitor requires a userspace
multicast sender and kernel-supplied credentials. The host network
namespace's kernel requires `CAP_NET_ADMIN` to send to group 2. The
credential UID can be unmapped in the supervisor's user namespace. The
monitor ignores block devices. Among parent events without device nodes,
it handles only successful change events on `sound/cardN` with
`SOUND_INITIALIZED=1` and ignores the rest.

Each processed character-device event prompts a fresh read of that
device number. The supervisor checks the current udev database, sysfs,
the host node, and the configured classes. Failed events can prompt
withdrawal but cannot publish or add links. The supervisor also checks
the union of host and recorded keys before accepting clients, after a live
config reload, and once per batch of malformed, truncated, or lost trusted
events. The watcher logs the first such batch. These scans are best effort.
They skip publication while a device has a processing or worker failure
marker and do not wait for the host udev queue. Udev can write the database
before it finishes with a device, so a scan can publish a valid node before
udev has set its final permissions.

The supervisor checks that a cloned node is still the expected character
device and inode, and rechecks its eligibility before attaching it at
`/dev/.psbox/c<maj>-<min>`. It publishes the node and its matching host
aliases before sending add. Udev database entries claim aliases. The
supervisor exposes a claim only if the host alias resolves to the verified
node. Unsupported or reserved alias names are skipped. An event can also
prompt a check of the current target or prior owner of an affected alias.
A failed hint can withdraw an alias from its prior owner. Changes to an
input event node also recheck hidraw nodes that depend on its gamepad
classification.
Scans restore missing links for the current target. If the device name,
filesystem, and inode are unchanged and policy still allows the device,
the supervisor keeps its mount and updates links and cached metadata
without sending a notification.
A replacement with the same device number removes the old mount and
sends remove before attaching the replacement. An absent, invalid, or
disallowed device is withdrawn. The watcher and config reloads share one
reconcile lock. Supervisor status uses a snapshot of that state.

The init tries to create a nonblocking, close-on-exec netlink sender in its
private network namespace. The ready handshake includes the root and device
mount handles and explicitly reports whether it carries the sender. If
sender setup fails, init logs the error, and launches and device mounts
remain available. Init closes its copy before dropping capabilities. The
supervisor sends through that socket using its capabilities in the owning
user namespace, without joining the network namespace per event. Apps
inherit neither the socket nor capabilities. Trusted infrastructure, such
as pasta and the connector, can also hold capabilities. With private
networking, init checks `/run/udev/control` after pivoting into the sandbox
root and reports whether it is visible. If lookup fails, init logs the
error and reports the path as unavailable. Libudev requires that path to
subscribe when `/dev` is a private tmpfs. When the sender is available, the
supervisor logs an unavailable path and still sends to raw netlink listeners.
Host networking uses neither the sender nor the lookup.
Private-namespace notifications target libudev 252 or newer. Older versions
can reject the sender's identity.

Notifications use the 40-byte libudev header, including subsystem and
device-type hashes and tag bloom bits, followed by NUL-separated properties.
Generated identity, action, tags, exposed aliases, and a nonzero local
sequence number describe the published device. The supervisor retains public
properties from sysfs and the udev database, including `PRODUCT`, `BUSNUM`,
`LIBINPUT_*`, and `WL_SEAT`, and omits internal properties and event bookkeeping.
Current sysfs supplies optional identity such as `DEVTYPE` and `DRIVER`.
`UDEV_DATABASE_VERSION=1` preserves the distinction between `TAGS` and
`CURRENT_TAGS`. Both add and remove send failures are logged, and a failed
add notification keeps the published device mounted. A remove notification
is sent only after detach succeeds and uses cached metadata even when host
sysfs and database records are gone.

In a private network namespace, the supervisor also sends a sound card
change notification when udev signals `SOUND_INITIALIZED=1` with a
successful change event on `sound/cardN`. It does so only when the
matching `/dev/snd/controlCN` is already published for that exact card.
This lets ALSA applications discover the card once udev finishes
processing its nodes. The notification uses the card's own udev properties
and grants no device access.

Failed link publication rolls back the mount and any links already made.
The supervisor sends remove only for a device that was fully published
and whose cleanup succeeded, even if sending its add failed. If cleanup
fails, the supervisor logs the error, keeps the record, and tries again
when a later event or scan checks that key. It cannot attach another node
for that key until cleanup succeeds. A failed detach can leave the old
device reachable through its hidden mount. Status lists that path once
the public name has been removed. Open device descriptors may remain
usable even after a successful detach.

The supervisor logs a watch failure and keeps serving launches and running
workloads. After the watcher stops, live config reloads can still reconcile
devices.

The wire format and ordering follow the primary descriptions in
[systemd's device monitor](https://github.com/systemd/systemd/blob/v252/src/libsystemd/sd-device/device-monitor.c),
[udev worker](https://github.com/systemd/systemd/blob/main/src/udev/udev-worker.c),
[Linux device registration](https://github.com/torvalds/linux/blob/master/drivers/base/core.c),
and [Linux netlink](https://github.com/torvalds/linux/blob/master/net/netlink/af_netlink.c).

## D-Bus

Each sandbox with the private bus (`dbus.mode: 'portal'`) runs a private
`dbus-daemon` in `infra/bus` with a psbox-written configuration. Its
activatable services come from separate filtered directories of links to
eligible host `.service` files (minus portals, notifications,
`org.freedesktop.systemd1`, and `dbus.talk` names), with
`/usr/local/share/dbus-1/services` before `/usr/share/dbus-1/services`,
followed by the sandbox's own `~/.local/share/dbus-1/services`; keeping the
host directories separate lets files with the same basename and different
service names coexist. A plain private bus
would activate `xdg-desktop-portal` inside the sandbox from the host's
service files; leaving portal services out makes portal names always reach
the gateway.

The supervisor's gateway owns `org.freedesktop.portal.Desktop` and
`org.freedesktop.Notifications` on that bus. Each sandbox client that calls
them gets its own host connection, which registers the client's
[portal identity](#portal-identity), when it has one, so host services see
per-client lifetimes and portal request and session paths map one-to-one onto the
paths the client predicted from its own name. A client's host connection
closes when the client leaves the private bus, which ends its inhibitors
and sessions; only an open OpenURI request keeps it open until answered,
because the host portal cancels a request whose caller disconnects and
callers such as `gdbus call` exit as soon as they have the request, which
would close the app chooser (shown when no default app is set) before the
user picks an app. If the host portal disappears, is replaced, or disconnects after
returning a request handle, the gateway ends outstanding file chooser,
`Screenshot.Screenshot`, `Screenshot.PickColor`, and OpenURI requests with a
directed `Response` signal of code `2` and empty results, so a waiting
client is not left hanging. The gateway reads the policy
from the current plan for each call, so device-class changes (Camera,
Realtime) apply live. The policy is in [isolation.md](isolation.md#d-bus).

GLib and `xdg-open` run a link's local handler before they try the
portal, and the host's desktop entries are visible in `/usr`, so a
sandboxed app would start the host's browser inside its own sandbox. With a
session bus, the root has the psbox executable (bound read-only at
`/run/psbox/bin/psbox`), and a `mimeapps.list` and desktop entry in
`/run/psbox` that make `psbox open-uri` the handler for the schemes
`links` sends to the host; `XDG_CONFIG_DIRS` and `XDG_DATA_DIRS` find
them first. `psbox open-uri` calls `OpenURI.OpenURI` on the session bus
with the caller's `XDG_ACTIVATION_TOKEN` and waits for the request's
`Response` (with `mode: 'host'` it talks to the host portal directly, with
no gateway to keep the request open). The host portal opens the link with
the host's default app, which for a sandbox installed with `psbox install`
is `psbox run`.

The host portal identifies a client by the process that opened its host
connection and reads the process ids a client passes (Realtime) in that
process's PID namespace, as it does for Flatpak apps. So the connector opens
the host connections: a process forked on the forker thread into the
sandbox's PID namespace and `infra/connector`, started on first use, that
connects a socket to the host bus for each request and passes it back. It
joins the sandbox's mount namespace (and network namespace, when the sandbox
has one) and reaches the host bus through a descriptor for its socket
opened before the fork, so its `/proc` entries show only the sandbox's view.
It keeps the supervisor's capabilities, so sandbox processes, which have
none, cannot ptrace it or open its descriptors; the host portal, which runs
as the owner of the supervisor's user namespace, can read its `/proc` entry.
It starts with the signals that dump core blocked, ignores them before
unblocking them, and sets its core dump limit to the lower of its inherited
hard limit and one byte, so signals from the sandbox cannot make it dump the
supervisor's memory on the host. If it exits, does not answer
within five seconds, or finds its socket refusing connections (the host bus
made a new one), a new one is started for that client.

Each `dbus.talk` name gets its own gateway connection to the private bus,
which owns that name: GDBus proxies call the owner's unique name, which is
then unambiguous, and the bus accepts a reply only from the connection that
was called. Calls to it go out through the caller's host connection
unchanged. Only signals from the current owners of
`org.freedesktop.portal.Desktop` and `org.freedesktop.Notifications` on
portal or notification objects and interfaces (`org.freedesktop.portal.*`,
`org.freedesktop.Notifications`, and `org.freedesktop.DBus.Properties`) are
forwarded; signals from other host services are dropped.

D-Bus connections, framing, and serialization use `zbus` (in the gateway,
the systemd user-manager client, `psbox open-uri`, and the portal identity
probe, which uses `zruntime` for probe timeouts and retries); `portal.rs`
owns the portal policy filter and request/session path rewriting. The
gateway validates each message body before forwarding: a message with an
invalid body is skipped without ending the connection (a method call gets
`InvalidArgs`, and a waiting caller gets `Failed` for an invalid host
reply). Forwarded messages keep their original byte order (little- or
big-endian), relaying unchanged bodies raw with cloned file descriptors
and re-encoding only policy- or path-rewritten bodies.

The host bus, for the gateway and for `mode: 'host'`, is `PSBOX_HOST_BUS`
when set (used for headless tests), else `DBUS_SESSION_BUS_ADDRESS`, else
`$XDG_RUNTIME_DIR/bus`. It must be a `unix:path=` address: the abstract-socket
scope means a host bus at an abstract address cannot be reached.

## Portal identity

The host portal identifies an unsandboxed app by the systemd unit it runs
in, and a Flatpak app by its sandbox; a psbox process is neither, so the
gateway registers each client's host connection with
`org.freedesktop.host.portal.Registry.Register` under its launch's
identity (see [configuration.md](configuration.md#portal-identity) for
which launch gets which).

When a launch starts, the supervisor calls `Register` with the candidate id
on a host bus connection of its own, which it then closes: the host portal
accepts the id only when it has an application entry with it. `App info
not found` means it has none, so the launch runs without an identity; no
portal on the host bus means none can be registered; any other error is
retried for up to 25 seconds (a portal that is starting), then the launch
fails. An id whose installed entry psbox tagged for another sandbox is not
used. A launch without an identity gets none of the portal environment
variables (`GTK_USE_PORTAL` and the like), so its toolkit uses its own
dialogs; values the config sets for them are dropped, with a log line.

When a client first calls a portal, the gateway asks the private bus for
its credentials (`GetConnectionCredentials`, whose `ProcessFD` is a pidfd),
reads the process's cgroup through `/proc` and checks the pidfd again, so a
reused pid is never taken for it, and maps the cgroup to a launch, or to
`infra/bus` for services the bus started. The new host connection
registers that identity before it carries anything, and the gateway pins
the unique name of the portal that answered; if the portal's owner
changes, the gateway registers again and holds the client's calls until it
replies. A client without an identity reaches only the portals listed in
[isolation.md](isolation.md#d-bus); other portal interfaces answer
`UnknownInterface`, and introspection shows only those.

## Xwayland

With `xwayland` on (and a Wayland socket), the supervisor picks a display
number `N`, creates the sandbox's X socket itself as a filesystem socket at
`/tmp/.X11-unix/XN` (on a tmpfs of its own, even when `/tmp` is a share),
and sets `DISPLAY=:N` for everything it starts. The first connection starts
`xwayland-satellite :N -listenfd 3 -nolisten local` in `infra/display`;
it runs a rootless Xwayland and turns each X11 window into a Wayland window
on the host compositor. If it exits, the next X client starts it again.

With `builtin`, satellite's `WAYLAND_DISPLAY` is
`/tmp/.X11-unix/psbox-wayland-N` instead of the host's socket, on the X
socket's own tmpfs, so it is never in a share. The supervisor accepts
satellite's connection there, closing any from another
process (by `SO_PEERCRED`), and starts `psbox decorations` in `infra/display` with
it, from the psbox bound at `/run/psbox/bin/psbox`. A ready-made socket
(`WAYLAND_SOCKET`) would not do: satellite starts Xwayland with its own
environment and descriptors before it connects, and Xwayland would take
the socket. When satellite exits, `psbox decorations` is stopped with it.

`psbox decorations` connects to the host compositor and passes satellite's
requests and events through, translating object ids between the two
connections. It offers satellite only the globals satellite uses, and when
the compositor has no `zxdg_decoration_manager_v1` (GNOME), its own. A
window that asks for server-side decorations gets a frame from
sctk-adwaita: subsurfaces of the window's surface on the proxy's own
connection, drawn before each commit of the window, with the window
geometry extended to take in the title bar. The proxy keeps the rest
consistent: configured sizes, size limits, and `configure_bounds` leave out
the title bar; popups are placed relative to the X11 window below it; and
pointer, touch, tablet, and drag events over a frame do not reach
satellite. The proxy's own seat drives the frames: its pointer moves,
resizes, maximizes, minimizes, and shows the window menu through the
window's `xdg_toplevel`, and the close button sends satellite the
toplevel's `close`. sctk-adwaita runs `dbus-send` (the color scheme, once
per proxy, and the button layout, from the settings portal, with a
100 ms timeout), `gsettings` (the title bar font), and `fc-match` inside
the sandbox, the last three for each new frame, and the proxy waits for
them; without them it falls back to a light theme, the default layout, and
its built-in font.

For `xwayland.scale`, the proxy rewrites the scale satellite sees, per
output. Satellite sizes the X screen from an output's current mode and
works at `wl_output.scale`, overridden by a window's
`wp_fractional_scale_v1.preferred_scale`. With `round-up`, the preferred
scale is rounded up to a whole one and the mode becomes the output's
logical size times that scale (2880x1920 at 150% becomes 3840x2560); with
`compositor`, both scales become 1 (and `wl_surface.preferred_buffer_scale`
too) and the mode becomes the logical size. The whole scale is the
compositor's `wl_output.scale`, and a mode that already is the logical size
times it stays as it is. The proxy holds the current mode until the
output's `done` (or, below xdg-output version 3, the end of a logical size
change), so it goes out with the scale and logical size of the same change,
and with it a `zxdg_output_v1.logical_size`, which is what satellite passes
on to Xwayland. The logical size is the one satellite's own
`zxdg_output_v1` reports, and until it has one, the one the proxy's own
connection reports (read before satellite's first request, and kept up to
date). A compositor without `zxdg_output_manager_v1` gets `native`, with a
line in the log. Title bars are drawn at the real scale.

X clients (libxcb, and Xlib through it) try the abstract socket
`@/tmp/.X11-unix/XN` before the file and fall back to the file only when
that name does not exist. With `network.mode: 'host'` the sandbox shares the
host's abstract names, and Landlock refuses connections to the host's X
servers, which clients treat as fatal. So `N` is the first number from 28787
(`0x7073`, "ps" in ASCII) up to 59535 that has no abstract X socket in
`/proc/net/unix` when the supervisor starts; reading it claims nothing on
the host. `status` shows it. A host X server started later on the same
number would break new X clients in that sandbox until it restarts.

## Network

`isolated` sandboxes get `pasta` attached to their network namespace:
outbound connections only (no port forwarding either way, no route to the
host's loopback), and DNS relayed to the host's resolver through
`169.254.1.1`, which a generated `/etc/resolv.conf` names. `pasta` stays on
the host side, in the supervisor's cgroup and mount namespace, and gets
`CAP_SYS_ADMIN` (to enter the sandbox's network namespace) and the network
capabilities it needs, in the supervisor's user namespace. `host` sandboxes
see the host's `/run/systemd/resolve` for name lookups.

## Source layout

| Module | Concern |
| --- | --- |
| `lib.rs`, `main.rs` | Command line and dispatch (`main.rs` only calls the library) |
| `cli.rs`, `ui.rs` | Reporting commands and terminal output |
| `client.rs`, `unnamed.rs` | The client side of `run`, `task`, and `sandbox` |
| `jsonnet.rs`, `spec.rs`, `plan.rs` | Evaluating and validating configs; plans and the startup check |
| `supervisor.rs` | Supervisor startup, process launches, live config changes, and idle shutdown |
| `supervisor/device.rs` | Device mounts, links, and notifications when the published devices change |
| `root.rs`, `spawn.rs`, `forker.rs`, `inject.rs` | The sandbox root, spawning, and joining the sandbox's namespaces |
| `sys/` | Namespaces, the mount API, Landlock, seccomp, cgroups, inotify, file descriptors |
| `bus.rs`, `gateway.rs`, `gateway/`, `connector.rs`, `portal.rs`, `identity.rs`, `dbus/` | The private bus, the `zbus`-backed gateway and its connector, the portal policy filter, portal identities, and D-Bus Unix address connections |
| `devices.rs`, `devices/udev.rs` | Device discovery and classification, netlink sockets, and the libudev message format |
| `systemd.rs` | The systemd user manager and host version lookup |
| `x11.rs`, `desktop.rs`, `install.rs`, `protocol.rs` | Xwayland, desktop entries, and the client protocol |
| `decorations/` | `psbox decorations`: the Wayland proxy between satellite and the compositor, and the title bars it draws |
| `fuzz.rs` | Entry points for the fuzz targets (built only for them) |
