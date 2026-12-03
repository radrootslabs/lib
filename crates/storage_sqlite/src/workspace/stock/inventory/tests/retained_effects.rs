//! Compare original inventory data with effects reconstructed by its owner.
use super::*;
use radroots_domain::stock::StockTicks;

#[cfg(test)]
pub(in crate::workspace::stock) async fn verify_retained_effects(
    connection: &mut SqliteConnection,
    input: &AttachmentInput,
    crypto: &WorkspaceCrypto,
    binding: &WorkspaceBinding,
    operation: OperationId,
    other_pool: PoolId,
) {
    let catalog: i64 = sqlx::query_scalar("PRAGMA user_version")
        .fetch_one(&mut *connection)
        .await
        .unwrap();
    assert_eq!(catalog, schema::CURRENT);
    let retained = read_operation(connection, input, crypto, binding, operation)
        .await
        .unwrap()
        .unwrap();
    let frame = super::super::ledger::read(connection, input, crypto, operation)
        .await
        .unwrap()
        .unwrap();
    let (request, mut decoded) = decode_operation(&frame.body, catalog).unwrap();
    let (planned, quantity, kind) =
        plan_effect(request.command(), decoded.before, StockTicks::ZERO).unwrap();
    assert_eq!(retained.receipt.pool(), planned);
    assert!(decoded.mapping.is_none());
    let invalid = Err(OperationError::RecoveryRequired);
    decoded
        .validate_effect(catalog, &request, operation, planned, None)
        .unwrap();
    assert_eq!(
        decoded.validate_effect(
            catalog,
            &request,
            OperationId::from_bytes([0x44; 32]),
            planned,
            None
        ),
        invalid
    );
    let distinct_pool = PoolSnapshot::new(
        other_pool,
        planned.unit(),
        planned.balances(),
        planned.version(),
    );
    assert_eq!(
        decoded.validate_effect(catalog, &request, operation, distinct_pool, None),
        invalid
    );
    let revision = decoded.revision;
    let previous = decoded.previous_head;
    decoded.revision = Sequence::new(0).unwrap();
    assert_eq!(
        decoded.validate_effect(catalog, &request, operation, planned, None),
        invalid
    );
    decoded.revision = Sequence::new(1).unwrap();
    decoded.previous_head = Some(CheckpointDigest::from_bytes([0x45; 32]));
    assert_eq!(
        decoded.validate_effect(catalog, &request, operation, planned, None),
        invalid
    );
    decoded.revision = revision;
    decoded.previous_head = previous;
    let version = decoded.version;
    decoded.version = 0;
    assert_eq!(
        decoded.validate_effect(catalog, &request, operation, planned, None),
        invalid
    );
    decoded.version = record_version(2).unwrap();
    decoded.before = Some(planned);
    assert_eq!(
        decoded.validate_effect(2, &request, operation, planned, None),
        invalid
    );
    decoded.before = None;
    decoded.version = version;
    decoded
        .validate_effect(catalog, &request, operation, planned, None)
        .unwrap();

    let pool = read_pool(connection, input, crypto, planned.id())
        .await
        .unwrap()
        .unwrap();
    let clear = crypto
        .open_stock_record(input, "pool", planned.id().as_bytes(), &pool.protected)
        .await
        .unwrap();
    let mut stored_pool: PoolDecode = clear
        .expose_secret(|bytes| super::super::closed_record(bytes))
        .unwrap();
    let pool_revision = pool.pool.version().get() as i64;
    assert_eq!(
        stored_pool.view(planned.id(), pool_revision).unwrap(),
        pool.view
    );
    for (id, revision) in [
        (other_pool, pool_revision),
        (planned.id(), 0),
        (planned.id(), pool_revision + 1),
    ] {
        assert_eq!(
            stored_pool.view(id, revision).unwrap_err(),
            OperationError::RecoveryRequired
        );
    }
    stored_pool.version = 0;
    assert_eq!(
        stored_pool.view(planned.id(), pool_revision).unwrap_err(),
        OperationError::RecoveryRequired
    );
    stored_pool.version = 1;
    for label in ["é".repeat(81), "control\tlabel".into()] {
        stored_pool.label = label;
        assert_eq!(
            stored_pool.view(planned.id(), pool_revision).unwrap_err(),
            OperationError::RecoveryRequired
        );
    }
    stored_pool.label = "é".repeat(80);
    assert_eq!(
        stored_pool
            .view(planned.id(), pool_revision)
            .unwrap()
            .label(),
        stored_pool.label
    );

    let id = decoded.movement.unwrap();
    let movement = retained.movement_protected.unwrap();
    let clear = crypto
        .open_stock_record_for_catalog(input, "movement", &id, catalog, &movement)
        .await
        .unwrap();
    let original = || {
        clear
            .expose_secret(|bytes| super::super::closed_record::<Movement>(bytes))
            .unwrap()
    };
    let expected = Movement {
        version,
        operation,
        digest: retained.digest,
        pool: planned.id(),
        quantity,
        kind,
    };
    original().validate(&expected).unwrap();
    for changed in [
        Movement {
            version: 0,
            ..original()
        },
        Movement {
            operation: OperationId::from_bytes([0x46; 32]),
            ..original()
        },
        Movement {
            digest: CommandDigest::from_bytes([0x47; 32]),
            ..original()
        },
        Movement {
            pool: other_pool,
            ..original()
        },
        Movement {
            quantity: StockTicks::new(quantity.get() + 1).unwrap(),
            ..original()
        },
        Movement {
            kind: MovementKind::Removed,
            ..original()
        },
    ] {
        assert_eq!(changed.validate(&expected), invalid);
    }
    let zero = Movement {
        quantity: StockTicks::ZERO,
        ..original()
    };
    assert_eq!(zero.validate(&zero), invalid);

    frame.confirm_frame(connection).await.unwrap();
    assert_eq!(frame.confirm_movements(connection, &[]).await, invalid);
    let witness = super::super::ledger::MovementWitness {
        id,
        pool: planned.id(),
        grant: frame.header.actor.grant_id().unwrap(),
        protected: movement,
    };
    frame
        .confirm_movements(connection, std::slice::from_ref(&witness))
        .await
        .unwrap();
    let crossed_pool = super::super::ledger::MovementWitness {
        pool: other_pool,
        ..witness
    };
    assert_eq!(
        frame.confirm_movements(connection, &[crossed_pool]).await,
        invalid
    );
}
