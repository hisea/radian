---
description: Permission tiers, trust, approval, and sandbox behavior.
---

# Permissions

Radian has two permission tiers.
Use `workspace` for sandboxed work.
Use `full` for unsandboxed work.
The default tier is `full`.
The startup line names the active tier.
Switch tiers with `--profile <tier>`.
Switch tiers inside the interface with `/access <tier>`.
A project file can only narrow the tier to `workspace`.
A project value of `full` warns and has no effect.

The `workspace` tier confines writes to the workspace.
The `workspace` tier runs shell commands under the OS sandbox.
The `workspace` tier leaves the network on.
The `workspace` tier keeps the repository write rules active.
The `full` tier runs without a sandbox.
The `full` tier runs without built in prompts.
Deny rules still deny in both tiers.
The sandbox still applies in `workspace` when approval is automatic.

The file tools read the workspace, read-only roots, and more under `full`.
A workspace path is a relative path, or an absolute path inside the workspace: an absolute path under the workspace root, in either spelling of the root, is taken as its relative remainder, in every tier.
Name a read-only root as an absolute path or with `~`, in either tier.
Read-only roots are the cargo registry sources, every toolchain's sources, and each discovered skill's directory.
Name any other absolute or `~` path only under `full`.
The file tools never read the sandbox's deny set, in either tier.
The deny set is, under `$HOME`: `.ssh`, `.aws`, `.gnupg`, `.netrc`, `.npmrc`, `.config/gcloud`, `.docker/config.json`, `Library/Application Support/Google/Chrome`, `Library/Application Support/Firefox`, `Library/Safari`, and `Library/Cookies`.
Under `~/.radian` (or `$RADIAN_HOME`) it is the sessions directory (or the one `--session-dir` names), `credentials/`, `trust/`, and `access/`.
Under the `workspace` tier the shell cannot read any of it.
The check follows symbolic links, so a link that points into the deny set is refused too.
A refused read says the path is in the sandbox's deny set.
Under `full` the shell is not limited by the deny set; use `workspace` to keep it from the shell too.
Writes stay in the workspace in every tier.

Trust controls project resources.
A new repository starts untrusted.
Untrusted projects do not load project skills.
Untrusted projects do not load project servers.
Untrusted projects still read context files as data.
Pass `--trust` to trust this run only.
Pass `--no-trust` to distrust this run only.
Neither flag writes to disk.
Confirm trust once to save it.
Show or change the saved decision with `/trust` inside the interface
(`/trust status` shows the current directory's decision and its source;
`/trust on`, `/trust off` and `/trust forget` change disk state only and take effect
at the next start) or with `radian trust status|on|off|forget|list` outside it.
After `/trust on` the next start shows no hint; after `/trust off` the hint says the
project is distrusted.

In an untrusted project every command the `shell` tool starts carries git safety keys
in its environment.
This covers a foreground command, a background job, `!` and `!!`, both tiers, and an
approved outside-sandbox call.
The keys are `GIT_CONFIG_COUNT`, then `GIT_CONFIG_KEY_<n>` and `GIT_CONFIG_VALUE_<n>`,
numbered from `0`.

| Key | Value | When |
|---|---|---|
| `core.fsmonitor` | `false` | always |
| `core.hooksPath` | `/dev/null` | always |
| `core.attributesFile` | `/dev/null` | always |
| `filter.<name>.clean`, `filter.<name>.smudge`, `filter.<name>.process` | empty | for each filter name the effective git configuration sets |
| `filter.<name>.required` | `false` | for each such filter name |
| `diff.external` | `true` | only when the effective git configuration sets it |
| `diff.<name>.command` | `true` | for each diff driver that sets it |
| `diff.<name>.textconv` | `cat` | for each diff driver that sets it |

Git hooks do not run, and filter commands run nothing.
A plain `git diff` shows no patch while the effective git configuration sets
`diff.external`; a driver that sets `command` shows no patch for its paths, while one
that sets `textconv` passes the content through and keeps the text diff.
The git command itself still succeeds, and `--stat` and `--name-only` still work.
A project whose own test suite tests hooks or filters gives different results.
Nothing in the transcript warns you.

Trust the project to remove the keys: the startup prompt, `--trust`, `radian trust on`,
or `/trust on`.
The `shell` tool and `!`/`!!` read the decision when the session starts, so all of them keep
the keys until the next start: `/trust on` saves the choice but changes nothing until then.
A trusted project gets no keys, and the hooks and filters you installed run as usual.

Approval controls questions.
Use `on-ask` to ask when a rule says so.
Use `always` to ask for every call a rule does not deny.
Use `never` to turn questions into denials.
Use `auto` to answer every question with allow.
Set the policy with `--approval <policy>`.
Set the policy in the file with `[permissions] approval`.
Set the policy for one session with `/auto on` or `/auto off`.
Pass `--yes` to approve every tool call without asking.
Deny rules still deny with `--yes`.
The sandbox still applies with `--yes`.
A value of `auto` in the file has no effect under `full`.

Managing the session's own background jobs needs no approval, because the
command was approved when it started.

## Who is asked

A question goes to whoever started the turn: you in the interface, the client
under `radian acp`, the terminal in `radian exec`.
Radian also writes notices of its own into a session: a background job's
completion, a job that was running when the session stopped, a time-limit mark
of `--turn-timeout-secs`, a context file found mid-session, and the built-in
stop validator's own continuation (see [`hooks`](hooks.md)).
A notice never changes who is asked.
A notice that joins a running turn leaves that turn's questions where they were.
A turn a job's completion opens by itself asks whoever the turn that started the
job could ask, even when other turns ran in between, so a job you started keeps
asking you.
A turn the stop validator's continuation or another notice opens by itself asks
whoever the previous turn asked.
A turn that has no one to ask still refuses every call that needs approval: a
`Stop` hook's continuation turn (also one the stop validator's text joins), a
notice that opens a session's very first turn, or the wake turn of a job that
such a turn started.
The refusal starts `approval unavailable:` and tells the model to stop making
changes that need approval, commit nothing new, and end the turn with a report
of what is done and what still needs approval.
A `PermissionRequest` hook can still answer on such a turn (see
[`hooks`](hooks.md)).

Allow named shell prefixes with `--allow-shell-command "<prefix>"`.
Repeat the flag for more prefixes.
Only a simple command matches.
A compound command needs every part to match.
A compound command with one unmatched part still asks.
