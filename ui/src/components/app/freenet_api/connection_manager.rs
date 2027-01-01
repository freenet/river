//! The WebSocket connection to the local Freenet node.
//!
//! Two things are kept apart here. [`control`] is what the synchronizer and the
//! watchdog decide with (is a connection up? which attempt does a socket
//! callback belong to?), updated synchronously at the moment of each decision.
//! `SYNC_STATUS` and the retained error report are only what the pill shows,
//! written through [`set_sync_status`](crate::components::app::set_sync_status),
//! which defers. A deferred display write therefore never delays a decision,
//! and a callback from a replaced socket can change neither.

/// Connection control state: the current connection attempt and its phase.
pub mod control {
    use std::sync::atomic::{AtomicU32, AtomicU64, AtomicU8, Ordering};

    /// Identifies one call of `initialize_connection`, allocated before its
    /// socket exists, so every callback that socket fires can say which
    /// attempt it belongs to.
    pub type AttemptId = u64;

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum Phase {
        Disconnected,
        Connecting,
        Connected,
        /// The attempt (or its socket) reported an error. Not connected: the
        /// next room pass reconnects, as a status of `Error` always made it do.
        Failed,
    }

    impl Phase {
        const fn to_u8(self) -> u8 {
            match self {
                Phase::Disconnected => 0,
                Phase::Connecting => 1,
                Phase::Connected => 2,
                Phase::Failed => 3,
            }
        }

        fn from_u8(v: u8) -> Self {
            match v {
                1 => Phase::Connecting,
                2 => Phase::Connected,
                3 => Phase::Failed,
                _ => Phase::Disconnected,
            }
        }
    }

    /// Atomics so it is usable from callbacks without a borrow; the UI is
    /// single-threaded, so `SeqCst` costs nothing and keeps reasoning simple.
    pub struct ConnectionControl {
        attempt: AtomicU64,
        phase: AtomicU8,
        /// The newest attempt whose auth token the node rejected (0: none).
        auth_rejected_attempt: AtomicU64,
        /// Attempts rejected that way since the node last answered one.
        auth_rejections: AtomicU32,
    }

    // Attempts begin and end only in the WASM connection manager.
    #[cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]
    impl ConnectionControl {
        pub const fn new() -> Self {
            Self {
                attempt: AtomicU64::new(0),
                phase: AtomicU8::new(Phase::Disconnected.to_u8()),
                auth_rejected_attempt: AtomicU64::new(0),
                auth_rejections: AtomicU32::new(0),
            }
        }

        /// A new attempt begins: it becomes the current one, `Connecting`.
        pub fn begin_attempt(&self) -> AttemptId {
            let id = self.attempt.fetch_add(1, Ordering::SeqCst) + 1;
            self.phase
                .store(Phase::Connecting.to_u8(), Ordering::SeqCst);
            id
        }

        pub fn current_attempt(&self) -> AttemptId {
            self.attempt.load(Ordering::SeqCst)
        }

        pub fn is_current(&self, attempt: AttemptId) -> bool {
            self.current_attempt() == attempt
        }

        pub fn phase(&self) -> Phase {
            Phase::from_u8(self.phase.load(Ordering::SeqCst))
        }

        pub fn is_connected(&self) -> bool {
            self.phase() == Phase::Connected
        }

        /// A decision about `attempt` (its socket's callback, its timeout):
        /// applies only while that attempt is current. Returns whether it did.
        pub fn set_phase_for(&self, attempt: AttemptId, phase: Phase) -> bool {
            if !self.is_current(attempt) {
                return false;
            }
            self.phase.store(phase.to_u8(), Ordering::SeqCst);
            true
        }

        /// A decision the message loop makes about whatever connection is
        /// current (a loss it is acting on, an unsupported operation).
        pub fn set_phase(&self, phase: Phase) {
            self.phase.store(phase.to_u8(), Ordering::SeqCst);
        }

        /// The node rejected `attempt`'s auth token: the attempt is `Failed`.
        /// Returns how many attempts in a row that makes, or `None` if there is
        /// nothing to do: the attempt was replaced, or already rejected.
        pub fn note_auth_rejected(&self, attempt: AttemptId) -> Option<u32> {
            if self.auth_rejected_attempt.load(Ordering::SeqCst) == attempt
                || !self.set_phase_for(attempt, Phase::Failed)
            {
                return None;
            }
            self.auth_rejected_attempt.store(attempt, Ordering::SeqCst);
            Some(self.auth_rejections.fetch_add(1, Ordering::SeqCst) + 1)
        }

        /// The node answered `attempt`, so it accepts the token. An open socket
        /// alone does not say that: the rejection comes after it.
        pub fn note_answered(&self, attempt: AttemptId) {
            if self.is_current(attempt) && !self.auth_rejected() {
                self.auth_rejections.store(0, Ordering::SeqCst);
            }
        }

        /// Whether the current attempt ended in an auth rejection, whose report
        /// says more than a bare "Disconnected".
        pub fn auth_rejected(&self) -> bool {
            self.auth_rejected_attempt.load(Ordering::SeqCst) == self.current_attempt()
                && self.current_attempt() != 0
        }
    }

    impl Default for ConnectionControl {
        fn default() -> Self {
            Self::new()
        }
    }

    /// What River does about a rejected auth token.
    #[cfg_attr(not(target_arch = "wasm32"), allow(dead_code))] // the WASM socket callbacks only
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(super) enum AuthResponse {
        /// The gateway shell reloads itself, and River with it.
        WaitForShell,
        /// River is the top-level page, so it reloads itself.
        ReloadSelf,
        /// No reload has come, or it did not help.
        AskForRefresh,
    }

    /// `rejections` is [`ConnectionControl::note_auth_rejected`]'s count. A
    /// second one in the same page means no reload has come yet: it may be
    /// slow, or the shell may have reached its limit.
    #[cfg_attr(not(target_arch = "wasm32"), allow(dead_code))] // the WASM socket callbacks only
    pub(super) fn auth_rejection_response(framed: bool, rejections: u32) -> AuthResponse {
        match (framed, rejections) {
            (_, 2..) => AuthResponse::AskForRefresh,
            (true, _) => AuthResponse::WaitForShell,
            (false, _) => AuthResponse::ReloadSelf,
        }
    }

    /// Which report a failure of the current attempt shows, given its phase
    /// just before. An attempt's FIRST failure explains it: the close that
    /// follows the connect timeout (which closes the socket), and the timeout
    /// that follows a refused socket's close, keep it. A close before the
    /// socket ever opened is a failed connect, not a dropped connection.
    #[cfg_attr(not(target_arch = "wasm32"), allow(dead_code))] // the WASM socket callbacks only
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(super) enum FailureReport {
        /// Keep the report already shown for this attempt.
        Keep,
        /// "WebSocket connection failed or timed out".
        ConnectFailed,
        /// The report for the error itself ("Connection closed", …).
        AsReported,
    }

    /// For an error or close from the attempt's socket.
    #[cfg_attr(not(target_arch = "wasm32"), allow(dead_code))] // the WASM socket callbacks only
    fn socket_failure_report(phase_before: Phase, is_close: bool) -> FailureReport {
        match (phase_before, is_close) {
            (Phase::Failed, true) => FailureReport::Keep,
            (Phase::Connecting, true) => FailureReport::ConnectFailed,
            _ => FailureReport::AsReported,
        }
    }

    /// What an error or close from `attempt`'s socket does. A replaced
    /// attempt's does nothing at all: no phase change, no report, no loss.
    /// Otherwise the attempt is `Failed` at once, `report` is asked for the
    /// report [`socket_failure_report`] chooses (never with `Keep`), and a
    /// close (`is_close`, read from the error's structure) queues one
    /// `lose`, even when the report is kept. Returns whether the failure was
    /// the current attempt's.
    #[cfg_attr(not(target_arch = "wasm32"), allow(dead_code))] // the WASM socket callbacks only
    pub(super) fn dispatch_socket_failure(
        control: &ConnectionControl,
        attempt: AttemptId,
        is_close: bool,
        report: impl FnOnce(FailureReport),
        lose: impl FnOnce(),
    ) -> bool {
        let phase_before = control.phase();
        if !control.set_phase_for(attempt, Phase::Failed) {
            return false;
        }
        match socket_failure_report(phase_before, is_close) {
            FailureReport::Keep => {}
            chosen => report(chosen),
        }
        if is_close {
            lose();
        }
        true
    }

    /// For the connect timeout.
    #[cfg_attr(not(target_arch = "wasm32"), allow(dead_code))] // the WASM socket callbacks only
    pub(super) fn timeout_failure_report(phase_before: Phase) -> FailureReport {
        if phase_before == Phase::Failed {
            FailureReport::Keep
        } else {
            FailureReport::ConnectFailed
        }
    }

    static CONTROL: ConnectionControl = ConnectionControl::new();

    /// The page's connection control.
    pub fn get() -> &'static ConnectionControl {
        &CONTROL
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn a_replaced_attempt_cannot_change_the_phase() {
            let control = ConnectionControl::new();
            assert_eq!(control.phase(), Phase::Disconnected);
            let first = control.begin_attempt();
            assert_eq!(control.phase(), Phase::Connecting);
            assert!(control.set_phase_for(first, Phase::Failed));
            let second = control.begin_attempt();
            assert_ne!(first, second);
            assert!(control.set_phase_for(second, Phase::Connected));
            assert!(control.is_connected());
            // The first socket's late close or timeout.
            assert!(!control.set_phase_for(first, Phase::Failed));
            assert!(
                control.is_connected(),
                "a stale callback took the connection down"
            );
        }

        #[test]
        fn a_framed_page_never_reloads_itself_for_a_rejected_token() {
            use AuthResponse::*;
            assert_eq!(auth_rejection_response(true, 1), WaitForShell);
            assert_eq!(auth_rejection_response(false, 1), ReloadSelf);
            for framed in [true, false] {
                assert_eq!(auth_rejection_response(framed, 2), AskForRefresh);
                assert_eq!(auth_rejection_response(framed, 9), AskForRefresh);
            }
        }

        #[test]
        fn auth_rejections_count_once_per_attempt_until_the_node_answers() {
            let control = ConnectionControl::new();
            assert!(!control.auth_rejected());
            let first = control.begin_attempt();
            assert_eq!(control.note_auth_rejected(first), Some(1));
            assert_eq!(control.phase(), Phase::Failed);
            assert!(control.auth_rejected());
            // The same socket again: nothing new, and no answer on it counts.
            assert_eq!(control.note_auth_rejected(first), None);
            control.note_answered(first);

            // Opening the next socket does not mean its token was accepted.
            let second = control.begin_attempt();
            assert!(control.set_phase_for(second, Phase::Connected));
            assert!(
                !control.auth_rejected(),
                "this attempt was not rejected yet"
            );
            control.note_answered(first);
            assert_eq!(control.note_auth_rejected(second), Some(2));

            let third = control.begin_attempt();
            assert_eq!(control.note_auth_rejected(second), None, "replaced");
            assert_eq!(control.phase(), Phase::Connecting);
            control.note_answered(third);
            let fourth = control.begin_attempt();
            assert_eq!(control.note_auth_rejected(fourth), Some(1));
        }

        #[test]
        fn an_attempts_first_failure_explains_it() {
            // Refused: the socket closes before it opens, then the timeout.
            assert_eq!(
                socket_failure_report(Phase::Connecting, true),
                FailureReport::ConnectFailed
            );
            assert_eq!(timeout_failure_report(Phase::Failed), FailureReport::Keep);
            // Hung: the timeout, then the close it causes.
            assert_eq!(
                timeout_failure_report(Phase::Connecting),
                FailureReport::ConnectFailed
            );
            assert_eq!(
                socket_failure_report(Phase::Failed, true),
                FailureReport::Keep
            );
            // A connection that was up and then closed.
            assert_eq!(
                socket_failure_report(Phase::Connected, true),
                FailureReport::AsReported
            );
            // Any other socket error says what it was.
            assert_eq!(
                socket_failure_report(Phase::Connected, false),
                FailureReport::AsReported
            );
            assert_eq!(
                socket_failure_report(Phase::Failed, false),
                FailureReport::AsReported
            );
        }

        /// What one socket failure did: the reports it asked for, the
        /// losses it queued, and whether it was the current attempt's.
        #[derive(Debug, PartialEq)]
        struct Effects {
            reports: Vec<FailureReport>,
            losses: usize,
            applied: bool,
        }

        /// Feeds a browser `WebApi` payload, analysed as production analyses
        /// it, to the production dispatcher.
        fn fail(
            control: &ConnectionControl,
            attempt: AttemptId,
            payload: serde_json::Value,
        ) -> Effects {
            let parts = crate::components::app::freenet_api::error_report::analyse_browser_payload(
                &payload,
            );
            let mut reports = Vec::new();
            let mut losses = 0;
            let applied = dispatch_socket_failure(
                control,
                attempt,
                parts.is_connection_closed,
                |report| reports.push(report),
                || losses += 1,
            );
            Effects {
                reports,
                losses,
                applied,
            }
        }

        fn close() -> serde_json::Value {
            serde_json::json!({"error": "connection closed", "source": "close"})
        }

        fn connected() -> (ConnectionControl, AttemptId) {
            let control = ConnectionControl::new();
            let attempt = control.begin_attempt();
            assert!(control.set_phase_for(attempt, Phase::Connected));
            (control, attempt)
        }

        #[test]
        fn a_request_that_mentions_a_close_queues_no_loss() {
            let (control, attempt) = connected();
            let effects = fail(
                &control,
                attempt,
                serde_json::json!({
                    "error": "WebSocket is not open (state: CLOSED)",
                    "origin": "send precondition check",
                    "request": "ContractOp(Put { state: \"connection closed\" })",
                }),
            );
            assert_eq!(
                effects,
                Effects {
                    reports: vec![FailureReport::AsReported],
                    losses: 0,
                    applied: true,
                }
            );
            assert_eq!(control.phase(), Phase::Failed);
        }

        #[test]
        fn a_close_of_the_current_connection_queues_one_loss() {
            let (control, attempt) = connected();
            assert_eq!(
                fail(&control, attempt, close()),
                Effects {
                    reports: vec![FailureReport::AsReported],
                    losses: 1,
                    applied: true,
                }
            );
            assert_eq!(control.phase(), Phase::Failed);
        }

        #[test]
        fn a_close_before_the_socket_opened_is_a_failed_connect() {
            let control = ConnectionControl::new();
            let attempt = control.begin_attempt();
            assert_eq!(
                fail(&control, attempt, close()),
                Effects {
                    reports: vec![FailureReport::ConnectFailed],
                    losses: 1,
                    applied: true,
                }
            );
            assert_eq!(control.phase(), Phase::Failed);
        }

        #[test]
        fn a_close_after_a_failure_keeps_its_report_and_still_queues_a_loss() {
            let control = ConnectionControl::new();
            let attempt = control.begin_attempt();
            // The connect timeout already explained this attempt.
            assert!(control.set_phase_for(attempt, Phase::Failed));
            assert_eq!(
                fail(&control, attempt, close()),
                Effects {
                    reports: vec![],
                    losses: 1,
                    applied: true,
                }
            );
            assert_eq!(control.phase(), Phase::Failed);
        }

        #[test]
        fn a_replaced_sockets_close_has_no_effect() {
            let control = ConnectionControl::new();
            let old = control.begin_attempt();
            let current = control.begin_attempt();
            assert!(control.set_phase_for(current, Phase::Connected));
            assert_eq!(
                fail(&control, old, close()),
                Effects {
                    reports: vec![],
                    losses: 0,
                    applied: false,
                }
            );
            assert_eq!(control.phase(), Phase::Connected);
            assert!(control.is_current(current));
        }

        #[test]
        fn the_loop_decides_immediately() {
            let control = ConnectionControl::new();
            let a = control.begin_attempt();
            control.set_phase_for(a, Phase::Connected);
            control.set_phase(Phase::Disconnected);
            assert!(!control.is_connected());
            assert!(control.is_current(a), "a loss does not start an attempt");
        }
    }
}

#[cfg(target_arch = "wasm32")]
mod imp {
    use super::control::{self, Phase};
    use crate::components::app::freenet_api::constants::*;
    use crate::components::app::freenet_api::error::SynchronizerError;
    use crate::components::app::freenet_api::error_report::{analyse_client_error, ErrorReport};
    use crate::components::app::freenet_api::freenet_synchronizer;
    use crate::components::app::freenet_api::freenet_synchronizer::SynchronizerStatus;
    use crate::components::app::{set_sync_status, StatusOrigin, AUTH_TOKEN, WEB_API};
    use crate::util::sleep;
    use dioxus::logger::tracing::{debug, error, info, warn};
    use dioxus::prelude::ReadableExt;
    use freenet_stdlib::client_api::{ClientError, HostResponse, WebApi};
    use futures::channel::mpsc::UnboundedSender;
    use std::time::Duration;
    use wasm_bindgen_futures::spawn_local;

    /// Error prefix sent by freenet-core when auth token is invalid/stale.
    /// This typically happens after a node restart when the in-memory token map is cleared.
    const AUTH_TOKEN_INVALID_ERROR: &str = "AUTH_TOKEN_INVALID";

    /// When this page last reloaded itself for a new token (`Date.now()`).
    const LAST_AUTH_RELOAD_KEY: &str = "river_last_auth_reload";
    /// A rejection this soon after such a reload means the reload did not help
    /// (a cache is serving the old page), so it is not repeated.
    const AUTH_RELOAD_LOOP_MS: f64 = 10_000.0;

    /// The node rejected the auth token of `attempt`'s socket. Only loading the
    /// gateway's page again brings a new one.
    ///
    /// Framed, that is the shell's job: the node closes the rejected socket
    /// with code 4401 and the shell reloads itself (freenet/river#522). River
    /// navigating its own frame instead lands on a page that refuses to be
    /// framed. So the close is left to start the normal reconnect, which must
    /// go on: once the shell's limit on reloads has expired, the 4401 of a later
    /// reconnect is what recovers the page.
    pub fn on_auth_rejected(attempt: control::AttemptId, error: &str) {
        let Some(rejections) = control::get().note_auth_rejected(attempt) else {
            return;
        };
        let origin = StatusOrigin::Attempt(attempt);
        let report = match control::auth_rejection_response(crate::util::is_framed(), rejections) {
            control::AuthResponse::WaitForShell => {
                warn!("Auth token rejected (node may have restarted); the shell reloads the page");
                ErrorReport::auth_expired(error)
            }
            control::AuthResponse::ReloadSelf if !reloaded_recently() => {
                warn!("Auth token rejected (node may have restarted); reloading the page");
                spawn_local(reload_self());
                ErrorReport::auth_expired(error)
            }
            control::AuthResponse::ReloadSelf | control::AuthResponse::AskForRefresh => {
                warn!("Auth token rejected again and no reload has helped");
                ErrorReport::auth_reload_loop(format!("{error} (again; not reloading)"))
            }
        };
        set_sync_status(SynchronizerStatus::Error(report), origin);
    }

    /// Whether this page reloaded itself within `AUTH_RELOAD_LOOP_MS`. If not,
    /// records that it does now.
    fn reloaded_recently() -> bool {
        let Some(storage) = web_sys::window().and_then(|w| w.local_storage().ok().flatten()) else {
            return false;
        };
        let now = js_sys::Date::now();
        let last = storage.get_item(LAST_AUTH_RELOAD_KEY).ok().flatten();
        if last
            .and_then(|last| last.parse::<f64>().ok())
            .is_some_and(|last| now - last < AUTH_RELOAD_LOOP_MS)
        {
            return true;
        }
        let _ = storage.set_item(LAST_AUTH_RELOAD_KEY, &now.to_string());
        false
    }

    async fn reload_self() {
        // Let messages already being queued (delegate registration) go out.
        sleep(Duration::from_millis(500)).await;
        let Some(window) = web_sys::window() else {
            return;
        };
        let path = window
            .location()
            .pathname()
            .unwrap_or_else(|_| "/".to_string());
        // The parameter keeps a cached page, with the old token, from answering.
        let url = format!("{}?_reload={}", path, js_sys::Date::now() as u64);
        if let Err(e) = window.location().set_href(&url) {
            error!("Failed to navigate for auth reload: {:?}", e);
        }
    }

    /// Manages the connection to the Freenet node
    pub struct ConnectionManager;

    impl ConnectionManager {
        pub fn new() -> Self {
            info!("Creating new ConnectionManager");
            Self
        }

        /// Whether the current attempt is connected. Reads the connection
        /// control state, never the display: the pill's status is written a
        /// macrotask later.
        pub fn is_connected(&self) -> bool {
            control::get().is_connected()
        }

        /// Initializes the connection to the Freenet node
        pub async fn initialize_connection(
            &mut self,
            message_tx: UnboundedSender<freenet_synchronizer::SynchronizerMessage>,
        ) -> Result<(), SynchronizerError> {
            // Get auth token to add as query parameter
            let auth_token = AUTH_TOKEN.read().clone();
            let base_url = get_websocket_url();
            let websocket_url = if let Some(token) = auth_token {
                if base_url.contains('?') {
                    format!("{}&authToken={}", base_url, token)
                } else {
                    format!("{}?authToken={}", base_url, token)
                }
            } else {
                base_url
            };

            let log_url = websocket_url.split('?').next().unwrap_or(&websocket_url);
            info!("Connecting to Freenet node at: {}", log_url);
            // Allocated before the socket exists, so every callback it fires
            // (and the timeout below) is tied to this attempt and cannot
            // change a newer one's state.
            let attempt = control::get().begin_attempt();
            let origin = StatusOrigin::Attempt(attempt);
            set_sync_status(SynchronizerStatus::Connecting, origin);

            info!("Connecting to WebSocket URL: {}", log_url);
            let websocket = web_sys::WebSocket::new(&websocket_url).map_err(|e| {
                let error_msg = format!("Failed to create WebSocket: {:?}", e);
                error!("{}", error_msg);
                control::get().set_phase_for(attempt, Phase::Failed);
                // The exception can echo the URL and its auth token: the
                // copyable report names only the endpoint.
                set_sync_status(
                    SynchronizerStatus::Error(ErrorReport::websocket_creation_failed(log_url)),
                    origin,
                );
                SynchronizerError::WebSocketError(error_msg)
            })?;

            // Create a simple oneshot channel for connection readiness
            let (ready_tx, ready_rx) = futures::channel::oneshot::channel();
            let message_tx_clone = message_tx.clone();

            info!("Starting WebAPI with callbacks");

            let web_api = WebApi::start(
                websocket.clone(),
                move |result: Result<HostResponse, ClientError>| {
                    // Every inbound message — success OR error — proves the
                    // socket delivered bytes, so it feeds the liveness watchdog
                    // (freenet/river#382). Recorded before any early return.
                    crate::components::app::freenet_api::connection_watchdog::record_ws_activity();

                    match &result {
                        // The node no longer knows this page's auth token,
                        // usually because it restarted. Nothing else about
                        // this error is processed.
                        Err(e) => {
                            let error = e.to_string();
                            if error.contains(AUTH_TOKEN_INVALID_ERROR) {
                                on_auth_rejected(attempt, &error);
                                return;
                            }
                        }
                        Ok(_) => control::get().note_answered(attempt),
                    }

                    // An UPDATE failure ends its room's wait feedback. Read
                    // from the typed error, before it is flattened to text
                    // below, and only for the current attempt: a replaced
                    // socket's error is not about this connection's work.
                    // Nothing else about the error's handling changes.
                    if let Err(ref e) = result {
                        if let Some(failure) = crate::components::app::user_waits::update_failure(e)
                        {
                            if control::get().is_current(attempt) {
                                crate::components::app::user_waits::note_update_failure(failure);
                            }
                        }
                    }

                    let mapped_result: Result<
                        freenet_stdlib::client_api::HostResponse,
                        SynchronizerError,
                    > = result.map_err(|e| SynchronizerError::from_api_error(&e));
                    let tx = message_tx_clone.clone();
                    spawn_local(async move {
                        if let Err(e) = tx.unbounded_send(
                            freenet_synchronizer::SynchronizerMessage::ApiResponse(mapped_result),
                        ) {
                            error!("Failed to send API response: {}", e);
                        }
                    });
                },
                {
                    move |error| {
                        // A socket this page already replaced: its errors and
                        // its close belong to a connection nobody uses any
                        // more, and must not mark the current one down,
                        // report, or start another reconnect. Whether this is
                        // a close is read from the error's structure: its
                        // text can carry request contents.
                        let parts = analyse_client_error(&error);
                        let current = control::dispatch_socket_failure(
                            control::get(),
                            attempt,
                            parts.is_connection_closed,
                            move |chosen| {
                                let report = match chosen {
                                    control::FailureReport::ConnectFailed => {
                                        ErrorReport::connect_timeout(format!(
                                            "{} (closed before it opened)",
                                            parts.detail
                                        ))
                                    }
                                    _ => ErrorReport::from_parts(parts),
                                };
                                set_sync_status(SynchronizerStatus::Error(report), origin);
                            },
                            || {
                                info!("Connection closed, triggering reconnection");
                                if let Err(e) = message_tx.unbounded_send(
                                    freenet_synchronizer::SynchronizerMessage::ConnectionLost,
                                ) {
                                    error!("Failed to send ConnectionLost message: {}", e);
                                }
                            },
                        );
                        if current {
                            error!("WebSocket error: {}", error);
                        } else {
                            debug!("Ignoring an error from a replaced WebSocket");
                        }
                    }
                },
                {
                    move || {
                        info!("WebSocket connected successfully");
                        // Record a new socket generation on (re)connect. This
                        // both resets the liveness clock (so the watchdog doesn't
                        // treat a freshly-opened, still-idle socket as
                        // long-silent) AND advances the connection-generation
                        // counter that releases the watchdog's ReconnectRequested
                        // latch — proof that a reconnect actually landed, as
                        // opposed to a straggler message on the old condemned
                        // socket (freenet/river#382; Codex #384 review).
                        crate::components::app::freenet_api::connection_watchdog::record_ws_connected();
                        let _ = ready_tx.send(());
                    }
                },
            );
            // stdlib's onerror reads ErrorEvent::filename() off a plain Event and throws; the close that follows reports it.
            websocket.set_onerror(None);

            info!(
                "Waiting for connection with timeout of {}ms",
                CONNECTION_TIMEOUT_MS
            );

            let timeout_future = sleep(Duration::from_millis(CONNECTION_TIMEOUT_MS));

            let result =
                futures::future::select(Box::pin(ready_rx), Box::pin(timeout_future)).await;

            match result {
                futures::future::Either::Left((Ok(_), _)) => {
                    info!("WebSocket connection established successfully");
                    *WEB_API.write() = Some(web_api);
                    control::get().set_phase_for(attempt, Phase::Connected);
                    set_sync_status(SynchronizerStatus::Connected, origin);
                    Ok(())
                }
                _ => {
                    let error = SynchronizerError::WebSocketError(
                        "WebSocket connection failed or timed out".to_string(),
                    );
                    error!("{}", error);
                    let phase_before = control::get().phase();
                    if control::get().set_phase_for(attempt, Phase::Failed)
                        && control::timeout_failure_report(phase_before)
                            == control::FailureReport::ConnectFailed
                    {
                        set_sync_status(
                            SynchronizerStatus::Error(ErrorReport::connect_timeout(format!(
                                "{error} (no open within {CONNECTION_TIMEOUT_MS} ms)"
                            ))),
                            origin,
                        );
                    }

                    let ready_state = websocket.ready_state();
                    if ready_state == web_sys::WebSocket::CONNECTING
                        || ready_state == web_sys::WebSocket::OPEN
                    {
                        info!("Closing WebSocket due to connection failure");
                        if let Err(e) = websocket.close() {
                            error!("Failed to close WebSocket: {:?}", e);
                        }
                    }

                    Err(error)
                }
            }
        }
    }
}

#[cfg(target_arch = "wasm32")]
pub use imp::ConnectionManager;
// For the `rejectAuthToken` test hook.
#[cfg(all(target_arch = "wasm32", feature = "example-data", feature = "no-sync"))]
pub use imp::on_auth_rejected;

#[cfg(not(target_arch = "wasm32"))]
mod imp {
    use crate::components::app::freenet_api::error::SynchronizerError;
    use crate::components::app::freenet_api::error_report::{ErrorReport, LABEL_DISCONNECTED};
    use crate::components::app::freenet_api::freenet_synchronizer;
    use crate::components::app::freenet_api::freenet_synchronizer::SynchronizerStatus;
    use crate::components::app::{set_sync_status, StatusOrigin, WEB_API};
    use dioxus::logger::tracing::warn;
    use futures::channel::mpsc::UnboundedSender;

    #[derive(Default)]
    pub struct ConnectionManager;

    impl ConnectionManager {
        pub fn new() -> Self {
            Self
        }

        pub fn is_connected(&self) -> bool {
            false
        }

        pub async fn initialize_connection(
            &mut self,
            message_tx: UnboundedSender<freenet_synchronizer::SynchronizerMessage>,
        ) -> Result<(), SynchronizerError> {
            let _ = message_tx;
            warn!("ConnectionManager::initialize_connection is a no-op on non-wasm targets");
            set_sync_status(
                SynchronizerStatus::Error(ErrorReport::from_text(
                    LABEL_DISCONNECTED,
                    "Web API connection only available when targeting wasm32",
                )),
                StatusOrigin::current(),
            );
            WEB_API.write().take();
            Err(SynchronizerError::WebSocketNotSupported(
                "River UI connection only available when targeting wasm32".into(),
            ))
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
pub use imp::ConnectionManager;

#[cfg(test)]
mod tests {
    /// The production source between `start` and the end of the first
    /// following `end`.
    fn section<'a>(code: &'a str, start: &str, end: &str) -> &'a str {
        let from = code.find(start).unwrap_or_else(|| panic!("{start}"));
        let len = code[from..].find(end).unwrap_or_else(|| panic!("{end}"));
        &code[from..from + len + end.len()]
    }

    /// The constructor's exception can echo the authenticated URL, so the
    /// copyable report is built from the query-free `log_url` alone.
    #[test]
    fn the_constructor_failure_report_never_carries_the_exception() {
        let code = crate::util::source_scan::production_only(include_str!("connection_manager.rs"));
        let branch = section(&code, "web_sys::WebSocket::new(&websocket_url)", "})?;");
        let status = section(branch, "set_sync_status(", "origin,");
        assert!(
            status.contains("ErrorReport::websocket_creation_failed(log_url)"),
            "{status}"
        );
        for raw in [
            "error_msg",
            "ErrorReport::new",
            "{:?}",
            "(e)",
            "websocket_url",
        ] {
            assert!(!status.contains(raw), "{raw} reaches the report: {status}");
        }
    }

    /// The call starting at `start`, through its balanced closing paren.
    fn call<'a>(code: &'a str, start: &str) -> &'a str {
        let from = code.find(start).unwrap_or_else(|| panic!("{start}"));
        let mut depth = 0;
        for (i, c) in code[from..].char_indices() {
            match c {
                '(' => depth += 1,
                ')' if depth == 1 => return &code[from..=from + i],
                ')' => depth -= 1,
                _ => {}
            }
        }
        panic!("unbalanced {start}");
    }

    /// The WASM socket-error callback reports and queues a loss only through
    /// the tested `dispatch_socket_failure`, with the close read from the
    /// error's structure, never from its text.
    #[test]
    fn the_socket_error_callback_delegates_its_effects_to_the_dispatcher() {
        let code = crate::util::source_scan::production_only(include_str!("connection_manager.rs"));
        let callback = section(&code, "move |error| {", "move || {");
        assert!(
            callback.contains("let parts = analyse_client_error(&error);"),
            "{callback}"
        );
        let dispatch = call(callback, "control::dispatch_socket_failure(");
        assert!(
            dispatch.contains("parts.is_connection_closed"),
            "{dispatch}"
        );
        for effect in ["set_sync_status(", "SynchronizerMessage::ConnectionLost"] {
            assert_eq!(callback.matches(effect).count(), 1, "{effect}: {callback}");
            assert!(
                dispatch.contains(effect),
                "{effect} happens outside the dispatcher: {callback}"
            );
        }
        for independent in [".contains(", "set_phase_for", "socket_failure_report("] {
            assert!(
                !callback.contains(independent),
                "{independent} decided outside the dispatcher: {callback}"
            );
        }
    }

    /// The 4401 close that follows a rejection must not replace its report with
    /// a bare "Disconnected". No Playwright build runs the synchronizer.
    #[test]
    fn a_loss_keeps_the_report_of_an_auth_rejection() {
        let code =
            crate::util::source_scan::production_only(include_str!("freenet_synchronizer.rs"));
        let loss = section(
            &code,
            "SynchronizerMessage::ConnectionLost => {",
            "SynchronizerMessage::ScheduledReconnect",
        );
        let guarded = section(
            loss,
            "if !connection_control::get().auth_rejected() {",
            "on_disconnected()",
        );
        assert!(
            guarded.contains("SynchronizerStatus::Disconnected"),
            "{loss}"
        );
        assert_eq!(loss.matches("set_sync_status(").count(), 1, "{loss}");
    }

    #[test]
    fn webapi_onerror_is_cleared_after_start() {
        let code = crate::util::source_scan::production_only(include_str!("connection_manager.rs"));
        let start = code.find("WebApi::start(").expect("the WebApi::start call");
        let cleared = code
            .find("websocket.set_onerror(None)")
            .expect("River clears WebApi's onerror");
        assert!(
            cleared > start,
            "onerror must be cleared after WebApi::start sets it"
        );
    }
}
