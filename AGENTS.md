# Working on this plugin

A Chimaera workbench plugin (API 0.6, sandboxed: `[access]` none, one tab view, five agent tools, programs run through the host's job runner). Read [README.md](README.md) for what it does and the layout, and Chimaera's `docs/agent-guides/plugins.md` for the platform.

- **Pure logic, native tests.** Everything except `src/plugin.rs` is pure and tested natively. A `host::*` or `platform::*` call in a native test aborts the test binary. Put a decision in a pure module with a test, never in the glue.
- **Never automatic.** Another host is contacted only after the user's Connect, or over an already-open master while the view is shown (`Runtime::shown_ms`) or an agent called a tool. Never from a hook, never on a timer, never by opening a connection. Scheduler reads keep the 60 s floor per HPC (`READ_FLOOR_MS`), and the view starts work by itself at most once a minute after the last work drained (`Runtime::auto_due`), so a re-render never polls.
- **Reads never connect.** `ssh::over_master_args` passes the master's literal socket path (the `%C` hash from `ssh -G`), `ControlMaster=no` and `ProxyCommand=false`: `ControlMaster=no` alone falls back to a new connection when the socket is gone. A command-line ProxyCommand changes the `%C` hash, which is why the path is literal.
- **Facts measured on a local sshd** (the job runner kills the job's whole process group when the job ends): a master opened in a job survives that, but inherits the job's CPU limit (wall time + 30 s, hence `wall_s = 600` for Connect) and `nice 10`; a master for a ProxyJump/ProxyCommand host dies with the job (its proxy is in the group), so such a host is connected from a terminal only.
- **One chain job at a time.** `Runtime::pending` runs one step after another; an agent's tool may start a few directly (`FLIGHTS_MAX`) and wait on the last. A remote HPC's reads are one ssh call (`ssh::read_script`).
- **Anything placed in a remote command is shell-quoted** (`util::sq`), hosts are validated (`ssh::valid_host`) and passed as one argument after `--`, and job ids are checked (`slurm::valid_job_id`).
- **Words.** "HPC", never "remote"; plain and short. No real cluster names anywhere: use `alpha`, `gpu-cluster`, `node-12`.
- **Bounds.** At most 200 rows in a list, the memory state under 64 KiB, the tree under 256 KiB; `view::tests` checks every state against the host's `ui/1` rules.
- **The view re-seeds a text field when it is drawn again**, so `invalidate` only when what it shows changed (`Runtime::stamp`), never for an age.
- **Checks before a commit:** `cargo +1.99.1 fmt --all --check`, `cargo +1.99.1 clippy --all-targets -- -D warnings`, `cargo +1.99.1 test`, `cargo +1.99.1 build --release --target wasm32-wasip2 --locked`.
