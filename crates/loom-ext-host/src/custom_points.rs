//! Host-registered custom point registry, capability validation, and ordered
//! fail-closed/fail-open dispatch for [`CompositeExtensionHost`].

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::Duration;

use loom_core::{CancellationToken, ErrorKind, LoomError, Verdict};
use loom_ext::abi::{
    AbiCustomPointHandler, AbiExecutionScope, CallLease, CompiledSchema, CustomPointContribution,
    CustomPointDescriptor, CustomPointKind, CustomPointOutcome, ExtensionContribution,
    ExtensionLoadError, HOOK_REGISTER, RuntimeSupportMatrix, is_reserved_point_name,
};
use serde_json::Value;
use tracing::warn;

use crate::composite::CompositeExtensionHost;

tokio::task_local! {
    static CURRENT_CUSTOM_POINT_LEASE: CallLease;
}

/// Returns the short-lived [`CallLease`] minted for the currently executing
/// custom-point handler on this task, if any.
///
/// Native Rust extensions can read this to invoke nested host services on
/// [`CompositeExtensionHost::router`] without changing the
/// [`AbiCustomPointHandler`] trait signature.
pub fn current_custom_point_lease() -> Option<CallLease> {
    CURRENT_CUSTOM_POINT_LEASE.try_with(Clone::clone).ok()
}

/// Validated custom-point descriptor paired with precompiled JSON Schemas.
#[derive(Clone)]
pub(crate) struct CompiledCustomPoint {
    pub(crate) descriptor: CustomPointDescriptor,
    input_validator: Option<CompiledSchema>,
    output_validator: Option<CompiledSchema>,
}

impl CompiledCustomPoint {
    pub(crate) fn compile(descriptor: CustomPointDescriptor) -> Result<Self, LoomError> {
        descriptor.validate()?;
        let input_validator = match &descriptor.input_schema {
            Some(schema) => Some(CompiledSchema::compile(schema).map_err(|err| {
                LoomError::config(format!(
                    "custom point `{}` has invalid input_schema: {err}",
                    descriptor.point
                ))
            })?),
            None => None,
        };
        let output_validator = match &descriptor.output_schema {
            Some(schema) => Some(CompiledSchema::compile(schema).map_err(|err| {
                LoomError::config(format!(
                    "custom point `{}` has invalid output_schema: {err}",
                    descriptor.point
                ))
            })?),
            None => None,
        };
        Ok(Self {
            descriptor,
            input_validator,
            output_validator,
        })
    }

    fn validate_input(&self, payload: &Value) -> Result<(), LoomError> {
        if let Some(validator) = &self.input_validator
            && let Err(err) = validator.validate(payload)
        {
            return Err(LoomError::new(
                ErrorKind::InvalidRequest,
                format!(
                    "custom point `{}` input schema mismatch: {err}",
                    self.descriptor.point
                ),
            ));
        }
        Ok(())
    }

    fn validate_output(&self, payload: &Value) -> Result<(), LoomError> {
        if let Some(validator) = &self.output_validator
            && let Err(err) = validator.validate(payload)
        {
            return Err(LoomError::new(
                ErrorKind::InvalidRequest,
                format!(
                    "custom point `{}` output schema mismatch: {err}",
                    self.descriptor.point
                ),
            ));
        }
        Ok(())
    }
}

/// Validates custom-point subscriptions against the host registry, support
/// matrix, and the extension's effective capability grants.
pub(crate) fn validate_custom_point_registry(
    extension_id: &str,
    runtime_kind: &str,
    contribution: &ExtensionContribution,
    grants: &BTreeSet<String>,
    support_matrix: &RuntimeSupportMatrix,
    registry: &BTreeMap<String, CompiledCustomPoint>,
) -> Result<(), ExtensionLoadError> {
    if contribution.custom_points.is_empty() {
        return Ok(());
    }
    if !support_matrix.supports_custom_points {
        return Err(ExtensionLoadError::new(
            extension_id,
            runtime_kind,
            format!("custom points are not supported by runtime `{runtime_kind}`"),
        ));
    }
    if !grants.contains(HOOK_REGISTER) {
        return Err(ExtensionLoadError::new(
            extension_id,
            runtime_kind,
            format!("custom point registration requires capability `{HOOK_REGISTER}`"),
        ));
    }
    for sub in &contribution.custom_points {
        if is_reserved_point_name(&sub.point) {
            return Err(ExtensionLoadError::new(
                extension_id,
                runtime_kind,
                format!(
                    "custom point `{}` collides with a reserved built-in hook or lifecycle event",
                    sub.point
                ),
            ));
        }
        let Some(entry) = registry.get(&sub.point) else {
            return Err(ExtensionLoadError::new(
                extension_id,
                runtime_kind,
                format!("custom point `{}` is not registered by the host", sub.point),
            ));
        };
        if let Some(required) = &entry.descriptor.required_capability
            && !grants.contains(required)
        {
            return Err(ExtensionLoadError::new(
                extension_id,
                runtime_kind,
                format!(
                    "custom point `{}` requires capability `{required}`",
                    sub.point
                ),
            ));
        }
    }
    Ok(())
}

fn parse_gate_verdict(point: &str, extension_id: &str, value: Value) -> Result<Verdict, LoomError> {
    serde_json::from_value::<Verdict>(value).map_err(|err| {
        LoomError::new(
            ErrorKind::InvalidRequest,
            format!(
                "custom point `{point}` gate handler in extension `{extension_id}` returned invalid verdict: {err}"
            ),
        )
    })
}

async fn invoke_with_guards(
    handler: Arc<dyn AbiCustomPointHandler>,
    payload: Value,
    scope: &AbiExecutionScope,
    lease: CallLease,
    timeout: Option<Duration>,
    cancel: &CancellationToken,
) -> Result<Value, LoomError> {
    if cancel.is_cancelled() {
        return Err(LoomError::new(
            ErrorKind::Cancelled,
            "custom point dispatch cancelled",
        ));
    }
    let call_cancel = cancel.child_token();
    let handler_cancel = call_cancel.clone();
    let fut = CURRENT_CUSTOM_POINT_LEASE.scope(lease, async move {
        handler.invoke(payload, scope, handler_cancel).await
    });
    match timeout {
        Some(duration) => tokio::select! {
            _ = cancel.cancelled() => {
                call_cancel.cancel();
                Err(LoomError::new(
                    ErrorKind::Cancelled,
                    "custom point dispatch cancelled",
                ))
            }
            timed = tokio::time::timeout(duration, fut) => match timed {
                Ok(result) => result,
                Err(_) => {
                    call_cancel.cancel();
                    Err(LoomError::new(
                        ErrorKind::Timeout,
                        format!("custom point handler timed out after {} ms", duration.as_millis()),
                    ))
                }
            }
        },
        None => tokio::select! {
            _ = cancel.cancelled() => {
                call_cancel.cancel();
                Err(LoomError::new(
                    ErrorKind::Cancelled,
                    "custom point dispatch cancelled",
                ))
            }
            result = fut => result,
        },
    }
}

impl CompositeExtensionHost {
    pub(crate) fn custom_points_snapshot(&self) -> BTreeMap<String, CompiledCustomPoint> {
        self.custom_points
            .read()
            .expect("composite custom_points lock poisoned")
            .clone()
    }

    /// Registers or replaces a host-owned custom point descriptor.
    ///
    /// Rejects blank names, collisions with closed [`loom_core::HookPoint`] or
    /// built-in lifecycle event names, invalid capability tokens, zero
    /// timeouts, and invalid JSON Schemas.
    pub fn register_custom_point(
        &self,
        descriptor: CustomPointDescriptor,
    ) -> Result<(), LoomError> {
        let compiled = CompiledCustomPoint::compile(descriptor)?;
        self.custom_points
            .write()
            .expect("composite custom_points lock poisoned")
            .insert(compiled.descriptor.point.clone(), compiled);
        Ok(())
    }

    /// Removes (disables) a registered custom point by name, returning the
    /// removed descriptor when present.
    pub fn unregister_custom_point(&self, point: &str) -> Option<CustomPointDescriptor> {
        self.custom_points
            .write()
            .expect("composite custom_points lock poisoned")
            .remove(point)
            .map(|entry| entry.descriptor)
    }

    /// Returns all currently registered custom point descriptors in sorted order.
    pub fn custom_points(&self) -> Vec<CustomPointDescriptor> {
        self.custom_points
            .read()
            .expect("composite custom_points lock poisoned")
            .values()
            .map(|entry| entry.descriptor.clone())
            .collect()
    }

    /// Dispatches a registered custom point to all subscribed handlers in
    /// `HookRegistration::stage` order.
    ///
    /// Enforces input/output JSON Schemas, `once`, per-handler timeout (falling
    /// back to `default_timeout_ms`), cancellation, and short-lived per-call
    /// [`CallLease`] isolation. `GateFailClosed` and `TransformFailClosed` fail
    /// closed on handler or schema errors; `Notify` logs and swallows errors.
    pub async fn dispatch_custom_point(
        &self,
        point: &str,
        mut payload: Value,
        scope: AbiExecutionScope,
        cancel: CancellationToken,
    ) -> Result<CustomPointOutcome, LoomError> {
        let compiled = self
            .custom_points
            .read()
            .expect("composite custom_points lock poisoned")
            .get(point)
            .cloned()
            .ok_or_else(|| {
                LoomError::new(
                    ErrorKind::InvalidRequest,
                    format!("unknown custom point `{point}`"),
                )
            })?;

        compiled.validate_input(&payload)?;

        let current = self
            .active
            .read()
            .expect("composite active lock poisoned")
            .clone();

        // Fast path when no extensions subscribed to this point.
        let has_subscriber = current
            .contributions
            .custom_points()
            .any(|(_, sub)| sub.point == point);
        if !has_subscriber {
            return Ok(match compiled.descriptor.kind {
                CustomPointKind::GateFailClosed => CustomPointOutcome::Allowed,
                CustomPointKind::TransformFailClosed => CustomPointOutcome::Transformed(payload),
                CustomPointKind::Notify => CustomPointOutcome::Notified,
            });
        }

        // Collect all matching extension ids, mint guarded per-call leases, and
        // materialize leased handlers across every adapter generation so RPC
        // and scripting adapters forward the live lease automatically.
        let matching_ext_ids: BTreeSet<String> = current
            .contributions
            .custom_points()
            .filter(|(_, sub)| sub.point == point)
            .map(|(ext_id, _)| ext_id.to_string())
            .collect();
        let (lease_guards, leases) = self.mint_guarded_leases(
            current.generation,
            matching_ext_ids.iter(),
            &scope,
            &format!("custom_point:{point}"),
        );

        let mut scoped_set = loom_ext::abi::ExtensionContributionSet::new();
        for adapter in &current.adapters {
            scoped_set.merge(
                adapter.scoped_contributions(
                    loom_ext::abi::ScopedContributionsRequest::new(scope.clone())
                        .with_leases(leases.clone()),
                ),
            );
        }
        crate::reload::finalize_accepted_contributions(
            &mut scoped_set,
            &current.effective_grants,
            &current.rejected_extension_ids,
        );

        let mut subs: Vec<(usize, String, CustomPointContribution)> = Vec::new();
        let mut per_ext_idx: BTreeMap<String, usize> = BTreeMap::new();
        for (ext_id, sub) in scoped_set.custom_points() {
            if sub.point != point {
                continue;
            }
            let idx = *per_ext_idx
                .entry(ext_id.to_string())
                .and_modify(|n| *n += 1)
                .or_insert(0);
            subs.push((idx, ext_id.to_string(), sub.clone()));
        }
        subs.sort_by_key(|(_, _, sub)| sub.registration.stage);

        let default_timeout = compiled
            .descriptor
            .default_timeout_ms
            .map(Duration::from_millis);

        for (sub_idx, ext_id, sub) in subs {
            let once_key = sub
                .registration
                .once
                .then(|| (ext_id.clone(), point.to_string(), sub_idx));
            if let Some(key) = &once_key
                && current
                    .fired_once_custom_points
                    .lock()
                    .expect("fired_once_custom_points lock poisoned")
                    .contains(key)
            {
                continue;
            }

            if let Some(required) = &compiled.descriptor.required_capability {
                let allowed = current
                    .effective_grants
                    .get(&ext_id)
                    .is_some_and(|grants| grants.contains(required));
                if !allowed {
                    let err = LoomError::new(
                        ErrorKind::Permission,
                        format!(
                            "extension `{ext_id}` lacks capability `{required}` for custom point `{point}`"
                        ),
                    );
                    if compiled.descriptor.kind == CustomPointKind::Notify {
                        warn!(point, extension_id = %ext_id, error = %err.message, "custom point notify denied");
                        continue;
                    }
                    return Err(err);
                }
            }

            let Some(lease) = leases.get(&ext_id).cloned() else {
                continue;
            };
            let timeout = sub.registration.timeout.or(default_timeout);
            let result = invoke_with_guards(
                sub.handler,
                payload.clone(),
                &scope,
                lease,
                timeout,
                &cancel,
            )
            .await;

            match compiled.descriptor.kind {
                CustomPointKind::GateFailClosed => {
                    let value = result?;
                    let verdict = parse_gate_verdict(point, &ext_id, value)?;
                    if let Some(key) = once_key {
                        current
                            .fired_once_custom_points
                            .lock()
                            .expect("fired_once_custom_points lock poisoned")
                            .insert(key);
                    }
                    match verdict {
                        Verdict::Continue => {}
                        Verdict::Deny { reason } | Verdict::Ask { reason } => {
                            drop(lease_guards);
                            return Ok(CustomPointOutcome::Blocked { reason });
                        }
                    }
                }
                CustomPointKind::TransformFailClosed => {
                    let next = result?;
                    compiled.validate_output(&next)?;
                    if let Some(key) = once_key {
                        current
                            .fired_once_custom_points
                            .lock()
                            .expect("fired_once_custom_points lock poisoned")
                            .insert(key);
                    }
                    payload = next;
                }
                CustomPointKind::Notify => match result {
                    Ok(_) => {
                        if let Some(key) = once_key {
                            current
                                .fired_once_custom_points
                                .lock()
                                .expect("fired_once_custom_points lock poisoned")
                                .insert(key);
                        }
                    }
                    Err(err) => {
                        warn!(
                            point,
                            extension_id = %ext_id,
                            error = %err.message,
                            "custom point notify handler failed"
                        );
                    }
                },
            }
        }

        drop(lease_guards);
        Ok(match compiled.descriptor.kind {
            CustomPointKind::GateFailClosed => CustomPointOutcome::Allowed,
            CustomPointKind::TransformFailClosed => CustomPointOutcome::Transformed(payload),
            CustomPointKind::Notify => CustomPointOutcome::Notified,
        })
    }
}
