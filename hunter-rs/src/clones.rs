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
    /// (`crate::workspace::fetch` says why). From no template (`--template=`):
    /// the operator's `init.templateDir` puts no hook in it, not even one
    /// the clone's own checkout would run. Then its git directory is
    /// what [`Self::reset_git_dir`] makes it, as every clone's is from
    /// startup on.
    pub fn clone_from(&self, url: &str, timeout_s: u64) -> (i32, String) {
        let dir = self.clone_dir().to_string_lossy();
        // `--` before the operands: even a URL that slipped past
        // validation cannot be read as an option here.
        let (rc, out) = crate::util::run_cmd(
            &[
                "git",
                "clone",
                "--template=",
                "--config",
                "maintenance.auto=false",
                "--",
                url,
                &dir,
            ],
            timeout_s,
        );
        if rc != 0 {
            return (rc, out);
        }
        match self.reset_git_dir(url) {
            Ok(_) => (rc, out),
            Err(e) => (1, format!("{out}\nsetting up its git directory: {e}")),
        }
    }

    /// Put the held clone's git directory back to what hunter makes it,
    /// whatever was left in it: until job repos, a worker committed in a
    /// worktree of the clone and could write its config and hooks, which
    /// the daemon's git in the clone then ran as the operator. Without
    /// running git in it (its config could name code to run), and never
    /// through a symlink:
    ///
    /// - The config is written anew ([`clone_config`]): `origin` is `url`
    ///   (the repo row's), with git's default refspec; the object format
    ///   and ref storage are kept, as the clone's objects and refs need
    ///   them; automatic maintenance is off. Of the rest, only
    ///   `user.name` and `user.email` are kept. Written beside it and
    ///   renamed over it.
    /// - The hooks, `config.worktree`, `info/attributes`, `info/grafts`
    ///   and `commondir` are removed: each makes git run code or read
    ///   another history than the clone's objects hold. Replace refs stay,
    ///   unread: the daemon's git never honours them (`--no-replace-objects`).
    ///
    /// Left as they are, and returned as notes for the log: a `shallow`
    /// file (removing it would leave commits whose parents are missing,
    /// and unshallowing needs the network; it runs no code), and an
    /// `objects/info/alternates` file (the clone may need the objects it
    /// names; no job repo is made from such a clone, [`Self::make_job_repo`]).
    ///
    /// Idempotent: a clone already so is written the same again.
    pub fn reset_git_dir(&self, url: &str) -> std::io::Result<Vec<String>> {
        let reset = reset_git_dir(&self.clone_dir().join(".git"), url);
        record_reset(
            self.clone_dir(),
            reset
                .as_ref()
                .map(|_| ())
                .map_err(|e| format!("it could not be reset: {e}")),
        );
        reset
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
        // A git that fails says something else than an object format.
        let (_, out) = self.git(&["rev-parse", "--show-object-format"], timeout_s);
        let format = out.trim();
        if !matches!(format, "sha1" | "sha256") {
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
        let objects = objects_of(self.clone_dir());
        // The one store a job repo borrows from: hunter makes no clone that
        // borrows in turn, so an alternates file there is foreign (a worker
        // of a version that showed it the clone's `.git` could write one),
        // naming stores no sandbox or jail shows. Refused, not followed or
        // removed: the clone may already rely on it.
        let foreign = objects.join("info").join("alternates");
        if std::fs::symlink_metadata(&foreign).is_ok() {
            return Err(format!(
                "{} exists: the clone borrows objects from elsewhere, which hunter's clones \
                 never do; make the clone afresh",
                foreign.display()
            ));
        }
        let alternates = tree.join(".git/objects/info/alternates");
        std::fs::write(&alternates, format!("{}\n", objects.display()))
            .map_err(|e| format!("writing {}: {e}", alternates.display()))?;
        // A shallow clone's history ends at commits whose parents it does
        // not have, which only its `shallow` file says; a job repo has no
        // such file (nor would a jail read one), so git there fails where
        // it reaches them (`log`, `merge-base`, a rebase). Refused until
        // the clone is whole: the next fetch of the repo fetches it so
        // (`crate::workspace::fetch`).
        let shallow = objects.parent().unwrap_or(&objects).join("shallow");
        if std::fs::symlink_metadata(&shallow).is_ok() {
            return Err(format!(
                "{} exists: the clone's history is cut short (made shallow before job \
                 repositories), which a job repository cannot borrow; the repo's next fetch \
                 fetches it whole",
                shallow.display()
            ));
        }
        let (rc, out) = run_git(
            tree,
            &[
                "-c",
                "maintenance.auto=false",
                // The clone is a path: git's `file` transport, which the
                // operator's config may forbid for their own fetches.
                "-c",
                "protocol.file.allow=always",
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
        if let Some(url) = origin_url(self.clone_dir(), timeout_s) {
            for (key, value) in [("remote.origin.url", url.as_str()), ORIGIN_FETCH] {
                let (rc, out) = run_git(tree, &["config", key, value], timeout_s);
                if rc != 0 {
                    return Err(failed("setting the origin remote", &out));
                }
            }
        }
        // No index extension tied to the host's view of the tree, which the
        // jail shows at another path and the worker's git may not have set
        // up: the operator's `core.untrackedCache` or `feature.manyFiles`
        // would record the host path in an untracked cache, which git
        // refuses with a warning at any other; a filesystem monitor would
        // be started on the host; a split index ties the index to a
        // second file. (`index.version` 4 is portable, and kept.)
        let mut args = vec![
            "-c",
            "advice.detachedHead=false",
            "-c",
            "core.untrackedCache=false",
            "-c",
            "core.fsmonitor=false",
            "-c",
            "core.splitIndex=false",
            "checkout",
            "--quiet",
        ];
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
        self.clear_chain_locks(origin_id);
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
            // The job repo is a path: git's `file` transport, which the
            // operator's config may forbid for their own fetches.
            "-c",
            "protocol.file.allow=always",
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

    /// Remove the ref locks (`*.lock`) under chain `origin_id`'s refs in the
    /// held clone ([`chain_root`]), which only a daemon's git writes, under
    /// the clone's hold: one there now is a leftover of a git killed with
    /// the daemon that ran it (no git outlives the hold it ran under:
    /// `util::run_cmd` waits for it, or kills its tree at the timeout),
    /// and would fail every later write of the chain's refs. Loose refs
    /// only: a lock of the clone's `packed-refs` or of a ref outside the
    /// chain's is left to git.
    fn clear_chain_locks(&self, origin_id: i64) {
        let root = objects_of(self.clone_dir())
            .parent()
            .map(|git| git.join(chain_root(origin_id)));
        let mut dirs: Vec<PathBuf> = root.into_iter().collect();
        while let Some(dir) = dirs.pop() {
            let Ok(entries) = std::fs::read_dir(&dir) else {
                continue;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                match entry.file_type() {
                    Ok(kind) if kind.is_dir() => dirs.push(path),
                    Ok(kind) if kind.is_file() && path.extension() == Some("lock".as_ref()) => {
                        tracing::warn!("removing the stale ref lock {}", path.display());
                        let _ = std::fs::remove_file(&path);
                    }
                    _ => {}
                }
            }
        }
    }

    /// Bring job repo `job` up to the held clone before an attempt runs in
    /// it (a resume, a publish retry): its `refs/remotes/origin/*` as the
    /// clone has them now, ones the clone no longer has deleted, so a
    /// resumed worker rebases onto the default branch as it is, not as it
    /// was when the tree was made; and the clone's tags it lacks. A tag the
    /// job repo has is never moved or deleted: the worker may have made it
    /// (one marking its work before a rebase), under a name of its own or
    /// one the clone also has, and the daemon cannot tell which. Its
    /// config, the worker's, is left alone: the `origin` URL set when the
    /// repo was made ([`Self::make_job_repo`]) stays, and the daemon's own
    /// git there reads the clone's as it is now ([`job_config`]). The
    /// clone's refs are read here, in the clone; the job repo is written
    /// only in its jail ([`JobRepo::change_with_input`]), its objects
    /// being the clone's already (alternates). An error says what failed;
    /// the attempt runs on the refs it has.
    pub fn refresh_job_repo(&self, job: &JobRepo, timeout_s: u64) -> Result<(), String> {
        use std::fmt::Write as _;
        const REMOTE: &str = "refs/remotes/origin/";
        const TAGS: &str = "refs/tags/";
        let failed =
            |what: &str, out: &str| format!("{what} failed: {}", crate::util::tail(out, 300));
        let (rc, out) = job.read(
            &["for-each-ref", "--format=%(refname)", REMOTE, TAGS],
            timeout_s,
        );
        if rc != 0 {
            return Err(failed("listing the job repo's refs", &out));
        }
        let (tracking, tags): (BTreeSet<&str>, BTreeSet<&str>) = out
            .lines()
            .filter(|name| name.starts_with(REMOTE) || name.starts_with(TAGS))
            .partition(|name| name.starts_with(REMOTE));
        // A tag the job repo has, or one that would clash with one it has
        // as a directory or a file (`v1` beside `v1/x`), which git refuses.
        let clashes = |name: &str| {
            tags.iter().any(|&tag| {
                tag == name
                    || name.strip_prefix(tag).is_some_and(|r| r.starts_with('/'))
                    || tag.strip_prefix(name).is_some_and(|r| r.starts_with('/'))
            })
        };
        let list = [
            "for-each-ref",
            "--format=%(objectname) %(refname)",
            REMOTE,
            TAGS,
        ];
        let (rc, out) = self.git(&list, timeout_s);
        if rc != 0 {
            return Err(failed("listing the clone's refs", &out));
        }
        let (mut updates, mut deletes) = (String::new(), String::new());
        let mut kept = BTreeSet::new();
        for line in out.lines() {
            let Some((sha, name)) = line.split_once(' ') else {
                continue;
            };
            if !is_commit_id(sha) {
                continue;
            }
            if name.starts_with(REMOTE) {
                kept.insert(name.to_owned());
                let _ = writeln!(updates, "update {name} {sha}");
            } else if name.starts_with(TAGS) && !clashes(name) {
                let _ = writeln!(updates, "create {name} {sha}");
            }
        }
        // Remote-tracking refs the clone no longer has; never a tag.
        for name in tracking {
            if !kept.contains(name) {
                let _ = writeln!(deletes, "delete {name}");
            }
        }
        // The deletes in a transaction of their own, first: a ref the clone
        // no longer has may stand where one it now has goes (`feat` deleted
        // and `feat/x` made upstream, or the other way round), and git
        // refuses to make the one while the other is deleted in the same
        // transaction, refusing the whole of it.
        for (input, what) in [(deletes, "deleting"), (updates, "updating")] {
            let (rc, out) =
                job.change_with_input(&["update-ref", "--no-deref", "--stdin"], &input, timeout_s);
            if rc != 0 {
                return Err(failed(&format!("{what} the job repo's refs"), &out));
            }
        }
        Ok(())
    }

    /// Delete every ref of chain `origin_id` in the held clone: its pin
    /// and what [`Self::snapshot`] fetched, and the private branch an
    /// engage chain of before job repos may have left
    /// (`refs/heads/hunter/tree-<origin_id>`, [`LEGACY_TREE_BRANCH`]). Its
    /// commits are then the clone's gc's, as any unreachable object. No
    /// such ref is no error; an error is what git said.
    pub fn forget_chain(&self, origin_id: i64, timeout_s: u64) -> Result<(), String> {
        self.clear_chain_locks(origin_id);
        let root = chain_root(origin_id);
        let legacy = format!("{LEGACY_TREE_BRANCH}{origin_id}");
        let (rc, out) = self.git(
            &["for-each-ref", "--format=%(refname)", &root, &legacy],
            timeout_s,
        );
        if rc != 0 {
            return Err(out);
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
            return Ok(());
        }
        let clone = self.clone_dir().to_string_lossy();
        let (rc, out) = crate::util::run_cmd_input(
            &["git", "-C", &clone, "update-ref", "--stdin"],
            &deletes,
            timeout_s,
        );
        if rc == 0 { Ok(()) } else { Err(out) }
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
/// sandbox, keeps its config. Written afresh (atomically, by rename) for
/// every jail: a reader has the old file or the new one, the same file
/// for every job repo of the clone.
fn job_config(clone: &Path, objects: &Path) -> std::io::Result<PathBuf> {
    static WRITES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    // A git that fails says something else than an object format, which
    // `job_config_text` refuses.
    let (_, out) = run_git(clone, &["rev-parse", "--show-object-format"], 30);
    let url = origin_url(clone, 30);
    let text = job_config_text(out.trim(), url.as_deref()).map_err(std::io::Error::other)?;
    let dir = objects.parent().unwrap_or(objects);
    let path = dir.join(JOB_CONFIG);
    let n = WRITES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let staged = dir.join(format!("{JOB_CONFIG}.{}.{n}", std::process::id()));
    // Said with the file, which is what the operator has to look at.
    let failed = |e: std::io::Error| {
        std::io::Error::new(e.kind(), format!("writing {}: {e}", path.display()))
    };
    std::fs::write(&staged, &text).map_err(failed)?;
    std::fs::rename(&staged, &path).map_err(|e| {
        let _ = std::fs::remove_file(&staged);
        failed(e)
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

/// The object store of hunter's clone at `clone`, which every job repo of
/// it borrows from: `.git/objects` in the clone where the clone resolves
/// to, so a job repo's alternates line and the mounts that show it agree
/// however the work root is reached (a symlinked one). Never a path a file
/// in the clone names (a gitfile, `commondir`).
pub fn objects_of(clone: &Path) -> PathBuf {
    clone
        .canonicalize()
        .unwrap_or_else(|_| clone.to_owned())
        .join(".git")
        .join("objects")
}

/// `clone`'s `remote.origin.url`, if it has one, without the credentials
/// an `http(s)` URL may carry ([`without_userinfo`]): what a job repo of it
/// names its `origin` ([`CloneHold::make_job_repo`], [`job_config`]),
/// which its worker reads. The daemon's own fetches and pushes use the
/// URL as stored, in the clone.
fn origin_url(clone: &Path, timeout_s: u64) -> Option<String> {
    let (rc, out) = run_git(clone, &["config", "--get", "remote.origin.url"], timeout_s);
    (rc == 0).then(|| without_userinfo(out.trim()))
}

/// `url` without the user and password of an `http(s)` URL
/// (`https://user:token@host/…`, a token that can usually push). Any
/// other URL as it is: an ssh one's user (`git@host:…`) is no secret.
pub fn without_userinfo(url: &str) -> String {
    let scheme = ["https://", "http://"].into_iter().find(|s| {
        url.get(..s.len())
            .is_some_and(|p| p.eq_ignore_ascii_case(s))
    });
    let Some(scheme) = scheme else {
        return url.to_owned();
    };
    let rest = &url[scheme.len()..];
    let authority = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    match rest[..authority].rfind('@') {
        Some(at) => format!("{}{}", &url[..scheme.len()], &rest[at + 1..]),
        None => url.to_owned(),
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

    /// `git <args>` in the repo, which it may not change: its stdout alone
    /// where it succeeds, which is what callers parse (a status, a commit
    /// id, a list of refs), never a warning git prints on stderr (an index
    /// extension it cannot use at the jail's path, say); its stdout and
    /// stderr where it fails, which say why.
    pub fn read(&self, args: &[&str], timeout_s: u64) -> (i32, String) {
        let command = match self.command(Access::Read, args) {
            Ok(command) => command,
            Err(failed) => return failed,
        };
        let command: Vec<&str> = command.iter().map(String::as_str).collect();
        let (rc, out, err) = crate::util::run_cmd_scoped_apart(&command, None, timeout_s);
        match rc {
            0 => (rc, out),
            _ => (jail_rc(rc, &err), out + &err),
        }
    }

    /// `git <args>` in the repo, which it may change.
    pub fn change(&self, args: &[&str], timeout_s: u64) -> (i32, String) {
        self.run(Access::Write, args, timeout_s)
    }

    /// The commit `HEAD` is at, or why not: what git or the jail said (the
    /// tail), or that `HEAD` names no commit.
    pub fn head(&self, timeout_s: u64) -> Result<String, String> {
        let (rc, out) = self.read(
            &["rev-parse", "--verify", "--quiet", "HEAD^{commit}"],
            timeout_s,
        );
        let sha = out.trim();
        if rc == 0 && is_commit_id(sha) {
            return Ok(sha.to_owned());
        }
        // `--quiet` says nothing for a `HEAD` that names no commit; the
        // jail or git that failed says why.
        let said = crate::util::tail(sha, 300);
        Err(if said.is_empty() {
            "it names no commit".to_owned()
        } else {
            said.to_owned()
        })
    }

    /// The ref `HEAD` points at (`refs/heads/<branch>`), `None` when it
    /// is detached, or what git said when it could not tell:
    /// `symbolic-ref --quiet HEAD`, which reads `HEAD` itself (no ref of
    /// that name, a tag `HEAD` say, can stand in for it) and exits 1,
    /// saying nothing, for a detached one; a jail that failed says so and
    /// exits [`JAIL_FAILED`] ([`jail_rc`]).
    pub fn head_ref(&self, timeout_s: u64) -> Result<Option<String>, String> {
        let (rc, out) = self.read(&["symbolic-ref", "--quiet", "HEAD"], timeout_s);
        match rc {
            0 => Ok(Some(out.trim().to_owned())),
            1 => Ok(None),
            _ => Err(crate::util::tail(&out, 300).to_owned()),
        }
    }

    /// Those of `commits` (revisions: `HEAD`, a commit id) this repo's
    /// jail cannot read as a commit (`cat-file -e <rev>^{commit}` failing
    /// as git does for an object it does not have, exit 128), joined by
    /// "and"; `None` when it reads every one, for a repo that is not there
    /// (no `.git` directory: nothing to read yet), and where the jail could
    /// not say (it did not start, a timeout), which says nothing of the
    /// repo.
    pub fn unreadable_commits(&self, commits: &[&str], timeout_s: u64) -> Option<String> {
        if !self.root.join(&self.name).join(".git").is_dir() {
            return None;
        }
        let unread: Vec<&str> = commits
            .iter()
            .copied()
            .filter(|rev| {
                let object = format!("{rev}^{{commit}}");
                self.read(&["cat-file", "-e", &object], timeout_s).0 == 128
            })
            .collect();
        (!unread.is_empty()).then(|| unread.join(" and "))
    }

    /// `--no-optional-locks status --porcelain`: the tree's uncommitted
    /// changes and untracked files, one per line; empty when it is clean.
    /// Without the flag `status` refreshes and rewrites the index, which
    /// the jail would refuse.
    pub fn status(&self, timeout_s: u64) -> (i32, String) {
        self.read(&["--no-optional-locks", "status", "--porcelain"], timeout_s)
    }

    /// `--no-optional-locks status --porcelain -z --no-renames
    /// --untracked-files=no --ignore-submodules=all`: the uncommitted
    /// changes to tracked files, each `XY <path>` as git lists it (`-z`: the
    /// path unquoted); untracked files and submodules are left out (a
    /// `reset --hard` does not move a submodule's checkout, which then
    /// reads as changed). Every one: no path goes on the jail's command
    /// line, which bwrap caps at 9,000 arguments, so a caller picks its own
    /// from these. What git said when it could not tell.
    pub fn tracked_status(&self, timeout_s: u64) -> Result<Vec<String>, String> {
        let args = [
            "--no-optional-locks",
            "status",
            "--porcelain",
            "-z",
            "--no-renames",
            "--untracked-files=no",
            "--ignore-submodules=all",
        ];
        let (rc, out) = self.read(&args, timeout_s);
        if rc != 0 {
            return Err(crate::util::tail(&out, 300).to_owned());
        }
        Ok(out
            .split('\0')
            .filter(|entry| !entry.is_empty())
            .map(str::to_owned)
            .collect())
    }

    /// How many commits `HEAD` has on top of `base`, or what git said
    /// when it could not tell.
    pub fn commits_on(&self, base: &str, timeout_s: u64) -> Result<usize, String> {
        let range = format!("{base}..HEAD");
        let (rc, out) = self.read(&["log", "--oneline", &range, "--"], timeout_s);
        if rc == 0 {
            Ok(out.lines().filter(|l| !l.trim().is_empty()).count())
        } else {
            Err(crate::util::tail(&out, 300).to_owned())
        }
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
        let command = match self.command(access, git_args) {
            Ok(command) => command,
            Err(failed) => return failed,
        };
        let command: Vec<&str> = command.iter().map(String::as_str).collect();
        let (rc, out) = crate::util::run_cmd_scoped(&command, input, timeout_s);
        (jail_rc(rc, &out), out)
    }

    /// The command line of `git <git_args>` in the repo's jail, or what a
    /// run of it returns when there is none: a tree that is not its own
    /// (rc 128), a jail that cannot be made (127).
    fn command(&self, access: Access, git_args: &[&str]) -> Result<Vec<String>, (i32, String)> {
        self.own_tree().map_err(|e| (128, e))?;
        let (jail, _) = self
            .jail(access)
            .map_err(|e| (JAIL_FAILED, e.to_string()))?;
        let mut command = Self::git_in(jail);
        command.extend(git_args.iter().map(|&a| a.to_owned()));
        Ok(command)
    }
}

/// Why no git of the daemon's runs in the clone at `dir`, whose git
/// directory is not reset (`why`, [`unreset`]).
pub fn refused_unreset(dir: &Path, why: &str) -> String {
    format!(
        "{}: hunter runs no git there until its git directory is reset ({why}); fix what keeps \
         it (a directory hunter cannot write, say) and restart",
        dir.display()
    )
}

/// What a jailed git's exit code `rc` says, given its stderr (or its
/// output) `said`: [`JAIL_FAILED`] when the jail itself failed (bwrap,
/// setpriv or env, which start git, each say so first in their own name,
/// and bwrap and setpriv exit 1 as git does for many answers: a detached
/// `HEAD`, "not an ancestor", "differs"), else `rc`. So no caller takes
/// the jail's failure for one of git's answers.
fn jail_rc(rc: i32, said: &str) -> i32 {
    let jail = ["bwrap: ", "setpriv: ", "env: "]
        .iter()
        .any(|wrapper| said.starts_with(wrapper));
    if rc != 0 && jail { JAIL_FAILED } else { rc }
}

/// The exit code of a jailed command whose jail failed ([`jail_rc`]), as
/// of one that could not be made (`JobRepo::command`).
const JAIL_FAILED: i32 = 127;

/// `git -C <dir> <args>`, as the daemon, never honouring replace refs: a
/// worker's `git replace`, in a worktree of the clone before job repos,
/// would make it judge a tree or an ancestry by other objects than the
/// ones it pushes ([`CloneHold::reset_git_dir`]).
fn run_git(dir: &Path, args: &[&str], timeout_s: u64) -> (i32, String) {
    if let Some(why) = unreset(dir) {
        return (128, refused_unreset(dir, &why));
    }
    let dir = dir.to_string_lossy();
    let mut command = Vec::with_capacity(args.len() + 4);
    command.extend(["git", "--no-replace-objects", "-C", &dir]);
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
    /// `-c core.quotepath=off diff --name-only -z --no-renames <from> <to>
    /// -- <paths>`: each path ended by a NUL, unquoted. `--no-renames`:
    /// rename detection is the one thing that warns on stderr while
    /// succeeding, and the command's two streams are merged. A watched file
    /// renamed away still shows, as its old path.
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
    /// `grep -z -F -a -e filter=lfs <commit> -- :(glob)**/.gitattributes`:
    /// the lines of every `.gitattributes` in `commit`'s tree, in any
    /// directory, that name `filter=lfs`, each as `<commit>:<path>\0<line>`;
    /// rc 1 when none does. Submodules are not searched.
    LfsAttributeLines { commit: &'a str },
}

/// [`Unheld::LfsAttributeLines`]'s command before its commit, its output
/// pinned against the operator's config and the repo's attributes: no
/// color, line number or column (`grep.lineNumber`, `grep.column` would
/// put them between path and line), paths from the top (`grep.fullName`),
/// no textconv, no submodules (`submodule.recurse`), a fixed string
/// whatever `grep.patternType` says, and every file read as text (`-a`:
/// with `-I`, a `* -diff` or `* binary` covering `.gitattributes` itself
/// would hide it).
const LFS_GREP: [&str; 12] = [
    "grep",
    "--no-color",
    "--no-line-number",
    "--no-column",
    "--full-name",
    "--no-textconv",
    "--no-recurse-submodules",
    "-z",
    "-F",
    "-a",
    "-e",
    "filter=lfs",
];

/// Where the tree of `commit` in `clone` uses Git LFS: the first
/// `.gitattributes`, in any directory, with a line assigning
/// `filter=lfs` (a macro defining it, `[attr]lfs filter=lfs`, counts; a
/// comment, `-filter` or `!filter` does not), by its path. Read from the
/// repo's content at that commit, not from anyone's git config. A repo
/// that uses LFS gets no worker: hunter's workers would see pointer files
/// as the content, or commit the content in place of the pointers. An
/// error when git cannot say (the commit missing, git failing), which is
/// not "no LFS". A submodule's own `.gitattributes` is not read.
pub fn uses_lfs(clone: &Path, commit: &str) -> Result<Option<String>, String> {
    let (rc, out) = Unheld::LfsAttributeLines { commit }.run(clone, 60);
    match rc {
        0 => Ok(out.lines().find_map(|hit| {
            let (file, line) = hit.split_once('\0')?;
            assigns_lfs(line).then(|| {
                file.split_once(':')
                    .map_or(file, |(_, path)| path)
                    .to_owned()
            })
        })),
        1 => Ok(None),
        _ => Err(format!(
            "reading {commit}'s .gitattributes failed: {}",
            crate::util::tail(&out, 300)
        )),
    }
}

/// Whether the `.gitattributes` line `line` assigns `filter=lfs` to its
/// pattern (or a macro: `[attr]name` is a pattern here): a blank line or
/// a comment does not, nor a pattern that only names it (quoted patterns
/// are C-style, so a quote inside one is escaped), nor `-filter` or
/// `!filter`.
fn assigns_lfs(line: &str) -> bool {
    let line = line.trim_start();
    if line.starts_with('#') {
        return false;
    }
    let attributes = if let Some(quoted) = line.strip_prefix('"') {
        let mut escaped = false;
        let end = quoted.char_indices().find_map(|(i, c)| {
            let closes = !escaped && c == '"';
            escaped = !escaped && c == '\\';
            closes.then_some(i + 1)
        });
        end.map_or("", |end| &quoted[end..])
    } else {
        line.split_once(char::is_whitespace)
            .map_or("", |(_, rest)| rest)
    };
    attributes.split_whitespace().any(|a| a == "filter=lfs")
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
                    "-z",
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
            Self::LfsAttributeLines { commit } => {
                args.extend(LFS_GREP);
                args.extend([commit, "--", ":(glob)**/.gitattributes"]);
            }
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

/// [`CloneHold::reset_git_dir`]'s work in `git_dir`: every step tried,
/// whatever another did, each that failed named in the error.
fn reset_git_dir(git_dir: &Path, url: &str) -> std::io::Result<Vec<String>> {
    if !std::fs::symlink_metadata(git_dir)?.is_dir() {
        return Err(std::io::Error::other(".git is not a directory"));
    }
    let mut failed = Vec::new();
    let mut step = |what: &str, done: std::io::Result<()>| {
        if let Err(e) = done {
            failed.push(format!("{what}: {e}"));
        }
    };
    step("writing its config", write_clone_config(git_dir, url));
    for gone in ["hooks", "config.worktree", "commondir"] {
        step(gone, crate::trees::remove(&git_dir.join(gone)));
    }
    let info = git_dir.join("info");
    if std::fs::symlink_metadata(&info).is_ok_and(|m| !m.is_dir()) {
        step("info", crate::trees::remove(&info));
    } else {
        for gone in ["info/attributes", "info/grafts"] {
            step(gone, crate::trees::remove(&git_dir.join(gone)));
        }
    }
    if !failed.is_empty() {
        return Err(std::io::Error::other(failed.join("; ")));
    }
    let mut notes = Vec::new();
    if std::fs::symlink_metadata(git_dir.join("shallow")).is_ok() {
        notes.push("it is shallow (left so)".to_owned());
    }
    if std::fs::symlink_metadata(git_dir.join("objects/info/alternates")).is_ok() {
        notes.push("it borrows objects (alternates, left so); it gets no job".to_owned());
    }
    Ok(notes)
}

/// Write the config [`clone_config`] makes of the one in `git_dir`
/// beside it, and rename it over that one (a directory there removed
/// first, with all in it).
fn write_clone_config(git_dir: &Path, url: &str) -> std::io::Result<()> {
    use std::io::Write;
    let config = git_dir.join("config");
    let old = read_no_follow(&config)?;
    let text = clone_config(&String::from_utf8_lossy(&old), url)?;
    let temp = git_dir.join("config.hunter");
    crate::trees::remove(&temp)?;
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temp)?;
    file.write_all(text.as_bytes())?;
    file.sync_all()?;
    if std::fs::symlink_metadata(&config).is_ok_and(|m| m.is_dir()) {
        crate::trees::remove(&config)?;
    }
    std::fs::rename(&temp, &config)
}

/// The clones' git directories as this process knows them
/// ([`CloneHold::reset_git_dir`]), by the path the store gives each
/// (`Store::clone_dir`): reset, or why their
/// reset failed; and, once the daemon has said so at startup
/// ([`await_resets`]), where its clones are, every one there counting as
/// not reset until it is. No git of the daemon's runs in a clone that is
/// not ([`run_git`]), and its jobs, fetches and sweeps are refused
/// ([`unreset`]).
#[derive(Default)]
struct Resets {
    /// The directory of the daemon's clones (`<workRoot>/repos`).
    clones: Option<PathBuf>,
    /// Each clone reset or not, and why not.
    known: HashMap<PathBuf, Result<(), String>>,
}

static RESETS: std::sync::LazyLock<Mutex<Resets>> = std::sync::LazyLock::new(Mutex::default);

/// What [`unreset`] says of a clone the daemon has not reset since it
/// started ([`await_resets`]).
const NOT_RESET_YET: &str = "not reset yet since the daemon started";

/// Until this process has reset it ([`CloneHold::reset_git_dir`], which
/// startup runs for every clone, `workspace::quiet_clones`, and
/// [`CloneHold::clone_from`] for every one it makes), no git of the
/// daemon's runs in a clone in `clones` (its `<workRoot>/repos`), which is
/// made if missing: what a worker of an earlier version left in a clone's
/// git directory (a hook, `core.fsmonitor`) never runs as the operator,
/// whatever startup step comes first. Said once, by the daemon, before any
/// git there.
pub fn await_resets(clones: &Path) {
    lock(&RESETS).clones = Some(clones.to_owned());
}

/// Record that the clone at `dir` was reset, or why not.
fn record_reset(dir: &Path, reset: Result<(), String>) {
    lock(&RESETS).known.insert(dir.to_owned(), reset);
}

/// Why the clone at `dir` does not have the git directory hunter makes:
/// its reset failed ([`CloneHold::reset_git_dir`]), or it has not been
/// reset since the daemon started ([`await_resets`]). No git of the
/// daemon's runs there then. `None` for a clone not there (not made yet,
/// or removed): nothing in it can run, and the one that is made is reset
/// as it is ([`CloneHold::clone_from`]).
pub fn unreset(dir: &Path) -> Option<String> {
    if std::fs::symlink_metadata(dir).is_err() {
        return None;
    }
    let resets = lock(&RESETS);
    match resets.known.get(dir) {
        Some(known) => known.clone().err(),
        None => resets
            .clones
            .as_ref()
            .filter(|clones| dir.parent() == Some(clones.as_path()))
            .map(|_| NOT_RESET_YET.to_owned()),
    }
}

/// How [`read_no_follow`] opens a file: a symlink is not followed, and a
/// fifo is not waited on.
const NO_FOLLOW_NO_WAIT: i32 = libc::O_NOFOLLOW | libc::O_NONBLOCK;

/// `path`'s bytes, read as itself: empty when it is missing or is not a
/// plain file (a symlink is never followed, a fifo never waited on).
fn read_no_follow(path: &Path) -> std::io::Result<Vec<u8>> {
    use std::io::Read;
    use std::os::unix::fs::OpenOptionsExt;
    let opened = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(NO_FOLLOW_NO_WAIT)
        .open(path);
    let mut file = match opened {
        Ok(file) => file,
        Err(e) if matches!(e.raw_os_error(), Some(libc::ENOENT | libc::ELOOP)) => {
            return Ok(Vec::new());
        }
        Err(e) => return Err(e),
    };
    if !file.metadata()?.is_file() {
        return Ok(Vec::new());
    }
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    Ok(bytes)
}

/// The extensions a clone's config keeps ([`clone_config`]): what its
/// objects and refs are stored as, without which git cannot read them.
const KEPT_EXTENSIONS: [&str; 3] = ["objectformat", "compatobjectformat", "refstorage"];

/// The config hunter writes for its clone of `url`
/// ([`CloneHold::reset_git_dir`]), keeping of `old` (the config there
/// was) only its [`KEPT_EXTENSIONS`] and `user.name`/`user.email`. An
/// `old` that cannot be parsed keeps nothing: git could not have read it
/// either. An `origin` other than `url` there stays: the directory is a
/// clone of another repository, which syncing it refuses to work in
/// (`scheduler::ORIGIN_MISMATCH`), not one to fetch `url` into.
fn clone_config(old: &str, url: &str) -> std::io::Result<String> {
    use std::fmt::Write as _;
    let entries = parse_config(old).unwrap_or_default();
    let origin = entries
        .iter()
        .rev()
        .find(|e| e.section == "remote" && e.sub.as_deref() == Some("origin") && e.key == "url")
        .and_then(|e| e.value.as_deref())
        .unwrap_or(url);
    let url = quoted_value(origin)
        .ok_or_else(|| std::io::Error::other("the repo's URL cannot be written to a config"))?;
    let value = |section: &str, key: &str| {
        entries
            .iter()
            .rev()
            .find(|e| e.section == section && e.sub.is_none() && e.key == key)
            .and_then(|e| e.value.as_deref())
    };
    let extensions: Vec<(&str, &str)> = KEPT_EXTENSIONS
        .iter()
        .filter_map(|&key| {
            value("extensions", key)
                .filter(|v| {
                    !v.is_empty() && v.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
                })
                .map(|v| (key, v))
        })
        .collect();
    let mut text = format!(
        "[core]\n\trepositoryformatversion = {}\n\tfilemode = true\n\tbare = false\n\t\
         logallrefupdates = true\n",
        u8::from(!extensions.is_empty())
    );
    if !extensions.is_empty() {
        text.push_str("[extensions]\n");
        for (key, value) in extensions {
            let _ = writeln!(text, "\t{key} = {value}");
        }
    }
    let _ = write!(
        text,
        "[remote \"origin\"]\n\turl = {url}\n\tfetch = +refs/heads/*:refs/remotes/origin/*\n\
         [maintenance]\n\tauto = false\n"
    );
    let user: Vec<(&str, String)> = ["name", "email"]
        .into_iter()
        .filter_map(|key| value("user", key).and_then(quoted_value).map(|v| (key, v)))
        .collect();
    if !user.is_empty() {
        text.push_str("[user]\n");
        for (key, value) in user {
            let _ = writeln!(text, "\t{key} = {value}");
        }
    }
    Ok(text)
}

/// `value` as a quoted config value, or `None` when it holds a control
/// character no config line can.
fn quoted_value(value: &str) -> Option<String> {
    if value.chars().any(char::is_control) {
        return None;
    }
    Some(format!(
        "\"{}\"",
        value.replace('\\', "\\\\").replace('"', "\\\"")
    ))
}

/// One `key = value` of a git config file, as [`parse_config`] reads it:
/// the section and key lowercased, the subsection as written (lowercased
/// in the old `[section.sub]` form), a bare key's value `None`.
#[derive(Debug, PartialEq, Eq)]
struct ConfigEntry {
    section: String,
    sub: Option<String>,
    key: String,
    value: Option<String>,
}

/// The entries of git config `text`, as git reads them (quotes, escapes,
/// comments, continued lines), or `None` for a file git would refuse.
/// No `include` is followed.
fn parse_config(text: &str) -> Option<Vec<ConfigEntry>> {
    let mut chars = text.chars().peekable();
    let mut entries = Vec::new();
    let mut section: Option<(String, Option<String>)> = None;
    while let Some(c) = chars.next() {
        if c.is_whitespace() {
            continue;
        }
        if c == '#' || c == ';' {
            skip_line(&mut chars);
            continue;
        }
        if c == '[' {
            section = Some(parse_header(&mut chars)?);
            continue;
        }
        if !c.is_ascii_alphabetic() {
            return None;
        }
        let (name, sub) = section.clone()?;
        let mut key = String::from(c.to_ascii_lowercase());
        while let Some(c) = chars.next_if(|c| c.is_ascii_alphanumeric() || *c == '-') {
            key.push(c.to_ascii_lowercase());
        }
        while chars.next_if(|c| matches!(c, ' ' | '\t')).is_some() {}
        let value = match chars.peek() {
            Some('=') => {
                chars.next();
                Some(parse_value(&mut chars)?)
            }
            None | Some('\n' | '\r' | '#' | ';') => None,
            Some(_) => return None,
        };
        entries.push(ConfigEntry {
            section: name,
            sub,
            key,
            value,
        });
    }
    Some(entries)
}

/// The characters of a config file being read ([`parse_config`]).
type ConfigChars<'a> = std::iter::Peekable<std::str::Chars<'a>>;

/// Skip the rest of the line, its newline included.
fn skip_line(chars: &mut ConfigChars<'_>) {
    for c in chars.by_ref() {
        if c == '\n' {
            break;
        }
    }
}

/// A section header, just past its `[`: the section's name and
/// subsection (`[name "sub"]`, or the old `[name.sub]`, lowercased).
fn parse_header(chars: &mut ConfigChars<'_>) -> Option<(String, Option<String>)> {
    let mut name = String::new();
    while let Some(c) = chars.next_if(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '.')) {
        name.push(c.to_ascii_lowercase());
    }
    let (name, mut sub) = match name.split_once('.') {
        Some((name, sub)) => (name.to_owned(), Some(sub.to_owned())),
        None => (name, None),
    };
    if sub.is_none() && chars.next_if(|c| matches!(c, ' ' | '\t')).is_some() {
        while chars.next_if(|c| matches!(c, ' ' | '\t')).is_some() {}
        if chars.next() != Some('"') {
            return None;
        }
        let mut quoted = String::new();
        loop {
            match chars.next()? {
                '"' => break,
                '\\' => quoted.push(chars.next()?),
                '\n' => return None,
                c => quoted.push(c),
            }
        }
        sub = Some(quoted);
    }
    (chars.next() == Some(']') && !name.is_empty()).then_some((name, sub))
}

/// A value, just past its `=`: surrounding blanks dropped, quotes joining,
/// escapes and continued lines read as git reads them, a comment ending
/// it. `None` for a quote left open or an escape git does not know.
fn parse_value(chars: &mut ConfigChars<'_>) -> Option<String> {
    let (mut value, mut blanks, mut quoted, mut started) =
        (String::new(), String::new(), false, false);
    while let Some(c) = chars.next() {
        match c {
            // A line's end ends the value; one inside quotes leaves them
            // open, which is refused below.
            '\n' => break,
            '\\' => {
                let escaped = match chars.next()? {
                    '\n' => None,
                    'n' => Some('\n'),
                    't' => Some('\t'),
                    'b' => Some('\u{8}'),
                    '"' => Some('"'),
                    '\\' => Some('\\'),
                    _ => return None,
                };
                if let Some(escaped) = escaped {
                    value.push_str(&std::mem::take(&mut blanks));
                    value.push(escaped);
                    started = true;
                }
            }
            '"' => {
                value.push_str(&std::mem::take(&mut blanks));
                quoted = !quoted;
                started = true;
            }
            '#' | ';' if !quoted => {
                skip_line(chars);
                break;
            }
            // Inside quotes too: a blank there is followed by the closing
            // quote or more, which keep it; only one after the value goes.
            ' ' | '\t' | '\r' => {
                if started {
                    blanks.push(c);
                }
            }
            c => {
                value.push_str(&std::mem::take(&mut blanks));
                value.push(c);
                started = true;
            }
        }
    }
    (!quoted).then_some(value)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    /// Once the daemon awaits the resets, each clone in its directory is
    /// not reset until its own reset is recorded, and only that clone's
    /// reset or failure counts for it; nothing elsewhere is held back.
    #[test]
    fn each_clone_is_unreset_until_its_own_reset() {
        let dir = std::env::temp_dir().join(format!("hunter-unreset-{}", std::process::id()));
        let clones = dir.join("repos");
        let (a, b) = (clones.join("repo-1"), clones.join("repo-2"));
        let (missing, elsewhere) = (clones.join("repo-3"), dir.join("repo-1"));
        for made in [&a, &b, &elsewhere] {
            std::fs::create_dir_all(made).unwrap();
        }
        assert_eq!(unreset(&a), None, "nothing is awaited yet");

        await_resets(&clones);

        assert_eq!(unreset(&a).as_deref(), Some(NOT_RESET_YET));
        assert_eq!(unreset(&b).as_deref(), Some(NOT_RESET_YET));
        assert_eq!(unreset(&missing), None, "no clone there: nothing to reset");
        assert_eq!(unreset(&clones), None, "the directory itself is no clone");
        assert_eq!(unreset(&elsewhere), None);
        record_reset(&a, Ok(()));
        assert_eq!(unreset(&a), None);
        assert_eq!(unreset(&b).as_deref(), Some(NOT_RESET_YET));
        record_reset(&b, Err("why".to_owned()));
        assert_eq!(unreset(&b).as_deref(), Some("why"));
        assert_eq!(unreset(&a), None);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// An entry as `(section, sub, key, value)`, for comparing.
    type Entry = (String, Option<String>, String, Option<String>);

    /// `(section, sub, key, value)` of each entry, for comparing.
    fn entries(text: &str) -> Option<Vec<Entry>> {
        parse_config(text).map(|entries| {
            entries
                .into_iter()
                .map(|e| (e.section, e.sub, e.key, e.value))
                .collect()
        })
    }

    fn entry(section: &str, sub: Option<&str>, key: &str, value: Option<&str>) -> Entry {
        (
            section.to_owned(),
            sub.map(str::to_owned),
            key.to_owned(),
            value.map(str::to_owned),
        )
    }

    /// A config file reads as git reads it: comments anywhere (one at the
    /// end with no newline), names case-insensitive, quoted subsections
    /// with escapes and the old `[name.sub]` form, a key alone, a key on
    /// its header's line, quotes joining, escapes, continued lines, CRLF
    /// line ends, blanks inside kept and around dropped.
    #[test]
    fn a_config_file_reads_as_git_reads_it() {
        let text = "# comment\n; another\n[core]\n\tbare = false ; inline\n\
                    \trepositoryFormatVersion=1\r\n[Remote \"origin\"]\n\
                    \turl = \"https://h/x\" # after\n[user]\n\tname = \"A \\\"B\\\" C\"  \n\
                    \temail = a@b \\\n\tcontinued\n\tflag\n[section.Sub]\n\tkey-x = v w\t \n\
                    \tesc = a\\tb\\nc\\bd\\\\e\n\tq = \"\" b\n\tz = \\\" a\n\tin = \"x;y #z\"\n\
                    [a\t\"q\\\\\\\"x\"] k = 1\n# eof comment";
        assert_eq!(
            entries(text),
            Some(vec![
                entry("core", None, "bare", Some("false")),
                entry("core", None, "repositoryformatversion", Some("1")),
                entry("remote", Some("origin"), "url", Some("https://h/x")),
                entry("user", None, "name", Some("A \"B\" C")),
                entry("user", None, "email", Some("a@b \tcontinued")),
                entry("user", None, "flag", None),
                entry("section", Some("sub"), "key-x", Some("v w")),
                entry("section", Some("sub"), "esc", Some("a\tb\nc\u{8}d\\e")),
                entry("section", Some("sub"), "q", Some(" b")),
                entry("section", Some("sub"), "z", Some("\" a")),
                entry("section", Some("sub"), "in", Some("x;y #z")),
                entry("a", Some("q\\\"x"), "k", Some("1")),
            ])
        );
    }

    /// What git refuses to read is no config: a key before any section, a
    /// quote left open, an unknown escape, a header not closed, a name and
    /// a subsection with no quotes, a subsection over two lines, a
    /// character no key has.
    #[test]
    fn a_config_git_refuses_is_none() {
        for bad in [
            "k = v\n[s]\n",
            "[s]\nk = \"abc\n",
            "[s]\nk = \"abc",
            "[s]\nk = a\\q\n",
            "[s\nk = v\n",
            "[s x]\n",
            "[s \"x\ny\"]\n",
            "[s]\nk! = v\n",
            "[s]\n!k = v\n",
            "[]\n",
        ] {
            assert_eq!(entries(bad), None, "{bad:?}");
        }
    }

    /// What a clone's config keeps of the one there was: the object format
    /// and ref storage it names (valid values only), the committer (the
    /// last value of each, of `[user]` itself), an `origin` other than the
    /// row's URL; nothing else, not another remote's URL nor `origin`'s
    /// push URL.
    #[test]
    fn a_clones_config_keeps_only_what_hunter_names() {
        let old = "[core]\n\trepositoryformatversion = 1\n\thooksPath = /x\n\
                   [extensions]\n\tobjectFormat = sha256\n\trefStorage = reftable\n\
                   \tworktreeConfig = true\n\tcompatObjectFormat = \"sha1;x\"\n\
                   [user]\n\tname = First\n\tname = Last\n\temail = a@b\n\
                   [user \"elsewhere\"]\n\temail = no@where\n\
                   [remote \"upstream\"]\n\turl = https://elsewhere/u\n\
                   [remote \"origin\"]\n\tpushurl = https://elsewhere/p\n\
                   [branch \"origin\"]\n\turl = https://elsewhere/b\n";
        let written = entries(&clone_config(old, "https://h/r.git").unwrap()).unwrap();
        let value = |section: &str, sub: Option<&str>, key: &str| {
            written
                .iter()
                .find(|e| e.0 == section && e.1.as_deref() == sub && e.2 == key)
                .and_then(|e| e.3.clone())
        };
        assert_eq!(
            value("core", None, "repositoryformatversion").as_deref(),
            Some("1")
        );
        assert_eq!(
            value("extensions", None, "objectformat").as_deref(),
            Some("sha256")
        );
        assert_eq!(
            value("extensions", None, "refstorage").as_deref(),
            Some("reftable")
        );
        assert_eq!(value("extensions", None, "worktreeconfig"), None);
        assert_eq!(value("extensions", None, "compatobjectformat"), None);
        assert_eq!(value("core", None, "hookspath"), None);
        assert_eq!(value("user", None, "name").as_deref(), Some("Last"));
        assert_eq!(value("user", None, "email").as_deref(), Some("a@b"));
        assert_eq!(
            value("remote", Some("origin"), "url").as_deref(),
            Some("https://h/r.git")
        );
        assert_eq!(value("remote", Some("origin"), "pushurl"), None);
        assert_eq!(value("maintenance", None, "auto").as_deref(), Some("false"));

        let other = "[remote \"origin\"]\n\turl = https://other/o.git\n";
        let kept = entries(&clone_config(other, "https://h/r.git").unwrap()).unwrap();
        assert!(kept.contains(&entry(
            "remote",
            Some("origin"),
            "url",
            Some("https://other/o.git")
        )));
    }

    /// With no extension worth keeping (an empty value, a name hunter does
    /// not keep), the config is a plain version 0 repository's, with no
    /// `[extensions]` at all; a committer whose name holds a line break is
    /// not kept.
    #[test]
    fn a_clones_config_without_extensions_is_version_0() {
        let old = "[extensions]\n\tobjectFormat =\n\tpartialClone = origin\n\
                   [user]\n\tname = a\\nb\n";
        let text = clone_config(old, "git@h:r.git").unwrap();
        let written = entries(&text).unwrap();
        assert!(written.contains(&entry("core", None, "repositoryformatversion", Some("0"))));
        assert!(!written.iter().any(|e| e.0 == "extensions" || e.0 == "user"));
        assert!(!text.contains("[extensions]"), "{text}");
    }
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
