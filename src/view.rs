//! The HPC view as a `ui/1` tree, built from what is known (never waiting
//! on anything). Pure: the glue gathers a [`Screen`] and this draws it, so
//! the tree's shape and limits are tested natively.
//!
//! One card per HPC: its name, kind and state in the head, its two notes
//! and its Slurm jobs inside. Every card carries its content (the app opens
//! and closes cards itself), so the budget is by rows and by note bytes:
//!
//! - a note shows its first [`NOTE_LINES`] lines (at most [`NOTE_HEAD`]
//!   bytes) and the rest behind a quiet "N more lines"; all notes of the
//!   view share [`NOTES_SHOWN`] bytes, past which the rest is in Edit;
//! - running and waiting jobs show [`QUEUE_FIRST`] rows, finished ones not
//!   seen yet [`FINISHED_FIRST`] (seen ones as many behind one closed
//!   line), the user's other jobs [`OTHER_FIRST`], the rest a
//!   page of [`PAGE`] at a time through the `jobs` query; when all lists
//!   together would pass [`ROWS_SHOWN`], each starts at a few rows;
//! - with more than [`OPEN_MOST`] HPCs, only the one this project runs on
//!   and connected ones with jobs start open.
//!
//! Any number of busy HPCs stays far under the host's 256 KiB and 5,000
//! nodes.
//!
//! Times are clock times ("as of 2:20 pm"), never ages: an open view is
//! not redrawn just because time passed.

use std::collections::BTreeMap;

use serde_json::{json, Value};

use crate::logs::{self, Tails, What};
use crate::model::{Ask, Connecting, Found, Jobs, Kind, Request, Ui};
use crate::notes::About;
use crate::slurm::{finished_line, inside, status_line, FinishedJob, QueueJob};
use crate::ssh::Master;
use crate::util::{clock, stamp};

/// Rows a "Show more" adds.
pub const PAGE: usize = 25;
/// Running and waiting jobs a card shows at first.
pub const QUEUE_FIRST: usize = 10;
/// Finished jobs a card shows at first.
pub const FINISHED_FIRST: usize = 5;
/// The user's other jobs shown at first, once that line is opened.
pub const OTHER_FIRST: usize = 10;
/// Rows all lists of the view show together before each starts smaller.
pub const ROWS_SHOWN: usize = 200;
/// Each list's first rows when many share the budget.
const ROWS_LEAST: (usize, usize, usize) = (3, 2, 3);
/// Lines a note shows before "N more lines".
pub const NOTE_LINES: usize = 10;
/// Bytes a note shows before "N more lines" (a long line is cut at a word).
pub const NOTE_HEAD: usize = 600;
/// Bytes all notes of the view carry together (Edit shows a note whole).
pub const NOTES_SHOWN: usize = 64 << 10;
/// The fewest bytes a note carries when many share the budget.
const NOTE_LEAST: usize = 2 << 10;
/// HPCs that all start open; past this only the busy ones do.
pub const OPEN_MOST: usize = 3;
/// Characters of an HPC's name before it ends in "…".
const NAME_MAX: usize = 40;
/// Characters of a job's name before it ends in "…" (its id stays on the
/// same line in a narrow pane).
const JOB_NAME_MAX: usize = 32;
/// Characters of a job's status line before it ends in "…".
const LINE_MAX: usize = 240;

/// One HPC as the view draws it.
#[derive(Clone, Debug, Default)]
pub struct Row {
    pub id: String,
    pub name: String,
    /// None for the HPC this project runs on.
    pub host: Option<String>,
    pub kind: Kind,
    /// The live master, when connected.
    pub master: Option<Master>,
    /// Connected, but nothing may run over it from here (a proxied host
    /// whose socket name is not known): see `ssh::can_guard`.
    pub unreadable: bool,
    /// When the connection was last checked; None: not yet.
    pub checked_ms: Option<u64>,
    pub connecting: Option<Connecting>,
    /// The Connect job on its way: its `signin` node shows ssh's question.
    pub connect_job: Option<String>,
    pub about: About,
    pub project: String,
    pub jobs: Jobs,
    pub logs: BTreeMap<String, Found>,
    /// The ends of logs read (`output:logs/<id>.json`).
    pub tails: Tails,
    /// The job whose log is open in this card.
    pub log_open: Option<String>,
    /// That log is being found or read now.
    pub log_busy: bool,
    pub terminal: String,
    pub problem: Option<String>,
    pub detail: Option<String>,
}

impl Row {
    pub fn own(&self) -> bool {
        self.host.is_none()
    }

    /// Its Slurm and note can be read now: always here, elsewhere while
    /// connected through a socket this plugin may use.
    pub fn readable(&self) -> bool {
        self.own() || (self.master.is_some() && !self.unreadable)
    }

    /// `YYYY-MM-DD` on the HPC's clock (UTC until it is known).
    pub fn today(&self, now: u64) -> String {
        stamp(now, self.about.offset_min.unwrap_or(0))[..10].to_string()
    }

    /// A moment as a clock time on the HPC's clock.
    pub fn clock(&self, now: u64, then: u64) -> String {
        clock(now, then, self.about.offset_min)
    }

    fn slurm(&self) -> bool {
        self.own() || self.kind == Kind::Slurm
    }

    /// Nothing is known of it yet: no note, no jobs, no connection.
    fn blank(&self) -> bool {
        self.about.shown().trim().is_empty()
            && self.project.trim().is_empty()
            && self.jobs.queue_ms.is_none()
            && self.jobs.finished.is_empty()
    }
}

pub struct Screen {
    pub rows: Vec<Row>,
    pub requests: Vec<Request>,
    pub ui: Ui,
    pub now: u64,
    pub workspace: String,
    pub busy: bool,
}

fn quiet(t: &str) -> Value {
    json!({"type": "text", "text": t, "size": "small", "tone": "neutral"})
}

/// A problem: one quiet line where it happened, never a banner.
fn trouble(t: &str) -> Value {
    json!({"type": "text", "text": t, "size": "small", "tone": "warn"})
}

fn small(label: &str, action: &str, payload: Value) -> Value {
    json!({"type": "button", "label": label, "action": action, "payload": payload, "size": "small"})
}

/// The state words of a row: `connected`, `not connected`, `signing in`,
/// `this project runs here`.
pub fn state_words(row: &Row) -> &'static str {
    if row.own() {
        "this project runs here"
    } else if matches!(row.connecting, Some(Connecting::Running)) {
        "signing in"
    } else if row.master.is_some() {
        "connected"
    } else if row.checked_ms.is_some() {
        "not connected"
    } else {
        "checking"
    }
}

/// The project's jobs (its folder, on the HPC it runs on) and the user's
/// others there. Elsewhere every job is the project's: nothing tells.
/// In the order they show: running, then waiting, then the rest; finished
/// jobs newest first.
fn split<'a>(row: &'a Row, workspace: &str) -> [(Vec<&'a QueueJob>, Vec<&'a FinishedJob>); 2] {
    let mine = |dir: &str| !row.own() || inside(dir, workspace);
    let rank = |j: &QueueJob| {
        if running(j) {
            0
        } else if waiting(j) {
            1
        } else {
            2
        }
    };
    let (mut q_here, mut q_other): (Vec<&QueueJob>, Vec<&QueueJob>) =
        row.jobs.queue.iter().partition(|q| mine(&q.workdir));
    let (mut f_here, mut f_other): (Vec<&FinishedJob>, Vec<&FinishedJob>) =
        row.jobs.finished.iter().partition(|f| mine(&f.workdir));
    for q in [&mut q_here, &mut q_other] {
        q.sort_by_key(|j| rank(j));
    }
    for f in [&mut f_here, &mut f_other] {
        f.sort_by(|a, b| b.end.cmp(&a.end));
    }
    [(q_here, f_here), (q_other, f_other)]
}

fn running(j: &QueueJob) -> bool {
    match &j.array {
        Some(a) => a.running > 0,
        None => j.state == "RUNNING" || j.state == "COMPLETING",
    }
}

fn waiting(j: &QueueJob) -> bool {
    match &j.array {
        Some(a) => a.running == 0 && a.waiting > 0,
        None => j.state == "PENDING",
    }
}

/// "2 running · 1 waiting"; empty when there are none.
fn counts(queue: &[&QueueJob], finished: usize) -> String {
    let r = queue.iter().filter(|j| running(j)).count();
    let w = queue.iter().filter(|j| waiting(j)).count();
    let other = queue.len() - r - w;
    let mut parts = Vec::new();
    if r > 0 {
        parts.push(format!("{r} running"));
    }
    if w > 0 {
        parts.push(format!("{w} waiting"));
    }
    if other > 0 {
        parts.push(format!("{other} ending"));
    }
    if parts.is_empty() && finished > 0 {
        parts.push(format!("{finished} finished"));
    }
    parts.join(" · ")
}

/// Signing in from a terminal: the same connection, opened where the user
/// types. The `signin` node's fallback, and the way out when a sign-in
/// here did not finish.
fn terminal_way(row: &Row) -> Value {
    json!({"type": "stack", "gap": "small", "children": [
        {"type": "code", "text": row.terminal, "language": "sh"},
        {"type": "row", "gap": "small", "children": [
            small("Copy", "copy", json!({"text": row.terminal})),
            small("Check again", "check", json!({"hpc": row.id})),
        ]},
    ]})
}

/// The card's head: subtitle, badge, status, its buttons and its menu.
fn head(row: &Row, s: &Screen, card: &mut serde_json::Map<String, Value>) {
    let p = json!({"hpc": row.id});
    if !row.kind.words().is_empty() {
        card.insert("subtitle".into(), json!(row.kind.words()));
    }
    let mut actions = Vec::new();
    if row.own() {
        card.insert(
            "badges".into(),
            json!([{"text": "this project runs here", "tone": "accent"}]),
        );
        let [(q, f), _] = split(row, &s.workspace);
        let words = counts(&q, f.len());
        if !words.is_empty() {
            card.insert("status".into(), json!({"text": words}));
        }
    } else if s.ui.confirm_remove.as_deref() == Some(row.id.as_str()) {
        card.insert(
            "status".into(),
            json!({"text": "Remove from this project?"}),
        );
        actions.push(
            json!({"type": "button", "label": "Remove", "action": "remove",
            "payload": p, "tone": "bad", "size": "small"}),
        );
        actions.push(small("Keep", "remove-keep", json!({})));
    } else {
        let state = match state_words(row) {
            "signing in" => Some("busy"),
            "connected" => Some("ok"),
            "not connected" => Some("idle"),
            _ => None,
        };
        let mut status = json!({"text": state_words(row)});
        if let Some(st) = state {
            status["state"] = json!(st);
        }
        card.insert("status".into(), status);
        match (&row.connecting, row.master) {
            // Once its job runs, the sign-in node has the one Cancel (and
            // the menu a way to stop before ssh asks anything).
            (Some(Connecting::Running), _) if row.connect_job.is_none() => {
                actions.push(small("Cancel", "connect-stop", p.clone()))
            }
            (Some(Connecting::Running), _) => {}
            (_, None) => actions.push(small("Connect", "connect", p.clone())),
            _ => {}
        }
    }
    if !actions.is_empty() {
        card.insert("actions".into(), json!(actions));
    }
    let edit = |note: &str| json!({"hpc": row.id, "note": note});
    let mut menu = vec![
        json!({"label": "Edit shared note", "action": "edit", "payload": edit("about")}),
        json!({"label": "Edit project note", "action": "edit", "payload": edit("project")}),
        json!({"label": "Refresh", "action": "refresh", "payload": {}}),
    ];
    if matches!(row.connecting, Some(Connecting::Running)) && row.connect_job.is_some() {
        menu.push(json!({"label": "Stop signing in", "action": "connect-stop", "payload": p}));
    }
    if row.master == Some(Master::Own) {
        menu.push(json!({"label": "Disconnect", "action": "disconnect", "payload": p}));
    }
    if !row.own() {
        menu.push(
            json!({"label": "Remove from this project", "action": "remove-ask",
            "payload": p, "tone": "bad"}),
        );
    }
    card.insert("menu".into(), json!(menu));
}

/// The sign-in, or why it did not finish: first in the card.
fn connect_help(row: &Row) -> Vec<Value> {
    match &row.connecting {
        // ssh's question (a password, a code, a host key) shows here while
        // it asks; the answer goes to ssh only.
        Some(Connecting::Running) => row
            .connect_job
            .as_ref()
            .map(|job| {
                json!({"type": "signin", "id": "signin", "job": job,
                "label": format!("Sign in to {}", row.name),
                "fallback": terminal_way(row)})
            })
            .into_iter()
            .collect(),
        Some(Connecting::SignIn(why)) => vec![
            trouble(why),
            json!({"type": "section", "id": "signin-terminal", "title": "Sign in from a terminal", "level": 2,
                "collapsed": true, "children": [terminal_way(row)]}),
        ],
        Some(Connecting::Failed(why)) => vec![trouble(why)],
        None => vec![],
    }
}

/// An agent's dated line (`- 2026-12-03: …`, see `notes::dated_line`) as
/// the view says it: `*3 Dec · agent:* …`, the year only when it is not
/// `year`.
fn agent_line(line: &str, year: &str) -> Option<String> {
    let rest = line.strip_prefix("- ")?;
    let (date, text) = rest.split_once(": ")?;
    let b = date.as_bytes();
    let digits = |r: std::ops::Range<usize>| b[r].iter().all(u8::is_ascii_digit);
    if b.len() != 10
        || b[4] != b'-'
        || b[7] != b'-'
        || !digits(0..4)
        || !digits(5..7)
        || !digits(8..10)
    {
        return None;
    }
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let month = MONTHS.get(date[5..7].parse::<usize>().ok()?.checked_sub(1)?)?;
    let day = date[8..10].parse::<u32>().ok()?;
    let when = if &date[..4] == year {
        format!("{day} {month}")
    } else {
        format!("{day} {month} {}", &date[..4])
    };
    Some(format!("*{when} · agent:* {text}"))
}

/// A note as markdown that keeps its lines: an agent's dated line is its
/// own paragraph (a plain line after it would otherwise join it).
pub fn shown_markdown(text: &str, year: &str) -> String {
    let mut out = String::new();
    let mut fenced = false;
    for line in text.lines() {
        if fence(line) {
            fenced = !fenced;
        }
        match agent_line(line, year).filter(|_| !fenced) {
            Some(l) => {
                if !out.is_empty() && !out.ends_with("\n\n") {
                    out.push('\n');
                }
                out.push_str(&l);
                out.push_str("\n\n");
            }
            None => {
                out.push_str(line);
                out.push('\n');
            }
        }
    }
    out.trim_end().to_string()
}

fn fence(line: &str) -> bool {
    line.trim_start().starts_with("```") || line.trim_start().starts_with("~~~")
}

/// Whether `text` leaves a code fence open.
fn open_fence(text: &str) -> bool {
    text.lines().filter(|l| fence(l)).count() % 2 == 1
}

/// The byte where a long line may be cut at or before `max`: after a
/// space, never inside an inline code span; else at a character.
fn word_cut(line: &str, max: usize) -> usize {
    let mut end = max.min(line.len());
    while !line.is_char_boundary(end) {
        end -= 1;
    }
    let at = line[..end]
        .rfind(' ')
        .filter(|&i| i > end / 2)
        .unwrap_or(end);
    let ticks = line[..at].matches('`').count();
    if ticks % 2 == 1 {
        let back = line[..at].rfind('`').unwrap_or(at);
        if back > 0 {
            return back;
        }
    }
    at
}

/// A note split for showing: its head, and the rest (with how many lines
/// it has) when there is more. Cuts at a line's end, or in a line too long
/// to show whole at a word; a code fence open at the cut is closed there
/// and opened again in the rest.
pub fn note_parts(
    text: &str,
    lines_most: usize,
    head_most: usize,
) -> (String, Option<(String, usize)>) {
    let mut head = String::new();
    let mut taken = 0;
    let mut rest_at = text.len();
    for (n, line) in text.split_inclusive('\n').enumerate() {
        if n == lines_most {
            rest_at = taken;
            break;
        }
        if head.len() + line.len() > head_most {
            if n > 0 {
                rest_at = taken;
            } else {
                // One line longer than the head: cut it at a word.
                let cut = word_cut(line, head_most);
                head.push_str(&line[..cut]);
                head.push_str(" …");
                rest_at = taken + cut;
            }
            break;
        }
        head.push_str(line);
        taken += line.len();
    }
    if rest_at >= text.len() {
        return (text.to_string(), None);
    }
    let mut rest = text[rest_at..].trim_start().to_string();
    let mut head = head.trim_end().to_string();
    if head.ends_with('…') {
        rest.insert_str(0, "… ");
    }
    if open_fence(&head) {
        head.push_str("\n```");
        rest.insert_str(0, "```\n");
    }
    let more = text[rest_at..].trim().lines().count().max(1);
    (head, Some((rest, more)))
}

/// What a closed note's line says of it: `14 lines`, `nothing yet`.
fn note_hint(row: &Row, which: &str, value: &str) -> String {
    let lines = value.lines().filter(|l| !l.trim().is_empty()).count();
    match lines {
        0 if which == "about" && row.about.read_ms.is_none() && !row.readable() => {
            "not read yet".to_string()
        }
        0 => "nothing yet".to_string(),
        1 => "1 line".to_string(),
        n => format!("{n} lines"),
    }
}

/// One note: a quiet line that opens to the note in a tinted block (its
/// first lines, the rest behind "N more lines"); while it is edited, a
/// field with the whole note in its place (the host keeps typed text across
/// redraws). The line always says `collapsed`, so the user's toggle holds.
fn note(row: &Row, s: &Screen, which: &str, label: &str, value: &str, max: usize) -> Vec<Value> {
    let editing =
        s.ui.editing
            .as_ref()
            .is_some_and(|(h, n, _)| h == &row.id && n == which);
    let edit = json!({"hpc": row.id, "note": which});
    if editing {
        let action = if which == "about" {
            "save-about"
        } else {
            "save-project"
        };
        return vec![
            json!({"type": "form", "id": format!("{which}-edit"), "action": action, "payload": {"hpc": row.id},
            "submit": "Save", "cancel": {"label": "Cancel", "action": "edit-cancel", "payload": {}},
            "children": [
                {"type": "textfield", "label": label, "name": "text", "multiline": true, "value": value},
            ]}),
        ];
    }
    let title = format!("{label} · {}", note_hint(row, which, value));
    let mut inside = Vec::new();
    if value.trim().is_empty() {
        inside.push(json!({"type": "row", "children": [small("Write it", "edit", edit)]}));
    } else {
        let year = &row.today(s.now)[..4];
        let (head, rest) = note_parts(value, NOTE_LINES, NOTE_HEAD.min(max));
        // A blank label: the note's tinted block without a second label.
        inside.push(json!({"type": "markdown", "label": " ", "text": shown_markdown(&head, year)}));
        if let Some((rest, lines)) = rest {
            // What the view carries of the rest is bounded too; Edit has it all.
            let room = max.saturating_sub(head.len());
            let (mut shown, cut) = note_parts(&rest, usize::MAX, room.max(NOTE_LEAST / 2));
            if cut.is_some() {
                shown.push_str("\n\n*The rest is in Edit.*");
            }
            let more = if head.ends_with('…') && lines == 1 {
                "The rest of this line".to_string()
            } else if lines == 1 {
                "1 more line".to_string()
            } else {
                format!("{lines} more lines")
            };
            inside.push(json!({"type": "section", "id": "more", "title": more, "level": 2, "collapsed": true,
                "children": [{"type": "markdown", "label": " ", "text": shown_markdown(&shown, year)}]}));
        }
    }
    vec![
        json!({"type": "section", "id": which, "title": title, "level": 2, "collapsed": true, "children": inside}),
    ]
}

fn notes(row: &Row, s: &Screen, max: usize) -> Vec<Value> {
    let mut label = "About this HPC · shared".to_string();
    if row.about.waiting() && row.about.locked.is_none() {
        label.push_str(if row.readable() {
            " · saving"
        } else {
            " · kept here until connected"
        });
    }
    let mut out = note(row, s, "about", &label, &row.about.shown(), max);
    for problem in [&row.about.locked, &row.about.problem]
        .into_iter()
        .flatten()
    {
        out.push(trouble(problem));
    }
    out.extend(note(
        row,
        s,
        "project",
        "In this project",
        &row.project,
        max,
    ));
    out
}

/// A job's Log: opens the end of its log under the row (and closes it).
/// Reading needs Slurm and the HPC, so a closed connection offers none.
fn log_button(row: &Row, id: &str) -> Option<Value> {
    if row.log_open.as_deref() == Some(id) {
        return Some(small("Hide log", "log-close", json!({"hpc": row.id})));
    }
    row.readable()
        .then(|| small("Log", "log", json!({"hpc": row.id, "job": id})))
}

/// Bytes of log text one view draws, shared by the cards with a log open
/// (a tree is refused past 256 KiB).
const LOG_VIEW_BYTES: usize = 96 << 10;

/// Lines of a log shown at once; the earlier ones open from a line above.
const LOG_LINES_SHOWN: usize = 30;

/// Characters of a log's path in its head line (the start gives way: the
/// file's name is what tells logs apart). The full path is Copy path's tip.
const LOG_PATH_MAX: usize = 48;

/// `text` in a fenced block: its runs of backticks are broken up
/// ([`logs::unfenced`]), so a short fence always holds and never grows
/// with what the log holds.
fn fenced(text: &str) -> String {
    format!("```text\n{}\n```", logs::unfenced(text))
}

/// `…` and the end of `text`, at most `max` characters.
fn short_start(text: &str, max: usize) -> String {
    let n = text.chars().count();
    if n <= max {
        return text.to_string();
    }
    let mut out = String::from("…");
    out.extend(text.chars().skip(n - (max - 1)));
    out
}

/// The end of a job's log, under its row: a quiet head (where, when, and
/// Refresh, Copy path, Open file; the row's Hide log closes it), then each
/// file's last lines in a fenced block (the newest [`LOG_LINES_SHOWN`],
/// earlier ones behind one closed line), or plainly why there are none. `budget`: bytes of log
/// text this block may draw (the tree's cap is shared by every card).
fn log_block(row: &Row, s: &Screen, job: &str, budget: usize) -> Value {
    // What the block costs is its JSON (escapes, fences, ids), not the
    // log's bytes: drawn again with less text until it fits.
    let mut share = budget;
    loop {
        let block = log_block_with(row, s, job, share);
        let cost = block.to_string().len();
        if cost <= budget || share < 256 {
            return block;
        }
        share = (share as u64 * budget as u64 * 9 / 10 / cost as u64) as usize;
    }
}

/// [`log_block`] drawing at most `budget` bytes of each file's text.
fn log_block_with(row: &Row, s: &Screen, job: &str, budget: usize) -> Value {
    let found = row.logs.get(job).filter(|f| !f.path.is_empty());
    let tail = row.tails.get(job);
    let p = json!({"hpc": row.id, "job": job});
    let mut head_text = match found {
        Some(f) => short_start(&f.path, LOG_PATH_MAX),
        None => format!("Job {job}"),
    };
    if row.log_busy {
        head_text.push_str(" · reading…");
    } else if let Some(t) = tail {
        head_text.push_str(&format!(" · as of {}", row.clock(s.now, t.at)));
    }
    let mut head = vec![json!({"type": "text", "text": head_text, "size": "small",
        "tone": "neutral", "mono": found.is_some()})];
    if row.readable() && !row.log_busy {
        head.push(small("Refresh", "log-refresh", p.clone()));
    }
    if let Some(f) = found {
        let all = if f.err.is_empty() {
            f.path.clone()
        } else {
            format!("{}\n{}", f.path, f.err)
        };
        head.push(
            json!({"type": "button", "label": "Copy path", "action": "copy",
            "payload": {"text": all}, "title": f.path, "size": "small"}),
        );
        // Open file: on this machine, inside the project, and there.
        let there = tail
            .and_then(|t| t.files.first())
            .is_some_and(|t| matches!(t.what, What::Text | What::Empty));
        let plain = !f.path.split('/').any(|c| c == ".." || c == ".");
        if row.own() && there && plain && inside(&f.path, &s.workspace) {
            let rel = f.path[s.workspace.trim_end_matches('/').len()..].trim_start_matches('/');
            head.push(
                json!({"type": "button", "label": "Open file", "action": "open-file",
                "payload": {"file": rel}, "size": "small"}),
            );
        }
    }
    let mut out = vec![json!({"type": "row", "gap": "small", "children": head})];
    if let Some(f) = found {
        if !f.task.is_empty() {
            out.push(quiet(&format!("Task {} of this array", f.task)));
        }
        if f.guess {
            out.push(quiet(
                "Slurm did not say where this job logs: this is its default name.",
            ));
        }
    }
    match tail {
        None if row.log_busy => out.push(quiet("Looking for the log…")),
        None => {}
        Some(t) => {
            if let Some(why) = &t.problem {
                out.push(trouble(why));
            }
            let share = budget / t.files.len().max(1);
            for (i, f) in t.files.iter().enumerate() {
                if t.files.len() > 1 {
                    out.push(quiet(if i == 0 { "Output" } else { "Errors" }));
                }
                match f.what {
                    What::Text => {
                        let mut text = f.text.as_str();
                        if text.len() > share {
                            let mut cut = text.len() - share;
                            while !text.is_char_boundary(cut) {
                                cut += 1;
                            }
                            // Whole lines only.
                            cut = text[cut..].find('\n').map_or(text.len(), |n| cut + n + 1);
                            text = &text[cut.min(text.len())..];
                        }
                        let lines = text.lines().count();
                        if f.cut || text.len() < f.text.len() {
                            out.push(quiet(&format!(
                                "The last {lines} lines of {}",
                                logs::size_words(f.size)
                            )));
                        }
                        // The newest lines show; the rest open from one
                        // quiet line above them, so a long log never takes
                        // over the card.
                        let all: Vec<&str> = text.lines().collect();
                        let split = all.len().saturating_sub(LOG_LINES_SHOWN);
                        if split > 0 {
                            out.push(json!({"type": "section", "level": 2, "collapsed": true,
                                "id": format!("log-{job}-earlier-{i}"),
                                "title": format!("{split} earlier lines"),
                                "children": [{"type": "markdown",
                                    "text": fenced(&all[..split].join("\n"))}]}));
                        }
                        out.push(
                            json!({"type": "markdown", "text": fenced(&all[split..].join("\n"))}),
                        );
                    }
                    What::Empty => out.push(quiet(&logs::state_words(f))),
                    _ => out.push(trouble(&logs::state_words(f))),
                }
            }
        }
    }
    if !row.readable() && tail.is_some() {
        out.push(quiet(&format!(
            "{} is not connected: connect to read the log again.",
            row.name
        )));
    }
    json!({"type": "stack", "id": format!("log-{job}"), "gap": "small", "children": out})
}

/// Put `block` under the row of `job` in the first list that shows it
/// (inside a section too): the list is split after that row, the rest and
/// its paging going to a second list. False: no list shows it.
fn place_log(nodes: &mut Vec<Value>, job: &str, block: &Value) -> bool {
    for i in 0..nodes.len() {
        match nodes[i]["type"].as_str() {
            Some("list") => {
                let Some(at) = nodes[i]["items"]
                    .as_array()
                    .and_then(|items| items.iter().position(|it| it["meta"] == job))
                else {
                    continue;
                };
                let list = nodes[i].as_object_mut().expect("a list is an object");
                let items = list["items"].as_array_mut().expect("items");
                let rest: Vec<Value> = items.drain(at + 1..).collect();
                let mut after = Vec::new();
                if !rest.is_empty() {
                    let mut b = json!({"type": "list",
                        "id": format!("{}-after", list["id"].as_str().unwrap_or("jobs")),
                        "items": rest});
                    if let Some(more) = list.remove("more") {
                        b["more"] = more;
                    }
                    after.push(b);
                }
                nodes.insert(i + 1, block.clone());
                for (k, b) in after.into_iter().enumerate() {
                    nodes.insert(i + 2 + k, b);
                }
                return true;
            }
            Some("section") => {
                if let Some(children) = nodes[i]["children"].as_array_mut() {
                    if place_log(children, job, block) {
                        return true;
                    }
                }
            }
            _ => {}
        }
    }
    false
}

fn array_tasks(j: &QueueJob) -> Option<u64> {
    j.array.as_ref().map(|a| a.running + a.waiting + a.other)
}

fn queue_item(row: &Row, j: &QueueJob, s: &Screen) -> Value {
    // A job that waits has written nothing yet.
    let mut actions: Vec<Value> = if waiting(j) {
        Vec::new()
    } else {
        log_button(row, &j.id).into_iter().collect()
    };
    if row.readable() {
        let p = json!({"hpc": row.id, "job": j.id});
        if s.ui.confirm.as_ref() == Some(&(row.id.clone(), j.id.clone())) {
            let label = match array_tasks(j) {
                Some(n) => format!("Yes, cancel all {n} tasks"),
                None => "Yes, cancel it".to_string(),
            };
            actions.push(json!({"type": "button", "label": label, "action": "cancel",
                "payload": p, "tone": "bad", "size": "small"}));
            actions.push(small("Keep", "cancel-keep", json!({})));
        } else {
            let mut b = small("Cancel", "cancel-ask", p);
            if array_tasks(j).is_some() {
                b["title"] = json!("Cancels every task of this array");
            }
            actions.push(b);
        }
    }
    let state = if running(j) {
        "busy"
    } else if waiting(j) {
        "idle"
    } else {
        "warn"
    };
    let name = if j.name.is_empty() { "job" } else { &j.name };
    json!({"title": short(name, JOB_NAME_MAX), "meta": j.id, "mono": true, "state": state,
        "subtitle": short(&status_line(j, &row.today(s.now)), LINE_MAX), "actions": actions})
}

/// How a finished job ended: `ok`, `warn` (cancelled) or `bad`.
fn ended_as(j: &FinishedJob) -> &'static str {
    let ok = |st: &str| st == "COMPLETED";
    let good = match &j.array {
        Some(counts) => counts.keys().all(|st| ok(st)),
        None => ok(&j.state) && (j.exit.is_empty() || j.exit == "0:0"),
    };
    if good {
        "ok"
    } else if j.state.starts_with("CANCELLED") {
        "warn"
    } else {
        "bad"
    }
}

/// This project's finished jobs split into those not seen yet and those
/// seen (each newest first). Before `sacct` first answered, all are seen.
fn fresh<'a>(
    row: &Row,
    finished: Vec<&'a FinishedJob>,
) -> (Vec<&'a FinishedJob>, Vec<&'a FinishedJob>) {
    match &row.jobs.seen {
        Some(seen) => finished.into_iter().partition(|j| !seen.has(j)),
        None => (Vec::new(), finished),
    }
}

/// The ids of the finished jobs `tree` draws as new on a person's screen
/// (the glue keeps them: they are seen once the view is next opened): only
/// rows on the first page of a list in a card drawn open, outside any
/// section drawn closed. A job paged out, or in a card or a section that
/// starts closed, may never have been looked at.
pub fn drawn_new(row: &Row, workspace: &str, tree: &Value) -> Vec<String> {
    let [(_, f), _] = split(row, workspace);
    let new = fresh(row, f).0;
    let mut shown = std::collections::BTreeSet::new();
    let id = format!("hpc-{}", row.id);
    let mut card = None;
    walk_ref(&tree["root"], &mut |v| {
        if v["type"] == "card" && v["id"] == id.as_str() {
            card = Some(v.clone());
        }
    });
    fn open_items(v: &Value, shown: &mut std::collections::BTreeSet<String>) {
        if v["collapsed"] == true {
            return;
        }
        if v["type"] == "list" {
            for i in v["items"].as_array().into_iter().flatten() {
                if let Some(m) = i["meta"].as_str() {
                    shown.insert(m.to_string());
                }
            }
        }
        for c in v["children"].as_array().into_iter().flatten() {
            open_items(c, shown);
        }
    }
    if let Some(card) = &card {
        open_items(card, &mut shown);
    }
    new.iter()
        .filter(|j| shown.contains(&j.id))
        .map(|j| j.id.clone())
        .collect()
}

/// Every node of `v`, depth first.
fn walk_ref(v: &Value, f: &mut impl FnMut(&Value)) {
    f(v);
    for key in ["children", "items"] {
        for c in v[key].as_array().into_iter().flatten() {
            walk_ref(c, f);
        }
    }
}

fn finished_item(row: &Row, j: &FinishedJob) -> Value {
    let state = ended_as(j);
    let name = if j.name.is_empty() { "job" } else { &j.name };
    json!({"title": short(name, JOB_NAME_MAX), "meta": j.id, "mono": true, "state": state,
        "subtitle": short(&finished_line(j), LINE_MAX),
        "actions": log_button(row, &j.id).into_iter().collect::<Vec<_>>()})
}

/// Which list of a card: running and waiting, finished, or both in one
/// (when neither pages), and the user's other jobs there.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Part {
    Queue,
    /// Finished jobs not seen yet.
    Finished,
    /// Running and waiting, then the finished ones not seen yet.
    Both,
    /// Finished jobs already seen, behind their one line.
    Seen,
    Other,
}

impl Part {
    fn word(self) -> &'static str {
        match self {
            Part::Queue => "queue",
            Part::Finished => "finished",
            Part::Both => "both",
            Part::Seen => "seen",
            Part::Other => "other",
        }
    }

    fn from_word(w: &str) -> Option<Part> {
        [
            Part::Queue,
            Part::Finished,
            Part::Both,
            Part::Seen,
            Part::Other,
        ]
        .into_iter()
        .find(|p| p.word() == w)
    }
}

enum Which<'a> {
    Q(&'a QueueJob),
    F(&'a FinishedJob),
}

/// One list's rows from `from`, at most `count`, and how many it has.
fn items(row: &Row, s: &Screen, part: Part, from: usize, count: usize) -> (Vec<Value>, usize) {
    let [(q, f), (qo, fo)] = split(row, &s.workspace);
    let (new, seen) = fresh(row, f);
    let (queue, finished): (&[&QueueJob], &[&FinishedJob]) = match part {
        Part::Queue => (&q, &[]),
        Part::Finished => (&[], &new),
        Part::Both => (&q, &new),
        Part::Seen => (&[], &seen),
        Part::Other => (&qo, &fo),
    };
    let total = queue.len() + finished.len();
    let out = queue
        .iter()
        .map(|q| Which::Q(q))
        .chain(finished.iter().map(|f| Which::F(f)))
        .skip(from)
        .take(count)
        .map(|w| match w {
            Which::Q(q) => queue_item(row, q, s),
            Which::F(f) => finished_item(row, f),
        })
        .collect();
    (out, total)
}

/// A list of jobs showing its first `first` rows; the rest page in through
/// the `jobs` query.
fn job_list(row: &Row, s: &Screen, part: Part, label: Option<String>, first: usize) -> Value {
    let (shown, total) = items(row, s, part, 0, first);
    let mut list = json!({"type": "list", "id": format!("jobs-{}", part.word()), "items": shown});
    if let Some(l) = label {
        list["label"] = json!(l);
    }
    if total > first {
        list["more"] = json!({"query": "jobs",
            "args": {"hpc": row.id, "list": part.word(), "from": first}});
    }
    list
}

/// The next page of a list (the `jobs` query's answer).
pub fn page(s: &Screen, args: &Value) -> Value {
    let hpc = args["hpc"].as_str().unwrap_or("");
    let part = Part::from_word(args["list"].as_str().unwrap_or("")).unwrap_or(Part::Both);
    let from = args["from"].as_u64().unwrap_or(0) as usize;
    let Some(row) = s.rows.iter().find(|r| r.id == hpc) else {
        return json!({"items": []});
    };
    let (shown, total) = items(row, s, part, from, PAGE);
    let mut out = json!({"items": shown});
    if from + PAGE < total {
        out["more"] = json!({"query": "jobs",
            "args": {"hpc": hpc, "list": part.word(), "from": from + PAGE}});
    }
    out
}

/// How many rows each list starts with: (running and waiting, finished,
/// the user's others).
type Firsts = (usize, usize, usize);

fn jobs(row: &Row, s: &Screen, first: Firsts) -> Vec<Value> {
    let j = &row.jobs;
    let when = match j.queue_ms {
        Some(t) if row.readable() => format!("as of {}", row.clock(s.now, t)),
        Some(t) => format!("last checked {}", row.clock(s.now, t)),
        None if row.readable() => "reading".to_string(),
        None => return vec![],
    };
    let [(q, f), (qo, fo)] = split(row, &s.workspace);
    let (f, seen) = fresh(row, f);
    let mut out = Vec::new();
    let label = if q.is_empty() && f.is_empty() && seen.is_empty() && j.queue_ms.is_some() {
        format!("Slurm jobs · {when} · none")
    } else {
        format!("Slurm jobs · {when}")
    };
    if q.len() <= first.0 && f.len() <= first.1 {
        out.push(job_list(row, s, Part::Both, Some(label), first.0 + first.1));
    } else {
        // Each pages on its own: running and waiting stay on top.
        if q.is_empty() {
            out.push(job_list(row, s, Part::Both, Some(label), first.1));
        } else {
            out.push(job_list(row, s, Part::Queue, Some(label), first.0));
            if !f.is_empty() {
                out.push(job_list(
                    row,
                    s,
                    Part::Finished,
                    Some(format!("Finished · {} new", f.len())),
                    first.1,
                ));
            }
        }
    }
    // Finished jobs already seen: one quiet line that opens to them.
    if !seen.is_empty() {
        let failed = seen.iter().filter(|j| ended_as(j) == "bad").count();
        let mut title = format!("Finished · {} in the last two days", seen.len());
        if failed > 0 {
            title.push_str(&format!(" · {failed} failed"));
        }
        out.push(
            json!({"type": "section", "id": "finished-seen", "level": 2, "collapsed": true,
            "title": title, "children": [job_list(row, s, Part::Seen, None, first.1)]}),
        );
    }
    // The open log, under its job's row (paged out of sight: after the lists).
    if let Some(job) = &row.log_open {
        let open = s.rows.iter().filter(|r| r.log_open.is_some()).count();
        let block = log_block(row, s, job, LOG_VIEW_BYTES / open.max(1));
        if !place_log(&mut out, job, &block) {
            out.push(block);
        }
    }
    if let Some(p) = &j.problem {
        out.push(trouble(p));
    }
    if let Some(d) = &j.detail {
        out.push(quiet(d));
    }
    if j.accounting_off {
        out.push(quiet("This cluster keeps no record of finished jobs."));
    }
    if !qo.is_empty() || !fo.is_empty() {
        out.push(
            json!({"type": "section", "id": "other-jobs", "level": 2, "collapsed": true,
            "title": format!("Your other jobs here: {}", counts(&qo, fo.len())),
            "children": [job_list(row, s, Part::Other, None, first.2)]}),
        );
    }
    out
}

/// Whether a card starts closed. With a few HPCs: one not connected with
/// nothing known. With many: all but the one this project runs on and
/// connected ones with jobs. One that asks for the user (signing in, a
/// problem, an edit, a remove to confirm) is open.
fn starts_closed(row: &Row, s: &Screen) -> bool {
    let wants = row.connecting.is_some()
        || row.problem.is_some()
        || s.ui.editing.as_ref().is_some_and(|(h, _, _)| h == &row.id)
        || s.ui.confirm_remove.as_deref() == Some(row.id.as_str());
    if row.own() || wants {
        return false;
    }
    if s.rows.len() > OPEN_MOST {
        let busy = !row.jobs.queue.is_empty() || !row.jobs.finished.is_empty();
        !(row.master.is_some() && busy)
    } else {
        row.master.is_none() && row.blank()
    }
}

/// `text` cut to `max` characters, ending in "…".
fn short(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let mut out: String = text.chars().take(max - 1).collect();
    out.push('…');
    out
}

fn card(row: &Row, s: &Screen, first: Firsts, note_max: usize) -> Value {
    let mut children = connect_help(row);
    if let Some(p) = &row.problem {
        children.push(trouble(p));
    }
    if let Some(d) = &row.detail {
        children.push(quiet(d));
    }
    // The two note lines sit close together, as one block.
    children.push(json!({"type": "stack", "id": "notes", "gap": "small", "children": notes(row, s, note_max)}));
    if row.slurm() {
        children.extend(jobs(row, s, first));
    }
    let mut c = serde_json::Map::new();
    c.insert("type".into(), json!("card"));
    // What the card holds on screen (open, typed text) follows the HPC, not its place.
    c.insert("id".into(), json!(format!("hpc-{}", row.id)));
    c.insert("title".into(), json!(short(&row.name, NAME_MAX)));
    c.insert("collapsible".into(), json!(true));
    c.insert("collapsed".into(), json!(starts_closed(row, s)));
    head(row, s, &mut c);
    c.insert("children".into(), json!(children));
    Value::Object(c)
}

fn request_callout(r: &Request, rows: &[Row]) -> Value {
    let p = json!({"request": r.id});
    let (title, body) = match &r.ask {
        Ask::Add { host, name } => {
            let shown = crate::model::clean_name(name, host);
            let title = if shown == crate::model::default_name(host) {
                format!("An agent asks to add {host}")
            } else {
                format!("An agent asks to add {host} as “{shown}”")
            };
            (title, "Its agents may then use it through your connection.")
        }
        Ask::Connect { hpc } => {
            let name = rows
                .iter()
                .find(|row| &row.id == hpc)
                .map_or(hpc.as_str(), |row| row.name.as_str());
            (
                format!("An agent asks to connect {name}"),
                "You sign in yourself; the agent never sees a password.",
            )
        }
    };
    let text = if r.why.is_empty() {
        body.to_string()
    } else {
        format!("“{}”", r.why)
    };
    json!({"type": "callout", "tone": "accent", "title": title, "text": text, "actions": [
        {"type": "button", "label": "Accept", "action": "accept", "payload": p, "tone": "accent", "size": "small"},
        small("Decline", "decline", p),
    ]})
}

fn add_form(ui: &Ui) -> Value {
    let mut children = vec![
        json!({"type": "form", "id": "add", "action": "add", "submit": "Add", "children": [
            {"type": "textfield", "label": "Host", "name": "host",
             "placeholder": "an alias from your ssh config, or user@host"},
            {"type": "textfield", "label": "Name", "name": "name", "placeholder": "optional"},
        ]}),
    ];
    if let Some(e) = &ui.add_error {
        children.push(json!({"type": "text", "text": e, "tone": "bad", "size": "small"}));
    }
    json!({"type": "card", "id": "add", "title": "Add an HPC",
        "actions": [small("Cancel", "add-close", json!({}))], "children": children})
}

/// The project's name: its folder's.
fn project_name(workspace: &str) -> &str {
    workspace
        .trim_end_matches('/')
        .rsplit('/')
        .next()
        .unwrap_or("")
}

fn header(s: &Screen) -> Value {
    let mut left = vec![json!({"type": "heading", "text": "HPC", "level": 2})];
    let name = project_name(&s.workspace);
    if !name.is_empty() {
        left.push(json!({"type": "text", "text": name, "size": "small"}));
    }
    let mut children =
        vec![json!({"type": "row", "gap": "small", "align": "center", "children": left})];
    if !s.ui.adding && !s.rows.is_empty() {
        children.push(
            json!({"type": "button", "label": "Add an HPC", "icon": "plus",
            "action": "add-open", "payload": {}, "size": "small"}),
        );
    }
    json!({"type": "row", "align": "between", "children": children})
}

/// Each list's first rows and each note's bytes, shared over the view.
fn budget(s: &Screen) -> (Firsts, usize) {
    let mut rows = 0;
    let mut notes = 0;
    for row in &s.rows {
        if row.slurm() {
            let [(q, f), (qo, fo)] = split(row, &s.workspace);
            let (new, seen) = fresh(row, f);
            rows += q.len().min(QUEUE_FIRST) + new.len().min(FINISHED_FIRST);
            rows += seen.len().min(FINISHED_FIRST);
            rows += (qo.len() + fo.len()).min(OTHER_FIRST);
        }
        notes += usize::from(!row.about.shown().trim().is_empty());
        notes += usize::from(!row.project.trim().is_empty());
    }
    let first = if rows <= ROWS_SHOWN {
        (QUEUE_FIRST, FINISHED_FIRST, OTHER_FIRST)
    } else {
        ROWS_LEAST
    };
    (first, (NOTES_SHOWN / notes.max(1)).max(NOTE_LEAST))
}

/// The whole view.
pub fn screen(s: &Screen) -> Value {
    let mut root = vec![header(s)];
    for r in &s.requests {
        root.push(request_callout(r, &s.rows));
    }
    if let Some(m) = &s.ui.message {
        root.push(json!({"type": "callout", "text": m, "tone": "neutral",
            "actions": [small("OK", "dismiss", json!({}))]}));
    }
    if s.ui.adding {
        root.push(add_form(&s.ui));
    }
    if s.rows.is_empty() {
        if !s.ui.adding {
            root.push(json!({"type": "card", "children": [{"type": "empty",
                "title": "Compute this project can use",
                "text": "Add a cluster or server, and agents here will know they can use it.",
                "action": {"label": "Add an HPC", "action": "add-open", "payload": {}, "icon": "plus"}}]}));
        }
        return crate::ui_tree(root);
    }
    let (first, note_max) = budget(s);
    for row in &s.rows {
        root.push(card(row, s, first, note_max));
    }
    crate::ui_tree(root)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Seen;
    use crate::slurm::{parse_sacct, parse_squeue};

    const NOW: u64 = 1_796_821_200_000; // 2026-12-09T13:00:00Z

    fn walk_mut(v: &mut Value, f: &mut dyn FnMut(&mut Value)) {
        f(v);
        if let Some(map) = v.as_object_mut() {
            for (_, child) in map.iter_mut() {
                walk_mut(child, f);
            }
        } else if let Some(list) = v.as_array_mut() {
            for child in list.iter_mut() {
                walk_mut(child, f);
            }
        }
    }

    fn walk(v: &Value, f: &mut dyn FnMut(&Value)) {
        f(v);
        if let Some(map) = v.as_object() {
            for (_, child) in map {
                walk(child, f);
            }
        } else if let Some(list) = v.as_array() {
            for child in list {
                walk(child, f);
            }
        }
    }

    fn screen_with(rows: Vec<Row>, ui: Ui) -> Screen {
        Screen {
            rows,
            requests: vec![],
            ui,
            now: NOW,
            workspace: "/home/u/proj".into(),
            busy: false,
        }
    }

    fn found(path: &str, guess: bool) -> Found {
        Found {
            path: path.into(),
            guess,
            ..Found::default()
        }
    }

    fn cards(t: &Value) -> Vec<Value> {
        let mut out = Vec::new();
        walk(t, &mut |v| {
            if v["type"] == "card" && v["collapsible"] == true {
                out.push(v.clone());
            }
        });
        out
    }

    #[test]
    fn an_open_log_shows_under_its_row_in_plain_words() {
        let (queue, _) = parse_squeue(
            "1|1||RUNNING|None|node-1|1:00|N/A|0:10|1|1G|/home/u/proj|one\n\
             2|2||RUNNING|None|node-2|1:00|N/A|0:10|1|1G|/home/u/proj|two\n\
             3|3||RUNNING|None|node-3|1:00|N/A|0:10|1|1G|/home/u/proj|three\n",
        );
        let mut logs = BTreeMap::new();
        logs.insert(
            "2".to_string(),
            Found {
                path: "/home/u/proj/a/slurm-2.out".into(),
                err: "/home/u/proj/a/err-2.txt".into(),
                ..Found::default()
            },
        );
        let mut tails = Tails::new();
        let text = "start\n```` not a fence\nend";
        tails.insert(
            "2".to_string(),
            logs::Tail {
                at: NOW - 60_000,
                files: vec![
                    logs::TailFile {
                        path: "/home/u/proj/a/slurm-2.out".into(),
                        what: What::Text,
                        text: text.into(),
                        size: 5_000_000,
                        cut: true,
                    },
                    logs::TailFile {
                        path: "/home/u/proj/a/err-2.txt".into(),
                        what: What::Missing,
                        ..logs::TailFile::default()
                    },
                ],
                problem: None,
            },
        );
        let row = Row {
            id: "here".into(),
            name: "alpha".into(),
            kind: Kind::Slurm,
            jobs: Jobs {
                queue_ms: Some(1),
                queue,
                ..Jobs::default()
            },
            logs,
            tails,
            log_open: Some("2".into()),
            ..Row::default()
        };
        let t = screen(&screen_with(vec![row.clone()], Ui::default()));
        let card = &cards(&t)[0];
        let mut ids = Vec::new();
        walk(card, &mut |v| {
            if let Some(id) = v["id"].as_str() {
                ids.push(id.to_string());
            }
        });
        let at = |id: &str| ids.iter().position(|x| x == id).unwrap_or(99);
        assert!(
            at("jobs-both") < at("log-2") && at("log-2") < at("jobs-both-after"),
            "{ids:?}"
        );
        let s = card.to_string();
        assert!(s.contains(r#""label":"Hide log""#) && s.contains(r#""label":"Open file""#));
        assert!(
            s.contains("```text\\nstart\\n``\u{200b}``") && !s.contains("````"),
            "a fence the log can't close, and that never grows"
        );
        assert!(s.contains("The last 3 lines of 5.0 MB"));
        assert!(s.contains("Output") && s.contains("Errors"));
        assert!(
            s.contains("No log at /home/u/proj/a/err-2.txt: the job may have written elsewhere")
        );
        assert!(s.contains("· as of "));
        // While it is read for the first time.
        let busy = Row {
            tails: Tails::new(),
            log_busy: true,
            ..row.clone()
        };
        let s = screen(&screen_with(vec![busy], Ui::default())).to_string();
        assert!(s.contains("Looking for the log…") && s.contains("reading…"));
        // Not connected: no Log to click; what was read says so.
        let away = Row {
            id: "h1".into(),
            host: Some("alpha".into()),
            log_open: None,
            ..row.clone()
        };
        let s = screen(&screen_with(vec![away], Ui::default())).to_string();
        assert!(!s.contains(r#""label":"Log""#));
        // A huge log is drawn within the view's share.
        let mut big = row.clone();
        let huge: String = (0..4000)
            .map(|i| format!("line {i} {}\n", "x".repeat(60)))
            .collect();
        big.tails.get_mut("2").unwrap().files[0].text = huge;
        let s = screen(&screen_with(vec![big.clone()], Ui::default())).to_string();
        assert!(s.len() < 80_000, "{}", s.len());
        assert!(s.contains("line 3999 "));
        // A long log: the newest 30 lines show, the rest behind one closed
        // line above them; no second way to close.
        let mut long = row.clone();
        long.tails.get_mut("2").unwrap().files[0].text = (0..100)
            .map(|i| format!("step {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let t = screen(&screen_with(vec![long], Ui::default()));
        let mut block = Value::Null;
        walk(&t, &mut |v| {
            if v["id"] == "log-2" {
                block = v.clone();
            }
        });
        let kids = block["children"].as_array().unwrap();
        let fold = kids
            .iter()
            .position(|k| k["id"] == "log-2-earlier-0")
            .unwrap();
        assert_eq!(kids[fold]["title"], "70 earlier lines");
        assert_eq!(
            (kids[fold]["level"].clone(), kids[fold]["collapsed"].clone()),
            (json!(2), json!(true))
        );
        assert!(kids[fold]["children"][0]["text"]
            .as_str()
            .unwrap()
            .contains("step 69\n"));
        let shown = kids[fold + 1]["text"].as_str().unwrap();
        assert!(
            shown.contains("step 70\n") && shown.contains("step 99") && !shown.contains("step 69")
        );
        assert!(kids[fold - 1]["text"]
            .as_str()
            .unwrap()
            .starts_with("The last 100 lines of 5.0 MB"));
        assert!(!block.to_string().contains(r#""label":"Close""#));
    }

    #[test]
    fn empty_starts_with_one_line_and_add() {
        let t = screen(&screen_with(vec![], Ui::default()));
        let kids = t["root"]["children"].as_array().unwrap();
        assert_eq!(kids[0]["children"][0]["children"][1]["text"], "proj");
        // No second Add in the header: the empty card holds the one.
        assert!(!kids[0].to_string().contains("add-open"));
        assert_eq!(kids[1]["children"][0]["type"], "empty");
        assert_eq!(kids[1]["children"][0]["action"]["action"], "add-open");
        let t = screen(&screen_with(
            vec![],
            Ui {
                adding: true,
                ..Ui::default()
            },
        ));
        let s = t.to_string();
        assert!(s.contains("\"action\":\"add\""));
        assert!(!s.contains("\"empty\""));
    }

    #[test]
    fn cards_say_their_state_and_jobs_come_project_first() {
        let (queue, _) = parse_squeue(
            "1|1|N/A|RUNNING|None|node-12|1:00:00|N/A|0:10|4|8G|/home/u/proj/a|mine\n\
             2|2|N/A|PENDING|Priority|||N/A|0:00|4|8G|/home/u/elsewhere|theirs\n",
        );
        let finished = parse_sacct("3|COMPLETED|0:0|00:10:00|00:10:00|1|1G||1|2026-12-08T10:00:00|/home/u/proj|1|done\n3.batch|COMPLETED|0:0|00:10:00|00:10:00|1||512M|1|x||1|batch\n").jobs;
        let own = Row {
            id: "here".into(),
            name: "alpha".into(),
            kind: Kind::Slurm,
            jobs: Jobs {
                queue_ms: Some(NOW - 40 * 60_000),
                queue,
                finished_ms: Some(NOW - 40 * 60_000),
                finished,
                ..Jobs::default()
            },
            about: About {
                offset_min: Some(60),
                ..About::default()
            },
            ..Row::default()
        };
        let other = Row {
            id: "gpu".into(),
            name: "gpu-cluster".into(),
            host: Some("gpu-cluster".into()),
            kind: Kind::Slurm,
            checked_ms: Some(1),
            connecting: Some(Connecting::SignIn(
                "The sign-in to gpu-cluster did not finish.".into(),
            )),
            terminal: crate::ssh::terminal_command("gpu-cluster"),
            ..Row::default()
        };
        let blank = Row {
            id: "lab".into(),
            name: "lab-server".into(),
            host: Some("lab-server".into()),
            kind: Kind::Server,
            checked_ms: Some(1),
            ..Row::default()
        };
        let ui = Ui {
            confirm: Some(("here".into(), "1".into())),
            ..Ui::default()
        };
        let t = screen(&screen_with(vec![own, other, blank], ui));
        let c = cards(&t);
        assert_eq!(c.len(), 3);
        assert_eq!(c[0]["subtitle"], "Slurm cluster");
        assert_eq!(c[0]["badges"][0]["text"], "this project runs here");
        assert_eq!(c[0]["status"], json!({"text": "1 running"}));
        assert!(c[0]["actions"].is_null());
        assert!(!c[0]["menu"].to_string().contains("remove"));
        assert_eq!(
            c[1]["status"],
            json!({"text": "not connected", "state": "idle"})
        );
        assert_eq!(c[1]["actions"][0]["action"], "connect");
        assert_eq!(c[1]["collapsed"], false, "its problem shows");
        assert!(c[1]["menu"].to_string().contains("\"tone\":\"bad\""));
        assert_eq!(c[2]["subtitle"], "server");
        assert_eq!(c[2]["collapsed"], true, "nothing known: closed");
        let text = t.to_string();
        assert!(text.contains("Running on node-12 · 1 h left"));
        assert!(text.contains("Your other jobs here: 1 waiting"));
        assert!(text.contains("Yes, cancel it"));
        assert!(text.contains("used 0.5 of 1 GB · 1 of 1 CPUs"));
        assert!(text.contains("-fN gpu-cluster"));
        // A clock time on the HPC's clock (13:00Z is 2 pm there), not an age.
        assert!(text.contains("Slurm jobs · as of 1:20 pm"), "{text}");
        assert!(!text.contains(" ago"));
        assert!(!text.contains("Show notes"));
        check(&t);
    }

    #[test]
    fn a_connect_on_its_way_shows_its_sign_in_first() {
        let row = Row {
            id: "gpu".into(),
            name: "gpu-cluster".into(),
            host: Some("gpu-cluster".into()),
            checked_ms: Some(1),
            connecting: Some(Connecting::Running),
            connect_job: Some("j-1".into()),
            terminal: crate::ssh::terminal_command("gpu-cluster"),
            ..Row::default()
        };
        let t = screen(&screen_with(vec![row], Ui::default()));
        let c = &cards(&t)[0];
        assert_eq!(c["collapsed"], false);
        assert_eq!(c["children"][0]["type"], "signin");
        assert_eq!(c["children"][0]["job"], "j-1");
        assert!(c["children"][0]["fallback"]
            .to_string()
            .contains("-fN gpu-cluster"));
        assert_eq!(c["status"], json!({"text": "signing in", "state": "busy"}));
        // One Cancel: the sign-in node's; the menu can stop it before ssh asks.
        assert!(c["actions"].is_null());
        assert!(c["menu"].to_string().contains("connect-stop"));
        check(&t);
    }

    #[test]
    fn a_plain_line_after_an_agents_line_stays_its_own() {
        assert_eq!(
            shown_markdown("a\n- 2026-12-09: x\nB", "2026"),
            "a\n\n*9 Dec · agent:* x\n\nB"
        );
        assert_eq!(
            shown_markdown("- 2025-01-03: `--mem` y", "2026"),
            "*3 Jan 2025 · agent:* `--mem` y"
        );
        assert_eq!(shown_markdown("- x\n- y", "2026"), "- x\n- y");
        assert_eq!(
            shown_markdown("```\n- 2026-12-09: x\n```", "2026"),
            "```\n- 2026-12-09: x\n```"
        );
    }

    #[test]
    fn notes_are_closed_lines_until_opened_or_edited() {
        let row = Row {
            id: "here".into(),
            name: "alpha".into(),
            kind: Kind::Slurm,
            project: "Account: lab-a\n\nScratch: /scratch/lab-a".into(),
            ..Row::default()
        };
        let t = screen(&screen_with(vec![row.clone()], Ui::default()));
        let c = &cards(&t)[0];
        let notes = &c["children"][0]["children"];
        let about = &notes[0];
        assert_eq!(about["type"], "section");
        assert_eq!(about["level"], 2);
        assert_eq!(about["collapsed"], true);
        assert_eq!(about["title"], "About this HPC · shared · nothing yet");
        assert_eq!(about["children"][0]["children"][0]["action"], "edit");
        let project = &notes[1];
        assert_eq!(project["title"], "In this project · 2 lines");
        assert_eq!(project["children"][0]["type"], "markdown");
        assert!(!t.to_string().contains("textfield"));
        assert!(c["menu"].to_string().contains("\"note\":\"project\""));
        let ui = Ui {
            editing: Some(("here".into(), "project".into(), NOW)),
            ..Ui::default()
        };
        let t = screen(&screen_with(vec![row], ui));
        let c = &cards(&t)[0];
        let form = &c["children"][0]["children"][1];
        assert_eq!(form["type"], "form");
        assert_eq!(form["cancel"]["action"], "edit-cancel");
        assert_eq!(t.to_string().matches("textfield").count(), 1);
    }

    #[test]
    fn arrays_say_cancel_means_every_task_and_guesses_say_so() {
        let (queue, _) = parse_squeue(
            "10_1|10|1|RUNNING|None|node-3|1:00|N/A|0:10|1|1G|/home/u/proj|arr\n\
             10_[2-5]|10|2-5|PENDING|JobArrayTaskLimit|||N/A|0:00|1|1G|/home/u/proj|arr\n",
        );
        let mut logs = BTreeMap::new();
        logs.insert("10".to_string(), found("/home/u/proj/slurm-10_*.out", true));
        let row = Row {
            id: "here".into(),
            name: "alpha".into(),
            kind: Kind::Slurm,
            jobs: Jobs {
                queue_ms: Some(1),
                queue,
                ..Jobs::default()
            },
            logs,
            ..Row::default()
        };
        let t = screen(&screen_with(vec![row.clone()], Ui::default())).to_string();
        assert!(t.contains("Cancels every task of this array"));
        assert!(t.contains(r#""label":"Log""#));
        let ui = Ui {
            confirm: Some(("here".into(), "10".into())),
            ..Ui::default()
        };
        let t = screen(&screen_with(vec![row], ui)).to_string();
        assert!(t.contains("Yes, cancel all 5 tasks"), "{t}");
    }

    #[test]
    fn rows_carry_their_marks() {
        let (queue, _) = parse_squeue(
            "1|1|N/A|RUNNING|None|node-12|1:00:00|N/A|0:10|4|8G|/home/u/proj|run\n\
             2|2|N/A|PENDING|Priority|||N/A|0:00|4|8G|/home/u/proj|wait\n",
        );
        let finished = parse_sacct(
            "3|COMPLETED|0:0|00:10:00|00:10:00|1|1G||1|2026-12-08T10:00:00|/home/u/proj|1|ok\n\
             4|OUT_OF_MEMORY|0:125|00:10:00|00:10:00|1|1G||1|2026-12-08T10:00:00|/home/u/proj|1|oom\n",
        )
        .jobs;
        let row = Row {
            id: "here".into(),
            name: "alpha".into(),
            kind: Kind::Slurm,
            jobs: Jobs {
                queue_ms: Some(1),
                queue,
                finished_ms: Some(1),
                finished,
                ..Jobs::default()
            },
            ..Row::default()
        };
        let t = screen(&screen_with(vec![row], Ui::default()));
        let mut marks = Vec::new();
        walk(&t, &mut |v| {
            if v["type"] == "list" {
                for i in v["items"].as_array().unwrap() {
                    assert_eq!(i["mono"], true);
                    marks.push((i["title"].as_str().unwrap().to_string(), i["state"].clone()));
                }
            }
        });
        assert_eq!(
            marks,
            vec![
                ("run".to_string(), json!("busy")),
                ("wait".to_string(), json!("idle")),
                ("ok".to_string(), json!("ok")),
                ("oom".to_string(), json!("bad")),
            ]
        );
    }

    /// Every node that holds state on screen, by its id path.
    fn stateful(v: &Value, path: &str, out: &mut Vec<String>) {
        let kind = v["type"].as_str().unwrap_or("");
        let here = match v["id"].as_str() {
            Some(id) => format!("{path}/{id}"),
            None => format!("{path}/?{kind}"),
        };
        let holds = matches!(kind, "form" | "list" | "signin")
            || kind == "section"
            || (kind == "card" && v["collapsible"] == true);
        if holds {
            assert!(v["id"].is_string(), "{here}: a {kind} without an id");
            out.push(here.clone());
        }
        if let Some(kids) = v["children"].as_array() {
            for k in kids {
                stateful(k, &here, out);
            }
        }
    }

    #[test]
    fn state_on_screen_follows_each_hpc_not_its_place() {
        let hpc = |id: &str, name: &str| Row {
            id: id.into(),
            name: name.into(),
            host: Some(name.into()),
            kind: Kind::Slurm,
            master: Some(Master::App),
            checked_ms: Some(1),
            project: "Account: lab-a".into(),
            jobs: Jobs {
                queue_ms: Some(1),
                queue: parse_squeue(
                    "1|1|N/A|RUNNING|None|node-1|1:00:00|N/A|0:10|4|8G|/home/u/proj|r\n",
                )
                .0,
                ..Jobs::default()
            },
            ..Row::default()
        };
        let ui = Ui {
            editing: Some(("b".into(), "project".into(), NOW)),
            adding: true,
            ..Ui::default()
        };
        let ids = |rows: Vec<Row>| {
            let t = screen(&screen_with(rows, ui.clone()));
            check(&t);
            let mut out = Vec::new();
            stateful(&t["root"], "", &mut out);
            out
        };
        let before = ids(vec![hpc("a", "alpha"), hpc("b", "gpu-cluster")]);
        // b's edit form and its open state keep b's ids after a is removed
        // and c added above it.
        let after = ids(vec![hpc("c", "lab-server"), hpc("b", "gpu-cluster")]);
        let of_b = |v: &[String]| -> Vec<String> {
            v.iter().filter(|p| p.contains("/hpc-b")).cloned().collect()
        };
        assert_eq!(of_b(&before), of_b(&after));
        assert!(of_b(&after)
            .iter()
            .any(|p| p.ends_with("/hpc-b/notes/project-edit")));
        assert!(of_b(&after)
            .iter()
            .any(|p| p.ends_with("/hpc-b/notes/about")));
        assert!(after.iter().any(|p| p.ends_with("/add/add")));
        assert!(after.iter().any(|p| p.ends_with("/hpc-b/jobs-both")));
        let reordered = ids(vec![hpc("b", "gpu-cluster"), hpc("c", "lab-server")]);
        assert_eq!(of_b(&reordered), of_b(&after));
    }

    #[test]
    fn new_finished_jobs_show_and_seen_ones_fold_behind_one_line() {
        let (queue, _) =
            parse_squeue("1|1|N/A|RUNNING|None|node-1|1:00:00|N/A|0:10|4|8G|/home/u/proj|run\n");
        let finished = parse_sacct(
            "5|COMPLETED|0:0|00:10:00|00:10:00|1|1G||1|2026-12-08T10:00:00|/home/u/proj|1|old-ok\n\
             6|FAILED|1:0|00:10:00|00:10:00|1|1G||1|2026-12-08T11:00:00|/home/u/proj|1|old-failed\n\
             7|OUT_OF_MEMORY|0:125|00:10:00|00:10:00|1|1G||1|2026-12-09T10:00:00|/home/u/proj|1|new-oom\n",
        )
        .jobs;
        let row = |seen: Option<Seen>, finished: Vec<FinishedJob>| Row {
            id: "here".into(),
            name: "alpha".into(),
            kind: Kind::Slurm,
            jobs: Jobs {
                queue_ms: Some(1),
                queue: queue.clone(),
                finished_ms: Some(1),
                finished,
                seen,
                ..Jobs::default()
            },
            ..Row::default()
        };
        // What a card's jobs read as: each list's rows, and each fold.
        let read = |r: Row| {
            let t = screen(&screen_with(vec![r], Ui::default()));
            check(&t);
            let c = &cards(&t)[0];
            let mut out = Vec::new();
            for k in c["children"].as_array().unwrap() {
                match k["type"].as_str().unwrap() {
                    "list" => out.push(format!(
                        "{}: {}",
                        k["id"].as_str().unwrap(),
                        k["items"]
                            .as_array()
                            .unwrap()
                            .iter()
                            .map(|i| i["title"].as_str().unwrap())
                            .collect::<Vec<_>>()
                            .join(", ")
                    )),
                    "section" if k["id"] == "finished-seen" => {
                        assert_eq!(k["collapsed"], true);
                        assert_eq!(k["level"], 2);
                        let rows = k["children"][0]["items"].as_array().unwrap().len();
                        out.push(format!("{} ({rows} inside)", k["title"].as_str().unwrap()));
                    }
                    _ => {}
                }
            }
            out
        };
        let two_seen = Seen {
            ids: vec!["5".into(), "6".into()],
            ..Seen::default()
        };
        // The new one (it failed) under the queue; the seen ones folded.
        assert_eq!(
            read(row(Some(two_seen), finished.clone())),
            [
                "jobs-both: run, new-oom",
                "Finished · 2 in the last two days · 1 failed (2 inside)"
            ]
        );
        // None new: the queue, then the one line.
        assert_eq!(
            read(row(None, finished.clone())),
            [
                "jobs-both: run",
                "Finished · 3 in the last two days · 2 failed (3 inside)"
            ]
        );
        // All new: no line.
        assert_eq!(
            read(row(Some(Seen::default()), finished.clone())),
            ["jobs-both: run, new-oom, old-failed, old-ok"]
        );
        // No finished jobs: no line.
        assert_eq!(read(row(Some(Seen::default()), vec![])), ["jobs-both: run"]);
        // What the glue keeps as drawn: the new ones only.
        let r = row(
            Some(Seen {
                ids: vec!["5".into()],
                ..Seen::default()
            }),
            finished,
        );
        let tree = screen(&screen_with(vec![r.clone()], Ui::default()));
        assert_eq!(drawn_new(&r, "/home/u/proj", &tree), ["7", "6"]);
        // A card drawn closed, or a job paged out of the first page, was
        // not drawn for anyone to see.
        let mut closed = tree.clone();
        walk_mut(&mut closed["root"], &mut |v| {
            if v["type"] == "card" {
                v["collapsed"] = json!(true);
            }
        });
        assert!(drawn_new(&r, "/home/u/proj", &closed).is_empty());
        let mut paged = tree.clone();
        walk_mut(&mut paged["root"], &mut |v| {
            if v["type"] == "list" {
                if let Some(items) = v["items"].as_array_mut() {
                    items.retain(|i| i["meta"] != "6");
                }
            }
        });
        assert_eq!(drawn_new(&r, "/home/u/proj", &paged), ["7"]);
    }

    #[test]
    fn running_then_waiting_then_newest_finished() {
        let (queue, _) = parse_squeue(
            "1|1|N/A|PENDING|Priority|||N/A|0:00|4|8G|/home/u/proj|w1\n\
             2|2|N/A|RUNNING|None|node-1|1:00:00|N/A|0:10|4|8G|/home/u/proj|r1\n\
             3|3|N/A|PENDING|QOSGrpCpuMinutesLimit_waiting_for_the_storage_quota_review_of_the_project|||N/A|0:00|4|8G|/home/u/proj|w2\n\
             4|4|N/A|RUNNING|None|node-2|1:00:00|N/A|0:10|4|8G|/home/u/proj|r2\n",
        );
        let finished = parse_sacct(
            "5|COMPLETED|0:0|00:10:00|00:10:00|1|1G||1|2026-12-08T10:00:00|/home/u/proj|1|old\n\
             6|FAILED|1:0|00:10:00|00:10:00|1|1G||1|2026-12-09T10:00:00|/home/u/proj|1|new\n",
        )
        .jobs;
        let row = Row {
            id: "here".into(),
            name: "alpha".into(),
            kind: Kind::Slurm,
            jobs: Jobs {
                queue_ms: Some(1),
                queue,
                finished_ms: Some(1),
                finished,
                ..Jobs::default()
            },
            ..Row::default()
        };
        let t = screen(&screen_with(vec![row], Ui::default()));
        let mut order = Vec::new();
        let mut lines = Vec::new();
        walk(&t, &mut |v| {
            if v["type"] == "list" {
                for i in v["items"].as_array().unwrap() {
                    order.push(i["title"].as_str().unwrap().to_string());
                    lines.push(i["subtitle"].as_str().unwrap().to_string());
                }
            }
        });
        assert_eq!(order, ["r1", "r2", "w1", "w2", "new", "old"]);
        assert_eq!(
            lines[3],
            "Waiting: at your account's compute-time allowance"
        );
    }

    /// The host's `ui/1` check (screens.rs at the pinned API): each known
    /// node's required props, action names, list sizes, depth, a card's
    /// head buttons and menu rows.
    fn host_check(v: &Value, at: &str, depth: usize, problems: &mut Vec<String>) {
        assert!(depth <= 64, "{at}: too deep");
        let kind = v["type"]
            .as_str()
            .unwrap_or_else(|| panic!("{at}: no type"));
        let need: &[(&str, bool)] = match kind {
            "stack" | "row" | "grid" | "card" | "divider" | "progress" => &[],
            "section" => &[("title", true)],
            "text" | "heading" | "markdown" | "code" | "badge" | "callout" | "status" | "link" => {
                &[("text", true)]
            }
            "empty" => &[("title", true)],
            "list" => &[("items", false)],
            "button" => &[("label", true), ("action", true)],
            "textfield" => &[("label", true), ("name", true)],
            "form" => &[("action", true)],
            "keyvalue" => &[("items", false)],
            "signin" => &[("job", true)],
            other => panic!("{at}: unexpected node {other}"),
        };
        for (prop, string) in need {
            let ok = if *string {
                v[*prop].as_str().is_some_and(|s| !s.trim().is_empty())
            } else {
                v[*prop].is_array()
            };
            if !ok {
                problems.push(format!("{at}: a {kind} needs {prop}"));
            }
        }
        let name_ok = |a: &str| {
            !a.is_empty()
                && a.len() <= 64
                && !a.starts_with('.')
                && a.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"_-.".contains(&b))
        };
        if let Some(a) = v.get("action").and_then(Value::as_str) {
            if !name_ok(a) {
                problems.push(format!("{at}: action {a:?}"));
            }
        }
        for c in v["children"].as_array().into_iter().flatten() {
            host_check(c, &format!("{at}.c"), depth + 1, problems);
        }
        if kind == "list" {
            let items = v["items"].as_array().unwrap();
            assert!(items.len() <= 200, "{at}: {} rows", items.len());
            for item in items {
                if !item["title"].is_string() {
                    problems.push(format!("{at}: a list item has a title"));
                }
                if let Some(s) = item.get("state") {
                    assert!(
                        ["busy", "idle", "warn", "ok", "bad"].contains(&s.as_str().unwrap()),
                        "{at}: state {s}"
                    );
                }
                for a in item["actions"].as_array().into_iter().flatten() {
                    host_check(a, &format!("{at}.a"), depth + 1, problems);
                }
            }
            if let Some(m) = v.get("more") {
                assert!(
                    m["query"].is_string() && m["args"].is_object(),
                    "{at}: more"
                );
            }
        }
        if kind == "card" {
            for a in v["actions"].as_array().into_iter().flatten() {
                host_check(a, &format!("{at}.actions"), depth + 1, problems);
            }
            for row in v["menu"].as_array().into_iter().flatten() {
                if !row["label"].as_str().is_some_and(|l| !l.trim().is_empty()) {
                    problems.push(format!("{at}.menu: a menu row has a label"));
                }
                if !row["action"].as_str().is_some_and(name_ok) {
                    problems.push(format!("{at}.menu: action"));
                }
            }
            for b in v["badges"].as_array().into_iter().flatten() {
                assert!(b["text"].is_string(), "{at}: badge");
            }
            if let Some(st) = v.get("status") {
                assert!(st["text"].is_string(), "{at}: status");
            }
        }
        // Ids keep a node's state on screen; a repeated one among
        // siblings falls back to place, so it must not happen.
        if let Some(kids) = v["children"].as_array() {
            let mut seen = std::collections::BTreeSet::new();
            for k in kids {
                if let Some(id) = k.get("id") {
                    let id = id
                        .as_str()
                        .unwrap_or_else(|| panic!("{at}: id not a string"));
                    assert!(seen.insert(id.to_string()), "{at}: id {id} twice");
                }
            }
        }
        if kind == "form" {
            if let Some(c) = v.get("cancel") {
                assert!(
                    c["label"].as_str().is_some_and(|l| !l.is_empty()),
                    "{at}: cancel"
                );
                if !c["action"].as_str().is_some_and(name_ok) {
                    problems.push(format!("{at}.cancel: action"));
                }
            }
        }
        if kind == "signin" {
            host_check(&v["fallback"], &format!("{at}.f"), depth + 1, problems);
        }
        if kind == "callout" {
            for a in v["actions"].as_array().into_iter().flatten() {
                host_check(a, &format!("{at}.a"), depth + 1, problems);
            }
        }
    }

    fn nodes(t: &Value) -> usize {
        let mut n = 0;
        walk(t, &mut |v| {
            if v.get("type").and_then(Value::as_str).is_some() {
                n += 1;
            }
        });
        n
    }

    fn check(t: &Value) {
        assert_eq!(t["ui"], "1");
        let mut problems = Vec::new();
        host_check(&t["root"], "root", 0, &mut problems);
        assert!(problems.is_empty(), "{problems:#?}");
        // Every node that holds state on screen has an id.
        stateful(&t["root"], "", &mut Vec::new());
        let text = t.to_string();
        assert!(text.len() < 256 << 10, "{} bytes", text.len());
        assert!(nodes(t) < 5000, "{} nodes", nodes(t));
        // The word is never said; ssh's own option name in a command to
        // copy is code, not words.
        let words = text.replace("RemoteCommand=none", "");
        assert!(!words.to_lowercase().contains("remote"), "{text}");
    }

    #[test]
    fn every_state_passes_the_hosts_check() {
        let (queue, _) = parse_squeue(
            "1|1|N/A|RUNNING|None|node-12|1:00:00|N/A|0:10|4|8G|/home/u/proj/a|mine\n\
             2|2|N/A|PENDING|Priority|||N/A|0:00|4|8G|/home/u/elsewhere|theirs\n\
             10_1|10|1|RUNNING|None|node-3|1:00|N/A|0:10|1|1G|/home/u/proj|arr\n\
             10_[2-5]|10|2-5|PENDING|JobArrayTaskLimit|||N/A|0:00|1|1G|/home/u/proj|arr\n",
        );
        let finished = parse_sacct(
            "3|FAILED|1:0|00:05:00|00:04:00|1|4000M|900M|1|2026-12-08T10:00:00|/home/u/proj|1|done\n",
        )
        .jobs;
        let mut logs = BTreeMap::new();
        logs.insert("1".to_string(), found("/home/u/proj/a/slurm-1.out", false));
        logs.insert("2".to_string(), found("/scratch/u/slurm-2.out", false));
        logs.insert("3".to_string(), found("", false));
        logs.insert("10".to_string(), found("/home/u/proj/slurm-10_*.out", true));
        let jobs = Jobs {
            queue_ms: Some(NOW - 1),
            queue,
            finished_ms: Some(NOW - 1),
            finished,
            problem: Some("Slurm did not answer as expected.".into()),
            detail: Some("squeue: something odd".into()),
            ..Jobs::default()
        };
        let mut rows = vec![Row {
            id: "here".into(),
            name: "alpha".into(),
            kind: Kind::Slurm,
            jobs: jobs.clone(),
            logs: logs.clone(),
            about: About {
                text: "Scratch is purged after 90 days.".into(),
                read_ms: Some(1),
                locked: Some("The note there is not plain UTF-8 text.".into()),
                ..About::default()
            },
            project: "- 2026-12-09: runs go to /scratch/u/proj".into(),
            problem: Some("a problem".into()),
            detail: Some("a detail".into()),
            ..Row::default()
        }];
        let states = [
            (Some(Master::Own), None, false),
            (Some(Master::User), None, false),
            (Some(Master::App), None, true),
            (None, Some(Connecting::Running), false),
            (
                None,
                Some(Connecting::SignIn("it needs your password.".into())),
                false,
            ),
            (
                None,
                Some(Connecting::Failed("Host key verification failed.".into())),
                false,
            ),
            (None, None, false),
        ];
        for (i, (master, connecting, unreadable)) in states.into_iter().enumerate() {
            rows.push(Row {
                id: format!("h{i}"),
                name: format!("node-{i}"),
                host: Some(format!("node-{i}")),
                kind: if i % 2 == 0 {
                    Kind::Slurm
                } else {
                    Kind::Server
                },
                master,
                unreadable,
                checked_ms: (i != 6).then_some(1),
                connect_job: matches!(connecting, Some(Connecting::Running))
                    .then(|| "job-7".to_string()),
                connecting,
                jobs: if i % 2 == 0 {
                    jobs.clone()
                } else {
                    Jobs::default()
                },
                logs: logs.clone(),
                terminal: crate::ssh::terminal_command(&format!("node-{i}")),
                ..Row::default()
            });
        }
        rows.push(Row {
            id: "off".into(),
            name: "gpu-cluster".into(),
            host: Some("gpu-cluster".into()),
            kind: Kind::Slurm,
            master: Some(Master::Own),
            checked_ms: Some(1),
            jobs: Jobs {
                queue_ms: Some(1),
                finished_ms: Some(1),
                accounting_off: true,
                ..Jobs::default()
            },
            ..Row::default()
        });
        let ids: Vec<String> = rows.iter().map(|r| r.id.clone()).collect();
        for open in ids {
            for ui in [
                Ui::default(),
                Ui {
                    adding: true,
                    add_error: Some("That is not a host name.".into()),
                    confirm: Some((open.clone(), "1".into())),
                    confirm_remove: Some(open.clone()),
                    message: Some("Connected to node-0.".into()),
                    editing: Some((open.clone(), "about".into(), NOW)),
                    logs_open: BTreeMap::new(),
                },
            ] {
                for busy in [false, true] {
                    let mut s = screen_with(rows.clone(), ui.clone());
                    s.busy = busy;
                    s.requests = vec![
                        Request {
                            id: 1,
                            ask: Ask::Add {
                                host: "gpu-cluster".into(),
                                name: "GPU".into(),
                            },
                            why: String::new(),
                            at_ms: 0,
                        },
                        Request {
                            id: 2,
                            ask: Ask::Connect { hpc: "h6".into() },
                            why: "to read the logs".into(),
                            at_ms: 0,
                        },
                    ];
                    check(&screen(&s));
                }
            }
        }
        check(&screen(&screen_with(vec![], Ui::default())));
    }

    #[test]
    fn several_heavy_hpcs_stay_within_the_hosts_limits() {
        // Sixteen HPCs, each with 500 running or waiting jobs, 500 finished
        // ones and two full notes: the view still draws, every card open.
        let mut q = String::new();
        let mut f = String::new();
        for i in 0..500 {
            q.push_str(&format!(
                "{i}|{i}|N/A|PENDING|Resources|||N/A|0:00|4|8G|/home/u/proj|job-with-a-long-name-{i}\n"
            ));
            f.push_str(&format!(
                "{}|COMPLETED|0:0|00:10:00|00:10:00|1|1G||1|2026-12-08T10:00:00|/home/u/other|1|finished-job-with-a-long-name-{i}\n",
                5000 + i
            ));
        }
        let (queue, _) = parse_squeue(&q);
        let finished = parse_sacct(&f).jobs;
        assert_eq!((queue.len(), finished.len()), (500, 500));
        let heavy = |i: usize| Row {
            id: if i == 0 {
                "here".into()
            } else {
                format!("h{i}")
            },
            name: format!("node-{i}"),
            host: (i > 0).then(|| format!("node-{i}")),
            kind: Kind::Slurm,
            master: (i > 0).then_some(Master::Own),
            checked_ms: Some(1),
            jobs: Jobs {
                queue_ms: Some(1),
                queue: queue.clone(),
                finished_ms: Some(1),
                finished: finished.clone(),
                // Every other one has all 500 new; the rest all seen.
                seen: (i % 2 == 1).then(Seen::default),
                ..Jobs::default()
            },
            about: About {
                text: "x\n".repeat(16 << 10),
                read_ms: Some(1),
                ..About::default()
            },
            project: "y".repeat(32 << 10),
            ..Row::default()
        };
        for n in [1, 2, 16] {
            let rows: Vec<Row> = (0..n).map(heavy).collect();
            for editing in [None, Some(("here".to_string(), "about".to_string(), NOW))] {
                let ui = Ui {
                    editing,
                    ..Ui::default()
                };
                let s = screen_with(rows.clone(), ui);
                let t = screen(&s);
                check(&t);
                let open = cards(&t).iter().filter(|c| c["collapsed"] == false).count();
                assert_eq!(open, n, "own and connected with jobs open");
                // The rest pages in, a page at a time, to the end.
                let mut lists = vec![("here", "queue", 500), ("here", "other", 500)];
                if n == 16 {
                    lists.extend([("h1", "finished", 500), ("h2", "seen", 500)]);
                }
                for (hpc, list, total) in lists {
                    let mut from = 0;
                    let mut seen = 0;
                    loop {
                        let p = page(&s, &json!({"hpc": hpc, "list": list, "from": from}));
                        seen += p["items"].as_array().unwrap().len();
                        match p.get("more") {
                            Some(m) => from = m["args"]["from"].as_u64().unwrap() as usize,
                            None => break,
                        }
                    }
                    assert_eq!(seen, total, "{list}");
                }
            }
        }
        // Every card with a log open, both files full of what JSON escapes
        // and of backticks: the view is still drawn.
        let nasty: String = (0..100)
            .map(|_| "\"\\`\u{1}".repeat(500))
            .collect::<Vec<_>>()
            .join("\n");
        let file = |p: &str| crate::logs::TailFile {
            path: p.into(),
            what: What::Text,
            text: nasty.clone(),
            size: 5_000_000,
            cut: true,
        };
        for n in [1, 2, 16] {
            let rows: Vec<Row> = (0..n)
                .map(|i| {
                    let mut r = heavy(i);
                    r.log_open = Some("0".into());
                    r.logs.insert(
                        "0".into(),
                        Found {
                            path: "/home/u/proj/a.out".into(),
                            err: "/home/u/proj/a.err".into(),
                            ..Found::default()
                        },
                    );
                    r.tails.insert(
                        "0".into(),
                        crate::logs::Tail {
                            at: 1,
                            files: vec![file("/home/u/proj/a.out"), file("/home/u/proj/a.err")],
                            problem: None,
                        },
                    );
                    r
                })
                .collect();
            let t = screen(&screen_with(rows, Ui::default()));
            check(&t);
            assert!(t.to_string().contains("log-0"), "the log is drawn");
        }
        let rows: Vec<Row> = (0..2).map(heavy).collect();
        let t = screen(&screen_with(rows, Ui::default()));
        let mut lists = Vec::new();
        walk(&t, &mut |v| {
            if v["type"] == "list" {
                lists.push((
                    v["label"].as_str().unwrap_or("").to_string(),
                    v["items"].as_array().unwrap().len(),
                    v.get("more").is_some(),
                ));
            }
        });
        let labels: Vec<(String, usize, bool)> = vec![
            (
                "Slurm jobs · as of Jan 1, 12:00 am UTC".into(),
                QUEUE_FIRST,
                true,
            ),
            (String::new(), OTHER_FIRST, true),
            (
                "Slurm jobs · as of Jan 1, 12:00 am UTC".into(),
                QUEUE_FIRST,
                true,
            ),
            ("Finished · 500 new".into(), FINISHED_FIRST, true),
        ];
        assert_eq!(lists, labels);
        let rows: Vec<Row> = (0..3).map(heavy).collect();
        let t = screen(&screen_with(rows, Ui::default()));
        assert!(t
            .to_string()
            .contains("Finished · 500 in the last two days"));
        // A long note shows its head; the rest is one quiet line away.
        let text = t.to_string();
        assert!(text.contains("more lines"), "{}", &text[..2000]);
    }

    #[test]
    fn long_notes_show_a_head_and_the_rest_behind_a_line() {
        let long: String = (0..400)
            .map(|i| format!("Line {i} of the note.\n"))
            .collect();
        let (head, rest) = note_parts(&long, NOTE_LINES, NOTE_HEAD);
        assert_eq!(head.lines().count(), NOTE_LINES);
        let (rest, n) = rest.unwrap();
        assert_eq!(n, 400 - NOTE_LINES);
        assert!(rest.starts_with(&format!("Line {NOTE_LINES} ")));
        // One line of 20,000 characters: cut at a word, never mid-word.
        let line = "word ".repeat(4000);
        let (head, rest) = note_parts(&line, NOTE_LINES, NOTE_HEAD);
        assert!(
            head.len() <= NOTE_HEAD + 4 && head.ends_with("word …"),
            "{head}"
        );
        assert!(rest.unwrap().0.starts_with("… word"));
        // Never inside a code fence or an inline code span.
        let fenced = format!("Run it:\n```\n{}```\nafter", "x\n".repeat(30));
        let (head, rest) = note_parts(&fenced, NOTE_LINES, NOTE_HEAD);
        assert!(head.ends_with("```") && !open_fence(&head));
        assert!(rest.unwrap().0.starts_with("```\n"));
        let ticks = format!("{} `a b c d` tail", "w ".repeat(598));
        let cut = word_cut(&ticks, NOTE_HEAD);
        assert_eq!(ticks[..cut].matches('`').count() % 2, 0);
        // In the view: 16 HPCs with full notes keep each card short.
        let row = |i: usize| Row {
            id: format!("h{i}"),
            name: format!("node-{i}"),
            host: Some(format!("node-{i}")),
            checked_ms: Some(1),
            about: About {
                text: long.clone(),
                read_ms: Some(1),
                ..About::default()
            },
            project: line.clone(),
            ..Row::default()
        };
        let t = screen(&screen_with((0..16).map(row).collect(), Ui::default()));
        check(&t);
        assert!(t.to_string().contains("390 more lines"));
        assert!(t.to_string().contains("The rest of this line"));
        assert!(t.to_string().contains("The rest is in Edit."));
    }

    #[test]
    fn long_names_and_lines_end_in_an_ellipsis() {
        let name = "n".repeat(60);
        let (queue, _) = parse_squeue(&format!(
            "1|1|N/A|PENDING|{}|||N/A|0:00|4|8G|/home/u/proj|{name}\n",
            "R".repeat(300)
        ));
        let row = Row {
            id: "here".into(),
            name: "x".repeat(80),
            kind: Kind::Slurm,
            jobs: Jobs {
                queue_ms: Some(1),
                queue,
                ..Jobs::default()
            },
            ..Row::default()
        };
        let t = screen(&screen_with(vec![row], Ui::default()));
        let c = &cards(&t)[0];
        assert_eq!(c["title"].as_str().unwrap().chars().count(), NAME_MAX);
        let mut item = Value::Null;
        walk(&t, &mut |v| {
            if v["type"] == "list" {
                item = v["items"][0].clone();
            }
        });
        assert!(item["title"].as_str().unwrap().ends_with('…'));
        assert!(item["subtitle"].as_str().unwrap().chars().count() <= LINE_MAX);
    }

    #[test]
    fn requests_show_on_top_with_the_name_asked_for() {
        let mut s = screen_with(vec![], Ui::default());
        s.requests = vec![Request {
            id: 1,
            ask: Ask::Add {
                host: "gpu-cluster".into(),
                name: "GPU nodes".into(),
            },
            why: "the A100 nodes".into(),
            at_ms: 0,
        }];
        let t = screen(&s);
        assert_eq!(t["root"]["children"][1]["type"], "callout");
        assert!(t
            .to_string()
            .contains("An agent asks to add gpu-cluster as “GPU nodes”"));
    }
}
