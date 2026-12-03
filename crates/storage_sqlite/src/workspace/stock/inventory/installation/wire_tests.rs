//! Retained T2 wire shapes must distinguish absent extensions from null.
use super::*;
use radroots_domain::{
    PoolId,
    listing::MeasurementUnit,
    stock::{PhysicalBalances, PoolBalances, PoolUnit},
};

fn initial_body() -> Body {
    let before = PoolSnapshot::new(
        PoolId::from_bytes([1; 32]),
        PoolUnit::new(MeasurementUnit::Each, 0).unwrap(),
        PoolBalances::new(
            StockTicks::new(1).unwrap(),
            PhysicalBalances {
                preparatory_hold: StockTicks::new(1).unwrap(),
                ..PhysicalBalances::ZERO
            },
        )
        .unwrap(),
        Sequence::new(1).unwrap(),
    );
    let work = Work {
        recipient: PublicKey::from_bytes([2; 32]).unwrap(),
        intent: [3; 32],
        seal: [4; 32],
        evidence: None,
    };
    Body {
        version: 1,
        commit_sequence: None,
        changes: None,
        operation: OperationId::from_bytes([5; 32]),
        plan_entry: OperationId::from_bytes([6; 32]),
        plan_head: CheckpointDigest::from_bytes([7; 32]),
        record: RecordId::from_bytes([8; 32]),
        installed_at: UnixSeconds::new(100).unwrap(),
        authorization: StockAuthorizationRef::from_host_metadata(
            Sequence::new(1).unwrap(),
            CheckpointDigest::from_bytes([9; 32]),
        )
        .unwrap(),
        effects: vec![Effect {
            before,
            after: after(before, StockTicks::new(1).unwrap(), StockTicks::ZERO).unwrap(),
            quantity: StockTicks::new(1).unwrap(),
            released: None,
            movement: [10; 32],
        }],
        work: [work; 2],
    }
}

#[test]
fn initial_installation_wire_rejects_null_extensions_and_keeps_its_exact_shape() {
    let body = initial_body();
    let bytes = serde_json::to_vec(&body).unwrap();
    let retained: Body = crate::workspace::stock::closed_record(&bytes).unwrap();
    assert_eq!(serde_json::to_vec(&retained).unwrap(), bytes);
    let original = serde_json::to_value(&body).unwrap();
    assert!(original.get("commit_sequence").is_none());
    assert!(original.get("changes").is_none());
    assert!(original["effects"][0].get("released").is_none());
    for field in ["commit_sequence", "changes"] {
        let mut damaged = original.clone();
        damaged[field] = serde_json::Value::Null;
        assert!(
            crate::workspace::stock::closed_record::<Body>(&serde_json::to_vec(&damaged).unwrap())
                .is_err()
        );
    }
    let mut damaged = original;
    damaged["effects"][0]["released"] = serde_json::Value::Null;
    assert!(
        crate::workspace::stock::closed_record::<Body>(&serde_json::to_vec(&damaged).unwrap())
            .is_err()
    );
    let replacement = Body {
        version: 2,
        commit_sequence: Some(Sequence::new(2).unwrap()),
        changes: Some(Vec::new()),
        ..body
    };
    let bytes = serde_json::to_vec(&replacement).unwrap();
    let retained: Body = crate::workspace::stock::closed_record(&bytes).unwrap();
    assert_eq!(serde_json::to_vec(&retained).unwrap(), bytes);
}

#[test]
fn retained_installation_shapes_enforce_version_extensions_and_ordered_effects() {
    let mut initial = initial_body();
    initial.validate_shape().unwrap();
    let mut replacement = Body {
        version: 2,
        commit_sequence: Some(Sequence::new(2).unwrap()),
        changes: Some(Vec::new()),
        ..initial_body()
    };
    replacement.validate_shape().unwrap();

    type ShapeChange = fn(&mut Body);
    let cases: &[(&str, ShapeChange)] = &[
        ("unsupported version", |body| body.version = 3),
        ("initial has replacement sequence", |body| {
            body.commit_sequence = Some(Sequence::new(2).unwrap())
        }),
        ("initial has replacement changes", |body| {
            body.changes = Some(Vec::new())
        }),
        ("initial has replacement release", |body| {
            body.effects[0].released = Some(StockTicks::ZERO)
        }),
        ("installation repeats a pool", |body| {
            body.effects.push(body.effects[0])
        }),
    ];
    for (label, change) in cases {
        let mut body = initial_body();
        change(&mut body);
        assert!(
            matches!(body.validate_shape(), Err(OperationError::RecoveryRequired)),
            "{label}"
        );
    }
    let sequence = replacement.commit_sequence.take();
    assert!(matches!(
        replacement.validate_shape(),
        Err(OperationError::RecoveryRequired)
    ));
    replacement.commit_sequence = sequence;
    replacement.changes = None;
    assert!(matches!(
        replacement.validate_shape(),
        Err(OperationError::RecoveryRequired)
    ));

    let first = initial.effects[0];
    let second_before = PoolSnapshot::new(
        PoolId::from_bytes([2; 32]),
        first.before.unit(),
        first.before.balances(),
        first.before.version(),
    );
    initial.effects.push(Effect {
        before: second_before,
        after: after(second_before, first.quantity, StockTicks::ZERO).unwrap(),
        ..first
    });
    initial.validate_shape().unwrap();
    initial.effects.swap(0, 1);
    assert!(matches!(
        initial.validate_shape(),
        Err(OperationError::RecoveryRequired)
    ));
}

#[test]
fn installation_effect_conserves_stock_and_requires_an_admitted_delta_and_version() {
    let ticks = |value| StockTicks::new(value).unwrap();
    let pool = PoolId::from_bytes([1; 32]);
    let unit = PoolUnit::new(MeasurementUnit::Each, 0).unwrap();
    let initial = PoolBalances::new(
        ticks(10),
        PhysicalBalances {
            available: ticks(5),
            preparatory_hold: ticks(2),
            committed_hold: ticks(3),
            ..PhysicalBalances::ZERO
        },
    )
    .unwrap();
    let before = PoolSnapshot::new(pool, unit, initial, Sequence::new(1).unwrap());

    let installed = after(before, ticks(2), ticks(3)).unwrap();
    let physical = installed.balances().physical();
    assert_eq!(installed.id(), pool);
    assert_eq!(installed.unit(), unit);
    assert_eq!(installed.version().get(), 2);
    assert_eq!(installed.balances().introduced(), ticks(10));
    assert_eq!(physical.available, ticks(8));
    assert_eq!(physical.preparatory_hold, StockTicks::ZERO);
    assert_eq!(physical.committed_hold, ticks(2));

    let released = after(before, StockTicks::ZERO, ticks(3)).unwrap();
    assert_eq!(released.balances().physical().available, ticks(8));
    assert_eq!(released.balances().physical().preparatory_hold, ticks(2));
    assert_eq!(
        released.balances().physical().committed_hold,
        StockTicks::ZERO
    );
    for (quantity, released) in [(0, 0), (3, 0), (0, 4)] {
        assert!(matches!(
            after(before, ticks(quantity), ticks(released)),
            Err(OperationError::RecoveryRequired)
        ));
    }
    let exhausted = PoolSnapshot::new(pool, unit, initial, Sequence::new(i64::MAX as u64).unwrap());
    assert!(matches!(
        after(exhausted, ticks(1), StockTicks::ZERO),
        Err(OperationError::Workspace(WorkspaceError::Capacity))
    ));
}
