//! Who may change a repo's clone, and which chain trees a runner holds.
//!
//! Two things on disk are shared between whoever runs at the same time:
//!
//! - A repo's clone (`repos/repo-<id>`): its refs, its object store and
//!   its worktree registry. A fetch, a `worktree add`, a prune, a
//!   `remote set-url`, removing the clone: each is a read-modify-write of
//!   that state, and two at once corrupt it in ways git does not catch --
//!   a prune unlocks the registration of a `worktree add` still under way,
//!   a clone removed mid-fetch is recreated half-made. Every function
//!   that changes a clone takes a [`ClonePermit`] for it (or, on the
//!   blocking thread it runs git on, the permit's [`CloneHold`]), and the
//!   only way to a permit is [`Lane::lock_clone`], which waits for the
//!   clone's previous holder. So no two changes of one clone overlap, and
//!   code that has no permit cannot call them. A permit names its clone by
//!   a [`CloneRef`], which only the store's own reads of a repo row make
//!   (by repo id, or a chain's
//!   [`ChainStatus::clone`](crate::store::ChainStatus::clone)), so the
//!   repo it locks and the directory it changes cannot disagree. Git runs
//!   only from here: in a held clone through the hold ([`CloneHold::git`],
//!   [`CloneHold::clone_from`], and the job repo commands below), without
//!   one only as an [`Unheld`] command, none of which changes a clone, and
//!   in a job repo only jailed ([`JobRepo`]). `check-git.sh` refuses `git`
//!   spelled anywhere else in `src/`.
//! - A chain's tree (`jobs/<origin>/tree`): the chain's own repository
//!   ([`JobRepo`]), not a worktree of the clone, which borrows the
//!   clone's objects and shares nothing else with it. Its worker owns it,
//!   and the daemon trusts nothing a worker leaves (the confused-deputy
//!   half of the boundary whose other half, what the worker process can
//!   reach itself, is `crate::sandbox`'s; its files are
//!   `crate::worker_files`'):
//!   its config, hooks and refs are the worker's, so the daemon runs no
//!   git in it but jailed, and reads what the worker committed only once
//!   fetched into the clone ([`CloneHold::snapshot`]). The job table says
//!   when a chain is live
//!   ([`Store::chain_status`](crate::store::Store::chain_status)), but a
//!   runner still uses its tree after recording its job: it reads the
//!   worker's outputs, and an engage hands the tree to its harvest
//!   before that harvest has a row. A [`TreeLease`] covers that: a runner
//!   holds one from before its tree exists until it has released it, and
//!   nothing releases a leased tree. A lease is taken only through the
//!   permit of the tree's own clone ([`ClonePermit::lease`], for a
//!   [`ChainRef`] the store read from the chain's origin row, refused under
//!   any other clone's permit), so "no lease", seen under that permit,
//!   stays true until the permit is let go. A repo's Renovate scan tree
//!   (`scan/repo-<id>`, a worktree of the clone no worker sees) is kept
//!   the same way while the scan runs ([`ClonePermit::lease_scan`]), with
//!   the clone let go meanwhile.
//!
//! Permits are taken in a [`Lane`]: one line of work (the daemon's cycle,
//! the sweep, an HTTP request), which exists only as `&mut Lane` inside
//! [`Store::lane`]. A permit mutably borrows its lane, which the compiler
//! turns into the lane's rules:
//!
//! - A lane holds at most one permit at a time. A lane asking for a second
//!   clone -- or for the one it holds, which would wait for itself -- does
//!   not compile. Two futures of one lane (`join!`, `select!`) cannot both
//!   take permits either. The only exception is the sweep's
//!   [`Lane::try_lock_every`], one permit per repo row, each taken only if
//!   free: it never waits while holding one, so no wait can be circular,
//!   and no job waits behind it for longer than its own step.
//! - A permit can never be `'static`, whatever the store's lifetime:
//!   `tokio::spawn` and `spawn_blocking` refuse it, so it stays in the lane
//!   that took it.
//!
//! Both live in this process's memory, shared by every clone of the
//! [`Store`] that holds them. After a restart nothing is held, which is
//! right: the process that held it is gone.

use std::collections::{BTreeSet, HashMap};
use std::marker::PhantomData;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use tokio::sync::OwnedMutexGuard;

use crate::sandbox::Access;
use crate::store::{ChainRef, CloneLockError, CloneRef, Store};

/// The clone locks and tree leases of one store handle.
#[derive(Clone, Default)]
pub struct Clones(Arc<Registry>);

#[derive(Default)]
struct Registry {
    /// One lock per repo, by id, made on first use and kept: a handful
    /// per repo ever added.
    locks: Mutex<HashMap<i64, Arc<Slot>>>,
    /// Live leases, by what they keep: a chain's tree, or a repo's scan
    /// tree.
    leases: Mutex<HashMap<Leased, usize>>,
    /// When each clone's last full fetch (`git fetch origin`) ended, by
    /// which lane and how, as recorded under its permit
    /// ([`ClonePermit::record_fetch`]).
    fetched: Mutex<HashMap<i64, (Instant, LastFetch)>>,
}

/// A clone's last full fetch ([`ClonePermit::last_fetch_within`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LastFetch {
    pub by: FetchedBy,
    pub outcome: FetchOutcome,
}

/// Which lane made a fetch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FetchedBy {
    JobLane,
    AdminLane,
}

/// How a fetch ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FetchOutcome {
    Succeeded,
    Failed,
}

/// What a [`TreeLease`] keeps.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Leased {
    /// Chain `origin_id`'s tree, `jobs/<origin>/tree`, a tree of repo
    /// `repo_id`'s clone. The repo is part of the key so the sweep can tell
    /// whether any runner is using that clone's build caches
    /// ([`Clones::repo_chain_leases`]).
    Chain { origin_id: i64, repo_id: i64 },
    /// Repo `repo_id`'s Renovate scan tree, `scan/repo-<id>`.
    Scan(i64),
}

/// A chain's tree was to be leased under the permit of a clone it was not
/// added from. The sweep looks for a chain's leases under its own clone's
/// permit only, so such a lease would not keep the tree.
#[derive(Debug, thiserror::Error)]
#[error(
    "chain {origin_id} belongs to repo {chain_repo}, not to the held clone of repo {held_repo}"
)]
pub struct ForeignChain {
    pub origin_id: i64,
    pub chain_repo: i64,
    pub held_repo: i64,
}

/// A Renovate scan of this repo already has its scan tree.
#[derive(Debug, thiserror::Error)]
#[error("a scan of repo {0} is already running in its scan tree")]
pub struct ScanRunning(pub i64);

/// One repo's lock.
#[derive(Default)]
struct Slot {
    mutex: Arc<tokio::sync::Mutex<()>>,
    /// Lanes waiting for the lock right now.
    waiting: AtomicUsize,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    // Nothing a holder does can leave either map inconsistent.
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

tokio::task_local! {
    /// Set while a task runs inside a [`Lane`]: a second lane opened there
    /// could wait for the first's permit, which would never be let go.
    static IN_LANE: ();
}

/// One line of work that takes clone permits: the cycle, the sweep, an
/// HTTP request. Made only by [`Store::lane`] and lent only as `&mut`, so
/// a permit it gives ([`Lane::lock_clone`]) borrows it exclusively: the
/// lane can take no other permit until that one is dropped.
pub struct Lane {
    store: Store,
}

/// A lane was opened inside another one of the same task, where it could
/// wait for a permit its own task holds and never gets back.
#[derive(Debug, thiserror::Error)]
#[error("a clone lane was opened inside another lane of the same task")]
pub struct NestedLane;

impl Store {
    /// Run `f` as one [`Lane`]: the only way to take clone permits. The
    /// lane is lent to `f` and dropped when it returns, so no permit taken
    /// in it can be kept, spawned or returned out of it.
    ///
    /// Refused inside another lane of the same task ([`NestedLane`]): the
    /// one rule the borrow cannot carry, since a second lane borrows
    /// nothing of the first. Work that needs a lane takes the caller's
    /// `&mut Lane` instead. A task spawned from inside a lane is a task of
    /// its own and opens its own.
    pub async fn lane<R>(&self, f: impl AsyncFnOnce(&mut Lane) -> R) -> Result<R, NestedLane> {
        if IN_LANE.try_with(|()| ()).is_ok() {
            return Err(NestedLane);
        }
        let mut lane = Lane {
            store: self.clone(),
        };
        Ok(IN_LANE.scope((), f(&mut lane)).await)
    }

    /// A lane for a test fixture that calls runners directly, outside any
    /// [`Store::lane`]: leaked, so its permits are `'static` and the
    /// compile-time bounds above do not hold for them. Only in a
    /// `test-support` build, like `Unreconciled::assume_clean`; the
    /// daemon's build has no lane but [`Store::lane`]'s.
    #[cfg(any(test, feature = "test-support"))]
    pub fn test_lane(&self) -> &'static mut Lane {
        Box::leak(Box::new(Lane {
            store: self.clone(),
        }))
    }

    /// How many lanes are waiting for repo `repo_id`'s clone right now,
    /// so a test can tell that one is, instead of guessing from time.
    #[cfg(any(test, feature = "test-support"))]
    pub fn clone_waiters(&self, repo_id: i64) -> usize {
        lock(&self.clones().0.locks)
            .get(&repo_id)
            .map_or(0, |slot| slot.waiting.load(Ordering::SeqCst))
    }
}

/// Counts a lane among a slot's waiters for as long as it waits, also
/// when the wait is dropped.
struct Waiting<'s>(&'s AtomicUsize);

impl<'s> Waiting<'s> {
    fn new(n: &'s AtomicUsize) -> Self {
        n.fetch_add(1, Ordering::SeqCst);
        Self(n)
    }
}

impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

impl Lane {
    pub const fn store(&self) -> &Store {
        &self.store
    }

    /// Wait for, then take, the right to change repo `repo_id`'s clone, at
    /// the directory its row names. A row flagged deleted still names one:
    /// it stays until its clone is removed.
    pub async fn lock_clone(&mut self, repo_id: i64) -> Result<ClonePermit<'_>, CloneLockError> {
        let clone = self.store.clone_ref(repo_id).await?;
        Ok(acquire(&self.store, clone).await)
    }

    /// Wait for, then take, the right to change `clone`. The clone stays
    /// held until the permit is dropped and every blocking command it ran
    /// ([`ClonePermit::blocking`]) has ended; a lane that locks it again
    /// meanwhile waits for that command like any other.
    pub(crate) async fn lock(&mut self, clone: &CloneRef) -> ClonePermit<'_> {
        acquire(&self.store, clone.clone()).await
    }

    /// Every clone's permit -- every repo row's, deleted or not -- for a
    /// change to a clone that only git can name, if every one is free now;
    /// `None`, holding none, if any is taken. The only way a lane holds
    /// more than one, and it never waits while holding: waiting for one
    /// clone while holding the others would keep a job on any of those
    /// waiting behind an admin duty's fetch of an unrelated repo. The
    /// caller tries again on its next run.
    pub(crate) async fn try_lock_every(&mut self) -> sqlx::Result<Option<EveryClone<'_>>> {
        let mut held = Vec::new();
        for repo_id in self.store.clone_ids().await? {
            match self.store.clone_ref(repo_id).await {
                Ok(clone) => match try_acquire(&self.store, clone) {
                    Some(permit) => held.push(permit),
                    None => return Ok(None),
                },
                // Gone since it was listed: its clone went with it.
                Err(CloneLockError::NoRepo(_)) => {}
                Err(CloneLockError::Db(e)) => return Err(e),
            }
        }
        Ok(Some(EveryClone { held }))
    }
}

/// Wait for `clone`'s lock and make its permit. Private: the lifetime is
/// whatever the caller says, so only [`Lane`]'s methods, which tie it to
/// their `&mut self`, may call it.
///
/// A lock another lane holds is waited for as the job lane's
/// [`JobPhase::WaitingForClone`](crate::types::JobPhase::WaitingForClone),
/// so the status page names the wait instead of showing nothing while an
/// admin duty finishes with the clone. Off the job lane nothing is
/// reported; a free lock is taken before the status page could show it.
async fn acquire<'l>(store: &Store, clone: CloneRef) -> ClonePermit<'l> {
    let (clones, slot) = slot_of(store, &clone);
    let guard = {
        let _waiting = Waiting::new(&slot.waiting);
        let _phase = crate::activity::job_phase(crate::types::JobPhase::WaitingForClone);
        slot.mutex.clone().lock_owned().await
    };
    permit_of(clones, clone, guard)
}

/// `clone`'s permit if its lock is free now, without waiting. Private for
/// the reason [`acquire`] is.
fn try_acquire<'l>(store: &Store, clone: CloneRef) -> Option<ClonePermit<'l>> {
    let (clones, slot) = slot_of(store, &clone);
    let guard = slot.mutex.clone().try_lock_owned().ok()?;
    Some(permit_of(clones, clone, guard))
}

fn slot_of(store: &Store, clone: &CloneRef) -> (Clones, Arc<Slot>) {
    let clones = store.clones().clone();
    let slot = lock(&clones.0.locks)
        .entry(clone.repo_id())
        .or_default()
        .clone();
    (clones, slot)
}

fn permit_of<'l>(clones: Clones, clone: CloneRef, guard: OwnedMutexGuard<()>) -> ClonePermit<'l> {
    ClonePermit {
        hold: CloneHold(Arc::new(Held {
            clone,
            command: Mutex::new(()),
            _guard: guard,
        })),
        clones,
        _lane: PhantomData,
    }
}

impl Clones {
    /// How many leases chain `origin_id`'s tree has.
    pub(crate) fn chain_leases(&self, origin_id: i64) -> usize {
        self.sum(|what| matches!(what, Leased::Chain { origin_id: o, .. } if o == origin_id))
    }

    /// How many leases the chains of repo `repo_id` hold, together: while
    /// any is held, a runner may be building in that repo's clone.
    pub(crate) fn repo_chain_leases(&self, repo_id: i64) -> usize {
        self.sum(|what| matches!(what, Leased::Chain { repo_id: r, .. } if r == repo_id))
    }

    /// Whether a running scan holds repo `repo_id`'s scan tree.
    pub(crate) fn scan_leased(&self, repo_id: i64) -> bool {
        self.count(Leased::Scan(repo_id)) > 0
    }

    fn count(&self, what: Leased) -> usize {
        lock(&self.0.leases).get(&what).copied().unwrap_or(0)
    }

    /// The leases of every key `pick` accepts. A scan over the live
    /// leases, of which there are a handful at most.
    fn sum(&self, pick: impl Fn(Leased) -> bool) -> usize {
        lock(&self.0.leases)
            .iter()
            .filter(|&(&what, _)| pick(what))
            .map(|(_, n)| n)
            .sum()
    }

    fn take(&self, what: Leased) -> TreeLease {
        *lock(&self.0.leases).entry(what).or_default() += 1;
        TreeLease {
            clones: self.clone(),
            what,
        }
    }
}

/// The right to change one repo's clone, as the lane that took it holds
/// it: proof that no one else is. Made only by [`Lane::lock_clone`].
///
/// Neither `Clone` nor `'static`: it mutably borrows the [`Lane`] it came
/// from, which exists only inside [`Store::lane`], so the lane takes no
/// other permit while it lives, and `tokio::spawn` and `spawn_blocking`
/// refuse it. A git command that changes the clone runs through
/// [`Self::blocking`], which keeps the clone held until the command ends.
#[must_use = "a clone permit holds the clone only while it is kept"]
pub struct ClonePermit<'l> {
    hold: CloneHold,
    /// The store's leases, which [`Self::lease`] adds to.
    clones: Clones,
    _lane: PhantomData<&'l mut Lane>,
}

/// The clone held on a blocking thread, for the git commands a
/// [`ClonePermit`] allows. Handed out only by reference, to the closure of
/// [`ClonePermit::blocking`], so no async code can keep the clone held
/// past its permit and then wait on itself, nor run git in it outside
/// such a closure.
pub struct CloneHold(Arc<Held>);

struct Held {
    clone: CloneRef,
    /// Held by whichever closure of [`ClonePermit::blocking`] runs right
    /// now: commands under one permit run one after another, also when
    /// the future of an earlier one was dropped while it ran on.
    command: Mutex<()>,
    _guard: OwnedMutexGuard<()>,
}

impl ClonePermit<'_> {
    pub fn repo_id(&self) -> i64 {
        self.hold.repo_id()
    }

    /// The clone this permit is for. Git runs in it only through
    /// [`Self::blocking`].
    pub fn clone_dir(&self) -> &Path {
        self.hold.clone_dir()
    }

    /// Which clone this permit is for, to lock it again once let go.
    pub fn clone_ref(&self) -> &CloneRef {
        self.hold.clone_ref()
    }

    /// Run `f` on a blocking thread that holds the clone until `f` returns,
    /// even if this future is dropped first. One `f` of this permit runs at
    /// a time: a second waits for the first, joined or dropped alike.
    pub async fn blocking<R, F>(&self, f: F) -> Result<R, tokio::task::JoinError>
    where
        F: FnOnce(&CloneHold) -> R + Send + 'static,
        R: Send + 'static,
    {
        let hold = CloneHold(Arc::clone(&self.hold.0));
        crate::child::spawn_blocking(move || {
            let _one = lock(&hold.0.command);
            f(&hold)
        })
        .await
    }

    /// `Ok` when `chain`'s tree is a tree of this permit's clone: the
    /// clone the sweep locks to look at that chain, since a [`ChainRef`]
    /// names the repo the store read from the chain's origin row.
    pub fn holds_chain(&self, chain: &ChainRef) -> Result<(), ForeignChain> {
        if chain.repo_id() == self.repo_id() {
            Ok(())
        } else {
            Err(ForeignChain {
                origin_id: chain.origin_id(),
                chain_repo: chain.repo_id(),
                held_repo: self.repo_id(),
            })
        }
    }

    /// Take a lease on `chain`'s tree, which must be a tree of this
    /// permit's clone ([`Self::holds_chain`]). The only way to a chain's
    /// [`TreeLease`]: the sweep and [`crate::workspace::release_if_idle`]
    /// look for leases under the permit of the chain's own clone, so a
    /// lease taken under no permit, or under another clone's, could appear
    /// right after they looked.
    pub fn lease(&self, chain: &ChainRef) -> Result<TreeLease, ForeignChain> {
        self.holds_chain(chain)?;
        Ok(self.clones.take(Leased::Chain {
            origin_id: chain.origin_id(),
            repo_id: chain.repo_id(),
        }))
    }

    /// Take the lease on this repo's scan tree, for a Renovate scan: one
    /// scan per repo at a time, since the repo has one scan tree. Taken
    /// under the permit, so the sweep, which removes scan leftovers under
    /// the same permit, sees it.
    pub fn lease_scan(&self) -> Result<TreeLease, ScanRunning> {
        let repo_id = self.repo_id();
        if self.clones.scan_leased(repo_id) {
            return Err(ScanRunning(repo_id));
        }
        Ok(self.clones.take(Leased::Scan(repo_id)))
    }

    /// Record that a full fetch of this clone ended just now, by whom and
    /// how. Under the permit, so no other fetch of the clone ran between
    /// it and this.
    pub(crate) fn record_fetch(&self, last: LastFetch) {
        lock(&self.clones.0.fetched).insert(self.repo_id(), (Instant::now(), last));
    }

    /// Drop this clone's fetch record: its origin now names another
    /// remote, and a fetch of the old one stands in for none of the new.
    pub(crate) fn forget_fetch(&self) {
        lock(&self.clones.0.fetched).remove(&self.repo_id());
    }

    /// This clone's last full fetch in this process, if it ended less than
    /// `age` ago. `None` after a restart.
    pub fn last_fetch_within(&self, age: Duration) -> Option<LastFetch> {
        lock(&self.clones.0.fetched)
            .get(&self.repo_id())
            .filter(|(at, _)| at.elapsed() < age)
            .map(|&(_, last)| last)
    }
}

impl CloneHold {
    pub fn repo_id(&self) -> i64 {
        self.0.clone.repo_id()
    }

    /// The clone this hold is for: where its trees go and what is checked
    /// for being there. Git runs in it only through [`Self::git`].
    pub fn clone_dir(&self) -> &Path {
        self.0.clone.dir()
    }

    /// Which clone this hold is for, to lock it again once let go.
    pub fn clone_ref(&self) -> &CloneRef {
        &self.0.clone
    }

    /// `git -C <clone> <args>`, in the held clone.
    ///
    /// With [`Self::clone_from`] and the job repo commands
    /// ([`Self::make_job_repo`], [`Self::snapshot`], [`Self::forget_chain`])
    /// the only way the daemon runs a git command that may change a
    /// clone: `git` is spelled in this module alone (`check-git.sh`), and
    /// every other command it runs is an [`Unheld`] one, which changes
    /// none, or a [`JobRepo`] one, jailed away from every clone.
    pub fn git(&self, args: &[&str], timeout_s: u64) -> (i32, String) {
        run_git(self.clone_dir(), args, timeout_s)
    }

    /// `git clone -- <url> <clone>`: make the held clone, with automatic
    /// maintenance off in its config from the start, so none of the
    /// daemon's commands in it starts detached housekeeping
    /// (`crate::workspace::fetch` says why).
    pub fn clone_from(&self, url: &str, timeout_s: u64) -> (i32, String) {
        let dir = self.clone_dir().to_string_lossy();
        // `--` before the operands: even a URL that slipped past
        // validation cannot be read as an option here.
        crate::util::run_cmd(
            &[
                "git",
                "clone",
                "--config",
                "maintenance.auto=false",
                "--",
                url,
                &dir,
            ],
            timeout_s,
        )
    }

    /// Make chain `origin_id`'s job repo at `tree`, which must not exist
    /// yet, checked out as `checkout` says, and pin that commit in the
    /// held clone ([`chain_ref`] `pinned`).
    ///
    /// The repo borrows the clone's objects (its `objects/info/alternates`
    /// names [`objects_of`] the clone, which the worker sees read-only)
    /// and has copies of the clone's `refs/remotes/origin/*` and tags, so
    /// `origin/<branch>` resolves as it did in a worktree, as of now
    /// ([`Self::refresh_job_repo`] brings them up to date before each
    /// later attempt); its `origin` is the clone's upstream URL, so a
    /// relative submodule URL resolves as in the clone. Git runs in it
    /// here only before any worker has: it is the daemon's until then.
    ///
    /// Objects only the clone has stay there while the clone reaches
    /// them, or for gc's grace period after: the pin keeps the chain's
    /// commit, and [`Self::snapshot`] the worker's commits once fetched.
    pub fn make_job_repo(
        &self,
        tree: &Path,
        origin_id: i64,
        checkout: &Checkout<'_>,
        timeout_s: u64,
    ) -> Result<(), String> {
        let failed =
            |what: &str, out: &str| format!("{what} failed: {}", crate::util::tail(out, 300));
        if tree.exists() {
            return Err(format!("{} already exists", tree.display()));
        }
        let (t, clone) = (utf8(tree)?, utf8(self.clone_dir())?);
        // The clone's object format, whatever the operator's defaults
        // (`init.defaultObjectFormat`, `GIT_DEFAULT_HASH`): a repo can
        // borrow only objects of its own format, so one of another would
        // fail at its first read. The files ref backend, whatever the
        // operator's `init.defaultRefFormat` or `GIT_DEFAULT_REF_FORMAT`:
        // the daemon's git there reads its own config ([`job_config`]),
        // which names no other, and would find no ref in a reftable repo.
        // Asked by `GIT_DEFAULT_REF_FORMAT`, which outranks the config and
        // which a git before 2.45 ignores (it has files refs alone), not
        // by `--ref-format`, which such a git refuses.
        // No template (`--template=`): the operator's `init.templateDir`
        // would give it hooks, or a `description` and `info/exclude` that
        // are no job's.
        let (rc, out) = self.git(&["rev-parse", "--show-object-format"], timeout_s);
        let format = out.trim();
        if rc != 0 || !matches!(format, "sha1" | "sha256") {
            return Err(failed("reading the clone's object format", &out));
        }
        let object_format = format!("--object-format={format}");
        let (rc, out) = crate::util::run_cmd(
            &[
                "env",
                "GIT_DEFAULT_REF_FORMAT=files",
                "git",
                "init",
                "--quiet",
                "--template=",
                &object_format,
                "--",
                t,
            ],
            timeout_s,
        );
        if rc != 0 {
            return Err(failed("git init", &out));
        }
        let alternates = tree.join(".git/objects/info/alternates");
        let objects = objects_of(self.clone_dir());
        std::fs::write(&alternates, format!("{}\n", objects.display()))
            .map_err(|e| format!("writing {}: {e}", alternates.display()))?;
        let (rc, out) = run_git(
            tree,
            &[
                "-c",
                "maintenance.auto=false",
                "fetch",
                "--quiet",
                "--no-tags",
                "--no-write-fetch-head",
                "--no-recurse-submodules",
                "--",
                clone,
                "+refs/remotes/origin/*:refs/remotes/origin/*",
                "+refs/tags/*:refs/tags/*",
            ],
            timeout_s,
        );
        if rc != 0 {
            return Err(failed("copying the clone's refs", &out));
        }
        // `origin` names the clone's own upstream, so a relative URL (a
        // submodule's `../sub`) resolves against it, as in the clone, not
        // against the job's directory. No credential of the operator's
        // comes with it: the worker's sandbox has none to push or fetch
        // a private repository with.
        if let Some(url) = self.origin_url(timeout_s) {
            for (key, value) in [("remote.origin.url", url.as_str()), ORIGIN_FETCH] {
                let (rc, out) = run_git(tree, &["config", key, value], timeout_s);
                if rc != 0 {
                    return Err(failed("setting the origin remote", &out));
                }
            }
        }
        let mut args = vec!["-c", "advice.detachedHead=false", "checkout", "--quiet"];
        let at = match *checkout {
            Checkout::Detached { at } => {
                args.extend(["--detach", at]);
                at
            }
            Checkout::Branch { name, at } => {
                args.extend(["--no-track", "-b", name, at]);
                at
            }
        };
        let (rc, out) = run_git(tree, &args, timeout_s);
        if rc != 0 {
            return Err(failed("checkout", &out));
        }
        let (rc, out) = self.git(
            &["update-ref", &chain_ref(origin_id, PINNED), at],
            timeout_s,
        );
        if rc != 0 {
            return Err(failed("pinning the commit", &out));
        }
        Ok(())
    }

    /// Fetch what chain `origin_id`'s worker left in its job repo `job`
    /// into the held clone: its `HEAD` to [`chain_ref`] `HEAD`, its
    /// branches to `heads/<branch>` (one it deleted goes here too), and
    /// each of `wants`, commit ids it has, to `commits/<id>`. Read there,
    /// in the clone, every commit and diff is the real object, whatever
    /// the job repo's config, attributes or replace refs say, and from
    /// there it is pushed. The refs also keep the commits in the clone
    /// for as long as the chain is (until [`Self::forget_chain`]).
    ///
    /// The serving side, `upload-pack` in the job repo, runs in its
    /// [`JobRepo`] jail; the clone's own git only receives (git's safe
    /// direction for a repository not trusted), checking every object it
    /// gets (`fetch.fsckObjects`). A `want` that is not a commit id is
    /// refused (rc 128), nothing run: it would be read as a refspec.
    pub fn snapshot(
        &self,
        job: &JobRepo,
        origin_id: i64,
        wants: &[&str],
        timeout_s: u64,
    ) -> (i32, String) {
        if let Some(bad) = wants.iter().find(|want| !is_commit_id(want)) {
            return (128, format!("{bad:?} is not a commit id"));
        }
        // The job repo is named to git by where its jail shows it
        // ([`JobRepo::seen`]), a path no process outside the jail has: the
        // daemon's git never looks at the worker's tree on the host (it
        // would read a file there as a bundle), only the jailed
        // upload-pack does, which resolves it in the jail.
        if let Err(e) = job.own_tree() {
            return (128, e);
        }
        let (jail, seen) = match job.jail(Access::Read) {
            Ok((jail, objects)) => match job.seen(&objects) {
                Ok(seen) => (jail, seen),
                Err(e) => return (127, e),
            },
            Err(e) => return (127, e.to_string()),
        };
        let tree = seen.as_str();
        let mut serve = JobRepo::git_in(jail);
        serve
            .extend(["-c", "uploadpack.allowAnySHA1InWant=true", "upload-pack"].map(str::to_owned));
        let upload_pack = format!("--upload-pack={}", shell_words(&serve));
        let head = format!("+HEAD:{}", chain_ref(origin_id, "HEAD"));
        let heads = format!("+refs/heads/*:{}", chain_ref(origin_id, "heads/*"));
        let kept: Vec<String> = wants
            .iter()
            .map(|want| {
                format!(
                    "+{want}:{}",
                    chain_ref(origin_id, &format!("commits/{want}"))
                )
            })
            .collect();
        let mut args = vec![
            "-c",
            "maintenance.auto=false",
            "-c",
            "fetch.fsckObjects=true",
            "fetch",
            "--quiet",
            "--no-tags",
            "--no-write-fetch-head",
            "--no-recurse-submodules",
            "--prune",
            &upload_pack,
            "--",
            tree,
            &head,
            &heads,
        ];
        args.extend(kept.iter().map(String::as_str));
        // In the jail's Landlock domain (`util::run_cmd_scoped`), which the
        // jailed upload-pack it starts inherits; the fetch itself needs
        // neither an abstract socket nor a signal outside it.
        let clone = self.clone_dir().to_string_lossy();
        let mut command = vec!["git", "-C", &clone];
        command.extend(args);
        crate::util::run_cmd_scoped(&command, None, timeout_s)
    }

    /// The held clone's `remote.origin.url`, if it has one.
    fn origin_url(&self, timeout_s: u64) -> Option<String> {
        let (rc, out) = self.git(&["config", "--get", "remote.origin.url"], timeout_s);
        let url = out.trim();
        (rc == 0 && !url.is_empty() && !url.contains('\n')).then(|| url.to_owned())
    }

    /// Bring job repo `job` up to the held clone before an attempt runs in
    /// it (a resume, a publish retry): its `refs/remotes/origin/*` and tags
    /// as the clone has them now, ones the clone no longer has deleted, so
    /// a resumed worker rebases onto the default branch as it is, not as
    /// it was when the tree was made. Its config, the worker's, is left
    /// alone: the `origin` URL set when the repo was made
    /// ([`Self::make_job_repo`]) stays, and the daemon's own git there
    /// reads the clone's as it is now ([`job_config`]). The clone's refs
    /// are read here, in the
    /// clone; the job repo is written only in its jail
    /// ([`JobRepo::change_with_input`]), its objects being the clone's
    /// already (alternates). An error says what failed; the attempt runs
    /// on the refs it has.
    pub fn refresh_job_repo(&self, job: &JobRepo, timeout_s: u64) -> Result<(), String> {
        use std::fmt::Write as _;
        const PREFIXES: [&str; 2] = ["refs/remotes/origin/", "refs/tags/"];
        let failed =
            |what: &str, out: &str| format!("{what} failed: {}", crate::util::tail(out, 300));
        let list = [
            "for-each-ref",
            "--format=%(objectname) %(refname)",
            PREFIXES[0],
            PREFIXES[1],
        ];
        let (rc, out) = self.git(&list, timeout_s);
        if rc != 0 {
            return Err(failed("listing the clone's refs", &out));
        }
        let mut input = String::new();
        let mut kept = BTreeSet::new();
        for line in out.lines() {
            if let Some((sha, name)) = line.split_once(' ')
                && is_commit_id(sha)
                && PREFIXES.iter().any(|p| name.starts_with(p))
            {
                kept.insert(name.to_owned());
                let _ = writeln!(input, "update {name} {sha}");
            }
        }
        let (rc, out) = job.read(
            &[
                "for-each-ref",
                "--format=%(refname)",
                PREFIXES[0],
                PREFIXES[1],
            ],
            timeout_s,
        );
        if rc != 0 {
            return Err(failed("listing the job repo's refs", &out));
        }
        for name in out.lines() {
            if PREFIXES.iter().any(|p| name.starts_with(p)) && !kept.contains(name) {
                let _ = writeln!(input, "delete {name}");
            }
        }
        let (rc, out) =
            job.change_with_input(&["update-ref", "--no-deref", "--stdin"], &input, timeout_s);
        if rc != 0 {
            return Err(failed("updating the job repo's refs", &out));
        }
        Ok(())
    }

    /// Delete every ref of chain `origin_id` in the held clone: its pin
    /// and what [`Self::snapshot`] fetched, and the private branch an
    /// engage chain of before job repos may have left
    /// (`refs/heads/hunter/tree-<origin_id>`, [`LEGACY_TREE_BRANCH`]). Its
    /// commits are then the clone's gc's, as any unreachable object. No
    /// such ref is no error.
    pub fn forget_chain(&self, origin_id: i64, timeout_s: u64) -> (i32, String) {
        let root = chain_root(origin_id);
        let legacy = format!("{LEGACY_TREE_BRANCH}{origin_id}");
        let (rc, out) = self.git(
            &["for-each-ref", "--format=%(refname)", &root, &legacy],
            timeout_s,
        );
        if rc != 0 {
            return (rc, out);
        }
        let prefix = format!("{root}/");
        let deletes = out
            .lines()
            .filter(|r| r.starts_with(&prefix) || *r == legacy)
            .fold(String::new(), |mut all, r| {
                all.push_str("delete ");
                all.push_str(r);
                all.push('\n');
                all
            });
        if deletes.is_empty() {
            return (0, String::new());
        }
        let clone = self.clone_dir().to_string_lossy();
        crate::util::run_cmd_input(
            &["git", "-C", &clone, "update-ref", "--stdin"],
            &deletes,
            timeout_s,
        )
    }

    /// The chains the held clone has refs of ([`chain_ref`], or a
    /// [`LEGACY_TREE_BRANCH`]), or `None` when git cannot say. One git
    /// call, however many chains the clone ever had.
    pub fn chains(&self, timeout_s: u64) -> Option<BTreeSet<i64>> {
        let (rc, out) = self.git(
            &[
                "for-each-ref",
                "--format=%(refname)",
                CHAINS,
                "refs/heads/hunter/",
            ],
            timeout_s,
        );
        (rc == 0).then(|| {
            out.lines()
                .filter_map(|r| {
                    let id = match r.strip_prefix(CHAINS) {
                        Some(rest) => rest.strip_prefix('/')?.split('/').next()?,
                        None => r.strip_prefix(LEGACY_TREE_BRANCH)?,
                    };
                    id.parse().ok()
                })
                .collect()
        })
    }
}

/// How [`CloneHold::make_job_repo`] checks a new job repo out. `at` is a
/// commit id, resolved in the clone.
#[derive(Debug, Clone, Copy)]
pub enum Checkout<'a> {
    /// `HEAD` detached at `at`.
    Detached { at: &'a str },
    /// A new branch `name` at `at`, checked out.
    Branch { name: &'a str, at: &'a str },
}

/// The program a [`JobRepo`]'s jail runs, as the daemon finds it on its
/// `PATH` (`crate::sandbox::jail`, whose startup probe runs it too).
pub const GIT: &str = "git";

/// What every git in a job repo's jail runs with ([`JobRepo::git_in`]),
/// over the daemon's config for it ([`job_config`], which says the same):
/// no hooks (`core.hooksPath` to no directory), no filesystem monitor, no
/// automatic maintenance. A second layer: the repo's own config, where a
/// worker could name code to run, is not read at all.
const NO_CODE: [&str; 4] = [
    "core.hooksPath=/dev/null",
    "core.fsmonitor=false",
    "maintenance.auto=false",
    "gc.auto=0",
];

/// The file in the clone's git directory, beside its objects, that holds
/// the config every jailed git in a job repo of the clone reads in place
/// of the repo's own ([`job_config`]). No worker sees the clone's git
/// directory but its objects (`crate::sandbox`).
const JOB_CONFIG: &str = "hunter-job-config";

/// The config the daemon's git reads in a job repo of `clone`, whose
/// object store is `objects`: written by the daemon from the clone (its
/// object format and `origin` URL) to [`JOB_CONFIG`], and bound over the
/// repo's own `.git/config` in every jail ([`crate::sandbox::jail`]). So
/// nothing a worker put in its config -- a hook (`hook.<name>.command`,
/// `core.hooksPath`), a filter, diff or merge driver, `core.fsmonitor`,
/// an `include` -- takes effect there; the worker's own git, in its
/// sandbox, keeps its config. Rewritten (atomically) only when it
/// changed, the same file for every job repo of the clone.
fn job_config(clone: &Path, objects: &Path) -> std::io::Result<PathBuf> {
    static WRITES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let (rc, out) = run_git(clone, &["rev-parse", "--show-object-format"], 30);
    let format = out.trim();
    if rc != 0 {
        return Err(std::io::Error::other(format!(
            "the clone's object format: {format}"
        )));
    }
    let (rc, out) = run_git(clone, &["config", "--get", "remote.origin.url"], 30);
    let url = Some(out.trim_end_matches('\n')).filter(|url| rc == 0 && !url.is_empty());
    let text = job_config_text(format, url).map_err(std::io::Error::other)?;
    let dir = objects.parent().unwrap_or(objects);
    let path = dir.join(JOB_CONFIG);
    if std::fs::read(&path).is_ok_and(|now| now == text.as_bytes()) {
        return Ok(path);
    }
    let n = WRITES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let staged = dir.join(format!("{JOB_CONFIG}.{}.{n}", std::process::id()));
    std::fs::write(&staged, &text)?;
    std::fs::rename(&staged, &path).inspect_err(|_| {
        let _ = std::fs::remove_file(&staged);
    })?;
    Ok(path)
}

/// [`job_config`]'s text: a non-bare repository of object format
/// `format` (`sha1`, or `sha256` with its extension), the settings of
/// [`NO_CODE`], and `origin` at `url` with git's default refspec. An
/// object format git does not name, or a URL that is not one line,
/// is refused.
fn job_config_text(format: &str, url: Option<&str>) -> Result<String, String> {
    use std::fmt::Write as _;
    let (version, extension) = match format {
        "sha1" => (0, ""),
        "sha256" => (1, "[extensions]\n\tobjectformat = sha256\n"),
        other => return Err(format!("the clone's object format is {other:?}")),
    };
    let mut text = format!(
        "[core]\n\trepositoryformatversion = {version}\n\tfilemode = true\n\tbare = false\n\
         \thooksPath = /dev/null\n\tfsmonitor = false\n\tattributesFile = /dev/null\n[maintenance]\n\tauto = false\n\
         [gc]\n\tauto = 0\n{extension}"
    );
    if let Some(url) = url {
        if url.chars().any(char::is_control) {
            return Err(format!("the clone's origin URL {url:?} is not one line"));
        }
        let quoted = url.replace('\\', "\\\\").replace('"', "\\\"");
        let _ = write!(
            text,
            "[remote \"origin\"]\n\turl = \"{quoted}\"\n\tfetch = {}\n",
            ORIGIN_FETCH.1
        );
    }
    Ok(text)
}

/// A job repo's `origin` fetch refspec, git's default for a clone.
const ORIGIN_FETCH: (&str, &str) = ("remote.origin.fetch", "+refs/heads/*:refs/remotes/origin/*");

/// Where every chain's refs in its clone live ([`chain_ref`]).
const CHAINS: &str = "refs/hunter/chains";

/// The private branch an engage tree of before job repos worked on when
/// the PR branch was checked out in another worktree of the clone, then
/// its chain's origin id. No job repo makes one (each has the PR branch
/// itself); what earlier daemons left goes with its chain
/// ([`CloneHold::forget_chain`]).
const LEGACY_TREE_BRANCH: &str = "refs/heads/hunter/tree-";

/// The commit a chain's tree was made at ([`CloneHold::make_job_repo`]).
const PINNED: &str = "pinned";

/// `refs/hunter/chains/<origin_id>`: the root of chain `origin_id`'s refs.
fn chain_root(origin_id: i64) -> String {
    format!("{CHAINS}/{origin_id}")
}

/// Chain `origin_id`'s ref `name` in its clone: `pinned`, the commit its
/// tree was made at; what [`CloneHold::snapshot`] last fetched of its job
/// repo: `HEAD`, `heads/<branch>`, `commits/<id>`.
pub fn chain_ref(origin_id: i64, name: &str) -> String {
    format!("{}/{name}", chain_root(origin_id))
}

/// The object store of the clone at `clone`, which every job repo of it
/// borrows from, as git resolves it in the clone (the daemon's own, or
/// the operator's checkout a repo row names): `<git-dir>/objects`, or the
/// common directory's for a linked worktree, wherever a `.git` file or
/// `--separate-git-dir` put it. `<clone>/.git/objects` when git cannot
/// say (no clone yet).
pub fn objects_of(clone: &Path) -> PathBuf {
    let (rc, out) = run_git(
        clone,
        &[
            "rev-parse",
            "--path-format=absolute",
            "--git-path",
            "objects",
        ],
        30,
    );
    let resolved = PathBuf::from(out.trim());
    if rc == 0 && resolved.is_absolute() {
        resolved
    } else {
        clone.join(".git").join("objects")
    }
}

/// Whether `s` is a full commit id (SHA-1 or SHA-256, lower-case hex):
/// the only thing a value read from a job repo may stand for in a git
/// command of the daemon's, where anything else could be an option or a
/// refspec.
pub fn is_commit_id(s: &str) -> bool {
    matches!(s.len(), 40 | 64) && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn utf8(path: &Path) -> Result<&str, String> {
    path.to_str()
        .ok_or_else(|| format!("{} is not UTF-8", path.display()))
}

/// `words` as one shell command line, each quoted: what git runs an
/// `--upload-pack` with.
fn shell_words(words: &[String]) -> String {
    let quoted: Vec<String> = words
        .iter()
        .map(|w| format!("'{}'", w.replace('\'', r"'\''")))
        .collect();
    quoted.join(" ")
}

/// A chain's job repository, `jobs/<origin>/tree`: made by the daemon
/// ([`CloneHold::make_job_repo`]), then its worker's. Its config, hooks,
/// attributes and refs may be anything the worker made them, and git
/// runs code they name (`core.fsmonitor`, hooks, filters), so the daemon
/// runs git in it only here, in its jail ([`crate::sandbox::jail`]): no
/// network, no environment, nothing of the daemon's but the repo and the
/// clone's objects it borrows, read-only. Any command is allowed, since
/// none can reach a clone; what it says is the worker's word, fit to
/// decide what to show a reviewer or put back, not what ships: that is
/// read in the clone once fetched ([`CloneHold::snapshot`]).
///
/// The jail shows the chain's workspace root (`jobs/<origin>`, made by
/// the daemon and no worker's to replace) at [`JOB_MOUNT`] in the clone's
/// `.git`, a path that exists in no jail but this one and that git is
/// started in; never the tree by its own host path. A worker that left
/// its tree, or a directory in it, a symlink to elsewhere (the operator's
/// checkout, another repo) has it resolved in the jail, where nothing of
/// the host's but the workspace root, the clone's objects and the
/// system's programs is: a `reset --hard` or `clean` there changes no
/// other directory, an `upload-pack` serves none, whatever the link
/// names, and with no race between a check and the bind.
#[derive(Debug, Clone)]
pub struct JobRepo {
    /// The chain's workspace root, the tree's parent.
    root: PathBuf,
    /// The tree's name in `root`.
    name: PathBuf,
    /// The clone whose objects it borrows ([`objects_of`], asked of git
    /// when a command runs, on its blocking thread).
    clone: PathBuf,
}

/// Where a [`JobRepo`]'s jail shows the chain's workspace root, in the
/// clone's `.git`: a directory the daemon never makes on the host, so
/// that no git outside the jail resolves the path to anything.
const JOB_MOUNT: &str = "hunter-job";

impl JobRepo {
    /// The job repo at `tree`, in its chain's workspace root, which
    /// borrows the objects of `clone`.
    pub fn new(tree: &Path, clone: &Path) -> Self {
        Self {
            root: tree.parent().unwrap_or(tree).to_owned(),
            name: tree.file_name().map_or_else(PathBuf::new, PathBuf::from),
            clone: clone.to_owned(),
        }
    }

    /// Where the jail shows the workspace root ([`JOB_MOUNT`]), beside
    /// the clone's `objects`.
    fn mount(objects: &Path) -> PathBuf {
        objects.with_file_name(JOB_MOUNT)
    }

    /// `Ok` when the tree is a directory of its own, not a symlink a
    /// worker left in its place: a clear refusal, ahead of the jail,
    /// which would only find the link pointing nowhere.
    fn own_tree(&self) -> Result<(), String> {
        let tree = self.root.join(&self.name);
        match std::fs::symlink_metadata(&tree) {
            Ok(meta) if meta.is_dir() => Ok(()),
            _ => Err(format!(
                "{} is not a directory of its own (a symlink, or gone): refused",
                tree.display()
            )),
        }
    }

    /// The tree's path inside its jail, beside the clone's `objects`, as
    /// UTF-8.
    fn seen(&self, objects: &Path) -> Result<String, String> {
        utf8(&Self::mount(objects).join(&self.name)).map(str::to_owned)
    }

    /// `git <args>` in the repo, which it may not change.
    pub fn read(&self, args: &[&str], timeout_s: u64) -> (i32, String) {
        self.run(Access::Read, args, timeout_s)
    }

    /// `git <args>` in the repo, which it may change.
    pub fn change(&self, args: &[&str], timeout_s: u64) -> (i32, String) {
        self.run(Access::Write, args, timeout_s)
    }

    /// The commit `HEAD` is at, or `None` when git cannot say or says
    /// something else than a commit id.
    pub fn head(&self, timeout_s: u64) -> Option<String> {
        let (rc, out) = self.read(
            &["rev-parse", "--verify", "--quiet", "HEAD^{commit}"],
            timeout_s,
        );
        let sha = out.trim();
        (rc == 0 && is_commit_id(sha)).then(|| sha.to_owned())
    }

    /// `symbolic-ref --quiet HEAD`: the ref `HEAD` points at; rc 1 when
    /// it is detached.
    pub fn head_ref(&self, timeout_s: u64) -> (i32, String) {
        self.read(&["symbolic-ref", "--quiet", "HEAD"], timeout_s)
    }

    /// `--no-optional-locks status --porcelain`: the tree's uncommitted
    /// changes and untracked files, one per line; empty when it is clean.
    /// Without the flag `status` refreshes and rewrites the index, which
    /// the jail would refuse.
    pub fn status(&self, timeout_s: u64) -> (i32, String) {
        self.read(&["--no-optional-locks", "status", "--porcelain"], timeout_s)
    }

    /// `--literal-pathspecs --no-optional-locks status --porcelain
    /// --untracked-files=no --ignore-submodules=all -- <paths>`: the
    /// uncommitted changes to tracked files among `paths`, taken literally;
    /// untracked files and submodules are left out (a `reset --hard` does
    /// not move a submodule's checkout, which then reads as changed).
    pub fn tracked_status_of(&self, paths: &[String], timeout_s: u64) -> (i32, String) {
        let mut args = vec![
            "--literal-pathspecs",
            "--no-optional-locks",
            "status",
            "--porcelain",
            "--untracked-files=no",
            "--ignore-submodules=all",
            "--",
        ];
        args.extend(paths.iter().map(String::as_str));
        self.read(&args, timeout_s)
    }

    /// How many commits `HEAD` has on top of `base`, or `None` when git
    /// cannot say.
    pub fn commits_on(&self, base: &str, timeout_s: u64) -> Option<usize> {
        let range = format!("{base}..HEAD");
        let (rc, out) = self.read(&["log", "--oneline", &range, "--"], timeout_s);
        (rc == 0).then(|| out.lines().filter(|l| !l.trim().is_empty()).count())
    }

    /// Remove from the repo what makes git show other objects or another
    /// history than the commits have: every replace ref (`refs/replace/*`,
    /// deleted in the jail), the graft and shallow files
    /// (`.git/info/grafts`, `.git/shallow`), the repo's own attributes
    /// (`.git/info/attributes`, which could pick a `diff` or `textconv`
    /// driver for the reviewer's git) and a `.git/commondir` (which would
    /// have the reviewer's git read another directory's config), each
    /// removed beneath the workspace root following no symlink, a
    /// directory there with all in it (`crate::worker_files::remove_all`).
    /// Before every review round and the clean before shipping.
    ///
    /// Protection against accidents, not a security boundary: an honest
    /// fixer's replace ref or `textconv` would mislead the reviewer as
    /// much as a planted one, and this keeps the reviewer's view the
    /// commits'. A fixer out to mislead the reviewer has other ways (its
    /// objects in the repo's own store, the repo's home layer, the diff's
    /// text itself); the pre-PR reviewer is a quality gate. What ships is
    /// the commit id the review ended on (`scheduler::review`'s head
    /// check), fetched by id into the clone, and a human reviews the
    /// draft PR.
    ///
    /// Every item is tried, whatever another did: what went (refs by
    /// name, files by path) and what could not go, each saying why.
    pub fn drop_overrides(&self, timeout_s: u64) -> (Vec<String>, Vec<String>) {
        let (mut dropped, mut failed) = (Vec::new(), Vec::new());
        // The files first: a `commondir` leads git's refs backend to
        // another directory's refs, so the replace refs are listed after.
        let git_dir = self.root.join(&self.name).join(".git");
        for rel in ["info/grafts", "shallow", "info/attributes", "commondir"] {
            let path = git_dir.join(rel);
            if std::fs::symlink_metadata(&path).is_err() {
                continue;
            }
            match crate::worker_files::remove_all(&self.root, &path) {
                Ok(()) => dropped.push(format!(".git/{rel}")),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => failed.push(format!("removing .git/{rel}: {e}")),
            }
        }
        let (rc, out) = self.read(
            &["for-each-ref", "--format=%(refname)", "refs/replace/"],
            timeout_s,
        );
        let replace: Vec<&str> = out
            .lines()
            .filter(|name| name.starts_with("refs/replace/"))
            .collect();
        if rc != 0 {
            failed.push(format!("listing the replace refs: {}", out.trim()));
        } else if !replace.is_empty() {
            let input = replace.iter().fold(String::new(), |mut input, name| {
                input.push_str("delete ");
                input.push_str(name);
                input.push('\n');
                input
            });
            let (rc, out) =
                self.change_with_input(&["update-ref", "--no-deref", "--stdin"], &input, timeout_s);
            if rc == 0 {
                dropped.extend(replace.iter().map(|&name| name.to_owned()));
            } else {
                failed.push(format!("deleting the replace refs: {}", out.trim()));
            }
        }
        (dropped, failed)
    }

    /// The daemon's config for this repo ([`job_config`]), written if it
    /// changed: what every jailed git reads in place of the repo's own,
    /// and a reviewer's git too (`Workspace::judging`).
    pub fn config(&self) -> std::io::Result<PathBuf> {
        job_config(&self.clone, &objects_of(&self.clone))
    }

    /// The jail's command line ([`crate::sandbox::jail`]), with the
    /// daemon's config for the repo ([`job_config`]), and the clone's
    /// object store it shows.
    fn jail(&self, access: Access) -> std::io::Result<(Vec<String>, PathBuf)> {
        let objects = objects_of(&self.clone);
        let config = job_config(&self.clone, &objects)?;
        let mount = Self::mount(&objects);
        let jail = crate::sandbox::jail(
            std::ffi::OsStr::new(GIT),
            (&self.root, &mount),
            &mount.join(&self.name),
            (&objects, &config),
            access,
        )?;
        Ok((jail, objects))
    }

    /// `jail` followed by git and [`NO_CODE`]'s settings, which git also
    /// passes on to the git it starts in a submodule. A submodule's own
    /// config (`.git/modules/<name>/config`) is read there, the worker's:
    /// code it names (a config-defined hook, a filter driver) may run
    /// during the clean's `submodule foreach`, inside a jail that can
    /// change the tree alone ([`Access::Write`]), as the worker could
    /// anyway; what ships stays bound by the head check
    /// (`scheduler::review`'s `finish`).
    fn git_in(jail: Vec<String>) -> Vec<String> {
        let mut command = jail;
        command.push(GIT.to_owned());
        for setting in NO_CODE {
            command.extend(["-c".to_owned(), setting.to_owned()]);
        }
        command
    }

    fn run(&self, access: Access, git_args: &[&str], timeout_s: u64) -> (i32, String) {
        self.run_fed(access, git_args, None, timeout_s)
    }

    /// `git <args>` in the repo, which it may change, with `input` on its
    /// stdin (`update-ref --stdin`).
    pub fn change_with_input(&self, args: &[&str], input: &str, timeout_s: u64) -> (i32, String) {
        self.run_fed(Access::Write, args, Some(input), timeout_s)
    }

    fn run_fed(
        &self,
        access: Access,
        git_args: &[&str],
        input: Option<&str>,
        timeout_s: u64,
    ) -> (i32, String) {
        if let Err(e) = self.own_tree() {
            return (128, e);
        }
        let jail = match self.jail(access) {
            Ok((jail, _)) => jail,
            Err(e) => return (127, e.to_string()),
        };
        let mut command = Self::git_in(jail);
        command.extend(git_args.iter().map(|&a| a.to_owned()));
        let command: Vec<&str> = command.iter().map(String::as_str).collect();
        crate::util::run_cmd_scoped(&command, input, timeout_s)
    }
}

fn run_git(dir: &Path, args: &[&str], timeout_s: u64) -> (i32, String) {
    let dir = dir.to_string_lossy();
    let mut command = Vec::with_capacity(args.len() + 3);
    command.extend(["git", "-C", &dir]);
    command.extend_from_slice(args);
    crate::util::run_cmd(&command, timeout_s)
}

/// A git command that changes no clone -- not its refs, objects, config or
/// worktree registry -- and so runs without a [`ClonePermit`], in a clone.
/// Each is spelled out here, so a command that would change a clone
/// cannot be run this way: it needs a [`CloneHold`]. Never in a job repo,
/// whose config the worker wrote: that is [`JobRepo`]'s.
#[derive(Debug, Clone, Copy)]
pub enum Unheld<'a> {
    /// `log <range> --oneline`.
    Commits { range: &'a str },
    /// `log -1 --format=%s <rev>`: the subject of the commit `rev` names.
    Subject { rev: &'a str },
    /// `diff --quiet --no-ext-diff <from> <to>`: rc 0 when the two
    /// commits' trees are identical, 1 when they differ.
    SameTree { from: &'a str, to: &'a str },
    /// `merge-base --is-ancestor <ancestor> <rev>`: rc 0 when `rev`
    /// descends from `ancestor` (or is it), 1 when not.
    IsAncestor { ancestor: &'a str, rev: &'a str },
    /// `push <force> <url> <refspec>`. It changes the remote only: a push
    /// to a URL updates no remote-tracking ref.
    Push {
        force: Force<'a>,
        url: &'a str,
        refspec: &'a str,
    },
    /// `-c core.quotepath=off diff --name-only --no-renames <from> <to> --
    /// <paths>`. `--no-renames`: rename detection is the one thing that
    /// warns on stderr while succeeding, and the command's two streams are
    /// merged. A watched file renamed away still shows, as its old path.
    ChangedPaths {
        from: &'a str,
        to: &'a str,
        paths: &'a [String],
    },
    /// `ls-files --error-unmatch -- <path>`: 0 when tracked, 1 when not.
    IsTracked { path: &'a str },
    /// `rev-parse --verify --quiet <rev>^{commit}`: the commit `rev` names.
    Commit { rev: &'a str },
    /// `rev-list -1 --before=<before> <rev>`: the newest commit reachable
    /// from `rev` that is older than `before`.
    LastBefore { rev: &'a str, before: &'a str },
    /// `ls-remote <url> refs/heads/<branch>`: the branch's commit on the
    /// remote, `<sha>\t<ref>`; empty when it has no such branch. It reads
    /// the remote only.
    RemoteHead { url: &'a str, branch: &'a str },
    /// `diff <from> <to>` as a forge shows a PR's, whatever the config
    /// says: three lines of context and hunks kept apart
    /// (`-U3 --inter-hunk-context=0`), the default algorithm and indent
    /// heuristic, renames found among every file (`-M -l0`: with no limit
    /// git has no warning to print into the merged output), `a/` and `b/`
    /// prefixes over the whole tree, and no external diff, textconv or
    /// color.
    Diff { from: &'a str, to: &'a str },
    /// `config --get <key>`: the value the operator's effective git
    /// configuration gives `key` in `dir` (system, global, the clone's
    /// own, includes and `includeIf` followed); rc 1 when unset. Reads,
    /// never writes.
    Config { key: &'a str },
}

/// How an [`Unheld::Push`] may replace the remote branch.
#[derive(Debug, Clone, Copy)]
pub enum Force<'a> {
    /// `--force`.
    Always,
    /// `--force-with-lease=<lease>`, a `<ref>:<sha>` expectation.
    Lease(&'a str),
}

impl Unheld<'_> {
    /// Run in `dir`, a clone, holding nothing.
    pub fn run(&self, dir: &Path, timeout_s: u64) -> (i32, String) {
        let (lease, spec);
        let mut args: Vec<&str> = Vec::new();
        match *self {
            Self::Commits { range } => args.extend(["log", range, "--oneline"]),
            Self::Subject { rev } => args.extend(["log", "-1", "--format=%s", rev]),
            Self::SameTree { from, to } => {
                args.extend(["diff", "--quiet", "--no-ext-diff", from, to]);
            }
            Self::IsAncestor { ancestor, rev } => {
                args.extend(["merge-base", "--is-ancestor", ancestor, rev]);
            }
            Self::Push {
                force,
                url,
                refspec,
            } => {
                args.push("push");
                match force {
                    Force::Always => args.push("--force"),
                    Force::Lease(l) => {
                        lease = format!("--force-with-lease={l}");
                        args.push(&lease);
                    }
                }
                args.extend([url, refspec]);
            }
            Self::ChangedPaths { from, to, paths } => {
                args.extend([
                    "-c",
                    "core.quotepath=off",
                    "diff",
                    "--name-only",
                    "--no-renames",
                    from,
                    to,
                    "--",
                ]);
                args.extend(paths.iter().map(String::as_str));
            }
            Self::IsTracked { path } => args.extend(["ls-files", "--error-unmatch", "--", path]),
            Self::Commit { rev } => {
                spec = format!("{rev}^{{commit}}");
                args.extend(["rev-parse", "--verify", "--quiet", &spec]);
            }
            Self::LastBefore { rev, before } => {
                spec = format!("--before={before}");
                args.extend(["rev-list", "-1", &spec, rev]);
            }
            Self::RemoteHead { url, branch } => {
                spec = format!("refs/heads/{branch}");
                args.extend(["ls-remote", url, &spec]);
            }
            Self::Diff { from, to } => {
                args.extend([
                    "diff",
                    "--no-color",
                    "--no-ext-diff",
                    "--no-textconv",
                    "--no-relative",
                    "--src-prefix=a/",
                    "--dst-prefix=b/",
                    "-U3",
                    "--inter-hunk-context=0",
                    "--diff-algorithm=myers",
                    "--indent-heuristic",
                    "-M",
                    "-l0",
                    from,
                    to,
                    "--",
                ]);
            }
            Self::Config { key } => args.extend(["config", "--get", key]),
        }
        run_git(dir, &args, timeout_s)
    }
}

/// Every clone's [`ClonePermit`], from [`Lane::lock_every`].
pub(crate) struct EveryClone<'l> {
    held: Vec<ClonePermit<'l>>,
}

impl EveryClone<'_> {
    /// Run `f` on a blocking thread holding every clone until it returns,
    /// even if this future is dropped first, and after every command
    /// already running under one of the permits has ended.
    pub(crate) async fn blocking<R, F>(&self, f: F) -> Result<R, tokio::task::JoinError>
    where
        F: FnOnce(&[CloneHold]) -> R + Send + 'static,
        R: Send + 'static,
    {
        let holds: Vec<CloneHold> = self
            .held
            .iter()
            .map(|p| CloneHold(Arc::clone(&p.hold.0)))
            .collect();
        crate::child::spawn_blocking(move || {
            // In id order, like the permits themselves.
            let _all: Vec<_> = holds.iter().map(|h| lock(&h.0.command)).collect();
            f(&holds)
        })
        .await
    }
}

/// A runner's hold on a tree: nothing releases the tree while a lease on
/// it is live. A chain's tree ([`ClonePermit::lease`]) is kept from
/// [`crate::workspace::release_if_idle`] and the sweep; a repo's scan tree
/// ([`ClonePermit::lease_scan`]) from the sweep and from a second scan.
/// Dropped, it ends.
#[must_use = "a tree lease protects the tree only while it is held"]
pub struct TreeLease {
    clones: Clones,
    what: Leased,
}

impl TreeLease {
    /// Whether anyone but this lease holds the tree.
    pub fn shared(&self) -> bool {
        self.clones.count(self.what) > 1
    }
}

impl Drop for TreeLease {
    fn drop(&mut self) {
        let mut leases = lock(&self.clones.0.leases);
        if let Some(n) = leases.get_mut(&self.what) {
            *n -= 1;
            if *n == 0 {
                leases.remove(&self.what);
            }
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::activity::{JobStatus, reporting_job_phases};
    use crate::types::JobPhase;

    /// A store over a fresh copy of the schema-only `dev.db` with repo 1.
    async fn store(name: &str) -> Store {
        let dir = std::env::temp_dir().join(format!("clones-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join("hunter.db");
        std::fs::copy(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("dev.db"),
            &db,
        )
        .unwrap();
        let pool =
            sqlx::SqlitePool::connect_with(sqlx::sqlite::SqliteConnectOptions::new().filename(&db))
                .await
                .unwrap();
        sqlx::raw_sql(
            "INSERT INTO repos (id, name, url, path, forge, default_branch, enabled, added_at) \
             VALUES (1, 'alpha', 'https://example.com/alpha.git', '/tmp/alpha', 'github', \
             'main', 1, 1000);",
        )
        .execute(&pool)
        .await
        .unwrap();
        pool.close().await;
        Store::connect(&db).await.unwrap()
    }

    /// While the job lane waits for a clone another lane holds, its status
    /// says so, and only for as long as it waits: a job queued behind an
    /// admin duty's fetch is visible as that, not as nothing.
    #[tokio::test]
    async fn the_job_lane_shows_its_wait_for_a_held_clone() {
        let store = store("wait-shown").await;
        let held = store.test_lane().lock_clone(1).await.unwrap();
        let status = JobStatus::default();
        let waiter = tokio::spawn(reporting_job_phases(status.clone(), {
            let store = store.clone();
            async move {
                drop(store.test_lane().lock_clone(1).await.unwrap());
            }
        }));
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            while store.clone_waiters(1) == 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        let waiting = status.current().map(|a| a.phase);

        drop(held);
        waiter.await.unwrap();

        assert_eq!(waiting, Some(JobPhase::WaitingForClone));
        assert_eq!(status.current(), None);
    }
}
