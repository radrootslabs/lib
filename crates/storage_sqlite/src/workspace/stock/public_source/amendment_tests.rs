//! Actual authenticated replacement sources and native T0/T1/S/T2 effects.
use super::*;
use crate::workspace::stock::inventory::check_head;
use nostr::JsonUtil;

fn proof(r: &Rig) -> AttachmentProof {
    r.enrollment
        .proof()
        .with_secret(|bytes| AttachmentProof::from_protected_input(bytes))
        .unwrap()
}
use radroots_domain::{
    AgreementLine, CommerceContent, CommerceHeader, CommercePayload, OrderId, RecordId, Sequence,
    SourceId, Terms, TermsAuthorization, TermsProposal,
};
use radroots_protocol::{
    command::CapturedTermsInstallation,
    commerce::{DecodedRecord, EncodedCommerceRumor, EncodedRecord},
    terms::EncodedTerms,
};

fn record(receipt: &StockAcceptanceReceipt) -> DecodedRecord {
    let rumor: serde_json::Value = serde_json::from_str(receipt.rumor().protected_wire()).unwrap();
    radroots_protocol::commerce::decode(rumor["content"].as_str().unwrap().as_bytes()).unwrap()
}
fn amount(original: &Terms, quantity: &str) -> Terms {
    assert_eq!(original.lines().len(), 1);
    let line = &original.lines()[0];
    let amount = quantity.parse().unwrap();
    let radroots_domain::AgreementPrice::Fixed(price) = line.price() else {
        panic!("fixed-price fixture")
    };
    let price = radroots_domain::AgreedFixedPrice::new(
        price.rate(),
        price.basis(),
        price.discount_bps(),
        None,
    );
    let total = price.total(amount).unwrap();
    let line = AgreementLine::new(
        line.id(),
        line.source(),
        line.option_id(),
        line.product().clone(),
        line.option().clone(),
        amount,
        line.fulfillment_group(),
        line.source_lot_label(),
        radroots_domain::AgreementPrice::Fixed(price),
        total,
    )
    .unwrap();
    Terms::new(
        original.buyer(),
        original.seller(),
        vec![line],
        original.fulfillment().to_vec(),
        original.fulfillment_charge(),
        original.fulfillment_charge().checked_add(total).unwrap(),
        original.supply().clone(),
    )
    .unwrap()
}
async fn retain_content(r: &Rig, content: &CommerceContent, scalar: u8) -> DecodedRecord {
    let encoded = EncodedRecord::capture(content).unwrap();
    let decoded = radroots_protocol::commerce::decode(encoded.protected_wire()).unwrap();
    let rumor = EncodedCommerceRumor::capture(content).unwrap();
    let keys = nostr::Keys::new(nostr::SecretKey::from_hex(&format!("{scalar:064x}")).unwrap());
    assert_eq!(
        keys.public_key().to_hex(),
        content.header().author().to_hex()
    );
    let receiver =
        nostr::PublicKey::from_hex(&r.enrollment.input().participant().to_hex()).unwrap();
    let unsigned = nostr::UnsignedEvent::from_json(rumor.protected_wire()).unwrap();
    let wrap = nostr::EventBuilder::gift_wrap(&keys, &receiver, unsigned, Vec::<nostr::Tag>::new())
        .await
        .unwrap();
    let provider =
        LocalSigner::with_clock(SecretKey::parse(&format!("{:064x}", 3)).unwrap(), || {
            Ok(150000)
        })
        .unwrap();
    let opening = radroots_nostr::commerce::open(
        &provider,
        ProviderCall::new(
            provider.public_key(),
            NonZeroU64::new(230000).unwrap(),
            CancellationSignal::new(),
        ),
        &wrap.as_json(),
    )
    .await
    .unwrap();
    let capture = StockSourceCapture::prepare(
        SellerAuthoritySelection::from_attachment(r.enrollment.input()),
        &opening,
    )
    .unwrap();
    assert_eq!(capture.profile(), StockSourceProfile::Known);
    let (minimum, _, _) = minima(r).await;
    r.store
        .retain_stock_source(r.binding.clone(), minimum, &capture, r.enrollment.proof())
        .await
        .unwrap();
    decoded
}
async fn proposal(
    r: &Rig,
    base: &StockAcceptanceReceipt,
    terms: Terms,
    buyer_proposes: bool,
) -> CapturedTermsInstallation {
    // The initial agreement leaves both scoped author chains at sequence 1.
    proposal_for_sequence(r, base, terms, buyer_proposes, 110, [2, 2]).await
}

fn approved_terms_installation(mut wire: serde_json::Value) -> CapturedTermsInstallation {
    wire["context"]["approval"] = serde_json::Value::Null;
    let capture = CapturedTermsInstallation::parse(&serde_json::to_vec(&wire).unwrap()).unwrap();
    wire["context"]["approval"] = serde_json::json!({
        "intent_digest": capture.approval_intent_digest(),
        "scope": "orders.install_terms",
        "expires_at": "230",
    });
    CapturedTermsInstallation::parse(&serde_json::to_vec(&wire).unwrap()).unwrap()
}

async fn proposal_for_sequence(
    r: &Rig,
    base: &StockAcceptanceReceipt,
    terms: Terms,
    buyer_proposes: bool,
    operation: u8,
    [buyer_next, seller_next]: [u64; 2],
) -> CapturedTermsInstallation {
    let base = record(base);
    let CommercePayload::AgreementCommitted(commitment) = base.content().payload() else {
        panic!("replacement fixture requires an installed agreement")
    };
    let scope = scope();
    let snapshot = history(r).await;
    let proposer = if buyer_proposes {
        scope.buyer()
    } else {
        scope.seller()
    };
    let authorizer = if buyer_proposes {
        scope.seller()
    } else {
        scope.buyer()
    };
    let proposer_head = if buyer_proposes {
        snapshot.analysis().buyer_head()
    } else {
        snapshot.analysis().seller_head()
    }
    .unwrap();
    let authorizer_head = if buyer_proposes {
        snapshot.analysis().seller_head()
    } else {
        snapshot.analysis().buyer_head()
    }
    .unwrap();
    let make = |author, previous, sequence, payload, extra: &[RecordId]| {
        let mut parents: Vec<_> = terms
            .lines()
            .iter()
            .map(|line| SourceId::from_bytes(line.source().event_id().into_bytes()))
            .collect();
        parents.extend(
            [base.record_id(), previous]
                .into_iter()
                .chain(extra.iter().copied())
                .map(|id| SourceId::from_bytes(id.into_bytes())),
        );
        parents.sort();
        parents.dedup();
        CommerceContent::new(
            CommerceHeader::new(
                scope.thread_id(),
                Some(scope.order_id()),
                author,
                scope.buyer(),
                scope.seller(),
                UnixSeconds::new(150).unwrap(),
                Sequence::new(sequence).unwrap(),
                Some(previous),
                parents,
            )
            .unwrap(),
            payload,
        )
        .unwrap()
    };
    let proposed = make(
        proposer,
        proposer_head,
        if buyer_proposes {
            buyer_next
        } else {
            seller_next
        },
        CommercePayload::TermsProposed(
            TermsProposal::new(
                Some(base.record_id()),
                terms.clone(),
                UnixSeconds::new(230).unwrap(),
                "complete updated amount",
            )
            .unwrap(),
        ),
        &[],
    );
    let proposed = retain_content(r, &proposed, if buyer_proposes { 2 } else { 3 }).await;
    let authorized = make(
        authorizer,
        authorizer_head,
        if buyer_proposes {
            seller_next
        } else {
            buyer_next
        },
        CommercePayload::TermsAuthorized(TermsAuthorization::new(
            proposed.record_id(),
            EncodedTerms::capture(&terms).unwrap().digest(),
            UnixSeconds::new(230).unwrap(),
        )),
        &[proposed.record_id()],
    );
    let authorized = retain_content(r, &authorized, if buyer_proposes { 3 } else { 2 }).await;
    let snapshot = history(r).await;
    let mut wire = serde_json::json!({"type":"orders.install_terms","context":context(r,operation),"input":{"proposal":proposed.record_id(),"authorization":authorized.record_id(),"terms_digest":EncodedTerms::capture(&terms).unwrap().digest(),"allocation":{"type":"automatic"}}});
    wire["context"]["expected"] = serde_json::json!({"agreement":base.record_id(),"buyer_head":snapshot.analysis().buyer_head(),"checkpoint":snapshot.checkpoint().unwrap(),"order_id":scope.order_id(),"seller_sequence":commitment.seller_sequence().get().to_string()});
    approved_terms_installation(wire)
}
async fn prepare_terms(
    r: &Rig,
    command: &CapturedTermsInstallation,
) -> Result<StockAcceptanceReceipt, OperationError> {
    consent_terms(r, command).await?;
    submit_terms(r, command).await
}

async fn consent_terms(r: &Rig, command: &CapturedTermsInstallation) -> Result<(), OperationError> {
    let capture = StockConsentCapture::prepare(
        SellerAuthoritySelection::from_attachment(r.enrollment.input()),
        r.enrollment.input().grant_id(),
        StockConsentMode::ExecuteAndRecover,
        StockResources::all_pools(),
        UnixSeconds::new(230).unwrap(),
        CapturedTermsInstallation::parse(command.protected_wire()).unwrap(),
    )
    .unwrap();
    r.store
        .issue_stock_consent(
            r.binding.clone(),
            inventory_minimum(r).await,
            &capture,
            r.enrollment.proof(),
        )
        .await?;
    Ok(())
}

async fn submit_terms(
    r: &Rig,
    command: &CapturedTermsInstallation,
) -> Result<StockAcceptanceReceipt, OperationError> {
    let (sources, listings, minimum) = minima(r).await;
    let request = StockAcceptanceRequest::capture_terms(
        r.binding.clone(),
        minimum,
        sources,
        listings,
        command,
    )
    .unwrap();
    match r
        .store
        .prepare_stock_acceptance(request, r.enrollment.proof())
        .await?
    {
        StockAcceptanceOutcome::Prepared(value) => Ok(*value),
        _ => panic!("preparation must confirm"),
    }
}

#[tokio::test]
async fn replacement_refuses_stale_expectations_without_creating_a_preparation() {
    use crate::workspace::{StockInstallationRequest, stock::inventory::acceptance::codec};

    let r = Rig::new().await;
    seed(&r, "10").await;
    let terms = inspect(&r).await.terms().clone();
    let command = command(&r, 90, false).await;
    consent(&r, &command).await;
    let original = prepare(&r, &command).await.unwrap();
    bound(bind(&r, &original, 42).await.unwrap());
    let recipient = peer(&r, &original);
    retain(&r, &original, recipient).await;
    let installed = installed(install(&r, &original).await.unwrap());

    let previous = history(&r).await;
    let valid = proposal(&r, &original, amount(&terms, "5"), true).await;
    let observed = history(&r).await;
    let wire: serde_json::Value = serde_json::from_slice(valid.protected_wire()).unwrap();
    let rejected = [
        (
            "/context/expected/agreement",
            serde_json::json!(identity("request")),
            OperationError::StaleState,
        ),
        (
            "/context/expected/seller_sequence",
            serde_json::json!("2"),
            OperationError::StaleState,
        ),
        (
            "/context/expected/order_id",
            serde_json::json!(OrderId::from_bytes([84; 32])),
            OperationError::StaleState,
        ),
        (
            "/context/expected/buyer_head",
            serde_json::json!(previous.analysis().buyer_head()),
            OperationError::StaleState,
        ),
        (
            "/context/expected/checkpoint",
            serde_json::json!(previous.checkpoint().unwrap()),
            OperationError::StaleState,
        ),
        (
            "/input/terms_digest",
            serde_json::json!(EncodedTerms::capture(&terms).unwrap().digest()),
            OperationError::InvalidEvidence,
        ),
    ];
    let mut db = database(&r).await;
    for (index, (field, value, error)) in rejected.into_iter().enumerate() {
        let mut candidate = wire.clone();
        let operation = OperationId::from_bytes([111 + u8::try_from(index).unwrap(); 32]);
        candidate["context"]["operation_id"] = serde_json::json!(operation);
        let field_value = candidate.pointer_mut(field).unwrap();
        assert_ne!(*field_value, value, "{field}");
        *field_value = value;
        let command = approved_terms_installation(candidate);
        consent_terms(&r, &command).await.unwrap();

        let before = minima(&r).await;
        assert_eq!(
            submit_terms(&r, &command).await.err(),
            Some(error),
            "{field}"
        );
        assert_eq!(minima(&r).await, before, "{field}");
        assert!(
            codec::read(
                &mut db,
                r.enrollment.input(),
                &r.fixture.crypto(),
                operation
            )
            .await
            .unwrap()
            .is_none(),
            "{field}"
        );
    }
    db.close().await.unwrap();
    let after = history(&r).await;
    assert_eq!(
        after.analysis().buyer_head(),
        observed.analysis().buyer_head()
    );
    assert_eq!(
        after.analysis().seller_head(),
        observed.analysis().seller_head()
    );
    assert_eq!(after.checkpoint(), observed.checkpoint());
    let original_installation = r
        .store
        .stock_agreement_installation(
            StockInstallationRequest::new(
                r.binding.clone(),
                inventory_minimum(&r).await,
                original.attempt().operation_id(),
                original.attempt().command_digest(),
            ),
            r.enrollment.proof(),
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(original_installation.record_id(), installed.record_id());
    balances(&r, 80, 7, 0, 3, 3).await;
    let prepared = prepare_terms(&r, &valid).await.unwrap();
    assert_eq!(prepared.allocation_count(), 1);
    balances(&r, 80, 5, 2, 3, 4).await;
    r.store.close().await.unwrap();
}

#[tokio::test]
async fn pending_replacement_blocks_another_preparation_until_its_abort_survives_reopen() {
    use crate::workspace::stock::inventory::acceptance::codec;

    let mut r = Rig::new().await;
    seed(&r, "10").await;
    let terms = inspect(&r).await.terms().clone();
    let command = command(&r, 90, false).await;
    consent(&r, &command).await;
    let original = prepare(&r, &command).await.unwrap();
    bound(bind(&r, &original, 42).await.unwrap());
    let recipient = peer(&r, &original);
    retain(&r, &original, recipient).await;
    let existing = installed(install(&r, &original).await.unwrap());

    let first = proposal(&r, &original, amount(&terms, "5"), true).await;
    let pending = prepare_terms(&r, &first).await.unwrap();
    balances(&r, 80, 5, 2, 3, 4).await;

    let mut wire: serde_json::Value = serde_json::from_slice(first.protected_wire()).unwrap();
    let competing_id = OperationId::from_bytes([111; 32]);
    wire["context"]["operation_id"] = serde_json::json!(competing_id);
    let next = approved_terms_installation(wire);
    consent_terms(&r, &next).await.unwrap();
    let before = minima(&r).await;
    assert_eq!(
        submit_terms(&r, &next).await.err(),
        Some(OperationError::StaleState)
    );
    assert_eq!(minima(&r).await, before);
    let mut db = database(&r).await;
    assert!(
        codec::read(
            &mut db,
            r.enrollment.input(),
            &r.fixture.crypto(),
            competing_id
        )
        .await
        .unwrap()
        .is_none()
    );
    db.close().await.unwrap();
    assert_eq!(
        submit_terms(&r, &first).await.unwrap().attempt(),
        pending.attempt()
    );
    balances(&r, 80, 5, 2, 3, 4).await;

    let aborted = super::aborts::released(super::aborts::abort(&r, &pending).await.unwrap());
    assert_eq!(
        aborted.attempt().operation_id(),
        pending.attempt().operation_id()
    );
    balances(&r, 80, 7, 0, 3, 5).await;
    let after_abort = inventory_minimum(&r).await;
    reopen_plain(&mut r).await;
    let recovered = super::aborts::released(super::aborts::abort(&r, &pending).await.unwrap());
    assert_eq!(recovered.attempt(), aborted.attempt());
    assert_eq!(inventory_minimum(&r).await, after_abort);

    let resumed = submit_terms(&r, &next).await.unwrap();
    assert_eq!(resumed.attempt().operation_id(), competing_id);
    assert_eq!(resumed.order_id(), pending.order_id());
    balances(&r, 80, 5, 2, 3, 6).await;
    let resumed_checkpoint = inventory_minimum(&r).await;
    assert_eq!(
        submit_terms(&r, &next).await.unwrap().attempt(),
        resumed.attempt()
    );
    assert_eq!(inventory_minimum(&r).await, resumed_checkpoint);
    let retained_installation = r
        .store
        .stock_agreement_installation(super::request(&r, &original).await, r.enrollment.proof())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(retained_installation.record_id(), existing.record_id());
    r.store.close().await.unwrap();
}

#[tokio::test]
async fn positive_replacement_holds_only_the_delta_then_installs_through_original_signing_owner() {
    let r = Rig::new().await;
    seed(&r, "10").await;
    let original_terms = inspect(&r).await.terms().clone();
    let command = command(&r, 90, false).await;
    consent(&r, &command).await;
    let initial = prepare(&r, &command).await.unwrap();
    bound(bind(&r, &initial, 42).await.unwrap());
    let recipient = peer(&r, &initial);
    retain(&r, &initial, recipient).await;
    installed(install(&r, &initial).await.unwrap());
    balances(&r, 80, 7, 0, 3, 3).await;
    let line = &original_terms.lines()[0];
    physical(&r,serde_json::json!({"type":"stock.map_option","context":context(&r,91),"input":{"listing":line.source().coordinate(),"option_id":line.option_id(),"pool_id":pool(81),"expected_mapping_version":"1","per_sale_unit":{"amount":"1","unit":"each"}}})).await;
    let command = proposal(&r, &initial, amount(&original_terms, "5"), false).await;
    let amended = prepare_terms(&r, &command).await.unwrap();
    assert_eq!(amended.allocation_count(), 1);
    balances(&r, 80, 5, 2, 3, 4).await;
    bound(bind(&r, &amended, 43).await.unwrap());
    retain(&r, &amended, recipient).await;
    let replacement = installed(install(&r, &amended).await.unwrap());
    assert_ne!(replacement.record_id(), initial.rumor().record_id());
    balances(&r, 80, 5, 0, 5, 5).await;
    balances(&r, 81, 10, 0, 0, 1).await;
    let view = r
        .store
        .inspect_stock(
            r.binding.clone(),
            inventory_minimum(&r).await,
            pool(80),
            proof(&r),
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(view.installed_obligations().remaining().get(), 5);
    assert_eq!(view.installed_obligations().backed().get(), 5);
    let revision = inventory_minimum(&r).await;
    assert_eq!(
        installed(install(&r, &amended).await.unwrap()).record_id(),
        replacement.record_id()
    );
    assert_eq!(inventory_minimum(&r).await, revision);
    r.store.close().await.unwrap();
}

#[tokio::test]
async fn negative_replacement_keeps_old_obligations_while_pending_and_releases_only_at_t2() {
    let mut r = Rig::new().await;
    seed(&r, "10").await;
    let original_terms = inspect(&r).await.terms().clone();
    let command = command(&r, 90, false).await;
    consent(&r, &command).await;
    let initial = prepare(&r, &command).await.unwrap();
    bound(bind(&r, &initial, 42).await.unwrap());
    let recipient = peer(&r, &initial);
    retain(&r, &initial, recipient).await;
    installed(install(&r, &initial).await.unwrap());
    let command = proposal(&r, &initial, amount(&original_terms, "1"), true).await;
    let amended = prepare_terms(&r, &command).await.unwrap();
    assert_eq!(amended.allocation_count(), 0);
    balances(&r, 80, 7, 0, 3, 3).await;

    use crate::workspace::stock::inventory::acceptance::codec;
    let mut connection = database(&r).await;
    let input = r.enrollment.input();
    let crypto = r.fixture.crypto();
    let prior = codec::read(
        &mut connection,
        input,
        &crypto,
        initial.attempt().operation_id(),
    )
    .await
    .unwrap()
    .unwrap();
    let revised = codec::read(
        &mut connection,
        input,
        &crypto,
        amended.attempt().operation_id(),
    )
    .await
    .unwrap()
    .unwrap();
    codec::verify_retained_replacement_basis(&prior.frame, &revised.frame);
    let mut preceding_catalog = connection.begin().await.unwrap();
    sqlx::query("PRAGMA user_version=19")
        .execute(&mut *preceding_catalog)
        .await
        .unwrap();
    assert!(matches!(
        codec::read(
            &mut preceding_catalog,
            input,
            &crypto,
            amended.attempt().operation_id()
        )
        .await,
        Err(OperationError::RecoveryRequired)
    ));
    preceding_catalog.rollback().await.unwrap();
    let restored = codec::read(
        &mut connection,
        input,
        &crypto,
        amended.attempt().operation_id(),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(restored.receipt.attempt(), amended.attempt());
    assert_eq!(restored.receipt.checkpoint(), amended.checkpoint());
    assert_eq!(restored.frame.parts_witness, revised.frame.parts_witness);
    let unchanged_inventory = inventory_minimum(&r).await;
    Box::pin(codec::verify_retained_replacement_releases(
        &mut connection,
        input,
        &crypto,
        &restored,
    ))
    .await;
    assert_eq!(inventory_minimum(&r).await, unchanged_inventory);
    connection.close().await.unwrap();
    bound(bind(&r, &amended, 43).await.unwrap());
    retain(&r, &amended, recipient).await;
    installed(install(&r, &amended).await.unwrap());
    balances(&r, 80, 9, 0, 1, 4).await;
    let view = r
        .store
        .inspect_stock(
            r.binding.clone(),
            inventory_minimum(&r).await,
            pool(80),
            proof(&r),
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(view.installed_obligations().remaining().get(), 1);
    assert_eq!(view.installed_obligations().backed().get(), 1);
    assert_eq!(view.installed_obligations().deficit().get(), 0);
    r.store.close().await.unwrap();
    r.store = NativeWorkspace::open_seller_stock(
        &r.path,
        r.enrollment.input().clone(),
        r.fixture.crypto(),
        r.clock.clone(),
    )
    .await
    .unwrap();
    r.binding = r
        .store
        .authenticate(r.enrollment.input().clone(), r.enrollment.proof())
        .await
        .unwrap();
    balances(&r, 80, 9, 0, 1, 4).await;
    let reopened = r
        .store
        .inspect_stock(
            r.binding.clone(),
            inventory_minimum(&r).await,
            pool(80),
            proof(&r),
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(reopened.installed_obligations().remaining().get(), 1);
    let mut raw = database(&r).await;
    sqlx::query("DELETE FROM stock_obligation_changes")
        .execute(&mut raw)
        .await
        .unwrap();
    assert_eq!(
        r.store
            .inspect_stock(
                r.binding.clone(),
                inventory_minimum(&r).await,
                pool(80),
                proof(&r)
            )
            .await
            .unwrap_err(),
        OperationError::RecoveryRequired
    );
    raw.close().await.unwrap();
    r.store.close().await.unwrap();
}

#[tokio::test]
async fn authorized_reduction_of_a_known_deficit_does_not_manufacture_available_stock() {
    let r = Rig::new().await;
    seed(&r, "10").await;
    let terms = inspect(&r).await.terms().clone();
    let command = command(&r, 90, false).await;
    consent(&r, &command).await;
    let initial = prepare(&r, &command).await.unwrap();
    bound(bind(&r, &initial, 42).await.unwrap());
    let recipient = peer(&r, &initial);
    retain(&r, &initial, recipient).await;
    installed(install(&r, &initial).await.unwrap());
    physical(&r,serde_json::json!({"type":"stock.spoil","context":context(&r,91),"input":{"pool_id":pool(80),"expected_version":"3","amount":"9","reason":"known loss before mutually authorized reduction"}})).await;
    balances(&r, 80, 0, 0, 1, 4).await;
    let checkpoint = inventory_minimum(&r).await;
    let mut db = database(&r).await;
    crate::workspace::stock::inventory::deficit::verify_retained_deficit_lineage(
        &mut db,
        r.enrollment.input(),
        &r.fixture.crypto(),
        initial.attempt().operation_id(),
        OperationId::from_bytes([91; 32]),
    )
    .await;
    db.close().await.unwrap();
    assert_eq!(inventory_minimum(&r).await, checkpoint);
    let command = proposal(&r, &initial, amount(&terms, "1"), false).await;
    let amended = prepare_terms(&r, &command).await.unwrap();
    bound(bind(&r, &amended, 43).await.unwrap());
    retain(&r, &amended, recipient).await;
    installed(install(&r, &amended).await.unwrap());
    balances(&r, 80, 0, 0, 1, 4).await;
    let view = r
        .store
        .inspect_stock(
            r.binding.clone(),
            inventory_minimum(&r).await,
            pool(80),
            proof(&r),
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(view.installed_obligations().remaining().get(), 1);
    assert_eq!(view.installed_obligations().backed().get(), 1);
    assert_eq!(view.installed_obligations().deficit().get(), 0);
    let mut raw = database(&r).await;
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM stock_deficits")
            .fetch_one(&mut raw)
            .await
            .unwrap(),
        1
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM stock_obligation_changes")
            .fetch_one(&mut raw)
            .await
            .unwrap(),
        1
    );
    let crypto = r.fixture.crypto();
    let input = r.enrollment.input();
    let (authority, _, _, _) = crate::workspace::stock::read(&mut raw, input, &crypto)
        .await
        .unwrap();
    assert_eq!(authority.catalog, 20);
    let checkpoint = authority.inventory.unwrap();
    check_head(&mut raw, checkpoint).await.unwrap();
    for (table, change, foreign_key_violations) in [
        (
            "stock_deficits",
            "UPDATE stock_deficits SET operation_id=installation_id",
            0,
        ),
        (
            "stock_obligation_changes",
            "UPDATE stock_obligation_changes
             SET operation_id=(SELECT operation_id FROM stock_deficits)",
            0,
        ),
        (
            "stock_deficits",
            "UPDATE stock_deficits SET installation_id=zeroblob(32)",
            1,
        ),
        (
            "stock_obligation_changes",
            "UPDATE stock_obligation_changes SET installation_id=zeroblob(32)",
            1,
        ),
    ] {
        let mut transaction = raw.begin().await.unwrap();
        assert_eq!(
            sqlx::query(change)
                .execute(&mut *transaction)
                .await
                .unwrap()
                .rows_affected(),
            1,
            "{change}",
        );
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT count(*) FROM pragma_foreign_key_check(?)")
                .bind(table)
                .fetch_one(&mut *transaction)
                .await
                .unwrap(),
            foreign_key_violations,
            "{change}",
        );
        assert_eq!(
            check_head(&mut transaction, checkpoint).await,
            Err(WorkspaceError::RecoveryRequired),
            "{change}",
        );
        transaction.rollback().await.unwrap();
        check_head(&mut raw, checkpoint).await.unwrap();
    }
    raw.close().await.unwrap();
    r.store.close().await.unwrap();
}

#[tokio::test]
async fn changed_original_backing_before_first_signing_refuses_without_releasing_pending_claims() {
    let r = Rig::new().await;
    seed(&r, "10").await;
    let terms = inspect(&r).await.terms().clone();
    let command = command(&r, 90, false).await;
    consent(&r, &command).await;
    let initial = prepare(&r, &command).await.unwrap();
    bound(bind(&r, &initial, 42).await.unwrap());
    let recipient = peer(&r, &initial);
    retain(&r, &initial, recipient).await;
    installed(install(&r, &initial).await.unwrap());
    let command = proposal(&r, &initial, amount(&terms, "5"), false).await;
    let amended = prepare_terms(&r, &command).await.unwrap();
    physical(&r,serde_json::json!({"type":"stock.spoil","context":context(&r,91),"input":{"pool_id":pool(80),"expected_version":"4","amount":"6","reason":"loss while replacement remains unissued"}})).await;
    assert_eq!(
        bind(&r, &amended, 43).await.unwrap_err(),
        OperationError::StaleState
    );
    balances(&r, 80, 0, 2, 2, 5).await;
    r.store.close().await.unwrap();
}

#[tokio::test]
async fn failed_negative_installation_rolls_back_all_changes_and_retains_original_issued_evidence()
{
    let r = Rig::new().await;
    seed(&r, "10").await;
    let terms = inspect(&r).await.terms().clone();
    let command = command(&r, 90, false).await;
    consent(&r, &command).await;
    let initial = prepare(&r, &command).await.unwrap();
    bound(bind(&r, &initial, 42).await.unwrap());
    let recipient = peer(&r, &initial);
    retain(&r, &initial, recipient).await;
    installed(install(&r, &initial).await.unwrap());
    let command = proposal(&r, &initial, amount(&terms, "1"), false).await;
    let amended = prepare_terms(&r, &command).await.unwrap();
    bound(bind(&r, &amended, 43).await.unwrap());
    let evidence = retain(&r, &amended, recipient).await;
    let minimum = inventory_minimum(&r).await;
    let mut raw = database(&r).await;
    const COUNTS: &str = "SELECT
        (SELECT count(*) FROM stock_operations),
        (SELECT count(*) FROM stock_obligation_changes),
        (SELECT count(*) FROM stock_agreements),
        (SELECT count(*) FROM stock_publication_work)";
    let counts: (i64, i64, i64, i64) = sqlx::query_as(COUNTS).fetch_one(&mut raw).await.unwrap();
    for trigger in [
        "CREATE TRIGGER fault BEFORE INSERT ON stock_obligation_changes BEGIN SELECT RAISE(ABORT,'synthetic fault'); END",
        "CREATE TRIGGER fault BEFORE INSERT ON stock_obligation_changes BEGIN SELECT RAISE(IGNORE); END",
    ] {
        sqlx::raw_sql(trigger).execute(&mut raw).await.unwrap();
        assert_eq!(
            install(&r, &amended).await.unwrap_err(),
            OperationError::StorageFailure,
            "{trigger}"
        );
        assert_eq!(inventory_minimum(&r).await, minimum);
        balances(&r, 80, 7, 0, 3, 3).await;
        assert_eq!(
            sqlx::query_as::<_, (i64, i64, i64, i64)>(COUNTS)
                .fetch_one(&mut raw)
                .await
                .unwrap(),
            counts
        );
        sqlx::raw_sql("DROP TRIGGER fault")
            .execute(&mut raw)
            .await
            .unwrap();
    }
    let result = installed(install(&r, &amended).await.unwrap());
    assert_eq!(
        result
            .publication_work()
            .iter()
            .find(|work| work.recipient() == recipient)
            .unwrap()
            .evidence_digest(),
        Some(evidence.digest())
    );
    balances(&r, 80, 9, 0, 1, 4).await;
    raw.close().await.unwrap();
    r.store.close().await.unwrap();
}

#[tokio::test]
async fn changing_an_original_multi_pool_split_requires_explicit_complete_allocation() {
    let r = Rig::new().await;
    seed(&r, "10").await;
    let terms = inspect(&r).await.terms().clone();
    let initial = ready(&r).await;
    let recipient = peer(&r, &initial);
    retain(&r, &initial, recipient).await;
    installed(install(&r, &initial).await.unwrap());
    let command = proposal(&r, &initial, amount(&terms, "5"), false).await;
    assert_eq!(
        prepare_terms(&r, &command).await.unwrap_err(),
        OperationError::UnsupportedOperation
    );
    balances(&r, 80, 9, 0, 1, 3).await;
    balances(&r, 81, 8, 0, 2, 3).await;
    let mut wire: serde_json::Value = serde_json::from_slice(command.protected_wire()).unwrap();
    wire["context"]["operation_id"] = serde_json::json!(OperationId::from_bytes([111; 32]));
    let line = terms.lines()[0].id();
    wire["input"]["allocation"] = serde_json::json!({"type":"explicit","allocations":[{"line_id":line,"pool_id":pool(80),"quantity":{"amount":"2","unit":"each"},"expected_pool_version":"3"},{"line_id":line,"pool_id":pool(81),"quantity":{"amount":"3","unit":"each"},"expected_pool_version":"3"}]});
    let command = approved_terms_installation(wire);
    let amended = prepare_terms(&r, &command).await.unwrap();
    assert_eq!(amended.allocation_count(), 2);
    balances(&r, 80, 8, 1, 1, 4).await;
    balances(&r, 81, 7, 1, 2, 4).await;
    bound(bind(&r, &amended, 43).await.unwrap());
    retain(&r, &amended, recipient).await;
    installed(install(&r, &amended).await.unwrap());
    balances(&r, 80, 8, 0, 2, 5).await;
    balances(&r, 81, 7, 0, 3, 5).await;
    r.store.close().await.unwrap();
}

#[tokio::test]
async fn later_replacement_does_not_reuse_a_fully_released_original_draw() {
    let r = Rig::new().await;
    seed(&r, "10").await;
    let terms = inspect(&r).await.terms().clone();
    let original = ready(&r).await;
    let recipient = peer(&r, &original);
    retain(&r, &original, recipient).await;
    let initial_install = installed(install(&r, &original).await.unwrap());
    balances(&r, 80, 9, 0, 1, 3).await;
    balances(&r, 81, 8, 0, 2, 3).await;

    let reduction = proposal(&r, &original, amount(&terms, "1"), true).await;
    let mut wire: serde_json::Value = serde_json::from_slice(reduction.protected_wire()).unwrap();
    wire["input"]["allocation"] = serde_json::json!({
        "type": "explicit",
        "allocations": [{
            "line_id": terms.lines()[0].id(),
            "pool_id": pool(80),
            "quantity": {"amount": "1", "unit": "each"},
            "expected_pool_version": "3",
        }],
    });
    let reduced = prepare_terms(&r, &approved_terms_installation(wire))
        .await
        .unwrap();
    assert_eq!(reduced.allocation_count(), 0);
    bound(bind(&r, &reduced, 43).await.unwrap());
    retain(&r, &reduced, recipient).await;
    let reduced_install = installed(install(&r, &reduced).await.unwrap());
    balances(&r, 80, 9, 0, 1, 3).await;
    balances(&r, 81, 10, 0, 0, 4).await;

    // The reduction advances the buyer's author chain once and the seller's
    // twice, through the authorization and the installed commitment.
    let increase =
        proposal_for_sequence(&r, &reduced, amount(&terms, "2"), false, 111, [3, 4]).await;
    let final_preparation = prepare_terms(&r, &increase).await.unwrap();
    assert_eq!(final_preparation.allocation_count(), 1);
    balances(&r, 80, 8, 1, 1, 4).await;
    balances(&r, 81, 10, 0, 0, 4).await;
    bound(bind(&r, &final_preparation, 44).await.unwrap());
    retain(&r, &final_preparation, recipient).await;
    let final_install = installed(install(&r, &final_preparation).await.unwrap());
    balances(&r, 80, 8, 0, 2, 5).await;
    balances(&r, 81, 10, 0, 0, 4).await;
    assert_eq!(
        final_install.record_id(),
        final_preparation.rumor().record_id()
    );

    let mut connection = database(&r).await;
    let agreements: Vec<(i64, Vec<u8>)> = sqlx::query_as(
        "SELECT commit_sequence, record_id FROM stock_agreements WHERE order_id=? ORDER BY commit_sequence",
    )
    .bind(final_install.order_id().as_bytes().as_slice())
    .fetch_all(&mut connection)
    .await
    .unwrap();
    assert_eq!(
        agreements,
        vec![
            (1, initial_install.record_id().as_bytes().to_vec()),
            (2, reduced_install.record_id().as_bytes().to_vec()),
            (3, final_install.record_id().as_bytes().to_vec()),
        ]
    );
    connection.close().await.unwrap();
    r.store.close().await.unwrap();
}
