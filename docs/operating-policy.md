# Operating policy and recoverable non-convergence stops

The objective is an independently accepted result within the operating bounds,
or a recoverable stop that explains what prevents completion. The guard addresses
fruitless repetition. Cost is diagnostic context, not a dollar-budget system.
This follows the Sirocco maintainer agent's 22 October 2026 addendum; its older
campaign examples motivated the change and do not measure this version's results.

## Normal behaviour and defaults

The guard applies to normal unattended builds, in standard and supplied-contract
modes, without a new campaign option or obligation inventory. Interactive sessions,
connection tests and configure are outside the build-run ledger. Existing repair,
output/provider retry, remediation and capacity-recovery limits still apply.

| Limit | Default | Meaning |
| --- | --- | --- |
| `max_no_progress_reviews` | 2 | Bounds three separate counts after a baseline review. These cover repair/review transitions without an independent closure, transitions with unassessable evidence, and fresh Verify sessions repeating the same partial review. |
| `max_recurring_finding_reviews` | 2 | Reopening rounds for the same independently closed finding within a change. Other closures cannot disguise repeated regression of that finding. |
| `max_requests_per_stage` | 12 | Runner-dispatched backend requests for a stage/change, including continuations, compatibility retries, timeout classifier calls and billable compaction/naming operations. |
| `max_apply_repair_requests` | 48 | Separate allowance for each Apply or Repair stage when using the defaults. An explicit `max_requests_per_stage` applies to these stages too unless you also set this field. |
| `max_replans_without_verified_progress` | 2 | Capacity-recovery attempts without an intervening independent Verify/acceptance milestone. Checked before restoring a candidate's baseline. |
| `max_request_seconds` | 3600 | Initial allowance for a model request. Apply/Repair also reassess observed progress. |
| `request_progress_grace_seconds` | 900, or 1800 with `--frontier-worker` | Reassessment window after fresh implementation or check observations in Apply/Repair. |
| `max_active_seconds` | unset | Optional cumulative active time across normal resumes, including independent acceptance. Paused/offline time is excluded. |

These are operating defaults, not claims that a particular round count diagnoses
every project. A newly discovered real defect remains valid and blocking.
Independent closures with evidence count as progress even when another genuine
defect appears. Repair claims, smaller documents, commits, checked tasks and
assigned-ID percentages do not reset the no-progress trend. Missing structured
review history makes that trend unknown; it breaks the consecutive comparison.
Repeated unassessable outcomes reach the same allowance with a distinct
`review_evidence_gap` stop: consolidate independent reporting before another
product repair. Missing evidence is not proof of waste or a product defect.
Request and existing recovery bounds still apply.

The request limits apply to all worker types. The progress watchdog can give a
running request more time. Each new continuation still spends a request, so a
worker that repeatedly returns early cannot loop indefinitely. The stop report
shows the count and the applicable limit in `trend.stage_requests` and
`trend.stage_request_limit`.

An explicit `INCOMPLETE` result means authorized work remains without an external
decision or input. The runner continues automatically under the existing stage
request allowance instead of asking the operator to run an identical resume.
Other stages keep their session. Apply and Repair use the progress watchdog;
other stages retain their original deadlines. Verify uses one same-session
continuation, then retains its partial review and starts a fresh verifier with
the exact outstanding areas and prior evidence. Neither partial coverage nor
known blockers alone authorize Repair before review is complete.

If successive verifier sessions on identical, fingerprinted inputs keep reporting
the same unfinished coverage, the runner stops at Verify with
`stalled_incomplete_review`. The default allows a baseline and two repeats,
normally six Verify requests including the same-session continuations. The
comparison uses each reported area's ID, status, sources and paths, the
limitations on unfinished areas, and each finding's ID, status, kind, evidence
kind, sources and scope. Reordering a list or rewording the evidence for an
existing finding leaves the count intact. A changed limitation, new coverage,
or changed finding scope starts a fresh comparison. Missing structured coverage
or unknown candidate fingerprints break the streak.

A plain resume at the same limit makes no further model call. If an open
finding is actionable, the maintainer can use `--resume --direction 'Repair
F0001 …'` to enter Repair with the saved evidence. Independent Verify still
has to close the finding and finish the outstanding areas. To give Verify
another bounded attempt instead, raise `max_no_progress_reviews` in an
explicit `--resume --operating-policy PATH` override.

Incomplete review handoffs do not consume repair cycles or count as unsuccessful
repair/review transitions. Independent closures recorded during partial review
still count when the completed review arrives; genuine reopening remains subject
to the recurrence guard. Missing structured coverage stays unknown. All backend
dispatches consume the same cumulative request allowance across fresh sessions
and manual resumes. An exhausted allowance stops before another model request;
the report includes the latest unfinished stage work and partial review's
findings, area limitations and evidence path. Diagnose that obstacle or explicitly
authorize a justified cumulative allowance change before resuming. `BLOCKED`
continues to require external intervention, and substantive process errors and
missing-status protocol recovery are not converted to autonomous continuation.

Repeated commands or unchanged file hashes alone never establish waste, nor that
a defect pre-existed. Dependency/caller changes can affect unchanged code. Review
snapshots and original review records remain available for diagnosis, with that
uncertainty stated. Native/live premise changes can require repeated execution;
the existing conservative check-receipt rules still govern reuse. The guard
neither suppresses new findings nor substitutes a cheaper acceptance route.

### Progress-aware implementation timeouts

At the request limit, Apply or Repair reassesses recorded evidence rather than
stopping solely because an hour has passed. Fresh tracked/non-ignored worktree
contents, including the declared product repository, can earn the configured
grace window. Timestamps, commits, narration, reads and status polling alone do
not renew it. Previously observed worktree versions do not renew it on a revert
or an unchanged rewrite. Input sampling is bounded to 4096 entries and 64 MiB;
unavailable or incomplete fingerprints never count as changed inputs.

Direct check telemetry also retains recent history and outstanding checks across
quiet checkpoints. Recognised shell/command checks include common build/test
commands, named check/native/proof scripts, TLC/TLAPS/Apalache and Kubernetes
waits. A first command/input combination or an execution after changed known
worktree inputs can earn time. Replays, new call IDs, descriptions and increased
tool wait limits do not make the same execution new. Completion is evidence of
an observed result, including failure; transport success is not a test pass.

A pending check may wait until its declared tool deadline, measured from its
observed start. When a tool wait expires, the watchdog reassesses the request.
Within the original request allowance the agent can collect the result of the
background task. Beyond that allowance the watchdog looks for independent
evidence, such as a live check receipt, another eligible check still within its
deadline, or recent implementation work. Once the allowance and supporting
evidence have both expired, the watchdog reaches its timeout decision. A late notification
without a command exit code earns no additional time. If telemetry provides no
wait bound, the pending observation gets only one grace window from its start. A missing
result is not independent proof that an OS process is live. Prefer the check
helper for exact command/runtime inputs, externally changing dependencies and
independently observed process liveness. These checks run before the timeout classifier.

The existing `opsx-build check` receipt rules also remain in force. An eligible
check can run within its own timeout or earn the selected grace window after new
evidence. A first completed execution, a failure-to-pass transition, or a fresh
execution with known changed inputs counts. A live command can run to its own timeout. Once a
receipt for that command and working directory has supported continuing the
dispatch, a repeat can qualify while running if the receipts show changed
execution inputs.
Cached receipts and repeated results without changed inputs do not move that
deadline. The helper's repeat rules cannot be bypassed through its raw tool
telemetry.

The runner rechecks live receipts, records the evidence for continuing, and
reaches the timeout decision when that evidence expires. Apply and Repair have no fixed worker-stage
deadline: `local_worker_timeout_minutes` still bounds Explore, Propose and Verify.
The initial allowance remains the first reassessment point. No-progress reviews,
recurring findings, stage request counts, replans, cumulative active-time limits
and individual check timeouts remain in force. Contract preflight,
transport/control operations, compaction and independent acceptance keep their
own deadlines. Set `request_progress_grace_seconds` to another positive number to
change the window after a result, or to `null` to disable evidence-based progress
extensions. Use `--timeout-classifier off` as well for a fixed request limit.

## Timeout classifier

With a configured Claude frontier, `--timeout-classifier report-only` is the
default. When a stage request would time out, the runner asks that frontier for
one tool-free assessment. The campaign stops at the usual checkpoint, and the
stop report shows the recommendation, reasoning and expected next observation.

Use `on` to let an unattended run act on an `EXTEND` recommendation. The same
live agent request gets one extension of up to 15 minutes, capped at its original
request allowance. Ordinary progress checks still apply after that interval.
`STOP`, `INSUFFICIENT`, an unavailable classifier or an invalid recommendation
preserves the timeout. The classifier call has a 30-second limit, consumes one
remaining stage request, and appears in the usage journal. An empty evidence
packet or an exhausted stage request budget skips the call. The cumulative active
time limit, local worker stage deadlines, preflight, cancellation and acceptance
gates retain their own limits. Control operations such as compaction use their
ordinary timeout.

```sh
opsx-build --timeout-classifier on execute
opsx-build --resume --timeout-classifier on
```

Both commands apply the setting to future timeouts. Resume starts at the normal
checkpoint. It asks for a fresh assessment if that invocation reaches a timeout.
To save the mode in the campaign, include the flag during `autoconfigure`.
A launch or resume flag overrides the campaign setting for that invocation.
Use `--timeout-classifier off` to skip these frontier calls. Local-only runs and
other frontier backends use the ordinary watchdog in report-only mode. Explicit
`on` requires a Claude frontier.

The classifier receives a bounded summary assembled at the timeout. It includes
stage and timing, recent tool names, recognized command words, call/result
fingerprints, exit status and output lengths, plus available watchdog
observations and check receipts for the active stage and change. Source files, full commands, output text and conversation history
are omitted. An extension requires a specific next observation and a reference
to evidence in the packet. Stage completion still requires the ordinary result
and its independent gates.

## Durable state and reports

Normal runs also retain a [passive progress corpus](progress-corpus.md) for
later human annotation and assessor evaluation. Capture availability does not
control watchdog decisions. Reassessment evidence and pending-check state are
also retained in the request's operating-policy ledger.

The checkpoint references a private Git-metadata directory, normally:

```text
.git/opsx-build/policy/<run>/
  ledger.json
  owner.lock
  stop.json
  stop.txt
  summary.json
  summary.txt
```

The ledger retains selected limits and policy revisions, request identities,
backend/session/stage, outcomes, reported cost or unknown, elapsed active time,
review/finding references, no-progress/recurrence trends, recovery counts and
unresolved operations. It is written before dispatch and after outcomes. Exclusive
ownership prevents concurrent resumes from consuming one allowance twice.
Normal resume, bootstrap-to-delivery handoff and campaign iteration changes keep
the same ledger. Review histories superseded by supported decomposition remain
recorded; new scope does not reset cumulative request/usage evidence. Check-helper
scope is also carried across those iteration changes.

Run summaries are observations saved on completion, failure and clean pause.
They include bootstrap/slice durations and commits, wall-clock and active time,
and run-scoped model/request totals. They do not reset allowances or establish
acceptance. Detailed usage is selected by this ledger's request IDs, so historical
runs in the shared usage log do not inflate the result. Older timing/usage gaps
stay explicit. Slice timing remains durable across resume; wall clock includes
offline time, while active time and request time are separate measurements.

A stop occurs after retaining a completed stage result and before the next model
request. An in-flight timeout uses cancellation instead; that stage is incomplete.
The report is refreshed after backend cleanup with the actual checkpoint stage
and request outcome. It includes:

- The trigger and counters against selected limits.
- The next stage, last independent milestone and remaining findings, including
  governing sources, consequences and required corrections/decisions.
- Supporting review-round paths and request/backend/session identities.
- Known reported cost subtotal and the number of attempts with unknown cost.
- Preserved work, any unconfirmed cancellation and a concrete recovery action.

The report requires no diagnostic model call. Policy stops are separate from
accepted completion, product findings and model-capacity escalation. There is no
automatic policy-driven rollback/subdivision, model upgrade, prompt experiment or
purchase of another diagnostic round. Explicit capacity recovery retains its own
contract and limits, with policy preflight before its rollback.

## Selecting and changing limits

A JSON file can override the defaults. All numeric limits must be positive,
and unknown properties are rejected. To change only Apply and Repair, use
`{"max_apply_repair_requests": 64}`. Verify and the other stages keep 12 requests
each. To give every stage the same limit, set only `max_requests_per_stage`.
The following policy allows eight requests per stage, including Apply and Repair.

```json
{
  "max_no_progress_reviews": 3,
  "max_requests_per_stage": 8,
  "max_active_seconds": 14400
}
```

Select it for a new run with `--operating-policy PATH`. It may also be saved as a
normal argv setting in `opsx-build.md`. The run stores the selected values.
Plain `--resume` preserves them, including a previous 12-request limit for
Apply and Repair. An explicit `--resume --operating-policy PATH` loads the
replacement policy with current defaults for omitted settings and keeps
requests already spent.

```sh
opsx-build --repo /path/to/project --resume \
  --operating-policy /path/to/revised-policy.json \
  --direction 'Correct the governing rule across the affected paths and add its failing regression'
```

Do this after inspecting the stop's diagnosis and necessary external decisions.
The new allowance is cumulative. Raising a no-progress limit from 2 to 3 permits
one additional unsuccessful repair/review transition, not three fresh attempts.
Normal resume with the same exhausted allowance stops without another model call.
Request timeouts can resume the incomplete stage within the remaining request
allowance; diagnose the timeout or revise the limit rather than blindly repeat it.

If the process died without a final outcome, or cancellation was not confirmed,
the report identifies the unresolved request/session. Establish that the owned
backend work has stopped before resuming. The explicitly selected resume policy
can acknowledge exactly those reconciled IDs:

```json
{
  "acknowledge_unresolved_requests": ["request-id-from-stop-report"]
}
```

This does not invent a cost, mark its stage passed, or reset request/trend history.
Acknowledgements of old IDs cannot acknowledge a future request. Preserve the
checkpoint and ledger; forgetting/deleting them starts another run and discards
the protection of cumulative history.

## Acceptance and observation limits

The original requirements, source precedence and protected inputs remain
authoritative. Independent final commands retain their exact text, sequence and
timeouts and always execute independently of check receipts. An active-time stop
can interrupt that gate; its results/logs are retained as incomplete and resume
must rerun the pinned gate. No operating limit grants acceptance.

The runner counts dispatches it owns. Provider-internal requests, hidden subagent
work and automatic work inside a harness are not separately observable requests.
A CLI dispatch can contain several harness turns, including streamed steering
or compaction; its dispatch count is not a count of provider inference calls.
The request runtime bound still applies to that dispatch.
Cost reports may be absent or arrive at completion; recorded cost is a known
subtotal, never a claimed invoice cap or a zero total for unknown work. A forced
kill may lose part of the current active-time interval; its unfinished dispatch
is retained as unresolved instead of silently granting another attempt. The
report flags that active-time gap; the saved elapsed value is a known subtotal,
and acknowledgement does not reconstruct missing time. Runtime
cancellation includes transport shutdown/control grace; the deadline does not
certify that every external service stopped instantaneously. Unconfirmed cleanup
is explicitly reported and blocks further dispatch pending reconciliation.

## Validation and Sirocco handoff

Deterministic fixtures cover productive repairs, persistent open findings,
reopening despite other progress, missing coverage/usage, request bounds inside
backend continuations, pinned policy files, bounded explicit resume, cumulative
history across iterations, pre-rollback stops, owned-child cancellation and an
interrupted independent gate. Existing acceptance and evidence-reuse regressions
remain required. These establish runner behaviour, not a measured reduction in
live model waste or a universal optimal threshold.

The maintainer needs no new project semantics or rewritten campaigns. For a fresh
evaluation, retain frozen inputs and model settings; inspect avoided requests,
actionability, false alarms on productive repair and substantive defects caught.
Use ordinary defaults first unless a different operating allowance is deliberate.
Existing campaign inputs, workspaces and processes are outside this change.
