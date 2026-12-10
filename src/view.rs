//! The HPC view as a `ui/1` tree, built from what is known (never waiting
//! on anything). Pure: the glue gathers a [`Screen`] and this draws it, so
//! the tree's shape and limits are tested natively.

use serde_json::{json, Value};

use crate::model::{Ask, Connecting, Jobs, Kind, Request, Ui};
use crate::notes::About;
use crate::slurm::{finished_line, inside, status_line, FinishedJob, QueueJob};
use crate::ssh::Master;
use crate::util::ago;

/// Rows a list in the view shows (the host's limit is 200).
const ROWS_SHOWN: usize = 200;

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
    /// Whether the connection was checked at all yet.
    pub checked: bool,
    pub connecting: Option<Connecting>,
    pub about: About,
    pub project: String,
    pub jobs: Jobs,
    pub logs: std::collections::BTreeMap<String, String>,
    pub terminal: String,
    pub problem: Option<String>,
}

impl Row {
    pub fn own(&self) -> bool {
        self.host.is_none()
    }

    /// Its Slurm can be read now: always here, elsewhere while connected.
    pub fn readable(&self) -> bool {
        self.own() || self.master.is_some()
    }
}

pub struct Screen {
    pub rows: Vec<Row>,
    pub requests: Vec<Request>,
    pub ui: Ui,
    pub now: u64,
    pub today: String,
    pub workspace: String,
    pub busy: bool,
}

fn text(t: &str) -> Value {
    json!({"type": "text", "text": t})
}

fn quiet(t: &str) -> Value {
    json!({"type": "text", "text": t, "size": "small", "tone": "neutral"})
}

fn button(label: &str, action: &str, payload: Value) -> Value {
    json!({"type": "button", "label": label, "action": action, "payload": payload})
}

fn badge(t: &str, tone: &str) -> Value {
    json!({"type": "badge", "text": t, "tone": tone})
}

/// The state words of a row: `connected`, `not connected`, `this project
/// runs here`.
pub fn state_words(row: &Row) -> &'static str {
    if row.own() {
        "this project runs here"
    } else if matches!(row.connecting, Some(Connecting::Running)) {
        "connecting"
    } else if row.master.is_some() {
        "connected"
    } else if row.checked {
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

fn controls(row: &Row, ui: &Ui) -> Value {
    let p = json!({"hpc": row.id});
    let mut left = Vec::new();
    let mut right = Vec::new();
    let tone = match state_words(row) {
        "connected" => "good",
        "this project runs here" => "accent",
        _ => "neutral",
    };
    left.push(badge(state_words(row), tone));
    if !row.own() {
        match (&row.connecting, row.master) {
            (Some(Connecting::Running), _) => {
                left.push(json!({"type": "status", "text": "Connecting", "state": "busy"}));
                left.push(button("Stop", "connect-stop", p.clone()));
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
            right.push(json!({"type": "button", "label": "Remove from this project",
                "action": "remove-ask", "payload": p, "title": "Its notes stay; nothing on the HPC changes."}));
        }
    }
    let mut children = vec![json!({"type": "row", "gap": "small", "children": left})];
    children.extend(right);
    json!({"type": "row", "align": "between", "children": children})
}

fn connect_help(row: &Row) -> Option<Value> {
    let p = json!({"hpc": row.id});
    match &row.connecting {
        Some(Connecting::SignIn(why)) => Some(json!({
        "type": "stack", "gap": "small", "children": [
            {"type": "callout", "tone": "warn", "title": why,
             "text": "Run this in a terminal and sign in there, then Check again. Nothing is installed on the HPC.",
             "actions": [
                button("Copy", "copy", json!({"text": row.terminal})),
                button("Check again", "check", p),
             ]},
            {"type": "code", "text": row.terminal, "language": "sh"},
        ]})),
        Some(Connecting::Failed(why)) => Some(json!({
            "type": "callout", "tone": "bad", "text": why,
            "actions": [button("Check again", "check", p)]})),
        _ => None,
    }
}

fn notes(row: &Row, now: u64) -> Vec<Value> {
    let p = json!({"hpc": row.id});
    let mut about_note = if row.own() {
        "Shared with every project that uses this cluster: ~/.chimaera/hpc-about.md here"
            .to_string()
    } else {
        format!(
            "Shared with every project that uses {}: ~/.chimaera/hpc-about.md there",
            row.name
        )
    };
    match row.about.read_ms {
        Some(t) => about_note.push_str(&format!(" · read {}", ago(now, t))),
        None if !row.readable() => about_note.push_str(" · not read yet"),
        None => {}
    }
    if row.about.waiting() {
        about_note.push_str(if row.readable() {
            " · saving"
        } else {
            " · your changes are kept here until it is connected"
        });
    }
    let mut out = vec![
        json!({"type": "form", "action": "save-about", "payload": p, "submit": "Save", "children": [
            {"type": "textfield", "label": "About this HPC", "name": "text", "multiline": true,
             "value": row.about.shown(),
             "placeholder": "What compute is there, which accounts, the rules, how to copy data to and from it."},
        ]}),
        quiet(&about_note),
    ];
    if let Some(problem) = &row.about.problem {
        out.push(json!({"type": "text", "text": problem, "tone": "warn", "size": "small"}));
    }
    out.push(json!({"type": "form", "action": "save-project", "payload": p, "submit": "Save", "children": [
        {"type": "textfield", "label": "In this project", "name": "text", "multiline": true,
         "value": row.project,
         "placeholder": "Which account this work charges, where its inputs and results go."},
    ]}));
    out
}

fn log_button(row: &Row, id: &str, workspace: &str) -> Value {
    match row.logs.get(id) {
        Some(path) if path.is_empty() => quiet("no log known"),
        Some(path) if row.own() && inside(path, workspace) => {
            let rel = path[workspace.trim_end_matches('/').len()..].trim_start_matches('/');
            json!({"type": "button", "label": "Log", "action": "open-file", "payload": {"file": rel}})
        }
        Some(path) => json!({"type": "button", "label": "Copy log path", "action": "copy",
            "payload": {"text": path}, "title": path}),
        None => button("Log", "log", json!({"hpc": row.id, "job": id})),
    }
}

fn queue_item(row: &Row, j: &QueueJob, s: &Screen) -> Value {
    let mut actions = vec![log_button(row, &j.id, &s.workspace)];
    if row.readable() {
        if s.ui.confirm.as_ref() == Some(&(row.id.clone(), j.id.clone())) {
            actions.push(
                json!({"type": "button", "label": "Yes, cancel it", "action": "cancel",
                "payload": {"hpc": row.id, "job": j.id}, "tone": "bad"}),
            );
            actions.push(button("Keep", "cancel-keep", json!({})));
        } else {
            actions.push(button(
                "Cancel",
                "cancel-ask",
                json!({"hpc": row.id, "job": j.id}),
            ));
        }
    }
    let name = if j.name.is_empty() { "job" } else { &j.name };
    json!({"title": format!("{name} · {}", j.id), "subtitle": status_line(j, &s.today), "actions": actions})
}

fn finished_item(row: &Row, j: &FinishedJob, s: &Screen) -> Value {
    let name = if j.name.is_empty() { "job" } else { &j.name };
    json!({"title": format!("{name} · {}", j.id), "subtitle": finished_line(j),
        "actions": [log_button(row, &j.id, &s.workspace)]})
}

fn list(items: Vec<Value>) -> Value {
    let n = items.len();
    let mut items = items;
    items.truncate(ROWS_SHOWN);
    let mut out = vec![json!({"type": "list", "items": items})];
    if n > ROWS_SHOWN {
        out.push(quiet(&format!("and {} more", n - ROWS_SHOWN)));
    }
    json!({"type": "stack", "gap": "small", "children": out})
}

fn jobs(row: &Row, s: &Screen) -> Vec<Value> {
    let j = &row.jobs;
    let mut out = vec![json!({"type": "heading", "text": "Slurm jobs", "level": 3})];
    match j.queue_ms {
        Some(t) if row.readable() => out.push(quiet(&format!("As of {}", ago(s.now, t)))),
        Some(t) => out.push(quiet(&format!(
            "Last read {}; connect to see them now",
            ago(s.now, t)
        ))),
        None if row.readable() => out.push(quiet("Reading…")),
        None => {
            out.push(quiet("Connect to see its jobs."));
            return out;
        }
    }
    if let Some(p) = &j.problem {
        out.push(json!({"type": "text", "text": p, "tone": "warn", "size": "small"}));
    }
    let mine = |dir: &str| !row.own() || inside(dir, &s.workspace);
    let (q_here, q_other): (Vec<&QueueJob>, Vec<&QueueJob>) =
        j.queue.iter().partition(|q| mine(&q.workdir));
    let (f_here, f_other): (Vec<&FinishedJob>, Vec<&FinishedJob>) =
        j.finished.iter().partition(|f| mine(&f.workdir));
    let body = |queue: &[&QueueJob], finished: &[&FinishedJob], out: &mut Vec<Value>| {
        if queue.is_empty() {
            out.push(quiet("Nothing running or waiting."));
        } else {
            out.push(list(queue.iter().map(|q| queue_item(row, q, s)).collect()));
        }
        if !finished.is_empty() {
            out.push(text("Finished"));
            out.push(list(
                finished.iter().map(|f| finished_item(row, f, s)).collect(),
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

fn row_section(row: &Row, s: &Screen) -> Value {
    let mut children = vec![controls(row, &s.ui)];
    if let Some(help) = connect_help(row) {
        children.push(help);
    }
    if let Some(p) = &row.problem {
        children.push(json!({"type": "text", "text": p, "tone": "warn", "size": "small"}));
    }
    children.extend(notes(row, s.now));
    if row.own() || row.kind == Kind::Slurm {
        children.extend(jobs(row, s));
    }
    let open = row.own() || row.master.is_some() || row.connecting.is_some();
    json!({"type": "section", "title": title(row), "collapsed": !open, "children": children})
}

fn request_callout(r: &Request, rows: &[Row]) -> Value {
    let p = json!({"request": r.id});
    let (title, mut body) = match &r.ask {
        Ask::Add { host, .. } => (
            format!("An agent asks to add {host}"),
            "Agents in this project may use this HPC, through your connection when it is open."
                .to_string(),
        ),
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
        body = format!("“{}” {body}", r.why);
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
    children.push(button("Cancel", "add-close", json!({})));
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
    for row in &s.rows {
        root.push(row_section(row, s));
    }
    if s.ui.adding {
        root.push(add_form(&s.ui));
    } else {
        root.push(button("Add an HPC…", "add-open", json!({})));
    }
    crate::ui_tree(root)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::slurm::{parse_sacct, parse_squeue};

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
            now: 1_000_000,
            today: "2026-12-09".into(),
            workspace: "/home/u/proj".into(),
            busy: false,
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
        let finished = parse_sacct("3|COMPLETED|0:0|00:10:00|00:10:00|1|1G||1|2026-12-08T10:00:00|/home/u/proj|done\n3.batch|COMPLETED|0:0|00:10:00|00:10:00|1||512M|1|x||batch\n").jobs;
        let own = Row {
            id: "here".into(),
            name: "alpha".into(),
            kind: Kind::Slurm,
            jobs: Jobs {
                queue_ms: Some(990_000),
                queue,
                finished_ms: Some(990_000),
                finished,
                ..Jobs::default()
            },
            ..Row::default()
        };
        let other = Row {
            id: "gpu".into(),
            name: "gpu-cluster".into(),
            host: Some("gpu-cluster".into()),
            kind: Kind::Slurm,
            checked: true,
            connecting: Some(Connecting::SignIn(
                "gpu-cluster needs your password or a code.".into(),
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
        assert!(text.contains("Connect to see its jobs."));
        assert!(!text.to_lowercase().contains("remote"));
        // Every action is a name the host accepts; lists stay under 200.
        walk(&t, &mut |v| {
            if let Some(a) = v.get("action").and_then(Value::as_str) {
                assert!(
                    a.bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"_-.".contains(&b)),
                    "{a}"
                );
            }
            if v.get("type") == Some(&json!("list")) {
                assert!(v["items"].as_array().unwrap().len() <= 200);
            }
        });
    }

    #[test]
    fn a_large_queue_stays_within_the_tree_limits() {
        let mut text = String::new();
        for i in 0..500 {
            text.push_str(&format!(
                "{i}|{i}|N/A|PENDING|Resources|||N/A|0:00|4|8G|/home/u/proj|job-with-a-long-name-{i}\n"
            ));
        }
        let (queue, _) = parse_squeue(&text);
        let row = Row {
            id: "here".into(),
            name: "alpha".into(),
            kind: Kind::Slurm,
            jobs: Jobs {
                queue_ms: Some(1),
                queue,
                ..Jobs::default()
            },
            about: About {
                text: "x".repeat(32 << 10),
                ..About::default()
            },
            ..Row::default()
        };
        let t = screen(&screen_with(vec![row], Ui::default()));
        let size = t.to_string().len();
        assert!(size < 256 << 10, "{size}");
        assert!(t.to_string().contains("and 300 more"));
        let mut nodes = 0;
        walk(&t, &mut |v| {
            if v.get("type").is_some() {
                nodes += 1;
            }
        });
        assert!(nodes < 5000, "{nodes}");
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
        if kind == "callout" {
            for a in v["actions"].as_array().into_iter().flatten() {
                host_check(a, &format!("{at}.a"), depth + 1, problems);
            }
        }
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
            "3|FAILED|1:0|00:05:00|00:04:00|1|4000M|900M|1|2026-12-08T10:00:00|/home/u/proj|done\n",
        )
        .jobs;
        let mut logs = std::collections::BTreeMap::new();
        logs.insert("1".to_string(), "/home/u/proj/a/slurm-1.out".to_string());
        logs.insert("2".to_string(), "/scratch/u/slurm-2.out".to_string());
        logs.insert("3".to_string(), String::new());
        let jobs = Jobs {
            queue_ms: Some(990_000),
            queue,
            finished_ms: Some(990_000),
            finished,
            problem: Some("squeue said something odd".into()),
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
                ..About::default()
            },
            project: "- 2026-12-09: runs go to /scratch/u/proj".into(),
            problem: Some("a problem".into()),
            ..Row::default()
        }];
        let states = [
            (Some(Master::Own), None),
            (Some(Master::User), None),
            (Some(Master::App), None),
            (None, Some(Connecting::Running)),
            (
                None,
                Some(Connecting::SignIn("it needs your password.".into())),
            ),
            (
                None,
                Some(Connecting::Failed("Host key verification failed.".into())),
            ),
            (None, None),
        ];
        for (i, (master, connecting)) in states.into_iter().enumerate() {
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
                checked: i != 6,
                connecting,
                jobs: if i % 2 == 0 {
                    jobs.clone()
                } else {
                    Jobs::default()
                },
                logs: logs.clone(),
                about: About {
                    ops: vec![],
                    ..About::default()
                },
                terminal: crate::ssh::terminal_command(&format!("node-{i}")),
                ..Row::default()
            });
        }
        let accounting_off = Row {
            id: "off".into(),
            name: "gpu-cluster".into(),
            host: Some("gpu-cluster".into()),
            kind: Kind::Slurm,
            master: Some(Master::Own),
            checked: true,
            jobs: Jobs {
                queue_ms: Some(1),
                finished_ms: Some(1),
                accounting_off: true,
                ..Jobs::default()
            },
            ..Row::default()
        };
        rows.push(accounting_off);
        for ui in [
            Ui::default(),
            Ui {
                adding: true,
                add_error: Some("That is not a host name.".into()),
                confirm: Some(("here".into(), "1".into())),
                confirm_remove: Some("h0".into()),
                message: Some("Connected to node-0.".into()),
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
                let t = screen(&s);
                assert_eq!(t["ui"], "1");
                let mut problems = Vec::new();
                host_check(&t["root"], "root", 0, &mut problems);
                assert!(problems.is_empty(), "{problems:#?}");
                let text = t.to_string();
                assert!(text.len() < 256 << 10);
                assert!(!text.to_lowercase().contains("remote"), "{text}");
            }
        }
        // An empty screen too.
        let t = screen(&screen_with(vec![], Ui::default()));
        let mut problems = Vec::new();
        host_check(&t["root"], "root", 0, &mut problems);
        assert!(problems.is_empty(), "{problems:#?}");
    }

    #[test]
    fn requests_show_on_top() {
        let mut s = screen_with(vec![], Ui::default());
        s.requests = vec![Request {
            id: 1,
            ask: Ask::Add {
                host: "gpu-cluster".into(),
                name: String::new(),
            },
            why: "the A100 nodes".into(),
            at_ms: 0,
        }];
        let t = screen(&s);
        assert_eq!(t["root"]["children"][0]["type"], "callout");
        assert!(t.to_string().contains("An agent asks to add gpu-cluster"));
    }
}
