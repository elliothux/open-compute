use super::*;

#[tokio::test]
async fn resource_fence_wait_timeout_unfence_and_retire() {
    let pins = ResourcePins::new();
    let id = ResourceId::generate();
    let pin = pins.try_pin(id).unwrap();
    assert_eq!(pins.count(id), 1);
    assert_eq!(
        pins.fence_and_wait(id, Duration::from_millis(1))
            .await
            .unwrap_err()
            .code(),
        ErrorCode::ResourceReferenced
    );
    // Timeout releases the failed caller's fence automatically.
    let second = pins.try_pin(id).unwrap();
    assert_eq!(pins.count(id), 2);
    drop(second);
    drop(pin);
    pins.fence_and_wait(id, Duration::from_secs(1))
        .await
        .unwrap();
    assert_eq!(
        pins.try_pin(id).unwrap_err().code(),
        ErrorCode::ResourceNotReady
    );
    pins.retire_fence(id);
    assert_eq!(pins.count(id), 0);
    assert!(format!("{:?}", pins.try_pin(id).unwrap()).contains("ResourcePin"));
}

#[tokio::test]
async fn acquire_fence_timeout_releases_fence_and_allows_try_pin() {
    let pins = ResourcePins::new();
    let id = ResourceId::generate();
    let pin = pins.try_pin(id).unwrap();

    let err = pins
        .acquire_fence(id, Duration::from_millis(5))
        .await
        .unwrap_err();
    assert_eq!(err.code(), ErrorCode::ResourceReferenced);

    let after_timeout = pins.try_pin(id).unwrap();
    assert_eq!(pins.count(id), 2);
    drop(after_timeout);
    drop(pin);

    let fence = pins
        .acquire_fence(id, Duration::from_secs(1))
        .await
        .unwrap();
    assert!(format!("{fence:?}").contains("ResourceFence"));
    assert_eq!(
        pins.try_pin(id).unwrap_err().code(),
        ErrorCode::ResourceNotReady
    );
    drop(fence);
    assert!(pins.try_pin(id).is_ok());
}

#[tokio::test]
async fn cancelled_acquire_fence_future_releases_fence() {
    let pins = ResourcePins::new();
    let id = ResourceId::generate();
    let pin = pins.try_pin(id).unwrap();

    {
        let mut fut = Box::pin(pins.acquire_fence(id, Duration::from_secs(30)));
        let waker = std::task::Waker::noop();
        let mut cx = std::task::Context::from_waker(waker);
        assert!(fut.as_mut().poll(&mut cx).is_pending());
        assert_eq!(
            pins.try_pin(id).unwrap_err().code(),
            ErrorCode::ResourceNotReady
        );
    }

    let next_pin = pins.try_pin(id).unwrap();
    drop(next_pin);
    drop(pin);
}

#[tokio::test]
async fn concurrent_second_fence_stays_active_when_first_times_out() {
    let pins = ResourcePins::new();
    let id = ResourceId::generate();
    let pin = pins.try_pin(id).unwrap();

    let first = pins.acquire_fence(id, Duration::from_millis(10));
    let second = pins.acquire_fence(id, Duration::from_secs(2));
    let pins_for_drop = pins.clone();
    let releaser = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(40)).await;
        // First deleter timed out, but second deleter's fence must still block new pins.
        assert_eq!(
            pins_for_drop.try_pin(id).unwrap_err().code(),
            ErrorCode::ResourceNotReady
        );
        drop(pin);
    });

    let (first_res, second_res) = tokio::join!(first, second);
    releaser.await.unwrap();
    assert_eq!(first_res.unwrap_err().code(), ErrorCode::ResourceReferenced);
    let second_fence = second_res.unwrap();
    assert_eq!(
        pins.try_pin(id).unwrap_err().code(),
        ErrorCode::ResourceNotReady
    );
    drop(second_fence);
    assert!(pins.try_pin(id).is_ok());
}
