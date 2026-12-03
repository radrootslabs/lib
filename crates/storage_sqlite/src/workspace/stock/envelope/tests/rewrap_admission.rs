//! Check retained admission relationships using only copies of native fixture metadata.
use super::*;
use radroots_domain::{ActorRef, CommandDigest, GrantId};

#[cfg(test)]
pub(in crate::workspace::stock) async fn verify_admission_scope_fixture(
    connection: &mut SqliteConnection,
    input: &AttachmentInput,
    crypto: &WorkspaceCrypto,
    binding: &WorkspaceBinding,
    transaction: TransactionId,
) {
    let entry: Vec<u8> = sqlx::query_scalar(
        "SELECT operation_id FROM stock_operations WHERE family=13 AND transaction_id=?",
    )
    .bind(transaction.as_bytes().as_slice())
    .fetch_one(&mut *connection)
    .await
    .unwrap();
    let entry = OperationId::from_bytes(entry.try_into().unwrap());
    let retained = read_entry(connection, input, crypto, binding, entry)
        .await
        .unwrap();
    assert_eq!(retained.report.transaction_id(), transaction);
    let first = ledger::read(connection, input, crypto, retained.original_entry)
        .await
        .unwrap()
        .unwrap();
    let frame = retained.frame;
    let body = frame.body.as_slice();
    let consent = super::super::super::consent::read(
        connection,
        input,
        crypto,
        input.grant_id(),
        OperationId::from_bytes(reference_word(body, 136).unwrap()),
    )
    .await
    .unwrap()
    .unwrap();
    let at = retained.report.prepared_at();
    let expires = retained.report.expires_at();

    require_frame(18, frame.header.family, body).unwrap();
    for (catalog, family, bytes) in [
        (17, frame.header.family, body),
        (18, ledger::Family::Envelope, body),
        (18, frame.header.family, &body[..body.len() - 1]),
    ] {
        assert_eq!(
            require_frame(catalog, family, bytes),
            Err(OperationError::RecoveryRequired)
        );
    }
    let mut different_magic = body.to_vec();
    different_magic[0] = 0;
    assert_eq!(
        require_frame(18, frame.header.family, &different_magic),
        Err(OperationError::RecoveryRequired)
    );

    let validate = |header: &ledger::Header, raw: &[u8], original: &ledger::Header| {
        validate_scope(header, raw, original, &consent, at, expires)
    };
    validate(&frame.header, body, &first.header).unwrap();
    for offset in [72, 104, 168, 200] {
        let mut different = body.to_vec();
        different[offset] ^= 1;
        assert_eq!(
            validate(&frame.header, &different, &first.header),
            Err(OperationError::RecoveryRequired),
            "reference coordinate at {offset}"
        );
    }

    let encoded_header = serde_json::to_vec(&frame.header).unwrap();
    let header = || serde_json::from_slice::<ledger::Header>(&encoded_header).unwrap();
    let encoded_first = serde_json::to_vec(&first.header).unwrap();
    let original = || serde_json::from_slice::<ledger::Header>(&encoded_first).unwrap();
    let peer =
        PublicKey::from_hex("79be667ef9dcbbac55a06295ce870b07029bfcdb2dce28d959f2815b16f81798")
            .unwrap();
    assert_ne!(peer, first.header.actor.participant());
    type Change = fn(&mut ledger::Header, &mut ledger::Header, PublicKey);
    let changes: &[(&str, Change)] = &[
        ("participant", |h, _, peer| {
            h.actor = ActorRef::new(peer, h.actor.role(), None, h.actor.grant_id());
        }),
        ("grant", |h, _, _| {
            h.actor = ActorRef::new(
                h.actor.participant(),
                h.actor.role(),
                None,
                Some(GrantId::from_bytes([84; 32])),
            );
        }),
        ("command digest", |h, _, _| {
            h.digest = CommandDigest::from_bytes([85; 32])
        }),
        ("related operation", |h, _, _| h.related_operation = None),
        ("order", |h, _, _| h.order = None),
        ("original revision", |h, first, _| {
            h.revision = first.revision
        }),
        ("consent operation", |h, first, _| {
            first.related_operation = Some(OperationId::from_bytes([86; 32]));
            h.related_operation = first.related_operation;
        }),
        ("consent digest", |h, first, _| {
            first.digest = CommandDigest::from_bytes([87; 32]);
            h.digest = first.digest;
        }),
        ("admission head", |h, _, _| {
            h.head = CheckpointDigest::from_bytes([88; 32])
        }),
    ];
    for (field, change) in changes {
        let mut h = header();
        let mut first = original();
        change(&mut h, &mut first, peer);
        assert_eq!(
            validate(&h, body, &first),
            Err(OperationError::RecoveryRequired),
            "{field}"
        );
    }
    let over_window = UnixSeconds::new(at.get() + 31).unwrap();
    assert!(over_window <= consent.expires);
    for (start, end) in [
        (UnixSeconds::new(0).unwrap(), expires),
        (at, UnixSeconds::new(consent.expires.get() + 1).unwrap()),
        (at, at),
        (at, over_window),
    ] {
        assert_eq!(
            validate_scope(&frame.header, body, &first.header, &consent, start, end),
            Err(OperationError::RecoveryRequired)
        );
    }
    validate(&frame.header, body, &first.header).unwrap();
}
