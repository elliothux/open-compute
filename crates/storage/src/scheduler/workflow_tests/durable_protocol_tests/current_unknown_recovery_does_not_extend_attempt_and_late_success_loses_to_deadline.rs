use super::*;

#[test]
fn current_unknown_recovery_does_not_extend_attempt_and_late_success_loses_to_deadline() {
    let (_temp, store, identity) = setup();
    let limits = WorkflowsConfig {
        lease_ms: 100,
        heartbeat_ms: 20,
        recovery_backoff_ms: 10,
        ..WorkflowsConfig::default()
    };
    let run = store
        .claim_workflow(&identity, 0, &limits)
        .unwrap()
        .unwrap();
    let action = do_step(0, json!({"timeout":200,"retries":{"limit":0,"delay":0}}));
    let old = claim(&store, &run.fence, &action, 1, &limits);
    assert_eq!(store.recover_workflows(101, &limits, 10).unwrap(), 1);
    let next = store
        .claim_workflow(&identity, 111, &limits)
        .unwrap()
        .unwrap();
    let grants = store
        .claim_workflow_batch(
            &next.fence,
            std::slice::from_ref(&action),
            300000,
            111,
            &limits,
        )
        .unwrap();
    assert!(matches!(
        &grants[0],
        WorkflowStepGrant::Run {
            attempt: 1,
            remaining_ms: 90,
            ..
        }
    ));
    let new = attempt(0, grants.into_iter().next().unwrap());
    assert_ne!(new.step_token, old.step_token);
    assert_eq!(
        store
            .settle_workflow_step(
                &next.fence,
                &old,
                WorkflowStepOutcome::Success(ONE_VALUE),
                112,
                &limits
            )
            .unwrap_err()
            .code(),
        ErrorCode::WorkflowStepStale
    );
    assert!(
        matches!(store.settle_workflow_step(&next.fence,&new,WorkflowStepOutcome::Success(TWO_VALUE),201,&limits).unwrap(),WorkflowStepResult::Failed {code} if code=="WORKFLOW_STEP_TIMEOUT")
    );
    store.verify_workflow_history(identity.instance_id).unwrap();
}

#[test]
fn recovered_batch_times_out_expired_attempt_without_replacing_live_sibling() {
    let (_temp, store, identity) = setup();
    let limits = WorkflowsConfig {
        lease_ms: 100,
        heartbeat_ms: 20,
        recovery_backoff_ms: 10,
        ..WorkflowsConfig::default()
    };
    let batch = [
        json!({"timeout":105,"retries":{"limit":0,"delay":0}}),
        json!({"timeout":200,"retries":{"limit":0,"delay":0}}),
        json!({"timeout":105,"retries":{"limit":1,"delay":{"dynamic":true}}}),
        json!({"timeout":105,"retries":{"limit":1,"delay":10}}),
    ];
    let batch: Vec<_> = batch
        .into_iter()
        .enumerate()
        .map(|(ordinal, config)| {
            let mut step = do_step(ordinal as u32, config);
            step.batch_first_ordinal = 0;
            step.batch_size = 4;
            step.dependencies.clear();
            step
        })
        .collect();
    let old_run = store
        .claim_workflow(&identity, 0, &limits)
        .unwrap()
        .unwrap();
    let mut old = store
        .claim_workflow_batch(
            &old_run.fence,
            &batch,
            limits.dispatch_timeout_ms,
            1,
            &limits,
        )
        .unwrap()
        .into_iter();
    let expired = attempt(0, old.next().unwrap());
    let sibling = attempt(1, old.next().unwrap());

    assert_eq!(store.recover_workflows(101, &limits, 10).unwrap(), 1);
    let run = store
        .claim_workflow(&identity, 111, &limits)
        .unwrap()
        .unwrap();
    assert_eq!(
        store
            .claim_workflow_batch(
                &old_run.fence,
                &batch,
                limits.dispatch_timeout_ms,
                111,
                &limits
            )
            .unwrap_err()
            .code(),
        ErrorCode::WorkflowRunStale
    );
    let mut grants = store
        .claim_workflow_batch(&run.fence, &batch, limits.dispatch_timeout_ms, 111, &limits)
        .unwrap()
        .into_iter();
    assert!(matches!(grants.next().unwrap(), WorkflowStepGrant::Failed));
    let grant = grants.next().unwrap();
    assert!(matches!(
        grant,
        WorkflowStepGrant::Run {
            attempt: 1,
            remaining_ms: 90,
            ..
        }
    ));
    assert!(matches!(
        grants.next().unwrap(),
        WorkflowStepGrant::ResolveDelay { attempt: 1, .. }
    ));
    assert!(matches!(
        grants.next().unwrap(),
        WorkflowStepGrant::Suspended
    ));
    let live = attempt(1, grant);
    assert_ne!(live.step_token, sibling.step_token);
    for stale in [expired, sibling] {
        assert_eq!(
            store
                .settle_workflow_step(
                    &run.fence,
                    &stale,
                    WorkflowStepOutcome::Success(ONE_VALUE),
                    112,
                    &limits
                )
                .unwrap_err()
                .code(),
            ErrorCode::WorkflowStepStale
        );
    }
    store
        .settle_workflow_step(
            &run.fence,
            &live,
            WorkflowStepOutcome::Success(TWO_VALUE),
            112,
            &limits,
        )
        .unwrap();
    assert!(matches!(
        store.workflow_step_result(&run.fence, 0, 112).unwrap(),
        WorkflowStepResult::Failed { code } if code == "WORKFLOW_STEP_TIMEOUT"
    ));
    assert!(matches!(
        store.workflow_step_result(&run.fence, 1, 112).unwrap(),
        WorkflowStepResult::Complete { output_base64: Some(output) } if output == TWO_VALUE
    ));
    assert!(matches!(
        store.workflow_step_result(&run.fence, 2, 112).unwrap(),
        WorkflowStepResult::ResolveDelay { attempt: 1, code, .. } if code == "WORKFLOW_STEP_TIMEOUT"
    ));
    assert!(matches!(
        store.workflow_step_result(&run.fence, 3, 112).unwrap(),
        WorkflowStepResult::Suspended
    ));
    let steps = store.workflow_steps(identity.instance_id, None, 4).unwrap();
    assert_eq!(steps[3].state, "retry_wait");
    assert_eq!(steps[3].due_at_ms, Some(121));
    store.verify_workflow_history(identity.instance_id).unwrap();
}
