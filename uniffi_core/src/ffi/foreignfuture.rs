/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at http://mozilla.org/MPL/2.0/. */

//! This module defines a Rust Future that wraps an async foreign function call.
//!
//! The general idea is to create a oneshot channel, hand the sender to the foreign side, and
//! await the receiver side on the Rust side.
//!
//! The foreign side should:
//!   * Input a [ForeignFutureCallback] and a `u64` handle in their scaffolding function.
//!     This is the sender, converted to a raw pointer, and an extern "C" function that sends the result.
//!   * Call the [ForeignFutureCallback] when the async function completes with:
//!     * The `u64` handle initially passed in
//!     * The `ForeignFutureResult` struct for the call
//!   * Optionally, set the `ForeignFutureDroppedCallback` value if you want to be notified when the
//!     Future is dropped in Rust.  For languages that support it, this can be hooked up to
//!     cancelling the async task for the method.

use crate::{oneshot, LiftReturn, RustCallStatus, RustCallStatusCode, UniffiCompatibleStreamValue};
use std::{
    mem::ManuallyDrop,
    panic::{catch_unwind, AssertUnwindSafe},
};

/// Callback that's passed to a foreign async functions.
///
/// See `LiftReturn` trait for how this is implemented.
pub type ForeignFutureCallback<FfiType> =
    extern "C" fn(oneshot_handle: u64, ForeignFutureResult<FfiType>);

/// C struct that represents the result of a foreign future
#[repr(C)]
pub struct ForeignFutureResult<T> {
    // Note: for void returns, T is `()`, which isn't directly representable with C since it's a ZST.
    // Foreign code should treat that case as if there was no `return_value` field.
    return_value: T,
    call_status: RustCallStatus,
}

impl<T> ForeignFutureResult<T> {
    pub fn from_raw_parts(return_value: T, call_status: RustCallStatus) -> Self {
        Self {
            return_value,
            call_status,
        }
    }
}

/// C callback function that's called when the Rust side of a foreign future is dropped
pub type ForeignFutureDroppedCallback = extern "C" fn(data: u64);

/// C struct that represents a foreign future dropped callback.
#[repr(C)]
pub struct ForeignFutureDroppedCallbackStruct {
    pub callback_data: u64,
    pub callback: ForeignFutureDroppedCallback,
}

impl Default for ForeignFutureDroppedCallbackStruct {
    /// The default value implements a no-op callback.
    /// This will be used for languages that don't set their own callbacks.
    fn default() -> Self {
        extern "C" fn callback(_data: u64) {}
        Self {
            callback_data: 0,
            callback,
        }
    }
}

impl Drop for ForeignFutureDroppedCallbackStruct {
    fn drop(&mut self) {
        (self.callback)(self.callback_data)
    }
}

unsafe impl Send for ForeignFutureDroppedCallbackStruct {}

// The channel owns the returned FFI value until Rust consumes it. In
// particular, a late successful callback after cancellation must not leak an
// object handle or RustBuffer merely because the business receiver was dropped.
struct OwnedForeignResult<FfiType> {
    value: Option<ForeignFutureResult<FfiType>>,
    discard: fn(ForeignFutureResult<FfiType>),
}

impl<FfiType> OwnedForeignResult<FfiType> {
    fn take(mut self) -> ForeignFutureResult<FfiType> {
        self.value.take().unwrap()
    }
    #[cfg(feature = "async-runtime")]
    fn discard(mut self) {
        if let Some(value) = self.value.take() {
            // Never allow a malformed foreign callback result or panicking
            // destructor to unwind out of deferred cleanup.
            let _ = catch_unwind(AssertUnwindSafe(|| (self.discard)(value)));
        }
    }
}

impl<FfiType> Drop for OwnedForeignResult<FfiType> {
    fn drop(&mut self) {
        if let Some(value) = self.value.take() {
            // An abandoned standalone receiver may be released by the C
            // callback itself. Never unwind through that foreign boundary.
            let _ = catch_unwind(AssertUnwindSafe(|| (self.discard)(value)));
        }
    }
}

fn discard_foreign_result<T: LiftReturn<UT>, UT>(result: ForeignFutureResult<T::ReturnType>) {
    let ForeignFutureResult {
        return_value,
        call_status,
    } = result;
    match call_status.code {
        RustCallStatusCode::Success => {
            if let Err(_err) = T::try_lift_successful_return(return_value) {
                trace!("discarded callback result failed ABI lift: {_err:?}");
            }
            ManuallyDrop::into_inner(call_status.error_buf).destroy();
        }
        RustCallStatusCode::Error => {
            drop(T::lift_error(ManuallyDrop::into_inner(
                call_status.error_buf,
            )));
        }
        RustCallStatusCode::UnexpectedError | RustCallStatusCode::Cancelled => {
            ManuallyDrop::into_inner(call_status.error_buf).destroy();
        }
    }
}

struct ForeignCallGuard<FfiType: UniffiCompatibleStreamValue> {
    receiver: Option<oneshot::Receiver<OwnedForeignResult<FfiType>>>,
    dropped: Option<ForeignFutureDroppedCallbackStruct>,
}

impl<FfiType: UniffiCompatibleStreamValue> Drop for ForeignCallGuard<FfiType> {
    fn drop(&mut self) {
        // Request cancellation before waiting for the producer's original
        // completion callback, which is its acknowledgement after finally.
        drop(self.dropped.take());
        if let Some(receiver) = self.receiver.take() {
            #[cfg(feature = "async-runtime")]
            if let Some(context) = rust_runtime::current_context() {
                if context
                    .defer_cleanup(async move {
                        receiver.await.discard();
                    })
                    .is_err()
                {
                    trace!("current call closed before accepting foreign callback cleanup");
                }
            }
            #[cfg(not(feature = "async-runtime"))]
            drop(receiver);
        }
    }
}

pub async fn foreign_async_call<F, T, UT>(call_scaffolding_function: F) -> T
where
    F: FnOnce(ForeignFutureCallback<T::ReturnType>, u64, &mut ForeignFutureDroppedCallbackStruct),
    T: LiftReturn<UT>,
    T::ReturnType: UniffiCompatibleStreamValue,
{
    // Create a oneshot channel that will receive the result of the callback method
    let (sender, receiver) = oneshot::channel::<OwnedForeignResult<T::ReturnType>>();
    // Create complete callback/data from the oneshot channel
    let complete_callback = foreign_future_complete::<T, UT>;
    let complete_callback_data = sender.into_raw() as u64;
    // Create a `ForeignFutureDroppedCallback`.
    // Since this is owned by the `Future` that we're generating, when the future is dropped it
    // will be dropped to.
    // future is.
    let mut call = ForeignCallGuard {
        receiver: Some(receiver),
        dropped: Some(ForeignFutureDroppedCallbackStruct::default()),
    };
    // Call the async method
    call_scaffolding_function(
        complete_callback,
        complete_callback_data,
        call.dropped.as_mut().unwrap(),
    );
    // Await the result and use it to return a value
    let result = call.receiver.as_mut().unwrap().await;
    call.receiver = None;
    let result = result.take();
    T::lift_foreign_return(result.return_value, result.call_status)
}

pub extern "C" fn foreign_future_complete<T: LiftReturn<UT>, UT>(
    oneshot_handle: u64,
    result: ForeignFutureResult<T::ReturnType>,
) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        let channel = unsafe { oneshot::Sender::from_raw(oneshot_handle as *mut ()) };
        channel.send(OwnedForeignResult {
            value: Some(result),
            discard: discard_foreign_result::<T, UT>,
        });
    }));
}

#[cfg(test)]
mod test {
    use super::*;
    use crate::{Lower, RustBuffer};
    use once_cell::sync::OnceCell;
    use std::{
        future::Future,
        pin::Pin,
        sync::{
            atomic::{AtomicU32, Ordering},
            Arc,
        },
        task::{Context, Poll, Wake},
    };

    struct MockForeignFuture {
        freed: Arc<AtomicU32>,
        callback_info: Arc<OnceCell<(ForeignFutureCallback<RustBuffer>, u64)>>,
        rust_future: Option<Pin<Box<dyn Future<Output = String>>>>,
    }

    impl MockForeignFuture {
        fn new() -> Self {
            let callback_info = Arc::new(OnceCell::new());
            let future_dropped_call_count = Arc::new(AtomicU32::new(0));

            let rust_future: Pin<Box<dyn Future<Output = String>>> = {
                let callback_info = callback_info.clone();
                let future_dropped_call_count = future_dropped_call_count.clone();
                Box::pin(foreign_async_call::<_, String, crate::UniFfiTag>(
                    move |callback, data, out_dropped_callback| {
                        callback_info.set((callback, data)).unwrap();
                        *out_dropped_callback = ForeignFutureDroppedCallbackStruct {
                            callback_data: Arc::into_raw(future_dropped_call_count) as *mut ()
                                as u64,
                            callback: Self::future_drapped_callback,
                        };
                    },
                ))
            };
            let rust_future = Some(rust_future);
            let mut mock_foreign_future = Self {
                freed: future_dropped_call_count,
                callback_info,
                rust_future,
            };
            // Poll the future once, to start it up.   This ensures that `callback_info` is set.
            let _ = mock_foreign_future.poll();
            mock_foreign_future
        }

        fn poll(&mut self) -> Poll<String> {
            let waker = Arc::new(NoopWaker).into();
            let mut context = Context::from_waker(&waker);
            self.rust_future
                .as_mut()
                .unwrap()
                .as_mut()
                .poll(&mut context)
        }

        fn complete_success(&self, value: String) {
            let (callback, data) = self.callback_info.get().unwrap();
            callback(
                *data,
                ForeignFutureResult {
                    return_value: <String as Lower<crate::UniFfiTag>>::lower(value),
                    call_status: RustCallStatus::default(),
                },
            );
        }

        fn complete_error(&self, error_message: String) {
            let (callback, data) = self.callback_info.get().unwrap();
            callback(
                *data,
                ForeignFutureResult {
                    return_value: RustBuffer::default(),
                    call_status: RustCallStatus::error(error_message),
                },
            );
        }

        fn drop_future(&mut self) {
            self.rust_future = None
        }

        fn free_count(&self) -> u32 {
            self.freed.load(Ordering::Relaxed)
        }

        extern "C" fn future_drapped_callback(handle: u64) {
            let flag = unsafe { Arc::from_raw(handle as *mut AtomicU32) };
            flag.fetch_add(1, Ordering::Relaxed);
        }
    }

    struct NoopWaker;

    impl Wake for NoopWaker {
        fn wake(self: Arc<Self>) {}
    }

    #[test]
    fn test_foreign_future() {
        let mut mock_foreign_future = MockForeignFuture::new();
        assert_eq!(mock_foreign_future.poll(), Poll::Pending);
        mock_foreign_future.complete_success("It worked!".to_owned());
        assert_eq!(
            mock_foreign_future.poll(),
            Poll::Ready("It worked!".to_owned())
        );
        // Since the future is complete, it should free the foreign future
        assert_eq!(mock_foreign_future.free_count(), 1);
    }

    #[test]
    #[should_panic]
    fn test_foreign_future_error() {
        let mut mock_foreign_future = MockForeignFuture::new();
        assert_eq!(mock_foreign_future.poll(), Poll::Pending);
        mock_foreign_future.complete_error("It Failed!".to_owned());
        let _ = mock_foreign_future.poll();
    }

    #[test]
    fn test_drop_after_complete() {
        let mut mock_foreign_future = MockForeignFuture::new();
        mock_foreign_future.complete_success("It worked!".to_owned());
        assert_eq!(mock_foreign_future.free_count(), 0);
        assert_eq!(
            mock_foreign_future.poll(),
            Poll::Ready("It worked!".to_owned())
        );
        // Dropping the future after it's complete should not panic, and not cause a double-free
        mock_foreign_future.drop_future();
        assert_eq!(mock_foreign_future.free_count(), 1);
    }

    #[test]
    fn test_drop_before_complete() {
        let mut mock_foreign_future = MockForeignFuture::new();
        mock_foreign_future.complete_success("It worked!".to_owned());
        // Dropping the future before it's complete should cancel the future
        assert_eq!(mock_foreign_future.free_count(), 0);
        mock_foreign_future.drop_future();
        assert_eq!(mock_foreign_future.free_count(), 1);
    }

    #[cfg(feature = "async-runtime")]
    #[test]
    fn cancelled_call_waits_for_foreign_completion_acknowledgement() {
        use rust_runtime::{CallContext, CancellationToken, Cancelled};
        let mut host = MockForeignFuture::new();
        let context = CallContext::new(CancellationToken::new());
        let mut call = Box::pin(context.run(host.rust_future.take().unwrap()));
        let waker = Arc::new(NoopWaker).into();
        let mut cx = Context::from_waker(&waker);
        assert!(call.as_mut().poll(&mut cx).is_pending());
        context.cancel();
        assert!(call.as_mut().poll(&mut cx).is_pending());
        assert_eq!(host.free_count(), 1, "Drop requests host cancellation");
        assert!(
            call.as_mut().poll(&mut cx).is_pending(),
            "request is not an acknowledgement"
        );
        host.complete_error("cancelled after host finally".into());
        assert_eq!(call.as_mut().poll(&mut cx), Poll::Ready(Err(Cancelled)));
        assert_eq!(host.free_count(), 1);
        assert_eq!(futures::executor::block_on(context.wait_closed()), Ok(()));
    }

    #[cfg(feature = "async-runtime")]
    #[test]
    fn cancelled_call_discards_late_success_after_host_acknowledgement() {
        use rust_runtime::{CallContext, CancellationToken, Cancelled};
        let mut host = MockForeignFuture::new();
        let context = CallContext::new(CancellationToken::new());
        let mut call = Box::pin(context.run(host.rust_future.take().unwrap()));
        let waker = Arc::new(NoopWaker).into();
        let mut cx = Context::from_waker(&waker);
        assert!(call.as_mut().poll(&mut cx).is_pending());
        context.cancel();
        assert!(call.as_mut().poll(&mut cx).is_pending());
        host.complete_success("owned late output".into());
        assert_eq!(call.as_mut().poll(&mut cx), Poll::Ready(Err(Cancelled)));
        assert_eq!(host.free_count(), 1);
    }

    #[cfg(feature = "async-runtime")]
    #[test]
    fn deferred_discard_catches_invalid_lift_and_panicking_drop() {
        use rust_runtime::{CallContext, CancellationToken, Cancelled};

        // 1. Invalid UTF-8 in a late Success payload fails try_lift_successful_return;
        // discard must not panic and must still release error_buf.
        let mut host = MockForeignFuture::new();
        let context = CallContext::new(CancellationToken::new());
        let mut call = Box::pin(context.run(host.rust_future.take().unwrap()));
        let waker = Arc::new(NoopWaker).into();
        let mut cx = Context::from_waker(&waker);
        assert!(call.as_mut().poll(&mut cx).is_pending());
        context.cancel();
        assert!(call.as_mut().poll(&mut cx).is_pending());
        let (callback, data) = *host.callback_info.get().unwrap();
        callback(
            data,
            ForeignFutureResult {
                // Length prefix 2 followed by invalid UTF-8 bytes.
                return_value: RustBuffer::from_vec(vec![0, 0, 0, 2, 0xff, 0xfe]),
                call_status: RustCallStatus::default(),
            },
        );
        assert_eq!(call.as_mut().poll(&mut cx), Poll::Ready(Err(Cancelled)));
        assert_eq!(futures::executor::block_on(context.wait_closed()), Ok(()));

        // 2. A panicking destructor inside deferred discard must be caught by catch_unwind.
        #[derive(Debug, PartialEq)]
        struct PanicOnDrop;
        impl Drop for PanicOnDrop {
            fn drop(&mut self) {
                panic!("discarded foreign value drop failed");
            }
        }
        unsafe impl LiftReturn<crate::UniFfiTag> for PanicOnDrop {
            type ReturnType = u32;
            fn lift_foreign_return(_: u32, _: RustCallStatus) -> Self {
                PanicOnDrop
            }
            fn try_lift_successful_return(_: u32) -> crate::Result<Self> {
                Ok(PanicOnDrop)
            }
        }

        let callback_info = Arc::new(OnceCell::new());
        let info = callback_info.clone();
        let future =
            foreign_async_call::<_, PanicOnDrop, crate::UniFfiTag>(move |cb, cb_data, _| {
                info.set((cb, cb_data)).unwrap();
            });
        let context = CallContext::new(CancellationToken::new());
        let mut call = Box::pin(context.run(future));
        assert!(call.as_mut().poll(&mut cx).is_pending());
        context.cancel();
        assert!(call.as_mut().poll(&mut cx).is_pending());
        let (cb, cb_data) = *callback_info.get().unwrap();
        cb(
            cb_data,
            ForeignFutureResult {
                return_value: 1,
                call_status: RustCallStatus::default(),
            },
        );
        assert_eq!(call.as_mut().poll(&mut cx), Poll::Ready(Err(Cancelled)));
        assert_eq!(futures::executor::block_on(context.wait_closed()), Ok(()));
    }

    #[cfg(feature = "async-runtime")]
    #[test]
    fn foreign_call_guard_drop_in_closed_context_does_not_panic() {
        use rust_runtime::{CallContext, CancellationToken};

        let host = MockForeignFuture::new();
        let parent = CallContext::new(CancellationToken::new());
        parent
            .defer_cleanup(async {
                panic!("parent cleanup failure leaves unreturned guard for Run::drop");
            })
            .unwrap();
        let mut run = parent.run(futures::future::ready(host));
        let _ = catch_unwind(AssertUnwindSafe(|| futures::executor::block_on(&mut run)));
        // `parent` is already closed while `Run::drop` enters `parent` to drop `host`
        // (and its pending `ForeignCallGuard`). Must not panic or abort.
        drop(run);
    }
}
