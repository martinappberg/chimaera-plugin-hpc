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

use crate::util::{cksum, cksum_size, clip, norm};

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
    /// The file's POSIX `cksum` (`CRC:SIZE`) as last read or written, or
    /// `none` (no file there); None: never read. A write replaces the file
    /// only while it still has this sum.
    #[serde(default)]
    pub sum: Option<String>,
    /// Why the note there is not rewritten (too long, or not UTF-8 text):
    /// this project's changes are kept here and shown, never written.
    #[serde(default)]
    pub locked: Option<String>,
    /// The HPC's clock, minutes east of UTC (from its `date +%z`).
    #[serde(default)]
    pub offset_min: Option<i32>,
    /// Changes not yet written to the HPC, oldest first.
    #[serde(default)]
    pub ops: Vec<Op>,
    #[serde(default)]
    pub next_id: u64,
    /// A write on its way: the text sent, the last op it carries, and the
    /// sum the file has once it lands.
    #[serde(default)]
    pub sending: Option<Sending>,
    /// Writes that found the note changed under them, in a row.
    #[serde(default)]
    pub retries: u32,
    /// Why the last write could not be made, for the view.
    #[serde(default)]
    pub problem: Option<String>,
    /// The text a person began editing from: their Save replaces that, so
    /// what agents added meanwhile stays.
    #[serde(default)]
    pub edit_base: Option<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Sending {
    pub text: String,
    pub upto: u64,
    pub sum: String,
}

/// The bytes a note is written as: its text and one final newline.
pub fn wire(text: &str) -> String {
    if text.is_empty() {
        String::new()
    } else {
        format!("{text}\n")
    }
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

/// A person's edit (`base` → `text`) applied to `current`. When `current`
/// is `base` with lines added at its end (an agent's note meanwhile), those
/// lines follow the edit. Otherwise the HPC's text stays and theirs goes
/// below it (only what they added, when they only added at the end).
pub fn apply_edit(current: &str, base: &str, text: &str) -> String {
    let (out, base, text) = (norm(current), norm(base), norm(text));
    if out == base || out.is_empty() {
        return text;
    }
    if out == text || out.contains(&text) {
        return out;
    }
    // Lines added at the end only: a prefix that ends on a line's end.
    let after = |whole: &str, start: &str| -> Option<String> {
        let rest = whole.strip_prefix(start)?;
        (start.is_empty() || rest.starts_with('\n'))
            .then(|| rest.trim_start_matches('\n').to_string())
    };
    if let Some(theirs) = after(&out, &base) {
        return if text.is_empty() {
            theirs
        } else {
            format!("{text}\n{theirs}")
        };
    }
    if let Some(added) = after(&text, &base).filter(|_| !base.is_empty()) {
        return if added.is_empty() {
            out
        } else {
            format!("{out}\n{added}")
        };
    }
    format!("{out}\n\n{text}")
}

/// `ops` applied to `current`, the note as the HPC holds it now.
pub fn merge(current: &str, ops: &[Op]) -> String {
    let mut out = norm(current);
    for op in ops {
        match &op.kind {
            OpKind::Append { line } => out = append_line(&out, line),
            OpKind::Replace { base, text } => out = apply_edit(&out, base, text),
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

    /// A person starts editing what they are shown.
    pub fn begin_edit(&mut self) {
        self.edit_base = Some(self.shown());
    }

    /// A person's edit of what they were shown when they began.
    pub fn replace(&mut self, text: &str) -> Result<(), String> {
        let text = norm(text);
        if text.len() > NOTE_MAX {
            return Err(full());
        }
        let base = self.edit_base.take().unwrap_or_else(|| self.shown());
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

    /// Whether a write may go out now: changes wait, the note was read (so
    /// its sum is known) and it may be rewritten.
    pub fn writable(&self) -> bool {
        self.waiting() && self.sum.is_some() && self.locked.is_none() && self.sending.is_none()
    }

    /// The text to write now (the waiting changes on the copy last read)
    /// and the sum the file must still have. Err: it can't be written.
    pub fn prepare(&mut self) -> Result<(String, String), String> {
        let expect = match (&self.sum, &self.locked) {
            (_, Some(why)) => return Err(why.clone()),
            (None, _) => return Err("not read yet".into()),
            (Some(sum), None) => sum.clone(),
        };
        let text = merge(&self.text, &self.ops);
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
            sum: cksum(wire(&text).as_bytes()),
        });
        Ok((text, expect))
    }

    /// The write landed. True when more changes wait (made meanwhile).
    pub fn written(&mut self, now: u64) -> bool {
        let Some(sent) = self.sending.take() else {
            return false;
        };
        self.text = norm(&sent.text);
        self.sum = Some(sent.sum);
        self.read_ms = Some(now);
        self.ops.retain(|o| o.id > sent.upto);
        self.retries = 0;
        self.problem = None;
        !self.ops.is_empty()
    }

    /// The note had changed there, so nothing was written: `current` (with
    /// `sum`) is what it holds now. True when it should be written again
    /// (this project's changes merged onto it); a note that keeps changing
    /// gives up after three tries and waits for the next read.
    pub fn changed(&mut self, current: &str, sum: &str, now: u64) -> bool {
        self.sending = None;
        self.read(current, sum, now);
        self.retries += 1;
        if self.retries > 3 {
            self.problem = Some(
                "The note keeps changing on the HPC; this project's changes wait for the next read."
                    .into(),
            );
            return false;
        }
        self.writable()
    }

    /// The write did not happen (the HPC could not be reached, or failed).
    pub fn failed(&mut self) {
        self.sending = None;
    }

    /// The note as just read from the HPC, with its sum (`none`: there is
    /// no file). A note over [`MERGED_MAX`] or not UTF-8 is shown but never
    /// rewritten: rewriting would cut it or change its bytes.
    pub fn read(&mut self, text: &str, sum: &str, now: u64) {
        self.text = norm(clip(text, MERGED_MAX));
        self.sum = Some(sum.to_string());
        self.read_ms = Some(now);
        self.locked = if cksum_size(sum).is_some_and(|n| n > MERGED_MAX as u64) {
            Some(format!(
                "The note there is over {} KiB, so it is not rewritten from here; shorten it there. This project's changes are kept here.",
                MERGED_MAX >> 10
            ))
        } else if text.contains('\u{FFFD}') {
            Some("The note there is not plain UTF-8 text, so it is not rewritten from here. This project's changes are kept here.".into())
        } else {
            None
        };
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
/// The project's note after a person's edit: `text` replaces `base`, what
/// they began from, in `current` (an agent's line added meanwhile stays).
pub fn project_replace(current: &str, base: &str, text: &str) -> Result<String, String> {
    if norm(text).len() > NOTE_MAX {
        return Err(full());
    }
    let t = apply_edit(current, base, text);
    if t.len() > NOTE_MAX {
        return Err(full());
    }
    Ok(t)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_agents_line_written_while_a_person_edits_stays() {
        let mut a = About::default();
        a.read("Scratch is purged.", "1:19", 1);
        a.begin_edit();
        // An agent's line, written there while the person types.
        a.append("- 2026-12-09: login node kills long jobs.".into())
            .unwrap();
        let (sent, _) = a.prepare().unwrap();
        a.written(2);
        assert!(sent.ends_with("long jobs."));
        a.replace("Scratch is purged after 90 days.").unwrap();
        assert_eq!(
            a.shown(),
            "Scratch is purged after 90 days.\n- 2026-12-09: login node kills long jobs."
        );
        // The project's note, the same way.
        assert_eq!(
            project_replace("Account: a\n- line", "Account: a", "Account: b").unwrap(),
            "Account: b\n- line"
        );
        // From an empty note.
        assert_eq!(apply_edit("- line", "", "Mine"), "Mine\n- line");
    }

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

    fn read(a: &mut About, text: &str, now: u64) {
        let sum = if text.is_empty() {
            "none".to_string()
        } else {
            cksum(text.as_bytes())
        };
        a.read(text, &sum, now);
    }

    #[test]
    fn appends_and_edits_without_a_change_there() {
        let mut a = About::default();
        read(&mut a, "Accounts: lab-a\n", 1);
        a.append(line("use -p gpu for GPUs")).unwrap();
        assert_eq!(
            a.shown(),
            "Accounts: lab-a\n- 2026-12-09: use -p gpu for GPUs"
        );
        a.replace("Accounts: lab-a, lab-b\n- 2026-12-09: use -p gpu for GPUs")
            .unwrap();
        let (out, expect) = a.prepare().unwrap();
        assert_eq!(expect, cksum(b"Accounts: lab-a\n"));
        assert_eq!(
            out,
            "Accounts: lab-a, lab-b\n- 2026-12-09: use -p gpu for GPUs"
        );
        assert!(!a.written(5));
        assert!(!a.waiting());
        assert_eq!(a.text, out);
        assert_eq!(a.read_ms, Some(5));
        // The next write expects exactly the bytes just written.
        assert_eq!(
            a.sum.as_deref(),
            Some(cksum(wire(&out).as_bytes()).as_str())
        );
    }

    #[test]
    fn nothing_is_written_before_a_read() {
        let mut a = About::default();
        a.append(line("x")).unwrap();
        assert!(a.waiting() && !a.writable());
        assert_eq!(a.prepare().unwrap_err(), "not read yet");
        read(&mut a, "", 2);
        assert!(a.writable());
        assert_eq!(a.prepare().unwrap().1, "none");
    }

    #[test]
    fn a_change_on_the_hpc_is_never_lost() {
        let mut a = About::default();
        read(&mut a, "Rules: no jobs on login nodes", 1);
        // A person here adds a line at the end while not connected...
        a.replace("Rules: no jobs on login nodes\nScratch: /scratch/u")
            .unwrap();
        a.append(line("a100 nodes need --gres=gpu:a100")).unwrap();
        // ...and meanwhile another project changed the note there: the
        // write finds another sum, sends nothing, and merges onto theirs.
        a.prepare().unwrap();
        let there = "Rules: no jobs on login nodes\nData: /data/lab\n";
        assert!(a.changed(there, &cksum(there.as_bytes()), 3));
        let (out, expect) = a.prepare().unwrap();
        assert_eq!(expect, cksum(there.as_bytes()));
        assert_eq!(
            out,
            "Rules: no jobs on login nodes\nScratch: /scratch/u\nData: /data/lab\n- 2026-12-09: a100 nodes need --gres=gpu:a100"
        );
        // A whole rewrite against a changed note keeps both texts.
        let mut b = About::default();
        read(&mut b, "old text", 1);
        b.replace("completely new").unwrap();
        b.prepare().unwrap();
        assert!(b.changed("old text, edited there", "1:22", 2));
        assert_eq!(
            b.prepare().unwrap().0,
            "old text, edited there\n\ncompletely new"
        );
    }

    #[test]
    fn racing_writers_converge_instead_of_flipping() {
        // Another writer changes the note twice while ours is in flight;
        // each time we merge onto what is really there, never back to an
        // older text, and the other side's lines survive every round.
        let mut a = About::default();
        read(&mut a, "v1", 1);
        a.append(line("ours")).unwrap();
        a.prepare().unwrap();
        assert!(a.changed("v1\ntheirs-1", "11:12", 2));
        let (t, e) = a.prepare().unwrap();
        assert_eq!(
            (t.as_str(), e.as_str()),
            ("v1\ntheirs-1\n- 2026-12-09: ours", "11:12")
        );
        assert!(a.changed("v1\ntheirs-1\ntheirs-2", "22:22", 3));
        let (t, e) = a.prepare().unwrap();
        assert_eq!(e, "22:22");
        assert_eq!(t, "v1\ntheirs-1\ntheirs-2\n- 2026-12-09: ours");
        assert!(!a.written(4));
        assert_eq!(a.text, t);
        assert_eq!(a.retries, 0);
        // A change made while a write was on its way stays waiting.
        a.append(line("one")).unwrap();
        a.prepare().unwrap();
        a.append(line("two")).unwrap();
        assert!(a.written(5));
        assert_eq!(a.ops.len(), 1);
        // A note that keeps changing gives up, keeping our changes.
        a.prepare().unwrap();
        for i in 0..3 {
            assert!(a.changed(&format!("x{i}"), &format!("{i}:2"), 6));
            a.prepare().unwrap();
        }
        assert!(!a.changed("x9", "9:2", 7));
        assert!(a.problem.as_deref().unwrap().contains("keeps changing"));
        assert!(a.waiting());
    }

    #[test]
    fn a_failed_write_keeps_everything_waiting() {
        let mut a = About::default();
        read(&mut a, "", 1);
        a.append(line("x")).unwrap();
        a.prepare().unwrap();
        assert!(!a.writable(), "one write at a time");
        a.failed();
        assert!(a.waiting());
        assert!(a.sending.is_none());
        assert!(a.writable());
    }

    #[test]
    fn notes_that_cannot_be_rewritten_are_left_alone() {
        let mut a = About::default();
        a.read("start of a long note", &format!("1:{}", MERGED_MAX + 1), 1);
        a.append(line("x")).unwrap();
        assert!(!a.writable());
        assert!(a.prepare().unwrap_err().contains("over 64 KiB"));
        let mut b = About::default();
        b.read("caf\u{FFFD} bytes", "1:9", 1);
        b.append(line("x")).unwrap();
        assert!(b.prepare().unwrap_err().contains("not plain UTF-8"));
        assert!(b.shown().contains("- 2026-12-09: x"), "kept and shown here");
    }

    #[test]
    fn caps_are_said_plainly() {
        let mut a = About::default();
        read(&mut a, &"x".repeat(NOTE_MAX - 10), 1);
        assert!(a
            .append(line("this line does not fit"))
            .unwrap_err()
            .contains("32 KiB"));
        assert!(a.replace(&"y".repeat(NOTE_MAX + 1)).is_err());
        let mut b = About::default();
        read(&mut b, &"w".repeat(40 << 10), 1);
        b.replace(&"z".repeat(NOTE_MAX)).unwrap();
        b.prepare().unwrap();
        // Someone rewrote it there: both sides together are over the cap.
        let there = "v".repeat(40 << 10);
        assert!(b.changed(&there, &cksum(there.as_bytes()), 2));
        assert!(b.prepare().unwrap_err().contains("over 64 KiB"));
        assert!(b.problem.is_some());
        assert!(project_append(&"p".repeat(NOTE_MAX), "- d: x").is_err());
        assert_eq!(project_append("a", "- d: x").unwrap(), "a\n- d: x");
        assert_eq!(project_append("a\n- d: x", "- d: x").unwrap(), "a\n- d: x");
    }
}
