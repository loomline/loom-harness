//! Execution runners for `tool_call`, `compaction`, and `system_prompt`
//! middleware chains with `NextBudget`, `MiddlewareReport`, and span parity.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use tracing::Instrument;

use crate::error::{ErrorKind, LoomError};
use crate::execution::{ExecutionControl, ExecutionRef};
use crate::hooks::ToolCallContext;
use crate::message::{Message, ToolResult};
use crate::observability::SPAN_MIDDLEWARE_CALL;
use crate::prompt::SystemPrompt;

use super::context::{MiddlewareContext, MiddlewarePoint};
use super::next::{BoxFuture, Next, NextBudget};
use super::report::MiddlewareReport;
use super::{MiddlewareRegistry, RegisteredMiddleware};

type NextFn<Req, Resp> = Arc<dyn Fn(Req) -> BoxFuture<'static, Resp> + Send + Sync>;

fn minimal_execution(session_id: &str) -> ExecutionRef {
    ExecutionRef::new(session_id, "middleware", "invocation")
}

impl MiddlewareRegistry {
    fn entries_for_point(&self, point: MiddlewarePoint) -> Vec<RegisteredMiddleware> {
        self.middlewares
            .iter()
            .filter(|entry| entry.registration.point.is_none_or(|p| p == point))
            .cloned()
            .collect()
    }

    pub fn run_tool_call(
        &self,
        call: ToolCallContext,
        terminal: impl Fn(ToolCallContext) -> BoxFuture<'static, ToolResult> + Send + Sync + 'static,
    ) -> BoxFuture<'static, ToolResult> {
        let execution = minimal_execution("tool_call");
        let control = ExecutionControl::new(call.cancel.clone());
        let (fut, _report) = self.run_tool_call_with_report(execution, control, call, terminal);
        fut
    }

    pub fn run_tool_call_with_report(
        &self,
        execution: ExecutionRef,
        control: ExecutionControl,
        call: ToolCallContext,
        terminal: impl Fn(ToolCallContext) -> BoxFuture<'static, ToolResult> + Send + Sync + 'static,
    ) -> (BoxFuture<'static, ToolResult>, Arc<Mutex<MiddlewareReport>>) {
        let entries = self.entries_for_point(MiddlewarePoint::ToolCall);
        let chain = entries
            .iter()
            .map(|entry| entry.registration.name.clone())
            .collect();
        let report = Arc::new(Mutex::new(MiddlewareReport::new(
            MiddlewarePoint::ToolCall,
            chain,
            false,
        )));
        self.set_last_report_for(MiddlewarePoint::ToolCall, Arc::clone(&report));

        let terminal = Arc::new(terminal);
        let report_inner = Arc::clone(&report);
        let mut next: NextFn<ToolCallContext, ToolResult> = Arc::new(move |call| {
            let report = Arc::clone(&report_inner);
            let call_num = {
                let mut guard = report.lock().unwrap_or_else(|e| e.into_inner());
                guard.next_calls = guard.next_calls.saturating_add(1);
                guard.next_calls
            };
            let terminal = Arc::clone(&terminal);
            Box::pin(async move {
                let result = terminal(call).await;
                let mut guard = report.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(err) = &result.error {
                    if err.kind == ErrorKind::Cancelled {
                        guard.cancelled = true;
                    } else {
                        guard.error = Some(err.clone());
                    }
                } else {
                    guard.adopted_attempt = Some(call_num);
                }
                result
            })
        });

        let default_limit = self.default_max_next_calls;
        for entry in entries.into_iter().rev() {
            let prev = next;
            let name = entry.registration.name.clone();
            let limit = entry.max_next_calls(MiddlewarePoint::ToolCall, default_limit);
            let middleware = entry.middleware;
            let report_outer = Arc::clone(&report);
            let execution = execution.clone();
            let control = control.clone();
            next = Arc::new(move |call| {
                let budget = NextBudget::new(limit);
                let called_flag = Arc::new(AtomicBool::new(false));
                let prev_inner = Arc::clone(&prev);
                let called_for_prev = Arc::clone(&called_flag);
                let report_layer = Arc::clone(&report_outer);
                let layer_name = name.clone();
                let mw_next = Next::with_budget(
                    MiddlewarePoint::ToolCall,
                    name.clone(),
                    budget,
                    move |req| {
                        called_for_prev.store(true, Ordering::Release);
                        prev_inner(req)
                    },
                );
                let middleware = Arc::clone(&middleware);
                let execution = execution.clone();
                let control = control.clone();
                Box::pin(async move {
                    let mw_span = tracing::debug_span!(
                        SPAN_MIDDLEWARE_CALL,
                        middleware = %layer_name,
                        point = "tool_call",
                    );
                    let mw_ctx = MiddlewareContext::new(
                        &execution,
                        &control,
                        None,
                        MiddlewarePoint::ToolCall,
                        limit,
                    );
                    let result = middleware
                        .tool_call(&mw_ctx, call, mw_next)
                        .instrument(mw_span)
                        .await;
                    let mut guard = report_layer.lock().unwrap_or_else(|e| e.into_inner());
                    if !called_flag.load(Ordering::Acquire) && guard.short_circuited_by.is_none() {
                        guard.short_circuited_by = Some(layer_name);
                    }
                    if let Some(err) = &result.error {
                        if err.kind == ErrorKind::Cancelled {
                            guard.cancelled = true;
                        } else if guard.error.is_none() {
                            guard.error = Some(err.clone());
                        }
                    }
                    drop(guard);
                    result
                })
            });
        }
        (next(call), report)
    }

    pub fn run_compaction(
        &self,
        messages: Vec<Message>,
        terminal: impl Fn(Vec<Message>) -> BoxFuture<'static, Result<String, LoomError>>
        + Send
        + Sync
        + 'static,
    ) -> BoxFuture<'static, Result<String, LoomError>> {
        let execution = minimal_execution("compaction");
        let control = ExecutionControl::default();
        let (fut, _report) =
            self.run_compaction_with_report(execution, control, messages, terminal);
        fut
    }

    pub fn run_compaction_with_report(
        &self,
        execution: ExecutionRef,
        control: ExecutionControl,
        messages: Vec<Message>,
        terminal: impl Fn(Vec<Message>) -> BoxFuture<'static, Result<String, LoomError>>
        + Send
        + Sync
        + 'static,
    ) -> (
        BoxFuture<'static, Result<String, LoomError>>,
        Arc<Mutex<MiddlewareReport>>,
    ) {
        let entries = self.entries_for_point(MiddlewarePoint::Compaction);
        let chain = entries
            .iter()
            .map(|entry| entry.registration.name.clone())
            .collect();
        let report = Arc::new(Mutex::new(MiddlewareReport::new(
            MiddlewarePoint::Compaction,
            chain,
            false,
        )));
        self.set_last_report_for(MiddlewarePoint::Compaction, Arc::clone(&report));

        let terminal = Arc::new(terminal);
        let report_inner = Arc::clone(&report);
        let mut next: NextFn<Vec<Message>, Result<String, LoomError>> = Arc::new(move |messages| {
            let report = Arc::clone(&report_inner);
            let call_num = {
                let mut guard = report.lock().unwrap_or_else(|e| e.into_inner());
                guard.next_calls = guard.next_calls.saturating_add(1);
                guard.next_calls
            };
            let terminal = Arc::clone(&terminal);
            Box::pin(async move {
                let result = terminal(messages).await;
                let mut guard = report.lock().unwrap_or_else(|e| e.into_inner());
                match &result {
                    Ok(_) => guard.adopted_attempt = Some(call_num),
                    Err(err) if err.kind == ErrorKind::Cancelled => guard.cancelled = true,
                    Err(err) => guard.error = Some(err.clone()),
                }
                drop(guard);
                result
            })
        });

        let default_limit = self.default_max_next_calls;
        for entry in entries.into_iter().rev() {
            let prev = next;
            let name = entry.registration.name.clone();
            let limit = entry.max_next_calls(MiddlewarePoint::Compaction, default_limit);
            let middleware = entry.middleware;
            let report_outer = Arc::clone(&report);
            let execution = execution.clone();
            let control = control.clone();
            next = Arc::new(move |messages| {
                let budget = NextBudget::new(limit);
                let called_flag = Arc::new(AtomicBool::new(false));
                let prev_inner = Arc::clone(&prev);
                let called_for_prev = Arc::clone(&called_flag);
                let report_layer = Arc::clone(&report_outer);
                let layer_name = name.clone();
                let mw_next = Next::with_budget(
                    MiddlewarePoint::Compaction,
                    name.clone(),
                    budget,
                    move |req| {
                        called_for_prev.store(true, Ordering::Release);
                        prev_inner(req)
                    },
                );
                let middleware = Arc::clone(&middleware);
                let execution = execution.clone();
                let control = control.clone();
                Box::pin(async move {
                    let mw_span = tracing::debug_span!(
                        SPAN_MIDDLEWARE_CALL,
                        middleware = %layer_name,
                        point = "compaction",
                    );
                    let mw_ctx = MiddlewareContext::new(
                        &execution,
                        &control,
                        None,
                        MiddlewarePoint::Compaction,
                        limit,
                    );
                    let result = middleware
                        .compaction(&mw_ctx, messages, mw_next)
                        .instrument(mw_span)
                        .await;
                    let mut guard = report_layer.lock().unwrap_or_else(|e| e.into_inner());
                    if !called_flag.load(Ordering::Acquire) && guard.short_circuited_by.is_none() {
                        guard.short_circuited_by = Some(layer_name);
                    }
                    match &result {
                        Err(err) if err.kind == ErrorKind::Cancelled => guard.cancelled = true,
                        Err(err) if guard.error.is_none() => guard.error = Some(err.clone()),
                        _ => {}
                    }
                    drop(guard);
                    result
                })
            });
        }
        (next(messages), report)
    }

    pub fn run_system_prompt(
        &self,
        prompt: SystemPrompt,
        terminal: impl Fn(SystemPrompt) -> BoxFuture<'static, SystemPrompt> + Send + Sync + 'static,
    ) -> BoxFuture<'static, Result<SystemPrompt, LoomError>> {
        let execution = minimal_execution("system_prompt");
        let control = ExecutionControl::default();
        let (fut, _report) =
            self.run_system_prompt_with_report(execution, control, prompt, terminal);
        fut
    }

    pub fn run_system_prompt_with_report(
        &self,
        execution: ExecutionRef,
        control: ExecutionControl,
        prompt: SystemPrompt,
        terminal: impl Fn(SystemPrompt) -> BoxFuture<'static, SystemPrompt> + Send + Sync + 'static,
    ) -> (
        BoxFuture<'static, Result<SystemPrompt, LoomError>>,
        Arc<Mutex<MiddlewareReport>>,
    ) {
        let entries = self.entries_for_point(MiddlewarePoint::SystemPrompt);
        let chain = entries
            .iter()
            .map(|entry| entry.registration.name.clone())
            .collect();
        let report = Arc::new(Mutex::new(MiddlewareReport::new(
            MiddlewarePoint::SystemPrompt,
            chain,
            false,
        )));
        self.set_last_report_for(MiddlewarePoint::SystemPrompt, Arc::clone(&report));

        let terminal = Arc::new(terminal);
        let report_inner = Arc::clone(&report);
        let mut next: NextFn<SystemPrompt, Result<SystemPrompt, LoomError>> =
            Arc::new(move |prompt| {
                let report = Arc::clone(&report_inner);
                let call_num = {
                    let mut guard = report.lock().unwrap_or_else(|e| e.into_inner());
                    guard.next_calls = guard.next_calls.saturating_add(1);
                    guard.next_calls
                };
                let terminal = Arc::clone(&terminal);
                Box::pin(async move {
                    let result = terminal(prompt).await;
                    let mut guard = report.lock().unwrap_or_else(|e| e.into_inner());
                    guard.adopted_attempt = Some(call_num);
                    drop(guard);
                    Ok(result)
                })
            });

        let default_limit = self.default_max_next_calls;
        for entry in entries.into_iter().rev() {
            let prev = next;
            let name = entry.registration.name.clone();
            let limit = entry.max_next_calls(MiddlewarePoint::SystemPrompt, default_limit);
            let middleware = entry.middleware;
            let report_outer = Arc::clone(&report);
            let execution = execution.clone();
            let control = control.clone();
            next = Arc::new(move |prompt| {
                let budget = NextBudget::new(limit);
                let called_flag = Arc::new(AtomicBool::new(false));
                let prev_inner = Arc::clone(&prev);
                let called_for_prev = Arc::clone(&called_flag);
                let report_layer = Arc::clone(&report_outer);
                let layer_name = name.clone();
                let mw_next = Next::with_budget(
                    MiddlewarePoint::SystemPrompt,
                    name.clone(),
                    budget,
                    move |req| {
                        called_for_prev.store(true, Ordering::Release);
                        prev_inner(req)
                    },
                );
                let middleware = Arc::clone(&middleware);
                let execution = execution.clone();
                let control = control.clone();
                Box::pin(async move {
                    let mw_span = tracing::debug_span!(
                        SPAN_MIDDLEWARE_CALL,
                        middleware = %layer_name,
                        point = "system_prompt",
                    );
                    let mw_ctx = MiddlewareContext::new(
                        &execution,
                        &control,
                        None,
                        MiddlewarePoint::SystemPrompt,
                        limit,
                    );
                    let result = middleware
                        .system_prompt(&mw_ctx, prompt, mw_next)
                        .instrument(mw_span)
                        .await;
                    let mut guard = report_layer.lock().unwrap_or_else(|e| e.into_inner());
                    if !called_flag.load(Ordering::Acquire) && guard.short_circuited_by.is_none() {
                        guard.short_circuited_by = Some(layer_name);
                    }
                    match &result {
                        Err(err) if err.kind == ErrorKind::Cancelled => guard.cancelled = true,
                        Err(err) if guard.error.is_none() => guard.error = Some(err.clone()),
                        _ => {}
                    }
                    drop(guard);
                    result
                })
            });
        }
        (next(prompt), report)
    }
}
