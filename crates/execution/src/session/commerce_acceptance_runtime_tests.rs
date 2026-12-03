//! Controlled public runtime coordination before any new signing or dispatch.
use super::{rewrap_owner::RewrapStore, runtime_io::FixedRoute, *};
use crate::session::{HostFuture, stock_evidence::Owner};
use futures::executor::block_on;
use radroots_signing::commerce::VerifiedCommerceSigningPlan;
use radroots_transport::{TargetSet, target::Target};
use std::{collections::VecDeque, sync::Mutex};

#[cfg(test)]
struct RetainedStore {
    views: Mutex<VecDeque<Snapshot>>,
    installation: Mutex<Option<AcceptanceInstallationOutcome>>,
    installed: Mutex<Vec<OperationId>>,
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
    let runtime = CommandRuntime::new(Shared::new(FixedRoute {
        online,
        recipient: selection.binding.input().participant(),
        allowed: TargetSet::new(vec![Target::nostr_relay("wss://test.example").unwrap()]).unwrap(),
    }));
    let resources = SigningResources {
        signer: None,
        lease: Shared::new(()),
        stock_captures: Shared::new(Owner::default()),
    };
    block_on(runtime.run_acceptance(
        store,
        Shared::new(RewrapStore::default()),
        selection,
        &AttachmentProof::from_protected_input(&[24; 32]).unwrap(),
        resources,
        mode,
    ))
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
