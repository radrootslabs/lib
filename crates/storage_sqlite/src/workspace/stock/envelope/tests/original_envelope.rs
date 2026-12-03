//! Verify original envelope framing and source references on native fixture copies.
use super::*;
use radroots_domain::{ActorRef, CommandDigest, GrantId};

#[cfg(test)]
pub(in crate::workspace::stock) async fn verify_original_envelope_fixture(
    connection: &mut SqliteConnection,
    input: &AttachmentInput,
    crypto: &WorkspaceCrypto,
    binding: &WorkspaceBinding,
    receipt: StockEnvelopeReceipt,
) {
    let transaction = receipt.attempt().transaction_id().unwrap();
    let entry: Vec<u8> = sqlx::query_scalar(
        "SELECT operation_id FROM stock_operations WHERE family=10 AND transaction_id=?",
    )
    .bind(transaction.as_bytes().as_slice())
    .fetch_one(&mut *connection)
    .await
    .unwrap();
    let retained = read_original_entry(
        connection,
        input,
        crypto,
        binding,
        OperationId::from_bytes(entry.try_into().unwrap()),
    )
    .await
    .unwrap();
    assert_eq!(retained.source.receipt(), receipt);
    let h = &retained.frame.header;
    let body = retained.frame.body.as_slice();
    require_frame(h.family, body).unwrap();
    let original = load_original_sources(connection, input, crypto, body)
        .await
        .unwrap();
    require_original_scope(h, body, &original).unwrap();
    let originals = &body[REFERENCES_END..];
    let (observed, raw) = retained_wire(originals).unwrap();
    assert_eq!(observed, receipt.observed_at_unix_ms());
    retained.source.with_json(|signed| assert_eq!(raw, signed));

    let mut wrong = body.to_vec();
    wrong[0] ^= 1;
    for (family, bytes) in [
        (ledger::Family::RewrappedEnvelope, body),
        (h.family, &body[..PREFIX - 1]),
        (h.family, wrong.as_slice()),
    ] {
        assert_eq!(
            require_frame(family, bytes),
            Err(OperationError::RecoveryRequired)
        );
    }
    assert_eq!(
        require_frame(h.family, &vec![0; PREFIX + MAX_RAW + 1]),
        Err(OperationError::RecoveryRequired)
    );
    assert_eq!(
        reference_word(body, body.len() + 1),
        Err(OperationError::RecoveryRequired)
    );
    assert_eq!(
        reference_word(body, body.len() - 31),
        Err(OperationError::RecoveryRequired)
    );

    for (field, offset) in [
        ("installation transaction", 40),
        ("installation head", 72),
        ("evidence transaction", 136),
        ("evidence head", 168),
    ] {
        let mut changed = body.to_vec();
        changed[offset] ^= 1;
        assert_eq!(
            require_original_scope(h, &changed, &original),
            Err(OperationError::RecoveryRequired),
            "{field}"
        );
    }
    let encoded_header = serde_json::to_vec(h).unwrap();
    let header = || serde_json::from_slice::<ledger::Header>(&encoded_header).unwrap();
    let evidence_revision = original.evidence.frame.header.revision;
    let installation_revision = original.installation.frame.header.revision;
    assert!(installation_revision > evidence_revision);
    let mut damaged_actor = header();
    damaged_actor.actor = ActorRef::new(
        h.actor.participant(),
        h.actor.role(),
        None,
        Some(GrantId::from_bytes([81; 32])),
    );
    for (field, changed) in [
        ("actor", damaged_actor),
        (
            "command digest",
            ledger::Header {
                digest: CommandDigest::from_bytes([82; 32]),
                ..header()
            },
        ),
        (
            "origin operation",
            ledger::Header {
                related_operation: None,
                ..header()
            },
        ),
        (
            "order",
            ledger::Header {
                order: None,
                ..header()
            },
        ),
        (
            "evidence revision",
            ledger::Header {
                revision: evidence_revision,
                ..header()
            },
        ),
        (
            "installation revision",
            ledger::Header {
                revision: installation_revision,
                ..header()
            },
        ),
        (
            "carrier head",
            ledger::Header {
                head: CheckpointDigest::from_bytes([83; 32]),
                ..header()
            },
        ),
    ] {
        assert_eq!(
            require_original_scope(&changed, body, &original),
            Err(OperationError::RecoveryRequired),
            "{field}"
        );
    }

    for (flag, time) in [(0, 1_u64), (1, 0), (2, 1)] {
        let mut changed = body.to_vec();
        changed[200] = flag;
        changed[201..209].copy_from_slice(&time.to_be_bytes());
        assert_eq!(
            retained_wire(&changed[REFERENCES_END..]),
            Err(OperationError::RecoveryRequired)
        );
    }
    let mut changed = body.to_vec();
    changed[209..213].fill(0);
    assert_eq!(
        retained_wire(&changed[REFERENCES_END..]),
        Err(OperationError::RecoveryRequired)
    );
    let mut changed = body.to_vec();
    changed[PREFIX] = 0xff;
    assert_eq!(
        retained_wire(&changed[REFERENCES_END..]),
        Err(OperationError::RecoveryRequired)
    );
    assert_eq!(
        retained_wire(&originals[..WIRE_PREFIX - 1]),
        Err(OperationError::RecoveryRequired)
    );
    let mut encoded = Vec::new();
    append_wire(&mut encoded, observed, raw);
    assert_eq!(encoded, originals);
}
