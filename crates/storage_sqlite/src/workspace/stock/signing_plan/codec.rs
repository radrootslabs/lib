use super::*;
use zeroize::Zeroizing;
const MAGIC: &[u8] = b"radroots.stock.signing_plan.v1\0";
pub(super) const PREFIX_BYTES: usize = MAGIC.len() + 32 * 5 + 8 * 2;
pub(in crate::workspace::stock) struct Retained {
    pub frame: ledger::Retained,
    pub bound: StockBoundSigningPlan,
}
pub(super) fn encode(
    original: &acceptance::codec::Retained,
    plan: &CommerceSigningPlan,
    at: UnixSeconds,
) -> Result<Zeroizing<Vec<u8>>, OperationError> {
    if at < original.receipt.prepared_at() || at >= original.receipt.first_issue_deadline() {
        return Err(OperationError::DeadlineExceeded);
    }
    let length = PREFIX_BYTES + plan.protected_wire().len();
    if length > ledger::BODY_MAX_BYTES {
        return Err(WorkspaceError::Capacity.into());
    }
    let mut body = Zeroizing::new(Vec::with_capacity(length));
    body.extend_from_slice(MAGIC);
    body.extend_from_slice(original.frame.header.operation.as_bytes());
    body.extend_from_slice(original.frame.header.transaction.as_bytes());
    body.extend_from_slice(original.frame.header.head.as_bytes());
    body.extend_from_slice(&original.receipt.first_issue_deadline().get().to_be_bytes());
    body.extend_from_slice(&at.get().to_be_bytes());
    for intent in intents(plan, original.receipt.first_issue_deadline())? {
        body.extend_from_slice(&intent);
    }
    body.extend_from_slice(plan.protected_wire());
    Ok(body)
}

pub(super) fn head(header: &ledger::Header, body: &[u8]) -> CheckpointDigest {
    let mut hash = Sha256::new();
    hash.update(b"radroots.seller_stock.signing_plan_chain.v1\0");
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
            .map(|value| *value.as_bytes())
            .unwrap_or([0; 32]),
    );
    hash.update(header.operation.as_bytes());
    hash.update(header.digest.as_bytes());
    hash.update(header.transaction.as_bytes());
    hash.update(header.revision.get().to_be_bytes());
    hash.update([u8::from(header.previous.is_some())]);
    hash.update(
        header
            .previous
            .map(|value| *value.as_bytes())
            .unwrap_or([0; 32]),
    );
    hash.update(Sha256::digest(body));
    CheckpointDigest::from_bytes(hash.finalize().into())
}
pub(in crate::workspace::stock) async fn read_entry(
    connection: &mut SqliteConnection,
    input: &AttachmentInput,
    crypto: &WorkspaceCrypto,
    operation: OperationId,
) -> Result<Option<Retained>, OperationError> {
    let Some(frame) = ledger::read(connection, input, crypto, operation).await? else {
        return Ok(None);
    };
    let header = &frame.header;
    if header.family != ledger::Family::SigningPlan
        || frame.body.len() <= PREFIX_BYTES
        || &frame.body[..MAGIC.len()] != MAGIC
    {
        return Err(OperationError::RecoveryRequired);
    }
    let mut offset = MAGIC.len();
    fn take<const N: usize>(bytes: &[u8], offset: &mut usize) -> Result<[u8; N], OperationError> {
        let value = bytes
            .get(*offset..*offset + N)
            .ok_or(OperationError::RecoveryRequired)?;
        *offset += N;
        value
            .try_into()
            .map_err(|_| OperationError::RecoveryRequired)
    }
    let related = OperationId::from_bytes(take(&frame.body, &mut offset)?);
    let transaction = TransactionId::from_bytes(take(&frame.body, &mut offset)?);
    let original_head = CheckpointDigest::from_bytes(take(&frame.body, &mut offset)?);
    let deadline = u64::from_be_bytes(take(&frame.body, &mut offset)?);
    let at = UnixSeconds::new(u64::from_be_bytes(take(&frame.body, &mut offset)?))
        .map_err(|_| OperationError::RecoveryRequired)?;
    let expected_intents: [[u8; 32]; 2] = [
        take(&frame.body, &mut offset)?,
        take(&frame.body, &mut offset)?,
    ];
    let original = Box::pin(acceptance::codec::read(connection, input, crypto, related))
        .await?
        .ok_or(OperationError::RecoveryRequired)?;
    if header.related_operation != Some(related)
        || header.digest != original.frame.header.digest
        || header.order != original.frame.header.order
        || header.actor != original.frame.header.actor
        || header.revision <= original.frame.header.revision
        || transaction != original.frame.header.transaction
        || original_head != original.frame.header.head
        || deadline != original.receipt.first_issue_deadline().get()
        || at < original.receipt.prepared_at()
        || at >= original.receipt.first_issue_deadline()
        || head(header, &frame.body) != header.head
    {
        return Err(OperationError::RecoveryRequired);
    }
    let plan = CommerceSigningPlan::parse(
        related,
        header.digest,
        original.receipt.rumor(),
        &frame.body[offset..],
    )
    .map_err(|_| OperationError::RecoveryRequired)?;
    let intents = intents(&plan, original.receipt.first_issue_deadline())?;
    if expected_intents != intents {
        return Err(OperationError::RecoveryRequired);
    }
    let checkpoint = InventoryCheckpointRef::from_host_metadata(
        input.authority(),
        header.revision,
        Some(header.head),
    )?
    .with_optional_authorization(original.receipt.checkpoint().authorization());
    let bound = StockBoundSigningPlan {
        intents,
        attempt: CommitAttempt::new(
            input.workspace_id(),
            related,
            header.digest,
            Some(header.transaction),
        ),
        preparation: original.receipt,
        plan,
        bound_at: at,
        checkpoint,
    };
    let retained = Retained { frame, bound };
    retained.confirm(connection).await?;
    Ok(Some(retained))
}
impl Retained {
    pub(in crate::workspace::stock) fn identity(&self) -> EntryIdentity {
        EntryIdentity {
            operation: self.frame.header.operation,
            revision: self.frame.header.revision,
            head: self.frame.header.head,
            protected_digest: Sha256::digest(&self.frame.protected).into(),
        }
    }
    pub(in crate::workspace::stock) async fn confirm(
        &self,
        connection: &mut SqliteConnection,
    ) -> Result<(), OperationError> {
        self.frame.confirm_frame(connection).await?;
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
            signing: None,
            header: self.frame.header,
            protected: self.frame.protected,
            parts_witness: self.frame.parts_witness,
            pools: vec![],
            mapping: None,
            movements: vec![],
        }
    }
}

pub(super) fn intents(
    plan: &CommerceSigningPlan,
    deadline: UnixSeconds,
) -> Result<[[u8; 32]; 2], OperationError> {
    let deadline = std::num::NonZeroU64::new(
        deadline
            .get()
            .checked_mul(1000)
            .ok_or(OperationError::RecoveryRequired)?,
    )
    .ok_or(OperationError::RecoveryRequired)?;
    let mut result = [[0; 32]; 2];
    for (index, seal) in plan.seals().iter().enumerate() {
        let call = radroots_signing::provider::ProviderCall::new(
            seal.fields().author,
            deadline,
            radroots_signing::request::CancellationSignal::new(),
        );
        result[index] = *radroots_signing::issuance::SigningIntent::from_commerce_seal(seal, call)
            .map_err(|_| OperationError::InvalidEvidence)?
            .binding()
            .digest();
    }
    Ok(result)
}

#[cfg(test)]
pub(in crate::workspace::stock) fn verify_issuance_bounds(
    original: &acceptance::codec::Retained,
    plan: &CommerceSigningPlan,
) {
    let prepared = original.receipt.prepared_at();
    let deadline = original.receipt.first_issue_deadline();
    let just_before_preparation = UnixSeconds::new(prepared.get() - 1).unwrap();
    let last_valid_second = UnixSeconds::new(deadline.get() - 1).unwrap();

    assert!(encode(original, plan, prepared).is_ok());
    assert!(encode(original, plan, last_valid_second).is_ok());
    for at in [just_before_preparation, deadline] {
        assert!(matches!(
            encode(original, plan, at),
            Err(OperationError::DeadlineExceeded)
        ));
    }
    assert!(intents(plan, deadline).is_ok());
    assert!(matches!(
        intents(plan, UnixSeconds::new(0).unwrap()),
        Err(OperationError::RecoveryRequired)
    ));
}

#[cfg(test)]
pub(in crate::workspace::stock) async fn verify_retained_wire(
    connection: &mut SqliteConnection,
    input: &AttachmentInput,
    crypto: &WorkspaceCrypto,
    entry: OperationId,
) {
    const PREPARATION_TRANSACTION: usize = MAGIC.len() + 32;
    const PREPARATION_HEAD: usize = MAGIC.len() + 64;
    const FIRST_DEADLINE: usize = MAGIC.len() + 96;
    const BOUND_AT: usize = FIRST_DEADLINE + 8;
    const FIRST_INTENT: usize = BOUND_AT + 8;

    assert!(
        read_entry(connection, input, crypto, OperationId::from_bytes([0; 32]))
            .await
            .unwrap()
            .is_none()
    );
    let expected = read_entry(connection, input, crypto, entry)
        .await
        .unwrap()
        .unwrap();
    let actor = input.participant();
    type Mutation = fn(&mut ledger::Retained, &StockBoundSigningPlan);
    let cases: &[(&str, Option<Mutation>)] = &[
        ("unchanged frame", None),
        (
            "family",
            Some(|frame, _| {
                frame.header.family = ledger::Family::Acceptance;
                frame.header.related_operation = None;
            }),
        ),
        (
            "no plan after prefix",
            Some(|frame, _| frame.body.truncate(PREFIX_BYTES)),
        ),
        ("format", Some(|frame, _| frame.body[0] ^= 1)),
        (
            "absent preparation",
            Some(|frame, _| frame.body[MAGIC.len()..PREPARATION_TRANSACTION].fill(0)),
        ),
        (
            "related command",
            Some(|frame, _| {
                frame.header.related_operation = Some(OperationId::from_bytes([0; 32]))
            }),
        ),
        (
            "command digest",
            Some(|frame, _| frame.header.digest = CommandDigest::from_bytes([0; 32])),
        ),
        (
            "order",
            Some(|frame, _| {
                frame.header.order = Some(radroots_domain::OrderId::from_bytes([0; 32]))
            }),
        ),
        (
            "preparation transaction",
            Some(|frame, _| frame.body[PREPARATION_TRANSACTION] ^= 1),
        ),
        (
            "preparation head",
            Some(|frame, _| frame.body[PREPARATION_HEAD] ^= 1),
        ),
        (
            "preparation deadline",
            Some(|frame, _| frame.body[FIRST_DEADLINE] ^= 1),
        ),
        (
            "before preparation",
            Some(|frame, bound| {
                let earlier = bound.preparation().prepared_at().get() - 1;
                frame.body[BOUND_AT..FIRST_INTENT].copy_from_slice(&earlier.to_be_bytes());
            }),
        ),
        (
            "at first-issue deadline",
            Some(|frame, bound| {
                let deadline = bound.preparation().first_issue_deadline().get();
                frame.body[BOUND_AT..FIRST_INTENT].copy_from_slice(&deadline.to_be_bytes());
            }),
        ),
        (
            "chain head",
            Some(|frame, _| {
                let mut bytes = *frame.header.head.as_bytes();
                bytes[0] ^= 1;
                frame.header.head = CheckpointDigest::from_bytes(bytes);
            }),
        ),
        (
            "intent commitment",
            Some(|frame, _| frame.body[FIRST_INTENT] ^= 1),
        ),
    ];

    for (name, change) in cases {
        let mut frame = ledger::read(connection, input, crypto, entry)
            .await
            .unwrap()
            .unwrap();
        if let Some(change) = change {
            change(&mut frame, &expected.bound);
        }
        if frame.header.head == expected.frame.header.head {
            frame.header.head = head(&frame.header, &frame.body);
        }
        let prepared = ledger::prepare(crypto, input, frame.header, &frame.body)
            .await
            .unwrap();
        let mut tx = connection.begin().await.unwrap();
        let removed_parts =
            sqlx::query("DELETE FROM stock_operation_parts WHERE actor=? AND operation_id=?")
                .bind(actor.as_bytes().as_slice())
                .bind(entry.as_bytes().as_slice())
                .execute(&mut *tx)
                .await
                .unwrap();
        assert_eq!(
            removed_parts.rows_affected(),
            u64::from(expected.frame.header.parts)
        );
        let removed_entry =
            sqlx::query("DELETE FROM stock_operations WHERE actor=? AND operation_id=?")
                .bind(actor.as_bytes().as_slice())
                .bind(entry.as_bytes().as_slice())
                .execute(&mut *tx)
                .await
                .unwrap();
        assert_eq!(removed_entry.rows_affected(), 1);
        prepared.insert_record(&mut tx).await.unwrap();
        let written = ledger::read(&mut tx, input, crypto, entry)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(written.body.as_slice(), frame.body.as_slice(), "{name}");
        assert_eq!(written.header.head, prepared.header.head, "{name}");
        let actual = read_entry(&mut tx, input, crypto, entry).await;
        if change.is_some() {
            assert!(
                matches!(actual, Err(OperationError::RecoveryRequired)),
                "{name}"
            );
        } else {
            let actual = actual.unwrap().unwrap();
            assert_eq!(actual.bound.attempt(), expected.bound.attempt());
            assert_eq!(actual.bound.checkpoint(), expected.bound.checkpoint());
            assert_eq!(actual.bound.bound_at(), expected.bound.bound_at());
            assert_eq!(
                actual.bound.intent_digests(),
                expected.bound.intent_digests()
            );
            assert_eq!(
                actual.bound.plan().protected_wire(),
                expected.bound.plan().protected_wire()
            );
        }
        tx.rollback().await.unwrap();
    }
}
