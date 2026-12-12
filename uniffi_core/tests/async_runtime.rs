#![cfg(feature = "async-runtime")]

use uniffi_core::async_runtime::*;

#[test]
fn cancellation_and_task_handles_keep_send_and_sync_on_all_targets() {
    fn require_send_sync<T: Send + Sync>() {}
    require_send_sync::<CancellationToken>();
    require_send_sync::<TaskHandle<()>>();
    require_send_sync::<SharedTask<()>>();
}

// These compile on the real wasm32 target, where Rc/RefCell futures are local.
#[cfg(target_arch = "wasm32")]
#[allow(dead_code)]
fn wasm_local_bounds() {
    use std::{cell::RefCell, rc::Rc};
    let local = Rc::new(RefCell::new(1));
    let context = CallContext::new(CancellationToken::new());
    let cleanup_local = local.clone();
    context
        .defer_cleanup(async move {
            *cleanup_local.borrow_mut() += 1;
        })
        .unwrap();
    let _future: BoxFuture<'static, Rc<RefCell<i32>>> = Box::pin(async move {
        sleep(std::time::Duration::ZERO).await;
        local
    });
    let _stream: BoxStream<'static, Rc<RefCell<i32>>> =
        Box::pin(futures::stream::iter([Rc::new(RefCell::new(3))]));
    let local = Rc::new(RefCell::new(2));
    let _task = spawn(async move {
        sleep(std::time::Duration::ZERO).await;
        local
    });
}

#[cfg(not(target_arch = "wasm32"))]
mod native {
    use super::*;
    use futures::{
        channel::oneshot,
        executor::block_on,
        future::{pending, poll_fn},
        task::noop_waker,
    };
    use std::{
        cell::Cell,
        future::Future,
        io::{Error, ErrorKind},
        pin::Pin,
        sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        },
        task::{Context, Poll},
        time::Duration,
    };

    fn poll_once<F: Future + Unpin>(future: &mut F) -> Poll<F::Output> {
        Pin::new(future).poll(&mut Context::from_waker(&noop_waker()))
    }

    #[test]
    fn drop_guard_disarms_only_its_own_cancellation() {
        let token = CancellationToken::new();
        let armed = token.clone().drop_guard();
        let transfer = token.clone().drop_guard();
        assert!(!transfer.token().is_cancelled());
        let transferred = transfer.disarm();
        let mut waiting = Box::pin(transferred.cancelled());
        assert!(poll_once(&mut waiting).is_pending());
        std::thread::spawn(move || drop(armed)).join().unwrap();
        assert!(poll_once(&mut waiting).is_ready());
        assert!(token.drop_guard().disarm().is_cancelled());
    }

    #[test]
    fn foreign_thread_enters_synchronously_and_can_submit_from_drop() {
        struct Release(Option<oneshot::Sender<std::thread::ThreadId>>);
        impl Drop for Release {
            fn drop(&mut self) {
                let released = self.0.take().unwrap();
                drop(spawn(async move {
                    released.send(std::thread::current().id()).unwrap();
                }));
            }
        }
        let (release, released) = oneshot::channel();
        let driver = std::thread::spawn(move || {
            assert!(tokio::runtime::Handle::try_current().is_err());
            let driver = enter_runtime(|| {
                assert!(tokio::runtime::Handle::try_current().is_ok());
                enter_runtime(|| tokio::spawn(async { std::thread::current().id() }))
            });
            assert!(tokio::runtime::Handle::try_current().is_err());
            drop(Release(Some(release)));
            assert!(tokio::runtime::Handle::try_current().is_err());
            driver
        })
        .join()
        .unwrap();
        let driver = block_on(driver).unwrap();
        assert_eq!(block_on(released).unwrap(), driver);
        #[cfg(feature = "tokio")]
        {
            let generated = block_on(with_runtime(async {
                tokio::spawn(async { std::thread::current().id() }).await
            }));
            assert_eq!(generated.unwrap(), driver);
            assert!(tokio::runtime::Handle::try_current().is_err());
        }
    }

    #[test]
    fn entry_and_large_submission_borrow_the_callers_runtime() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let caller = std::thread::current().id();
        let capture = [7u8; 128 * 1024];
        let (driver, task) = {
            let _entered = runtime.enter();
            let driver = enter_runtime(|| tokio::spawn(async { std::thread::current().id() }));
            let work = async move {
                tokio::task::yield_now().await;
                (
                    std::thread::current().id(),
                    capture.iter().map(|&n| usize::from(n)).sum::<usize>(),
                )
            };
            assert!(std::mem::size_of_val(&work) >= 128 * 1024);
            (driver, spawn(work))
        };
        runtime.block_on(async {
            assert_eq!(driver.await.unwrap(), caller);
            assert_eq!(task.wait().await.unwrap(), (caller, 7 * 128 * 1024));
        });
    }

    fn missing_ack(result: Result<(), CleanupFailure>) -> Arc<dyn std::error::Error + Send + Sync> {
        let Err(CleanupFailure::Reported(error)) = result else {
            panic!("expected an application cleanup failure")
        };
        assert_eq!(
            error.downcast_ref::<Error>().unwrap().kind(),
            ErrorKind::BrokenPipe
        );
        error
    }

    #[test]
    fn reported_cleanup_drains_nested_work_after_call_and_waiter_drop() {
        let context = CallContext::new(CancellationToken::new());
        let (release, gate) = oneshot::channel();
        context
            .defer_cleanup_result(async move {
                current_context()
                    .unwrap()
                    .defer_cleanup_result(async move {
                        gate.await.unwrap();
                        Err(Error::from(ErrorKind::Other))
                    })
                    .unwrap();
                Err(Error::from(ErrorKind::BrokenPipe))
            })
            .unwrap();
        drop(context.run(pending::<()>()));
        let mut interrupted = Box::pin(context.wait_cleanup());
        assert!(poll_once(&mut interrupted).is_pending());
        drop(interrupted);
        let mut observer = Box::pin(context.wait_cleanup());
        assert!(poll_once(&mut observer).is_pending());
        release.send(()).unwrap();
        let first = missing_ack(block_on(observer));
        let again = missing_ack(block_on(context.wait_cleanup()));
        assert!(Arc::ptr_eq(&first, &again));
        assert_eq!(
            context.defer_cleanup_result(async { Ok::<_, Error>(()) }),
            Err(CleanupClosed)
        );
    }

    #[test]
    fn shared_observers_retain_both_failures_after_drain_without_cancelling_work() {
        let (started, draining) = oneshot::channel();
        let (release, gate) = oneshot::channel();
        let task = spawn(async move {
            current_context()
                .unwrap()
                .defer_cleanup_result(async move {
                    started.send(()).unwrap();
                    gate.await.unwrap();
                    Err(Error::from(ErrorKind::BrokenPipe))
                })
                .unwrap();
            Err::<(), _>("business")
        });
        let owner = task.cancellation_token();
        let shared = task.shared();
        let other = shared.clone();
        let mut abandoned = Box::pin(shared.wait());
        assert!(poll_once(&mut abandoned).is_pending());
        drop(abandoned);
        block_on(draining).unwrap();
        assert!(!owner.is_cancelled());
        assert!(shared.completed().is_none());
        let mut first = Box::pin(shared.wait());
        let mut second = Box::pin(other.wait());
        assert!(poll_once(&mut first).is_pending());
        assert!(poll_once(&mut second).is_pending());
        owner.cancel(); // Business has already committed. Cleanup must continue.
        assert!(shared.completed().is_none());
        release.send(()).unwrap();
        let first = block_on(first);
        assert_eq!(first.business, Ok(Err("business")));
        let cause = missing_ack(first.cleanup);
        for outcome in [
            block_on(second),
            block_on(other.wait()),
            shared.completed().unwrap(),
        ] {
            assert_eq!(outcome.business, Ok(Err("business")));
            assert!(Arc::ptr_eq(&cause, &missing_ack(outcome.cleanup)));
        }
    }

    #[test]
    fn task_guard_cancellation_and_cleanup_failure_are_both_observable() {
        let (started, ready) = oneshot::channel();
        let (entered, cleaning) = oneshot::channel();
        let (release, gate) = oneshot::channel();
        let task = spawn(async move {
            current_context()
                .unwrap()
                .defer_cleanup_result(async move {
                    entered.send(()).unwrap();
                    gate.await.unwrap();
                    Err(Error::from(ErrorKind::BrokenPipe))
                })
                .unwrap();
            started.send(()).unwrap();
            pending::<()>().await;
        });
        let guard = task.cancellation_token().drop_guard();
        block_on(ready).unwrap();
        drop(guard);
        block_on(cleaning).unwrap();
        let mut outcome = Box::pin(task.wait_outcome());
        assert!(poll_once(&mut outcome).is_pending());
        release.send(()).unwrap();
        let outcome = block_on(outcome);
        assert_eq!(outcome.business, Err(TaskError::Cancelled));
        missing_ack(outcome.cleanup);
    }

    #[test]
    fn executor_loss_is_visible_before_any_shared_wait() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let shared = runtime.block_on(async { spawn(pending::<()>()).shared() });
        drop(runtime);
        for outcome in [shared.completed().unwrap(), block_on(shared.wait())] {
            assert_eq!(outcome.business, Err(TaskError::ExecutorStopped));
            assert!(matches!(
                outcome.cleanup,
                Err(CleanupFailure::ExecutorStopped)
            ));
        }
    }

    #[test]
    fn dropping_all_shared_observers_does_not_cancel_the_task() {
        let (release, gate) = oneshot::channel();
        let (done, finished) = oneshot::channel();
        let task = spawn(async move {
            gate.await.unwrap();
            done.send(
                current_context()
                    .unwrap()
                    .cancellation_token()
                    .is_cancelled(),
            )
            .unwrap();
        });
        let shared = task.shared();
        let mut waiting = Box::pin(shared.wait());
        assert!(poll_once(&mut waiting).is_pending());
        drop(waiting);
        drop(shared);
        release.send(()).unwrap();
        assert!(!block_on(finished).unwrap());
    }

    #[test]
    fn local_task_preserves_its_value_and_the_shared_cleanup_error() {
        let owner = LocalExecutor::new(1).unwrap();
        let task = block_on(owner.spawn(|| async {
            current_context()
                .unwrap()
                .defer_cleanup_result(async { Err(Error::from(ErrorKind::BrokenPipe)) })
                .unwrap();
            42
        }))
        .unwrap()
        .shared();
        let outcome = block_on(task.wait());
        assert_eq!(outcome.business, Ok(42));
        missing_ack(outcome.cleanup);
        block_on(owner.close()).unwrap();
    }

    #[test]
    fn panics_remain_distinct_from_reported_cleanup_failures() {
        let task = spawn(async {
            current_context()
                .unwrap()
                .defer_cleanup_result(async { Err(Error::from(ErrorKind::BrokenPipe)) })
                .unwrap();
            panic!("business");
        });
        let outcome: TaskOutcome<()> = block_on(task.wait_outcome());
        assert_eq!(outcome.business, Err(TaskError::Panicked));
        missing_ack(outcome.cleanup);

        let task = spawn(async {
            let context = current_context().unwrap();
            context
                .defer_cleanup_result(async { Err(Error::from(ErrorKind::BrokenPipe)) })
                .unwrap();
            context.defer_cleanup(async { panic!("cleanup") }).unwrap();
        });
        let outcome = block_on(task.wait_outcome());
        assert_eq!(outcome.business, Err(TaskError::Panicked));
        assert!(matches!(outcome.cleanup, Err(CleanupFailure::Panicked)));
    }

    struct DropCleanup {
        drops: Arc<AtomicUsize>,
        release: Option<oneshot::Receiver<()>>,
        cleaned: Arc<AtomicUsize>,
    }
    impl Drop for DropCleanup {
        fn drop(&mut self) {
            self.drops.fetch_add(1, Ordering::SeqCst);
            let context = current_context().expect("drop has context");
            let release = self.release.take().unwrap();
            let cleaned = self.cleaned.clone();
            context
                .defer_cleanup(async move {
                    assert!(current_context().is_some());
                    let _ = release.await;
                    cleaned.fetch_add(1, Ordering::SeqCst);
                })
                .unwrap();
        }
    }
    #[test]
    fn cancel_before_first_poll_drops_without_polling_and_waits_cleanup() {
        let token = CancellationToken::new();
        let context = CallContext::new(token.clone());
        let (release, receiver) = oneshot::channel();
        let drops = Arc::new(AtomicUsize::new(0));
        let cleaned = Arc::new(AtomicUsize::new(0));
        let guard = DropCleanup {
            drops: drops.clone(),
            release: Some(receiver),
            cleaned: cleaned.clone(),
        };
        let mut call = Box::pin(context.run(async move {
            let _guard = guard;
            panic!("must not poll");
        }));
        token.cancel();
        token.cancel();
        assert!(poll_once(&mut call).is_pending());
        assert_eq!(drops.load(Ordering::SeqCst), 1);
        assert_eq!(cleaned.load(Ordering::SeqCst), 0);
        assert!(current_context().is_none());
        release.send(()).unwrap();
        assert_eq!(block_on(call), Err(Cancelled));
        block_on(async {
            let (a, b) = futures::join!(context.wait_closed(), context.wait_closed());
            assert_eq!((a, b), (Ok(()), Ok(())));
        });
        assert_eq!(cleaned.load(Ordering::SeqCst), 1);
        assert_eq!(context.defer_cleanup(async {}), Err(CleanupClosed));
    }
    #[test]
    fn outer_drop_preserves_cleanup_and_cancelled_waiter_can_resume() {
        let context = CallContext::new(CancellationToken::new());
        let (release, receiver) = oneshot::channel();
        let drops = Arc::new(AtomicUsize::new(0));
        let cleaned = Arc::new(AtomicUsize::new(0));
        let guard = DropCleanup {
            drops: drops.clone(),
            release: Some(receiver),
            cleaned: cleaned.clone(),
        };
        let mut call = Box::pin(context.run(async move {
            let _guard = guard;
            pending::<()>().await;
        }));
        assert!(poll_once(&mut call).is_pending());
        drop(call);
        assert_eq!(drops.load(Ordering::SeqCst), 1);
        let mut waiting = Box::pin(context.wait_closed());
        assert!(poll_once(&mut waiting).is_pending());
        drop(waiting);
        release.send(()).unwrap();
        assert_eq!(block_on(context.wait_closed()), Ok(()));
        assert_eq!(cleaned.load(Ordering::SeqCst), 1);
    }
    #[test]
    fn cleanup_registration_during_cleanup_and_concurrent_dependencies() {
        let context = CallContext::new(CancellationToken::new());
        let (sender, receiver) = oneshot::channel();
        context
            .defer_cleanup(async move {
                receiver.await.unwrap();
            })
            .unwrap();
        context
            .defer_cleanup(async move {
                current_context().unwrap().defer_cleanup(async {}).unwrap();
                sender.send(()).unwrap();
            })
            .unwrap();
        assert_eq!(block_on(context.run(async { 17 })), Ok(17));
    }
    #[test]
    fn complete_commit_wins_late_cancel_during_cleanup() {
        let token = CancellationToken::new();
        let context = CallContext::new(token.clone());
        let (sender, receiver) = oneshot::channel();
        context
            .defer_cleanup(async move {
                receiver.await.unwrap();
            })
            .unwrap();
        let mut call = Box::pin(context.run(async { 23 }));
        assert!(poll_once(&mut call).is_pending());
        token.cancel();
        sender.send(()).unwrap();
        assert_eq!(block_on(call), Ok(23));
    }
    #[test]
    fn cancel_during_ready_poll_wins_and_never_repolls() {
        let token = CancellationToken::new();
        let context = CallContext::new(token.clone());
        let mut count = 0;
        let call = context.run(poll_fn(move |_| {
            count += 1;
            assert_eq!(count, 1);
            token.cancel();
            Poll::Ready(5)
        }));
        assert_eq!(block_on(call), Err(Cancelled));
    }
    #[test]
    fn nested_context_restored_after_poll_and_drop() {
        let outer = CallContext::new(CancellationToken::new());
        let inner = CallContext::new(CancellationToken::new());
        let token = outer.cancellation_token();
        assert_eq!(
            block_on(outer.run(async move {
                assert_eq!(
                    inner
                        .run(async {
                            current_context().unwrap().cancellation_token().cancel();
                        })
                        .await,
                    Err(Cancelled)
                );
                assert!(!current_context()
                    .unwrap()
                    .cancellation_token()
                    .is_cancelled());
                token.cancel();
            })),
            Err(Cancelled)
        );
        assert!(current_context().is_none());
    }
    #[test]
    fn many_cancel_waiters_and_threads_no_lost_notification() {
        let token = CancellationToken::new();
        let waiters: Vec<_> = (0..8)
            .map(|_| {
                let token = token.clone();
                std::thread::spawn(move || block_on(token.cancelled()))
            })
            .collect();
        token.cancel();
        for waiter in waiters {
            waiter.join().unwrap();
        }
        block_on(token.cancelled());
    }
    #[test]
    fn native_future_and_output_need_send_not_sync() {
        let future = async {
            let state = Cell::new(42);
            poll_fn(|_| Poll::Ready(())).await;
            state
        };
        fn assert_send<T: Send>(_: &T) {}
        let call = run(future);
        assert_send(&call);
        assert_eq!(block_on(call).unwrap().get(), 42);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        runtime.block_on(async {
            assert_eq!(spawn(async { Cell::new(7) }).wait().await.unwrap().get(), 7);
        });
    }
    #[test]
    fn panic_waits_cleanup_and_restores_scope() {
        let context = CallContext::new(CancellationToken::new());
        let (sender, receiver) = oneshot::channel();
        context
            .defer_cleanup(async move {
                receiver.await.unwrap();
            })
            .unwrap();
        let mut call = Box::pin(context.run(async {
            panic!("business panic");
        }));
        assert!(poll_once(&mut call).is_pending());
        assert!(current_context().is_none());
        sender.send(()).unwrap();
        assert!(std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| block_on(call))).is_err());
        assert_eq!(block_on(context.wait_closed()), Ok(()));
    }
    #[test]
    fn one_cleanup_panic_does_not_skip_other_cleanup() {
        let context = CallContext::new(CancellationToken::new());
        let cleaned = Arc::new(AtomicUsize::new(0));
        context
            .defer_cleanup(async {
                panic!("cleanup panic");
            })
            .unwrap();
        let other = cleaned.clone();
        context
            .defer_cleanup(async move {
                other.fetch_add(1, Ordering::SeqCst);
            })
            .unwrap();
        assert!(
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| block_on(
                context.run(async {})
            )))
            .is_err()
        );
        assert_eq!(cleaned.load(Ordering::SeqCst), 1);
        assert_eq!(block_on(context.wait_closed()), Err(CleanupFailed));
    }
    #[test]
    fn business_destructor_panic_still_waits_registered_cleanup() {
        struct PanickingDrop(Option<oneshot::Receiver<()>>);
        impl Drop for PanickingDrop {
            fn drop(&mut self) {
                let receiver = self.0.take().unwrap();
                current_context()
                    .unwrap()
                    .defer_cleanup(async move {
                        receiver.await.unwrap();
                    })
                    .unwrap();
                panic!("business destructor panic");
            }
        }
        let context = CallContext::new(CancellationToken::new());
        let (sender, receiver) = oneshot::channel();
        let guard = PanickingDrop(Some(receiver));
        let mut call = Box::pin(context.run(async move {
            let _guard = guard;
            pending::<()>().await;
        }));
        assert!(poll_once(&mut call).is_pending());
        context.cancel();
        assert!(poll_once(&mut call).is_pending());
        sender.send(()).unwrap();
        assert!(std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| block_on(call))).is_err());
        assert_eq!(block_on(context.wait_closed()), Ok(()));
    }
    #[test]
    fn cleanup_destructor_can_register_cleanup_without_lock_reentry() {
        struct RegisterOnDrop(Arc<AtomicUsize>);
        impl Drop for RegisterOnDrop {
            fn drop(&mut self) {
                let count = self.0.clone();
                current_context()
                    .unwrap()
                    .defer_cleanup(async move {
                        count.fetch_add(1, Ordering::SeqCst);
                    })
                    .unwrap();
            }
        }
        let context = CallContext::new(CancellationToken::new());
        let count = Arc::new(AtomicUsize::new(0));
        let guard = RegisterOnDrop(count.clone());
        context
            .defer_cleanup(async move {
                drop(guard);
            })
            .unwrap();
        assert_eq!(block_on(context.run(async {})), Ok(()));
        assert_eq!(count.load(Ordering::SeqCst), 1);
    }
    #[test]
    fn concurrent_cleanup_registration_wakes_pending_driver() {
        let context = CallContext::new(CancellationToken::new());
        let (sender, receiver) = oneshot::channel();
        context
            .defer_cleanup(async move {
                receiver.await.unwrap();
            })
            .unwrap();
        let mut call = Box::pin(context.run(async { 31 }));
        assert!(poll_once(&mut call).is_pending());
        let closing = context.clone();
        let waiter = std::thread::spawn(move || block_on(closing.wait_closed()));
        context
            .defer_cleanup(async move {
                sender.send(()).unwrap();
            })
            .unwrap();
        assert_eq!(waiter.join().unwrap(), Ok(()));
        assert_eq!(block_on(call), Ok(31));
    }
    #[test]
    fn duplicate_run_is_rejected_without_reusing_the_context() {
        let context = CallContext::new(CancellationToken::new());
        let first = context.run(async {});
        assert!(
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| context.run(async {})))
                .is_err()
        );
        assert_eq!(block_on(first), Ok(()));
    }
    #[test]
    fn timers_zero_overflow_and_timeout_ready_priority() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        runtime.block_on(async {
            sleep(Duration::ZERO).await;
            assert_eq!(timeout(Duration::ZERO, async { 7 }).await, Ok(7));
            assert_eq!(timeout(Duration::ZERO, pending::<()>()).await, Err(Elapsed));
            let long = spawn(sleep(Duration::MAX));
            assert_eq!(long.cancel_and_wait().await, Err(TaskError::Cancelled));
        });
    }
}
