//! Controlled public runtime coordination before any new signing or dispatch.
use super::{rewrap_owner::RewrapStore, runtime_io::FixedRoute, *};
use crate::session::{HostFuture, stock_evidence::Owner};
use futures::executor::block_on;
use radroots_signing::{
    SignReceipt, SignRequest, Signer, SignerStatus,
    commerce::VerifiedCommerceSigningPlan,
    provider::{
        ParticipantProvider, PrivateCiphertext, PrivateCryptoCapability, ProviderCall,
        ProviderError, ProviderState, SignerCallbacks, SignerHandle,
    },
    recovery::ReplayCapability,
};
use radroots_transport::{TargetSet, target::Target};
use std::{collections::VecDeque, sync::Mutex};

#[cfg(test)]
struct RetainedStore {
    views: Mutex<VecDeque<Snapshot>>,
    installation: Mutex<Option<AcceptanceInstallationOutcome>>,
    installed: Mutex<Vec<OperationId>>,
}

#[cfg(test)]
struct ObservationOnlySigner(ProviderState);

#[cfg(test)]
impl Signer for ObservationOnlySigner {
    fn status(&self) -> HostFuture<'_, Result<SignerStatus, radroots_signing::Error>> {
        panic!("these tests cannot use legacy observation")
    }
    fn sign(&self, _: SignRequest) -> HostFuture<'_, Result<SignReceipt, radroots_signing::Error>> {
        panic!("these tests cannot request a signature")
    }
}

#[cfg(test)]
impl ParticipantProvider for ObservationOnlySigner {
    fn provider_state(&self) -> HostFuture<'_, Result<ProviderState, ProviderError>> {
        Box::pin(async { Ok(self.0) })
    }
    fn encrypt_private(
        &self,
        _: ProviderCall,
        _: PublicKey,
        _: PrivateText,
    ) -> HostFuture<'_, Result<PrivateCiphertext, ProviderError>> {
        panic!("the original history cannot qualify a new signing plan in these cases")
    }
    fn decrypt_private(
        &self,
        _: ProviderCall,
        _: PublicKey,
        _: PrivateCiphertext,
    ) -> HostFuture<'_, Result<PrivateText, ProviderError>> {
        panic!("these tests cannot decrypt a carrier")
    }
}

#[cfg(test)]
impl SignerCallbacks for ObservationOnlySigner {
    fn quiesce(&self) -> HostFuture<'_, Result<(), ProviderError>> {
        Box::pin(async { Ok(()) })
    }
    fn close(&self) -> HostFuture<'_, Result<(), ProviderError>> {
        Box::pin(async { Ok(()) })
    }
}

#[cfg(test)]
fn signer(participant: PublicKey) -> SignerSession {
    let provider = Shared::new(ObservationOnlySigner(ProviderState::new(
        participant,
        PrivateCryptoCapability::Nip44V2,
        PrivateCryptoCapability::Nip44V2,
        ReplayCapability::NonReplayable,
    )));
    SignerSession::new(SignerHandle::new(provider.clone(), provider))
}

#[cfg(test)]
impl AcceptanceStore for RetainedStore {
    fn snapshot<'a>(
        &'a self,
        selection: AcceptanceSelection,
        proof: &'a AttachmentProof,
    ) -> HostFuture<'a, Result<Box<dyn AcceptanceSnapshot>, OperationError>> {
        assert_eq!(proof.with_secret(|value| *value), [24; 32]);
        let Some(view) = self.views.lock().unwrap().pop_front() else {
            return Box::pin(async { Err(OperationError::MissingHistory) });
        };
        assert_eq!(view.original.attempt().operation_id(), selection.operation);
        Box::pin(async move { Ok(Box::new(view) as Box<dyn AcceptanceSnapshot>) })
    }
    fn bind<'a>(
        &'a self,
        _: AcceptanceSelection,
        _: VerifiedCommerceSigningPlan,
        _: &'a AttachmentProof,
    ) -> HostFuture<'a, Result<AcceptancePlanOutcome, OperationError>> {
        panic!("an acceptance without a signer cannot bind a new plan")
    }
    fn claim<'a>(
        &'a self,
        _: AcceptanceSelection,
        _: PublicKey,
        _: &'a AttachmentProof,
    ) -> HostFuture<'a, Result<AcceptanceClaimOutcome, OperationError>> {
        panic!("an acceptance without a signer cannot claim issuance")
    }
    fn install<'a>(
        &'a self,
        selection: AcceptanceSelection,
        proof: &'a AttachmentProof,
    ) -> HostFuture<'a, Result<AcceptanceInstallationOutcome, OperationError>> {
        assert_eq!(proof.with_secret(|value| *value), [24; 32]);
        self.installed.lock().unwrap().push(selection.operation);
        let report = self.installation.lock().unwrap().take().unwrap();
        Box::pin(async move { Ok(report) })
    }
}

#[cfg(test)]
fn run(
    selection: AcceptanceSelection,
    store: Shared<RetainedStore>,
    online: bool,
    mode: RunMode,
) -> crate::ExecutionResult<AcceptanceStatus> {
    let runtime = runtime(&selection, online, None);
    block_on(runtime.run_acceptance(
        store,
        Shared::new(RewrapStore::default()),
        selection,
        &AttachmentProof::from_protected_input(&[24; 32]).unwrap(),
        resources(None),
        mode,
    ))
}

#[cfg(test)]
fn runtime(
    selection: &AcceptanceSelection,
    online: bool,
    now: Option<UnixSeconds>,
) -> CommandRuntime {
    CommandRuntime::new(Shared::new(FixedRoute {
        online,
        now,
        recipient: selection.binding.input().participant(),
        allowed: TargetSet::new(vec![Target::nostr_relay("wss://test.example").unwrap()]).unwrap(),
    }))
}

#[cfg(test)]
fn resources(signer: Option<SignerSession>) -> SigningResources {
    SigningResources {
        signer,
        lease: Shared::new(()),
        stock_captures: Shared::new(Owner::default()),
    }
}

#[cfg(test)]
#[test]
fn offline_acceptance_only_observes_installation_for_an_exact_confirmed_peer_receipt() {
    let (_, view, _) = installed_fixture();
    let installed = view.installation.unwrap();
    let attempt = installed.attempt;
    for (installation, exact) in [
        (
            AcceptanceInstallationOutcome::Installed(Box::new(installed)),
            true,
        ),
        (
            AcceptanceInstallationOutcome::Installed(Box::new(InstalledAcceptance {
                attempt: CommitAttempt::new(
                    attempt.workspace_id(),
                    OperationId::from_bytes([65; 32]),
                    attempt.command_digest(),
                    attempt.transaction_id(),
                ),
                ..installed
            })),
            false,
        ),
        (
            AcceptanceInstallationOutcome::Installed(Box::new(InstalledAcceptance {
                attempt: CommitAttempt::new(
                    attempt.workspace_id(),
                    attempt.operation_id(),
                    attempt.command_digest(),
                    None,
                ),
                ..installed
            })),
            false,
        ),
    ] {
        let (selection, mut pending, _) = installed_fixture();
        pending.installation = None;
        let mut views = VecDeque::from([pending]);
        if exact {
            views.push_back(installed_fixture().1);
        }
        let store = Shared::new(RetainedStore {
            views: Mutex::new(views),
            installation: Mutex::new(Some(installation)),
            installed: Mutex::new(vec![]),
        });
        let operation = selection.operation;
        let result = run(selection, store.clone(), false, RunMode::Command);
        if exact {
            assert_eq!(result.unwrap().installation(), Some(installed));
        } else {
            let error = result.unwrap_err();
            assert_eq!(error.code(), crate::Code::RecoveryRequired);
            assert_eq!(error.context().operation_id(), Some(operation));
            assert_eq!(error.context().admission(), crate::Admission::Confirmed);
        }
        assert!(store.views.lock().unwrap().is_empty());
        assert_eq!(*store.installed.lock().unwrap(), [operation]);
    }
}

#[cfg(test)]
#[test]
fn acceptance_without_a_signer_stops_at_unbound_or_newly_aborted_history() {
    for aborted_after_read in [false, true] {
        let (selection, mut initial) = fixture();
        if !aborted_after_read {
            initial.plan = None;
            for recipient in &mut initial.recipients {
                recipient.claim = None;
            }
        }
        let mut views = VecDeque::from([initial]);
        if aborted_after_read {
            let (_, mut aborted) = fixture();
            aborted.aborted = true;
            for recipient in &mut aborted.recipients {
                recipient.claim = None;
            }
            views.push_back(aborted);
        }
        let store = Shared::new(RetainedStore {
            views: Mutex::new(views),
            installation: Mutex::new(None),
            installed: Mutex::new(vec![]),
        });
        let status = run(selection, store.clone(), true, RunMode::Command).unwrap();
        assert_eq!(status.aborted(), aborted_after_read);
        assert!(status.installation().is_none());
        assert!(store.views.lock().unwrap().is_empty());
        assert!(store.installed.lock().unwrap().is_empty());
    }
}

#[cfg(test)]
#[test]
fn newly_observed_peer_does_not_advance_past_an_uncertain_installation() {
    let (selection, initial) = fixture();
    let (_, mut current, _) = installed_fixture();
    let (_, mut captured, _) = installed_fixture();
    let report = current.installation.take().unwrap().attempt;
    captured.installation = None;
    let store = Shared::new(RetainedStore {
        views: Mutex::new(VecDeque::from([initial, current, captured])),
        installation: Mutex::new(Some(AcceptanceInstallationOutcome::Unknown(report))),
        installed: Mutex::new(vec![]),
    });
    let operation = selection.operation;
    let error = run(selection, store.clone(), true, RunMode::Command).unwrap_err();
    assert_eq!(error.code(), crate::Code::RecoveryRequired);
    assert_eq!(error.context().operation_id(), Some(operation));
    assert!(store.views.lock().unwrap().is_empty());
    assert_eq!(*store.installed.lock().unwrap(), [operation]);
}

#[cfg(test)]
#[test]
fn runtime_reports_unknown_admission_until_resume_authenticates_its_first_snapshot() {
    let (selection, _) = fixture();
    let operation = selection.operation;
    let store = Shared::new(RetainedStore {
        views: Mutex::new(VecDeque::new()),
        installation: Mutex::new(None),
        installed: Mutex::new(vec![]),
    });
    let error = run(selection, store.clone(), true, RunMode::Resume).unwrap_err();
    assert_eq!(error.code(), crate::Code::MissingHistory);
    assert_eq!(error.context().operation_id(), Some(operation));
    assert_eq!(error.context().admission(), crate::Admission::Unknown);
    assert!(store.installed.lock().unwrap().is_empty());

    let (selection, mut observed, _) = installed_fixture();
    let original = observed.installation.take().unwrap().attempt;
    let store = Shared::new(RetainedStore {
        views: Mutex::new(VecDeque::from([observed])),
        installation: Mutex::new(Some(AcceptanceInstallationOutcome::Unknown(original))),
        installed: Mutex::new(vec![]),
    });
    let error = run(selection, store.clone(), true, RunMode::Resume).unwrap_err();
    assert_eq!(error.code(), crate::Code::RecoveryRequired);
    assert_eq!(error.context().operation_id(), Some(operation));
    assert_eq!(error.context().admission(), crate::Admission::Confirmed);
    assert_eq!(*store.installed.lock().unwrap(), [operation]);
}

#[cfg(test)]
#[test]
fn unbound_stock_plan_requires_a_live_window_and_the_original_signer() {
    let (_, recorded) = fixture();
    let created = recorded.original.prepared_at();
    let deadline = recorded.original.first_issue_deadline();
    let other = recorded
        .recipients
        .iter()
        .find(|entry| entry.recipient != recorded.original.rumor().author())
        .unwrap()
        .recipient;
    for (time, expected) in [
        (
            UnixSeconds::new(created.get() - 1).unwrap(),
            crate::Code::DeadlineExceeded,
        ),
        (deadline, crate::Code::DeadlineExceeded),
        (created, crate::Code::Unauthorized),
    ] {
        let (selection, mut initial) = fixture();
        initial.plan = None;
        for recipient in &mut initial.recipients {
            recipient.claim = None;
        }
        let store = Shared::new(RetainedStore {
            views: Mutex::new(VecDeque::from([initial])),
            installation: Mutex::new(None),
            installed: Mutex::new(vec![]),
        });
        let runtime = runtime(&selection, true, Some(time));
        let signer = signer(other);
        let operation = selection.operation;
        let failed = block_on(runtime.run_acceptance(
            store.clone(),
            Shared::new(RewrapStore::default()),
            selection,
            &AttachmentProof::from_protected_input(&[24; 32]).unwrap(),
            resources(Some(signer.clone())),
            RunMode::Resume,
        ))
        .unwrap_err();
        assert_eq!(failed.code(), expected);
        assert_eq!(failed.context().operation_id(), Some(operation));
        assert_eq!(failed.context().admission(), crate::Admission::Confirmed);
        assert_eq!(signer.observed().is_some(), time == created);
        assert!(store.views.lock().unwrap().is_empty());
        assert!(store.installed.lock().unwrap().is_empty());
        block_on(signer.close()).unwrap();
    }
}

#[cfg(test)]
#[test]
fn recorded_claim_or_expired_first_issue_keeps_both_recipients_unchanged() {
    for already_claimed in [false, true] {
        let (selection, recorded) = fixture();
        let deadline = recorded.original.first_issue_deadline();
        let author = recorded.original.rumor().author();
        let snapshots = (0..4)
            .map(|_| {
                let (_, mut observed) = fixture();
                if !already_claimed {
                    for recipient in &mut observed.recipients {
                        recipient.claim = None;
                    }
                }
                observed
            })
            .collect();
        let store = Shared::new(RetainedStore {
            views: Mutex::new(snapshots),
            installation: Mutex::new(None),
            installed: Mutex::new(vec![]),
        });
        let runtime = runtime(&selection, true, Some(deadline));
        let signer = signer(author);
        let result = block_on(runtime.run_acceptance(
            store.clone(),
            Shared::new(RewrapStore::default()),
            selection,
            &AttachmentProof::from_protected_input(&[24; 32]).unwrap(),
            resources(Some(signer.clone())),
            RunMode::Command,
        ))
        .unwrap();
        assert!(result.plan_bound());
        assert!(
            result.recipients().iter().all(|entry| {
                entry.claim.is_some() == already_claimed && entry.evidence.is_none()
            })
        );
        assert!(store.views.lock().unwrap().is_empty());
        assert!(store.installed.lock().unwrap().is_empty());
        assert!(signer.observed().is_none());
        block_on(signer.close()).unwrap();
    }
}

#[cfg(test)]
#[test]
fn rewrap_with_io_disabled_never_reads_or_allocates_an_admission() {
    let (selection, snapshot) = fixture();
    let recipient = snapshot.original.rumor().recipients()[0];
    let store = Shared::new(RetainedStore {
        views: Mutex::new(VecDeque::from([snapshot])),
        installation: Mutex::new(None),
        installed: Mutex::new(vec![]),
    });
    let runtime = runtime(&selection, false, None);
    let error = block_on(runtime.run_stock_rewrap(
        store.clone(),
        Shared::new(RewrapStore::default()),
        selection,
        &AttachmentProof::from_protected_input(&[24; 32]).unwrap(),
        resources(None),
        recipient,
        OperationId::from_bytes([25; 32]),
        RunMode::Command,
    ))
    .unwrap_err();
    assert_eq!(error.code(), crate::Code::CapabilityUnavailable);
    assert_eq!(store.views.lock().unwrap().len(), 1);
    assert!(store.installed.lock().unwrap().is_empty());
}
