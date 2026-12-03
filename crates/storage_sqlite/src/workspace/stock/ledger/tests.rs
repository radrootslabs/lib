//! Framing-only tests: these deliberately supply synthetic body data and do
//! not claim business admission or an accepted stock operation.
use super::*;
use crate::workspace::tests::{CryptoFixture, participant};
use radroots_domain::{ActorRole, OrderId, UnixSeconds};

fn selection() -> AttachmentInput {
    let (input, _, _) = SellerStockConfig::new(
        participant(),
        participant(),
        "frame-fixture",
        UnixSeconds::new(200).unwrap(),
    )
    .unwrap()
    .enroll(
        UnixSeconds::new(100).unwrap(),
        WorkspaceId::from_bytes([1; 32]),
        ExecutorId::from_bytes([2; 32]),
        GrantId::from_bytes([3; 32]),
        AttachmentProof::from_protected_input(&[4; 32]).unwrap(),
    )
    .unwrap();
    input
}
fn header(input: &AttachmentInput) -> Header {
    Header {
        version: 5,
        family: Family::Acceptance,
        namespace: SellerAuthoritySelection::from_attachment(input),
        actor: ActorRef::new(
            participant(),
            ActorRole::Seller,
            None,
            Some(input.grant_id()),
        ),
        operation: OperationId::from_bytes([5; 32]),
        digest: CommandDigest::from_bytes([6; 32]),
        transaction: TransactionId::from_bytes([7; 32]),
        revision: Sequence::new(1).unwrap(),
        previous: None,
        head: CheckpointDigest::from_bytes([8; 32]),
        pool: None,
        order: Some(OrderId::from_bytes([9; 32])),
        related_operation: None,
        subject_grant: None,
        bytes: 0,
        parts: 0,
        body_digest: [0; 32],
    }
}
async fn database(input: &AttachmentInput) -> SqliteConnection {
    let mut connection = SqliteConnection::connect_with(
        &sqlx::sqlite::SqliteConnectOptions::new()
            .in_memory(true)
            .foreign_keys(true),
    )
    .await
    .unwrap();
    for (_, _, _, sql) in super::super::schema::objects(7).unwrap() {
        sqlx::raw_sql(sql).execute(&mut connection).await.unwrap();
    }
    // Only the foreign-key metadata needed by framing is installed. This is
    // not an enrolled NativeWorkspace and supplies no authenticated grant.
    sqlx::query("INSERT INTO stock_grants(grant_id,protected) VALUES(?,?)")
        .bind(input.grant_id().as_bytes().as_slice())
        .bind([1_u8].as_slice())
        .execute(&mut connection)
        .await
        .unwrap();
    connection
}
async fn insert(connection: &mut SqliteConnection, input: &AttachmentInput, prepared: &Prepared) {
    let value = header(input);
    let mut tx = connection.begin_with("BEGIN IMMEDIATE").await.unwrap();
    sqlx::query("INSERT INTO stock_operations(actor,grant_id,operation_id,command_digest,transaction_id,pool_id,revision,chain_head,protected,family,order_id,related_operation) VALUES(?,?,?,?,?,NULL,?,?,?,2,?,NULL)")
        .bind(input.participant().as_bytes().as_slice()).bind(input.grant_id().as_bytes().as_slice())
        .bind(value.operation.as_bytes().as_slice()).bind(value.digest.as_bytes().as_slice()).bind(value.transaction.as_bytes().as_slice())
        .bind(value.revision.get() as i64).bind(value.head.as_bytes().as_slice()).bind(&prepared.protected)
        .bind(value.order.unwrap().as_bytes().as_slice()).execute(&mut *tx).await.unwrap();
    prepared
        .insert_parts(&mut tx, value.actor, value.operation)
        .await
        .unwrap();
    tx.commit().await.unwrap();
}

#[cfg(test)]
#[test]
fn retained_continuation_requires_exact_order_operation_digest_and_a_later_revision() {
    let input = selection();
    let original = Header {
        related_operation: Some(OperationId::from_bytes([21; 32])),
        revision: Sequence::new(2).unwrap(),
        ..header(&input)
    };
    let matching = || Header {
        operation: OperationId::from_bytes([22; 32]),
        related_operation: original.related_operation,
        revision: Sequence::new(3).unwrap(),
        ..header(&input)
    };
    assert!(matching().continues_order(&original));
    for changed in [
        Header {
            related_operation: Some(OperationId::from_bytes([23; 32])),
            ..matching()
        },
        Header {
            order: Some(OrderId::from_bytes([24; 32])),
            ..matching()
        },
        Header {
            digest: CommandDigest::from_bytes([25; 32]),
            ..matching()
        },
        Header {
            revision: original.revision,
            ..matching()
        },
        Header {
            revision: Sequence::new(1).unwrap(),
            ..matching()
        },
    ] {
        assert!(!changed.continues_order(&original));
    }
}

#[tokio::test]
async fn actual_protected_multipart_body_roundtrips_exact_boundaries_and_sql_witnesses() {
    let fixture = CryptoFixture::new();
    let input = selection();
    let crypto = fixture.crypto();
    for length in [1, PART_BYTES, PART_BYTES + 1, BODY_MAX_BYTES] {
        let mut connection = database(&input).await;
        let body = vec![0x51; length];
        let prepared = prepare(&crypto, &input, header(&input), &body)
            .await
            .unwrap();
        assert_eq!(prepared.parts.len(), length.div_ceil(PART_BYTES));
        insert(&mut connection, &input, &prepared).await;
        let value = read(&mut connection, &input, &crypto, header(&input).operation)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(value.body.as_slice(), body.as_slice());
        assert_eq!(value.protected, prepared.protected);
        confirm_parts(
            &mut connection,
            value.header.actor,
            value.header.operation,
            value.parts_witness,
            value.header.parts,
        )
        .await
        .unwrap();
        sqlx::query("PRAGMA foreign_keys=OFF")
            .execute(&mut connection)
            .await
            .unwrap();
        sqlx::query("UPDATE stock_operation_parts SET grant_id=zeroblob(32) WHERE part=0")
            .execute(&mut connection)
            .await
            .unwrap();
        assert_eq!(
            confirm_parts(
                &mut connection,
                value.header.actor,
                value.header.operation,
                value.parts_witness,
                value.header.parts
            )
            .await,
            Err(OperationError::RecoveryRequired)
        );
        assert!(
            read(&mut connection, &input, &crypto, value.header.operation)
                .await
                .is_err()
        );
        sqlx::query("UPDATE stock_operation_parts SET grant_id=? WHERE part=0")
            .bind(input.grant_id().as_bytes().as_slice())
            .execute(&mut connection)
            .await
            .unwrap();
        sqlx::query("PRAGMA foreign_keys=ON")
            .execute(&mut connection)
            .await
            .unwrap();
        sqlx::query(
            "UPDATE stock_operation_parts SET protected=randomblob(length(protected)) WHERE part=0",
        )
        .execute(&mut connection)
        .await
        .unwrap();
        assert_eq!(
            confirm_parts(
                &mut connection,
                value.header.actor,
                value.header.operation,
                value.parts_witness,
                value.header.parts
            )
            .await,
            Err(OperationError::RecoveryRequired)
        );
        assert!(
            read(&mut connection, &input, &crypto, header(&input).operation)
                .await
                .is_err()
        );
        connection.close().await.unwrap();
    }
    assert!(matches!(
        prepare(&crypto, &input, header(&input), &[]).await,
        Err(OperationError::Workspace(WorkspaceError::Capacity))
    ));
    assert!(matches!(
        prepare(
            &crypto,
            &input,
            header(&input),
            &vec![0x51; BODY_MAX_BYTES + 1]
        )
        .await,
        Err(OperationError::Workspace(WorkspaceError::Capacity))
    ));
}

#[tokio::test]
async fn substituted_family_scope_and_missing_or_reordered_body_parts_refuse() {
    let fixture = CryptoFixture::new();
    let input = selection();
    let crypto = fixture.crypto();
    for statement in [
        "DELETE FROM stock_operation_parts WHERE part=1",
        "UPDATE stock_operation_parts SET protected=(SELECT protected FROM stock_operation_parts WHERE part=0) WHERE part=1",
        "UPDATE stock_operations SET command_digest=zeroblob(32)",
        "UPDATE stock_operations SET transaction_id=zeroblob(32)",
        "UPDATE stock_operations SET order_id=zeroblob(32)",
    ] {
        let mut connection = database(&input).await;
        let prepared = prepare(&crypto, &input, header(&input), &vec![0x51; PART_BYTES + 1])
            .await
            .unwrap();
        insert(&mut connection, &input, &prepared).await;
        sqlx::raw_sql(statement)
            .execute(&mut connection)
            .await
            .unwrap();
        assert!(
            read(&mut connection, &input, &crypto, header(&input).operation)
                .await
                .is_err()
        );
        connection.close().await.unwrap();
    }
    let mut bad = header(&input);
    bad.family = Family::Inventory;
    assert!(matches!(
        prepare(&crypto, &input, bad, b"frame").await,
        Err(OperationError::RecoveryRequired)
    ));
    let mut bad = header(&input);
    bad.related_operation = Some(OperationId::from_bytes([0xa1; 32]));
    assert!(matches!(
        prepare(&crypto, &input, bad, b"frame").await,
        Err(OperationError::RecoveryRequired)
    ));
}

#[tokio::test]
async fn stock_ledger_header_checks_each_scope_and_framing_field() {
    use serde_json::{Value, json};
    let fixture = CryptoFixture::new();
    let input = selection();
    let crypto = fixture.crypto();
    let accepted = prepare(&crypto, &input, header(&input), b"frame")
        .await
        .unwrap();
    let operation = accepted.header.operation;
    accepted.header.validate(&input, operation).unwrap();
    let original = serde_json::to_value(&accepted.header).unwrap();
    let other_key = "c6047f9441ed7d6d3045406e95c07cd85c778e4b8cef3ca7abac09b95c709ee5";
    for (field, value) in [
        ("/version", json!(4)),
        ("/namespace/workspace_id", json!("11".repeat(32))),
        ("/actor/participant", json!(other_key)),
        ("/actor/role", json!("buyer")),
        ("/actor/organization", json!(other_key)),
        ("/actor/grant_id", Value::Null),
        ("/operation", json!("12".repeat(32))),
        ("/revision", json!("0")),
        ("/previous", json!("13".repeat(32))),
        ("/pool", json!("14".repeat(32))),
        ("/order", Value::Null),
        ("/subject_grant", json!("15".repeat(32))),
        ("/bytes", json!(0)),
        ("/bytes", json!(BODY_MAX_BYTES + 1)),
        ("/parts", json!(2)),
    ] {
        let mut changed = original.clone();
        *changed.pointer_mut(field).unwrap() = value;
        let header: Header = serde_json::from_value(changed).unwrap();
        assert_eq!(
            header.validate(&input, operation),
            Err(OperationError::RecoveryRequired),
            "{field}"
        );
    }
}

#[tokio::test]
async fn stock_ledger_rows_must_agree_with_their_exact_protected_header() {
    let fixture = CryptoFixture::new();
    let input = selection();
    let crypto = fixture.crypto();
    let prepared = prepare(&crypto, &input, header(&input), b"original stock frame")
        .await
        .unwrap();
    let operation = prepared.header.operation;
    let mut connection = database(&input).await;
    insert(&mut connection, &input, &prepared).await;
    // Model an already-damaged main database, including damage a current
    // SQLite writer would reject before the owner could reopen the record.
    sqlx::raw_sql("PRAGMA foreign_keys=OFF; PRAGMA ignore_check_constraints=ON")
        .execute(&mut connection)
        .await
        .unwrap();
    for statement in [
        "UPDATE stock_operations SET grant_id=zeroblob(32)",
        "UPDATE stock_operations SET pool_id=randomblob(32)",
        "UPDATE stock_operations SET revision=0",
        "UPDATE stock_operations SET revision=2",
        "UPDATE stock_operations SET chain_head=zeroblob(32)",
        "UPDATE stock_operations SET family=1",
        "UPDATE stock_operations SET subject_grant=randomblob(32)",
        "UPDATE stock_operations SET related_operation=randomblob(32)",
    ] {
        let mut tx = connection.begin_with("BEGIN IMMEDIATE").await.unwrap();
        let result = sqlx::raw_sql(statement).execute(&mut *tx).await.unwrap();
        assert_eq!(result.rows_affected(), 1);
        assert_eq!(
            read(&mut tx, &input, &crypto, operation).await.err(),
            Some(OperationError::RecoveryRequired),
            "{statement}"
        );
        tx.rollback().await.unwrap();
    }
    let unchanged = read(&mut connection, &input, &crypto, operation)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(unchanged.protected, prepared.protected);
    assert_eq!(unchanged.body.as_slice(), b"original stock frame");
}

#[tokio::test]
async fn authenticated_body_parts_still_require_the_exact_length_and_digest() {
    let fixture = CryptoFixture::new();
    let input = selection();
    let crypto = fixture.crypto();
    let original = b"stock frame";
    let header = header(&input);
    let operation = header.operation;
    let part = part_id(header.actor, operation, 0);
    let prepared = prepare(&crypto, &input, header, original).await.unwrap();
    let mut connection = database(&input).await;
    insert(&mut connection, &input, &prepared).await;
    for bytes in [b"short".as_slice(), b"other frame".as_slice()] {
        let changed = crypto
            .seal_stock_record(&input, "operation_part", &part, bytes)
            .await
            .unwrap();
        let mut tx = connection.begin_with("BEGIN IMMEDIATE").await.unwrap();
        assert_eq!(
            sqlx::query("UPDATE stock_operation_parts SET protected=? WHERE part=0")
                .bind(changed)
                .execute(&mut *tx)
                .await
                .unwrap()
                .rows_affected(),
            1
        );
        assert_eq!(
            read(&mut tx, &input, &crypto, operation).await.err(),
            Some(OperationError::RecoveryRequired)
        );
        tx.rollback().await.unwrap();
    }
    let verified = read(&mut connection, &input, &crypto, operation)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(verified.body.as_slice(), original);
}

#[tokio::test]
async fn retained_part_witness_refuses_incomplete_or_out_of_bounds_sql_rows() {
    let fixture = CryptoFixture::new();
    let input = selection();
    let crypto = fixture.crypto();
    let mut connection = database(&input).await;
    let expected_body = vec![0x52; BODY_MAX_BYTES];
    let prepared = prepare(&crypto, &input, header(&input), &expected_body)
        .await
        .unwrap();
    insert(&mut connection, &input, &prepared).await;
    let actor = prepared.header.actor;
    let operation = prepared.header.operation;
    let (parts, witness) = raw_parts_witness(
        &mut connection,
        actor.participant().as_bytes(),
        operation.as_bytes(),
    )
    .await
    .unwrap();
    assert_eq!(usize::from(parts), MAX_PARTS);
    confirm_parts(&mut connection, actor, operation, witness, parts)
        .await
        .unwrap();
    for requested in [0, 1, MAX_PARTS as u8 + 1] {
        assert_eq!(
            confirm_parts(&mut connection, actor, operation, witness, requested).await,
            Err(OperationError::RecoveryRequired),
            "expected count {requested}"
        );
    }

    sqlx::raw_sql("PRAGMA foreign_keys=OFF; PRAGMA ignore_check_constraints=ON")
        .execute(&mut connection)
        .await
        .unwrap();
    for (statement, expected_rows) in [
        ("DELETE FROM stock_operation_parts", u64::from(parts)),
        ("DELETE FROM stock_operation_parts WHERE part=3", 1),
        (
            "INSERT INTO stock_operation_parts(actor,grant_id,operation_id,part,protected)
             SELECT actor,grant_id,operation_id,16,protected FROM stock_operation_parts WHERE part=0",
            1,
        ),
        (
            "UPDATE stock_operation_parts SET protected=zeroblob(262145) WHERE part=4",
            1,
        ),
        ("UPDATE stock_operation_parts SET grant_id=X'01' WHERE part=5", 1),
    ] {
        let mut tx = connection.begin_with("BEGIN IMMEDIATE").await.unwrap();
        assert_eq!(
            sqlx::raw_sql(statement).execute(&mut *tx).await.unwrap().rows_affected(),
            expected_rows
        );
        assert_eq!(
            raw_parts_witness(&mut tx, actor.participant().as_bytes(), operation.as_bytes()).await,
            Err(OperationError::RecoveryRequired),
            "{statement}"
        );
        assert!(read(&mut tx, &input, &crypto, operation).await.is_err());
        tx.rollback().await.unwrap();
    }
    let original = read(&mut connection, &input, &crypto, operation)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(original.body.as_slice(), expected_body.as_slice());
    assert_eq!(original.parts_witness, witness);
    original.confirm_frame(&mut connection).await.unwrap();
}

#[test]
fn retained_history_family_preserves_each_catalog_boundary() {
    let families = [
        (Family::Inventory, 7),
        (Family::Consent, 7),
        (Family::Acceptance, 9),
        (Family::SigningPlan, 10),
        (Family::SigningClaim, 11),
        (Family::SigningEvidence, 11),
        (Family::Installation, 12),
        (Family::AbortedPreparation, 13),
        (Family::OriginalUnissued, 14),
        (Family::ReplayAdmission, 15),
        (Family::Envelope, 16),
        (Family::DeliveryAttempt, 17),
        (Family::DeliveryObservation, 17),
        (Family::RewrapAdmission, 18),
        (Family::RewrappedEnvelope, 18),
    ];
    for (code, (family, first_catalog)) in families.into_iter().enumerate() {
        let code = code as i64;
        assert_eq!(family.code(), code);
        for catalog in 7..=20 {
            let selected = history_family(code, catalog);
            if catalog >= first_catalog {
                assert!(
                    selected.is_ok_and(|actual| actual == family),
                    "catalog {catalog} should admit family {code}"
                );
            } else {
                let expected = if family == Family::Acceptance {
                    OperationError::UnsupportedOperation
                } else {
                    OperationError::RecoveryRequired
                };
                assert_eq!(
                    selected.err(),
                    Some(expected),
                    "catalog {catalog}, family {code}"
                );
            }
        }
    }
    for code in [-1, 15, i64::MAX] {
        assert_eq!(
            history_family(code, 20).err(),
            Some(OperationError::RecoveryRequired),
        );
    }
}
