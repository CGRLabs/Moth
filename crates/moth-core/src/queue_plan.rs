//! Persistent queue-plan domain types.
//!
//! A queue plan is a user-configured, one-off run over a set of downloads.
//! Times are epoch milliseconds, matching the `queue_plans` table and the
//! TypeScript app's `QueuePlan` shape in `src/shared/types.ts`.
//!
//! This module is pure data: validation and scheduling live in the engine.

use serde::{Deserialize, Serialize};

use crate::types::DownloadId;

pub const MINUTE_MS: i64 = 60_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum QueuePlanStrategy {
    /// Keep the ordinary queue priority order.
    QueueOrder,
    /// Known file size ascending; unknown sizes last.
    SmallestFirst,
}

impl QueuePlanStrategy {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::QueueOrder => "queue-order",
            Self::SmallestFirst => "smallest-first",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "queue-order" => Some(Self::QueueOrder),
            "smallest-first" => Some(Self::SmallestFirst),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum QueuePlanEndAction {
    /// Pause unfinished members when the window closes.
    Pause,
    /// Release unfinished members to normal queue ordering.
    Continue,
}

impl QueuePlanEndAction {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pause => "pause",
            Self::Continue => "continue",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "pause" => Some(Self::Pause),
            "continue" => Some(Self::Continue),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum QueuePlanStatus {
    Scheduled,
    Running,
    Completed,
    Canceled,
}

impl QueuePlanStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Scheduled => "scheduled",
            Self::Running => "running",
            Self::Completed => "completed",
            Self::Canceled => "canceled",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "scheduled" => Some(Self::Scheduled),
            "running" => Some(Self::Running),
            "completed" => Some(Self::Completed),
            "canceled" => Some(Self::Canceled),
            _ => None,
        }
    }

    /// Scheduled and running plans still reserve their downloads.
    pub fn is_active(self) -> bool {
        matches!(self, Self::Scheduled | Self::Running)
    }
}

/// `window` prioritises the selected downloads; other queued work may still
/// run. `focus` also holds back other queued work until the plan ends.
/// Transfers that are already running are never paused by either mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum QueuePlanMode {
    Window,
    Focus,
}

impl QueuePlanMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Window => "window",
            Self::Focus => "focus",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "window" => Some(Self::Window),
            "focus" => Some(Self::Focus),
            _ => None,
        }
    }
}

/// One user-configured, one-off queue run. Times are epoch milliseconds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QueuePlan {
    pub id: String,
    pub name: String,
    pub download_ids: Vec<DownloadId>,
    pub starts_at: i64,
    pub duration_minutes: i64,
    pub mode: QueuePlanMode,
    pub strategy: QueuePlanStrategy,
    pub end_action: QueuePlanEndAction,
    pub status: QueuePlanStatus,
    pub created_at: i64,
    pub ended_at: Option<i64>,
}

impl QueuePlan {
    /// Exclusive end of the plan window, saturated so persisted garbage cannot
    /// overflow.
    pub fn ends_at(&self) -> i64 {
        self.starts_at
            .saturating_add(self.duration_minutes.saturating_mul(MINUTE_MS))
    }

    /// Still reserving downloads or owning queue order.
    pub fn is_active(&self) -> bool {
        self.status.is_active()
    }
}

/// What the caller asks the engine to create. `id`, `status`, `createdAt` and
/// `endedAt` are assigned by the engine.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateQueuePlanRequest {
    pub name: String,
    pub download_ids: Vec<DownloadId>,
    pub starts_at: i64,
    pub duration_minutes: i64,
    pub mode: QueuePlanMode,
    pub strategy: QueuePlanStrategy,
    pub end_action: QueuePlanEndAction,
}
