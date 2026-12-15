# Async/Future support

UniFFI exposes Rust `Future`/`async fn` as Swift async functions, Kotlin suspend
functions, and JavaScript/ArkTS promises. The unified runtime in this fork also
connects streams, cancellation, explicit cleanup, and local objects across these
bindings. Existing Python asyncio and Ruby thread-based async support is described
below; the new unified runtime integration for Python and Ruby is deferred.

Check out the [examples](https://github.com/mozilla/uniffi-rs/tree/main/examples/futures) or the more terse and thorough [fixtures](https://github.com/mozilla/uniffi-rs/tree/main/fixtures/futures).

We've also [documentation on the internals of how this works](internals/async-overview.md).

## Shared Rust async runtime

This fork uses the `rust-runtime` crate for task spawning, local
executors, cancellation contexts, timers and local stream ownership.
`uniffi/async-runtime` connects the FFI call and stream drivers to that crate.
It is enabled by default and by `macro-scaffolding`. Backends with their own
scaffolding must enable it too, as the Kotlin JNI runtime does. The lower-level
`uniffi_core` crate can still be built without this integration.

Cargo fetches the runtime from the Git revision pinned in this fork's root
`Cargo.toml`. Applications that use only UniFFI need no additional dependency.
If you call `rust_runtime` directly, copy the `rust-runtime` entry from
`[workspace.dependencies]` at your UniFFI revision into your own manifest.
Keep both `git` and the full `rev` identical. Each separate Cargo source has
its own thread-local storage for `rust_runtime::current_context()`, even when
the source files contain identical code.

Run this command from your application to check the resolved dependency tree.
Both application code and `uniffi_core` should use a single runtime package.

```sh
cargo tree -i rust-runtime
```

Free functions and inherent methods keep their original Rust signatures. The
exported result is obtained from one `async fn` or one explicitly returned Future:

```rust
use rust_runtime::{BoxFuture, BoxStream};

#[uniffi::export]
pub fn next_value(value: u32) -> BoxFuture<'static, u32> {
    Box::pin(async move { value + 1 })
}

#[uniffi::export]
pub fn optional_values() -> BoxStream<'static, Option<u32>> {
    Box::pin(uniffi::deps::futures_util::stream::iter([None, Some(7)]))
}
```

Supported declarations include `impl Future<Output = T>`,
`Pin<Box<dyn Future<Output = T> + ...>>`, `BoxFuture` and `LocalBoxFuture`;
streams accept the corresponding `impl Stream`, pinned boxed stream,
`BoxStream`, `LocalBoxStream` and `UniFfiStream<T, E>` forms. The classifier
recognizes these common names; it does not resolve arbitrary user-defined aliases.
The selected execution boundary must satisfy the actual Rust bounds. Native
shared execution requires `Send`, but never requires the Future to be `Sync`.

`rust_runtime::BoxFuture` and `BoxStream` include `Send` on native
platforms and omit it on WASM. Use `SendOutsideWasm` and `SyncOutsideWasm` for
portable native-only bounds. WASM tasks and streams remain in their Window or
Dedicated Worker instance; these markers do not transfer a JS value between
realms or create a worker pool.

Use `CallContext::default()` for an independent call. It creates a cancellation
token on demand. Use `CallContext::new(token)` to share an existing cancellation
signal. For Rust calls managed by `CallContext::run`, `Run<F>` stores its business
Future in place and implements `Unpin` when `F` does. Ordinary `.await` needs
no additional boxing. If you poll a call manually, pin it first and retain that
pin for subsequent polls. End the owning scope, or use an owning
`Pin<Box<Run<_>>>`, when you need to drop the call at an explicit point;
dropping a `Pin<&mut Run<_>>` reference alone does not destroy the call.

### Submitting tasks and observing cleanup

Use `rust_runtime::spawn` directly in a synchronous callback or destructor.
It borrows the current Tokio runtime, which its owner must keep driving. On
a foreign thread without Tokio it enters a shared, lazily started runtime.
With the `tokio` feature this is the same runtime used by generated Tokio calls.
Use `rust_runtime::enter_runtime(|| ...)` when a synchronous library constructor needs a
Tokio context. The scope ends when the closure returns. On WASM it executes
inline and `spawn` submits work to the current JavaScript event loop.
For a borrowed future, `rust_runtime::with_runtime(future).await` enters
Tokio for polling and destruction on native targets without spawning a task.
On WASM the future runs directly in the current instance.

`token.drop_guard()` requests cancellation on drop. Calling `guard.disarm()`
returns the token without cancelling it. Neither operation waits for cleanup.

For a release that can fail, register a future returning `Result<(), E>` with
`CallContext::defer_cleanup_result`. The first reported error remains available
through `wait_cleanup()` after all releases finish. Reports require a `Send + Sync`
error on every target. The WASM cleanup future may still capture local state
such as `Rc`. A cleanup panic takes
precedence on targets that support unwinding. `wait_closed()` waits for the
drain and checks for panics. It ignores errors reported by
`defer_cleanup_result`. Use `wait_cleanup()` when the caller needs those errors.

`TaskHandle::wait()` consumes the handle and returns the ordinary task result.
Use `wait_outcome()` for the task result and the separate cleanup result. For
cloneable outputs, `handle.shared()` gives read-only observers of that same
outcome. Each observer can call `wait()` repeatedly or check `completed()`.
Dropping a wait or the last observer leaves the task running. Retain the
handle's cancellation token before sharing if the owner needs to cancel it.
For cooperative shutdown, give the worker a separate stop token it can
observe at its own shutdown boundary.

### Streams and factories

Stream arguments use `UniFfiInputStream<T, E>` for host-produced input on
functions, object methods and callbacks. The `impl` and boxed forms above
describe returned streams; an arbitrary Rust stream argument is not a host
producer handle. Use `std::convert::Infallible` as `E` when an input or
`UniFfiStream` has no business item error.

A stream item can be either `T` or `Result<T, E>`. An `Option<T>` item remains
an item: `None` is distinct from the end of the stream. The first business error
ends the subscription. `Result<Stream, FactoryError>` and an async factory retain
a separate factory error, independently of the stream's item error.
`Result<T, Infallible>` values, factories and stream items keep their original
Rust types while exposing only successful values to the host. An object method
can move its input producer into a returned stream; that subscription then
keeps the producer alive until it ends or closes.

Use one consumption loop per subscription, with at most one pending `next()`.
Creating a stream does not start polling it. There is no prefetch or unbounded
bridge queue. Explicit cancellation that interrupts a pending pull reports
framework cancellation. To stop a subscription and wait for producer destruction
and registered cleanup, use the operation for your binding.

| Binding | Wait for stream cleanup | Early exit |
| --- | --- | --- |
| Swift | `try await values.close()` | Use `values.use { … }` to await cleanup on early exit. Iterator destruction only requests cancellation. |
| Kotlin JNA and JNI | `values.close()` | Collection awaits cleanup. Use `values.use { it.first() }` to check the close result on early exit. |
| JavaScript / TypeScript | `await values.cancel()` | Breaking out of `for await` awaits cleanup. |
| ArkTS | `await values.cancel()` | Use `finally` around manual pulls. |

The exported call, the host wrapper, the Rust producer body, and each producer
poll are separate events. In `fixtures/output-streams`, Swift/JNA synchronous
calls enter the factory immediately (starts=1, polls=0); the JS synchronous
wrapper defers the call until its first pull (starts=0, polls=0). An awaited
asynchronous factory can already have run its body without polling any items.
This does not promise that SDK business objects
or state are initialized lazily. UniFFI delivers the producer's actual items,
Done, and Error; it does not insert a Ready event or an initial snapshot.

### Subscriptions and resource ownership

Close subscriptions you own before releasing resources they depend on, unless
the SDK specifies a different order. Releasing an ordinary object reference
does not guarantee its streams will end. For example, the output-stream
fixture copies a probe ID into the stream, so it can outlive the object.
Swift uses ARC for ordinary references. For deterministic release in Kotlin
use `owner.destroy()`, or in JavaScript use `releaseReference(owner)` from
`platform.js`.

For a resource configured with `close_methods = { Client = "close" }` under
`[bindings.lifecycle]`, use `try await client.close()` in Swift, `client.close()`
in Kotlin or `await client.close()` in JavaScript and ArkTS. This operation
releases the wrapper's Rust reference even if cleanup fails. No separate
reference release is needed. A method name alone does not establish this
contract. See the [Swift](swift/overview.md), [Kotlin](kotlin/lifetimes.md)
and [JavaScript](javascript/contract.md) lifetime guides.

### Local objects

Create thread-affine state on a `rust_runtime::LocalExecutor` and return its
`Arc<rust_runtime::LocalObject<T>>` proxy to the binding. Keep the owner alive
until all local objects and their streams have closed. Calls can interleave at
await points. Use an actor when a handler must hold exclusive state across awaits.

For bindings, mark the body with `#[uniffi(local)]` on a derived Object and
its methods with `#[uniffi::export(local)]`. Methods become asynchronous owner
calls, including methods whose Rust body is synchronous. The generated `close`
method waits for cleanup. A local method can construct and return a `!Send`
stream; its body stays on the owner while the subscription proxy travels.
`#[uniffi::export(local)] impl BusinessTrait for Body` exports those methods on
the local Object and preserves the ordinary Rust business trait.

A shared exported trait is a different boundary: its opaque Future/Stream
returns are boxed for dynamic dispatch, preserving `Output`, `Item`, factory
errors and explicit bounds. Use `#[uniffi::export(rust, foreign)]` for host
implementations. Host Future/Stream implementations cannot promise `Sync`;
on WASM they also cannot promise an explicit `Send` bound. These declarations
produce a diagnostic at the bound instead of weakening it. Portable boxed
aliases and `SendOutsideWasm` avoid an unintended WASM `Send` requirement.

Borrowed output values, generic exported data/functions, nested Future returns
and Future/Stream values inside records or containers are rejected at the
unsupported declaration. Await a nested Future in Rust and export its value.
Streams are passed through their dedicated subscription API, not serialized as
data fields.

### Actors

Keep `rust_runtime::actor::ActorRef` and `ActorOwner` in the Rust service.
Export methods that await a request and return ordinary records, results or
streams. Actor addresses stay private to Rust. A cancelled FFI call requests
cancellation of its pending actor request. Running handlers must observe their
`ActorContext` cancellation token and restore their invariants before returning.

## Calling the same Rust API from each binding

These two exports use the signatures of the unified async fixture. The snippets
assume that this Rust library has been generated for the selected backend and
its module or namespace has been imported. Put the Swift, Kotlin and ArkTS
statements inside an async/throwing or suspend function as appropriate.

```rust
#[uniffi::export]
pub async fn ready(value: u32) -> u32 { value }

#[uniffi::export]
pub fn canonical_infallible() -> uniffi::UniFfiStream<u32, std::convert::Infallible> {
    Box::pin(uniffi::deps::futures_util::stream::iter([Ok(71), Ok(72)]))
}
```

Cancelling a ready call is a race: a value already committed by Rust can still
be returned. Await the call to observe its terminal result and cleanup; a cancel
request alone is not a release acknowledgement.

### Swift

```swift
let call = Task { try await ready(value: 7) }
call.cancel()
do { print(try await call.value) } catch { print(error) }

let first = try await canonicalInfallible().use { values in
    try await values.first { @Sendable _ in true }
}
if let first { print(first) }

// Each call creates a new subscription.
try await canonicalInfallible().use { values in
    for try await value in values {
        print(value)
        break
    }
}
```

`UniFfiStream` is a single-use `AsyncSequence`. The `use` body inherits the
caller's actor isolation. It can return early, skip iteration or throw. Before
leaving the scope, `use` awaits producer cleanup even if the task was cancelled.
It returns the body's value on success and throws a cleanup error if close
fails. If both fail, the body error wins. Keep the stream and call
`try await values.close()` again to inspect the shared cleanup result.

Outside `use`, a bare `break` only requests cancellation. Await `values.close()`
to join the pending pull and cleanup. A second iterator is rejected on its
first `next()`. Iterator copies share one subscription and cannot overlap pulls.

### Kotlin JNA and JNI

```kotlin
// Import the generated functions and kotlinx.coroutines / flow helpers.
// For JNI also import uniffi.use.
coroutineScope {
    val call = launch { println(ready(7u)) }
    call.cancelAndJoin()
}
val first = canonicalInfallible().use { it.first() }
println(first)
```

Both backends expose suspend calls and Flow consumption. JNA returns
`UniFfiStream<UInt>`, which implements `Flow` and has a suspend `close` member.
JNI declares `Flow<UInt>`. Each subscription allows one collection. Collection
awaits cleanup on completion, failure or interruption, including `take(1)`.
Cancelling the calling Job requests Rust cancellation, and its join waits for
registered cleanup.

Call `use` on the original subscription, before applying any operators. It
checks the close result after an early `first()` or `take(1)`, and closes even
if the body skips collection. If the body and cleanup both fail, the body
exception carries the cleanup error in `suppressed`. Outside a scope, close
uncollected streams explicitly with `values.close()`.

Use `values.use { it.collect { … } }` when a collector can throw its own
`CancellationException` or use a nested `withTimeout`. The scope preserves the
original exception and suppresses any cleanup failure once. If `first()` or
`take(1)` returns normally, the scope reports a failed close on exit.

Without `use`, the upstream flow cannot tell a collector's cancellation
exception from an operator stopping collection while the Job remains active.
In this case a failed close takes priority so that even a bare `first()` or
`take(1)` reports the failure. Cancellation of the collecting Job itself
stays primary with or without `use`.

For JNI, import `uniffi.use` and `uniffi.close` as needed. These extensions
require the original generated flow. Apply `map` and other operators inside
`use`. Both backends close in `NonCancellable`, so a cancelled coroutine can
still wait for cleanup. Repeated calls share the outcome, including failure.

For JNA, ordinary Rust object public interfaces also retain `UniFfiStream` for
both synchronous and suspend stream-returning methods. For example, the
`fixtures/output-streams` generated API supports this without a cast:

```kotlin
val owner = StreamOwner("example")
try {
    val api: StreamOwnerInterface = owner
    println(api.values(3u).use { it.first() })
} finally {
    owner.destroy()
}
```

Host callback interfaces and foreign-implementable traits still accept
application-produced `Flow` return values. Applications do not need to
construct a native stream handle.

The JNI cancellation bridge uses `kotlinx.coroutines`' internal cancelling-handler
API, with the opt-in contained in the generated runtime. It is validated with
coroutines 1.6.4 and the Android integration's 1.10.2. Dependency upgrades need the
JNI cancellation and cleanup regression checks; internal API stability is not
guaranteed across versions.

### JavaScript / TypeScript

```ts
import { unified_async_fixture as api } from "./generated/node/index.js";

const controller = new AbortController();
const call = api.ready(7, { signal: controller.signal });
controller.abort();
try { console.log(await call); } catch (error) { console.error(error); }

const values = api.canonicalInfallible();
for await (const value of values) { console.log(value); break; }
```

Use the selected platform entrypoint; Browser initialization and Electron's
renderer bridge are described in the [JavaScript contract](javascript/contract.md).
`CallOptions` is the final argument of an asynchronous call, not an argument to
`stream.next()`. On `break`, `for await` calls and awaits the iterator's
`return()`, which awaits the same idempotent cancellation as `values.cancel()`.
For manual pulls, use `await values.cancel()`. The public `UniFfiStream<T>`
type exposes `next()`, `cancel()` and `[Symbol.asyncIterator]()`. Its iterator
type declares `return` as optional. The generated runtime supplies `return()`
and returns the stream itself as the iterator. It does not implement `throw()`.

All iterators share one cursor. Overlapping pulls reject with
`error.errorName === "UniffiStreamConcurrentNext"`. A second traversal after
Done or Error is empty. When cancelling a pending `next()`, observe its
rejection as well as awaiting `cancel()`. An interrupted pull reports
`UniffiCancelled`. Normal shutdown of a configured owner ends its owned
streams with `done: true` after cleanup.

### ArkTS / Harmony

```typescript
import { unified_async_fixture as api } from "./generated/Index";
import { ArkItemStep, ArkErrorStep, CallController } from "./generated/platform";

const controller = new CallController();
const call = api.ready(7, { signal: controller.signal });
controller.abort();
try { console.info(`${await call}`); } catch (error) { console.error(`${error}`); }

const values = api.canonicalInfallible();
try {
  const step = await values.next();
  if (step.kind === "item") console.info(`${(step as ArkItemStep<number>).value}`);
  else if (step.kind === "error") throw (step as ArkErrorStep).error;
} finally {
  await values.cancel();
}
```

Place these statements in an async function. ArkTS uses the generated
`CallController`/`CallSignal` and tagged `item`/`done`/`error` pull results, not a
DOM AbortController or ECMAScript async-iterator syntax. `cancel()` waits for
closure. All four bindings preserve optional items separately from end of stream.

## Existing async example

This is a short "async sleep()" example:
```Rust
use std::time::Duration;
use async_std::future::{timeout, pending};

/// Async function that says something after a certain time.
#[uniffi::export]
pub async fn say_after(ms: u64, who: String) -> String {
    let never = pending::<()>();
    timeout(Duration::from_millis(ms), never).await.unwrap_err();
    format!("Hello, {who}!")
}
```

This can be called by the following Python code:
```python
import asyncio
from uniffi_example_futures import *

async def main():
    print(await say_after(20, 'Alice'))

if __name__ == '__main__':
    asyncio.run(main())
```

Async functions can also be defined in UDL:
```idl
namespace example {
    [Async]
    string say_after(u64 ms, string who);
}
```

This code uses `asyncio` to drive the future to completion, while our exposed function is used with `await`.

In Rust `Future` terminology this means the foreign bindings supply the "executor" - think event-loop, or async runtime. In this example it's `asyncio`. There's no requirement for a Rust event loop.

This fork also exposes an optional Cargo feature named
`default-async-runtime-tokio`. When enabled on the `uniffi` crate, plain
`#[uniffi::export]` on async functions, methods, and constructors defaults to
Tokio on non-`wasm32` targets when `async_runtime` is omitted. `wasm32`
continues to use the no-runtime path.

There are [some great API docs](https://docs.rs/uniffi_core/latest/uniffi_core/ffi/rustfuture/index.html) on the implementation that are well worth a read.

## Exporting async trait methods

UniFFI is compatible with the [async-trait](https://crates.io/crates/async-trait) crate and this can
be used to export trait interfaces over the FFI.

When using UDL, wrap your trait with the `#[async_trait]` attribute.  In the UDL, annotate all async
methods with `[Async]`:

```idl
[Trait]
interface SayAfterTrait {
    [Async]
    string say_after(u16 ms, string who);
};
```

When using proc-macros, make sure to put `#[uniffi::export]` outside the `#[async_trait]` attribute:

```rust
#[uniffi::export]
#[async_trait::async_trait]
pub trait SayAfterTrait: Send + Sync {
    async fn say_after(&self, ms: u16, who: String) -> String;
}
```

## Combining Rust and foreign async code

Traits with callback interface support that export async methods can be combined with async Rust code.
See the [async-api-client example](https://github.com/mozilla/uniffi-rs/tree/main/examples/async-api-client) for an example of this.

### Python: `uniffi_set_default_event_loop()`

Python bindings export a function named `uniffi_set_default_event_loop()` which handles a corner case when
integrating async Rust and Python code. `uniffi_set_default_event_loop()` is needed when Python async
functions run outside of the eventloop, for example:

* Rust code is executing outside of the eventloop.  Some examples:
    * Rust code spawned its own thread
    * Python scheduled the Rust code using `EventLoop.run_in_executor`
* The Rust code calls a Python async callback method, using something like `pollster` to block
  on the async call.

In this case, we need an event loop to run the Python async function, but there's no eventloop set for the thread.
Use `uniffi_set_default_event_loop()` to handle this case.
It should be called before the Rust code makes the async call and passed an eventloop to use.

Note that `uniffi_set_default_event_loop` cannot be glob-imported because it's not part of the library's `__all__`.

### Ruby: thread-based async

Unlike Python and Swift, Ruby has no native async/await. When Rust calls an async Ruby callback
method, UniFFI spawns a new OS thread for each invocation. There is no event loop requirement,
though a Fiber scheduler is supported for the Ruby -> Rust polling direction.

## Cancelling async code

The shared runtime distinguishes cancellation from a business `Result` error.
`CancellationToken::cancel()` requests cancellation. A `CallContext` waits for
the business Future to be dropped and for cleanup explicitly registered with
`defer_cleanup`; `defer_local_cleanup` retains a `!Send` cleanup future on its
owner. Ordinary Rust `Drop` implementations cannot await work automatically.
A result committed before cancellation is preserved, including while its
registered cleanup is still pending. Side effects that have already happened
are not rolled back.

JavaScript asynchronous calls accept a final `{ signal: AbortSignal }` option.
Their promises settle after Rust and bridge cleanup is confirmed. Cancelling a
subscription stops that subscription, rather than an independently owned
account or background task. To shut down the shared JavaScript session,
use `await close()` imported from the generated `platform.js`. It rejects
new work and waits for active calls, callbacks and stream cleanup.

Native language cancellation integration is documented with each binding.
A plain Rust task handle detaches on Drop; use `TaskHandle::cancel_and_wait()`
when you own its lifetime. Local object calls and registered foreign calls use the
stronger cancellation-and-cleanup boundary described above.
