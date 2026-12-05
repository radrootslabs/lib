use super::*;
use radroots_domain::CheckpointDigest;
use serde_json::{Value, json};

#[tokio::test]
async fn empty_stock_projections_require_matching_inventory_and_source_checkpoints() {
    let fixture = CryptoFixture::new();
    let path = fixture.root().join("checkpoint-projection");
    let enrollment = StockEnrollment::prepare(
        SellerStockConfig::new(
            participant(),
            participant(),
            "owner",
            UnixSeconds::new(200).unwrap(),
        )
        .unwrap(),
        &Clock,
    )
    .unwrap();
    let store = NativeWorkspace::initialize_seller_stock(
        &path,
        &enrollment,
        fixture.crypto(),
        Arc::new(Clock),
    )
    .await
    .unwrap();
    let mut connection = SqliteConnection::connect_with(
        &sqlx::sqlite::SqliteConnectOptions::new().filename(path.join("stock_execution_v1.sqlite")),
    )
    .await
    .unwrap();

    let zero = Sequence::new(0).unwrap();
    let one = Sequence::new(1).unwrap();
    let absent_head = Some(CheckpointDigest::from_bytes([11; 32]));
    let inventory = InventoryCheckpoint {
        revision: zero,
        pools: zero,
        movements: zero,
        head: None,
        mappings: Some(zero),
        orders: Some(zero),
    };
    inventory::check_head(&mut connection, inventory)
        .await
        .unwrap();
    for checkpoint in [
        InventoryCheckpoint {
            revision: one,
            ..inventory
        },
        InventoryCheckpoint {
            pools: one,
            ..inventory
        },
        InventoryCheckpoint {
            movements: one,
            ..inventory
        },
        InventoryCheckpoint {
            head: absent_head,
            ..inventory
        },
        InventoryCheckpoint {
            mappings: Some(one),
            ..inventory
        },
        InventoryCheckpoint {
            orders: Some(one),
            ..inventory
        },
    ] {
        assert_eq!(
            inventory::check_head(&mut connection, checkpoint).await,
            Err(WorkspaceError::RecoveryRequired)
        );
    }

    let sources = SourceCheckpoint {
        revision: zero,
        records: zero,
        parts: zero,
        head: None,
    };
    check_source_counts(&mut connection, sources).await.unwrap();
    for checkpoint in [
        SourceCheckpoint {
            revision: one,
            ..sources
        },
        SourceCheckpoint {
            records: one,
            ..sources
        },
        SourceCheckpoint {
            parts: one,
            ..sources
        },
        SourceCheckpoint {
            head: absent_head,
            ..sources
        },
    ] {
        assert_eq!(
            check_source_counts(&mut connection, checkpoint).await,
            Err(WorkspaceError::RecoveryRequired)
        );
    }
    inventory::check_head(&mut connection, inventory)
        .await
        .unwrap();
    check_source_counts(&mut connection, sources).await.unwrap();
    connection.close().await.unwrap();
    store.close().await.unwrap();
}

#[tokio::test]
async fn legacy_inventory_reconstructs_its_index_and_original_movement() {
    for catalog in [5, 7, 8] {
        verify_retained_inventory_projection(catalog).await;
    }
}

async fn verify_retained_inventory_projection(catalog: i64) {
    use inventory::checkpoint::authenticate_minimum;
    use radroots_domain::AuthorityRef;
    use radroots_storage::inventory::{InventoryCheckpointRef, InventoryOutcome};

    let fixture = CryptoFixture::new();
    let path = fixture.root().join("legacy-inventory-projection");
    let (input, proof) = literal_catalog(&fixture, &path, catalog).await;
    let crypto = fixture.crypto();
    let store =
        NativeWorkspace::open_seller_stock(&path, input.clone(), fixture.crypto(), Arc::new(Clock))
            .await
            .unwrap();
    let binding = store.authenticate(input.clone(), &proof).await.unwrap();
    let minimum = store
        .stock_authority(input.clone(), &proof)
        .await
        .unwrap()
        .inventory_checkpoint()
        .unwrap();
    let operation = OperationId::from_bytes([7; 32]);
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
    let wire = json!({
        "type": "stock.create_pool", "context": context,
        "input": {
            "id": PoolId::from_bytes([8; 32]), "label": "retained movement",
            "unit": "each", "tick_scale": "0", "initial_quantity": "2"
        }
    });
    let request = InventoryRequest::from_protected_wire(
        binding.clone(),
        minimum,
        &serde_json::to_vec(&wire).unwrap(),
    )
    .unwrap();
    let copied = proof
        .with_secret(|value| AttachmentProof::from_protected_input(value))
        .unwrap();
    let InventoryOutcome::Committed(receipt) =
        store.execute_inventory(request, copied).await.unwrap()
    else {
        panic!("the original pool and movement must commit");
    };
    let mut connection = SqliteConnection::connect_with(
        &sqlx::sqlite::SqliteConnectOptions::new()
            .filename(path.join("stock_execution_v1.sqlite"))
            .foreign_keys(false),
    )
    .await
    .unwrap();
    let original = inventory::read_operation(&mut connection, &input, &crypto, &binding, operation)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(original.receipt, *receipt);
    let (authority, _, _, _) = read(&mut connection, &input, &crypto).await.unwrap();

    let checkpoint = authority.inventory.unwrap();
    inventory::check_head(&mut connection, checkpoint)
        .await
        .unwrap();
    for statement in [
        "UPDATE stock_operations SET revision=2 WHERE revision=1",
        "UPDATE stock_operations SET chain_head=zeroblob(32) WHERE revision=1",
        "DELETE FROM stock_pools",
        "DELETE FROM stock_movements",
    ] {
        let mut transaction = connection.begin().await.unwrap();
        let changed = sqlx::query(statement)
            .execute(&mut *transaction)
            .await
            .unwrap();
        assert_eq!(changed.rows_affected(), 1);
        assert_eq!(
            inventory::check_head(&mut transaction, checkpoint).await,
            Err(WorkspaceError::RecoveryRequired)
        );
        transaction.rollback().await.unwrap();
        inventory::check_head(&mut connection, checkpoint)
            .await
            .unwrap();
    }
    let ancestry = authenticate_minimum(
        &mut connection,
        &input,
        &crypto,
        &binding,
        &authority,
        minimum,
    )
    .await
    .unwrap();
    ancestry.confirm(&mut connection).await.unwrap();
    let retained = receipt.checkpoint();
    let exact = authenticate_minimum(
        &mut connection,
        &input,
        &crypto,
        &binding,
        &authority,
        retained,
    )
    .await
    .unwrap();
    exact.confirm(&mut connection).await.unwrap();
    let alternate_head = InventoryCheckpointRef::from_host_metadata(
        retained.authority(),
        retained.revision(),
        Some(CheckpointDigest::from_bytes([91; 32])),
    )
    .unwrap();
    assert!(matches!(
        authenticate_minimum(
            &mut connection,
            &input,
            &crypto,
            &binding,
            &authority,
            alternate_head
        )
        .await,
        Err(OperationError::Workspace(WorkspaceError::StaleCheckpoint))
    ));
    let other_authority = AuthorityRef::new(
        ExecutorId::from_bytes([0xbc; 32]),
        retained.authority().generation(),
    );
    assert_ne!(retained.authority(), other_authority);
    let wrong_authority = InventoryCheckpointRef::from_host_metadata(
        other_authority,
        Sequence::new(0).unwrap(),
        None,
    )
    .unwrap();
    let future = InventoryCheckpointRef::from_host_metadata(
        retained.authority(),
        Sequence::new(retained.revision().get() + 1).unwrap(),
        retained.head(),
    )
    .unwrap();
    for (candidate, expected) in [
        (wrong_authority, WorkspaceError::StaleAuthority),
        (future, WorkspaceError::StaleCheckpoint),
    ] {
        assert!(
            matches!(
                authenticate_minimum(
                    &mut connection,
                    &input,
                    &crypto,
                    &binding,
                    &authority,
                    candidate,
                )
                .await,
                Err(OperationError::Workspace(error)) if error == expected
            ),
            "catalog {catalog}"
        );
    }
    inventory::verify_pool_projection_witnesses(
        &mut connection,
        &input,
        &crypto,
        &binding,
        &authority,
        receipt.pool(),
    )
    .await;

    for statement in [
        "UPDATE stock_operations SET grant_id=zeroblob(32)",
        "UPDATE stock_operations SET command_digest=zeroblob(32)",
        "UPDATE stock_operations SET transaction_id=zeroblob(32)",
        "UPDATE stock_operations SET pool_id=zeroblob(32)",
        "UPDATE stock_operations SET revision=revision+1",
        "UPDATE stock_operations SET chain_head=zeroblob(32)",
        "UPDATE stock_movements SET movement_id=zeroblob(32)",
        "DELETE FROM stock_movements",
    ] {
        let mut transaction = connection.begin().await.unwrap();
        assert_eq!(
            sqlx::query(statement)
                .execute(&mut *transaction)
                .await
                .unwrap()
                .rows_affected(),
            1
        );
        assert!(
            matches!(
                inventory::read_operation(&mut transaction, &input, &crypto, &binding, operation)
                    .await,
                Err(OperationError::RecoveryRequired)
            ),
            "{statement}"
        );
        assert_eq!(
            ancestry.confirm(&mut transaction).await,
            Err(OperationError::RecoveryRequired),
            "{statement}"
        );
        transaction.rollback().await.unwrap();
    }

    sqlx::query("PRAGMA ignore_check_constraints=ON")
        .execute(&mut connection)
        .await
        .unwrap();
    let malformed_multipart = (catalog >= 7).then_some([
        "UPDATE stock_operations SET family=128",
        "UPDATE stock_operations SET order_id=zeroblob(31)",
        "UPDATE stock_operations SET related_operation=zeroblob(33)",
        "UPDATE stock_operations SET subject_grant=zeroblob(31)",
    ]);
    for statement in [
        "UPDATE stock_operations SET actor=zeroblob(31)",
        "UPDATE stock_operations SET protected=zeroblob(0)",
        "UPDATE stock_operations SET protected=zeroblob(262145)",
    ]
    .into_iter()
    .chain(malformed_multipart.into_iter().flatten())
    {
        let mut transaction = connection.begin().await.unwrap();
        assert_eq!(
            sqlx::query(statement)
                .execute(&mut *transaction)
                .await
                .unwrap()
                .rows_affected(),
            1,
            "{statement}"
        );
        assert_eq!(
            ancestry.confirm(&mut transaction).await,
            Err(OperationError::RecoveryRequired),
            "catalog {catalog}: {statement}"
        );
        transaction.rollback().await.unwrap();
        ancestry.confirm(&mut connection).await.unwrap();
    }
    sqlx::query("PRAGMA ignore_check_constraints=OFF")
        .execute(&mut connection)
        .await
        .unwrap();

    let id = original.movement.unwrap();
    let protected = original.movement_protected.as_deref().unwrap();
    let clear = crypto
        .open_stock_record_for_catalog(&input, "movement", &id, catalog, protected)
        .await
        .unwrap();
    let movement: Value = clear
        .expose_secret(|bytes| serde_json::from_slice(bytes))
        .unwrap();
    assert_eq!(movement["quantity"], "2");
    assert_eq!(movement["kind"], "introduced");
    let version = movement["version"].as_u64().unwrap();
    for (field, substitute) in [
        ("version", json!(version + 1)),
        ("operation", json!(OperationId::from_bytes([9; 32]))),
        ("digest", json!("00".repeat(32))),
        ("pool", json!(PoolId::from_bytes([9; 32]))),
        ("quantity", json!("1")),
        ("kind", json!("removed")),
    ] {
        let mut changed = movement.clone();
        changed[field] = substitute;
        let protected = crypto
            .seal_stock_record_for_catalog(
                &input,
                "movement",
                &id,
                catalog,
                &serde_json::to_vec(&changed).unwrap(),
            )
            .await
            .unwrap();
        let mut transaction = connection.begin().await.unwrap();
        assert_eq!(
            sqlx::query("UPDATE stock_movements SET protected=?")
                .bind(protected)
                .execute(&mut *transaction)
                .await
                .unwrap()
                .rows_affected(),
            1
        );
        assert!(
            matches!(
                inventory::read_operation(&mut transaction, &input, &crypto, &binding, operation)
                    .await,
                Err(OperationError::RecoveryRequired)
            ),
            "{field}"
        );
        transaction.rollback().await.unwrap();
    }
    let restored = inventory::read_operation(&mut connection, &input, &crypto, &binding, operation)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(restored.receipt, original.receipt);
    assert_eq!(restored.movement_protected, original.movement_protected);
    ancestry.confirm(&mut connection).await.unwrap();
    connection.close().await.unwrap();
    store.close().await.unwrap();
}
