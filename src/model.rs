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
        let name = {
            let n = name.split_whitespace().collect::<Vec<_>>().join(" ");
            let n = crate::util::clip(&n, 64).to_string();
            if n.is_empty() {
                default_name(&host)
            } else {
                n
            }
        };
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
/// here (durable state).
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
pub struct Own {
    /// The detection ran to its end.
    #[serde(default)]
    pub done: bool,
    #[serde(default)]
    pub slurm: bool,
    #[serde(default)]
    pub cluster: Option<String>,
    #[serde(default)]
    pub user: Option<String>,
    #[serde(default)]
    pub home: Option<String>,
}

impl Own {
    pub fn name(&self) -> String {
        self.cluster
            .clone()
            .unwrap_or_else(|| "this cluster".into())
    }

    /// The shared note's path here, once the home folder is known.
    pub fn about_path(&self) -> Option<String> {
        self.home
            .as_deref()
            .filter(|h| h.starts_with('/'))
            .map(|h| format!("{}/.chimaera/hpc-about.md", h.trim_end_matches('/')))
    }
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
    #[serde(default)]
    pub problem: Option<String>,
}

/// One thing to do, as a job (or, for a remote HPC, one ssh call).
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(tag = "step", rename_all = "snake_case")]
pub enum Step {
    OwnVersion,
    OwnConfig,
    OwnUser,
    OwnHome,
    OwnQueue,
    OwnFinished,
    OwnAbout,
    OwnMkdir,
    OwnWrite,
    Resolve { hpc: String },
    Check { hpc: String, master: Master },
    Connect { hpc: String },
    Disconnect { hpc: String },
    Read { hpc: String },
    Write { hpc: String },
    Cancel { hpc: String, job: String },
    Log { hpc: String, job: String },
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
            | Step::Log { hpc, .. } => hpc,
            _ => OWN_ID,
        }
    }

    /// Whether it reads the scheduler (the 60 s floor counts it).
    pub fn scheduler_read(&self) -> bool {
        matches!(self, Step::OwnQueue | Step::Read { .. })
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
    /// A read was asked for once the check says live.
    #[serde(default)]
    pub want_read: bool,
    /// Log files found, by job id: the path Slurm writes to.
    #[serde(default)]
    pub logs: BTreeMap<String, String>,
    #[serde(default)]
    pub problem: Option<String>,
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

    /// The master's socket and whether reads over it can be guarded.
    pub fn socket(&self) -> Option<(Master, String, bool)> {
        let m = self.master()?;
        let r = self.resolved.clone().unwrap_or_default();
        let path = crate::ssh::socket(m, &r)?;
        let guard = crate::ssh::can_guard(&path, &r);
        Some((m, path, guard))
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
    /// When the view was last drawn (reads happen only while it is shown).
    #[serde(default)]
    pub shown_ms: u64,
    /// The arguments of agents' calls waiting on a job, by job id.
    #[serde(default)]
    pub waits: BTreeMap<String, serde_json::Value>,
}

impl Runtime {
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

    pub fn marker_seed(&mut self, now: u64) -> u64 {
        self.seq += 1;
        now.wrapping_mul(1_000_003).wrapping_add(self.seq)
    }
}

/// The steps that bring what the view shows up to date (local checks, and
/// reads over live masters within the floor). `force`: the Refresh button
/// (checks again at once; reads still keep the floor).
pub fn plan(project: &Project, own: &Own, rt: &mut Runtime, now: u64, force: bool) -> Vec<Step> {
    let mut steps = Vec::new();
    if !own.done {
        steps.push(Step::OwnVersion);
    } else if own.slurm {
        let live = rt.live(OWN_ID);
        if live.read_due(now) {
            steps.push(Step::OwnQueue);
            steps.push(Step::OwnFinished);
            steps.push(Step::OwnAbout);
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
                });
            }
            live.want_read = true;
        } else if live.master().is_some() && live.read_due(now) {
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
        let id3 = p.add("alpha2", "Alpha main", 3).unwrap();
        assert_eq!(id3, "alpha-main-2");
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
            step: Step::OwnQueue,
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
        let (m, path, guard) = live.socket().unwrap();
        assert_eq!(
            (m, path.as_str(), guard),
            (Master::Own, crate::ssh::OWN_PATTERN, true)
        );
        live.resolved = Some(Resolved {
            hash: Some("ab".repeat(20)),
            proxied: true,
            control_path: Some("/h/.ssh/cm".into()),
        });
        live.saw(Master::User, true, 6);
        let (m, path, guard) = live.socket().unwrap();
        assert_eq!(
            (m, path.as_str(), guard),
            (Master::User, "/h/.ssh/cm", true)
        );
        live.saw(Master::User, false, 7);
        let (_, path, _) = live.socket().unwrap();
        assert_eq!(path, format!("~/.ssh/chimaera-hpc-{}", "ab".repeat(20)));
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
                    master: Master::User
                }
            ]
        );
        assert!(rt.live("alpha").want_read);
        // Checked and live a moment ago: a read, once a minute.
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
                Step::OwnQueue,
                Step::OwnFinished,
                Step::OwnAbout,
                Step::Read {
                    hpc: "alpha".into()
                }
            ]
        );
        rt.live("alpha").read_ms = 110_000;
        rt.live(OWN_ID).read_ms = 110_000;
        assert!(plan(&p, &own, &mut rt, 120_000, false).is_empty());
        // Refresh checks again at once, and still keeps the read floor.
        assert_eq!(
            plan(&p, &own, &mut rt, 120_000, true),
            [Step::Check {
                hpc: "alpha".into(),
                master: Master::App
            }]
        );
    }
}
