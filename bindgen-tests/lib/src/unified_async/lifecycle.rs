//! Explicit resource close contracts reuse the unified async gates and counters.
use super::{
    current_context, stream, Arc, Future, Ordering, TrackedDrop, UniFfiStream, UnifiedError,
    UnifiedGate, UnifiedTracker,
};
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

#[derive(uniffi::Object)]
pub struct UnifiedChild {
    value: u32,
}

#[uniffi::export]
impl UnifiedChild {
    pub fn nested(&self) -> Arc<Self> {
        Arc::new(Self {
            value: self.value + 1,
        })
    }

    pub async fn ping(&self) -> u32 {
        self.value
    }

    pub fn sync_ping(&self) -> Result<u32, UnifiedError> {
        Ok(self.value)
    }

    pub fn values(&self, count: u32) -> UniFfiStream<u32, UnifiedError> {
        let base = self.value;
        Box::pin(stream::iter((0..count).map(move |i| Ok(base + i))))
    }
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

    pub fn child(&self) -> Arc<UnifiedChild> {
        Arc::new(UnifiedChild { value: 41 })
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

#[uniffi::export]
impl UnifiedLifecycle {
    pub fn observe_pending(
        &self,
        tracker: Arc<UnifiedTracker>,
        body: Arc<UnifiedGate>,
        cleanup: Arc<UnifiedGate>,
        fail_cleanup: bool,
    ) -> UniFfiStream<u32, UnifiedError> {
        let guard = TrackedDrop {
            tracker: tracker.clone(),
            gate: cleanup,
        };
        tracker.started.fetch_add(1, Ordering::SeqCst);
        let mut pending = Box::pin(async move {
            if fail_cleanup {
                current_context()
                    .unwrap()
                    .defer_cleanup(async {
                        // Exercise the runtime's cleanup panic boundary without
                        // invoking the process-wide panic hook in the host test.
                        std::panic::resume_unwind(Box::new("observation cleanup failed"));
                    })
                    .unwrap();
            }
            tracker.polls.fetch_add(1, Ordering::SeqCst);
            body.wait().await;
        });
        Box::pin(stream::poll_fn(move |cx| {
            // Signal destruction only after Rust commits the terminal step.
            // The inner future finishes before the stream driver commits it.
            let _guard = &guard;
            pending
                .as_mut()
                .poll(cx)
                .map(|_| Some(Err(UnifiedError::Item)))
        }))
    }

    pub async fn observe_after(
        &self,
        ready: Arc<UnifiedGate>,
        handoff: Arc<UnifiedGate>,
        tracker: Arc<UnifiedTracker>,
        cleanup: Arc<UnifiedGate>,
        fail: bool,
    ) -> Result<UniFfiStream<Option<u32>, UnifiedError>, UnifiedError> {
        ready.open();
        super::unified_values_factory(2, fail, handoff, tracker, cleanup).await
    }
}
