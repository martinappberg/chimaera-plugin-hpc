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

/// Where the Chimaera app keeps its masters (`chimaera-remote`'s
/// `control_path`, for the default home).
pub const APP_PATTERN: &str = "~/.chimaera/cm/%C";
/// This plugin's own masters: one per destination, shared by every project
/// on this machine.
pub const OWN_PATTERN: &str = "~/.ssh/chimaera-hpc-%C";
/// How long a master this plugin opened stays after its last use.
pub const PERSIST: &str = "2h";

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

/// The user's Connect: opens this plugin's master and returns. `BatchMode`:
/// a host that wants a password or a code fails at once instead of
/// waiting for an answer no one can give.
pub fn connect_args(host: &str) -> Vec<String> {
    let mut a = Vec::new();
    for o in [
        "BatchMode=yes".to_string(),
        "ControlMaster=auto".into(),
        format!("ControlPath={OWN_PATTERN}"),
        format!("ControlPersist={PERSIST}"),
        "ConnectTimeout=15".into(),
        "ServerAliveInterval=15".into(),
        "ServerAliveCountMax=3".into(),
    ] {
        a.push("-o".into());
        a.push(o);
    }
    a.extend(["--".into(), host.into(), "true".into()]);
    a
}

/// The same master, opened in a terminal by the user: there they can type a
/// password or a code. `-fN` goes to the background once signed in.
pub fn terminal_command(host: &str) -> String {
    format!(
        "ssh -o ControlMaster=auto -o ControlPath={OWN_PATTERN} -o ControlPersist={PERSIST} \
         -o ServerAliveInterval=15 -o ServerAliveCountMax=3 -fN {}",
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
/// module note). `guard` is false only when the socket is a pattern and the
/// host is proxied: a `ProxyCommand` would then point `%C` elsewhere.
pub fn over_master_args(path: &str, guard: bool, host: &str, remote: &str) -> Vec<String> {
    let mut a: Vec<String> = vec![
        "-o".into(),
        "BatchMode=yes".into(),
        "-o".into(),
        "ControlMaster=no".into(),
        "-o".into(),
        format!("ControlPath={path}"),
    ];
    if guard {
        a.extend(["-o".into(), "ProxyCommand=false".into()]);
    }
    a.extend(["--".into(), host.into(), remote.into()]);
    a
}

/// Whether a read over `path` can carry the `ProxyCommand=false` guard.
pub fn can_guard(path: &str, r: &Resolved) -> bool {
    !path.contains('%') || !r.proxied
}

/// The command an agent runs to use the live master.
pub fn agent_command(master: Master, path: &str, host: &str) -> String {
    match master {
        Master::User => format!("ssh {}", sq(host)),
        _ => format!(
            "ssh -S {path} -o ControlMaster=no -o BatchMode=yes {}",
            sq(host)
        ),
    }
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
    /// It needs the user at a terminal: a password, a code, or a host key
    /// to confirm the first time.
    SignIn(String),
    Failed(String),
}

pub fn classify_connect(exit: Option<i32>, timed_out: bool, stderr: &str, host: &str) -> Connect {
    if exit == Some(0) && !timed_out {
        return Connect::Connected;
    }
    let s = stderr;
    if s.contains("REMOTE HOST IDENTIFICATION HAS CHANGED") || s.contains("Host key for") {
        return Connect::Failed(format!(
            "{host}'s host key is not the one you connected to before. Check with its admins before you connect."
        ));
    }
    if s.contains("Host key verification failed") || s.contains("No ED25519 host key is known") {
        return Connect::SignIn(format!(
            "ssh doesn't know {host}'s host key yet: confirm it once in a terminal."
        ));
    }
    if s.contains("Permission denied")
        || s.contains("Too many authentication failures")
        || s.contains("passphrase")
        || s.contains("keyboard-interactive")
        || s.contains("Authentications that can continue")
    {
        return Connect::SignIn(format!("{host} needs your password or a code."));
    }
    if timed_out {
        return Connect::Failed(format!("{host} did not answer in time."));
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
    let last = last_line(s);
    Connect::Failed(if last.is_empty() {
        format!("ssh to {host} failed.")
    } else {
        last
    })
}

/// One remote command line for a login shell of any kind (sh, bash, zsh,
/// csh): the script runs in `sh`, passed as one single-quoted word.
pub fn wrap(script: &str) -> String {
    format!("sh -c {}", sq(script))
}

/// A marker line nobody's note will contain.
pub fn marker(seed: u64) -> String {
    format!("@@chimaera-hpc-{seed:x}@@")
}

/// The batched read of an HPC over its master: the shared note, whether
/// Slurm is there, the user's queue and the last days' finished jobs, each
/// after a marker line. One line, no single quotes inside.
pub fn read_script(marker: &str, since: &str) -> String {
    format!(
        "M=\"{marker}\"; echo \"$M begin\"; f=\"$HOME/.chimaera/hpc-about.md\"; \
         if [ -f \"$f\" ]; then echo \"$M about yes\"; head -c 65537 \"$f\"; echo; else echo \"$M about no\"; fi; \
         if command -v squeue >/dev/null 2>&1; then u=\"${{USER:-$(id -un)}}\"; \
         echo \"$M squeue\"; squeue -h -u \"$u\" -o \"{q}\" 2>&1 | head -n 5000; \
         echo \"$M sacct\"; sacct -n -P -u \"$u\" -S {since} -E now -o {a} 2>&1 | head -n 20000; \
         else echo \"$M noslurm\"; fi; echo \"$M end\"",
        q = crate::slurm::SQUEUE_FORMAT,
        a = crate::slurm::SACCT_FIELDS,
    )
}

/// Replaces the shared note with stdin, printing what it replaced first, so
/// a change made there since the last read is never lost (it is merged and
/// written again). The file is replaced whole, never half-written.
pub fn write_script(marker: &str) -> String {
    format!(
        "M=\"{marker}\"; d=\"$HOME/.chimaera\"; f=\"$d/hpc-about.md\"; mkdir -p \"$d\" || exit 3; \
         echo \"$M old\"; if [ -f \"$f\" ]; then head -c 65537 \"$f\"; echo; fi; \
         t=\"$f.tmp.$$\"; cat > \"$t\" && mv -f \"$t\" \"$f\" && echo \"$M written\"; echo \"$M end\""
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
            "~/.ssh/chimaera-hpc-c767865c816631fe8568a0990172a51abf654836"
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
        let c = connect_args("alpha");
        assert_eq!(&c[c.len() - 3..], ["--", "alpha", "true"]);
        assert!(c.contains(&"BatchMode=yes".to_string()));
        assert!(c.contains(&"ControlPath=~/.ssh/chimaera-hpc-%C".to_string()));
        let read = over_master_args("~/.ssh/chimaera-hpc-abc", true, "alpha", "sh -c 'x'");
        assert_eq!(
            read,
            [
                "-o",
                "BatchMode=yes",
                "-o",
                "ControlMaster=no",
                "-o",
                "ControlPath=~/.ssh/chimaera-hpc-abc",
                "-o",
                "ProxyCommand=false",
                "--",
                "alpha",
                "sh -c 'x'"
            ]
        );
        assert!(!over_master_args(OWN_PATTERN, false, "a", "x")
            .contains(&"ProxyCommand=false".to_string()));
        assert!(can_guard(
            "~/.ssh/chimaera-hpc-abc",
            &Resolved {
                proxied: true,
                ..Resolved::default()
            }
        ));
        assert!(!can_guard(
            OWN_PATTERN,
            &Resolved {
                proxied: true,
                ..Resolved::default()
            }
        ));
        assert!(can_guard(OWN_PATTERN, &Resolved::default()));
        assert_eq!(exit_args("~/.ssh/x", "alpha")[3], "ControlPath=~/.ssh/x");
        assert_eq!(agent_command(Master::User, "", "alpha"), "ssh alpha");
        assert_eq!(
            agent_command(Master::Own, "~/.ssh/chimaera-hpc-abc", "me@alpha"),
            "ssh -S ~/.ssh/chimaera-hpc-abc -o ControlMaster=no -o BatchMode=yes me@alpha"
        );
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
            matches!(c("u@127.0.0.1: Permission denied (publickey,password,keyboard-interactive).\n"), Connect::SignIn(m) if m.contains("password"))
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
            matches!(classify_connect(None, true, "", "alpha"), Connect::Failed(m) if m.contains("in time"))
        );
        assert!(matches!(c(""), Connect::Failed(m) if m == "ssh to alpha failed."));
    }

    #[test]
    fn scripts_are_one_line_and_quote_safely() {
        let m = marker(0x1234);
        let read = read_script(&m, "2026-12-07");
        assert!(!read.contains('\n') && !read.contains('\''));
        assert!(read.contains("-S 2026-12-07"));
        let w = wrap(&read);
        assert!(w.starts_with("sh -c '") && w.ends_with('\''));
        let write = write_script(&m);
        assert!(!write.contains('\n') && !write.contains('\''));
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
