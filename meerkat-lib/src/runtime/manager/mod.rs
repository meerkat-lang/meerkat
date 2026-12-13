use super::exec::Work;
use super::interpreter::evaluator::RUNNING_TRANSACTION_PREFIX;

use super::ast::{table_decl_in_service, ActionStmt, Decl, Expr, Stmt, Value};
use super::graphs::{
    analysis::service_declarations,
    effects::{self, Effects},
    uninstallable, ServiceGraphs, Uninstallable,
};
use super::interpreter::{eval_now, EvalError, Snapshot, WAIT_DIE_DISPLAY_PREFIX};
use crate::net::ast::{NetActionStmt, NetValue};
use crate::net::{
    codec, Address, LockGroup, MeerkatMessage, NetworkActor, NetworkEvent, ServiceNetId,
};
use crate::runtime::interner::{Interner, Symbol};
use crate::runtime::limits::{
    FIRST_VALUE_TIMEOUT, KEEPALIVE_INTERVAL, MAX_PENDING_PER_INPUT, MAX_PENDING_UPDATES_PER_PEER,
    REPLY_TIMEOUT,
};
use crate::runtime::txn::{
    BufferedWrite, ComposedCall, ReadEntry, Sources, Transaction, TxnEntry, TxnExecution, TxnId,
    TxnState, VClock, VarState, WaitKey,
};
use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
#[cfg(not(target_arch = "wasm32"))]
use std::time::Duration;
use tokio::sync::{mpsc, oneshot};

/// How many times an originator re-runs a transaction that died or was told
/// to wait before giving up.
///
/// An originator has no queue to park in, so it waits by retrying (see
/// `ManagerHandle::execute_transaction`). That makes this budget the
/// originator's wait **timeout** as well: an older transaction -- one wait-die
/// says should win -- is killed after `MAX_WAIT_DIE_RETRIES *
/// WAIT_ON_RETRY_BACKOFF_MS` (200ms) of backoff, plus however long the attempts
/// themselves take. That includes aborting each attempt's participants:
/// `send_abort` waits for every acknowledgement, up to the 15-second reply
/// timeout when one is lost. #213's PR 5 lifts it, when an originator waits
/// for its lock instead.
pub const MAX_WAIT_DIE_RETRIES: u32 = 10;

/// Pause before re-running a transaction that died (`WaitDieAbort`). A die
/// re-runs promptly.
pub const WAIT_DIE_RETRY_BACKOFF_MS: u64 = 2;

/// Pause before re-running a transaction that was told to wait (`WaitOn`). A
/// wait must give the holder time to commit, so this is longer than a die's.
pub const WAIT_ON_RETRY_BACKOFF_MS: u64 = 20;

/// Pause between two attempts of a transaction in
/// `ManagerHandle::execute_transaction`.
///
/// Without it all `MAX_WAIT_DIE_RETRIES` attempts run back to back. A
/// transaction with no participants awaits nothing on the retry path -- there
/// is no `send_abort` to make -- so the budget would be spent within
/// microseconds, before the lock holder had any chance to commit, and ordinary
/// contention would be reported as an exhausted wait.
///
/// The `Manager` is released meanwhile, so the holder's commit or abort can
/// arrive. Platform-split like `sleep_until`: wasm has no tokio timer driver
/// in the browser.
pub(crate) async fn retry_backoff(ms: u64) {
    #[cfg(not(target_arch = "wasm32"))]
    tokio::time::sleep(Duration::from_millis(ms)).await;
    #[cfg(target_arch = "wasm32")]
    gloo_timers::future::TimeoutFuture::new(ms as u32).await;
}

/// The clock RPC deadlines and keepalives use: tokio's natively, so tests can
/// pause it, and the browser's on wasm, which has no tokio timer driver
#[cfg(not(target_arch = "wasm32"))]
pub(crate) type TimerInstant = tokio::time::Instant;
#[cfg(target_arch = "wasm32")]
pub(crate) type TimerInstant = web_time::Instant;

pub(crate) async fn sleep_until(at: TimerInstant) {
    // An already expired deadline must be ready on its first poll, even before
    // the executor's timer driver has advanced. This also avoids browser callbacks
    // for passed deadlines when select recreates the timer.
    if TimerInstant::now() >= at {
        return;
    }
    #[cfg(not(target_arch = "wasm32"))]
    tokio::time::sleep_until(at).await;
    #[cfg(target_arch = "wasm32")]
    {
        let ms = at
            .saturating_duration_since(TimerInstant::now())
            .as_millis();
        let ms = u32::try_from(ms).unwrap_or(u32::MAX);
        gloo_timers::future::TimeoutFuture::new(ms).await;
    }
}

/// A request awaiting its reply: its mailbox, registered in
/// `Manager::pending_replies` until the terminal reply (#307), and its
/// deadline. Awaiting it needs no `Manager`
pub(crate) struct ReplyWait {
    pub(crate) request_id: u64,
    /// The transaction whose abort fails the request
    pub(crate) tid: Option<TxnId>,
    mailbox: mpsc::UnboundedReceiver<Result<MeerkatMessage, EvalError>>,
    deadline: TimerInstant,
    timeout_msg: String,
    shutdown_deadline: Option<TimerInstant>,
}

impl ReplyWait {
    /// The terminal reply, or the error for none by the deadline. A
    /// `WaitParked` keepalive means the owner parked the request and it is
    /// still queued, so it moves the deadline, but never past a shutdown
    /// deadline. A reply already in the mailbox wins over either deadline,
    /// as does a failure the node reports there: an abort, its shutdown
    /// deadline or its network closing. Safe to cancel: a keepalive taken
    /// has already moved it
    pub(crate) async fn reply(&mut self) -> Result<MeerkatMessage, EvalError> {
        loop {
            let deadline = self
                .shutdown_deadline
                .map_or(self.deadline, |at| at.min(self.deadline));
            tokio::select! {
                biased;
                msg = self.mailbox.recv() => match msg {
                    Some(Ok(MeerkatMessage::WaitParked { .. })) => {
                        self.deadline = TimerInstant::now() + REPLY_TIMEOUT;
                    }
                    Some(reply) => return reply,
                    None => {
                        return Err(EvalError::LocalDispatchFailed(
                            "Reply channel closed".to_string(),
                        ))
                    }
                },
                () = sleep_until(deadline) => {
                    let shutting_down = self.shutdown_deadline == Some(deadline);
                    return Err(EvalError::LocalDispatchFailed(if shutting_down {
                        "The node is shutting down".into()
                    } else {
                        self.timeout_msg.clone()
                    }));
                }
            }
        }
    }
}

/// A request's mailbox in `Manager::pending_replies`, with the transaction
/// whose abort fails it
pub struct Pending {
    tid: Option<TxnId>,
    mailbox: mpsc::UnboundedSender<Result<MeerkatMessage, EvalError>>,
}

/// How `Manager::begin_read` continues a read
pub(crate) enum Read {
    /// The pair read
    Done(ReadEntry),
    /// A def to compute from the transaction's view (task 12)
    Compute(Expr),
    /// A remote owner's answer to await
    Remote(ReplyWait),
}

/// A delivery of function code refused for now, see `Manager::deferred_deliveries`
struct DeferredDelivery {
    listener: ServiceNetId,
    def: Symbol,
    source: (Symbol, Symbol),
    entry: ReadEntry,
}

/// One delivered input of a def, kept as §3.2 keeps an edge: the pair the
/// def last incorporated and the pairs delivered since that it has not
#[derive(Clone, Debug, Default, PartialEq)]
pub struct InputState {
    /// The pair the def last incorporated: read by its initialization, or
    /// the delivery its last evaluation selected
    pub retained: Option<ReadEntry>,
    /// Deliveries the def has not incorporated, in the owner's publication
    /// order. None is behind `retained` on a dimension its value depends on
    pub pending: VecDeque<ReadEntry>,
    /// The last pending clock may not cover all earlier ones.
    crossed: bool,
    /// The edge has dropped a delivery since its queue last emptied.
    dropping: bool,
}

impl InputState {
    /// An edge whose incorporated pair is `entry`, with nothing pending
    pub fn seeded(entry: ReadEntry) -> Self {
        InputState {
            retained: Some(entry),
            ..Self::default()
        }
    }

    /// Make `entry`, read by initialization, the incorporated pair, keeping
    /// the deliveries received meanwhile that it has not overtaken
    fn seed(&mut self, entry: ReadEntry) {
        let delivered = std::mem::take(&mut self.pending);
        *self = Self::seeded(entry);
        for delivery in delivered {
            self.offer(delivery);
        }
    }

    /// The newest pair delivered for the input, incorporated or not
    pub fn newest(&self) -> Option<&ReadEntry> {
        self.pending.back().or(self.retained.as_ref())
    }

    /// Every pair known for the input, oldest first
    fn versions(&self) -> impl Iterator<Item = &ReadEntry> {
        self.retained.iter().chain(&self.pending)
    }

    /// How many pairs `versions` yields
    fn len(&self) -> usize {
        self.retained.is_some() as usize + self.pending.len()
    }

    /// How many of `versions` the def incorporated: the retained pair
    fn incorporated(&self) -> usize {
        self.retained.is_some() as usize
    }

    /// The pair at `index` of `versions`
    fn version(&self, index: usize) -> &ReadEntry {
        self.versions().nth(index).expect("a known version")
    }

    /// Queue a delivery for selection, unless the pair already incorporated
    /// has overtaken it, since a history only grows (§3.3.2), or it repeats
    /// a known pair; then it is dropped and false is returned. A pair with
    /// the same data history but another value or Sources is a code update,
    /// not a repeat. Code is not a history: a function value supersedes
    /// every version known on the edge, since what a caller runs is the
    /// newest code its owner delivered, unless it is behind the newest
    fn offer(&mut self, entry: ReadEntry) -> bool {
        // A counter beyond the queue's upper bound rules out a repeat
        // without scanning the backlog on every in-order delivery.
        let novel = !self.crossed
            && matches!(
                (&entry.1, self.pending.back()),
                (Some(clock), Some((_, Some(last), _))) if !caught_up(clock, last, None)
            );
        if self.retained.as_ref() == Some(&entry) || (!novel && self.pending.contains(&entry)) {
            return false;
        }
        if entry.0.is_function() {
            if self.newest().is_some_and(|newest| behind(&entry, newest)) {
                return false;
            }
            *self = Self {
                pending: VecDeque::from([entry]),
                ..Self::default()
            };
            return true;
        }
        if self
            .retained
            .as_ref()
            .is_some_and(|retained| behind(&entry, retained))
        {
            return false;
        }
        // The owner's order: before every pending pair strictly ahead of
        // it, after the rest
        let at = self
            .pending
            .iter()
            .rposition(|pending| !strictly_ahead(pending, &entry))
            .map_or(0, |i| i + 1);
        // An insertion before the end is covered by its successor.
        if at == self.pending.len() {
            if let Some((_, last, _)) = self.pending.back() {
                self.crossed |= !matches!(
                    (last, &entry.1),
                    (Some(last), Some(clock)) if caught_up(last, clock, None)
                );
            }
        }
        self.pending.insert(at, entry);
        true
    }

    /// The pending pair at `index` was incorporated: it is retained, and it
    /// and the pairs before it are consumed
    fn adopt_pending(&mut self, index: usize) {
        if let Some(entry) = self.pending.drain(..=index).next_back() {
            self.retained = Some(entry);
        }
        if self.pending.len() < 2 {
            self.crossed = false;
        }
        if self.pending.is_empty() {
            self.dropping = false;
        }
    }

    /// Only the arriving edge can be one over the limit. Report its first
    /// eviction until the queue drains. Eviction never advances retained.
    fn trim_pending(&mut self) -> bool {
        if self.pending.len() <= MAX_PENDING_PER_INPUT {
            return false;
        }
        self.pending.pop_front();
        !std::mem::replace(&mut self.dropping, true)
    }
}

/// The service-lock boundary of `service`: a whole-service lock another
/// transaction holds blocks every member lock, and the requester dies or
/// waits as wait-die says
fn service_boundary(
    service: &Service,
    txn_id: &TxnId,
    sid: &ServiceNetId,
    service_name: Symbol,
    interner: &Interner,
) -> Result<(), EvalError> {
    if let Some(holder) = &service.service_lock {
        if holder != txn_id {
            if holder < txn_id {
                return Err(EvalError::WaitDieAbort(format!(
                    "transaction died contending for service lock on '{}'",
                    interner.get(service_name)
                )));
            }
            return Err(EvalError::WaitOn(WaitKey::Service(sid.clone())));
        }
    }
    Ok(())
}

/// Whether `entry` is behind `incorporated` on a dimension its value depends
/// on, so a def that incorporated the latter cannot incorporate it
fn behind((_, clock, sources): &ReadEntry, (_, incorporated, _): &ReadEntry) -> bool {
    match (clock, incorporated) {
        (Some(clock), Some(incorporated)) => !caught_up(incorporated, clock, sources.as_ref()),
        _ => false,
    }
}

/// Whether `later` is ahead of `earlier` on some dimension and behind on none
fn strictly_ahead((_, later, _): &ReadEntry, (_, earlier, _): &ReadEntry) -> bool {
    match (later, earlier) {
        (Some(later), Some(earlier)) => later != earlier && caught_up(earlier, later, None),
        _ => false,
    }
}

/// One input of an evaluation and the pairs it may select, oldest first: the
/// state of its edge, or one pair read live, which counts as incorporated
struct Chain<'a> {
    input: (Symbol, Symbol),
    state: Cow<'a, InputState>,
}

/// The pairs `selection` picks, one per chain
fn selected<'a>(
    chains: &'a [Chain],
    selection: &'a [usize],
) -> impl Iterator<Item = &'a ReadEntry> + Clone {
    chains
        .iter()
        .zip(selection)
        .map(|(chain, &i)| chain.state.version(i))
}

/// Whether `entry` has caught up with `target` on every dimension its value
/// depends on; a pair without a clock has not
fn reached(target: &VClock, (_, clock, sources): &ReadEntry) -> bool {
    clock
        .as_ref()
        .is_some_and(|clock| caught_up(target, clock, sources.as_ref()))
}

/// Whether `pairs`, one per input, form a batch the gate of §5.3 accepts:
/// each has caught up with the join of all their clocks. This is
/// `close_batch` with a single candidate per input
fn is_batch<'a>(mut pairs: impl Iterator<Item = &'a ReadEntry> + Clone) -> bool {
    let target = join_clocks(pairs.clone().filter_map(|(_, clock, _)| clock.as_ref()));
    pairs.all(|pair| reached(&target, pair))
}

/// The clock and Sources of a def evaluated against `receipts`, one pair per
/// input it incorporated: the join of their clocks, and the union of their
/// Sources, unknown if any is. Propagation joins a batch `close_batch`
/// accepted; a def computed on read joins what it read, unchecked, because
/// the pair only reports what the value is consistent with
fn join_receipts<'a>(
    receipts: impl Iterator<Item = &'a ReadEntry> + Clone,
) -> (VClock, Option<Sources>) {
    let clock = join_clocks(receipts.clone().filter_map(|(_, clock, _)| clock.as_ref()));
    let sources = receipts
        .map(|(_, _, sources)| sources.as_ref())
        .collect::<Option<Vec<_>>>()
        .map(|all| all.into_iter().flatten().copied().collect());
    (clock, sources)
}

/// #24: the delivered inputs of each def: the pair it incorporated and the
/// pairs pending, per cross-service member
pub type DepCache = HashMap<Symbol, HashMap<(Symbol, Symbol), InputState>>;

pub struct Service {
    /// Globally unique identity of this service (address-based when networked).
    pub id: ServiceNetId,
    pub name: Symbol,
    /// Per-variable state: value, lock, and latest write transaction in one place
    pub vars: HashMap<Symbol, VarState>,
    pub defs: HashMap<Symbol, Expr>, // original def expressions for re-evaluation
    pub graphs: ServiceGraphs,       // dependency graph container
    /// #24: who depends on each member: member -> {(listener service id, def)}.
    pub listeners: HashMap<Symbol, HashSet<(ServiceNetId, Symbol)>>,
    /// #24: the delivered inputs of each def: the pair it incorporated and
    /// the pairs pending, per cross-service member
    pub dep_cache: DepCache,
    /// The transaction building this instance; no other reader may observe it.
    initializing: Option<TxnId>,

    /// Optional lock for whole-service blocking during structural updates
    pub service_lock: Option<TxnId>,
}

/// A remote request parked on a variable's wait queue because the requesting
/// transaction is older than the current lock holder (wait-die wait). It holds
/// everything needed to re-dispatch the request and send its deferred reply
/// once the contended lock frees.
pub enum ParkedRequest {
    Action {
        request_id: u64,
        reply_to: String,
        service: Symbol,
        stmts: Vec<ActionStmt>,
        env: Vec<(Symbol, Value)>,
        tid: TxnId,
    },
    Lookup {
        request_id: u64,
        reply_to: String,
        service: Symbol,
        member: Symbol,
        tid: TxnId,
    },
    Lock {
        request_id: u64,
        reply_to: String,
        txn_id: TxnId,
        services: HashMap<String, LockGroup>,
    },
}

impl ParkedRequest {
    /// The transaction this parked request belongs to. Its age decides serve
    /// order, and identifies it for purging when that transaction aborts.
    pub fn tid(&self) -> &TxnId {
        match self {
            ParkedRequest::Action { tid, .. } => tid,
            ParkedRequest::Lookup { tid, .. } => tid,
            ParkedRequest::Lock { txn_id, .. } => txn_id,
        }
    }
}

/// A peer's code update request, keyed by the peer that sent it and its
/// request ID: IDs are counters local to each peer, so two peers can use the
/// same one
pub(crate) type UpdateKey = (String, u64);

/// A code update, from its admission until it is answered
pub(crate) struct Admission {
    reply: UpdateReply,
    stage: AdmissionStage,
}

/// Who a code update's outcome is owed to
enum UpdateReply {
    /// A peer, at this address if any
    Peer(String),
    /// This node's own update, awaiting the first values of its new defs
    Local(oneshot::Sender<Result<(), EvalError>>),
}

enum AdmissionStage {
    /// Being applied
    Applying,
    /// Applied, awaiting the first values of its new defs
    Completing {
        defs: Vec<(Symbol, Symbol)>,
        deadline: TimerInstant,
    },
}

/// Why a watch that reads a remote service is refused
pub(crate) const REMOTE_WATCH_UNSUPPORTED: &str =
    "Watching a remote value is not supported yet (#317); watch a local def that reads it";

/// A request a node shutting down will not serve
enum Refused {
    Lookup,
    Action,
    Lock(TxnId),
    Update,
    Code,
}

/// The error answer to a request refused because the node is shutting down
fn refusal(request_id: u64, refused: Refused) -> MeerkatMessage {
    let error = "The node is shutting down".to_string();
    match refused {
        Refused::Lookup => MeerkatMessage::LookupError { request_id, error },
        Refused::Action => action_response(request_id, Err(error)),
        Refused::Lock(txn_id) => MeerkatMessage::LockResponse {
            request_id,
            txn_id,
            success: false,
            error: Some(error),
        },
        Refused::Update => MeerkatMessage::UpdateServiceResponse {
            request_id,
            error: Some(error),
        },
        Refused::Code => MeerkatMessage::ServiceCodeError { request_id, error },
    }
}

pub struct Manager {
    pub services: HashMap<Symbol, Service>,
    /// Maps service name to remote address (for distributed services)
    pub remote_services: HashMap<Symbol, Address>,
    /// Network actor for distributed communication
    pub network: Option<NetworkActor>,
    /// The mailbox of each request awaiting a reply, keyed by request id. It
    /// receives every `WaitParked` keepalive and then the terminal reply, which
    /// removes it, so a keepalive never leaves the request unregistered (#307)
    pub pending_replies: HashMap<u64, Pending>,
    keepalive_due: TimerInstant,
    pub(crate) network_closed: bool,
    pub(crate) shutdown_deadline: Option<TimerInstant>,
    /// Deliveries of function code the graphs of the running services could
    /// not take (a def's reads incomplete, or a cycle), kept outside the
    /// active inputs, the newest per edge, to be offered again when the
    /// graphs change: with later versions of the other inputs they may be
    /// taken (the owner's transaction may have changed several functions)
    deferred_deliveries: Vec<DeferredDelivery>,
    /// The peers' code update requests being applied or awaiting first
    /// values, each admitted once and retired once when answered, and this
    /// node's own updates awaiting first values. One being applied may wait
    /// on a remote call, during which the node serves other requests, more
    /// updates among them. Completing never starts an RPC.
    pub(crate) admitted_updates: BTreeMap<UpdateKey, Admission>,
    /// (Probabilistically) unique identifier of this node, used in transaction
    /// ids so ids minted on different nodes never collide.
    pub node_id: u64,
    /// Active, committing, and aborting transactions on this node, keyed by
    /// `TxnId` (including both currently executing transactions and idle
    /// participants holding buffered writes and locks until `Commit` or `Abort`).
    pub txns: HashMap<TxnId, TxnEntry>,
    /// Requests parked because the requesting transaction is older than a lock
    /// holder (wait-die wait), keyed by the contended WaitKey. Drained
    /// oldest-first when that lock frees on commit or abort.
    pub wait_queue: HashMap<WaitKey, Vec<ParkedRequest>>,
    /// Locks released since `take_woken` last looked, on which a request is
    /// parked waiting to be woken
    ///
    /// Every release goes through `release_locks`, which fills this, so no
    /// failure path can forget to report its keys. A failure surfaces as an
    /// `EvalError` through call paths with nowhere to put a key set. The
    /// runtime loop drains it through `take_woken` after each event
    ///
    /// Only keys with a waiter are recorded. That keeps it bounded on a node
    /// that parks nothing, so it queues nothing, even though it can reach the
    /// discard path
    freed_awaiting_wake: HashSet<WaitKey>,
    /// This node's canonical, dialable address, set once after the network is
    /// listening. Service identities are derived from it, so they are stable for
    /// the life of the process (never empty-then-populated) and match the URL
    /// under which the node advertises its services.
    local_address: Option<String>,
    /// Enable local loopback mode
    pub local: bool,
    /// String interner
    pub interner: Interner,
    /// #24: reply address for each remote listener, keyed by the listener's
    /// ServiceNetId, so the owner can route Updates back to it.
    pub listener_addrs: HashMap<ServiceNetId, String>,
    /// Installed declarations and imports, excluding executable program statements
    unified_ast: Vec<Stmt>,
    /// Global local services type environment
    /// Directory whose files a server answers code requests from (#39); None
    /// on a node that serves no files
    pub served_base_dir: Option<std::path::PathBuf>,
}

/// The names of the services a program declares itself.
///
/// These are served locally, so an `-i` flag naming one of them is never
/// honoured: see `Manager::register_remote_services`.
pub fn local_service_names(prog: &[Stmt]) -> HashSet<Symbol> {
    prog.iter()
        .filter_map(|s| match s {
            Stmt::Service { name, .. } => Some(*name),
            _ => None,
        })
        .collect()
}

/// The answer to an action that reports no history: run outside a
/// transaction, or failed
pub(crate) fn action_response(request_id: u64, result: Result<(), String>) -> MeerkatMessage {
    MeerkatMessage::ActionResponse {
        request_id,
        success: result.is_ok(),
        error: result.err(),
        history: Vec::new(),
        writes: Vec::new(),
    }
}

/// The answer to a participant's `Commit`
pub(crate) fn commit_response(request_id: u64, result: Result<(), String>) -> MeerkatMessage {
    MeerkatMessage::CommitResponse {
        request_id,
        success: result.is_ok(),
        error: result.err(),
    }
}

fn network_shut_down() -> EvalError {
    EvalError::LocalDispatchFailed("The network layer shut down".into())
}

/// Pointwise max of `clocks`; a dimension a clock omits counts as zero.
fn join_clocks<'a>(clocks: impl IntoIterator<Item = &'a VClock>) -> VClock {
    let mut joined = VClock::new();
    for clock in clocks {
        merge_clock(&mut joined, clock);
    }
    joined
}

fn merge_clock(joined: &mut VClock, clock: &VClock) {
    for (&dim, &counter) in clock {
        let entry = joined.entry(dim).or_insert(0);
        *entry = (*entry).max(counter);
    }
}

/// Whether an input's `clock` has reached `target` on every dimension its
/// value depends on (§5.3). Unknown `sources` depend on all of them
fn caught_up(target: &VClock, clock: &VClock, sources: Option<&Sources>) -> bool {
    target.iter().all(|(dim, &counter)| {
        sources.is_some_and(|sources| !sources.contains(dim))
            || clock.get(dim).copied().unwrap_or(0) >= counter
    })
}

/// §5.2's simultaneous bump. Admit the complete stamp before installing
/// any of its values, even when a caller supplies an out-of-range clock.
fn commit_clock(
    mut clock: VClock,
    write_set: &HashSet<(Symbol, Symbol)>,
) -> Result<VClock, EvalError> {
    for &var in write_set {
        let counter = clock.entry(var).or_default();
        // A saturated counter exceeds the wire limit and is rejected below.
        *counter = counter.saturating_add(1);
    }
    codec::validate_clock_bounds(clock.len(), clock.values().copied())
        .map_err(|e| EvalError::RuntimeError(e.to_string()))?;
    Ok(clock)
}

/// Acquisitions owned by one request, for rollback after nested callbacks.
#[derive(Default)]
pub(crate) struct LockAcquisition {
    pub(crate) locks: HashSet<WaitKey>,
    /// Locks the request found already held by its transaction
    pub(crate) reused: HashSet<WaitKey>,
    pub(crate) participants: HashSet<Address>,
}

/// A service being created (`ManagerHandle::create_service`)
pub(crate) struct Creation {
    pub(crate) name: Symbol,
    pub(crate) tid: TxnId,
    id: ServiceNetId,
    /// Its declaration, if the installed ones lack it. It joins them only
    /// once the service commits, so a code update applied while it
    /// initializes neither reads nor erases it
    declaration: Option<Stmt>,
    /// The declarations installed when it began, if it declares itself
    installed_before: Option<Vec<Stmt>>,
    /// The service it replaces, set aside meanwhile
    previous: Option<Service>,
    installed: bool,
    /// Functions read from remote owners, published so far
    published: usize,
}

impl Manager {
    pub fn new(interner: Interner) -> Self {
        Manager {
            services: HashMap::new(),
            remote_services: HashMap::new(),
            network: None,
            pending_replies: HashMap::new(),
            keepalive_due: TimerInstant::now() + KEEPALIVE_INTERVAL,
            network_closed: false,
            shutdown_deadline: None,
            deferred_deliveries: Vec::new(),
            admitted_updates: BTreeMap::new(),
            node_id: Self::random_node_id(),
            txns: HashMap::new(),
            wait_queue: HashMap::new(),
            freed_awaiting_wake: HashSet::new(),
            local_address: None,
            local: false,
            interner,
            listener_addrs: HashMap::new(),
            unified_ast: Vec::new(),
            served_base_dir: None,
        }
    }

    /// Install declarations and imports. Node validates top-level statements
    /// against the final program state; the caller keeps them for execution
    pub fn install_unified_ast(&mut self, mut ast: Vec<Stmt>) {
        ast.retain(|stmt| {
            matches!(
                stmt,
                Stmt::Service { .. } | Stmt::Import { .. } | Stmt::Connect { .. }
            )
        });
        self.unified_ast = ast;
    }

    /// Installed declarations and imports. Change them through
    /// `install_unified_ast` or a code update
    pub fn unified_ast(&self) -> &[Stmt] {
        &self.unified_ast
    }

    /// The dependency graphs of `services` as installed: what each def reads
    /// through its declaration and the declarations of the functions it
    /// applies. What applying a function reads is part of its type (§1.1 of
    /// the semantics), so a value stored in a var later must keep these
    /// reads (`check_function_writes`); a remote member is analyzed in each
    /// version delivered to the defs here that read it
    fn service_graphs(
        &self,
        services: impl IntoIterator<Item = Symbol>,
    ) -> HashMap<Symbol, ServiceGraphs> {
        self.graphs_of(&self.unified_ast, services, &HashMap::new())
    }

    /// `service_graphs` for `ast`, with the functions of `overrides` analyzed
    /// in place of the declared values of the local vars they name. Remote
    /// inputs keep their delivered versions until their owners publish a new
    /// value
    pub(crate) fn graphs_of<'a>(
        &'a self,
        ast: &'a [Stmt],
        services: impl IntoIterator<Item = Symbol>,
        overrides: &HashMap<(Symbol, Symbol), &'a Value>,
    ) -> HashMap<Symbol, ServiceGraphs> {
        fn publish<'a>(
            published: &mut HashMap<(Symbol, Symbol), Vec<&'a Value>>,
            member: (Symbol, Symbol),
            value: &'a Value,
        ) {
            if value.is_function() {
                let versions = published.entry(member).or_default();
                if !versions.contains(&value) {
                    versions.push(value);
                }
            }
        }
        let mut published = HashMap::new();
        for (&member, &value) in overrides {
            publish(&mut published, member, value);
        }
        for service in self.services.values() {
            // The function a local var holds is part of its type, as a
            // version a remote owner delivered is of its member's; a write's
            // override stands in for what it would overwrite. A def's value
            // follows from its declaration
            for &var in &service.graphs.vars {
                if let Some(state) = service.vars.get(&var) {
                    if !overrides.contains_key(&(service.name, var)) {
                        publish(&mut published, (service.name, var), &state.value);
                    }
                }
            }
            for (def, cache) in &service.dep_cache {
                let inputs = service.graphs.cross_deps.get(def);
                for (member, state) in cache {
                    if self.remote_services.contains_key(&member.0)
                        && inputs.is_some_and(|inputs| inputs.contains(member))
                    {
                        for (value, _, _) in state.versions() {
                            publish(&mut published, *member, value);
                        }
                    }
                }
            }
        }
        let declarations = service_declarations(ast);
        let mut effects = Effects::new(ast, published);
        services
            .into_iter()
            .filter_map(|name| match declarations.get(&name) {
                Some(Stmt::Service { decls, .. }) => Some((name, effects.graphs(name, decls))),
                _ => None,
            })
            .collect()
    }

    /// Install `graphs`, the checked graphs of the running services
    pub(crate) fn install_graphs(&mut self, graphs: HashMap<Symbol, ServiceGraphs>) {
        for (name, graphs) in graphs {
            if self.services[&name].graphs != graphs {
                self.update_service_graphs(name, graphs);
            }
        }
    }

    /// The services running here: created and no longer initializing
    pub(crate) fn running_services(&self) -> Vec<Symbol> {
        self.services
            .iter()
            .filter(|(_, service)| service.initializing.is_none())
            .map(|(&name, _)| name)
            .collect()
    }

    /// The functions `txn` read from remote owners, by member
    fn remote_functions_read<'t>(
        &self,
        txn: &'t Transaction,
    ) -> HashMap<(Symbol, Symbol), &'t Value> {
        let remote: HashMap<_, _> = self
            .remote_services
            .keys()
            .map(|&owner| (self.service_net_id_for_name(owner), owner))
            .collect();
        txn.read_cache
            .iter()
            .filter(|(_, entry)| entry.0.is_function())
            .filter_map(|((id, member), entry)| Some(((*remote.get(id)?, *member), &entry.0)))
            .collect()
    }

    /// The running services with a def reading one of `members`, directly or
    /// through other defs: the only ones a change to those members can
    /// rewire, as what a def reads follows from its code and the types of
    /// the members it reads
    pub(crate) fn services_reading(
        &self,
        members: impl IntoIterator<Item = (Symbol, Symbol)>,
    ) -> HashSet<Symbol> {
        let mut readers: HashMap<_, Vec<_>> = HashMap::new();
        for service in self.running_services() {
            let graphs = &self.services[&service].graphs;
            for &def in &graphs.defs {
                for input in graphs.inputs(service, def) {
                    readers.entry(input).or_default().push((service, def));
                }
            }
        }
        let mut pending: Vec<_> = members.into_iter().collect();
        let mut seen: HashSet<_> = pending.iter().copied().collect();
        let mut services = HashSet::new();
        while let Some(member) = pending.pop() {
            for &(service, def) in readers.get(&member).into_iter().flatten() {
                services.insert(service);
                if seen.insert((service, def)) {
                    pending.push((service, def));
                }
            }
        }
        services
    }

    /// Whether `graphs`, recomputed for the services a change to the
    /// declarations or the remote code this node holds may rewire, can be
    /// installed: the analysis of each def within the depth limit and the
    /// direct dependency graph acyclic (§2.1.4). A cycle the change closes
    /// runs through a def it rewires, and every def on it reads that one,
    /// directly or through others, so `graphs` holds the whole cycle. Err
    /// names the first def that cannot be installed
    pub(crate) fn check_graphs(
        &self,
        graphs: &HashMap<Symbol, ServiceGraphs>,
    ) -> Result<(), EvalError> {
        match uninstallable(graphs).into_iter().next() {
            Some((def, why)) => Err(self.uninstallable_error(def, why)),
            None => Ok(()),
        }
    }

    /// Why `def` cannot be installed, as the error refusing the change
    fn uninstallable_error(
        &self,
        (service, def): (Symbol, Symbol),
        why: Uninstallable,
    ) -> EvalError {
        let error = match why {
            Uninstallable::Incomplete => effects::Error::DepthLimitExceeded {
                service,
                member: def,
            },
            Uninstallable::Cycle => effects::Error::Cycle {
                service,
                member: def,
            },
        };
        EvalError::RuntimeError(error.message(&self.interner))
    }

    /// Whether storing `value` in `member` changes function code: the value
    /// or the one the var holds is a function
    fn code_changes(&self, (service, var): (Symbol, Symbol), value: &Value) -> bool {
        value.is_function()
            || self
                .services
                .get(&service)
                .and_then(|service| service.vars.get(&var))
                .is_some_and(|state| state.value.is_function())
    }

    /// Check that storing `writes` keeps the graphs installed: what applying
    /// a function reads is part of its type (§1.1 of the semantics), and a
    /// var's type is its declared function's and the one it holds, so a
    /// function value written or overwritten is analyzed in place of the one
    /// held, with every other function the members hold, and no def may come
    /// to read more through it, or fail to be analyzed within the depth
    /// limit. Only the services reading the vars written are analyzed;
    /// nothing is for writes that store no function and overwrite none
    fn check_function_writes<'a>(
        &self,
        writes: impl IntoIterator<Item = ((Symbol, Symbol), &'a Value)>,
    ) -> Result<(), EvalError> {
        let overrides: HashMap<_, _> = writes
            .into_iter()
            .filter(|&(member, value)| self.code_changes(member, value))
            .collect();
        if overrides.is_empty() {
            return Ok(());
        }
        let readers = self.services_reading(overrides.keys().copied());
        let graphs = self.graphs_of(&self.unified_ast, readers, &overrides);
        for (&service, graphs) in &graphs {
            let installed = &self.services[&service].graphs;
            for &def in &graphs.defs {
                if graphs.incomplete.contains(&def) {
                    return Err(self.uninstallable_error((service, def), Uninstallable::Incomplete));
                }
                if let Some((owner, member)) = graphs
                    .inputs(service, def)
                    .find(|&input| !installed.reads(service, def, input))
                {
                    return Err(EvalError::RuntimeError(format!(
                        "type error: the function stored would make '{}.{}' read '{}.{}', \
                         which its declarations do not; a code update declares that",
                        self.interner.get(service),
                        self.interner.get(def),
                        self.interner.get(owner),
                        self.interner.get(member)
                    )));
                }
            }
        }
        Ok(())
    }

    /// `check_function_writes` for the writes `tid` buffered on this node.
    /// The functions the check analyzed in place of their vars' stay until
    /// the transaction ends: it takes read locks on the local vars holding
    /// functions that the defs it analyzed read, so a transaction replacing
    /// one of them waits or dies, as for any other conflicting write
    pub(crate) fn check_buffered_writes(&mut self, tid: &TxnId) -> Result<(), EvalError> {
        // Cloned, as locking below needs the `Manager`: writes that change
        // code are function values, and few
        let writes: HashMap<_, _> = self
            .txn(tid)
            .written
            .iter()
            .filter_map(|((sid, var), write)| {
                let BufferedWrite::Set(value) = write else {
                    return None;
                };
                Some(((self.service_name_for_net_id(sid)?, *var), value))
            })
            .filter(|&(member, value)| self.code_changes(member, value))
            .map(|(member, value)| (member, value.clone()))
            .collect();
        if writes.is_empty() {
            return Ok(());
        }
        let holders: HashSet<_> = self
            .services_reading(writes.keys().copied())
            .into_iter()
            .flat_map(|service| {
                let graphs = &self.services[&service].graphs;
                graphs
                    .defs
                    .iter()
                    .flat_map(move |&def| graphs.inputs(service, def))
            })
            .filter(|input| !writes.contains_key(input))
            .filter(|&(owner, var)| {
                self.services.get(&owner).is_some_and(|service| {
                    service.graphs.vars.contains(&var)
                        && service
                            .vars
                            .get(&var)
                            .is_some_and(|state| state.value.is_function())
                })
            })
            .collect();
        for (owner, var) in holders {
            let key = (self.service_net_id_for_name(owner), var);
            if !self.txn(tid).locked.contains(&key) {
                self.acquire_read_lock(owner, var, tid)?;
                self.txn_mut(tid).locked.insert(key);
            }
        }
        self.check_function_writes(writes.iter().map(|(&member, value)| (member, value)))
    }

    /// Park a request on the wait queue for the contended `WaitKey`
    pub fn park_request_key(&mut self, key: WaitKey, parked: ParkedRequest) {
        self.wait_queue.entry(key).or_default().push(parked);
    }

    /// Take the locks released since the last call, to wake whatever is
    /// parked on them. Empty on a quiet loop iteration
    pub fn take_freed_awaiting_wake(&mut self) -> HashSet<WaitKey> {
        std::mem::take(&mut self.freed_awaiting_wake)
    }

    /// Park a request on the wait queue for the contended `(service, var)`
    /// It receives no reply until that variable's lock frees and it is
    /// re-dispatched
    pub fn park_request(&mut self, service: Symbol, var: Symbol, parked: ParkedRequest) {
        let key = WaitKey::Member(self.service_net_id_for_name(service), var);
        self.park_request_key(key, parked);
    }

    /// After a holder releases locks on commit or abort, return the oldest
    /// parked request waiting on each freed lock key, removing it from the
    /// queue. Serving the oldest first is what keeps an older transaction from
    /// being starved by a stream of younger requests.
    pub fn take_ready_waiters(&mut self, freed: &HashSet<WaitKey>) -> Vec<ParkedRequest> {
        freed
            .iter()
            .filter_map(|key| self.take_oldest_waiter(key))
            .collect()
    }

    /// Remove and return the oldest request parked on `key`
    fn take_oldest_waiter(&mut self, key: &WaitKey) -> Option<ParkedRequest> {
        let waiters = self.wait_queue.get_mut(key)?;
        let idx = waiters
            .iter()
            .enumerate()
            .min_by(|(_, a), (_, b)| a.tid().cmp(b.tid()))
            .map(|(i, _)| i)?;
        let oldest = waiters.remove(idx);
        if waiters.is_empty() {
            self.wait_queue.remove(key);
        }
        Some(oldest)
    }

    /// Remove and return all parked requests belonging to a transaction, used
    /// when it aborts so its waiters do not later wake and prepare locks for a
    /// transaction the originator has abandoned.
    pub fn purge_parked_txn(&mut self, tid: &TxnId) -> Vec<ParkedRequest> {
        let mut removed = Vec::new();
        for waiters in self.wait_queue.values_mut() {
            let mut i = 0;
            while i < waiters.len() {
                if waiters[i].tid() == tid {
                    removed.push(waiters.remove(i));
                } else {
                    i += 1;
                }
            }
        }
        self.wait_queue.retain(|_, v| !v.is_empty());
        removed
    }

    /// (request_id, reply_to) for every currently parked request, so the owner
    /// can periodically reassure waiting originators that they are still queued
    /// (keepalive), keeping the wait from hitting the reply timeout.
    pub fn parked_keepalive_targets(&self) -> Vec<(u64, String)> {
        let mut out = Vec::new();
        for waiters in self.wait_queue.values() {
            for p in waiters {
                let pair = match p {
                    ParkedRequest::Action {
                        request_id,
                        reply_to,
                        ..
                    } => (*request_id, reply_to.clone()),
                    ParkedRequest::Lookup {
                        request_id,
                        reply_to,
                        ..
                    } => (*request_id, reply_to.clone()),
                    ParkedRequest::Lock {
                        request_id,
                        reply_to,
                        ..
                    } => (*request_id, reply_to.clone()),
                };
                out.push(pair);
            }
        }
        out
    }

    /// Record this node's canonical address once the network is listening,
    /// so service identities are stable and consistent with the
    /// advertised URL
    pub fn set_local_address(&mut self, addr: String) {
        self.local_address = Some(addr);
    }

    /// Compute the global identity of a service owned by this node. When
    /// the node has a network address, the identity is that address plus
    /// the service slug; otherwise it falls back to the bare name for
    /// local-only execution
    fn compute_service_net_id(&self, service_name: Symbol) -> ServiceNetId {
        let name_str = self.interner.get(service_name);
        match &self.local_address {
            Some(addr) if !addr.is_empty() => ServiceNetId::new(format!("{}/{}", addr, name_str)),
            Some(_) | None => {
                // No network address: fall back to the bare name. On a
                // single node names are unambiguous, and because
                // `local_address` is fixed at startup this choice never
                // changes mid-run
                ServiceNetId::new(name_str)
            }
        }
    }

    /// Record each entry of `remote_url_map` -- service slug to the address
    /// serving it -- in `remote_services`.
    ///
    /// The CLI builds that map from repeated `-i <url>` flags, taking the slug
    /// from each URL's final path segment (`meerkat/src/main.rs`); a slug is
    /// therefore whatever the URL happens to end with, not something the user
    /// states outright.
    ///
    /// A service this program declares itself is never registered as remote,
    /// whatever `-i` says. `lookup` consults `remote_services` before anything
    /// local, so a slug collision would otherwise route a locally declared
    /// service's reads and writes to a peer and leave the local copy
    /// unreachable. Since the slug is implicit, such a collision is easy to
    /// hit by accident, so it is reported rather than quietly dropped.
    pub fn register_remote_services(
        &mut self,
        remote_url_map: &HashMap<String, String>,
        local: &HashSet<Symbol>,
    ) {
        for (svc, url) in remote_url_map {
            let sym = self.interner.insert(svc);
            if local.contains(&sym) {
                println!(
                    "Warning: ignoring '-i {}': '{}' is declared by this program \
                     and is served locally",
                    url, svc
                );
                continue;
            }
            self.remote_services.insert(sym, Address::new(url.as_str()));
            println!("Remote service '{}' registered at {}", svc, url);
        }
    }

    /// Begin creating service `name` (`ManagerHandle::create_service`):
    /// take its lock if it replaces one, and enter its transaction
    pub(crate) fn begin_creation(
        &mut self,
        name: Symbol,
        decls: &[Decl],
    ) -> Result<(Creation, TxnExecution), EvalError> {
        self.ensure_service_visible(name, None)?;
        crate::runtime::tt::check::check_unique_members(name, decls).map_err(|e| {
            EvalError::RuntimeError(
                crate::runtime::node::StaticError::Types(e).message(&self.interner),
            )
        })?;
        let id = self.compute_service_net_id(name);
        let tid = TxnId::new(self.node_id);
        if self.services.contains_key(&name) {
            // Replacing the service also replaces its members and their locks.
            self.acquire_service_lock(name, &tid)?;
        }
        let execution = self.enter_txn(&tid);
        self.txn_mut(&tid).service_locked.insert(id.clone());
        let declaration =
            (!local_service_names(&self.unified_ast).contains(&name)).then(|| Stmt::Service {
                name,
                decls: decls.to_vec(),
            });
        let installed_before = declaration.as_ref().map(|_| self.unified_ast.clone());
        let creation = Creation {
            name,
            tid,
            id,
            declaration,
            installed_before,
            previous: None,
            installed: false,
            published: 0,
        };
        Ok((creation, execution))
    }

    /// Register the service `creation` builds (with its real
    /// `ServiceNetId`) before evaluating any declarations, so action closures
    /// built during initialization are stamped with the correct
    /// `ServiceNetId` instead of `service_net_id_for_name`'s bare-name
    /// fallback. It stays invisible to other transactions until published
    pub(crate) fn install_creation(&mut self, creation: &mut Creation) -> Result<(), EvalError> {
        let name = creation.name;
        // Earlier services may already depend on this not-yet-created owner.
        // Reuse initialization's deferred publication to complete those inputs.
        let mut listeners: HashMap<_, HashSet<_>> = HashMap::new();
        if !self.remote_services.contains_key(&name) {
            for service in self.services.values() {
                for (&def, inputs) in &service.graphs.cross_deps {
                    for &(owner, member) in inputs {
                        if owner == name {
                            listeners
                                .entry(member)
                                .or_default()
                                .insert((service.id.clone(), def));
                        }
                    }
                }
            }
        }
        // The other services' graphs follow from the same declarations
        // and do not change
        let graphs = self.creation_graphs(name, creation.declaration.as_ref(), &creation.tid)?;
        creation.previous = self.services.insert(
            name,
            Service {
                id: creation.id.clone(),
                name,
                vars: HashMap::new(),
                defs: HashMap::new(),
                graphs,
                listeners,
                dep_cache: HashMap::new(),
                initializing: Some(creation.tid.clone()),
                service_lock: Some(creation.tid.clone()),
            },
        );
        creation.installed = true;
        Ok(())
    }

    /// Add an empty table to the service `creation` builds, returning its
    /// binding for the initializers after it
    pub(crate) fn add_table(&mut self, creation: &Creation, name: Symbol) -> (Symbol, Value) {
        let mut state = VarState::new(Value::List { vals: vec![] });
        state.sources = Some(Sources::from([(creation.name, name)]));
        self.add_member(creation, name, state, None)
    }

    /// Add a var, initialized to `value`, to the service `creation` builds
    pub(crate) fn add_var(
        &mut self,
        creation: &Creation,
        name: Symbol,
        value: Value,
    ) -> (Symbol, Value) {
        let mut state = VarState::new(value);
        state.sources = Some(Sources::from([(creation.name, name)]));
        self.add_member(creation, name, state, None)
    }

    /// Add a def, `code`, to the service `creation` builds, computed as
    /// `value` from the pairs `reads`
    pub(crate) fn add_def(
        &mut self,
        creation: &mut Creation,
        name: Symbol,
        code: Expr,
        value: Value,
        reads: &HashMap<(Symbol, Symbol), ReadEntry>,
    ) -> Result<(Symbol, Value), EvalError> {
        let service = creation.name;
        // The functions initialization read from remote owners are part of the
        // types of the members read: the graphs follow them before the def's
        // inputs are settled
        let read = self.remote_functions_read(self.txn(&creation.tid)).len();
        if read > creation.published {
            creation.published = read;
            let graphs =
                self.creation_graphs(service, creation.declaration.as_ref(), &creation.tid)?;
            self.services.get_mut(&service).unwrap().graphs = graphs;
        }
        // Paired, as a def computed on read, with what it read, which must
        // form a batch, as any the def later selects
        if !is_batch(reads.values()) {
            return Err(EvalError::RuntimeError(format!(
                "Cannot initialize '{}.{}': input clocks are missing or inconsistent",
                self.interner.get(service),
                self.interner.get(name),
            )));
        }
        let (vector_clock, sources) = join_receipts(reads.values());
        codec::validate_clock_bounds(vector_clock.len(), vector_clock.values().copied())
            .map_err(|e| EvalError::RuntimeError(e.to_string()))?;
        let mut state = VarState::new(value);
        state.vector_clock = vector_clock;
        state.sources = sources;
        Ok(self.add_member(creation, name, state, Some(code)))
    }

    fn add_member(
        &mut self,
        creation: &Creation,
        name: Symbol,
        mut state: VarState,
        code: Option<Expr>,
    ) -> (Symbol, Value) {
        let value = state.value.clone();
        state.latest_write_txn = Some(creation.tid.clone());
        if let Some(service) = self.services.get_mut(&creation.name) {
            service.vars.insert(name, state);
            if let Some(code) = code {
                service.defs.insert(name, code);
            }
        }
        (name, value)
    }

    /// The graphs to publish the service `creation` initialized with, once
    /// `result` committed it. Validated against the declarations installed
    /// now, without yielding: a code update applied while the service
    /// initialized or committed could not see it. One that changed no
    /// declaration needs no new static check
    pub(crate) fn check_creation(
        &self,
        creation: &Creation,
        result: Result<(), EvalError>,
    ) -> Result<ServiceGraphs, EvalError> {
        self.finish_txn(&creation.tid, result)?;
        if let Some(declaration) = creation
            .declaration
            .as_ref()
            .filter(|_| creation.installed_before.as_ref() != Some(&self.unified_ast))
        {
            let mut ast = [&self.unified_ast[..], std::slice::from_ref(declaration)].concat();
            crate::runtime::node::check_program(&mut ast).map_err(|e| {
                EvalError::RuntimeError(format!(
                    "Static check failed on service '{}': {}",
                    self.interner.get(creation.name),
                    e.message(&self.interner)
                ))
            })?;
        }
        self.creation_graphs(creation.name, creation.declaration.as_ref(), &creation.tid)
    }

    /// Publish the service `creation` built, with `graphs`, and end its
    /// transaction
    pub(crate) fn publish_creation(
        &mut self,
        creation: Creation,
        graphs: ServiceGraphs,
        execution: TxnExecution,
    ) {
        let (svc_name, tid) = (creation.name, &creation.tid);
        // Requests received during initialization remain registered, but
        // receive their initial snapshot only after this instance commits.
        let deferred_members: Vec<_> = self.services[&svc_name].listeners.keys().copied().collect();
        // The remote pairs initialization read stay each def's
        // incorporated inputs, with their clocks, including those its
        // calls reached: those of the graphs it is published with
        let remote_inputs: Vec<_> = graphs
            .cross_deps
            .iter()
            .flat_map(|(&def, inputs)| inputs.iter().map(move |&input| (def, input)))
            .filter(|(_, (owner, _))| self.remote_services.contains_key(owner))
            .filter_map(|(def, input)| {
                let key = (self.service_net_id_for_name(input.0), input.1);
                self.txn(tid)
                    .read_cache
                    .get(&key)
                    .map(|entry| (def, input, entry.clone()))
            })
            .collect();
        let service = self.services.get_mut(&svc_name).unwrap();
        for (def, input, entry) in remote_inputs {
            let cache = service.dep_cache.entry(def).or_default();
            cache.entry(input).or_default().seed(entry);
        }
        // Initialization stored its graphs without following their inputs
        service.graphs = ServiceGraphs::default();
        self.update_service_graphs(svc_name, graphs);
        self.services.get_mut(&svc_name).unwrap().initializing = None;
        self.unified_ast.extend(creation.declaration);
        self.release_all_locks(tid);
        self.leave_and_remove_txn(tid, execution);
        for member in deferred_members {
            self.propagate(svc_name, member);
        }
    }

    /// Discard the service `creation` built after a failure, restoring any
    /// service it replaced, and end its transaction
    pub(crate) fn discard_creation(&mut self, creation: Creation, execution: TxnExecution) {
        if creation.installed {
            self.services.remove(&creation.name);
            if let Some(previous) = creation.previous {
                self.restore_service(previous);
            }
        }
        self.release_all_locks(&creation.tid);
        self.leave_and_remove_txn(&creation.tid, execution);
    }

    /// Bring back `previous`, the instance of a service that a failed
    /// creation set aside to replace. Nothing reached it meanwhile, though
    /// the members its defs read may have changed, and a code update may have
    /// changed what they read. Its graphs follow the declarations installed
    /// now, its remote inputs are subscribed to afresh, which their owners
    /// answer with their current values, and its defs are recomputed
    fn restore_service(&mut self, previous: Service) {
        let (name, id) = (previous.name, previous.id.clone());
        self.services.insert(name, previous);
        if let Some(graphs) = self.service_graphs([name]).remove(&name) {
            self.update_service_graphs(name, graphs);
        }
        let service = &self.services[&name];
        let remote: Vec<_> = Self::listener_edges(name, service)
            .filter(|(owner, ..)| !self.services.contains_key(owner))
            .collect();
        for (owner, member, def) in remote {
            self.subscribe_remote(owner, member, id.clone(), def);
        }
        let defs: Vec<_> = self.services[&name].graphs.defs.iter().copied().collect();
        for def in defs {
            if self.recompute_def(name, def) {
                self.propagate(name, def);
            }
        }
    }

    /// The graphs of service `name`, being created under `tid`: from the
    /// declarations installed now, with `declaration`, its own, if they lack
    /// it, and the functions `tid` read from remote owners, which are part of
    /// the types of the members read. They must be complete and acyclic
    fn creation_graphs(
        &self,
        name: Symbol,
        declaration: Option<&Stmt>,
        tid: &TxnId,
    ) -> Result<ServiceGraphs, EvalError> {
        let ast = match declaration {
            Some(declaration) => {
                Cow::Owned([&self.unified_ast[..], std::slice::from_ref(declaration)].concat())
            }
            None => Cow::Borrowed(&self.unified_ast[..]),
        };
        let read = self.remote_functions_read(self.txn(tid));
        let mut graphs = self.graphs_of(&ast, [name], &read);
        self.check_graphs(&graphs)?;
        Ok(graphs.remove(&name).unwrap_or_default())
    }

    /// Update pre-computed dependency graphs for a service, drop the cached
    /// deliveries of inputs its defs no longer read, and re-wire reactive
    /// listeners
    ///
    /// Args:
    ///     `svc_name` (`Symbol`): The target service symbol
    ///     `new_graphs` (`ServiceGraphs`): The new pre-computed service graphs
    ///
    /// Returns:
    ///     `()`
    pub fn update_service_graphs(&mut self, svc_name: Symbol, new_graphs: ServiceGraphs) {
        let (updated_id, old_edges, edges) = match self.services.get_mut(&svc_name) {
            Some(service) => {
                let old_edges: HashSet<_> = Self::listener_edges(svc_name, service).collect();
                service.graphs = new_graphs;
                let graphs = &service.graphs;
                service.dep_cache.retain(|def, _| graphs.defs.contains(def));
                for (&def, cache) in service.dep_cache.iter_mut() {
                    cache.retain(|&input, _| graphs.reads(svc_name, def, input));
                }
                let edges: HashSet<_> = Self::listener_edges(svc_name, service).collect();
                (service.id.clone(), old_edges, edges)
            }
            None => return,
        };

        // The registrations of this service's defs are those its graphs imply:
        // an edge no longer implied is retired, a new one followed
        for &(owner, member, listener_def) in old_edges.difference(&edges) {
            if let Some(listener_set) = self
                .services
                .get_mut(&owner)
                .and_then(|service| service.listeners.get_mut(&member))
            {
                listener_set.remove(&(updated_id.clone(), listener_def));
            }
        }
        for &(owner, member, listener_def) in edges.difference(&old_edges) {
            self.follow_input((svc_name, listener_def), (owner, member));
        }
    }

    /// The `(owner, member, def)` listener registrations `service`'s graphs imply
    fn listener_edges(
        svc_name: Symbol,
        service: &Service,
    ) -> impl Iterator<Item = (Symbol, Symbol, Symbol)> + '_ {
        let graphs = &service.graphs;
        graphs.defs.iter().flat_map(move |&def| {
            graphs
                .inputs(svc_name, def)
                .map(move |(owner, member)| (owner, member, def))
        })
    }

    /// Initialization is private to its transaction, including cache reads.
    /// Ordinary service locks alone cannot protect non-transactional readers.
    pub(crate) fn ensure_service_visible(
        &self,
        service: Symbol,
        txn_id: Option<&TxnId>,
    ) -> Result<(), EvalError> {
        if self
            .services
            .get(&service)
            .and_then(|s| s.initializing.as_ref())
            .is_some_and(|owner| Some(owner) != txn_id)
        {
            return Err(EvalError::RuntimeError(format!(
                "Service '{}' is still initializing",
                self.interner.get(service)
            )));
        }
        Ok(())
    }

    /// Begin reading `service.member`, under `tid` if given. Inside a
    /// transaction, the read is locked and repeatable, and a def is computed
    /// from the transaction's view (`memoise`). Outside one, it is the stored
    /// pair. A remote member is read from its owner: inside a transaction,
    /// the owner reads it under the shared id and joins as a participant.
    ///
    /// Raises:
    ///     EvalError::VarNotFound: If the member does not exist in the service
    ///     EvalError::ServiceNotFound: If the service is not found
    pub(crate) fn begin_read(
        &mut self,
        member: Symbol,
        service: Symbol,
        tid: Option<&TxnId>,
    ) -> Result<Read, EvalError> {
        if let Some(tid) = tid {
            self.check_txn(tid)?;
        }
        if self.remote_services.contains_key(&service) {
            return self.send_lookup(service, member, tid).map(Read::Remote);
        }
        self.ensure_service_visible(service, tid)?;
        let Some(tid) = tid else {
            return self.stored_entry(service, member).map(Read::Done);
        };
        // Transaction state is keyed by (service id, member), so the same
        // name in different services never collides
        let key = (self.service_net_id_for_name(service), member);
        if let Some(write) = self.txn(tid).written.get(&key) {
            let committed = &self.services[&service].vars[&member].value;
            // Not yet committed, so it has no clock
            return Ok(Read::Done((
                write.read(committed),
                None,
                Some(Sources::from([(service, member)])),
            )));
        }
        if let Some(cached) = self
            .txn(tid)
            .read_cache
            .get(&key)
            .or_else(|| self.txn(tid).computed.get(&key))
        {
            return Ok(Read::Done(cached.clone()));
        }
        if !self.txn(tid).locked.contains(&key) {
            self.acquire_read_lock(service, member, tid)?;
            self.txn_mut(tid).locked.insert(key.clone());
        }
        if let Some(code) = self.def_code(service, member) {
            return Ok(Read::Compute(code));
        }
        let entry = self.stored_entry(service, member)?;
        self.txn_mut(tid).read_cache.insert(key, entry.clone());
        Ok(Read::Done(entry))
    }

    /// Read a member's currently stored local value without locks or RPCs
    /// (used by watch evaluation). Remote services are rejected at once (#317).
    pub(crate) fn lookup_stored(
        &self,
        service: Symbol,
        member: Symbol,
    ) -> Result<Value, EvalError> {
        if self.remote_services.contains_key(&service) {
            return Err(EvalError::RuntimeError(REMOTE_WATCH_UNSUPPORTED.into()));
        }
        self.ensure_service_visible(service, None)?;
        self.stored_entry(service, member)
            .map(|(value, _, _)| value)
    }

    fn stored_entry(&self, service: Symbol, member: Symbol) -> Result<ReadEntry, EvalError> {
        self.services
            .get(&service)
            .and_then(|s| s.vars.get(&member))
            .map(VarState::entry)
            .ok_or_else(|| {
                EvalError::VarNotFound(format!(
                    "Variable '{}' not found in service '{}'",
                    self.interner.get(member),
                    self.interner.get(service)
                ))
            })
    }

    /// The code of `def`, if it is one
    fn def_code(&self, service: Symbol, def: Symbol) -> Option<Expr> {
        self.services.get(&service)?.defs.get(&def).cloned()
    }

    /// Memoise `value`, the value of `def` that `tid` computed on read (task
    /// 12), paired with the clock and Sources of what its evaluation read,
    /// `reads` (§1a). Inputs it did not read, such as those of a branch not
    /// taken, cannot affect the value, so the pair does not depend on them.
    /// Outside a transaction a def is pushed: propagation recomputes and
    /// stores it when an input changes. Inside one it is pulled, because a
    /// transaction's own writes are buffered and propagate only at commit.
    /// The asymmetry is deliberate.
    pub(crate) fn memoise(
        &mut self,
        tid: &TxnId,
        def: (Symbol, Symbol),
        value: Value,
        reads: &HashMap<(Symbol, Symbol), ReadEntry>,
    ) -> Result<ReadEntry, EvalError> {
        self.check_txn(tid)?;
        let (clock, sources) = join_receipts(reads.values());
        let entry = (value, Some(clock), sources);
        let key = (self.service_net_id_for_name(def.0), def.1);
        self.txn_mut(tid).computed.insert(key, entry.clone());
        Ok(entry)
    }

    /// Column names of a table on `service_name`, in schema order.
    pub(crate) fn table_field_names(
        &self,
        service_name: Symbol,
        table_name: Symbol,
    ) -> Option<Vec<Symbol>> {
        table_decl_in_service(&self.unified_ast, service_name, table_name)
            .map(|fields| fields.iter().map(|f| f.name).collect())
    }

    /// Prepare to write an existing action target: lock it, upgrading a read
    /// lock if necessary, and forget the defs computed from it
    fn begin_write(
        &mut self,
        service: Symbol,
        member: Symbol,
        tid: &TxnId,
    ) -> Result<(ServiceNetId, Symbol), EvalError> {
        self.ensure_service_visible(service, Some(tid))?;
        self.acquire_write_lock(service, member, tid, false)?;
        let key = (self.service_net_id_for_name(service), member);
        self.txn_mut(tid).locked.insert(key.clone());
        self.invalidate(tid, key.clone());
        Ok(key)
    }

    /// Forget the defs on this node that `tid` computed from `member`, directly
    /// or through other defs (§3a of task 12): a walk of the listeners that
    /// evaluates nothing and cannot fail. The next read recomputes them
    fn invalidate(&mut self, tid: &TxnId, member: (ServiceNetId, Symbol)) {
        let mut stack = vec![member];
        let mut seen = HashSet::new();
        while let Some(key) = stack.pop() {
            if !seen.insert(key.clone()) {
                continue;
            }
            self.txn_mut(tid).computed.remove(&key);
            if let Some(listeners) = self
                .service_name_for_net_id(&key.0)
                .and_then(|svc| self.services[&svc].listeners.get(&key.1))
            {
                stack.extend(listeners.iter().cloned());
            }
        }
    }

    /// Stage an assignment until commit. Later reads in this transaction
    /// see the buffered value, which has no commit stamp yet.
    pub(crate) fn assign(
        &mut self,
        service_name: Symbol,
        var_name: Symbol,
        value: Value,
        tid: &TxnId,
    ) -> Result<(), EvalError> {
        let key = self.begin_write(service_name, var_name, tid)?;
        self.txn_mut(tid)
            .written
            .insert(key, BufferedWrite::Set(value));
        Ok(())
    }

    // helper function to get the vector clock for a particular var def
    fn get_clock(&self, service_name: &Symbol, var: &Symbol) -> Option<&VClock> {
        let svc = self.services.get(service_name)?;
        let vars = svc.vars.get(var)?;
        Some(&vars.vector_clock)
    }

    /// Compute and admit the simultaneous write stamp before changing any value.
    pub(super) fn write_clock(
        &self,
        read_clock: VClock,
        write_set: &HashSet<(Symbol, Symbol)>,
    ) -> Result<VClock, EvalError> {
        let v_base = join_clocks(
            std::iter::once(&read_clock).chain(
                write_set
                    .iter()
                    .filter_map(|(svc, var)| self.get_clock(svc, var)),
            ),
        );
        commit_clock(v_base, write_set)
    }

    /// §5.2's `V_base` and `W` for everything `txn` has done so far, on this
    /// node and on the participants that replied to it: the clocks of the
    /// snapshots it read and the prior clocks of the vars it overwrote, and
    /// those vars
    ///
    /// Reads are taken from the snapshots the transaction recorded, not the
    /// current state, which may have moved on since
    pub fn transaction_history(&self, txn: &Transaction) -> (VClock, HashSet<(Symbol, Symbol)>) {
        let local_writes: Vec<_> = txn
            .written
            .keys()
            .filter_map(|(sid, var)| self.service_name_for_net_id(sid).map(|n| (n, *var)))
            .collect();
        let v_base = join_clocks(
            txn.read_cache
                .values()
                .filter_map(|(_, clock, _)| clock.as_ref())
                .chain(
                    local_writes
                        .iter()
                        .filter_map(|(svc, var)| self.get_clock(svc, var)),
                )
                .chain([&txn.participant_history]),
        );
        let mut write_set = txn.participant_writes.clone();
        write_set.extend(local_writes);
        (v_base, write_set)
    }

    /// Buffer only new rows. A table replaced earlier in the transaction
    /// already has a complete staged value, so extend that value instead.
    pub(crate) fn append_table_row(
        &mut self,
        service_name: Symbol,
        table_name: Symbol,
        row: Value,
        tid: &TxnId,
    ) -> Result<(), EvalError> {
        use std::collections::hash_map::Entry;

        let key = self.begin_write(service_name, table_name, tid)?;
        let is_list = matches!(
            self.services[&service_name].vars[&table_name].value,
            Value::List { .. }
        );
        match self.txn_mut(tid).written.entry(key) {
            Entry::Occupied(mut entry) => {
                if let BufferedWrite::Set(Value::List { vals }) | BufferedWrite::Append(vals) =
                    entry.get_mut()
                {
                    vals.push(row);
                    return Ok(());
                }
            }
            Entry::Vacant(entry) => {
                if is_list {
                    entry.insert(BufferedWrite::Append(vec![row]));
                    return Ok(());
                }
            }
        }
        Err(EvalError::TypeError("insert target is not a table".into()))
    }

    pub(crate) fn propagate(&mut self, service_name: Symbol, changed_var: Symbol) {
        // #24: event-driven reactivity over the listener graph. A change to a
        // member notifies its listeners: a local one advances through the
        // batches its inputs allow and, if its pair changed, notifies its own
        // listeners in turn; one on another node is sent an Update
        let mut worklist: Vec<(Symbol, Symbol)> = vec![(service_name, changed_var)];

        while let Some((svc, member)) = worklist.pop() {
            let listeners: Vec<(ServiceNetId, Symbol)> = self
                .services
                .get(&svc)
                .and_then(|s| s.listeners.get(&member))
                .map(|set| set.iter().cloned().collect())
                .unwrap_or_default();

            for (listener_id, listener_def) in listeners {
                match self.service_name_for_net_id(&listener_id) {
                    Some(lsvc) => {
                        if self.recompute_def(lsvc, listener_def) {
                            worklist.push((lsvc, listener_def));
                        }
                    }
                    None => {
                        self.emit_update(&listener_id, listener_def, svc, member);
                    }
                }
            }
        }
    }

    /// The pairs `def` may select for `input`, oldest first (§3.2): the
    /// deliveries of a cross-service member, starting with the one it
    /// incorporated; else the single current pair of a visible local member.
    /// A remote member without a delivery, or a local one still
    /// initializing, has none; a remote member is never read live here
    fn input_candidates(
        &self,
        (svc, def): (Symbol, Symbol),
        (owner, member): (Symbol, Symbol),
    ) -> Option<Cow<'_, InputState>> {
        self.ensure_service_visible(owner, None).ok()?;
        let delivered = (owner != svc)
            .then(|| {
                self.services
                    .get(&svc)?
                    .dep_cache
                    .get(&def)?
                    .get(&(owner, member))
            })
            .flatten();
        match delivered {
            Some(state) => state.newest().map(|_| Cow::Borrowed(state)),
            None if self.remote_services.contains_key(&owner) => None,
            None => {
                let state = self.services.get(&owner)?.vars.get(&member)?;
                Some(Cow::Owned(InputState::seeded(state.entry())))
            }
        }
    }

    /// Make changes of `input` reach `def`: a listener on a local owner,
    /// otherwise a subscription, whose first Update carries the input's pair
    fn follow_input(&mut self, (svc, def): (Symbol, Symbol), (owner, member): (Symbol, Symbol)) {
        let Some(listener) = self.services.get(&svc).map(|service| service.id.clone()) else {
            return;
        };
        match self.services.get_mut(&owner) {
            Some(service) => {
                service
                    .listeners
                    .entry(member)
                    .or_default()
                    .insert((listener, def));
            }
            None => self.subscribe_remote(owner, member, listener, def),
        }
    }

    fn install_recomputed(
        &mut self,
        (svc, def): (Symbol, Symbol),
        value: Value,
        clock: VClock,
        sources: Option<Sources>,
    ) -> bool {
        let Some(service) = self.services.get_mut(&svc) else {
            log::warn!(
                "recompute_def: service '{}' disappeared after recompute",
                self.interner.get(svc)
            );
            return false;
        };
        if let Some(state) = service.vars.get_mut(&def) {
            let differs =
                state.value != value || state.vector_clock != clock || state.sources != sources;
            state.value = value;
            state.vector_clock = clock;
            state.sources = sources;
            differs
        } else {
            let mut state = VarState::new(value);
            state.vector_clock = clock;
            state.sources = sources;
            service.vars.insert(def, state);
            true
        }
    }

    /// Whether a delivery of `input` is pending for `def`, so it can root a
    /// batch
    fn has_pending(&self, (svc, def): (Symbol, Symbol), input: (Symbol, Symbol)) -> bool {
        self.services
            .get(&svc)
            .and_then(|service| service.dep_cache.get(&def)?.get(&input))
            .is_some_and(|state| !state.pending.is_empty())
    }

    /// Advance `selection`, one position per chain, to the least batch at or
    /// above it that the gate of §5.3 accepts: while some selected pair has
    /// not caught up with the join of all selected clocks on a dimension its
    /// value depends on, select the least later candidate of that chain that
    /// has. Each step moves one chain forward and never back, so this ends.
    /// While the clocks of every chain grow along it, as the deliveries of
    /// one code generation do (§5 of the semantics assumes fixed
    /// generations), it fails only when a chain has no such candidate, and
    /// then no acceptable batch at or above `selection` exists (DESIGN D-6)
    fn close_batch(chains: &[Chain], selection: &mut [usize]) -> bool {
        loop {
            let target =
                join_clocks(selected(chains, selection).filter_map(|(_, clock, _)| clock.as_ref()));
            let Some(k) = selected(chains, selection).position(|entry| !reached(&target, entry))
            else {
                return true;
            };
            let mut later = selection[k] + 1..chains[k].state.len();
            let Some(next) = later.find(|&i| reached(&target, chains[k].state.version(i))) else {
                return false;
            };
            selection[k] = next;
        }
    }

    /// Evaluate `expr`, the code of `def`, against the least batch of its
    /// static `inputs` at or above the first pending delivery of `root`, or
    /// at or above the incorporated pairs when there is none, and install the
    /// result. `close_batch` selects the
    /// batch, so its value agrees with the clock and Sources it is gated
    /// with; evaluation reads nothing but the batch. An input whose owner
    /// runs neither here nor remotely can never arrive: it is left out, and
    /// leaves the def's Sources unknown. A batch whose evaluation fails is
    /// incorporated all the same, so the failure does not hold back the
    /// deliveries after it
    ///
    /// Returns:
    ///     Whether the installed pair changed; None while no acceptable batch
    ///     exists or an input has no pair yet
    fn advance_batch(
        &mut self,
        (svc, def): (Symbol, Symbol),
        expr: &Expr,
        root: Option<(Symbol, Symbol)>,
        inputs: &[(Symbol, Symbol)],
    ) -> Result<Option<bool>, EvalError> {
        let mut chains = Vec::new();
        let mut absent = false;
        for &input in inputs {
            if !self.services.contains_key(&input.0) && !self.remote_services.contains_key(&input.0)
            {
                absent = true;
                continue;
            }
            let Some(state) = self.input_candidates((svc, def), input) else {
                return Ok(None);
            };
            chains.push(Chain { input, state });
        }
        let mut selection: Vec<_> = chains
            .iter()
            .map(|chain| match root {
                Some(root) if chain.input == root => chain.state.incorporated(),
                _ => 0,
            })
            .collect();
        if !Self::close_batch(&chains, &mut selection) {
            return Ok(None);
        }
        let values = chains
            .iter()
            .zip(&selection)
            .map(|(chain, &i)| (chain.input, chain.state.version(i).0.clone()))
            .collect();
        let result = eval_now(expr, &[], self, svc, Snapshot::Inputs(&values));
        let (clock, sources) = join_receipts(selected(&chains, &selection));
        // Release the borrowed queues before consuming the selected deliveries.
        let adopted: Vec<_> = chains
            .iter()
            .zip(selection)
            .filter_map(|(chain, i)| {
                Some((chain.input, i.checked_sub(chain.state.incorporated())?))
            })
            .collect();
        if let Some(cache) = self
            .services
            .get_mut(&svc)
            .and_then(|s| s.dep_cache.get_mut(&def))
        {
            for (input, index) in adopted {
                if let Some(state) = cache.get_mut(&input) {
                    state.adopt_pending(index);
                }
            }
        }
        let value = result?;
        let sources = sources.filter(|_| !absent);
        Ok(Some(self.install_recomputed(
            (svc, def),
            value,
            clock,
            sources,
        )))
    }

    /// Advance `def` through the batches its inputs allow (§3.3.2): the base
    /// observation first, unless `delivered` says a pending delivery is
    /// the only change, then each input with a pending delivery roots a
    /// batch, until no root yields one. Each batch adopted consumes a
    /// delivery, so this ends. A batch whose evaluation fails is adopted all
    /// the same (`advance_batch`), so the batches after it are still tried
    ///
    /// Returns:
    ///     Whether the installed pair changed, and the first failure
    fn advance_def(
        &mut self,
        (svc, def): (Symbol, Symbol),
        delivered: bool,
    ) -> (bool, Option<EvalError>) {
        let Some(expr) = self.def_code(svc, def) else {
            log::warn!(
                "recompute_def: def '{}' not found in service '{}'",
                self.interner.get(def),
                self.interner.get(svc)
            );
            return (false, None);
        };
        let service = &self.services[&svc];
        if service.initializing.is_some() {
            return (false, None);
        }
        let inputs: Vec<_> = service.graphs.inputs(svc, def).collect();
        let mut changed = false;
        let mut failed = None;
        let mut base = !delivered;
        let mut waited = HashSet::new();
        loop {
            let root =
                if base {
                    base = false;
                    None
                } else {
                    match inputs.iter().copied().find(|&input| {
                        !waited.contains(&input) && self.has_pending((svc, def), input)
                    }) {
                        Some(root) => Some(root),
                        None => break,
                    }
                };
            match self.advance_batch((svc, def), &expr, root, &inputs) {
                Ok(Some(differs)) => {
                    changed |= differs;
                    waited.clear();
                }
                Ok(None) => {
                    if let Some(root) = root {
                        waited.insert(root);
                    }
                }
                // Adopted all the same, so the pairs retained changed
                Err(e) => {
                    failed.get_or_insert(e);
                    waited.clear();
                }
            }
        }
        (changed, failed)
    }

    /// Recompute `def` from the paired snapshots of its inputs: whether its
    /// value, clock or Sources changed
    pub(crate) fn recompute_def(&mut self, svc: Symbol, def: Symbol) -> bool {
        self.recompute_from(svc, def, false)
    }

    /// `recompute_def` after a delivery (`delivered`): the pending deliveries,
    /// not the base observation, are what can advance `def`. A failed
    /// evaluation is logged, as for any propagation; the batches installed
    /// before and after it are notified all the same
    fn recompute_from(&mut self, svc: Symbol, def: Symbol, delivered: bool) -> bool {
        let (changed, failed) = self.advance_def((svc, def), delivered);
        if let Some(e) = failed {
            log::warn!(
                "propagation of def '{}' failed: {}",
                self.interner.get(def),
                e
            );
        }
        changed
    }

    /// The first of `defs`, introduced by a committed code update, that has no
    /// value yet. Each is advanced against its paired inputs as propagation
    /// would, so one whose inputs allow a batch installs its first value or
    /// reports why its evaluation fails; one that lacks an input keeps
    /// waiting for propagation to deliver it
    pub fn first_values(
        &mut self,
        defs: &[(Symbol, Symbol)],
    ) -> Result<Option<(Symbol, Symbol)>, EvalError> {
        for &(svc, def) in defs {
            let Some(service) = self.services.get(&svc) else {
                return Ok(Some((svc, def)));
            };
            if service.vars.contains_key(&def) {
                continue;
            }
            if !service.defs.contains_key(&def) {
                return Ok(Some((svc, def)));
            }
            match self.advance_def((svc, def), false) {
                (false, Some(e)) => {
                    return Err(EvalError::RuntimeError(format!(
                        "Update committed, but '{}.{}' cannot be initialized: {}",
                        self.interner.get(svc),
                        self.interner.get(def),
                        e
                    )))
                }
                (false, None) => return Ok(Some((svc, def))),
                // A batch after the one giving the first value failed, as
                // any propagation may
                (true, Some(e)) => log::warn!(
                    "propagation of def '{}' failed: {}",
                    self.interner.get(def),
                    e
                ),
                (true, None) => {}
            }
            self.propagate(svc, def);
        }
        Ok(None)
    }

    /// Admit the code update `peer` asks for, to apply in a task of its own
    /// (`Work::Update`): the one place a node takes a peer's update. A
    /// refused request is answered here, and a peer with
    /// `MAX_PENDING_UPDATES_PER_PEER` being applied or held is refused
    /// another. The update counts, and its peer receives keepalives, from
    /// here on: applying it may wait on a remote call, during which the peer
    /// can ask for another
    fn admit_update(
        &mut self,
        peer: String,
        request_id: u64,
        txn_id: Option<TxnId>,
        service_name: &str,
        source: &str,
        reply_to: String,
    ) -> Option<Work> {
        let key = (peer, request_id);
        let pending = self
            .admitted_updates
            .keys()
            .filter(|(admitted, _)| *admitted == key.0)
            .count();
        let stmts = if self.admitted_updates.contains_key(&key) {
            Err("An update with this request ID is already pending".to_string())
        } else if pending >= MAX_PENDING_UPDATES_PER_PEER {
            Err("Too many pending updates from this peer".to_string())
        } else if let Some(Err(refused)) = txn_id.as_ref().map(|tid| self.check_txn_active(tid)) {
            // Its transaction has been decided: committing, it could finish
            // and go before the update runs; aborted, it must not run
            Err(refused.to_string())
        } else if let Some(tid) = txn_id
            .as_ref()
            .filter(|tid| self.txns.get(tid).is_some_and(|e| e.active_execs() > 0))
        {
            // Applied within an execution of it, the update would install
            // what it read of that execution's uncommitted writes; entered,
            // it would keep that execution, perhaps another update, from
            // committing
            Err(EvalError::RunningTransaction(format!(
                "cannot apply a code update inside executing transaction {tid:?}"
            ))
            .to_string())
        } else {
            codec::decode_update_service_request(service_name, source, &mut self.interner)
                .map_err(|e| e.to_string())
                .and_then(|(_, source)| {
                    crate::runtime::parser::parse_string(&source, &mut self.interner)
                })
        };
        // A refused request is not admitted, and leaves any admission under
        // its key alone
        let stmts = match stmts {
            Ok(stmts) => stmts,
            Err(error) => {
                self.reply_update_service(request_id, &reply_to, Some(error));
                return None;
            }
        };
        // Under a transaction, entered now, so an abort arriving before
        // its task runs finds it
        let update = match txn_id {
            Some(tid) => {
                let execution = self.enter_txn(&tid);
                crate::runtime::update::Transaction::entered(tid, execution, stmts)
            }
            None => crate::runtime::update::Transaction::new(stmts),
        };
        let admission = Admission {
            reply: UpdateReply::Peer(reply_to),
            stage: AdmissionStage::Applying,
        };
        self.admitted_updates.insert(key.clone(), admission);
        Some(Work::Update { key, update })
    }

    /// The outcome of applying the update admitted under `key`: one applied
    /// is held until the defs it introduces have first values
    /// (`complete_code_updates`), a failure answered, retiring its admission
    pub(crate) fn applied_update(
        &mut self,
        key: UpdateKey,
        result: Result<Vec<(Symbol, Symbol)>, EvalError>,
    ) {
        match result {
            Ok(defs) => {
                if let Some(admission) = self.admitted_updates.get_mut(&key) {
                    admission.stage = AdmissionStage::Completing {
                        defs,
                        deadline: TimerInstant::now() + FIRST_VALUE_TIMEOUT,
                    };
                }
            }
            Err(error) => {
                if let Some(admission) = self.admitted_updates.remove(&key) {
                    self.answer_update(key.1, admission.reply, Err(error));
                }
            }
        }
    }

    /// Hold this node's own committed code update until each of `defs`, the
    /// defs it introduces, has a first value, as for a peer's: the returned
    /// receiver has the outcome, at the latest by `FIRST_VALUE_TIMEOUT`
    pub(crate) fn hold_for_first_values(
        &mut self,
        defs: Vec<(Symbol, Symbol)>,
    ) -> oneshot::Receiver<Result<(), EvalError>> {
        let (reply, outcome) = oneshot::channel();
        let admission = Admission {
            reply: UpdateReply::Local(reply),
            stage: AdmissionStage::Completing {
                defs,
                deadline: TimerInstant::now() + FIRST_VALUE_TIMEOUT,
            },
        };
        // No peer's ID is empty
        let key = (String::new(), Self::next_request_id());
        self.admitted_updates.insert(key, admission);
        self.complete_code_updates();
        outcome
    }

    /// Advance applied updates using paired inputs already available locally,
    /// answering each whose new defs all have values, or cannot have them.
    /// One still waiting is answered only by `expire_code_updates`, once
    /// its deadline has passed. This does not wait for a first value or
    /// start an RPC.
    pub fn complete_code_updates(&mut self) {
        self.settle_code_updates(None)
    }

    /// `complete_code_updates`, also answering each update whose deadline
    /// is at or before `cutoff` as committed without its first values. The
    /// runtime loop calls it only once it has taken the events queued at
    /// that cutoff, so a value already queued then still counts
    pub(crate) fn expire_code_updates(&mut self, cutoff: TimerInstant) {
        self.settle_code_updates(Some(cutoff))
    }

    fn settle_code_updates(&mut self, cutoff: Option<TimerInstant>) {
        let mut admitted = std::mem::take(&mut self.admitted_updates);
        let mut finished = Vec::new();
        for (key, admission) in &admitted {
            let AdmissionStage::Completing { defs, deadline } = &admission.stage else {
                continue;
            };
            let result = match self.first_values(defs) {
                Ok(None) => Ok(()),
                Ok(Some(_)) if cutoff.is_none_or(|cutoff| cutoff < *deadline) => continue,
                Ok(Some(waiting)) => Err(self.uninitialized(waiting)),
                Err(e) => Err(e),
            };
            finished.push((key.clone(), result));
        }
        for (key, result) in finished {
            let admission = admitted.remove(&key).expect("finished above");
            self.answer_update(key.1, admission.reply, result);
        }
        self.admitted_updates.extend(admitted);
    }

    /// Answer a code update, request `request_id` if a peer's, with `result`
    fn answer_update(&self, request_id: u64, reply: UpdateReply, result: Result<(), EvalError>) {
        match reply {
            UpdateReply::Peer(reply_to) => {
                let error = result.err().map(|e| e.to_string());
                self.reply_update_service(request_id, &reply_to, error);
            }
            UpdateReply::Local(outcome) => {
                let _ = outcome.send(result);
            }
        }
    }

    /// Answer an `UpdateServiceRequest`, unless its sender gave no address
    fn reply_update_service(&self, request_id: u64, reply_to: &str, error: Option<String>) {
        if !reply_to.is_empty() {
            self.send_oneway(
                Address::new(reply_to),
                MeerkatMessage::UpdateServiceResponse { request_id, error },
            );
        }
    }

    /// Whether peers are still owed work: the outcome of a participant
    /// transaction, a parked request, or a code update's reply. Work running
    /// in a task is the runtime's to count
    pub(crate) fn owes_peers(&self) -> bool {
        !self.txns.is_empty()
            || self.wait_queue.values().any(|parked| !parked.is_empty())
            || !self.admitted_updates.is_empty()
    }

    /// Answer every held code update now, as at its own deadline: success if
    /// its first values have arrived, else the error that it committed without
    /// them. A node shutting down cannot wait for them any longer.
    pub(crate) fn finish_held_updates(&mut self) {
        let now = TimerInstant::now();
        for admission in self.admitted_updates.values_mut() {
            if let AdmissionStage::Completing { deadline, .. } = &mut admission.stage {
                *deadline = (*deadline).min(now);
            }
        }
        self.expire_code_updates(now);
    }

    /// Refuse every parked request: a node shutting down cannot wait for the
    /// lock it needs
    pub(crate) fn refuse_parked(&mut self) {
        let queues = std::mem::take(&mut self.wait_queue);
        for parked in queues.into_values().flatten() {
            self.refuse(parked);
        }
    }

    /// Refuse one parked request because the node is shutting down
    fn refuse(&self, parked: ParkedRequest) {
        let (request_id, reply_to, refused) = match parked {
            ParkedRequest::Action {
                request_id,
                reply_to,
                ..
            } => (request_id, reply_to, Refused::Action),
            ParkedRequest::Lookup {
                request_id,
                reply_to,
                ..
            } => (request_id, reply_to, Refused::Lookup),
            ParkedRequest::Lock {
                request_id,
                reply_to,
                txn_id,
                ..
            } => (request_id, reply_to, Refused::Lock(txn_id)),
        };
        self.send_oneway(Address::new(reply_to), refusal(request_id, refused));
    }

    /// While shutting down, refuse a request that would start new work: one
    /// for a transaction this node is not already part of, a code update or a
    /// source request. A new subscription is dropped. Replies, deliveries,
    /// decisions, and requests of pending or running transactions are owed
    /// and pass. Returns whether the message was refused or dropped.
    fn refused_while_shutting_down(&self, msg: &MeerkatMessage) -> bool {
        let owed = |tid: &TxnId| self.txns.contains_key(tid);
        let (request_id, reply_to, refused) = match msg {
            MeerkatMessage::LookupRequest {
                request_id,
                reply_to,
                txn_id,
                ..
            } if !txn_id.as_ref().is_some_and(owed) => (request_id, reply_to, Refused::Lookup),
            MeerkatMessage::ActionRequest {
                request_id,
                reply_to,
                txn_id,
                ..
            } if !txn_id.as_ref().is_some_and(owed) => (request_id, reply_to, Refused::Action),
            MeerkatMessage::LockRequest {
                request_id,
                reply_to,
                txn_id,
                ..
            } if !owed(txn_id) => (request_id, reply_to, Refused::Lock(txn_id.clone())),
            MeerkatMessage::UpdateServiceRequest {
                request_id,
                reply_to,
                ..
            } => (request_id, reply_to, Refused::Update),
            MeerkatMessage::ServiceCodeRequest {
                request_id,
                reply_to,
                ..
            } => (request_id, reply_to, Refused::Code),
            MeerkatMessage::RequestUpdates { .. } => return true,
            _ => return false,
        };
        if !reply_to.is_empty() {
            let refusal = refusal(*request_id, refused);
            self.send_oneway(Address::new(reply_to), refusal);
        }
        true
    }

    /// Reassure requests waiting on locks, or on a code update being applied
    /// or awaiting first values.
    pub fn keepalive_waiters(&self) {
        let mut targets = self.parked_keepalive_targets();
        targets.extend(
            self.admitted_updates.iter().filter_map(
                |(&(_, request_id), admission)| match &admission.reply {
                    UpdateReply::Peer(reply_to) if !reply_to.is_empty() => {
                        Some((request_id, reply_to.clone()))
                    }
                    UpdateReply::Peer(_) | UpdateReply::Local(_) => None,
                },
            ),
        );
        for (request_id, reply_to) in targets {
            self.send_oneway(
                Address::new(&reply_to),
                MeerkatMessage::WaitParked { request_id },
            );
        }
    }

    /// The failure of a committed code update whose new `def` has no value yet
    pub fn uninitialized(&self, (svc, def): (Symbol, Symbol)) -> EvalError {
        EvalError::RuntimeError(format!(
            "Update committed, but '{}.{}' has not received consistent inputs yet",
            self.interner.get(svc),
            self.interner.get(def)
        ))
    }

    /// #24: fire-and-forget send (no reply awaited).
    pub fn send_oneway(&self, addr: Address, msg: MeerkatMessage) {
        if let Some(net) = self.network.as_ref() {
            if let Err(e) = net.send_message(addr.clone(), msg) {
                log::warn!("send_oneway to {} failed: {}", addr.0, e);
            }
        }
    }

    /// #24: send the current value of `svc.member` to a remote listener.
    fn emit_update(
        &self,
        listener_id: &ServiceNetId,
        listener_def: Symbol,
        svc: Symbol,
        member: Symbol,
    ) {
        if self.ensure_service_visible(svc, None).is_err() {
            return;
        }
        let reply_to = match self.listener_addrs.get(listener_id) {
            Some(a) => a.clone(),
            None => {
                log::warn!(
                    "emit_update: no reply address for listener '{}'",
                    listener_id.0
                );
                return;
            }
        };
        let state = match self.services.get(&svc).and_then(|s| s.vars.get(&member)) {
            Some(state) => state,
            None => {
                log::warn!(
                    "emit_update: member '{}' not found in service '{}'",
                    self.interner.get(member),
                    self.interner.get(svc)
                );
                return;
            }
        };
        let net_val = match codec::encode_value(&state.value, &self.interner) {
            Ok(nv) => nv,
            Err(e) => {
                log::warn!(
                    "emit_update: failed to encode value for '{}.{}': {}",
                    self.interner.get(svc),
                    self.interner.get(member),
                    e
                );
                return;
            }
        };
        let msg = MeerkatMessage::Update {
            listener_service: listener_id.0.clone(),
            listener_def: self.interner.get(listener_def).to_string(),
            source_service: self.interner.get(svc).to_string(),
            member: self.interner.get(member).to_string(),
            value: net_val,
            clock: codec::encode_clock(&state.vector_clock, &self.interner),
            sources: state
                .sources
                .as_ref()
                .map(|sources| codec::encode_sources(sources, &self.interner)),
        };
        self.send_oneway(Address::new(&reply_to), msg);
    }

    /// Subscribe `this_id.listener_def` as a listener on remote `owner.member`
    ///
    /// Args:
    ///     `owner` (`Symbol`): The remote service owner symbol
    ///     `member` (`Symbol`): The member symbol on the remote service
    ///     `this_id` (`ServiceNetId`): The subscriber service identity
    ///     `listener_def` (`Symbol`): The subscriber local definition symbol
    ///
    /// Returns:
    ///     `()`
    pub fn subscribe_remote(
        &self,
        owner: Symbol,
        member: Symbol,
        this_id: ServiceNetId,
        listener_def: Symbol,
    ) {
        let addr = match self.remote_addr(owner) {
            Ok(a) => a,
            Err(_) => return,
        };
        let reply_to = self.local_reply_addr();
        let request_id = Self::next_request_id();
        let msg = MeerkatMessage::RequestUpdates {
            request_id,
            service: self.interner.get(owner).to_string(),
            member: self.interner.get(member).to_string(),
            listener_service: this_id.0,
            listener_def: self.interner.get(listener_def).to_string(),
            reply_to,
        };
        self.send_oneway(addr, msg);
    }

    /// #24 owner side: register a remote listener on `service.member` and reply
    /// with the current value as an initial `Update` so it starts in sync.
    pub fn handle_request_updates(
        &mut self,
        service_sym: Symbol,
        member_sym: Symbol,
        listener_id: ServiceNetId,
        listener_def_sym: Symbol,
        reply_to: String,
    ) {
        // Only register a subscription for a member that actually exists on this
        // service: one with a value, a def declared whose first value is still
        // to come (a code update introduced it), or one the service being
        // created declares. Without this guard, an unknown member from
        // untrusted network input would permanently grow listeners,
        // listener_addrs, and the interner with no-op subscriptions.
        let Some(service) = self.services.get_mut(&service_sym) else {
            return;
        };
        let has_value = service.vars.contains_key(&member_sym);
        if !(has_value
            || service.defs.contains_key(&member_sym)
            || (service.initializing.is_some()
                && (service.graphs.vars.contains(&member_sym)
                    || service.graphs.defs.contains(&member_sym))))
        {
            return;
        }
        service
            .listeners
            .entry(member_sym)
            .or_default()
            .insert((listener_id.clone(), listener_def_sym));
        self.listener_addrs
            .insert(listener_id.clone(), reply_to.clone());

        // A member without a value yet is delivered when it gets one
        if has_value {
            self.emit_update(&listener_id, listener_def_sym, service_sym, member_sym);
        }
    }

    /// #24 listener side: a remote member changed (or its initial value). Cache
    /// it, recompute the dependent def from cache, and cascade to its listeners.
    pub fn handle_update(
        &mut self,
        listener_id: ServiceNetId,
        listener_def_sym: Symbol,
        source: (Symbol, Symbol),
        value: crate::net::ast::NetValue,
        clock: VClock,
        sources: Option<Sources>,
    ) {
        let value = match codec::decode_value(value, &mut self.interner) {
            Ok(v) => v,
            Err(_) => return,
        };
        let entry = (value, Some(clock), sources);
        // Function code changed the graphs: a delivery refused before may be
        // taken now. Data leaves them as they were
        if self.deliver(listener_id, listener_def_sym, source, entry) == Some(true) {
            self.retry_deferred_deliveries();
        }
    }

    /// `accept_delivery`, then the propagation a taken delivery starts: None
    /// when it was not taken, else whether it was new function code
    fn deliver(
        &mut self,
        listener: ServiceNetId,
        def: Symbol,
        source: (Symbol, Symbol),
        entry: ReadEntry,
    ) -> Option<bool> {
        let (svc, new_code) = self.accept_delivery(listener, def, source, entry)?;
        // A late delivery can match immediately even when its queue is full.
        let changed = self.recompute_from(svc, def, true);
        if self
            .services
            .get_mut(&svc)
            .and_then(|s| s.dep_cache.get_mut(&def)?.get_mut(&source))
            .is_some_and(InputState::trim_pending)
        {
            log::warn!(
                "{}.{} dropped the oldest unmatched update from {}.{} (limit {} per input). \
                 Intermediate results may be skipped until inputs match again",
                self.interner.get(svc),
                self.interner.get(def),
                self.interner.get(source.0),
                self.interner.get(source.1),
                MAX_PENDING_PER_INPUT
            );
        }
        if changed {
            self.propagate(svc, def);
        }
        Some(new_code)
    }

    /// Offer `entry`, delivered for `source`, to the edge of `def` in the
    /// service `listener`. Some((service, code)) when the def takes it and
    /// may advance, `code` telling whether it was function code the edge did
    /// not hold, which changes the graphs; None when it is dropped (a member
    /// the def does not read, or a pair its history has overtaken or already
    /// knows) or deferred (function code the graphs cannot take yet)
    fn accept_delivery(
        &mut self,
        listener_id: ServiceNetId,
        listener_def_sym: Symbol,
        source: (Symbol, Symbol),
        entry: ReadEntry,
    ) -> Option<(Symbol, bool)> {
        let (&listener_svc, service) = self
            .services
            .iter()
            .find(|(_, s)| s.id == listener_id && s.defs.contains_key(&listener_def_sym))?;
        // A member of the def's own service is read in place and has no
        // queue (`input_candidates`): nothing delivered for it is taken
        if source.0 == listener_svc {
            return None;
        }
        // A member the def no longer reads: nothing it could incorporate
        if !service.graphs.reads(listener_svc, listener_def_sym, source) {
            return None;
        }
        let held = service
            .dep_cache
            .get(&listener_def_sym)
            .and_then(|cache| cache.get(&source));
        // A function in code not delivered before can change what its
        // callers read: what the edge held decides whether the graphs can
        // take it
        let new_code = entry.0.is_function()
            && !held.is_some_and(|state| state.versions().any(|(known, _, _)| *known == entry.0));
        let kept = new_code.then(|| (held.cloned(), entry.clone()));
        let state = self
            .services
            .get_mut(&listener_svc)?
            .dep_cache
            .entry(listener_def_sym)
            .or_default()
            .entry(source)
            .or_default();
        // A repeat, or a delivery the def's incorporated pair has overtaken:
        // a late delivery never rolls a history back
        if !state.offer(entry) {
            return None;
        }
        // The newest delivery for the edge supersedes one deferred for it
        self.deferred_deliveries.retain(|d| {
            d.listener != listener_id || d.def != listener_def_sym || d.source != source
        });
        if let Some((held, entry)) = kept {
            let graphs = self.service_graphs(self.services_reading([source]));
            // Nor is a function taken that would leave a def's reads
            // incomplete or close a cycle: the edge keeps the versions it
            // held, and the delivery waits for the graphs to change
            if let Err(e) = self.check_graphs(&graphs) {
                log::warn!(
                    "update of {}.{} for {}.{} deferred: {}",
                    self.interner.get(source.0),
                    self.interner.get(source.1),
                    self.interner.get(listener_svc),
                    self.interner.get(listener_def_sym),
                    e
                );
                if let Some(cache) = self
                    .services
                    .get_mut(&listener_svc)
                    .and_then(|service| service.dep_cache.get_mut(&listener_def_sym))
                {
                    match held {
                        Some(held) if held.newest().is_some() => {
                            cache.insert(source, held);
                        }
                        _ => {
                            cache.remove(&source);
                        }
                    }
                }
                self.deferred_deliveries.push(DeferredDelivery {
                    listener: listener_id,
                    def: listener_def_sym,
                    source,
                    entry,
                });
                return None;
            }
            self.install_graphs(graphs);
        }
        Some((listener_svc, new_code))
    }

    /// Offer the deferred deliveries again, for as long as one is taken: each
    /// taken one changes the graphs. One refused again is deferred again by
    /// `accept_delivery`; one the def no longer reads, or whose pair its
    /// history has overtaken, is dropped there
    pub(crate) fn retry_deferred_deliveries(&mut self) {
        loop {
            let deferred = std::mem::take(&mut self.deferred_deliveries);
            if deferred.is_empty() {
                return;
            }
            let mut taken = false;
            for d in deferred {
                if self.deliver(d.listener, d.def, d.source, d.entry).is_some() {
                    taken = true;
                }
            }
            if !taken {
                return;
            }
        }
    }

    /// Handle a reactive message, a subscription or an Update: never a reply,
    /// and in need of no request boundary. Any other message is ignored.
    /// Wire names are validated and interned through the codec, the sole
    /// interning authority for network data; a message with a bad identifier
    /// is dropped
    fn serve_reactive(&mut self, msg: MeerkatMessage) {
        match msg {
            MeerkatMessage::RequestUpdates {
                service,
                member,
                listener_service,
                listener_def,
                reply_to,
                ..
            } => {
                if let Ok((service_sym, member_sym, listener_def_sym)) =
                    codec::decode_request_updates(
                        &service,
                        &member,
                        &listener_def,
                        &mut self.interner,
                    )
                {
                    self.handle_request_updates(
                        service_sym,
                        member_sym,
                        ServiceNetId(listener_service),
                        listener_def_sym,
                        reply_to,
                    );
                }
            }
            MeerkatMessage::Update {
                listener_service,
                listener_def,
                source_service,
                member,
                value,
                clock,
                sources,
            } => {
                if let Ok((listener_def_sym, source_sym, member_sym, vclock, sources)) =
                    codec::decode_update(
                        &listener_def,
                        &source_service,
                        &member,
                        &mut self.interner,
                        clock,
                        sources,
                    )
                {
                    self.handle_update(
                        ServiceNetId(listener_service),
                        listener_def_sym,
                        (source_sym, member_sym),
                        value,
                        vclock,
                        sources,
                    );
                }
            }
            _ => {}
        }
    }

    /// The next keepalive or held-update deadline. Only parked requests and
    /// admitted updates need keepalives, so an idle node sets no timer. After
    /// an idle spell the first keepalive may come early, which is harmless
    pub(crate) fn maintenance_due(&self) -> Option<TimerInstant> {
        let awaited = !self.admitted_updates.is_empty()
            || self.wait_queue.values().any(|parked| !parked.is_empty());
        self.admitted_updates
            .values()
            .filter_map(|admission| match admission.stage {
                AdmissionStage::Completing { deadline, .. } => Some(deadline),
                AdmissionStage::Applying => None,
            })
            .chain(awaited.then_some(self.keepalive_due))
            .min()
    }

    /// Whether a held update's first-value deadline is at or before `cutoff`
    pub(crate) fn holds_expired(&self, cutoff: TimerInstant) -> bool {
        self.admitted_updates.values().any(|admission| {
            matches!(admission.stage, AdmissionStage::Completing { deadline, .. } if deadline <= cutoff)
        })
    }

    /// Do the maintenance due: keepalives, and answering held updates
    /// whose deadline is at or before `cutoff`
    pub(crate) fn maintain(&mut self, cutoff: TimerInstant) {
        if TimerInstant::now() >= self.keepalive_due {
            self.keepalive_waiters();
            self.keepalive_due = TimerInstant::now() + KEEPALIVE_INTERVAL;
        }
        self.expire_code_updates(cutoff);
    }

    /// Handle a network event without yielding, returning the work it
    /// starts, if any, for the runtime to run in a task of its own: a request
    /// that may wait. Replies, deliveries, source requests, the decided or
    /// unknown commits, and aborts are handled here
    pub(crate) fn dispatch(&mut self, event: NetworkEvent) -> Option<Work> {
        let NetworkEvent::MessageReceived { msg, peer } = event else {
            return None;
        };
        if self.shutdown_deadline.is_some() && self.refused_while_shutting_down(&msg) {
            return None;
        }
        match msg {
            // #24: reactive messages are not replies; handle them inline
            // without buffering.
            msg @ (MeerkatMessage::RequestUpdates { .. } | MeerkatMessage::Update { .. }) => {
                self.serve_reactive(msg);
                None
            }
            MeerkatMessage::UpdateServiceRequest {
                request_id,
                txn_id,
                service_name,
                source,
                reply_to,
            } => self.admit_update(peer, request_id, txn_id, &service_name, &source, reply_to),
            // #39: a client requests a .mkt file by path, resolved safely
            // against the served directory
            MeerkatMessage::ServiceCodeRequest {
                request_id,
                path,
                reply_to,
            } => {
                if let Some(base_dir) = self.served_base_dir.as_deref() {
                    let response = codec::serve_service_code(request_id, path, &reply_to, base_dir);
                    self.send_oneway(Address::new(&reply_to), response);
                }
                None
            }
            MeerkatMessage::Abort {
                request_id,
                txn_id,
                reply_to,
            } => {
                let work = self.abort_txn(&txn_id);
                self.send_oneway(
                    Address::new(reply_to),
                    MeerkatMessage::AbortResponse { request_id },
                );
                work
            }
            MeerkatMessage::Commit {
                request_id,
                txn_id,
                reply_to,
                clock,
            } => {
                // An undecodable clock commits nothing: the transaction
                // stays held, as if this `Commit` had never arrived
                let begun = codec::clock_entry_to_vclock(clock, &mut self.interner)
                    .map_err(|e| EvalError::LocalDispatchFailed(e.to_string()))
                    .and_then(|clock| {
                        let changed = self.begin_participant_commit(&txn_id, &clock)?;
                        Ok(changed.map(|changed| (clock, changed)))
                    });
                if let Ok(Some((clock, changed))) = begun {
                    return Some(Work::ForwardCommit {
                        request_id,
                        reply_to,
                        tid: txn_id,
                        clock,
                        changed,
                    });
                }
                let response =
                    commit_response(request_id, begun.map(|_| ()).map_err(|e| e.to_string()));
                self.send_oneway(Address::new(&reply_to), response);
                None
            }
            // Scaffolding, removed by #213 PR 5: a read-back into a running
            // transaction is refused, as serving it would leave a callback's
            // writes to an outer participant's replay. A request for a
            // committing or aborted transaction is refused too: it would
            // outlive the entry and start a new participant that no Commit
            // or Abort reaches
            MeerkatMessage::LookupRequest {
                request_id,
                txn_id: Some(tid),
                reply_to,
                ..
            } if self.is_txn_executing(&tid) || self.refuses_work(&tid) => {
                let error = self.refused_request_error(&tid).to_string();
                self.send_oneway(
                    Address::new(reply_to),
                    MeerkatMessage::LookupError { request_id, error },
                );
                None
            }
            MeerkatMessage::ActionRequest {
                request_id,
                txn_id: Some(tid),
                reply_to,
                ..
            } if self.is_txn_executing(&tid) || self.refuses_work(&tid) => {
                let error = self.refused_request_error(&tid).to_string();
                self.send_oneway(
                    Address::new(reply_to),
                    action_response(request_id, Err(error)),
                );
                None
            }
            msg @ MeerkatMessage::LookupRequest { .. } => self.receive_lookup(msg),
            msg @ MeerkatMessage::ActionRequest { .. } => self.receive_action(msg),
            // Incoming LockRequest from a remote originator node: if its
            // locks are free they are acquired at once; if blocked, the
            // request parks on the wait queue and is retried when they are
            // released
            MeerkatMessage::LockRequest {
                request_id,
                txn_id,
                services,
                reply_to,
            } => self.start_request(
                ParkedRequest::Lock {
                    request_id,
                    reply_to,
                    txn_id,
                    services,
                },
                None,
            ),
            // Everything else is a reply: route it to its waiter.
            other => {
                let rid = match &other {
                    // #39: code responses are replies routed to the waiting client.
                    MeerkatMessage::LookupResponse { request_id, .. }
                    | MeerkatMessage::LookupError { request_id, .. }
                    | MeerkatMessage::ActionResponse { request_id, .. }
                    | MeerkatMessage::CommitResponse { request_id, .. }
                    | MeerkatMessage::AbortResponse { request_id, .. }
                    | MeerkatMessage::LockResponse { request_id, .. }
                    | MeerkatMessage::WaitParked { request_id, .. }
                    | MeerkatMessage::ServiceCodeResponse { request_id, .. }
                    | MeerkatMessage::ServiceCodeError { request_id, .. }
                    | MeerkatMessage::UpdateServiceResponse { request_id, .. } => {
                        Some(*request_id)
                    }
                    MeerkatMessage::Ping { .. }
                    | MeerkatMessage::LookupRequest { .. }
                    | MeerkatMessage::ActionRequest { .. }
                    | MeerkatMessage::Commit { .. }
                    | MeerkatMessage::Abort { .. }
                    | MeerkatMessage::LockRequest { .. }
                    | MeerkatMessage::RequestUpdates { .. }
                    // #39: an incoming code request is handled server-side, not a reply.
                    | MeerkatMessage::ServiceCodeRequest { .. }
                    | MeerkatMessage::UpdateServiceRequest { .. }
                    | MeerkatMessage::Update { .. } => None,
                };
                if let Some(request_id) = rid {
                    if matches!(other, MeerkatMessage::WaitParked { .. }) {
                        if let Some(pending) = self.pending_replies.get(&request_id) {
                            let _ = pending.mailbox.send(Ok(other));
                        }
                    } else if let Some(pending) = self.pending_replies.remove(&request_id) {
                        let _ = pending.mailbox.send(Ok(other));
                    }
                }
                None
            }
        }
    }

    /// Rebuild a structured error from a failure a remote node reported.
    ///
    /// Errors cross the wire as their `Display` text, so a wait-die abort comes
    /// back as an ordinary string. Flattening it to `LocalDispatchFailed` turns
    /// ordinary lock contention into a terminal failure, because
    /// `execute_action_with_txn` retries only wait-die outcomes. Every
    /// reply that can carry a lock outcome goes through here so lock requests,
    /// reads and composed actions all behave the same way.
    ///
    /// Matched on the prefix `EvalError`'s `Display` writes, not on the phrase
    /// appearing anywhere. Error text quotes user input -- an assertion carries
    /// its own source text, for one -- so a message that merely mentions
    /// wait-die would otherwise be retried through the whole budget and then
    /// reported as a lock conflict that never happened, hiding the real
    /// failure.
    ///
    /// The prefix is stripped rather than kept, because `WaitDieAbort` writes
    /// it back when it displays itself. Keeping it would nest one copy per node
    /// the failure passed through -- a retry exhausted on the originator, or a
    /// node in the middle forwarding it on -- and the message a `@test` reports
    /// would read `Wait-die abort: Wait-die abort: ...`.
    ///
    /// Args:
    ///     `err` (`String`): The `Display` text a remote node reported
    ///
    /// Returns:
    ///     `EvalError`: preserves lock conflicts and running-transaction errors;
    ///     other failures become `LocalDispatchFailed`
    pub(crate) fn remote_error(err: String) -> EvalError {
        if let Some(reason) = err.strip_prefix(RUNNING_TRANSACTION_PREFIX) {
            return EvalError::RunningTransaction(reason.to_string());
        }
        match err.strip_prefix(WAIT_DIE_DISPLAY_PREFIX) {
            Some(reason) => EvalError::WaitDieAbort(reason.to_string()),
            None => EvalError::LocalDispatchFailed(err),
        }
    }

    fn read_back_error(&self, tid: &TxnId) -> EvalError {
        EvalError::RunningTransaction(format!(
            "read-back into {tid:?} on node {} is not supported until #213",
            self.node_id
        ))
    }

    /// Why a read or action for `tid` is refused at dispatch: a read-back
    /// while an execution runs (doomed or not), else the decided state
    fn refused_request_error(&self, tid: &TxnId) -> EvalError {
        match self.check_txn_active(tid) {
            Err(error) if !self.is_txn_executing(tid) => error,
            _ => self.read_back_error(tid),
        }
    }

    /// Identify a composed action by what its dispatch ships, so a replay can
    /// tell whether it reached the same action as the recorded one
    fn fingerprint(stmts: &[NetActionStmt], env: &[(String, NetValue)]) -> Result<u64, EvalError> {
        use std::hash::{DefaultHasher, Hash, Hasher};
        let bytes = serde_json::to_vec(&(stmts, env))
            .map_err(|e| EvalError::LocalDispatchFailed(e.to_string()))?;
        let mut hasher = DefaultHasher::new();
        bytes.hash(&mut hasher);
        Ok(hasher.finish())
    }

    /// All RPC kinds share the reply table, including nested requests.
    pub(crate) fn next_request_id() -> u64 {
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT_ID: AtomicU64 = AtomicU64::new(1);
        NEXT_ID.fetch_add(1, Ordering::Relaxed)
    }

    /// Send `msg` and register `request_id`'s mailbox, the part of an RPC that
    /// needs the `Manager`. An abort of `tid`, if given, fails the request
    pub(crate) fn send_request(
        &mut self,
        addr: Address,
        msg: MeerkatMessage,
        request_id: u64,
        timeout_msg: String,
        tid: Option<&TxnId>,
    ) -> Result<ReplyWait, EvalError> {
        if self.network_closed {
            return Err(network_shut_down());
        }
        let Some(net) = self.network.as_ref() else {
            return Err(EvalError::LocalDispatchFailed(
                "No network layer available".to_string(),
            ));
        };
        // Reap the registrations of waits dropped before their reply came
        self.pending_replies
            .retain(|_, pending| !pending.mailbox.is_closed());
        let (tx, mailbox) = mpsc::unbounded_channel();
        if let Err(e) = net.send_message(addr.clone(), msg) {
            log::warn!("Failed to dispatch request to {}: {}", addr.0, e);
            return Err(EvalError::LocalDispatchFailed(e));
        }
        let tid = tid.cloned();
        let pending = Pending {
            tid: tid.clone(),
            mailbox: tx,
        };
        // Nothing is dispatched before this returns, so the reply cannot
        // precede it. The terminal reply removes it; a keepalive leaves it
        // (#307)
        self.pending_replies.insert(request_id, pending);
        Ok(ReplyWait {
            request_id,
            tid,
            mailbox,
            deadline: TimerInstant::now() + REPLY_TIMEOUT,
            timeout_msg,
            shutdown_deadline: self.shutdown_deadline,
        })
    }

    /// Fail each pending request `failing` selects with `error`, waking its
    /// waiter at once. Its terminal reply, if it comes, is dropped
    fn fail_replies(&mut self, failing: impl Fn(&Pending) -> bool, error: impl Fn() -> EvalError) {
        self.pending_replies.retain(|_, pending| {
            if !failing(pending) {
                return true;
            }
            let _ = pending.mailbox.send(Err(error()));
            false
        });
    }

    /// The network closed: no reply can arrive any more
    pub(crate) fn close_network(&mut self) {
        self.network_closed = true;
        self.fail_replies(|_| true, network_shut_down);
    }

    /// Past the shutdown deadline, no reply is awaited any longer
    pub(crate) fn stop_waiting(&mut self) {
        self.fail_replies(
            |_| true,
            || EvalError::LocalDispatchFailed("The node is shutting down".into()),
        );
    }

    /// Retrieve the network address associated with a remote service symbol
    ///
    /// Strips the trailing service slug from the registered service URL.
    ///
    /// Args:
    ///     service (Symbol): The remote service symbol to look up
    ///
    /// Returns:
    ///     Result<Address, EvalError>: The target remote network address
    ///
    /// Raises:
    ///     EvalError::ServiceNotFound: If the remote service is not registered
    pub fn remote_addr(&self, service: Symbol) -> Result<Address, EvalError> {
        let full_url = self.remote_services.get(&service).ok_or_else(|| {
            EvalError::ServiceNotFound(format!(
                "Remote service '{}' not found",
                self.interner.get(service)
            ))
        })?;
        Ok(full_url.node_address(self.interner.get(service)))
    }

    /// Get our local address with peer ID for use as reply_to
    /// Replaces loopback/unspecified with the actual outbound IP
    pub fn local_reply_addr(&self) -> String {
        if let Some(addr) = &self.local_address {
            return addr.clone();
        }
        let net = match self.network.as_ref() {
            Some(n) => n,
            None => return String::new(),
        };
        let peer_id = net.local_peer_id();
        let node_ip = self.get_node_ip();
        if let Some(addr) = net.local_addresses().first() {
            let addr_str = if self.local {
                addr.0.clone()
            } else {
                addr.0
                    .replace("0.0.0.0", &node_ip)
                    .replace("127.0.0.1", &node_ip)
            };
            format!("{}/p2p/{}", addr_str, peer_id)
        } else {
            String::new()
        }
    }

    fn random_node_id() -> u64 {
        use std::collections::hash_map::RandomState;
        use std::hash::{BuildHasher, Hasher};
        // #39: web_time provides a wasm-compatible clock; std::time::SystemTime
        // panics ("time not implemented") on wasm32.
        use web_time::{SystemTime, UNIX_EPOCH};
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let mut h = RandomState::new().build_hasher();
        h.write_u128(nanos);
        h.finish()
    }

    /// Get the local machine's outbound IP address (non-loopback) or loopback fallback
    pub fn get_node_ip(&self) -> String {
        if self.local {
            return "127.0.0.1".to_string();
        }
        use std::net::UdpSocket;
        UdpSocket::bind("0.0.0.0:0")
            .and_then(|s| {
                s.connect("8.8.8.8:80")?;
                s.local_addr()
            })
            .map(|addr| addr.ip().to_string())
            .unwrap_or_else(|_| "127.0.0.1".to_string())
    }

    /// Ask the owner of remote `service` for `member`, with its clock and
    /// Sources. Remote reads are always served by the owning node, which
    /// holds this transaction's buffered writes and read locks. We
    /// deliberately do not reuse a cached result on the requesting side: a
    /// def's value can change later in the same transaction when a composed
    /// action writes one of its dependencies on the owner, so a cached copy
    /// would go stale and the def would "stop updating". Re-fetching keeps
    /// reads consistent with the owner's buffered state. (Caching
    /// provably-immutable reads to save round-trips could be a later
    /// optimization.)
    fn send_lookup(
        &mut self,
        service: Symbol,
        member: Symbol,
        tid: Option<&TxnId>,
    ) -> Result<ReplyWait, EvalError> {
        let addr = self.remote_addr(service)?;
        let request_id = Self::next_request_id();
        // Inside a transaction, the owning node will acquire and hold a read lock
        // under the shared id. Pre-register it as a participant so commit/abort
        // releases that lock even if the reply is lost.
        if let Some(tid) = tid {
            self.txn_mut(tid).participants.insert(addr.clone());
        }
        let msg = MeerkatMessage::LookupRequest {
            request_id,
            service: self.interner.get(service).to_string(),
            member: self.interner.get(member).to_string(),
            reply_to: self.local_reply_addr(),
            txn_id: tid.cloned(),
        };
        let timeout = format!(
            "Timeout waiting for remote lookup of '{}.{}'",
            self.interner.get(service),
            self.interner.get(member)
        );
        self.send_request(addr, msg, request_id, timeout, tid)
    }

    /// The pair the owner answered a remote read with (`send_lookup`)
    ///
    /// Raises:
    ///     EvalError::LocalDispatchFailed: If the answer cannot be decoded
    pub(crate) fn finish_lookup(
        &mut self,
        service: Symbol,
        member: Symbol,
        tid: Option<&TxnId>,
        reply: MeerkatMessage,
    ) -> Result<ReadEntry, EvalError> {
        match reply {
            MeerkatMessage::LookupResponse {
                value,
                clock,
                sources,
                ..
            } => {
                if let Some(tid) = tid {
                    self.check_txn(tid)?;
                }
                let value = codec::decode_value(value, &mut self.interner)
                    .map_err(|e| EvalError::LocalDispatchFailed(e.to_string()))?;
                let clock = clock
                    .map(|clock| codec::clock_entry_to_vclock(clock, &mut self.interner))
                    .transpose()
                    .map_err(|e| EvalError::LocalDispatchFailed(e.to_string()))?;
                let sources = sources
                    .map(|sources| codec::decode_sources(sources, &mut self.interner))
                    .transpose()
                    .map_err(|e| EvalError::LocalDispatchFailed(e.to_string()))?;
                let entry = (value, clock, sources);
                if let Some(tid) = tid {
                    // A node that only serves reads never answers an action,
                    // so what it read reaches the commit stamp only through
                    // here. Only the clock is kept: the value is fetched again
                    // on every read
                    if let Some(clock) = &entry.1 {
                        merge_clock(&mut self.txn_mut(tid).participant_history, clock);
                    }
                    // Initialization keeps the pair: it stamps and seeds the
                    // def that read it
                    if self
                        .services
                        .values()
                        .any(|s| s.initializing.as_ref() == Some(tid))
                    {
                        let key = (self.service_net_id_for_name(service), member);
                        self.txn_mut(tid).read_cache.insert(key, entry.clone());
                    }
                }
                Ok(entry)
            }
            MeerkatMessage::LookupError { error, .. } => Err(Self::remote_error(error)),
            _ => Err(EvalError::LocalDispatchFailed(
                "Unexpected reply to lookup request".to_string(),
            )),
        }
    }

    /// Send `stmts` to run on the node owning `service_net_id`, under `tid`
    /// if given, returning its reply to await and the position it takes in
    /// the transaction's dispatch order. `None` if a parked run already
    /// completed it (`composed_done`)
    #[allow(clippy::type_complexity)]
    pub(crate) fn send_remote_action(
        &mut self,
        service_net_id: &ServiceNetId,
        stmts: &[ActionStmt],
        env: Vec<(Symbol, Value)>,
        tid: Option<&TxnId>,
    ) -> Result<Option<(ReplyWait, Option<(u64, ComposedCall)>)>, EvalError> {
        // No participant joins an aborted transaction: its abort may have
        // been forwarded already
        if let Some(tid) = tid {
            self.check_txn(tid)?;
        }
        // Dial the node address embedded in the `ServiceNetId`; send the
        // slug as the service name the remote node uses to find its local
        // service. This works even if the service was never imported
        // into the current scope
        let (addr, slug) = Self::split_service_net_id(service_net_id);
        let request_id = Self::next_request_id();

        // Pre-register the participant BEFORE sending. If the request times
        // out or the response is lost after the remote already prepared
        // and grabbed locks, the originator's abort path still iterates
        // `txn.participants` and reaches this node to release them. If
        // the remote never received the request, the `Abort` it gets is a
        // harmless no-op
        if let Some(tid) = tid {
            self.txn_mut(tid).participants.insert(addr.clone());
        }

        let mut net_stmts = Vec::new();
        for s in stmts {
            net_stmts.push(
                codec::encode_action_stmt(s, &self.interner)
                    .map_err(|e| EvalError::LocalDispatchFailed(e.to_string()))?,
            );
        }

        let mut net_env = Vec::new();
        for (sym, val) in env {
            let key_str = self.interner.get(sym).to_string();
            let enc_val = codec::encode_value(&val, &self.interner)
                .map_err(|e| EvalError::LocalDispatchFailed(e.to_string()))?;
            net_env.push((key_str, enc_val));
        }

        // Claim this dispatch's position in the transaction's dispatch order,
        // and stop here if a parked run already completed it (`composed_done`)
        let mut claim = None;
        if let Some(tid) = tid {
            let call = ComposedCall {
                target: service_net_id.clone(),
                fingerprint: Self::fingerprint(&net_stmts, &net_env)?,
            };
            let t = self.txn_mut(tid);
            // The action may write, on another node, what a def here was
            // computed from, so forget them all (§3b of task 12). A replay
            // that skips the action forgets them just the same
            t.computed.clear();
            let seq = t.composed_seq;
            t.composed_seq += 1;
            if let Some(done) = t.composed_done.get(&seq) {
                // Target alone is not identity: a replay can branch into a
                // different action on the same service. The recorded effect is
                // already buffered on the other node and cannot be rolled back
                // from here, so failing is the only honest outcome
                if done.target != call.target {
                    return Err(EvalError::LocalDispatchFailed(format!(
                        "replayed transaction dispatched a composed action to '{}' \
                         in place of the one it had dispatched to '{}'",
                        call.target.0, done.target.0
                    )));
                }
                if done.fingerprint != call.fingerprint {
                    return Err(EvalError::LocalDispatchFailed(format!(
                        "replayed transaction's composed action to '{}' differs \
                         from the one it dispatched there before",
                        call.target.0
                    )));
                }
                return Ok(None);
            }
            claim = Some((seq, call));
        }

        let msg = MeerkatMessage::ActionRequest {
            request_id,
            service: slug.clone(),
            stmts: net_stmts,
            env: net_env,
            reply_to: self.local_reply_addr(),
            txn_id: tid.cloned(),
        };
        let timeout = format!("Timeout waiting for remote action on service '{}'", slug);
        let wait = self.send_request(addr, msg, request_id, timeout, tid)?;
        Ok(Some((wait, claim)))
    }

    /// Record the reply to a composed action (`send_remote_action`): what
    /// the participant reported it read and wrote, for the commit stamp
    pub(crate) fn finish_remote_action(
        &mut self,
        tid: Option<&TxnId>,
        claim: Option<(u64, ComposedCall)>,
        reply: MeerkatMessage,
    ) -> Result<(), EvalError> {
        match reply {
            MeerkatMessage::ActionResponse {
                success: true,
                history,
                writes,
                ..
            } => {
                if let Some(tid) = tid {
                    self.check_txn(tid)?;
                    // Record completion before decoding metadata: the remote
                    // action has already run and must not run again on replay.
                    if let Some((seq, call)) = claim {
                        self.txn_mut(tid).composed_done.insert(seq, call);
                    }
                    let history = codec::clock_entry_to_vclock(history, &mut self.interner)
                        .map_err(|e| EvalError::LocalDispatchFailed(e.to_string()))?;
                    let writes = codec::decode_sources(writes, &mut self.interner)
                        .map_err(|e| EvalError::LocalDispatchFailed(e.to_string()))?;
                    let txn = self.txn_mut(tid);
                    merge_clock(&mut txn.participant_history, &history);
                    txn.participant_writes.extend(writes);
                }
                Ok(())
            }
            MeerkatMessage::ActionResponse { error, .. } => Err(Self::remote_error(
                error.unwrap_or_else(|| "Remote action failed".to_string()),
            )),
            _ => Err(EvalError::LocalDispatchFailed(
                "Unexpected reply to action request".to_string(),
            )),
        }
    }

    /// Start serving `request` under its transaction, `woken` if it waited
    /// for that key: refuse it at once, or enter the transaction now, so that
    /// an abort arriving before its task runs finds it
    pub(crate) fn start_request(
        &mut self,
        request: ParkedRequest,
        woken: Option<WaitKey>,
    ) -> Option<Work> {
        let refused = match &request {
            ParkedRequest::Lock {
                txn_id, services, ..
            } => codec::validate_lock_request(services)
                .map_err(|e| EvalError::RuntimeError(e.to_string()))
                .and_then(|()| self.check_locks_accepted(txn_id)),
            ParkedRequest::Action { tid, .. } | ParkedRequest::Lookup { tid, .. } => {
                self.check_txn_active(tid)
            }
        };
        if let Err(error) = refused {
            self.answer_parked(request, Err(error));
            return None;
        }
        let execution = self.enter_txn(request.tid());
        Some(Work::Parked {
            request,
            execution,
            woken,
        })
    }

    /// Answer a request served under its transaction with `result`, the
    /// pair a lookup read, or, if the requesting transaction is older than a
    /// current lock holder (wait-die), park it on the contended variable's
    /// queue to be re-run when that lock frees.
    pub(crate) fn answer_parked(
        &mut self,
        request: ParkedRequest,
        result: Result<Option<ReadEntry>, EvalError>,
    ) {
        if let Err(EvalError::WaitOn(key)) = result {
            // Past the shutdown deadline, nothing would answer it parked
            if self
                .shutdown_deadline
                .is_some_and(|at| TimerInstant::now() >= at)
            {
                return self.refuse(request);
            }
            self.park_request_key(key, request);
            return;
        }
        let (reply_to, response) = match request {
            ParkedRequest::Action {
                request_id,
                reply_to,
                tid,
                ..
            } => {
                // What the transaction has read and written through this
                // node so far, for the originator's commit stamp
                let (history, writes) = match &result {
                    Ok(_) => {
                        let (v_base, write_set) = self.transaction_history(self.txn(&tid));
                        (
                            codec::encode_clock(&v_base, &self.interner),
                            codec::encode_sources(&write_set, &self.interner),
                        )
                    }
                    Err(_) => (Vec::new(), Vec::new()),
                };
                let response = MeerkatMessage::ActionResponse {
                    request_id,
                    success: result.is_ok(),
                    error: result.err().map(|e| e.to_string()),
                    history,
                    writes,
                };
                (reply_to, response)
            }
            ParkedRequest::Lookup {
                request_id,
                reply_to,
                ..
            } => {
                let result = result.map(|entry| entry.expect("a lookup reads a pair"));
                (reply_to, self.lookup_reply(request_id, result))
            }
            ParkedRequest::Lock {
                request_id,
                reply_to,
                txn_id,
                ..
            } => {
                let response = MeerkatMessage::LockResponse {
                    request_id,
                    txn_id,
                    success: result.is_ok(),
                    error: result.err().map(|e| e.to_string()),
                };
                (reply_to, response)
            }
        };
        self.send_oneway(Address::new(&reply_to), response);
    }

    /// The requests parked on locks released since the last call
    /// (`take_freed_awaiting_wake`), the oldest waiter on each, started as
    /// work for the runtime loop to spawn, oldest first, each in a task of
    /// its own. One refused before it could take its key passes the key to
    /// the next waiter. Past its shutdown deadline, a node refuses them
    /// instead
    pub(crate) fn take_woken(&mut self) -> Vec<Work> {
        let past_deadline = self
            .shutdown_deadline
            .is_some_and(|at| TimerInstant::now() >= at);
        let mut woken = Vec::new();
        // One waiter per key, each entered but none run yet: waking a
        // second for a key would wake it against the one now taking it
        for key in self.take_freed_awaiting_wake() {
            while let Some(parked) = self.take_oldest_waiter(&key) {
                if past_deadline {
                    // Out of the queue already, so refused here, not by shutdown
                    self.refuse(parked);
                    continue;
                }
                let tid = parked.tid().clone();
                if let Some(work) = self.start_request(parked, Some(key.clone())) {
                    woken.push((tid, work));
                    break;
                }
            }
        }
        woken.sort_by(|(a, _), (b, _)| a.cmp(b));
        woken.into_iter().map(|(_, work)| work).collect()
    }

    /// After a woken request for `key` ends without it, wake the next
    /// waiter on `key` if it is free: the request may have failed or been
    /// aborted before taking it, and nothing else would release it
    pub(crate) fn pass_on(&mut self, key: WaitKey) {
        let free = match &key {
            WaitKey::Member(sid, var) => self
                .service_name_for_net_id(sid)
                .and_then(|name| self.services[&name].vars.get(var))
                .is_none_or(|state| matches!(state.lock, crate::runtime::txn::VarLock::Unlocked)),
            WaitKey::Service(sid) => self
                .service_name_for_net_id(sid)
                .is_none_or(|name| self.services[&name].service_lock.is_none()),
        };
        if free
            && self
                .wait_queue
                .get(&key)
                .is_some_and(|waiters| !waiters.is_empty())
        {
            self.freed_awaiting_wake.insert(key);
        }
    }

    /// The reply to a lookup: the value read with the clock and Sources of the
    /// same snapshot, or why it could not be read or encoded
    pub(crate) fn lookup_reply(
        &self,
        request_id: u64,
        result: Result<ReadEntry, EvalError>,
    ) -> MeerkatMessage {
        result
            .map_err(|e| e.to_string())
            .and_then(|(value, clock, sources)| {
                Ok(MeerkatMessage::LookupResponse {
                    request_id,
                    value: codec::encode_value(&value, &self.interner)
                        .map_err(|e| e.to_string())?,
                    clock: clock.map(|clock| codec::encode_clock(&clock, &self.interner)),
                    sources: sources.map(|sources| codec::encode_sources(&sources, &self.interner)),
                })
            })
            .unwrap_or_else(|error| MeerkatMessage::LookupError { request_id, error })
    }

    /// A peer's lookup: answered at once if invalid, else the work of
    /// serving it
    fn receive_lookup(&mut self, msg: MeerkatMessage) -> Option<Work> {
        let MeerkatMessage::LookupRequest {
            request_id,
            service,
            member,
            reply_to,
            txn_id,
        } = msg
        else {
            unreachable!("a lookup request");
        };
        if let Err(e) = codec::validate_lookup_request(&service, &member) {
            let response = MeerkatMessage::LookupError {
                request_id,
                error: e.to_string(),
            };
            self.send_oneway(Address::new(&reply_to), response);
            return None;
        }
        let svc_sym = self.interner.insert(&service);
        let mem_sym = self.interner.insert(&member);
        match txn_id {
            // Transactional read: park if older than a holder
            Some(tid) => self.start_request(
                ParkedRequest::Lookup {
                    request_id,
                    reply_to,
                    service: svc_sym,
                    member: mem_sym,
                    tid,
                },
                None,
            ),
            // Plain unlocked read
            None => Some(Work::Lookup {
                request_id,
                reply_to,
                service: svc_sym,
                member: mem_sym,
            }),
        }
    }

    /// A peer's action: answered at once if invalid, else the work of
    /// running it
    fn receive_action(&mut self, msg: MeerkatMessage) -> Option<Work> {
        let MeerkatMessage::ActionRequest {
            request_id,
            service,
            stmts,
            env: action_env,
            reply_to,
            txn_id,
        } = msg
        else {
            unreachable!("an action request");
        };
        if let Err(e) = codec::validate_action_request(&service) {
            let response = action_response(request_id, Err(e.to_string()));
            self.send_oneway(Address::new(&reply_to), response);
            return None;
        }
        let svc_sym = self.interner.insert(&service);
        let mut local_stmts = Vec::new();
        let mut decode_failed = false;
        let mut error_msg = None;
        for s in stmts {
            match codec::decode_action_stmt(s, &mut self.interner) {
                Ok(ds) => local_stmts.push(ds),
                Err(e) => {
                    decode_failed = true;
                    error_msg = Some(e.to_string());
                    break;
                }
            }
        }
        let mut local_env = Vec::new();
        if !decode_failed {
            for (k, v) in action_env {
                match codec::decode_value(v, &mut self.interner) {
                    Ok(dv) => local_env.push((self.interner.insert(&k), dv)),
                    Err(e) => {
                        decode_failed = true;
                        error_msg = Some(e.to_string());
                        break;
                    }
                }
            }
        }
        if decode_failed {
            let response = action_response(request_id, Err(error_msg.unwrap_or_default()));
            self.send_oneway(Address::new(&reply_to), response);
            return None;
        }
        match txn_id {
            // Part of a distributed transaction: park if older
            // than a holder, otherwise reply
            Some(tid) => self.start_request(
                ParkedRequest::Action {
                    request_id,
                    reply_to,
                    service: svc_sym,
                    stmts: local_stmts,
                    env: local_env,
                    tid,
                },
                None,
            ),
            // Standalone: commit immediately and reply
            None => Some(Work::Action {
                request_id,
                reply_to,
                service: svc_sym,
                stmts: local_stmts,
                env: local_env,
            }),
        }
    }

    /// Resolve an in-scope service name to its global `ServiceNetId`
    ///
    /// Callers only resolve names of local services here (remote reads
    /// and actions are routed before reaching this), so this returns
    /// the service's stored, stable ID
    ///
    /// The bare-name fallback is a defensive default for an unknown
    /// name and is not used for genuine remote services, whose
    /// identities travel embedded in their `ActionClosure`s
    pub fn service_net_id_for_name(&self, service_name: Symbol) -> ServiceNetId {
        if let Some(service) = self.services.get(&service_name) {
            service.id.clone()
        } else if let Some(addr) = self.remote_services.get(&service_name) {
            ServiceNetId::new(addr.0.clone())
        } else {
            ServiceNetId::new(self.interner.get(service_name))
        }
    }

    /// Find a local service (mutably) by its `ServiceNetId`
    fn service_by_net_id_mut(&mut self, service_net_id: &ServiceNetId) -> Option<&mut Service> {
        self.services.values_mut().find(|s| &s.id == service_net_id)
    }

    /// Find the in-scope name of a local service from its `ServiceNetId`
    pub fn service_name_for_net_id(&self, service_net_id: &ServiceNetId) -> Option<Symbol> {
        self.services
            .iter()
            .find(|(_, s)| &s.id == service_net_id)
            .map(|(n, _)| *n)
    }

    /// Split a service identity into the dialable node address and the
    /// service slug (its trailing name segment)
    ///
    /// Allows `remote_action` to use the address embedded in an
    /// `ActionClosure`'s `ServiceNetId` rather than requiring the
    /// service to be imported into the current scope
    fn split_service_net_id(service_net_id: &ServiceNetId) -> (Address, String) {
        match service_net_id.0.rfind('/') {
            Some(i) => (
                Address::new(&service_net_id.0[..i]),
                service_net_id.0[i + 1..].to_string(),
            ),
            None => (Address::new(String::new()), service_net_id.0.clone()),
        }
    }

    /// Take or upgrade a member write lock. Code updates may introduce new
    /// members, while value transactions can write only to existing ones.
    fn acquire_write_lock(
        &mut self,
        service_name: Symbol,
        var: Symbol,
        txn_id: &TxnId,
        allow_new_member: bool,
    ) -> Result<(), EvalError> {
        let sid = self.service_net_id_for_name(service_name);
        let service = self.services.get_mut(&service_name).ok_or_else(|| {
            EvalError::ServiceNotFound(format!(
                "Service '{}' not found",
                self.interner.get(service_name)
            ))
        })?;
        service_boundary(service, txn_id, &sid, service_name, &self.interner)?;
        let var_state = if allow_new_member {
            service
                .vars
                .entry(var)
                .or_insert_with(|| VarState::new(Value::Int { val: 0 }))
        } else {
            service.vars.get_mut(&var).ok_or_else(|| {
                EvalError::VarNotFound(format!(
                    "Variable '{}' not found in service '{}'",
                    self.interner.get(var),
                    self.interner.get(service_name)
                ))
            })?
        };
        if var_state.lock.try_write(txn_id) || var_state.lock.upgrade_to_write(txn_id) {
            Ok(())
        } else {
            match var_state.lock.wait_die(txn_id) {
                crate::runtime::txn::WaitDie::Die => Err(EvalError::WaitDieAbort(format!(
                    "transaction died contending for write lock on '{}'",
                    self.interner.get(var)
                ))),
                crate::runtime::txn::WaitDie::Wait => {
                    Err(EvalError::WaitOn(WaitKey::Member(sid, var)))
                }
            }
        }
    }

    /// Attempt to acquire a read lock on a service variable
    ///
    /// Multi-readers can share read locks, but will conflict with write locks
    /// Uses wait-die deadlock prevention on contention
    ///
    /// Args:
    ///     `service_name` (`Symbol`): The symbol of the service
    ///     `var` (`Symbol`): The symbol of the variable to lock
    ///     `txn_id` (`&TxnId`): The ID of the requesting transaction
    ///
    /// Returns:
    ///     `Result<(), EvalError>`: `Ok` on successful lock acquisition, or an error
    ///
    /// Raises:
    ///     `EvalError::VarNotFound`: If the variable does not exist
    ///     `EvalError::ServiceNotFound`: If the service does not exist
    ///     `EvalError::WaitDieAbort`: If the transaction aborts under wait-die
    ///     `EvalError::WaitOn`: If the transaction must wait for the lock
    fn acquire_read_lock(
        &mut self,
        service_name: Symbol,
        var: Symbol,
        txn_id: &TxnId,
    ) -> Result<(), EvalError> {
        let sid = self.service_net_id_for_name(service_name);
        let service = self.services.get_mut(&service_name).ok_or_else(|| {
            EvalError::ServiceNotFound(format!(
                "Service '{}' not found",
                self.interner.get(service_name)
            ))
        })?;
        service_boundary(service, txn_id, &sid, service_name, &self.interner)?;
        let var_state = service.vars.get_mut(&var).ok_or_else(|| {
            EvalError::VarNotFound(format!("Variable '{}' not found", self.interner.get(var)))
        })?;
        if var_state.lock.try_read(txn_id) {
            Ok(())
        } else {
            match var_state.lock.wait_die(txn_id) {
                crate::runtime::txn::WaitDie::Die => Err(EvalError::WaitDieAbort(format!(
                    "transaction died contending for read lock on '{}'",
                    self.interner.get(var)
                ))),
                crate::runtime::txn::WaitDie::Wait => {
                    Err(EvalError::WaitOn(WaitKey::Member(sid, var)))
                }
            }
        }
    }

    /// Helper to get all locked keys (variables and service locks) for a transaction
    fn all_locked_keys(&self, txn: &Transaction) -> HashSet<WaitKey> {
        let mut keys = HashSet::new();
        for (sid, var) in &txn.locked {
            keys.insert(WaitKey::Member(sid.clone(), *var));
        }
        for sid in &txn.service_locked {
            keys.insert(WaitKey::Service(sid.clone()));
        }
        keys
    }

    /// Release all locks (both member and service level) held by a transaction
    pub fn release_all_locks(&mut self, tid: &TxnId) {
        let Some(entry) = self.txns.get(tid) else {
            return;
        };
        let keys = self.all_locked_keys(&entry.txn);
        self.release_locks(&keys, tid);
    }

    /// Release `locked`, recording in `freed_awaiting_wake` the keys a request
    /// is parked on
    fn release_locks(&mut self, locked: &HashSet<WaitKey>, txn_id: &TxnId) {
        for key in locked {
            match key {
                WaitKey::Service(sid) => {
                    if let Some(service) = self.service_by_net_id_mut(sid) {
                        if service.service_lock.as_ref() == Some(txn_id) {
                            service.service_lock = None;
                        }
                    }
                }
                WaitKey::Member(sid, var) => {
                    if let Some(service) = self.service_by_net_id_mut(sid) {
                        if let Some(var_state) = service.vars.get_mut(var) {
                            var_state.lock.release(txn_id);
                        }
                    }
                }
            }
        }
        let waited_on: Vec<WaitKey> = locked
            .iter()
            .filter(|k| self.wait_queue.get(k).is_some_and(|w| !w.is_empty()))
            .cloned()
            .collect();
        self.freed_awaiting_wake.extend(waited_on);
    }

    /// Render a contended lock key in program terms: `service '<name>'` or
    /// `'<service>.<member>'`, falling back to the raw `ServiceNetId` when the
    /// service is not local.
    pub(super) fn describe_wait_key(&self, key: &WaitKey) -> String {
        let name_of = |sid: &ServiceNetId| {
            self.service_name_for_net_id(sid)
                .map(|n| self.interner.get(n).to_string())
                .unwrap_or_else(|| sid.0.clone())
        };
        match key {
            WaitKey::Service(sid) => format!("service '{}'", name_of(sid)),
            WaitKey::Member(sid, member) => {
                format!("'{}.{}'", name_of(sid), self.interner.get(*member))
            }
        }
    }

    /// The clock `tid` commits with, §5.2's `V_new`, joined with the
    /// session's if given, and whether it wrote anything to stamp with it
    pub(crate) fn commit_stamp(
        &self,
        tid: &TxnId,
        session_clock: Option<&VClock>,
    ) -> Result<(VClock, bool), EvalError> {
        let (mut clock, write_set) = self.transaction_history(self.txn(tid));
        if let Some(previous) = session_clock {
            merge_clock(&mut clock, previous);
        }
        // A stamp installed on a var or retained by a session must be
        // representable, even when this statement only read.
        if !write_set.is_empty() || session_clock.is_some() {
            clock = commit_clock(clock, &write_set)?;
        }
        Ok((clock, !write_set.is_empty()))
    }

    /// Store `tid`'s writes on this node with `clock`, the transaction's
    /// `V_new`, returning the members changed, to propagate once its
    /// participants have committed
    pub(crate) fn install_writes(&mut self, tid: &TxnId, clock: &VClock) -> Vec<(Symbol, Symbol)> {
        let written: Vec<_> = self.txn_mut(tid).written.drain().collect();
        let mut changed = Vec::with_capacity(written.len());
        for ((sid, var), write) in written {
            if let Some(service) = self.service_by_net_id_mut(&sid) {
                if let Some(state) = service.vars.get_mut(&var) {
                    write.apply(&mut state.value);
                    state.latest_write_txn = Some(tid.clone());
                    state.vector_clock = clock.clone();
                    changed.push((service.name, var));
                }
            }
        }
        changed
    }

    /// The participants of `tid` to send `Commit`. Forwarded updates may
    /// have added reservations while their owner awaited replies. Close
    /// admission and snapshot their recipients without yielding, before
    /// sending any commit requests.
    pub(crate) fn freeze_participants(&mut self, tid: &TxnId) -> Vec<Address> {
        let entry = self
            .txns
            .get_mut(tid)
            .expect("transaction entry must exist");
        entry.participants_frozen = true;
        entry.txn.participants.iter().cloned().collect()
    }

    /// Borrow an existing transaction's data by ID.
    pub(crate) fn txn(&self, tid: &TxnId) -> &Transaction {
        &self
            .txns
            .get(tid)
            .expect("transaction entry must exist")
            .txn
    }

    /// Mutably borrow an existing transaction's data by ID.
    pub(crate) fn txn_mut(&mut self, tid: &TxnId) -> &mut Transaction {
        &mut self
            .txns
            .get_mut(tid)
            .expect("transaction entry must exist")
            .txn
    }

    /// Enter an execution scope for `tid`, creating an `Active` entry in `txns`
    /// if absent and incrementing `active_execs`.
    ///
    /// Participant state forgets its computed defs (§3c of task 12) when
    /// entering from idle (`active_execs == 0`): while it waited here, the
    /// transaction may have written their inputs on other nodes, and only this
    /// event reaches the participant.
    pub(crate) fn enter_txn(&mut self, tid: &TxnId) -> TxnExecution {
        let entry = self
            .txns
            .entry(tid.clone())
            .or_insert_with(|| TxnEntry::new(Transaction::new(tid.clone())));
        if entry.active_execs() == 0 {
            entry.txn.computed.clear();
        }
        entry.enter()
    }

    /// Finish an owning execution and remove the entry once no execution remains.
    pub(crate) fn leave_and_remove_txn(&mut self, tid: &TxnId, execution: TxnExecution) {
        drop(execution);
        if self
            .txns
            .get(tid)
            .is_some_and(|entry| entry.active_execs() == 0)
        {
            self.txns.remove(tid);
        }
    }

    /// Leave an execution of `tid` that does not own it, removing the entry
    /// if it was the last execution of one finished: aborted, with no
    /// participants left to tell, or committed by an owner that has left
    /// already
    pub(crate) fn leave_txn(&mut self, tid: &TxnId, execution: TxnExecution) {
        drop(execution);
        if self.txns.get(tid).is_some_and(|entry| {
            entry.active_execs() == 0
                && match entry.state {
                    TxnState::Aborted => entry.txn.participants.is_empty(),
                    TxnState::Committing => entry.participants_frozen,
                    TxnState::Active => false,
                }
        }) {
            self.txns.remove(tid);
        }
    }

    /// A participant execution of `tid` failed: mark it `Aborted` and release
    /// its local locks. Its participants are left for its originator's
    /// abort, which reaches them through this entry (`abort_txn`): aborting
    /// them here could wake an execution above this one in the
    /// transaction's chain, which awaits this node's reply with the cause of
    /// the failure. With none, the entry goes once its last execution leaves
    pub(crate) fn fail_txn(&mut self, tid: &TxnId, execution: TxnExecution) {
        if let Some(entry) = self.txns.get_mut(tid) {
            entry.state = TxnState::Aborted;
        }
        self.release_all_locks(tid);
        self.leave_txn(tid, execution);
    }

    /// Whether an execution is currently running under `tid` pre-commit or
    /// during abort cleanup (keeps read-back rejection active until #213 PR 5).
    pub(crate) fn is_txn_executing(&self, tid: &TxnId) -> bool {
        self.txns.get(tid).is_some_and(TxnEntry::is_executing)
    }

    /// Whether `tid` is still pre-commit (not `Committing`).
    pub(crate) fn is_txn_pre_commit(&self, tid: &TxnId) -> bool {
        self.txns
            .get(tid)
            .is_some_and(|entry| entry.state != TxnState::Committing)
    }

    /// Whether `tid` is committing or aborted here, so new reads, actions
    /// and updates cannot join it. An absent entry accepts work: it starts a
    /// new participant
    pub(crate) fn refuses_work(&self, tid: &TxnId) -> bool {
        self.txns
            .get(tid)
            .is_some_and(|entry| !entry.accepts_work())
    }

    /// Whether a lock request for `tid` is refused (`TxnEntry::accepts_locks`)
    pub(crate) fn refuses_locks(&self, tid: &TxnId) -> bool {
        self.txns
            .get(tid)
            .is_some_and(|entry| !entry.accepts_locks())
    }

    /// New execution work cannot join a transaction after its decision.
    pub(crate) fn check_txn_active(&self, tid: &TxnId) -> Result<(), EvalError> {
        if self.refuses_work(tid) {
            return Err(EvalError::RunningTransaction(format!(
                "cannot start work for committing or aborting transaction {tid:?}"
            )));
        }
        Ok(())
    }

    /// Return an error if `tid` was doomed (`Aborted`) while running.
    pub(crate) fn check_txn(&self, tid: &TxnId) -> Result<(), EvalError> {
        if self
            .txns
            .get(tid)
            .is_some_and(|entry| entry.state == TxnState::Aborted)
        {
            Err(EvalError::RunningTransaction(format!(
                "{tid:?} received an abort while running"
            )))
        } else {
            Ok(())
        }
    }

    /// Preserve a terminal error's diagnostic, but never park or retry a
    /// doomed (`Aborted`) run.
    pub(crate) fn finish_txn<T>(
        &self,
        tid: &TxnId,
        result: Result<T, EvalError>,
    ) -> Result<T, EvalError> {
        match result {
            Ok(value) => self.check_txn(tid).map(|()| value),
            Err(e @ (EvalError::WaitOn(_) | EvalError::WaitDieAbort(_))) => {
                self.check_txn(tid)?;
                Err(e)
            }
            Err(e) => Err(e),
        }
    }

    /// Whether `tid`'s owner may begin its commit: it has not been doomed,
    /// and its owner's is its only execution, so a partial execution is
    /// never committed
    pub(crate) fn check_commit(&self, tid: &TxnId) -> Result<(), EvalError> {
        self.check_txn(tid)?;
        match self.txns.get(tid) {
            Some(entry) if entry.active_execs() > 1 => Err(EvalError::RunningTransaction(format!(
                "cannot commit {tid:?} with {} other execution(s) running",
                entry.active_execs() - 1
            ))),
            _ => Ok(()),
        }
    }

    /// Transition `tid` to `Committing` after `check_commit`. The caller
    /// must enter commit without awaiting after this check.
    pub(crate) fn begin_commit_txn(&mut self, tid: &TxnId) -> Result<(), EvalError> {
        self.check_commit(tid)?;
        if let Some(entry) = self.txns.get_mut(tid) {
            entry.state = TxnState::Committing;
        }
        Ok(())
    }

    /// Participant side: begin committing `tid` on its `Commit`, stamping
    /// its writes with the originator's `clock` (#302 Option A). An idle
    /// active participant enters `Committing` and installs its local writes
    /// without yielding, returning the members changed: its commit then
    /// forwards to the nodes below (`ManagerHandle::forward_commit`). One
    /// already committing, or absent (committed already, as in a diamond),
    /// needs nothing more: forwarding again could cycle. One aborted, or
    /// with an execution still running, is refused: a partial execution is
    /// never installed
    pub(crate) fn begin_participant_commit(
        &mut self,
        tid: &TxnId,
        clock: &VClock,
    ) -> Result<Option<Vec<(Symbol, Symbol)>>, EvalError> {
        let Some(entry) = self.txns.get_mut(tid) else {
            return Ok(None);
        };
        match entry.state {
            TxnState::Committing => Ok(None),
            TxnState::Active if entry.active_execs() == 0 => {
                entry.state = TxnState::Committing;
                Ok(Some(self.install_writes(tid, clock)))
            }
            TxnState::Active | TxnState::Aborted => Err(EvalError::RunningTransaction(format!(
                "cannot commit {tid:?} in state {:?} with {} active execution(s)",
                entry.state,
                entry.active_execs()
            ))),
        }
    }

    /// Mark `tid` aborted, by its own failure, and take its participants
    /// once, for the abort forwarding it then owns: the execution returned
    /// keeps the entry meanwhile
    pub(crate) fn begin_abort(&mut self, tid: &TxnId) -> Option<(Vec<Address>, TxnExecution)> {
        let entry = self.txns.get_mut(tid)?;
        entry.state = TxnState::Aborted;
        let participants = std::mem::take(&mut entry.txn.participants);
        Some((participants.into_iter().collect(), entry.enter()))
    }

    /// A peer's `Abort` for `tid`, acknowledged at once (#302 Option A).
    /// The transaction is marked `Aborted`, its requests' replies are no
    /// longer awaited, waking their waiters, its parked requests are
    /// dropped and its local locks released, and its participants not yet
    /// told are taken for the returned `ForwardAbort`. The entry stays
    /// `Aborted` until that forwarding and every execution of it have
    /// finished, so a racing `Commit` is refused rather than answered as for
    /// an absent one. A repeated abort forwards nothing twice, but still
    /// forwards to the participants a failed execution left (`fail_txn`). A
    /// committing transaction keeps its decision and its owner, which
    /// finishes it; the acknowledgement cannot say so until #54. An absent
    /// one has nothing left to forward
    pub(crate) fn abort_txn(&mut self, tid: &TxnId) -> Option<Work> {
        if self
            .txns
            .get(tid)
            .is_some_and(|entry| entry.state == TxnState::Committing)
        {
            return None;
        }
        // Its waiters must not later wake for an abandoned transaction
        self.purge_parked_txn(tid);
        let entry = self.txns.get_mut(tid)?;
        entry.state = TxnState::Aborted;
        let participants: Vec<_> = std::mem::take(&mut entry.txn.participants)
            .into_iter()
            .collect();
        let forwarding = (!participants.is_empty()).then(|| entry.enter());
        let idle = entry.active_execs() == 0;
        self.fail_replies(
            |pending| pending.tid.as_ref() == Some(tid),
            || EvalError::RunningTransaction(format!("{tid:?} received an abort while running")),
        );
        self.release_all_locks(tid);
        if idle {
            self.txns.remove(tid);
        }
        forwarding.map(|execution| Work::ForwardAbort {
            tid: tid.clone(),
            participants,
            execution,
        })
    }

    /// Refuse a lock request for `tid` (`TxnEntry::accepts_locks`)
    pub(crate) fn check_locks_accepted(&self, tid: &TxnId) -> Result<(), EvalError> {
        if self.refuses_locks(tid) {
            return Err(EvalError::RunningTransaction(format!(
                "cannot acquire locks for committing or aborting transaction {tid:?}"
            )));
        }
        Ok(())
    }

    /// Keep the locks a completed lock request for `tid` found already held
    /// and reported granted (`TxnEntry::adopted`)
    pub(crate) fn adopt(&mut self, tid: &TxnId, reused: HashSet<WaitKey>) {
        if let Some(entry) = self.txns.get_mut(tid) {
            entry.adopted.extend(reused);
        }
    }

    /// Attempt to acquire a whole-service lock on a service
    pub fn acquire_service_lock(
        &mut self,
        service_name: Symbol,
        txn_id: &TxnId,
    ) -> Result<(), EvalError> {
        let sid = self.service_net_id_for_name(service_name);
        let service = self.services.get_mut(&service_name).ok_or_else(|| {
            EvalError::ServiceNotFound(format!(
                "Service '{}' not found",
                self.interner.get(service_name)
            ))
        })?;

        // Step 1: Check whole-service lock boundary
        // A service-level lock acts as an exclusive write lock on all
        // present and future members. If held by another transaction,
        // younger requesters abort immediately under wait-die, while
        // older requesters yield `WaitOn(WaitKey::Service(...))` to park
        if let Some(holder) = &service.service_lock {
            if holder == txn_id {
                return Ok(());
            }
            let holder_older = holder < txn_id;
            if holder_older {
                return Err(EvalError::WaitDieAbort(format!(
                    "transaction died contending for service lock on '{}'",
                    self.interner.get(service_name)
                )));
            } else {
                return Err(EvalError::WaitOn(WaitKey::Service(sid.clone())));
            }
        }

        // Step 2: Defensive O(N) scan across member variables
        // Before granting the service-level lock, scan all member
        // variables to ensure no other transaction holds an active
        // member lock. If contention exists, apply wait-die against
        // the oldest lock holder on that variable
        for (var_name, var_state) in &service.vars {
            if let Some(other_holder) = var_state.lock.oldest_other_holder(txn_id) {
                let holder_older = &other_holder < txn_id;
                if holder_older {
                    return Err(EvalError::WaitDieAbort(format!(
                        "transaction died contending for service lock on '{}'",
                        self.interner.get(service_name)
                    )));
                } else {
                    return Err(EvalError::WaitOn(WaitKey::Member(sid, *var_name)));
                }
            }
        }

        service.service_lock = Some(txn_id.clone());
        Ok(())
    }

    /// Release only this request's acquisitions. A callback may have acquired
    /// other locks during its RPC wait; those belong to the outer execution.
    /// A lock a completed request reused stays: that request reported it
    /// granted.
    pub(crate) fn rollback_locks(&mut self, tid: &TxnId, acquired: &HashSet<WaitKey>) {
        let acquired: HashSet<_> = acquired
            .difference(&self.txns[tid].adopted)
            .cloned()
            .collect();
        self.release_locks(&acquired, tid);
        let txn = self.txn_mut(tid);
        for key in &acquired {
            match key {
                WaitKey::Member(sid, member) => {
                    txn.locked.remove(&(sid.clone(), *member));
                }
                WaitKey::Service(sid) => {
                    txn.service_locked.remove(sid);
                }
            }
        }
    }

    /// The local part of a lock group acquisition: direct locks and
    /// transitive cascades. Iteratively resolves and locks all local
    /// dependencies, returning the lock requests to send each remote node
    #[allow(clippy::type_complexity)]
    pub(crate) fn lock_locally(
        &mut self,
        tid: &TxnId,
        services: &HashMap<String, LockGroup>,
        acquired: &mut LockAcquisition,
    ) -> Result<HashMap<Address, HashMap<String, LockGroup>>, EvalError> {
        let mut remote_locks: HashMap<Symbol, LockGroup> = HashMap::new();

        // 1. Process service-level locks first
        for (svc_name_str, group) in services {
            let svc_sym = self.interner.insert(svc_name_str);
            if group.service_level_lock {
                if self.services.contains_key(&svc_sym) {
                    let net_id = self.service_net_id_for_name(svc_sym);
                    let already_held = self.services[&svc_sym].service_lock.as_ref() == Some(tid);
                    self.acquire_service_lock(svc_sym, tid)?;
                    if already_held {
                        acquired.reused.insert(WaitKey::Service(net_id));
                    } else {
                        self.txn_mut(tid).service_locked.insert(net_id.clone());
                        acquired.locks.insert(WaitKey::Service(net_id));
                    }
                } else if self.remote_services.contains_key(&svc_sym) {
                    remote_locks.insert(svc_sym, group.clone());
                } else {
                    self.acquire_service_lock(svc_sym, tid)?;
                }
            }
        }

        // 2. Queue for resolving all local locks (same and cross service)
        let mut queue: Vec<(Symbol, Symbol, bool)> = Vec::new();
        let mut visited = HashSet::new();

        for (svc_name_str, group) in services {
            let svc_sym = self.interner.insert(svc_name_str);
            if group.service_level_lock {
                continue;
            }
            for r in &group.reads {
                let var_sym = self.interner.insert(r);
                queue.push((svc_sym, var_sym, false));
            }
            for w in &group.writes {
                let var_sym = self.interner.insert(w);
                queue.push((svc_sym, var_sym, true));
            }
        }

        while let Some((svc_sym, mem_sym, is_write)) = queue.pop() {
            if self.services.contains_key(&svc_sym) {
                // Acquire the local lock (or upgrade it to a write lock
                // if already read-locked) before checking the member's
                // dependencies. This prevents a race condition where a
                // def expression is mutated by another transaction
                // after we check its dependencies but before we lock it
                let key = (self.service_net_id_for_name(svc_sym), mem_sym);
                // A reentrant request can use or strengthen an outer owner's
                // lock, but must not take ownership of releasing it on failure.
                let already_held = self.services[&svc_sym]
                    .vars
                    .get(&mem_sym)
                    .is_some_and(|state| state.lock.is_held_by(tid));

                if is_write {
                    self.acquire_write_lock(svc_sym, mem_sym, tid, true)?;
                } else if !already_held {
                    self.acquire_read_lock(svc_sym, mem_sym, tid)?;
                }
                let wait_key = WaitKey::Member(key.0.clone(), key.1);
                if already_held {
                    acquired.reused.insert(wait_key);
                } else {
                    acquired.locks.insert(wait_key);
                    self.txn_mut(tid).locked.insert(key);
                }

                // Queue the member's inputs after locking it. The queue
                // reaches their inputs in turn, each member expanded once
                if visited.insert((svc_sym, mem_sym)) {
                    if let Some(service) = self.services.get(&svc_sym) {
                        for (owner, input) in service.graphs.inputs(svc_sym, mem_sym) {
                            // `cross_deps` also records vars. Only defs are followed.
                            if owner != svc_sym && !service.defs.contains_key(&mem_sym) {
                                continue;
                            }
                            if self.remote_services.contains_key(&owner) {
                                // Track remote dependencies for a
                                // remote service to request them
                                // as a batch later
                                let input_str = self.interner.get(input).to_string();
                                let entry =
                                    remote_locks.entry(owner).or_insert_with(|| LockGroup {
                                        service_level_lock: false,
                                        reads: HashSet::new(),
                                        writes: HashSet::new(),
                                    });
                                entry.reads.insert(input_str);
                            } else {
                                // Queue a local input, of this service or
                                // another, for its lock and traversal
                                queue.push((owner, input, false));
                            }
                        }
                    }
                }
            } else if self.remote_services.contains_key(&svc_sym) {
                // Accumulate remote lock requirements mapped to their
                // host node address
                let mem_str = self.interner.get(mem_sym).to_string();
                let entry = remote_locks.entry(svc_sym).or_insert_with(|| LockGroup {
                    service_level_lock: false,
                    reads: HashSet::new(),
                    writes: HashSet::new(),
                });
                if is_write {
                    entry.writes.insert(mem_str);
                } else {
                    entry.reads.insert(mem_str);
                }
            }
        }

        // 4. Build the remote lock requests
        let mut node_requests: HashMap<Address, HashMap<String, LockGroup>> = HashMap::new();
        for (remote_svc, group) in remote_locks {
            if let Ok(addr) = self.remote_addr(remote_svc) {
                let svc_name_str = self.interner.get(remote_svc).to_string();
                node_requests
                    .entry(addr)
                    .or_default()
                    .insert(svc_name_str, group);
            }
        }

        Ok(node_requests)
    }

    /// A `Commit` for `tid`, carrying its `clock`, with its request ID
    pub(crate) fn commit_request(&self, tid: &TxnId, clock: &VClock) -> (MeerkatMessage, u64) {
        let request_id = Self::next_request_id();
        let msg = MeerkatMessage::Commit {
            request_id,
            txn_id: tid.clone(),
            reply_to: self.local_reply_addr(),
            clock: codec::encode_clock(clock, &self.interner),
        };
        (msg, request_id)
    }

    /// An `Abort` for `tid`, with its request ID
    pub(crate) fn abort_request(&self, tid: &TxnId) -> (MeerkatMessage, u64) {
        let request_id = Self::next_request_id();
        let msg = MeerkatMessage::Abort {
            request_id,
            txn_id: tid.clone(),
            reply_to: self.local_reply_addr(),
        };
        (msg, request_id)
    }
}

impl Default for Manager {
    fn default() -> Self {
        Self::new(Interner::new())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ast::{Decl, Expr, Value};
    use crate::runtime::exec::ManagerHandle;
    use crate::runtime::graphs::free_var::cross_service_deps;
    use crate::runtime::testing::TestNode;
    use crate::runtime::{parser::parse_string, update::Transaction as CodeUpdate};

    /// Seeding an edge with the pair initialization read keeps the
    /// deliveries received meanwhile that it has not overtaken
    #[test]
    fn seed_keeps_only_deliveries_ahead_of_the_pair_read() {
        let mut interner = Interner::new();
        let w = (interner.insert("r"), interner.insert("w"));
        let at = |counter: u64| {
            (
                Value::Int {
                    val: counter as i32,
                },
                Some(VClock::from([(w, counter)])),
                None,
            )
        };
        let mut state = InputState::default();
        assert!(state.offer(at(1)));
        assert!(state.offer(at(3)));
        state.seed(at(2));
        assert_eq!(state.retained, Some(at(2)));
        assert_eq!(state.pending, VecDeque::from([at(3)]));
    }

    // #24: cross_service_deps pulls out exactly the (service, member) symbols
    // referenced via MemberAccess, and nothing for a purely local expression.
    #[test]
    fn test_cross_service_deps_extraction() {
        let tc = TestContext::new();
        // z = s1.y + 2  ->  {(s1, y)}
        let z_expr = Expr::Binop {
            op: crate::ast::BinOp::Add,
            expr1: Box::new(Expr::MemberAccess {
                service_name: tc.s1,
                member_name: tc.y,
            }),
            expr2: Box::new(Expr::Literal {
                val: Value::Int { val: 2 },
            }),
        };
        assert_eq!(
            cross_service_deps(&z_expr, &std::collections::HashSet::from([tc.s1])),
            std::collections::HashSet::from([(tc.s1, tc.y)])
        );
        // y = x + 1  ->  {} (no cross-service references)
        let y_expr = Expr::Binop {
            op: crate::ast::BinOp::Add,
            expr1: Box::new(Expr::Variable { name: tc.x }),
            expr2: Box::new(Expr::Literal {
                val: Value::Int { val: 1 },
            }),
        };
        assert!(cross_service_deps(&y_expr, &std::collections::HashSet::from([tc.s1])).is_empty());
    }

    // #24: a def in s2 that reads s1.y updates eagerly when s1.x changes,
    // driven by the listener cascade rather than a lazy re-lookup.
    #[tokio::test]
    async fn test_cross_service_def_updates_eagerly() {
        let mut tc = TestContext::new();
        let z = tc.node.sym("z");

        // service s1 { var x = 1; pub def y = x + 1; }
        let s1_decls = vec![
            Decl::VarDecl {
                name: tc.x,
                ty: None,
                val: Expr::Literal {
                    val: Value::Int { val: 1 },
                },
            },
            Decl::DefDecl {
                name: tc.y,
                ty: None,
                val: Expr::Binop {
                    op: crate::ast::BinOp::Add,
                    expr1: Box::new(Expr::Variable { name: tc.x }),
                    expr2: Box::new(Expr::Literal {
                        val: Value::Int { val: 1 },
                    }),
                },
                is_pub: true,
            },
        ];
        tc.node.create_service(tc.s1, s1_decls).await.unwrap();

        // service s2 { pub def z = s1.y + 2; }
        let s2_decls = vec![Decl::DefDecl {
            name: z,
            ty: None,
            val: Expr::Binop {
                op: crate::ast::BinOp::Add,
                expr1: Box::new(Expr::MemberAccess {
                    service_name: tc.s1,
                    member_name: tc.y,
                }),
                expr2: Box::new(Expr::Literal {
                    val: Value::Int { val: 2 },
                }),
            },
            is_pub: true,
        }];
        tc.node.create_service(tc.s2, s2_decls).await.unwrap();

        // initial z = (1 + 1) + 2 = 4
        assert_eq!(tc.node.stored_value(tc.s2, z), Value::Int { val: 4 });

        // s2.z is registered as a listener on s1.y
        let on_y = tc.node.with(|m| {
            m.services
                .get(&tc.s1)
                .unwrap()
                .listeners
                .get(&tc.y)
                .cloned()
                .unwrap_or_default()
        });
        assert!(
            on_y.iter().any(|(_, d)| *d == z),
            "s2.z should be registered as a listener on s1.y"
        );

        // s1.x = 4  ->  s1.y = 5  ->  s2.z = 7, eagerly via the cascade
        tc.node
            .execute_action(tc.s1, &[set_int(tc.x, 4)])
            .await
            .unwrap();

        assert_eq!(
            tc.node.stored_value(tc.s2, z),
            Value::Int { val: 7 },
            "s2.z should update eagerly through the cross-service listener cascade"
        );
    }

    // #24: handle_update caches a pushed remote value and recomputes the
    // dependent def FROM THE CACHE, not from a fresh lookup of the local value.
    #[tokio::test]
    async fn test_handle_update_recomputes_from_cache() {
        let mut tc = TestContext::new();
        let z = tc.node.sym("z");

        let s1_decls = vec![
            Decl::VarDecl {
                name: tc.x,
                ty: None,
                val: Expr::Literal {
                    val: Value::Int { val: 1 },
                },
            },
            Decl::DefDecl {
                name: tc.y,
                ty: None,
                val: Expr::Binop {
                    op: crate::ast::BinOp::Add,
                    expr1: Box::new(Expr::Variable { name: tc.x }),
                    expr2: Box::new(Expr::Literal {
                        val: Value::Int { val: 1 },
                    }),
                },
                is_pub: true,
            },
        ];
        tc.node.create_service(tc.s1, s1_decls).await.unwrap();

        let s2_decls = vec![Decl::DefDecl {
            name: z,
            ty: None,
            val: Expr::Binop {
                op: crate::ast::BinOp::Add,
                expr1: Box::new(Expr::MemberAccess {
                    service_name: tc.s1,
                    member_name: tc.y,
                }),
                expr2: Box::new(Expr::Literal {
                    val: Value::Int { val: 2 },
                }),
            },
            is_pub: true,
        }];
        tc.node.create_service(tc.s2, s2_decls).await.unwrap();

        // simulate a remote Update saying s1.y = 10, stamped with s1.y's clock.
        // z's only input is this cross-service member, so the gate joins a single
        // clock and passes trivially regardless of its contents.
        let z_sym = tc.node.sym("z");
        tc.node.with(|m| {
            let s2_id = m.services.get(&tc.s2).unwrap().id.0.clone();
            let net_val = codec::encode_value(&Value::Int { val: 10 }, &m.interner).unwrap();
            let clock: VClock = HashMap::from([((tc.s1, tc.y), 1u64)]);
            let sources = m.services[&tc.s1].vars[&tc.y].sources.clone();
            m.handle_update(
                ServiceNetId(s2_id),
                z_sym,
                (tc.s1, tc.y),
                net_val,
                clock,
                sources,
            );
        });

        // recomputed from the cached 10 (not s1's local y of 2): 10 + 2 = 12
        assert_eq!(tc.node.stored_value(tc.s2, z), Value::Int { val: 12 });
    }

    // #24: handle_request_updates registers a remote listener and records its
    // reply address (the initial Update send is a no-op without a network).
    #[tokio::test]
    async fn test_handle_request_updates_registers_listener() {
        let mut tc = TestContext::new();
        let s1_decls = vec![
            Decl::VarDecl {
                name: tc.x,
                ty: None,
                val: Expr::Literal {
                    val: Value::Int { val: 1 },
                },
            },
            Decl::DefDecl {
                name: tc.y,
                ty: None,
                val: Expr::Binop {
                    op: crate::ast::BinOp::Add,
                    expr1: Box::new(Expr::Variable { name: tc.x }),
                    expr2: Box::new(Expr::Literal {
                        val: Value::Int { val: 1 },
                    }),
                },
                is_pub: true,
            },
        ];
        tc.node.create_service(tc.s1, s1_decls).await.unwrap();

        let z = tc.node.sym("z");
        tc.node.with(|m| {
            m.handle_request_updates(
                tc.s1,
                tc.y,
                ServiceNetId("remote-s2-id".to_string()),
                z,
                "/ip4/1.2.3.4/tcp/9".to_string(),
            );
            let on_y = m
                .services
                .get(&tc.s1)
                .unwrap()
                .listeners
                .get(&tc.y)
                .cloned()
                .unwrap_or_default();
            assert!(
                on_y.iter().any(|(id, d)| id.0 == "remote-s2-id" && *d == z),
                "remote s2.z should be registered as a listener on s1.y"
            );
            assert_eq!(
                m.listener_addrs
                    .get(&ServiceNetId("remote-s2-id".to_string()))
                    .map(|a| a.as_str()),
                Some("/ip4/1.2.3.4/tcp/9")
            );
        });
    }
    /// Symbols the tests share, interned in a fresh node
    struct TestContext {
        node: TestNode,
        foo: Symbol,
        x: Symbol,
        y: Symbol,
        f: Symbol,
        s1: Symbol,
        s2: Symbol,
        w: Symbol,
        bump: Symbol,
        nonexistent: Symbol,
    }

    const SYMBOLS: [&str; 9] = ["foo", "x", "y", "f", "s1", "s2", "w", "bump", "nonexistent"];

    impl TestContext {
        fn with_symbols(
            node: TestNode,
            [foo, x, y, f, s1, s2, w, bump, nonexistent]: [Symbol; 9],
        ) -> Self {
            Self {
                node,
                foo,
                x,
                y,
                f,
                s1,
                s2,
                w,
                bump,
                nonexistent,
            }
        }
    }

    impl TestContext {
        fn new() -> Self {
            let mut node = TestNode::from_manager(Manager::default());
            let symbols = node.syms(SYMBOLS);
            Self::with_symbols(node, symbols)
        }
    }

    #[tokio::test]
    async fn test_create_service_with_var() {
        let mut tc = TestContext::new();
        let decls = vec![Decl::VarDecl {
            name: tc.x,
            ty: None,
            val: Expr::Literal {
                val: Value::Int { val: 1 },
            },
        }];
        tc.node.create_service(tc.foo, decls).await.unwrap();
        let result = tc.node.lookup(tc.x, tc.foo, None).await.unwrap();
        assert_eq!(result, Value::Int { val: 1 });
    }

    #[tokio::test]
    async fn test_create_service_with_def() {
        let mut tc = TestContext::new();
        let decls = vec![
            Decl::VarDecl {
                name: tc.x,
                ty: None,
                val: Expr::Literal {
                    val: Value::Int { val: 2 },
                },
            },
            Decl::DefDecl {
                name: tc.f,
                ty: None,
                val: Expr::Binop {
                    op: crate::ast::BinOp::Add,
                    expr1: Box::new(Expr::Variable { name: tc.x }),
                    expr2: Box::new(Expr::Literal {
                        val: Value::Int { val: 3 },
                    }),
                },
                is_pub: true,
            },
        ];
        tc.node.create_service(tc.foo, decls).await.unwrap();
        let result = tc.node.lookup(tc.f, tc.foo, None).await.unwrap();
        assert_eq!(result, Value::Int { val: 5 });
    }

    #[tokio::test]
    async fn test_insert_recomputes_fold() {
        use crate::ast::{ActionStmt, Field, TableType};
        use crate::runtime::tt::Param;

        let mut tc = TestContext::new();
        let [tasks, minutes, acc, item, total] =
            tc.node.syms(["tasks", "minutes", "acc", "item", "total"]);
        let decls = vec![
            Decl::TableDecl {
                name: tasks,
                fields: vec![Field {
                    name: minutes,
                    ty: TableType::Int,
                }],
            },
            Decl::DefDecl {
                name: total,
                ty: None,
                val: Expr::Fold {
                    table_name: tasks,
                    column_name: minutes,
                    operation: Box::new(Expr::Func {
                        params: vec![
                            Param {
                                name: acc,
                                ty: Some(crate::runtime::tt::Type::Int),
                            },
                            Param {
                                name: item,
                                ty: Some(crate::runtime::tt::Type::Int),
                            },
                        ],
                        body: Box::new(Expr::Binop {
                            op: crate::ast::BinOp::Add,
                            expr1: Box::new(Expr::Variable { name: acc }),
                            expr2: Box::new(Expr::Variable { name: item }),
                        }),
                        return_ty: None,
                    }),
                    identity: Box::new(Expr::Literal {
                        val: Value::Int { val: 0 },
                    }),
                },
                is_pub: true,
            },
        ];
        tc.node.create_service(tc.foo, decls).await.unwrap();
        assert_eq!(
            tc.node.lookup(total, tc.foo, None).await.unwrap(),
            Value::Int { val: 0 }
        );
        tc.node
            .execute_test_block(
                tc.foo,
                &[
                    ActionStmt::Insert {
                        table_name: tasks,
                        row: Expr::Literal {
                            val: Value::Int { val: 10 },
                        },
                    },
                    ActionStmt::Insert {
                        table_name: tasks,
                        row: Expr::Literal {
                            val: Value::Int { val: 33 },
                        },
                    },
                ],
            )
            .await
            .unwrap();
        assert_eq!(
            tc.node.lookup(total, tc.foo, None).await.unwrap(),
            Value::Int { val: 43 }
        );

        let (before, program) = tc.node.with(|m| {
            let before = m.services[&tc.foo].vars[&tasks].entry();
            let program = parse_string(
                "@test(foo) { for i in 0..2 { insert 100 into tasks assert(i == 0); } }",
                &mut m.interner,
            )
            .unwrap();
            (before, program)
        });
        let [Stmt::Test { stmts, .. }] = program.as_slice() else {
            panic!("expected a test block")
        };
        let error = tc.node.execute_test_block(tc.foo, stmts).await.unwrap_err();
        assert!(matches!(error, EvalError::AssertionError(_)));
        assert_eq!(
            tc.node.with(|m| m.services[&tc.foo].vars[&tasks].entry()),
            before
        );
    }

    /// Recomputing a def must leave the inputs of an evaluation already in
    /// progress as they were.
    ///
    /// A checked evaluation reads members only from the fixed, private map of
    /// paired inputs it was given, so a recompute nested in the middle of an
    /// outer one cannot change what the outer evaluation goes on to read.
    #[tokio::test]
    async fn test_recompute_def_restores_an_active_reactive_cache() {
        let mut tc = TestContext::new();
        let decls = vec![
            Decl::VarDecl {
                name: tc.x,
                ty: None,
                val: Expr::Literal {
                    val: Value::Int { val: 2 },
                },
            },
            Decl::DefDecl {
                name: tc.y,
                ty: None,
                val: Expr::Binop {
                    op: crate::ast::BinOp::Add,
                    expr1: Box::new(Expr::Variable { name: tc.x }),
                    expr2: Box::new(Expr::Literal {
                        val: Value::Int { val: 1 },
                    }),
                },
                is_pub: true,
            },
        ];
        tc.node.create_service(tc.foo, decls).await.unwrap();

        // Stand in for an outer recompute with its own cross-service dep
        // among its fixed inputs.
        let outer: HashMap<(Symbol, Symbol), Value> = [((tc.s1, tc.w), Value::Int { val: 7 })]
            .into_iter()
            .collect();
        let read_w = Expr::MemberAccess {
            service_name: tc.s1,
            member_name: tc.w,
        };
        let read = |manager: &Manager| {
            eval_now(&read_w, &[], manager, tc.foo, Snapshot::Inputs(&outer)).unwrap()
        };
        tc.node.with(|m| {
            let before = read(m);

            m.recompute_def(tc.foo, tc.y);

            assert_eq!(
                (before, read(m)),
                (Value::Int { val: 7 }, Value::Int { val: 7 }),
                "a nested recompute must leave the outer inputs untouched"
            );
        });
    }

    /// Build `service <name> { var x = <val>; }`.
    fn service_stmt(interner: &mut Interner, name: &str, val: i32) -> Stmt {
        Stmt::Service {
            name: interner.insert(name),
            decls: vec![Decl::VarDecl {
                name: interner.insert("x"),
                ty: None,
                val: Expr::Literal {
                    val: Value::Int { val },
                },
            }],
        }
    }

    /// `local_service_names` reports declarations and nothing else.
    #[test]
    fn local_service_names_covers_declarations_only() {
        let mut interner = Interner::new();
        let app = interner.insert("app");
        let dep = interner.insert("dep");
        let prog = vec![
            Stmt::Import {
                path: "dep.mkt".to_string(),
                service_name: dep,
            },
            service_stmt(&mut interner, "app", 0),
        ];

        let names = local_service_names(&prog);

        assert!(names.contains(&app));
        assert!(
            !names.contains(&dep),
            "an `import` is a reference, not a declaration: counting it would \
             suppress the `-i` flag that resolves it"
        );
    }

    /// An `-i` flag naming a service this program declares must be refused.
    ///
    /// `lookup` consults `remote_services` before anything local, so
    /// registering it would route the locally declared service's reads and
    /// writes to a peer and leave the local copy permanently unreachable.
    #[test]
    fn register_remote_services_skips_locally_declared_services() {
        let mut manager = Manager::default();
        let prog = vec![service_stmt(&mut manager.interner, "s2", 0)];
        let local = local_service_names(&prog);
        let mut urls = HashMap::new();
        urls.insert("s2".to_string(), "/ip4/127.0.0.1/tcp/9000".to_string());
        urls.insert("s9".to_string(), "/ip4/127.0.0.1/tcp/9001".to_string());

        manager.register_remote_services(&urls, &local);

        let s2 = manager.interner.insert("s2");
        let s9 = manager.interner.insert("s9");
        assert!(
            !manager.remote_services.contains_key(&s2),
            "a locally declared service must never be registered as remote"
        );
        assert!(
            manager.remote_services.contains_key(&s9),
            "an unrelated -i flag must still be honoured"
        );
    }

    /// Imports are instantiated from `unified_ast`, before the program's own
    /// services and in dependency order.
    #[tokio::test]
    async fn register_and_instantiate_imports_builds_imported_services() {
        let mut manager = Manager::default();
        let dep = service_stmt(&mut manager.interner, "dep", 7);
        let app = service_stmt(&mut manager.interner, "app", 1);
        let prog = vec![app.clone()];
        manager.install_unified_ast(vec![dep.clone(), app]);

        let mut handle = ManagerHandle::new(manager);
        handle
            .register_and_instantiate_imports(&[dep], &prog, &HashMap::new())
            .await
            .expect("imports instantiate");
        handle.with(|manager| {
            let dep_sym = manager.interner.insert("dep");
            let app_sym = manager.interner.insert("app");
            assert!(
                manager.services.contains_key(&dep_sym),
                "a locally resolved import must be instantiated"
            );
            assert!(
                !manager.services.contains_key(&app_sym),
                "the program's own services are created by the caller, in program order"
            );
        });
    }

    /// An unrelated `-i` flag must not stop local imports being instantiated.
    ///
    /// `run_server` used to be handed `prog` instead of the unified AST
    /// whenever any `-i` flag was present, which silently dropped every
    /// locally resolved import in exactly the configuration that mixes local
    /// and remote services.
    #[tokio::test]
    async fn register_and_instantiate_imports_survives_an_unrelated_remote_flag() {
        let mut manager = Manager::default();
        let dep = service_stmt(&mut manager.interner, "dep", 7);
        let app = service_stmt(&mut manager.interner, "app", 1);
        let prog = vec![app.clone()];
        manager.install_unified_ast(vec![dep.clone(), app]);
        let mut urls = HashMap::new();
        urls.insert("far".to_string(), "/ip4/127.0.0.1/tcp/9000".to_string());

        let mut handle = ManagerHandle::new(manager);
        handle
            .register_and_instantiate_imports(&[dep], &prog, &urls)
            .await
            .expect("imports instantiate");
        handle.with(|manager| {
            let dep_sym = manager.interner.insert("dep");
            assert!(
                manager.services.contains_key(&dep_sym),
                "an unrelated -i flag must not suppress local imports"
            );
        });
    }

    /// A service resolved remotely must not also be built locally.
    ///
    /// It appears in `unified_ast` because its source was fetched for type
    /// checking, but the owning node serves it; a local copy would shadow the
    /// peer, since `lookup` prefers `remote_services`.
    #[tokio::test]
    async fn register_and_instantiate_imports_skips_remote_services() {
        let mut manager = Manager::default();
        let dep = service_stmt(&mut manager.interner, "dep", 7);
        let app = service_stmt(&mut manager.interner, "app", 1);
        let prog = vec![app.clone()];
        manager.install_unified_ast(vec![dep.clone(), app]);
        let mut urls = HashMap::new();
        urls.insert("dep".to_string(), "/ip4/127.0.0.1/tcp/9000".to_string());

        let mut handle = ManagerHandle::new(manager);
        handle
            .register_and_instantiate_imports(&[dep], &prog, &urls)
            .await
            .expect("imports instantiate");
        handle.with(|manager| {
            let dep_sym = manager.interner.insert("dep");
            assert!(
                manager.remote_services.contains_key(&dep_sym),
                "the -i flag must be honoured"
            );
            assert!(
                !manager.services.contains_key(&dep_sym),
                "a remotely served service must not be built as a local phantom copy"
            );
        });
    }

    #[tokio::test]
    async fn test_lookup_missing_var_returns_error() {
        let mut tc = TestContext::new();
        tc.node.create_service(tc.foo, vec![]).await.unwrap();
        let result = tc.node.lookup(tc.nonexistent, tc.foo, None).await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn test_def_updates_after_var_change() {
        let mut tc = TestContext::new();
        let decls = vec![
            Decl::VarDecl {
                name: tc.x,
                ty: None,
                val: Expr::Literal {
                    val: Value::Int { val: 1 },
                },
            },
            Decl::DefDecl {
                name: tc.f,
                ty: None,
                val: Expr::Binop {
                    op: crate::ast::BinOp::Add,
                    expr1: Box::new(Expr::Variable { name: tc.x }),
                    expr2: Box::new(Expr::Literal {
                        val: Value::Int { val: 10 },
                    }),
                },
                is_pub: true,
            },
        ];
        tc.node.create_service(tc.foo, decls).await.unwrap();

        // f should be 11 initially
        let result = tc.node.lookup(tc.f, tc.foo, None).await.unwrap();
        assert_eq!(result, Value::Int { val: 11 });

        // update x to 5, f should become 15
        tc.node
            .execute_action(tc.foo, &[set_int(tc.x, 5)])
            .await
            .unwrap();
        let result = tc.node.lookup(tc.f, tc.foo, None).await.unwrap();
        assert_eq!(result, Value::Int { val: 15 });
    }

    // ---- vector-clock local-diamond tests ----

    fn set_int(name: Symbol, n: i32) -> ActionStmt {
        ActionStmt::Assign {
            name,
            expr: lit_int(n),
        }
    }

    fn vint(n: i32) -> Value {
        Value::Int { val: n }
    }
    fn lit_int(n: i32) -> Expr {
        Expr::Literal { val: vint(n) }
    }
    fn mk_add(e1: Expr, e2: Expr) -> Expr {
        Expr::Binop {
            op: crate::ast::BinOp::Add,
            expr1: Box::new(e1),
            expr2: Box::new(e2),
        }
    }

    // Local diamond in one service:
    //   var x = 1
    //   def a = x + 10
    //   def b = x + 20
    //   def q = a + b
    // A single write to x must reach the sink q as one consistent generation.
    // With the glitch gate, q recomputes only once a and b agree on x's clock,
    // so q never observes a mixed (old a, new b) cut — a glitch would surface as
    // q == 33 (11+22 or 12+21). We check both the final value and that every node
    // on the frontier carries the same vector clock.
    #[tokio::test]
    async fn test_local_diamond_glitch_free() {
        let mut tc = TestContext::new();
        let [a, b, q] = tc.node.syms(["a", "b", "q"]);

        let decls = vec![
            Decl::VarDecl {
                name: tc.x,
                ty: None,
                val: lit_int(1),
            },
            Decl::DefDecl {
                name: a,
                ty: None,
                val: mk_add(Expr::Variable { name: tc.x }, lit_int(10)),
                is_pub: true,
            },
            Decl::DefDecl {
                name: b,
                ty: None,
                val: mk_add(Expr::Variable { name: tc.x }, lit_int(20)),
                is_pub: true,
            },
            Decl::DefDecl {
                name: q,
                ty: None,
                val: mk_add(Expr::Variable { name: a }, Expr::Variable { name: b }),
                is_pub: true,
            },
        ];
        tc.node.create_service(tc.foo, decls).await.unwrap();

        // initial: a = 11, b = 21, q = 32
        assert_eq!(tc.node.lookup(q, tc.foo, None).await.unwrap(), vint(32));

        // write x = 2  ->  a = 12, b = 22, q = 34
        tc.node
            .execute_action(tc.foo, &[set_int(tc.x, 2)])
            .await
            .unwrap();
        assert_eq!(
            tc.node.lookup(q, tc.foo, None).await.unwrap(),
            vint(34),
            "sink must reflect the fully-updated generation, never a glitch (33)"
        );

        // one write to x => generation 1 on dimension (foo, x). Every node on the
        // frontier — the two intermediates and the sink — must agree on it.
        tc.node.with(|m| {
            let foo = m.services.get(&tc.foo).unwrap();
            let frontier: VClock = HashMap::from([((tc.foo, tc.x), 1u64)]);
            assert_eq!(
                foo.vars.get(&tc.x).unwrap().vector_clock,
                frontier,
                "x bumped to generation 1"
            );
            assert_eq!(
                foo.vars.get(&a).unwrap().vector_clock,
                frontier,
                "a joined x's clock"
            );
            assert_eq!(
                foo.vars.get(&b).unwrap().vector_clock,
                frontier,
                "b joined x's clock"
            );
            assert_eq!(
                foo.vars.get(&q).unwrap().vector_clock,
                frontier,
                "sink q carries the joined frontier"
            );
        });
    }

    // Overwrite a node's stored value and clock directly, to stage an
    // inconsistent frontier the synchronous cascade would never leave behind.
    fn stage_node(mgr: &mut Manager, svc: Symbol, name: Symbol, value: Value, clock: VClock) {
        let vs = mgr
            .services
            .get_mut(&svc)
            .unwrap()
            .vars
            .get_mut(&name)
            .unwrap();
        vs.value = value;
        vs.vector_clock = clock;
    }

    // Targeted defer-path test. The synchronous cascade always finishes in a
    // consistent state, so to hit the gate's DEFER branch directly we stage the
    // frontier by hand:
    //   var x = 1;  def a = x + 10;  def q = a + x;
    // After settling at generation 1, we bump x to generation 2 with a NEW value
    // but leave a at generation 1 (as if a's recompute hasn't happened yet).
    // q's inputs now disagree on x's dimension, so recompute_def(q) must defer —
    // otherwise q would glitch to a + x = 12 + 5 = 17. Once a catches up to
    // generation 2, the gate is satisfied and q recomputes.
    #[tokio::test]
    async fn test_gate_defers_on_stale_input() {
        let mut tc = TestContext::new();
        let [a, q] = tc.node.syms(["a", "q"]);

        let decls = vec![
            Decl::VarDecl {
                name: tc.x,
                ty: None,
                val: lit_int(1),
            },
            Decl::DefDecl {
                name: a,
                ty: None,
                val: mk_add(Expr::Variable { name: tc.x }, lit_int(10)),
                is_pub: true,
            },
            Decl::DefDecl {
                name: q,
                ty: None,
                val: mk_add(Expr::Variable { name: a }, Expr::Variable { name: tc.x }),
                is_pub: true,
            },
        ];
        tc.node.create_service(tc.foo, decls).await.unwrap();

        let gen1: VClock = HashMap::from([((tc.foo, tc.x), 1u64)]);
        let gen2: VClock = HashMap::from([((tc.foo, tc.x), 2u64)]);

        // settle at generation 1: x = 2, a = 12, q = 14
        tc.node
            .execute_action(tc.foo, &[set_int(tc.x, 2)])
            .await
            .unwrap();
        assert_eq!(tc.node.lookup(q, tc.foo, None).await.unwrap(), vint(14));

        tc.node.with(|m| {
            // stage the inconsistency: x jumps to generation 2 with a new value,
            // while a is left behind at generation 1 with its old value.
            stage_node(m, tc.foo, tc.x, vint(5), gen2.clone());

            // gate must DEFER: a (gen 1) lags x (gen 2) on dimension (foo, x).
            let changed = m.recompute_def(tc.foo, q);
            assert!(!changed, "gate should defer while a is stale relative to x");
            {
                let foo = m.services.get(&tc.foo).unwrap();
                assert_eq!(
                    foo.vars.get(&q).unwrap().value,
                    vint(14),
                    "q must keep its consistent value, not glitch to 17"
                );
                assert_eq!(
                    foo.vars.get(&q).unwrap().vector_clock,
                    gen1,
                    "q's clock is unchanged while deferred"
                );
            }

            // a catches up to generation 2; now the gate passes and q recomputes.
            stage_node(m, tc.foo, a, vint(15), gen2.clone());
            let changed = m.recompute_def(tc.foo, q);
            assert!(changed, "gate should pass once a reaches generation 2");
            let foo = m.services.get(&tc.foo).unwrap();
            assert_eq!(
                foo.vars.get(&q).unwrap().value,
                vint(20),
                "q = a + x = 15 + 5"
            );
            assert_eq!(
                foo.vars.get(&q).unwrap().vector_clock,
                gen2,
                "q joins the generation-2 frontier"
            );
        });
    }

    // ---- vector-clock remote-diamond tests (the M2 wire path) ----

    // Simulate a remote `Update` for `source.member` arriving at `listener_net_id`
    // with the given value and clock, driving the same code path the network
    // dispatcher uses. Interning is already done (these are runtime `Symbol`s),
    // so this bypasses the wire codec and exercises `handle_update` directly.
    fn deliver_update(
        mgr: &mut Manager,
        listener_net_id: &str,
        listener_def: Symbol,
        source: Symbol,
        member: Symbol,
        value: Value,
        clock: VClock,
    ) {
        let net_val = codec::encode_value(&value, &mgr.interner).unwrap();
        let sources = mgr.services[&source].vars[&member].sources.clone();
        mgr.handle_update(
            ServiceNetId(listener_net_id.to_string()),
            listener_def,
            (source, member),
            net_val,
            clock,
            sources,
        );
    }

    // Build `s2` whose only def is the remote-diamond sink `z = s1.a + s1.b`,
    // and return its network id. `s1` derives `a = w + 10` and `b = w + 20`,
    // so `w` is the source both arms share; their local values (10, 20) are
    // sentinels so that if `z` ever computed from a local fallback instead of
    // its delivered dep_cache, the result would be visibly wrong rather than
    // coincidentally correct.
    async fn setup_remote_diamond(tc: &mut TestContext, a: Symbol, b: Symbol, z: Symbol) -> String {
        let w = || Expr::Variable { name: tc.w };
        let s1_decls = vec![
            Decl::VarDecl {
                name: tc.w,
                ty: None,
                val: lit_int(0),
            },
            Decl::DefDecl {
                name: a,
                ty: None,
                val: mk_add(w(), lit_int(10)),
                is_pub: true,
            },
            Decl::DefDecl {
                name: b,
                ty: None,
                val: mk_add(w(), lit_int(20)),
                is_pub: true,
            },
        ];
        tc.node.create_service(tc.s1, s1_decls).await.unwrap();

        let s2_decls = vec![Decl::DefDecl {
            name: z,
            ty: None,
            val: mk_add(
                Expr::MemberAccess {
                    service_name: tc.s1,
                    member_name: a,
                },
                Expr::MemberAccess {
                    service_name: tc.s1,
                    member_name: b,
                },
            ),
            is_pub: true,
        }];
        tc.node.create_service(tc.s2, s2_decls).await.unwrap();
        tc.node
            .with(|m| m.services.get(&tc.s2).unwrap().id.0.clone())
    }

    // Remote diamond across services, glitch-free (gate SUCCEEDS).
    //   s1 owns source w and two derived members a, b (both functions of w).
    //   s2:  def z = s1.a + s1.b
    // z subscribes to both remote members. When a and b arrive stamped with
    // clocks that AGREE on w's dimension, the gate joins them and z recomputes to
    // the consistent sum. We settle a whole generation (a=11, b=21 => 32), then a
    // second (a=12, b=22 => 34). A consistent frontier must never be spuriously
    // deferred — this is the no-false-positive / no-deadlock direction.
    #[tokio::test]
    async fn test_remote_diamond_glitch_free() {
        let mut tc = TestContext::new();
        let [a, b, z] = tc.node.syms(["a", "b", "z"]);
        let s2_id = setup_remote_diamond(&mut tc, a, b, z).await;

        // generation 1: both arms carry (s1,w):1, plus their own dimension. z
        // cannot compute until both are cached, so it settles on the 2nd arrival.
        tc.node.with(|m| {
            let clk_a1: VClock = HashMap::from([((tc.s1, tc.w), 1u64), ((tc.s1, a), 1u64)]);
            let clk_b1: VClock = HashMap::from([((tc.s1, tc.w), 1u64), ((tc.s1, b), 1u64)]);
            deliver_update(m, &s2_id, z, tc.s1, a, vint(11), clk_a1);
            deliver_update(m, &s2_id, z, tc.s1, b, vint(21), clk_b1);

            let z_gen1: VClock = HashMap::from([
                ((tc.s1, tc.w), 1u64),
                ((tc.s1, a), 1u64),
                ((tc.s1, b), 1u64),
            ]);
            let vs = &m.services[&tc.s2].vars[&z];
            assert_eq!(
                vs.value,
                vint(32),
                "z reflects the consistent gen-1 cut (11 + 21)"
            );
            assert_eq!(
                vs.vector_clock, z_gen1,
                "z carries the joined gen-1 frontier"
            );

            // generation 2: advance both arms consistently on (s1,w):2. The lone
            // a@gen-2 arrival transiently disagrees with the still-cached b@gen-1 and
            // is deferred by the gate; only once b@gen-2 lands does z advance.
            let clk_a2: VClock = HashMap::from([((tc.s1, tc.w), 2u64), ((tc.s1, a), 2u64)]);
            let clk_b2: VClock = HashMap::from([((tc.s1, tc.w), 2u64), ((tc.s1, b), 2u64)]);
            deliver_update(m, &s2_id, z, tc.s1, a, vint(12), clk_a2);
            deliver_update(m, &s2_id, z, tc.s1, b, vint(22), clk_b2);

            let z_gen2: VClock = HashMap::from([
                ((tc.s1, tc.w), 2u64),
                ((tc.s1, a), 2u64),
                ((tc.s1, b), 2u64),
            ]);
            let vs = &m.services[&tc.s2].vars[&z];
            assert_eq!(
                vs.value,
                vint(34),
                "z reflects the consistent gen-2 cut (12 + 22), never a glitch (33)"
            );
            assert_eq!(
                vs.vector_clock, z_gen2,
                "z carries the joined gen-2 frontier"
            );
        });
    }

    // Remote diamond where one arm runs ahead (gate DEFERS).
    // Same shape: s2.z = s1.a + s1.b. After settling gen-1 (z = 32), a jumps to
    // generation 2 while b is still cached at generation 1. z's inputs now
    // disagree on w's dimension, so recompute_def(z) must defer — otherwise z
    // would glitch to a(gen2) + b(gen1) = 12 + 21 = 33. Once b catches up to
    // generation 2, the gate is satisfied and z recomputes to 34.
    #[tokio::test]
    async fn test_remote_diamond_defers_on_stale_arm() {
        let mut tc = TestContext::new();
        let [a, b, z] = tc.node.syms(["a", "b", "z"]);
        let s2_id = setup_remote_diamond(&mut tc, a, b, z).await;

        tc.node.with(|m| {
            // settle a consistent generation-1 frontier: z = 11 + 21 = 32.
            let clk_a1: VClock = HashMap::from([((tc.s1, tc.w), 1u64), ((tc.s1, a), 1u64)]);
            let clk_b1: VClock = HashMap::from([((tc.s1, tc.w), 1u64), ((tc.s1, b), 1u64)]);
            deliver_update(m, &s2_id, z, tc.s1, a, vint(11), clk_a1);
            deliver_update(m, &s2_id, z, tc.s1, b, vint(21), clk_b1);

            let z_gen1: VClock = HashMap::from([
                ((tc.s1, tc.w), 1u64),
                ((tc.s1, a), 1u64),
                ((tc.s1, b), 1u64),
            ]);
            assert_eq!(
                m.services[&tc.s2].vars[&z].value,
                vint(32),
                "baseline: consistent gen-1 cut"
            );

            // a runs ahead to generation 2 (new value + (s1,w):2), b stays at gen-1.
            let clk_a2: VClock = HashMap::from([((tc.s1, tc.w), 2u64), ((tc.s1, a), 2u64)]);
            deliver_update(m, &s2_id, z, tc.s1, a, vint(12), clk_a2);

            // gate must DEFER: b (gen-1) lags a (gen-2) on dimension (s1,w). z keeps
            // its consistent value and clock rather than glitching to 12 + 21 = 33.
            let vs = &m.services[&tc.s2].vars[&z];
            assert_eq!(
                vs.value,
                vint(32),
                "z must not glitch to 33 while b is stale"
            );
            assert_eq!(
                vs.vector_clock, z_gen1,
                "z's clock is unchanged while deferred"
            );

            // b catches up to generation 2; the gate now passes and z recomputes.
            let clk_b2: VClock = HashMap::from([((tc.s1, tc.w), 2u64), ((tc.s1, b), 2u64)]);
            deliver_update(m, &s2_id, z, tc.s1, b, vint(22), clk_b2);

            let z_gen2: VClock = HashMap::from([
                ((tc.s1, tc.w), 2u64),
                ((tc.s1, a), 2u64),
                ((tc.s1, b), 2u64),
            ]);
            let vs = &m.services[&tc.s2].vars[&z];
            assert_eq!(
                vs.value,
                vint(34),
                "z = a + b = 12 + 22 once the frontier is consistent"
            );
            assert_eq!(vs.vector_clock, z_gen2, "z joins the generation-2 frontier");
        });
    }

    // ---- vector-clock cross-node test (real codec + serde_json round-trip) ----

    // Ship one remote `Update` from `src` to `dst` the way the network path
    // actually does it: build the message with `src`'s interner (as
    // `emit_update` does), serialize/deserialize it through serde_json (the wire
    // format from `protocol.rs`), then decode + intern it into `dst`'s interner
    // (as the dispatcher does) and hand it to `dst.handle_update`. The symbols
    // are re-derived from strings on the far side, so `src` and `dst` need not
    // share a symbol space.
    // The payload of one such update, entirely in `src`'s symbol space.
    struct WireUpdate {
        listener_def: Symbol,
        source: Symbol,
        member: Symbol,
        value: Value,
        clock: VClock,
        sources: Sources,
    }

    fn send_update_over_wire(
        src: &Manager,
        dst: &mut Manager,
        listener_net_id: &str,
        update: WireUpdate,
    ) {
        // send side (mirrors emit_update)
        let msg = MeerkatMessage::Update {
            listener_service: listener_net_id.to_string(),
            listener_def: src.interner.get(update.listener_def).to_string(),
            source_service: src.interner.get(update.source).to_string(),
            member: src.interner.get(update.member).to_string(),
            value: codec::encode_value(&update.value, &src.interner).unwrap(),
            clock: codec::encode_clock(&update.clock, &src.interner),
            sources: Some(codec::encode_sources(&update.sources, &src.interner)),
        };

        // real transport: the exact serde_json framing recv_message uses
        let bytes = serde_json::to_vec(&msg).unwrap();
        let msg: MeerkatMessage = serde_json::from_slice(&bytes).unwrap();

        // recv side (mirrors the dispatcher's Update arm)
        let (
            listener_service,
            listener_def,
            source_service,
            member,
            net_val,
            wire_clock,
            wire_sources,
        ) = match msg {
            MeerkatMessage::Update {
                listener_service,
                listener_def,
                source_service,
                member,
                value,
                clock,
                sources,
            } => (
                listener_service,
                listener_def,
                source_service,
                member,
                value,
                clock,
                sources,
            ),
            other => panic!("expected Update, got {:?}", other),
        };
        let (listener_def_sym, source_sym, member_sym, vclock, sources) = codec::decode_update(
            &listener_def,
            &source_service,
            &member,
            &mut dst.interner,
            wire_clock,
            wire_sources,
        )
        .unwrap();
        dst.handle_update(
            ServiceNetId(listener_service),
            listener_def_sym,
            (source_sym, member_sym),
            net_val,
            vclock,
            sources,
        );
    }

    // Route B: two independent Managers with SEPARATE interners exchange the
    // remote-diamond updates through the real wire codec + a serde_json
    // round-trip. This is the guarantee the single-interner diamond tests cannot
    // give: a clock's (service, var) dimensions must survive re-interning into a
    // *different* symbol space. We deliberately offset node B's interner so the
    // same name maps to a different Symbol id on each node — only because the
    // wire clock is string-keyed does the clock still land on the right names.
    #[tokio::test]
    async fn test_wire_clock_crosses_interner_boundary() {
        // node A: the source side. It owns no services here; we only need its
        // interner to stamp the outgoing message, exactly as emit_update reads a
        // stored clock in A's symbol space.
        let mut node_a = TestNode::from_manager(Manager::default());
        let [a_s1, a_w, a_a, a_b, a_z] = node_a.syms(["s1", "w", "a", "b", "z"]);

        // node B: the listener side, owns s2.z = s1.a + s1.b. Pad its interner
        // first so identical names get different ids than on node A.
        let mut node_b = TestNode::from_manager(Manager::default());
        node_b.syms(["pad0", "pad1", "pad2", "pad3", "pad4"]);
        let [b_s1, b_w, b_a, b_b, b_z, b_s2] = node_b.syms(["s1", "w", "a", "b", "z", "s2"]);
        assert_ne!(
            a_s1, b_s1,
            "test setup: the two nodes must not share a symbol space, else the \
             re-interning path isn't exercised"
        );

        // Local sentinel s1 on B: it only lets s2.z evaluate at creation and
        // resolves the not-yet-cached arm during the first delivery. z's clock
        // never depends on it — z's inputs are cross-service, so they come from
        // the wire via dep_cache, not from local s1's (empty) clock.
        node_b
            .create_service(
                b_s1,
                vec![
                    Decl::VarDecl {
                        name: b_a,
                        ty: None,
                        val: lit_int(0),
                    },
                    Decl::VarDecl {
                        name: b_b,
                        ty: None,
                        val: lit_int(0),
                    },
                ],
            )
            .await
            .unwrap();
        node_b
            .create_service(
                b_s2,
                vec![Decl::DefDecl {
                    name: b_z,
                    ty: None,
                    val: mk_add(
                        Expr::MemberAccess {
                            service_name: b_s1,
                            member_name: b_a,
                        },
                        Expr::MemberAccess {
                            service_name: b_s1,
                            member_name: b_b,
                        },
                    ),
                    is_pub: true,
                }],
            )
            .await
            .unwrap();
        node_a.with(|node_a| {
            node_b.with(|node_b| {
                let b_s2_id = node_b.services.get(&b_s2).unwrap().id.0.clone();

                // Deliver both arms at a consistent generation 1, each stamped in A's
                // symbol space: a = 11 @ {(s1,w):1,(s1,a):1}, b = 21 @ {(s1,w):1,(s1,b):1}.
                send_update_over_wire(
                    node_a,
                    node_b,
                    &b_s2_id,
                    WireUpdate {
                        listener_def: a_z,
                        source: a_s1,
                        member: a_a,
                        value: vint(11),
                        sources: Sources::from([(a_s1, a_w)]),
                        clock: HashMap::from([((a_s1, a_w), 1u64), ((a_s1, a_a), 1u64)]),
                    },
                );
                send_update_over_wire(
                    node_a,
                    node_b,
                    &b_s2_id,
                    WireUpdate {
                        listener_def: a_z,
                        source: a_s1,
                        member: a_b,
                        value: vint(21),
                        sources: Sources::from([(a_s1, a_w)]),
                        clock: HashMap::from([((a_s1, a_w), 1u64), ((a_s1, a_b), 1u64)]),
                    },
                );
            })
        });

        // z recomputed to the consistent sum, and its clock is the join expressed
        // entirely in B's symbol space — proving the dimensions were re-interned,
        // not carried as raw ids.
        let expected: VClock = HashMap::from([
            ((b_s1, b_w), 1u64),
            ((b_s1, b_a), 1u64),
            ((b_s1, b_b), 1u64),
        ]);
        node_b.with(|node_b| {
            let vs = node_b.services.get(&b_s2).unwrap().vars.get(&b_z).unwrap();
            assert_eq!(
                vs.value,
                vint(32),
                "z = s1.a + s1.b = 11 + 21 across the wire"
            );
            assert_eq!(
                vs.vector_clock, expected,
                "z's clock arrived in B's symbol space with the right dimensions"
            );
        });
    }

    // Simultaneity (operation A): all vars co-written in one transaction end
    // with the SAME vector, not per-var stamps. W = {x, y}, R = ∅.
    #[tokio::test]
    async fn test_simultaneous_bump_identical_stamp() {
        let mut tc = TestContext::new();
        let decls = vec![
            Decl::VarDecl {
                name: tc.x,
                ty: None,
                val: lit_int(1),
            },
            Decl::VarDecl {
                name: tc.y,
                ty: None,
                val: lit_int(2),
            },
        ];
        tc.node.create_service(tc.foo, decls).await.unwrap();

        tc.node
            .execute_action(
                tc.foo,
                &[
                    ActionStmt::Assign {
                        name: tc.x,
                        expr: lit_int(3),
                    },
                    ActionStmt::Assign {
                        name: tc.y,
                        expr: lit_int(4),
                    },
                ],
            )
            .await
            .unwrap();

        let (xc, yc) = tc.node.with(|m| {
            let foo = m.services.get(&tc.foo).unwrap();
            let xc = foo.vars.get(&tc.x).unwrap().vector_clock.clone();
            let yc = foo.vars.get(&tc.y).unwrap().vector_clock.clone();
            (xc, yc)
        });
        let expected: VClock = HashMap::from([((tc.foo, tc.x), 1), ((tc.foo, tc.y), 1)]);
        assert_eq!(xc, expected);
        assert_eq!(yc, expected);
        assert_eq!(xc, yc, "co-written vars must share one identical stamp");
    }

    #[tokio::test]
    async fn test_block_assignment_rejects_an_undeclared_member() {
        let mut tc = TestContext::new();
        tc.node.create_service(tc.foo, vec![]).await.unwrap();
        let error = tc
            .node
            .execute_test_block(tc.foo, &[set_int(tc.x, 1)])
            .await
            .unwrap_err();
        assert!(matches!(error, EvalError::VarNotFound(_)));
        assert!(!tc
            .node
            .with(|m| m.services[&tc.foo].vars.contains_key(&tc.x)));
    }

    // Causal consistency (operation A): the read set is folded into V_base, so a
    // written var's clock dominates the vars it read. R = {y}, W = {x}.
    #[tokio::test]
    async fn test_bump_absorbs_read_set() {
        let mut tc = TestContext::new();
        let decls = vec![
            Decl::VarDecl {
                name: tc.x,
                ty: None,
                val: lit_int(1),
            },
            Decl::VarDecl {
                name: tc.y,
                ty: None,
                val: lit_int(2),
            },
        ];
        tc.node.create_service(tc.foo, decls).await.unwrap();

        // advance y to generation 1 first
        tc.node
            .execute_action(tc.foo, &[set_int(tc.y, 9)])
            .await
            .unwrap();
        // now write x having READ y
        tc.node
            .execute_action(
                tc.foo,
                &[ActionStmt::Assign {
                    name: tc.x,
                    expr: Expr::Variable { name: tc.y },
                }],
            )
            .await
            .unwrap();

        let xc = tc.node.with(|m| {
            m.services
                .get(&tc.foo)
                .unwrap()
                .vars
                .get(&tc.x)
                .unwrap()
                .vector_clock
                .clone()
        });
        assert_eq!(
            xc.get(&(tc.foo, tc.y)).copied(),
            Some(1),
            "x dominates the y it read"
        );
        assert_eq!(
            xc.get(&(tc.foo, tc.x)).copied(),
            Some(1),
            "x still +1 on its own dimension"
        );
    }

    // Monotonicity (operation A): repeated writes increase the clock by exactly
    // one each time and never decrease. A write is an event, so even re-writing
    // the same value bumps.
    #[tokio::test]
    async fn test_clock_monotonic_on_repeated_writes() {
        let mut tc = TestContext::new();
        let decls = vec![Decl::VarDecl {
            name: tc.x,
            ty: None,
            val: lit_int(0),
        }];
        tc.node.create_service(tc.foo, decls).await.unwrap();

        let key = (tc.foo, tc.x);
        for expected in 1..=3u64 {
            tc.node
                .execute_action(tc.foo, &[set_int(tc.x, 7)])
                .await
                .unwrap();
            let c = tc.node.with(|m| {
                m.services
                    .get(&tc.foo)
                    .unwrap()
                    .vars
                    .get(&tc.x)
                    .unwrap()
                    .vector_clock
                    .get(&key)
                    .copied()
                    .unwrap_or(0)
            });
            assert_eq!(c, expected, "clock must increase by exactly 1 per write");
        }
    }

    /// `var <name> = 0;` for each of `names`
    fn zero_vars(names: &[Symbol]) -> Vec<Decl> {
        names
            .iter()
            .map(|&name| Decl::VarDecl {
                name,
                ty: None,
                val: Expr::Literal {
                    val: Value::Int { val: 0 },
                },
            })
            .collect()
    }

    // Helper: service with a single var x = 0
    async fn manager_with_x() -> TestContext {
        let mut tc = TestContext::new();
        tc.node
            .create_service(tc.foo, zero_vars(&[tc.x]))
            .await
            .unwrap();
        tc
    }

    fn x_state(tc: &mut TestContext) -> VarState {
        tc.node.with(|m| {
            m.services
                .get(&tc.foo)
                .unwrap()
                .vars
                .get(&tc.x)
                .unwrap()
                .clone()
        })
    }

    fn assert_x_unlocked(tc: &mut TestContext) {
        assert!(matches!(
            &x_state(tc).lock,
            crate::runtime::txn::VarLock::Unlocked
        ));
    }

    #[tokio::test]
    async fn test_txn_read_then_write_upgrades_lock() {
        // `x = x + 1` reads `x` (read lock) then writes `x` (must upgrade
        // to write lock)
        // This is the read-then-write pattern that the old upfront
        // analysis mishandled
        let mut tc = manager_with_x().await;
        let stmts = vec![ActionStmt::Assign {
            name: tc.x,
            expr: Expr::Binop {
                op: crate::ast::BinOp::Add,
                expr1: Box::new(Expr::Variable { name: tc.x }),
                expr2: Box::new(Expr::Literal {
                    val: Value::Int { val: 1 },
                }),
            },
        }];
        tc.node.execute_action(tc.foo, &stmts).await.unwrap();
        let result = tc.node.lookup(tc.x, tc.foo, None).await.unwrap();
        assert_eq!(result, Value::Int { val: 1 });
    }

    #[tokio::test]
    async fn test_txn_locks_released_between_transactions() {
        // Locks must be released after a transaction, so a second
        // transaction can acquire them. Running `x = x + 1` twice
        // should yield `x == 2`
        let mut tc = manager_with_x().await;
        let stmts = vec![ActionStmt::Assign {
            name: tc.x,
            expr: Expr::Binop {
                op: crate::ast::BinOp::Add,
                expr1: Box::new(Expr::Variable { name: tc.x }),
                expr2: Box::new(Expr::Literal {
                    val: Value::Int { val: 1 },
                }),
            },
        }];
        tc.node.execute_action(tc.foo, &stmts).await.unwrap();
        tc.node.execute_action(tc.foo, &stmts).await.unwrap();
        let result = tc.node.lookup(tc.x, tc.foo, None).await.unwrap();
        assert_eq!(result, Value::Int { val: 2 });
    }

    #[tokio::test]
    async fn test_txn_var_unlocked_after_commit() {
        // After a transaction completes, the variable's lock should
        // be `Unlocked`
        let mut tc = manager_with_x().await;
        let stmts = vec![ActionStmt::Assign {
            name: tc.x,
            expr: Expr::Literal {
                val: Value::Int { val: 42 },
            },
        }];
        tc.node.execute_action(tc.foo, &stmts).await.unwrap();
        assert_x_unlocked(&mut tc);
    }

    #[tokio::test]
    async fn test_txn_successful_write_updates_value_and_latest_write_txn() {
        // A successful transaction commits its buffered write and records
        // the transaction as the latest writer for that variable
        let mut tc = manager_with_x().await;
        let stmts = vec![ActionStmt::Assign {
            name: tc.x,
            expr: Expr::Literal {
                val: Value::Int { val: 42 },
            },
        }];

        tc.node.execute_action(tc.foo, &stmts).await.unwrap();

        let state = x_state(&mut tc);
        assert_eq!(state.value, Value::Int { val: 42 });
        assert!(state.latest_write_txn.is_some());
    }

    #[tokio::test]
    async fn test_txn_nested_do_reuses_transaction() {
        // A nested `do` (an action invoking another action) must reuse
        // the same transaction, not start a fresh one. The inner write
        // to `x` should commit and all locks should be released afterward
        // This guards the bug where nested execution clobbered the outer
        // transaction's lock tracking
        let mut tc = manager_with_x().await;
        // outer action: `do` (action { `x` = `x` + 1 })
        let inner = Expr::Action(vec![ActionStmt::Assign {
            name: tc.x,
            expr: Expr::Binop {
                op: crate::ast::BinOp::Add,
                expr1: Box::new(Expr::Variable { name: tc.x }),
                expr2: Box::new(Expr::Literal {
                    val: Value::Int { val: 1 },
                }),
            },
        }]);
        let stmts = vec![ActionStmt::Do(inner)];
        tc.node.execute_action(tc.foo, &stmts).await.unwrap();

        // inner write took effect
        let result = tc.node.lookup(tc.x, tc.foo, None).await.unwrap();
        // and the lock was released
        assert_eq!(result, Value::Int { val: 1 });
        assert_x_unlocked(&mut tc);
    }

    #[tokio::test]
    async fn test_test_block_commits_each_do_separately() {
        // Each top-level statement commits separately. A failing assertion
        // leaves both earlier `do` statements committed.
        let mut tc = manager_with_x().await;
        let bump = Expr::Action(vec![ActionStmt::Assign {
            name: tc.x,
            expr: Expr::Binop {
                op: crate::ast::BinOp::Add,
                expr1: Box::new(Expr::Variable { name: tc.x }),
                expr2: Box::new(Expr::Literal {
                    val: Value::Int { val: 1 },
                }),
            },
        }]);
        let stmts = vec![
            ActionStmt::Do(bump.clone()),
            ActionStmt::Do(bump),
            ActionStmt::Assert(
                Expr::Literal {
                    val: Value::Bool { val: false },
                },
                "forced failure".to_string(),
            ),
        ];

        let result = tc.node.execute_test_block(tc.foo, &stmts).await;

        assert!(matches!(result, Err(EvalError::AssertionError(_))));
        // Each `do` committed as it ran, and the failing assert left them be
        assert_eq!(x_state(&mut tc).value, Value::Int { val: 2 });
        assert_x_unlocked(&mut tc);
    }

    #[tokio::test]
    async fn test_txn_failed_transaction_leaves_no_partial_writes() {
        // A transaction that fails partway must leave no partial writes:
        // writes are buffered and applied only on a successful commit
        // Here the first statement writes `x`, the second fails
        // (asserting `false`), so `x` must stay unchanged
        let mut tc = manager_with_x().await;
        let stmts = vec![
            ActionStmt::Assign {
                name: tc.x,
                expr: Expr::Literal {
                    val: Value::Int { val: 99 },
                },
            },
            ActionStmt::Assert(
                Expr::Literal {
                    val: Value::Bool { val: false },
                },
                "false".to_string(),
            ),
        ];
        let result = tc.node.execute_action(tc.foo, &stmts).await;
        assert!(result.is_err());
        // `x` must remain 0 — the buffered write to 99 was never committed
        let x = tc.node.lookup(tc.x, tc.foo, None).await.unwrap();
        // and the lock was released
        assert_eq!(x, Value::Int { val: 0 });
        assert_x_unlocked(&mut tc);
    }

    #[tokio::test]
    async fn test_txn_failed_transaction_preserves_previous_latest_write_txn() {
        // A failed transaction must not update either committed state
        // field: the value and latest writer should remain from the last
        // successful commit
        let mut tc = manager_with_x().await;
        let successful_write = vec![ActionStmt::Assign {
            name: tc.x,
            expr: Expr::Literal {
                val: Value::Int { val: 1 },
            },
        }];
        tc.node
            .execute_action(tc.foo, &successful_write)
            .await
            .unwrap();
        let previous_txn = x_state(&mut tc).latest_write_txn;
        assert!(previous_txn.is_some());

        let failing_write = vec![
            ActionStmt::Assign {
                name: tc.x,
                expr: Expr::Literal {
                    val: Value::Int { val: 99 },
                },
            },
            ActionStmt::Assert(
                Expr::Literal {
                    val: Value::Bool { val: false },
                },
                "false".to_string(),
            ),
        ];

        let result = tc.node.execute_action(tc.foo, &failing_write).await;

        assert!(result.is_err());
        let state = x_state(&mut tc);
        assert_eq!(state.value, Value::Int { val: 1 });
        assert_eq!(state.latest_write_txn, previous_txn);
        assert_x_unlocked(&mut tc);
    }

    #[tokio::test]
    async fn test_txn_read_lock_released_after_failure() {
        // If a transaction fails after a read, its read lock must still
        // be released
        let mut tc = manager_with_x().await;
        let last_txn = x_state(&mut tc).latest_write_txn;
        let stmts = vec![ActionStmt::Assert(
            Expr::Variable { name: tc.x },
            "x".to_string(),
        )];

        let result = tc.node.execute_action(tc.foo, &stmts).await;

        assert!(result.is_err());
        assert_eq!(x_state(&mut tc).value, Value::Int { val: 0 });
        // NOTE: changed this test case to check that the latest_write_txn is the txn that created
        // the service and not none (as it was previously). Since this is changing a test case,
        // please make sure to review it
        assert_eq!(x_state(&mut tc).latest_write_txn, last_txn);
        assert_x_unlocked(&mut tc);
    }

    #[tokio::test]
    async fn test_txn_cross_service_composition() {
        // A transaction beginning in `s1` composes an action defined in
        // `s2` (the example from issue #44). Both services' writes must
        // commit under the one transaction, and the `(service_net_id, var)`
        // keying must keep them distinct
        let mut tc = TestContext::new();
        // s2 owns `w` and an action that bumps it
        let bump = Expr::Action(vec![ActionStmt::Assign {
            name: tc.w,
            expr: Expr::Binop {
                op: crate::ast::BinOp::Add,
                expr1: Box::new(Expr::Variable { name: tc.w }),
                expr2: Box::new(Expr::Literal {
                    val: Value::Int { val: 5 },
                }),
            },
        }]);
        tc.node
            .create_service(
                tc.s2,
                vec![
                    Decl::VarDecl {
                        name: tc.w,
                        ty: None,
                        val: Expr::Literal {
                            val: Value::Int { val: 10 },
                        },
                    },
                    Decl::DefDecl {
                        name: tc.bump,
                        ty: None,
                        val: bump,
                        is_pub: true,
                    },
                ],
            )
            .await
            .unwrap();
        // s1 owns `x`
        tc.node
            .create_service(
                tc.s1,
                vec![Decl::VarDecl {
                    name: tc.x,
                    ty: None,
                    val: Expr::Literal {
                        val: Value::Int { val: 0 },
                    },
                }],
            )
            .await
            .unwrap();

        // Transaction on `s1`: `x` = `x` + 1; `do` `s2.bump`
        let stmts = vec![
            ActionStmt::Assign {
                name: tc.x,
                expr: Expr::Binop {
                    op: crate::ast::BinOp::Add,
                    expr1: Box::new(Expr::Variable { name: tc.x }),
                    expr2: Box::new(Expr::Literal {
                        val: Value::Int { val: 1 },
                    }),
                },
            },
            ActionStmt::Do(Expr::MemberAccess {
                service_name: tc.s2,
                member_name: tc.bump,
            }),
        ];
        tc.node.execute_action(tc.s1, &stmts).await.unwrap();

        // Both services' writes committed
        assert_eq!(
            tc.node.lookup(tc.x, tc.s1, None).await.unwrap(),
            Value::Int { val: 1 }
        );
        assert_eq!(
            tc.node.lookup(tc.w, tc.s2, None).await.unwrap(),
            Value::Int { val: 15 }
        );
        // Locks released on both services
        tc.node.with(|m| {
            assert!(matches!(
                m.services
                    .get(&tc.s1)
                    .unwrap()
                    .vars
                    .get(&tc.x)
                    .unwrap()
                    .lock,
                crate::runtime::txn::VarLock::Unlocked
            ));
            assert!(matches!(
                m.services
                    .get(&tc.s2)
                    .unwrap()
                    .vars
                    .get(&tc.w)
                    .unwrap()
                    .lock,
                crate::runtime::txn::VarLock::Unlocked
            ));
        });
    }

    #[tokio::test]
    async fn test_wait_die_younger_dies_at_acquire() {
        // Wait-die: a younger transaction contending for a lock held by
        // an older transaction dies (abort) rather than acquiring it
        let mut tc = TestContext::new();
        tc.node
            .create_service(
                tc.s1,
                vec![Decl::VarDecl {
                    name: tc.x,
                    ty: None,
                    val: Expr::Literal {
                        val: Value::Int { val: 0 },
                    },
                }],
            )
            .await
            .unwrap();
        let older = crate::runtime::txn::TxnId {
            timestamp: 1,
            node_id: 1,
            iteration: 0,
        };
        let younger = crate::runtime::txn::TxnId {
            timestamp: u128::MAX,
            node_id: 1,
            iteration: 0,
        };
        tc.node.with(|m| {
            m.services
                .get_mut(&tc.s1)
                .unwrap()
                .vars
                .get_mut(&tc.x)
                .unwrap()
                .lock = crate::runtime::txn::VarLock::WriteLocked(older);
            let result = m.acquire_write_lock(tc.s1, tc.x, &younger, false);
            assert!(matches!(result, Err(EvalError::WaitDieAbort(_))));
        });
    }

    #[tokio::test]
    async fn test_wait_die_older_takes_wait_path() {
        // Wait-die: an older transaction contending for a lock held by
        // a younger transaction takes the wait path, surfaced as
        // `WaitOn` carrying the contended `WaitKey` so the owner
        // can park the request
        let mut tc = TestContext::new();
        tc.node
            .create_service(
                tc.s1,
                vec![Decl::VarDecl {
                    name: tc.x,
                    ty: None,
                    val: Expr::Literal {
                        val: Value::Int { val: 0 },
                    },
                }],
            )
            .await
            .unwrap();
        let younger = crate::runtime::txn::TxnId {
            timestamp: u128::MAX,
            node_id: 1,
            iteration: 0,
        };
        let older = crate::runtime::txn::TxnId {
            timestamp: 1,
            node_id: 1,
            iteration: 0,
        };
        tc.node.with(|m| {
            m.services
                .get_mut(&tc.s1)
                .unwrap()
                .vars
                .get_mut(&tc.x)
                .unwrap()
                .lock = crate::runtime::txn::VarLock::WriteLocked(younger);
            let result = m.acquire_write_lock(tc.s1, tc.x, &older, false);
            assert!(matches!(result, Err(EvalError::WaitOn(_))));
        });
    }

    #[tokio::test]
    async fn test_wait_die_action_dies_and_retries() {
        let mut tc = TestContext::new();
        tc.node
            .create_service(
                tc.s1,
                vec![Decl::VarDecl {
                    name: tc.x,
                    ty: None,
                    val: Expr::Literal {
                        val: Value::Int { val: 0 },
                    },
                }],
            )
            .await
            .unwrap();
        let older = crate::runtime::txn::TxnId {
            timestamp: 1,
            node_id: 1,
            iteration: 0,
        };
        tc.node.with(|m| {
            m.services
                .get_mut(&tc.s1)
                .unwrap()
                .vars
                .get_mut(&tc.x)
                .unwrap()
                .lock = crate::runtime::txn::VarLock::WriteLocked(older);
        });
        let stmts = vec![ActionStmt::Assign {
            name: tc.x,
            expr: Expr::Binop {
                op: crate::ast::BinOp::Add,
                expr1: Box::new(Expr::Variable { name: tc.x }),
                expr2: Box::new(Expr::Literal {
                    val: Value::Int { val: 1 },
                }),
            },
        }];
        let result = tc.node.execute_action(tc.s1, &stmts).await;
        assert!(matches!(result, Err(EvalError::WaitDieAbort(_))));
        assert!(tc.node.with(|m| matches!(
            m.services
                .get(&tc.s1)
                .unwrap()
                .vars
                .get(&tc.x)
                .unwrap()
                .lock,
            crate::runtime::txn::VarLock::WriteLocked(_)
        )));
    }

    /// The retry loop must pause between attempts, and for as long as the
    /// outcome calls for: a die re-runs after `WAIT_DIE_RETRY_BACKOFF_MS`, a
    /// wait after the longer `WAIT_ON_RETRY_BACKOFF_MS`.
    ///
    /// The upper bound on the die run is what catches wiring one backoff to
    /// both outcomes: it would either make the die as slow as a wait or the
    /// wait as quick as a die (and the wait bound catches the latter).
    ///
    /// Runs on paused Tokio time, so the measured durations are exactly the
    /// backoffs slept and scheduler delays on a loaded machine cannot push
    /// the die run past its upper bound.
    #[tokio::test(start_paused = true)]
    async fn test_wait_die_retries_are_paced() {
        async fn run_against_holder(timestamp: u128) -> Duration {
            let mut tc = manager_with_x().await;
            let holder = crate::runtime::txn::TxnId {
                timestamp,
                node_id: tc.node.with(|m| m.node_id),
                iteration: 0,
            };
            let (service, var) = (tc.foo, tc.x);
            tc.node.with(|m| {
                m.services
                    .get_mut(&service)
                    .unwrap()
                    .vars
                    .get_mut(&var)
                    .unwrap()
                    .lock = crate::runtime::txn::VarLock::WriteLocked(holder);
            });
            let stmts = vec![ActionStmt::Assign {
                name: tc.x,
                expr: Expr::Variable { name: tc.x },
            }];
            let started = tokio::time::Instant::now();
            let err = tc
                .node
                .execute_action(tc.foo, &stmts)
                .await
                .expect_err("`x` is held for the whole run");
            assert!(matches!(err, EvalError::WaitDieAbort(_)), "got {err:?}");
            started.elapsed()
        }
        let retries = u64::from(MAX_WAIT_DIE_RETRIES);

        // Holder is older: every attempt dies.
        let die = run_against_holder(1).await;
        let die_min = Duration::from_millis(WAIT_DIE_RETRY_BACKOFF_MS * retries);
        let wait_min = Duration::from_millis(WAIT_ON_RETRY_BACKOFF_MS * retries);
        assert!(
            die >= die_min,
            "a die must pause before each retry: {die:?}"
        );
        assert!(
            die < wait_min,
            "a die must use the short backoff, not the wait's: {die:?}"
        );

        // Holder is younger: every attempt is told to wait.
        let wait = run_against_holder(u128::MAX).await;
        assert!(
            wait >= wait_min,
            "a wait must use the long backoff before each retry: {wait:?}"
        );
    }

    /// A wait-die abort raised on a participant must still be a wait-die abort
    /// once it has crossed the wire.
    ///
    /// Errors travel as `Display` text, and `execute_action_with_txn` retries
    /// `WaitDieAbort` and nothing else, so flattening the reply to
    /// `LocalDispatchFailed` would turn ordinary lock contention into a
    /// terminal failure. This walks the round trip: the participant's error,
    /// serialized the way the reply does it, then rebuilt on the originator.
    #[tokio::test]
    async fn test_remote_wait_die_survives_the_round_trip() {
        let mut tc = manager_with_x().await;

        // An older transaction holds `x` exclusively.
        let older = TxnId {
            timestamp: 1,
            node_id: 1,
            iteration: 0,
        };
        tc.node.with(|m| {
            m.services
                .get_mut(&tc.foo)
                .unwrap()
                .vars
                .get_mut(&tc.x)
                .unwrap()
                .lock = crate::runtime::txn::VarLock::WriteLocked(older);
        });

        // A younger transaction reads it as a participant would: wait-die says die.
        let younger = tc.node.with(|m| TxnId::new(m.node_id));
        let err = tc
            .node
            .remote_read_participant(tc.foo, tc.x, younger)
            .await
            .expect_err("a younger transaction must die against an older holder");
        assert!(matches!(err, EvalError::WaitDieAbort(_)));

        // This is exactly what the reply carries and what the originator gets.
        let on_the_wire = err.to_string();
        let rebuilt = Manager::remote_error(on_the_wire);
        assert!(
            matches!(rebuilt, EvalError::WaitDieAbort(_)),
            "the originator must see a retryable wait-die abort, not a terminal dispatch failure"
        );
    }

    /// A wait-die abort must read the same after any number of hops.
    ///
    /// `Display` writes `WAIT_DIE_DISPLAY_PREFIX`, and the reply carries that
    /// text, so rebuilding the variant from the whole reply stores the prefix
    /// inside the payload and prints it twice. Every further hop -- a retry
    /// exhausted on the originator, or a node in the middle forwarding the
    /// failure on -- adds another copy, so the message a `@test` reports grows
    /// a prefix per node it passed through.
    #[tokio::test]
    async fn test_remote_wait_die_prefix_is_not_repeated_per_hop() {
        let original = EvalError::WaitDieAbort("transaction died contending for 'x'".to_string());
        let expected = original.to_string();

        let mut text = expected.clone();
        for hop in 1..=3 {
            text = Manager::remote_error(text).to_string();
            assert_eq!(
                text, expected,
                "after {hop} hop(s) the message must still read as one wait-die abort"
            );
        }
    }

    /// A remote failure that merely mentions wait-die must stay a failure.
    ///
    /// The reply carries `Display` text, so the prefix `WaitDieAbort` writes is
    /// the only thing that marks a lock conflict. Error messages quote user
    /// input -- an assertion carries its own source text, so a program that
    /// compares against the phrase produces one -- and accepting the phrase
    /// anywhere would send `execute_action_with_txn` through the whole wait-die
    /// retry budget and then report a lock conflict that never happened,
    /// instead of the assertion that actually failed.
    #[tokio::test]
    async fn test_remote_error_matches_the_wait_die_prefix_not_the_phrase() {
        let mut tc = TestContext::new();

        // `assert` carries the source text of its condition, so this is the
        // message a real program produces, not a hand-built string.
        let stmt = ActionStmt::Assert(
            Expr::Literal {
                val: Value::Bool { val: false },
            },
            "note == \"Wait-die abort: seen in the log\"".to_string(),
        );
        let on_the_wire = match tc.node.execute_action(tc.foo, &[stmt]).await {
            Err(e) => e.to_string(),
            Ok(_) => panic!("a false assertion must fail"),
        };
        assert!(
            on_the_wire.contains("Wait-die abort"),
            "this test is only meaningful if the message mentions the phrase, got: {on_the_wire}"
        );
        assert!(
            matches!(
                Manager::remote_error(on_the_wire),
                EvalError::LocalDispatchFailed(_)
            ),
            "a failure that only quotes the phrase must stay terminal, not become retryable"
        );
    }

    #[tokio::test]
    async fn test_wait_die_participant_preserves_partial_txn() {
        // Wait-die: a participant action that conflicts mid-execution
        // parks by preserving its partial transaction (locks already
        // taken stay held) in `txns`, so a later re-dispatch
        // can resume rather than restart
        let mut tc = TestContext::new();
        tc.node
            .create_service(
                tc.s1,
                vec![
                    Decl::VarDecl {
                        name: tc.y,
                        ty: None,
                        val: Expr::Literal {
                            val: Value::Int { val: 0 },
                        },
                    },
                    Decl::VarDecl {
                        name: tc.x,
                        ty: None,
                        val: Expr::Literal {
                            val: Value::Int { val: 0 },
                        },
                    },
                ],
            )
            .await
            .unwrap();
        // A younger transaction holds a write lock on `x`
        let younger = crate::runtime::txn::TxnId {
            timestamp: u128::MAX,
            node_id: 1,
            iteration: 0,
        };
        let (service, var) = (tc.s1, tc.x);
        tc.node.with(|m| {
            m.services
                .get_mut(&service)
                .unwrap()
                .vars
                .get_mut(&var)
                .unwrap()
                .lock = crate::runtime::txn::VarLock::WriteLocked(younger);
        });
        let older = crate::runtime::txn::TxnId {
            timestamp: 1,
            node_id: 1,
            iteration: 0,
        };
        // Older transaction: write `y` (acquires `y`), then touch `x`
        // (conflict, waits)
        let stmts = vec![
            ActionStmt::Assign {
                name: tc.y,
                expr: Expr::Literal {
                    val: Value::Int { val: 5 },
                },
            },
            ActionStmt::Assign {
                name: tc.x,
                expr: Expr::Binop {
                    op: crate::ast::BinOp::Add,
                    expr1: Box::new(Expr::Variable { name: tc.x }),
                    expr2: Box::new(Expr::Literal {
                        val: Value::Int { val: 1 },
                    }),
                },
            },
        ];
        let result = tc
            .node
            .execute_action_participant(tc.s1, &stmts, &[], older.clone())
            .await;
        // Parked: returns `WaitOn`, and the partial transaction is preserved
        assert!(matches!(result, Err(EvalError::WaitOn(_))));
        assert!(tc.node.with(|m| m.txns.contains_key(&older)));
        // The lock it already took on `y` is still held (not released on park)
        assert!(matches!(
            tc.node
                .with(|m| m.services[&tc.s1].vars[&tc.y].lock.clone()),
            crate::runtime::txn::VarLock::WriteLocked(_)
        ));
    }

    #[tokio::test]
    async fn test_wait_queue_oldest_first_and_purge() {
        // Wait-die: parked requests on a variable are served oldest-first
        // when the lock frees, and a transaction's waiters are purged
        // when it aborts
        let mut tc = TestContext::new();
        tc.node
            .create_service(
                tc.s1,
                vec![Decl::VarDecl {
                    name: tc.x,
                    ty: None,
                    val: Expr::Literal {
                        val: Value::Int { val: 0 },
                    },
                }],
            )
            .await
            .unwrap();
        let make = |rid: u64, tid: crate::runtime::txn::TxnId| ParkedRequest::Action {
            request_id: rid,
            reply_to: String::new(),
            service: tc.s1,
            stmts: vec![],
            env: vec![],
            tid,
        };
        let old = crate::runtime::txn::TxnId {
            timestamp: 1,
            node_id: 1,
            iteration: 0,
        };
        let mid = crate::runtime::txn::TxnId {
            timestamp: 5,
            node_id: 1,
            iteration: 0,
        };
        tc.node
            .with(|m| m.park_request(tc.s1, tc.x, make(1, mid.clone())));
        tc.node
            .with(|m| m.park_request(tc.s1, tc.x, make(2, old.clone())));
        // Freeing `x` yields the oldest waiter first; the other stays parked
        let mut freed = std::collections::HashSet::new();
        freed.insert(WaitKey::Member(
            tc.node.with(|m| m.service_net_id_for_name(tc.s1)),
            tc.x,
        ));
        let ready = tc.node.with(|m| m.take_ready_waiters(&freed));
        assert_eq!(ready.len(), 1);
        assert!(ready[0].tid() == &old);
        // The remaining `mid` waiter is purged when its transaction aborts
        let removed = tc.node.with(|m| m.purge_parked_txn(&mid));
        assert_eq!(removed.len(), 1);
        assert!(tc.node.with(|m| m.wait_queue.is_empty()));
    }

    #[tokio::test]
    async fn test_wait_die_parked_request_resumes_after_release() {
        // Wait-die end to end (single node, no network): an older
        // transaction parks on a variable held by a younger one; when
        // the younger aborts and frees the lock, the parked request is
        // taken oldest-first and its re-run resumes from the preserved
        // transaction and now succeeds
        let mut tc = TestContext::new();
        tc.node
            .create_service(
                tc.s1,
                vec![Decl::VarDecl {
                    name: tc.x,
                    ty: None,
                    val: Expr::Literal {
                        val: Value::Int { val: 0 },
                    },
                }],
            )
            .await
            .unwrap();

        // A younger transaction holds a write lock on `x`, prepared in `txns`
        let younger = crate::runtime::txn::TxnId {
            timestamp: u128::MAX,
            node_id: 1,
            iteration: 0,
        };
        let (service, var) = (tc.s1, tc.x);
        tc.node.with(|m| {
            m.services
                .get_mut(&service)
                .unwrap()
                .vars
                .get_mut(&var)
                .unwrap()
                .lock = crate::runtime::txn::VarLock::WriteLocked(younger.clone());
        });
        let mut younger_txn = crate::runtime::txn::Transaction::new(younger.clone());
        younger_txn
            .locked
            .insert((tc.node.with(|m| m.service_net_id_for_name(tc.s1)), tc.x));
        tc.node
            .with(|m| m.txns.insert(younger.clone(), TxnEntry::new(younger_txn)));

        let older = crate::runtime::txn::TxnId {
            timestamp: 1,
            node_id: 1,
            iteration: 0,
        };
        // Older transaction: `x` = `x` + 1 conflicts -> `WaitOn` -> park it
        let stmts = vec![ActionStmt::Assign {
            name: tc.x,
            expr: Expr::Binop {
                op: crate::ast::BinOp::Add,
                expr1: Box::new(Expr::Variable { name: tc.x }),
                expr2: Box::new(Expr::Literal {
                    val: Value::Int { val: 1 },
                }),
            },
        }];
        let r1 = tc
            .node
            .execute_action_participant(tc.s1, &stmts, &[], older.clone())
            .await;
        assert!(matches!(r1, Err(EvalError::WaitOn(_))));
        tc.node.with(|m| {
            m.park_request(
                tc.s1,
                tc.x,
                ParkedRequest::Action {
                    request_id: 1,
                    reply_to: String::new(),
                    service: tc.s1,
                    stmts: stmts.clone(),
                    env: vec![],
                    tid: older.clone(),
                },
            )
        });

        // The younger holder aborts, freeing `x`. The released keys reach the
        // caller through `take_freed_awaiting_wake`
        tc.node.abort_participant(&younger).await;
        let freed = tc.node.with(|m| m.take_freed_awaiting_wake());
        assert!(matches!(
            tc.node
                .with(|m| m.services[&tc.s1].vars[&tc.x].lock.clone()),
            crate::runtime::txn::VarLock::Unlocked
        ));

        // Wake: take the oldest waiter and re-run it; it should now succeed
        let ready = tc.node.with(|m| m.take_ready_waiters(&freed));
        assert_eq!(ready.len(), 1);
        if let ParkedRequest::Action {
            service,
            stmts,
            env,
            tid,
            ..
        } = &ready[0]
        {
            let r2 = tc
                .node
                .execute_action_participant(*service, stmts, env, tid.clone())
                .await;
            assert!(r2.is_ok());
        } else {
            panic!("expected an Action waiter");
        }

        // The older transaction now holds `x`'s write lock and is prepared
        assert!(matches!(
            tc.node
                .with(|m| m.services[&tc.s1].vars[&tc.x].lock.clone()),
            crate::runtime::txn::VarLock::WriteLocked(_)
        ));
        assert!(tc.node.with(|m| m.txns.contains_key(&older)));
    }
    #[tokio::test]
    async fn test_create_service_uses_single_transaction() {
        let mut tc = TestContext::new();
        let decls = vec![
            Decl::VarDecl {
                name: tc.x,
                ty: None,
                val: Expr::Literal {
                    val: Value::Int { val: 1 },
                },
            },
            Decl::VarDecl {
                name: tc.y,
                ty: None,
                val: Expr::Literal {
                    val: Value::Int { val: 2 },
                },
            },
            Decl::DefDecl {
                name: tc.f,
                ty: None,
                val: Expr::Binop {
                    op: crate::ast::BinOp::Add,
                    expr1: Box::new(Expr::Variable { name: tc.x }),
                    expr2: Box::new(Expr::Variable { name: tc.y }),
                },
                is_pub: true,
            },
        ];
        tc.node.create_service(tc.foo, decls).await.unwrap();

        tc.node.with(|m| {
            let foo = m.services.get(&tc.foo).unwrap();
            let tid = foo.vars.get(&tc.x).unwrap().latest_write_txn.clone();
            assert!(
                tid.is_some(),
                "init writes must record a writer txn from create_service"
            );
            // every var/def initialized by the same transaction
            assert_eq!(foo.vars.get(&tc.y).unwrap().latest_write_txn, tid);
            assert_eq!(foo.vars.get(&tc.f).unwrap().latest_write_txn, tid);
        });
    }

    #[tokio::test]
    async fn test_create_service_rolls_back_on_partial_failure() {
        let mut tc = TestContext::new();
        let decls = vec![
            Decl::VarDecl {
                name: tc.x,
                ty: None,
                val: Expr::Literal {
                    val: Value::Int { val: 1 },
                },
            },
            // adding a bool and number should be a type error
            Decl::VarDecl {
                name: tc.y,
                ty: None,
                val: Expr::Binop {
                    op: crate::ast::BinOp::Add,
                    expr1: Box::new(Expr::Literal {
                        val: Value::Bool { val: true },
                    }),
                    expr2: Box::new(Expr::Literal {
                        val: Value::Int { val: 1 },
                    }),
                },
            },
        ];
        let result = tc.node.create_service(tc.foo, decls).await;
        assert!(result.is_err());
        tc.node.with(|m| {
            assert!(m.services.is_empty(), "no services should've been created");
            assert!(
                !m.unified_ast.iter().any(|s| {
                    if let Stmt::Service { name, .. } = s {
                        *name == tc.foo
                    } else {
                        false
                    }
                }),
                "phantom service must not remain in unified_ast after rollback"
            );
        });
    }

    // full disclosure: I'm not sure how to test that create_service actually occurs under a single transaction
    // in the sense that a lock is truly acquired, so I had Claude write a test for me
    #[tokio::test]
    async fn test_create_service_read_conflicts_under_one_txn() {
        let mut tc = TestContext::new();
        tc.node
            .create_service(
                tc.s1,
                vec![Decl::VarDecl {
                    name: tc.x,
                    ty: None,
                    val: Expr::Literal {
                        val: Value::Int { val: 7 },
                    },
                }],
            )
            .await
            .unwrap();

        // Simulate another in-flight transaction holding a write lock on s1.x.
        // #98: use an explicit low timestamp so this transaction is
        // deterministically older than s2's internally-generated one. s2 must
        // be the younger party that dies under wait-die; relying on the wall
        // clock made that ordering non-deterministic.
        let ext = tc.node.with(|m| {
            let ext = crate::runtime::txn::TxnId {
                timestamp: 1,
                node_id: m.node_id,
                iteration: 0,
            };
            assert!(m
                .services
                .get_mut(&tc.s1)
                .unwrap()
                .vars
                .get_mut(&tc.x)
                .unwrap()
                .lock
                .try_write(&ext));
            ext
        });

        // s2's init reads s1.x; under a real transaction this must fail to read-lock.
        // since s2 is younger, it should die instead of waiting
        let result = tc
            .node
            .create_service(
                tc.s2,
                vec![Decl::DefDecl {
                    name: tc.f,
                    ty: None,
                    val: Expr::MemberAccess {
                        service_name: tc.s1,
                        member_name: tc.x,
                    },
                    is_pub: true,
                }],
            )
            .await;

        assert!(
            matches!(result, Err(EvalError::WaitDieAbort(_))),
            "init read must respect the lock"
        );
        tc.node.with(|m| {
            assert!(!m.services.contains_key(&tc.s2), "failed init rolls back");
            // the foreign lock is untouched
            assert!(matches!(
                m.services.get(&tc.s1).unwrap().vars.get(&tc.x).unwrap().lock,
                crate::runtime::txn::VarLock::WriteLocked(ref t) if *t == ext
            ));
        });
    }

    #[tokio::test]
    async fn test_service_lock_blocks_member_read_and_write() {
        let mut tc = TestContext::new();
        tc.node
            .create_service(
                tc.s1,
                vec![Decl::VarDecl {
                    name: tc.x,
                    ty: None,
                    val: Expr::Literal {
                        val: Value::Int { val: 42 },
                    },
                }],
            )
            .await
            .unwrap();

        let older = TxnId {
            timestamp: 1,
            node_id: 1,
            iteration: 0,
        };
        let younger = TxnId {
            timestamp: 100,
            node_id: 1,
            iteration: 0,
        };

        tc.node.with(|m| {
            // Acquire service lock under older transaction
            assert!(m.acquire_service_lock(tc.s1, &older).is_ok());

            // Younger transaction trying to read member should die
            let res_read = m.acquire_read_lock(tc.s1, tc.x, &younger);
            assert!(matches!(res_read, Err(EvalError::WaitDieAbort(_))));

            // Younger transaction trying to write member should die
            let res_write = m.acquire_write_lock(tc.s1, tc.x, &younger, false);
            assert!(matches!(res_write, Err(EvalError::WaitDieAbort(_))));
        });
    }

    #[tokio::test]
    async fn test_member_lock_blocks_service_lock() {
        let mut tc = TestContext::new();
        tc.node
            .create_service(
                tc.s1,
                vec![Decl::VarDecl {
                    name: tc.x,
                    ty: None,
                    val: Expr::Literal {
                        val: Value::Int { val: 42 },
                    },
                }],
            )
            .await
            .unwrap();

        let older = TxnId {
            timestamp: 1,
            node_id: 1,
            iteration: 0,
        };
        let younger = TxnId {
            timestamp: 100,
            node_id: 1,
            iteration: 0,
        };

        tc.node.with(|m| {
            // Acquire member write lock under older transaction
            assert!(m.acquire_write_lock(tc.s1, tc.x, &older, false).is_ok());

            // Younger transaction trying to acquire service lock should die
            let res_svc = m.acquire_service_lock(tc.s1, &younger);
            assert!(matches!(res_svc, Err(EvalError::WaitDieAbort(_))));

            // Older transaction should be able to acquire service lock on its own service
            assert!(m.acquire_service_lock(tc.s1, &older).is_ok());
        });
    }

    #[tokio::test]
    async fn test_handle_lock_request_eager_release_on_wait() {
        let mut tc = TestContext::new();
        tc.node
            .create_service(
                tc.s1,
                vec![
                    Decl::VarDecl {
                        name: tc.x,
                        ty: None,
                        val: Expr::Literal {
                            val: Value::Int { val: 1 },
                        },
                    },
                    Decl::VarDecl {
                        name: tc.y,
                        ty: None,
                        val: Expr::Literal {
                            val: Value::Int { val: 2 },
                        },
                    },
                ],
            )
            .await
            .unwrap();

        let younger = TxnId {
            timestamp: 100,
            node_id: 1,
            iteration: 0,
        };
        let older = TxnId {
            timestamp: 1,
            node_id: 1,
            iteration: 0,
        };

        // Younger transaction locks member x
        assert!(tc
            .node
            .with(|m| m.acquire_write_lock(tc.s1, tc.x, &younger, false))
            .is_ok());

        // Older transaction requests LockGroup covering y and x
        let mut writes = HashSet::new();
        writes.insert(tc.node.with(|m| m.interner.get(tc.y).to_string()));
        writes.insert(tc.node.with(|m| m.interner.get(tc.x).to_string()));
        let lg = LockGroup {
            service_level_lock: false,
            reads: HashSet::new(),
            writes,
        };
        let mut services = HashMap::new();
        services.insert(tc.node.with(|m| m.interner.get(tc.s1).to_string()), lg);

        // Seed the older transaction in `txns` with a dummy
        // participant address to verify that earlier work is preserved
        let mut pre_txn = crate::runtime::txn::Transaction::new(older.clone());
        pre_txn
            .participants
            .insert(crate::net::types::Address("remote:1234".to_string()));
        tc.node
            .with(|m| m.txns.insert(older.clone(), TxnEntry::new(pre_txn)));

        // `handle_lock_request` yields `WaitOn`
        let res = tc.node.handle_lock_request(older.clone(), services).await;
        assert!(matches!(res, Err(EvalError::WaitOn(_))));

        // Assert all-or-nothing: lock on `y` was released upon `WaitOn`
        let y_lock = tc
            .node
            .with(|m| m.services[&tc.s1].vars[&tc.y].lock.clone());
        assert!(matches!(y_lock, crate::runtime::txn::VarLock::Unlocked));

        // Local contention occurs before remote acquisition. Preserve participants
        // from earlier operations instead of aborting their buffered work.
        let participants = tc.node.with(|m| m.txn(&older).participants.clone());
        assert_eq!(participants, HashSet::from([Address::new("remote:1234")]));
    }

    /// Verify that handle_lock_request rejects requests with invalid identifiers before interning
    #[tokio::test]
    async fn test_handle_lock_request_invalid_identifier_rejected() {
        let mut node = TestNode::from_manager(Manager::new(Interner::new()));

        let txn_id = TxnId::new(1);
        let mut services = HashMap::new();
        services.insert(
            "bad-service-name!".to_string(),
            LockGroup {
                service_level_lock: false,
                reads: HashSet::new(),
                writes: HashSet::new(),
            },
        );

        let res = node.handle_lock_request(txn_id, services).await;
        assert!(res.is_err());
        assert!(matches!(res, Err(EvalError::RuntimeError(_))));
    }

    /// `x = x + 1`
    fn incr_x(tc: &TestContext) -> ActionStmt {
        ActionStmt::Assign {
            name: tc.x,
            expr: Expr::Binop {
                op: crate::ast::BinOp::Add,
                expr1: Box::new(Expr::Variable { name: tc.x }),
                expr2: Box::new(Expr::Literal {
                    val: Value::Int { val: 1 },
                }),
            },
        }
    }

    /// A read of `foo.member` by some transaction, as it sits on the wait queue
    fn parked_lookup(tc: &mut TestContext, member: Symbol) -> ParkedRequest {
        let service = tc.foo;
        tc.node.with(|m| ParkedRequest::Lookup {
            request_id: 1,
            reply_to: String::new(),
            service,
            member,
            tid: TxnId::new(m.node_id),
        })
    }

    /// The freed-key queue holds only keys something is actually parked on.
    ///
    /// A key nothing waits on has nothing to wake, and the queue stays small
    /// on a node that never parks anything, though the runtime loop drains it
    /// after every event.
    #[tokio::test]
    async fn test_freed_keys_are_queued_only_when_something_is_parked_on_them() {
        let mut tc = manager_with_x().await;
        let key = WaitKey::Member(tc.node.with(|m| m.service_net_id_for_name(tc.foo)), tc.x);

        // Locks `x`, then fails terminally, so `x` is released.
        let stmts = vec![
            incr_x(&tc),
            ActionStmt::Assert(
                Expr::Literal {
                    val: Value::Bool { val: false },
                },
                "always fails".to_string(),
            ),
        ];
        let tid = TxnId::new(tc.node.with(|m| m.node_id));
        tc.node
            .execute_action_participant(tc.foo, &stmts, &[], tid)
            .await
            .expect_err("the assertion fails the action");
        assert!(
            tc.node.with(|m| m.take_freed_awaiting_wake()).is_empty(),
            "nothing is parked on `x`, so its release must not be queued"
        );

        // With a waiter, the same failure queues exactly that key.
        let parked = {
            let x = tc.x;
            parked_lookup(&mut tc, x)
        };
        tc.node.with(|m| m.park_request_key(key.clone(), parked));
        let tid = TxnId::new(tc.node.with(|m| m.node_id));
        tc.node
            .execute_action_participant(tc.foo, &stmts, &[], tid)
            .await
            .expect_err("the assertion fails the action");
        assert_eq!(
            tc.node.with(|m| m.take_freed_awaiting_wake()),
            HashSet::from([key]),
            "a request is parked on `x`, so its release must be queued for waking"
        );
    }

    /// A commit reports its freed keys through the deferred queue, like every
    /// other release, and each key is delivered once.
    ///
    /// Two deliveries of one key would wake two waiters: the second wake fires
    /// while the first waiter is holding the lock it was just handed, and
    /// wait-die kills the second rather than leaving it parked.
    #[tokio::test]
    async fn test_commit_reports_its_freed_keys_once() {
        let mut tc = manager_with_x().await;
        let key = WaitKey::Member(tc.node.with(|m| m.service_net_id_for_name(tc.foo)), tc.x);

        // A prepared participant transaction holding the write lock on `x`.
        let holder = TxnId::new(tc.node.with(|m| m.node_id));
        tc.node
            .execute_action_participant(tc.foo, &[incr_x(&tc)], &[], holder.clone())
            .await
            .unwrap();

        // Two waiters parked behind it, oldest first.
        let node_id = tc.node.with(|m| m.node_id);
        let parked_action = |timestamp| ParkedRequest::Action {
            request_id: 1,
            reply_to: String::new(),
            service: tc.foo,
            stmts: vec![incr_x(&tc)],
            env: vec![],
            tid: TxnId {
                timestamp,
                node_id,
                iteration: 0,
            },
        };
        let (first, second) = (parked_action(1), parked_action(2));
        let first_tid = first.tid().clone();
        tc.node.with(|m| m.park_request_key(key.clone(), first));
        tc.node.with(|m| m.park_request_key(key.clone(), second));

        // A request boundary commits, then wakes what the queue reports.
        let clock = HashMap::from([((tc.foo, tc.x), 1)]);
        tc.node.commit_participant(&holder, &clock).await.unwrap();
        let freed = tc.node.with(|m| m.take_freed_awaiting_wake());
        assert!(freed.contains(&key), "the commit released `x`");

        // Waking serves the oldest waiter, which takes the lock.
        let ready = tc.node.with(|m| m.take_ready_waiters(&freed));
        assert_eq!(ready.len(), 1);
        assert_eq!(ready[0].tid(), &first_tid);
        tc.node
            .execute_action_participant(tc.foo, &[incr_x(&tc)], &[], first_tid)
            .await
            .expect("the freed lock is now the first waiter's");
        assert!(
            tc.node.with(|m| m.take_freed_awaiting_wake()).is_empty(),
            "the key was taken once already; a second delivery would wake the \
             younger waiter against the lock the first one now holds"
        );
        assert_eq!(
            tc.node.with(|m| m.wait_queue.get(&key).map(|w| w.len())),
            Some(1),
            "the younger waiter must stay parked until the new holder commits"
        );
    }

    /// A service with two independent vars, `a` and `x`
    async fn manager_with_a_and_x() -> TestContext {
        let mut tc = TestContext::new();
        let a = tc.node.sym("a");
        tc.node
            .create_service(tc.foo, zero_vars(&[a, tc.x]))
            .await
            .unwrap();
        tc
    }

    /// Every lock an originator transaction releases has to be reported for
    /// waking, on the ordinary path as much as the failing one.
    #[tokio::test]
    async fn test_originator_reports_locks_released_on_success() {
        let mut tc = manager_with_x().await;
        let key = WaitKey::Member(tc.node.with(|m| m.service_net_id_for_name(tc.foo)), tc.x);
        let parked = {
            let x = tc.x;
            parked_lookup(&mut tc, x)
        };
        tc.node.with(|m| m.park_request_key(key.clone(), parked));

        tc.node
            .execute_action(tc.foo, &[incr_x(&tc)])
            .await
            .expect("an uncontended write commits");

        assert!(
            tc.node
                .with(|m| m.take_freed_awaiting_wake())
                .contains(&key),
            "the committed transaction released its write lock on `x`, so the \
             request parked on it must be reported for waking"
        );
    }

    /// The same when the originator gives up on a contended lock, releasing
    /// what the attempt had already locked.
    #[tokio::test]
    async fn test_originator_reports_locks_released_when_it_gives_up() {
        let mut tc = manager_with_a_and_x().await;
        let a = tc.node.sym("a");
        let key_a = WaitKey::Member(tc.node.with(|m| m.service_net_id_for_name(tc.foo)), a);

        // A younger transaction holds `x` for the whole run.
        let (service, var) = (tc.foo, tc.x);
        tc.node.with(|m| {
            m.services
                .get_mut(&service)
                .unwrap()
                .vars
                .get_mut(&var)
                .unwrap()
                .lock = crate::runtime::txn::VarLock::WriteLocked(TxnId {
                timestamp: u128::MAX,
                node_id: m.node_id,
                iteration: 0,
            });
        });

        // Someone is parked on `a`, which the transaction locks before it
        // contends on `x`.
        let parked = parked_lookup(&mut tc, a);
        tc.node.with(|m| m.park_request_key(key_a.clone(), parked));

        let stmts = vec![
            ActionStmt::Assign {
                name: a,
                expr: Expr::Literal {
                    val: Value::Int { val: 1 },
                },
            },
            incr_x(&tc),
        ];
        tc.node
            .execute_action(tc.foo, &stmts)
            .await
            .expect_err("`x` is held for the whole run");

        // The runtime loop may already have woken it: the retries back off,
        // and the loop runs meanwhile
        assert!(
            tc.node
                .with(|m| m.take_freed_awaiting_wake().contains(&key_a)
                    || !m.wait_queue.contains_key(&key_a)),
            "the attempt released the lock it had taken on `a`, so the request \
             parked on it must be reported for waking"
        );
    }

    /// A participant run that parks must leave its own writes unbuffered.
    ///
    /// The whole action is re-run from its first statement when the lock
    /// frees, so a write left behind would be read back by the re-run:
    /// `x = x + 1` would be applied twice and commit `2`
    #[tokio::test]
    async fn test_parked_participant_run_rolls_back_what_it_buffered() {
        let mut tc = manager_with_a_and_x().await;
        let a = tc.node.sym("a");
        let sid = tc.node.with(|m| m.service_net_id_for_name(tc.foo));

        // A younger transaction holds `a`, so the older one below waits on it
        let lock_a = |tc: &mut TestContext, lock| {
            let (service, var) = (tc.foo, a);
            tc.node.with(|m| {
                m.services
                    .get_mut(&service)
                    .unwrap()
                    .vars
                    .get_mut(&var)
                    .unwrap()
                    .lock = lock;
            });
        };
        let younger = TxnId {
            timestamp: u128::MAX,
            node_id: tc.node.with(|m| m.node_id),
            iteration: 0,
        };
        lock_a(&mut tc, crate::runtime::txn::VarLock::WriteLocked(younger));
        let older = TxnId {
            timestamp: 1,
            node_id: tc.node.with(|m| m.node_id),
            iteration: 0,
        };
        let stmts = vec![
            incr_x(&tc),
            ActionStmt::Assign {
                name: a,
                expr: Expr::Literal {
                    val: Value::Int { val: 1 },
                },
            },
        ];

        // First attempt: `x` is buffered, then the write to `a` parks
        let parked = tc
            .node
            .execute_action_participant(tc.foo, &stmts, &[], older.clone())
            .await;
        assert!(
            matches!(parked, Err(EvalError::WaitOn(_))),
            "writing `a` must wait, got {parked:?}"
        );
        tc.node.with(|m| {
            let txn = m.txn(&older);
            assert_eq!(txn.written.get(&(sid.clone(), tc.x)), None);
            assert_eq!(txn.read_cache.get(&(sid.clone(), tc.x)), None);
            // The write lock on `x` is kept: it holds this transaction's place
            assert!(matches!(
                m.services[&tc.foo].vars[&tc.x].lock,
                crate::runtime::txn::VarLock::WriteLocked(_)
            ));
        });

        // `a` frees and the parked action is re-run from the top
        lock_a(&mut tc, crate::runtime::txn::VarLock::Unlocked);
        tc.node
            .execute_action_participant(tc.foo, &stmts, &[], older.clone())
            .await
            .expect("with `a` free the action completes");
        assert_eq!(
            tc.node
                .with(|m| m.txn(&older).written[&(sid, tc.x)].clone()),
            BufferedWrite::Set(Value::Int { val: 1 }),
            "2 means the re-run read the value the parked attempt buffered"
        );
    }

    /// A second action composed onto the same participant under one
    /// transaction id must keep what the first one wrote, which is why a
    /// parked run restores its buffers rather than clearing them
    #[tokio::test]
    async fn test_second_action_under_one_txn_keeps_the_first_write() {
        let mut tc = manager_with_a_and_x().await;
        let a = tc.node.sym("a");
        let (sid, tid) = tc
            .node
            .with(|m| (m.service_net_id_for_name(tc.foo), TxnId::new(m.node_id)));

        tc.node
            .execute_action_participant(
                tc.foo,
                &[ActionStmt::Assign {
                    name: a,
                    expr: Expr::Literal {
                        val: Value::Int { val: 7 },
                    },
                }],
                &[],
                tid.clone(),
            )
            .await
            .unwrap();
        tc.node
            .execute_action_participant(tc.foo, &[incr_x(&tc)], &[], tid.clone())
            .await
            .unwrap();

        tc.node.with(|m| {
            let written = &m.txn(&tid).written;
            assert_eq!(
                written[&(sid.clone(), a)],
                BufferedWrite::Set(Value::Int { val: 7 })
            );
            assert_eq!(
                written[&(sid, tc.x)],
                BufferedWrite::Set(Value::Int { val: 1 })
            );
        });
    }

    #[tokio::test]
    async fn shrinking_sources_removes_old_source_and_listener() {
        let mut node = TestNode::new(
            "service s {
                var x = 1;
                var y = 2;
                pub def a = x + y;
                pub def b = a + 1;
            }",
        )
        .await;
        let [s, x, y, a, b] = node.syms(["s", "x", "y", "a", "b"]);
        let listener = node.with(|manager| {
            let original = HashSet::from([(s, x), (s, y)]);
            assert_eq!(
                manager.services[&s].vars[&a].sources.as_ref(),
                Some(&original)
            );
            assert_eq!(
                manager.services[&s].vars[&b].sources.as_ref(),
                Some(&original)
            );
            let listener = (manager.services[&s].id.clone(), a);
            assert!(manager.services[&s].listeners[&y].contains(&listener));
            listener
        });

        let ast = node
            .with(|m| parse_string("update s { pub def a = x; }", &mut m.interner))
            .unwrap();
        node.poll_update(CodeUpdate::new(ast)).await.unwrap();

        node.with(|manager| {
            let expected = HashSet::from([(s, x)]);
            assert_eq!(
                manager.services[&s].vars[&b].sources.as_ref(),
                Some(&expected)
            );
            assert_eq!(
                manager.services[&s].vars[&a].sources.as_ref(),
                Some(&expected)
            );
            assert!(manager.services[&s].listeners[&x].contains(&listener));
            assert!(!manager.services[&s]
                .listeners
                .get(&y)
                .is_some_and(|listeners| listeners.contains(&listener)));
            assert_eq!(manager.services[&s].vars[&a].value, Value::Int { val: 1 });
            assert_eq!(manager.services[&s].vars[&b].value, Value::Int { val: 2 });
        });

        node.execute_action(s, &[set_int(y, 20)]).await.unwrap();
        node.with(|manager| {
            assert_eq!(manager.services[&s].vars[&a].value, Value::Int { val: 1 });
            assert!(manager.services[&s].vars[&a].vector_clock.is_empty());
            assert_eq!(manager.services[&s].vars[&b].value, Value::Int { val: 2 });
            assert!(manager.services[&s].vars[&b].vector_clock.is_empty());
        });

        node.execute_action(s, &[set_int(x, 7)]).await.unwrap();
        let clock = HashMap::from([((s, x), 1)]);
        node.with(|manager| {
            assert_eq!(manager.services[&s].vars[&a].value, Value::Int { val: 7 });
            assert_eq!(manager.services[&s].vars[&a].vector_clock, clock);
            assert_eq!(manager.services[&s].vars[&b].value, Value::Int { val: 8 });
            assert_eq!(manager.services[&s].vars[&b].vector_clock, clock);
        });
    }

    /// PR 2 evidence: dependency analysis covers closures, `fold` (2-arg and
    /// curried reducers reading local/remote members, plus identity), `map`
    /// predicates/bodies, and record/tuple/field accesses; propagation evaluates
    /// synchronously from the selected paired inputs with the right value and
    /// clock, sending no lookup RPC and acquiring no transaction lock.
    #[tokio::test]
    async fn propagation_uses_snapshot_inputs_for_closures_fold_map_and_tuples() {
        let mut node = TestNode::new(
            "service remote {
                var x_var = 1;
                var init_var = 50;
                pub def x = x_var;
                pub def init = init_var;
            }
            service s {
                table t { k: int, n: int, };
                var base = 10;
                var rec = { v: 3 };
                def helper = fn (k: int) => k + base + remote.init;
                def add2 = fn (acc: int, item: int) => acc + item + remote.x + base;
                def add1 = fn (acc: int) => fn (item: int) => acc + item + remote.x + base;
                pub def rec_def = { a: remote.x, b: base };
                pub def tup_def = { remote.x, base };
                pub def field_def = rec.v + remote.x;
                pub def fold2_inline = fold(t.n, fn (acc: int, item: int) => acc + item + remote.x + base, remote.init);
                pub def fold2_def = fold(t.n, add2, remote.init);
                pub def fold1_inline = fold(t.n, fn (a: int) => fn (item: int) => a + item + remote.x + base, base);
                pub def fold1_def = fold(t.n, add1, base);
                pub def map_def = map (r in t where r.n > remote.x) (r.n + base);
                pub def call_def = helper(remote.x);
                pub def seed = action {
                    insert { 1, 2 } into t
                    insert { 2, 5 } into t
                };
            }",
        )
        .await;

        let [remote, x, init, s, t, base, rec, helper, add2, add1, rec_def, tup_def, field_def, fold2_inline, fold2_def, fold1_inline, fold1_def, map_def, call_def, seed, a_key, b_key] =
            node.syms([
                "remote",
                "x",
                "init",
                "s",
                "t",
                "base",
                "rec",
                "helper",
                "add2",
                "add1",
                "rec_def",
                "tup_def",
                "field_def",
                "fold2_inline",
                "fold2_def",
                "fold1_inline",
                "fold1_def",
                "map_def",
                "call_def",
                "seed",
                "a",
                "b",
            ]);

        node.execute_action(s, &[ActionStmt::Do(Expr::Variable { name: seed })])
            .await
            .unwrap();

        node.with(|manager| {
            // Confirm effects.rs recorded every local and remote dependency.
            let inputs_of = |mgr: &Manager, def: Symbol| -> HashSet<(Symbol, Symbol)> {
                mgr.services[&s].graphs.inputs(s, def).collect()
            };
            assert_eq!(
                inputs_of(manager, rec_def),
                HashSet::from([(remote, x), (s, base)])
            );
            assert_eq!(
                inputs_of(manager, tup_def),
                HashSet::from([(remote, x), (s, base)])
            );
            assert_eq!(
                inputs_of(manager, field_def),
                HashSet::from([(s, rec), (remote, x)])
            );
            assert_eq!(
                inputs_of(manager, fold2_inline),
                HashSet::from([(s, t), (remote, x), (s, base), (remote, init)])
            );
            assert_eq!(
                inputs_of(manager, fold2_def),
                HashSet::from([(s, t), (s, add2), (remote, x), (s, base), (remote, init)])
            );
            assert_eq!(
                inputs_of(manager, fold1_inline),
                HashSet::from([(s, t), (remote, x), (s, base)])
            );
            assert_eq!(
                inputs_of(manager, fold1_def),
                HashSet::from([(s, t), (s, add1), (remote, x), (s, base)])
            );
            assert_eq!(
                inputs_of(manager, map_def),
                HashSet::from([(s, t), (remote, x), (s, base)])
            );
            assert_eq!(
                inputs_of(manager, call_def),
                HashSet::from([(s, helper), (remote, x), (s, base), (remote, init)])
            );

            // Move `remote` out of local services into `remote_services` with no
            // network attached: any live lookup RPC would fail immediately.
            manager.services.remove(&remote);
            manager
                .remote_services
                .insert(remote, Address::new("/ip4/127.0.0.1/tcp/1/remote"));
            assert!(manager.network.is_none());

            // Hold conflicting write locks from a foreign transaction on local
            // inputs: any transactional lock acquisition would fail with wait-die.
            let blocker = TxnId {
                timestamp: 1,
                node_id: 1,
                iteration: 0,
            };
            for member in [base, t, rec] {
                manager
                    .services
                    .get_mut(&s)
                    .unwrap()
                    .vars
                    .get_mut(&member)
                    .unwrap()
                    .lock = crate::runtime::txn::VarLock::WriteLocked(blocker.clone());
            }

            let s_id = manager.services[&s].id.clone();
            let clk_x = HashMap::from([((remote, x), 2u64)]);
            let clk_init = HashMap::from([((remote, init), 3u64)]);
            let clk_both =
                HashMap::from([((remote, x), 2u64), ((remote, init), 3u64), ((s, t), 1u64)]);
            let clk_x_with_t = HashMap::from([((remote, x), 2u64), ((s, t), 1u64)]);
            let clk_call = HashMap::from([((remote, x), 2u64), ((remote, init), 3u64)]);

            let deliver =
                |mgr: &mut Manager, def: Symbol, member: Symbol, val: i32, clk: &VClock| {
                    let net_val = codec::encode_value(&vint(val), &mgr.interner).unwrap();
                    let sources = Some(Sources::from([(remote, member)]));
                    mgr.handle_update(
                        s_id.clone(),
                        def,
                        (remote, member),
                        net_val,
                        clk.clone(),
                        sources,
                    );
                };

            // Deliver remote.x = 3 and remote.init = 100 to every dependent def.
            for def in [
                rec_def,
                tup_def,
                field_def,
                fold2_inline,
                fold2_def,
                fold1_inline,
                fold1_def,
                map_def,
                call_def,
            ] {
                deliver(manager, def, x, 3, &clk_x);
            }
            for def in [fold2_inline, fold2_def, call_def] {
                deliver(manager, def, init, 100, &clk_init);
            }

            // Verify values and joined clocks from the delivered pairs.
            // Rows are t = [{n: 2}, {n: 5}], base = 10, rec.v = 3, remote.x = 3, remote.init = 100.
            // Per-row fold addition: (2 + 3 + 10) + (5 + 3 + 10) = 15 + 18 = 33.
            let svc = &manager.services[&s];
            assert_eq!(
                svc.vars[&rec_def].value,
                Value::Record {
                    fields: vec![(a_key, vint(3)), (b_key, vint(10))]
                }
            );
            assert_eq!(svc.vars[&rec_def].vector_clock, clk_x);

            assert_eq!(
                svc.vars[&tup_def].value,
                Value::List {
                    vals: vec![vint(3), vint(10)]
                }
            );
            assert_eq!(svc.vars[&tup_def].vector_clock, clk_x);

            assert_eq!(svc.vars[&field_def].value, vint(6));
            assert_eq!(svc.vars[&field_def].vector_clock, clk_x);

            assert_eq!(svc.vars[&fold2_inline].value, vint(133));
            assert_eq!(svc.vars[&fold2_inline].vector_clock, clk_both);

            assert_eq!(svc.vars[&fold2_def].value, vint(133));
            assert_eq!(svc.vars[&fold2_def].vector_clock, clk_both);

            assert_eq!(svc.vars[&fold1_inline].value, vint(43));
            assert_eq!(svc.vars[&fold1_inline].vector_clock, clk_x_with_t);

            assert_eq!(svc.vars[&fold1_def].value, vint(43));
            assert_eq!(svc.vars[&fold1_def].vector_clock, clk_x_with_t);

            // Only row n=5 satisfies r.n > 3; body yields 5 + 10 = 15.
            assert_eq!(
                svc.vars[&map_def].value,
                Value::List {
                    vals: vec![vint(15)]
                }
            );
            assert_eq!(svc.vars[&map_def].vector_clock, clk_x_with_t);

            assert_eq!(svc.vars[&call_def].value, vint(113));
            assert_eq!(svc.vars[&call_def].vector_clock, clk_call);

            // No RPC was registered or sent, and the foreign write locks remain intact.
            assert!(manager.pending_replies.is_empty());
            for member in [base, t, rec] {
                assert!(
                    matches!(
                        &manager.services[&s].vars[&member].lock,
                        crate::runtime::txn::VarLock::WriteLocked(owner) if owner == &blocker
                    ),
                    "propagation must not touch transaction locks"
                );
            }
        });
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod read_back_tests;
