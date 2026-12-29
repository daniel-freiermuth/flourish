//! Daemon — UI server, usage prober, and the scheduler's two lanes, one
//! process. Port of server.py daemon/_`compute_sleep_s`/
//! _`usage_prober_loop`/_`describe_cycle`; the lockfile
//! (`_acquire_lockfile`) and the startup reconcile are [`crate::recovery`].
//!
//! The scheduler runs as two lanes side by side, each with its own part of
//! the startup proof ([`crate::recovery::Recovered::into_lanes`]):
//!
//! - The job lane runs cycles ([`crate::scheduler::run_cycle`]): pick the
//!   next work, run its job. Only it holds the
//!   [`JobAuthority`](crate::recovery::JobAuthority), so only it creates
//!   jobs and claims fixes, one cycle at a time.
//! - The admin lane runs its duties ([`ADMIN_DUTIES`]): PR sync, the PR
//!   reviews, reaping deleted repos, fetch-ahead, the Renovate dependency
//!   scans, the workspace sweep. Each is its own task on its own timer
//!   ([`spawn_admin_lane`]), so a slow one -- a Renovate scan, the fetch
//!   of a large repo, a backlog of review posts -- delays none of the
//!   others, and PR sync above all records a merge within its interval
//!   whatever else the lane is doing.
//!   Each run is its own task too ([`supervise_duty`]): a run that panics
//!   is logged and the duty runs again at its next tick. Only this lane
//!   holds the [`AdminAuthority`], which its duties take, so only it
//!   syncs PRs and runs them. None of its work spends tokens, so none of
//!   it waits for a job any more, and a pause, which stops new jobs, does
//!   not stop it.
//!
//! What the lanes and duties touch at once is guarded where it lives, not
//! by running them apart: a finding's status moves only by guarded
//! transitions, a PR's `pr_state` columns have one writer per group, a
//! clone changes only under its permit, and a tree a runner still uses is
//! leased. The lanes meet through the database: a duty that made work
//! wakes the job lane, which picks from what the duty recorded. Where the
//! database may be behind the forge, the engages it would pick from that
//! wait for a PR sync pass ([`EngageWaits`]): every engage until the first
//! pass since startup, and an engage that met a PR the forge has ended and
//! the database has not. The job lane itself never waits for the sync.
//!
//! For an Anthropic daemon, two more processes run beside the lanes: the
//! `omp auth-broker` and `omp auth-gateway` every worker reaches its
//! provider through, with a token of its own per run
//! ([`crate::backends::omp_scavenge::gateway`]). They are the daemon's
//! children ([`AuthServices`]): started, with an empty clients file,
//! before the first cycle, restarted when they exit, and stopped only
//! after the job lane has finished its last cycle, whose worker needs
//! them to the end.
//!
//! # Where the work queue is, and why there is no queue type
//!
//! There is no in-memory queue of work items, and no pool of workers that
//! drains one. The scheduler does without them for now; the end of this
//! section says when one becomes worth building. The queue is the
//! database: a work item is a finding × a kind, active while the finding
//! is in that kind's tier, with its streak, hold and checkpoint
//! (WORK-MODEL.md §6), or a repo's scan, due by its `last_*_at`. What to
//! do next is read from those rows each time:
//!
//! - The job lane's dispatcher is [`crate::scheduler::pick_next`], one
//!   priority ladder over every token-spending work item. One job runs at
//!   a time, and the types make it so: a cycle borrows the one
//!   `&mut JobAuthority`. That bound fits while tokens are the scarce
//!   resource; several workers need the changes listed below.
//! - Each admin duty reads its own due set (the `pr_open` findings, the
//!   flagged repos, the clones not fetched lately, the repos whose
//!   dependencies are due, the finished trees) at every run and works
//!   through it. A duty is its own worker; between runs it sleeps until
//!   its timer or its wake.
//! - The lanes hand work to each other through the same rows: a duty that
//!   made work wakes the job lane ([`DutyRun::made_work`]), which then
//!   picks it. When Renovate has no answer, the admin lane hands the
//!   repo's dependency scan to the job lane's AI scan as a row
//!   (`dep_scan_fallbacks`), not as a message.
//!
//! So the state survives a crash or a restart without a queue to rebuild,
//! and the guards that keep two writers apart (guarded transitions, one
//! running job per place, clone permits, tree leases) sit on those rows,
//! where every reader sees them.
//!
//! Two limits of the current design, and why they stand:
//!
//! - **A duty's pass is serial inside the duty.** The Renovate duty scans
//!   its due repos one after another, fetch-ahead fetches one clone after
//!   another. A slow scan delays only the scans after it. The duties do
//!   not wait for each other, and none of them waits for a job. (Before
//!   the duties were split, the whole admin lane was one serial pass with
//!   a 5-minute sleep, so a Renovate scan held up PR sync. That is the
//!   problem [`spawn_admin_lane`] fixes; do not reintroduce a shared
//!   pass.)
//! - **The job lane still does a job's preparation and wrap-up itself.**
//!   The fetch, the clone, the worktree, ingest, push and PR creation run
//!   inside its cycle, around the worker. They spend no tokens, but each
//!   has to finish before the next job starts. Fetch-ahead keeps the
//!   fetch short. Whether the rest is worth moving to the admin lane is
//!   to be measured first: the job lane reports each of these phases
//!   (`job_activity`, [`crate::types::JobPhase`]).
//!
//! A queue of typed work items with a pool of job workers becomes worth
//! building when either of these is wanted:
//!
//! - **Several job workers.** Then the budget's grant and its reservation
//!   must become one step, because today two workers could both pass the
//!   gate against the same headroom. Each chain also needs its own build
//!   cache, because the clone's shared `target/` serializes builds
//!   ([`crate::workspace::Workspace::build_cache`]). The UI needs every
//!   running job, not one. The database already refuses two running jobs
//!   on one place (migration 031), so two workers cannot corrupt state.
//!   They would only waste a pick.
//! - **Preparation and wrap-up off the job lane.** Then a job becomes
//!   three steps handed between the lanes: prepare, run, conclude. The
//!   hand-offs would have to be persisted, for example a fix ready to
//!   ship, so that a crash between steps loses nothing.

use std::future::Future;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use tokio::signal::unix::{Signal, SignalKind, signal};
use tokio::sync::{Notify, watch};
use tokio::task::JoinHandle;

use crate::activity::AdminStatus;
use crate::backend::Backend;
use crate::backends::omp_scavenge::LlmProvider;
use crate::backends::omp_scavenge::gateway::{AuthGateway, AuthServices};
use crate::config::Config;
use crate::domain::JobState;
use crate::recovery::AdminAuthority;
use crate::scheduler::{CycleSummary, DepScans, FetchAhead, SyncResult};
use crate::server::{AppState, router};
use crate::store::Store;
use crate::types::AdminTask;

const USAGE_PROBE_TICK_S: u64 = 60;
/// How long to let in-flight HTTP responses finish once the scheduler has
/// stopped. Bounded so a wedged client cannot keep the daemon alive past
/// the unit's `TimeoutStopSec`, which would turn a graceful stop into a
/// SIGKILL.
const UI_DRAIN: Duration = Duration::from_secs(5);
/// How long startup waits for the auth broker and gateway to answer
/// before the job lane starts; past it, the lane holds its work until
/// they do.
const AUTH_STARTUP: Duration = Duration::from_secs(15);
/// How often each admin duty runs when nothing wakes it sooner.
pub const ADMIN_INTERVAL: Duration = Duration::from_mins(5);
/// How long fetch-ahead leaves a clone alone after its last fetch,
/// whichever lane made it and whether it succeeded or not
/// ([`crate::scheduler::fetch_ahead`]).
pub const FETCH_AHEAD_MIN_AGE: Duration = Duration::from_mins(30);

/// The admin lane's duties, each its own task ([`spawn_admin_lane`]).
pub const ADMIN_DUTIES: [AdminTask; 6] = [
    AdminTask::PrSync,
    AdminTask::PrReviews,
    AdminTask::Reap,
    AdminTask::FetchAhead,
    AdminTask::DependencyScan,
    AdminTask::Sweep,
];

/// Install a signal handler now; `None` (logged) if the OS refuses.
fn install_signal(kind: SignalKind, name: &str) -> Option<Signal> {
    signal(kind)
        .inspect_err(|e| tracing::error!("cannot install {name} handler: {e}"))
        .ok()
}

/// Whether this process inherited SIGHUP as ignored (`nohup`): bit 0 of
/// `SigIgn` in `/proc/self/status`. Unreadable reads as not ignored.
fn sighup_ignored() -> bool {
    std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|status| {
            status
                .lines()
                .find_map(|l| l.strip_prefix("SigIgn:"))
                .and_then(|mask| u64::from_str_radix(mask.trim(), 16).ok())
        })
        .is_some_and(|mask| mask & 1 != 0)
}

/// The next delivery of `sig`; never, if its handler failed to install.
async fn next_signal(sig: Option<Signal>) {
    match sig {
        Some(mut sig) => {
            sig.recv().await;
        }
        None => std::future::pending().await,
    }
}

/// Release finished chains' trees, reclaim old workspaces and the
/// previous layout's leftovers, and, given `caches`, clear clones' build
/// caches over their cap (`workspace::sweep`). Safe beside a running job:
/// the sweep releases no tree a live job or a runner's lease keeps,
/// clears no cache of a repo a runner leases a tree of, and changes a
/// clone only under its permit. Best effort, since a failed run is
/// retried on the next.
async fn sweep_workspaces(
    admin: &AdminAuthority,
    work_root: &Path,
    caches: Option<crate::workspace::CacheCap<'_>>,
) {
    let swept = crate::workspace::sweep(admin, work_root, crate::util::now_ms(), caches).await;
    match swept {
        Ok(r) if r != crate::workspace::SweepReport::default() => {
            tracing::info!("workspace sweep: {r:?}");
        }
        Ok(_) => {}
        Err(e) => tracing::warn!("workspace sweep failed: {e}"),
    }
}

/// What one run of an admin duty did ([`admin_duty`]).
#[derive(Debug)]
pub enum DutyRun {
    /// The PR sync's counts; `None` when another sync pass was live.
    Synced(Option<SyncResult>),
    /// The PR reviews' refresh and posts: whether the refresh brought a
    /// review's next round forward ([`refresh_pr_reviews`]).
    Reviewed {
        due_sooner: bool,
    },
    /// How many deleted repos' directories were removed.
    Reaped(usize),
    Fetched(FetchAhead),
    Scanned(DepScans),
    Swept,
}

impl DutyRun {
    /// Whether this run gave the job lane work it did not have: a PR's end
    /// or flag ([`SyncResult::made_work`]), a review round due sooner than
    /// any before, or a repo whose AI dependency scan is now due.
    pub fn made_work(&self) -> bool {
        match self {
            Self::Synced(sync) => sync.as_ref().is_some_and(SyncResult::made_work),
            Self::Reviewed { due_sooner } => *due_sooner,
            Self::Scanned(scans) => scans.fallbacks > 0,
            Self::Reaped(_) | Self::Fetched(_) | Self::Swept => false,
        }
    }
}

/// Run admin duty `task` once, shown on the status page while it runs
/// (`status`). None of it creates a job; that takes the job lane's
/// authority, which this does not have.
///
/// Once `shutdown` is set, a sync and the PR reviews stop at the next PR,
/// fetch-ahead and the dependency scans at the next repo, and the sweep's
/// cache cap at the next clone: the daemon waits for every duty's run in
/// progress, and a run over many PRs or repos is many round trips, or
/// many clones' caches to measure and clear.
pub async fn admin_duty(
    admin: &AdminAuthority,
    cfg: &Config,
    notes_lock: &tokio::sync::Mutex<()>,
    status: &AdminStatus,
    task: AdminTask,
    shutdown: &watch::Receiver<bool>,
) -> DutyRun {
    let _shown = status.begin(task);
    match task {
        AdminTask::PrSync => DutyRun::Synced(sync_open_prs(admin, cfg, shutdown).await),
        AdminTask::PrReviews => DutyRun::Reviewed {
            due_sooner: refresh_pr_reviews(admin, cfg, shutdown).await,
        },
        AdminTask::Reap => DutyRun::Reaped(
            crate::server::reap_deleted_repos(admin, &cfg.work_root, notes_lock).await,
        ),
        AdminTask::FetchAhead => DutyRun::Fetched(
            crate::scheduler::fetch_ahead(admin, FETCH_AHEAD_MIN_AGE, shutdown).await,
        ),
        AdminTask::DependencyScan => {
            DutyRun::Scanned(crate::scheduler::dependency_scans(admin, cfg, shutdown).await)
        }
        AdminTask::Sweep => {
            let caches = crate::workspace::CacheCap {
                bytes: cfg.repo_cache_cap_bytes,
                shutdown,
            };
            sweep_workspaces(admin, &cfg.work_root, Some(caches)).await;
            DutyRun::Swept
        }
    }
}

/// [`crate::scheduler::sync_prs`], logged as a `prsync` event when it made
/// work for the job lane. Its failures are already events of their own,
/// one per PR (`sync #<id>: ...`).
async fn sync_open_prs(
    admin: &AdminAuthority,
    cfg: &Config,
    shutdown: &watch::Receiver<bool>,
) -> Option<SyncResult> {
    let Some(sync_pass) = admin.begin_pr_sync() else {
        // Only this duty syncs, one run at a time; refused all the same
        // rather than read a PR twice at once.
        tracing::warn!("PR sync skipped: another sync pass is running");
        return None;
    };
    let s = crate::scheduler::sync_prs(&sync_pass.until(shutdown.clone()), cfg).await;
    let line = format!(
        "prsync {}s/{}m/{}c/{}a/{}r/{}q/{}e",
        s.synced, s.merged, s.closed, s.attention, s.raised, s.requeued, s.errors
    );
    // `complete` is false only for a pass cut short by shutdown.
    tracing::debug!(complete = s.complete, "{line}");
    if s.made_work() {
        let _ = admin.store().log_event("prsync", &line, None, None).await;
    }
    Some(s)
}

/// The PR review duty: the refresh of every open PR review
/// ([`crate::scheduler::sync_pr_reviews`]), then the posting of every
/// approved review round ([`crate::scheduler::post_pr_reviews`]), which
/// reads the heads the refresh just recorded. Returns whether the refresh
/// brought a review's round forward (a new head, a new reply): work for
/// the job lane, which planned its sleep without it. Its failures are
/// already events of their own, one per PR (`pr_review <repo> #<n>: ...`).
///
/// Its own duty, never part of the PR sync: a sync pass is what held
/// engages wait for ([`EngageWaits`]), and the job lane is woken for a
/// PR's end once the sync's run returns ([`supervise_duty`]). Neither may
/// wait for review traffic, a forge read per open review and every
/// approved round's sends, reads, replies and resolves, which grows with
/// the reviews open.
async fn refresh_pr_reviews(
    admin: &AdminAuthority,
    cfg: &Config,
    shutdown: &watch::Receiver<bool>,
) -> bool {
    let stopping = || *shutdown.borrow();
    let before = review_due_times(admin.store()).await;
    crate::scheduler::sync_pr_reviews(admin.store(), cfg, stopping).await;
    let after = review_due_times(admin.store()).await;
    let due_sooner = after.iter().any(|&(id, due)| {
        let was = before.iter().find(|&&(b, _)| b == id).and_then(|&(_, d)| d);
        due.is_some_and(|due| was.is_none_or(|was| due < was))
    });
    crate::scheduler::post_pr_reviews(admin.store(), cfg, stopping).await;
    due_sooner
}

/// Each open PR review's id and when its next round is due
/// ([`crate::store::PrReviewRow::due_at`]); none when they cannot be read.
async fn review_due_times(store: &Store) -> Vec<(i64, Option<i64>)> {
    store.open_pr_reviews().await.map_or_else(
        |_| Vec::new(),
        |reviews| reviews.iter().map(|r| (r.id, r.due_at())).collect(),
    )
}

/// The PR sync passes the admin lane has begun and finished, so the job
/// lane can tell when the forge's state of every open PR has been
/// recorded since a given moment ([`EngageWaits`]): since startup, when
/// the database may be hours behind the forge, and since a cycle that
/// found a PR already ended there ([`CycleSummary::awaits_pr_sync`]).
/// Picked from a `pr_open` row the sync has not yet caught up with, an
/// engage would only find the PR ended and pick again.
#[derive(Clone, Default)]
pub struct PrSyncPasses(Arc<watch::Sender<SyncCount>>);

/// What the PR sync duty's passes have done so far. Its runs are one
/// after another, so pass `n` is the `n`th begun.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SyncCount {
    /// Passes begun.
    pub begun: u64,
    /// Passes finished, complete or not.
    pub finished: u64,
    /// The number of the last pass that finished having read every open
    /// PR ([`SyncResult::complete`]); 0 while none has.
    pub last_complete: u64,
}

impl SyncCount {
    /// Whether a pass begun after `begun` passes had begun has finished
    /// having read every open PR.
    pub const fn complete_since(&self, begun: u64) -> bool {
        self.last_complete > begun
    }
}

/// A PR sync pass in progress: counted finished when dropped, so a pass
/// that panics is counted too. Complete only once [`Self::completed`]
/// says so; a pass that panicked or stopped for shutdown before reading
/// every PR is not.
struct SyncPassCount<'a> {
    passes: &'a PrSyncPasses,
    number: u64,
    complete: bool,
}

impl SyncPassCount<'_> {
    /// Record what the pass's run returned.
    fn completed(&mut self, run: &DutyRun) {
        self.complete = matches!(run, DutyRun::Synced(Some(s)) if s.complete);
    }
}

impl Drop for SyncPassCount<'_> {
    fn drop(&mut self) {
        let (number, complete) = (self.number, self.complete);
        self.passes.0.send_modify(|c| {
            c.finished += 1;
            if complete {
                c.last_complete = c.last_complete.max(number);
            }
        });
    }
}

impl PrSyncPasses {
    fn begin(&self) -> SyncPassCount<'_> {
        let mut number = 0;
        self.0.send_modify(|c| {
            c.begun += 1;
            number = c.begun;
        });
        SyncPassCount {
            passes: self,
            number,
            complete: false,
        }
    }

    /// The counts now.
    pub fn now(&self) -> SyncCount {
        *self.0.borrow()
    }

    /// Wait until more than `seen` passes have finished, however they
    /// ended.
    pub async fn finished_after(&self, seen: u64) {
        let mut counts = self.0.subscribe();
        let _ = counts.wait_for(|c| c.finished > seen).await;
    }
}

/// The engages the job lane holds back until the PR sync has caught up
/// with the forge ([`crate::scheduler::EngageHoldback`]), and the cycles
/// that found an ended PR, each waiting for a complete pass begun after it.
///
/// Only the engage waits. The job lane goes on picking every other tier,
/// so a slow forge delays no hunt, fix or harvest: the sync is the admin
/// lane's, and nothing but an engage picks work from a PR state the sync
/// has yet to record.
#[derive(Default)]
pub struct EngageWaits {
    /// Each cycle that found its engage's PR ended on the forge, with the
    /// number of passes begun when it ended.
    ended: Vec<(CycleSummary, u64)>,
}

impl EngageWaits {
    /// Record a cycle that found its engage's PR ended on the forge
    /// ([`CycleSummary::awaits_pr_sync`]); others are ignored. Its engage is
    /// held back until a complete pass begun after now: a pass already
    /// running may have read the PR before it ended.
    pub fn ended(&mut self, summary: &CycleSummary, passes: &PrSyncPasses) {
        if summary.awaits_pr_sync && summary.finding_id.is_some() {
            self.ended.push((summary.clone(), passes.now().begun));
        }
    }

    /// Whether any engage waits for a PR sync pass.
    pub fn waiting(&self, passes: &PrSyncPasses) -> bool {
        !self.ended.is_empty() || passes.now().finished == 0
    }

    /// Before a cycle: the engages it may not pick, and the cycles whose
    /// wait a complete pass has ended since, for the job lane to count
    /// ([`crate::scheduler::count_unrecorded_pr_end`]). Every engage is held
    /// back until a first pass has finished since startup, complete or
    /// not: a sync that cannot list its PRs must not stop every engage for
    /// good, and an engage still checks its PR on the forge before its job.
    /// An engage that found its PR ended waits for a complete pass, which
    /// is what tells whether the sync could record the end.
    pub fn settle(
        &mut self,
        passes: &PrSyncPasses,
    ) -> (crate::scheduler::EngageHoldback, Vec<CycleSummary>) {
        let now = passes.now();
        let (done, waiting): (Vec<_>, Vec<_>) = std::mem::take(&mut self.ended)
            .into_iter()
            .partition(|(_, begun)| now.complete_since(*begun));
        self.ended = waiting;
        let holdback = crate::scheduler::EngageHoldback {
            all: now.finished == 0,
            findings: self
                .ended
                .iter()
                .filter_map(|(s, _)| s.finding_id)
                .collect(),
        };
        (holdback, done.into_iter().map(|(s, _)| s).collect())
    }
}

/// What the admin lane's duties share.
pub struct AdminLane {
    pub admin: AdminAuthority,
    pub cfg: Config,
    pub notes_lock: Arc<tokio::sync::Mutex<()>>,
    pub status: AdminStatus,
    /// The PR sync duty's wake (`SchedulerHandle::pr_sync_wake`): a
    /// trigger.
    pub pr_sync_wake: Arc<Notify>,
    /// The PR review duty's wake (`SchedulerHandle::pr_review_wake`): a
    /// round approved for posting, or a trigger.
    pub pr_review_wake: Arc<Notify>,
    /// The reaper duty's wake (`SchedulerHandle::reap_wake`): a repo was
    /// deleted.
    pub reap_wake: Arc<Notify>,
    /// Counts the PR sync duty's passes, for the job lane to wait on.
    pub pr_sync_passes: PrSyncPasses,
    /// The job lane's wake: rung when a duty's run made work for it.
    pub job_wake: Arc<Notify>,
}

/// Start every admin duty ([`ADMIN_DUTIES`]) as its own task, each run
/// every [`ADMIN_INTERVAL`] ([`supervise_duty`]); PR sync also whenever
/// `pr_sync_wake` is notified, the PR reviews whenever `pr_review_wake`
/// is, the reaper whenever `reap_wake` is. Pausing
/// the scheduler does not stop them: a
/// pause stops new jobs, which spend tokens, while these spend none, and a
/// paused daemon still records merges, closes and review comments, posts
/// approved reviews and sweeps finished trees. The tasks end at shutdown,
/// once their run in progress has ([`admin_duty`]).
///
/// One task per duty, never one shared pass: a pass ran PR sync, reaping,
/// fetch-ahead, the Renovate scans and the sweep in turn, so a merge or a
/// review comment waited for every Renovate scan due. The PR reviews are
/// apart from the PR sync for the same reason: the engages held for a
/// sync pass would wait for every review read and post. See the module
/// docs for why the lanes have no queue type.
pub fn spawn_admin_lane(lane: AdminLane, shutdown: &watch::Receiver<bool>) -> Vec<JoinHandle<()>> {
    let lane = Arc::new(lane);
    ADMIN_DUTIES
        .into_iter()
        .map(|task| {
            let timer = DutyTimer {
                interval: ADMIN_INTERVAL,
                wake: match task {
                    AdminTask::PrSync => Some(Arc::clone(&lane.pr_sync_wake)),
                    AdminTask::PrReviews => Some(Arc::clone(&lane.pr_review_wake)),
                    AdminTask::Reap => Some(Arc::clone(&lane.reap_wake)),
                    _ => None,
                },
            };
            let run = {
                let (lane, shutdown) = (Arc::clone(&lane), shutdown.clone());
                move || {
                    let (lane, shutdown) = (Arc::clone(&lane), shutdown.clone());
                    async move {
                        let mut pass =
                            (task == AdminTask::PrSync).then(|| lane.pr_sync_passes.begin());
                        let run = admin_duty(
                            &lane.admin,
                            &lane.cfg,
                            &lane.notes_lock,
                            &lane.status,
                            task,
                            &shutdown,
                        )
                        .await;
                        if let Some(pass) = &mut pass {
                            pass.completed(&run);
                        }
                        run
                    }
                }
            };
            tokio::spawn(supervise_duty(
                Store::clone(lane.admin.store()),
                task,
                timer,
                Arc::clone(&lane.job_wake),
                shutdown.clone(),
                run,
            ))
        })
        .collect()
}

/// When an admin duty runs: every `interval`, and at once when `wake` is
/// notified.
pub struct DutyTimer {
    pub interval: Duration,
    pub wake: Option<Arc<Notify>>,
}

/// Run admin duty `task` by `run` until shutdown: once now, then on every
/// tick of `timer`, waking `job_wake` after a run that made work for the
/// job lane.
///
/// Each run is a task of its own, so a run that panics ends that run
/// only: it is logged as an `error` event, and the duty runs again at its
/// next tick. Run inline, one panic would end the duty for good while the
/// job lane went on, with nothing on the status page to say so -- no PR
/// sync, no merge recorded, no tree swept until a restart.
pub async fn supervise_duty<F, Fut>(
    store: Store,
    task: AdminTask,
    timer: DutyTimer,
    job_wake: Arc<Notify>,
    mut shutdown: watch::Receiver<bool>,
    run: F,
) where
    F: Fn() -> Fut,
    Fut: Future<Output = DutyRun> + Send + 'static,
{
    // Each run is a unit of work of its own: what it starts is ended with
    // whatever it left when the run ends (`crate::child`).
    let label = format!("admin-{task:?}").to_lowercase();
    while !*shutdown.borrow() {
        match tokio::spawn(crate::child::in_unit(&label, run())).await {
            Ok(done) => {
                if done.made_work() {
                    job_wake.notify_one();
                }
            }
            Err(e) => {
                let message = format!(
                    "admin duty {task:?} failed: {e}; it runs again in {}s",
                    timer.interval.as_secs()
                );
                tracing::error!("{message}");
                let _ = store.log_event("error", &message, None, None).await;
            }
        }
        let woken = async {
            match &timer.wake {
                Some(wake) => wake.notified().await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            () = tokio::time::sleep(timer.interval) => {},
            () = woken => {},
            _ = shutdown.changed() => {},
        }
    }
}

/// Put the git directory of every clone of the daemon's own on disk back
/// to what hunter makes it (`workspace::quiet_clones`). Startup only,
/// before the first job; best effort per clone.
async fn quiet_clones(store: &Store) {
    let quieted = store
        .lane(async |lane| crate::workspace::quiet_clones(lane).await)
        .await
        .map_err(anyhow::Error::from)
        .and_then(|r| r.map_err(anyhow::Error::from));
    if let Err(e) = quieted {
        tracing::warn!("resetting the clones' git directories failed: {e}");
    }
}

/// (`state_label`, detail) for `scheduler_state` (`server._describe_cycle`).
pub fn describe_cycle(summary: &CycleSummary) -> (String, String) {
    use std::fmt::Write;
    if let Some(e) = summary.error.as_deref() {
        return ("error".into(), e.chars().take(200).collect());
    }
    if let Some(v) = summary.idle.as_deref() {
        return ("idle".into(), v.to_owned());
    }
    if let Some(v) = summary.skipped.as_deref() {
        return ("idle".into(), v.to_owned());
    }
    // Before `denied`, which it also sets: offline is its own state, so
    // the status page can say which host is missing rather than "denied".
    if let Some(host) = summary.unreachable.as_deref() {
        return ("offline".into(), format!("{host} unreachable"));
    }
    if let Some(d) = summary.denied.as_deref() {
        return ("denied".into(), format!("last: {d}"));
    }
    let state = summary.state;
    let kind = summary.kind.map_or("", super::domain::JobKind::as_str);
    if matches!(
        state,
        Some(JobState::Done | JobState::Killed | JobState::Failed | JobState::Suspended)
    ) && !kind.is_empty()
    {
        let target = if let Some(fid) = summary.finding_id {
            format!("#{fid}")
        } else if let Some(repo) = summary.repo.as_deref() {
            format!("({repo})")
        } else {
            "(?)".into()
        };
        let outcome = summary.outcome.as_deref();
        let mut bits = format!("{kind} {target}");
        if let Some(o) = outcome {
            let _ = write!(bits, " -> {o}");
        } else if !matches!(state, Some(JobState::Done)) {
            let _ = write!(
                bits,
                " {}",
                state.map_or("", super::domain::JobState::as_str)
            );
        }
        return ("idle".into(), format!("last: {bits}"));
    }
    ("idle".into(), "cycle produced no actionable outcome".into())
}

/// The (`state_label`, detail) a cycle leaves in `scheduler_state`:
/// [`describe_cycle`]'s, but an idle cycle right after one that ran a job
/// (`last_job`, the detail that job's cycle left) keeps naming that job.
/// After a job the lane goes straight back to the pick
/// ([`compute_sleep_s`]), and the idle cycle that finds nothing would
/// otherwise wipe what the job did from the status page at once; the next
/// idle cycle shows idle alone, as one after a sleep always did.
pub fn cycle_state(summary: &CycleSummary, last_job: &mut Option<String>) -> (String, String) {
    let (label, detail) = describe_cycle(summary);
    let ran_job = matches!(
        summary.state,
        Some(JobState::Done | JobState::Killed | JobState::Failed | JobState::Suspended)
    );
    let job = last_job.take();
    if ran_job {
        *last_job = Some(detail.clone());
    }
    match job {
        Some(job) if summary.idle.is_some() => (label, format!("{detail}; {job}")),
        _ => (label, detail),
    }
}

/// How long the daemon should sleep after a cycle (`server._compute_sleep_s`).
///
/// After a cycle that ran a job the next starts at once, whatever is
/// queued: the cycle's pick is the single place that decides what is due,
/// and asking it here as well would duplicate that decision. If it finds
/// nothing, that idle cycle sleeps through the branches below, so a job
/// costs at most one extra cycle before any sleep and cannot spin.
pub async fn compute_sleep_s(store: &Store, summary: &CycleSummary) -> f64 {
    let sleep_s = if summary.error.is_some() {
        5.0 * 60.0
    } else if matches!(
        summary.state,
        Some(JobState::Done | JobState::Killed | JobState::Failed | JobState::Suspended)
    ) {
        0.0
    } else if summary.denied.is_some() {
        // A denial with no informed estimate backs off 30 minutes.
        summary
            .retry_at
            .filter(|&at| at > 0)
            .map_or(30.0 * 60.0, sleep_until)
    } else if summary.skipped.is_some() {
        // The pick did no work: it was stale (the finding left `queued` or
        // `rechecking`, its repo was deleted) or had nothing to do (a hunt
        // with no new commits). Every skip changes what the next pick sees,
        // so start the next cycle now instead of idling a slot away.
        0.0
    } else {
        15.0 * 60.0
    };
    // A kept attempt's free retry that a denied or idle cycle could not
    // run yet wakes the lane when it can ([`CycleSummary::kept_retry_at`]).
    let mut sleep_s = summary
        .kept_retry_at
        .map_or(sleep_s, |at| sleep_s.min(sleep_until(at)));
    // A budget denial keeps its backoff, which only the budget can lift.
    if summary.denied.is_some() {
        return sleep_s;
    }
    // While a PR is open, never sleep past the admin lane's interval. The
    // admin lane wakes this one when a sync makes new work, but not for
    // work that was already there: an engage whose last attempt failed and
    // is due a retry, or a PR still flagged from an earlier pass.
    if has_open_pr(store).await {
        sleep_s = sleep_s.min(ADMIN_INTERVAL.as_secs_f64());
    }
    // Nor past the moment a PR review becomes due by the clock alone (a
    // watched head settling, a reply going quiet): nothing else wakes this
    // lane then. One due already is the pick's, which just passed it by.
    let now = crate::util::now_ms();
    if let Ok(Some(due)) = store.next_pr_review_due_at(now).await {
        sleep_s = sleep_s.min((due - now) as f64 / 1000.0);
    }
    sleep_s
}

/// The sleep that wakes the lane 30 s after `at_ms`, epoch ms: at least a
/// minute, at most an hour.
fn sleep_until(at_ms: i64) -> f64 {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64();
    (at_ms as f64 / 1000.0 - now + 30.0).clamp(60.0, 3600.0)
}

/// Whether any finding has an open PR; `false` when that cannot be read,
/// which only leaves the sleep as it was.
async fn has_open_pr(store: &Store) -> bool {
    store
        .list_findings(&crate::store::FindingFilter {
            status: Some(crate::domain::FindingStatus::PrOpen),
            ..crate::store::FindingFilter::default()
        })
        .await
        .is_ok_and(|open| !open.is_empty())
}

/// When a loop that sleeps `sleep_s` from `now_ms` wakes, in epoch ms:
/// the `next_wake_at` the status page counts down to.
pub fn next_wake_ms(now_ms: i64, sleep_s: f64) -> i64 {
    now_ms + (sleep_s * 1000.0) as i64
}

/// Run the daemon: axum serve, usage prober, the job lane and the admin
/// lane.
#[allow(
    clippy::too_many_lines,
    reason = "process entry point: every line is wiring (lockfile, store, \
              router, listener, prober, shutdown) whose order is the \
              startup contract"
)]
pub async fn run_daemon(cfg: Config) -> anyhow::Result<()> {
    // Sandboxed workers have no omp login of their own (`crate::sandbox`)
    // and reach their provider only through the daemon's auth gateway,
    // which today serves Anthropic alone. Refused before anything starts,
    // rather than run workers that cannot authenticate.
    anyhow::ensure!(
        cfg.llm_provider == LlmProvider::Anthropic,
        "backend.llmProvider {:?} is not supported yet: hunter runs every worker in a \
         sandbox without your omp login, and sandboxed workers reach their provider only \
         through hunter's auth gateway, which serves anthropic so far (other providers \
         follow in the next release). Use \"anthropic\", or stay on the previous hunter",
        cfg.llm_provider.name()
    );
    // The lock first, then the store under it: the daemon's startup
    // token comes only with the lock, and the store holds the lock until
    // its last clone is gone. A second daemon on this work root stops
    // here, before it so much as looks at this one's cgroups.
    let lock = crate::recovery::DaemonLock::acquire(&cfg.work_root, &cfg.db_path)?;
    // One shutdown source for the whole daemon, latched: a signal future
    // built inside the loop's select! cannot replay a delivery that
    // predates it, so a signal arriving while the cycle body ran would be
    // dropped on the floor; latching it here means the next wait observes
    // it. SIGTERM (systemctl stop), SIGINT and SIGHUP all stop the daemon,
    // matching the single stop event in server.py. SIGHUP is the closing
    // of the terminal a hand-run daemon was started from. One the daemon
    // inherited as ignored (`nohup`) stays ignored: whoever started it so
    // wants it to outlive the hangup.
    //
    // Installed here, right after the lock and before the daemon starts
    // any process, and synchronously, not inside the task (which may not
    // have run yet): until a handler is installed, each of these signals
    // keeps its default action and kills the daemon outright, leaving
    // every child it started running (`ctrl_c()` is no substitute: it
    // installs only when first polled). A stop during startup is latched
    // like any other: the startup's own steps finish (the wait for the
    // auth gateway is cut short), no lane starts work, and the daemon
    // stops the way it always does.
    let sigterm = install_signal(SignalKind::terminate(), "SIGTERM");
    let sigint = install_signal(SignalKind::interrupt(), "SIGINT");
    let sighup = if sighup_ignored() {
        None
    } else {
        install_signal(SignalKind::hangup(), "SIGHUP")
    };
    let (shutdown_tx, mut shutdown_rx) = tokio::sync::watch::channel(false);
    let signal_handle = tokio::spawn(async move {
        let name = tokio::select! {
            () = next_signal(sigint) => "SIGINT",
            () = next_signal(sigterm) => "SIGTERM",
            () = next_signal(sighup) => "SIGHUP",
        };
        tracing::info!("received {name}: finishing the lanes' current work, then stopping");
        shutdown_tx.send_replace(true);
        // Hold the sender forever: dropping it would make `changed()`
        // resolve instantly with an error on every iteration, spinning
        // the scheduler loop.
        std::future::pending::<()>().await;
    });
    let (store, unreconciled) = Store::connect_exclusive(lock).await?;
    let store = Arc::new(store.with_work_root(&cfg.work_root));
    // No git of the daemon's in a clone before its git directory is reset
    // (`quiet_clones`, below), whatever step runs first.
    crate::clones::await_resets(&cfg.work_root.join("repos"));
    // Every process the daemon starts runs in a cgroup of its own, below
    // the one the daemon runs in, inside the cgroup of its unit of work
    // (`crate::child`): that is what keeps any of them from outliving it.
    // Without a cgroup it may manage, or with a process of an earlier run
    // still in one (here, or where the daemon last ran for this work
    // root), the daemon does not start: nothing of it has run yet. The
    // claim, dropped on every way out of here before the store (and with
    // it the lock), ends whatever is left in the daemon's cgroups once
    // its work is done.
    let _claimed = crate::child::start(&cfg.work_root)?;
    // Git run through ssh by anything the daemon starts shares no ssh
    // connection (`child::install_ssh_wrapper`).
    crate::child::install_ssh_wrapper(&cfg.work_root);
    // Every worker runs in a bwrap sandbox (`crate::sandbox`): without one
    // that works here, the daemon does not start rather than run workers
    // that exit at once.
    crate::sandbox::check(
        &cfg.root,
        &cfg.work_root,
        &cfg.private_paths(),
        &cfg.omp_bin,
        &cfg.sandbox_extra_paths,
    )?;
    // A tool in a `PATH` directory the sandbox does not show is missing in
    // every worker: said once, here, rather than by every failing job.
    let private = cfg.private_paths();
    for (dir, why) in crate::sandbox::unshown_path_entries(&cfg.work_root, &private) {
        tracing::warn!(
            "PATH entry {} is not shown to workers: {why}",
            dir.display()
        );
    }
    for (dir, why) in
        crate::sandbox::unshown_caches(&cfg.work_root, &private, &cfg.sandbox_extra_paths)
    {
        tracing::warn!("{} is not shown to workers: {why}", dir.display());
    }
    for (exe, target, add) in
        crate::sandbox::unshown_path_executables(&cfg.work_root, &private, &cfg.sandbox_extra_paths)
    {
        let hint = add.map_or_else(String::new, |dir| {
            format!("; add {} to sandbox.extraPaths to show it", dir.display())
        });
        tracing::warn!(
            "{} on PATH is not usable in workers: it resolves to {}, which they do not see{hint}",
            exe.display(),
            target.display()
        );
    }
    for model in cfg.short_model_names() {
        tracing::warn!(
            "model {model:?} looks like a short name: workers resolve it without the \
             operator's omp state and may pick an older model; name the exact model \
             (e.g. anthropic/claude-opus-5-5)"
        );
    }
    // Before anything else reads the job table: every `running` row and
    // every `fixing` claim is the dead prior process's, and no worker of
    // it runs (`child::start`). The lanes need the `Recovered` the token
    // becomes, so this runs exactly once and before any job exists. The
    // sweep below then releases the trees of the chains this ended.
    let (recovered, settled) =
        crate::recovery::reconcile_and_log(unreconciled, &cfg.work_root).await?;
    tracing::info!("startup reconcile: {settled:?}");
    let (mut jobs, admin) = recovered.into_lanes();
    // One mutex for the whole process, shared by the HTTP handlers and
    // the reaper passes below: it exists to keep a note append from
    // recreating a file that reclamation is removing, which only works
    // if both sides take the same lock.
    let repo_notes = Arc::new(tokio::sync::Mutex::new(()));
    // Finish any deletion interrupted by a crash or a locked directory.
    // A flagged repo is already invisible, but its row is what records
    // that `repos/repo-<id>` is still on disk, so it may only be dropped
    // once those files are gone -- which is what this does.
    // Before any git in a clone: the notes' migration asks git whether a
    // clone tracks its `NOTES.md`.
    quiet_clones(&store).await;
    crate::server::migrate_repo_notes(&cfg.work_root);
    let reaped = crate::server::reap_deleted_repos(&admin, &cfg.work_root, &repo_notes).await;
    if reaped > 0 {
        tracing::info!("reclaimed {reaped} repo director(ies) left by earlier deletions");
    }
    // Without the cache cap: measuring every clone and clearing tens of
    // gigabytes would hold up the start, and the admin lane's own sweep
    // runs it beside the lanes once they are up (`workspace::sweep` f).
    sweep_workspaces(&admin, &cfg.work_root, None).await;
    anyhow::ensure!(
        cfg.backend_type == "omp-scavenge",
        "unknown backend_type: {:?}",
        cfg.backend_type
    );
    // Workers reach their provider through the daemon's auth gateway, one
    // token per run (`backends::omp_scavenge::gateway`). Anthropic only:
    // the other providers have no gateway route yet and are refused at
    // the top of this function. Started before the first cycle and stopped
    // after the job lane's last one, so no worker outlives its gateway.
    let (auth_gateway, auth_services) = match cfg.llm_provider {
        LlmProvider::Anthropic => {
            let gateway = Arc::new(AuthGateway::new(&cfg));
            let (services, health) = {
                let (cfg, gateway) = (cfg.clone(), gateway.clone());
                let stopping = shutdown_rx.clone();
                crate::child::spawn_blocking(move || {
                    let services = AuthServices::start(&cfg, &gateway)?;
                    let health = gateway.await_healthy(AUTH_STARTUP, || *stopping.borrow());
                    anyhow::Ok((services, health))
                })
                .await??
            };
            match health {
                None => tracing::info!("auth broker and gateway up"),
                // Not fatal: the scheduler holds work until they answer.
                Some(why) => tracing::warn!("{why}; jobs wait until it answers"),
            }
            (Some(gateway), Some(services))
        }
        LlmProvider::OpenAiCodex | LlmProvider::GitHubCopilot => (None, None),
    };
    // The overdrive flag is the handle's, shared with the backend wrapper
    // that reads it on every decision.
    let scheduler = crate::server::SchedulerHandle::default();
    jobs.report_to(scheduler.job.clone());
    let provider_backend: Arc<dyn Backend> =
        Arc::new(crate::backends::omp_scavenge::OmpScavengeBackend {
            cfg: cfg.clone(),
            ledger: store.clone() as Arc<dyn crate::backend::SpendLedger>,
            agent_db: crate::backends::omp_scavenge::default_agent_db(),
            prober: Arc::new(crate::backend::CmdProber),
            gateway: auth_gateway,
        });
    let backend: Arc<dyn Backend> = Arc::new(crate::backend::OverdriveBackend::new(
        provider_backend,
        scheduler.overdrive.clone(),
    ));

    let cycle_running = scheduler.running.clone();
    let scheduler_paused = scheduler.paused.clone();
    let wake = scheduler.wake.clone();

    let state = AppState {
        store: store.clone(),
        config: Arc::new(cfg.clone()),
        backend: backend.clone(),
        repo_notes: repo_notes.clone(),
        scheduler: scheduler.clone(),
    };

    // Loopback unless `serve.host` opts in to more. Widening the listener
    // does not widen who is served: the `Host` check still admits only
    // loopback names and `serve.allowedHosts` (`server::host_guard`).
    let addr = std::net::SocketAddr::new(cfg.serve_host, cfg.serve_port);
    let listener = tokio::net::TcpListener::bind(addr).await?;
    tracing::info!("daemon started: ui http://{addr}/ -- job and admin lanes live");

    // UI server task, stopped by its own handle rather than by the
    // signal. A private `ctrl_c()` made the two halves answer the same
    // signal differently — SIGINT stopped the HTTP server at once while
    // the scheduler ran on for the rest of the cycle (up to the fix cap,
    // 45 minutes), leaving a live process serving nothing. Waiting on
    // the shared shutdown latch instead does not fix that: the latch is
    // set when the signal arrives, so the UI still stops immediately and
    // the process spends the rest of the cycle refusing HTTP.
    //
    // The operator wants the opposite — a stopping daemon that still
    // answers "what is it doing?" until it has actually stopped. So this
    // is notified after both scheduler lanes exit, and nothing else
    // resolves it.
    let ui_stop = Arc::new(Notify::new());
    let ui_stop_rx = ui_stop.clone();
    let ui_handle = tokio::spawn(async move {
        let _ = axum::serve(listener, router(state))
            .with_graceful_shutdown(async move { ui_stop_rx.notified().await })
            .await;
    });

    // Usage prober task
    let prober_backend = backend.clone();
    let prober_handle = tokio::spawn(async move {
        // Immediate probe on startup (Python does keep_fresh() first, then sleeps)
        match prober_backend.keep_fresh().await {
            Ok(true) => tracing::debug!("usage probe: startup refresh"),
            Ok(false) => {}
            Err(e) => tracing::warn!("usage probe startup error: {e}"),
        }
        loop {
            tokio::time::sleep(std::time::Duration::from_secs(USAGE_PROBE_TICK_S)).await;
            match prober_backend.keep_fresh().await {
                Ok(true) => tracing::debug!("usage probe: refreshed"),
                Ok(false) => {}
                Err(e) => tracing::warn!("usage probe error: {e}"),
            }
        }
    });

    // Admin lane: its duties, each its own task, beside the job lane below.
    let pr_sync_passes = PrSyncPasses::default();
    let admin_duties = spawn_admin_lane(
        AdminLane {
            admin,
            cfg: cfg.clone(),
            notes_lock: repo_notes.clone(),
            status: scheduler.admin.clone(),
            pr_sync_wake: scheduler.pr_sync_wake.clone(),
            pr_review_wake: scheduler.pr_review_wake.clone(),
            reap_wake: scheduler.reap_wake.clone(),
            pr_sync_passes: pr_sync_passes.clone(),
            job_wake: wake.clone(),
        },
        &shutdown_rx,
    );

    // Job lane. It never waits for the PR sync: only the engages whose PR
    // the sync has not caught up with wait, held back from the pick
    // ([`EngageWaits`]), and the lane goes on with every other tier.
    let mut engage_waits = EngageWaits::default();
    // A cycle finishes the worker run it is in at shutdown; one that would
    // start another (a fix's pre-PR review) stops instead, so the unit's
    // stop timeout only ever has to cover one run.
    jobs.stop_on(shutdown_rx.clone());
    let mut stop = *shutdown_rx.borrow();
    // What the last cycle that ran a job left in `scheduler_state`
    // ([`cycle_state`]).
    let mut last_job: Option<String> = None;
    while !stop {
        // Not atomic with the `cycle_running.store(true)` below, on
        // purpose. A pause stored between the two (a window of a few
        // instructions, no await in it) lets one cycle start after the
        // handler has answered `{"paused": true}`. That outcome looks
        // exactly like a pause arriving just after the cycle started,
        // which the feature already allows: a running cycle always
        // finishes, and the summary shows paused with the cycle still
        // running. A lock shared with the handler would close a window
        // nobody can see.
        if scheduler_paused.load(Ordering::SeqCst) {
            let _ = store
                .set_scheduler_state("paused", "scheduler paused by operator", None)
                .await;
            // The shared shutdown latch, not a private `ctrl_c()`: that saw
            // only SIGINT, so `systemctl stop` (SIGTERM) on a paused daemon
            // went unanswered until systemd's stop timeout killed it.
            tokio::select! {
                () = wake.notified() => {},
                _ = shutdown_rx.changed() => {},
            }
            stop = *shutdown_rx.borrow();
            continue;
        }

        // What the cycle may not pick, and the ended PRs a complete pass
        // has looked at since: a pass that read every open PR and still
        // could not record an end counts against that engage, so a sync
        // that keeps failing on one PR holds the engage for the operator.
        let (holdback, looked_at) = engage_waits.settle(&pr_sync_passes);
        for summary in &looked_at {
            crate::scheduler::count_unrecorded_pr_end(&jobs.scope(), summary).await;
        }
        jobs.hold_back_engages(holdback);
        let passes_seen = pr_sync_passes.now().finished;

        cycle_running.store(true, Ordering::SeqCst);
        let summary = crate::scheduler::run_cycle(&mut jobs, &cfg, &*backend, None).await;
        cycle_running.store(false, Ordering::SeqCst);

        // The cycle met a PR the forge has ended and the database has not:
        // its engage waits for a sync pass begun after now, which this
        // asks for, and the next cycle picks something else.
        if summary.awaits_pr_sync {
            engage_waits.ended(&summary, &pr_sync_passes);
            scheduler.pr_sync_wake.notify_one();
        }
        if summary.posts_approved {
            scheduler.pr_review_wake.notify_one();
        }
        let sleep_s = compute_sleep_s(&store, &summary).await;
        let (state_label, detail) = cycle_state(&summary, &mut last_job);
        let next_wake = next_wake_ms(crate::util::now_ms(), sleep_s);
        let _ = store
            .set_scheduler_state(&state_label, &detail, Some(next_wake))
            .await;
        let summary_str = serde_json::to_string(&summary).unwrap_or_default();
        let summary_head: String = summary_str.chars().take(200).collect();
        tracing::info!("cycle: {summary_head} -> sleep {sleep_s:.0}s");

        // Sleep, wake on shutdown or notify, and while an engage waits for
        // a PR sync, when a pass ends: it may have released the engage.
        let pass_ended = async {
            if engage_waits.waiting(&pr_sync_passes) {
                pr_sync_passes.finished_after(passes_seen).await;
            } else {
                std::future::pending::<()>().await;
            }
        };
        tokio::select! {
            () = tokio::time::sleep(std::time::Duration::from_secs_f64(sleep_s)) => {},
            () = wake.notified() => {
                tracing::debug!("job lane woken by notify");
            },
            () = pass_ended => {
                tracing::debug!("job lane woken by the end of a PR sync pass");
            },
            _ = shutdown_rx.changed() => {},
        }
        // Whichever branch won the race: the flag is latched, so consult it
        // rather than inferring shutdown from the branch that fired.
        stop = *shutdown_rx.borrow();
    }

    // The admin duties saw the same latch; let their runs in progress
    // finish.
    for duty in admin_duties {
        if let Err(e) = duty.await {
            tracing::error!("admin duty: {e}");
        }
    }
    // Only now that no worker runs: the last cycle's went through them.
    if let Some(services) = auth_services {
        let _ = crate::child::spawn_blocking(move || drop(services)).await;
    }
    signal_handle.abort();
    prober_handle.abort();
    // Only now: both lanes are done, so the UI has nothing left to report.
    // Notified rather than aborted, so in-flight responses finish.
    ui_stop.notify_waiters();
    let _ = tokio::time::timeout(UI_DRAIN, ui_handle).await;
    tracing::info!("daemon stopped");
    Ok(())
}
