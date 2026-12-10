//! ssh, as this plugin uses it: a host name checked before it reaches an
//! argument list, the three places a master may live, the argument lists of
//! every call (resolve, check, connect, read over a master, end), what
//! ssh's answers mean, and the one-line remote scripts. Pure: no host call.
//!
//! The rule the argument lists keep: a call that reads over a master can
//! never open a connection of its own. `ControlMaster=no` alone does not do
//! that (ssh falls back to a fresh connection when the socket is gone), so a
//! read also says `ProxyCommand=false`, which ssh only reaches when it is
//! about to connect, and names the socket by its literal path (a
//! `ProxyCommand` changes what `%C` hashes when the user's config has a
//! `ProxyJump`).

use serde::{Deserialize, Serialize};

use crate::util::sq;

/// Where a release build of the Chimaera app keeps its masters for the
/// default home (`chimaera-remote`'s `control_path`: `<data dir>/cm/%C`).
/// An app with `CHIMAERA_HOME`, a dev build (`~/.chimaera-dev/data`), or a
/// home too long for a socket path (the app then uses a hashed folder under
/// `/tmp`) keeps them elsewhere, where this plugin does not look: such a
/// connection shows as not connected here.
pub const APP_PATTERN: &str = "~/.chimaera/cm/%C";
/// This plugin's own masters: one per destination, shared by every project
/// on this machine. Short: a socket path is at most about 104 bytes, and
/// ssh adds a 17-character temporary suffix while it makes one.
pub const OWN_PATTERN: &str = "~/.ssh/chpc-%C";
/// A master this plugin opened stays until the user clicks Disconnect (or
/// the network drops it): on a cluster with two-factor sign-in, an idle
/// timeout means signing in again after a quiet afternoon (the maintainer's
/// choice, 2026-12-10).
pub const PERSIST: &str = "yes";

/// The three places a master may be, in the order they are checked.
#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
#[serde(rename_all = "lowercase")]
pub enum Master {
    /// The user's own ssh config (`ControlPath` there).
    User,
    /// The Chimaera app's.
    App,
    /// This plugin's.
    Own,
}

pub const MASTERS: [Master; 3] = [Master::User, Master::App, Master::Own];

/// A host as the user typed it: an alias from their ssh config, `host`, or
/// `user@host`. One argv element that ssh can never read as an option, and
/// nothing a shell would expand when it is shown as a command to copy.
pub fn valid_host(text: &str) -> Result<String, String> {
    let h = text.trim();
    if h.is_empty() {
        return Err("Type a host: an alias from your ssh config, or user@host.".into());
    }
    if h.len() > 255 {
        return Err("That host is too long.".into());
    }
    if h.starts_with('-') {
        return Err("A host can't start with a dash.".into());
    }
    if let Some(bad) = h
        .chars()
        .find(|c| !(c.is_ascii_alphanumeric() || "._-@:+".contains(*c)))
    {
        return Err(if bad.is_whitespace() || bad.is_control() {
            "A host is one word, with no spaces.".into()
        } else {
            format!("A host can't contain {bad:?}.")
        });
    }
    if h.matches('@').count() > 1 || h.starts_with('@') || h.ends_with('@') {
        return Err("Write it as host or user@host.".into());
    }
    Ok(h.to_string())
}

/// What `ssh -G -o RemoteCommand=%C <host>` says (no network: it only reads
/// the config): the user's own `ControlPath` already expanded, ssh's `%C`
/// hash for this destination, and whether it is reached through a proxy.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
pub struct Resolved {
    pub control_path: Option<String>,
    pub hash: Option<String>,
    pub proxied: bool,
}

pub fn resolve_args(host: &str) -> Vec<String> {
    vec![
        "-G".into(),
        "-o".into(),
        "RemoteCommand=%C".into(),
        "--".into(),
        host.into(),
    ]
}

pub fn parse_resolved(text: &str) -> Resolved {
    let mut r = Resolved::default();
    for line in text.lines() {
        let Some((key, value)) = line.trim().split_once(' ') else {
            continue;
        };
        let value = value.trim();
        match key.to_ascii_lowercase().as_str() {
            "controlpath" if !value.is_empty() && value != "none" => {
                r.control_path = Some(value.to_string())
            }
            "remotecommand"
                if (value.len() == 40 || value.len() == 64)
                    && value.bytes().all(|b| b.is_ascii_hexdigit()) =>
            {
                r.hash = Some(value.to_ascii_lowercase())
            }
            "proxyjump" | "proxycommand" if !value.is_empty() && value != "none" => {
                r.proxied = true
            }
            _ => {}
        }
    }
    r
}

/// The socket of `master` for this destination: a literal path when ssh
/// told us its hash, else the pattern (ssh expands it the same way).
pub fn socket(master: Master, r: &Resolved) -> Option<String> {
    match master {
        Master::User => r.control_path.clone(),
        Master::App => Some(match &r.hash {
            Some(h) => APP_PATTERN.replace("%C", h),
            None => APP_PATTERN.into(),
        }),
        Master::Own => Some(match &r.hash {
            Some(h) => OWN_PATTERN.replace("%C", h),
            None => OWN_PATTERN.into(),
        }),
    }
}

/// `ssh -O check`: asks a master whether it runs; never connects.
pub fn check_args(master: Master, r: &Resolved, host: &str) -> Vec<String> {
    let mut a: Vec<String> = vec!["-O".into(), "check".into()];
    if master != Master::User {
        if let Some(path) = socket(master, r) {
            a.extend(["-o".into(), format!("ControlPath={path}")]);
        }
    }
    a.extend(["--".into(), host.into()]);
    a
}

/// The user's Connect: opens this plugin's master on `path` and goes to
/// the background once signed in (`-fN`), so the job ends with status 0
/// and the master stays (a `keep` job). No `BatchMode`: the job may ask,
/// and ssh's password, code or host-key question is shown in the view.
pub fn connect_args(host: &str, path: &str) -> Vec<String> {
    let mut a = Vec::new();
    for o in [
        // A `RemoteCommand` or `RequestTTY` in the user's config would turn
        // this into an interactive session or refuse the command.
        "RemoteCommand=none".to_string(),
        "RequestTTY=no".into(),
        "ControlMaster=yes".into(),
        format!("ControlPath={path}"),
        format!("ControlPersist={PERSIST}"),
        "ConnectTimeout=15".into(),
        "ServerAliveInterval=15".into(),
        "ServerAliveCountMax=3".into(),
    ] {
        a.push("-o".into());
        a.push(o);
    }
    a.extend(["-fN".into(), "--".into(), host.into()]);
    a
}

/// The same master, opened in a terminal by the user: there they can type a
/// password or a code. `-fN` goes to the background once signed in.
pub fn terminal_command(host: &str) -> String {
    format!(
        "ssh -o ControlMaster=auto -o ControlPath={OWN_PATTERN} -o ControlPersist={PERSIST} \
         -o ServerAliveInterval=15 -o ServerAliveCountMax=3 -o RemoteCommand=none -fN {}",
        sq(host)
    )
}

/// `ssh -O exit` on this plugin's own socket only.
pub fn exit_args(path: &str, host: &str) -> Vec<String> {
    vec![
        "-O".into(),
        "exit".into(),
        "-o".into(),
        format!("ControlPath={path}"),
        "--".into(),
        host.into(),
    ]
}

/// A command run over a live master, never a new connection (see the
/// module note): only for a socket [`can_guard`] accepts.
pub fn over_master_args(path: &str, host: &str, remote: &str) -> Vec<String> {
    let mut a: Vec<String> = Vec::new();
    for o in [
        "BatchMode=yes".to_string(),
        "ControlMaster=no".into(),
        format!("ControlPath={path}"),
        "ProxyCommand=false".into(),
        "RemoteCommand=none".into(),
        "RequestTTY=no".into(),
    ] {
        a.push("-o".into());
        a.push(o);
    }
    a.extend(["--".into(), host.into(), remote.into()]);
    a
}

/// Whether `ProxyCommand=false` leaves `path` naming the same socket: a
/// literal path always; a pattern only when the host has no proxy (a
/// command-line `ProxyCommand` replaces a `ProxyJump`, which `%C` hashes).
/// When it can't, nothing runs over that master.
pub fn can_guard(path: &str, r: &Resolved) -> bool {
    !path.contains('%') || !r.proxied
}

/// The command an agent runs to use the live master. For a socket other
/// than the user's own, it can never open a connection or a master of its
/// own: a closed socket fails plainly instead of signing in again.
pub fn agent_command(master: Master, path: &str, host: &str) -> String {
    match master {
        Master::User => format!("ssh {}", sq(host)),
        _ => format!(
            "ssh -S {path} -o ControlMaster=no -o BatchMode=yes -o ProxyCommand=false {}",
            sq(host)
        ),
    }
}

/// An ssh failure in this plugin's words (`HPC`, never another word for
/// it), and, for a line it does not know, that line as a quiet detail.
pub fn plain_error(stderr: &str) -> (String, Option<String>) {
    let s = stderr;
    let known = [
        (
            "Could not resolve hostname",
            "ssh can't find that host name.",
        ),
        (
            "IDENTIFICATION HAS CHANGED",
            "The HPC's host key changed; check with its admins.",
        ),
        (
            "Host key verification failed",
            "ssh doesn't know the HPC's host key yet.",
        ),
        ("Permission denied", "The HPC asked for a sign-in."),
        ("Connection refused", "The HPC refused the connection."),
        ("timed out", "The HPC did not answer."),
        ("No route to host", "There is no network route to the HPC."),
        (
            "Network is unreachable",
            "There is no network route to the HPC.",
        ),
        (
            "too long for Unix domain socket",
            "The connection's socket path is too long for this home folder.",
        ),
        ("Connection closed by UNKNOWN", "The connection is closed."),
        ("Control socket connect", "The connection is closed."),
        ("kex_exchange_identification", "The connection is closed."),
        ("Broken pipe", "The connection broke off."),
        ("Connection reset", "The connection broke off."),
    ];
    if let Some((_, words)) = known.iter().find(|(k, _)| s.contains(k)) {
        return (words.to_string(), None);
    }
    let last = last_line(s);
    (
        "ssh did not succeed.".into(),
        (!last.is_empty()).then_some(last),
    )
}

/// What `ssh -O check` said.
#[derive(Debug, PartialEq)]
pub enum Check {
    Live,
    Gone,
    /// The user's config names no ControlPath.
    NoPath,
    Failed(String),
}

fn last_line(text: &str) -> String {
    let line = text
        .lines()
        .map(str::trim)
        .rfind(|l| !l.is_empty())
        .unwrap_or("");
    crate::util::clip(line, 300).to_string()
}

pub fn classify_check(exit: Option<i32>, stderr: &str) -> Check {
    if exit == Some(0) {
        return Check::Live;
    }
    if stderr.contains("No ControlPath specified") {
        return Check::NoPath;
    }
    if stderr.contains("No such file or directory")
        || stderr.contains("Connection refused")
        || stderr.contains("Control socket connect")
    {
        return Check::Gone;
    }
    Check::Failed(last_line(stderr))
}

/// How a Connect ended.
#[derive(Debug, PartialEq)]
pub enum Connect {
    Connected,
    /// The sign-in did not finish (a wrong password, a cancel, a host key
    /// not accepted): try again, or sign in from a terminal.
    SignIn(String),
    /// The person pressed Cancel on ssh's question.
    Cancelled,
    Failed(String),
}

pub fn classify_connect(exit: Option<i32>, timed_out: bool, stderr: &str, host: &str) -> Connect {
    if exit == Some(0) && !timed_out {
        return Connect::Connected;
    }
    let s = stderr;
    // The view's Cancel on ssh's question: chimaera's helper answers "no
    // answer", and ssh gives up on that key or prompt.
    if s.contains("authentication cancelled") || s.contains("read_passphrase: can't open") {
        return Connect::Cancelled;
    }
    if s.contains("REMOTE HOST IDENTIFICATION HAS CHANGED") || s.contains("Host key for") {
        return Connect::Failed(format!(
            "{host}'s host key is not the one you connected to before. Check with its admins before you connect."
        ));
    }
    if s.contains("Host key verification failed") || s.contains("No ED25519 host key is known") {
        return Connect::SignIn(format!("{host}'s host key was not accepted."));
    }
    if s.contains("Permission denied")
        || s.contains("Too many authentication failures")
        || s.contains("passphrase")
        || s.contains("keyboard-interactive")
        || s.contains("Authentications that can continue")
    {
        return Connect::SignIn(format!("The sign-in to {host} did not finish."));
    }
    if timed_out {
        // ssh's own ConnectTimeout ends a silent host long before the job's
        // wall time: this is a question nobody answered.
        return Connect::SignIn(format!("The sign-in to {host} took too long."));
    }
    if s.contains("Could not resolve hostname") {
        return Connect::Failed(format!(
            "ssh can't find a host called {host}: it is not in your ssh config, and no such name resolves."
        ));
    }
    if s.contains("Connection refused") {
        return Connect::Failed(format!("{host} refused the connection."));
    }
    if s.contains("timed out") {
        return Connect::Failed(format!("{host} did not answer."));
    }
    if s.contains("Network is unreachable") || s.contains("No route to host") {
        return Connect::Failed(format!("There is no network route to {host} from here."));
    }
    if s.contains("too long for Unix domain socket") {
        return Connect::Failed(
            "The connection's socket path is too long for this home folder.".into(),
        );
    }
    // An unknown line goes to the row's quiet detail, never the headline.
    Connect::Failed(format!("ssh to {host} failed."))
}

/// One command line for a login shell of any kind (sh, bash, zsh, csh):
/// the script runs in `sh`, passed as one single-quoted word. Only for the
/// write, whose stdin is the note; every other script goes on stdin to
/// [`READ_COMMAND`], so nothing long or quoted sits on a command line.
pub fn wrap(script: &str) -> String {
    format!("sh -c {}", sq(script))
}

/// What runs a script sent on stdin.
pub const READ_COMMAND: &str = "sh -s";

/// A marker line nobody's note will contain.
pub fn marker(seed: u64) -> String {
    format!("@@chimaera-hpc-{seed:x}@@")
}

/// Where Slurm is not on the PATH a plain `sh` gets, the PATH of a login
/// shell is borrowed: bash's, else `/etc/profile` sourced in a subshell —
/// never in the script's own shell (a profile written for bash ends a POSIX
/// `sh` at its first bash-only line). Only when squeue is not already
/// found; the PATH is the line before a sentinel (a profile's own output
/// or an exit trap's line around it is not taken), is adopted only when
/// squeue is found on it, and is appended, so the script's own programs
/// stay. Starts every script that runs Slurm's programs, once each; uses
/// [`crate::logs::guard`]'s `$T`. One line, no single quotes.
pub const PATH_PRELUDE: &str = concat!(
    r#"command -v squeue >/dev/null 2>&1 || { "#,
    r#"P=$($T bash -lc "printf \"\\n%s\\n@@path@@\\n\" \"\$PATH\"" </dev/null 2>/dev/null | awk "/^@@path@@\$/ { print p; exit } { p = \$0 }"); "#,
    r#"if [ -z "$P" ] || ! ( PATH="$P"; command -v squeue >/dev/null 2>&1 ); then "#,
    r#"P=$( ( . /etc/profile >/dev/null 2>&1; printf "\n%s\n@@path@@\n" "$PATH" ) </dev/null 2>/dev/null | awk "/^@@path@@\$/ { print p; exit } { p = \$0 }"); "#,
    r#"( PATH="$P"; command -v squeue >/dev/null 2>&1 ) || P=; fi; "#,
    r#"[ -n "$P" ] && PATH="$PATH:$P"; };"#,
);

/// The batched read of an HPC: the shared note with its POSIX `cksum`, the
/// HPC's clock offset, whether Slurm is there, the user's queue and the
/// last two days' finished jobs, and where each queued job logs (squeue
/// knows it only while the job is queued or runs), each after a marker line. Where squeue is
/// not on the PATH, the PATH of a login shell is borrowed first (bash's, else
/// `/etc/profile` sourced in a subshell), so Slurm put there by a profile or
/// a module system is found. Never sourced in the script's own shell: a
/// profile written for bash ends a POSIX `sh` at its first bash-only line
/// (seen on a real cluster: the read exited 2 before printing anything). sacct lists oldest first: its newest lines are
/// kept. One line, no single quotes. Sent on stdin to [`READ_COMMAND`].
pub fn read_script(marker: &str) -> String {
    format!(
        "{g}{PATH_PRELUDE} M=\"{marker}\"; echo \"$M begin $(date +%z)\"; f=\"$HOME/.chimaera/hpc-about.md\"; \
         if [ -f \"$f\" ]; then set -- $(cksum < \"$f\"); echo \"$M about $1:$2\"; head -c 65537 \"$f\"; echo; \
         else echo \"$M about none\"; fi; \
         if command -v squeue >/dev/null 2>&1; then u=\"${{USER:-$(id -un)}}\"; \
         echo \"$M squeue\"; $T squeue -h -u \"$u\" -o \"{q}\" </dev/null 2>&1 | head -n 5000; \
         echo \"$M wheres\"; $T squeue -h -u \"$u\" -O \"{w}\" </dev/null 2>/dev/null | head -n 2000; \
         echo \"$M sacct\"; $T sacct -n -P -u \"$u\" -S now-2days -E now -o {a} </dev/null 2>&1 | tail -n 20000; \
         else echo \"$M noslurm\"; fi; {u}echo \"$M end\"\n",
        g = crate::logs::guard(30, 85),
        u = crate::logs::UNGUARD,
        q = crate::slurm::SQUEUE_FORMAT,
        w = crate::logs::SQUEUE_LOGS,
        a = crate::slurm::SACCT_FIELDS,
    )
}

/// Replaces the shared note with stdin only if it is still what this
/// project last read (`expect`: its `cksum` as `CRC:SIZE`, or `none` for
/// no file); else prints `changed` with what is there now, and nothing is
/// written. The new text goes to a temporary file moved into place, so the
/// note is never half-written. The check and the move are two commands: a
/// write landing between them (milliseconds) is the one case not caught.
/// `expect` must pass [`crate::util::valid_sum`].
pub fn write_script(marker: &str, expect: &str) -> String {
    format!(
        "M=\"{marker}\"; E=\"{expect}\"; d=\"$HOME/.chimaera\"; f=\"$d/hpc-about.md\"; mkdir -p \"$d\" || exit 3; \
         if [ -f \"$f\" ]; then set -- $(cksum < \"$f\"); c=\"$1:$2\"; else c=none; fi; \
         if [ \"$c\" != \"$E\" ]; then echo \"$M changed $c\"; if [ -f \"$f\" ]; then head -c 65537 \"$f\"; echo; fi; \
         echo \"$M end\"; exit 0; fi; \
         t=\"$f.tmp.$$\"; cat > \"$t\" && mv -f \"$t\" \"$f\" && echo \"$M written\"; rm -f \"$t\"; echo \"$M end\""
    )
}

/// One part of a scripted answer: the marker line's words and the lines
/// after it.
#[derive(Debug, PartialEq)]
pub struct Section {
    pub name: String,
    pub arg: String,
    pub body: String,
}

/// The parts of a scripted answer, and whether it reached its end. Text
/// before the first marker (a login banner) is dropped.
pub fn sections(stdout: &str, marker: &str) -> (Vec<Section>, bool) {
    let mut out: Vec<Section> = Vec::new();
    let mut ended = false;
    for line in stdout.split('\n') {
        if let Some(rest) = line.trim_end_matches('\r').strip_prefix(marker) {
            let mut words = rest.split_whitespace();
            let name = words.next().unwrap_or("").to_string();
            if name == "end" {
                ended = true;
                break;
            }
            out.push(Section {
                name,
                arg: words.next().unwrap_or("").to_string(),
                body: String::new(),
            });
        } else if let Some(s) = out.last_mut() {
            s.body.push_str(line);
            s.body.push('\n');
        }
    }
    (out, ended)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hosts_are_one_safe_word() {
        assert_eq!(valid_host(" alpha ").unwrap(), "alpha");
        assert!(valid_host("me@gpu-cluster.example.org").is_ok());
        assert!(valid_host("node-12:2222").is_ok());
        assert!(valid_host("-oProxyCommand=sh").is_err());
        assert!(valid_host("a b").is_err());
        assert!(valid_host("a\tb").is_err());
        assert!(valid_host("alpha;rm").is_err());
        assert!(valid_host("$(x)").is_err());
        assert!(valid_host("a'b").is_err());
        assert!(valid_host("").is_err());
        assert!(valid_host("a@b@c").is_err());
        assert!(valid_host("alpha\n").is_ok(), "trailing newline is trimmed");
        assert!(valid_host("al\npha").is_err());
    }

    #[test]
    fn resolved_config() {
        let g = "user u\nhostname 10.0.0.5\nport 22\ncontrolpath /home/u/.ssh/cm-4e42bfde075128111aa61a6f45d69ecb79a2a457\nproxyjump alpha\nremotecommand c767865c816631fe8568a0990172a51abf654836\n";
        let r = parse_resolved(g);
        assert_eq!(
            r.control_path.as_deref(),
            Some("/home/u/.ssh/cm-4e42bfde075128111aa61a6f45d69ecb79a2a457")
        );
        assert_eq!(
            r.hash.as_deref(),
            Some("c767865c816631fe8568a0990172a51abf654836")
        );
        assert!(r.proxied);
        assert_eq!(
            socket(Master::App, &r).unwrap(),
            "~/.chimaera/cm/c767865c816631fe8568a0990172a51abf654836"
        );
        assert_eq!(
            socket(Master::Own, &r).unwrap(),
            "~/.ssh/chpc-c767865c816631fe8568a0990172a51abf654836"
        );
        // An older ssh prints the token unexpanded; no ControlPath configured.
        let r = parse_resolved("hostname x\nremotecommand %C\ncontrolpath none\n");
        assert_eq!(r, Resolved::default());
        assert_eq!(socket(Master::Own, &r).unwrap(), OWN_PATTERN);
        assert_eq!(socket(Master::User, &r), None);
    }

    #[test]
    fn argument_lists() {
        let r = parse_resolved("remotecommand c767865c816631fe8568a0990172a51abf654836\n");
        assert_eq!(
            check_args(Master::User, &r, "alpha"),
            ["-O", "check", "--", "alpha"]
        );
        assert_eq!(
            check_args(Master::App, &r, "alpha"),
            [
                "-O",
                "check",
                "-o",
                "ControlPath=~/.chimaera/cm/c767865c816631fe8568a0990172a51abf654836",
                "--",
                "alpha"
            ]
        );
        let c = connect_args("alpha", "~/.ssh/chpc-abc");
        assert_eq!(&c[c.len() - 3..], ["-fN", "--", "alpha"]);
        assert!(!c.contains(&"BatchMode=yes".to_string()), "it may ask");
        for o in [
            "ControlMaster=yes",
            "ControlPath=~/.ssh/chpc-abc",
            "RemoteCommand=none",
            "RequestTTY=no",
        ] {
            assert!(c.contains(&o.to_string()), "{o}");
        }
        let read = over_master_args("~/.ssh/chpc-abc", "alpha", "sh -s");
        assert_eq!(
            read,
            [
                "-o",
                "BatchMode=yes",
                "-o",
                "ControlMaster=no",
                "-o",
                "ControlPath=~/.ssh/chpc-abc",
                "-o",
                "ProxyCommand=false",
                "-o",
                "RemoteCommand=none",
                "-o",
                "RequestTTY=no",
                "--",
                "alpha",
                "sh -s"
            ]
        );
        let proxied = Resolved {
            proxied: true,
            ..Resolved::default()
        };
        assert!(can_guard("~/.ssh/chpc-abc", &proxied));
        assert!(!can_guard(OWN_PATTERN, &proxied));
        assert!(can_guard(OWN_PATTERN, &Resolved::default()));
        assert_eq!(exit_args("~/.ssh/x", "alpha")[3], "ControlPath=~/.ssh/x");
        assert_eq!(agent_command(Master::User, "", "alpha"), "ssh alpha");
        assert_eq!(
            agent_command(Master::Own, "~/.ssh/chpc-abc", "me@alpha"),
            "ssh -S ~/.ssh/chpc-abc -o ControlMaster=no -o BatchMode=yes -o ProxyCommand=false me@alpha"
        );
        // The longest socket path for a 40-hex hash stays well under the
        // ~104 bytes a socket may have, with ssh's 17-character suffix, for
        // a home of up to 30 characters (`/Users/someone-with-a-long-nm`).
        let home = format!("/{}", "h".repeat(29));
        let path = OWN_PATTERN
            .replace('~', &home)
            .replace("%C", &"a".repeat(40));
        assert!(path.len() + 17 <= 104, "{}", path.len());
        assert!(terminal_command("alpha").contains("RemoteCommand=none"));
        assert!(terminal_command("alpha").ends_with("-fN alpha"));
        assert!(!terminal_command("alpha").contains("BatchMode"));
    }

    #[test]
    fn check_answers() {
        assert_eq!(
            classify_check(Some(0), "Master running (pid=18408)\n"),
            Check::Live
        );
        assert_eq!(
            classify_check(
                Some(255),
                "Control socket connect(cm-x): No such file or directory\n"
            ),
            Check::Gone
        );
        assert_eq!(
            classify_check(
                Some(255),
                "Control socket connect(cm-x): Connection refused\n"
            ),
            Check::Gone
        );
        assert_eq!(
            classify_check(Some(255), "No ControlPath specified for \"-O\" command\n"),
            Check::NoPath
        );
        assert_eq!(
            classify_check(Some(255), "ssh: Could not resolve hostname x\n"),
            Check::Failed("ssh: Could not resolve hostname x".into())
        );
    }

    #[test]
    fn connect_answers() {
        let c = |s: &str| classify_connect(Some(255), false, s, "alpha");
        assert_eq!(
            classify_connect(Some(0), false, "", "alpha"),
            Connect::Connected
        );
        assert!(
            matches!(c("u@127.0.0.1: Permission denied (publickey,password,keyboard-interactive).\n"), Connect::SignIn(m) if m.contains("did not finish"))
        );
        assert!(
            matches!(c("Host key verification failed.\n"), Connect::SignIn(m) if m.contains("host key"))
        );
        assert!(
            matches!(c("@@@@\n@    WARNING: REMOTE HOST IDENTIFICATION HAS CHANGED!     @\n"), Connect::Failed(m) if m.contains("admins"))
        );
        assert!(
            matches!(c("ssh: Could not resolve hostname alpha: nodename nor servname provided\n"), Connect::Failed(m) if m.contains("can't find"))
        );
        assert!(
            matches!(c("ssh: connect to host 127.0.0.1 port 2298: Connection refused\n"), Connect::Failed(m) if m.contains("refused"))
        );
        assert!(
            matches!(c("ssh: connect to host a port 22: Operation timed out\n"), Connect::Failed(m) if m.contains("did not answer"))
        );
        assert!(
            matches!(c("unix_listener: path \"/x\" too long for Unix domain socket\n"), Connect::Failed(m) if m.contains("too long"))
        );
        assert!(
            matches!(classify_connect(None, true, "", "alpha"), Connect::SignIn(m) if m.contains("too long"))
        );
        assert_eq!(
            c("authentication cancelled\nu@127.0.0.1: Permission denied (publickey).\n"),
            Connect::Cancelled
        );
        assert!(matches!(c(""), Connect::Failed(m) if m == "ssh to alpha failed."));
        // An unknown line never becomes the headline.
        assert!(
            matches!(c("remote side said something odd\n"), Connect::Failed(m) if m == "ssh to alpha failed.")
        );
    }

    #[test]
    fn errors_in_plain_words() {
        assert_eq!(
            plain_error("Connection closed by UNKNOWN port 65535\n"),
            ("The connection is closed.".to_string(), None)
        );
        assert_eq!(
            plain_error("ssh: connect to host x port 22: Connection refused\n").0,
            "The HPC refused the connection."
        );
        let (head, detail) = plain_error("remote: something new\n");
        assert_eq!(head, "ssh did not succeed.");
        assert_eq!(detail.as_deref(), Some("remote: something new"));
        assert_eq!(plain_error(""), ("ssh did not succeed.".to_string(), None));
    }

    #[test]
    fn scripts_are_one_line_and_quote_safely() {
        let m = marker(0x1234);
        let read = read_script(&m);
        assert_eq!(read.matches('\n').count(), 1);
        assert!(read.ends_with('\n') && !read.contains('\''));
        assert!(read.contains("-S now-2days"));
        assert!(read.contains("tail -n 20000"));
        assert!(read.starts_with("T=; W=; "));
        assert!(read.contains("command -v squeue >/dev/null 2>&1 || {"));
        assert!(!read.contains("&& . /etc/profile"));
        let write = write_script(&m, "3015617425:6");
        assert!(!write.contains('\n') && !write.contains('\''));
        assert!(write.contains("E=\"3015617425:6\""));
        let w = wrap(&write);
        assert!(w.starts_with("sh -c '") && w.ends_with('\''));
    }

    #[test]
    fn a_login_shells_path_is_added_only_when_it_finds_squeue() {
        use std::os::unix::fs::PermissionsExt;
        let n = std::process::id();
        let base = std::env::temp_dir().join(format!("hpc-prelude-{n}"));
        let (bin, slurm) = (base.join("bin"), base.join("slurm"));
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::create_dir_all(&slurm).unwrap();
        let exe = |p: std::path::PathBuf, body: &str| {
            std::fs::write(&p, body).unwrap();
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        };
        exe(slurm.join("squeue"), "#!/bin/sh\necho squeue-ran\n");
        // A login profile that talks, prints a PATH holding a newline, and
        // has an exit trap that prints a line after everything.
        let run = |login_path: &str| {
            exe(
                bin.join("bash"),
                &format!(
                    "#!/bin/sh\ntrap 'echo bye from the trap' EXIT\nprintf 'Welcome, no newline'\nPATH='{login_path}'\neval \"$2\"\n"
                ),
            );
            let script = format!(
                "{} command -v squeue; command -v tail >/dev/null && echo tail-ok\n",
                PATH_PRELUDE.replace("$T ", "")
            );
            let out = std::process::Command::new("/bin/sh")
                .arg("-c")
                .arg(script)
                .env("PATH", format!("{}:/usr/bin:/bin", bin.display()))
                .output()
                .unwrap();
            String::from_utf8_lossy(&out.stdout).into_owned()
        };
        let found = run(&format!("{}", slurm.display()));
        assert!(
            found.contains(&format!("{}/squeue", slurm.display())),
            "{found}"
        );
        assert!(
            found.contains("tail-ok"),
            "the script's own PATH stays: {found}"
        );
        // A PATH where squeue is not: nothing is adopted.
        let none = run("/nowhere\nalso");
        assert!(
            !none.contains("squeue") && none.contains("tail-ok"),
            "{none}"
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn sections_split_on_the_marker() {
        let m = marker(7);
        let out = format!(
            "Welcome to alpha!\n{m} begin\n{m} about yes\nline one\n\n{m} squeue\n1|2\n{m} sacct\n{m} end\n"
        );
        let (parts, ended) = sections(&out, &m);
        assert!(ended);
        let names: Vec<(&str, &str)> = parts
            .iter()
            .map(|s| (s.name.as_str(), s.arg.as_str()))
            .collect();
        assert_eq!(
            names,
            [
                ("begin", ""),
                ("about", "yes"),
                ("squeue", ""),
                ("sacct", "")
            ]
        );
        assert_eq!(parts[1].body, "line one\n\n");
        let (_, ended) = sections(&format!("{m} begin\n{m} about no\n"), &m);
        assert!(!ended);
    }
}
