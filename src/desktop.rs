//! Desktop entry files: parsing, value escaping, `Exec` quoting, and the
//! rewrite that makes an entry launch through psbox.

use std::path::Path;

use anyhow::{Context, Result, bail};

/// The first line of every file psbox writes. Files without it are never
/// changed or removed.
pub const GENERATOR_MARKER: &str = "# @generator psbox";

/// The prefix of the second line, which names the sandbox whose config the
/// file was generated from.
pub const SANDBOX_TAG: &str = "# @sandbox ";

#[derive(Debug, Clone, PartialEq, Eq)]
enum Line {
    /// Comments and blank lines, kept verbatim.
    Other(String),
    Key(String, String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Section {
    name: String,
    lines: Vec<Line>,
}

/// A parsed desktop entry that keeps comments and ordering.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    preamble: Vec<String>,
    sections: Vec<Section>,
}

pub const MAIN: &str = "Desktop Entry";

pub fn group_name(line: &str) -> Option<&str> {
    line.strip_prefix('[')?.strip_suffix(']')
}

impl Entry {
    /// An empty entry: just the `[Desktop Entry]` section.
    pub fn new() -> Self {
        Entry {
            preamble: Vec::new(),
            sections: vec![Section {
                name: MAIN.into(),
                lines: Vec::new(),
            }],
        }
    }

    pub fn parse(text: &str) -> Result<Self> {
        let mut entry = Entry {
            preamble: Vec::new(),
            sections: Vec::new(),
        };
        for line in text.lines().map(str::trim) {
            if let Some(name) = group_name(line) {
                entry.sections.push(Section {
                    name: name.to_string(),
                    lines: Vec::new(),
                });
                continue;
            }
            let Some(section) = entry.sections.last_mut() else {
                if !line.is_empty() && !line.starts_with('#') {
                    bail!("key outside any section: {line:?}");
                }
                if line != GENERATOR_MARKER && !line.starts_with(SANDBOX_TAG) {
                    entry.preamble.push(line.to_string());
                }
                continue;
            };
            if line.is_empty() || line.starts_with('#') {
                section.lines.push(Line::Other(line.to_string()));
            } else if let Some((k, v)) = line.split_once('=') {
                section
                    .lines
                    .push(Line::Key(k.trim().to_string(), v.trim_start().to_string()));
            } else {
                bail!("invalid line in [{}]: {line:?}", section.name);
            }
        }
        if !entry.has_section(MAIN) {
            bail!("no [{MAIN}] section");
        }
        Ok(entry)
    }

    /// Renders the entry with the psbox generator marker first.
    /// The file psbox writes for `sandbox`: the marker lines, then the entry.
    pub fn render(&self, sandbox: &str) -> String {
        let mut out = format!("{GENERATOR_MARKER}\n{SANDBOX_TAG}{sandbox}\n");
        for l in &self.preamble {
            out.push_str(l);
            out.push('\n');
        }
        for s in &self.sections {
            out.push_str(&format!("[{}]\n", s.name));
            for l in &s.lines {
                match l {
                    Line::Other(t) => out.push_str(t),
                    Line::Key(k, v) => out.push_str(&format!("{k}={v}")),
                }
                out.push('\n');
            }
        }
        out
    }

    pub fn get(&self, section: &str, key: &str) -> Option<&str> {
        self.sections
            .iter()
            .find(|s| s.name == section)?
            .lines
            .iter()
            .find_map(|l| match l {
                Line::Key(k, v) if k == key => Some(v.as_str()),
                _ => None,
            })
    }

    /// Sets `key` in `section` (which must exist), replacing every value.
    pub fn set(&mut self, section: &str, key: &str, value: &str) {
        let Some(s) = self.sections.iter_mut().find(|s| s.name == section) else {
            return;
        };
        let mut done = false;
        s.lines.retain_mut(|l| match l {
            Line::Key(k, v) if k == key => {
                if done {
                    return false;
                }
                *v = value.to_string();
                done = true;
                true
            }
            _ => true,
        });
        if !done {
            // Insert after the last key so trailing blank lines stay last.
            let at = s
                .lines
                .iter()
                .rposition(|l| matches!(l, Line::Key(..)))
                .map_or(0, |i| i + 1);
            s.lines.insert(at, Line::Key(key.to_string(), value.to_string()));
        }
    }

    pub fn remove(&mut self, section: &str, key: &str) {
        if let Some(s) = self.sections.iter_mut().find(|s| s.name == section) {
            s.lines.retain(|l| !matches!(l, Line::Key(k, _) if k == key));
        }
    }

    /// Removes `key` and every translation of it (`key[de]`).
    pub fn remove_all(&mut self, section: &str, key: &str) {
        if let Some(s) = self.sections.iter_mut().find(|s| s.name == section) {
            s.lines.retain(|l| match l {
                Line::Key(k, _) => k != key && !(k.starts_with(key) && k[key.len()..].starts_with('[')),
                Line::Other(_) => true,
            });
        }
    }

    pub fn has_section(&self, section: &str) -> bool {
        self.sections.iter().any(|s| s.name == section)
    }

    /// Adds an empty `section` at the end, unless there is one.
    pub fn add_section(&mut self, section: &str) {
        if !self.has_section(section) {
            self.sections.push(Section {
                name: section.into(),
                lines: Vec::new(),
            });
        }
    }

    pub fn remove_section(&mut self, section: &str) {
        self.sections.retain(|s| s.name != section);
    }

    /// The names of the `[Desktop Action <name>]` sections, in order.
    pub fn actions(&self) -> Vec<String> {
        self.sections
            .iter()
            .filter_map(|s| s.name.strip_prefix(ACTION_PREFIX).map(String::from))
            .collect()
    }

    /// Names of the main section and every `[Desktop Action ...]` section.
    pub fn exec_sections(&self) -> Vec<String> {
        self.sections
            .iter()
            .filter(|s| s.name == MAIN || s.name.starts_with("Desktop Action "))
            .map(|s| s.name.clone())
            .collect()
    }
}

/// The section name of an action is this followed by its name.
pub const ACTION_PREFIX: &str = "Desktop Action ";

/// A string value escaped as the Desktop Entry specification asks: `\\`,
/// `\n`, `\t`, `\r`, and `\s` for a leading space. Other control
/// characters cannot be written.
pub fn escape(value: &str) -> Result<String> {
    let mut out = String::new();
    for (i, c) in value.chars().enumerate() {
        match c {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\t' => out.push_str("\\t"),
            '\r' => out.push_str("\\r"),
            ' ' if i == 0 => out.push_str("\\s"),
            c if c.is_control() => bail!("{value:?} contains a control character"),
            c => out.push(c),
        }
    }
    Ok(out)
}

/// A list value: each item escaped, `;` in an item as `\;`, and every item
/// followed by `;`.
pub fn escape_list(items: &[String]) -> Result<String> {
    let mut out = String::new();
    for item in items {
        out.push_str(&escape(item)?.replace(';', "\\;"));
        out.push(';');
    }
    Ok(out)
}

/// Decodes a string value written as `escape` writes it. Any other escape
/// is an error, as it is for GLib.
pub fn unescape(value: &str) -> Result<String> {
    let mut out = String::new();
    let mut chars = value.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        out.push(match chars.next() {
            Some('s') => ' ',
            Some('n') => '\n',
            Some('t') => '\t',
            Some('r') => '\r',
            Some('\\') => '\\',
            Some(c) => bail!("invalid escape \\{c}"),
            None => bail!("escape at the end of the value"),
        });
    }
    Ok(out)
}

/// Splits an `Exec` value as it appears in the file into arguments: the
/// string escapes are decoded first, then the Desktop Entry specification's
/// quoting is removed. Field codes, including `%%`, stay as written.
fn split_exec(value: &str) -> Result<Vec<String>> {
    let value = unescape(value)?;
    let mut args = Vec::new();
    let mut cur = String::new();
    let mut have = false;
    let mut chars = value.chars();
    while let Some(c) = chars.next() {
        match c {
            '"' => {
                have = true;
                loop {
                    match chars.next() {
                        Some('"') => break,
                        Some('\\') => match chars.next() {
                            Some(e @ ('"' | '`' | '$' | '\\')) => cur.push(e),
                            Some(other) => {
                                cur.push('\\');
                                cur.push(other);
                            }
                            None => bail!("unterminated escape in Exec"),
                        },
                        Some(other) => cur.push(other),
                        None => bail!("unterminated quote in Exec"),
                    }
                }
            }
            ' ' | '\t' => {
                if have {
                    args.push(std::mem::take(&mut cur));
                    have = false;
                }
            }
            other => {
                cur.push(other);
                have = true;
            }
        }
    }
    if have {
        args.push(cur);
    }
    Ok(args)
}

/// Joins arguments with field codes as written into an `Exec` value for
/// the file: each argument quoted where needed, then the whole line escaped
/// as a string value.
fn join_exec(args: &[String]) -> Result<String> {
    let line = args
        .iter()
        .map(|a| {
            let needs = a.is_empty() || a.chars().any(|c| " \t\n\"'\\><~|&;$*?#()`".contains(c));
            if !needs {
                return a.clone();
            }
            let mut q = String::from("\"");
            for c in a.chars() {
                if matches!(c, '"' | '`' | '$' | '\\') {
                    q.push('\\');
                }
                q.push(c);
            }
            q.push('"');
            q
        })
        .collect::<Vec<_>>()
        .join(" ");
    escape(&line)
}

/// `arg` as a literal `Exec` argument: `%` doubled so nothing in it is
/// taken as a field code.
fn literal(arg: &str) -> String {
    arg.replace('%', "%%")
}

/// A configured argument as an `Exec` argument. `%%` and the field codes
/// the Desktop Entry specification defines stay as written; any other `%`
/// is a literal percent sign and is doubled.
fn configured(arg: &str) -> String {
    let mut out = String::new();
    let mut chars = arg.chars().peekable();
    while let Some(c) = chars.next() {
        out.push(c);
        if c == '%' {
            match chars.next_if(|n| "fFuUick%".contains(*n)) {
                Some(code) => out.push(code),
                None => out.push('%'),
            }
        }
    }
    out
}

/// The command line an `Exec` value runs inside the sandbox, with field
/// codes as written.
#[derive(Debug, PartialEq, Eq)]
pub enum Launch {
    /// A bare program name: run the sandbox command with these arguments.
    Command(Vec<String>),
    /// A path or an `env` prefix: run this exact command line.
    Exec(Vec<String>),
}

/// Classifies and filters an `Exec` value as it appears in the file.
pub fn launch_for(exec: &str, remove_args: &[String]) -> Result<Launch> {
    let args = split_exec(exec)?;
    let Some(program) = args.first() else {
        bail!("empty Exec")
    };
    let keep = |arg: &&String| {
        if arg.split("%%").any(|part| part.contains('%')) {
            return true;
        }
        let literal = arg.replace("%%", "%");
        !remove_args.contains(&literal)
    };
    if program == "env" || program.contains('/') {
        Ok(Launch::Exec(args.iter().filter(keep).cloned().collect()))
    } else {
        Ok(Launch::Command(args[1..].iter().filter(keep).cloned().collect()))
    }
}

/// How an entry starts its sandbox app.
pub struct Target<'a> {
    pub psbox: &'a Path,
    pub sandbox: &'a str,
    pub app: &'a str,
}

impl Target<'_> {
    /// The `Exec` value `psbox run <sandbox> --app <app>`, followed by
    /// `rest` with field codes as written. GLib checks that the first
    /// argument exists before it expands `%%`, so a psbox path with a `%`
    /// in it runs through `/usr/bin/env`.
    fn exec_with(&self, rest: impl IntoIterator<Item = String>) -> Result<String> {
        let psbox = self.psbox.to_string_lossy();
        let mut cmd = Vec::new();
        if psbox.contains('%') {
            cmd.push("/usr/bin/env".into());
        }
        cmd.extend([&*psbox, "run", self.sandbox, "--app", self.app].map(literal));
        cmd.extend(rest);
        join_exec(&cmd)
    }

    /// The `Exec` value that runs the app with configured `args`: field
    /// codes and `%%` as written, any other `%` literal.
    pub fn exec(&self, args: &[String]) -> Result<String> {
        let rest = match args {
            [] => Vec::new(),
            _ => std::iter::once("--".into())
                .chain(args.iter().map(|a| configured(a)))
                .collect(),
        };
        self.exec_with(rest)
    }
}

/// Rewrites every `Exec` of `entry` (as copied from the host) to launch
/// through psbox.
pub fn rewrite(entry: &mut Entry, target: &Target<'_>, remove_args: &[String]) -> Result<()> {
    for section in entry.exec_sections() {
        let Some(exec) = entry.get(&section, "Exec").map(str::to_string) else {
            continue;
        };
        let (mode, args) = match launch_for(&exec, remove_args).with_context(|| format!("[{section}] Exec"))? {
            Launch::Command(args) => (&["--"][..], args),
            Launch::Exec(args) => (&["--exec", "--"][..], args),
        };
        let rest = mode.iter().map(|m| m.to_string()).chain(args);
        entry.set(&section, "Exec", &target.exec_with(rest)?);
    }
    Ok(())
}

/// Applies the rules every installed entry needs: an `Exec` that runs the
/// app (with `%U` when it opens files of a `MimeType`), no `TryExec` (the
/// program may exist only inside the sandbox), no D-Bus activation (which
/// would start the app on the host), `Type=Application`, not `Hidden`, and
/// `Actions` naming the action sections there are.
pub fn finish(entry: &mut Entry, target: &Target<'_>) -> Result<()> {
    if entry.get(MAIN, "Exec").is_none() {
        let args: Vec<String> = match entry.get(MAIN, "MimeType") {
            Some(_) => vec!["%U".into()],
            None => Vec::new(),
        };
        entry.set(MAIN, "Exec", &target.exec(&args)?);
    }
    for section in entry.exec_sections() {
        entry.remove(&section, "TryExec");
    }
    entry.set(MAIN, "Type", "Application");
    entry.remove(MAIN, "Hidden");
    entry.set(MAIN, "DBusActivatable", "false");
    let actions = entry.actions();
    match actions.is_empty() {
        true => entry.remove(MAIN, "Actions"),
        false => entry.set(MAIN, "Actions", &format!("{};", actions.join(";"))),
    }
    Ok(())
}

/// A minimal entry that hides a host autostart entry with the same id.
pub fn hidden(id: &str) -> Entry {
    let mut e = Entry {
        preamble: Vec::new(),
        sections: vec![Section {
            name: MAIN.into(),
            lines: Vec::new(),
        }],
    };
    e.set(MAIN, "Type", "Application");
    e.set(MAIN, "Name", id);
    e.set(MAIN, "Hidden", "true");
    e
}

#[cfg(test)]
mod tests {
    use super::*;

    const FIREFOX: &str = "# vendor comment\n[Desktop Entry]\nName=Firefox\nExec=firefox %u\nTryExec=firefox\nIcon=firefox\nDBusActivatable=true\n\n[Desktop Action new-window]\nName=New Window\nExec=firefox --new-window %u\n";

    fn target() -> Target<'static> {
        Target {
            psbox: Path::new("/usr/bin/psbox"),
            sandbox: "firefox",
            app: "firefox",
        }
    }

    #[test]
    fn parses_and_renders_with_marker() {
        let e = Entry::parse(FIREFOX).unwrap();
        assert_eq!(e.get(MAIN, "Name"), Some("Firefox"));
        let out = e.render("firefox");
        assert!(out.starts_with(&format!("{GENERATOR_MARKER}\n{SANDBOX_TAG}firefox\n")));
        assert!(out.contains("# vendor comment"));
        assert_eq!(Entry::parse(&out).unwrap(), e, "re-parsing drops the marker lines");
    }

    #[test]
    fn rewrites_exec_lines_and_rules() {
        let mut e = Entry::parse(FIREFOX).unwrap();
        e.set(MAIN, "Hidden", "true");
        rewrite(&mut e, &target(), &[]).unwrap();
        finish(&mut e, &target()).unwrap();
        assert_eq!(
            e.get(MAIN, "Exec"),
            Some("/usr/bin/psbox run firefox --app firefox -- %u")
        );
        assert_eq!(
            e.get("Desktop Action new-window", "Exec"),
            Some("/usr/bin/psbox run firefox --app firefox -- --new-window %u")
        );
        assert_eq!(e.get(MAIN, "TryExec"), None);
        assert_eq!(e.get(MAIN, "DBusActivatable"), Some("false"));
        assert_eq!(e.get(MAIN, "Type"), Some("Application"));
        assert_eq!(e.get(MAIN, "Hidden"), None);
        assert_eq!(e.get(MAIN, "Actions"), Some("new-window;"));
        let mut exact = Entry::parse("[Desktop Entry]\nExec=/opt/app/run %F\n").unwrap();
        rewrite(&mut exact, &target(), &[]).unwrap();
        assert_eq!(
            exact.get(MAIN, "Exec"),
            Some("/usr/bin/psbox run firefox --app firefox --exec -- /opt/app/run %F")
        );
    }

    #[test]
    fn finish_writes_exec_and_actions() {
        let mut e = Entry::new();
        e.set(MAIN, "MimeType", "text/plain;");
        e.set(MAIN, "Actions", "gone;");
        finish(&mut e, &target()).unwrap();
        assert_eq!(
            e.get(MAIN, "Exec"),
            Some("/usr/bin/psbox run firefox --app firefox -- %U")
        );
        assert_eq!(e.get(MAIN, "Actions"), None, "no action sections, no Actions");
        let mut plain = Entry::new();
        finish(&mut plain, &target()).unwrap();
        assert_eq!(
            plain.get(MAIN, "Exec"),
            Some("/usr/bin/psbox run firefox --app firefox")
        );
        assert_eq!(
            target().exec(&["a b".into(), "%U".into(), "a\\".into()]).unwrap(),
            "/usr/bin/psbox run firefox --app firefox -- \"a b\" %U \"a\\\\\\\\\""
        );
    }

    #[test]
    fn escapes_values() {
        assert_eq!(escape("a\\b\nc\td").unwrap(), "a\\\\b\\nc\\td");
        assert_eq!(escape(" lead").unwrap(), "\\slead");
        assert!(escape("bell\u{7}").is_err());
        assert_eq!(escape_list(&["Game".into(), "a;b".into()]).unwrap(), "Game;a\\;b;");
        assert_eq!(escape_list(&[]).unwrap(), "");
    }

    #[test]
    fn sections_and_translations() {
        let mut e = Entry::parse("[Desktop Entry]\nName=A\nName[de]=B\nNameX=C\n[Desktop Action x]\nName=X\n").unwrap();
        e.remove_all(MAIN, "Name");
        assert_eq!(e.get(MAIN, "Name"), None);
        assert_eq!(e.get(MAIN, "Name[de]"), None);
        assert_eq!(e.get(MAIN, "NameX"), Some("C"));
        assert_eq!(e.actions(), ["x"]);
        e.add_section("Desktop Action y");
        e.remove_section("Desktop Action x");
        assert_eq!(e.actions(), ["y"]);
    }

    #[test]
    fn paths_and_env_prefixes_run_exactly() {
        let l = launch_for("env FOO=\"a b\" /opt/app/run --detach %F", &["--detach".into()]).unwrap();
        assert_eq!(
            l,
            Launch::Exec(vec!["env".into(), "FOO=a b".into(), "/opt/app/run".into(), "%F".into()])
        );
        assert_eq!(
            launch_for("code --new-window %F", &["--new-window".into()]).unwrap(),
            Launch::Command(vec!["%F".into()])
        );
        assert_eq!(
            launch_for("app %u", &["%u".into()]).unwrap(),
            Launch::Command(vec!["%u".into()])
        );
    }

    #[test]
    fn exec_quoting_round_trips() {
        let args: Vec<String> = [
            "/usr/bin/psbox",
            "a b",
            "say \"hi\"",
            "$HOME",
            "plain",
            "",
            "trailing\\",
            "\\",
            "tab\tnew\nline",
            "%U",
        ]
        .map(String::from)
        .to_vec();
        assert_eq!(split_exec(&join_exec(&args).unwrap()).unwrap(), args);
        assert_eq!(join_exec(&["a\\".into()]).unwrap(), "\"a\\\\\\\\\"");
        assert_eq!(join_exec(&["a\nb".into()]).unwrap(), "\"a\\nb\"");
        assert!(split_exec("\"open").is_err());
    }

    #[test]
    fn exec_values_are_unescaped_before_splitting() {
        assert_eq!(split_exec("sh \"a\\\\\\\\\"").unwrap(), ["sh", "a\\"]);
        assert_eq!(split_exec("app\\sx \"a\\tb\"").unwrap(), ["app", "x", "a\tb"]);
        assert!(
            split_exec("sh -c \"echo \\\"hi\\\"\"").is_err(),
            "\\\" is no string escape"
        );
        assert!(split_exec("app \\").is_err());
    }

    #[test]
    fn field_codes_survive_and_literal_percents_are_doubled() {
        let mut e = Entry::parse("[Desktop Entry]\nExec=app --level=50%% --rate=50%% %% %f\n").unwrap();
        rewrite(&mut e, &target(), &["--rate=50%".into(), "%".into(), "%f".into()]).unwrap();
        assert_eq!(
            e.get(MAIN, "Exec"),
            Some("/usr/bin/psbox run firefox --app firefox -- --level=50%% %f")
        );
        let mut e = Entry::parse("[Desktop Entry]\nExec=app --label=100%%complete --file=%f --flag=%%F\n").unwrap();
        rewrite(
            &mut e,
            &target(),
            &["--label=100%complete".into(), "--file=%f".into(), "--flag=%F".into()],
        )
        .unwrap();
        assert_eq!(
            e.get(MAIN, "Exec"),
            Some("/usr/bin/psbox run firefox --app firefox -- --file=%f")
        );
        let mut e = Entry::parse("[Desktop Entry]\nExec=app %% %%%% %u\n").unwrap();
        rewrite(&mut e, &target(), &["%%".into()]).unwrap();
        assert_eq!(
            e.get(MAIN, "Exec"),
            Some("/usr/bin/psbox run firefox --app firefox -- %% %u")
        );
    }

    #[test]
    fn configured_arguments_keep_field_codes_and_double_other_percents() {
        let args = ["%U", "--file=%f", "%%", "100%%", "100%", "50%off", "%d", "%"].map(String::from);
        assert_eq!(
            target().exec(&args).unwrap(),
            "/usr/bin/psbox run firefox --app firefox -- %U --file=%f %% 100%% 100%% 50%%off %%d %%"
        );
    }

    #[test]
    fn a_psbox_path_with_a_percent_runs_through_env() {
        let percent = Target {
            psbox: Path::new("/opt/100%/psbox"),
            ..target()
        };
        assert_eq!(
            percent.exec(&["%U".into()]).unwrap(),
            "/usr/bin/env /opt/100%%/psbox run firefox --app firefox -- %U"
        );
    }

    #[test]
    fn set_replaces_duplicates_and_appends() {
        let mut e = Entry::parse("[Desktop Entry]\nName=A\nName=B\n\n").unwrap();
        e.set(MAIN, "Name", "C");
        e.set(MAIN, "StartupWMClass", "c");
        assert_eq!(
            e.render("a"),
            format!(
                "{GENERATOR_MARKER}
{SANDBOX_TAG}a
[Desktop Entry]\nName=C\nStartupWMClass=c\n\n"
            )
        );
    }

    #[test]
    fn rejects_invalid_files() {
        assert!(Entry::parse("Name=x\n").is_err());
        assert!(Entry::parse("[Other]\nName=x\n").is_err());
        assert!(Entry::parse("[Desktop Entry]\nnot a key\n").is_err());
    }

    #[test]
    fn hidden_entries() {
        let h = hidden("steam-autostart");
        assert_eq!(h.get(MAIN, "Hidden"), Some("true"));
    }
}
