//! psbox: private-home application sandboxes with live mounts and device
//! hotplug, built directly on Linux namespaces, Landlock, and cgroups.
//!
//! The library is the whole program; `main.rs` only calls [`main`]. It is a
//! library so that the fuzz targets in `fuzz/` can reach the parsers
//! (through the `fuzz` module, built only for them).

mod bus;
mod cli;
mod client;
mod connector;
mod dbus;
mod decorations;
mod desktop;
mod devices;
mod forker;
mod gateway;
mod identity;
mod inject;
mod install;
mod jsonnet;
mod plan;
mod portal;
mod protocol;
mod root;
mod spawn;
mod spec;
mod supervisor;
mod sys;
mod systemd;
mod ui;
mod unnamed;
mod x11;

#[cfg(fuzzing)]
pub mod fuzz;

use std::ffi::OsString;
use std::path::PathBuf;
use std::process::ExitCode;

use anyhow::Result;
use clap::builder::styling::Styles;
use clap::{CommandFactory, FromArgMatches, Parser, Subcommand, ValueEnum};
use clap_complete::engine::{ArgValueCandidates, CompletionCandidate};

#[derive(Parser)]
#[command(
    name = "psbox",
    version = option_env!("PSBOX_VERSION").unwrap_or(env!("CARGO_PKG_VERSION")),
    about = "Run applications in private-home sandboxes",
    styles = STYLES,
    after_help = EXAMPLES,
)]
struct Cli {
    /// When to use colors.
    #[arg(
        long,
        global = true,
        value_name = "WHEN",
        default_value = "auto",
        display_order = 1000
    )]
    color: clap::ColorChoice,
    #[command(subcommand)]
    command: Cmd,
}

const STYLES: Styles = Styles::styled()
    .header(ui::GREEN.bold())
    .usage(ui::GREEN.bold())
    .literal(ui::CYAN.bold())
    .placeholder(ui::CYAN)
    .error(ui::RED.bold())
    .valid(ui::GREEN)
    .invalid(ui::YELLOW);

const EXAMPLES: &str = "\x1b[1;32mExamples:\x1b[0m
  psbox run firefox -- https://example.com
  psbox run code -i work
  psbox sandbox --bind . -- ./build.sh
  psbox mount firefox ~/Music --ro";

/// The commands of `psbox --help`, in groups.
const GROUPS: &[(&str, &[&str])] = &[
    ("Run", &["run", "sandbox", "task"]),
    (
        "Running sandboxes",
        &["list", "status", "config", "mount", "umount", "stop"],
    ),
    ("Setup", &["install", "devices", "check", "completions"]),
];

/// A sandbox and, optionally, one of its named instances.
#[derive(clap::Args)]
struct Target {
    #[arg(add = ArgValueCandidates::new(sandbox_names))]
    sandbox: String,
    /// A named instance (shares the sandbox's home).
    #[arg(short, long)]
    instance: Option<String>,
}

impl Target {
    fn identity(&self) -> plan::Identity {
        plan::Identity::Instance {
            sandbox: self.sandbox.clone(),
            instance: self.instance.clone(),
        }
    }
}

#[derive(Subcommand)]
enum Cmd {
    /// Run an app in a sandbox, starting it if needed.
    Run {
        #[command(flatten)]
        target: Target,
        /// The app to run (default: the app named after the sandbox).
        #[arg(short, long)]
        app: Option<String>,
        /// Treat the arguments as the whole command line (the app only
        /// supplies its environment and portal identity).
        #[arg(long)]
        exec: bool,
        /// Also create the missing sources of mounts with `create: true`
        /// outside the sandbox root.
        #[arg(long)]
        create_dirs: bool,
        /// Arguments appended to the app's command.
        #[arg(last = true)]
        args: Vec<String>,
    },
    /// Run a command in a new unnamed sandbox that ends when it exits.
    #[command(after_help = "\x1b[1;32mExamples:\x1b[0m
  psbox sandbox -c network=null -c display=null -- ./untrusted-tool
  psbox sandbox -c home.mode=path -c home.path=~/work/client --bind ~/Downloads -- bash
  psbox sandbox --profile browser --app-id org.mozilla.firefox -- firefox")]
    Sandbox {
        #[command(flatten)]
        options: Box<unnamed::Options>,
        /// Also create the missing sources of mounts with `create: true`
        /// outside the sandbox root.
        #[arg(long)]
        create_dirs: bool,
        /// The command and its arguments.
        #[arg(last = true, required = true)]
        command: Vec<String>,
    },
    /// Run one of a sandbox's tasks in its own instance and wait for it.
    Task {
        #[arg(add = ArgValueCandidates::new(sandbox_names))]
        sandbox: String,
        task: String,
        /// Also create the missing sources of mounts with `create: true`
        /// outside the sandbox root.
        #[arg(long)]
        create_dirs: bool,
        /// Arguments appended to the task's command.
        #[arg(last = true)]
        args: Vec<String>,
    },
    /// Configured sandboxes and what is running.
    List {
        /// Print JSON.
        #[arg(long)]
        json: bool,
    },
    /// A sandbox's config as psbox sees it, every default filled in.
    Config {
        #[arg(add = ArgValueCandidates::new(sandbox_names))]
        sandbox: String,
        /// One of its tasks' config instead.
        #[arg(long)]
        task: Option<String>,
    },
    /// Processes, mounts, and devices of a running sandbox.
    Status {
        #[command(flatten)]
        target: Target,
        /// Print JSON.
        #[arg(long)]
        json: bool,
    },
    /// Attach a host path into a running sandbox.
    Mount {
        #[command(flatten)]
        target: Target,
        #[arg(value_hint = clap::ValueHint::AnyPath)]
        host: String,
        /// Destination in the sandbox (defaults to the host path).
        #[arg(long)]
        at: Option<String>,
        /// Read-only.
        #[arg(long)]
        ro: bool,
    },
    /// Detach a mount added with `mount`.
    Umount {
        #[command(flatten)]
        target: Target,
        at: PathBuf,
    },
    /// Stop a running sandbox.
    Stop {
        #[arg(
            add = ArgValueCandidates::new(sandbox_names),
            required_unless_present = "all",
            conflicts_with = "all"
        )]
        sandbox: Option<String>,
        /// A named instance (shares the sandbox's home).
        #[arg(short, long, conflicts_with = "all")]
        instance: Option<String>,
        /// Stop every running sandbox: instances, tasks, and unnamed ones.
        #[arg(long)]
        all: bool,
    },
    /// Write desktop and autostart entries for every sandbox.
    Install {
        /// Only report what would change.
        #[arg(long)]
        dry_run: bool,
        /// Also list entries that are already up to date.
        #[arg(short, long)]
        verbose: bool,
    },
    /// Host devices that device classes grant.
    Devices {
        /// List every device, not only those a class matches.
        #[arg(long)]
        all: bool,
        /// Print JSON.
        #[arg(long)]
        json: bool,
    },
    /// Check that this system provides what psbox needs, or that a sandbox
    /// can start.
    Check {
        /// Check this sandbox and its tasks instead of the system.
        #[arg(add = ArgValueCandidates::new(sandbox_names))]
        sandbox: Option<String>,
    },
    /// Print the shell completion script.
    #[command(after_help = "\x1b[1;32mSetup:\x1b[0m
  bash: echo 'source <(psbox completions bash)' >> ~/.bashrc
  zsh:  echo 'source <(psbox completions zsh)' >> ~/.zshrc")]
    Completions { shell: Shell },
    /// Open a link in the host's default app through the OpenURI portal
    /// (the link handler inside sandboxes).
    #[command(hide = true)]
    OpenUri { uri: String },
    /// Pass xwayland-satellite's Wayland connection (descriptor 3) through
    /// to the compositor, drawing title bars for its windows (the builtin
    /// Xwayland mode).
    #[command(hide = true)]
    Decorations {
        /// The supervisor key, for log lines.
        key: String,
        /// How satellite's X11 apps meet a scaled display.
        #[arg(long)]
        scale: spec::XwaylandScale,
    },
    /// Run a supervisor (started by its systemd socket unit).
    #[command(hide = true)]
    Supervise {
        /// The supervisor key: `<sandbox>`, `<sandbox>.instance-<name>`, or
        /// `<sandbox>.task-<task>`.
        key: String,
    },
}

#[derive(Clone, Copy, ValueEnum)]
enum Shell {
    Bash,
    Zsh,
}

/// The command line, with the commands of the top-level help in groups.
fn command() -> clap::Command {
    let cmd = Cli::command();
    let width = GROUPS
        .iter()
        .flat_map(|(_, names)| names.iter())
        .map(|n| n.len())
        .max()
        .unwrap_or(0);
    let mut groups = String::new();
    for (heading, names) in GROUPS {
        groups.push_str(&format!("{}\n", ui::paint(ui::GREEN.bold(), format!("{heading}:"))));
        for name in *names {
            let about = cmd
                .find_subcommand(name)
                .and_then(|c| c.get_about())
                .map(|a| a.to_string())
                .unwrap_or_default();
            let about = about.trim_end_matches('.');
            groups.push_str(&format!(
                "  {}  {about}\n",
                ui::paint(ui::CYAN.bold(), format!("{name:<width$}"))
            ));
        }
        groups.push('\n');
    }
    cmd.help_template(format!(
        "{{about-with-newline}}\n{{usage-heading}} {{usage}}\n\n{groups}{}\n{{options}}{{after-help}}",
        ui::paint(ui::GREEN.bold(), "Options:")
    ))
    .color(color_arg(std::env::args_os().skip(1)))
}

/// `--color` from the command line, read ahead of parsing so help and usage
/// errors follow it too.
fn color_arg(args: impl IntoIterator<Item = OsString>) -> clap::ColorChoice {
    let args: Vec<_> = args.into_iter().take_while(|arg| arg != "--").collect();
    let value = args.iter().enumerate().rev().find_map(|(i, arg)| {
        let arg = arg.as_encoded_bytes();
        if arg == b"--color" {
            args.get(i + 1).map(|value| value.as_encoded_bytes())
        } else {
            arg.strip_prefix(b"--color=")
        }
    });
    match value {
        Some(b"always") => clap::ColorChoice::Always,
        Some(b"never") => clap::ColorChoice::Never,
        _ => clap::ColorChoice::Auto,
    }
}

/// Configured sandbox names, for completion.
fn sandbox_names() -> Vec<CompletionCandidate> {
    let Ok(host) = plan::HostEnv::from_process() else {
        return Vec::new();
    };
    spec::Spec::names(&host.config_dir)
        .unwrap_or_default()
        .into_iter()
        .map(CompletionCandidate::new)
        .collect()
}

/// Runs the command line and returns the exit status.
pub fn main() -> ExitCode {
    clap_complete::CompleteEnv::with_factory(command).complete();
    let cli = match Cli::from_arg_matches(&command().get_matches()) {
        Ok(cli) => cli,
        Err(e) => e.exit(),
    };
    let choice = match cli.color {
        clap::ColorChoice::Auto => anstream::ColorChoice::Auto,
        clap::ColorChoice::Always => anstream::ColorChoice::Always,
        clap::ColorChoice::Never => anstream::ColorChoice::Never,
    };
    choice.write_global();
    match dispatch(cli.command) {
        Ok(code) => ExitCode::from(code.clamp(0, 255) as u8),
        Err(e) => {
            ui::error(&e);
            ExitCode::from(1)
        }
    }
}

fn dispatch(cmd: Cmd) -> Result<i32> {
    match cmd {
        Cmd::Run {
            target,
            app,
            exec,
            create_dirs,
            args,
        } => client::run(&target.identity(), app, args, exec, create_dirs).map(|exit| exit.code),
        Cmd::Task {
            sandbox,
            task,
            create_dirs,
            args,
        } => cli::task(&sandbox, &task, args, create_dirs),
        Cmd::Sandbox {
            options,
            create_dirs,
            command,
        } => {
            let host = plan::HostEnv::from_process()?;
            let settings = options.settings(&host, &std::env::current_dir()?)?;
            client::sandbox(&settings, command, create_dirs)
        }
        Cmd::List { json } => cli::list(json),
        Cmd::Config { sandbox, task } => cli::config(&sandbox, task.as_deref()),
        Cmd::Status { target, json } => cli::status(&target.identity(), json),
        Cmd::Mount { target, host, at, ro } => cli::mount(&target.identity(), &host, at, ro),
        Cmd::Umount { target, at } => cli::umount(&target.identity(), at),
        Cmd::Stop { all: true, .. } => cli::stop_all(),
        Cmd::Stop { sandbox, instance, .. } => cli::stop(&plan::Identity::Instance {
            sandbox: sandbox.expect("required without --all"),
            instance,
        }),
        Cmd::Install { dry_run, verbose } => cli::install(dry_run, verbose),
        Cmd::Devices { all, json } => cli::devices(all, json),
        Cmd::Check { sandbox: None } => cli::check(),
        Cmd::Check { sandbox: Some(name) } => cli::check_sandbox(&name),
        Cmd::Completions { shell } => cli::completions(match shell {
            Shell::Bash => &clap_complete::env::Bash,
            Shell::Zsh => &clap_complete::env::Zsh,
        }),
        Cmd::OpenUri { uri } => cli::open_uri(&uri),
        Cmd::Decorations { key, scale } => decorations::run(&key, scale),
        Cmd::Supervise { key } => {
            supervisor::run(&plan::Identity::from_key(&key)?)?;
            Ok(0)
        }
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::ffi::OsStringExt;

    use super::*;

    #[test]
    fn umount_accepts_non_utf8_destinations() {
        let path = OsString::from_vec(b"/doc/1/notes-\xff".to_vec());
        let cli = Cli::try_parse_from(["psbox".into(), "umount".into(), "app".into(), path.clone()]).unwrap();
        assert!(matches!(cli.command, Cmd::Umount { at, .. } if at.as_os_str() == path));
    }

    #[test]
    fn color_arg_accepts_non_utf8_file_paths_and_stops_at_separator() {
        let file = OsString::from_vec(b"config-\xff.jsonnet".to_vec());
        assert_eq!(
            color_arg([
                "sandbox".into(),
                "--file".into(),
                file.clone(),
                "--color".into(),
                "always".into()
            ]),
            clap::ColorChoice::Always
        );
        assert_eq!(
            color_arg([
                "--color=never".into(),
                "sandbox".into(),
                "--file".into(),
                file,
                "--".into(),
                "--color=always".into()
            ]),
            clap::ColorChoice::Never
        );
        assert_eq!(
            color_arg(["--".into(), "--color=always".into()]),
            clap::ColorChoice::Auto
        );
    }
}
