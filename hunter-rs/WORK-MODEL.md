# WORK-MODEL.md: pausing, holding and giving up

**Status: implemented** (#88), as described below, with the deviations listed in the PR that implemented it. This describes the model for how per-finding work gets paused, held for an operator, and given up; §1–§4 describe the problems it replaced. Repo-level work (hunt and the analysis scans) is on the same model since #92; §17 lists only what differs for it.

It came out of the review of #56. That PR fixed one runaway loop, but it showed that "blocked", "suspended" and "stuck" are each represented differently for every kind of work, in places that don't agree.

---

## 1. The problem today

| Symptom | Where |
|---|---|
| "Held" only exists for fix. It is three separate facts: `findings.status = blocked`, `jobs.state = suspended` and `jobs.blocker IS NOT NULL`. Each place that needs to know evaluates its own combination of them. | `block_fix_job`, `held_fix_blockers`, `list_resumable_jobs`, `retire_stranded_suspensions`, `resume_plan`, `prepare_blocked_resume` |
| `jobs.blocker` is copied into every resumed attempt and never cleared. Once a chain has been held, every later attempt carries the text. | `create_job` |
| "An operator requeued this" is inferred from `blocker` being set. A daemon restart in the middle of a resume, or a `release_claim` before the worker runs, makes the same inference true without any operator, and the chain resumes past the give-up ceiling. | `resume_plan` (`operator_requeued`), `requeue_stranded_fixes`, `release_claim` |
| What a hold is about (a missing prerequisite vs. a failure streak) is told apart by the `stuck: ` prefix of free text. | `streak_hold_report`, `is_streak_hold` |
| Job rows are records of attempts, yet they are rewritten after the fact: give-up flips `suspended` → `failed`, a hold flips a `failed`/`give-up` row back to `suspended`, the sweep marks rows `finding-moved`. | `retire_suspended_job`, `block_fix_job`, `retire_stranded_suspensions` |
| A recheck that keeps failing goes back to `new` with no reason, and looks exactly like a fresh finding. | `handle_recheck_failure` |
| A harvest given up on a **merged** PR has no way back: `merged` doesn't accept a verdict, no harvest endpoint exists, and the UI shows nothing. | `record_harvest_failure`, `FindingStatus::awaits_verdict` |
| An engage that fails without suspending (the worker doesn't reach `Done`, the push or the reply fails) leaves the attention flag set. Engage is the highest finding tier, so the PR is picked again every cycle, with no counter. | `record_engage` (Err arm), see the comment in `withdraw_pr` |
| A given-up engage chain only sets the PR's attention aside. That is visible as an `error` event, not as a state. | `count_given_up_chain`, `Store::set_attention_aside` |
| A `backend.run` error isn't counted for any kind. The cycle fails, and the same work is picked again 5 minutes later. | `run_*`, `daemon::compute_sleep_s` |
| A tree that can't be made (`open_workspace` fails) isn't counted for harvest and engage. The work stays in its tier and is picked again every cycle. #5 fixed this for fix and recheck. | `run_harvest`, `start_engage` |

---

## 2. Terms

| Term | Meaning |
|---|---|
| **Finding** | A reported defect or improvement, with a lifecycle status (`new`, `queued`, `pr_open`, `merged`, …). |
| **Kind** | One kind of per-finding work: `recheck`, `fix`, `engage`, `harvest`. |
| **Work item** | One piece of work: a finding × a kind. It is **active** while the finding is in that kind's tier (§6.1). |
| **Attempt** | One worker run, i.e. one `jobs` row. |
| **Chain** | Attempts linked by `jobs.resumed_from`, continuing the same transcript and tree. |
| **Paused** | A work item with a checkpoint and no hold. The scheduler continues it on its own. |
| **Checkpoint** | The attempt whose transcript and tree the next attempt continues from. |
| **Failure** | An attempt, or a step before one, that ended without the work's outcome and without a pause (§7). |
| **Streak** | The number of consecutive identical failures of a work item. |
| **Ceiling** | The bound on how far the scheduler continues a chain on its own (`MAX_RESUME_ATTEMPTS`, `GIVE_UP_MULTIPLE`). |
| **Hold** | A work item stopped for an operator. It has a typed reason and a release. |
| **Release** | An operator's decision that ends a hold, recorded with who, when and which action. |

---

## 3. Principles

1. **Control flow reads state, never history.** Explicit state fields are what decisions use. History records what happened: it is never rewritten, and nothing decides from it. Every state change appends its history entry in the same transaction.
2. **Every kind is treated the same.** Each kind can pause, fail, get stuck and be held, through one shared mechanism. Kinds differ only in what counts as their outcome, what counts as a failure, and which release actions make sense.
3. **Every automatic retry is bounded.** By the streak, by the ceiling, or both. Nothing is retried every cycle without bound.
4. **Every give-up is visible and recoverable.** It ends in a hold with a typed reason and an explicit way out. It never ends in a silent status change or a flag.
5. **Operator decisions are data.** A release is a row, not something inferred from a leftover column.
6. **Each question has one answer in one place.** "Is this work item held?" and "what does it continue from?" are each one query, used by every tier, the preview, the sweep and the API.

---

## 4. Facts, state and derived values

```mermaid
flowchart LR
  subgraph Facts["Facts: append-only, never rewritten"]
    J["jobs: one row per attempt, how it ended, spend, transcript"]
    E["events: human-readable log"]
  end
  subgraph State["State: small, mutable, constrained by the schema"]
    F["findings.status: lifecycle"]
    W["finding_work: streak, checkpoint"]
    H["work_holds: active row = held"]
  end
  subgraph Derived["Derived: computed, never stored"]
    C["chain attempts and spend since the last release"]
    N["needs-you list"]
    T["timeline"]
  end
  J --> C
  H --> C
  H --> N
  J --> T
  E --> T
  W -. "checkpoint_job_id" .-> J
```

- **Facts.** A `jobs` row is written when the attempt starts and completed once, when it ends. After that, nothing changes it: not a give-up, a hold, or a sweep. `jobs.state = suspended` means only "this attempt ended paused". It no longer means "this is resumable".
- **State.** It is small enough that the schema can enforce its invariants (a unique index for "at most one active hold").
- **Derived values** are fine as long as they aggregate immutable facts plus state. The problems in §1 come from deriving decisions from copied or rewritten data.

A `work_holds` row is both state and history. The active row (`released_at IS NULL`) is the current hold. Released rows are the record of past holds and their releases. Rows are only ever appended, and releasing one only fills in its `released_*` columns.

## 5. The finding lifecycle

This section walks a finding from the moment a scan files it to every terminal state, in the target model. It shows where each kind of work happens, where holds can occur, and who causes each transition. Where today's code differs, the difference is called out.

### 5.1 Status groups

| Group | Statuses | Owned by | Work item active |
|---|---|---|---|
| Inbox | `new`, `note` | the operator | none |
| Before a PR | `rechecking`, `queued`, `fixing` | the scheduler | recheck, fix |
| PR | `pr_open` | the forge and engage | engage |
| After the PR | `merged`, `closed`, until harvested | harvest | harvest |
| Terminal | `merged` once harvested, `superseded`, `rejected`, `wontfix` | nobody, except the reopen paths in §5.3 | none |

`blocked` no longer exists: a held fix stays `queued`.

### 5.2 Main path

```mermaid
stateDiagram-v2
  direction TB
  state decline <<choice>>
  state classify <<choice>>
  [*] --> new: a scan files it
  new --> rechecking: operator Recheck
  rechecking --> new: verdict confirmed
  rechecking --> superseded: verdict stale
  rechecking --> rejected: verdict invalid
  new --> queued: operator Queue
  queued --> fixing: scheduler claims it
  fixing --> queued: attempt paused or failed
  fixing --> pr_open: PR shipped, after the pre-PR review (§5.7)
  fixing --> decline: worker declines
  decline --> superseded: superseded, duplicate, obsolete
  decline --> rejected: wrong
  decline --> wontfix: unwanted
  decline --> new: unclassified decline
  pr_open --> pr_open: engage replies, pushes, or finds nothing to do
  pr_open --> merged: forge reports merged
  pr_open --> closed: forge reports closed, or engage withdraws
  merged --> [*]: harvest reviewed it, stays merged
  closed --> classify: harvest classifies
  classify --> superseded: superseded, duplicate, obsolete
  classify --> rejected: wrong
  classify --> wontfix: unwanted
  classify --> new: abandoned
  superseded --> [*]
  rejected --> [*]
  wontfix --> [*]
```

While a finding sits in `rechecking`, `queued`/`fixing`, `pr_open`, or `merged`/`closed` before harvest, the matching work item runs through the shared machine in §6.2: it can be idle, running, paused or held. None of that changes the finding's status. The only status moves the scheduler makes on its own are the ones drawn above, plus `fixing` ↔ `queued` around each fix attempt.

Two edges need a word:
- **Engage** changes the status only when it withdraws (`WITHDRAW.md` → `closed`). Everything else it does (replying, pushing review fixes, deciding there is nothing to do) leaves the finding `pr_open`; that's the self-loop. §5.4 draws engage in full: what raises the attention flag, each outcome, and its hold.
- **Back to `new`:**
  - A **declined fix** goes back to `new` when its decline file has no valid classification (`parse_decline`). The fix playbook's list doesn't offer `abandoned`, but the parser accepts it, so a fix worker writing it would land the finding in `new` too.
  - A **closed PR** goes back to `new` when the harvest classifies its closure as `abandoned`, which `harvest-closed.md` does offer.
  - In both cases the outcome says nothing about the finding, so it goes back to triage (`Unclaimed::from(ClosureClass)`).

### 5.3 Side transitions

These come from the operator, from later scans, and from the dep-update machinery:

```mermaid
stateDiagram-v2
  direction LR
  state "note" as noted
  new --> rejected: operator verdict
  new --> wontfix: operator verdict
  new --> noted: operator verdict
  noted --> queued: operator verdict
  noted --> rejected: operator verdict
  noted --> wontfix: operator verdict
  closed --> queued: operator verdict
  closed --> rejected: operator verdict
  closed --> wontfix: operator verdict
  closed --> noted: operator verdict
  queued --> new: operator Unqueue
  rejected --> new: a scan refiles it after its anchor changed
  new --> superseded: dep update no longer proposed
  superseded --> new: dep update proposed again
  queued --> superseded: dep update handed over to its replacement
  pr_open --> queued: pr_open without a PR URL, legacy rows
```

- **Every edge is guarded:** every status write lands only while the finding is still at the status its writer read, so no writer overwrites a move made between its read and its write. Every edge outside a fix claim is a `transition::Transition` that names it, made by `Store::transition`, or inside a writer's own transaction when it lands with other writes (a hold's release, a closed harvest's stamp, a dep-update handover's other half, which refuses the whole handover if either half conflicts). The variant fixes its sources, one status or either of two (`Sources`); an operator's verdict (`OperatorVerdict`, built only from a status that awaits one) applies only while the finding is still at the status `/api/verdict` read before checking it, and replaces the earlier verdict's reason and anchor even when it gives no reason. What a transition records with the status (a verdict's reason and anchor, a confirmed recheck's revised analysis) lands in the same guarded write. A PR's end (`pr_open → merged`, `pr_open → closed`) is not a `Transition`: a status cannot tell the PR its writer read from the one the finding shipped next, and `pr_state` has one row per finding. `Store::end_pr` takes the PR (`PrRef`: the URL the writer read and its number) with the `PrEnding`, and writes the move and the end in `pr_state` together, only while the finding is still `pr_open` with that PR, checked under the write lock; `PrEnded::OtherPr` otherwise. So a finding is never `merged` or `closed` over a `pr_state` that does not say so, and an old PR's end never closes the finding under its next PR. A `Moved::Conflict` (for a PR's end, `PrEnded::Conflict` or `PrEnded::OtherPr`) leaves the other decision standing: the endpoint answers 409; the PR sync neither records the PR merged or closed nor counts it; a recheck's verdict is dropped whole (no analysis, outcome or verdict event); and an engage withdrawal hands nothing to the harvest, so one closure can't be harvested twice. A hold's release (`HoldReleased`) uses the status read with the hold in the same transaction. The only status writes outside `Transition` are a PR's end (`Store::end_pr`, above) and a fix claim's own moves (below). The unguarded writes (`set_finding_status`, `set_finding_verdict`, `set_anchored_verdict`, `set_finding_pr_open`, and the `pr_state` ends `mark_pr_merged` and `mark_pr_closed`) exist only in a `test-support` build, as fixtures.
- **Reopening:** `rejected → new` is `Transition::Reopened`, used when a worker-anchored rejection's files changed and a scan files the finding again (`verdict_anchors`). `wontfix` has no anchor and is never reopened.
- **Daemon restart, or a fix claim dropped unreleased:** `fixing → queued` (`requeue_stranded_fixes` at startup, `requeue_stranded_claim` after a cycle) is the same move as `FixClaim::release`. It isn't a separate status path, and it spares a claim a `running` job still holds. At startup `recovery::reconcile_and_log` releases every `fixing` claim; the global form takes the startup token (`Unreconciled`), so nothing can run it beside a live fix. While the daemon runs, a claim is a value: `CycleScope::claim_fix` returns it as a `FixClaim`, and only that value moves the finding out of `fixing` again (`release` → `queued`, `open_pr` → `pr_open`, `conclude` → a declined fix's verdict, which takes the decline's classification, so only `transition::decline_status`'s statuses can be written), each consuming it. Each writes only while the finding is still `fixing`; `open_pr` and `conclude` return `Moved`, and a `Conflict` (the finding left `fixing` meanwhile) records nothing but an event naming where it went. The store's writes behind them take an `Owner` only `crate::recovery` makes, and no `Transition` can name `fixing` as a source or a target: its statuses are `transition::Unclaimed`, which has no `fixing`. A `FixClaim` dropped while still holding the claim (its fix returned early, or its release failed) owes the finding to the store handle's ledger, and `CycleScope::settle` puts it back to `queued` once no `running` job works on it; until then it stays owed. A released claim is gone, so a later claim of the same finding, by this cycle or another, has its own holder and no settle touches it. The ledger names each dropped claim, not its finding, so a later claim of the same finding, dropped while a settle that released the earlier one is still running, stays owed after that settle. A settle that fails (a store error) is the cycle's error: `scheduler_state` reads `error` and the loop backs off 5 minutes. What it failed on stays owed, and every cycle first retries that (`Recovered::settle_unsettled`); while the retry fails, no cycle starts. Repeating a settle is safe: it only acts on rows still `running` or `fixing` (`suspend_orphan` and `orphan_job` write only a job still `running`), and an owed claim stays `fixing` until released, so no other holder can claim that finding meanwhile.
- **A `running` job always has an owner:** a job row is created only `running`, by `CycleScope::create_job`, which returns it as a `RunningJob`. Only that value ends it (`complete` records the outcome, `fail_unstarted` a job whose worker never ran), each consuming it; the store's writes behind them take an `Owner` only `crate::recovery` makes. `complete` takes a `FinishedState` (`done`, `failed`, `killed`, `suspended`), which has no `running`, and returns a `RecordedJob`, which `JobStore::fail_job` requires, so revising an outcome cannot touch a job that is still `running`. A `RunningJob` dropped unended (its runner returned early, or the write that would have ended it failed) owes the job to the ledger, and the next settle suspends or kills it (`abandoned -- its runner returned without recording an outcome`). No worker runs on beside a settled job: a run whose future is dropped, or that unwinds, kills its worker on the way out (`child::Leash`, `child::Child`'s drop), and a dead daemon's workers died with it (every worker the daemon starts runs in a PID namespace that dies with it, `crate::child`). A job still held is in no ledger and no settle takes it, however many scopes are live. Only `recovery::reconcile_and_log` makes the daemon's `Recovered`, the proof a scope is opened with; a store handle cannot be asked for one (`Store::recovered` exists only in `test-support` builds).

### 5.4 The PR phase

```mermaid
flowchart TD
  ship["fix ships a PR"] --> open["pr_open"]
  open --> sync{"sync_prs, the admin lane's PR sync duty"}
  sync -->|"merged"| merged["merged"]
  sync -->|"closed"| closed["closed"]
  sync -->|"new comments, changes requested, conflict, failing checks"| flagged["attention flag set"]
  sync -->|"nothing new, or the same reasons already handled at this head"| open
  flagged --> engage["engage work item"]
  engage -->|"reply, push, or nothing to do"| handled["mark engaged: watermark and handled reasons"]
  handled --> open
  engage -->|"WITHDRAW.md"| withdraw["close the PR"]
  withdraw --> closed
  engage -->|"pause"| engage
  engage -->|"3 identical failures, ceiling, BLOCKED.md"| eheld["engage held"]
  eheld -->|"continue or restart"| engage
  eheld -->|"dismiss"| handled
  merged --> mharvest["harvest work item"]
  mharvest -->|"reviewed"| done["merged and harvested"]
  closed --> charvest["harvest work item"]
  charvest -->|"classified"| cls["superseded, rejected, wontfix or new"]
  mharvest -->|"stuck, ceiling, BLOCKED.md"| hheld["harvest held"]
  charvest -->|"stuck, ceiling, BLOCKED.md"| hheld
  hheld -->|"continue or restart"| mharvest
  hheld -->|"continue or restart"| charvest
  hheld -->|"closed PR: classify by hand"| cls
  hheld -->|"merged PR: mark harvested"| done
```

- **Engage withdraws:** the PR is closed, and the harvest that follows continues the engage worker's transcript (`plan.handoff`), so it doesn't start cold.
- **The PR is merged or closed on the forge while engage is held or paused:** the finding leaves `pr_open`. The engage hold is released as `finding-left-tier`, and harvest takes over.

### 5.5 Statuses and work items together

Pausing, getting stuck and being held never change a finding's status (§9.5, invariant 4). They happen inside the status, in the work item for that status's kind. Two diagrams together describe this: §5.2 draws how the **statuses** move, and §6.2 draws the **work-item machine** (idle, running, paused, held) that runs inside every status hosting work. It is the same machine for every kind.

| Kind | Host status | Outcomes (they leave from **running**) | Terminal releases (they leave from **held**) |
|---|---|---|---|
| recheck | `rechecking` | confirmed → `new`; stale → `superseded`; invalid → `rejected` | `reject` → `rejected`; `wontfix` → `wontfix` |
| fix | `queued`, `fixing` while running | PR shipped → `pr_open` (after the pre-PR review, §5.7); declined → its classification (§5.2) | `reject` → `rejected`; `wontfix` → `wontfix` |
| engage | `pr_open` | withdrawn → `closed`; replied, pushed or nothing to do → stays `pr_open` | `dismiss` → stays `pr_open`, attention handled |
| harvest | `merged` until harvested | reviewed → `merged`, harvested | `mark_harvested` → `merged`, harvested |
| harvest | `closed` until harvested | classified → `superseded`, `rejected`, `wontfix` or `new` | `classify` → the same edges as the worker's classification |

How the two levels connect:
- **Outcomes leave from running.** An outcome is how an attempt ends; the attempt is what decides the next status.
- **Terminal releases leave from held.** The operator decides instead of a worker. `continue` and `restart` stay inside the work item (§6.2).
- **Outside events can leave from any state.** These are the operator unqueueing a fix, and the forge reporting the PR merged or closed. The finding leaves the tier, which releases an active hold as `finding-left-tier` and clears the checkpoint (§6.3).
- **In fix, `running` is the `fixing` status** and every other state is `queued`. Starting an attempt claims the finding, and the attempt ending releases the claim.
- **In engage, `idle` covers both "no attention flag" and "flagged, not yet started".** A fresh start needs the flag (§6.1).

### 5.6 Gaps the walk exposes

Walking every path turned up these. Each needs a decision before or during implementation.

| # | Gap | Today | Proposed |
|---|---|---|---|
| G1 | The engage tier is keyed on a flag that `sync_prs` recomputes on every run of the admin lane's PR sync duty | A paused engage is resumable while the finding is `pr_open`, whatever the flag (`list_resumable_jobs`), so today's resume gate already ignores the flag | Engage is active while `pr_open`; the flag only decides whether to start fresh (§6.1). |
| G2 | Dep-update handover and refresh vs. a fix that has a checkpoint or a hold | `hand_over_queued_dep_updates` supersedes `queued` sources and `refresh_dep_update` rewrites `new`/`queued` ones. Held fixes are safe only because they are `blocked`. A **paused** fix is `queued`, so its finding can be superseded, or its target rewritten under the checkpoint. Reproduced by `a_paused_fix_keeps_its_queued_update_from_being_handed_over` and `…_refreshed`. | Both skip a finding whose fix work item has a checkpoint or an active hold. Add a test for today's paused case first. A cold fix is exposed too: the admin lane's Renovate pass can refresh a `queued` row between the job lane's pick and the fix's claim, so the claim reads the row in its own write (`FixClaim::finding`) and the fix works from that row, never the pick's; once `fixing`, nothing rewrites it. |
| G3 | The engage → harvest handoff crosses kinds | The first harvest job is created with `resumed_from` = the engage job | A work item's checkpoint may point to another kind's job for the first attempt only. The handoff stays a special case in the plan, not a general cross-kind chain. |
| G4 | Operator actions on held work aren't verdicts on inbox statuses | `/api/verdict` only accepts `new`, `blocked`, `note`, `closed` | Release actions go through `POST /api/hold/release` (§12). `/api/verdict` keeps the inbox statuses and `closed`, and no longer accepts `blocked`. |
| G5 | The forge merges or closes the PR while an engage attempt is **picked or running** | `sync_prs` runs on the admin lane, beside the job lane (`crate::daemon`), so it can record the merge between an engage's pick and its job, or while it runs: `Transition` moves the finding out of `pr_open` and the PR's end lands in the same write. An engage picked before that is refused at its insert (`JobInsertError::NoEngageDue`, read under the insert's write lock) and the cycle is skipped, so no worker starts on an ended PR. Nor does one the sync has not caught up with: an engage, fresh or resumed, reads its PR's state from the forge, and if it is merged or closed the cycle ends before any job row, changes nothing (the PR's end is the sync's to record), spends a one-shot override, and sets `CycleSummary::awaits_pr_sync`, on which the job lane holds that engage back from its pick until a sync pass begun after it has read every open PR (`daemon::EngageWaits`, `scheduler::EngageHoldback`), and picks other work meanwhile. If that pass still has not recorded the end (its view or its write failed for this PR, which it logs), the job lane counts an engage failure (`scheduler::PR_END_UNRECORDED`, `count_unrecorded_pr_end`): otherwise the engage would be picked again, view the PR and wait for another pass without end. The third identical one holds the engage (§7). Until the first sync pass since startup has finished, every engage is held back the same way, so a merge made while the daemon was down is recorded before an engage is picked; the job lane itself never waits for the sync, so no other tier waits for a slow forge. One already running reads the finding again when its worker ends: if the PR it answers is no longer the finding's open PR, nothing is pushed, posted or withdrawn, nothing is counted as a failure, and a one-shot override is spent (outcome `not published: PR ended`). A `BLOCKED.md` is still offered to the hold, which refuses a finding out of the tier, and that is the attempt's outcome, not the cycle's error. If it pauses, it gets no checkpoint: `point_checkpoint` joins `work_tiers` on the status at the moment it writes. The harvest the merge calls for waits until the engage's job ends, since a finding has one running job at a time (migration 031). What remains is the seconds between that re-read and the push or reply landing, on the forge side only. | Accept. |
| G6 | A PR closed on the forge and then reopened | `sync_prs` only revisits `pr_open` findings, so a reopened PR stays `closed` in hunter. [INFERENCE] | Out of scope; listed so it isn't forgotten. |
| G7 | What a by-hand harvest of a merged PR means | Nothing can retry or skip a given-up merged harvest | For `merged`, the action is "mark harvested", not "classify". It records that the PR was never reviewed. |
| G8 | Re-entering a tier | A finding that returns to `new` (abandoned, confirmed) and is queued again opens a new PR. `pr_state` streaks reset only when `pr_number` changes. | Leaving a tier resets the work item's streak and checkpoint (§6.3), so a second PR starts clean whatever its number. |
| G9 | A tree that can't be made, before any worker runs | `open_workspace` fails the job and the runner returns without counting. Harvest and engage outrank fix, so either of them starves everything below. #5 counts it for fix and recheck under the fixed key `workspace not created`; harvest waits for its hold (step 6), because a harvest given up today can't be recovered. | A failure for every kind (§7), with the fixed key and git's reason as detail. The hold that follows has no checkpoint: no worker ran. |

### 5.7 The pre-PR review

A finished fix is reviewed before it ships, inside the fix job (`scheduler::review::review_fix`, between the fixer's run and `conclude_fix`). There is no review status, job kind or work item: the finding stays `fixing` under the same `FixClaim`, and one job row covers the whole attempt.

- **Steps.** The job moves through its steps (`review::Step`): `implement` (the fixer: its playbook on a cold start, its transcript continued on a resume, the hold's prompt after an operator's `continue`), `review N` (round N's fresh reviewer, and nothing else), `answer N` (the fixer's answer to the issues the review left open after round N; `answer 0` for those a review hold held, after which a new pass of the review starts at its round 1), `curate` (the curator, the review being through) and `publish` (the push and the PR on the review's verdict; no model runs). Where the job is, and what the steps carry from one attempt to the next, is one record on its work item, `finding_work.step` (JSON, `review::StepRecord`, migration 041): the step its next attempt runs, the follow-ups so far, the verdict the review reached with the tree it covers, and the rewrite record (below). Which issues are open is not in it: the review's record has them (below). Each step that completes writes the next before the next runs (`Rounds::go`), so an attempt the daemon's death cuts off resumes there; the attempt's end writes the record in the transaction that records it (`Store::complete_job`, a hold, an attempt kept to publish), and a trigger clears it wherever the checkpoint is cleared, so a cold attempt starts at `implement` with nothing kept (and writes a fresh record, `review::begin`, so nothing a dropped earlier attempt recorded outlives it). A record that cannot be read is logged, and the fix starts over at `implement` on the fixer's transcript. Whatever stops an attempt (a cap, the wall clock, the daemon's shutdown or death, a host out of reach, a spent grant), the next one runs the step it stopped at: the fixer, a reviewer only, the fixer's answer only, the curator only, or the publish with no model run. The fixer's own run (`run_fix`) happens only at `implement`; every other step runs its own runs, on the fixer's transcript, without first continuing the finished fixer. An attempt that starts at `answer N` reads the issues it owes from the review's record; a record it cannot read, or one with none open (the job reaches `answer N` only on open issues, and only a review round settles one), fails the attempt kept there (`Reviewed::failure`), a hold still to release, so one failed read never drops what the fixer owes. An operator's `continue` of a publish the forge kept refusing (the released hold's attempt was kept only to publish, `ResumePlan::publish_only`) takes the job back to `implement` (`StepRecord::reopen`) whatever step it shipped at: `publish`; the review round whose reviewer's commit could not be undone; or `curate`, whose curator's rewrite could not be undone; in the last two the pinned commit shipped (the tree is put back to it first, below), so a review reads what the fixer leaves, and the forge's answer reaches the fixer, not a curation that knows nothing of it. It keeps its follow-ups and verdict (not one reached at `curate`: it covers the uncurated tree, so the fix is reviewed and curated again rather than shipped uncurated), and its fixer is told what the forge answered and to change only what that names (`publish_only_prompt`). The record says it was reopened until its fixer starts (`StepRecord::reopened`, cleared by `StepRecord::fixer_started` and recorded with the attempt's end), so an attempt that fails before its fixer starts (the backend cannot start it, its prompt cannot be built, an offline run that did no work) leaves the next attempt's fixer told the same, not to finish the work, while the `continue` of a later hold (one over budget, say) is told what that hold was. The released hold carries the forge's answer and is the release's only while the refused attempt is the checkpoint; once a reopened fixer's own attempt is, its transcript already holds that prompt, and it resumes as any implementation does. `implement` ends by one rule: a saved verdict that still covers the tree moves the job on to `publish`, however the fixer's run ended (it changed nothing the review covered); otherwise the review starts at round 1 (with the review off, the job publishes on an empty verdict, as always). A fixer cut off there resumes its transcript as any implementation does.
- **Round numbers.** A step's round is the pass's own count: it starts over at 1 after a review hold's `answer 0`, a reviewer-pinned commit that ships, a tree reviewed again, or a report, and it only bounds a pass at `review.maxRounds`. Everything people are shown (the PR body's notes and summary, a hold's report, the `review` events) numbers rounds across the chain instead, by its kept rounds (`ok` or `partial`): the round being run is the kept rounds so far plus one (`review::shown_round`). So a failed round's own issues carry its number, an issue's round (`ChainIssue::round`) is the number its round was shown under, and the summary's count of rounds is the newest kept round's number. A partial round is kept; a failed one is not (follow-ups alone do not keep it, so neither does a reviewer capped before it wrote anything else, whose round runs again), so the round after it is shown under the same number. The finding's detail lists every round row, failed ones too, without numbers.
- **The review's record.** Every round is recorded in the review model every review shares (migration 040, `store::review`): the fix chain has one `fix` review (`reviews.subject = 'fix'`, owned by the finding and the chain's first job), created by its first recorded round; each round is a `review_rounds` row (the attempt's job, `<pinned_sha>` as base, the commit the reviewer was shown as head, its reviewer's spend, and `ok`, `partial` when it was stopped or failed after writing issues the fix goes on with, or `failed` (one that wrote only follow-ups included: they still ship from the step record), with why); a kept round's issues, follow-ups among them, are its `review_issues`; a later round's judgement of an earlier issue is a `review_verdicts` row; and the fixer's answers are `review_answers` (author kind `fixer`, against the round they answer). Which issues are open is read from there (`Store::fix_review`), never from files. Fix rounds are internal only: nothing of them is posted to the PR. The finding's detail shows them (`/api/finding`'s `fix_review_rounds`), and the PR body gets only a generated summary (`review::review_summary`, the one function a full rendering of the back-and-forth would replace).
- **The rewrite record.** Before a reviewer or a curator runs, the step record keeps the tree it is shown (commit, branch, status and description; `StepRecord::rewrite`), cleared once its changes are undone or accepted. Left set (the daemon died while it ran, or its changes could not be undone, however the attempt then ended: held, kept while a host was unreachable, or shipping the reviewed commit, pinned, with a publish that may fail and keep the attempt), every later attempt puts the tree back to it first thing in `run_fix`, before anything reads the tree (`review::put_back`), the same way and to the same standard a reviewer's changes are undone (below), then clears it, so no worker (the resumed fixer, the retry's reviewer or curator) builds on an agent's commit or leftovers, none of them ships, and the put-back happens once, never over the fixer's own later commits. The step then runs as recorded: a curator's tree put back is curated again. A `BLOCKED.md` in the tree then, with the record at the review's own hold (`answer 0` with the round it stopped at, and no fixer run on its issues since its release, `StepRecord::holding`), is that hold's report, not yet recorded (the daemon died between the loop writing it and `conclude_fix`): undoing removes reports, so it is put back whatever the undo did, and holds the fix when the attempt ends. The release is recorded before the fixer runs on the hold's issues (`Rounds::release`); a release that cannot be recorded runs no fixer (a report its run left would be read as the hold's): the attempt fails kept at `answer 0` (`Reviewed::failure`), the hold still to release, and its retry releases it again. Anywhere else a report is the agent's that changed the tree, and goes with its changes. While the put-back fails (a lock, a file that cannot be removed), or the record cannot be written to say it was done (a later attempt would put the fixer's new commits back), no worker runs: the job fails unstarted, counted under `reviewed tree not restored` with what is still in the way as the detail, and the kept checkpoint and step stay, so three in a row hold the fix `stuck` for the operator to clean the tree up; after a review hold, that hold's `continue` still resumes the fixer on the review's issues (`answer 0`).
- **When.** The fixer's run ended `Done`, wrote no report (`NOT-A-BUG.md`/`DECLINED.md`/`BLOCKED.md`), committed on top of `<pinned_sha>`, and left a `PR-DESCRIPTION.md`. Every fix flavor qualifies. `review.maxRounds` (default 7) bounds the number of reviews; `0` turns the review off and ships as before. Switched to `0` while a fix is under review, no reviewer runs again: a job at a review round ships the fix as it stands; one at an answer (`answer N` after a fixer cut off mid-answer, or `answer 0` on a continued hold) has the fixer answer first, as with the review on (the round's issues re-sent, a released hold's prompt included), and then ships instead of reviewing the answer. Either way the PR body carries the review's summary and its follow-ups (`review::finish`), the answered issues listed unresolved with the fixer's answer, unjudged; no curation runs, as for a fix implemented with the review off. An answer that fails or is cut short follows the same rules as with the review on (below): a blocking issue holds the fix, half an answer never ships, and its resume answers again.
- **The ship gate.** While the review is on, `conclude_fix` ships only when the loop ended in this attempt, or a saved verdict covers the tree exactly as it is (below), however this attempt's fixer run ended. A fixer that finished without a review running (nothing to ship, or its commits could not be listed) fails the attempt (`review::unshippable`) instead of pushing. Otherwise a fixer that did not finish (suspended, failed or killed) ships nothing, even with commits and a description in the tree: a first run that stopped after describing its fix, or a resume of half an answer that stops again. A suspended one is resumed, finishes, and is reviewed then.
- **A round.** A fresh reviewer session (`review.md`, no `--resume`) reads the whole `<pinned_sha>..HEAD`, the finding and the PR description, in the fixer's tree but with a session directory of its own, `<root>/review-<job>-<round>/` (`Workspace::review_session`), so neither transcript is metered as the other's. Its `<round>` is the chain's round as people are shown it (`review::shown_round`), not the pass's, so a second pass in the same job (a tree reviewed again) gets directories and files of its own. One per job and round, never reused or removed while the chain lives. Its issues go to `<root>/review-<job>-<round>.json`, outside the tree; that file and its verdicts file are removed before the reviewer runs, so one that writes nothing is never read as having written what an earlier run left. Each entry stands on its own: an object with a string `summary` is an issue, one whose `blocking` is not a boolean is taken as blocking, and any other entry is dropped without discarding the rest; a round whose only in-scope entries were dropped has no verdict (it failed). It uses the fix model.
- **A clean tree.** The change is its commits, and only they ship, so before every round (round 1, each later one, and the first after a continued hold) the tree is cleaned for the reviewer (`review::clean_tree`, under the clone's permit): `reset --hard` discards the fixer's uncommitted changes to tracked files and `clean -ffd` deletes the untracked files that are not ignored. Neither enters a submodule, and `status` lists a submodule at another commit, or with changes or untracked files of its own, as a change of the tree, so every checked-out submodule is cleaned the same way (`review::cleaning`): `submodule foreach --recursive 'git checkout --force "$sha1" && git clean -ffdq'` puts it back to the commit the tree records, discarding its changes, and deletes its untracked files. `foreach` visits only the submodules this tree checked out, so one it never checked out stays so even when the clone's shared config marks it active (a sibling tree initialized it), where `submodule update` would clone it, and one checked out at the recorded commit stays, as a fetched dependency would. Ignored files (build caches, `target/`, `node_modules`) stay, and `PR-DESCRIPTION.md`, the PR body, is written back, untracked or committed and then updated: its own status line (`??`, or ` M` for a committed one changed since, `review::is_description_status`) is expected everywhere the tree is judged clean (the clean, `review::uncommitted_only`, `review::unrestored`), and its bytes are kept. No report can be there: a fixer that wrote one is not reviewed. The round's `review` event lists what went (the `status` paths, ten at most). What the clean cannot remove (a file in a read-only directory) stays: the round's event names it, the reviewer is shown the tree with it, and it is part of the tree the reviewer is held to, so a leftover never costs the fix its review. If the status cannot be read, the round fails without a reviewer.
- **Read-only.** `HEAD`, the ref it points at (`symbolic-ref --quiet HEAD`, which reads `HEAD` itself, so a tag named `HEAD` cannot stand in for it; exit code 1 with no output is a detached `HEAD`, which counts; a jailed command the jail itself failed, bwrap, setpriv or env saying so, has exit code 127 whatever theirs was, `clones::jail_rc`), `git status --porcelain` and a SHA-256 of `PR-DESCRIPTION.md` (`status` shows its line, untracked or tracked and changed, the same whatever it says) are compared before and after the reviewer. A reviewer that changed any of them has its changes undone (`review::undo`): report files are removed, the branch `HEAD` was on when the reviewer started (the fix branch, or one of the fixer's own: what ships is the commit) is checked out again at the reviewed commit (`checkout --force -B`, or `--detach` as the fixer left it), the untracked files that are not ignored are deleted and every checked-out submodule is cleaned as above, all under the clone's permit and each run even when another fails; the fixer's description is written back last, as the checkout removes it when the reviewer committed or staged it. Ignored files stay. The tree is back (`review::unrestored`) when it is the clean tree the reviewer was shown: the reviewed commit and branch, nothing in `status` but the description, and that description the fixer's. An undo that fails names what git could not do (the first line it said: a lock, a file it could not remove) and what is still in the way (`HEAD is at`, `HEAD's branch is`, `left in the tree:` with the `status` lines). If the commit or the status cannot be read before the reviewer runs (git failed), the round fails without a reviewer and nothing in the tree is touched; a detached `HEAD` is a state like any other, reviewed, and put back detached. The verdict is about the commits: a reviewer that left them alone (`review::uncommitted_only`: the same commit, branch and description), whatever it left uncommitted (edits to tracked files, untracked files, a submodule's changes or commit; a test run's `.coverage`, a `Cargo.lock` or generated source its build rewrote, a build's output in a submodule), changed nothing it reviewed: once the undo reverts it, the round's event names what went (ten paths at most) and its verdict stands, a clean one included. Otherwise issues it had written still stand, as a killed reviewer's do, and the round's event and any unresolved-issues note say its changes were undone; a verdict of no issue does not, and the round failed. A tree that cannot be put back fails the round and ships the commit the reviewer was shown, with its written issues as unresolved, unless they hold the fix (below). `ship_pr` always pushes `<commit>:refs/heads/<branch>`, never the symbolic `HEAD`.
- **Verdicts.**
  - Every issue but a follow-up (below) counts, blocking or not: `blocking` is the reviewer's severity, which orders the issues (blocking first) and marks them for the human; it does not decide whether an issue is answered, only whether one left open at the end holds the fix (below). An earlier issue still open keeps the `blocking` it was raised with. The reviewer reports only issues it verified against the code, never style or nits. From the second round on (and on the first after a continued hold) it is shown every issue earlier rounds raised, each with its id, its `status` and the fixer's newest answer, and judges each one still open by id into a verdicts file beside its issues file, as a PR review's reviewer does (`review::parse_verdicts`, shared): `addressed`, `rebuttal-accepted` (only for an issue the fixer rebutted; claimed for any other it is no verdict) or `open`, with one sentence of evidence. It raises a new issue only for a defect not already among them. An issue it judges `addressed` or `rebuttal-accepted` is settled for good: later reviewers are shown it marked settled, with that verdict's note, not to judge it (a verdict on it is no verdict) nor raise it again unless new code evidence refutes its answer, and then as a new issue that cites it; one it judges `open`, or leaves unjudged (silence, or a verdicts file it did not write, is no verdict), stays open. A reviewer whose changes had to be undone (a commit or an edit of its own, however the round then ends) judged a tree that does not ship: its verdicts file is not read, so it settles nothing, while the issues it raised still stand. That is what lets several rounds converge, and `review.maxRounds` bounds a reviewer that never judges: what it leaves open holds the fix after the last round. Which issues are open is read from the fix's review in the store (`Store::fix_review`), never from the loop's files; a round that cannot be recorded fails (below).
  - **Follow-ups.** An issue of kind `follow-up` is a real defect outside the change's scope: one in the area the change did not introduce and does not make worse or more reachable, or a generalization beyond the finding (other feeds, other input families, a broader redesign). `incomplete` is only the same defect the finding describes, still reachable another way, or its bug class reintroduced by the change; a defect in code an earlier answer added is `introduced`. Follow-ups never go to the fixer and never keep the loop going. They are collected across rounds (one per summary, the latest wording winning; kept across attempts in the step record) and ship in a "## Follow-ups from review" section of the PR body, apart from any unresolved issues, and each round's event counts them. They are not filed as findings. This bounds the scope: an offline seven-round replay on two complex PRs, before follow-ups existed, never converged because every round raised new edge cases beyond the finding (one PR grew from 2 to 16 commits, 1.46M tokens).
  - No issue left open (no new one, only follow-ups, and every earlier one settled): ship. The PR body gets a short summary rendered from the review's record (`review::review_summary`): how many rounds read the change, how many issues they raised, how many were addressed, rebutted or are unresolved, and every one of them by name under its outcome, an unresolved one whose newest answer no later round judged (the review switched off after it, or every round since was silent on it: rounds are compared, not answers and verdicts counted, `ChainIssue::unjudged_answer`) with that answer; nothing when no round raised an issue to answer. The fixer's own description stays the description of the change.
  - Issues open before the last round, with budget left: the fixer's own session is resumed (`review_followup.md`) with every open issue, the round's new ones and earlier ones still open, each with its id (and, for one judged open, why), and must answer every one. It fixes each real one with commits, under the playbook's evidence rules, or rebuts it with code evidence, and answers each by id in `<root>/review-answers.json` (`addressed` or `rebutted`, how or why, and the commit), written as it goes. Once its run ends, however it ends, the answers are recorded against the round they answer (`review_answers`, `review::record_answers`) and the file removed once they are; one left by a run cut short, by the fixer resumed on a review hold, or by a record that failed, is recorded at the start of the next attempt's review (a record replaces the fixer's answers to that round, so none is doubled), and the next round recorded drops it, as that round was reviewed without them. So answers the store cannot take once an answer finished end the attempt before the next round instead of reviewing without them: it fails (`Reviewed::failure`, counted in the streak), kept as the checkpoint at `review N+1` as below, and its retry records them first, then reviews that round with them; answers that still cannot be recorded at the start of an attempt's review fail it the same way. Entries are read one by one (an unknown id or answer word is dropped); a file that is missing or no list records nothing, and the issues stay unanswered: the next reviewer still judges them. It may still decline or write `BLOCKED.md`, which then concludes the attempt as any report does. Then the next round reviews the whole range again. A reviewer killed or exiting non-zero after writing issues counts the same: the playbook has it rewrite its file after every verified issue. With no budget left to answer them, the job is suspended instead (**A spent grant**, below), and its resume sends the issues open then.
    Only answers to the issues the fixer was sent are recorded (`review::sent_answers`): an answer naming an issue a round already settled, or a follow-up, is dropped and logged, as a verdict on an issue the reviewer was not shown is, so it never reads as an unreviewed answer contradicting the verdict that settled it.
  - Any issue open after the last round: the fix is **held** for the operator instead of shipping. The loop writes the hold's report as the fixer's `BLOCKED.md` would be, so `conclude_fix` takes the same path (`hold_prerequisite`, reason `prerequisite`, this attempt with its tree and the fixer's transcript as the checkpoint). The report names the round it stopped after and why (the last of the pass's `review.maxRounds` rounds, or no answer coming) and lists the open issues, blocking first, each with the round that raised it and its detail, plus any follow-ups; the round's event says the fix was held. The hold moves the job to `answer 0` (`Rounds::hold`), keeping the follow-ups: on the operator's `continue`, the resumed fixer is told why it was held and sent the review's issues still open, as the store has them then, with their ids, through `review_followup.md` (in place of the generic after-hold prompt), and answers them into the answers file as above; the review then goes on with a new pass, its first reviewer judging them. Any `continue` while the job is at that step sends them, whichever hold it released, so a hold made in between on attempts no fixer ran in (a `stuck` one on a tree not put back, or on runner errors) still leads to them. Issues left open by the last round hold the fix the same way, blocking or not: a review still finding something after `review.maxRounds` rounds is not converging, and its change does not ship on the hope that the rest is harmless (in production no fix has reached round 7; the one that reached the old cap of 3 shipped a blocking issue). Only a job with no fixer transcript to resume, which cannot be suspended, still decides on a spent grant as before: a blocking issue holds the fix, and non-blocking ones ship with an "Unresolved review issues" section listing them, each with the round that raised it, appended to the PR body, and why the fixer did not answer them.
  - A failed round (the reviewer could not run, ended early with no issue written, changed the tree without writing one, or left no valid review file): ship, with why in the PR body. The reviewer never holds a fix hostage. Two exceptions: a failed round while a host the work needs is unreachable (the reviewer kept from starting or cut off mid-review) is the network's failure, handled as a failed answer's is below (`FixOutcome::Offline`, the round reviewed again on the retry); and a failed round settles none of the issues earlier rounds left open, so they and any the reviewer had written before its round failed (a tree it changed that could not be undone) decide as after an answered round: a blocking one holds the fix in any round, any one in the last round, and the rest ship named as unresolved, each with the round that raised it (not the failed round). A round that cannot read the open set at all ships nothing: the attempt fails (`FixOutcome::Failed`, counted in the streak), as it can neither tell whether shipping would pass a blocking issue by nor hold on one. Its end keeps the attempt as the checkpoint at its round, in the same transaction (`JobOutcome::kept`, as for a publish), so the retry reviews that round again in the same tree and review, running no fixer; its `failed` row is no attempt kept to publish. The streak's third such failure holds the fix there, and the operator's `continue` resumes the round. A round that cannot be recorded fails the attempt the same way, kept at its round, whatever its reviewer found: the loop reads what is open from the record, so issues it could not write would reach no fixer and no hold; its retry runs the round again. A round whose reviewer's changes could not be undone leaves the tree it was shown in the rewrite record (above), however the round ends.
  - A fixer whose answer could not start or failed without doing work (`review::no_answer`): a report it left concludes the attempt as a finished answer's does. Otherwise answers it wrote that the store cannot take fail the attempt kept at its `answer N` step (`Reviewed::failure`) before anything is held or shipped, as neither may go on without them; its retry records them first. While a host the work needs is unreachable, it is the network's failure and is handled as the fix's other offline failures are (`FixOutcome::Offline`): nothing is published or counted, the attempt is kept as the checkpoint, and the retry reviews that round again. Otherwise the reviewer's verified issues stand unanswered: a blocking one holds the fix for the operator, exactly as one left by the last round does, and only non-blocking ones ship unresolved, and only on the commit the newest round reviewed (`review::reviewed_head`): when `HEAD` has moved on from it (a half answer's commits, left for the resume, or the failed run's own), no round reviewed the tree, so nothing ships, and the attempt fails kept at its `answer N` step (`Reviewed::failure`): its retry is asked for the answer again, and repeated failures hold the fix at that step through the failure streak. A blocking issue never ships. Issues a hold held (`answer 0`, after the operator's `continue`) are held again whether blocking or not, as the hold that released them was made on them all, so nothing ships; the events and the report name the round the hold stopped at (`StepRecord::held_round`), never round 0.
    Whatever ships, the review's end (`review::finish`) cleans the tree as before a round before it records the verdict: what a failed answer left uncommitted never ships, and is no part of the tree the verdict covers, so a curation rejected after it (its undo cleans the tree) still finds the verdict covering the tree, and the job publishes instead of reviewing the tree again in a second pass.
- **Curation.** When the loop ends in a ship (no commit pinned by a reviewer) and `<pinned_sha>..HEAD` has more than one commit, the job moves to `curate`, and the fixer's own session is resumed once more with `curate.md` (`review.curate`, default on): rewrite the step-by-step history, every review answer included, into a few logical commits (each one building and passing the tests on its own, a proof test in the same commit as its fix, answers folded into the commit they correct, messages in the repo's convention) without changing the final tree. The rewrite is accepted only when the run finished `Done`, `HEAD` moved, `git diff --quiet <reviewed> HEAD` holds, the branch, uncommitted state and description are unchanged, and the new range is not empty and still descends from `<pinned_sha>`. Otherwise the tree is put back to the reviewed commit the way a reviewer's changes are undone, and the original commits ship. A rejected curation never holds or fails the fix and is not counted; curation is skipped when off, for a single commit, or with no transcript to resume. Otherwise it is a step of the fix like the review rounds, not an optional extra: a curation cut short stays the job's step and is had again, never dropped to ship uncurated, and a chain stuck at it is held with its work like any other (**Attempts and progress**, below). With nothing left of the grant, a curator killed at its cap (its rewrite undone), or the daemon stopping, the job is suspended at `curate` (**A spent grant**, below). It runs under the per-run `fix.maxWallS`, and a `review` event gives the commit counts before and after, or why it was rejected. The verdict is recorded before it (for the reviewed tree) and again after an accepted curation (for the curated one), so a publish retried ships without another review. While it runs, the rewrite record holds the reviewed tree and description: if the daemon dies mid-curation, the next attempt puts the branch back to the reviewed commit (`undo`, which first aborts any rebase, cherry-pick, merge or `am` in progress) and curates again on the recorded verdict, without another review, before it ships. A rejected rewrite that cannot be undone ships the reviewed commit, pinned, and stays in the rewrite record at `curate`: every later attempt (its publish retried) puts the tree back before any worker runs, or fails as `reviewed tree not restored`, and curates again. A fix at `curate` runs no fixer, even after an operator's `continue` of a hold on it: the fixer's session ended inside `curate.md`, and resuming it would invite a rewrite with none of the curation's checks; the curation runs again instead, with them. The one exception is the `continue` of a held refusal of its pinned commit's publish (**Steps**, above): the forge's answer is for the fixer, so the job goes back to `implement`, the tree put back first, and what the fixer leaves is reviewed and curated again, with the curation's checks.
- **Title.** The PR is titled by the first line of the fixer's `PR-DESCRIPTION.md` (`Title: ...`), which the fixer keeps current through its answers, like the rest of the description; without exactly that line, by the shipped commit's subject.
- **Budget.** The job's one grant bounds every run: each later run's cap is the grant less what the job has spent. The job row records the sum of all runs (tokens, calls, usage); its transcript stays the fixer's, and its state is the fixer's last run's, except that a finished fixer whose attempt shipped nothing (a `Failed` outcome, or a publish the forge refused) is recorded `failed`, with the failure as its notes, as an engage whose publishing failed is.
- **Wall clock and shutdown.** The loop as a whole has no wall-clock limit: `review.maxRounds` and the token grant bound it. Each reviewer and each answer gets a whole `fix.maxWallS` of its own as its per-run limit, so a fix cycle with seven rounds can last up to 14 runs' worth of it. The daemon's shutdown latch (`CycleScope::stopping`) is checked before every run: a stopping daemon starts none, and the job ends `suspended` (`killed_reason = shutdown`) on the fixer's transcript, so the unit's stop timeout still only has to cover one run. Such a stop costs the work no attempt: `resume_chain_stats` does not count `shutdown` rows as attempts, as a stop during a single run never cost one; their spend counts toward the chain's spend and the give-up ceiling like any other. A round stopped before its answer has its issues answered on resume.
- **Pauses and later attempts.** A fixer suspended while implementing or answering suspends the job on its own transcript, as any fix (§8), at its step. A later attempt continues from the step record: the follow-ups stay, and at `publish` it ships on the recorded verdict without another review only while `HEAD`, the uncommitted state and the description are exactly as the verdict covers (`review::publishes_as_reviewed`; such a retry runs no model, §7). An attempt whose finished run ships is recorded, before it pushes, as its work item's checkpoint at its step (`Reviewed::publishing`, `JobOutcome::kept`): shipping clears both in the transaction that moves the finding to `pr_open` (`Store::open_pr_from_fixing`), before it leaves the fix tier, so a ship logs no dropped checkpoint, nor does a decline, whose verdict clears it the same way (`Store::conclude_fixing`) (a finding that leaves the tier with one still does); a daemon that dies while it pushes or opens the PR leaves that `done` checkpoint, and the restarted daemon resumes it: at `publish`, the publish, as a free retry kept only to publish (§7), which pushes the same commit again and finds the PR if it was opened (`ship_pr`'s recovery); with a commit pinned because a reviewer's or a curator's changes could not be undone (the record at `review 1` or `curate`), the tree put back and that step again, which is no free retry, rather than the fix redone cold. A publish that fails before reaching the forge (nothing to ship) drops it, as any other failure. A tree changed since (the fixer of the released `continue` of a refused publish committed more) is reviewed again from round 1, and so is a reviewer-pinned commit, which records no verdict; with the review since switched off, no reviewer runs, and it ships as it stands with what the review came to (`review::finish`). Any attempt that concludes on a report (`BLOCKED.md` or a decline, however it came about: the fixer's first run, an answer, an answer cut off at its cap) other than the review's own hold starts the fix over at `implement`, keeping the follow-ups (`Reviewed::concluded_on_report`), so the operator's `continue` of its hold is reviewed in a new pass from its round 1. What the review owed before the report carries over: the chain's open issues stay open, that round is shown them to judge, and one it leaves open (a silent reviewer included) goes back to the fixer, or, when the round fails, decides as any issue a failed round leaves open; its rounds are numbered on from the chain's rounds before the report (`review::shown_round`). A report the daemon died before recording ends the next attempt the same way, before anything runs: the review's own hold (`answer 0` with the round it stopped at) holds the fix, a fixer's from an answer starts the fix over as above (an answer to a held review's issues included: before that fixer runs, the record says the hold was released, `StepRecord::released`, so its report is not taken for the hold's), and one a reviewer or a curator left went with the rest of its changes, put back first (`review::put_back`), and its step runs again.
- **A spent grant.** Every step runs under the job's one grant, and a grant spent in any of them suspends the job at that step: a review cut short never ships as one, and a fix never ships uncurated for want of budget. A fixer or an answer killed at its cap is suspended as any worker is. Before a round could start, a reviewer killed at its cap before it wrote an issue, a round's issues with nothing left to answer them in, or the curation (before it or with its curator killed at its cap) suspend the job between its runs instead (`Rounds::spent`, `Rounds::curation_owed`; `killed_reason = cap`, a pause as any cap kill is). Its resume, under a fresh grant, runs the recorded step: the answer to the open issues (`answer N`, sent first), the cut-off round again (`review N`; a capped reviewer's written issues are answered, as any killed reviewer's are), or the curation of a review that is through, before it ships without another review. That curation runs only while the verdict covers the tree exactly as it is, as at `publish`; a tree changed since (a commit made in it by hand) is reviewed again in a new pass from round 1. A shutdown stop (above) is recorded the same way, so the issues of a round it stopped before the answer are not lost either.
- **Refused credentials.** A run the auth gateway refused its token (`auth-unavailable`, nothing spawned), or one that did no work while workers get no credentials (the gateway went down under it), is an outage, as an unreachable host is: a reviewer or an answer keeps the attempt at its step, and its retry runs that round or that answer again; a curator suspends the job at its curation (`Rounds::curation_refused`, `killed_reason = auth-unavailable`, a pause). A resume that runs no fixer (its step past `implement`) whose every run such an outage, or an unreachable host, stopped before any did work ran nothing: its step record is put back as it found it, it is closed as never started, and the attempt it continued stays the checkpoint, so an outage grows no chain and the next resume still runs the step it owes. Nothing ships unreviewed or uncurated, and the cycle is held with the outage's reason.
- **Attempts and progress.** `jobs.ended_step` records the step each attempt ended at (written with its end; an orphan suspended or killed by recovery takes the step its work item last recorded). A resume attempt counts toward the ceiling's attempts (§8) only when it ended at the step its predecessor ended at: one that moved the fix on (a review suspended for its grant after the fixer finished, an answer that reached the next round) made progress, and its resume only carries on. Shutdown stops never count. Every attempt's spend counts like any other, and every one but a shutdown stop counts as a run for the cost arm, so that arm bounds a chain whatever its progress. A chain stuck past its implementation (a review, an answer or a curation that keeps stopping at the same step) reaches the attempts limit and is held `gave_up` with its work (`resume chain stuck: <n> attempts without progress, the limit, at <step>`, the chain kept as its checkpoint), as one over its budget is, rather than given up and fixed again.
- **Crash recovery.** A job cut off by a restart is metered across the chain's `session/` and every review directory, less what the chain's other finished attempts recorded, ancestors and siblings alike (`recovery::orphan_work`, `Store::chain_spend_besides`), since a fix job's recorded spend includes its reviewers'. Spend and work alike: a reviewer's answers are the chain's work as a fix job records them (`review::add_spend`). It is suspended for a resume only when it did work of its own (`tokens_worked`: an answer); one that only paid for omp's effort judgment is killed, its spend and work recorded either way, so the window counts the spend and the give-up ceiling counts no try.
- **Visibility.** Each round logs a `review` event (round, issue, blocking and follow-up counts, outcome), and the status page shows the `reviewing` job phase while a reviewer runs.

---

## 6. The work item

### 6.1 Tiers

A work item is **active** while its finding's status belongs to the kind. Within that, the work item is **eligible to start fresh** only under the kind's start condition. Resuming a checkpoint needs only the work item to be active; this matches the gate `list_resumable_jobs` uses today.

| Kind | Active while | Starts fresh when |
|---|---|---|
| recheck | `findings.status = rechecking` | always |
| fix | `findings.status IN (queued, fixing)` | `queued` |
| engage | `findings.status = pr_open` | `pr_state.needs_attention IS NOT NULL` |
| harvest | `findings.status IN (merged, closed)` and `pr_state.harvested_at IS NULL` | always |

The attention flag is deliberately **not** part of engage's active condition. It is derived, never written by hand: every write of what sync observed on the PR, or of what an engage answered, settles it from the row in the same transaction (`crate::attention`). It follows the PR, so it can flap (a flaky check going red and green). If the flag decided whether engage was active, the PR losing its flag for a cycle would count as the finding leaving the tier: it would release an engage hold and drop a paused engage's checkpoint (§5.6, gap G1).

The tier order is unchanged: budget override, then engage, harvest, recheck, fix, then repo-level resumes and rotation. A **held work item is skipped by its tier**, using one shared query.

### 6.2 State machine

Every kind follows the same machine:

```mermaid
stateDiagram-v2
  direction TB
  [*] --> Idle: finding enters the tier
  Idle --> Running: start fresh
  Paused --> Running: resume from checkpoint
  Running --> Paused: attempt ended paused, sets checkpoint
  Running --> Idle: failure, streak below limit, clears checkpoint
  Running --> Held: failure reaches the streak limit
  Running --> Held: worker reports BLOCKED.md
  Paused --> Idle: ceiling reached, counts as failure
  Paused --> Held: ceiling reached on the last failure of the streak
  Held --> Paused: release continue
  Held --> Idle: release restart
  Running --> [*]: work concluded
  Held --> [*]: release with a terminal action
```

Not drawn: a work item in any state ends when the finding leaves the tier (a verdict, a merge, …). An active hold is then released as `finding-left-tier`, and the checkpoint is cleared.

The states aren't stored as an enum. They are derived from the work item's fields:

| State | Derived as |
|---|---|
| Running | a `running` job exists for the (finding, kind) |
| Held | an active `work_holds` row exists |
| Paused | not held, `checkpoint_job_id IS NOT NULL` |
| Idle | none of the above, finding in the tier |

A finding has at most one `running` job, whatever the kind, and repo-level work at most one per (repo, kind). The schema enforces both (migration 031, §10), so a second attempt beside a live one is refused at insert (`JobInsertError::Occupied`, naming the holder) instead of being scheduled. Selection never offers such a place: every finding tier, the resume tier and the repo rotation skip a place a `running` job holds (`Store::running_places`), as they skip held work, so a job still `running` stops only its own place.

A successor names only the attempt it continues (`JobStart::Resume` / `JobStart::Handoff`), and `insert_job` reads its place from that row in the insert's transaction: a resume runs on its checkpoint's own work item, and only while that job is still the work item's checkpoint; a handoff is its engage's finding's harvest, and only while that engage has no successor (G3). Anything else is refused as `JobInsertError::NotContinuable`, which skips the cycle: selection names a checkpoint by the same pointer, so only a write between the pick and the insert (an operator restarting the work, another attempt continuing it) parts them, and the next selection reads where the work is now. A harvest, however it starts — fresh, resumed or handed over — goes in only while its finding's PR still awaits one by the harvest queue's own rule (merged, or closed while the finding is `closed`, and not harvested yet), read under the insert's write lock; otherwise it is refused as `JobInsertError::NoHarvestDue`, a skip. So a cold harvest that finished between an engage's withdrawal and its handoff leaves the handoff nothing to harvest again. With migration 031's indexes, an attempt therefore has at most one live successor, and never one on another finding or repo.

### 6.3 Transitions

| Trigger | Streak | Checkpoint | Hold | Event |
|---|---|---|---|---|
| Attempt ends with the work's outcome (§7) | reset | cleared | – | kind's own |
| Attempt ends paused (`job_state` = `suspended`) | unchanged | set to this job | – | `resume` |
| Failure of an attempt, streak below `MAX_CONSECUTIVE_SAME_FAILURE` | +1, or 1 if the failure differs | cleared (the attempt ended without pausing) | – | kind's own |
| Failure without a new attempt (fetch, PR view, runner error), streak below the limit | +1, or 1 if the failure differs | kept: no work replaced it | – | kind's own |
| Failure reaching the limit | reset | the failing attempt if it has a transcript, else the checkpoint the work item already had | `stuck` | `hold` |
| Ceiling reached | counts as the failure `resume chain gave up` | cleared, unless this creates a hold | `gave_up` if the limit is reached | `hold` or kind's own |
| Ceiling's cost arm reached by a fix (not one kept only to publish) | reset | kept: the chain | `gave_up`, with `resume chain over budget` and the spend as detail | `hold` |
| Ceiling's attempts arm reached by a fix past its implementation (§5.7) | reset | kept: the chain | `gave_up`, with `resume chain stuck`, the attempts and the step as detail | `hold` |
| Worker wrote `BLOCKED.md` | reset | set to this job | `prerequisite`, with the report as detail | `hold` |
| Release `continue` | – | kept | released | `release` |
| Release `restart` | – | cleared | released | `release` |
| Release with a terminal action (§9.3) | – | cleared; a harvest's `FOLLOW-UPS.json` in it is filed first | released | `release`, `verdict` |
| Finding leaves the tier | reset | cleared | released by `finding-left-tier` | `release` |
| Daemon restart (`recovery::reconcile_and_log`), or a cycle's runner that returned without recording its job (`CycleScope::settle`): a `running` attempt that did work | unchanged | set to that job | unchanged | `resume` |

A fix's step record (`finding_work.step`, §5.7) goes with its checkpoint: written in the transaction that ends the attempt, and cleared by a trigger wherever the pointer is cleared, so an attempt that starts cold starts at `implement`. A hold made by the streak points the checkpoint at the failing attempt again, so it puts that attempt's step record back with it, in the hold's transaction (`record_fix_failure`): the one it ended with, or, for a chain the ceiling gave up, the one the dropped checkpoint had. So a chain kept to publish that the streak holds is continued at its publish, not fixed again from `implement`; the same goes for a publish that failed before reaching the forge, whose checkpoint is dropped first.

---

## 7. Failures and streaks

What counts as the outcome and as a failure, per kind. Pauses never count as failures.

| Kind | Outcome (work concluded) | Failure |
|---|---|---|
| recheck | a verdict: confirmed, stale or invalid | failed fetch (before a job exists; as `fetch failed`), tree not made, no or invalid verdict file, worker not `Done` without a pause, runner error |
| fix | a PR shipped, or a decline (`NOT-A-BUG.md`/`DECLINED.md`) | tree not made, a tree a reviewer or a curator left not put back to the reviewed commit (`reviewed tree not restored`, §5.7), nothing to ship, push or PR failure, worker not `Done` without a pause, runner error |
| engage | the reply posted and/or the push done, or a no-op engage, or `WITHDRAW.md` carried out | tree not made, worker not `Done` without a pause, push failure, reply failure, PR close failure on withdraw, any pre-worker error (`engage_target`, PR view), runner error |
| harvest | a classification recorded, or the merged PR reviewed | tree not made, PR view or diff failure (before a job exists), unusable `CLOSE-REASON.json` or verdict, worker not `Done` without a pause, runner error |

The pre-PR review adds one failure of its own (§5.7): a tree a reviewer or a curator left that cannot be put back to the reviewed commit. A review that fails ships the fix, and a fixer that pauses while answering one, or a grant spent before the review or curation is through, is a pause at that step.

"Tree not made" means `open_workspace` failed. It is counted under the fixed key `workspace not created`, with git's reason as the detail. The reason can't be the key, because it quotes the job's own tree path, which differs on every attempt and would reset the streak each time (G9).

Rules:
- **Identical failures count.** As today, the failure key decides "identical". A different key resets the streak to 1. Known limit: only identical failures are bounded; failures that vary are retried every cycle.
- **One limit for every kind:** `MAX_CONSECUTIVE_SAME_FAILURE = 3`.
- **A failure that can't be written ends nothing.** It is logged, and the work item stays as it was, as `record_*_failure` already does since #56.
- **A failure counts only while its work item is active.** `Store::record_work_failure` counts nothing for a finding outside the kind's tier, or a harvest whose PR is harvested already: that work is over, and counting it would open the streak of the finding's next work item of that kind (G8). PR sync runs beside the job lane, so this is ordinary: an engage's PR can end while its worker runs.
- **A ceiling give-up is a failure** with the key `resume chain gave up` and the reason as detail, as #56 introduced. A fix whose chain trips the ceiling's cost arm, or its attempts arm while past its implementation (§5.7), is the exception, unless it is kept only to publish: it is held at once, the chain kept as its checkpoint, since starting it over would pay again for the branch the chain built, or throw away a finished fix.
- **The streak lives on the work item.** It replaces `findings.fix_attempts`, `findings.recheck_attempts`, `pr_state.harvest_attempts` and their `last_*_failure` columns, and engage gets one.
- **A publish the forge refused keeps the work (fix, engage).** A finished worker whose push, PR create, reply or withdrawal close the forge refused while it answered (a 5xx, an auth backend denying a valid key during an incident) is counted as `publish refused` (below), its job is failed with the failure (`push failed: …`, `PR create failed: …`, `PR comment failed: …`, `PR close failed: …`) as its notes and its end, and the attempt is kept as the checkpoint, so the retry continues it and only has to publish (a withdrawal's WITHDRAW.md is still in the tree, so it withdraws again; its reason, once posted, is recorded in the workspace, `withdraw-posted`, so the retry only closes). The retry runs no worker: it publishes the kept tree as it is (`ResumePlan::publishes_as_kept`), since resuming the session would re-send its whole transcript only to be told to change nothing, and a worker that changed something would void what it was kept to publish. A job that makes no model call does not count as warming its kind's cache. Such a retry costs no model tokens, so it is free (`ResumePlan::free`): the budget gate reserves nothing for it and lets it through, and the network gate asks only about the forge, not the model provider, so a finished fix or reply does not wait for a window's reset or a provider outage. It keeps its rank; when the cycle's pick is denied by the budget or a host it needs, the free retries are tried in their rank order instead of the cycle ending (`pick_free`), and the first whose own forge answers runs; the status page previews that too. So work ranked above a free retry cannot keep it waiting on gates it skips, and a kept attempt whose own forge is down blocks nothing, free or not. A withdrawal is not free: its close hands straight on into the closed PR's harvest, which is gated and reserved for as a resume, so the withdrawal is too, and runs only when that warm handoff can, instead of losing it to a cold harvest. Nor is a fix kept with no saved verdict (one that ships a reviewer-pinned commit, below) while the review is on: it is reviewed again, which may send it back to the fixer or curate it, so it is gated and reserved for as any resume. Nor is one not at its `publish` step, or with a tree to put back (§5.7's rewrite record), even while its recorded verdict covers the tree (`review::publishes_as_reviewed`): its next attempt curates, and the curator is a model run. Its job ends on the predecessor's transcript, which a later continuation of the chain resumes. Only the first retry after an operator released such a hold resumes the worker, given what the forge kept answering, and told to change only what that names if it is about the work itself (push protection rejecting a secret or a large file, a hook's commit message rule, a protected branch), and nothing otherwise: such a refusal repeats until the work changes, which the retries without an operator cannot tell from an outage. An engage, its withdrawal included, is kept only while the PR branch is where the chain left it (`ls-remote`; a forge that cannot answer counts as unmoved): at the commit the chain itself last pushed, recorded in its workspace (`engage-pushed`), once it has pushed, and at the commit its tree was created at until then. Any other head, a rewind (to the start commit included) as much as someone else's push, is taken up cold. A retry that finds its commits already the PR's head does not push again and only replies; one that adds to, amends or rebases the chain's own push pushes leased to that push, and otherwise to the chain's first commit, so nothing but what the chain put there is replaced. Such a checkpoint is not continued, nor its work started fresh, until `PUBLISH_RETRY_MS` (10 minutes) after it ended, doubled for each refusal in a row after the first, at most two hours, unless an operator released the work since. A kept engage whose PR moved on while it waited, as the PR sync recorded it (feedback from someone else since the attempt started, or a head other than the one the chain left it at, where a read from before the chain's own push still shows its start), is given up instead and decided again cold: a resume is shown no PR, and its reply, push or withdrawal would answer one that is no longer there. Nothing concluded, so a `once` budget override is kept for the attempt that publishes, as for one kept offline. Refusals hold the work only at the sixth in a row (`MAX_PUBLISH_REFUSALS`, about four and a half hours after the first, where other failures hold at three), with the attempt as the hold's checkpoint.
  - Every refused step counts under one key, `publish refused`: a forge failing in an incident refuses the push on one try and the PR create or the reply on the next, and keyed by step those would reset each other's streak and never hold. The forge's text goes into the detail.
  - The daemon's own git refusing a finished attempt's publish is a refused publish too (`scheduler::DAEMON_REFUSALS` beside the forge's `FORGE_REFUSALS`, one list, `kept_to_publish_keys`, for the notes the Rust code and the ceiling's SQL match): its commits could not be fetched from the job repo or listed (`its commits could not be listed: …`, a fix's `ship_pr` or an engage's `branch_change`, whatever of git's reads there failed: the snapshot's jailed `upload-pack`, the commit, ancestry, changed paths or the jailed status of what a rewind dropped), checked for Git LFS (`its commits could not be checked for Git LFS: …`), or, for a fix at its publish, git in the job repo's jail could not say what its tree is or how many commits it has (`git could not answer at the publish: …`, `review::PUBLISH_UNANSWERED`). Each waits like a forge's refusal, its retry publishes running no worker and reserving nothing, counts under `publish refused` (held at the sixth), and is spared by the resume ceiling: the jail not starting, a full disk or a timeout is the machine's, and the work is done. An operator's `continue` of a hold these made publishes without a run, as the automatic retries do (no change to the work could help; only a forge refusal's `continue` runs the worker, told what the forge answered); the release starts a fresh streak and ceiling and lifts the wait, as any release does, so a failure that persists holds the work again after six more.
  - A fix's jailed read failing at any other step (`git could not answer: …`, `review::GIT_UNANSWERED`: its implementation, a review's end, its curation) is the daemon's failure too, never read as "no commits" or "the tree changed": the attempt is kept at that step and counted under that fixed key (held at the third); its retry runs that step again at once.
  - A denied cycle that runs no free retry instead, or a cycle that finds nothing to do, says when one next could (`CycleSummary::kept_retry_at`): when the first refused publish of a kept attempt that is not held stops waiting, or, if a denied cycle passed over a free retry whose forge did not answer, when an offline cycle looks again (3 minutes), whichever is sooner. The job lane sleeps no longer than that (`daemon::compute_sleep_s`), where a budget denial's own backoff can be an hour and an idle sleep is 15 minutes, which would stretch each 10, 20 or 40 minute wait. Whether the waiting retry is free is left to that cycle: one that is not costs a wake that runs nothing.
  - A reply or a withdrawal reason the forge reported failed may still have landed (a 502 from its frontend, `gh` killed at its timeout). The chain marks its first try in its workspace (`reply-tried`, `withdraw-tried`) before posting, and a retry first reads the PR: a comment of hunter's with exactly that text, made since that first try (give or take two minutes of clock skew), counts as the post, so it is not posted again; an earlier engage's reply with the same text, or a longer comment that only contains it, does not count. Once a post is known to have landed (`reply-posted`, `withdraw-posted`) it is not made again. A PR that cannot be read in full fails the attempt as a refused publish rather than risk a second copy: the read is `Forge::view_pr_comments`, which on GitLab fails when the notes cannot be read, where the sync's view takes them for none.
  - A retry that finds its chain's earlier push already the PR's head pushes nothing, so it records no push: that push was counted when it landed, and counting it again would make the sync's latest read look older than a push that never came. When the forge's branch cannot be read, its tree being the commit the chain recorded as its own push (`engage-pushed`) counts as already pushed.
  - Only finished work is kept to publish: a fixer that finished with a fix to ship (no report, commits, a description), or a retry of an attempt kept only to publish. With review off, a fixer that failed or was killed partway still ships what it committed, but if the forge refuses that, it is a failure like any other, not finished work kept for a publish-only retry. It still counts as `publish refused`, so the forge's varying text does not reset its streak.
  - A refusal kept to publish concludes nothing, so a `once` budget override is kept for the retry; the refusal that holds the work (the sixth) concludes the attempt like any other streak hold, and spends it.
  - A released retry, whose worker runs, publishes however that run ended: a retry of a kept fix ships on the verdict it was refused with (saved with it whatever the review loop decided, a failed round's note included; not one that ships a reviewer-pinned commit, which is reviewed again) even when its run failed before doing anything, and a retry of a kept engage whose run did no metered work publishes the tree as the kept attempt finished it. A refusal then is kept and counted the same way.
  - The resume ceiling (§8) spares a checkpoint kept only to publish: one the forge refused, one whose publishing found the forge unreachable (#95, its notes `unpublished while offline: <host>`; not a fix cut off in its pre-PR review, whose work is not done), or a fix's `done` attempt the daemon died publishing at its `publish` (§5.7; not one that shipped a pinned commit, whose review or curation is had again). Its work is done, so the chain is not failing to finish. Refusals are bounded by the streak, but an attempt kept offline counts nothing, so the spare ends once the chain holds `MAX_PUBLISH_REFUSALS` (6) attempts kept to publish, and the chain is then given up (`kept to publish 6 times, the limit`): as many as the refusals that hold the work, so a refused chain is held with its finished work rather than given up first. It is given up outright rather than left to the ceiling, since its retries mostly run no worker and meter nothing, so they never add up to the ceiling's attempts. Like the ceiling and the streak, the count starts again at the operator's last release, so a continued chain is held again by its streak rather than given up.

What is **not** a failure: a budget, disk-gate or network-gate denial, operator pause, or a pause by the worker. These are scheduler-level waits; they don't belong to one work item.

---

## 8. Checkpoints and the ceiling

- **The checkpoint is a pointer** (`finding_work.checkpoint_job_id`), not a property of job rows. Giving up, holding, or the finding leaving its tier clears or keeps the pointer; job rows don't change.
- **Every kind can resume from a checkpoint.** This includes recheck, engage and harvest, for both automatic pauses and holds.
- **The ceiling counts what the scheduler did on its own.** It counts attempts and spend in the chain **started after the work item's last release**. Before any release, that is the whole chain.
  - An operator's `continue` therefore gives a fresh budget.
  - A daemon restart, a failed write or a `release_claim` never does.
  - This replaces `operator_requeued`.
  - It also removes the rule that a resumed held fix is held again as soon as it doesn't finish (`conclude_fix` with `previous_blocker`). After a `continue` the chain is ordinary again, bounded by the ceiling and the streak. If the prerequisite is still missing, the worker writes `BLOCKED.md` again.
- **A fix's attempts are counted by progress** (§5.7). `jobs.ended_step` records the step each fix attempt ended at; a resume attempt that ended at another step than its predecessor made progress and is not counted as an attempt, though its spend counts and it counts as a run for the cost arm. A fix chain that reaches the attempts limit stuck past its implementation is held `gave_up` with its work (`resume chain stuck`), as one over its budget is.
- **The workspace sweep keeps what a checkpoint references.** Today it keeps the tree of every chain with a running or suspended attempt (`chain_status`). In the new model it keeps the trees of chains with a running attempt or referenced by a `checkpoint_job_id`.

```mermaid
sequenceDiagram
  participant S as Scheduler
  participant W as finding_work
  participant H as work_holds
  participant O as Operator
  S->>W: attempts 1-4 pause, checkpoint = job 4
  S->>W: ceiling reached: failure 3 of 3
  S->>H: insert hold gave_up (checkpoint kept)
  O->>H: release continue, released_at = t
  S->>W: resume job 4 to job 5, ceiling counts from t
  S->>W: job 5 ends paused, checkpoint = job 5
```

---

## 9. Holds

### 9.1 Reasons

| Reason | Set when | Detail | Resume prompt |
|---|---|---|---|
| `prerequisite` | the worker wrote `BLOCKED.md` (any kind) | the report | "Re-evaluate the prerequisite …" (today's held-fix prompt, generalised per kind) |
| `stuck` | the third identical failure | failure key + output tail | "Earlier attempts kept failing with: … Continue and finish." |
| `gave_up` | the ceiling was reached and that failure completed the streak, or a fix's chain went past the ceiling's cost arm | the ceiling's reason (`4 attempts, the limit`, `resume chain over budget: …`) | "attempts kept stopping until the give-up ceiling … Continue and finish." for a fix; as `stuck` for the others |

The reason is an enum column. The prompt is chosen from it, not from the text.

`BLOCKED.md` becomes a generic worker report. The playbooks for recheck, engage, harvest and harvest-closed get a section on when to write it: for recheck, verifying needs something unavailable; for engage, a reviewer asks for a maintainer decision; for harvest, the PR can't be classified without a human.

### 9.2 Lifecycle

```mermaid
stateDiagram-v2
  direction LR
  [*] --> Active: hold inserted (stuck, gave_up, prerequisite)
  Active --> Released: operator action
  Active --> Released: finding leaves the tier
  Released --> [*]
  note right of Active
    at most one per (finding, kind),
    enforced by a unique partial index
  end note
```

### 9.3 Release actions

| Action | recheck | fix | engage | harvest | Effect |
|---|---|---|---|---|---|
| `continue` | yes | yes | yes | yes | resume from the checkpoint; ceiling counts from now. Only offered when a checkpoint exists. |
| `restart` | yes | yes | yes | yes | drop the checkpoint, start fresh |
| `reject` / `wontfix` | yes | yes | – | – | the verdict, as today; the finding leaves the tier |
| `classify` | – | – | – | closed PR | the operator classifies the closed PR by hand; the work item concludes |
| `mark_harvested` | – | – | – | merged PR | the PR is marked harvested without a review (§5.6, G7); the work item concludes |
| `dismiss` | – | – | yes | – | mark the current attention handled, as a no-op engage's answer would: the PR's newest feedback and its current problems are answered, and the attention is settled from that |

Every release appends a `release` event with the actor and action, and fills in `released_at`, `released_by` and `release_action` on the hold row.

### 9.4 Engage specifics

- **A held engage stays held when the PR gets new activity.** Only an operator releases it. The card shows "new activity since hold". The new activity may well be what the hold is waiting for, but whether it resolves the hold is the operator's call.
- **The attention flag isn't touched by holding.** The engage tier skips the work item while it is held. `Store::set_attention_aside` goes away.
- **A failed withdrawal counts as a failure.** Today it is marked engaged to stop the loop. With a streak it no longer needs that.

### 9.5 Invariants

1. At most one active hold per (finding, kind): a unique partial index.
2. A hold exists only for an active work item. When the finding leaves the tier, the same transaction releases the hold.
3. Every tier, `preview_next`, the sweep and the API use the same query to decide "held".
4. A hold never changes `findings.status`. In particular, `FindingStatus::Blocked` no longer exists: a held fix stays `queued`.

---

## 10. Storage

```sql
-- One row per (finding, kind) that has ever had state worth keeping.
CREATE TABLE finding_work (
  finding_id        INTEGER NOT NULL REFERENCES findings(id) ON DELETE CASCADE,
  kind              TEXT    NOT NULL,          -- recheck|fix|engage|harvest
  streak            INTEGER NOT NULL DEFAULT 0,
  last_failure      TEXT,                      -- the streak's key
  checkpoint_job_id INTEGER REFERENCES jobs(id),
  step              TEXT,                      -- fix only: the step record, JSON (§5.7, migration 041); NULL = cold start
  PRIMARY KEY (finding_id, kind)
);

CREATE TABLE work_holds (
  id             INTEGER PRIMARY KEY,
  finding_id     INTEGER NOT NULL REFERENCES findings(id) ON DELETE CASCADE,
  kind           TEXT    NOT NULL,             -- recheck|fix|engage|harvest
  reason         TEXT    NOT NULL,             -- prerequisite|stuck|gave_up
  detail         TEXT    NOT NULL,
  held_at        INTEGER NOT NULL,             -- epoch ms
  released_at    INTEGER,                      -- NULL = active
  released_by    TEXT,                         -- operator name | finding-left-tier
  release_action TEXT                          -- continue|restart|reject|wontfix|classify|mark_harvested|dismiss
);
CREATE UNIQUE INDEX work_holds_one_active
  ON work_holds(finding_id, kind) WHERE released_at IS NULL;

-- At most one running attempt per finding, and per (repo, kind) for
-- repo-level work (migration 031).
CREATE UNIQUE INDEX jobs_one_running_per_finding
  ON jobs(finding_id) WHERE state = 'running' AND finding_id IS NOT NULL;
CREATE UNIQUE INDEX jobs_one_running_per_repo_kind
  ON jobs(repo_id, kind) WHERE state = 'running' AND finding_id IS NULL;

-- The step a fix attempt ended at (migration 041): `implement`,
-- `review N`, `answer N`, `curate` or `publish`; how the ceiling tells
-- progress from a stuck chain (§8).
ALTER TABLE jobs ADD COLUMN ended_step TEXT;
```

- `kind`, `reason` and `release_action` are Rust enums mapped via `sqlx::Type`, as `CODING_STANDARDS.md` requires.
- The table is named `work_holds` rather than `holds`, so it doesn't read as related to `verdict_anchors.holds_while`.
- The checkpoint lives only on `finding_work`. A hold doesn't need its own copy.
- `events` stays the human-readable log, with two new kinds: `hold` and `release`. Nothing decides from it.
- `finding_work.step` goes with the checkpoint: a trigger (`finding_work_step_follows_checkpoint`) clears it whenever `checkpoint_job_id` is cleared.
- The pre-PR review's rounds live in the review model every review shares (migration 040): `reviews` (subject `pr`, `fix` or `engage`, and its owner), `review_rounds`, `review_issues`, `review_verdicts` and `review_answers`, with a PR review's own state in `pr_reviews`, `pr_review_posts` and `pr_review_threads`. A fix chain has one `fix` review (§5.7).

**Removed:**
- **Schema:** `FindingStatus::Blocked`, `jobs.blocker`, the streak columns on `findings` and `pr_state`.
- **Functions:** `block_fix_job`, `held_fix_blockers`, `job_blocker`, `prepare_blocked_resume`'s blocker read, `operator_requeued`, `streak_hold_report`/`is_streak_hold`, `set_attention_aside`, the re-hold of a resumed held chain in `conclude_fix`/`run_fix`.
- **Retirement writes** on finding-kind job rows: `give-up`, `workdir-gone` and `finding-moved` become events plus a cleared pointer.

---

## 11. Migration

1. **Create the tables.**
2. **Streaks:** copy `fix_attempts`/`last_fix_failure`, `recheck_attempts`/`last_recheck_failure` and `pr_state.harvest_attempts`/`last_harvest_failure` into `finding_work`.
3. **Checkpoints:** for each finding kind, the newest `suspended` job with no successor whose finding is in that kind's tier becomes `checkpoint_job_id`. Suspended rows outside a tier are already retired by the sweep today.
4. **Blocked fixes:** each `blocked` finding gets
   - a `work_holds` row: reason `stuck` if `jobs.blocker` starts with the streak report's prefix, otherwise `prerequisite`; detail = `jobs.blocker`; `held_at` = the job's `finished_at`;
   - its held job as checkpoint, but only if that job has a transcript (`session_file`). A hold whose job never ran a worker gets no checkpoint, e.g. a tree that couldn't be made (G9);
   - status `queued`.
5. **Drop** the old columns.

**Not migrated, because the data doesn't say:**
- a recheck that went back to `new` after a streak;
- a harvest given up and stamped `harvested_at`;
- an engage set aside.

All of them only left an event behind, and backfilling would mean parsing event text. They stay as they are. The operator can still requeue a recheck, or get a harvest redone by clearing `harvested_at` by hand.

---

## 12. Operator surface

- **API**
  - `FindingOut` gains `holds: [{ kind, reason, detail, held_at, actions }]`; `blocker` goes away.
  - `POST /api/hold/release { finding_id, kind, action, reason? }`: refuses with 409 if the hold is no longer active or the action isn't allowed for the kind.
  - `/api/verdict` no longer accepts `blocked` as a source status.
- **UI**
  - The Kanban "Blocked" section becomes a **Needs you** section, listing active holds of every kind.
  - Each card shows the reason, the detail, the time held, and the allowed actions.
  - Inbox findings are unaffected.
- **Summary preview:** a held work item is skipped by the preview, exactly as by the scheduler, through the same query.

---

## 13. Out of scope

- **Scheduler-level waits:** budget denial, the disk gate, the network gate, operator pause, overdrive.
- **PR sync errors** (an unparseable URL, a failed PR view): logged per cycle, as today.
- **Pausing a repo** (`repos.enabled = 0`) is not a hold and not a release action. It keeps its meaning: it takes the repo out of the rotation. Its paused chains still resume, and its holds stay.

---

## 14. What this resolves from #56

| Known issue | Resolved by |
|---|---|
| Ceiling bypass without an operator (restart, `release_claim`) | ceiling counted since the last release (§8) |
| Engage Err-arm loop without a bound | engage streak (§7) |
| A harvest given up on a merged PR can't be recovered | harvest hold with `continue`/`restart`/`mark_harvested` (§9.3) |
| Hold kind told apart by the `stuck:` prefix | `work_holds.reason` (§10) |
| Recheck stuck back in `new`, indistinguishable | recheck hold, finding stays `rechecking` |
| A given-up engage only visible as an event | engage hold (§9.4) |
| Runner errors and unmade trees not counted | counted as failures (§7, G9) |

---

## 15. Implementation plan

One PR, rebase-merged, each commit compiling and green on its own, with its own tests and docs:

1. **`finding_work`**: the table, the store API, and moving the streaks. No behaviour change.
2. **Checkpoint pointer**: resumable listing, `finding_pick`, `resume_plan` and the sweep go through `checkpoint_job_id`. Finding-kind job rows stop being rewritten after they finish.
3. **Dep-update guard** (§5.6, G2): first a test for today's case, a paused fix whose `queued` dep-update finding is handed over or refreshed; then both skip a finding whose fix work item has a checkpoint or an active hold.
4. **`work_holds`**: hold and release in one place; one shared "held" query for the tiers, the preview and the sweep; the ceiling counted since the last release. Migrate blocked fixes; remove `FindingStatus::Blocked`, `jobs.blocker`, `operator_requeued`, the prefix check and the re-hold rule.
5. **Recheck** onto holds: a streak and the ceiling end in a hold instead of `new`.
6. **Harvest** onto holds: a streak ends in a hold instead of stamping `harvested_at`. This step also counts the two harvest failures parked until holds exist: a failing default-branch fetch (#62) and a tree that can't be made (dropped from #5, kept on the branch `fix/harvest-unmade-tree`).
7. **Engage** onto holds: active while `pr_open` (G1); a streak for the Err arm, withdraw failures and pre-worker errors; remove `set_attention_aside`.
8. **Runner errors** counted as failures for every kind, and an unmade tree for engage. #5 already counts an unmade tree for fix and recheck; harvest comes with step 6.
9. **`BLOCKED.md` for every kind**: playbooks plus the report reading in each runner.
10. **API and UI**: `holds` on `FindingOut`, `POST /api/hold/release`, the Needs-you section, prompts chosen by reason.
11. **README, `BACKEND-CONTRACT.md`, and stale bits**: `JobState::Denied` (never written), "never a wallclock overrun", the `killed_reason` list in `types.rs`.

Steps 5–9 are independent of each other once step 4 is in. Step 3 fixes a problem that exists today; it can be split into its own PR if it turns out to be urgent.

---

## 16. Decisions on former open questions

- **Repo-level work** moved onto the same model in #92 (§17).
- **A released hold starts its streak from zero**, a `stuck` one and a repo's alike. After a `continue`, the work item gets the full `MAX_CONSECUTIVE_SAME_FAILURE` again before the next hold.
- **`mark_harvested` records only the release** (who, when, the action) on the hold row, no operator note.

---

## 17. Repo-level work

Hunt and the analysis scans (`test_gap`, `dep_update`, `refactor`, `modernization`, `standards`, `simplification`) run on the same machine as finding work (§6.2). Where this section is silent, the finding rules apply unchanged: §4 facts vs. state, §6.3 transitions, §7 failures, §8 checkpoints and the ceiling since the last release, §9 holds and their invariants.

### 17.1 Work items

- **A work item is `(repo, kind)`** for each repo job kind, plus **`(repo, sync)`**: the clone, the fetch and resolving `origin/<branch>`, which every kind needs first. A work item is active while its repo exists. Deleting a repo removes its work items and holds in the same transaction; reaping it drops whatever is left (`ON DELETE CASCADE`).
- **Storage.** `repo_work(repo_id, kind, streak, last_failure, checkpoint_job_id)`, the repo twin of `finding_work`; `sync` never has a checkpoint, which the schema enforces. Holds share `work_holds` with finding work: a hold's subject is exactly one of `finding_id` and `repo_id` (a `CHECK`), its `kind` is a finding kind for a finding and a repo kind or `sync` for a repo, and a second partial unique index keeps at most one active hold per repo and kind.
- **One "held" query.** `Store::held_work` reads both subjects in one statement. Every finding tier, the resume tier, the repo rotation and the summary preview read it. A held `sync` holds every kind of its repo: the rotation skips the repo, the "an uncloned repo is always a hunt" branch included, and the resume tier skips its paused chains.

### 17.2 Transitions and timestamps

- **Success** resets the streak and clears the checkpoint. It is a `Done` worker whose output file has no invalid entry, the hunt's "no new commits" skip, or a Renovate scan that settled. Only success moves `last_<kind>_at` (and, for a hunt, the watermark and the full re-hunt bookkeeping), exactly as before.
- **A failure does not move `last_<kind>_at`.** The work stays as stale as it was, so the rotation retries it at once, and three identical failures hold it instead of letting it use up its scan interval on each try. This replaces the cycle's starvation bump (`attempt_ended`) and its bump on an `Err`. Known limit, as in §7: only identical failures are bounded; failures that vary are retried every cycle. A scan that fails differently each time (`no findings file`, then `invalid entries`, then `worker killed`) is never held and keeps its repo at the head of the rotation.
- **Pause** points the checkpoint at the suspended attempt and leaves the timestamp alone.
- **A given-up chain** counts as the failure `resume chain gave up`, with the ceiling's reason as detail, where it used to bump the rotation timestamp. The same selection starts the work fresh; the third given-up chain in a row holds it as `gave_up`, with the chain as its checkpoint.
- **Empty outcomes are failures:** a `Done` worker with no output file, or with invalid entries. A partly invalid ingest still files its valid entries; it just doesn't count as a success.

### 17.3 Failure keys

Fixed strings; git's or the worker's words go into the detail.

| Work item | Keys |
|---|---|
| `(repo, sync)` | from any job, stopping the repo: `clone failed`, `origin mismatch`, `uses Git LFS`; from its hunts and scans only: `fetch failed`, `branch not found`, `Git LFS check failed` |
| `(repo, kind)` | `workspace not created`, `runner error`, `worker <state>` (not `Done`, without a pause), `no findings file`, `invalid entries`, `resume chain gave up`, `cycle error` |

**`cycle error`** is any error the hunt's or scan's runner returns without counting it itself: a suppression list that cannot be read, a playbook that cannot be rendered (a missing template, an unfilled placeholder, a missing `CODING_STANDARDS.md`), a store read or write that fails. `run_cycle_inner` counts it on the candidate's `(repo, kind)` with the error as the detail, so the same error every cycle holds the work instead of keeping its repo at the head of the rotation. A PR review's counts as a failed round on its own row (`pr_review::count_cycle_error`), with that row's backoff and hold. An error already counted (`repo_sync_failed`, `runner_failed`) is not counted a second time.

**The network's failures count nothing (#95, layer 2).** Before a clone or fetch failure, a runner error, or a worker that failed without metered work is counted, the repo's hosts are probed again (`Backend::first_unreachable(&work_hosts(..))`). If one is unreachable, nothing is counted, the checkpoint stays, and the cycle ends as `offline_denial`. `origin mismatch` and `branch not found` are local and always count. A repo with no clone is cloned by whichever of its jobs runs first, before its first fetch or tree (`clone_ready`, through `sync_repo` or `clone_gate` before a fetch and `lfs_gate` before a tree), which also refuses a clone whose configured origin is not the repo's URL, before any job fetches or gets a tree there; that is `clone failed` or `origin mismatch`, counted on the repo's `sync` whatever kind of job met it, never on that job's work item.

**Failures that stop the whole repo (`RepoStopKey`).** `uses Git LFS`, `clone failed` and `origin mismatch` mean no job of the repo can start, whatever its kind. One enum, `scheduler::RepoStopKey`, names them with the streak that holds the repo's `sync` (`uses Git LFS` at the first, the others at the third), and drives the pick too (`stopped_repos`): while the repo's `sync` is held for one, or failed under one less than a pause ago, `select` passes over every tier of the repo — its findings of every kind, its PR reviews, its suspended chains and its rotation — uncounted, like an offline repo's. The pause runs from the last failure (`repo_work.last_failure_at`, migration 043): 5 minutes after the first, then three times as long after each further one (15, 45 minutes, …, at most 6 hours). Once it has passed, the repo's next job of whatever tier tries again, its clone first; a paused repo's fixes are such jobs too. So a clone failing through a forge outage of a few minutes is tried about three times in some 20 minutes before its `sync` is held, and the other repos' work runs in between. A failure counted before migration 043 has no time and waits for nothing. A restart of the hold resets the streak: the repo's work is picked at once again. The one way a finding's work, a PR review or a resume counts a failure on `sync` is `stop_repo`, which takes only such a key: counted there under any other, nothing would keep the same job from being picked again at once, every cycle. Every other failure of theirs counts on their own work item (a recheck's, an engage's or a harvest's failed fetch as `fetch failed`, a branch that does not resolve or an unread LFS check as the tree not made, a PR review's on its own backoff). The other `sync` keys come from the repo's hunts and scans alone, which cannot start without a sync, and stop no finding's work: a fix makes its tree without fetching.

**The job lane's last line (`LoopGuard`).** Every attempt is meant to move its work on where the pick respects it: a counted failure, a finished round, a watermark, a new checkpoint, a status. If one does not (a bug: a failure counted nowhere, or a worker that ran, cost tokens and recorded nothing), the same pick would run every cycle, at once, ahead of all other work. The job lane watches for that through `Store::work_mark(place)`, which changes exactly when the place's work does (a finding's status, work items, holds and PR marks, and its repo's `sync`; a repo's watermark, last-run times, work items and holds; a repo's PR reviews and their newest rounds; a job row alone, or a fix's claim and release, is no change): four cycles in a row (one more than the streak that holds any work item) on one place (a finding, or a repo's kind) that leave its mark as it was, whatever their state (`done` too, and an error their runner returned), log an `error` event, and its picks pass over that place for 10 minutes, taking other work meanwhile. A denied cycle ran no job: it neither counts nor starts the count over, so attempts alternating with denials (a flapping network, a budget at its edge) are caught too. Legitimate work back to back on one place (review rounds, a hunt over many commits, a resumed chain) moves the mark each time and never trips it.

**Renovate (`dep_update` without a job).** The zero-token Renovate scan runs on the admin lane (`scheduler::dependency_scans`), for every enabled, cloned repo whose `dep_update` is due and is not held, running or checkpointed. A scan with invalid entries is the failure `invalid entries` and has no checkpoint. Renovate having no answer is not a failure: it records a request for the AI scan (`dep_scan_fallbacks`, migration 032), and the job lane's rotation offers the repo's `dep_update` only while that request is newer than its `last_dep_update_at`, so the two lanes never scan one repo's dependencies at once. The AI job is counted like any other, and its success answers the request. A store error while settling the scan is logged as an `error` event, and the duty's next run retries the scan. A clone that cannot be synced is skipped and counted nowhere: the job lane's own fetches keep the `sync` streak.

### 17.4 Holds and releases

| Action | a kind | `sync` |
|---|---|---|
| `continue` | yes, with a checkpoint | – |
| `restart` | yes: drop the checkpoint, start fresh | yes: retry now |

Releasing resets the streak to zero, and the give-up ceiling counts from the release. The first attempt after a `continue` resumes with a prompt chosen by the hold's reason. A held hunt leaves a full re-hunt request pending, and while the hunt is held the request is not urgent: it neither starts the hunt nor puts the repo ahead of the rotation for its other kinds. Only a successful full-scope hunt settles it.

### 17.5 Operator surface

- **API.** The summary's `repos` and `/api/repos` carry each repo's `holds` (`kind`, `reason`, `detail`, `held_at`, `actions`) and `failing` (the current streak of each failing kind, `kind`, `streak`, `last_failure`). `POST /api/hold/release` takes `{ repo_id, kind, action }` as well as a finding's `{ finding_id, … }`, exactly one of the two.
- **Repos page.** Each repo shows its `sync` hold and held kinds with the reason, the detail, the time and the allowed actions, and the streak of each kind that is failing.
- **Kanban.** Lists repo holds in a Held scans section; held findings wait in the Held column.

### 17.6 Removed

The repo arm of `list_resumable_jobs`, `create_job`'s `superseded` retirement, the `finding_id IS NULL` arms of `chain_status` and `live_jobs`, `retire_suspended_job`/`retire_job` and their callers in `end_checkpoint` and `record_job`, `resume_plan`'s `set_last_kind_at`, and `run_cycle_inner`'s bumps. A repo runner's `backend.run` error closes its job instead of leaving it `running`. No finished job row is rewritten for any kind.
