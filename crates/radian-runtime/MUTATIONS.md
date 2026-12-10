# `radian-runtime` mutation record

New rows use the id `<task id>-M<n>` (for example `TK0034-M1`); see "Mutation records" in `AGENTS.md`.

Two passes, both in one-shot worktrees (`/tmp/runtime-mut`, `/tmp/runtime-mut2`), every
mutation run with `--no-fail-fast`, `git checkout --` after each, `git status --short`
empty at the end.

## Queue semantics (`/tmp/runtime-mut`, base `e728916`)

| # | Mutation | Caught by | Result |
|---|---|---|---|
| M1 | full inbox silently drops the input (returns a fake id instead of `Err`) | `queue::a_full_inbox_refuses_and_returns_the_rejected_message` | ✅ failed |
| M2 | `cancel` occupies the queue (advances the enqueue `seq` / consumes capacity) | `queue::cancel_ignores_capacity_and_is_idempotent` | ✅ failed |
| M3 | a repeated `cancel` produces a second effect (generation incremented every call) | same | ✅ failed |
| M4 | `inject` wakes the driver (passes `wake = true`) | `queue::inject_does_not_wake_an_idle_driver_but_followup_and_steer_do` | ✅ failed |
| M5 | `followup` does not wake the driver | same | ✅ failed |
| M6 | `steer` enqueues into `NextTurn` instead of `NextStep` | `queue::the_four_operations_map_to_the_documented_lanes` | ✅ failed |
| M7 | lanes push to the front (FIFO becomes LIFO) | `queue::lane_order_is_fifo_by_enqueue_seq`, `queue::the_four_operations_...` | ✅ failed |

## Durability, recovery and configuration (`/tmp/runtime-mut2`, base `ddc0c38`)

| # | Mutation | Caught by | Result |
|---|---|---|---|
| M-D1 | `InputAdmitted` is written without waiting for the transcript (a fabricated `transcript_index`) | `driver::durable_event_order_and_index_correspondence` (index must equal the `MessageAppended.index`), `driver::steer_applies_after_the_tool_batch` | ✅ failed |
| M-D2 | recovery requeues inputs that were already admitted | `recovery::an_admitted_input_is_not_replayed`, `recovery::crash_traversal_recovers_every_prefix` | ✅ failed |
| M-D3 | configuration is applied mid-turn (right after `start_turn` instead of at the boundary) | `driver::a_config_change_is_not_seen_by_the_turn_that_queued_it` | ✅ failed |
| M-D4 | runtime events are mapped into `journal_records()` (they would enter `replay`/`repair`) | `runtime_events::runtime_events_never_enter_the_transcript_fold` | ✅ failed |
| M-D5 | a runtime event's `critical` is hard-coded `false` instead of coming from the type | `runtime_events::every_runtime_event_writes_its_documented_critical_flag` | ✅ failed |
| M-D6 | `append_runtime_event` does not advance `seq` (the two counters collide) | `runtime_events::runtime_events_keep_seq_continuous_and_do_not_touch_the_message_index` | ✅ failed |

13/13 caught, none equivalent. The brief's list is covered: "queue full silently drops" (M1),
"`cancel` occupies the queue" (M2), "a repeated cancel has two effects" (M3), "`InputAdmitted`
before the transcript" (M-D1), "an admitted message is replayed" (M-D2), "`inject` wakes the
driver" (M4), "configuration applies immediately" (M-D3), plus the unblock brief's "`critical`
from the caller" (M-D5), "runtime events in `journal_records()`" (M-D4) and "the two counters
collide" (M-D6).

## Notes

- M1 had to fabricate an id to return `Ok`; the test catches it on the `Full` variant.
- M2 was two edits (an extra `seq` advance plus a guard change) because `cancel` must be made
  to *observably* occupy the queue.
- M-D3 was two edits (remove the boundary call, add a mid-turn call) for the same reason.

## ADR 0015 resume 基线 + BudgetRelax 清理（`/tmp/radian-mut`，base `b9c43c2`）

一次性检出 `git worktree add --detach HEAD`（HEAD = `b9c43c2`），每个变异用 `git checkout --`
恢复、`git status --short` 为空；全部 `cargo test -p radian-runtime --test budget --no-fail-fast`。

| # | 变异 | 结果 | 抓住它的测试 |
|---|---|---|---|
| M-B1 | `Driver::open` 不再调用 `restore_budget_baseline`（resume 后只能估算） | ✅ failed (rc 101) | `resume_restores_the_reported_baseline` |
| M-B2 | `reported_baseline` 让**第一条**带 `input` 的报告胜出（`baseline.is_none()` 才写） | ✅ failed (rc 101) | `resume_uses_an_earlier_report_when_the_last_has_no_input` |
| M-B3 | `BudgetRelax::take` 用 `load(false)` 代替 `swap(false)`（标志永不清除） | ✅ failed (rc 101) | `relaxing_once_sends_the_blocked_request_and_restores_the_guard` |

M-B3 正是本切片补的洞：原测试只跑两轮，`load` 变异照样绿。第三轮（不重新 `relax_once`）让
「标志泄漏到下一轮」可观察，才抓住它。M-B2 的变异是「取错那次报告」的实例（first-wins）；取
「最后一条报告」而不要求它带 `input` 的变异由同一测试覆盖（输出-only 报告若被当成 0，投影与
基线就不是 900）。

## 模型错误只结束这一轮（ADR 0017，2026-10-13）

一次性 worktree `/tmp/resil2-mut`（从 `159489f` 创建，用完删除，**不共享 target 目录**），
`--no-fail-fast`；每个变异后从副本还原，`git status --short` 为空。

| # | 变异 | 结果 | 抓住它的测试 |
|---|---|---|---|
| M1 | `is_fatal` 恒为 `true`（模型错误仍让 driver 结束） | ✅ 抓住 (rc=101) | `driver::tests::only_model_errors_are_non_fatal` |
| M2 | 模型错误路径不写 `TurnFinished` | ✅ 抓住 (rc=101) | `provider_failure::a_failed_model_request_ends_the_turn_and_writes_turn_finished` |
| M3 | adapter 的 `mask` 改成恒等（`TurnFailed.message` 带上 key） | ✅ 抓住 (rc=101) | `provider_failure::the_turn_failed_message_never_contains_the_key` |
| M4 | `is_fatal` 把 `Journal` 也算非致命 | ✅ 抓住 (rc=101) | `driver::tests::only_model_errors_are_non_fatal` |

M3 改的是 `agent-provider-anthropic/src/model.rs` 的 `mask`（与上一轮 M25 同一处），本轮由新的
**落盘记录**测试抓住：`TurnFailed.message` 会写进会话文件，因此它不能含 key。

## 已 claim 未 admit 的 steer 要回队（ADR 0011，2026-10-13）

一次性 worktree `/tmp/resil3-mut`（从 `c0640b7` 创建，用完删除，**不共享 target 目录**），
`--no-fail-fast`；变异后从副本还原，`git status --short` 为空。

| # | 变异 | 结果 | 抓住它的测试 |
|---|---|---|---|
| M5 | 去掉 `requeue_unadmitted` 调用（回到旧行为：claim 了但没应用就丢） | ✅ 抓住 (rc=101) | `steering_after_failure::a_steer_accepted_during_a_failing_turn_is_requeued_and_used_once` 与 `..._max_tokens_finish_...`（两条都失败） |

M5 同时证明"必须先在旧代码上失败"：去掉 requeue 就是旧代码，两条测试都失败。

## hook 错误也非致命（ADR 0017 第三轮，2026-10-13）

一次性 worktree `/tmp/hookerr-mut`（从 `7baa68e` 创建，用完删除，**不共享 target 目录**），
`--no-fail-fast`；变异后从副本还原，`git status --short` 为空。

| # | 变异 | 结果 | 抓住它的测试 |
|---|---|---|---|
| M6 | `is_fatal` 把 `Hook` 改回致命 | ✅ 抓住（unit rc=101；e2e rc=101，看门狗 5s 触发） | `driver::tests::only_model_and_hook_errors_are_non_fatal` 与 `hook_failure::a_before_model_hook_error_ends_the_turn_and_the_session_continues` |
| M7 | `is_fatal` 把 `Journal` 也算非致命 | ✅ 抓住 (unit rc=101) | `driver::tests::only_model_and_hook_errors_are_non_fatal` |

**两条变异未运行，因为对应的修复代码不存在**（brief 要求的另外两条）：

- "hook 失败不补结果"、"已执行的调用也被覆盖成错误" —— 前提不成立。复核发现
  `before_tool_call`/`after_tool_call` 的错误**不结束本轮**（fail closed：给该调用一条
  `hook_error` 结果并继续），而会 `RunError::Hook` 的两个点（`before_model_call` /
  `after_model_response`）都在本步 assistant 消息 commit **之前**跑，本批次没有未完成的调用。
  所以没有"补结果"的代码可变异；正确性由 `radian-core::hooks` 的两条测试与
  `hook_failure` 的端到端测试钉住（transcript 每个 tool_call 都有结果）。

## ADR 0018：不再写 `ContextBudgetReached`（`pi/guard`）

一次性 worktree `/tmp/radian-guard-mut`（HEAD = `8825691`，独立 target），`--no-fail-fast`；
变异后 `git checkout --` 还原、`git status --short` 为空。

| # | 变异 | 结果 | 抓住它的测试 |
|---|---|---|---|
| M8 | `run_turn` 在 `TurnFinished` 前重新写 `ContextBudgetReached` | ✅ caught (rc 101) | `an_over_budget_turn_completes_and_writes_no_context_budget_event`（`assert_no_context_budget_event` 发现事件） |

历史值仍可读：`a_historical_budget_stop_still_reads_and_resumes` 手写一份旧格式会话
（`TurnOutcome::ContextBudget` + `ContextBudgetReached`），`Session::open` 能读，`Driver` 能 resume。

## compact-core：resume 基线与已提交替换（ADR 0018 §B）

Base: `0f5d5e2` · 一次性检出 `/tmp/ccore-mutB`（detached，跑完删除）· `--no-fail-fast`。

| # | 变异 | 抓住它的测试 | 结果 |
|---|---|---|---|
| M9 | `reported_baseline` 不在 `TranscriptReplaced` 处重置（采用替换前的 usage 作基线） | `driver::tests::the_baseline_ignores_usage_before_a_replacement` | ✅ failed |

1/1 抓住。

## ccore-2：唤醒分支的死锁（ADR 0018 §A / ADR 0011）

Base: `4d43e03` · 一次性检出 `/tmp/ccore-mutC`（detached，跑完删除）· `--no-fail-fast`。

| # | 变异 | 抓住它的测试 | 结果 |
|---|---|---|---|
| D1 | 唤醒分支恢复 `drain_steering`（`InputClaimed` 在 step 暂停于替换段中途时等闸门） | `compaction_gate::a_steer_during_an_open_segment_does_not_deadlock_the_driver` | ✅ failed（watchdog `Elapsed`） |

1/1 抓住。测试用 `SessionJournal::pause_next_segment_append()`（段内 commit 前停在 `Notify`）+
`Driver::testing_wake_branch()` 确定性地进入唤醒分支：修复前 driver 在该分支写 `InputClaimed`
时永久等待闸门，5 秒 watchdog 触发而不是挂住；修复后 step 继续、段提交、steer 在提交之后被 claim。

## compact-overflow：控制通道（ADR 0018 §手动）

Base `dc307e6` · 一次性检出 `/tmp/covf-mut` · 独立 `CARGO_TARGET_DIR` · `git checkout --` 还原。

| # | 变异 | 抓住它的测试 | 结果 |
|---|---|---|---|
| M6 | 手动 `/compact` 把说明 `commit` 进 transcript（runtime 侧看到 `MessageAppended`） | `compact_control::compact_between_turns_commits_and_enqueues_nothing` | ✅ failed |

## ADR 0026 D11 + 审查 M3：resume 合并全部 ConfigChanged（2026-10-14）

Base `442f55a` · 一次性 worktree `/tmp/radian-pi-mut-4`。

| # | 变异 | 抓住它的测试 | 结果 |
|---|---|---|---|
| C1 | 恢复时按"种类"各留最后一条（thinking 被 approval 挤掉） | `driver::resume_merges_every_config_change_not_one_per_kind` | ✅ |

## ADR 0026 D9：收尾排空（2026-10-13）

Base `43ddbff` · 一次性检出 `/tmp/auto-mut`（detached，跑完删除）· 独立 `CARGO_TARGET_DIR` ·
变异后 `git checkout --` 还原。

| # | 变异 | 应体现 | 抓住它的测试 |
|---|---|---|---|
| RR-A1 | `run()` 去掉收尾的 `apply_pending_config`（最后一回合中排队的变化随退出丢失） | 退出前排空队列，resume 能恢复 | pty `pty_auto_key_approves_once_and_enables_auto`（journal 断言）FAILED |

1/1 抓住。回合边界上的正常排空由本 crate 既有测试覆盖；这里钉住的是"开关发生在最后一
回合中、宿主随即退出"的那一条路径。

## 端到端 journal → resume → 压缩 → provider 请求（e2e-resume 片）

Base `a858ba6` · 一次性 worktree `/tmp/e2e-mut`（`git worktree add` 自本片 HEAD，跑完删除）·
每个变异 `git checkout -- .` 还原、`git status --short` 为空。变异脚本带 `assert old in s`。

| # | 变异 | 应体现 | 抓住它的测试 |
|---|---|---|---|
| E1 | `TranscriptFold::commit` 不安装已提交的替换（`self.history = pending.messages` 改成丢弃） | resume 必须恢复替换后的 transcript，而不是压缩前的全量历史 | `e2e_resume_compaction::*_resume_after_compaction_sends_the_summary_and_the_originals` FAILED（"the summary is sent"，两个适配器都失败） |
| E2 | `compacted_history` 写入 origin 时丢掉 `user_messages`（正文仍渲染） | 原话必须在 `origin` 里，读回（第二次压缩）不靠正文解析 | 同上 FAILED（"the first user's words survive the second compaction"，两个适配器） |
| E3 | `Driver::open` 不 `restore_transcript_revision`（resume 后 revision 从 0 起） | 滚动压缩的 revision 必须严格递增 | 同上 FAILED（`Compacted { revision: 1 }` 而非 `revision: 2`，两个适配器） |

3/3 抓住，无等价变异。E1/E3 的代码在 `radian-core`/`radian-runtime` 的产品路径上；由本片新增的
`e2e_resume_compaction` 专门抓住。

## ADR 0018：摘要设置随 /model 后的活动路由换算（2026-10-15）

Base `6df1351` · 在本任务工作树内施加后从副本还原（`cmp` 确认）· `--no-fail-fast`。

| # | 变异 | 抓住它的测试 | 结果 |
|---|---|---|---|
| S1 | 设置在启动时冻结（`run_turn` 不把 `turn_compaction_settings` 放进 `options.compaction_settings`，Core 永远用启动路由的 wire 形式） | `driver::the_summary_settings_follow_a_switch_to_an_anthropic_route`、`driver::the_summary_settings_follow_a_switch_to_an_openai_route` | ✅ failed |

1/1 抓住。去掉那一行后，Anthropic 路由的摘要仍带启动路由的 `reasoning_effort`，反向则仍带
`thinking`，两个方向的测试都红（`left` 是启动形式、`right` 是当前路由形式）。这正是审查指出的
bug：provider 会以 400 拒绝，压缩随之失败。

## ADR 0011：a leftover sleeping steer opens the next turn (2026-10-17)

Base `1d1e7d8` · mutations applied in this worktree, each saved to `/tmp` with `cp`, applied,
run, then restored with `cp` and confirmed with `cmp` (`git status --short` empty after) ·
`--no-fail-fast` · only the catching binary ran
(`cargo test -p radian-runtime --test leftover_steer`).

| # | Mutation | Caught by | Result |
|---|---|---|---|
| L1 | `claim_next_turn` drops the idle rule (claims `next_turn` only, as before the revision) | `leftover_steer::a_waking_steer_left_at_the_end_of_a_turn_opens_the_next_one` (the ADR's test 1: the driver sleeps after turn 1, no second turn) and `leftover_steer::a_resumed_waking_next_step_entry_opens_a_turn_on_open` | ✅ 2 failed |
| L2 | `Inbox::inject` passes `wake = true` (an inject is treated as waking) | `leftover_steer::an_idle_inject_does_not_open_a_turn_and_is_absorbed_by_the_next_followup` (a turn starts on the idle inject) | ✅ failed |
| L3 | the reader ignores the old-journal default (`d.wake.unwrap_or(true)` instead of the lane: `next_turn` true, `next_step` false) | `leftover_steer::an_old_journal_next_step_entry_without_wake_does_not_open_a_turn` (the entry reads as waking and opens a turn) | ✅ failed |

3/3 caught, none equivalent. The revision's own doc-comment says every surviving decision is
pinned by a test: L1 by tests 1 and 3, L2 by test 2, L3 by test 4.


## The driver forwards a turn's claim to the host (TK0222, 2026-10-28)

Branch `work/TK0222-acp-prompt-waits-for-its-own-turn`. The driver now reports
`RuntimeEvent::InputClaimed` to the `RuntimeEvents` sink (after the journal append), both for the
input that opens a turn and for the inputs `drain_steering` merges into it, so a host learns
which turn will answer its own message. The mutation was applied in place to
`crates/radian-runtime/src/driver.rs` and restored from `.radian/mut/runtime-driver.rs` (`cmp`
identical). Test: `cargo nextest run -p radian-runtime --locked --profile sandbox --test
pending_wake`. Unmutated, the binary passed 5/5.

| # | Mutation | Result | Test that caught it |
|---|---|---|---|
| TK0222-M2 | `drain_steering` writes the merged `InputClaimed` to the journal but does not forward it to the sink | ✅ 1 failed | `pending_wake::an_absorbed_pending_wake_does_not_open_another_turn` ("the merged claim reaches the runtime-event sink": the sink never saw the notice's id) |

## TK0236: StopFailure and Notification

`cargo nextest run -p radian-runtime --test provider_failure --locked --profile sandbox`.

| # | Mutation | Result | Test that caught it |
|---|---|---|---|
| TK0236-M1 | the driver no longer calls `on_stop_failure` on a model error | ✅ 1 failed (rc=100) | `provider_failure::stop_failure_fires_only_for_a_model_error_turn` (no kind reached the sink) |

## TK0323: a closed inbox refuses a racing claim (2026-11-05, branch `work/TK0323-session-close-followups`)

`claim_next_turn` checks the closed flag under the queue lock, so a prompt that crosses a host's
close cannot open a turn the teardown would drop. The mutation was applied in place to
`crates/radian-runtime/src/inbox.rs` and restored from `.radian/bak/inbox.rs` (`cmp` identical).

| # | Mutation | Result | Test that caught it |
|---|---|---|---|
| TK0323-M1 | `claim_next_turn` no longer checks the closed flag | ✅ 1 failed (rc=100) | `inbox::tests::a_closed_inbox_never_claims_a_turn` (a waiting entry was claimed after the close) |

1/1 caught.
| turn-time-notices-M1 | a turn with a time limit tells the model the time left at 50% and 80%: `TimeNotices::due` returns `None` once any mark is passed | ✅ 2 failed | `radian-runtime::driver::a_turn_with_a_time_limit_tells_the_model_the_time_that_is_left`, `a_step_that_passes_both_marks_sends_one_notice` (no `[time limit]` message in the next request) |
| turn-time-notices-M2 | a mark is told once: the driver never calls `mark_sent` after the inject | ✅ 1 failed | `radian-runtime::driver::a_turn_with_a_time_limit_tells_the_model_the_time_that_is_left` (the request after the 70 s step holds a second notice) |

## T-0028: a notice is rights-neutral (2026-12-10, branch `work/T-0028-job-notice-turn-approval`)

Each mutation was applied by hand to `src/inbox.rs`, the `radian` binary rebuilt, the named test run, and the file restored from a copy.

| # | Mutation | Result | Test that caught it |
|---|---|---|---|
| T-0028-M1 | `input_drained` reports a notice's `System` source too, so a job notice admitted mid-turn lowers the turn | ✅ 1 failed | `radian-exec::acp::a_job_notice_admitted_mid_turn_leaves_approvals_with_the_client` (the call after the notice never reached the client) |
| T-0028-M2 | the claim's `queued` list keeps a waking notice's source | ✅ 1 failed | `radian-host::turn_source::a_notice_steered_into_a_user_turn_keeps_the_approver` |

2/2 caught.
