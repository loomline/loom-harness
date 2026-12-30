//! Declarative delegation macro for [`crate::Tool`] decorator wrappers.
//!
//! Centralizes the list of forwarded metadata, capability, and downcast
//! methods so adding a new defaulted method to [`crate::Tool`] updates every
//! decorator from one place. [`crate::Tool::spec`] is intentionally *not*
//! forwarded: its default implementation reads `self.*`, which preserves
//! wrapper overrides such as `name` or `timeout`.

/// Forwards every [`crate::Tool`] metadata, capability, and downcast method
/// (`name`, `description`, `parameters`, `timeout`, `execution_mode`, `scope`,
/// `exposure`, `namespace`, `default_active`, `annotations`,
/// `result_compactability`, `is_read_only`, `is_concurrency_safe`,
/// `replay_safety`, `as_any`) to `self.<field>`, omitting any method named in
/// `except [...]`.
///
/// Intentionally does not forward `spec()` so the default [`crate::Tool::spec`]
/// reflects any overridden `name`, `timeout`, or other metadata method on the
/// wrapper.
///
/// ```ignore
/// #[async_trait]
/// impl Tool for MyWrapper {
///     loom_core::delegate_tool_methods!(self.inner, except [name]);
///
///     fn name(&self) -> &str {
///         &self.exposed_name
///     }
///
///     async fn execute(&self, args: serde_json::Value, ctx: ToolContext) -> ToolResult {
///         self.inner.execute(args, ctx).await
///     }
/// }
/// ```
#[macro_export]
macro_rules! delegate_tool_methods {
    (self.$field:ident $(,)?) => {
        $crate::delegate_tool_methods!(self.$field, except []);
    };
    (self.$field:ident, except [$($skip:ident),* $(,)?] $(,)?) => {
        $crate::delegate_tool_methods!(@validate $($skip),*);
        $crate::delegate_tool_methods!(@emit name, [$($skip),*], {
            fn name(&self) -> &str {
                self.$field.name()
            }
        });
        $crate::delegate_tool_methods!(@emit description, [$($skip),*], {
            fn description(&self) -> &str {
                self.$field.description()
            }
        });
        $crate::delegate_tool_methods!(@emit parameters, [$($skip),*], {
            fn parameters(&self) -> $crate::__serde_json::Value {
                self.$field.parameters()
            }
        });
        $crate::delegate_tool_methods!(@emit timeout, [$($skip),*], {
            fn timeout(&self) -> ::std::option::Option<::std::time::Duration> {
                self.$field.timeout()
            }
        });
        $crate::delegate_tool_methods!(@emit execution_mode, [$($skip),*], {
            fn execution_mode(&self) -> $crate::ExecutionMode {
                self.$field.execution_mode()
            }
        });
        $crate::delegate_tool_methods!(@emit scope, [$($skip),*], {
            fn scope(&self) -> $crate::ToolScope {
                self.$field.scope()
            }
        });
        $crate::delegate_tool_methods!(@emit exposure, [$($skip),*], {
            fn exposure(&self) -> $crate::ToolExposure {
                self.$field.exposure()
            }
        });
        $crate::delegate_tool_methods!(@emit namespace, [$($skip),*], {
            fn namespace(&self) -> ::std::option::Option<&str> {
                self.$field.namespace()
            }
        });
        $crate::delegate_tool_methods!(@emit default_active, [$($skip),*], {
            fn default_active(&self) -> bool {
                self.$field.default_active()
            }
        });
        $crate::delegate_tool_methods!(@emit annotations, [$($skip),*], {
            fn annotations(&self) -> $crate::ToolAnnotations {
                self.$field.annotations()
            }
        });
        $crate::delegate_tool_methods!(@emit result_compactability, [$($skip),*], {
            fn result_compactability(&self) -> $crate::ResultCompactability {
                self.$field.result_compactability()
            }
        });
        $crate::delegate_tool_methods!(@emit is_read_only, [$($skip),*], {
            fn is_read_only(&self) -> bool {
                self.$field.is_read_only()
            }
        });
        $crate::delegate_tool_methods!(@emit is_concurrency_safe, [$($skip),*], {
            fn is_concurrency_safe(&self) -> bool {
                self.$field.is_concurrency_safe()
            }
        });
        $crate::delegate_tool_methods!(@emit replay_safety, [$($skip),*], {
            fn replay_safety(&self) -> $crate::ReplaySafety {
                self.$field.replay_safety()
            }
        });
        $crate::delegate_tool_methods!(@emit as_any, [$($skip),*], {
            fn as_any(&self) -> ::std::option::Option<&dyn ::std::any::Any> {
                self.$field.as_any()
            }
        });
    };
    (@validate) => {};
    (@validate name $(, $rest:ident)*) => { $crate::delegate_tool_methods!(@validate $($rest),*); };
    (@validate description $(, $rest:ident)*) => { $crate::delegate_tool_methods!(@validate $($rest),*); };
    (@validate parameters $(, $rest:ident)*) => { $crate::delegate_tool_methods!(@validate $($rest),*); };
    (@validate timeout $(, $rest:ident)*) => { $crate::delegate_tool_methods!(@validate $($rest),*); };
    (@validate execution_mode $(, $rest:ident)*) => { $crate::delegate_tool_methods!(@validate $($rest),*); };
    (@validate scope $(, $rest:ident)*) => { $crate::delegate_tool_methods!(@validate $($rest),*); };
    (@validate exposure $(, $rest:ident)*) => { $crate::delegate_tool_methods!(@validate $($rest),*); };
    (@validate namespace $(, $rest:ident)*) => { $crate::delegate_tool_methods!(@validate $($rest),*); };
    (@validate default_active $(, $rest:ident)*) => { $crate::delegate_tool_methods!(@validate $($rest),*); };
    (@validate annotations $(, $rest:ident)*) => { $crate::delegate_tool_methods!(@validate $($rest),*); };
    (@validate result_compactability $(, $rest:ident)*) => { $crate::delegate_tool_methods!(@validate $($rest),*); };
    (@validate is_read_only $(, $rest:ident)*) => { $crate::delegate_tool_methods!(@validate $($rest),*); };
    (@validate is_concurrency_safe $(, $rest:ident)*) => { $crate::delegate_tool_methods!(@validate $($rest),*); };
    (@validate replay_safety $(, $rest:ident)*) => { $crate::delegate_tool_methods!(@validate $($rest),*); };
    (@validate as_any $(, $rest:ident)*) => { $crate::delegate_tool_methods!(@validate $($rest),*); };
    (@validate $other:ident $(, $rest:ident)*) => {
        ::std::compile_error!(::std::concat!(
            "unknown or non-delegatable Tool method in `except`: `",
            ::std::stringify!($other),
            "`"
        ));
    };
    (@emit $method:ident, [], { $($body:tt)* }) => { $($body)* };
    (@emit name, [name $(, $rest:ident)*], { $($body:tt)* }) => {};
    (@emit description, [description $(, $rest:ident)*], { $($body:tt)* }) => {};
    (@emit parameters, [parameters $(, $rest:ident)*], { $($body:tt)* }) => {};
    (@emit timeout, [timeout $(, $rest:ident)*], { $($body:tt)* }) => {};
    (@emit execution_mode, [execution_mode $(, $rest:ident)*], { $($body:tt)* }) => {};
    (@emit scope, [scope $(, $rest:ident)*], { $($body:tt)* }) => {};
    (@emit exposure, [exposure $(, $rest:ident)*], { $($body:tt)* }) => {};
    (@emit namespace, [namespace $(, $rest:ident)*], { $($body:tt)* }) => {};
    (@emit default_active, [default_active $(, $rest:ident)*], { $($body:tt)* }) => {};
    (@emit annotations, [annotations $(, $rest:ident)*], { $($body:tt)* }) => {};
    (@emit result_compactability, [result_compactability $(, $rest:ident)*], { $($body:tt)* }) => {};
    (@emit is_read_only, [is_read_only $(, $rest:ident)*], { $($body:tt)* }) => {};
    (@emit is_concurrency_safe, [is_concurrency_safe $(, $rest:ident)*], { $($body:tt)* }) => {};
    (@emit replay_safety, [replay_safety $(, $rest:ident)*], { $($body:tt)* }) => {};
    (@emit as_any, [as_any $(, $rest:ident)*], { $($body:tt)* }) => {};
    (@emit $method:ident, [$head:ident $(, $rest:ident)*], { $($body:tt)* }) => {
        $crate::delegate_tool_methods!(@emit $method, [$($rest),*], { $($body)* });
    };
}
