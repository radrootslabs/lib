use super::*;
#[path = "authority_codec_tests.rs"]
mod authority_codec_tests;
#[path = "tests/checkpoint_projection.rs"]
mod checkpoint_projection;
pub(in crate::workspace::stock) fn catalog_authority_schema(catalog: i64) -> &'static str {
    match catalog {
        1 => "radroots.seller_stock.authority.v1",
        2 => "radroots.seller_stock.authority.v2",
        3 => "radroots.seller_stock.authority.v3",
        4 => "radroots.seller_stock.authority.v4",
        5 => "radroots.seller_stock.authority.v5",
        6 => "radroots.seller_stock.authority.v6",
        7 => "radroots.seller_stock.authority.v7",
        8 => "radroots.seller_stock.authority.v8",
        9 => "radroots.seller_stock.authority.v9",
        10 => "radroots.seller_stock.authority.v10",
        11 => "radroots.seller_stock.authority.v11",
        12 => "radroots.seller_stock.authority.v12",
        13 => "radroots.seller_stock.authority.v13",
        14 => "radroots.seller_stock.authority.v14",
        15 => "radroots.seller_stock.authority.v15",
        16 => "radroots.seller_stock.authority.v16",
        17 => "radroots.seller_stock.authority.v17",
        18 => "radroots.seller_stock.authority.v18",
        19 => "radroots.seller_stock.authority.v19",
        20 => "radroots.seller_stock.authority.v20",
        _ => panic!("unsupported private stock fixture catalog"),
    }
}
use crate::workspace::{
    fs::Kind,
    tests::{CryptoFixture, participant},
};
use radroots_domain::{CommandContextData, OperationId, PoolId, UnixSeconds};
use radroots_storage::{
    command::OperationError,
    inventory::{InventoryCheckpointRef, InventoryRequest, InventoryStore},
};
struct Clock;
impl WorkspaceClock for Clock {
    fn now(&self) -> Result<UnixSeconds, WorkspaceError> {
        Ok(UnixSeconds::new(100).unwrap())
    }
}

#[tokio::test]
async fn grant_set_confirmation_requires_exact_history_and_bounds_materialization() {
    let mut connection = SqliteConnection::connect("sqlite::memory:").await.unwrap();
    for (_, _, _, statement) in schema::objects(schema::CURRENT).unwrap() {
        sqlx::raw_sql(statement)
            .execute(&mut connection)
            .await
            .unwrap();
    }
    let owner = GrantId::from_bytes([1; 32]);
    let protected = b"synthetic retained grant";
    let expected = grants::single_state(owner, protected).unwrap();
    assert_eq!(
        grants::check_state(&mut connection, expected).await,
        Err(WorkspaceError::Capacity)
    );
    sqlx::query("INSERT INTO stock_grants(grant_id,protected) VALUES(?,?)")
        .bind(owner.as_bytes().as_slice())
        .bind(protected.as_slice())
        .execute(&mut connection)
        .await
        .unwrap();
    assert_eq!(grants::check_state(&mut connection, expected).await, Ok(()));

    let mut transaction = connection.begin().await.unwrap();
    sqlx::query("INSERT INTO stock_grant_changes(transaction_id,revision,protected) VALUES(?,3,?)")
        .bind([2_u8; 32].as_slice())
        .bind(protected.as_slice())
        .execute(&mut *transaction)
        .await
        .unwrap();
    let next =
        StockAuthorizationRef::from_host_metadata(Sequence::new(2).unwrap(), expected.digest())
            .unwrap();
    assert_eq!(
        grants::check_state(&mut transaction, expected).await,
        Err(WorkspaceError::RecoveryRequired)
    );
    assert_eq!(
        grants::check_state(&mut transaction, next).await,
        Err(WorkspaceError::RecoveryRequired)
    );
    transaction.rollback().await.unwrap();
    assert_eq!(grants::check_state(&mut connection, expected).await, Ok(()));

    sqlx::raw_sql("PRAGMA ignore_check_constraints=ON")
        .execute(&mut connection)
        .await
        .unwrap();
    for (length, result) in [
        (0, Err(WorkspaceError::RecoveryRequired)),
        (262144, Ok(())),
        (262145, Err(WorkspaceError::RecoveryRequired)),
    ] {
        let mut row = connection.begin().await.unwrap();
        assert_eq!(
            sqlx::query("UPDATE stock_grants SET protected=zeroblob(?) WHERE grant_id=?")
                .bind(length)
                .bind(owner.as_bytes().as_slice())
                .execute(&mut *row)
                .await
                .unwrap()
                .rows_affected(),
            1
        );
        let exact = grants::single_state(owner, &vec![0; length as usize]).unwrap();
        assert_eq!(grants::check_state(&mut row, exact).await, result);
        row.rollback().await.unwrap();
    }
    sqlx::raw_sql("PRAGMA ignore_check_constraints=OFF")
        .execute(&mut connection)
        .await
        .unwrap();
    assert_eq!(grants::check_state(&mut connection, expected).await, Ok(()));

    for id in 2..=65 {
        sqlx::query("INSERT INTO stock_grants(grant_id,protected) VALUES(?,?)")
            .bind([id; 32].as_slice())
            .bind(protected.as_slice())
            .execute(&mut connection)
            .await
            .unwrap();
        if id == 64 {
            assert_eq!(
                grants::check_state(&mut connection, expected).await,
                Err(WorkspaceError::RecoveryRequired)
            );
        }
    }
    assert_eq!(
        grants::check_state(&mut connection, expected).await,
        Err(WorkspaceError::Capacity)
    );
    connection.close().await.unwrap();
}

#[tokio::test]
async fn current_grant_set_reopens_with_original_namespace_after_one_grant_change() {
    let fixture = CryptoFixture::new();
    let path = fixture.root().join("grant-reopen");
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
    let context = CommandContextData::new(
        OperationId::from_bytes([7; 32]),
        binding.actor(),
        enrollment.input().workspace_id(),
        enrollment.input().authority(),
        enrollment.input().route_digest(),
        None,
        None,
        UnixSeconds::new(150).unwrap(),
        None,
    )
    .unwrap();
    let wire = serde_json::json!({"type":"stock.create_pool","context":context,"input":{"id":PoolId::from_bytes([8;32]),"label":"reopen","unit":"each","tick_scale":"0","initial_quantity":"1"}});
    let copy = enrollment
        .proof()
        .with_secret(|bytes| AttachmentProof::from_protected_input(bytes))
        .unwrap();
    let result = store
        .execute_inventory(
            InventoryRequest::from_protected_wire(
                binding.clone(),
                minimum,
                &serde_json::to_vec(&wire).unwrap(),
            )
            .unwrap(),
            copy,
        )
        .await
        .unwrap();
    let minimum = match result {
        radroots_storage::inventory::InventoryOutcome::Committed(v) => v.checkpoint(),
        _ => panic!("creation must confirm"),
    };
    let grant = StockGrantEnrollment::prepare(
        &SellerAuthoritySelection::from_attachment(enrollment.input()),
        "device".into(),
        UnixSeconds::new(200).unwrap(),
        StockGrantScope::full_inventory(),
    )
    .unwrap();
    let mut raw = SqliteConnection::connect_with(
        &sqlx::sqlite::SqliteConnectOptions::new().filename(path.join("stock_execution_v1.sqlite")),
    )
    .await
    .unwrap();
    for (trigger, expected) in [
        (
            "CREATE TRIGGER fault BEFORE INSERT ON stock_grants BEGIN SELECT RAISE(IGNORE); END",
            WorkspaceError::StorageFailure,
        ),
        (
            "CREATE TRIGGER fault BEFORE INSERT ON stock_grant_changes BEGIN SELECT RAISE(IGNORE); END",
            WorkspaceError::StorageFailure,
        ),
        (
            "CREATE TRIGGER fault BEFORE UPDATE ON stock_authority BEGIN SELECT RAISE(IGNORE); END",
            WorkspaceError::RecoveryRequired,
        ),
    ] {
        sqlx::raw_sql(trigger).execute(&mut raw).await.unwrap();
        assert_eq!(
            store
                .enroll_stock_grant(binding.clone(), minimum, enrollment.proof(), &grant)
                .await,
            Err(expected),
            "{trigger}"
        );
        let current = store
            .stock_authority(enrollment.input().clone(), enrollment.proof())
            .await
            .unwrap();
        assert_eq!(current.inventory_checkpoint(), Some(minimum));
        assert_eq!(
            sqlx::query_as::<_, (i64, i64)>(
                "SELECT (SELECT count(*) FROM stock_grants),(SELECT count(*) FROM stock_grant_changes)",
            )
            .fetch_one(&mut raw)
            .await
            .unwrap(),
            (1, 0)
        );
        sqlx::raw_sql("DROP TRIGGER fault")
            .execute(&mut raw)
            .await
            .unwrap();
    }
    let StockGrantOutcome::Committed(receipt) = store
        .enroll_stock_grant(binding.clone(), minimum, enrollment.proof(), &grant)
        .await
        .unwrap()
    else {
        panic!("the original grant must commit on retry");
    };
    assert_eq!(receipt.transaction_id(), grant.transaction_id());
    assert_eq!(receipt.grant_id(), grant.input().grant_id());
    Box::pin(grants::verify_retained_change_bindings(
        &mut raw,
        &fixture.crypto(),
        &store,
        &enrollment,
        &binding,
        minimum,
        &grant,
    ))
    .await;
    raw.close().await.unwrap();
    store.close().await.unwrap();
    std::fs::copy(
        path.join("stock_execution_v1.sqlite"),
        fixture.root().join("synthetic-before-revocation.sqlite"),
    )
    .unwrap();
    let namespace = Namespace::acquire_kind(&path, false, Kind::SellerStock).unwrap();
    let mut connection = SqliteConnection::connect_with(
        &sqlx::sqlite::SqliteConnectOptions::new()
            .filename(namespace.database_path())
            .read_only(true),
    )
    .await
    .unwrap();
    assert_eq!(schema::admit(&mut connection).await, Ok(schema::CURRENT));
    assert_eq!(schema::integrity(&mut connection).await, Ok(()));
    let root: Vec<u8> = sqlx::query_scalar("SELECT protected FROM stock_authority")
        .fetch_one(&mut connection)
        .await
        .unwrap();
    let clear = fixture
        .crypto()
        .open_stock_root(enrollment.input(), schema::CURRENT, &root)
        .await
        .unwrap();
    let authority = clear
        .expose_secret(|bytes| Authority::decode(bytes, schema::CURRENT))
        .unwrap();
    clear.expose_secret(|bytes| {
        let original:serde_json::Value=serde_json::from_slice(bytes).unwrap();
        assert_eq!(original["inventory"]["mappings"],"0");
        for bad in [serde_json::json!([]),serde_json::json!({"revision":"1","pools":"1","movements":"1","head":original["inventory"]["head"]})] {
            let mut value=original.clone();value["inventory"]=bad;
            assert!(Authority::decode(&serde_json::to_vec(&value).unwrap(),schema::CURRENT).is_err());
        }
        for bad in [
            serde_json::json!([]),
            serde_json::json!({"revision":"0","records":"0","parts":"0"}),
            serde_json::json!({"revision":"0","records":"0","parts":"0","head":null,"extra":true}),
            serde_json::json!({"revision":"1","records":"0","parts":"2","head":"01".repeat(32)}),
            serde_json::json!({"revision":"1","records":"0","parts":"13","head":"01".repeat(32)}),
            serde_json::json!({"revision":"1","records":"2","parts":"3","head":"01".repeat(32)}),
        ] {
            let mut value=original.clone();value["sources"]=bad;
            assert!(Authority::decode(&serde_json::to_vec(&value).unwrap(),schema::CURRENT).is_err());
        }
    });
    assert_eq!(authority.input, *enrollment.input());
    assert_eq!(
        grants::check_state(&mut connection, authority.authorization.unwrap()).await,
        Ok(())
    );
    assert!(
        read(&mut connection, enrollment.input(), &fixture.crypto())
            .await
            .is_ok()
    );
    connection.close().await.unwrap();
    drop(namespace);
    let reopened = NativeWorkspace::open_seller_stock(
        &path,
        enrollment.input().clone(),
        fixture.crypto(),
        Arc::new(Clock),
    )
    .await
    .unwrap();
    let authorized = reopened
        .authenticate(grant.input().clone(), grant.proof())
        .await
        .unwrap();
    assert_eq!(authorized.input().grant_id(), receipt.grant_id());
    reopened.close().await.unwrap();
}

#[tokio::test]
async fn current_and_retained_roots_bind_the_complete_namespace_with_distinct_catalog_contexts() {
    use radroots_storage::workspace::seller_stock::SellerAuthoritySelection;
    use serde_json::json;
    let fixture = CryptoFixture::new();
    let (owner, _, _) = SellerStockConfig::new(
        participant(),
        participant(),
        "root-context",
        UnixSeconds::new(200).unwrap(),
    )
    .unwrap()
    .enroll(
        UnixSeconds::new(100).unwrap(),
        WorkspaceId::from_bytes([1; 32]),
        ExecutorId::from_bytes([2; 32]),
        GrantId::from_bytes([3; 32]),
        AttachmentProof::from_protected_input(&[7; 32]).unwrap(),
    )
    .unwrap();
    let namespace = SellerAuthoritySelection::from_attachment(&owner);
    let caller = namespace.attachment(GrantId::from_bytes([9; 32])).unwrap();
    let crypto = fixture.crypto();
    let clear = b"synthetic context payload";
    for version in 4..=schema::CURRENT {
        let current = crypto
            .seal_stock_root(&owner, version, clear)
            .await
            .unwrap();
        crypto
            .open_stock_root(&caller, version, &current)
            .await
            .unwrap()
            .expose_secret(|bytes| assert_eq!(bytes, clear));
        let retained = crypto.seal_stock_root(&owner, 3, clear).await.unwrap();
        assert!(crypto.open_stock_root(&caller, 3, &retained).await.is_err());
        assert!(crypto.open_stock_root(&owner, 3, &current).await.is_err());
        assert!(
            crypto
                .open_stock_root(&owner, if version == 4 { 5 } else { version - 1 }, &current)
                .await
                .is_err()
        );
        let value = serde_json::to_value(&namespace).unwrap();
        let other_key = "c6047f9441ed7d6d3045406e95c07cd85c778e4b8cef3ca7abac09b95c709ee5";
        for (path, bad) in [
            ("/workspace_id", json!("0b".repeat(32))),
            ("/authority/executor_id", json!("0b".repeat(32))),
            ("/authority/generation", json!("2")),
            ("/participant", json!(other_key)),
            ("/endpoint", json!("local://another-namespace")),
            ("/endpoint_identity", json!(other_key)),
            ("/checkpoint/digest", json!("0b".repeat(32))),
            ("/route_digest", json!("0b".repeat(32))),
        ] {
            let mut changed = value.clone();
            *changed.pointer_mut(path).unwrap() = bad;
            let selected: SellerAuthoritySelection = serde_json::from_value(changed).unwrap();
            assert!(
                crypto
                    .open_stock_root(
                        &selected.attachment(GrantId::from_bytes([9; 32])).unwrap(),
                        version,
                        &current
                    )
                    .await
                    .is_err(),
                "{path}"
            );
        }
    }
}

#[tokio::test]
async fn retained_inventory_v2_keeps_original_records_and_refuses_new_correction_without_upgrade() {
    retained_inventory_catalog(2).await;
}
#[tokio::test]
async fn retained_inventory_v3_preserves_correction_and_original_records_without_upgrade() {
    retained_inventory_catalog(3).await;
}
#[tokio::test]
async fn retained_inventory_v4_preserves_scoped_grants_and_original_effects_without_adding_mappings()
 {
    retained_inventory_catalog(4).await;
}
#[tokio::test]
async fn retained_inventory_v5_preserves_mappings_and_never_adds_source_tables() {
    retained_inventory_catalog(5).await;
}
#[tokio::test]
async fn retained_inventory_v6_preserves_original_physical_and_source_capabilities() {
    retained_inventory_catalog(6).await;
}
#[tokio::test]
async fn retained_inventory_v7_keeps_consent_ledger_without_public_source_tables() {
    retained_inventory_catalog(7).await;
}
#[tokio::test]
async fn retained_v8_preserves_physical_and_private_source_progress_with_public_sources() {
    retained_inventory_catalog(8).await;
}
#[tokio::test]
async fn retained_v9_preserves_prior_families_and_acceptance_admission() {
    retained_inventory_catalog(9).await;
}
#[tokio::test]
async fn retained_v10_preserves_prior_families_and_signing_plan_retention() {
    retained_inventory_catalog(10).await;
}
#[tokio::test]
async fn retained_v11_preserves_prior_families_and_adds_claims_and_obtained_evidence() {
    assert_eq!(schema::CURRENT, 20);
    retained_inventory_catalog(11).await;
}
// Exact catalog fixtures exercise retained/successor codecs; they are not
// evidence from a predecessor executable or a factory migration.
pub(super) async fn literal_catalog(
    fixture: &CryptoFixture,
    path: &std::path::Path,
    catalog: i64,
) -> (AttachmentInput, AttachmentProof) {
    let (input, proof, record) = SellerStockConfig::new(
        participant(),
        participant(),
        "retained-stock-owner",
        UnixSeconds::new(200).unwrap(),
    )
    .unwrap()
    .enroll(
        UnixSeconds::new(100).unwrap(),
        WorkspaceId::from_bytes([1; 32]),
        ExecutorId::from_bytes([2; 32]),
        GrantId::from_bytes([3; 32]),
        AttachmentProof::from_protected_input(&[0xA3; 32]).unwrap(),
    )
    .unwrap();
    literal_catalog_contents(
        fixture,
        path,
        catalog,
        &input,
        record,
        TransactionId::from_bytes([9; 32]),
    )
    .await;
    (input, proof)
}

/// Creates an exact retained schema/root with a caller's enrollment and key.
/// This is literal-shape/current-code evidence, never predecessor-binary evidence.
pub(in crate::workspace::stock) async fn literal_enrollment_catalog(
    fixture: &CryptoFixture,
    path: &std::path::Path,
    catalog: i64,
    enrollment: &StockEnrollment,
) {
    assert!(matches!(catalog, 8..=19));
    let record = enrollment.record.lock().unwrap().take().unwrap();
    literal_catalog_contents(
        fixture,
        path,
        catalog,
        enrollment.input(),
        record,
        enrollment.transaction_id(),
    )
    .await;
}
async fn literal_catalog_contents(
    fixture: &CryptoFixture,
    path: &std::path::Path,
    catalog: i64,
    input: &AttachmentInput,
    record: GrantRecord,
    transaction: TransactionId,
) {
    let input = input.clone();
    // Literal retained catalog/root shapes from published creation/correction source; not predecessor-binary evidence.
    let crypto = fixture.crypto();
    let grant_clear = if catalog >= 4 {
        StockGrantRecord::from_enrollment(record)
            .unwrap()
            .encode()
            .unwrap()
    } else {
        record.encode().unwrap()
    };
    let grant = if catalog >= 4 {
        crypto
            .seal_stock_record(&input, "grant", input.grant_id().as_bytes(), &grant_clear)
            .await
            .unwrap()
    } else {
        crypto
            .seal_stock(&input, false, &grant_clear)
            .await
            .unwrap()
    };
    // The v4 namespace, grant2 and operation3 envelopes remain frozen literals.
    let mut value = if catalog >= 4 {
        serde_json::json!({"version":4,"namespace":SellerAuthoritySelection::from_attachment(&input),"administrator":input.grant_id(),"transaction":transaction,"revocation":"1","inventory":{"revision":"0","pools":"0","movements":"0","head":null},"authorization":grants::single_state(input.grant_id(),&grant).unwrap()})
    } else {
        serde_json::json!({"version":catalog,"input":input,"transaction":transaction,"revocation":"1","inventory":{"revision":"0","pools":"0","movements":"0","head":null}})
    };
    if catalog >= 5 {
        value["version"] = serde_json::json!(catalog);
        value["inventory"]["mappings"] = serde_json::json!("0");
    }
    if catalog >= 6 {
        value["sources"] =
            serde_json::json!({"revision":"0","records":"0","parts":"0","head":null});
    }
    if catalog >= 7 {
        value["inventory"]["orders"] = serde_json::json!("0");
    }
    if matches!(catalog, 8..=19) {
        value["public_sources"] =
            serde_json::json!({"revision":"0","events":"0","heads":"0","parts":"0","head":null});
    }
    let clear = zeroize::Zeroizing::new(serde_json::to_vec(&value).unwrap());
    let root = crypto
        .seal_stock_root(&input, catalog, &clear)
        .await
        .unwrap();
    let namespace = Namespace::acquire_kind(path, true, Kind::SellerStock).unwrap();
    let mut connection = SqliteConnection::connect_with(
        &sqlx::sqlite::SqliteConnectOptions::new()
            .filename(namespace.database_path())
            .journal_mode(sqlx::sqlite::SqliteJournalMode::Wal)
            .synchronous(sqlx::sqlite::SqliteSynchronous::Full),
    )
    .await
    .unwrap();
    let mut tx = connection.begin_with("BEGIN IMMEDIATE").await.unwrap();
    for (_, _, _, sql) in schema::objects(catalog).unwrap() {
        sqlx::raw_sql(sql).execute(&mut *tx).await.unwrap();
    }
    sqlx::query("INSERT INTO stock_authority(singleton,protected) VALUES(1,?)")
        .bind(root)
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::query("INSERT INTO stock_grants(grant_id,protected) VALUES(?,?)")
        .bind(input.grant_id().as_bytes().as_slice())
        .bind(grant)
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::query(match catalog {
        2 => "PRAGMA user_version=2",
        3 => "PRAGMA user_version=3",
        4 => "PRAGMA user_version=4",
        5 => "PRAGMA user_version=5",
        6 => "PRAGMA user_version=6",
        7 => "PRAGMA user_version=7",
        8 => "PRAGMA user_version=8",
        9 => "PRAGMA user_version=9",
        10 => "PRAGMA user_version=10",
        11 => "PRAGMA user_version=11",
        12 => "PRAGMA user_version=12",
        13 => "PRAGMA user_version=13",
        14 => "PRAGMA user_version=14",
        15 => "PRAGMA user_version=15",
        16 => "PRAGMA user_version=16",
        17 => "PRAGMA user_version=17",
        18 => "PRAGMA user_version=18",
        19 => "PRAGMA user_version=19",
        _ => unreachable!(),
    })
    .execute(&mut *tx)
    .await
    .unwrap();
    tx.commit().await.unwrap();
    connection.close().await.unwrap();
    drop(namespace);
}

async fn verify_legacy_inventory_index(
    path: &std::path::Path,
    input: &AttachmentInput,
    crypto: &WorkspaceCrypto,
    binding: &WorkspaceBinding,
    expected: &radroots_storage::inventory::InventoryReceipt,
) {
    let operation = expected.attempt().operation_id();
    let mut raw = SqliteConnection::connect_with(
        &sqlx::sqlite::SqliteConnectOptions::new()
            .filename(path.join("stock_execution_v1.sqlite"))
            .foreign_keys(false),
    )
    .await
    .unwrap();
    assert_eq!(schema::admit(&mut raw).await, Ok(4));
    sqlx::query("PRAGMA ignore_check_constraints=ON")
        .execute(&mut raw)
        .await
        .unwrap();
    for change in [
        "UPDATE stock_operations SET grant_id=zeroblob(32) WHERE operation_id=?",
        "UPDATE stock_operations SET command_digest=zeroblob(32) WHERE operation_id=?",
        "UPDATE stock_operations SET transaction_id=zeroblob(32) WHERE operation_id=?",
        "UPDATE stock_operations SET pool_id=zeroblob(32) WHERE operation_id=?",
        "UPDATE stock_operations SET chain_head=zeroblob(32) WHERE operation_id=?",
        "UPDATE stock_operations SET revision=revision+1 WHERE operation_id=?",
        "UPDATE stock_operations SET revision=0 WHERE operation_id=?",
        "UPDATE stock_operations SET protected=zeroblob(0) WHERE operation_id=?",
        "DELETE FROM stock_movements WHERE operation_id=?",
    ] {
        let mut tx = raw.begin().await.unwrap();
        assert_eq!(
            sqlx::query(change)
                .bind(operation.as_bytes().as_slice())
                .execute(&mut *tx)
                .await
                .unwrap()
                .rows_affected(),
            1
        );
        assert!(
            matches!(
                Box::pin(inventory::read_operation(
                    &mut tx, input, crypto, binding, operation
                ))
                .await,
                Err(OperationError::RecoveryRequired)
            ),
            "{change}"
        );
        tx.rollback().await.unwrap();
    }
    sqlx::query("PRAGMA ignore_check_constraints=OFF")
        .execute(&mut raw)
        .await
        .unwrap();
    assert_eq!(schema::integrity(&mut raw).await, Ok(()));
    let restored = Box::pin(inventory::read_operation(
        &mut raw, input, crypto, binding, operation,
    ))
    .await
    .unwrap()
    .unwrap();
    assert_eq!(&restored.receipt, expected);
    raw.close().await.unwrap();
}

async fn retained_inventory_catalog(catalog: i64) {
    use radroots_storage::inventory::{InventoryCommandKind, InventoryOutcome};
    let fixture = CryptoFixture::new();
    let path = fixture.root().join("retained-v2");
    let (input, proof) = literal_catalog(&fixture, &path, catalog).await;
    let store =
        NativeWorkspace::open_seller_stock(&path, input.clone(), fixture.crypto(), Arc::new(Clock))
            .await
            .unwrap();
    let binding = store.authenticate(input.clone(), &proof).await.unwrap();
    let authority = store.stock_authority(input.clone(), &proof).await.unwrap();
    assert_eq!(authority.source_checkpoint().is_some(), catalog >= 6);
    assert_eq!(
        authority.listing_checkpoint().is_some(),
        matches!(catalog, 8..=18)
    );
    let minimum = authority.inventory_checkpoint().unwrap();
    assert_eq!(
        store
            .inspect_stock(
                binding.clone(),
                minimum,
                PoolId::from_bytes([8; 32]),
                proof
                    .with_secret(|bytes| AttachmentProof::from_protected_input(bytes))
                    .unwrap()
            )
            .await,
        Err(OperationError::UnsupportedOperation)
    );
    let context = CommandContextData::new(
        OperationId::from_bytes([7; 32]),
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
    let wire = serde_json::json!({"type":"stock.create_pool","context":context,"input":{"id":PoolId::from_bytes([8;32]),"label":"retained","unit":"each","tick_scale":"0","initial_quantity":"1"}});
    let copy = || {
        proof
            .with_secret(|bytes| AttachmentProof::from_protected_input(bytes))
            .unwrap()
    };
    let create = || {
        InventoryRequest::from_protected_wire(
            binding.clone(),
            minimum,
            &serde_json::to_vec(&wire).unwrap(),
        )
        .unwrap()
    };
    if matches!(catalog, 2 | 7) {
        let mut raw = SqliteConnection::connect_with(
            &sqlx::sqlite::SqliteConnectOptions::new()
                .filename(path.join("stock_execution_v1.sqlite")),
        )
        .await
        .unwrap();
        for trigger in [
            "CREATE TRIGGER fault BEFORE INSERT ON stock_movements BEGIN SELECT RAISE(IGNORE); END",
            "CREATE TRIGGER fault BEFORE INSERT ON stock_pools BEGIN SELECT RAISE(IGNORE); END",
            "CREATE TRIGGER fault BEFORE INSERT ON stock_operations BEGIN SELECT RAISE(IGNORE); END",
        ] {
            sqlx::raw_sql(trigger).execute(&mut raw).await.unwrap();
            assert_eq!(
                store.execute_inventory(create(), copy()).await,
                Err(OperationError::StorageFailure),
                "catalog {catalog}, {trigger}"
            );
            let authority = store.stock_authority(input.clone(), &proof).await.unwrap();
            assert_eq!(authority.inventory_checkpoint(), Some(minimum));
            let count: i64 = sqlx::query_scalar(
                "SELECT (SELECT count(*) FROM stock_pools)
                        +(SELECT count(*) FROM stock_operations)
                        +(SELECT count(*) FROM stock_movements)",
            )
            .fetch_one(&mut raw)
            .await
            .unwrap();
            assert_eq!(count, 0);
            sqlx::raw_sql("DROP TRIGGER fault")
                .execute(&mut raw)
                .await
                .unwrap();
        }
        raw.close().await.unwrap();
    }
    let created = match store.execute_inventory(create(), copy()).await.unwrap() {
        InventoryOutcome::Committed(receipt) => *receipt,
        InventoryOutcome::Unknown(_) => panic!("retained creation must confirm"),
    };
    assert_eq!(created.kind(), InventoryCommandKind::CreatePool);
    assert_eq!(created.pool().balances().physical().available.get(), 1);
    store.close().await.unwrap();
    let store =
        NativeWorkspace::open_seller_stock(&path, input.clone(), fixture.crypto(), Arc::new(Clock))
            .await
            .unwrap();
    assert_eq!(
        store
            .inventory_operation(
                binding.clone(),
                created.checkpoint(),
                OperationId::from_bytes([7; 32]),
                Some(created.attempt().command_digest()),
                copy()
            )
            .await
            .unwrap(),
        Some(created.clone())
    );
    if catalog == 4 {
        Box::pin(verify_legacy_inventory_index(
            &path,
            &input,
            &fixture.crypto(),
            &binding,
            &created,
        ))
        .await;
    }
    let mut mapping = serde_json::json!({"type":"stock.map_option","context":context,"input":{"listing":{"kind":30402,"author":participant(),"d":"0a".repeat(16)},"option_id":"0b".repeat(32),"pool_id":PoolId::from_bytes([8;32]),"expected_mapping_version":"0","per_sale_unit":{"amount":"1","unit":"each"}}});
    mapping["context"]["operation_id"] = serde_json::json!(OperationId::from_bytes([11; 32]));
    let map = || {
        InventoryRequest::from_protected_wire(
            binding.clone(),
            created.checkpoint(),
            &serde_json::to_vec(&mapping).unwrap(),
        )
        .unwrap()
    };
    if catalog == 5 {
        let mut raw = SqliteConnection::connect_with(
            &sqlx::sqlite::SqliteConnectOptions::new()
                .filename(path.join("stock_execution_v1.sqlite")),
        )
        .await
        .unwrap();
        sqlx::raw_sql(
            "CREATE TRIGGER fault BEFORE INSERT ON stock_mappings BEGIN SELECT RAISE(IGNORE); END",
        )
        .execute(&mut raw)
        .await
        .unwrap();
        assert_eq!(
            store.execute_inventory(map(), copy()).await,
            Err(OperationError::StorageFailure)
        );
        let authority = store.stock_authority(input.clone(), &proof).await.unwrap();
        assert_eq!(authority.inventory_checkpoint(), Some(created.checkpoint()));
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT count(*) FROM stock_mappings")
                .fetch_one(&mut raw)
                .await
                .unwrap(),
            0
        );
        sqlx::raw_sql("DROP TRIGGER fault")
            .execute(&mut raw)
            .await
            .unwrap();
        raw.close().await.unwrap();
    }
    let mapped = store.execute_inventory(map(), copy()).await;
    if catalog < 5 {
        assert_eq!(mapped, Err(OperationError::UnsupportedOperation));
    } else {
        let InventoryOutcome::Committed(mapped) = mapped.unwrap() else {
            panic!("retained mapping must confirm")
        };
        assert_eq!(mapped.mapping().unwrap().version().get(), 1);
        assert_eq!(mapped.pool(), created.pool());
    }
    let mut corrected = serde_json::json!({"type":"stock.adjust","context":context,"input":{"pool_id":PoolId::from_bytes([8;32]),"expected_version":"1","direction":"add","amount":"1","reason":"new correction profile"}});
    corrected["context"]["operation_id"] = serde_json::json!(OperationId::from_bytes([10; 32]));
    let correction = store
        .execute_inventory(
            InventoryRequest::from_protected_wire(
                binding.clone(),
                created.checkpoint(),
                &serde_json::to_vec(&corrected).unwrap(),
            )
            .unwrap(),
            copy(),
        )
        .await;
    let mut latest = created.checkpoint();
    if catalog == 2 {
        assert!(matches!(
            correction,
            Err(OperationError::UnsupportedOperation)
        ));
    } else {
        match correction.unwrap() {
            InventoryOutcome::Committed(value) => {
                assert_eq!(value.pool().version().get(), 2);
                assert_eq!(value.pool().balances().physical().available.get(), 2);
                latest = value.checkpoint();
            }
            InventoryOutcome::Unknown(_) => panic!("retained correction must confirm"),
        }
    }
    if catalog >= 6 {
        // The caller's minimum is newer than this original operation. A
        // hidden SQL identity must still fail protected absence verification.
        let mut raw = SqliteConnection::connect_with(
            &sqlx::sqlite::SqliteConnectOptions::new()
                .filename(path.join("stock_execution_v1.sqlite"))
                .foreign_keys(false),
        )
        .await
        .unwrap();
        sqlx::query("UPDATE stock_operations SET operation_id=? WHERE operation_id=?")
            .bind([0x78_u8; 32].as_slice())
            .bind([7_u8; 32].as_slice())
            .execute(&mut raw)
            .await
            .unwrap();
        assert!(matches!(
            store
                .inventory_operation(
                    binding.clone(),
                    latest,
                    OperationId::from_bytes([7; 32]),
                    None,
                    copy()
                )
                .await,
            Err(OperationError::RecoveryRequired
                | OperationError::Workspace(WorkspaceError::RecoveryRequired))
        ));
        assert!(matches!(
            store
                .execute_inventory(
                    InventoryRequest::from_protected_wire(
                        binding.clone(),
                        latest,
                        &serde_json::to_vec(&wire).unwrap()
                    )
                    .unwrap(),
                    copy()
                )
                .await,
            Err(OperationError::RecoveryRequired
                | OperationError::Workspace(WorkspaceError::RecoveryRequired))
        ));
        sqlx::query("UPDATE stock_operations SET operation_id=? WHERE operation_id=?")
            .bind([7_u8; 32].as_slice())
            .bind([0x78_u8; 32].as_slice())
            .execute(&mut raw)
            .await
            .unwrap();
        raw.close().await.unwrap();
        assert_eq!(
            store
                .inventory_operation(
                    binding.clone(),
                    latest,
                    OperationId::from_bytes([7; 32]),
                    None,
                    copy()
                )
                .await
                .unwrap(),
            Some(created.clone())
        );
    }
    if catalog >= 4 {
        let child = StockGrantEnrollment::prepare(
            &SellerAuthoritySelection::from_attachment(&input),
            "retained-device".into(),
            UnixSeconds::new(200).unwrap(),
            StockGrantScope::full_inventory(),
        )
        .unwrap();
        let receipt = match store
            .enroll_stock_grant(binding.clone(), latest, &proof, &child)
            .await
            .unwrap()
        {
            StockGrantOutcome::Committed(value) => value,
            _ => panic!("retained grant must confirm"),
        };
        latest = latest.with_authorization(receipt.authorization());
        let delegated = store
            .authenticate(child.input().clone(), child.proof())
            .await
            .unwrap();
        let child_proof = child
            .proof()
            .with_secret(|bytes| AttachmentProof::from_protected_input(bytes))
            .unwrap();
        assert_eq!(
            store
                .pool(delegated, latest, PoolId::from_bytes([8; 32]), child_proof)
                .await
                .unwrap()
                .unwrap()
                .snapshot()
                .balances()
                .physical()
                .available
                .get(),
            2
        );
    }
    store.close().await.unwrap();
    let reopened =
        NativeWorkspace::open_seller_stock(&path, input.clone(), fixture.crypto(), Arc::new(Clock))
            .await
            .unwrap();
    assert_eq!(
        reopened
            .inventory_operation(
                binding.clone(),
                latest,
                OperationId::from_bytes([7; 32]),
                None,
                copy()
            )
            .await
            .unwrap(),
        Some(created)
    );
    reopened.close().await.unwrap();
    let mut connection = SqliteConnection::connect_with(
        &sqlx::sqlite::SqliteConnectOptions::new().filename(path.join("stock_execution_v1.sqlite")),
    )
    .await
    .unwrap();
    assert_eq!(schema::admit(&mut connection).await.unwrap(), catalog);
    let protected: Vec<u8> =
        sqlx::query_scalar("SELECT protected FROM stock_operations WHERE operation_id=?")
            .bind(OperationId::from_bytes([7; 32]).as_bytes().as_slice())
            .fetch_one(&mut connection)
            .await
            .unwrap();
    let old = if matches!(catalog, 7..=18) {
        let retained = ledger::read(
            &mut connection,
            &input,
            &fixture.crypto(),
            OperationId::from_bytes([7; 32]),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(retained.header.version, 5);
        assert_eq!(retained.header.family.code(), 0);
        retained.body
    } else {
        let old = fixture
            .crypto()
            .open_stock_record_for_catalog(
                &input,
                "operation",
                OperationId::from_bytes([7; 32]).as_bytes(),
                catalog,
                &protected,
            )
            .await
            .unwrap();
        old.expose_secret(|bytes| zeroize::Zeroizing::new(bytes.to_vec()))
    };
    {
        let bytes = old.as_slice();
        let value: serde_json::Value = serde_json::from_slice(bytes).unwrap();
        let value = if catalog >= 4 {
            assert_eq!(value["version"], if catalog == 4 { 3 } else { 4 });
            if catalog == 4 {
                assert!(value.get("mapping").is_none());
            } else {
                assert_eq!(value["mapping"], serde_json::Value::Null);
            }
            value["operation"].clone()
        } else {
            value
        };
        assert_eq!(value["version"], if catalog == 2 { 1 } else { 2 });
        if catalog == 2 {
            assert!(value.get("before").is_none());
        } else {
            assert_eq!(value["before"], serde_json::Value::Null);
        }
    }
    if catalog >= 6 {
        // Exercise the actual minimum/projection witness after provider IO,
        // inside a real SQL transaction. Row counts and the protected header
        // stay unchanged while one referenced ciphertext changes.
        for part in [false, true] {
            if part && !matches!(catalog, 7..=18) {
                continue;
            }
            let (authority, _, _, _) = read(&mut connection, &input, &fixture.crypto())
                .await
                .unwrap();
            let minimum = radroots_storage::inventory::InventoryCheckpointRef::from_host_metadata(
                input.authority(),
                Sequence::new(0).unwrap(),
                None,
            )
            .unwrap()
            .with_optional_authorization(authority.authorization);
            let witness = inventory::grant_minimum(
                &mut connection,
                &input,
                &fixture.crypto(),
                &binding,
                &authority,
                minimum,
            )
            .await
            .unwrap();
            let (select, mutate, restore) = if part {
                (
                    "SELECT protected FROM stock_operation_parts WHERE operation_id=? AND part=0",
                    "UPDATE stock_operation_parts SET protected=randomblob(length(protected)) WHERE operation_id=? AND part=0",
                    "UPDATE stock_operation_parts SET protected=? WHERE operation_id=? AND part=0",
                )
            } else {
                (
                    "SELECT protected FROM stock_movements WHERE operation_id=?",
                    "UPDATE stock_movements SET protected=randomblob(length(protected)) WHERE operation_id=?",
                    "UPDATE stock_movements SET protected=? WHERE operation_id=?",
                )
            };
            let original: Vec<u8> = sqlx::query_scalar(select)
                .bind(OperationId::from_bytes([7; 32]).as_bytes().as_slice())
                .fetch_one(&mut connection)
                .await
                .unwrap();
            sqlx::query(mutate)
                .bind(OperationId::from_bytes([7; 32]).as_bytes().as_slice())
                .execute(&mut connection)
                .await
                .unwrap();
            let mut tx = connection.begin_with("BEGIN IMMEDIATE").await.unwrap();
            assert_eq!(
                witness.confirm(&mut tx).await,
                Err(OperationError::RecoveryRequired)
            );
            tx.rollback().await.unwrap();
            sqlx::query(restore)
                .bind(original)
                .bind(OperationId::from_bytes([7; 32]).as_bytes().as_slice())
                .execute(&mut connection)
                .await
                .unwrap();
            let mut tx = connection.begin_with("BEGIN IMMEDIATE").await.unwrap();
            assert_eq!(witness.confirm(&mut tx).await, Ok(()));
            tx.rollback().await.unwrap();
        }
    }
    sqlx::query(match catalog {
        2 => "PRAGMA user_version=3",
        3 => "PRAGMA user_version=4",
        4 => "PRAGMA user_version=5",
        5 => "PRAGMA user_version=6",
        6 => "PRAGMA user_version=7",
        7 => "PRAGMA user_version=6",
        8 => "PRAGMA user_version=7",
        9 => "PRAGMA user_version=8",
        10 => "PRAGMA user_version=9",
        11 => "PRAGMA user_version=10",
        12 => "PRAGMA user_version=11",
        13 => "PRAGMA user_version=12",
        14 => "PRAGMA user_version=13",
        15 => "PRAGMA user_version=14",
        16 => "PRAGMA user_version=15",
        17 => "PRAGMA user_version=16",
        18 => "PRAGMA user_version=17",
        _ => unreachable!(),
    })
    .execute(&mut connection)
    .await
    .unwrap();
    connection.close().await.unwrap();
    assert!(
        NativeWorkspace::open_seller_stock(&path, input, fixture.crypto(), Arc::new(Clock))
            .await
            .is_err()
    );
}
#[tokio::test]
async fn retained_enrollment_v1_authenticates_but_never_auto_creates_inventory() {
    let fixture = CryptoFixture::new();
    let path = fixture.root().join("retained-v1");
    let (input, proof, record) = SellerStockConfig::new(
        participant(),
        participant(),
        "retained-stock-owner",
        UnixSeconds::new(200).unwrap(),
    )
    .unwrap()
    .enroll(
        UnixSeconds::new(100).unwrap(),
        WorkspaceId::from_bytes([1; 32]),
        ExecutorId::from_bytes([2; 32]),
        GrantId::from_bytes([3; 32]),
        AttachmentProof::from_protected_input(&[0xA3; 32]).unwrap(),
    )
    .unwrap();
    // Exact version1 shape introduced by a4cc1a1c; this is a literal retained
    // codec/catalog fixture, not a claim that a predecessor binary ran here.
    let clear=zeroize::Zeroizing::new(serde_json::to_vec(&serde_json::json!({"version":1,"input":input,"transaction":TransactionId::from_bytes([9;32]),"revocation":"1"})).unwrap());
    let crypto = fixture.crypto();
    let root = crypto.seal_stock(&input, true, &clear).await.unwrap();
    let grant = crypto
        .seal_stock(&input, false, &record.encode().unwrap())
        .await
        .unwrap();
    let namespace = Namespace::acquire_kind(&path, true, Kind::SellerStock).unwrap();
    let mut connection = SqliteConnection::connect_with(
        &sqlx::sqlite::SqliteConnectOptions::new()
            .filename(namespace.database_path())
            .journal_mode(sqlx::sqlite::SqliteJournalMode::Wal)
            .synchronous(sqlx::sqlite::SqliteSynchronous::Full),
    )
    .await
    .unwrap();
    let mut tx = connection.begin_with("BEGIN IMMEDIATE").await.unwrap();
    for (_, _, _, sql) in schema::objects(1).unwrap() {
        sqlx::raw_sql(sql).execute(&mut *tx).await.unwrap();
    }
    sqlx::query("INSERT INTO stock_authority(singleton,protected) VALUES(1,?)")
        .bind(root)
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::query("INSERT INTO stock_grants(grant_id,protected) VALUES(?,?)")
        .bind(input.grant_id().as_bytes().as_slice())
        .bind(grant)
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::query("PRAGMA user_version=1")
        .execute(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    connection.close().await.unwrap();
    drop(namespace);
    let store =
        NativeWorkspace::open_seller_stock(&path, input.clone(), fixture.crypto(), Arc::new(Clock))
            .await
            .unwrap();
    let binding = store.authenticate(input.clone(), &proof).await.unwrap();
    assert!(
        store
            .stock_authority(input.clone(), &proof)
            .await
            .unwrap()
            .inventory_checkpoint()
            .is_none()
    );
    let context = CommandContextData::new(
        OperationId::from_bytes([7; 32]),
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
    let wire = serde_json::json!({"type":"stock.create_pool","context":context,"input":{"id":PoolId::from_bytes([8;32]),"label":"retained","unit":"each","tick_scale":"0","initial_quantity":"1"}});
    let request = InventoryRequest::from_protected_wire(
        binding,
        InventoryCheckpointRef::from_host_metadata(
            input.authority(),
            Sequence::new(0).unwrap(),
            None,
        )
        .unwrap(),
        &serde_json::to_vec(&wire).unwrap(),
    )
    .unwrap();
    let copy = proof
        .with_secret(|b| AttachmentProof::from_protected_input(b))
        .unwrap();
    assert!(matches!(
        store.execute_inventory(request, copy).await,
        Err(OperationError::UnsupportedOperation)
    ));
    store.close().await.unwrap();
    let mut connection = SqliteConnection::connect_with(
        &sqlx::sqlite::SqliteConnectOptions::new()
            .filename(path.join("stock_execution_v1.sqlite"))
            .read_only(true),
    )
    .await
    .unwrap();
    assert_eq!(schema::admit(&mut connection).await.unwrap(), 1);
    connection.close().await.unwrap();
}

#[tokio::test]
async fn retained_v12_preserves_initial_installation_catalog_without_upgrade() {
    assert_eq!(schema::CURRENT, 20);
    retained_inventory_catalog(12).await;
}

#[tokio::test]
async fn retained_v13_authenticates_literal_catalog_and_original_inventory_records() {
    assert_eq!(schema::CURRENT, 20);
    retained_inventory_catalog(13).await;
}

#[tokio::test]
async fn retained_v14_authenticates_literal_catalog_and_original_inventory_records() {
    assert_eq!(schema::CURRENT, 20);
    retained_inventory_catalog(14).await;
}

#[tokio::test]
async fn retained_v15_authenticates_literal_catalog_and_original_inventory_records() {
    assert_eq!(schema::CURRENT, 20);
    retained_inventory_catalog(15).await;
}

#[tokio::test]
async fn retained_v16_authenticates_literal_catalog_and_original_inventory_records() {
    assert_eq!(schema::CURRENT, 20);
    retained_inventory_catalog(16).await;
}

#[tokio::test]
async fn retained_v17_authenticates_original_delivery_catalog_without_upgrade() {
    assert_eq!(schema::CURRENT, 20);
    retained_inventory_catalog(17).await;
}

#[tokio::test]
async fn retained_v18_authenticates_original_rewrap_catalog_without_upgrade() {
    assert_eq!(schema::CURRENT, 20);
    retained_inventory_catalog(18).await;
}

#[tokio::test]
async fn retained_v19_preserves_deficit_catalog_without_obligation_transition_table_or_upgrade() {
    assert_eq!(schema::CURRENT, 20);
    let fixture = CryptoFixture::new();
    let path = fixture.root().join("retained19");
    let (input, proof) = literal_catalog(&fixture, &path, 19).await;
    let store =
        NativeWorkspace::open_seller_stock(&path, input.clone(), fixture.crypto(), Arc::new(Clock))
            .await
            .unwrap();
    let binding = store.authenticate(input.clone(), &proof).await.unwrap();
    assert_eq!(binding.actor().participant(), input.participant());
    store.close().await.unwrap();
    let mut raw = SqliteConnection::connect_with(
        &sqlx::sqlite::SqliteConnectOptions::new().filename(path.join("stock_execution_v1.sqlite")),
    )
    .await
    .unwrap();
    assert_eq!(
        sqlx::query_scalar::<_, i64>("PRAGMA user_version")
            .fetch_one(&mut raw)
            .await
            .unwrap(),
        19
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM sqlite_schema WHERE type='table' AND name='stock_deficits'"
        )
        .fetch_one(&mut raw)
        .await
        .unwrap(),
        1
    );
    assert_eq!(sqlx::query_scalar::<_,i64>("SELECT count(*) FROM sqlite_schema WHERE type='table' AND name='stock_obligation_changes'").fetch_one(&mut raw).await.unwrap(),0);
    raw.close().await.unwrap();
}

#[tokio::test]
async fn stock_enrollment_rechecks_time_before_writing_its_first_catalog() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct EnrollmentClock {
        readings: &'static [u64],
        called: AtomicUsize,
    }
    impl WorkspaceClock for EnrollmentClock {
        fn now(&self) -> Result<UnixSeconds, WorkspaceError> {
            let index = self.called.fetch_add(1, Ordering::SeqCst);
            UnixSeconds::new(self.readings[index]).map_err(|_| WorkspaceError::Unavailable)
        }
    }

    let cases: &[(&[u64], WorkspaceError)] = &[
        (&[100, 0], WorkspaceError::Unavailable),
        (&[100, 200], WorkspaceError::GrantExpired),
        (&[100, 100, 0], WorkspaceError::Unavailable),
        (&[100, 100, 200], WorkspaceError::GrantExpired),
    ];
    for &(readings, expected) in cases {
        let fixture = CryptoFixture::new();
        let path = fixture.root().join("enrollment-clock");
        let enrollment = StockEnrollment::prepare(
            SellerStockConfig::new(
                participant(),
                participant(),
                "enrollment clock",
                UnixSeconds::new(200).unwrap(),
            )
            .unwrap(),
            &Clock,
        )
        .unwrap();
        let clock = Arc::new(EnrollmentClock {
            readings,
            called: AtomicUsize::new(0),
        });
        assert_eq!(
            NativeWorkspace::initialize_seller_stock(
                &path,
                &enrollment,
                fixture.crypto(),
                clock.clone()
            )
            .await
            .err(),
            Some(expected),
            "{readings:?}",
        );
        assert_eq!(clock.called.load(Ordering::SeqCst), readings.len());

        let mut reader = SqliteConnection::connect_with(
            &sqlx::sqlite::SqliteConnectOptions::new()
                .filename(path.join("stock_execution_v1.sqlite"))
                .read_only(true),
        )
        .await
        .unwrap();
        let catalog: i64 = sqlx::query_scalar("PRAGMA user_version")
            .fetch_one(&mut reader)
            .await
            .unwrap();
        let stock_tables: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM sqlite_master WHERE name IN ('stock_authority','stock_grants')",
        )
        .fetch_one(&mut reader)
        .await
        .unwrap();
        assert_eq!(catalog, 0);
        assert_eq!(stock_tables, 0);
        reader.close().await.unwrap();

        assert_eq!(
            NativeWorkspace::initialize_seller_stock(
                &path,
                &enrollment,
                fixture.crypto(),
                Arc::new(Clock)
            )
            .await
            .err(),
            Some(WorkspaceError::RecoveryRequired),
        );
    }
}

#[tokio::test]
async fn legacy_stock_revocation_rechecks_time_and_confirms_both_protected_writes() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct FinalClock {
        final_time: u64,
        calls: AtomicUsize,
    }
    impl WorkspaceClock for FinalClock {
        fn now(&self) -> Result<UnixSeconds, WorkspaceError> {
            let first = self.calls.fetch_add(1, Ordering::SeqCst) == 0;
            UnixSeconds::new(if first { 100 } else { self.final_time })
                .map_err(|_| WorkspaceError::Unavailable)
        }
    }

    let fixture = CryptoFixture::new();
    let path = fixture.root().join("legacy-revocation");
    let (input, proof) = literal_catalog(&fixture, &path, 2).await;
    let namespace = Namespace::acquire_kind(&path, false, Kind::SellerStock).unwrap();
    let crypto = fixture.crypto();
    let mut db = SqliteConnection::connect_with(
        &sqlx::sqlite::SqliteConnectOptions::new()
            .filename(namespace.database_path())
            .journal_mode(sqlx::sqlite::SqliteJournalMode::Wal)
            .synchronous(sqlx::sqlite::SqliteSynchronous::Full),
    )
    .await
    .unwrap();
    let snapshot = || {
        sqlx::query_as::<_, (Vec<u8>, Vec<u8>)>(
            "SELECT (SELECT protected FROM stock_authority WHERE singleton=1),
                    (SELECT protected FROM stock_grants)",
        )
    };
    let before = snapshot().fetch_one(&mut db).await.unwrap();

    for (final_time, expected) in [
        (0, WorkspaceError::Unavailable),
        (200, WorkspaceError::GrantExpired),
    ] {
        let clock = FinalClock {
            final_time,
            calls: AtomicUsize::new(0),
        };
        assert_eq!(
            revoke(&mut db, &namespace, &input, &crypto, &clock, &input, &proof).await,
            Err(expected)
        );
        assert_eq!(clock.calls.load(Ordering::SeqCst), 2);
        assert_eq!(snapshot().fetch_one(&mut db).await.unwrap(), before);
    }
    for statement in [
        "CREATE TRIGGER fault BEFORE UPDATE ON stock_authority BEGIN SELECT RAISE(IGNORE); END",
        "CREATE TRIGGER fault BEFORE UPDATE ON stock_grants BEGIN SELECT RAISE(IGNORE); END",
    ] {
        sqlx::raw_sql(statement).execute(&mut db).await.unwrap();
        assert_eq!(
            revoke(&mut db, &namespace, &input, &crypto, &Clock, &input, &proof).await,
            Err(WorkspaceError::RecoveryRequired)
        );
        sqlx::query("DROP TRIGGER fault")
            .execute(&mut db)
            .await
            .unwrap();
        assert_eq!(snapshot().fetch_one(&mut db).await.unwrap(), before);
    }

    revoke(&mut db, &namespace, &input, &crypto, &Clock, &input, &proof)
        .await
        .unwrap();
    let after = snapshot().fetch_one(&mut db).await.unwrap();
    assert_ne!(after.0, before.0);
    assert_ne!(after.1, before.1);
    let (authority, record, _, _) = read(&mut db, &input, &crypto).await.unwrap();
    assert_eq!(authority.catalog, 2);
    assert_eq!(authority.revocation.get(), 2);
    assert_eq!(
        record
            .authenticate(&input, &proof, Clock.now().unwrap())
            .err(),
        Some(WorkspaceError::GrantRevoked)
    );
    db.close().await.unwrap();
}
