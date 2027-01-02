use crate::exec::{
    correlation::CorrelationGenerator,
    error::ErrorClass,
    normalize::NormalizedOrderUpdate,
    queue::{QueueAction, SubmissionQueue},
    reconciler::Reconciler,
    rest::DhanTradingClient,
    risk::{RiskController, RiskRailsConfig},
    state::{OrderState, OrderTracker},
    types::{
        ExecEvent, LocalOrderId, ModeConfig, OrderIntent, OrderKind, OrderRequest, Side,
    },
    wal::OrderWal,
};
use algomln::trader::{ExecutionPort, OrderEvent, OrderId, PortError};
use std::{
    collections::{BTreeMap, VecDeque},
    path::PathBuf,
    time::{Duration, Instant},
};

#[derive(Clone, Debug)]
pub struct ExitReplaceConfig {
    pub timeout: Duration,
    pub max_rounds: usize,
}

impl Default for ExitReplaceConfig {
    fn default() -> Self {
        Self {
            timeout: Duration::from_secs(5),
            max_rounds: 4,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExitLoopPhase {
    AwaitingPending,
    TimerRunning,
    AwaitingCancelConfirm,
    Reconciling,
    Terminal,
}

#[derive(Clone, Debug)]
pub struct ActiveExitLoop {
    pub symbol: String,
    pub original_local_id: LocalOrderId,
    pub current_local_id: LocalOrderId,
    pub round: usize,
    pub timer_started_at: Option<Instant>,
    pub phase: ExitLoopPhase,
}

impl ActiveExitLoop {
    pub fn is_terminal(&self) -> bool {
        matches!(self.phase, ExitLoopPhase::Terminal)
    }
}

#[derive(Clone, Debug)]
pub struct DhanExecutionPortConfig {
    pub client_id: String,
    pub mode_config: ModeConfig,
    pub risk_config: RiskRailsConfig,
    pub wal_path: Option<PathBuf>,
    pub tick_sizes_paise: BTreeMap<String, i64>,
    pub run_tag: String,
    pub exit_replace_config: ExitReplaceConfig,
}

const THROTTLE_INITIAL_BACKOFF: Duration = Duration::from_secs(1);
const THROTTLE_MAX_BACKOFF: Duration = Duration::from_secs(30);
const THROTTLE_MAX_RETRIES: u32 = 5;

struct PendingThrottleRetry {
    req: OrderRequest,
    correlation_id: String,
    attempts: u32,
    retry_after: Instant,
}

fn throttle_backoff_for_attempt(attempt: u32) -> Duration {
    let exp = attempt.saturating_sub(1).min(5);
    let secs = (1u64 << exp).min(THROTTLE_MAX_BACKOFF.as_secs());
    Duration::from_secs(secs.max(THROTTLE_INITIAL_BACKOFF.as_secs()))
}

fn persist_wal(
    wal: &mut OrderWal,
    risk: &mut RiskController,
    outgoing: &mut VecDeque<ExecEvent>,
    tracker: &OrderTracker,
    context: &str,
) -> Result<(), String> {
    if let Err(e) = wal.append(tracker) {
        let msg = format!(
            "WAL persistence failed during {context} for local_id='{}': {e}",
            tracker.local_id
        );
        eprintln!("CRITICAL: {msg}");
        risk.lock_entries(&msg);
        outgoing.push_back(ExecEvent::Halt {
            reason: msg.clone(),
        });
        return Err(msg);
    }
    Ok(())
}

struct ExecRuntime {
    tx: Option<std::sync::mpsc::Sender<Box<dyn FnOnce(&tokio::runtime::Handle) + Send>>>,
    worker: Option<std::thread::JoinHandle<()>>,
    rt: Option<tokio::runtime::Runtime>,
}

impl ExecRuntime {
    fn new() -> Result<Self, String> {
        if tokio::runtime::Handle::try_current().is_ok() {
            // Single persistent worker thread avoids per-call OS thread spawns and
            // avoids block_in_place panics on current_thread / Runtime::block_on threads.
            let (tx, rx) =
                std::sync::mpsc::channel::<Box<dyn FnOnce(&tokio::runtime::Handle) + Send>>();
            let (ready_tx, ready_rx) = std::sync::mpsc::channel::<Result<(), String>>();
            let worker = std::thread::Builder::new()
                .name("dhan-exec-rt".into())
                .spawn(move || {
                    let rt = match tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                    {
                        Ok(rt) => {
                            let _ = ready_tx.send(Ok(()));
                            rt
                        }
                        Err(e) => {
                            let _ =
                                ready_tx.send(Err(format!("failed creating exec runtime: {e}")));
                            return;
                        }
                    };
                    let handle = rt.handle().clone();
                    while let Ok(job) = rx.recv() {
                        job(&handle);
                    }
                })
                .map_err(|e| format!("failed spawning exec runtime thread: {e}"))?;
            match ready_rx.recv() {
                Ok(Ok(())) => Ok(Self {
                    tx: Some(tx),
                    worker: Some(worker),
                    rt: None,
                }),
                Ok(Err(e)) => {
                    let _ = worker.join();
                    Err(e)
                }
                Err(_) => {
                    let _ = worker.join();
                    Err("exec runtime worker exited during startup".into())
                }
            }
        } else {
            let rt = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
                .map_err(|e| format!("failed creating tokio runtime: {e}"))?;
            Ok(Self {
                tx: None,
                worker: None,
                rt: Some(rt),
            })
        }
    }

    fn block_on<F>(&self, f: F) -> Result<F::Output, String>
    where
        F: std::future::Future + Send + 'static,
        F::Output: Send + 'static,
    {
        if let Some(ref rt) = self.rt {
            Ok(rt.block_on(f))
        } else if let Some(ref tx) = self.tx {
            let (resp_tx, resp_rx) = std::sync::mpsc::sync_channel(1);
            let job: Box<dyn FnOnce(&tokio::runtime::Handle) + Send> = Box::new(move |handle| {
                let out = handle.block_on(f);
                let _ = resp_tx.send(out);
            });
            tx.send(job)
                .map_err(|_| "exec runtime worker stopped".to_string())?;
            resp_rx
                .recv()
                .map_err(|_| "exec runtime worker disconnected before replying".to_string())
        } else {
            Err("no tokio runtime available for DhanExecutionPort".into())
        }
    }
}

impl Drop for ExecRuntime {
    fn drop(&mut self) {
        self.tx.take();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

pub struct DhanExecutionPort {
    client: DhanTradingClient,
    correlation_gen: CorrelationGenerator,
    queue: SubmissionQueue,
    wal: OrderWal,
    risk: RiskController,
    reconciler: Reconciler,
    local_orders: BTreeMap<LocalOrderId, OrderTracker>,
    local_positions: BTreeMap<String, i64>,
    tick_sizes_paise: BTreeMap<String, i64>,
    outgoing_events: VecDeque<ExecEvent>,
    pending_safety_events: VecDeque<ExecEvent>,
    acked_orders: std::collections::BTreeSet<LocalOrderId>,
    emitted_fill_qtys: BTreeMap<LocalOrderId, u64>,
    pending_throttle_retries: VecDeque<PendingThrottleRetry>,
    throttle_attempts: BTreeMap<LocalOrderId, u32>,
    queue_backoff_until: Option<Instant>,
    exit_replace_config: ExitReplaceConfig,
    active_exit_loops: BTreeMap<String, ActiveExitLoop>,
    seq_counter: u64,
    rt: ExecRuntime,
}

impl DhanExecutionPort {
    pub fn new(config: DhanExecutionPortConfig) -> Result<Self, String> {
        let correlation_gen = CorrelationGenerator::new(&config.run_tag);
        let reconciler = Reconciler::new(correlation_gen.clone());
        let client = DhanTradingClient::new(config.mode_config.clone(), config.client_id.clone());
        let risk = RiskController::new(config.risk_config);

        let wal = if let Some(ref path) = config.wal_path {
            OrderWal::open(path)
                .map_err(|e| format!("failed opening WAL at {}: {e}", path.display()))?
        } else {
            OrderWal::memory()
        };

        let rt = ExecRuntime::new()?;

        let mut port = Self {
            client,
            correlation_gen,
            queue: SubmissionQueue::default(),
            wal,
            risk,
            reconciler,
            local_orders: BTreeMap::new(),
            local_positions: BTreeMap::new(),
            tick_sizes_paise: config.tick_sizes_paise,
            outgoing_events: VecDeque::new(),
            pending_safety_events: VecDeque::new(),
            acked_orders: std::collections::BTreeSet::new(),
            emitted_fill_qtys: BTreeMap::new(),
            pending_throttle_retries: VecDeque::new(),
            throttle_attempts: BTreeMap::new(),
            queue_backoff_until: None,
            exit_replace_config: config.exit_replace_config,
            active_exit_loops: BTreeMap::new(),
            seq_counter: 0,
            rt,
        };

        // Recover existing orders & sequence high-water mark from WAL on startup (Section 9)
        let recovery = port
            .wal
            .recover_all_detailed()
            .map_err(|e| format!("failed recovering WAL: {e}"))?;
        if !recovery.corrupt_lines.is_empty() {
            let lines: Vec<String> = recovery
                .corrupt_lines
                .iter()
                .map(|(line_no, err)| format!("line {line_no}: {err}"))
                .collect();
            let reason = format!(
                "WAL recovery found {} corrupt line(s): {}",
                recovery.corrupt_lines.len(),
                lines.join("; ")
            );
            eprintln!("CRITICAL: {reason}");
            port.risk.lock_entries(&reason);
            port.outgoing_events.push_back(ExecEvent::Halt { reason });
        }
        let mut max_seq = 0u64;
        let is_dry = port.client.mode_config().mode == crate::exec::types::ExecutionMode::Dry;
        for tracker in recovery.orders.into_values() {
            max_seq = max_seq.max(tracker.request.local_seq);
            // Rebuild expected local positions from recovered fills in live/sandbox modes so
            // startup reconcile does not falsely report a mismatch on legitimate restarts.
            if !is_dry && tracker.cum_traded_qty > 0 {
                let qty_i64 = i64::try_from(tracker.cum_traded_qty).unwrap_or(i64::MAX);
                let signed = match tracker.request.side {
                    Side::Buy => qty_i64,
                    Side::Sell => qty_i64.saturating_neg(),
                };
                let entry = port
                    .local_positions
                    .entry(tracker.request.security_id.clone())
                    .or_default();
                *entry = entry.saturating_add(signed);
            }
            if tracker.state.is_open_or_pending() {
                if tracker.request.intent == OrderIntent::Exit {
                    let (phase, timer_started_at) = match tracker.state {
                        OrderState::Open | OrderState::PartiallyFilled => {
                            (ExitLoopPhase::TimerRunning, Some(Instant::now()))
                        }
                        _ => (ExitLoopPhase::AwaitingPending, None),
                    };
                    port.active_exit_loops.insert(
                        tracker.request.security_id.clone(),
                        ActiveExitLoop {
                            symbol: tracker.request.security_id.clone(),
                            original_local_id: tracker.local_id.clone(),
                            current_local_id: tracker.local_id.clone(),
                            round: 1,
                            timer_started_at,
                            phase,
                        },
                    );
                }
                port.local_orders.insert(tracker.local_id.clone(), tracker);
            }
        }
        port.seq_counter = max_seq;

        // Run startup check
        let startup_client = port.client.clone();
        Self::run_rest_future(&port.rt, async move {
            startup_client.startup_check().await
        })
        .map_err(|e| format!("startup check failed: {e}"))?;

        // Reconcile open orders with broker on startup
        let client = port.client.clone();
        let reconciler = port.reconciler.clone();
        let mut risk = std::mem::replace(&mut port.risk, RiskController::new(RiskRailsConfig::default()));
        let mut local_orders = std::mem::take(&mut port.local_orders);
        let mut local_positions = std::mem::take(&mut port.local_positions);

        let (risk, local_orders, local_positions, evs) = port
            .rt
            .block_on(async move {
                let evs = reconciler
                    .reconcile(
                        &client,
                        &mut risk,
                        &mut local_orders,
                        &mut local_positions,
                    )
                    .await;
                (risk, local_orders, local_positions, evs)
            })
            .map_err(|e| format!("startup reconcile runtime error: {e}"))?;
        port.risk = risk;
        port.local_orders = local_orders;
        port.local_positions = local_positions;
        port.outgoing_events.extend(evs);

        Ok(port)
    }

    fn run_rest_future<F, T>(
        rt: &ExecRuntime,
        f: F,
    ) -> Result<T, crate::exec::rest::ExecRestError>
    where
        F: std::future::Future<Output = Result<T, crate::exec::rest::ExecRestError>>
            + Send
            + 'static,
        T: Send + 'static,
    {
        match rt.block_on(f) {
            Ok(res) => res,
            Err(err) => Err(crate::exec::rest::ExecRestError::Transport(err)),
        }
    }

    /// Submit order according to Section 3:
    /// Returns LocalOrderId immediately, never blocks on fill.
    pub fn submit_order(&mut self, req: OrderRequest) -> Result<LocalOrderId, String> {
        self.submit_order_inner(req, None, false)
    }

    /// Submit order enforcing notional risk caps on `OrderKind::Market` using `ref_price_paise`.
    pub fn submit_order_with_ref_price(
        &mut self,
        req: OrderRequest,
        ref_price_paise: Option<i64>,
    ) -> Result<LocalOrderId, String> {
        self.submit_order_inner(req, ref_price_paise, true)
    }

    fn submit_order_inner(
        &mut self,
        req: OrderRequest,
        ref_price_paise: Option<i64>,
        require_market_ref_price: bool,
    ) -> Result<LocalOrderId, String> {
        if self.local_orders.contains_key(&req.local_id) {
            return Err(format!(
                "rejected: duplicate local_id '{}' already exists",
                req.local_id
            ));
        }
        if require_market_ref_price {
            self.risk
                .validate_order_with_ref_price(&req, ref_price_paise)?;
        } else {
            self.risk.validate_order(&req)?;
        }

        // Rule 6: Invariant: at most one live exit order per symbol at any time.
        // Enforce it in the state machine and reject a second submit with a clear error.
        if req.intent == OrderIntent::Exit {
            let has_live_exit = self.local_orders.values().any(|tracker| {
                tracker.request.security_id == req.security_id
                    && tracker.request.intent == OrderIntent::Exit
                    && tracker.state.is_open_or_pending()
            }) || self
                .active_exit_loops
                .get(&req.security_id)
                .is_some_and(|l| !l.is_terminal());

            if has_live_exit {
                return Err(format!(
                    "rejected: active exit order already exists for symbol '{}'",
                    req.security_id
                ));
            }
        }

        let local_id = req.local_id.clone();
        self.seq_counter += 1;
        let correlation_id = self.correlation_gen.generate(self.seq_counter);

        let mut tracker = OrderTracker::new(req.clone(), correlation_id.clone());
        tracker.mark_submitting();
        if let Err(msg) = persist_wal(
            &mut self.wal,
            &mut self.risk,
            &mut self.outgoing_events,
            &tracker,
            "submit_order",
        ) {
            // Never submit unpersisted entries; never block emergency exits on WAL failure.
            if req.intent == OrderIntent::Entry {
                return Err(msg);
            }
        }
        self.local_orders.insert(local_id.clone(), tracker);

        // Track bounded exit replace loop only for EXIT orders (Rule 1 & Rule 6)
        if req.intent == OrderIntent::Exit {
            self.active_exit_loops.insert(
                req.security_id.clone(),
                ActiveExitLoop {
                    symbol: req.security_id.clone(),
                    original_local_id: local_id.clone(),
                    current_local_id: local_id.clone(),
                    round: 1,
                    timer_started_at: None,
                    phase: ExitLoopPhase::AwaitingPending,
                },
            );
        }

        if let Err(e) = self.queue.enqueue_place(req.clone()) {
            if req.intent == OrderIntent::Exit {
                self.active_exit_loops.remove(&req.security_id);
            }
            self.local_orders.remove(&local_id);
            return Err(e.to_string());
        }
        // Non-blocking: returns LocalOrderId immediately per Section 3
        Ok(local_id)
    }

    /// Cancel order according to Section 3:
    /// Cancel is a request; result arrives as an event.
    /// Never sends a placeholder `"UNKNOWN"` order id; attempts correlation lookup when absent.
    pub fn cancel_order_request(&mut self, local_id: &str) -> Result<(), String> {
        let (cid, valid_dhan_id) = {
            let tracker = self
                .local_orders
                .get(local_id)
                .ok_or_else(|| format!("unknown local order id: {local_id}"))?;

            if tracker.state.is_terminal() {
                return Ok(()); // Absorbs late cancel
            }

            let dhan_id = tracker
                .dhan_order_id
                .as_deref()
                .map(str::trim)
                .filter(|id| !id.is_empty() && *id != "UNKNOWN")
                .map(str::to_string);
            (tracker.correlation_id.clone(), dhan_id)
        };

        if let Some(dhan_id) = valid_dhan_id {
            self.queue.enqueue_cancel(local_id.to_string(), dhan_id);
            return Ok(());
        }

        if self.client.mode_config().mode == crate::exec::types::ExecutionMode::Dry {
            return Err(format!(
                "cancel pending: broker order id not yet assigned for '{local_id}'"
            ));
        }

        // Resolve the real broker order id via correlation lookup before sending DELETE.
        let client = self.client.clone();
        let cid_lookup = cid.clone();
        let lookup = Self::run_rest_future(&self.rt, async move {
            client.get_order_by_correlation(&cid_lookup).await
        });

        match lookup {
            Ok(Some(update)) => {
                self.apply_update(&update);
                let tracker = self
                    .local_orders
                    .get(local_id)
                    .ok_or_else(|| format!("unknown local order id: {local_id}"))?;
                if tracker.state.is_terminal() {
                    return Ok(());
                }
                if let Some(resolved_id) = tracker
                    .dhan_order_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|id| !id.is_empty() && *id != "UNKNOWN")
                    .map(str::to_string)
                {
                    self.queue.enqueue_cancel(local_id.to_string(), resolved_id);
                    Ok(())
                } else {
                    Err(format!(
                        "cancel deferred: broker order id still unavailable for '{local_id}' (correlation_id='{cid}')"
                    ))
                }
            }
            Ok(None) => Err(format!(
                "cancel pending: broker order id not yet assigned for '{local_id}' (correlation_id='{cid}')"
            )),
            Err(e) => Err(format!(
                "cancel deferred: failed resolving broker order id for '{local_id}' by correlation_id '{cid}': {e}"
            )),
        }
    }

    /// Reconcile any throttled order submissions whose backoff has elapsed.
    /// Always checks broker state by correlation ID before allowing a resend.
    fn process_throttle_retries(&mut self) {
        let count = self.pending_throttle_retries.len();
        let now = Instant::now();
        for _ in 0..count {
            let Some(mut item) = self.pending_throttle_retries.pop_front() else {
                break;
            };
            if !self
                .local_orders
                .get(&item.req.local_id)
                .is_some_and(|t| !t.state.is_terminal())
            {
                self.throttle_attempts.remove(&item.req.local_id);
                continue;
            }
            if now < item.retry_after {
                self.pending_throttle_retries.push_back(item);
                continue;
            }

            let client = self.client.clone();
            let cid = item.correlation_id.clone();
            let lookup = Self::run_rest_future(&self.rt, async move {
                client.get_order_by_correlation(&cid).await
            });

            match lookup {
                Ok(Some(update)) => {
                    // Broker already accepted the order; never resend.
                    self.throttle_attempts.remove(&item.req.local_id);
                    self.apply_update(&update);
                }
                Ok(None) => {
                    // Broker confirmed no order exists for this correlation ID; safe to re-enqueue.
                    if let Err(err_msg) = self.queue.enqueue_place(item.req.clone()) {
                        self.throttle_attempts.remove(&item.req.local_id);
                        if let Some(tracker) = self.local_orders.get_mut(&item.req.local_id) {
                            tracker.state = OrderState::Rejected;
                            let _ = persist_wal(
                                &mut self.wal,
                                &mut self.risk,
                                &mut self.outgoing_events,
                                tracker,
                                "throttle_retry_reenqueue_rejected",
                            );
                        }
                        self.outgoing_events.push_back(ExecEvent::Rejected {
                            local_id: item.req.local_id.clone(),
                            reason: format!("throttle retry rejected on re-enqueue: {err_msg}"),
                            error_class: ErrorClass::Throttle,
                        });
                        if item.req.intent == OrderIntent::Exit {
                            if let Some(exit_loop) =
                                self.active_exit_loops.get_mut(&item.req.security_id)
                            {
                                if exit_loop.current_local_id == item.req.local_id {
                                    exit_loop.phase = ExitLoopPhase::Terminal;
                                }
                            }
                        }
                    }
                }
                Err(crate::exec::rest::ExecRestError::Throttle(msg)) => {
                    if item.attempts >= THROTTLE_MAX_RETRIES {
                        self.throttle_attempts.remove(&item.req.local_id);
                        if let Some(tracker) = self.local_orders.get_mut(&item.req.local_id) {
                            tracker.state = OrderState::Unknown;
                            let _ = persist_wal(
                                &mut self.wal,
                                &mut self.risk,
                                &mut self.outgoing_events,
                                tracker,
                                "throttle_lookup_exhausted",
                            );
                        }
                        self.outgoing_events.push_back(ExecEvent::Unknown {
                            local_id: item.req.local_id.clone(),
                            reason: format!(
                                "throttle correlation lookup exhausted after {} attempts: {msg}",
                                item.attempts
                            ),
                        });
                        if item.req.intent == OrderIntent::Exit {
                            if let Some(exit_loop) =
                                self.active_exit_loops.get_mut(&item.req.security_id)
                            {
                                if exit_loop.current_local_id == item.req.local_id
                                    && exit_loop.phase == ExitLoopPhase::AwaitingPending
                                {
                                    exit_loop.phase = ExitLoopPhase::Reconciling;
                                }
                            }
                        }
                    } else {
                        item.attempts += 1;
                        self.throttle_attempts
                            .insert(item.req.local_id.clone(), item.attempts);
                        let backoff = throttle_backoff_for_attempt(item.attempts);
                        let until = Instant::now() + backoff;
                        self.queue_backoff_until = Some(
                            self.queue_backoff_until
                                .map_or(until, |prev| prev.max(until)),
                        );
                        item.retry_after = until;
                        self.pending_throttle_retries.push_back(item);
                    }
                }
                Err(other) => {
                    // Never resend blindly when correlation lookup failed.
                    self.throttle_attempts.remove(&item.req.local_id);
                    if let Some(tracker) = self.local_orders.get_mut(&item.req.local_id) {
                        tracker.state = OrderState::Unknown;
                        let _ = persist_wal(
                            &mut self.wal,
                            &mut self.risk,
                            &mut self.outgoing_events,
                            tracker,
                            "throttle_lookup_failed",
                        );
                    }
                    self.outgoing_events.push_back(ExecEvent::Unknown {
                        local_id: item.req.local_id.clone(),
                        reason: format!("throttle correlation lookup failed: {other}"),
                    });
                    if item.req.intent == OrderIntent::Exit {
                        if let Some(exit_loop) =
                            self.active_exit_loops.get_mut(&item.req.security_id)
                        {
                            if exit_loop.current_local_id == item.req.local_id
                                && exit_loop.phase == ExitLoopPhase::AwaitingPending
                            {
                                exit_loop.phase = ExitLoopPhase::Reconciling;
                            }
                        }
                    }
                }
            }
        }
    }

    /// Process ready items from the prioritized rate-limited submission queue.
    pub fn process_queue_step(&mut self) {
        self.process_throttle_retries();
        if self
            .queue_backoff_until
            .is_some_and(|until| Instant::now() < until)
        {
            return;
        }
        self.queue_backoff_until = None;

        while !self.queue.is_empty() && self.queue.try_acquire_token() {
            let Some(action) = self.queue.pop_next() else {
                // Refund token if queued entries were discarded at the 95% daily cap.
                self.queue.refund_token();
                break;
            };

            match action {
                QueueAction::Place(req) => {
                    let tick = self
                        .tick_sizes_paise
                        .get(&req.security_id)
                        .copied()
                        .unwrap_or(5);

                    let correlation_id = self
                        .local_orders
                        .get(&req.local_id)
                        .map(|t| t.correlation_id.clone())
                        .unwrap_or_else(|| self.correlation_gen.generate(self.seq_counter));

                    let client = self.client.clone();
                    let req_c = req.clone();
                    let cid_c = correlation_id.clone();
                    let res = Self::run_rest_future(&self.rt, async move {
                        client
                            .place_order(&req_c, &cid_c, Some(tick))
                            .await
                    });

                    match res {
                        Ok(resp) => {
                            self.throttle_attempts.remove(&req.local_id);
                            if let Some(tracker) = self.local_orders.get_mut(&req.local_id) {
                                let sub_ev = tracker.mark_submitted(Some(resp.order_id));
                                let _ = persist_wal(
                                    &mut self.wal,
                                    &mut self.risk,
                                    &mut self.outgoing_events,
                                    tracker,
                                    "place_order_submitted",
                                );
                                self.outgoing_events.push_back(sub_ev);
                            }
                        }
                        Err(crate::exec::rest::ExecRestError::Auth(msg)) => {
                            self.throttle_attempts.remove(&req.local_id);
                            if let Some(tracker) = self.local_orders.get_mut(&req.local_id) {
                                tracker.state = OrderState::Rejected;
                                let _ = persist_wal(
                                    &mut self.wal,
                                    &mut self.risk,
                                    &mut self.outgoing_events,
                                    tracker,
                                    "place_order_auth_rejected",
                                );
                                self.risk.lock_entries(&format!("fatal auth: {msg}"));
                                self.outgoing_events.push_back(ExecEvent::Halt {
                                    reason: format!("fatal auth: {msg}"),
                                });
                                self.outgoing_events.push_back(ExecEvent::Rejected {
                                    local_id: req.local_id.clone(),
                                    reason: msg,
                                    error_class: ErrorClass::FatalAuth,
                                });
                            }
                            if req.intent == OrderIntent::Exit {
                                if let Some(exit_loop) = self.active_exit_loops.get_mut(&req.security_id) {
                                    exit_loop.phase = ExitLoopPhase::Terminal;
                                }
                            }
                        }
                        Err(crate::exec::rest::ExecRestError::Rejected { class, message, .. }) => {
                            self.throttle_attempts.remove(&req.local_id);
                            if let Some(tracker) = self.local_orders.get_mut(&req.local_id) {
                                tracker.state = OrderState::Rejected;
                                let _ = persist_wal(
                                    &mut self.wal,
                                    &mut self.risk,
                                    &mut self.outgoing_events,
                                    tracker,
                                    "place_order_rejected",
                                );
                                if class.locks_entries() {
                                    self.risk.lock_entries(&format!("fatal rejection ({class:?}): {message}"));
                                    self.outgoing_events.push_back(ExecEvent::Halt {
                                        reason: format!("fatal config/auth rejection ({class:?}): {message}"),
                                    });
                                }
                                self.outgoing_events.push_back(ExecEvent::Rejected {
                                    local_id: req.local_id.clone(),
                                    reason: message,
                                    error_class: class,
                                });
                            }
                            if req.intent == OrderIntent::Exit {
                                if let Some(exit_loop) = self.active_exit_loops.get_mut(&req.security_id) {
                                    println!(
                                        "EXIT_REPLACE: symbol={}, round={}, old_order_id={}, outcome=REJECTED, new_order_id=none",
                                        exit_loop.symbol, exit_loop.round, exit_loop.current_local_id
                                    );
                                    exit_loop.phase = ExitLoopPhase::Terminal;
                                }
                            }
                        }
                        Err(crate::exec::rest::ExecRestError::Throttle(msg)) => {
                            // Never blindly re-enqueue POST /orders: back off >= 1s and
                            // reconcile by correlation ID before resending.
                            let attempts = {
                                let entry = self
                                    .throttle_attempts
                                    .entry(req.local_id.clone())
                                    .and_modify(|a| *a += 1)
                                    .or_insert(1);
                                *entry
                            };
                            if attempts > THROTTLE_MAX_RETRIES {
                                self.throttle_attempts.remove(&req.local_id);
                                if let Some(tracker) = self.local_orders.get_mut(&req.local_id) {
                                    tracker.state = OrderState::Unknown;
                                    let _ = persist_wal(
                                        &mut self.wal,
                                        &mut self.risk,
                                        &mut self.outgoing_events,
                                        tracker,
                                        "place_order_throttle_exhausted",
                                    );
                                }
                                self.outgoing_events.push_back(ExecEvent::Unknown {
                                    local_id: req.local_id.clone(),
                                    reason: format!(
                                        "order throttled beyond {} retries: {msg}",
                                        THROTTLE_MAX_RETRIES
                                    ),
                                });
                                if req.intent == OrderIntent::Exit {
                                    if let Some(exit_loop) =
                                        self.active_exit_loops.get_mut(&req.security_id)
                                    {
                                        if exit_loop.current_local_id == req.local_id
                                            && exit_loop.phase == ExitLoopPhase::AwaitingPending
                                        {
                                            exit_loop.phase = ExitLoopPhase::Reconciling;
                                        }
                                    }
                                }
                            } else {
                                let backoff = throttle_backoff_for_attempt(attempts);
                                let until = Instant::now() + backoff;
                                self.queue_backoff_until = Some(
                                    self.queue_backoff_until
                                        .map_or(until, |prev| prev.max(until)),
                                );
                                self.pending_throttle_retries.push_back(PendingThrottleRetry {
                                    req,
                                    correlation_id,
                                    attempts,
                                    retry_after: until,
                                });
                            }
                            break;
                        }
                        Err(other) => {
                            self.throttle_attempts.remove(&req.local_id);
                            if let Some(tracker) = self.local_orders.get_mut(&req.local_id) {
                                tracker.state = OrderState::Unknown;
                                let _ = persist_wal(
                                    &mut self.wal,
                                    &mut self.risk,
                                    &mut self.outgoing_events,
                                    tracker,
                                    "place_order_unknown",
                                );
                                self.outgoing_events.push_back(ExecEvent::Unknown {
                                    local_id: req.local_id.clone(),
                                    reason: other.to_string(),
                                });
                            }
                            if req.intent == OrderIntent::Exit {
                                if let Some(exit_loop) =
                                    self.active_exit_loops.get_mut(&req.security_id)
                                {
                                    if exit_loop.current_local_id == req.local_id
                                        && exit_loop.phase == ExitLoopPhase::AwaitingPending
                                    {
                                        exit_loop.phase = ExitLoopPhase::Reconciling;
                                    }
                                }
                            }
                        }
                    }
                }
                QueueAction::Cancel {
                    local_id,
                    dhan_order_id,
                } => {
                    let trimmed_id = dhan_order_id.trim();
                    if trimmed_id.is_empty() || trimmed_id == "UNKNOWN" {
                        eprintln!(
                            "WARNING: refusing to send cancel with invalid broker order id '{dhan_order_id}' for local_id='{local_id}'"
                        );
                        continue;
                    }
                    let is_dry =
                        self.client.mode_config().mode == crate::exec::types::ExecutionMode::Dry;
                    let client = self.client.clone();
                    let id_c = trimmed_id.to_string();
                    let res = Self::run_rest_future(&self.rt, async move {
                        client.cancel_order(&id_c).await
                    });

                    match res {
                        Ok(()) if is_dry => {
                            if let Some(tracker) = self.local_orders.get_mut(&local_id) {
                                tracker.state = OrderState::Cancelled;
                                let _ = persist_wal(
                                    &mut self.wal,
                                    &mut self.risk,
                                    &mut self.outgoing_events,
                                    tracker,
                                    "cancel_order_dry",
                                );
                                self.outgoing_events.push_back(ExecEvent::Cancelled {
                                    local_id: local_id.clone(),
                                    remaining_qty: tracker.remaining_qty,
                                });
                            }
                        }
                        Ok(()) => {
                            // Leave order non-terminal until broker confirms terminal status via WS/poll.
                        }
                        Err(e) => {
                            if let Some(tracker) = self.local_orders.get_mut(&local_id) {
                                if !tracker.state.is_terminal() {
                                    tracker.state = OrderState::Unknown;
                                    let _ = persist_wal(
                                        &mut self.wal,
                                        &mut self.risk,
                                        &mut self.outgoing_events,
                                        tracker,
                                        "cancel_order_failed",
                                    );
                                    self.outgoing_events.push_back(ExecEvent::Unknown {
                                        local_id: local_id.clone(),
                                        reason: format!("cancel request failed: {e}"),
                                    });
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    /// Apply an incoming NormalizedOrderUpdate from poll or WebSocket feed.
    pub fn apply_update(&mut self, update: &NormalizedOrderUpdate) {
        // Find matching tracker by correlationId or dhan_order_id
        let tracker_opt = self
            .local_orders
            .values_mut()
            .find(|t| {
                if let Some(ref cid) = update.correlation_id {
                    t.correlation_id == *cid
                } else if let Some(ref did) = update.dhan_order_id {
                    t.dhan_order_id.as_deref() == Some(did.as_str())
                } else {
                    false
                }
            });

        if let Some(tracker) = tracker_opt {
            let tr_local_id = tracker.local_id.clone();
            let tr_sec_id = tracker.request.security_id.clone();
            let evs = tracker.apply_update(update);
            let new_state = tracker.state;
            let _ = persist_wal(
                &mut self.wal,
                &mut self.risk,
                &mut self.outgoing_events,
                tracker,
                "apply_update",
            );

            // Update local positions on fills
            for ev in &evs {
                if let ExecEvent::Fill { qty, .. } = ev {
                    let signed = match tracker.request.side {
                        Side::Buy => *qty as i64,
                        Side::Sell => -(*qty as i64),
                    };
                    *self
                        .local_positions
                        .entry(tracker.request.security_id.clone())
                        .or_default() += signed;
                }
            }

            self.outgoing_events.extend(evs);

            // Exit replace loop update (Rule 1 & Rule 3)
            if let Some(exit_loop) = self.active_exit_loops.get_mut(&tr_sec_id) {
                if exit_loop.current_local_id == tr_local_id && !exit_loop.is_terminal() {
                    match new_state {
                        OrderState::Open | OrderState::PartiallyFilled => {
                            if exit_loop.phase == ExitLoopPhase::AwaitingPending {
                                exit_loop.phase = ExitLoopPhase::TimerRunning;
                                exit_loop.timer_started_at = Some(Instant::now());
                            }
                        }
                        OrderState::Filled => {
                            println!(
                                "EXIT_REPLACE: symbol={}, round={}, old_order_id={}, outcome=TRADED, new_order_id=none",
                                exit_loop.symbol, exit_loop.round, exit_loop.current_local_id
                            );
                            exit_loop.phase = ExitLoopPhase::Terminal;
                        }
                        OrderState::Rejected | OrderState::Cancelled | OrderState::Expired
                            if exit_loop.phase == ExitLoopPhase::AwaitingPending =>
                        {
                            println!(
                                "EXIT_REPLACE: symbol={}, round={}, old_order_id={}, outcome={:?}, new_order_id=none",
                                exit_loop.symbol, exit_loop.round, exit_loop.current_local_id, new_state
                            );
                            exit_loop.phase = ExitLoopPhase::Terminal;
                        }
                        _ => {}
                    }
                }
            }
        }
    }

    pub fn active_exit_loops(&self) -> &BTreeMap<String, ActiveExitLoop> {
        &self.active_exit_loops
    }

    pub fn local_orders(&self) -> &BTreeMap<LocalOrderId, OrderTracker> {
        &self.local_orders
    }

    pub fn risk(&self) -> &RiskController {
        &self.risk
    }

    pub fn trigger_exit_timeout_for_test(&mut self, symbol: &str) {
        if let Some(loop_state) = self.active_exit_loops.get_mut(symbol) {
            if loop_state.phase == ExitLoopPhase::TimerRunning {
                loop_state.timer_started_at = Some(
                    Instant::now()
                        .checked_sub(Duration::from_secs(100))
                        .unwrap_or_else(Instant::now),
                );
            }
        }
    }

    /// Process exit replace loops according to Task 2 rules:
    /// 1. Timeout starts only when exit is PENDING (not TRANSIT).
    /// 2. On timeout: send cancel. Do NOT send replacement until old order is confirmed terminal.
    /// 3. If old order ended TRADED, stop.
    /// 4. Size replacement from broker-confirmed position snapshot, never exceeding open qty.
    /// 5. New correlation ID for every replacement.
    /// 7. If cancel fails or outcome unknown, run reconcile first. Never guess.
    /// 8. After max rounds, stop replacing, emit Halt with ExitNotFilled, alert.
    /// 9. Log each round: symbol, round, old order id, outcome, new order id.
    pub fn check_exit_timeouts(&mut self) {
        let symbols: Vec<String> = self.active_exit_loops.keys().cloned().collect();
        let mut queued_replacement = false;

        for symbol in symbols {
            let Some(mut exit_loop) = self.active_exit_loops.remove(&symbol) else {
                continue;
            };

            if exit_loop.is_terminal() {
                self.active_exit_loops.insert(symbol, exit_loop);
                continue;
            }

            let old_order_id = exit_loop.current_local_id.clone();

            // Phase 1: TimerRunning -> Check if timeout expired
            if exit_loop.phase == ExitLoopPhase::TimerRunning {
                let timed_out = exit_loop
                    .timer_started_at
                    .is_some_and(|t| t.elapsed() >= self.exit_replace_config.timeout);

                if timed_out {
                    let dhan_id_opt = self
                        .local_orders
                        .get(&old_order_id)
                        .and_then(|t| t.dhan_order_id.clone())
                        .filter(|id| !id.is_empty() && id != "UNKNOWN");

                    let client = self.client.clone();
                    let cancel_res = if let Some(ref did) = dhan_id_opt {
                        let did_c = did.clone();
                        Self::run_rest_future(&self.rt, async move {
                            client.cancel_order(&did_c).await
                        })
                    } else if let Some(t) = self.local_orders.get(&old_order_id) {
                        let cid = t.correlation_id.clone();
                        Self::run_rest_future(&self.rt, async move {
                            if let Ok(Some(norm)) = client.get_order_by_correlation(&cid).await {
                                if let Some(ref did) = norm.dhan_order_id {
                                    return client.cancel_order(did).await;
                                }
                            }
                            Err(crate::exec::rest::ExecRestError::Transport(
                                "order id not found for cancel".into(),
                            ))
                        })
                    } else {
                        Err(crate::exec::rest::ExecRestError::Transport(
                            "tracker not found".into(),
                        ))
                    };

                    let is_dry =
                        self.client.mode_config().mode == crate::exec::types::ExecutionMode::Dry;
                    match cancel_res {
                        Ok(()) if is_dry => {
                            if let Some(tracker) = self.local_orders.get_mut(&old_order_id) {
                                tracker.state = OrderState::Cancelled;
                                let _ = persist_wal(
                                    &mut self.wal,
                                    &mut self.risk,
                                    &mut self.outgoing_events,
                                    tracker,
                                    "exit_timeout_cancel_dry",
                                );
                                self.outgoing_events.push_back(ExecEvent::Cancelled {
                                    local_id: old_order_id.clone(),
                                    remaining_qty: tracker.remaining_qty,
                                });
                            }
                            exit_loop.phase = ExitLoopPhase::AwaitingCancelConfirm;
                        }
                        Ok(()) => {
                            // Rule 2: Do NOT send the replacement until the old order is confirmed terminal
                            exit_loop.phase = ExitLoopPhase::AwaitingCancelConfirm;
                        }
                        Err(_) => {
                            // Rule 7: If cancel fails or outcome unknown, run reconcile first
                            exit_loop.phase = ExitLoopPhase::Reconciling;
                        }
                    }
                }
            }

            // Phase 2: AwaitingCancelConfirm or Reconciling -> Check/reconcile confirmed terminal status
            if exit_loop.phase == ExitLoopPhase::AwaitingCancelConfirm
                || exit_loop.phase == ExitLoopPhase::Reconciling
            {
                if exit_loop.phase == ExitLoopPhase::Reconciling {
                    // Run reconcile first (Rule 7)
                    let client = self.client.clone();
                    let reconciler = self.reconciler.clone();
                    let mut risk = std::mem::replace(
                        &mut self.risk,
                        RiskController::new(RiskRailsConfig::default()),
                    );
                    let mut local_orders = std::mem::take(&mut self.local_orders);
                    let mut local_positions = std::mem::take(&mut self.local_positions);

                    match self.rt.block_on(async move {
                        let evs = reconciler
                            .reconcile(
                                &client,
                                &mut risk,
                                &mut local_orders,
                                &mut local_positions,
                            )
                            .await;
                        (risk, local_orders, local_positions, evs)
                    }) {
                        Ok((risk, local_orders, local_positions, evs)) => {
                            self.risk = risk;
                            self.local_orders = local_orders;
                            self.local_positions = local_positions;
                            self.outgoing_events.extend(evs);
                        }
                        Err(err) => {
                            self.risk.lock_entries(&format!("reconcile runtime error: {err}"));
                            self.outgoing_events.push_back(ExecEvent::Halt {
                                reason: format!("reconcile runtime error: {err}"),
                            });
                        }
                    }
                } else {
                    // Query broker order status via correlation lookup
                    if let Some(tracker) = self.local_orders.get(&old_order_id) {
                        let client = self.client.clone();
                        let cid = tracker.correlation_id.clone();
                        let lookup = Self::run_rest_future(&self.rt, async move {
                            client.get_order_by_correlation(&cid).await
                        });
                        if let Ok(Some(update)) = lookup {
                            self.apply_update(&update);
                        }
                    }
                }

                // Check tracker state now
                let tracker_opt = self.local_orders.get(&old_order_id).cloned();
                if let Some(tracker) = tracker_opt {
                    if !tracker.state.is_terminal() {
                        // Old order is still open! Wait, do NOT send replacement on a guess (Rule 2 & 7)
                        self.active_exit_loops.insert(symbol, exit_loop);
                        continue;
                    }

                    let outcome = tracker.state;

                    // Rule 3: If old order ended TRADED, stop.
                    if outcome == OrderState::Filled {
                        println!(
                            "EXIT_REPLACE: symbol={}, round={}, old_order_id={}, outcome=TRADED, new_order_id=none",
                            symbol, exit_loop.round, old_order_id
                        );
                        exit_loop.phase = ExitLoopPhase::Terminal;
                        self.active_exit_loops.insert(symbol, exit_loop);
                        continue;
                    }

                    // Rule 8: After max rounds, stop replacing, emit Halt with ExitNotFilled, alert.
                    if exit_loop.round >= self.exit_replace_config.max_rounds {
                        println!(
                            "EXIT_REPLACE: symbol={}, round={}, old_order_id={}, outcome={:?}, new_order_id=none",
                            symbol, exit_loop.round, old_order_id, outcome
                        );
                        exit_loop.phase = ExitLoopPhase::Terminal;
                        self.outgoing_events.push_back(ExecEvent::Halt {
                            reason: "ExitNotFilled".to_string(),
                        });
                        self.risk.lock_entries("ExitNotFilled: max exit replace rounds reached");

                        if self.risk.config().allow_emergency_delete_all_positions {
                            let client = self.client.clone();
                            let _ = Self::run_rest_future(&self.rt, async move {
                                client.delete_all_positions().await
                            });
                        }

                        self.active_exit_loops.insert(symbol, exit_loop);
                        continue;
                    }

                    // Rule 4: Size replacement from broker-confirmed position snapshot
                    let client = self.client.clone();
                    let broker_positions = match Self::run_rest_future(&self.rt, async move {
                        client.get_positions().await
                    }) {
                        Ok(positions) => positions,
                        Err(e) => {
                            eprintln!("Failed to get broker positions for exit replace sizing: {e}; triggering reconcile");
                            exit_loop.phase = ExitLoopPhase::Reconciling;
                            self.active_exit_loops.insert(symbol, exit_loop);
                            continue;
                        }
                    };

                    let mut confirmed_net_qty = 0i64;
                    for pos in broker_positions {
                        if pos.security_id == symbol && pos.product_type.eq_ignore_ascii_case("INTRADAY") {
                            confirmed_net_qty += pos.net_qty;
                        }
                    }

                    let open_target_qty = tracker.remaining_qty;
                    let confirmed_qty = confirmed_net_qty.unsigned_abs();
                    let replace_qty = std::cmp::min(open_target_qty, confirmed_qty);

                    if replace_qty == 0 {
                        println!(
                            "EXIT_REPLACE: symbol={}, round={}, old_order_id={}, outcome={:?}, new_order_id=none",
                            symbol, exit_loop.round, old_order_id, outcome
                        );
                        exit_loop.phase = ExitLoopPhase::Terminal;
                        self.active_exit_loops.insert(symbol, exit_loop);
                        continue;
                    }

                    let replace_side = if confirmed_net_qty > 0 {
                        Side::Sell
                    } else {
                        Side::Buy
                    };

                    // Rule 5: New correlation ID for every replacement.
                    self.seq_counter += 1;
                    let new_cid = self.correlation_gen.generate(self.seq_counter);
                    let new_local_id = format!("{}-R{}", exit_loop.original_local_id, exit_loop.round + 1);

                    // Rule 9: Each round must log: symbol, round number, old order id, outcome, new order id.
                    println!(
                        "EXIT_REPLACE: symbol={}, round={}, old_order_id={}, outcome={:?}, new_order_id={}",
                        symbol, exit_loop.round, old_order_id, outcome, new_local_id
                    );

                    let replace_req = OrderRequest {
                        local_id: new_local_id.clone(),
                        security_id: symbol.clone(),
                        side: replace_side,
                        quantity: replace_qty,
                        kind: OrderKind::Market,
                        intent: OrderIntent::Exit,
                        local_seq: self.seq_counter,
                    };

                    let mut new_tracker = OrderTracker::new(replace_req.clone(), new_cid.clone());
                    new_tracker.mark_submitting();
                    let _ = persist_wal(
                        &mut self.wal,
                        &mut self.risk,
                        &mut self.outgoing_events,
                        &new_tracker,
                        "exit_replacement_submit",
                    );
                    self.local_orders.insert(new_local_id.clone(), new_tracker);

                    exit_loop.round += 1;
                    exit_loop.current_local_id = new_local_id.clone();
                    exit_loop.timer_started_at = None;
                    exit_loop.phase = ExitLoopPhase::AwaitingPending;

                    if let Err(err_msg) = self.queue.enqueue_place(replace_req) {
                        if let Some(tracker) = self.local_orders.get_mut(&new_local_id) {
                            tracker.state = OrderState::Rejected;
                            let _ = persist_wal(
                                &mut self.wal,
                                &mut self.risk,
                                &mut self.outgoing_events,
                                tracker,
                                "exit_replacement_enqueue_rejected",
                            );
                        }
                        self.outgoing_events.push_back(ExecEvent::Rejected {
                            local_id: new_local_id.clone(),
                            reason: format!("exit replacement enqueue failed: {err_msg}"),
                            error_class: ErrorClass::OurBug,
                        });
                        exit_loop.phase = ExitLoopPhase::Terminal;
                    } else {
                        queued_replacement = true;
                    }
                }
            }

            self.active_exit_loops.insert(symbol, exit_loop);
        }

        // Dispatch queued replacements only after all exit loops are back in the map
        // so immediate Auth/Rejected/Unknown outcomes update the active loop state.
        if queued_replacement {
            self.process_queue_step();
        }
    }

    /// Execute MAX_DAILY_LOSS breach orchestration using this port's WAL and sequence counter.
    pub fn execute_max_daily_loss_breach(&mut self) -> Vec<ExecEvent> {
        let client = self.client.clone();
        let reconciler = self.reconciler.clone();
        let mut risk = std::mem::replace(
            &mut self.risk,
            RiskController::new(RiskRailsConfig::default()),
        );
        let mut local_orders = std::mem::take(&mut self.local_orders);
        let mut local_positions = std::mem::take(&mut self.local_positions);
        let mut wal = std::mem::replace(&mut self.wal, OrderWal::memory());
        let mut seq_counter = self.seq_counter;
        match self.rt.block_on(async move {
            let evs = reconciler
                .execute_max_daily_loss_breach_with_wal(
                    &client,
                    &mut risk,
                    &mut local_orders,
                    &mut local_positions,
                    Some(&mut wal),
                    Some(&mut seq_counter),
                    crate::exec::reconciler::DEFAULT_BREACH_CANCEL_CONFIRM_TIMEOUT,
                )
                .await;
            (risk, local_orders, local_positions, wal, seq_counter, evs)
        }) {
            Ok((risk, local_orders, local_positions, wal, seq_counter, evs)) => {
                self.risk = risk;
                self.local_orders = local_orders;
                self.local_positions = local_positions;
                self.wal = wal;
                self.seq_counter = self.seq_counter.max(seq_counter);
                self.outgoing_events.extend(evs.clone());
                evs
            }
            Err(err) => {
                let msg = format!("MAX_DAILY_LOSS breach runtime error: {err}");
                self.risk.lock_entries(&msg);
                let ev = ExecEvent::Halt { reason: msg };
                self.outgoing_events.push_back(ev.clone());
                vec![ev]
            }
        }
    }

    /// Snapshot returns open orders, positions, and trades (Section 3).
    pub fn snapshot(&self) -> (Vec<OrderTracker>, BTreeMap<String, i64>) {
        let open_orders = self
            .local_orders
            .values()
            .filter(|o| o.state.is_open_or_pending())
            .cloned()
            .collect();
        (open_orders, self.local_positions.clone())
    }

    /// Drain incoming raw ExecEvents
    pub fn drain_exec_events(&mut self) -> Vec<ExecEvent> {
        self.check_exit_timeouts();
        self.outgoing_events.drain(..).collect()
    }

    /// Drain safety/risk events (`Unknown`, `ExternalChange`, `Halt`) that cannot
    /// be losslessly represented in `algomln::trader::OrderEvent`.
    pub fn drain_safety_events(&mut self) -> Vec<ExecEvent> {
        self.pending_safety_events.drain(..).collect()
    }
}

/// Adapt DhanExecutionPort to the existing 3c ExecutionPort trait (Section 3).
impl ExecutionPort for DhanExecutionPort {
    fn submit(&mut self, r: &algomln::trader::OrderRequest) -> Result<(), PortError> {
        let side = match r.side {
            algomln::trader::Side::Buy => Side::Buy,
            algomln::trader::Side::Sell => Side::Sell,
        };

        let intent = match r.reason {
            algomln::trader::OrderReason::StopLoss
            | algomln::trader::OrderReason::TakeProfit
            | algomln::trader::OrderReason::DailyLossFlatten => OrderIntent::Exit,
            algomln::trader::OrderReason::Rule(_) => OrderIntent::Entry,
        };

        let kind = OrderKind::Market;

        let dhan_req = OrderRequest {
            local_id: r.client_order_id.clone(),
            security_id: r.symbol.clone(),
            side,
            quantity: r.qty,
            kind,
            intent,
            local_seq: self.seq_counter + 1,
        };

        let ref_price_paise = if r.ref_price.is_finite() && r.ref_price > 0.0 {
            Some(crate::exec::normalize::rupees_to_paise_half_up(r.ref_price))
        } else {
            None
        };
        self.submit_order_with_ref_price(dhan_req, ref_price_paise)
            .map(|_| ())
            .map_err(PortError::Message)
    }

    fn cancel(&mut self, id: OrderId) -> Result<(), PortError> {
        self.cancel_order_request(&id).map_err(PortError::Message)
    }

    fn drain_events(&mut self) -> Vec<OrderEvent> {
        self.process_queue_step();
        let exec_evs = self.drain_exec_events();
        let mut order_events = Vec::new();

        for ev in exec_evs {
            match ev {
                ExecEvent::Submitted { local_id, .. } | ExecEvent::Open { local_id, .. } => {
                    if self.acked_orders.insert(local_id.clone()) {
                        order_events.push(OrderEvent::Acked { id: local_id });
                    }
                }
                ExecEvent::Fill {
                    local_id,
                    qty,
                    price_paise,
                    ..
                } => {
                    if price_paise <= 0 {
                        eprintln!(
                            "ERROR: ignoring fill with non-positive price for order {local_id} (qty={qty}, price_paise={price_paise})"
                        );
                        self.pending_safety_events.push_back(ExecEvent::Unknown {
                            local_id,
                            reason: format!("missing fill price for qty {qty}"),
                        });
                        continue;
                    }
                    let price = algomln::trader::paise_to_rupees(price_paise);
                    *self.emitted_fill_qtys.entry(local_id.clone()).or_default() += qty;
                    order_events.push(OrderEvent::PartialFill {
                        id: local_id,
                        qty,
                        price,
                        fees: 0.0,
                    });
                }
                ExecEvent::Filled { local_id } => {
                    if let Some(tracker) = self.local_orders.get(&local_id) {
                        let already_emitted =
                            self.emitted_fill_qtys.get(&local_id).copied().unwrap_or(0);
                        let remaining_unemitted = tracker.order_qty.saturating_sub(already_emitted);
                        if remaining_unemitted > 0 {
                            match tracker.last_avg_price_paise.filter(|&p| p > 0) {
                                Some(price_paise) => {
                                    let price = algomln::trader::paise_to_rupees(price_paise);
                                    *self.emitted_fill_qtys.entry(local_id.clone()).or_default() +=
                                        remaining_unemitted;
                                    order_events.push(OrderEvent::Filled {
                                        id: local_id,
                                        qty: remaining_unemitted,
                                        price,
                                        fees: 0.0,
                                    });
                                }
                                None => {
                                    eprintln!(
                                        "ERROR: filled order {local_id} has {remaining_unemitted} unemitted shares with missing fill price"
                                    );
                                    self.pending_safety_events.push_back(ExecEvent::Unknown {
                                        local_id,
                                        reason: format!(
                                            "filled order missing fill price for {remaining_unemitted} shares"
                                        ),
                                    });
                                }
                            }
                        }
                    }
                }
                ExecEvent::Rejected { local_id, reason, .. } => {
                    order_events.push(OrderEvent::Rejected {
                        id: local_id,
                        reason,
                    });
                }
                ExecEvent::Cancelled { local_id, .. } => {
                    order_events.push(OrderEvent::Cancelled { id: local_id });
                }
                ExecEvent::Expired { local_id, .. } => {
                    order_events.push(OrderEvent::Expired { id: local_id });
                }
                ExecEvent::Unknown { local_id, reason } => {
                    eprintln!("SAFETY: order {local_id} in UNKNOWN state: {reason}");
                    self.risk
                        .lock_entries(&format!("order {local_id} unknown outcome: {reason}"));
                    self.pending_safety_events
                        .push_back(ExecEvent::Unknown { local_id, reason });
                }
                ExecEvent::ExternalChange {
                    security_id,
                    net_qty,
                } => {
                    eprintln!(
                        "SAFETY: external position change for {security_id}: net_qty={net_qty}"
                    );
                    self.pending_safety_events.push_back(ExecEvent::ExternalChange {
                        security_id,
                        net_qty,
                    });
                }
                ExecEvent::Halt { reason } => {
                    eprintln!("SAFETY: HALT received: {reason}");
                    self.risk.lock_entries(&format!("halt: {reason}"));
                    self.pending_safety_events
                        .push_back(ExecEvent::Halt { reason });
                }
            }
        }

        order_events
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::exec::types::ExecutionMode;

    fn make_dry_port() -> DhanExecutionPort {
        let cfg = DhanExecutionPortConfig {
            client_id: "1000000000".into(),
            mode_config: ModeConfig::resolve(ExecutionMode::Dry, None).unwrap(),
            risk_config: RiskRailsConfig::default(),
            wal_path: None,
            tick_sizes_paise: BTreeMap::new(),
            run_tag: "PORTTEST".into(),
            exit_replace_config: ExitReplaceConfig::default(),
        };
        DhanExecutionPort::new(cfg).expect("dry port")
    }

    #[test]
    fn test_drain_events_dedups_ack_preserves_safety_events_and_no_zero_fill() {
        let mut port = make_dry_port();
        let req = OrderRequest {
            local_id: "L-1".into(),
            security_id: "1333".into(),
            side: Side::Buy,
            quantity: 10,
            kind: OrderKind::Market,
            intent: OrderIntent::Entry,
            local_seq: 1,
        };
        port.local_orders
            .insert("L-1".into(), OrderTracker::new(req, "AMLN-T-1".into()));

        port.outgoing_events.push_back(ExecEvent::Submitted {
            local_id: "L-1".into(),
            dhan_order_id: Some("D-1".into()),
        });
        port.outgoing_events.push_back(ExecEvent::Open {
            local_id: "L-1".into(),
            dhan_order_id: "D-1".into(),
        });
        port.outgoing_events.push_back(ExecEvent::Unknown {
            local_id: "L-2".into(),
            reason: "timeout".into(),
        });
        port.outgoing_events.push_back(ExecEvent::ExternalChange {
            security_id: "1333".into(),
            net_qty: 0,
        });
        port.outgoing_events.push_back(ExecEvent::Halt {
            reason: "test halt".into(),
        });
        port.outgoing_events.push_back(ExecEvent::Filled {
            local_id: "L-1".into(),
        });

        let evs = ExecutionPort::drain_events(&mut port);
        // Only one Acked (not two), no Rejected for Unknown, no fake 0.0 Filled.
        assert_eq!(evs, vec![OrderEvent::Acked { id: "L-1".into() }]);
        assert!(port.risk().is_entries_locked());
        let safety = port.drain_safety_events();
        assert!(safety.iter().any(|e| matches!(e, ExecEvent::Unknown { local_id, .. } if local_id == "L-2")));
        assert!(safety.iter().any(|e| matches!(e, ExecEvent::ExternalChange { security_id, .. } if security_id == "1333")));
        assert!(safety.iter().any(|e| matches!(e, ExecEvent::Halt { reason } if reason == "test halt")));
        assert!(safety.iter().any(|e| matches!(e, ExecEvent::Unknown { local_id, reason } if local_id == "L-1" && reason.contains("missing fill price"))));
    }

    #[test]
    fn test_wal_restores_seq_counter_and_fill_accounting() {
        let dir = std::env::temp_dir().join(format!(
            "algomln_wal_restore_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let wal_path = dir.join("orders.wal");
        {
            let mut wal = OrderWal::open(&wal_path).unwrap();
            let req = OrderRequest {
                local_id: "W1".into(),
                security_id: "1333".into(),
                side: Side::Buy,
                quantity: 100,
                kind: OrderKind::Market,
                intent: OrderIntent::Entry,
                local_seq: 42,
            };
            let mut t = OrderTracker::new(req, "AMLN-PORTTEST-0042".into());
            t.state = OrderState::PartiallyFilled;
            t.cum_traded_qty = 40;
            t.seen_trade_ids.insert("TR-1".into());
            t.last_avg_price_paise = Some(25_000);
            t.cum_notional_paise = 1_000_000;
            wal.append(&t).unwrap();
        }
        let cfg = DhanExecutionPortConfig {
            client_id: "1000000000".into(),
            mode_config: ModeConfig::resolve(ExecutionMode::Dry, None).unwrap(),
            risk_config: RiskRailsConfig::default(),
            wal_path: Some(wal_path),
            tick_sizes_paise: BTreeMap::new(),
            run_tag: "PORTTEST".into(),
            exit_replace_config: ExitReplaceConfig::default(),
        };
        let port = DhanExecutionPort::new(cfg).unwrap();
        assert_eq!(port.seq_counter, 42);
        let recovered = port.local_orders().get("W1").expect("recovered W1");
        assert!(recovered.seen_trade_ids.contains("TR-1"));
        assert_eq!(recovered.last_avg_price_paise, Some(25_000));
        assert_eq!(recovered.cum_notional_paise, 1_000_000);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_duplicate_local_id_rejected_without_overwriting_live_order() {
        let mut port = make_dry_port();
        let req1 = OrderRequest {
            local_id: "DUP-1".into(),
            security_id: "1333".into(),
            side: Side::Buy,
            quantity: 10,
            kind: OrderKind::Market,
            intent: OrderIntent::Entry,
            local_seq: 1,
        };
        assert!(port.submit_order(req1).is_ok());
        let orig_cid = port.local_orders()["DUP-1"].correlation_id.clone();

        let req2 = OrderRequest {
            local_id: "DUP-1".into(),
            security_id: "2885".into(),
            side: Side::Sell,
            quantity: 99,
            kind: OrderKind::Market,
            intent: OrderIntent::Entry,
            local_seq: 2,
        };
        let err = port.submit_order(req2).unwrap_err();
        assert!(err.contains("duplicate local_id"));
        assert_eq!(port.local_orders()["DUP-1"].correlation_id, orig_cid);
        assert_eq!(port.local_orders()["DUP-1"].request.quantity, 10);
    }

    #[test]
    fn test_unknown_exit_moves_loop_to_reconciling() {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let mut s = stream;
                let mut buf = [0u8; 4096];
                let _ = s.read(&mut buf);
                let body = r#"{"errorMessage":"timeout"}"#;
                let resp = format!(
                    "HTTP/1.1 500 ERR\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = s.write_all(resp.as_bytes());
                let _ = s.flush();
            }
        });
        let cfg = DhanExecutionPortConfig {
            client_id: "1000000000".into(),
            mode_config: ModeConfig {
                mode: ExecutionMode::Sandbox,
                base_url: format!("http://{addr}/v2"),
                token: Some("tok".into()),
                live_trading_acknowledged: false,
            },
            risk_config: RiskRailsConfig::default(),
            wal_path: None,
            tick_sizes_paise: BTreeMap::new(),
            run_tag: "UNKEXIT".into(),
            exit_replace_config: ExitReplaceConfig::default(),
        };
        // Startup check gets 500 from mock, so construct port in Dry then test via client?
        // Instead spawn a server that returns 200 [] on GET /orders and 500 on POST /orders.
        drop(cfg);
        let listener2 = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr2 = listener2.local_addr().unwrap();
        std::thread::spawn(move || {
            for stream in listener2.incoming().flatten() {
                let mut s = stream;
                let mut buf = [0u8; 4096];
                let n = s.read(&mut buf).unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let (status, body) = if req.starts_with("POST /v2/orders") {
                    (500, r#"{"errorMessage":"timeout"}"#)
                } else {
                    (200, "[]")
                };
                let resp = format!(
                    "HTTP/1.1 {status} OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = s.write_all(resp.as_bytes());
                let _ = s.flush();
            }
        });
        let cfg2 = DhanExecutionPortConfig {
            client_id: "1000000000".into(),
            mode_config: ModeConfig {
                mode: ExecutionMode::Sandbox,
                base_url: format!("http://{addr2}/v2"),
                token: Some("tok".into()),
                live_trading_acknowledged: false,
            },
            risk_config: RiskRailsConfig::default(),
            wal_path: None,
            tick_sizes_paise: BTreeMap::new(),
            run_tag: "UNKEXIT".into(),
            exit_replace_config: ExitReplaceConfig::default(),
        };
        let mut port = DhanExecutionPort::new(cfg2).unwrap();
        let req = OrderRequest {
            local_id: "EX-1".into(),
            security_id: "1333".into(),
            side: Side::Sell,
            quantity: 10,
            kind: OrderKind::Market,
            intent: OrderIntent::Exit,
            local_seq: 1,
        };
        port.submit_order(req).unwrap();
        port.process_queue_step();
        assert_eq!(port.local_orders()["EX-1"].state, OrderState::Unknown);
        assert_eq!(
            port.active_exit_loops()["1333"].phase,
            ExitLoopPhase::Reconciling
        );
    }

    #[test]
    fn port_config_debug_redacts_token() {
        let secret = "super-secret-port-token-abc";
        let cfg = DhanExecutionPortConfig {
            client_id: "1000000000".into(),
            mode_config: ModeConfig {
                mode: ExecutionMode::Live,
                base_url: "https://api.dhan.co/v2".into(),
                token: Some(secret.into()),
                live_trading_acknowledged: true,
            },
            risk_config: RiskRailsConfig::default(),
            wal_path: None,
            tick_sizes_paise: BTreeMap::new(),
            run_tag: "REDACT".into(),
            exit_replace_config: ExitReplaceConfig::default(),
        };
        let dbg = format!("{cfg:?}");
        assert!(!dbg.contains(secret), "Debug leaked token: {dbg}");
        assert!(dbg.contains("[REDACTED]"), "Debug missing [REDACTED]: {dbg}");
    }

    #[test]
    fn test_throttle_backs_off_and_reconciles_by_correlation_before_resend() {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;

        let post_hits = Arc::new(AtomicUsize::new(0));
        let post_hits_srv = Arc::clone(&post_hits);
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let mut s = stream;
                let mut buf = [0u8; 4096];
                let n = s.read(&mut buf).unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let (status, body) = if req.starts_with("POST /v2/orders") {
                    post_hits_srv.fetch_add(1, Ordering::SeqCst);
                    (
                        429,
                        r#"{"errorCode":"DH-904","errorMessage":"rate limited"}"#,
                    )
                } else if req.starts_with("GET /v2/orders/external/") {
                    // Simulate broker already accepting the order on correlation lookup.
                    let cid = req
                        .lines()
                        .next()
                        .unwrap_or("")
                        .split_whitespace()
                        .nth(1)
                        .unwrap_or("")
                        .trim_start_matches("/v2/orders/external/");
                    let json = format!(
                        r#"{{"orderId":"DH-THROT-1","correlationId":"{cid}","orderStatus":"PENDING","quantity":10,"filledQty":0,"remainingQuantity":10}}"#
                    );
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{json}",
                        json.len()
                    );
                    let _ = s.write_all(resp.as_bytes());
                    let _ = s.flush();
                    continue;
                } else {
                    (200, "[]")
                };
                let resp = format!(
                    "HTTP/1.1 {status} OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = s.write_all(resp.as_bytes());
                let _ = s.flush();
            }
        });

        let cfg = DhanExecutionPortConfig {
            client_id: "1000000000".into(),
            mode_config: ModeConfig {
                mode: ExecutionMode::Sandbox,
                base_url: format!("http://{addr}/v2"),
                token: Some("tok".into()),
                live_trading_acknowledged: false,
            },
            risk_config: RiskRailsConfig::default(),
            wal_path: None,
            tick_sizes_paise: BTreeMap::new(),
            run_tag: "THROT".into(),
            exit_replace_config: ExitReplaceConfig::default(),
        };
        let mut port = DhanExecutionPort::new(cfg).unwrap();
        let req = OrderRequest {
            local_id: "T-1".into(),
            security_id: "1333".into(),
            side: Side::Buy,
            quantity: 10,
            kind: OrderKind::Market,
            intent: OrderIntent::Entry,
            local_seq: 1,
        };
        port.submit_order(req).unwrap();
        port.process_queue_step();

        // Must NOT blindly re-enqueue; must schedule >= 1s backoff.
        assert!(port.queue.is_empty());
        assert_eq!(port.pending_throttle_retries.len(), 1);
        assert!(port.queue_backoff_until.is_some());
        assert_eq!(post_hits.load(Ordering::SeqCst), 1);

        // Immediate retry before backoff elapses must not hit POST /orders.
        port.process_queue_step();
        assert_eq!(post_hits.load(Ordering::SeqCst), 1);

        // Once backoff elapses, correlation lookup resolves existing order without resending.
        let past = Instant::now().checked_sub(Duration::from_secs(1)).unwrap();
        port.pending_throttle_retries[0].retry_after = past;
        port.queue_backoff_until = None;
        port.process_queue_step();
        assert_eq!(post_hits.load(Ordering::SeqCst), 1);
        assert_eq!(port.local_orders()["T-1"].state, OrderState::Open);
        assert_eq!(
            port.local_orders()["T-1"].dhan_order_id.as_deref(),
            Some("DH-THROT-1")
        );
    }

    #[test]
    fn test_throttle_reenqueue_daily_cap_marks_rejected_not_stuck_submitting() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let mut s = stream;
                let mut buf = [0u8; 4096];
                let n = s.read(&mut buf).unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let (status, body) = if req.starts_with("POST /v2/orders") {
                    (429, r#"{"errorCode":"DH-904","errorMessage":"throttled"}"#)
                } else if req.starts_with("GET /v2/orders/external/") {
                    (404, "{}")
                } else {
                    (200, "[]")
                };
                let resp = format!(
                    "HTTP/1.1 {status} OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = s.write_all(resp.as_bytes());
                let _ = s.flush();
            }
        });

        let cfg = DhanExecutionPortConfig {
            client_id: "1000000000".into(),
            mode_config: ModeConfig {
                mode: ExecutionMode::Sandbox,
                base_url: format!("http://{addr}/v2"),
                token: Some("tok".into()),
                live_trading_acknowledged: false,
            },
            risk_config: RiskRailsConfig::default(),
            wal_path: None,
            tick_sizes_paise: BTreeMap::new(),
            run_tag: "THROTCAP".into(),
            exit_replace_config: ExitReplaceConfig::default(),
        };
        let mut port = DhanExecutionPort::new(cfg).unwrap();
        let req = OrderRequest {
            local_id: "T-CAP".into(),
            security_id: "1333".into(),
            side: Side::Buy,
            quantity: 10,
            kind: OrderKind::Market,
            intent: OrderIntent::Entry,
            local_seq: 1,
        };
        port.submit_order(req).unwrap();
        port.process_queue_step();

        // Simulate daily counter reaching 95% threshold before retry re-enqueue.
        port.queue.set_daily_count(crate::exec::queue::STOP_ENTRIES_95_PCT);
        port.pending_throttle_retries[0].retry_after =
            Instant::now().checked_sub(Duration::from_secs(1)).unwrap();
        port.queue_backoff_until = None;
        port.process_queue_step();

        assert_eq!(port.local_orders()["T-CAP"].state, OrderState::Rejected);
        let evs = port.drain_exec_events();
        assert!(evs.iter().any(|e| matches!(
            e,
            ExecEvent::Rejected { local_id, error_class: ErrorClass::Throttle, .. } if local_id == "T-CAP"
        )));
    }

    #[test]
    fn test_exit_replacement_failure_updates_active_exit_loop_phase() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let mut s = stream;
                let mut buf = [0u8; 4096];
                let n = s.read(&mut buf).unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let first_line = req.lines().next().unwrap_or("");
                let (status, body) = if first_line.starts_with("POST /v2/orders ") {
                    (
                        400,
                        r#"{"errorCode":"DH-906","errorMessage":"exit rejected"}"#,
                    )
                } else if first_line.starts_with("DELETE /v2/orders/") {
                    (200, r#"{"orderStatus":"CANCELLED"}"#)
                } else if first_line.starts_with("GET /v2/orders/external/") {
                    (
                        200,
                        r#"{"orderId":"DH-EX1","correlationId":"AMLN-EXLOOP-0001","orderStatus":"CANCELLED","quantity":10,"filledQty":0,"remainingQuantity":10}"#,
                    )
                } else if first_line.starts_with("GET /v2/positions ") {
                    (
                        200,
                        r#"[{"securityId":"1333","productType":"INTRADAY","buyQty":10,"sellQty":0,"netQty":10}]"#,
                    )
                } else {
                    (200, "[]")
                };
                let resp = format!(
                    "HTTP/1.1 {status} OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = s.write_all(resp.as_bytes());
                let _ = s.flush();
            }
        });

        let cfg = DhanExecutionPortConfig {
            client_id: "1000000000".into(),
            mode_config: ModeConfig {
                mode: ExecutionMode::Sandbox,
                base_url: format!("http://{addr}/v2"),
                token: Some("tok".into()),
                live_trading_acknowledged: false,
            },
            risk_config: RiskRailsConfig::default(),
            wal_path: None,
            tick_sizes_paise: BTreeMap::new(),
            run_tag: "EXLOOP".into(),
            exit_replace_config: ExitReplaceConfig::default(),
        };
        let mut port = DhanExecutionPort::new(cfg).unwrap();
        let req = OrderRequest {
            local_id: "EX-LOOP-1".into(),
            security_id: "1333".into(),
            side: Side::Sell,
            quantity: 10,
            kind: OrderKind::Limit { price_paise: 10000 },
            intent: OrderIntent::Exit,
            local_seq: 1,
        };
        let cid = port.correlation_gen.generate(1);
        let mut tracker = OrderTracker::new(req, cid);
        tracker.state = OrderState::Open;
        tracker.dhan_order_id = Some("DH-EX1".into());
        port.local_orders.insert("EX-LOOP-1".into(), tracker);
        port.active_exit_loops.insert(
            "1333".into(),
            ActiveExitLoop {
                symbol: "1333".into(),
                original_local_id: "EX-LOOP-1".into(),
                current_local_id: "EX-LOOP-1".into(),
                round: 1,
                timer_started_at: Some(
                    Instant::now().checked_sub(Duration::from_secs(100)).unwrap(),
                ),
                phase: ExitLoopPhase::TimerRunning,
            },
        );

        port.check_exit_timeouts();

        // Replacement order was immediately rejected; loop must be Terminal, not AwaitingPending.
        assert_eq!(
            port.active_exit_loops()["1333"].phase,
            ExitLoopPhase::Terminal
        );
        assert_eq!(
            port.local_orders()["EX-LOOP-1-R2"].state,
            OrderState::Rejected
        );
    }

    #[test]
    fn test_corrupt_wal_line_on_startup_locks_entries_and_emits_halt() {
        use std::io::Write;

        let dir = std::env::temp_dir().join(format!(
            "algomln_port_wal_corrupt_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let wal_path = dir.join("orders.wal");
        {
            let mut f = std::fs::File::create(&wal_path).unwrap();
            writeln!(f, "{{truncated_record").unwrap();
        }
        let cfg = DhanExecutionPortConfig {
            client_id: "1000000000".into(),
            mode_config: ModeConfig::resolve(ExecutionMode::Dry, None).unwrap(),
            risk_config: RiskRailsConfig::default(),
            wal_path: Some(wal_path),
            tick_sizes_paise: BTreeMap::new(),
            run_tag: "WALCORR".into(),
            exit_replace_config: ExitReplaceConfig::default(),
        };
        let mut port = DhanExecutionPort::new(cfg).unwrap();
        assert!(port.risk().is_entries_locked());
        let evs = port.drain_exec_events();
        assert!(evs
            .iter()
            .any(|e| matches!(e, ExecEvent::Halt { reason } if reason.contains("corrupt"))));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_cancel_without_dhan_order_id_never_sends_unknown_or_poisons_order() {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        use std::sync::{Arc, Mutex};

        let delete_paths = Arc::new(Mutex::new(Vec::<String>::new()));
        let delete_paths_srv = Arc::clone(&delete_paths);
        let return_order = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let return_order_srv = Arc::clone(&return_order);

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let mut s = stream;
                let mut buf = [0u8; 4096];
                let n = s.read(&mut buf).unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let first_line = req.lines().next().unwrap_or("");
                let (status, body) = if first_line.starts_with("DELETE /v2/orders/") {
                    let path = first_line.split_whitespace().nth(1).unwrap_or("").to_string();
                    delete_paths_srv.lock().unwrap().push(path);
                    (200, r#"{"orderStatus":"CANCELLED"}"#)
                } else if first_line.starts_with("GET /v2/orders/external/") {
                    if return_order_srv.load(std::sync::atomic::Ordering::SeqCst) {
                        (
                            200,
                            r#"{"orderId":"DH-RES-99","correlationId":"AMLN-CANC-0001","orderStatus":"PENDING","quantity":10,"filledQty":0,"remainingQuantity":10}"#,
                        )
                    } else {
                        (404, "{}")
                    }
                } else {
                    (200, "[]")
                };
                let resp = format!(
                    "HTTP/1.1 {status} OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = s.write_all(resp.as_bytes());
                let _ = s.flush();
            }
        });

        let cfg = DhanExecutionPortConfig {
            client_id: "1000000000".into(),
            mode_config: ModeConfig {
                mode: ExecutionMode::Sandbox,
                base_url: format!("http://{addr}/v2"),
                token: Some("tok".into()),
                live_trading_acknowledged: false,
            },
            risk_config: RiskRailsConfig::default(),
            wal_path: None,
            tick_sizes_paise: BTreeMap::new(),
            run_tag: "CANC".into(),
            exit_replace_config: ExitReplaceConfig::default(),
        };
        let mut port = DhanExecutionPort::new(cfg).unwrap();
        let req = OrderRequest {
            local_id: "C-NO-ID".into(),
            security_id: "1333".into(),
            side: Side::Buy,
            quantity: 10,
            kind: OrderKind::Limit { price_paise: 10000 },
            intent: OrderIntent::Entry,
            local_seq: 1,
        };
        port.submit_order(req).unwrap();
        // Simulate the in-flight window after POST /orders was popped but before orderId arrived.
        let _ = port.queue.pop_next();

        // Case 1: correlation lookup returns 404 -> no DELETE /UNKNOWN, order stays Submitting, entries unlocked.
        let err = port.cancel_order_request("C-NO-ID").unwrap_err();
        assert!(err.contains("not yet assigned"), "unexpected err: {err}");
        port.process_queue_step();
        assert!(delete_paths.lock().unwrap().is_empty());
        assert_eq!(port.local_orders()["C-NO-ID"].state, OrderState::Submitting);
        assert!(!port.risk().is_entries_locked());

        // Case 2: correlation lookup resolves DH-RES-99 -> DELETE /v2/orders/DH-RES-99 sent.
        return_order.store(true, std::sync::atomic::Ordering::SeqCst);
        port.cancel_order_request("C-NO-ID").unwrap();
        port.process_queue_step();
        let deletes = delete_paths.lock().unwrap();
        assert_eq!(deletes.len(), 1);
        assert_eq!(deletes[0], "/v2/orders/DH-RES-99");
    }

    #[test]
    fn test_dry_mode_exit_timeout_does_not_hang_in_awaiting_cancel_confirm() {
        let mut port = make_dry_port();
        let req = OrderRequest {
            local_id: "DRY-EX-1".into(),
            security_id: "1333".into(),
            side: Side::Sell,
            quantity: 10,
            kind: OrderKind::Market,
            intent: OrderIntent::Exit,
            local_seq: 1,
        };
        port.submit_order(req).unwrap();
        port.process_queue_step();
        port.apply_update(&NormalizedOrderUpdate {
            source: crate::exec::normalize::UpdateSource::Rest,
            dhan_order_id: Some("DRY-1".into()),
            correlation_id: Some(port.local_orders()["DRY-EX-1"].correlation_id.clone()),
            status: crate::exec::normalize::NormalizedStatus::Open,
            quantity: 10,
            cum_traded_qty: 0,
            remaining_qty: 10,
            avg_price_paise: None,
            last_traded_price_paise: None,
            side: Some(Side::Sell),
            reject_reason: None,
            update_time: None,
        });
        port.trigger_exit_timeout_for_test("1333");
        port.check_exit_timeouts();
        assert_eq!(port.local_orders()["DRY-EX-1"].state, OrderState::Cancelled);
        assert_eq!(
            port.active_exit_loops()["1333"].phase,
            ExitLoopPhase::Terminal
        );
    }

    #[test]
    fn test_wal_recovery_rebuilds_active_exit_loops() {
        let dir = std::env::temp_dir().join(format!(
            "algomln_wal_exit_loop_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let wal_path = dir.join("orders.wal");
        {
            let mut wal = OrderWal::open(&wal_path).unwrap();
            let req = OrderRequest {
                local_id: "EX-REC-1".into(),
                security_id: "1333".into(),
                side: Side::Sell,
                quantity: 10,
                kind: OrderKind::Limit { price_paise: 10000 },
                intent: OrderIntent::Exit,
                local_seq: 7,
            };
            let mut t = OrderTracker::new(req, "AMLN-EXREC-0007".into());
            t.state = OrderState::Open;
            t.dhan_order_id = Some("DH-EXREC-1".into());
            wal.append(&t).unwrap();
        }
        let cfg = DhanExecutionPortConfig {
            client_id: "1000000000".into(),
            mode_config: ModeConfig::resolve(ExecutionMode::Dry, None).unwrap(),
            risk_config: RiskRailsConfig::default(),
            wal_path: Some(wal_path),
            tick_sizes_paise: BTreeMap::new(),
            run_tag: "EXREC".into(),
            exit_replace_config: ExitReplaceConfig::default(),
        };
        let port = DhanExecutionPort::new(cfg).unwrap();
        let loop_state = port
            .active_exit_loops()
            .get("1333")
            .expect("recovered exit loop");
        assert_eq!(loop_state.current_local_id, "EX-REC-1");
        assert_eq!(loop_state.phase, ExitLoopPhase::TimerRunning);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
