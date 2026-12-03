use super::*;
use crate::workspace::tests::{CryptoFixture, participant};
use radroots_domain::{
    CommandContextData,
    listing::MeasurementUnit,
    stock::{PoolUnit, StockTicks},
};

struct Clock;
impl WorkspaceClock for Clock {
    fn now(&self) -> Result<UnixSeconds, WorkspaceError> {
        Ok(UnixSeconds::new(100).unwrap())
    }
}

#[tokio::test]
async fn inventory_operation_catalogs_preserve_their_exact_retained_shape() {
    let fixture = CryptoFixture::new();
    let path = fixture.root().join("inventory-codec");
    let enrollment = StockEnrollment::prepare(
        SellerStockConfig::new(
            participant(),
            participant(),
            "inventory owner",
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
    let binding = store
        .authenticate(enrollment.input().clone(), enrollment.proof())
        .await
        .unwrap();
    let minimum = store
        .stock_authority(enrollment.input().clone(), enrollment.proof())
        .await
        .unwrap()
        .inventory_checkpoint()
        .unwrap();
    let authorization = minimum.authorization().unwrap();
    let operation = OperationId::from_bytes([34; 32]);
    let input = binding.input();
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
    let pool_id = PoolId::from_bytes([35; 32]);
    let command = RawValue::from_string(
        serde_json::json!({
            "type": "stock.create_pool",
            "context": context,
            "input": {
                "id": pool_id, "label": "retained", "unit": "each", "tick_scale": "0",
                "initial_quantity": "1"
            }
        })
        .to_string(),
    )
    .unwrap();
    let initial = StockTicks::new(1).unwrap();
    let revision = Sequence::new(1).unwrap();
    let pool = PoolSnapshot::new(
        pool_id,
        PoolUnit::new(MeasurementUnit::Each, 0).unwrap(),
        PoolBalances::new(
            initial,
            PhysicalBalances {
                available: initial,
                ..PhysicalBalances::ZERO
            },
        )
        .unwrap(),
        revision,
    );
    let transaction = TransactionId::from_bytes([36; 32]);
    for catalog in 2..=schema::CURRENT {
        let version = record_version(catalog).unwrap();
        let wire = OperationWire {
            version,
            before: (catalog >= 3).then_some(None),
            selection: input,
            scope: binding.scope(),
            principal: binding.principal_id(),
            grant_revision: binding.grant_revision(),
            grant_expires_at: binding.expires_at(),
            observed_at: binding.observed_at(),
            minimum_revision: minimum.revision(),
            minimum_head: minimum.head(),
            transaction,
            revision,
            previous_head: None,
            head: CheckpointDigest::from_bytes([37; 32]),
            command: &command,
            pool,
            movement: None,
        };
        let expected = (catalog >= 4).then_some(authorization);
        let bytes = encode_operation(&wire, catalog, expected, None, &[]).unwrap();
        let (request, retained) = decode_operation(&bytes, catalog).unwrap();
        assert_eq!(request.command().context().operation_id(), operation);
        assert_eq!(retained.transaction, transaction);
        assert_eq!(retained.version, version);
        assert_eq!(retained.pool, pool);
        assert_eq!(retained.authorization, expected);
        assert!(retained.before.is_none());
        assert!(retained.mapping.is_none());
        assert!(retained.losses.is_empty());
        if catalog >= 4 {
            assert!(matches!(
                encode_operation(&wire, catalog, None, None, &[]),
                Err(OperationError::RecoveryRequired)
            ));
            let mut different_version: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            different_version["version"] = serde_json::json!(0);
            assert!(matches!(
                decode_operation(&serde_json::to_vec(&different_version).unwrap(), catalog),
                Err(OperationError::RecoveryRequired)
            ));
        }
    }
    store.close().await.unwrap();
}
