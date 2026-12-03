//! Test Core custody of rewrap admission reports before any wrapping work.
use super::*;
use crate::session::stock_evidence::{DeliveryContext, Owner};
use futures::executor::block_on;
use radroots_domain::{
    PoolId,
    stock::{OptionMappingKey, OptionPoolMapping, PoolView},
};
use radroots_storage::{
    event::BoxFuture,
    inventory::{
        InventoryOutcome, InventoryReceipt, InventoryRequest, StockRewrapAdmission,
        StockRewrapOutcome, StockRewrapRequest,
    },
    workspace::{WorkspaceError, WorkspaceStore},
};
use std::sync::Mutex;

struct RewrapStore {
    reply: Mutex<Option<StockRewrapOutcome>>,
    repaired: Mutex<Vec<OperationId>>,
}

impl WorkspaceStore for RewrapStore {
    fn authenticate(
        &self,
        _: AttachmentInput,
        _: AttachmentProof,
    ) -> BoxFuture<'_, Result<WorkspaceBinding, WorkspaceError>> {
        panic!("admission custody must use the retained binding")
    }
    fn close_workspace(&self) -> BoxFuture<'_, Result<(), WorkspaceError>> {
        panic!("admission custody cannot close the workspace")
    }
}

impl InventoryStore for RewrapStore {
    fn option_mapping(
        &self,
        _: WorkspaceBinding,
        _: InventoryCheckpointRef,
        _: OptionMappingKey,
        _: AttachmentProof,
    ) -> BoxFuture<'_, Result<Option<OptionPoolMapping>, OperationError>> {
        panic!("unexpected inventory lookup")
    }
    fn execute_inventory(
        &self,
        _: InventoryRequest,
        _: AttachmentProof,
    ) -> BoxFuture<'_, Result<InventoryOutcome, OperationError>> {
        panic!("unexpected inventory mutation")
    }
    fn inventory_operation(
        &self,
        _: WorkspaceBinding,
        _: InventoryCheckpointRef,
        _: OperationId,
        _: Option<CommandDigest>,
        _: AttachmentProof,
    ) -> BoxFuture<'_, Result<Option<InventoryReceipt>, OperationError>> {
        panic!("unexpected inventory lookup")
    }
    fn pool(
        &self,
        _: WorkspaceBinding,
        _: InventoryCheckpointRef,
        _: PoolId,
        _: AttachmentProof,
    ) -> BoxFuture<'_, Result<Option<PoolView>, OperationError>> {
        panic!("unexpected inventory lookup")
    }
    fn prepare_stock_rewrap(
        &self,
        _: StockRewrapRequest,
        proof: AttachmentProof,
    ) -> BoxFuture<'_, Result<StockRewrapOutcome, OperationError>> {
        assert_eq!(proof.with_secret(|bytes| *bytes), [23; 32]);
        let result = self.reply.lock().unwrap().take().unwrap();
        Box::pin(async move { Ok(result) })
    }
    fn reconcile_stock_rewrap_admission(
        &self,
        request: StockRewrapRequest,
        proof: AttachmentProof,
    ) -> BoxFuture<'_, Result<(), OperationError>> {
        assert_eq!(proof.with_secret(|bytes| *bytes), [23; 32]);
        self.repaired.lock().unwrap().push(request.rewrap_id());
        Box::pin(async { Ok(()) })
    }
}

fn source(selection: &AcceptanceSelection, recipient: PublicKey) -> StockEnvelopeRequest {
    StockEnvelopeRequest::new(
        selection.binding.clone(),
        selection.minimum,
        selection.operation,
        selection.digest,
        recipient,
        None,
    )
    .unwrap()
}

fn original() -> (AcceptanceSelection, StockEnvelopeReceipt) {
    let (selection, snapshot, peer) = installed_fixture();
    let recipient = snapshot.recipients[peer].recipient;
    let evidence = snapshot.recipients[peer].evidence.unwrap();
    let attempt = CommitAttempt::new(
        selection.binding.input().workspace_id(),
        selection.operation,
        selection.digest,
        Some(TransactionId::from_bytes([24; 32])),
    );
    let envelope = StockEnvelopeReceipt::from_committed_store(
        &source(&selection, recipient),
        attempt,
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
    (selection, envelope)
}

#[test]
fn rewrap_custody_retains_unknown_and_crossed_reports_until_original_reconciliation() {
    let (selection, original) = original();
    let attempt = original.attempt();
    let request_id = OperationId::from_bytes([27; 32]);
    let transaction = attempt.transaction_id();
    for (report, correct) in [
        (attempt, true),
        (
            CommitAttempt::new(
                WorkspaceId::from_bytes([60; 32]),
                attempt.operation_id(),
                attempt.command_digest(),
                transaction,
            ),
            false,
        ),
        (
            CommitAttempt::new(
                attempt.workspace_id(),
                OperationId::from_bytes([61; 32]),
                attempt.command_digest(),
                transaction,
            ),
            false,
        ),
        (
            CommitAttempt::new(
                attempt.workspace_id(),
                attempt.operation_id(),
                CommandDigest::from_bytes([62; 32]),
                transaction,
            ),
            false,
        ),
    ] {
        let owner = Owner::default();
        let store = Shared::new(RewrapStore {
            reply: Mutex::new(Some(StockRewrapOutcome::Unknown(report))),
            repaired: Mutex::new(Vec::new()),
        });
        let lease = Shared::new(());
        let retained = Shared::downgrade(&lease);
        let context = DeliveryContext {
            selection: selection.clone(),
            recipient: original.recipient(),
            store: store.clone(),
            proof: AttachmentProof::from_protected_input(&[23; 32]).unwrap(),
            _lease: lease,
            rewrap: None,
        };
        let pending = owner.retain_rewrap_admission(context, original, request_id);
        let observed = block_on(owner.prepare_rewrap(&pending));
        if correct {
            assert!(
                matches!(observed.unwrap(), StockRewrapOutcome::Unknown(value) if value == report)
            );
        } else {
            assert_eq!(observed.unwrap_err().code(), crate::Code::RecoveryRequired);
        }
        drop(pending);
        assert!(retained.upgrade().is_some());
        assert_eq!(owner.ensure_ready(), Err(OperationError::RecoveryRequired));
        block_on(owner.drain()).unwrap();
        assert_eq!(*store.repaired.lock().unwrap(), [request_id]);
        assert!(retained.upgrade().is_none());
        assert_eq!(owner.ensure_ready(), Ok(()));
    }
}

#[test]
fn rewrap_custody_requires_a_fresh_revision_and_keeps_known_admission_identity() {
    let (mut selection, original) = original();
    let id = OperationId::from_bytes([27; 32]);
    let checkpoint = InventoryCheckpointRef::from_host_metadata(
        selection.minimum.authority(),
        Sequence::new(2).unwrap(),
        Some(CheckpointDigest::from_bytes([28; 32])),
    )
    .unwrap();
    selection.minimum = checkpoint;
    let request = StockRewrapRequest::new(source(&selection, original.recipient()), id);
    let admitted = StockRewrapAdmission::from_store_report(
        &request,
        original,
        TransactionId::from_bytes([29; 32]),
        UnixSeconds::new(150).unwrap(),
        UnixSeconds::new(180).unwrap(),
        checkpoint,
    )
    .unwrap();
    for (reply, accepted) in [
        (StockRewrapOutcome::Claimed(Box::new(admitted)), false),
        (StockRewrapOutcome::Retained(Box::new(admitted)), true),
    ] {
        let owner = Owner::default();
        let store = Shared::new(RewrapStore {
            reply: Mutex::new(Some(reply)),
            repaired: Mutex::new(Vec::new()),
        });
        let pending = owner.retain_rewrap_admission(
            DeliveryContext {
                selection: selection.clone(),
                recipient: original.recipient(),
                store,
                proof: AttachmentProof::from_protected_input(&[23; 32]).unwrap(),
                _lease: Shared::new(()),
                rewrap: None,
            },
            original,
            id,
        );
        let observed = block_on(owner.prepare_rewrap(&pending));
        if accepted {
            assert!(
                matches!(observed.unwrap(), StockRewrapOutcome::Retained(value) if *value == admitted)
            );
            assert_eq!(owner.ensure_ready(), Ok(()));
        } else {
            assert_eq!(observed.unwrap_err().code(), crate::Code::RecoveryRequired);
            assert_eq!(owner.ensure_ready(), Err(OperationError::RecoveryRequired));
            block_on(owner.drain()).unwrap();
        }
    }
}
