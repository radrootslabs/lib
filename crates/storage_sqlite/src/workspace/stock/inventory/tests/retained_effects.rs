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

#[tokio::test]
async fn final_inventory_read_requires_unchanged_operation_movement_and_pool_witnesses() {
    use crate::workspace::fs::Kind;
    use crate::workspace::tests::{CryptoFixture, participant};
    use radroots_domain::CommandContextData;
    use radroots_storage::inventory::InventoryStore;
    use sqlx::{Connection, sqlite::SqliteConnectOptions};

    struct Clock;
    impl WorkspaceClock for Clock {
        fn now(&self) -> Result<UnixSeconds, WorkspaceError> {
            Ok(UnixSeconds::new(100).unwrap())
        }
    }

    let fixture = CryptoFixture::new();
    let path = fixture.root().join("inventory-read-confirmation");
    let enrollment = StockEnrollment::prepare(
        SellerStockConfig::new(
            participant(),
            participant(),
            "inventory confirmation owner",
            UnixSeconds::new(200).unwrap(),
        )
        .unwrap(),
        &Clock,
    )
    .unwrap();
    let input = enrollment.input().clone();
    let proof = enrollment
        .proof()
        .with_secret(|bytes| AttachmentProof::from_protected_input(bytes))
        .unwrap();
    let crypto = fixture.crypto();
    let store = NativeWorkspace::initialize_seller_stock(
        &path,
        &enrollment,
        fixture.crypto(),
        Arc::new(Clock),
    )
    .await
    .unwrap();
    let binding = store.authenticate(input.clone(), &proof).await.unwrap();
    let minimum = store
        .stock_authority(input.clone(), &proof)
        .await
        .unwrap()
        .inventory_checkpoint()
        .unwrap();
    let operation = OperationId::from_bytes([71; 32]);
    let pool_id = PoolId::from_bytes([72; 32]);
    assert_eq!(binding.actor().participant(), participant());
    let context = CommandContextData::new(
        operation,
        binding.actor(),
        input.workspace_id(),
        input.authority(),
        input.route_digest(),
        None,
        None,
        UnixSeconds::new(150).unwrap(),
        None,
    )
    .unwrap();
    let wire = serde_json::json!({
        "type": "stock.create_pool",
        "context": context,
        "input": {"id": pool_id, "label": "retained proof", "unit": "each", "tick_scale": "0", "initial_quantity": "1"},
    });
    let request = InventoryRequest::from_protected_wire(
        binding.clone(),
        minimum,
        &serde_json::to_vec(&wire).unwrap(),
    )
    .unwrap();
    let owned_proof = proof
        .with_secret(|bytes| AttachmentProof::from_protected_input(bytes))
        .unwrap();
    let InventoryOutcome::Committed(receipt) =
        store.execute_inventory(request, owned_proof).await.unwrap()
    else {
        panic!("fixture requires a committed physical inventory operation");
    };
    let checkpoint = store
        .stock_authority(input.clone(), &proof)
        .await
        .unwrap()
        .inventory_checkpoint()
        .unwrap();
    assert_eq!(checkpoint, receipt.checkpoint());
    store.close().await.unwrap();

    let namespace = Namespace::acquire_kind(&path, false, Kind::SellerStock).unwrap();
    let mut connection = SqliteConnection::connect_with(
        &SqliteConnectOptions::new()
            .filename(namespace.database_path())
            .foreign_keys(true),
    )
    .await
    .unwrap();
    let mut uncertain = false;
    let mut turn = Turn {
        connection: &mut connection,
        namespace: &namespace,
        selected: &input,
        crypto: &crypto,
        clock: &Clock,
        uncertain: &mut uncertain,
    };
    let access = turn.access(&binding, checkpoint, &proof).await.unwrap();
    let retained = read_operation(turn.connection, &input, &crypto, &binding, operation)
        .await
        .unwrap()
        .unwrap();
    let pool = read_pool(turn.connection, &input, &crypto, pool_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(retained.receipt.attempt(), receipt.attempt());
    assert_eq!(retained.receipt.pool(), receipt.pool());
    assert!(retained.movement.is_some());
    assert!(retained.movement_protected.is_some());
    turn.confirm(&access, &proof, Some(&retained), Some(&pool), None, None)
        .await
        .unwrap();
    turn.confirm(
        &access,
        &proof,
        None,
        None,
        Some(OperationId::from_bytes([73; 32])),
        Some(PoolId::from_bytes([74; 32])),
    )
    .await
    .unwrap();

    for (absent_operation, absent_pool) in [(Some(operation), None), (None, Some(pool_id))] {
        assert_eq!(
            turn.confirm(&access, &proof, None, None, absent_operation, absent_pool)
                .await,
            Err(OperationError::RecoveryRequired)
        );
    }
    type ChangeWitness = fn(&mut Retained);
    let cases: [(&str, ChangeWitness); 3] = [
        ("operation bytes", |retained| retained.protected[0] ^= 1),
        ("missing movement", |retained| retained.movement = None),
        ("movement bytes", |retained| {
            retained.movement_protected.as_mut().unwrap()[0] ^= 1
        }),
    ];
    for (name, change) in cases {
        let mut invalid = read_operation(turn.connection, &input, &crypto, &binding, operation)
            .await
            .unwrap()
            .unwrap();
        change(&mut invalid);
        assert_eq!(
            turn.confirm(&access, &proof, Some(&invalid), None, None, None)
                .await,
            Err(OperationError::RecoveryRequired),
            "{name}"
        );
    }
    let mut wrong_pool = read_pool(turn.connection, &input, &crypto, pool_id)
        .await
        .unwrap()
        .unwrap();
    wrong_pool.protected[0] ^= 1;
    assert_eq!(
        turn.confirm(&access, &proof, None, Some(&wrong_pool), None, None)
            .await,
        Err(OperationError::RecoveryRequired)
    );

    turn.confirm(&access, &proof, Some(&retained), Some(&pool), None, None)
        .await
        .unwrap();
    let current = read_operation(turn.connection, &input, &crypto, &binding, operation)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(current.receipt.checkpoint(), checkpoint);
    assert_eq!(current.protected, retained.protected);
    assert_eq!(current.movement_protected, retained.movement_protected);
    assert!(!*turn.uncertain);
    connection.close().await.unwrap();
}
