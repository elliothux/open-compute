use super::*;

impl VersionController<'_> {
    pub(super) async fn stage_and_validate_reserved_workflows(
        &self,
        request: &CreateVersionRequest,
        version: &VersionRecord,
        repo: &WorkerRepository<'_>,
    ) -> Result<Vec<open_compute_storage::workflows::WorkflowVersion>, PlatformError> {
        let workflows = WorkflowRepository::new(self.storage.db());
        let mut staged = Vec::with_capacity(self.workflow_reservations.len());
        for reservation in &self.workflow_reservations {
            let Some(class_name) = reservation.definition.reserved_class_name.as_deref() else {
                self.reject_and_release_workflows(request, version, &staged, workflows);
                let _ = repo.mark_rejected(
                    version.id,
                    VersionState::Validating,
                    ErrorCode::WorkflowVersionNotReady,
                    request.now_ms,
                );
                return Err(invariant());
            };
            let workflow = match workflows.stage_reserved_version(
                request.instance_id,
                reservation.definition.id,
                version.id,
                class_name,
                reservation,
                request.now_ms,
            ) {
                Ok(workflow) => workflow,
                Err(error) => {
                    self.reject_and_release_workflows(request, version, &staged, workflows);
                    let code = if matches!(
                        error.code(),
                        ErrorCode::WorkflowNameConflict | ErrorCode::ResourceReferenced
                    ) {
                        error.code()
                    } else {
                        ErrorCode::WorkflowVersionNotReady
                    };
                    let _ = repo.mark_rejected(
                        version.id,
                        VersionState::Validating,
                        code,
                        request.now_ms,
                    );
                    return Err(error);
                }
            };
            if workflow.state == VersionState::Rejected {
                staged.push(workflow);
                self.reject_and_release_workflows(request, version, &staged, workflows);
                repo.mark_rejected(
                    version.id,
                    VersionState::Validating,
                    ErrorCode::WorkflowVersionNotReady,
                    request.now_ms,
                )?;
                return Err(PlatformError::new(
                    ErrorCode::WorkflowVersionNotReady,
                    "Workflow class validation previously failed",
                ));
            }
            staged.push(workflow);
        }
        for workflow in &staged {
            if workflow.state == VersionState::Ready {
                continue;
            }
            if let Err(error) = self
                .validator
                .validate_workflow(workflow.target.clone())
                .await
            {
                let deterministic = matches!(
                    error.code(),
                    ErrorCode::WorkflowVersionNotReady
                        | ErrorCode::ArtifactIntegrityError
                        | ErrorCode::WorkflowInvariantViolation
                );
                self.reject_and_release_workflows(request, version, &staged, workflows);
                let rejection_code = if deterministic {
                    ErrorCode::WorkflowVersionNotReady
                } else {
                    error.code()
                };
                repo.mark_rejected(
                    version.id,
                    VersionState::Validating,
                    rejection_code,
                    request.now_ms,
                )?;
                return Err(if deterministic {
                    PlatformError::new(
                        ErrorCode::WorkflowVersionNotReady,
                        "real workerd validation rejected a Workflow class",
                    )
                } else {
                    error
                });
            }
        }
        Ok(staged)
    }

    pub(super) fn reject_and_release_workflows(
        &self,
        request: &CreateVersionRequest,
        version: &VersionRecord,
        staged: &[open_compute_storage::workflows::WorkflowVersion],
        workflows: WorkflowRepository<'_>,
    ) {
        let mut seen = HashSet::with_capacity(staged.len());
        let reject_ids: Vec<_> = staged
            .iter()
            .filter(|workflow| workflow.target.worker_version_id == version.id)
            .map(|workflow| workflow.target.workflow_version_id)
            .filter(|id| seen.insert(*id))
            .collect();
        let _ = workflows.reject_and_tombstone_versions_batch(
            request.instance_id,
            &reject_ids,
            &self.workflow_reservations,
            request.now_ms,
        );
    }

    pub(super) fn release_unused_workflow_reservations(&self, request: &CreateVersionRequest) {
        let workflows = WorkflowRepository::new(self.storage.db());
        for reservation in &self.workflow_reservations {
            let _ = workflows.release_definition_reservation(
                request.instance_id,
                reservation,
                request.now_ms,
            );
        }
    }
}
