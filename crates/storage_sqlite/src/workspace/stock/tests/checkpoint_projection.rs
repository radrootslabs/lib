use super::*;
use radroots_domain::CheckpointDigest;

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
