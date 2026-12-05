//! Actual T0 effects on the native connection, with independent original sources.
use super::*;
use crate::workspace::{StockConsentCapture, StockConsentMode, StockConsentOutcome};
use radroots_domain::{CommandContextData, OperationId, PoolId};
use radroots_protocol::command::CapturedOrderAcceptance;
use radroots_storage::{
    inventory::{
        InventoryOutcome, InventoryRequest, InventoryStore, StockAcceptanceOutcome,
        StockAcceptanceReceipt, StockAcceptanceRequest,
    },
    workspace::{AttachmentInput, seller_stock::StockResources},
};
#[path = "signing_tests.rs"]
mod signing;

fn pool(id: u8) -> PoolId {
    PoolId::from_bytes([id; 32])
}
async fn inventory_minimum(r: &Rig) -> radroots_storage::inventory::InventoryCheckpointRef {
    r.store
        .stock_authority(r.enrollment.input().clone(), r.enrollment.proof())
        .await
        .unwrap()
        .inventory_checkpoint()
        .unwrap()
}
fn context(r: &Rig, id: u8) -> CommandContextData {
    CommandContextData::new(
        OperationId::from_bytes([id; 32]),
        r.binding.actor(),
        r.enrollment.input().workspace_id(),
        r.enrollment.input().authority(),
        r.enrollment.input().route_digest(),
        None,
        None,
        UnixSeconds::new(230).unwrap(),
        None,
    )
    .unwrap()
}
async fn physical(r: &Rig, wire: serde_json::Value) {
    let request = InventoryRequest::from_protected_wire(
        r.binding.clone(),
        inventory_minimum(r).await,
        &serde_json::to_vec(&wire).unwrap(),
    )
    .unwrap();
    let proof = r
        .enrollment
        .proof()
        .with_secret(|bytes| AttachmentProof::from_protected_input(bytes))
        .unwrap();
    assert!(matches!(
        r.store.execute_inventory(request, proof).await.unwrap(),
        InventoryOutcome::Committed(_)
    ));
}
async fn seed(r: &Rig, amount: &str) {
    base(r).await;
    for id in [80, 81] {
        physical(r, serde_json::json!({"type":"stock.create_pool","context":context(r,id),"input":{"id":pool(id),"label":"private bunch-equivalent","unit":"each","tick_scale":"0","initial_quantity":amount}})).await;
    }
    let inspected = inspect(r).await;
    let line = &inspected.terms().lines()[0];
    physical(r, serde_json::json!({"type":"stock.map_option","context":context(r,82),"input":{"listing":line.source().coordinate(),"option_id":line.option_id(),"pool_id":pool(80),"expected_mapping_version":"0","per_sale_unit":{"amount":"1","unit":"each"}}})).await;
}
#[tokio::test]
async fn retained_inventory_preserves_the_pool_effect_and_original_movement() {
    let r = Rig::new().await;
    seed(&r, "10").await;
    let mut db = database(&r).await;
    crate::workspace::stock::inventory::verify_retained_effects(
        &mut db,
        r.enrollment.input(),
        &r.fixture.crypto(),
        &r.binding,
        OperationId::from_bytes([80; 32]),
        pool(81),
    )
    .await;
    db.close().await.unwrap();
    r.store.close().await.unwrap();
}

#[tokio::test]
async fn retained_inventory_requires_the_original_actor_predecessor_and_body_head() {
    let r = Rig::new().await;
    seed(&r, "10").await;
    let grant = StockGrantEnrollment::prepare(
        &SellerAuthoritySelection::from_attachment(r.enrollment.input()),
        "inventory lineage fixture".into(),
        UnixSeconds::new(230).unwrap(),
        StockGrantScope::full_inventory(),
    )
    .unwrap();
    assert!(matches!(
        r.store
            .enroll_stock_grant(
                r.binding.clone(),
                inventory_minimum(&r).await,
                r.enrollment.proof(),
                &grant,
            )
            .await
            .unwrap(),
        StockGrantOutcome::Committed(_)
    ));
    let alternate = r
        .store
        .authenticate(grant.input().clone(), grant.proof())
        .await
        .unwrap();
    let checkpoint = inventory_minimum(&r).await;
    let mut db = database(&r).await;
    crate::workspace::stock::inventory::verify_retained_inventory_lineage(
        &mut db,
        r.enrollment.input(),
        &r.fixture.crypto(),
        &r.binding,
        OperationId::from_bytes([81; 32]),
        alternate.actor(),
    )
    .await;
    db.close().await.unwrap();
    assert_eq!(inventory_minimum(&r).await, checkpoint);
    r.store.close().await.unwrap();
}

async fn inspect(r: &Rig) -> StockRequestSnapshot {
    let (private, public, _inventory) = minima(r).await;
    r.store
        .stock_order_request(
            r.binding.clone(),
            _inventory,
            private,
            public,
            identity("request"),
            r.enrollment.proof(),
        )
        .await
        .unwrap()
}
async fn command(r: &Rig, id: u8, explicit: bool) -> CapturedOrderAcceptance {
    let snapshot = inspect(r).await;
    command_snapshot(r, id, explicit, &snapshot)
}
fn command_snapshot(
    r: &Rig,
    id: u8,
    explicit: bool,
    snapshot: &StockRequestSnapshot,
) -> CapturedOrderAcceptance {
    let mut allocation = serde_json::json!({"type":"automatic"});
    if explicit {
        allocation = serde_json::json!({"type":"explicit","allocations":[{"line_id":snapshot.terms().lines()[0].id(),"pool_id":pool(80),"quantity":{"amount":"1","unit":"each"},"expected_pool_version":"1"},{"line_id":snapshot.terms().lines()[0].id(),"pool_id":pool(81),"quantity":{"amount":"2","unit":"each"},"expected_pool_version":"1"}]});
    }
    let mut value = serde_json::json!({"type":"orders.accept","context":context(r,id),"input":{"request":snapshot.request(),"terms_digest":snapshot.terms_digest(),"allocation":allocation}});
    value["context"]["expected"] = serde_json::json!({"agreement":null,"buyer_head":snapshot.request(),"checkpoint":snapshot.checkpoint(),"order_id":snapshot.scope().order_id(),"seller_sequence":"0"});
    let captured = CapturedOrderAcceptance::parse(&serde_json::to_vec(&value).unwrap()).unwrap();
    value["context"]["approval"] = serde_json::json!({"intent_digest":captured.approval_intent_digest(),"scope":"orders.accept","expires_at":"230"});
    CapturedOrderAcceptance::parse(&serde_json::to_vec(&value).unwrap()).unwrap()
}
async fn inspect_named(r: &Rig, name: &str) -> StockRequestSnapshot {
    let selected: RecordId = data()["sources"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["name"] == name)
        .unwrap()["record_id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    let (private, public, _inventory) = minima(r).await;
    r.store
        .stock_order_request(
            r.binding.clone(),
            _inventory,
            private,
            public,
            selected,
            r.enrollment.proof(),
        )
        .await
        .unwrap()
}
fn consent_capture(r: &Rig, command: &CapturedOrderAcceptance) -> StockConsentCapture {
    StockConsentCapture::prepare(
        SellerAuthoritySelection::from_attachment(r.enrollment.input()),
        r.enrollment.input().grant_id(),
        StockConsentMode::ExecuteAndRecover,
        StockResources::all_pools(),
        UnixSeconds::new(230).unwrap(),
        CapturedOrderAcceptance::parse(command.protected_wire()).unwrap(),
    )
    .unwrap()
}
async fn consent(r: &Rig, command: &CapturedOrderAcceptance) {
    let scope = consent_capture(r, command);
    assert!(matches!(
        r.store
            .issue_stock_consent(
                r.binding.clone(),
                inventory_minimum(r).await,
                &scope,
                r.enrollment.proof()
            )
            .await
            .unwrap(),
        StockConsentOutcome::Committed(_)
    ));
}
async fn request(r: &Rig, command: &CapturedOrderAcceptance) -> StockAcceptanceRequest {
    let (private, public, _inventory) = minima(r).await;
    StockAcceptanceRequest::capture(
        r.binding.clone(),
        inventory_minimum(r).await,
        private,
        public,
        command,
    )
    .unwrap()
}
async fn prepare(
    r: &Rig,
    command: &CapturedOrderAcceptance,
) -> Result<StockAcceptanceReceipt, OperationError> {
    let selected: &dyn InventoryStore = &r.store;
    let proof = r
        .enrollment
        .proof()
        .with_secret(|bytes| AttachmentProof::from_protected_input(bytes))?;
    match selected
        .prepare_stock_acceptance(request(r, command).await, proof)
        .await?
    {
        StockAcceptanceOutcome::Prepared(value) => Ok(*value),
        _ => panic!("T0 must confirm"),
    }
}

#[cfg(test)]
async fn ordinary_outbox(r: &Rig) -> (NativeWorkspace, AttachmentInput, AttachmentProof) {
    NativeWorkspace::initialize_local_outbox(
        &r.path.with_file_name("unsupported-acceptance-outbox"),
        crate::workspace::LocalOutboxConfig::seller(
            r.enrollment.input().participant(),
            r.enrollment.input().participant(),
            "synthetic-acceptance-outbox",
            UnixSeconds::new(500).unwrap(),
        )
        .unwrap(),
        r.fixture.crypto(),
        r.clock.clone(),
    )
    .await
    .unwrap()
}

#[tokio::test]
async fn ordinary_outbox_refuses_stock_inventory_and_source_jobs_without_owner_effects() {
    use radroots_domain::{EnvelopeEventId, stock::OptionMappingKey};

    let r = Rig::new().await;
    seed(&r, "10").await;
    let command = command(&r, 90, true).await;
    let request = request(&r, &command).await;
    let snapshot = inspect(&r).await;
    let line = &snapshot.terms().lines()[0];
    let mapping = OptionMappingKey::new(line.source().coordinate(), line.option_id());
    let listing = r.capture("listing_fixed");
    let revision = listing.listing_revision();
    let (outbox, outbox_input, proof) = ordinary_outbox(&r).await;
    let ordinary_binding = outbox
        .authenticate(outbox_input.clone(), &proof)
        .await
        .unwrap();
    let copy = || {
        proof
            .with_secret(|value| AttachmentProof::from_protected_input(value))
            .unwrap()
    };
    let selected: &dyn InventoryStore = &outbox;
    let (source_minimum, listing_minimum, minimum) = minima(&r).await;
    let operation = command.context().operation_id();
    let subject = r.enrollment.input().grant_id();
    let grant = StockGrantEnrollment::prepare(
        &SellerAuthoritySelection::from_attachment(r.enrollment.input()),
        "ordinary outbox refusal fixture".into(),
        UnixSeconds::new(230).unwrap(),
        StockGrantScope::full_inventory(),
    )
    .unwrap();
    assert_eq!(
        outbox
            .enroll_stock_grant(r.binding.clone(), minimum, &proof, &grant)
            .await
            .err(),
        Some(WorkspaceError::RecoveryRequired)
    );
    assert_eq!(
        outbox
            .stock_authority(r.enrollment.input().clone(), &proof)
            .await
            .unwrap_err(),
        WorkspaceError::RecoveryRequired
    );
    let new_pool = serde_json::json!({
        "type": "stock.create_pool",
        "context": context(&r, 83),
        "input": {
            "id": pool(83), "label": "synthetic pool", "unit": "each",
            "tick_scale": "0", "initial_quantity": "3"
        }
    });
    let inventory = InventoryRequest::from_protected_wire(
        r.binding.clone(),
        minimum,
        &serde_json::to_vec(&new_pool).unwrap(),
    )
    .unwrap();
    assert!(matches!(
        selected.execute_inventory(inventory, copy()).await,
        Err(OperationError::UnsupportedOperation)
    ));
    assert!(matches!(
        selected.prepare_stock_acceptance(request, copy()).await,
        Err(OperationError::UnsupportedOperation)
    ));
    assert!(matches!(
        selected
            .inventory_operation(
                r.binding.clone(),
                minimum,
                OperationId::from_bytes([80; 32]),
                None,
                copy()
            )
            .await,
        Err(OperationError::UnsupportedOperation)
    ));
    assert!(matches!(
        selected
            .pool(r.binding.clone(), minimum, pool(80), copy())
            .await,
        Err(OperationError::UnsupportedOperation)
    ));
    assert!(matches!(
        selected
            .inspect_stock(r.binding.clone(), minimum, pool(80), copy())
            .await,
        Err(OperationError::UnsupportedOperation)
    ));
    assert!(matches!(
        selected
            .option_mapping(r.binding.clone(), minimum, mapping, copy())
            .await,
        Err(OperationError::UnsupportedOperation)
    ));
    assert!(matches!(
        outbox
            .stock_consent(r.binding.clone(), minimum, operation, subject, &proof)
            .await,
        Err(OperationError::UnsupportedOperation)
    ));
    assert!(matches!(
        outbox
            .issue_stock_consent(
                r.binding.clone(),
                minimum,
                &consent_capture(&r, &command),
                &proof
            )
            .await,
        Err(OperationError::UnsupportedOperation)
    ));
    assert!(matches!(
        outbox
            .retain_stock_listing(r.binding.clone(), listing_minimum, &listing, &proof)
            .await,
        Err(OperationError::UnsupportedOperation)
    ));
    assert!(matches!(
        outbox
            .stock_listing_source(r.binding.clone(), listing_minimum, revision, &proof)
            .await,
        Err(OperationError::UnsupportedOperation)
    ));
    assert!(matches!(
        outbox
            .stock_source(
                r.binding.clone(),
                source_minimum,
                EnvelopeEventId::from_bytes([77; 32]),
                &proof
            )
            .await,
        Err(OperationError::UnsupportedOperation)
    ));
    assert!(matches!(
        outbox
            .stock_order_request(
                r.binding.clone(),
                minimum,
                source_minimum,
                listing_minimum,
                identity("request"),
                &proof
            )
            .await,
        Err(OperationError::UnsupportedOperation)
    ));
    let source = capture_source(&r, "chat").await;
    assert!(matches!(
        outbox
            .retain_stock_source(r.binding.clone(), source_minimum, &source, &proof)
            .await,
        Err(OperationError::UnsupportedOperation)
    ));
    assert!(matches!(
        outbox
            .stock_order_history(
                r.binding.clone(),
                minimum,
                source_minimum,
                listing_minimum,
                scope(),
                &proof
            )
            .await,
        Err(OperationError::UnsupportedOperation)
    ));
    let (after_source, after_listing, after_inventory) = minima(&r).await;
    assert_eq!(after_source, source_minimum);
    assert_eq!(after_listing, listing_minimum);
    assert_eq!(after_inventory, minimum);
    assert_pool(&r, 80, 10, 0, 1).await;
    assert!(outbox.authenticate(outbox_input, &proof).await.unwrap() == ordinary_binding);

    let owner_proof = r.enrollment.proof();
    assert!(
        r.store
            .stock_consent(r.binding.clone(), minimum, operation, subject, owner_proof)
            .await
            .unwrap()
            .is_none()
    );
    consent(&r, &command).await;
    let retained = r
        .store
        .stock_consent(
            r.binding.clone(),
            inventory_minimum(&r).await,
            operation,
            subject,
            owner_proof,
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(retained.command_operation_id(), operation);
    assert_eq!(retained.command_digest(), command.digest());
    let listing = r
        .store
        .stock_listing_source(r.binding.clone(), listing_minimum, revision, owner_proof)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(listing.raw_json(), vector("listing_fixed"));
    outbox.close().await.unwrap();
    r.store.close().await.unwrap();
}
async fn assert_pool(r: &Rig, id: u8, available: u64, held: u64, version: u64) {
    let value = r
        .store
        .pool(
            r.binding.clone(),
            inventory_minimum(r).await,
            pool(id),
            r.enrollment
                .proof()
                .with_secret(|bytes| AttachmentProof::from_protected_input(bytes))
                .unwrap(),
        )
        .await
        .unwrap()
        .unwrap();
    let snapshot = value.snapshot();
    assert_eq!(snapshot.version().get(), version);
    assert_eq!(snapshot.balances().physical().available.get(), available);
    assert_eq!(snapshot.balances().physical().preparatory_hold.get(), held);
    assert_eq!(snapshot.balances().introduced().get(), available + held);
}
#[tokio::test]
async fn actual_automatic_hold_retains_one_original_and_reopens_before_fresh_withdrawal_or_allocation()
 {
    let mut r = Rig::new().await;
    seed(&r, "10").await;
    let command = command(&r, 90, false).await;
    consent(&r, &command).await;
    let original = prepare(&r, &command).await.unwrap();
    assert_eq!(original.held_pools().len(), 1);
    assert_eq!(original.allocation_count(), 1);
    assert_pool(&r, 80, 7, 3, 2).await;
    assert_pool(&r, 81, 10, 0, 1).await;
    retain(&r, "withdrawal").await;
    let replay = prepare(&r, &command).await.unwrap();
    assert_eq!(replay.attempt(), original.attempt());
    assert_eq!(replay.checkpoint(), original.checkpoint());
    r.store.close().await.unwrap();
    r.store = NativeWorkspace::open_seller_stock(
        &r.path,
        r.enrollment.input().clone(),
        r.fixture.crypto(),
        r.clock.clone(),
    )
    .await
    .unwrap();
    assert_eq!(
        prepare(&r, &command).await.unwrap().attempt(),
        original.attempt()
    );
    assert_pool(&r, 80, 7, 3, 2).await;
    r.store.close().await.unwrap();
}
#[tokio::test]
async fn retained_catalog_acceptance_preserves_the_original_order_fence() {
    for catalog in [9, 12] {
        let mut r = Rig::with_catalog(catalog).await;
        seed(&r, "10").await;
        let original = command(&r, 90, false).await;
        let competing = command(&r, 91, false).await;
        consent(&r, &original).await;
        consent(&r, &competing).await;
        let before = inventory_minimum(&r).await;
        let mut raw = database(&r).await;
        sqlx::raw_sql(
            "CREATE TRIGGER fault BEFORE INSERT ON stock_orders BEGIN SELECT RAISE(IGNORE); END",
        )
        .execute(&mut raw)
        .await
        .unwrap();
        assert_eq!(
            prepare(&r, &original).await.unwrap_err(),
            OperationError::StorageFailure
        );
        assert_eq!(inventory_minimum(&r).await, before);
        assert_pool(&r, 80, 10, 0, 1).await;
        sqlx::raw_sql("DROP TRIGGER fault")
            .execute(&mut raw)
            .await
            .unwrap();
        raw.close().await.unwrap();
        let receipt = prepare(&r, &original).await.unwrap();
        assert_eq!(
            receipt.order_id(),
            original.context().expected().unwrap().order_id()
        );
        assert_pool(&r, 80, 7, 3, 2).await;
        assert_eq!(
            prepare(&r, &competing).await.unwrap_err(),
            OperationError::StaleState
        );
        assert_eq!(
            prepare(&r, &original).await.unwrap().attempt(),
            receipt.attempt()
        );
        r.store.close().await.unwrap();
        r.store = NativeWorkspace::open_seller_stock(
            &r.path,
            r.enrollment.input().clone(),
            r.fixture.crypto(),
            r.clock.clone(),
        )
        .await
        .unwrap();
        assert_eq!(
            prepare(&r, &original).await.unwrap().checkpoint(),
            receipt.checkpoint()
        );
        assert_eq!(
            prepare(&r, &competing).await.unwrap_err(),
            OperationError::StaleState
        );
        assert_pool(&r, 80, 7, 3, 2).await;
        let retained: i64 = sqlx::query_scalar("PRAGMA user_version")
            .fetch_one(&mut database(&r).await)
            .await
            .unwrap();
        assert_eq!(retained, catalog);
        r.store.close().await.unwrap();
    }
}

#[tokio::test]
async fn retained_acceptance_metadata_matches_the_prepared_operation() {
    use crate::workspace::stock::{inventory::acceptance::codec, ledger};

    let r = Rig::new().await;
    seed(&r, "10").await;
    let captured = command(&r, 90, false).await;
    consent(&r, &captured).await;
    let receipt = prepare(&r, &captured).await.unwrap();
    assert_eq!(receipt.held_pools().len(), 1);
    let input = r.enrollment.input();
    let frame = ledger::read(
        &mut database(&r).await,
        input,
        &r.fixture.crypto(),
        captured.context().operation_id(),
    )
    .await
    .unwrap()
    .unwrap();
    codec::verify_retained_metadata_regressions(&frame, input);
    r.store.close().await.unwrap();
}

#[tokio::test]
async fn retained_acceptance_confirmation_checks_each_movement_and_original_order() {
    use crate::workspace::stock::inventory::acceptance::codec;
    use crate::workspace::stock::ledger::MovementWitness;
    use radroots_domain::{ActorRef, GrantId};

    let r = Rig::new().await;
    seed(&r, "10").await;
    let captured = command(&r, 90, true).await;
    consent(&r, &captured).await;
    let receipt = prepare(&r, &captured).await.unwrap();
    let operation = captured.context().operation_id();
    let input = r.enrollment.input();
    let mut connection = database(&r).await;
    let mut original = codec::read(&mut connection, input, &r.fixture.crypto(), operation)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(original.receipt.attempt(), receipt.attempt());
    assert_eq!(original.movements.len(), 2);
    original.confirm(&mut connection).await.unwrap();
    let first = &original.movements[0];
    let exact = MovementWitness::read(
        &mut connection,
        &original.frame.header,
        first.id,
        first.pool,
    )
    .await
    .unwrap();
    assert_eq!(exact.grant, first.grant);
    assert_eq!(exact.protected, first.protected);
    for (id, pool) in [
        ([91; 32], first.pool),
        (first.id, original.movements[1].pool),
    ] {
        assert!(matches!(
            MovementWitness::read(&mut connection, &original.frame.header, id, pool).await,
            Err(OperationError::RecoveryRequired)
        ));
    }
    let owner = original.frame.header.actor;
    let peer = *receipt
        .rumor()
        .recipients()
        .iter()
        .find(|recipient| **recipient != owner.participant())
        .unwrap();
    for (participant, grant) in [
        (peer, owner.grant_id()),
        (owner.participant(), Some(GrantId::from_bytes([91; 32]))),
        (owner.participant(), None),
    ] {
        original.frame.header.actor = ActorRef::new(participant, owner.role(), None, grant);
        assert!(matches!(
            MovementWitness::read(
                &mut connection,
                &original.frame.header,
                first.id,
                first.pool
            )
            .await,
            Err(OperationError::RecoveryRequired)
        ));
    }
    original.frame.header.actor = owner;
    original.frame.header.operation = OperationId::from_bytes([91; 32]);
    assert!(matches!(
        MovementWitness::read(
            &mut connection,
            &original.frame.header,
            first.id,
            first.pool
        )
        .await,
        Err(OperationError::RecoveryRequired)
    ));
    original.frame.header.operation = operation;
    let actor = input.participant();
    let witness = codec::raw_preparation(&mut connection, actor.as_bytes(), operation.as_bytes())
        .await
        .unwrap();
    for (statement, id) in [
        (
            "DELETE FROM stock_movements WHERE movement_id=?",
            &original.movements[0].id,
        ),
        (
            "UPDATE stock_movements SET protected=X'01' WHERE movement_id=?",
            &original.movements[0].id,
        ),
        (
            "UPDATE stock_orders SET protected=X'01' WHERE operation_id=?",
            operation.as_bytes(),
        ),
        (
            "DELETE FROM stock_orders WHERE operation_id=?",
            operation.as_bytes(),
        ),
    ] {
        let mut transaction = connection.begin().await.unwrap();
        assert_eq!(
            sqlx::query(statement)
                .bind(id.as_slice())
                .execute(&mut *transaction)
                .await
                .unwrap()
                .rows_affected(),
            1
        );
        assert!(
            matches!(
                original.confirm(&mut transaction).await,
                Err(OperationError::RecoveryRequired)
            ),
            "{statement}"
        );
        transaction.rollback().await.unwrap();
    }
    sqlx::raw_sql("PRAGMA ignore_check_constraints=ON")
        .execute(&mut connection)
        .await
        .unwrap();
    let crypto = r.fixture.crypto();
    for statement in [
        "UPDATE stock_orders SET revision=2 WHERE operation_id=?",
        "UPDATE stock_orders SET protected=X'' WHERE operation_id=?",
        "UPDATE stock_orders SET protected=zeroblob(262145) WHERE operation_id=?",
        "DELETE FROM stock_orders WHERE operation_id=?",
    ] {
        let mut damaged = connection.begin().await.unwrap();
        assert_eq!(
            sqlx::query(statement)
                .bind(operation.as_bytes().as_slice())
                .execute(&mut *damaged)
                .await
                .unwrap()
                .rows_affected(),
            1
        );
        assert_eq!(
            codec::raw_preparation(&mut damaged, actor.as_bytes(), operation.as_bytes()).await,
            Err(OperationError::RecoveryRequired),
            "{statement}"
        );
        assert_eq!(
            codec::read(&mut damaged, input, &crypto, operation)
                .await
                .err(),
            Some(OperationError::RecoveryRequired),
            "{statement}"
        );
        damaged.rollback().await.unwrap();
    }
    let mut different_order = connection.begin().await.unwrap();
    assert_eq!(
        sqlx::query("UPDATE stock_orders SET order_id=? WHERE operation_id=?")
            .bind(&[0x9a; 32][..])
            .bind(operation.as_bytes().as_slice())
            .execute(&mut *different_order)
            .await
            .unwrap()
            .rows_affected(),
        1
    );
    assert_ne!(
        codec::raw_preparation(&mut different_order, actor.as_bytes(), operation.as_bytes())
            .await
            .unwrap(),
        witness
    );
    assert_eq!(
        codec::read(&mut different_order, input, &crypto, operation)
            .await
            .err(),
        Some(OperationError::RecoveryRequired)
    );
    different_order.rollback().await.unwrap();
    sqlx::raw_sql("PRAGMA ignore_check_constraints=OFF")
        .execute(&mut connection)
        .await
        .unwrap();

    let mut unsupported = connection.begin().await.unwrap();
    sqlx::raw_sql("PRAGMA user_version=21")
        .execute(&mut *unsupported)
        .await
        .unwrap();
    assert_eq!(
        codec::read(&mut unsupported, input, &crypto, operation)
            .await
            .err(),
        Some(OperationError::RecoveryRequired)
    );
    unsupported.rollback().await.unwrap();
    original.confirm(&mut connection).await.unwrap();
    assert_eq!(
        codec::raw_preparation(&mut connection, actor.as_bytes(), operation.as_bytes())
            .await
            .unwrap(),
        witness
    );
    connection.close().await.unwrap();
    r.store.close().await.unwrap();
}

#[tokio::test]
async fn retained_acceptance_requires_matching_body_and_projections() {
    use crate::workspace::stock::inventory::acceptance::codec;

    let r = Rig::new().await;
    seed(&r, "10").await;
    let captured = command(&r, 90, true).await;
    consent(&r, &captured).await;
    let receipt = prepare(&r, &captured).await.unwrap();
    let operation = receipt.attempt().operation_id();
    let input = r.enrollment.input();
    let crypto = r.fixture.crypto();
    let mut connection = database(&r).await;
    assert!(matches!(
        codec::read(
            &mut connection,
            input,
            &crypto,
            OperationId::from_bytes([80; 32])
        )
        .await,
        Err(OperationError::IdempotencyConflict)
    ));
    assert!(
        codec::read(
            &mut connection,
            input,
            &crypto,
            OperationId::from_bytes([99; 32])
        )
        .await
        .unwrap()
        .is_none()
    );
    let original = codec::read(&mut connection, input, &crypto, operation)
        .await
        .unwrap()
        .unwrap();
    Box::pin(codec::verify_retained_projections(
        &mut connection,
        input,
        &crypto,
        &original,
    ))
    .await;
    let restored = codec::read(&mut connection, input, &crypto, operation)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(restored.receipt.attempt(), receipt.attempt());
    assert_eq!(restored.receipt.checkpoint(), receipt.checkpoint());
    assert_eq!(
        restored.receipt.allocation_count(),
        receipt.allocation_count()
    );
    assert_eq!(
        restored.receipt.rumor().protected_wire(),
        receipt.rumor().protected_wire()
    );
    assert_eq!(restored.frame.protected, original.frame.protected);
    assert_eq!(restored.frame.parts_witness, original.frame.parts_witness);
    restored.confirm(&mut connection).await.unwrap();
    connection.close().await.unwrap();
    r.store.close().await.unwrap();
}

#[tokio::test]
async fn actual_explicit_two_pool_hold_is_complete_and_second_decision_cannot_reuse_order() {
    let r = Rig::new().await;
    seed(&r, "10").await;
    let first = command(&r, 90, true).await;
    let second = command(&r, 91, false).await;
    consent(&r, &first).await;
    consent(&r, &second).await;
    let receipt = prepare(&r, &first).await.unwrap();
    assert_eq!(receipt.held_pools().len(), 2);
    assert_eq!(receipt.allocation_count(), 2);
    assert_pool(&r, 80, 9, 1, 2).await;
    assert_pool(&r, 81, 8, 2, 2).await;
    assert_eq!(
        prepare(&r, &second).await.unwrap_err().code(),
        "stale_state"
    );
    assert_pool(&r, 80, 9, 1, 2).await;
    assert_pool(&r, 81, 8, 2, 2).await;
    let mut raw = database(&r).await;
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM stock_orders")
            .fetch_one(&mut raw)
            .await
            .unwrap(),
        1
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM stock_operations WHERE family=2")
            .fetch_one(&mut raw)
            .await
            .unwrap(),
        1
    );
    raw.close().await.unwrap();
    r.store.close().await.unwrap();
}
#[tokio::test]
async fn insufficient_complete_allocation_changes_no_pool_and_writes_no_fence_or_operation() {
    let r = Rig::new().await;
    seed(&r, "1").await;
    let command = command(&r, 90, true).await;
    consent(&r, &command).await;
    let before = inventory_minimum(&r).await;
    assert_eq!(
        prepare(&r, &command).await.unwrap_err().code(),
        "stale_state"
    );
    assert_eq!(inventory_minimum(&r).await, before);
    assert_pool(&r, 80, 1, 0, 1).await;
    assert_pool(&r, 81, 1, 0, 1).await;
    let mut raw = database(&r).await;
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM stock_orders")
            .fetch_one(&mut raw)
            .await
            .unwrap(),
        0
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM stock_operations WHERE family=2")
            .fetch_one(&mut raw)
            .await
            .unwrap(),
        0
    );
    raw.close().await.unwrap();
    r.store.close().await.unwrap();
}
#[tokio::test]
async fn unissued_capture_or_physical_inventory_rights_do_not_authorize_acceptance() {
    let r = Rig::new().await;
    seed(&r, "10").await;
    let command = command(&r, 90, false).await;
    assert_eq!(
        prepare(&r, &command).await.unwrap_err().code(),
        "unauthorized"
    );
    assert_pool(&r, 80, 10, 0, 1).await;
    r.store.close().await.unwrap();
}

#[tokio::test]
async fn each_actual_write_failure_rolls_back_all_pool_holds_and_order_fence() {
    let errors = [
        "CREATE TRIGGER fault BEFORE INSERT ON stock_operations WHEN NEW.family=2 BEGIN SELECT RAISE(ABORT,'fixture'); END",
        "CREATE TRIGGER fault BEFORE INSERT ON stock_operation_parts BEGIN SELECT RAISE(ABORT,'fixture'); END",
        "CREATE TRIGGER fault BEFORE UPDATE ON stock_pools WHEN hex(NEW.pool_id)=replace(hex(zeroblob(32)),'00','51') BEGIN SELECT RAISE(ABORT,'fixture'); END",
        "CREATE TRIGGER fault BEFORE INSERT ON stock_movements BEGIN SELECT RAISE(ABORT,'fixture'); END",
        "CREATE TRIGGER fault BEFORE INSERT ON stock_orders BEGIN SELECT RAISE(ABORT,'fixture'); END",
        "CREATE TRIGGER fault BEFORE INSERT ON stock_order_states BEGIN SELECT RAISE(ABORT,'fixture'); END",
        "CREATE TRIGGER fault BEFORE UPDATE ON stock_authority BEGIN SELECT RAISE(ABORT,'fixture'); END",
    ];
    let unchanged_rows = [
        (
            "CREATE TRIGGER fault BEFORE INSERT ON stock_orders BEGIN SELECT RAISE(IGNORE); END",
            "storage_failure",
        ),
        (
            "CREATE TRIGGER fault BEFORE INSERT ON stock_movements WHEN (SELECT count(*) FROM stock_movements m JOIN stock_operations o ON o.actor=m.actor AND o.operation_id=m.operation_id WHERE o.family=2)=1 BEGIN SELECT RAISE(IGNORE); END",
            "storage_failure",
        ),
        (
            "CREATE TRIGGER fault BEFORE UPDATE ON stock_pools WHEN OLD.pool_id=(SELECT max(pool_id) FROM stock_pools) BEGIN SELECT RAISE(IGNORE); END",
            "stale_state",
        ),
        (
            "CREATE TRIGGER fault BEFORE INSERT ON stock_order_states BEGIN SELECT RAISE(IGNORE); END",
            "recovery_required",
        ),
        (
            "CREATE TRIGGER fault BEFORE UPDATE ON stock_authority BEGIN SELECT RAISE(IGNORE); END",
            "recovery_required",
        ),
    ];
    for (statement, expected) in errors
        .into_iter()
        .map(|sql| (sql, "storage_failure"))
        .chain(unchanged_rows)
    {
        let r = Rig::new().await;
        seed(&r, "10").await;
        let command = command(&r, 90, true).await;
        consent(&r, &command).await;
        let before = inventory_minimum(&r).await;
        let mut raw = database(&r).await;
        let movements_before = sqlx::query_scalar::<_, i64>("SELECT count(*) FROM stock_movements")
            .fetch_one(&mut raw)
            .await
            .unwrap();
        sqlx::raw_sql(statement).execute(&mut raw).await.unwrap();
        assert_eq!(prepare(&r, &command).await.unwrap_err().code(), expected);
        assert_eq!(inventory_minimum(&r).await, before);
        assert_pool(&r, 80, 10, 0, 1).await;
        assert_pool(&r, 81, 10, 0, 1).await;
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT (SELECT count(*) FROM stock_orders)+(SELECT count(*) FROM stock_order_states)")
                .fetch_one(&mut raw)
                .await
                .unwrap(),
            0
        );
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT count(*) FROM stock_movements")
                .fetch_one(&mut raw)
                .await
                .unwrap(),
            movements_before
        );
        sqlx::raw_sql("DROP TRIGGER fault")
            .execute(&mut raw)
            .await
            .unwrap();
        assert_eq!(prepare(&r, &command).await.unwrap().held_pools().len(), 2);
        raw.close().await.unwrap();
        r.store.close().await.unwrap();
    }
}

#[tokio::test]
async fn actual_commit_failure_returns_original_identity_and_requires_drain_before_recovery() {
    let mut r = Rig::new().await;
    seed(&r, "10").await;
    let command = command(&r, 90, true).await;
    consent(&r, &command).await;
    let before = inventory_minimum(&r).await;
    let (private, public, _inventory) = minima(&r).await;
    let mut raw = database(&r).await;
    sqlx::raw_sql("CREATE TABLE deferred_fault(value INTEGER REFERENCES stock_authority(singleton) DEFERRABLE INITIALLY DEFERRED); CREATE TRIGGER fault AFTER INSERT ON stock_orders BEGIN INSERT INTO deferred_fault VALUES(2); END").execute(&mut raw).await.unwrap();
    let StockAcceptanceOutcome::Unknown(attempt) = r
        .store
        .prepare_stock_acceptance(request(&r, &command).await, r.enrollment.proof())
        .await
        .unwrap()
    else {
        panic!("COMMIT must be uncertain");
    };
    assert_eq!(attempt.operation_id(), command.context().operation_id());
    assert_eq!(attempt.command_digest(), command.digest());
    assert!(attempt.transaction_id().is_some());
    assert_eq!(
        r.store
            .prepare_stock_acceptance(
                StockAcceptanceRequest::capture(
                    r.binding.clone(),
                    before,
                    private,
                    public,
                    &command
                )
                .unwrap(),
                r.enrollment.proof()
            )
            .await
            .unwrap_err()
            .code(),
        "recovery_required"
    );
    r.store.close().await.unwrap();
    sqlx::raw_sql("DROP TRIGGER fault; DROP TABLE deferred_fault")
        .execute(&mut raw)
        .await
        .unwrap();
    raw.close().await.unwrap();
    r.store = NativeWorkspace::open_seller_stock(
        &r.path,
        r.enrollment.input().clone(),
        r.fixture.crypto(),
        r.clock.clone(),
    )
    .await
    .unwrap();
    assert_eq!(inventory_minimum(&r).await, before);
    assert_pool(&r, 80, 10, 0, 1).await;
    assert_pool(&r, 81, 10, 0, 1).await;
    assert_eq!(prepare(&r, &command).await.unwrap().held_pools().len(), 2);
    r.store.close().await.unwrap();
}

#[tokio::test]
async fn lost_observer_retains_actual_two_pool_preparation_and_drain_precedes_reopen() {
    let mut r = Rig::new().await;
    seed(&r, "10").await;
    let command = command(&r, 90, true).await;
    consent(&r, &command).await;
    let request = request(&r, &command).await;
    let provider = reopen(&mut r).await;
    provider.gate.arm(Direction::Wrap, r.authority_schema(), 0);
    let mut pending = Box::pin(
        r.store
            .prepare_stock_acceptance(request, r.enrollment.proof()),
    );
    assert!(futures::poll!(pending.as_mut()).is_pending());
    provider.gate.entered();
    drop(pending);
    assert!(matches!(
        NativeWorkspace::open_seller_stock(
            &r.path,
            r.enrollment.input().clone(),
            r.fixture.crypto(),
            r.clock.clone()
        )
        .await,
        Err(WorkspaceError::WriterActive)
    ));
    provider.gate.release();
    r.store.close().await.unwrap();
    r.store = NativeWorkspace::open_seller_stock(
        &r.path,
        r.enrollment.input().clone(),
        r.fixture.crypto(),
        r.clock.clone(),
    )
    .await
    .unwrap();
    assert_eq!(prepare(&r, &command).await.unwrap().held_pools().len(), 2);
    assert_pool(&r, 80, 9, 1, 2).await;
    assert_pool(&r, 81, 8, 2, 2).await;
    r.store.close().await.unwrap();
}

#[tokio::test]
async fn source_mapping_pool_order_and_grant_rows_are_rechecked_after_final_provider_io() {
    for statement in [
        "UPDATE stock_pools SET protected=randomblob(length(protected))",
        "UPDATE stock_mappings SET revision=revision+1",
        "UPDATE stock_source_records SET protected=randomblob(length(protected))",
        "INSERT INTO stock_source_records(record_id,protected) VALUES(randomblob(32),x'01')",
        "UPDATE stock_public_heads SET protected=randomblob(length(protected))",
        "UPDATE stock_grants SET protected=randomblob(length(protected))",
        "INSERT INTO stock_orders(actor,operation_id,order_id,revision,protected) SELECT actor,operation_id,randomblob(32),1,x'01' FROM stock_operations WHERE family=1 LIMIT 1",
    ] {
        let mut r = Rig::new().await;
        seed(&r, "10").await;
        let command = command(&r, 90, true).await;
        consent(&r, &command).await;
        let request = request(&r, &command).await;
        let provider = reopen(&mut r).await;
        let mut raw = database(&r).await;
        provider.gate.arm_root_seal(r.authority_schema());
        let mut pending = Box::pin(
            r.store
                .prepare_stock_acceptance(request, r.enrollment.proof()),
        );
        assert!(futures::poll!(pending.as_mut()).is_pending());
        provider.gate.entered();
        sqlx::raw_sql(statement).execute(&mut raw).await.unwrap();
        provider.gate.release();
        assert_eq!(
            pending.await.unwrap_err().code(),
            "recovery_required",
            "{statement}"
        );
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT count(*) FROM stock_operations WHERE family=2")
                .fetch_one(&mut raw)
                .await
                .unwrap(),
            0
        );
        raw.close().await.unwrap();
        r.store.close().await.unwrap();
    }
}

#[tokio::test]
async fn final_clock_recheck_refuses_expiry_and_rollback_after_protection_without_reserving() {
    for at in [149, 152, 230, 300] {
        let mut r = Rig::new().await;
        seed(&r, "10").await;
        let command = command(&r, 90, true).await;
        consent(&r, &command).await;
        let request = request(&r, &command).await;
        let provider = reopen(&mut r).await;
        r.clock.0.store(155, Ordering::SeqCst);
        provider.gate.arm_root_seal(r.authority_schema());
        let mut pending = Box::pin(
            r.store
                .prepare_stock_acceptance(request, r.enrollment.proof()),
        );
        assert!(futures::poll!(pending.as_mut()).is_pending());
        provider.gate.entered();
        r.clock.0.store(at, Ordering::SeqCst);
        provider.gate.release();
        let error = pending.await.unwrap_err();
        assert_eq!(
            error.code(),
            match at {
                149 | 152 => "workspace_unavailable",
                230 => "deadline_exceeded",
                _ => "grant_expired",
            }
        );
        r.clock.0.store(150, Ordering::SeqCst);
        assert_pool(&r, 80, 10, 0, 1).await;
        assert_pool(&r, 81, 10, 0, 1).await;
        r.store.close().await.unwrap();
    }
}

#[tokio::test]
async fn consent_checks_owner_subject_and_final_expiry_before_advancing_the_ledger() {
    let mut r = Rig::new().await;
    seed(&r, "10").await;
    let command = command(&r, 90, true).await;
    let namespace = SellerAuthoritySelection::from_attachment(r.enrollment.input());
    let child = StockGrantEnrollment::prepare(
        &namespace,
        "consent-recovery-device".into(),
        UnixSeconds::new(200).unwrap(),
        StockGrantScope::full_inventory(),
    )
    .unwrap();
    assert!(matches!(
        r.store
            .enroll_stock_grant(
                r.binding.clone(),
                inventory_minimum(&r).await,
                r.enrollment.proof(),
                &child,
            )
            .await
            .unwrap(),
        StockGrantOutcome::Committed(_)
    ));
    let subject = child.input().grant_id();
    let make_consent = |expires| {
        StockConsentCapture::prepare(
            namespace.clone(),
            subject,
            StockConsentMode::RecoverOnly,
            StockResources::all_pools(),
            UnixSeconds::new(expires).unwrap(),
            CapturedOrderAcceptance::parse(command.protected_wire()).unwrap(),
        )
        .unwrap()
    };
    let before = inventory_minimum(&r).await;
    for (expires, error) in [
        (301, OperationError::DeadlineExceeded),
        (201, OperationError::Unauthorized),
    ] {
        let scope = make_consent(expires);
        assert_eq!(
            r.store
                .issue_stock_consent(r.binding.clone(), before, &scope, r.enrollment.proof())
                .await,
            Err(error)
        );
        assert_eq!(inventory_minimum(&r).await, before);
    }

    let scope = make_consent(160);
    let provider = reopen(&mut r).await;
    r.clock.0.store(155, Ordering::SeqCst);
    provider.gate.arm_root_seal(r.authority_schema());
    let proof = r.enrollment.proof();
    let mut pending =
        Box::pin(
            r.store
                .issue_stock_consent(r.binding.clone(), before, &scope, proof),
        );
    assert!(futures::poll!(pending.as_mut()).is_pending());
    provider.gate.entered();
    r.clock.0.store(160, Ordering::SeqCst);
    provider.gate.release();
    assert_eq!(pending.await, Err(OperationError::DeadlineExceeded));
    assert_eq!(inventory_minimum(&r).await, before);
    let operation = command.context().operation_id();
    assert!(
        r.store
            .stock_consent(r.binding.clone(), before, operation, subject, proof)
            .await
            .unwrap()
            .is_none()
    );

    r.clock.0.store(155, Ordering::SeqCst);
    let StockConsentOutcome::Committed(receipt) = r
        .store
        .issue_stock_consent(r.binding.clone(), before, &scope, proof)
        .await
        .unwrap()
    else {
        panic!("the original consent must commit before its expiry");
    };
    let after = inventory_minimum(&r).await;
    assert_eq!(after, receipt.checkpoint());
    assert_eq!(receipt.transaction_id(), scope.transaction_id());
    assert_eq!(receipt.expires_at().get(), 160);

    r.clock.0.store(160, Ordering::SeqCst);
    assert_eq!(
        r.store
            .issue_stock_consent(r.binding.clone(), after, &scope, proof)
            .await
            .unwrap(),
        StockConsentOutcome::Committed(receipt)
    );
    assert_eq!(inventory_minimum(&r).await, after);
    r.store.close().await.unwrap();
}

#[tokio::test]
async fn competing_orders_share_one_pool_and_cannot_both_acquire_its_last_available_stock() {
    let r = Rig::new().await;
    seed(&r, "4").await;
    retain(&r, "request_other_order").await;
    let first = command(&r, 90, false).await;
    let second = command_snapshot(
        &r,
        91,
        false,
        &inspect_named(&r, "request_other_order").await,
    );
    consent(&r, &first).await;
    consent(&r, &second).await;
    let a = request(&r, &first).await;
    let b = request(&r, &second).await;
    let (a, b) = futures::join!(
        r.store.prepare_stock_acceptance(a, r.enrollment.proof()),
        r.store.prepare_stock_acceptance(b, r.enrollment.proof())
    );
    assert!(matches!(a.unwrap(), StockAcceptanceOutcome::Prepared(_)));
    assert_eq!(b.unwrap_err().code(), "stale_state");
    assert_pool(&r, 80, 1, 3, 2).await;
    let mut raw = database(&r).await;
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM stock_orders")
            .fetch_one(&mut raw)
            .await
            .unwrap(),
        1
    );
    raw.close().await.unwrap();
    r.store.close().await.unwrap();
}

#[tokio::test]
async fn explicitly_authorized_future_promise_fences_the_order_without_inventing_a_stock_hold() {
    let r = Rig::new().await;
    r.retain(&r.capture("listing_fixed")).await;
    retain(&r, "request_future_promise").await;
    let snapshot = inspect_named(&r, "request_future_promise").await;
    let command = command_snapshot(&r, 90, false, &snapshot);
    consent(&r, &command).await;
    let receipt = prepare(&r, &command).await.unwrap();
    assert!(receipt.held_pools().is_empty());
    assert_eq!(receipt.allocation_count(), 0);
    assert_eq!(
        prepare(&r, &command).await.unwrap().attempt(),
        receipt.attempt()
    );
    let mut raw = database(&r).await;
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM stock_pools")
            .fetch_one(&mut raw)
            .await
            .unwrap(),
        0
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM stock_movements")
            .fetch_one(&mut raw)
            .await
            .unwrap(),
        0
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM stock_orders")
            .fetch_one(&mut raw)
            .await
            .unwrap(),
        1
    );
    raw.close().await.unwrap();
    r.store.close().await.unwrap();
}

#[tokio::test]
async fn variable_weight_reserves_the_whole_authorized_line_maximum_using_explicit_units() {
    let r = Rig::new().await;
    r.retain(&r.capture("listing_fixed")).await;
    retain(&r, "request_variable_weight").await;
    physical(&r,serde_json::json!({"type":"stock.create_pool","context":context(&r,80),"input":{"id":pool(80),"label":"measured produce","unit":"kg","tick_scale":"3","initial_quantity":"10"}})).await;
    let snapshot = inspect_named(&r, "request_variable_weight").await;
    let line = &snapshot.terms().lines()[0];
    physical(&r,serde_json::json!({"type":"stock.map_option","context":context(&r,82),"input":{"listing":line.source().coordinate(),"option_id":line.option_id(),"pool_id":pool(80),"expected_mapping_version":"0","per_sale_unit":{"amount":"0.5","unit":"kg"}}})).await;
    let command = command_snapshot(&r, 90, false, &snapshot);
    consent(&r, &command).await;
    let receipt = prepare(&r, &command).await.unwrap();
    assert_eq!(receipt.held_pools().len(), 1);
    // Three nominal bunches at0.5kg are1.5kg; this request authorizes an
    // entire line maximum of2kg, which is the actual preparatory backing.
    assert_pool(&r, 80, 8000, 2000, 2).await;
    assert_eq!(
        prepare(&r, &command).await.unwrap().attempt(),
        receipt.attempt()
    );
    r.store.close().await.unwrap();
}

#[tokio::test]
async fn current_recovery_only_consent_recovers_original_after_deadlines_without_fresh_holds() {
    let r = Rig::new().await;
    seed(&r, "10").await;
    let command = command(&r, 90, true).await;
    consent(&r, &command).await;
    let original = prepare(&r, &command).await.unwrap();
    r.clock.0.store(250, Ordering::SeqCst);
    let child = StockGrantEnrollment::prepare(
        &SellerAuthoritySelection::from_attachment(r.enrollment.input()),
        "recovery operator".into(),
        UnixSeconds::new(290).unwrap(),
        StockGrantScope::full_inventory(),
    )
    .unwrap();
    assert!(matches!(
        r.store
            .enroll_stock_grant(
                r.binding.clone(),
                inventory_minimum(&r).await,
                r.enrollment.proof(),
                &child
            )
            .await
            .unwrap(),
        StockGrantOutcome::Committed(_)
    ));
    let binding = r
        .store
        .authenticate(child.input().clone(), child.proof())
        .await
        .unwrap();
    let capture = StockConsentCapture::prepare(
        SellerAuthoritySelection::from_attachment(r.enrollment.input()),
        child.input().grant_id(),
        StockConsentMode::RecoverOnly,
        StockResources::all_pools(),
        UnixSeconds::new(280).unwrap(),
        CapturedOrderAcceptance::parse(command.protected_wire()).unwrap(),
    )
    .unwrap();
    assert!(matches!(
        r.store
            .issue_stock_consent(
                r.binding.clone(),
                inventory_minimum(&r).await,
                &capture,
                r.enrollment.proof()
            )
            .await
            .unwrap(),
        StockConsentOutcome::Committed(_)
    ));
    let (private, public, _inventory) = minima(&r).await;
    let request = StockAcceptanceRequest::capture(
        binding,
        inventory_minimum(&r).await,
        private,
        public,
        &command,
    )
    .unwrap();
    let StockAcceptanceOutcome::Prepared(recovered) = r
        .store
        .prepare_stock_acceptance(request, child.proof())
        .await
        .unwrap()
    else {
        panic!();
    };
    assert_eq!(recovered.attempt(), original.attempt());
    assert_eq!(recovered.held_pools(), original.held_pools());
    assert_pool(&r, 80, 9, 1, 2).await;
    assert_pool(&r, 81, 8, 2, 2).await;
    r.store.close().await.unwrap();
}

#[tokio::test]
async fn recovery_only_scope_never_admits_a_missing_original_operation() {
    let r = Rig::new().await;
    seed(&r, "10").await;
    let command = command(&r, 90, false).await;
    let scope = StockConsentCapture::prepare(
        SellerAuthoritySelection::from_attachment(r.enrollment.input()),
        r.enrollment.input().grant_id(),
        StockConsentMode::RecoverOnly,
        StockResources::all_pools(),
        UnixSeconds::new(230).unwrap(),
        CapturedOrderAcceptance::parse(command.protected_wire()).unwrap(),
    )
    .unwrap();
    assert!(matches!(
        r.store
            .issue_stock_consent(
                r.binding.clone(),
                inventory_minimum(&r).await,
                &scope,
                r.enrollment.proof()
            )
            .await
            .unwrap(),
        StockConsentOutcome::Committed(_)
    ));
    assert_eq!(
        prepare(&r, &command).await.unwrap_err().code(),
        "unauthorized"
    );
    assert_pool(&r, 80, 10, 0, 1).await;
    r.store.close().await.unwrap();
}

#[tokio::test]
async fn explicit_incomplete_excess_unknown_line_incompatible_units_and_stale_versions_refuse_atomically()
 {
    for (path, value, code) in [
        (
            "/input/allocation/allocations/1/quantity/amount",
            serde_json::json!("1"),
            "invalid_command",
        ),
        (
            "/input/allocation/allocations/1/quantity/amount",
            serde_json::json!("3"),
            "invalid_command",
        ),
        (
            "/input/allocation/allocations/1/line_id",
            serde_json::json!("fa".repeat(32)),
            "invalid_command",
        ),
        (
            "/input/allocation/allocations/1/quantity/unit",
            serde_json::json!("kg"),
            "invalid_command",
        ),
        (
            "/input/allocation/allocations/1/expected_pool_version",
            serde_json::json!("2"),
            "stale_state",
        ),
    ] {
        let r = Rig::new().await;
        seed(&r, "10").await;
        let original = command(&r, 90, true).await;
        let mut raw: serde_json::Value = serde_json::from_slice(original.protected_wire()).unwrap();
        *raw.pointer_mut(path).unwrap() = value;
        raw["context"]["approval"] = serde_json::Value::Null;
        let unsigned = CapturedOrderAcceptance::parse(&serde_json::to_vec(&raw).unwrap()).unwrap();
        raw["context"]["approval"] = serde_json::json!({"intent_digest":unsigned.approval_intent_digest(),"scope":"orders.accept","expires_at":"230"});
        let command = CapturedOrderAcceptance::parse(&serde_json::to_vec(&raw).unwrap()).unwrap();
        consent(&r, &command).await;
        let before = inventory_minimum(&r).await;
        assert_eq!(
            prepare(&r, &command).await.unwrap_err().code(),
            code,
            "{path}"
        );
        assert_eq!(inventory_minimum(&r).await, before);
        assert_pool(&r, 80, 10, 0, 1).await;
        assert_pool(&r, 81, 10, 0, 1).await;
        r.store.close().await.unwrap();
    }
}

#[tokio::test]
async fn retained_catalog_eight_keeps_consent_without_admitting_preparation() {
    let r = Rig::with_catalog(8).await;
    seed(&r, "10").await;
    let captured = command(&r, 90, false).await;
    consent(&r, &captured).await;
    let before = minima(&r).await;
    let mut raw = database(&r).await;
    let counts = || {
        sqlx::query_as::<_, (i64, i64, i64)>(
            "SELECT (SELECT count(*) FROM stock_operations),
                    (SELECT count(*) FROM stock_orders),
                    (SELECT count(*) FROM stock_movements)",
        )
    };
    let retained_rows = counts().fetch_one(&mut raw).await.unwrap();
    assert_eq!(retained_rows.1, 0);
    assert_eq!(
        prepare(&r, &captured).await.unwrap_err(),
        OperationError::UnsupportedOperation
    );
    assert_eq!(minima(&r).await, before);
    assert_eq!(counts().fetch_one(&mut raw).await.unwrap(), retained_rows);
    assert_pool(&r, 80, 10, 0, 1).await;
    assert_pool(&r, 81, 10, 0, 1).await;
    let catalog: i64 = sqlx::query_scalar("PRAGMA user_version")
        .fetch_one(&mut raw)
        .await
        .unwrap();
    assert_eq!(catalog, 8);
    raw.close().await.unwrap();
    r.store.close().await.unwrap();
}

#[tokio::test]
async fn acceptance_requires_each_current_preparation_basis_before_holding_stock() {
    use radroots_domain::{CheckpointDigest, CheckpointRef, OrderId, TermsDigest};
    use serde_json::{Value, json};

    let r = Rig::new().await;
    seed(&r, "10").await;
    let original = command(&r, 95, false).await;
    let expected = original.context().expected().unwrap();
    let coverage = expected.checkpoint();
    let different_coverage = CheckpointRef::new(
        CheckpointDigest::from_bytes([0x97; 32]),
        coverage.sequence(),
        coverage.coverage(),
        coverage.missing().to_vec(),
    )
    .unwrap();
    let wire: Value = serde_json::from_slice(original.protected_wire()).unwrap();
    let cases = [
        (
            "/context/expected/order_id",
            json!(OrderId::from_bytes([0x98; 32])),
        ),
        ("/context/expected/seller_sequence", json!("1")),
        (
            "/context/expected/buyer_head",
            json!(RecordId::from_bytes([0x99; 32])),
        ),
        ("/context/expected/checkpoint", json!(different_coverage)),
        (
            "/input/terms_digest",
            json!(TermsDigest::from_bytes([0x9a; 32])),
        ),
    ];
    for (index, (field, value)) in cases.into_iter().enumerate() {
        let mut candidate = wire.clone();
        candidate["context"] = json!(context(&r, 90 + index as u8));
        candidate["context"]["expected"] = json!(expected);
        *candidate.pointer_mut(field).unwrap() = value;
        let pending =
            CapturedOrderAcceptance::parse(&serde_json::to_vec(&candidate).unwrap()).unwrap();
        candidate["context"]["approval"] = json!({
            "intent_digest": pending.approval_intent_digest(),
            "scope": "orders.accept",
            "expires_at": "230",
        });
        let stale =
            CapturedOrderAcceptance::parse(&serde_json::to_vec(&candidate).unwrap()).unwrap();
        consent(&r, &stale).await;
        let before = minima(&r).await;
        assert_eq!(
            prepare(&r, &stale).await.unwrap_err(),
            OperationError::StaleState,
            "{field}"
        );
        assert_eq!(minima(&r).await, before);
        assert_pool(&r, 80, 10, 0, 1).await;
        assert_pool(&r, 81, 10, 0, 1).await;
    }
    consent(&r, &original).await;
    let accepted = prepare(&r, &original).await.unwrap();
    assert_eq!(accepted.order_id(), expected.order_id());
    assert_pool(&r, 80, 7, 3, 2).await;
    assert_pool(&r, 81, 10, 0, 1).await;
    r.store.close().await.unwrap();
}

#[tokio::test]
async fn fresh_acceptance_authenticates_both_source_checkpoint_minimums_before_holding_stock() {
    use radroots_domain::CheckpointDigest;
    use radroots_storage::workspace::seller_stock::StockSourceCheckpointRef;

    let r = Rig::new().await;
    seed(&r, "10").await;
    let command = command(&r, 90, true).await;
    consent(&r, &command).await;
    let (source, listing, inventory) = minima(&r).await;
    assert!(source.authorization().is_some());
    assert!(listing.authorization().is_some());

    let foreign = Rig::new().await;
    let foreign_authority = foreign.enrollment.input().authority();
    assert_ne!(foreign_authority, listing.authority());
    foreign.store.close().await.unwrap();

    let incorrect_head = Some(CheckpointDigest::from_bytes([0x9b; 32]));
    assert_ne!(source.head(), incorrect_head);
    assert_ne!(listing.head(), incorrect_head);
    let changed_source = |revision, head| {
        StockSourceCheckpointRef::from_host_metadata(source.authority(), revision, head)
            .unwrap()
            .with_optional_authorization(source.authorization())
    };
    let changed_listing = |authority, revision, head| {
        StockListingCheckpointRef::from_host_metadata(authority, revision, head)
            .unwrap()
            .with_optional_authorization(listing.authorization())
    };
    let stale = WorkspaceError::StaleCheckpoint;
    for (reason, private, public, refused) in [
        (
            "private authorization is absent",
            source.with_optional_authorization(None),
            listing,
            stale,
        ),
        (
            "private minimum is in the future",
            changed_source(
                Sequence::new(source.revision().get() + 1).unwrap(),
                source.head(),
            ),
            listing,
            stale,
        ),
        (
            "private minimum has a different head",
            changed_source(source.revision(), incorrect_head),
            listing,
            stale,
        ),
        (
            "listing authorization is absent",
            source,
            listing.with_optional_authorization(None),
            stale,
        ),
        (
            "listing minimum is in the future",
            source,
            changed_listing(
                listing.authority(),
                Sequence::new(listing.revision().get() + 1).unwrap(),
                listing.head(),
            ),
            stale,
        ),
        (
            "listing minimum has a different head",
            source,
            changed_listing(listing.authority(), listing.revision(), incorrect_head),
            stale,
        ),
        (
            "listing minimum is from a different authority",
            source,
            changed_listing(foreign_authority, listing.revision(), listing.head()),
            WorkspaceError::StaleAuthority,
        ),
    ] {
        let request = StockAcceptanceRequest::capture(
            r.binding.clone(),
            inventory,
            private,
            public,
            &command,
        )
        .unwrap();
        assert_eq!(
            r.store
                .prepare_stock_acceptance(request, r.enrollment.proof())
                .await
                .unwrap_err(),
            OperationError::Workspace(refused),
            "{reason}"
        );
        assert_eq!(minima(&r).await, (source, listing, inventory));
    }
    assert_pool(&r, 80, 10, 0, 1).await;
    assert_pool(&r, 81, 10, 0, 1).await;

    let accepted = prepare(&r, &command).await.unwrap();
    assert_eq!(
        accepted.attempt().operation_id(),
        command.context().operation_id()
    );
    assert_eq!(accepted.held_pools().len(), 2);
    assert_pool(&r, 80, 9, 1, 2).await;
    assert_pool(&r, 81, 8, 2, 2).await;
    r.store.close().await.unwrap();
}

#[tokio::test]
async fn acceptance_consent_requires_the_exact_command_and_pool_scope() {
    let r = Rig::new().await;
    seed(&r, "10").await;
    let original = command(&r, 90, false).await;
    let changed = command(&r, 90, true).await;
    assert_eq!(
        original.context().operation_id(),
        changed.context().operation_id()
    );
    assert_ne!(original.digest(), changed.digest());
    consent(&r, &original).await;
    let before = minima(&r).await;
    assert_eq!(
        prepare(&r, &changed).await.unwrap_err(),
        OperationError::IdempotencyConflict
    );
    assert_eq!(minima(&r).await, before);
    assert_pool(&r, 80, 10, 0, 1).await;
    assert_pool(&r, 81, 10, 0, 1).await;
    let receipt = prepare(&r, &original).await.unwrap();
    assert_eq!(
        receipt.attempt().operation_id(),
        original.context().operation_id()
    );
    assert_pool(&r, 80, 7, 3, 2).await;
    assert_pool(&r, 81, 10, 0, 1).await;
    r.store.close().await.unwrap();

    let r = Rig::new().await;
    seed(&r, "10").await;
    for (operation, allowed_pool) in [(91, 81), (92, 80)] {
        let captured = command(&r, operation, false).await;
        let scope = StockConsentCapture::prepare(
            SellerAuthoritySelection::from_attachment(r.enrollment.input()),
            r.enrollment.input().grant_id(),
            StockConsentMode::ExecuteAndRecover,
            StockResources::pools(vec![pool(allowed_pool)]).unwrap(),
            UnixSeconds::new(230).unwrap(),
            CapturedOrderAcceptance::parse(captured.protected_wire()).unwrap(),
        )
        .unwrap();
        assert!(matches!(
            r.store
                .issue_stock_consent(
                    r.binding.clone(),
                    inventory_minimum(&r).await,
                    &scope,
                    r.enrollment.proof()
                )
                .await
                .unwrap(),
            StockConsentOutcome::Committed(_)
        ));
        let before = minima(&r).await;
        if allowed_pool == 81 {
            assert_eq!(
                prepare(&r, &captured).await.unwrap_err(),
                OperationError::Unauthorized
            );
            assert_eq!(minima(&r).await, before);
            assert_pool(&r, 80, 10, 0, 1).await;
        } else {
            let receipt = prepare(&r, &captured).await.unwrap();
            assert_eq!(
                receipt.attempt().operation_id(),
                captured.context().operation_id()
            );
            assert_pool(&r, 80, 7, 3, 2).await;
        }
        assert_pool(&r, 81, 10, 0, 1).await;
    }
    r.store.close().await.unwrap();
}
