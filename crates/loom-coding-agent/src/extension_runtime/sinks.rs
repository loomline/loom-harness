//! Bridge trait implementations for the extension runtime.

use loom_core::LoomError;
use loom_ext::{
    Generation, JobInfo, ModelCompleteRequest, ModelJobSink, RuntimeInputRequest, RuntimeInputSink,
};

use super::{ExtensionRuntime, PendingRequest, lock};

impl RuntimeInputSink for ExtensionRuntime {
    fn request_input(
        &self,
        extension_id: &str,
        generation: Generation,
        request: RuntimeInputRequest,
    ) -> Result<String, LoomError> {
        let request_id = self.allocate_request_id();
        lock(&self.inner.pending_requests).push_back(PendingRequest {
            request_id: request_id.clone(),
            extension_id: extension_id.to_string(),
            generation,
            request,
        });
        Ok(request_id)
    }

    fn flush(&self) {
        self.flush_inner();
    }
}

impl ModelJobSink for ExtensionRuntime {
    fn submit_model_complete(
        &self,
        extension_id: &str,
        generation: Generation,
        request: ModelCompleteRequest,
    ) -> Result<String, LoomError> {
        ExtensionRuntime::submit_model_complete(self, extension_id, generation, request)
    }

    fn cancel_job(
        &self,
        extension_id: &str,
        generation: Generation,
        job_id: &str,
    ) -> Result<bool, LoomError> {
        ExtensionRuntime::cancel_job(self, extension_id, generation, job_id)
    }

    fn job_status(
        &self,
        extension_id: &str,
        generation: Generation,
        job_id: &str,
    ) -> Result<Option<JobInfo>, LoomError> {
        ExtensionRuntime::job_status(self, extension_id, generation, job_id)
    }

    fn list_jobs(
        &self,
        extension_id: &str,
        generation: Generation,
    ) -> Result<Vec<JobInfo>, LoomError> {
        ExtensionRuntime::list_jobs(self, extension_id, generation)
    }
}
