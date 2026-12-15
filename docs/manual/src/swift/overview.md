# Swift Bindings

UniFFI ships with production-quality support for generating Swift bindings.
Concepts from the UDL file map into Swift as follows:

* Primitive datatypes map to their obvious Swift counterpart, e.g. `u32` becomes `UInt32`,
  `string` becomes `String`, `bytes` becomes `Data`, etc.
* An object interface declared as `interface T` is represented as a Swift `protocol TProtocol`
  and a concrete Swift `class T` that conforms to it. Having the protocol declared explicitly
  can be useful for mocking instances of the class in unittests.
* A dictionary struct declared as `dictionary T` is represented as a Swift `struct T`
  with public mutable fields.
* An enum declared `enum T` or `[Enum] interface T` is represented as a Swift
  `enum T` with appropriate variants.
* Optional types are represented using Swift's builtin optional type syntax `T?`.
* Sequences are represented as Swift arrays, Maps as Swift dictionaries, and Sets as Swift Sets.
* Errors are represented as Swift enums that conform to the `Error` protocol.
* Function calls that have an associated error type are marked with `throws`,
  and hence must be called using one of Swift's `try` syntax variants.
* Failing assertions, Rust panics, and other unexpected errors in the generated code
  are translated into a private enum conforming to the `Error` protocol.
    * If this happens inside a throwing Swift function, it can be caught and handled
      by a catch-all `catch` statement (but do so at your own risk, because it indicates
      that something has gone seriously wrong).
    * If this happens inside a non-throwing Swift function, it will be converted
      into a fatal Swift error that cannot be caught.

## Resource cleanup and cancellation

Ordinary object wrappers release their Rust reference through ARC. A resource
with an asynchronous business close method can opt into deterministic cleanup:

```toml
[bindings.lifecycle]
close_methods = { Client = "close" }
cleanup_methods = ["Client.acquire_lease", "Client.return_lease"]
```

Use source names before Swift renames. A close method must be asynchronous and
take no arguments. It can return unit or a data value such as a record or enum,
including through `Result<T, E>`. For example, a Rust method returning
`Result<CloseReport, CloseError>` exposes its report as
`let report = try await client.close()` and throws `CloseError` on business failure.
Close a resource with its own report independently of its parent. It cannot be
the result of an `owned_methods` entry.

When a scope owns the resource, use `try await client.use { client in … }`.
This returns the body's value after awaiting the configured close method.
If both the body and close throw, the body error wins. Call `try await client.close()`
again to read its report or error. If a view only borrows a shared client,
scope its stream instead so that leaving the view closes just that subscription.

The generated scopes use `#isolation` to keep the body on its caller's actor.
Use a Swift 6 compiler in Swift 5 or Swift 6 language mode.

Concurrent and repeated closes await the same task and observe its result,
including failure. Cancelling a waiter does not cancel that shared task.
The task releases the wrapper's Rust reference once, even on failure or if
the wrapper remains in a property. New operations are rejected once close
starts. An already admitted FFI call retains its own reference. Calling a closed
resource through a nonthrowing synchronous API is a programming error, as with
other unexpected errors in nonthrowing Swift APIs.

Use `cleanup_methods` for individual async operations that must finish even if the
Swift caller is already cancelled or gets cancelled during the call. Each call
runs separately and delivers its Rust result or error. Mark both sides of a
resource handoff so the caller can receive a lease and return it before acting
on cancellation. This setting leaves `Task.isCancelled` unchanged and does not
release the receiver or register a shared close.

Ordinary async call cancellation still cancels the Rust operation. Await the
cancelled `Task.value` to confirm that Rust and callback cleanup has completed.
For output streams, iterator destruction after a bare `break` requests cancellation.
Use [`try await stream.use { … }`](../futures.md#swift) to await cleanup on every
exit, including cancellation. An explicit `try await stream.close()` shares the
same result. Closing a subscription leaves other readers and the owner running.

## Generated files

UniFFI generates several kinds of files for Swift bindings:

* C header files declaring the FFI structs/functions used by the Rust scaffolding code
* A modulemap, which defines a Swift module for the C FFI definitions in the header file.
* A Swift source file that defines the Swift API used by consumers.  This imports the FFI module.

# Swift 6 Support

UniFFI has partial support for Swift 6. We would welcome all help improving this.

## Sendable

Most generated code will conform to `Sendable`. Depending on your Swift compiler options,
you may find rough edges where this support doesn't quite exist.
At time of writing, it is known that async code will not conform.
This is being tracked in [#2448](https://github.com/mozilla/uniffi-rs/issues/2448)

Note that `Sendable` conformance does impose obligations on code you write - for example, when
you implement a Foreign Trait, the "protocol" generated by UniFFI will require Sendable conformance,
therefore your implementation of that protocol must too.
See the Swift documentation for more.
