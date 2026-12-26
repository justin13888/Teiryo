//! One poll task per (provider, account): interval ticks and injected manual
//! triggers share a single loop, so `PollNow` needs no separate code path.

use std::collections::HashMap;
use std::rc::Rc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use chrono::Utc;
use teiryo_core::{
    Account, AccountId, AuthError, Credential, PollEvent, PollId, PollOutcome, PollSchedule,
    PollTrigger, ProbeError, ProviderAdapter, ProviderId,
};
use tokio::sync::{mpsc, watch};

use crate::state::{interval_secs, Daemon};

/// What the config currently says about one account's polling. Delivered over
/// a `watch` rather than captured by value, so a `config.toml` edit reaches a
/// running task instead of waiting for a daemon restart.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Schedule {
    /// Whether this account's provider is polled at all.
    pub enabled: bool,
    /// Base cadence; actual polls jitter ±10% around it.
    pub interval: Duration,
}

/// How much the wait grows with each consecutive rate-limited poll.
const BACKOFF_FACTOR: u32 = 2;

/// Ceiling on a backed-off interval. Past an hour the throttle has stopped
/// being a courtesy to the provider and started being an outage: the user
/// opened teiryo to watch a quota, and a window can roll over entirely inside
/// a longer gap. A `Retry-After` the provider sent itself is still honored
/// beyond this — that is the provider's own answer, not our guess.
const MAX_BACKOFF: Duration = Duration::from_secs(3600);

/// Least time between requests on behalf of *different* accounts of one
/// provider. Each account keeps its own cadence, but they share an address,
/// and several starting or being refreshed together would arrive as a burst.
const ACCOUNT_SPACING: Duration = Duration::from_secs(5);

/// Whose request to each provider was let through last, and when it goes out.
#[derive(Debug, Default)]
pub struct Turns(HashMap<ProviderId, (AccountId, tokio::time::Instant)>);

impl Turns {
    /// Book the next request to `provider` for `account`, and say when it may
    /// go out. An account never waits for itself: how often one account may
    /// ask is its cadence and its backoff, and a poll asked for by hand is
    /// held back by neither.
    fn book(
        &mut self,
        provider: &ProviderId,
        account: &AccountId,
        now: tokio::time::Instant,
    ) -> tokio::time::Instant {
        let at = match self.0.get(provider) {
            Some((last, at)) if last == account => now.max(*at),
            Some((_, at)) => now.max(*at + ACCOUNT_SPACING),
            None => now,
        };
        self.0.insert(provider.clone(), (account.clone(), at));
        at
    }
}

/// Wait until `account` may send its provider a request.
async fn turn(daemon: &Daemon, account: &Account) {
    let at = daemon.state.borrow_mut().turns.book(
        &account.provider,
        &account.id,
        tokio::time::Instant::now(),
    );
    tokio::time::sleep_until(at).await;
}

/// How far a poll got before it produced its outcome.
///
/// Not on the wire, and deliberately not part of [`PollOutcome`]: a client
/// needs to know *what* happened, while the scheduler needs to know *where it
/// stopped*. The two questions have different answers for the same outcome —
/// an `AuthError` raised resolving the local credential and one raised by the
/// provider rejecting it are the same message and entirely different events.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stage {
    /// The local credential could not be resolved, so nothing was sent.
    Credential,
    /// A request reached the provider, or failed trying to.
    Provider,
}

/// One completed poll: its outcome, and how far it got.
#[derive(Debug, Clone, PartialEq)]
struct Polled {
    /// What the client is told.
    outcome: PollOutcome,
    /// What the scheduler reasons about.
    stage: Stage,
}

/// Consecutive rate-limited polls, and the wait they buy.
///
/// A 429 is the provider saying we ask too often. Continuing at the configured
/// cadence would keep the account limited for longer and lose the very
/// readings the cadence exists to collect, so each consecutive rate limit
/// doubles the wait. Any other outcome clears it: the throttle answers the
/// provider's current mood, and must not outlive it.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct Throttle {
    /// Consecutive rate-limited polls; `0` when the last poll was not limited.
    strikes: u32,
    /// The provider's own `Retry-After`, when it sent one.
    retry_after: Option<Duration>,
}

impl Throttle {
    /// Fold in the poll that just finished.
    fn record(&mut self, polled: &Polled) {
        // A poll that stopped at the local credential never reached the
        // provider, so it learned nothing about the provider's mood and must
        // not speak for it — neither adding a strike nor clearing one. Letting
        // it clear one silently discarded a backoff the provider had asked
        // for: 429s built a long wait, the access token then expired, and the
        // next poll failed without sending a byte and reset the strikes. The
        // user re-logged in hours later and the daemon resumed at full cadence
        // straight back into the rate limit it had already been told about.
        if polled.stage == Stage::Credential {
            return;
        }
        match &polled.outcome {
            PollOutcome::RateLimited { retry_after } => {
                self.strikes = self.strikes.saturating_add(1);
                self.retry_after = *retry_after;
            }
            _ => *self = Self::default(),
        }
    }

    /// Whether polls are currently being held back.
    fn is_throttled(self) -> bool {
        self.strikes > 0
    }

    /// The wait before the next scheduled poll, given the configured cadence.
    ///
    /// Never shorter than that cadence — a backoff that polled *more* often
    /// would be backwards — and never shorter than a `Retry-After` the
    /// provider sent, which is its own answer to the same question.
    fn delay(self, base: Duration) -> Duration {
        if self.strikes == 0 {
            return base;
        }
        // 2^31 is the last power that fits the `u32` multiplier, and it is
        // already far past the cap below — so clamping the exponent loses
        // nothing but the overflow.
        let doublings = (self.strikes - 1).min(31);
        // `.max(base)` last, not a `clamp`: a configured cadence already
        // longer than the ceiling is the user's choice, and capping it would
        // make a rate limit speed polling *up*.
        let scaled = base
            .checked_mul(BACKOFF_FACTOR.saturating_pow(doublings))
            .unwrap_or(MAX_BACKOFF)
            .min(MAX_BACKOFF)
            .max(base);
        scaled.max(self.retry_after.unwrap_or_default())
    }
}

/// Ceiling on the wait between re-resolving a credential that last failed to
/// resolve.
///
/// This is not a probe and costs the provider nothing — for the Claude adapter
/// it is a local file read — so it is fast enough to make a re-login feel
/// immediate without being a poll. The wait is the configured cadence when that
/// is shorter, so a user who asked to be polled every 10 s is never told about
/// their new login more slowly than that.
const CREDENTIAL_RECHECK_MAX: Duration = Duration::from_secs(30);

/// First wait before retrying a credential renewal that failed.
const REFRESH_BACKOFF_BASE: Duration = Duration::from_secs(30);

/// Ceiling on that wait. Renewing costs the provider's token endpoint a
/// request, unlike the re-check it rides on, so an outage there is asked
/// about less and less often — but never less than four times an hour, or a
/// recovered endpoint would leave the account dark for most of one.
const REFRESH_BACKOFF_MAX: Duration = Duration::from_secs(15 * 60);

/// When a paused account may next try to renew its credential.
///
/// Separate from the re-check cadence on purpose: re-reading the local store
/// is free and keeps a re-login immediate, while renewing spends a request,
/// so only the latter backs off.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct RefreshBackoff {
    /// Consecutive failed renewals.
    failures: u32,
    /// No renewal before this.
    not_before: Option<tokio::time::Instant>,
    /// The last failure's message, so a repeat is not logged again.
    last_error: Option<String>,
}

impl RefreshBackoff {
    /// Whether a renewal may be attempted at `now`.
    fn due(&self, now: tokio::time::Instant) -> bool {
        self.not_before.is_none_or(|t| now >= t)
    }

    /// The wait the current number of failures buys.
    fn delay(&self) -> Duration {
        let doublings = self.failures.saturating_sub(1).min(16);
        REFRESH_BACKOFF_BASE
            .saturating_mul(1 << doublings)
            .min(REFRESH_BACKOFF_MAX)
    }

    /// Record a failed renewal at `now`. Returns whether its message is new,
    /// which is when it is worth a log line.
    fn failed(&mut self, now: tokio::time::Instant, message: String) -> bool {
        self.failures = self.failures.saturating_add(1);
        self.not_before = Some(now + self.delay());
        let new = self.last_error.as_deref() != Some(message.as_str());
        self.last_error = Some(message);
        new
    }
}

/// What the poll task does next.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Step {
    /// The provider is disabled: wait for config to say otherwise.
    Park,
    /// Poll now, without waiting.
    PollNow,
    /// Re-resolve the credential after this long, renewing it when due. Sends
    /// no probe.
    Recheck {
        /// How long to wait first.
        after: Duration,
    },
    /// Wait this long, then poll.
    Wait {
        /// How long to wait first.
        after: Duration,
    },
}

/// Why the task is or is not polling right now.
///
/// Two facts rather than one, because they answer to different people and
/// neither may overwrite the other: the throttle is the provider's verdict on
/// how often we may ask, and `credential_stale` is the local credential store's
/// verdict on whether we can ask at all.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct Gate {
    /// The provider's rate limit, and the wait it bought.
    throttle: Throttle,
    /// The local credential last failed to resolve, so probing is pointless
    /// until it resolves again.
    credential_stale: bool,
}

/// A change in why the task is polling or not — worth exactly one log line.
///
/// Reported on the edge rather than on the level, because the level is what
/// used to be logged: a stall that lasted three hours wrote a warning for every
/// cycle inside it, and the 180th copy told nobody anything the first had not.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Transition {
    /// The credential stopped resolving; probes are paused until it does.
    Paused,
    /// The credential resolved again; polling resumes.
    Resumed,
    /// The provider began rate limiting; polls are being spaced out.
    Throttled,
}

impl Gate {
    /// Fold in the poll that just finished, reporting the edges it crossed.
    ///
    /// Two, because one poll can cross both: the poll that ends a pause is
    /// often the very one the provider then rate limits — a re-check resumes
    /// as soon as the credential resolves, without waiting out a backoff the
    /// pause did not clear. Reporting only the resumption would leave the long
    /// wait that follows it unexplained.
    fn record(&mut self, polled: &Polled) -> [Option<Transition>; 2] {
        let was_stale = self.credential_stale;
        let was_throttled = self.throttle.is_throttled();
        self.throttle.record(polled);
        self.credential_stale = polled.stage == Stage::Credential;

        let credential = match (was_stale, self.credential_stale) {
            (false, true) => Some(Transition::Paused),
            (true, false) => Some(Transition::Resumed),
            _ => None,
        };
        // Always `None` for a poll that stopped at the credential: that poll
        // leaves the throttle exactly as it was, so there is no edge to cross.
        let throttled =
            (self.throttle.is_throttled() && !was_throttled).then_some(Transition::Throttled);
        [credential, throttled]
    }

    /// A re-check resolved the credential, sending nothing.
    fn credential_ok(&mut self) -> Option<Transition> {
        let recovered = self.credential_stale;
        self.credential_stale = false;
        recovered.then_some(Transition::Resumed)
    }

    /// A parked provider owes nobody anything: it is not being rate limited,
    /// and whatever its credential did last is about to be re-established by
    /// the poll that re-enabling forces.
    fn park(&mut self) {
        *self = Self::default();
    }

    /// The next thing to do. Precedence is load-bearing: a disabled provider
    /// is excluded before the credential is ever considered, so parking is
    /// what stops a disabled account re-checking, rather than a guard
    /// somebody has to remember to write.
    fn next_step(self, schedule: Schedule, poll_immediately: bool) -> Step {
        if !schedule.enabled {
            return Step::Park;
        }
        if poll_immediately {
            return Step::PollNow;
        }
        if self.credential_stale {
            return Step::Recheck {
                after: schedule.interval.min(CREDENTIAL_RECHECK_MAX),
            };
        }
        Step::Wait {
            after: self.throttle.delay(schedule.interval),
        }
    }
}

/// What clients should be told the task is doing for `step`, given the wait
/// it will settle back to once polling normally (`resting`), the jittered
/// wait it is about to sleep (`wait`), and why it is paused if it is. `None`
/// leaves the published value alone because something else owns it.
///
/// The deadline is the one the task will actually sleep to, jitter included,
/// so a client counts down to the real thing instead of guessing from the
/// last poll and the cadence.
///
/// `PollNow` reports polling *now* rather than nothing, because the poll it
/// is about to run is what *wakes* the clients: `record_event` returns every
/// open `AwaitUpdate`, and the TUI's only refresh is that wakeup — it runs no
/// timer of its own. Leaving the published value alone here would hand the
/// client whichever state the previous step wrote, which on the recovery path
/// is a pause. A freshly recovered account would have reported itself paused
/// for a full cadence, having just started polling again.
fn reported_schedule(
    step: Step,
    resting: Duration,
    wait: Duration,
    pause_reason: &str,
) -> Option<PollSchedule> {
    let at = |after: Duration| {
        chrono::Duration::from_std(after)
            .ok()
            .and_then(|d| Utc::now().checked_add_signed(d))
    };
    match step {
        Step::Recheck { .. } => Some(PollSchedule::Paused {
            reason: pause_reason.to_owned(),
            next_recheck_at: at(wait),
        }),
        Step::Wait { after } => Some(PollSchedule::Polling {
            interval_secs: interval_secs(after),
            next_poll_at: at(wait),
        }),
        Step::PollNow => Some(PollSchedule::Polling {
            interval_secs: interval_secs(resting),
            next_poll_at: at(Duration::ZERO),
        }),
        // The config's business: `apply_config` publishes `Disabled` as it
        // parks the task.
        Step::Park => None,
    }
}

/// Keep the latest reason a poll gave for being unable to use its
/// credential, for the pause it starts or prolongs.
fn note_pause_reason(polled: &Polled, reason: &mut String) {
    if polled.stage == Stage::Credential {
        if let Some(message) = polled.outcome.error_message() {
            *reason = message.to_owned();
        }
    }
}

/// Say once what just changed. `paused_since` is the clock the resume line
/// reports against, started here and read here so the two lines cannot drift.
fn log_transition(
    account: &Account,
    transition: Transition,
    schedule: Schedule,
    gate: Gate,
    paused_since: &mut Option<Instant>,
) {
    match transition {
        Transition::Paused => {
            *paused_since = Some(Instant::now());
            tracing::warn!(
                provider = %account.provider,
                account = %account.id,
                recheck_secs = schedule.interval.min(CREDENTIAL_RECHECK_MAX).as_secs(),
                "credential unusable — pausing probes until it resolves"
            );
        }
        Transition::Resumed => {
            tracing::info!(
                provider = %account.provider,
                account = %account.id,
                paused_secs = paused_since.take().map_or(0, |t| t.elapsed().as_secs()),
                "credential resolved — resuming polls"
            );
        }
        Transition::Throttled => {
            tracing::warn!(
                provider = %account.provider,
                account = %account.id,
                strikes = gate.throttle.strikes,
                backoff_secs = gate.throttle.delay(schedule.interval).as_secs(),
                "rate limited — throttling polls"
            );
        }
    }
}

/// Spawn the poll task for one (provider, account). Returns the manual
/// trigger sender; the task itself runs until shutdown. Must be called from
/// within a `tokio::task::LocalSet`.
pub fn spawn_poller(
    daemon: &Daemon,
    adapter: Rc<dyn ProviderAdapter>,
    account: Account,
    mut schedule_rx: watch::Receiver<Schedule>,
) -> mpsc::UnboundedSender<PollTrigger> {
    let (tx, mut rx) = mpsc::unbounded_channel::<PollTrigger>();
    let daemon = daemon.clone();
    let mut shutdown_rx = daemon.shutdown_tx.subscribe();
    tokio::task::spawn_local(async move {
        // Tracked rather than assumed: a provider disabled in config.toml must
        // not poll at startup, and re-enabling one should show a reading
        // immediately rather than after a full interval of nothing. A
        // credential that has just come back sets it for the same reason.
        let mut poll_immediately = true;
        // Rate limiting and credential staleness are properties of the
        // credential, not of the config, so they live with the task rather
        // than travelling over `schedule_rx`.
        let mut gate = Gate::default();
        // When the current pause began, for the one line that reports it.
        let mut paused_since: Option<Instant> = None;
        // How soon a paused account may spend another renewal attempt.
        let mut refresh_backoff = RefreshBackoff::default();
        // Why the account is paused, for clients: the latest failure.
        let mut pause_reason = String::new();
        loop {
            // Whatever ended the pause, the renewals it was rationing are over.
            if !gate.credential_stale {
                refresh_backoff = RefreshBackoff::default();
            }
            // The sender goes when the account does. Checked here because every
            // wait below ends when it goes, and would again at once.
            if schedule_rx.has_changed().is_err() {
                break;
            }
            let schedule = *schedule_rx.borrow_and_update();
            let step = gate.next_step(schedule, poll_immediately);
            // Jittered here, once, so the deadline clients are told is the
            // one slept to below.
            let wait = match step {
                Step::Recheck { after } | Step::Wait { after } => jittered(after),
                Step::Park | Step::PollNow => Duration::ZERO,
            };
            // Published before this iteration's first `.await`: `poll_once`
            // wakes every `AwaitUpdate` client as it records, and a client
            // that got in between would latch the old schedule and not learn
            // better until the next poll — which, while paused, may be hours.
            if let Some(published) = reported_schedule(
                step,
                gate.throttle.delay(schedule.interval),
                wait,
                &pause_reason,
            ) {
                daemon.set_schedule(&account.id, published);
            }
            match step {
                Step::Park => {
                    poll_immediately = true;
                    // Parking ends a pause too, and the edge is still owed a
                    // closing line — seeing the warning and disabling the
                    // provider is a plausible thing to do about it, and that
                    // path would otherwise leave the stall open in the log
                    // forever.
                    if gate.credential_stale {
                        tracing::info!(
                            provider = %account.provider,
                            account = %account.id,
                            paused_secs = paused_since.map_or(0, |t| t.elapsed().as_secs()),
                            "provider disabled while its credential was unusable — pause ended"
                        );
                    }
                    paused_since = None;
                    gate.park();
                    tokio::select! {
                        _ = schedule_rx.changed() => continue,
                        _ = shutdown_rx.changed() => break,
                    }
                }
                Step::PollNow => {
                    poll_immediately = false;
                    let polled =
                        poll_once(&daemon, adapter.as_ref(), &account, PollTrigger::Startup).await;
                    note_pause_reason(&polled, &mut pause_reason);
                    for t in gate.record(&polled).into_iter().flatten() {
                        log_transition(&account, t, schedule, gate, &mut paused_since);
                    }
                }
                // No probe is sent while paused: the credential we hold cannot
                // work, and asking anyway is what used to fill the log with
                // thousands of identical failures over a single expired token.
                // The re-check may spend a renewal, on its own backoff.
                Step::Recheck { .. } => {
                    tokio::select! {
                        // Jittered like a poll, though no request goes out: a
                        // future multi-account Claude reads one file from
                        // several tasks, and recovering them all on the same
                        // tick would fire simultaneous probes.
                        () = tokio::time::sleep(wait) => {
                            match recheck(&daemon, adapter.as_ref(), &account, &mut refresh_backoff).await {
                                Ok(()) => {
                                    if let Some(t) = gate.credential_ok() {
                                        log_transition(&account, t, schedule, gate, &mut paused_since);
                                    }
                                    poll_immediately = true;
                                }
                                Err(Some(reason)) => pause_reason = reason,
                                Err(None) => {}
                            }
                        }
                        // A manual trigger is not held back by the pause: the
                        // user asked for this one, and `poll_once` resolves the
                        // credential itself, so a recovered login clears the
                        // pause through the same path a scheduled poll uses.
                        Some(trigger) = rx.recv() => {
                            let polled = poll_once(&daemon, adapter.as_ref(), &account, trigger).await;
                            note_pause_reason(&polled, &mut pause_reason);
                            for t in gate.record(&polled).into_iter().flatten() {
                                log_transition(&account, t, schedule, gate, &mut paused_since);
                            }
                        }
                        _ = schedule_rx.changed() => {}
                        _ = shutdown_rx.changed() => break,
                    }
                }
                Step::Wait { .. } => {
                    tokio::select! {
                        () = tokio::time::sleep(wait) => {
                            let polled =
                                poll_once(&daemon, adapter.as_ref(), &account, PollTrigger::Scheduled).await;
                            note_pause_reason(&polled, &mut pause_reason);
                            for t in gate.record(&polled).into_iter().flatten() {
                                log_transition(&account, t, schedule, gate, &mut paused_since);
                            }
                        }
                        // A manual trigger is not held back by the throttle:
                        // the user asked for this one, and if it succeeds the
                        // backoff was stale and clears.
                        Some(trigger) = rx.recv() => {
                            let polled = poll_once(&daemon, adapter.as_ref(), &account, trigger).await;
                            note_pause_reason(&polled, &mut pause_reason);
                            for t in gate.record(&polled).into_iter().flatten() {
                                log_transition(&account, t, schedule, gate, &mut paused_since);
                            }
                        }
                        // Re-arms the sleep against the new cadence. A
                        // shortened interval therefore takes effect now, not
                        // after the old (possibly hour-long) one finally
                        // elapses.
                        _ = schedule_rx.changed() => {}
                        _ = shutdown_rx.changed() => break,
                    }
                }
            }
        }
    });
    tx
}

/// Bring one discovered account into service: persist it, seed its health
/// row, replay what the last run learned about it, and start its poll task.
///
/// The one path an account takes into the scheduler, whether discovery found
/// it at startup or on a later re-discovery, so the two cannot drift.
pub fn start_account(daemon: &Daemon, adapter: &Rc<dyn ProviderAdapter>, account: Account) {
    let provider = adapter.id();
    {
        let mut st = daemon.state.borrow_mut();
        if let Err(e) = st.storage.upsert_account(&account) {
            tracing::error!(account = %account.id, error = %e, "failed to persist account");
        }
        st.accounts.push(account.clone());
        st.health
            .entry((provider.clone(), account.id.clone()))
            .or_default();
    }
    // Serve what the last run already learned about this account while the
    // first poll of this run is still in flight.
    daemon.hydrate_account(&account);
    let schedule_rx = daemon.register_poller(&account, adapter.clone());
    let key = (provider, account.id.clone());
    let tx = spawn_poller(daemon, adapter.clone(), account, schedule_rx);
    daemon.state.borrow_mut().pollers.insert(key, tx);
}

/// Take an account out of service: its login is gone, its history stays.
/// Dropping the schedule's sender is what ends the poll task.
fn stop_account(daemon: &Daemon, provider: &str, account: &AccountId) {
    let key = (provider.to_owned(), account.clone());
    let mut st = daemon.state.borrow_mut();
    st.accounts.retain(|a| a.id != *account);
    st.pollers.remove(&key);
    st.schedules.remove(&key);
    st.health.remove(&key);
    st.poll_schedules.remove(account);
}

/// Bring the running accounts of `adapter`'s provider in line with what
/// discovery just answered: start the new ones, stop the ones that are gone,
/// and take over changed labels. Accounts it still has are left running.
///
/// "Not logged in" is an answer, that there are none. Any other error is the
/// absence of one: the store could not be read, which says nothing about the
/// accounts already running, so they are left alone.
pub fn reconcile(
    daemon: &Daemon,
    adapter: &Rc<dyn ProviderAdapter>,
    found: Result<Vec<Account>, AuthError>,
) {
    let provider = adapter.id();
    let error = found.as_ref().err().map(ToString::to_string);
    {
        let mut st = daemon.state.borrow_mut();
        // Logged on the edge, like a credential pause: the same missing login
        // every 30 s for hours says nothing new.
        if let Some(message) = &error {
            if st.discovery_errors.get(&provider) != Some(message) {
                tracing::warn!(provider, error = %message, "account discovery failed");
            }
        }
        match error {
            Some(message) => st.discovery_errors.insert(provider.clone(), message),
            None => st.discovery_errors.remove(&provider),
        };
        // Archived accounts are presented by it too, with no poll task.
        st.presenters.insert(provider.clone(), adapter.clone());
    }
    let found = match found {
        Ok(accounts) => accounts,
        Err(AuthError::NotLoggedIn(_)) => Vec::new(),
        Err(_) => return,
    };
    let running: Vec<Account> = daemon
        .state
        .borrow()
        .accounts
        .iter()
        .filter(|a| a.provider == provider)
        .cloned()
        .collect();
    let mut changed = false;
    for gone in running
        .iter()
        .filter(|a| !found.iter().any(|f| f.id == a.id))
    {
        tracing::info!(provider, account = %gone.id, "account removed — polling stopped");
        stop_account(daemon, &provider, &gone.id);
        changed = true;
    }
    for account in found {
        match running.iter().find(|a| a.id == account.id) {
            Some(known) if *known == account => {}
            Some(_) => {
                daemon.relabel(&account);
                changed = true;
            }
            None => {
                tracing::info!(provider, account = %account.id, "account found — polling");
                start_account(daemon, adapter, account);
                changed = true;
            }
        }
    }
    changed |= daemon.sync_archived(&provider);
    if changed {
        daemon.announce();
    }
}

/// How long to wait between discoveries: the credential re-check's cadence,
/// for the same reason — it is a local read that costs the provider nothing,
/// and a new account should be noticed about as fast as a re-login is.
fn rediscovery_interval(daemon: &Daemon, provider: &str) -> Duration {
    daemon
        .state
        .borrow()
        .config
        .poll_interval(provider)
        .min(CREDENTIAL_RECHECK_MAX)
}

/// Keep re-running discovery for as long as the daemon runs, so accounts are
/// added and removed without a restart.
///
/// A disabled provider waits on the config instead, as its poll tasks park:
/// nobody is going to look at it, and re-enabling it re-discovers at once
/// rather than after a full wait. Must be called from within a
/// `tokio::task::LocalSet`.
pub fn spawn_rediscovery(daemon: &Daemon, adapter: Rc<dyn ProviderAdapter>) {
    let daemon = daemon.clone();
    let mut shutdown_rx = daemon.shutdown_tx.subscribe();
    let mut config_rx = daemon.config_tx.subscribe();
    tokio::task::spawn_local(async move {
        let provider = adapter.id();
        let mut immediately = false;
        loop {
            let enabled = daemon.state.borrow().config.provider_enabled(&provider);
            if !enabled {
                immediately = true;
                tokio::select! {
                    _ = config_rx.changed() => continue,
                    _ = shutdown_rx.changed() => break,
                }
            }
            if !immediately {
                let after = jittered(rediscovery_interval(&daemon, &provider));
                tokio::select! {
                    _ = tokio::time::sleep(after) => {}
                    // A config edit may change the cadence or disable the
                    // provider; re-read both before waiting again.
                    _ = config_rx.changed() => continue,
                    _ = shutdown_rx.changed() => break,
                }
            }
            immediately = false;
            let found = adapter.discover_accounts().await;
            reconcile(&daemon, &adapter, found);
        }
    });
}

/// Run one poll: resolve credential, probe, parse; persist and publish the
/// resulting event whatever the outcome. The result is handed back so the
/// caller can adjust its backoff.
async fn poll_once(
    daemon: &Daemon,
    adapter: &dyn ProviderAdapter,
    account: &Account,
    trigger: PollTrigger,
) -> Polled {
    turn(daemon, account).await;
    let started = Instant::now();
    let polled = poll_outcome(adapter, account).await;
    let event = PollEvent {
        id: PollId::generate(),
        ts: Utc::now(),
        provider: adapter.id(),
        account: account.id.clone(),
        trigger,
        outcome: polled.outcome,
        latency_ms: started.elapsed().as_millis().min(u128::from(u32::MAX)) as u32,
    };
    if let Some(err) = event.outcome.error_message() {
        tracing::warn!(provider = %event.provider, account = %event.account, error = err, "poll failed");
    } else {
        tracing::debug!(provider = %event.provider, account = %event.account, latency_ms = event.latency_ms, "poll ok");
    }
    // An account removed while its poll was under way is not polled any more:
    // what came back, likely "no such login", is nobody's news.
    if daemon.is_polled(account) {
        daemon.record_event(&event);
    }
    Polled {
        outcome: event.outcome,
        stage: polled.stage,
    }
}

async fn poll_outcome(adapter: &dyn ProviderAdapter, account: &Account) -> Polled {
    // The one place a poll stops without reaching the provider. Everything
    // below it has sent a request, whatever it came back with.
    let cred = match resolve_credential(adapter, account).await {
        Ok(c) => c,
        Err(e) => {
            return Polled {
                outcome: PollOutcome::AuthError(e.to_string()),
                stage: Stage::Credential,
            }
        }
    };
    let sent = |outcome| Polled {
        outcome,
        stage: Stage::Provider,
    };
    let mut probed = adapter.probe(account, &cred).await;
    // The provider refused a credential that looked fine locally — revoked,
    // or renewed by someone else since we read it. Renew once and ask again;
    // a second refusal is the provider's answer and is reported as such.
    if let Err(ProbeError::Auth(refused)) = &probed {
        let refused = refused.clone();
        match adapter.refresh_credential(account, Some(&cred)).await {
            Ok(renewed) => probed = adapter.probe(account, &renewed).await,
            Err(AuthError::RefreshUnsupported) => {}
            Err(e) => {
                return sent(PollOutcome::AuthError(format!(
                    "{refused}; renewing the credential failed: {e}"
                )))
            }
        }
    }
    let raw = match probed {
        Ok(r) => r,
        Err(ProbeError::Auth(m)) => return sent(PollOutcome::AuthError(m)),
        Err(ProbeError::RateLimited { retry_after }) => {
            return sent(PollOutcome::RateLimited { retry_after })
        }
        Err(e @ (ProbeError::Network(_) | ProbeError::Provider(_))) => {
            return sent(PollOutcome::NetworkError(e.to_string()))
        }
    };
    match adapter.parse(&raw) {
        Ok(windows) => sent(PollOutcome::Success { windows }),
        Err(e) => sent(PollOutcome::SchemaDrift(e.to_string())),
    }
}

/// The credential to probe with: the adapter's cheap local read, renewed
/// when that read says it has expired. An adapter that cannot renew keeps the
/// error that asked for it, remedy and all.
async fn resolve_credential(
    adapter: &dyn ProviderAdapter,
    account: &Account,
) -> Result<Credential, AuthError> {
    match adapter.credential_for(account).await {
        Err(expired @ AuthError::Expired(_)) => {
            match adapter.refresh_credential(account, None).await {
                Err(AuthError::RefreshUnsupported) => Err(expired),
                other => other,
            }
        }
        other => other,
    }
}

/// One re-check of a paused account: re-read the credential, which is free,
/// and renew it when it has expired and the backoff allows. Sends no probe.
/// `Ok` when the credential is usable again; otherwise the newer reason it is
/// not, or `None` when nothing new was learned (a renewal not yet due).
async fn recheck(
    daemon: &Daemon,
    adapter: &dyn ProviderAdapter,
    account: &Account,
    backoff: &mut RefreshBackoff,
) -> Result<(), Option<String>> {
    match adapter.credential_for(account).await {
        Ok(_) => Ok(()),
        Err(AuthError::Expired(_)) if backoff.due(tokio::time::Instant::now()) => {
            turn(daemon, account).await;
            match adapter.refresh_credential(account, None).await {
                Ok(_) => {
                    tracing::info!(
                        provider = %account.provider,
                        account = %account.id,
                        "credential renewed"
                    );
                    Ok(())
                }
                Err(AuthError::RefreshUnsupported) => Err(None),
                Err(e) => {
                    let message = e.to_string();
                    if backoff.failed(tokio::time::Instant::now(), message.clone()) {
                        tracing::warn!(
                            provider = %account.provider,
                            account = %account.id,
                            error = %message,
                            retry_secs = backoff.delay().as_secs(),
                            "renewing the credential failed"
                        );
                    }
                    Err(Some(message))
                }
            }
        }
        Err(AuthError::Expired(_)) => Err(None),
        Err(e) => Err(Some(e.to_string())),
    }
}

/// Base interval ±10%, recomputed every cycle (§14) so probes don't form a
/// fixed cadence. Randomness source is the subsecond clock — good enough.
fn jittered(base: Duration) -> Duration {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.subsec_nanos())
        .unwrap_or(0) as u64;
    let spread = (base.as_millis() as u64 / 5).max(1); // 20% band
    let offset = nanos % spread;
    let low = base.as_millis() as u64 - spread / 2;
    Duration::from_millis(low + offset)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A rate limit, which by definition reached the provider.
    fn limited(retry_after: Option<u64>) -> Polled {
        reached(PollOutcome::RateLimited {
            retry_after: retry_after.map(Duration::from_secs),
        })
    }

    /// A poll that got a request out to the provider.
    fn reached(outcome: PollOutcome) -> Polled {
        Polled {
            outcome,
            stage: Stage::Provider,
        }
    }

    /// A poll that stopped at the local credential, having sent nothing.
    fn unusable_credential() -> Polled {
        Polled {
            outcome: PollOutcome::AuthError("token expired".into()),
            stage: Stage::Credential,
        }
    }

    const BASE: Duration = Duration::from_secs(180);

    #[test]
    fn an_unlimited_poll_waits_exactly_the_configured_cadence() {
        let mut t = Throttle::default();
        assert_eq!(t.delay(BASE), BASE);
        t.record(&reached(PollOutcome::Success { windows: vec![] }));
        assert!(!t.is_throttled());
        assert_eq!(t.delay(BASE), BASE);
    }

    #[test]
    fn each_consecutive_rate_limit_doubles_the_wait() {
        let mut t = Throttle::default();
        t.record(&limited(None));
        assert_eq!(t.delay(BASE), BASE);
        t.record(&limited(None));
        assert_eq!(t.delay(BASE), BASE * 2);
        t.record(&limited(None));
        assert_eq!(t.delay(BASE), BASE * 4);
    }

    #[test]
    fn the_backoff_stops_growing_at_the_ceiling() {
        let mut t = Throttle::default();
        for _ in 0..64 {
            t.record(&limited(None));
        }
        assert_eq!(t.delay(BASE), MAX_BACKOFF);
        // A cadence already past the ceiling stays where the user put it,
        // and the multiply cannot overflow on the way there.
        let huge = Duration::from_secs(u64::MAX / 2);
        assert_eq!(t.delay(huge), huge);
    }

    /// The throttle exists to poll *less*; a shorter wait would be backwards.
    #[test]
    fn a_backoff_is_never_shorter_than_the_configured_cadence() {
        let mut t = Throttle::default();
        t.record(&limited(Some(5)));
        assert_eq!(t.delay(BASE), BASE);
    }

    /// The provider's own answer wins over ours, in both directions.
    #[test]
    fn a_retry_after_is_honored_even_past_the_ceiling() {
        let mut t = Throttle::default();
        t.record(&limited(Some(7200)));
        assert_eq!(t.delay(BASE), Duration::from_secs(7200));
        assert!(Duration::from_secs(7200) > MAX_BACKOFF);
    }

    /// Otherwise a single 429 would demote an account for the rest of the
    /// daemon's life.
    #[test]
    fn any_other_outcome_clears_the_backoff() {
        let mut t = Throttle::default();
        t.record(&limited(Some(600)));
        t.record(&limited(Some(600)));
        assert!(t.is_throttled());
        t.record(&reached(PollOutcome::NetworkError("down".into())));
        assert!(!t.is_throttled());
        assert_eq!(t.delay(BASE), BASE);
    }

    /// The backoff answers the provider's mood, and only the provider can
    /// change it. A poll that died resolving the local credential sent no
    /// request, so it has no standing to say the rate limit is over — and
    /// clearing it here is how a re-login used to walk straight back into the
    /// 429s the daemon had already been warned about.
    #[test]
    fn a_credential_failure_does_not_clear_a_rate_limit_backoff() {
        let mut t = Throttle::default();
        t.record(&limited(Some(600)));
        t.record(&limited(Some(600)));
        let backed_off = t.delay(BASE);
        assert!(t.is_throttled());

        // Hours of an expired token, none of it addressed to the provider.
        for _ in 0..64 {
            t.record(&unusable_credential());
        }

        assert!(t.is_throttled(), "a local failure spoke for the provider");
        assert_eq!(t.delay(BASE), backed_off, "the backoff moved");
    }

    /// The other half of the same rule: a rejection *from* the provider is the
    /// provider talking, so it clears the strikes like any other reply.
    #[test]
    fn a_provider_rejection_still_clears_a_rate_limit_backoff() {
        let mut t = Throttle::default();
        t.record(&limited(Some(600)));
        assert!(t.is_throttled());
        t.record(&reached(PollOutcome::AuthError("401".into())));
        assert!(!t.is_throttled());
        assert_eq!(t.delay(BASE), BASE);
    }

    /// The edges one poll crossed, in the order they are logged.
    fn edges(crossed: [Option<Transition>; 2]) -> Vec<Transition> {
        crossed.into_iter().flatten().collect()
    }

    fn enabled(interval_secs: u64) -> Schedule {
        Schedule {
            enabled: true,
            interval: Duration::from_secs(interval_secs),
        }
    }

    /// The whole point: a credential that cannot work stops costing the
    /// provider requests. Before this, an expired overnight token bought 180
    /// consecutive probes that could not have succeeded.
    #[test]
    fn an_unusable_credential_rechecks_locally_instead_of_probing() {
        let mut g = Gate::default();
        assert_eq!(
            edges(g.record(&unusable_credential())),
            [Transition::Paused]
        );
        assert_eq!(
            g.next_step(enabled(180), false),
            Step::Recheck {
                after: CREDENTIAL_RECHECK_MAX
            }
        );
    }

    /// A long pause is only tolerable because a re-login ends it, so the
    /// re-check must never be slower than the polling the user asked for.
    #[test]
    fn the_recheck_never_waits_longer_than_the_configured_cadence() {
        let mut g = Gate::default();
        g.record(&unusable_credential());
        assert_eq!(
            g.next_step(enabled(10), false),
            Step::Recheck {
                after: Duration::from_secs(10)
            },
            "a 10 s cadence was slowed to the re-check ceiling"
        );
        assert_eq!(
            g.next_step(enabled(3600), false),
            Step::Recheck {
                after: CREDENTIAL_RECHECK_MAX
            }
        );
    }

    /// Excluded by precedence rather than by a guard inside the re-check.
    #[test]
    fn a_disabled_provider_parks_instead_of_rechecking() {
        let mut g = Gate::default();
        g.record(&unusable_credential());
        let parked = Schedule {
            enabled: false,
            interval: Duration::from_secs(180),
        };
        assert_eq!(g.next_step(parked, false), Step::Park);
        g.park();
        assert_eq!(g, Gate::default(), "parking left state behind");
    }

    /// Recovery is the `Err` → `Ok` edge, and it polls at once rather than
    /// waiting out the cadence the user has already been kept waiting by.
    #[test]
    fn a_resolved_credential_polls_immediately() {
        let mut g = Gate::default();
        g.record(&unusable_credential());
        assert_eq!(g.credential_ok(), Some(Transition::Resumed));
        assert_eq!(g.next_step(enabled(180), true), Step::PollNow);
    }

    /// The edge, not the level. A token the provider rejects still resolves
    /// locally, so re-checking it reports `Ok` forever; treating that as
    /// recovery would poll, get rejected, and poll again on the next re-check.
    #[test]
    fn a_credential_that_never_failed_locally_does_not_trigger_recovery() {
        let mut g = Gate::default();
        assert_eq!(
            edges(g.record(&reached(PollOutcome::AuthError("401".into())))),
            [],
            "a provider rejection was mistaken for a local credential failure"
        );
        assert!(!g.credential_stale);
        for _ in 0..10 {
            assert_eq!(g.credential_ok(), None, "resolving an unpaused credential");
        }
        assert_eq!(
            g.next_step(enabled(180), false),
            Step::Wait {
                after: Duration::from_secs(180)
            },
            "a rejected token should keep polling at cadence, not re-check"
        );
    }

    /// No poll happens while paused, so the account says it is paused — and
    /// why — rather than offering a countdown to a poll that is not coming.
    #[test]
    fn a_stale_credential_reports_a_pause_with_its_reason() {
        let mut g = Gate::default();
        g.record(&unusable_credential());
        let step = g.next_step(enabled(180), false);
        let reported = reported_schedule(step, BASE, Duration::from_secs(30), "token expired");
        let Some(PollSchedule::Paused {
            reason,
            next_recheck_at: Some(at),
        }) = reported
        else {
            panic!("got {reported:?}");
        };
        assert_eq!(reason, "token expired");
        let in_secs = (at - Utc::now()).num_seconds();
        assert!((28..=30).contains(&in_secs), "re-check in {in_secs}s");
    }

    /// The deadline published is the wait actually slept, jitter included.
    #[test]
    fn a_polling_account_reports_the_deadline_it_sleeps_to() {
        let reported = reported_schedule(
            Step::Wait { after: BASE },
            BASE,
            Duration::from_secs(170),
            "",
        );
        let Some(PollSchedule::Polling {
            interval_secs,
            next_poll_at: Some(at),
        }) = reported
        else {
            panic!("got {reported:?}");
        };
        assert_eq!(interval_secs, 180);
        let in_secs = (at - Utc::now()).num_seconds();
        assert!((168..=170).contains(&in_secs), "next poll in {in_secs}s");
    }

    /// The poll that ends a pause is the one that wakes every client, and the
    /// value standing at that moment is the pause. Leaving it alone would hand
    /// a freshly recovered account "paused" for a whole cadence, because the
    /// TUI refreshes on poll events and runs no timer of its own.
    #[test]
    fn the_poll_that_ends_a_pause_publishes_the_cadence_it_returns_to() {
        let mut g = Gate::default();
        g.record(&unusable_credential());
        assert!(
            matches!(
                reported_schedule(g.next_step(enabled(180), false), BASE, BASE, "x"),
                Some(PollSchedule::Paused { .. })
            ),
            "a paused account should say so"
        );

        g.credential_ok();
        let step = g.next_step(enabled(180), true);
        assert_eq!(step, Step::PollNow);
        assert!(
            matches!(
                reported_schedule(
                    step,
                    g.throttle.delay(enabled(180).interval),
                    Duration::ZERO,
                    "x"
                ),
                Some(PollSchedule::Polling {
                    interval_secs: 180,
                    next_poll_at: Some(_)
                })
            ),
            "recovery left the client believing it paused"
        );
    }

    /// The half that already worked, kept working: a countdown that reflects
    /// the backoff rather than hitting zero and sitting there.
    #[test]
    fn a_throttled_account_still_reports_its_backed_off_cadence() {
        let mut g = Gate::default();
        g.record(&limited(None));
        g.record(&limited(None));
        let step = g.next_step(enabled(180), false);
        assert_eq!(step, Step::Wait { after: BASE * 2 });
        assert!(matches!(
            reported_schedule(step, BASE * 2, BASE * 2, ""),
            Some(PollSchedule::Polling {
                interval_secs: 360,
                ..
            })
        ));
    }

    /// One line in, one line out — however long the stall lasts between them.
    #[test]
    fn a_pause_is_reported_once_in_and_once_out() {
        let mut g = Gate::default();
        assert_eq!(
            edges(g.record(&unusable_credential())),
            [Transition::Paused]
        );
        for _ in 0..64 {
            assert_eq!(
                edges(g.record(&unusable_credential())),
                [],
                "repeated pause"
            );
        }
        assert_eq!(
            edges(g.record(&reached(PollOutcome::Success { windows: vec![] }))),
            [Transition::Resumed]
        );
        assert_eq!(
            edges(g.record(&reached(PollOutcome::Success { windows: vec![] }))),
            [],
            "repeated recovery"
        );
    }

    /// The poll that ends a pause is a likely candidate to be rate limited: a
    /// re-check resumes the moment the credential resolves, without waiting out
    /// a backoff the pause deliberately did not clear. Both edges are crossed
    /// at once, and reporting only the resumption would leave the long wait
    /// that immediately follows it unexplained.
    #[test]
    fn a_resumption_the_provider_then_limits_reports_both() {
        let mut g = Gate::default();
        g.record(&unusable_credential());
        assert_eq!(
            edges(g.record(&limited(None))),
            [Transition::Resumed, Transition::Throttled],
            "one of the two edges was swallowed"
        );
    }

    /// Likewise for the rate limit, which used to warn on every cycle.
    #[test]
    fn a_rate_limit_is_reported_once_however_long_it_lasts() {
        let mut g = Gate::default();
        assert_eq!(edges(g.record(&limited(None))), [Transition::Throttled]);
        for _ in 0..64 {
            assert_eq!(edges(g.record(&limited(None))), [], "repeated throttle");
        }
    }

    #[test]
    fn jitter_stays_within_ten_percent() {
        let base = Duration::from_secs(60);
        for _ in 0..100 {
            let j = jittered(base);
            assert!(j >= Duration::from_secs(54), "{j:?}");
            assert!(j <= Duration::from_secs(66), "{j:?}");
        }
    }

    /// A provider whose discovery always fails, counting its attempts.
    struct NoLogin {
        discoveries: std::sync::atomic::AtomicU32,
    }

    #[async_trait::async_trait]
    impl teiryo_core::Authenticator for NoLogin {
        async fn discover_accounts(&self) -> Result<Vec<Account>, teiryo_core::AuthError> {
            self.discoveries
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            Err(teiryo_core::AuthError::NotLoggedIn("log in first".into()))
        }
        async fn credential_for(
            &self,
            _account: &Account,
        ) -> Result<teiryo_core::Credential, teiryo_core::AuthError> {
            Err(teiryo_core::AuthError::NotLoggedIn("log in first".into()))
        }
    }

    #[async_trait::async_trait]
    impl teiryo_core::Prober for NoLogin {
        async fn probe(
            &self,
            _account: &Account,
            _cred: &teiryo_core::Credential,
        ) -> Result<teiryo_core::RawResponse, ProbeError> {
            Err(ProbeError::Network("never polled".into()))
        }
    }

    impl teiryo_core::QuotaParser for NoLogin {
        fn parse(
            &self,
            _raw: &teiryo_core::RawResponse,
        ) -> Result<Vec<teiryo_core::QuotaWindow>, teiryo_core::ParseError> {
            Ok(Vec::new())
        }
    }

    impl teiryo_core::WindowPresenter for NoLogin {
        fn render_hint(&self, _window: &teiryo_core::QuotaWindow) -> teiryo_core::RenderHint {
            teiryo_core::RenderHint {
                style: teiryo_core::BarStyle::Percent,
                warn_threshold: 0.8,
                critical_threshold: 0.95,
                note: None,
            }
        }
    }

    impl ProviderAdapter for NoLogin {
        fn id(&self) -> String {
            "stub".into()
        }
    }

    /// A config edit during the re-discovery wait restarts the wait against
    /// the new cadence: shortening the interval takes effect now, not after
    /// the old wait finally elapses.
    #[tokio::test(start_paused = true)]
    async fn a_config_edit_restarts_the_rediscovery_wait_at_the_new_cadence() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let storage = teiryo_core::Storage::open_in_memory().unwrap();
                let daemon = Daemon::new(storage, "config.toml".into(), vec!["stub".into()]);
                let adapter = Rc::new(NoLogin {
                    discoveries: std::sync::atomic::AtomicU32::new(0),
                });
                // The default 180 s cadence caps the wait at 30 s (27-33 s
                // jittered).
                spawn_rediscovery(&daemon, adapter.clone());

                tokio::time::sleep(Duration::from_secs(5)).await;
                assert_eq!(
                    adapter
                        .discoveries
                        .load(std::sync::atomic::Ordering::Relaxed),
                    0,
                    "waited less than 27 s"
                );

                // Down to the 10 s floor: the next attempt is 9-11 s from now,
                // well before the old wait would have ended at 27-33 s.
                daemon.apply_config(crate::config::parse("poll_interval_secs = 10\n").unwrap());
                tokio::time::sleep(Duration::from_secs(8)).await;
                assert_eq!(
                    adapter
                        .discoveries
                        .load(std::sync::atomic::Ordering::Relaxed),
                    0,
                    "fired before the new wait"
                );
                tokio::time::sleep(Duration::from_secs(4)).await;
                assert_eq!(
                    adapter
                        .discoveries
                        .load(std::sync::atomic::Ordering::Relaxed),
                    1,
                    "the wait was not restarted at the new cadence"
                );

                daemon.shutdown_tx.send_replace(true);
            })
            .await;
    }

    /// How [`Renewing`] answers a refresh.
    #[derive(Clone)]
    enum Renewal {
        /// Issue this token, which `credential_for` then returns too.
        Issue(&'static str),
        /// Fail transiently.
        Fail,
        /// The adapter cannot refresh.
        Unsupported,
    }

    /// An adapter whose stored token may be expired, refusable by the
    /// provider, and renewable — the shape of a Claude login overnight.
    struct Renewing {
        /// The token `credential_for` returns; `None` reads as expired.
        stored: std::sync::Mutex<Option<&'static str>>,
        /// A token the provider refuses with a 401.
        refused: Option<&'static str>,
        renewal: std::sync::Mutex<Renewal>,
        reads: std::sync::atomic::AtomicU32,
        refreshes: std::sync::atomic::AtomicU32,
        probes: std::sync::atomic::AtomicU32,
    }

    impl Renewing {
        fn new(stored: Option<&'static str>, renewal: Renewal) -> Self {
            Self {
                stored: std::sync::Mutex::new(stored),
                refused: None,
                renewal: std::sync::Mutex::new(renewal),
                reads: Default::default(),
                refreshes: Default::default(),
                probes: Default::default(),
            }
        }
        fn count(counter: &std::sync::atomic::AtomicU32) -> u32 {
            counter.load(std::sync::atomic::Ordering::Relaxed)
        }
    }

    fn token_of(cred: &Credential) -> String {
        use secrecy::ExposeSecret;
        match cred {
            Credential::OAuthToken(t) => t.expose_secret().to_owned(),
            other => panic!("unexpected {other:?}"),
        }
    }

    #[async_trait::async_trait]
    impl teiryo_core::Authenticator for Renewing {
        async fn discover_accounts(&self) -> Result<Vec<Account>, AuthError> {
            Ok(vec![renewing_account()])
        }
        async fn credential_for(&self, _account: &Account) -> Result<Credential, AuthError> {
            self.reads
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            match *self.stored.lock().unwrap() {
                Some(t) => Ok(Credential::OAuthToken(t.into())),
                None => Err(AuthError::Expired(
                    "token is past its expiry; run `x`".into(),
                )),
            }
        }
        async fn refresh_credential(
            &self,
            _account: &Account,
            _rejected: Option<&Credential>,
        ) -> Result<Credential, AuthError> {
            let renewal = self.renewal.lock().unwrap().clone();
            if !matches!(renewal, Renewal::Unsupported) {
                self.refreshes
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
            match renewal {
                Renewal::Issue(t) => {
                    *self.stored.lock().unwrap() = Some(t);
                    Ok(Credential::OAuthToken(t.into()))
                }
                Renewal::Fail => Err(AuthError::Store("token endpoint returned 503".into())),
                Renewal::Unsupported => Err(AuthError::RefreshUnsupported),
            }
        }
    }

    #[async_trait::async_trait]
    impl teiryo_core::Prober for Renewing {
        async fn probe(
            &self,
            _account: &Account,
            cred: &Credential,
        ) -> Result<teiryo_core::RawResponse, ProbeError> {
            self.probes
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            if self.refused == Some(token_of(cred).as_str()) {
                return Err(ProbeError::Auth("usage endpoint returned 401".into()));
            }
            Ok(teiryo_core::RawResponse {
                status: 200,
                headers: vec![],
                body: Vec::new(),
                fetched_at: Utc::now(),
            })
        }
    }

    impl teiryo_core::QuotaParser for Renewing {
        fn parse(
            &self,
            _raw: &teiryo_core::RawResponse,
        ) -> Result<Vec<teiryo_core::QuotaWindow>, teiryo_core::ParseError> {
            Ok(Vec::new())
        }
    }

    impl teiryo_core::WindowPresenter for Renewing {
        fn render_hint(&self, _window: &teiryo_core::QuotaWindow) -> teiryo_core::RenderHint {
            teiryo_core::RenderHint {
                style: teiryo_core::BarStyle::Percent,
                warn_threshold: 0.8,
                critical_threshold: 0.95,
                note: None,
            }
        }
    }

    impl ProviderAdapter for Renewing {
        fn id(&self) -> String {
            "stub".into()
        }
    }

    fn renewing_account() -> Account {
        Account {
            id: teiryo_core::AccountId::from("stub:default"),
            provider: "stub".into(),
            label: "default".into(),
        }
    }

    /// Start `adapter`'s one account at the 10 s cadence floor and let its
    /// startup poll land.
    async fn start_renewing(adapter: &Rc<Renewing>) -> Daemon {
        let storage = teiryo_core::Storage::open_in_memory().unwrap();
        let daemon = Daemon::new(storage, "config.toml".into(), vec!["stub".into()]);
        daemon.apply_config(crate::config::parse("poll_interval_secs = 10\n").unwrap());
        let dyn_adapter: Rc<dyn ProviderAdapter> = adapter.clone();
        start_account(&daemon, &dyn_adapter, renewing_account());
        tokio::time::sleep(Duration::from_millis(10)).await;
        daemon
    }

    fn last_outcome(daemon: &Daemon) -> PollOutcome {
        daemon
            .watch_tx
            .borrow()
            .as_ref()
            .expect("a poll was published")
            .outcome
            .clone()
    }

    /// The overnight case this all exists for: the stored token has expired,
    /// and the daemon renews it itself instead of pausing until `claude` runs.
    #[tokio::test(start_paused = true)]
    async fn an_expired_credential_is_renewed_and_the_poll_goes_through() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let adapter = Rc::new(Renewing::new(None, Renewal::Issue("fresh")));
                let daemon = start_renewing(&adapter).await;
                assert!(
                    matches!(last_outcome(&daemon), PollOutcome::Success { .. }),
                    "got {:?}",
                    last_outcome(&daemon)
                );
                assert_eq!(Renewing::count(&adapter.refreshes), 1);
                assert_eq!(Renewing::count(&adapter.probes), 1);
                daemon.shutdown_tx.send_replace(true);
            })
            .await;
    }

    /// A token the provider refuses is renewed once and the probe retried
    /// with the new one — not reported as a failure.
    #[tokio::test(start_paused = true)]
    async fn a_refused_credential_is_renewed_and_probed_once_more() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let adapter = Rc::new(Renewing {
                    refused: Some("revoked"),
                    ..Renewing::new(Some("revoked"), Renewal::Issue("fresh"))
                });
                let daemon = start_renewing(&adapter).await;
                assert!(
                    matches!(last_outcome(&daemon), PollOutcome::Success { .. }),
                    "got {:?}",
                    last_outcome(&daemon)
                );
                assert_eq!(Renewing::count(&adapter.refreshes), 1);
                assert_eq!(Renewing::count(&adapter.probes), 2);
                daemon.shutdown_tx.send_replace(true);
            })
            .await;
    }

    /// Falsifier for the test above: when renewing fails too, the refusal
    /// is reported with both reasons, and there is no third request.
    #[tokio::test(start_paused = true)]
    async fn a_refusal_that_cannot_be_renewed_reports_both_reasons() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let adapter = Rc::new(Renewing {
                    refused: Some("revoked"),
                    ..Renewing::new(Some("revoked"), Renewal::Fail)
                });
                let daemon = start_renewing(&adapter).await;
                let PollOutcome::AuthError(message) = last_outcome(&daemon) else {
                    panic!("got {:?}", last_outcome(&daemon));
                };
                assert!(message.contains("401"), "{message}");
                assert!(message.contains("503"), "{message}");
                assert_eq!(Renewing::count(&adapter.probes), 1);
                daemon.shutdown_tx.send_replace(true);
            })
            .await;
    }

    /// While renewing keeps failing the account stays paused, re-reading the
    /// store every re-check but spending renewals ever more rarely — and the
    /// moment one succeeds, polling resumes with no user action at all.
    #[tokio::test(start_paused = true)]
    async fn failed_renewals_back_off_and_a_later_success_resumes_polling() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let adapter = Rc::new(Renewing::new(None, Renewal::Fail));
                let daemon = start_renewing(&adapter).await;
                assert!(matches!(last_outcome(&daemon), PollOutcome::AuthError(_)));

                // Five minutes paused at a 10 s re-check: ~30 reads, but the
                // renewals double from 30 s — the startup poll's, then at
                // ~10 s, ~40 s, ~100 s, ~220 s.
                tokio::time::sleep(Duration::from_secs(300)).await;
                let reads = Renewing::count(&adapter.reads);
                let refreshes = Renewing::count(&adapter.refreshes);
                assert!(reads >= 25, "re-checks stopped re-reading: {reads}");
                assert!(
                    (4..=6).contains(&refreshes),
                    "renewals did not back off: {refreshes} in 300 s"
                );
                assert_eq!(Renewing::count(&adapter.probes), 0, "probed while paused");

                // The endpoint recovers. The backoff never exceeds 15 min, so
                // the account is polling again within that and one re-check.
                *adapter.renewal.lock().unwrap() = Renewal::Issue("fresh");
                tokio::time::sleep(REFRESH_BACKOFF_MAX + Duration::from_secs(12)).await;
                assert!(
                    matches!(last_outcome(&daemon), PollOutcome::Success { .. }),
                    "got {:?}",
                    last_outcome(&daemon)
                );
                daemon.shutdown_tx.send_replace(true);
            })
            .await;
    }

    /// An adapter that cannot renew keeps its own error, remedy included,
    /// rather than a generic "cannot renew".
    #[tokio::test(start_paused = true)]
    async fn an_adapter_that_cannot_renew_reports_its_own_expiry() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let adapter = Rc::new(Renewing::new(None, Renewal::Unsupported));
                let daemon = start_renewing(&adapter).await;
                let PollOutcome::AuthError(message) = last_outcome(&daemon) else {
                    panic!("got {:?}", last_outcome(&daemon));
                };
                assert!(message.contains("run `x`"), "{message}");
                daemon.shutdown_tx.send_replace(true);
            })
            .await;
    }

    #[test]
    fn the_renewal_backoff_doubles_up_to_its_ceiling() {
        let now = tokio::time::Instant::now();
        let mut b = RefreshBackoff::default();
        assert!(b.due(now));
        assert!(b.failed(now, "x".into()), "a first failure is news");
        assert_eq!(b.delay(), REFRESH_BACKOFF_BASE);
        assert!(!b.due(now + Duration::from_secs(29)));
        assert!(b.due(now + Duration::from_secs(30)));
        assert!(!b.failed(now, "x".into()), "a repeat is not news");
        assert_eq!(b.delay(), REFRESH_BACKOFF_BASE * 2);
        for _ in 0..40 {
            b.failed(now, "x".into());
        }
        assert_eq!(b.delay(), REFRESH_BACKOFF_MAX);
        assert!(b.failed(now, "y".into()), "a different failure is news");
    }

    /// A provider whose accounts and discovery errors the test sets.
    struct Roster {
        found: std::sync::Mutex<Result<Vec<Account>, AuthError>>,
        probed: std::sync::Mutex<Vec<(String, tokio::time::Instant)>>,
    }

    impl Roster {
        fn of(ids: &[&str]) -> Rc<Self> {
            Rc::new(Self {
                found: std::sync::Mutex::new(Ok(ids.iter().map(|id| member(id)).collect())),
                probed: std::sync::Mutex::default(),
            })
        }

        fn now(&self, found: Result<Vec<Account>, AuthError>) {
            *self.found.lock().unwrap() = found;
        }

        /// Which accounts were probed since the last call, in order.
        fn take_probed(&self) -> Vec<(String, tokio::time::Instant)> {
            std::mem::take(&mut *self.probed.lock().unwrap())
        }
    }

    fn member(id: &str) -> Account {
        Account {
            id: AccountId::from(id),
            provider: "roster".into(),
            label: format!("label of {id}"),
        }
    }

    #[async_trait::async_trait]
    impl teiryo_core::Authenticator for Roster {
        async fn discover_accounts(&self) -> Result<Vec<Account>, AuthError> {
            self.found.lock().unwrap().clone()
        }
        async fn credential_for(&self, _: &Account) -> Result<Credential, AuthError> {
            Ok(Credential::ApiKey(secrecy::SecretString::from("key")))
        }
    }

    #[async_trait::async_trait]
    impl teiryo_core::Prober for Roster {
        async fn probe(
            &self,
            account: &Account,
            _: &Credential,
        ) -> Result<teiryo_core::RawResponse, ProbeError> {
            self.probed
                .lock()
                .unwrap()
                .push((account.id.0.clone(), tokio::time::Instant::now()));
            Err(ProbeError::Network("offline".into()))
        }
    }

    impl teiryo_core::QuotaParser for Roster {
        fn parse(
            &self,
            _: &teiryo_core::RawResponse,
        ) -> Result<Vec<teiryo_core::QuotaWindow>, teiryo_core::ParseError> {
            Ok(Vec::new())
        }
    }

    impl teiryo_core::WindowPresenter for Roster {
        fn render_hint(&self, _: &teiryo_core::QuotaWindow) -> teiryo_core::RenderHint {
            unreachable!("no windows are ever reported")
        }
    }

    impl ProviderAdapter for Roster {
        fn id(&self) -> String {
            "roster".into()
        }
    }

    /// Run `test` against a daemon that has discovered `roster` and keeps
    /// re-discovering it.
    async fn with_roster<F: std::future::Future<Output = ()>>(
        roster: Rc<Roster>,
        test: impl FnOnce(Daemon) -> F,
    ) {
        tokio::task::LocalSet::new()
            .run_until(async {
                let storage = teiryo_core::Storage::open_in_memory().unwrap();
                let daemon = Daemon::new(storage, "config.toml".into(), vec!["roster".into()]);
                let adapter: Rc<dyn ProviderAdapter> = roster.clone();
                reconcile(&daemon, &adapter, adapter.discover_accounts().await);
                spawn_rediscovery(&daemon, adapter);
                test(daemon.clone()).await;
                daemon.shutdown_tx.send_replace(true);
            })
            .await;
    }

    fn running(daemon: &Daemon) -> Vec<String> {
        let mut ids: Vec<_> = daemon
            .state
            .borrow()
            .accounts
            .iter()
            .map(|a| a.id.0.clone())
            .collect();
        ids.sort();
        ids
    }

    fn ids(probed: &[(String, tokio::time::Instant)]) -> std::collections::BTreeSet<&str> {
        probed.iter().map(|(id, _)| id.as_str()).collect()
    }

    const FEW_POLLS: Duration = Duration::from_secs(600);

    #[tokio::test(start_paused = true)]
    async fn accounts_come_and_go_without_a_restart() {
        let roster = Roster::of(&["a", "b"]);
        with_roster(roster.clone(), |daemon| async move {
            tokio::time::sleep(FEW_POLLS).await;
            assert_eq!(ids(&roster.take_probed()), ["a", "b"].into());
            let generation = daemon.config_state().generation;

            roster.now(Ok(vec![member("b"), member("c")]));
            tokio::time::sleep(Duration::from_secs(40)).await;
            assert_eq!(running(&daemon), ["b", "c"]);
            assert!(
                daemon.config_state().generation > generation,
                "clients were not told"
            );
            roster.take_probed();
            tokio::time::sleep(FEW_POLLS).await;
            assert_eq!(ids(&roster.take_probed()), ["b", "c"].into());

            // And back again: its task is a new one.
            roster.now(Ok(vec![member("a")]));
            tokio::time::sleep(FEW_POLLS).await;
            assert_eq!(running(&daemon), ["a"]);
            assert!(ids(&roster.take_probed()).contains("a"));
        })
        .await;
    }

    /// An unchanged answer must not restart anything: a restarted task polls
    /// at once, so a leak here would poll on every discovery.
    #[tokio::test(start_paused = true)]
    async fn finding_the_same_accounts_again_changes_nothing() {
        let roster = Roster::of(&["a"]);
        with_roster(roster.clone(), |daemon| async move {
            let generation = daemon.config_state().generation;
            tokio::time::sleep(Duration::from_secs(1800)).await;
            let polls = roster.take_probed().len();
            assert!(
                (9..=12).contains(&polls),
                "{polls} polls in 1800 s at 180 s"
            );
            assert_eq!(daemon.config_state().generation, generation);
        })
        .await;
    }

    #[tokio::test(start_paused = true)]
    async fn only_a_clear_answer_removes_accounts() {
        let roster = Roster::of(&["a"]);
        with_roster(roster.clone(), |daemon| async move {
            roster.now(Err(AuthError::Store("disk trouble".into())));
            tokio::time::sleep(FEW_POLLS).await;
            assert_eq!(running(&daemon), ["a"], "an unreadable store ended polling");
            assert!(daemon.state.borrow().discovery_errors["roster"].contains("disk trouble"));

            roster.now(Err(AuthError::NotLoggedIn("none".into())));
            tokio::time::sleep(Duration::from_secs(40)).await;
            assert!(running(&daemon).is_empty());
        })
        .await;
    }

    #[tokio::test(start_paused = true)]
    async fn a_new_label_is_taken_over_without_a_new_poll() {
        let roster = Roster::of(&["a"]);
        with_roster(roster.clone(), |daemon| async move {
            tokio::time::sleep(Duration::from_secs(1)).await;
            roster.take_probed();
            let renamed = Account {
                label: "home".into(),
                ..member("a")
            };
            roster.now(Ok(vec![renamed.clone()]));
            tokio::time::sleep(Duration::from_secs(40)).await;
            assert_eq!(
                daemon.state.borrow().accounts,
                std::slice::from_ref(&renamed)
            );
            assert_eq!(daemon.state.borrow().storage.accounts().unwrap(), [renamed]);
            assert!(roster.take_probed().is_empty());
        })
        .await;
    }

    #[test]
    fn accounts_take_turns_and_never_wait_for_themselves() {
        let (p, q) = ("p".to_owned(), "q".to_owned());
        let (a, b) = (AccountId::from("a"), AccountId::from("b"));
        let now = tokio::time::Instant::now();
        let mut turns = Turns::default();
        assert_eq!(turns.book(&p, &a, now), now);
        assert_eq!(turns.book(&p, &a, now), now, "waited for itself");
        assert_eq!(turns.book(&p, &b, now), now + ACCOUNT_SPACING);
        assert_eq!(turns.book(&p, &a, now), now + ACCOUNT_SPACING * 2);
        assert_eq!(turns.book(&q, &b, now), now, "providers are separate");
        let later = now + ACCOUNT_SPACING * 9;
        assert_eq!(turns.book(&p, &b, later), later, "an old turn still held");
    }

    /// At startup every account is due at once, and so they are when a client
    /// refreshes them all.
    #[tokio::test(start_paused = true)]
    async fn polls_of_several_accounts_are_spread_out() {
        let roster = Roster::of(&["a", "b", "c"]);
        with_roster(roster.clone(), |daemon| async move {
            let spread_out = |probed: Vec<(String, tokio::time::Instant)>| {
                assert_eq!(ids(&probed), ["a", "b", "c"].into());
                assert_eq!(probed.len(), 3);
                for pair in probed.windows(2) {
                    let gap = pair[1].1 - pair[0].1;
                    assert!(gap >= ACCOUNT_SPACING, "{gap:?} apart");
                }
            };
            tokio::time::sleep(Duration::from_secs(15)).await;
            spread_out(roster.take_probed());
            for tx in daemon.state.borrow().pollers.values() {
                tx.send(PollTrigger::Manual {
                    client: teiryo_core::ClientKind::Tui,
                })
                .unwrap();
            }
            tokio::time::sleep(Duration::from_secs(20)).await;
            spread_out(roster.take_probed());
        })
        .await;
    }

    /// An account goes from polled to archived and back with its login, and
    /// one that was never polled is not worth a row.
    #[tokio::test(start_paused = true)]
    async fn an_account_without_a_login_is_archived_if_it_has_a_history() {
        let roster = Roster::of(&["a", "b"]);
        with_roster(roster.clone(), |daemon| async move {
            tokio::time::sleep(FEW_POLLS).await;
            let never_polled = member("c");
            daemon
                .state
                .borrow()
                .storage
                .upsert_account(&never_polled)
                .unwrap();
            let schedules = |daemon: &Daemon| -> Vec<(String, bool)> {
                daemon
                    .status(None, None)
                    .into_iter()
                    .map(|s| (s.account.id.0, s.schedule == PollSchedule::Archived))
                    .collect()
            };

            roster.now(Ok(vec![member("b")]));
            tokio::time::sleep(Duration::from_secs(40)).await;
            assert_eq!(
                schedules(&daemon),
                [("b".to_owned(), false), ("a".to_owned(), true)]
            );
            // `a` failed every poll, and is no longer failing: it is not polled.
            let health = daemon.provider_health();
            let a = health[0].accounts.iter().find(|h| h.account.0 == "a");
            assert_eq!(a.unwrap().consecutive_failures, 0);

            // Asking for a poll of it says why there is none.
            let refusal = crate::server::poll_now(&daemon, "roster", Some(&AccountId::from("a")));
            assert!(
                matches!(&refusal, teiryo_core::Response::Err(_, why) if why.contains("archived")),
                "{refusal:?}"
            );

            // Renamed by `teiryod account label`, which writes the database.
            let renamed = Account {
                label: "old".into(),
                ..member("a")
            };
            daemon
                .state
                .borrow()
                .storage
                .upsert_account(&renamed)
                .unwrap();
            let generation = daemon.config_state().generation;
            tokio::time::sleep(Duration::from_secs(40)).await;
            assert_eq!(daemon.state.borrow().archived, [renamed]);
            assert!(daemon.config_state().generation > generation);

            roster.now(Ok(vec![member("a"), member("b")]));
            tokio::time::sleep(Duration::from_secs(40)).await;
            assert!(daemon.state.borrow().archived.is_empty());
            assert_eq!(running(&daemon), ["a", "b"]);
        })
        .await;
    }
}
