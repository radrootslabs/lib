//! Actual native issuance tests. The captured request is deliberately only
//! command data; these tests do not assert causal admission or stock holds.
use super::*;
use crate::workspace::{tests::CryptoFixture, tests::participant};
use radroots_domain::{CommandContextData, PoolId};
use radroots_protocol::command::CapturedOrderAcceptance;
use radroots_storage::inventory::{InventoryOutcome, InventoryRequest, InventoryStore};
use std::sync::atomic::{AtomicU64, Ordering};
#[path = "test_provider.rs"]
mod provider;

struct Clock(AtomicU64);
impl WorkspaceClock for Clock {
    fn now(&self) -> Result<UnixSeconds, WorkspaceError> {
        UnixSeconds::new(self.0.load(Ordering::SeqCst)).map_err(|_| WorkspaceError::Unavailable)
    }
}
struct Rig {
    fixture: CryptoFixture,
    path: std::path::PathBuf,
    store: NativeWorkspace,
    input: AttachmentInput,
    proof: AttachmentProof,
    binding: WorkspaceBinding,
    minimum: InventoryCheckpointRef,
    clock: Arc<Clock>,
}
impl Rig {
    async fn new() -> Self {
        Self::with_catalog(None).await
    }
    async fn with_catalog(catalog: Option<i64>) -> Self {
        let fixture = CryptoFixture::new();
        let path = fixture.root().join("consent");
        let clock = Arc::new(Clock(AtomicU64::new(100)));
        let (input, proof, store) = if let Some(catalog) = catalog {
            let (input, proof) =
                crate::workspace::stock::tests::literal_catalog(&fixture, &path, catalog).await;
            let store = NativeWorkspace::open_seller_stock(
                &path,
                input.clone(),
                fixture.crypto(),
                clock.clone(),
            )
            .await
            .unwrap();
            (input, proof, store)
        } else {
            let enrollment = StockEnrollment::prepare(
                SellerStockConfig::new(
                    participant(),
                    participant(),
                    "consent-owner",
                    UnixSeconds::new(200).unwrap(),
                )
                .unwrap(),
                clock.as_ref(),
            )
            .unwrap();
            let input = enrollment.input().clone();
            let proof = enrollment
                .proof()
                .with_secret(|v| AttachmentProof::from_protected_input(v))
                .unwrap();
            let store = NativeWorkspace::initialize_seller_stock(
                &path,
                &enrollment,
                fixture.crypto(),
                clock.clone(),
            )
            .await
            .unwrap();
            (input, proof, store)
        };
        let binding = store.authenticate(input.clone(), &proof).await.unwrap();
        let minimum = store
            .stock_authority(input.clone(), &proof)
            .await
            .unwrap()
            .inventory_checkpoint()
            .unwrap();
        Self {
            fixture,
            path,
            store,
            input,
            proof,
            binding,
            minimum,
            clock,
        }
    }
    fn command(&self, binding: &WorkspaceBinding, id: u8) -> CapturedOrderAcceptance {
        let context = CommandContextData::new(
            OperationId::from_bytes([id; 32]),
            binding.actor(),
            self.input.workspace_id(),
            self.input.authority(),
            self.input.route_digest(),
            None,
            None,
            UnixSeconds::new(150).unwrap(),
            None,
        )
        .unwrap();
        let mut wire = serde_json::json!({"type":"orders.accept","context":context,"input":{"request":"21".repeat(32),"terms_digest":"24".repeat(32),"allocation":{"type":"automatic"}}});
        wire["context"]["expected"] = serde_json::json!({"agreement":null,"buyer_head":"21".repeat(32),"checkpoint":{"coverage":"scope_satisfied","digest":"22".repeat(32),"missing":[],"sequence":"1"},"order_id":"23".repeat(32),"seller_sequence":"0"});
        let captured = CapturedOrderAcceptance::parse(&serde_json::to_vec(&wire).unwrap()).unwrap();
        wire["context"]["approval"] = serde_json::json!({"intent_digest":captured.approval_intent_digest(),"scope":"orders.accept","expires_at":"150"});
        CapturedOrderAcceptance::parse(&serde_json::to_vec(&wire).unwrap()).unwrap()
    }
    fn capture(&self, binding: &WorkspaceBinding, id: u8) -> StockConsentCapture {
        StockConsentCapture::prepare(
            SellerAuthoritySelection::from_attachment(&self.input),
            binding.input().grant_id(),
            StockConsentMode::ExecuteAndRecover,
            StockResources::all_pools(),
            UnixSeconds::new(150).unwrap(),
            self.command(binding, id),
        )
        .unwrap()
    }
    async fn physical(&self, id: u8, minimum: InventoryCheckpointRef) -> InventoryCheckpointRef {
        let context = CommandContextData::new(
            OperationId::from_bytes([id; 32]),
            self.binding.actor(),
            self.input.workspace_id(),
            self.input.authority(),
            self.input.route_digest(),
            None,
            None,
            UnixSeconds::new(190).unwrap(),
            None,
        )
        .unwrap();
        let wire = serde_json::json!({"type":"stock.create_pool","context":context,"input":{"id":PoolId::from_bytes([id;32]),"label":"consent-boundary","unit":"each","tick_scale":"0","initial_quantity":"1"}});
        let request = InventoryRequest::from_protected_wire(
            self.binding.clone(),
            minimum,
            &serde_json::to_vec(&wire).unwrap(),
        )
        .unwrap();
        match self
            .store
            .execute_inventory(
                request,
                self.proof
                    .with_secret(|v| AttachmentProof::from_protected_input(v))
                    .unwrap(),
            )
            .await
            .unwrap()
        {
            InventoryOutcome::Committed(receipt) => receipt.checkpoint(),
            _ => panic!("physical operation must confirm"),
        }
    }
}
fn committed(outcome: StockConsentOutcome) -> StockConsentReceipt {
    match outcome {
        StockConsentOutcome::Committed(value) => *value,
        _ => panic!("issuance must confirm"),
    }
}

#[tokio::test]
async fn consent_capture_keeps_the_original_grant_and_approval_window() {
    use radroots_domain::{ApprovalIntentDigest, PublicKey, RouteDigest};
    use serde_json::{Value, json};

    let r = Rig::new().await;
    let command = r.command(&r.binding, 0x30);
    let mut wire: serde_json::Value = serde_json::from_slice(command.protected_wire()).unwrap();
    let original: CapturedStockCommitment = command.into();
    let namespace = SellerAuthoritySelection::from_attachment(&r.input);
    let subject = r.binding.input().grant_id();
    let mode = StockConsentMode::ExecuteAndRecover;
    let deadline = UnixSeconds::new(150).unwrap();
    validate_capture(&namespace, subject, mode, deadline, &original).unwrap();

    let parse = |value: &Value| -> CapturedStockCommitment {
        CapturedOrderAcceptance::parse(&serde_json::to_vec(value).unwrap())
            .unwrap()
            .into()
    };
    let alternate =
        PublicKey::from_hex("c6047f9441ed7d6d3045406e95c07cd85c778e4b8cef3ca7abac09b95c709ee5")
            .unwrap();
    let mutations = [
        ("/context/actor/participant", json!(alternate)),
        ("/context/actor/organization", json!(r.input.participant())),
        ("/context/actor/grant_id", Value::Null),
        (
            "/context/workspace_id",
            json!(WorkspaceId::from_bytes([0x71; 32])),
        ),
        (
            "/context/authority/executor_id",
            json!(ExecutorId::from_bytes([0x72; 32])),
        ),
        (
            "/context/route_digest",
            json!(RouteDigest::from_bytes([0x73; 32])),
        ),
    ];
    for (field, replacement) in mutations {
        let mut altered = wire.clone();
        let original_field = altered.pointer_mut(field).unwrap();
        assert_ne!(*original_field, replacement, "{field}");
        *original_field = replacement;
        let approved = parse(&altered).approval_intent_digest();
        altered["context"]["approval"]["intent_digest"] = json!(approved);
        assert!(
            matches!(
                StockConsentCapture::prepare(
                    namespace.clone(),
                    subject,
                    mode,
                    StockResources::all_pools(),
                    deadline,
                    parse(&altered),
                ),
                Err(OperationError::InvalidCommand)
            ),
            "{field}"
        );
    }
    for (field, changed) in [
        ("scope", json!("orders.install_terms")),
        (
            "intent_digest",
            json!(ApprovalIntentDigest::from_bytes([0x74; 32])),
        ),
    ] {
        let mut altered = wire.clone();
        altered["context"]["approval"][field] = changed;
        assert!(
            matches!(
                validate_capture(&namespace, subject, mode, deadline, &parse(&altered)),
                Err(OperationError::InvalidCommand)
            ),
            "{field}"
        );
    }

    let recovery_grant = GrantId::from_bytes([0x9a; 32]);
    let recovery = StockConsentCapture::prepare(
        namespace.clone(),
        recovery_grant,
        StockConsentMode::RecoverOnly,
        StockResources::all_pools(),
        UnixSeconds::new(151).unwrap(),
        parse(&wire),
    )
    .unwrap();
    assert_eq!(recovery.subject_grant(), recovery_grant);
    assert_eq!(recovery.mode(), StockConsentMode::RecoverOnly);
    assert_eq!(
        recovery.command().context().actor().grant_id(),
        Some(subject)
    );

    for expires in [0, 151] {
        assert!(matches!(
            validate_capture(
                &namespace,
                subject,
                mode,
                UnixSeconds::new(expires).unwrap(),
                &original,
            ),
            Err(OperationError::InvalidCommand)
        ));
    }
    assert!(matches!(
        validate_capture(&namespace, recovery_grant, mode, deadline, &original,),
        Err(OperationError::InvalidCommand)
    ));

    wire["context"]["approval"]["expires_at"] = serde_json::json!("149");
    let shorter: CapturedStockCommitment =
        CapturedOrderAcceptance::parse(&serde_json::to_vec(&wire).unwrap())
            .unwrap()
            .into();
    assert!(matches!(
        validate_capture(&namespace, subject, mode, deadline, &shorter),
        Err(OperationError::InvalidCommand)
    ));

    wire["context"]["approval"] = serde_json::Value::Null;
    let unapproved: CapturedStockCommitment =
        CapturedOrderAcceptance::parse(&serde_json::to_vec(&wire).unwrap())
            .unwrap()
            .into();
    assert!(matches!(
        validate_capture(&namespace, subject, mode, deadline, &unapproved),
        Err(OperationError::UnverifiedApproval)
    ));
    assert_eq!(
        r.store
            .stock_authority(r.input.clone(), &r.proof)
            .await
            .unwrap()
            .inventory_checkpoint(),
        Some(r.minimum)
    );
    r.store.close().await.unwrap();
}

#[tokio::test]
async fn retained_catalog_cannot_mint_initial_consent_for_captured_replacement_terms() {
    for catalog in [9, 19] {
        let r = Rig::with_catalog(Some(catalog)).await;
        let initial = r.command(&r.binding, 0x31);
        let mut wire: serde_json::Value = serde_json::from_slice(initial.protected_wire()).unwrap();
        wire["type"] = serde_json::json!("orders.install_terms");
        wire["input"] = serde_json::json!({"proposal":"61".repeat(32),"authorization":"62".repeat(32),"terms_digest":"24".repeat(32),"allocation":{"type":"automatic"}});
        wire["context"]["expected"]["agreement"] = serde_json::json!("63".repeat(32));
        wire["context"]["expected"]["seller_sequence"] = serde_json::json!("1");
        wire["context"]["approval"] = serde_json::Value::Null;
        let command = radroots_protocol::command::CapturedTermsInstallation::parse(
            &serde_json::to_vec(&wire).unwrap(),
        )
        .unwrap();
        wire["context"]["approval"] = serde_json::json!({"intent_digest":command.approval_intent_digest(),"scope":"orders.install_terms","expires_at":"150"});
        let command = radroots_protocol::command::CapturedTermsInstallation::parse(
            &serde_json::to_vec(&wire).unwrap(),
        )
        .unwrap();
        let capture = StockConsentCapture::prepare(
            SellerAuthoritySelection::from_attachment(&r.input),
            r.input.grant_id(),
            StockConsentMode::ExecuteAndRecover,
            StockResources::all_pools(),
            UnixSeconds::new(150).unwrap(),
            command,
        )
        .unwrap();
        assert_eq!(
            r.store
                .issue_stock_consent(r.binding.clone(), r.minimum, &capture, &r.proof)
                .await
                .unwrap_err(),
            OperationError::UnsupportedOperation
        );
        let mut raw = SqliteConnection::connect_with(
            &sqlx::sqlite::SqliteConnectOptions::new()
                .filename(r.path.join("stock_execution_v1.sqlite")),
        )
        .await
        .unwrap();
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT count(*) FROM stock_operations")
                .fetch_one(&mut raw)
                .await
                .unwrap(),
            0
        );
        assert_eq!(
            sqlx::query_scalar::<_, i64>("PRAGMA user_version")
                .fetch_one(&mut raw)
                .await
                .unwrap(),
            catalog
        );
        raw.close().await.unwrap();
        let receipt = committed(
            r.store
                .issue_stock_consent(
                    r.binding.clone(),
                    r.minimum,
                    &r.capture(&r.binding, 0x32),
                    &r.proof,
                )
                .await
                .unwrap(),
        );
        assert_eq!(receipt.checkpoint().revision().get(), 1);
        r.store.close().await.unwrap();
    }
}

#[tokio::test]
async fn retained_consent_scope_requires_each_original_relationship() {
    use radroots_domain::CheckpointDigest;

    let r = Rig::new().await;
    let capture = r.capture(&r.binding, 0x31);
    let receipt = committed(
        r.store
            .issue_stock_consent(r.binding.clone(), r.minimum, &capture, &r.proof)
            .await
            .unwrap(),
    );
    let mut connection = SqliteConnection::connect_with(
        &sqlx::sqlite::SqliteConnectOptions::new()
            .filename(r.path.join("stock_execution_v1.sqlite")),
    )
    .await
    .unwrap();
    let administrator = r.input.grant_id();
    let retained = read(
        &mut connection,
        &r.input,
        &r.fixture.crypto(),
        administrator,
        receipt.control_operation_id(),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(retained.receipt().unwrap(), receipt);
    let namespace = SellerAuthoritySelection::from_attachment(&r.input);
    let header = &retained.frame.header;
    let read_body = || serde_json::from_slice::<Body<'_>>(&retained.frame.body).unwrap();
    let original = read_body();
    original
        .validate_scope(header, &namespace, administrator, &retained.command)
        .unwrap();

    type BodyChange = for<'a> fn(&mut Body<'a>);
    let body_changes: &[(&str, BodyChange)] = &[
        ("empty principal", |body| body.principal.clear()),
        ("oversized principal", |body| {
            body.principal = "a".repeat(129)
        }),
        ("control character in principal", |body| {
            body.principal.push('\n')
        }),
        ("missing grant revision", |body| {
            body.grant_revision = Sequence::new(0).unwrap()
        }),
        ("missing observation", |body| {
            body.observed_at = UnixSeconds::new(0).unwrap()
        }),
        ("grant expired at observation", |body| {
            body.grant_expires = body.observed_at
        }),
        ("consent expired at observation", |body| {
            body.expires = body.observed_at
        }),
        ("consent extends past grant", |body| {
            body.expires = UnixSeconds::new(body.grant_expires.get() + 1).unwrap()
        }),
        ("wrong minimum revision", |body| {
            body.minimum_revision = Sequence::new(1).unwrap()
        }),
        ("head without a minimum revision", |body| {
            body.minimum_head = Some(CheckpointDigest::from_bytes([0x73; 32]))
        }),
        ("different approved window", |body| {
            body.expires = UnixSeconds::new(body.expires.get() - 1).unwrap()
        }),
        ("different subject witness", |body| {
            body.subject_digest[0] ^= 1
        }),
    ];
    for (field, change) in body_changes {
        let mut invalid = read_body();
        change(&mut invalid);
        assert!(
            matches!(
                invalid.validate_scope(header, &namespace, administrator, &retained.command),
                Err(OperationError::RecoveryRequired)
            ),
            "{field}"
        );
    }
    type HeaderChange = fn(&mut ledger::Header);
    let header_changes: &[(&str, HeaderChange)] = &[
        ("missing subject", |header| header.subject_grant = None),
        ("missing original operation", |header| {
            header.related_operation = None
        }),
        ("missing order", |header| header.order = None),
    ];
    let header_bytes = serde_json::to_vec(header).unwrap();
    for (field, change) in header_changes {
        let mut invalid: ledger::Header = serde_json::from_slice(&header_bytes).unwrap();
        change(&mut invalid);
        assert!(
            matches!(
                original.validate_scope(&invalid, &namespace, administrator, &retained.command),
                Err(OperationError::RecoveryRequired)
            ),
            "{field}"
        );
    }
    let other = Rig::new().await;
    let other_namespace = SellerAuthoritySelection::from_attachment(&other.input);
    assert!(matches!(
        original.validate_scope(header, &other_namespace, administrator, &retained.command),
        Err(OperationError::RecoveryRequired)
    ));
    let mut invalid = read_body();
    invalid.selection = namespace.attachment(other.input.grant_id()).unwrap();
    assert!(matches!(
        invalid.validate_scope(header, &namespace, administrator, &retained.command),
        Err(OperationError::RecoveryRequired)
    ));
    let different_administrator = other.input.grant_id();
    assert_ne!(different_administrator, administrator);
    assert!(matches!(
        read(
            &mut connection,
            &r.input,
            &r.fixture.crypto(),
            different_administrator,
            receipt.control_operation_id(),
        )
        .await,
        Err(OperationError::RecoveryRequired)
    ));
    assert_eq!(
        read(
            &mut connection,
            &r.input,
            &r.fixture.crypto(),
            administrator,
            receipt.control_operation_id(),
        )
        .await
        .unwrap()
        .unwrap()
        .receipt()
        .unwrap(),
        receipt
    );
    other.store.close().await.unwrap();
    connection.close().await.unwrap();
    r.store.close().await.unwrap();
}

#[tokio::test]
async fn original_consent_replays_after_expiry_and_survives_physical_progress_and_reopen() {
    let r = Rig::new().await;
    let capture = r.capture(&r.binding, 0x31);
    let receipt = committed(
        r.store
            .issue_stock_consent(r.binding.clone(), r.minimum, &capture, &r.proof)
            .await
            .unwrap(),
    );
    assert_eq!(
        receipt.control_operation_id(),
        capture.control_operation_id()
    );
    assert_eq!(receipt.transaction_id(), capture.transaction_id());
    assert_eq!(receipt.command_digest(), capture.command().digest());
    assert_eq!(receipt.checkpoint().revision().get(), 1);
    let minimum = r.physical(0x41, receipt.checkpoint()).await;
    assert_eq!(minimum.revision().get(), 2);
    let replay = r.capture(&r.binding, 0x31);
    assert_ne!(
        replay.control_operation_id(),
        capture.control_operation_id()
    );
    r.clock.0.store(160, Ordering::SeqCst);
    assert_eq!(
        committed(
            r.store
                .issue_stock_consent(r.binding.clone(), minimum, &replay, &r.proof)
                .await
                .unwrap()
        ),
        receipt
    );
    let fresh = r.capture(&r.binding, 0x32);
    assert_eq!(
        r.store
            .issue_stock_consent(r.binding.clone(), minimum, &fresh, &r.proof)
            .await,
        Err(OperationError::DeadlineExceeded)
    );
    assert_eq!(
        r.store
            .stock_consent(
                r.binding.clone(),
                minimum,
                capture.command().context().operation_id(),
                r.input.grant_id(),
                &r.proof
            )
            .await
            .unwrap(),
        Some(receipt.clone())
    );
    assert_eq!(
        r.store
            .inventory_operation(
                r.binding.clone(),
                minimum,
                capture.control_operation_id(),
                None,
                r.proof
                    .with_secret(|v| AttachmentProof::from_protected_input(v))
                    .unwrap()
            )
            .await,
        Err(OperationError::IdempotencyConflict)
    );
    r.store.close().await.unwrap();
    let store = NativeWorkspace::open_seller_stock(
        &r.path,
        r.input.clone(),
        r.fixture.crypto(),
        r.clock.clone(),
    )
    .await
    .unwrap();
    let binding = store.authenticate(r.input.clone(), &r.proof).await.unwrap();
    assert_eq!(
        store
            .stock_consent(
                binding,
                minimum,
                capture.command().context().operation_id(),
                r.input.grant_id(),
                &r.proof
            )
            .await
            .unwrap(),
        Some(receipt)
    );
    store.close().await.unwrap();
}

#[tokio::test]
async fn physical_grant_cannot_issue_business_consent_but_can_read_its_own_issuance() {
    let r = Rig::new().await;
    let subject = StockGrantEnrollment::prepare(
        &SellerAuthoritySelection::from_attachment(&r.input),
        "physical-device".into(),
        UnixSeconds::new(190).unwrap(),
        StockGrantScope::full_inventory(),
    )
    .unwrap();
    assert!(matches!(
        r.store
            .enroll_stock_grant(r.binding.clone(), r.minimum, &r.proof, &subject)
            .await
            .unwrap(),
        StockGrantOutcome::Committed(_)
    ));
    let minimum = r
        .store
        .stock_authority(r.input.clone(), &r.proof)
        .await
        .unwrap()
        .inventory_checkpoint()
        .unwrap();
    let child = r
        .store
        .authenticate(subject.input().clone(), subject.proof())
        .await
        .unwrap();
    let capture = r.capture(&child, 0x31);
    assert_eq!(
        r.store
            .issue_stock_consent(child.clone(), minimum, &capture, subject.proof())
            .await,
        Err(OperationError::Unauthorized)
    );
    let admin = r
        .store
        .authenticate(r.input.clone(), &r.proof)
        .await
        .unwrap();
    let receipt = committed(
        r.store
            .issue_stock_consent(admin.clone(), minimum, &capture, &r.proof)
            .await
            .unwrap(),
    );
    assert_eq!(
        r.store
            .stock_consent(
                child.clone(),
                receipt.checkpoint(),
                capture.command().context().operation_id(),
                subject.input().grant_id(),
                subject.proof()
            )
            .await
            .unwrap(),
        Some(receipt.clone())
    );
    assert_eq!(
        r.store
            .stock_consent(
                r.binding.clone(),
                receipt.checkpoint(),
                OperationId::from_bytes([0x55; 32]),
                r.input.grant_id(),
                &r.proof
            )
            .await
            .unwrap(),
        None
    );
    let admin_capture = r.capture(&admin, 0x32);
    let admin_receipt = committed(
        r.store
            .issue_stock_consent(
                admin.clone(),
                receipt.checkpoint(),
                &admin_capture,
                &r.proof,
            )
            .await
            .unwrap(),
    );
    let operation = admin_capture.command().context().operation_id();
    assert_eq!(
        r.store
            .stock_consent(
                child,
                admin_receipt.checkpoint(),
                operation,
                r.input.grant_id(),
                subject.proof()
            )
            .await,
        Err(OperationError::Unauthorized)
    );
    assert_eq!(
        r.store
            .stock_consent(
                admin,
                admin_receipt.checkpoint(),
                operation,
                r.input.grant_id(),
                &r.proof
            )
            .await
            .unwrap(),
        Some(admin_receipt.clone())
    );
    assert_eq!(
        r.store
            .stock_authority(r.input.clone(), &r.proof)
            .await
            .unwrap()
            .inventory_checkpoint(),
        Some(admin_receipt.checkpoint())
    );
    r.store.close().await.unwrap();
}

#[tokio::test]
async fn original_consent_cannot_be_issued_in_a_different_workspace() {
    let original = Rig::new().await;
    let other = Rig::new().await;
    let capture = original.capture(&original.binding, 0x31);
    assert_ne!(original.input.workspace_id(), other.input.workspace_id());
    assert_eq!(
        other
            .store
            .issue_stock_consent(other.binding.clone(), other.minimum, &capture, &other.proof)
            .await,
        Err(OperationError::Unauthorized)
    );
    assert_eq!(
        other
            .store
            .stock_authority(other.input.clone(), &other.proof)
            .await
            .unwrap()
            .inventory_checkpoint(),
        Some(other.minimum)
    );
    let receipt = committed(
        original
            .store
            .issue_stock_consent(
                original.binding.clone(),
                original.minimum,
                &capture,
                &original.proof,
            )
            .await
            .unwrap(),
    );
    assert_eq!(receipt.transaction_id(), capture.transaction_id());
    other.store.close().await.unwrap();
    original.store.close().await.unwrap();
}

#[tokio::test]
async fn changed_natural_index_cannot_turn_retained_consent_into_absence() {
    let r = Rig::new().await;
    let capture = r.capture(&r.binding, 0x31);
    let receipt = committed(
        r.store
            .issue_stock_consent(r.binding.clone(), r.minimum, &capture, &r.proof)
            .await
            .unwrap(),
    );
    let minimum = r.physical(0x41, receipt.checkpoint()).await;
    let mut raw = SqliteConnection::connect_with(
        &sqlx::sqlite::SqliteConnectOptions::new()
            .filename(r.path.join("stock_execution_v1.sqlite")),
    )
    .await
    .unwrap();
    sqlx::query("UPDATE stock_operations SET related_operation=? WHERE operation_id=?")
        .bind([0x77_u8; 32].as_slice())
        .bind(receipt.control_operation_id().as_bytes().as_slice())
        .execute(&mut raw)
        .await
        .unwrap();
    assert_eq!(
        r.store
            .stock_consent(
                r.binding.clone(),
                minimum,
                capture.command().context().operation_id(),
                r.input.grant_id(),
                &r.proof
            )
            .await,
        Err(OperationError::RecoveryRequired)
    );
    assert_eq!(
        r.store
            .issue_stock_consent(r.binding.clone(), minimum, &capture, &r.proof)
            .await,
        Err(OperationError::RecoveryRequired)
    );
    sqlx::query("UPDATE stock_operations SET related_operation=? WHERE operation_id=?")
        .bind(
            capture
                .command()
                .context()
                .operation_id()
                .as_bytes()
                .as_slice(),
        )
        .bind(receipt.control_operation_id().as_bytes().as_slice())
        .execute(&mut raw)
        .await
        .unwrap();
    assert_eq!(
        r.store
            .stock_consent(
                r.binding.clone(),
                minimum,
                capture.command().context().operation_id(),
                r.input.grant_id(),
                &r.proof
            )
            .await
            .unwrap(),
        Some(receipt)
    );
    raw.close().await.unwrap();
    r.store.close().await.unwrap();
}

#[tokio::test]
async fn every_issuance_write_window_rolls_back_without_advancing_the_root() {
    for (trigger, expected) in [
        (
            "CREATE TRIGGER fault BEFORE INSERT ON stock_operations BEGIN SELECT RAISE(ABORT,'fixture'); END",
            OperationError::StorageFailure,
        ),
        (
            "CREATE TRIGGER fault BEFORE INSERT ON stock_operation_parts BEGIN SELECT RAISE(ABORT,'fixture'); END",
            OperationError::StorageFailure,
        ),
        (
            "CREATE TRIGGER fault BEFORE INSERT ON stock_operations WHEN NEW.family=1 BEGIN SELECT RAISE(IGNORE); END",
            OperationError::StorageFailure,
        ),
        (
            "CREATE TRIGGER fault BEFORE INSERT ON stock_operation_parts BEGIN SELECT RAISE(IGNORE); END",
            OperationError::StorageFailure,
        ),
        (
            "CREATE TRIGGER fault BEFORE UPDATE ON stock_authority BEGIN SELECT RAISE(ABORT,'fixture'); END",
            OperationError::StorageFailure,
        ),
        (
            "CREATE TRIGGER fault BEFORE UPDATE ON stock_authority BEGIN SELECT RAISE(IGNORE); END",
            OperationError::RecoveryRequired,
        ),
    ] {
        let r = Rig::new().await;
        let capture = r.capture(&r.binding, 0x31);
        let mut raw = SqliteConnection::connect_with(
            &sqlx::sqlite::SqliteConnectOptions::new()
                .filename(r.path.join("stock_execution_v1.sqlite")),
        )
        .await
        .unwrap();
        sqlx::raw_sql(trigger).execute(&mut raw).await.unwrap();
        assert_eq!(
            r.store
                .issue_stock_consent(r.binding.clone(), r.minimum, &capture, &r.proof)
                .await,
            Err(expected)
        );
        assert_eq!(
            r.store
                .stock_authority(r.input.clone(), &r.proof)
                .await
                .unwrap()
                .inventory_checkpoint()
                .unwrap(),
            r.minimum
        );
        let count:i64=sqlx::query_scalar("SELECT (SELECT count(*) FROM stock_operations)+(SELECT count(*) FROM stock_operation_parts)").fetch_one(&mut raw).await.unwrap();
        assert_eq!(count, 0);
        assert!(
            read(
                &mut raw,
                &r.input,
                &r.fixture.crypto(),
                r.input.grant_id(),
                capture.control_operation_id(),
            )
            .await
            .unwrap()
            .is_none()
        );
        sqlx::raw_sql("DROP TRIGGER fault")
            .execute(&mut raw)
            .await
            .unwrap();
        assert_eq!(
            committed(
                r.store
                    .issue_stock_consent(r.binding.clone(), r.minimum, &capture, &r.proof)
                    .await
                    .unwrap()
            )
            .transaction_id(),
            capture.transaction_id()
        );
        raw.close().await.unwrap();
        r.store.close().await.unwrap();
    }
}

#[tokio::test]
async fn retained_catalog6_refuses_consent_issuance_and_lookup_without_migration() {
    let r = Rig::with_catalog(Some(6)).await;
    let capture = r.capture(&r.binding, 0x31);
    assert_eq!(
        r.store
            .issue_stock_consent(r.binding.clone(), r.minimum, &capture, &r.proof)
            .await,
        Err(OperationError::UnsupportedOperation)
    );
    assert_eq!(
        r.store
            .stock_consent(
                r.binding.clone(),
                r.minimum,
                capture.command().context().operation_id(),
                r.input.grant_id(),
                &r.proof,
            )
            .await,
        Err(OperationError::UnsupportedOperation)
    );
    let receipt = r
        .store
        .stock_authority(r.input.clone(), &r.proof)
        .await
        .unwrap();
    assert_eq!(receipt.inventory_checkpoint(), Some(r.minimum));
    let mut raw = SqliteConnection::connect_with(
        &sqlx::sqlite::SqliteConnectOptions::new()
            .filename(r.path.join("stock_execution_v1.sqlite")),
    )
    .await
    .unwrap();
    let (catalog, multipart): (i64, i64) = sqlx::query_as(
        "SELECT (SELECT user_version FROM pragma_user_version),
                (SELECT count(*) FROM sqlite_master WHERE name='stock_operation_parts')",
    )
    .fetch_one(&mut raw)
    .await
    .unwrap();
    assert_eq!((catalog, multipart), (6, 0));
    raw.close().await.unwrap();
    r.store.close().await.unwrap();
}

#[tokio::test]
async fn failed_commit_keeps_the_original_anchor_and_fences_until_close_and_reopen() {
    let r = Rig::new().await;
    let capture = r.capture(&r.binding, 0x31);
    let mut raw = SqliteConnection::connect_with(
        &sqlx::sqlite::SqliteConnectOptions::new()
            .filename(r.path.join("stock_execution_v1.sqlite")),
    )
    .await
    .unwrap();
    sqlx::raw_sql("CREATE TABLE deferred_fault(value INTEGER REFERENCES stock_authority(singleton) DEFERRABLE INITIALLY DEFERRED); CREATE TRIGGER fault AFTER INSERT ON stock_operations BEGIN INSERT INTO deferred_fault VALUES(2); END").execute(&mut raw).await.unwrap();
    assert_eq!(
        r.store
            .issue_stock_consent(r.binding.clone(), r.minimum, &capture, &r.proof)
            .await
            .unwrap(),
        StockConsentOutcome::Unknown {
            control_operation: capture.control_operation_id(),
            transaction: capture.transaction_id(),
            command_operation: capture.command().context().operation_id(),
            subject: r.input.grant_id()
        }
    );
    assert_eq!(
        r.store
            .stock_consent(
                r.binding.clone(),
                r.minimum,
                capture.command().context().operation_id(),
                r.input.grant_id(),
                &r.proof
            )
            .await,
        Err(OperationError::RecoveryRequired)
    );
    assert_eq!(
        r.store.stock_authority(r.input.clone(), &r.proof).await,
        Err(WorkspaceError::RecoveryRequired)
    );
    assert_eq!(
        r.store.authenticate(r.input.clone(), &r.proof).await.err(),
        Some(WorkspaceError::RecoveryRequired)
    );
    r.store.close().await.unwrap();
    sqlx::raw_sql("DROP TRIGGER fault; DROP TABLE deferred_fault")
        .execute(&mut raw)
        .await
        .unwrap();
    raw.close().await.unwrap();
    let store = NativeWorkspace::open_seller_stock(
        &r.path,
        r.input.clone(),
        r.fixture.crypto(),
        r.clock.clone(),
    )
    .await
    .unwrap();
    let reopened = store
        .stock_authority(r.input.clone(), &r.proof)
        .await
        .unwrap();
    assert_eq!(reopened.inventory_checkpoint(), Some(r.minimum));
    let rebound = store.authenticate(r.input.clone(), &r.proof).await.unwrap();
    assert_eq!(rebound.input(), r.binding.input());
    assert_eq!(
        store
            .stock_consent(
                r.binding.clone(),
                r.minimum,
                capture.command().context().operation_id(),
                r.input.grant_id(),
                &r.proof
            )
            .await
            .unwrap(),
        None
    );
    assert_eq!(
        committed(
            store
                .issue_stock_consent(r.binding.clone(), r.minimum, &capture, &r.proof)
                .await
                .unwrap()
        )
        .transaction_id(),
        capture.transaction_id()
    );
    store.close().await.unwrap();
}

#[tokio::test]
async fn exact_resources_are_immutable_and_current_access_precedes_replay() {
    let r = Rig::new().await;
    let capture = r.capture(&r.binding, 0x31);
    let receipt = committed(
        r.store
            .issue_stock_consent(r.binding.clone(), r.minimum, &capture, &r.proof)
            .await
            .unwrap(),
    );
    let changed = StockConsentCapture::prepare(
        SellerAuthoritySelection::from_attachment(&r.input),
        r.input.grant_id(),
        StockConsentMode::ExecuteAndRecover,
        StockResources::pools(vec![PoolId::from_bytes([0x41; 32])]).unwrap(),
        UnixSeconds::new(150).unwrap(),
        r.command(&r.binding, 0x31),
    )
    .unwrap();
    assert_eq!(
        r.store
            .issue_stock_consent(r.binding.clone(), receipt.checkpoint(), &changed, &r.proof)
            .await,
        Err(OperationError::IdempotencyConflict)
    );
    let wrong = AttachmentProof::from_protected_input(&[0xA7; 32]).unwrap();
    assert_eq!(
        r.store
            .issue_stock_consent(r.binding.clone(), receipt.checkpoint(), &capture, &wrong)
            .await,
        Err(OperationError::Workspace(WorkspaceError::Unauthorized))
    );
    r.clock.0.store(99, Ordering::SeqCst);
    assert!(
        r.store
            .issue_stock_consent(r.binding.clone(), receipt.checkpoint(), &capture, &r.proof)
            .await
            .is_err()
    );
    r.clock.0.store(200, Ordering::SeqCst);
    assert_eq!(
        r.store
            .stock_consent(
                r.binding.clone(),
                receipt.checkpoint(),
                capture.command().context().operation_id(),
                r.input.grant_id(),
                &r.proof
            )
            .await,
        Err(OperationError::Workspace(WorkspaceError::GrantExpired))
    );
    r.store.close().await.unwrap();
}

#[tokio::test]
async fn fresh_recovery_consent_obeys_the_issuance_window_and_both_grant_limits() {
    let r = Rig::new().await;
    let namespace = SellerAuthoritySelection::from_attachment(&r.input);
    let subject_deadline = UnixSeconds::new(185).unwrap();
    let subject = StockGrantEnrollment::prepare(
        &namespace,
        "short-lived recovery grant".into(),
        subject_deadline,
        StockGrantScope::full_inventory(),
    )
    .unwrap();
    assert!(matches!(
        r.store
            .enroll_stock_grant(r.binding.clone(), r.minimum, &r.proof, &subject)
            .await
            .unwrap(),
        StockGrantOutcome::Committed(_)
    ));
    let minimum = r
        .store
        .stock_authority(r.input.clone(), &r.proof)
        .await
        .unwrap()
        .inventory_checkpoint()
        .unwrap();
    let subject = subject.input().grant_id();
    let missing = GrantId::from_bytes([0x75; 32]);
    assert_ne!(missing, subject);
    assert_ne!(missing, r.input.grant_id());
    let capture = |target, expires| {
        StockConsentCapture::prepare(
            namespace.clone(),
            target,
            StockConsentMode::RecoverOnly,
            StockResources::all_pools(),
            UnixSeconds::new(expires).unwrap(),
            r.command(&r.binding, 0x31),
        )
        .unwrap()
    };
    for (case, now, target, expires, error) in [
        (
            "administrator expiry",
            100,
            subject,
            201,
            OperationError::DeadlineExceeded,
        ),
        (
            "missing subject",
            100,
            missing,
            180,
            OperationError::Unauthorized,
        ),
        (
            "subject expiry",
            100,
            subject,
            186,
            OperationError::Unauthorized,
        ),
        (
            "issuance at expiry",
            160,
            subject,
            160,
            OperationError::DeadlineExceeded,
        ),
    ] {
        r.clock.0.store(now, Ordering::SeqCst);
        let admin = r
            .store
            .authenticate(r.input.clone(), &r.proof)
            .await
            .unwrap();
        let capture = capture(target, expires);
        assert_eq!(
            r.store
                .issue_stock_consent(admin.clone(), minimum, &capture, &r.proof)
                .await,
            Err(error),
            "{case}",
        );
        assert_eq!(
            r.store
                .stock_consent(
                    admin,
                    minimum,
                    capture.command().context().operation_id(),
                    target,
                    &r.proof,
                )
                .await
                .unwrap(),
            None,
            "{case}",
        );
        assert_eq!(
            r.store
                .stock_authority(r.input.clone(), &r.proof)
                .await
                .unwrap()
                .inventory_checkpoint(),
            Some(minimum),
            "{case}",
        );
    }
    let admin = r
        .store
        .authenticate(r.input.clone(), &r.proof)
        .await
        .unwrap();
    let capture = capture(subject, subject_deadline.get());
    let receipt = committed(
        r.store
            .issue_stock_consent(admin.clone(), minimum, &capture, &r.proof)
            .await
            .unwrap(),
    );
    assert_eq!(receipt.expires_at(), subject_deadline);
    assert_eq!(receipt.mode(), StockConsentMode::RecoverOnly);
    assert_eq!(
        r.store
            .stock_consent(
                admin,
                receipt.checkpoint(),
                capture.command().context().operation_id(),
                subject,
                &r.proof,
            )
            .await
            .unwrap(),
        Some(receipt)
    );
    r.store.close().await.unwrap();
}

#[tokio::test]
async fn recovery_only_can_bind_an_expired_original_command_to_an_explicit_replacement() {
    let r = Rig::new().await;
    let replacement = StockGrantEnrollment::prepare(
        &SellerAuthoritySelection::from_attachment(&r.input),
        "replacement".into(),
        UnixSeconds::new(190).unwrap(),
        StockGrantScope::full_inventory(),
    )
    .unwrap();
    assert!(matches!(
        r.store
            .enroll_stock_grant(r.binding.clone(), r.minimum, &r.proof, &replacement)
            .await
            .unwrap(),
        StockGrantOutcome::Committed(_)
    ));
    let minimum = r
        .store
        .stock_authority(r.input.clone(), &r.proof)
        .await
        .unwrap()
        .inventory_checkpoint()
        .unwrap();
    let command = r.command(&r.binding, 0x31);
    assert!(
        StockConsentCapture::prepare(
            SellerAuthoritySelection::from_attachment(&r.input),
            replacement.input().grant_id(),
            StockConsentMode::ExecuteAndRecover,
            StockResources::all_pools(),
            UnixSeconds::new(150).unwrap(),
            r.command(&r.binding, 0x31)
        )
        .is_err()
    );
    let capture = StockConsentCapture::prepare(
        SellerAuthoritySelection::from_attachment(&r.input),
        replacement.input().grant_id(),
        StockConsentMode::RecoverOnly,
        StockResources::all_pools(),
        UnixSeconds::new(180).unwrap(),
        command,
    )
    .unwrap();
    r.clock.0.store(160, Ordering::SeqCst);
    let admin = r
        .store
        .authenticate(r.input.clone(), &r.proof)
        .await
        .unwrap();
    let receipt = committed(
        r.store
            .issue_stock_consent(admin, minimum, &capture, &r.proof)
            .await
            .unwrap(),
    );
    assert_eq!(receipt.mode(), StockConsentMode::RecoverOnly);
    assert_eq!(receipt.command_digest(), capture.command().digest());
    let subject = r
        .store
        .authenticate(replacement.input().clone(), replacement.proof())
        .await
        .unwrap();
    assert_eq!(
        r.store
            .stock_consent(
                subject,
                receipt.checkpoint(),
                capture.command().context().operation_id(),
                replacement.input().grant_id(),
                replacement.proof()
            )
            .await
            .unwrap(),
        Some(receipt)
    );
    r.store.close().await.unwrap();
}

#[tokio::test]
async fn retained_catalog7_issues_original_consent_without_gaining_public_source_tables() {
    use radroots_domain::listing::ListingCoordinate;
    use radroots_storage::workspace::seller_stock::StockListingCheckpointRef;
    let r = Rig::with_catalog(Some(7)).await;
    let capture = r.capture(&r.binding, 0x31);
    let receipt = committed(
        r.store
            .issue_stock_consent(r.binding.clone(), r.minimum, &capture, &r.proof)
            .await
            .unwrap(),
    );
    assert!(
        r.store
            .stock_authority(r.input.clone(), &r.proof)
            .await
            .unwrap()
            .listing_checkpoint()
            .is_none()
    );
    let public = StockListingCheckpointRef::from_host_metadata(
        r.input.authority(),
        Sequence::new(0).unwrap(),
        None,
    )
    .unwrap()
    .with_optional_authorization(r.minimum.authorization());
    assert!(matches!(
        r.store
            .stock_listing_head(
                r.binding.clone(),
                public,
                ListingCoordinate::new(r.input.participant(), "04".repeat(16).parse().unwrap()),
                &r.proof
            )
            .await,
        Err(OperationError::UnsupportedOperation)
    ));
    let minimum = r.physical(0x41, receipt.checkpoint()).await;
    r.store.close().await.unwrap();
    let store = NativeWorkspace::open_seller_stock(
        &r.path,
        r.input.clone(),
        r.fixture.crypto(),
        r.clock.clone(),
    )
    .await
    .unwrap();
    assert_eq!(
        store
            .stock_consent(
                r.binding.clone(),
                minimum,
                capture.command().context().operation_id(),
                r.input.grant_id(),
                &r.proof
            )
            .await
            .unwrap(),
        Some(receipt)
    );
    store.close().await.unwrap();
}
