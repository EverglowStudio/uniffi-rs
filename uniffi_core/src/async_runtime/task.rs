//! Task submission from Rust and synchronous foreign callbacks.

use std::{fmt, future::Future, panic::AssertUnwindSafe};

use futures_channel::oneshot;
use futures_util::{future::Shared, FutureExt};

use super::{CallContext, CancellationToken, CleanupFailure, Run, SendOutsideWasm};

/// Run a synchronous operation in the current Tokio context, entering the
/// process-wide runtime when called from a foreign thread. The scope ends when
/// `operation` returns. It never blocks on a future or drives a borrowed
/// runtime. On WASM the operation runs directly in the current JS instance.
///
/// # Panics
///
/// Panics if the native runtime or its driver thread cannot be started.
pub fn enter_runtime<T>(operation: impl FnOnce() -> T) -> T {
    #[cfg(not(target_arch = "wasm32"))]
    let _entered = tokio::runtime::Handle::try_current()
        .is_err()
        .then(|| foreign_runtime().enter());
    operation()
}

#[cfg(not(target_arch = "wasm32"))]
fn foreign_runtime() -> &'static tokio::runtime::Handle {
    use std::sync::OnceLock;
    use tokio::runtime::Handle;

    static RUNTIME: OnceLock<Handle> = OnceLock::new();
    RUNTIME.get_or_init(|| {
        // Compat exposes its runtime only while polling. Capture its handle
        // once so synchronous entry and generated Tokio calls share a driver.
        #[cfg(feature = "tokio")]
        {
            async_compat::Compat::new(async { Handle::current() })
                .now_or_never()
                .expect("runtime handle lookup is synchronous")
        }
        // The standalone async-runtime feature has no async-compat dependency.
        #[cfg(not(feature = "tokio"))]
        {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("failed to create UniFFI runtime");
            let handle = runtime.handle().clone();
            std::thread::Builder::new()
                .name("uniffi-runtime".into())
                .spawn(move || runtime.block_on(std::future::pending::<()>()))
                .expect("failed to start UniFFI runtime");
            handle
        }
    })
}

/// A task's terminal failure, separate from any business error in its output.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TaskError {
    /// Cancellation was accepted; the future and registered cleanup are done.
    Cancelled,
    /// The task or registered cleanup panicked on a target supporting unwinding.
    Panicked,
    /// The executor dropped the task before it could report completion.
    /// Asynchronous cleanup is not guaranteed to have completed in this case.
    ExecutorStopped,
}

impl fmt::Display for TaskError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Cancelled => "task cancelled",
            Self::Panicked => "task panicked",
            Self::ExecutorStopped => "task executor stopped",
        })
    }
}

impl std::error::Error for TaskError {}

/// The ordinary task result and its release confirmation. A business `Result`
/// stays inside `T` so a reported cleanup failure cannot overwrite it.
#[must_use = "check the task result and its cleanup confirmation"]
#[derive(Clone, Debug)]
pub struct TaskOutcome<T> {
    /// Same outcome as [`TaskHandle::wait`], including any actual panic.
    pub business: Result<T, TaskError>,
    /// A reported error, a cleanup panic, or a missing confirmation.
    pub cleanup: Result<(), CleanupFailure>,
}

impl<T> TaskOutcome<T> {
    fn stopped() -> Self {
        Self {
            business: Err(TaskError::ExecutorStopped),
            cleanup: Err(CleanupFailure::ExecutorStopped),
        }
    }
}

pub(super) async fn run_task<F: Future>(
    run: Run<F>,
    context: CallContext,
) -> TaskOutcome<F::Output> {
    let business = match AssertUnwindSafe(run).catch_unwind().await {
        Ok(Ok(output)) => Ok(output),
        Ok(Err(_)) => Err(TaskError::Cancelled),
        Err(_) => Err(TaskError::Panicked),
    };
    let cleanup = context.wait_cleanup().await;
    TaskOutcome { business, cleanup }
}

/// A task's cancellation control and single result receiver.
///
/// Dropping this handle (or an in-progress wait) detaches the task. Keep the
/// handle and use [`Self::cancel_and_wait`] to confirm cooperative shutdown.
#[derive(Debug)]
pub struct TaskHandle<T> {
    pub(super) cancellation: CancellationToken,
    pub(super) result: oneshot::Receiver<TaskOutcome<T>>,
}

impl<T> TaskHandle<T> {
    /// Clone this task's cancellation signal for explicit propagation to other
    /// operations. Cancelling the returned token also cancels this task.
    pub fn cancellation_token(&self) -> CancellationToken {
        self.cancellation.clone()
    }

    /// Request cancellation. Repeated requests are harmless; this does not wait.
    pub fn cancel(&self) {
        self.cancellation.cancel();
    }

    /// Await the ordinary task result after all registered cleanup. Use
    /// [`Self::wait_outcome`] to inspect reported cleanup failures separately.
    pub async fn wait(self) -> Result<T, TaskError> {
        self.wait_outcome().await.business
    }

    /// Consume the handle and await both phases, including when cancelled.
    pub async fn wait_outcome(self) -> TaskOutcome<T> {
        self.result.await.unwrap_or_else(|_| TaskOutcome::stopped())
    }

    /// Convert this handle into cloneable observers of the same completion.
    /// Retain [`Self::cancellation_token`] first if the owner needs to cancel.
    pub fn shared(self) -> SharedTask<T>
    where
        T: Clone,
    {
        SharedTask(self.result.shared())
    }

    /// Request cancellation and await the result and registered cleanup.
    /// A result committed before cancellation is preserved.
    pub async fn cancel_and_wait(self) -> Result<T, TaskError> {
        self.cancel();
        self.wait().await
    }
}

/// Read-only observation of an eagerly submitted task. Dropping any or all
/// observers, including pending waits, leaves the task running.
#[derive(Clone, Debug)]
pub struct SharedTask<T>(Shared<oneshot::Receiver<TaskOutcome<T>>>);

impl<T: Clone> SharedTask<T> {
    /// Wait for a copy of the terminal outcome, including registered cleanup.
    pub async fn wait(&self) -> TaskOutcome<T> {
        self.0
            .clone()
            .await
            .unwrap_or_else(|_| TaskOutcome::stopped())
    }

    /// Read a completed outcome without waiting, even before the first wait.
    pub fn completed(&self) -> Option<TaskOutcome<T>> {
        self.wait().now_or_never()
    }
}

/// Spawn an independent task on the current executor or the shared runtime
/// used by [`enter_runtime`] on a foreign thread.
///
/// Native futures and outputs must be `Send`. Neither needs to be `Sync`. WASM
/// futures and outputs may hold local values such as `Rc` and `JsValue`. Spawn
/// does not inherit its caller's cancellation: the returned handle owns it.
/// Panics become [`TaskError::Panicked`] only on targets that support unwinding.
///
/// # Panics
///
/// Startup requirements match [`enter_runtime`].
pub fn spawn<F>(future: F) -> TaskHandle<F::Output>
where
    F: Future + SendOutsideWasm + 'static,
    F::Output: SendOutsideWasm + 'static,
{
    let cancellation = CancellationToken::new();
    let context = CallContext::new(cancellation.clone());
    let (sender, result) = oneshot::channel();
    // Keep large inline captures off the submission stack across runtime entry.
    #[cfg(not(target_arch = "wasm32"))]
    let future = Box::pin(future);
    // An executor that drops a task before its first poll must still drop
    // business captures in their context.
    let run = context.run(future);
    let task = async move {
        let result = run_task(run, context).await;
        // A detached handle has no receiver; the output is simply dropped here.
        let _ = sender.send(result);
    };
    #[cfg(not(target_arch = "wasm32"))]
    enter_runtime(|| drop(tokio::spawn(task)));
    #[cfg(target_arch = "wasm32")]
    wasm_bindgen_futures::spawn_local(task);
    TaskHandle {
        cancellation,
        result,
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use super::*;
    use crate::async_runtime::current_context;
    use futures_util::{future::pending, poll};
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    };

    fn runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap()
    }

    struct CountDrop(Arc<AtomicUsize>);
    impl Drop for CountDrop {
        fn drop(&mut self) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    #[test]
    fn cancel_before_first_poll_drops_once_without_running_business() {
        runtime().block_on(async {
            let dropped = Arc::new(AtomicUsize::new(0));
            let resource = CountDrop(dropped.clone());
            let handle = spawn(async move {
                let _resource = resource;
                panic!("cancelled business must not run");
            });
            handle.cancel();
            handle.cancel();
            assert_eq!(handle.cancel_and_wait().await, Err(TaskError::Cancelled));
            assert_eq!(dropped.load(Ordering::SeqCst), 1);
        });
    }

    #[test]
    fn wait_accepts_send_but_not_sync_state_and_output() {
        runtime().block_on(async {
            let state = std::cell::Cell::new(7);
            let handle = spawn(async move {
                tokio::task::yield_now().await;
                state
            });
            assert_eq!(handle.wait().await.unwrap().get(), 7);
        });
    }

    #[test]
    fn dropping_handle_detaches() {
        runtime().block_on(async {
            let (done, receiver) = oneshot::channel();
            drop(spawn(async move {
                done.send(42).unwrap();
            }));
            assert_eq!(receiver.await.unwrap(), 42);
        });
    }

    #[test]
    fn cancellation_waits_for_registered_cleanup() {
        runtime().block_on(async {
            let (started, ready) = oneshot::channel();
            let (release, gate) = oneshot::channel();
            let handle = spawn(async move {
                current_context()
                    .unwrap()
                    .defer_cleanup(async {
                        gate.await.unwrap();
                    })
                    .unwrap();
                started.send(()).unwrap();
                pending::<()>().await;
            });
            ready.await.unwrap();
            let mut closed = Box::pin(handle.cancel_and_wait());
            assert!(poll!(&mut closed).is_pending());
            tokio::task::yield_now().await;
            assert!(poll!(&mut closed).is_pending());
            release.send(()).unwrap();
            assert_eq!(closed.await, Err(TaskError::Cancelled));
        });
    }

    #[test]
    fn exposed_token_controls_the_same_task() {
        runtime().block_on(async {
            let handle = spawn(pending::<()>());
            let token = handle.cancellation_token();
            assert!(!token.is_cancelled());
            token.cancel();
            assert_eq!(handle.wait().await, Err(TaskError::Cancelled));
            assert!(token.is_cancelled());
        });
    }

    #[test]
    fn late_cancel_preserves_committed_output() {
        runtime().block_on(async {
            let (ready, started) = oneshot::channel();
            let (release, gate) = oneshot::channel();
            let handle = spawn(async move {
                current_context()
                    .unwrap()
                    .defer_cleanup(async {
                        gate.await.unwrap();
                    })
                    .unwrap();
                ready.send(()).unwrap();
                9
            });
            started.await.unwrap();
            handle.cancel();
            release.send(()).unwrap();
            assert_eq!(handle.cancel_and_wait().await, Ok(9));
        });
    }

    #[test]
    fn panic_waits_for_cleanup_and_reports_panicked() {
        runtime().block_on(async {
            let (started, ready) = oneshot::channel();
            let (release, gate) = oneshot::channel();
            let handle = spawn(async move {
                current_context()
                    .unwrap()
                    .defer_cleanup(async {
                        gate.await.unwrap();
                    })
                    .unwrap();
                started.send(()).unwrap();
                panic!("business panic");
            });
            ready.await.unwrap();
            let mut wait = Box::pin(handle.wait());
            assert!(poll!(&mut wait).is_pending());
            release.send(()).unwrap();
            assert_eq!(wait.await, Err(TaskError::Panicked));
            assert_eq!(
                spawn(async {
                    current_context()
                        .unwrap()
                        .defer_cleanup(async { panic!("cleanup panic") })
                        .unwrap();
                })
                .wait()
                .await,
                Err(TaskError::Panicked)
            );
        });
    }

    #[test]
    fn stopped_executor_is_not_reported_as_successful_cancellation() {
        let executor = runtime();
        let handle = executor.block_on(async { spawn(pending::<()>()) });
        drop(executor);
        assert_eq!(
            runtime().block_on(handle.wait()),
            Err(TaskError::ExecutorStopped)
        );
    }

    #[test]
    fn executor_shutdown_before_first_poll_still_drops_in_call_scope() {
        struct ScopedDrop(Arc<AtomicUsize>);
        impl Drop for ScopedDrop {
            fn drop(&mut self) {
                assert!(current_context().is_some());
                self.0.fetch_add(1, Ordering::SeqCst);
            }
        }
        let dropped = Arc::new(AtomicUsize::new(0));
        let executor = runtime();
        let resource = ScopedDrop(dropped.clone());
        let handle = executor.block_on(async {
            spawn(async move {
                let _resource = resource;
                pending::<()>().await;
            })
        });
        drop(executor);
        assert_eq!(dropped.load(Ordering::SeqCst), 1);
        assert_eq!(
            runtime().block_on(handle.wait()),
            Err(TaskError::ExecutorStopped)
        );
    }
}
