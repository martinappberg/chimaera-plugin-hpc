//! Slurm, read defensively: the exact formats this plugin asks for, the
//! parsers for what comes back (across Slurm versions: array rows, step
//! rows, the old `ReqMem` suffixes, accounting switched off), and every
//! line a person reads about a job. Slurm only, in this one module, so
//! another scheduler could follow. Pure: no host call.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

use crate::util::{duration, slurm_clock, slurm_secs};

/// `squeue -o`: one `|`-separated row per job, the name last (it may hold
/// a `|`; `splitn` keeps it whole). Fields without a width print in full.
pub const SQUEUE_FORMAT: &str = "%i|%F|%K|%T|%r|%N|%L|%S|%M|%C|%m|%Z|%j";
const SQUEUE_FIELDS: usize = 13;

/// `sacct -P -o`: the name last for the same reason. `NTasks` says how
/// many tasks a step ran, because `MaxRSS` is its largest single task.
pub const SACCT_FIELDS: &str =
    "JobID,State,ExitCode,Elapsed,TotalCPU,AllocCPUS,ReqMem,MaxRSS,NNodes,End,WorkDir,NTasks,JobName";
const SACCT_COUNT: usize = 13;

/// Rows kept from one answer (the view shows at most 200 a list).
pub const KEEP_MAX: usize = 500;
/// Lines of output looked at, whatever the cluster prints.
const LINES_MAX: usize = 20_000;

/// A running or waiting job, or an array as one row.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Default)]
pub struct QueueJob {
    pub id: String,
    pub name: String,
    /// Slurm's long state word (`RUNNING`, `PENDING`, …).
    pub state: String,
    pub reason: String,
    pub nodes: String,
    /// Time left (`%L`), Slurm's format.
    pub left: String,
    /// Start, or Slurm's estimate of it while waiting (`%S`).
    pub start: String,
    pub workdir: String,
    pub cpus: String,
    pub mem: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub array: Option<ArrayCounts>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Default)]
pub struct ArrayCounts {
    pub running: u64,
    pub waiting: u64,
    pub other: u64,
}

/// A job that ended (from `sacct`), or an array's ended tasks as one row.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Default)]
pub struct FinishedJob {
    pub id: String,
    pub name: String,
    pub state: String,
    pub exit: String,
    pub elapsed_s: Option<u64>,
    pub cpu_s: Option<u64>,
    pub cpus: u64,
    pub req_mem: Option<u64>,
    /// The largest single task's peak memory (`MaxRSS`), over all steps.
    pub max_rss: Option<u64>,
    /// How many tasks ran in the step that peak came from.
    #[serde(default)]
    pub rss_tasks: u64,
    pub workdir: String,
    pub end: String,
    /// An array: how many tasks ended each way (`COMPLETED` → 8).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub array: Option<BTreeMap<String, u64>>,
}

/// What `sacct` answered.
#[derive(Debug, Default, PartialEq)]
pub struct Sacct {
    pub jobs: Vec<FinishedJob>,
    pub accounting_off: bool,
    pub errors: Vec<String>,
}

fn word(state: &str) -> String {
    state
        .split_whitespace()
        .next()
        .unwrap_or("")
        .trim_end_matches('+')
        .to_ascii_uppercase()
}

/// How many tasks an array range names: `5-10%2`, `[1-3,7]`, `1-9:2`.
pub fn task_count(range: &str) -> u64 {
    let r = range.split('%').next().unwrap_or("");
    let r = r.trim_matches(|c| c == '[' || c == ']');
    let mut n: u64 = 0;
    for part in r.split(',').filter(|p| !p.is_empty()) {
        let (span, step) = match part.split_once(':') {
            Some((s, st)) => (s, st.parse::<u64>().unwrap_or(1).max(1)),
            None => (part, 1),
        };
        n += match span.split_once('-') {
            Some((a, b)) => match (a.parse::<u64>(), b.parse::<u64>()) {
                (Ok(a), Ok(b)) if b >= a => (b - a) / step + 1,
                _ => 1,
            },
            None => 1,
        };
        if n > 1_000_000 {
            return 1_000_000;
        }
    }
    n.max(1)
}

/// `squeue -h -o SQUEUE_FORMAT` → jobs (arrays as one row each, in the
/// order Slurm listed them) and lines that were not rows (an error).
pub fn parse_squeue(text: &str) -> (Vec<QueueJob>, Vec<String>) {
    let mut jobs: Vec<QueueJob> = Vec::new();
    let mut arrays: BTreeMap<String, usize> = BTreeMap::new();
    let mut errors = Vec::new();
    for line in text.lines().take(LINES_MAX) {
        let line = line.trim_end_matches('\r');
        if line.trim().is_empty() {
            continue;
        }
        let f: Vec<&str> = line.splitn(SQUEUE_FIELDS, '|').map(str::trim).collect();
        if f.len() < SQUEUE_FIELDS || !f[0].starts_with(|c: char| c.is_ascii_digit()) {
            if errors.len() < 3 {
                errors.push(crate::util::clip(line.trim(), 300).to_string());
            }
            continue;
        }
        let state = word(f[3]);
        let task = f[2];
        let is_array = !task.is_empty() && task != "N/A" && task != "(null)";
        let row = QueueJob {
            id: if is_array {
                f[1].to_string()
            } else {
                f[0].to_string()
            },
            name: f[12].to_string(),
            state: state.clone(),
            reason: f[4].to_string(),
            nodes: f[5].to_string(),
            left: f[6].to_string(),
            start: f[7].to_string(),
            workdir: f[11].to_string(),
            cpus: f[9].to_string(),
            mem: f[10].to_string(),
            array: None,
        };
        if !is_array {
            if jobs.len() < KEEP_MAX {
                jobs.push(row);
            }
            continue;
        }
        let tasks = task_count(task);
        let at = match arrays.get(&row.id) {
            Some(&at) => at,
            None => {
                if jobs.len() >= KEEP_MAX {
                    continue;
                }
                arrays.insert(row.id.clone(), jobs.len());
                let mut first = row.clone();
                first.reason = String::new();
                first.nodes = String::new();
                first.left = String::new();
                first.start = String::new();
                first.array = Some(ArrayCounts::default());
                jobs.push(first);
                jobs.len() - 1
            }
        };
        let job = &mut jobs[at];
        let counts = job.array.get_or_insert_with(ArrayCounts::default);
        match state.as_str() {
            "RUNNING" | "COMPLETING" | "CONFIGURING" => {
                counts.running += tasks;
                if job.nodes.is_empty() {
                    job.nodes = row.nodes.clone();
                } else if job.nodes != row.nodes && !job.nodes.ends_with('…') {
                    job.nodes = format!("{} …", job.nodes);
                }
                let shorter = match (slurm_secs(&row.left), slurm_secs(&job.left)) {
                    (Some(a), Some(b)) => a < b,
                    (Some(_), None) => true,
                    _ => false,
                };
                if shorter || job.left.is_empty() {
                    job.left = row.left.clone();
                }
            }
            "PENDING" => {
                counts.waiting += tasks;
                job.reason = row.reason.clone();
                job.start = row.start.clone();
            }
            _ => counts.other += tasks,
        }
        job.state = if counts.running > 0 {
            "RUNNING".into()
        } else if counts.waiting > 0 {
            "PENDING".into()
        } else {
            state
        };
    }
    (jobs, errors)
}

/// A pending reason, in plain words.
pub fn reason_text(reason: &str) -> String {
    let r = reason.trim().trim_start_matches('(').trim_end_matches(')');
    let plain = match r {
        "" | "None" => "Waiting",
        "Priority" => "Waiting its turn",
        "Resources" => "Waiting for a node",
        "Dependency" => "Waiting for another job to finish",
        "DependencyNeverSatisfied" => "Will never start: a job it waits for did not succeed",
        "BeginTime" => "Waiting for its start time",
        "JobHeldUser" => "Held by you",
        "JobHeldAdmin" => "Held by the admins",
        "PartitionDown" | "PartitionInactive" => "Waiting: its partition is down",
        "PartitionTimeLimit" => "Will not start: it asks for more time than its partition allows",
        "PartitionNodeLimit" => "Will not start: it asks for more nodes than its partition allows",
        "BadConstraints" => "Will not start: no node has what it asks for",
        "InvalidAccount" | "InvalidQOS" => "Will not start: its account or QOS is not valid here",
        "Licenses" => "Waiting for a license",
        "NodeDown" => "Waiting: a node it needs is down",
        "Reservation" => "Waiting for its reservation",
        "Cleaning" => "Waiting while its last run is cleaned up",
        "Prolog" => "Starting",
        "JobArrayTaskLimit" => "Waiting: the array runs a set number of tasks at a time",
        _ => "",
    };
    if !plain.is_empty() {
        return plain.to_string();
    }
    if r.starts_with("ReqNodeNotAvail") {
        return "Waiting: the nodes it asks for are not available".into();
    }
    if [
        "QOS", "Assoc", "MaxCpu", "MaxNode", "MaxJob", "MaxMem", "MaxGRES",
    ]
    .iter()
    .any(|p| r.starts_with(p))
    {
        return format!("Waiting: at {}", limit_words(r));
    }
    // A reason this does not know: a short word of it, never a long token.
    format!("Waiting ({})", short_reason(r))
}

/// Which limit of the account a QOS or association reason names.
fn limit_words(reason: &str) -> &'static str {
    let r = reason.to_ascii_lowercase();
    let has = |w: &str| r.contains(w);
    if has("minutes") || has("runmins") || has("billing") {
        "your account's compute-time allowance"
    } else if has("job") || has("submit") {
        "the most jobs your account may run at once"
    } else if has("gres") || has("gpu") {
        "your account's GPU limit"
    } else if has("cpu") {
        "your account's CPU limit"
    } else if has("mem") {
        "your account's memory limit"
    } else if has("node") {
        "your account's node limit"
    } else if has("wall") || has("time") {
        "your account's time limit"
    } else {
        "a limit of your account"
    }
}

/// An unknown reason cut to its first word or 24 characters.
fn short_reason(reason: &str) -> String {
    let first = reason.split([',', ' ', '(']).next().unwrap_or(reason);
    let cut: String = first.chars().take(24).collect();
    if cut.len() < reason.len() {
        format!("{cut}…")
    } else {
        cut
    }
}

/// The one status line of a running or waiting job, as the view and the
/// agents read it. `today` is `YYYY-MM-DD`, for Slurm's estimates.
pub fn status_line(job: &QueueJob, today: &str) -> String {
    if let Some(a) = &job.array {
        let mut parts = Vec::new();
        if a.running > 0 {
            let on = if job.nodes.is_empty() || job.nodes == "(null)" {
                String::new()
            } else {
                format!(" on {}", job.nodes)
            };
            parts.push(format!("{} running{on}", a.running));
        }
        if a.waiting > 0 {
            let why = reason_text(&job.reason);
            parts.push(match why.strip_prefix("Waiting") {
                Some(rest) => format!("{} waiting{rest}", a.waiting),
                None => format!("{} waiting · {why}", a.waiting),
            });
        }
        if a.other > 0 {
            parts.push(format!("{} other", a.other));
        }
        return format!("Array: {}", parts.join(" · "));
    }
    let nodes = if job.nodes.is_empty() || job.nodes == "(null)" {
        None
    } else {
        Some(job.nodes.as_str())
    };
    match job.state.as_str() {
        "RUNNING" => {
            let mut s = match nodes {
                Some(n) => format!("Running on {n}"),
                None => "Running".to_string(),
            };
            if let Some(left) = slurm_secs(&job.left) {
                s.push_str(&format!(" · {} left", duration(left)));
            } else if job.left.eq_ignore_ascii_case("UNLIMITED") {
                s.push_str(" · no time limit");
            }
            s
        }
        "PENDING" => {
            let mut s = reason_text(&job.reason);
            if let Some(at) = slurm_clock(&job.start, today) {
                s.push_str(&format!(" · Slurm estimates {at}"));
            }
            s
        }
        "COMPLETING" => "Finishing".into(),
        "CONFIGURING" => match nodes {
            Some(n) => format!("Starting on {n}"),
            None => "Starting".into(),
        },
        "SUSPENDED" => "Paused by Slurm".into(),
        "REQUEUED" | "REQUEUE_HOLD" | "REQUEUE_FED" => "Put back in the queue".into(),
        "STOPPED" => "Stopped".into(),
        other => format!("Slurm says {other}"),
    }
}

/// Bytes from a Slurm size: `123456K`, `1.5G`, `4000M`, `0`. A bare
/// number is `default_unit`.
fn size(text: &str, default_unit: u64) -> Option<u64> {
    let t = text.trim();
    if t.is_empty() {
        return None;
    }
    let (num, unit) = match t.char_indices().find(|(_, c)| c.is_ascii_alphabetic()) {
        Some((i, _)) => (&t[..i], &t[i..]),
        None => (t, ""),
    };
    let n: f64 = num.parse().ok()?;
    let mult = match unit.chars().next().map(|c| c.to_ascii_uppercase()) {
        None => default_unit,
        Some('K') => 1 << 10,
        Some('M') => 1 << 20,
        Some('G') => 1 << 30,
        Some('T') => 1 << 40,
        Some('P') => 1 << 50,
        _ => return None,
    };
    Some((n * mult as f64) as u64)
}

/// `ReqMem` in bytes for the whole job: old Slurm's `4000Mc` is per CPU and
/// `64Gn` per node; newer Slurm prints the job's request.
pub fn req_mem(text: &str, cpus: u64, nodes: u64) -> Option<u64> {
    let t = text.trim();
    let (t, per) = match t.chars().last() {
        Some('c') => (&t[..t.len() - 1], cpus.max(1)),
        Some('n') => (&t[..t.len() - 1], nodes.max(1)),
        _ => (t, 1),
    };
    size(t, 1 << 20).map(|b| b.saturating_mul(per))
}

/// `sacct -n -P -o SACCT_FIELDS` → ended jobs (steps folded into their
/// job, an array's tasks into one row), newest first. sacct lists oldest
/// first, so a long answer keeps its last lines, and the cap applies only
/// after steps and array tasks are folded.
pub fn parse_sacct(text: &str) -> Sacct {
    let mut out = Sacct::default();
    let mut by_base: BTreeMap<String, FinishedJob> = BTreeMap::new();
    let mut order: Vec<String> = Vec::new();
    let all: Vec<&str> = text.lines().collect();
    let skip = all.len().saturating_sub(LINES_MAX);
    for line in all.into_iter().skip(skip) {
        let line = line.trim_end_matches('\r');
        if line.trim().is_empty() {
            continue;
        }
        let low = line.to_ascii_lowercase();
        if low.contains("accounting storage is disabled")
            || low.contains("accounting_storage/none")
            || low.contains("slurmdbd: no such")
        {
            out.accounting_off = true;
            continue;
        }
        let f: Vec<&str> = line.splitn(SACCT_COUNT, '|').map(str::trim).collect();
        if f.len() < SACCT_COUNT || !f[0].starts_with(|c: char| c.is_ascii_digit()) {
            if out.errors.len() < 3 {
                out.errors
                    .push(crate::util::clip(line.trim(), 300).to_string());
            }
            continue;
        }
        let (base, step) = match f[0].split_once('.') {
            Some((b, s)) => (b.to_string(), Some(s)),
            None => (f[0].to_string(), None),
        };
        if !by_base.contains_key(&base) {
            order.push(base.clone());
        }
        let job = by_base.entry(base.clone()).or_insert_with(|| FinishedJob {
            id: base.clone(),
            ..FinishedJob::default()
        });
        let rss = size(f[7], 1 << 10);
        if let Some(r) = rss {
            if job.max_rss.is_none_or(|m| r > m) {
                job.max_rss = Some(r);
                job.rss_tasks = f[11].parse().unwrap_or(1);
            }
        }
        if step.is_none() {
            let cpus: u64 = f[5].parse().unwrap_or(0);
            let nodes: u64 = f[8].parse().unwrap_or(1);
            job.name = f[12].to_string();
            job.state = word(f[1]);
            job.exit = f[2].to_string();
            job.elapsed_s = slurm_secs(f[3]);
            job.cpu_s = slurm_secs(f[4]);
            job.cpus = cpus;
            job.req_mem = req_mem(f[6], cpus, nodes);
            job.workdir = f[10].to_string();
            job.end = f[9].to_string();
        }
    }
    // Arrays: tasks `123_4` become one row `123`.
    let mut rows: Vec<FinishedJob> = Vec::new();
    let mut arrays: BTreeMap<String, usize> = BTreeMap::new();
    for base in order {
        let Some(job) = by_base.remove(&base) else {
            continue;
        };
        if job.state.is_empty() || still_queued(&job.state) {
            continue;
        }
        match base.split_once('_') {
            None => rows.push(job),
            Some((array, _)) => match arrays.get(array) {
                None => {
                    arrays.insert(array.to_string(), rows.len());
                    let mut row = job.clone();
                    row.id = array.to_string();
                    row.array = Some(BTreeMap::from([(job.state.clone(), 1)]));
                    rows.push(row);
                }
                Some(&at) => {
                    let row = &mut rows[at];
                    if let Some(counts) = row.array.as_mut() {
                        *counts.entry(job.state.clone()).or_default() += 1;
                    }
                    row.elapsed_s = row.elapsed_s.max(job.elapsed_s);
                    if job.max_rss > row.max_rss {
                        row.max_rss = job.max_rss;
                        row.rss_tasks = job.rss_tasks;
                    }
                    if job.end > row.end {
                        row.end = job.end.clone();
                    }
                    if job.state != "COMPLETED" {
                        row.state = job.state.clone();
                        row.exit = job.exit.clone();
                    }
                }
            },
        }
    }
    rows.sort_by(|a, b| b.end.cmp(&a.end));
    rows.truncate(KEEP_MAX);
    out.jobs = rows;
    out
}

fn still_queued(state: &str) -> bool {
    matches!(
        state,
        "RUNNING" | "PENDING" | "REQUEUED" | "SUSPENDED" | "RESIZING" | "COMPLETING"
    )
}

/// How a job ended, in plain words.
pub fn how_ended(state: &str, exit: &str) -> String {
    let (code, signal) = match exit.split_once(':') {
        Some((c, s)) => (c.parse::<i64>().unwrap_or(0), s.parse::<i64>().unwrap_or(0)),
        None => (exit.parse::<i64>().unwrap_or(0), 0),
    };
    match state {
        "COMPLETED" => "Finished".into(),
        "FAILED" if signal > 0 => format!("Failed (signal {signal})"),
        "FAILED" => format!("Failed (exit {code})"),
        "CANCELLED" => "Cancelled".into(),
        "TIMEOUT" => "Ran out of time".into(),
        "OUT_OF_MEMORY" => "Ran out of memory".into(),
        "NODE_FAIL" => "A node failed".into(),
        "PREEMPTED" => "Preempted".into(),
        "BOOT_FAIL" => "Its node failed to start".into(),
        "DEADLINE" => "Missed its deadline".into(),
        "REVOKED" => "Revoked".into(),
        other => format!("Slurm says {other}"),
    }
}

/// `6`, `0.3`, `12`: one decimal under ten, whole above.
fn num(x: f64) -> String {
    if x >= 9.95 {
        format!("{}", x.round() as u64)
    } else {
        let s = format!("{x:.1}");
        s.strip_suffix(".0").map(str::to_string).unwrap_or(s)
    }
}

/// `used 6 of 64 GB · 2 of 16 CPUs`, from what Slurm recorded; the parts
/// it did not record are left out. `MaxRSS` is one task's peak, so a step
/// of several tasks says so (`2 GB a task at most (16 tasks), asked 64
/// GB`) instead of comparing one task with the whole request.
pub fn usage(job: &FinishedJob) -> Option<String> {
    let mut parts = Vec::new();
    if let Some(rss) = job.max_rss {
        let (unit, div) = match job.req_mem.unwrap_or(rss).max(rss) {
            b if b >= 1 << 30 => ("GB", (1u64 << 30) as f64),
            _ => ("MB", (1u64 << 20) as f64),
        };
        let peak = num(rss as f64 / div);
        match job.req_mem.filter(|r| *r > 0) {
            Some(req) if job.rss_tasks > 1 => parts.push(format!(
                "{peak} {unit} a task at most ({} tasks), asked {} {unit}",
                job.rss_tasks,
                num(req as f64 / div)
            )),
            Some(req) => parts.push(format!("{peak} of {} {unit}", num(req as f64 / div))),
            None if job.rss_tasks > 1 => parts.push(format!(
                "{peak} {unit} a task at most ({} tasks)",
                job.rss_tasks
            )),
            None => parts.push(format!("{peak} {unit}")),
        }
    }
    if let (Some(cpu), Some(el)) = (job.cpu_s, job.elapsed_s) {
        if el > 0 && job.cpus > 0 {
            let used = cpu as f64 / el as f64;
            parts.push(format!("{} of {} CPUs", num(used), job.cpus));
        }
    }
    if parts.is_empty() {
        None
    } else {
        Some(format!("used {}", parts.join(" · ")))
    }
}

/// The line of a finished job: `Finished · ran 2 h 10 min · used 6 of 64
/// GB · 2 of 16 CPUs`, or an array's counts.
pub fn finished_line(job: &FinishedJob) -> String {
    let mut s = match &job.array {
        Some(counts) => {
            let total: u64 = counts.values().sum();
            let each: Vec<String> = counts
                .iter()
                .map(|(state, n)| format!("{n} {}", how_ended(state, "").to_lowercase()))
                .collect();
            format!("Array of {total}: {}", each.join(", "))
        }
        None => how_ended(&job.state, &job.exit),
    };
    if let Some(el) = job.elapsed_s {
        let ran = if job.array.is_some() {
            "longest ran"
        } else {
            "ran"
        };
        s.push_str(&format!(" · {ran} {}", duration(el)));
    }
    if let Some(u) = usage(job) {
        s.push_str(&format!(" · {u}"));
    }
    s
}

/// `scontrol show job <id>`: its `Key=Value` fields (a value runs to the
/// next ` Key=` or the line's end; StdOut and WorkDir sit on their own
/// lines and keep their spaces).
pub fn scontrol_fields(text: &str) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for line in text.lines().take(200) {
        let line = line.trim();
        for key in ["StdOut", "StdErr", "WorkDir", "Command"] {
            if let Some(v) = line.strip_prefix(&format!("{key}=")) {
                out.insert(key.to_string(), v.to_string());
            }
        }
        if ["StdOut=", "StdErr=", "WorkDir=", "Command="]
            .iter()
            .any(|k| line.starts_with(k))
        {
            continue;
        }
        for tok in line.split_whitespace() {
            if let Some((k, v)) = tok.split_once('=') {
                if !k.is_empty() && k.chars().all(|c| c.is_ascii_alphanumeric() || c == ':') {
                    out.entry(k.to_string()).or_insert_with(|| v.to_string());
                }
            }
        }
    }
    out
}

/// A job's output file from `scontrol show job`, its `%` patterns filled
/// in (older Slurm prints them as written: `slurm-%j.out`).
pub fn stdout_path(fields: &BTreeMap<String, String>) -> Option<String> {
    let raw = fields.get("StdOut")?.trim();
    if raw.is_empty() || raw == "(null)" {
        return None;
    }
    let get = |k: &str| fields.get(k).map(String::as_str).unwrap_or("");
    let job = get("JobId");
    let array = match get("ArrayJobId") {
        "" => job,
        a => a,
    };
    let task = get("ArrayTaskId");
    let user = get("UserId").split('(').next().unwrap_or("");
    let mut out = String::new();
    let mut chars = raw.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '%' {
            out.push(c);
            continue;
        }
        // `%5j` style widths are rare; the digits are skipped.
        while chars.peek().is_some_and(|c| c.is_ascii_digit()) {
            chars.next();
        }
        match chars.next() {
            Some('j') => out.push_str(job),
            Some('A') => out.push_str(array),
            Some('a') => out.push_str(task),
            Some('x') => out.push_str(get("JobName")),
            Some('u') => out.push_str(user),
            Some('%') => out.push('%'),
            Some(other) => {
                out.push('%');
                out.push(other);
            }
            None => out.push('%'),
        }
    }
    Some(out)
}

/// `ClusterName` from `scontrol show config`.
pub fn cluster_name(config: &str) -> Option<String> {
    config.lines().find_map(|l| {
        let (k, v) = l.split_once('=')?;
        (k.trim() == "ClusterName")
            .then(|| v.trim().to_string())
            .filter(|v| !v.is_empty() && v != "(null)")
    })
}

/// A Slurm job id a person may cancel or ask the log of: `123`, `123_4`
/// (one array task) — digits and one underscore, nothing a shell reads.
pub fn valid_job_id(id: &str) -> bool {
    let mut parts = id.split('_');
    let ok = |p: Option<&str>| {
        p.is_some_and(|p| !p.is_empty() && p.len() <= 12 && p.bytes().all(|b| b.is_ascii_digit()))
    };
    let first = ok(parts.next());
    match parts.next() {
        None => first,
        Some(t) => first && ok(Some(t)) && parts.next().is_none(),
    }
}

/// A line Slurm printed instead of an answer, in this plugin's words, with
/// the line itself as a quiet detail when it is not one it knows.
pub fn plain_problem(line: &str) -> (String, Option<String>) {
    let l = line.trim();
    if l.contains("Unable to contact slurm controller") || l.contains("Socket timed out") {
        return (
            "Slurm's controller did not answer; this is the last answer.".into(),
            None,
        );
    }
    if l.contains("Invalid user") {
        return ("Slurm does not know this user here.".into(), None);
    }
    (
        "Slurm did not answer as expected.".into(),
        (!l.is_empty()).then(|| crate::util::clip(l, 300).to_string()),
    )
}

/// Whether `dir` is `root` or inside it.
pub fn inside(dir: &str, root: &str) -> bool {
    let root = root.trim_end_matches('/');
    !root.is_empty() && (dir == root || dir.starts_with(&format!("{root}/")))
}

#[cfg(test)]
mod tests {
    use super::*;

    // A recent Slurm's squeue with SQUEUE_FORMAT: a plain running job, a
    // waiting one with an estimate, an array with two running tasks and
    // its waiting rest, a held job, a name with a `|` in it.
    const SQUEUE: &str = "\
4101|4101|N/A|RUNNING|None|node-12|2:10:00|2026-12-09T10:00:00|1:50:00|16|64G|/home/u/proj/run|align
4102|4102|N/A|PENDING|Resources|||2026-12-09T14:20:00|0:00|8|32G|/home/u/proj|call-variants
4200_1|4200|1|RUNNING|None|node-3|45:00|2026-12-09T11:00:00|15:00|4|8G|/home/u/other|sweep
4200_2|4200|2|RUNNING|None|node-4|50:00|2026-12-09T11:00:00|10:00|4|8G|/home/u/other|sweep
4200_[3-10%2]|4200|3-10%2|PENDING|JobArrayTaskLimit|||N/A|0:00|4|8G|/home/u/other|sweep
4300|4300|N/A|PENDING|JobHeldUser|||N/A|0:00|1|1G|/home/u|odd|name
";

    #[test]
    fn squeue_rows_and_arrays() {
        let (jobs, errors) = parse_squeue(SQUEUE);
        assert!(errors.is_empty(), "{errors:?}");
        assert_eq!(jobs.len(), 4);
        assert_eq!(jobs[0].id, "4101");
        assert_eq!(
            status_line(&jobs[0], "2026-12-09"),
            "Running on node-12 · 2 h 10 min left"
        );
        assert_eq!(
            status_line(&jobs[1], "2026-12-09"),
            "Waiting for a node · Slurm estimates 2:20 pm"
        );
        let array = &jobs[2];
        assert_eq!(array.id, "4200");
        assert_eq!(
            array.array,
            Some(ArrayCounts {
                running: 2,
                waiting: 8,
                other: 0
            })
        );
        assert_eq!(array.left, "45:00");
        assert_eq!(
            status_line(array, "2026-12-09"),
            "Array: 2 running on node-3 … · 8 waiting: the array runs a set number of tasks at a time"
        );
        assert_eq!(jobs[3].name, "odd|name");
        assert_eq!(status_line(&jobs[3], "2026-12-09"), "Held by you");
    }

    #[test]
    fn squeue_errors_and_old_quirks() {
        // An old squeue pads nothing but prints `(null)` for empty nodes and
        // a bare minute count for time left; an error is not a row.
        let text = "slurm_load_jobs error: Unable to contact slurm controller (connect failure)\n\
                    77|77|N/A|RUNNING|None|(null)|UNLIMITED|N/A|0:01|1|0|/tmp|x\n\
                    78|78|N/A|COMPLETING|None|node-1|0:00|N/A|0:01|1|0|/tmp|y\n";
        let (jobs, errors) = parse_squeue(text);
        assert_eq!(jobs.len(), 2);
        assert_eq!(errors.len(), 1);
        assert!(errors[0].contains("Unable to contact"));
        assert_eq!(status_line(&jobs[0], "x"), "Running · no time limit");
        assert_eq!(status_line(&jobs[1], "x"), "Finishing");
        let weird = QueueJob {
            state: "SPECIAL_EXIT".into(),
            ..QueueJob::default()
        };
        assert_eq!(status_line(&weird, "x"), "Slurm says SPECIAL_EXIT");
    }

    #[test]
    fn reasons_read_plainly() {
        assert_eq!(reason_text("Priority"), "Waiting its turn");
        assert_eq!(
            reason_text("(Dependency)"),
            "Waiting for another job to finish"
        );
        assert_eq!(
            reason_text("ReqNodeNotAvail, UnavailableNodes:node-[1-4]"),
            "Waiting: the nodes it asks for are not available"
        );
        assert_eq!(
            reason_text("QOSMaxCpuPerUserLimit"),
            "Waiting: at your account's CPU limit"
        );
        assert_eq!(
            reason_text("QOSMaxJobsPerUserLimit"),
            "Waiting: at the most jobs your account may run at once"
        );
        assert_eq!(
            reason_text("AssocGrpCPUMinutesLimit"),
            "Waiting: at your account's compute-time allowance"
        );
        assert_eq!(
            reason_text("QOSGrpCpuMinutesLimit_waiting_for_the_storage_quota_review"),
            "Waiting: at your account's compute-time allowance"
        );
        assert_eq!(reason_text("Something"), "Waiting (Something)");
        assert_eq!(
            reason_text("WaitingForTheStorageQuotaReviewOfTheProjectAllocation"),
            "Waiting (WaitingForTheStorageQuot…)"
        );
    }

    #[test]
    fn array_ranges_count() {
        assert_eq!(task_count("3-10%2"), 8);
        assert_eq!(task_count("[1-3,7]"), 4);
        assert_eq!(task_count("1-9:2"), 5);
        assert_eq!(task_count("5"), 1);
        assert_eq!(task_count("0-4294967295"), 1_000_000);
    }

    // sacct -n -P with SACCT_FIELDS: a job with its steps, a failed one, an
    // array of three tasks, an old-style per-CPU ReqMem, a running job (left
    // to squeue), a cancelled one with "by <uid>".
    const SACCT: &str = "\
5001|COMPLETED|0:0|02:10:00|04:20:00|16|64G||1|2026-12-08T12:10:00|/home/u/proj/run|1|align
5001.batch|COMPLETED|0:0|02:10:00|04:19:00|16||6442450K|1|2026-12-08T12:10:00||1|batch
5001.extern|COMPLETED|0:0|02:10:00|00:00:01|16||1024K|1|2026-12-08T12:10:00||1|extern
5002|FAILED|1:0|00:05:00|00:04:00|1|4000Mc||1|2026-12-08T13:00:00|/home/u/proj|1|qc
5002.batch|FAILED|1:0|00:05:00|00:04:00|1||900M|1|2026-12-08T13:00:00||1|batch
5100_1|COMPLETED|0:0|00:10:00|00:09:00|1|2Gn||1|2026-12-08T14:00:00|/home/u/proj|1|sweep
5100_1.batch|COMPLETED|0:0|00:10:00|00:09:00|1||1G|1|2026-12-08T14:00:00||1|batch
5100_2|COMPLETED|0:0|00:12:00|00:11:00|1|2Gn||1|2026-12-08T14:02:00|/home/u/proj|1|sweep
5100_3|OUT_OF_MEMORY|0:125|00:01:00|00:00:50|1|2Gn||1|2026-12-08T14:03:00|/home/u/proj|1|sweep
5200|RUNNING|0:0|00:30:00|00:00:00|4|8G||1|Unknown|/home/u/proj|1|still
5300|CANCELLED by 1001|0:0|00:00:30|00:00:01|2|1G||1|2026-12-08T15:00:00|/home/u|1|stopped
";

    #[test]
    fn sacct_folds_steps_and_arrays() {
        let s = parse_sacct(SACCT);
        assert!(!s.accounting_off);
        assert!(s.errors.is_empty(), "{:?}", s.errors);
        let ids: Vec<&str> = s.jobs.iter().map(|j| j.id.as_str()).collect();
        assert_eq!(ids, ["5300", "5100", "5002", "5001"]);
        let align = &s.jobs[3];
        assert_eq!(
            finished_line(align),
            "Finished · ran 2 h 10 min · used 6.1 of 64 GB · 2 of 16 CPUs"
        );
        let qc = &s.jobs[2];
        assert_eq!(qc.req_mem, Some(4000 << 20));
        assert_eq!(
            finished_line(qc),
            "Failed (exit 1) · ran 5 min · used 0.9 of 3.9 GB · 0.8 of 1 CPUs"
        );
        let sweep = &s.jobs[1];
        assert_eq!(
            sweep.array.as_ref().unwrap(),
            &BTreeMap::from([
                ("COMPLETED".to_string(), 2),
                ("OUT_OF_MEMORY".to_string(), 1)
            ])
        );
        assert!(
            finished_line(sweep).starts_with("Array of 3: 2 finished, 1 ran out of memory"),
            "{}",
            finished_line(sweep)
        );
        assert_eq!(s.jobs[0].state, "CANCELLED");
        assert!(finished_line(&s.jobs[0]).starts_with("Cancelled · ran 30 s"));
    }

    #[test]
    fn many_tasks_say_their_peak_is_per_task() {
        let s = parse_sacct(
            "6001|COMPLETED|0:0|01:00:00|16:00:00|16|64G||1|2026-12-08T12:00:00|/w|1|mpi\n\
             6001.0|COMPLETED|0:0|01:00:00|16:00:00|16||2G|1|2026-12-08T12:00:00||16|orted\n\
             6001.batch|COMPLETED|0:0|01:00:00|00:00:01|16||100M|1|2026-12-08T12:00:00||1|batch\n",
        );
        let j = &s.jobs[0];
        assert_eq!((j.max_rss, j.rss_tasks), (Some(2 << 30), 16));
        assert_eq!(
            usage(j).unwrap(),
            "used 2 GB a task at most (16 tasks), asked 64 GB · 16 of 16 CPUs"
        );
    }

    #[test]
    fn a_long_answer_keeps_the_newest_jobs() {
        // sacct lists oldest first; 30 000 lines: the newest must stay, and
        // an array of many tasks folds before any cap.
        let mut text = String::new();
        for i in 0..29_000u32 {
            text.push_str(&format!(
                "{}|COMPLETED|0:0|00:01:00|00:01:00|1|1G||1|2026-12-08T{:02}:{:02}:00|/w|1|old\n",
                10_000 + i,
                (i / 60) % 24,
                i % 60
            ));
        }
        for t in 0..1000u32 {
            text.push_str(&format!(
                "90000_{t}|COMPLETED|0:0|00:01:00|00:01:00|1|1G||1|2026-12-09T10:00:00|/w|1|sweep\n"
            ));
        }
        let s = parse_sacct(&text);
        assert_eq!(s.jobs.len(), KEEP_MAX);
        assert_eq!(s.jobs[0].id, "90000");
        assert_eq!(s.jobs[0].array.as_ref().unwrap()["COMPLETED"], 1000);
        assert!(
            s.jobs.iter().all(|j| j.id.as_str() >= "20000"),
            "the oldest lines are the ones dropped"
        );
    }

    #[test]
    fn accounting_off_says_so() {
        let s = parse_sacct("sacct: error: Slurm accounting storage is disabled\n");
        assert!(s.accounting_off);
        assert!(s.jobs.is_empty());
        let s = parse_sacct("sacct: error: Problem talking to the database: Connection refused\n");
        assert!(!s.accounting_off);
        assert_eq!(s.errors.len(), 1);
    }

    #[test]
    fn problems_in_plain_words() {
        let (h, d) = plain_problem(
            "slurm_load_jobs error: Unable to contact slurm controller (connect failure)",
        );
        assert!(h.contains("did not answer") && d.is_none());
        let (h, d) = plain_problem("squeue: error: remote something");
        assert_eq!(h, "Slurm did not answer as expected.");
        assert_eq!(d.as_deref(), Some("squeue: error: remote something"));
    }

    #[test]
    fn how_jobs_end() {
        assert_eq!(how_ended("TIMEOUT", "0:0"), "Ran out of time");
        assert_eq!(how_ended("FAILED", "0:9"), "Failed (signal 9)");
        assert_eq!(how_ended("NODE_FAIL", "0:0"), "A node failed");
        assert_eq!(how_ended("WEIRD", ""), "Slurm says WEIRD");
    }

    #[test]
    fn req_mem_formats() {
        assert_eq!(req_mem("64G", 16, 1), Some(64 << 30));
        assert_eq!(req_mem("4000Mc", 4, 1), Some(16_000 << 20));
        assert_eq!(req_mem("2Gn", 8, 2), Some(4 << 30));
        assert_eq!(req_mem("", 1, 1), None);
        assert_eq!(req_mem("512", 1, 1), Some(512 << 20));
    }

    #[test]
    fn scontrol_log_paths() {
        let text = "JobId=4101 JobName=align\n   UserId=u(1001) GroupId=g(1001) MCS_label=N/A\n   JobState=RUNNING Reason=None Dependency=(null)\n   ArrayJobId=4100 ArrayTaskId=7\n   WorkDir=/home/u/my proj\n   StdErr=/home/u/my proj/slurm-%A_%a.out\n   StdIn=/dev/null\n   StdOut=/home/u/my proj/slurm-%A_%a.out\n";
        let f = scontrol_fields(text);
        assert_eq!(f["JobState"], "RUNNING");
        assert_eq!(f["WorkDir"], "/home/u/my proj");
        assert_eq!(
            stdout_path(&f).as_deref(),
            Some("/home/u/my proj/slurm-4100_7.out")
        );
        let f = scontrol_fields("JobId=9 JobName=x\n   StdOut=/w/%x-%j.%u.log\n   UserId=u(1)\n");
        assert_eq!(stdout_path(&f).as_deref(), Some("/w/x-9.u.log"));
        assert_eq!(stdout_path(&scontrol_fields("JobId=9\n")), None);
    }

    #[test]
    fn cluster_names_and_ids() {
        assert_eq!(
            cluster_name("Configuration data as of x\nAccountingStorageType = accounting_storage/slurmdbd\nClusterName             = alpha\n").as_deref(),
            Some("alpha")
        );
        assert_eq!(cluster_name("ClusterName = (null)\n"), None);
        assert!(valid_job_id("123"));
        assert!(valid_job_id("123_4"));
        assert!(!valid_job_id("123_"));
        assert!(!valid_job_id("12;rm"));
        assert!(!valid_job_id("-1"));
        assert!(!valid_job_id("1_2_3"));
        assert!(inside("/w/p/run", "/w/p"));
        assert!(inside("/w/p", "/w/p/"));
        assert!(!inside("/w/proj2", "/w/p"));
    }
}
