//! The glue: the `Plugin` exports, the host calls (output folder, state,
//! jobs, invalidate, reveal) and nothing else of substance. Every decision
//! is made by the pure modules; this file loads, asks them, runs the job
//! they describe and stores what they answer.
//!
//! The rules it keeps: another host is contacted only on the user's
//! Connect, or over an already-open master while the view is shown or an
//! agent called a tool; never from a hook or in the background. One chain
//! job at a time (the next step starts when one ends), and few jobs at all.

use chimaera_plugin_api::serde_json::{self, json, Value};
use chimaera_plugin_api::{host, platform, Context, Event, Level, Plugin, ToolDef, ToolResult};
use serde::de::DeserializeOwned;
use serde::Serialize;

use crate::agent;
use crate::model::{
    plan, Ask, Connecting, Flight, Jobs, Kind, Own, Project, Runtime, Step, OWN_ID,
};
use crate::notes::{self, About};
use crate::slurm;
use crate::ssh::{self, Check, Connect, Master};
use crate::util::{self, date};
use crate::view::{self, Row, Screen};

pub struct HpcPlugin;

const VIEW: &str = "hpc";
const PROJECT_FILE: &str = "hpc.json";
/// What is read of a job's output: a Slurm answer can be long.
const OUT_CAP: u32 = 4 << 20;
const ERR_CAP: u32 = 64 << 10;
/// Logs found, kept per HPC.
const LOGS_KEPT: usize = 50;
/// A view counts as shown for this long after its last render.
const SHOWN_MS: u64 = 10 * 60_000;
/// Why a Connect did not start as a job: the host has a proxy.
const PROXIED: &str = "proxied";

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
fn jobs_file(id: &str) -> String {
    format!("slurm/{id}.json")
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
    for live in rt.hpcs.values_mut() {
        while live.logs.len() > LOGS_KEPT {
            let first = live.logs.keys().next().cloned();
            if let Some(k) = first {
                live.logs.remove(&k);
            }
        }
    }
    let Ok(v) = serde_json::to_value(&*rt) else {
        return;
    };
    if host::state_put(cx, "rt", &v).is_err() {
        // Over the state cap: keep what work needs, drop what is shown only.
        for live in rt.hpcs.values_mut() {
            live.logs.clear();
        }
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
}

fn spec(program: &'static str, args: Vec<String>, wall_s: u64, label: String) -> Spec {
    Spec {
        program,
        args,
        stdin: None,
        wall_s,
        label,
    }
}

fn since(now: u64) -> String {
    date(now.saturating_sub(2 * 86_400_000))
}

/// The squeue / sacct arguments that name the user here.
fn me(own: &Own) -> Vec<String> {
    match &own.user {
        Some(u) => vec!["-u".into(), u.clone()],
        None => vec!["--me".into()],
    }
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
}

/// What to run for `step`. Err: it can't run now (and why).
fn spec_for(c: &Ctx, rt: &mut Runtime, step: &Step, marker: &str) -> Result<Spec, String> {
    let own = &c.own;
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
        Step::OwnUser => spec(
            "printenv",
            vec!["USER".into()],
            10,
            "Reading the user name".into(),
        ),
        Step::OwnHome => spec(
            "printenv",
            vec!["HOME".into()],
            10,
            "Reading the home folder".into(),
        ),
        Step::OwnQueue => {
            let mut a: Vec<String> = vec!["-h".into()];
            a.extend(me(own));
            a.extend(["-o".into(), slurm::SQUEUE_FORMAT.into()]);
            spec("squeue", a, 60, "Reading Slurm jobs here".into())
        }
        Step::OwnFinished => {
            let mut a: Vec<String> = vec!["-n".into(), "-P".into()];
            a.extend(me(own));
            a.extend([
                "-S".into(),
                since(c.now),
                "-E".into(),
                "now".into(),
                "-o".into(),
                slurm::SACCT_FIELDS.into(),
            ]);
            spec("sacct", a, 60, "Reading finished Slurm jobs here".into())
        }
        Step::OwnAbout => {
            let path = own
                .about_path()
                .ok_or("the home folder here is not known")?;
            spec("cat", vec![path], 10, "Reading the shared HPC note".into())
        }
        Step::OwnMkdir => {
            let path = own
                .about_path()
                .ok_or("the home folder here is not known")?;
            let dir = path.trim_end_matches("/hpc-about.md").to_string();
            spec(
                "mkdir",
                vec!["-p".into(), dir],
                10,
                "Making ~/.chimaera".into(),
            )
        }
        Step::OwnWrite => {
            let path = own
                .about_path()
                .ok_or("the home folder here is not known")?;
            let mut a = about(c.cx, OWN_ID);
            if !a.waiting() {
                return Err("nothing to write".into());
            }
            let current = a.text.clone();
            let text = a.prepare(&current)?;
            save_about(c.cx, OWN_ID, &a);
            let mut s = spec("tee", vec![path], 10, "Saving the shared HPC note".into());
            s.stdin = Some(format!("{text}\n"));
            s
        }
        Step::Resolve { hpc } => {
            let (host, name) = c.host_of(hpc)?;
            spec(
                "ssh",
                ssh::resolve_args(&host),
                10,
                format!("Reading the ssh config for {name}"),
            )
        }
        Step::Check { hpc, master } => {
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
            if rt.live(hpc).resolved.as_ref().is_some_and(|r| r.proxied) {
                return Err(PROXIED.into());
            }
            rt.live(hpc).connect = Some(Connecting::Running);
            // The master inherits the job's CPU limit (its wall time plus
            // 30 s), so the longest wall time gives it the most room.
            spec(
                "ssh",
                ssh::connect_args(&host),
                600,
                format!("Connecting to {name}"),
            )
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
            let (host, name) = c.host_of(hpc)?;
            let (_, path, guard) = rt
                .live(hpc)
                .socket()
                .ok_or(format!("{name} is not connected"))?;
            let remote = ssh::wrap(&ssh::read_script(marker, &since(c.now)));
            spec(
                "ssh",
                ssh::over_master_args(&path, guard, &host, &remote),
                90,
                format!("Reading {name}"),
            )
        }
        Step::Write { hpc } => {
            let (host, name) = c.host_of(hpc)?;
            let (_, path, guard) = rt
                .live(hpc)
                .socket()
                .ok_or(format!("{name} is not connected"))?;
            let mut a = about(c.cx, hpc);
            if !a.waiting() {
                return Err("nothing to write".into());
            }
            let current = a.text.clone();
            let text = a.prepare(&current)?;
            save_about(c.cx, hpc, &a);
            let remote = ssh::wrap(&ssh::write_script(marker));
            let mut s = spec(
                "ssh",
                ssh::over_master_args(&path, guard, &host, &remote),
                60,
                format!("Saving the note on {name}"),
            );
            s.stdin = Some(format!("{text}\n"));
            s
        }
        Step::Cancel { hpc, job } | Step::Log { hpc, job } => {
            if !slurm::valid_job_id(job) {
                return Err(format!("{job} is not a Slurm job id"));
            }
            let cancel = matches!(step, Step::Cancel { .. });
            let (program, args): (&'static str, Vec<String>) = if cancel {
                ("scancel", vec![job.clone()])
            } else {
                ("scontrol", vec!["show".into(), "job".into(), job.clone()])
            };
            let label = if cancel {
                format!("Cancelling job {job}")
            } else {
                format!("Finding the log of job {job}")
            };
            if hpc == OWN_ID {
                spec(program, args, 30, label)
            } else {
                let (host, name) = c.host_of(hpc)?;
                let (_, path, guard) = rt
                    .live(hpc)
                    .socket()
                    .ok_or(format!("{name} is not connected"))?;
                let remote = format!("{program} {}", args.join(" "));
                spec(
                    "ssh",
                    ssh::over_master_args(&path, guard, &host, &remote),
                    30,
                    label,
                )
            }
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
    let id = platform::job_start(c.cx, &job)?;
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

fn last_words(text: &str) -> String {
    let l = text
        .lines()
        .map(str::trim)
        .rfind(|l| !l.is_empty())
        .unwrap_or("");
    util::clip(l, 300).to_string()
}

/// A read over a master failed because the master is gone (the guard made
/// ssh stop instead of connecting).
fn master_gone(stderr: &str) -> bool {
    stderr.contains("Connection closed by UNKNOWN")
        || stderr.contains("Control socket connect")
        || stderr.contains("ProxyCommand")
        || stderr.contains("kex_exchange_identification")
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
                c.own.slurm = true;
                for s in [Step::OwnConfig, Step::OwnUser, Step::OwnHome] {
                    rt.enqueue(s);
                }
            } else {
                c.own = Own {
                    done: true,
                    ..Own::default()
                };
            }
            save_own(cx, &c.own);
        }
        Step::OwnConfig => {
            c.own.cluster = slurm::cluster_name(&o.stdout);
            save_own(cx, &c.own);
        }
        Step::OwnUser => {
            let u = o.stdout.trim();
            if ok
                && !u.is_empty()
                && u.len() < 64
                && u.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
            {
                c.own.user = Some(u.to_string());
            }
            save_own(cx, &c.own);
        }
        Step::OwnHome => {
            let h = o.stdout.trim();
            if ok && h.starts_with('/') && !h.contains('\n') {
                c.own.home = Some(h.to_string());
            }
            c.own.done = true;
            save_own(cx, &c.own);
            if shown(rt, now) {
                for s in [Step::OwnQueue, Step::OwnFinished, Step::OwnAbout] {
                    rt.enqueue(s);
                }
            }
        }
        Step::OwnQueue => {
            let mut j = jobs(cx, OWN_ID);
            let (queue, mut errors) = slurm::parse_squeue(&o.stdout);
            errors.extend(
                o.stderr
                    .lines()
                    .filter(|l| !l.trim().is_empty())
                    .take(2)
                    .map(str::to_string),
            );
            if ok || !queue.is_empty() {
                j.queue = queue;
                j.queue_ms = Some(now);
            }
            j.problem = if ok {
                None
            } else {
                errors
                    .first()
                    .cloned()
                    .or(Some("squeue did not answer".into()))
            };
            save_jobs(cx, OWN_ID, &j);
        }
        Step::OwnFinished => {
            let mut j = jobs(cx, OWN_ID);
            let s = slurm::parse_sacct(&format!("{}\n{}", o.stdout, o.stderr));
            j.accounting_off = s.accounting_off;
            if ok || !s.jobs.is_empty() || s.accounting_off {
                j.finished = s.jobs;
                j.finished_ms = Some(now);
            }
            if !ok && !s.accounting_off && j.problem.is_none() {
                j.problem = s.errors.first().cloned();
            }
            save_jobs(cx, OWN_ID, &j);
        }
        Step::OwnAbout => {
            let mut a = about(cx, OWN_ID);
            if ok {
                a.read(&o.stdout, now);
            } else if o.stderr.contains("No such file") {
                a.read("", now);
            } else {
                a.problem = Some(format!(
                    "The shared note could not be read: {}",
                    last_words(&o.stderr)
                ));
            }
            let write = a.waiting() && a.read_ms == Some(now);
            save_about(cx, OWN_ID, &a);
            if write {
                rt.enqueue(Step::OwnMkdir);
                rt.enqueue(Step::OwnWrite);
            }
        }
        Step::OwnMkdir => {}
        Step::OwnWrite => {
            let mut a = about(cx, OWN_ID);
            let expect = a.sending.as_ref().map(|s| s.expect.clone());
            if ok {
                a.written(expect.as_deref(), now);
            } else {
                a.written(None, now);
                a.problem = Some(format!(
                    "The shared note could not be saved: {}",
                    last_words(&o.stderr)
                ));
            }
            save_about(cx, OWN_ID, &a);
        }
        Step::Resolve { .. } => {
            let live = rt.live(&hpc);
            live.resolved = Some(ssh::parse_resolved(&o.stdout));
            live.resolved_ms = now;
            if !ok {
                live.problem = Some(last_words(&o.stderr)).filter(|s| !s.is_empty());
            }
        }
        Step::Check { master, .. } => {
            // A read follows a check only while the view is shown: a check
            // a hook started never leads to another host.
            let view_open = shown(rt, now);
            let live = rt.live(&hpc);
            match ssh::classify_check(o.exit, &o.stderr) {
                Check::Live => {
                    live.saw(*master, true, now);
                    if !matches!(live.connect, Some(Connecting::Running)) {
                        live.connect = None;
                    }
                    if f.chain && view_open && live.want_read && live.read_due(now) {
                        live.want_read = false;
                        rt.enqueue(Step::Read { hpc: hpc.clone() });
                    }
                }
                other => {
                    live.saw(*master, false, now);
                    if let Check::Failed(why) = other {
                        if !why.is_empty() {
                            live.problem = Some(why);
                        }
                    }
                    if f.chain {
                        match live.next_master(Some(*master)) {
                            Some(next) => {
                                rt.enqueue(Step::Check {
                                    hpc: hpc.clone(),
                                    master: next,
                                });
                            }
                            None => live.want_read = false,
                        }
                    }
                }
            }
        }
        Step::Connect { .. } => {
            let name = c.host_of(&hpc).map(|(_, n)| n).unwrap_or_default();
            let live = rt.live(&hpc);
            if o.cancelled {
                live.connect = None;
            } else {
                match ssh::classify_connect(o.exit, o.timed_out, &o.stderr, &name) {
                    Connect::Connected => {
                        live.connect = None;
                        live.problem = None;
                        live.saw(Master::Own, true, now);
                        rt.ui.message = Some(format!("Connected to {name}."));
                        if shown(rt, now) && rt.live(&hpc).read_due(now) {
                            rt.enqueue(Step::Resolve { hpc: hpc.clone() });
                            rt.enqueue(Step::Read { hpc: hpc.clone() });
                        }
                    }
                    Connect::SignIn(why) => live.connect = Some(Connecting::SignIn(why)),
                    Connect::Failed(why) => live.connect = Some(Connecting::Failed(why)),
                }
            }
        }
        Step::Disconnect { .. } => {
            let live = rt.live(&hpc);
            if ok || ssh::classify_check(o.exit, &o.stderr) == Check::Gone {
                live.saw(Master::Own, false, now);
                rt.ui.message = Some("Disconnected.".into());
            } else {
                live.problem = Some(last_words(&o.stderr));
            }
        }
        Step::Read { .. } => {
            let (parts, ended) = ssh::sections(&o.stdout, &f.marker);
            if !ended {
                let live = rt.live(&hpc);
                if master_gone(&o.stderr) {
                    if let Some(m) = live.master() {
                        live.saw(m, false, now);
                    }
                    live.problem = None;
                } else {
                    live.problem = Some(format!("Reading it failed: {}", last_words(&o.stderr)));
                }
                return;
            }
            rt.live(&hpc).problem = None;
            let mut a = about(cx, &hpc);
            let mut j = jobs(cx, &hpc);
            let mut kind = None;
            for s in &parts {
                match s.name.as_str() {
                    "about" if s.arg == "yes" => a.read(&s.body, now),
                    "about" => a.read("", now),
                    "noslurm" => kind = Some(Kind::Server),
                    "squeue" => {
                        kind = Some(Kind::Slurm);
                        let (queue, errors) = slurm::parse_squeue(&s.body);
                        j.problem = errors.first().cloned();
                        if queue.is_empty() && j.problem.is_some() {
                        } else {
                            j.queue = queue;
                        }
                        j.queue_ms = Some(now);
                    }
                    "sacct" => {
                        let sa = slurm::parse_sacct(&s.body);
                        j.accounting_off = sa.accounting_off;
                        j.finished = sa.jobs;
                        j.finished_ms = Some(now);
                        if j.problem.is_none() && !sa.accounting_off {
                            j.problem = sa.errors.first().cloned();
                        }
                    }
                    _ => {}
                }
            }
            let write = a.waiting();
            save_about(cx, &hpc, &a);
            if kind == Some(Kind::Slurm) {
                save_jobs(cx, &hpc, &j);
            }
            if let (Some(k), Some(h)) = (kind, c.project.get_mut(&hpc)) {
                if h.kind != k {
                    h.kind = k;
                    save_project(cx, &c.project);
                }
            }
            if write {
                rt.enqueue(Step::Write { hpc: hpc.clone() });
            }
        }
        Step::Write { .. } => {
            let (parts, _) = ssh::sections(&o.stdout, &f.marker);
            let old = parts
                .iter()
                .find(|s| s.name == "old")
                .map(|s| s.body.clone());
            let written = parts.iter().any(|s| s.name == "written");
            let mut a = about(cx, &hpc);
            let again = if written {
                a.written(Some(old.as_deref().unwrap_or("")), now)
            } else {
                a.written(None, now);
                if master_gone(&o.stderr) {
                    let live = rt.live(&hpc);
                    if let Some(m) = live.master() {
                        live.saw(m, false, now);
                    }
                } else {
                    a.problem = Some(format!(
                        "The note could not be saved there: {}",
                        last_words(&o.stderr)
                    ));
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
                save_jobs(cx, &hpc, &j);
                rt.ui.message = Some(format!("Asked Slurm to cancel job {job}."));
            } else {
                rt.ui.message = Some(format!(
                    "Slurm did not cancel job {job}: {}",
                    last_words(&o.stderr)
                ));
            }
        }
        Step::Log { job, .. } => {
            let fields = slurm::scontrol_fields(&o.stdout);
            let path = slurm::stdout_path(&fields).or_else(|| {
                // Slurm forgets a job minutes after it ends; its default
                // log name in its folder is the best guess left.
                let j = jobs(cx, &hpc);
                let dir = j
                    .finished
                    .iter()
                    .find(|f| &f.id == job)
                    .map(|f| f.workdir.clone())
                    .or_else(|| {
                        j.queue
                            .iter()
                            .find(|q| &q.id == job)
                            .map(|q| q.workdir.clone())
                    })
                    .filter(|d| d.starts_with('/'))?;
                Some(format!("{}/slurm-{job}.out", dir.trim_end_matches('/')))
            });
            rt.live(&hpc)
                .logs
                .insert(job.clone(), path.unwrap_or_default());
        }
    }
}

fn shown(rt: &Runtime, now: u64) -> bool {
    now.saturating_sub(rt.shown_ms) < SHOWN_MS
}

/// Start chain steps while none is on its way; give up on jobs whose end
/// was never heard.
fn pump(c: &mut Ctx, rt: &mut Runtime) {
    for job in rt.stale(c.now) {
        if let Some(f) = rt.finished(&job, c.now) {
            if let Step::Connect { hpc } = &f.step {
                rt.live(hpc).connect = None;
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
            | Step::Log { .. } => "user",
            _ => "background",
        };
        if let Err(why) = start(c, rt, step.clone(), true, priority) {
            not_started(c, rt, &step, &why);
        }
    }
}

/// A step that could not start: what that means.
fn not_started(c: &mut Ctx, rt: &mut Runtime, step: &Step, why: &str) {
    if why == "nothing to write" {
        return;
    }
    match step {
        Step::OwnVersion => {
            // No squeue here: this machine is not a Slurm cluster.
            c.own = Own {
                done: true,
                ..Own::default()
            };
            save_own(c.cx, &c.own);
        }
        Step::OwnConfig | Step::OwnUser => {}
        Step::OwnHome => {
            c.own.done = true;
            save_own(c.cx, &c.own);
        }
        Step::Connect { hpc } if why == PROXIED => {
            let name = c.host_of(hpc).map(|(_, n)| n).unwrap_or_default();
            // A master opened in a job dies with the job when its proxy is
            // a child of it (measured): only a terminal can open this one.
            rt.live(hpc).connect = Some(Connecting::SignIn(format!(
                "{name} is reached through another host, so its connection is opened from a terminal."
            )));
        }
        Step::Connect { hpc } => {
            rt.live(hpc).connect = Some(Connecting::Failed(format!("Could not start ssh: {why}")))
        }
        Step::Check { hpc, master } => {
            let live = rt.live(hpc);
            live.saw(*master, false, c.now);
            live.problem = Some(format!("Could not run ssh: {why}"));
        }
        Step::OwnQueue | Step::OwnFinished => {
            let mut j = jobs(c.cx, OWN_ID);
            j.problem = Some(format!("Could not run Slurm here: {why}"));
            save_jobs(c.cx, OWN_ID, &j);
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
            checked: true,
            connecting: None,
            about: about(c.cx, OWN_ID),
            project: project_note(c.cx, OWN_ID),
            jobs: jobs(c.cx, OWN_ID),
            logs: live.logs.clone(),
            terminal: String::new(),
            problem: live.problem.clone(),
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
            checked: live.checked_ms.is_some(),
            connecting: live.connect.clone(),
            about: about(c.cx, &h.id),
            project: project_note(c.cx, &h.id),
            jobs: if h.kind == Kind::Slurm {
                jobs(c.cx, &h.id)
            } else {
                Jobs::default()
            },
            logs: live.logs.clone(),
            terminal: ssh::terminal_command(&h.host),
            problem: live.problem.clone(),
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
        today: date(c.now),
        workspace: platform::roots(c.cx).workspace,
        busy: rt.busy(),
    }
}

/// Tell windows to draw the view again, only when what it shows changed
/// (ages aside).
fn refresh_view(c: &Ctx, rt: &mut Runtime) {
    let s = screen_of(c, rt, 0);
    let stamp = util::fingerprint(&view::screen(&s).to_string());
    if stamp != rt.stamp {
        rt.stamp = stamp;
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

/// The local steps that bring the connection states up to date (no other
/// host is contacted: `ssh -G` and `ssh -O check` read only this machine).
fn local_checks(c: &Ctx, rt: &mut Runtime) {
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
    let stamp_screen = screen_of(c, rt, 0);
    rt.stamp = util::fingerprint(&view::screen(&stamp_screen).to_string());
    tree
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

/// After a shared-note change: write it now where it can be written.
fn write_about_soon(c: &Ctx, rt: &mut Runtime, hpc: &str) {
    if hpc == OWN_ID {
        rt.enqueue(Step::OwnAbout);
    } else if rt.live(hpc).master().is_some() {
        rt.enqueue(Step::Write {
            hpc: hpc.to_string(),
        });
    }
    let _ = c;
}

/// Whether the host goes through another host decides how it connects,
/// so a fresh resolve comes first.
fn connect_soon(rt: &mut Runtime, hpc: &str) {
    let live = rt.live(hpc);
    live.connect = None;
    if live.resolved.is_none() {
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
                local_checks(c, rt);
            }
            Err(e) => rt.ui.add_error = Some(e),
        },
        "remove-ask" => rt.ui.confirm_remove = Some(hpc),
        "remove-keep" => rt.ui.confirm_remove = None,
        "remove" => {
            rt.ui.confirm_remove = None;
            if c.project.remove(&hpc) {
                save_project(c.cx, &c.project);
                rt.hpcs.remove(&hpc);
                rt.pending.retain(|s| s.hpc() != hpc);
            }
        }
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
            live.want_read = true;
            rt.enqueue(Step::Resolve { hpc: hpc.clone() });
            let first = rt.live(&hpc).next_master(None).unwrap_or(Master::User);
            rt.enqueue(Step::Check { hpc, master: first });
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
            let mut a = about(c.cx, &hpc);
            a.replace(&form_text(p, "text"))?;
            save_about(c.cx, &hpc, &a);
            write_about_soon(c, rt, &hpc);
        }
        "save-project" => {
            let t = notes::project_replace(&form_text(p, "text"))?;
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
            rt.enqueue(Step::Log { hpc, job });
        }
        "accept" | "decline" => {
            let id = p.get("request").and_then(Value::as_u64).unwrap_or(0);
            let Some(r) = c.project.take_request(id) else {
                return Ok(());
            };
            if action == "accept" {
                match r.ask {
                    Ask::Add { host, name } => match c.project.add(&host, &name, c.now) {
                        Ok(_) => local_checks(c, rt),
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

fn list_answer(c: &Ctx, rt: &mut Runtime) -> ToolResult {
    let rows = rows(c, rt);
    let with: Vec<(Row, Option<String>)> = rows
        .into_iter()
        .map(|r| {
            let path = rt.live(&r.id).socket().map(|(_, p, _)| p);
            (r, path)
        })
        .collect();
    ToolResult::text(agent::list_text(&with, c.now))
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
    let today = date(c.now);
    match args.get("job").and_then(Value::as_str) {
        Some(id) => ToolResult::text(agent::job_text(row, id.trim(), c.now, &today)),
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
            // Bring stale connection states up to date first: local checks.
            let mut steps = Vec::new();
            for h in &c.project.hpcs {
                let live = rt.live(&h.id);
                if !live.check_due(c.now) || matches!(live.connect, Some(Connecting::Running)) {
                    continue;
                }
                match live.master() {
                    Some(m) => steps.push(Step::Check {
                        hpc: h.id.clone(),
                        master: m,
                    }),
                    None => {
                        let mut m = live.next_master(None);
                        while let Some(x) = m {
                            steps.push(Step::Check {
                                hpc: h.id.clone(),
                                master: x,
                            });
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
            list_answer(c, rt)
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
            let Some(line) = notes::dated_line(
                &date(c.now),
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
                write_about_soon(c, rt, &row.id);
                let when = if row.readable() {
                    format!(
                        "it is being written to {}'s ~/.chimaera/hpc-about.md",
                        row.name
                    )
                } else {
                    format!(
                        "it is kept here and written to {} the next time it is connected",
                        row.name
                    )
                };
                ToolResult::text(format!("Added to the note about {} (shared by every project that uses it): {line}\n{}.", row.name, capital(&when)))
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
            if row.own() && live.read_due(c.now) {
                let mut steps = vec![Step::OwnQueue];
                if !row.jobs.accounting_off || row.jobs.finished_ms.is_none() {
                    steps.push(Step::OwnFinished);
                }
                if let Some(job) = start_direct(c, rt, steps) {
                    remember_wait(rt, &job, args);
                    return ToolResult::wait(
                        job,
                        "Slurm is slow to answer; call slurm_jobs again in a moment.",
                    );
                }
                note = "Slurm is busy being read; this is the last answer.".into();
            } else if !row.own() && row.kind != Kind::Server {
                if live.master().is_none() {
                    note = format!(
                        "{} is not connected. Ask the user to connect it with hpc_connect.",
                        row.name
                    );
                } else if live.read_due(c.now) {
                    if live.resolved.is_none() {
                        rt.enqueue(Step::Resolve {
                            hpc: row.id.clone(),
                        });
                        rt.enqueue(Step::Read {
                            hpc: row.id.clone(),
                        });
                        note = "Reading it now; call slurm_jobs again in a few seconds.".into();
                    } else if let Some(job) = start_direct(
                        c,
                        rt,
                        vec![Step::Read {
                            hpc: row.id.clone(),
                        }],
                    ) {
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
            if let Some((m, path, _)) = live.socket() {
                let cmd = ssh::agent_command(m, &path, row.host.as_deref().unwrap_or(""));
                return ToolResult::text(format!("{} is connected. Use: {cmd}", row.name));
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
                        "The user agreed, but {why} The user must type the password or code themselves: suggest they run this in a terminal they can see, then press Check again in the HPC view:\n{}\nNever type a password or code for them.",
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

fn capital(s: &str) -> String {
    let mut c = s.chars();
    c.next()
        .map(|f| f.to_uppercase().collect::<String>() + c.as_str())
        .unwrap_or_default()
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
        let args = rt.waits.remove(job).unwrap_or(Value::Null);
        let answer = match name {
            "hpc_list" => list_answer(&c, &mut rt),
            "slurm_jobs" => jobs_answer(&c, &mut rt, &args, ""),
            other => ToolResult::error(format!("{other} has no answer to resume")),
        };
        pump(&mut c, &mut rt);
        refresh_view(&c, &mut rt);
        save_runtime(&cx, &mut rt);
        answer
    }

    fn render(cx: Context, view: &str, _args: Value) -> Result<Value, String> {
        if view != VIEW {
            return Err(format!("no such view {view}"));
        }
        let mut c = ctx(&cx);
        let mut rt = runtime(&cx);
        let tree = render_view(&mut c, &mut rt);
        save_runtime(&cx, &mut rt);
        Ok(tree)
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
        let mut line = None;
        match event {
            Event::SwitchedOn => {
                if !c.own.done {
                    rt.enqueue(Step::OwnVersion);
                }
            }
            Event::Hook(h) if h.name == "SessionStart" => {
                // Local only: no other host is contacted from a hook.
                local_checks(&c, &mut rt);
                let rows = rows(&c, &mut rt);
                line = agent::hook_line(&rows);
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
