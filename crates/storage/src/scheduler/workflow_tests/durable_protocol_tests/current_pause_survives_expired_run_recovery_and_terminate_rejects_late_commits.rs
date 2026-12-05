use super::*;

#[test]
fn current_pause_survives_expired_run_recovery_and_terminate_rejects_late_commits() {
    let (_temp, store, identity) = setup();
    let limits = WorkflowsConfig::default();
    let run = store
        .claim_workflow(&identity, 0, &limits)
        .unwrap()
        .unwrap();
    let step = do_step(0, json!({"timeout":100,"retries":{"limit":0,"delay":0}}));
    let grant = claim(&store, &run.fence, &step, 1, &limits);
    store
        .modify_workflow(&identity, WorkflowInstanceAction::Pause, 2, &limits)
        .unwrap();
    let after = i64::try_from(limits.lease_ms).unwrap() + 2;
    store.recover_workflows(after, &limits, 10).unwrap();
    assert_eq!(
        store
            .workflow_instance(identity.instance_id)
            .unwrap()
            .unwrap()
            .state,
        WorkflowState::Paused
    );
    store.maintain_workflow_due(after, &limits, 10).unwrap();
    assert_eq!(
        store
            .workflow_instance(identity.instance_id)
            .unwrap()
            .unwrap()
            .state,
        WorkflowState::Paused
    );
    store
        .modify_workflow(&identity, WorkflowInstanceAction::Resume, after, &limits)
        .unwrap();
    let run = store
        .claim_workflow(&identity, after, &limits)
        .unwrap()
        .unwrap();
    assert!(
        matches!(store.workflow_step_result(&run.fence,0,after).unwrap(),WorkflowStepResult::Failed{code} if code=="WORKFLOW_STEP_TIMEOUT")
    );
    let next = do_step(1, json!({"timeout":100}));
    let next_grant = claim(&store, &run.fence, &next, after, &limits);
    store
        .modify_workflow(
            &identity,
            WorkflowInstanceAction::Terminate,
            after + 1,
            &limits,
        )
        .unwrap();
    assert_eq!(
        store
            .settle_workflow_step(
                &run.fence,
                &next_grant,
                WorkflowStepOutcome::Success(ONE_VALUE),
                after + 2,
                &limits
            )
            .unwrap_err()
            .code(),
        ErrorCode::WorkflowRunStale
    );
    assert_eq!(
        store
            .settle_workflow_step(
                &run.fence,
                &grant,
                WorkflowStepOutcome::Success(ONE_VALUE),
                after + 2,
                &limits
            )
            .unwrap_err()
            .code(),
        ErrorCode::WorkflowRunStale
    );
    assert!(
        store
            .claim_workflow(&identity, after + 2, &limits)
            .unwrap()
            .is_none()
    );
    let record = store
        .workflow_instance(identity.instance_id)
        .unwrap()
        .unwrap();
    assert_eq!(record.state, WorkflowState::Terminated);
    assert!(record.run_token.is_none());
    assert!(record.durable.next_wake_at_ms.is_none());
    store.verify_workflow_history(identity.instance_id).unwrap();
}

#[test]
fn resuming_paused_waits_settles_only_due_steps_and_termination_preserves_history() {
    let (_temp, store, identity) = setup();
    let limits = WorkflowsConfig::default();
    let mut neighbor = identity.clone();
    neighbor.instance_id = WorkflowInstanceId::generate();
    neighbor.external_instance_id = "neighbor".into();
    neighbor.creation_nonce = token().unwrap();
    neighbor.creation_operation_id = WorkflowOperationId::generate();
    neighbor.creation_batch_id = neighbor.creation_operation_id;
    let read = |id| store.workflow_instance(id).unwrap().unwrap();
    let retention = read(identity.instance_id).durable.retention;
    store
        .insert_workflow(&neighbor, NULL_VALUE, Some(&retention), &limits)
        .unwrap();

    let batch = [(0, 10), (1, 100)].map(|(ordinal, duration)| {
        let mut step = descriptor(
            ordinal,
            WorkflowStepKind::Sleep,
            json!({"duration":duration}),
        );
        step.batch_first_ordinal = 0;
        step.batch_size = 2;
        step.dependencies.clear();
        step
    });
    for instance in [&identity, &neighbor] {
        let run = store.claim_workflow(instance, 0, &limits).unwrap().unwrap();
        let grants = store
            .claim_workflow_batch(&run.fence, &batch, limits.dispatch_timeout_ms, 1, &limits)
            .unwrap();
        assert!(
            grants
                .iter()
                .all(|grant| matches!(grant, WorkflowStepGrant::Suspended))
        );
        store.yield_workflow(&run.fence, 1).unwrap();
    }
    assert_eq!(read(identity.instance_id).state, WorkflowState::Waiting);
    store
        .modify_workflow(&identity, WorkflowInstanceAction::Pause, 2, &limits)
        .unwrap();

    let mut stale = identity.clone();
    stale.instance_generation += 1;
    assert_eq!(
        store
            .modify_workflow(&stale, WorkflowInstanceAction::Terminate, 11, &limits)
            .unwrap_err()
            .code(),
        ErrorCode::WorkflowRunStale
    );
    let paused = read(identity.instance_id);
    assert_eq!(paused.state, WorkflowState::Paused);
    assert_eq!(paused.durable.settled_step_count, 0);
    store
        .modify_workflow(&identity, WorkflowInstanceAction::Resume, 11, &limits)
        .unwrap();
    let resumed = read(identity.instance_id);
    assert_eq!(resumed.state, WorkflowState::Waiting);
    assert_eq!(resumed.durable.settled_step_count, 1);
    assert_eq!(resumed.durable.next_wake_at_ms, Some(101));
    store
        .modify_workflow(&identity, WorkflowInstanceAction::Terminate, 12, &limits)
        .unwrap();
    let terminated = read(identity.instance_id);
    assert_eq!(terminated.state, WorkflowState::Terminated);
    assert_eq!(terminated.terminal_at_ms, Some(12));
    let expires = terminated.durable.expires_at_ms.unwrap();
    assert_eq!(expires, 3_600_012);
    for (now, code) in [
        (expires - 1, ErrorCode::WorkflowInstanceStateConflict),
        (expires, ErrorCode::WorkflowInstanceNotFound),
    ] {
        assert_eq!(
            store
                .modify_workflow(&identity, WorkflowInstanceAction::Terminate, now, &limits)
                .unwrap_err()
                .code(),
            code
        );
    }
    assert_eq!(
        read(identity.instance_id).durable.expires_at_ms,
        Some(expires)
    );

    let conn = store.lock().unwrap();
    for (id, expected) in [
        (
            identity.instance_id,
            [("complete", None, None), ("cancelled", None, Some(12))],
        ),
        (
            neighbor.instance_id,
            [("waiting", Some(11), None), ("waiting", Some(101), None)],
        ),
    ] {
        let mut stmt = conn
            .prepare(
                "SELECT state, due_at_ms, cancelled_at_ms FROM workflow_steps
             WHERE instance_id=?1 ORDER BY ordinal",
            )
            .unwrap();
        let rows = stmt
            .query_map([id.to_string()], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, Option<i64>>(1)?,
                    row.get::<_, Option<i64>>(2)?,
                ))
            })
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert_eq!(
            rows,
            expected.map(|(state, due, cancelled)| (state.to_owned(), due, cancelled))
        );
    }
    drop(conn);
    assert_eq!(read(neighbor.instance_id).state, WorkflowState::Waiting);
    for instance in [identity, neighbor] {
        store.verify_workflow_history(instance.instance_id).unwrap();
    }
}
