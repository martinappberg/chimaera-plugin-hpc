//! The glue: the `Plugin` exports, the host calls (output folder, state,
//! jobs, invalidate, reveal) and nothing else of substance. Every decision
//! is made by the pure modules; this file loads, asks them, runs the job
//! they describe and stores what they answer.
//!
//! The rules it keeps: another host is contacted only on the user's
//! Connect, or over an already-open master while the view is drawn, on a
//! person's action, or for an agent's tool; never from a hook (a check a
//! hook starts carries `then_read: false`) and never in the background.
//! One chain job at a time (the next step starts when one ends), and few
//! jobs at all.

use chimaera_plugin_api::serde_json::{self, json, Value};
use chimaera_plugin_api::{host, platform, Context, Event, Level, Plugin, ToolDef, ToolResult};
use serde::de::DeserializeOwned;
use serde::Serialize;
use std::collections::BTreeMap;

use crate::agent;
use crate::logs::{self, Tail, Tails};
use crate::model::{
    no_slurm, plan, Ask, Connecting, Flight, Jobs, Kind, Own, Project, Runtime, Step, OWN_ID,
    SEEN_MAX,
};
use crate::notes::{self, About};
use crate::slurm;
use crate::ssh::{self, Check, Connect, Master};
use crate::util;
use crate::view::{self, Row, Screen};

pub struct HpcPlugin;

const VIEW: &str = "hpc";
const PROJECT_FILE: &str = "hpc.json";
/// What is read of a job's output: a Slurm answer can be long.
const OUT_CAP: u32 = 4 << 20;
const ERR_CAP: u32 = 64 << 10;
/// Why a step did not start, when that is no problem to show.
const NOT_DUE: &str = "not due";
const NOTHING: &str = "nothing to write";

// ---------------------------------------------------------------- storage

fn read_bytes(cx: &Context, path: &str) -> Option<Vec<u8>> {
    platform::output_read(cx, path, 0, OUT_CAP).ok()
}

fn read_json<T: DeserializeOwned + Default>(cx: &Context, path: &str) -> T {
    read_bytes(cx, path)
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default()
}

fn write_json<T: Serialize>(cx: &Context, path: &str, value: &T) {
    match serde_json::to_vec(value) {
        Ok(bytes) => {
            if let Err(e) = platform::output_write(cx, path, &bytes) {
                host::log(Level::Warn, &format!("hpc: {path} not written: {e}"));
            }
        }
        Err(e) => host::log(Level::Warn, &format!("hpc: {path}: {e}")),
    }
}

fn about_file(id: &str) -> String {
    format!("about/{id}.json")
}
fn note_file(id: &str) -> String {
    format!("notes/{id}.md")
}
/// The project's note as a person began editing it.
fn note_base_file(id: &str) -> String {
    format!("notes/{id}.base.md")
}
fn jobs_file(id: &str) -> String {
    format!("slurm/{id}.json")
}
/// Where each listed job logs, as squeue said (`logs::SQUEUE_LOGS`): its
/// own file, read only to find a log, never to draw.
fn wheres_file(id: &str) -> String {
    format!("wheres/{id}.json")
}
fn wheres(cx: &Context, id: &str) -> BTreeMap<String, logs::Where> {
    read_json(cx, &wheres_file(id))
}
fn tails_file(id: &str) -> String {
    format!("logs/{id}.json")
}
fn tails(cx: &Context, id: &str) -> Tails {
    read_json(cx, &tails_file(id))
}
fn save_tail(cx: &Context, id: &str, job: &str, t: Tail) {
    let mut all = tails(cx, id);
    logs::keep(&mut all, job, t);
    write_json(cx, &tails_file(id), &all)
}

fn project(cx: &Context) -> Project {
    read_json(cx, PROJECT_FILE)
}
fn save_project(cx: &Context, p: &Project) {
    write_json(cx, PROJECT_FILE, p)
}
fn about(cx: &Context, id: &str) -> About {
    read_json(cx, &about_file(id))
}
fn save_about(cx: &Context, id: &str, a: &About) {
    write_json(cx, &about_file(id), a)
}
fn project_note(cx: &Context, id: &str) -> String {
    read_bytes(cx, &note_file(id))
        .map(|b| String::from_utf8_lossy(&b).into_owned())
        .unwrap_or_default()
}
fn jobs(cx: &Context, id: &str) -> Jobs {
    read_json(cx, &jobs_file(id))
}
fn save_jobs(cx: &Context, id: &str, j: &Jobs) {
    write_json(cx, &jobs_file(id), j)
}

fn own(cx: &Context) -> Own {
    host::state_get(cx, "own")
        .ok()
        .flatten()
        .and_then(|v| serde_json::from_value(v).ok())
        .unwrap_or_default()
}
fn save_own(cx: &Context, o: &Own) {
    if let Ok(v) = serde_json::to_value(o) {
        let _ = platform::state_keep(cx, "own", &v);
    }
}

fn runtime(cx: &Context) -> Runtime {
    host::state_get(cx, "rt")
        .ok()
        .flatten()
        .and_then(|v| serde_json::from_value(v).ok())
        .unwrap_or_default()
}
fn save_runtime(cx: &Context, rt: &mut Runtime) {
    let Ok(v) = serde_json::to_value(&*rt) else {
        return;
    };
    if host::state_put(cx, "rt", &v).is_err() {
        // Over the state cap: keep what work needs, drop what is shown
        // only. A tool still waiting then answers "call it again".
        rt.logs.clear();
        rt.waits.clear();
        if let Ok(v) = serde_json::to_value(&*rt) {
            let _ = host::state_put(cx, "rt", &v);
        }
    }
}

// ---------------------------------------------------------------- jobs

struct Spec {
    program: &'static str,
    args: Vec<String>,
    stdin: Option<String>,
    wall_s: u64,
    label: String,
    /// ssh may ask the user (in the view's `signin` node) and leave its
    /// master running after the job: the user's Connect only.
    asks_and_keeps: bool,
}

fn spec(program: &'static str, args: Vec<String>, wall_s: u64, label: String) -> Spec {
    Spec {
        program,
        args,
        stdin: None,
        wall_s,
        label,
        asks_and_keeps: false,
    }
}

/// The user's Connect as a job, for every host (one through ProxyJump
/// too): ssh may ask in the view (`ask`), and the master it leaves, with
/// its proxy, stays outside the job's limits (`keep`). Five minutes: room
/// to find a code on a phone.
fn connect_spec(host: &str, name: &str, path: &str) -> Spec {
    let mut s = spec(
        "ssh",
        ssh::connect_args(host, path),
        300,
        format!("Connecting to {name}"),
    );
    s.asks_and_keeps = true;
    s
}

struct Ctx<'a> {
    cx: &'a Context,
    now: u64,
    project: Project,
    own: Own,
}

impl Ctx<'_> {
    fn host_of(&self, hpc: &str) -> Result<(String, String), String> {
        self.project
            .hpcs
            .iter()
            .find(|h| h.id == hpc)
            .map(|h| (h.host.clone(), h.name.clone()))
            .ok_or_else(|| "that HPC is no longer in this project".to_string())
    }

    fn name_of(&self, hpc: &str) -> String {
        if hpc == OWN_ID {
            self.own.name()
        } else {
            self.host_of(hpc).map(|(_, n)| n).unwrap_or_default()
        }
    }
}

/// Where to run something over another HPC's master: its host and the
/// socket. Err: not connected, or connected through a socket nothing may
/// use from here.
fn target(c: &Ctx, rt: &mut Runtime, hpc: &str) -> Result<(String, String), String> {
    let (host, name) = c.host_of(hpc)?;
    let live = rt.live(hpc);
    if let Some((_, path)) = live.read_socket() {
        return Ok((host, path));
    }
    if live.socket().is_some() {
        return Err(unusable(&name));
    }
    Err(format!("{name} is not connected"))
}

fn unusable(name: &str) -> String {
    format!(
        "{name} goes through another host and its connection's socket is not known here, so nothing runs over it from here; use a terminal."
    )
}

/// What to run for `step`. Err: it can't run now (and why).
fn spec_for(c: &Ctx, rt: &mut Runtime, step: &Step, marker: &str) -> Result<Spec, String> {
    Ok(match step {
        Step::OwnVersion => spec(
            "squeue",
            vec!["--version".into()],
            30,
            "Looking for Slurm here".into(),
        ),
        Step::OwnConfig => spec(
            "scontrol",
            vec!["show".into(), "config".into()],
            30,
            "Reading this cluster's name".into(),
        ),
        Step::Resolve { hpc } => {
            let (host, name) = c.host_of(hpc)?;
            spec(
                "ssh",
                ssh::resolve_args(&host),
                10,
                format!("Reading the ssh config for {name}"),
            )
        }
        Step::Check { hpc, master, .. } => {
            let (host, name) = c.host_of(hpc)?;
            let r = rt.live(hpc).resolved.clone().unwrap_or_default();
            spec(
                "ssh",
                ssh::check_args(*master, &r, &host),
                10,
                format!("Checking the connection to {name}"),
            )
        }
        Step::Connect { hpc } => {
            let (host, name) = c.host_of(hpc)?;
            let live = rt.live(hpc);
            // The literal socket path when the hash is known: then reads can
            // name it exactly even for a host behind a ProxyJump.
            let r = live.resolved.clone().unwrap_or_default();
            let path = ssh::socket(Master::Own, &r).unwrap_or_else(|| ssh::OWN_PATTERN.into());
            live.connect = Some(Connecting::Running);
            connect_spec(&host, &name, &path)
        }
        Step::Disconnect { hpc } => {
            let (host, name) = c.host_of(hpc)?;
            let live = rt.live(hpc);
            if live.master() != Some(Master::Own) {
                return Err(format!("{name}'s connection was opened elsewhere"));
            }
            let r = live.resolved.clone().unwrap_or_default();
            let path = ssh::socket(Master::Own, &r).unwrap_or_else(|| ssh::OWN_PATTERN.into());
            spec(
                "ssh",
                ssh::exit_args(&path, &host),
                15,
                format!("Disconnecting {name}"),
            )
        }
        Step::Read { hpc } => {
            // The floor is checked again as the read starts: a read queued
            // a while ago may no longer be due.
            if !rt.live(hpc).read_due(c.now) {
                return Err(NOT_DUE.into());
            }
            let script = ssh::read_script(marker);
            let mut s = if hpc == OWN_ID {
                spec(
                    "sh",
                    vec!["-s".into()],
                    90,
                    "Reading Slurm and the shared note here".into(),
                )
            } else {
                let (host, path) = target(c, rt, hpc)?;
                spec(
                    "ssh",
                    ssh::over_master_args(&path, &host, ssh::READ_COMMAND),
                    90,
                    format!("Reading {}", c.name_of(hpc)),
                )
            };
            s.stdin = Some(script);
            s
        }
        Step::Write { hpc } => {
            let mut a = about(c.cx, hpc);
            if !a.writable() {
                return Err(NOTHING.into());
            }
            // Where it goes first, so a refusal leaves nothing in flight.
            let place = if hpc == OWN_ID {
                None
            } else {
                Some(target(c, rt, hpc)?)
            };
            let (text, expect) = a.prepare()?;
            if !util::valid_sum(&expect) {
                a.failed();
                save_about(c.cx, hpc, &a);
                return Err("the note's checksum was not understood".into());
            }
            save_about(c.cx, hpc, &a);
            // The note goes on stdin, so the script goes on the command
            // line (quoted whole; it holds no single quote and no newline).
            let script = ssh::write_script(marker, &expect);
            let mut s = match place {
                None => spec(
                    "sh",
                    vec!["-c".into(), script],
                    30,
                    "Saving the shared note here".into(),
                ),
                Some((host, path)) => spec(
                    "ssh",
                    ssh::over_master_args(&path, &host, &ssh::wrap(&script)),
                    60,
                    format!("Saving the note on {}", c.name_of(hpc)),
                ),
            };
            s.stdin = Some(notes::wire(&text));
            s
        }
        Step::Cancel { hpc, job } => {
            if !slurm::valid_job_id(job) {
                return Err(format!("{job} is not a Slurm job id"));
            }
            let label = format!("Cancelling job {job}");
            if hpc == OWN_ID {
                spec("scancel", vec![job.clone()], 30, label)
            } else {
                let (host, path) = target(c, rt, hpc)?;
                // The id is digits and `_` only (checked above).
                let remote = format!("scancel {job}");
                spec(
                    "ssh",
                    ssh::over_master_args(&path, &host, &remote),
                    30,
                    label,
                )
            }
        }
        Step::Log { hpc, job } | Step::Tail { hpc, job } => {
            if !slurm::valid_job_id(job) {
                return Err(format!("{job} is not a Slurm job id"));
            }
            let script = match step {
                Step::Tail { .. } => {
                    let f = rt
                        .logs
                        .get(&format!("{hpc}/{job}"))
                        .cloned()
                        .unwrap_or_default();
                    let mut files = vec![f.path.as_str()];
                    if !f.err.is_empty() {
                        files.push(f.err.as_str());
                    }
                    logs::tail_script(marker, &files)?
                }
                _ => {
                    let (dir, array) = job_dir(c.cx, hpc, job);
                    let w = wheres(c.cx, hpc);
                    logs::log_script(marker, job, &dir, array, logs::remembered(&w, job))
                }
            };
            let label = format!("Reading the log of job {job}");
            // The script goes on stdin: Slurm's paths never reach a
            // command line.
            let mut s = if hpc == OWN_ID {
                spec("sh", vec!["-s".into()], 60, label)
            } else {
                let (host, path) = target(c, rt, hpc)?;
                spec(
                    "ssh",
                    ssh::over_master_args(&path, &host, ssh::READ_COMMAND),
                    60,
                    label,
                )
            };
            s.stdin = Some(script);
            s
        }
    })
}

/// Start `step` as a job. Err: it did not start (and why).
fn start(
    c: &Ctx,
    rt: &mut Runtime,
    step: Step,
    chain: bool,
    priority: &str,
) -> Result<String, String> {
    let seed = rt.marker_seed(c.now);
    let marker = ssh::marker(seed);
    let s = spec_for(c, rt, &step, &marker)?;
    let mut job = json!({
        "program": s.program,
        "args": s.args,
        "cwd": "output:",
        "wall_s": s.wall_s,
        "label": s.label,
        "priority": priority,
    });
    if let Some(stdin) = s.stdin {
        job["stdin"] = json!(stdin);
    }
    if s.asks_and_keeps {
        job["ask"] = json!(true);
        job["keep"] = json!(true);
    }
    let id = match platform::job_start(c.cx, &job) {
        Ok(id) => id,
        Err(e) => {
            // A write prepared for this job is not on its way after all.
            if let Step::Write { hpc } = &step {
                let mut a = about(c.cx, hpc);
                a.failed();
                save_about(c.cx, hpc, &a);
            }
            return Err(e);
        }
    };
    rt.started(Flight {
        job: id.clone(),
        step,
        at: c.now,
        chain,
        marker,
    });
    Ok(id)
}

struct Outcome {
    exit: Option<i32>,
    timed_out: bool,
    cancelled: bool,
    stdout: String,
    stderr: String,
}

fn text_of(cx: &Context, path: &str, cap: u32) -> String {
    platform::output_read(cx, path, 0, cap)
        .map(|b| String::from_utf8_lossy(&b).into_owned())
        .unwrap_or_default()
}

/// A finished job's end, or None while it still runs.
fn outcome(cx: &Context, job: &str) -> Option<Outcome> {
    let st = platform::job_status(cx, job);
    if !st.is_null() && st["state"] != "done" {
        return None;
    }
    let mut stderr = text_of(cx, &format!(".jobs/{job}/stderr.log"), ERR_CAP);
    if let Some(e) = st["error"].as_str() {
        stderr.push_str(e);
    }
    Some(Outcome {
        exit: st["exit"].as_i64().map(|e| e as i32),
        timed_out: st["timed_out"] == true,
        cancelled: st["cancelled"] == true,
        stdout: text_of(cx, &format!(".jobs/{job}/stdout.log"), OUT_CAP),
        stderr,
    })
}

/// A run over a master failed because the master is gone (the guard made
/// ssh stop instead of connecting).
fn master_gone(stderr: &str) -> bool {
    stderr.contains("Connection closed by UNKNOWN")
        || stderr.contains("Control socket connect")
        || stderr.contains("ProxyCommand")
        || stderr.contains("kex_exchange_identification")
}

fn set_problem(rt: &mut Runtime, hpc: &str, stderr: &str) {
    let (head, detail) = ssh::plain_error(stderr);
    let live = rt.live(hpc);
    live.problem = Some(head);
    live.detail = detail;
}

fn clear_problem(rt: &mut Runtime, hpc: &str) {
    let live = rt.live(hpc);
    live.problem = None;
    live.detail = None;
}

/// The master a run went over is gone: say so by state, not as a problem.
fn lost_master(rt: &mut Runtime, hpc: &str, now: u64) {
    let live = rt.live(hpc);
    if let Some(m) = live.master() {
        live.saw(m, false, now);
    }
    live.problem = None;
    live.detail = None;
}

/// After a shared-note change: read it first if it never was (a write
/// replaces only the text it was read as), else write it where it can be.
fn write_about_soon(rt: &mut Runtime, a: &About, hpc: &str) {
    let reachable = hpc == OWN_ID || rt.live(hpc).read_socket().is_some();
    if !reachable {
        return;
    }
    if a.sum.is_none() {
        rt.enqueue(Step::Read { hpc: hpc.into() });
    } else if a.writable() {
        rt.enqueue(Step::Write { hpc: hpc.into() });
    }
}

/// What a finished job means; queues the chain's next steps.
fn digest(c: &mut Ctx, rt: &mut Runtime, f: &Flight, o: Outcome) {
    let cx = c.cx;
    let now = c.now;
    let ok = o.exit == Some(0) && !o.timed_out;
    let hpc = f.step.hpc().to_string();
    match &f.step {
        Step::OwnVersion => {
            if ok && o.stdout.to_ascii_lowercase().contains("slurm") {
                c.own.done = true;
                c.own.slurm = true;
                save_own(cx, &c.own);
            } else if no_slurm(o.exit, &o.stderr) {
                c.own = Own {
                    done: true,
                    ..Own::default()
                };
                save_own(cx, &c.own);
            }
            // Else (a timeout, a refusal): nothing is concluded; the next
            // drawing of the view asks again.
        }
        Step::OwnConfig => {
            c.own.config_tried = true;
            if ok {
                c.own.cluster = slurm::cluster_name(&o.stdout);
            }
            save_own(cx, &c.own);
        }
        Step::Resolve { .. } => {
            let live = rt.live(&hpc);
            live.resolved = Some(ssh::parse_resolved(&o.stdout));
            live.resolved_ms = now;
            if !ok {
                set_problem(rt, &hpc, &o.stderr);
            }
        }
        Step::Check {
            master, then_read, ..
        } => {
            let name = c.name_of(&hpc);
            match ssh::classify_check(o.exit, &o.stderr) {
                Check::Live => {
                    let live = rt.live(&hpc);
                    live.saw(*master, true, now);
                    if !matches!(live.connect, Some(Connecting::Running)) {
                        live.connect = None;
                    }
                    if live.read_socket().is_none() {
                        live.problem = Some(unusable(&name));
                        live.detail = None;
                    } else if *then_read && live.read_due(now) {
                        rt.enqueue(Step::Read { hpc: hpc.clone() });
                    }
                }
                other => {
                    rt.live(&hpc).saw(*master, false, now);
                    if let Check::Failed(raw) = other {
                        if !raw.is_empty() {
                            set_problem(rt, &hpc, &raw);
                        }
                    }
                    if f.chain {
                        let next = rt.live(&hpc).next_master(Some(*master));
                        if let Some(next) = next {
                            rt.enqueue(Step::Check {
                                hpc: hpc.clone(),
                                master: next,
                                then_read: *then_read,
                            });
                        }
                    }
                }
            }
        }
        Step::Connect { .. } => {
            let name = c.name_of(&hpc);
            if o.cancelled {
                rt.live(&hpc).connect = None;
            } else {
                match ssh::classify_connect(o.exit, o.timed_out, &o.stderr, &name) {
                    Connect::Connected => {
                        let live = rt.live(&hpc);
                        live.connect = None;
                        live.problem = None;
                        live.detail = None;
                        // ssh went to the background signed in: a check says
                        // whether the master is there, and the person just
                        // clicked Connect, so a read follows.
                        if live.resolved.is_none() {
                            rt.enqueue(Step::Resolve { hpc: hpc.clone() });
                        }
                        rt.enqueue(Step::Check {
                            hpc: hpc.clone(),
                            master: Master::Own,
                            then_read: true,
                        });
                    }
                    Connect::SignIn(why) => rt.live(&hpc).connect = Some(Connecting::SignIn(why)),
                    Connect::Cancelled => rt.live(&hpc).connect = None,
                    Connect::Failed(why) => {
                        let detail = ssh::plain_error(&o.stderr).1;
                        let live = rt.live(&hpc);
                        live.connect = Some(Connecting::Failed(why));
                        live.detail = detail;
                    }
                }
            }
        }
        // Closed as it was removed: nothing left to note.
        Step::Disconnect { .. } if c.host_of(&hpc).is_err() => {
            rt.hpcs.remove(&hpc);
        }
        Step::Disconnect { .. } => {
            if ok || ssh::classify_check(o.exit, &o.stderr) == Check::Gone {
                rt.live(&hpc).saw(Master::Own, false, now);
                // Its ring says so: no message to dismiss.
                clear_problem(rt, &hpc);
            } else {
                set_problem(rt, &hpc, &o.stderr);
            }
        }
        Step::Read { .. } => digest_read(c, rt, f, &o, &hpc),
        Step::Write { .. } => {
            let (parts, _) = ssh::sections(&o.stdout, &f.marker);
            let mut a = about(cx, &hpc);
            let again = if let Some(ch) = parts
                .iter()
                .find(|s| s.name == "changed" && util::valid_sum(&s.arg))
            {
                // It had changed there: nothing was written; merge onto
                // what is there now and try again.
                a.changed(&ch.body, &ch.arg, now)
            } else if parts.iter().any(|s| s.name == "written") {
                a.written(now)
            } else {
                a.failed();
                if hpc != OWN_ID && master_gone(&o.stderr) {
                    lost_master(rt, &hpc, now);
                } else {
                    let (head, detail) = ssh::plain_error(&o.stderr);
                    a.problem = Some(match detail {
                        Some(d) => format!("The note could not be saved there ({head} {d})"),
                        None => format!("The note could not be saved there: {head}"),
                    });
                }
                false
            };
            save_about(cx, &hpc, &a);
            if again {
                rt.enqueue(Step::Write { hpc: hpc.clone() });
            }
        }
        Step::Cancel { job, .. } => {
            if ok {
                let mut j = jobs(cx, &hpc);
                j.queue.retain(|q| &q.id != job);
                // Cancelled from here: no news when it shows as finished.
                j.see(job, SEEN_MAX);
                save_jobs(cx, &hpc, &j);
                rt.ui.message = Some(format!("Asked Slurm to cancel job {job}."));
            } else if hpc != OWN_ID && master_gone(&o.stderr) {
                lost_master(rt, &hpc, now);
                rt.ui.message = Some(format!(
                    "Job {job} was not cancelled: the connection is closed."
                ));
            } else {
                rt.ui.message = Some(format!(
                    "Slurm did not cancel job {job}. {}",
                    slurm::plain_problem(o.stderr.lines().last().unwrap_or("")).0
                ));
            }
        }
        Step::Log { job, .. } | Step::Tail { job, .. } => {
            let files = logs::parse_tail(&o.stdout, &f.marker);
            if let Step::Log { .. } = &f.step {
                let mut found = logs::parse_found(&o.stdout, &f.marker).unwrap_or_default();
                found.at = now;
                if found.task.is_empty() && !job.contains('_') {
                    found.task = logs::task_of(&found.path, job);
                }
                if files.is_some() || !found.path.is_empty() {
                    rt.found_log(&hpc, job, found);
                }
            }
            let problem = match &files {
                Some(_) => None,
                None if hpc != OWN_ID && master_gone(&o.stderr) => {
                    lost_master(rt, &hpc, now);
                    Some("The connection closed before the log was read.".to_string())
                }
                None if o.timed_out => Some("Reading the log took too long.".to_string()),
                None => {
                    let (head, detail) = ssh::plain_error(&o.stderr);
                    Some(match detail {
                        Some(d) => format!("The log could not be read ({head} {d})"),
                        None if head.is_empty() => "The log could not be read.".to_string(),
                        None => format!("The log could not be read: {head}"),
                    })
                }
            };
            let mut files = files.unwrap_or_default();
            let theirs = logs::not_mine(&o.stdout, &f.marker);
            let problem = problem.or_else(|| {
                (theirs && files.is_empty())
                    .then(|| format!("Job {job} is not one of your jobs here."))
            });
            let problem = problem.or_else(|| {
                files.is_empty().then(|| {
                    format!(
                        "Slurm no longer knows job {job}, and the folder it ran in is not known here, so its log can't be found."
                    )
                })
            });
            files.truncate(2);
            save_tail(
                cx,
                &hpc,
                job,
                Tail {
                    at: now,
                    files,
                    problem,
                },
            );
        }
    }
}

/// The folder a job ran in, as the last read listed it (`""`: not known),
/// and whether it is a whole array.
fn job_dir(cx: &Context, hpc: &str, job: &str) -> (String, bool) {
    let j = jobs(cx, hpc);
    j.finished
        .iter()
        .find(|f| f.id == job)
        .map(|f| (f.workdir.clone(), f.array.is_some()))
        .or_else(|| {
            j.queue
                .iter()
                .find(|q| q.id == job)
                .map(|q| (q.workdir.clone(), q.array.is_some()))
        })
        .unwrap_or_default()
}

fn digest_read(c: &mut Ctx, rt: &mut Runtime, f: &Flight, o: &Outcome, hpc: &str) {
    let cx = c.cx;
    let now = c.now;
    let name = c.name_of(hpc);
    let (parts, ended) = ssh::sections(&o.stdout, &f.marker);
    if !ended {
        if hpc != OWN_ID && master_gone(&o.stderr) {
            lost_master(rt, hpc, now);
        } else {
            set_problem(rt, hpc, &o.stderr);
        }
        return;
    }
    clear_problem(rt, hpc);
    let mut a = about(cx, hpc);
    let mut j = jobs(cx, hpc);
    j.problem = None;
    j.detail = None;
    let mut saw_squeue = false;
    let mut no_squeue = false;
    let mut wheres = Vec::new();
    for s in &parts {
        match s.name.as_str() {
            "begin" => {
                if let Some(off) = util::parse_offset(&s.arg) {
                    a.offset_min = Some(off);
                }
            }
            "about" if util::valid_sum(&s.arg) => {
                let body = if s.arg == "none" { "" } else { s.body.as_str() };
                a.read(body, &s.arg, now);
            }
            "noslurm" => no_squeue = true,
            "wheres" => wheres = logs::parse_squeue_logs(&s.body, now),
            "squeue" => {
                saw_squeue = true;
                let (queue, errors) = slurm::parse_squeue(&s.body);
                if let Some(e) = errors.first() {
                    let (head, detail) = slurm::plain_problem(e);
                    j.problem = Some(head);
                    j.detail = detail;
                }
                // A controller that did not answer keeps the last queue.
                if !(queue.is_empty() && !errors.is_empty()) {
                    j.queue = queue;
                    j.queue_ms = Some(now);
                }
            }
            "sacct" => {
                let sa = slurm::parse_sacct(&s.body);
                j.accounting_off = sa.accounting_off;
                if !(sa.jobs.is_empty() && !sa.errors.is_empty()) {
                    j.finished = sa.jobs;
                    j.finished_ms = Some(now);
                    j.settle_seen(SEEN_MAX);
                }
                if j.problem.is_none() && !sa.accounting_off {
                    if let Some(e) = sa.errors.first() {
                        let (head, detail) = slurm::plain_problem(e);
                        j.problem = Some(head);
                        j.detail = detail;
                    }
                }
            }
            _ => {}
        }
    }
    let write = a.writable();
    save_about(cx, hpc, &a);
    // The kind: Slurm once squeue answered; a server only when it was never
    // seen as Slurm (one read without squeue on the PATH never downgrades a
    // cluster).
    let known = if hpc == OWN_ID {
        Kind::Slurm
    } else {
        c.project.find(hpc).map(|h| h.kind).unwrap_or_default()
    };
    if no_squeue && known == Kind::Slurm {
        j.problem = Some(format!(
            "squeue was not found on {name} this time (not on the PATH a plain shell gets); this is the last answer."
        ));
        j.detail = None;
    }
    if saw_squeue {
        // Where jobs log, kept while they are listed: once Slurm forgets a
        // job, this is the only place its own --output is known.
        let mut kept = self::wheres(cx, hpc);
        kept.extend(wheres);
        let listed: Vec<String> = j
            .queue
            .iter()
            .map(|q| q.id.clone())
            .chain(j.finished.iter().map(|f| f.id.clone()))
            .collect();
        let listed: Vec<&str> = listed.iter().map(String::as_str).collect();
        logs::bound_wheres(&mut kept, &listed);
        write_json(cx, &wheres_file(hpc), &kept);
    }
    if saw_squeue || (no_squeue && known == Kind::Slurm) {
        save_jobs(cx, hpc, &j);
    }
    let kind = if saw_squeue {
        Some(Kind::Slurm)
    } else if no_squeue && known == Kind::Unknown {
        Some(Kind::Server)
    } else {
        None
    };
    if hpc != OWN_ID {
        if let (Some(k), Some(h)) = (kind, c.project.get_mut(hpc)) {
            if h.kind != k {
                h.kind = k;
                save_project(cx, &c.project);
            }
        }
    }
    if write {
        rt.enqueue(Step::Write { hpc: hpc.into() });
    }
}

/// Start chain steps while none is on its way; give up on jobs whose end
/// was never heard.
fn pump(c: &mut Ctx, rt: &mut Runtime) {
    for job in rt.stale(c.now) {
        if let Some(f) = rt.finished(&job, c.now) {
            match &f.step {
                Step::Connect { hpc } => rt.live(hpc).connect = None,
                Step::Write { hpc } => {
                    let mut a = about(c.cx, hpc);
                    a.failed();
                    save_about(c.cx, hpc, &a);
                }
                _ => {}
            }
        }
    }
    let mut guard = 0;
    while let Some(step) = rt.next_step() {
        guard += 1;
        if guard > 16 {
            break;
        }
        let priority = match step {
            Step::Connect { .. }
            | Step::Disconnect { .. }
            | Step::Cancel { .. }
            | Step::Log { .. }
            | Step::Tail { .. } => "user",
            _ => "background",
        };
        if let Err(why) = start(c, rt, step.clone(), true, priority) {
            not_started(c, rt, &step, &why);
        }
    }
}

/// A step that could not start: what that means.
fn not_started(c: &mut Ctx, rt: &mut Runtime, step: &Step, why: &str) {
    if why == NOTHING || why == NOT_DUE {
        return;
    }
    match step {
        Step::OwnVersion => {
            // Only a missing squeue means "no Slurm here"; anything else
            // (too many jobs waiting, say) is asked again later.
            if no_slurm(None, why) {
                c.own = Own {
                    done: true,
                    ..Own::default()
                };
                save_own(c.cx, &c.own);
            }
        }
        Step::OwnConfig => {
            c.own.config_tried = true;
            save_own(c.cx, &c.own);
        }
        Step::Connect { hpc } => {
            // The terminal way is what is left.
            rt.live(hpc).connect = Some(Connecting::SignIn(format!(
                "ssh could not start here ({why})."
            )))
        }
        Step::Check { hpc, master, .. } => {
            let live = rt.live(hpc);
            live.saw(*master, false, c.now);
            live.problem = Some(format!("Could not run ssh: {why}"));
        }
        Step::Read { hpc } if hpc == OWN_ID => {
            let mut j = jobs(c.cx, OWN_ID);
            j.problem = Some(format!("Could not read Slurm here: {why}"));
            save_jobs(c.cx, OWN_ID, &j);
        }
        Step::Read { hpc } | Step::Write { hpc } => {
            rt.live(hpc).problem = Some(why.to_string());
        }
        _ => rt.ui.message = Some(why.to_string()),
    }
}

/// Digest every job of ours that ended (their events may come later; a
/// digest happens once).
fn settle(c: &mut Ctx, rt: &mut Runtime) {
    let done: Vec<Flight> = rt
        .flights
        .iter()
        .filter(|f| outcome_ready(c.cx, &f.job))
        .cloned()
        .collect();
    for f in done {
        if let Some(o) = outcome(c.cx, &f.job) {
            rt.finished(&f.job, c.now);
            digest(c, rt, &f, o);
        }
    }
}

fn outcome_ready(cx: &Context, job: &str) -> bool {
    let st = platform::job_status(cx, job);
    st.is_null() || st["state"] == "done"
}

// ---------------------------------------------------------------- rows

/// The logs read of an HPC, read from disk only when one is open there.
fn open_tails(c: &Ctx, rt: &Runtime, hpc: &str) -> Tails {
    if rt.ui.logs_open.contains_key(hpc) {
        tails(c.cx, hpc)
    } else {
        Tails::new()
    }
}

/// The open log of `hpc` is being found or read.
fn log_busy(rt: &Runtime, hpc: &str) -> bool {
    let Some(job) = rt.ui.logs_open.get(hpc) else {
        return false;
    };
    let mine = |s: &Step| match s {
        Step::Log { hpc: h, job: j } | Step::Tail { hpc: h, job: j } => h == hpc && j == job,
        _ => false,
    };
    rt.flights.iter().any(|f| mine(&f.step)) || rt.pending.iter().any(mine)
}

/// Whether `job` is one this plugin listed for this account on `hpc`.
fn mine_here(cx: &Context, hpc: &str, job: &str) -> bool {
    let j = jobs(cx, hpc);
    let w = wheres(cx, hpc);
    let ids = j
        .queue
        .iter()
        .map(|q| q.id.as_str())
        .chain(j.finished.iter().map(|f| f.id.as_str()))
        .chain(w.keys().map(String::as_str));
    logs::mine(job, ids)
}

/// Find and read a job's log now (a person waits for it): a job of its
/// own beside the chain, else next in it.
fn read_log(c: &Ctx, rt: &mut Runtime, step: Step) {
    let already = rt.flights.iter().any(|f| f.step == step) || rt.pending.contains(&step);
    if already {
        return;
    }
    if rt.room(1) {
        if let Err(why) = start(c, rt, step.clone(), false, "user") {
            rt.ui.message = Some(why);
        }
    } else {
        rt.enqueue(step);
    }
}

fn rows(c: &Ctx, rt: &mut Runtime) -> Vec<Row> {
    let mut out = Vec::new();
    if c.own.slurm {
        let live = rt.live(OWN_ID).clone();
        out.push(Row {
            id: OWN_ID.into(),
            name: c.own.name(),
            host: None,
            kind: Kind::Slurm,
            master: None,
            unreadable: false,
            checked_ms: Some(c.now),
            connecting: None,
            connect_job: None,
            about: about(c.cx, OWN_ID),
            project: project_note(c.cx, OWN_ID),
            jobs: jobs(c.cx, OWN_ID),
            logs: rt.logs_of(OWN_ID),
            tails: open_tails(c, rt, OWN_ID),
            log_open: rt.ui.logs_open.get(OWN_ID).cloned(),
            log_busy: log_busy(rt, OWN_ID),
            terminal: String::new(),
            problem: live.problem.clone(),
            detail: live.detail.clone(),
        });
    }
    for h in &c.project.hpcs {
        let live = rt.live(&h.id).clone();
        out.push(Row {
            id: h.id.clone(),
            name: h.name.clone(),
            host: Some(h.host.clone()),
            kind: h.kind,
            master: live.master(),
            unreadable: live.master().is_some() && live.read_socket().is_none(),
            checked_ms: live.checked_ms,
            connect_job: rt
                .flights
                .iter()
                .find(|f| f.step == Step::Connect { hpc: h.id.clone() })
                .map(|f| f.job.clone()),
            connecting: live.connect.clone(),
            about: about(c.cx, &h.id),
            project: project_note(c.cx, &h.id),
            jobs: if h.kind == Kind::Slurm {
                jobs(c.cx, &h.id)
            } else {
                Jobs::default()
            },
            logs: rt.logs_of(&h.id),
            tails: open_tails(c, rt, &h.id),
            log_open: rt.ui.logs_open.get(&h.id).cloned(),
            log_busy: log_busy(rt, &h.id),
            terminal: ssh::terminal_command(&h.host),
            problem: live.problem.clone(),
            detail: live.detail.clone(),
        });
    }
    out
}

fn screen_of(c: &Ctx, rt: &mut Runtime, now: u64) -> Screen {
    let rows = rows(c, rt);
    Screen {
        rows,
        requests: c.project.requests.clone(),
        ui: rt.ui.clone(),
        now,
        workspace: platform::roots(c.cx).workspace,
        // A sign-in has its own state in its row: "Reading" is for reads.
        busy: rt
            .flights
            .iter()
            .map(|f| &f.step)
            .chain(rt.pending.iter())
            .any(|s| !matches!(s, Step::Connect { .. })),
    }
}

fn stamp_of(c: &Ctx, rt: &mut Runtime) -> String {
    let s = screen_of(c, rt, 0);
    util::fingerprint(&view::screen(&s).to_string())
}

/// Tell windows to draw the view again, only when what it shows changed
/// (the host keeps a form field's typed text across a redraw).
fn refresh_view(c: &Ctx, rt: &mut Runtime) {
    let stamp = stamp_of(c, rt);
    if stamp != rt.stamp {
        rt.stamp = stamp;
        rt.invalidated_ms = c.now;
        platform::invalidate(c.cx, VIEW);
    }
}

fn ctx(cx: &Context) -> Ctx<'_> {
    Ctx {
        cx,
        now: host::now_ms(),
        project: project(cx),
        own: own(cx),
    }
}

/// Connection checks: local only (`ssh -G`, `ssh -O check` read this
/// machine). `then_read`: a person's click (Add, Accept) may lead to a
/// read over an open connection; a hook's never does.
fn local_checks(c: &Ctx, rt: &mut Runtime, then_read: bool) {
    if !c.own.done {
        rt.enqueue(Step::OwnVersion);
    }
    for h in &c.project.hpcs {
        let live = rt.live(&h.id);
        if live.check_due(c.now) && !matches!(live.connect, Some(Connecting::Running)) {
            let resolve = live.resolve_due(c.now);
            let first = live.next_master(None);
            if resolve {
                rt.enqueue(Step::Resolve { hpc: h.id.clone() });
            }
            if let Some(m) = first {
                rt.enqueue(Step::Check {
                    hpc: h.id.clone(),
                    master: m,
                    then_read,
                });
            }
        }
    }
}

// ---------------------------------------------------------------- the view

fn render_view(c: &mut Ctx, rt: &mut Runtime) -> Value {
    rt.shown_ms = c.now;
    settle(c, rt);
    if rt.auto_due(c.now) {
        let steps = plan(&c.project, &c.own, rt, c.now, false);
        if !steps.is_empty() {
            rt.auto_ms = c.now;
        }
        for s in steps {
            rt.enqueue(s);
        }
    }
    pump(c, rt);
    let s = screen_of(c, rt, c.now);
    let tree = view::screen(&s);
    // The finished jobs drawn as new now, seen once the view is next opened.
    for row in &s.rows {
        let mut j = row.jobs.clone();
        if j.set_drawn(view::drawn_new(row, &s.workspace, &tree)) {
            save_jobs(c.cx, &row.id, &j);
        }
    }
    rt.stamp = stamp_of(c, rt);
    tree
}

/// The view was opened: what it last drew as new is seen now.
fn see_what_was_drawn(c: &Ctx) {
    let ids =
        std::iter::once(OWN_ID.to_string()).chain(c.project.hpcs.iter().map(|h| h.id.clone()));
    for id in ids {
        let mut j = jobs(c.cx, &id);
        if j.seen_what_was_drawn(SEEN_MAX) {
            save_jobs(c.cx, &id, &j);
        }
    }
}

fn payload_str<'a>(p: &'a Value, key: &str) -> &'a str {
    p.get(key).and_then(Value::as_str).unwrap_or("")
}

fn form_text(p: &Value, key: &str) -> String {
    p.get("form")
        .and_then(|f| f.get(key))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string()
}

/// Whether the host goes through another host decides how it connects,
/// so a fresh resolve comes first.
fn connect_soon(rt: &mut Runtime, hpc: &str) {
    // Its card is open while it signs in (the view keeps it so): ssh's
    // question shows there.
    let live = rt.live(hpc);
    live.connect = None;
    live.problem = None;
    live.detail = None;
    let resolve = live.resolved.is_none();
    if resolve {
        rt.enqueue(Step::Resolve {
            hpc: hpc.to_string(),
        });
    }
    rt.enqueue(Step::Connect {
        hpc: hpc.to_string(),
    });
}

fn act(c: &mut Ctx, rt: &mut Runtime, action: &str, p: &Value) -> Result<(), String> {
    let hpc = payload_str(p, "hpc").to_string();
    match action {
        "add-open" => {
            rt.ui.adding = true;
            rt.ui.add_error = None;
        }
        "add-close" => {
            rt.ui.adding = false;
            rt.ui.add_error = None;
        }
        "add" => match c
            .project
            .add(&form_text(p, "host"), &form_text(p, "name"), c.now)
        {
            Ok(_) => {
                save_project(c.cx, &c.project);
                rt.ui.adding = false;
                rt.ui.add_error = None;
                local_checks(c, rt, true);
            }
            Err(e) => rt.ui.add_error = Some(e),
        },
        "remove-ask" => rt.ui.confirm_remove = Some(hpc),
        "remove-keep" => rt.ui.confirm_remove = None,
        "remove" => {
            rt.ui.confirm_remove = None;
            // Its own connection closes first (started now: the queue is
            // forgotten with the HPC).
            if let Some(step) = rt.before_removing(&hpc) {
                let _ = start(c, rt, step, false, "user");
            }
            if c.project.remove(&hpc) {
                save_project(c.cx, &c.project);
                rt.hpcs.remove(&hpc);
                rt.pending.retain(|s| s.hpc() != hpc);
                let prefix = format!("{hpc}/");
                rt.logs.retain(|k, _| !k.starts_with(&prefix));
                rt.ui.logs_open.remove(&hpc);
            }
        }
        "edit" => {
            let note = match payload_str(p, "note") {
                "project" => "project",
                _ => "about",
            };
            // What they begin from: their Save replaces only that.
            if note == "about" {
                let mut a = about(c.cx, &hpc);
                a.begin_edit();
                save_about(c.cx, &hpc, &a);
            } else {
                let now = project_note(c.cx, &hpc);
                platform::output_write(c.cx, &note_base_file(&hpc), now.as_bytes())?;
            }
            rt.ui.editing = Some((hpc, note.to_string(), c.now));
        }
        "edit-cancel" => rt.ui.editing = None,
        "connect" => connect_soon(rt, &hpc),
        "connect-stop" => {
            let jobs: Vec<String> = rt
                .flights
                .iter()
                .filter(|f| f.step == Step::Connect { hpc: hpc.clone() })
                .map(|f| f.job.clone())
                .collect();
            for j in jobs {
                platform::job_cancel(c.cx, &j);
            }
            rt.pending
                .retain(|s| s != &Step::Connect { hpc: hpc.clone() });
            rt.live(&hpc).connect = None;
        }
        "check" => {
            let live = rt.live(&hpc);
            live.checked_ms = None;
            live.resolved = None;
            live.connect = None;
            live.problem = None;
            live.detail = None;
            rt.enqueue(Step::Resolve { hpc: hpc.clone() });
            let first = rt.live(&hpc).next_master(None).unwrap_or(Master::User);
            rt.enqueue(Step::Check {
                hpc,
                master: first,
                then_read: true,
            });
        }
        "disconnect" => {
            rt.enqueue(Step::Disconnect { hpc });
        }
        "refresh" => {
            rt.auto_ms = c.now;
            rt.ui.message = None;
            for s in plan(&c.project, &c.own, rt, c.now, true) {
                rt.enqueue(s);
            }
        }
        "save-about" => {
            rt.ui.editing = None;
            let mut a = about(c.cx, &hpc);
            a.replace(&form_text(p, "text"))?;
            save_about(c.cx, &hpc, &a);
            write_about_soon(rt, &a, &hpc);
        }
        "save-project" => {
            rt.ui.editing = None;
            let current = project_note(c.cx, &hpc);
            let base = read_bytes(c.cx, &note_base_file(&hpc))
                .map(|b| String::from_utf8_lossy(&b).into_owned())
                .unwrap_or_else(|| current.clone());
            let t = notes::project_replace(&current, &base, &form_text(p, "text"))?;
            platform::output_write(c.cx, &note_file(&hpc), t.as_bytes())?;
        }
        "cancel-ask" => rt.ui.confirm = Some((hpc, payload_str(p, "job").to_string())),
        "cancel-keep" => rt.ui.confirm = None,
        "cancel" => {
            rt.ui.confirm = None;
            let job = payload_str(p, "job").to_string();
            if !slurm::valid_job_id(&job) {
                return Err(format!("{job} is not a Slurm job id"));
            }
            rt.enqueue(Step::Cancel { hpc, job });
        }
        "log" => {
            let job = payload_str(p, "job").to_string();
            if !slurm::valid_job_id(&job) {
                return Err(format!("{job} is not a Slurm job id"));
            }
            if !mine_here(c.cx, &hpc, &job) {
                rt.ui.message = Some(format!("Job {job} is not one of your jobs here."));
                return Ok(());
            }
            // One open log a card: this one replaces any other.
            rt.ui.logs_open.insert(hpc.clone(), job.clone());
            read_log(c, rt, Step::Log { hpc, job });
        }
        "log-refresh" => {
            let job = payload_str(p, "job").to_string();
            if !slurm::valid_job_id(&job) {
                return Err(format!("{job} is not a Slurm job id"));
            }
            if !mine_here(c.cx, &hpc, &job) {
                rt.ui.message = Some(format!("Job {job} is not one of your jobs here."));
                return Ok(());
            }
            rt.ui.logs_open.insert(hpc.clone(), job.clone());
            // Where it is, once Slurm said so, needs no asking again.
            let known = rt
                .logs
                .get(&format!("{hpc}/{job}"))
                .is_some_and(|f| !f.path.is_empty() && !f.guess && f.task.is_empty());
            let step = if known {
                Step::Tail { hpc, job }
            } else {
                Step::Log { hpc, job }
            };
            read_log(c, rt, step);
        }
        "log-close" => {
            rt.ui.logs_open.remove(&hpc);
        }
        "accept" | "decline" => {
            let id = p.get("request").and_then(Value::as_u64).unwrap_or(0);
            let Some(r) = c.project.take_request(id) else {
                return Ok(());
            };
            if action == "accept" {
                match r.ask {
                    Ask::Add { host, name } => match c.project.add(&host, &name, c.now) {
                        Ok(_) => local_checks(c, rt, true),
                        Err(e) => rt.ui.message = Some(e),
                    },
                    Ask::Connect { hpc } => {
                        if c.project.find(&hpc).is_some() {
                            connect_soon(rt, &hpc);
                        }
                    }
                }
            }
            save_project(c.cx, &c.project);
        }
        "dismiss" => rt.ui.message = None,
        other => return Err(format!("no such action {other}")),
    }
    Ok(())
}

// ---------------------------------------------------------------- tools

/// The row an agent names (`here`, a name or a host); default: the HPC
/// this project runs on, else the only one.
fn pick<'a>(rows: &'a [Row], key: Option<&str>) -> Result<&'a Row, String> {
    let names = || {
        rows.iter()
            .map(|r| r.name.clone())
            .collect::<Vec<_>>()
            .join(", ")
    };
    match key.map(str::trim).filter(|k| !k.is_empty()) {
        Some(k) => rows
            .iter()
            .find(|r| r.id == k)
            .or_else(|| rows.iter().find(|r| r.name.eq_ignore_ascii_case(k)))
            .or_else(|| {
                rows.iter()
                    .find(|r| r.host.as_deref().is_some_and(|h| h.eq_ignore_ascii_case(k)))
            })
            .ok_or_else(|| {
                if rows.is_empty() {
                    "This project lists no HPCs.".to_string()
                } else {
                    format!("{k} is not one of this project's HPCs ({}).", names())
                }
            }),
        None => match rows.iter().find(|r| r.own()) {
            Some(r) => Ok(r),
            None if rows.len() == 1 => Ok(&rows[0]),
            None if rows.is_empty() => Err("This project lists no HPCs.".into()),
            None => Err(format!("Say which HPC: {}.", names())),
        },
    }
}

fn list_answer(c: &Ctx, rt: &mut Runtime, args: &Value) -> ToolResult {
    let mut rows = rows(c, rt);
    let asked = args
        .get("hpc")
        .and_then(Value::as_str)
        .filter(|h| !h.trim().is_empty());
    if let Some(h) = asked {
        match pick(&rows, Some(h)) {
            Ok(r) => rows = vec![r.clone()],
            Err(e) => return ToolResult::error(e),
        }
    }
    let with: Vec<(Row, Option<String>)> = rows
        .into_iter()
        .map(|r| {
            let path = rt.live(&r.id).read_socket().map(|(_, p)| p);
            (r, path)
        })
        .collect();
    ToolResult::text(agent::list_text(&with, c.now, asked.is_some()))
}

fn jobs_answer(c: &Ctx, rt: &mut Runtime, args: &Value, note: &str) -> ToolResult {
    let rows = rows(c, rt);
    let row = match pick(&rows, args.get("hpc").and_then(Value::as_str)) {
        Ok(r) => r,
        Err(e) => return ToolResult::error(e),
    };
    if !row.own() && row.kind == Kind::Server {
        return ToolResult::text(format!("{} has no Slurm (it is a server).", row.name));
    }
    let today = row.today(c.now);
    match args.get("job").and_then(Value::as_str) {
        Some(id) => {
            // What was read of its log, open in the view or not.
            let mut row = row.clone();
            row.tails = tails(c.cx, &row.id);
            ToolResult::text(agent::job_text(&row, id.trim(), c.now, &today))
        }
        None => {
            let ws = platform::roots(c.cx).workspace;
            ToolResult::text(agent::jobs_text(row, c.now, &today, &ws, note))
        }
    }
}

/// Start `steps` as direct jobs; the last one's id, to wait on.
fn start_direct(c: &Ctx, rt: &mut Runtime, steps: Vec<Step>) -> Option<String> {
    if steps.is_empty() || !rt.room(steps.len()) {
        return None;
    }
    let mut last = None;
    for s in steps {
        if let Ok(id) = start(c, rt, s, false, "agent") {
            last = Some(id);
        }
    }
    last
}

fn remember_wait(rt: &mut Runtime, job: &str, args: &Value) {
    if rt.waits.len() >= 8 {
        let first = rt.waits.keys().next().cloned();
        if let Some(k) = first {
            rt.waits.remove(&k);
        }
    }
    rt.waits.insert(job.to_string(), args.clone());
}

fn call(c: &mut Ctx, rt: &mut Runtime, name: &str, args: &Value) -> ToolResult {
    match name {
        "hpc_list" => {
            // Bring stale connection states up to date first: local checks
            // that lead to no read.
            let mut steps = Vec::new();
            for h in &c.project.hpcs {
                let live = rt.live(&h.id);
                if !live.check_due(c.now) || matches!(live.connect, Some(Connecting::Running)) {
                    continue;
                }
                let check = |m| Step::Check {
                    hpc: h.id.clone(),
                    master: m,
                    then_read: false,
                };
                match live.master() {
                    Some(m) => steps.push(check(m)),
                    None => {
                        let mut m = live.next_master(None);
                        while let Some(x) = m {
                            steps.push(check(x));
                            m = live.next_master(Some(x));
                        }
                    }
                }
                if live.resolve_due(c.now) {
                    rt.enqueue(Step::Resolve { hpc: h.id.clone() });
                }
            }
            if !c.own.done {
                rt.enqueue(Step::OwnVersion);
            }
            if !steps.is_empty() && !rt.room(steps.len()) {
                // Too many to start at once: the chain checks them in turn.
                for s in steps {
                    rt.enqueue(s);
                }
            } else if let Some(job) = start_direct(c, rt, steps) {
                remember_wait(rt, &job, args);
                return ToolResult::wait(
                    job,
                    "Still checking the connections; call hpc_list again in a few seconds.",
                );
            }
            list_answer(c, rt, args)
        }
        "hpc_note" => {
            let rows = rows(c, rt);
            let row = match pick(&rows, args.get("hpc").and_then(Value::as_str).or(Some(""))) {
                Ok(r) => r.clone(),
                Err(e) => return ToolResult::error(e),
            };
            let shared = match agent::about_arg(args) {
                Ok(s) => s,
                Err(e) => return ToolResult::error(e),
            };
            let today = row.today(c.now);
            let Some(line) = notes::dated_line(
                &today,
                args.get("text").and_then(Value::as_str).unwrap_or(""),
            ) else {
                return ToolResult::error("text is empty.");
            };
            if shared {
                let mut a = about(c.cx, &row.id);
                if let Err(e) = a.append(line.clone()) {
                    return ToolResult::error(e);
                }
                save_about(c.cx, &row.id, &a);
                write_about_soon(rt, &a, &row.id);
                let when = if a.locked.is_some() {
                    format!(
                        "It is kept here only: the note on {} is not rewritten from here (the user is told why).",
                        row.name
                    )
                } else if row.readable() {
                    format!(
                        "It is being written to {}'s ~/.chimaera/hpc-about.md.",
                        row.name
                    )
                } else {
                    format!(
                        "It is kept here and written to {} the next time it is connected.",
                        row.name
                    )
                };
                ToolResult::text(format!(
                    "Added to the note about {} (shared by every project that uses it): {line}\n{when}",
                    row.name
                ))
            } else {
                let text = project_note(c.cx, &row.id);
                match notes::project_append(&text, &line) {
                    Ok(t) => {
                        match platform::output_write(c.cx, &note_file(&row.id), t.as_bytes()) {
                            Ok(()) => ToolResult::text(format!(
                                "Added to this project's note on {}: {line}",
                                row.name
                            )),
                            Err(e) => ToolResult::error(e),
                        }
                    }
                    Err(e) => ToolResult::error(e),
                }
            }
        }
        "slurm_jobs" => {
            if let Some(j) = args.get("job").and_then(Value::as_str) {
                if !slurm::valid_job_id(j.trim()) {
                    return ToolResult::error(format!(
                        "{j} is not a Slurm job id (digits, or 123_4 for an array task)."
                    ));
                }
            }
            let rows = rows(c, rt);
            let row = match pick(&rows, args.get("hpc").and_then(Value::as_str)) {
                Ok(r) => r.clone(),
                Err(e) => return ToolResult::error(e),
            };
            let live = rt.live(&row.id).clone();
            let mut note = String::new();
            let read = Step::Read {
                hpc: row.id.clone(),
            };
            // One job: its log's end, read now (with the queue when due).
            let asked = args.get("job").and_then(Value::as_str).map(str::trim);
            if let Some(job) = asked {
                if row.readable() && mine_here(c.cx, &row.id, job) {
                    let mut steps = Vec::new();
                    if live.read_due(c.now) {
                        steps.push(read.clone());
                    }
                    steps.push(Step::Log {
                        hpc: row.id.clone(),
                        job: job.to_string(),
                    });
                    if let Some(w) = start_direct(c, rt, steps) {
                        remember_wait(rt, &w, args);
                        return ToolResult::wait(
                            w,
                            "Reading the job's log; call slurm_jobs again in a moment.",
                        );
                    }
                }
            }
            if row.own() {
                if live.read_due(c.now) {
                    if let Some(job) = start_direct(c, rt, vec![read]) {
                        remember_wait(rt, &job, args);
                        return ToolResult::wait(
                            job,
                            "Slurm is slow to answer; call slurm_jobs again in a moment.",
                        );
                    }
                    note = "Slurm is busy being read; this is the last answer.".into();
                }
            } else if row.kind != Kind::Server {
                if live.master().is_none() {
                    note = format!(
                        "{} is not connected. Ask the user to connect it with hpc_connect.",
                        row.name
                    );
                } else if live.read_socket().is_none() {
                    note = unusable(&row.name);
                } else if live.read_due(c.now) {
                    if live.resolved.is_none() {
                        rt.enqueue(Step::Resolve {
                            hpc: row.id.clone(),
                        });
                        rt.enqueue(read);
                        note = "Reading it now; call slurm_jobs again in a few seconds.".into();
                    } else if let Some(job) = start_direct(c, rt, vec![read]) {
                        remember_wait(rt, &job, args);
                        return ToolResult::wait(
                            job,
                            format!(
                                "{} is slow to answer; call slurm_jobs again in a moment.",
                                row.name
                            ),
                        );
                    }
                }
            }
            jobs_answer(c, rt, args, &note)
        }
        "hpc_add" => {
            let host = match ssh::valid_host(args.get("host").and_then(Value::as_str).unwrap_or(""))
            {
                Ok(h) => h,
                Err(e) => return ToolResult::error(e),
            };
            if let Some(h) = c
                .project
                .hpcs
                .iter()
                .find(|h| h.host.eq_ignore_ascii_case(&host))
            {
                return ToolResult::text(format!(
                    "{} is already in this project's list. Call hpc_list.",
                    h.name
                ));
            }
            let name = args
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            // Refuse now what accepting would refuse (a name already used).
            if let Err(e) = c.project.clone().add(&host, &name, c.now) {
                return ToolResult::error(e);
            }
            let why = args.get("why").and_then(Value::as_str).unwrap_or("");
            if let Err(e) = c.project.request(
                Ask::Add {
                    host: host.clone(),
                    name,
                },
                why,
                c.now,
            ) {
                return ToolResult::error(e);
            }
            save_project(c.cx, &c.project);
            let shown = reveal(c);
            ToolResult::text(format!("Asked the user to add {host} to this project{shown}. They accept or decline there; nothing is installed or contacted by adding it. Call hpc_list later to see whether it was added."))
        }
        "hpc_connect" => {
            let rows = rows(c, rt);
            let row = match pick(&rows, args.get("hpc").and_then(Value::as_str).or(Some(""))) {
                Ok(r) => r.clone(),
                Err(e) => return ToolResult::error(e),
            };
            if row.own() {
                return ToolResult::text(format!(
                    "This project runs on {}: no connection is needed. Use your own terminal.",
                    row.name
                ));
            }
            let live = rt.live(&row.id).clone();
            if let Some((m, path)) = live.read_socket() {
                let cmd = ssh::agent_command(m, &path, row.host.as_deref().unwrap_or(""));
                return ToolResult::text(format!("{} is connected. Use: {cmd}", row.name));
            }
            if live.socket().is_some() {
                return ToolResult::text(unusable(&row.name));
            }
            match &live.connect {
                Some(Connecting::Running) => {
                    return ToolResult::text(format!(
                        "The user is connecting {} now. Call hpc_list in a few seconds.",
                        row.name
                    ));
                }
                Some(Connecting::SignIn(why)) => {
                    return ToolResult::text(format!(
                        "{why} The user can press Connect again in the HPC view, where ssh asks them to sign in, or run this in a terminal they can see and then press Check again:\n{}\nNever type a password or code for them.",
                        row.terminal
                    ));
                }
                _ => {}
            }
            let why = args.get("why").and_then(Value::as_str).unwrap_or("");
            if let Err(e) = c.project.request(
                Ask::Connect {
                    hpc: row.id.clone(),
                },
                why,
                c.now,
            ) {
                return ToolResult::error(e);
            }
            save_project(c.cx, &c.project);
            let shown = reveal(c);
            ToolResult::text(format!("Asked the user to connect {}{shown}. They sign in themselves. Call hpc_list later: once it is connected it gives the ssh command.", row.name))
        }
        other => ToolResult::error(format!("unknown tool {other}")),
    }
}

/// Open the view beside the asking session; words for the answer.
fn reveal(c: &Ctx) -> String {
    match platform::reveal(c.cx, &json!({"view": VIEW})) {
        Ok(_) => " in the HPC view, which is now open beside this chat".into(),
        Err(_) => " in the HPC view (tell them to open HPC in the sidebar)".into(),
    }
}

// ---------------------------------------------------------------- exports

impl Plugin for HpcPlugin {
    fn tools() -> Vec<ToolDef> {
        agent::tools()
    }

    fn instructions() -> Option<String> {
        Some(agent::INSTRUCTIONS.to_string())
    }

    fn call_tool(cx: Context, name: &str, args: Value) -> ToolResult {
        let mut c = ctx(&cx);
        let mut rt = runtime(&cx);
        settle(&mut c, &mut rt);
        let answer = call(&mut c, &mut rt, name, &args);
        pump(&mut c, &mut rt);
        refresh_view(&c, &mut rt);
        save_runtime(&cx, &mut rt);
        answer
    }

    fn tool_resume(cx: Context, name: &str, job: &str) -> ToolResult {
        let mut c = ctx(&cx);
        let mut rt = runtime(&cx);
        settle(&mut c, &mut rt);
        let answer = match (name, rt.waits.remove(job)) {
            ("hpc_list", args) => list_answer(&c, &mut rt, &args.unwrap_or(Value::Null)),
            ("slurm_jobs", Some(args)) => jobs_answer(&c, &mut rt, &args, ""),
            // The call's arguments were not kept (the state was full):
            // answering for another HPC would mislead.
            ("slurm_jobs", None) => ToolResult::text(
                "The answer is ready, but which HPC was asked was not kept: call slurm_jobs again.",
            ),
            (other, _) => ToolResult::error(format!("{other} has no answer to resume")),
        };
        pump(&mut c, &mut rt);
        refresh_view(&c, &mut rt);
        save_runtime(&cx, &mut rt);
        answer
    }

    fn render(cx: Context, view: &str, args: Value) -> Result<Value, String> {
        if view != VIEW {
            return Err(format!("no such view {view}"));
        }
        let mut c = ctx(&cx);
        let mut rt = runtime(&cx);
        let fresh = rt.opened_afresh(c.now, args["width"].as_str().unwrap_or(""));
        if fresh {
            see_what_was_drawn(&c);
        }
        let tree = render_view(&mut c, &mut rt);
        save_runtime(&cx, &mut rt);
        Ok(tree)
    }

    /// A long list's next page.
    fn query(cx: Context, name: &str, args: Value) -> Result<Value, String> {
        if name != "jobs" {
            return Err(format!("no such query {name}"));
        }
        let c = ctx(&cx);
        let mut rt = runtime(&cx);
        let s = screen_of(&c, &mut rt, c.now);
        Ok(view::page(&s, &args))
    }

    fn on_action(
        cx: Context,
        view: &str,
        action: &str,
        payload: Value,
    ) -> Result<Option<Value>, String> {
        if view != VIEW {
            return Err(format!("no such view {view}"));
        }
        let mut c = ctx(&cx);
        let mut rt = runtime(&cx);
        if let Err(e) = act(&mut c, &mut rt, action, &payload) {
            rt.ui.message = Some(e);
        }
        pump(&mut c, &mut rt);
        let tree = render_view(&mut c, &mut rt);
        save_runtime(&cx, &mut rt);
        Ok(Some(tree))
    }

    fn on_event(cx: Context, event: Event) -> Option<String> {
        let mut c = ctx(&cx);
        let mut rt = runtime(&cx);
        // A flight whose end was missed would hold the chain.
        settle(&mut c, &mut rt);
        let mut line = None;
        match event {
            Event::SwitchedOn => {
                if !c.own.done {
                    rt.enqueue(Step::OwnVersion);
                }
            }
            Event::Hook(h) if h.name == "SessionStart" => {
                // Local only, and nothing it starts leads to a read.
                local_checks(&c, &mut rt, false);
                let rows = rows(&c, &mut rt);
                line = agent::hook_line(&rows, c.now);
            }
            Event::JobFinished(end) => {
                if let Some(f) = rt.finished(&end.id, c.now) {
                    if let Some(o) = outcome(&cx, &end.id) {
                        digest(&mut c, &mut rt, &f, o);
                    }
                }
            }
            _ => {}
        }
        pump(&mut c, &mut rt);
        refresh_view(&c, &mut rt);
        save_runtime(&cx, &mut rt);
        line
    }
}
