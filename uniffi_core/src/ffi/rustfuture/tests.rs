use once_cell::sync::OnceCell;
use std::{
    future::Future,
    mem::ManuallyDrop,
    panic,
    pin::Pin,
    sync::{Arc, Mutex},
    task::{Context, Poll, Waker},
};

use super::*;
use crate::{test_util::TestError, Lift, RustBuffer, RustCallStatusCode};

// Sender/Receiver pair that we use for testing
struct Channel {
    result: Option<Result<Result<String, TestError>, LiftArgsError>>,
    waker: Option<Waker>,
}

struct Sender(Arc<Mutex<Channel>>);

impl Sender {
    fn wake(&self) {
        let inner = self.0.lock().unwrap();
        if let Some(waker) = &inner.waker {
            waker.wake_by_ref();
        }
    }

    fn send(&self, value: Result<String, TestError>) {
        let mut inner = self.0.lock().unwrap();
        if inner.result.replace(Ok(value)).is_some() {
            panic!("value already sent");
        }
        if let Some(waker) = &inner.waker {
            waker.wake_by_ref();
        }
    }

    fn send_lift_args_error(&self, arg_name: &'static str, error: anyhow::Error) {
        let mut inner = self.0.lock().unwrap();
        if inner
            .result
            .replace(Err(LiftArgsError { arg_name, error }))
            .is_some()
        {
            panic!("value already sent");
        }
        if let Some(waker) = &inner.waker {
            waker.wake_by_ref();
        }
    }
}

struct Receiver(Arc<Mutex<Channel>>);

impl Future for Receiver {
    type Output = Result<Result<String, TestError>, LiftArgsError>;

    fn poll(
        self: Pin<&mut Self>,
        context: &mut Context<'_>,
    ) -> Poll<Result<Result<String, TestError>, LiftArgsError>> {
        let mut inner = self.0.lock().unwrap();
        match inner.result.take() {
            Some(v) => Poll::Ready(v),
            None => {
                inner.waker = Some(context.waker().clone());
                Poll::Pending
            }
        }
    }
}

// Create a sender and rust future that we can use for testing
fn channel() -> (Sender, Arc<RustFuture<RustBuffer>>) {
    let channel = Arc::new(Mutex::new(Channel {
        result: None,
        waker: None,
    }));
    let rust_future = RustFuture::new(Box::pin(Receiver(channel.clone())), crate::UniFfiTag);
    (Sender(channel), Arc::new(rust_future))
}

/// Poll a Rust future and get an OnceCell that's set when the continuation is called
fn poll(rust_future: &Arc<RustFuture<RustBuffer>>) -> Arc<OnceCell<RustFuturePoll>> {
    let cell = Arc::new(OnceCell::new());
    let handle = Arc::into_raw(cell.clone()) as u64;
    rust_future
        .clone()
        .poll(RustFutureContinuationBoundCallback {
            callback: poll_continuation,
            data: handle,
        });
    cell
}

extern "C" fn poll_continuation(data: u64, code: RustFuturePoll) {
    let cell = unsafe { Arc::from_raw(data as *const OnceCell<RustFuturePoll>) };
    cell.set(code).expect("Error setting OnceCell");
}

fn complete(rust_future: Arc<RustFuture<RustBuffer>>) -> (RustBuffer, RustCallStatus) {
    let mut out_status_code = RustCallStatus::default();
    let return_value = rust_future.complete(&mut out_status_code);
    (return_value, out_status_code)
}

#[test]
fn test_success() {
    let (sender, rust_future) = channel();

    // Test polling the rust future before it's ready
    let continuation_result = poll(&rust_future);
    assert_eq!(continuation_result.get(), None);
    sender.wake();
    assert_eq!(continuation_result.get(), Some(&RustFuturePoll::Wake));

    // Test polling the rust future when it's ready
    let continuation_result = poll(&rust_future);
    assert_eq!(continuation_result.get(), None);
    sender.send(Ok("All done".into()));
    assert_eq!(continuation_result.get(), Some(&RustFuturePoll::Wake));

    // Future polls should immediately return ready
    let continuation_result = poll(&rust_future);
    assert_eq!(continuation_result.get(), Some(&RustFuturePoll::Ready));

    // Complete the future
    let (return_buf, call_status) = complete(rust_future);
    assert_eq!(call_status.code, RustCallStatusCode::Success);
    assert_eq!(
        <String as Lift<crate::UniFfiTag>>::try_lift(return_buf).unwrap(),
        "All done"
    );
}

#[test]
fn test_error() {
    let (sender, rust_future) = channel();

    let continuation_result = poll(&rust_future);
    assert_eq!(continuation_result.get(), None);
    sender.send(Err("Something went wrong".into()));
    assert_eq!(continuation_result.get(), Some(&RustFuturePoll::Wake));

    let continuation_result = poll(&rust_future);
    assert_eq!(continuation_result.get(), Some(&RustFuturePoll::Ready));

    let (_, call_status) = complete(rust_future);
    assert_eq!(call_status.code, RustCallStatusCode::Error);
    assert_eq!(
        <TestError as Lift<crate::UniFfiTag>>::try_lift_from_rust_buffer(ManuallyDrop::into_inner(
            call_status.error_buf
        ))
        .unwrap(),
        TestError::from("Something went wrong"),
    )
}

#[test]
fn test_lift_args_error() {
    let (sender, rust_future) = channel();

    let continuation_result = poll(&rust_future);
    assert_eq!(continuation_result.get(), None);
    sender.send_lift_args_error("arg0", anyhow::anyhow!("Invalid handle"));
    assert_eq!(continuation_result.get(), Some(&RustFuturePoll::Wake));

    let continuation_result = poll(&rust_future);
    assert_eq!(continuation_result.get(), Some(&RustFuturePoll::Ready));

    let (_, call_status) = complete(rust_future);
    assert_eq!(call_status.code, RustCallStatusCode::UnexpectedError);
    assert_eq!(
        <String as Lift<crate::UniFfiTag>>::try_lift(ManuallyDrop::into_inner(
            call_status.error_buf
        ))
        .unwrap(),
        "Failed to convert arg 'arg0':\nInvalid handle",
    )
}

// Once `complete` is called, the inner future should be released, even if wakers still hold a
// reference to the RustFuture
#[test]
fn test_cancel() {
    let (_sender, rust_future) = channel();

    let continuation_result = poll(&rust_future);
    assert_eq!(continuation_result.get(), None);
    rust_future.cancel();
    // Cancellation requests another poll; only that poll can confirm cleanup.
    assert_eq!(continuation_result.get(), Some(&RustFuturePoll::Wake));

    // Future polls should immediately invoke the callback with RustFuturePoll::Ready
    let continuation_result = poll(&rust_future);
    assert_eq!(continuation_result.get(), Some(&RustFuturePoll::Ready));

    let (_, call_status) = complete(rust_future);
    assert_eq!(call_status.code, RustCallStatusCode::Cancelled);
}

// Once `free` is called, the inner future should be released, even if wakers still hold a
// reference to the RustFuture
#[test]
fn test_release_future() {
    let (sender, rust_future) = channel();
    // Create a weak reference to the channel to use to check if rust_future has dropped its
    // future.
    let channel_weak = Arc::downgrade(&sender.0);
    drop(sender);
    // Create an extra ref to rust_future, simulating a waker that still holds a reference to
    // it
    let rust_future2 = rust_future.clone();

    // Complete the rust future
    rust_future.free();
    // Even though rust_future is still alive, the channel shouldn't be
    assert!(Arc::strong_count(&rust_future2) > 0);
    assert_eq!(channel_weak.strong_count(), 0);
    assert!(channel_weak.upgrade().is_none());
}

// If `free` is called with a continuation still stored, we should call it them then.
//
// This shouldn't happen in practice, but it seems like good defensive programming
#[test]
fn test_complete_with_stored_continuation() {
    let (_sender, rust_future) = channel();

    let continuation_result = poll(&rust_future);
    rust_future.free();
    assert_eq!(continuation_result.get(), Some(&RustFuturePoll::Ready));
}

// Test what happens if we see a `wake()` call while we're polling the future.  This can
// happen, for example, with futures that are handled by a tokio thread pool.  We should
// schedule another poll of the future in this case.
#[test]
fn test_wake_during_poll() {
    let mut first_time = true;
    let future = std::future::poll_fn(move |ctx| {
        if first_time {
            first_time = false;
            // Wake the future while we are in the middle of polling it
            ctx.waker().wake_by_ref();
            Poll::Pending
        } else {
            // The second time we're polled, we're ready
            Poll::Ready(Ok("All done".to_owned()))
        }
    });
    let rust_future: Arc<RustFuture<RustBuffer>> =
        Arc::new(RustFuture::new(Box::pin(future), crate::UniFfiTag));
    let continuation_result = poll(&rust_future);
    // The continuation function should called immediately
    assert_eq!(continuation_result.get(), Some(&RustFuturePoll::Wake));
    // A second poll should finish the future
    let continuation_result = poll(&rust_future);
    assert_eq!(continuation_result.get(), Some(&RustFuturePoll::Ready));
    let (return_buf, call_status) = complete(rust_future);
    assert_eq!(call_status.code, RustCallStatusCode::Success);
    assert_eq!(
        <String as Lift<crate::UniFfiTag>>::try_lift(return_buf).unwrap(),
        "All done"
    );
}

mod consuming {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn ready_handle<T>(future: RustFuture<T>) -> (Handle, std::sync::Weak<RustFuture<T>>) {
        let future = Arc::new(future);
        let shell = Arc::downgrade(&future);
        let result = Arc::new(OnceCell::new());
        future.clone().poll(RustFutureContinuationBoundCallback {
            callback: poll_continuation,
            data: Arc::into_raw(result.clone()) as u64,
        });
        assert_eq!(result.get(), Some(&RustFuturePoll::Ready));
        (Handle::from_arc(future), shell)
    }

    fn consume<T: FfiDefault>(future: RustFuture<T>) -> (T, RustCallStatus) {
        let (handle, shell) = ready_handle(future);
        let mut status = RustCallStatus::default();
        // SAFETY: ready_handle creates the correctly typed handle, exclusively owned here.
        let value = unsafe { rust_future_complete_and_free::<T>(handle, &mut status) };
        assert!(
            shell.upgrade().is_none(),
            "terminal must release the future shell"
        );
        (value, status)
    }

    #[test]
    fn scalar_and_unit_consume_their_handles() {
        let (value, status) = consume(RustFuture::new(async { Ok(42u32) }, crate::UniFfiTag));
        assert_eq!(value, 42);
        assert_eq!(status.code, RustCallStatusCode::Success);
        let ((), status) = consume(RustFuture::new(async { Ok(()) }, crate::UniFfiTag));
        assert_eq!(status.code, RustCallStatusCode::Success);
    }

    #[test]
    fn returned_buffer_outlives_the_future_shell() {
        let (buffer, status) = consume(RustFuture::new(
            async { Ok("owned after completion".to_owned()) },
            crate::UniFfiTag,
        ));
        assert_eq!(status.code, RustCallStatusCode::Success);
        assert_eq!(
            <String as Lift<crate::UniFfiTag>>::try_lift(buffer).unwrap(),
            "owned after completion"
        );
    }

    #[test]
    fn error_buffers_outlive_the_future_shell() {
        let (buffer, status) = consume(RustFuture::new(
            async { Ok(Err::<String, TestError>("declared failure".into())) },
            crate::UniFfiTag,
        ));
        buffer.destroy();
        assert_eq!(status.code, RustCallStatusCode::Error);
        assert_eq!(
            <TestError as Lift<crate::UniFfiTag>>::try_lift_from_rust_buffer(
                ManuallyDrop::into_inner(status.error_buf)
            )
            .unwrap(),
            TestError::from("declared failure")
        );

        let (buffer, status) = consume(RustFuture::new(
            async {
                Err::<String, _>(LiftArgsError {
                    arg_name: "value",
                    error: anyhow::anyhow!("invalid argument"),
                })
            },
            crate::UniFfiTag,
        ));
        buffer.destroy();
        assert_eq!(status.code, RustCallStatusCode::UnexpectedError);
        assert_eq!(
            <String as Lift<crate::UniFfiTag>>::try_lift(ManuallyDrop::into_inner(
                status.error_buf
            ))
            .unwrap(),
            "Failed to convert arg 'value':\ninvalid argument"
        );
    }

    struct Payload(Arc<AtomicUsize>);

    impl Drop for Payload {
        fn drop(&mut self) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    struct OwnedOutput(Arc<Payload>);

    // SAFETY: The scalar carrier transfers one Arc reference. The test consumes it once as Payload.
    unsafe impl LowerReturn<crate::UniFfiTag> for OwnedOutput {
        type ReturnType = u64;
        fn lower_return(value: Self) -> Result<u64, crate::RustCallError> {
            Ok(Handle::from_arc(value.0).as_raw())
        }
    }

    #[test]
    fn returned_object_has_independent_ownership() {
        let dropped = Arc::new(AtomicUsize::new(0));
        let object = Arc::new(Payload(dropped.clone()));
        let object_weak = Arc::downgrade(&object);
        let (raw, status) = consume(RustFuture::new(
            async move { Ok(OwnedOutput(object)) },
            crate::UniFfiTag,
        ));
        assert_eq!(status.code, RustCallStatusCode::Success);
        assert_eq!(object_weak.strong_count(), 1);
        assert_eq!(dropped.load(Ordering::SeqCst), 0);
        // SAFETY: OwnedOutput transferred exactly one Payload Arc into this carrier.
        let delivered = unsafe { Handle::from_raw(raw).unwrap().into_arc::<Payload>() };
        assert_eq!(Arc::strong_count(&delivered), 1);
        drop(delivered);
        assert_eq!(dropped.load(Ordering::SeqCst), 1);
        assert!(object_weak.upgrade().is_none());
    }

    struct PanickingLower(Payload);

    // SAFETY: This conversion unwinds without creating an owning FFI carrier.
    unsafe impl LowerReturn<crate::UniFfiTag> for PanickingLower {
        type ReturnType = u32;
        fn lower_return(value: Self) -> Result<u32, crate::RustCallError> {
            let _resource = value.0;
            panic!("lower failed")
        }
    }

    #[test]
    fn business_and_lower_panics_still_consume_the_handle() {
        let (_, status) = consume(RustFuture::<u32>::new(
            std::future::poll_fn::<Result<u32, LiftArgsError>, _>(|_| panic!("business failed")),
            crate::UniFfiTag,
        ));
        assert_eq!(status.code, RustCallStatusCode::UnexpectedError);
        assert_eq!(
            <String as Lift<crate::UniFfiTag>>::try_lift(ManuallyDrop::into_inner(
                status.error_buf
            ))
            .unwrap(),
            "business failed"
        );
        let dropped = Arc::new(AtomicUsize::new(0));
        let resource = PanickingLower(Payload(dropped.clone()));
        let (_, status) = consume(RustFuture::new(
            async move { Ok(resource) },
            crate::UniFfiTag,
        ));
        assert_eq!(status.code, RustCallStatusCode::UnexpectedError);
        assert_eq!(dropped.load(Ordering::SeqCst), 1);
        assert_eq!(
            <String as Lift<crate::UniFfiTag>>::try_lift(ManuallyDrop::into_inner(
                status.error_buf
            ))
            .unwrap(),
            "lower failed"
        );
    }

    #[test]
    fn borrowed_completion_does_not_consume_the_handle() {
        let (handle, shell) = ready_handle(RustFuture::new(async { Ok(42u32) }, crate::UniFfiTag));
        let mut status = RustCallStatus::default();
        // SAFETY: The ready handle is exclusively owned here; completion only borrows it.
        assert_eq!(
            unsafe { rust_future_complete::<u32>(handle.clone(), &mut status) },
            42
        );
        assert_eq!(status.code, RustCallStatusCode::Success);
        assert_eq!(shell.strong_count(), 1);
        // SAFETY: The borrowed completion has not consumed the handle.
        unsafe { rust_future_free::<u32>(handle) };
        assert!(shell.upgrade().is_none());
    }
}

#[cfg(feature = "async-runtime")]
mod lifecycle {
    use super::*;
    use rust_runtime::current_context;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct CleanupGuard {
        dropped: Arc<AtomicUsize>,
        cleaned: Arc<AtomicUsize>,
        gate: Option<futures::channel::oneshot::Receiver<()>>,
    }

    impl Drop for CleanupGuard {
        fn drop(&mut self) {
            self.dropped.fetch_add(1, Ordering::SeqCst);
            let gate = self.gate.take().unwrap();
            let cleaned = self.cleaned.clone();
            if let Some(context) = current_context() {
                context
                    .defer_cleanup(async move {
                        let _ = gate.await;
                        cleaned.fetch_add(1, Ordering::SeqCst);
                    })
                    .unwrap();
            }
        }
    }

    fn guard() -> (CleanupGuard, futures::channel::oneshot::Sender<()>) {
        let (sender, receiver) = futures::channel::oneshot::channel();
        (
            CleanupGuard {
                dropped: Arc::new(AtomicUsize::new(0)),
                cleaned: Arc::new(AtomicUsize::new(0)),
                gate: Some(receiver),
            },
            sender,
        )
    }

    fn observe<T>(future: &Arc<RustFuture<T>>) -> Arc<OnceCell<RustFuturePoll>> {
        let cell = Arc::new(OnceCell::new());
        future.clone().poll(RustFutureContinuationBoundCallback {
            callback: poll_continuation,
            data: Arc::into_raw(cell.clone()) as u64,
        });
        cell
    }

    fn observe_pending<T>(future: &Arc<RustFuture<T>>) -> Arc<OnceCell<RustFuturePoll>> {
        // Inserting cleanup into FuturesUnordered may schedule an extra poll.
        // Such Wake notifications are not terminal acknowledgements.
        for _ in 0..8 {
            let result = observe(future);
            if result.get() != Some(&RustFuturePoll::Wake) {
                return result;
            }
        }
        panic!("cleanup did not quiesce at its closed gate");
    }

    #[test]
    fn cancellation_waits_for_business_drop_and_cleanup() {
        check_cancel_cleanup(|future, _| future.cancel());
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn token_requested_after_first_pending_poll_wakes_the_ffi_continuation() {
        check_cancel_cleanup(|_, context| {
            let token = context.cancellation_token();
            std::thread::spawn(move || token.cancel()).join().unwrap();
        });
    }

    fn check_cancel_cleanup(cancel: impl FnOnce(&RustFuture<u32>, rust_runtime::CallContext)) {
        let (resource, gate) = guard();
        let dropped = resource.dropped.clone();
        let cleaned = resource.cleaned.clone();
        let (sender, receiver) = std::sync::mpsc::channel();
        let future = Arc::new(RustFuture::<u32>::new(
            async move {
                let _resource = resource;
                sender.send(current_context().unwrap()).unwrap();
                std::future::pending::<()>().await;
                Ok(7u32)
            },
            crate::UniFfiTag,
        ));
        let waiting = observe(&future);
        assert_eq!(waiting.get(), None);
        cancel(&future, receiver.try_recv().unwrap());
        assert_eq!(waiting.get(), Some(&RustFuturePoll::Wake));
        let cleaning = observe_pending(&future);
        assert_eq!(
            cleaning.get(),
            None,
            "cancel is not a cleanup acknowledgement"
        );
        assert_eq!(dropped.load(Ordering::SeqCst), 1);
        assert_eq!(cleaned.load(Ordering::SeqCst), 0);
        gate.send(()).unwrap();
        assert_eq!(cleaning.get(), Some(&RustFuturePoll::Wake));
        assert_eq!(observe(&future).get(), Some(&RustFuturePoll::Ready));
        assert_eq!(cleaned.load(Ordering::SeqCst), 1);
        let mut status = RustCallStatus::default();
        assert_eq!(future.complete(&mut status), 0);
        assert_eq!(status.code, RustCallStatusCode::Cancelled);
        future.free();
    }

    #[test]
    fn cancellation_before_first_poll_drops_captures_in_context() {
        let (resource, gate) = guard();
        let cleaned = resource.cleaned.clone();
        let polled = Arc::new(AtomicUsize::new(0));
        let business_polled = polled.clone();
        let future = Arc::new(RustFuture::<u32>::new(
            async move {
                let _resource = resource;
                business_polled.fetch_add(1, Ordering::SeqCst);
                Ok(7u32)
            },
            crate::UniFfiTag,
        ));
        future.cancel();
        let cleaning = observe_pending(&future);
        assert_ne!(cleaning.get(), Some(&RustFuturePoll::Ready));
        assert_eq!(polled.load(Ordering::SeqCst), 0);
        gate.send(()).unwrap();
        assert_eq!(observe(&future).get(), Some(&RustFuturePoll::Ready));
        assert_eq!(cleaned.load(Ordering::SeqCst), 1);
        future.free();
    }

    #[test]
    fn consuming_terminal_waits_for_cancel_cleanup_and_preserves_commit() {
        for cancel in [false, true] {
            let (resource, gate) = guard();
            let dropped = resource.dropped.clone();
            let cleaned = resource.cleaned.clone();
            let future = Arc::new(RustFuture::<u32>::new(
                async move {
                    let _resource = resource;
                    if cancel {
                        std::future::pending::<()>().await;
                    }
                    Ok(7u32)
                },
                crate::UniFfiTag,
            ));
            if cancel {
                let business = observe(&future);
                assert_eq!(business.get(), None);
                future.cancel();
                assert_eq!(business.get(), Some(&RustFuturePoll::Wake));
            }
            let cleaning = observe_pending(&future);
            assert_eq!(cleaning.get(), None);
            assert_eq!(dropped.load(Ordering::SeqCst), 1);
            assert_eq!(cleaned.load(Ordering::SeqCst), 0);
            gate.send(()).unwrap();
            assert_eq!(cleaning.get(), Some(&RustFuturePoll::Wake));
            assert_eq!(observe(&future).get(), Some(&RustFuturePoll::Ready));
            assert_eq!(cleaned.load(Ordering::SeqCst), 1);
            // Cancellation after successful commitment must not replace the result.
            future.cancel();
            let shell = Arc::downgrade(&future);
            let mut status = RustCallStatus::default();
            // SAFETY: Ready was observed after cleanup; this is the sole handle owner.
            let value = unsafe {
                rust_future_complete_and_free::<u32>(Handle::from_arc(future), &mut status)
            };
            assert_eq!(value, if cancel { 0 } else { 7 });
            assert_eq!(
                status.code,
                if cancel {
                    RustCallStatusCode::Cancelled
                } else {
                    RustCallStatusCode::Success
                }
            );
            assert!(shell.upgrade().is_none());
            assert_eq!(dropped.load(Ordering::SeqCst), 1);
            assert_eq!(cleaned.load(Ordering::SeqCst), 1);
        }
    }

    struct LowerCleanupOutput(CleanupGuard);

    // SAFETY: The output is an owned scalar; dropping the resource registers caller cleanup.
    unsafe impl LowerReturn<crate::UniFfiTag> for LowerCleanupOutput {
        type ReturnType = u32;
        fn lower_return(value: Self) -> Result<u32, crate::RustCallError> {
            drop(value.0);
            Ok(7)
        }
    }

    #[test]
    fn consuming_terminal_keeps_callers_registered_cleanup() {
        use rust_runtime::{CallContext, CancellationToken};

        let (resource, gate) = guard();
        let dropped = resource.dropped.clone();
        let cleaned = resource.cleaned.clone();
        let future = Arc::new(RustFuture::<u32>::new(
            async move { Ok(LowerCleanupOutput(resource)) },
            crate::UniFfiTag,
        ));
        assert_eq!(observe(&future).get(), Some(&RustFuturePoll::Ready));
        let shell = Arc::downgrade(&future);
        let handle = Handle::from_arc(future);
        let parent = CallContext::new(CancellationToken::new());
        let mut delivery = Box::pin(parent.run(async move {
            let mut status = RustCallStatus::default();
            // SAFETY: This parent owns the live, ready handle; no other access is possible.
            let value = unsafe { rust_future_complete_and_free::<u32>(handle, &mut status) };
            assert_eq!(status.code, RustCallStatusCode::Success);
            value
        }));
        let waker = futures::task::noop_waker();
        let mut cx = Context::from_waker(&waker);
        assert!(delivery.as_mut().poll(&mut cx).is_pending());
        assert!(shell.upgrade().is_none());
        assert_eq!(dropped.load(Ordering::SeqCst), 1);
        assert_eq!(cleaned.load(Ordering::SeqCst), 0);
        gate.send(()).unwrap();
        assert_eq!(delivery.as_mut().poll(&mut cx), Poll::Ready(Ok(7)));
        assert_eq!(cleaned.load(Ordering::SeqCst), 1);
    }

    struct Output {
        lowered: Arc<AtomicUsize>,
        dropped: Arc<AtomicUsize>,
    }
    impl Drop for Output {
        fn drop(&mut self) {
            self.dropped.fetch_add(1, Ordering::SeqCst);
        }
    }
    // This test type lowers to an owned scalar; counters observe when the
    // conversion consumes the Rust value, without creating an FFI allocation.
    unsafe impl LowerReturn<crate::UniFfiTag> for Output {
        type ReturnType = u32;
        fn lower_return(value: Self) -> Result<u32, crate::RustCallError> {
            value.lowered.fetch_add(1, Ordering::SeqCst);
            Ok(7)
        }
    }

    #[test]
    fn ready_keeps_rust_output_until_complete_and_late_cancel_loses() {
        let lowered = Arc::new(AtomicUsize::new(0));
        let dropped = Arc::new(AtomicUsize::new(0));
        let output = Output {
            lowered: lowered.clone(),
            dropped: dropped.clone(),
        };
        let future = Arc::new(RustFuture::<u32>::new(
            async move { Ok(output) },
            crate::UniFfiTag,
        ));
        assert_eq!(observe(&future).get(), Some(&RustFuturePoll::Ready));
        assert_eq!(
            lowered.load(Ordering::SeqCst),
            0,
            "poll must not transfer Rust ownership to FFI"
        );
        future.cancel();
        let mut status = RustCallStatus::default();
        assert_eq!(future.complete(&mut status), 7);
        assert_eq!(status.code, RustCallStatusCode::Success);
        assert_eq!(lowered.load(Ordering::SeqCst), 1);
        assert_eq!(dropped.load(Ordering::SeqCst), 1);
        future.free();
    }

    #[test]
    fn ready_output_is_dropped_without_lowering_when_handle_is_freed() {
        let lowered = Arc::new(AtomicUsize::new(0));
        let dropped = Arc::new(AtomicUsize::new(0));
        let output = Output {
            lowered: lowered.clone(),
            dropped: dropped.clone(),
        };
        let future = Arc::new(RustFuture::<u32>::new(
            async move { Ok(output) },
            crate::UniFfiTag,
        ));
        assert_eq!(observe(&future).get(), Some(&RustFuturePoll::Ready));
        future.free();
        assert_eq!(lowered.load(Ordering::SeqCst), 0);
        assert_eq!(dropped.load(Ordering::SeqCst), 1);
    }

    struct CleanupOutput {
        _resource: CleanupGuard,
    }

    // No owning ABI value is created: the test observes the cleanup registered
    // by dropping a Rust output that was never delivered to foreign code.
    unsafe impl LowerReturn<crate::UniFfiTag> for CleanupOutput {
        type ReturnType = u32;
        fn lower_return(_value: Self) -> Result<u32, crate::RustCallError> {
            panic!("an abandoned output must not be lowered")
        }
    }

    #[test]
    fn nested_free_waits_for_unpolled_captures_and_undelivered_output_cleanup() {
        use rust_runtime::{CallContext, CancellationToken};

        for poll_before_free in [false, true] {
            let (resource, gate) = guard();
            let dropped = resource.dropped.clone();
            let cleaned = resource.cleaned.clone();
            let future = Arc::new(RustFuture::<u32>::new(
                async move {
                    Ok(CleanupOutput {
                        _resource: resource,
                    })
                },
                crate::UniFfiTag,
            ));
            if poll_before_free {
                assert_eq!(observe(&future).get(), Some(&RustFuturePoll::Ready));
            }
            let parent = CallContext::new(CancellationToken::new());
            let mut releasing = Box::pin(parent.run(async move { future.free() }));
            let waker = futures::task::noop_waker();
            let mut cx = Context::from_waker(&waker);
            assert!(releasing.as_mut().poll(&mut cx).is_pending());
            assert_eq!(dropped.load(Ordering::SeqCst), 1);
            assert_eq!(cleaned.load(Ordering::SeqCst), 0);
            assert!(releasing.as_mut().poll(&mut cx).is_pending());
            gate.send(()).unwrap();
            assert_eq!(releasing.as_mut().poll(&mut cx), Poll::Ready(Ok(())));
            assert_eq!(cleaned.load(Ordering::SeqCst), 1);
        }
    }

    #[cfg(feature = "tokio")]
    mod inline_tokio {
        use super::*;
        use std::{
            cell::{Cell, RefCell},
            marker::PhantomPinned,
        };

        type Events = Arc<Mutex<Vec<(&'static str, bool, bool)>>>;
        fn record(events: &Events, event: &'static str) {
            events.lock().unwrap().push((
                event,
                current_context().is_some(),
                tokio::runtime::Handle::try_current().is_ok(),
            ));
        }
        struct ScopedOutput(Events);
        impl Drop for ScopedOutput {
            fn drop(&mut self) {
                record(&self.0, "output-drop");
            }
        }
        // SAFETY: The only ABI value is an owned scalar. No pointers or buffers
        // escape; the event records whether complete actually lowered the value.
        unsafe impl LowerReturn<crate::UniFfiTag> for ScopedOutput {
            type ReturnType = u32;
            fn lower_return(value: Self) -> Result<u32, crate::RustCallError> {
                record(&value.0, "lower");
                Ok(7)
            }
        }
        struct PinnedBusiness {
            output: RefCell<Option<ScopedOutput>>,
            events: Events,
            addresses: Arc<Mutex<Vec<usize>>>,
            polls: Cell<usize>,
            panic_on_drop: bool,
            _pin: PhantomPinned,
        }
        impl Future for PinnedBusiness {
            type Output = Result<ScopedOutput, LiftArgsError>;
            fn poll(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Self::Output> {
                self.addresses
                    .lock()
                    .unwrap()
                    .push(self.as_ref().get_ref() as *const Self as usize);
                record(&self.events, "poll");
                self.polls.set(self.polls.get() + 1);
                if self.polls.get() == 1 {
                    return Poll::Pending;
                }
                let events = self.events.clone();
                let panic_on_cleanup = !self.panic_on_drop;
                current_context()
                    .unwrap()
                    .defer_cleanup(async move {
                        record(&events, "cleanup");
                        if panic_on_cleanup {
                            panic!("inline FFI cleanup panic");
                        }
                    })
                    .unwrap();
                Poll::Ready(Ok(self.output.borrow_mut().take().unwrap()))
            }
        }
        impl Drop for PinnedBusiness {
            fn drop(&mut self) {
                self.addresses
                    .lock()
                    .unwrap()
                    .push(self as *const Self as usize);
                record(&self.events, "business-drop");
                if self.panic_on_drop {
                    panic!("inline FFI business drop panic");
                }
            }
        }
        fn business(
            events: &Events,
            addresses: &Arc<Mutex<Vec<usize>>>,
            panic_on_drop: bool,
        ) -> PinnedBusiness {
            PinnedBusiness {
                output: RefCell::new(Some(ScopedOutput(events.clone()))),
                events: events.clone(),
                addresses: addresses.clone(),
                polls: Cell::new(0),
                panic_on_drop,
                _pin: PhantomPinned,
            }
        }

        #[test]
        fn terminal_panics_drop_inline_business_once_and_scope_undelivered_output() {
            static_assertions::assert_not_impl_any!(PinnedBusiness: Unpin, Sync);
            for panic_on_drop in [false, true] {
                let events = Events::default();
                let addresses = Arc::new(Mutex::new(Vec::new()));
                let future = Arc::new(RustFuture::<u32>::new_tokio(
                    business(&events, &addresses, panic_on_drop),
                    crate::UniFfiTag,
                ));
                assert!(observe_pending(&future).get().is_none());
                assert_eq!(observe(&future).get(), Some(&RustFuturePoll::Ready));
                let mut status = RustCallStatus::default();
                assert_eq!(future.complete(&mut status), 0);
                assert_eq!(status.code, RustCallStatusCode::UnexpectedError);
                // The panic buffer was never handed to foreign code.
                ManuallyDrop::into_inner(status.error_buf).destroy();
                future.free();
                assert_eq!(
                    *events.lock().unwrap(),
                    vec![
                        ("poll", true, true),
                        ("poll", true, true),
                        ("business-drop", true, true),
                        ("cleanup", true, true),
                        ("output-drop", true, true),
                    ]
                );
                let addresses = addresses.lock().unwrap();
                assert_eq!(addresses.len(), 3);
                assert!(addresses.iter().all(|address| *address == addresses[0]));
                assert!(current_context().is_none());
                assert!(tokio::runtime::Handle::try_current().is_err());
            }
        }

        #[test]
        fn unpolled_free_preserves_resolved_compat_drop_scope() {
            // Derive the expected runtime scope from the actual locked Compat,
            // so this gate also describes 0.2.5 without claiming it ran here.
            struct CompatDrop(Events);
            impl Drop for CompatDrop {
                fn drop(&mut self) {
                    record(&self.0, "compat-drop");
                }
            }
            let expected = Events::default();
            drop(async_compat::Compat::new(CompatDrop(expected.clone())));
            let runtime = expected.lock().unwrap()[0].2;
            for panic_on_drop in [false, true] {
                let events = Events::default();
                let addresses = Arc::new(Mutex::new(Vec::new()));
                let future = RustFuture::<u32>::new_tokio(
                    business(&events, &addresses, panic_on_drop),
                    crate::UniFfiTag,
                );
                assert_eq!(
                    panic::catch_unwind(panic::AssertUnwindSafe(|| future.free())).is_err(),
                    panic_on_drop
                );
                drop(future);
                assert_eq!(
                    *events.lock().unwrap(),
                    vec![
                        ("business-drop", true, runtime),
                        ("output-drop", true, runtime),
                    ]
                );
                assert_eq!(addresses.lock().unwrap().len(), 1);
                assert!(current_context().is_none());
                assert!(tokio::runtime::Handle::try_current().is_err());
            }
        }
    }

    #[cfg(feature = "tokio")]
    #[test]
    fn tokio_runtime_covers_registered_cleanup_after_business_returns() {
        let cleaned = Arc::new(AtomicUsize::new(0));
        let seen = cleaned.clone();
        let future = Arc::new(RustFuture::<u32>::new_tokio(
            async move {
                current_context()
                    .unwrap()
                    .defer_cleanup(async move {
                        tokio::time::sleep(std::time::Duration::from_millis(1)).await;
                        seen.fetch_add(1, Ordering::SeqCst);
                    })
                    .unwrap();
                Ok(7u32)
            },
            crate::UniFfiTag,
        ));
        let until = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            let next = observe(&future);
            while next.get().is_none() {
                assert!(
                    std::time::Instant::now() < until,
                    "Tokio cleanup did not wake the host"
                );
                std::thread::yield_now();
            }
            if next.get() == Some(&RustFuturePoll::Ready) {
                break;
            }
        }
        assert_eq!(cleaned.load(Ordering::SeqCst), 1);
        let mut status = RustCallStatus::default();
        assert_eq!(future.complete(&mut status), 7);
        assert_eq!(status.code, RustCallStatusCode::Success);
        future.free();
    }

    #[test]
    fn rust_future_free_catches_business_drop_panic_and_cancels_continuation() {
        struct PanicOnDropFuture(Arc<AtomicUsize>);
        impl Future for PanicOnDropFuture {
            type Output = Result<u32, LiftArgsError>;
            fn poll(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Self::Output> {
                Poll::Pending
            }
        }
        impl Drop for PanicOnDropFuture {
            fn drop(&mut self) {
                self.0.fetch_add(1, Ordering::SeqCst);
                panic!("business future drop failed");
            }
        }

        let dropped = Arc::new(AtomicUsize::new(0));
        let future = Arc::new(RustFuture::<u32>::new(
            PanicOnDropFuture(dropped.clone()),
            crate::UniFfiTag,
        ));
        let continuation = observe(&future);
        assert_eq!(continuation.get(), None);

        // SAFETY: Handle owns the live RustFuture<u32> created above.
        unsafe { rust_future_free::<u32>(Handle::from_arc(future)) };
        assert_eq!(dropped.load(Ordering::SeqCst), 1);
        assert_eq!(continuation.get(), Some(&RustFuturePoll::Ready));
    }

    #[test]
    fn free_and_undelivered_output_report_failing_cleanup_without_panicking() {
        use rust_runtime::{CallContext, CancellationToken, CleanupFailure};

        struct FailingCleanupGuard(Arc<AtomicUsize>);
        impl Drop for FailingCleanupGuard {
            fn drop(&mut self) {
                self.0.fetch_add(1, Ordering::SeqCst);
                if let Some(context) = current_context() {
                    context
                        .defer_cleanup(async move {
                            panic!("child cleanup failed");
                        })
                        .unwrap();
                }
            }
        }
        struct FailingCleanupOutput {
            _guard: FailingCleanupGuard,
        }
        unsafe impl LowerReturn<crate::UniFfiTag> for FailingCleanupOutput {
            type ReturnType = u32;
            fn lower_return(_value: Self) -> Result<u32, crate::RustCallError> {
                panic!("abandoned output must not be lowered")
            }
        }

        for poll_before_free in [false, true] {
            let dropped = Arc::new(AtomicUsize::new(0));
            let guard = FailingCleanupGuard(dropped.clone());
            let future = Arc::new(RustFuture::<u32>::new(
                async move { Ok(FailingCleanupOutput { _guard: guard }) },
                crate::UniFfiTag,
            ));
            if poll_before_free {
                assert_eq!(observe(&future).get(), Some(&RustFuturePoll::Ready));
            }
            let parent = CallContext::new(CancellationToken::new());
            let mut releasing = Box::pin(parent.run(async move {
                // Exercises `WrappedFuture::drop` (when polled ready) and `RustFuture::free`
                // (when unpolled) reporting `CleanupFailed` via `defer_cleanup_result`.
                future.free();
            }));
            assert_eq!(futures::executor::block_on(releasing.as_mut()), Ok(()));
            assert_eq!(dropped.load(Ordering::SeqCst), 1);
            assert!(matches!(
                futures::executor::block_on(parent.wait_cleanup()),
                Err(CleanupFailure::Reported(_))
            ));
        }
    }

    #[test]
    fn free_in_already_closed_parent_context_does_not_panic() {
        use rust_runtime::{CallContext, CancellationToken};

        struct FreeOnDrop(Option<Arc<RustFuture<u32>>>);
        impl Drop for FreeOnDrop {
            fn drop(&mut self) {
                if let Some(future) = self.0.take() {
                    future.free();
                }
            }
        }

        for poll_before_free in [false, true] {
            let (resource, gate) = guard();
            let future = Arc::new(RustFuture::<u32>::new(
                async move {
                    Ok(CleanupOutput {
                        _resource: resource,
                    })
                },
                crate::UniFfiTag,
            ));
            if poll_before_free {
                assert_eq!(observe(&future).get(), Some(&RustFuturePoll::Ready));
            }
            drop(gate);
            let parent = CallContext::new(CancellationToken::new());
            parent
                .defer_cleanup(async {
                    panic!("parent cleanup failure leaves unreturned result for Run::drop");
                })
                .unwrap();
            let mut run = parent.run(futures::future::ready(FreeOnDrop(Some(future))));
            let _ = panic::catch_unwind(panic::AssertUnwindSafe(|| {
                futures::executor::block_on(&mut run)
            }));
            // `parent` is now closed, yet `Run::drop` enters `parent`'s scope while
            // dropping the unreturned `FreeOnDrop`. This must not panic or abort.
            drop(run);
        }
    }

    #[test]
    fn poll_catches_unreturned_result_drop_panic_and_drains_new_cleanup() {
        struct DropRegistersAndPanics {
            gate: Option<futures::channel::oneshot::Receiver<()>>,
            registered: Arc<AtomicUsize>,
            cleaned: Arc<AtomicUsize>,
        }
        impl Drop for DropRegistersAndPanics {
            fn drop(&mut self) {
                let gate = self.gate.take().unwrap();
                let cleaned = self.cleaned.clone();
                if let Some(ctx) = current_context() {
                    if ctx
                        .defer_cleanup(async move {
                            let _ = gate.await;
                            cleaned.fetch_add(1, Ordering::SeqCst);
                        })
                        .is_ok()
                    {
                        self.registered.fetch_add(1, Ordering::SeqCst);
                    }
                }
                panic!("unreturned result drop panicked after cleanup panic");
            }
        }
        unsafe impl LowerReturn<crate::UniFfiTag> for DropRegistersAndPanics {
            type ReturnType = u32;
            fn lower_return(_value: Self) -> Result<u32, crate::RustCallError> {
                panic!("result must not be lowered after cleanup panic")
            }
        }

        let (release, gate) = futures::channel::oneshot::channel();
        let registered = Arc::new(AtomicUsize::new(0));
        let registered_in = registered.clone();
        let cleaned = Arc::new(AtomicUsize::new(0));
        let cleaned_in = cleaned.clone();
        let future = Arc::new(RustFuture::<u32>::new(
            async move {
                current_context()
                    .unwrap()
                    .defer_cleanup(async {
                        panic!("initial cleanup panic");
                    })
                    .unwrap();
                Ok(DropRegistersAndPanics {
                    gate: Some(gate),
                    registered: registered_in,
                    cleaned: cleaned_in,
                })
            },
            crate::UniFfiTag,
        ));
        // Poll must NOT panic even though both initial cleanup and DropRegistersAndPanics::drop panic.
        let mut slot = observe(&future);
        if registered.load(Ordering::SeqCst) == 1 {
            // Reopened context (new rust-runtime): stays Pending (never Ready) until nested cleanup finishes.
            while slot.get() == Some(&RustFuturePoll::Wake) {
                slot = observe(&future);
            }
            assert_eq!(slot.get(), None);
            assert_eq!(cleaned.load(Ordering::SeqCst), 0);
            release.send(()).unwrap();
            assert_eq!(slot.get(), Some(&RustFuturePoll::Wake));
            assert_eq!(observe(&future).get(), Some(&RustFuturePoll::Ready));
            assert_eq!(cleaned.load(Ordering::SeqCst), 1);
        } else {
            assert_eq!(slot.get(), Some(&RustFuturePoll::Ready));
            let _ = release.send(());
        }
        let mut status = RustCallStatus::default();
        let _ = future.complete(&mut status);
        assert_eq!(status.code, RustCallStatusCode::UnexpectedError);
        ManuallyDrop::into_inner(status.error_buf).destroy();
    }
}
