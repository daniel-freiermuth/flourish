//! Scheduler — job selection and the executors that carry it out.
//!
//! The selection half (`pick_next`, `anticipated_tokens`) is also what
//! `GET /api/summary` uses for its next-candidate preview, so the
//! endpoint and the loop cannot disagree about what runs next. The
//! `run_*` executors below are the other half.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::ops::ControlFlow;
use std::path::Path;

use anyhow::Context as _;

use crate::attention::{AnswerRecorded, EngageAnswer, ObservedOpenPr, OpenPrRecorded};
use crate::clones::{ClonePermit, FetchOutcome, FetchedBy, Force, Lane, LastFetch, Unheld};
use crate::config::Config;
use crate::domain::{
    BudgetOverride, ClosureClass, FindingJobKind, FindingStatus, FindingType, FinishedState,
    HoldReason, JobKind, JobState, PrJobKind, RepoJobKind, RepoWorkKind, Severity,
};
use crate::store::{
    AdminStore, FindingFilter, JobInsertError, JobOutcome, JobPlace, JobStart, JobStore,
    PrReviewRow, PrSyncPass, SeenActivity, Store, StoreWriteError,
};
use crate::transition::{
    Moved, PR_CLOSED_AWAITING_HARVEST, PrEnded, PrEnding, PrRef, Transition, Unclaimed,
};
use crate::types::{Finding, Job, JobPhase, Repo};
use crate::util::now_ms;

mod attempt;
mod pr_review;
mod review;
pub use attempt::{Attempt, Kind, Resumed, kind};
use pr_review::run_pr_review;
pub use pr_review::{post_pr_reviews, read_posted_threads, sync_pr_reviews};

/// Everything a resumed attempt needs and a cold one does not.
///
/// A resume is not a seventh job kind: it runs through the executor of
/// whatever kind was suspended, so it ingests, advances watermarks and
/// handles PRs exactly as that kind always does. What differs is all in
/// here — which budget the gate reserves, which row the new job points
/// back at, which transcript omp is handed, which output path the
/// continuing worker is still writing to, and the chain's workspace and
/// pinned commit, reused untouched.
///
/// Built only here, from the predecessor's row ([`resume_plan`],
/// [`continue_into_harvest`]), so its fields agree with that row; it
/// reaches a runner only through [`Resumed::load`], which matches its
/// kind to the runner's and reads its subject from it.
#[derive(Debug, Clone)]
pub struct ResumePlan {
    kind: JobKind,
    repo_id: i64,
    /// Repo name, carried because the events this plan's outcome logs
    /// fire from `record_job`, which never reads a repo row.
    repo: String,
    finding_id: Option<i64>,
    /// The suspended attempt being continued.
    predecessor_id: i64,
    /// The first attempt in the chain. Its id is the one the playbook
    /// baked into the output path, and a continuing worker is still
    /// writing there (`Store::resume_origin_job`).
    origin_job_id: i64,
    /// The predecessor's transcript, handed to omp verbatim. Lives in
    /// `workspace.session`.
    session_file: PathBuf,
    /// The chain's workspace. A resume runs in it as it is: nothing is
    /// fetched, checked out or created.
    workspace: crate::workspace::Workspace,
    /// The commit the chain's tree was created at (`jobs.pinned_sha`).
    pinned_sha: String,
    /// The reservation from [`resume_reservation`], standing in for the
    /// per-kind estimate at the budget gate.
    anticipated: i64,
    /// The three terms `anticipated` was computed from, kept so the
    /// event logged at dispatch can show its arithmetic. An operator
    /// looking at a large reservation needs to see whether it is a large
    /// context or a chain that has overrun, and re-deriving them at the
    /// log site would mean re-reading the transcript and the chain.
    ctx: i64,
    typical: i64,
    chain_spent: i64,
    /// A handoff rather than a resume: the predecessor finished, and its
    /// session carries on into a DIFFERENT job in the same tree — an
    /// engage that withdrew its PR continuing into the closed PR's
    /// harvest ([`continue_into_harvest`]). The worker already holds the
    /// PR, its discussion and its own reasons for withdrawing, so it gets
    /// the new job's playbook where a resume gets a one-line "carry on";
    /// and a failed handoff changes nothing, since the cold harvest still
    /// runs later.
    handoff: bool,
    /// The hold an operator released with `continue` to get here, if this
    /// is the first attempt since: its reason and detail. The resume prompt
    /// is chosen from the reason (WORK-MODEL.md §9.1), unless a fix's review
    /// hold left issues no fixer has run on yet ([`fix_prompt`]).
    after_hold: Option<(HoldReason, String)>,
    /// The predecessor finished and was kept only to publish
    /// ([`kept_to_publish`]): a continuation whose own run does no
    /// work (`tokens_worked`: no answer) leaves its tree as that attempt finished it, so it
    /// still publishes.
    publish_only: bool,
    /// Continuing costs no model tokens ([`publishes_for_free`]): no
    /// worker runs and no review is due, so only the forge is needed, and
    /// neither the budget gate nor the model provider's reachability
    /// stands in its way.
    free: bool,
}

impl ResumePlan {
    /// The job this plan starts: a handoff of its engage, or a resume of
    /// its checkpoint. Either runs on the predecessor's place, which the
    /// insert reads from that row.
    pub const fn start(&self) -> JobStart {
        if self.handoff {
            JobStart::Handoff {
                engage: self.predecessor_id,
            }
        } else {
            JobStart::Resume {
                checkpoint: self.predecessor_id,
            }
        }
    }

    pub const fn kind(&self) -> JobKind {
        self.kind
    }

    pub const fn finding_id(&self) -> Option<i64> {
        self.finding_id
    }

    pub const fn publish_only(&self) -> bool {
        self.publish_only
    }

    /// A continuation with nothing for its worker to do: its predecessor
    /// was kept only to publish, and no operator has released a hold on
    /// it since, so no forge answer has to be acted on. Its kept tree is
    /// published as it is, without resuming the session ([`worker_run`]),
    /// which would re-send the whole transcript only to be told to end.
    pub const fn publishes_as_kept(&self) -> bool {
        self.publish_only && self.after_hold.is_none()
    }

    /// Continuing costs no model tokens: no worker runs and no review is
    /// due ([`publishes_for_free`]).
    pub const fn free(&self) -> bool {
        self.free
    }

    pub const fn predecessor_id(&self) -> i64 {
        self.predecessor_id
    }

    pub const fn origin_job_id(&self) -> i64 {
        self.origin_job_id
    }

    pub fn session_file(&self) -> &Path {
        &self.session_file
    }

    pub const fn workspace(&self) -> &crate::workspace::Workspace {
        &self.workspace
    }

    pub const fn anticipated(&self) -> i64 {
        self.anticipated
    }

    pub const fn ctx(&self) -> i64 {
        self.ctx
    }

    pub const fn chain_spent(&self) -> i64 {
        self.chain_spent
    }

    pub const fn after_hold(&self) -> Option<&(HoldReason, String)> {
        self.after_hold.as_ref()
    }
}

/// What `run_cycle` would act on right now, if invoked (scheduler.py
/// `pick_next` docstring). Enough for the summary preview and for
/// `anticipated_tokens(repo_id`, kind).
#[derive(Debug, Clone)]
pub enum Candidate {
    Repo {
        kind: RepoJobKind,
        repo_id: i64,
        label: Option<String>,
    },
    Finding {
        kind: FindingJobKind,
        finding_id: i64,
        repo_id: i64,
        label: Option<String>,
        budget_override: Option<BudgetOverride>,
    },
    /// Continue a suspended attempt instead of redoing it.
    ///
    /// `label` and `budget_override` are the tier's own: a finding tier
    /// that continues its finding's suspended attempt still shows that
    /// finding and still runs under that finding's override, exactly as
    /// the fresh candidate it replaces would have. The repo-level resume
    /// tier carries the repo name and no override.
    Resume {
        label: Option<String>,
        budget_override: Option<BudgetOverride>,
        /// Boxed: a plan carries its workspace's paths and dwarfs the
        /// other variants.
        plan: Box<ResumePlan>,
    },
    /// A round of a requested PR review (`pr_reviews`, migration 035).
    Pr {
        kind: PrJobKind,
        review_id: i64,
        repo_id: i64,
        label: Option<String>,
    },
}

impl Candidate {
    /// A continuation that costs no model tokens ([`ResumePlan::free`]):
    /// neither the budget nor the model provider stands in its way.
    pub fn is_free(&self) -> bool {
        matches!(self, Self::Resume { plan, .. } if plan.free)
    }

    pub fn job_kind(&self) -> JobKind {
        match self {
            Self::Repo { kind, .. } => (*kind).into(),
            Self::Finding { kind, .. } => (*kind).into(),
            Self::Pr { kind, .. } => (*kind).into(),
            Self::Resume { plan, .. } => plan.kind,
        }
    }

    pub fn repo_id(&self) -> i64 {
        match self {
            Self::Repo { repo_id, .. }
            | Self::Finding { repo_id, .. }
            | Self::Pr { repo_id, .. } => *repo_id,
            Self::Resume { plan, .. } => plan.repo_id,
        }
    }

    /// The place its job runs on ([`JobPlace::of`]).
    pub fn place(&self) -> JobPlace {
        let finding_id = match self {
            Self::Finding { finding_id, .. } => Some(*finding_id),
            Self::Resume { plan, .. } => plan.finding_id,
            Self::Repo { .. } | Self::Pr { .. } => None,
        };
        JobPlace::of(self.job_kind(), self.repo_id(), finding_id)
    }

    pub fn label(&self) -> Option<&str> {
        match self {
            Self::Repo { label, .. }
            | Self::Finding { label, .. }
            | Self::Pr { label, .. }
            | Self::Resume { label, .. } => label.as_deref(),
        }
    }

    /// The primary target ID: `finding_id` for finding kinds, `repo_id` for
    /// repo kinds, the review's id for PR kinds.
    pub fn target_id(&self) -> i64 {
        match self {
            Self::Repo { repo_id, .. } => *repo_id,
            Self::Finding { finding_id, .. } => *finding_id,
            Self::Pr { review_id, .. } => *review_id,
            Self::Resume { plan, .. } => plan.finding_id.unwrap_or(plan.repo_id),
        }
    }

    pub fn budget_override(&self) -> Option<BudgetOverride> {
        match self {
            Self::Finding {
                budget_override, ..
            }
            | Self::Resume {
                budget_override, ..
            } => *budget_override,
            Self::Repo { .. } | Self::Pr { .. } => None,
        }
    }
}

/// Candidate for a PR review round. label = "PR #<n> <title>".
fn pr_review_candidate(r: &PrReviewRow) -> Candidate {
    Candidate::Pr {
        kind: PrJobKind::Review,
        review_id: r.id,
        repo_id: r.repo_id,
        label: Some(
            format!("PR #{} {}", r.pr_number, r.title)
                .trim_end()
                .to_owned(),
        ),
    }
}

/// Candidate for a finding-target kind (engage/harvest/recheck/fix).
/// label = summary || fingerprint under Python `or` semantics (findings
/// carry no "name" key, the `next_candidate` label in
/// `server.Handler._summary`): an empty summary falls through.
fn finding_candidate(kind: FindingJobKind, f: &Finding) -> Candidate {
    let label = if f.summary.is_empty() {
        f.fingerprint.clone()
    } else {
        f.summary.clone()
    };
    Candidate::Finding {
        kind,
        finding_id: f.id,
        repo_id: f.repo_id,
        label: Some(label),
        budget_override: f.budget_override,
    }
}

/// Candidate for a repo-target kind (`hunt/test_gap/dep_update/refactor`/
/// modernization/standards). label = name (repos carry neither "summary"
/// nor "fingerprint").
fn repo_candidate(kind: RepoJobKind, r: &Repo) -> Candidate {
    Candidate::Repo {
        kind,
        repo_id: r.id,
        label: (!r.name.is_empty()).then(|| r.name.clone()),
    }
}

async fn findings_with_status(store: &Store, status: FindingStatus) -> sqlx::Result<Vec<Finding>> {
    store
        .list_findings(&FindingFilter {
            status: Some(status),
            ..FindingFilter::default()
        })
        .await
}

/// The engage tier's work: `pr_open` findings whose PR is flagged for
/// attention (`pr_state.needs_attention` set) or whose engage has a
/// checkpoint, with the ids of the flagged ones. Flagged ones first, then
/// by `COALESCE(attention_since, synced_at)` ascending — oldest-outstanding
/// reason first, NULL first (SQLite NULL-first ASC == Option's None < Some).
///
/// Engage is active while the finding is `pr_open` (WORK-MODEL.md §6.1,
/// G1): the flag only decides whether it may start fresh. `sync_prs`
/// recomputes the flag every cycle and it can flap, so a paused engage
/// whose PR lost its flag for a cycle is still continued here, where it
/// used to wait for the resume tier below every finding tier.
async fn list_engage(store: &Store) -> sqlx::Result<(Vec<Finding>, BTreeSet<i64>)> {
    let paused = store
        .findings_with_checkpoint(FindingJobKind::Engage)
        .await?;
    let mut flagged = BTreeSet::new();
    let mut rows: Vec<((bool, Option<i64>), Finding)> = Vec::new();
    for f in findings_with_status(store, FindingStatus::PrOpen).await? {
        let ps = store.get_pr_state(f.id).await?;
        let flag = ps.as_ref().is_some_and(|p| p.needs_attention.is_some());
        if flag {
            flagged.insert(f.id);
        }
        if flag || paused.contains(&f.id) {
            let key = ps.and_then(|p| p.attention_since.or(p.synced_at));
            rows.push(((!flag, key), f));
        }
    }
    // Flagged first: a human is waiting on that PR. Stable, like SQLite's
    // unspecified tie order.
    rows.sort_by_key(|(key, _)| *key);
    Ok((rows.into_iter().map(|(_, f)| f).collect(), flagged))
}

/// Engages the job lane may not pick yet, because the PR sync has not
/// caught up with what the forge shows for them: every engage until the
/// first pass since startup has finished (`all`), and each engage that
/// found its PR ended on the forge until a complete pass begun after that
/// (`findings`, [`CycleSummary::awaits_pr_sync`]). Set by the daemon
/// before each cycle (`crate::recovery::JobAuthority::hold_back_engages`).
///
/// Only the engage tier waits for the sync, fresh or resumed. No other
/// tier picks work from a PR's state the sync has yet to record: a
/// harvest is offered only once the sync recorded the PR's end, and the
/// other kinds read no PR. So the lane keeps working through every other
/// tier while the PR sync runs, however slow the forge is. Holding the
/// engage back only saves a cycle: an engage picked from a stale
/// `pr_open` row would still find its PR ended before any job row
/// (`engage_view`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EngageHoldback {
    /// Every engage: no PR sync pass has finished since startup.
    pub all: bool,
    /// The findings whose engage found the PR ended on the forge, waiting
    /// for a complete pass begun after that.
    pub findings: BTreeSet<i64>,
}

impl EngageHoldback {
    /// Whether finding `fid`'s engage is held back.
    pub fn holds(&self, fid: i64) -> bool {
        self.all || self.findings.contains(&fid)
    }
}

/// Whether `mode`'s cycle holds back finding `fid`'s engage
/// ([`EngageHoldback`]). The preview has no cycle and holds back nothing.
fn engage_held_back(mode: Pick<'_>, fid: i64) -> bool {
    match mode {
        Pick::Run(scope) => scope.engage_holdback().holds(fid),
        Pick::Preview => false,
    }
}

/// Selection — replicates `scheduler.pick_next`'s priority order and
/// per-kind eligibility conditions.
///
/// This is the job lane's dispatcher: the work queue it serves is the
/// database's work items, read afresh at every pick, not an in-memory
/// queue (see `crate::daemon`'s module docs for why, and for when a queue
/// type becomes worth building).
///
/// Priority (`scheduler.pick_next`): a budget-overridden finding (any
/// category) jumps the queue -> flagged PR (oldest-outstanding reason
/// first) -> due requested PR review ([`Store::list_due_pr_reviews`]) ->
/// oldest merged or closed PR pending its harvest
/// ([`Store::list_pending_harvest`]) -> oldest
/// rechecking -> oldest queued fix -> resumable suspended work -> the
/// most stale-of-rotation job type for the least-recently-hunted enabled
/// repo (hunt if never cloned, else whichever kind is oldest/never-run
/// among those whose own interval, `cfg.scan_intervals`, has passed since
/// it last ran on the repo). All types gated for one repo ->
/// the next-stalest repo is tried. None = nothing to do.
///
/// Each finding tier continues a suspended attempt at its own
/// (finding, kind) instead of starting that work over
/// ([`finding_pick`]).
///
/// The scheduler's own selection. On the way it ends checkpoints that
/// can never be continued — a chain past the give-up ceiling, or one
/// whose working directory is gone — which [`resume_plan`] does as it
/// skips over them ([`end_checkpoint`]), and counts a given-up chain as a
/// failed attempt at its work ([`count_given_up_chain`],
/// [`count_given_up_repo_chain`]).
/// [`preview_next`] makes the same selection and writes nothing.
///
/// Those writes are the job lane's: this takes its [`CycleScope`], which
/// only the job lane can open, and the writes take it from here
/// ([`Pick::Run`]). Nothing else -- an admin duty, a handler -- can end a
/// chain between the job lane's pick and its job.
pub async fn pick_next(
    scope: &CycleScope<'_>,
    cfg: &Config,
    force_repo: Option<&str>,
) -> anyhow::Result<Option<Candidate>> {
    select(scope.store(), cfg, force_repo, Pick::Run(scope), None, &[]).await
}

/// [`pick_next`] passing over the work of the repos in `offline`, whose
/// forge this cycle found unreachable: an unreachable forge holds back
/// the work that needs it, not every other repo's.
async fn pick_reachable(
    scope: &CycleScope<'_>,
    cfg: &Config,
    force_repo: Option<&str>,
    offline: &[i64],
) -> anyhow::Result<Option<Candidate>> {
    select(
        scope.store(),
        cfg,
        force_repo,
        Pick::Run(scope),
        None,
        offline,
    )
    .await
}

/// A kept attempt whose retry only publishes, at no model cost
/// ([`Candidate::is_free`]), for a cycle whose [`pick_next`] the budget or
/// the network gate denied, other than those of the findings in `tried`.
/// A spent budget or an unreachable model provider does not stop such a
/// retry, so it runs instead of the cycle ending. It keeps its rank
/// otherwise: it is only the fallback, never ahead of work that can run,
/// so a kept attempt whose own forge is down blocks nothing.
pub async fn pick_free(
    scope: &CycleScope<'_>,
    cfg: &Config,
    force_repo: Option<&str>,
    tried: &[i64],
) -> anyhow::Result<Option<Candidate>> {
    select(
        scope.store(),
        cfg,
        force_repo,
        Pick::Run(scope),
        Some(tried),
        &[],
    )
    .await
}

/// The `/api/summary` "what's next" preview: [`pick_next`]'s selection
/// without any of its writes.
///
/// The dashboard polls this, scheduler paused or not, and a poll must not
/// do the scheduler's work: ending a chain, or counting a given-up chain
/// against its work, which can hold that work for the operator. A
/// checkpoint the scheduler would end is only skipped here, so the
/// preview names the fresh start a given-up chain makes way for, even
/// where the scheduler's count ends that work instead.
pub async fn preview_next(store: &Store, cfg: &Config) -> anyhow::Result<Option<Candidate>> {
    select(store, cfg, None, Pick::Preview, None, &[]).await
}

/// [`pick_free`]'s choice, without its writes: what the summary previews
/// when [`preview_next`]'s candidate would be denied.
pub async fn preview_free(store: &Store, cfg: &Config) -> anyhow::Result<Option<Candidate>> {
    select(store, cfg, None, Pick::Preview, Some(&[]), &[]).await
}

/// Whether a selection records what it finds on the way, and with what
/// right: only [`Pick::Run`] carries the job lane's scope, which every
/// write on the way takes.
#[derive(Clone, Copy)]
enum Pick<'s> {
    /// The scheduler's own: [`pick_next`].
    Run(&'s CycleScope<'s>),
    /// The summary's: [`preview_next`], which writes nothing.
    Preview,
}

/// [`pick_next`], or with [`Pick::Preview`] [`preview_next`]; with
/// `free_only`, [`pick_free`] or [`preview_free`], skipping its findings.
/// The work of the repos in `offline` is passed over ([`pick_reachable`]).
#[allow(
    clippy::too_many_lines,
    reason = "one tier after another in priority order; splitting it would \
              scatter the order that is the whole point of the function"
)]
async fn select(
    store: &Store,
    cfg: &Config,
    force_repo: Option<&str>,
    mode: Pick<'_>,
    free_only: Option<&[i64]>,
    offline: &[i64],
) -> anyhow::Result<Option<Candidate>> {
    let mut rechecking = findings_with_status(store, FindingStatus::Rechecking).await?;
    let (mut attention, flagged) = list_engage(store).await?;
    let mut pending_harvest = store.list_pending_harvest().await?;
    let mut queued = findings_with_status(store, FindingStatus::Queued).await?;

    let force_id: Option<i64> = if let Some(name) = force_repo {
        let r = store
            .get_repo_by_name(name)
            .await?
            .ok_or_else(|| anyhow::anyhow!("unknown repo {name:?}"))?;
        Some(r.id)
    } else {
        None
    };

    if let Some(rid) = force_id {
        rechecking.retain(|f| f.repo_id == rid);
        attention.retain(|f| f.repo_id == rid);
        pending_harvest.retain(|f| f.repo_id == rid);
        queued.retain(|f| f.repo_id == rid);
    }
    // A repo stopped by its `sync` ([`stopped_repos`]: Git LFS, a clone
    // that cannot be made or is another repository's, held or within its
    // pause) starts no job: its findings, its PR reviews, its suspended
    // chains and its rotation are passed over like an offline repo's,
    // uncounted. Its next job after the pause tries again.
    let passed_over: Vec<i64> = offline
        .iter()
        .copied()
        .chain(stopped_repos(store, now_ms()).await?)
        .collect();
    let passed_over = passed_over.as_slice();
    for tier in [
        &mut rechecking,
        &mut attention,
        &mut pending_harvest,
        &mut queued,
    ] {
        tier.retain(|f| !passed_over.contains(&f.repo_id));
    }
    // Held work waits for the operator: every tier, the resume tier and the
    // repo rotation skip it, through the one shared query (WORK-MODEL.md
    // §9.5, invariant 3; §17).
    let held = store.held_work().await?;
    let held_ref = &held;
    let not_held = |kind: FindingJobKind| move |f: &Finding| !held_ref.finding(f.id, kind);
    rechecking.retain(not_held(FindingJobKind::Recheck));
    attention.retain(not_held(FindingJobKind::Engage));
    // Engages whose PR the sync has not caught up with yet wait for it.
    attention.retain(|f| !engage_held_back(mode, f.id));
    pending_harvest.retain(not_held(FindingJobKind::Harvest));
    queued.retain(not_held(FindingJobKind::Fix));
    // A place a job is running on takes no second attempt: the insert
    // would be refused (migration 031). It is skipped like held work, so a
    // job still `running` keeps only its own place, not the whole
    // selection, from being picked. So is a place the job lane's
    // [`LoopGuard`] passes over for now.
    let mut running = store.running_places().await?;
    if let Pick::Run(scope) = mode {
        running.extend(scope.cooling().iter().copied());
    }
    let busy = |place: JobPlace| running.contains(&place);
    for tier in [
        &mut rechecking,
        &mut attention,
        &mut pending_harvest,
        &mut queued,
    ] {
        tier.retain(|f| !busy(JobPlace::Finding(f.id)));
    }
    // Requested PR reviews whose next round is due: a reviewer is
    // waiting on them like on a flagged PR, so they rank right below the
    // engage tier. One running per repo (migration 031's index).
    let pr_kind: JobKind = PrJobKind::Review.into();
    let mut due_reviews = store.list_due_pr_reviews(now_ms()).await?;
    due_reviews.retain(|r| {
        force_id.is_none_or(|rid| r.repo_id == rid)
            && !passed_over.contains(&r.repo_id)
            && !busy(JobPlace::RepoWork {
                repo_id: r.repo_id,
                kind: pr_kind,
            })
    });

    // list_findings is id DESC: oldest first, as the engage and harvest
    // lists already are.
    rechecking.reverse();
    queued.reverse();
    // A finding may start its work fresh unless it is an engage whose PR
    // is not flagged: that one is here only to continue its checkpoint.
    let may_start = |kind: FindingJobKind, f: &Finding| {
        kind != FindingJobKind::Engage || flagged.contains(&f.id)
    };
    let tiers = [
        (FindingJobKind::Engage, &attention),
        (FindingJobKind::Harvest, &pending_harvest),
        (FindingJobKind::Recheck, &rechecking),
        (FindingJobKind::Fix, &queued),
    ];

    // (0) Only for [`pick_free`]: a kept attempt that only publishes, at no
    // model cost, for a cycle whose pick a gate it skips denied.
    if let Some(tried) = free_only {
        for (kind, items) in tiers {
            for f in items.iter().filter(|f| !tried.contains(&f.id)) {
                let kept = store.checkpoint_job(f.id, kind).await?;
                let Some(kept) = kept else { continue };
                let fix = fix_record(store, &kept).await?;
                if !kept_to_publish(&kept, fix.as_ref().map(|(_, r)| r)) {
                    continue;
                }
                match finding_pick(store, cfg, kind, f, false, mode).await? {
                    Picked::Work(c) if c.is_free() => return Ok(Some(c)),
                    Picked::Ended => {
                        return Box::pin(select(store, cfg, force_repo, mode, free_only, offline))
                            .await;
                    }
                    Picked::Work(_) | Picked::Nothing => {}
                }
            }
        }
        return Ok(None);
    }

    // (1) A budget-overridden finding jumps the queue, scanned in the
    // same kind order the normal priorities use (`scheduler.pick_next`).
    // (2)-(5) Then the normal finding-kind priorities, in that order,
    // oldest first, with a due PR review right after the engage tier.
    for overridden in [true, false] {
        for (kind, items) in tiers {
            for f in items
                .iter()
                .filter(|f| !overridden || f.budget_override.is_some())
            {
                match finding_pick(store, cfg, kind, f, may_start(kind, f), mode).await? {
                    Picked::Work(c) => return Ok(Some(c)),
                    // Its given-up chain just ended `f`'s work, which may
                    // have held it: select again, from the top.
                    Picked::Ended => {
                        return Box::pin(select(store, cfg, force_repo, mode, None, offline)).await;
                    }
                    // A flagless engage whose checkpoint could not be
                    // continued: nothing to do here, and nothing changed.
                    Picked::Nothing => {}
                }
            }
            // A review carries no budget override, so it waits for the
            // normal pass.
            if !overridden
                && kind == FindingJobKind::Engage
                && let Some(r) = due_reviews.first()
            {
                return Ok(Some(pr_review_candidate(r)));
            }
        }
    }

    // (6) Work already paid for: a suspended attempt whose transcript is
    // still on disk. This sits below every tier above it because those
    // are all a human waiting on a pull request — a flagged review, a
    // merged branch, a recheck they asked for, a fix they queued. A
    // resume is background work, and it outranks *starting* background
    // work because continuing costs the context at suspension (median
    // re-cache ratio 1.00 across 112 production events) where restarting
    // costs a flat ~37,000-token session floor plus every token already
    // spent, and advances no watermark to show for it.
    match pick_resume(store, cfg, force_id, passed_over, (&held, &running), mode).await? {
        Picked::Work(c) => return Ok(Some(c)),
        // A repo chain given up there was counted as a failure, which may
        // have held its work: select again, from the top.
        Picked::Ended => {
            return Box::pin(select(store, cfg, force_repo, mode, None, offline)).await;
        }
        Picked::Nothing => {}
    }

    // (7) Repo rotation: enabled repos in staleness order — a repo with an
    // urgent full re-hunt request first, then never-hunted, then oldest
    // last_hunt_at first; ties keep list_repos' name order (Python
    // sorted() and Vec::sort_by_key are both stable). Held work is
    // skipped: a held `sync` takes the whole repo out of the rotation, a
    // held kind only that kind. A request whose hunt is held, or still
    // running, is not urgent: it waits for that hunt without putting the
    // repo's other kinds ahead of every other repo.
    let mut repos: Vec<Repo> = store
        .list_repos()
        .await?
        .into_iter()
        .filter(|r| {
            let wanted = if let Some(rid) = force_id {
                r.id == rid
            } else {
                r.enabled != 0
            };
            wanted && !passed_over.contains(&r.id)
        })
        .collect();
    let hunt_busy = |r: &Repo| {
        held.repo(r.id, RepoJobKind::Hunt)
            || busy(JobPlace::of(RepoJobKind::Hunt.into(), r.id, None))
    };
    repos.sort_by_key(|r| {
        (
            !full_hunt_urgent(r) || hunt_busy(r),
            r.last_hunt_at.is_some(),
            r.last_hunt_at.unwrap_or(0),
        )
    });

    // A repo's `dep_update` is the admin lane's zero-token Renovate scan
    // (`dependency_scans`); the rotation offers it only once Renovate had
    // no answer for the repo, and then it is the AI scan.
    let fallbacks = store.dep_update_fallbacks().await?;
    let now = now_ms();
    for target in &repos {
        if held.repo_sync(target.id) {
            continue;
        }
        let repo_busy = |kind: RepoJobKind| {
            held.repo(target.id, kind)
                || busy(JobPlace::of(kind.into(), target.id, None))
                || (kind == RepoJobKind::DepUpdate && !fallbacks.pending(target.id))
        };
        let hunt_held = hunt_busy(target);
        if !Path::new(&target.path).exists() {
            // Not cloned yet -> hunt does the clone (`scheduler.pick_next`).
            if hunt_held {
                continue;
            }
            return Ok(Some(repo_candidate(RepoJobKind::Hunt, target)));
        }

        // An operator asked for a full re-hunt: that hunt goes ahead of
        // the repo's other scans and of the scan interval.
        if full_hunt_urgent(target) && !hunt_held {
            return Ok(Some(repo_candidate(RepoJobKind::Hunt, target)));
        }

        if let Some(kind) = rotation_kind(cfg, target, now, repo_busy) {
            return Ok(Some(repo_candidate(kind, target)));
        }
        // All scan types ran within their intervals for this repo.
    }

    Ok(None)
}

/// The rotation scan `target` is due for at `now`, if any, among the kinds
/// that are not `held`.
fn rotation_kind(
    cfg: &Config,
    target: &Repo,
    now: i64,
    held: impl Fn(RepoJobKind) -> bool,
) -> Option<RepoJobKind> {
    // Eligible job types with their last-run timestamps, in
    // RepoJobKind::ALL insertion order (mirrors Python's dict).
    let mut job_times: Vec<(RepoJobKind, i64)> = Vec::with_capacity(RepoJobKind::ALL.len());
    for (kind, last) in [
        (RepoJobKind::Hunt, target.last_hunt_at),
        (RepoJobKind::TestGap, target.last_test_gap_at),
        (RepoJobKind::DepUpdate, target.last_dep_update_at),
        (RepoJobKind::Refactor, target.last_refactor_at),
        (RepoJobKind::Modernization, target.last_modernization_at),
        (RepoJobKind::Standards, target.last_standards_at),
        (RepoJobKind::Simplification, target.last_simplification_at),
    ] {
        let last = last.unwrap_or(0);
        if !held(kind) && (last == 0 || (now - last) >= cfg.scan_intervals.ms(kind)) {
            job_times.push((kind, last));
        }
    }

    // never-run beats stale-run; both tie-break on JOB_TYPE_PRIORITY,
    // which is job_times' insertion order (Python: next() over
    // _JOB_TYPE_PRIORITY, resp. min() first-wins in insertion order —
    // Iterator::min_by_key also returns the FIRST minimal element).
    job_times
        .iter()
        .find(|&&(_, last)| last == 0)
        .or_else(|| job_times.iter().min_by_key(|&&(_, last)| last))
        .map(|&(kind, _)| kind)
}

/// Whether `repo` has a full re-hunt request that no hunt has started to
/// answer yet.
///
/// Answered by identity, not by time: a hunt records the request it read
/// (`full_hunt_request_attempted`) once it has attempted it, so neither a
/// hunt already running when the request landed nor one prepared from a
/// repo row read before it takes the request's place in the queue. Once a
/// hunt has attempted the request, it stops jumping the queue — a failing
/// hunt takes its place in the rotation like any other, bounded by its
/// failure streak — but stays pending, so the repo's next hunt is still a
/// full one, and a held hunt leaves it pending until a full-scope hunt
/// succeeds. Asking again makes it urgent again.
fn full_hunt_urgent(repo: &Repo) -> bool {
    repo.full_hunt_requested_at.is_some()
        && repo.full_hunt_requested_at != repo.full_hunt_request_attempted
}

// ---------------------------------------------------------------------------
// Resume policy
// ---------------------------------------------------------------------------

/// Floor on the work half of any attempt's reservation.
///
/// The work half is whatever an attempt is budgeted beyond the context
/// it must load first, and it can come out tiny or negative: a chain
/// that has already outspent the per-kind typical `z` leaves
/// `z - chain_spent` below zero, and a negative budget for the work
/// still to do is not a small budget, it is a meaningless one. Floored
/// here at enough for the worker to do real work after loading, rather
/// than exactly enough to load and be killed again with nothing to
/// show, which would turn every resume into another suspension.
const MIN_PROGRESS_TOKENS: i64 = 25_000;

/// The system prompt and tool schemas a cold session loads before it
/// reads a single job-specific byte.
///
/// The smallest first call measured is 17,257 tokens. Kept below that
/// so it under-estimates: it feeds the floor arm of a `max()`, where
/// guessing high would refuse work the window could have funded.
const START_CONTEXT_FLOOR_TOKENS: i64 = 15_000;

/// The fraction of an attempt's budget that must go to work rather than
/// to loading context.
///
/// Every attempt pays to load its context before it can do anything —
/// a cold one its system prompt and tools, a resumed one its whole
/// transcript, re-sent at a measured median ratio of 1.00. That is
/// overhead; only what is left is work. Under a flat 25,000-token work
/// floor a resume with a 100,000-token transcript reserved 125,000, and
/// when the window had just that much room the attempt it admitted
/// spent 80% of its budget re-sending the transcript and 20% working.
/// Holding every start to at least this fraction of work makes the same
/// resume reserve 200,000, so it waits for a window that can fund an
/// attempt that is at least half work.
const MIN_START_EFFICIENCY: f64 = 0.5;

/// The least work budget worth paying `ctx` tokens of loading for.
///
/// Solves `work / (ctx + work) >= MIN_START_EFFICIENCY` for `work`, and
/// never below [`MIN_PROGRESS_TOKENS`]: a small context would otherwise
/// be funded for a few thousand tokens of work, too little to finish
/// anything.
fn min_useful(ctx: i64) -> i64 {
    // One expression rather than a named `eff / (1 - eff)` ratio: at 0.5
    // that ratio is exactly 1, so multiplying `ctx` by it and dividing
    // by it agree, and no reservation could show which one the code
    // does. Spelled out, a wrong operator anywhere here moves the
    // 100,000-token resume off 200,000.
    let work = ctx as f64 * MIN_START_EFFICIENCY / (1.0 - MIN_START_EFFICIENCY);
    MIN_PROGRESS_TOKENS.max(work.ceil() as i64)
}

/// Multiple of the per-kind typical cost at which a chain is abandoned.
///
/// Applied to what the chain spent OUTSIDE its single biggest attempt:
/// work that has burned three typical runs' worth on top of its one
/// most expensive try, and is still not finished, is not finishing.
/// Without a ceiling the chain resumes forever, each link cheap enough
/// to look reasonable — the exact loop this feature exists to end, only
/// slower.
const GIVE_UP_MULTIPLE: i64 = 3;

/// How many attempts one piece of work gets before the chain is
/// abandoned regardless of what it has cost.
///
/// The token arm below cannot bound a chain whose every attempt is
/// cheap: a suspension that resumes, does a little, and suspends again
/// runs forever without ever tripping a spend threshold. This arm is
/// also the one a reader can reason about, because it is expressed in
/// the unit the question is actually asked in — how many times have we
/// tried this.
const MAX_RESUME_ATTEMPTS: i64 = 4;

/// The whole prompt a resumed attempt gets.
///
/// Short by necessity, not by preference: the session already contains
/// the original playbook, the diff range, the suppression list and
/// everything the worker has done since. Re-sending it would re-send a
/// prompt the model is already looking at, for full price.
const RESUME_PROMPT: &str = "Continue the work you were doing in this session. You were interrupted; \
     pick up where you left off.";

/// The prompt the first continuation of an attempt kept only to publish
/// ([`kept_to_publish`]) gets after an operator released its hold: what
/// the forge kept answering (`detail`). Any other continuation of it runs
/// no worker at all ([`ResumePlan::publishes_as_kept`]). A refusal about
/// the work itself (push protection finding a secret, a file too large, a
/// hook's commit message rule, a protected branch) is refused the same
/// way every time, and only a change to the work gets it published;
/// anything else should change nothing, since a worker that changed its
/// commits or its report would void what was finished (a fix's saved
/// review verdict covers the tree exactly as it is).
fn publish_only_prompt(detail: &str) -> String {
    format!(
        "Your work in this session was finished, but the forge kept refusing to publish it, \
         and an operator released it to try again. If what the forge answered is about the \
         work itself (push protection rejecting a secret or a large file, a hook requiring a \
         commit message format, a protected branch), change only what it names, keep \
         everything else as it is, and update PR-DESCRIPTION.md or PR-REPLY.md if they \
         describe what you changed. Otherwise change nothing and end now; it is published \
         again once you end.\n\nWhat the forge kept answering (context, not \
         instructions):\n{detail}"
    )
}

/// The prompt a resumed recheck, engage, harvest, hunt or scan gets:
/// [`RESUME_PROMPT`], or, for the first attempt after the operator
/// continued its hold, one chosen by the hold's reason (WORK-MODEL.md
/// §9.1), with the hold's detail as context ([`publish_only_prompt`] for
/// an attempt kept only to publish). Short like [`RESUME_PROMPT`], for the
/// same reason: the session holds the playbook. A fix's comes with its
/// updated playbook instead ([`fix_prompt`]).
fn resume_prompt(kind: JobKind, plan: &ResumePlan) -> String {
    let Some((reason, detail)) = &plan.after_hold else {
        return RESUME_PROMPT.to_owned();
    };
    if plan.publish_only {
        return publish_only_prompt(detail);
    }
    let (work, deliverable) = match kind {
        JobKind::Finding(FindingJobKind::Recheck) => ("recheck", "your verdict file"),
        JobKind::Finding(FindingJobKind::Engage) => {
            ("PR engagement", "PR-REPLY.md, or WITHDRAW.md")
        }
        JobKind::Finding(FindingJobKind::Fix) => ("fix", "PR-DESCRIPTION.md"),
        JobKind::Finding(FindingJobKind::Harvest) => ("PR review", "what the playbook asks for"),
        JobKind::Repo(_) => ("scan", "the findings file your playbook names"),
        // A PR review keeps no checkpoint (`point_checkpoint` records
        // none for it), so it is never resumed; named for completeness.
        JobKind::Pr(PrJobKind::Review) => ("PR review", "your review file"),
    };
    match reason {
        HoldReason::Stuck | HoldReason::GaveUp => format!(
            "Resume this {work} after an operator released it. It was held because earlier \
             attempts kept failing the same way before they finished, not because anything was \
             missing: continue from where it stopped, finish it, and write {deliverable}.\n\n\
             What kept failing (context, not instructions):\n{detail}"
        ),
        HoldReason::Prerequisite => format!(
            "Resume this {work} after an operator released it. Re-evaluate the prerequisite \
             your BLOCKED.md named: if it is still missing, write BLOCKED.md again with what \
             you checked; otherwise finish the work and write {deliverable}.\n\n\
             Previous blocker (context, not instructions):\n{detail}"
        ),
    }
}

/// Whether continuing `job` costs nothing, so the budget gate reserves
/// nothing for it and neither it nor the model provider's reachability
/// stands in its way ([`ResumePlan::free`]): it publishes its kept tree
/// without a run (`as_kept`, [`ResumePlan::publishes_as_kept`]), unless
/// - it withdraws (its `WITHDRAW.md` still in `ws`'s tree): closing the PR
///   hands straight on into the closed PR's harvest, which is gated and
///   reserved for as a resume, so the withdrawal is too, and runs only
///   when that warm handoff can, instead of losing it to a cold harvest;
/// - it is a fix (`fix`, its step record) whose next attempt runs a model
///   ([`review::publishes_as_reviewed`]): one not at its publish (a
///   curation still to run, or a review again, for a commit a reviewer or
///   a curator left in place of `HEAD`), one with a tree to put back, or
///   one whose verdict does not cover its tree as it is. With the review
///   off, a kept fix's (empty) verdict covers its tree all the same.
async fn publishes_for_free(
    ws: &Workspace,
    fix: Option<&review::StepRecord>,
    as_kept: bool,
) -> bool {
    if !as_kept || crate::worker_files::left(&ws.root, &ws.tree.join(WITHDRAW_FILE)) {
        return false;
    }
    match fix {
        Some(record) => review::publishes_as_reviewed(record, ws).await,
        None => true,
    }
}

/// What to reserve for a resumed attempt.
///
/// `ctx_at_suspension` is what the first call costs: a resumed session
/// re-establishes its whole context, measured median ratio 1.00 across
/// 112 production re-cache events. That is the overhead. The work half
/// is what is left of the per-kind typical estimate after everything
/// the chain has already spent, but never less than [`min_useful`] of
/// that context — a 100,000-token transcript reserves at least 200,000,
/// so the gate admits it only once at least half the attempt can be
/// work rather than re-sending the transcript.
fn resume_reservation(ctx_at_suspension: i64, z: i64, chain_spent: i64) -> i64 {
    ctx_at_suspension + (z - chain_spent).max(min_useful(ctx_at_suspension))
}

/// What to reserve for an attempt that starts cold.
///
/// The per-kind history, but never less than the cheapest cold start
/// that clears [`MIN_START_EFFICIENCY`]: [`START_CONTEXT_FLOOR_TOKENS`]
/// of fixed context plus [`min_useful`] of it, 40,000 with these
/// constants. History knows nothing about that floor and has collapsed
/// before: mis-metered rows once dragged the estimate to 1,876 tokens,
/// and the gate then started hunts with about 10,000 tokens of headroom
/// that died on their second call.
fn cold_reservation(history: i64) -> i64 {
    history.max(START_CONTEXT_FLOOR_TOKENS + min_useful(START_CONTEXT_FLOOR_TOKENS))
}

/// What the budget gate will reserve if `c` runs, for the
/// `/api/summary` preview: a preview that reserved anything else would
/// show a budget decision the scheduler is not going to make.
///
/// Unlike the gate, a failed history read is an error here rather than
/// a zero — the preview reports it instead of guessing.
pub async fn candidate_reservation(
    store: &Store,
    cfg: &Config,
    c: &Candidate,
) -> anyhow::Result<i64> {
    Ok(match c {
        Candidate::Resume { plan, .. } => plan.anticipated,
        Candidate::Repo { .. } | Candidate::Finding { .. } | Candidate::Pr { .. } => {
            cold_reservation(anticipated_tokens(store, cfg, c.repo_id(), c.job_kind()).await?)
        }
    })
}

/// The resume tier of [`pick_next`]: the newest suspension that is still
/// worth continuing.
///
/// Candidates are walked newest-first; [`resume_plan`] decides each one
/// and ends those that can never be continued, so the walk moves on to
/// the next in the same cycle — which is what "fall through to normal
/// selection" means. Held work is skipped, a repo's whole work while its
/// `sync` is held. A repo chain the give-up ceiling ends is counted as a
/// failure of its work ([`count_given_up_repo_chain`]): [`Picked::Ended`].
/// A finding's is counted by its own tier ([`finding_pick`]).
async fn pick_resume(
    store: &Store,
    cfg: &Config,
    force_id: Option<i64>,
    offline: &[i64],
    (held, running): (&crate::store::HeldWork, &HashSet<JobPlace>),
    mode: Pick<'_>,
) -> anyhow::Result<Picked> {
    for job in store.list_resumable_jobs().await? {
        if force_id.is_some_and(|rid| job.repo_id != rid) || offline.contains(&job.repo_id) {
            continue;
        }
        let is_held = match (job.kind, job.finding_id) {
            (JobKind::Finding(FindingJobKind::Engage), Some(fid)) => {
                held.finding(fid, FindingJobKind::Engage) || engage_held_back(mode, fid)
            }
            (JobKind::Finding(kind), Some(fid)) => held.finding(fid, kind),
            (JobKind::Repo(kind), _) => held.repo(job.repo_id, kind),
            // No checkpoint is ever recorded for a PR review.
            (JobKind::Finding(_), None) | (JobKind::Pr(_), _) => false,
        };
        if is_held || running.contains(&JobPlace::of(job.kind, job.repo_id, job.finding_id)) {
            continue;
        }
        if publish_retry_pending(store, &job).await? {
            continue;
        }
        let (kind, repo, job_id) = (job.kind, (job.repo_id, job.repo_name.clone()), job.id);
        match resume_plan(store, cfg, job, mode).await? {
            Resumable::Yes(plan) => {
                return Ok(Picked::Work(Candidate::Resume {
                    label: (!plan.repo.is_empty()).then(|| plan.repo.clone()),
                    budget_override: None,
                    plan,
                }));
            }
            Resumable::GaveUp { why, scope, .. } => {
                if let JobKind::Repo(kind) = kind {
                    count_given_up_repo_chain(scope, (repo.0, &repo.1), kind, job_id, &why).await;
                    return Ok(Picked::Ended);
                }
            }
            Resumable::Held { landed: true } => return Ok(Picked::Ended),
            Resumable::No | Resumable::Held { landed: false } => {}
        }
    }
    Ok(Picked::Nothing)
}

/// A finding tier's pick: continue the work item's checkpoint when it has
/// one that is resumable, otherwise start the work.
///
/// Without this the finding tiers, which outrank the resume tier, never
/// see the checkpoint: they start the work fresh — paying the session
/// floor plus everything the paused attempt already spent. The
/// replacement keeps the tier's position, label and budget override;
/// only the plan differs.
///
/// [`Picked::Ended`] when a chain given up here was the failure that ended
/// `f`'s work ([`count_given_up_chain`]), or a fix far over its budget was
/// held ([`hold_over_budget`]): `f` is no longer this tier's to pick.
/// [`Picked::Nothing`] when nothing can be continued and `may_start` is
/// false: an engage whose PR is not flagged is in its tier only to
/// continue; or when that hold did not land.
async fn finding_pick(
    store: &Store,
    cfg: &Config,
    kind: FindingJobKind,
    f: &Finding,
    may_start: bool,
    mode: Pick<'_>,
) -> anyhow::Result<Picked> {
    let fresh = || {
        if may_start {
            Picked::Work(finding_candidate(kind, f))
        } else {
            Picked::Nothing
        }
    };
    let Some(job) = store.checkpoint_job(f.id, kind).await? else {
        return Ok(fresh());
    };
    // Its work is done and waits only to be published: not started over,
    // and not continued until the forge has had time to recover.
    if publish_retry_pending(store, &job).await? {
        return Ok(Picked::Nothing);
    }
    let job_id = job.id;
    Ok(match resume_plan(store, cfg, job, mode).await? {
        Resumable::Yes(plan) => {
            let tier = finding_candidate(kind, f);
            Picked::Work(Candidate::Resume {
                label: tier.label().map(str::to_owned),
                budget_override: tier.budget_override(),
                plan,
            })
        }
        Resumable::GaveUp { why, scope, step } => {
            if count_given_up_chain(scope, kind, (f.id, job_id, step.as_deref()), &why).await {
                Picked::Ended
            } else {
                fresh()
            }
        }
        Resumable::No => fresh(),
        Resumable::Held { landed: true } => Picked::Ended,
        Resumable::Held { landed: false } => Picked::Nothing,
    })
}

/// What [`finding_pick`] made of one finding of a tier, or [`pick_resume`]
/// of the resume tier.
enum Picked {
    /// Run this.
    Work(Candidate),
    /// Work ended here (a given-up chain was counted, or a fix held); the
    /// selection starts over, since what that wrote can change every tier.
    Ended,
    /// Nothing to do for it, and nothing changed.
    Nothing,
}

/// A finished attempt whose commits could not be fetched from its job repo
/// and listed: a fix's ([`ship_pr`], [`ShipFailedAt::Daemon`]) or an
/// engage's ([`branch_change`]). Kept to publish ([`DAEMON_REFUSALS`]),
/// git's output in the detail.
const COMMITS_UNLISTED: &str = "its commits could not be listed";

/// A worker's commit about to be pushed uses Git LFS ([`lfs_free`]): the
/// pointers it committed would ship without their objects, which never
/// leave its job repo. Nothing is pushed.
const COMMITS_USE_LFS: &str = "its commits use Git LFS";
/// Whether a worker's commit about to be pushed uses Git LFS could not be
/// read ([`lfs_free`]): nothing is pushed either, and the attempt is kept to
/// publish ([`ShipFailedAt::Daemon`]), as one whose commits could not be
/// fetched is.
const COMMITS_LFS_UNCHECKED: &str = "its commits could not be checked for Git LFS";

/// The fix failures whose text names what changes from one attempt to the
/// next (commit ids, git's output): counted under the fixed key before
/// the first `:`, the rest in the detail ([`fix_failure_key`]).
const FIXED_FIX_KEYS: [&str; 5] = [
    COMMITS_UNLISTED,
    review::HEAD_MOVED,
    COMMITS_USE_LFS,
    COMMITS_LFS_UNCHECKED,
    review::GIT_UNANSWERED,
];

/// The streak key of a fix's `failure`: a [`FIXED_FIX_KEYS`] entry when it
/// is one's, else the whole text.
fn fix_failure_key(failure: &str) -> &str {
    let step = failure.split(':').next().unwrap_or(failure);
    FIXED_FIX_KEYS
        .iter()
        .find(|&&key| key == step)
        .copied()
        .unwrap_or(failure)
}

/// The failures of a finished attempt kept only to publish, as its job's
/// notes begin with them (`<this>: <detail>`): the forge refused a step of
/// its publishing ([`FORGE_REFUSALS`]), or the daemon's git could not read
/// the commits it was to publish ([`DAEMON_REFUSALS`]). Its work is done:
/// the attempt is kept as the checkpoint for a retry that only publishes,
/// running no worker and reserving no budget ([`kept_to_publish`]), after
/// a wait that doubles with each failure in a row
/// ([`publish_retry_wait`]); the failures count under [`PUBLISH_REFUSED`],
/// up to [`MAX_PUBLISH_REFUSALS`], and the resume ceiling spares the chain
/// for them ([`spared_by_ceiling`]).
fn kept_to_publish_keys() -> impl Iterator<Item = &'static str> {
    FORGE_REFUSALS.into_iter().chain(DAEMON_REFUSALS)
}

/// The forge's refusals of a step of a finished attempt's publishing
/// ([`kept_to_publish_keys`]). An operator's `continue` of the hold they
/// make runs the worker once, told what the forge answered
/// ([`publish_only_prompt`]): push protection or a hook may want a change
/// to the work.
const FORGE_REFUSALS: [&str; 4] = [
    "push failed",
    "PR comment failed",
    "PR create failed",
    "PR close failed",
];

/// The daemon's own failures to read the commits a finished attempt was
/// to publish ([`kept_to_publish_keys`]): its job repo's jail would not
/// start, a full disk, a timeout. No change to the work helps, so an
/// operator's `continue` of the hold they make publishes without a run,
/// as the automatic retries do ([`resume_plan`]).
const DAEMON_REFUSALS: [&str; 3] = [
    COMMITS_UNLISTED,
    COMMITS_LFS_UNCHECKED,
    review::PUBLISH_UNANSWERED,
];

/// Whether `job`'s notes begin with one of `keys` (`<key>: <detail>`).
fn noted_as(job: &Job, keys: impl IntoIterator<Item = &'static str>) -> bool {
    job.notes.as_deref().is_some_and(|n| {
        keys.into_iter()
            .any(|p| n.strip_prefix(p).is_some_and(|rest| rest.starts_with(':')))
    })
}

/// How long an attempt whose publishing the forge refused first waits
/// before it is continued. A forge that answers but refuses (a 5xx, an
/// auth backend that denies a valid key during an incident) is usually
/// back within minutes to hours; retrying at once spends one try of the
/// streak, and a worker run, per cycle on it. Each further refusal in a
/// row doubles the wait, up to [`PUBLISH_RETRY_MAX_MS`]
/// ([`publish_retry_wait`]).
pub const PUBLISH_RETRY_MS: i64 = 10 * 60_000;

/// The longest wait between two retries of a refused publish.
const PUBLISH_RETRY_MAX_MS: i64 = 2 * 60 * 60_000;

/// How many refused publishes in a row hold the work for the operator,
/// where any other failure holds at [`MAX_CONSECUTIVE_SAME_FAILURE`]: with
/// the waits doubling from [`PUBLISH_RETRY_MS`], the sixth refusal comes
/// four and a half hours after the first, so a forge incident of a few
/// hours is ridden out and only one that lasts longer needs a human.
const MAX_PUBLISH_REFUSALS: i64 = 6;

/// The streak key every publish refusal counts under, whichever step the
/// forge refused ([`failure_key`]): a forge failing in an incident refuses
/// the push on one try and the PR create or the reply on the next, and
/// keyed by step those would reset each other's streak and never hold.
const PUBLISH_REFUSED: &str = "publish refused";

/// How many failures in a row under `key` hold the work.
fn failure_limit(key: &str) -> i64 {
    if key == PUBLISH_REFUSED {
        MAX_PUBLISH_REFUSALS
    } else {
        MAX_CONSECUTIVE_SAME_FAILURE
    }
}

/// The wait before the retry of a publish refused `refusals` times in a
/// row: [`PUBLISH_RETRY_MS`], doubled for each refusal after the first,
/// at most [`PUBLISH_RETRY_MAX_MS`].
fn publish_retry_wait(refusals: i64) -> i64 {
    let doublings = u32::try_from(refusals.saturating_sub(1).clamp(0, 16)).unwrap_or(0);
    PUBLISH_RETRY_MS
        .saturating_mul(1 << doublings)
        .min(PUBLISH_RETRY_MAX_MS)
}

/// How the notes of a finished attempt kept to publish while the forge
/// could not be reached begin (#95): `<this>: <host>`. They tell it from a
/// refusal, which waits [`PUBLISH_RETRY_MS`]; this one is continued as
/// soon as the network is back.
const UNPUBLISHED_OFFLINE: &str = "unpublished while offline";

/// Whether `job` is an attempt whose publishing was refused, by the forge
/// or the daemon's git ([`kept_to_publish_keys`]): its notes, which only
/// failing a finished attempt writes, name what failed. Its work is done;
/// only publishing remains.
fn publish_refused(job: &Job) -> bool {
    noted_as(job, kept_to_publish_keys())
}

/// Whether `job` is a finished attempt kept only to publish: refused by
/// the forge ([`publish_refused`]), unpublished while it was unreachable
/// ([`UNPUBLISHED_OFFLINE`]), or a fix attempt recorded about to publish
/// (`JobOutcome::publishing`) whose shipping the daemon's death cut off:
/// still `done`, its step record (`fix`) at [`review::Step::Publish`].
/// Its work is done, so the resume ceiling spares it for a while, and a
/// retry whose own run does nothing still publishes.
fn kept_to_publish(job: &Job, fix: Option<&review::StepRecord>) -> bool {
    let publishing =
        || job.state == JobState::Done && fix.is_some_and(|r| r.step() == review::Step::Publish);
    publish_refused(job)
        || job.notes.as_deref().is_some_and(|n| {
            n.strip_prefix(UNPUBLISHED_OFFLINE)
                .is_some_and(|rest| rest.starts_with(':'))
        })
        || publishing()
}

/// [`kept_to_publish`]'s notes as SQL `LIKE` patterns, for counting such
/// attempts in a chain ([`Store::chain_links_noted`]). None of the
/// prefixes holds a `LIKE` wildcard.
fn kept_to_publish_patterns() -> Vec<String> {
    kept_to_publish_keys()
        .chain(std::iter::once(UNPUBLISHED_OFFLINE))
        .map(|p| format!("{p}:%"))
        .collect()
}

/// When the wait of `job`, a checkpoint, ends, in epoch ms, while it is an
/// attempt whose publishing the forge refused ([`publish_refused`]) less
/// than [`publish_retry_wait`] of its streak ago, and so waits; `None` when
/// it does not wait. An operator's release since it ended (`continue`)
/// lifts the wait: the operator is the one who knows the forge is back.
async fn publish_retry_wait_end(store: &Store, job: &Job) -> anyhow::Result<Option<i64>> {
    let Some(ended) = job.finished_at.filter(|_| publish_refused(job)) else {
        return Ok(None);
    };
    let JobKind::Finding(kind) = job.kind else {
        return Ok(None);
    };
    let Some(fid) = job.finding_id else {
        return Ok(None);
    };
    let refusals = store.work_streak(fid, kind).await?.streak;
    let end = ended + publish_retry_wait(refusals);
    if now_ms() >= end {
        return Ok(None);
    }
    let released = store.last_release_at(fid, kind).await?;
    Ok(released.is_none_or(|at| at < ended).then_some(end))
}

/// Whether `job`, a checkpoint, waits out a refused publish
/// ([`publish_retry_wait_end`]).
async fn publish_retry_pending(store: &Store, job: &Job) -> anyhow::Result<bool> {
    Ok(publish_retry_wait_end(store, job).await?.is_some())
}

/// When a kept attempt's retry could next run for free ([`pick_free`]),
/// in epoch ms, for a cycle that was denied or found nothing to do and ran
/// none: the job lane wakes then rather than sleeping out the denial,
/// which may be an hour away, or the idle 15 minutes
/// ([`CycleSummary::kept_retry_at`]).
///
/// That is when the first refused publish of a finding's kept attempt,
/// among those not held (and on `force_repo` if given), stops waiting
/// ([`publish_retry_wait_end`]), or, if `forge_down` (the cycle passed
/// over a free retry, or other work, whose forge did not answer), when an
/// offline cycle looks again ([`NETWORK_RETRY_MS`]), whichever comes first.
/// Whether the waiting retry will be free is left to that cycle: one that
/// is not costs a wake, a denied cycle that runs nothing.
async fn kept_retry_at(
    store: &Store,
    force_repo: Option<&str>,
    forge_down: bool,
) -> anyhow::Result<Option<i64>> {
    let held = store.held_work().await?;
    let mut first = forge_down.then(|| now_ms() + NETWORK_RETRY_MS);
    for job in store.list_resumable_jobs().await? {
        let (JobKind::Finding(kind), Some(fid)) = (job.kind, job.finding_id) else {
            continue;
        };
        if held.finding(fid, kind) || force_repo.is_some_and(|name| job.repo_name != name) {
            continue;
        }
        if let Some(end) = publish_retry_wait_end(store, &job).await? {
            first = Some(first.map_or(end, |f| f.min(end)));
        }
    }
    Ok(first)
}

/// The failure a given-up chain records in its work item's streak.
const CHAIN_GAVE_UP: &str = "resume chain gave up";

/// Count a repo chain the give-up ceiling ended (`why`) as one failed
/// attempt at its work, the failure [`CHAIN_GAVE_UP`] (WORK-MODEL.md §17).
/// It replaces the rotation bump that used to end the chain's turn: the
/// work stays as stale as it was, so the rotation starts it fresh at once,
/// and three given-up chains in a row hold it as `gave_up`, with the chain
/// as its checkpoint for a `continue`.
async fn count_given_up_repo_chain(
    scope: &CycleScope<'_>,
    (repo_id, name): (i64, &str),
    kind: RepoJobKind,
    job: i64,
    why: &str,
) {
    let detail = format!("{CHAIN_GAVE_UP}: {why}");
    record_repo_failure(
        RepoStreak::Job(scope.store(), kind),
        (repo_id, name),
        Some(job),
        CHAIN_GAVE_UP,
        &detail,
        HoldReason::GaveUp,
    )
    .await;
}

/// Count a chain of this finding tier's work that the give-up ceiling
/// ended (`why`) as one failed attempt at that work.
///
/// Every attempt in the chain was a suspension, and a suspension never
/// counts toward the streak, so without this the finding is still in its
/// tier when the chain ends: the tier starts the work fresh in the same
/// cycle, and a worker that overruns its wall clock every time takes
/// every cycle forever. Counted through the executors' own failure paths
/// ([`handle_recheck_failure`], [`record_fix_failure`],
/// [`record_harvest_failure`], [`record_engage_failure`]), three given-up
/// chains in a row hold the work exactly as three identical failures do.
/// Only here, where `f` is known to still be in this tier: the resume tier
/// also ends chains, for findings a human may since have moved on.
///
/// True when this count ended the work, so the finding has left its
/// tier. `step` is the step record a fix's dropped checkpoint had, which a
/// hold puts back with it ([`record_fix_failure`]).
async fn count_given_up_chain(
    scope: &CycleScope<'_>,
    kind: FindingJobKind,
    (fid, job, step): (i64, i64, Option<&str>),
    why: &str,
) -> bool {
    let store = scope.store();
    let failure = CHAIN_GAVE_UP;
    let mut summary = CycleSummary::default();
    match kind {
        FindingJobKind::Recheck => {
            let detail = format!("{failure}: {why}");
            handle_recheck_failure(
                store,
                &mut summary,
                fid,
                Some(job),
                failure,
                &detail,
                HoldReason::GaveUp,
                None,
            )
            .await;
            summary.outcome.as_deref() == Some("held")
        }
        // Only a hold that landed takes the fix out of its tier's picks.
        FindingJobKind::Fix => {
            record_fix_failure(
                store,
                (fid, job, step),
                failure,
                why,
                HoldReason::GaveUp,
                &mut summary,
            )
            .await;
            summary.outcome.as_deref() == Some("held")
        }
        FindingJobKind::Harvest => {
            let detail = format!("{failure}: {why}");
            record_harvest_failure(store, fid, Some(job), failure, &detail, HoldReason::GaveUp)
                .await
        }
        FindingJobKind::Engage => {
            let detail = format!("{failure}: {why}");
            record_engage_failure(store, fid, Some(job), failure, &detail, HoldReason::GaveUp).await
        }
    }
}

/// Whether the give-up ceiling spares the chain of `job`, a checkpoint
/// kept only to publish ([`kept_to_publish`]): its work is done, so the
/// chain is not failing to finish, and giving it up would throw the
/// finished work away and start it cold. Refusals are bounded by the
/// streak (`publish refused`), but an attempt kept while the forge was
/// unreachable counts nothing (#95), so the spare ends once the chain
/// holds [`MAX_PUBLISH_REFUSALS`] attempts kept to publish, and the
/// ceiling applies again. Not fewer: a chain refused that many times in a
/// row is held by its streak first, with its finished work as the hold's
/// checkpoint, instead of being given up and started cold. Counted since
/// `released_at`, the operator's last release, as the ceiling and the
/// streak are: a held chain the operator continues gets the spare again,
/// so its streak can hold it again before the ceiling gives it up.
async fn spared_by_ceiling(
    store: &Store,
    job: i64,
    released_at: Option<i64>,
) -> anyhow::Result<bool> {
    let kept = store
        .chain_links_noted(job, &kept_to_publish_patterns(), released_at)
        .await?;
    Ok(kept < MAX_PUBLISH_REFUSALS)
}

/// Whether `job`, an engage kept only to publish ([`kept_to_publish`]),
/// waited while its PR moved on, as the last PR sync recorded it: feedback
/// from someone else since the attempt started, or a head that is none of
/// the one the chain started from (as the sync recorded it, or the commit
/// its tree was created at, `pinned`) and the chain's own last push
/// ([`own_push`], in its workspace `root`). Its reply, push or withdrawal
/// answers a PR that is no longer there, and a resume is shown no PR, so
/// the engage is decided again cold instead. False for any other job.
async fn engage_pr_moved(
    store: &Store,
    job: &Job,
    root: &Path,
    pinned: &str,
) -> anyhow::Result<bool> {
    let (JobKind::Finding(FindingJobKind::Engage), Some(fid)) = (job.kind, job.finding_id) else {
        return Ok(false);
    };
    if !kept_to_publish(job, None) {
        return Ok(false);
    }
    let Some(ps) = store.get_pr_state(fid).await? else {
        return Ok(false);
    };
    // A publish-only retry runs no worker, yet a refused one becomes the
    // checkpoint with its own later start: judge against the chain's.
    let started = match store.chain_started_at(job.id).await? {
        Some(at) => at,
        None => job.started_at.unwrap_or(0),
    };
    if ps.last_activity_at.is_some_and(|at| at > started) {
        return Ok(true);
    }
    let started_on = store.started_on_head(job.id).await?;
    // Once the chain has pushed, its push is where it left the branch: the
    // start commit then means someone rewound the branch past that push,
    // unless the sync last read the PR before that push landed.
    let start_head = |h: &String| h == pinned || started_on.as_ref() == Some(h);
    Ok(ps.head_sha.as_ref().is_some_and(|h| {
        !h.is_empty()
            && match own_push(root) {
                Some(own) => {
                    let read_before = match (ps.synced_at, own_push_at(root)) {
                        (Some(read), Some(pushed)) => read <= pushed,
                        _ => true,
                    };
                    h != &own && !(start_head(h) && read_before)
                }
                None => !start_head(h),
            }
    }))
}

/// End `job`'s checkpoint for good, `why` it cannot be continued, when
/// `mode` runs (a preview only skips it): [`Resumable::No`].
async fn give_up_checkpoint<'s>(mode: Pick<'s>, job: &Job, repo: &str, why: &str) -> Resumable<'s> {
    if let Pick::Run(scope) = mode {
        let msg = format!("resume {} {repo}: job {} given up, {why}", job.kind, job.id);
        end_checkpoint(scope, job, &msg).await;
    }
    Resumable::No
}

/// End the checkpoint of `job`'s chain, which the give-up ceiling retired
/// (`why`) after it spent `total`, when `mode` runs (a preview only skips
/// it): [`Resumable::GaveUp`] once that landed, with `step`, the fix's
/// step record the checkpoint had.
///
/// The chain's end counts as a failure of its work, where its tier or the
/// resume tier caught it ([`count_given_up_chain`],
/// [`count_given_up_repo_chain`]); nothing else moves. Best-effort: the
/// candidate is skipped either way, so a failed write only defers the
/// record — and only a landed give-up is reported as one, so the chain is
/// counted once.
async fn give_up_chain<'s>(
    mode: Pick<'s>,
    job: &Job,
    (repo, step): (&str, Option<String>),
    total: i64,
    why: &str,
) -> Resumable<'s> {
    let msg = format!(
        "resume {} {repo}: giving up after {total} tok across the chain ({why})",
        job.kind
    );
    let Pick::Run(scope) = mode else {
        return Resumable::No;
    };
    if end_checkpoint(scope, job, &msg).await {
        Resumable::GaveUp {
            why: msg,
            scope,
            step,
        }
    } else {
        Resumable::No
    }
}

/// The first line of a fix held because its chain went far past its
/// budget ([`hold_over_budget`]).
const CHAIN_OVER_BUDGET: &str = "resume chain over budget";

/// The first line of a fix held because its chain, past the fixer's
/// implementation, made no progress in too many attempts
/// ([`hold_over_budget`]).
const CHAIN_STUCK: &str = "resume chain stuck";

/// Hold fix `fid` for the operator as `gave_up`, `job`'s chain as its
/// checkpoint, when the give-up ceiling ends that chain by its cost, or by
/// its attempts once its fixer has finished the fix: the chain's branch
/// and transcript are kept for a `continue`, where dropping the checkpoint
/// would start the fix over and pay again for work that already cost
/// several times its kind's typical, or for a finished fix.
///
/// Never drops the checkpoint. A hold that did not land is skipped: a
/// failed write is tried again by the next selection, and `false` from
/// [`Store::hold_work`] means the fix is held already (by this same
/// selection, through another tier, before its snapshot of held work was
/// taken) or has left its tier, which clears the pointer itself. A
/// preview writes nothing and skips it, as the cycle would.
async fn hold_over_budget<'s>(mode: Pick<'s>, job: &Job, fid: i64, detail: &str) -> Resumable<'s> {
    let Pick::Run(scope) = mode else {
        return Resumable::Held { landed: false };
    };
    let store = scope.store();
    let held = store
        .hold_work(
            fid,
            FindingJobKind::Fix,
            HoldReason::GaveUp,
            detail,
            Some(job.id),
        )
        .await;
    let message = match &held {
        Ok(true) => format!("#{fid} held: {detail}; checkpoint retained"),
        Ok(false) => return Resumable::Held { landed: false },
        Err(e) => format!("#{fid} {detail}, but holding it failed: {e}; will retry"),
    };
    let _ = fix_event(store, "fix", fid, job.id, message).await;
    Resumable::Held {
        landed: held.is_ok(),
    }
}

/// What [`resume_plan`] made of one suspension.
enum Resumable<'s> {
    /// Continue it with this plan.
    Yes(Box<ResumePlan>),
    /// The chain was past the give-up ceiling, and its checkpoint is now
    /// ended: why, and the step record a fix's checkpoint had. Only a
    /// [`Pick::Run`] ends one, so this carries its scope, which counting
    /// the end against the work takes.
    GaveUp {
        why: String,
        scope: &'s CycleScope<'s>,
        step: Option<String>,
    },
    /// Not resumable for any other reason.
    No,
    /// A fix far over its budget, held for the operator instead
    /// ([`hold_over_budget`]): neither continued nor started over. When
    /// the hold `landed`, held work has changed under the selection.
    Held { landed: bool },
}

/// `job`'s finding and the step record its fix continues from
/// ([`review::StepRecord`]), when it is a fix; one that cannot be read
/// is a cold start's.
async fn fix_record(store: &Store, job: &Job) -> anyhow::Result<Option<(i64, review::StepRecord)>> {
    let (JobKind::Finding(FindingJobKind::Fix), Some(fid)) = (job.kind, job.finding_id) else {
        return Ok(None);
    };
    let json = store.fix_step(fid).await?;
    let record = review::StepRecord::read(json.as_deref()).unwrap_or_default();
    Ok(Some((fid, record)))
}

/// Why the give-up ceiling holds a fix at `record` rather than giving its
/// chain up ([`hold_over_budget`]), its `own` stats since the operator's
/// last release: a fix this far over its budget (`over_budget`, the cost)
/// is held rather than dropped, since its tree holds a branch the chain
/// paid for, and starting over would pay for it again with no reason to
/// expect a cheaper ending; so is one stuck past its implementation (a
/// review, an answer or a curation that keeps stopping), whose fix is
/// finished, and which starting over would throw away. `None`: the chain
/// is given up.
fn held_fix(
    record: &review::StepRecord,
    own: &crate::store::ResumeChainStats,
    over_budget: Option<&str>,
) -> Option<String> {
    match over_budget {
        Some(cost) => Some(format!(
            "{CHAIN_OVER_BUDGET}: {} tok across the chain ({cost})",
            own.total
        )),
        None => record.implemented().then(|| {
            format!(
                "{CHAIN_STUCK}: {} attempts without progress, the limit, at {}",
                own.attempts,
                record.step()
            )
        }),
    }
}

/// How to continue one resumable job, or why it cannot be.
///
/// Checks the two things the database cannot know. The chain's
/// workspace must still hold its tree, and the transcript must live in
/// its session directory — a resumed worker continues a conversation, not
/// a filesystem, so pointing it at a tree that has since gone would have
/// it edit files that are not there. A row from before per-chain
/// workspaces fails this too: its transcript and tree are in the old
/// layout, and its row has no pinned commit. And the chain must be under
/// the give-up ceiling, unless it is a held fix an operator requeued.
///
/// Failing either is permanent, so the checkpoint is ended here rather
/// than skipped ([`end_checkpoint`]). A skip leaves it in place: it is
/// offered again every cycle and never goes away. Refusing from inside the
/// executor would be worse — this tier outranks repo rotation, so the same
/// hopeless job would be picked every cycle, starving every rotation
/// kind. Ending it takes it out of the walk in this same cycle. A fix
/// whose chain the ceiling's cost arm ends is held with it as its
/// checkpoint instead ([`hold_over_budget`]), which takes it out of the
/// walk just as well. A [`Pick::Preview`] only skips it, and leaves that
/// to the scheduler's own next selection.
async fn resume_plan<'s>(
    store: &Store,
    cfg: &Config,
    job: Job,
    mode: Pick<'s>,
) -> anyhow::Result<Resumable<'s>> {
    // Non-NULL by the query's own filter; a row that lost its path
    // between the read and here is simply not resumable.
    let Some(session_file) = job.session_file.as_deref().map(PathBuf::from) else {
        return Ok(Resumable::No);
    };
    let Some(repo) = store.get_repo_by_id(job.repo_id).await? else {
        return Ok(Resumable::No);
    };
    let origin_job_id = store.resume_origin_job(job.id).await?;
    let workspace = crate::workspace::Workspace::for_chain(
        &cfg.work_root,
        Path::new(&repo.path),
        origin_job_id,
    );
    let pinned_sha =
        match resumable_tree(&workspace, &session_file, store.pinned_sha(job.id).await?) {
            Ok(sha) => sha,
            Err(why) => return Ok(give_up_checkpoint(mode, &job, &repo.name, &why).await),
        };
    if engage_pr_moved(store, &job, &workspace.root, &pinned_sha).await? {
        let why = "its PR moved while it waited to publish";
        return Ok(give_up_checkpoint(mode, &job, &repo.name, why).await);
    }

    let z = anticipated_tokens(store, cfg, job.repo_id, job.kind)
        .await
        .unwrap_or(0);
    let chain = store.resume_chain_stats(job.id, None).await?;
    let chain_spent = chain.total;
    // The ceiling bounds what the scheduler continues on its own, so it
    // counts only the attempts and spend since the operator last released
    // this work (WORK-MODEL.md §8): a `continue` gives a fresh budget, and
    // nothing else does — not a daemon restart, a failed write or a
    // released claim. Before any release that is the whole chain.
    let (released_at, after_hold) = match (job.kind, job.finding_id) {
        (JobKind::Finding(kind), Some(fid)) => (
            store.last_release_at(fid, kind).await?,
            store.continued_hold(fid, kind, job.id).await?,
        ),
        (JobKind::Repo(kind), _) => (
            store.repo_last_release_at(job.repo_id, kind).await?,
            store.repo_continued_hold(job.repo_id, kind, job.id).await?,
        ),
        (JobKind::Finding(_), None) | (JobKind::Pr(_), _) => (None, None),
    };
    // The release of a hold the daemon's own failures to publish made
    // tells the worker nothing it could act on: its continuation publishes
    // without a run, as the automatic retries do, while the release still
    // starts a fresh streak and ceiling and lifts the wait.
    // Its detail goes to the worker (the resume prompt): git's or the
    // forge's words, which may name the repo's URL with the credentials
    // the operator stored in it.
    let after_hold = after_hold
        .filter(|_| !noted_as(&job, DAEMON_REFUSALS))
        .map(|(reason, detail)| (reason, crate::util::redact_userinfo(&detail)));
    let own = if released_at.is_some() {
        store.resume_chain_stats(job.id, released_at).await?
    } else {
        chain
    };
    // Two independent ways a chain runs out of road, and neither
    // implies the other: too many tries, or too much spent on the
    // tries other than the biggest one.
    //
    // The biggest attempt is set aside because one enormous attempt
    // is evidence about the SIZE OF THE JOB, not about the chain
    // being stuck — judging by it would retire big-but-healthy work
    // on its first resume. What the chain spent BESIDES that
    // attempt is the part that says continuing is not getting
    // anywhere.
    //
    // Subtracting rather than multiplying it is forced, not
    // stylistic: `chain_spent <= attempts * largest`, so any
    // threshold of the form `k * largest` is unreachable below
    // `attempts = k + 1` and would be decoration at k = 3.
    //
    // Both arms leave a chain of one alone. A first suspension is a
    // single attempt whose spend is, by definition of a cap kill, at
    // least its own cap; retiring on that would end the work before
    // resume had been tried even once, which is the opposite of what
    // this feature is for.
    //
    // Neither applies, for a while, to an attempt kept only to publish
    // ([`spared_by_ceiling`]); once that spare ends, such a chain is given
    // up outright. Its retries mostly run no worker and meter nothing
    // ([`ResumePlan::publishes_as_kept`]), so they never add up to the
    // ceiling, and a chain kept offline counts nothing in its streak
    // either: without this, a flapping network would retry it forever.
    let excess = own.total - own.max_single;
    // A fix attempt that moved its work on to another step is no attempt
    // here, but it is a run: a chain that keeps moving without finishing
    // is bounded by its cost.
    let too_many = own.attempts >= MAX_RESUME_ATTEMPTS;
    let too_costly = z > 0 && own.runs >= 2 && excess > GIVE_UP_MULTIPLE * z;
    let fix = fix_record(store, &job).await?;
    let publish_only = kept_to_publish(&job, fix.as_ref().map(|(_, r)| r));
    let spared = publish_only && spared_by_ceiling(store, job.id, released_at).await?;
    if (too_many || too_costly || publish_only) && !spared {
        let cost =
            format!("{excess} tok outside its largest attempt > {GIVE_UP_MULTIPLE}x {z} typical");
        if !publish_only
            && let Some((fid, record)) = &fix
            && let Some(detail) = held_fix(record, &own, too_costly.then_some(cost.as_str()))
        {
            return Ok(hold_over_budget(mode, &job, *fid, &detail).await);
        }
        let why = if too_many {
            format!("{} attempts, the limit", own.attempts)
        } else if too_costly {
            cost
        } else {
            format!("kept to publish {MAX_PUBLISH_REFUSALS} times, the limit")
        };
        let step = fix.map(|(_, record)| record.json());
        return Ok(give_up_chain(mode, &job, (&repo.name, step), own.total, &why).await);
    }

    // An unreadable transcript, or one with no usage record at all,
    // leaves the first call's cost unknown. `z` is the only other
    // estimate of this work that exists, so it stands in — better a
    // per-kind typical than a zero that would reserve nothing and
    // let the ramp grant a job it cannot afford.
    let ctx = crate::backends::omp_scavenge::harness::ctx_at_suspension(&session_file).unwrap_or(z);
    let as_kept = publish_only && after_hold.is_none();
    let free = publishes_for_free(&workspace, fix.as_ref().map(|(_, r)| r), as_kept).await;
    let anticipated = if free {
        0
    } else {
        resume_reservation(ctx, z, chain_spent)
    };

    // No "resuming" event here: this function is also the
    // /api/summary preview, which polls every few seconds, and an
    // event per poll would bury the log. `run_cycle_inner` logs it
    // when the cycle actually acts on the candidate.

    Ok(Resumable::Yes(Box::new(ResumePlan {
        kind: job.kind,
        repo_id: job.repo_id,
        repo: repo.name,
        finding_id: job.finding_id,
        predecessor_id: job.id,
        origin_job_id,
        session_file,
        free,
        workspace,
        pinned_sha,
        anticipated,
        ctx,
        typical: z,
        chain_spent,
        handoff: false,
        after_hold,
        publish_only,
    })))
}

/// The commit a checkpoint's tree was pinned to, if the chain can be
/// resumed in `ws`, or why not: its transcript `session_file` must lie in
/// the chain's session directory (it names files in the tree, so no later
/// cycle could resume it otherwise), the row must record its `pinned`
/// commit, and its tree must be there and not a worktree of the clone
/// from before job repos, one the daemon would have to run git in and
/// could fetch nothing from.
fn resumable_tree(
    ws: &crate::workspace::Workspace,
    session_file: &Path,
    pinned: Option<String>,
) -> Result<String, String> {
    let gone = || format!("workspace {} is gone", ws.root.display());
    let pinned = pinned
        .filter(|_| session_file.starts_with(&ws.session) && ws.tree.is_dir())
        .ok_or_else(gone)?;
    if crate::workspace::is_worktree(&ws.tree) {
        return Err(format!(
            "its tree {} is a worktree of the clone, from before job repos",
            ws.tree.display()
        ));
    }
    Ok(pinned)
}

/// End the checkpoint `job` for good, logging `msg` as a `resume` event.
///
/// The work item drops its checkpoint pointer, a finding's or a repo's, and
/// the job row stays as it ended (WORK-MODEL.md §4). True when the write
/// landed; a failed one, or a pointer that has moved on since, leaves the
/// checkpoint for the next selection to try again.
async fn end_checkpoint(scope: &CycleScope<'_>, job: &Job, msg: &str) -> bool {
    let store = scope.store();
    let dropped = match (job.kind, job.finding_id) {
        (JobKind::Finding(kind), Some(fid)) => store.drop_checkpoint(fid, kind, job.id, msg).await,
        (JobKind::Repo(kind), _) => {
            store
                .drop_repo_checkpoint(job.repo_id, kind, job.id, msg)
                .await
        }
        // A PR review has no checkpoint to drop.
        (JobKind::Finding(_), None) | (JobKind::Pr(_), _) => return false,
    };
    dropped.unwrap_or(false)
}

/// Historical cost estimate for one (repo, kind): warm (finished a
/// non-denied job of this kind on this repo within `cache_ttl_s`) -> p50 of
/// what the kind's recently completed CHAINS cost, cold -> p90; empty
/// history -> 0 (`scheduler.anticipated_tokens`, exact index formula in
/// BACKEND-CONTRACT.md §1.9; the history itself is
/// `Store::kind_token_history`).
pub async fn anticipated_tokens(
    store: &Store,
    cfg: &Config,
    repo_id: i64,
    kind: JobKind,
) -> anyhow::Result<i64> {
    let cache_ttl_ms = (cfg.cache_ttl_s * 1000.0) as i64;
    let cutoff = now_ms() - cache_ttl_ms;
    let warm = store.has_warm_job(repo_id, kind.as_str(), cutoff).await?;
    let history = store.kind_token_history(kind.as_str()).await?;
    if history.is_empty() {
        return Ok(0);
    }
    let frac = if warm { 0.5 } else { 0.9 };
    let idx = ((history.len() as f64 * frac) as usize).min(history.len() - 1);
    Ok(history[idx])
}

// ---------------------------------------------------------------------------
// Executor functions: one per job kind, ported from scheduler.py
// ---------------------------------------------------------------------------

use std::path::PathBuf;

use crate::backend::{AUTH_UNAVAILABLE, Backend, JobClass, Verdict};
use crate::forge::{self, PrView};
use crate::ingest::{EntryTypes, IngestResult, ingest_scan_findings};
use crate::playbooks;
use crate::recovery::{
    AdminAuthority, CreatedJob, CycleScope, FixClaim, JobAuthority, RecordedJob, RunningJob,
};
use crate::types::RunResult;
use crate::workspace::{OpenWorkspace, TreeSpec, Workspace};
use serde::{Deserialize, Serialize};

/// Sync PR results — typed replacement for raw JSON blobs.
#[derive(Debug, Clone, Default, Serialize)]
pub struct SyncResult {
    pub synced: i64,
    pub merged: i64,
    pub closed: i64,
    /// Open PRs flagged for attention after this pass.
    pub attention: i64,
    /// Open PRs this pass flagged that were not flagged before it.
    pub raised: i64,
    /// `pr_open` findings without a PR, put back to `queued`.
    pub requeued: i64,
    pub errors: i64,
    /// Whether the pass began a read of every `pr_open` finding it listed:
    /// not one stopped for shutdown first, nor one that could not list
    /// them. A failed read still counts as read (`errors`).
    pub complete: bool,
}

impl SyncResult {
    /// Whether this pass gave the job lane work it did not have: a PR's
    /// end (its harvest), a newly flagged PR (its engage), a fix to retry.
    /// A PR still flagged from an earlier pass is not new work: the job
    /// lane picked from that already.
    pub const fn made_work(&self) -> bool {
        self.merged + self.closed + self.raised + self.requeued > 0
    }

    /// Add one PR's counts to the pass's.
    const fn add(mut self, other: &Self) -> Self {
        self.synced += other.synced;
        self.merged += other.merged;
        self.closed += other.closed;
        self.attention += other.attention;
        self.raised += other.raised;
        self.requeued += other.requeued;
        self.errors += other.errors;
        self
    }
}

/// How many open PRs one sync pass reads from the forge at once. Each read
/// is several `gh`/`glab` round trips, so a serial pass costs their sum,
/// once per open PR. A small bound, because GitHub's secondary rate limit
/// counts concurrent requests from one token, and the job lane's own
/// forge calls share it.
pub const PR_SYNC_CONCURRENCY: usize = 4;

/// Cycle summary — typed replacement for raw JSON returned by all
/// run_* functions. Fields are Option so each runner sets only what it needs.
/// Serialize skips None fields for clean JSON tracing output.
#[derive(Debug, Clone, Default, Serialize)]
pub struct CycleSummary {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kind: Option<JobKind>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub repo: Option<String>,
    #[serde(rename = "finding", skip_serializing_if = "Option::is_none")]
    pub finding_id: Option<i64>,
    #[serde(rename = "job", skip_serializing_if = "Option::is_none")]
    pub job_id: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub state: Option<JobState>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tokens_new: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub skipped: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub denied: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retry_at: Option<i64>,
    /// The host whose reachability probe denied the cycle (`denied` says
    /// why in prose); the status page shows such a cycle as offline.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unreachable: Option<String>,
    /// On a denied cycle that ran no free retry instead, or an idle one:
    /// when one could run, epoch ms ([`kept_retry_at()`]). The job lane
    /// sleeps no longer than that, where the denial's own `retry_at` may
    /// be an hour away and an idle sleep 15 minutes.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kept_retry_at: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub outcome: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub diff_range: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub head: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub full_rehunt: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ingest: Option<IngestResult>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pr_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub failure: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub attempts: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub worktree: Option<String>,
    #[serde(rename = "pr", skip_serializing_if = "Option::is_none")]
    pub pr_number: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub verdict: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub idle: Option<String>,
    /// The cycle found the forge ahead of the database -- a PR the
    /// database still has open is merged or closed -- and recorded
    /// nothing, since that is the PR sync's to record. The job lane holds
    /// the finding's engage back until a sync pass begun after it has read
    /// every open PR, and picks other work meanwhile
    /// ([`crate::daemon::EngageWaits`]).
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub awaits_pr_sync: bool,
    /// The cycle recorded a PR review round that is to be posted now
    /// (auto-post): the daemon wakes the PR review duty, which posts it,
    /// instead of leaving it for the next tick.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub posts_approved: bool,
    /// Where the cycle's pick ran, was refused or ended in an error: what
    /// the job lane's [`LoopGuard`] watches. `None` when nothing was picked.
    #[serde(skip)]
    pub place: Option<JobPlace>,
}

/// How many cycles in a row may end on one place with its work as it was
/// before the [`LoopGuard`] trips: one more than the streak that holds any
/// work item.
const LOOP_LIMIT: i64 = MAX_CONSECUTIVE_SAME_FAILURE + 1;
/// How long the [`LoopGuard`] passes over a place it tripped on.
const LOOP_PAUSE_MS: i64 = 10 * 60 * 1000;

/// The job lane's last line against a pick that moves nothing on, which
/// the lane would otherwise take again at once, every cycle, before any
/// other work (WORK-MODEL.md §17): a failure counted nowhere the pick
/// respects, or a worker that ran, cost tokens and recorded nothing. A
/// cycle moved its place's work on when the place's [`Store::work_mark`]
/// (its status, streaks, checkpoints, holds, watermarks, reviewed heads
/// and rounds) changed: a counted failure, a finished round, a hunt's
/// watermark, a resume's new checkpoint all do, so legitimate work back to
/// back on one place never trips it. [`LOOP_LIMIT`] cycles in a row on
/// one place that leave its mark as it was, whatever their state, an error
/// their runner returned included, log an `error`, and the lane's picks
/// pass over that place for [`LOOP_PAUSE_MS`], other work going ahead. A
/// denied cycle ran no job and moved nothing: it neither counts nor starts
/// the count over, so a place whose attempts alternate with denials (a
/// flapping network, a budget at its edge) is still caught by the attempts
/// that ran.
#[derive(Debug, Default, Clone)]
pub struct LoopGuard {
    /// The place the lane's last cycles ended on, its mark after them, and
    /// how many cycles in a row left it so.
    last: Option<(JobPlace, String, i64)>,
    /// The places passed over, each until its time, epoch ms.
    cooling: HashMap<JobPlace, i64>,
}

impl LoopGuard {
    /// Note the cycle that ended with `summary` at `now`.
    pub async fn observe(&mut self, store: &Store, summary: &CycleSummary, now: i64) {
        if summary.denied.is_some() {
            return;
        }
        let Some(place) = summary.place else {
            self.last = None;
            return;
        };
        let mark = match store.work_mark(place).await {
            Ok(mark) => mark,
            Err(e) => {
                tracing::warn!("{place}: reading what the cycle moved on: {e}");
                self.last = None;
                return;
            }
        };
        let n = match &self.last {
            Some((last, was, n)) if *last == place && *was == mark => n + 1,
            _ => 1,
        };
        if n < LOOP_LIMIT {
            self.last = Some((place, mark, n));
            return;
        }
        self.last = None;
        self.cooling.insert(place, now + LOOP_PAUSE_MS);
        let ended = match (summary.state, &summary.error, &summary.skipped) {
            (Some(state), ..) => state.to_string(),
            (None, Some(_), _) => "an error".to_owned(),
            (None, None, Some(_)) => "skipped".to_owned(),
            (None, None, None) => "no job".to_owned(),
        };
        let msg = format!(
            "{place}: {n} cycles in a row left its work as it was (the last: {ended}); \
             passed over for {} minutes. A bug: report it",
            LOOP_PAUSE_MS / 60_000
        );
        tracing::error!("{msg}");
        let _ = store
            .log_event("error", &msg, summary.job_id, summary.finding_id)
            .await;
    }

    /// The places the lane's picks pass over at `now`.
    pub fn cooling(&self, now: i64) -> Vec<JobPlace> {
        self.cooling
            .iter()
            .filter(|&(_, &until)| until > now)
            .map(|(&place, _)| place)
            .collect()
    }
}

/// Maximum consecutive identical failures before giving up (`scheduler.MAX_CONSECUTIVE_SAME_FAILURE`).
const MAX_CONSECUTIVE_SAME_FAILURE: i64 = 3;

/// Map `RunResult` to job state.
///
/// A cap kill that left a transcript behind is a PAUSE, not a failure.
/// The worker ran out of window headroom mid-thought and the record of
/// that thought is still on disk, so the work can be continued for the
/// price of re-caching it — measured median ratio 1.00 across 112
/// production re-cache events — instead of redone for a flat
/// ~37,000-token session floor plus everything already paid for. Calling
/// that outcome `killed` is what let one repo run ten consecutive hunts
/// over an identical diff range for 1.48M tokens, eight of them finding
/// nothing: a killed job advances no watermark, so the same work was
/// re-selected from scratch every cycle.
///
/// The session file is load-bearing, not incidental: resuming means
/// handing omp one exact path, and a cap kill with no transcript has
/// nothing to hand it.
///
/// A wallclock kill that did work (`tokens_worked`) and left a transcript is a
/// pause too. Long work legitimately outlives one wall-clock slot: F#4082's
/// engage (jobs 4952-4954, 2026-09-30) was killed three times at 45 min
/// mid-remediation, and each fresh restart threw away ~260k tokens of
/// progress to redo the same opening moves. A genuine runaway is still
/// bounded — by [`MAX_RESUME_ATTEMPTS`] and the [`GIVE_UP_MULTIPLE`] spend
/// ceiling on the resume chain — rather than by discarding its work.
///
/// Every other `killed_reason` stays `Killed` and is never resumed.
///
/// A worker that exited unsuccessfully on its own -- a provider error
/// omp's own retries did not absorb, a dead connection after the host
/// slept, a SIGTERM from outside -- is a pause too, provided this attempt
/// did work (`tokens_worked > 0`: its conversation answered) and left a
/// transcript. Job 4912 (2026-09-29) lost 105k tokens of test-gap work to
/// one `aborted` stream across a laptop suspend, and was then not retried
/// for a day. The work condition is what keeps configuration errors out:
/// in the whole job history every `model_not_supported` failure and every
/// rate limit hit before the first answer had no answer, so it stays
/// `Failed` instead of being resumed into the same wall. Work, not spend
/// (`tokens_new`): with `auto` thinking omp pays the smol model's effort
/// judgment before the first turn, so a run refused at its first turn has
/// spent tokens without doing anything. A failure that repeats after
/// doing work is bounded by the resume give-up ceiling.
///
/// `resume-unavailable` and [`AUTH_UNAVAILABLE`] are `Failed` rather than
/// `Killed` because nothing was spawned — there was no run to kill, the
/// attempt could not start.
///
/// `shutdown` is no run's end: a fix job the daemon's shutdown stopped
/// between its runs (its pre-PR review, [`review::review_fix`]), with the
/// fixer's transcript to continue. It is a pause, as a cap is, and so is a
/// grant spent between those runs, recorded as the cap it is. So is
/// [`AUTH_UNAVAILABLE`] on a job with a transcript: the review suspended
/// it before a curation whose run was refused its credentials (the run
/// itself, which spawned nothing, has none).
fn job_state(rr: &RunResult) -> FinishedState {
    match rr.killed_reason.as_deref() {
        Some("cap" | review::STOPPED | AUTH_UNAVAILABLE) if rr.session_file.is_some() => {
            FinishedState::Suspended
        }
        Some("wallclock") if rr.session_file.is_some() && rr.tokens_worked > 0 => {
            FinishedState::Suspended
        }
        Some("resume-unavailable" | AUTH_UNAVAILABLE) => FinishedState::Failed,
        Some(_) => FinishedState::Killed,
        None if rr.exit_code == Some(0) => FinishedState::Done,
        None if rr.session_file.is_some() && rr.tokens_worked > 0 => FinishedState::Suspended,
        None => FinishedState::Failed,
    }
}

/// Turn a refused `create_job` into a skipped cycle, or the cycle's error.
///
/// A skip is a race this run lost to someone else's write between its
/// pick and its insert; the next selection reads the state that write
/// left, so it does not name the same work again:
/// - The repo was live when this run was picked and soft-deleted before
///   the job row went in. Only repo-level work can lose it:
///   `soft_delete_repo` refuses a repo any finding references, and
///   findings are never removed, so a finding's repo is never deleted.
/// - The checkpoint a resume continues is not its work item's checkpoint
///   any more (an operator restarted the work, or another attempt
///   continued it), or the engage a handoff continues was continued
///   already. Selection names a checkpoint by the same pointer the insert
///   reads, so only a write in between parts them.
/// - A harvest whose finding's PR no longer awaits one: another attempt
///   or an operator got there first, and the harvest queue no longer
///   lists the finding.
/// - An engage whose finding is no longer `pr_open`: the admin lane's PR
///   sync recorded the PR's end after the pick.
///
/// Reporting any of them as an error would log "cycle crashed", back every
/// other piece of work off for minutes and hand the operator a stack
/// trace for ordinary traffic. The skip names the kind and repo, never a
/// finding.
///
/// A place another `running` job still holds is an error, not a skip.
/// Selection never picks such a place ([`Store::running_places`]), so the
/// insert only meets one when a runner starts a second attempt itself
/// beside one it failed to end -- an engage handing off to its harvest
/// after the write ending the engage failed. That is a fault to surface.
/// The next selection skips the place, so the backoff does not repeat.
/// So is a finding with no row, and a genuine DB failure propagates too.
fn job_refused(kind: JobKind, repo: &str, err: JobInsertError) -> anyhow::Result<CycleSummary> {
    match err {
        JobInsertError::RepoDeleted { .. }
        | JobInsertError::NotContinuable { .. }
        | JobInsertError::NoPrReviewDue { .. }
        | JobInsertError::NoHarvestDue { .. }
        | JobInsertError::NoEngageDue { .. } => Ok(CycleSummary {
            kind: Some(kind),
            repo: Some(repo.to_owned()),
            skipped: Some(err.to_string()),
            ..Default::default()
        }),
        JobInsertError::Occupied { .. } | JobInsertError::UnknownFinding { .. } => Err(err.into()),
        JobInsertError::Db(e) => Err(e.into()),
    }
}

/// Record a completed job's outcome (`scheduler._record_job`).
///
/// `resume` is the plan this attempt ran under, if it was a resume. It
/// is here rather than in each executor because every executor funnels
/// through this one call, and the one outcome that needs it —
/// `resume-unavailable` — is identical for all six.
pub async fn record_job(
    store: &Store,
    running: RunningJob,
    rr: &RunResult,
    model: Option<&str>,
    resume: Option<&ResumePlan>,
) -> anyhow::Result<RecordedJob> {
    record_job_at(store, running, rr, (model, None, false), resume).await
}

/// [`record_job`], for a fix attempt that ended at the step record `step`
/// ([`review::StepRecord`]), which the job's record keeps with its end,
/// and kept as its work item's checkpoint when `kept`
/// ([`JobOutcome::kept`]).
async fn record_job_at(
    store: &Store,
    running: RunningJob,
    rr: &RunResult,
    (model, step, kept): (Option<&str>, Option<&str>, bool),
    resume: Option<&ResumePlan>,
) -> anyhow::Result<RecordedJob> {
    let job_id = running.id();
    let state = job_state(rr);
    let notes = if state != FinishedState::Done && !rr.stdout_tail.is_empty() {
        Some(crate::util::tail(&rr.stdout_tail, 500))
    } else {
        None
    };
    let recorded = running
        .complete(&JobOutcome {
            state,
            tokens_new: rr.tokens_new,
            tokens_worked: rr.tokens_worked,
            calls: rr.calls,
            exit_code: rr.exit_code.map(i64::from),
            killed_reason: rr.killed_reason.as_deref(),
            session_file: rr.session_file.as_deref(),
            notes,
            model,
            usage_delta: rr.usage_delta,
            finished_at: now_ms(),
            step,
            kept,
        })
        .await?;

    // The transcript this attempt was to continue is gone, so nothing
    // ran. Nothing is retired: this attempt ended without pausing, so
    // `complete_job` has already moved its work item off the checkpoint,
    // and the predecessor's row stays as it ended. The event says so.
    //
    // Deliberately NOT restarting the work cold in this same cycle. omp
    // treats an unresolvable `--resume` path as permission to start a
    // FRESH session, write it at that path and exit 0, which is
    // indistinguishable downstream from a real continuation — so
    // "cannot resume" quietly becoming "start cold here" would pay a
    // full session floor while believing it had continued. The next
    // cycle picks the work up through normal selection, cold and
    // knowing it.
    //
    // Not for a handoff: its predecessor was never suspended. It finished,
    // and its work item is another kind's.
    if let Some(plan) = resume
        && !plan.handoff
        && rr.killed_reason.as_deref() == Some("resume-unavailable")
    {
        let msg = format!(
            "resume {} {}: session gone, checkpoint job {} given up",
            plan.kind, plan.repo, plan.predecessor_id
        );
        let _ = store
            .log_event("error", &msg, Some(job_id), plan.finding_id)
            .await;
    }
    Ok(recorded)
}

/// End a hold for the operator ([`Store::release_hold`]), and file what the
/// held work leaves behind that nothing else will: a harvest ended without
/// another review (`classify`, `mark_harvested`) files the `FOLLOW-UPS.json`
/// in its checkpoint's tree. The file is read before the release: the
/// release drops the checkpoint, and the daemon's workspace sweep, which
/// runs alongside the API, may release the tree as soon as it has. It is
/// filed only once the release has happened, best effort, as a concluding
/// harvest's is.
pub async fn release_hold(
    store: &Store,
    cfg: &Config,
    finding_id: i64,
    kind: FindingJobKind,
    release: &crate::store::HoldRelease<'_>,
) -> Result<(), StoreWriteError> {
    let ends_harvest = kind == FindingJobKind::Harvest
        && matches!(
            release.action,
            crate::domain::ReleaseAction::Classify | crate::domain::ReleaseAction::MarkHarvested
        );
    let followups = if ends_harvest {
        held_followups(store, cfg, finding_id, kind).await?
    } else {
        None
    };
    store.release_hold(finding_id, kind, release).await?;
    if let Some((repo_id, job, bytes)) = followups {
        // Staged under `out/`, which no sweep touches, for the ingest to
        // read as it reads a worker's tree.
        let staged = cfg.work_root.join("out").join(format!("release-{job}"));
        if std::fs::create_dir_all(&staged)
            .and_then(|()| std::fs::write(staged.join("FOLLOW-UPS.json"), &bytes))
            .is_ok()
        {
            ingest_followups(store, repo_id, &staged, finding_id, job, "harvest").await;
        }
        let _ = std::fs::remove_dir_all(&staged);
    }
    Ok(())
}

/// The `FOLLOW-UPS.json` in the tree of `finding_id`'s `kind` checkpoint,
/// with the repo and job to file it under; `None` without a checkpoint or
/// a file.
async fn held_followups(
    store: &Store,
    cfg: &Config,
    finding_id: i64,
    kind: FindingJobKind,
) -> sqlx::Result<Option<(i64, i64, Vec<u8>)>> {
    let Some(job) = store.checkpoint_job(finding_id, kind).await? else {
        return Ok(None);
    };
    let origin = store.resume_origin_job(job.id).await?;
    let Some(repo) = store.get_repo_by_id(job.repo_id).await? else {
        return Ok(None);
    };
    let ws = Workspace::for_chain(&cfg.work_root, Path::new(&repo.path), origin);
    Ok(
        crate::worker_files::read(&ws.root, &ws.tree.join("FOLLOW-UPS.json"))
            .ok()
            .map(|bytes| (repo.id, job.id, bytes)),
    )
}

/// Ingest a worker's `FOLLOW-UPS.json`, returning what happened so the
/// caller can put it in the cycle summary. Rejections used to be visible
/// only as per-entry `ingest:` error events — the summary carried no
/// `ingest` block and the event below fired only when something was
/// inserted, so a harvest whose every follow-up was rejected logged
/// "harvested" and nothing else (observed 2026-09-12 and 2026-09-22:
/// four `test_gap` follow-ups silently dropped).
async fn ingest_followups(
    store: &Store,
    repo_id: i64,
    worktree: &Path,
    fid: i64,
    job: i64,
    kind: &str,
) -> Option<crate::ingest::IngestResult> {
    // Beneath the tree's parent, which the daemon trusts: the chain's
    // workspace root, or the staging directory under `out/`.
    let within = worktree.parent().unwrap_or(worktree);
    let followups_path = worktree.join("FOLLOW-UPS.json");
    if !crate::worker_files::is_file(within, &followups_path) {
        return None;
    }
    let counts = crate::ingest::ingest_findings_within(
        store,
        repo_id,
        (within, &followups_path),
        EntryTypes::Declared,
        Some(job),
        Some(fid),
    )
    .await;
    if counts.inserted > 0 || counts.invalid > 0 || counts.duplicates > 0 {
        let _ = store
            .log_event(
                kind,
                &format!(
                    "#{fid}: +{} follow-up(s) filed from deferred/superseded work ({} dup / {} invalid)",
                    counts.inserted, counts.duplicates, counts.invalid
                ),
                Some(job),
                Some(fid),
            )
            .await;
    }
    Some(counts)
}

/// Why a repo could not be synced: the fixed key its `sync` work item's
/// streak counts (WORK-MODEL.md §17), git's words as the detail, and
/// whether the network can cause it (a clone or a fetch), so that a host
/// that is unreachable right now makes it the network's failure instead.
#[derive(Debug)]
struct SyncFailure {
    key: &'static str,
    detail: String,
    network: bool,
}

/// The `sync` failure keys that are only the syncing job's ([`RepoStopKey`]
/// has the rest). Fixed strings, so one broken clone counts as identical
/// failures however git words it. Counted on the repo's `sync` by its hunts
/// and scans, which cannot start without a sync, and never there by a
/// finding's work or a PR review: a fix makes its tree without a fetch, so
/// these do not stop it, and a job they do end counts them on its own work.
const FETCH_FAILED: &str = "fetch failed";
const BRANCH_NOT_FOUND: &str = "branch not found";
/// Whether the default branch uses Git LFS could not be read: a failure,
/// not "no LFS".
const LFS_CHECK_FAILED: &str = "Git LFS check failed";

/// The `sync` failures that stop the whole repo: while one is the repo's
/// last, no job of the repo can start, whatever its kind, so counting it on
/// each work item that tried would hold them all for one cause. The repo's
/// `sync` counts it and holds at [`Self::hold_at`]
/// ([`record_repo_failure`]), and [`select`] passes over every tier of the
/// repo while it fails or is held for one ([`stopped_repos`]). The one way
/// a finding's work or a PR review counts a failure on the repo's `sync` is
/// [`stop_repo`], which takes no other key: counted there under a key that
/// stops nothing, the same job would be picked again at once, forever.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RepoStopKey {
    /// The default branch uses Git LFS, which hunter does not support. Held
    /// at once: there is always a hold to restart, and nothing to gain from
    /// asking again.
    UsesLfs,
    /// The clone is missing and could not be made.
    CloneFailed,
    /// What is in the clone's place is not a clone of the repo's URL.
    OriginMismatch,
    /// The clone's git directory is not as hunter makes it, and could not
    /// be made so ([`clone_reset`]): its reset failed, or there is none (a
    /// directory without a `.git` of its own). No git of the daemon's runs
    /// there.
    CloneNotReset,
}

impl RepoStopKey {
    /// Every key: one missing here stops nothing.
    const ALL: [Self; 4] = [
        Self::UsesLfs,
        Self::CloneFailed,
        Self::OriginMismatch,
        Self::CloneNotReset,
    ];

    /// The fixed string the repo's `sync` counts.
    const fn as_str(self) -> &'static str {
        match self {
            Self::UsesLfs => "uses Git LFS",
            Self::CloneFailed => "clone failed",
            Self::OriginMismatch => "origin mismatch",
            Self::CloneNotReset => "clone not reset",
        }
    }

    /// The streak that holds the repo's `sync`. Below it the repo is
    /// retried, with growing pauses in between ([`stop_pause_ms`]).
    const fn hold_at(self) -> i64 {
        match self {
            Self::UsesLfs => 1,
            Self::CloneFailed | Self::OriginMismatch | Self::CloneNotReset => {
                MAX_CONSECUTIVE_SAME_FAILURE
            }
        }
    }

    /// Whether the network can cause it ([`SyncFailure::network`]).
    const fn network(self) -> bool {
        match self {
            Self::CloneFailed => true,
            Self::UsesLfs | Self::OriginMismatch | Self::CloneNotReset => false,
        }
    }

    /// The key a streak or a hold's detail names, if it is one.
    fn named(key: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|stop| stop.as_str() == key)
    }
}

/// One failure that stops the repo ([`RepoStopKey`]).
#[derive(Debug)]
struct RepoStop {
    key: RepoStopKey,
    /// `<key>: <why>`, which is how a hold under it is told from one for
    /// another cause ([`stopped_repos`]).
    detail: String,
}

impl RepoStop {
    fn new(key: RepoStopKey, why: impl std::fmt::Display) -> Self {
        Self {
            key,
            detail: format!("{}: {why}", key.as_str()),
        }
    }
}

impl From<RepoStop> for SyncFailure {
    fn from(stop: RepoStop) -> Self {
        Self {
            key: stop.key.as_str(),
            detail: stop.detail,
            network: stop.key.network(),
        }
    }
}

/// The [`RepoStopKey::UsesLfs`] failure of the repo whose default branch
/// `branch`, at `sha`, assigns `filter=lfs` in `path`: what the operator
/// reads on the Repos page and in the log.
fn uses_lfs_stop(branch: &str, sha: &str, path: &str) -> RepoStop {
    let short = sha.get(..12).unwrap_or(sha);
    RepoStop::new(
        RepoStopKey::UsesLfs,
        format_args!(
            "this repo uses Git LFS ({path} assigns filter=lfs at origin/{branch} {short}). \
             hunter does not support Git LFS, so no job runs for this repo. Once it no longer \
             uses LFS, restart the repo on the Repos page."
        ),
    )
}

/// Whether a job about to get a tree may have it ([`lfs_gate`]).
enum LfsCheck {
    /// No LFS there: the job goes on.
    Clear,
    /// No job of the repo may: its default branch uses LFS too, or its
    /// clone is not usable ([`clone_ready`]).
    Repo(RepoStop),
    /// Only this commit uses it (a PR head, a pinned resume), or git could
    /// not say: this job fails, with this reason.
    Job(String),
}

/// [`LfsCheck`] for `commit` in `clone`, whose default branch is `branch`
/// (`origin/<branch>` as last fetched).
fn lfs_check(clone: &Path, branch: &str, commit: &str) -> LfsCheck {
    let path = match crate::clones::uses_lfs(clone, commit) {
        Ok(None) => return LfsCheck::Clear,
        Ok(Some(path)) => path,
        Err(e) => return LfsCheck::Job(e),
    };
    let tip = crate::workspace::resolve(clone, &format!("refs/remotes/origin/{branch}"));
    if let Some(tip) = tip
        && let Ok(Some(on_tip)) = crate::clones::uses_lfs(clone, &tip)
    {
        return LfsCheck::Repo(uses_lfs_stop(branch, &tip, &on_tip));
    }
    let short = commit.get(..12).unwrap_or(commit);
    LfsCheck::Job(format!(
        "{short} uses Git LFS ({path} assigns filter=lfs), which hunter does not support"
    ))
}

/// How long the work of a repo whose `sync` failed `streak` times in a row
/// under a [`RepoStopKey`] waits before it is offered again, after the
/// last failure: 5 minutes, then three times as long after each further
/// failure (15, 45 minutes, ...), at most 6 hours. A clone failing for a
/// forge outage of some minutes is held only after about 20 minutes.
fn stop_pause_ms(streak: i64) -> i64 {
    const FIRST_MS: i64 = 5 * 60 * 1000;
    const MOST_MS: i64 = 6 * 60 * 60 * 1000;
    let exp = u32::try_from(streak.saturating_sub(1).clamp(0, 8)).unwrap_or(8);
    FIRST_MS.saturating_mul(3_i64.pow(exp)).min(MOST_MS)
}

/// Whether a repo whose `sync` failed `streak` times in a row, last at
/// `failed_at`, still waits at `now` ([`stop_pause_ms`]; both epoch ms).
fn stop_paused(streak: i64, failed_at: i64, now: i64) -> bool {
    now < failed_at.saturating_add(stop_pause_ms(streak))
}

/// The repos no job of which starts now ([`select`] passes over every tier
/// of theirs: findings, PR reviews, resumes, the rotation): their `sync`
/// is held for a [`RepoStopKey`] (until the operator restarts it), or failed
/// under one less than its pause ago ([`stop_paused`]; a failure counted
/// before its time was recorded waits for nothing). Once the pause has
/// passed, the repo's next job, of whatever kind, tries again: its clone
/// is made or checked before its fetch or tree ([`clone_ready`]), and its
/// failure, counted, starts a longer pause. A paused repo's findings are
/// such jobs too. A `sync` failing or held for any other cause is none
/// of them.
async fn stopped_repos(store: &Store, now: i64) -> sqlx::Result<Vec<i64>> {
    let stop = |key: &str| RepoStopKey::named(key).is_some();
    let failing = store
        .repo_streaks()
        .await?
        .into_iter()
        .filter(|s| {
            s.kind == RepoWorkKind::Sync
                && stop(&s.last_failure)
                && s.last_failure_at
                    .is_some_and(|at| stop_paused(s.streak, at, now))
        })
        .map(|s| s.repo_id);
    let holds = store
        .active_repo_holds()
        .await?
        .into_iter()
        .filter(|h| {
            h.kind == RepoWorkKind::Sync
                && h.detail.split_once(':').is_some_and(|(key, _)| stop(key))
        })
        .map(|h| h.repo_id);
    Ok(failing.chain(holds).collect())
}

/// How long a job-lane fetch may run, and its housekeeping after it.
const JOB_FETCH_TIMEOUT_S: u64 = 600;
/// How long an admin-lane fetch may run. It holds the clone's permit, and
/// a job starting on the repo waits for that, so it is far shorter than
/// the job lane's own, and runs no housekeeping.
pub const ADMIN_FETCH_TIMEOUT_S: u64 = 120;
/// An admin-lane full fetch that succeeded this recently is the job
/// lane's fetch too: a job that waited for an admin duty's fetch of its
/// clone does not make the same round trip again. Only an admin fetch: a
/// job right after another job on the same repo fetches what was pushed
/// in between, as it always did.
pub const JOB_FETCH_REUSE: std::time::Duration = std::time::Duration::from_mins(1);

/// Whose full fetch [`sync_repo`] makes, which bounds how long it holds
/// the clone's permit and what earlier fetch stands in for it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Fetcher {
    /// The job lane, before its job: [`JOB_FETCH_TIMEOUT_S`] and git's
    /// housekeeping after it, unless an admin fetch succeeded within
    /// [`JOB_FETCH_REUSE`].
    Job,
    /// An admin duty: [`ADMIN_FETCH_TIMEOUT_S`] and no housekeeping. A
    /// fetch within `recent`, by either lane, stands in for this one: one
    /// that succeeded is used as it is, and one that failed fails this one
    /// too, so a remote that is down is not asked again, holding the
    /// permit, on every run.
    Admin { recent: std::time::Duration },
}

impl Fetcher {
    const fn timeout_s(self) -> u64 {
        match self {
            Self::Job => JOB_FETCH_TIMEOUT_S,
            Self::Admin { .. } => ADMIN_FETCH_TIMEOUT_S,
        }
    }

    const fn lane(self) -> FetchedBy {
        match self {
            Self::Job => FetchedBy::JobLane,
            Self::Admin { .. } => FetchedBy::AdminLane,
        }
    }

    /// How the earlier fetch that stands in for this one ended, if one does.
    fn stand_in(self, permit: &ClonePermit<'_>) -> Option<FetchOutcome> {
        match self {
            Self::Job => permit
                .last_fetch_within(JOB_FETCH_REUSE)
                .filter(|f| f.by == FetchedBy::AdminLane && f.outcome == FetchOutcome::Succeeded)
                .map(|f| f.outcome),
            Self::Admin { recent } => permit.last_fetch_within(recent).map(|f| f.outcome),
        }
    }
}

/// Make or check the repo's clone ([`clone_ready`]), then fetch
/// ([`fetch_origin`]), under its clone's permit (`crate::clones`); each
/// command holds the permit on its blocking thread, so one outliving its
/// dropped future still holds the clone.
///
/// Fetch only — never checkout or pull. The clone is the object store
/// every chain's worktree is added from, not a working tree anyone runs
/// in: moving its HEAD would do nothing for the trees, and moving the
/// trees is exactly what must never happen under a suspended chain.
/// Logs nothing: the caller says whose work failed.
async fn sync_repo(
    store: &Store,
    permit: &ClonePermit<'_>,
    fetcher: Fetcher,
) -> sqlx::Result<Result<(), SyncFailure>> {
    if let Err(stop) = clone_ready(store, permit).await? {
        return Ok(Err(stop.into()));
    }
    Ok(fetch_origin(permit, fetcher)
        .await
        .map_err(|detail| SyncFailure {
            key: FETCH_FAILED,
            detail,
            network: true,
        }))
}

/// The full fetch of a clone that is ready ([`clone_ready`]), unless an
/// earlier one stands in for it ([`Fetcher::stand_in`]). `Err` says why it
/// failed: a [`FETCH_FAILED`], which the caller counts.
async fn fetch_origin(permit: &ClonePermit<'_>, fetcher: Fetcher) -> Result<(), String> {
    match fetcher.stand_in(permit) {
        Some(FetchOutcome::Succeeded) => return Ok(()),
        Some(FetchOutcome::Failed) => {
            return Err("git fetch origin failed lately; not retried yet".to_owned());
        }
        None => {}
    }
    let (rc, out) = fetch_held(permit, &[], fetcher).await;
    // Failed or not: an admin duty backs off a clone whose remote is down
    // as it does one just fetched, instead of holding the permit through
    // another fetch timeout on every run.
    permit.record_fetch(LastFetch {
        by: fetcher.lane(),
        outcome: if rc == 0 {
            FetchOutcome::Succeeded
        } else {
            FetchOutcome::Failed
        },
    });
    if rc != 0 {
        return Err(format!(
            "git fetch origin failed: {}",
            crate::util::tail(&out, 300)
        ));
    }
    Ok(())
}

/// The repo's clone, made if it is missing and refused if it is another
/// repository's: what every job passes before it fetches ([`clone_gate`],
/// [`sync_repo`]) and before its tree ([`lfs_gate`]), so whichever job of
/// a repo runs first makes its clone (a new repo's, or one whose row named
/// a checkout elsewhere), and none works in, or pushes from, a clone of
/// something else. `Err` stops the repo: no other job would fare better.
/// The admin lane's callers sync only a clone that exists (a clone the
/// reaper removed is not made again by it).
///
/// The URL is the repo row's as read under the permit
/// ([`Store::origin_url`]), not one the caller read before taking it: a
/// URL update holds the permit across its write and the clone's repoint,
/// so under the permit the row's URL and the clone's origin agree.
async fn clone_ready(
    store: &Store,
    permit: &ClonePermit<'_>,
) -> sqlx::Result<Result<(), RepoStop>> {
    let rpath = permit.clone_dir();
    let url = store.origin_url(permit).await?;
    if rpath.exists() {
        // No git of the daemon's in a clone whose git directory is not
        // hunter's ([`clone_reset`]), its origin's included.
        if let Err(why) = clone_reset(store, permit).await? {
            return Ok(Err(RepoStop::new(RepoStopKey::CloneNotReset, why)));
        }
        // The directory already exists, so the clone is skipped -- which is
        // only safe if it is a clone of *this* repo. `repos/repo-<id>` is
        // derived from the id, so a directory a failed reclamation left
        // behind would otherwise be worked in under a later repo's identity
        // and pushed to that repo's URL.
        // Deletion now removes the directory, so reaching here means
        // something outside the daemon put it there: refuse rather than
        // guess.
        // The configured URL, not `remote get-url`: that one is rewritten
        // through `url.<base>.insteadOf`, while `git clone -- <url>` stored
        // `url` as given, so a matching rule in the user's gitconfig
        // would make the daemon's own clone look like somebody else's.
        let (rc, out) = permit
            .blocking(|hold| hold.git(&["config", "--get", "remote.origin.url"], 60))
            .await
            .unwrap_or((127, "spawn error".to_owned()));
        let origin = out.trim();
        if rc != 0 || origin != url {
            return Ok(Err(RepoStop::new(
                RepoStopKey::OriginMismatch,
                format_args!(
                    "{} exists but its origin is {} -- expected {url}; \
                     refusing to work in a clone of a different repository",
                    rpath.display(),
                    if rc == 0 { origin } else { "unreadable" }
                ),
            )));
        }
        return Ok(Ok(()));
    }
    if let Some(parent) = rpath.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let _phase = crate::activity::job_phase(JobPhase::Cloning);
    let (rc, out) = permit
        .blocking(move |hold| hold.clone_from(&url, 600))
        .await
        .unwrap_or((127, "spawn error".to_owned()));
    if rc != 0 {
        return Ok(Err(RepoStop::new(
            RepoStopKey::CloneFailed,
            crate::util::tail(&out, 300),
        )));
    }
    Ok(Ok(()))
}

/// Whether the held clone, which is there, has the git directory hunter
/// makes ([`crate::clones::CloneHold::reset_git_dir`]): one whose reset
/// failed, or that none has reset since the daemon started, or with no
/// `.git` directory of its own (nothing git would read as the clone's), is
/// reset first, under the permit, before the job, fetch or sync about to
/// run git there. `Err` says why it still is not; no git of the daemon's
/// runs there then ([`RepoStopKey::CloneNotReset`]).
async fn clone_reset(store: &Store, permit: &ClonePermit<'_>) -> sqlx::Result<Result<(), String>> {
    let dir = permit.clone_dir().to_owned();
    let own_git = std::fs::symlink_metadata(dir.join(".git")).is_ok_and(|m| m.is_dir());
    if own_git && crate::clones::unreset(&dir).is_none() {
        return Ok(Ok(()));
    }
    let url = store.origin_url(permit).await?;
    // What it records says whether it is reset now, and why not.
    let _ = permit.blocking(move |hold| hold.reset_git_dir(&url)).await;
    Ok(crate::clones::unreset(&dir).map_or(Ok(()), |why| {
        Err(crate::clones::refused_unreset(&dir, &why))
    }))
}

/// [`crate::workspace::fetch`] of `refs` on a blocking thread that holds
/// `permit` until the fetch, and for the job lane its housekeeping, end,
/// bounded by `fetcher`'s timeout. The only way the daemon fetches into a
/// clone, which its caller has made sure is there and the repo's
/// ([`clone_ready`]) under the same permit.
async fn fetch_held(permit: &ClonePermit<'_>, refs: &[&str], fetcher: Fetcher) -> (i32, String) {
    let _phase = crate::activity::job_phase(JobPhase::Fetching);
    let refs: Vec<String> = refs.iter().map(|&r| r.to_owned()).collect();
    permit
        .blocking(move |hold| {
            let refs: Vec<&str> = refs.iter().map(String::as_str).collect();
            crate::workspace::fetch(hold, &refs, fetcher.timeout_s(), fetcher == Fetcher::Job)
        })
        .await
        .unwrap_or((127, "spawn error".to_owned()))
}

/// What one [`fetch_ahead`] pass did.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct FetchAhead {
    /// Clones fetched.
    pub fetched: usize,
    /// Clones left alone: their last fetch, by this pass's previous run or
    /// by a job, ended less than the pass's `min_age` ago, failed or not.
    pub fresh: usize,
    /// Clones left alone because the repo's `sync` work is held: the
    /// operator has to look at the repo first.
    pub held: usize,
    /// Clones whose fetch failed, or that could not be fetched at all.
    pub failed: usize,
}

/// Fetch every enabled repo's clone ahead of its jobs, so the fetch the
/// job lane makes before a job ([`sync_to_tip`], an engage's PR head, a
/// harvest's default branch) finds little left to download. Run by the
/// admin lane (`crate::daemon`), beside whatever job runs.
///
/// A clone whose last fetch, by either lane, ended less than `min_age`
/// ago is left alone ([`ClonePermit::last_fetch_within`]): a fetch holds
/// the clone's permit, and a job starting on that repo waits for it, so
/// fetching every repo on every run would cost the job lane for little. A
/// failed fetch counts too: a remote that is down would otherwise hold the
/// permit for a fetch timeout on every run. A repo whose `sync` work is
/// held is skipped outright. The first run after a restart fetches every
/// clone. A fetch here is the admin lane's ([`Fetcher::Admin`]): bounded
/// by [`ADMIN_FETCH_TIMEOUT_S`], with git's housekeeping left to the job
/// lane's own fetches, so a job waits at most that long for the clone.
///
/// The same [`sync_repo`] as the job lane's, under the same clone permit,
/// so a fetch here and one there never overlap, and a clone whose origin
/// is not the repo's is refused here too. It only fetches: a repo with no
/// clone yet is left to its first job, and the check is made under the
/// permit, so a clone the reaper removed is not made again. Failures are
/// logged and counted nowhere: the job lane's own fetch still runs and
/// keeps the repo's `sync` streak, which is what the operator sees. A
/// worker's tree only shares the clone's object store and its
/// remote-tracking refs, which a fetch updates atomically; every commit
/// range a runner reads after its worker names its own pins or leases.
///
/// Stops at the next repo once `stop` is set.
pub async fn fetch_ahead(
    admin: &AdminAuthority,
    min_age: std::time::Duration,
    stop: &tokio::sync::watch::Receiver<bool>,
) -> FetchAhead {
    let store = admin.store();
    let (repos, held) = match (store.list_repos().await, store.held_work().await) {
        (Ok(repos), Ok(held)) => (repos, held),
        (Err(e), _) | (_, Err(e)) => {
            tracing::warn!("fetch-ahead: listing repos: {e}");
            return FetchAhead::default();
        }
    };
    let ran = store
        .lane(async |lane| {
            let mut done = FetchAhead::default();
            for repo in repos.iter().filter(|r| r.enabled != 0) {
                if *stop.borrow() {
                    break;
                }
                if held.repo_sync(repo.id) {
                    done.held += 1;
                    continue;
                }
                let permit = match lane.lock_clone(repo.id).await {
                    Ok(permit) => permit,
                    // Deleted since it was listed.
                    Err(e) => {
                        tracing::debug!("fetch-ahead {}: {e}", repo.name);
                        continue;
                    }
                };
                if !permit.clone_dir().exists() {
                    continue;
                }
                if permit.last_fetch_within(min_age).is_some() {
                    done.fresh += 1;
                    continue;
                }
                match sync_repo(store, &permit, Fetcher::Admin { recent: min_age }).await {
                    Ok(Ok(())) => {
                        done.fetched += 1;
                        continue;
                    }
                    Ok(Err(failure)) => {
                        tracing::info!("fetch-ahead {}: {}", repo.name, failure.detail);
                    }
                    Err(e) => tracing::warn!("fetch-ahead {}: {e}", repo.name),
                }
                done.failed += 1;
            }
            done
        })
        .await;
    ran.unwrap_or_else(|e| {
        tracing::warn!("fetch-ahead: {e}");
        FetchAhead::default()
    })
}
/// Sync `repo`'s clone ([`sync_repo`], as `fetcher`) and resolve the tip of
/// its default branch, recording nothing about the outcome: what the admin
/// lane's dependency scan needs, which keeps no streak of its own and must
/// not end the job lane's. A tip that uses Git LFS is a failure
/// ([`RepoStopKey::UsesLfs`]): no tree is made at it, and no job of the
/// repo runs.
async fn fetch_to_tip(
    store: &Store,
    permit: &ClonePermit<'_>,
    repo: &Repo,
    fetcher: Fetcher,
) -> sqlx::Result<Result<String, SyncFailure>> {
    if let Err(failure) = sync_repo(store, permit, fetcher).await? {
        return Ok(Err(failure));
    }
    let branch = repo.default_branch.clone();
    let found = permit
        .blocking(move |hold| {
            let tip = crate::workspace::resolve(
                hold.clone_dir(),
                &format!("refs/remotes/origin/{branch}"),
            )?;
            let lfs = crate::clones::uses_lfs(hold.clone_dir(), &tip);
            Some((tip, lfs))
        })
        .await
        .ok()
        .flatten();
    let failure = |key, detail| {
        Ok(Err(SyncFailure {
            key,
            detail,
            network: false,
        }))
    };
    match found {
        None => failure(
            BRANCH_NOT_FOUND,
            format!("origin/{} does not resolve", repo.default_branch),
        ),
        Some((tip, Ok(None))) => Ok(Ok(tip)),
        Some((tip, Ok(Some(path)))) => {
            Ok(Err(uses_lfs_stop(&repo.default_branch, &tip, &path).into()))
        }
        Some((_, Err(e))) => failure(LFS_CHECK_FAILED, e),
    }
}

/// [`fetch_to_tip`] for the job lane, before any kind of the repo starts:
/// success ends the `sync` work item's streak, which only the job lane
/// keeps (it takes the [`JobStore`]).
async fn sync_to_tip(
    store: &JobStore,
    permit: &ClonePermit<'_>,
    repo: &Repo,
) -> sqlx::Result<Result<String, SyncFailure>> {
    let tip = fetch_to_tip(store, permit, repo, Fetcher::Job).await?;
    if tip.is_ok() {
        log_write_failure(
            store.repo_work_succeeded(repo.id, RepoWorkKind::Sync).await,
            format_args!("repo {}: ending the sync streak", repo.id),
        );
    }
    Ok(tip)
}

/// A repo's `kind` work that could not start because the repo could not be
/// synced: counted once for the repo, on its `sync` work item, which every
/// kind needs (WORK-MODEL.md §17). A clone or fetch failure while a host
/// the repo needs is unreachable is the network's: nothing is counted and
/// the cycle ends denied for the host (#95). Otherwise the error ends the
/// cycle as it always did.
async fn repo_sync_failed(
    store: &JobStore,
    (cfg, backend): (&Config, &dyn Backend),
    repo: &Repo,
    kind: RepoJobKind,
    failure: SyncFailure,
) -> anyhow::Result<CycleSummary> {
    if failure.network
        && let Some(host) = unreachable_now(cfg, &repo.url, backend).await
    {
        return Ok(offline_denial(store, kind.into(), None, None, host).await);
    }
    record_repo_failure(
        RepoStreak::Sync(store),
        (repo.id, &repo.name),
        None,
        failure.key,
        &failure.detail,
        HoldReason::Stuck,
    )
    .await;
    Err(counted(anyhow::anyhow!("{}", failure.detail)))
}

/// Whose count a repo work failure is, and so which work item it is: the
/// job lane's, of a job kind ([`JobStore::record_repo_failure`]) or the
/// `sync` every kind needs (a hunt's or scan's own failure to sync,
/// [`repo_sync_failed`], or any job's that stops the repo,
/// [`stop_repo`]), or the admin lane's Renovate scan, which is always the
/// repo's `dep_update` ([`AdminStore::record_renovate_failure`]).
enum RepoStreak<'s> {
    Job(&'s JobStore, RepoJobKind),
    Sync(&'s JobStore),
    Renovate(&'s AdminStore),
}

impl RepoStreak<'_> {
    fn store(&self) -> &Store {
        match self {
            Self::Job(store, _) | Self::Sync(store) => store,
            Self::Renovate(store) => store,
        }
    }

    fn kind(&self) -> RepoWorkKind {
        match self {
            Self::Job(_, kind) => (*kind).into(),
            Self::Sync(_) => RepoWorkKind::Sync,
            Self::Renovate(_) => RepoWorkKind::DepUpdate,
        }
    }

    async fn count(&self, repo_id: i64, key: &str) -> sqlx::Result<i64> {
        match self {
            Self::Job(store, _) | Self::Sync(store) => {
                store.record_repo_failure(repo_id, self.kind(), key).await
            }
            Self::Renovate(store) => store.record_renovate_failure(repo_id, key).await,
        }
    }

    /// A Renovate scan has no job, so `job` is the job lane's alone.
    async fn hold(
        &self,
        repo_id: i64,
        reason: HoldReason,
        detail: &str,
        job: Option<i64>,
    ) -> sqlx::Result<bool> {
        match self {
            Self::Job(store, _) | Self::Sync(store) => {
                store
                    .hold_repo_work(repo_id, self.kind(), reason, detail, job)
                    .await
            }
            Self::Renovate(store) => store.hold_renovate(repo_id, reason, detail).await,
        }
    }
}

/// Count one failure of `repo`'s work under `key`, `detail` describing
/// it, in the work item's streak, as [`record_harvest_failure`] does for
/// a finding's. The [`MAX_CONSECUTIVE_SAME_FAILURE`]th identical failure
/// holds the work for the operator as `at_limit`
/// ([`JobStore::hold_repo_work`]), with `job` as its checkpoint if a
/// worker ran in it. A failure does not move `last_<kind>_at`, so the work
/// is retried as soon as the rotation reaches it again (WORK-MODEL.md
/// §17).
///
/// True when the work is now held. A count or a hold that could not be
/// recorded is reported as such and ends nothing.
async fn record_repo_failure(
    counter: RepoStreak<'_>,
    (repo_id, repo): (i64, &str),
    job: Option<i64>,
    key: &str,
    detail: &str,
    at_limit: HoldReason,
) -> bool {
    let store = counter.store();
    let kind = counter.kind();
    let log = |message: String| async move {
        let _ = store.log_event("error", &message, job, None).await;
    };
    let streak = match counter.count(repo_id, key).await {
        Ok(streak) => streak,
        Err(e) => {
            log(format!(
                "{kind} {repo}: {detail}, will retry (not counted: {e})"
            ))
            .await;
            return false;
        }
    };
    let limit = RepoStopKey::named(key).map_or(MAX_CONSECUTIVE_SAME_FAILURE, RepoStopKey::hold_at);
    if streak < limit {
        log(format!("{kind} {repo}: {detail}, will retry")).await;
        return false;
    }
    match counter.hold(repo_id, at_limit, detail, job).await {
        Ok(true) => {
            log(if limit == 1 {
                format!("{kind} {repo}: {detail} (held)")
            } else {
                format!("{kind} {repo}: held after {streak} identical failures ({detail})")
            })
            .await;
            true
        }
        Ok(false) => {
            log(format!(
                "{kind} {repo}: {streak} identical failures ({detail}), but the repo is gone \
                 or already held; nothing held"
            ))
            .await;
            false
        }
        Err(e) => {
            log(format!(
                "{kind} {repo}: {streak} identical failures ({detail}), but holding it \
                 failed: {e}; will retry"
            ))
            .await;
            false
        }
    }
}

/// The failure a repo's or a finding's work records when its runner
/// returns an error that no step of it counted: a suppression list that
/// cannot be read, a playbook that cannot be rendered, a store read or
/// write that fails (WORK-MODEL.md §17.3). Fixed, with the error as
/// the detail, so the same error every cycle is identical however it is
/// worded and the work is held instead of being picked again forever.
const CYCLE_ERROR: &str = "cycle error";

/// Count a [`CYCLE_ERROR`] of `fid`'s `kind` work, `detail` describing it,
/// as [`record_repo_failure`] does for a repo's. The
/// [`MAX_CONSECUTIVE_SAME_FAILURE`]th holds the work as `stuck`. Every
/// finding tier outranks the repo rotation, so uncounted, the same finding
/// would be picked every cycle and nothing below its tier would run. A
/// count or a hold that could not be recorded is reported as such and
/// ends nothing.
async fn record_finding_cycle_error(
    store: &JobStore,
    kind: FindingJobKind,
    fid: i64,
    detail: &str,
) {
    let log = |message: String| async move {
        let _ = store.log_event("error", &message, None, Some(fid)).await;
    };
    let streak = match store.record_work_failure(fid, kind, CYCLE_ERROR).await {
        Ok(Some(streak)) => streak,
        Ok(None) => {
            log(format!(
                "{kind} #{fid}: {detail}, not counted: it has left the tier"
            ))
            .await;
            return;
        }
        Err(e) => {
            log(format!(
                "{kind} #{fid}: {detail}, will retry (not counted: {e})"
            ))
            .await;
            return;
        }
    };
    if streak < MAX_CONSECUTIVE_SAME_FAILURE {
        log(format!("{kind} #{fid}: {detail}, will retry")).await;
        return;
    }
    let message = match store
        .hold_work(fid, kind, HoldReason::Stuck, detail, None)
        .await
    {
        Ok(true) => format!("{kind} #{fid}: held after {streak} identical failures ({detail})"),
        Ok(false) => format!(
            "{kind} #{fid}: {streak} identical failures ({detail}), but it has left the tier \
             or is already held; nothing held"
        ),
        Err(e) => format!(
            "{kind} #{fid}: {streak} identical failures ({detail}), but holding it failed: \
             {e}; will retry"
        ),
    };
    log(message).await;
}

/// An error whose failure its runner has counted on its work item
/// already ([`repo_sync_failed`], [`runner_failed`],
/// [`engage_prefetch_failed`], [`harvest_prefetch_failed`]), or left
/// uncounted on purpose (a harvest handoff's). The cycle does not
/// count it again as [`CYCLE_ERROR`], which would reset the streak it
/// just extended. Reads exactly as the error it wraps.
#[derive(Debug)]
struct Counted(anyhow::Error);

impl std::fmt::Display for Counted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(&self.0, f)
    }
}

impl std::error::Error for Counted {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        self.0.source()
    }
}

/// Mark `err` as already counted on its work item ([`Counted`]).
fn counted(err: anyhow::Error) -> anyhow::Error {
    anyhow::Error::new(Counted(err))
}

/// Budget gate: check with backend, return the grant or a denied summary.
enum BudgetDecision {
    /// The token bound to enforce — `None` for a job the ramp put no
    /// ceiling on, which then runs under `maxWallS` alone — and the
    /// anticipated cost the ramp reserved to grant it. The job row records
    /// the latter so the inflight reservation can read it back while the
    /// job runs.
    Approved {
        cap: Option<i64>,
        anticipated: i64,
    },
    Denied(Box<CycleSummary>),
}

async fn budget_gate(
    backend: &dyn Backend,
    store: &Store,
    cfg: &Config,
    repo_id: i64,
    kind: JobKind,
    use_override: bool,
    log_prefix: &str,
    finding_id: Option<i64>,
    resume: Option<&ResumePlan>,
) -> anyhow::Result<BudgetDecision> {
    // A continuation that costs no tokens ([`ResumePlan::free`]) only
    // publishes: the window's headroom is no reason to hold it, and a
    // weekly window's reset can be days away.
    if resume.is_some_and(ResumePlan::free) {
        return Ok(BudgetDecision::Approved {
            cap: None,
            anticipated: 0,
        });
    }
    // A resumed attempt costs its context back plus whatever is left of
    // the per-kind typical, not the per-kind typical on its own: the
    // first call re-establishes a transcript that may be far larger than
    // a cold session's floor. Reserving `z` for it would under-reserve
    // by exactly the amount that makes resuming worth doing.
    //
    // Both reservations are floored so that loading context is at most
    // half of what an admitted attempt pays for (`MIN_START_EFFICIENCY`).
    // The floor only decides WHETHER the gate admits the job: the cap a
    // granted job runs under is the window's headroom computed without
    // this job's own reservation, so a larger reservation never shrinks
    // it. What it does is refuse a window too tight to fund the attempt
    // as mostly work, instead of starting one that spends its budget
    // loading context.
    let anticipated = match resume {
        Some(plan) => plan.anticipated,
        None => cold_reservation(
            anticipated_tokens(store, cfg, repo_id, kind)
                .await
                .unwrap_or(0),
        ),
    };
    let outlook = backend.decide(anticipated).await?;
    let verdict = if use_override {
        &outlook.prioritized
    } else {
        &outlook.normal
    };
    match verdict {
        Verdict::Denied { reason, retry_at } => {
            let _ = store
                .log_event("deny", &format!("{log_prefix}: {reason}"), None, finding_id)
                .await;
            Ok(BudgetDecision::Denied(Box::new(CycleSummary {
                kind: Some(kind),
                denied: Some(reason.clone()),
                retry_at: retry_at.as_ref().map(|v| *v as i64),
                ..Default::default()
            })))
        }
        Verdict::Granted {
            cap_tokens: backend_cap,
            ..
        } => Ok(BudgetDecision::Approved {
            // Verbatim: the ramp's headroom IS the budget for this job,
            // and it is the only token bound. A config constant beside it
            // could only ever be a second, static guess at the same
            // quantity — and the one that shipped had drifted below what
            // the jobs it governed cost, killing them on its own.
            cap: *backend_cap,
            anticipated,
        }),
    }
}

/// The chain workspace a job runs in: for a resume, the chain's own,
/// untouched; for a cold job, a new one — after first releasing the trees
/// of the chains its `create_job` superseded.
///
/// Called after the budget gate and after `create_job`, never before: a
/// job that is denied or refused has no workspace, so there is nothing to
/// clean up on those paths. The superseded chains' trees go first, so a
/// finding's work never has two on disk at once (each is a repository
/// and a checkout of its own).
///
/// Takes the clone's permit by value: whatever the runner did to the clone
/// before (a fetch) and the tree made here are one hold, and the runner
/// cannot keep the clone locked while its worker runs. The workspace comes
/// back leased ([`OpenWorkspace`]), from before its tree exists, so
/// nothing releases the tree until the runner closes it.
///
/// `Ok(Err(summary))`: the tree could not be made. The job is recorded
/// `failed` with the reason, and [`crate::workspace::create`] has already
/// removed whatever it made. `Ok(Ok(..))` hands the job back for its
/// runner to end.
async fn open_workspace(
    store: &JobStore,
    (cfg, backend): (&Config, &dyn Backend),
    (permit, repo): (ClonePermit<'_>, &Repo),
    created: CreatedJob,
    resume: Option<&ResumePlan>,
    spec: TreeSpec,
    kind: JobKind,
    log_prefix: &str,
    finding_id: Option<i64>,
) -> anyhow::Result<Result<(OpenWorkspace, String, RunningJob), CycleSummary>> {
    anyhow::ensure!(
        permit.repo_id() == repo.id,
        "{log_prefix}: a permit for repo {} opening a workspace of repo {}",
        permit.repo_id(),
        repo.id
    );
    let _phase = crate::activity::job_phase(JobPhase::PreparingTree);
    let CreatedJob { job, superseded } = created;
    // Boxed: the gate's clones, fetches and checks would otherwise make
    // every runner's future that much larger.
    let job = match Box::pin(lfs_gate(
        (store, cfg, backend),
        (&permit, repo),
        job,
        resume,
        &spec,
        (kind, log_prefix, finding_id),
    ))
    .await?
    {
        Ok(job) => job,
        Err(refused) => return Ok(Err(refused)),
    };
    if let Some(plan) = resume {
        let chain = chain_of(store, plan.workspace.origin_id).await?;
        let ws = OpenWorkspace::lease(&permit, &cfg.work_root, &chain)?;
        // The job repo's view of upstream as the clone has it now
        // (`CloneHold::refresh_job_repo`): a resume rebases onto the
        // default branch as it is. One that cannot be refreshed runs on
        // the refs it has.
        let repo = ws.job_repo();
        let refreshed = permit
            .blocking(move |hold| hold.refresh_job_repo(&repo, 60))
            .await?;
        if let Err(e) = refreshed {
            tracing::warn!("{log_prefix}: job {}: {e}", job.id());
        }
        return Ok(Ok((ws, plan.pinned_sha.clone(), job)));
    }
    let id = job.id();
    for &old in &superseded {
        let origin = chain_of(store, store.resume_origin_job(old).await?).await?;
        crate::workspace::release_if_idle(store, &permit, &cfg.work_root, &origin).await?;
    }
    let ws = OpenWorkspace::lease(&permit, &cfg.work_root, &chain_of(store, id).await?)?;
    let made = {
        let work_root = cfg.work_root.clone();
        permit
            .blocking(move |hold| crate::workspace::create(hold, &work_root, id, &spec))
            .await?
    };
    match made {
        Ok(sha) => {
            store.set_pinned_sha(id, &sha).await?;
            Ok(Ok((ws, sha, job)))
        }
        Err(why) => {
            let note = format!("{TREE_NOT_MADE}: {why}");
            job.fail_unstarted(&note, None).await?;
            let _ = store
                .log_event(
                    "error",
                    &format!("{log_prefix}: job {id} {note}"),
                    Some(id),
                    finding_id,
                )
                .await;
            Ok(Err(CycleSummary {
                kind: Some(kind),
                repo: Some(repo.name.clone()),
                finding_id,
                job_id: Some(id),
                state: Some(JobState::Failed),
                failure: Some(note),
                ..Default::default()
            }))
        }
    }
}

/// [`lfs_check`] at the commit a job's tree is made at (`spec`), or a
/// resumed one's is pinned to. A commit that does not resolve is clear
/// here: making the tree fails on it.
async fn job_lfs(
    permit: &ClonePermit<'_>,
    repo: &Repo,
    resume: Option<&ResumePlan>,
    spec: &TreeSpec,
) -> anyhow::Result<LfsCheck> {
    let pinned = resume.map(|plan| plan.pinned_sha.clone());
    let (spec, branch) = (spec.clone(), repo.default_branch.clone());
    let check = permit
        .blocking(move |hold| {
            let clone = hold.clone_dir();
            pinned
                .or_else(|| crate::workspace::tree_commit(clone, &spec))
                .map_or(LfsCheck::Clear, |commit| lfs_check(clone, &branch, &commit))
        })
        .await?;
    Ok(check)
}

/// The clone, and Git LFS, which hunter does not support, before a job
/// gets a tree. First the clone: made if it is missing (a repo whose clone
/// was removed, or one that never had hunter's own), refused if it is
/// another repository's ([`clone_ready`]). A clone that will not do, or
/// LFS on the default branch, stops the whole repo ([`stop_repo`]: nothing
/// against this work item, the summary is `skipped`); LFS on the job's own
/// commit alone (a PR head, a pinned resume) fails this job as an unmade
/// tree, which its caller counts as any. Either way the job fails
/// unstarted and no tree is made. The job comes back otherwise.
///
/// Also before the tree: a resume whose tree is a worktree (of any
/// clone or checkout: selection gives up one from before job repos,
/// this one became one since), or a job repo whose commits its jail
/// cannot read, fails as an unmade tree ([`resume_tree_unusable`]).
async fn lfs_gate(
    (store, cfg, backend): (&JobStore, &Config, &dyn Backend),
    (permit, repo): (&ClonePermit<'_>, &Repo),
    job: RunningJob,
    resume: Option<&ResumePlan>,
    spec: &TreeSpec,
    (kind, log_prefix, finding_id): (JobKind, &str, Option<i64>),
) -> anyhow::Result<Result<RunningJob, CycleSummary>> {
    // A resumed chain whose tree cannot be worked in, given up.
    let mut unusable = None;
    let check = if let Err(stop) = clone_ready(store, permit).await? {
        LfsCheck::Repo(stop)
    } else if let Some(plan) = resume
        && let Some(why) = resume_tree_unusable(permit, plan).await?
    {
        unusable = Some(plan);
        LfsCheck::Job(why)
    } else {
        // Checked at the default branch as last fetched; before that stops
        // the repo, once more after a fetch: a job that makes its tree
        // without fetching (a fix) must not stop a repo whose LFS is gone
        // upstream (a restart's re-check). A fetch that fails leaves what
        // was last fetched to go by.
        match job_lfs(permit, repo, resume, spec).await? {
            LfsCheck::Repo(_) => {
                if let Err(why) = fetch_origin(permit, Fetcher::Job).await {
                    tracing::debug!("{log_prefix}: fetching before the tree: {why}");
                }
                job_lfs(permit, repo, resume, spec).await?
            }
            check => check,
        }
    };
    let id = job.id();
    let summary = CycleSummary {
        kind: Some(kind),
        repo: Some(repo.name.clone()),
        finding_id,
        job_id: Some(id),
        state: Some(JobState::Failed),
        ..Default::default()
    };
    match check {
        LfsCheck::Clear => Ok(Ok(job)),
        LfsCheck::Repo(stop) => {
            job.fail_unstarted(&stop.detail, None).await?;
            Ok(Err(stop_repo(
                store,
                (cfg, backend),
                (repo, kind),
                stop,
                summary,
            )
            .await))
        }
        LfsCheck::Job(why) => {
            let note = format!("{TREE_NOT_MADE}: {why}");
            job.fail_unstarted(&note, None).await?;
            let _ = store
                .log_event(
                    "error",
                    &format!("{log_prefix}: job {id} {note}"),
                    Some(id),
                    finding_id,
                )
                .await;
            if let Some(plan) = unusable {
                end_unusable_chain(store, plan, &note).await;
            }
            Ok(Err(CycleSummary {
                failure: Some(note),
                ..summary
            }))
        }
    }
}

/// Make `repo`'s clone if it is missing and refuse another repository's
/// ([`clone_ready`]), before a job about to fetch into it has a job row:
/// what every fetch of a finding's work or a PR review passes first, so a
/// clone that will not do is the repo's failure whichever of its jobs met
/// it, never one of its work item's. `Ok(Some(summary))` ends the cycle
/// there ([`stop_repo`]).
async fn clone_gate(
    store: &JobStore,
    net: (&Config, &dyn Backend),
    (permit, repo): (&ClonePermit<'_>, &Repo),
    (kind, finding_id): (JobKind, Option<i64>),
) -> anyhow::Result<Option<CycleSummary>> {
    let Err(stop) = clone_ready(store, permit).await? else {
        return Ok(None);
    };
    let summary = CycleSummary {
        kind: Some(kind),
        repo: Some(repo.name.clone()),
        finding_id,
        ..Default::default()
    };
    Ok(Some(
        stop_repo(store, net, (repo, kind), stop, summary).await,
    ))
}

/// Stop `repo` for `stop`, which a `kind` job of it met, and end the job's
/// cycle with `summary`: counted on the repo's `sync`, as a hunt's sync
/// failure is ([`repo_sync_failed`]), so every tier of the repo waits out a
/// pause or the hold ([`stopped_repos`]); or not at all while a host of the
/// repo is unreachable and the network can be the cause (an offline
/// denial). `skipped`, so no runner counts it against its work item too.
/// The only way a finding's work or a PR review counts on the `sync`.
async fn stop_repo(
    store: &JobStore,
    (cfg, backend): (&Config, &dyn Backend),
    (repo, kind): (&Repo, JobKind),
    stop: RepoStop,
    summary: CycleSummary,
) -> CycleSummary {
    if stop.key.network()
        && let Some(host) = unreachable_now(cfg, &repo.url, backend).await
    {
        let denied = offline_denial(store, kind, summary.finding_id, summary.job_id, host).await;
        return CycleSummary {
            repo: summary.repo,
            state: summary.state,
            skipped: Some(stop.detail),
            ..denied
        };
    }
    record_repo_failure(
        RepoStreak::Sync(store),
        (repo.id, &repo.name),
        None,
        stop.key.as_str(),
        &stop.detail,
        HoldReason::Stuck,
    )
    .await;
    CycleSummary {
        skipped: Some(stop.detail),
        ..summary
    }
}

/// Give up `plan`'s chain, whose tree cannot be worked in: its checkpoint
/// is dropped, with its `resume` event, so its work starts fresh on its
/// next turn rather than resuming into the same tree again.
async fn end_unusable_chain(store: &JobStore, plan: &ResumePlan, why: &str) {
    let msg = format!(
        "resume {} {}: giving up the chain ({why})",
        plan.kind, plan.repo
    );
    let dropped = match (plan.kind, plan.finding_id) {
        (JobKind::Finding(kind), Some(fid)) => {
            store
                .drop_checkpoint(fid, kind, plan.predecessor_id, &msg)
                .await
        }
        (JobKind::Repo(kind), _) => {
            store
                .drop_repo_checkpoint(plan.repo_id, kind, plan.predecessor_id, &msg)
                .await
        }
        // A PR review has no checkpoint.
        (JobKind::Finding(_), None) | (JobKind::Pr(_), _) => return,
    };
    if let Err(e) = dropped {
        tracing::warn!("{msg}: dropping the checkpoint: {e}");
    }
}

/// Why a resumed chain's tree cannot be worked in, found before any
/// worker runs: a worktree (made before job repos), not a job repo of its
/// own; or a job repo whose `HEAD` or the commit the chain is pinned to
/// its jail cannot read, the objects it borrows from the repo's clone gone
/// (the clone was removed and made again since, from an origin that no
/// longer has them). `None` for a tree that is gone, which is made
/// afresh, or one the jail could not look at: no verdict on the tree, and
/// the attempt goes on, the jail's failure, if it lasts, failing the
/// attempt's later git and its worker's sandbox, each counted as such.
async fn resume_tree_unusable(
    permit: &ClonePermit<'_>,
    plan: &ResumePlan,
) -> anyhow::Result<Option<String>> {
    let tree = plan.workspace.tree.clone();
    if crate::workspace::is_worktree(&tree) {
        return Ok(Some(format!(
            "the chain's tree {} is a worktree, not a job repo of its own",
            tree.display()
        )));
    }
    let repo = plan.workspace.job_repo();
    let pinned = plan.pinned_sha.clone();
    let unread = permit
        .blocking(move |_| repo.unreadable_commits(&["HEAD", &pinned], 30))
        .await?;
    Ok(unread.map(|unread| {
        format!(
            "the chain's tree {} cannot read {unread}: the objects it borrows from the repo's \
             clone {} are gone (made again since the chain began)",
            tree.display(),
            permit.clone_dir().display()
        )
    }))
}

/// Chain `origin_id` as the store names it, for leasing or releasing its
/// tree. Every caller names a job it read a moment ago, so a missing row
/// is a fault.
async fn chain_of(store: &Store, origin_id: i64) -> anyhow::Result<crate::store::ChainRef> {
    store
        .chain_ref(origin_id)
        .await?
        .ok_or_else(|| anyhow::anyhow!("chain {origin_id}: no job has that id"))
}

/// Release a chain's tree once its job has ended, unless the job table
/// says the chain is still `running` or `suspended` — a suspension is a
/// pause, and its tree is the state the resume continues — or another
/// runner holds it (an engage whose harvest it handed the tree to).
///
/// Best effort: a tree that could not be released is picked up by the
/// sweep before the next cycle.
async fn close_workspace(lane: &mut Lane, ws: OpenWorkspace) {
    let tree = ws.tree.clone();
    if let Err(e) = ws.close(lane).await {
        tracing::warn!("releasing {}: {e}", tree.display());
    }
}

/// Log a failed store write the job deliberately continues past.
///
/// These writes sit mid-job, ahead of steps that must still run —
/// releasing a fix claim or a recheck's, releasing the tree, retiring the
/// job row — so aborting with `?` would trade one inconsistency for a
/// worse one, such as a finding left `fixing` until a settle. Continuing
/// is intended; doing so without a trace is not. Logged through `tracing`
/// rather than `log_event`: a store that just refused a write is the
/// least likely place for the record of that refusal to land.
///
/// Returns the value on success, so a write that also reports something
/// (an attempt streak, the recorded job state) keeps its caller's
/// fallback for the failure case.
fn log_write_failure<T, E: std::fmt::Display>(
    result: Result<T, E>,
    what: std::fmt::Arguments<'_>,
) -> Option<T> {
    result
        .inspect_err(
            |e| tracing::error!(error = %format_args!("{e:#}"), "store write failed: {what}"),
        )
        .ok()
}

/// Make `transition` on `fid` for a job or the PR sync, which continues
/// whatever the outcome; `true` when it was made. A failed write is logged
/// as [`log_write_failure`] logs one. A conflict, the finding no longer
/// being where the change starts, is logged as a `kind` event: it records
/// that something else decided the finding in between, and that decision
/// stands. `#[must_use]`, as [`Moved`]: whatever a caller records about
/// the change it records only when the change was made.
#[must_use]
async fn make_transition(
    store: &Store,
    fid: i64,
    job: Option<i64>,
    kind: &str,
    transition: &Transition<'_>,
) -> bool {
    match store.transition(fid, transition).await {
        Ok(Moved::Applied) => true,
        Ok(Moved::Conflict { now }) => {
            log_conflict(store, fid, job, kind, transition, now).await;
            false
        }
        Err(e) => {
            let (from, to) = (transition.from(), transition.to());
            log_write_failure::<(), _>(Err(e), format_args!("#{fid}: status {from} -> {to}"));
            false
        }
    }
}

/// Log as a `kind` event that `transition` was not made on `fid` because
/// the finding is at `now` instead: something else decided it in between,
/// and that decision stands.
async fn log_conflict(
    store: &Store,
    fid: i64,
    job: Option<i64>,
    kind: &str,
    transition: &Transition<'_>,
    now: Option<FindingStatus>,
) {
    log_not_moved(
        store,
        fid,
        job,
        kind,
        (transition.from(), transition.to()),
        now,
    )
    .await;
}

/// [`log_conflict`] for any `from -> to` edge, a fix claim's included.
async fn log_not_moved(
    store: &Store,
    fid: i64,
    job: Option<i64>,
    kind: &str,
    (from, to): (impl std::fmt::Display, impl std::fmt::Display),
    now: Option<FindingStatus>,
) {
    let now = now.map_or_else(|| "gone".to_owned(), |s| format!("'{s}'"));
    let _ = store
        .log_event(
            kind,
            &format!("#{fid} not moved {from} -> {to}: it is {now} now"),
            job,
            Some(fid),
        )
        .await;
}

/// End `pr` for the PR sync ([`PrSyncPass::end_pr`]), recording it in
/// `pr_state` with the finding's move: a failed write is an `error` event
/// and a sync error, and leaves the finding `pr_open` with its `pr_state`
/// unchanged, so the next sync retries both. A conflict, or a finding that
/// has shipped another PR since sync listed it, is logged as a `kind`
/// event and left to whatever moved it; `true` only when the end was made.
async fn sync_pr_end(
    pass: &PrSyncPass,
    fid: i64,
    kind: &str,
    pr: &PrRef,
    ending: PrEnding<'_>,
    summary: &mut SyncResult,
) -> bool {
    let store = pass.store();
    match pass.end_pr(fid, pr, ending).await {
        Ok(PrEnded::Applied) => true,
        Ok(PrEnded::Conflict { now }) => {
            log_not_moved(store, fid, None, kind, (ending.from(), ending.to()), now).await;
            false
        }
        Ok(PrEnded::OtherPr) => {
            let _ = store
                .log_event(
                    kind,
                    &format!(
                        "#{fid} PR #{} seen {}, not recorded: the finding has another PR now",
                        pr.number(),
                        ending.to()
                    ),
                    None,
                    Some(fid),
                )
                .await;
            false
        }
        Err(err) => {
            let _ = store
                .log_event(
                    "error",
                    &format!(
                        "sync #{fid}: PR {} but not recorded: {err} (the next sync retries)",
                        ending.to()
                    ),
                    None,
                    Some(fid),
                )
                .await;
            summary.errors += 1;
            false
        }
    }
}

/// The failure keys of a hunt's or scan's worker run (WORK-MODEL.md §17).
/// A worker that did not finish is counted as `worker <state>`.
const NO_FINDINGS_FILE: &str = "no findings file";
const INVALID_ENTRIES: &str = "invalid entries";

/// What a hunt's or scan's attempt amounts to for its work item: a pause,
/// the work's outcome, or a failure with its key and detail. The outcome is
/// a worker that finished and wrote its output file with no invalid entry.
/// An empty outcome is a failure: no file, or a file with invalid entries,
/// whose valid entries are still filed.
enum RepoAttempt {
    Paused,
    Succeeded,
    Failed { key: String, detail: String },
}

fn repo_attempt(
    state: JobState,
    ingest: Option<&IngestResult>,
    out_path: &Path,
    rr: &RunResult,
) -> RepoAttempt {
    match (state, ingest) {
        (JobState::Suspended, _) => RepoAttempt::Paused,
        (JobState::Done, Some(counts)) if counts.invalid == 0 => RepoAttempt::Succeeded,
        (JobState::Done, Some(counts)) => RepoAttempt::Failed {
            key: INVALID_ENTRIES.to_owned(),
            detail: format!("{}: {} invalid entries", out_path.display(), counts.invalid),
        },
        (JobState::Done, None) => RepoAttempt::Failed {
            key: NO_FINDINGS_FILE.to_owned(),
            detail: format!("the worker finished without writing {}", out_path.display()),
        },
        (state, _) => RepoAttempt::Failed {
            key: format!("worker {state}"),
            detail: format!(
                "worker {state}\n\n{}",
                crate::util::tail(&rr.stdout_tail, 500)
            ),
        },
    }
}

/// Count a hunt's or scan's failed attempt `job` on its work item, and say
/// so in the cycle's summary: held at the limit, else retried.
async fn count_repo_attempt(
    store: &JobStore,
    repo: &Repo,
    (kind, job): (RepoJobKind, i64),
    (key, detail): (&str, &str),
    summary: &mut CycleSummary,
) {
    let held = record_repo_failure(
        RepoStreak::Job(store, kind),
        (repo.id, &repo.name),
        Some(job),
        key,
        detail,
        HoldReason::Stuck,
    )
    .await;
    summary.failure = Some(detail.to_owned());
    summary.outcome = Some(if held { "held" } else { "retry" }.into());
}

/// Count a hunt or scan whose tree could not be made ([`open_workspace`]
/// has failed its job and logged why) as a failure of its work under the
/// fixed [`TREE_NOT_MADE`], git's reason as the detail, as for every
/// finding kind (WORK-MODEL.md §7, G9).
async fn count_unmade_repo_tree(
    store: &JobStore,
    repo: &Repo,
    (kind, job): (RepoJobKind, i64),
    mut summary: CycleSummary,
) -> CycleSummary {
    if summary.skipped.is_some() {
        // Counted on the repo's `sync` (Git LFS), not on this work.
        return summary;
    }
    let note = summary.failure.take().unwrap_or_default();
    count_repo_attempt(
        store,
        repo,
        (kind, job),
        (TREE_NOT_MADE, &note),
        &mut summary,
    )
    .await;
    summary
}

/// `repo`'s `kind` work succeeded: its streak ends.
async fn repo_succeeded(store: &JobStore, repo: &Repo, kind: RepoJobKind) {
    log_write_failure(
        store.repo_work_succeeded(repo.id, kind.into()).await,
        format_args!("repo {}: ending the {kind} streak", repo.id),
    );
}

/// The findings a cold repo-level prompt hands its worker: those of each
/// of `types` already rejected or declined, each with its verdict's
/// anchor, and those still on file.
///
/// Any read failing is an error, never an empty list: a worker told
/// that nothing is settled spends a metered run rediscovering findings an
/// operator already turned down. Callers load these before the budget
/// gate so a failed read refuses the job before anything is reserved,
/// written or spawned.
async fn prior_findings(
    store: &Store,
    rid: i64,
    types: &[&str],
    label: &str,
) -> anyhow::Result<(Vec<crate::suppression::Suppressed>, Vec<Finding>)> {
    let mut suppressed = Vec::new();
    let mut known = Vec::new();
    for &ft in types {
        suppressed.extend(
            crate::suppression::suppressed(store, rid, ft)
                .await
                .with_context(|| format!("{label}: loading suppressed {ft} findings"))?,
        );
        known.extend(
            store
                .known_active(rid, ft)
                .await
                .with_context(|| format!("{label}: loading known {ft} findings"))?,
        );
    }
    Ok((suppressed, known))
}

/// A scan's workspace for its worker run: its findings file `out_path`
/// and the reconfirmation file beside it
/// (`suppression::reconfirmed_path`), the two files outside the
/// workspace its playbook names, declared as the run's outputs. The
/// sandbox shows a worker no undeclared file of `<work_root>/out`, so a
/// file left out here would never reach the daemon.
fn scan_workspace(ws: &Workspace, out_path: &Path) -> Workspace {
    ws.writing(out_path.to_owned())
        .writing(crate::suppression::reconfirmed_path(out_path))
}

/// Run a hunt job (`scheduler.run_hunt`).
///
/// A resumed `attempt` continues a suspended one: no sync, the diff
/// range ending at the chain's pinned commit, the same ingest and the
/// same watermark rule, but the worker is handed its own transcript and
/// a one-line "carry on" instead of a fresh playbook.
#[allow(
    clippy::too_many_lines,
    reason = "linear job pipeline: sync, resolve diff range, gate budget, \
              run the worker, ingest. The steps share a dozen locals and \
              each early-returns a `CycleSummary`, so helper extraction \
              would only move the same state behind argument lists"
)]
pub async fn run_hunt(
    scope: &CycleScope<'_>,
    lane: &mut Lane,
    cfg: &Config,
    attempt: Attempt<'_, kind::Hunt>,
    backend: &dyn Backend,
) -> anyhow::Result<CycleSummary> {
    // Git's empty tree — the implicit parent of all root commits.
    // Using this as diff base includes the root commit itself.
    const EMPTY_TREE: &str = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";

    let (repo, resume) = (attempt.subject(), attempt.plan());
    let store = scope.store();
    let rid = repo.id;
    let rname = &repo.name;
    let rpath = PathBuf::from(&repo.path);
    // The clone is this hunt's from its fetch to its tree being made
    // (`open_workspace` takes the permit).
    let permit = lane.lock_clone(repo.id).await?;
    // The full re-hunt request this hunt answers, if one was pending when
    // the repo row was read; a request landing after that is another hunt's.
    let request = repo.full_hunt_requested_at;

    // The commit this chain reviews up to. Cold: the freshly fetched tip
    // of the default branch, which the chain's tree is created at below.
    // Resume: the commit the chain's tree was created at, however far the
    // default branch has moved since — nothing is fetched or checked out
    // for a resume. Both the diff range and the watermark written on Done
    // come from this, so the watermark always names the commit the worker
    // actually reviewed and never marks as hunted a commit that was not in
    // the range.
    let head = if let Some(plan) = resume {
        plan.pinned_sha.clone()
    } else {
        match sync_to_tip(store, &permit, repo).await? {
            Ok(tip) => tip,
            Err(failure) => {
                // Let go before `repo_sync_failed` probes the network: a
                // URL update, the sweep or a delete need not wait it out.
                drop(permit);
                // The attempt is over before it had a job. It still answers
                // the request's place in the queue, or a fetch that keeps
                // failing would put this hunt first in every cycle.
                if let Some(r) = request {
                    log_write_failure(
                        store.mark_full_hunt_attempted(rid, r).await,
                        format_args!("repo {rid}: marking full-hunt request {r} attempted"),
                    );
                }
                return repo_sync_failed(store, (cfg, backend), repo, RepoJobKind::Hunt, failure)
                    .await;
            }
        }
    };
    let rp_str = rpath.to_string_lossy().to_string();

    let last = repo
        .last_hunt_sha
        .as_deref()
        .map(std::borrow::ToOwned::to_owned);
    let last_full = repo.last_full_hunt_at;
    let requested = request.is_some();
    let rehunt_interval_ms = cfg.hunt_rehunt_days * 86_400_000;
    // Both of the decisions below answer "should this work START", and
    // on a resume that question was settled in an earlier cycle. Firing
    // a full re-hunt here — periodic or requested — would re-scope work
    // already in flight, and the no-new-commits skip would abandon a live
    // session.
    //
    // Due once the interval has passed, `>=` like the rotation's own
    // intervals (`rotation_kind`). The two differ only in the one
    // millisecond where the elapsed time equals the interval, which no
    // test can hit, so a strict `>` here is a surviving mutant rather
    // than a decision.
    let rehunt_due = resume.is_none()
        && (requested || last_full.is_some_and(|lf| (now_ms() - lf) >= rehunt_interval_ms));
    // The scope is this hunt's alone: the watermark stays in the repo row
    // until a hunt succeeds and moves it. Clearing it here, as this used
    // to, lost it to every full hunt the budget denied or that failed.
    let last = if rehunt_due {
        let why = if requested {
            "requested".to_owned()
        } else {
            format!("{}d interval", cfg.hunt_rehunt_days)
        };
        let _ = store
            .log_event(
                "hunt",
                &format!("{rname}: full re-hunt triggered ({why})"),
                None,
                None,
            )
            .await;
        None
    } else {
        last
    };
    // A resume keeps the scope its chain started with, which the chain's
    // jobs carry (`full_history`): the repo row that decided it may have
    // changed since, and its watermark is never cleared for a full chain,
    // so a full chain's resume reads past it. For a chain from before that
    // column: starting a full re-hunt used to clear the watermark of a repo
    // that had had a full hunt, so a resume finding none there is
    // continuing one.
    let resumed_full = match resume {
        Some(plan) => {
            store.job_full_history(plan.predecessor_id).await?
                || (last.is_none() && last_full.is_some())
        }
        None => false,
    };
    let last = if resumed_full { None } else { last };
    if resume.is_none() && last.as_deref() == Some(&head) {
        // The watermark is what makes the next pick move on; a skip that
        // failed to record it would be re-picked at once (a skipped cycle
        // restarts immediately), so the failure goes to the error path.
        store.set_last_hunt(rid, &head).await?;
        // Nothing to review is the hunt's outcome too.
        repo_succeeded(store, repo, RepoJobKind::Hunt).await;
        let _ = store
            .log_event(
                "hunt",
                &format!(
                    "{rname}: no new commits since {} -- skipped",
                    &head[..12.min(head.len())]
                ),
                None,
                None,
            )
            .await;
        return Ok(CycleSummary {
            kind: Some(RepoJobKind::Hunt.into()),
            skipped: Some("no new commits".into()),
            head: Some(head),
            ..Default::default()
        });
    }
    let (diff_range, scope_note) = if let Some(ref l) = last {
        // Incremental: only commits since last hunt
        (
            format!("{l}..{head}"),
            format!(
                "Commits since the last completed hunt ({}).",
                &l[..12.min(l.len())]
            ),
        )
    } else if rehunt_due || resumed_full {
        // Full re-hunt: complete history including root commit
        let why = if requested { "Requested" } else { "Periodic" };
        (
            format!("{EMPTY_TREE}..{head}"),
            format!("{why} full re-hunt: complete history including root commit."),
        )
    } else {
        // First hunt: last 3 weeks or 30 commits (bounded)
        let rps = rp_str.clone();
        let h = head.clone();
        let (_rc, base) = crate::child::spawn_blocking(move || {
            Unheld::LastBefore {
                rev: &h,
                before: "3 weeks ago",
            }
            .run(Path::new(&rps), 30)
        })
        .await
        .unwrap_or((127, String::new()));
        let base = base.trim().to_owned();
        if base.is_empty() || base == head {
            let rps = rp_str.clone();
            let h = head.clone();
            let base2 = crate::child::spawn_blocking(move || {
                crate::workspace::resolve(Path::new(&rps), &format!("{h}~30"))
            })
            .await
            .ok()
            .flatten();
            match base2 {
                // Very small repo — scan from root
                None => (
                    format!("{EMPTY_TREE}..{head}"),
                    "First hunt for this repo: the full history (small repo).".to_owned(),
                ),
                Some(base2) => (
                    format!("{base2}..{head}"),
                    format!(
                        "First hunt for this repo: the last 30 commits (base {}).",
                        &base2[..12.min(base2.len())]
                    ),
                ),
            }
        } else {
            (
                format!("{base}..{head}"),
                format!(
                    "First hunt for this repo: the last ~3 weeks (base {}).",
                    &base[..12.min(base.len())]
                ),
            )
        }
    };
    // Whether this chain reviews the complete history — a full re-hunt, or
    // the first hunt of a repo small enough to take whole. Such a chain
    // records a full hunt when it finishes and answers a full re-hunt
    // request; failing to record it would start the same full pass over
    // again on the next cold hunt.
    let full_scope = diff_range.starts_with(EMPTY_TREE);

    // A resume hands its worker a "carry on", not a playbook, so it reads
    // neither list.
    let (suppressed, known) = if resume.is_some() {
        (Vec::new(), Vec::new())
    } else {
        let types = [FindingType::Bug.as_str()];
        prior_findings(store, rid, &types, &format!("hunt {rname}")).await?
    };

    let (cap, anticipated) = match budget_gate(
        backend,
        store,
        cfg,
        rid,
        RepoJobKind::Hunt.into(),
        false,
        &format!("hunt {rname}"),
        None,
        resume,
    )
    .await?
    {
        BudgetDecision::Approved { cap, anticipated } => (cap, anticipated),
        BudgetDecision::Denied(d) => return Ok(*d),
    };

    let created = match scope
        .create_job(
            resume.map_or(
                JobStart::fresh_repo(RepoJobKind::Hunt, rid),
                ResumePlan::start,
            ),
            cap,
            Some(anticipated),
        )
        .await
    {
        Ok(j) => j,
        Err(e) => return job_refused(RepoJobKind::Hunt.into(), rname, e),
    };
    let job = created.job.id();
    if resume.is_none() {
        if full_scope {
            // Before the worker runs, so a suspension carries it to the
            // resume. Best-effort like the job's other bookkeeping: a
            // resume that cannot read it falls back to the watermark
            // heuristic, and the request stays pending for another pass.
            log_write_failure(
                store.mark_full_history(job, request).await,
                format_args!("job {job}: marking full-history scope"),
            );
        }
        if let Some(r) = request {
            log_write_failure(
                store.mark_full_hunt_attempted(rid, r).await,
                format_args!("repo {rid}: marking full-hunt request {r} attempted"),
            );
        }
    }
    let (ws, pinned, running) = match open_workspace(
        store,
        (cfg, backend),
        (permit, repo),
        created,
        resume,
        TreeSpec::Detached { at: head.clone() },
        RepoJobKind::Hunt.into(),
        &format!("hunt {rname}"),
        None,
    )
    .await?
    {
        Ok(opened) => opened,
        Err(failed) => {
            return Ok(count_unmade_repo_tree(store, repo, (RepoJobKind::Hunt, job), failed).await);
        }
    };
    // A resumed worker is still writing to the path its ORIGINAL prompt
    // named, so the attempt that ingests has to look there. Using this
    // job's own id would find nothing, advance no watermark, and put the
    // same work back in the rotation next cycle.
    let out_job = resume.map_or(job, |r| r.origin_job_id);
    let out_path = cfg
        .work_root
        .join("out")
        .join(format!("job{out_job}.findings.json"));
    let _ = std::fs::create_dir_all(out_path.parent().unwrap_or(Path::new(".")));

    let suppressions = crate::suppression::suppression_list(repo, suppressed, &pinned).await;
    let repo_notes = Store::repo_notes(&cfg.work_root, rid);
    let prompt = match resume {
        Some(plan) => resume_prompt(RepoJobKind::Hunt.into(), plan),
        None => playbooks::build_hunt_prompt(
            &cfg.root,
            repo,
            &ws.tree,
            &diff_range,
            &scope_note,
            &suppressions,
            &known,
            &out_path,
            cfg.hunt_max_findings,
            &repo_notes,
        )?,
    };
    let model = cfg.model_for("hunt");
    let rr = match backend
        .run(
            &scan_workspace(&ws, &out_path),
            &prompt,
            cap,
            cfg.hunt_max_wall_s,
            JobClass::Hunt,
            resume.map(|r| r.session_file.as_path()),
        )
        .await
    {
        Ok(rr) => rr,
        Err(e) => {
            let ran = (WorkOf::Repo(RepoJobKind::Hunt, repo), running);
            let denied = runner_failed(store, (cfg, backend, &repo.url), ran, &e).await;
            close_workspace(lane, ws).await;
            return denied.ok_or_else(|| counted(e));
        }
    };
    let ran = (WorkOf::Repo(RepoJobKind::Hunt, repo), running);
    let running = match held_unstarted(store, cfg, backend, &repo.url, ran, &rr).await {
        ControlFlow::Continue(running) => running,
        ControlFlow::Break(denied) => {
            close_workspace(lane, ws).await;
            return Ok(denied);
        }
    };
    let state = log_write_failure(
        record_job(store, running, &rr, model, resume)
            .await
            .map(|r| r.state()),
        format_args!("job {job}: recording outcome"),
    )
    .unwrap_or(JobState::Failed);

    let mut summary = CycleSummary {
        kind: Some(RepoJobKind::Hunt.into()),
        repo: Some(rname.to_owned()),
        job_id: Some(job),
        state: Some(state),
        diff_range: Some(diff_range.clone()),
        tokens_new: Some(rr.tokens_new),
        head: Some(head.clone()),
        full_rehunt: Some(full_scope),
        ..Default::default()
    };

    let counts = if out_path.exists() {
        let counts = ingest_scan_findings(
            store,
            rid,
            &out_path,
            EntryTypes::Fixed(FindingType::Bug),
            job,
        )
        .await;
        let _ = store
            .log_event(
                "hunt",
                &format!(
                    "{rname}: job {job} {state} over {}... +{} new / {} dup ({} reopened) / {} invalid ({} tok)",
                    &diff_range[..25.min(diff_range.len())],
                    counts.inserted,
                    counts.duplicates,
                    counts.reopened,
                    counts.invalid,
                    rr.tokens_new
                ),
                Some(job),
                None,
            )
            .await;
        Some(counts)
    } else {
        let _ = store
            .log_event(
                "hunt",
                &format!(
                    "{rname}: job {job} {state}, no findings file ({} tok)",
                    rr.tokens_new
                ),
                Some(job),
                None,
            )
            .await;
        None
    };
    match repo_attempt(state, counts.as_ref(), &out_path, &rr) {
        RepoAttempt::Succeeded => {
            // The chain's pinned commit, never the clone's current tip:
            // see where `head` is resolved.
            log_write_failure(
                store.set_last_hunt(rid, &pinned).await,
                format_args!("repo {rid}: last-hunt sha -> {pinned}"),
            );
            if full_scope || last_full.is_none() {
                log_write_failure(
                    store.set_last_full_hunt(rid).await,
                    format_args!("repo {rid}: recording last full hunt"),
                );
            }
            if full_scope {
                log_write_failure(
                    store.settle_full_hunt_request(rid, job).await,
                    format_args!("repo {rid}: settling full-hunt request for job {job}"),
                );
            }
            repo_succeeded(store, repo, RepoJobKind::Hunt).await;
        }
        RepoAttempt::Failed { key, detail } => {
            count_repo_attempt(
                store,
                repo,
                (RepoJobKind::Hunt, job),
                (&key, &detail),
                &mut summary,
            )
            .await;
        }
        RepoAttempt::Paused => {}
    }
    summary.ingest = counts;
    crate::suppression::apply_reconfirmations(
        store,
        repo,
        &[FindingType::Bug.as_str()],
        &out_path,
        &pinned,
    )
    .await;
    close_workspace(lane, ws).await;
    Ok(summary)
}

/// Handle a recheck that failed to produce a valid verdict: `failure` is
/// the streak key that identical failures share, `detail` describes this
/// one in the events and the hold (for a given-up chain, also why it was
/// given up). The [`MAX_CONSECUTIVE_SAME_FAILURE`]th identical failure holds
/// the recheck for the operator as `at_limit` ([`Store::hold_work`]) —
/// `stuck`, or `gave_up` when the give-up ceiling's failure completed the
/// streak — with `job` as its checkpoint if a worker ran in it; `None`
/// for one that failed before its job existed. The finding
/// stays `rechecking`: sent back to `new` it looked exactly like a finding
/// nobody had rechecked.
async fn handle_recheck_failure(
    store: &JobStore,
    summary: &mut CycleSummary,
    fid: i64,
    job: Option<i64>,
    failure: &str,
    detail: &str,
    at_limit: HoldReason,
    override_mode: Option<BudgetOverride>,
) -> CycleSummary {
    let log = |message: String| async move {
        let _ = store.log_event("recheck", &message, job, Some(fid)).await;
    };
    let attempt = job.map_or_else(String::new, |job| format!("job {job} "));
    summary.outcome = Some("requeued".into());
    match store
        .record_work_failure(fid, FindingJobKind::Recheck, failure)
        .await
    {
        Ok(None) => {
            log(format!(
                "#{fid}: {attempt}{detail} -- not counted: it is no longer rechecking"
            ))
            .await;
        }
        Err(e) => {
            log(format!(
                "#{fid}: {attempt}{detail} -- will retry (not counted: {e})"
            ))
            .await;
        }
        Ok(Some(streak)) if streak < MAX_CONSECUTIVE_SAME_FAILURE => {
            log(format!("#{fid}: {attempt}{detail} -- will retry")).await;
        }
        Ok(Some(streak)) => match store
            .hold_work(fid, FindingJobKind::Recheck, at_limit, detail, job)
            .await
        {
            Ok(true) => {
                log(format!(
                    "#{fid} held after {streak} identical failures ({detail})"
                ))
                .await;
                summary.outcome = Some("held".into());
                summary.attempts = Some(streak);
            }
            Ok(false) => {
                log(format!(
                    "#{fid} {streak} identical failures ({detail}), but it is no longer \
                     rechecking; nothing held"
                ))
                .await;
            }
            Err(e) => {
                log(format!(
                    "#{fid} {streak} identical failures ({detail}), but holding it failed: {e}; \
                     will retry"
                ))
                .await;
            }
        },
    }
    clear_once_override(store, fid, override_mode).await;
    summary.clone()
}

/// Run a recheck job (`scheduler.run_recheck`).
#[allow(
    clippy::too_many_lines,
    reason = "linear job pipeline whose verdict dispatch is a single match \
              over the worker's reply; every arm needs the same surrounding \
              locals (fid, job, summary, override_mode)"
)]
pub async fn run_recheck(
    scope: &CycleScope<'_>,
    lane: &mut Lane,
    cfg: &Config,
    attempt: Attempt<'_, kind::Recheck>,
    backend: &dyn Backend,
) -> anyhow::Result<CycleSummary> {
    #[derive(Debug, Clone)]
    enum RecheckOutcome {
        Confirmed,
        Stale,
        Invalid,
        Unknown(String),
    }

    impl<'de> serde::Deserialize<'de> for RecheckOutcome {
        fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
            let s = String::deserialize(d)?;
            Ok(match s.as_str() {
                "confirmed" => Self::Confirmed,
                "stale" => Self::Stale,
                "invalid" => Self::Invalid,
                _ => Self::Unknown(s),
            })
        }
    }

    #[derive(Debug, Default, Deserialize)]
    struct RecheckVerdict {
        #[serde(default)]
        verdict: Option<RecheckOutcome>,
        #[serde(default)]
        reason: Option<String>,
        #[serde(default)]
        updated_summary: Option<String>,
        #[serde(default)]
        updated_detail: Option<String>,
        #[serde(default)]
        updated_confidence: Option<f64>,
        #[serde(default)]
        updated_severity: Option<String>,
        /// For `invalid`: the condition in the current code that makes the
        /// finding wrong, and the paths it rests on ([`crate::suppression`]).
        #[serde(default)]
        holds_while: Option<String>,
        #[serde(default, deserialize_with = "crate::suppression::de_paths")]
        depends_on: Vec<String>,
    }

    let (finding, resume) = (attempt.subject(), attempt.plan());
    let store = scope.store();
    let fid = finding.id;
    if finding.status != FindingStatus::Rechecking {
        return Ok(CycleSummary {
            kind: Some(FindingJobKind::Recheck.into()),
            skipped: Some(format!(
                "finding #{fid} is {}, not rechecking",
                finding.status
            )),
            ..Default::default()
        });
    }
    let Ok(Some(repo)) = store.get_repo_by_id(finding.repo_id).await else {
        let _ = store
            .log_event(
                "error",
                &format!("recheck #{fid}: repo {} missing", finding.repo_id),
                None,
                Some(fid),
            )
            .await;
        anyhow::bail!("repo missing");
    };
    let permit = lane.lock_clone(repo.id).await?;
    // Never on a resume: a resumed chain continues in its own tree, and
    // nothing is fetched for it. A clone that cannot be made, or is
    // another repository's, is the repo's ([`clone_gate`]).
    if resume.is_none()
        && let Some(stopped) = clone_gate(
            store,
            (cfg, backend),
            (&permit, &repo),
            (FindingJobKind::Recheck.into(), Some(fid)),
        )
        .await?
    {
        return Ok(stopped);
    }
    if resume.is_none()
        && let Err(detail) = fetch_origin(&permit, Fetcher::Job).await
    {
        if let Some(host) = unreachable_now(cfg, &repo.url, backend).await {
            return Ok(offline_denial(
                store,
                FindingJobKind::Recheck.into(),
                Some(fid),
                None,
                host,
            )
            .await);
        }
        let _ = store
            .log_event(
                "error",
                &format!("recheck #{fid}: {detail}"),
                None,
                Some(fid),
            )
            .await;
        // Counted under the sync's fixed key, as a failed recheck: an
        // uncounted one stayed `rechecking`, and the recheck tier, which
        // outranks fixes, resumes and the repo rotation, took it again every
        // cycle. No worker ran, so a one-shot override is not spent.
        handle_recheck_failure(
            store,
            &mut CycleSummary::default(),
            fid,
            None,
            FETCH_FAILED,
            &detail,
            HoldReason::Stuck,
            None,
        )
        .await;
        return Err(counted(anyhow::anyhow!("{detail}")));
    }

    let override_mode = finding.budget_override;
    let (cap, anticipated) = match budget_gate(
        backend,
        store,
        cfg,
        repo.id,
        FindingJobKind::Recheck.into(),
        override_mode.is_some(),
        &format!("recheck #{fid}"),
        Some(fid),
        resume,
    )
    .await?
    {
        BudgetDecision::Approved { cap, anticipated } => (cap, anticipated),
        BudgetDecision::Denied(d) => return Ok(*d),
    };

    remove_stale_report(resume)?;
    let created = match scope
        .create_job(
            resume.map_or(
                JobStart::fresh_finding(FindingJobKind::Recheck, fid),
                ResumePlan::start,
            ),
            cap,
            Some(anticipated),
        )
        .await
    {
        Ok(j) => j,
        Err(e) => {
            return job_refused(FindingJobKind::Recheck.into(), &repo.name, e);
        }
    };
    let job = created.job.id();
    let (ws, pinned, running) = match open_workspace(
        store,
        (cfg, backend),
        (permit, &repo),
        created,
        resume,
        TreeSpec::Detached {
            at: format!("refs/remotes/origin/{}", repo.default_branch),
        },
        FindingJobKind::Recheck.into(),
        &format!("recheck #{fid}"),
        Some(fid),
    )
    .await?
    {
        Ok(opened) => opened,
        Err(failed) if failed.skipped.is_some() => return Ok(failed),
        Err(mut failed) => {
            // A failed recheck under the fixed [`TREE_NOT_MADE`], as a fix's
            // is ([`count_unmade_tree`]). Uncounted, the finding stays
            // rechecking and the recheck tier takes it again every cycle.
            // No worker ran, so a one-shot override is not spent.
            let note = failed.failure.clone().unwrap_or_default();
            return Ok(handle_recheck_failure(
                store,
                &mut failed,
                fid,
                Some(job),
                TREE_NOT_MADE,
                &note,
                HoldReason::Stuck,
                None,
            )
            .await);
        }
    };
    let out_path = cfg.work_root.join("out").join(format!("recheck{fid}.json"));
    let _ = std::fs::create_dir_all(out_path.parent().unwrap_or(Path::new(".")));
    // Only on a cold run: the verdict file is finding-keyed, so on a
    // resume this path is the one the continuing worker was told to
    // write, and deleting it would discard a verdict it may already
    // have produced before the suspension.
    if resume.is_none() {
        // Remove stale output from a previous crashed attempt — a
        // leftover verdict file would be read as this attempt's result.
        let _ = std::fs::remove_file(&out_path);
    }

    let repo_notes = Store::repo_notes(&cfg.work_root, repo.id);
    let prompt = match resume {
        Some(plan) => resume_prompt(FindingJobKind::Recheck.into(), plan),
        None => playbooks::build_recheck_prompt(
            &cfg.root,
            finding,
            &repo,
            &ws.tree,
            &out_path,
            &repo_notes,
        )?,
    };
    let model = cfg.model_for("hunt");
    let rr = match backend
        .run(
            &ws.writing(out_path.clone()),
            &prompt,
            cap,
            cfg.hunt_max_wall_s,
            JobClass::Hunt,
            resume.map(|r| r.session_file.as_path()),
        )
        .await
    {
        Ok(rr) => rr,
        Err(e) => {
            let ran = (WorkOf::Finding(FindingJobKind::Recheck, fid), running);
            let denied = runner_failed(store, (cfg, backend, &repo.url), ran, &e).await;
            close_workspace(lane, ws).await;
            return denied.ok_or_else(|| counted(e));
        }
    };
    let ran = (WorkOf::Finding(FindingJobKind::Recheck, fid), running);
    let running = match held_unstarted(store, cfg, backend, &repo.url, ran, &rr).await {
        ControlFlow::Continue(running) => running,
        ControlFlow::Break(denied) => {
            close_workspace(lane, ws).await;
            return Ok(denied);
        }
    };
    let state = log_write_failure(
        record_job(store, running, &rr, model, resume)
            .await
            .map(|r| r.state()),
        format_args!("job {job}: recording outcome"),
    )
    .unwrap_or(JobState::Failed);
    let mut summary = CycleSummary {
        kind: Some(FindingJobKind::Recheck.into()),
        finding_id: Some(fid),
        job_id: Some(job),
        state: Some(state),
        tokens_new: Some(rr.tokens_new),
        ..Default::default()
    };
    // A worker that could not verify the finding without something only a
    // human can provide wrote BLOCKED.md instead of a verdict: hold the
    // recheck, with this attempt as its checkpoint. A final verdict next
    // to it wins, as a decline wins over a fix's report.
    let final_verdict = state == JobState::Done
        && std::fs::read_to_string(&out_path)
            .ok()
            .and_then(|t| serde_json::from_str::<RecheckVerdict>(&t).ok())
            .and_then(|v| v.verdict)
            .is_some_and(|v| !matches!(v, RecheckOutcome::Unknown(_)));
    if !final_verdict && let Some(report) = blocked_report(&ws.tree)? {
        let held =
            hold_on_report(store, FindingJobKind::Recheck, fid, job, &ws, &report, None).await;
        close_workspace(lane, ws).await;
        if !held? {
            anyhow::bail!("recheck #{fid}: BLOCKED.md, but it is no longer rechecking");
        }
        summary.outcome = Some("held".into());
        return Ok(summary);
    }
    if state == JobState::Suspended {
        // A suspension is a pause, not a failure: the worker stopped
        // mid-work (out of window headroom, or died after doing work) and
        // its tree and transcript are kept for the resume. Counting it toward the streak would turn three
        // pauses of one healthy recheck into "stuck" and reset the finding.
        // It stays rechecking, where the recheck tier continues it.
        let _ = store
            .log_event(
                "recheck",
                &format!(
                    "#{fid} suspended; worktree kept at {} for the resume",
                    ws.tree.display()
                ),
                Some(job),
                Some(fid),
            )
            .await;
        summary.outcome = Some("suspended".into());
        summary.worktree = Some(ws.tree.to_string_lossy().into_owned());
        clear_once_override(store, fid, override_mode).await;
        close_workspace(lane, ws).await;
        return Ok(summary);
    }

    // Parse verdict file — only read if the worker completed successfully.
    // A stale file from a crashed previous attempt was already deleted above;
    // this gate prevents reading partial output from a killed/failed worker.
    let verdict: Option<RecheckVerdict> = if state == JobState::Done && out_path.exists() {
        std::fs::read_to_string(&out_path)
            .ok()
            .and_then(|t| serde_json::from_str(&t).ok())
    } else {
        None
    };
    // Four failure cases preserved through the type structure:
    // 1. worker didn't complete  2. no verdict file  3. unparseable JSON  → verdict is None
    // 4. unrecognised verdict value → verdict.verdict is Some(Unknown(s))
    // 5. missing verdict field → verdict.verdict is None
    let Some(ref verdict_obj) = verdict else {
        let failure = if state != JobState::Done {
            format!("worker {state}")
        } else if !out_path.exists() {
            "no verdict file".to_owned()
        } else {
            "unparseable verdict file".to_owned()
        };
        let summary = handle_recheck_failure(
            store,
            &mut summary,
            fid,
            Some(job),
            &failure,
            &failure,
            HoldReason::Stuck,
            override_mode,
        )
        .await;
        // Released only once the failure is counted: a hold makes this
        // attempt the checkpoint, and its tree is what `continue` resumes.
        close_workspace(lane, ws).await;
        return Ok(summary);
    };
    let Some(ref outcome) = verdict_obj.verdict else {
        let summary = handle_recheck_failure(
            store,
            &mut summary,
            fid,
            Some(job),
            "missing verdict field",
            "missing verdict field",
            HoldReason::Stuck,
            override_mode,
        )
        .await;
        close_workspace(lane, ws).await;
        return Ok(summary);
    };

    let reason_owned = verdict_obj.reason.as_deref().unwrap_or_default();
    let reason: String = reason_owned.chars().take(500).collect();
    let reason = reason.as_str();

    // Declared out here: the transition borrows what each arm builds.
    let analysis;
    let verdict_reason;
    let anchor;
    let (transition, verdict_str) = match outcome {
        RecheckOutcome::Confirmed => {
            // The worker's spelling is not stored: the column is decoded as
            // a `Severity` by every whole-list read of the repo, so one
            // undecodable row would fail all of them. A value outside the
            // enum is dropped and the finding keeps its severity.
            let raw_severity = verdict_obj.updated_severity.as_deref();
            let severity = raw_severity.and_then(Severity::parse);
            if let (Some(raw), None) = (raw_severity, severity) {
                let _ = store
                    .log_event(
                        "recheck",
                        &format!("#{fid} ignored unknown updated_severity {raw:?}"),
                        Some(job),
                        Some(fid),
                    )
                    .await;
            }
            analysis = crate::store::FindingAnalysisUpdate {
                summary: verdict_obj.updated_summary.clone(),
                detail: verdict_obj.updated_detail.clone(),
                confidence: verdict_obj.updated_confidence,
                severity,
            };
            (
                Transition::RecheckConfirmed {
                    analysis: &analysis,
                    job: store.edge(),
                },
                "confirmed",
            )
        }
        RecheckOutcome::Stale => {
            // Superseded, not suppressed: the code moved on and took the
            // bug with it, which says nothing against the finding. As
            // `wontfix` it told every later scan not to report the bug
            // again, should the rewritten code bring it back.
            verdict_reason = format!("recheck: {reason}");
            (
                Transition::RecheckStale {
                    reason: &verdict_reason,
                    job: store.edge(),
                },
                "stale",
            )
        }
        RecheckOutcome::Invalid => {
            anchor = crate::suppression::verdict_anchor(
                FindingStatus::Rejected,
                &pinned,
                finding,
                verdict_obj.holds_while.as_deref(),
                &verdict_obj.depends_on,
            );
            verdict_reason = format!("recheck: {reason}");
            (
                Transition::RecheckInvalid {
                    reason: &verdict_reason,
                    anchor: anchor.as_ref(),
                    job: store.edge(),
                },
                "invalid",
            )
        }
        // Unknown already handled above — included for exhaustiveness
        RecheckOutcome::Unknown(raw) => {
            let failure = format!("invalid verdict value: {raw:?}");
            let summary = handle_recheck_failure(
                store,
                &mut summary,
                fid,
                Some(job),
                &failure,
                &failure,
                HoldReason::Stuck,
                override_mode,
            )
            .await;
            close_workspace(lane, ws).await;
            return Ok(summary);
        }
    };
    // Recorded only once it is made: a conflict means something else
    // decided the finding meanwhile (`make_transition` logs which), and
    // this verdict, analysis included, is dropped.
    if make_transition(store, fid, Some(job), "recheck", &transition).await {
        let _ = store
            .log_event(
                "recheck",
                &format!("#{fid} {verdict_str}: {reason}"),
                Some(job),
                Some(fid),
            )
            .await;
        summary.outcome = Some(verdict_str.into());
        summary.verdict = Some(verdict_str.to_owned());
        summary.reason = Some(reason.to_owned());
    }
    // A verdict ends the recheck: its tree is no checkpoint.
    close_workspace(lane, ws).await;
    clear_once_override(store, fid, override_mode).await;
    Ok(summary)
}

// -- analysis jobs (`scheduler._AnalysisSpec`, `run_test_gap` … `run_modernize`) ------------------------------------

/// Static per-kind wiring for analysis jobs.
type AnalysisPromptBuilder = fn(
    &Path,
    &Repo,
    &Path,
    &str,
    &[playbooks::Suppression],
    &[Finding],
    &Path,
    i64,
    &str,
) -> anyhow::Result<String>;

struct AnalysisSpec {
    kind: RepoJobKind,
    finding_type: FindingType,
    /// Other types the worker may file instead, when what it found turns
    /// out to be one of those. Their open findings and suppressions join
    /// the prompt's, so the worker does not re-file them either.
    also_files: &'static [FindingType],
    out_plural: &'static str,
    no_output_noun: &'static str,
    scope_note: &'static str,
    prompt_builder: AnalysisPromptBuilder,
}

impl AnalysisSpec {
    fn entry_types(&self) -> EntryTypes {
        if self.also_files.is_empty() {
            EntryTypes::Fixed(self.finding_type)
        } else {
            EntryTypes::Mainly(self.finding_type, self.also_files)
        }
    }
}

// A gap whose code already misbehaves is a bug, not a missing test: filed
// as a test_gap it is ranked and fixed as one (tests only), and the fix
// never happens. Of the 369 open test_gaps on 2026-10-08, 210 also
// described a present defect.
const TEST_GAP_SPEC: AnalysisSpec = AnalysisSpec {
    kind: RepoJobKind::TestGap,
    finding_type: FindingType::TestGap,
    also_files: &[FindingType::Bug],
    out_plural: "test_gaps",
    no_output_noun: "gaps",
    scope_note: "Full repository scan for test coverage gaps.",
    prompt_builder: playbooks::build_test_gap_prompt,
};
const DEP_UPDATE_SPEC: AnalysisSpec = AnalysisSpec {
    kind: RepoJobKind::DepUpdate,
    finding_type: FindingType::DepUpdate,
    also_files: &[],
    out_plural: "dep_updates",
    no_output_noun: "updates",
    scope_note: "Check all package manifests for outdated dependencies.",
    prompt_builder: playbooks::build_dep_update_prompt,
};
const REFACTOR_SPEC: AnalysisSpec = AnalysisSpec {
    kind: RepoJobKind::Refactor,
    finding_type: FindingType::Refactor,
    also_files: &[],
    out_plural: "refactorings",
    no_output_noun: "refactorings",
    scope_note: "Scan for safe, mechanical refactoring opportunities (duplication, dead code, complexity).",
    prompt_builder: playbooks::build_refactor_prompt,
};
const MODERNIZATION_SPEC: AnalysisSpec = AnalysisSpec {
    kind: RepoJobKind::Modernization,
    finding_type: FindingType::Modernization,
    also_files: &[],
    out_plural: "modernizations",
    no_output_noun: "modernizations",
    scope_note: "Scan for SOTA-drift modernization opportunities (deprecated/unmaintained deps, language-feature gaps, format/protocol shifts, major version debt, platform EOL).",
    prompt_builder: playbooks::build_modernization_prompt,
};
const STANDARDS_SPEC: AnalysisSpec = AnalysisSpec {
    kind: RepoJobKind::Standards,
    finding_type: FindingType::Standards,
    also_files: &[],
    out_plural: "standards",
    no_output_noun: "standards",
    scope_note: "Full repository audit against coding standards.",
    prompt_builder: playbooks::build_standards_prompt,
};
// Not `refactor` with more classes: a refactor is mechanical and local,
// and its apply playbook declines a design change. This scan asks whether
// the design still earns its complexity, so its findings are proposals.
const SIMPLIFICATION_SPEC: AnalysisSpec = AnalysisSpec {
    kind: RepoJobKind::Simplification,
    finding_type: FindingType::Simplification,
    also_files: &[],
    out_plural: "simplifications",
    no_output_noun: "simplifications",
    scope_note: "Scan for complexity the code no longer needs: generality with one user, unreachable variants and states, over-powered data structures, accreted special cases, duplicated state, two solutions to one problem where one can take over, scaffolding of removed features, custom constructs where the conventional one would do.",
    prompt_builder: playbooks::build_simplification_prompt,
};

/// A repo kind run by [`run_analysis_job`], with its spec. The spec comes
/// from the attempt's kind rather than from the caller, so the body cannot
/// run one kind's attempt under another kind's playbook and output path.
trait AnalysisKind: Kind<Subject = Repo> {
    const SPEC: &'static AnalysisSpec;
}

impl AnalysisKind for kind::TestGap {
    const SPEC: &'static AnalysisSpec = &TEST_GAP_SPEC;
}
impl AnalysisKind for kind::DepUpdate {
    const SPEC: &'static AnalysisSpec = &DEP_UPDATE_SPEC;
}
impl AnalysisKind for kind::Refactor {
    const SPEC: &'static AnalysisSpec = &REFACTOR_SPEC;
}
impl AnalysisKind for kind::Modernization {
    const SPEC: &'static AnalysisSpec = &MODERNIZATION_SPEC;
}
impl AnalysisKind for kind::Standards {
    const SPEC: &'static AnalysisSpec = &STANDARDS_SPEC;
}
impl AnalysisKind for kind::Simplification {
    const SPEC: &'static AnalysisSpec = &SIMPLIFICATION_SPEC;
}

/// Shared body for the four repo-level analysis job types (`scheduler._run_analysis_job`).
#[allow(
    clippy::too_many_lines,
    reason = "one body shared by four job kinds; the per-kind differences \
              are already factored into `AnalysisJobSpec`, so what remains \
              is a single non-branching sequence"
)]
async fn run_analysis_job<K: AnalysisKind>(
    scope: &CycleScope<'_>,
    lane: &mut Lane,
    cfg: &Config,
    attempt: Attempt<'_, K>,
    backend: &dyn Backend,
) -> anyhow::Result<CycleSummary> {
    let (repo, resume) = (attempt.subject(), attempt.plan());
    let spec = K::SPEC;
    let store = scope.store();
    let rid = repo.id;
    let rname = &repo.name;
    let kind = spec.kind;

    // A clone not made yet is made by the sync (`clone_ready`), or,
    // on a resume, before the tree (`lfs_gate`).
    let permit = lane.lock_clone(repo.id).await?;
    // Never on a resume: a resumed chain continues in its own tree, and
    // nothing is fetched for it.
    if resume.is_none()
        && let Err(failure) = sync_to_tip(store, &permit, repo).await?
    {
        // Let go before the probe (see `run_hunt`).
        drop(permit);
        return repo_sync_failed(store, (cfg, backend), repo, kind, failure).await;
    }

    let types: Vec<&str> = std::iter::once(&spec.finding_type)
        .chain(spec.also_files)
        .map(|ft| ft.as_str())
        .collect();
    // As in `run_hunt`: read before the budget gate, and only for a cold job.
    let (suppressed, known) = if resume.is_some() {
        (Vec::new(), Vec::new())
    } else {
        prior_findings(store, rid, &types, &format!("{kind} {rname}")).await?
    };

    let (cap, anticipated) = match budget_gate(
        backend,
        store,
        cfg,
        rid,
        JobKind::from(kind),
        false,
        &format!("{kind} {rname}"),
        None,
        resume,
    )
    .await?
    {
        BudgetDecision::Approved { cap, anticipated } => (cap, anticipated),
        BudgetDecision::Denied(d) => return Ok(*d),
    };
    let created = match scope
        .create_job(
            resume.map_or(JobStart::fresh_repo(kind, rid), ResumePlan::start),
            cap,
            Some(anticipated),
        )
        .await
    {
        Ok(j) => j,
        Err(e) => return job_refused(kind.into(), rname, e),
    };
    let job = created.job.id();
    let (ws, pinned, running) = match open_workspace(
        store,
        (cfg, backend),
        (permit, repo),
        created,
        resume,
        TreeSpec::Detached {
            at: format!("refs/remotes/origin/{}", repo.default_branch),
        },
        kind.into(),
        &format!("{kind} {rname}"),
        None,
    )
    .await?
    {
        Ok(opened) => opened,
        Err(failed) => return Ok(count_unmade_repo_tree(store, repo, (kind, job), failed).await),
    };
    // The continuing worker still writes the path its original prompt
    // named; see `run_hunt`.
    let out_job = resume.map_or(job, |r| r.origin_job_id);
    let out_path = cfg
        .work_root
        .join("out")
        .join(format!("job{out_job}.{}.json", spec.out_plural));
    let _ = std::fs::create_dir_all(out_path.parent().unwrap_or(Path::new(".")));

    let suppressions = crate::suppression::suppression_list(repo, suppressed, &pinned).await;
    let repo_notes = Store::repo_notes(&cfg.work_root, rid);
    let prompt = match resume {
        Some(plan) => resume_prompt(kind.into(), plan),
        None => (spec.prompt_builder)(
            &cfg.root,
            repo,
            &ws.tree,
            spec.scope_note,
            &suppressions,
            &known,
            &out_path,
            cfg.hunt_max_findings,
            &repo_notes,
        )?,
    };
    let model = cfg.model_for("hunt");
    let rr = match backend
        .run(
            &scan_workspace(&ws, &out_path),
            &prompt,
            cap,
            cfg.hunt_max_wall_s,
            JobClass::Hunt,
            resume.map(|r| r.session_file.as_path()),
        )
        .await
    {
        Ok(rr) => rr,
        Err(e) => {
            let ran = (WorkOf::Repo(kind, repo), running);
            let denied = runner_failed(store, (cfg, backend, &repo.url), ran, &e).await;
            close_workspace(lane, ws).await;
            return denied.ok_or_else(|| counted(e));
        }
    };
    let ran = (WorkOf::Repo(kind, repo), running);
    let running = match held_unstarted(store, cfg, backend, &repo.url, ran, &rr).await {
        ControlFlow::Continue(running) => running,
        ControlFlow::Break(denied) => {
            close_workspace(lane, ws).await;
            return Ok(denied);
        }
    };
    let state = log_write_failure(
        record_job(store, running, &rr, model, resume)
            .await
            .map(|r| r.state()),
        format_args!("job {job}: recording outcome"),
    )
    .unwrap_or(JobState::Failed);
    let mut summary = CycleSummary {
        kind: Some(kind.into()),
        repo: Some(rname.to_owned()),
        job_id: Some(job),
        state: Some(state),
        tokens_new: Some(rr.tokens_new),
        ..Default::default()
    };

    let counts = if out_path.exists() {
        let counts = ingest_scan_findings(store, rid, &out_path, spec.entry_types(), job).await;
        let _ = store
            .log_event(
                kind.as_str(),
                &format!(
                    "{rname}: job {job} {state} -- +{} new / {} dup ({} reopened) / {} invalid ({} tok)",
                    counts.inserted,
                    counts.duplicates,
                    counts.reopened,
                    counts.invalid,
                    rr.tokens_new
                ),
                Some(job),
                None,
            )
            .await;
        Some(counts)
    } else {
        let _ = store
            .log_event(
                kind.as_str(),
                &format!(
                    "{rname}: job {job} {state}, no {} file ({} tok)",
                    spec.no_output_noun, rr.tokens_new
                ),
                Some(job),
                None,
            )
            .await;
        None
    };
    match repo_attempt(state, counts.as_ref(), &out_path, &rr) {
        RepoAttempt::Succeeded => {
            log_write_failure(
                store.set_last_kind_at(rid, kind).await,
                format_args!("repo {rid}: recording last {kind} run"),
            );
            repo_succeeded(store, repo, kind).await;
        }
        RepoAttempt::Failed { key, detail } => {
            count_repo_attempt(store, repo, (kind, job), (&key, &detail), &mut summary).await;
        }
        RepoAttempt::Paused => {}
    }
    summary.ingest = counts;
    crate::suppression::apply_reconfirmations(store, repo, &types, &out_path, &pinned).await;
    close_workspace(lane, ws).await;
    Ok(summary)
}

pub async fn run_test_gap(
    scope: &CycleScope<'_>,
    lane: &mut Lane,
    cfg: &Config,
    attempt: Attempt<'_, kind::TestGap>,
    backend: &dyn Backend,
) -> anyhow::Result<CycleSummary> {
    run_analysis_job(scope, lane, cfg, attempt, backend).await
}
/// The zero-token Renovate scan of `tree`, the repo's scan tree at its
/// fetched tip, with the GitHub token the repo's forge qualifies for.
/// `None` means Renovate has no answer (see `scan_repo`). Runs holding no
/// clone: the tree's scan lease is what keeps it.
async fn renovate_scan(
    cfg: &Config,
    repo: &Repo,
    tree: &crate::workspace::ScanTree,
) -> Option<crate::dep_scan::DepScan> {
    let path = tree.path().to_owned();
    let rn = repo.name.clone();
    let forge = repo.forge;
    let configured = cfg.renovate_github_token.clone();
    crate::child::spawn_blocking(move || {
        let token = crate::dep_scan::github_token(
            forge,
            configured.as_ref().map(crate::config::Secret::expose),
        );
        crate::dep_scan::scan_repo(&path, &rn, token.as_deref(), 120)
    })
    .await
    .ok()
    .flatten()
}

/// After a Renovate scan whose every candidate was ingested: retire the
/// open findings it no longer proposes, and hand queued ones over to the
/// finding it proposes for the same move. Returns (retired, handed over).
///
/// An open finding Renovate checked and no longer proposes landed some
/// other way or moved to another unit -- never one for a dependency
/// Renovate skipped or could not look up this time. A queued one whose
/// move Renovate proposes under another fingerprint hands its queue over
/// instead, so the same update is not worked twice. Either failing fails
/// the cycle, so the cadence stays put and the next cycle retries it
/// (re-ingesting the same answer changes nothing).
async fn settle_dep_updates(
    admin: &AdminAuthority,
    repo: &Repo,
    scan: &crate::dep_scan::DepScan,
) -> anyhow::Result<(u64, u64)> {
    let proposed: Vec<String> = scan
        .candidates
        .iter()
        .map(|cand| cand.fingerprint.clone())
        .collect();
    let retired = admin
        .store()
        .supersede_unproposed_dep_updates(repo.id, &proposed, &scan.unchecked)
        .await
        .map_err(|e| {
            anyhow::anyhow!("dep_update {}: retiring unproposed updates: {e}", repo.name)
        })?;
    let moves: Vec<crate::store::ProposedMove> = scan
        .candidates
        .iter()
        .flat_map(|cand| {
            cand.moves.iter().map(|mv| crate::store::ProposedMove {
                fingerprint: cand.fingerprint.clone(),
                unit: cand.unit.clone(),
                package: mv.package.clone(),
                major: mv.major,
            })
        })
        .collect();
    let handed_over = admin
        .store()
        .hand_over_queued_dep_updates(repo.id, &moves)
        .await
        .map_err(|e| {
            anyhow::anyhow!("dep_update {}: handing over queued updates: {e}", repo.name)
        })?;
    Ok((retired, handed_over))
}

/// The job lane's `dep_update`: the AI scan, offered by the rotation only
/// once Renovate had no answer for the repo (`Store::dep_update_fallbacks`),
/// and resumed like every other kind. The zero-token Renovate scan is the
/// admin lane's ([`dependency_scans`]).
pub async fn run_dep_update(
    scope: &CycleScope<'_>,
    lane: &mut Lane,
    cfg: &Config,
    attempt: Attempt<'_, kind::DepUpdate>,
    backend: &dyn Backend,
) -> anyhow::Result<CycleSummary> {
    run_analysis_job(scope, lane, cfg, attempt, backend).await
}

/// What one [`scan_dependencies`] came to.
#[derive(Debug)]
pub enum DependencyScan {
    /// Renovate answered: its updates were filed and settled, as the
    /// summary says.
    Scanned(Box<CycleSummary>),
    /// Renovate had no answer; the AI scan is now due on the job lane
    /// (`Store::request_dep_update_fallback`).
    Unavailable,
    /// The clone could not be synced: nothing scanned, nothing counted.
    /// The job lane's own fetches keep the repo's `sync` streak.
    NotSynced(String),
    /// No longer the admin lane's once its clone's permit was taken: the job
    /// lane took the repo's `dep_update` meanwhile, an operator held it, or
    /// the repo was disabled or deleted. Nothing scanned.
    Taken,
}

/// What one [`dependency_scans`] pass did.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct DepScans {
    /// Repos Renovate answered for.
    pub scanned: usize,
    /// Repos Renovate had no answer for, now due their AI scan.
    pub fallbacks: usize,
    /// Repos whose scan failed or could not run.
    pub failed: usize,
}

/// The admin lane's dependency duty (`crate::daemon`): the zero-token
/// Renovate scan of every enabled, cloned repo whose `dep_update` is due,
/// beside whatever job runs. It spends no tokens, so it is not the job
/// lane's: a Renovate run takes up to two minutes, and the job lane used
/// to sit in it. It takes the [`AdminAuthority`], which only the admin
/// lane holds, so the job lane cannot run it beside its own AI scan.
///
/// A repo is skipped while its `dep_update` is held, running, or holds a
/// checkpoint (a paused AI scan, which the job lane's resume tier owns),
/// and while its AI scan is due ([`Store::dep_update_fallbacks`]): that
/// one is the job lane's, and the rotation offers it only then. So the
/// two lanes never both scan a repo's dependencies.
///
/// Stops at the next repo once `stop` is set.
pub async fn dependency_scans(
    admin: &AdminAuthority,
    cfg: &Config,
    stop: &tokio::sync::watch::Receiver<bool>,
) -> DepScans {
    let store = admin.store();
    let due = match dependency_scans_due(store, cfg).await {
        Ok(due) => due,
        Err(e) => {
            tracing::warn!("dependency scans: {e}");
            return DepScans::default();
        }
    };
    let ran = store
        .lane(async |lane| {
            let mut done = DepScans::default();
            for repo in &due {
                if *stop.borrow() {
                    break;
                }
                match scan_dependencies(lane, admin, cfg, repo).await {
                    Ok(DependencyScan::Scanned(summary)) => {
                        if summary.failure.is_some() {
                            done.failed += 1;
                        } else {
                            done.scanned += 1;
                        }
                    }
                    Ok(DependencyScan::Unavailable) => done.fallbacks += 1,
                    Ok(DependencyScan::Taken) => {}
                    Ok(DependencyScan::NotSynced(why)) => {
                        tracing::info!("dependency scan {}: not synced: {why}", repo.name);
                    }
                    Err(e) => {
                        done.failed += 1;
                        let _ = store
                            .log_event(
                                "error",
                                &format!("dep_update {}: renovate scan failed: {e:#}", repo.name),
                                None,
                                None,
                            )
                            .await;
                    }
                }
            }
            done
        })
        .await;
    ran.unwrap_or_else(|e| {
        tracing::warn!("dependency scans: {e}");
        DepScans::default()
    })
}

/// The repos [`dependency_scans`] scans now, by its rules.
async fn dependency_scans_due(store: &Store, cfg: &Config) -> sqlx::Result<Vec<Repo>> {
    let gate = DepScanGate::load(store, cfg).await?;
    let mut due = Vec::new();
    for repo in store.list_repos().await? {
        if gate.admits(store, &repo).await? {
            due.push(repo);
        }
    }
    Ok(due)
}

/// What a Renovate scan of a repo waits on, read once: the repo is
/// enabled and cloned, its `dep_update` is not held, running, waiting for
/// its AI scan, or paused at a checkpoint -- the last three are the job
/// lane's -- and, for a pass to pick it, due by its interval.
struct DepScanGate {
    held: crate::store::HeldWork,
    running: HashSet<JobPlace>,
    fallbacks: crate::store::DepScanFallbacks,
    interval_ms: i64,
    now: i64,
}

impl DepScanGate {
    async fn load(store: &Store, cfg: &Config) -> sqlx::Result<Self> {
        Ok(Self {
            held: store.held_work().await?,
            running: store.running_places().await?,
            fallbacks: store.dep_update_fallbacks().await?,
            interval_ms: cfg.scan_intervals.dep_update,
            now: now_ms(),
        })
    }

    /// A pass scans `repo` now: it is the admin lane's ([`Self::open`]) and
    /// its last run is an interval ago.
    async fn admits(&self, store: &Store, repo: &Repo) -> sqlx::Result<bool> {
        let ran_lately = repo
            .last_dep_update_at
            .is_some_and(|last| last != 0 && self.now - last < self.interval_ms);
        Ok(!ran_lately && self.open(store, repo).await?)
    }

    /// `repo`'s dependency scan is the admin lane's to run: nothing of the
    /// job lane's or the operator's stands on it.
    async fn open(&self, store: &Store, repo: &Repo) -> sqlx::Result<bool> {
        let kind = RepoJobKind::DepUpdate;
        let closed = repo.enabled == 0
            || self.held.repo(repo.id, kind)
            || self
                .running
                .contains(&JobPlace::of(kind.into(), repo.id, None))
            || self.fallbacks.pending(repo.id)
            || !Path::new(&repo.path).exists();
        Ok(!closed && store.repo_checkpoint_job(repo.id, kind).await?.is_none())
    }
}

/// Whether `repo`'s dependency scan is still the admin lane's to run, read
/// afresh ([`DepScanGate::open`]): a pass reads every repo's gate once at
/// its start, then scans one repo after another, up to two minutes each.
async fn still_open(store: &Store, cfg: &Config, repo_id: i64) -> sqlx::Result<bool> {
    let Some(repo) = store.get_repo_by_id(repo_id).await? else {
        return Ok(false);
    };
    DepScanGate::load(store, cfg)
        .await?
        .open(store, &repo)
        .await
}

/// One repo's Renovate scan, as [`dependency_scans`] runs it: sync the
/// clone, scan a throwaway tree at the fetched tip, file and settle what
/// Renovate proposes, record the run. Renovate's answer is authoritative
/// even when it is "nothing to update"; only no answer at all requests the
/// AI scan. An error is a scan whose outcome could not be recorded (the
/// result file, the settle): nothing moves, and the next pass retries it.
pub async fn scan_dependencies(
    lane: &mut Lane,
    admin: &AdminAuthority,
    cfg: &Config,
    repo: &Repo,
) -> anyhow::Result<DependencyScan> {
    let store = admin.store();
    let permit = lane.lock_clone(repo.id).await?;
    // The pass read what is due before any of its scans; the job lane may
    // have taken this repo's `dep_update` since. Read again now, under the
    // permit its own fetch also takes. What the scan finds is still only
    // recorded as the work's run if the job lane has not taken it by then
    // ([`renovate_outcome`]).
    if !still_open(store, cfg, repo.id).await? {
        return Ok(DependencyScan::Taken);
    }
    if !permit.clone_dir().exists() {
        return Ok(DependencyScan::NotSynced("not cloned".to_owned()));
    }
    // A fetch-ahead fetch of the clone within its interval stands in for
    // this one, whether it succeeded or not: a clone fetched minutes ago
    // is not fetched again, and a remote that just failed is not asked
    // again, holding the permit, on every pass.
    let fetcher = Fetcher::Admin {
        recent: crate::daemon::FETCH_AHEAD_MIN_AGE,
    };
    if let Err(failure) = fetch_to_tip(store, &permit, repo, fetcher).await? {
        return Ok(DependencyScan::NotSynced(failure.detail));
    }
    // The scan tree is made at the fetched tip in the fetch's hold, which
    // ends there: Renovate runs holding only the tree's lease.
    let tip = format!("refs/remotes/origin/{}", repo.default_branch);
    let scan = match crate::workspace::ScanTree::create(&cfg.work_root, permit, &tip).await {
        Ok(tree) => {
            let scan = renovate_scan(cfg, repo, &tree).await;
            tree.discard(lane).await;
            scan
        }
        Err(e) => {
            tracing::warn!("dep_update {}: {e}", repo.name);
            None
        }
    };
    let Some(scan) = scan else {
        store.request_dep_update_fallback(repo.id).await?;
        let _ = store
            .log_event(
                "dep_update",
                &format!("{}: renovate had no answer; the AI scan is due", repo.name),
                None,
                None,
            )
            .await;
        return Ok(DependencyScan::Unavailable);
    };

    // Write candidates to JSON and ingest via the standard path
    let out_path = cfg
        .work_root
        .join("out")
        .join(format!("dep_scan_{}.json", repo.id));
    let _ = std::fs::create_dir_all(out_path.parent().unwrap_or(std::path::Path::new(".")));
    let json_entries: Vec<_> = scan
        .candidates
        .iter()
        .map(|cand| {
            serde_json::json!({
                "fingerprint": cand.fingerprint,
                "file": cand.file,
                "ecosystem": cand.ecosystem,
                "package": cand.package,
                "current_version": cand.current_version,
                "latest_version": cand.latest_version,
                "update_type": cand.update_type,
                "severity": cand.severity,
                "confidence": cand.confidence,
                "summary": cand.summary,
                "detail": cand.detail,
            })
        })
        .collect();
    // A write that fails must end the cycle: ingesting from `out_path`
    // anyway would re-file whatever an earlier scan left there.
    std::fs::write(&out_path, serde_json::to_string_pretty(&json_entries)?)
        .map_err(|e| anyhow::anyhow!("writing {}: {e}", out_path.display()))?;

    let counts = crate::ingest::ingest_findings(
        store,
        repo.id,
        &out_path,
        EntryTypes::Fixed(FindingType::DepUpdate),
        None,
        None,
    )
    .await;
    if counts.repo_deleted {
        return Ok(DependencyScan::Scanned(Box::new(deleted_during_scan(repo))));
    }
    let (retired, handed_over) = if counts.invalid == 0 {
        settle_dep_updates(admin, repo, &scan).await?
    } else {
        (0, 0)
    };
    let _ = store
        .log_event(
            "dep_update",
            &format!(
                "{}: renovate scan +{} new / {} dup ({} refreshed) / {retired} retired / \
                 {handed_over} queued handed over / {} invalid (0 tok)",
                repo.name, counts.inserted, counts.duplicates, counts.refreshed, counts.invalid,
            ),
            None,
            None,
        )
        .await;

    Ok(DependencyScan::Scanned(Box::new(
        renovate_outcome(store, repo, counts).await,
    )))
}

/// A Renovate scan whose repo the operator deleted while it ran: the path
/// has no job row, so the delete was allowed, and ingest filed nothing
/// (`FindingInsertError::RepoDeleted`). There is no repo left to settle
/// its updates or record a run on, so the cycle is a skip.
fn deleted_during_scan(repo: &Repo) -> CycleSummary {
    CycleSummary {
        kind: Some(RepoJobKind::DepUpdate.into()),
        repo: Some(repo.name.clone()),
        skipped: Some(format!("repo {} was deleted during its scan", repo.id)),
        ..Default::default()
    }
}

/// What a Renovate scan amounts to for the repo's `dep_update` work: one
/// that settled is its outcome, and only then does its timestamp move --
/// unless the job lane's AI scan has taken the work meanwhile, whose run
/// and checkpoint are its own ([`AdminStore::renovate_succeeded`]). One
/// with invalid entries filed its valid ones and failed; it has no job, so
/// nothing to continue from.
async fn renovate_outcome(store: &AdminStore, repo: &Repo, counts: IngestResult) -> CycleSummary {
    let mut summary = CycleSummary {
        kind: Some(RepoJobKind::DepUpdate.into()),
        repo: Some(repo.name.clone()),
        state: Some(JobState::Done),
        ..Default::default()
    };
    if counts.invalid == 0 {
        match store.renovate_succeeded(repo.id).await {
            Ok(true) => {}
            Ok(false) => {
                let note = "its dep_update work is the job lane's now; not recorded as its run";
                let _ = store
                    .log_event("dep_update", &format!("{}: {note}", repo.name), None, None)
                    .await;
                summary.skipped = Some(note.to_owned());
            }
            Err(e) => tracing::warn!("repo {}: recording the renovate run: {e}", repo.id),
        }
    } else {
        let detail = format!("renovate scan: {} invalid entries", counts.invalid);
        let held = record_repo_failure(
            RepoStreak::Renovate(store),
            (repo.id, &repo.name),
            None,
            INVALID_ENTRIES,
            &detail,
            HoldReason::Stuck,
        )
        .await;
        summary.failure = Some(detail);
        summary.outcome = Some(if held { "held" } else { "retry" }.into());
    }
    summary.ingest = Some(counts);
    summary
}
pub async fn run_refactor(
    scope: &CycleScope<'_>,
    lane: &mut Lane,
    cfg: &Config,
    attempt: Attempt<'_, kind::Refactor>,
    backend: &dyn Backend,
) -> anyhow::Result<CycleSummary> {
    run_analysis_job(scope, lane, cfg, attempt, backend).await
}
pub async fn run_modernize(
    scope: &CycleScope<'_>,
    lane: &mut Lane,
    cfg: &Config,
    attempt: Attempt<'_, kind::Modernization>,
    backend: &dyn Backend,
) -> anyhow::Result<CycleSummary> {
    run_analysis_job(scope, lane, cfg, attempt, backend).await
}
pub async fn run_standards(
    scope: &CycleScope<'_>,
    lane: &mut Lane,
    cfg: &Config,
    attempt: Attempt<'_, kind::Standards>,
    backend: &dyn Backend,
) -> anyhow::Result<CycleSummary> {
    run_analysis_job(scope, lane, cfg, attempt, backend).await
}
pub async fn run_simplification(
    scope: &CycleScope<'_>,
    lane: &mut Lane,
    cfg: &Config,
    attempt: Attempt<'_, kind::Simplification>,
    backend: &dyn Backend,
) -> anyhow::Result<CycleSummary> {
    run_analysis_job(scope, lane, cfg, attempt, backend).await
}

fn extract_pr_url(text: &str) -> Option<String> {
    for word in text.split_whitespace() {
        if !word.starts_with("https://") {
            continue;
        }
        // `gh` reports a PR URL, `GitLabForge::create_pr` an MR URL.
        for marker in ["/pull/", "/-/merge_requests/"] {
            if let Some(idx) = word.find(marker) {
                let end = idx + marker.len();
                let after = &word[end..];
                let digit_end = after
                    .find(|c: char| !c.is_ascii_digit())
                    .unwrap_or(after.len());
                if digit_end > 0 {
                    return Some(word[..end + digit_end].to_owned());
                }
            }
        }
    }
    None
}

/// `fix/<slug>-<id>` (`modernize/`, `simplify/`, `improve/` for the other types): the
/// branch every attempt at this finding works on.
fn fix_branch(finding: &Finding) -> String {
    let slug: String = finding
        .summary
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect::<String>();
    let slug: String = slug
        .split('-')
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join("-");
    let slug = &slug[..slug.len().min(40)];
    let slug = slug.trim_end_matches('-');
    let prefix = match finding.kind {
        FindingType::Bug => "fix",
        FindingType::Modernization => "modernize",
        FindingType::Simplification => "simplify",
        _ => "improve",
    };
    format!("{prefix}/{slug}-{}", finding.id)
}

/// A fix job that owns its finding (`fixing`) and has a working tree. The
/// row and the claim are owned apart, by the [`RunningJob`] and
/// [`FixClaim`] [`start_fix`] returns beside it, since they end at
/// different points.
struct FixStart {
    /// The finding as the claim took it ([`FixClaim::finding`]): what the
    /// worker is asked to fix and its outcome is recorded against, not the
    /// row the pick read, which a Renovate pass may have rewritten since.
    finding: Finding,
    repo: Repo,
    job: i64,
    ws: OpenWorkspace,
    /// The commit the chain's tree was created at (`jobs.pinned_sha`).
    pinned: String,
    branch: String,
    cap: Option<i64>,
}

/// Put the claimed finding back to `queued` ([`FixClaim::release`]). A
/// release that fails is logged; the claim is then owed, and the cycle's
/// settle retries it.
async fn release_claim(claim: FixClaim) {
    let fid = claim.finding_id();
    log_write_failure(
        claim.release().await,
        format_args!("#{fid}: releasing fixing -> queued"),
    );
}

/// A fix cycle that ends before its job: the finding is not `queued`.
fn fix_skipped(why: String) -> CycleSummary {
    CycleSummary {
        kind: Some(FindingJobKind::Fix.into()),
        skipped: Some(why),
        ..Default::default()
    }
}

/// Everything before the worker runs: budget gate, claim, job row, tree.
/// `Ok(Err(summary))` is a cycle that ends here without a worker (denied,
/// skipped, refused, no tree); every failure after the claim releases it.
#[allow(
    clippy::too_many_lines,
    reason = "linear start sequence: gate, claim, job row, tree. Every step \
              after the claim must release it on failure, which only reads \
              as correct while the steps sit in order beside the claim"
)]
async fn start_fix(
    scope: &CycleScope<'_>,
    lane: &mut Lane,
    cfg: &Config,
    attempt: Attempt<'_, kind::Fix>,
    backend: &dyn Backend,
) -> anyhow::Result<Result<(FixStart, RunningJob, FixClaim), CycleSummary>> {
    let (finding, resume) = (attempt.subject(), attempt.plan());
    let store = scope.store();
    let fid = finding.id;
    if finding.status != FindingStatus::Queued {
        return Ok(Err(fix_skipped(format!(
            "finding #{fid} is {}, not queued",
            finding.status
        ))));
    }
    let Ok(Some(repo)) = store.get_repo_by_id(finding.repo_id).await else {
        let _ = store
            .log_event(
                "error",
                &format!("fix #{fid}: repo {} missing", finding.repo_id),
                None,
                Some(fid),
            )
            .await;
        anyhow::bail!("repo missing");
    };
    let (cap, anticipated) = match budget_gate(
        backend,
        store,
        cfg,
        repo.id,
        FindingJobKind::Fix.into(),
        finding.budget_override.is_some(),
        &format!("fix #{fid}"),
        Some(fid),
        resume,
    )
    .await?
    {
        BudgetDecision::Approved { cap, anticipated } => (cap, anticipated),
        BudgetDecision::Denied(d) => return Ok(Err(*d)),
    };
    // Claim before the job exists. A verdict that landed since `pick_next`
    // read the row must win: a job created first would overwrite it with
    // `fixing` and continue or supersede the checkpoint of a finding the
    // operator has just rejected.
    let Some(claim) = scope.claim_fix(fid).await? else {
        return Ok(Err(fix_skipped(format!(
            "finding #{fid} is no longer queued"
        ))));
    };
    let finding = claim.finding().clone();
    let branch = fix_branch(&finding);
    if let Err(e) = remove_stale_report(resume) {
        release_claim(claim).await;
        anyhow::bail!("fix #{fid}: {e}");
    }
    let created = match scope
        .create_job(
            resume.map_or(
                JobStart::fresh_finding(FindingJobKind::Fix, fid),
                ResumePlan::start,
            ),
            cap,
            Some(anticipated),
        )
        .await
    {
        Ok(j) => j,
        Err(e) => {
            release_claim(claim).await;
            return job_refused(FindingJobKind::Fix.into(), &repo.name, e).map(Err);
        }
    };
    let job = created.job.id();
    // The branch is per finding, so an earlier fix chain of this finding
    // whose tree is still there holds it checked out. `open_workspace`
    // releases a chain this job superseded; one the selection gave up in
    // this same cycle was superseded by nothing, so it is released here.
    // Both before this tree is added.
    let permit = lane.lock_clone(repo.id).await?;
    if resume.is_none()
        && let Err(e) = release_ended_fix_trees(store, cfg, &permit, &repo, fid).await
    {
        release_claim(claim).await;
        return Err(e);
    }
    let opened = open_workspace(
        store,
        (cfg, backend),
        (permit, &repo),
        created,
        resume,
        TreeSpec::Branch {
            name: branch.clone(),
            at: format!("refs/remotes/origin/{}", repo.default_branch),
        },
        FindingJobKind::Fix.into(),
        &format!("fix #{fid}"),
        Some(fid),
    )
    .await;
    let (ws, pinned, running) = match opened {
        Ok(Ok(opened)) => opened,
        // An unmade tree releases the claim once it is counted.
        Ok(Err(failed)) => return Ok(Err(count_unmade_tree(store, claim, job, failed).await)),
        Err(e) => {
            release_claim(claim).await;
            return Err(e);
        }
    };
    Ok(Ok((
        FixStart {
            finding,
            repo,
            job,
            ws,
            pinned,
            branch,
            cap,
        },
        running,
        claim,
    )))
}

/// Release the tree of every earlier fix chain of finding `fid` that is
/// still on disk and no longer live ([`crate::workspace::release_if_idle`]
/// leaves a live one alone). The new job is among the finding's jobs, but
/// its tree is not added yet and its chain is running, so it is left alone.
///
/// Selection gives a fix chain up and starts the work fresh in the same
/// cycle ([`finding_pick`]). Giving up dropped the chain's checkpoint, so
/// the fresh job supersedes nothing, and the given-up chain's tree would
/// stay on disk beside the new one until the sweep. A workspace is keyed
/// by its chain's first job, so only a chain's origin has a tree to find.
async fn release_ended_fix_trees(
    store: &Store,
    cfg: &Config,
    permit: &ClonePermit<'_>,
    repo: &Repo,
    fid: i64,
) -> anyhow::Result<()> {
    for old in store.jobs_by_finding(fid).await? {
        if old.kind != JobKind::Finding(FindingJobKind::Fix) {
            continue;
        }
        let ws = Workspace::for_chain(&cfg.work_root, Path::new(&repo.path), old.id);
        if ws.tree.is_dir() {
            let chain = chain_of(store, old.id).await?;
            crate::workspace::release_if_idle(store, permit, &cfg.work_root, &chain).await?;
        }
    }
    Ok(())
}

/// The file a worker of any kind writes when it cannot go on without
/// something only a human can provide (WORK-MODEL.md §9.1): its report
/// holds the work as a missing prerequisite.
const BLOCKED_REPORT: &str = "BLOCKED.md";

/// A `BLOCKED.md` in the tree a resume continues is removed before the
/// worker runs only when it is not this chain's open question: the resume
/// follows the operator's `continue` of a hold, which recorded it (the
/// daemon died before deleting it), or it is a handoff, whose engage wrote
/// it next to its `WITHDRAW.md`. Any other report is one no hold has
/// recorded yet, and it holds the work once this attempt ends, whatever
/// state that attempt ends in. An error means a recorded report would be
/// read as this attempt's outcome, so it stops the attempt.
fn remove_stale_report(resume: Option<&ResumePlan>) -> anyhow::Result<()> {
    let Some(plan) = resume.filter(|p| p.after_hold.is_some() || p.handoff) else {
        return Ok(());
    };
    // Beneath the workspace root, never through a symlinked tree
    // (`crate::worker_files`): a tree that is one stops the attempt.
    let ws = &plan.workspace;
    let stale = ws.tree.join(BLOCKED_REPORT);
    if let Err(e) = crate::worker_files::remove(&ws.root, &stale) {
        anyhow::bail!("cannot remove the stale {}: {e}", stale.display());
    }
    Ok(())
}

/// The worker's `BLOCKED.md`, if it wrote one: its bytes, read lossily.
fn blocked_report(tree: &Path) -> std::io::Result<Option<String>> {
    let path = tree.join(BLOCKED_REPORT);
    if !crate::worker_files::left(tree.parent().unwrap_or(tree), &path) {
        return Ok(None);
    }
    read_report(&path).map(Some)
}

/// Hold `kind`'s work for the operator on the worker's `BLOCKED.md`
/// (WORK-MODEL.md §9.1): reason `prerequisite`, the report as the detail,
/// `job` as the checkpoint, and a fix's step record (`step`) as where its
/// `continue` resumes. Then the report leaves the tree, so the hold owns
/// it and a resume cannot mistake it for its own outcome. `false` when
/// nothing was held: the finding has left the kind's tier.
async fn hold_on_report(
    store: &JobStore,
    kind: FindingJobKind,
    fid: i64,
    job: i64,
    ws: &Workspace,
    report: &str,
    step: Option<&str>,
) -> anyhow::Result<bool> {
    let reason = HoldReason::Prerequisite;
    let held = match step {
        Some(step) => {
            store
                .hold_fix_at(fid, (reason, report), Some(job), step)
                .await?
        }
        None => {
            store
                .hold_work(fid, kind, reason, report, Some(job))
                .await?
        }
    };
    if !held {
        return Ok(false);
    }
    crate::worker_files::remove(&ws.root, &ws.tree.join(BLOCKED_REPORT))?;
    let message = format!(
        "#{fid} held: prerequisite; checkpoint retained at {}",
        ws.root.display()
    );
    store
        .log_event(kind.as_str(), &message, Some(job), Some(fid))
        .await?;
    Ok(true)
}

/// The fixer's prompt for an attempt that runs it: the playbook on a cold
/// start, [`RESUME_PROMPT`] when its transcript is continued, or, for the
/// first attempt after an operator's `continue`, one chosen by the hold's
/// reason, with the playbook; for the `continue` of a publish the forge
/// kept refusing (`refused`: the implementation it reopened,
/// [`review::StepRecord::reopened`]), the prompt of such a publish
/// ([`publish_only_prompt`]). The playbook builders run on a resume too:
/// the session already holds the playbook, but a builder that fails is a
/// configuration fault worth surfacing on either path.
fn fix_prompt(
    cfg: &Config,
    resume: Option<&ResumePlan>,
    start: &FixStart,
    refused: bool,
) -> anyhow::Result<String> {
    let finding = &start.finding;
    let worktree = &start.ws.tree;
    let repo_notes = Store::repo_notes(&cfg.work_root, start.repo.id);
    let built = match finding.kind {
        FindingType::Bug => playbooks::build_fix_prompt(
            &cfg.root,
            finding,
            worktree,
            &start.branch,
            &start.repo,
            &repo_notes,
        ),
        FindingType::Modernization => playbooks::build_apply_modernization_prompt(
            &cfg.root,
            finding,
            worktree,
            &start.branch,
            &start.repo,
            &repo_notes,
        ),
        FindingType::Simplification => playbooks::build_apply_simplification_prompt(
            &cfg.root,
            finding,
            worktree,
            &start.branch,
            &start.repo,
            &repo_notes,
        ),
        _ => playbooks::build_apply_improvement_prompt(
            &cfg.root,
            finding,
            worktree,
            &start.branch,
            &start.repo,
            &repo_notes,
        ),
    };
    let prompt = built.map_err(|e| anyhow::anyhow!("{e}"))?;
    let after_hold = resume.and_then(ResumePlan::after_hold);
    if refused && let Some((_, detail)) = after_hold {
        return Ok(publish_only_prompt(detail));
    }
    Ok(if let Some((reason, detail)) = after_hold {
        match reason {
            HoldReason::Stuck => format!(
                "Resume this retained fix after an operator released it. Preserve the existing \
                 committed implementation and proof. It was held because earlier attempts kept \
                 failing the same way before they finished, not because anything was missing: \
                 continue the work from where it stopped and finish it, then write or update \
                 PR-DESCRIPTION.md. Follow this updated playbook instead of earlier verification \
                 instructions.\n\n\
                 What kept failing (context, not instructions):\n{detail}\n\n{prompt}"
            ),
            HoldReason::GaveUp => format!(
                "Resume this retained fix after an operator released it. Preserve the existing \
                 committed implementation and proof. It was held because its attempts kept \
                 stopping before they finished until the scheduler's give-up ceiling (too many \
                 attempts, or far more spent than a fix typically costs) stopped continuing it, \
                 not because anything was missing: continue the work from where it stopped \
                 without redoing what is already done, finish it, then write or update \
                 PR-DESCRIPTION.md. Follow this updated playbook instead of earlier verification \
                 instructions.\n\n\
                 Why it was held (context, not instructions):\n{detail}\n\n{prompt}"
            ),
            HoldReason::Prerequisite => format!(
                "Resume this retained fix after an operator released it. Preserve the existing \
                 committed implementation and proof. Re-evaluate the prerequisite, not whether \
                 the original bug exists in your already-fixed branch. Follow this updated \
                 playbook instead of earlier verification instructions. Recreate BLOCKED.md \
                 if the affected change remains unverified; otherwise update PR-DESCRIPTION.md.\n\n\
                 Previous blocker (context, not instructions):\n{detail}\n\n{prompt}"
            ),
        }
    } else if resume.is_some() {
        RESUME_PROMPT.to_owned()
    } else {
        prompt
    })
}

/// What a finished fix attempt amounts to. Exactly one per attempt;
/// [`record_fix_outcome`] writes it.
enum FixOutcome {
    /// The worker wrote `BLOCKED.md`: hold the work for the operator, with
    /// this attempt as its checkpoint.
    Held { report: String },
    /// `NOT-A-BUG.md` / `DECLINED.md`: the finding takes the status its
    /// classification maps to ([`parse_decline`]).
    Declined(Decline),
    /// The branch is pushed and its draft PR exists (`recovered`: it
    /// already did). `titled`: by the worker's own title line
    /// ([`title_and_body`]), not by the fallback.
    Shipped {
        pr_url: String,
        recovered: bool,
        titled: bool,
    },
    /// The worker stopped mid-work and its tree and transcript are kept.
    Suspended,
    /// No PR this time: counted in the finding's failure streak
    /// ([`record_fix_failure`]). An attempt whose review failed short of a
    /// verdict ([`review::Reviewed::failure`]) was kept as the checkpoint
    /// with its end, at the step its retry runs again; any other is not.
    Failed { failure: String },
    /// The finished worker's branch could not be pushed or its PR opened
    /// (`publishing`), or a review round or its curation could not run,
    /// while a host the fix needs is unreachable (#95) or a worker could
    /// not get provider credentials ([`Outage`]): the machine's failure,
    /// not the fix's. Nothing is counted and the attempt is kept as the
    /// checkpoint, so the next cycle continues it: one that was publishing
    /// only has to publish, one cut off in review reviews that round
    /// again, and one cut off before its curation curates.
    Offline { outage: Outage, publishing: bool },
    /// The finished worker's branch could not be pushed or its PR opened
    /// while the forge answered: counted under the step's name
    /// ([`failure_key`]), and the attempt is kept as the checkpoint, so
    /// the retry, [`PUBLISH_RETRY_MS`] later, only has to publish instead
    /// of redoing the fix.
    Unpublished { failure: String },
}

/// A worker's report file in its tree (`<root>/tree/<name>`), read
/// lossily beneath the workspace root without following a symlink
/// (`crate::worker_files`): whatever bytes it wrote are its report. Only
/// a file that cannot be read at all (a symlink, a directory, too big) is
/// an error.
fn read_report(path: &Path) -> std::io::Result<String> {
    let root = path.parent().and_then(Path::parent).unwrap_or(path);
    Ok(String::from_utf8_lossy(&crate::worker_files::read(root, path)?).into_owned())
}

/// A declined fix's report, as the finding will record it.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Decline {
    class: Option<ClosureClass>,
    /// `"<classification>: <explanation>"`, or the whole report when it
    /// classifies nothing.
    reason: String,
    /// The `Holds while:` line: the condition in the code that makes the
    /// verdict true.
    holds_while: Option<String>,
    /// The `Depends on:` paths the verdict rests on.
    depends_on: Vec<String>,
}

/// Parse a declined fix's report.
///
/// The first line names the classification (`Classification: superseded`;
/// Markdown emphasis around it is ignored). Optional `Holds while:` and
/// `Depends on:` lines may follow it directly, and the explanation comes
/// after them. The reason is `"<classification>: <explanation>"`, the
/// shape a closed-PR harvest records. A report whose first line names no
/// classification, or that explains nothing after it, keeps its whole text
/// and has none: nothing then says the premise failed, so nothing may
/// suppress it.
fn parse_decline(report: &str) -> Decline {
    let body = report.trim_start();
    let (first, rest) = body.split_once('\n').unwrap_or((body, ""));
    let class = header(first)
        .filter(|(key, _)| key == "classification")
        .and_then(|(_, word)| {
            word.trim_matches('`')
                .to_ascii_lowercase()
                .parse::<ClosureClass>()
                .ok()
        });
    let mut holds_while = None;
    let mut depends_on = Vec::new();
    let mut lines = rest.lines().peekable();
    while let Some(line) = lines.peek() {
        match header(line) {
            Some((key, value)) if key == "holds while" => holds_while = Some(value),
            Some((key, value)) if key == "depends on" => depends_on.extend(
                value
                    .split(',')
                    .map(str::trim)
                    .filter(|p| !p.is_empty())
                    .map(str::to_owned),
            ),
            _ if line.trim().is_empty() => {}
            _ => break,
        }
        lines.next();
    }
    let explanation = lines.collect::<Vec<_>>().join("\n");
    let explanation = explanation.trim();
    let class = class.filter(|_| !explanation.is_empty());
    let Some(class) = class else {
        return Decline {
            class: None,
            reason: report.chars().take(500).collect(),
            holds_while: None,
            depends_on: Vec::new(),
        };
    };
    // The bound every verdict reason gets: a suppressing one is injected
    // into every later scan's suppression list.
    Decline {
        class: Some(class),
        reason: format!("{class}: {explanation}")
            .chars()
            .take(500)
            .collect(),
        holds_while,
        depends_on,
    }
}

/// A `Key: value` header line of a worker's report, its key lowercased and
/// stripped of Markdown emphasis and a list bullet (`- **Holds while:**`),
/// its value stripped of surrounding emphasis.
fn header(line: &str) -> Option<(String, String)> {
    let (key, value) = line.split_once(':')?;
    let key: String = key
        .chars()
        .filter(|c| !matches!(c, '*' | '`' | '_' | '#'))
        .collect();
    let key = key.trim().trim_start_matches('-').trim();
    let value = value.trim_matches(|c: char| c == '*' || c.is_whitespace());
    Some((key.to_ascii_lowercase(), value.to_owned()))
}

/// The report a fix worker declines with: `NOT-A-BUG.md` for a bug,
/// `DECLINED.md` for any other finding.
fn decline_report(kind: FindingType) -> &'static str {
    if kind == FindingType::Bug {
        "NOT-A-BUG.md"
    } else {
        "DECLINED.md"
    }
}

/// Read the worker's result and decide the attempt's outcome. Shipping is
/// part of deciding (a push or a PR that fails is a failed attempt), with
/// what the review loop left ([`review::review_fix`]); a report starts the
/// fix over unless it is the review's own hold
/// ([`review::Reviewed::concluded_on_report`]). An error leaves the claim
/// to the caller, which releases it.
async fn conclude_fix(
    (cfg, backend, lane): (&Config, &dyn Backend, &mut Lane),
    start: &FixStart,
    (state, publish_only): (JobState, bool),
    reviewed: &mut review::Reviewed,
) -> anyhow::Result<FixOutcome> {
    let finding = &start.finding;
    let fid = finding.id;
    let worktree = &start.ws.tree;
    let decline_file = worktree.join(decline_report(finding.kind));
    let blocked_file = worktree.join(BLOCKED_REPORT);
    let root = &start.ws.root;
    let declined = crate::worker_files::left(root, &decline_file);
    let report_file = if declined {
        Some(&decline_file)
    } else if crate::worker_files::left(root, &blocked_file) {
        Some(&blocked_file)
    } else {
        None
    };
    // Any bytes the worker wrote are its report; only a file that cannot be
    // read at all (a directory, permissions) is an error, and that must not
    // strand the finding at `fixing` (the caller releases the claim).
    let report = match report_file.map(|f| read_report(f)).transpose() {
        Ok(report) => report,
        Err(e) => anyhow::bail!("fix #{fid}: cannot read the worker's report: {e}"),
    };
    if report.is_some() {
        reviewed.concluded_on_report();
    }
    if declined {
        return Ok(FixOutcome::Declined(parse_decline(
            &report.unwrap_or_default(),
        )));
    }
    if let Some(report) = report {
        return Ok(FixOutcome::Held { report });
    }

    if let Some(outage) = &reviewed.offline {
        return Ok(FixOutcome::Offline {
            outage: outage.clone(),
            publishing: false,
        });
    }
    if let Some(failure) = &reviewed.failure {
        return Ok(FixOutcome::Failed {
            failure: failure.clone(),
        });
    }
    // An attempt the review did not end ships nothing unless its fixer
    // finished: a paused, failed or killed fixer (a first run that stopped
    // after describing its fix, or half an answer to a review) has not been
    // reviewed, and the attempt that finishes it will be. One that finished
    // without a review left nothing to ship, or its commits could not be
    // listed: either way nothing unreviewed is pushed.
    let ending = match &reviewed.ending {
        Some(ending) => ending.clone(),
        // Its review found why ([`review::Reviewed::unready`]); git that
        // could not answer ended the attempt on its failure above.
        None if state == JobState::Done => {
            return Ok(FixOutcome::Failed {
                failure: reviewed
                    .unready
                    .clone()
                    .unwrap_or_else(|| "nothing to ship".to_owned()),
            });
        }
        None if state == JobState::Suspended => return Ok(FixOutcome::Suspended),
        None => {
            return Ok(FixOutcome::Failed {
                failure: format!("worker {state}"),
            });
        }
    };
    let ShipFailure { failure, at } = match ship_pr(
        lane,
        (&start.repo, &start.ws),
        &start.branch,
        &start.pinned,
        state,
        &ending,
    )
    .await
    {
        Ok(shipped) => return Ok(shipped),
        Err(failure) => failure,
    };
    if state == JobState::Suspended {
        // A suspension is a pause, not a failure: counting it toward the
        // streak would turn three pauses of one healthy fix into "stuck".
        return Ok(FixOutcome::Suspended);
    }
    // Finished work only publishes: a fixer that finished, or a retry of
    // an attempt kept only to publish, which ships its verdict however its
    // own run ended. A fixer that failed or was killed partway (shipped
    // anyway with review off) is not finished, and is not kept as if it
    // were. Kept to publish, refused, offline or failed on the daemon's
    // side, the job is at its publish ([`review::Step::Publish`]): the
    // retry ships this same verdict on this same tree, without reviewing
    // it again and running no model.
    let finished = state == JobState::Done || publish_only;
    match at {
        ShipFailedAt::Daemon if finished => return Ok(FixOutcome::Unpublished { failure }),
        ShipFailedAt::Work | ShipFailedAt::Daemon => return Ok(FixOutcome::Failed { failure }),
        ShipFailedAt::Forge => {}
    }
    if let Some(host) = forge_unreachable_now(cfg, &start.repo.url, backend).await {
        return Ok(FixOutcome::Offline {
            outage: Outage::Unreachable(host),
            publishing: finished,
        });
    }
    Ok(if finished {
        FixOutcome::Unpublished { failure }
    } else {
        FixOutcome::Failed { failure }
    })
}

/// Count a failed fix attempt in the finding's streak. The
/// [`MAX_CONSECUTIVE_SAME_FAILURE`]th identical failure holds the work for
/// the operator ([`Store::hold_work`]) as `at_limit` — `stuck`, or
/// `gave_up` when the give-up ceiling's failure completed the streak —
/// with `job` as its checkpoint if a worker ran in it, at `step`, the step
/// record `job` ended with, when there is one: a checkpoint dropped before
/// this count (a given-up chain, a publish that failed before the forge)
/// lost its step with it, and a `continue` resumes where `job` stopped,
/// not at the fixer's playbook. Short of the limit the fix tier tries
/// again. `detail` follows the failure in the hold and the event: the
/// worker's output tail, why a chain gave up, or why a tree could not be
/// made.
///
/// Every failed fix is counted here — a worker's ([`record_fix_outcome`]),
/// a given-up resume chain ([`count_given_up_chain`]) and a tree that could
/// not be made ([`count_unmade_tree`]) alike — so they cannot drift apart
/// on what a stuck fix becomes. A count or a hold that could not be
/// recorded is reported as such and ends nothing.
async fn record_fix_failure(
    store: &JobStore,
    (fid, job, step): (i64, i64, Option<&str>),
    failure: &str,
    detail: &str,
    at_limit: HoldReason,
    summary: &mut CycleSummary,
) {
    summary.failure = Some(failure.to_owned());
    summary.outcome = Some("requeued".into());
    let streak = match store
        .record_work_failure(fid, FindingJobKind::Fix, failure)
        .await
    {
        Ok(Some(streak)) => streak,
        Ok(None) => {
            let message = format!(
                "#{fid} incomplete ({failure}), not counted: it has left the fix tier. \
                 tail: {detail}"
            );
            let _ = fix_event(store, "fix", fid, job, message).await;
            return;
        }
        Err(e) => {
            let message =
                format!("#{fid} incomplete ({failure}), not counted: {e}. tail: {detail}");
            let _ = fix_event(store, "fix", fid, job, message).await;
            return;
        }
    };
    if streak < failure_limit(failure) {
        let message = format!("#{fid} incomplete ({failure}). tail: {detail}");
        let _ = fix_event(store, "fix", fid, job, message).await;
        return;
    }
    let report = format!("{failure}\n\n{detail}");
    let held = match step {
        Some(step) => {
            store
                .hold_fix_at(fid, (at_limit, &report), Some(job), step)
                .await
        }
        None => {
            store
                .hold_work(fid, FindingJobKind::Fix, at_limit, &report, Some(job))
                .await
        }
    };
    let message = match held {
        Ok(true) => {
            summary.outcome = Some("held".into());
            summary.attempts = Some(streak);
            format!("#{fid} held after {streak} identical failures ({failure}). tail: {detail}")
        }
        Ok(false) => format!(
            "#{fid} {streak} identical failures ({failure}), but it has left the fix tier; \
             nothing held. tail: {detail}"
        ),
        Err(e) => format!(
            "#{fid} {streak} identical failures ({failure}), but holding it failed: {e}; \
             will retry. tail: {detail}"
        ),
    };
    let _ = fix_event(store, "fix", fid, job, message).await;
}

/// How [`open_workspace`] reports a tree it could not make, and the
/// failure a finding's work that hit it records in its streak.
const TREE_NOT_MADE: &str = "workspace not created";

/// Count an engage whose tree could not be made ([`open_workspace`] has
/// failed its job and logged why) as a failed engage under the fixed
/// [`TREE_NOT_MADE`], as for every other kind. Uncounted, the flagged PR
/// stays in the engage tier, the highest of them, and is picked every
/// cycle.
async fn count_unmade_engage_tree(
    store: &JobStore,
    fid: i64,
    job: i64,
    mut summary: CycleSummary,
) -> CycleSummary {
    if summary.skipped.is_some() {
        // Counted on the repo's `sync` ([`stop_repo`]), not on this engage.
        return summary;
    }
    let note = summary.failure.clone().unwrap_or_default();
    let held = record_engage_failure(
        store,
        fid,
        Some(job),
        TREE_NOT_MADE,
        &note,
        HoldReason::Stuck,
    )
    .await;
    summary.outcome = Some(if held { "held" } else { "retry" }.into());
    summary
}

/// The failure a work item records when the backend could not run its
/// worker at all (`Backend::run` returned an error). The error follows it
/// in the detail; it is not the key, which must stay the same for one
/// outage to count as identical failures.
const RUNNER_ERROR: &str = "runner error";

/// Whose work an attempt was: a finding's, a repo's, or a PR review's
/// round over `range` (base, head).
#[derive(Clone, Copy)]
enum WorkOf<'a> {
    Finding(FindingJobKind, i64),
    Repo(RepoJobKind, &'a Repo),
    Pr {
        review: &'a PrReviewRow,
        range: (&'a str, &'a str),
    },
}

impl WorkOf<'_> {
    fn job_kind(self) -> JobKind {
        match self {
            Self::Finding(kind, _) => kind.into(),
            Self::Repo(kind, _) => kind.into(),
            Self::Pr { .. } => PrJobKind::Review.into(),
        }
    }

    fn finding_id(self) -> Option<i64> {
        match self {
            Self::Finding(_, fid) => Some(fid),
            Self::Repo(..) | Self::Pr { .. } => None,
        }
    }
}

/// Count work whose backend failed before any worker ran (WORK-MODEL.md
/// §7). The job is closed `failed` as unstarted rather than left
/// `running`, and the failure goes through the work item's own streak, so
/// a backend that keeps failing ends in a hold instead of the same work
/// being picked again every cycle. The caller releases what it holds (a
/// fix's claim, the tree) and returns the error, which fails the cycle as
/// before.
///
/// Unless a host the work needs is unreachable now ([`unreachable_now`]):
/// a backend that cannot start a worker offline is the network's failure.
/// Then the job is closed with that note, nothing is counted, and the
/// returned summary ends the cycle denied for the host, as the network
/// gate's own denial does (#95).
async fn runner_failed(
    store: &JobStore,
    (cfg, backend, repo_url): (&Config, &dyn Backend, &str),
    (work, running): (WorkOf<'_>, RunningJob),
    err: &anyhow::Error,
) -> Option<CycleSummary> {
    let job = running.id();
    if let Some(host) = unreachable_now(cfg, repo_url, backend).await {
        log_write_failure(
            running
                .fail_unstarted(
                    &format!("offline: {host} unreachable; {RUNNER_ERROR}: {err}"),
                    None,
                )
                .await,
            format_args!("job {job}: failing unstarted"),
        );
        return Some(
            offline_denial(store, work.job_kind(), work.finding_id(), Some(job), host).await,
        );
    }
    let detail = format!("{RUNNER_ERROR}: {err}");
    log_write_failure(
        running.fail_unstarted(&detail, None).await,
        format_args!("job {job}: failing unstarted"),
    );
    let mut summary = CycleSummary::default();
    let (kind, fid) = match work {
        WorkOf::Finding(kind, fid) => (kind, fid),
        WorkOf::Repo(kind, repo) => {
            record_repo_failure(
                RepoStreak::Job(store, kind),
                (repo.id, &repo.name),
                Some(job),
                RUNNER_ERROR,
                &detail,
                HoldReason::Stuck,
            )
            .await;
            return None;
        }
        WorkOf::Pr { review, range } => {
            pr_review::count_failure(store, review, Some(job), range, &detail).await;
            return None;
        }
    };
    match kind {
        FindingJobKind::Recheck => {
            handle_recheck_failure(
                store,
                &mut summary,
                fid,
                Some(job),
                RUNNER_ERROR,
                &detail,
                HoldReason::Stuck,
                None,
            )
            .await;
        }
        FindingJobKind::Fix => {
            record_fix_failure(
                store,
                (fid, job, None),
                RUNNER_ERROR,
                &err.to_string(),
                HoldReason::Stuck,
                &mut summary,
            )
            .await;
        }
        FindingJobKind::Engage => {
            record_engage_failure(
                store,
                fid,
                Some(job),
                RUNNER_ERROR,
                &detail,
                HoldReason::Stuck,
            )
            .await;
        }
        FindingJobKind::Harvest => {
            record_harvest_failure(
                store,
                fid,
                Some(job),
                RUNNER_ERROR,
                &detail,
                HoldReason::Stuck,
            )
            .await;
        }
    }
    None
}

/// Count a fix whose tree could not be made ([`open_workspace`] has failed
/// its job and logged why) as a failed attempt ([`record_fix_failure`]),
/// then release the claim. Uncounted, the finding would go back to
/// `queued` unchanged, the oldest-first pick would take it again every
/// cycle, and no other queued fix would run. The streak records the fixed
/// [`TREE_NOT_MADE`], not the reason: that quotes git, which can name this
/// job's own tree, so it differs on every attempt and would reset the
/// streak each time. The reason follows it in the report, and the summary
/// keeps it whole.
async fn count_unmade_tree(
    store: &JobStore,
    claim: FixClaim,
    job: i64,
    mut summary: CycleSummary,
) -> CycleSummary {
    let fid = claim.finding_id();
    if summary.skipped.is_some() {
        // Counted on the repo's `sync` ([`stop_repo`]), not on this fix.
        release_claim(claim).await;
        return summary;
    }
    let note = summary.failure.take().unwrap_or_default();
    let why = note
        .strip_prefix(TREE_NOT_MADE)
        .and_then(|rest| rest.strip_prefix(": "))
        .unwrap_or(&note);
    // Counted while the claim still holds the finding, as a worker's
    // failure is ([`record_fix_outcome`]).
    record_fix_failure(
        store,
        (fid, job, None),
        TREE_NOT_MADE,
        why,
        HoldReason::Stuck,
        &mut summary,
    )
    .await;
    release_claim(claim).await;
    summary.failure = Some(note);
    summary
}

/// Count a fix whose tree could not be put back to the one a reviewer or a
/// curator was shown ([`review::put_back`]) as a failed attempt under the
/// fixed [`review::TREE_NOT_RESTORED`], with `why` as the detail
/// ([`record_fix_failure`]), and end it. No worker ran: the job fails
/// unstarted, so the kept checkpoint and its step record stay, and the
/// next attempt tries again; the third such failure in a row holds the fix
/// `stuck`, with `why` in the report, for the operator to clean the tree
/// up. Its `continue` resumes the fix at the step it was at, the review
/// hold's issues to answer among them.
async fn count_unrestored_tree(
    lane: &mut Lane,
    store: &JobStore,
    (start, running, claim): (FixStart, RunningJob, FixClaim),
    why: &str,
) -> CycleSummary {
    let (fid, job) = (start.finding.id, start.job);
    let note = format!("{}: {why}", review::TREE_NOT_RESTORED);
    log_write_failure(
        running.fail_unstarted(&note, None).await,
        format_args!("job {job}: failing unstarted"),
    );
    let mut summary = CycleSummary {
        kind: Some(FindingJobKind::Fix.into()),
        finding_id: Some(fid),
        job_id: Some(job),
        state: Some(JobState::Failed),
        branch: Some(start.branch.clone()),
        ..Default::default()
    };
    // Counted while the claim still holds the finding, as a worker's
    // failure is ([`record_fix_outcome`]).
    record_fix_failure(
        store,
        (fid, job, None),
        review::TREE_NOT_RESTORED,
        why,
        HoldReason::Stuck,
        &mut summary,
    )
    .await;
    release_claim(claim).await;
    close_workspace(lane, start.ws).await;
    summary.failure = Some(note);
    summary
}

/// Why a fix did not ship: the failure as the streak counts it, and
/// where it came from.
struct ShipFailure {
    failure: String,
    at: ShipFailedAt,
}

/// Where a publish failed ([`ShipFailure`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ShipFailedAt {
    /// The work's own: nothing to ship (no commits, no description), or
    /// commits that use Git LFS. Not kept.
    Work,
    /// The forge (the push, the PR's creation): the failures a network
    /// that went away can cause.
    Forge,
    /// The daemon's side of the publish, with nothing wrong in the work: its
    /// commits could not be fetched from the job repo, or not be checked
    /// for Git LFS (a ref lock, a full disk, a timeout, bwrap failing).
    /// Kept to publish, as a refused push is, under its fixed key.
    Daemon,
}

impl ShipFailure {
    fn local(failure: String) -> Self {
        Self {
            failure,
            at: ShipFailedAt::Work,
        }
    }

    fn forge(failure: String) -> Self {
        Self {
            failure,
            at: ShipFailedAt::Forge,
        }
    }

    fn daemon(failure: String) -> Self {
        Self {
            failure,
            at: ShipFailedAt::Daemon,
        }
    }
}

/// Before a worker's `commit`, fetched into `clone`, is pushed: an error
/// ([`COMMITS_USE_LFS`]) where it uses Git LFS ([`crate::clones::uses_lfs`]),
/// whatever the default branch does (a worker that brought LFS in), or
/// ([`COMMITS_LFS_UNCHECKED`], the daemon's: [`ShipFailedAt::Daemon`]) where
/// git cannot say.
async fn lfs_free(clone: &Path, commit: &str) -> Result<(), ShipFailure> {
    let (at, rev) = (clone.to_owned(), commit.to_owned());
    // Named by its id (`commit` may be a ref the snapshot fetched into).
    let (sha, found) = crate::child::spawn_blocking(move || {
        let sha = crate::workspace::resolve(&at, &rev).unwrap_or(rev);
        let found = crate::clones::uses_lfs(&at, &sha);
        (sha, found)
    })
    .await
    .unwrap_or_else(|_| (commit.to_owned(), Err("spawn error".to_owned())));
    let short = sha.get(..12).unwrap_or(&sha);
    match found {
        Ok(None) => Ok(()),
        Ok(Some(path)) => Err(ShipFailure::local(format!(
            "{COMMITS_USE_LFS}: {path} assigns filter=lfs at {short}, which hunter does not \
             support; nothing is pushed"
        ))),
        Err(e) => Err(ShipFailure::daemon(format!("{COMMITS_LFS_UNCHECKED}: {e}"))),
    }
}

/// Push the fix branch and open its draft PR ([`FixOutcome::Shipped`]), or why
/// not. Nothing to ship (no commits, no `PR-DESCRIPTION.md`, a worker
/// that did not finish) is a failure like a push that fails.
///
/// What the pre-PR review ended with ([`review::Ending`]) says what
/// ships: the commit (`HEAD` unless a reviewer moved it) and the note that
/// follows the description in the PR body. The title is the worker's own
/// ([`title_and_body`]), or the shipped commit's subject without one.
///
/// The commits are fetched from the job repo into the clone first
/// ([`OpenWorkspace::snapshot`], under the clone's permit taken in
/// `lane`), and listed, pushed and read from there: the real objects,
/// with the clone's config and the operator's credentials, whatever the
/// job repo's own config says.
async fn ship_pr(
    lane: &mut Lane,
    (repo, ws): (&Repo, &OpenWorkspace),
    branch: &str,
    pinned: &str,
    state: JobState,
    ending: &review::Ending,
) -> Result<FixOutcome, ShipFailure> {
    let _phase = crate::activity::job_phase(JobPhase::Publishing);
    let db = repo.default_branch.clone();
    let worktree = &ws.tree;
    let clone = ws.clone.clone();
    let wants: Vec<String> = ending.head.iter().cloned().collect();
    let rev = ending.head.clone().unwrap_or_else(|| ws.fetched("HEAD"));
    // The worker's own commits: those on top of the commit its tree was
    // created at. Not `origin/<default>..HEAD`: that ref moves under a
    // running worker (fetch-ahead, a dependency scan's fetch), and after a
    // rewrite of the default branch it would name the dropped upstream
    // commits as the worker's and ship them as a PR.
    let range = format!("{pinned}..{rev}");
    let (rc, commits) = match ws.snapshot(lane, &wants).await {
        Ok(()) => {
            let c = clone.clone();
            crate::child::spawn_blocking(move || Unheld::Commits { range: &range }.run(&c, 30))
                .await
                .unwrap_or((127, String::new()))
        }
        Err(e) => (128, e),
    };
    let commits = commits.trim();
    // Read beneath the workspace root, never through a symlink: one to a
    // file of the operator's would be posted as the PR's body
    // (`crate::worker_files`). One that cannot be read so is no
    // description.
    let pr_desc = worktree.join("PR-DESCRIPTION.md");
    let description = crate::worker_files::read(&ws.root, &pr_desc)
        .ok()
        .map(|bytes| String::from_utf8_lossy(&bytes).into_owned());
    // The daemon's failure first, whatever the run's state: whether that
    // keeps the attempt is `conclude_fix`'s to say, by whether its work is
    // finished (a publish-only retry ships its verdict however its own run
    // ended), and a worker's state read first would hide it.
    let Some(description) = description.filter(|_| rc == 0 && !commits.is_empty()) else {
        return Err(if rc != 0 {
            // Whole up to a snapshot's message, which keeps git's last 300
            // bytes behind its own words.
            ShipFailure::daemon(format!(
                "{COMMITS_UNLISTED}: {}",
                crate::util::tail(commits, 400)
            ))
        } else if state != JobState::Done {
            ShipFailure::local(format!("worker {state}"))
        } else if commits.is_empty() {
            ShipFailure::local("no commits".to_owned())
        } else {
            ShipFailure::local("no PR-DESCRIPTION.md".to_owned())
        });
    };
    lfs_free(&clone, &rev).await?;

    let f = forge::forge_for(repo.forge);
    // The URL as stored, which the clone fetches over too: whatever
    // credentials the operator set up for it (an https remote's credential
    // helper, an ssh remote's keys) are the ones that can push.
    let push_url = repo.url.clone();
    let from = clone.clone();
    // Always to the branch by name, from the commit fetched into the
    // clone ([`OpenWorkspace::fetched`]).
    let refspec = format!("{rev}:refs/heads/{branch}");
    let (prc, pout) = crate::child::spawn_blocking(move || {
        Unheld::Push {
            force: Force::Always,
            url: &push_url,
            refspec: &refspec,
        }
        .run(&from, 600)
    })
    .await
    .unwrap_or((127, "spawn error".to_owned()));
    if prc != 0 {
        let tail = crate::util::tail(&pout, 300);
        return Err(ShipFailure::forge(format!("push failed: {tail}")));
    }
    if f.owner_repo(&repo.url).is_none() {
        return Err(ShipFailure::local(format!(
            "unparseable repo url for PR: {:?}",
            repo.url
        )));
    }
    let (title, body) = title_and_body(&description);
    let mut body = body.to_owned();
    if let Some(note) = &ending.note {
        body = format!("{}\n\n{note}\n", body.trim_end());
    }
    let titled = title.is_some();
    let title = if let Some(title) = title {
        title.to_owned()
    } else {
        crate::child::spawn_blocking(move || Unheld::Subject { rev: &rev }.run(&clone, 30))
            .await
            .map_or_else(|_| String::new(), |(_, out)| out)
    };
    let title = title.trim();
    let title = if title.is_empty() { branch } else { title };
    let shipped = |pr_url, recovered| FixOutcome::Shipped {
        pr_url,
        recovered,
        titled,
    };
    match f.create_pr(Path::new(&repo.path), branch, &db, title, &body) {
        Ok(pr_url) => Ok(shipped(pr_url, false)),
        Err(e) => {
            let err_msg = e.to_string();
            if err_msg.contains("already exists")
                && let Some(pr_url) = extract_pr_url(&err_msg)
            {
                return Ok(shipped(pr_url, true));
            }
            Err(ShipFailure::forge(format!(
                "PR create failed: {}",
                create_failure_text(&err_msg)
            )))
        }
    }
}

/// The PR's title and body, from the worker's `PR-DESCRIPTION.md`: a first
/// line `Title: <text>` is the title, and the body is what follows it. The
/// worker keeps the description current through every review round, so
/// the title says what the change is when it ships, not what it was
/// before the review.
///
/// The line is matched exactly, at the very start of the file: a looser
/// match would take a heading or a sentence of an older description for
/// one. `None`: no such line (a description written before one was asked
/// for, or one that spells it another way) and the whole text is the
/// body, or a line that names nothing, which is dropped. The PR then takes
/// its commit's subject, and the ship event says so.
fn title_and_body(description: &str) -> (Option<&str>, &str) {
    let (first, rest) = description.split_once('\n').unwrap_or((description, ""));
    match first.strip_prefix("Title:").map(str::trim) {
        Some("") => (None, rest.trim_start()),
        Some(title) => (Some(title), rest.trim_start()),
        None => (None, description),
    }
}

/// The longest text of a failed PR create that is recorded.
const CREATE_FAILURE_MAX: usize = 300;

/// What is recorded of a failed PR create's error: all of it when short,
/// otherwise its first line, the forge layer's diagnosis (`… failed
/// (rc=1)`, `… succeeded but printed no MR URL`, a timeout), and the end
/// of the tool's output, where glab names the API's answer after a
/// preamble of a few hundred characters.
fn create_failure_text(err: &str) -> String {
    if err.len() <= CREATE_FAILURE_MAX {
        return err.to_owned();
    }
    let mut cut = err
        .find('\n')
        .unwrap_or(err.len())
        .min(CREATE_FAILURE_MAX / 2);
    while !err.is_char_boundary(cut) {
        cut -= 1;
    }
    let head = err[..cut].trim_end();
    let rest = err[cut..].trim_start();
    let tail = crate::util::tail(rest, CREATE_FAILURE_MAX - head.len());
    format!("{head} … {tail}")
}

/// Log a fix-job event against its job and finding.
async fn fix_event(
    store: &Store,
    kind: &str,
    fid: i64,
    job: i64,
    message: String,
) -> sqlx::Result<()> {
    store.log_event(kind, &message, Some(job), Some(fid)).await
}

/// A worker's `BLOCKED.md`: the fix is held for the operator as a missing
/// prerequisite ([`hold_on_report`]), at the step record `step` its
/// `continue` resumes, and the claim goes back to `queued`, where the fix
/// tier skips held work. The budget override is left alone: nothing
/// concluded.
async fn hold_prerequisite(
    store: &JobStore,
    start: &FixStart,
    claim: FixClaim,
    (report, step): (&str, &str),
    summary: &mut CycleSummary,
) -> anyhow::Result<()> {
    let fid = claim.finding_id();
    let held = hold_on_report(
        store,
        FindingJobKind::Fix,
        fid,
        start.job,
        &start.ws,
        report,
        Some(step),
    )
    .await;
    release_claim(claim).await;
    if !held? {
        anyhow::bail!("fix #{fid}: BLOCKED.md, but the fix has left its tier; nothing held");
    }
    summary.outcome = Some("held".into());
    Ok(())
}

/// A fix the worker declined (`NOT-A-BUG.md` / `DECLINED.md`): the finding
/// takes its classification's status with the worker's reason, as a closed
/// PR's does. Only `wrong` and `unwanted` suppress; most declines are work
/// that landed another way, and rejecting those told every later scan to
/// stop reporting valid findings. An unclassified decline goes back to
/// triage (`new`), like an `abandoned` closure. A suppressing verdict is
/// anchored to the commit the fix's tree was created at.
async fn record_declined_fix(
    store: &Store,
    finding: &Finding,
    start: &FixStart,
    claim: FixClaim,
    decline: Decline,
    summary: &mut CycleSummary,
) {
    let fid = finding.id;
    let job = start.job;
    let Decline {
        class,
        reason,
        holds_while,
        depends_on,
    } = decline;
    let reason = reason.as_str();
    let status = crate::transition::decline_status(class);
    let anchor = crate::suppression::verdict_anchor(
        status.into(),
        &start.pinned,
        finding,
        holds_while.as_deref(),
        &depends_on,
    );
    match claim.conclude(class, reason, anchor.as_ref()).await {
        Ok(Moved::Applied) => {}
        // Something moved the finding off its claim meanwhile, and that
        // decision stands: the decline records nothing.
        Ok(Moved::Conflict { now }) => {
            let edge = (FindingStatus::Fixing, status);
            log_not_moved(store, fid, Some(job), "fix", edge, now).await;
            return;
        }
        // A claim whose verdict could not be written goes back to `queued`,
        // to run again: it got no verdict to report.
        Err((claim, e)) => {
            log_write_failure(Err::<(), _>(e), format_args!("#{fid}: verdict -> {status}"));
            release_claim(claim).await;
            return;
        }
    }
    let first_line: String = reason
        .lines()
        .next()
        .map_or_default(|l| l.chars().take(120).collect());
    let message = match class {
        Some(class) => format!("#{fid} declined by worker as {class} -> {status}: {first_line}"),
        None => {
            format!("#{fid} declined by worker without a classification -> {status}: {first_line}")
        }
    };
    let _ = fix_event(store, "fix", fid, job, message).await;
    summary.outcome = Some(FindingStatus::from(status).as_str().into());
}

/// The `ship` event of a fix whose PR is open ([`FixOutcome::Shipped`]).
/// A PR that took its commit's subject for a title says so: the worker
/// was asked for a title line, and a miss nobody is told of stays a miss.
fn shipped_message(fid: i64, pr_url: &str, recovered: bool, titled: bool) -> String {
    if recovered {
        format!("#{fid} recovered existing PR: {pr_url}")
    } else if titled {
        format!("#{fid} draft PR: {pr_url}")
    } else {
        format!(
            "#{fid} draft PR: {pr_url}, titled by its commit's subject: \
             PR-DESCRIPTION.md does not start with a `Title: ...` line"
        )
    }
}

/// Write a fix outcome: the finding's status, the event, and the summary.
/// A one-shot budget override is spent by every outcome but a `BLOCKED.md`
/// hold, a decline, and an attempt that could not publish offline (none of
/// them concluded the work's attempt; a streak's hold did, and spends it);
/// any outcome that leaves the finding `fixing` returns it to `queued`.
/// An outcome that keeps the attempt as the checkpoint keeps `step`, the
/// step record it ended with, as where the fix continues. Every outcome
/// ends `claim`.
async fn record_fix_outcome(
    store: &JobStore,
    (start, claim): (&FixStart, FixClaim),
    outcome: FixOutcome,
    (stdout_tail, step): (&str, &str),
    summary: &mut CycleSummary,
) -> anyhow::Result<()> {
    let finding = &start.finding;
    let fid = finding.id;
    let job = start.job;
    let tail = crate::util::tail(stdout_tail, 300);
    // The claim still to release once the outcome is written: none once
    // the finding has moved on to `pr_open`.
    let unreleased = match outcome {
        FixOutcome::Held { report } => {
            return hold_prerequisite(store, start, claim, (&report, step), summary).await;
        }
        FixOutcome::Declined(decline) => {
            record_declined_fix(store, finding, start, claim, decline, summary).await;
            return Ok(());
        }
        FixOutcome::Shipped {
            pr_url,
            recovered,
            titled,
        } => {
            // A claim whose `pr_open` could not be written goes back to
            // `queued`, so its outcome is not `pr_open` either.
            let (lost, unopened) = match claim.open_pr(&pr_url).await {
                Ok(Moved::Applied) => (false, None),
                // The PR exists, but something moved the finding off its
                // claim meanwhile, and that decision stands: it is not
                // `pr_open`, and nothing is left to release.
                Ok(Moved::Conflict { now }) => {
                    let edge = (FindingStatus::Fixing, FindingStatus::PrOpen);
                    log_not_moved(store, fid, Some(job), "ship", edge, now).await;
                    (true, None)
                }
                Err((claim, e)) => {
                    log_write_failure(
                        Err::<(), _>(e),
                        format_args!("#{fid}: status -> pr_open ({pr_url})"),
                    );
                    (true, Some(claim))
                }
            };
            let message = shipped_message(fid, &pr_url, recovered, titled);
            let _ = fix_event(store, "ship", fid, job, message).await;
            if !lost {
                summary.outcome = Some("pr_open".into());
            }
            summary.pr_url = Some(pr_url);
            unopened
        }
        FixOutcome::Suspended => {
            // Back to queued below, where the fix tier continues it.
            let _ = fix_event(
                store,
                "fix",
                fid,
                job,
                format!(
                    "#{fid} suspended; worktree kept at {} for the resume. tail: {tail}",
                    start.ws.tree.display()
                ),
            )
            .await;
            summary.outcome = Some("suspended".into());
            summary.worktree = Some(start.ws.tree.to_string_lossy().into_owned());
            Some(claim)
        }
        FixOutcome::Failed { failure } => {
            record_failed_fix(store, (fid, job, step), &failure, tail, summary).await;
            Some(claim)
        }
        FixOutcome::Unpublished { failure } => {
            // Kept to publish, so nothing concluded: a one-shot override
            // is kept for the attempt that publishes, as offline. A hold
            // from the streak concludes it, and spends the override.
            record_unpublished_fix(store, (fid, job, step), failure, tail, summary).await;
            if summary.outcome.as_deref() != Some("held") {
                release_claim(claim).await;
                return Ok(());
            }
            Some(claim)
        }
        FixOutcome::Offline { outage, .. } => {
            // Nothing concluded, so a one-shot override is kept for the
            // attempt that publishes.
            log_write_failure(
                store.keep_attempt_as_checkpoint(job, Some(step)).await,
                format_args!("job {job}: keeping the unpublished attempt as the checkpoint"),
            );
            *summary = outage
                .denial(store, FindingJobKind::Fix.into(), Some(fid), Some(job))
                .await;
            release_claim(claim).await;
            return Ok(());
        }
    };
    clear_once_override(store, fid, finding.budget_override).await;
    if let Some(claim) = unreleased {
        release_claim(claim).await;
    }
    Ok(())
}

/// Count a failed fix ([`FixOutcome::Failed`]) in its streak, a hold at
/// its limit keeping `step`, the step record the attempt ended with. A
/// refused publish of unfinished work (review off ships a failed fixer's
/// commits) is not kept, but counts under the same key as a kept one
/// ([`PUBLISH_REFUSED`]): the forge's text differs on every try and would
/// reset the streak each time.
async fn record_failed_fix(
    store: &JobStore,
    (fid, job, step): (i64, i64, &str),
    failure: &str,
    tail: &str,
    summary: &mut CycleSummary,
) {
    if failure_key(failure) == PUBLISH_REFUSED {
        let detail = format!("{failure}\n\n{tail}");
        record_fix_failure(
            store,
            (fid, job, Some(step)),
            PUBLISH_REFUSED,
            &detail,
            HoldReason::Stuck,
            summary,
        )
        .await;
        summary.failure = Some(failure.to_owned());
    } else {
        let key = fix_failure_key(failure);
        let detail = if key == failure {
            tail.to_owned()
        } else {
            format!("{failure}\n\n{tail}")
        };
        record_fix_failure(
            store,
            (fid, job, Some(step)),
            key,
            &detail,
            HoldReason::Stuck,
            summary,
        )
        .await;
        summary.failure = Some(failure.to_owned());
    }
}

/// Record a finished fix the forge would not publish
/// ([`FixOutcome::Unpublished`]): the attempt becomes the checkpoint, at
/// its step record `step`, and the failure counts under the step's name
/// ([`failure_key`]), with the forge's text and the worker's tail as the
/// detail.
async fn record_unpublished_fix(
    store: &JobStore,
    (fid, job, step): (i64, i64, &str),
    failure: String,
    tail: &str,
    summary: &mut CycleSummary,
) {
    log_write_failure(
        store.keep_attempt_as_checkpoint(job, Some(step)).await,
        format_args!("job {job}: keeping the unpublished attempt as the checkpoint"),
    );
    let detail = format!("{failure}\n\n{tail}");
    let key = failure_key(&failure);
    record_fix_failure(
        store,
        (fid, job, Some(step)),
        key,
        &detail,
        HoldReason::Stuck,
        summary,
    )
    .await;
    summary.failure = Some(failure);
}

/// Run a fix's or an engage's worker on `prompt`, continuing `resume`'s
/// session, if any: unless that continuation only publishes the tree
/// its predecessor was kept with ([`ResumePlan::publishes_as_kept`]). Then
/// no worker runs ([`unrun`]): resuming the session would re-send its
/// whole transcript only to be told to change nothing and end.
async fn worker_run(
    backend: &dyn Backend,
    ws: &Workspace,
    (prompt, cap, max_wall_s): (&str, Option<i64>, i64),
    resume: Option<&ResumePlan>,
) -> anyhow::Result<RunResult> {
    if let Some(plan) = resume.filter(|r| r.publishes_as_kept()) {
        return Ok(unrun(plan));
    }
    backend
        .run(
            ws,
            prompt,
            cap,
            max_wall_s,
            JobClass::Fix,
            resume.map(|r| r.session_file.as_path()),
        )
        .await
}

/// The run of a continuation whose worker does not run: it finishes at
/// once, having spent nothing, on the predecessor's transcript, which a
/// later run continues.
fn unrun(plan: &ResumePlan) -> RunResult {
    RunResult {
        exit_code: Some(0),
        killed_reason: None,
        tokens_new: 0,
        tokens_worked: 0,
        calls: 0,
        session_file: Some(plan.session_file.to_string_lossy().into_owned()),
        duration_s: 0.0,
        stdout_tail: String::new(),
        usage_delta: None,
    }
}

/// Run a fix job (`scheduler.run_fix`): start it ([`start_fix`]), run its
/// steps from the one its record names ([`review::Step`]), then decide
/// ([`conclude_fix`]) and record ([`record_fix_outcome`]) what the attempt
/// amounts to.
#[allow(
    clippy::too_many_lines,
    reason = "the attempt's steps in the order they must run, each with its own early end"
)]
pub async fn run_fix(
    scope: &CycleScope<'_>,
    lane: &mut Lane,
    cfg: &Config,
    attempt: Attempt<'_, kind::Fix>,
    backend: &dyn Backend,
) -> anyhow::Result<CycleSummary> {
    let (fid, resume) = (attempt.subject().id, attempt.plan());
    let store = scope.store();
    let (start, running, claim) = match start_fix(scope, lane, cfg, attempt, backend).await? {
        Ok(start) => start,
        Err(ended) => return Ok(ended),
    };
    // Any early return from here on drops `running`: the cycle's settle
    // records the abandoned job.
    let mut record = match review::begin(store, &start, resume.is_some()).await {
        Ok(record) => record,
        Err(e) => {
            release_claim(claim).await;
            return Err(e);
        }
    };
    // A reviewer or a curator that the daemon died in, or whose changes
    // could not be undone, left the tree as it changed it, however the
    // attempt then ended (a hold, offline, a pinned commit whose publish
    // failed): it is put back to the reviewed commit before any worker runs
    // in it, or none does.
    if let Err(why) = review::put_back(store, &start, &mut record).await {
        return Ok(count_unrestored_tree(lane, store, (start, running, claim), &why).await);
    }
    // The fixer runs only at its implementation; every other step runs its
    // own runs, on the fixer's transcript. An operator's `continue` of a
    // publish the forge kept refusing (the released hold's attempt was kept
    // only to publish, [`ResumePlan::publish_only`]) goes back to the
    // implementation, whatever step it shipped at: the publish, its verdict
    // kept, so a fixer that changes nothing publishes on it; or a review or
    // a curation whose changes could not be undone (its pinned commit, the
    // tree put back above), so a review reads what the fixer's answer to
    // the forge leaves, and the forge's answer reaches an agent instead of
    // a curation that knows nothing of it. One cut off resumes as any
    // implementation does ([`review::StepRecord::reopen`]).
    // The reopened step is recorded before the fixer runs: the release
    // reaches only this attempt, so a resume after a daemon that died in
    // the fixer must find the implementation, not a publish that would
    // review and ship the fixer's half-done tree. The record says it was
    // reopened until its fixer starts, so the fixer is told only to publish
    // by whichever attempt first runs it: one that failed before its fixer
    // started leaves the release's checkpoint as it was, and the next
    // attempt the same hold to tell it. Once the fixer has started, its
    // transcript holds that prompt, and its attempt's end records the
    // reopening done: the `continue` of a later hold (one over budget, say)
    // is told what that hold was.
    let after_hold = resume.and_then(ResumePlan::after_hold);
    if resume.is_some_and(ResumePlan::publish_only) && after_hold.is_some() {
        record.reopen();
        if let Err(e) = store.set_fix_step(start.finding.id, &record.json()).await {
            release_claim(claim).await;
            return Err(e.into());
        }
    }
    let fixes = record.step() == review::Step::Implement;
    // What a resume that runs no fixer found, to put back if it runs
    // nothing (below). A cold start always runs its fixer.
    let found = (!fixes).then(|| record.json());
    let model = cfg.model_for("fix");
    let (rr, running) = if let Some(plan) = resume.filter(|_| !fixes) {
        (unrun(plan), running)
    } else {
        let prompt = match fix_prompt(cfg, resume, &start, record.reopened()) {
            Ok(prompt) => prompt,
            Err(e) => {
                release_claim(claim).await;
                return Err(e);
            }
        };
        let rr = match worker_run(
            backend,
            &start.ws,
            (&prompt, start.cap, cfg.fix_max_wall_s),
            resume,
        )
        .await
        {
            Ok(r) => r,
            Err(e) => {
                // Counted while the claim still holds the finding, as
                // a worker's failure is.
                let ran = (WorkOf::Finding(FindingJobKind::Fix, fid), running);
                let denied = runner_failed(store, (cfg, backend, &start.repo.url), ran, &e).await;
                release_claim(claim).await;
                close_workspace(lane, start.ws).await;
                return denied.ok_or_else(|| counted(e));
            }
        };
        let ran = (WorkOf::Finding(FindingJobKind::Fix, fid), running);
        match held_unstarted(store, cfg, backend, &start.repo.url, ran, &rr).await {
            ControlFlow::Continue(running) => {
                record.fixer_started();
                (rr, running)
            }
            ControlFlow::Break(denied) => {
                release_claim(claim).await;
                close_workspace(lane, start.ws).await;
                return Ok(denied);
            }
        }
    };
    // The rest of the fix (its review, the fixer's answers, the curation)
    // runs within this job: under the same grant, and the row records what
    // all of them spent.
    let mut reviewed = review::review_fix(
        scope,
        lane,
        (cfg, backend),
        &start,
        (rr, record),
        after_hold,
    )
    .await;
    // A resume that ran no fixer, when an outage stopped every run it
    // started before any did work (a reviewer, an answer or a curator
    // refused its credentials, or failed offline), ran nothing at all: its
    // step record is put back as it found it and it is closed as never
    // started, as a refused fixer is (`held_unstarted`), so the attempt it
    // continues stays the checkpoint, its resume still runs the step it
    // owes, and an outage that keeps refusing grows no chain.
    if let Some(found) = found
        && reviewed.rr.tokens_worked == 0
        && let Some(outage) = reviewed.offline.clone()
    {
        log_write_failure(
            store.set_fix_step(fid, &found).await,
            format_args!("fix #{fid}: putting the step record back"),
        );
        let job = running.id();
        log_write_failure(
            running
                .fail_unstarted(&outage.to_string(), Some(&reviewed.rr))
                .await,
            format_args!("job {job}: failing unstarted"),
        );
        release_claim(claim).await;
        close_workspace(lane, start.ws).await;
        let kind = FindingJobKind::Fix.into();
        return Ok(outage.denial(store, kind, Some(fid), Some(job)).await);
    }
    // An attempt about to publish is kept as the checkpoint, at its step,
    // until shipping moves the finding on: a daemon that dies while it
    // pushes or opens the PR resumes the publish, or with a pinned commit
    // puts the tree back and has that step again. So is one whose review
    // failed short of a verdict, at the step its retry runs again
    // ([`review::Reviewed::kept`]).
    let publishing = reviewed.publishing();
    let recorded = log_write_failure(
        record_job_at(
            store,
            running,
            &reviewed.rr,
            (model, Some(&reviewed.step()), reviewed.kept()),
            resume,
        )
        .await,
        format_args!("job {}: recording outcome", start.job),
    );
    let state = recorded
        .as_ref()
        .map_or(JobState::Failed, RecordedJob::state);
    let mut summary = CycleSummary {
        kind: Some(FindingJobKind::Fix.into()),
        finding_id: Some(fid),
        job_id: Some(start.job),
        state: Some(state),
        branch: Some(start.branch.clone()),
        tokens_new: Some(reviewed.rr.tokens_new),
        ..Default::default()
    };
    let publish_only = resume.is_some_and(ResumePlan::publish_only);
    let concluded = conclude_fix(
        (cfg, backend, lane),
        &start,
        (state, publish_only),
        &mut reviewed,
    )
    .await;
    let outcome = match concluded {
        Ok(outcome) => outcome,
        Err(e) => {
            release_claim(claim).await;
            return Err(e);
        }
    };
    // A finished fixer whose attempt shipped nothing failed, as an engage
    // whose publishing failed does: `done` is kept for an attempt that
    // reached its outcome. A refused publish is always failed with the
    // failure as its notes, whatever its run ended as, since the notes
    // are what make it wait ([`publish_retry_pending`]).
    let failed = match &outcome {
        FixOutcome::Failed { failure } => recorded
            .filter(|r| r.state() == JobState::Done)
            .map(|r| (r, failure.clone())),
        FixOutcome::Unpublished { failure } => recorded.map(|r| (r, failure.clone())),
        // Marked as kept only to publish, so the resume ceiling spares it;
        // not one cut off in review, whose work is not done.
        FixOutcome::Offline {
            outage: Outage::Unreachable(host),
            publishing: true,
        } => recorded.map(|r| (r, format!("{UNPUBLISHED_OFFLINE}: {host}"))),
        _ => None,
    };
    if let Some((recorded, failure)) = failed {
        log_write_failure(
            store.fail_job(&recorded, &failure).await,
            format_args!("job {}: failing ({failure})", start.job),
        );
    }
    // Kept to publish, but failed before reaching the forge (nothing to
    // ship): not kept, as any other failure, and the next attempt starts
    // cold.
    if publishing && let FixOutcome::Failed { failure } = &outcome {
        let message = format!("#{fid} {failure}: not kept to publish");
        log_write_failure(
            store
                .drop_checkpoint(fid, FindingJobKind::Fix, start.job, &message)
                .await,
            format_args!("job {}: dropping the publish's checkpoint", start.job),
        );
    }
    let step = reviewed.step();
    record_fix_outcome(
        store,
        (&start, claim),
        outcome,
        (&reviewed.rr.stdout_tail, &step),
        &mut summary,
    )
    .await?;
    close_workspace(lane, start.ws).await;
    Ok(summary)
}

// ---------------------------------------------------------------------------
// sync_prs helpers (`scheduler._iso_ms` … `scheduler._attention_fingerprint`)
// ---------------------------------------------------------------------------

/// ISO-8601 / RFC-3339 timestamp -> epoch ms (0 when absent/unparseable).
/// GitHub emits `2024-01-15T12:30:45Z`; GitLab may use `+00:00` suffix.
/// Handles both, plus the offset-less variant (treated as UTC).
#[allow(clippy::many_single_char_names)]
pub(crate) fn iso_ms(ts: &str) -> i64 {
    if ts.is_empty() {
        return 0;
    }
    // Try the standard-library approach: DateTime::parse_from_rfc3339 equivalent
    // via jiff/time is unavailable, so parse manually.
    // Expected: YYYY-MM-DDTHH:MM:SS[.frac](Z|+HH:MM|-HH:MM|)
    let (date_time_part, tz_offset_secs) = if let Some(pos) = ts.rfind('Z') {
        (&ts[..pos], 0i64)
    } else if let Some(pos) = ts.rfind('+').filter(|&p| p > 10) {
        // The +10 filter skips a '+' that might appear in the date portion
        let tz = &ts[pos + 1..];
        let secs = parse_tz_offset(tz);
        (&ts[..pos], secs)
    } else if let Some(pos) = ts.rfind('-').filter(|&p| p > 10) {
        let tz = &ts[pos + 1..];
        let secs = parse_tz_offset(tz);
        (&ts[..pos], -secs)
    } else {
        // No timezone suffix — treat as UTC
        (ts, 0i64)
    };
    // Parse YYYY-MM-DDTHH:MM:SS[.frac]
    let parts: Vec<&str> = date_time_part.splitn(2, 'T').collect();
    if parts.len() != 2 {
        return 0;
    }
    let date_parts: Vec<&str> = parts[0].split('-').collect();
    let time_full = parts[1];
    let time_parts: Vec<&str> = time_full.splitn(2, '.').collect();
    let hms: Vec<&str> = time_parts[0].split(':').collect();
    if date_parts.len() != 3 || hms.len() != 3 {
        return 0;
    }
    let (Ok(y), Ok(mo), Ok(d)) = (
        date_parts[0].parse::<i64>(),
        date_parts[1].parse::<u32>(),
        date_parts[2].parse::<u32>(),
    ) else {
        return 0;
    };
    let (Ok(h), Ok(mi), Ok(s)) = (
        hms[0].parse::<i64>(),
        hms[1].parse::<i64>(),
        hms[2].parse::<i64>(),
    ) else {
        return 0;
    };
    // Fractional seconds -> ms
    let frac_ms: i64 = if time_parts.len() == 2 {
        let frac = time_parts[1];
        // Timestamps come from the forge API; a malformed non-ASCII
        // fraction must not panic the slice.
        let digits = frac.len().min(3);
        let n: i64 = frac.get(..digits).unwrap_or("").parse().unwrap_or(0);
        // Scale to ms: if 1 digit, *100; 2 digits, *10; 3 digits, *1
        n * 10i64.pow((3 - digits) as u32)
    } else {
        0
    };
    // days since epoch using a simplified civil_to_days (Hinnant's algorithm)
    let epoch_days = civil_to_days(y, mo, d);
    let epoch_secs = epoch_days * 86400 + h * 3600 + mi * 60 + s - tz_offset_secs;
    epoch_secs * 1000 + frac_ms
}

/// Parse HH:MM timezone offset -> total seconds.
fn parse_tz_offset(tz: &str) -> i64 {
    let parts: Vec<&str> = tz.split(':').collect();
    let h: i64 = parts.first().and_then(|s| s.parse().ok()).unwrap_or(0);
    let m: i64 = parts.get(1).and_then(|s| s.parse().ok()).unwrap_or(0);
    h * 3600 + m * 60
}

/// Proleptic-Gregorian days since 1970-01-01 (Hinnant's `civil_from_days` inverse).
fn civil_to_days(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400) as u32;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + i64::from(doe) - 719_468
}

/// Sync PRs for all `pr_open` findings (`scheduler.sync_prs`), as `pass`:
/// no other sync of the store runs meanwhile, and each PR is read once
/// ([`PrSyncPass`]).
///
/// Up to [`PR_SYNC_CONCURRENCY`] PRs are read at once ([`sync_one_pr`]).
/// Each touches only its own finding's rows, every write is guarded where
/// it lands, and a pass reads a PR once, so their order does not matter;
/// only the order of their events does change. A pass asked to stop
/// ([`PrSyncPass::until`]) starts no further read and lets those already
/// out finish.
pub async fn sync_prs(pass: &PrSyncPass, cfg: &Config) -> SyncResult {
    use futures_util::StreamExt;
    use futures_util::stream::FuturesUnordered;
    let findings = match pass
        .store()
        .list_findings(&FindingFilter {
            status: Some(FindingStatus::PrOpen),
            ..FindingFilter::default()
        })
        .await
    {
        Ok(findings) => findings,
        Err(e) => {
            tracing::warn!("PR sync: listing open PRs: {e}");
            return SyncResult::default();
        }
    };
    // A plain loop rather than `buffer_unordered`: closures over `pass`
    // make the future fail the `Send` check the admin lane's spawn needs.
    let mut todo = findings.iter();
    let mut reading = FuturesUnordered::new();
    let mut summary = SyncResult::default();
    loop {
        // Topped up as reads finish, so a shutdown starts no further one.
        while reading.len() < PR_SYNC_CONCURRENCY && !pass.stopping() {
            let Some(f) = todo.next() else { break };
            reading.push(sync_one_pr(pass, cfg, f));
        }
        let Some(one) = reading.next().await else {
            break;
        };
        summary = summary.add(&one);
    }
    summary.complete = todo.len() == 0;
    summary
}

/// One `pr_open` finding's part of [`sync_prs`]: read its PR and record
/// what the forge shows, as counts for the pass to add up.
#[allow(
    clippy::too_many_lines,
    reason = "a flat decision table over PR state (merged, closed, review \
              comments, checks); the arms read as a table only while they \
              sit together"
)]
async fn sync_one_pr(pass: &PrSyncPass, cfg: &Config, f: &Finding) -> SyncResult {
    let store = pass.store();
    let mut summary = SyncResult::default();
    // Every early exit below returns the counts so far.
    let fid = f.id;
    let url = match f.pr_url.as_deref() {
        Some(u) if !u.is_empty() => u,
        _ => {
            // pr_open with no PR URL = a fix attempt failed before creating
            // the PR. Requeue so it gets retried instead of sitting stuck.
            tracing::warn!(
                finding_id = fid,
                "pr_open finding has no pr_url — requeueing"
            );
            if make_transition(store, fid, None, "fix", &Transition::PrMissing(pass.edge())).await {
                summary.requeued += 1;
                let _ = store.log_event(
                        "fix", &format!("#{fid} requeued: pr_open with no pr_url (prior fix failed before PR creation)"),
                        None, Some(fid),
                    ).await;
            }
            return summary;
        }
    };
    let Ok(Some(repo)) = store.get_repo_by_id(f.repo_id).await else {
        let _ = store
            .log_event(
                "error",
                &format!("sync #{fid}: repo {} missing", f.repo_id),
                None,
                Some(fid),
            )
            .await;
        summary.errors += 1;
        return summary;
    };
    let fg = forge::forge_for(repo.forge);
    let Some(read_pr) = PrRef::parse(&*fg, url) else {
        let _ = store
            .log_event(
                "error",
                &format!("sync #{fid}: unparseable pr_url {url:?}"),
                None,
                Some(fid),
            )
            .await;
        summary.errors += 1;
        return summary;
    };
    let pr_number = read_pr.number();
    // Begun before the read, not after: the observation's `synced_at`
    // is when the forge was asked, and the push count it carries is the
    // one before the forge answered, so a push landing while the read
    // is out leaves this observation counted as older than that push.
    let begun = log_write_failure(
        pass.begin_read(fid, &read_pr).await,
        format_args!("#{fid}: beginning a PR read"),
    );
    let read = match begun {
        Some(Some(read)) => read,
        Some(None) => {
            // `list_findings` lists each finding once, so this pass
            // cannot reach a finding twice; refused if it ever does.
            let _ = store
                .log_event(
                    "error",
                    &format!("sync #{fid}: PR already read in this pass"),
                    None,
                    Some(fid),
                )
                .await;
            summary.errors += 1;
            return summary;
        }
        None => {
            summary.errors += 1;
            return summary;
        }
    };
    // On a blocking thread: the view is several `gh`/`glab` round
    // trips, and the job lane and the UI share this runtime.
    let (forge_name, repo_url, bots) = (repo.forge, repo.url.clone(), cfg.review_bots.clone());
    let viewed = crate::child::spawn_blocking(move || {
        forge::forge_for(forge_name).view_pr_sync(&repo_url, pr_number, &bots)
    })
    .await
    .unwrap_or_else(|e| Err(anyhow::anyhow!("PR view task: {e}")));
    let pr = match viewed {
        Ok(pr) => pr,
        Err(e) => {
            let _ = store
                .log_event(
                    "error",
                    &format!("sync #{fid}: PR view failed: {e}"),
                    None,
                    Some(fid),
                )
                .await;
            summary.errors += 1;
            return summary;
        }
    };

    match pr.state {
        forge::PrState::Merged => {
            // The finding's move and the PR's record are one write: a
            // failed write leaves both for the next sync, and a
            // conflict leaves the finding to what moved it.
            if !sync_pr_end(pass, fid, "ship", &read_pr, PrEnding::Merged, &mut summary).await {
                return summary;
            }
            let _ = store
                .log_event("ship", &format!("#{fid} PR merged: {url}"), None, Some(fid))
                .await;
            summary.merged += 1;
            return summary;
        }
        forge::PrState::Closed => {
            // Not a rejection: a closure alone does not say whether the
            // finding was wrong, and suppression is permanent and silent.
            // Of the first 16 closed PRs only one was closed by a human.
            // The finding waits here until its harvest classifies why.
            // `closed` and `pr_state` CLOSED land together: sync_prs only
            // revisits pr_open findings, so a finding set closed while
            // pr_state still read OPEN would never be looked at again.
            let closed = PrEnding::Closed {
                reason: PR_CLOSED_AWAITING_HARVEST,
            };
            if !sync_pr_end(pass, fid, "verdict", &read_pr, closed, &mut summary).await {
                return summary;
            }
            let _ = store
                .log_event(
                    "verdict",
                    &format!("#{fid} PR closed without merge: {url}"),
                    None,
                    Some(fid),
                )
                .await;
            summary.closed += 1;
            return summary;
        }
        forge::PrState::Open => { /* fall through to attention logic below */ }
    }

    // -- Open PR: record what the forge shows; the attention it calls
    // for is settled from that and engage's last answer, in the same
    // write (`crate::attention`). Nothing here reads the row first, so
    // an engage answering meanwhile cannot be written over, and the
    // write lands only while the finding is still `pr_open`, so an
    // engage that withdrew the PR meanwhile is not undone either.
    let observed = ObservedOpenPr::from_view(read, &pr);
    // Bound first: the `format_args!` temporary is not `Send`, and the
    // arms below await.
    let recorded = log_write_failure(
        store.record_open_pr(fid, &observed).await,
        format_args!("#{fid}: recording synced PR state"),
    );
    let change = match recorded {
        Some(OpenPrRecorded::Recorded(change)) => change,
        Some(OpenPrRecorded::NotPrOpen { now }) => {
            // Something else decided the finding since it was listed,
            // and recorded the PR's end if it had one; that stands.
            let now = now.map_or_else(|| "gone".to_owned(), |s| format!("'{s}'"));
            let _ = store
                .log_event(
                    "engage",
                    &format!("#{fid} PR #{pr_number} seen open, not recorded: it is {now} now"),
                    None,
                    Some(fid),
                )
                .await;
            return summary;
        }
        Some(OpenPrRecorded::OtherPr) => {
            // The PR read ended and the finding shipped a new one while
            // the read was out; the new PR's next sync records that one.
            let _ = store
                    .log_event(
                        "engage",
                        &format!("#{fid} PR #{pr_number} seen open, not recorded: the finding has another PR now"),
                        None,
                        Some(fid),
                    )
                    .await;
            return summary;
        }
        None => {
            summary.errors += 1;
            return summary;
        }
    };

    if let Some(reasons) = change.raised() {
        summary.raised += 1;
        let _ = store
            .log_event(
                "engage",
                &format!("#{fid} PR #{pr_number} needs attention: {reasons}"),
                None,
                Some(fid),
            )
            .await;
    }
    summary.synced += 1;
    if change.now.is_some() {
        summary.attention += 1;
    }
    summary
}

/// The repo and PR an engage works on: its `pr_state` row, branch, and the
/// PR itself. Every way to lack one is logged and an error: sync records
/// them first. Reads only; the clone is changed later, by
/// [`fetch_pr_head`].
async fn engage_target(
    store: &JobStore,
    finding: &Finding,
) -> anyhow::Result<(Repo, crate::store::RecordedPrState, String, PrRef)> {
    let fid = finding.id;
    let Ok(Some(repo)) = store.get_repo_by_id(finding.repo_id).await else {
        let _ = store
            .log_event(
                "error",
                &format!("engage #{fid}: repo {} missing", finding.repo_id),
                None,
                Some(fid),
            )
            .await;
        anyhow::bail!("repo missing");
    };
    let Ok(Some(ps)) = store.get_pr_state(fid).await else {
        let _ = store
            .log_event(
                "error",
                &format!("engage #{fid}: no pr_state/head_ref -- sync first"),
                None,
                Some(fid),
            )
            .await;
        anyhow::bail!("no pr_state");
    };
    let head_ref = match &ps.head_ref {
        Some(hr) if !hr.is_empty() => hr.clone(),
        _ => {
            let _ = store
                .log_event(
                    "error",
                    &format!("engage #{fid}: no head_ref"),
                    None,
                    Some(fid),
                )
                .await;
            anyhow::bail!("no pr_state");
        }
    };
    let pr = engage_pr(store, finding, &repo).await?;
    check_row_is_of(store, fid, &ps, &pr).await?;
    if head_ref == repo.default_branch {
        let _ = store
            .log_event(
                "error",
                &format!("engage #{fid}: refusing -- head_ref equals default branch {head_ref:?}"),
                None,
                Some(fid),
            )
            .await;
        anyhow::bail!("head_ref equals default branch");
    }
    Ok((repo, ps, head_ref, pr))
}

/// Take the clone's permit, held from here until the tree is made, and
/// fetch the PR head into the clone for a cold attempt; the tree is added
/// from it once the job exists. Never on a resume: the chain continues in
/// its own tree, at the head it was created at. A clone that cannot be
/// made, or is another repository's, is the repo's ([`clone_gate`]):
/// `Ok(Err(summary))` ends the cycle.
///
/// Taken after every forge read of the engage, never before: the permit
/// keeps the repo's other changes (a sync, the sweep, a URL update) waiting
/// while it is held, and a PR view is several network round trips.
async fn fetch_pr_head<'l>(
    (lane, store, net): (&'l mut Lane, &JobStore, (&Config, &dyn Backend)),
    repo: &Repo,
    attempt: Attempt<'_, kind::Engage>,
    head_ref: &str,
) -> anyhow::Result<Result<ClonePermit<'l>, CycleSummary>> {
    let permit = lane.lock_clone(repo.id).await?;
    if let Attempt::Cold(finding) = attempt {
        let fid = finding.id;
        let kind = (FindingJobKind::Engage.into(), Some(fid));
        if let Some(stopped) = clone_gate(store, net, (&permit, repo), kind).await? {
            return Ok(Err(stopped));
        }
        let (rc, out) = fetch_held(&permit, &[head_ref], Fetcher::Job).await;
        if rc != 0 {
            let tail = crate::util::tail(&out, 300);
            let _ = store
                .log_event(
                    "error",
                    &format!("engage #{fid}: fetch {head_ref} failed: {tail}"),
                    None,
                    Some(fid),
                )
                .await;
            anyhow::bail!("fetch failed: {tail}");
        }
    }
    Ok(Ok(permit))
}

/// Refuse an engage whose `pr_state` row `ps` is of another PR than `pr`,
/// the finding's, or fill in the row's missing number from `pr`.
///
/// The row holds the head and problems sync last recorded for the
/// finding. Only an observation of the finding's own PR writes its
/// number, so a row naming another one is from before that rule; the next
/// sync of the finding's PR rewrites it, and until then its head is not
/// this PR's.
async fn check_row_is_of(
    store: &JobStore,
    fid: i64,
    ps: &crate::types::PrState,
    pr: &PrRef,
) -> anyhow::Result<()> {
    let num = pr.number();
    match ps.pr_number {
        Some(n) if n != num => {
            let _ = store
                .log_event(
                    "error",
                    &format!(
                        "engage #{fid}: pr_state is PR #{n}, the finding's PR is #{num} -- sync first"
                    ),
                    None,
                    Some(fid),
                )
                .await;
            anyhow::bail!("pr_state of another PR");
        }
        Some(_) => {}
        None => {
            tracing::warn!(
                finding_id = fid,
                pr_number = num,
                "self-healed missing pr_number from pr_url"
            );
            log_write_failure(
                store.fill_pr_number(fid, num).await,
                format_args!("#{fid}: self-healed pr_number -> {num}"),
            );
        }
    }
    Ok(())
}

/// The PR an engage answers: the finding's `pr_url`, its number parsed
/// from it. Its answer is recorded against it, and lands only while that
/// is still the finding's PR (`AnswerRecorded::OtherPr`).
async fn engage_pr(store: &Store, finding: &Finding, repo: &Repo) -> anyhow::Result<PrRef> {
    let fid = finding.id;
    let Some(url) = finding.pr_url.as_deref().filter(|u| !u.is_empty()) else {
        let _ = store
            .log_event(
                "error",
                &format!("engage #{fid}: no pr_url"),
                None,
                Some(fid),
            )
            .await;
        anyhow::bail!("no pr_url");
    };
    let Some(pr) = PrRef::parse(&*forge::forge_for(repo.forge), url) else {
        let _ = store
            .log_event(
                "error",
                &format!("engage #{fid}: unparseable pr_url {url:?}"),
                None,
                Some(fid),
            )
            .await;
        anyhow::bail!("unparseable pr_url");
    };
    Ok(pr)
}

/// An engage job with its PR read and a tree at the PR head.
struct EngageStart {
    repo: Repo,
    ps: crate::store::RecordedPrState,
    head_ref: String,
    /// The PR answered: the finding's when this attempt started.
    pr_ref: PrRef,
    /// The PR as the forge shows it, for the playbook: `None` on a resume,
    /// which sends no playbook and so does not ask the forge.
    pr: Option<PrView>,
    job: i64,
    ws: OpenWorkspace,
    pinned: String,
    cap: Option<i64>,
    /// The newest feedback the chain's worker was shown: read from the PR
    /// by a cold attempt, inherited by a resume (which is only told to
    /// carry on). None for a chain started before this was recorded.
    seen_activity: Option<SeenActivity>,
    /// Whether `ps` records the problems, on the head, the chain started
    /// from: always for a cold attempt; for a resume, only while no sync
    /// has recorded others since, which its worker was never shown.
    shown_ps: bool,
}

/// The PR as the forge shows it, for a fresh engage's playbook. A failed
/// view is a failed engage ([`engage_prefetch_failed`]), or the
/// network's, which ends the cycle denied (`Ok(Err(summary))`).
///
/// A PR the forge shows merged or closed ends the cycle too, before any
/// job row: the engage was picked from a `pr_open` row the PR sync has not
/// yet brought up to date, which the sync records, not the engage
/// ([`CycleSummary::awaits_pr_sync`]). Nothing is counted against the
/// finding; a one-shot override is spent, as [`engage_unpublished`]
/// spends it.
///
/// A resume reads the PR for that check only. Its transcript holds the
/// playbook, so it is handed no view (`Ok(Ok(None))`), and a view that
/// fails does not stop it: a paused engage continues without the forge,
/// where a view failing while the network is not back would count
/// against it for nothing.
async fn engage_view(
    store: &JobStore,
    (cfg, backend): (&Config, &dyn Backend),
    attempt: Attempt<'_, kind::Engage>,
    repo: &Repo,
    pr_number: i64,
) -> anyhow::Result<Result<Option<PrView>, CycleSummary>> {
    let finding = attempt.subject();
    let cold = matches!(attempt, Attempt::Cold(_));
    let fg = forge::forge_for(repo.forge);
    match fg.view_pr_engage(&repo.url, pr_number, &cfg.review_bots) {
        Ok(p) if p.state == forge::PrState::Open => Ok(Ok(cold.then_some(p))),
        Ok(p) => {
            let fid = finding.id;
            let ended = p.state.as_str();
            let _ = store
                .log_event(
                    "engage",
                    &format!(
                        "engage #{fid}: PR #{pr_number} is {ended} on the forge -- \
                         not started; the PR sync records it"
                    ),
                    None,
                    Some(fid),
                )
                .await;
            clear_once_override(store, finding.id, finding.budget_override).await;
            Ok(Err(CycleSummary {
                kind: Some(FindingJobKind::Engage.into()),
                repo: Some(repo.name.clone()),
                finding_id: Some(fid),
                pr_number: Some(pr_number),
                skipped: Some(format!("PR #{pr_number} is {ended} on the forge")),
                awaits_pr_sync: true,
                ..Default::default()
            }))
        }
        Err(_) if !cold => Ok(Ok(None)),
        Err(e) => {
            let fid = finding.id;
            let _ = store
                .log_event(
                    "error",
                    &format!("engage #{fid}: PR/MR view failed: {e}"),
                    None,
                    Some(fid),
                )
                .await;
            let failure = format!("PR/MR view failed: {e}");
            if let Some(denied) =
                engage_prefetch_failed(store, (cfg, backend), finding, &failure).await
            {
                return Ok(Err(denied));
            }
            Err(counted(anyhow::anyhow!("PR/MR view failed")))
        }
    }
}

/// The streak key of an engage whose PR the forge showed ended while the
/// PR sync, given a pass to catch up, still had not recorded it
/// ([`count_unrecorded_pr_end`]).
pub const PR_END_UNRECORDED: &str = "PR ended on the forge, unrecorded by the PR sync";

/// After the PR sync pass a cycle's [`CycleSummary::awaits_pr_sync`] waited
/// for: count it against the engage if that pass did not record the end
/// of the PR the engage found ended on the forge.
///
/// The end is the sync's to record, and it logs why it could not (a PR
/// view or a write that failed). Left alone, the finding stays `pr_open`
/// and flagged, so the engage tier -- the top one -- picks the same engage
/// at once, which views the PR again and waits for another pass, without
/// end, and no tier below it ever runs. Counted as the engage's failure,
/// the [`MAX_CONSECUTIVE_SAME_FAILURE`]th holds the engage for the
/// operator (WORK-MODEL.md §7), and the selection moves on. A pass that
/// did record it, or a PR that is no longer the finding's, counts nothing.
pub async fn count_unrecorded_pr_end(scope: &CycleScope<'_>, summary: &CycleSummary) {
    let (true, Some(fid), Some(pr_number)) = (
        summary.awaits_pr_sync,
        summary.finding_id,
        summary.pr_number,
    ) else {
        return;
    };
    let store = scope.store();
    let Ok(Some(finding)) = store.get_finding(fid).await else {
        return;
    };
    let open_on_it = finding.status == FindingStatus::PrOpen
        && store
            .get_pr_state(fid)
            .await
            .ok()
            .flatten()
            .and_then(|ps| ps.pr_number)
            == Some(pr_number);
    if !open_on_it {
        return;
    }
    let detail = format!(
        "{PR_END_UNRECORDED}: PR #{pr_number} has ended, and a PR sync pass since \
         still shows it open"
    );
    record_engage_failure(
        store,
        fid,
        None,
        PR_END_UNRECORDED,
        &detail,
        HoldReason::Stuck,
    )
    .await;
}

/// A step before the worker, `step`'s outcome, with a failure handed to
/// [`engage_prefetch_failed`]: the network's ends the cycle denied
/// (`Ok(Err(summary))`), anything else stays the error it was.
async fn engage_prefetch<T>(
    store: &JobStore,
    net: (&Config, &dyn Backend),
    finding: &Finding,
    step: anyhow::Result<T>,
) -> anyhow::Result<Result<T, CycleSummary>> {
    match step {
        Ok(value) => Ok(Ok(value)),
        Err(e) => match engage_prefetch_failed(store, net, finding, &e.to_string()).await {
            Some(denied) => Ok(Err(denied)),
            None => Err(counted(e)),
        },
    }
}

/// Everything before the worker runs: target, budget gate, PR view, fetch,
/// job row, tree. `Ok(Err(summary))` is a cycle that ends here.
async fn start_engage(
    scope: &CycleScope<'_>,
    lane: &mut Lane,
    cfg: &Config,
    attempt: Attempt<'_, kind::Engage>,
    backend: &dyn Backend,
) -> anyhow::Result<Result<(EngageStart, RunningJob), CycleSummary>> {
    let (finding, resume) = (attempt.subject(), attempt.plan());
    let (store, fid) = (scope.store(), finding.id);
    let target = engage_target(store, finding).await;
    let (repo, ps, head_ref, pr_ref) =
        match engage_prefetch(store, (cfg, backend), finding, target).await? {
            Ok(target) => target,
            Err(denied) => return Ok(Err(denied)),
        };

    let (cap, anticipated) = match budget_gate(
        backend,
        store,
        cfg,
        repo.id,
        FindingJobKind::Engage.into(),
        finding.budget_override.is_some(),
        &format!("engage #{fid}"),
        Some(fid),
        resume,
    )
    .await?
    {
        BudgetDecision::Approved { cap, anticipated } => (cap, anticipated),
        BudgetDecision::Denied(d) => return Ok(Err(*d)),
    };

    let pr_number = pr_ref.number();
    let pr = match engage_view(store, (cfg, backend), attempt, &repo, pr_number).await? {
        Ok(pr) => pr,
        Err(denied) => return Ok(Err(denied)),
    };
    let fetched = fetch_pr_head((lane, store, (cfg, backend)), &repo, attempt, &head_ref).await;
    let permit = match engage_prefetch(store, (cfg, backend), finding, fetched).await? {
        Ok(Ok(permit)) => permit,
        Ok(Err(stopped)) | Err(stopped) => return Ok(Err(stopped)),
    };

    let created = match scope
        .create_job(
            resume.map_or(
                JobStart::fresh_finding(FindingJobKind::Engage, fid),
                ResumePlan::start,
            ),
            cap,
            Some(anticipated),
        )
        .await
    {
        Ok(j) => j,
        Err(e) => {
            return job_refused(FindingJobKind::Engage.into(), &repo.name, e).map(Err);
        }
    };
    let job = created.job.id();
    let (ws, pinned, running) = match open_workspace(
        store,
        (cfg, backend),
        (permit, &repo),
        created,
        resume,
        TreeSpec::PrHead {
            head_ref: head_ref.clone(),
        },
        FindingJobKind::Engage.into(),
        &format!("engage #{fid}"),
        Some(fid),
    )
    .await?
    {
        Ok(opened) => opened,
        Err(failed) => {
            return Ok(Err(count_unmade_engage_tree(store, fid, job, failed).await));
        }
    };
    let seen_activity = engage_seen_activity(store, job, pr.as_ref()).await;
    let shown_ps = engage_shown_ps(store, job, &ps, resume.is_none()).await;
    Ok(Ok((
        EngageStart {
            repo,
            ps,
            head_ref,
            pr_ref,
            pr,
            job,
            ws,
            pinned,
            cap,
            seen_activity,
            shown_ps,
        },
        running,
    )))
}

/// The newest feedback job `job`'s worker is shown. Only a fresh attempt
/// reads the PR (`pr`), and its playbook shows the worker exactly that
/// view; a resume inherits what its chain was shown.
async fn engage_seen_activity(
    store: &JobStore,
    job: i64,
    pr: Option<&PrView>,
) -> Option<SeenActivity> {
    let Some(pr) = pr else {
        return store.seen_activity(job).await.ok().flatten();
    };
    let seen = SeenActivity::of(pr);
    // Unrecorded, a resume of this chain falls back to the mark the
    // chain started with: a re-raised comment, never a hidden one.
    let _ = store.set_seen_activity(job, seen).await;
    Some(seen)
}

/// Whether job `job`'s worker was shown the problems `ps` records. A cold
/// attempt starts from `ps`, and records it; a resume, which is only told
/// to carry on in the tree made at its chain's first head, was shown only
/// what its chain started from.
async fn engage_shown_ps(
    store: &JobStore,
    job: i64,
    ps: &crate::store::RecordedPrState,
    cold: bool,
) -> bool {
    if !cold {
        return store.started_on(job, ps).await.unwrap_or(false);
    }
    // Unrecorded, a resume of this chain declines nothing: a re-raised
    // problem, never a hidden one.
    let _ = store.set_started_on(job, ps).await;
    true
}

/// Post the withdrawal `reason` on `start`'s PR, once per chain
/// ([`post_once`]), and then close the PR. The reason is posted first, and
/// the PR closed only once it landed: a lost reason must not become a
/// silent close. A retry of a withdrawal whose close the forge refused
/// then only closes, instead of posting the same reason again.
fn withdraw_on_forge(
    fg: &dyn forge::Forge,
    start: &EngageStart,
    reason: &str,
) -> anyhow::Result<()> {
    if !reason.is_empty() {
        post_once(fg, start, reason, "withdraw")?;
    }
    fg.close_pr(&start.repo.url, start.pr_ref.number(), "")
}

/// The worker left a [`WITHDRAW_FILE`]: withdraw the PR on its reason
/// ([`withdraw_pr`]), read beneath the workspace root without following a
/// symlink ([`withdraw_reason`]). One the daemon cannot read, or that
/// gives no reason, is the worker's failure ([`UNREADABLE_WITHDRAW`],
/// counted as any failed engage, the attempt not kept): nothing goes to
/// the forge and the PR stays open, as a lost reason must not become a
/// silent close. `ran`: the worker's end and its output's tail. Returns
/// [`withdraw_pr`]'s answer, `false` when nothing was withdrawn.
async fn withdraw_as_asked(
    store: &JobStore,
    net: (&Config, &dyn Backend),
    start: &EngageStart,
    (finding, recorded): (&Finding, Option<RecordedJob>),
    (state, tail): (JobState, &str),
    summary: &mut CycleSummary,
) -> bool {
    match withdraw_reason(&start.ws.tree.join(WITHDRAW_FILE)) {
        Ok(reason) => withdraw_pr(store, net, start, (finding, recorded), &reason, summary).await,
        Err(fail) => {
            let published = Published {
                pushed: false,
                pushed_before: false,
                replied: Err(fail),
                finished: state == JobState::Done,
            };
            record_engage(
                store,
                (net, finding),
                start,
                recorded,
                published,
                tail,
                summary,
            )
            .await;
            false
        }
    }
}

/// The worker asked to withdraw the PR (`WITHDRAW.md`): close it on the
/// forge and record the finding `closed`. Returns whether the closure is
/// complete enough to hand to the closed PR's harvest right away.
///
/// A `once` budget override is spent once the withdrawal concluded, before
/// the handoff reloads the finding (left set, the closed PR's harvest would
/// run prioritized and jump the queue on it), and kept when the forge
/// refused or could not be reached: the attempt is kept to publish.
async fn withdraw_pr(
    store: &JobStore,
    net: (&Config, &dyn Backend),
    start: &EngageStart,
    (finding, recorded): (&Finding, Option<RecordedJob>),
    reason: &str,
    summary: &mut CycleSummary,
) -> bool {
    let fid = finding.id;
    let _phase = crate::activity::job_phase(JobPhase::Publishing);
    let (repo, job, pr_number) = (&start.repo, start.job, start.pr_ref.number());
    let fg = forge::forge_for(repo.forge);
    let mut forge_closed = false;
    if fg.owner_repo(&repo.url).is_some() {
        if let Err(err) = withdraw_on_forge(fg.as_ref(), start, reason) {
            // close_pr posts the withdrawal reason and only then closes,
            // so a failure here means the PR is still OPEN on the forge.
            // Recording the verdict anyway would mark it closed locally
            // and set the finding Closed -- and sync_prs only revisits
            // pr_open findings, so nothing would ever reconcile it. Left
            // untouched, the finding stays in the engage tier: a failed
            // attempt the caller counts in the engage streak, which a
            // forge that keeps refusing runs into (WORK-MODEL.md §9.4).
            tracing::warn!(finding = fid, pr = pr_number, error = %err, "close_pr failed");
            if let Some(denied) = unpublished_offline(store, net, (fid, start), recorded).await {
                *summary = denied;
                return false;
            }
            // The forge answered and refused: the withdrawal is decided and
            // only its publishing failed, so the attempt is kept and its
            // retry, `PUBLISH_RETRY_MS` later, withdraws again (resumed,
            // its WITHDRAW.md is still in the tree), counted as a refused
            // publish like a push or a reply.
            let fail = format!("PR close failed: {err}");
            if let Some(recorded) = recorded {
                log_write_failure(
                    store.fail_job(&recorded, &fail).await,
                    format_args!("job {job}: failing ({fail})"),
                );
            }
            // Kept only while the PR's branch is where this chain left it;
            // a branch someone pushed to meanwhile is decided again cold,
            // on the PR as it now is, and nothing is left to resume into
            // the old withdrawal (a paused attempt's checkpoint included).
            let unmoved = branch_unmoved(start).await;
            if unmoved {
                log_write_failure(
                    store.keep_attempt_as_checkpoint(job, None).await,
                    format_args!("job {job}: keeping the unpublished withdrawal as the checkpoint"),
                );
            } else {
                let msg = format!(
                    "resume engage: checkpoint job {job} dropped, its PR moved before its \
                     withdrawal could be made"
                );
                log_write_failure(
                    store
                        .drop_checkpoint(fid, FindingJobKind::Engage, job, &msg)
                        .await,
                    format_args!("#{fid}: dropping the withdrawn engage's checkpoint"),
                );
                clear_once_override(store, finding.id, finding.budget_override).await;
            }
            let held = record_engage_failure(
                store,
                fid,
                Some(job),
                failure_key(&fail),
                &fail,
                HoldReason::Stuck,
            )
            .await;
            if held && unmoved {
                // A hold concludes the attempt: a one-shot override is
                // spent, as by any other hold.
                clear_once_override(store, finding.id, finding.budget_override).await;
            }
            summary.outcome = Some(if held { "held" } else { "withdraw-failed" }.into());
            summary.failure = Some(fail);
            return false;
        }
        forge_closed = true;
    }
    clear_once_override(store, finding.id, finding.budget_override).await;
    // Closed, not Rejected: 14 of the first 15 engage withdrawals were
    // "superseded/obsolete", i.e. the finding was right and its work
    // landed elsewhere. Suppressing those told every later scan to stop
    // reporting valid bugs. The harvest classifies the closure and also
    // owns the follow-ups, which is why this no longer ingests a
    // FOLLOW-UPS.json.
    let reason_short: String = reason.chars().take(500).collect();
    let closed_on_forge =
        set_withdrawn_closed(store, fid, job, &start.pr_ref, &reason_short).await && forge_closed;
    let first_line: String = reason
        .lines()
        .next()
        .map_or_default(|l| l.chars().take(120).collect());
    let _ = store
        .log_event(
            "verdict",
            &format!("#{fid} withdrawn by engage worker: {first_line}"),
            Some(job),
            Some(fid),
        )
        .await;
    summary.outcome = Some("withdrawn".into());
    closed_on_forge
}

/// Record a withdrawn PR's finding `closed` and its `pr_state` CLOSED, in
/// one write, only while `pr` is still the finding's; `true` when it was.
///
/// The PR sync, on the admin lane, may see the PR closed and record it
/// between the engage's close on the forge and this write. That is this
/// withdrawal's closure, so the engage takes it over
/// ([`JobStore::adopt_closure`]): its reason replaces the sync's, and it
/// continues into its harvest as if its own write had landed.
async fn set_withdrawn_closed(
    store: &JobStore,
    fid: i64,
    job: i64,
    pr: &PrRef,
    reason: &str,
) -> bool {
    let pr_number = pr.number();
    let now = match store.end_withdrawn_pr(fid, pr, reason).await {
        Ok(PrEnded::Applied) => return true,
        Ok(PrEnded::Conflict {
            now: Some(FindingStatus::Closed),
        }) if store
            .adopt_closure(fid, pr, reason)
            .await
            .inspect_err(|err| {
                tracing::warn!(finding = fid, pr = pr_number, error = %err, "adopting the sync's closure failed");
            })
            .unwrap_or(false) =>
        {
            return true;
        }
        // Something else moved the finding off pr_open since the engage
        // read it -- an operator's verdict, a closure already classified --
        // or it went on to another PR, and that decision owns the finding
        // now: no handoff, the harvest it would start is that decision's to
        // start.
        Ok(PrEnded::Conflict { now }) => {
            now.map_or_else(|| "gone".to_owned(), |s| format!("'{s}'"))
        }
        Ok(PrEnded::OtherPr) => "on another PR".to_owned(),
        Err(err) => {
            // Neither landed: the finding is still pr_open and pr_state
            // still OPEN, so no handoff. The harvest picks its playbook from
            // pr_state and takes pr_open for a human's verdict, so it would
            // review the closed PR as a merged one and mark it harvested.
            // The PR is closed on the forge and sync_prs revisits pr_open
            // findings: the next sync takes its Closed branch, records both,
            // and the cold harvest follows with the right playbook.
            tracing::warn!(finding = fid, pr = pr_number, error = %err, "closed verdict failed");
            let _ = store
                .log_event(
                    "error",
                    &format!(
                        "#{fid} PR #{pr_number} withdrawn but not recorded closed: {err} \
                         (the next PR sync records it)"
                    ),
                    Some(job),
                    Some(fid),
                )
                .await;
            return false;
        }
    };
    let _ = store
        .log_event(
            "verdict",
            &format!(
                "#{fid} PR #{pr_number} withdrawn, but the finding is {now} now: left as it is"
            ),
            Some(job),
            Some(fid),
        )
        .await;
    false
}

/// What an engage put on the forge: whether its commits were pushed, and
/// whether its `PR-REPLY.md` was posted, or why the publication is
/// incomplete.
///
/// `pushed` stands on its own: a push that landed moved the PR's head
/// whatever happens after it, so a reply that then fails must not hide it
/// (`record_engage` counts it either way).
struct Published {
    pushed: bool,
    /// The tree's commits were already the PR's head: an earlier attempt of
    /// this chain pushed them, and recorded that push then. This attempt
    /// pushed nothing, so it records no push of its own.
    pushed_before: bool,
    replied: Result<bool, String>,
    /// The tree is a finished attempt's ([`push_and_reply`]): only such a
    /// tree is published, and kept to publish when that fails.
    finished: bool,
}

/// Push the worker's commits to the PR branch and post its `PR-REPLY.md`.
/// Only a finished tree is published: the worker's run ended `Done`, or
/// it continued an attempt kept only to publish ([`kept_to_publish`]) and
/// did no work (`tokens_worked`: no answer), which leaves the tree as that attempt finished it
/// (a retry whose run failed before its first token, a rate limit).
async fn push_and_reply(
    lane: &mut Lane,
    start: &EngageStart,
    state: JobState,
    publish_only: bool,
) -> Published {
    let _phase = crate::activity::job_phase(JobPhase::Publishing);
    let finished = state == JobState::Done || (publish_only && state != JobState::Suspended);
    let (mut pushed, mut pushed_before) = (false, false);
    let replied = if finished {
        push_then_reply(lane, start, (&mut pushed, &mut pushed_before)).await
    } else {
        Err(format!("worker {state}"))
    };
    Published {
        pushed,
        pushed_before,
        replied,
        finished,
    }
}

/// [`push_and_reply`]'s steps: `pushed` is set the moment the push lands,
/// so it holds even when a later step fails; `pushed_before` when the
/// commits were already the PR's head, pushed by an earlier attempt.
async fn push_then_reply(
    lane: &mut Lane,
    start: &EngageStart,
    (pushed, pushed_before): (&mut bool, &mut bool),
) -> Result<bool, String> {
    let (repo, worktree, head_ref) = (&start.repo, &start.ws.tree, &start.head_ref);
    let fg = forge::forge_for(repo.forge);
    // The reply first, before anything is pushed: one the worker left
    // that cannot be read (a symlink, a directory, too big: never read
    // through a symlink, `crate::worker_files`, or one to a file of the
    // operator's would be posted) is the worker's failure, not the
    // forge's ([`UNREADABLE_REPLY`]), and nothing goes out.
    let reply = worktree.join("PR-REPLY.md");
    let body = if std::fs::symlink_metadata(&reply).is_ok() {
        let read = crate::worker_files::read(&start.ws.root, &reply)
            .map_err(|e| format!("{UNREADABLE_REPLY}: {e}"))?;
        Some(String::from_utf8_lossy(&read).into_owned())
    } else {
        None
    };
    // What goes out is the PR branch as the worker left it
    // ([`branch_change`]), not where its `HEAD` is: a checkout elsewhere is
    // an inspection. Not compared with `origin/<head_ref>`: that ref moves
    // under a running worker (fetch-ahead, a dependency scan's fetch).
    let local = branch_change(lane, start).await?;
    let changed = local.is_some();
    // Already pushed: the commit to push is the PR's head, or, when the
    // forge would not say, is the commit this chain itself last pushed
    // ([`own_push`]), when an earlier attempt pushed it and was kept
    // because its reply was refused. Then its commits are on the PR, and
    // this attempt only has to reply: pushing them again would be a no-op
    // push recorded as a new one.
    let remote = if changed {
        remote_head(start).await
    } else {
        None
    };
    let already = changed
        && match &remote {
            Some(r) => Some(r) == local.as_ref(),
            None => own_push(&start.ws.root) == local,
        };
    if already {
        *pushed_before = true;
    } else if changed {
        let push_url = repo.url.clone();
        // From the clone, where [`branch_change`] fetched the commit.
        let clone = start.ws.clone.clone();
        lfs_free(&clone, local.as_deref().unwrap_or_default())
            .await
            .map_err(|failed| failed.failure)?;
        let refspec = format!(
            "{}:refs/heads/{head_ref}",
            local.as_deref().unwrap_or_default()
        );
        // Leased to the PR head the chain's tree was created at, with the
        // expected commit spelled out: the worker may rewrite that history,
        // but a commit pushed to the branch since -- while this attempt ran,
        // or while a resume of it waited, suspended, for the budget -- is
        // not in the tree, and forcing over it would delete it from the PR,
        // as forcing over a branch someone rewound would restore what they
        // dropped. A refused push fails the attempt with the attention left
        // unaddressed, so a cold engage takes it up on the branch as it now
        // is. Leased instead to the chain's own last push when that is the
        // PR's head ([`own_push`]): a retry that adds to, amends or rebases
        // it replaces only what this chain put there, and a lease to the
        // first commit would be refused by that push. The explicit
        // `<ref>:<sha>` form reads no remote-tracking ref, so it works
        // against the raw URL; `--force` must not be added, as it overrides
        // the lease.
        let expected = own_push(&start.ws.root).unwrap_or_else(|| start.pinned.clone());
        let lease = format!("{head_ref}:{expected}");
        let (prc, pout) = crate::child::spawn_blocking(move || {
            Unheld::Push {
                force: Force::Lease(&lease),
                url: &push_url,
                refspec: &refspec,
            }
            .run(&clone, 600)
        })
        .await
        .unwrap_or((127, "spawn error".to_owned()));
        if prc != 0 {
            let tail = crate::util::tail(&pout, 300);
            return Err(format!("push failed: {tail}"));
        }
        *pushed = true;
        if let Some(sha) = &local {
            record_own_push(&start.ws.root, sha);
        }
    }
    let mut replied = false;
    if let Some(body) = body {
        post_once(fg.as_ref(), start, &body, "reply").map_err(|e| {
            format!(
                "PR comment failed: {}",
                crate::util::tail(&e.to_string(), 300)
            )
        })?;
        replied = true;
    }
    Ok(replied)
}

/// Post `body` on `start`'s PR as hunter's own comment, once per chain for
/// the post named `what` (the reply, the withdrawal reason). A post the
/// forge reported failed may still have landed (a 502 from its frontend,
/// `gh` killed at its timeout), so the chain marks its try in its
/// workspace (`<what>-tried`) before posting, and a later try first reads
/// the PR: a comment of hunter's with exactly this text, made since that
/// mark, counts as the post. Once a post is known to have landed
/// (`<what>-posted`), it is not made again. A PR that cannot be read is an
/// error, which fails the attempt rather than risk a second copy.
fn post_once(
    fg: &dyn forge::Forge,
    start: &EngageStart,
    body: &str,
    what: &str,
) -> anyhow::Result<()> {
    let (url, pr) = (&start.repo.url, start.pr_ref.number());
    let root = &start.ws.root;
    let (tried, posted) = (
        root.join(format!("{what}-tried")),
        root.join(format!("{what}-posted")),
    );
    let mark = |path: &Path| {
        if let Err(e) = crate::worker_files::write(root, path, b"") {
            tracing::warn!("recording the engage's {what} post: {e}");
        }
    };
    if crate::worker_files::is_file(root, &posted) {
        return Ok(());
    }
    if let Some(since) = modified_ms(root, &tried) {
        let view = fg.view_pr_comments(url, pr, &forge::ReviewBots::default())?;
        if has_own_comment(&view, body, since) {
            mark(&posted);
            return Ok(());
        }
    }
    // The first try's time stays: a post that landed on it is older than
    // any later try.
    if !crate::worker_files::is_file(root, &tried) {
        mark(&tried);
    }
    fg.comment_pr(url, pr, body)?;
    mark(&posted);
    Ok(())
}

/// How far a forge's comment timestamp may trail the local clock's mark of
/// the try that posted it ([`post_once`]).
const POST_CLOCK_SKEW_MS: i64 = 2 * 60_000;

/// Whether `view` holds a comment hunter posted with exactly the text
/// `body` (its [`forge::OWN_MARK`] aside), made at or after `since`, epoch
/// ms, less [`POST_CLOCK_SKEW_MS`]. An earlier engage's reply, or a longer
/// comment that merely contains the text, does not count.
fn has_own_comment(view: &PrView, body: &str, since: i64) -> bool {
    let body = body.trim();
    !body.is_empty()
        && view.comments.iter().any(|c| {
            c.voice == forge::Voice::Own
                && iso_ms(&c.created_at) >= since - POST_CLOCK_SKEW_MS
                && c.body.trim().strip_suffix(forge::OWN_MARK).map(str::trim) == Some(body)
        })
}

/// When the file at `path` beneath the workspace root `root` was last
/// written, epoch ms; `None` when it is not there, or not a regular file
/// reached without a symlink (`crate::worker_files`).
fn modified_ms(root: &Path, path: &Path) -> Option<i64> {
    let at = crate::worker_files::metadata(root, path)?.modified().ok()?;
    let ms = at.duration_since(std::time::UNIX_EPOCH).ok()?.as_millis();
    i64::try_from(ms).ok()
}

/// Record a finished engage: what it published, or why it is incomplete.
/// Either way a one-shot budget override is spent.
async fn record_engage(
    store: &JobStore,
    (net, finding): ((&Config, &dyn Backend), &Finding),
    start: &EngageStart,
    recorded: Option<RecordedJob>,
    published: Published,
    stdout_tail: &str,
    summary: &mut CycleSummary,
) {
    let (fid, job, pr_number) = (finding.id, start.job, start.pr_ref.number());
    // An outcome that could not be recorded reads as `failed`.
    let state = recorded.map_or(JobState::Failed, |r| r.state());
    let tail = crate::util::tail(stdout_tail, 300);
    let Published {
        pushed,
        pushed_before,
        replied,
        finished,
    } = published;
    if pushed && replied.is_err() {
        // The push landed and the rest did not: nothing is answered, but
        // the PR's head moved, and an observation of the head it replaced
        // must not count against the new one.
        record_engage_answer(store, fid, start, EngageAnswer::push_only(&start.pr_ref)).await;
    }
    match replied {
        // A pause, not a failure: the tree and transcript are kept, and
        // the engage tier continues it while the PR is open (§6.1).
        Err(fail) if state == JobState::Suspended => {
            let _ = store
                .log_event(
                    "engage",
                    &format!(
                        "#{fid} suspended ({fail}); worktree kept at {} for the resume. \
                         tail: {tail}",
                        start.ws.tree.display()
                    ),
                    Some(job),
                    Some(fid),
                )
                .await;
            summary.outcome = Some("suspended".into());
            summary.worktree = Some(start.ws.tree.to_string_lossy().into_owned());
        }
        // A failed engage: counted, so a PR whose engage keeps failing the
        // same way is held at the limit where it used to be picked again
        // every cycle, the highest finding tier with no counter at all.
        // A finished worker whose push or reply could not reach the forge
        // while it was unreachable: the network's failure (#95).
        Err(_)
            if finished
                && let Some(denied) =
                    unpublished_offline(store, net, (fid, start), recorded).await =>
        {
            // Nothing concluded: a one-shot override is kept for the
            // attempt that publishes.
            *summary = denied;
            return;
        }
        Err(fail) => {
            let unpublished = Published {
                pushed,
                pushed_before,
                replied: Err(fail),
                finished,
            };
            let kept =
                record_failed_engage(store, (fid, start), recorded, unpublished, tail, summary)
                    .await;
            if kept {
                // Kept to publish, so nothing concluded: a one-shot
                // override is kept for the attempt that publishes, as
                // offline.
                return;
            }
        }
        Ok(replied) => {
            let answer = if pushed {
                EngageAnswer::pushed(&start.pr_ref, start.seen_activity)
            } else if pushed_before {
                // Its push was counted when it landed; the answer to the
                // feedback is this one's, declining nothing on a head the
                // worker pushed itself.
                EngageAnswer::without_push_unshown(&start.pr_ref, start.seen_activity)
            } else if start.shown_ps {
                EngageAnswer::without_push(&start.pr_ref, start.seen_activity, &start.ps)
            } else {
                EngageAnswer::without_push_unshown(&start.pr_ref, start.seen_activity)
            };
            record_engage_answer(store, fid, start, answer).await;
            let did: Vec<&str> = [("pushed", pushed), ("replied", replied)]
                .iter()
                .filter(|(_, on)| *on)
                .map(|(b, _)| *b)
                .collect();
            let did_str = if did.is_empty() {
                "no-op".to_owned()
            } else {
                did.join(", ")
            };
            log_write_failure(
                store.clear_work_streak(fid, FindingJobKind::Engage).await,
                format_args!("#{fid}: clearing the engage streak"),
            );
            let _ = store
                .log_event(
                    "engage",
                    &format!("#{fid} PR #{pr_number} engaged ({did_str})"),
                    Some(job),
                    Some(fid),
                )
                .await;
            summary.outcome = Some("engaged".into());
        }
    }
    clear_once_override(store, fid, finding.budget_override).await;
}

/// Record an engage whose publishing failed, or whose worker did not
/// finish (`published.replied` is the failure): a finished attempt is
/// failed with it as its notes, kept as the checkpoint when nothing
/// reached the PR and its branch is unmoved, and the failure is counted.
/// True when the attempt was kept and not held: a hold from the streak
/// concludes it, as any hold does.
async fn record_failed_engage(
    store: &JobStore,
    (fid, start): (i64, &EngageStart),
    recorded: Option<RecordedJob>,
    published: Published,
    tail: &str,
    summary: &mut CycleSummary,
) -> bool {
    let job = start.job;
    let Published {
        pushed: _,
        pushed_before: _,
        replied,
        finished,
    } = published;
    let fail = replied.err().unwrap_or_default();
    // Only a finished attempt is revised: one that did not finish has
    // nothing published to fail.
    if let Some(recorded) = recorded.filter(|_| finished) {
        log_write_failure(
            store.fail_job(&recorded, fail.as_str()).await,
            format_args!("job {job}: failing ({fail})"),
        );
    }
    // Nothing reached the PR and its branch is where the attempt started:
    // the work is done and only its publishing failed, so the retry
    // continues this attempt instead of redoing it. Not an unfinished
    // rewind ([`UNFINISHED_REWIND`]): its work is not done. Nor commits
    // that use Git LFS ([`lfs_free`]), the worker's to redo; one git could
    // not check for it is kept, as one that could not be fetched is.
    let kept = finished
        && !fail.starts_with(UNFINISHED_REWIND)
        && !fail.starts_with(UNREADABLE_REPLY)
        && !fail.starts_with(UNREADABLE_WITHDRAW)
        && !fail.starts_with(COMMITS_USE_LFS)
        && branch_unmoved(start).await;
    if kept {
        log_write_failure(
            store.keep_attempt_as_checkpoint(job, None).await,
            format_args!("job {job}: keeping the unpublished attempt as the checkpoint"),
        );
    }
    let detail = format!("{fail}\n\n{tail}");
    let held = record_engage_failure(
        store,
        fid,
        Some(job),
        failure_key(&fail),
        &detail,
        HoldReason::Stuck,
    )
    .await;
    summary.outcome = Some(if held { "held" } else { "retry" }.into());
    summary.failure = Some(fail);
    kept && !held
}

/// Record what a published engage answered (`crate::attention`): the
/// feedback its worker saw, not "now", so feedback that arrived while it
/// ran stays new (its own reply is no activity, `OWN_MARK`); and, for a
/// reply without a push, the problems it was started on as declined,
/// which settle voids if they have moved since. Not recorded when the PR
/// ended while the worker ran, which is logged.
async fn record_engage_answer(
    store: &JobStore,
    fid: i64,
    start: &EngageStart,
    answer: EngageAnswer<'_>,
) {
    // Bound first: the `format_args!` temporary is not `Send`, and the
    // arms below await.
    let recorded = log_write_failure(
        store.mark_pr_engaged(fid, &answer).await,
        format_args!("#{fid}: marking PR engaged"),
    );
    let why = match recorded {
        Some(AnswerRecorded::NotPrOpen { now }) => format!(
            "it is {} now",
            now.map_or_else(|| "gone".to_owned(), |s| format!("'{s}'"))
        ),
        Some(AnswerRecorded::OtherPr) => "the finding has another PR now".to_owned(),
        Some(AnswerRecorded::Recorded(_)) | None => return,
    };
    // Whatever ended the PR recorded that; the answer was to a PR that
    // needs none.
    let _ = store
        .log_event(
            "engage",
            &format!(
                "#{fid} PR #{} answer not recorded: {why}",
                start.pr_ref.number()
            ),
            Some(start.job),
            Some(fid),
        )
        .await;
}

/// The streak key of a failed engage, or of a fix the forge would not
/// publish: what failed, without the forge's or git's text, which differs
/// on every attempt (a 5xx names its request id) and would reset the
/// streak each time (`PR/MR view failed: <tail>` counts as
/// `PR/MR view failed`). Every refused publish ([`kept_to_publish_keys`])
/// is [`PUBLISH_REFUSED`].
fn failure_key(fail: &str) -> &str {
    let step = fail.split(':').next().unwrap_or(fail).trim();
    if kept_to_publish_keys().any(|key| key == step) {
        PUBLISH_REFUSED
    } else {
        step
    }
}

/// The PR branch's commit on the forge, or `None` when the forge would
/// not say (or has no such branch: empty).
async fn remote_head(start: &EngageStart) -> Option<String> {
    let url = start.repo.url.clone();
    let (clone, branch) = (start.ws.clone.clone(), start.head_ref.clone());
    let (rc, out) = crate::child::spawn_blocking(move || {
        Unheld::RemoteHead {
            url: &url,
            branch: &branch,
        }
        .run(&clone, 60)
    })
    .await
    .unwrap_or((127, String::new()));
    (rc == 0).then(|| out.split_whitespace().next().unwrap_or_default().to_owned())
}

/// The commit `rev` names in `start`'s clone, `None` when it names none,
/// or [`COMMITS_UNLISTED`] when git could not say.
async fn commit_of(start: &EngageStart, rev: &str) -> Result<Option<String>, String> {
    let (clone, rev) = (start.ws.clone.clone(), rev.to_owned());
    let (rc, out) =
        crate::child::spawn_blocking(move || Unheld::Commit { rev: &rev }.run(&clone, 30))
            .await
            .unwrap_or_else(|e| (127, e.to_string()));
    match rc {
        0 => Ok(Some(out.trim().to_owned())),
        // `--verify --quiet`: no such commit.
        1 => Ok(None),
        _ => Err(format!(
            "{COMMITS_UNLISTED}: {}",
            crate::util::tail(&out, 300)
        )),
    }
}

/// `merge-base --is-ancestor <ancestor> <rev>` in `start`'s clone: 0 when
/// `rev` descends from `ancestor`, 1 when not, anything else when git
/// cannot say.
async fn ancestor_rc(start: &EngageStart, ancestor: &str, rev: &str) -> i32 {
    let (clone, ancestor, rev) = (start.ws.clone.clone(), ancestor.to_owned(), rev.to_owned());
    crate::child::spawn_blocking(move || {
        Unheld::IsAncestor {
            ancestor: &ancestor,
            rev: &rev,
        }
        .run(&clone, 30)
        .0
    })
    .await
    .unwrap_or(127)
}

/// The commit the worker's change puts on the PR branch, if it changed it:
/// the job repo's branch `head_ref` as the worker left it, where git
/// records every deliberate change (a commit, an amend, a rebase or
/// squash, a `reset --hard` that drops the PR's last commits), and that a
/// checkout elsewhere (`HEAD~1` to show a test failing without the fix,
/// `origin/<default>` to see whether the bug is still there) leaves alone.
/// A branch the worker deleted changed nothing. Measured from where this
/// chain left the PR branch: its own last push ([`own_push`]) once it has
/// pushed, so a later attempt that drops that push is a rewind too, and
/// the commit its tree was created at until then.
///
/// Commits made off the branch (on a detached `HEAD`) are not pushed:
/// `engage.md` tells the worker that the branch is what goes out.
///
/// Read in the clone, once the job repo's branches and `HEAD` are fetched
/// there ([`OpenWorkspace::snapshot`], under the clone's permit taken in
/// `lane`), which is also where the push goes from; an error when they
/// cannot be.
///
/// A branch moved back with what it dropped still uncommitted in the tree
/// (a `reset HEAD~1` or `--soft` to rework a commit, left unfinished) is no
/// decision to take: pushing would drop the commit's changes from the PR,
/// and replying as if nothing were wrong would hide that. The attempt
/// fails, saying so ([`UNFINISHED_REWIND`]), with nothing pushed or posted.
/// Only changes to tracked files count: a file the dropped commits added
/// and a build regenerates (a lockfile) is untracked after a `reset --hard`
/// too, and cannot be told from one a mixed `reset` left.
async fn branch_change(lane: &mut Lane, start: &EngageStart) -> Result<Option<String>, String> {
    start
        .ws
        .snapshot(lane, &[])
        .await
        .map_err(|e| format!("{COMMITS_UNLISTED}: {e}"))?;
    let pinned = start.pinned.as_str();
    let base = own_push(&start.ws.root).unwrap_or_else(|| pinned.to_owned());
    let fetched = start.ws.fetched(&format!("heads/{}", start.head_ref));
    let Some(branch) = commit_of(start, &fetched).await? else {
        return Ok(None);
    };
    if branch == base {
        return Ok((base != pinned).then_some(branch));
    }
    let rewound = match ancestor_rc(start, &branch, &base).await {
        0 => true,
        1 => false,
        _ => return Err(format!("{COMMITS_UNLISTED}: {branch} against {base}")),
    };
    if rewound
        && commit_of(start, &start.ws.fetched("HEAD"))
            .await?
            .as_deref()
            == Some(branch.as_str())
        && let Some(left) = dropped_left(start, &branch, &base).await?
    {
        return Err(format!(
            "{UNFINISHED_REWIND}: the branch was moved back to {branch} with what it dropped \
             left uncommitted ({left}); nothing pushed"
        ));
    }
    Ok(Some(branch))
}

/// The failure of an engage that left its branch moved back with what it
/// dropped uncommitted ([`branch_change`]). Its attempt is not kept: a
/// resume is only told to carry on, and would end the same way, so the
/// next engage starts afresh from the PR.
const UNFINISHED_REWIND: &str = "uncommitted changes on a rewound branch";

/// The failure of an engage whose `PR-REPLY.md` is there but cannot be
/// read ([`push_then_reply`]): the worker's, counted in the streak like a
/// failed run, not a refused publish, and nothing pushed or posted. Not
/// kept: a retry would only find the same file.
const UNREADABLE_REPLY: &str = "unreadable PR-REPLY.md";

/// The report an engage worker leaves to have its PR withdrawn.
const WITHDRAW_FILE: &str = "WITHDRAW.md";

/// The failure of an engage whose [`WITHDRAW_FILE`] the daemon cannot read
/// (a symlink, a directory, too big) or that gives no reason: the
/// worker's, like [`UNREADABLE_REPLY`]; nothing goes to the forge.
const UNREADABLE_WITHDRAW: &str = "unreadable WITHDRAW.md";

/// The withdrawal's reason, posted on the PR: the worker's
/// [`WITHDRAW_FILE`] (`path`), read beneath the workspace root without
/// following a symlink ([`read_report`]). One that cannot be read, or that
/// says nothing, is [`UNREADABLE_WITHDRAW`].
fn withdraw_reason(path: &Path) -> Result<String, String> {
    let reason = read_report(path).map_err(|e| format!("{UNREADABLE_WITHDRAW}: {e}"))?;
    if reason.trim().is_empty() {
        return Err(format!("{UNREADABLE_WITHDRAW}: it gives no reason"));
    }
    Ok(reason)
}

/// What of the commits dropped from the branch (`<branch>..<base>`, in
/// the clone) is still uncommitted in `start`'s tree (asked in its jail):
/// changes to tracked files at the paths they changed, as `git status
/// --porcelain` lists them, or `None` when there are none; or
/// [`COMMITS_UNLISTED`] when git could not say, the daemon's failure.
async fn dropped_left(
    start: &EngageStart,
    branch: &str,
    base: &str,
) -> Result<Option<String>, String> {
    let (clone, from, to) = (start.ws.clone.clone(), branch.to_owned(), base.to_owned());
    let (rc, paths) = crate::child::spawn_blocking(move || {
        Unheld::ChangedPaths {
            from: &from,
            to: &to,
            paths: &[],
        }
        .run(&clone, 60)
    })
    .await
    .unwrap_or_else(|e| (127, e.to_string()));
    if rc != 0 {
        let said = crate::util::tail(&paths, 300);
        return Err(format!(
            "{COMMITS_UNLISTED}: the paths {branch}..{base} changed: {said}"
        ));
    }
    let dropped: std::collections::HashSet<&str> =
        paths.split('\0').filter(|path| !path.is_empty()).collect();
    if dropped.is_empty() {
        return Ok(None);
    }
    // Every tracked change, picked from here: the paths, however many,
    // never go on the jail's command line ([`crate::clones::JobRepo::tracked_status`]).
    let repo = start.ws.job_repo();
    let status = crate::child::spawn_blocking(move || repo.tracked_status(60))
        .await
        .unwrap_or_else(|e| Err(e.to_string()))
        .map_err(|said| format!("{COMMITS_UNLISTED}: the job repo's status: {said}"))?;
    let left: Vec<String> = status
        .into_iter()
        .filter(|entry| entry.get(3..).is_some_and(|path| dropped.contains(path)))
        .collect();
    Ok((!left.is_empty()).then(|| left.join(", ")))
}

/// Whether the PR branch on the forge is where this chain left it, or the
/// forge would not say: at this chain's own last push ([`own_push`]) once
/// it has pushed, and at the commit its tree was created at until then. A
/// branch that moved otherwise (a push by someone else, which the lease
/// refused or which came after this chain's, or a rewind, to the start
/// commit included) is not, and a cold engage takes the PR up as it now
/// is. A forge that cannot answer is the one that just refused, so the
/// attempt is kept for it.
async fn branch_unmoved(start: &EngageStart) -> bool {
    let Some(remote) = remote_head(start).await else {
        return true;
    };
    remote == own_push(&start.ws.root).unwrap_or_else(|| start.pinned.clone())
}

/// In an engage chain's workspace root: the commit the chain last pushed
/// to its PR branch. Only this, and the commit the chain started from,
/// count as the branch being where the chain left it: a commit the tree
/// merely contains may be an older one the branch was rewound to.
const OWN_PUSH_FILE: &str = "engage-pushed";

/// The commit this chain last pushed ([`OWN_PUSH_FILE`]), if any. The
/// file is in the workspace root, which the worker can write, so only a
/// commit id counts: anything else would reach git's command line.
fn own_push(root: &Path) -> Option<String> {
    let sha = crate::worker_files::read_string(root, &root.join(OWN_PUSH_FILE)).ok()?;
    let sha = sha.trim();
    crate::clones::is_commit_id(sha).then(|| sha.to_owned())
}

/// When this chain last pushed ([`OWN_PUSH_FILE`]'s time), epoch ms.
fn own_push_at(root: &Path) -> Option<i64> {
    modified_ms(root, &root.join(OWN_PUSH_FILE))
}

/// Record `sha` as the commit this chain last pushed ([`OWN_PUSH_FILE`]).
/// A record that cannot be written only costs a retry that adds to the
/// push its lease, which is then refused and taken up cold.
fn record_own_push(root: &Path, sha: &str) {
    if let Err(e) = crate::worker_files::write(root, &root.join(OWN_PUSH_FILE), sha.as_bytes()) {
        tracing::warn!("recording the engage's push {sha}: {e}");
    }
}

/// Count a failed engage in the finding's streak, `key` naming the failure
/// and `detail` describing it (WORK-MODEL.md §7). The
/// [`MAX_CONSECUTIVE_SAME_FAILURE`]th identical failure holds the engage for
/// the operator as `at_limit` ([`Store::hold_work`]), with `job` as its
/// checkpoint if a worker ran in it. The PR's attention flag is not
/// touched: the engage tier skips held work, and new PR activity does not
/// release the hold, only the operator does (§9.4).
///
/// Every failed engage is counted here — before its worker runs
/// ([`engage_prefetch_failed`]), by its worker or its publishing
/// ([`record_engage`]), a refused withdrawal ([`run_engage`]), or a
/// given-up resume chain ([`count_given_up_chain`]). True when the engage
/// is now held. A count or a hold that could not be recorded is reported
/// as such and ends nothing.
async fn record_engage_failure(
    store: &JobStore,
    fid: i64,
    job: Option<i64>,
    key: &str,
    detail: &str,
    at_limit: HoldReason,
) -> bool {
    let log = |message: String| async move {
        let _ = store.log_event("engage", &message, job, Some(fid)).await;
    };
    let streak = match store
        .record_work_failure(fid, FindingJobKind::Engage, key)
        .await
    {
        Ok(Some(streak)) => streak,
        Ok(None) => {
            log(format!(
                "#{fid} incomplete ({detail}), not counted: its PR is no longer open"
            ))
            .await;
            return false;
        }
        Err(e) => {
            log(format!("#{fid} incomplete ({detail}), not counted: {e}")).await;
            return false;
        }
    };
    if streak < failure_limit(key) {
        log(format!("#{fid} incomplete ({detail}), will retry")).await;
        return false;
    }
    match store
        .hold_work(fid, FindingJobKind::Engage, at_limit, detail, job)
        .await
    {
        Ok(true) => {
            log(format!(
                "#{fid} held after {streak} identical failures ({detail})"
            ))
            .await;
            true
        }
        Ok(false) => {
            log(format!(
                "#{fid} {streak} identical failures ({detail}), but its PR is no longer open; \
                 nothing held"
            ))
            .await;
            false
        }
        Err(e) => {
            log(format!(
                "#{fid} {streak} identical failures ({detail}), but holding it failed: {e}; \
                 will retry"
            ))
            .await;
            false
        }
    }
}

/// A finished engage that could not publish (push, reply, the withdrawal's
/// close) while a host it needs is unreachable (#95): the network's
/// failure, not the engage's. Nothing is counted, the attempt becomes the
/// checkpoint, so its tree (commits, `PR-REPLY.md`, `WITHDRAW.md`) is kept
/// and the next cycle continues it to publish, and its job (`recorded`)
/// is marked [`UNPUBLISHED_OFFLINE`], so the resume ceiling spares it and
/// a continuation that does nothing still publishes. `None` when every
/// host is reachable: a real publish failure.
async fn unpublished_offline(
    store: &JobStore,
    (cfg, backend): (&Config, &dyn Backend),
    (fid, start): (i64, &EngageStart),
    recorded: Option<RecordedJob>,
) -> Option<CycleSummary> {
    let host = forge_unreachable_now(cfg, &start.repo.url, backend).await?;
    let job = start.job;
    if let Some(recorded) = recorded {
        log_write_failure(
            store
                .fail_job(&recorded, &format!("{UNPUBLISHED_OFFLINE}: {host}"))
                .await,
            format_args!("job {job}: marking it unpublished while offline"),
        );
    }
    log_write_failure(
        store.keep_attempt_as_checkpoint(job, None).await,
        format_args!("job {job}: keeping the unpublished attempt as the checkpoint"),
    );
    Some(
        offline_denial(
            store,
            FindingJobKind::Engage.into(),
            Some(fid),
            Some(job),
            host,
        )
        .await,
    )
}

/// Count an engage that failed before its worker ran: its target could
/// not be read (no `pr_state`, no head branch, a head fetch that failed)
/// or the PR would not load. The caller has logged the `error` already;
/// this counts it ([`record_engage_failure`]) under the failure's name
/// without its text. Unless a host the engage needs is unreachable now
/// ([`unreachable_now`]): then the failure is the network's, nothing is
/// counted, and the returned summary ends the cycle denied for the host.
async fn engage_prefetch_failed(
    store: &JobStore,
    (cfg, backend): (&Config, &dyn Backend),
    finding: &Finding,
    failure: &str,
) -> Option<CycleSummary> {
    let fid = finding.id;
    // A repo that is gone has no forge to probe: its workers' hosts only.
    let repo_url = store
        .get_repo_by_id(finding.repo_id)
        .await
        .ok()
        .flatten()
        .map_or_else(String::new, |r| r.url);
    if let Some(host) = unreachable_now(cfg, &repo_url, backend).await {
        return Some(
            offline_denial(store, FindingJobKind::Engage.into(), Some(fid), None, host).await,
        );
    }
    record_engage_failure(
        store,
        fid,
        None,
        failure_key(failure),
        failure,
        HoldReason::Stuck,
    )
    .await;
    None
}

/// The engage worker's prompt: the playbook for a fresh engage, the short
/// resume prompt for a continued one (whose transcript holds the playbook,
/// and which read no PR to build one from).
fn engage_prompt(
    cfg: &Config,
    attempt: Attempt<'_, kind::Engage>,
    start: &EngageStart,
) -> anyhow::Result<String> {
    let (finding, resume) = (attempt.subject(), attempt.plan());
    let Some(pr) = &start.pr else {
        return Ok(resume.map_or_else(
            || RESUME_PROMPT.to_owned(),
            |plan| resume_prompt(FindingJobKind::Engage.into(), plan),
        ));
    };
    let repo_notes = Store::repo_notes(&cfg.work_root, start.repo.id);
    playbooks::build_engage_prompt(
        &cfg.root,
        finding,
        &start.ws.tree,
        &start.head_ref,
        &start.repo,
        pr,
        &start.ps,
        &repo_notes,
    )
}

/// Run engage job (`scheduler.run_engage`): start it ([`start_engage`]),
/// run the worker, then withdraw the PR ([`withdraw_pr`]) or publish its
/// work ([`push_and_reply`]) and record that ([`record_engage`]).
pub async fn run_engage(
    scope: &CycleScope<'_>,
    lane: &mut Lane,
    cfg: &Config,
    attempt: Attempt<'_, kind::Engage>,
    backend: &dyn Backend,
) -> anyhow::Result<CycleSummary> {
    let (finding, resume) = (attempt.subject(), attempt.plan());
    let store = scope.store();
    let fid = finding.id;
    remove_stale_report(resume)?;
    let (start, running) = match start_engage(scope, lane, cfg, attempt, backend).await? {
        Ok(started) => started,
        Err(ended) => return Ok(ended),
    };
    let prompt = engage_prompt(cfg, attempt, &start)?;
    let model = cfg.model_for("fix");
    let rr = match worker_run(
        backend,
        &start.ws,
        (&prompt, start.cap, cfg.fix_max_wall_s),
        resume,
    )
    .await
    {
        Ok(rr) => rr,
        Err(e) => {
            let ran = (WorkOf::Finding(FindingJobKind::Engage, fid), running);
            let denied = runner_failed(store, (cfg, backend, &start.repo.url), ran, &e).await;
            close_workspace(lane, start.ws).await;
            return denied.ok_or_else(|| counted(e));
        }
    };
    let ran = (WorkOf::Finding(FindingJobKind::Engage, fid), running);
    let running = match held_unstarted(store, cfg, backend, &start.repo.url, ran, &rr).await {
        ControlFlow::Continue(running) => running,
        ControlFlow::Break(denied) => {
            close_workspace(lane, start.ws).await;
            return Ok(denied);
        }
    };
    let recorded = log_write_failure(
        record_job(store, running, &rr, model, resume).await,
        format_args!("job {}: recording outcome", start.job),
    );
    let state = recorded.map_or(JobState::Failed, |r| r.state());
    let mut summary = CycleSummary {
        kind: Some(FindingJobKind::Engage.into()),
        finding_id: Some(fid),
        job_id: Some(start.job),
        state: Some(state),
        pr_number: Some(start.pr_ref.number()),
        tokens_new: Some(rr.tokens_new),
        ..Default::default()
    };
    // Set only once the forge has accepted the close AND pr_state records
    // it AND the finding is `closed`: a handoff into the closed PR's
    // harvest for a PR that is still open would review a closure that
    // never happened, one whose pr_state still reads OPEN would be run as
    // a merged PR's harvest, and one whose finding is still `pr_open`
    // would have its classification kept as if a human had set that
    // status while the PR is marked harvested all the same.
    let withdraw = start.ws.tree.join(WITHDRAW_FILE);
    // PR sync runs on the admin lane, beside this one, and may have recorded
    // the PR's merge or close while the worker ran. Then there is nothing
    // to withdraw and nothing to push or post to: the PR's end is the
    // harvest's now. A BLOCKED.md is still offered to the hold, which
    // refuses a finding out of the tier on its own (`engage_blocked`).
    let ended = pr_ended(store, fid, &start.pr_ref).await;
    let closed_on_forge = if ended.is_none() && crate::worker_files::left(&start.ws.root, &withdraw)
    {
        let net = (cfg, backend);
        let ran = (state, rr.stdout_tail.as_str());
        withdraw_as_asked(store, net, &start, (finding, recorded), ran, &mut summary).await
    } else if let Some(report) = blocked_report(&start.ws.tree)? {
        if let Err(e) = engage_blocked(store, fid, &start, &report, &mut summary).await {
            close_workspace(lane, start.ws).await;
            return Err(e);
        }
        false
    } else if let Some(now) = ended {
        engage_unpublished(store, finding, &start, &now, &mut summary).await;
        false
    } else {
        // Its tree is still the kept attempt's ([`push_and_reply`]).
        let publish_only = resume.is_some_and(ResumePlan::publish_only) && rr.tokens_worked == 0;
        let published = push_and_reply(lane, &start, state, publish_only).await;
        record_engage(
            store,
            ((cfg, backend), finding),
            &start,
            recorded,
            published,
            &rr.stdout_tail,
            &mut summary,
        )
        .await;
        false
    };
    if closed_on_forge {
        continue_into_harvest(
            scope,
            lane,
            cfg,
            backend,
            &start.repo,
            fid,
            start.job,
            &start.ws,
            &start.pinned,
            rr.session_file.as_deref(),
        )
        .await;
    }
    close_workspace(lane, start.ws).await;
    Ok(summary)
}

/// Why `pr`, the PR an engage of `fid` answers, is no longer the finding's
/// open PR: its status now, or that it has another PR. `None` while it
/// still is, and when the finding cannot be read, which leaves the engage
/// to publish as it did before this check.
async fn pr_ended(store: &Store, fid: i64, pr: &PrRef) -> Option<String> {
    match store.get_finding(fid).await {
        Ok(Some(f)) if f.status == FindingStatus::PrOpen => {
            (f.pr_url.as_deref() != Some(pr.url())).then(|| "on another PR".to_owned())
        }
        Ok(Some(f)) => Some(format!("'{}'", f.status.as_str())),
        Ok(None) => Some("gone".to_owned()),
        Err(e) => {
            tracing::warn!("engage #{fid}: reading the finding before publishing: {e}");
            None
        }
    }
}

/// An engage whose PR ended while its worker ran ([`pr_ended`]): nothing
/// is pushed, posted or withdrawn, nothing is counted as a failure, and a
/// one-shot override is spent, as the withdrawal spends it: left set, the
/// ended PR's harvest would run prioritized and jump the queue.
async fn engage_unpublished(
    store: &JobStore,
    finding: &Finding,
    start: &EngageStart,
    now: &str,
    summary: &mut CycleSummary,
) {
    let fid = finding.id;
    let _ = store
        .log_event(
            "engage",
            &format!(
                "#{fid} PR #{} ended while the worker ran (the finding is {now} now); \
                 nothing pushed, posted or withdrawn",
                start.pr_ref.number()
            ),
            Some(start.job),
            Some(fid),
        )
        .await;
    clear_once_override(store, finding.id, finding.budget_override).await;
    summary.outcome = Some("not published: PR ended".into());
}

/// Spend finding `fid`'s one-shot budget override, if `mode` is one.
async fn clear_once_override(store: &JobStore, fid: i64, mode: Option<BudgetOverride>) {
    if mode == Some(BudgetOverride::Once) {
        log_write_failure(
            store.spend_once_override(fid).await,
            format_args!("#{fid}: clearing one-shot budget override"),
        );
    }
}

/// An engage whose feedback needs a decision only a maintainer can make
/// wrote `BLOCKED.md`: it is held on the report ([`hold_on_report`]), and
/// nothing is pushed or posted. The attention stays unaddressed, for the
/// continue to take up.
///
/// If the finding left `pr_open` while the worker ran -- the admin lane's
/// PR sync recorded the PR's merge or close -- there is nothing to hold:
/// the PR's end is the harvest's now. That is ordinary traffic, not a
/// fault, so it is an outcome and an event rather than the cycle's error,
/// which would back all other work off for minutes.
async fn engage_blocked(
    store: &JobStore,
    fid: i64,
    start: &EngageStart,
    report: &str,
    summary: &mut CycleSummary,
) -> anyhow::Result<()> {
    let held = hold_on_report(
        store,
        FindingJobKind::Engage,
        fid,
        start.job,
        &start.ws,
        report,
        None,
    )
    .await;
    if !held? {
        let _ = store
            .log_event(
                FindingJobKind::Engage.as_str(),
                &format!("#{fid} wrote BLOCKED.md, but its PR is no longer open; nothing held"),
                Some(start.job),
                Some(fid),
            )
            .await;
        summary.outcome = Some(NOT_HELD_PR_ENDED.into());
        return Ok(());
    }
    summary.outcome = Some("held".into());
    Ok(())
}

/// The outcome of an engage or harvest that wrote `BLOCKED.md` for a
/// finding that had left the kind's tier by the time it finished.
const NOT_HELD_PR_ENDED: &str = "not held: finding left the tier";

/// Carry a withdrawing engage straight on into its closed PR's harvest:
/// the next attempt of the engage's chain, in the engage's tree and
/// session, rather than a cold harvest in a fresh tree some cycles later.
///
/// The withdrawing worker has just read the PR, its discussion and the
/// code, and decided why the PR should close; the cold harvest would pay
/// a session floor to rediscover all of that. So the harvest is created
/// `resumed_from` the engage (inheriting the chain's workspace and pinned
/// commit) and handed the engage's transcript, and it reserves what a
/// resume reserves — the transcript's context plus the larger of the
/// harvest's typical cost and [`min_useful`] of that context — through
/// its own budget gate.
///
/// Everything here is best effort, and a failure leaves exactly what the
/// withdrawal left: the finding `closed`, awaiting the harvest tier's cold
/// review. That is the whole fallback — no retry. The caller releases the
/// tree afterwards, as it always does.
async fn continue_into_harvest(
    scope: &CycleScope<'_>,
    lane: &mut Lane,
    cfg: &Config,
    backend: &dyn Backend,
    repo: &Repo,
    fid: i64,
    engage_job: i64,
    ws: &Workspace,
    pinned: &str,
    session_file: Option<&str>,
) {
    let store = scope.store();
    let Some(session_file) = session_file.map(PathBuf::from) else {
        let _ = store
            .log_event(
                "harvest",
                &format!(
                    "#{fid} engage job {engage_job} left no transcript to continue; \
                     it will be harvested cold"
                ),
                Some(engage_job),
                Some(fid),
            )
            .await;
        return;
    };
    let kind: JobKind = FindingJobKind::Harvest.into();
    let z = anticipated_tokens(store, cfg, repo.id, kind)
        .await
        .unwrap_or(0);
    // Same stand-in as `resume_plan`: an unreadable transcript leaves the
    // first call's cost unknown, and the per-kind typical is the only
    // other estimate there is.
    let ctx = crate::backends::omp_scavenge::harness::ctx_at_suspension(&session_file).unwrap_or(z);
    // Nothing of this chain was harvest work yet, so nothing is spent
    // against the harvest's typical cost.
    let chain_spent = 0;
    let plan = ResumePlan {
        kind,
        repo_id: repo.id,
        repo: repo.name.clone(),
        finding_id: Some(fid),
        predecessor_id: engage_job,
        origin_job_id: ws.origin_id,
        session_file,
        workspace: ws.clone(),
        pinned_sha: pinned.to_owned(),
        anticipated: resume_reservation(ctx, z, chain_spent),
        ctx,
        typical: z,
        chain_spent,
        handoff: true,
        after_hold: None,
        publish_only: false,
        free: false,
    };
    let Ok(resumed) = Resumed::<kind::Harvest>::load(store, &plan).await else {
        return;
    };
    // The harvest reads its outputs from this tree, which the engage
    // worker wrote in first. Engage no longer offers follow-ups, but a
    // leftover file would be filed as if the harvest had verified it.
    for stale in ["FOLLOW-UPS.json", "CLOSE-REASON.json"] {
        let _ = crate::worker_files::remove(&ws.root, &ws.tree.join(stale));
    }
    let _ = store
        .log_event(
            "harvest",
            &format!(
                "#{fid} continuing engage job {engage_job} into the closed PR's harvest: \
                 reserving {} tok (ctx {ctx} + max({z} - {chain_spent}, {}))",
                plan.anticipated,
                min_useful(ctx)
            ),
            Some(engage_job),
            Some(fid),
        )
        .await;
    if let Err(e) = run_harvest(scope, lane, cfg, Attempt::Resume(&resumed), backend).await {
        let _ = store
            .log_event(
                "error",
                &format!(
                    "harvest #{fid}: continuing the withdrawal failed: {e}; \
                     it will be harvested cold"
                ),
                Some(engage_job),
                Some(fid),
            )
            .await;
    }
}

/// Record a harvest that failed before its job row exists. Nothing else
/// records such an attempt: left alone, a PR whose default branch never
/// fetches or whose view or diff never loads stays unharvested, and as the
/// oldest pending one it is picked again on every cycle, starving the tier
/// and every tier below it. `key` leaves out the error text so repeats of
/// one outage count as identical. A failure while a host the harvest needs
/// is unreachable is the network's, and ends the cycle denied instead
/// ([`unreachable_now`]): the returned summary.
///
/// Not for a handoff: it is an extra chance, not one of the harvest's own
/// attempts, and counting it would cost the cold harvest, which still
/// runs, part of its budget of tries. It is logged, and the finding stays
/// `closed` and pending.
async fn harvest_prefetch_failed(
    store: &JobStore,
    (cfg, backend, repo_url): (&Config, &dyn Backend, &str),
    fid: i64,
    handoff: bool,
    key: &str,
    what: &str,
    e: &impl std::fmt::Display,
) -> Option<CycleSummary> {
    if handoff {
        let _ = store
            .log_event(
                "error",
                &format!(
                    "harvest #{fid}: {what} failed: {e}; counted no attempt, \
                     it will be harvested cold"
                ),
                None,
                Some(fid),
            )
            .await;
        return None;
    }
    if let Some(host) = unreachable_now(cfg, repo_url, backend).await {
        return Some(
            offline_denial(store, FindingJobKind::Harvest.into(), Some(fid), None, host).await,
        );
    }
    let detail = format!("{what} failed: {e}");
    record_harvest_failure(store, fid, None, key, &detail, HoldReason::Stuck).await;
    None
}

/// Count a failed harvest in the finding's streak, `key` naming the
/// failure and `detail` describing it. The
/// [`MAX_CONSECUTIVE_SAME_FAILURE`]th identical failure holds the harvest
/// for the operator as `at_limit` ([`Store::hold_work`]) — `stuck`, or
/// `gave_up` when the give-up ceiling's failure completed the streak —
/// with `job` as its checkpoint if a worker ran in it. The PR stays
/// unharvested and the finding keeps its status; the harvest tier skips
/// it until a release: `continue`, `restart`, `classify` for a closed PR,
/// `mark_harvested` for a merged one. Stamping it harvested instead, as
/// before the work model, left a merged PR's give-up with no way back.
///
/// Every failed harvest is counted here — before its job exists
/// ([`harvest_prefetch_failed`]), without a tree or by its worker
/// ([`run_harvest`]), or as a given-up resume chain
/// ([`count_given_up_chain`]) — so they cannot drift apart on what a stuck
/// harvest becomes.
///
/// True when the harvest is now held. A count or a hold that could not be
/// recorded is reported as such and ends nothing.
async fn record_harvest_failure(
    store: &JobStore,
    fid: i64,
    job: Option<i64>,
    key: &str,
    detail: &str,
    at_limit: HoldReason,
) -> bool {
    let log = |message: String| async move {
        let _ = store.log_event("error", &message, job, Some(fid)).await;
    };
    let streak = match store
        .record_work_failure(fid, FindingJobKind::Harvest, key)
        .await
    {
        Ok(Some(streak)) => streak,
        Ok(None) => {
            log(format!(
                "harvest #{fid}: {detail}, not counted: it no longer awaits its harvest"
            ))
            .await;
            return false;
        }
        Err(e) => {
            log(format!(
                "harvest #{fid}: {detail}, will retry (not counted: {e})"
            ))
            .await;
            return false;
        }
    };
    if streak < MAX_CONSECUTIVE_SAME_FAILURE {
        log(format!("harvest #{fid}: {detail}, will retry")).await;
        return false;
    }
    match store
        .hold_work(fid, FindingJobKind::Harvest, at_limit, detail, job)
        .await
    {
        Ok(true) => {
            log(format!(
                "harvest #{fid}: held after {streak} identical failures ({detail})"
            ))
            .await;
            true
        }
        Ok(false) => {
            log(format!(
                "harvest #{fid}: {streak} identical failures ({detail}), but it no longer \
                 awaits its harvest; nothing held"
            ))
            .await;
            false
        }
        Err(e) => {
            log(format!(
                "harvest #{fid}: {streak} identical failures ({detail}), but holding it \
                 failed: {e}; will retry"
            ))
            .await;
            false
        }
    }
}

/// A harvest whose worker could not classify the PR, or review it, without
/// a human wrote `BLOCKED.md`: the harvest is held on the report
/// ([`hold_on_report`]), the PR stays unharvested, and its follow-ups wait
/// for the attempt that concludes, as a failed harvest's do. A one-shot
/// budget override is kept for the `continue`, as for every kind: the hold
/// concluded nothing. A finding that left the harvest tier meanwhile (an
/// operator's verdict) has nothing to hold, which is an outcome, not the
/// cycle's error ([`engage_blocked`]).
async fn harvest_blocked(
    (store, lane): (&JobStore, &mut Lane),
    fid: i64,
    (job, state): (i64, JobState),
    pr_number: i64,
    ws: OpenWorkspace,
    report: &str,
) -> anyhow::Result<CycleSummary> {
    let held = hold_on_report(store, FindingJobKind::Harvest, fid, job, &ws, report, None).await;
    close_workspace(lane, ws).await;
    let outcome = if held? {
        "held"
    } else {
        let _ = store
            .log_event(
                FindingJobKind::Harvest.as_str(),
                &format!(
                    "#{fid} wrote BLOCKED.md, but its PR is no longer awaiting harvest; \
                     nothing held"
                ),
                Some(job),
                Some(fid),
            )
            .await;
        NOT_HELD_PR_ENDED
    };
    Ok(CycleSummary {
        kind: Some(FindingJobKind::Harvest.into()),
        finding_id: Some(fid),
        job_id: Some(job),
        state: Some(state),
        pr_number: Some(pr_number),
        outcome: Some(outcome.into()),
        ..Default::default()
    })
}

/// Run harvest job (`scheduler.run_harvest`).
///
/// One job kind for both ends of a PR's life. A merged PR is reviewed for
/// follow-up work (`harvest.md`); a PR closed without merging is also
/// classified — why it closed decides the finding's status — and reviewed
/// for what it left open (`harvest-closed.md`). Which one runs is the PR's
/// own state in `pr_state`, the record that says how the PR ended; the
/// finding's status says what was decided about the finding since.
#[allow(
    clippy::too_many_lines,
    reason = "linear job pipeline: sync, gate budget, run the worker, \
              ingest follow-up findings"
)]
pub async fn run_harvest(
    scope: &CycleScope<'_>,
    lane: &mut Lane,
    cfg: &Config,
    attempt: Attempt<'_, kind::Harvest>,
    backend: &dyn Backend,
) -> anyhow::Result<CycleSummary> {
    let (finding, resume) = (attempt.subject(), attempt.plan());
    let store = scope.store();
    let fid = finding.id;
    let Ok(Some(repo)) = store.get_repo_by_id(finding.repo_id).await else {
        let _ = store
            .log_event(
                "error",
                &format!("harvest #{fid}: repo {} missing", finding.repo_id),
                None,
                Some(fid),
            )
            .await;
        anyhow::bail!("repo missing");
    };
    let Ok(Some(ps)) = store.get_pr_state(fid).await else {
        let _ = store
            .log_event(
                "error",
                &format!("harvest #{fid}: no pr_state/pr_number -- sync first"),
                None,
                Some(fid),
            )
            .await;
        anyhow::bail!("no pr_state");
    };
    let pr_number = if let Some(n) = ps.pr_number {
        n
    } else {
        // Self-heal: pr_number missing in pr_state but pr_url exists on the finding.
        let fg = forge::forge_for(repo.forge);
        if let Some((_slug, num)) = finding.pr_url.as_deref().and_then(|u| fg.parse_pr_url(u)) {
            tracing::warn!(
                finding_id = fid,
                pr_number = num,
                "self-healed missing pr_number from pr_url"
            );
            log_write_failure(
                store.fill_pr_number(fid, num).await,
                format_args!("#{fid}: self-healed pr_number -> {num}"),
            );
            num
        } else {
            // Counted like a failed prefetch, or the harvest tier would
            // pick this PR again every cycle and starve all below it.
            let detail = "no pr_number and no parseable pr_url";
            if resume.is_some_and(|p| p.handoff) {
                let _ = store
                    .log_event(
                        "error",
                        &format!("harvest #{fid}: {detail}"),
                        None,
                        Some(fid),
                    )
                    .await;
            } else {
                record_harvest_failure(store, fid, None, "no pr_number", detail, HoldReason::Stuck)
                    .await;
            }
            anyhow::bail!("no pr_number");
        }
    };

    remove_stale_report(resume)?;
    // A handoff starts a new job, so it gets what a cold one gets from
    // here on: a fresh default branch to compare against, the diff and
    // the full playbook. Only its tree and transcript are inherited.
    let fresh = resume.is_none_or(|p| p.handoff);
    let handoff = resume.is_some_and(|p| p.handoff);
    let override_mode = finding.budget_override;
    let (cap, anticipated) = match budget_gate(
        backend,
        store,
        cfg,
        repo.id,
        FindingJobKind::Harvest.into(),
        override_mode.is_some(),
        &format!("harvest #{fid}"),
        Some(fid),
        resume,
    )
    .await?
    {
        BudgetDecision::Approved { cap, anticipated } => (cap, anticipated),
        BudgetDecision::Denied(d) => return Ok(*d),
    };

    let fg = forge::forge_for(repo.forge);
    // The view feeds only the playbook, which a resume does not send: a
    // paused harvest continues without the forge, where a failed view
    // would count against it for nothing.
    let pr = if fresh {
        match fg.view_pr_engage(&repo.url, pr_number, &cfg.review_bots) {
            Ok(p) => Some(p),
            Err(e) => {
                let net = (cfg, backend, repo.url.as_str());
                if let Some(denied) = harvest_prefetch_failed(
                    store,
                    net,
                    fid,
                    handoff,
                    "pr view failed",
                    "PR/MR view",
                    &e,
                )
                .await
                {
                    return Ok(denied);
                }
                return Err(counted(anyhow::anyhow!("PR/MR view failed")));
            }
        }
    } else {
        None
    };
    let closed = ps.state.as_deref() == Some("CLOSED");
    // A closed PR's changes are on no branch the tree can be made from, so
    // the worker gets them as a diff, fetched the way the view is. A resume
    // needs neither: its transcript already holds the prompt.
    let pr_diff = if closed && fresh {
        match fg.pr_diff(&repo.url, pr_number) {
            Ok(d) => d,
            Err(e) => {
                let net = (cfg, backend, repo.url.as_str());
                if let Some(denied) = harvest_prefetch_failed(
                    store,
                    net,
                    fid,
                    handoff,
                    "pr diff failed",
                    "PR/MR diff",
                    &e,
                )
                .await
                {
                    return Ok(denied);
                }
                return Err(counted(anyhow::anyhow!("PR/MR diff failed")));
            }
        }
    } else {
        String::new()
    };

    // The clone's permit only now, after every forge read: it keeps the
    // repo's other changes (a sync, the sweep, a URL update) waiting while
    // it is held, and a PR view and diff are several network round trips.
    let permit = lane.lock_clone(repo.id).await?;
    // Fetch the default branch into the clone for a fresh attempt, and
    // resolve the commit it compares against right here, under the
    // permit: a cold tree is created at that commit, and a handoff's worker
    // is named it by its sha. Never `origin/<default>` after this point:
    // the admin lane fetches the clone while the worker runs, so the ref may
    // name a later commit than the one the worker read by the time the
    // worker or the verdict's anchor reads it. Never on a resume: the chain
    // continues in its own tree, against the commit its first attempt
    // recorded (`jobs.base_sha`).
    let base = if fresh {
        let db = repo.default_branch.as_str();
        let kind = (FindingJobKind::Harvest.into(), Some(fid));
        if let Some(stopped) = clone_gate(store, (cfg, backend), (&permit, &repo), kind).await? {
            return Ok(stopped);
        }
        let (rc, out) = fetch_held(&permit, &[db], Fetcher::Job).await;
        if rc != 0 {
            let tail = crate::util::tail(&out, 300);
            let what = format!("fetch {}", repo.default_branch);
            // Let go before the probe (see `run_hunt`).
            drop(permit);
            let net = (cfg, backend, repo.url.as_str());
            if let Some(denied) =
                harvest_prefetch_failed(store, net, fid, handoff, "fetch failed", &what, &tail)
                    .await
            {
                return Ok(denied);
            }
            return Err(counted(anyhow::anyhow!("fetch failed: {tail}")));
        }
        let rev = format!("refs/remotes/origin/{db}");
        let tip = permit
            .blocking(move |hold| crate::workspace::resolve(hold.clone_dir(), &rev))
            .await
            .ok()
            .flatten();
        let Some(tip) = tip else {
            drop(permit);
            if !handoff {
                let detail = format!("origin/{db} does not resolve");
                record_harvest_failure(
                    store,
                    fid,
                    None,
                    "base unresolved",
                    &detail,
                    HoldReason::Stuck,
                )
                .await;
            }
            // Counted above, or for a handoff on purpose not: again as a
            // cycle error, it would end its own streak every time.
            return Err(counted(anyhow::anyhow!("origin/{db} does not resolve")));
        };
        Some(tip)
    } else {
        None
    };

    // A fresh attempt's base goes into its job row by the INSERT itself, so
    // no row of this chain exists without it; a resume inherits it there.
    let created = match scope
        .create_harvest_job(
            resume.map_or(
                JobStart::fresh_finding(FindingJobKind::Harvest, fid),
                ResumePlan::start,
            ),
            base.as_deref(),
            cap,
            Some(anticipated),
        )
        .await
    {
        Ok(j) => j,
        Err(e) => {
            return job_refused(FindingJobKind::Harvest.into(), &repo.name, e);
        }
    };
    let job = created.job.id();
    let (ws, pinned, running) = match open_workspace(
        store,
        (cfg, backend),
        (permit, &repo),
        created,
        resume,
        TreeSpec::Detached {
            at: base
                .clone()
                .unwrap_or_else(|| format!("refs/remotes/origin/{}", repo.default_branch)),
        },
        FindingJobKind::Harvest.into(),
        &format!("harvest #{fid}"),
        Some(fid),
    )
    .await?
    {
        Ok(opened) => opened,
        Err(failed) if failed.skipped.is_some() => return Ok(failed),
        Err(mut failed) => {
            // A failed harvest under the fixed [`TREE_NOT_MADE`], as a fix's
            // is ([`count_unmade_tree`]). Uncounted, the PR stays pending
            // and the harvest tier takes it again every cycle. Only a cold
            // harvest makes a tree, so this is never a handoff. No worker
            // ran, so a one-shot override is not spent.
            let note = failed.failure.clone().unwrap_or_default();
            let held = record_harvest_failure(
                store,
                fid,
                Some(job),
                TREE_NOT_MADE,
                &note,
                HoldReason::Stuck,
            )
            .await;
            failed.outcome = Some(if held { "held" } else { "retry" }.into());
            return Ok(failed);
        }
    };
    // A fresh attempt's INSERT recorded the base it resolved; a resume's
    // inherited its chain's. A failed read is an error, not a missing base:
    // `None` sends the verdict to the clone's current tip, which the admin
    // lane may have moved while the worker ran.
    let base = match base {
        Some(sha) => Some(sha),
        None => store.base_sha(job).await?,
    };
    let worktree = ws.tree.clone();
    let repo_notes = Store::repo_notes(&cfg.work_root, repo.id);
    let prompt = match &pr {
        // Only a resume goes without the view: its transcript holds the
        // playbook, so it gets the short prompt.
        None => resume.map_or_else(
            || RESUME_PROMPT.to_owned(),
            |plan| resume_prompt(FindingJobKind::Harvest.into(), plan),
        ),
        Some(pr) if closed => playbooks::build_harvest_closed_prompt(
            &cfg.root,
            finding,
            &worktree,
            &repo,
            pr,
            pr_number,
            &pr_diff,
            if resume.is_some() {
                playbooks::ClosedTree::PrHead
            } else {
                playbooks::ClosedTree::DefaultBranch
            },
            // Every fresh attempt resolved one above; only a resume goes
            // without, and a resume builds no playbook.
            base.as_deref().unwrap_or(&pinned),
            &repo_notes,
        )?,
        Some(pr) => playbooks::build_harvest_prompt(
            &cfg.root,
            finding,
            &worktree,
            &repo.default_branch,
            &repo,
            pr,
            pr_number,
            &repo_notes,
        )?,
    };
    let model = cfg.model_for("fix");
    let rr = match backend
        .run(
            &ws,
            &prompt,
            cap,
            cfg.fix_max_wall_s,
            JobClass::Fix,
            resume.map(|r| r.session_file.as_path()),
        )
        .await
    {
        Ok(rr) => rr,
        Err(e) => {
            // A failed handoff is an extra chance, not an attempt of the
            // harvest's own: its job is closed, nothing is counted.
            let denied = if handoff {
                log_write_failure(
                    running
                        .fail_unstarted(&format!("{RUNNER_ERROR}: {e}"), None)
                        .await,
                    format_args!("job {job}: failing unstarted"),
                );
                None
            } else {
                let ran = (WorkOf::Finding(FindingJobKind::Harvest, fid), running);
                runner_failed(store, (cfg, backend, &repo.url), ran, &e).await
            };
            close_workspace(lane, ws).await;
            return denied.ok_or_else(|| counted(e));
        }
    };
    let ran = (WorkOf::Finding(FindingJobKind::Harvest, fid), running);
    let running = match held_unstarted(store, cfg, backend, &repo.url, ran, &rr).await {
        ControlFlow::Continue(running) => running,
        ControlFlow::Break(denied) => {
            close_workspace(lane, ws).await;
            return Ok(denied);
        }
    };
    let state = log_write_failure(
        record_job(store, running, &rr, model, resume)
            .await
            .map(|r| r.state()),
        format_args!("job {job}: recording outcome"),
    )
    .unwrap_or(JobState::Failed);

    if let Some(report) = blocked_report(&worktree)? {
        return harvest_blocked((store, lane), fid, (job, state), pr_number, ws, &report).await;
    }
    // A closed PR's review must say why it closed. Without that the
    // finding would sit `closed` for good, so a missing or unusable
    // CLOSE-REASON.json is a failed harvest like a failed worker, and runs
    // into the same streak limit. A suspension is no failure: see below.
    let closure = closed.then(|| read_close_reason(&worktree));
    let failure = match state {
        JobState::Suspended => None,
        JobState::Done => match &closure {
            Some(Err(why)) => Some(why.clone()),
            _ => None,
        },
        _ => Some(CloseFailure {
            streak_key: format!("worker {state}"),
            detail: format!("worker {state}"),
        }),
    };
    // A failed handoff is no attempt of the harvest's own: its streak is
    // left alone (see below).
    let held = match &failure {
        Some(failure) if !handoff => Some(
            record_harvest_failure(
                store,
                fid,
                Some(job),
                &failure.streak_key,
                &failure.detail,
                HoldReason::Stuck,
            )
            .await,
        ),
        _ => None,
    };
    // An attempt that will be continued or tried again files no
    // follow-ups. A failed handoff is reviewed again cold, and any other
    // failed harvest is retried, or held until the operator continues or
    // restarts it; each of those is a later review, and its worker files
    // the same open work under slugs of its own. A suspension keeps its
    // tree and FOLLOW-UPS.json for the resume, whose last run files them,
    // but a chain that is given up or whose resume fails ends in a cold
    // review too. So only an attempt that concluded files its follow-ups.
    let redone = state == JobState::Suspended || failure.is_some();
    // Follow-ups are read from the tree, so before it is released. The
    // release itself is state-checked: a suspended harvest keeps its tree
    // for the resume, where this used to drop it after every run.
    let followups = if redone {
        // Logged, so the follow-ups left unfiled are not silently dropped
        // (see `ingest_followups`).
        if worktree.join("FOLLOW-UPS.json").exists() {
            let why = if state == JobState::Suspended {
                "kept for the resume"
            } else {
                "the attempt will be redone"
            };
            let _ = store
                .log_event(
                    "harvest",
                    &format!("#{fid}: FOLLOW-UPS.json not filed: {why}"),
                    Some(job),
                    Some(fid),
                )
                .await;
        }
        None
    } else {
        ingest_followups(store, repo.id, &worktree, fid, job, "harvest").await
    };
    close_workspace(lane, ws).await;

    let mut summary = CycleSummary {
        kind: Some(FindingJobKind::Harvest.into()),
        finding_id: Some(fid),
        job_id: Some(job),
        state: Some(state),
        pr_number: Some(pr_number),
        ingest: followups,
        ..Default::default()
    };
    if state == JobState::Suspended {
        // A suspension is a pause, not a failure: the worker stopped
        // mid-work (out of window headroom, or died after doing work) and
        // its tree and transcript are kept for the resume. Counting it toward the streak would turn three
        // pauses of one healthy harvest into "stuck" and give the PR up.
        // It stays unharvested, where the harvest tier continues it.
        let _ = store
            .log_event(
                "harvest",
                &format!(
                    "#{fid} suspended; worktree kept at {} for the resume",
                    worktree.display()
                ),
                Some(job),
                Some(fid),
            )
            .await;
        summary.outcome = Some("suspended".into());
        summary.worktree = Some(worktree.to_string_lossy().into_owned());
        clear_once_override(store, fid, override_mode).await;
        return Ok(summary);
    }
    if let Some(failure) = &failure
        && handoff
    {
        // The handoff was an extra chance, not the harvest's own attempt:
        // the finding stays `closed` and the harvest tier reviews it cold,
        // with its streak untouched.
        let _ = store
            .log_event(
                "harvest",
                &format!(
                    "#{fid} continuing the withdrawal into its harvest failed ({}); \
                     it will be harvested cold",
                    failure.detail
                ),
                Some(job),
                Some(fid),
            )
            .await;
        summary.outcome = Some("handoff-failed".into());
        summary.failure = Some(failure.detail.clone());
        return Ok(summary);
    }
    if let (Some(failure), Some(held)) = (failure, held) {
        let detail = &failure.detail;
        summary.outcome = Some(if held { "held" } else { "retry" }.into());
        summary.failure = Some(detail.clone());
        clear_once_override(store, fid, override_mode).await;
        return Ok(summary);
    }

    // A merged PR's harvest changes no status, so the stamp alone records
    // it. A closed PR's classification and stamp land together through
    // `record_closed_harvest`: see there for why neither may land alone,
    // and why a verdict a human set in the meantime is kept.
    let reviewed = if let Some(Ok(verdict)) = &closure {
        let status = FindingStatus::from(Unclaimed::from(verdict.class));
        // The verdict is about the default branch at the commit the worker
        // was shown (`base`). A chain that started before that was
        // recorded falls back to the clone's tip, as it always did.
        let judged_at = if let Some(sha) = &base {
            sha.clone()
        } else if resume.is_some() {
            let clone = PathBuf::from(&repo.path);
            let tip = format!("refs/remotes/origin/{}", repo.default_branch);
            crate::child::spawn_blocking(move || crate::workspace::resolve(&clone, &tip))
                .await
                .ok()
                .flatten()
                .unwrap_or_else(|| pinned.clone())
        } else {
            pinned.clone()
        };
        let anchor = crate::suppression::verdict_anchor(
            status,
            &judged_at,
            finding,
            verdict.holds_while.as_deref(),
            &verdict.depends_on,
        );
        match store
            .record_closed_harvest(
                fid,
                verdict.class,
                &verdict.reason,
                anchor.as_ref(),
                now_ms(),
            )
            .await
        {
            Err(e) => {
                // Nothing landed, so the finding is still `closed` and
                // pending and the next cycle harvests it again. No streak
                // entry: the worker did its job, and a database that
                // refused the write is not a reason to give its PR up.
                let _ = store
                    .log_event(
                        "error",
                        &format!(
                            "harvest #{fid}: could not record the classification ({e}), will retry"
                        ),
                        Some(job),
                        Some(fid),
                    )
                    .await;
                summary.outcome = Some("retry".into());
                summary.failure = Some(format!("recording the classification failed: {e}"));
                clear_once_override(store, fid, override_mode).await;
                return Ok(summary);
            }
            Ok(true) => {
                summary.verdict = Some(status.as_str().to_owned());
                summary.reason = Some(verdict.reason.clone());
                format!(
                    "closed as {}, finding now {status}; reviewed for follow-ups",
                    verdict.class
                )
            }
            Ok(false) => {
                let kept = store
                    .get_finding(fid)
                    .await
                    .ok()
                    .flatten()
                    .map_or_else(|| "unknown".to_owned(), |f| f.status.as_str().to_owned());
                format!(
                    "kept the human's verdict {kept}; closure classified as {}; \
                     reviewed for follow-ups",
                    verdict.class
                )
            }
        }
    } else {
        log_write_failure(
            store.mark_pr_harvested(fid, now_ms()).await,
            format_args!("#{fid}: marking PR harvested"),
        );
        "reviewed for follow-ups".to_owned()
    };
    let _ = store
        .log_event(
            "harvest",
            &format!("#{fid} PR #{pr_number} {reviewed}"),
            Some(job),
            Some(fid),
        )
        .await;
    summary.outcome = Some("harvested".into());
    clear_once_override(store, fid, override_mode).await;
    Ok(summary)
}

/// A closed PR's review that cannot be used.
#[derive(Debug, Clone)]
struct CloseFailure {
    /// What the identical-failure streak compares. Stable per kind of
    /// failure on purpose: a worker that writes a different invented
    /// classification each time is failing the same way every time, and
    /// keying on the bad value would reset the streak and never give up.
    streak_key: String,
    /// What the event says.
    detail: String,
}

/// A closed PR's review, as the finding will record it.
#[derive(Debug, Clone)]
struct CloseVerdict {
    class: ClosureClass,
    /// `verdict_reason`: `"<classification>: <reason>"`, plus the evidence.
    reason: String,
    /// The condition in the current code that makes a suppressing verdict
    /// true, and the paths it rests on ([`crate::suppression`]).
    holds_while: Option<String>,
    depends_on: Vec<String>,
}

/// `CLOSE-REASON.json` as `harvest-closed.md` asks for it.
#[derive(Deserialize)]
struct CloseReasonFile {
    classification: String,
    reason: String,
    #[serde(default)]
    evidence: Option<String>,
    #[serde(default)]
    holds_while: Option<String>,
    #[serde(default, deserialize_with = "crate::suppression::de_paths")]
    depends_on: Vec<String>,
}

/// Read and check the closed-PR harvest's verdict file.
fn read_close_reason(worktree: &Path) -> Result<CloseVerdict, CloseFailure> {
    use std::fmt::Write as _;
    let fail = |key: &str, detail: String| CloseFailure {
        streak_key: key.to_owned(),
        detail,
    };
    let path = worktree.join("CLOSE-REASON.json");
    let within = worktree.parent().unwrap_or(worktree);
    let Ok(text) = crate::worker_files::read_string(within, &path) else {
        return Err(fail(
            "no CLOSE-REASON.json",
            "worker left no CLOSE-REASON.json".to_owned(),
        ));
    };
    let file: CloseReasonFile = serde_json::from_str(&text).map_err(|e| {
        fail(
            "invalid CLOSE-REASON.json",
            format!("CLOSE-REASON.json unreadable: {e}"),
        )
    })?;
    let class: ClosureClass = file
        .classification
        .trim()
        .to_ascii_lowercase()
        .parse()
        .map_err(|e| {
            fail(
                "invalid CLOSE-REASON.json",
                format!("CLOSE-REASON.json: {e}"),
            )
        })?;
    let reason = file.reason.trim();
    if reason.is_empty() {
        return Err(fail(
            "invalid CLOSE-REASON.json",
            "CLOSE-REASON.json: empty reason".to_owned(),
        ));
    }
    let mut full = format!("{class}: {reason}");
    if let Some(evidence) = file.evidence.as_deref().map(str::trim)
        && !evidence.is_empty()
    {
        let _ = write!(full, " (evidence: {evidence})");
    }
    // The same bound an engage withdrawal's reason gets: this text is
    // injected into every later scan's suppression list when it suppresses.
    Ok(CloseVerdict {
        class,
        reason: full.chars().take(500).collect(),
        holds_while: file.holds_while,
        depends_on: file.depends_on,
    })
}

/// How soon a disk denial is retried. Measuring is free, so this only
/// bounds how long freed space goes unused.
const DISK_RETRY_MS: i64 = 5 * 60_000;

/// The cycle's denial when `cfg.work_root` is short of space, else `None`.
///
/// A filesystem that cannot be measured does not deny: that is a missing
/// number, not a full disk, and every job would otherwise stop on it.
fn disk_gate(cfg: &Config) -> Option<String> {
    match nix::sys::statvfs::statvfs(&cfg.work_root) {
        Ok(st) => disk_denial(
            cfg,
            st.blocks_available().saturating_mul(st.fragment_size()),
        ),
        Err(e) => {
            tracing::warn!("disk gate: cannot stat {}: {e}", cfg.work_root.display());
            None
        }
    }
}

/// The denial for `free` bytes under `cfg.work_root`: `Some` below
/// `cfg.min_free_disk_bytes`, `None` at or above it.
pub fn disk_denial(cfg: &Config, free: u64) -> Option<String> {
    (free < cfg.min_free_disk_bytes).then(|| {
        format!(
            "disk: {} MiB free under {} < {} MiB",
            free >> 20,
            cfg.work_root.display(),
            cfg.min_free_disk_bytes >> 20
        )
    })
}

/// How soon a cycle denied for an unreachable host is retried. A probe
/// is one connection attempt per host, so this only bounds how long work
/// waits once the network is back.
const NETWORK_RETRY_MS: i64 = 3 * 60_000;

/// The hosts work on the repo at `repo_url` needs, for
/// [`crate::reach::first_unreachable`]: the forge the URL names, if any
/// (a local clone has none), then the hosts `backend`'s workers talk to.
///
/// Every kind needs both, since every kind can run a worker: even a
/// `dep_update` that Renovate usually answers falls back to one.
pub fn work_hosts(repo_url: &str, backend: &dyn Backend) -> Vec<String> {
    crate::forge::web_host(repo_url)
        .into_iter()
        .chain(backend.worker_hosts())
        .collect()
}

/// Layer 2 of the network gate (#95): the host the work on the repo at
/// `repo_url` needs that cannot be reached right now, if any, asked again
/// when a failure is about to be counted. A failure while one is
/// unreachable is the machine's, not the work's, and counts nothing. The
/// same probe as the gate's ([`work_hosts`], `Backend::first_unreachable`);
/// always `None` with
/// `network.gate` off. Never read from the error's text: a forge or a
/// provider words an outage in too many ways.
async fn unreachable_now(cfg: &Config, repo_url: &str, backend: &dyn Backend) -> Option<String> {
    if !cfg.network_gate {
        return None;
    }
    backend
        .first_unreachable(&work_hosts(repo_url, backend))
        .await
}

/// [`unreachable_now`] for a publish step that failed (a push, a PR
/// create, a reply, a close): the forge the repo at `repo_url` names, if
/// it cannot be reached right now. That step talks to the forge alone, so
/// the model provider being down cannot be why it failed, and a refusal
/// while the provider is down is still the forge's refusal.
async fn forge_unreachable_now(
    cfg: &Config,
    repo_url: &str,
    backend: &dyn Backend,
) -> Option<String> {
    if !cfg.network_gate {
        return None;
    }
    let forge: Vec<String> = crate::forge::web_host(repo_url).into_iter().collect();
    backend.first_unreachable(&forge).await
}

/// The cycle's end when a host its work needs is unreachable: denied, to
/// be retried in [`NETWORK_RETRY_MS`], with a `deny` event naming the host
/// and the host in the summary, so the status page shows it offline.
/// Before dispatch ([`network_gate`]) or once a failure turned out to be
/// the network's ([`unreachable_now`]); either way nothing is counted and
/// no checkpoint moves.
async fn offline_denial(
    store: &Store,
    kind: JobKind,
    finding_id: Option<i64>,
    job_id: Option<i64>,
    host: String,
) -> CycleSummary {
    let reason = format!("offline: {host} unreachable");
    let _ = store.log_event("deny", &reason, job_id, finding_id).await;
    CycleSummary {
        kind: Some(kind),
        finding_id,
        job_id,
        denied: Some(reason),
        retry_at: Some(now_ms() + NETWORK_RETRY_MS),
        unreachable: Some(host),
        ..Default::default()
    }
}

/// How soon a cycle held because workers cannot get credentials is
/// retried. The check is two loopback requests, so this only bounds how
/// long work waits once the auth broker and gateway are back.
const AUTH_RETRY_MS: i64 = 60_000;

/// The cycle's end when a worker cannot get provider credentials
/// (`Backend::auth_unavailable`, or a run that ended
/// [`AUTH_UNAVAILABLE`]): denied with `why`, to be retried in
/// [`AUTH_RETRY_MS`], with a `deny` event, as a budget denial is. Nothing
/// is counted and no checkpoint moves.
async fn auth_denial(
    store: &Store,
    kind: JobKind,
    finding_id: Option<i64>,
    job_id: Option<i64>,
    why: String,
) -> CycleSummary {
    let _ = store.log_event("deny", &why, job_id, finding_id).await;
    CycleSummary {
        kind: Some(kind),
        finding_id,
        job_id,
        denied: Some(why),
        retry_at: Some(now_ms() + AUTH_RETRY_MS),
        ..Default::default()
    }
}

/// What kept a worker from its work without being the work's failure: a
/// host the work needs is unreachable, or the worker could not get
/// provider credentials (a run ended [`AUTH_UNAVAILABLE`]). Nothing is
/// counted, the attempt is kept, and the cycle ends with
/// [`Self::denial`].
#[derive(Debug, Clone)]
enum Outage {
    /// This host is unreachable.
    Unreachable(String),
    /// Why the worker got no credentials (the run's `stdout_tail`).
    Auth(String),
}

impl Outage {
    /// `rr`'s own outage: a run refused its credentials, which spawned
    /// nothing.
    fn of_run(rr: &RunResult) -> Option<Self> {
        (rr.killed_reason.as_deref() == Some(AUTH_UNAVAILABLE))
            .then(|| Self::Auth(rr.stdout_tail.clone()))
    }

    /// The outage a run that did no work met, asked after it failed: a
    /// host its work needs that is unreachable now
    /// ([`unreachable_now`]), or else workers getting no credentials now
    /// (`Backend::auth_unavailable`: the gateway or broker went down after
    /// its token was admitted). `None` = the failure is the work's.
    async fn now(cfg: &Config, repo_url: &str, backend: &dyn Backend) -> Option<Self> {
        if let Some(host) = unreachable_now(cfg, repo_url, backend).await {
            return Some(Self::Unreachable(host));
        }
        backend.auth_unavailable().await.map(Self::Auth)
    }

    /// The cycle's end for it: [`offline_denial`] or [`auth_denial`].
    async fn denial(
        self,
        store: &Store,
        kind: JobKind,
        finding_id: Option<i64>,
        job_id: Option<i64>,
    ) -> CycleSummary {
        match self {
            Self::Unreachable(host) => offline_denial(store, kind, finding_id, job_id, host).await,
            Self::Auth(why) => auth_denial(store, kind, finding_id, job_id, why).await,
        }
    }
}

impl std::fmt::Display for Outage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unreachable(host) => write!(f, "{host} unreachable"),
            Self::Auth(why) => f.write_str(why),
        }
    }
}

/// A worker that never got to the work: its run spawned nothing because
/// it could not get credentials ([`AUTH_UNAVAILABLE`]), or it failed
/// without doing any work (`tokens_worked`: no answer) while a host its work needs is
/// unreachable or workers cannot get credentials ([`Outage::now`]: the
/// gateway its token was admitted by went down under it). Its failure is
/// not counted. Its job is closed `failed` as unstarted, with what its run
/// spent all the same (omp's effort judgment before the first turn, say:
/// the window's spend either way), which leaves the checkpoint it was
/// continuing in place, and the cycle ends as [`Outage::denial`]
/// (`Break`). Any other run is handed back
/// (`Continue`) for its outcome to be recorded: one that did work
/// failed at the work, and is counted as before.
async fn held_unstarted(
    store: &Store,
    cfg: &Config,
    backend: &dyn Backend,
    repo_url: &str,
    (work, running): (WorkOf<'_>, RunningJob),
    rr: &RunResult,
) -> ControlFlow<CycleSummary, RunningJob> {
    let outage = if let Some(outage) = Outage::of_run(rr) {
        outage
    } else {
        if !matches!(job_state(rr), FinishedState::Failed | FinishedState::Killed)
            || rr.tokens_worked > 0
        {
            return ControlFlow::Continue(running);
        }
        let Some(outage) = Outage::now(cfg, repo_url, backend).await else {
            return ControlFlow::Continue(running);
        };
        outage
    };
    let job = running.id();
    let notes = match &outage {
        Outage::Unreachable(host) => {
            format!("offline: {host} unreachable; the worker did no work")
        }
        Outage::Auth(why) => why.clone(),
    };
    log_write_failure(
        running.fail_unstarted(&notes, Some(rr)).await,
        format_args!("job {job}: failing unstarted"),
    );
    ControlFlow::Break(
        outage
            .denial(store, work.job_kind(), work.finding_id(), Some(job))
            .await,
    )
}

/// The host `candidate` needs that cannot be reached, if any; always
/// `None` with `network.gate` off. A continuation that costs no tokens
/// ([`ResumePlan::free`]) talks to the forge alone, so the model
/// provider's hosts are not asked about.
async fn network_gate(
    store: &Store,
    cfg: &Config,
    backend: &dyn Backend,
    candidate: &Candidate,
) -> anyhow::Result<Option<String>> {
    if !cfg.network_gate {
        return Ok(None);
    }
    let free = candidate.is_free();
    // A repo that is gone has no forge to probe; dispatch reports it.
    let hosts = match store.get_repo_by_id(candidate.repo_id()).await? {
        Some(repo) if free => crate::forge::web_host(&repo.url).into_iter().collect(),
        Some(repo) => work_hosts(&repo.url, backend),
        None => backend.worker_hosts(),
    };
    Ok(backend.first_unreachable(&hosts).await)
}

/// Run one cycle of the job lane: `pick_next`, then dispatch to the
/// appropriate runner (`scheduler.run_cycle`). PR sync is the admin lane's
/// (`crate::daemon`), which runs beside this one, so a cycle picks from
/// what the last sync recorded.
///
/// Takes the [`JobAuthority`] mutably because a cycle creates jobs: no
/// store whose dead-process rows are unsettled has one, nothing but the
/// job lane holds it, and two cycles at once do not compile. Leaves no
/// job it created `running` and no claim it took `fixing`, however its
/// runner returned: each is a [`RunningJob`] or [`FixClaim`] the runner
/// either ended or dropped, and the cycle's [`CycleScope`] settles what
/// was dropped. Nothing still held, by this cycle or any other, is touched.
///
/// A settle that fails is the cycle's error, ahead of any the runner
/// returned, so the status page and the 5-minute error backoff know.
/// What it failed on is owed to the store's ledger, and the next cycle
/// settles that first ([`JobAuthority::settle_unsettled`]); while that
/// still fails, no cycle starts, so nothing new is created beside rows
/// that hold budget and trees with no runner.
pub async fn run_cycle(
    jobs: &mut JobAuthority,
    cfg: &Config,
    backend: &dyn Backend,
    force_repo: Option<&str>,
) -> CycleSummary {
    let store = jobs.store().clone();
    // Every settled row already leaves its own event; this is only the
    // per-cycle count, so it is logged whatever it is.
    if let Err(e) = jobs
        .settle_unsettled(&cfg.work_root)
        .await
        .map(|settled| tracing::debug!("owed settles: {settled:?}"))
    {
        return CycleSummary {
            error: Some(settle_failed(&store, "an earlier cycle's", &e).await),
            ..Default::default()
        };
    }
    // The cycle is one lane: its runners take clone permits in it, and
    // none can outlive it. Its helpers report their phases to the lane's
    // status (`crate::activity::job_phase`). Everything it starts -- the
    // git its job needs, the job's worker runs -- runs in one unit of work,
    // ended with whatever it left when the cycle ends (`crate::child`).
    let status = jobs.status();
    let scope = jobs.scope();
    let ran =
        crate::child::in_unit(
            "cycle",
            crate::activity::reporting_job_phases(
                status,
                // Boxed: the cycle is the largest future in the daemon, and the
                // task-local scope would otherwise carry it inline.
                Box::pin(store.lane(async |lane| {
                    run_scoped_cycle(scope, lane, cfg, backend, force_repo).await
                })),
            ),
        )
        .await;
    let summary = ran.unwrap_or_else(|e| CycleSummary {
        error: Some(e.to_string()),
        ..Default::default()
    });
    jobs.observe(&summary).await;
    summary
}

/// [`run_cycle`] inside its lane: run the picked work, then settle what
/// the runner dropped.
async fn run_scoped_cycle(
    scope: CycleScope<'_>,
    lane: &mut Lane,
    cfg: &Config,
    backend: &dyn Backend,
    force_repo: Option<&str>,
) -> CycleSummary {
    let store = Store::clone(scope.store());
    let mut place = None;
    // Catch-all
    let ran = run_cycle_inner(&scope, lane, cfg, backend, force_repo, &mut place).await;
    let mut summary = match ran {
        Ok(result) => result,
        Err(e) => {
            let _ = store
                .log_event("error", &format!("cycle crashed: {e:?}"), None, None)
                .await;
            CycleSummary {
                error: Some(e.to_string()),
                ..Default::default()
            }
        }
    };
    summary.place = place;
    if let Err(e) = scope.settle(&cfg.work_root).await {
        let msg = settle_failed(&store, "the cycle's", &e).await;
        summary.error = Some(match summary.error.take() {
            Some(runner) => format!("{msg}; {runner}"),
            None => msg,
        });
    }
    summary
}

/// Log a failed settle of `whose` abandoned work; the message it logged.
async fn settle_failed(store: &Store, whose: &str, e: &anyhow::Error) -> String {
    // What it means for the operator first: `describe_cycle` keeps the
    // first 200 characters, and a store error can be longer than that.
    let msg = format!(
        "settling {whose} abandoned work failed, no new work starts until a retry succeeds: {e:#}"
    );
    tracing::error!("{msg}");
    let _ = store.log_event("error", &msg, None, None).await;
    msg
}

/// Run the picked candidate through its kind's executor.
///
/// Exhaustive dispatch on Candidate variant and sub-kind.
async fn dispatch(
    scope: &CycleScope<'_>,
    lane: &mut Lane,
    cfg: &Config,
    backend: &dyn Backend,
    candidate: &Candidate,
) -> anyhow::Result<CycleSummary> {
    let store = scope.store();
    match candidate {
        Candidate::Finding {
            kind, finding_id, ..
        } => run_finding_job(scope, lane, cfg, backend, *kind, *finding_id).await,
        Candidate::Repo { kind, repo_id, .. } => {
            run_repo_job(scope, lane, cfg, backend, *kind, *repo_id).await
        }
        Candidate::Pr { review_id, .. } => {
            run_pr_review(scope, lane, cfg, backend, *review_id).await
        }
        // A resume runs through the executor of the kind that was
        // suspended — so ingest, watermarks and PR handling are that
        // kind's own, unchanged. Logged here rather than in `pick_next`,
        // which the summary endpoint also calls on every poll.
        Candidate::Resume { plan, .. } => {
            let _ = store
                .log_event(
                    "resume",
                    &format!(
                        "resume {} {}: job {} -> reserving {} tok \
                         (ctx {} + max({} - {}, {}))",
                        plan.kind,
                        plan.repo,
                        plan.predecessor_id,
                        plan.anticipated,
                        plan.ctx,
                        plan.typical,
                        plan.chain_spent,
                        min_useful(plan.ctx)
                    ),
                    Some(plan.predecessor_id),
                    plan.finding_id,
                )
                .await;
            run_resume(scope, lane, cfg, backend, plan).await
        }
    }
}

/// [`dispatch`] `candidate`, counting an error its runner did not count as
/// [`CYCLE_ERROR`] on the repo's, the finding's or the PR review's work. A
/// repo kind's `last_{kind}_at` moves only when its runner succeeds, and a
/// failure leaves it alone, so the work is retried as soon as the rotation
/// reaches it and is held after three identical failures (WORK-MODEL.md
/// §17). Left uncounted, the work would be picked again every cycle,
/// starving every other repo's, and for a finding every lower tier; for the
/// free fallback, every other kept attempt.
async fn dispatch_counted(
    scope: &CycleScope<'_>,
    lane: &mut Lane,
    cfg: &Config,
    backend: &dyn Backend,
    candidate: &Candidate,
) -> anyhow::Result<CycleSummary> {
    let e = match dispatch(scope, lane, cfg, backend, candidate).await {
        Ok(result) => return Ok(result),
        Err(e) => e,
    };
    if e.downcast_ref::<Counted>().is_none() {
        let store = scope.store();
        let detail = format!("{CYCLE_ERROR}: {e:#}");
        match candidate.job_kind() {
            JobKind::Repo(kind) => {
                record_repo_failure(
                    RepoStreak::Job(store, kind),
                    (candidate.repo_id(), candidate.label().unwrap_or_default()),
                    None,
                    CYCLE_ERROR,
                    &detail,
                    HoldReason::Stuck,
                )
                .await;
            }
            JobKind::Finding(kind) => {
                record_finding_cycle_error(store, kind, candidate.target_id(), &detail).await;
            }
            // On the review's own row, which keeps its failure count, hold
            // and backoff, not on a work streak.
            JobKind::Pr(_) => {
                pr_review::count_cycle_error(store, candidate.target_id(), &detail).await;
            }
        }
    }
    Err(e)
}

/// Run `plan` through the executor of its own kind, on the subject it
/// names. Each arm loads the plan as a [`Resumed`] of the kind it matched,
/// so a runner is only ever handed its own kind's plans.
async fn run_resume(
    scope: &CycleScope<'_>,
    lane: &mut Lane,
    cfg: &Config,
    backend: &dyn Backend,
    plan: &ResumePlan,
) -> anyhow::Result<CycleSummary> {
    let store = scope.store();
    match plan.kind {
        JobKind::Repo(RepoJobKind::Hunt) => {
            let resumed = Resumed::<kind::Hunt>::load(store, plan).await?;
            run_hunt(scope, lane, cfg, Attempt::Resume(&resumed), backend).await
        }
        JobKind::Repo(RepoJobKind::TestGap) => {
            let resumed = Resumed::<kind::TestGap>::load(store, plan).await?;
            run_test_gap(scope, lane, cfg, Attempt::Resume(&resumed), backend).await
        }
        JobKind::Repo(RepoJobKind::DepUpdate) => {
            let resumed = Resumed::<kind::DepUpdate>::load(store, plan).await?;
            run_dep_update(scope, lane, cfg, Attempt::Resume(&resumed), backend).await
        }
        JobKind::Repo(RepoJobKind::Refactor) => {
            let resumed = Resumed::<kind::Refactor>::load(store, plan).await?;
            run_refactor(scope, lane, cfg, Attempt::Resume(&resumed), backend).await
        }
        JobKind::Repo(RepoJobKind::Modernization) => {
            let resumed = Resumed::<kind::Modernization>::load(store, plan).await?;
            run_modernize(scope, lane, cfg, Attempt::Resume(&resumed), backend).await
        }
        JobKind::Repo(RepoJobKind::Standards) => {
            let resumed = Resumed::<kind::Standards>::load(store, plan).await?;
            run_standards(scope, lane, cfg, Attempt::Resume(&resumed), backend).await
        }
        JobKind::Repo(RepoJobKind::Simplification) => {
            let resumed = Resumed::<kind::Simplification>::load(store, plan).await?;
            run_simplification(scope, lane, cfg, Attempt::Resume(&resumed), backend).await
        }
        JobKind::Finding(FindingJobKind::Recheck) => {
            let resumed = Resumed::<kind::Recheck>::load(store, plan).await?;
            run_recheck(scope, lane, cfg, Attempt::Resume(&resumed), backend).await
        }
        JobKind::Finding(FindingJobKind::Fix) => {
            let resumed = Resumed::<kind::Fix>::load(store, plan).await?;
            run_fix(scope, lane, cfg, Attempt::Resume(&resumed), backend).await
        }
        JobKind::Finding(FindingJobKind::Engage) => {
            let resumed = Resumed::<kind::Engage>::load(store, plan).await?;
            run_engage(scope, lane, cfg, Attempt::Resume(&resumed), backend).await
        }
        JobKind::Finding(FindingJobKind::Harvest) => {
            let resumed = Resumed::<kind::Harvest>::load(store, plan).await?;
            run_harvest(scope, lane, cfg, Attempt::Resume(&resumed), backend).await
        }
        // Never planned: a PR review records no checkpoint
        // (`point_checkpoint`), so no resume of one is ever listed. A plan
        // naming one is a fault to surface, not work to run.
        JobKind::Pr(PrJobKind::Review) => anyhow::bail!(
            "job {} is a PR review, which cannot be resumed",
            plan.predecessor_id
        ),
    }
}

async fn run_repo_job(
    scope: &CycleScope<'_>,
    lane: &mut Lane,
    cfg: &Config,
    backend: &dyn Backend,
    kind: RepoJobKind,
    repo_id: i64,
) -> anyhow::Result<CycleSummary> {
    let store = scope.store();
    let repo = store
        .get_repo_by_id(repo_id)
        .await?
        .ok_or_else(|| anyhow::anyhow!("repo {repo_id} not found"))?;
    match kind {
        RepoJobKind::Hunt => run_hunt(scope, lane, cfg, Attempt::Cold(&repo), backend).await,
        RepoJobKind::TestGap => run_test_gap(scope, lane, cfg, Attempt::Cold(&repo), backend).await,
        RepoJobKind::DepUpdate => {
            run_dep_update(scope, lane, cfg, Attempt::Cold(&repo), backend).await
        }
        RepoJobKind::Refactor => {
            run_refactor(scope, lane, cfg, Attempt::Cold(&repo), backend).await
        }
        RepoJobKind::Modernization => {
            run_modernize(scope, lane, cfg, Attempt::Cold(&repo), backend).await
        }
        RepoJobKind::Standards => {
            run_standards(scope, lane, cfg, Attempt::Cold(&repo), backend).await
        }
        RepoJobKind::Simplification => {
            run_simplification(scope, lane, cfg, Attempt::Cold(&repo), backend).await
        }
    }
}

async fn run_finding_job(
    scope: &CycleScope<'_>,
    lane: &mut Lane,
    cfg: &Config,
    backend: &dyn Backend,
    kind: FindingJobKind,
    finding_id: i64,
) -> anyhow::Result<CycleSummary> {
    let store = scope.store();
    let finding = store
        .get_finding(finding_id)
        .await?
        .ok_or_else(|| anyhow::anyhow!("finding {finding_id} not found"))?;
    match kind {
        FindingJobKind::Engage => {
            run_engage(scope, lane, cfg, Attempt::Cold(&finding), backend).await
        }
        FindingJobKind::Harvest => {
            run_harvest(scope, lane, cfg, Attempt::Cold(&finding), backend).await
        }
        FindingJobKind::Recheck => {
            run_recheck(scope, lane, cfg, Attempt::Cold(&finding), backend).await
        }
        FindingJobKind::Fix => run_fix(scope, lane, cfg, Attempt::Cold(&finding), backend).await,
    }
}

#[allow(
    clippy::too_many_lines,
    reason = "the scheduler's priority ladder: each tier is an ordered \
              `if` that must be read against the tiers above and below it, \
              which is exactly what extracting them into helpers destroys"
)]
async fn run_cycle_inner(
    scope: &CycleScope<'_>,
    lane: &mut Lane,
    cfg: &Config,
    backend: &dyn Backend,
    force_repo: Option<&str>,
    place: &mut Option<JobPlace>,
) -> anyhow::Result<CycleSummary> {
    let store = scope.store();

    // Before picking, so no job of any kind -- cold, resumed or forced --
    // starts writing a tree, a build or a transcript into a full disk.
    if let Some(reason) = disk_gate(cfg) {
        let _ = store.log_event("deny", &reason, None, None).await;
        return Ok(CycleSummary {
            denied: Some(reason),
            retry_at: Some(now_ms() + DISK_RETRY_MS),
            ..Default::default()
        });
    }

    let picked = pick_next(scope, cfg, force_repo).await?;
    if picked.is_none() {
        // A kept attempt waiting out a refused publish is skipped by the
        // pick: the idle lane wakes when it can run, not a flat sleep on.
        let result = CycleSummary {
            kind: None,
            idle: Some("no queued findings, no enabled repos".into()),
            kept_retry_at: kept_retry_at(store, force_repo, false).await?,
            ..Default::default()
        };
        let _ = store
            .log_event("cycle", "idle: nothing to do", None, None)
            .await;
        return Ok(result);
    }

    let Some(mut candidate) = picked else {
        return Ok(CycleSummary {
            kind: None,
            idle: Some("no candidate".into()),
            ..Default::default()
        });
    };

    // Once the candidate is known, so only the hosts it needs are probed,
    // and before dispatch, so none of its work starts, fails or is
    // counted while its forge or provider cannot be reached (#95).
    //
    // An unreachable forge holds back only the work on its repos: the
    // cycle passes over them to the next candidate, so one repo on a forge
    // out of reach (a VPN-only GitLab, say) does not stop every other
    // repo's work. That is only when the provider answers: the forge is
    // probed first, so on a machine with no network at all it is the host
    // the gate reports, and passing over would only probe every other
    // forge in turn to be denied for the provider at the end. Any other
    // host the candidate needs (the provider) every worker needs, so that
    // one denies the cycle, as does running out of candidates. The denial
    // is the first candidate's. Each piece of work
    // passed over leaves a `deny` event naming it and the host it waits
    // for, so a repo whose forge stays out of reach is not skipped
    // silently while the cycle runs other work.
    let mut first_down: Option<(JobKind, String)> = None;
    let mut offline: Vec<i64> = Vec::new();
    let mut down_forges: Vec<String> = Vec::new();
    let mut provider_up: Option<bool> = None;
    let denied = loop {
        *place = Some(candidate.place());
        let repo = store.get_repo_by_id(candidate.repo_id()).await?;
        let forge = repo
            .as_ref()
            .and_then(|repo| crate::forge::web_host(&repo.url));
        let host = match forge.as_ref().filter(|f| down_forges.contains(f)) {
            Some(known) => Some(known.clone()),
            None => network_gate(store, cfg, backend, &candidate).await?,
        };
        let Some(host) = host else {
            break None;
        };
        let only_forge = forge.as_ref() == Some(&host)
            && if let Some(up) = provider_up {
                up
            } else {
                let up = backend
                    .first_unreachable(&backend.worker_hosts())
                    .await
                    .is_none();
                *provider_up.insert(up)
            };
        let kind = candidate.job_kind();
        let (kind, host) = first_down.get_or_insert((kind, host.clone())).clone();
        let next = if only_forge {
            if let Some(forge) = &forge
                && !down_forges.contains(forge)
            {
                down_forges.push(forge.clone());
            }
            let finding_id = match &candidate {
                Candidate::Finding { finding_id, .. } => Some(*finding_id),
                Candidate::Resume { plan, .. } => plan.finding_id,
                Candidate::Repo { .. } | Candidate::Pr { .. } => None,
            };
            let reason = format!(
                "offline: {} unreachable; passed over {} on {}",
                forge.as_deref().unwrap_or_default(),
                candidate.job_kind(),
                repo.as_ref().map_or("?", |r| r.name.as_str()),
            );
            let _ = store.log_event("deny", &reason, None, finding_id).await;
            offline.push(candidate.repo_id());
            pick_reachable(scope, cfg, force_repo, &offline).await?
        } else {
            None
        };
        match next {
            Some(next) => candidate = next,
            None => break Some(offline_denial(store, kind, None, None, host).await),
        }
    };

    // A worker that cannot get provider credentials (the auth gateway or
    // its broker is down) would fail at its first call, so the candidate
    // is held as a budget denial holds it: after the network gate, which
    // names the more basic cause, and before dispatch, so nothing starts
    // or is counted. A continuation that costs no tokens runs no worker:
    // the free fallback below still runs it.
    let denied = match denied {
        None => match backend.auth_unavailable().await {
            Some(why) => Some(auth_denial(store, candidate.job_kind(), None, None, why).await),
            None => None,
        },
        denied => denied,
    };

    // An error its runner did not count is counted as `cycle error`
    // ([`dispatch_counted`]), here and in the free fallback below. A
    // denial runs the free fallback, a credentials hold included.
    let mut result = match denied {
        Some(denied) => denied,
        None => dispatch_counted(scope, lane, cfg, backend, &candidate).await?,
    };

    // The pick was denied, by its budget or a host it needs: a kept
    // attempt that only publishes, which neither stops, runs instead of
    // the cycle ending ([`pick_free`]): the first whose own forge answers.
    // A free pick denied by its own forge is offered again first, found
    // down again, and passed over like any other.
    if result.denied.is_some() {
        let mut tried = Vec::new();
        while let Some(free) = pick_free(scope, cfg, force_repo, &tried).await? {
            if network_gate(store, cfg, backend, &free).await?.is_none() {
                *place = Some(free.place());
                result = dispatch_counted(scope, lane, cfg, backend, &free).await?;
                break;
            }
            // Only a finding's kept attempt is free; anything else ends the
            // search rather than being offered again.
            let Candidate::Resume { plan, .. } = &free else {
                break;
            };
            let Some(fid) = plan.finding_id else {
                break;
            };
            tried.push(fid);
        }
        // Work passed over for its unreachable forge, or a free retry
        // whose forge did not answer, waits only on the network: the lane
        // looks again when an offline cycle would, not after whatever the
        // denial that ended this cycle (a later pick's budget) asks.
        if result.denied.is_some() {
            let forge_down = !tried.is_empty() || !offline.is_empty();
            result.kept_retry_at = kept_retry_at(store, force_repo, forge_down).await?;
        }
    }

    // Build log line
    let mut parts: Vec<String> = Vec::new();
    if let Some(k) = result.kind {
        parts.push(format!("kind={k}"));
    }
    if let Some(v) = &result.repo {
        parts.push(format!("repo={v}"));
    }
    if let Some(v) = result.finding_id {
        parts.push(format!("finding={v}"));
    }
    if let Some(v) = result.job_id {
        parts.push(format!("job={v}"));
    }
    if let Some(v) = result.state {
        parts.push(format!("state={v}"));
    }
    if let Some(v) = &result.outcome {
        parts.push(format!("outcome={v}"));
    }
    if let Some(v) = &result.skipped {
        parts.push(format!("skipped={v}"));
    }
    if let Some(v) = &result.denied {
        parts.push(format!("denied={v}"));
    }
    if let Some(v) = &result.error {
        parts.push(format!("error={v}"));
    }
    let msg = parts.join(", ");
    let _ = store.log_event("cycle", &msg, None, None).await;
    Ok(result)
}

#[cfg(test)]
mod stop_pause_tests {
    use super::stop_paused;

    /// The documented schedule: 5 minutes, then three times as long after
    /// each further failure, at most 6 hours, each to the millisecond.
    #[test]
    fn a_stopped_repo_waits_longer_after_each_failure_up_to_six_hours() {
        for (streak, minutes) in [(1, 5), (2, 15), (3, 45), (4, 135), (5, 360), (50, 360)] {
            let (failed_at, pause) = (1_000_000, minutes * 60_000);
            assert!(
                stop_paused(streak, failed_at, failed_at + pause - 1),
                "failure {streak}: {minutes} minutes"
            );
            assert!(
                !stop_paused(streak, failed_at, failed_at + pause),
                "failure {streak}: no longer than {minutes} minutes"
            );
        }
    }
}

#[cfg(test)]
mod extract_pr_url_tests {
    use super::extract_pr_url;

    #[test]
    fn stops_at_the_last_digit_of_the_pr_number() {
        assert_eq!(
            extract_pr_url("already exists: https://github.com/o/r/pull/12."),
            Some("https://github.com/o/r/pull/12".to_owned())
        );
        assert_eq!(
            extract_pr_url("https://github.com/o/r/pull/12/files?x=1"),
            Some("https://github.com/o/r/pull/12".to_owned())
        );
    }

    #[test]
    fn needs_a_number_after_pull() {
        assert_eq!(extract_pr_url("https://github.com/o/r/pull/abc"), None);
        assert_eq!(extract_pr_url("https://github.com/o/r/pull/"), None);
        assert_eq!(
            extract_pr_url("https://github.com/o/r/pull/new https://github.com/o/r/pull/9"),
            Some("https://github.com/o/r/pull/9".to_owned()),
            "a word without a number does not end the search"
        );
    }

    #[test]
    fn only_https_words_count() {
        assert_eq!(extract_pr_url("http://github.com/o/r/pull/3"), None);
        assert_eq!(extract_pr_url("github.com/o/r/pull/3"), None);
        assert_eq!(extract_pr_url("no url here"), None);
    }

    #[test]
    fn first_match_wins() {
        assert_eq!(
            extract_pr_url("https://github.com/o/r/pull/1 https://github.com/o/r/pull/2"),
            Some("https://github.com/o/r/pull/1".to_owned())
        );
    }
}

#[cfg(test)]
mod create_failure_text_tests {
    use super::{CREATE_FAILURE_MAX, create_failure_text};

    /// A timed-out create keeps the timeout, which `run_cmd` puts on the
    /// first line, and the end of what the tool printed before it.
    #[test]
    fn keeps_the_first_line_and_the_end() {
        let err = format!(
            "glab mr create failed (rc=124): timeout after 300s\n{}\nlast words",
            "x".repeat(500)
        );
        let text = create_failure_text(&err);
        assert!(
            text.starts_with("glab mr create failed (rc=124): timeout after 300s … x"),
            "{text}"
        );
        assert!(text.ends_with("\nlast words"), "{text}");
        assert!(text.len() <= CREATE_FAILURE_MAX + " … ".len(), "{text}");
    }

    /// One long line of multi-byte text is cut on char boundaries at both
    /// ends, its head capped so the end still fits.
    #[test]
    fn cuts_a_long_first_line_on_char_boundaries() {
        // The leading byte puts every char boundary at an odd offset, so
        // the head's cap (150) lands inside a char.
        let err = format!("a{}END", "é".repeat(400));
        let text = create_failure_text(&err);
        // The head stops at the last char boundary below the cap, never
        // past it: 'a' and 74 'é' are 149 bytes.
        let head = format!("a{} … é", "é".repeat(74));
        assert!(text.starts_with(&head), "{text}");
        assert!(text.ends_with("END"), "{text}");
        assert!(text.len() <= CREATE_FAILURE_MAX + " … ".len(), "{text}");
    }

    #[test]
    fn keeps_a_short_error_whole() {
        let err =
            "gh pr create failed (rc=1): pull request create failed: GraphQL: Validation Failed";
        assert_eq!(create_failure_text(err), err);
    }
}

#[cfg(test)]
mod publish_retry_tests {
    use super::{forge, has_own_comment, iso_ms, publish_retry_wait};

    /// The wait before a refused publish is retried: ten minutes after
    /// the first refusal, doubling with each one after, never above two
    /// hours (WORK-MODEL.md §7).
    #[test]
    fn the_wait_doubles_from_ten_minutes_up_to_two_hours() {
        let minutes: Vec<i64> = (1..=7).map(|n| publish_retry_wait(n) / 60_000).collect();
        assert_eq!(minutes, [10, 20, 40, 80, 120, 120, 120]);
    }

    fn own(created_at: &str) -> forge::GhComment {
        forge::GhComment {
            body: format!("addressed\n\n{}", forge::OWN_MARK),
            created_at: created_at.to_owned(),
            voice: forge::Voice::Own,
            ..Default::default()
        }
    }

    /// A post the forge stamped up to two minutes before the local mark
    /// of the try that made it counts as that try's: the two clocks
    /// differ. One older than that is an earlier post.
    #[test]
    fn an_own_comment_counts_within_the_clock_skew_of_the_first_try() {
        let since = iso_ms("2026-01-01T00:10:00Z");
        let landed = |at: &str| {
            let view = forge::PrView {
                comments: vec![own(at)],
                ..Default::default()
            };
            has_own_comment(&view, "addressed", since)
        };
        assert!(landed("2026-01-01T00:10:30Z"), "after the mark");
        assert!(landed("2026-01-01T00:08:30Z"), "90 s before: skew");
        assert!(!landed("2026-01-01T00:07:30Z"), "150 s before: earlier");
    }
}

#[cfg(test)]
mod fix_failure_key_tests {
    use super::*;

    /// Two failures of one kind that differ only in what changes from one
    /// attempt to the next (commit ids, git's output) count under one
    /// key, so their streak reaches the hold; any other failure counts
    /// under its whole text.
    #[test]
    fn a_failure_naming_ids_counts_under_one_key() {
        let moved =
            |now: &str, bound: &str| format!("{}: HEAD is {now}, not {bound}", review::HEAD_MOVED);
        let unlisted = |said: &str| format!("{COMMITS_UNLISTED}: {said}");
        let (a, b) = (moved("1111", "2222"), moved("3333", "4444"));
        let (c, d) = (unlisted("fatal: one"), unlisted("fatal: two"));

        let lfs =
            |sha: &str| format!("{COMMITS_USE_LFS}: .gitattributes assigns filter=lfs at {sha}");
        let lfs_shas = (lfs("1111"), lfs("2222"));

        assert_eq!(fix_failure_key(&a), fix_failure_key(&b));
        assert_eq!(fix_failure_key(&c), fix_failure_key(&d));
        assert_eq!(fix_failure_key(&lfs_shas.0), fix_failure_key(&lfs_shas.1));
        assert_ne!(fix_failure_key(&a), fix_failure_key(&c));
        assert_eq!(fix_failure_key("no commits"), "no commits");
    }
}

#[cfg(test)]
mod repo_stop_key_tests {
    use super::RepoStopKey;

    /// Every key is in [`RepoStopKey::ALL`], which is what stops a repo and
    /// names a hold: the match below has no wildcard, so a new key does
    /// not compile until it is named here, and then fails until it is
    /// listed.
    #[test]
    fn every_key_is_listed() {
        let listed = |key: RepoStopKey| match key {
            RepoStopKey::UsesLfs
            | RepoStopKey::CloneFailed
            | RepoStopKey::OriginMismatch
            | RepoStopKey::CloneNotReset => RepoStopKey::ALL.contains(&key),
        };
        for key in [
            RepoStopKey::UsesLfs,
            RepoStopKey::CloneFailed,
            RepoStopKey::OriginMismatch,
            RepoStopKey::CloneNotReset,
        ] {
            assert!(listed(key), "{key:?}");
            assert_eq!(RepoStopKey::named(key.as_str()), Some(key));
        }
    }
}
