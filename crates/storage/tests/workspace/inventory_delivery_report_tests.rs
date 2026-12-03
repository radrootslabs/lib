//! Refusals for retained delivery and rewrap report relationships.
use super::*;
use std::num::NonZeroU64;

fn checkpoint_for(authority: AuthorityRef, revision: u64) -> InventoryCheckpointRef {
    InventoryCheckpointRef::from_host_metadata(
        authority,
        Sequence::new(revision).unwrap(),
        (revision != 0).then_some(CheckpointDigest::from_bytes([13; 32])),
    )
    .unwrap()
}

fn foreign_authority() -> AuthorityRef {
    AuthorityRef::new(
        ExecutorId::from_bytes([99; 32]),
        Generation::new(1).unwrap(),
    )
}

fn selector(
    workspace: u8,
    authority: AuthorityRef,
    operation: u8,
    digest: u8,
    recipient: PublicKey,
    minimum: u64,
) -> StockEnvelopeRequest {
    let base = input();
    let attachment = AttachmentInput::new(
        WorkspaceId::from_bytes([workspace; 32]),
        authority,
        base.participant(),
        base.endpoint(),
        base.endpoint_identity(),
        base.grant_id(),
        base.checkpoint().clone(),
        base.route_digest(),
    )
    .unwrap();
    let binding = WorkspaceBinding::from_authenticated_host(
        attachment,
        WorkspaceScope::SellerStockOwner,
        ActorRef::new(key(), ActorRole::Seller, None, Some(base.grant_id())),
        "synthetic",
        Sequence::new(1).unwrap(),
        UnixSeconds::new(200).unwrap(),
        UnixSeconds::new(100).unwrap(),
    )
    .unwrap();
    StockEnvelopeRequest::new(
        binding,
        checkpoint_for(authority, minimum),
        OperationId::from_bytes([operation; 32]),
        CommandDigest::from_bytes([digest; 32]),
        recipient,
        None,
    )
    .unwrap()
}

fn differing_selectors() -> [(&'static str, StockEnvelopeRequest); 4] {
    let authority = input().authority();
    let other_recipient =
        PublicKey::from_hex("c6047f9441ed7d6d3045406e95c07cd85c778e4b8cef3ca7abac09b95c709ee5")
            .unwrap();
    [
        ("workspace", selector(2, authority, 7, 8, key(), 0)),
        ("operation", selector(1, authority, 3, 8, key(), 0)),
        ("digest", selector(1, authority, 7, 4, key(), 0)),
        (
            "recipient",
            selector(1, authority, 7, 8, other_recipient, 0),
        ),
    ]
}

fn receipt_for(selector: &StockEnvelopeRequest, revision: u64, id: u8) -> StockEnvelopeReceipt {
    let original = CommitAttempt::new(
        selector.binding().input().workspace_id(),
        selector.operation_id(),
        selector.command_digest(),
        Some(TransactionId::from_bytes([11; 32])),
    );
    StockEnvelopeReceipt::from_committed_store(
        selector,
        original,
        evidence(original, selector.recipient()),
        TransactionId::from_bytes([12; 32]),
        EnvelopeEventId::from_bytes([id; 32]),
        [15; 32],
        checkpoint_for(selector.binding().input().authority(), revision),
    )
    .unwrap()
}

#[test]
fn delivery_progress_requires_consistent_observation_and_bounded_time() {
    let (_, _, intent) = fixture();
    let fingerprint = intent.targets().targets()[0].fingerprint();
    let valid_time = NonZeroU64::new(253_402_300_799_999);
    let disconnected = Some(DeliveryObservationKind::Disconnected);
    let accepted = Some(DeliveryObservationKind::Accepted);
    for (attempts, sticky_acceptance, last, observed_at) in [
        (0, false, disconnected, None),
        (1, true, None, None),
        (1, false, accepted, None),
        (1, false, disconnected, NonZeroU64::new(253_402_300_800_000)),
    ] {
        assert_eq!(
            StockDeliveryTargetProgress::from_store_report(
                fingerprint.clone(),
                attempts,
                sticky_acceptance,
                last,
                observed_at,
            )
            .err(),
            Some(OperationError::RecoveryRequired)
        );
    }
    let progress = StockDeliveryTargetProgress::from_store_report(
        fingerprint.clone(),
        12,
        true,
        disconnected,
        valid_time,
    )
    .unwrap();
    assert!(progress.accepted());
    assert_eq!(progress.potential_attempts(), 12);
    assert_eq!(progress.last_observation_kind(), disconnected);
    assert_eq!(progress.last_observed_at_unix_ms(), valid_time);
}

#[test]
fn delivery_reports_reject_foreign_sources_and_stale_checkpoints() {
    let (request, source, intent) = fixture();
    let summary = |request: &StockEnvelopeRequest, source, checkpoint| {
        StockDeliverySummary::from_store_report(request, Some(source), None, 0, vec![], checkpoint)
            .err()
    };
    for (axis, wrong) in differing_selectors() {
        assert_eq!(
            summary(&wrong, source, checkpoint(3)),
            Some(OperationError::RecoveryRequired),
            "{axis}"
        );
    }
    let foreign = selector(1, foreign_authority(), 7, 8, key(), 0);
    for (request, original, report_checkpoint) in [
        (&request, source, checkpoint_for(foreign_authority(), 3)),
        (&request, source, checkpoint(0)),
        (&request, receipt_for(&foreign, 1, 14), checkpoint(3)),
        (&request, receipt_for(&request, 4, 14), checkpoint(3)),
    ] {
        assert_eq!(
            summary(request, original, report_checkpoint),
            Some(OperationError::RecoveryRequired)
        );
    }
    let selected = request.with_envelope(EnvelopeEventId::from_bytes([80; 32]));
    assert_eq!(
        summary(&selected, source, checkpoint(3)),
        Some(OperationError::RecoveryRequired)
    );
    let target = StockDeliveryTargetProgress::from_store_report(
        intent.targets().targets()[0].fingerprint().clone(),
        0,
        false,
        None,
        None,
    )
    .unwrap();
    assert_eq!(
        StockDeliverySummary::from_store_report(
            &selected,
            Some(receipt_for(&selected, 1, 80)),
            None,
            0,
            vec![target; 17],
            checkpoint(3),
        )
        .err(),
        Some(OperationError::RecoveryRequired)
    );
}

#[test]
fn delivery_policy_source_must_match_the_original_evidence_and_checkpoint() {
    let (request, source, intent) = fixture();
    let other_evidence = StockEvidenceReceipt::from_committed_store(
        source.attempt(),
        SigningAttemptId::from_bytes([99; 32]),
        request.recipient(),
        [11; 32],
        None,
    )
    .unwrap();
    let replace = |obtained, installation| {
        StockEnvelopeReceipt::from_committed_store(
            &request,
            source.attempt(),
            obtained,
            installation,
            source.event_id(),
            *source.digest(),
            checkpoint(1),
        )
        .unwrap()
    };
    let foreign = selector(1, foreign_authority(), 7, 8, key(), 0);
    for policy in [
        replace(other_evidence, source.installation_transaction_id()),
        replace(source.evidence(), TransactionId::from_bytes([99; 32])),
        receipt_for(&foreign, 1, 14),
        receipt_for(&request, 4, 14),
    ] {
        assert_eq!(
            StockDeliverySummary::from_store_report_with_policy_source(
                &request,
                Some(source),
                Some(policy),
                Some(intent.clone()),
                1,
                1,
                progress(&intent, &[false, false]),
                checkpoint(3),
            )
            .err(),
            Some(OperationError::RecoveryRequired)
        );
    }
    assert_eq!(
        StockDeliverySummary::from_store_report_with_policy_source(
            &request,
            Some(source),
            Some(source),
            None,
            0,
            0,
            vec![],
            checkpoint(3),
        )
        .err(),
        Some(OperationError::RecoveryRequired)
    );
    for (attempts, targets) in [(1, vec![]), (0, progress(&intent, &[false, false]))] {
        assert_eq!(
            StockDeliverySummary::from_store_report(
                &request,
                Some(source),
                None,
                attempts,
                targets,
                checkpoint(3),
            )
            .err(),
            Some(OperationError::RecoveryRequired)
        );
    }
}

#[test]
fn delivery_reports_reject_invented_attempts_and_a_publication_of_the_wrong_family() {
    let (request, source, intent) = fixture();
    let report = |intent, count, targets| {
        StockDeliverySummary::from_store_report(
            &request,
            Some(source),
            Some(intent),
            count,
            targets,
            checkpoint(3),
        )
        .err()
    };
    let target_progress = |attempts| {
        intent
            .targets()
            .targets()
            .iter()
            .map(|value| {
                StockDeliveryTargetProgress::from_store_report(
                    value.fingerprint().clone(),
                    attempts,
                    false,
                    None,
                    None,
                )
                .unwrap()
            })
            .collect()
    };
    let public = DeliveryIntent::public(
        &"c".repeat(64),
        source.event_id(),
        intent.targets(),
        intent.policy(),
        intent.deadline_unix_ms(),
    )
    .unwrap();
    let overcounted = target_progress(2);
    for (intent, count, targets) in [
        (intent.clone(), 0, target_progress(0)),
        (public, 1, target_progress(1)),
        (intent, 1, overcounted),
    ] {
        assert_eq!(
            report(intent, count, targets),
            Some(OperationError::RecoveryRequired)
        );
    }
}

#[test]
fn rewrap_admission_checks_exact_original_scope_and_the_bounded_window() {
    let (_, original, _) = fixture();
    let record = |selector, receipt, at, expires, checkpoint| {
        StockRewrapAdmission::from_store_report(
            &StockRewrapRequest::new(selector, OperationId::from_bytes([41; 32])),
            receipt,
            TransactionId::from_bytes([42; 32]),
            UnixSeconds::new(at).unwrap(),
            UnixSeconds::new(expires).unwrap(),
            checkpoint,
        )
    };
    let authority = input().authority();
    let request = || selector(1, authority, 7, 8, key(), 0);
    let valid = record(request(), original, 150, 180, checkpoint(2)).unwrap();
    assert_eq!(valid.original(), original);
    assert_eq!(valid.prepared_at(), UnixSeconds::new(150).unwrap());
    assert_eq!(valid.expires_at(), UnixSeconds::new(180).unwrap());
    for (axis, wrong) in differing_selectors() {
        assert_eq!(
            record(wrong, original, 150, 180, checkpoint(2)).err(),
            Some(OperationError::RecoveryRequired),
            "{axis}"
        );
    }
    let selected = request().with_envelope(original.event_id());
    assert_eq!(
        record(selected, original, 150, 180, checkpoint(2)).err(),
        Some(OperationError::RecoveryRequired)
    );
    for (source, at, expires, report_checkpoint) in [
        (rewrapped(&request(), original, 1), 150, 180, checkpoint(5)),
        (original, 0, 30, checkpoint(2)),
        (original, 150, 150, checkpoint(2)),
        (original, 150, 181, checkpoint(2)),
        (original, 150, 180, checkpoint_for(foreign_authority(), 2)),
        (
            receipt_for(&selector(1, foreign_authority(), 7, 8, key(), 0), 1, 14),
            150,
            180,
            checkpoint(2),
        ),
        (original, 150, 180, checkpoint(1)),
    ] {
        assert_eq!(
            record(request(), source, at, expires, report_checkpoint).err(),
            Some(OperationError::RecoveryRequired)
        );
    }
}

#[test]
fn rewrap_page_checks_scope_before_admitting_a_bounded_continuation() {
    let (request, original, _) = fixture();
    let state = StockRewrapState::from_store_report(
        admission(&request, original, 1),
        Some(rewrapped(&request, original, 1)),
    )
    .unwrap();
    for (axis, wrong) in differing_selectors() {
        assert_eq!(
            StockRewrapPage::from_store_report(&wrong, vec![state], false, checkpoint(5)).err(),
            Some(OperationError::RecoveryRequired),
            "{axis}"
        );
    }
    let authority = input().authority();
    let foreign = selector(1, foreign_authority(), 7, 8, key(), 0);
    let newer = selector(1, authority, 7, 8, key(), 6);
    let selected = selector(1, authority, 7, 8, key(), 0).with_envelope(original.event_id());
    for (requested, report_checkpoint) in [
        (&request, checkpoint_for(foreign_authority(), 5)),
        (&request, checkpoint(3)),
        (&foreign, checkpoint_for(foreign_authority(), 5)),
        (&newer, checkpoint(5)),
        (&selected, checkpoint(5)),
    ] {
        assert_eq!(
            StockRewrapPage::from_store_report(requested, vec![state], false, report_checkpoint)
                .err(),
            Some(OperationError::RecoveryRequired)
        );
    }
    for (rewrap, transaction) in [
        (
            state.admission().rewrap_id(),
            TransactionId::from_bytes([99; 32]),
        ),
        (
            OperationId::from_bytes([99; 32]),
            state.admission().transaction_id(),
        ),
    ] {
        let another = StockRewrapAdmission::from_store_report(
            &StockRewrapRequest::new(selector(1, authority, 7, 8, key(), 0), rewrap),
            original,
            transaction,
            UnixSeconds::new(150).unwrap(),
            UnixSeconds::new(180).unwrap(),
            checkpoint(4),
        )
        .unwrap();
        let repeated = StockRewrapState::from_store_report(another, None).unwrap();
        assert_eq!(
            StockRewrapPage::from_store_report(
                &request,
                vec![state, repeated],
                false,
                checkpoint(5)
            )
            .err(),
            Some(OperationError::RecoveryRequired)
        );
    }
}

#[test]
fn rewrap_link_and_state_bind_the_original_evidence_installation_and_authority() {
    let (request, original, _) = fixture();
    let admission = admission(&request, original, 1);
    let new = rewrapped(&request, original, 1);
    let good = StockRewrapState::from_store_report(admission, Some(new)).unwrap();
    assert_eq!(good.envelope(), Some(new));
    let attempt_with = |transaction| {
        CommitAttempt::new(
            original.attempt().workspace_id(),
            original.attempt().operation_id(),
            original.attempt().command_digest(),
            Some(transaction),
        )
    };
    let changed_evidence = evidence(
        attempt_with(TransactionId::from_bytes([90; 32])),
        request.recipient(),
    );
    let changed_installation = TransactionId::from_bytes([91; 32]);
    let foreign = selector(1, foreign_authority(), 7, 8, key(), 0);
    let receipt = |request, attempt, evidence, installation, event, at| {
        StockEnvelopeReceipt::from_committed_store(
            request,
            attempt,
            evidence,
            installation,
            event,
            *new.digest(),
            at,
        )
        .unwrap()
    };
    let other_evidence = receipt(
        &request,
        original.attempt(),
        changed_evidence,
        original.installation_transaction_id(),
        original.event_id(),
        checkpoint(1),
    );
    let other_installation = receipt(
        &request,
        original.attempt(),
        original.evidence(),
        changed_installation,
        original.event_id(),
        checkpoint(1),
    );
    let recent = |request: &StockEnvelopeRequest, original, transaction, at| {
        let unselected = StockEnvelopeRequest::new(
            request.binding().clone(),
            request.minimum_checkpoint(),
            request.operation_id(),
            request.command_digest(),
            request.recipient(),
            None,
        )
        .unwrap();
        StockRewrapAdmission::from_store_report(
            &StockRewrapRequest::new(unselected, admission.rewrap_id()),
            original,
            transaction,
            admission.prepared_at(),
            admission.expires_at(),
            at,
        )
        .unwrap()
    };
    let tx = admission.transaction_id();
    let checkpoint = checkpoint_for(input().authority(), 3);
    let foreign_checkpoint = checkpoint_for(foreign_authority(), 3);
    for alternate in [
        recent(&request, other_evidence, tx, checkpoint),
        recent(&request, other_installation, tx, checkpoint),
        recent(
            &foreign,
            receipt_for(&foreign, 1, 14),
            tx,
            foreign_checkpoint,
        ),
        recent(&request, original, tx, new.checkpoint()),
    ] {
        assert_eq!(
            new.with_rewrap_admission(&alternate).err(),
            Some(OperationError::RecoveryRequired)
        );
        assert_eq!(
            StockRewrapState::from_store_report(alternate, Some(new)).err(),
            Some(OperationError::RecoveryRequired)
        );
    }
    let other_transaction = recent(
        &request,
        original,
        TransactionId::from_bytes([92; 32]),
        checkpoint,
    );
    assert_eq!(
        new.with_rewrap_admission(&other_transaction).err(),
        Some(OperationError::RecoveryRequired)
    );
    assert_eq!(
        StockRewrapState::from_store_report(other_transaction, Some(new)).err(),
        Some(OperationError::RecoveryRequired)
    );
    assert_eq!(
        receipt(
            &request,
            attempt_with(tx),
            original.evidence(),
            original.installation_transaction_id(),
            new.event_id(),
            new.checkpoint(),
        )
        .with_rewrap_admission(&admission)
        .err(),
        Some(OperationError::RecoveryRequired)
    );
    assert_eq!(
        original.with_rewrap_admission(&admission).err(),
        Some(OperationError::RecoveryRequired)
    );
}
