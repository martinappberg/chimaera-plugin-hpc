//! What the plugin keeps and how its work is ordered: the project's list of
//! HPCs and the requests agents made, the HPC this project runs on, the
//! last Slurm answer of each HPC, and the runtime (which master is live,
//! the jobs on their way, the steps waiting). The floors and the work
//! queue live here, pure, so they are tested natively.
//!
//! Where it is kept: the list, the notes and the Slurm answers in the
//! plugin's output folder for this workspace (`output:`), the detection of
//! this project's own HPC in durable state, the runtime in memory (a daemon
//! restart starts it fresh, and nothing it holds is lost by that).

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

use crate::slurm::{FinishedJob, QueueJob};
use crate::ssh::{Master, Resolved, MASTERS};

/// The id of the HPC this project runs on.
pub const OWN_ID: &str = "here";
pub const HPCS_MAX: usize = 16;
pub const REQUESTS_MAX: usize = 8;
/// At least this long between two scheduler reads of one HPC.
pub const READ_FLOOR_MS: u64 = 60_000;
/// A master's state is checked again after this long (a local call).
pub const CHECK_EVERY_MS: u64 = 30_000;
/// `ssh -G` (the config, local) is read again after this long.
pub const RESOLVE_EVERY_MS: u64 = 10 * 60_000;
/// Steps waiting their turn (this plugin's own queue, one job at a time;
/// room for every HPC's resolve and checks); more are refused.
pub const PENDING_MAX: usize = 3 * HPCS_MAX + 8;
/// Jobs this plugin has started and not yet heard back from.
pub const FLIGHTS_MAX: usize = 4;
/// Log paths kept, across every HPC.
pub const LOGS_MAX: usize = 12;
/// Finished jobs one HPC keeps as seen one by one; past it the oldest
/// fold into [`Seen::until`].
pub const SEEN_MAX: usize = 1000;
/// A view drawn this soon after this plugin asked windows to draw it again
/// is that redraw, not a person opening the view.
pub const REDRAW_MS: u64 = 5_000;
/// A job not heard of for this long is given up on (its event was lost).
pub const FLIGHT_STALE_MS: u64 = 15 * 60_000;

#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    #[default]
    Unknown,
    Slurm,
    Server,
}

impl Kind {
    pub fn words(self) -> &'static str {
        match self {
            Kind::Unknown => "",
            Kind::Slurm => "Slurm cluster",
            Kind::Server => "server",
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Hpc {
    pub id: String,
    /// As the user typed it: an ssh config alias, `host` or `user@host`.
    pub host: String,
    pub name: String,
    #[serde(default)]
    pub kind: Kind,
    #[serde(default)]
    pub added_ms: u64,
}

/// What an agent asked the user.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(tag = "ask", rename_all = "lowercase")]
pub enum Ask {
    Add { host: String, name: String },
    Connect { hpc: String },
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Request {
    pub id: u64,
    #[serde(flatten)]
    pub ask: Ask,
    #[serde(default)]
    pub why: String,
    #[serde(default)]
    pub at_ms: u64,
}

/// The project's list (`output:hpc.json`).
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
pub struct Project {
    #[serde(default)]
    pub hpcs: Vec<Hpc>,
    #[serde(default)]
    pub requests: Vec<Request>,
    #[serde(default)]
    pub next_request: u64,
}

/// A name made into an id: lowercase letters, digits and dashes.
pub fn slug(text: &str) -> String {
    let mut out = String::new();
    for c in text.chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c.to_ascii_lowercase());
        } else if !out.ends_with('-') && !out.is_empty() {
            out.push('-');
        }
        if out.len() >= 32 {
            break;
        }
    }
    let out = out.trim_end_matches('-').to_string();
    if out.is_empty() {
        "hpc".into()
    } else {
        out
    }
}

/// The name an HPC is shown by: what was given (whitespace folded, at most
/// 64 bytes), else the host without `user@`.
pub fn clean_name(name: &str, host: &str) -> String {
    let n = name.split_whitespace().collect::<Vec<_>>().join(" ");
    let n = crate::util::clip(&n, 64).to_string();
    if n.is_empty() {
        default_name(host)
    } else {
        n
    }
}

/// A display name for a host: the part after `user@`.
pub fn default_name(host: &str) -> String {
    host.rsplit('@').next().unwrap_or(host).to_string()
}

impl Project {
    /// An HPC by id, name or host (case does not matter).
    pub fn find(&self, key: &str) -> Option<&Hpc> {
        let k = key.trim();
        self.hpcs
            .iter()
            .find(|h| h.id == k)
            .or_else(|| self.hpcs.iter().find(|h| h.name.eq_ignore_ascii_case(k)))
            .or_else(|| self.hpcs.iter().find(|h| h.host.eq_ignore_ascii_case(k)))
    }

    pub fn get_mut(&mut self, id: &str) -> Option<&mut Hpc> {
        self.hpcs.iter_mut().find(|h| h.id == id)
    }

    /// Add an HPC to the list (nothing is contacted). Its id.
    pub fn add(&mut self, host: &str, name: &str, now: u64) -> Result<String, String> {
        let host = crate::ssh::valid_host(host)?;
        if let Some(h) = self
            .hpcs
            .iter()
            .find(|h| h.host.eq_ignore_ascii_case(&host))
        {
            return Err(format!("{} is already in this project.", h.name));
        }
        if self.hpcs.len() >= HPCS_MAX {
            return Err(format!("A project lists at most {HPCS_MAX} HPCs."));
        }
        let name = clean_name(name, &host);
        // Agents name an HPC by its name or host: two alike would be
        // ambiguous.
        if let Some(h) = self.hpcs.iter().find(|h| {
            h.name.eq_ignore_ascii_case(&name)
                || h.host.eq_ignore_ascii_case(&name)
                || h.name.eq_ignore_ascii_case(&host)
        }) {
            return Err(format!(
                "{} is already the name of an HPC in this project; give this one another name.",
                h.name
            ));
        }
        let base = slug(&name);
        let base = if base == OWN_ID {
            "hpc-here".into()
        } else {
            base
        };
        let mut id = base.clone();
        let mut n = 2;
        while self.hpcs.iter().any(|h| h.id == id) {
            id = format!("{base}-{n}");
            n += 1;
        }
        self.hpcs.push(Hpc {
            id: id.clone(),
            host,
            name,
            kind: Kind::Unknown,
            added_ms: now,
        });
        Ok(id)
    }

    pub fn remove(&mut self, id: &str) -> bool {
        let before = self.hpcs.len();
        self.hpcs.retain(|h| h.id != id);
        self.requests
            .retain(|r| !matches!(&r.ask, Ask::Connect { hpc } if hpc == id));
        self.hpcs.len() != before
    }

    /// Record what an agent asks; the same ask again is the same request.
    pub fn request(&mut self, ask: Ask, why: &str, now: u64) -> Result<u64, String> {
        if let Some(r) = self.requests.iter().find(|r| r.ask == ask) {
            return Ok(r.id);
        }
        if self.requests.len() >= REQUESTS_MAX {
            return Err(
                "The user already has several requests waiting; ask again once they answered."
                    .into(),
            );
        }
        self.next_request += 1;
        let why = why.split_whitespace().collect::<Vec<_>>().join(" ");
        self.requests.push(Request {
            id: self.next_request,
            ask,
            why: crate::util::clip(&why, 300).to_string(),
            at_ms: now,
        });
        Ok(self.next_request)
    }

    pub fn take_request(&mut self, id: u64) -> Option<Request> {
        let at = self.requests.iter().position(|r| r.id == id)?;
        Some(self.requests.remove(at))
    }
}

/// The HPC this project runs on: found once by running `squeue --version`
/// here (durable state). "No Slurm" is concluded only when `squeue` is not
/// there; a timeout or a refused job tries again later.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
pub struct Own {
    /// The detection reached an answer.
    #[serde(default)]
    pub done: bool,
    #[serde(default)]
    pub slurm: bool,
    #[serde(default)]
    pub cluster: Option<String>,
    /// `scontrol show config` was asked (it reaches the controller, so
    /// only once the view is drawn).
    #[serde(default)]
    pub config_tried: bool,
}

impl Own {
    pub fn name(&self) -> String {
        self.cluster
            .clone()
            .unwrap_or_else(|| "this cluster".into())
    }
}

/// Whether `squeue --version` answered that there is no Slurm here: the
/// program is missing (refused as not found, or the shell's 127).
pub fn no_slurm(exit: Option<i32>, error: &str) -> bool {
    exit == Some(127) || error.contains("not found") || error.contains("No such file")
}

/// An HPC's last Slurm answer (`output:slurm/<id>.json`).
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
pub struct Jobs {
    /// When the queue was last read (ms).
    #[serde(default)]
    pub queue_ms: Option<u64>,
    #[serde(default)]
    pub queue: Vec<QueueJob>,
    #[serde(default)]
    pub finished_ms: Option<u64>,
    #[serde(default)]
    pub finished: Vec<FinishedJob>,
    #[serde(default)]
    pub accounting_off: bool,
    /// What went wrong, in plain words, and Slurm's own line (shown quietly).
    #[serde(default)]
    pub problem: Option<String>,
    #[serde(default)]
    pub detail: Option<String>,
    /// Which finished jobs the view has shown here; `None` until the first
    /// answer of `sacct`, which starts every job it lists as seen.
    #[serde(default)]
    pub seen: Option<Seen>,
}

/// The finished jobs this project's view has shown, so they fold behind
/// one line: those seen one by one, and every job that ended at or before
/// `until` (the HPC's own `End` time, `YYYY-MM-DDTHH:MM:SS`). Only jobs
/// still in the last answer are kept, at most [`SEEN_MAX`].
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
pub struct Seen {
    #[serde(default)]
    pub until: String,
    /// Oldest first.
    #[serde(default)]
    pub ids: Vec<String>,
    /// Drawn as new: seen once the view is next opened.
    #[serde(default)]
    pub drawn: Vec<String>,
}

impl Seen {
    pub fn has(&self, j: &FinishedJob) -> bool {
        (!self.until.is_empty() && j.end.as_str() <= self.until.as_str() && ended(&j.end))
            || self.ids.iter().any(|i| i == &j.id)
    }
}

/// An `End` Slurm wrote as a time (not `Unknown`, not empty).
fn ended(end: &str) -> bool {
    end.as_bytes().first().is_some_and(u8::is_ascii_digit)
}

impl Jobs {
    /// After `sacct` answered: the first answer starts as seen; later ones
    /// keep only what is still listed, within `cap`.
    pub fn settle_seen(&mut self, cap: usize) {
        let first = self.seen.is_none();
        let mut s = self.seen.take().unwrap_or_default();
        if first {
            let mut all: Vec<&FinishedJob> = self.finished.iter().collect();
            all.sort_by(|a, b| a.end.cmp(&b.end));
            s.ids = all.iter().map(|j| j.id.clone()).collect();
        }
        let listed = |id: &String| self.finished.iter().any(|j| &j.id == id);
        s.ids.retain(listed);
        s.drawn.retain(listed);
        self.seen = Some(s);
        self.bound_seen(cap);
    }

    /// The view was opened afresh: what it drew as new is seen now.
    /// Whether anything changed.
    pub fn seen_what_was_drawn(&mut self, cap: usize) -> bool {
        let Some(s) = self.seen.as_mut() else {
            return false;
        };
        if s.drawn.is_empty() {
            return false;
        }
        for id in std::mem::take(&mut s.drawn) {
            if !s.ids.contains(&id) {
                s.ids.push(id);
            }
        }
        self.bound_seen(cap);
        true
    }

    /// One job seen now (the user cancelled it from here). Before the
    /// first answer nothing is kept: that answer starts all as seen.
    pub fn see(&mut self, id: &str, cap: usize) {
        let Some(s) = self.seen.as_mut() else {
            return;
        };
        if !s.ids.iter().any(|i| i == id) {
            s.ids.push(id.to_string());
        }
        self.bound_seen(cap);
    }

    /// What the view drew as new this time. Whether it changed.
    pub fn set_drawn(&mut self, ids: Vec<String>) -> bool {
        match self.seen.as_mut() {
            Some(s) if s.drawn != ids => {
                s.drawn = ids;
                true
            }
            _ => false,
        }
    }

    /// Past `cap` ids, the oldest fold into `until`.
    fn bound_seen(&mut self, cap: usize) {
        let Some(s) = self.seen.as_mut() else {
            return;
        };
        if s.ids.len() > cap {
            let extra = s.ids.len() - cap;
            for id in s.ids.drain(..extra) {
                if let Some(j) = self.finished.iter().find(|j| j.id == id) {
                    if ended(&j.end) && j.end > s.until {
                        s.until = j.end.clone();
                    }
                }
            }
        }
        s.drawn.truncate(cap);
    }
}

/// One thing to do, as a job (for another HPC, one ssh call).
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(tag = "step", rename_all = "snake_case")]
pub enum Step {
    /// `squeue --version` here: local, no controller.
    OwnVersion,
    /// `scontrol show config` here: the cluster's name (asks the controller).
    OwnConfig,
    Resolve {
        hpc: String,
    },
    /// `ssh -O check` (local). `then_read`: a live answer may lead to a
    /// read; only the view's own drawing, a person's action or an agent's
    /// tool sets it, never a hook.
    Check {
        hpc: String,
        master: Master,
        #[serde(default)]
        then_read: bool,
    },
    Connect {
        hpc: String,
    },
    Disconnect {
        hpc: String,
    },
    Read {
        hpc: String,
    },
    Write {
        hpc: String,
    },
    Cancel {
        hpc: String,
        job: String,
    },
    /// Find a job's log and read its end (one script).
    Log {
        hpc: String,
        job: String,
    },
    /// Read the end of a log already found again (Refresh).
    Tail {
        hpc: String,
        job: String,
    },
}

impl Step {
    pub fn hpc(&self) -> &str {
        match self {
            Step::Resolve { hpc }
            | Step::Check { hpc, .. }
            | Step::Connect { hpc }
            | Step::Disconnect { hpc }
            | Step::Read { hpc }
            | Step::Write { hpc }
            | Step::Cancel { hpc, .. }
            | Step::Log { hpc, .. }
            | Step::Tail { hpc, .. } => hpc,
            _ => OWN_ID,
        }
    }

    /// Whether it reads the scheduler (the 60 s floor counts it).
    pub fn scheduler_read(&self) -> bool {
        matches!(self, Step::Read { .. })
    }
}

/// A job on its way.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Flight {
    pub job: String,
    pub step: Step,
    pub at: u64,
    /// Part of the one-at-a-time chain (else a tool started it directly).
    #[serde(default)]
    pub chain: bool,
    /// The marker lines of a scripted answer.
    #[serde(default)]
    pub marker: String,
}

/// How the last Connect went, for the row and `hpc_connect`.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(tag = "outcome", content = "text", rename_all = "snake_case")]
pub enum Connecting {
    Running,
    SignIn(String),
    Failed(String),
}

/// What is known right now about one HPC's connection.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
pub struct Live {
    #[serde(default)]
    pub resolved: Option<Resolved>,
    #[serde(default)]
    pub resolved_ms: u64,
    /// Each master's last check: live or not, and when.
    #[serde(default)]
    pub seen: BTreeMap<String, (bool, u64)>,
    #[serde(default)]
    pub checked_ms: Option<u64>,
    #[serde(default)]
    pub connect: Option<Connecting>,
    /// When the last scheduler read started (the 60 s floor).
    #[serde(default)]
    pub read_ms: u64,
    /// What went wrong, in plain words, and ssh's own line (shown quietly).
    #[serde(default)]
    pub problem: Option<String>,
    #[serde(default)]
    pub detail: Option<String>,
}

/// A job's log, as found: the path Slurm writes to, or a guess at it.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
pub struct Found {
    /// The job's output (its stdout).
    pub path: String,
    /// Its stderr, when that is another file.
    #[serde(default)]
    pub err: String,
    /// For an array, the task whose log this is (`4800_2`).
    #[serde(default)]
    pub task: String,
    /// Slurm's default name, not a path Slurm reported.
    #[serde(default)]
    pub guess: bool,
    #[serde(default)]
    pub at: u64,
}

pub fn master_key(m: Master) -> &'static str {
    match m {
        Master::User => "user",
        Master::App => "app",
        Master::Own => "own",
    }
}

impl Live {
    /// The live master, first in check order.
    pub fn master(&self) -> Option<Master> {
        MASTERS
            .into_iter()
            .find(|m| self.seen.get(master_key(*m)).is_some_and(|(live, _)| *live))
    }

    pub fn saw(&mut self, m: Master, live: bool, now: u64) {
        self.seen.insert(master_key(m).into(), (live, now));
        self.checked_ms = Some(now);
    }

    pub fn check_due(&self, now: u64) -> bool {
        self.checked_ms
            .is_none_or(|t| now.saturating_sub(t) >= CHECK_EVERY_MS)
    }

    pub fn resolve_due(&self, now: u64) -> bool {
        self.resolved.is_none() || now.saturating_sub(self.resolved_ms) >= RESOLVE_EVERY_MS
    }

    pub fn read_due(&self, now: u64) -> bool {
        now.saturating_sub(self.read_ms) >= READ_FLOOR_MS
    }

    /// The live master's socket.
    pub fn socket(&self) -> Option<(Master, String)> {
        let m = self.master()?;
        let r = self.resolved.clone().unwrap_or_default();
        Some((m, crate::ssh::socket(m, &r)?))
    }

    /// The live master's socket, when something may run over it: only a
    /// socket a read can name without any chance of a new connection.
    pub fn read_socket(&self) -> Option<(Master, String)> {
        let (m, path) = self.socket()?;
        let r = self.resolved.clone().unwrap_or_default();
        crate::ssh::can_guard(&path, &r).then_some((m, path))
    }

    /// The next master to check after `m` in a chain (the user's own only
    /// when their config names a ControlPath).
    pub fn next_master(&self, after: Option<Master>) -> Option<Master> {
        let start = match after {
            None => 0,
            Some(m) => MASTERS.iter().position(|x| *x == m)? + 1,
        };
        MASTERS[start..].iter().copied().find(|m| {
            *m != Master::User
                || self
                    .resolved
                    .as_ref()
                    .is_none_or(|r| r.control_path.is_some())
        })
    }
}

/// What the view's user is doing.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
pub struct Ui {
    #[serde(default)]
    pub adding: bool,
    #[serde(default)]
    pub add_error: Option<String>,
    /// A Cancel waiting for its yes: (hpc, job).
    #[serde(default)]
    pub confirm: Option<(String, String)>,
    /// A Remove waiting for its yes.
    #[serde(default)]
    pub confirm_remove: Option<String>,
    /// The last thing worth saying (an action's outcome).
    #[serde(default)]
    pub message: Option<String>,
    /// A note being edited: (hpc, `about` or `project`, since when). Notes
    /// are read-only until Edit, so a glance never meets an open field.
    #[serde(default)]
    pub editing: Option<(String, String, u64)>,
    /// The log open in each card: HPC id → job id (one a card).
    #[serde(default)]
    pub logs_open: BTreeMap<String, String>,
}

/// The runtime (memory state).
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
pub struct Runtime {
    #[serde(default)]
    pub flights: Vec<Flight>,
    #[serde(default)]
    pub pending: Vec<Step>,
    /// When the view last started work by itself, and when the work last
    /// drained: the view starts work again only a minute after both.
    #[serde(default)]
    pub auto_ms: u64,
    #[serde(default)]
    pub idle_ms: u64,
    #[serde(default)]
    pub hpcs: BTreeMap<String, Live>,
    #[serde(default)]
    pub ui: Ui,
    /// The fingerprint of what the view last showed (invalidate only on a
    /// change, so a person typing in a field is not interrupted for nothing).
    #[serde(default)]
    pub stamp: String,
    #[serde(default)]
    pub seq: u64,
    /// Randomness kept for markers, drawn once from the host.
    #[serde(default)]
    pub key: u64,
    /// When the view was last drawn (reads happen only while it is shown).
    #[serde(default)]
    pub shown_ms: u64,
    /// When this plugin last asked windows to draw the view again, and the
    /// width the view was last drawn at: a draw that is neither is a person
    /// opening it.
    #[serde(default)]
    pub invalidated_ms: u64,
    #[serde(default)]
    pub width: String,
    /// The arguments of agents' calls waiting on a job, by job id.
    #[serde(default)]
    pub waits: BTreeMap<String, serde_json::Value>,
    /// Logs found, by `<hpc>/<job>`, at most [`LOGS_MAX`] in all.
    #[serde(default)]
    pub logs: BTreeMap<String, Found>,
}

impl Runtime {
    /// Whether this draw is a person opening the view: a window's draw
    /// (it says its width; a draw without one, such as the API's, is no
    /// one looking), not the first since this plugin started (windows the
    /// daemon restores draw then, with no one there), not the redraw this
    /// plugin asked for a moment ago, and not the same window changing
    /// width (`narrow`/`wide`).
    pub fn opened_afresh(&mut self, now: u64, width: &str) -> bool {
        if width.is_empty() {
            return false;
        }
        let first = self.width.is_empty();
        let redraw = now.saturating_sub(self.invalidated_ms) < REDRAW_MS;
        let resized = !first && self.width != width;
        self.width = width.to_string();
        !first && !redraw && !resized
    }

    pub fn live(&mut self, hpc: &str) -> &mut Live {
        self.hpcs.entry(hpc.to_string()).or_default()
    }

    pub fn busy(&self) -> bool {
        !self.flights.is_empty() || !self.pending.is_empty()
    }

    fn known(&self, step: &Step) -> bool {
        self.pending.contains(step) || self.flights.iter().any(|f| &f.step == step)
    }

    /// Queue a step unless it is already queued or on its way, or the
    /// queue is full. Whether it was queued.
    pub fn enqueue(&mut self, step: Step) -> bool {
        if self.known(&step) || self.pending.len() >= PENDING_MAX {
            return false;
        }
        self.pending.push(step);
        true
    }

    /// The next step of the chain, when no chain job is on its way.
    pub fn next_step(&mut self) -> Option<Step> {
        if self.flights.iter().any(|f| f.chain) || self.pending.is_empty() {
            return None;
        }
        Some(self.pending.remove(0))
    }

    /// Room for a job started directly (an agent's tool).
    pub fn room(&self, n: usize) -> bool {
        self.flights.len() + n <= FLIGHTS_MAX
    }

    pub fn started(&mut self, flight: Flight) {
        if flight.step.scheduler_read() {
            let at = flight.at;
            self.live(flight.step.hpc()).read_ms = at;
        }
        self.flights.push(flight);
    }

    pub fn finished(&mut self, job: &str, now: u64) -> Option<Flight> {
        let at = self.flights.iter().position(|f| f.job == job)?;
        let f = self.flights.remove(at);
        if !self.busy() {
            self.idle_ms = now;
        }
        Some(f)
    }

    /// Flights whose end was never heard (a lost event), to give up on.
    pub fn stale(&self, now: u64) -> Vec<String> {
        self.flights
            .iter()
            .filter(|f| now.saturating_sub(f.at) >= FLIGHT_STALE_MS)
            .map(|f| f.job.clone())
            .collect()
    }

    /// Whether the view may start work by itself now: once a minute at
    /// most, counted from when it last did and from when the work drained,
    /// so a view that re-renders because work finished never polls.
    pub fn auto_due(&self, now: u64) -> bool {
        !self.busy()
            && now.saturating_sub(self.auto_ms) >= READ_FLOOR_MS
            && now.saturating_sub(self.idle_ms) >= READ_FLOOR_MS
    }

    /// Remember a log; the oldest goes once there are [`LOGS_MAX`].
    pub fn found_log(&mut self, hpc: &str, job: &str, found: Found) {
        self.logs.insert(format!("{hpc}/{job}"), found);
        while self.logs.len() > LOGS_MAX {
            let oldest = self
                .logs
                .iter()
                .min_by_key(|(_, f)| f.at)
                .map(|(k, _)| k.clone());
            match oldest {
                Some(k) => self.logs.remove(&k),
                None => break,
            };
        }
    }

    /// One HPC's logs, by job id.
    pub fn logs_of(&self, hpc: &str) -> BTreeMap<String, Found> {
        let prefix = format!("{hpc}/");
        self.logs
            .iter()
            .filter_map(|(k, f)| Some((k.strip_prefix(&prefix)?.to_string(), f.clone())))
            .collect()
    }

    /// What runs before `hpc` is forgotten: the connection this plugin
    /// opened is closed (with `ControlPersist=yes` it would otherwise stay
    /// for good); one opened elsewhere is left as it is.
    pub fn before_removing(&mut self, hpc: &str) -> Option<Step> {
        (self.live(hpc).master() == Some(Master::Own)).then(|| Step::Disconnect {
            hpc: hpc.to_string(),
        })
    }

    /// A script's marker seed: not guessable from the time, so nothing a
    /// job prints can pose as the plugin's markers. The host's randomness
    /// each time, mixed with a key kept from the first.
    pub fn marker_seed(&mut self, now: u64) -> u64 {
        use std::hash::BuildHasher;
        self.seq += 1;
        let fresh = std::collections::hash_map::RandomState::new();
        if self.key == 0 {
            self.key = fresh.hash_one(now) | 1;
        }
        fresh.hash_one((self.key, now, self.seq))
    }
}

/// The steps that bring what the view shows up to date (local checks, and
/// reads over live masters within the floor). Only the view's drawing and
/// the Refresh button call it, so its checks may lead to reads. `force`:
/// Refresh (checks again at once; reads still keep the floor).
pub fn plan(project: &Project, own: &Own, rt: &mut Runtime, now: u64, force: bool) -> Vec<Step> {
    let mut steps = Vec::new();
    if !own.done {
        steps.push(Step::OwnVersion);
    } else if own.slurm {
        if !own.config_tried {
            steps.push(Step::OwnConfig);
        }
        if rt.live(OWN_ID).read_due(now) {
            steps.push(Step::Read { hpc: OWN_ID.into() });
        }
    }
    for h in &project.hpcs {
        let live = rt.live(&h.id);
        if matches!(live.connect, Some(Connecting::Running)) {
            continue;
        }
        if force || live.check_due(now) {
            if live.resolve_due(now) {
                steps.push(Step::Resolve { hpc: h.id.clone() });
            }
            if let Some(m) = live.next_master(None) {
                steps.push(Step::Check {
                    hpc: h.id.clone(),
                    master: m,
                    then_read: true,
                });
            }
        } else if live.read_socket().is_some() && live.read_due(now) {
            steps.push(Step::Read { hpc: h.id.clone() });
        }
    }
    steps
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn adding_names_and_finding() {
        let mut p = Project::default();
        let id = p.add("me@gpu-cluster.example.org", "", 1).unwrap();
        assert_eq!(id, "gpu-cluster-example-org");
        assert_eq!(p.hpcs[0].name, "gpu-cluster.example.org");
        let id2 = p.add("alpha", "  Alpha   main ", 2).unwrap();
        assert_eq!(
            (id2.as_str(), p.hpcs[1].name.as_str()),
            ("alpha-main", "Alpha main")
        );
        assert!(p.add("ALPHA", "", 3).unwrap_err().contains("already"));
        assert!(p.add("-oProxyCommand=x", "", 3).is_err());
        assert!(p
            .add("alpha2", "Alpha main", 3)
            .unwrap_err()
            .contains("another name"));
        let id3 = p.add("alpha2", "Alpha-main", 3).unwrap();
        assert_eq!(id3, "alpha-main-2");
        assert!(
            p.add("gpu-cluster.example.org", "", 3).is_err(),
            "a name already taken"
        );
        assert_eq!(p.add("x", "here", 4).unwrap(), "hpc-here");
        assert_eq!(p.find("alpha main").unwrap().id, "alpha-main");
        assert_eq!(p.find("alpha2").unwrap().id, "alpha-main-2");
        assert!(p.find("nope").is_none());
        for i in 0..20 {
            let _ = p.add(&format!("h{i}"), "", 5);
        }
        assert_eq!(p.hpcs.len(), HPCS_MAX);
    }

    #[test]
    fn requests_dedupe_and_cap() {
        let mut p = Project::default();
        let a = p
            .request(
                Ask::Add {
                    host: "alpha".into(),
                    name: "".into(),
                },
                "GPUs",
                1,
            )
            .unwrap();
        let b = p
            .request(
                Ask::Add {
                    host: "alpha".into(),
                    name: "".into(),
                },
                "again",
                2,
            )
            .unwrap();
        assert_eq!(a, b);
        for i in 0..20 {
            let _ = p.request(
                Ask::Connect {
                    hpc: format!("h{i}"),
                },
                "",
                3,
            );
        }
        assert_eq!(p.requests.len(), REQUESTS_MAX);
        assert!(p.take_request(a).is_some());
        assert!(p.take_request(a).is_none());
        let id = p.add("gpu", "", 4).unwrap();
        p.request(Ask::Connect { hpc: id.clone() }, "", 5).unwrap();
        let n = p.requests.len();
        p.remove(&id);
        assert_eq!(p.requests.len(), n - 1);
    }

    #[test]
    fn the_queue_runs_one_chain_job_at_a_time() {
        let mut rt = Runtime::default();
        assert!(rt.enqueue(Step::OwnVersion));
        assert!(!rt.enqueue(Step::OwnVersion), "deduped");
        assert!(rt.enqueue(Step::Read { hpc: "a".into() }));
        let s = rt.next_step().unwrap();
        assert_eq!(s, Step::OwnVersion);
        rt.started(Flight {
            job: "j1".into(),
            step: s,
            at: 10,
            chain: true,
            marker: String::new(),
        });
        assert_eq!(rt.next_step(), None, "a chain job is on its way");
        assert!(!rt.enqueue(Step::OwnVersion), "on its way counts as known");
        // A tool's job alongside does not hold the chain.
        rt.started(Flight {
            job: "t1".into(),
            step: Step::Read { hpc: OWN_ID.into() },
            at: 10,
            chain: false,
            marker: String::new(),
        });
        assert_eq!(rt.live(OWN_ID).read_ms, 10);
        assert!(rt.finished("j1", 20).is_some());
        assert!(rt.finished("j1", 20).is_none());
        let s = rt.next_step().unwrap();
        assert_eq!(s, Step::Read { hpc: "a".into() });
        rt.started(Flight {
            job: "j2".into(),
            step: s,
            at: 30,
            chain: true,
            marker: "m".into(),
        });
        assert_eq!(rt.live("a").read_ms, 30);
        assert!(rt.room(2));
        assert!(!rt.room(3));
        rt.finished("t1", 40);
        rt.finished("j2", 50);
        assert!(!rt.busy());
        assert_eq!(rt.idle_ms, 50);
        for i in 0..100 {
            rt.enqueue(Step::Read {
                hpc: format!("h{i}"),
            });
        }
        assert_eq!(rt.pending.len(), PENDING_MAX);
    }

    #[test]
    fn floors_hold() {
        let mut live = Live::default();
        assert!(live.read_due(READ_FLOOR_MS));
        live.read_ms = 100_000;
        assert!(!live.read_due(159_999));
        assert!(live.read_due(160_000));
        assert!(live.check_due(0));
        live.saw(Master::App, false, 1000);
        assert!(!live.check_due(1000 + CHECK_EVERY_MS - 1));
        assert!(live.check_due(1000 + CHECK_EVERY_MS));
        let mut rt = Runtime::default();
        assert!(rt.auto_due(READ_FLOOR_MS));
        rt.auto_ms = 100_000;
        assert!(!rt.auto_due(150_000));
        rt.idle_ms = 170_000;
        assert!(
            !rt.auto_due(200_000),
            "a minute after the work drained, too"
        );
        assert!(rt.auto_due(230_000));
        rt.pending.push(Step::OwnVersion);
        assert!(!rt.auto_due(1_000_000), "never while work waits");
    }

    #[test]
    fn masters_are_checked_in_order() {
        let mut live = Live::default();
        assert_eq!(live.next_master(None), Some(Master::User));
        live.resolved = Some(Resolved::default());
        assert_eq!(
            live.next_master(None),
            Some(Master::App),
            "no ControlPath of the user's"
        );
        assert_eq!(live.next_master(Some(Master::App)), Some(Master::Own));
        assert_eq!(live.next_master(Some(Master::Own)), None);
        live.saw(Master::Own, true, 5);
        live.saw(Master::App, false, 5);
        assert_eq!(live.master(), Some(Master::Own));
        assert_eq!(
            live.read_socket(),
            Some((Master::Own, crate::ssh::OWN_PATTERN.to_string()))
        );
        live.resolved = Some(Resolved {
            hash: Some("ab".repeat(20)),
            proxied: true,
            control_path: Some("/h/.ssh/cm".into()),
        });
        live.saw(Master::User, true, 6);
        assert_eq!(
            live.read_socket(),
            Some((Master::User, "/h/.ssh/cm".to_string()))
        );
        live.saw(Master::User, false, 7);
        let (_, path) = live.read_socket().unwrap();
        assert_eq!(path, format!("~/.ssh/chpc-{}", "ab".repeat(20)));
        // A proxied host whose hash is unknown: connected, but nothing runs
        // over it (a guard would point at another socket).
        live.resolved = Some(Resolved {
            proxied: true,
            ..Resolved::default()
        });
        assert!(live.socket().is_some());
        assert_eq!(live.read_socket(), None);
    }

    #[test]
    fn plans_read_only_what_is_due() {
        let mut p = Project::default();
        p.add("alpha", "", 0).unwrap();
        let mut rt = Runtime::default();
        let own = Own::default();
        let steps = plan(&p, &own, &mut rt, 100_000, false);
        assert_eq!(
            steps,
            [
                Step::OwnVersion,
                Step::Resolve {
                    hpc: "alpha".into()
                },
                Step::Check {
                    hpc: "alpha".into(),
                    master: Master::User,
                    then_read: true,
                }
            ]
        );
        // Checked and live a moment ago: a read, once a minute; the
        // cluster's name is asked once, from a drawn view only.
        let own = Own {
            done: true,
            slurm: true,
            ..Own::default()
        };
        let live = rt.live("alpha");
        live.resolved = Some(Resolved::default());
        live.resolved_ms = 100_000;
        live.saw(Master::Own, true, 100_000);
        let steps = plan(&p, &own, &mut rt, 110_000, false);
        assert_eq!(
            steps,
            [
                Step::OwnConfig,
                Step::Read { hpc: OWN_ID.into() },
                Step::Read {
                    hpc: "alpha".into()
                }
            ]
        );
        let own = Own {
            config_tried: true,
            ..own
        };
        rt.live("alpha").read_ms = 110_000;
        rt.live(OWN_ID).read_ms = 110_000;
        assert!(plan(&p, &own, &mut rt, 120_000, false).is_empty());
        // Refresh checks again at once, and still keeps the read floor.
        assert_eq!(
            plan(&p, &own, &mut rt, 120_000, true),
            [Step::Check {
                hpc: "alpha".into(),
                master: Master::App,
                then_read: true,
            }]
        );
    }

    #[test]
    fn logs_are_capped_across_hpcs() {
        let mut rt = Runtime::default();
        for i in 0..(LOGS_MAX as u64 + 10) {
            let hpc = if i % 2 == 0 { "a" } else { "b" };
            rt.found_log(
                hpc,
                &i.to_string(),
                Found {
                    path: format!("/w/slurm-{i}.out"),
                    guess: false,
                    at: i,
                    ..Found::default()
                },
            );
        }
        assert_eq!(rt.logs.len(), LOGS_MAX);
        assert!(!rt.logs.contains_key("a/0"), "the oldest went first");
        assert!(rt.logs_of("b").contains_key(&(LOGS_MAX + 9).to_string()));
        // The worst case (both paths at their longest) leaves the 64 KiB
        // state room for the rest.
        let long = format!("/{}", "p".repeat(1023));
        for i in 0..LOGS_MAX {
            rt.found_log(
                "a",
                &format!("{}", 1_000_000 + 2 * i),
                Found {
                    path: long.clone(),
                    err: long.clone(),
                    task: "4800_2".into(),
                    guess: false,
                    at: 1_000_000,
                },
            );
        }
        assert!(serde_json::to_string(&rt).unwrap().len() < 32 << 10);
        assert!(rt
            .logs_of("a")
            .keys()
            .all(|k| k.parse::<u64>().unwrap() % 2 == 0));
    }

    #[test]
    fn the_answer_is_no_slurm_only_when_squeue_is_missing() {
        assert!(no_slurm(None, "squeue was not found on this host's PATH"));
        assert!(no_slurm(Some(127), ""));
        assert!(!no_slurm(None, ""), "a timeout");
        assert!(!no_slurm(Some(1), "slurm_load_ctl_conf error"));
        assert!(!no_slurm(None, "too many jobs waiting; try again"));
    }

    fn ended_at(id: &str, end: &str) -> FinishedJob {
        FinishedJob {
            id: id.into(),
            state: "COMPLETED".into(),
            end: end.into(),
            ..FinishedJob::default()
        }
    }

    #[test]
    fn the_first_answer_starts_seen_and_later_ones_are_new_until_opened() {
        let mut j = Jobs {
            finished: vec![
                ended_at("1", "2026-12-08T10:00:00"),
                ended_at("2", "2026-12-09T10:00:00"),
            ],
            ..Jobs::default()
        };
        // Cancelled before any answer: nothing kept, the answer decides.
        j.see("1", SEEN_MAX);
        assert!(j.seen.is_none());
        j.settle_seen(SEEN_MAX);
        let s = j.seen.clone().unwrap();
        assert!(
            j.finished.iter().all(|f| s.has(f)),
            "two days of history are not news"
        );
        // A job ends and one fails: new.
        j.finished.push(ended_at("3", "2026-12-09T11:00:00"));
        j.finished.push(FinishedJob {
            state: "OUT_OF_MEMORY".into(),
            ..ended_at("4", "2026-12-09T12:00:00")
        });
        j.settle_seen(SEEN_MAX);
        let s = j.seen.clone().unwrap();
        assert!(!s.has(&j.finished[2]) && !s.has(&j.finished[3]));
        // Drawn as new, then redrawn: still new.
        assert!(j.set_drawn(vec!["3".into(), "4".into()]));
        assert!(!j.set_drawn(vec!["3".into(), "4".into()]));
        assert!(!j.seen.as_ref().unwrap().has(&j.finished[3]));
        // The view is opened again: seen.
        assert!(j.seen_what_was_drawn(SEEN_MAX));
        assert!(!j.seen_what_was_drawn(SEEN_MAX));
        let s = j.seen.clone().unwrap();
        assert!(j.finished.iter().all(|f| s.has(f)));
        // A job cancelled from here is seen once it shows.
        j.see("5", SEEN_MAX);
        j.finished.push(FinishedJob {
            state: "CANCELLED by 1000".into(),
            ..ended_at("5", "2026-12-09T13:00:00")
        });
        j.settle_seen(SEEN_MAX);
        assert!(j.seen.as_ref().unwrap().has(&j.finished[4]));
        // Out of the two-day answer: forgotten.
        j.finished.retain(|f| f.id != "1" && f.id != "3");
        j.settle_seen(SEEN_MAX);
        let ids = &j.seen.as_ref().unwrap().ids;
        assert!(!ids.contains(&"1".to_string()) && !ids.contains(&"3".to_string()));
    }

    #[test]
    fn seen_stays_bounded_and_the_oldest_stay_seen() {
        let mut j = Jobs {
            finished: (0..50)
                .map(|i| ended_at(&i.to_string(), &format!("2026-12-09T10:{i:02}:00")))
                .collect(),
            ..Jobs::default()
        };
        j.settle_seen(10);
        let s = j.seen.clone().unwrap();
        assert_eq!(s.ids.len(), 10);
        assert_eq!(s.until, "2026-12-09T10:39:00");
        assert!(
            j.finished.iter().all(|f| s.has(f)),
            "folded into until, still seen"
        );
        // A job that ends later is new.
        j.finished.push(ended_at("50", "2026-12-09T11:00:00"));
        j.settle_seen(10);
        assert!(!j.seen.as_ref().unwrap().has(&j.finished[50]));
        // One that never got an End is never seen by the time alone.
        assert!(!Seen {
            until: "2026-12-09T23:00:00".into(),
            ..Seen::default()
        }
        .has(&ended_at("x", "Unknown")));
    }

    #[test]
    fn markers_are_not_guessable_from_the_time() {
        let (mut a, mut b) = (Runtime::default(), Runtime::default());
        let (x, y) = (a.marker_seed(5), b.marker_seed(5));
        assert_ne!(x, y);
        assert_ne!(x, 5u64.wrapping_mul(1_000_003).wrapping_add(1));
        assert_ne!(a.marker_seed(5), x);
        assert_ne!(a.key, 0);
    }

    #[test]
    fn removing_an_hpc_closes_only_the_connection_this_plugin_opened() {
        let mut rt = Runtime::default();
        rt.live("a").saw(Master::Own, true, 1);
        rt.live("b").saw(Master::User, true, 1);
        assert!(matches!(rt.before_removing("a"), Some(Step::Disconnect { hpc }) if hpc == "a"));
        assert!(rt.before_removing("b").is_none());
        assert!(rt.before_removing("c").is_none());
    }

    #[test]
    fn a_person_opening_the_view_is_told_from_a_redraw() {
        let mut rt = Runtime::default();
        assert!(!rt.opened_afresh(90_000, ""), "a draw with no window");
        assert!(
            !rt.opened_afresh(100_000, "wide"),
            "the first draw since the plugin started: maybe a restored window"
        );
        assert!(rt.opened_afresh(150_000, "wide"), "opened again");
        assert!(
            !rt.opened_afresh(100_500, "narrow"),
            "the same window, narrower"
        );
        rt.invalidated_ms = 200_000;
        assert!(
            !rt.opened_afresh(201_000, "narrow"),
            "the redraw this plugin asked for"
        );
        assert!(rt.opened_afresh(400_000, "narrow"), "opened again later");
    }
}
