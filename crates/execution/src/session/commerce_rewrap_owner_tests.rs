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
        StockRewrapOutcome, StockRewrapRequest, StockRewrapState,
    },
    workspace::{WorkspaceError, WorkspaceStore},
};
use std::sync::Mutex;

#[cfg(test)]
#[derive(Default)]
pub(super) struct RewrapStore {
    reply: Mutex<Option<StockRewrapOutcome>>,
    repaired: Mutex<Vec<OperationId>>,
    state: Option<StockRewrapState>,
    delivery: Option<StockDeliverySummary>,
    observed_envelopes: Mutex<Vec<EnvelopeEventId>>,
}

#[cfg(test)]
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

#[cfg(test)]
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
    fn stock_rewrap_attempt(
        &self,
        _: StockRewrapRequest,
        proof: AttachmentProof,
    ) -> BoxFuture<'_, Result<Option<StockRewrapState>, OperationError>> {
        assert_eq!(proof.with_secret(|bytes| *bytes), [23; 32]);
        let state = self.state;
        Box::pin(async move { Ok(state) })
    }
    fn stock_delivery_summary(
        &self,
        request: StockEnvelopeRequest,
        proof: AttachmentProof,
    ) -> BoxFuture<'_, Result<StockDeliverySummary, OperationError>> {
        assert_eq!(proof.with_secret(|bytes| *bytes), [23; 32]);
        self.observed_envelopes
            .lock()
            .unwrap()
            .push(request.envelope_event_id().unwrap());
        let summary = self.delivery.clone().unwrap();
        Box::pin(async move { Ok(summary) })
    }
}

#[cfg(test)]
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

#[cfg(test)]
fn original() -> (AcceptanceSelection, StockEnvelopeReceipt) {
    let (selection, _, _, envelope) = installed_delivery_fixture();
    (selection, envelope)
}

#[cfg(test)]
fn next_checkpoint(selection: &AcceptanceSelection, revision: u64) -> InventoryCheckpointRef {
    InventoryCheckpointRef::from_host_metadata(
        selection.minimum.authority(),
        Sequence::new(revision).unwrap(),
        Some(CheckpointDigest::from_bytes([28; 32])),
    )
    .unwrap()
}

#[cfg(test)]
fn report_for(
    selected: &AcceptanceSelection,
    original: StockEnvelopeReceipt,
    recipient: PublicKey,
    event: EnvelopeEventId,
) -> StockEnvelopeReceipt {
    let workspace = selected.binding.input().workspace_id();
    let evidence = original.evidence();
    let evidence = StockEvidenceReceipt::from_committed_store(
        CommitAttempt::new(
            workspace,
            selected.operation,
            selected.digest,
            evidence.attempt().transaction_id(),
        ),
        evidence.signing_attempt_id(),
        recipient,
        *evidence.digest(),
        evidence.observed_at_unix_ms(),
    )
    .unwrap();
    StockEnvelopeReceipt::from_committed_store(
        &source(selected, recipient),
        CommitAttempt::new(
            workspace,
            selected.operation,
            selected.digest,
            original.attempt().transaction_id(),
        ),
        evidence,
        original.installation_transaction_id(),
        event,
        *original.digest(),
        selected.minimum,
    )
    .unwrap()
}

#[cfg(test)]
fn alternate_authority(selection: &AcceptanceSelection) -> AcceptanceSelection {
    let authority = AuthorityRef::new(
        ExecutorId::from_bytes([72; 32]),
        Generation::new(1).unwrap(),
    );
    let input = selection.binding.input();
    let mut changed = selection.clone();
    changed.binding = binding_for_authority(input.workspace_id(), input.participant(), authority);
    changed.minimum = InventoryCheckpointRef::from_host_metadata(
        authority,
        selection.minimum.revision(),
        selection.minimum.head(),
    )
    .unwrap();
    changed
}

#[cfg(test)]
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
            ..RewrapStore::default()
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

#[cfg(test)]
#[test]
fn rewrap_custody_requires_a_fresh_revision_and_keeps_known_admission_identity() {
    let (mut selection, original) = original();
    let id = OperationId::from_bytes([27; 32]);
    let checkpoint = next_checkpoint(&selection, 2);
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
            ..RewrapStore::default()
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

#[cfg(test)]
#[test]
fn stock_rewrap_status_observes_only_requested_admission_and_selected_envelope() {
    let (selection, original) = original();
    let id = OperationId::from_bytes([27; 32]);
    let peer = original.recipient();
    let request = source(&selection, peer);
    let admitted = StockRewrapAdmission::from_store_report(
        &StockRewrapRequest::new(source(&selection, peer), id),
        original,
        TransactionId::from_bytes([29; 32]),
        UnixSeconds::new(150).unwrap(),
        UnixSeconds::new(180).unwrap(),
        next_checkpoint(&selection, 2),
    )
    .unwrap();
    let checkpoint = next_checkpoint(&selection, 3);
    let event = EnvelopeEventId::from_bytes([30; 32]);
    let outer = StockEnvelopeReceipt::from_committed_store(
        &request,
        CommitAttempt::new(
            selection.binding.input().workspace_id(),
            selection.operation,
            selection.digest,
            Some(TransactionId::from_bytes([31; 32])),
        ),
        original.evidence(),
        original.installation_transaction_id(),
        event,
        [32; 32],
        checkpoint,
    )
    .unwrap()
    .with_rewrap_admission(&admitted)
    .unwrap();
    let proof = AttachmentProof::from_protected_input(&[23; 32]).unwrap();
    for state in [
        None,
        Some(StockRewrapState::from_store_report(admitted, None).unwrap()),
    ] {
        let store: Shared<dyn InventoryStore> = Shared::new(RewrapStore {
            state,
            ..RewrapStore::default()
        });
        let observed = block_on(rewrap_status(&store, &selection, peer, id, &proof)).unwrap();
        assert_eq!(observed.state(), state);
        assert!(observed.delivery().is_none());
    }

    let state = StockRewrapState::from_store_report(admitted, Some(outer)).unwrap();
    for selected_outer in [original, outer] {
        let store = Shared::new(RewrapStore {
            state: Some(state),
            delivery: Some(
                StockDeliverySummary::from_store_report(
                    &request,
                    Some(selected_outer),
                    None,
                    0,
                    vec![],
                    checkpoint,
                )
                .unwrap(),
            ),
            ..RewrapStore::default()
        });
        let port: Shared<dyn InventoryStore> = store.clone();
        let mut different = selection.clone();
        different.digest = CommandDigest::from_bytes([63; 32]);
        let foreign = alternate_authority(&selection);
        for (selected, recipient, rewrap_id) in [
            (&selection, peer, OperationId::from_bytes([64; 32])),
            (&different, peer, id),
            (&selection, selection.binding.input().participant(), id),
            (&foreign, peer, id),
        ] {
            assert!(matches!(
                block_on(rewrap_status(&port, selected, recipient, rewrap_id, &proof)),
                Err(OperationError::RecoveryRequired)
            ));
        }
        assert!(store.observed_envelopes.lock().unwrap().is_empty());
        let observed = block_on(rewrap_status(&port, &selection, peer, id, &proof));
        assert_eq!(*store.observed_envelopes.lock().unwrap(), [event]);
        if selected_outer == outer {
            let observed = observed.unwrap();
            assert_eq!(observed.state(), Some(state));
            assert_eq!(observed.delivery().unwrap().source(), Some(outer));
        } else {
            assert!(matches!(observed, Err(OperationError::RecoveryRequired)));
        }
    }
}

#[cfg(test)]
#[test]
fn obtained_envelope_confirmation_binds_original_coordinates_and_exact_carrier() {
    let (selection, original) = original();
    let recipient = original.recipient();
    let context = DeliveryContext {
        selection: selection.clone(),
        recipient,
        store: Shared::new(RewrapStore::default()),
        proof: AttachmentProof::from_protected_input(&[23; 32]).unwrap(),
        _lease: Shared::new(()),
        rewrap: None,
    };
    let event = original.event_id();
    let digest = original.digest();
    assert_eq!(
        context.require_envelope_receipt(&original, event, digest),
        Ok(())
    );
    let make = |selected: &AcceptanceSelection, who| report_for(selected, original, who, event);
    for receipt in [
        make(
            &AcceptanceSelection {
                binding: binding(
                    WorkspaceId::from_bytes([66; 32]),
                    selection.binding.input().participant(),
                ),
                ..selection.clone()
            },
            recipient,
        ),
        make(
            &AcceptanceSelection {
                operation: OperationId::from_bytes([67; 32]),
                ..selection.clone()
            },
            recipient,
        ),
        make(
            &AcceptanceSelection {
                digest: CommandDigest::from_bytes([68; 32]),
                ..selection.clone()
            },
            recipient,
        ),
        make(&selection, selection.binding.input().participant()),
        make(&alternate_authority(&selection), recipient),
    ] {
        assert_eq!(
            context.require_envelope_receipt(&receipt, event, digest),
            Err(OperationError::RecoveryRequired)
        );
    }
    assert_eq!(
        context.require_envelope_receipt(&original, EnvelopeEventId::from_bytes([69; 32]), digest),
        Err(OperationError::RecoveryRequired)
    );
    assert_eq!(
        context.require_envelope_receipt(&original, event, &[70; 32]),
        Err(OperationError::RecoveryRequired)
    );
    let mut rewrap = context;
    rewrap.rewrap = Some(
        StockRewrapAdmission::from_store_report(
            &StockRewrapRequest::new(
                source(&selection, recipient),
                OperationId::from_bytes([27; 32]),
            ),
            original,
            TransactionId::from_bytes([29; 32]),
            UnixSeconds::new(150).unwrap(),
            UnixSeconds::new(180).unwrap(),
            next_checkpoint(&selection, 2),
        )
        .unwrap(),
    );
    assert_eq!(
        rewrap.require_envelope_receipt(&original, event, digest),
        Err(OperationError::RecoveryRequired)
    );
}

#[cfg(test)]
#[test]
fn rewrap_custody_requires_matching_request_original_and_authority_before_releasing_the_lease() {
    let (selection, original) = original();
    let id = OperationId::from_bytes([27; 32]);
    let recipient = original.recipient();
    let alternate = alternate_authority(&selection);
    let crossed_authority = report_for(&alternate, original, recipient, original.event_id());
    let crossed_original = report_for(
        &selection,
        original,
        recipient,
        EnvelopeEventId::from_bytes([73; 32]),
    );
    for (source_selection, chosen, reported, reported_id, matches) in [
        (&selection, original, original, id, true),
        (
            &selection,
            original,
            original,
            OperationId::from_bytes([74; 32]),
            false,
        ),
        (&selection, original, crossed_original, id, false),
        (&alternate, crossed_authority, crossed_authority, id, false),
    ] {
        let reported = StockRewrapAdmission::from_store_report(
            &StockRewrapRequest::new(source(source_selection, recipient), reported_id),
            reported,
            TransactionId::from_bytes([75; 32]),
            UnixSeconds::new(150).unwrap(),
            UnixSeconds::new(180).unwrap(),
            next_checkpoint(source_selection, 2),
        )
        .unwrap();
        let owner = Owner::default();
        let store = Shared::new(RewrapStore {
            reply: Mutex::new(Some(StockRewrapOutcome::Claimed(Box::new(reported)))),
            ..RewrapStore::default()
        });
        let lease = Shared::new(());
        let weak = Shared::downgrade(&lease);
        let pending = owner.retain_rewrap_admission(
            DeliveryContext {
                selection: selection.clone(),
                recipient,
                store: store.clone(),
                proof: AttachmentProof::from_protected_input(&[23; 32]).unwrap(),
                _lease: lease,
                rewrap: None,
            },
            chosen,
            id,
        );
        let received = block_on(owner.prepare_rewrap(&pending));
        drop(pending);
        if matches {
            assert!(
                matches!(received.unwrap(), StockRewrapOutcome::Claimed(value) if *value == reported)
            );
            assert_eq!(owner.ensure_ready(), Ok(()));
            assert!(weak.upgrade().is_none());
        } else {
            assert_eq!(received.unwrap_err().code(), crate::Code::RecoveryRequired);
            assert_eq!(owner.ensure_ready(), Err(OperationError::RecoveryRequired));
            assert!(weak.upgrade().is_some());
            block_on(owner.drain()).unwrap();
            assert_eq!(*store.repaired.lock().unwrap(), [id]);
            assert!(weak.upgrade().is_none());
        }
    }
}
