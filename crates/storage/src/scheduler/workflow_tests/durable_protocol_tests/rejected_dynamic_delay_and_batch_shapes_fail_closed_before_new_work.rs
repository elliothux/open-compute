use super::*;

#[test]
fn rejected_dynamic_delay_and_batch_shapes_fail_closed_before_new_work() {
    let (_temp, store, identity) = setup();
    let limits = WorkflowsConfig::default();
    let run = store
        .claim_workflow(&identity, 0, &limits)
        .unwrap()
        .unwrap();
    assert_eq!(
        store
            .claim_workflow_batch(&run.fence, &[], limits.dispatch_timeout_ms, 0, &limits)
            .unwrap_err()
            .code(),
        ErrorCode::WorkflowStepLimitExceeded
    );
    let mut oversized = (0..17)
        .map(|ordinal| {
            let mut step = do_step(ordinal, json!({"timeout":5}));
            step.batch_first_ordinal = 0;
            step.batch_size = 17;
            step
        })
        .collect::<Vec<_>>();
    assert_eq!(
        store
            .claim_workflow_batch(
                &run.fence,
                &oversized,
                limits.dispatch_timeout_ms,
                0,
                &limits,
            )
            .unwrap_err()
            .code(),
        ErrorCode::WorkflowStepLimitExceeded
    );
    oversized.truncate(2);
    oversized[0].batch_size = 2;
    oversized[1].batch_size = 2;
    oversized[1].ordinal = 3;
    assert_eq!(
        store
            .claim_workflow_batch(
                &run.fence,
                &oversized,
                limits.dispatch_timeout_ms,
                0,
                &limits,
            )
            .unwrap_err()
            .code(),
        ErrorCode::WorkflowSerializationUnsupported
    );

    let dynamic = do_step(
        0,
        json!({"timeout":5,"retries":{"limit":1,"delay":{"dynamic":true}}}),
    );
    let attempt = claim(&store, &run.fence, &dynamic, 0, &limits);
    assert!(matches!(
        store
            .settle_workflow_step(
                &run.fence,
                &attempt,
                WorkflowStepOutcome::Timeout,
                5,
                &limits,
            )
            .unwrap(),
        WorkflowStepResult::ResolveDelay { .. }
    ));
    assert!(matches!(
        store
            .resolve_workflow_delay(
                &run.fence,
                0,
                1,
                WorkflowDelayResolution {
                    failure_code: ErrorCode::WorkflowStepConfigUnsupported,
                    resolved_delay_ms: None,
                },
                5,
                &limits,
            )
            .unwrap(),
        WorkflowStepResult::Failed { ref code }
            if code == "WORKFLOW_STEP_CONFIG_UNSUPPORTED"
    ));
    store.verify_workflow_history(identity.instance_id).unwrap();
}

#[test]
fn rejected_batch_rolls_back_registration_and_replay_side_effects() {
    let (_temp, store, identity) = setup();
    let limits = WorkflowsConfig::default();
    let run = store
        .claim_workflow(&identity, 0, &limits)
        .unwrap()
        .unwrap();
    let batch = [
        do_step(
            0,
            json!({"timeout":5,"retries":{"limit":1,"delay":{"dynamic":true}}}),
        ),
        do_step(1, json!({"timeout":100})),
    ]
    .map(|mut step| {
        step.batch_first_ordinal = 0;
        step.batch_size = 2;
        step.dependencies.clear();
        step
    });
    let claim_batch = |steps: &[WorkflowStepDescriptor], now| {
        store.claim_workflow_batch(&run.fence, steps, limits.dispatch_timeout_ms, now, &limits)
    };
    let mut malformed = batch.clone();
    malformed[1].name_count = 1;
    let mut malformed_shape = batch.clone();
    malformed_shape[1].batch_size = 3;
    let mut mixed_rollback = batch.clone();
    mixed_rollback[1].rollback_step = true;
    for rejected in [malformed, malformed_shape, mixed_rollback] {
        assert_eq!(
            claim_batch(&rejected, 1).unwrap_err().code(),
            ErrorCode::WorkflowNonDeterministic
        );
    }
    let record = || {
        store
            .workflow_instance(identity.instance_id)
            .unwrap()
            .unwrap()
    };
    assert_eq!(record().durable.registered_step_count, 0);
    assert_eq!(
        store
            .workflow_step_result(&run.fence, 0, 1)
            .unwrap_err()
            .code(),
        ErrorCode::WorkflowStepStale
    );

    let mut grants = claim_batch(&batch, 1).unwrap().into_iter();
    let first = attempt(0, grants.next().unwrap());
    let second = attempt(1, grants.next().unwrap());
    let mut conflict = batch.clone();
    conflict[1].name = "other".into();
    let lease = record().run_lease_until_ms;
    assert_eq!(
        claim_batch(&conflict, 6).unwrap_err().code(),
        ErrorCode::WorkflowNonDeterministic
    );
    assert_eq!(record().run_lease_until_ms, lease);
    assert_eq!(record().durable.registered_step_count, 2);
    assert_eq!(record().durable.settled_step_count, 0);
    assert_eq!(
        store
            .workflow_step_result(&run.fence, 0, 6)
            .unwrap_err()
            .code(),
        ErrorCode::WorkflowStepStale
    );

    let mut grants = claim_batch(&batch, 6).unwrap().into_iter();
    assert!(matches!(
        grants.next().unwrap(),
        WorkflowStepGrant::ResolveDelay { attempt: 1, .. }
    ));
    assert_eq!(
        attempt(1, grants.next().unwrap()).step_token,
        second.step_token
    );
    assert_eq!(
        store
            .settle_workflow_step(
                &run.fence,
                &first,
                WorkflowStepOutcome::Success(ONE_VALUE),
                7,
                &limits,
            )
            .unwrap_err()
            .code(),
        ErrorCode::WorkflowStepStale
    );
    store
        .settle_workflow_step(
            &run.fence,
            &second,
            WorkflowStepOutcome::Success(TWO_VALUE),
            7,
            &limits,
        )
        .unwrap();
    assert!(matches!(
        store.workflow_step_result(&run.fence, 0, 7).unwrap(),
        WorkflowStepResult::ResolveDelay { attempt: 1, .. }
    ));
    assert!(matches!(
        store.workflow_step_result(&run.fence, 1, 7).unwrap(),
        WorkflowStepResult::Complete { output_base64: Some(output) } if output == TWO_VALUE
    ));
    store
        .modify_workflow(&identity, WorkflowInstanceAction::Pause, 8, &limits)
        .unwrap();
    assert!(
        claim_batch(&batch, 8)
            .unwrap()
            .iter()
            .all(|grant| matches!(grant, WorkflowStepGrant::Suspended))
    );
    store.yield_workflow(&run.fence, 8).unwrap();
    assert_eq!(record().state, WorkflowState::Paused);
    store
        .modify_workflow(&identity, WorkflowInstanceAction::Resume, 9, &limits)
        .unwrap();
    let resumed = store
        .claim_workflow(&identity, 9, &limits)
        .unwrap()
        .unwrap();
    let grants = store
        .claim_workflow_batch(
            &resumed.fence,
            &batch,
            limits.dispatch_timeout_ms,
            9,
            &limits,
        )
        .unwrap();
    assert!(matches!(
        grants.as_slice(),
        [
            WorkflowStepGrant::ResolveDelay { attempt: 1, .. },
            WorkflowStepGrant::Complete {
                attempt: Some(1),
                ..
            },
        ]
    ));
    assert_eq!(record().durable.settled_step_count, 1);
    store.verify_workflow_history(identity.instance_id).unwrap();
}
