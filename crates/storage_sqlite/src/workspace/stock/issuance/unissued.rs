//! Retain an owned original invocation's refusal; this never releases stock.
use super::super::inventory::{Turn, checkpoint};
use super::*;
use radroots_domain::CheckpointDigest;
use radroots_signing::provider::ProviderError;
use zeroize::Zeroizing;

const MAGIC: &[u8; 8] = b"RDSTKN1\0";
const BYTES: usize = 105;

/// An authenticated retained fact about one original invocation, not a permit.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct StockUnissuedReceipt {
    attempt: CommitAttempt,
    claim: SigningAttemptId,
    recipient: PublicKey,
    reason: ProviderError,
    checkpoint: InventoryCheckpointRef,
}
impl StockUnissuedReceipt {
    pub const fn attempt(&self) -> CommitAttempt {
        self.attempt
    }
    pub const fn signing_attempt_id(&self) -> SigningAttemptId {
        self.claim
    }
    pub const fn recipient(&self) -> PublicKey {
        self.recipient
    }
    pub const fn reason(&self) -> ProviderError {
        self.reason
    }
    pub const fn checkpoint(&self) -> InventoryCheckpointRef {
        self.checkpoint
    }
}
/// Confirmed append versus actual transaction uncertainty, never business success.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum StockUnissuedOutcome {
    Committed(Box<StockUnissuedReceipt>),
    Unknown(CommitAttempt),
}

/// Private worker transport, constructed only from the owned original proof.
pub(in crate::workspace) struct Request {
    pub(in crate::workspace) binding: WorkspaceBinding,
    claim: SigningAttemptId,
    operation: OperationId,
    digest: CommandDigest,
    recipient: PublicKey,
    intent: [u8; 32],
    reason: RefusalReason,
}
impl Request {
    fn from_observation(
        binding: WorkspaceBinding,
        value: &StockUnissuedInvocation,
    ) -> Result<Self, OperationError> {
        let original = value.attempt();
        if binding.input().workspace_id() != original.attempt().workspace_id()
            || binding.actor().participant() != original.bound_plan().preparation().rumor().author()
        {
            return Err(OperationError::InvalidEvidence);
        }
        Ok(Self {
            binding,
            claim: original.attempt_id(),
            operation: original.attempt().operation_id(),
            digest: original.attempt().command_digest(),
            recipient: original.recipient(),
            intent: *original.binding().digest(),
            reason: RefusalReason::from_provider(value.reason())?,
        })
    }
    pub(in crate::workspace) fn attempt(&self) -> CommitAttempt {
        CommitAttempt::new(
            self.binding.input().workspace_id(),
            self.operation,
            self.digest,
            None,
        )
    }
}
#[derive(Clone, Copy)]
struct RefusalReason {
    code: u8,
    provider: ProviderError,
}
impl RefusalReason {
    const CODES: [(u8, ProviderError); 9] = [
        (1, ProviderError::InvalidInput),
        (2, ProviderError::LimitExceeded),
        (3, ProviderError::UnsupportedVersion),
        (4, ProviderError::CapabilityUnavailable),
        (5, ProviderError::IdentityChanged),
        (6, ProviderError::AuthenticationFailed),
        (7, ProviderError::Cancelled),
        (8, ProviderError::DeadlineExceeded),
        (9, ProviderError::ProviderFailure),
    ];

    fn from_provider(provider: ProviderError) -> Result<Self, OperationError> {
        Self::CODES
            .iter()
            .find_map(|&(code, candidate)| {
                (candidate == provider).then_some(Self { code, provider })
            })
            .ok_or(OperationError::UnsupportedOperation)
    }

    fn from_wire(code: u8) -> Result<Self, OperationError> {
        Self::CODES
            .iter()
            .find_map(|&(candidate, provider)| {
                (candidate == code).then_some(Self { code, provider })
            })
            .ok_or(OperationError::RecoveryRequired)
    }
}

fn body(original: &claim::codec::Retained, reason: RefusalReason) -> Zeroizing<Vec<u8>> {
    let mut bytes = Zeroizing::new(Vec::with_capacity(BYTES));
    bytes.extend_from_slice(MAGIC);
    bytes.extend_from_slice(original.frame.header.operation.as_bytes());
    bytes.extend_from_slice(original.frame.header.transaction.as_bytes());
    bytes.extend_from_slice(original.frame.header.head.as_bytes());
    bytes.push(reason.code);
    bytes
}
fn head(header: &ledger::Header, body: &[u8]) -> CheckpointDigest {
    let mut hash = Sha256::new();
    hash.update(b"radroots.seller_stock.original_unissued_chain.v1\0");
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
    hash.update(Sha256::digest(body));
    CheckpointDigest::from_bytes(hash.finalize().into())
}
fn receipt(
    input: &AttachmentInput,
    header: &ledger::Header,
    original: &claim::codec::Retained,
    reason: RefusalReason,
) -> Result<StockUnissuedReceipt, OperationError> {
    Ok(StockUnissuedReceipt {
        attempt: CommitAttempt::new(
            input.workspace_id(),
            original.report.attempt().operation_id(),
            header.digest,
            Some(header.transaction),
        ),
        claim: original.report.attempt_id(),
        recipient: original.report.recipient(),
        reason: reason.provider,
        checkpoint: InventoryCheckpointRef::from_host_metadata(
            input.authority(),
            header.revision,
            Some(header.head),
        )?,
    })
}
pub(in crate::workspace::stock) struct Retained {
    frame: ledger::Retained,
    value: Box<StockUnissuedReceipt>,
    projection: Projection,
}
impl Retained {
    pub(in crate::workspace::stock) fn identity(&self) -> checkpoint::EntryIdentity {
        checkpoint::EntryIdentity {
            operation: self.frame.header.operation,
            revision: self.frame.header.revision,
            head: self.frame.header.head,
            protected_digest: Sha256::digest(&self.frame.protected).into(),
        }
    }
    pub(in crate::workspace::stock) fn receipt(&self) -> StockUnissuedReceipt {
        *self.value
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
            installation: None,
            header: self.frame.header,
            protected: self.frame.protected,
            parts_witness: self.frame.parts_witness,
            pools: vec![],
            mapping: None,
            movements: vec![],
            signing: Some(self.projection),
            local_record: None,
        }
    }
}
struct OriginalReference {
    entry: OperationId,
    transaction: TransactionId,
    head: CheckpointDigest,
}

impl OriginalReference {
    fn decode(family: ledger::Family, raw: &[u8]) -> Result<Self, OperationError> {
        if family != ledger::Family::OriginalUnissued || raw.len() != BYTES || &raw[..8] != MAGIC {
            return Err(OperationError::RecoveryRequired);
        }
        let word = |start, end| {
            raw[start..end]
                .try_into()
                .map_err(|_| OperationError::RecoveryRequired)
        };
        Ok(Self {
            entry: OperationId::from_bytes(word(8, 40)?),
            transaction: TransactionId::from_bytes(word(40, 72)?),
            head: CheckpointDigest::from_bytes(word(72, 104)?),
        })
    }

    fn confirm(
        &self,
        header: &ledger::Header,
        original: &ledger::Header,
        raw: &[u8],
    ) -> Result<(), OperationError> {
        if original.transaction != self.transaction
            || original.head != self.head
            || header.actor != original.actor
            || !header.continues_order(original)
            || head(header, raw) != header.head
        {
            return Err(OperationError::RecoveryRequired);
        }
        Ok(())
    }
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
    let raw = frame.body.as_slice();
    let reference = OriginalReference::decode(frame.header.family, raw)?;
    let original = Box::pin(claim::read_entry(
        connection,
        input,
        crypto,
        reference.entry,
    ))
    .await?
    .ok_or(OperationError::RecoveryRequired)?;
    reference.confirm(&frame.header, &original.frame.header, raw)?;
    let reason = RefusalReason::from_wire(raw[104])?;
    let projection = Projection {
        operation: original.report.attempt().operation_id(),
        recipient: original.report.recipient(),
        kind: ProjectionKind::OriginalUnissued(reason.code),
    };
    let value = receipt(input, &frame.header, &original, reason)?;
    let retained = Retained {
        frame,
        value: Box::new(value),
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
    let entry:Option<Vec<u8>>=sqlx::query_scalar("SELECT CASE WHEN length(entry_id)=32 THEN entry_id END FROM stock_original_unissued WHERE actor=? AND operation_id=? AND recipient=?")
        .bind(input.participant().as_bytes().as_slice()).bind(operation.as_bytes().as_slice()).bind(recipient.as_bytes().as_slice())
        .fetch_optional(&mut *connection).await.map_err(|_|OperationError::RecoveryRequired)?;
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
pub(in crate::workspace) async fn capture(
    turn: &mut Turn<'_>,
    request: Request,
    proof: AttachmentProof,
) -> Result<StockUnissuedOutcome, OperationError> {
    if *turn.uncertain {
        return Err(OperationError::RecoveryRequired);
    }
    turn.namespace.validate()?;
    let input = request.binding.input();
    if !SellerAuthoritySelection::from_attachment(turn.selected).matches_attachment(input) {
        return Err(OperationError::Unauthorized);
    }
    let (authority, record, root, grant) =
        super::super::read(turn.connection, input, turn.crypto).await?;
    if !matches!(authority.catalog, 14..=20) {
        return Err(OperationError::UnsupportedOperation);
    }
    record.authenticate_retained_capture(input, &proof)?;
    let original = Box::pin(claim::read_entry(
        turn.connection,
        input,
        turn.crypto,
        OperationId::from_bytes(*request.claim.as_bytes()),
    ))
    .await?
    .ok_or(OperationError::RecoveryRequired)?;
    if original.frame.header.actor != request.binding.actor()
        || original.report.attempt().operation_id() != request.operation
        || original.report.attempt().command_digest() != request.digest
        || original.report.recipient() != request.recipient
        || original.report.binding().digest() != &request.intent
    {
        return Err(OperationError::InvalidEvidence);
    }
    let before = authority
        .inventory
        .ok_or(OperationError::RecoveryRequired)?;
    let witness = Box::pin(checkpoint::authenticate_minimum(
        turn.connection,
        turn.selected,
        turn.crypto,
        &request.binding,
        &authority,
        InventoryCheckpointRef::from_host_metadata(
            input.authority(),
            Sequence::new(0).map_err(|_| WorkspaceError::InvalidInput)?,
            None,
        )?,
    ))
    .await?;
    let existing = Box::pin(lookup(
        turn.connection,
        input,
        turn.crypto,
        request.operation,
        request.recipient,
    ))
    .await?;
    let (frame, updated_root, value) = if let Some(retained) = &existing {
        if retained.value.claim != request.claim || retained.value.reason != request.reason.provider
        {
            return Err(OperationError::RecoveryRequired);
        }
        (None, None, *retained.value)
    } else {
        let entry = OperationId::from_bytes(super::super::super::random()?);
        let transaction = TransactionId::from_bytes(super::super::super::random()?);
        let revision = Sequence::new(
            before
                .revision
                .get()
                .checked_add(1)
                .ok_or(WorkspaceError::Capacity)?,
        )
        .map_err(|_| WorkspaceError::Capacity)?;
        let body = body(&original, request.reason);
        let mut header = ledger::Header {
            version: 5,
            family: ledger::Family::OriginalUnissued,
            namespace: SellerAuthoritySelection::from_attachment(turn.selected),
            actor: original.frame.header.actor,
            operation: entry,
            digest: original.frame.header.digest,
            transaction,
            revision,
            previous: before.head,
            head: CheckpointDigest::from_bytes([0; 32]),
            pool: None,
            order: original.frame.header.order,
            related_operation: original.frame.header.related_operation,
            subject_grant: None,
            bytes: 0,
            parts: 0,
            body_digest: [0; 32],
        };
        header.head = head(&header, &body);
        let value = receipt(input, &header, &original, request.reason)?;
        let mut next = authority.clone();
        next.inventory = Some(InventoryCheckpoint {
            revision,
            head: Some(header.head),
            ..before
        });
        let frame = ledger::prepare(turn.crypto, input, header, &body).await?;
        let updated = turn
            .crypto
            .seal_stock_root(input, next.catalog, &next.encode()?)
            .await?;
        (Some(frame), Some(updated), value)
    };
    let mut tx = turn
        .connection
        .begin_with("BEGIN IMMEDIATE")
        .await
        .map_err(|_| OperationError::StorageFailure)?;
    let changed:Result<(),OperationError>=async {
        turn.namespace.validate()?;
        super::super::unchanged(&mut tx,input,authority.catalog,&root,&grant).await?;
        record.authenticate_retained_capture(input,&proof)?;
        witness.confirm(&mut tx).await?;original.confirm(&mut tx).await?;
        if let Some(retained)=&existing {retained.confirm(&mut tx).await?;}
        if let Some(frame)=&frame {
            frame.insert_record(&mut tx).await?;
            let inserted = sqlx::query("INSERT INTO stock_original_unissued(actor,operation_id,recipient,reason,entry_id) VALUES(?,?,?,?,?)")
                .bind(input.participant().as_bytes().as_slice()).bind(request.operation.as_bytes().as_slice())
                .bind(request.recipient.as_bytes().as_slice()).bind(i64::from(request.reason.code))
                .bind(frame.header.operation.as_bytes().as_slice()).execute(&mut *tx).await;
            ledger::require_single_insert(inserted)?;
            let updated=sqlx::query("UPDATE stock_authority SET protected=? WHERE singleton=1 AND protected=?")
                .bind(updated_root.as_ref().ok_or(OperationError::RecoveryRequired)?).bind(&root)
                .execute(&mut *tx).await.map_err(|_|OperationError::StorageFailure)?;
            if updated.rows_affected()!=1 {return Err(OperationError::RecoveryRequired);}
        }
        turn.namespace.validate()?;Ok(())
    }.await;
    if let Err(error) = changed {
        if tx.rollback().await.is_err() {
            *turn.uncertain = true;
            return Ok(StockUnissuedOutcome::Unknown(value.attempt));
        }
        return Err(error);
    }
    let done = if frame.is_some() {
        tx.commit().await
    } else {
        tx.rollback().await
    };
    if done.is_err() {
        *turn.uncertain = true;
        return Ok(StockUnissuedOutcome::Unknown(value.attempt));
    }
    Ok(StockUnissuedOutcome::Committed(Box::new(value)))
}
pub(in crate::workspace) async fn read(
    turn: &mut Turn<'_>,
    request: StockClaimRequest,
    proof: AttachmentProof,
) -> Result<Option<StockUnissuedReceipt>, OperationError> {
    let auth = super::super::signing_plan::load(
        turn,
        &request.binding,
        request.minimum,
        request.operation,
        request.digest,
        &proof,
    )
    .await?;
    if !matches!(auth.access.authority.catalog, 14..=20) {
        return Err(OperationError::UnsupportedOperation);
    }
    let witness = Box::pin(checkpoint::authenticate_minimum(
        turn.connection,
        turn.selected,
        turn.crypto,
        &auth.access.current,
        &auth.access.authority,
        InventoryCheckpointRef::from_host_metadata(
            turn.selected.authority(),
            Sequence::new(0).map_err(|_| WorkspaceError::InvalidInput)?,
            None,
        )?,
    ))
    .await?;
    let retained = Box::pin(lookup(
        turn.connection,
        turn.selected,
        turn.crypto,
        request.operation,
        request.recipient,
    ))
    .await?;
    let mut tx = turn
        .connection
        .begin_with("BEGIN IMMEDIATE")
        .await
        .map_err(|_| OperationError::StorageFailure)?;
    let checked: Result<(), OperationError> = async {
        witness.confirm(&mut tx).await?;
        if let Some(value) = &retained {
            value.confirm(&mut tx).await?;
        }
        auth.confirm(&mut tx, turn.namespace, turn.clock, &proof, false)
            .await?;
        Ok(())
    }
    .await;
    if tx.rollback().await.is_err() {
        *turn.uncertain = true;
        return Err(OperationError::RecoveryRequired);
    }
    checked?;
    Ok(retained.map(|v| *v.value))
}
impl super::super::NativeWorkspace {
    /// Borrows the actual owned original observation. Failed/uncertain writes
    /// leave that observation available; no new issuance or stock effect occurs.
    pub async fn capture_stock_original_unissued(
        &self,
        binding: WorkspaceBinding,
        observation: &StockUnissuedInvocation,
        proof: &AttachmentProof,
    ) -> Result<StockUnissuedOutcome, OperationError> {
        self.worker
            .capture_stock_original_unissued(
                Request::from_observation(binding, observation)?,
                proof.with_secret(|bytes| AttachmentProof::from_protected_input(bytes))?,
                false,
            )
            .await
    }
    /// Reconciles only original material on this namespace's retained owner.
    pub async fn reconcile_stock_original_unissued(
        &self,
        binding: WorkspaceBinding,
        observation: &StockUnissuedInvocation,
        proof: &AttachmentProof,
    ) -> Result<StockUnissuedOutcome, OperationError> {
        self.worker
            .capture_stock_original_unissued(
                Request::from_observation(binding, observation)?,
                proof.with_secret(|bytes| AttachmentProof::from_protected_input(bytes))?,
                true,
            )
            .await
    }
    /// Reads the authenticated original invocation fact; never a release permit.
    pub async fn stock_original_unissued(
        &self,
        request: StockClaimRequest,
        proof: &AttachmentProof,
    ) -> Result<Option<StockUnissuedReceipt>, OperationError> {
        self.worker
            .stock_original_unissued(
                request,
                proof.with_secret(|bytes| AttachmentProof::from_protected_input(bytes))?,
            )
            .await
    }
}

#[cfg(test)]
pub(in crate::workspace::stock) async fn verify_retained_original_reference(
    connection: &mut SqliteConnection,
    input: &AttachmentInput,
    crypto: &WorkspaceCrypto,
    receipt: StockUnissuedReceipt,
) {
    let entry: Vec<u8> = sqlx::query_scalar(
        "SELECT entry_id FROM stock_original_unissued WHERE actor=? AND operation_id=? AND recipient=?",
    )
    .bind(input.participant().as_bytes().as_slice())
    .bind(receipt.attempt().operation_id().as_bytes().as_slice())
    .bind(receipt.recipient().as_bytes().as_slice())
    .fetch_one(&mut *connection)
    .await
    .unwrap();
    let frame = ledger::read(
        connection,
        input,
        crypto,
        OperationId::from_bytes(entry.try_into().unwrap()),
    )
    .await
    .unwrap()
    .unwrap();
    let raw = frame.body.as_slice();
    let reference = OriginalReference::decode(frame.header.family, raw).unwrap();
    assert_eq!(
        reference.entry.as_bytes(),
        receipt.signing_attempt_id().as_bytes()
    );
    let original = ledger::read(connection, input, crypto, reference.entry)
        .await
        .unwrap()
        .unwrap();
    reference
        .confirm(&frame.header, &original.header, raw)
        .unwrap();
    assert!(matches!(
        OriginalReference::decode(ledger::Family::SigningClaim, raw),
        Err(OperationError::RecoveryRequired)
    ));
    assert!(matches!(
        OriginalReference::decode(frame.header.family, &raw[..BYTES - 1]),
        Err(OperationError::RecoveryRequired)
    ));
    let mut bad_magic = Zeroizing::new(raw.to_vec());
    bad_magic[0] ^= 1;
    assert!(matches!(
        OriginalReference::decode(frame.header.family, &bad_magic),
        Err(OperationError::RecoveryRequired)
    ));
    for offset in [40, 72] {
        let mut different = Zeroizing::new(raw.to_vec());
        different[offset] ^= 1;
        let changed = OriginalReference::decode(frame.header.family, &different).unwrap();
        assert_eq!(
            changed.confirm(&frame.header, &original.header, &different),
            Err(OperationError::RecoveryRequired),
            "original reference at {offset}",
        );
    }

    let mut changed = frame.header;
    let actor = changed.actor;
    changed.actor = radroots_domain::ActorRef::new(
        actor.participant(),
        actor.role(),
        None,
        Some(GrantId::from_bytes([0xf2; 32])),
    );
    assert_eq!(
        reference.confirm(&changed, &original.header, raw),
        Err(OperationError::RecoveryRequired),
    );
    changed.actor = actor;
    let related = changed.related_operation.take();
    assert_eq!(
        reference.confirm(&changed, &original.header, raw),
        Err(OperationError::RecoveryRequired),
    );
    changed.related_operation = related;
    changed.head = CheckpointDigest::from_bytes([0xf3; 32]);
    assert_eq!(
        reference.confirm(&changed, &original.header, raw),
        Err(OperationError::RecoveryRequired),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn original_refusal_reasons_preserve_the_retained_byte_mapping() {
        let expected = [
            ProviderError::InvalidInput,
            ProviderError::LimitExceeded,
            ProviderError::UnsupportedVersion,
            ProviderError::CapabilityUnavailable,
            ProviderError::IdentityChanged,
            ProviderError::AuthenticationFailed,
            ProviderError::Cancelled,
            ProviderError::DeadlineExceeded,
            ProviderError::ProviderFailure,
        ];
        for (code, provider) in (1..=9).zip(expected) {
            assert_eq!(RefusalReason::from_provider(provider).unwrap().code, code);
            assert_eq!(RefusalReason::from_wire(code).unwrap().provider, provider);
        }
        for code in [0, 10, u8::MAX] {
            assert!(matches!(
                RefusalReason::from_wire(code),
                Err(OperationError::RecoveryRequired)
            ));
        }
    }
}
