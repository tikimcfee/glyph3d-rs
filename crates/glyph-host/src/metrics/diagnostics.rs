//! Bounded diagnostic event ring buffer and event-driven transient HUD notice pill state.

use std::collections::VecDeque;
use std::time::{SystemTime, UNIX_EPOCH};

use glyph_port::StageDiagnosticEvent;

use super::types::{DIAGNOSTIC_EVENT_CAPACITY, NOTICE_ACTION_ERROR_COLOR};

/// Maximum displayed character count for a transient dock/HUD notice pill before ellipsis truncation.
pub(super) const MAX_TRANSIENT_NOTICE_CHARS: usize = 28;

/// Bounded ring buffer of recent Stage diagnostic events, active log path, last error, and
/// event-driven transient HUD notice pill (zero wall-clock timers; cleared on next user action).
#[derive(Clone, Debug, Default)]
pub struct StageDiagnostics {
    pub(super) events: VecDeque<StageDiagnosticEvent>,
    next_seq: u64,
    log_path: Option<String>,
    last_error: Option<String>,
    transient_notice: Option<(String, [f32; 4])>,
}

impl StageDiagnostics {
    /// Create a new diagnostics buffer with optional active session `log_path`.
    #[must_use]
    pub fn new(log_path: Option<String>) -> Self {
        Self {
            events: VecDeque::with_capacity(DIAGNOSTIC_EVENT_CAPACITY),
            next_seq: 0,
            log_path,
            last_error: None,
            transient_notice: None,
        }
    }

    fn now_unix_ms() -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
    }

    /// Record one diagnostic event using the current wall-clock Unix timestamp (ms).
    pub fn record(&mut self, level: &str, category: &str, message: impl Into<String>) -> u64 {
        self.record_at(Self::now_unix_ms(), level, category, message)
    }

    /// Record one diagnostic event at an explicit `ts_ms` (deterministic tests).
    pub fn record_at(
        &mut self,
        ts_ms: u64,
        level: &str,
        category: &str,
        message: impl Into<String>,
    ) -> u64 {
        let msg = message.into();
        self.next_seq = self.next_seq.saturating_add(1);
        let seq = self.next_seq;
        if level.eq_ignore_ascii_case("error") {
            self.last_error = Some(msg.clone());
        }
        if self.events.len() >= DIAGNOSTIC_EVENT_CAPACITY {
            self.events.pop_front();
        }
        self.events.push_back(StageDiagnosticEvent {
            seq,
            ts_ms,
            level: level.to_ascii_lowercase(),
            category: category.to_owned(),
            message: msg,
        });
        seq
    }

    /// Record an action/provider error event, update `last_error`, and show a transient HUD notice.
    pub fn record_action_error(
        &mut self,
        category: &str,
        notice_label: impl Into<String>,
        message: impl Into<String>,
    ) -> u64 {
        let seq = self.record("error", category, message);
        self.set_notice(notice_label, NOTICE_ACTION_ERROR_COLOR);
        seq
    }

    /// Record an informational/warning action event and show a transient HUD notice.
    pub fn record_action_notice(
        &mut self,
        level: &str,
        category: &str,
        notice_label: impl Into<String>,
        message: impl Into<String>,
        color: [f32; 4],
    ) -> u64 {
        let seq = self.record(level, category, message);
        self.set_notice(notice_label, color);
        seq
    }

    /// Set (or replace) the active event-driven transient HUD notice pill.
    pub fn set_notice(&mut self, label: impl Into<String>, color: [f32; 4]) {
        let raw = label.into();
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            self.transient_notice = None;
            return;
        }
        let clipped =
            glyph_ui::truncate_with_ellipsis(trimmed, MAX_TRANSIENT_NOTICE_CHARS).into_owned();
        self.transient_notice = Some((clipped, color));
    }

    /// Dismiss any active transient HUD notice pill (called on the next user action — zero timers).
    /// Returns `true` if a notice was active and cleared.
    pub fn clear_notice(&mut self) -> bool {
        self.transient_notice.take().is_some()
    }

    /// Currently active transient HUD notice pill, if any.
    #[must_use]
    pub fn notice(&self) -> Option<(String, [f32; 4])> {
        self.transient_notice.clone()
    }

    /// Active persistent Stage session log path, if configured and opened.
    #[must_use]
    pub fn log_path(&self) -> Option<&str> {
        self.log_path.as_deref()
    }

    /// Most recent error message recorded in this session, if any.
    #[must_use]
    pub fn last_error(&self) -> Option<&str> {
        self.last_error.as_deref()
    }

    /// Snapshot of buffered diagnostic events in chronological order (at most 64).
    #[must_use]
    pub fn recent_events(&self) -> Vec<StageDiagnosticEvent> {
        self.events.iter().cloned().collect()
    }
}
