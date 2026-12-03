use super::*;
use radroots_domain::AgreementLineId;

fn draw(id: u8, original: StockTicks, remaining: StockTicks) -> Draw {
    Draw {
        acceptance: OperationId::from_bytes([id; 32]),
        installation: OperationId::from_bytes([81; 32]),
        allocation: StockAllocation::new(
            AgreementLineId::from_bytes([82; 32]),
            PoolId::from_bytes([83; 32]),
            original,
        )
        .unwrap(),
        current: ObligationBacking::new(remaining, remaining, StockTicks::ZERO).unwrap(),
    }
}

#[test]
fn retained_replacement_draws_sum_remaining_quantities_in_the_same_line_and_pool() {
    let two = StockTicks::new(2).unwrap();
    let three = StockTicks::new(3).unwrap();
    let first = draw(1, three, two);
    let second = draw(2, three, three);
    let actual = aggregate(&[second, first.clone()]).unwrap();
    assert_eq!(actual.len(), 1);
    assert_eq!(actual[0].line_id(), first.allocation.line_id());
    assert_eq!(actual[0].pool_id(), first.allocation.pool_id());
    assert_eq!(actual[0].ticks(), StockTicks::new(5).unwrap());
}

#[test]
fn retained_replacement_draws_enforce_unique_originals_and_quantity_bounds() {
    let one = StockTicks::new(1).unwrap();
    let two = StockTicks::new(2).unwrap();
    let first = draw(1, one, one);
    for invalid in [
        vec![draw(1, one, StockTicks::ZERO)],
        vec![draw(1, one, two)],
        vec![first.clone(), first.clone()],
    ] {
        assert!(matches!(
            aggregate(&invalid),
            Err(OperationError::RecoveryRequired)
        ));
    }
    let max = draw(2, StockTicks::MAX, StockTicks::MAX);
    assert!(matches!(
        aggregate(&[first, max]),
        Err(OperationError::Workspace(WorkspaceError::Capacity))
    ));
    let mut batch: Vec<_> = (1..=64).map(|id| draw(id, one, one)).collect();
    let limit = aggregate(&batch).unwrap();
    assert_eq!(limit[0].ticks(), StockTicks::new(64).unwrap());
    batch.push(draw(65, one, one));
    assert!(matches!(
        aggregate(&batch),
        Err(OperationError::Workspace(WorkspaceError::Capacity))
    ));
}
