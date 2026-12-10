# HPC for Chimaera

A [Chimaera](https://github.com/martinappberg/chimaera) workbench plugin for the HPCs a project uses for compute: clusters and plain servers. It keeps two notes on each, tells you and your agents whether each is connected, and shows your Slurm jobs there. Agents do the work in their own terminals; this plugin gives them the context and the ssh command.

## What the user sees

The **HPC** tab (a row in the sidebar) starts empty, with one line and **Add an HPC…**. Each HPC is a section that says what it is and whether it is connected:

- **The HPC this project runs on**, when the workspace itself is on a Slurm cluster, comes first, marked "this project runs here". It can't be removed and needs no connection. It is found once, by running `squeue --version` here; its name is the cluster's own (`scontrol show config`), else "this cluster".
- **Other HPCs** are added by their ssh name (a `Host` in your ssh config, or `user@host`). Adding one installs nothing and contacts nothing. **Connect** opens an ordinary ssh connection (a control master, `ControlPersist=2h`) that agents share, so nobody signs in twice. If ssh asks for a password, a code or to accept a host key, the question shows in the HPC's row and your answer goes only to ssh (the plugin never sees it); **Cancel** stops it. A host behind a ProxyJump connects the same way. The terminal command stays as a fallback, for a Chimaera that can't show the question or when a sign-in did not finish. **Disconnect** closes only a connection this plugin opened; one opened by your own ssh config or by Chimaera's own `chimaera connect` (found only at its default place, `~/.chimaera/cm/`) says "opened elsewhere". Nothing ever reconnects by itself. When a connection's socket can't be named exactly (a host behind a ProxyJump whose ssh config could not be read), nothing runs over it from here and the view says to use a terminal.
- **About this HPC** is one note shared by every project that uses that HPC. It lives on the HPC, in `~/.chimaera/hpc-about.md` in your home there. While the HPC is not connected the view shows the last copy and when it was read; changes made meanwhile are kept and written once it is connected. A change is written only over the text it was read as: the save compares the file's checksum there first, and if it changed (another project wrote meanwhile) it writes nothing, merges onto what is there and tries again. A note that is not plain UTF-8 text, or over 64 KiB, is never rewritten from here. **This project** is a second note, kept with the project. Each note is at most 32 KiB, and shows read-only until you press **Edit**; your Save replaces only the text you began from, so a line an agent added while you typed stays.
- **One HPC is open at a time**: its notes and jobs show; the others show their state and controls, with **Show notes and jobs**. Lists start at 50 rows with **Show more** (up to 200), and times are clock times on the HPC's clock (`As of 2:20 pm`).
- **Slurm jobs**: running and waiting jobs in plain words (`Waiting: other jobs have priority`, `Running on node-12 · 1 h left`), an array as one row, with **Log** and **Cancel** (Cancel asks first, says when it cancels every task of an array, and only you can press it). When Slurm no longer knows a job, its log path is Slurm's default name, shown as a guess. Finished jobs of the last two days say how they ended, how long they ran, and what they used against what they asked for (`used 6 of 64 GB · 2 of 16 CPUs`). On the HPC the project runs on, jobs whose folder is inside the workspace come first and the rest are folded under "Your other jobs". Where the cluster keeps no accounting, the view says so once.
- **Requests** from agents (add an HPC, connect one) show at the top with **Accept** and **Decline**.

## What agents get

- **`hpc_list`**: the HPCs, whether each is connected, the ssh command for a connected one (plain `ssh <host>` when your own config's connection is the open one), and both notes. For a connection this plugin or Chimaera opened, it also gives the scp and rsync options that use the same socket.
- **`hpc_note {hpc, about, text}`**: adds one dated line to the note about the HPC (`about: "hpc"`) or to this project's note (`about: "project"`).
- **`slurm_jobs {hpc?, job?}`**: the jobs there, or one job, from an answer at most a minute old that every caller shares.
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
