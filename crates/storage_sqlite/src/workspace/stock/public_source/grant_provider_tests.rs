use super::*;
use radroots_storage::inventory::InventoryCheckpointRef;

async fn inventory_checkpoint(r: &Rig) -> InventoryCheckpointRef {
    r.store
        .stock_authority(r.enrollment.input().clone(), r.enrollment.proof())
        .await
        .unwrap()
        .inventory_checkpoint()
        .unwrap()
}

fn prepared_grant(r: &Rig, principal: String, expires: u64) -> StockGrantEnrollment {
    StockGrantEnrollment::prepare(
        &SellerAuthoritySelection::from_attachment(r.enrollment.input()),
        principal,
        UnixSeconds::new(expires).unwrap(),
        StockGrantScope::full_inventory(),
    )
    .unwrap()
}

#[tokio::test]
async fn grant_enrollment_rechecks_expiry_and_time_reversal_after_protection() {
    let mut r = Rig::new().await;
    let grant = prepared_grant(&r, "short-lived-device".into(), 160);
    let provider = reopen(&mut r).await;
    let minimum = inventory_checkpoint(&r).await;
    let proof = r.enrollment.proof();

    r.clock.0.store(160, Ordering::SeqCst);
    assert_eq!(
        r.store
            .enroll_stock_grant(r.binding.clone(), minimum, proof, &grant)
            .await,
        Err(WorkspaceError::InvalidInput)
    );
    assert_eq!(inventory_checkpoint(&r).await, minimum);

    let mut raw = database(&r).await;
    for (time, expected) in [
        (152, WorkspaceError::Unavailable),
        (160, WorkspaceError::GrantExpired),
    ] {
        r.clock.0.store(155, Ordering::SeqCst);
        provider.gate.arm(Direction::Wrap, r.authority_schema(), 1);
        let mut pending =
            Box::pin(
                r.store
                    .enroll_stock_grant(r.binding.clone(), minimum, proof, &grant),
            );
        assert!(futures::poll!(pending.as_mut()).is_pending());
        provider.gate.entered();
        r.clock.0.store(time, Ordering::SeqCst);
        provider.gate.release();
        assert_eq!(pending.await, Err(expected));
        assert_eq!(inventory_checkpoint(&r).await, minimum);
        let counts: (i64, i64) = sqlx::query_as(
            "SELECT (SELECT count(*) FROM stock_grants),(SELECT count(*) FROM stock_grant_changes)",
        )
        .fetch_one(&mut raw)
        .await
        .unwrap();
        assert_eq!(counts, (1, 0));
    }
    raw.close().await.unwrap();

    r.clock.0.store(155, Ordering::SeqCst);
    let StockGrantOutcome::Committed(receipt) = r
        .store
        .enroll_stock_grant(r.binding.clone(), minimum, proof, &grant)
        .await
        .unwrap()
    else {
        panic!("verified grant must commit once the clock is restored");
    };
    assert_eq!(receipt.transaction_id(), grant.transaction_id());
    assert_eq!(receipt.grant_id(), grant.input().grant_id());
    assert_eq!(
        inventory_checkpoint(&r).await.authorization(),
        Some(receipt.authorization())
    );
    r.store.close().await.unwrap();
}

#[tokio::test]
async fn grant_replay_rechecks_time_and_the_original_receipt_after_authenticated_opening() {
    let mut r = Rig::new().await;
    let grant = prepared_grant(&r, "replay-device".into(), 250);
    let initial = inventory_checkpoint(&r).await;
    let receipt = r
        .store
        .enroll_stock_grant(r.binding.clone(), initial, r.enrollment.proof(), &grant)
        .await
        .unwrap();
    assert!(matches!(receipt, StockGrantOutcome::Committed(_)));
    let provider = reopen(&mut r).await;
    let minimum = inventory_checkpoint(&r).await;
    let proof = r.enrollment.proof();
    let replay = || {
        r.store
            .enroll_stock_grant(r.binding.clone(), minimum, proof, &grant)
    };

    r.clock.0.store(155, Ordering::SeqCst);
    provider.gate.arm(
        Direction::Unwrap,
        "radroots.seller_stock.grant_change.v1",
        0,
    );
    let mut pending = Box::pin(replay());
    assert!(futures::poll!(pending.as_mut()).is_pending());
    provider.gate.entered();
    r.clock.0.store(152, Ordering::SeqCst);
    provider.gate.release();
    assert_eq!(pending.await, Err(WorkspaceError::Unavailable));

    r.clock.0.store(155, Ordering::SeqCst);
    let mut raw = database(&r).await;
    let transaction = grant.transaction_id();
    let original: Vec<u8> =
        sqlx::query_scalar("SELECT protected FROM stock_grant_changes WHERE transaction_id=?")
            .bind(transaction.as_bytes().as_slice())
            .fetch_one(&mut raw)
            .await
            .unwrap();
    provider.gate.arm(
        Direction::Unwrap,
        "radroots.seller_stock.grant_change.v1",
        0,
    );
    let mut pending = Box::pin(replay());
    assert!(futures::poll!(pending.as_mut()).is_pending());
    provider.gate.entered();
    let changed = sqlx::query("UPDATE stock_grant_changes SET protected=? WHERE transaction_id=?")
        .bind(b"synthetic replacement receipt".as_slice())
        .bind(transaction.as_bytes().as_slice())
        .execute(&mut raw)
        .await
        .unwrap();
    provider.gate.release();
    assert_eq!(changed.rows_affected(), 1);
    assert_eq!(pending.await, Err(WorkspaceError::RecoveryRequired));
    let restored = sqlx::query("UPDATE stock_grant_changes SET protected=? WHERE transaction_id=?")
        .bind(original)
        .bind(transaction.as_bytes().as_slice())
        .execute(&mut raw)
        .await
        .unwrap();
    assert_eq!(restored.rows_affected(), 1);
    raw.close().await.unwrap();

    assert_eq!(replay().await.unwrap(), receipt);
    assert_eq!(inventory_checkpoint(&r).await, minimum);
    r.store.close().await.unwrap();
}

#[tokio::test]
async fn retained_grant_capacity_counts_revocations_after_reopen() {
    let mut r = Rig::new().await;
    let first = prepared_grant(&r, "first-device".into(), 250);
    let mut minimum = inventory_checkpoint(&r).await;
    for ordinal in 1..64 {
        let next;
        let grant = if ordinal == 1 {
            &first
        } else {
            next = prepared_grant(&r, format!("device-{ordinal}"), 250);
            &next
        };
        let StockGrantOutcome::Committed(receipt) = r
            .store
            .enroll_stock_grant(r.binding.clone(), minimum, r.enrollment.proof(), grant)
            .await
            .unwrap()
        else {
            panic!("owner and 63 device records must fit");
        };
        minimum = inventory_checkpoint(&r).await;
        assert_eq!(minimum.authorization(), Some(receipt.authorization()));
        assert_eq!(receipt.authorization().generation().get(), ordinal + 1);
    }
    let extra = prepared_grant(&r, "one-too-many".into(), 250);
    assert_eq!(
        r.store
            .enroll_stock_grant(r.binding.clone(), minimum, r.enrollment.proof(), &extra)
            .await,
        Err(WorkspaceError::Capacity)
    );
    assert_eq!(inventory_checkpoint(&r).await, minimum);
    let revoke = radroots_domain::TransactionId::from_bytes([93; 32]);
    let result = r
        .store
        .revoke_stock_grant(
            r.binding.clone(),
            minimum,
            r.enrollment.proof(),
            revoke,
            first.input().grant_id(),
        )
        .await
        .unwrap();
    let StockGrantOutcome::Committed(receipt) = result else {
        panic!("retained entries must still permit normal revocation");
    };
    assert_eq!(receipt.authorization().generation().get(), 65);
    let _provider = reopen(&mut r).await;
    let current = inventory_checkpoint(&r).await;
    assert_eq!(current.authorization(), Some(receipt.authorization()));
    assert_eq!(
        r.store
            .enroll_stock_grant(r.binding.clone(), current, r.enrollment.proof(), &extra)
            .await,
        Err(WorkspaceError::Capacity)
    );
    assert_eq!(inventory_checkpoint(&r).await, current);
    r.store.close().await.unwrap();
}
