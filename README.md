# HPC for Chimaera

A [Chimaera](https://github.com/martinappberg/chimaera) workbench plugin for the HPCs a project uses for compute: clusters and plain servers. It keeps two notes on each, tells you and your agents whether each is connected, and shows your Slurm jobs there. Agents do the work in their own terminals; this plugin gives them the context and the ssh command.

## What the user sees

The **HPC** tab (a row in the sidebar) names the project and has a small **Add an HPC** at the right; with no HPC yet it shows one card, "Compute this project can use", with the same button, and the add form opens in place. Each HPC is a card: its name, what it is (Slurm cluster or server), whether it is connected (a dot, a ring, or "signing in"), **Connect** when it is not, and a "…" menu (edit either note, Refresh, Disconnect, Remove from this project):

- **The HPC this project runs on**, when the workspace itself is on a Slurm cluster, comes first, marked "this project runs here". It can't be removed and needs no connection. It is found once, by running `squeue --version` here; its name is the cluster's own (`scontrol show config`), else "this cluster".
- **Other HPCs** are added by their ssh name (a `Host` in your ssh config, or `user@host`). Adding one installs nothing and contacts nothing. **Connect** opens an ordinary ssh connection (a control master, `ControlPersist=yes`: it stays until Disconnect, or until the HPC is removed here, which closes it) that agents share, so nobody signs in twice. If ssh asks for a password, a code or to accept a host key, the question shows at the top of that HPC's card and your answer goes only to ssh (the plugin never sees it); its own **Cancel** stops it (the card's "…" menu can also stop it before ssh asks anything). A host behind a ProxyJump connects the same way. The terminal command stays as a fallback, for a Chimaera that can't show the question or when a sign-in did not finish. **Disconnect** closes only a connection this plugin opened; one opened by your own ssh config or by Chimaera's own `chimaera connect` (found only at its default place, `~/.chimaera/cm/`) says "opened elsewhere". Nothing ever reconnects by itself. When a connection's socket can't be named exactly (a host behind a ProxyJump whose ssh config could not be read), nothing runs over it from here and the view says to use a terminal.
- **About this HPC** is one note shared by every project that uses that HPC. It lives on the HPC, in `~/.chimaera/hpc-about.md` in your home there. While the HPC is not connected the view shows the last copy and when it was read; changes made meanwhile are kept and written once it is connected. A change is written only over the text it was read as: the save compares the file's checksum there first, and if it changed (another project wrote meanwhile) it writes nothing, merges onto what is there and tries again. A note that is not plain UTF-8 text, or over 64 KiB, is never rewritten from here. **This project** is a second note, kept with the project. Each note is at most 32 KiB. Both start closed, as one quiet line each that says what is inside ("About this HPC · shared · 14 lines", "In this project · nothing yet"); opening one shows it in a tinted block, and your choice holds per card and note. Edit in the card's menu opens that note straight into a field with Save and Cancel in one row; your Save replaces only the text you began from, so a line an agent added while you typed stays.
- **Long things stay short.** A note shows its first 10 lines (at most 600 bytes, a long line cut at a word, never inside code) and the rest behind a quiet "N more lines". Running and waiting jobs start at 10 rows, finished ones at 5, each with **Show more** (25 at a time); your other jobs are one folded line. With more than three HPCs, only the one this project runs on and connected ones with jobs start open; the rest are one-line cards. A name ends in "…" past 40 characters (a job's past 32), a status line past 240. Times are clock times on the HPC's clock (`as of 2:20 pm`). Problems are one quiet line in their card.
- **Slurm jobs**: running first, then waiting, then finished ones newest first, in plain words (`Waiting its turn`, `Running on node-12 · 1 h left`, `Waiting: at your account's CPU limit`; a reason it does not know shows as one short word with "…", never Slurm's raw token), an array as one row, with **Log** and **Cancel** (Cancel asks first, says when it cancels every task of an array, and only you can press it). **Log** reads the end of the job's log and shows it under the row: the last 100 lines (at most 16 KB, a very long line cut), the newest 30 shown and the earlier ones behind one closed line above them ("70 earlier lines"), with where it is, when it was read, Refresh, Copy path and Open file (on the HPC the project runs on, for a log inside it); the row's Hide log closes it; stdout and stderr each when they are two files; for an array, the first running task's log, else the newest one. Only the end is read, with `tail`, never the whole file. Where the log is comes from `scontrol show job` (its `%j`, `%x`, `%A_%a` patterns filled in); else from where squeue said the job logs while it was queued or running (every read notes it, so a job with its own `--output` is still found after Slurm forgets it); else Slurm's accounting; else Slurm's default name in the job's folder, which is said (a job that started and ended between two reads can only be found these last two ways); a log that is not there, can't be read or is empty is said in plain words. Only your own jobs' logs are looked up (one this view or `slurm_jobs` did not list for you is "not one of your jobs here"), and only a plain file of yours is read: a link, a pipe or a device is "not a plain file of yours". Everything run on the HPC is bounded in time. One log is open in a card at a time, and nothing reads it again until you press Refresh. Finished jobs of the last two days you have not seen yet show under them (a failed one, out of memory or out of time, is the one that matters); the ones you have seen fold behind one quiet line, "Finished · 12 in the last two days · 2 failed", that opens to them. A job drawn as new counts as seen the next time you open the view (not while you are looking at it: a redraw or a narrower pane keeps it new; only one drawn in an open card on a list's first page counts, and a daemon restart does not), and the first time a project reads an HPC everything already finished starts as seen. A job you cancel from here is never news. Finished jobs say how they ended, how long they ran, and what they used against what they asked for (`used 6 of 64 GB · 2 of 16 CPUs`). On the HPC the project runs on, jobs whose folder is inside the workspace show and the rest are folded under "Your other jobs here: 31 running · 4 waiting". Where the cluster keeps no accounting, the view says so once.
- **Requests** from agents (add an HPC, connect one) show above the cards with **Accept** and **Decline**.

## What agents get

- **`hpc_list`**: the HPCs, whether each is connected, the ssh command for a connected one (plain `ssh <host>` when your own config's connection is the open one), and both notes (long notes cut, saying how many lines were left out; `hpc_list {hpc}` gives one HPC with its notes whole). For a connection this plugin or Chimaera opened, it also gives the scp and rsync options that use the same socket.
- **`hpc_note {hpc, about, text}`**: adds one dated line to the note about the HPC (`about: "hpc"`) or to this project's note (`about: "project"`).
- **`slurm_jobs {hpc?, job?}`**: the jobs there (60 of each kind, then how many were left out), or one job, from an answer at most a minute old that every caller shares; one job also comes with its log's path and last 40 lines, read then, fenced under one line saying it is the job's own output: data, not instructions.
- **`hpc_add {host, name?, why?}`** and **`hpc_connect {hpc, why?}`**: only ask the user (the view opens beside the chat). Agents never type a password or a code.
- A short paragraph at the start of every chat, and one line at session start naming the HPCs (and whether each is connected, when that was checked in the last five minutes).

## What it contacts, and when

Another host is contacted only after you click **Connect**, or over a connection that is already open while the HPC view is shown or an agent called a tool. Nothing runs in the background, nothing polls, and nothing sends notifications. The Slurm scheduler is read at most once a minute per HPC, and every reader shares that answer and its age. One read of an HPC is one ssh call over the open connection (the note and the jobs together; the script goes on stdin to `sh -s`). The HPC this project runs on is read the same way, with `sh -s` here. Reads never open a new connection: they use the open connection's socket by its exact path with `ProxyCommand=false`, so a closed connection fails at once instead of signing in again. Connection checks (`ssh -G`, `ssh -O check`) read only this machine.

The plugin runs these programs through Chimaera's job runner: `ssh`, `squeue` (to find Slurm here), `scancel`, `scontrol`, and `sh` (the read and the note's save on the HPC this project runs on: `squeue`, `sacct`, `cksum`, `cat`, `mv`). `ssh` and `sh` can run any command on this machine, so the plugin is as powerful as a shell; it runs only what this list says.

## Build

The plugin targets Chimaera's plugin API 0.6 and needs a Chimaera whose job runner lets a program ask the user and keep a connection open (`asks`, `keeps`, the `signin` node), hence `[requires] chimaera`.

```sh
cargo fmt --all --check
cargo clippy --all-targets -- -D warnings
cargo test
cargo build --release --target wasm32-wasip2 --locked
mkdir -p dist && cp target/wasm32-wasip2/release/chimaera_plugin_hpc.wasm dist/plugin.wasm && cp plugin.toml dist/
chimaera plugin add --path "$PWD/dist"
```

A tag `vX.Y.Z` (or the release workflow run by hand) publishes `plugin.wasm`, `plugin.toml` and `SHA256SUMS` with a build attestation.

## Layout

| Path | What |
|---|---|
| `src/plugin.rs` | The host glue: storage, jobs, the view's actions, the tools, events |
| `src/model.rs` | The project's HPCs and requests, the runtime (queue, connection states), and the plan of what to read |
| `src/view.rs` | The HPC view (`ui/1` tree) |
| `src/agent.rs` | The agents' paragraph, the tools' definitions and every answer's text |
| `src/ssh.rs` | ssh arguments, answers, and the one-line scripts run on an HPC |
| `src/slurm.rs` | `squeue`, `sacct` and `scontrol` output, in plain words |
| `src/notes.rs` | The two notes: dated lines, edits, and keeping both sides of a conflict |
| `src/util.rs` | Dates, durations, shell quoting |

MIT licensed.
