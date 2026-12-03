//! Controlled capture, retry and conversion of verified original bytes.
use super::*;
use crate::session::commerce::{AcceptanceClaim, AcceptanceSelection};
use alloc::{boxed::Box, vec};
use futures::executor::block_on;
use radroots_domain::{
    ActorRef, ActorRole, AuthorityRef, CheckpointDigest, CheckpointRef, CommandDigest, Coverage,
    ExecutorId, Generation, GrantId, OperationId, PoolId, RouteDigest, Sequence, SigningAttemptId,
    TransactionId, UnixSeconds, WorkspaceId,
    stock::{OptionMappingKey, OptionPoolMapping, PoolView},
};
use radroots_protocol::{
    command::CapturedOrderAcceptance,
    commerce::{self, CommerceSigningPlan, EncodedCommerceRumor},
};
use radroots_signing::{
    issuance::{OutcomeKind, SigningIntent, SigningOutcome},
    provider::ProviderCall,
    request::CancellationSignal,
};
use radroots_storage::{
    event::BoxFuture,
    inventory::{InventoryCheckpointRef, InventoryOutcome, InventoryReceipt, InventoryRequest},
    workspace::{
        AttachmentInput, WorkspaceBinding, WorkspaceError, WorkspaceScope, WorkspaceStore,
    },
};
use std::{collections::VecDeque, num::NonZeroU64};
#[path = "stock_unissued_tests.rs"]
mod unissued;

#[cfg(test)]
enum Reply {
    Unknown,
    ChangedClaim,
    Committed,
}

#[cfg(test)]
#[derive(Default)]
struct EvidencePort {
    replies: Mutex<VecDeque<Reply>>,
    reconciliations: Mutex<Vec<bool>>,
}

#[cfg(test)]
impl EvidencePort {
    fn append(
        &self,
        request: &StockEvidenceRequest,
        proof: &AttachmentProof,
        reconcile: bool,
    ) -> Result<StockEvidenceOutcome, OperationError> {
        use radroots_storage::command::CommitAttempt;

        assert_eq!(proof.with_secret(|bytes| *bytes), [7; 32]);
        request.with_json(|raw| {
            assert_eq!(
                raw,
                include_str!("../../tests/fixtures/commerce_verification/seal_signed.json")
            );
        });
        self.reconciliations.lock().unwrap().push(reconcile);
        let reply = self
            .replies
            .lock()
            .unwrap()
            .pop_front()
            .expect("unexpected append");
        let attempt = CommitAttempt::new(
            request.binding().input().workspace_id(),
            request.operation_id(),
            request.command_digest(),
            Some(TransactionId::from_bytes([8; 32])),
        );
        let claim = match reply {
            Reply::Unknown => return Ok(StockEvidenceOutcome::Unknown(attempt)),
            Reply::ChangedClaim => SigningAttemptId::from_bytes([9; 32]),
            Reply::Committed => request.signing_attempt_id(),
        };
        StockEvidenceReceipt::from_committed_store(
            attempt,
            claim,
            request.recipient(),
            request.evidence_digest(),
            request.observed_at_unix_ms(),
        )
        .map(StockEvidenceOutcome::Committed)
    }
}

#[cfg(test)]
impl WorkspaceStore for EvidencePort {
    fn authenticate(
        &self,
        _: AttachmentInput,
        _: AttachmentProof,
    ) -> BoxFuture<'_, Result<WorkspaceBinding, WorkspaceError>> {
        panic!("mapping refusal must execute no host IO")
    }
    fn close_workspace(&self) -> BoxFuture<'_, Result<(), WorkspaceError>> {
        panic!("mapping refusal must execute no host IO")
    }
}
#[cfg(test)]
impl InventoryStore for EvidencePort {
    fn capture_stock_evidence<'a>(
        &'a self,
        request: &'a StockEvidenceRequest,
        proof: &'a AttachmentProof,
    ) -> BoxFuture<'a, Result<StockEvidenceOutcome, OperationError>> {
        Box::pin(async move { self.append(request, proof, false) })
    }
    fn reconcile_stock_evidence<'a>(
        &'a self,
        request: &'a StockEvidenceRequest,
        proof: &'a AttachmentProof,
    ) -> BoxFuture<'a, Result<StockEvidenceOutcome, OperationError>> {
        Box::pin(async move { self.append(request, proof, true) })
    }
    fn option_mapping(
        &self,
        _: WorkspaceBinding,
        _: InventoryCheckpointRef,
        _: OptionMappingKey,
        _: AttachmentProof,
    ) -> BoxFuture<'_, Result<Option<OptionPoolMapping>, OperationError>> {
        panic!("unexpected IO")
    }
    fn execute_inventory(
        &self,
        _: InventoryRequest,
        _: AttachmentProof,
    ) -> BoxFuture<'_, Result<InventoryOutcome, OperationError>> {
        panic!("unexpected IO")
    }
    fn inventory_operation(
        &self,
        _: WorkspaceBinding,
        _: InventoryCheckpointRef,
        _: OperationId,
        _: Option<CommandDigest>,
        _: AttachmentProof,
    ) -> BoxFuture<'_, Result<Option<InventoryReceipt>, OperationError>> {
        panic!("unexpected IO")
    }
    fn pool(
        &self,
        _: WorkspaceBinding,
        _: InventoryCheckpointRef,
        _: PoolId,
        _: AttachmentProof,
    ) -> BoxFuture<'_, Result<Option<PoolView>, OperationError>> {
        panic!("unexpected IO")
    }
}
#[cfg(test)]
type ObservedFixture = (
    ObtainedContext,
    radroots_signing::issuance::SignedArtifact,
    std::sync::Weak<()>,
);

#[cfg(test)]
fn fixture() -> ObservedFixture {
    // A non-stock descriptor must refuse conversion before any host call.
    fixture_with(
        WorkspaceScope::NewSellerOutbox,
        Shared::new(EvidencePort::default()),
    )
}

#[cfg(test)]
fn fixture_with(scope: WorkspaceScope, port: Shared<EvidencePort>) -> ObservedFixture {
    let command = CapturedOrderAcceptance::parse(include_bytes!(
        "../../tests/fixtures/commerce_verification/command_wire.json"
    ))
    .unwrap();
    let record = commerce::decode(include_bytes!(
        "../../tests/fixtures/commerce_verification/record_wire.json"
    ))
    .unwrap();
    let rumor = EncodedCommerceRumor::capture(record.content()).unwrap();
    let plan = CommerceSigningPlan::parse(
        command.context().operation_id(),
        command.digest(),
        &rumor,
        include_bytes!("../../tests/fixtures/commerce_verification/plan_wire.bin"),
    )
    .unwrap();
    let seal = &plan.seals()[0];
    let intent = SigningIntent::from_commerce_seal(
        seal,
        ProviderCall::new(
            rumor.author(),
            NonZeroU64::new(600000).unwrap(),
            CancellationSignal::new(),
        ),
    )
    .unwrap();
    let wire = include_str!("../../tests/fixtures/commerce_verification/seal_signed.json");
    let (_, OutcomeKind::Obtained(artifact)) =
        SigningOutcome::capture(&intent, wire.into(), None).into_parts()
    else {
        panic!("fixture must verify as the exact original signed artifact")
    };
    let authority = AuthorityRef::new(ExecutorId::from_bytes([2; 32]), Generation::new(1).unwrap());
    let input = AttachmentInput::new(
        WorkspaceId::from_bytes([1; 32]),
        authority,
        rumor.author(),
        "local://model",
        rumor.author(),
        GrantId::from_bytes([3; 32]),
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
    let binding = WorkspaceBinding::from_authenticated_host(
        input.clone(),
        scope,
        ActorRef::new(
            rumor.author(),
            ActorRole::Seller,
            None,
            Some(input.grant_id()),
        ),
        "device",
        Sequence::new(1).unwrap(),
        UnixSeconds::new(200).unwrap(),
        UnixSeconds::new(100).unwrap(),
    )
    .unwrap();
    let lease = Shared::new(());
    let weak = Shared::downgrade(&lease);
    let context = ObtainedContext {
        selection: AcceptanceSelection {
            binding,
            minimum: InventoryCheckpointRef::from_host_metadata(
                authority,
                Sequence::new(0).unwrap(),
                None,
            )
            .unwrap(),
            operation: command.context().operation_id(),
            digest: command.digest(),
        },
        claim: AcceptanceClaim {
            id: SigningAttemptId::from_bytes([6; 32]),
            binding: intent.binding(),
        },
        recipient: seal.recipient(),
        store: port,
        proof: AttachmentProof::from_protected_input(&[7; 32]).unwrap(),
        lease: lease.clone(),
    };
    drop(lease);
    (context, artifact, weak)
}
#[test]
fn mapping_refusal_keeps_verified_artifact_credentials_and_lease_before_any_storage_request() {
    let (context, artifact, weak) = fixture();
    let wire = include_str!("../../tests/fixtures/commerce_verification/seal_signed.json");
    let owner = Owner::default();
    let entry = owner.retain_obtained(context, artifact);
    assert_eq!(
        block_on(owner.capture_obtained(&entry)).unwrap_err().code(),
        crate::Code::Unauthorized
    );
    drop(entry);
    assert!(weak.upgrade().is_some());
    assert!(owner.ensure_ready().is_err());
    assert_eq!(
        block_on(owner.drain()).unwrap_err().code(),
        crate::Code::Unauthorized
    );
    let retained = owner.unmapped.lock().unwrap();
    assert_eq!(retained.len(), 1);
    assert_eq!(retained[0].context.proof.with_secret(|b| *b), [7; 32]);
    retained[0].artifact.with_json(|raw| assert_eq!(raw, wire));
    assert!(owner.pending.lock().unwrap().is_empty());
}

#[test]
fn checked_retry_reuses_the_confirmed_capture_without_another_append() {
    let port = Shared::new(EvidencePort {
        replies: Mutex::new(VecDeque::from([
            Reply::Unknown,
            Reply::ChangedClaim,
            Reply::Unknown,
            Reply::Committed,
        ])),
        ..EvidencePort::default()
    });
    let (context, artifact, weak) = fixture_with(WorkspaceScope::SellerStockOwner, port.clone());
    let operation = context.selection.operation;
    let claim = context.claim.id;
    let owner = Owner::default();
    let entry = owner.retain_obtained(context, artifact);
    let StockEvidenceOutcome::Unknown(anchor) = block_on(owner.capture_obtained(&entry)).unwrap()
    else {
        panic!("uncertain append must preserve its original anchor");
    };
    assert_eq!(anchor.operation_id(), operation);
    assert!(owner.unmapped.lock().unwrap().is_empty());
    assert_eq!(owner.pending.lock().unwrap().len(), 1);
    assert_eq!(
        block_on(owner.capture_obtained(&entry)).unwrap_err().code(),
        crate::Code::RecoveryRequired
    );
    assert_eq!(
        block_on(owner.drain()).unwrap_err().code(),
        crate::Code::RecoveryRequired
    );
    assert!(owner.ensure_ready().is_err());
    assert!(weak.upgrade().is_some());
    block_on(owner.drain()).unwrap();
    assert!(owner.ensure_ready().is_ok());
    let StockEvidenceOutcome::Committed(confirmed) =
        block_on(owner.capture_obtained(&entry)).unwrap()
    else {
        panic!("a retry must use the confirmed append");
    };
    assert_eq!(confirmed.attempt(), anchor);
    assert_eq!(confirmed.signing_attempt_id(), claim);
    assert_eq!(
        *port.reconciliations.lock().unwrap(),
        [false, false, true, true]
    );
    assert!(port.replies.lock().unwrap().is_empty());
    drop(entry);
    assert!(weak.upgrade().is_none());
}
