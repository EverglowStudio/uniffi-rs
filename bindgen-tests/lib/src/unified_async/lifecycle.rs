//! Explicit resource close contracts reuse the unified async gates and counters.
use super::{Arc, Ordering, UnifiedError, UnifiedGate, UnifiedTracker};
use std::sync::atomic::AtomicBool;

#[derive(uniffi::Record)]
pub struct UnifiedCloseReport {
    pub acknowledged: bool,
    pub sequence: u32,
}

#[derive(uniffi::Enum)]
pub enum UnifiedLeaseStatus {
    Returned,
    Outstanding,
}

#[derive(uniffi::Object)]
pub struct UnifiedLease {
    returned: AtomicBool,
}

#[uniffi::export]
impl UnifiedLease {
    pub async fn finish(&self) -> UnifiedLeaseStatus {
        if self.returned.load(Ordering::SeqCst) {
            UnifiedLeaseStatus::Returned
        } else {
            UnifiedLeaseStatus::Outstanding
        }
    }
}

#[derive(uniffi::Object)]
pub struct UnifiedLifecycle {
    tracker: Arc<UnifiedTracker>,
    cleanup: Arc<UnifiedGate>,
    fail: bool,
}

#[uniffi::export]
impl UnifiedLifecycle {
    #[uniffi::constructor]
    pub fn new(tracker: Arc<UnifiedTracker>, cleanup: Arc<UnifiedGate>, fail: bool) -> Arc<Self> {
        Arc::new(Self {
            tracker,
            cleanup,
            fail,
        })
    }

    pub async fn ping(&self) -> u32 {
        7
    }

    pub fn sync_ping(&self) -> Result<u32, UnifiedError> {
        Ok(5)
    }

    pub fn plain_ping(&self) -> u32 {
        3
    }

    pub async fn pending(&self, body: Arc<UnifiedGate>) -> u32 {
        self.tracker.polls.fetch_add(1, Ordering::SeqCst);
        body.wait().await;
        9
    }

    pub async fn acquire(
        &self,
        ready: Arc<UnifiedGate>,
        handoff: Arc<UnifiedGate>,
    ) -> Arc<UnifiedLease> {
        let lease = Arc::new(UnifiedLease {
            returned: AtomicBool::new(false),
        });
        ready.open();
        handoff.wait().await;
        lease
    }

    pub async fn give_back(
        &self,
        lease: Arc<UnifiedLease>,
        ready: Arc<UnifiedGate>,
        handoff: Arc<UnifiedGate>,
    ) -> Result<(), UnifiedError> {
        ready.open();
        handoff.wait().await;
        if lease.returned.swap(true, Ordering::SeqCst) {
            return Err(UnifiedError::Closed);
        }
        Ok(())
    }

    pub async fn close(&self) -> Result<UnifiedCloseReport, UnifiedError> {
        self.tracker.started.fetch_add(1, Ordering::SeqCst);
        self.cleanup.wait().await;
        let sequence = self.tracker.cleaned.fetch_add(1, Ordering::SeqCst) + 1;
        if self.fail {
            Err(UnifiedError::Closed)
        } else {
            Ok(UnifiedCloseReport {
                acknowledged: true,
                sequence,
            })
        }
    }
}

impl Drop for UnifiedLifecycle {
    fn drop(&mut self) {
        self.tracker.dropped.fetch_add(1, Ordering::SeqCst);
    }
}
