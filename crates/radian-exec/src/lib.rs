//! The headless command behind `radian exec`, as a library (ADR 0032): a chat client wiring
//! loop to an OpenAI-compatible model and MCP stdio tools, driven by `radian-runtime` so every
//! session is durable.
//!
//! `radian exec` parses [`Cli`] and calls [`run_blocking`]
//! the same parser and dispatch, so the two entries cannot drift.
//!
//! stdout carries only what the model said (streamed); status, prompts, reasoning and
//! errors go to stderr, so `radian exec -p "..."` can be piped. The API key comes only from
//! the credential store (see `radian docs providers`), and is redacted from everything this
//! program prints — and from everything it writes to disk.

mod acp;
mod approval;
mod chat;
mod command;
mod error;
mod events;
mod host;
mod inspect;
mod jsonl;
/// `radian login` / `radian logout` (ADR 0026 D3).
mod login;
mod metrics;
mod profile;
mod redact;
mod setup;
mod tools;
mod trust;
mod turn;
mod ui;

pub use acp::{ACP_MAX_INPUT_LINE_BYTES, ACP_OUTBOX_CAPACITY};
pub use command::{Command, ConfigCommand, TrustCommand};
pub(crate) use command::{ExportFormat, run_config, run_trust};
pub(crate) use error::{CommandError, OutputError, SetupError, finish};
pub(crate) use redact::redact;
pub(crate) use setup::Setup;

use std::path::PathBuf;

use clap::Parser;

/// Exit code for usage and configuration errors, matching clap's own usage failures.
const USAGE_ERROR: i32 = 2;

/// The flags that shape a conversation. `radian exec` and `radian acp` flatten the same
/// struct (ADR 0049), so a renamed, added or defaulted conversation input reaches both
/// parsers at once and the two commands cannot drift.
#[derive(clap::Args, Default, Clone)]
pub struct CommonArgs {
    /// The model name sent to the API — a bare name, never `<provider>/<model>`; choose the
    /// provider with `--provider`. Required to run a conversation (`-p` or interactive)
    /// unless the config file's `model.model` provides it; the print-and-exit modes
    /// (`--list`, `--export`, `--search`, `--fork`) do not need a model and do not read the
    /// key.
    #[arg(long)]
    model: Option<String>,

    /// The provider name (built-in id or `[providers.<name>]`); it decides the wire protocol.
    /// `--help` lists each name's protocol.
    #[arg(long, value_name = "PROVIDER", long_help = radian_host::PROVIDER_FLAG_HELP)]
    provider: Option<String>,

    /// Everything before the provider's path (`/chat/completions` for openai-compatible,
    /// `/v1/messages` for anthropic). Only for `--provider openai-compatible`; refused for
    /// every other provider. Defaults to the provider's public endpoint.
    #[arg(long, value_name = "URL")]
    base_url: Option<String>,

    /// The configuration file. Overrides `RADIAN_CONFIG` and
    /// `~/.radian/config/config.toml`. Read-only: radian never writes it.
    #[arg(long, value_name = "FILE")]
    config: Option<PathBuf>,

    /// `max_tokens` for anthropic (the Messages API requires it). Refused for
    /// openai-compatible. Defaults to 16384.
    #[arg(long, value_name = "N")]
    max_tokens: Option<u32>,

    /// Thinking level: one of `off|minimal|low|medium|high|xhigh|max` (default `medium`),
    /// clamped to what the route supports. The legacy `adaptive` and `enabled:<budget>`
    /// spellings still work with a warning.
    #[arg(long, value_name = "MODE")]
    thinking: Option<String>,

    /// System prompt text.
    #[arg(long, conflicts_with = "system_file")]
    system: Option<String>,

    /// File containing the system prompt.
    #[arg(long)]
    system_file: Option<String>,

    /// MCP server config file (JSON).
    #[arg(long)]
    mcp_config: Option<String>,

    /// Hidden: ignore the config file's `[mcp]` servers and the workspace's `.mcp.json`.
    /// The `explore` subagent child mounts exactly the three read-only tools, so it starts
    /// no MCP server from any implicit source (it also gets no `--mcp-config`). An explicit
    /// `--mcp-config` still loads: the flag only mutes the implicit sources.
    #[arg(long = "no-config-mcp", hide = true)]
    no_config_mcp: bool,

    /// Expose the built-in file tools rooted at this directory (read/write/patch,
    /// glob/grep). The `shell` and `job` tools are exposed as well: `workspace` confines them,
    /// `full` (the default) is unsandboxed.
    #[arg(long)]
    workspace: Option<String>,

    /// Permission profile: `workspace` (sandboxed: writes confined to the workspace,
    /// `shell` sandboxed, network on), or `full` (the default: explicitly
    /// unsandboxed). A project's `.radian/config.toml` can narrow the result but never widen it.
    #[arg(long, value_name = "PROFILE")]
    profile: Option<profile::ProfileArg>,

    /// Allow a simple shell command prefix without asking (repeatable), e.g.
    /// `--allow-shell-command "git status"`. Only a simple command matches; a compound
    /// command is allowed only when every segment is allowed, otherwise it still asks
    /// (`git status; rm -x` asks). The `workspace` tier has no allow
    /// rule for shell by default; the `full` tier allows shell without asking.
    #[arg(long = "allow-shell-command", value_name = "PREFIX")]
    allow_shell_command: Vec<String>,

    /// How `ask` is resolved: `on-ask` asks when a rule says so,
    /// `always` asks for every call a rule does not deny, `never` turns `ask` into a denial,
    /// `auto` answers every `ask` with "allow" — deny rules still deny and the sandbox
    /// still applies; only the question is removed. Omit to fall back to the config's
    /// `[permissions] approval`, then `on-ask`.
    #[arg(long, value_name = "POLICY")]
    approval: Option<String>,

    /// Extra request headers, repeatable: `--header NAME=VALUE`. The value is never
    /// printed; `Authorization` is refused because the key comes only from
    /// `~/.radian/credentials/auth.json`.
    /// A value may contain `{session_id}`, which expands to this process's session id.
    #[arg(long = "header", value_name = "NAME=VALUE")]
    header: Vec<String>,

    /// A stable session identifier for this process: used verbatim as the session file's
    /// name, and available to `--header` values as `{session_id}`. Generated once per
    /// process when omitted.
    #[arg(long, value_name = "VALUE", conflicts_with = "resume")]
    session_id: Option<String>,

    /// Resume an existing session by id.
    #[arg(long, value_name = "SESSION_ID")]
    resume: Option<String>,

    /// Where session files live. Overrides `RADIAN_SESSION_DIR` and the user data directory.
    #[arg(long, value_name = "DIR")]
    session_dir: Option<String>,

    /// Ask the server to include usage in the stream. Omit to keep the default policy
    /// (on for `api.openai.com` only, off elsewhere); `--include-usage=false` turns it off.
    #[arg(long, value_name = "BOOL", num_args = 0..=1, default_missing_value = "true")]
    include_usage: Option<bool>,

    /// The per-turn model call limit. The default, 1000, is the same for every radian
    /// command: the full-screen interface, `radian exec` (interactive or `-p`, attended or
    /// not) and `radian acp`. radian-core's library default of 32 applies only to a program
    /// that embeds radian-core and sets no limit; no radian command uses it.
    #[arg(long, value_name = "N", default_value_t = radian_host::DEFAULT_MAX_MODEL_CALLS)]
    max_model_calls: u32,

    /// Per-turn time limit in seconds.
    #[arg(long)]
    turn_timeout_secs: Option<u64>,

    /// The model's context window in tokens. Omitted, the models.dev catalog is consulted
    /// for `(provider, model)`; an explicit value always wins. With neither, the
    /// budget is off and no number is guessed.
    #[arg(long, value_name = "TOKENS")]
    context_window: Option<u64>,

    /// Never fetch the models.dev catalog; use only the local cache.
    #[arg(long)]
    offline_catalog: bool,

    /// The models.dev provider id to look the model up under (default: derived from the
    /// `--base-url` hostname; e.g. `opencode.ai` → `opencode`).
    #[arg(long, value_name = "PROVIDER")]
    catalog_provider: Option<String>,

    /// Turn automatic compaction off. Over the input budget `B` the request is then sent
    /// unchanged.
    #[arg(long)]
    no_auto_compact: bool,

    /// Trust this workspace's project resources for **this process only** (never written to
    /// `trust.json`).
    #[arg(long, conflicts_with = "no_trust")]
    trust: bool,

    /// Do not trust this workspace's project resources for this process only.
    #[arg(long)]
    no_trust: bool,

    /// Hidden: the parent session of a derived session (ADR 0043 decision 2's subagent child).
    /// Written to `SessionCreated.parent` with `relation = "subagent"`; a session with this
    /// parent never mounts `subagent` itself (depth 1).
    #[arg(long, value_name = "SESSION_ID", hide = true)]
    parent: Option<String>,

    /// Hidden: the parent seq the derived session records (0 when the spawner knows no turn
    /// boundary).
    #[arg(long, value_name = "SEQ", default_value_t = 0, hide = true)]
    parent_seq: u64,

    /// The built-in tools to mount: `all`, `core`, or names separated by commas (`read`,
    /// `write`, `patch`, `glob`, `grep`, `shell`, `job`, `ask_user`, `skill`, `subagent`,
    /// `goal`). A tool not named is not mounted at all. Default: `core` for `radian exec`
    /// (`read`, `write`, `patch`, `shell`, `job`, `ask_user`, and `skill` when you have a
    /// skill of your own), `all` for `radian acp`.
    #[arg(long = "tools", value_name = "all|core|NAME,...")]
    tools: Option<String>,

    /// Hidden, test-only: the core's tool cancel grace for this process's turns, in
    /// milliseconds (`DEFAULT_TOOL_CANCEL_GRACE`, 5 s, when absent). It is not a user input and
    /// it is not in the manual: only `crates/radian-exec/tests/subagent.rs` sets it, to put the
    /// grace far beyond the deadline at which the `subagent` tool's own cancel branch must have
    /// killed the child, so machine load cannot make the two branches look alike.
    #[arg(long = "tool-cancel-grace-ms", value_name = "MILLIS", hide = true)]
    tool_cancel_grace_ms: Option<u64>,
}

#[derive(Parser, Default)]
#[command(
    // The command is `radian exec` now: its help, usage and `--version` name the program the
    // user actually ran (ADR 0032; the `agent` binary is gone).
    name = "radian",
    version,
    about = "Chat with a model, with optional MCP tools",
    // A subcommand (`radian trust …`) is a mode of its own, like `--list`: it must not need
    // `--model`. `--model` is not clap-required at all now (the config file may supply it),
    // so this is a no-op today; it stays so a future required argument cannot leak into the
    // subcommand modes.
    subcommand_negates_reqs = true
)]
pub struct Cli {
    /// The conversation-shaping flags, shared with `radian acp` (ADR 0049).
    #[command(flatten)]
    common: CommonArgs,

    /// Approve every tool call without asking: shorthand for `--approval auto`.
    #[arg(long)]
    yes: bool,

    /// One-shot mode: run this prompt, then exit. `-p -` reads the prompt from stdin to
    /// EOF; a literal `-` prompt is not possible.
    #[arg(short, long, conflicts_with = "list")]
    prompt: Option<String>,

    /// Attach an image to the `-p` prompt's user message (repeatable). The path is read by
    /// the host; PNG, JPEG, GIF or WebP only, at most 5 MiB and 8000 px per side.
    #[arg(long = "image", value_name = "PATH", requires = "prompt")]
    image: Vec<PathBuf>,

    /// Machine-readable output: `--output jsonl` prints every durable journal line, the
    /// live-only delta lines and a closing `Result` record to stdout, one JSON object per
    /// line. Omitted, stdout carries only the model text.
    #[arg(long, value_name = "FORMAT", value_enum)]
    output: Option<jsonl::OutputMode>,

    /// List this workspace's sessions and exit.
    #[arg(long, conflicts_with_all = ["session_id", "resume"])]
    list: bool,

    /// Export one session of this workspace and exit. Markdown by default; `--format json`
    /// for the raw event document. Only the current workspace's sessions can be exported.
    #[arg(
        long,
        value_name = "SESSION_ID",
        conflicts_with_all = ["prompt", "resume", "list", "search"]
    )]
    export: Option<String>,

    /// Search this workspace's sessions for message text and exit. Prints one
    /// `session-id`/time/one-line-snippet row per hit; no match exits 0 with a note on stderr.
    #[arg(
        long,
        value_name = "TEXT",
        conflicts_with_all = ["session_id", "prompt", "resume", "list", "export"]
    )]
    search: Option<String>,

    /// Fork a session: create a new session whose initial history is the parent's
    /// effective history at a turn boundary. Needs no model and reads no key.
    #[arg(
        long,
        value_name = "SESSION_ID",
        conflicts_with_all = ["prompt", "resume", "list", "export", "search"]
    )]
    fork: Option<String>,

    /// The parent seq to fork at. Omitted, the parent's last turn boundary is used.
    #[arg(long, value_name = "SEQ", requires = "fork")]
    at: Option<u64>,

    /// A mode of its own: `radian trust …` or `radian config …`. Neither needs `--model`,
    /// reads a key, creates a session file or touches the network.
    #[command(subcommand)]
    command: Option<Command>,

    /// Export format: `markdown` (the readable transcript) or `json` (the event document).
    #[arg(long, value_name = "FORMAT", value_enum, default_value_t = ExportFormat::Markdown, requires = "export")]
    format: ExportFormat,

    /// Write the export here instead of stdout. Refuses to overwrite unless `--force`.
    #[arg(long, value_name = "FILE", requires = "export")]
    out: Option<PathBuf>,

    /// Overwrite `--out` if it exists.
    #[arg(long, requires = "out")]
    force: bool,

    /// Include the assistant reasoning in the export. Off by default.
    #[arg(long, requires = "export")]
    include_reasoning: bool,

    /// Include the raw provider payloads in the export. Off by default.
    #[arg(long, requires = "export")]
    include_provider_payload: bool,
}

impl std::ops::Deref for Cli {
    type Target = CommonArgs;

    fn deref(&self) -> &CommonArgs {
        &self.common
    }
}

impl std::ops::DerefMut for Cli {
    fn deref_mut(&mut self) -> &mut CommonArgs {
        &mut self.common
    }
}

/// `radian acp`: the same conversation flags, served over the Agent Client Protocol
/// (ADR 0049). It has no line prompt, no `--output` and no `--yes`: input and approvals
/// arrive over the protocol.
#[derive(Parser, Default)]
#[command(
    name = "radian acp",
    version,
    about = "Serve one session over the Agent Client Protocol (stdio)"
)]
pub struct AcpCli {
    /// The conversation-shaping flags, shared with `radian exec` (ADR 0049).
    #[command(flatten)]
    pub(crate) common: CommonArgs,
}

impl Cli {
    /// A `Cli` carrying only one management command, everything else at its default. The
    /// top-level `radian trust`/`login`/`config` build this so they run the **same** dispatch
    /// the parser feeds (ADR 0032).
    pub fn for_command(command: Command) -> Self {
        Self {
            command: Some(command),
            ..Self::default()
        }
    }

    /// [`Cli::for_command`] with the workspace `radian exec --workspace DIR trust …` would
    /// carry.
    pub fn for_trust(workspace: Option<String>, command: TrustCommand) -> Self {
        Self {
            command: Some(Command::Trust { command }),
            common: CommonArgs {
                workspace,
                ..CommonArgs::default()
            },
            ..Self::default()
        }
    }
}

/// Parses `args` (program name included) and runs it to completion, returning the process
/// exit code. This is what `radian exec` calls (the TUI passes the argv): clap's own errors
/// (a usage error, `--help`, `--version`) exit inside [`Cli::parse_from`], exactly as the
/// binary always did.
pub fn parse_and_run<I, T>(args: I) -> i32
where
    I: IntoIterator<Item = T>,
    T: Into<std::ffi::OsString> + Clone,
{
    run_blocking(Cli::parse_from(args))
}

/// Runs the parsed CLI to completion and returns the exit code: the runtime is built here and
/// torn down with a bound, exactly as the headless command always did.
pub fn run_blocking(cli: Cli) -> i32 {
    // ADR 0043 decision 2 (fix round 1 A): a subagent child receives its parent's `--header`
    // values in `RADIAN_CHILD_HEADERS`. They are read — and the variable is removed from this
    // process's environment — **here**, before the runtime below is built: `remove_var` may only
    // run while the process has one thread, and the multi-thread runtime is what starts the
    // others. From here on the headers live only in the `Setup` this run builds, so no process
    // this child starts can inherit the secret.
    let child_headers = radian_host::take_child_headers_from_env();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("tokio runtime");
    let code = runtime.block_on(run(cli, child_headers));
    // The session is closed on every path inside `run`. Dropping a runtime waits for its
    // blocking threads, and the stdin reader's blocking read cannot be interrupted: with stdin
    // still open it would hold the process here until the user typed another line.
    runtime.shutdown_background();
    code
}

/// Parses an `acp` command line (program name included) and serves it to completion.
///
/// The `radian` binary's `acp` subcommand passes the arguments after `acp`; clap's own
/// errors (`--help`, `--version`, a usage error) exit inside [`AcpCli::parse_from`], as they
/// do for `radian exec`.
pub fn parse_and_run_acp<I, T>(args: I) -> i32
where
    I: IntoIterator<Item = T>,
    T: Into<std::ffi::OsString> + Clone,
{
    run_acp_blocking(AcpCli::parse_from(args))
}

/// Runs `radian acp` to completion and returns the process exit code. The runtime is built
/// here and torn down with a bound, and the child headers are taken before the runtime exists,
/// exactly as [`run_blocking`] does.
pub fn run_acp_blocking(cli: AcpCli) -> i32 {
    let child_headers = radian_host::take_child_headers_from_env();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("tokio runtime");
    let code = runtime.block_on(acp::run(cli.common, child_headers));
    runtime.shutdown_background();
    code
}

pub async fn run(mut cli: Cli, child_headers: Result<Vec<String>, String>) -> i32 {
    // `radian trust` and `radian config` are modes of their own: no model, no key, no session
    // file, no network. They are handled before `setup`, like the session-management commands.
    if cli.command.is_some() {
        if cli.list
            || cli.export.is_some()
            || cli.search.is_some()
            || cli.prompt.is_some()
            || cli.resume.is_some()
        {
            eprintln!("radian: a subcommand cannot be combined with a session command");
            return USAGE_ERROR;
        }
        match cli.command.take() {
            Some(Command::Trust { command }) => return run_trust(&cli, command),
            Some(Command::Config { command }) => return run_config(&cli, command),
            // D3: the credential commands are modes of their own — no model, no session
            // file; `radian login` talks to the named endpoint once (the verification).
            Some(Command::Login { provider }) => return login::run_login(provider).await,
            Some(Command::Logout { provider, name }) => {
                return login::run_logout(provider, name).await;
            }
            None => unreachable!("checked just above"),
        }
    }
    if cli.list {
        return finish(inspect::list_sessions(&cli));
    }
    // The session-management commands never touch the model or the network: they run before
    // `setup` (so no key is required) and never create a session file.
    if let Some(session_id) = &cli.export {
        return finish(inspect::export_session(&cli, session_id));
    }
    if let Some(query) = &cli.search {
        return finish(inspect::search_sessions(&cli, query));
    }
    if let Some(parent_id) = &cli.fork {
        return match inspect::fork_session(&cli, parent_id).await {
            Ok(()) => 0,
            Err((message, code)) => {
                eprintln!("radian: {message}");
                code
            }
        };
    }
    let setup = match setup::setup(&cli, child_headers).await {
        Ok(setup) => setup,
        Err(e) => {
            eprintln!("radian: {}", e.0);
            return USAGE_ERROR;
        }
    };
    // ADR 0020 decision 5: never move a user's data; print a copy-pasteable command instead.
    // Only when the default location is in use (an explicit --session-dir opted out).
    if cli.session_dir.is_none()
        && std::env::var("RADIAN_SESSION_DIR").map_or(true, |dir| dir.is_empty())
        && let Some(hint) = radian_host::legacy_sessions_hint()
    {
        eprintln!("{hint}");
    }
    let redact_secrets = setup.secrets.clone();
    match chat::chat(setup, cli).await {
        Ok(code) => code,
        Err(e) => {
            eprintln!("radian: {}", redact(&e.0, &redact_secrets));
            USAGE_ERROR
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::{CommandFactory, Parser};
    use std::collections::BTreeSet;

    /// The long options of a parser's own command object (not its subcommands).
    fn top_level_long_options(command: &clap::Command) -> BTreeSet<String> {
        command
            .get_arguments()
            .filter_map(|arg| arg.get_long().map(|long| format!("--{long}")))
            .collect()
    }

    /// ADR 0043 §4: `--tools` is in `--help`, and its text names every built-in tool and the
    /// core set from the two lists the parser reads.
    #[test]
    fn the_tools_flag_help_names_the_catalog_and_the_core_set() {
        let command = Cli::command();
        let tools = command
            .get_arguments()
            .find(|arg| arg.get_long() == Some("tools"))
            .expect("--tools exists");
        assert!(!tools.is_hide_set(), "--tools is a documented flag");
        let help = tools
            .get_long_help()
            .or_else(|| tools.get_help())
            .expect("--tools has help")
            .to_string();
        let ticked = |names: &[&str]| {
            names
                .iter()
                .map(|name| format!("`{name}`"))
                .collect::<Vec<_>>()
                .join(", ")
        };
        let flat = help.split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(
            flat.contains(&ticked(&radian_host::BUILT_IN_TOOLS)),
            "{flat}"
        );
        assert!(flat.contains(&ticked(&radian_host::CORE_TOOLS)), "{flat}");
    }

    /// `radian acp` accepts exactly `radian exec`'s conversation flags: the line-prompt and
    /// print-and-exit inputs are the only difference, and the hidden internal flags are
    /// accepted too. Mutation: drop a shared flag from `CommonArgs`, or add an exec-only flag
    /// to `AcpCli` → this fails naming it.
    #[test]
    fn acp_accepts_execs_conversation_flags_and_nothing_else() {
        let exec = top_level_long_options(&Cli::command());
        let acp = top_level_long_options(&AcpCli::command());
        let exec_only: BTreeSet<String> = [
            "--prompt",
            "--image",
            "--output",
            "--yes",
            "--list",
            "--export",
            "--search",
            "--fork",
            "--at",
            "--format",
            "--out",
            "--force",
            "--include-reasoning",
            "--include-provider-payload",
        ]
        .into_iter()
        .map(str::to_owned)
        .collect();
        let expected: BTreeSet<String> = exec.difference(&exec_only).cloned().collect();
        assert_eq!(
            acp, expected,
            "radian acp must accept every conversation flag radian exec accepts"
        );
        // The brief's named flags are absent, including the short `-p`.
        for flag in ["--prompt", "--output", "--yes"] {
            assert!(!acp.contains(flag), "{flag} must be absent from radian acp");
        }
        assert!(
            !AcpCli::command()
                .get_arguments()
                .any(|arg| arg.get_short() == Some('p')),
            "radian acp has no -p"
        );
        assert!(
            AcpCli::try_parse_from(["radian acp", "-p", "hi"]).is_err(),
            "the parser refuses -p"
        );
        // The hidden internal flags a wrapper sets are accepted.
        for flag in [
            "--no-config-mcp",
            "--parent",
            "--parent-seq",
            "--tool-cancel-grace-ms",
        ] {
            assert!(acp.contains(flag), "radian acp misses the shared {flag}");
        }
    }

    /// Every visible long option of `radian acp` is documented somewhere in
    /// `docs/user/cli.md`, and the page names the subcommand. The flags are the `radian exec`
    /// rows, so this is the `acp` half of the same drift test. Mutation: rename a shared flag
    /// without updating the page → this fails naming it.
    #[test]
    fn every_acp_long_option_appears_in_cli_md() {
        let manifest = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let cli_md = std::fs::read_to_string(manifest.join("../../docs/user/cli.md"))
            .expect("cli.md exists");
        assert!(cli_md.contains("radian acp"), "cli.md names radian acp");
        let options: Vec<String> = AcpCli::command()
            .get_arguments()
            .filter(|arg| !arg.is_hide_set())
            .filter(|arg| arg.get_id() != "help" && arg.get_id() != "version")
            .filter_map(|arg| arg.get_long().map(|long| format!("--{long}")))
            .collect();
        assert!(!options.is_empty(), "radian acp has options");
        let missing: Vec<_> = options
            .iter()
            .filter(|option| !cli_md.contains(option.as_str()))
            .collect();
        assert!(
            missing.is_empty(),
            "these radian acp long options are missing from docs/user/cli.md: {missing:?}"
        );
    }

    /// `radian exec`'s per-turn model call limit defaults to the
    /// value both hosts share (1000), **not** radian-core's own `DEFAULT_MAX_MODEL_CALLS` (32).
    /// Mutation: point the field's `default_value_t` at `radian_core::DEFAULT_MAX_MODEL_CALLS`
    /// → this fails.
    #[test]
    fn the_default_model_call_limit_is_the_shared_host_value() {
        let cli = Cli::try_parse_from(["radian exec", "--model", "m"]).unwrap();
        assert_eq!(cli.max_model_calls, radian_host::DEFAULT_MAX_MODEL_CALLS);
        assert_eq!(radian_host::DEFAULT_MAX_MODEL_CALLS, 1000);
        assert_ne!(
            radian_host::DEFAULT_MAX_MODEL_CALLS,
            radian_core::DEFAULT_MAX_MODEL_CALLS,
            "the host default is deliberately higher than the runtime's own fuse"
        );
        let explicit =
            Cli::try_parse_from(["radian exec", "--model", "m", "--max-model-calls", "5"]).unwrap();
        assert_eq!(explicit.max_model_calls, 5);
    }

    /// `radian acp`'s per-turn model call limit without `--max-model-calls` is the shared host
    /// value (1000), and that is the value its `--help` and the manual state: the help names
    /// the default and says it applies to `radian acp` and to `-p` runs, and the `cli.md`
    /// rows and `acp.md` name the same number. Mutations (T-0026-M1, M2): point the shared
    /// flag's `default_value_t` at `radian_core::DEFAULT_MAX_MODEL_CALLS`, or drop
    /// `radian acp` from its help → this fails.
    #[test]
    fn acps_default_model_call_limit_is_the_documented_one() {
        let default = radian_host::DEFAULT_MAX_MODEL_CALLS;
        assert_eq!(default, 1000);

        let acp = AcpCli::try_parse_from(["radian acp"]).unwrap();
        assert_eq!(acp.common.max_model_calls, default);
        // The `Cli` the ACP server builds for its session carries the parsed value through.
        let session_cli = Cli {
            common: acp.common.clone(),
            ..Default::default()
        };
        assert_eq!(session_cli.max_model_calls, default);
        let explicit = AcpCli::try_parse_from(["radian acp", "--max-model-calls", "7"]).unwrap();
        assert_eq!(explicit.common.max_model_calls, 7);

        let help = AcpCli::command().render_long_help().to_string();
        let flat = help.split_whitespace().collect::<Vec<_>>().join(" ");
        let at = flat
            .find("--max-model-calls")
            .expect("acp help names the flag");
        // The flag's entry runs to the next option's ` --`.
        let entry = &flat[at..];
        let entry = &entry[..entry[2..].find(" --").map_or(entry.len(), |end| end + 2)];
        assert!(entry.contains(&format!("[default: {default}]")), "{entry}");
        assert!(
            entry.contains(&format!("The default, {default},")),
            "{entry}"
        );
        assert!(entry.contains("`radian acp`"), "{entry}");
        assert!(entry.contains("`-p`"), "{entry}");
        assert!(entry.contains("no radian command uses it"), "{entry}");

        let manifest = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let read = |name: &str| {
            std::fs::read_to_string(manifest.join("../../docs/user").join(name)).unwrap()
        };
        let cli_md = read("cli.md");
        let rows: Vec<&str> = cli_md
            .lines()
            .filter(|line| line.starts_with("| `--max-model-calls`"))
            .collect();
        assert_eq!(rows.len(), 2, "the TUI and the radian exec rows");
        for row in rows {
            assert!(row.contains(&format!("| `{default}` |")), "{row}");
            assert!(row.contains("`radian acp`"), "{row}");
        }
        let acp_md = read("acp.md");
        assert!(
            acp_md.contains(&format!("a turn may make {default} model calls")),
            "acp.md states the default"
        );
    }

    /// User-facing `--help` text never names an ADR: render `radian exec --help` and
    /// every subcommand's help and assert none contains `ADR`.
    /// Mutation: put `(ADR 0008)` back into one help string → this fails.
    #[test]
    fn help_text_names_no_adr() {
        fn collect(command: &clap::Command, out: &mut Vec<String>) {
            let mut command = command.clone();
            out.push(command.render_long_help().to_string());
            for sub in command.get_subcommands() {
                collect(sub, out);
            }
        }
        let mut pages = Vec::new();
        collect(&Cli::command(), &mut pages);
        assert!(pages.len() > 4, "the tree has a root and subcommands");
        for page in &pages {
            assert!(!page.contains("ADR"), "help names an ADR:\n{page}");
        }
    }

    /// Every long option of every `radian exec` subcommand appears in `docs/user/cli.md`.
    /// Mutation: delete one `--flag` row from cli.md → this fails naming it.
    /// Why the clap tree is the source that cannot drift: it is the parser itself, so a
    /// renamed or added flag fails here without any list to update. Hidden flags are test
    /// seams, not user surface, so they are not required.
    #[test]
    fn every_long_option_appears_in_cli_md() {
        use clap::CommandFactory;
        let manifest = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let cli_md = std::fs::read_to_string(manifest.join("../../docs/user/cli.md"))
            .expect("cli.md exists");
        fn collect(command: &clap::Command, out: &mut Vec<String>) {
            for arg in command.get_arguments() {
                if arg.is_hide_set() {
                    continue;
                }
                if let Some(long) = arg.get_long() {
                    out.push(format!("--{long}"));
                }
            }
            for sub in command.get_subcommands() {
                collect(sub, out);
            }
        }
        let mut options = Vec::new();
        collect(&Cli::command(), &mut options);
        assert!(!options.is_empty(), "the tree has options");
        let missing: Vec<_> = options
            .iter()
            .filter(|option| !cli_md.contains(option.as_str()))
            .collect();
        assert!(
            missing.is_empty(),
            "these long options are missing from docs/user/cli.md: {missing:?}"
        );
    }

    /// The `cli.md` headings whose tables list `radian exec` flags. Each heading is an
    /// anchor: a table elsewhere on the page is never read.
    const CLI_FLAG_HEADINGS: &[&str] = &["## `radian exec`", "## `radian trust`"];

    /// Every closed `radian exec` value set appears in its option's rows of
    /// `docs/user/cli.md`, and every defaulted option's default appears in its row.
    /// Mutation: drop one value from a `--format` row → this fails naming the flag.
    /// Why the code is the source that cannot drift: the possible values and defaults come
    /// from the clap tree itself (the parser); `--kind` and `--include-usage` read the
    /// parsers' own consts, and the login choices come from the descriptor list. Hidden
    /// flags are test seams, not user surface, so they are not required; clap's own
    /// `--help`/`--version` are documented once in the TUI table. Each flag's rows are read
    /// only from the anchored sections' tables; a row in another table never counts.
    #[test]
    fn cli_option_values_and_defaults_appear_in_cli_md() {
        let manifest = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let cli_md = std::fs::read_to_string(manifest.join("../../docs/user/cli.md"))
            .expect("cli.md exists");
        // Every table under the flag headings, flattened into one row list. The headings
        // are the anchors; a table in any other section is never read.
        let rows: Vec<Vec<String>> = CLI_FLAG_HEADINGS
            .iter()
            .flat_map(|heading| radian_coding::drift::tables_under(&cli_md, "cli.md", heading))
            .flatten()
            .collect();
        // The flag's rows, from any table under the anchored headings. The flag column differs
        // per table: the `radian exec` table lists the flag first, and the `radian trust`
        // table lists the subcommand first and the flags in its second cell. Every table here
        // ends with a prose cell ("What it does"), so a flag named in any cell but the last
        // matches; a flag another row's prose merely mentions never joins its set.
        fn table_rows<'a>(rows: &'a [Vec<String>], flag: &str) -> Vec<&'a Vec<String>> {
            rows.iter()
                .filter(|row| {
                    row.iter()
                        .take(row.len().saturating_sub(1))
                        .any(|cell| cell.contains(flag))
                })
                .collect()
        }
        // The default must sit in the row's Default cell (the Allowed/Value cells would
        // mask a changed default). A table without a Default column (`radian trust`'s)
        // names the default in its flag cell, as ``(default `30`)``; only the text after the
        // word `default` counts, so the same value in the set above it never passes.
        fn default_in_row(row: &[String], default: &str) -> bool {
            if row.len() >= 4 {
                row[2].contains(default)
            } else {
                let default = default.to_lowercase();
                row.iter().any(|cell| {
                    let cell = cell.to_lowercase();
                    cell.find("default")
                        .is_some_and(|at| cell[at..].contains(default.as_str()))
                })
            }
        }
        fn collect(
            command: &clap::Command,
            out: &mut Vec<(String, String, Vec<String>, Vec<String>)>,
        ) {
            for arg in command.get_arguments() {
                if arg.is_hide_set() {
                    continue;
                }
                let id = arg.get_id().to_string();
                if id == "help" || id == "version" {
                    continue;
                }
                if let Some(long) = arg.get_long() {
                    // Flags take no value: presence is the value. Options that take a
                    // value report their closed sets and defaults.
                    let takes_value = arg.get_action().takes_values();
                    let mut values: Vec<String> = if takes_value {
                        arg.get_possible_values()
                            .iter()
                            .map(|value| value.get_name().to_owned())
                            .collect()
                    } else {
                        Vec::new()
                    };
                    let defaults: Vec<String> = if takes_value {
                        arg.get_default_values()
                            .iter()
                            .map(|value| value.to_string_lossy().into_owned())
                            .collect()
                    } else {
                        Vec::new()
                    };
                    // `--include-usage` takes an optional boolean: both spellings work.
                    if id == "include_usage" {
                        values = vec!["true".to_string(), "false".to_string()];
                    }
                    out.push((format!("--{long}"), id, values, defaults));
                }
            }
            for sub in command.get_subcommands() {
                collect(sub, out);
            }
        }
        let mut options = Vec::new();
        collect(&Cli::command(), &mut options);
        assert!(!options.is_empty(), "the tree has options");
        for (flag, _id, values, defaults) in &options {
            let table = table_rows(&rows, flag);
            if table.is_empty() {
                // Prose-documented flags (config import): presence
                // only, no value set to check.
                assert!(
                    cli_md.contains(flag.as_str()),
                    "{flag} is missing from docs/user/cli.md"
                );
                continue;
            }
            for row in &table {
                for value in values {
                    assert!(
                        row.iter().any(|cell| cell.contains(value.as_str())),
                        "{flag} row is missing value {value}: {row:?}"
                    );
                }
                for default in defaults {
                    assert!(
                        default_in_row(row, default),
                        "{flag} row is missing default {default}: {row:?}"
                    );
                }
            }
        }
        // The login choices are the descriptor list: every id is offered in the login
        // section, so a new built-in fails here until the page names it.
        let login_start = cli_md
            .find("## `radian login`")
            .expect("the login section exists");
        let login_end = cli_md[login_start..]
            .find("\n## ")
            .map(|index| login_start + index)
            .unwrap_or(cli_md.len());
        let login_section = &cli_md[login_start..login_end];
        assert!(!login_section.is_empty(), "the login section is empty");
        for (id, _description) in radian_host::login_choices() {
            assert!(
                login_section.contains(id.as_str()),
                "the login section misses provider {id}"
            );
        }
    }
}
