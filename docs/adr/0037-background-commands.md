# ADR 0037: Background Commands and Completion Notices

Status: accepted

## Decisions

### 1. Explicit background

`shell` owns `background?: boolean`. `background: true` moves the command to background at once, **with no deadline**. `timeout_secs` is ignored. The ack row states "timeout_secs is ignored for background jobs; bound it in the command (`timeout N …`) or stop it with `job kill`". Deadline needs live inside the command (`timeout N …`) or use `job { op: "kill" }`. Foreground `timeout_secs` stays as-is.

### 2. Only the explicit path leads to background

A foreground `shell` call never moves itself to background: background runs only when the model explicitly writes `background: true`. Foreground default timeout is **300 s**, cap **600 s**, unchanged. A long command with no `timeout_secs` (such as `cargo test`) waits in foreground to the default timeout. It ends as timeout at the mark. The result names both rerun paths: larger `timeout_secs` (cap 600) or `background: true`. The `[shell] auto_background_secs` config key is deleted. Old-config occurrences warn one row and ignore. They never error (ADR 0008 skip rules). No threshold parameter is exposed to the model: background wants mean `background: true`.
- `!`/`!!` (ADR 0033) run in foreground only.

### 3. Output

Output files live in the session own directory (`<sessions_dir>/<session-id>.jobs/<id>.out`, dir 0700, file 0600). They sit on the ADR 0020 sandbox-deny list. The model never sees or writes them. Opens use `O_CREAT|O_EXCL|O_NOFOLLOW`. The model sees only job id and the `job` hint (`available through job`). It never sees real paths. It reads only through `job`. The workspace `.radian/jobs/` receives no more writes.

### 3a. Truncated foreground output enters the same registry

A **foreground** `shell` command with truncated results keeps full output in the same session-private directory. It registers in the **same job registry** as one **already settled entry**. Id is a plain job id. State is the command exit state (`exited n` / `signal n` / `timed out`). Output file is the kept full text. The model receives a job id, never a path. `job { op: "read" }` reads it exactly like a background job. No second id shape, no second reader exists.

- It takes no background slot (already settled). It writes no `BackgroundJobStarted`/`BackgroundJobSettled`. Those are background-job durable records. Foreground keeps are live state, dropped with the session.
- Keeps happen only when the caller provides a **session-private directory** (`<sessions_dir>/<session-id>.jobs/`, same root as job output). With no such directory, truncated foreground results register no entry, and the result states dropped byte counts.
- Keeps are bounded: one entry owns a byte cap, the whole session owns total and entry-count caps. Overflow evicts oldest foreground entries first, and their ids later read as unknown. Single entries can truncate at caps too, and results state the truncation.
- Untruncated output registers no entry and keeps no file.
- Normal session close deletes all kept files. The panic path adds no file I/O, and state drops with the session.

### 4. One `job` tool

The model owns **one** background tool: `job { id, op }`, `op` takes three values.

- `read`: reads output of `id`. No range parameter returns the delta since the last read (bounded ring) plus one `[status: …]` row (running / exited n / signal n / killed / timed out). One of `tail_lines` (last N rows), `from_line`/`max_lines` (page by `read` row numbers), or `pattern` (matching rows only, Rust regex) reads the whole file by rows, and the result states total file rows and whether more remain. Background jobs and 3a foreground entries share the same path.
- `wait`: blocks to `id` end or `timeout_ms` (default 30 s, cap 600 s), returns delta and state. Timeout returns `[status: running]` and **never kills the job**. Completion notices (decision 5) also wake the model on arrival. `wait` and notices are two coexisting wait paths.
- `kill`: sends SIGTERM first, SIGKILL after a 3 s grace. The result settles as killed, with no completion notice. Ended jobs are a no-op with a note.
- An explicit-background job that ended by itself (exited or signalled; not stopped) and whose run fits the foreground default timeout (300 s) carries one hint row on the first `read`/`wait` that sees it ended, just before `[status: …]`: `[this job ended after N s; a foreground shell call (default 300 s, max 600 s) returns such a command in one step]`. A job that ran past the default never gets it (background was the right call), a 3a retained entry never gets it, and a later `read` never repeats it. The run time is captured at settle, not read from the clock at read time; the threshold is the foreground default, with no new knob. Completion notices and the `shell`/`job` descriptions are unchanged.

No `list` exists: job ids already live in model context. The human-facing list is the TUI inspector jobs page. `/jobs` opens it. `/tools`, `/mcp`, `/hooks` open their own pages. `/panel` returns to the last page. Left/right keys or Tab switch pages, up/down picks rows, Enter shows detail, Esc closes. Text form stays: `/jobs kill <id>`, `/jobs kill all`, and parameterized queries still print as notice output, scripts and herdr unaffected. The jobs page is read-only, its only write is `k` (one confirm, same path as `/jobs kill`). Ended background jobs and foreground kept entries read through `job` (decision 3a). `/jobs kill` on ended entries is a no-op.

`shell` and `job` descriptions state each rule once, schema parameter notes never repeat descriptions. The `shell` description holds three things only: the program (decision 11), the tier's confinement (in `full`, the one sentence that there is no sandbox), and what a call returns with the process-group kill rule. It gives no advice on when to use another tool and names none, so it is the same text in every tool set; that advice belongs to the role prose (ADR 0036), and a second copy in a tool description that disagrees with the role costs model calls. The rule that background happens only with `background: true` lives in the `background` parameter note. The `job` description leaves the signal timing and the finished-job case to the tool's results. Explicit-background results carry one line "it notifies you on completion; never sleep or poll; with nothing else to do, end the answer". Both tools pin a byte cap by test on compact-JSON `{"name","description","input_schema"}` UTF-8 bytes. `shell` ≤ 1,850 B. `job` ≤ 1,150 B.

Removed names `job_output`, `job_list`, `job_kill`, `shell_output`, and similar stay deleted (ADR 0043 decision 3). Calls receive unknown-tool errors. No acceptance, no new-name hints. Tools only rename or delete directly, never set transition aliases.

### 5. Completion notices

- On completion the shape is fixed. **Busy takes `inject_pending_wake`** (`next_step`, `pending_wake` mark). Mid-turn absorption means context. Turn-end stranding opens its own next turn (ADR 0011 L5). **Idle takes `followup`** (`next_turn`, wakes one turn). Source is **System**, and the message is a notice (`origin = {"kind": "notice", "notice": "job_settled"}`; the orphan report of decision 6 is `"job_orphaned"`): it is rights-neutral (ADR 0011 L2), so a notice absorbed mid-turn leaves the turn's approver in place, and a turn it wakes runs with the effective source of the turn that started the job (recorded at the start), not of whatever turn ran last. Shape reads `background job <id> finished [status: …]. Read its output with job.`
- Self-`wait`ed completions, `job kill`ed jobs, and session-exit settles send no notice.
- Busy-notice wakes count only at turn open. A stranded notice opening the next turn counts **one** wake. Host counts in the inbox pending-wake callback. It never pre-deducts by enqueue count. Absorbed ones never count. A full gate degrades busy notices to `inject_degraded` too (no `pending_wake` mark), same shape as idle-side degrade.
- Wakes pass one sliding-window rate gate: **max 10 wakes per 10 minutes**, overflow degrades to inject-only. The window passing restores automatically, no user message needed. A woken turn absorbs waiting injections, degrade counts clear with it, user-message arrival clears immediately too. Normal worker chains (minute-level wake gaps) never touch the gate. Self-kicking chains ("a woken turn starts one more background command", second-level wake gaps) top out in seconds. `Stop` hook continuations follow the same rate rule with separate counts (ADR 0045 §3).
- Enqueue failure means `followup` / `inject_pending_wake` / `inject_degraded` any returning `Err` (commonly full disk failing journal writes). Retries stay bounded: 3 tries total, gaps about 0.2 s, 1 s. No infinite retries, no one settle blocking other settles long. Failed journal appends never poison the journal (`next_seq` advances only on success), post-recovery space lets retries succeed. Full queues and other transient causes share the retry cover.
- 3 failed tries mark that settle notice lost. It records one lost. Later successful wakes never absorb it. Only user messages clear it. It writes one failure-cause row to the diagnostics directory (best effort; a full disk can fail that write too). It shows one visible stop with the same mechanism as wake caps. TUI shows one notice row (names job id, failure cause, and "send any message to continue"). herdr reports `blocked` with the `job notice lost` label, no command text or output content. The next turn start clears it. `radian exec -p` meeting lost exits 3 and prints one stderr row, same as degraded wakes.
- Same-lane retries only: `followup` failure never falls back to `inject`. Each enqueue writes the journal first (ADR 0001 S1), and a full disk fails the same way.
- Over-large results carry preview plus job id only, and the model takes needed parts through `job read`. Notices count as normal input toward the next request budget.

### 6. Journal and recovery

- Start and end each own one durable record. Records are `BackgroundJobStarted { job_id, command, output }` with `BackgroundJobSettled { job_id, state, duration_ms }`. Both own `critical: false`. No new record types added. 3a foreground entries never write these two records.
- Progress (produced byte counts) is live, never written.
- Restart finds start-without-settle jobs, reports "unknown after crash" once per job, drops them, never resubmits.
- A reopened same session (`--resume`) sweeps its own jobs directory. The registry drops on restart. No registered entries survive restart. One sweep runs after `Jobs::new`. Every plain file and symlink present at that point deletes directly (deletes the link itself, never follows; subdirectories stay put). Sweep failure logs one warn row only, never blocks opening.

### 7. Cancel, exit, and stop signals

- `job kill` takes id. Existing Esc/Ctrl-C cancel kills foreground commands (they belong to the turn). It **never** kills background jobs along the way (background jobs own no turn). Background kills use `job kill` or `/jobs kill`, plus the inspector jobs page (`/jobs` opens it) with `/jobs kill <id>` / `/jobs kill all` (text).
- Normal session exit and panic paths both stop all still-running jobs.
- **Stop signals cover the whole session, never only the process group**. A child calling `setpgid` leaves the job process group but stays in the job session. So every stop path now signals by **session**: `killpg` first, then one signal each to every process with `getsid(pid) == job session id` (macOS `proc_listallpids` + `getsid`, Linux `/proc/<pid>/stat` field 6; `libc` only, no new deps). Covers `job kill`, `/jobs kill <id>`, foreground command timeout/cancel, session exit (with `Drop`), `/jobs kill all`, and leader natural-end cleanup. The paths that honour the grace send `SIGTERM` first and then `SIGKILL` after 3 s: `job kill`, `/jobs kill <id>`, and the foreground timeout and cancellation. The paths that send `SIGKILL` alone are session exit and panic (`Drop` cannot wait), `/jobs kill all` (it runs the same `kill_all` cleanup as session exit), and the leader natural-end cleanup (the leader has already exited).
- **A stop also reaches a descendant that started a session of its own.** When a stop path first signals, it collects the leader's descendant tree **across sessions**. The roots are the leader and every current member of the job session; the walk goes down by parent pid (Linux `/proc/<pid>/stat` field 4 for the parent and field 22 for the start time; macOS `proc_listallpids` + `proc_pidinfo(PROC_PIDTBSDINFO)` `pbi_ppid`, `pbi_start_tvsec` and `pbi_start_tvusec`; `libc` only, no new dependency), and every process found is recorded as `(pid, start time)`. Each signal goes to the session (as above) and to every collected process that is not in the session; before each `kill` of a collected pid its start time is read again, and a process that is gone or whose start time differs (pid reuse) is skipped. The grace paths (foreground timeout and cancellation, `job kill`, `/jobs kill <id>`) send the `SIGTERM` to the session and to the collected set, and after the 3 s grace the `SIGKILL` to the session, to the set collected at the `SIGTERM` moment (a descendant whose parent died on `SIGTERM` is a child of pid 1 by then, and no fresh walk finds it), and to whatever a fresh walk from the roots finds then. The paths that send `SIGKILL` alone (session exit and `Drop`, panic, `/jobs kill all`) collect and signal once. The leader natural-end cleanup is unchanged: the leader has already exited, its children are reparented, and no tree walk finds them. The walk never includes radian itself or an ancestor of radian. The pid-reuse guard stays: the walk and the session signal happen only while the leader is unreaped, under the `reaped` lock; a collected pid is guarded by its own start time, so the `SIGKILL` pass still reaches the set collected at `SIGTERM` when the supervisor reaped the leader during the grace. Out of scope: a process that left the tree before the stop (a double fork to pid 1, a daemon), and no subreaper (`PR_SET_CHILD_SUBREAPER`) is set. A process in uninterruptible sleep (D state) gets the `SIGKILL` queued and dies when its I/O returns; nothing waits for it.

### 8. Sandbox and approval

Jobs start under current-tier sandbox and approval rules (one approval covers the whole command lifetime). Background changes no tier, skips no deny rules, and routes around nothing through "read output later". Approval and sandbox already happened at start. Completion notices add no rights and take none away (ADR 0011 L2): the job belongs to the turn that started it, so its notice never changes who can approve the next call.

The `job` tool itself never prompts: it only reads, waits on or stops the session's own jobs, and the command was approved when it started. Its rule is a fixed `allow` in every tier, so a headless session keeps it too. A user's `deny` or `ask` rule for `job` still wins, the host's tool-name gate still runs first, and a tier or a session that does not mount `job` is unaffected.

### 9. Concurrency cap

Max **4** background jobs at once. A 5th start returns a tool error naming the cap and `job kill`. 3a foreground entries never count.

### 10. `job` is the only read path

`job` owns ring, deltas, `wait`, `[status]`. It resolves job id to session-private output files. `read` never reads those files (they sit outside the workspace, sandbox-denied), and never substitutes for job-history views. Tool descriptions state "use `job` for background output".

### 11. One shell for every command

Every `shell` command (foreground, background, and an approved `outside_sandbox` call) and every `!` and `!!` command (ADR 0033) runs as `/bin/bash -c <command>` when `/bin/bash` is a file, and as `/bin/sh -c <command>` otherwise. The process looks for the file once, so a session never changes shell. No flag, configuration key or environment variable chooses the shell; `SHELL` is not read.

The reason is the command text a model writes: it writes bash (the `time` keyword, arrays, `[[ ]]`, `${var//a/b}`), and where `/bin/sh` is dash each such command fails once and costs a model call to rewrite.

The model is told the program in two places that always agree, because both read the one function `radian_coding::shell_program`: the `shell` description's first sentence and the `shell:` fact of the `<session>` layer (ADR 0036).

A hook command is not a model's command and stays `/bin/sh -c` (ADR 0045). The sandbox backends' own start-up probes stay `/bin/sh`.

## Constraints and Costs

- One background job costs one process group plus one output file plus one ring of memory. Caps and ring sizes are fixed.
- Wakes are product behavior: a "woken turns starting one more background command" chain self-kicks. The 10-per-10-minute rate gate gates, on by default.
- Background command end notices enter context and cost budget. Over-large results carry preview plus job id only.
- Session exit and panic paths both stop processes. The panic path writes no file and opens none: `killpg`, `kill` and the macOS process enumeration are syscalls, the Linux enumeration reads `/proc` and writes nothing.
- Restarted orphan jobs report unknown once and drop, never resubmit. Sessions depending on background commands need the model to restart them after a crash.
- `wait` stays for `radian exec` style scenes with no notice waiter. It and completion notices are two coexisting wait paths.

## Verification

`crates/radian-coding` unit tests: start returns at once, output files hold content, timeout/cancel kills sessions, exit cleanup, slot caps, foreground commands never auto-move to background (past the old threshold stays foreground, foreground default timeout ends as timeout, both rerun paths named, no job registered), foreground default 300 s and cap 600 s pinned, old config keys warn one row and ignore, explicit background ignores `timeout_secs`, `job read` deltas with `job wait` timeout never killing, `job kill` settles as killed, every `job_session_kill` stop path and the descendant walk across sessions (a `setsid` child reached by the timeout, `job kill` and `/jobs kill all`; an ignored `SIGTERM` with the parent dead reaching the collected set; a double-forked process left alone; the start-time guard), truncated foreground output registers as settled entries with three `job read` by-row reads matching background jobs, untruncated registers nothing, evicted reads unknown, foreground entries take no slots and write no journal. The four old names receive unknown-tool errors in tests., `shell`/`job` definition bytes under caps, `shell` description and parameter prose pinned line by line. `radian-runtime` mocks cover busy inject, idle wake, no notice for waited/killed/exited, rate gates (minute-level chains never degrade, second-level self-kick loops degrade in bounded counts, window passing restores with no user message, user-message arrival clears). Fixture `background-jobs.jsonl` passes reference checks. `journal-selfcheck` passes.
