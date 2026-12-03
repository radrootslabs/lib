//! Closed authority checkpoints across retained stock catalogs.
use super::*;
use radroots_domain::CheckpointDigest;
use serde_json::{Value, json};

fn sequence(value: u64) -> Sequence {
    Sequence::new(value).unwrap()
}

fn fixture(catalog: i64) -> Authority {
    let (input, _, _) = SellerStockConfig::new(
        participant(),
        participant(),
        "codec owner",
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
    let head = Some(CheckpointDigest::from_bytes([8; 32]));
    Authority {
        catalog,
        input,
        transaction: TransactionId::from_bytes([9; 32]),
        revocation: sequence(1),
        inventory: (catalog >= 2).then_some(InventoryCheckpoint {
            revision: sequence(2),
            pools: sequence(1),
            movements: sequence(1),
            head,
            mappings: (catalog >= 5).then_some(sequence(1)),
            orders: (catalog >= 7).then_some(sequence(1)),
        }),
        authorization: (catalog >= 4).then_some(
            StockAuthorizationRef::from_host_metadata(
                sequence(1),
                CheckpointDigest::from_bytes([10; 32]),
            )
            .unwrap(),
        ),
        sources: (catalog >= 6).then_some(SourceCheckpoint {
            revision: sequence(2),
            records: sequence(1),
            parts: sequence(6),
            head,
        }),
        public_sources: (catalog >= 8).then_some(PublicSourceCheckpoint {
            revision: sequence(2),
            events: sequence(2),
            heads: sequence(2),
            parts: sequence(3),
            head,
        }),
    }
}

fn empty(catalog: i64) -> Authority {
    let mut record = fixture(catalog);
    let inventory = record.inventory.as_mut().unwrap();
    inventory.revision = sequence(0);
    inventory.pools = sequence(0);
    inventory.movements = sequence(0);
    inventory.head = None;
    inventory.mappings = (catalog >= 5).then_some(sequence(0));
    inventory.orders = (catalog >= 7).then_some(sequence(0));
    if let Some(sources) = record.sources.as_mut() {
        *sources = SourceCheckpoint {
            revision: sequence(0),
            records: sequence(0),
            parts: sequence(0),
            head: None,
        };
    }
    if let Some(public_sources) = record.public_sources.as_mut() {
        *public_sources = PublicSourceCheckpoint {
            revision: sequence(0),
            events: sequence(0),
            heads: sequence(0),
            parts: sequence(0),
            head: None,
        };
    }
    record
}

fn refuse(catalog: i64, original: &Value, field: &str, value: Value) {
    let mut changed = original.clone();
    *changed.pointer_mut(field).unwrap() = value;
    let raw = serde_json::to_vec(&changed).unwrap();
    assert_eq!(
        Authority::decode(&raw, catalog).err(),
        Some(WorkspaceError::RecoveryRequired),
        "catalog {catalog}, field {field}"
    );
}

#[test]
fn retained_authority_records_reject_each_crossed_checkpoint() {
    for catalog in 1..=schema::CURRENT {
        let initial = fixture(catalog);
        let bytes = initial.encode().unwrap();
        let original: Value = serde_json::from_slice(&bytes).unwrap();
        let decoded = Authority::decode(&bytes, catalog).unwrap();
        assert_eq!(decoded.input, initial.input);
        assert_eq!(decoded.transaction, initial.transaction);
        assert_eq!(decoded.revocation, initial.revocation);
        assert_eq!(*decoded.encode().unwrap(), *bytes);

        refuse(catalog, &original, "/version", json!(catalog + 1));
        if catalog < 4 {
            refuse(catalog, &original, "/revocation", json!("0"));
        } else {
            refuse(catalog, &original, "/authorization/generation", json!("2"));
        }
        if catalog >= 2 {
            refuse(catalog, &original, "/inventory/head", Value::Null);
        }
        if catalog >= 6 {
            for (field, value) in [
                ("/sources/head", Value::Null),
                ("/sources/parts", json!("0")),
                ("/sources/records", json!("3")),
                ("/sources/parts", json!("5")),
                ("/sources/parts", json!("25")),
            ] {
                refuse(catalog, &original, field, value);
            }
        }
        if catalog >= 7 {
            for (field, value) in [
                ("/inventory/orders", json!("3")),
                ("/inventory/pools", json!("3")),
                ("/inventory/mappings", json!("3")),
                ("/inventory/movements", json!("129")),
            ] {
                refuse(catalog, &original, field, value);
            }
        }
        if catalog >= 8 {
            for (field, value) in [
                ("/public_sources/events", json!("3")),
                ("/public_sources/head", Value::Null),
                ("/public_sources/heads", json!("0")),
                ("/public_sources/heads", json!("3")),
                ("/public_sources/parts", json!("1")),
                ("/public_sources/parts", json!("9")),
            ] {
                refuse(catalog, &original, field, value);
            }
        }
    }
}

#[test]
fn retained_authority_records_admit_each_empty_checkpoint_wire_shape() {
    let enrolled = fixture(1);
    let bytes = enrolled.encode().unwrap();
    let decoded = Authority::decode(&bytes, 1).unwrap();
    assert!(decoded.inventory.is_none());
    assert!(decoded.authorization.is_none());
    assert!(decoded.sources.is_none());
    assert!(decoded.public_sources.is_none());
    assert_eq!(*decoded.encode().unwrap(), *bytes);

    for catalog in 2..=schema::CURRENT {
        let initial = empty(catalog);
        let bytes = initial.encode().unwrap();
        let decoded = Authority::decode(&bytes, catalog).unwrap();
        assert_eq!(decoded.input, initial.input);
        assert_eq!(decoded.transaction, initial.transaction);
        assert_eq!(decoded.revocation, initial.revocation);
        assert_eq!(
            decoded.authorization, initial.authorization,
            "catalog {catalog}"
        );
        let inventory = decoded.inventory.unwrap();
        assert_eq!(inventory.revision, sequence(0));
        assert_eq!(inventory.pools, sequence(0));
        assert_eq!(inventory.movements, sequence(0));
        assert!(inventory.head.is_none());
        assert_eq!(inventory.mappings, (catalog >= 5).then_some(sequence(0)));
        assert_eq!(inventory.orders, (catalog >= 7).then_some(sequence(0)));
        if catalog >= 6 {
            let sources = decoded.sources.unwrap();
            assert_eq!(sources.revision, sequence(0));
            assert_eq!(sources.records, sequence(0));
            assert_eq!(sources.parts, sequence(0));
            assert!(sources.head.is_none());
        } else {
            assert!(decoded.sources.is_none(), "catalog {catalog}");
        }
        if catalog >= 8 {
            let public_sources = decoded.public_sources.unwrap();
            assert_eq!(public_sources.revision, sequence(0));
            assert_eq!(public_sources.events, sequence(0));
            assert_eq!(public_sources.heads, sequence(0));
            assert_eq!(public_sources.parts, sequence(0));
            assert!(public_sources.head.is_none());
        } else {
            assert!(decoded.public_sources.is_none(), "catalog {catalog}");
        }
        assert_eq!(*decoded.encode().unwrap(), *bytes, "catalog {catalog}");
    }
}

#[test]
fn retained_authority_encoding_requires_each_catalog_checkpoint() {
    type AuthorityChange = fn(&mut Authority);
    let changes: &[(i64, i64, &str, AuthorityChange)] = &[
        (4, schema::CURRENT, "inventory", |authority| {
            authority.inventory = None
        }),
        (4, schema::CURRENT, "authorization", |authority| {
            authority.authorization = None
        }),
        (6, schema::CURRENT, "private source", |authority| {
            authority.sources = None
        }),
        (8, schema::CURRENT, "public source", |authority| {
            authority.public_sources = None
        }),
        (5, schema::CURRENT, "mapping tally", |authority| {
            authority.inventory.as_mut().unwrap().mappings = None
        }),
        (7, schema::CURRENT, "order tally", |authority| {
            authority.inventory.as_mut().unwrap().orders = None
        }),
    ];
    for (first, last, field, change) in changes {
        for catalog in *first..=*last {
            let mut authority = fixture(catalog);
            authority.encode().unwrap();
            change(&mut authority);
            assert_eq!(
                authority.encode().err(),
                Some(WorkspaceError::RecoveryRequired),
                "catalog {catalog}, {field}"
            );
        }
    }
}

#[test]
fn retained_authority_encoding_rejects_fields_outside_its_exact_catalog() {
    type AuthorityChange = fn(&mut Authority);
    let cases: &[(i64, i64, &str, AuthorityChange)] = &[
        (1, 1, "future inventory in enrollment", |authority| {
            authority.inventory = fixture(2).inventory
        }),
        (2, 3, "missing original inventory", |authority| {
            authority.inventory = None
        }),
        (1, 3, "future authorization", |authority| {
            authority.authorization = fixture(4).authorization
        }),
        (1, 5, "future private source", |authority| {
            authority.sources = fixture(6).sources
        }),
        (2, 6, "future order tally", |authority| {
            authority.inventory.as_mut().unwrap().orders = Some(sequence(1))
        }),
    ];
    for (first, last, field, change) in cases {
        for catalog in *first..=*last {
            let mut authority = fixture(catalog);
            authority.encode().unwrap();
            change(&mut authority);
            assert_eq!(
                authority.encode().err(),
                Some(WorkspaceError::RecoveryRequired),
                "catalog {catalog}, {field}"
            );
        }
    }
    let mut enrollment = fixture(1);
    for unsupported in [-1, 0, schema::CURRENT + 1, i64::MAX] {
        enrollment.catalog = unsupported;
        assert_eq!(
            enrollment.encode().err(),
            Some(WorkspaceError::RecoveryRequired)
        );
    }
}

#[test]
fn authority_codec_refuses_foreign_catalog_state_and_unbounded_records() {
    let mut legacy = fixture(3);
    let bytes = legacy.encode().unwrap();
    for catalog in [0, schema::CURRENT + 1] {
        assert_eq!(
            Authority::decode(&bytes, catalog).err(),
            Some(WorkspaceError::RecoveryRequired)
        );
    }
    assert_eq!(
        Authority::decode(b"[]", 3).err(),
        Some(WorkspaceError::RecoveryRequired)
    );
    const MAX_RECORD_BYTES: usize = 16 * 1024;
    for catalog in 1..=schema::CURRENT {
        let exact = fixture(catalog).encode().unwrap();
        let mut padded = exact[..1].to_vec();
        padded.resize(1 + MAX_RECORD_BYTES - exact.len(), b' ');
        padded.extend_from_slice(&exact[1..]);
        assert_eq!(padded.len(), MAX_RECORD_BYTES);
        let decoded = Authority::decode(&padded, catalog).unwrap();
        assert_eq!(*decoded.encode().unwrap(), *exact, "catalog {catalog}");

        padded.push(b' ');
        assert_eq!(padded.len(), MAX_RECORD_BYTES + 1);
        assert_eq!(
            Authority::decode(&padded, catalog).err(),
            Some(WorkspaceError::RecoveryRequired),
            "catalog {catalog}"
        );
    }
    legacy.inventory.as_mut().unwrap().mappings = Some(sequence(1));
    assert_eq!(
        legacy.encode().err(),
        Some(WorkspaceError::RecoveryRequired)
    );
    legacy.inventory.as_mut().unwrap().mappings = None;
    legacy.public_sources = fixture(schema::CURRENT).public_sources;
    assert_eq!(
        legacy.encode().err(),
        Some(WorkspaceError::RecoveryRequired)
    );
}
