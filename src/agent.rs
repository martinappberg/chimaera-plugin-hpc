//! What agents read: the paragraph at the start of a chat, the tools'
//! definitions, the hook line and every tool's answer text. Pure.

use chimaera_plugin_api::serde_json::{json, Value};
use chimaera_plugin_api::ToolDef;

use crate::slurm::{finished_line, inside, status_line, FinishedJob, QueueJob};
use crate::ssh::Master;
use crate::util::{ago, duration};
use crate::view::{state_words, Row};

/// The paragraph agents get where the plugin is on. Its first sentence
/// names the tool to call first (Codex shows about 160 characters).
pub const INSTRUCTIONS: &str = "Call hpc_list first: it gives the HPCs (clusters and servers) this project may use for compute, their notes, and for a connected one the ssh command that uses the open connection. \
Use your own terminal for everything you do on an HPC; nothing here runs work for you. \
Follow the rules in each HPC's notes. \
When you learn something the next chat would need (a refused partition, a memory limit, which account to charge, where results go), write it down with hpc_note. \
slurm_jobs shows the Slurm jobs there. \
To use another HPC or a closed connection, ask the user with hpc_add or hpc_connect; never type a password or a code for them.";

pub const TOOLS: [&str; 5] = [
    "hpc_list",
    "hpc_note",
    "slurm_jobs",
    "hpc_add",
    "hpc_connect",
];

pub fn tools() -> Vec<ToolDef> {
    vec![
        ToolDef::new(
            "hpc_list",
            "The HPCs this project may use for compute: for each, whether it is connected, the ssh command that uses the open connection, and its two notes (about the HPC, shared by every project that uses it; and how this project uses it). Long notes are cut; with hpc, that one HPC with its notes whole.",
            json!({"type": "object", "properties": {
                "hpc": {"type": "string", "description": "The HPC's name or host: only that one, its notes whole"},
            }, "additionalProperties": false}),
        ),
        ToolDef::new(
            "hpc_note",
            "Add one dated line to an HPC's notes, for the next chat: about the HPC itself (accounts, partitions, limits, how to copy data; shared by every project that uses it) or about this project's use of it (its account, where its inputs and results go).",
            json!({
                "type": "object",
                "required": ["hpc", "about", "text"],
                "properties": {
                    "hpc": {"type": "string", "description": "The HPC's name or host, as hpc_list gives it"},
                    "about": {"type": "string", "enum": ["hpc", "project"], "description": "hpc: the shared note about the HPC; project: this project's note"},
                    "text": {"type": "string", "description": "One line, under 500 characters"},
                },
                "additionalProperties": false,
            }),
        ),
        ToolDef::new(
            "slurm_jobs",
            "The user's Slurm jobs on one of this project's HPCs: running and waiting (with a plain status), and those that finished in the last two days with what they used. Read at most once a minute; the answer says how old it is. With job, that one job in full, with where its log is and the log's last 40 lines (read now; stdout and stderr when they are two files; for an array, one task's).",
            json!({
                "type": "object",
                "properties": {
                    "hpc": {"type": "string", "description": "The HPC's name or host; default: the one this project runs on, else the only one"},
                    "job": {"type": "string", "description": "A Slurm job id, for that job in full"},
                },
                "additionalProperties": false,
            }),
        ),
        ToolDef::new(
            "hpc_add",
            "Ask the user to add an HPC to this project's list. Only asks: the user accepts or declines in the HPC view, which opens beside this chat.",
            json!({
                "type": "object",
                "required": ["host"],
                "properties": {
                    "host": {"type": "string", "description": "An alias from the user's ssh config, or user@host"},
                    "name": {"type": "string", "description": "A short name to show (optional)"},
                    "why": {"type": "string", "description": "One sentence the user reads: what this project would use it for"},
                },
                "additionalProperties": false,
            }),
        ),
        ToolDef::new(
            "hpc_connect",
            "Ask the user to connect one of this project's HPCs. Only asks: the user signs in themselves; you never see a password. If it is connected already, answers with the ssh command.",
            json!({
                "type": "object",
                "required": ["hpc"],
                "properties": {
                    "hpc": {"type": "string", "description": "The HPC's name or host, as hpc_list gives it"},
                    "why": {"type": "string", "description": "One sentence the user reads (optional)"},
                },
                "additionalProperties": false,
            }),
        ),
    ]
}

/// A connection state older than this is not claimed at session start.
pub const HOOK_FRESH_MS: u64 = 5 * 60_000;

/// The one line a starting session gets; none when the list is empty. A
/// connection's state is said only when it was checked in the last few
/// minutes (the hook itself contacts nothing).
pub fn hook_line(rows: &[Row], now: u64) -> Option<String> {
    if rows.is_empty() {
        return None;
    }
    let each: Vec<String> = rows
        .iter()
        .map(|r| {
            let fresh = r
                .checked_ms
                .is_some_and(|t| now.saturating_sub(t) < HOOK_FRESH_MS);
            match state_words(r) {
                words @ "this project runs here" => format!("{} ({words})", r.name),
                words @ ("connected" | "not connected") if fresh => {
                    format!("{} ({words})", r.name)
                }
                _ => r.name.clone(),
            }
        })
        .collect();
    Some(format!(
        "HPCs this project may use: {}. Call hpc_list for their notes and ssh commands.",
        each.join(", ")
    ))
}

/// A moment for an agent: the HPC's clock time and how long ago
/// (`2:20 pm, 3 min ago`).
fn when(row: &Row, now: u64, then: u64) -> String {
    format!("{}, {}", row.clock(now, then), ago(now, then))
}

/// How an agent reaches a connected HPC.
pub fn command(row: &Row, path: &str) -> Option<String> {
    let host = row.host.as_deref()?;
    let m = row.master?;
    Some(crate::ssh::agent_command(m, path, host))
}

/// Bytes all notes of an `hpc_list` answer carry together; one HPC asked
/// by name gets its notes whole.
pub const LIST_NOTES: usize = 24 << 10;
/// The fewest bytes a note carries when many share them.
const LIST_NOTE_LEAST: usize = 1 << 10;

/// A note, cut to `max` bytes (None: whole) with what was left out and
/// how to get it.
fn note_block(title: &str, text: &str, max: Option<usize>, name: &str) -> String {
    let t = text.trim();
    if t.is_empty() {
        return format!("{title}: (empty)\n");
    }
    match max.map(|m| crate::view::note_parts(t, usize::MAX, m)) {
        Some((head, Some((_, more)))) => {
            let left = if more == 1 {
                "the rest of a long line".to_string()
            } else {
                format!("{more} more lines")
            };
            format!(
                "{title}:\n{head}\n(cut here: {left}; hpc_list with hpc \"{name}\" gives this note whole)\n"
            )
        }
        _ => format!("{title}:\n{t}\n"),
    }
}

/// `hpc_list`'s answer. `paths` gives each connected row's socket.
/// `whole`: one HPC asked by name, its notes whole.
pub fn list_text(rows: &[(Row, Option<String>)], now: u64, whole: bool) -> String {
    let notes = rows
        .iter()
        .map(|(r, _)| {
            usize::from(!r.about.shown().trim().is_empty())
                + usize::from(!r.project.trim().is_empty())
        })
        .sum::<usize>();
    let max = (!whole).then(|| (LIST_NOTES / notes.max(1)).max(LIST_NOTE_LEAST));
    if rows.is_empty() {
        return "This project lists no HPCs. To use one, ask the user with hpc_add (it only asks)."
            .into();
    }
    let mut out = format!("HPCs this project may use ({}):\n", rows.len());
    for (row, path) in rows {
        let kind = row.kind.words();
        let kind = if kind.is_empty() {
            String::new()
        } else {
            format!(" · {kind}")
        };
        out.push_str(&format!("\n## {}{kind} · {}\n", row.name, state_words(row)));
        if row.own() {
            out.push_str("This project runs here: run Slurm commands directly in your terminal.\n");
        } else if let (Some(path), Some(cmd)) =
            (path, path.as_deref().and_then(|p| command(row, p)))
        {
            out.push_str(&format!("ssh: {cmd}\n"));
            if row.master != Some(Master::User) {
                out.push_str(&format!(
                    "For scp or rsync, use the same socket: scp -o ControlPath={path} -o ControlMaster=no -o ProxyCommand=false … or rsync -e \"ssh -S {path} -o ControlMaster=no -o ProxyCommand=false\" …\n"
                ));
            }
        } else if row.master.is_some() {
            out.push_str(
                "Connected, but it goes through another host and its connection can't be used safely from here: ask the user to run what you need in their own terminal.\n",
            );
        } else {
            out.push_str(&format!(
                "Not connected: there is no command for it. Ask the user to connect it with hpc_connect (host {}).\n",
                row.host.as_deref().unwrap_or("")
            ));
        }
        let mut about = String::from("About this HPC (shared by every project that uses it");
        if let Some(t) = row.about.read_ms {
            about.push_str(&format!("; read {}", when(row, now, t)));
        }
        about.push(')');
        out.push_str(&note_block(&about, &row.about.shown(), max, &row.name));
        out.push_str(&note_block("In this project", &row.project, max, &row.name));
    }
    out.push_str("\nAdd what the next chat should know with hpc_note.");
    out
}

const LINES_SHOWN: usize = 60;

fn lines<T>(items: &[&T], f: impl Fn(&T) -> String) -> String {
    let mut out: String = items
        .iter()
        .take(LINES_SHOWN)
        .map(|i| format!("- {}\n", f(i)))
        .collect();
    if items.len() > LINES_SHOWN {
        out.push_str(&format!(
            "- and {} more, not listed here (slurm_jobs with job gives any one in full; squeue or sacct in your terminal lists them all)\n",
            items.len() - LINES_SHOWN
        ));
    }
    out
}

fn qline(j: &QueueJob, today: &str) -> String {
    format!("{} ({}): {}", j.name, j.id, status_line(j, today))
}

fn fline(j: &FinishedJob) -> String {
    format!("{} ({}): {}", j.name, j.id, finished_line(j))
}

/// `slurm_jobs`'s answer for one HPC.
pub fn jobs_text(row: &Row, now: u64, today: &str, workspace: &str, fresh_note: &str) -> String {
    let j = &row.jobs;
    let Some(read) = j.queue_ms else {
        return format!(
            "{}'s Slurm jobs have not been read yet. {fresh_note}",
            row.name
        );
    };
    let mut out = format!("Slurm jobs on {} (as of {}", row.name, when(row, now, read));
    if !row.readable() {
        out.push_str("; not connected now, so this is the last answer");
    }
    out.push_str(").\n");
    if !fresh_note.is_empty() {
        out.push_str(fresh_note);
        out.push('\n');
    }
    if let Some(p) = &j.problem {
        out.push_str(&format!("Slurm said: {p}\n"));
    }
    let mine = |d: &str| !row.own() || inside(d, workspace);
    let (qh, qo): (Vec<&QueueJob>, Vec<&QueueJob>) = j.queue.iter().partition(|q| mine(&q.workdir));
    let (fh, fo): (Vec<&FinishedJob>, Vec<&FinishedJob>) =
        j.finished.iter().partition(|f| mine(&f.workdir));
    let label = if row.own() {
        " (in this project's folder)"
    } else {
        ""
    };
    out.push_str(&format!("\nRunning and waiting{label}:\n"));
    if qh.is_empty() {
        out.push_str("- none\n");
    } else {
        out.push_str(&lines(&qh, |q| qline(q, today)));
    }
    if j.accounting_off {
        out.push_str("\nThis cluster keeps no record of finished jobs.\n");
    } else {
        out.push_str(&format!("\nFinished in the last two days{label}:\n"));
        if fh.is_empty() {
            out.push_str("- none\n");
        } else {
            out.push_str(&lines(&fh, fline));
        }
    }
    if !qo.is_empty() || !fo.is_empty() {
        out.push_str("\nThe user's other jobs here:\n");
        out.push_str(&lines(&qo, |q| qline(q, today)));
        out.push_str(&lines(&fo, fline));
    }
    out.push_str(
        "\nCancel with scancel in your own terminal if you must; the user has a Cancel button.",
    );
    out
}

/// `slurm_jobs {job}`: that job in full, from the same answer.
pub fn job_text(row: &Row, id: &str, now: u64, today: &str) -> String {
    let j = &row.jobs;
    let age = j
        .queue_ms
        .map(|t| format!(" (as of {})", when(row, now, t)))
        .unwrap_or_default();
    let found = row.logs.get(id).filter(|f| !f.path.is_empty());
    let mut log = String::new();
    if let Some(f) = found {
        if !f.task.is_empty() {
            log.push_str(&format!("Its log is task {}'s.\n", f.task));
        }
        if f.guess {
            log.push_str("Slurm did not say where it logs: its default name.\n");
        }
    }
    match (row.tails.get(id), found) {
        (Some(t), _) => {
            log.push_str(&format!("Log read at {}:\n", when(row, now, t.at)));
            log.push_str(&crate::logs::agent_excerpt(t));
        }
        (None, Some(f)) => log.push_str(&format!("Log: {}\n", f.path)),
        (None, None) => {}
    }
    if let Some(q) = j.queue.iter().find(|q| q.id == id) {
        let mut out = format!(
            "{} ({}) on {}{age}\n{}\n",
            q.name,
            q.id,
            row.name,
            status_line(q, today)
        );
        out.push_str(&format!("State: {}\n", q.state));
        // Slurm's own reason word, which the status line puts plainly.
        if !q.reason.is_empty() && q.reason != "None" {
            out.push_str(&format!(
                "Slurm's reason: {}\n",
                crate::util::clip(&q.reason, 300)
            ));
        }
        if !q.cpus.is_empty() {
            out.push_str(&format!(
                "Asked for: {} CPUs · {} memory (Slurm's minimum: per node, or per CPU when the job asked per CPU)\n",
                q.cpus, q.mem
            ));
        }
        if let Some(s) = crate::util::slurm_clock(&q.start, today) {
            out.push_str(&format!("Start: {s} (cluster clock)\n"));
        }
        if !q.workdir.is_empty() {
            out.push_str(&format!("Folder: {}\n", q.workdir));
        }
        out.push_str(&log);
        out.push_str("What it used is known once it ends.");
        return out;
    }
    if let Some(f) = j.finished.iter().find(|f| f.id == id) {
        let mut out = format!(
            "{} ({}) on {}{age}\n{}\n",
            f.name,
            f.id,
            row.name,
            finished_line(f)
        );
        out.push_str(&format!("State: {} · exit {}\n", f.state, f.exit));
        if let Some(el) = f.elapsed_s {
            out.push_str(&format!("Ran: {}\n", duration(el)));
        }
        if let Some(u) = crate::slurm::usage(f) {
            out.push_str(&format!("{}\n", capitalize(&u)));
        }
        if !f.end.is_empty() {
            out.push_str(&format!("Ended: {} (cluster clock)\n", f.end));
        }
        if !f.workdir.is_empty() {
            out.push_str(&format!("Folder: {}\n", f.workdir));
        }
        out.push_str(&log);
        return out.trim_end().to_string();
    }
    format!(
        "Job {id} is not one of your jobs here: not among the user's jobs on {} that are running, waiting or finished in the last two days{age}. Its log is read only for the user's own jobs.",
        row.name
    )
}

fn capitalize(s: &str) -> String {
    let mut c = s.chars();
    match c.next() {
        Some(f) => f.to_uppercase().collect::<String>() + c.as_str(),
        None => String::new(),
    }
}

/// Parse `hpc_note`'s `about`.
pub fn about_arg(args: &Value) -> Result<bool, String> {
    match args.get("about").and_then(Value::as_str) {
        Some("hpc") => Ok(true),
        Some("project") => Ok(false),
        _ => Err("about must be \"hpc\" (the shared note about the HPC) or \"project\" (this project's note).".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Jobs, Kind};
    use crate::slurm::{parse_sacct, parse_squeue};

    #[test]
    fn the_paragraph_leads_with_the_first_tool() {
        assert!(INSTRUCTIONS.len() < 1000, "{}", INSTRUCTIONS.len());
        let opening: String = INSTRUCTIONS.chars().take(160).collect();
        assert!(opening.contains("hpc_list"));
        assert!(!INSTRUCTIONS.to_lowercase().contains("remote"));
        let names: Vec<String> = tools().into_iter().map(|t| t.name).collect();
        assert_eq!(names, TOOLS);
        for t in tools() {
            let schema: Value = chimaera_plugin_api::serde_json::from_str(&t.input_schema).unwrap();
            assert_eq!(schema["type"], "object");
            assert!(t.description.len() < 2048);
        }
    }

    fn rows() -> Vec<Row> {
        let (queue, _) =
            parse_squeue("7|7|N/A|RUNNING|None|node-1|10:00|N/A|1:00|2|4G|/w/p|train\n");
        vec![
            Row {
                id: "here".into(),
                name: "alpha".into(),
                kind: Kind::Slurm,
                jobs: Jobs {
                    queue_ms: Some(0),
                    queue,
                    ..Jobs::default()
                },
                ..Row::default()
            },
            Row {
                id: "gpu".into(),
                name: "gpu-cluster".into(),
                host: Some("gpu-cluster".into()),
                kind: Kind::Slurm,
                checked_ms: Some(0),
                master: Some(Master::Own),
                project: "Account: lab-gpu".into(),
                ..Row::default()
            },
            Row {
                id: "srv".into(),
                name: "node-12".into(),
                host: Some("me@node-12".into()),
                checked_ms: Some(0),
                ..Row::default()
            },
        ]
    }

    #[test]
    fn hook_and_list() {
        assert_eq!(hook_line(&[], 0), None);
        let r = rows();
        assert_eq!(
            hook_line(&r, 60_000).unwrap(),
            "HPCs this project may use: alpha (this project runs here), gpu-cluster (connected), node-12 (not connected). Call hpc_list for their notes and ssh commands."
        );
        // An old check is not claimed.
        assert_eq!(
            hook_line(&r, HOOK_FRESH_MS).unwrap(),
            "HPCs this project may use: alpha (this project runs here), gpu-cluster, node-12. Call hpc_list for their notes and ssh commands."
        );
        let with_paths: Vec<(Row, Option<String>)> = r
            .into_iter()
            .map(|row| {
                let p = row.master.map(|_| "~/.ssh/chpc-abc".to_string());
                (row, p)
            })
            .collect();
        let t = list_text(&with_paths, 0, false);
        assert!(t.contains(
            "ssh: ssh -S ~/.ssh/chpc-abc -o ControlMaster=no -o BatchMode=yes -o ProxyCommand=false gpu-cluster"
        ));
        assert!(t.contains(
            "rsync -e \"ssh -S ~/.ssh/chpc-abc -o ControlMaster=no -o ProxyCommand=false\""
        ));
        assert!(t.contains("Account: lab-gpu"));
        assert!(t.contains("Not connected: there is no command for it"));
        assert!(t.contains("run Slurm commands directly"));
        assert!(!t.to_lowercase().contains("remote"));
    }

    #[test]
    fn jobs_answers() {
        let mut r = rows().remove(0);
        r.jobs.finished = parse_sacct("8|TIMEOUT|0:0|01:00:00|00:30:00|2|4G||1|2026-12-08T10:00:00|/elsewhere|1|old\n8.batch|TIMEOUT|0:0|01:00:00|00:30:00|2||2G|1|x||1|batch\n").jobs;
        let t = jobs_text(&r, 120_000, "2026-12-09", "/w/p", "");
        assert!(t.contains(" UTC, 2 min ago)"), "{t}");
        assert!(t.contains("train (7): Running on node-1 · 10 min left"));
        assert!(t.contains("The user's other jobs here:\n- old (8): Ran out of time · ran 1 h · used 2 of 4 GB · 0.5 of 2 CPUs"), "{t}");
        let one = job_text(&r, "8", 120_000, "2026-12-09");
        assert!(one.contains("State: TIMEOUT · exit 0:0"));
        assert!(one.contains("Used 2 of 4 GB"));
        assert!(job_text(&r, "99", 0, "x").contains("is not one of your jobs here"));
        let none = Row {
            jobs: Jobs::default(),
            ..r
        };
        assert!(jobs_text(&none, 0, "x", "/w", "Reading now.").contains("not been read yet"));
    }

    #[test]
    fn answers_stay_bounded_and_say_what_was_left_out() {
        let note: String = (0..2000)
            .map(|i| format!("Line {i} of the note.\n"))
            .collect();
        let many: Vec<(Row, Option<String>)> = (0..crate::model::HPCS_MAX)
            .map(|i| {
                let row = Row {
                    id: format!("h{i}"),
                    name: format!("node-{i}"),
                    host: Some(format!("node-{i}")),
                    checked_ms: Some(0),
                    about: crate::notes::About {
                        text: note.clone(),
                        ..crate::notes::About::default()
                    },
                    project: note.clone(),
                    ..Row::default()
                };
                (row, None)
            })
            .collect();
        let t = list_text(&many, 0, false);
        assert!(t.len() < LIST_NOTES + (16 << 10), "{} bytes", t.len());
        assert!(t.contains("more lines; hpc_list with hpc \"node-3\" gives this note whole"));
        let one = list_text(&many[3..4], 0, true);
        assert!(one.contains("Line 1999 of the note.") && !one.contains("cut here"));
        let mut q = String::new();
        for i in 0..500 {
            q.push_str(&format!(
                "{i}|{i}|N/A|PENDING|Resources|||N/A|0:00|4|8G|/w/p|job-{i}\n"
            ));
        }
        let mut r = rows().remove(0);
        r.jobs.queue = crate::slurm::parse_squeue(&q).0;
        let t = jobs_text(&r, 0, "2026-12-09", "/w/p", "");
        assert!(t.len() < 16 << 10, "{} bytes", t.len());
        assert!(t.contains(
            "- and 440 more, not listed here (slurm_jobs with job gives any one in full"
        ));
    }
}
