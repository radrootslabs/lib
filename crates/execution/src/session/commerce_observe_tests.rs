//! Exercise the read-only Core acceptance checks with the retained commerce vector.
use super::*;
use alloc::vec;
use radroots_domain::{
    ActorRef, ActorRole, AuthorityRef, CheckpointDigest, CheckpointRef, Coverage, ExecutorId,
    Generation, GrantId, IssuanceWindow, RouteDigest, Sequence, TransactionId, WorkspaceId,
};
use radroots_protocol::{command::CapturedStockCommitment, commerce};
use radroots_signing::provider::ProviderError;
use radroots_storage::workspace::{
    AttachmentInput, WorkspaceScope, seller_stock::StockAuthorizationRef,
};

struct Snapshot {
    original: StockAcceptanceReceipt,
    plan: Option<CommerceSigningPlan>,
    recipients: [AcceptanceRecipient; 2],
    installation: Option<InstalledAcceptance>,
    aborted: bool,
    delivery: Option<[StockDeliverySummary; 2]>,
}

impl AcceptanceSnapshot for Snapshot {
    fn preparation(&self) -> &StockAcceptanceReceipt {
        &self.original
    }
    fn plan(&self) -> Option<&CommerceSigningPlan> {
        self.plan.as_ref()
    }
    fn checkpoint(&self) -> InventoryCheckpointRef {
        self.original.checkpoint()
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

fn binding(workspace: WorkspaceId, author: PublicKey) -> WorkspaceBinding {
    let authority = AuthorityRef::new(ExecutorId::from_bytes([2; 32]), Generation::new(1).unwrap());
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
            plan: Some(plan),
            recipients,
            installation: None,
            aborted: false,
            delivery: None,
        },
    )
}

fn require_recovery(selection: &AcceptanceSelection, snapshot: &Snapshot) {
    assert!(matches!(
        observe(selection, snapshot),
        Err(OperationError::RecoveryRequired)
    ));
}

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
