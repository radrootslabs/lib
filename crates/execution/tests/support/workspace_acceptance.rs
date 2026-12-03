//! Controlled accepted-task ownership, not native consent/stock qualification.
use super::*;
use radroots_domain::{ExpectedOrder, OrderId, RecordId, TermsDigest};
use radroots_execution::session::commerce::{
    AcceptanceClaimOutcome, AcceptanceInstallationOutcome, AcceptancePlanOutcome,
    AcceptanceSelection, AcceptanceSnapshot, AcceptanceStatus, AcceptanceStore,
};
use radroots_protocol::command::{AcceptOrderInput, AllocationSelection, InstallTermsInput};
use radroots_signing::commerce::VerifiedCommerceSigningPlan;
use radroots_storage::workspace::seller_stock::{
    StockListingCheckpointRef, StockSourceCheckpointRef,
};

fn selected_store() -> Shared<Store> {
    let store = store();
    *store.model.binding.lock().unwrap() = WorkspaceBinding::from_authenticated_host(
        input(5),
        radroots_storage::workspace::WorkspaceScope::SellerStockOwner,
        ActorRef::new(key(), ActorRole::Seller, None, Some(input(5).grant_id())),
        "device",
        Sequence::new(1).unwrap(),
        UnixSeconds::new(200).unwrap(),
        UnixSeconds::new(100).unwrap(),
    )
    .unwrap();
    store
}
fn context(scope: &WorkspaceSession) -> radroots_execution::workspace::CommandContext {
    scope
        .command_context(
            operation(),
            Some(ExpectedOrder::new(
                OrderId::from_bytes([84; 32]),
                None,
                Sequence::new(0).unwrap(),
                None,
                input(5).checkpoint().clone(),
            )),
            None,
            UnixSeconds::new(150).unwrap(),
        )
        .unwrap()
}
fn source(scope: &WorkspaceSession) -> StockSourceCheckpointRef {
    StockSourceCheckpointRef::from_host_metadata(
        scope.binding().input().authority(),
        Sequence::new(2).unwrap(),
        Some(CheckpointDigest::from_bytes([22; 32])),
    )
    .unwrap()
}
fn listing(scope: &WorkspaceSession) -> StockListingCheckpointRef {
    StockListingCheckpointRef::from_host_metadata(
        scope.binding().input().authority(),
        Sequence::new(3).unwrap(),
        Some(CheckpointDigest::from_bytes([33; 32])),
    )
    .unwrap()
}
fn acceptance() -> AcceptOrderInput {
    AcceptOrderInput::new(
        RecordId::from_bytes([85; 32]),
        TermsDigest::from_bytes([86; 32]),
        AllocationSelection::automatic(),
    )
}

enum HistoryPort {
    Unreachable,
    Missing,
}
impl AcceptanceStore for HistoryPort {
    fn snapshot<'a>(
        &'a self,
        selection: AcceptanceSelection,
        proof: &'a AttachmentProof,
    ) -> HostFuture<'a, Result<Box<dyn AcceptanceSnapshot>, OperationError>> {
        match self {
            Self::Unreachable => {
                panic!("the pending admission must return before the owned continuation")
            }
            Self::Missing => {
                assert_eq!(proof.with_secret(|value| *value), [7; 32]);
                assert_eq!(selection.operation, operation());
                assert_eq!(selection.digest, digest());
                Box::pin(async { Err(OperationError::MissingHistory) })
            }
        }
    }
    fn bind<'a>(
        &'a self,
        _: AcceptanceSelection,
        _: VerifiedCommerceSigningPlan,
        _: &'a AttachmentProof,
    ) -> HostFuture<'a, Result<AcceptancePlanOutcome, OperationError>> {
        panic!("the pending admission must return before binding")
    }
    fn claim<'a>(
        &'a self,
        _: AcceptanceSelection,
        _: PublicKey,
        _: &'a AttachmentProof,
    ) -> HostFuture<'a, Result<AcceptanceClaimOutcome, OperationError>> {
        panic!("the pending admission must return before dispatch")
    }
    fn install<'a>(
        &'a self,
        _: AcceptanceSelection,
        _: &'a AttachmentProof,
    ) -> HostFuture<'a, Result<AcceptanceInstallationOutcome, OperationError>> {
        panic!("the pending admission must return before installation")
    }
}

async fn settle_unknown(
    tasks: &Tasks,
    answer: impl std::future::Future<Output = radroots_execution::ExecutionResult<AcceptanceStatus>>,
) {
    let mut answer = Box::pin(answer);
    assert!(futures::poll!(answer.as_mut()).is_pending());
    let task = tasks.queued.lock().unwrap().pop().unwrap();
    task.await;
    let error = answer.await.unwrap_err();
    assert_eq!(error.code(), Code::CommitUnknown);
    assert_eq!(
        error.context().admission(),
        radroots_execution::Admission::Unknown
    );
    assert_eq!(error.context().operation_id(), Some(operation()));
    assert_eq!(error.retry(), RetryClass::ManualReconciliation);
}

#[test]
fn commerce_entrypoints_preserve_uncertain_original_admission_without_dispatch() {
    block_on(async {
        let store = selected_store();
        let tasks = Shared::new(Tasks::default());
        let client = ClientSession::new_with_task_host(
            Host,
            core::num::NonZeroU16::new(8).unwrap(),
            tasks.clone(),
        );
        let scope = client
            .attach_workspace(store.clone(), input(5), proof())
            .await
            .unwrap();
        let foreign = WorkspaceSession::attach(store.clone(), input(5), proof())
            .await
            .unwrap();
        let executor = Shared::new(HistoryPort::Unreachable);
        let terms = || {
            InstallTermsInput::new(
                RecordId::from_bytes([87; 32]),
                RecordId::from_bytes([88; 32]),
                TermsDigest::from_bytes([89; 32]),
                AllocationSelection::automatic(),
            )
        };
        client.start().await.unwrap();
        assert_eq!(
            client
                .accept_stock_order(
                    store.clone(),
                    executor.clone(),
                    &scope,
                    context(&foreign),
                    minimum(&scope),
                    source(&scope),
                    listing(&scope),
                    acceptance(),
                )
                .await
                .unwrap_err()
                .code(),
            Code::Unauthorized
        );
        assert_eq!(
            client
                .install_stock_terms(
                    store.clone(),
                    executor.clone(),
                    &scope,
                    context(&foreign),
                    minimum(&scope),
                    source(&scope),
                    listing(&scope),
                    terms(),
                )
                .await
                .unwrap_err()
                .code(),
            Code::Unauthorized
        );
        let without_order = scope
            .command_context(operation(), None, None, UnixSeconds::new(150).unwrap())
            .unwrap();
        assert_eq!(
            client
                .install_stock_terms(
                    store.clone(),
                    executor.clone(),
                    &scope,
                    without_order,
                    minimum(&scope),
                    source(&scope),
                    listing(&scope),
                    terms(),
                )
                .await
                .unwrap_err()
                .code(),
            Code::InvalidInput
        );
        assert!(tasks.queued.lock().unwrap().is_empty());
        assert!(store.calls.lock().unwrap().is_empty());

        settle_unknown(
            &tasks,
            client.accept_stock_order(
                store.clone(),
                executor.clone(),
                &scope,
                context(&scope),
                minimum(&scope),
                source(&scope),
                listing(&scope),
                acceptance(),
            ),
        )
        .await;
        settle_unknown(
            &tasks,
            client.install_stock_terms(
                store.clone(),
                executor,
                &scope,
                context(&scope),
                minimum(&scope),
                source(&scope),
                listing(&scope),
                terms(),
            ),
        )
        .await;
        let calls = store.calls.lock().unwrap().clone();
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].0, operation());
        assert_eq!(calls[1].0, operation());
        assert_ne!(calls[0].1, calls[1].1);
        client.close().await.unwrap();
    });
}

#[test]
fn a_missing_stock_snapshot_does_not_confirm_original_admission() {
    block_on(async {
        let store = selected_store();
        let tasks = Shared::new(Tasks::default());
        let client = ClientSession::new_with_task_host(
            Host,
            core::num::NonZeroU16::new(8).unwrap(),
            tasks.clone(),
        );
        let scope = client
            .attach_workspace(store.clone(), input(5), proof())
            .await
            .unwrap();
        client.start().await.unwrap();
        let port = Shared::new(HistoryPort::Missing);
        let mut status = Box::pin(client.stock_acceptance_status(
            port.clone(),
            &scope,
            minimum(&scope),
            operation(),
            digest(),
        ));
        assert!(futures::poll!(status.as_mut()).is_pending());
        let job = tasks.queued.lock().unwrap().pop().unwrap();
        job.await;
        let status = status.await.unwrap_err();

        let mut resume = Box::pin(client.resume_stock_acceptance(
            store.clone(),
            port,
            &scope,
            minimum(&scope),
            operation(),
            digest(),
        ));
        assert!(futures::poll!(resume.as_mut()).is_pending());
        let job = tasks.queued.lock().unwrap().pop().unwrap();
        job.await;
        let resume = resume.await.unwrap_err();
        assert_eq!([status.code(), resume.code()], [Code::MissingHistory; 2]);
        assert_eq!(
            [
                status.context().operation_id(),
                resume.context().operation_id()
            ],
            [Some(operation()); 2]
        );
        assert!(store.calls.lock().unwrap().is_empty());
        client.close().await.unwrap();
        assert_eq!(
            [status.context().admission(), resume.context().admission()],
            [radroots_execution::Admission::Unknown; 2],
        );
    });
}

#[test]
fn accepted_acceptance_keeps_inputs_budget_and_permit_after_observer_loss_until_settlement() {
    block_on(async {
        let store = selected_store();
        let tasks = Shared::new(Tasks::default());
        let client = ClientSession::new_with_task_host(
            Host,
            core::num::NonZeroU16::new(8).unwrap(),
            tasks.clone(),
        );
        let scope = client
            .attach_workspace(store.clone(), input(5), proof())
            .await
            .unwrap();
        client.start().await.unwrap();
        drop(client.prepare_stock_acceptance(
            store.clone(),
            &scope,
            context(&scope),
            minimum(&scope),
            source(&scope),
            listing(&scope),
            acceptance(),
        ));
        assert!(tasks.queued.lock().unwrap().is_empty());
        let mut first = Box::pin(client.prepare_stock_acceptance(
            store.clone(),
            &scope,
            context(&scope),
            minimum(&scope),
            source(&scope),
            listing(&scope),
            acceptance(),
        ));
        let mut second = Box::pin(client.prepare_stock_acceptance(
            store.clone(),
            &scope,
            context(&scope),
            minimum(&scope),
            source(&scope),
            listing(&scope),
            acceptance(),
        ));
        assert!(futures::poll!(first.as_mut()).is_pending());
        assert!(futures::poll!(second.as_mut()).is_pending());
        assert_eq!(tasks.queued.lock().unwrap().len(), 2);
        assert!(store.calls.lock().unwrap().is_empty());
        assert_eq!(
            client
                .prepare_stock_acceptance(
                    store.clone(),
                    &scope,
                    context(&scope),
                    minimum(&scope),
                    source(&scope),
                    listing(&scope),
                    acceptance()
                )
                .await
                .unwrap_err()
                .code(),
            Code::CapabilityUnavailable
        );
        drop(first);
        drop(second);
        let mut close = Box::pin(client.close());
        assert!(futures::poll!(close.as_mut()).is_pending());
        let mut jobs = core::mem::take(&mut *tasks.queued.lock().unwrap());
        store.waiting.store(true, Ordering::SeqCst);
        assert!(futures::poll!(jobs[0].as_mut()).is_pending());
        assert!(futures::poll!(close.as_mut()).is_pending());
        store.waiting.store(false, Ordering::SeqCst);
        store.waker.wake();
        for task in jobs {
            task.await;
        }
        let calls = store.calls.lock().unwrap().clone();
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0], calls[1]);
        assert_eq!(calls[0].0, operation());
        close.await.unwrap();
    });
}

#[test]
fn host_and_foreign_context_scope_or_closed_scope_refuse_without_dispatch() {
    block_on(async {
        let store = selected_store();
        let tasks = Shared::new(Tasks::default());
        let client = ClientSession::new_with_task_host(
            Host,
            core::num::NonZeroU16::new(8).unwrap(),
            tasks.clone(),
        );
        let scope = client
            .attach_workspace(store.clone(), input(5), proof())
            .await
            .unwrap();
        let foreign = WorkspaceSession::attach(store.clone(), input(5), proof())
            .await
            .unwrap();
        client.start().await.unwrap();
        for (selected, captured) in [(&foreign, context(&foreign)), (&scope, context(&foreign))] {
            assert_eq!(
                client
                    .prepare_stock_acceptance(
                        store.clone(),
                        selected,
                        captured,
                        minimum(&scope),
                        source(&scope),
                        listing(&scope),
                        acceptance()
                    )
                    .await
                    .unwrap_err()
                    .code(),
                Code::Unauthorized
            );
        }
        tasks.refuse.store(true, Ordering::SeqCst);
        assert_eq!(
            client
                .prepare_stock_acceptance(
                    store.clone(),
                    &scope,
                    context(&scope),
                    minimum(&scope),
                    source(&scope),
                    listing(&scope),
                    acceptance()
                )
                .await
                .unwrap_err()
                .code(),
            Code::CapabilityUnavailable
        );
        tasks.refuse.store(false, Ordering::SeqCst);
        let captured = context(&scope);
        scope.close();
        assert_eq!(
            client
                .prepare_stock_acceptance(
                    store.clone(),
                    &scope,
                    captured,
                    minimum(&scope),
                    source(&scope),
                    listing(&scope),
                    acceptance()
                )
                .await
                .unwrap_err()
                .code(),
            Code::CapabilityUnavailable
        );
        client.close().await.unwrap();
        let no_host = ClientSession::new(Host, core::num::NonZeroU16::MIN);
        let scope = no_host
            .attach_workspace(store.clone(), input(5), proof())
            .await
            .unwrap();
        no_host.start().await.unwrap();
        assert_eq!(
            no_host
                .prepare_stock_acceptance(
                    store.clone(),
                    &scope,
                    context(&scope),
                    minimum(&scope),
                    source(&scope),
                    listing(&scope),
                    acceptance()
                )
                .await
                .unwrap_err()
                .code(),
            Code::CapabilityUnavailable
        );
        no_host.close().await.unwrap();
        assert!(store.calls.lock().unwrap().is_empty());
        assert!(tasks.queued.lock().unwrap().is_empty());
    });
}

#[test]
fn lost_accepted_acceptance_task_preserves_original_identity_and_unknown_admission() {
    block_on(async {
        let store = selected_store();
        let tasks = Shared::new(Tasks::default());
        let client =
            ClientSession::new_with_task_host(Host, core::num::NonZeroU16::MIN, tasks.clone());
        let scope = client
            .attach_workspace(store.clone(), input(5), proof())
            .await
            .unwrap();
        client.start().await.unwrap();
        let mut observed = Box::pin(client.prepare_stock_acceptance(
            store.clone(),
            &scope,
            context(&scope),
            minimum(&scope),
            source(&scope),
            listing(&scope),
            acceptance(),
        ));
        assert!(futures::poll!(observed.as_mut()).is_pending());
        // Deliberately nonconforming host: silence cannot prove no T0 commit.
        drop(tasks.queued.lock().unwrap().pop().unwrap());
        let error = observed.await.unwrap_err();
        assert_eq!(error.code(), Code::CommitUnknown);
        assert_eq!(
            error.context().admission(),
            radroots_execution::Admission::Unknown
        );
        assert_eq!(error.context().operation_id(), Some(operation()));
        assert_eq!(error.retry(), RetryClass::ManualReconciliation);
        assert!(store.calls.lock().unwrap().is_empty());
        client.close().await.unwrap();
    });
}
