//! In-app resolution of 16-byte River short room handles (`?room=<handle>`),
//! matching `ui/src/short_resolve.rs`.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use ed25519_dalek::VerifyingKey;
use freenet_stdlib::client_api::{ClientRequest, ContractRequest, ContractResponse};
use freenet_stdlib::prelude::ContractInstanceId;

use crate::short_handle::{ShortError, ShortHandle, resolve_state};

/// Web UI parity (`ui/src/short_resolve.rs`): retry once after 7 s, time out at 20 s.
const LOOKUP_RETRY_AFTER: Duration = Duration::from_secs(7);
const FETCH_TIMEOUT: Duration = Duration::from_secs(20);
/// How long after the link was opened `busy` background traffic may hold back its GET, whether the
/// first or one sent again after a reconnect or an error, so a stalled room read or update never
/// starves a short-link lookup up to `FETCH_TIMEOUT`.
const BUSY_GRACE: Duration = Duration::from_secs(5);
/// How long an abandoned GET's unnamed errors are still kept off other requests, matching the
/// node's ~60 s GET retry window (`session.rs::late_reads`).
const LATE_GRACE: Duration = Duration::from_secs(60);
const MAX_SEEN_IDS: usize = 64;

type ShortResolveOutcome = Option<(ShortHandle, Result<VerifyingKey, String>)>;

struct Pending {
    handle: ShortHandle,
    resolver_id: ContractInstanceId,
    asked: bool,
    asked_at: Option<Instant>,
    in_flight: u8,
    sent_once: bool,
    timer_retried: bool,
    error_retried: bool,
    started: Instant,
}

/// Resolves one short room handle at a time against its generation-1 resolver contract.
///
/// A new [`Self::begin`] replaces any prior lookup. Resolver contract IDs sent on the current
/// connection are remembered in `seen_ids` so duplicate or late replies after settle, cancel,
/// or timeout are swallowed instead of reaching the room subscription/update handlers.
#[derive(Default)]
pub struct ShortResolver {
    pending: Option<Pending>,
    seen_ids: VecDeque<ContractInstanceId>,
    late_until: Option<Instant>,
    #[cfg(test)]
    test_timeouts: Option<(Duration, Duration)>,
    #[cfg(test)]
    test_busy_grace: Option<Duration>,
}

impl ShortResolver {
    #[cfg(test)]
    pub(super) fn with_timeouts(retry: Duration, timeout: Duration) -> Self {
        Self {
            pending: None,
            seen_ids: VecDeque::new(),
            late_until: None,
            test_timeouts: Some((retry, timeout)),
            test_busy_grace: None,
        }
    }

    #[cfg(test)]
    pub(super) fn set_timeouts(&mut self, retry: Duration, timeout: Duration) {
        self.test_timeouts = Some((retry, timeout));
    }

    #[cfg(test)]
    pub(super) fn set_busy_grace(&mut self, grace: Duration) {
        self.test_busy_grace = Some(grace);
    }

    fn retry_after(&self) -> Duration {
        #[cfg(test)]
        if let Some((r, _)) = self.test_timeouts {
            return r;
        }
        LOOKUP_RETRY_AFTER
    }

    fn fetch_timeout(&self) -> Duration {
        #[cfg(test)]
        if let Some((_, t)) = self.test_timeouts {
            return t;
        }
        FETCH_TIMEOUT
    }

    fn busy_grace(&self) -> Duration {
        #[cfg(test)]
        if let Some(g) = self.test_busy_grace {
            return g;
        }
        BUSY_GRACE
    }

    fn record_seen(&mut self, id: ContractInstanceId) {
        if !self.seen_ids.contains(&id) {
            if self.seen_ids.len() >= MAX_SEEN_IDS {
                self.seen_ids.pop_front();
            }
            self.seen_ids.push_back(id);
        }
    }

    fn mark_abandoned(&mut self, now: Instant) {
        self.late_until = Some(now + LATE_GRACE);
    }

    /// Start looking up `handle`, replacing any previous pending lookup.
    pub fn begin(&mut self, handle: ShortHandle, now: Instant) {
        if self.pending.as_ref().is_some_and(|p| p.in_flight > 0) {
            self.mark_abandoned(now);
        }
        self.pending = Some(Pending {
            handle,
            resolver_id: handle.resolver_instance_id(),
            asked: false,
            asked_at: None,
            in_flight: 0,
            sent_once: false,
            timer_retried: false,
            error_retried: false,
            started: now,
        });
    }

    /// Cancel any pending lookup. If a GET was already sent on this connection, its grace window
    /// keeps unnamed late errors from being misattributed.
    pub fn cancel(&mut self, now: Instant) {
        if self.pending.as_ref().is_some_and(|p| p.in_flight > 0) {
            self.mark_abandoned(now);
        }
        self.pending = None;
    }

    /// Reset per-connection request tracking on a new WebSocket connection, keeping `started` so
    /// the 20 s total deadline still applies across reconnects.
    pub fn on_connected(&mut self) {
        self.seen_ids.clear();
        self.late_until = None;
        if let Some(p) = &mut self.pending {
            p.asked = false;
            p.asked_at = None;
            p.in_flight = 0;
            p.timer_retried = false;
            p.error_retried = false;
        }
    }

    /// Whether a lookup is currently pending (waiting to send or awaiting a reply).
    pub fn has_pending(&self) -> bool {
        self.pending.is_some()
    }

    /// Whether an active resolver GET is currently awaiting a reply.
    pub fn has_out(&self) -> bool {
        self.pending.as_ref().is_some_and(|p| p.in_flight > 0)
    }

    /// Whether an abandoned resolver GET may still produce an unnamed error on this connection.
    pub fn has_late(&self, now: Instant) -> bool {
        self.late_until.is_some_and(|until| now < until)
    }

    /// Whether any active or recently abandoned resolver GET is in flight on this connection.
    pub fn has_in_flight(&self, now: Instant) -> bool {
        self.has_out() || self.has_late(now)
    }

    /// Advance the pending lookup: enforce `FETCH_TIMEOUT` whether online or offline, send the
    /// GET once the connection is not `busy` or `BUSY_GRACE` has passed, and send one retry after
    /// `LOOKUP_RETRY_AFTER`.
    pub fn tick(
        &mut self,
        now: Instant,
        connected: bool,
        busy: bool,
    ) -> (Vec<ClientRequest<'static>>, ShortResolveOutcome) {
        let mut reqs = Vec::new();
        let retry_after = self.retry_after();
        let fetch_timeout = self.fetch_timeout();
        let busy_grace = self.busy_grace();
        if self
            .pending
            .as_ref()
            .is_some_and(|p| now.duration_since(p.started) >= fetch_timeout)
        {
            let p = self.pending.take().unwrap();
            if p.in_flight > 0 {
                self.mark_abandoned(now);
            }
            let msg = if !connected {
                "Not connected to Freenet. Check your connection and try again."
            } else if !p.sent_once {
                "River is busy with other requests. Try this short link again in a moment."
            } else {
                "Nothing replied about this short link. Check your connection and try again."
            };
            return (reqs, Some((p.handle, Err(msg.to_owned()))));
        }
        if !connected {
            return (reqs, None);
        }
        let Some(p) = &mut self.pending else {
            return (reqs, None);
        };
        if !p.asked {
            if busy && now.duration_since(p.started) < busy_grace {
                return (reqs, None);
            }
            let id = p.resolver_id;
            p.asked = true;
            p.asked_at = Some(now);
            p.in_flight = p.in_flight.saturating_add(1);
            p.sent_once = true;
            self.record_seen(id);
            reqs.push(get_request(id));
            return (reqs, None);
        }
        if !p.timer_retried
            && p.asked_at
                .is_some_and(|t| now.duration_since(t) >= retry_after)
        {
            p.in_flight = p.in_flight.saturating_add(1);
            p.timer_retried = true;
            reqs.push(get_request(p.resolver_id));
        }
        (reqs, None)
    }

    /// Claim and decode a resolver contract response if it matches the pending lookup, or swallow
    /// a late/duplicate reply for any resolver contract already requested on this connection.
    pub fn on_contract_response(
        &mut self,
        resp: &ContractResponse,
        now: Instant,
    ) -> (bool, ShortResolveOutcome) {
        if let Some(p) = &self.pending {
            match resp {
                ContractResponse::GetResponse { key, state, .. } if *key.id() == p.resolver_id => {
                    let handle = p.handle;
                    let remaining = p.in_flight.saturating_sub(1);
                    self.pending = None;
                    if remaining > 0 {
                        // The 7 s retry GET is still out on the node; keep unnamed errors off an
                        // ensuing JoinByLink until its grace window passes.
                        self.mark_abandoned(now);
                    }
                    let res = resolve_state(&handle, state.as_ref())
                        .map_err(describe_short_error)
                        .and_then(|bytes| {
                            VerifyingKey::from_bytes(&bytes).map_err(|_| {
                                "This short link cannot be opened: what it points to is not a room key."
                                    .to_owned()
                            })
                        });
                    return (true, Some((handle, res)));
                }
                ContractResponse::NotFound { instance_id } if *instance_id == p.resolver_id => {
                    let handle = p.handle;
                    let remaining = p.in_flight.saturating_sub(1);
                    self.pending = None;
                    if remaining > 0 {
                        self.mark_abandoned(now);
                    }
                    return (
                        true,
                        Some((
                            handle,
                            Err("This short link isn't registered yet.".to_owned()),
                        )),
                    );
                }
                _ => {}
            }
        }
        let late_match = match resp {
            ContractResponse::GetResponse { key, .. } => self.seen_ids.contains(key.id()),
            ContractResponse::NotFound { instance_id } => self.seen_ids.contains(instance_id),
            _ => false,
        };
        if late_match {
            return (true, None);
        }
        (false, None)
    }

    /// Claim a node error naming the pending resolver contract (or an unnamed error when this
    /// lookup is the only request out), retrying once before failing. Late named errors for a
    /// previously requested resolver contract are swallowed.
    pub fn on_error(
        &mut self,
        error_text: &str,
        unnamed_alone: bool,
        now: Instant,
    ) -> (bool, ShortResolveOutcome) {
        if let Some(p) = &mut self.pending
            && p.in_flight > 0
        {
            let named = error_text.contains(&p.resolver_id.to_string());
            if named || unnamed_alone {
                p.in_flight = p.in_flight.saturating_sub(1);
                if !p.error_retried {
                    p.error_retried = true;
                    if p.in_flight == 0 {
                        p.asked = false;
                        p.asked_at = None;
                    }
                    return (true, None);
                }
                let remaining = p.in_flight;
                let handle = p.handle;
                self.pending = None;
                if remaining > 0 {
                    self.mark_abandoned(now);
                }
                return (
                    true,
                    Some((
                        handle,
                        Err(
                            "Couldn't look up this short link. Check your connection and try again."
                                .to_owned(),
                        ),
                    )),
                );
            }
        }
        if self
            .seen_ids
            .iter()
            .any(|id| error_text.contains(&id.to_string()))
        {
            return (true, None);
        }
        (false, None)
    }
}

fn get_request(id: ContractInstanceId) -> ClientRequest<'static> {
    ClientRequest::ContractOp(ContractRequest::Get {
        key: id,
        return_contract_code: false,
        subscribe: false,
        blocking_subscribe: false,
    })
}

fn describe_short_error(err: ShortError) -> String {
    match err {
        ShortError::BadHandle => {
            "This short link is not valid: it is not spelled the way a short link is.".to_owned()
        }
        ShortError::BadState(_) | ShortError::BadKey => {
            "This short link cannot be opened: what it points to is not a room key.".to_owned()
        }
        ShortError::Mismatch => {
            "This short link cannot be trusted: what it points to does not match the link, so it was not opened."
                .to_owned()
        }
        ShortError::OfficialMismatch => {
            "This short link cannot be trusted: it does not lead to the Official room, so it was not opened."
                .to_owned()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ed25519_dalek::SigningKey;
    use freenet_stdlib::prelude::{CodeHash, ContractKey, WrappedState};

    #[test]
    fn resolves_valid_state_and_rejects_mismatch() {
        let owner = SigningKey::from_bytes(&[42; 32]).verifying_key();
        let handle = ShortHandle::derive(owner.as_bytes());
        let resolver_id = handle.resolver_instance_id();
        let key = ContractKey::from_id_and_code(resolver_id, CodeHash::new([0; 32]));

        let mut r = ShortResolver::default();
        let t0 = Instant::now();
        r.begin(handle, t0);
        let (reqs, settled) = r.tick(t0, true, false);
        assert_eq!(reqs.len(), 1);
        assert!(settled.is_none());
        assert!(r.has_out());

        // Wrong key state is rejected.
        let wrong = SigningKey::from_bytes(&[43; 32]).verifying_key();
        let (claimed, res) = r.on_contract_response(
            &ContractResponse::GetResponse {
                key,
                contract: None,
                state: WrappedState::new(crate::short_handle::minimal_state(wrong.as_bytes())),
            },
            t0,
        );
        assert!(claimed);
        assert!(matches!(res, Some((h, Err(ref e))) if h == handle && e.contains("trusted")));
        assert!(!r.has_out());

        // Late/duplicate reply for a seen resolver id is swallowed silently.
        let (claimed, res) = r.on_contract_response(
            &ContractResponse::GetResponse {
                key,
                contract: None,
                state: WrappedState::new(crate::short_handle::minimal_state(owner.as_bytes())),
            },
            t0,
        );
        assert!(claimed && res.is_none());

        // Valid state resolves to the owner key.
        r.begin(handle, t0);
        let _ = r.tick(t0, true, false);
        let (claimed, res) = r.on_contract_response(
            &ContractResponse::GetResponse {
                key,
                contract: None,
                state: WrappedState::new(crate::short_handle::minimal_state(owner.as_bytes())),
            },
            t0,
        );
        assert!(claimed);
        assert_eq!(res, Some((handle, Ok(owner))));
    }

    #[test]
    fn handles_not_found_retry_timeout_and_errors() {
        let owner = SigningKey::from_bytes(&[55; 32]).verifying_key();
        let handle = ShortHandle::derive(owner.as_bytes());
        let resolver_id = handle.resolver_instance_id();

        let mut r =
            ShortResolver::with_timeouts(Duration::from_millis(5), Duration::from_millis(15));
        let t0 = Instant::now();
        r.begin(handle, t0);
        // Busy defers sending until the connection is free.
        assert!(r.tick(t0, true, true).0.is_empty());
        assert!(!r.has_out());
        assert_eq!(r.tick(t0, true, false).0.len(), 1);

        // Retry after retry_after, then timeout after fetch_timeout.
        assert_eq!(
            r.tick(t0 + Duration::from_millis(6), true, false).0.len(),
            1
        );
        let (reqs, settled) = r.tick(t0 + Duration::from_millis(20), true, false);
        assert!(reqs.is_empty());
        assert!(matches!(settled, Some((h, Err(_))) if h == handle));
        assert!(r.has_late(t0 + Duration::from_millis(20)));
        assert!(r.has_in_flight(t0 + Duration::from_millis(20)));

        // NotFound settles cleanly, and a duplicate NotFound is swallowed.
        r.begin(handle, t0);
        let _ = r.tick(t0, true, false);
        let (claimed, res) = r.on_contract_response(
            &ContractResponse::NotFound {
                instance_id: resolver_id,
            },
            t0,
        );
        assert!(claimed);
        assert!(matches!(res, Some((h, Err(ref e))) if h == handle && e.contains("registered")));
        let (claimed, res) = r.on_contract_response(
            &ContractResponse::NotFound {
                instance_id: resolver_id,
            },
            t0,
        );
        assert!(claimed && res.is_none());

        // Named error retries once, then fails on the second error; late named errors are swallowed.
        r.begin(handle, t0);
        let _ = r.tick(t0, true, false);
        let (claimed, res) = r.on_error(&format!("failed {resolver_id}"), false, t0);
        assert!(claimed && res.is_none());
        assert_eq!(r.tick(t0, true, false).0.len(), 1);
        let (claimed, res) = r.on_error(&format!("failed {resolver_id}"), false, t0);
        assert!(claimed && matches!(res, Some((h, Err(_))) if h == handle));
        let (claimed, res) = r.on_error(&format!("failed {resolver_id}"), false, t0);
        assert!(claimed && res.is_none());
    }

    #[test]
    fn times_out_while_disconnected_and_claims_unnamed_alone_errors() {
        let owner = SigningKey::from_bytes(&[66; 32]).verifying_key();
        let handle = ShortHandle::derive(owner.as_bytes());
        let mut r =
            ShortResolver::with_timeouts(Duration::from_millis(5), Duration::from_millis(15));
        let t0 = Instant::now();
        r.begin(handle, t0);

        // Before timeout while disconnected: keeps waiting.
        let (reqs, settled) = r.tick(t0 + Duration::from_millis(10), false, false);
        assert!(reqs.is_empty() && settled.is_none());
        // Past timeout while disconnected: settles with an error.
        let (reqs, settled) = r.tick(t0 + Duration::from_millis(16), false, false);
        assert!(reqs.is_empty());
        assert!(
            matches!(settled, Some((h, Err(ref e))) if h == handle && e.contains("Not connected"))
        );

        // Reconnect does not reset `started`, so a lookup near its deadline still expires on time.
        let mut r_wall =
            ShortResolver::with_timeouts(Duration::from_millis(80), Duration::from_millis(200));
        let wall_t0 = Instant::now();
        r_wall.begin(handle, wall_t0);
        assert_eq!(r_wall.tick(wall_t0, true, false).0.len(), 1);
        std::thread::sleep(Duration::from_millis(120));
        r_wall.on_connected();
        assert!(!r_wall.has_out());
        let (_, settled) = r_wall.tick(wall_t0 + Duration::from_millis(200), true, false);
        assert!(matches!(settled, Some((h, Err(_))) if h == handle));

        // Unnamed error when `unnamed_alone` is true retries once, then fails.
        r.begin(handle, t0);
        assert_eq!(r.tick(t0, true, false).0.len(), 1);
        let (claimed, res) = r.on_error("EmptyRing", true, t0);
        assert!(claimed && res.is_none());
        assert_eq!(r.tick(t0, true, false).0.len(), 1);
        let (claimed, res) = r.on_error("EmptyRing", true, t0);
        assert!(claimed && matches!(res, Some((h, Err(_))) if h == handle));
    }

    #[test]
    fn cancel_drops_pending_opens_late_window_and_swallows_reply() {
        let owner = SigningKey::from_bytes(&[77; 32]).verifying_key();
        let handle = ShortHandle::derive(owner.as_bytes());
        let resolver_id = handle.resolver_instance_id();
        let key = ContractKey::from_id_and_code(resolver_id, CodeHash::new([0; 32]));

        let mut r = ShortResolver::default();
        let t0 = Instant::now();
        r.begin(handle, t0);
        assert_eq!(r.tick(t0, true, false).0.len(), 1);
        r.cancel(t0);
        assert!(!r.has_out());
        assert!(r.has_late(t0));
        assert!(!r.has_late(t0 + LATE_GRACE));

        let (claimed, res) = r.on_contract_response(
            &ContractResponse::GetResponse {
                key,
                contract: None,
                state: WrappedState::new(crate::short_handle::minimal_state(owner.as_bytes())),
            },
            t0,
        );
        assert!(claimed && res.is_none());
    }

    #[test]
    fn settling_after_retry_keeps_late_window_for_in_flight_second_get() {
        let owner = SigningKey::from_bytes(&[78; 32]).verifying_key();
        let handle = ShortHandle::derive(owner.as_bytes());
        let resolver_id = handle.resolver_instance_id();
        let key = ContractKey::from_id_and_code(resolver_id, CodeHash::new([0; 32]));

        let mut r =
            ShortResolver::with_timeouts(Duration::from_millis(5), Duration::from_millis(50));
        let t0 = Instant::now();
        r.begin(handle, t0);
        assert_eq!(r.tick(t0, true, false).0.len(), 1);
        // 7 s retry fires while the first GET is still out.
        assert_eq!(
            r.tick(t0 + Duration::from_millis(6), true, false).0.len(),
            1
        );
        // First reply settles the lookup; the second GET is still on the node.
        let (claimed, res) = r.on_contract_response(
            &ContractResponse::GetResponse {
                key,
                contract: None,
                state: WrappedState::new(crate::short_handle::minimal_state(owner.as_bytes())),
            },
            t0 + Duration::from_millis(6),
        );
        assert!(claimed);
        assert_eq!(res, Some((handle, Ok(owner))));
        assert!(r.has_late(t0 + Duration::from_millis(6)));
        assert!(r.has_in_flight(t0 + Duration::from_millis(6)));
    }

    #[test]
    fn busy_delay_does_not_cause_back_to_back_retry_and_reports_busy_timeout() {
        let owner = SigningKey::from_bytes(&[79; 32]).verifying_key();
        let handle = ShortHandle::derive(owner.as_bytes());

        let mut r =
            ShortResolver::with_timeouts(Duration::from_millis(5), Duration::from_millis(15));
        let t0 = Instant::now();
        r.begin(handle, t0);
        assert!(
            r.tick(t0 + Duration::from_millis(6), true, true)
                .0
                .is_empty()
        );
        // Once free at +6ms, sends first GET, NOT immediate retry at +7ms.
        assert_eq!(
            r.tick(t0 + Duration::from_millis(6), true, false).0.len(),
            1
        );
        assert!(
            r.tick(t0 + Duration::from_millis(7), true, false)
                .0
                .is_empty(),
            "retry should wait retry_after from when the GET was sent"
        );
        assert_eq!(
            r.tick(t0 + Duration::from_millis(12), true, false).0.len(),
            1
        );

        // If connection stays busy for the entire deadline, timeout says busy rather than nothing replied.
        r.begin(handle, t0);
        assert!(r.tick(t0, true, true).0.is_empty());
        let (_, settled) = r.tick(t0 + Duration::from_millis(16), true, true);
        assert!(
            matches!(settled, Some((h, Err(ref e))) if h == handle && e.contains("busy")),
            "expected busy message, got {settled:?}"
        );
    }

    #[test]
    fn named_error_after_timer_retry_waits_for_second_get() {
        let owner = SigningKey::from_bytes(&[80; 32]).verifying_key();
        let handle = ShortHandle::derive(owner.as_bytes());
        let resolver_id = handle.resolver_instance_id();
        let key = ContractKey::from_id_and_code(resolver_id, CodeHash::new([0; 32]));

        let mut r =
            ShortResolver::with_timeouts(Duration::from_millis(5), Duration::from_millis(50));
        let t0 = Instant::now();
        r.begin(handle, t0);
        assert_eq!(r.tick(t0, true, false).0.len(), 1);
        // 7 s retry sends second GET while first is still out.
        assert_eq!(
            r.tick(t0 + Duration::from_millis(6), true, false).0.len(),
            1
        );
        // First GET returns a named error: second GET is already out, so wait for it instead of failing.
        let (claimed, res) = r.on_error(&format!("failed {resolver_id}"), false, t0);
        assert!(claimed && res.is_none());
        assert!(r.has_out());
        // Second GET succeeds.
        let (claimed, res) = r.on_contract_response(
            &ContractResponse::GetResponse {
                key,
                contract: None,
                state: WrappedState::new(crate::short_handle::minimal_state(owner.as_bytes())),
            },
            t0 + Duration::from_millis(7),
        );
        assert!(claimed);
        assert_eq!(res, Some((handle, Ok(owner))));
        assert!(!r.has_late(t0 + Duration::from_millis(7)));
    }

    #[test]
    fn error_retry_then_timer_retry_leaves_late_window_on_settle() {
        let owner = SigningKey::from_bytes(&[84; 32]).verifying_key();
        let handle = ShortHandle::derive(owner.as_bytes());
        let resolver_id = handle.resolver_instance_id();
        let key = ContractKey::from_id_and_code(resolver_id, CodeHash::new([0; 32]));

        let mut r =
            ShortResolver::with_timeouts(Duration::from_millis(5), Duration::from_millis(50));
        let t0 = Instant::now();
        r.begin(handle, t0);
        assert_eq!(r.tick(t0, true, false).0.len(), 1);
        // First GET errors, scheduling an error retry.
        assert_eq!(
            r.on_error(&format!("failed {resolver_id}"), false, t0),
            (true, None)
        );
        let t1 = t0 + Duration::from_millis(1);
        assert_eq!(r.tick(t1, true, false).0.len(), 1);
        // 7 s timer retry fires while the error retry GET is still out: two GETs are now in flight.
        let t2 = t1 + Duration::from_millis(6);
        assert_eq!(r.tick(t2, true, false).0.len(), 1);
        let (claimed, res) = r.on_contract_response(
            &ContractResponse::GetResponse {
                key,
                contract: None,
                state: WrappedState::new(crate::short_handle::minimal_state(owner.as_bytes())),
            },
            t2,
        );
        assert!(claimed);
        assert_eq!(res, Some((handle, Ok(owner))));
        assert!(
            r.has_late(t2),
            "second GET is still out on the node after settle"
        );
    }

    #[test]
    fn timeout_after_error_retry_while_busy_reports_nothing_replied() {
        let owner = SigningKey::from_bytes(&[85; 32]).verifying_key();
        let handle = ShortHandle::derive(owner.as_bytes());
        let resolver_id = handle.resolver_instance_id();

        let mut r =
            ShortResolver::with_timeouts(Duration::from_millis(5), Duration::from_millis(15));
        let t0 = Instant::now();
        r.begin(handle, t0);
        assert_eq!(r.tick(t0, true, false).0.len(), 1);
        assert_eq!(
            r.on_error(&format!("failed {resolver_id}"), false, t0),
            (true, None)
        );
        let (_, settled) = r.tick(t0 + Duration::from_millis(16), true, true);
        assert!(
            matches!(settled, Some((h, Err(ref e))) if h == handle && e.contains("Nothing replied")),
            "expected Nothing replied after a GET was already sent, got {settled:?}"
        );
    }

    #[test]
    fn error_retry_then_timer_retry_leaves_late_window_on_failure() {
        let owner = SigningKey::from_bytes(&[86; 32]).verifying_key();
        let handle = ShortHandle::derive(owner.as_bytes());
        let resolver_id = handle.resolver_instance_id();

        let mut r =
            ShortResolver::with_timeouts(Duration::from_millis(5), Duration::from_millis(50));
        let t0 = Instant::now();
        r.begin(handle, t0);
        assert_eq!(r.tick(t0, true, false).0.len(), 1);
        assert_eq!(
            r.on_error(&format!("failed {resolver_id}"), false, t0),
            (true, None)
        );
        let t1 = t0 + Duration::from_millis(1);
        assert_eq!(r.tick(t1, true, false).0.len(), 1);
        let t2 = t1 + Duration::from_millis(6);
        assert_eq!(r.tick(t2, true, false).0.len(), 1);
        let (claimed, res) = r.on_error(&format!("failed {resolver_id}"), false, t2);
        assert!(claimed);
        assert!(matches!(res, Some((h, Err(_))) if h == handle));
        assert!(
            r.has_late(t2),
            "second GET is still out on the node after error settle"
        );
    }

    #[test]
    fn begin_while_in_flight_marks_abandoned_and_swallows_old_reply() {
        let owner_a = SigningKey::from_bytes(&[88; 32]).verifying_key();
        let owner_b = SigningKey::from_bytes(&[89; 32]).verifying_key();
        let handle_a = ShortHandle::derive(owner_a.as_bytes());
        let handle_b = ShortHandle::derive(owner_b.as_bytes());
        let key_a =
            ContractKey::from_id_and_code(handle_a.resolver_instance_id(), CodeHash::new([0; 32]));

        let mut r = ShortResolver::default();
        let t0 = Instant::now();
        r.begin(handle_a, t0);
        assert_eq!(r.tick(t0, true, false).0.len(), 1);
        let t1 = t0 + Duration::from_millis(5);
        r.begin(handle_b, t1);
        assert!(r.has_late(t1));
        assert_eq!(r.tick(t1, true, false).0.len(), 1);

        // Late reply for A is swallowed and does not settle B.
        let (claimed, res) = r.on_contract_response(
            &ContractResponse::GetResponse {
                key: key_a,
                contract: None,
                state: WrappedState::new(crate::short_handle::minimal_state(owner_a.as_bytes())),
            },
            t1,
        );
        assert!(claimed && res.is_none());
        assert!(r.has_out());
    }

    #[test]
    fn busy_grace_sends_first_get_even_when_busy_persists() {
        let owner = SigningKey::from_bytes(&[90; 32]).verifying_key();
        let handle = ShortHandle::derive(owner.as_bytes());
        let mut r = ShortResolver::with_timeouts(Duration::from_secs(7), Duration::from_secs(20));
        r.set_busy_grace(Duration::from_millis(20));
        let t0 = Instant::now();
        r.begin(handle, t0);
        assert!(
            r.tick(t0 + Duration::from_millis(10), true, true)
                .0
                .is_empty()
        );
        assert_eq!(
            r.tick(t0 + Duration::from_millis(25), true, true).0.len(),
            1
        );
        assert!(r.has_out());
    }

    /// A GET lost to a reconnect, or one that failed, is sent again by the same rule as the first:
    /// busy traffic holds it back only until `busy_grace` after the link was opened.
    #[test]
    fn busy_grace_applies_to_a_get_sent_again() {
        let owner = SigningKey::from_bytes(&[97; 32]).verifying_key();
        let handle = ShortHandle::derive(owner.as_bytes());
        let error = format!("failed {}", handle.resolver_instance_id());
        let lose = |r: &mut ShortResolver, reconnect: bool, now| {
            if reconnect {
                r.on_connected();
            } else {
                assert_eq!(r.on_error(&error, false, now), (true, None));
            }
        };
        for reconnect in [true, false] {
            let mut r = ShortResolver::default();
            let t0 = Instant::now();
            let at = |secs| t0 + Duration::from_secs(secs);
            r.begin(handle, t0);
            assert_eq!(r.tick(t0, true, false).0.len(), 1);
            lose(&mut r, reconnect, at(1));
            assert!(r.tick(at(4), true, true).0.is_empty());
            assert_eq!(r.tick(at(5), true, true).0.len(), 1);

            // Lost close to the 20 s deadline: there is no time for another wait.
            r.begin(handle, t0);
            assert_eq!(r.tick(t0, true, false).0.len(), 1);
            lose(&mut r, reconnect, at(16));
            assert_eq!(r.tick(at(16), true, true).0.len(), 1);
        }
    }
}
