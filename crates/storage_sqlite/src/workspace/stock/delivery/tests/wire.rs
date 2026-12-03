//! The retained transport wire enforces its own bounds and reference identity.
use super::*;
use crate::workspace::tests::participant;
use radroots_domain::{ActorRef, ActorRole, ExecutorId, GrantId, OrderId, WorkspaceId};

fn header() -> ledger::Header {
    let (input, _, _) = SellerStockConfig::new(
        participant(),
        participant(),
        "delivery fixture",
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
    ledger::Header {
        version: 5,
        family: ledger::Family::DeliveryAttempt,
        namespace: SellerAuthoritySelection::from_attachment(&input),
        actor: ActorRef::new(
            input.participant(),
            ActorRole::Seller,
            None,
            Some(input.grant_id()),
        ),
        operation: OperationId::from_bytes([5; 32]),
        digest: CommandDigest::from_bytes([6; 32]),
        transaction: TransactionId::from_bytes([7; 32]),
        revision: Sequence::new(2).unwrap(),
        previous: Some(CheckpointDigest::from_bytes([8; 32])),
        head: CheckpointDigest::from_bytes([9; 32]),
        pool: None,
        order: Some(OrderId::from_bytes([10; 32])),
        related_operation: Some(OperationId::from_bytes([11; 32])),
        subject_grant: None,
        bytes: 32,
        parts: 1,
        body_digest: [12; 32],
    }
}

#[test]
fn retained_delivery_wire_bounds_exact_size_depth_and_array_count() {
    let header = header();
    let original = Reference::new(&header);
    let literal = serde_json::to_vec(&original).unwrap();
    let maximum = literal.len();
    assert_eq!(encode(&original, maximum).unwrap().as_slice(), &literal);
    decode::<Reference>(&literal, maximum)
        .unwrap()
        .confirm(&header)
        .unwrap();
    assert_eq!(
        encode(&original, maximum - 1).unwrap_err(),
        OperationError::InvalidEvidence
    );
    assert!(matches!(
        decode::<Reference>(&literal, maximum - 1),
        Err(OperationError::RecoveryRequired)
    ));

    for depth in [16, 17] {
        let nested = format!("{}null{}", "[".repeat(depth), "]".repeat(depth));
        let expected: serde_json::Value = serde_json::from_str(&nested).unwrap();
        let decoded = decode::<serde_json::Value>(nested.as_bytes(), maximum);
        if depth == 16 {
            assert_eq!(decoded.unwrap(), expected);
        } else {
            assert_eq!(decoded.unwrap_err(), OperationError::RecoveryRequired);
        }
    }
    for length in [32, 33] {
        let literal = serde_json::to_vec(&vec![0_u8; length]).unwrap();
        let decoded = decode::<Vec<u8>>(&literal, maximum);
        if length == 32 {
            assert_eq!(decoded.unwrap(), vec![0; 32]);
        } else {
            assert_eq!(decoded.unwrap_err(), OperationError::RecoveryRequired);
        }
    }
}

#[test]
fn retained_delivery_reference_requires_entry_transaction_and_chain_head() {
    let header = header();
    let original = Reference::new(&header);
    original.confirm(&header).unwrap();
    for reference in [
        Reference {
            entry: OperationId::from_bytes([13; 32]),
            ..original
        },
        Reference {
            transaction: TransactionId::from_bytes([14; 32]),
            ..original
        },
        Reference {
            head: CheckpointDigest::from_bytes([15; 32]),
            ..original
        },
    ] {
        assert_eq!(
            reference.confirm(&header),
            Err(OperationError::RecoveryRequired)
        );
    }
}
