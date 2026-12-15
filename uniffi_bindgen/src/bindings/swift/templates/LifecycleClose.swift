    private var uniffiCloseTask: Task<{{ meth.return_type()|return_type_name }}, Swift.Error>?

    /// Await business cleanup and release this wrapper's Rust reference once.
    /// Cancellation of an individual waiter does not cancel the shared cleanup.
    open func {{ meth.name()|fn_name }}() async throws{% if let Some(ty) = meth.return_type() %} -> {{ ty|type_name }}{% endif %} {
        let task = try uniffiLifecycleLock.withLock {
            if let task = uniffiCloseTask { return task }
            guard handle != 0 else { throw UniffiInternalError.objectClosed }
            let uniffiCloseHandle = try rustCall { {{ obj.ffi_object_clone().name() }}(handle, $0) }
            let task = Task.detached { [self] in
                defer { uniffiReleaseHandle() }
                {%- if config.has_managed_streams(obj) %}
                return try await uniffiStreams.close {
                    {% call swift::call_async(meth, false, true) %}{% endcall %}
                }
                {%- else %}
                return {% call swift::call_async(meth, false, true) %}{% endcall %}
                {%- endif %}
            }
            uniffiCloseTask = task
            return task
        }
        return try await task.value
    }

    /// Await resource cleanup on every exit. Call the close method again to
    /// inspect its report, including when the body threw an error.
    public func use<R: Sendable>(
        isolation: isolated (any Actor)? = #isolation,
        _ body: ({{ impl_class_name }}) async throws -> R
    ) async throws -> R {
        try await uniffiUse(self, isolation: isolation, body, close: {{ meth.name()|fn_name }})
    }
