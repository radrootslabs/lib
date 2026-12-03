use super::{group, line, money, terms, window};
use radroots_domain::{
    AgreementLine, AgreementLineId, Decimal, FuturePromise, ListingOptionId, PoolId, Quantity,
    Sequence, SupplyCommitment, Terms,
    listing::MeasurementUnit,
    stock::{
        AllocationClaim, AllocationPlanError, OptionMappingKey, OptionPoolMapping,
        PhysicalBalances, PoolBalances, PoolSnapshot, PoolUnit, StockAllocation, StockTicks,
        plan_allocations, resolve_allocations, resolve_replacement_allocations,
    },
};

fn ticks(value: u64) -> StockTicks {
    StockTicks::new(value).unwrap()
}

fn pool(id: u8, available: u64, version: u64, unit: MeasurementUnit) -> PoolSnapshot {
    let amount = ticks(available);
    PoolSnapshot::new(
        PoolId::from_bytes([id; 32]),
        PoolUnit::new(unit, 0).unwrap(),
        PoolBalances::new(
            amount,
            PhysicalBalances {
                available: amount,
                ..PhysicalBalances::ZERO
            },
        )
        .unwrap(),
        Sequence::new(version).unwrap(),
    )
}

fn mapping(line: &AgreementLine, pool: PoolSnapshot, draw: &str) -> OptionPoolMapping {
    OptionPoolMapping::new(
        OptionMappingKey::new(line.source().coordinate(), line.option_id()),
        pool.id(),
        pool.unit(),
        Quantity::new(draw.parse().unwrap(), pool.unit().unit()).unwrap(),
        Sequence::new(1).unwrap(),
    )
    .unwrap()
}

fn claim(line: AgreementLineId, pool: PoolSnapshot, unit: MeasurementUnit) -> AllocationClaim {
    AllocationClaim::new(
        line,
        pool.id(),
        Quantity::new("1".parse().unwrap(), unit).unwrap(),
        pool.version(),
    )
    .unwrap()
}

#[test]
fn automatic_plan_aggregates_complete_line_draws_before_proposing_one_hold() {
    let terms = terms(
        vec![line(8, 9), line(7, 9)],
        vec![group(9)],
        money("0"),
        money("1300"),
    )
    .unwrap();
    let observed = pool(1, 10, 7, MeasurementUnit::Each);
    let mappings = terms
        .lines()
        .iter()
        .map(|line| mapping(line, observed, "1"))
        .collect::<Vec<_>>();
    let (allocations, holds) = plan_allocations(&terms, &mappings, &[observed], None).unwrap();
    assert_eq!(
        allocations,
        [7, 8].map(|id| {
            StockAllocation::new(
                AgreementLineId::from_bytes([id; 32]),
                observed.id(),
                ticks(2),
            )
            .unwrap()
        })
    );
    let [hold] = holds.as_slice() else {
        panic!("expected one aggregate hold")
    };
    assert_eq!(hold.before(), observed);
    assert_eq!(hold.quantity(), ticks(4));
    assert_eq!(hold.after().balances().physical().available, ticks(6));
    assert_eq!(
        hold.after().balances().physical().preparatory_hold,
        ticks(4)
    );
    assert_eq!(hold.after().version(), Sequence::new(8).unwrap());

    let insufficient = pool(1, 3, 7, MeasurementUnit::Each);
    assert_eq!(
        resolve_allocations(&terms, &mappings, &[insufficient], None).unwrap(),
        allocations
    );
    assert_eq!(
        plan_allocations(&terms, &mappings, &[insufficient], None),
        Err(AllocationPlanError::StaleState)
    );
    assert_eq!(insufficient.balances().physical().available, ticks(3));
}

#[test]
fn explicit_claims_require_exact_distinct_current_pool_quantities() {
    let terms = terms(vec![line(7, 9)], vec![group(9)], money("0"), money("650")).unwrap();
    let id = terms.lines()[0].id();
    let first = pool(1, 10, 7, MeasurementUnit::Each);
    let second = pool(2, 10, 9, MeasurementUnit::Each);
    let mappings = [mapping(&terms.lines()[0], first, "1")];
    let left = claim(id, first, MeasurementUnit::Each);
    let right = claim(id, second, MeasurementUnit::Each);
    assert_eq!(left.quantity().amount(), Decimal::from_parts(1, 0).unwrap());
    let observed = [second, first];
    let (allocations, holds) =
        plan_allocations(&terms, &mappings, &observed, Some(&[right, left])).unwrap();
    assert_eq!(
        allocations,
        [
            StockAllocation::new(id, first.id(), ticks(1)).unwrap(),
            StockAllocation::new(id, second.id(), ticks(1)).unwrap(),
        ]
    );
    assert_eq!(
        holds
            .iter()
            .map(|hold| hold.before().id())
            .collect::<Vec<_>>(),
        [first.id(), second.id()]
    );

    let unmatched = claim(
        AgreementLineId::from_bytes([99; 32]),
        second,
        MeasurementUnit::Each,
    );
    for claims in [
        &[][..],
        &[left][..],
        &[left, left][..],
        &[left, right, unmatched][..],
    ] {
        assert_eq!(
            resolve_allocations(&terms, &mappings, &observed, Some(claims)),
            Err(AllocationPlanError::InvalidInput)
        );
    }
    let stale = claim(
        id,
        pool(2, 10, 8, MeasurementUnit::Each),
        MeasurementUnit::Each,
    );
    let absent = claim(
        id,
        pool(3, 10, 9, MeasurementUnit::Each),
        MeasurementUnit::Each,
    );
    for claim in [stale, absent] {
        assert_eq!(
            resolve_allocations(&terms, &mappings, &observed, Some(&[left, claim])),
            Err(AllocationPlanError::StaleState)
        );
    }
    let incompatible = claim(id, second, MeasurementUnit::Litre);
    assert_eq!(
        resolve_allocations(&terms, &mappings, &observed, Some(&[left, incompatible])),
        Err(AllocationPlanError::InvalidInput)
    );
}

#[test]
fn complete_allocation_rejects_unbound_mappings_and_invalid_pool_observations() {
    let terms = terms(vec![line(7, 9)], vec![group(9)], money("0"), money("650")).unwrap();
    let line = &terms.lines()[0];
    let observed = pool(1, 10, 7, MeasurementUnit::Each);
    let mappings = [mapping(line, observed, "1")];
    let unrelated_mapping = OptionPoolMapping::new(
        OptionMappingKey::new(
            line.source().coordinate(),
            ListingOptionId::from_bytes([99; 32]),
        ),
        observed.id(),
        observed.unit(),
        Quantity::new("1".parse().unwrap(), MeasurementUnit::Each).unwrap(),
        Sequence::new(7).unwrap(),
    )
    .unwrap();
    for pools in [&[][..], &[pool(1, 10, 7, MeasurementUnit::Litre)][..]] {
        assert_eq!(
            resolve_allocations(&terms, &mappings, pools, None),
            Err(AllocationPlanError::StaleState)
        );
    }
    assert_eq!(
        resolve_allocations(&terms, &[unrelated_mapping], &[observed], None),
        Err(AllocationPlanError::StaleState)
    );
    for pools in [
        &[observed, observed][..],
        &[pool(1, 10, 0, MeasurementUnit::Each)][..],
        &[observed; 97][..],
    ] {
        assert_eq!(
            resolve_allocations(&terms, &mappings, pools, None),
            Err(AllocationPlanError::InvalidInput)
        );
    }
    assert_eq!(
        resolve_allocations(&terms, &[], &[observed], None),
        Err(AllocationPlanError::InvalidInput)
    );
}

#[test]
fn automatic_replacement_retains_the_original_pool_and_requires_a_complete_changed_split() {
    let terms = terms(vec![line(7, 9)], vec![group(9)], money("0"), money("650")).unwrap();
    let line = &terms.lines()[0];
    let first = pool(1, 0, 7, MeasurementUnit::Each);
    let second = pool(2, 0, 9, MeasurementUnit::Each);
    let mappings = [mapping(line, second, "1")];
    let pools = [first, second];
    let original = StockAllocation::new(line.id(), first.id(), ticks(2)).unwrap();
    assert_eq!(
        resolve_replacement_allocations(&terms, &mappings, &pools, None, &[original]).unwrap(),
        [original]
    );
    let split = pools.map(|pool| StockAllocation::new(line.id(), pool.id(), ticks(1)).unwrap());
    assert_eq!(
        resolve_replacement_allocations(&terms, &mappings, &pools, None, &split).unwrap(),
        split
    );
    assert_eq!(
        resolve_replacement_allocations(
            &terms,
            &[mapping(line, second, "2")],
            &pools,
            None,
            &split
        ),
        Err(AllocationPlanError::Unsupported)
    );
    let explicit = [
        claim(line.id(), second, MeasurementUnit::Each),
        claim(line.id(), first, MeasurementUnit::Each),
    ];
    assert_eq!(
        resolve_replacement_allocations(&terms, &mappings, &pools, Some(&explicit), &[original])
            .unwrap(),
        split
    );
}

#[test]
fn a_future_promise_cannot_reserve_physical_stock_through_a_pool_or_claim() {
    let terms = Terms::new(
        super::buyer(),
        super::seller(),
        vec![line(7, 9)],
        vec![group(9)],
        money("0"),
        money("650"),
        SupplyCommitment::FuturePromise(FuturePromise::new(window(), "Planned crop").unwrap()),
    )
    .unwrap();
    assert_eq!(
        plan_allocations(&terms, &[], &[], None).unwrap(),
        (vec![], vec![])
    );
    let observed = pool(1, 10, 7, MeasurementUnit::Each);
    assert_eq!(
        plan_allocations(&terms, &[], &[observed], None),
        Err(AllocationPlanError::InvalidInput)
    );
    assert_eq!(
        plan_allocations(
            &terms,
            &[mapping(&terms.lines()[0], observed, "1")],
            &[],
            None
        ),
        Err(AllocationPlanError::InvalidInput)
    );
    assert_eq!(
        plan_allocations(&terms, &[], &[], Some(&[])),
        Err(AllocationPlanError::InvalidInput)
    );
}
