//! Actual additional-envelope transactions preserve original stock commitments.
use super::delivery_tests::{claim as delivery_claim, observed, request as delivery_request, save};
use super::*;
use radroots_storage::inventory::{
    StockDeliveryAttemptOutcome, StockRewrapAdmission, StockRewrapOutcome, StockRewrapRequest,
    StockRewrapState,
};
#[cfg(test)]
struct Additional {
    outer: PrivateEnvelopeCandidate,
    admission: Option<StockRewrapAdmission>,
    id: OperationId,
}
#[cfg(test)]
impl core::ops::Deref for Additional {
    type Target = PrivateEnvelopeCandidate;
    fn deref(&self) -> &Self::Target {
        &self.outer
    }
}
use radroots_transport::outcome::DeliveryOutcome;

#[cfg(test)]
async fn additional(
    r: &Rig,
    original: &StockAcceptanceReceipt,
    first: StockEnvelopeReceipt,
) -> Additional {
    let id = OperationId::from_bytes([28; 32]);
    let admitted = r
        .store
        .prepare_stock_rewrap(
            StockRewrapRequest::new(
                envelope_request(r, original, first.recipient(), None).await,
                id,
            ),
            proof(r),
        )
        .await;
    let admission = if matches!(r.catalog, 18..=20) {
        let StockRewrapOutcome::Claimed(admission) = admitted.unwrap() else {
            panic!("fresh confirmed admission required before wrapping")
        };
        Some(*admission)
    } else {
        assert!(matches!(
            admitted,
            Err(OperationError::UnsupportedOperation)
        ));
        None
    };
    let source = r
        .store
        .stock_signing_evidence(
            crate::workspace::StockClaimRequest::new(
                r.binding.clone(),
                inventory_minimum(r).await,
                original.attempt().operation_id(),
                original.attempt().command_digest(),
                first.recipient(),
            ),
            *first.evidence().digest(),
            r.enrollment.proof(),
        )
        .await
        .unwrap()
        .unwrap();
    Additional {
        outer: source.with_json(|raw| wrapped(raw, first.recipient())),
        admission,
        id,
    }
}
#[cfg(test)]
async fn selected(
    r: &Rig,
    original: &StockAcceptanceReceipt,
    outer: &PrivateEnvelopeCandidate,
) -> StockEnvelopeRequest {
    envelope_request(r, original, outer.recipient(), None)
        .await
        .with_envelope(outer.event_id())
}
#[cfg(test)]
async fn capture_request(
    r: &Rig,
    original: &StockAcceptanceReceipt,
    new: &Additional,
) -> StockRewrapRequest {
    StockRewrapRequest::new(selected(r, original, new).await, new.id)
}

#[cfg(test)]
#[tokio::test]
async fn rewrap_capture_requires_exact_event_recipient_and_original_admission() {
    let (r, original, _, outer) = setup(18).await;
    let first = committed_envelope(capture(&r, &original, &outer, None).await.unwrap());
    let new = additional(&r, &original, first).await;
    let checkpoint = inventory_minimum(&r).await;
    let self_recipient = r.enrollment.input().participant();
    let absent_admission = OperationId::from_bytes([0x52; 32]);
    assert_ne!(self_recipient, new.recipient());
    assert_ne!(absent_admission, new.id);
    assert_ne!(outer.event_id(), new.event_id());
    let cases = [
        (
            "missing event",
            new.recipient(),
            None,
            new.id,
            OperationError::InvalidCommand,
        ),
        (
            "wrong selected event",
            new.recipient(),
            Some(outer.event_id()),
            new.id,
            OperationError::InvalidEvidence,
        ),
        (
            "wrong recipient",
            self_recipient,
            Some(new.event_id()),
            new.id,
            OperationError::InvalidEvidence,
        ),
        (
            "missing admission",
            new.recipient(),
            Some(new.event_id()),
            absent_admission,
            OperationError::MissingHistory,
        ),
    ];
    for (name, recipient, event, admission, expected) in cases {
        let source = envelope_request(&r, &original, recipient, None).await;
        let source = if let Some(event) = event {
            source.with_envelope(event)
        } else {
            source
        };
        let request = StockRewrapRequest::new(source, admission);
        assert_eq!(
            r.store
                .capture_stock_rewrap(request, proof(&r), &new)
                .await
                .err(),
            Some(expected),
            "{name}",
        );
    }
    let original_event = StockRewrapRequest::new(selected(&r, &original, &outer).await, new.id);
    assert_eq!(
        r.store
            .capture_stock_rewrap(original_event, proof(&r), &outer)
            .await
            .err(),
        Some(OperationError::InvalidEvidence)
    );
    assert_eq!(inventory_minimum(&r).await, checkpoint);
    assert!(
        r.store
            .stock_envelope(selected(&r, &original, &new).await, proof(&r))
            .await
            .unwrap()
            .is_none()
    );

    let new_receipt = committed_envelope(
        r.store
            .capture_stock_rewrap(capture_request(&r, &original, &new).await, proof(&r), &new)
            .await
            .unwrap(),
    );
    assert_eq!(new_receipt.event_id(), new.event_id());
    assert_eq!(new_receipt.evidence(), first.evidence());
    let captured = inventory_minimum(&r).await;
    let actual = r
        .store
        .stock_signing_evidence(
            crate::workspace::StockClaimRequest::new(
                r.binding.clone(),
                captured,
                original.attempt().operation_id(),
                original.attempt().command_digest(),
                new.recipient(),
            ),
            *first.evidence().digest(),
            r.enrollment.proof(),
        )
        .await
        .unwrap()
        .unwrap();
    let another = actual.with_json(|raw| wrapped(raw, new.recipient()));
    assert_ne!(another.event_id(), new.event_id());
    let duplicate = StockRewrapRequest::new(selected(&r, &original, &another).await, new.id);
    assert_eq!(
        r.store
            .capture_stock_rewrap(duplicate, proof(&r), &another)
            .await
            .err(),
        Some(OperationError::IdempotencyConflict)
    );
    assert_eq!(inventory_minimum(&r).await, captured);
    for (candidate, receipt) in [(&outer, first), (&new.outer, new_receipt)] {
        let loaded = r
            .store
            .stock_envelope(selected(&r, &original, candidate).await, proof(&r))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(loaded.receipt(), receipt);
        loaded.with_json(|raw| assert_eq!(raw, candidate.raw_json()));
    }
    r.store.close().await.unwrap();
}
#[cfg(test)]
#[tokio::test]
async fn fresh_rewrap_requires_an_unselected_original_and_original_recipient() {
    let (r, original, _, outer) = setup(18).await;
    let baseline = inventory_minimum(&r).await;
    let id = OperationId::from_bytes([0x37; 32]);
    let explicitly_selected =
        || async { StockRewrapRequest::new(selected(&r, &original, &outer).await, id) };
    assert!(matches!(
        r.store
            .prepare_stock_rewrap(explicitly_selected().await, proof(&r))
            .await,
        Err(OperationError::InvalidCommand)
    ));
    assert_eq!(
        r.store
            .reconcile_stock_rewrap_admission(explicitly_selected().await, proof(&r))
            .await,
        Err(OperationError::InvalidCommand)
    );

    let unselected = || async {
        StockRewrapRequest::new(
            envelope_request(&r, &original, outer.recipient(), None).await,
            id,
        )
    };
    assert!(matches!(
        r.store
            .prepare_stock_rewrap(unselected().await, proof(&r))
            .await,
        Err(OperationError::MissingHistory)
    ));
    let outside =
        PublicKey::from_hex("79be667ef9dcbbac55a06295ce870b07029bfcdb2dce28d959f2815b16f81798")
            .unwrap();
    assert!(!original.rumor().recipients().contains(&outside));
    let unrelated =
        StockRewrapRequest::new(envelope_request(&r, &original, outside, None).await, id);
    assert!(matches!(
        r.store.prepare_stock_rewrap(unrelated, proof(&r)).await,
        Err(OperationError::InvalidEvidence)
    ));
    assert_eq!(inventory_minimum(&r).await, baseline);
    assert_eq!(
        r.store
            .stock_rewrap_attempt(unselected().await, proof(&r))
            .await
            .unwrap(),
        None
    );

    let original_envelope = committed_envelope(capture(&r, &original, &outer, None).await.unwrap());
    let StockRewrapOutcome::Claimed(admission) = r
        .store
        .prepare_stock_rewrap(unselected().await, proof(&r))
        .await
        .unwrap()
    else {
        panic!("a recorded original must admit the first request");
    };
    assert_eq!(admission.original(), original_envelope);
    let checkpoint = inventory_minimum(&r).await;
    r.store
        .reconcile_stock_rewrap_admission(unselected().await, proof(&r))
        .await
        .unwrap();
    let StockRewrapOutcome::Retained(again) = r
        .store
        .prepare_stock_rewrap(unselected().await, proof(&r))
        .await
        .unwrap()
    else {
        panic!("reconciliation must preserve the original admission without another claim");
    };
    assert_eq!(again, admission);
    let future = Sequence::new(checkpoint.revision().get() + 1).unwrap();
    for (source, after, refusal) in [
        (
            envelope_request(&r, &original, outer.recipient(), None).await,
            Some(future),
            OperationError::StaleState,
        ),
        (
            selected(&r, &original, &outer).await,
            None,
            OperationError::InvalidCommand,
        ),
        (
            envelope_request(&r, &original, outside, None).await,
            None,
            OperationError::InvalidEvidence,
        ),
    ] {
        assert_eq!(
            r.store.stock_rewraps(source, after, proof(&r)).await.err(),
            Some(refusal)
        );
    }
    let page = r
        .store
        .stock_rewraps(
            envelope_request(&r, &original, outer.recipient(), None).await,
            None,
            proof(&r),
        )
        .await
        .unwrap();
    let [listed] = page.entries() else {
        panic!("only the original admission may be listed");
    };
    assert_eq!(listed.admission(), *admission);
    assert_eq!(page.checkpoint(), checkpoint);
    assert!(page.next_after().is_none());
    assert_eq!(inventory_minimum(&r).await, checkpoint);
    assert_eq!(
        committed_envelope(capture(&r, &original, &outer, None).await.unwrap()),
        original_envelope
    );
    r.store.close().await.unwrap();
}

#[cfg(test)]
#[tokio::test]
async fn retained_rewrap_admission_requires_exact_original_and_consent_relationships() {
    let (r, original, _, outer) = setup(18).await;
    let first = committed_envelope(capture(&r, &original, &outer, None).await.unwrap());
    let admitted = additional(&r, &original, first).await.admission.unwrap();
    let mut connection = database(&r).await;
    crate::workspace::stock::envelope::verify_admission_scope_fixture(
        &mut connection,
        r.enrollment.input(),
        &r.fixture.crypto(),
        &r.binding,
        admitted.transaction_id(),
    )
    .await;
    connection.close().await.unwrap();
    r.store.close().await.unwrap();
}

#[cfg(test)]
#[tokio::test]
async fn ordinary_outbox_refuses_retained_stock_signing_installation_and_transport_jobs() {
    use crate::workspace::{
        StockClaimRequest, StockInstallationRequest, StockSigningPlanRequest, StockSnapshotRequest,
    };

    let (r, original, installed, outer) = setup(18).await;
    let first = committed_envelope(capture(&r, &original, &outer, None).await.unwrap());
    let attempt = delivery_claim(&r, &original, &outer, 1).await;
    let new = additional(&r, &original, first).await;
    let minimum = inventory_minimum(&r).await;
    let operation = original.attempt().operation_id();
    let digest = original.attempt().command_digest();
    let recipient = outer.recipient();
    let (outbox, outbox_input, outbox_proof) = ordinary_outbox(&r).await;
    let ordinary_binding = outbox
        .authenticate(outbox_input.clone(), &outbox_proof)
        .await
        .unwrap();
    let copy = || {
        outbox_proof
            .with_secret(|secret| AttachmentProof::from_protected_input(secret))
            .unwrap()
    };
    let signing =
        || StockClaimRequest::new(r.binding.clone(), minimum, operation, digest, recipient);
    let envelope = || {
        StockEnvelopeRequest::new(
            r.binding.clone(),
            minimum,
            operation,
            digest,
            recipient,
            None,
        )
        .unwrap()
    };
    let rewrap = || StockRewrapRequest::new(envelope(), new.id);
    let read_installation =
        || StockInstallationRequest::new(r.binding.clone(), minimum, operation, digest);
    let observation = observed(&attempt, DeliveryOutcome::accepted(), None);
    let signing_plan = StockSigningPlanRequest::new(
        r.binding.clone(),
        minimum,
        candidate(&r, &original, 42).await,
    )
    .unwrap();
    let refusals = [
        (
            "bind signing intents",
            outbox
                .bind_stock_signing_intents(signing_plan, &outbox_proof)
                .await
                .err(),
        ),
        (
            "claim signing attempt",
            outbox
                .claim_stock_signing_attempt(signing(), &outbox_proof)
                .await
                .err(),
        ),
        (
            "install agreement",
            outbox
                .install_stock_agreement(read_installation(), &outbox_proof)
                .await
                .err(),
        ),
        (
            "prepare fresh delivery",
            outbox
                .prepare_stock_delivery_attempt(
                    delivery_request(&r, &original, &outer, 2).await,
                    copy(),
                )
                .await
                .err(),
        ),
        (
            "signing plan",
            outbox
                .stock_signing_plan(r.binding.clone(), minimum, operation, digest, &outbox_proof)
                .await
                .err(),
        ),
        (
            "signing attempt",
            outbox
                .stock_signing_attempt(signing(), &outbox_proof)
                .await
                .err(),
        ),
        (
            "signing evidence page",
            outbox
                .stock_signing_evidence_page(signing(), None, &outbox_proof)
                .await
                .err(),
        ),
        (
            "signing evidence",
            outbox
                .stock_signing_evidence(signing(), *first.evidence().digest(), &outbox_proof)
                .await
                .err(),
        ),
        (
            "unissued fact",
            outbox
                .stock_original_unissued(signing(), &outbox_proof)
                .await
                .err(),
        ),
        (
            "installation",
            outbox
                .stock_agreement_installation(read_installation(), &outbox_proof)
                .await
                .err(),
        ),
        (
            "snapshot",
            outbox
                .stock_operation_snapshot(
                    StockSnapshotRequest::new(r.binding.clone(), minimum, operation, digest),
                    &outbox_proof,
                )
                .await
                .err(),
        ),
        (
            "retained outer",
            outbox.stock_envelope(envelope(), copy()).await.err(),
        ),
        (
            "delivery attempt",
            outbox
                .stock_delivery_attempt(envelope(), attempt.intent().request_id().clone(), copy())
                .await
                .err(),
        ),
        (
            "delivery summary",
            outbox
                .stock_delivery_summary(envelope(), copy())
                .await
                .err(),
        ),
        (
            "delivery observations",
            outbox
                .stock_delivery_observations(envelope(), None, copy())
                .await
                .err(),
        ),
        (
            "delivery observation append",
            outbox
                .record_stock_delivery_observation(&r.binding, &outbox_proof, &observation)
                .await
                .err(),
        ),
        (
            "rewrap admission",
            outbox.prepare_stock_rewrap(rewrap(), copy()).await.err(),
        ),
        (
            "rewrap attempt",
            outbox.stock_rewrap_attempt(rewrap(), copy()).await.err(),
        ),
        (
            "rewrap page",
            outbox.stock_rewraps(envelope(), None, copy()).await.err(),
        ),
        (
            "rewrap capture",
            outbox
                .capture_stock_rewrap(capture_request(&r, &original, &new).await, copy(), &new)
                .await
                .err(),
        ),
    ];
    for (job, result) in refusals {
        assert_eq!(result, Some(OperationError::UnsupportedOperation), "{job}");
    }
    assert!(
        outbox
            .authenticate(outbox_input, &outbox_proof)
            .await
            .unwrap()
            == ordinary_binding
    );

    let owner_proof = r.enrollment.proof();
    let retained = r
        .store
        .stock_signing_evidence_page(signing(), None, owner_proof)
        .await
        .unwrap();
    assert_eq!(retained.receipts(), &[first.evidence()]);
    let retained = r
        .store
        .stock_agreement_installation(read_installation(), owner_proof)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(retained.attempt(), installed.attempt());
    let retained = r
        .store
        .stock_rewrap_attempt(rewrap(), proof(&r))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(retained.admission(), new.admission.unwrap());
    assert!(retained.envelope().is_none());
    let retained = r
        .store
        .stock_delivery_summary(envelope(), proof(&r))
        .await
        .unwrap();
    assert_eq!(retained.source(), Some(first));
    assert_eq!(retained.attempt_count(), 1);
    assert!(!retained.acceptance_satisfied().unwrap());
    assert!(
        r.store
            .stock_delivery_attempt(
                envelope(),
                delivery_request(&r, &original, &outer, 2)
                    .await
                    .intent()
                    .request_id()
                    .clone(),
                proof(&r),
            )
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(inventory_minimum(&r).await, minimum);
    outbox.close().await.unwrap();
    r.store.close().await.unwrap();
}

#[cfg(test)]
#[tokio::test]
async fn stock_reconciliation_refuses_ordinary_and_different_stock_workspaces() {
    use crate::workspace::{StockClaimRequest, StockEvidenceCapture};

    let (r, original, _, outer) = setup(18).await;
    let first = committed_envelope(capture(&r, &original, &outer, None).await.unwrap());
    let attempt = delivery_claim(&r, &original, &outer, 1).await;
    let added = additional(&r, &original, first).await;
    let observation = observed(&attempt, DeliveryOutcome::accepted(), None);
    let checkpoint = inventory_minimum(&r).await;
    let signing = || {
        StockClaimRequest::new(
            r.binding.clone(),
            checkpoint,
            original.attempt().operation_id(),
            original.attempt().command_digest(),
            outer.recipient(),
        )
    };
    let claim = r
        .store
        .stock_signing_attempt(signing(), r.enrollment.proof())
        .await
        .unwrap()
        .unwrap();
    let evidence = r
        .store
        .stock_signing_evidence(signing(), *first.evidence().digest(), r.enrollment.proof())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(evidence.receipt(), first.evidence());
    let request = evidence
        .with_json(|raw| {
            StockEvidenceCapture::verify(
                r.binding.clone(),
                &claim,
                raw,
                evidence.receipt().observed_at_unix_ms(),
            )
        })
        .unwrap()
        .into_request();
    let envelope = || {
        StockEnvelopeRequest::new(
            r.binding.clone(),
            checkpoint,
            original.attempt().operation_id(),
            original.attempt().command_digest(),
            outer.recipient(),
            None,
        )
        .unwrap()
    };
    let rewrap = || StockRewrapRequest::new(envelope(), added.id);
    let additional_envelope =
        || StockRewrapRequest::new(envelope().with_envelope(added.event_id()), added.id);

    let (outbox, ordinary_input, ordinary_proof) = ordinary_outbox(&r).await;
    let ordinary = outbox
        .authenticate(ordinary_input.clone(), &ordinary_proof)
        .await
        .unwrap();
    let alternate = Rig::with_catalog(18).await;
    let alternate_checkpoint = inventory_minimum(&alternate).await;
    assert_ne!(
        r.enrollment.input().workspace_id(),
        alternate.enrollment.input().workspace_id()
    );
    for (store, attachment, expected) in [
        (
            &outbox,
            &ordinary_proof,
            OperationError::UnsupportedOperation,
        ),
        (
            &alternate.store,
            alternate.enrollment.proof(),
            OperationError::Unauthorized,
        ),
    ] {
        let copy = || {
            attachment
                .with_secret(|bytes| AttachmentProof::from_protected_input(bytes))
                .unwrap()
        };
        let results = [
            (
                "signing evidence",
                store
                    .reconcile_stock_evidence(&request, attachment)
                    .await
                    .err(),
            ),
            (
                "original envelope",
                store
                    .reconcile_stock_envelope(envelope(), copy(), &outer)
                    .await
                    .err(),
            ),
            (
                "rewrap admission",
                store
                    .reconcile_stock_rewrap_admission(rewrap(), copy())
                    .await
                    .err(),
            ),
            (
                "additional envelope",
                store
                    .reconcile_stock_rewrap(additional_envelope(), copy(), &added)
                    .await
                    .err(),
            ),
            (
                "delivery observation",
                store
                    .reconcile_stock_delivery_observation(&r.binding, attachment, &observation)
                    .await
                    .err(),
            ),
        ];
        for (port, result) in results {
            assert_eq!(result.as_ref(), Some(&expected), "{port}");
        }
    }

    assert!(
        outbox
            .authenticate(ordinary_input, &ordinary_proof)
            .await
            .unwrap()
            == ordinary
    );
    assert_eq!(inventory_minimum(&alternate).await, alternate_checkpoint);
    assert_eq!(inventory_minimum(&r).await, checkpoint);
    let retained = r
        .store
        .stock_rewrap_attempt(rewrap(), proof(&r))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(retained.admission(), added.admission.unwrap());
    assert!(retained.envelope().is_none());
    let retained = r
        .store
        .stock_signing_evidence(signing(), *first.evidence().digest(), r.enrollment.proof())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(retained.receipt(), evidence.receipt());
    retained.with_json(|left| evidence.with_json(|right| assert!(left == right)));
    alternate.store.close().await.unwrap();
    outbox.close().await.unwrap();
    r.store.close().await.unwrap();
}

#[cfg(test)]
#[tokio::test]
async fn rewrapping_preserves_original_bytes_and_independent_transactions_across_reopen() {
    let (mut r, original, _, outer) = setup(18).await;
    let first = committed_envelope(capture(&r, &original, &outer, None).await.unwrap());
    let new = additional(&r, &original, first).await;
    assert_ne!(new.event_id(), first.event_id());
    let before = inventory_minimum(&r).await;
    let observed = NonZeroU64::new(150_002);
    let request = StockRewrapRequest::new(
        envelope_request(&r, &original, new.recipient(), observed).await,
        new.id,
    )
    .with_envelope(new.event_id());
    let saved = committed_envelope(
        r.store
            .capture_stock_rewrap(request, proof(&r), &new)
            .await
            .unwrap(),
    );
    assert_eq!(first.observed_at_unix_ms(), None);
    assert_eq!(saved.observed_at_unix_ms(), observed);
    assert_eq!(saved.evidence(), first.evidence());
    assert_eq!(
        saved.installation_transaction_id(),
        first.installation_transaction_id()
    );
    assert_ne!(
        saved.attempt().transaction_id(),
        first.attempt().transaction_id()
    );
    assert_eq!(
        saved.checkpoint().revision().get(),
        before.revision().get() + 1
    );
    let minimum = inventory_minimum(&r).await;
    assert_eq!(
        committed_envelope(
            r.store
                .capture_stock_rewrap(capture_request(&r, &original, &new).await, proof(&r), &new)
                .await
                .unwrap()
        ),
        saved
    );
    assert_eq!(inventory_minimum(&r).await, minimum);
    assert!(matches!(
        r.store
            .capture_stock_envelope(selected(&r, &original, &new).await, proof(&r), &new)
            .await,
        Err(OperationError::InvalidCommand)
    ));
    reopen_plain(&mut r).await;
    let old = r
        .store
        .stock_envelope(
            envelope_request(&r, &original, outer.recipient(), None).await,
            proof(&r),
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(old.receipt(), first);
    old.with_json(|raw| assert_eq!(raw, outer.raw_json()));
    let loaded = r
        .store
        .stock_envelope(selected(&r, &original, &new).await, proof(&r))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(loaded.receipt(), saved);
    loaded.with_json(|raw| assert_eq!(raw, new.raw_json()));
    let mut connection = database(&r).await;
    crate::workspace::stock::envelope::verify_retained_rewrap_frame(
        &mut connection,
        r.enrollment.input(),
        &r.fixture.crypto(),
        &r.binding,
        saved.event_id(),
    )
    .await;
    connection.close().await.unwrap();
    let page = r
        .store
        .stock_rewraps(
            envelope_request(&r, &original, outer.recipient(), None).await,
            None,
            proof(&r),
        )
        .await
        .unwrap();
    assert_eq!(
        page.entries(),
        &[StockRewrapState::from_store_report(new.admission.unwrap(), Some(saved)).unwrap()]
    );
    assert!(page.next_after().is_none());
    balances(&r, 80, 9, 0, 1, 3).await;
    balances(&r, 81, 8, 0, 2, 3).await;
    assert_eq!(inventory_minimum(&r).await, minimum);
    r.store.close().await.unwrap();
}

#[cfg(test)]
#[tokio::test]
async fn rewrapping_delivery_preserves_global_policy_and_counters_but_scopes_acceptance_to_each_outer()
 {
    let (mut r, original, _, outer) = setup(18).await;
    let first = committed_envelope(capture(&r, &original, &outer, None).await.unwrap());
    let initial = delivery_claim(&r, &original, &outer, 1).await;
    let initial_observation =
        save(&r, &observed(&initial, DeliveryOutcome::accepted(), None)).await;
    let new = additional(&r, &original, first).await;
    let saved = committed_envelope(
        r.store
            .capture_stock_rewrap(capture_request(&r, &original, &new).await, proof(&r), &new)
            .await
            .unwrap(),
    );
    let request = delivery_request(&r, &original, &new, 2)
        .await
        .with_envelope(new.event_id())
        .unwrap()
        .with_expected_attempt_count(1)
        .unwrap();
    let StockDeliveryAttemptOutcome::Claimed(attempt) = r
        .store
        .prepare_stock_delivery_attempt(request, proof(&r))
        .await
        .unwrap()
    else {
        panic!("fresh confirmed selected D required")
    };
    assert_eq!(attempt.target_ordinals(), &[2]);
    attempt
        .source()
        .with_json(|raw| assert_eq!(raw, new.raw_json()));
    assert_eq!(attempt.source().receipt(), saved);
    let rejected = save(&r, &observed(&attempt, DeliveryOutcome::rejected(), None)).await;
    let original_summary = r
        .store
        .stock_delivery_summary(
            envelope_request(&r, &original, outer.recipient(), None).await,
            proof(&r),
        )
        .await
        .unwrap();
    let selected_summary = r
        .store
        .stock_delivery_summary(selected(&r, &original, &new).await, proof(&r))
        .await
        .unwrap();
    assert!(original_summary.acceptance_satisfied().unwrap());
    assert!(!selected_summary.acceptance_satisfied().unwrap());
    assert_eq!(selected_summary.source(), Some(saved));
    assert_eq!(selected_summary.publication_policy_source(), Some(first));
    assert_eq!(selected_summary.original_intent(), Some(initial.intent()));
    assert_eq!(original_summary.attempt_count(), 2);
    assert_eq!(selected_summary.attempt_count(), 2);
    assert_eq!(selected_summary.selected_attempt_count(), 1);
    assert_eq!(original_summary.selected_attempt_count(), 1);
    assert_eq!(selected_summary.targets()[0].potential_attempts(), 2);
    let accepted = save(&r, &observed(&attempt, DeliveryOutcome::accepted(), None)).await;
    let page = r
        .store
        .stock_delivery_observations(selected(&r, &original, &new).await, None, proof(&r))
        .await
        .unwrap();
    assert_eq!(page.entries(), &[rejected, accepted]);
    let original_page = r
        .store
        .stock_delivery_observations(
            envelope_request(&r, &original, outer.recipient(), None).await,
            None,
            proof(&r),
        )
        .await
        .unwrap();
    assert_eq!(original_page.entries(), &[initial_observation]);
    let transaction = attempt.transaction_id();
    reopen_plain(&mut r).await;
    let request = delivery_request(&r, &original, &new, 2)
        .await
        .with_envelope(new.event_id())
        .unwrap();
    let StockDeliveryAttemptOutcome::Retained(existing) = r
        .store
        .prepare_stock_delivery_attempt(request, proof(&r))
        .await
        .unwrap()
    else {
        panic!("existing selected D cannot authorize another invocation")
    };
    assert_eq!(existing.transaction_id(), transaction);
    existing
        .source()
        .with_json(|raw| assert_eq!(raw, new.raw_json()));
    let request = delivery_request(&r, &original, &new, 3)
        .await
        .with_envelope(new.event_id())
        .unwrap()
        .with_expected_attempt_count(0)
        .unwrap();
    assert!(matches!(
        r.store
            .prepare_stock_delivery_attempt(request, proof(&r))
            .await,
        Err(OperationError::StaleState)
    ));
    for index in 3..=12 {
        let request = delivery_request(&r, &original, &new, index)
            .await
            .with_envelope(new.event_id())
            .unwrap();
        let StockDeliveryAttemptOutcome::Claimed(value) = r
            .store
            .prepare_stock_delivery_attempt(request, proof(&r))
            .await
            .unwrap()
        else {
            panic!("new confirmed bounded D required")
        };
        assert_eq!(value.target_ordinals(), &[index]);
    }
    let minimum = inventory_minimum(&r).await;
    let request = delivery_request(&r, &original, &new, 13)
        .await
        .with_envelope(new.event_id())
        .unwrap();
    assert!(matches!(
        r.store
            .prepare_stock_delivery_attempt(request, proof(&r))
            .await,
        Err(OperationError::DeliveryAttemptLimit)
    ));
    assert_eq!(inventory_minimum(&r).await, minimum);
    balances(&r, 80, 9, 0, 1, 3).await;
    balances(&r, 81, 8, 0, 2, 3).await;
    r.store.close().await.unwrap();
}
#[cfg(test)]
#[tokio::test]
async fn rewrapping_first_delivery_does_not_fabricate_original_envelope_acceptance() {
    let (r, original, _, outer) = setup(18).await;
    let first = committed_envelope(capture(&r, &original, &outer, None).await.unwrap());
    let new = additional(&r, &original, first).await;
    let saved = committed_envelope(
        r.store
            .capture_stock_rewrap(capture_request(&r, &original, &new).await, proof(&r), &new)
            .await
            .unwrap(),
    );
    let request = delivery_request(&r, &original, &new, 1)
        .await
        .with_envelope(new.event_id())
        .unwrap();
    let StockDeliveryAttemptOutcome::Claimed(attempt) = r
        .store
        .prepare_stock_delivery_attempt(request, proof(&r))
        .await
        .unwrap()
    else {
        panic!("new confirmed selected D required")
    };
    save(&r, &observed(&attempt, DeliveryOutcome::accepted(), None)).await;
    let old = r
        .store
        .stock_delivery_summary(
            envelope_request(&r, &original, outer.recipient(), None).await,
            proof(&r),
        )
        .await
        .unwrap();
    let new_summary = r
        .store
        .stock_delivery_summary(selected(&r, &original, &new).await, proof(&r))
        .await
        .unwrap();
    assert!(!old.acceptance_satisfied().unwrap());
    assert!(new_summary.acceptance_satisfied().unwrap());
    assert_eq!(old.source(), Some(first));
    assert_eq!(old.publication_policy_source(), Some(saved));
    assert_eq!(old.attempt_count(), 1);
    assert_eq!(old.selected_attempt_count(), 0);
    assert_eq!(new_summary.selected_attempt_count(), 1);
    let checkpoint = inventory_minimum(&r).await;
    let request_id = attempt.intent().request_id().clone();
    let retained = r
        .store
        .stock_delivery_attempt(
            selected(&r, &original, &new).await,
            request_id.clone(),
            proof(&r),
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(retained.transaction_id(), attempt.transaction_id());
    assert_eq!(retained.intent(), attempt.intent());
    assert_eq!(retained.source().receipt(), saved);
    retained
        .source()
        .with_json(|raw| assert_eq!(raw, new.raw_json()));
    assert!(matches!(
        r.store
            .stock_delivery_attempt(
                envelope_request(&r, &original, outer.recipient(), None).await,
                request_id,
                proof(&r),
            )
            .await,
        Err(OperationError::InvalidEvidence)
    ));
    let never_claimed = delivery_request(&r, &original, &new, 2).await;
    assert!(
        r.store
            .stock_delivery_attempt(
                selected(&r, &original, &new).await,
                never_claimed.intent().request_id().clone(),
                proof(&r),
            )
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(inventory_minimum(&r).await, checkpoint);
    let page = r
        .store
        .stock_delivery_observations(
            envelope_request(&r, &original, outer.recipient(), None).await,
            None,
            proof(&r),
        )
        .await
        .unwrap();
    assert!(page.entries().is_empty());
    r.store.close().await.unwrap();
}

#[cfg(test)]
#[tokio::test]
async fn rewrapping_late_unprotected_index_cannot_cross_final_transaction_witnesses() {
    use sqlx::Connection;
    let (mut r, original, _, outer) = setup(18).await;
    let first = committed_envelope(capture(&r, &original, &outer, None).await.unwrap());
    let new = additional(&r, &original, first).await;
    let request = capture_request(&r, &original, &new).await;
    let provider = reopen(&mut r).await;
    let mut db = database(&r).await;
    provider.gate.arm(Direction::Wrap, r.authority_schema(), 0);
    let mut pending = Box::pin(r.store.capture_stock_rewrap(request, proof(&r), &new));
    assert!(futures::poll!(pending.as_mut()).is_pending());
    provider.gate.entered();
    sqlx::query("INSERT INTO stock_rewraps(actor,operation_id,recipient,admission_entry,event_id,entry_id) SELECT a.actor,a.operation_id,a.recipient,a.entry_id,?,e.entry_id FROM stock_rewrap_admissions a JOIN stock_envelopes e ON e.actor=a.actor AND e.operation_id=a.operation_id AND e.recipient=a.recipient LIMIT 1")
        .bind(new.event_id().as_bytes().as_slice()).execute(&mut db).await.unwrap();
    provider.gate.release();
    assert!(matches!(
        pending.await,
        Err(OperationError::RecoveryRequired)
    ));
    let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM stock_operations WHERE family=14")
        .fetch_one(&mut db)
        .await
        .unwrap();
    assert_eq!(rows, 0);
    sqlx::query("DELETE FROM stock_rewraps WHERE event_id=?")
        .bind(new.event_id().as_bytes().as_slice())
        .execute(&mut db)
        .await
        .unwrap();
    let request = capture_request(&r, &original, &new).await;
    let saved = committed_envelope(
        r.store
            .reconcile_stock_rewrap(request, proof(&r), &new)
            .await
            .unwrap(),
    );
    assert_eq!(saved.event_id(), new.event_id());
    balances(&r, 80, 9, 0, 1, 3).await;
    db.close().await.unwrap();
    r.store.close().await.unwrap();
}

#[cfg(test)]
#[tokio::test]
async fn rewrapping_refuses_retained_catalog_seventeen_without_upgrading_it() {
    use sqlx::Connection;
    let (r, original, _, outer) = setup(17).await;
    let first = committed_envelope(capture(&r, &original, &outer, None).await.unwrap());
    let new = additional(&r, &original, first).await;
    assert_eq!(
        r.store
            .reconcile_stock_rewrap_admission(
                StockRewrapRequest::new(
                    envelope_request(&r, &original, outer.recipient(), None).await,
                    new.id,
                ),
                proof(&r),
            )
            .await,
        Err(OperationError::UnsupportedOperation)
    );
    assert_eq!(
        r.store
            .stock_rewraps(
                envelope_request(&r, &original, outer.recipient(), None).await,
                None,
                proof(&r),
            )
            .await
            .err(),
        Some(OperationError::UnsupportedOperation)
    );
    assert!(matches!(
        r.store
            .capture_stock_rewrap(capture_request(&r, &original, &new).await, proof(&r), &new)
            .await,
        Err(OperationError::UnsupportedOperation)
    ));
    let mut db = database(&r).await;
    let catalog: i64 = sqlx::query_scalar("PRAGMA user_version")
        .fetch_one(&mut db)
        .await
        .unwrap();
    assert_eq!(catalog, 17);
    let table: i64 =
        sqlx::query_scalar("SELECT count(*) FROM sqlite_schema WHERE name='stock_rewraps'")
            .fetch_one(&mut db)
            .await
            .unwrap();
    assert_eq!(table, 0);
    assert_eq!(
        committed_envelope(capture(&r, &original, &outer, None).await.unwrap()),
        first
    );
    db.close().await.unwrap();
    r.store.close().await.unwrap();
}
#[cfg(test)]
#[tokio::test]
async fn rewrapping_retains_borrowed_original_through_statement_and_commit_failure_and_clock_loss()
{
    use sqlx::Connection;
    let faults = [
        (
            "CREATE TRIGGER rewrap_fault BEFORE INSERT ON stock_rewraps BEGIN SELECT RAISE(IGNORE); END",
            Some(OperationError::StorageFailure),
        ),
        (
            "CREATE TRIGGER rewrap_fault BEFORE INSERT ON stock_rewraps BEGIN SELECT RAISE(ABORT, 'rewrap_fault'); END",
            Some(OperationError::StorageFailure),
        ),
        (
            "CREATE TRIGGER rewrap_fault BEFORE UPDATE ON stock_authority BEGIN SELECT RAISE(IGNORE); END",
            Some(OperationError::RecoveryRequired),
        ),
        (
            "CREATE TABLE rewrap_deferred_fault(value INTEGER REFERENCES stock_authority(singleton) DEFERRABLE INITIALLY DEFERRED); CREATE TRIGGER rewrap_fault AFTER INSERT ON stock_rewraps BEGIN INSERT INTO rewrap_deferred_fault VALUES(2); END",
            None,
        ),
    ];
    for (statement, expected) in faults {
        let (r, original, _, outer) = setup(18).await;
        let first = committed_envelope(capture(&r, &original, &outer, None).await.unwrap());
        let new = additional(&r, &original, first).await;
        let request = capture_request(&r, &original, &new).await;
        let before = inventory_minimum(&r).await;
        let mut fault = database(&r).await;
        let raw = new.raw_json().to_owned();
        let uncertain = expected.is_none();
        sqlx::raw_sql(statement).execute(&mut fault).await.unwrap();
        let outcome = r.store.capture_stock_rewrap(request, proof(&r), &new).await;
        if let Some(error) = expected {
            assert_eq!(outcome.err(), Some(error), "{statement}");
            assert_eq!(inventory_minimum(&r).await, before);
            assert_eq!(
                sqlx::query_scalar::<_, i64>("SELECT count(*) FROM stock_rewraps")
                    .fetch_one(&mut fault)
                    .await
                    .unwrap(),
                0
            );
        } else {
            assert!(matches!(outcome.unwrap(), StockEnvelopeOutcome::Unknown(_)));
        }
        assert_eq!(new.raw_json(), raw);
        r.clock.0.store(0, Ordering::SeqCst);
        sqlx::raw_sql("DROP TRIGGER rewrap_fault")
            .execute(&mut fault)
            .await
            .unwrap();
        if uncertain {
            sqlx::raw_sql("DROP TABLE rewrap_deferred_fault")
                .execute(&mut fault)
                .await
                .unwrap();
        }
        // Capture retries use only the retained original credential and bytes.
        let request = StockRewrapRequest::new(
            StockEnvelopeRequest::new(
                r.binding.clone(),
                first.checkpoint(),
                original.attempt().operation_id(),
                original.attempt().command_digest(),
                new.recipient(),
                None,
            )
            .unwrap()
            .with_envelope(new.event_id()),
            new.id,
        );
        let saved = committed_envelope(
            r.store
                .reconcile_stock_rewrap(request, proof(&r), &new)
                .await
                .unwrap(),
        );
        assert_eq!(saved.event_id(), new.event_id());
        assert_eq!(saved.evidence(), first.evidence());
        r.clock.0.store(150, Ordering::SeqCst);
        let loaded = r
            .store
            .stock_envelope(selected(&r, &original, &new).await, proof(&r))
            .await
            .unwrap()
            .unwrap();
        loaded.with_json(|raw| assert_eq!(raw, new.raw_json()));
        assert_eq!(loaded.receipt(), saved);
        assert_eq!(
            committed_envelope(capture(&r, &original, &outer, None).await.unwrap()),
            first
        );
        balances(&r, 80, 9, 0, 1, 3).await;
        balances(&r, 81, 8, 0, 2, 3).await;
        fault.close().await.unwrap();
        r.store.close().await.unwrap();
    }
}

#[cfg(test)]
#[tokio::test]
async fn rewrapping_same_request_has_one_confirmed_admission_and_unknown_wrap_is_not_reissued() {
    let (mut r, original, _, outer) = setup(18).await;
    let first = committed_envelope(capture(&r, &original, &outer, None).await.unwrap());
    let id = OperationId::from_bytes([29; 32]);
    let minimum = inventory_minimum(&r).await;
    let request = || {
        StockRewrapRequest::new(
            StockEnvelopeRequest::new(
                r.binding.clone(),
                minimum,
                original.attempt().operation_id(),
                original.attempt().command_digest(),
                first.recipient(),
                None,
            )
            .unwrap(),
            id,
        )
    };
    let (one, two) = futures::join!(
        r.store.prepare_stock_rewrap(request(), proof(&r)),
        r.store.prepare_stock_rewrap(request(), proof(&r))
    );
    let (StockRewrapOutcome::Claimed(one), StockRewrapOutcome::Retained(two)) =
        (one.unwrap(), two.unwrap())
    else {
        panic!("only first confirmed admission may qualify wrapping")
    };
    assert_eq!(one, two);
    let state = r
        .store
        .stock_rewrap_attempt(request(), proof(&r))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(state.admission(), *one);
    assert!(state.envelope().is_none());
    let checkpoint = inventory_minimum(&r).await;
    reopen_plain(&mut r).await;
    let request = StockRewrapRequest::new(
        envelope_request(&r, &original, first.recipient(), None).await,
        id,
    );
    let StockRewrapOutcome::Retained(retained) = r
        .store
        .prepare_stock_rewrap(request, proof(&r))
        .await
        .unwrap()
    else {
        panic!("reopened unknown wrapping outcome must not be reissued")
    };
    assert_eq!(*retained, *one);
    assert_eq!(inventory_minimum(&r).await, checkpoint);
    let page = r
        .store
        .stock_rewraps(
            envelope_request(&r, &original, first.recipient(), None).await,
            None,
            proof(&r),
        )
        .await
        .unwrap();
    assert_eq!(page.entries(), &[state]);
    assert!(page.next_after().is_none());
    r.store.close().await.unwrap();
}

#[cfg(test)]
#[tokio::test]
async fn rewrapping_dropped_admission_waiter_cannot_reclaim_the_same_request() {
    let (mut r, original, _, outer) = setup(18).await;
    let first = committed_envelope(capture(&r, &original, &outer, None).await.unwrap());
    let provider = reopen(&mut r).await;
    let id = OperationId::from_bytes([30; 32]);
    let request = StockRewrapRequest::new(
        envelope_request(&r, &original, first.recipient(), None).await,
        id,
    );
    provider.gate.arm(Direction::Wrap, r.authority_schema(), 0);
    let mut pending = Box::pin(r.store.prepare_stock_rewrap(request, proof(&r)));
    assert!(futures::poll!(pending.as_mut()).is_pending());
    provider.gate.entered();
    drop(pending);
    provider.gate.release();
    let request = StockRewrapRequest::new(
        envelope_request(&r, &original, first.recipient(), None).await,
        id,
    );
    let StockRewrapOutcome::Retained(retained) = r
        .store
        .prepare_stock_rewrap(request, proof(&r))
        .await
        .unwrap()
    else {
        panic!("lost waiter must not regain an invocation")
    };
    let state = r
        .store
        .stock_rewrap_attempt(
            StockRewrapRequest::new(
                envelope_request(&r, &original, first.recipient(), None).await,
                id,
            ),
            proof(&r),
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(*retained, state.admission());
    assert!(state.envelope().is_none());
    r.store.close().await.unwrap();
}

#[cfg(test)]
#[tokio::test]
async fn rewrapping_admission_statement_and_commit_failures_repair_without_clock_or_new_permit() {
    use sqlx::Connection;
    let faults = [
        (
            "CREATE TRIGGER admission_fault BEFORE INSERT ON stock_rewrap_admissions BEGIN SELECT RAISE(IGNORE); END",
            Some(OperationError::StorageFailure),
        ),
        (
            "CREATE TRIGGER admission_fault BEFORE INSERT ON stock_rewrap_admissions BEGIN SELECT RAISE(ABORT, 'admission_fault'); END",
            Some(OperationError::StorageFailure),
        ),
        (
            "CREATE TRIGGER admission_fault BEFORE UPDATE ON stock_authority BEGIN SELECT RAISE(IGNORE); END",
            Some(OperationError::RecoveryRequired),
        ),
        (
            "CREATE TABLE admission_deferred_fault(value INTEGER REFERENCES stock_authority(singleton) DEFERRABLE INITIALLY DEFERRED); CREATE TRIGGER admission_fault AFTER INSERT ON stock_rewrap_admissions BEGIN INSERT INTO admission_deferred_fault VALUES(2); END",
            None,
        ),
    ];
    for (statement, expected) in faults {
        let (r, original, _, outer) = setup(18).await;
        let first = committed_envelope(capture(&r, &original, &outer, None).await.unwrap());
        let mut db = database(&r).await;
        let id = OperationId::from_bytes([31; 32]);
        let minimum = inventory_minimum(&r).await;
        let request = || {
            StockRewrapRequest::new(
                StockEnvelopeRequest::new(
                    r.binding.clone(),
                    minimum,
                    original.attempt().operation_id(),
                    original.attempt().command_digest(),
                    first.recipient(),
                    None,
                )
                .unwrap(),
                id,
            )
        };
        let uncertain = expected.is_none();
        sqlx::raw_sql(statement).execute(&mut db).await.unwrap();
        let outcome = r.store.prepare_stock_rewrap(request(), proof(&r)).await;
        if let Some(error) = expected {
            assert_eq!(outcome.err(), Some(error), "{statement}");
            assert_eq!(inventory_minimum(&r).await, minimum);
            assert_eq!(
                sqlx::query_scalar::<_, i64>("SELECT count(*) FROM stock_rewrap_admissions")
                    .fetch_one(&mut db)
                    .await
                    .unwrap(),
                0
            );
        } else {
            assert!(matches!(outcome.unwrap(), StockRewrapOutcome::Unknown(_)));
        }
        r.clock.0.store(0, Ordering::SeqCst);
        sqlx::raw_sql("DROP TRIGGER admission_fault")
            .execute(&mut db)
            .await
            .unwrap();
        if uncertain {
            sqlx::raw_sql("DROP TABLE admission_deferred_fault")
                .execute(&mut db)
                .await
                .unwrap();
        }
        r.store
            .reconcile_stock_rewrap_admission(request(), proof(&r))
            .await
            .unwrap();
        assert!(
            r.store
                .stock_rewrap_attempt(request(), proof(&r))
                .await
                .is_err()
        );
        r.clock.0.store(150, Ordering::SeqCst);
        assert!(
            r.store
                .stock_rewrap_attempt(request(), proof(&r))
                .await
                .unwrap()
                .is_none()
        );
        assert_eq!(
            committed_envelope(capture(&r, &original, &outer, None).await.unwrap()),
            first
        );
        balances(&r, 80, 9, 0, 1, 3).await;
        db.close().await.unwrap();
        r.store.close().await.unwrap();
    }
}

#[cfg(test)]
#[tokio::test]
async fn rewrapping_pages_include_uncaptured_admissions_at_sixteen_with_stable_cursors() {
    let (mut r, original, _, outer) = setup(18).await;
    let first = committed_envelope(capture(&r, &original, &outer, None).await.unwrap());
    let mut expected = Vec::new();
    for index in 0..17 {
        let request = StockRewrapRequest::new(
            envelope_request(&r, &original, first.recipient(), None).await,
            OperationId::from_bytes([index; 32]),
        );
        let StockRewrapOutcome::Claimed(admitted) = r
            .store
            .prepare_stock_rewrap(request, proof(&r))
            .await
            .unwrap()
        else {
            panic!("distinct request requires a confirmed admission")
        };
        expected.push(StockRewrapState::from_store_report(*admitted, None).unwrap());
    }
    let checkpoint = inventory_minimum(&r).await;
    reopen_plain(&mut r).await;
    let page = r
        .store
        .stock_rewraps(
            envelope_request(&r, &original, first.recipient(), None).await,
            None,
            proof(&r),
        )
        .await
        .unwrap();
    assert_eq!(page.entries(), &expected[..16]);
    assert_eq!(
        page.next_after(),
        Some(expected[15].admission().checkpoint().revision())
    );
    assert_eq!(page.checkpoint(), checkpoint);
    let last = r
        .store
        .stock_rewraps(
            envelope_request(&r, &original, first.recipient(), None).await,
            page.next_after(),
            proof(&r),
        )
        .await
        .unwrap();
    assert_eq!(last.entries(), &expected[16..]);
    assert!(last.next_after().is_none());
    let empty = r
        .store
        .stock_rewraps(
            envelope_request(&r, &original, first.recipient(), None).await,
            Some(expected[16].admission().checkpoint().revision()),
            proof(&r),
        )
        .await
        .unwrap();
    assert!(empty.entries().is_empty());
    assert!(empty.next_after().is_none());
    assert_eq!(inventory_minimum(&r).await, checkpoint);
    assert_eq!(
        committed_envelope(capture(&r, &original, &outer, None).await.unwrap()),
        first
    );
    balances(&r, 80, 9, 0, 1, 3).await;
    r.store.close().await.unwrap();
}

#[cfg(test)]
#[tokio::test]
async fn rewrapping_oversized_unprotected_index_is_refused_without_changing_originals() {
    use sqlx::Connection;
    let (r, original, _, outer) = setup(18).await;
    let first = committed_envelope(capture(&r, &original, &outer, None).await.unwrap());
    let new = additional(&r, &original, first).await;
    let before = inventory_minimum(&r).await;
    let mut db = database(&r).await;
    sqlx::raw_sql("PRAGMA foreign_keys=OFF; PRAGMA ignore_check_constraints=ON")
        .execute(&mut db)
        .await
        .unwrap();
    let phantom = OperationId::from_bytes([199; 32]);
    sqlx::query("INSERT INTO stock_rewrap_admissions(actor,operation_id,recipient,request_id,entry_id) SELECT actor,operation_id,recipient,?,zeroblob(1048576) FROM stock_envelopes LIMIT 1")
        .bind(phantom.as_bytes().as_slice()).execute(&mut db).await.unwrap();
    assert!(matches!(
        r.store
            .stock_rewraps(
                envelope_request(&r, &original, first.recipient(), None).await,
                None,
                proof(&r)
            )
            .await,
        Err(OperationError::RecoveryRequired)
    ));
    assert!(matches!(
        r.store
            .stock_rewrap_attempt(
                StockRewrapRequest::new(
                    envelope_request(&r, &original, first.recipient(), None).await,
                    phantom
                ),
                proof(&r)
            )
            .await,
        Err(OperationError::RecoveryRequired)
    ));
    assert!(matches!(
        r.store
            .capture_stock_rewrap(capture_request(&r, &original, &new).await, proof(&r), &new)
            .await,
        Err(OperationError::RecoveryRequired)
    ));
    assert_eq!(inventory_minimum(&r).await, before);
    sqlx::query("DELETE FROM stock_rewrap_admissions WHERE request_id=?")
        .bind(phantom.as_bytes().as_slice())
        .execute(&mut db)
        .await
        .unwrap();
    sqlx::raw_sql("PRAGMA ignore_check_constraints=OFF; PRAGMA foreign_keys=ON")
        .execute(&mut db)
        .await
        .unwrap();
    let saved = committed_envelope(
        r.store
            .capture_stock_rewrap(capture_request(&r, &original, &new).await, proof(&r), &new)
            .await
            .unwrap(),
    );
    assert_eq!(
        saved.rewrap_admission_transaction_id(),
        Some(new.admission.unwrap().transaction_id())
    );
    let loaded = r
        .store
        .stock_envelope(
            envelope_request(&r, &original, first.recipient(), None).await,
            proof(&r),
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(loaded.receipt(), first);
    loaded.with_json(|raw| assert_eq!(raw, outer.raw_json()));
    balances(&r, 80, 9, 0, 1, 3).await;
    db.close().await.unwrap();
    r.store.close().await.unwrap();
}
