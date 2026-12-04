//! Real native observation persistence over independent signed inputs. A
//! selected head remains observation evidence, never business permission.
use super::*;
use crate::workspace::tests::{CryptoFixture, participant};
use radroots_domain::{PublicKey, Sequence, UnixSeconds};
use radroots_storage::{
    command::OperationError, workspace::seller_stock::StockListingCheckpointRef,
};
use std::sync::atomic::{AtomicU64, Ordering};
#[path = "test_provider.rs"]
mod provider;

struct Clock(AtomicU64);
impl WorkspaceClock for Clock {
    fn now(&self) -> Result<UnixSeconds, WorkspaceError> {
        UnixSeconds::new(self.0.load(Ordering::SeqCst)).map_err(|_| WorkspaceError::Unavailable)
    }
}
fn vectors() -> serde_json::Value {
    serde_json::from_str(include_str!(
        "../../../../tests/fixtures/stock_public_sources.v1.json"
    ))
    .unwrap()
}
fn vector(name: &str) -> String {
    vectors()["vectors"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["name"] == name)
        .unwrap()["raw"]
        .as_str()
        .unwrap()
        .into()
}
struct Rig {
    catalog: i64,
    fixture: CryptoFixture,
    path: std::path::PathBuf,
    store: NativeWorkspace,
    enrollment: StockEnrollment,
    binding: WorkspaceBinding,
    clock: Arc<Clock>,
}
impl Rig {
    async fn new() -> Self {
        Self::with_catalog(super::super::schema::CURRENT).await
    }
    async fn with_catalog(catalog: i64) -> Self {
        let fixture = CryptoFixture::new();
        let path = fixture.root().join("public-sources");
        let owner = PublicKey::from_hex(vectors()["author"].as_str().unwrap()).unwrap();
        let clock = Arc::new(Clock(AtomicU64::new(150)));
        let enrollment = StockEnrollment::prepare(
            SellerStockConfig::new(
                owner,
                participant(),
                "public-source-owner",
                UnixSeconds::new(300).unwrap(),
            )
            .unwrap(),
            clock.as_ref(),
        )
        .unwrap();
        let store = if catalog == super::super::schema::CURRENT {
            NativeWorkspace::initialize_seller_stock(
                &path,
                &enrollment,
                fixture.crypto(),
                clock.clone(),
            )
            .await
            .unwrap()
        } else {
            super::super::tests::literal_enrollment_catalog(&fixture, &path, catalog, &enrollment)
                .await;
            NativeWorkspace::open_seller_stock(
                &path,
                enrollment.input().clone(),
                fixture.crypto(),
                clock.clone(),
            )
            .await
            .unwrap()
        };
        let binding = store
            .authenticate(enrollment.input().clone(), enrollment.proof())
            .await
            .unwrap();
        Self {
            catalog,
            fixture,
            path,
            store,
            enrollment,
            binding,
            clock,
        }
    }
    fn authority_schema(&self) -> &'static str {
        crate::workspace::stock::tests::catalog_authority_schema(self.catalog)
    }
    fn capture_raw(&self, raw: &str) -> StockListingCapture {
        let mut observed = ObservedHead::listing(
            self.enrollment.input().participant(),
            vectors()["d"].as_str().unwrap(),
        )
        .unwrap();
        observed.observe(raw).unwrap();
        StockListingCapture::prepare(
            SellerAuthoritySelection::from_attachment(self.enrollment.input()),
            &observed,
        )
        .unwrap()
    }
    fn capture(&self, name: &str) -> StockListingCapture {
        self.capture_raw(&vector(name))
    }
    async fn minimum(&self) -> StockListingCheckpointRef {
        self.store
            .stock_authority(self.enrollment.input().clone(), self.enrollment.proof())
            .await
            .unwrap()
            .listing_checkpoint()
            .unwrap()
    }
    async fn retain(&self, capture: &StockListingCapture) -> StockListingReceipt {
        committed(
            self.store
                .retain_stock_listing(
                    self.binding.clone(),
                    self.minimum().await,
                    capture,
                    self.enrollment.proof(),
                )
                .await
                .unwrap(),
        )
    }
}
fn committed(value: StockListingOutcome) -> StockListingReceipt {
    match value {
        StockListingOutcome::Committed(value) => *value,
        _ => panic!("retention must confirm"),
    }
}

#[tokio::test]
async fn native_original_observation_reopens_and_deduplicates_transport_encodings_without_replacement()
 {
    let r = Rig::new().await;
    let capture = r.capture("listing_fixed");
    let before = r
        .store
        .stock_authority(r.enrollment.input().clone(), r.enrollment.proof())
        .await
        .unwrap();
    let receipt = r.retain(&capture).await;
    assert_eq!(receipt.transaction_id(), capture.transaction_id());
    assert_eq!(receipt.checkpoint().revision().get(), 1);
    assert!(receipt.selected_at_retention());
    let alias = serde_json::to_string_pretty(
        &serde_json::from_str::<serde_json::Value>(&vector("listing_fixed")).unwrap(),
    )
    .unwrap();
    assert_ne!(alias, vector("listing_fixed"));
    let alias = r.capture_raw(&alias);
    assert_ne!(alias.transaction_id(), capture.transaction_id());
    assert_eq!(r.retain(&alias).await, receipt);
    let after = r
        .store
        .stock_authority(r.enrollment.input().clone(), r.enrollment.proof())
        .await
        .unwrap();
    assert_eq!(before.inventory_checkpoint(), after.inventory_checkpoint());
    assert_eq!(before.source_checkpoint(), after.source_checkpoint());
    let source = r
        .store
        .stock_listing_source(
            r.binding.clone(),
            receipt.checkpoint(),
            capture.listing_revision(),
            r.enrollment.proof(),
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(source.raw_json(), vector("listing_fixed"));
    assert!(source.is_current_observed());
    assert!(matches!(
        source.interpret_at_observation().unwrap(),
        radroots_nostr::public_ingress::Interpretation::Listing(_)
    ));
    r.store.close().await.unwrap();
    let store = NativeWorkspace::open_seller_stock(
        &r.path,
        r.enrollment.input().clone(),
        r.fixture.crypto(),
        r.clock.clone(),
    )
    .await
    .unwrap();
    let source = store
        .stock_listing_head(
            r.binding.clone(),
            receipt.checkpoint(),
            capture.listing_revision().coordinate(),
            r.enrollment.proof(),
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(source.receipt(), &receipt);
    assert_eq!(source.raw_json(), vector("listing_fixed"));
    store.close().await.unwrap();
}

#[tokio::test]
async fn protected_heads_match_independent_timestamp_and_id_oracles_without_profile_fallback() {
    for steps in vectors()["ranking_oracles"].as_array().unwrap() {
        let r = Rig::new().await;
        for step in steps.as_array().unwrap() {
            let capture = r.capture(step["input"].as_str().unwrap());
            r.retain(&capture).await;
            let head = r
                .store
                .stock_listing_head(
                    r.binding.clone(),
                    r.minimum().await,
                    capture.listing_revision().coordinate(),
                    r.enrollment.proof(),
                )
                .await
                .unwrap()
                .unwrap();
            assert_eq!(
                head.receipt().listing_revision().event_id().to_string(),
                step["head"].as_str().unwrap()
            );
        }
        let old = r.capture("listing_fixed");
        let original = r
            .store
            .stock_listing_source(
                r.binding.clone(),
                r.minimum().await,
                old.listing_revision(),
                r.enrollment.proof(),
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(original.raw_json(), vector("listing_fixed"));
        r.store.close().await.unwrap();
    }
    for (name, expected) in [
        ("listing_unsupported", "unsupported"),
        ("listing_unknown_field", "invalid"),
        ("listing_future", "clock_ahead"),
    ] {
        let r = Rig::new().await;
        let old = r.capture("listing_fixed");
        r.retain(&old).await;
        let next = r.capture(name);
        r.retain(&next).await;
        let head = r
            .store
            .stock_listing_head(
                r.binding.clone(),
                r.minimum().await,
                old.listing_revision().coordinate(),
                r.enrollment.proof(),
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(head.receipt().listing_revision(), next.listing_revision());
        let classification = match head.interpret_at_observation().unwrap() {
            radroots_nostr::public_ingress::Interpretation::Unsupported => "unsupported",
            radroots_nostr::public_ingress::Interpretation::Invalid => "invalid",
            radroots_nostr::public_ingress::Interpretation::ClockAhead => "clock_ahead",
            _ => panic!("must not fall back"),
        };
        assert_eq!(classification, expected);
        let old = r
            .store
            .stock_listing_source(
                r.binding.clone(),
                r.minimum().await,
                old.listing_revision(),
                r.enrollment.proof(),
            )
            .await
            .unwrap()
            .unwrap();
        assert!(!old.is_current_observed());
        assert!(old.receipt().selected_at_retention());
        r.store.close().await.unwrap();
    }
}

#[tokio::test]
async fn full_event_bounds_and_invalid_profile_bytes_are_retained_after_signature_admission() {
    for name in [
        "listing_exact_event_bound",
        "listing_large_profile",
        "listing_duplicate_d",
        "listing_ambiguous_d",
        "listing_contradictory_price",
        "listing_recurring_price",
        "listing_duplicate_profile",
    ] {
        let r = Rig::new().await;
        let capture = r.capture(name);
        let receipt = r.retain(&capture).await;
        let source = r
            .store
            .stock_listing_source(
                r.binding.clone(),
                receipt.checkpoint(),
                capture.listing_revision(),
                r.enrollment.proof(),
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(source.raw_json(), vector(name));
        if name == "listing_exact_event_bound" {
            assert_eq!(source.raw_json().len(), 65536);
        }
        r.store.close().await.unwrap();
    }
    let r = Rig::new().await;
    for name in ["bad_id", "bad_signature", "capability"] {
        let mut observed = ObservedHead::listing(
            r.enrollment.input().participant(),
            vectors()["d"].as_str().unwrap(),
        )
        .unwrap();
        assert!(observed.observe(&vector(name)).is_err());
        assert!(
            StockListingCapture::prepare(
                SellerAuthoritySelection::from_attachment(r.enrollment.input()),
                &observed
            )
            .is_err()
        );
    }
    let capture = r.capture("listing_fixed");
    let wrong = SellerStockConfig::new(
        participant(),
        participant(),
        "wrong",
        UnixSeconds::new(300).unwrap(),
    )
    .unwrap()
    .enroll(
        UnixSeconds::new(150).unwrap(),
        WorkspaceId::from_bytes([1; 32]),
        ExecutorId::from_bytes([2; 32]),
        GrantId::from_bytes([3; 32]),
        AttachmentProof::from_protected_input(&[4; 32]).unwrap(),
    )
    .unwrap()
    .0;
    let mut observed = ObservedHead::listing(
        r.enrollment.input().participant(),
        vectors()["d"].as_str().unwrap(),
    )
    .unwrap();
    observed.observe(&vector("listing_fixed")).unwrap();
    assert!(matches!(
        StockListingCapture::prepare(SellerAuthoritySelection::from_attachment(&wrong), &observed),
        Err(WorkspaceError::WrongNamespace)
    ));
    let wrong_proof = AttachmentProof::from_protected_input(&[9; 32]).unwrap();
    assert!(
        r.store
            .retain_stock_listing(r.binding.clone(), r.minimum().await, &capture, &wrong_proof)
            .await
            .is_err()
    );
    r.clock.0.store(300, Ordering::SeqCst);
    assert!(matches!(
        r.store
            .retain_stock_listing(
                r.binding.clone(),
                StockListingCheckpointRef::from_host_metadata(
                    r.enrollment.input().authority(),
                    radroots_domain::Sequence::new(0).unwrap(),
                    None
                )
                .unwrap(),
                &capture,
                r.enrollment.proof()
            )
            .await,
        Err(OperationError::Workspace(WorkspaceError::GrantExpired))
    ));
    r.store.close().await.unwrap();
}

async fn database(r: &Rig) -> SqliteConnection {
    SqliteConnection::connect_with(
        &sqlx::sqlite::SqliteConnectOptions::new()
            .filename(r.path.join("stock_execution_v1.sqlite"))
            .foreign_keys(false),
    )
    .await
    .unwrap()
}

#[test]
fn public_observation_timestamps_are_canonical_unsigned_values() {
    assert_eq!(record::time("0").unwrap(), 0);
    assert_eq!(record::time("18446744073709551615").unwrap(), u64::MAX);
    for rejected in [
        "",
        "184467440737095516150",
        "18446744073709551616",
        "01",
        "+1",
    ] {
        assert!(matches!(
            record::time(rejected),
            Err(OperationError::RecoveryRequired)
        ));
    }
}

#[tokio::test]
async fn retained_public_observation_requires_consistent_metadata_and_projection() {
    let r = Rig::new().await;
    let original = r.capture("listing_fixed");
    r.retain(&original).await;
    let replacement = r.capture("listing_future");
    let receipt = r.retain(&replacement).await;
    let input = r.enrollment.input();
    let administrator = input.grant_id();
    let header = record::read(
        &mut database(&r).await,
        input,
        &r.fixture.crypto(),
        administrator,
        replacement.listing_revision().event_id(),
    )
    .await
    .unwrap()
    .unwrap()
    .header;
    assert_eq!(header.receipt().unwrap(), receipt);
    assert!(header.before.is_some());
    assert!(header.minimum_head.is_some());

    let other = Rig::new().await;
    let mut wrong_namespace = header.clone();
    wrong_namespace.namespace = SellerAuthoritySelection::from_attachment(other.enrollment.input());
    assert!(!wrong_namespace.namespace.matches_attachment(input));
    wrong_namespace.head = Some(wrong_namespace.calculate_head().unwrap());
    assert_eq!(
        wrong_namespace.validate(input, administrator),
        Err(OperationError::RecoveryRequired)
    );
    other.store.close().await.unwrap();

    let mut wrong_author = header.clone();
    let listing = header.manifest.listing;
    let participant =
        PublicKey::from_hex("79be667ef9dcbbac55a06295ce870b07029bfcdb2dce28d959f2815b16f81798")
            .unwrap();
    assert_ne!(participant, input.participant());
    wrong_author.manifest.listing = ListingRevision::new(
        ListingCoordinate::new(participant, listing.coordinate().d()),
        listing.event_id(),
    );
    wrong_author.head = Some(wrong_author.calculate_head().unwrap());
    assert_eq!(
        wrong_author.validate(input, administrator),
        Err(OperationError::RecoveryRequired)
    );

    type HeaderChange = fn(&mut record::Header);
    let checks: &[(&str, HeaderChange)] = &[
        ("format version", |header| header.version = 2),
        ("nonadministrator", |header| {
            let grant = [128; 32];
            assert_ne!(header.grant, GrantId::from_bytes(grant));
            header.grant = GrantId::from_bytes(grant);
        }),
        ("noncanonical event time", |header| {
            header.manifest.created_at.insert(0, '0')
        }),
        ("empty observer", |header| header.principal.clear()),
        ("oversized observer", |header| {
            header.principal = "p".repeat(129)
        }),
        ("control character in observer", |header| {
            header.principal.push('\n')
        }),
        ("missing observation time", |header| {
            header.observed_at = UnixSeconds::new(0).unwrap()
        }),
        ("zero revision", |header| {
            header.revision = Sequence::new(0).unwrap()
        }),
        ("missing predecessor", |header| header.previous = None),
        ("minimum at current revision", |header| {
            header.minimum_revision = header.revision
        }),
        ("missing minimum head", |header| header.minimum_head = None),
        ("empty original", |header| header.manifest.bytes = 0),
        ("oversized original", |header| {
            header.manifest.bytes = u32::try_from(record::RAW_MAX_BYTES + 1).unwrap()
        }),
        ("wrong part count", |header| header.manifest.parts = 0),
        ("predecessor at current revision", |header| {
            header.before.as_mut().unwrap().revision = header.revision
        }),
        ("duplicate original", |header| {
            header.before.as_mut().unwrap().listing = header.manifest.listing
        }),
        ("wrong selection", |header| {
            header.after = header.before.clone().unwrap()
        }),
    ];
    for (field, change) in checks {
        let mut invalid = header.clone();
        change(&mut invalid);
        invalid.head = Some(invalid.calculate_head().unwrap());
        assert!(
            matches!(
                invalid.validate(input, administrator),
                Err(OperationError::RecoveryRequired)
            ),
            "{field}"
        );
    }
    let mut unbound = header;
    unbound.head = None;
    assert!(matches!(
        unbound.validate(input, administrator),
        Err(OperationError::RecoveryRequired)
    ));
    r.store.close().await.unwrap();
}

#[tokio::test]
async fn retained_public_event_requires_each_index_field_to_match() {
    let r = Rig::new().await;
    let capture = r.capture("listing_fixed");
    let receipt = r.retain(&capture).await;
    let event = capture.listing_revision().event_id();
    let input = r.enrollment.input();
    let crypto = r.fixture.crypto();
    let mut connection = database(&r).await;
    let retained = record::read(&mut connection, input, &crypto, input.grant_id(), event)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(retained.header.receipt().unwrap(), receipt);

    sqlx::query("PRAGMA ignore_check_constraints=ON")
        .execute(&mut connection)
        .await
        .unwrap();
    for change in [
        "UPDATE stock_public_events SET listing_author=zeroblob(32)",
        "UPDATE stock_public_events SET listing_d=zeroblob(16)",
        "UPDATE stock_public_events SET created_at=zeroblob(8)",
        "UPDATE stock_public_events SET transaction_id=zeroblob(32)",
        "UPDATE stock_public_events SET revision=0",
        "UPDATE stock_public_events SET revision=revision+1",
        "UPDATE stock_public_events SET chain_head=zeroblob(32)",
    ] {
        let mut transaction = connection.begin().await.unwrap();
        assert_eq!(
            sqlx::query(change)
                .execute(&mut *transaction)
                .await
                .unwrap()
                .rows_affected(),
            1
        );
        assert!(
            matches!(
                record::read(&mut transaction, input, &crypto, input.grant_id(), event).await,
                Err(OperationError::RecoveryRequired)
            ),
            "{change}"
        );
        transaction.rollback().await.unwrap();
    }
    sqlx::query("PRAGMA ignore_check_constraints=OFF")
        .execute(&mut connection)
        .await
        .unwrap();

    let different_event = r
        .capture("listing_unsupported")
        .listing_revision()
        .event_id();
    assert_ne!(different_event, event);
    let protected = crypto
        .seal_stock_record(
            input,
            "public_event",
            different_event.as_bytes(),
            &serde_json::to_vec(&retained.header).unwrap(),
        )
        .await
        .unwrap();
    let mut transaction = connection.begin().await.unwrap();
    assert_eq!(
        sqlx::query("UPDATE stock_public_events SET event_id=?, protected=? WHERE event_id=?")
            .bind(different_event.as_bytes().as_slice())
            .bind(protected)
            .bind(event.as_bytes().as_slice())
            .execute(&mut *transaction)
            .await
            .unwrap()
            .rows_affected(),
        1
    );
    assert_eq!(
        record::read(
            &mut transaction,
            input,
            &crypto,
            input.grant_id(),
            different_event
        )
        .await
        .err(),
        Some(OperationError::RecoveryRequired)
    );
    transaction.rollback().await.unwrap();

    let recovered = record::read(&mut connection, input, &crypto, input.grant_id(), event)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(recovered.protected, retained.protected);
    assert_eq!(recovered.header.receipt().unwrap(), receipt);
    connection.close().await.unwrap();
    r.store.close().await.unwrap();
}

#[tokio::test]
async fn retained_public_parts_and_head_must_match_the_original_observation() {
    let r = Rig::new().await;
    let capture = r.capture("listing_exact_event_bound");
    r.retain(&capture).await;
    let event = capture.listing_revision().event_id();
    let coordinate = capture.listing_revision().coordinate();
    let input = r.enrollment.input();
    let crypto = r.fixture.crypto();
    let mut connection = database(&r).await;
    let retained = record::read(&mut connection, input, &crypto, input.grant_id(), event)
        .await
        .unwrap()
        .unwrap();
    let parts = record::read_parts(&mut connection, input, &crypto, &retained.header)
        .await
        .unwrap();
    assert_eq!(parts.raw.as_slice(), capture.raw.as_slice());
    assert_eq!(
        record::parts_witness(&mut connection, event).await.unwrap(),
        (4, parts.witness)
    );
    let mut different_bytes = parts.raw[..record::PART_BYTES].to_vec();
    different_bytes[0] ^= 1;
    for changed in [
        &parts.raw[..record::PART_BYTES - 1],
        different_bytes.as_slice(),
    ] {
        let protected = crypto
            .seal_stock_record(input, "public_part", &record::part_id(event, 0), changed)
            .await
            .unwrap();
        let mut transaction = connection.begin().await.unwrap();
        assert_eq!(
            sqlx::query("UPDATE stock_public_parts SET protected=? WHERE part=0")
                .bind(protected)
                .execute(&mut *transaction)
                .await
                .unwrap()
                .rows_affected(),
            1
        );
        assert!(matches!(
            record::read_parts(&mut transaction, input, &crypto, &retained.header).await,
            Err(OperationError::RecoveryRequired)
        ));
        transaction.rollback().await.unwrap();
    }
    let mut wrong_time = retained.header.clone();
    wrong_time.manifest.created_at = (capture.created_at ^ 1).to_string();
    assert!(matches!(
        record::read_parts(&mut connection, input, &crypto, &wrong_time).await,
        Err(OperationError::RecoveryRequired)
    ));
    let head = record::read_head(&mut connection, input, &crypto, coordinate)
        .await
        .unwrap()
        .unwrap();
    record::confirm_head(&mut connection, coordinate, Some(&head))
        .await
        .unwrap();
    sqlx::query("PRAGMA ignore_check_constraints=ON")
        .execute(&mut connection)
        .await
        .unwrap();
    for change in [
        "UPDATE stock_public_heads SET event_id=zeroblob(32)",
        "UPDATE stock_public_heads SET revision=0",
        "UPDATE stock_public_heads SET revision=revision+1",
    ] {
        let mut transaction = connection.begin().await.unwrap();
        assert_eq!(
            sqlx::query(change)
                .execute(&mut *transaction)
                .await
                .unwrap()
                .rows_affected(),
            1
        );
        assert_eq!(
            record::read_head(&mut transaction, input, &crypto, coordinate)
                .await
                .err(),
            Some(OperationError::RecoveryRequired),
            "{change}"
        );
        transaction.rollback().await.unwrap();
    }
    sqlx::query("PRAGMA ignore_check_constraints=OFF")
        .execute(&mut connection)
        .await
        .unwrap();
    assert!(matches!(
        record::confirm_head(&mut connection, coordinate, None).await,
        Err(OperationError::RecoveryRequired)
    ));

    let mut transaction = connection.begin().await.unwrap();
    sqlx::query("DELETE FROM stock_public_parts WHERE part=1")
        .execute(&mut *transaction)
        .await
        .unwrap();
    assert!(matches!(
        record::parts_witness(&mut transaction, event).await,
        Err(OperationError::RecoveryRequired)
    ));
    assert!(matches!(
        record::read_parts(&mut transaction, input, &crypto, &retained.header).await,
        Err(OperationError::RecoveryRequired)
    ));
    sqlx::query("DELETE FROM stock_public_heads")
        .execute(&mut *transaction)
        .await
        .unwrap();
    assert!(matches!(
        record::confirm_head(&mut transaction, coordinate, Some(&head)).await,
        Err(OperationError::RecoveryRequired)
    ));
    record::confirm_head(&mut transaction, coordinate, None)
        .await
        .unwrap();
    transaction.rollback().await.unwrap();

    let mut without_parts = connection.begin().await.unwrap();
    assert_eq!(
        sqlx::query("DELETE FROM stock_public_parts")
            .execute(&mut *without_parts)
            .await
            .unwrap()
            .rows_affected(),
        4
    );
    assert_eq!(
        record::parts_witness(&mut without_parts, event).await,
        Err(OperationError::RecoveryRequired)
    );
    without_parts.rollback().await.unwrap();

    assert_eq!(
        record::parts_witness(&mut connection, event).await.unwrap(),
        (4, parts.witness)
    );
    record::confirm_head(&mut connection, coordinate, Some(&head))
        .await
        .unwrap();
    connection.close().await.unwrap();
    r.store.close().await.unwrap();
}

#[tokio::test]
async fn retained_public_parts_require_the_original_signed_event() {
    use sha2::{Digest, Sha256};

    let r = Rig::new().await;
    let original = r.capture("listing_fixed");
    let different = r.capture("listing_unsupported");
    assert_eq!(
        original.listing_revision().coordinate(),
        different.listing_revision().coordinate()
    );
    let event = original.listing_revision().event_id();
    assert_ne!(event, different.listing_revision().event_id());
    assert!(original.raw.len() < record::PART_BYTES);
    assert!(different.raw.len() < record::PART_BYTES);
    let receipt = r.retain(&original).await;
    let input = r.enrollment.input();
    let crypto = r.fixture.crypto();
    let mut connection = database(&r).await;
    let retained = record::read(&mut connection, input, &crypto, input.grant_id(), event)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(retained.header.receipt().unwrap(), receipt);
    assert_eq!(retained.header.manifest.parts, 1);
    let witness = record::parts_witness(&mut connection, event).await.unwrap();
    let mut changed = retained.header.clone();
    changed.manifest.bytes = u32::try_from(different.raw.len()).unwrap();
    changed.manifest.digest = Sha256::digest(different.raw.as_slice()).into();
    let protected = crypto
        .seal_stock_record(
            input,
            "public_part",
            &record::part_id(event, 0),
            &different.raw,
        )
        .await
        .unwrap();
    let mut transaction = connection.begin().await.unwrap();
    assert_eq!(
        sqlx::query("UPDATE stock_public_parts SET protected=? WHERE event_id=? AND part=0")
            .bind(protected)
            .bind(event.as_bytes().as_slice())
            .execute(&mut *transaction)
            .await
            .unwrap()
            .rows_affected(),
        1
    );
    assert_eq!(
        record::read_parts(&mut transaction, input, &crypto, &changed)
            .await
            .err(),
        Some(OperationError::RecoveryRequired)
    );
    transaction.rollback().await.unwrap();
    let parts = record::read_parts(&mut connection, input, &crypto, &retained.header)
        .await
        .unwrap();
    assert_eq!(parts.raw.as_slice(), original.raw.as_slice());
    assert_eq!((1, parts.witness), witness);
    connection.close().await.unwrap();
    r.store.close().await.unwrap();
}

#[tokio::test]
async fn every_public_write_window_rolls_back_exact_progress_and_retained_originals() {
    let errors = [
        (
            false,
            "CREATE TRIGGER fault BEFORE INSERT ON stock_public_events BEGIN SELECT RAISE(ABORT,'fixture'); END",
        ),
        (
            false,
            "CREATE TRIGGER fault BEFORE INSERT ON stock_public_parts BEGIN SELECT RAISE(ABORT,'fixture'); END",
        ),
        (
            false,
            "CREATE TRIGGER fault BEFORE INSERT ON stock_public_heads BEGIN SELECT RAISE(ABORT,'fixture'); END",
        ),
        (
            true,
            "CREATE TRIGGER fault BEFORE UPDATE ON stock_public_heads BEGIN SELECT RAISE(ABORT,'fixture'); END",
        ),
        (
            false,
            "CREATE TRIGGER fault BEFORE UPDATE ON stock_authority BEGIN SELECT RAISE(ABORT,'fixture'); END",
        ),
    ];
    let unchanged_rows = [
        (
            false,
            "CREATE TRIGGER fault BEFORE INSERT ON stock_public_parts BEGIN SELECT RAISE(IGNORE); END",
            OperationError::StorageFailure,
        ),
        (
            false,
            "CREATE TRIGGER fault BEFORE INSERT ON stock_public_heads BEGIN SELECT RAISE(IGNORE); END",
            OperationError::StorageFailure,
        ),
        (
            false,
            "CREATE TRIGGER fault BEFORE INSERT ON stock_public_events BEGIN SELECT RAISE(IGNORE); END",
            OperationError::StorageFailure,
        ),
        (
            true,
            "CREATE TRIGGER fault BEFORE UPDATE ON stock_public_heads BEGIN SELECT RAISE(IGNORE); END",
            OperationError::RecoveryRequired,
        ),
        (
            false,
            "CREATE TRIGGER fault BEFORE UPDATE ON stock_authority BEGIN SELECT RAISE(IGNORE); END",
            OperationError::RecoveryRequired,
        ),
    ];
    for (initial, trigger, expected) in errors
        .into_iter()
        .map(|(initial, trigger)| (initial, trigger, OperationError::StorageFailure))
        .chain(unchanged_rows)
    {
        let r = Rig::new().await;
        if initial {
            r.retain(&r.capture("listing_fixed")).await;
        }
        let minimum = r.minimum().await;
        let capture = r.capture("listing_unsupported");
        let mut raw = database(&r).await;
        sqlx::raw_sql(trigger).execute(&mut raw).await.unwrap();
        assert_eq!(
            r.store
                .retain_stock_listing(r.binding.clone(), minimum, &capture, r.enrollment.proof())
                .await,
            Err(expected),
            "{trigger}"
        );
        assert_eq!(r.minimum().await, minimum);
        let events: i64 = sqlx::query_scalar("SELECT count(*) FROM stock_public_events")
            .fetch_one(&mut raw)
            .await
            .unwrap();
        assert_eq!(events, i64::from(initial));
        let parts: i64 = sqlx::query_scalar("SELECT count(*) FROM stock_public_parts")
            .fetch_one(&mut raw)
            .await
            .unwrap();
        assert_eq!(parts, i64::from(initial));
        let heads: i64 = sqlx::query_scalar("SELECT count(*) FROM stock_public_heads")
            .fetch_one(&mut raw)
            .await
            .unwrap();
        assert_eq!(heads, i64::from(initial));
        sqlx::raw_sql("DROP TRIGGER fault")
            .execute(&mut raw)
            .await
            .unwrap();
        raw.close().await.unwrap();
        assert_eq!(
            r.retain(&capture).await.transaction_id(),
            capture.transaction_id()
        );
        r.store.close().await.unwrap();
    }
}

#[tokio::test]
async fn failed_public_commit_keeps_original_identity_and_requires_drain_and_reopen() {
    let r = Rig::new().await;
    let capture = r.capture("listing_fixed");
    let minimum = r.minimum().await;
    let mut raw = database(&r).await;
    sqlx::raw_sql("CREATE TABLE deferred_fault(value INTEGER REFERENCES stock_authority(singleton) DEFERRABLE INITIALLY DEFERRED); CREATE TRIGGER fault AFTER INSERT ON stock_public_events BEGIN INSERT INTO deferred_fault VALUES(2); END").execute(&mut raw).await.unwrap();
    assert_eq!(
        r.store
            .retain_stock_listing(r.binding.clone(), minimum, &capture, r.enrollment.proof())
            .await
            .unwrap(),
        StockListingOutcome::Unknown {
            transaction: capture.transaction_id(),
            listing: capture.listing_revision()
        }
    );
    assert!(matches!(
        r.store
            .stock_listing_head(
                r.binding.clone(),
                minimum,
                capture.listing_revision().coordinate(),
                r.enrollment.proof()
            )
            .await,
        Err(OperationError::RecoveryRequired)
    ));
    r.store.close().await.unwrap();
    sqlx::raw_sql("DROP TRIGGER fault; DROP TABLE deferred_fault")
        .execute(&mut raw)
        .await
        .unwrap();
    raw.close().await.unwrap();
    let store = NativeWorkspace::open_seller_stock(
        &r.path,
        r.enrollment.input().clone(),
        r.fixture.crypto(),
        r.clock.clone(),
    )
    .await
    .unwrap();
    assert!(
        store
            .stock_listing_head(
                r.binding.clone(),
                minimum,
                capture.listing_revision().coordinate(),
                r.enrollment.proof()
            )
            .await
            .unwrap()
            .is_none()
    );
    let receipt = committed(
        store
            .retain_stock_listing(r.binding.clone(), minimum, &capture, r.enrollment.proof())
            .await
            .unwrap(),
    );
    assert_eq!(receipt.transaction_id(), capture.transaction_id());
    store.close().await.unwrap();
}

#[tokio::test]
async fn changed_projection_and_hidden_original_identity_refuse_without_repair() {
    for projection in [true, false] {
        let r = Rig::new().await;
        let original = r.capture("listing_fixed");
        r.retain(&original).await;
        r.retain(&r.capture("listing_unsupported")).await;
        let minimum = r.minimum().await;
        let mut raw = database(&r).await;
        if projection {
            sqlx::query("UPDATE stock_public_heads SET listing_d=?")
                .bind([0x77_u8; 16].as_slice())
                .execute(&mut raw)
                .await
                .unwrap();
        } else {
            sqlx::query("UPDATE stock_public_events SET event_id=? WHERE event_id=?")
                .bind([0x78_u8; 32].as_slice())
                .bind(original.listing_revision().event_id().as_bytes().as_slice())
                .execute(&mut raw)
                .await
                .unwrap();
        }
        assert!(
            r.store
                .stock_listing_source(
                    r.binding.clone(),
                    minimum,
                    original.listing_revision(),
                    r.enrollment.proof()
                )
                .await
                .is_err()
        );
        if !projection {
            assert!(
                r.store
                    .retain_stock_listing(
                        r.binding.clone(),
                        minimum,
                        &original,
                        r.enrollment.proof()
                    )
                    .await
                    .is_err()
            );
            sqlx::query("UPDATE stock_public_events SET event_id=? WHERE event_id=?")
                .bind(original.listing_revision().event_id().as_bytes().as_slice())
                .bind([0x78_u8; 32].as_slice())
                .execute(&mut raw)
                .await
                .unwrap();
        } else {
            sqlx::query("UPDATE stock_public_heads SET listing_d=?")
                .bind(
                    original
                        .listing_revision()
                        .coordinate()
                        .d()
                        .as_bytes()
                        .as_slice(),
                )
                .execute(&mut raw)
                .await
                .unwrap();
        }
        assert_eq!(
            r.store
                .stock_listing_source(
                    r.binding.clone(),
                    minimum,
                    original.listing_revision(),
                    r.enrollment.proof()
                )
                .await
                .unwrap()
                .unwrap()
                .raw_json(),
            vector("listing_fixed")
        );
        raw.close().await.unwrap();
        r.store.close().await.unwrap();
    }
}

#[tokio::test]
async fn physical_grants_have_no_public_source_access_and_exact_current_generation_is_required() {
    let r = Rig::new().await;
    let capture = r.capture("listing_fixed");
    let original = r.retain(&capture).await;
    let stale = r.minimum().await;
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
    assert_eq!(
        r.store
            .retain_stock_listing(r.binding.clone(), stale, &capture, r.enrollment.proof())
            .await,
        Err(OperationError::Workspace(WorkspaceError::StaleCheckpoint))
    );
    let minimum = r.minimum().await;
    let binding = r
        .store
        .authenticate(child.input().clone(), child.proof())
        .await
        .unwrap();
    assert_eq!(
        r.store
            .retain_stock_listing(binding.clone(), minimum, &capture, child.proof())
            .await,
        Err(OperationError::Unauthorized)
    );
    assert!(matches!(
        r.store
            .stock_listing_head(
                binding,
                minimum,
                capture.listing_revision().coordinate(),
                child.proof()
            )
            .await,
        Err(OperationError::Unauthorized)
    ));
    let receipt = r.retain(&capture).await;
    assert_eq!(receipt, original);
    assert_eq!(minimum.revision(), stale.revision());
    assert_eq!(minimum.head(), stale.head());
    assert_ne!(minimum.authorization(), stale.authorization());
    let read = r
        .store
        .stock_listing_head(
            r.binding.clone(),
            minimum,
            capture.listing_revision().coordinate(),
            r.enrollment.proof(),
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(read.selection_checkpoint(), minimum);
    assert_eq!(read.receipt(), &original);
    let fork = StockListingCheckpointRef::from_host_metadata(
        r.enrollment.input().authority(),
        minimum.revision(),
        Some(radroots_domain::CheckpointDigest::from_bytes([0x44; 32])),
    )
    .unwrap()
    .with_optional_authorization(minimum.authorization());
    assert!(
        r.store
            .stock_listing_head(
                r.binding.clone(),
                fork,
                capture.listing_revision().coordinate(),
                r.enrollment.proof()
            )
            .await
            .is_err()
    );
    r.clock.0.store(149, Ordering::SeqCst);
    assert!(
        r.store
            .stock_listing_source(
                r.binding.clone(),
                minimum,
                capture.listing_revision(),
                r.enrollment.proof()
            )
            .await
            .is_err()
    );
    r.store.close().await.unwrap();
}

#[tokio::test]
async fn acknowledged_public_progress_detects_whole_database_restore() {
    let r = Rig::new().await;
    let first = r.capture("listing_fixed");
    r.retain(&first).await;
    r.store.close().await.unwrap();
    let snapshot = r.fixture.root().join("old-public.sqlite");
    std::fs::copy(r.path.join("stock_execution_v1.sqlite"), &snapshot).unwrap();
    let store = NativeWorkspace::open_seller_stock(
        &r.path,
        r.enrollment.input().clone(),
        r.fixture.crypto(),
        r.clock.clone(),
    )
    .await
    .unwrap();
    let minimum = store
        .stock_authority(r.enrollment.input().clone(), r.enrollment.proof())
        .await
        .unwrap()
        .listing_checkpoint()
        .unwrap();
    let next = r.capture("listing_unsupported");
    let latest = committed(
        store
            .retain_stock_listing(r.binding.clone(), minimum, &next, r.enrollment.proof())
            .await
            .unwrap(),
    );
    store.close().await.unwrap();
    std::fs::copy(snapshot, r.path.join("stock_execution_v1.sqlite")).unwrap();
    let store = NativeWorkspace::open_seller_stock(
        &r.path,
        r.enrollment.input().clone(),
        r.fixture.crypto(),
        r.clock.clone(),
    )
    .await
    .unwrap();
    assert!(
        store
            .stock_listing_head(
                r.binding.clone(),
                latest.checkpoint(),
                first.listing_revision().coordinate(),
                r.enrollment.proof()
            )
            .await
            .is_err()
    );
    store.close().await.unwrap();
}

#[tokio::test]
async fn actual_inventory_private_sources_consent_and_grant_changes_preserve_public_progress() {
    use nostr::{EventBuilder, JsonUtil, Keys, Kind, Timestamp};
    use radroots_domain::{CommandContextData, OperationId, PoolId};
    use radroots_protocol::command::CapturedOrderAcceptance;
    use radroots_signing::{provider::ProviderCall, request::CancellationSignal};
    use radroots_storage::inventory::{InventoryOutcome, InventoryRequest, InventoryStore};
    use radroots_storage::workspace::seller_stock::StockResources;
    let r = Rig::new().await;
    let public = r.capture("listing_fixed");
    let first = r.retain(&public).await;
    let inventory = r
        .store
        .stock_authority(r.enrollment.input().clone(), r.enrollment.proof())
        .await
        .unwrap()
        .inventory_checkpoint()
        .unwrap();
    let context = CommandContextData::new(
        OperationId::from_bytes([0x61; 32]),
        r.binding.actor(),
        r.enrollment.input().workspace_id(),
        r.enrollment.input().authority(),
        r.enrollment.input().route_digest(),
        None,
        None,
        UnixSeconds::new(250).unwrap(),
        None,
    )
    .unwrap();
    let wire = serde_json::json!({"type":"stock.create_pool","context":context,"input":{"id":PoolId::from_bytes([0x62;32]),"label":"source coexistence","unit":"each","tick_scale":"0","initial_quantity":"1"}});
    let request = InventoryRequest::from_protected_wire(
        r.binding.clone(),
        inventory,
        &serde_json::to_vec(&wire).unwrap(),
    )
    .unwrap();
    let created = match r
        .store
        .execute_inventory(
            request,
            r.enrollment
                .proof()
                .with_secret(|secret| AttachmentProof::from_protected_input(secret))
                .unwrap(),
        )
        .await
        .unwrap()
    {
        InventoryOutcome::Committed(receipt) => receipt,
        _ => panic!("pool must confirm"),
    };
    let sender = Keys::parse(&format!("{:064x}", 1)).unwrap();
    let recipient =
        nostr::PublicKey::from_hex(&r.enrollment.input().participant().to_hex()).unwrap();
    let rumor = EventBuilder::new(Kind::from(14), "synthetic source coexistence")
        .custom_created_at(Timestamp::from(150))
        .build(sender.public_key());
    let wrap = EventBuilder::gift_wrap(&sender, &recipient, rumor, [])
        .await
        .unwrap();
    let signer = radroots_nostr::signing::LocalSigner::with_clock(
        radroots_nostr::key::SecretKey::parse(&format!("{:064x}", 3)).unwrap(),
        || Ok(150),
    )
    .unwrap();
    let opened = radroots_nostr::commerce::open(
        &signer,
        ProviderCall::new(
            r.enrollment.input().participant(),
            std::num::NonZeroU64::new(2000).unwrap(),
            CancellationSignal::new(),
        ),
        &wrap.as_json(),
    )
    .await
    .unwrap();
    let private = StockSourceCapture::prepare(
        SellerAuthoritySelection::from_attachment(r.enrollment.input()),
        &opened,
    )
    .unwrap();
    let state = r
        .store
        .stock_authority(r.enrollment.input().clone(), r.enrollment.proof())
        .await
        .unwrap();
    let private_receipt = match r
        .store
        .retain_stock_source(
            r.binding.clone(),
            state.source_checkpoint().unwrap(),
            &private,
            r.enrollment.proof(),
        )
        .await
        .unwrap()
    {
        StockSourceOutcome::Committed(receipt) => receipt,
        _ => panic!("private evidence must confirm"),
    };
    let mut wire = serde_json::json!({"type":"orders.accept","context":context,"input":{"request":"21".repeat(32),"terms_digest":"24".repeat(32),"allocation":{"type":"automatic"}}});
    wire["context"]["operation_id"] = serde_json::json!(OperationId::from_bytes([0x63; 32]));
    wire["context"]["expected"] = serde_json::json!({"agreement":null,"buyer_head":"21".repeat(32),"checkpoint":{"coverage":"scope_satisfied","digest":"22".repeat(32),"missing":[],"sequence":"1"},"order_id":"23".repeat(32),"seller_sequence":"0"});
    let unapproved = CapturedOrderAcceptance::parse(&serde_json::to_vec(&wire).unwrap()).unwrap();
    wire["context"]["approval"] = serde_json::json!({"intent_digest":unapproved.approval_intent_digest(),"scope":"orders.accept","expires_at":"250"});
    let consent = StockConsentCapture::prepare(
        SellerAuthoritySelection::from_attachment(r.enrollment.input()),
        r.enrollment.input().grant_id(),
        StockConsentMode::ExecuteAndRecover,
        StockResources::all_pools(),
        UnixSeconds::new(240).unwrap(),
        CapturedOrderAcceptance::parse(&serde_json::to_vec(&wire).unwrap()).unwrap(),
    )
    .unwrap();
    let consent = match r
        .store
        .issue_stock_consent(
            r.binding.clone(),
            created.checkpoint(),
            &consent,
            r.enrollment.proof(),
        )
        .await
        .unwrap()
    {
        StockConsentOutcome::Committed(receipt) => receipt,
        _ => panic!("consent must confirm"),
    };
    let child = StockGrantEnrollment::prepare(
        &SellerAuthoritySelection::from_attachment(r.enrollment.input()),
        "coexistence".into(),
        UnixSeconds::new(290).unwrap(),
        StockGrantScope::full_inventory(),
    )
    .unwrap();
    assert!(matches!(
        r.store
            .enroll_stock_grant(
                r.binding.clone(),
                consent.checkpoint(),
                r.enrollment.proof(),
                &child
            )
            .await
            .unwrap(),
        StockGrantOutcome::Committed(_)
    ));
    let state = r
        .store
        .stock_authority(r.enrollment.input().clone(), r.enrollment.proof())
        .await
        .unwrap();
    let current = state.listing_checkpoint().unwrap();
    assert_eq!(current.revision(), first.checkpoint().revision());
    assert_eq!(current.head(), first.checkpoint().head());
    let current_private = state.source_checkpoint().unwrap();
    assert_eq!(
        current_private.revision(),
        private_receipt.checkpoint().revision()
    );
    assert_eq!(current_private.head(), private_receipt.checkpoint().head());
    assert_eq!(state.inventory_checkpoint().unwrap().revision().get(), 2);
    let source = r
        .store
        .stock_listing_head(
            r.binding.clone(),
            current,
            public.listing_revision().coordinate(),
            r.enrollment.proof(),
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(source.raw_json(), vector("listing_fixed"));
    assert!(
        r.store
            .stock_source(
                r.binding.clone(),
                current_private,
                private.envelope_id(),
                r.enrollment.proof()
            )
            .await
            .unwrap()
            .is_some()
    );
    let pool = r
        .store
        .pool(
            r.binding.clone(),
            state.inventory_checkpoint().unwrap(),
            created.pool().id(),
            r.enrollment
                .proof()
                .with_secret(|secret| AttachmentProof::from_protected_input(secret))
                .unwrap(),
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(pool.snapshot().balances().physical().available.get(), 1);
    r.store.close().await.unwrap();
}

#[tokio::test]
async fn later_lower_id_wins_a_public_listing_time_tie_without_losing_either_original() {
    let r = Rig::new().await;
    let higher = r.capture("listing_fixed");
    let lower = r.capture("listing_shuffled");
    let coordinate = higher.listing_revision().coordinate();
    assert_eq!(lower.listing_revision().coordinate(), coordinate);
    assert_eq!(lower.created_at, higher.created_at);
    assert!(
        lower.listing_revision().event_id().as_bytes()
            < higher.listing_revision().event_id().as_bytes()
    );

    let first = r.retain(&higher).await;
    assert!(first.selected_at_retention());
    let prior = r
        .store
        .stock_listing_head(
            r.binding.clone(),
            r.minimum().await,
            coordinate,
            r.enrollment.proof(),
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(prior.receipt(), &first);
    assert_eq!(prior.raw_json(), vector("listing_fixed"));

    let second = r.retain(&lower).await;
    assert!(second.selected_at_retention());
    let minimum = r.minimum().await;
    let head = r
        .store
        .stock_listing_head(r.binding.clone(), minimum, coordinate, r.enrollment.proof())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(head.receipt(), &second);
    assert_eq!(head.raw_json(), vector("listing_shuffled"));
    assert!(head.is_current_observed());

    for (revision, receipt, fixture, current) in [
        (higher.listing_revision(), first, "listing_fixed", false),
        (lower.listing_revision(), second, "listing_shuffled", true),
    ] {
        let original = r
            .store
            .stock_listing_source(r.binding.clone(), minimum, revision, r.enrollment.proof())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(original.receipt(), &receipt);
        assert_eq!(original.raw_json(), vector(fixture));
        assert_eq!(original.is_current_observed(), current);
    }
    r.store.close().await.unwrap();
}

#[test]
fn retained_public_head_requires_version_revision_and_coordinate() {
    let coordinate = ListingCoordinate::new(participant(), ListingId::from_bytes([1; 16]));
    let before = record::Head {
        version: 1,
        listing: ListingRevision::new(coordinate, EnvelopeEventId::from_bytes([1; 32])),
        created_at: "100".to_owned(),
        revision: Sequence::new(1).unwrap(),
    };
    let candidate = record::Head {
        version: 1,
        listing: ListingRevision::new(coordinate, EnvelopeEventId::from_bytes([2; 32])),
        created_at: "101".to_owned(),
        revision: Sequence::new(2).unwrap(),
    };
    assert!(record::select(Some(&before), candidate.clone()).is_ok_and(|head| head == candidate));

    let mut wrong_version = candidate.clone();
    wrong_version.version = 0;
    let mut missing_revision = candidate.clone();
    missing_revision.revision = Sequence::new(0).unwrap();
    let mut wrong_coordinate = candidate;
    wrong_coordinate.listing = ListingRevision::new(
        ListingCoordinate::new(participant(), ListingId::from_bytes([2; 16])),
        wrong_coordinate.listing.event_id(),
    );
    for invalid in [wrong_version, missing_revision, wrong_coordinate] {
        assert!(matches!(
            record::select(Some(&before), invalid),
            Err(OperationError::RecoveryRequired)
        ));
    }
}

#[tokio::test]
async fn public_listing_ancestry_binds_observed_targets_and_raw_index_fields() {
    use super::checkpoint::{Target, authenticate};
    use crate::workspace::stock;

    let r = Rig::new().await;
    let initial = r.minimum().await;
    let first = r.capture("listing_fixed");
    let first_receipt = r.retain(&first).await;
    let second = r.capture("listing_future");
    let second_receipt = r.retain(&second).await;
    let coordinate = first.listing_revision().coordinate();
    assert_eq!(coordinate, second.listing_revision().coordinate());
    let mut raw = database(&r).await;
    let input = r.enrollment.input();
    let crypto = r.fixture.crypto();
    let (authority, _, _, _) = stock::read(&mut raw, input, &crypto).await.unwrap();
    let first_id = first.listing_revision().event_id();
    let first_record = record::read(&mut raw, input, &crypto, input.grant_id(), first_id)
        .await
        .unwrap()
        .unwrap();
    let second_record = record::read(
        &mut raw,
        input,
        &crypto,
        input.grant_id(),
        second.listing_revision().event_id(),
    )
    .await
    .unwrap()
    .unwrap();
    let absent_event = EnvelopeEventId::from_bytes([0; 32]);
    let absent_coordinate =
        ListingCoordinate::new(input.participant(), ListingId::from_bytes([0; 16]));
    assert_ne!(absent_coordinate, coordinate);
    for target in [
        Target::Minimum(first_receipt.checkpoint()),
        Target::Minimum(second_receipt.checkpoint()),
        Target::Event(first_id, Some(first_record.identity().unwrap())),
        Target::Coordinate(coordinate, Some(second_record.header.after.clone())),
        Target::Event(absent_event, None),
        Target::Coordinate(absent_coordinate, None),
    ] {
        authenticate(&mut raw, input, &crypto, &authority, target)
            .await
            .unwrap()
            .confirm(&mut raw)
            .await
            .unwrap();
    }
    for target in [
        Target::Event(first_id, None),
        Target::Coordinate(coordinate, Some(first_record.header.after)),
        Target::Event(absent_event, Some(second_record.identity().unwrap())),
    ] {
        assert!(matches!(
            authenticate(&mut raw, input, &crypto, &authority, target).await,
            Err(OperationError::RecoveryRequired)
        ));
    }
    let minimum = second_receipt.checkpoint();
    let future = StockListingCheckpointRef::from_host_metadata(
        minimum.authority(),
        Sequence::new(minimum.revision().get() + 1).unwrap(),
        minimum.head(),
    )
    .unwrap();
    assert!(matches!(
        authenticate(
            &mut raw,
            input,
            &crypto,
            &authority,
            Target::Minimum(future)
        )
        .await,
        Err(OperationError::Workspace(WorkspaceError::StaleCheckpoint))
    ));

    let another_authority = radroots_domain::AuthorityRef::new(
        radroots_domain::ExecutorId::from_bytes([0xa1; 32]),
        minimum.authority().generation(),
    );
    assert_ne!(another_authority, minimum.authority());
    let foreign = StockListingCheckpointRef::from_host_metadata(
        another_authority,
        minimum.revision(),
        minimum.head(),
    )
    .unwrap();
    assert!(matches!(
        authenticate(
            &mut raw,
            input,
            &crypto,
            &authority,
            Target::Minimum(foreign)
        )
        .await,
        Err(OperationError::Workspace(WorkspaceError::StaleAuthority))
    ));

    let witness = authenticate(
        &mut raw,
        input,
        &crypto,
        &authority,
        Target::Minimum(initial),
    )
    .await
    .unwrap();
    witness.confirm(&mut raw).await.unwrap();
    sqlx::query("PRAGMA ignore_check_constraints=ON")
        .execute(&mut raw)
        .await
        .unwrap();
    for statement in [
        "UPDATE stock_public_events SET event_id=zeroblob(31) WHERE revision=1",
        "UPDATE stock_public_events SET listing_d=zeroblob(15) WHERE revision=1",
        "UPDATE stock_public_events SET created_at=zeroblob(7) WHERE revision=1",
        "UPDATE stock_public_events SET protected=zeroblob(0) WHERE revision=1",
        "UPDATE stock_public_events SET transaction_id=zeroblob(32) WHERE revision=1",
    ] {
        let mut tx = raw.begin().await.unwrap();
        let changed = sqlx::query(statement).execute(&mut *tx).await.unwrap();
        assert_eq!(changed.rows_affected(), 1);
        assert_eq!(
            witness.confirm(&mut tx).await,
            Err(OperationError::RecoveryRequired)
        );
        tx.rollback().await.unwrap();
        witness.confirm(&mut raw).await.unwrap();
    }
    raw.close().await.unwrap();
    r.store.close().await.unwrap();
}
