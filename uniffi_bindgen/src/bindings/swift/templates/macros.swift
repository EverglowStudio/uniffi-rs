{#
// Template to call into rust. Used in several places.
// Variable names in `arg_list_decl` should match up with arg lists
// passed to rust via `arg_list_lowered`
#}

{%- macro to_ffi_call(func, precloned_handle=false) -%}
    {%- call is_try(func) %}{% endcall -%}
    {%- let use_call_with_handle = !precloned_handle && config.is_object_method(func) -%}
    {%- if use_call_with_handle %}
    self.uniffiCallWithHandle { uniffiHandle in
    {{ "try " }}
    {%- endif %}
    {%- if let(Some(e)) = func.throws_type() -%}
        rustCallWithError({{ e|ffi_error_converter_name }}_lift) {
    {%- else -%}
        rustCall() {
    {%- endif %}
    {#- Always name the `RustCallStatus` pointer so the same form works
        whether or not we're nested inside `withUnsafeBytes` closures for
        `&[u8]` args. #}
        uniffiCallStatus in
    {#- Open nested `FfiConverterByRefBytes.lower` scopes for any `&[u8]`
        args. The `ForeignBytes` value is only guaranteed valid inside the
        scope, so the full FFI call runs inside the innermost closure. #}
    {%- for arg in func.arguments() -%}
    {%-     if arg|is_borrowed_bytes_mut %}
        FfiConverterByMutRefBytes.lower(&{{ arg.name()|var_name }}) { {{ arg.name()|var_name }}Fb in
    {%-     else if arg|is_borrowed_bytes %}
        FfiConverterByRefBytes.lower({{ arg.name()|var_name }}) { {{ arg.name()|var_name }}Fb in
    {%-     endif %}
    {%- endfor %}
    {{ func.ffi_func().name() }}(
        {%- match func.self_type() %}
        {%-     when Some(Type::Object { .. }) %}
            {%- if precloned_handle || use_call_with_handle %}
            uniffiHandle,
            {%- else %}
            self.uniffiCloneHandle(),
            {%- endif %}
        {%-     when Some(t) %}
            {{ t|lower_fn }}(self),
        {%-     when None %}
        {%- endmatch %}
        {%- call arg_list_lowered(func) %}{% endcall -%}
         uniffiCallStatus
    )
    {#- Close nested `withUnsafeBytes` closures. #}
    {%- for arg in func.arguments() -%}
    {%-     if arg|is_borrowed_bytes %}
        }
    {%-     endif %}
    {%- endfor %}
}
    {%- if use_call_with_handle %}
    }
    {%- endif %}
{%- endmacro -%}

// eg, `public func foo_bar() { body }`
{%- macro func_decl(func_decl, callable, indent) %}
{%- if callable.is_stream() %}
{%- call stream_func_decl(func_decl, callable, indent) %}{% endcall %}
{%- else %}
{%- call docstring(callable, indent) %}{% endcall %}
{{ func_decl }} {{ callable.name()|fn_name }}{{ callable|input_stream_generics }}(
    {%- call arg_list_decl(callable) %}{% endcall -%})
    {%- call is_async(callable) %}{% endcall %}
    {%- call throws(callable) %}{% endcall %}
    {%- if let Some(return_type) = callable.return_type() %} -> {{ return_type|type_name }} {%- endif -%}
    {{ callable|input_stream_where_clause }} {
    {%- call call_body(callable) %}{% endcall %}
}
{%- endif %}
{%- endmacro %}

// Stream factories settle before the subscription is exposed; next remains pull-only.
{%- macro stream_func_decl(func_decl, callable, indent) %}
{%- call docstring(callable, indent) %}{% endcall %}
{%- let stream_item_type = callable.stream_item_type().unwrap() %}
{%- let managed = config.is_lifecycle_method(callable.ffi_func().name()) %}
{%- let defers_closed_stream = config.defers_closed_stream_return(callable) %}
{{ func_decl }} {{ callable.name()|fn_name }}{{ callable|input_stream_generics }}(
    {%- call arg_list_decl(callable) %}{% endcall -%})
    {%- call is_async(callable) %}{% endcall %}
    {%- call throws(callable) %}{% endcall %} -> {{ callable.return_type().unwrap()|type_name }}{{ callable|input_stream_where_clause }} {
    {%- if managed %}
    guard self.uniffiStreams.beginFactory() else { throw UniffiInternalError.objectClosed }
    defer { self.uniffiStreams.endFactory() }
    {%- endif %}
    {%- if defers_closed_stream %}
    guard let uniffiHandle = try! self.uniffiCloneHandleIfOpen() else {
        return UniFfiStream(
            handle: 0,
            next: { _ in throw UniffiInternalError.objectClosed },
            cancel: { _ in },
            close: { _ in }
        )
    }
    let __streamHandle: UInt64 = {% call to_ffi_call(callable, true) %}{% endcall %}
    {%- else %}
    let __streamHandle: UInt64 = {% if callable.is_async() %}{% call call_async(callable, true) %}{% endcall %}{% else %}{% call to_ffi_call(callable) %}{% endcall %}{% endif %}
    {%- endif %}
    return UniFfiStream(
        rustSubscriptionHandle: __streamHandle,
        {%- if managed %}
        owner: self.uniffiStreams,
        {%- endif %}
        next: { __streamHandle in
            try await uniffiRustCallAsync(
                rustFutureFunc: { {{ callable.ffi_stream_next_func() }}(__streamHandle) },
                pollFunc: {{ callable.ffi_stream_next_rust_future_poll(ci) }},
                cancelFunc: {{ callable.ffi_stream_next_rust_future_cancel(ci) }},
                completeAndFreeFunc: {{ callable.ffi_stream_next_rust_future_complete_and_free(ci) }},
                freeFunc: {{ callable.ffi_stream_next_rust_future_free(ci) }},
                liftFunc: { try __uniffiLiftStreamNext(
                    $0,
                    readItem: { reader in try {{ stream_item_type|read_fn }}(from: &reader) },
                    readError: { reader in
                        {%- if let Some(error_type) = callable.stream_error_type() %}
                        try {{ error_type|read_fn }}(from: &reader)
                        {%- else %}
                        throw UniffiInternalError.unexpectedStreamStepTag
                        {%- endif %}
                    }
                ) },
                errorHandler: { buffer in
                    buffer.deallocate()
                    return UniFfiStreamCleanupFailure()
                }
            )
        },
        close: { __streamHandle in
            try await uniffiRustCallAsync(
                rustFutureFunc: { {{ callable.ffi_stream_close_func() }}(__streamHandle) },
                pollFunc: {{ callable.ffi_stream_close_rust_future_poll(ci) }},
                cancelFunc: {{ callable.ffi_stream_close_rust_future_cancel(ci) }},
                completeAndFreeFunc: {{ callable.ffi_stream_close_rust_future_complete_and_free(ci) }},
                freeFunc: {{ callable.ffi_stream_close_rust_future_free(ci) }},
                liftFunc: { $0 },
                errorHandler: nil
            )
        }
    )
}
{%- endmacro %}

// primary ctor - no name, no return-type.
{%- macro ctor_decl(callable, indent) %}
{%- call docstring(callable, indent) %}{% endcall %}
public convenience init{{ callable|input_stream_generics }}(
    {%- call arg_list_decl(callable) %}{% endcall -%}) {%- call is_async(callable) %}{% endcall %} {%- call throws(callable) %}{% endcall %}{{ callable|input_stream_where_clause }} {
    {%- if callable.is_async() %}
    let handle =
        {%- call call_async(callable) %}{% endcall %}
        {# The async mechanism returns an already constructed self.
           We work around that by cloning the handle from that object, then
           assume the old object dies as there are no other references possible.
        #}
        .uniffiCloneHandle()
    {%- else %}
    let handle =
        {% call to_ffi_call(callable) %}{% endcall %}
    {%- endif %}
    self.init(unsafeFromHandle: handle)
}
{%- endmacro %}

{%- macro call_body(callable) %}
{%- if callable.is_async() %}
    return {%- call call_async(callable) %}{% endcall %}
{%- else %}
{%-     match callable.return_type() -%}
{%-         when Some(return_type) %}
{%-             if config.defers_closed_object_return(callable) %}
    guard let uniffiHandle = try! self.uniffiCloneHandleIfOpen() else {
        return try! {{ return_type|lift_fn }}(0)
    }
    return try! {{ return_type|lift_fn }}({% call to_ffi_call(callable, true) %}{% endcall %})
{%-             else %}
    return {% call is_try(callable) %}{% endcall %} {{ return_type|lift_fn }}({% call to_ffi_call(callable) %}{% endcall %})
{%-             endif %}
{%-         when None %}
{%-             call to_ffi_call(callable) %}{% endcall %}
{%-     endmatch %}
{%- endif %}

{%- endmacro %}

{%- macro call_async(callable, stream_handle=false, close_handle=false) %}
        try await uniffiRustCallAsync(
            rustFutureFunc: {
                {{ callable.ffi_func().name() }}(
                    {%- match callable.self_type() %}
                    {%-     when Some(Type::Object { .. }) %}
                        {%- if close_handle %}
                        uniffiCloseHandle
                        {%- else %}
                        try self.uniffiCloneHandleForCall(){% if !callable.arguments().is_empty() %},{% endif %}
                        {%- endif %}
                    {%-     when Some(t) %}
                        {{ t|lower_fn }}(self){% if !callable.arguments().is_empty() %},{% endif %}
                    {%-     when None %}
                    {%- endmatch %}
                    {%- for arg in callable.arguments() -%}
                    {{ arg|lower_fn }}({{ arg.name()|var_name }}){% if !loop.last %},{% endif %}
                    {%- endfor %}
                )
            },
            pollFunc: {{ callable.ffi_rust_future_poll(ci) }},
            {%- if config.lifecycle_cleanups.contains(callable.ffi_func().name()) %}
            // A cancelled caller still owns the acquired resource or awaits its return.
            cancelFunc: { _ in },
            {%- else %}
            cancelFunc: {{ callable.ffi_rust_future_cancel(ci) }},
            {%- endif %}
            completeAndFreeFunc: {{ callable.ffi_rust_future_complete_and_free(ci) }},
            freeFunc: {{ callable.ffi_rust_future_free(ci) }},
            {%- if stream_handle %}
            liftFunc: { $0 },
            {%- else %}
            {%- match callable.return_type() %}
            {%- when Some(return_type) %}
            liftFunc: {{ return_type|lift_fn }},
            {%- when None %}
            liftFunc: { $0 },
            {%- endmatch %}
            {%- endif %}
            {%- match callable.throws_type() %}
            {%- when Some with (e) %}
            errorHandler: {{ e|ffi_error_converter_name }}_lift
            {%- else %}
            errorHandler: nil
            {% endmatch %}
        )
{%- endmacro %}

{%- macro arg_list_lowered(func) %}
    {%- for arg in func.arguments() %}
        {{ arg|arg_expr }},
    {%- endfor %}
{%- endmacro -%}

{#-
// Arglist as used in Swift declarations of methods, functions and constructors.
// Note the var_name and type_name filters.
-#}

{% macro arg_list_decl(func) %}
    {%- for arg in func.arguments() -%}
        {% if config.omit_argument_labels() %}_ {% endif %}{{ arg.name()|var_name }}: {% if arg|is_borrowed_bytes_mut %}inout {% endif %}{{ arg|arg_type_name(loop.index0) -}}
        {%- match arg.default_value() %}
        {%- when Some with(default) %} = {{ default|default_swift(arg) }}
        {%- else %}
        {%- endmatch %}
        {%- if !loop.last %}, {% endif -%}
    {%- endfor %}
{%- endmacro %}

{#-
// Field lists as used in Swift declarations of Records and Enums.
// Note the var_name and type_name filters.
-#}
{% macro field_list_decl(item, has_nameless_fields) %}
    {%- for field in item.fields() -%}
        {%- call docstring(field, 8) %}{% endcall %}
        {%- if has_nameless_fields %}
        {{- field|type_name -}}
        {%- if !loop.last -%}, {%- endif -%}
        {%- else -%}
        {{ field.name()|var_name }}: {{ field|type_name -}}
        {%- match field.default_value() %}
            {%- when Some with(default) %} = {{ default|default_swift(field) }}
            {%- else %}
        {%- endmatch -%}
        {% if !loop.last %}, {% endif %}
        {%- endif -%}
    {%- endfor %}
{%- endmacro %}

{% macro field_name(field, field_num) %}
{%- if field.name().is_empty() -%}
v{{- field_num -}}
{%- else -%}
{{ field.name()|var_name }}
{%- endif -%}
{%- endmacro %}

{% macro arg_list_protocol(func) %}
    {%- for arg in func.arguments() -%}
        {% if config.omit_argument_labels() %}_ {% endif %}{{ arg.name()|var_name }}: {% if arg|is_borrowed_bytes_mut %}inout {% endif %}{{ arg|arg_type_name(loop.index0) -}}
        {%- if !loop.last %}, {% endif -%}
    {%- endfor %}
{%- endmacro %}

{%- macro is_async(func) %}
{%- if func.is_async() %}async {% endif %}
{%- endmacro -%}

{#
Every Rust async call can complete with CALL_CANCELLED. Swift must surface that
as CancellationError instead of using try! and trapping, so async callable
entrypoints are throwing even when their Rust return type is otherwise infallible.
#}
{%- macro throws(func) %}
{%- if config.is_throwing(func) %}throws {% endif %}
{%- endmacro -%}

{%- macro is_try(func) %}
{%- if config.is_throwing(func) %}try {% else %}try! {% endif %}
{%- endmacro -%}

{%- macro docstring_value(maybe_docstring, indent_spaces) %}
{%- match maybe_docstring %}
{%- when Some(docstring) %}
{{ docstring|docstring(indent_spaces) }}
{%- else %}
{%- endmatch %}
{%- endmacro %}

{%- macro docstring(defn, indent_spaces) %}
{%- call docstring_value(defn.docstring(), indent_spaces) %}{% endcall %}
{%- endmacro %}

// macro for uniffi_trait implementations.
{% macro uniffi_trait_impls(uniffi_trait_methods) %}
{%- if let Some(fmt) = uniffi_trait_methods.debug_fmt %}
// The local Rust `Debug` implementation.
public var debugDescription: String {
    return {% call is_try(fmt) %}{% endcall %} {{ fmt.return_type().unwrap()|lift_fn }}(
        {% call to_ffi_call(fmt) %}{% endcall %}
    )
}
{%- endif %}
{%- if let Some(fmt) = uniffi_trait_methods.display_fmt %}
// The local Rust `Display` implementation.
public var description: String {
    return {% call is_try(fmt) %}{% endcall %} {{ fmt.return_type().unwrap()|lift_fn }}(
        {% call to_ffi_call(fmt) %}{% endcall %}
    )
}
{%- endif %}
{%- if let Some(eq) = uniffi_trait_methods.eq_eq %}
// The local Rust `Eq` implementation - only `eq` is used.
public static func == (self: {{ eq.object_name() | class_name }}, other: {{ eq.object_name() | class_name }}) -> Bool {
    return {% call is_try(eq) %}{% endcall %} {{ eq.return_type().unwrap()|lift_fn }}(
        {% call to_ffi_call(eq) %}{% endcall %}
    )
}
{%- endif %}
{%- if let Some(hash) = uniffi_trait_methods.hash_hash %}
// The local Rust `Hash` implementation
public func hash(into hasher: inout Hasher) {
    let val = {% call is_try(hash) %}{% endcall %} {{ hash.return_type().unwrap()|lift_fn }}(
        {% call to_ffi_call(hash) %}{% endcall %}
    )
    hasher.combine(val)
}
{%- endif %}
{%- if let Some(cmp) = uniffi_trait_methods.ord_cmp %}
// The local Rust `Ord` implementation
public static func < (self: {{ cmp.object_name() | class_name }}, other: {{ cmp.object_name() | class_name }}) -> Bool {
    return {% call is_try(cmp) %}{% endcall %} {{ cmp.return_type().unwrap()|lift_fn }}(
        {% call to_ffi_call(cmp) %}{% endcall %}
    ) < 0
}
{%- endif %}
{%- endmacro %}
