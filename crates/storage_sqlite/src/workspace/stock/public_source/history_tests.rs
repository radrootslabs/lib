//! Real NIP59/NIP44 source admission and actual native causal coverage. The
//! independent producer does not call a Radroots record/envelope constructor.
use super::*;
#[path = "acceptance_tests.rs"]
mod acceptance;
#[path = "request_tests.rs"]
mod requests;
use radroots_domain::{
    RecordId, SourceId,
    causal::{CausalReadiness, CausalScope},
};
use radroots_nostr::{commerce, key::SecretKey, signing::LocalSigner};
use radroots_signing::{provider::ProviderCall, request::CancellationSignal};
use radroots_storage::workspace::seller_stock::StockSourceCheckpointRef;
use std::num::NonZeroU64;

fn data() -> serde_json::Value {
    serde_json::from_str(include_str!(
        "../../../../tests/fixtures/stock_history.v1.json"
    ))
    .unwrap()
}
fn scope() -> CausalScope {
    let value = data();
    let value = &value["scope"];
    CausalScope::new(
        value["thread"].as_str().unwrap().parse().unwrap(),
        value["order"].as_str().unwrap().parse().unwrap(),
        value["buyer"].as_str().unwrap().parse().unwrap(),
        value["seller"].as_str().unwrap().parse().unwrap(),
    )
    .unwrap()
}
fn identity(name: &str) -> RecordId {
    data()[name].as_str().unwrap().parse().unwrap()
}
fn source(name: &str) -> SourceId {
    SourceId::from_bytes(identity(name).into_bytes())
}
async fn capture_source(r: &Rig, name: &str) -> StockSourceCapture {
    let fixture = data();
    let row = fixture["sources"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["name"] == name)
        .unwrap();
    let signer = LocalSigner::with_clock(
        SecretKey::parse(&format!(
            "{:064x}",
            row["recipient_scalar"].as_u64().unwrap()
        ))
        .unwrap(),
        || Ok(1000),
    )
    .unwrap();
    assert_eq!(signer.public_key(), r.enrollment.input().participant());
    let call = ProviderCall::new(
        signer.public_key(),
        NonZeroU64::new(2000).unwrap(),
        CancellationSignal::new(),
    );
    let opened = commerce::open(&signer, call, row["raw_wrap"].as_str().unwrap())
        .await
        .unwrap();
    let capture = StockSourceCapture::prepare(
        SellerAuthoritySelection::from_attachment(r.enrollment.input()),
        &opened,
    )
    .unwrap();
    let expected = if name == "chat" || name == "future_commerce" {
        StockSourceProfile::Unsupported
    } else {
        StockSourceProfile::Known
    };
    assert_eq!(capture.profile(), expected, "{name}");
    capture
}

async fn retain(r: &Rig, name: &str) {
    let capture = capture_source(r, name).await;
    let (minimum, _, _) = minima(r).await;
    assert!(matches!(
        r.store
            .retain_stock_source(r.binding.clone(), minimum, &capture, r.enrollment.proof())
            .await
            .unwrap(),
        StockSourceOutcome::Committed(_)
    ));
}
async fn minima(
    r: &Rig,
) -> (
    StockSourceCheckpointRef,
    StockListingCheckpointRef,
    radroots_storage::inventory::InventoryCheckpointRef,
) {
    let current = r
        .store
        .stock_authority(r.enrollment.input().clone(), r.enrollment.proof())
        .await
        .unwrap();
    (
        current.source_checkpoint().unwrap(),
        current.listing_checkpoint().unwrap(),
        current.inventory_checkpoint().unwrap(),
    )
}
async fn history(r: &Rig) -> StockHistorySnapshot {
    let (private, public, inventory) = minima(r).await;
    r.store
        .stock_order_history(
            r.binding.clone(),
            inventory,
            private,
            public,
            scope(),
            r.enrollment.proof(),
        )
        .await
        .unwrap()
}
async fn base(r: &Rig) {
    assert_eq!(
        data()["listing_raw"].as_str().unwrap(),
        vector("listing_fixed")
    );
    r.retain(&r.capture("listing_fixed")).await;
    for name in ["request", "quote", "chat"] {
        retain(r, name).await;
    }
}

#[tokio::test]
async fn all_independent_sources_have_their_exact_original_authenticated_profile_disposition() {
    let r = Rig::new().await;
    let fixture = data();
    for row in fixture["sources"].as_array().unwrap() {
        retain(&r, row["name"].as_str().unwrap()).await;
    }
    r.store.close().await.unwrap();
}

#[tokio::test]
async fn independent_stock_owners_refuse_each_others_captures_bindings_and_enrollments() {
    let owner = Rig::new().await;
    let other = Rig::new().await;
    assert_eq!(
        owner.binding.actor().participant(),
        other.binding.actor().participant()
    );
    assert_ne!(
        owner.binding.input().workspace_id(),
        other.binding.input().workspace_id()
    );
    base(&owner).await;
    base(&other).await;
    let (private, public, inventory) = minima(&owner).await;
    let other_checkpoints = minima(&other).await;
    let foreign_listing = other.capture("listing_fixed");
    let foreign_source = capture_source(&other, "request").await;
    let owner_proof = owner.enrollment.proof();
    let foreign_proof = other.enrollment.proof();

    assert_eq!(
        owner
            .store
            .retain_stock_listing(owner.binding.clone(), public, &foreign_listing, owner_proof)
            .await
            .err(),
        Some(OperationError::Unauthorized)
    );
    assert_eq!(
        owner
            .store
            .retain_stock_source(owner.binding.clone(), private, &foreign_source, owner_proof)
            .await
            .err(),
        Some(OperationError::Unauthorized)
    );
    assert_eq!(
        owner
            .store
            .stock_listing_head(
                other.binding.clone(),
                public,
                foreign_listing.listing_revision().coordinate(),
                foreign_proof,
            )
            .await
            .err(),
        Some(OperationError::Unauthorized)
    );
    assert_eq!(
        owner
            .store
            .stock_order_history(
                other.binding.clone(),
                inventory,
                private,
                public,
                scope(),
                foreign_proof,
            )
            .await
            .err(),
        Some(OperationError::Unauthorized)
    );
    let child = StockGrantEnrollment::prepare(
        &SellerAuthoritySelection::from_attachment(other.enrollment.input()),
        "separate-stock-device".into(),
        UnixSeconds::new(250).unwrap(),
        StockGrantScope::full_inventory(),
    )
    .unwrap();
    assert_eq!(
        owner
            .store
            .enroll_stock_grant(other.binding.clone(), inventory, foreign_proof, &child)
            .await,
        Err(WorkspaceError::WrongNamespace)
    );
    assert_eq!(
        owner
            .store
            .enroll_stock_grant(owner.binding.clone(), inventory, owner_proof, &child)
            .await,
        Err(WorkspaceError::Unauthorized)
    );

    assert_eq!(minima(&owner).await, (private, public, inventory));
    assert_eq!(minima(&other).await, other_checkpoints);
    for workspace in [owner, other] {
        assert_eq!(
            history(&workspace).await.analysis().readiness(),
            CausalReadiness::Complete
        );
        workspace.store.close().await.unwrap();
    }
}

#[tokio::test]
async fn retained_private_source_requires_consistent_manifest_and_index() {
    let r = Rig::new().await;
    base(&r).await;
    let before = minima(&r).await;
    let mut raw = database(&r).await;
    Box::pin(crate::workspace::stock::source::verify_retained_metadata(
        &mut raw,
        r.enrollment.input(),
        &r.fixture.crypto(),
        identity("quote"),
    ))
    .await;
    raw.close().await.unwrap();
    assert_eq!(minima(&r).await, before);
    assert_eq!(
        history(&r).await.analysis().readiness(),
        CausalReadiness::Complete
    );
    r.store.close().await.unwrap();
}

#[tokio::test]
async fn private_source_requires_each_original_write_and_retries_the_same_capture() {
    const COUNTS: &str = "SELECT
        (SELECT count(*) FROM stock_source_records),
        (SELECT count(*) FROM stock_source_evidence),
        (SELECT count(*) FROM stock_source_parts)";
    let r = Rig::new().await;
    retain(&r, "quote").await;
    let captured = capture_source(&r, "request").await;
    let before = minima(&r).await;
    let mut raw = database(&r).await;
    let counts: (i64, i64, i64) = sqlx::query_as(COUNTS).fetch_one(&mut raw).await.unwrap();
    for trigger in [
        "CREATE TRIGGER fault BEFORE INSERT ON stock_source_parts WHEN NEW.role=2 BEGIN SELECT RAISE(IGNORE); END",
        "CREATE TRIGGER fault BEFORE INSERT ON stock_source_records BEGIN SELECT RAISE(IGNORE); END",
        "CREATE TRIGGER fault BEFORE INSERT ON stock_source_evidence BEGIN SELECT RAISE(IGNORE); END",
    ] {
        sqlx::raw_sql(trigger).execute(&mut raw).await.unwrap();
        assert_eq!(
            r.store
                .retain_stock_source(r.binding.clone(), before.0, &captured, r.enrollment.proof())
                .await,
            Err(OperationError::StorageFailure),
            "{trigger}"
        );
        assert_eq!(minima(&r).await, before);
        assert_eq!(
            sqlx::query_as::<_, (i64, i64, i64)>(COUNTS)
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
    raw.close().await.unwrap();
    let StockSourceOutcome::Committed(receipt) = r
        .store
        .retain_stock_source(r.binding.clone(), before.0, &captured, r.enrollment.proof())
        .await
        .unwrap()
    else {
        panic!("exact private source retry must commit");
    };
    assert_eq!(receipt.transaction_id(), captured.transaction_id());
    assert_eq!(receipt.envelope_id(), captured.envelope_id());
    assert_eq!(receipt.record_id(), captured.record_id());
    let retained = r
        .store
        .stock_source(
            r.binding.clone(),
            receipt.checkpoint(),
            captured.envelope_id(),
            r.enrollment.proof(),
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(retained.receipt(), &receipt);
    r.store.close().await.unwrap();
}

#[tokio::test]
async fn seller_order_chain_begins_separately_from_the_original_null_order_quote() {
    let r = Rig::new().await;
    base(&r).await;
    retain(&r, "decline").await;
    let result = history(&r).await;
    assert_eq!(result.analysis().readiness(), CausalReadiness::Complete);
    assert_eq!(result.analysis().quote_head(), Some(identity("quote")));
    assert_eq!(result.analysis().seller_head(), Some(identity("decline")));
    assert_eq!(result.analysis().buyer_head(), Some(identity("request")));
    r.store.close().await.unwrap();
}

#[tokio::test]
async fn real_original_missing_sources_become_complete_only_after_exact_history_arrives_and_reopen_retains_it()
 {
    let mut r = Rig::new().await;
    retain(&r, "request").await;
    let missing = history(&r).await;
    assert!(missing.checkpoint().is_none());
    assert_eq!(
        missing.analysis().readiness(),
        CausalReadiness::MissingHistory
    );
    let mut expected = vec![source("listing_id"), source("quote")];
    expected.sort();
    assert_eq!(missing.analysis().missing(), expected);
    retain(&r, "quote").await;
    retain(&r, "chat").await;
    assert_eq!(
        history(&r).await.analysis().missing(),
        [source("listing_id")]
    );
    r.retain(&r.capture("listing_fixed")).await;
    let before = minima(&r).await;
    let complete = history(&r).await;
    let coverage = complete.checkpoint().unwrap().clone();
    assert_eq!(coverage.sequence().get(), 4);
    assert_eq!(complete.analysis().readiness(), CausalReadiness::Complete);
    assert_eq!(complete.analysis().buyer_head(), Some(identity("request")));
    assert_eq!(complete.analysis().quote_head(), Some(identity("quote")));
    assert_eq!(complete.analysis().seller_head(), None);
    assert_eq!(complete.known_records(), 2);
    assert_eq!(complete.source_checkpoint(), before.0);
    assert_eq!(complete.listing_checkpoint(), before.1);
    assert_eq!(complete.observed_at().get(), 150);
    assert_eq!(minima(&r).await, before);
    retain(&r, "request_rewrapped").await;
    retain(&r, "unrelated").await;
    assert_eq!(history(&r).await.checkpoint(), Some(&coverage));
    assert_eq!(history(&r).await.analysis(), complete.analysis());
    assert_eq!(history(&r).await.known_records(), 2);
    r.store.close().await.unwrap();
    r.store = NativeWorkspace::open_seller_stock(
        &r.path,
        r.enrollment.input().clone(),
        r.fixture.crypto(),
        r.clock.clone(),
    )
    .await
    .unwrap();
    assert_eq!(history(&r).await.analysis(), complete.analysis());
    r.store.close().await.unwrap();
}

#[tokio::test]
async fn actual_withdrawal_and_authenticated_author_fork_are_exposed_without_timestamp_winners_or_inventory_effects()
 {
    let r = Rig::new().await;
    base(&r).await;
    let stock = r
        .store
        .stock_authority(r.enrollment.input().clone(), r.enrollment.proof())
        .await
        .unwrap()
        .inventory_checkpoint();
    let original_coverage = history(&r).await.checkpoint().unwrap().clone();
    retain(&r, "withdrawal").await;
    let withdrawal = history(&r).await;
    assert_ne!(
        withdrawal.checkpoint().unwrap().digest(),
        original_coverage.digest()
    );
    assert_eq!(withdrawal.analysis().readiness(), CausalReadiness::Complete);
    assert_eq!(
        withdrawal.analysis().buyer_head(),
        Some(identity("withdrawal"))
    );
    retain(&r, "buyer_fork").await;
    let fork = history(&r).await;
    assert!(fork.checkpoint().is_none());
    assert_eq!(fork.analysis().readiness(), CausalReadiness::Conflicted);
    assert_eq!(fork.analysis().buyer_head(), Some(identity("request")));
    let mut expected = vec![identity("withdrawal"), identity("buyer_fork")];
    expected.sort();
    assert_eq!(fork.analysis().conflicts(), expected);
    assert_eq!(
        r.store
            .stock_authority(r.enrollment.input().clone(), r.enrollment.proof())
            .await
            .unwrap()
            .inventory_checkpoint(),
        stock
    );
    r.store.close().await.unwrap();
}

#[tokio::test]
async fn actual_missing_and_wrong_predecessors_do_not_manufacture_genesis_or_cross_quote_author_scope()
 {
    for name in ["missing_predecessor", "wrong_predecessor"] {
        let r = Rig::new().await;
        base(&r).await;
        retain(&r, name).await;
        let result = history(&r).await;
        assert_eq!(result.analysis().buyer_head(), Some(identity("request")));
        if name == "missing_predecessor" {
            assert_eq!(
                result.analysis().readiness(),
                CausalReadiness::MissingHistory
            );
            assert_eq!(result.analysis().missing(), [source("missing")]);
        } else {
            assert_eq!(result.analysis().readiness(), CausalReadiness::Conflicted);
            assert_eq!(result.analysis().conflicts().len(), 1);
        }
        r.store.close().await.unwrap();
    }
}

#[tokio::test]
async fn ordinary_chat_is_a_source_but_uninterpretable_authenticated_commerce_blocks_the_pair() {
    let r = Rig::new().await;
    base(&r).await;
    assert_eq!(
        history(&r).await.analysis().readiness(),
        CausalReadiness::Complete
    );
    retain(&r, "future_commerce").await;
    let result = history(&r).await;
    assert_eq!(
        result.analysis().readiness(),
        CausalReadiness::Uninterpreted
    );
    assert_eq!(result.analysis().uninterpreted().len(), 1);
    assert!(result.checkpoint().is_none());
    assert!(result.analysis().missing().is_empty());
    assert_eq!(result.analysis().buyer_head(), Some(identity("request")));
    r.store.close().await.unwrap();
}

#[tokio::test]
async fn retained_private_history_requires_exact_rumor_parts() {
    let r = Rig::new().await;
    base(&r).await;
    let before = minima(&r).await;
    let mut raw = database(&r).await;
    Box::pin(
        crate::workspace::stock::source::history::verify_retained_rumor_parts(
            &mut raw,
            r.enrollment.input(),
            &r.fixture.crypto(),
        ),
    )
    .await;
    raw.close().await.unwrap();
    assert_eq!(minima(&r).await, before);
    assert_eq!(
        history(&r).await.analysis().readiness(),
        CausalReadiness::Complete
    );
    r.store.close().await.unwrap();
}

#[tokio::test]
async fn physical_grants_and_forked_source_acknowledgments_cannot_read_private_history() {
    let r = Rig::new().await;
    base(&r).await;
    let old = minima(&r).await;
    let inventory = r
        .store
        .stock_authority(r.enrollment.input().clone(), r.enrollment.proof())
        .await
        .unwrap()
        .inventory_checkpoint()
        .unwrap();
    let child = StockGrantEnrollment::prepare(
        &SellerAuthoritySelection::from_attachment(r.enrollment.input()),
        "physical".into(),
        UnixSeconds::new(290).unwrap(),
        StockGrantScope::full_inventory(),
    )
    .unwrap();
    assert!(matches!(
        r.store
            .enroll_stock_grant(r.binding.clone(), inventory, r.enrollment.proof(), &child)
            .await
            .unwrap(),
        StockGrantOutcome::Committed(_)
    ));
    let child_binding = r
        .store
        .authenticate(child.input().clone(), child.proof())
        .await
        .unwrap();
    let current = minima(&r).await;
    assert_eq!(
        r.store
            .stock_order_history(
                child_binding,
                current.2,
                current.0,
                current.1,
                scope(),
                child.proof()
            )
            .await
            .unwrap_err()
            .code(),
        "unauthorized"
    );
    assert_eq!(
        r.store
            .stock_order_history(
                r.binding.clone(),
                old.2,
                old.0,
                old.1,
                scope(),
                r.enrollment.proof()
            )
            .await
            .unwrap_err()
            .code(),
        "stale_checkpoint"
    );
    let fork = StockSourceCheckpointRef::from_host_metadata(
        r.enrollment.input().authority(),
        current.0.revision(),
        Some(radroots_domain::CheckpointDigest::from_bytes([0x44; 32])),
    )
    .unwrap()
    .with_optional_authorization(current.0.authorization());
    assert_eq!(
        r.store
            .stock_order_history(
                r.binding.clone(),
                current.2,
                fork,
                current.1,
                scope(),
                r.enrollment.proof()
            )
            .await
            .unwrap_err()
            .code(),
        "stale_checkpoint"
    );
    assert_eq!(
        history(&r).await.analysis().readiness(),
        CausalReadiness::Complete
    );
    r.store.close().await.unwrap();
}

#[tokio::test]
async fn causal_reads_recheck_real_canonical_rumor_and_listing_rows_after_successful_provider_opening()
 {
    for (schema, statement) in [
        (
            "radroots.seller_stock.source_record.v1",
            "UPDATE stock_source_records SET protected=randomblob(length(protected)) WHERE record_id=?",
        ),
        (
            "radroots.seller_stock.source_part.v1",
            "UPDATE stock_source_parts SET protected=randomblob(length(protected)) WHERE role=2 AND envelope_id=?",
        ),
        (
            "radroots.seller_stock.public_source_part.v1",
            "UPDATE stock_public_parts SET protected=randomblob(length(protected)) WHERE event_id=?",
        ),
    ] {
        let mut r = Rig::new().await;
        base(&r).await;
        let provider = reopen(&mut r).await;
        let (private, public, inventory) = minima(&r).await;
        let mut raw = database(&r).await;
        provider.gate.arm(Direction::Unwrap, schema, 0);
        let mut future = Box::pin(r.store.stock_order_history(
            r.binding.clone(),
            inventory,
            private,
            public,
            scope(),
            r.enrollment.proof(),
        ));
        assert!(futures::poll!(future.as_mut()).is_pending());
        provider.gate.entered();
        let key = match schema {
            "radroots.seller_stock.source_record.v1" => identity("request").into_bytes().to_vec(),
            "radroots.seller_stock.source_part.v1" => {
                let fixture = data();
                let row = fixture["sources"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|row| row["name"] == "chat")
                    .unwrap();
                let outer: serde_json::Value =
                    serde_json::from_str(row["raw_wrap"].as_str().unwrap()).unwrap();
                outer["id"]
                    .as_str()
                    .unwrap()
                    .parse::<EnvelopeEventId>()
                    .unwrap()
                    .into_bytes()
                    .to_vec()
            }
            _ => identity("listing_id").into_bytes().to_vec(),
        };
        assert_eq!(
            sqlx::query(statement)
                .bind(key)
                .execute(&mut raw)
                .await
                .unwrap()
                .rows_affected(),
            1
        );
        provider.gate.release();
        assert_eq!(future.await.unwrap_err().code(), "recovery_required");
        raw.close().await.unwrap();
        r.store.close().await.unwrap();
    }
}

#[tokio::test]
async fn causal_snapshot_reports_the_actual_final_checked_time_and_rejects_expiry_after_provider_io()
 {
    for at in [152, 299, 300] {
        let mut r = Rig::new().await;
        base(&r).await;
        let provider = reopen(&mut r).await;
        let (private, public, inventory) = minima(&r).await;
        r.clock.0.store(155, Ordering::SeqCst);
        provider.gate.arm(
            Direction::Unwrap,
            "radroots.seller_stock.public_source_part.v1",
            0,
        );
        let mut future = Box::pin(r.store.stock_order_history(
            r.binding.clone(),
            inventory,
            private,
            public,
            scope(),
            r.enrollment.proof(),
        ));
        assert!(futures::poll!(future.as_mut()).is_pending());
        provider.gate.entered();
        r.clock.0.store(at, Ordering::SeqCst);
        provider.gate.release();
        let result = future.await;
        match at {
            152 => {
                assert_eq!(
                    result.unwrap_err(),
                    OperationError::Workspace(WorkspaceError::Unavailable)
                );
                assert_eq!(minima(&r).await, (private, public, inventory));
                r.clock.0.store(155, Ordering::SeqCst);
                let snapshot = history(&r).await;
                assert_eq!(snapshot.observed_at().get(), 155);
                assert_eq!(snapshot.analysis().readiness(), CausalReadiness::Complete);
            }
            299 => assert_eq!(result.unwrap().observed_at().get(), 299),
            _ => assert_eq!(result.unwrap_err().code(), "grant_expired"),
        }
        r.store.close().await.unwrap();
    }
}

#[tokio::test]
async fn observer_loss_does_not_abandon_admitted_history_work_or_release_the_owner_early() {
    let mut r = Rig::new().await;
    base(&r).await;
    let provider = reopen(&mut r).await;
    let (private, public, inventory) = minima(&r).await;
    provider.gate.arm(
        Direction::Unwrap,
        "radroots.seller_stock.public_source_part.v1",
        0,
    );
    let mut future = Box::pin(r.store.stock_order_history(
        r.binding.clone(),
        inventory,
        private,
        public,
        scope(),
        r.enrollment.proof(),
    ));
    assert!(futures::poll!(future.as_mut()).is_pending());
    provider.gate.entered();
    drop(future);
    assert!(matches!(
        NativeWorkspace::open_seller_stock(
            &r.path,
            r.enrollment.input().clone(),
            r.fixture.crypto(),
            r.clock.clone()
        )
        .await,
        Err(WorkspaceError::WriterActive)
    ));
    provider.gate.release();
    r.store.close().await.unwrap();
    r.store = NativeWorkspace::open_seller_stock(
        &r.path,
        r.enrollment.input().clone(),
        r.fixture.crypto(),
        r.clock.clone(),
    )
    .await
    .unwrap();
    assert_eq!(
        history(&r).await.analysis().readiness(),
        CausalReadiness::Complete
    );
    assert_eq!(minima(&r).await, (private, public, inventory));
    r.store.close().await.unwrap();
}

#[tokio::test]
async fn private_source_ancestry_distinguishes_observed_targets_from_absence() {
    use crate::workspace::stock::{
        self,
        source::checkpoint::{Target, authenticate},
    };
    use sha2::{Digest, Sha256};

    let r = Rig::new().await;
    let initial = minima(&r).await.0;
    let request = capture_source(&r, "request").await;
    retain(&r, "request").await;
    let first = minima(&r).await.0;
    let chat = capture_source(&r, "chat").await;
    retain(&r, "chat").await;
    let second = minima(&r).await.0;
    retain(&r, "quote").await;
    let current = minima(&r).await.0;
    let request = r
        .store
        .stock_source(
            r.binding.clone(),
            current,
            request.envelope_id(),
            r.enrollment.proof(),
        )
        .await
        .unwrap()
        .unwrap();
    let record = request.receipt().record_id().unwrap();
    let record_digest = Sha256::digest(request.protected_canonical_record().unwrap()).into();
    let mut raw = database(&r).await;
    let input = r.enrollment.input();
    let crypto = r.fixture.crypto();
    let (authority, _, _, _) = stock::read(&mut raw, input, &crypto).await.unwrap();
    let checkpoint = authority.sources.unwrap();
    assert_eq!(checkpoint.revision, current.revision());

    let protected: Vec<u8> =
        sqlx::query_scalar("SELECT protected FROM stock_source_evidence WHERE revision=?")
            .bind(i64::try_from(second.revision().get()).unwrap())
            .fetch_one(&mut raw)
            .await
            .unwrap();
    let observed_chat = (
        second.revision(),
        second.head().unwrap(),
        Sha256::digest(&protected).into(),
    );
    let absent_envelope = EnvelopeEventId::from_bytes([0; 32]);
    let absent_record = RecordId::from_bytes([0; 32]);
    for target in [
        Target::Minimum(initial),
        Target::Minimum(first),
        Target::Minimum(current),
        Target::Envelope(chat.envelope_id(), Some(observed_chat)),
        Target::Record(record, Some(record_digest)),
        Target::Envelope(absent_envelope, None),
        Target::Record(absent_record, None),
    ] {
        authenticate(&mut raw, input, &crypto, checkpoint, target)
            .await
            .unwrap()
            .confirm(&mut raw)
            .await
            .unwrap();
    }

    for target in [
        Target::Envelope(chat.envelope_id(), None),
        Target::Record(record, None),
        Target::Envelope(absent_envelope, Some(observed_chat)),
        Target::Record(absent_record, Some(record_digest)),
    ] {
        assert!(matches!(
            authenticate(&mut raw, input, &crypto, checkpoint, target).await,
            Err(OperationError::RecoveryRequired)
        ));
    }

    let future = StockSourceCheckpointRef::from_host_metadata(
        current.authority(),
        Sequence::new(current.revision().get() + 1).unwrap(),
        current.head(),
    )
    .unwrap();
    assert!(matches!(
        authenticate(
            &mut raw,
            input,
            &crypto,
            checkpoint,
            Target::Minimum(future)
        )
        .await,
        Err(OperationError::Workspace(WorkspaceError::StaleCheckpoint))
    ));
    raw.close().await.unwrap();
    r.store.close().await.unwrap();
}

#[tokio::test]
async fn private_source_ancestry_confirmation_requires_all_original_rows_and_fields() {
    use crate::workspace::stock::{
        self,
        source::checkpoint::{Target, authenticate},
    };

    let r = Rig::new().await;
    let initial = minima(&r).await.0;
    retain(&r, "request").await;
    retain(&r, "chat").await;
    retain(&r, "quote").await;
    let mut raw = database(&r).await;
    let input = r.enrollment.input();
    let crypto = r.fixture.crypto();
    let (authority, _, _, _) = stock::read(&mut raw, input, &crypto).await.unwrap();
    let witness = authenticate(
        &mut raw,
        input,
        &crypto,
        authority.sources.unwrap(),
        Target::Minimum(initial),
    )
    .await
    .unwrap();
    witness.confirm(&mut raw).await.unwrap();

    sqlx::query("PRAGMA ignore_check_constraints=ON")
        .execute(&mut raw)
        .await
        .unwrap();
    for change in [
        "DELETE FROM stock_source_evidence WHERE revision=1",
        "UPDATE stock_source_evidence SET envelope_id=zeroblob(31) WHERE revision=1",
        "UPDATE stock_source_evidence SET record_id=zeroblob(31) WHERE revision=1",
        "UPDATE stock_source_evidence SET transaction_id=zeroblob(31) WHERE revision=1",
        "UPDATE stock_source_evidence SET chain_head=zeroblob(31) WHERE revision=1",
        "UPDATE stock_source_evidence SET protected=zeroblob(0) WHERE revision=1",
        "UPDATE stock_source_evidence SET transaction_id=zeroblob(32) WHERE revision=1",
    ] {
        sqlx::query("SAVEPOINT changed_source")
            .execute(&mut raw)
            .await
            .unwrap();
        assert_eq!(
            sqlx::query(change)
                .execute(&mut raw)
                .await
                .unwrap()
                .rows_affected(),
            1
        );
        assert_eq!(
            witness.confirm(&mut raw).await,
            Err(OperationError::RecoveryRequired)
        );
        sqlx::raw_sql("ROLLBACK TO changed_source; RELEASE changed_source")
            .execute(&mut raw)
            .await
            .unwrap();
        witness.confirm(&mut raw).await.unwrap();
    }
    sqlx::query("PRAGMA ignore_check_constraints=OFF")
        .execute(&mut raw)
        .await
        .unwrap();
    raw.close().await.unwrap();
    r.store.close().await.unwrap();
}

#[tokio::test]
async fn retained_source_counts_require_exact_revisions_head_and_material() {
    use crate::workspace::stock;

    let r = Rig::new().await;
    base(&r).await;
    let mut raw = database(&r).await;
    let crypto = r.fixture.crypto();
    let (authority, _, _, _) = stock::read(&mut raw, r.enrollment.input(), &crypto)
        .await
        .unwrap();
    let checkpoint = authority.sources.unwrap();
    assert_eq!(checkpoint.revision.get(), 3);
    stock::check_source_counts(&mut raw, checkpoint)
        .await
        .unwrap();

    for statement in [
        "UPDATE stock_source_evidence SET revision=4 WHERE revision=3",
        "UPDATE stock_source_evidence SET chain_head=zeroblob(32) WHERE revision=3",
        "DELETE FROM stock_source_records
         WHERE record_id=(SELECT record_id FROM stock_source_evidence WHERE revision=1)",
        "DELETE FROM stock_source_parts WHERE role=2 AND part=0
         AND envelope_id=(SELECT envelope_id FROM stock_source_evidence WHERE revision=3)",
    ] {
        let mut tx = raw.begin().await.unwrap();
        let changed = sqlx::query(statement).execute(&mut *tx).await.unwrap();
        assert_eq!(changed.rows_affected(), 1);
        assert_eq!(
            stock::check_source_counts(&mut tx, checkpoint).await,
            Err(WorkspaceError::RecoveryRequired)
        );
        tx.rollback().await.unwrap();
        stock::check_source_counts(&mut raw, checkpoint)
            .await
            .unwrap();
    }
    assert_eq!(
        history(&r).await.analysis().readiness(),
        CausalReadiness::Complete
    );
    raw.close().await.unwrap();
    r.store.close().await.unwrap();
}
