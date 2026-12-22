//! Freenet API integration for chat room synchronization
//!
//! Handles WebSocket communication with Freenet network, manages room subscriptions,
//! and processes state updates.

pub mod archived_recovery;
pub mod backward_probe;
pub mod connection_manager;
pub mod connection_watchdog;
pub mod constants;
pub mod delegate_migration;
pub mod error;
pub mod error_report;
pub mod freenet_synchronizer;
pub mod generation_watch;
pub mod legacy_cleanup;
pub mod migration_journal;
pub mod response_handler;
pub mod room_synchronizer;

pub use freenet_synchronizer::FreenetSynchronizer;
