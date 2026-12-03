#![cfg(feature = "protected_outbox")]

use radroots_domain::{
    ActorRef, ActorRole, AgreementLineId, Approval, ApprovalIntentDigest, AuthorityRef,
    CheckpointDigest, CheckpointRef, CommandContextData, CommandDigest, Coverage, ExecutorId,
    ExpectedOrder, Generation, GrantId, ListingOptionId, OperationId, OrderId, PoolId, PublicKey,
    Quantity, RouteDigest, Sequence, TransactionId, UnixSeconds, WorkspaceId,
    listing::{ListingCoordinate, ListingId, MeasurementUnit},
    stock::{
        ObligationBacking, OptionMappingKey, OptionPoolMapping, PhysicalBalances, PoolBalances,
        PoolSnapshot, PoolUnit, PoolView, StockTicks,
    },
};
use radroots_protocol::command::{CapturedPoolCreation, CreatePoolInput, InventoryCommandKind};
use radroots_storage::{
    command::{CommitAttempt, OperationError},
    inventory::{
        InventoryCheckpointRef, InventoryReceipt, InventoryRequest, StockDeficit, StockSnapshot,
    },
    workspace::{AttachmentInput, WorkspaceBinding, WorkspaceError, WorkspaceScope},
};

fn participant() -> PublicKey {
    PublicKey::from_hex("79be667ef9dcbbac55a06295ce870b07029bfcdb2dce28d959f2815b16f81798").unwrap()
}

fn authority() -> AuthorityRef {
    AuthorityRef::new(ExecutorId::from_bytes([2; 32]), Generation::new(1).unwrap())
}

fn checkpoint(authority: AuthorityRef, revision: u64) -> InventoryCheckpointRef {
    InventoryCheckpointRef::from_host_metadata(
        authority,
        Sequence::new(revision).unwrap(),
        (revision > 0).then_some(CheckpointDigest::from_bytes([7; 32])),
    )
    .unwrap()
}

fn binding() -> WorkspaceBinding {
    let key = participant();
    let grant = GrantId::from_bytes([3; 32]);
    let source = AttachmentInput::new(
        WorkspaceId::from_bytes([1; 32]),
        authority(),
        key,
        "local://workspace/selector",
        key,
        grant,
        CheckpointRef::new(
            CheckpointDigest::from_bytes([4; 32]),
            Sequence::new(0).unwrap(),
            Coverage::Partial,
            vec![],
        )
        .unwrap(),
        RouteDigest::from_bytes([5; 32]),
    )
    .unwrap();
    WorkspaceBinding::from_authenticated_host(
        source,
        WorkspaceScope::SellerStockOwner,
        ActorRef::new(key, ActorRole::Seller, None, Some(grant)),
        "synthetic",
        Sequence::new(1).unwrap(),
        UnixSeconds::new(200).unwrap(),
        UnixSeconds::new(100).unwrap(),
    )
    .unwrap()
}

fn create_pool(context: CommandContextData) -> CapturedPoolCreation {
    let input = CreatePoolInput::new(
        PoolId::from_bytes([8; 32]),
        "seed stock",
        PoolUnit::new(MeasurementUnit::Each, 0).unwrap(),
        Quantity::new("1".parse().unwrap(), MeasurementUnit::Each).unwrap(),
    )
    .unwrap();
    CapturedPoolCreation::new(context, input).unwrap()
}

#[test]
fn inventory_replay_preserves_the_original_but_requires_its_exact_authority() {
    let owner = binding();
    let attached = owner.input();
    let actor = owner.actor();
    let current = checkpoint(attached.authority(), 2);
    let foreign = AuthorityRef::new(
        attached.authority().executor_id(),
        Generation::new(2).unwrap(),
    );
    let context = |actor, workspace, authority, route, approval, expected| {
        CommandContextData::new(
            OperationId::from_bytes([6; 32]),
            actor,
            workspace,
            authority,
            route,
            approval,
            expected,
            UnixSeconds::new(150).unwrap(),
            None,
        )
        .unwrap()
    };
    let workspace = attached.workspace_id();
    let authority = attached.authority();
    let route = attached.route_digest();
    let original = create_pool(context(actor, workspace, authority, route, None, None));
    let admitted =
        InventoryRequest::from_protected_wire(owner.clone(), current, original.protected_wire())
            .unwrap();
    assert!(!admitted.replay_only());
    assert_eq!(
        admitted.command().protected_wire(),
        original.protected_wire()
    );
    let replay = |command: CapturedPoolCreation| {
        InventoryRequest::replay_from_protected_wire(
            owner.clone(),
            current,
            command.protected_wire(),
        )
    };
    let prior_actor = ActorRef::new(
        actor.participant(),
        actor.role(),
        actor.organization(),
        Some(GrantId::from_bytes([99; 32])),
    );
    let prior = create_pool(context(
        prior_actor,
        workspace,
        authority,
        route,
        None,
        None,
    ));
    assert!(
        replay(prior)
            .unwrap()
            .retained_copy()
            .unwrap()
            .replay_only()
    );

    let other_key =
        PublicKey::from_hex("c6047f9441ed7d6d3045406e95c07cd85c778e4b8cef3ca7abac09b95c709ee5")
            .unwrap();
    for (changed_actor, changed_workspace, changed_authority, changed_route) in [
        (actor, WorkspaceId::from_bytes([9; 32]), authority, route),
        (actor, workspace, foreign, route),
        (
            actor,
            workspace,
            authority,
            RouteDigest::from_bytes([9; 32]),
        ),
        (
            ActorRef::new(other_key, actor.role(), None, actor.grant_id()),
            workspace,
            authority,
            route,
        ),
        (
            ActorRef::new(
                actor.participant(),
                ActorRole::Buyer,
                None,
                actor.grant_id(),
            ),
            workspace,
            authority,
            route,
        ),
        (
            ActorRef::new(
                actor.participant(),
                actor.role(),
                Some(other_key),
                actor.grant_id(),
            ),
            workspace,
            authority,
            route,
        ),
    ] {
        let command = create_pool(context(
            changed_actor,
            changed_workspace,
            changed_authority,
            changed_route,
            None,
            None,
        ));
        assert_eq!(replay(command).err(), Some(OperationError::InvalidCommand));
    }
    let expected = ExpectedOrder::new(
        OrderId::from_bytes([10; 32]),
        None,
        Sequence::new(0).unwrap(),
        None,
        attached.checkpoint().clone(),
    );
    assert_eq!(
        replay(create_pool(context(
            actor,
            workspace,
            authority,
            route,
            None,
            Some(expected)
        )))
        .err(),
        Some(OperationError::MissingHistory)
    );
    let approval = Approval::new(
        ApprovalIntentDigest::from_bytes([11; 32]),
        "pool creation",
        UnixSeconds::new(150).unwrap(),
    )
    .unwrap();
    assert_eq!(
        replay(create_pool(context(
            actor,
            workspace,
            authority,
            route,
            Some(approval),
            None
        )))
        .err(),
        Some(OperationError::UnverifiedApproval)
    );
    assert_eq!(
        InventoryRequest::new(owner.clone(), checkpoint(foreign, 2), original).err(),
        Some(WorkspaceError::StaleAuthority.into())
    );
    assert_eq!(
        InventoryRequest::replay_from_protected_wire(owner, current, b"{}").err(),
        Some(OperationError::RecoveryRequired)
    );
}

fn pool(id: u8, unit: PoolUnit, version: u64) -> PoolSnapshot {
    PoolSnapshot::new(
        PoolId::from_bytes([id; 32]),
        unit,
        PoolBalances::new(StockTicks::ZERO, PhysicalBalances::ZERO).unwrap(),
        Sequence::new(version).unwrap(),
    )
}

fn commit() -> CommitAttempt {
    CommitAttempt::new(
        WorkspaceId::from_bytes([1; 32]),
        OperationId::from_bytes([6; 32]),
        CommandDigest::from_bytes([9; 32]),
        Some(TransactionId::from_bytes([10; 32])),
    )
}

#[test]
fn inventory_receipts_enforce_the_original_effect_family_and_versions() {
    let each = PoolUnit::new(MeasurementUnit::Each, 0).unwrap();
    let gram = PoolUnit::new(MeasurementUnit::Gram, 0).unwrap();
    let create = InventoryCommandKind::CreatePool;
    let add = InventoryCommandKind::AddStock;
    let current = checkpoint(authority(), 2);
    let attempt = commit();
    let pending = CommitAttempt::new(
        attempt.workspace_id(),
        attempt.operation_id(),
        attempt.command_digest(),
        None,
    );
    let created =
        InventoryReceipt::from_committed_store(attempt, create, pool(8, each, 1), current).unwrap();
    assert_eq!(created.kind(), create);
    assert_eq!(created.transaction_id(), attempt.transaction_id());
    assert!(created.mapping().is_none());
    for (attempt, kind, value, checkpoint) in [
        (pending, create, pool(8, each, 1), current),
        (attempt, create, pool(8, each, 0), current),
        (attempt, create, pool(8, each, 2), current),
        (attempt, add, pool(8, each, 1), current),
        (
            attempt,
            InventoryCommandKind::MapOption,
            pool(8, each, 2),
            current,
        ),
        (
            attempt,
            create,
            pool(8, each, 1),
            checkpoint(authority(), 0),
        ),
    ] {
        assert_eq!(
            InventoryReceipt::from_committed_store(attempt, kind, value, checkpoint).err(),
            Some(OperationError::RecoveryRequired)
        );
    }
    let mapping = OptionPoolMapping::new(
        OptionMappingKey::new(
            ListingCoordinate::new(participant(), ListingId::from_bytes([1; 16])),
            ListingOptionId::from_bytes([2; 32]),
        ),
        PoolId::from_bytes([8; 32]),
        each,
        Quantity::new("1".parse().unwrap(), MeasurementUnit::Each).unwrap(),
        Sequence::new(1).unwrap(),
    )
    .unwrap();
    let mapped =
        InventoryReceipt::from_committed_mapping(attempt, pool(8, each, 1), mapping, current)
            .unwrap();
    assert_eq!(mapped.mapping(), Some(mapping));
    for (attempt, value, checkpoint) in [
        (pending, pool(8, each, 1), current),
        (attempt, pool(8, each, 0), current),
        (attempt, pool(9, each, 1), current),
        (attempt, pool(8, gram, 1), current),
        (attempt, pool(8, each, 1), checkpoint(authority(), 0)),
    ] {
        assert_eq!(
            InventoryReceipt::from_committed_mapping(attempt, value, mapping, checkpoint).err(),
            Some(OperationError::RecoveryRequired)
        );
    }
}

#[test]
fn retained_deficits_require_distinct_allocations_from_the_corrected_pool() {
    let each = PoolUnit::new(MeasurementUnit::Each, 0).unwrap();
    let effect = |kind| {
        InventoryReceipt::from_committed_store(
            commit(),
            kind,
            pool(8, each, 2),
            checkpoint(authority(), 2),
        )
        .unwrap()
    };
    let deficit = |acceptance, line, pool, backed: bool| {
        let one = StockTicks::new(1).unwrap();
        let zero = StockTicks::ZERO;
        let (backed, missing) = if backed { (one, zero) } else { (zero, one) };
        let backing = ObligationBacking::new(one, backed, missing).unwrap();
        StockDeficit::from_host_metadata(
            OperationId::from_bytes([acceptance; 32]),
            OperationId::from_bytes([10; 32]),
            AgreementLineId::from_bytes([line; 32]),
            PoolId::from_bytes([pool; 32]),
            backing,
        )
    };
    let removed = effect(InventoryCommandKind::RemoveStock);
    let original = deficit(1, 2, 8, false);
    let preserved = removed
        .clone()
        .with_deficits(vec![
            original,
            deficit(1, 3, 8, false),
            deficit(2, 2, 8, false),
        ])
        .unwrap();
    assert_eq!(preserved.deficits()[0], original);
    assert_eq!(preserved.deficits().len(), 3);
    for rows in [
        vec![deficit(1, 2, 9, false)],
        vec![deficit(1, 2, 8, true)],
        vec![original, original],
        (1..=33).map(|line| deficit(1, line, 8, false)).collect(),
    ] {
        assert_eq!(
            removed.clone().with_deficits(rows).err(),
            Some(OperationError::RecoveryRequired)
        );
    }
    assert_eq!(
        effect(InventoryCommandKind::AddStock)
            .with_deficits(vec![original])
            .err(),
        Some(OperationError::RecoveryRequired)
    );
    assert_eq!(
        InventoryCheckpointRef::from_host_metadata(authority(), Sequence::new(1).unwrap(), None),
        Err(WorkspaceError::InvalidInput)
    );
}

#[test]
fn stock_snapshot_refuses_unconfirmed_or_unbacked_installed_obligations() {
    let ticks = |count| StockTicks::new(count).unwrap();
    let physical = PhysicalBalances {
        available: ticks(2),
        committed_hold: ticks(2),
        physical_quarantine: ticks(1),
        ..PhysicalBalances::ZERO
    };
    let view = |version| {
        PoolView::new(
            "seed stock",
            PoolSnapshot::new(
                PoolId::from_bytes([8; 32]),
                PoolUnit::new(MeasurementUnit::Each, 0).unwrap(),
                PoolBalances::new(ticks(5), physical).unwrap(),
                Sequence::new(version).unwrap(),
            ),
        )
        .unwrap()
    };
    let obligations = |remaining, backed, deficit| {
        ObligationBacking::new(ticks(remaining), ticks(backed), ticks(deficit)).unwrap()
    };
    let observed = obligations(4, 3, 1);
    let current = checkpoint(authority(), 2);
    let exact = StockSnapshot::from_host_metadata(view(1), observed, current).unwrap();
    assert_eq!(exact.installed_obligations(), observed);
    assert_eq!(exact.checkpoint(), current);
    for (pool, installed, at) in [
        (view(0), observed, current),
        (view(1), observed, checkpoint(authority(), 0)),
        (view(1), obligations(6, 3, 3), current),
        (view(1), obligations(4, 4, 0), current),
    ] {
        assert_eq!(
            StockSnapshot::from_host_metadata(pool, installed, at).err(),
            Some(OperationError::RecoveryRequired)
        );
    }
}
