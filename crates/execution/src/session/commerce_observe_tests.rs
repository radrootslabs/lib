//! Exercise the read-only Core acceptance checks with the retained commerce vector.
use super::*;
use alloc::vec;
use radroots_domain::{
    ActorRef, ActorRole, AuthorityRef, CheckpointDigest, CheckpointRef, Coverage, EnvelopeEventId,
    ExecutorId, Generation, GrantId, IssuanceWindow, RouteDigest, Sequence, TransactionId,
    WorkspaceId,
};
use radroots_protocol::{command::CapturedStockCommitment, commerce};
use radroots_signing::provider::ProviderError;
use radroots_storage::{
    inventory::{StockEnvelopeReceipt, StockEnvelopeRequest},
    workspace::{AttachmentInput, WorkspaceScope, seller_stock::StockAuthorizationRef},
};

#[path = "commerce_rewrap_owner_tests.rs"]
mod rewrap_owner;
#[path = "commerce_runtime_test_io.rs"]
pub(super) mod runtime_io;
#[path = "commerce_acceptance_runtime_tests.rs"]
mod runtime_tests;

#[cfg(test)]
struct Snapshot {
    original: StockAcceptanceReceipt,
    checkpoint: InventoryCheckpointRef,
    plan: Option<CommerceSigningPlan>,
    recipients: [AcceptanceRecipient; 2],
    installation: Option<InstalledAcceptance>,
    aborted: bool,
    delivery: Option<[StockDeliverySummary; 2]>,
}

#[cfg(test)]
impl AcceptanceSnapshot for Snapshot {
    fn preparation(&self) -> &StockAcceptanceReceipt {
        &self.original
    }
    fn plan(&self) -> Option<&CommerceSigningPlan> {
        self.plan.as_ref()
    }
    fn checkpoint(&self) -> InventoryCheckpointRef {
        self.checkpoint
    }
    fn recipients(&self) -> [AcceptanceRecipient; 2] {
        self.recipients
    }
    fn installation(&self) -> Option<InstalledAcceptance> {
        self.installation
    }
    fn aborted(&self) -> bool {
        self.aborted
    }
    fn delivery(&self) -> Option<&[StockDeliverySummary; 2]> {
        self.delivery.as_ref()
    }
}

#[cfg(test)]
fn binding(workspace: WorkspaceId, author: PublicKey) -> WorkspaceBinding {
    let authority = AuthorityRef::new(ExecutorId::from_bytes([2; 32]), Generation::new(1).unwrap());
    binding_for_authority(workspace, author, authority)
}

#[cfg(test)]
fn binding_for_authority(
    workspace: WorkspaceId,
    author: PublicKey,
    authority: AuthorityRef,
) -> WorkspaceBinding {
    let grant = GrantId::from_bytes([3; 32]);
    let input = AttachmentInput::new(
        workspace,
        authority,
        author,
        "local://model",
        author,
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
        input,
        WorkspaceScope::SellerStockOwner,
        ActorRef::new(author, ActorRole::Seller, None, Some(grant)),
        "fixture owner",
        Sequence::new(1).unwrap(),
        UnixSeconds::new(200).unwrap(),
        UnixSeconds::new(100).unwrap(),
    )
    .unwrap()
}

#[cfg(test)]
fn fixture() -> (AcceptanceSelection, Snapshot) {
    let command = CapturedStockCommitment::parse(include_bytes!(
        "../../tests/fixtures/commerce_verification/command_wire.json"
    ))
    .unwrap();
    let record = commerce::decode(include_bytes!(
        "../../tests/fixtures/commerce_verification/record_wire.json"
    ))
    .unwrap();
    let rumor = EncodedCommerceRumor::capture(record.content()).unwrap();
    let workspace = WorkspaceId::from_bytes([1; 32]);
    let binding = binding(workspace, rumor.author());
    let minimum = InventoryCheckpointRef::from_host_metadata(
        binding.input().authority(),
        Sequence::new(1).unwrap(),
        Some(CheckpointDigest::from_bytes([6; 32])),
    )
    .unwrap()
    .with_authorization(
        StockAuthorizationRef::from_host_metadata(
            Sequence::new(1).unwrap(),
            CheckpointDigest::from_bytes([7; 32]),
        )
        .unwrap(),
    );
    let operation = command.context().operation_id();
    let digest = command.digest();
    let plan = CommerceSigningPlan::parse(
        operation,
        digest,
        &rumor,
        include_bytes!("../../tests/fixtures/commerce_verification/plan_wire.bin"),
    )
    .unwrap();
    let window = IssuanceWindow::new(
        rumor.created_at(),
        UnixSeconds::new(rumor.created_at().get() + 30).unwrap(),
    )
    .unwrap();
    let original = StockAcceptanceReceipt::from_committed_store(
        binding.input(),
        CommitAttempt::new(
            workspace,
            operation,
            digest,
            Some(TransactionId::from_bytes([8; 32])),
        ),
        command.context().expected().unwrap().order_id(),
        command.authorization(),
        command.terms_digest(),
        minimum,
        vec![],
        0,
        window,
        rumor,
    )
    .unwrap();
    let recipients = core::array::from_fn(|index| {
        let recipient = original.rumor().recipients()[index];
        let seal = plan
            .seals()
            .iter()
            .find(|seal| seal.recipient() == recipient)
            .unwrap();
        AcceptanceRecipient {
            recipient,
            claim: Some(AcceptanceClaim {
                id: SigningAttemptId::from_bytes([9 + index as u8; 32]),
                binding: SigningIntent::from_commerce_seal(seal, call(&original).unwrap())
                    .unwrap()
                    .binding(),
            }),
            evidence: None,
            original_unissued: None,
        }
    });
    (
        AcceptanceSelection {
            binding,
            minimum,
            operation,
            digest,
        },
        Snapshot {
            original,
            checkpoint: minimum,
            plan: Some(plan),
            recipients,
            installation: None,
            aborted: false,
            delivery: None,
        },
    )
}

#[cfg(test)]
fn require_recovery(selection: &AcceptanceSelection, snapshot: &Snapshot) {
    assert!(matches!(
        observe(selection, snapshot),
        Err(OperationError::RecoveryRequired)
    ));
}

#[cfg(test)]
#[test]
fn confirmed_stock_admission_checks_both_reports_against_the_selected_operation() {
    use radroots_storage::inventory::StockAbortReceipt;

    let (selected, _) = fixture();
    let reports = || {
        let (_, snapshot) = fixture();
        let preparation = snapshot.original;
        let aborted = StockAbortReceipt::from_committed_store(
            selected.binding.input(),
            preparation.attempt(),
            preparation.order_id(),
            preparation.prepared_at(),
            preparation.checkpoint(),
            vec![],
        )
        .unwrap();
        [
            StockAcceptanceOutcome::Prepared(Box::new(preparation)),
            StockAcceptanceOutcome::Aborted(Box::new(aborted)),
        ]
    };
    for outcome in reports() {
        assert!(confirm_acceptance_admission(&selected, outcome).is_ok());
    }
    for different in [
        AcceptanceSelection {
            binding: binding(
                WorkspaceId::from_bytes([59; 32]),
                selected.binding.input().participant(),
            ),
            ..selected.clone()
        },
        AcceptanceSelection {
            operation: OperationId::from_bytes([61; 32]),
            ..selected.clone()
        },
        AcceptanceSelection {
            digest: CommandDigest::from_bytes([62; 32]),
            ..selected.clone()
        },
    ] {
        for outcome in reports() {
            let error = confirm_acceptance_admission(&different, outcome).unwrap_err();
            assert_eq!(error.code(), crate::Code::RecoveryRequired);
            assert_eq!(error.context().admission(), crate::Admission::Unknown);
            assert_eq!(error.context().operation_id(), Some(different.operation));
        }
    }
    let (_, snapshot) = fixture();
    let error = confirm_acceptance_admission(
        &selected,
        StockAcceptanceOutcome::Unknown(snapshot.original.attempt()),
    )
    .unwrap_err();
    assert_eq!(error.code(), crate::Code::CommitUnknown);
    assert_eq!(error.context().operation_id(), Some(selected.operation));

    let unconfirmed = CommitAttempt::new(
        selected.binding.input().workspace_id(),
        selected.operation,
        selected.digest,
        None,
    );
    assert!(
        StockAbortReceipt::from_committed_store(
            selected.binding.input(),
            unconfirmed,
            snapshot.original.order_id(),
            snapshot.original.prepared_at(),
            snapshot.original.checkpoint(),
            vec![],
        )
        .is_err()
    );
}

#[cfg(test)]
fn installed_fixture() -> (AcceptanceSelection, Snapshot, usize) {
    let (selection, mut snapshot) = fixture();
    let peer = snapshot
        .recipients
        .iter()
        .position(|recipient| recipient.recipient != snapshot.original.rumor().author())
        .unwrap();
    let preparation = snapshot.original.attempt();
    let install = InstalledAcceptance {
        attempt: CommitAttempt::new(
            preparation.workspace_id(),
            preparation.operation_id(),
            preparation.command_digest(),
            Some(TransactionId::from_bytes([14; 32])),
        ),
        order: snapshot.original.order_id(),
        record: snapshot.original.rumor().record_id(),
        checkpoint: snapshot.checkpoint(),
    };
    snapshot.recipients[peer].evidence = Some(
        StockEvidenceReceipt::from_committed_store(
            CommitAttempt::new(
                preparation.workspace_id(),
                preparation.operation_id(),
                preparation.command_digest(),
                Some(TransactionId::from_bytes([15; 32])),
            ),
            snapshot.recipients[peer].claim.unwrap().id,
            snapshot.recipients[peer].recipient,
            [16; 32],
            None,
        )
        .unwrap(),
    );
    snapshot.installation = Some(install);
    (selection, snapshot, peer)
}

#[cfg(test)]
pub(super) fn installed_delivery_fixture() -> (
    AcceptanceSelection,
    CommerceSigningPlan,
    StockEnvelopeRequest,
    StockEnvelopeReceipt,
) {
    let (selection, snapshot, peer) = installed_fixture();
    let recipient = snapshot.recipients[peer].recipient;
    let evidence = snapshot.recipients[peer].evidence.unwrap();
    let request = StockEnvelopeRequest::new(
        selection.binding.clone(),
        selection.minimum,
        selection.operation,
        selection.digest,
        recipient,
        None,
    )
    .unwrap();
    let envelope = StockEnvelopeReceipt::from_committed_store(
        &request,
        CommitAttempt::new(
            selection.binding.input().workspace_id(),
            selection.operation,
            selection.digest,
            Some(TransactionId::from_bytes([24; 32])),
        ),
        evidence,
        snapshot
            .installation
            .unwrap()
            .attempt
            .transaction_id()
            .unwrap(),
        EnvelopeEventId::from_bytes([25; 32]),
        [26; 32],
        selection.minimum,
    )
    .unwrap();
    (selection, snapshot.plan.unwrap(), request, envelope)
}

#[cfg(test)]
#[test]
fn retained_installation_requires_the_confirmed_original_and_peer_evidence() {
    let (selection, mut snapshot, peer) = installed_fixture();
    let admitted = snapshot.installation.unwrap();
    let original = snapshot.original.attempt();
    assert_eq!(
        observe(&selection, &snapshot).unwrap().installation(),
        Some(admitted)
    );
    for invalid in [
        InstalledAcceptance {
            attempt: CommitAttempt::new(
                original.workspace_id(),
                OperationId::from_bytes([61; 32]),
                original.command_digest(),
                admitted.attempt.transaction_id(),
            ),
            ..admitted
        },
        InstalledAcceptance {
            attempt: CommitAttempt::new(
                original.workspace_id(),
                original.operation_id(),
                original.command_digest(),
                None,
            ),
            ..admitted
        },
        InstalledAcceptance {
            order: OrderId::from_bytes([64; 32]),
            ..admitted
        },
        InstalledAcceptance {
            record: RecordId::from_bytes([65; 32]),
            ..admitted
        },
    ] {
        snapshot.installation = Some(invalid);
        require_recovery(&selection, &snapshot);
    }
    snapshot.installation = Some(admitted);
    snapshot.recipients[peer].evidence = None;
    require_recovery(&selection, &snapshot);
}

#[cfg(test)]
#[test]
fn retained_delivery_requires_the_original_recipient_evidence_and_installation() {
    let (selection, mut snapshot, peer) = installed_fixture();
    let original = snapshot.original.attempt();
    let installation = snapshot.installation.unwrap();
    let evidence = snapshot.recipients[peer].evidence.unwrap();
    let checkpoint = snapshot.checkpoint();
    let request = |recipient| {
        StockEnvelopeRequest::new(
            selection.binding.clone(),
            checkpoint,
            selection.operation,
            selection.digest,
            recipient,
            None,
        )
        .unwrap()
    };
    let peer_recipient = snapshot.recipients[peer].recipient;
    let with_source = |evidence, installation| {
        let source = StockEnvelopeReceipt::from_committed_store(
            &request(peer_recipient),
            CommitAttempt::new(
                original.workspace_id(),
                original.operation_id(),
                original.command_digest(),
                Some(TransactionId::from_bytes([17; 32])),
            ),
            evidence,
            installation,
            EnvelopeEventId::from_bytes([18; 32]),
            [19; 32],
            checkpoint,
        )
        .unwrap();
        StockDeliverySummary::from_store_report(
            &request(source.recipient()),
            Some(source),
            None,
            0,
            vec![],
            checkpoint,
        )
        .unwrap()
    };
    let empty_report = |recipient, checkpoint| {
        StockDeliverySummary::from_store_report(
            &request(recipient),
            None,
            None,
            0,
            vec![],
            checkpoint,
        )
        .unwrap()
    };
    let installation_id = installation.attempt.transaction_id().unwrap();
    let mut admitted = core::array::from_fn(|index| {
        empty_report(snapshot.recipients[index].recipient, checkpoint)
    });
    admitted[peer] = with_source(evidence, installation_id);
    snapshot.delivery = Some(admitted.clone());
    assert_eq!(
        observe(&selection, &snapshot).unwrap().delivery(),
        Some(&admitted)
    );

    snapshot.delivery.as_mut().unwrap().swap(0, 1);
    require_recovery(&selection, &snapshot);
    snapshot.delivery = Some(admitted.clone());
    let later = InventoryCheckpointRef::from_host_metadata(
        checkpoint.authority(),
        Sequence::new(checkpoint.revision().get() + 1).unwrap(),
        Some(CheckpointDigest::from_bytes([20; 32])),
    )
    .unwrap();
    snapshot.delivery.as_mut().unwrap()[peer] =
        empty_report(snapshot.recipients[peer].recipient, later);
    require_recovery(&selection, &snapshot);

    let different_evidence = StockEvidenceReceipt::from_committed_store(
        evidence.attempt(),
        evidence.signing_attempt_id(),
        evidence.recipient(),
        [21; 32],
        None,
    )
    .unwrap();
    snapshot.delivery.as_mut().unwrap()[peer] = with_source(different_evidence, installation_id);
    require_recovery(&selection, &snapshot);
    snapshot.delivery.as_mut().unwrap()[peer] =
        with_source(evidence, TransactionId::from_bytes([22; 32]));
    require_recovery(&selection, &snapshot);
    snapshot.delivery = Some(admitted);
    snapshot.installation = None;
    require_recovery(&selection, &snapshot);
}

#[cfg(test)]
#[test]
fn retained_observation_requires_the_original_scope_plan_and_recipient_order() {
    let (selection, mut snapshot) = fixture();
    let observed = observe(&selection, &snapshot).unwrap();
    assert_eq!(observed.attempt(), snapshot.original.attempt());
    assert!(observed.plan_bound());
    assert!(observed.recipients() == &snapshot.recipients);
    let mut wrong = selection.clone();
    wrong.binding = binding(
        WorkspaceId::from_bytes([60; 32]),
        snapshot.original.rumor().author(),
    );
    require_recovery(&wrong, &snapshot);
    wrong = selection.clone();
    wrong.operation = OperationId::from_bytes([61; 32]);
    require_recovery(&wrong, &snapshot);
    wrong = selection.clone();
    wrong.digest = CommandDigest::from_bytes([62; 32]);
    require_recovery(&wrong, &snapshot);
    snapshot.recipients.swap(0, 1);
    require_recovery(&selection, &snapshot);
    snapshot.recipients.swap(0, 1);
    let plan = snapshot.plan.take();
    require_recovery(&selection, &snapshot);
    snapshot.plan = plan;
    snapshot.recipients[0].claim = snapshot.recipients[1].claim;
    require_recovery(&selection, &snapshot);
}

#[cfg(test)]
#[test]
fn unbound_stock_observation_refuses_later_facts_without_a_signing_claim() {
    let (selection, mut snapshot) = fixture();
    let acquired = snapshot.recipients[0].claim.unwrap();
    snapshot.plan = None;
    for recipient in &mut snapshot.recipients {
        recipient.claim = None;
    }
    assert!(!observe(&selection, &snapshot).unwrap().plan_bound());
    let original = snapshot.original.attempt();
    let attempt = CommitAttempt::new(
        original.workspace_id(),
        original.operation_id(),
        original.command_digest(),
        Some(TransactionId::from_bytes([70; 32])),
    );
    let recipient = snapshot.recipients[0].recipient;
    snapshot.recipients[0].evidence = Some(
        StockEvidenceReceipt::from_committed_store(attempt, acquired.id, recipient, [71; 32], None)
            .unwrap(),
    );
    require_recovery(&selection, &snapshot);
    snapshot.recipients[0].evidence = None;
    snapshot.recipients[0].original_unissued = Some(AcceptanceUnissuedReceipt {
        attempt,
        claim: acquired.id,
        recipient,
        reason: ProviderError::Cancelled,
        checkpoint: snapshot.checkpoint,
    });
    require_recovery(&selection, &snapshot);
}

#[cfg(test)]
#[test]
fn retained_observation_requires_the_selected_checkpoint_and_original_floor() {
    let (mut selected, mut snapshot) = fixture();
    let original = snapshot.original.checkpoint();
    let authority = original.authority();
    let foreign = AuthorityRef::new(
        ExecutorId::from_bytes([66; 32]),
        Generation::new(1).unwrap(),
    );
    let checkpoint = |authority, revision, head| {
        InventoryCheckpointRef::from_host_metadata(
            authority,
            Sequence::new(revision).unwrap(),
            head,
        )
        .unwrap()
    };
    for changed in [
        checkpoint(foreign, 1, original.head()),
        checkpoint(authority, 0, None),
        checkpoint(authority, 1, Some(CheckpointDigest::from_bytes([67; 32]))),
    ] {
        snapshot.checkpoint = changed;
        require_recovery(&selected, &snapshot);
    }
    selected.minimum = checkpoint(foreign, 0, None);
    snapshot.checkpoint = original;
    require_recovery(&selected, &snapshot);
    selected.minimum = checkpoint(authority, 0, None);
    snapshot.checkpoint = selected.minimum;
    require_recovery(&selected, &snapshot);
    snapshot.checkpoint = checkpoint(authority, 1, Some(CheckpointDigest::from_bytes([67; 32])));
    require_recovery(&selected, &snapshot);

    // Grant-set observations can advance while the inventory head is stable.
    snapshot.checkpoint = original.with_authorization(
        StockAuthorizationRef::from_host_metadata(
            Sequence::new(2).unwrap(),
            CheckpointDigest::from_bytes([68; 32]),
        )
        .unwrap(),
    );
    assert_eq!(
        observe(&selected, &snapshot).unwrap().checkpoint(),
        snapshot.checkpoint
    );
    selected.minimum = snapshot.checkpoint;
    snapshot.checkpoint = checkpoint(authority, 2, Some(CheckpointDigest::from_bytes([69; 32])));
    assert_eq!(
        observe(&selected, &snapshot).unwrap().checkpoint(),
        snapshot.checkpoint
    );
}

#[cfg(test)]
#[test]
fn retained_observation_checks_the_evidence_claim_and_each_identity() {
    let (selection, mut snapshot) = fixture();
    let original = snapshot.original.attempt();
    let recipient = snapshot.recipients[0].recipient;
    let claim = snapshot.recipients[0].claim.unwrap();
    let evidence = |attempt, id, recipient| {
        StockEvidenceReceipt::from_committed_store(attempt, id, recipient, [11; 32], None).unwrap()
    };
    let transaction = Some(TransactionId::from_bytes([12; 32]));
    let attempt = CommitAttempt::new(
        original.workspace_id(),
        original.operation_id(),
        original.command_digest(),
        transaction,
    );
    let admitted = evidence(attempt, claim.id, recipient);
    snapshot.recipients[0].evidence = Some(admitted);
    assert_eq!(
        observe(&selection, &snapshot).unwrap().recipients()[0].evidence,
        Some(admitted)
    );

    for crossed in [
        CommitAttempt::new(
            WorkspaceId::from_bytes([60; 32]),
            original.operation_id(),
            original.command_digest(),
            transaction,
        ),
        CommitAttempt::new(
            original.workspace_id(),
            OperationId::from_bytes([61; 32]),
            original.command_digest(),
            transaction,
        ),
        CommitAttempt::new(
            original.workspace_id(),
            original.operation_id(),
            CommandDigest::from_bytes([62; 32]),
            transaction,
        ),
    ] {
        snapshot.recipients[0].evidence = Some(evidence(crossed, claim.id, recipient));
        require_recovery(&selection, &snapshot);
    }
    snapshot.recipients[0].evidence = Some(evidence(
        attempt,
        claim.id,
        snapshot.recipients[1].recipient,
    ));
    require_recovery(&selection, &snapshot);
    snapshot.recipients[0].evidence = Some(evidence(
        attempt,
        snapshot.recipients[1].claim.unwrap().id,
        recipient,
    ));
    require_recovery(&selection, &snapshot);
    snapshot.recipients[0].evidence = Some(admitted);
    snapshot.recipients[0].claim = None;
    require_recovery(&selection, &snapshot);
    snapshot.recipients[0].claim = Some(claim);
    snapshot.aborted = true;
    require_recovery(&selection, &snapshot);
}

#[cfg(test)]
#[test]
fn retained_abort_requires_the_original_unissued_claims_and_checkpoint() {
    let (selection, mut snapshot) = fixture();
    let original = snapshot.original.attempt();
    let transaction = Some(TransactionId::from_bytes([13; 32]));
    let checkpoint = snapshot.checkpoint();
    snapshot.aborted = true;
    require_recovery(&selection, &snapshot);
    for recipient in &mut snapshot.recipients {
        recipient.original_unissued = Some(AcceptanceUnissuedReceipt {
            attempt: CommitAttempt::new(
                original.workspace_id(),
                original.operation_id(),
                original.command_digest(),
                transaction,
            ),
            claim: recipient.claim.unwrap().id,
            recipient: recipient.recipient,
            reason: ProviderError::DeadlineExceeded,
            checkpoint,
        });
    }
    assert!(observe(&selection, &snapshot).unwrap().aborted());
    let admitted = snapshot.recipients[0].original_unissued.unwrap();
    let foreign_checkpoint = InventoryCheckpointRef::from_host_metadata(
        AuthorityRef::new(
            ExecutorId::from_bytes([63; 32]),
            Generation::new(1).unwrap(),
        ),
        checkpoint.revision(),
        checkpoint.head(),
    )
    .unwrap();
    for crossed in [
        AcceptanceUnissuedReceipt {
            attempt: CommitAttempt::new(
                original.workspace_id(),
                OperationId::from_bytes([61; 32]),
                original.command_digest(),
                transaction,
            ),
            ..admitted
        },
        AcceptanceUnissuedReceipt {
            attempt: CommitAttempt::new(
                original.workspace_id(),
                original.operation_id(),
                original.command_digest(),
                None,
            ),
            ..admitted
        },
        AcceptanceUnissuedReceipt {
            recipient: snapshot.recipients[1].recipient,
            ..admitted
        },
        AcceptanceUnissuedReceipt {
            claim: snapshot.recipients[1].claim.unwrap().id,
            ..admitted
        },
        AcceptanceUnissuedReceipt {
            checkpoint: foreign_checkpoint,
            ..admitted
        },
    ] {
        snapshot.recipients[0].original_unissued = Some(crossed);
        require_recovery(&selection, &snapshot);
    }
    snapshot.recipients[0].original_unissued = Some(admitted);
    snapshot.recipients[0].claim = None;
    require_recovery(&selection, &snapshot);
}
