# HPC for Chimaera

A [Chimaera](https://github.com/martinappberg/chimaera) workbench plugin for the HPCs a project uses for compute: clusters and plain servers. It keeps two notes on each, tells you and your agents whether each is connected, and shows your Slurm jobs there. Agents do the work in their own terminals; this plugin gives them the context and the ssh command.

## What the user sees

The **HPC** tab (a row in the sidebar) starts empty, with one line and **Add an HPC…**. Each HPC is a section that says what it is and whether it is connected:

- **The HPC this project runs on**, when the workspace itself is on a Slurm cluster, comes first, marked "this project runs here". It can't be removed and needs no connection. It is found once, by running `squeue --version` here; its name is the cluster's own (`scontrol show config`), else "this cluster".
- **Other HPCs** are added by their ssh name (a `Host` in your ssh config, or `user@host`). Adding one installs nothing and contacts nothing. **Connect** opens an ordinary ssh connection (a control master, `ControlPersist=2h`) that agents share, so nobody signs in twice. If the HPC needs a password or a code, the view shows the command to run in a terminal, with **Copy** and **Check again**; you type the password yourself. **Disconnect** closes only a connection this plugin opened; one opened by your own ssh config or by Chimaera says "opened elsewhere". Nothing ever reconnects by itself.
- **About this HPC** is one note shared by every project that uses that HPC. It lives on the HPC, in `~/.chimaera/hpc-about.md` in your home there. While the HPC is not connected the view shows the last copy and its age; changes made meanwhile are kept and written at the next connected read, and if the file changed there in between, both sides are kept. **This project** is a second note, kept with the project. Each note is at most 32 KiB.
- **Slurm jobs**: running and waiting jobs in plain words (`Waiting: other jobs have priority`, `Running on node-12 · 1 h left`), an array as one row, with **Log** and **Cancel** (Cancel asks first, and only you can press it). Finished jobs of the last two days say how they ended, how long they ran, and what they used against what they asked for (`used 6 of 64 GB · 2 of 16 CPUs`). On the HPC the project runs on, jobs whose folder is inside the workspace come first and the rest are folded under "Your other jobs". Where the cluster keeps no accounting, the view says so once.
- **Requests** from agents (add an HPC, connect one) show at the top with **Accept** and **Decline**.

## What agents get

- **`hpc_list`**: the HPCs, whether each is connected, the ssh command for a connected one (plain `ssh <host>` when your own config's connection is the open one), and both notes.
- **`hpc_note {hpc, about, text}`**: adds one dated line to the note about the HPC (`about: "hpc"`) or to this project's note (`about: "project"`).
- **`slurm_jobs {hpc?, job?}`**: the jobs there, or one job, from an answer at most a minute old that every caller shares.
- **`hpc_add {host, name?, why?}`** and **`hpc_connect {hpc, why?}`**: only ask the user (the view opens beside the chat). Agents never type a password or a code.
- A short paragraph at the start of every chat, and one line at session start naming the HPCs and whether each is connected.

## What it contacts, and when

Another host is contacted only after you click **Connect**, or over a connection that is already open while the HPC view is shown or an agent called a tool. Nothing runs in the background, nothing polls, and nothing sends notifications. The Slurm scheduler is read at most once a minute per HPC, and every reader shares that answer and its age. One read of an HPC is one ssh call over the open connection (the note and the jobs together). Reads never open a new connection: they use the open connection's socket by its exact path with `ProxyCommand=false`, so a closed connection fails at once instead of signing in again. Connection checks (`ssh -G`, `ssh -O check`) read only this machine.

The plugin runs these programs through Chimaera's job runner: `ssh`, `squeue`, `sacct`, `scancel`, `scontrol`, and `printenv`, `cat`, `mkdir` and `tee` (for the user name, the home folder, and the shared note on the HPC the project runs on).

## Build

The plugin targets Chimaera's plugin API 0.6.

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
