//! The HPC view as a `ui/1` tree, built from what is known (never waiting
//! on anything). Pure: the glue gathers a [`Screen`] and this draws it, so
//! the tree's shape and limits are tested natively.
//!
//! Its budget: one HPC is open at a time (its notes and jobs); the others
//! show only their state and controls. Lists start at [`PAGE`] rows and grow
//! by a page on "Show more", up to the host's 200. So any number of busy
//! HPCs stays far under the host's 256 KiB and 5,000 nodes.
//!
//! Times are clock times ("as of 2:20 pm"), never ages: an open view is
//! not redrawn just because time passed.

use std::collections::BTreeMap;

use serde_json::{json, Value};

use crate::model::{Ask, Connecting, Found, Jobs, Kind, Request, Ui};
use crate::notes::About;
use crate::slurm::{finished_line, inside, status_line, FinishedJob, QueueJob};
use crate::ssh::Master;
use crate::util::{clock, stamp};

/// Rows a list shows at first, and per "Show more".
pub const PAGE: usize = 50;
/// The host's limit for one list.
const ROWS_MAX: usize = 200;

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
}

pub struct Screen {
    pub rows: Vec<Row>,
    pub requests: Vec<Request>,
    pub ui: Ui,
    pub now: u64,
    pub workspace: String,
    pub busy: bool,
}

fn text(t: &str) -> Value {
    json!({"type": "text", "text": t})
}

fn quiet(t: &str) -> Value {
    json!({"type": "text", "text": t, "size": "small", "tone": "neutral"})
}

fn warn(t: &str) -> Value {
    json!({"type": "text", "text": t, "tone": "warn", "size": "small"})
}

/// A button at its own width (a stack would stretch it across the view).
fn alone(b: Value) -> Value {
    json!({"type": "row", "children": [b]})
}

fn button(label: &str, action: &str, payload: Value) -> Value {
    json!({"type": "button", "label": label, "action": action, "payload": payload})
}

/// The state words of a row: `connected`, `not connected`, `this project
/// runs here`.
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

fn title(row: &Row) -> String {
    let mut parts = vec![row.name.clone()];
    if !row.kind.words().is_empty() {
        parts.push(row.kind.words().to_string());
    }
    parts.push(state_words(row).to_string());
    parts.join(" · ")
}

/// The id of the HPC whose notes and jobs show: the one chosen, else the
/// one this project runs on, else the first connected, else the first.
pub fn open_id(rows: &[Row], ui: &Ui) -> Option<String> {
    if let Some(id) = &ui.open {
        if rows.iter().any(|r| &r.id == id) {
            return Some(id.clone());
        }
    }
    rows.iter()
        .find(|r| r.own())
        .or_else(|| rows.iter().find(|r| r.master.is_some()))
        .or_else(|| rows.first())
        .map(|r| r.id.clone())
}

fn controls(row: &Row, ui: &Ui) -> Value {
    let p = json!({"hpc": row.id});
    // The state is in the section's title; the row holds what to do.
    let mut left = Vec::new();
    let mut right = Vec::new();
    if !row.own() {
        match (&row.connecting, row.master) {
            (Some(Connecting::Running), _) => {
                left.push(json!({"type": "status", "text": "Signing in…", "state": "busy"}));
                left.push(button("Cancel", "connect-stop", p.clone()));
            }
            (_, Some(Master::Own)) => left.push(button("Disconnect", "disconnect", p.clone())),
            (_, Some(_)) => left.push(quiet("opened elsewhere")),
            (_, None) => left.push(
                json!({"type": "button", "label": "Connect", "action": "connect",
                "payload": p, "tone": "accent"}),
            ),
        }
        if ui.confirm_remove.as_deref() == Some(row.id.as_str()) {
            right.push(quiet("Remove from this project?"));
            right.push(
                json!({"type": "button", "label": "Remove", "action": "remove",
                "payload": p, "tone": "bad"}),
            );
            right.push(button("Keep", "remove-keep", json!({})));
        } else {
            right.push(json!({"type": "button", "label": "Remove",
                "action": "remove-ask", "payload": p, "title": "Removes it from this project; nothing on the HPC changes."}));
        }
    }
    let mut children = vec![json!({"type": "row", "gap": "small", "children": left})];
    children.extend(right);
    json!({"type": "row", "align": "between", "children": children})
}

/// Signing in from a terminal: the same connection, opened where the
/// user types. The `signin` node's fallback, and the way out when a
/// sign-in here did not finish.
fn terminal_way(row: &Row) -> Value {
    json!({"type": "stack", "gap": "small", "children": [
        quiet("Or sign in from a terminal, then Check again:"),
        {"type": "code", "text": row.terminal, "language": "sh"},
        {"type": "row", "gap": "small", "children": [
            button("Copy", "copy", json!({"text": row.terminal})),
            button("Check again", "check", json!({"hpc": row.id})),
        ]},
    ]})
}

fn connect_help(row: &Row) -> Option<Value> {
    let p = json!({"hpc": row.id});
    match &row.connecting {
        // ssh's question (a password, a code, a host key) shows here while
        // it asks; the answer goes to ssh only.
        Some(Connecting::Running) => row.connect_job.as_ref().map(|job| {
            json!({"type": "signin", "job": job,
                "label": format!("Sign in to {}", row.name),
                "fallback": terminal_way(row)})
        }),
        Some(Connecting::SignIn(why)) => Some(json!({
        "type": "stack", "gap": "small", "children": [
            {"type": "callout", "tone": "warn", "text": why, "actions": [
                {"type": "button", "label": "Connect again", "action": "connect",
                 "payload": p, "tone": "accent"},
            ]},
            {"type": "section", "title": "Sign in from a terminal", "collapsed": true,
             "children": [terminal_way(row)]},
        ]})),
        Some(Connecting::Failed(why)) => Some(json!({
            "type": "callout", "tone": "bad", "text": why,
            "actions": [button("Check again", "check", p)]})),
        _ => None,
    }
}

/// A note as markdown that keeps its lines: a plain line after an agent's
/// `- ` line would otherwise join that list item (a lazy continuation).
pub fn shown_markdown(text: &str) -> String {
    let mut out = String::new();
    let mut in_list = false;
    for line in text.lines() {
        let item = line.trim_start().starts_with("- ") || line.trim_start().starts_with("* ");
        if in_list && !item && !line.trim().is_empty() {
            out.push('\n');
        }
        out.push_str(line);
        out.push('\n');
        in_list = item;
    }
    out.trim_end().to_string()
}

/// One note: read-only with Edit, or a form while it is edited (the host
/// keeps a field's typed text when the view is drawn again).
fn note(row: &Row, ui: &Ui, which: &str, label: &str, value: &str, placeholder: &str) -> Value {
    let p = json!({"hpc": row.id, "note": which});
    let editing = ui
        .editing
        .as_ref()
        .is_some_and(|(h, n, _)| h == &row.id && n == which);
    if editing {
        let action = if which == "about" {
            "save-about"
        } else {
            "save-project"
        };
        return json!({"type": "stack", "gap": "small", "children": [
            {"type": "form", "action": action, "payload": {"hpc": row.id}, "submit": "Save", "children": [
                {"type": "textfield", "label": label, "name": "text", "multiline": true,
                 "value": value, "placeholder": placeholder},
            ]},
            alone(button("Cancel", "edit-cancel", json!({}))),
        ]});
    }
    let body = if value.trim().is_empty() {
        quiet(placeholder)
    } else {
        json!({"type": "markdown", "text": shown_markdown(value)})
    };
    json!({"type": "stack", "gap": "small", "children": [
        {"type": "row", "align": "between", "children": [
            {"type": "heading", "text": label, "level": 4},
            button("Edit", "edit", p),
        ]},
        body,
    ]})
}

fn notes(row: &Row, ui: &Ui, now: u64) -> Vec<Value> {
    let mut about_note = if row.own() {
        "Shared by every project that uses this cluster".to_string()
    } else {
        format!("Shared by every project that uses {}", row.name)
    };
    match row.about.read_ms {
        Some(t) => about_note.push_str(&format!(" · as of {}", row.clock(now, t))),
        None if !row.readable() => about_note.push_str(" · not read yet"),
        None => {}
    }
    if row.about.waiting() && row.about.locked.is_none() {
        about_note.push_str(if row.readable() {
            " · saving"
        } else {
            " · your changes are kept here until it is connected"
        });
    }
    let mut out = vec![
        note(
            row,
            ui,
            "about",
            "About this HPC",
            &row.about.shown(),
            "What compute is there, which accounts, the rules, how to copy data to and from it.",
        ),
        quiet(&about_note),
    ];
    for problem in [&row.about.locked, &row.about.problem]
        .into_iter()
        .flatten()
    {
        out.push(warn(problem));
    }
    out.push(note(
        row,
        ui,
        "project",
        "In this project",
        &row.project,
        "Which account this work charges, where its inputs and results go.",
    ));
    out
}

/// The log of a job, when there is one to show or one can be looked up
/// now (looking up needs Slurm, so a closed connection offers none).
fn log_button(row: &Row, id: &str, workspace: &str) -> Option<Value> {
    Some(match row.logs.get(id) {
        Some(f) if f.path.is_empty() => quiet("no log known"),
        Some(f) if f.guess => json!({"type": "button", "label": "Copy likely log path",
            "action": "copy", "payload": {"text": f.path},
            "title": format!("A guess: Slurm no longer knows this job. {}", f.path)}),
        Some(f) if row.own() && inside(&f.path, workspace) => {
            let rel = f.path[workspace.trim_end_matches('/').len()..].trim_start_matches('/');
            json!({"type": "button", "label": "Log", "action": "open-file", "payload": {"file": rel}})
        }
        Some(f) => json!({"type": "button", "label": "Copy log path", "action": "copy",
            "payload": {"text": f.path}, "title": f.path}),
        None if row.readable() => button("Log", "log", json!({"hpc": row.id, "job": id})),
        None => return None,
    })
}

fn array_tasks(j: &QueueJob) -> Option<u64> {
    j.array.as_ref().map(|a| a.running + a.waiting + a.other)
}

fn queue_item(row: &Row, j: &QueueJob, s: &Screen) -> Value {
    let mut actions: Vec<Value> = log_button(row, &j.id, &s.workspace).into_iter().collect();
    if row.readable() {
        if s.ui.confirm.as_ref() == Some(&(row.id.clone(), j.id.clone())) {
            let label = match array_tasks(j) {
                Some(n) => format!("Yes, cancel all {n} tasks"),
                None => "Yes, cancel it".to_string(),
            };
            actions.push(json!({"type": "button", "label": label, "action": "cancel",
                "payload": {"hpc": row.id, "job": j.id}, "tone": "bad"}));
            actions.push(button("Keep", "cancel-keep", json!({})));
        } else {
            let title = if array_tasks(j).is_some() {
                "Cancels every task of this array"
            } else {
                "Asks first"
            };
            actions.push(
                json!({"type": "button", "label": "Cancel", "action": "cancel-ask",
                "payload": {"hpc": row.id, "job": j.id}, "title": title}),
            );
        }
    }
    let name = if j.name.is_empty() { "job" } else { &j.name };
    json!({"title": format!("{name} · {}", j.id), "subtitle": status_line(j, &row.today(s.now)), "actions": actions})
}

fn finished_item(row: &Row, j: &FinishedJob, s: &Screen) -> Value {
    let name = if j.name.is_empty() { "job" } else { &j.name };
    json!({"title": format!("{name} · {}", j.id), "subtitle": finished_line(j),
        "actions": log_button(row, &j.id, &s.workspace).into_iter().collect::<Vec<_>>()})
}

/// How many rows a list of the open HPC shows now.
fn shown_rows(ui: &Ui) -> usize {
    PAGE.saturating_mul((ui.more as usize).saturating_add(1))
        .min(ROWS_MAX)
}

fn list(items: Vec<Value>, limit: usize, row: &Row) -> Value {
    let n = items.len();
    let mut items = items;
    items.truncate(limit);
    let mut out = vec![json!({"type": "list", "items": items})];
    if n > limit {
        let more = n - limit;
        if limit < ROWS_MAX {
            out.push(json!({"type": "row", "gap": "small", "children": [
                quiet(&format!("{more} more")),
                button("Show more", "more", json!({"hpc": row.id})),
            ]}));
        } else {
            out.push(quiet(&format!(
                "and {more} more (slurm_jobs gives agents the rest)"
            )));
        }
    }
    json!({"type": "stack", "gap": "small", "children": out})
}

fn jobs(row: &Row, s: &Screen) -> Vec<Value> {
    let j = &row.jobs;
    let mut out = vec![json!({"type": "heading", "text": "Slurm jobs", "level": 3})];
    match j.queue_ms {
        Some(t) if row.readable() => out.push(quiet(&format!("As of {}", row.clock(s.now, t)))),
        Some(t) => out.push(quiet(&format!(
            "As of {}; connect to see them now",
            row.clock(s.now, t)
        ))),
        None if row.readable() => out.push(quiet("Reading…")),
        None => {
            out.push(quiet("Connect to see its jobs."));
            return out;
        }
    }
    if let Some(p) = &j.problem {
        out.push(warn(p));
    }
    if let Some(d) = &j.detail {
        out.push(quiet(d));
    }
    let limit = shown_rows(&s.ui);
    let mine = |dir: &str| !row.own() || inside(dir, &s.workspace);
    let (q_here, q_other): (Vec<&QueueJob>, Vec<&QueueJob>) =
        j.queue.iter().partition(|q| mine(&q.workdir));
    let (f_here, f_other): (Vec<&FinishedJob>, Vec<&FinishedJob>) =
        j.finished.iter().partition(|f| mine(&f.workdir));
    let body = |queue: &[&QueueJob], finished: &[&FinishedJob], out: &mut Vec<Value>| {
        if queue.is_empty() {
            out.push(quiet("Nothing running or waiting."));
        } else {
            out.push(list(
                queue.iter().map(|q| queue_item(row, q, s)).collect(),
                limit,
                row,
            ));
        }
        if !finished.is_empty() {
            out.push(text("Finished"));
            out.push(list(
                finished.iter().map(|f| finished_item(row, f, s)).collect(),
                limit,
                row,
            ));
        }
    };
    body(&q_here, &f_here, &mut out);
    if j.accounting_off {
        out.push(quiet("This cluster keeps no record of finished jobs."));
    }
    let others = q_other.len() + f_other.len();
    if others > 0 {
        let mut inner = Vec::new();
        body(&q_other, &f_other, &mut inner);
        out.push(json!({"type": "section", "collapsed": true,
            "title": format!("Your other jobs ({others})"), "children": inner}));
    }
    out
}

fn row_section(row: &Row, s: &Screen, open: bool) -> Value {
    let mut children = Vec::new();
    if !row.own() {
        children.push(controls(row, &s.ui));
    }
    if let Some(help) = connect_help(row) {
        children.push(help);
    }
    if let Some(p) = &row.problem {
        children.push(warn(p));
    }
    if let Some(d) = &row.detail {
        children.push(quiet(d));
    }
    if open {
        children.extend(notes(row, &s.ui, s.now));
        if row.own() || row.kind == Kind::Slurm {
            children.extend(jobs(row, s));
        }
    } else {
        let label = if row.own() || row.kind == Kind::Slurm {
            "Show notes and jobs"
        } else {
            "Show notes"
        };
        children.push(button(label, "open", json!({"hpc": row.id})));
    }
    json!({"type": "section", "title": title(row), "collapsed": !open, "children": children})
}

fn request_callout(r: &Request, rows: &[Row]) -> Value {
    let p = json!({"request": r.id});
    let (title, mut body) = match &r.ask {
        Ask::Add { host, name } => {
            let shown = crate::model::clean_name(name, host);
            let title = if shown == crate::model::default_name(host) {
                format!("An agent asks to add {host}")
            } else {
                format!("An agent asks to add {host} as “{shown}”")
            };
            (
                title,
                "Agents in this project may use this HPC, through your connection when it is open."
                    .to_string(),
            )
        }
        Ask::Connect { hpc } => {
            let name = rows
                .iter()
                .find(|row| &row.id == hpc)
                .map_or(hpc.as_str(), |row| row.name.as_str());
            (
                format!("An agent asks to connect {name}"),
                "You sign in yourself; the agent never sees a password.".to_string(),
            )
        }
    };
    if !r.why.is_empty() {
        body = format!("“{}” — {body}", r.why);
    }
    json!({"type": "callout", "tone": "accent", "title": title, "text": body, "actions": [
        {"type": "button", "label": "Accept", "action": "accept", "payload": p, "tone": "accent"},
        button("Decline", "decline", p),
    ]})
}

fn add_form(ui: &Ui) -> Value {
    let mut children = vec![
        json!({"type": "form", "action": "add", "submit": "Add", "children": [
            {"type": "textfield", "label": "Host", "name": "host",
             "placeholder": "An alias from your ssh config, or user@host"},
            {"type": "textfield", "label": "Name (optional)", "name": "name"},
        ]}),
        quiet("Agents in this project may use this HPC, through your connection when it is open. Adding it installs and contacts nothing."),
    ];
    if let Some(e) = &ui.add_error {
        children.push(json!({"type": "text", "text": e, "tone": "bad", "size": "small"}));
    }
    children.push(alone(button("Cancel", "add-close", json!({}))));
    json!({"type": "card", "title": "Add an HPC", "children": children})
}

/// The whole view.
pub fn screen(s: &Screen) -> Value {
    let mut root = Vec::new();
    for r in &s.requests {
        root.push(request_callout(r, &s.rows));
    }
    if let Some(m) = &s.ui.message {
        root.push(json!({"type": "callout", "text": m, "tone": "neutral",
            "actions": [button("OK", "dismiss", json!({}))]}));
    }
    if s.rows.is_empty() && !s.ui.adding {
        root.push(json!({"type": "empty", "title": "No HPCs in this project",
            "text": "Add the clusters and servers this project may use for compute; its agents get their notes.",
            "action": {"label": "Add an HPC…", "action": "add-open", "payload": {}}}));
        return crate::ui_tree(root);
    }
    if !s.rows.is_empty() {
        let mut top = Vec::new();
        if s.busy {
            top.push(json!({"type": "status", "text": "Reading", "state": "busy"}));
        }
        top.push(
            json!({"type": "button", "label": "Refresh", "action": "refresh",
            "payload": {}, "icon": "refresh",
            "title": "Checks the connections; Slurm is read at most once a minute."}),
        );
        let align = if s.busy { "between" } else { "end" };
        root.push(json!({"type": "row", "align": align, "children": top}));
    }
    let open = open_id(&s.rows, &s.ui);
    for row in &s.rows {
        root.push(row_section(
            row,
            s,
            open.as_deref() == Some(row.id.as_str()),
        ));
    }
    if s.ui.adding {
        root.push(add_form(&s.ui));
    } else {
        root.push(alone(button("Add an HPC…", "add-open", json!({}))));
    }
    crate::ui_tree(root)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::slurm::{parse_sacct, parse_squeue};

    const NOW: u64 = 1_796_821_200_000; // 2026-12-09T13:00:00Z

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
            at: 0,
        }
    }

    #[test]
    fn empty_starts_with_one_line_and_add() {
        let t = screen(&screen_with(vec![], Ui::default()));
        assert_eq!(t["root"]["children"][0]["type"], "empty");
        assert_eq!(t["root"]["children"][0]["action"]["action"], "add-open");
        let t = screen(&screen_with(
            vec![],
            Ui {
                adding: true,
                ..Ui::default()
            },
        ));
        let s = t.to_string();
        assert!(s.contains("\"action\":\"add\""));
        assert!(s.contains("installs and contacts nothing"));
    }

    #[test]
    fn rows_say_their_state_and_jobs_come_project_first() {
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
        let ui = Ui {
            confirm: Some(("here".into(), "1".into())),
            ..Ui::default()
        };
        let t = screen(&screen_with(vec![own, other], ui));
        let text = t.to_string();
        assert!(text.contains("alpha · Slurm cluster · this project runs here"));
        assert!(text.contains("gpu-cluster · Slurm cluster · not connected"));
        assert!(text.contains("Running on node-12 · 1 h left"));
        assert!(text.contains("Your other jobs (1)"));
        assert!(text.contains("Yes, cancel it"));
        assert!(text.contains("used 0.5 of 1 GB · 1 of 1 CPUs"));
        assert!(text.contains("-fN gpu-cluster"));
        // A clock time on the HPC's clock (13:00Z is 2 pm there), not an age.
        assert!(text.contains("As of 1:20 pm"), "{text}");
        assert!(!text.contains(" ago"));
        // The own HPC is open; the other shows only its state and controls.
        assert!(text.contains("Show notes and jobs"));
        assert!(!text
            .replace("RemoteCommand=none", "")
            .to_lowercase()
            .contains("remote"));
        walk(&t, &mut |v| {
            if let Some(a) = v.get("action").and_then(Value::as_str) {
                assert!(
                    a.bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"_-.".contains(&b)),
                    "{a}"
                );
            }
        });
    }

    #[test]
    fn a_connect_on_its_way_shows_its_sign_in() {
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
        let mut signin = None;
        walk(&t, &mut |v| {
            if v["type"] == "signin" {
                signin = Some(v.clone());
            }
        });
        let signin = signin.expect("a signin node");
        assert_eq!(signin["job"], "j-1");
        assert!(signin["fallback"].to_string().contains("-fN gpu-cluster"));
        let text = t.to_string();
        assert!(text.contains("Signing in…") && text.contains("connect-stop"));
        check(&t);
    }

    #[test]
    fn a_plain_line_after_an_agents_line_stays_its_own() {
        assert_eq!(
            shown_markdown("a\n- 2026-12-09: x\nB"),
            "a\n- 2026-12-09: x\n\nB"
        );
        assert_eq!(shown_markdown("- x\n- y"), "- x\n- y");
    }

    #[test]
    fn notes_are_read_only_until_edit() {
        let row = Row {
            id: "here".into(),
            name: "alpha".into(),
            kind: Kind::Slurm,
            project: "Account: lab-a".into(),
            ..Row::default()
        };
        let t = screen(&screen_with(vec![row.clone()], Ui::default())).to_string();
        assert!(!t.contains("textfield"), "no field to lose typing in");
        assert!(t.contains("\"action\":\"edit\""));
        let ui = Ui {
            editing: Some(("here".into(), "project".into(), NOW)),
            ..Ui::default()
        };
        let t = screen(&screen_with(vec![row], ui)).to_string();
        assert_eq!(t.matches("textfield").count(), 1);
        assert!(t.contains("save-project") && t.contains("edit-cancel"));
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
        assert!(t.contains("Copy likely log path") && t.contains("A guess"));
        let ui = Ui {
            confirm: Some(("here".into(), "10".into())),
            ..Ui::default()
        };
        let t = screen(&screen_with(vec![row], ui)).to_string();
        assert!(t.contains("Yes, cancel all 5 tasks"), "{t}");
    }

    /// The host's `ui/1` check (screens.rs at the pinned API): each known
    /// node's required props, action names, list sizes, depth.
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
        if let Some(a) = v.get("action").and_then(Value::as_str) {
            let name = !a.is_empty()
                && a.len() <= 64
                && !a.starts_with('.')
                && a.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"_-.".contains(&b));
            if !name {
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
                for a in item["actions"].as_array().into_iter().flatten() {
                    host_check(a, &format!("{at}.a"), depth + 1, problems);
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
                Ui {
                    open: Some(open.clone()),
                    ..Ui::default()
                },
                Ui {
                    adding: true,
                    add_error: Some("That is not a host name.".into()),
                    confirm: Some((open.clone(), "1".into())),
                    confirm_remove: Some("h0".into()),
                    message: Some("Connected to node-0.".into()),
                    open: Some(open.clone()),
                    more: 9,
                    editing: Some((open.clone(), "about".into(), NOW)),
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
        // ones and two full notes: the view still draws.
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
                ..Jobs::default()
            },
            about: About {
                text: "x".repeat(32 << 10),
                read_ms: Some(1),
                ..About::default()
            },
            project: "y".repeat(32 << 10),
            ..Row::default()
        };
        let rows: Vec<Row> = (0..16).map(heavy).collect();
        for more in [0, 1, 3, 100] {
            for editing in [None, Some(("here".to_string(), "about".to_string(), NOW))] {
                let ui = Ui {
                    more,
                    editing,
                    ..Ui::default()
                };
                let t = screen(&screen_with(rows.clone(), ui));
                check(&t);
            }
        }
        let t = screen(&screen_with(rows, Ui::default()));
        let text = t.to_string();
        assert!(
            text.contains("450 more") && text.contains("Show more"),
            "pages"
        );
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
        assert_eq!(t["root"]["children"][0]["type"], "callout");
        assert!(t
            .to_string()
            .contains("An agent asks to add gpu-cluster as “GPU nodes”"));
    }
}
