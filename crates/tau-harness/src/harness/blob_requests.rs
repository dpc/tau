//! Separate configured-extension and authenticated UI blob authority.

use super::*;
use crate::blob_worker::BlobWorker;

impl RuntimeIoState {
    /// All producers and readers share the same namespace and admission budget.
    pub(crate) fn blob_worker(
        &mut self,
        root: &std::path::Path,
        limit: tau_proto::BlobSize,
    ) -> Result<&mut BlobWorker, tau_proto::BlobError> {
        if self.blobs.is_none() {
            self.blobs = Some(BlobWorker::start_with_limit(
                root,
                self.tx.clone(),
                limit,
                self.blob_socket.clone(),
            )?);
        }
        self.blobs.as_mut().ok_or(tau_proto::BlobError::Io)
    }
}

impl Harness {
    /// Admits store requests from the authenticated exact-session UI.
    pub(super) fn handle_ui_blob_request(
        &mut self,
        connection: &tau_proto::ConnectionId,
        request: tau_proto::BlobRequest,
    ) {
        use tau_proto::BlobError;
        let id = request.request_id.clone();
        let result = (|| {
            if !self.is_attached_socket_ui(connection)
                || self.session_runtime.storage_mode.is_memory_only()
            {
                return Err(BlobError::Permission);
            }
            let admission = self
                .ui_runtime
                .exact_session_admissions
                .get(connection)
                .ok_or(BlobError::Permission)?;
            if request.expected_session_id != self.session_runtime.current_session_id
                || admission.session_id != request.expected_session_id
                || admission.generation != self.session_runtime.current_session_generation
            {
                return Err(BlobError::SessionMismatch);
            }
            let owner = format!("ui/{connection}/{}", request.expected_session_id);
            self.submit_blob_request(connection, request, owner)
        })();
        if let Err(error) = result {
            self.send_blob_result(
                connection,
                tau_proto::BlobResult {
                    request_id: id,
                    result: Err(error),
                },
            );
        }
    }

    /// Captures exact peer/session authority before bounded asynchronous I/O.
    pub(super) fn handle_blob_request(
        &mut self,
        connection: &tau_proto::ConnectionId,
        request: tau_proto::BlobRequest,
        admission: ExtensionFrameAdmission,
    ) {
        let id = request.request_id.clone();
        let result = self.admit_blob_request(connection, request, admission);
        if let Err(error) = result {
            self.send_blob_result(
                connection,
                tau_proto::BlobResult {
                    request_id: id,
                    result: Err(error),
                },
            );
        }
    }

    fn admit_blob_request(
        &mut self,
        connection: &tau_proto::ConnectionId,
        request: tau_proto::BlobRequest,
        admission: ExtensionFrameAdmission,
    ) -> Result<(), tau_proto::BlobError> {
        use tau_proto::BlobError;
        // Actual harness mode, not session journal persistence, owns this test.
        // No root construction, stat, startup cleanup, or worker I/O precedes
        // it.
        if self.session_runtime.storage_mode.is_memory_only()
            || matches!(request.op, tau_proto::BlobOp::List { .. })
        {
            return Err(BlobError::Permission);
        }
        let entry = self
            .extensions
            .entries
            .get(connection)
            .ok_or(BlobError::Permission)?;
        if admission.session_id != self.session_runtime.current_session_id
            || admission.session_generation != self.session_runtime.current_session_generation
            || request.expected_session_id != admission.session_id
        {
            return Err(BlobError::SessionMismatch);
        }
        let owner = format!("{}/{}", entry.name, request.expected_session_id);
        self.submit_blob_request(connection, request, owner)
    }

    /// Shares bounded worker admission without sharing peer authority.
    fn submit_blob_request(
        &mut self,
        connection: &tau_proto::ConnectionId,
        request: tau_proto::BlobRequest,
        owner: String,
    ) -> Result<(), tau_proto::BlobError> {
        use tau_proto::BlobError;
        if !request.is_bounded()
            || !tau_proto::blob_frame_fits(&HarnessInputMessage::BlobRequest(request.clone()))
        {
            return Err(BlobError::Invalid);
        }
        if self.runtime_io.blob_socket.is_some()
            && matches!(request.op, tau_proto::BlobOp::List { .. })
        {
            return Err(BlobError::Permission);
        }
        let client = self
            .runtime_io
            .sharing
            .as_ref()
            .map(crate::sharing::Lease::client);
        self.runtime_io
            .blob_worker(
                &self.session_runtime.state_dir,
                self.config
                    .accepted_harness_settings
                    .blob_limits
                    .stored_bytes,
            )?
            .submit_live(owner, connection.clone(), request, client)
    }

    /// Routes only a complete bounded directed frame; no bytes enter
    /// publication.
    pub(super) fn send_blob_result(
        &mut self,
        connection: &tau_proto::ConnectionId,
        result: tau_proto::BlobResult,
    ) {
        if (!self.extensions.entries.contains_key(connection)
            && !self.is_attached_socket_ui(connection))
            || self.runtime_io.bus.connection(connection).is_none()
        {
            return;
        }
        let id = result.request_id.clone();
        let mut message = HarnessOutputMessage::BlobResult(Box::new(result));
        if !tau_proto::blob_frame_fits(&message) {
            message = HarnessOutputMessage::BlobResult(Box::new(tau_proto::BlobResult {
                request_id: id,
                result: Err(tau_proto::BlobError::Invalid),
            }));
        }
        let delivered = self
            .runtime_io
            .bus
            .send_to(connection, None, message)
            .is_ok_and(|report| report.delivered_to.contains(connection));
        if !delivered {
            // Never queue another Blob error on the already-full lane.
            // Retiring this exact recipient releases its retained charges and
            // revokes further transfer admission without disturbing other
            // peers.
            self.handle_disconnect(connection);
        }
    }
}
