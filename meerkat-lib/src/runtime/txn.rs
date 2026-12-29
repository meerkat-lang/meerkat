//! Transaction ID and per-variable lock state for the `Manager`

use crate::net::{Address, ServiceNetId};
use crate::runtime::ast::Value;
use crate::runtime::interner::Symbol;
use serde::{Deserialize, Serialize};
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::sync::Mutex;
use web_time::{SystemTime, UNIX_EPOCH};

/// The one lock a waiting transaction wants, by service and member name.
/// Granting it re-runs the acquisition
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Want {
    Read(Symbol, Symbol),
    /// A write lock, on a member a code update may introduce if `true`
    Write(Symbol, Symbol, bool),
    Service(Symbol),
}

impl Want {
    /// The service whose lock it is, or whose member's
    pub fn service(self) -> Symbol {
        match self {
            Want::Read(service, _) | Want::Write(service, _, _) | Want::Service(service) => service,
        }
    }
}

/// A globally unique transaction identifier represented by `TxnId`
///
/// Per the `Historiographer` design, a `tid` is a (unique node
/// identifier, timestamp) pair. The timestamp is nanoseconds since
/// the Unix epoch; the `node_id` makes IDs from different nodes
/// distinct and serves as the age tiebreaker. Serializable so it
/// can travel in cross-node messages
///
/// Age (for wait-die): older = smaller timestamp, with `node_id` as
/// tiebreaker. Higher `iteration` = higher priority among retries
/// of the same transaction
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct TxnId {
    /// Creation time as nanoseconds since the Unix epoch, used as a
    /// logical clock: monotonically increasing per node so two
    /// transactions minted in the same wall-clock tick still get
    /// distinct IDs
    pub timestamp: u128,
    /// (Probabilistically) unique identifier of the originating node
    pub node_id: u64,
    /// Incremented on retry so retried transactions gain priority
    pub iteration: u32,
}

/// Last nanosecond timestamp handed out as a `TxnId` on this process
///
/// Acts as a logical clock: if the wall clock has not advanced past
/// it, we bump by one so two transactions in the same tick still
/// get distinct (and ordered) IDs
/// This guarantees uniqueness on a node, which matters because
/// `TxnId` aliases lock owners and keys participant-held transaction
/// state
static LAST_TXN_NANOS: Mutex<u128> = Mutex::new(0);

impl TxnId {
    /// Create a new, node-unique transaction ID originating from the given node
    pub fn new(node_id: u64) -> Self {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        // Claim a timestamp strictly greater than any previously issued
        // one, even if the clock repeated or went backwards. A clock
        // error (`now == 0`) can no longer cause a collision because we
        // still take `last + 1`
        let timestamp = {
            let mut last = LAST_TXN_NANOS.lock().unwrap_or_else(|e| e.into_inner());
            let ts = now.max(*last + 1);
            *last = ts;
            ts
        };
        TxnId {
            timestamp,
            node_id,
            iteration: 0,
        }
    }

    /// Return a new `TxnId` with the same timestamp/node but higher
    /// iteration, for use when retrying an aborted transaction
    pub fn retry(&self) -> Self {
        TxnId {
            timestamp: self.timestamp,
            node_id: self.node_id,
            iteration: self.iteration + 1,
        }
    }
}

impl PartialOrd for TxnId {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for TxnId {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        // Age ordering: older `timestamp` = smaller = higher priority, with
        // `node_id` as the tiebreaker. Higher `iteration` = higher priority among
        // retries of the same transaction
        self.timestamp
            .cmp(&other.timestamp)
            .then(self.node_id.cmp(&other.node_id))
            .then(other.iteration.cmp(&self.iteration))
    }
}

/// Per-variable lock state used by the `Manager`
///
/// Multiple readers are allowed simultaneously; writers are exclusive
#[derive(Debug, Clone)]
pub enum VarLock {
    Unlocked,
    ReadLocked(HashSet<TxnId>),
    WriteLocked(TxnId),
}

impl Default for VarLock {
    fn default() -> Self {
        Self::new()
    }
}

impl VarLock {
    pub fn new() -> Self {
        VarLock::Unlocked
    }

    pub(crate) fn is_held_by(&self, txn_id: &TxnId) -> bool {
        match self {
            VarLock::Unlocked => false,
            VarLock::ReadLocked(readers) => readers.contains(txn_id),
            VarLock::WriteLocked(writer) => writer == txn_id,
        }
    }

    /// Try to acquire a read lock, succeeding unless write-locked
    pub fn try_read(&mut self, txn_id: &TxnId) -> bool {
        match self {
            VarLock::Unlocked => {
                let mut set = HashSet::new();
                set.insert(txn_id.clone());
                *self = VarLock::ReadLocked(set);
                true
            }
            VarLock::ReadLocked(set) => {
                set.insert(txn_id.clone());
                true
            }
            VarLock::WriteLocked(_) => false,
        }
    }

    /// Try to acquire an exclusive write lock, failing if any lock is held
    pub fn try_write(&mut self, txn_id: &TxnId) -> bool {
        match self {
            VarLock::Unlocked => {
                *self = VarLock::WriteLocked(txn_id.clone());
                true
            }
            VarLock::ReadLocked(_) | VarLock::WriteLocked(_) => false,
        }
    }

    /// Release a read lock held by `txn_id`
    pub fn release_read(&mut self, txn_id: &TxnId) {
        if let VarLock::ReadLocked(set) = self {
            set.remove(txn_id);
            if set.is_empty() {
                *self = VarLock::Unlocked;
            }
        }
    }

    /// Release the write lock if currently held by `txn_id`
    pub fn release_write(&mut self, txn_id: &TxnId) {
        if matches!(self, VarLock::WriteLocked(tid) if tid == txn_id) {
            *self = VarLock::Unlocked;
        }
    }

    /// Upgrade a read lock held solely by `txn_id` to a write lock
    ///
    /// Needed for read-then-write patterns (e.g., `x = x + 1`)
    /// Returns `true` if upgrade succeeded or variable is already
    /// write-locked by `txn_id`
    pub fn upgrade_to_write(&mut self, txn_id: &TxnId) -> bool {
        match self {
            VarLock::ReadLocked(set) if set.len() == 1 && set.contains(txn_id) => {
                *self = VarLock::WriteLocked(txn_id.clone());
                true
            }
            VarLock::WriteLocked(tid) if tid == txn_id => true,
            VarLock::Unlocked => false,
            VarLock::ReadLocked(_) | VarLock::WriteLocked(_) => false,
        }
    }

    /// Release any lock (read or write) held by `txn_id`
    pub fn release(&mut self, txn_id: &TxnId) {
        match self {
            VarLock::ReadLocked(_) => self.release_read(txn_id),
            VarLock::WriteLocked(_) => self.release_write(txn_id),
            VarLock::Unlocked => {}
        }
    }

    /// Return the oldest transaction holding this lock (if any) that is not `ignore_tid`
    pub fn oldest_other_holder(&self, ignore_tid: &TxnId) -> Option<TxnId> {
        match self {
            VarLock::Unlocked => None,
            VarLock::ReadLocked(set) => set.iter().filter(|tid| *tid != ignore_tid).min().cloned(),
            VarLock::WriteLocked(tid) => {
                if tid != ignore_tid {
                    Some(tid.clone())
                } else {
                    None
                }
            }
        }
    }
}
pub type VClock = HashMap<(Symbol, Symbol), u64>;
pub type Sources = HashSet<(Symbol, Symbol)>;

/// Declaration versions selected by a value. Keys use service identities and
/// member names, never the receiving node's interner. Missing keys mean the
/// value does not depend on that declaration, rather than generation zero.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct CodeVersions {
    /// Code that actually contributes to this reactive value.
    pub reads: std::collections::BTreeMap<String, u64>,
    /// Patches this value has observed, including their other declarations.
    /// These are lower bounds, not dependencies: an unchanged producer can
    /// still combine with a later version of a sibling from an earlier patch.
    pub history: std::collections::BTreeMap<String, u64>,
}

impl CodeVersions {
    pub fn new() -> Self {
        Self::default()
    }

    pub(crate) fn installed(
        name: String,
        generation: u64,
        history: std::collections::BTreeMap<String, u64>,
    ) -> Self {
        Self {
            reads: [(name, generation)].into(),
            history,
        }
    }

    pub(crate) fn latest(&self) -> u64 {
        self.history.values().copied().max().unwrap_or(0)
    }
}

impl<const N: usize> From<[(String, u64); N]> for CodeVersions {
    fn from(entries: [(String, u64); N]) -> Self {
        let reads: std::collections::BTreeMap<_, _> = entries.into();
        Self {
            history: reads.clone(),
            reads,
        }
    }
}

/// A read value, its committed clock, data sources, and code receipt.
/// Buffered writes have no clock yet.
pub type ReadEntry = (Value, Option<VClock>, Option<Sources>, CodeVersions);

pub(crate) fn merge_versions(target: &mut CodeVersions, versions: &CodeVersions) {
    for (name, generation) in &versions.reads {
        let known = target.reads.entry(name.clone()).or_default();
        *known = (*known).max(*generation);
    }
    merge_code_history(target, versions);
}

/// Remember observed patches without retaining dependencies of an older value.
pub(crate) fn merge_code_history(target: &mut CodeVersions, versions: &CodeVersions) {
    for (name, generation) in &versions.history {
        let known = target.history.entry(name.clone()).or_default();
        *known = (*known).max(*generation);
    }
}

pub(crate) fn versions_reached(target: &CodeVersions, versions: &CodeVersions) -> bool {
    versions.reads.iter().all(|(name, generation)| {
        target
            .history
            .get(name)
            .is_none_or(|required| generation >= required)
    })
}

/// Composite state for a single variable represented by `VarState`
///
/// Consolidates value, lock, and transaction history into one
/// structure instead of three separate maps
#[derive(Debug, Clone)]
pub struct VarState {
    /// Current value of the variable
    pub value: crate::runtime::ast::Value,
    /// Lock state for two-phase locking
    pub lock: VarLock,
    /// Most recent transaction to write this variable
    pub latest_write_txn: Option<TxnId>,
    // we represent a vector clock as a map from a (service, var) pair to a counter
    // the counter should always be non zero. We interpret the lack of a key to be counter = 0.
    // we shouldn't need to deal with any complicated removal semantics since the clock
    // should be monotonically increasing?
    pub vector_clock: VClock,
    /// Sources paired with this value and clock; None means not yet known.
    pub sources: Option<Sources>,
    pub code_versions: CodeVersions,
}

impl VarState {
    /// Create a new `VarState` instance
    pub fn new(value: crate::runtime::ast::Value) -> Self {
        VarState {
            value,
            lock: VarLock::new(),
            latest_write_txn: None,
            vector_clock: HashMap::new(),
            sources: None,
            code_versions: CodeVersions::new(),
        }
    }

    /// The value with the clock and Sources paired with it, as a read of the
    /// variable returns them
    pub fn entry(&self) -> ReadEntry {
        (
            self.value.clone(),
            Some(self.vector_clock.clone()),
            self.sources.clone(),
            self.code_versions.clone(),
        )
    }
}

/// A transaction can replace a value, or append rows to the table it locked.
/// The latter keeps the committed rows in place until commit.
#[derive(Debug, Clone, PartialEq)]
pub enum BufferedWrite {
    Set(Value),
    Append(Vec<Value>),
}

impl BufferedWrite {
    /// The value a reader in this transaction observes.
    pub fn read(&self, committed: &Value) -> Value {
        match self {
            Self::Set(value) => value.clone(),
            Self::Append(rows) => {
                let Value::List { vals } = committed else {
                    unreachable!("appended rows require a locked table");
                };
                Value::List {
                    vals: vals.iter().chain(rows).cloned().collect(),
                }
            }
        }
    }

    pub(crate) fn apply(self, committed: &mut Value) {
        match self {
            Self::Set(value) => *committed = value,
            Self::Append(rows) => {
                let Value::List { vals } = committed else {
                    unreachable!("appended rows require a locked table");
                };
                vals.extend(rows);
            }
        }
    }
}

/// Per-transaction state held inside a `TxnEntry` in `Manager::txns`.
///
/// Multiple transactions may live concurrently in `Manager::txns`, keyed by
/// `TxnId`, and executions reference their transaction by `TxnId` rather than
/// taking it out of the table.
#[derive(Debug)]
pub struct Transaction {
    /// Globally unique transaction identifier
    pub id: TxnId,
    /// Pairs of `(ServiceNetId, Symbol)` this transaction currently holds a lock on
    pub locked: HashSet<(ServiceNetId, Symbol)>,
    /// Services this transaction currently holds a whole-service lock on
    pub service_locked: HashSet<ServiceNetId>,
    /// Read snapshots of vars keyed by (service, member). Local reads reuse the
    /// pair. Initialization also records remote pairs without skipping later
    /// RPCs. The commit stamp joins their clocks.
    pub read_cache: HashMap<(ServiceNetId, Symbol), ReadEntry>,
    /// The defs computed on read, memoised until something they were computed
    /// from may change: a local write to an input, a composed action, or the
    /// transaction's return to a participant. Not part of the commit stamp:
    /// what each was computed from is recorded on its own
    pub(crate) computed: HashMap<(ServiceNetId, Symbol), ReadEntry>,
    /// Values written by this transaction, keyed by (service, variable),
    /// buffered and applied only on successful commit (so a failed
    /// transaction leaves no partial writes)
    pub written: HashMap<(ServiceNetId, Symbol), BufferedWrite>,
    /// Remote nodes that joined this transaction (executed a composed action
    /// under this `id` and are holding locks or buffered writes until commit or abort)
    pub participants: HashSet<Address>,
    /// What the participants reported in their replies: the clocks of what
    /// they read and of the vars they overwrote. Joined into the one clock
    /// every write of the transaction is stamped with
    pub(crate) participant_history: VClock,
    pub(crate) code_history: CodeVersions,
    /// The vars the participants wrote, from the same replies
    pub(crate) participant_writes: HashSet<(Symbol, Symbol)>,
}

/// The pair each member read returned, in a def an execution is computing
/// on read. An execution keeps its own, innermost last, so another
/// execution of the transaction never records into or pops it
#[derive(Debug, Default)]
pub(crate) struct Computing {
    pub(crate) reads: HashMap<(Symbol, Symbol), ReadEntry>,
}

impl Transaction {
    /// Create a new `Transaction` instance
    pub fn new(id: TxnId) -> Self {
        Transaction {
            id,
            locked: HashSet::new(),
            service_locked: HashSet::new(),
            read_cache: HashMap::new(),
            computed: HashMap::new(),
            written: HashMap::new(),
            participants: HashSet::new(),
            participant_history: VClock::new(),
            code_history: CodeVersions::default(),
            participant_writes: HashSet::new(),
        }
    }
}

/// Lifecycle state of an entry in `Manager::txns`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TxnState {
    /// Active: either executing (`active_execs > 0`) or an idle participant
    /// holding its writes and locks until `Commit` or `Abort` (`active_execs == 0`).
    Active,
    /// Committing: local writes are being installed and participants committed.
    /// Late `Abort`s do not doom or roll back a committing transaction.
    Committing,
    /// Aborted: doomed while running, or actively forwarding aborts.
    /// Rejects new lock requests and lock waits, and prevents commit.
    Aborted,
}

/// One entry in `Manager::txns`, combining the transaction's state, buffered
/// work, and active-execution counter.
#[derive(Debug)]
pub struct TxnEntry {
    pub txn: Transaction,
    pub state: TxnState,
    /// Number of active executions currently operating on this transaction on
    /// this node (including nested `LockRequest`s and abort forwarding).
    active_execs: Rc<Cell<usize>>,
    /// The defs being computed on read under this transaction here, by any
    /// of its executions (`TxnEntry::compute`)
    computing: Rc<RefCell<HashSet<(Symbol, Symbol)>>>,
    /// Set before copying the commit recipients. No lock callback may add
    /// reservations or participants after that boundary, even if its owner
    /// is still executing while it waits for commit acknowledgements.
    pub(crate) participants_frozen: bool,
}

impl TxnEntry {
    pub fn new(txn: Transaction) -> Self {
        Self {
            txn,
            state: TxnState::Active,
            active_execs: Rc::default(),
            computing: Rc::default(),
            participants_frozen: false,
        }
    }

    /// Number of executions still alive on this node, including abort forwarding.
    pub fn active_execs(&self) -> usize {
        self.active_execs.get()
    }

    /// Whether new reads, actions and updates may join.
    pub fn accepts_work(&self) -> bool {
        self.state == TxnState::Active
    }

    /// Whether a lock request may join: while active, or while its owner
    /// still forwards work under this ID, before freezing the commit recipients.
    /// Forwarded updates can re-lock their inputs during that phase. An idle
    /// participant's commit and an aborted transaction admit no lock requests.
    pub fn accepts_locks(&self) -> bool {
        self.accepts_work()
            || (self.state == TxnState::Committing
                && !self.participants_frozen
                && self.active_execs() > 0)
    }

    /// Mark `def` as being computed under this transaction until the guard
    /// returned is dropped, or `None` if it is already: reading it again is
    /// then a cycle, even when the read comes back from another node, as a
    /// transaction has one sequential chain of executions
    pub(crate) fn compute(&self, def: (Symbol, Symbol)) -> Option<DefComputation> {
        self.computing
            .borrow_mut()
            .insert(def)
            .then(|| DefComputation {
                computing: self.computing.clone(),
                def,
            })
    }

    pub(crate) fn enter(&self) -> TxnExecution {
        let nested = self.active_execs() > 0;
        self.active_execs.set(self.active_execs() + 1);
        TxnExecution {
            active_execs: self.active_execs.clone(),
            nested,
        }
    }
}

/// A def being computed under a transaction (`TxnEntry::compute`), until
/// this is dropped, on every exit including cancellation. It owns no
/// transaction data and never borrows the manager on drop
#[must_use = "keep the computation guard alive until the def is computed"]
pub(crate) struct DefComputation {
    computing: Rc<RefCell<HashSet<(Symbol, Symbol)>>>,
    def: (Symbol, Symbol),
}

impl Drop for DefComputation {
    fn drop(&mut self) {
        self.computing.borrow_mut().remove(&self.def);
    }
}

/// Registers an execution until completion or cancellation. The guard owns
/// no transaction data and never borrows the manager on drop.
/// Locks and participants remain in the table for explicit cleanup.
#[must_use = "keep the execution guard alive until the operation finishes"]
pub(crate) struct TxnExecution {
    active_execs: Rc<Cell<usize>>,
    nested: bool,
}

impl TxnExecution {
    pub(crate) fn is_nested(&self) -> bool {
        self.nested
    }
}

impl Drop for TxnExecution {
    fn drop(&mut self) {
        self.active_execs.set(self.active_execs.get() - 1);
    }
}

/// Outcome of a wait-die conflict check represented by `WaitDie`
///
/// The requesting transaction either waits for the lock (it is older /
/// higher priority than every conflicting holder) or dies and retries
/// (some current holder is older)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WaitDie {
    Wait,
    Die,
}

impl VarLock {
    /// Wait-die decision for a `requester` that conflicts with this lock
    ///
    /// Returns `Die` if any current holder is strictly older (smaller
    /// `TxnId`, higher priority) than the `requester`; otherwise `Wait`
    /// A holder equal to the `requester` is ignored, since a transaction
    /// never conflicts with itself
    pub fn wait_die(&self, requester: &TxnId) -> WaitDie {
        let holder_older = match self {
            VarLock::Unlocked => false,
            VarLock::WriteLocked(owner) => owner != requester && owner < requester,
            VarLock::ReadLocked(readers) => readers.iter().any(|h| h != requester && h < requester),
        };
        if holder_older {
            WaitDie::Die
        } else {
            WaitDie::Wait
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn txn(n: u128) -> TxnId {
        TxnId {
            timestamp: n,
            node_id: 1,
            iteration: 0,
        }
    }

    fn assert_unlocked(lock: &VarLock) {
        assert!(matches!(lock, VarLock::Unlocked));
    }

    fn assert_readers(lock: &VarLock, expected: &[TxnId]) {
        match lock {
            VarLock::ReadLocked(readers) => {
                assert_eq!(readers.len(), expected.len());
                for txn_id in expected {
                    assert!(readers.contains(txn_id));
                }
            }
            other => panic!("expected read lock, got {:?}", other),
        }
    }

    fn assert_writer(lock: &VarLock, expected: &TxnId) {
        assert!(matches!(lock, VarLock::WriteLocked(owner) if owner == expected));
    }

    #[test]
    fn test_unlocked_accepts_read_lock() {
        let txn_id = txn(1);
        let mut lock = VarLock::new();

        assert!(lock.try_read(&txn_id));
        assert_readers(&lock, &[txn_id]);
    }

    #[test]
    fn test_unlocked_accepts_write_lock() {
        let txn_id = txn(1);
        let mut lock = VarLock::new();

        assert!(lock.try_write(&txn_id));
        assert_writer(&lock, &txn_id);
    }

    #[test]
    fn test_multiple_read_locks_can_coexist() {
        let txn1 = txn(1);
        let txn2 = txn(2);
        let mut lock = VarLock::new();

        assert!(lock.try_read(&txn1));
        assert!(lock.try_read(&txn2));
        assert_readers(&lock, &[txn1, txn2]);
    }

    #[test]
    fn test_write_lock_blocks_read_lock_from_another_transaction() {
        let writer = txn(1);
        let reader = txn(2);
        let mut lock = VarLock::new();

        assert!(lock.try_write(&writer));
        assert!(!lock.try_read(&reader));
        assert_writer(&lock, &writer);
    }

    #[test]
    fn test_read_lock_blocks_write_lock_from_another_transaction() {
        let reader = txn(1);
        let writer = txn(2);
        let mut lock = VarLock::new();

        assert!(lock.try_read(&reader));
        assert!(!lock.try_write(&writer));
        assert_readers(&lock, &[reader]);
    }

    #[test]
    fn test_releasing_one_of_multiple_read_locks_keeps_remaining_read_lock() {
        let txn1 = txn(1);
        let txn2 = txn(2);
        let mut lock = VarLock::new();

        assert!(lock.try_read(&txn1));
        assert!(lock.try_read(&txn2));
        lock.release(&txn1);

        assert_readers(&lock, &[txn2]);
    }

    #[test]
    fn test_releasing_last_read_lock_unlocks() {
        let txn_id = txn(1);
        let mut lock = VarLock::new();

        assert!(lock.try_read(&txn_id));
        lock.release(&txn_id);

        assert_unlocked(&lock);
    }

    #[test]
    fn test_releasing_write_lock_unlocks() {
        let txn_id = txn(1);
        let mut lock = VarLock::new();

        assert!(lock.try_write(&txn_id));
        lock.release(&txn_id);

        assert_unlocked(&lock);
    }

    #[test]
    fn test_releasing_read_lock_with_wrong_transaction_id_does_not_unlock() {
        let owner = txn(1);
        let wrong_txn = txn(2);
        let mut lock = VarLock::new();

        assert!(lock.try_read(&owner));
        lock.release(&wrong_txn);

        assert_readers(&lock, &[owner]);
    }

    #[test]
    fn test_releasing_write_lock_with_wrong_transaction_id_does_not_unlock() {
        let owner = txn(1);
        let wrong_txn = txn(2);
        let mut lock = VarLock::new();

        assert!(lock.try_write(&owner));
        lock.release(&wrong_txn);

        assert_writer(&lock, &owner);
    }

    #[test]
    fn test_sole_reader_can_upgrade_to_write_lock() {
        let txn_id = txn(1);
        let mut lock = VarLock::new();

        assert!(lock.try_read(&txn_id));
        assert!(lock.upgrade_to_write(&txn_id));

        assert_writer(&lock, &txn_id);
    }

    #[test]
    fn test_reader_cannot_upgrade_when_other_readers_exist() {
        let txn1 = txn(1);
        let txn2 = txn(2);
        let mut lock = VarLock::new();

        assert!(lock.try_read(&txn1));
        assert!(lock.try_read(&txn2));
        assert!(!lock.upgrade_to_write(&txn1));

        assert_readers(&lock, &[txn1, txn2]);
    }

    #[test]
    fn test_write_lock_upgrade_is_idempotent_for_owner() {
        let txn_id = txn(1);
        let mut lock = VarLock::new();

        assert!(lock.try_write(&txn_id));
        assert!(lock.upgrade_to_write(&txn_id));

        assert_writer(&lock, &txn_id);
    }

    #[test]
    fn test_wrong_transaction_cannot_upgrade_write_lock() {
        let owner = txn(1);
        let wrong_txn = txn(2);
        let mut lock = VarLock::new();

        assert!(lock.try_write(&owner));
        assert!(!lock.upgrade_to_write(&wrong_txn));

        assert_writer(&lock, &owner);
    }
}

#[cfg(test)]
mod wait_die_tests {
    use super::*;

    fn tid(ts: u128, node: u64) -> TxnId {
        TxnId {
            timestamp: ts,
            node_id: node,
            iteration: 0,
        }
    }

    #[test]
    fn older_requester_waits_on_write_lock() {
        let lock = VarLock::WriteLocked(tid(20, 1)); // younger holder
        assert_eq!(lock.wait_die(&tid(10, 1)), WaitDie::Wait);
    }

    #[test]
    fn younger_requester_dies_on_write_lock() {
        let lock = VarLock::WriteLocked(tid(10, 1)); // older holder
        assert_eq!(lock.wait_die(&tid(20, 1)), WaitDie::Die);
    }

    #[test]
    fn older_than_all_readers_waits() {
        let mut readers = std::collections::HashSet::new();
        readers.insert(tid(20, 1));
        readers.insert(tid(30, 1));
        let lock = VarLock::ReadLocked(readers);
        assert_eq!(lock.wait_die(&tid(10, 1)), WaitDie::Wait);
    }

    #[test]
    fn younger_than_some_reader_dies() {
        let mut readers = std::collections::HashSet::new();
        readers.insert(tid(10, 1)); // older than requester
        readers.insert(tid(30, 1));
        let lock = VarLock::ReadLocked(readers);
        assert_eq!(lock.wait_die(&tid(20, 1)), WaitDie::Die);
    }

    #[test]
    fn node_id_breaks_ties_smaller_is_older() {
        // same timestamp: smaller node_id is older (higher priority)
        assert_eq!(
            VarLock::WriteLocked(tid(10, 1)).wait_die(&tid(10, 2)),
            WaitDie::Die
        );
        assert_eq!(
            VarLock::WriteLocked(tid(10, 2)).wait_die(&tid(10, 1)),
            WaitDie::Wait
        );
    }

    #[test]
    fn requester_in_reader_set_is_not_a_self_conflict() {
        let me = tid(10, 1);
        let mut readers = std::collections::HashSet::new();
        readers.insert(me.clone());
        readers.insert(tid(20, 1)); // younger other reader
        let lock = VarLock::ReadLocked(readers);
        assert_eq!(lock.wait_die(&me), WaitDie::Wait);
    }
}
