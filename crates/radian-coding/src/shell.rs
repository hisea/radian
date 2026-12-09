//! The `shell` tool: a command run **through the sandbox**, never without one.
//!
//! The tool exists only when the session was built with a [`radian_sandbox::Sandbox`]
//! ([`crate::CodingTools::with_sandbox`]); a provider without one does not even advertise
//! it, so a model cannot ask for a naked run. `radian_sandbox` itself refuses to build an
//! enforced sandbox unless its probe proved the backend works (ADR 0012), so there is no
//! path from "backend unavailable" to "ran anyway".
//!
//! What is enforced, and what is not (stated, not papered over):
//!
//! - `WorkspaceWrite` confines the child (filesystem, sensitive reads) to
//!   what [`radian_sandbox`] proves. `FullAccess` is the caller's explicit "no confinement"
//!   choice: the command really is unsandboxed. The tool description says so in those words.
//! - Environment filtering happens on the spawn path. For enforced modes the backend clears
//!   the environment to the policy whitelist; for `FullAccess` the backend is transparent, so
//!   this module applies the same whitelist itself. A model-controlled shell never inherits
//!   the host's API keys in either mode.
//! - The command runs in its own **session and process group** (`setsid`), so it has no
//!   controlling terminal and its whole session is killed on exit, timeout or cancellation
//!   ([`signal_session`]: a child that calls `setpgid`, like GNU `timeout`, keeps the session
//!   and is reached even though it left the group). `setsid` rather than `process_group(0)`:
//!   std applies `setpgid(0, 0)` before any `pre_exec` closure runs, and a process-group leader
//!   cannot `setsid` (EPERM). `setsid` already creates a new group, so `killpg(pid, ...)` still
//!   reaches the whole group in one syscall. No controlling terminal also means a sandboxed
//!   command cannot `TIOCSTI` its way into the host terminal (ADR 0016). A descendant that
//!   escapes the session with its own `setsid` is still reached: a stop walks the leader's
//!   descendant tree across sessions ([`Descendants`], ADR 0037 §7). What no walk reaches is a
//!   process that left the tree before the stop, and the drain is bounded so even that cannot
//!   hang the tool.
//! - Output is capped; the model is told how many bytes were discarded.

use std::collections::{HashMap, HashSet, VecDeque};
use std::io::Read;
use std::path::Path;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::{Arc, Mutex, MutexGuard, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use radian_core::{
    CancellationToken, ContentPart, ToolConcurrency, ToolContext, ToolFailure, ToolOutput, ToolSpec,
};
use radian_sandbox::{DenialCategory, Sandbox, SandboxCommand, SandboxMode, classify_denial};
use serde::Deserialize;
use serde_json::json;

use crate::args;
use crate::fail;
use crate::foreground::{ForegroundOutputs, Retention};
use crate::jobs::Jobs;
use crate::provider::{Limits, ToolPresence};
use crate::workspace::WorkspaceRoot;

/// How long the supervisor waits for the output readers after the session is killed. The
/// readers end at EOF once every writer is dead; the bound only matters if something escaped
/// the session, and it keeps that from hanging the tool.
const DRAIN_GRACE: Duration = Duration::from_secs(2);

/// SIGTERM first, then SIGKILL after this grace (ADR 0037 §7). Every stop path that honours
/// the grace uses this one constant: `job kill`, `/jobs kill`, and the foreground timeout and
/// cancellation.
pub(crate) const KILL_GRACE: Duration = Duration::from_secs(3);

/// How long the tool waits for the supervisor to reap the killed leader. After the grace,
/// SIGKILL is immediate; the bound only covers thread scheduling.
const REAP_GRACE: Duration = Duration::from_secs(10);

/// The `shell` input schema for `mode`. `FullAccess` has no sandbox, so the advertised
/// schema leaves out `outside_sandbox` and `outside_sandbox_reason`; both `WorkspaceWrite`
/// variants keep them. `job` says whether the `job` tool is mounted too: the `background`
/// note names it only then (ADR 0043 §4). [`run`] still parses with the full [`schema`], so a
/// call that sends the fields in `full` parses and behaves exactly as before.
pub(crate) fn spec_schema(mode: SandboxMode, job: bool) -> serde_json::Value {
    let mut schema = schema_with(job);
    if mode == SandboxMode::FullAccess
        && let Some(properties) = schema
            .get_mut("properties")
            .and_then(|properties| properties.as_object_mut())
    {
        properties.remove("outside_sandbox");
        properties.remove("outside_sandbox_reason");
    }
    schema
}

pub(crate) fn schema() -> serde_json::Value {
    schema_with(true)
}

/// The `background` note. Its last sentence names `job`, so it appears only when that tool is
/// mounted.
fn background_description(job: bool) -> String {
    let mut text = String::from(
        "Run in the background and return at once with a job id. A background command has no \
         deadline. Default: false. Use for servers, watchers and commands expected to run \
         longer than 600 s. Run tests and builds in the foreground with timeout_secs.",
    );
    if job {
        text.push_str(" Read the job with `job`.");
    }
    text
}

fn schema_with(job: bool) -> serde_json::Value {
    json!({
        "type": "object",
        "properties": {
            "command": {
                "type": "string",
                "description": format!("Command to run. The tool passes it to `{} -c`.", shell_program())
            },
            "timeout_secs": {
                "type": "integer",
                "minimum": 1,
                "description": "Seconds a foreground command may run, counted from the \
                                command's start. Default: 300. Maximum: 600. `background: true` \
                                ignores this field."
            },
            "cwd": {
                "type": "string",
                "description": "Directory to run in. Use a workspace-relative path, or an \
                                absolute path inside the workspace. Default: the workspace root. \
                                The tool refuses `..` and symlinks out of the workspace."
            },
            "max_output_bytes": {
                "type": "integer",
                "minimum": 1,
                "description": "Output cap per stream in bytes. Default: 24 KiB. Maximum: 1 MiB."
            },
            "background": {
                "type": "boolean",
                "description": background_description(job)
            },
            "outside_sandbox": {
                "type": "boolean",
                "description": "Run one call outside the sandbox. Default: false. The call \
                                needs a reason and approval. It never runs automatically or in \
                                the background."
            },
            "outside_sandbox_reason": {
                "type": "string",
                "description": "Reason to leave the sandbox. Required with `outside_sandbox`."
            }
        },
        "required": ["command"],
        "additionalProperties": false
    })
}

/// The `shell` spec for `mode`. The description names the enforcement level, because the
/// model (and a human reading a transcript) must be able to tell a confined run from an
/// unsandboxed one. It also names only the file and job tools that `presence` says are
/// mounted (ADR 0043 §4): a restricted set (the hidden `--tools` list) never points the model
/// at `read`, `grep`, `glob` or `job` when they are absent.
///
/// `git_writable` is the sandbox's **effective** answer for this session (ADR 0038 decision 4;
/// [`radian_sandbox::Sandbox::git_writable_except_exec`]), not the policy's request: a general
/// session in the `workspace` tier commits with native git on both backends, while a backend
/// without the carve-out keeps `.git` read-only, and the description says which. It is ignored
/// outside `workspace` mode.
pub(crate) fn spec(mode: SandboxMode, git_writable: bool, presence: ToolPresence) -> ToolSpec {
    let confinement = match mode {
        SandboxMode::WorkspaceWrite if git_writable => {
            "The command runs under the OS sandbox (`workspace`). Writes stay in the \
             workspace. The network is on. `~/.ssh` is not readable. The repository's \
             `.git` is writable. Native `git commit` works there. Only `.git/config`, \
             `.git/config.worktree`, and `.git/hooks/` stay read-only. To leave the \
             sandbox for one call, set `outside_sandbox` and give \
             `outside_sandbox_reason`. The call needs approval."
        }
        SandboxMode::WorkspaceWrite => {
            "The command runs under the OS sandbox (`workspace`). Writes stay in the \
             workspace. The network is on. `~/.ssh` is not readable. The repository's \
             `.git` is read-only (so is `git commit`, by design). To leave the sandbox \
             for one call, set `outside_sandbox` and give `outside_sandbox_reason`. \
             The call needs approval."
        }
        SandboxMode::FullAccess => {
            "The command runs with no sandbox (`full`). It can read and write all \
             files that you can. The network is on. This is the built-in default."
        }
    };
    ToolSpec {
        name: "shell".into(),
        description: description(confinement, presence),
        input_schema: spec_schema(mode, presence.job),
        // A shell command has side effects and is not safe to overlap with other calls.
        concurrency: ToolConcurrency::Exclusive,
    }
}

/// Joins a list for a prohibition sentence: ``a``, ``a`` or ``b``, ``a``, ``b``, or ``c``.
fn join_or(items: &[&str]) -> String {
    match items {
        [] => String::new(),
        [one] => (*one).to_owned(),
        [first, second] => format!("{first} or {second}"),
        _ => {
            let (last, rest) = items.split_last().expect("non-empty");
            format!("{}, or {last}", rest.join(", "))
        }
    }
}

/// The `shell` description for the mounted tools. The full set reproduces today's text byte
/// for byte (ADR 0037 pins its size); a reduced set drops the advice about absent tools.
fn description(confinement: &str, presence: ToolPresence) -> String {
    let mut out = format!(
        "Run a shell command with `{} -c`. {confinement}",
        shell_program()
    );
    if presence.read {
        out.push_str(" Use `read` to read and list files.");
    }
    match (presence.grep, presence.glob) {
        (true, true) => out.push_str(" Use `grep` and `glob` to search files."),
        (true, false) => out.push_str(" Use `grep` to search files."),
        (false, true) => out.push_str(" Use `glob` to search files."),
        (false, false) => {}
    }
    // `cat`/`sed`/`ls` belong to `read`; `find` belongs to `glob`; a bare `grep` command is
    // the search tool's shell equivalent only when `glob` is absent. The full set therefore
    // keeps today's exact clause.
    let mut forbidden = Vec::new();
    if presence.read {
        forbidden.extend(["`cat`", "`sed`", "`ls`"]);
    }
    if presence.grep && !presence.glob {
        forbidden.push("`grep`");
    }
    if presence.glob {
        forbidden.push("`find`");
    }
    if !forbidden.is_empty() {
        out.push_str(&format!(
            " Do not use {} through `shell`.",
            join_or(&forbidden)
        ));
    }
    match (presence.grep, presence.glob) {
        (true, true) => out.push_str(
            " `grep` and `glob` report truncation. They use less context. They run in parallel.",
        ),
        (true, false) => {
            out.push_str(" `grep` reports truncation. It uses less context. It runs in parallel.")
        }
        (false, true) => {
            out.push_str(" `glob` reports truncation. It uses less context. It runs in parallel.")
        }
        (false, false) => {}
    }
    out.push_str(
        " `shell` runs alone. A timeout or a cancellation kills the whole process group. A \
         foreground command never moves to the background on its own: background happens only \
         with an explicit `background: true`.",
    );
    out
}

/// The result of a user's `!`/`!!` command (ADR 0033), from the same sandboxed executor the
/// `shell` tool uses. `stdout`/`stderr` already carry the truncation marker when capped.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UserBash {
    pub stdout: String,
    pub stderr: String,
    pub exit_code: Option<i32>,
    pub signal: Option<i32>,
    pub timed_out: bool,
    pub cancelled: bool,
}

/// Runs a user's `!`/`!!` command through the **same sandboxed executor** as the `shell` tool
/// (ADR 0033): the workspace root as cwd, the default timeout and per-stream output caps, the
/// same process-group supervision, the same cancellation. It never builds a naked `Command`:
/// the caller passes the sandbox it already built; a session with no sandbox (no `shell`)
/// cannot reach here (the caller refuses it before). The child gets no controlling terminal (`setsid`), so
/// ADR 0016's `TIOCSTI` rule is unchanged.
pub async fn run_user_bash(
    root: &Path,
    sandbox: &Sandbox,
    command: &str,
    harden_git: bool,
    cancel: &CancellationToken,
) -> Result<UserBash, String> {
    let limits = Limits::default();
    let workspace = WorkspaceRoot::new(root).map_err(|error| error.to_string())?;
    let outcome = execute(
        sandbox,
        workspace.root(),
        command,
        limits.default_shell_timeout,
        limits.default_shell_output_bytes,
        harden_git,
        cancel,
        // A user `!` command's output is shown and forgotten; nothing is retained for it.
        None,
    )
    .await
    .map_err(|failure| failure.message)?;
    Ok(UserBash {
        stdout: outcome.stdout.render_for(outcome.succeeded()),
        stderr: outcome.stderr.render_for(outcome.succeeded()),
        exit_code: outcome.status.and_then(|status| status.code()),
        signal: status_signal(outcome.status),
        timed_out: outcome.timed_out,
        cancelled: outcome.cancelled,
    })
}

#[derive(Deserialize)]
struct ShellArgs {
    command: String,
    timeout_secs: Option<u64>,
    cwd: Option<String>,
    /// Per-stream output budget; clamped to the hard cap.
    max_output_bytes: Option<usize>,
    /// ADR 0037: run in the background and return at once.
    background: Option<bool>,
    /// Slice 1 of `sandbox-auto-allow-shell`: run this one call outside the sandbox.
    /// The permission layer forces it through `ask` with a required reason; the tool
    /// re-checks the reason here, so a caller without the layer cannot slip one past.
    outside_sandbox: Option<bool>,
    /// Why this call must leave the sandbox. Required when `outside_sandbox` is set;
    /// ignored otherwise.
    outside_sandbox_reason: Option<String>,
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn run(
    root: &WorkspaceRoot,
    sandbox: &Sandbox,
    limits: &Limits,
    jobs: &Jobs,
    foreground: Option<&ForegroundOutputs>,
    arguments: &serde_json::Value,
    cx: &ToolContext<'_>,
) -> Result<ToolOutput, ToolFailure> {
    let args: ShellArgs = args::parse("shell", &schema(), arguments)?;
    if args.command.trim().is_empty() {
        return Err(args::invalid(
            "shell",
            arguments,
            ["`command` must not be empty"],
        ));
    }
    // The cwd check is the same workspace boundary the file tools use (ADR 0039 decision 2:
    // walked by fd, no symlink in any component, must be a directory) before anything is
    // spawned; the sandbox policy is what confines the child itself.
    let cwd = match args.cwd.as_deref().filter(|dir| !dir.is_empty()) {
        Some(dir) => root.checked_dir_path(dir)?,
        None => root.root().to_path_buf(),
    };

    // Slice 1 of `sandbox-auto-allow-shell`: the model may ask to leave the sandbox
    // explicitly. Such a call goes through `ask` in the permission layer and, only
    // when approved, runs **unsandboxed for that one call** below. The reason is
    // re-checked here (fail closed for callers without the layer), a background
    // outside call is refused outright, and nothing ever re-runs a command outside
    // automatically. In a project the user has not trusted the call still carries the
    // git hardening: approval names the exact command, but the repository's
    // `core.fsmonitor` is not what the user approved (ADR 0039 decision 5).
    let harden_git = jobs.git_hardening();
    if args.outside_sandbox.unwrap_or(false) {
        let reason = args.outside_sandbox_reason.as_deref().unwrap_or("").trim();
        if reason.is_empty() {
            return Err(args::invalid(
                "shell",
                arguments,
                ["`outside_sandbox: true` needs an `outside_sandbox_reason` saying why"],
            ));
        }
        if args.background.unwrap_or(false) {
            return Err(args::invalid(
                "shell",
                arguments,
                [
                    "`outside_sandbox: true` with `background: true` is refused: an unsandboxed \
                  call runs in the foreground only",
                ],
            ));
        }
        return run_outside_sandbox(root, sandbox, limits, &cwd, &args, reason, harden_git, cx)
            .await;
    }

    if args.background.unwrap_or(false) {
        return start_background(root, sandbox, jobs, &cwd, &args);
    }

    let (deadline, clamped) = clamp_timeout(args.timeout_secs, limits);
    let (output_cap, output_clamped) = clamp_output(args.max_output_bytes, limits);

    // Retain the whole output so a truncated result's discarded middle stays retrievable. `None`
    // when the provider has no caller-supplied private directory (no-hand embedders) or the
    // private root is unusable: the command runs and its result simply has no job id. The file
    // is removed again below (or by `Retention`'s drop on an error path) when it is not kept.
    let retention = match foreground {
        Some(foreground) => foreground.open(&args.command),
        None => None,
    };

    let outcome = execute(
        sandbox,
        &cwd,
        &args.command,
        deadline,
        output_cap,
        harden_git,
        &cx.cancellation,
        // The whole output is teed to a session-private file so a truncated result's discarded
        // middle stays retrievable; nothing is created for a result that needs no handle, and
        // the file is removed again below.
        retention.clone(),
    )
    .await?;
    // The exit status is known only now, so the view (success 1/4:3/4, failure
    // 1/8:7/8) is picked here; the capture kept the maximum of both.
    let success = outcome.succeeded();
    let truncated =
        outcome.stdout.is_truncated_for(success) || outcome.stderr.is_truncated_for(success);
    let retained = match (foreground, &retention) {
        (Some(foreground), Some(retention)) if truncated => {
            let state = if outcome.timed_out {
                crate::jobs::JobState::TimedOut
            } else {
                crate::jobs::exit_state(outcome.status)
            };
            let view = RetainedView {
                job_id: retention.id().to_owned(),
                retained_bytes: retention.retained(),
                total_bytes: retention.total(),
                cut: retention.is_cut(),
            };
            foreground.finish(retention, Some(state));
            Some(view)
        }
        (Some(foreground), Some(retention)) => {
            // No truncation: no entry, no artifact. The file is removed.
            foreground.finish(retention, None);
            None
        }
        _ => None,
    };
    // Slice 1 of `sandbox-auto-allow-shell`: when a sandboxed command failed
    // because of the sandbox, the result carries the fixed marker, classified
    // in the sandbox layer from errno text and the policy's paths. Only an
    // enforced sandbox can produce one, and only a failure can carry one —
    // anything else is an ordinary command failure with no marker.
    let denied = if !success && sandbox.mode().is_enforced() {
        let stderr = outcome.stderr.render_for(success);
        classify_denial(sandbox.policy(), &args.command, &stderr)
    } else {
        None
    };
    Ok(report(
        &args.command,
        root.root(),
        &cwd,
        sandbox.mode(),
        deadline,
        clamped,
        args.timeout_secs,
        output_cap,
        output_clamped,
        args.max_output_bytes,
        &outcome,
        retained,
        denied,
        None,
    ))
}

/// Starts `command` as a background job (ADR 0037) and returns the one-line acknowledgement:
/// the job id and the `job` hint. No timeout: a background job has no deadline, and an
/// explicit `timeout_secs` is **ignored** (ADR 0037). The acknowledgement says so
/// and names the two ways to bound the job — `timeout N …` inside the command, or `job`
/// (`op: "kill"`).
fn start_background(
    root: &WorkspaceRoot,
    sandbox: &Sandbox,
    jobs: &Jobs,
    cwd: &Path,
    args: &ShellArgs,
) -> Result<ToolOutput, ToolFailure> {
    // ADR 0037: `background: true` ignores `timeout_secs`. The model
    // fills every optional field, so a small value it did not mean as a deadline must not kill
    // the job; the registry takes no deadline at all.
    let info = jobs.start(sandbox, cwd, &args.command)?;
    let cwd_relative = cwd
        .strip_prefix(root.root())
        .ok()
        .filter(|p| !p.as_os_str().is_empty())
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|| ".".into());
    let text = format!(
        "started background job {id}\n\
         its output is {output}\n\
         `timeout_secs` is ignored for background jobs; bound it in the command \
         (`timeout N …`) or stop it with `job` (`op: \"kill\"`).\n\
         read it with `job` (`op: \"read\"` reads the output so far, `op: \"wait\"` waits \
         for the end). `job` reads a bounded incremental ring; use `op: \"read\"` with \
         `tail_lines`, `pattern` or `from_line`/`max_lines` to see the whole file.\n\
         You will be notified when it finishes; the notice includes the end of its output. \
         Do not sleep or poll. Keep working on anything that does not depend on the result. \
         If you have nothing else to do, end your reply; the notice resumes the task.\n",
        id = info.id,
        output = info.output,
    );
    Ok(ToolOutput {
        content: vec![ContentPart::text(text)],
        structured: Some(json!({
            "background": true,
            "job_id": info.id,
            "output": info.output,
            "command": args.command,
            "cwd": cwd_relative,
            "sandbox_mode": sandbox.mode().as_str(),
            // ADR 0037: a background job has no deadline. Whether the model sent
            // the field is reported so a transcript shows it was dropped, not honoured.
            "timeout_secs": null,
            "timeout_secs_ignored": args.timeout_secs.is_some(),
        })),
    })
}

fn clamp_timeout(requested: Option<u64>, limits: &Limits) -> (Duration, bool) {
    let max = limits.max_shell_timeout.as_secs().max(1);
    match requested {
        Some(secs) => {
            let clamped = secs > max;
            (Duration::from_secs(secs.clamp(1, max)), clamped)
        }
        None => (limits.default_shell_timeout, false),
    }
}

/// The per-stream output budget, mirroring `read`'s `max_bytes`: the model may ask for more,
/// inside the hard cap; the default matches `read`'s default budget.
fn clamp_output(requested: Option<usize>, limits: &Limits) -> (usize, bool) {
    let max = limits.max_shell_output_bytes.max(1);
    match requested {
        Some(bytes) => (bytes.clamp(1, max), bytes > max),
        None => (limits.default_shell_output_bytes.clamp(1, max), false),
    }
}

/// The shell that runs a command when `/bin/bash` is not a file.
const FALLBACK_SHELL: &str = "/bin/sh";
/// The shell that runs a command when it is a file.
const PREFERRED_SHELL: &str = "/bin/bash";

/// The program that runs every `shell` command, background job and `!` command (ADR 0037
/// decision 11): `/bin/bash` when that file exists, `/bin/sh` otherwise. The file is looked
/// for once per process, so one session never changes shell.
pub fn shell_program() -> &'static str {
    static PROGRAM: std::sync::OnceLock<&'static str> = std::sync::OnceLock::new();
    PROGRAM.get_or_init(|| pick_shell(|path| Path::new(path).is_file()))
}

/// [`shell_program`]'s choice, with the file check passed in.
fn pick_shell(is_file: impl Fn(&str) -> bool) -> &'static str {
    if is_file(PREFERRED_SHELL) {
        PREFERRED_SHELL
    } else {
        FALLBACK_SHELL
    }
}

/// The sandboxed shell command (`<shell> -c`, [`shell_program`]) for `command`, with the cwd set and (for a transparent
/// backend) the environment filtered to the policy whitelist. Shared by the foreground
/// executor and background jobs (ADR 0037): a job runs under exactly the same sandbox and
/// environment rules as a foreground command.
///
/// `harden_git` carries the host git hardening ([`crate::host_git::hardening_env`]) into the
/// child's environment (ADR 0039 decision 5): set in an untrusted project, so repository
/// configuration cannot run commands through a shell git; unset in a trusted one, so the
/// user's own hooks run. Every shell child is hardened the same way, sandboxed or not.
pub(crate) fn sandboxed_command(
    sandbox: &Sandbox,
    cwd: &Path,
    command: &str,
    harden_git: bool,
) -> Result<SandboxCommand, ToolFailure> {
    let mut process = sandbox
        .command_str(shell_program(), &["-c", command])
        .map_err(|e| {
            fail(
                "sandbox_unavailable",
                format!("could not build the sandboxed command: {e}"),
            )
        })?;
    process.current_dir(cwd);
    if !sandbox.mode().is_enforced() {
        // The transparent backend does not filter the environment. A model-controlled shell
        // still must not inherit the host's API keys, so the whitelist is applied here. For
        // enforced modes the backend already did it (and pointed TMPDIR into the workspace),
        // so re-applying it here would undo that.
        process.env_clear();
        for name in &sandbox.policy().allow_env {
            if let Some(value) = std::env::var_os(name) {
                process.env(name, value);
            }
        }
    }
    if harden_git {
        for (name, value) in crate::host_git::hardening_env(cwd) {
            process.set_child_env(&name, &value);
        }
    }
    Ok(process)
}

/// The one unsandboxed command construction in the tool (slice 1 of
/// `sandbox-auto-allow-shell`). Only an approved `outside_sandbox` call reaches here —
/// the permission layer forced it through `ask` (and the tool re-checked the reason),
/// and this function has no other caller — so there is exactly one code path that
/// runs a command without the sandbox, and it is reachable only from there. The
/// environment whitelist still applies, exactly as for `FullAccess`: a
/// model-controlled shell never inherits the host's keys, sandbox or not. In a project
/// the user has not trusted it also carries the git hardening (ADR 0039 decision 5), exactly
/// like a sandboxed child: the approval names the command, not the repository's config.
fn unsandboxed_command(
    sandbox: &Sandbox,
    cwd: &Path,
    command: &str,
    harden_git: bool,
) -> Result<Command, ToolFailure> {
    let mut process = Command::new(shell_program());
    process.arg("-c").arg(command);
    process.current_dir(cwd);
    process.env_clear();
    for name in &sandbox.policy().allow_env {
        if let Some(value) = std::env::var_os(name) {
            process.env(name, value);
        }
    }
    if harden_git {
        for (name, value) in crate::host_git::hardening_env(cwd) {
            process.env(&name, &value);
        }
    }
    Ok(process)
}

/// Runs one approved `outside_sandbox` call in the foreground, unsandboxed for that
/// one call. `sandbox` supplies only the environment whitelist and the report's mode
/// line; the command itself never goes through it. It always runs in the foreground
/// and is never classified: with no sandbox there is nothing to blame, so no
/// `sandbox denied` marker by construction.
#[allow(clippy::too_many_arguments)]
async fn run_outside_sandbox(
    root: &WorkspaceRoot,
    sandbox: &Sandbox,
    limits: &Limits,
    cwd: &Path,
    args: &ShellArgs,
    reason: &str,
    harden_git: bool,
    cx: &ToolContext<'_>,
) -> Result<ToolOutput, ToolFailure> {
    let (deadline, clamped) = clamp_timeout(args.timeout_secs, limits);
    let (output_cap, output_clamped) = clamp_output(args.max_output_bytes, limits);
    let mut process = unsandboxed_command(sandbox, cwd, &args.command, harden_git)?;
    let outcome = execute_built(&mut process, deadline, output_cap, &cx.cancellation, None).await?;
    let success = outcome.succeeded();
    let truncated =
        outcome.stdout.is_truncated_for(success) || outcome.stderr.is_truncated_for(success);
    // An outside call is never retained: the foreground file (if any) is dropped.
    let _ = truncated;
    Ok(report(
        &args.command,
        root.root(),
        cwd,
        sandbox.mode(),
        deadline,
        clamped,
        args.timeout_secs,
        output_cap,
        output_clamped,
        args.max_output_bytes,
        &outcome,
        None,
        None,
        Some(reason),
    ))
}
#[allow(clippy::too_many_arguments)]
async fn execute(
    sandbox: &Sandbox,
    cwd: &Path,
    command: &str,
    timeout: Duration,
    output_cap: usize,
    harden_git: bool,
    cancel: &CancellationToken,
    retain: Option<Retention>,
) -> Result<Outcome, ToolFailure> {
    let mut process = sandboxed_command(sandbox, cwd, command, harden_git)?;
    execute_built(&mut process, timeout, output_cap, cancel, retain).await
}

/// The supervision core both paths share: the sandboxed [`execute`] and the one
/// unsandboxed [`run_outside_sandbox`] call. The command is already built; from here
/// on the two are the same process-group supervision, timeout and output capture.
#[allow(clippy::too_many_arguments)]
async fn execute_built(
    process: &mut Command,
    timeout: Duration,
    output_cap: usize,
    cancel: &CancellationToken,
    retain: Option<Retention>,
) -> Result<Outcome, ToolFailure> {
    let started = Instant::now();
    let mut supervised = Supervised::spawn(&mut *process, output_cap, retain).map_err(|e| {
        fail(
            "shell_spawn_failed",
            format!("could not start the command: {e}"),
        )
    })?;

    let mut timed_out = false;
    let mut cancelled = false;

    // Wait for the end, the foreground deadline, or the turn's cancellation.
    let mut timer_fired = false;
    let mut kill = tokio::select! {
        finished = supervised.finished() => !finished,
        () = tokio::time::sleep(timeout) => {
            timer_fired = true;
            false
        }
        () = cancel.cancelled() => {
            cancelled = true;
            true
        }
    };

    if !kill && timer_fired {
        timed_out = true;
        kill = true;
    }

    if kill {
        supervised.stop().await;
    }
    supervised.wait_done(REAP_GRACE).await;

    let mut outcome = supervised.take_outcome();
    outcome.timed_out = timed_out;
    outcome.cancelled = cancelled;
    outcome.duration = started.elapsed();
    Ok(outcome)
}

// ---------- supervision ----------

#[derive(Default)]
struct Capped {
    /// The inline budget per stream (`output_cap`). The capture keeps the maximum of both
    /// views: the success head (`cap / 4`) and the failure tail (`cap - cap / 8`), so the
    /// buffer never exceeds `9/8` of the budget. The exit status is only known at the end,
    /// so both splits are trimmed at render time from this one capture.
    cap: usize,
    /// The largest head any view needs (the success head, `cap / 4`), kept verbatim.
    head_cap: usize,
    /// The largest tail any view needs (the failure tail, `cap - cap / 8`), kept as a ring.
    tail_cap: usize,
    /// The first part of the stream, kept verbatim.
    head: Vec<u8>,
    /// The last part of the stream. A ring in spirit: it is trimmed as it grows, so memory
    /// never depends on how much the command printed.
    tail: Vec<u8>,
    /// Every byte this stream produced, kept or not.
    total: u64,
}

impl Capped {
    /// A capture with `cap` bytes of inline budget. The head keeps the success head
    /// (`cap / 4`) and the tail ring keeps the failure tail (`cap - cap / 8`); each view
    /// trims down to its own split at render time.
    fn with_cap(cap: usize) -> Self {
        let head_cap = cap / 4;
        Self {
            cap,
            head_cap,
            tail_cap: cap - cap / 8,
            ..Self::default()
        }
    }

    /// The inline split for this result: success keeps 1/4 head and 3/4 tail, failure keeps
    /// 1/8 head and 7/8 tail of the same budget. Failure is any non-zero exit, signal kill,
    /// timeout or cancellation: the error is at the end, so it gets the tail.
    fn split(&self, success: bool) -> (usize, usize) {
        if success {
            (self.cap / 4, self.cap - self.cap / 4)
        } else {
            (self.cap / 8, self.cap - self.cap / 8)
        }
    }

    /// Adds one chunk, trimming the tail as it grows (amortized O(1) per byte; the buffer
    /// never exceeds twice the tail cap).
    fn push(&mut self, bytes: &[u8]) {
        self.total += bytes.len() as u64;
        let head_take = self
            .head_cap
            .saturating_sub(self.head.len())
            .min(bytes.len());
        self.head.extend_from_slice(&bytes[..head_take]);
        let rest = &bytes[head_take..];
        if rest.is_empty() {
            return;
        }
        self.tail.extend_from_slice(rest);
        if self.tail_cap > 0 && self.tail.len() > 2 * self.tail_cap {
            let drop = self.tail.len() - self.tail_cap;
            self.tail.drain(..drop);
        }
    }

    /// Trims the tail to its cap. Called once at end of stream (and before a promotion), so a
    /// small tail is exactly the retained budget rather than up to twice it.
    fn trim(&mut self) {
        if self.tail_cap > 0 && self.tail.len() > self.tail_cap {
            let drop = self.tail.len() - self.tail_cap;
            self.tail.drain(..drop);
        }
    }

    /// Bytes the capture itself dropped (neither in `head` nor `tail`). A view can drop more
    /// by trimming to its split; see [`Capped::discarded_for`].
    fn capture_discarded(&self) -> u64 {
        self.total - (self.head.len() + self.tail.len()) as u64
    }

    /// The view for `success`: the first `head_need` bytes and the last `tail_need` bytes of
    /// the stream, plus how many bytes between them are hidden. Sliced from the one capture,
    /// so the buffer never grows past `9/8` of the budget while both splits stay available.
    fn view(&self, success: bool) -> (&[u8], &[u8], u64) {
        let (head_need, tail_need) = self.split(success);
        if self.capture_discarded() == 0 {
            // The capture holds the whole stream; show it whole when it fits the view.
            let full = self.total as usize;
            if full <= head_need + tail_need {
                return (&self.head, &self.tail, 0);
            }
            // Whole stream present but larger than the view: first `head_need`, last
            // `tail_need`. The halves concatenate to the stream, so index into them.
            let head_part = &self.head[..head_need.min(self.head.len())];
            let tail_from = full - tail_need;
            let tail_part = if tail_from >= self.head.len() {
                &self.tail[tail_from - self.head.len()..]
            } else {
                // The tail need reaches back into the head region; the head part already
                // covers it, so the view is head part plus the whole tail half.
                return (
                    head_part,
                    &self.tail,
                    full as u64 - head_part.len() as u64 - self.tail.len() as u64,
                );
            };
            let discarded = full as u64 - head_part.len() as u64 - tail_part.len() as u64;
            return (head_part, tail_part, discarded);
        }
        let head_part = &self.head[..head_need.min(self.head.len())];
        let tail_part = if self.tail.len() > tail_need {
            &self.tail[self.tail.len() - tail_need..]
        } else {
            &self.tail[..]
        };
        let discarded = self
            .total
            .saturating_sub((head_part.len() + tail_part.len()) as u64);
        (head_part, tail_part, discarded)
    }

    /// Bytes hidden from the `success` view (the number the marker names).
    fn discarded_for(&self, success: bool) -> u64 {
        self.view(success).2
    }

    fn is_truncated_for(&self, success: bool) -> bool {
        self.discarded_for(success) > 0
    }

    /// Bytes the `success` view shows (head plus tail, without the marker).
    fn shown_for(&self, success: bool) -> usize {
        let (head, tail, _) = self.view(success);
        head.len() + tail.len()
    }

    /// What the model sees for this result: the view's head, a marker naming the discarded
    /// bytes, then the view's tail. The failure view keeps less start and more end than the
    /// success view; a failing build's error message is almost always at the end.
    fn render_for(&self, success: bool) -> String {
        let (head, tail, discarded) = self.view(success);
        if discarded == 0 {
            let mut bytes = head.to_vec();
            bytes.extend_from_slice(tail);
            return String::from_utf8_lossy(&bytes).into_owned();
        }
        let mut out = String::from_utf8_lossy(head).into_owned();
        out.push_str(&Self::marker_for(discarded));
        out.push_str(&String::from_utf8_lossy(tail));
        out
    }

    /// The marker that names the discarded middle, on its own line.
    fn marker_for(discarded: u64) -> String {
        format!("\n[... {discarded} bytes discarded; showing the start and the end ...]\n")
    }
}

/// One output stream's destination: the foreground executor's bounded head+tail
/// capture, teed to the session's retained-output file while the command runs.
pub(crate) struct StreamSink {
    capped: Capped,
    /// Tees every chunk to the session's retained-output file; a truncated result is then
    /// recoverable through `job`.
    retain: Option<Retention>,
}

impl StreamSink {
    fn new(cap: usize, retain: Option<Retention>) -> Self {
        Self {
            capped: Capped::with_cap(cap),
            retain,
        }
    }

    fn push(&mut self, bytes: &[u8]) {
        self.capped.push(bytes);
        if let Some(retain) = &self.retain {
            retain.push(bytes);
        }
    }

    /// Takes the captured head+tail at end of stream, trimmed to the capture caps, so
    /// memory stays bounded; each inline view trims further to its own split at render
    /// time.
    fn take_capped(&mut self) -> Capped {
        let mut capped = std::mem::take(&mut self.capped);
        capped.trim();
        capped
    }
}

pub(crate) struct Outcome {
    pub(crate) status: Option<ExitStatus>,
    stdout: Capped,
    stderr: Capped,
    timed_out: bool,
    cancelled: bool,
    duration: Duration,
    /// The readers did not reach EOF within the drain grace after the group was killed.
    drain_incomplete: bool,
}

impl Outcome {
    /// Success is exit code 0 without a timeout or cancellation. Anything else (non-zero
    /// exit, signal kill, timeout, cancellation) is a failure and gets the larger tail.
    fn succeeded(&self) -> bool {
        !self.timed_out && !self.cancelled && matches!(self.status.and_then(|s| s.code()), Some(0))
    }
}

impl Default for Outcome {
    fn default() -> Self {
        Self {
            status: None,
            stdout: Capped::default(),
            stderr: Capped::default(),
            timed_out: false,
            cancelled: false,
            duration: Duration::ZERO,
            drain_incomplete: false,
        }
    }
}

/// A child in its own process group. The supervisor thread waits for the leader to exit
/// *without* reaping it, kills its whole session while the leader is still a zombie (so the
/// session id cannot have been reused), then reaps and drains. [`Supervised::stop`] takes the
/// same lock, so a timeout or cancellation can only signal a session that is still reserved.
pub(crate) struct Supervised {
    pub(crate) pid: u32,
    pub(crate) reaped: Arc<Mutex<bool>>,
    pub(crate) done: tokio::sync::watch::Receiver<bool>,
    pub(crate) outcome: Arc<Mutex<Option<Outcome>>>,
    _supervisor: thread::JoinHandle<()>,
}

impl Supervised {
    fn spawn(
        command: &mut Command,
        cap: usize,
        retain: Option<Retention>,
    ) -> std::io::Result<Self> {
        command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            // `setsid` makes the child a session leader with a new process group and **no
            // controlling terminal**. It replaces `process_group(0)`: std runs `setpgid(0, 0)`
            // before the `pre_exec` closures, and a process-group leader cannot `setsid`
            // (EPERM). `setsid` already creates the group, so `killpg(pid, ...)` still reaches
            // the whole tree. No controlling terminal is also what stops `TIOCSTI` into the
            // host terminal (ADR 0016).
            unsafe {
                command.pre_exec(|| {
                    if libc::setsid() == -1 {
                        return Err(std::io::Error::last_os_error());
                    }
                    Ok(())
                });
            }
        }
        let mut child: Child = command.spawn()?;
        let pid = child.id();
        let stdout = child.stdout.take().expect("stdout was piped");
        let stderr = child.stderr.take().expect("stderr was piped");

        // Each stream gets its own budget: a flooding stdout must not squeeze out the one
        // stderr line that explains the failure.
        let stdout_sink = Arc::new(Mutex::new(StreamSink::new(cap, retain.clone())));
        let stderr_sink = Arc::new(Mutex::new(StreamSink::new(cap, retain)));
        let (out_tx, out_rx) = mpsc::channel();
        let (err_tx, err_rx) = mpsc::channel();
        {
            let sink = Arc::clone(&stdout_sink);
            thread::spawn(move || {
                read_stream(stdout, Arc::clone(&sink));
                let _ = out_tx.send(lock(&sink).take_capped());
            });
        }
        {
            let sink = Arc::clone(&stderr_sink);
            thread::spawn(move || {
                read_stream(stderr, Arc::clone(&sink));
                let _ = err_tx.send(lock(&sink).take_capped());
            });
        }

        let reaped = Arc::new(Mutex::new(false));
        let outcome = Arc::new(Mutex::new(None));
        let (done_tx, done) = tokio::sync::watch::channel(false);
        let supervisor = thread::Builder::new()
            .name("shell-supervisor".into())
            .spawn({
                let reaped = Arc::clone(&reaped);
                let outcome = Arc::clone(&outcome);
                move || {
                    wait_for_exit_without_reaping(pid);
                    let status = {
                        let mut guard = lock(&reaped);
                        // The leader is a zombie (or still running, if we were asked to
                        // kill): either way its pid and group are still reserved.
                        kill_group(pid);
                        let status = child.wait().ok();
                        *guard = true;
                        status
                    };
                    let (stdout, out_drained) = collect(&out_rx);
                    let (stderr, err_drained) = collect(&err_rx);
                    *outcome.lock().unwrap_or_else(|e| e.into_inner()) = Some(Outcome {
                        status,
                        stdout,
                        stderr,
                        drain_incomplete: !(out_drained && err_drained),
                        ..Outcome::default()
                    });
                    let _ = done_tx.send(true);
                }
            })?;

        Ok(Self {
            pid,
            reaped,
            done,
            outcome,
            _supervisor: supervisor,
        })
    }

    /// `true` once the supervisor has reaped the leader and drained the output.
    async fn finished(&mut self) -> bool {
        if *self.done.borrow() {
            return true;
        }
        self.done.changed().await.is_ok()
    }

    /// Stops the session after a timeout or a cancellation: SIGTERM first, then SIGKILL after
    /// [`KILL_GRACE`] to whatever is left (ADR 0037 §7). This is the job path's signalling
    /// code: the session signal is sent only while the leader is unreaped, and the wait leaves
    /// it unreaped so its session id stays reserved. The descendant tree collected by the
    /// SIGTERM goes to the SIGKILL pass: the supervisor can reap the leader in between, and it is
    /// the collected set, not the reservation, that reaches a descendant whose parent died.
    async fn stop(&self) {
        let reaped = Arc::clone(&self.reaped);
        let tree = signal_if_reserved(self.pid, SIGTERM, &reaped, None);
        let pid = self.pid;
        // `waitid(WNOWAIT)` blocks; keep it off the async worker. If the leader exits within
        // the grace, the supervisor's own session kill cleans up what it left behind.
        let _ = tokio::task::spawn_blocking(move || {
            wait_for_exit(pid, KILL_GRACE);
            signal_if_reserved(pid, SIGKILL, &reaped, Some(&tree));
        })
        .await;
    }

    async fn wait_done(&mut self, grace: Duration) {
        if *self.done.borrow() {
            return;
        }
        let _ = tokio::time::timeout(grace, self.done.changed()).await;
    }

    fn take_outcome(&self) -> Outcome {
        self.outcome
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
            .unwrap_or_default()
    }
}

fn collect(rx: &mpsc::Receiver<Capped>) -> (Capped, bool) {
    match rx.recv_timeout(DRAIN_GRACE) {
        Ok(capped) => (capped, true),
        Err(_) => (Capped::default(), false),
    }
}

/// Reads to EOF, keeping the success head (`cap / 4`) and the failure tail (`cap - cap / 8`):
/// the maximum of both views, so the exit status — known only at the end — can still pick
/// either split at render time. Reading continues past the caps (and the tail is trimmed as
/// it goes), so a chatty command neither blocks on a full pipe nor grows this process's
/// memory with its output.
///
/// The tool reads through [`StreamSink`]; this is the plain capture the reader tests pin.
#[cfg(test)]
fn read_capped(mut reader: impl Read, cap: usize) -> Capped {
    let mut capped = Capped::with_cap(cap);
    let mut buf = [0u8; 8192];
    loop {
        match reader.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => capped.push(&buf[..n]),
        }
    }
    capped.trim();
    capped
}

/// Reads a stream to EOF, handing each chunk to the shared sink.
fn read_stream(mut reader: impl Read, sink: Arc<Mutex<StreamSink>>) {
    let mut buf = [0u8; 8192];
    loop {
        match reader.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => lock(&sink).push(&buf[..n]),
        }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

/// Locks a `Mutex<bool>` from another module (background jobs share the `reaped` invariant).
pub(crate) fn lock_bool(mutex: &Mutex<bool>) -> MutexGuard<'_, bool> {
    lock(mutex)
}

/// Blocks until `pid` exits, leaving it unreaped so its pid and process group stay reserved.
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) fn wait_for_exit_without_reaping(pid: u32) {
    let id: libc::id_t = pid;
    loop {
        // SAFETY: `info` is zeroed plain data that waitid fills in; no other preconditions.
        let status = unsafe {
            let mut info: libc::siginfo_t = std::mem::zeroed();
            libc::waitid(libc::P_PID, id, &mut info, libc::WEXITED | libc::WNOWAIT)
        };
        if status == 0 {
            return;
        }
        if std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted {
            return;
        }
    }
}

/// Platforms without `waitid(WNOWAIT)` have a short window between the reap and the group
/// kill; the tool is verified on macOS and Linux only.
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub(crate) fn wait_for_exit_without_reaping(_pid: u32) {}

/// Sends `signal` to process group `pid`. Unix only in practice; other platforms have no
/// verified backend for the enforced modes.
pub(crate) fn signal_group(pid: u32, signal: i32) {
    #[cfg(unix)]
    {
        if let Ok(pgid) = libc::pid_t::try_from(pid) {
            // SAFETY: killpg takes plain integers and has no memory-safety preconditions.
            unsafe {
                libc::killpg(pgid, signal);
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = (pid, signal);
    }
}

/// Puts `process` in its own session and process group (`setsid`), with no controlling
/// terminal. The same rule `shell` and background jobs use; public so ADR 0043's `subagent`
/// child (spawned by `radian-host`) cannot drift from it.
pub fn own_session(process: &mut Command) {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // SAFETY: `setsid` has no memory-safety preconditions and runs between fork and exec.
        unsafe {
            process.pre_exec(|| {
                if libc::setsid() == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }
    #[cfg(not(unix))]
    {
        let _ = process;
    }
}

#[cfg(unix)]
const SIGKILL: i32 = libc::SIGKILL;
#[cfg(not(unix))]
const SIGKILL: i32 = 9;

/// SIGKILLs every process in session `sid` ([`signal_session`]). The caller must hold the
/// leader **unreaped**, exactly as the job supervisor does, so a reused session id is never
/// hit. ADR 0043's subagent cancellation uses this; it is not a second kill path.
pub fn kill_session(sid: u32) {
    signal_session(sid, SIGKILL);
}

#[cfg(unix)]
const SIGTERM: i32 = libc::SIGTERM;
#[cfg(not(unix))]
const SIGTERM: i32 = 15;

/// Asks the **leader** `pid` — a session leader this process spawned — to stop gracefully:
/// SIGTERM to that pid alone, never to its whole session (ADR 0043 decision 2, fix round 1 B).
///
/// The child handles it: `radian exec` cancels its turn and then shuts its session down, which
/// kills the whole session of every background job it started and stops its MCP servers
/// ([`kill_session`] is the fallback for a child that does not react). A session-wide SIGTERM
/// would instead hit processes the child is about to shut down in order.
pub fn stop_leader(pid: u32) {
    #[cfg(unix)]
    {
        if let Ok(pid) = libc::pid_t::try_from(pid) {
            // SAFETY: `kill` takes plain integers and has no memory-safety preconditions.
            unsafe {
                libc::kill(pid, SIGTERM);
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = pid;
    }
}

/// Blocks up to `grace` waiting for `pid` to exit, leaving it **unreaped** (`waitid` with
/// `WNOWAIT`), so its pid and session stay reserved for the SIGKILL fallback. `true` when it
/// exited.
///
/// The poll interval is not an ordering device: it only bounds how often the kernel is asked.
/// A drop path cannot await, so this is the synchronous counterpart of `child.wait()` with a
/// timeout; a caller that holds a `tokio::process::Child` should use that instead.
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub fn wait_for_exit(pid: u32, grace: std::time::Duration) -> bool {
    const POLL: std::time::Duration = std::time::Duration::from_millis(20);
    let id: libc::id_t = pid;
    let deadline = std::time::Instant::now() + grace;
    loop {
        // SAFETY: `info` is zeroed plain data that `waitid` fills in; no other preconditions.
        let (status, exited) = unsafe {
            let mut info: libc::siginfo_t = std::mem::zeroed();
            let status = libc::waitid(
                libc::P_PID,
                id,
                &mut info,
                libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
            );
            (status, info.si_pid() == id as libc::pid_t)
        };
        if status == 0 && exited {
            return true;
        }
        if status != 0 && std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted
        {
            // Not a child of this process any more (`ECHILD`), or `waitid` refused: there is
            // nothing left to wait for, and `kill_session` on a gone pid would be unsafe.
            return true;
        }
        if std::time::Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(POLL);
    }
}

/// Platforms without `waitid(WNOWAIT)` cannot tell a running child from a zombie one without
/// reaping it, so the caller goes straight to the SIGKILL fallback.
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub fn wait_for_exit(_pid: u32, _grace: std::time::Duration) -> bool {
    false
}

/// Sends `signal` to **every process in session `sid`**: the process group `sid` first (one
/// syscall, and it also reaches a member that appears after the enumeration), then every process
/// the enumeration finds in that session.
///
/// A child that calls `setpgid` leaves the process group but **keeps the session** — GNU
/// `timeout` does exactly that, and so does a shell's own job control — so a group-only signal
/// leaves it running, reparented to pid 1 (dogfood bug 2026-10-17: `timeout -k 30 2400 cargo
/// test` outlived the kill of the job's group). A child that calls `setsid` itself leaves the
/// session as well, so this alone cannot reach it; a stop path collects the leader's descendant
/// tree across sessions and signals that too ([`Descendants`], ADR 0037 §7).
///
/// The caller holds the leader's `reaped` flag (see [`crate::jobs`]): while the leader is
/// unreaped its pid stays reserved, and a session id is only ever created from its own leader's
/// pid, so every process found here is the job's. A member that exits between the enumeration and
/// its `kill` can only turn that `kill` into a no-op; the window is a few microseconds and is the
/// same one `killpg` has.
pub fn signal_session(sid: u32, signal: i32) {
    #[cfg(unix)]
    {
        signal_group(sid, signal);
        for pid in session_members(sid) {
            // The leader is in group `sid` and was signalled above.
            if pid == sid {
                continue;
            }
            if let Ok(pid) = libc::pid_t::try_from(pid) {
                // SAFETY: `kill` takes plain integers and has no memory-safety preconditions.
                unsafe {
                    libc::kill(pid, signal);
                }
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = (sid, signal);
    }
}

/// One collected process: its pid and the start time that tells a live process from a reused
/// pid (ADR 0037 §7).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Collected {
    pid: u32,
    start: u64,
    /// The process was in the job's session when it was collected, so the session signal
    /// already reaches it and the collected signal skips it.
    in_session: bool,
}

/// The leader's descendant tree **across sessions**, gathered when a stop path first signals
/// (ADR 0037 §7). Its reason is a descendant that called `setsid`: no session-scoped signal
/// reaches it (apt's `dpkg` runs in its own pty session, keeps `/var/lib/dpkg/lock` and breaks
/// every later `apt` call). The grace paths keep the set their SIGTERM collected and signal it
/// again on the SIGKILL pass, because a descendant whose parent died during the grace is a child
/// of pid 1 by then and a fresh walk from the roots finds nothing.
#[derive(Debug, Default, Clone)]
pub(crate) struct Descendants {
    collected: Vec<Collected>,
}

impl Descendants {
    /// Walks from the roots — the leader `sid` and every current member of its session — down by
    /// parent pid, across sessions.
    fn collect(sid: u32) -> Self {
        let mut tree = Self::default();
        tree.walk(sid);
        tree
    }

    /// One walk from the roots; a process already collected keeps its first start time, which is
    /// the value every later signal is checked against.
    fn walk(&mut self, sid: u32) {
        let own = std::process::id();
        let processes: Vec<ProcessInfo> = all_processes()
            .into_iter()
            .filter(|process| process.pid != own)
            .collect();
        let mut seen: HashSet<u32> = self.collected.iter().map(|entry| entry.pid).collect();
        let mut children: HashMap<u32, Vec<usize>> = HashMap::new();
        for (index, process) in processes.iter().enumerate() {
            children.entry(process.ppid).or_default().push(index);
        }
        let mut queue: VecDeque<usize> = processes
            .iter()
            .enumerate()
            .filter(|(_, process)| process.pid == sid || process.session == Some(sid))
            .map(|(index, _)| index)
            .collect();
        while let Some(index) = queue.pop_front() {
            let process = &processes[index];
            if seen.insert(process.pid) {
                self.collected.push(Collected {
                    pid: process.pid,
                    start: process.start,
                    in_session: process.pid == sid || process.session == Some(sid),
                });
            }
            for &child in children.get(&process.pid).into_iter().flatten() {
                if !seen.contains(&processes[child].pid) {
                    queue.push_back(child);
                }
            }
        }
    }

    /// Signals every collected process from index `from` on that is not in the job session.
    /// Before each `kill` the process's start time is read again: a pid that is gone or reused
    /// is skipped (ADR 0037 §7).
    fn signal(&self, from: usize, signal: i32) {
        for entry in self.collected.get(from..).unwrap_or_default() {
            if entry.in_session || process_start(entry.pid) != Some(entry.start) {
                continue;
            }
            #[cfg(unix)]
            if let Ok(pid) = libc::pid_t::try_from(entry.pid) {
                // SAFETY: `kill` takes plain integers and has no memory-safety preconditions.
                unsafe {
                    libc::kill(pid, signal);
                }
            }
            #[cfg(not(unix))]
            let _ = (entry.pid, signal);
        }
    }
}

/// One process as the tree walk sees it: its parent, its start time and the session it is in.
struct ProcessInfo {
    pid: u32,
    ppid: u32,
    start: u64,
    session: Option<u32>,
}

/// Every process the platform can enumerate, with the fields the walk needs. A platform with no
/// enumeration returns nothing, and [`signal_session`]'s group signal is then all there is.
#[cfg(target_os = "macos")]
fn all_processes() -> Vec<ProcessInfo> {
    all_pids()
        .into_iter()
        .filter(|&pid| pid > 0)
        .filter_map(|pid| process_info(pid as u32))
        .collect()
}

/// Every pid the kernel can enumerate, from libproc.
///
/// `proc_listallpids(NULL, 0)` answers the **number of pids**, not a byte count (measured on
/// macOS 27: a machine with about 930 processes answers 932), while its fill call takes the
/// buffer length in **bytes**. The buffer is therefore sized in `pid_t` slots with headroom for
/// processes started between the two calls — sizing it from the first answer in bytes would hold
/// a quarter of the processes and silently truncate the list. A fill that used every slot may
/// have been truncated, so it retries with a larger buffer.
#[cfg(target_os = "macos")]
fn all_pids() -> Vec<libc::pid_t> {
    use std::mem::size_of;
    /// Slots above the size query's answer, for processes started before the fill.
    const HEADROOM: usize = 64;
    /// A truncated answer that keeps filling the buffer grows it up to this many slots (4 MiB)
    /// and is then accepted truncated rather than growing without bound.
    const MAX_SLOTS: usize = 1 << 20;
    // SAFETY: the size query writes nothing.
    let needed = unsafe { libc::proc_listallpids(std::ptr::null_mut(), 0) };
    if needed <= 0 {
        return Vec::new();
    }
    let mut slots = needed as usize + HEADROOM;
    loop {
        let mut pids = vec![0 as libc::pid_t; slots];
        // SAFETY: `pids` is `slots` initialized `pid_t`s and `bytes` is exactly its byte length.
        let written = unsafe {
            libc::proc_listallpids(
                pids.as_mut_ptr().cast(),
                (pids.len() * size_of::<libc::pid_t>()) as libc::c_int,
            )
        };
        if written <= 0 {
            return Vec::new();
        }
        // `written` is a pid count; clamping keeps the slice in bounds even if an SDK counted
        // something else.
        let written = (written as usize).min(pids.len());
        if written < pids.len() || slots >= MAX_SLOTS {
            pids.truncate(written);
            return pids;
        }
        slots = (slots * 2).min(MAX_SLOTS);
    }
}

/// One process's parent, start time and session, from libproc.
#[cfg(target_os = "macos")]
fn process_info(pid: u32) -> Option<ProcessInfo> {
    let bsd = bsd_info(pid)?;
    Some(ProcessInfo {
        pid,
        ppid: bsd.pbi_ppid,
        start: start_time(&bsd),
        // `getsid(2)` answers for a process in another session with no privilege (BSD does not
        // enforce POSIX's `EPERM`); a process that is gone has no session and is skipped.
        session: process_session(pid),
    })
}

/// `proc_pidinfo(PROC_PIDTBSDINFO)`: the parent pid and the start time of one process.
#[cfg(target_os = "macos")]
fn bsd_info(pid: u32) -> Option<libc::proc_bsdinfo> {
    let pid = libc::pid_t::try_from(pid).ok()?;
    let size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
    // SAFETY: `info` is zeroed plain data that `proc_pidinfo` fills in, and it is handed its own
    // size; no other preconditions.
    let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
    let written =
        unsafe { libc::proc_pidinfo(pid, libc::PROC_PIDTBSDINFO, 0, (&raw mut info).cast(), size) };
    (written == size).then_some(info)
}

/// The start time as one number, so a pid-reuse check compares two plain `u64`s.
#[cfg(target_os = "macos")]
fn start_time(info: &libc::proc_bsdinfo) -> u64 {
    info.pbi_start_tvsec
        .saturating_mul(1_000_000)
        .saturating_add(info.pbi_start_tvusec)
}

/// Every process, from `/proc`. Unverified here: Linux cannot be run on this machine (the code
/// only has to keep compiling for it).
#[cfg(target_os = "linux")]
fn all_processes() -> Vec<ProcessInfo> {
    let mut out = Vec::new();
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return out;
    };
    for entry in entries.flatten() {
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|name| name.parse::<u32>().ok())
        else {
            continue;
        };
        if let Some(info) = process_info(pid) {
            out.push(info);
        }
    }
    out
}

/// One process's parent, start time and session, from `/proc`.
#[cfg(target_os = "linux")]
fn process_info(pid: u32) -> Option<ProcessInfo> {
    let (ppid, session, start) = proc_stat(pid)?;
    Some(ProcessInfo {
        pid,
        ppid,
        start,
        session: Some(session),
    })
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn all_processes() -> Vec<ProcessInfo> {
    Vec::new()
}

/// The start time of `pid`, or `None` if it is gone: the pid-reuse check a collected signal makes
/// just before its `kill` (ADR 0037 §7).
#[cfg(target_os = "macos")]
fn process_start(pid: u32) -> Option<u64> {
    Some(start_time(&bsd_info(pid)?))
}

#[cfg(target_os = "linux")]
fn process_start(pid: u32) -> Option<u64> {
    proc_stat(pid).map(|(_, _, start)| start)
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn process_start(_pid: u32) -> Option<u64> {
    None
}

/// Every process whose session id is `sid`. macOS asks libproc and `getsid(2)`; Linux reads
/// `/proc/<pid>/stat`; a platform with no enumeration returns nothing, and [`signal_session`]'s
/// group signal is then all there is.
#[cfg(target_os = "macos")]
fn session_members(sid: u32) -> Vec<u32> {
    all_pids()
        .into_iter()
        .filter(|&pid| pid > 0 && process_session(pid as u32) == Some(sid))
        .map(|pid| pid as u32)
        .collect()
}

/// `getsid(2)`: the session a live process is in, or `None` if it is gone. Measured on macOS 27:
/// it answers for a process in **another** session, with no privilege (BSD does not enforce
/// POSIX's `EPERM` for a different session).
#[cfg(target_os = "macos")]
fn process_session(pid: u32) -> Option<u32> {
    let pid = libc::pid_t::try_from(pid).ok()?;
    // SAFETY: `getsid` takes a pid and has no memory-safety preconditions.
    let sid = unsafe { libc::getsid(pid) };
    (sid >= 0).then_some(sid as u32)
}

/// Every process whose session id is `sid`, from `/proc`. Unverified here: Linux cannot be run on
/// this machine (the code only has to keep compiling for it).
#[cfg(target_os = "linux")]
fn session_members(sid: u32) -> Vec<u32> {
    let mut out = Vec::new();
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return out;
    };
    for entry in entries.flatten() {
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|name| name.parse::<u32>().ok())
        else {
            continue;
        };
        if session_of_stat(pid) == Some(sid) {
            out.push(pid);
        }
    }
    out
}

/// Field 6 of `/proc/<pid>/stat`, the session.
#[cfg(target_os = "linux")]
fn session_of_stat(pid: u32) -> Option<u32> {
    proc_stat(pid).map(|(_, session, _)| session)
}

/// One `/proc/<pid>/stat` read: `(parent pid, session, start time)`, fields 4, 6 and 22.
///
/// `comm` (field 2) may hold spaces and parentheses, so everything up to the **last** `)` is
/// skipped; after it the fields are `state ppid pgrp session`, …, `starttime`.
#[cfg(target_os = "linux")]
fn proc_stat(pid: u32) -> Option<(u32, u32, u64)> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let fields: Vec<&str> = stat.rsplit_once(')')?.1.split_whitespace().collect();
    Some((
        fields.get(1)?.parse().ok()?,
        fields.get(3)?.parse().ok()?,
        fields.get(19)?.parse().ok()?,
    ))
}

#[cfg(all(unix, not(any(target_os = "linux", target_os = "macos"))))]
fn session_members(_sid: u32) -> Vec<u32> {
    Vec::new()
}

/// Sends `signal` to the whole session of `sid` and to the descendant tree collected for it, only
/// while the leader is still unreaped, holding the same lock the supervisor holds across its
/// kill-and-reap, so a reused session id is never signalled (ADR 0037 §7's pid-reuse guard).
/// Shared by the job stop paths and the foreground timeout/cancel path.
///
/// `earlier` is the set an earlier signal collected. The grace paths pass the set their SIGTERM
/// collected on the SIGKILL pass, and this also signals what a fresh walk finds by then. A fresh
/// walk and the session signal need the reservation; a collected pid does not, because its own
/// start time is what it is checked against, so the SIGKILL pass still reaches the collected set
/// when the supervisor reaped the leader during the grace. Returns the set for a later pass.
pub(crate) fn signal_if_reserved(
    sid: u32,
    signal: i32,
    reaped: &Mutex<bool>,
    earlier: Option<&Descendants>,
) -> Descendants {
    let guard = lock(reaped);
    let mut tree = earlier.cloned().unwrap_or_default();
    if *guard {
        // The leader is reaped: its pid may already belong to another process, so neither the
        // session signal nor a walk from it is safe. The collected set still is.
        tree.signal(0, signal);
        return tree;
    }
    if earlier.is_none() {
        tree = Descendants::collect(sid);
    }
    signal_session(sid, signal);
    tree.signal(0, signal);
    if earlier.is_some() {
        let fresh = tree.collected.len();
        tree.walk(sid);
        tree.signal(fresh, signal);
    }
    tree
}

/// Sends SIGKILL to every process of session `pid`. Unix only in practice; other platforms have
/// no verified backend for the enforced modes.
fn kill_group(pid: u32) {
    #[cfg(unix)]
    signal_session(pid, libc::SIGKILL);
    #[cfg(not(unix))]
    let _ = pid;
}

// ---------- reporting ----------

#[allow(clippy::too_many_arguments)]
fn report(
    command: &str,
    workspace: &Path,
    cwd: &Path,
    mode: SandboxMode,
    timeout: Duration,
    clamped: bool,
    requested_timeout: Option<u64>,
    output_cap: usize,
    output_clamped: bool,
    requested_output: Option<usize>,
    outcome: &Outcome,
    retained: Option<RetainedView>,
    denied: Option<DenialCategory>,
    outside_reason: Option<&str>,
) -> ToolOutput {
    let success = outcome.succeeded();
    let stdout = outcome.stdout.render_for(success);
    let stderr = outcome.stderr.render_for(success);
    let exit_code = outcome.status.and_then(|s| s.code());
    let signal = exit_code.is_none().then(|| status_signal(outcome.status));

    let mut text = String::new();
    text.push_str(&format!("$ {command}\n"));
    // Slice 1 of `sandbox-auto-allow-shell`: when the command failed because of the
    // sandbox, the result carries the fixed marker, classified in the sandbox layer
    // (`radian_sandbox::classify_denial`); an ordinary command failure carries none.
    // An approved `outside_sandbox` call instead names the reason it ran unsandboxed.
    if let Some(reason) = outside_reason {
        text.push_str(&format!(
            "[ran outside the sandbox for this one call (approved): {reason}]\n"
        ));
    } else if let Some(denied) = denied {
        text.push_str(&format!("[{}]\n", denied.marker()));
    }
    if outcome.timed_out {
        text.push_str(&format!(
            "[timed out after {timeout:?}; the command's whole process group was sent SIGTERM, \
             then SIGKILL {} s later if it had not exited. Re-run with a larger `timeout_secs` \
             (up to 600) or with `background: true` and read the result with `job`.\n",
            KILL_GRACE.as_secs()
        ));
    }
    if outcome.cancelled {
        text.push_str(&format!(
            "[cancelled; the command's whole process group was sent SIGTERM, then SIGKILL {} s \
             later if it had not exited]\n",
            KILL_GRACE.as_secs()
        ));
    }
    // A clamp is a note about the request, not command stderr: it belongs in the marker block
    // before `exit code:` with `[timed out after …]` and `[cancelled …]`, and it names both
    // numbers so a transcript cannot read it as a timeout (ADR 0037's foreground rules).
    if clamped && let Some(requested) = requested_timeout {
        let max = timeout.as_secs();
        text.push_str(&format!(
            "[timeout_secs {requested} is above the maximum {max}; the command ran with the \
             {max} s limit]\n"
        ));
    }
    if output_clamped && let Some(requested) = requested_output {
        text.push_str(&format!(
            "[max_output_bytes {requested} is above the maximum {output_cap}; each stream was \
             capped at {output_cap} bytes]\n"
        ));
    }
    match exit_code {
        Some(code) => text.push_str(&format!("exit code: {code}\n")),
        None => text.push_str("exit code: none (killed by a signal)\n"),
    }
    text.push_str("--- stdout ---\n");
    text.push_str(&stdout);
    if !stdout.is_empty() && !stdout.ends_with('\n') {
        text.push('\n');
    }
    text.push_str("--- stderr ---\n");
    text.push_str(&stderr);
    if !stderr.is_empty() && !stderr.ends_with('\n') {
        text.push('\n');
    }
    if outcome.stdout.is_truncated_for(success) {
        text.push_str(&format!(
            "[stdout truncated: {} of {} bytes discarded]\n",
            outcome.stdout.discarded_for(success),
            outcome.stdout.total
        ));
    }
    if outcome.stderr.is_truncated_for(success) {
        text.push_str(&format!(
            "[stderr truncated: {} of {} bytes discarded]\n",
            outcome.stderr.discarded_for(success),
            outcome.stderr.total
        ));
    }
    if let Some(retained) = &retained {
        let discarded =
            outcome.stdout.discarded_for(success) + outcome.stderr.discarded_for(success);
        text.push_str(&format!(
            "[{discarded} bytes were discarded from this view; the full output is retained. \
             Read it with `job read` job_id={}.]\n",
            retained.job_id
        ));
        if retained.cut {
            text.push_str(&format!(
                "[the retained output was cut to {} of {} bytes; {} bytes are not \
                 recoverable]\n",
                retained.retained_bytes,
                retained.total_bytes,
                retained.total_bytes.saturating_sub(retained.retained_bytes)
            ));
        }
    }
    if outcome.drain_incomplete {
        text.push_str("[output was not fully drained after the kill]\n");
    }

    let cwd_relative = cwd
        .strip_prefix(workspace)
        .ok()
        .filter(|p| !p.as_os_str().is_empty())
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|| ".".into());

    ToolOutput {
        content: vec![ContentPart::text(text)],
        structured: Some(json!({
            "command": command,
            "cwd": cwd_relative,
            "sandbox_mode": mode.as_str(),
            "exit_code": exit_code,
            "signal": signal,
            "timed_out": outcome.timed_out,
            "cancelled": outcome.cancelled,
            "timeout_secs": timeout.as_secs(),
            "timeout_clamped": clamped,
            "output_bytes_per_stream": output_cap,
            "output_clamped": output_clamped,
            "stdout_bytes": outcome.stdout.shown_for(success),
            "stderr_bytes": outcome.stderr.shown_for(success),
            "stdout_total_bytes": outcome.stdout.total,
            "stderr_total_bytes": outcome.stderr.total,
            "stdout_truncated_bytes": outcome.stdout.discarded_for(success),
            "stderr_truncated_bytes": outcome.stderr.discarded_for(success),
            "job_id": retained.as_ref().map(|r| r.job_id.clone()),
            "output_retained_bytes": retained.as_ref().map(|r| r.retained_bytes),
            "output_total_bytes": retained.as_ref().map(|r| r.total_bytes),
            "output_retained_cut": retained.as_ref().map(|r| r.cut),
            "duration_ms": outcome.duration.as_millis() as u64,
            "sandbox_denied": denied.map(|denied| denied.as_str()),
            "outside_sandbox": outside_reason.is_some(),
            "outside_sandbox_reason": outside_reason,
        })),
    }
}

/// What a truncated foreground result exposes about its retained output: the job id the model
/// passes to `job`, and the retained/total byte counts so a cut is stated.
struct RetainedView {
    job_id: String,
    retained_bytes: u64,
    total_bytes: u64,
    cut: bool,
}

#[cfg(unix)]
fn status_signal(status: Option<ExitStatus>) -> Option<i32> {
    use std::os::unix::process::ExitStatusExt;
    status.and_then(|s| s.signal())
}

#[cfg(not(unix))]
fn status_signal(_status: Option<ExitStatus>) -> Option<i32> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    /// ADR 0037 decision 11: bash when `/bin/bash` is a file, `sh` otherwise.
    #[test]
    fn the_shell_is_bash_when_it_is_a_file_and_sh_otherwise() {
        assert_eq!(pick_shell(|path| path == "/bin/bash"), "/bin/bash");
        assert_eq!(pick_shell(|_| false), "/bin/sh");
        // `/bin/sh` existing does not make it the choice while bash exists.
        assert_eq!(pick_shell(|_| true), "/bin/bash");
    }

    /// A reader that yields `total` identical bytes without allocating them.
    struct Repeating {
        remaining: usize,
    }

    impl Read for Repeating {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            let n = buf.len().min(self.remaining);
            buf[..n].fill(b'x');
            self.remaining -= n;
            Ok(n)
        }
    }

    #[test]
    fn the_reader_keeps_a_bounded_head_and_tail() {
        let total = 50 << 20; // 50 MiB
        let cap = 64 << 10;
        let capped = read_capped(Repeating { remaining: total }, cap);

        assert_eq!(capped.total, total as u64);
        // The capture keeps the maximum of both views: the success head and the failure
        // tail, so the buffer is `9/8` of the budget — a small constant factor.
        assert_eq!(capped.head.len(), cap / 4);
        assert_eq!(capped.tail.len(), cap - cap / 8);
        assert_eq!(
            capped.capture_discarded(),
            total as u64 - (cap / 4 + cap - cap / 8) as u64
        );
        // Either inline view is exactly the budget, never more.
        assert_eq!(capped.shown_for(true), cap);
        assert_eq!(capped.shown_for(false), cap);
        assert_eq!(capped.discarded_for(true), total as u64 - cap as u64);
        assert_eq!(capped.discarded_for(false), total as u64 - cap as u64);
    }

    #[test]
    fn the_shell_and_job_specs_fit_the_prefix_budget() {
        // ADR 0037 decision 4: the two definitions stay small enough for the cached prefix.
        // Compact `{"name","description","input_schema"}` JSON, UTF-8 bytes. Both
        // sandbox modes (the longest confinement text wins) and the one `job` tool.
        // Re-measured 2026-10-20 (fix1 STE rewrite): `shell` is about 2.70 KB at most
        // (the writable carve-out wording), `job` 1621 B — so the caps sit a little
        // above those sizes.
        let size = |spec: &radian_core::ToolSpec| {
            serde_json::to_string(&serde_json::json!({
                "name": spec.name,
                "description": spec.description,
                "input_schema": spec.input_schema,
            }))
            .unwrap()
            .len()
        };
        for (mode, git_writable) in [
            (SandboxMode::FullAccess, false),
            (SandboxMode::WorkspaceWrite, true),
            (SandboxMode::WorkspaceWrite, false),
        ] {
            let bytes = size(&spec(mode, git_writable, ToolPresence::ALL));
            assert!(
                bytes <= 2730,
                "shell ({mode:?}, git {git_writable}) is {bytes} B, over the 2,730 B cap"
            );
        }
        let bytes = size(&crate::jobs::job_spec());
        assert!(bytes <= 1660, "job is {bytes} B, over the 1,660 B cap");
    }

    #[test]
    fn a_short_stream_is_kept_whole() {
        let capped = read_capped(std::io::Cursor::new(b"hello".to_vec()), 64 << 10);
        assert_eq!(capped.total, 5);
        assert_eq!(capped.discarded_for(true), 0);
        assert_eq!(capped.discarded_for(false), 0);
        assert!(!capped.is_truncated_for(true));
        assert!(!capped.is_truncated_for(false));
        assert_eq!(capped.render_for(true), "hello");
        assert_eq!(capped.render_for(false), "hello");
    }

    #[test]
    fn the_last_bytes_survive_when_only_the_tail_fits() {
        let data: Vec<u8> = (0..10_000u32).map(|i| b'a' + (i % 26) as u8).collect();
        let capped = read_capped(std::io::Cursor::new(data.clone()), 40);

        // The capture keeps the success head (10) and the failure tail (35).
        assert_eq!(capped.head.len(), 10);
        assert_eq!(capped.tail.len(), 35);
        assert_eq!(capped.tail.as_slice(), &data[data.len() - 35..]);
        // Success shows 1/4 head and 3/4 tail of the same budget.
        let rendered = capped.render_for(true);
        assert!(rendered.contains("bytes discarded"), "{rendered}");
        let expected_tail = String::from_utf8_lossy(&data[data.len() - 30..]).into_owned();
        assert!(rendered.ends_with(&expected_tail), "{rendered}");
        assert_eq!(capped.shown_for(true), 40);
        // Failure shows less start (1/8) and more end (7/8): the very last byte survives.
        let failed = capped.render_for(false);
        assert!(failed.contains("bytes discarded"), "{failed}");
        let expected_failure_tail = String::from_utf8_lossy(&data[data.len() - 35..]).into_owned();
        assert!(failed.ends_with(&expected_failure_tail), "{failed}");
        assert_eq!(capped.shown_for(false), 40);
        let (success_head, _, _) = capped.view(true);
        let (failure_head, _, _) = capped.view(false);
        assert_eq!(success_head.len(), 10);
        assert_eq!(failure_head.len(), 5);
    }

    /// ADR 0037 §7's guard for a collected process: a set whose recorded start time no longer
    /// matches the live process is not signalled — that is a reused pid — and the same set with
    /// the matching time is. The child is a real process this test starts and reaps itself.
    #[test]
    fn a_collected_pid_with_a_changed_start_time_is_not_signalled() {
        let mut child = std::process::Command::new("sleep")
            .arg("600")
            .spawn()
            .expect("a `sleep` child to signal");
        let pid = child.id();
        let start = process_start(pid).expect("the child's start time");
        let set = |start: u64| Descendants {
            collected: vec![Collected {
                pid,
                start,
                in_session: false,
            }],
        };

        set(start.wrapping_add(1)).signal(0, SIGKILL);
        // A matching signal would end the child within microseconds; the bounded wait is what
        // tells "not signalled" from "not signalled yet".
        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(500);
        while std::time::Instant::now() < deadline {
            assert!(
                child.try_wait().expect("try_wait").is_none(),
                "a pid whose start time changed must not be signalled"
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        }

        set(start).signal(0, SIGKILL);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let status = loop {
            if let Some(status) = child.try_wait().expect("try_wait") {
                break status;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "the collected child survived SIGKILL"
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        };
        assert!(!status.success(), "SIGKILL must have ended the child");
    }

    /// `proc_listallpids(NULL, 0)` answers a **pid count**, not a byte count: a buffer sized from
    /// it as bytes holds a quarter of the processes the kernel reports, and a truncated list can
    /// omit the leader or the `setsid` descendant a stop has to reach. [`all_processes`] is
    /// shorter than the pid list by design (a process whose `PROC_PIDTBSDINFO` read fails is
    /// skipped), so the assertion is on the pid list itself. The tolerance covers processes that
    /// exit between the enumeration and the size query.
    #[cfg(target_os = "macos")]
    #[test]
    fn the_pid_list_is_not_truncated() {
        let pids = all_pids();
        // SAFETY: the size query writes nothing.
        let reported = unsafe { libc::proc_listallpids(std::ptr::null_mut(), 0) };
        assert!(reported > 0, "proc_listallpids reported no processes");
        assert!(
            pids.len() + 64 >= reported as usize,
            "the kernel reports {reported} pids, the enumeration found {}",
            pids.len()
        );
    }
}
