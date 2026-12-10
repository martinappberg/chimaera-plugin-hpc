//! A job's log: where Slurm says it is (its `%` patterns filled in), else
//! where Slurm puts it by default, and the end of it, read with a bounded
//! `tail`. Pure: the glue runs the scripts and keeps the answers.
//!
//! Every string Slurm reports (a path, a job's name) is treated as hostile:
//! a path reaches a script only as one single-quoted word, and only when
//! it is absolute and holds no newline or NUL.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::model::Found;
use crate::ssh::{sections, PATH_PRELUDE};
use crate::util::sq;

/// Lines read from the end of a log.
pub const TAIL_LINES: usize = 100;
/// Bytes kept of those lines (the first line may then be cut: it is dropped).
pub const TAIL_BYTES: usize = 16 << 10;
/// A line longer than this is cut (with "…").
pub const LINE_CHARS: usize = 2000;
/// What an agent's `slurm_jobs {job}` gets of each log.
pub const AGENT_LINES: usize = 40;
pub const AGENT_BYTES: usize = 6 << 10;
/// Logs read kept per HPC (the open one and an agent's last).
pub const TAILS_KEPT: usize = 4;
/// Longest path taken from Slurm.
const PATH_MAX: usize = 4096;

/// What one read of a log file found.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum What {
    /// Lines (maybe the last of many).
    Text,
    #[default]
    Empty,
    Missing,
    Denied,
    NotFile,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
pub struct TailFile {
    /// The file read (for an array guessed by its pattern, the newest match).
    pub path: String,
    #[serde(default)]
    pub what: What,
    /// The last lines, cleaned for showing (no terminal escapes).
    #[serde(default)]
    pub text: String,
    /// The file's size in bytes.
    #[serde(default)]
    pub size: u64,
    /// Whether earlier lines exist that are not in `text`.
    #[serde(default)]
    pub cut: bool,
}

/// One read of a job's log: stdout, then stderr when that is another file.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
pub struct Tail {
    #[serde(default)]
    pub at: u64,
    #[serde(default)]
    pub files: Vec<TailFile>,
    /// Why it could not be read at all (the connection closed, ssh failed).
    #[serde(default)]
    pub problem: Option<String>,
}

/// The logs read of one HPC (`output:logs/<id>.json`), by job id.
pub type Tails = BTreeMap<String, Tail>;

/// Keep `tail` for `job`, and only the [`TAILS_KEPT`] newest.
pub fn keep(tails: &mut Tails, job: &str, tail: Tail) {
    tails.insert(job.to_string(), tail);
    while tails.len() > TAILS_KEPT {
        let oldest = tails
            .iter()
            .min_by_key(|(_, t)| t.at)
            .map(|(k, _)| k.clone());
        match oldest {
            Some(k) => tails.remove(&k),
            None => break,
        };
    }
}

// ------------------------------------------------------------ the scripts

/// Defines `t FILE`: the end of FILE after a `file` marker and a `path`
/// marker with its name: [`TAIL_LINES`] lines, at most [`TAIL_BYTES`], a
/// line cut at [`LINE_CHARS`] — `tail` reads from the end, so never more of
/// the file than that — or which of missing, denied, not a file it is.
fn tail_fn() -> String {
    format!(
        "t() {{ echo \"$M file\"; echo \"$M path\"; printf '%s\\n' \"$1\"; \
         if [ -d \"$1\" ]; then echo \"$M notfile\"; \
         elif [ ! -e \"$1\" ]; then echo \"$M missing\"; \
         elif [ ! -r \"$1\" ]; then echo \"$M denied\"; \
         else s=$(wc -c < \"$1\" | tr -d ' '); n=$(tail -n {TAIL_LINES} \"$1\" | wc -c | tr -d ' '); \
         echo \"$M text $s:$n\"; tail -n {TAIL_LINES} \"$1\" | tail -c {TAIL_BYTES} | \
         awk '{{ if (length($0) > {LINE_CHARS}) print substr($0, 1, {LINE_CHARS}) \"…\"; else print }}'; echo; fi; }}; "
    )
}

/// The awk that fills in a job's log names as `sbatch --output` documents
/// them (`%j` `%J` the job, `%A` the array's job, `%a` the task, `%x` the
/// name, `%u` the user, `%N` the first node, `%n` `%t` 0, `%s` batch, `%%`;
/// a width as in `%4a` pads with zeros; a relative name is in the job's
/// folder) and prints `out=`, `err=` (another file), `task=`, `guess=1`
/// (Slurm's default name: nothing was reported). Shared by both readers.
const AWK_NAMES: &str = r#"function pad(v, w) { while (length(v) < w + 0) v = "0" v; return v }
function real(v) { return v != "" && v != "(null)" && v != "/dev/null" }
function first(l,   b, h, r) { if (l == "" || l == "(null)" || l == "None assigned") return "";
  b = index(l, "["); if (b) { h = substr(l, 1, b - 1); r = substr(l, b + 1); if (match(r, /^[0-9]+/)) return h substr(r, 1, RLENGTH); return h }
  b = index(l, ","); return b ? substr(l, 1, b - 1) : l }
function expand(p,   out, i, n, c, w, v) { out = ""; i = 1; n = length(p);
  while (i <= n) { c = substr(p, i, 1); i++; if (c != "%") { out = out c; continue }
    w = ""; while (i <= n && substr(p, i, 1) ~ /[0-9]/) { w = w substr(p, i, 1); i++ }
    c = substr(p, i, 1); i++;
    if (c == "j" || c == "J") v = pad(JOB, w); else if (c == "A") v = pad(ARR, w);
    else if (c == "a") v = pad(TASK == "" ? "4294967294" : TASK, w); else if (c == "x") v = NAME;
    else if (c == "u") v = USR; else if (c == "N") v = NODE; else if (c == "n" || c == "t") v = pad("0", w);
    else if (c == "s") v = "batch"; else if (c == "%") v = "%"; else if (c == "") v = "%"; else v = "%" w c;
    out = out v }
  if (substr(out, 1, 1) != "/" && substr(DIR, 1, 1) == "/") { d = DIR; sub(/\/+$/, "", d); out = d "/" out }
  return out }
function emit(   o, e, g) { if (ARR == "") ARR = JOB; g = 0;
  if (!real(OUT)) { if (substr(DIR, 1, 1) != "/") return; OUT = (TASK != "") ? "slurm-%A_%a.out" : "slurm-%j.out"; g = 1 }
  o = expand(OUT); e = real(ERR) ? expand(ERR) : ""; if (e == o) e = "";
  if (substr(o, 1, 1) != "/") return;
  print "out=" o; if (substr(e, 1, 1) == "/") print "err=" e; if (TASK != "") print "task=" ARR "_" TASK; if (g) print "guess=1" }"#;

/// `scontrol show job` (one record a job, blank lines between; an array's
/// id lists each task): the first running one, else a single task, else
/// the first. `StdOut=`, `StdErr=`, `WorkDir=` take their whole line.
const AWK_SCONTROL: &str = r#"{ split("", f);
  for (i = 1; i <= NF; i++) { line = $i; sub(/^[ \t]+/, "", line);
    if (line ~ /^(StdOut|StdErr|WorkDir)=/) { e = index(line, "="); f[substr(line, 1, e - 1)] = substr(line, e + 1); continue }
    m = split(line, toks, " "); for (j = 1; j <= m; j++) { e = index(toks[j], "="); if (e > 1) { k = substr(toks[j], 1, e - 1); if (!(k in f)) f[k] = substr(toks[j], e + 1) } } }
  if (!("JobId" in f)) next;
  score = (f["JobState"] == "RUNNING") ? 3 : ((f["ArrayTaskId"] ~ /^[0-9]+$/) ? 2 : 1);
  if (score > best) { best = score; JOB = f["JobId"]; ARR = f["ArrayJobId"]; TASK = (f["ArrayTaskId"] ~ /^[0-9]+$/) ? f["ArrayTaskId"] : "";
    NAME = f["JobName"]; u = f["UserId"]; sub(/\(.*/, "", u); USR = (u != "") ? u : U;
    NODE = real(f["BatchHost"]) ? f["BatchHost"] : first(f["NodeList"]); DIR = f["WorkDir"]; OUT = f["StdOut"]; ERR = f["StdErr"] } }
END { if (best) emit() }"#;

/// `sacct -n -P -X -o JobID,JobIDRaw,State,JobName,WorkDir,NodeList[,StdOut,StdErr]`
/// (Slurm before 24.05 has no `StdOut` there: then six fields, and the
/// default name): the first running task, else the newest listed; a
/// waiting range (`90_[3-9]`) is skipped.
const AWK_SACCT: &str = r#"$1 ~ /\[/ { next }
NF >= 6 && !run { n++; JOB = $2; ARR = ""; TASK = ""; if (index($1, "_")) { ARR = substr($1, 1, index($1, "_") - 1); TASK = substr($1, index($1, "_") + 1) }
  NAME = $4; USR = U; DIR = $5; NODE = first($6); OUT = (NF >= 7) ? $7 : ""; ERR = (NF >= 8) ? $8 : ""; if ($3 ~ /^RUNNING/) run = 1 }
END { if (n) emit() }"#;

/// A path safe to hand a script: absolute, one line, not absurdly long.
pub fn safe_path(p: &str) -> bool {
    p.starts_with('/') && p.len() <= PATH_MAX && !p.contains(['\n', '\r', '\0'])
}

/// Find a job's log and read its end, in one call: Slurm's live view
/// (`scontrol show job`), else its accounting; where Slurm no longer knows
/// the job, its default name in `dir` (the folder it ran in, as this
/// plugin last read it; for a whole array, the newest task's file). Prints
/// a `found` part (`out=`, `err=`, `task=`, `guess=1`), then each file's
/// end. `job` must pass [`crate::slurm::valid_job_id`]; Slurm's answers
/// stay data in awk and quoted variables in the shell. On stdin to `sh -s`.
pub fn log_script(
    marker: &str,
    job: &str,
    dir: &str,
    array: bool,
    known: Option<&Where>,
) -> String {
    debug_assert!(crate::slurm::valid_job_id(job));
    let dir = if safe_path(dir) { sq(dir) } else { "''".into() };
    let known = sq(&known.map(Where::found_lines).unwrap_or_default());
    let scontrol = sq(&format!("{AWK_NAMES}\n{AWK_SCONTROL}"));
    let sacct = sq(&format!("{AWK_NAMES}\n{AWK_SACCT}"));
    format!(
        "{PATH_PRELUDE} M=\"{marker}\"; J=\"{job}\"; D={dir}; A=\"{a}\"; {t}\
         K={known}; echo \"$M begin\"; U=\"${{USER:-$(id -un)}}\"; \
         F=$(scontrol show job \"$J\" </dev/null 2>/dev/null | head -n 4000 | awk -v RS= -F '\\n' -v U=\"$U\" {scontrol}); \
         [ -n \"$F\" ] || F=$K; \
         [ -n \"$F\" ] || F=$(sacct -n -P -X -j \"$J\" -o JobID,JobIDRaw,State,JobName,WorkDir,NodeList,StdOut,StdErr </dev/null 2>/dev/null | tail -n 2000 | awk -F '|' -v U=\"$U\" {sacct}); \
         [ -n \"$F\" ] || F=$(sacct -n -P -X -j \"$J\" -o JobID,JobIDRaw,State,JobName,WorkDir,NodeList </dev/null 2>/dev/null | tail -n 2000 | awk -F '|' -v U=\"$U\" {sacct}); \
         if [ -z \"$F\" ] && [ -n \"$D\" ]; then \
           if [ \"$A\" = 1 ]; then o=$(ls -t \"$D\"/slurm-\"$J\"_*.out 2>/dev/null | head -n 1); [ -n \"$o\" ] || o=\"$D/slurm-${{J}}_*.out\"; \
           else o=\"$D/slurm-$J.out\"; fi; F=$(printf 'out=%s\\nguess=1' \"$o\"); fi; \
         echo \"$M found\"; printf '%s\\n' \"$F\"; \
         o=$(printf '%s\\n' \"$F\" | sed -n 's/^out=//p' | head -n 1); e=$(printf '%s\\n' \"$F\" | sed -n 's/^err=//p' | head -n 1); \
         [ -n \"$o\" ] && t \"$o\"; [ -n \"$e\" ] && t \"$e\"; echo \"$M end\"\n",
        a = u8::from(array),
        t = tail_fn(),
    )
}

/// Read the end of logs already found (Refresh). Each path is one quoted
/// word, and only one that passes [`safe_path`].
pub fn tail_script(marker: &str, files: &[&str]) -> Result<String, String> {
    let mut s = format!("M=\"{marker}\"; {}echo \"$M begin\"; ", tail_fn());
    for p in files {
        if !safe_path(p) {
            return Err("Slurm reported a log path this plugin will not read".into());
        }
        s.push_str(&format!("t {}; ", sq(p)));
    }
    s.push_str("echo \"$M end\"\n");
    Ok(s)
}

// ------------------------------------------------ remembered from squeue

/// What the batched read asks squeue for, beside the queue: where each job
/// logs, while Slurm still knows it (a job with its own `--output` can't
/// be found once `scontrol` forgets it where `sacct` has no `StdOut`).
/// Each field ends in `|`; the name, last, may hold one. A squeue without
/// these fields answers an error, and nothing is remembered.
pub const SQUEUE_LOGS: &str = "JobArrayID:|,ArrayJobID:|,ArrayTaskID:|,JobID:|,UserName:|,BatchHost:|,WorkDir:|,StdOut:|,StdErr:|,Name:|";
/// Jobs whose log place is kept per HPC.
pub const WHERE_MAX: usize = 2000;

/// Where a job logs, as squeue said while it was queued or ran.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
pub struct Where {
    pub out: String,
    #[serde(default)]
    pub err: String,
    /// For an array's task, `4800_2`.
    #[serde(default)]
    pub task: String,
    /// When squeue last said so.
    #[serde(default)]
    pub at: u64,
}

impl Where {
    /// As the log script's `found` part.
    fn found_lines(&self) -> String {
        let mut s = format!("out={}", self.out);
        if !self.err.is_empty() {
            s.push_str(&format!("\nerr={}", self.err));
        }
        if !self.task.is_empty() {
            s.push_str(&format!("\ntask={}", self.task));
        }
        s
    }
}

/// What fills a job's `%` patterns.
#[derive(Default, Debug)]
struct Names<'a> {
    job: &'a str,
    array: &'a str,
    task: &'a str,
    name: &'a str,
    user: &'a str,
    node: &'a str,
}

/// A Slurm filename pattern filled in as the awk in [`AWK_NAMES`] does.
fn expand(pattern: &str, n: &Names, dir: &str) -> String {
    let mut out = String::new();
    let mut chars = pattern.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '%' {
            out.push(c);
            continue;
        }
        let mut width = String::new();
        while let Some(d) = chars.peek().copied().filter(char::is_ascii_digit) {
            width.push(d);
            chars.next();
        }
        let pad = |v: &str| {
            let w: usize = width.parse().unwrap_or(0).min(10);
            format!("{v:0>w$}")
        };
        match chars.next() {
            Some('j') | Some('J') => out.push_str(&pad(n.job)),
            Some('A') => out.push_str(&pad(if n.array.is_empty() { n.job } else { n.array })),
            Some('a') => out.push_str(&pad(if n.task.is_empty() {
                "4294967294"
            } else {
                n.task
            })),
            Some('x') => out.push_str(n.name),
            Some('u') => out.push_str(n.user),
            Some('N') => out.push_str(n.node),
            Some('n') | Some('t') => out.push_str(&pad("0")),
            Some('s') => out.push_str("batch"),
            Some('%') => out.push('%'),
            Some(other) => {
                out.push('%');
                out.push_str(&width);
                out.push(other);
            }
            None => out.push('%'),
        }
    }
    if !out.starts_with('/') && dir.starts_with('/') {
        out = format!("{}/{out}", dir.trim_end_matches('/'));
    }
    out
}

/// A file Slurm reported: blank, `(null)`, `/dev/null` and `N/A` are none.
fn reported(v: &str) -> Option<&str> {
    let v = v.trim();
    (!v.is_empty() && v != "(null)" && v != "/dev/null" && v != "N/A").then_some(v)
}

/// squeue's [`SQUEUE_LOGS`] answer: each job's log places, filled in. A
/// line that does not parse, a waiting array range and a path that is not
/// safe to read are left out.
pub fn parse_squeue_logs(text: &str, now: u64) -> Vec<(String, Where)> {
    let mut out = Vec::new();
    for line in text.lines() {
        let line = line.strip_suffix('|').unwrap_or(line);
        let f: Vec<&str> = line.splitn(10, '|').collect();
        if f.len() != 10 || !crate::slurm::valid_job_id(f[0].trim()) {
            continue;
        }
        let task = f[2].trim();
        let task = if !task.is_empty() && task.bytes().all(|b| b.is_ascii_digit()) {
            task
        } else {
            ""
        };
        let node = f[5].trim();
        let n = Names {
            job: f[3].trim(),
            array: if task.is_empty() { "" } else { f[1].trim() },
            task,
            name: f[9],
            user: f[4].trim(),
            node: if node.eq_ignore_ascii_case("n/a") {
                ""
            } else {
                node
            },
        };
        let dir = f[6].trim();
        let Some(o) = reported(f[7]) else { continue };
        let out_path = expand(o, &n, dir);
        if !safe_path(&out_path) {
            continue;
        }
        let err = reported(f[8])
            .map(|e| expand(e, &n, dir))
            .filter(|e| e != &out_path && safe_path(e))
            .unwrap_or_default();
        out.push((
            f[0].trim().to_string(),
            Where {
                out: out_path,
                err,
                task: if task.is_empty() {
                    String::new()
                } else {
                    format!("{}_{task}", n.array)
                },
                at: now,
            },
        ));
    }
    out
}

/// The remembered place of `job`'s log: its own, else (a whole array) the
/// task squeue said last.
pub fn remembered<'a>(wheres: &'a BTreeMap<String, Where>, job: &str) -> Option<&'a Where> {
    wheres.get(job).or_else(|| {
        let prefix = format!("{job}_");
        wheres
            .iter()
            .filter(|(k, _)| !job.contains('_') && k.starts_with(&prefix))
            .max_by_key(|(k, w)| (w.at, k[prefix.len()..].parse::<u64>().unwrap_or(0)))
            .map(|(_, w)| w)
    })
}

/// Keep the places of jobs still listed (`listed`: the queue's and the
/// finished window's ids; an array's tasks go by its id), the newest
/// [`WHERE_MAX`].
pub fn bound_wheres(wheres: &mut BTreeMap<String, Where>, listed: &[&str]) {
    let base = |id: &str| id.split('_').next().unwrap_or("").to_string();
    let keep: std::collections::BTreeSet<String> = listed.iter().map(|i| base(i)).collect();
    wheres.retain(|k, _| keep.contains(&base(k)));
    while wheres.len() > WHERE_MAX {
        let oldest = wheres
            .iter()
            .min_by_key(|(_, w)| w.at)
            .map(|(k, _)| k.clone());
        match oldest {
            Some(k) => wheres.remove(&k),
            None => break,
        };
    }
}

/// The task an array's newest log belongs to, from its default name
/// (`…/slurm-90_3.out` of job `90` → `90_3`); empty otherwise.
pub fn task_of(path: &str, job: &str) -> String {
    let base = path.rsplit('/').next().unwrap_or("");
    base.strip_prefix(&format!("slurm-{job}_"))
        .and_then(|r| r.strip_suffix(".out"))
        .filter(|t| !t.is_empty() && t.bytes().all(|b| b.is_ascii_digit()))
        .map(|t| format!("{job}_{t}"))
        .unwrap_or_default()
}

/// Where the log script found the log (None: it did not say).
pub fn parse_found(stdout: &str, marker: &str) -> Option<Found> {
    let (parts, _) = sections(stdout, marker);
    let body = &parts.iter().find(|s| s.name == "found")?.body;
    let mut f = Found::default();
    for line in body.lines() {
        if let Some(v) = line.strip_prefix("out=") {
            f.path = v.to_string();
        } else if let Some(v) = line.strip_prefix("err=") {
            f.err = v.to_string();
        } else if let Some(v) = line.strip_prefix("task=") {
            f.task = v.to_string();
        } else if line == "guess=1" {
            f.guess = true;
        }
    }
    (safe_path(&f.path)).then_some(f)
}

/// A log line as it shows: a progress bar's last state (after its last
/// carriage return), no terminal escapes or other control characters.
fn clean(line: &str) -> String {
    let line = line.trim_end_matches('\r');
    let line = match line.rsplit_once('\r') {
        Some((_, last)) if !last.trim().is_empty() => last,
        Some((before, _)) => before.rsplit('\r').next().unwrap_or(before),
        None => line,
    };
    let mut out = String::new();
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\u{1b}' {
            // CSI `ESC [ … final`, or a two-character escape.
            if chars.peek() == Some(&'[') {
                chars.next();
                for d in chars.by_ref() {
                    if ('@'..='~').contains(&d) {
                        break;
                    }
                }
            } else {
                chars.next();
            }
        } else if c == '\t' || !c.is_control() {
            out.push(c);
        }
    }
    out
}

/// The tail script's answer, one entry per file asked (None: it did not
/// reach its end).
pub fn parse_tail(stdout: &str, marker: &str) -> Option<Vec<TailFile>> {
    let (parts, ended) = sections(stdout, marker);
    if !ended {
        return None;
    }
    let mut out: Vec<TailFile> = Vec::new();
    for s in parts {
        match s.name.as_str() {
            "file" => out.push(TailFile::default()),
            "path" => {
                if let (Some(f), Some(p)) = (out.last_mut(), s.body.lines().next()) {
                    if !p.is_empty() {
                        f.path = p.to_string();
                    }
                }
            }
            "missing" | "denied" | "notfile" => {
                if let Some(f) = out.last_mut() {
                    f.what = match s.name.as_str() {
                        "missing" => What::Missing,
                        "denied" => What::Denied,
                        _ => What::NotFile,
                    };
                }
            }
            "text" => {
                let Some(f) = out.last_mut() else { continue };
                let (size, read) = s.arg.split_once(':').unwrap_or(("0", "0"));
                f.size = size.parse().unwrap_or(0);
                let read: u64 = read.parse().unwrap_or(0);
                // The script adds one newline after the lines.
                let body = s.body.strip_suffix('\n').unwrap_or(&s.body);
                let mut lines: Vec<String> = body.split('\n').map(clean).collect();
                if lines.last().is_some_and(String::is_empty) {
                    lines.pop();
                }
                // Past TAIL_BYTES the first line is a piece of one.
                if read > TAIL_BYTES as u64 && !lines.is_empty() {
                    lines.remove(0);
                }
                f.cut = f.size > read || read > TAIL_BYTES as u64;
                f.text = lines.join("\n");
                f.what = if f.size == 0 { What::Empty } else { What::Text };
            }
            _ => {}
        }
    }
    Some(out)
}

/// What an agent gets of a log: each file's last [`AGENT_LINES`] lines,
/// at most [`AGENT_BYTES`] in all, or what was wrong.
pub fn agent_excerpt(tail: &Tail) -> String {
    if let Some(p) = &tail.problem {
        return format!("The log could not be read: {p}\n");
    }
    let share = AGENT_BYTES / tail.files.len().max(1);
    let mut out = String::new();
    for (i, f) in tail.files.iter().enumerate() {
        let which = match (tail.files.len(), i) {
            (1, _) => "Log",
            (_, 0) => "Output",
            _ => "Errors",
        };
        match f.what {
            What::Text => {
                let lines: Vec<&str> = f.text.lines().collect();
                let from = lines.len().saturating_sub(AGENT_LINES);
                let mut kept = lines[from..].join("\n");
                if kept.len() > share {
                    let cut = kept.len() - share;
                    let start = (cut..kept.len())
                        .find(|&i| kept.is_char_boundary(i))
                        .unwrap_or(kept.len());
                    kept = kept[start..].to_string();
                }
                let earlier = if from > 0 || f.cut {
                    format!(", the last {} lines", lines.len() - from)
                } else {
                    String::new()
                };
                out.push_str(&format!(
                    "{which} ({}, {}{earlier}):\n{kept}\n",
                    f.path,
                    size_words(f.size)
                ));
            }
            What::Empty => out.push_str(&format!("{which} ({}): empty so far\n", f.path)),
            _ => out.push_str(&format!("{which}: {}\n", state_words(f))),
        }
    }
    out
}

/// A size in plain words: `812 bytes`, `16 KB`, `5.0 MB`.
pub fn size_words(n: u64) -> String {
    match n {
        0..1000 => format!("{n} bytes"),
        1000..1_000_000 => format!("{} KB", n / 1000),
        _ => format!("{:.1} MB", n as f64 / 1e6),
    }
}

/// A file that could not be shown, in plain words.
pub fn state_words(f: &TailFile) -> String {
    match f.what {
        What::Missing => format!("No log at {}: the job may have written elsewhere", f.path),
        What::Denied => format!("This account can't read {}", f.path),
        What::NotFile => format!("{} is a folder, not a log", f.path),
        What::Empty => "The log is empty so far".to_string(),
        What::Text => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    const M: &str = "@@m@@";

    thread_local! {
        /// Where a name that ran as a command would leave its mark.
        static PWNED: std::cell::RefCell<String> = const { std::cell::RefCell::new(String::new()) };
    }

    /// A scratch folder for one test, removed when it ends.
    struct Scratch(std::path::PathBuf);
    impl Scratch {
        fn new(name: &str) -> Scratch {
            let d = std::env::temp_dir().join(format!("hpc-logs-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&d);
            std::fs::create_dir_all(&d).unwrap();
            Scratch(d)
        }
        fn path(&self, p: &str) -> String {
            format!("{}/{p}", self.0.display())
        }
    }
    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// Run `script` in `sh`, with `scontrol` and `sacct` answering as
    /// given (shell functions; a fake Slurm, nothing else is touched).
    fn run(script: &str, scontrol: &str, sacct: &str) -> String {
        let fakes = format!(
            "scontrol() {{ cat <<'SCONTROL_END'\n{scontrol}SCONTROL_END\n}}\n\
             sacct() {{ case \"$*\" in *StdOut*) [ -n \"$SACCT_OUT\" ] && printf '%s' \"$SACCT_OUT\" || return 1;; *) cat <<'SACCT_END'\n{sacct}SACCT_END\n;; esac; }}\n"
        );
        let out = Command::new("sh")
            .arg("-c")
            .arg(format!("{fakes}{script}"))
            .env("USER", "u")
            .env("SACCT_OUT", "")
            .env("PWNED", PWNED.with(|p| p.borrow().clone()))
            .output()
            .unwrap();
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    fn show(job: &str, task: &str, state: &str, dir: &str, out: &str, err: &str) -> String {
        format!(
            "JobId={job} ArrayJobId=4800 ArrayTaskId={task} JobName=align\n   UserId=u(1000) GroupId=g(1)\n   JobState={state} Reason=None\n   NodeList=node-[3-4] BatchHost=node-3\n   WorkDir={dir}\n   StdErr={err}\n   StdIn=/dev/null\n   StdOut={out}\n\n"
        )
    }

    #[test]
    fn scontrol_names_the_running_task_and_reads_its_end() {
        let d = Scratch::new("scontrol");
        let dir = d.path("my proj");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(format!("{dir}/align-4800_2.out"), "step 1\nstep 2\n").unwrap();
        let text = show(
            "4801",
            "1",
            "COMPLETED",
            &dir,
            &format!("{dir}/%x-%A_%a.out"),
            &format!("{dir}/%x-%A_%a.err"),
        ) + &show(
            "4802",
            "2",
            "RUNNING",
            &dir,
            &format!("{dir}/%x-%A_%a.out"),
            &format!("{dir}/%x-%A_%a.out"),
        ) + &show(
            "4800",
            "3-9%2",
            "PENDING",
            &dir,
            &format!("{dir}/%x-%A_%a.out"),
            "",
        );
        let out = run(&log_script(M, "4800", "", true, None), &text, "");
        let f = parse_found(&out, M).unwrap();
        assert_eq!(f.path, format!("{dir}/align-4800_2.out"));
        assert_eq!(
            (f.err.as_str(), f.task.as_str(), f.guess),
            ("", "4800_2", false)
        );
        let t = parse_tail(&out, M).unwrap();
        assert_eq!(t.len(), 1, "stderr into the same file is one log");
        assert_eq!(
            (t[0].what.clone(), t[0].text.as_str()),
            (What::Text, "step 1\nstep 2")
        );
        // Only the finished task: its own stderr file, read too.
        let first = show(
            "4801",
            "1",
            "COMPLETED",
            &dir,
            &format!("{dir}/%x-%A_%a.out"),
            &format!("{dir}/%x-%4a.err"),
        );
        let out = run(&log_script(M, "4801", "", false, None), &first, "");
        let f = parse_found(&out, M).unwrap();
        assert_eq!(f.err, format!("{dir}/align-0001.err"));
        let t = parse_tail(&out, M).unwrap();
        assert_eq!(t[1].what, What::Missing);
        assert_eq!(
            state_words(&t[1]),
            format!("No log at {dir}/align-0001.err: the job may have written elsewhere")
        );
    }

    #[test]
    fn squeue_remembers_where_jobs_log_and_stays_bounded() {
        let text = "77|N/A|N/A|77|u|node-3|/w/p|/w/p/out/%u/%x-%j.out|/w/p/out/%u/%x-%j.err|fit|\n\
                    4800_2|4800|2|4802|u|node-4|/w/a|logs/%x-%A_%4a.out|logs/%x-%A_%4a.out|al|ign|\n\
                    4800_[3-9]|4800|3-9|4800|u|n/a|/w/a|logs/%x.out|(null)|align|\n\
                    78|N/A|N/A|78|u|node-1|/w/p|/w/p/slurm-%j.out|/w/p/slurm-%j.out|plain|\n\
                    79|N/A|N/A|79|u|node-1|/w/p|rel\x00bad|(null)|x|\n\
                    squeue: error: Invalid job format specification: StdOut\n";
        let w = parse_squeue_logs(text, 5);
        let ids: Vec<&str> = w.iter().map(|(k, _)| k.as_str()).collect();
        assert_eq!(ids, ["77", "4800_2", "78"]);
        assert_eq!(w[0].1.out, "/w/p/out/u/fit-77.out");
        assert_eq!(w[0].1.err, "/w/p/out/u/fit-77.err");
        assert_eq!(
            w[1].1.out, "/w/a/logs/al|ign-4800_0002.out",
            "a name may hold the bar"
        );
        assert_eq!((w[1].1.err.as_str(), w[1].1.task.as_str()), ("", "4800_2"));
        let mut wheres: BTreeMap<String, Where> = w.into_iter().collect();
        assert_eq!(remembered(&wheres, "4800").unwrap().task, "4800_2");
        assert_eq!(
            remembered(&wheres, "77").unwrap().out,
            "/w/p/out/u/fit-77.out"
        );
        assert!(remembered(&wheres, "7").is_none());
        bound_wheres(&mut wheres, &["4800", "78"]);
        assert_eq!(wheres.keys().cloned().collect::<Vec<_>>(), ["4800_2", "78"]);
        for i in 0..(WHERE_MAX as u64 + 5) {
            wheres.insert(
                i.to_string(),
                Where {
                    at: i,
                    ..Where::default()
                },
            );
        }
        let ids: Vec<String> = wheres.keys().cloned().collect();
        let listed: Vec<&str> = ids.iter().map(String::as_str).collect();
        bound_wheres(&mut wheres, &listed);
        assert_eq!(wheres.len(), WHERE_MAX);
        assert!(!wheres.contains_key("0"), "the oldest went first");
    }

    #[test]
    fn a_remembered_place_comes_before_accounting() {
        let d = Scratch::new("known");
        let log = d.path("own name.out");
        std::fs::write(&log, "done\n").unwrap();
        let w = Where {
            out: log.clone(),
            ..Where::default()
        };
        let gone = "slurm_load_jobs error: Invalid job id specified\n";
        let rows = "77|77|COMPLETED|fit|/w/p|n1\n";
        let out = run(&log_script(M, "77", "/w/p", false, Some(&w)), gone, rows);
        let f = parse_found(&out, M).unwrap();
        assert_eq!((f.path.as_str(), f.guess), (log.as_str(), false));
        assert_eq!(parse_tail(&out, M).unwrap()[0].text, "done");
        // A place that reads as a command stays a word.
        let evil = Where {
            out: format!("{}/$(touch $PWNED)'x'.out", d.0.display()),
            ..Where::default()
        };
        let canary = d.path("pwned");
        PWNED.with(|p| *p.borrow_mut() = canary.clone());
        let out = run(&log_script(M, "77", "", false, Some(&evil)), gone, "");
        assert!(!std::path::Path::new(&canary).exists());
        assert_eq!(parse_found(&out, M).unwrap().path, evil.out);
    }

    #[test]
    fn patterns_fill_in_as_sbatch_documents() {
        let text = "JobId=77 JobName=fit\n   UserId=u(1) JobState=COMPLETED\n   NodeList=gpu-[07-08],cpu-1\n   WorkDir=/w/p\n   StdOut=logs/%x.%j.%J.%u.%N.%n.%s.%%.%q.%5j\n   StdErr=(null)\n\n";
        let f = parse_found(&run(&log_script(M, "77", "", false, None), text, ""), M).unwrap();
        assert_eq!(f.path, "/w/p/logs/fit.77.77.u.gpu-07.0.batch.%.%q.00077");
        assert_eq!(f.err, "");
        assert_eq!(f.task, "");
    }

    #[test]
    fn sacct_and_the_default_name_where_scontrol_forgot() {
        let gone = "slurm_load_jobs error: Invalid job id specified\n";
        // A Slurm whose sacct has no StdOut: its default name, a guess.
        let rows = "90_1|91|COMPLETED|s|/w/p|n1\n90_2|92|FAILED|s|/w/p|n2\n90_[3-9]|90|PENDING|s|/w/p|None assigned\n";
        let f = parse_found(&run(&log_script(M, "90", "", true, None), gone, rows), M).unwrap();
        assert_eq!(
            (f.path.as_str(), f.task.as_str(), f.guess),
            ("/w/p/slurm-90_2.out", "90_2", true)
        );
        // Neither knows it: the folder this plugin last saw.
        let d = Scratch::new("default");
        let dir = d.path("w");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(format!("{dir}/slurm-55_1.out"), "a\n").unwrap();
        std::fs::write(format!("{dir}/slurm-55_2.out"), "b\n").unwrap();
        let out = run(&log_script(M, "55", &dir, true, None), gone, "");
        let f = parse_found(&out, M).unwrap();
        assert!(
            f.path.starts_with(&format!("{dir}/slurm-55_")) && f.guess,
            "{f:?}"
        );
        let out = run(&log_script(M, "56", &dir, false, None), gone, "");
        assert_eq!(
            parse_found(&out, M).unwrap().path,
            format!("{dir}/slurm-56.out")
        );
        assert_eq!(parse_tail(&out, M).unwrap()[0].what, What::Missing);
        // Nothing known at all: no path.
        assert!(parse_found(&run(&log_script(M, "57", "", false, None), gone, ""), M).is_none());
    }

    #[test]
    fn hostile_names_stay_data() {
        let d = Scratch::new("hostile");
        let canary = d.path("pwned");
        PWNED.with(|p| *p.borrow_mut() = canary.clone());
        let evil_dir = d.path("a b");
        std::fs::create_dir_all(&evil_dir).unwrap();
        let evil = format!("{evil_dir}/$(touch $PWNED)`touch $PWNED`'; touch $PWNED; '.out");
        std::fs::write(&evil, "safe\n").unwrap();
        let text = format!("JobId=9 JobName=$(touch $PWNED)\n   JobState=RUNNING\n   WorkDir={evil_dir}\n   StdOut={evil}\n   StdErr={evil_dir}/%x.err\n\n");
        let out = run(&log_script(M, "9", "", false, None), &text, "");
        assert!(
            !std::path::Path::new(&canary).exists(),
            "a name ran as a command"
        );
        let f = parse_found(&out, M).unwrap();
        assert_eq!(f.path, evil);
        assert_eq!(parse_tail(&out, M).unwrap()[0].text, "safe");
        // Refresh: the same path, one quoted word.
        let out = run(&tail_script(M, &[evil.as_str()]).unwrap(), "", "");
        assert!(!std::path::Path::new(&canary).exists());
        assert_eq!(parse_tail(&out, M).unwrap()[0].text, "safe");
        for bad in ["relative/x.out", "/w/a\nrm -rf ~", "/w/nul\0x", ""] {
            assert!(tail_script(M, &[bad]).is_err(), "{bad:?}");
        }
        assert!(log_script(M, "9_2", "/w/$(id)", false, None).contains(r"D='/w/$(id)'"));
        assert!(log_script(M, "9", "relative", false, None).contains("D='';"));
        assert!(!log_script(M, "9", "", false, None).contains(". /etc/profile;"));
    }

    #[test]
    fn a_big_log_is_read_from_its_end_bounded() {
        let d = Scratch::new("big");
        let p = d.path("big.out");
        let mut s = String::new();
        for i in 0..60_000 {
            s.push_str(&format!("line {i:06} {}\n", "y".repeat(70)));
        }
        s.push_str(&"z".repeat(5000));
        s.push('\n');
        std::fs::write(&p, &s).unwrap();
        let out = run(&tail_script(M, &[p.as_str()]).unwrap(), "", "");
        assert!(out.len() < TAIL_BYTES + 2000, "{}", out.len());
        let t = &parse_tail(&out, M).unwrap()[0];
        assert!(t.cut && t.size as usize == s.len());
        let lines: Vec<&str> = t.text.lines().collect();
        assert!(lines.len() <= TAIL_LINES);
        assert_eq!(
            lines.last().unwrap().chars().count(),
            LINE_CHARS + 1,
            "cut with …"
        );
        assert!(lines.last().unwrap().ends_with('…'));
        assert!(lines[lines.len() - 2].starts_with("line 059999 "));
        // Empty, a folder.
        std::fs::write(d.path("empty.out"), "").unwrap();
        let out = run(
            &tail_script(M, &[d.path("empty.out").as_str(), d.0.to_str().unwrap()]).unwrap(),
            "",
            "",
        );
        let t = parse_tail(&out, M).unwrap();
        assert_eq!(state_words(&t[0]), "The log is empty so far");
        assert_eq!(t[1].what, What::NotFile);
    }

    #[test]
    fn the_tail_parses_clean() {
        let out = format!(
            "banner\n{M} begin\n{M} file\n{M} path\n/w/a.out\n{M} text 5000000:16500\npartial line\nstep 1\n\u{1b}[32mok\u{1b}[0m\r\n10%\r50%\r100%\n\n\
             {M} file\n{M} path\n/w/b\n{M} denied\n{M} end\n"
        );
        let t = parse_tail(&out, M).unwrap();
        assert_eq!(t[0].path, "/w/a.out");
        assert_eq!(
            t[0].text, "step 1\nok\n100%",
            "the cut first line is dropped"
        );
        assert!(t[0].cut);
        assert_eq!(state_words(&t[1]), "This account can't read /w/b");
        assert!(
            parse_tail(&format!("{M} begin\n{M} file\n"), M).is_none(),
            "cut short"
        );
    }

    #[test]
    fn an_agent_gets_the_last_lines_bounded() {
        let text: String = (0..100)
            .map(|i| format!("line {i} {}\n", "x".repeat(200)))
            .collect();
        let tail = Tail {
            at: 1,
            files: vec![TailFile {
                path: "/w/a.out".into(),
                what: What::Text,
                text: text.trim_end().to_string(),
                size: 5_000_000,
                cut: true,
            }],
            problem: None,
        };
        let e = agent_excerpt(&tail);
        assert!(e.len() <= AGENT_BYTES + 200, "{}", e.len());
        assert!(e.contains("line 99 "));
        assert!(!e.contains("line 59 "));
        assert!(e.starts_with("Log (/w/a.out, 5.0 MB, the last "));
        let mut tails = Tails::new();
        for i in 0..6u64 {
            keep(
                &mut tails,
                &i.to_string(),
                Tail {
                    at: i,
                    ..Tail::default()
                },
            );
        }
        assert_eq!(
            tails.keys().cloned().collect::<Vec<_>>(),
            ["2", "3", "4", "5"]
        );
    }
}
