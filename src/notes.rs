//! The two notes of an HPC. "About this HPC" lives on the HPC itself
//! (`~/.chimaera/hpc-about.md` in the user's home there) and is shared by
//! every project that uses it; this project keeps a copy, its age, and the
//! changes not yet written there. "In this project" is this workspace's.
//!
//! The rules: an agent's line is appended (dated, one line); a person's
//! edit replaces the text; changes made while the HPC can't be reached wait
//! and are written on the next connected read; and if the note changed on
//! the HPC meanwhile, neither side is lost (the HPC's text stays, ours is
//! added below it). Pure: no host call.

use serde::{Deserialize, Serialize};

use crate::util::{clip, norm};

/// The most a note may hold, from a person or an agent.
pub const NOTE_MAX: usize = 32 << 10;
/// The most a merged shared note may be written as (both sides kept).
pub const MERGED_MAX: usize = 64 << 10;
/// An agent's line.
pub const LINE_MAX: usize = 500;

/// One change to the shared note, waiting to be written.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Op {
    pub id: u64,
    #[serde(flatten)]
    pub kind: OpKind,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(tag = "op", rename_all = "lowercase")]
pub enum OpKind {
    /// An agent's dated line, appended.
    Append { line: String },
    /// A person's edit: `text` replaces `base`, the text they saw.
    Replace { base: String, text: String },
}

/// This project's copy of an HPC's shared note.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
pub struct About {
    /// The note as last read from the HPC (or as last written there).
    pub text: String,
    /// When it was read or written (ms); none: never.
    pub read_ms: Option<u64>,
    /// Changes not yet written to the HPC, oldest first.
    #[serde(default)]
    pub ops: Vec<Op>,
    #[serde(default)]
    pub next_id: u64,
    /// A write on its way: the text sent, the last op it carries, and the
    /// text the HPC was expected to hold.
    #[serde(default)]
    pub sending: Option<Sending>,
    /// Writes that found the note changed under them, in a row.
    #[serde(default)]
    pub retries: u32,
    /// Why the last write could not be made, for the view.
    #[serde(default)]
    pub problem: Option<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Sending {
    pub text: String,
    pub upto: u64,
    pub expect: String,
}

/// One dated line from an agent: `- 2026-12-09: …` (whitespace folded,
/// at most `LINE_MAX` bytes). None when it is empty.
pub fn dated_line(date: &str, text: &str) -> Option<String> {
    let folded = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let folded = folded.trim_start_matches("- ").trim();
    if folded.is_empty() {
        return None;
    }
    Some(format!("- {date}: {}", clip(folded, LINE_MAX)))
}

fn append_line(text: &str, line: &str) -> String {
    let t = norm(text);
    if t.lines().any(|l| l.trim() == line.trim()) {
        return t;
    }
    if t.is_empty() {
        line.to_string()
    } else {
        format!("{t}\n{line}")
    }
}

/// `ops` applied to `current`, the note as the HPC holds it now. A
/// person's edit whose `base` is not what the HPC holds keeps the HPC's text
/// and adds theirs below it (only what they added, when they only added at
/// the end).
pub fn merge(current: &str, ops: &[Op]) -> String {
    let mut out = norm(current);
    for op in ops {
        match &op.kind {
            OpKind::Append { line } => out = append_line(&out, line),
            OpKind::Replace { base, text } => {
                let (base, text) = (norm(base), norm(text));
                if out == base || out.is_empty() {
                    out = text;
                } else if out == text || out.contains(&text) {
                } else if let Some(added) = text.strip_prefix(&base).filter(|_| !base.is_empty()) {
                    let added = added.trim_start_matches('\n');
                    if !added.is_empty() {
                        out = format!("{out}\n{added}");
                    }
                } else {
                    out = format!("{out}\n\n{text}");
                }
            }
        }
    }
    out
}

impl About {
    /// What this project shows: the copy with the waiting changes on it.
    pub fn shown(&self) -> String {
        merge(&self.text, &self.ops)
    }

    /// An agent's line. Err: the note is full.
    pub fn append(&mut self, line: String) -> Result<(), String> {
        if self.shown().len() + line.len() + 1 > NOTE_MAX {
            return Err(full());
        }
        self.push(OpKind::Append { line });
        Ok(())
    }

    /// A person's edit of what they were shown.
    pub fn replace(&mut self, text: &str) -> Result<(), String> {
        let text = norm(text);
        if text.len() > NOTE_MAX {
            return Err(full());
        }
        let base = self.shown();
        if base == text {
            return Ok(());
        }
        self.push(OpKind::Replace { base, text });
        Ok(())
    }

    fn push(&mut self, kind: OpKind) {
        self.next_id += 1;
        self.ops.push(Op {
            id: self.next_id,
            kind,
        });
        self.problem = None;
        self.retries = 0;
    }

    /// Whether there is something to write.
    pub fn waiting(&self) -> bool {
        !self.ops.is_empty()
    }

    /// The text to write now, given what the HPC holds (`current`), and
    /// the record of it. Err: the merged note would be over its cap.
    pub fn prepare(&mut self, current: &str) -> Result<String, String> {
        let text = merge(current, &self.ops);
        if text.len() > MERGED_MAX {
            let why = format!(
                "With this project's changes the note would be over {} KiB; shorten it.",
                MERGED_MAX >> 10
            );
            self.problem = Some(why.clone());
            return Err(why);
        }
        self.sending = Some(Sending {
            text: text.clone(),
            upto: self.ops.last().map_or(0, |o| o.id),
            expect: norm(current),
        });
        Ok(text)
    }

    /// A write ended: `old` is what the HPC held just before it (None: the
    /// write did not happen). True when another write is needed (the note
    /// had changed there, so ours replaced someone's: merge and write again).
    pub fn written(&mut self, old: Option<&str>, now: u64) -> bool {
        let Some(sent) = self.sending.take() else {
            return false;
        };
        let Some(old) = old else {
            return false;
        };
        let old = norm(old);
        if old == sent.expect {
            self.text = norm(&sent.text);
            self.read_ms = Some(now);
            self.ops.retain(|o| o.id > sent.upto);
            self.retries = 0;
            self.problem = None;
            return !self.ops.is_empty();
        }
        // Someone changed it between our read and our write: what is there
        // now is our text; bring theirs back and add ours to it again.
        self.retries += 1;
        if self.retries > 3 {
            self.problem = Some(
                "The note keeps changing on the HPC; this project's changes wait for the next read."
                    .into(),
            );
            self.text = norm(&sent.text);
            return false;
        }
        self.text = old;
        true
    }

    /// The note as just read from the HPC.
    pub fn read(&mut self, text: &str, now: u64) {
        self.text = norm(clip(text, MERGED_MAX));
        self.read_ms = Some(now);
    }
}

fn full() -> String {
    format!(
        "The note is full ({} KiB). Ask the user to shorten it.",
        NOTE_MAX >> 10
    )
}

/// The project's own note with an agent's line added. Err: it is full.
pub fn project_append(text: &str, line: &str) -> Result<String, String> {
    let out = append_line(text, line);
    if out.len() > NOTE_MAX {
        return Err(full());
    }
    Ok(out)
}

/// A person's edit of the project's note. Err: too long.
pub fn project_replace(text: &str) -> Result<String, String> {
    let t = norm(text);
    if t.len() > NOTE_MAX {
        return Err(full());
    }
    Ok(t)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line(s: &str) -> String {
        dated_line("2026-12-09", s).unwrap()
    }

    #[test]
    fn lines_are_dated_and_folded() {
        assert_eq!(
            dated_line("2026-12-09", "  gpu partition\nrefuses  jobs > 2 days "),
            Some("- 2026-12-09: gpu partition refuses jobs > 2 days".into())
        );
        assert_eq!(dated_line("2026-12-09", " \n "), None);
        assert_eq!(
            dated_line("d", &"x".repeat(900)).unwrap().len(),
            4 + 1 + LINE_MAX
        );
    }

    #[test]
    fn appends_and_edits_without_a_change_there() {
        let mut a = About::default();
        a.read("Accounts: lab-a\n", 1);
        a.append(line("use -p gpu for GPUs")).unwrap();
        assert_eq!(
            a.shown(),
            "Accounts: lab-a\n- 2026-12-09: use -p gpu for GPUs"
        );
        a.replace("Accounts: lab-a, lab-b\n- 2026-12-09: use -p gpu for GPUs")
            .unwrap();
        let out = a.prepare("Accounts: lab-a").unwrap();
        assert_eq!(
            out,
            "Accounts: lab-a, lab-b\n- 2026-12-09: use -p gpu for GPUs"
        );
        assert!(!a.written(Some("Accounts: lab-a\n"), 5));
        assert!(!a.waiting());
        assert_eq!(a.text, out);
        assert_eq!(a.read_ms, Some(5));
    }

    #[test]
    fn a_change_on_the_hpc_is_never_lost() {
        let mut a = About::default();
        a.read("Rules: no jobs on login nodes", 1);
        // A person here adds a line at the end while not connected...
        a.replace("Rules: no jobs on login nodes\nScratch: /scratch/u")
            .unwrap();
        a.append(line("a100 nodes need --gres=gpu:a100")).unwrap();
        // ...and meanwhile another project changed the note there.
        let there = "Rules: no jobs on login nodes\nData: /data/lab";
        let out = a.prepare(there).unwrap();
        assert_eq!(
            out,
            "Rules: no jobs on login nodes\nData: /data/lab\nScratch: /scratch/u\n- 2026-12-09: a100 nodes need --gres=gpu:a100"
        );
        // A whole rewrite against a changed note keeps both texts.
        let mut b = About::default();
        b.read("old text", 1);
        b.replace("completely new").unwrap();
        assert_eq!(
            b.prepare("old text, edited there").unwrap(),
            "old text, edited there\n\ncompletely new"
        );
    }

    #[test]
    fn a_write_that_raced_another_is_written_again() {
        let mut a = About::default();
        a.read("v1", 1);
        a.append(line("ours")).unwrap();
        let sent = a.prepare("v1").unwrap();
        assert_eq!(sent, "v1\n- 2026-12-09: ours");
        // Just before our write landed, someone wrote v2 there.
        assert!(a.written(Some("v2"), 9));
        assert!(a.waiting());
        let again = a.prepare(&a.text.clone()).unwrap();
        assert_eq!(again, "v2\n- 2026-12-09: ours");
        assert!(!a.written(Some("v2"), 10));
        assert_eq!(a.text, "v2\n- 2026-12-09: ours");
        // A change made while a write was on its way stays waiting.
        a.append(line("one")).unwrap();
        a.prepare(&a.text.clone()).unwrap();
        a.append(line("two")).unwrap();
        assert!(a.written(Some("v2\n- 2026-12-09: ours"), 11));
        assert_eq!(a.ops.len(), 1);
    }

    #[test]
    fn a_failed_write_keeps_everything_waiting() {
        let mut a = About::default();
        a.append(line("x")).unwrap();
        a.prepare("").unwrap();
        assert!(!a.written(None, 3));
        assert!(a.waiting());
        assert!(a.sending.is_none());
    }

    #[test]
    fn caps_are_said_plainly() {
        let mut a = About::default();
        a.read(&"x".repeat(NOTE_MAX - 10), 1);
        assert!(a
            .append(line("this line does not fit"))
            .unwrap_err()
            .contains("32 KiB"));
        assert!(a.replace(&"y".repeat(NOTE_MAX + 1)).is_err());
        let mut b = About::default();
        b.replace(&"z".repeat(NOTE_MAX)).unwrap();
        assert!(b.prepare(&"w".repeat(MERGED_MAX)).is_err());
        assert!(b.problem.is_some());
        assert!(project_append(&"p".repeat(NOTE_MAX), "- d: x").is_err());
        assert_eq!(project_append("a", "- d: x").unwrap(), "a\n- d: x");
        assert_eq!(project_append("a\n- d: x", "- d: x").unwrap(), "a\n- d: x");
    }
}
