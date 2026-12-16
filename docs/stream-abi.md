# Native Stream ABI

Rust returns an **output** stream to a caller. A foreign caller supplies an
**input** stream to Rust. For a first integration, see the
[subscription guide](manual/src/futures.md#subscriptions-and-resource-ownership).

## Supported Rust output shape

Export a free function or an object method. The
[output-stream fixture](../fixtures/output-streams/src/lib.rs) defines both
`counting_stream` and `StreamOwner.values`. Each call creates an independent
subscription. Subscribe twice when two screens need to observe the same owner.

`UniFfiStream<T, E>` is the preferred spelling for downstream code:

- native targets use `Pin<Box<dyn Stream<Item = Result<T, E>> + Send + 'static>>`;
- `wasm32` with `wasm-unstable-single-threaded` uses
  `Pin<Box<dyn Stream<Item = Result<T, E>> + 'static>>`.

The explicit native `Pin<Box<dyn Stream<...>>>` form remains supported on
native targets with `Send + 'static`. Items and errors must be UniFFI-supported
types. Use `Result<T, E>` for typed item failures. The declaration
[fixtures](../bindgen-tests/javascript/tests/support/unified_async/declarations.rs)
also show `impl Stream<Item = T>` for an infallible producer. Keep the stream
`'static`. Constructors return objects.

## Strict native output ABI

For a stream-returning free function `foo`, generated scaffolding exports a
factory and three subscription operations. In schematic form they are

```text
foo(args..., call_status) -> StreamHandle
foo_stream_next(handle) -> RustFuture<UniFfiStreamStep<Item, Error>>
foo_stream_cancel(handle) -> void
foo_stream_close(handle) -> RustFuture<()>
```

`UniFfiStreamStep` is a strict tagged union:

```text
Item(T) | Done | Error(E)
```

The RustBuffer encoding fixes those tags to byte `1` for `Item`, byte `2` for
`Done`, and byte `3` for `Error`. `Done` has no payload, `Item` carries exactly
one encoded item, and `Error` carries the typed declared error. Unknown tags,
extra `Done` payloads, and malformed steps are rejected. A concurrent
low-level pull is a misuse error; it is not a second consumer.

When a terminal pull joins failed subscription cleanup, the C ABI returns
`CALL_ERROR` with an empty error buffer. Business errors still arrive as a
successful call carrying `Step.Error`. JNI reports the cleanup failure through
the typed completion callback. The subscription keeps this failure for later
`close()` calls even after Rust removes the handle from its registry.

Completion is never represented by a nullable item. In particular,
`UniFfiStream<Option<T>, E>` distinguishes `Item(None)` from `Done`. There is
no nullable-EOF decoder or alternate step alias.

This is a breaking native output ABI change. Regenerate every binding together
with the Rust library; mixed old and new generated bindings are unsupported.

## Output-stream lifecycle

Each subscription has one consumer and at most one outstanding pull. The
bridge polls the Rust stream only on demand. Running a factory and polling its
producer are different events. A successful async factory can return a live
subscription before any items have been requested.

| Consumer | Synchronous output factory | Wait for cleanup |
| --- | --- | --- |
| Swift | Acquires the Rust handle on the call | `try await stream.close()` or `try await stream.use { … }` |
| Kotlin | Acquires the Rust handle on the call | `stream.close()` or `stream.use { it.first() }` |
| Web and Electron | Starts on the first pull | `await stream.cancel()` or exit a `for await` loop |
| HarmonyOS | Starts on the first pull | `await stream.cancel()` in `finally` |

Initialize the browser package before calling a synchronous factory. Deferring
a native call to the first pull also defers errors from that call. Always handle
both factory and item failures. A consumer can observe a cleanup failure on a
terminal pull and again when it joins the same close operation.

Closing one subscription leaves siblings alive. Close a shared client only
when its owner is done with all consumers. If an SDK publishes a final frame
during shutdown, keep reading through that frame as its contract requires.

The native cancel operation requests cancellation. The close future joins
producer destruction and registered cleanup. Interrupting a pending pull can
surface binding cancellation. Consumers should handle cancellation separately
from normal completion. A late item cannot reopen a terminal stream.

## Generated output APIs

### JavaScript

The public output type is:

```ts
export interface UniFfiStream<T> extends AsyncIterable<T> {
  next(): Promise<IteratorResult<T>>;
  cancel(): Promise<void>;
}
```

Choose direct pulls or one `for await` loop. The iterator supplies `return()`
for early loop exit and the stream supplies `cancel()` for explicit teardown.
Await cleanup even after the last item you need. Rust item errors reject with
the generated error. A malformed step fails protocol validation.

Wasm, N-API, and Electron adapters all normalize the same strict tagged step
and typed-error contract. Their internal backend ABI is JavaScript runtime ABI
v2; it is not a public application API.

### Swift

Output functions return `UniFfiStream<Element>`, a single-use `AsyncSequence`.
Each `Iterator.next()` requests one item. An item error throws and `Done` ends
the sequence. An optional element can itself be `nil`.

Cancelling a pending stream `next()` cancels both the Rust future and stream
handle through the Rust cancellation path. Ordinary generated async calls use
the same task-cancellation integration and surface Rust cancellation as
`CancellationError` only after cleanup acknowledgement. The generated stream is
`Sendable` when its element is `Sendable`. A bare loop `break` releases its iterator
and requests cancellation, but cannot await it. Use `try await stream.use { … }`
or `try await stream.close()` to confirm cleanup before proceeding. Repeated and
concurrent closes join the same result, independently of the cancellation
state of an individual waiter. A failing scope preserves its body error.

### Kotlin

JNA output functions return `UniFfiStream<T> : Flow<T>`. JNI declares `Flow<T>`
and supplies `uniffi.use` and `uniffi.close` for the original Rust subscription.
Both allow a single collection and await the once-only native close in
`NonCancellable` on completion, failure, early `take` and coroutine cancellation.
`stream.use { it.first() }` also checks the close result on early exit. When
both the body and cleanup fail, the cleanup error is suppressed on the body
exception. An explicit `stream.close()` waits for the same cleanup. Closing
one subscription does not affect another subscription or its owning client.

This does not change the foreign input-stream API: an input stream argument is
still a producer `Flow<T>` lowered into Rust, not an output `UniFfiStream<T>`.

### Harmony / OpenHarmony

Import the generated namespace from the HAR or HSP. Call the method using
its generated name, for example `owner.values(3)` for `StreamOwner.values`.
Pull one step at a time and await cancellation on every exit.

```ts
const stream = owner.values(3)
try {
  const step = await stream.next()
  if (step.kind === 'error') throw step.error
  if (step.kind === 'item') render(step.value)
} finally {
  await stream.cancel()
}
```

`next()` yields an ArkTS discriminated step. An item carries `value`, an
error carries an `UniffiError` in `error`, and `done` marks completion.
Inspect `errorName`, `variant` and `data` for the declared failure. A rejected
`cancel()` in `finally` can replace a pending error. If the two failures matter
independently, capture the first error before awaiting cleanup and report both. The
generated `.d.ets` files describe the public surface. Raw native entry points
are internal to the package.

## Components, hosts, and managed artifacts

Every component, including a single component, has a stable namespace root.
The generated JavaScript runtime is shared once, and selected N-API, wasm, and
OHOS host builds use a package-level composite host/artifact rather than copied
per-component native binaries. Cross-component types reference their owning
component.

Managed output is one indivisible package directory. Source, composite hosts,
platform wrappers, and the declarations consumed by those wrappers are created
in the same staging build and published together. Consumers use the fixed paths
inside that root; the package has no separate inventory file.

Files from different generator runs must not be combined. When the generated
format changes, delete the package root and generate it again. Keep dependency selection and lockfiles in the consuming project.

HAR is the default package kind. HSP is an explicit package kind, and the two
publish the same public namespace surface. Core package/HAP validation is
separate from the availability of a standalone CodeLinter executable.

The namespace and stream surfaces are already materialized in the generated
ArkTS source and declarations before Hvigor packages them.

## wasm-bindgen

The generated wasm host crate and JavaScript glue continue to depend on the
`wasm-bindgen` Rust crate. Build orchestration and tests run
`wasm-bindgen-cli-support` in process. An external `wasm-bindgen` executable,
its CLI, and a source checkout are not prerequisites and are not probed as a
reason to skip a real wasm test.

## Foreign input streams

Input streams reverse ownership: foreign code supplies values to Rust.

- JavaScript input parameters accept `AsyncIterable<T>`.
- Swift input parameters accept `AsyncSequence`.
- Kotlin input parameters accept `Flow<T>`.

These producer contracts remain separate from the output APIs above. Rust polls
the registered foreign `next`/`cancel` callbacks; foreign iterator failures are
lowered through the declared stream error path. A free function may combine an
input stream parameter with an output stream return, but each direction keeps
its own lifecycle and type contract.

## Performance

The output ABI is pull-based: each yielded item requires one foreign-side
`next()` and one native future completion. This gives precise backpressure and
cancellation but is not a bulk transport. High-frequency producers should batch
small values into meaningful chunks when appropriate.

The JavaScript benchmark remains opt-in:

```sh
cargo test -p uniffi-bindgen-tests-javascript --test benchmark -- --ignored --nocapture
```

It measures output, input, and bidirectional stream cases; default tests do
not run the benchmark.
