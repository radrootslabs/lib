//! A confirmed current-catalog replay admission precedes every returned permit.
use super::super::inventory::Turn;
use super::*;
use radroots_domain::CheckpointDigest;
use radroots_storage::workspace::seller_stock::StockAuthorizationRef;
use zeroize::Zeroizing;

const MAGIC: &[u8; 8] = b"RDSTRP1\0";
const BYTES: usize = 184;

/// Authenticated first admission of possible exact replay, never a dispatch or
/// nonissuance certificate. Later current authorization does not erase this fact.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct StockReplayAdmissionReceipt {
    attempt: CommitAttempt,
    claim: SigningAttemptId,
    recipient: PublicKey,
    observed_at: UnixSeconds,
    authorization: StockAuthorizationRef,
    checkpoint: InventoryCheckpointRef,
}
impl StockReplayAdmissionReceipt {
    /// Original operation and confirmed first admission transaction.
    pub const fn attempt(&self) -> CommitAttempt {
        self.attempt
    }
    /// Exact original durable signing claim.
    pub const fn signing_attempt_id(&self) -> SigningAttemptId {
        self.claim
    }
    /// Original recipient, independently of other recipient observations.
    pub const fn recipient(&self) -> PublicKey {
        self.recipient
    }
    /// First checked authorization observation, captured before protection IO.
    /// Permission and the original window are rechecked before actual commit.
    pub const fn observed_at(&self) -> UnixSeconds {
        self.observed_at
    }
    /// Authenticated grant-set observation captured by the first admission.
    pub const fn authorization(&self) -> StockAuthorizationRef {
        self.authorization
    }
    /// Protected first admission checkpoint; metadata supplies no permission.
    pub const fn checkpoint(&self) -> InventoryCheckpointRef {
        self.checkpoint
    }
}
fn body(
    original: &claim::codec::Retained,
    at: UnixSeconds,
    auth: StockAuthorizationRef,
) -> Zeroizing<Vec<u8>> {
    let mut bytes = Zeroizing::new(Vec::with_capacity(BYTES));
    bytes.extend_from_slice(MAGIC);
    bytes.extend_from_slice(original.frame.header.operation.as_bytes());
    bytes.extend_from_slice(original.frame.header.transaction.as_bytes());
    bytes.extend_from_slice(original.frame.header.head.as_bytes());
    bytes.extend_from_slice(original.report.binding().digest());
    bytes.extend_from_slice(&at.get().to_be_bytes());
    bytes.extend_from_slice(&auth.generation().get().to_be_bytes());
    bytes.extend_from_slice(auth.digest().as_bytes());
    bytes
}
fn head(header: &ledger::Header, bytes: &[u8]) -> CheckpointDigest {
    let mut hash = Sha256::new();
    hash.update(b"radroots.seller_stock.replay_admission_chain.v1\0");
    hash.update(header.namespace.workspace_id().as_bytes());
    hash.update(header.namespace.authority().executor_id().as_bytes());
    hash.update(
        header
            .namespace
            .authority()
            .generation()
            .get()
            .to_be_bytes(),
    );
    hash.update(header.namespace.route_digest().as_bytes());
    hash.update(header.actor.participant().as_bytes());
    hash.update(
        header
            .actor
            .grant_id()
            .map(|v| *v.as_bytes())
            .unwrap_or([0; 32]),
    );
    hash.update(header.operation.as_bytes());
    hash.update(header.digest.as_bytes());
    hash.update(header.transaction.as_bytes());
    hash.update(header.revision.get().to_be_bytes());
    hash.update([u8::from(header.previous.is_some())]);
    hash.update(header.previous.map(|v| *v.as_bytes()).unwrap_or([0; 32]));
    hash.update(Sha256::digest(bytes));
    CheckpointDigest::from_bytes(hash.finalize().into())
}
fn receipt(
    input: &AttachmentInput,
    header: &ledger::Header,
    original: &claim::codec::Retained,
    at: UnixSeconds,
    auth: StockAuthorizationRef,
) -> Result<StockReplayAdmissionReceipt, OperationError> {
    Ok(StockReplayAdmissionReceipt {
        attempt: CommitAttempt::new(
            input.workspace_id(),
            original.report.attempt().operation_id(),
            header.digest,
            Some(header.transaction),
        ),
        claim: original.report.attempt_id(),
        recipient: original.report.recipient(),
        observed_at: at,
        authorization: auth,
        checkpoint: InventoryCheckpointRef::from_host_metadata(
            input.authority(),
            header.revision,
            Some(header.head),
        )?
        .with_authorization(auth),
    })
}
pub(in crate::workspace::stock) struct Retained {
    frame: ledger::Retained,
    value: StockReplayAdmissionReceipt,
    projection: Projection,
}
impl Retained {
    pub(in crate::workspace::stock) fn receipt(&self) -> StockReplayAdmissionReceipt {
        self.value
    }
    pub(in crate::workspace::stock) async fn confirm(
        &self,
        connection: &mut SqliteConnection,
    ) -> Result<(), OperationError> {
        self.frame.confirm_frame(connection).await?;
        self.projection
            .confirm(
                connection,
                self.frame.header.actor.participant(),
                self.frame.header.operation,
            )
            .await?;
        self.frame.confirm_movements(connection, &[]).await
    }
    pub(in crate::workspace::stock) fn into_history(self) -> ledger::HistoryEntry {
        ledger::HistoryEntry {
            deficit: None,
            delivery: None,
            envelope: None,
            aborted: None,
            preparation: None,
            local_record: None,
            installation: None,
            header: self.frame.header,
            protected: self.frame.protected,
            parts_witness: self.frame.parts_witness,
            pools: vec![],
            mapping: None,
            movements: vec![],
            signing: Some(self.projection),
        }
    }
}

fn retained_wire(family: ledger::Family, raw: &[u8]) -> Result<&[u8; BYTES], OperationError> {
    if family != ledger::Family::ReplayAdmission {
        return Err(OperationError::RecoveryRequired);
    }
    let raw: &[u8; BYTES] = raw
        .try_into()
        .map_err(|_| OperationError::RecoveryRequired)?;
    if !raw.starts_with(MAGIC) {
        return Err(OperationError::RecoveryRequired);
    }
    Ok(raw)
}

fn word<const N: usize>(raw: &[u8; BYTES], start: usize) -> Result<[u8; N], OperationError> {
    raw.get(start..start.saturating_add(N))
        .ok_or(OperationError::RecoveryRequired)?
        .try_into()
        .map_err(|_| OperationError::RecoveryRequired)
}

fn require_original(
    header: &ledger::Header,
    raw: &[u8; BYTES],
    original: &claim::codec::Retained,
    at: UnixSeconds,
) -> Result<(), OperationError> {
    use radroots_protocol::intent::SigningReplay;

    let plan = original.report.bound_plan();
    // Reading the original claim proves its time is within the bound plan.
    if original.frame.header.transaction != TransactionId::from_bytes(word(raw, 40)?)
        || original.frame.header.head != CheckpointDigest::from_bytes(word(raw, 72)?)
        || original.report.binding().digest() != &word(raw, 104)?
        || header.actor.participant() != original.frame.header.actor.participant()
        || !header.continues_order(&original.frame.header)
        || plan.plan().replay() != SigningReplay::LocalReplaySafe
        || at < original.report.claimed_at()
        || at >= plan.preparation().first_issue_deadline()
        || head(header, raw) != header.head
    {
        return Err(OperationError::RecoveryRequired);
    }
    Ok(())
}

pub(in crate::workspace::stock) async fn read_entry(
    connection: &mut SqliteConnection,
    input: &AttachmentInput,
    crypto: &WorkspaceCrypto,
    entry: OperationId,
) -> Result<Option<Retained>, OperationError> {
    let Some(frame) = ledger::read(connection, input, crypto, entry).await? else {
        return Ok(None);
    };
    let raw = retained_wire(frame.header.family, &frame.body)?;
    let original = Box::pin(claim::read_entry(
        connection,
        input,
        crypto,
        OperationId::from_bytes(word(raw, 8)?),
    ))
    .await?
    .ok_or(OperationError::RecoveryRequired)?;
    let at = UnixSeconds::new(u64::from_be_bytes(word(raw, 136)?))
        .map_err(|_| OperationError::RecoveryRequired)?;
    let authorization = StockAuthorizationRef::from_host_metadata(
        Sequence::new(u64::from_be_bytes(word(raw, 144)?))
            .map_err(|_| OperationError::RecoveryRequired)?,
        CheckpointDigest::from_bytes(word(raw, 152)?),
    )?;
    require_original(&frame.header, raw, &original, at)?;
    let projection = Projection {
        operation: original.report.attempt().operation_id(),
        recipient: original.report.recipient(),
        kind: ProjectionKind::ReplayAdmission,
    };
    let value = receipt(input, &frame.header, &original, at, authorization)?;
    let retained = Retained {
        frame,
        value,
        projection,
    };
    retained.confirm(connection).await?;
    Ok(Some(retained))
}
pub(in crate::workspace::stock) async fn lookup(
    connection: &mut SqliteConnection,
    input: &AttachmentInput,
    crypto: &WorkspaceCrypto,
    operation: OperationId,
    recipient: PublicKey,
) -> Result<Option<Retained>, OperationError> {
    let entry:Option<Vec<u8>>=sqlx::query_scalar("SELECT CASE WHEN length(entry_id)=32 THEN entry_id END FROM stock_replay_admissions WHERE actor=? AND operation_id=? AND recipient=?")
        .bind(input.participant().as_bytes().as_slice()).bind(operation.as_bytes().as_slice()).bind(recipient.as_bytes().as_slice()).fetch_optional(&mut *connection).await.map_err(|_|OperationError::RecoveryRequired)?;
    let Some(entry) = entry else { return Ok(None) };
    let retained = Box::pin(read_entry(
        connection,
        input,
        crypto,
        OperationId::from_bytes(
            entry
                .try_into()
                .map_err(|_| OperationError::RecoveryRequired)?,
        ),
    ))
    .await?
    .ok_or(OperationError::RecoveryRequired)?;
    if retained.value.attempt.operation_id() != operation || retained.value.recipient != recipient {
        return Err(OperationError::RecoveryRequired);
    }
    Ok(Some(retained))
}
pub(super) struct Pending {
    work: AdmissionWork,
    value: StockReplayAdmissionReceipt,
}

enum AdmissionWork {
    Retained(Box<Retained>),
    Fresh {
        frame: Box<ledger::Prepared>,
        root: Vec<u8>,
    },
}
impl Pending {
    pub(super) fn receipt(&self) -> StockReplayAdmissionReceipt {
        self.value
    }
    /// Called only after current authorization and all original witnesses have
    /// been rechecked in the same transaction, with no provider IO inside it.
    pub(super) async fn apply(
        &self,
        connection: &mut SqliteConnection,
        input: &AttachmentInput,
        auth: &signing_plan::Authorized,
    ) -> Result<(), OperationError> {
        let (frame, root) = match &self.work {
            AdmissionWork::Retained(old) => return old.confirm(connection).await,
            AdmissionWork::Fresh { frame, root } => (frame, root),
        };
        frame.insert_record(connection).await?;
        let inserted = sqlx::query(
            "INSERT INTO stock_replay_admissions(actor,operation_id,recipient,entry_id) VALUES(?,?,?,?)",
        )
        .bind(input.participant().as_bytes().as_slice())
        .bind(self.value.attempt.operation_id().as_bytes().as_slice())
        .bind(self.value.recipient.as_bytes().as_slice())
        .bind(frame.header.operation.as_bytes().as_slice())
        .execute(&mut *connection)
        .await;
        ledger::require_single_insert(inserted)?;
        let changed =
            sqlx::query("UPDATE stock_authority SET protected=? WHERE singleton=1 AND protected=?")
                .bind(root)
                .bind(&auth.access.root)
                .execute(connection)
                .await
                .map_err(|_| OperationError::StorageFailure)?;
        if changed.rows_affected() != 1 {
            return Err(OperationError::RecoveryRequired);
        }
        Ok(())
    }
    pub(super) fn writes(&self) -> bool {
        matches!(self.work, AdmissionWork::Fresh { .. })
    }
}
pub(super) async fn prepare(
    turn: &mut Turn<'_>,
    auth: &signing_plan::Authorized,
    original: &claim::codec::Retained,
    at: UnixSeconds,
) -> Result<Pending, OperationError> {
    let old = Box::pin(lookup(
        turn.connection,
        turn.selected,
        turn.crypto,
        original.report.attempt().operation_id(),
        original.report.recipient(),
    ))
    .await?;
    if let Some(old) = old {
        if at < old.value.observed_at {
            return Err(WorkspaceError::Unavailable.into());
        }
        if old.value.claim != original.report.attempt_id() {
            return Err(OperationError::RecoveryRequired);
        }
        let value = old.value;
        return Ok(Pending {
            work: AdmissionWork::Retained(Box::new(old)),
            value,
        });
    }
    let before = auth
        .access
        .authority
        .inventory
        .ok_or(OperationError::RecoveryRequired)?;
    let authorization = auth
        .access
        .authority
        .authorization
        .ok_or(OperationError::RecoveryRequired)?;
    let revision = Sequence::new(
        before
            .revision
            .get()
            .checked_add(1)
            .ok_or(WorkspaceError::Capacity)?,
    )
    .map_err(|_| WorkspaceError::Capacity)?;
    let bytes = body(original, at, authorization);
    let mut header = ledger::Header {
        version: 5,
        family: ledger::Family::ReplayAdmission,
        namespace: SellerAuthoritySelection::from_attachment(turn.selected),
        actor: auth.access.current.actor(),
        operation: OperationId::from_bytes(super::super::super::random()?),
        digest: original.report.attempt().command_digest(),
        transaction: TransactionId::from_bytes(super::super::super::random()?),
        revision,
        previous: before.head,
        head: CheckpointDigest::from_bytes([0; 32]),
        pool: None,
        order: original.frame.header.order,
        related_operation: Some(original.report.attempt().operation_id()),
        subject_grant: None,
        bytes: 0,
        parts: 0,
        body_digest: [0; 32],
    };
    header.head = head(&header, &bytes);
    let value = receipt(turn.selected, &header, original, at, authorization)?;
    let frame = ledger::prepare(turn.crypto, turn.selected, header, &bytes).await?;
    let mut next = auth.access.authority.clone();
    next.inventory = Some(super::super::InventoryCheckpoint {
        revision,
        head: Some(frame.header.head),
        ..before
    });
    let root = turn
        .crypto
        .seal_stock_root(turn.selected, next.catalog, &next.encode()?)
        .await?;
    Ok(Pending {
        work: AdmissionWork::Fresh {
            frame: Box::new(frame),
            root,
        },
        value,
    })
}

#[cfg(test)]
pub(in crate::workspace::stock) async fn verify_retained_replay(
    connection: &mut SqliteConnection,
    input: &AttachmentInput,
    crypto: &WorkspaceCrypto,
    receipt: StockReplayAdmissionReceipt,
) {
    let retained = lookup(
        connection,
        input,
        crypto,
        receipt.attempt().operation_id(),
        receipt.recipient(),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(retained.value, receipt);
    let mut frame = retained.frame;
    let raw = retained_wire(frame.header.family, &frame.body).unwrap();
    assert_eq!(
        retained_wire(ledger::Family::SigningClaim, raw).unwrap_err(),
        OperationError::RecoveryRequired
    );
    assert_eq!(
        retained_wire(frame.header.family, &raw[..BYTES - 1]).unwrap_err(),
        OperationError::RecoveryRequired
    );
    let mut wrong_magic = *raw;
    wrong_magic[0] ^= 1;
    assert_eq!(
        retained_wire(frame.header.family, &wrong_magic).unwrap_err(),
        OperationError::RecoveryRequired
    );
    let claim_entry = OperationId::from_bytes(word(raw, 8).unwrap());
    let original = claim::read_entry(connection, input, crypto, claim_entry)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(original.report.claimed_at(), receipt.observed_at());
    assert_eq!(original.report.attempt_id(), receipt.signing_attempt_id());
    assert!(
        read_entry(
            connection,
            input,
            crypto,
            OperationId::from_bytes([0xa9; 32])
        )
        .await
        .unwrap()
        .is_none()
    );

    let at = receipt.observed_at();
    let invalid = Err(OperationError::RecoveryRequired);
    require_original(&frame.header, raw, &original, at).unwrap();
    for start in [40, 72, 104] {
        let mut crossed = *raw;
        crossed[start] ^= 1;
        assert_eq!(
            require_original(&frame.header, &crossed, &original, at),
            invalid
        );
    }
    for time in [
        UnixSeconds::new(at.get() - 1).unwrap(),
        original
            .report
            .bound_plan()
            .preparation()
            .first_issue_deadline(),
    ] {
        assert_eq!(
            require_original(&frame.header, raw, &original, time),
            invalid
        );
    }
    frame.header.head = CheckpointDigest::from_bytes([0xaa; 32]);
    assert_eq!(require_original(&frame.header, raw, &original, at), invalid);
}
