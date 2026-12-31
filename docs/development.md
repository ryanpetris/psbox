# Development

## Build and check

Run from the repository root:

```sh
make build              # debug build
make test               # cargo test
make test/completions   # Bash and Zsh completion tests
make fmt                # cargo fmt
make check              # fmt check, clippy (native, amd64 and arm64 musl), tests, completions, cargo-deny
make release            # static release binaries for both targets
make dev/install        # debug build plus user units pointing at it
```

`make check` must pass before a change is complete. It needs the
`x86_64-unknown-linux-musl` and `aarch64-unknown-linux-musl` targets
(`rustup target add ...`) and `cargo-deny` (`cargo install --locked
cargo-deny`). Both musl targets link with Rust's own `rust-lld`
(`.cargo/config.toml`), so no cross C toolchain is needed.

`make check` also runs `make test/completions`, which needs Bash and Zsh
with the `zsh/zpty` module. The tests press Tab in fresh shells to exercise
completion.

`make dev/install` installs `psbox@.socket` and `psbox@.service` into
`$XDG_CONFIG_HOME/systemd/user` with `ExecStart` pointing at
`target/debug/psbox`, overriding packaged units, and reloads the user
manager. After moving the checkout, run it again, and `target/debug/psbox
install` to rewrite desktop entries that name the old path.

## Native device monitor test

Run `make test/devices` as an ordinary user. The fixture needs Linux 6.5 or
newer, unprivileged user, PID, mount, and network namespaces, read-write
access to `/dev/null`, `unshare` with `--keep-caps`, GNU `timeout`, Python 3 with
`ctypes`, and `libudev.so.1` from systemd 252 or newer. The 6.5 minimum
applies to this fixture. The distribution packages run the ordinary Cargo
test suite.

The sender receives a processed event exceeding 8 KiB on a private test
network, reads fixture sysfs and udev records, and publishes a bind mount
of `/dev/null` as a gamepad. A capability-free libudev monitor opens the
event node and its alias on add. It measures both the add packet and the
cached remove packet after detach above that threshold, and checks each
packet's subsystem, properties (including the final property), and current
and historical tags. A forced detach failure leaves the listener running
until cleanup succeeds. For a sound card, the monitor receives the control
node add and then the card change, and verifies it can open the control
node. Separate network namespaces keep both directions of test traffic off
the host.

This test covers device publication and monitor delivery. Physical input
and RetroArch controller discovery require a real controller and application.

## Gateway integration test

Run the ignored two-private-bus gateway test with:

```sh
cargo test gateway::integration::two_private_buses -- --ignored --exact
```

It needs `dbus-daemon` with `ProcessFD` support, `python3`, `dbus-python`,
and PyGObject (`gi.repository.GLib`).

The test starts two disposable `dbus-daemon` session buses (`host` and
`private`) under `/tmp` and attaches the gateway between them with a
`dbus.talk` name. It checks per-client host connections and portal identity
registration, bidirectional file-descriptor passing on `dbus.talk`,
`FileChooser` request/response path and URI rewriting, `Screenshot.PickColor`
RGB responses, portal owner replacement with queued `OpenURI` calls,
`OpenURI`-only host connection retention after client departure (not
`FileChooser` or `Screenshot.PickColor`), directed `Response` code `2`
signals for open `FileChooser`, `Screenshot.Screenshot`, and
`Screenshot.PickColor` requests on portal replacement or host bus
disconnect, and `NoReply` errors when the host bus disconnects.

## Session bus activation test

Run the ignored session bus activation test with:

```sh
cargo test --lib bus::tests::activates_services_in_directory_order -- --ignored --exact
```

It needs `dbus-daemon` and `dbus-send`.

The test writes a disposable bus configuration under `/tmp` with separate
filtered directories for `/usr/local/share/dbus-1/services` and
`/usr/share/dbus-1/services` alongside a sandbox
`~/.local/share/dbus-1/services`, starts `dbus-daemon`, and calls
`StartServiceByName` through `dbus-send`. It checks actual service
activation, same-basename coexistence across the two host service
directories, and directory precedence in the order
`/usr/local/share/dbus-1/services`, `/usr/share/dbus-1/services`, and
`~/.local/share/dbus-1/services`.

## Fuzzing

`fuzz/` is a separate crate (its own workspace) with libFuzzer targets for
the parsers that read input psbox does not control:

| Target | Input |
| --- | --- |
| `config` | An evaluated sandbox config (its JSON), validated, and the plan built from it |
| `protocol` | A request or response on a supervisor socket |
| `dbus_message` | A D-Bus message parsed by `zbus`, checked by psbox's portal policy filter (for identified and unidentified callers) and rewritten for request/session paths |
| `desktop_entry` | A host desktop entry, rewritten as `install` does |
| `wayland_message` | A Wayland request from xwayland-satellite, parsed as `psbox decorations` does and written back |
| `udev` | A processed udev notification or a device record from the host udev database |

The targets call `psbox::fuzz`, which is compiled only with `--cfg fuzzing`
(set by cargo-fuzz). With a nightly toolchain and `cargo-fuzz`:

```sh
make fuzz FUZZ_TIME=300                       # each target for 300 s
cd fuzz && cargo +nightly fuzz run dbus_message corpus/dbus_message
```

A crash leaves its input in `fuzz/artifacts/<target>/`; add it as a
regression test beside the code it broke.

## GUI tests without a session

`scripts/headless-gnome.sh` runs GNOME Shell headless with its own Wayland
socket, a private session bus, in-memory GSettings, and temporary XDG
directories, so it never touches a real session or settings.
`scripts/gnome-shell-probe.py` takes screenshots and lists windows as the
shell sees them (it claims an allowlisted name on that private bus).

Supervisors take their environment from the user manager, so point it at the
test instance while testing:

```sh
scripts/headless-gnome.sh psbox-test-0 &        # prints the bus file path
systemctl --user set-environment WAYLAND_DISPLAY=psbox-test-0 PSBOX_HOST_BUS="$(cat /var/tmp/psbox-gnome.XXXXXX/bus)"
psbox run demo -c calc &
scripts/gnome-shell-probe.py /var/tmp/psbox-gnome.XXXXXX/bus windows
scripts/gnome-shell-probe.py /var/tmp/psbox-gnome.XXXXXX/bus shot /tmp/shot.png
systemctl --user unset-environment WAYLAND_DISPLAY PSBOX_HOST_BUS
```

## Verified behavior

Verified beyond the unit tests on Linux 7.2 with GNOME, unless an entry notes another environment:

| Area | Result |
| --- | --- |
| Root built from a plan: read-only `/usr`, `/etc`, `/sys`; private `/tmp`, `/var/tmp`, runtime dir; private home | Works |
| `/dev`: read-only tmpfs with base nodes, private `devpts` and `/dev/shm` | Works; `touch /dev/x` gives `EROFS` |
| Mount modes `read-only`, `read-write`, `overlay` (writes discarded), `empty` (mask) | Work |
| Agentless spawn: the supervisor is the real parent; exit codes and signals pass through | Works |
| Spawned processes: no capabilities, `NoNewPrivs`, seccomp filter | Works |
| 32-bit programs (`/usr/lib32/ld-linux.so.2`): killed by `SIGSYS` by default, run with `sandbox.32-bit=true` | Works |
| `psbox sandbox`: tmpfs or given home, `--bind SRC:DST`, `--ro-bind`, `--env`, `--no-display`, exit status, no units or settings left behind | Works |
| Startup check: every missing path, setting, and config error at once; `--create-dirs` and directories created in the sandbox root | Works |
| `dbus.mode: 'host'`: host session and system buses reachable | Works |
| Nested `bwrap` (glycin image loaders through gdk-pixbuf); psbox mounts stay locked in nested namespaces | Works |
| Landlock abstract-socket scope: host abstract sockets unreachable | `EPERM` |
| Processes started separately in one sandbox reach each other's abstract sockets and signal each other | Works |
| Live mount and unmount, seen by an already-running process | Works |
| GPU render nodes published through `/dev/.psbox` and symlinks (including `by-path` links) | Works |
| Device hotplug: a security key plugged in while a browser runs appears in the sandbox and works for passkeys | Works |
| Idle stop after `idle-timeout` with no workload; socket kept for the next launch | Works |
| GTK 4 apps on headless GNOME Shell through the forwarded Wayland socket, rendering on the GPU | Works |
| Private session bus per sandbox; portal services not activated inside | Works; disposable named sandbox startup and reactivation both answer `ListNames` after readiness; `bus::tests::activates_services_in_directory_order` passes, activating `org.example.Local`, `org.example.System`, `org.example.Override`, and `org.example.Home` with same-basename coexistence and directory precedence |
| GNOME app identity: GTK apps report their real app id and group under their desktop entries | Works |
| Gateway: Settings, Inhibit, notifications (tagged with the app id), file chooser (a host file mounted at `$XDG_RUNTIME_DIR/doc/1/<name>`) | Work |
| Gateway: `Background`, `DynamicLauncher`, `file://` in `OpenURI`, other bus names | Refused and logged |
| Socket-activated supervisors: first start, concurrent first starts, idle stop, re-activation, `status`, `stop`, `stop --all` (including stray unnamed socket units) | Work; delayed stop returns failure while the service is still stopping and named reactivation works (in a real user manager via disposable test units) |
| `psbox check <sandbox>`: the sandbox and its tasks checked without starting anything | Works |
| `install` with a missing `sandboxes` directory (removes its entries) and with one that is unreadable or a file (an error, nothing changes) | Works |
| Shares through symlinks (read-write, read-only, overlay, live mount); a symlink to a missing path reported | Works |
| Network modes `isolated` (DNS and HTTPS; host loopback unreachable; gigabit throughput through pasta), `none`, `host` | Work; an `isolated` sandbox reads the generated `/etc/resolv.conf` with the pasta DNS nameserver through a host relative symlink into `/run/systemd/resolve` |
| Network default with and without pasta: `isolated`; `host (no pasta)`, the `check` warning, and the startup report | Works |
| Live config: mount added and removed under a running process; env change on the next process; `home` change restarts when idle and warns while busy; a live mount beneath a changed mount attached again | Works |
| Forwarded socket appearing late, and replaced by a restarted server | Re-attached |
| Tasks and named instances | Work; tasks stop when done and return the exit code |
| Desktop entries copied and inline, launched with `gio launch` | Grouped under their entries in GNOME |
| Xwayland on demand: `glxgears`, `xdpyinfo`, GTK apps with `GDK_BACKEND=x11`, with the host network while the host's Xwayland holds `:0` and `:1` | Work on display `:28787`; no abstract sockets |
| `xwayland.mode: 'builtin'` on headless GNOME Shell (pointer input through Mutter's RemoteDesktop API): `xev` gets an Adwaita title bar; its maximize, restore, minimize, and close buttons, a drag on the title bar, and a drag on the right edge each work, with the X11 window resized to match | Work |
| `builtin` with VLC on Qt's X11 backend: its menu bar's menus open directly below their items; a GTK app with `GDK_BACKEND=x11` keeps its own header bar, with no frame added | Work |
| `xwayland.scale` on headless GNOME Shell at 150% (2880x1920): the X screen is 2880x1920, 3840x2560, and 1920x1280 for `native`, `round-up`, and `compositor`; REAPER draws at the right size with `round-up` and `compositor` and small with `native`; VLC (Qt 5) is the right size with `round-up` and `compositor`; maximize fills the screen and menus open under their items with `round-up` and `compositor`; switching the display from 150% to 200% under `round-up` with an X11 app running takes the X screen from 3840x2560 to 2880x1920; title bars sharp at 150% | Work |
| Static builds for amd64 and arm64 (arm64 run under qemu) | Work |
| Overlay refresh after an update task: a running instance sees the new version on a fresh overlay, while a process whose working directory is in the old overlay keeps the old files | Works |
| `profiles/` created, removed, and created again while a sandbox runs | Reloads each time |
| Gateway against two private `dbus-daemon`s: a `dbus.talk` name called by name and by its unique name, an unlisted name unreachable, a big-endian call served and the gateway still serving afterwards | Works; `gateway::integration::two_private_buses` passes, and live sandboxes (native and static `x86_64` binaries) register two app ids on separate host connections, pass an fd, and read a file-chooser mount through the connector against a disposable test portal |
| `dbus.talk` on the session bus: a host name called by name and by its unique name, alongside the portal; an unlisted name never reaches the host | Works |
| Realtime with `audio`: `MakeThreadRealtimeWithPID` and `MakeThreadHighPriorityWithPID` on sandbox processes; an id not in the sandbox refused by the host portal | Works (`SCHED_RR` and nice -10 on the host) |
| The connector from inside the sandbox: ptrace, `pidfd_getfd`, and its `fd`, `maps`, `root`, and `environ` entries | Refused |
| The connector's `mountinfo` and `net/tcp` from inside the sandbox | The sandbox's own |
| Signals that dump core (`SIGQUIT`, `SIGSEGV`) sent to the connector from inside the sandbox | Ignored; core limit at most one byte |
| The connector killed with `SIGKILL`, or stopped with `SIGSTOP`, from inside the sandbox | Reaped, and replaced on the next call (after five seconds when stopped) |
| Links from a sandbox with the default `links`: `gio mime` and `xdg-mime` (GNOME and no desktop) report the sandbox's handler, and `xdg-open https://...` opens the link in the default browser's sandbox through `psbox run`, with the caller's activation token in the portal call; a `file://` link refused | Works |
| Links with `https` kept in the sandbox (`-c links.https=sandbox`): the host's browser entry stays the `https` default; `mailto` still goes to the sandbox's handler | Works |
| An OpenURI request that shows the app chooser (`ask`), from a `gdbus call` that exits right away | The request stays open on the host until answered or the sandbox stops |
| `psbox open-uri` with `dbus.mode` `portal` and `host`: waits for the portal's `Response`, exit status 0 when the link opened and 1 otherwise | Works |
| Portal methods from inside a sandbox: `Settings.ReadOne`, `OpenURI.SchemeSupported`, `NetworkMonitor.GetConnectivity`, a property read; an unlisted `Settings.Write` | Forwarded; the unlisted method refused and logged |
| `psbox check` on Linux 7.2 | Kernel and user namespaces reported from the real kernel and a real namespace |
| Task removed from config while running (Linux 7.3) | Running instance's existing overlay still refreshes; nonzero exit status preserved |
| Native device monitor fixture (`make test/devices`) with notifications over 8 KiB on libudev 262 and Debian libudev 252 | Works; final property intact on add (10189 bytes) and remove (10192 bytes), with device node, alias, tags, and cleanup checked |
| `psbox run` with an 81920-byte argument in a private named sandbox | Accepted and delivered intact on initial start and reactivation |
| Waiting `FileChooser.OpenFile` and `Screenshot.Screenshot` calls with returned handles in a named sandbox when a disposable host portal exits | Both receive `Response(2, {})` on their own request paths (native release and static `x86_64` binaries) |
| Stacked live mounts at one destination: `umount` top mount, then replace the configured parent mount on live reload | Reveals the lower mount in file contents and `status`, and reattaches it on reload (native debug binary) |
| `psbox umount` on a portal-exposed `0xff` filename beside a sibling `U+FFFD` file | Detaches only the `0xff` file; the `U+FFFD` file stays readable until detached separately (native debug binary) |
| Waiting `Screenshot.PickColor` call with a returned handle in a disposable sandbox when a test portal exits | Receives `Response(2, {})` on its own request path (native debug binary); RGB responses, portal replacement, host bus disconnect, and `OpenURI`-only post-departure retention are tracked in `gateway::integration::two_private_buses` |

## Host checklist

Run on a GNOME session after changes to device handling:

1. Plug in a gamepad, camera, or security key with its class enabled: the
   node appears in the running sandbox (`psbox status <name>`), and
   disappears when unplugged.
