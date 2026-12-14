//! Private, colocated remote -> coordinator feed. No webhook bodies or credentials.
use std::{
    collections::{HashSet, VecDeque},
    path::PathBuf,
};

use chrono::{DateTime, TimeDelta, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

pub fn feed_path() -> Option<PathBuf> {
    std::env::var_os("VK_PR_WEBHOOK_FEED")
        .filter(|p| !p.is_empty())
        .map(PathBuf::from)
}

#[derive(Clone, Default, Serialize, Deserialize)]
pub struct Feed {
    pub refreshed_at: Option<DateTime<Utc>>,
    pub repositories: HashSet<String>,
    pub deliveries: VecDeque<(Uuid, String)>,
}

impl Feed {
    // Inventory runs every ten minutes. Never keep slowing polls indefinitely
    // after a failed refresh, rollback, or stopped producer.
    pub fn fresh(&self, now: DateTime<Utc>) -> bool {
        self.refreshed_at
            .is_some_and(|at| (TimeDelta::zero()..TimeDelta::minutes(20)).contains(&(now - at)))
    }

    pub fn record(&mut self, id: Uuid, url: String) -> bool {
        if self.deliveries.iter().any(|(seen, _)| *seen == id) {
            return false;
        }
        self.deliveries.push_back((id, url));
        if self.deliveries.len() > 512 {
            self.deliveries.pop_front();
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn coverage_expires_even_with_new_deliveries() {
        let now = Utc::now();
        let mut feed = Feed::default();
        assert!(!feed.fresh(now));
        feed.refreshed_at = Some(now);
        assert!(feed.fresh(now + TimeDelta::minutes(19)));
        let id = Uuid::new_v4();
        assert!(feed.record(id, "pr".into()));
        assert!(!feed.record(id, "pr".into()));
        assert!(!feed.fresh(now + TimeDelta::minutes(20)));
        for _ in 0..512 {
            feed.record(Uuid::new_v4(), "pr".into());
        }
        assert_eq!(feed.deliveries.len(), 512);
        assert!(!feed.deliveries.iter().any(|(seen, _)| *seen == id));
    }
}
