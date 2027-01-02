//! Consolidated integration test binary for `loom-ext-host`.

mod abi_enforcement;
mod capability_enforcement;
mod composite_host;
mod job_runtime_hygiene;
mod lease_and_rollback;
mod metadata_and_leases;
mod orchestration;
mod prepared_reload;
mod reload_safety;
mod static_lease_isolation;
mod timer_and_collab_router;
mod ui_service_isolation;
