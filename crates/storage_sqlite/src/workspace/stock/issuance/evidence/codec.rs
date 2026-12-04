//! Fixed prefix followed by original exact JSON, without escape inflation.
use super::*;
const PREFIX: usize = 117;
const MAGIC: &[u8; 8] = b"RDSTKS1\0";
pub(super) fn encode(
    original: &claim::codec::Retained,
    supplied: &StockEvidenceRequest,
) -> Vec<u8> {
    let mut out = Vec::with_capacity(PREFIX + supplied.with_json(str::len));
    out.extend_from_slice(MAGIC);
    out.extend_from_slice(original.frame.header.operation.as_bytes());
    out.extend_from_slice(original.frame.header.transaction.as_bytes());
    out.extend_from_slice(original.frame.header.head.as_bytes());
    out.push(u8::from(supplied.observed_at_unix_ms().is_some()));
    out.extend_from_slice(
        &supplied
            .observed_at_unix_ms()
            .map(NonZeroU64::get)
            .unwrap_or(0)
            .to_be_bytes(),
    );
    out.extend_from_slice(&(supplied.with_json(str::len) as u32).to_be_bytes());
    supplied.with_json(|raw| out.extend_from_slice(raw.as_bytes()));
    out
}
pub(super) fn head(header: &ledger::Header, body: &[u8]) -> radroots_domain::CheckpointDigest {
    let mut hash = Sha256::new();
    hash.update(b"radroots.seller_stock.signing_evidence_chain.v1\0");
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
    radroots_domain::CheckpointDigest::from_bytes(hash.finalize().into())
}
pub(in crate::workspace::stock) struct Retained {
    pub frame: ledger::Retained,
    pub value: StockCapturedEvidence,
    projection: Projection,
    local_record: Box<radroots_protocol::commerce::DecodedRecord>,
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
    Ok(Some(
        Box::pin(read_frame(connection, input, crypto, frame)).await?,
    ))
}
async fn read_frame(
    connection: &mut SqliteConnection,
    input: &AttachmentInput,
    crypto: &WorkspaceCrypto,
    frame: ledger::Retained,
) -> Result<Retained, OperationError> {
    let body = frame.body.as_slice();
    if frame.header.family != ledger::Family::SigningEvidence
        || !(PREFIX..=PREFIX + MAX_RAW).contains(&body.len())
        || &body[..8] != MAGIC
    {
        return Err(OperationError::RecoveryRequired);
    }
    let array = |start, end| {
        body[start..end]
            .try_into()
            .map_err(|_| OperationError::RecoveryRequired)
    };
    let claim = OperationId::from_bytes(array(8, 40)?);
    let transaction = TransactionId::from_bytes(array(40, 72)?);
    let original_head = radroots_domain::CheckpointDigest::from_bytes(array(72, 104)?);
    let at = u64::from_be_bytes(
        body[105..113]
            .try_into()
            .map_err(|_| OperationError::RecoveryRequired)?,
    );
    let observed = match (body[104], at) {
        (0, 0) => None,
        (1, n) if n > 0 => NonZeroU64::new(n),
        _ => return Err(OperationError::RecoveryRequired),
    };
    let length = u32::from_be_bytes(
        body[113..PREFIX]
            .try_into()
            .map_err(|_| OperationError::RecoveryRequired)?,
    ) as usize;
    if length != body.len() - PREFIX {
        return Err(OperationError::RecoveryRequired);
    }
    let raw = std::str::from_utf8(&body[PREFIX..]).map_err(|_| OperationError::RecoveryRequired)?;
    let original = Box::pin(claim::read_entry(connection, input, crypto, claim))
        .await?
        .ok_or(OperationError::RecoveryRequired)?;
    let header = &frame.header;
    if original.frame.header.transaction != transaction
        || original.frame.header.head != original_head
        || header.actor != original.frame.header.actor
        || !header.continues_order(&original.frame.header)
        || head(header, body) != header.head
    {
        return Err(OperationError::RecoveryRequired);
    }
    let selected = claim::intent(
        original.report.bound_plan(),
        original.report.recipient(),
        CancellationSignal::new(),
    )?;
    let (_, kind) = SigningOutcome::capture(&selected, raw.into(), observed).into_parts();
    let OutcomeKind::Obtained(signed) = kind else {
        return Err(OperationError::RecoveryRequired);
    };
    if signed.observed_at_unix_ms() != observed {
        return Err(OperationError::RecoveryRequired);
    }
    let digest = Sha256::digest(raw.as_bytes()).into();
    let rumor = original.report.bound_plan().preparation().rumor();
    let logical =
        radroots_protocol::private_rumor::DecodedRumor::decode(rumor.protected_wire().as_bytes())
            .map_err(|_| OperationError::RecoveryRequired)?;
    let local_record = radroots_protocol::commerce::decode(logical.protected_content().as_bytes())
        .map_err(|_| OperationError::RecoveryRequired)?;
    if local_record.record_id() != rumor.record_id() || logical.event_id() != rumor.event_id() {
        return Err(OperationError::RecoveryRequired);
    }
    let projection = Projection {
        operation: original.report.bound_plan().plan().operation_id(),
        recipient: original.report.recipient(),
        kind: ProjectionKind::Obtained(digest),
    };
    let receipt = StockEvidenceReceipt::from_committed_store(
        CommitAttempt::new(
            input.workspace_id(),
            projection.operation,
            header.digest,
            Some(header.transaction),
        ),
        original.report.attempt_id(),
        projection.recipient,
        digest,
        observed,
    )?;
    let value = StockCapturedEvidence {
        receipt,
        raw: Zeroizing::new(raw.into()),
    };
    let retained = Retained {
        frame,
        value,
        projection,
        local_record: Box::new(local_record),
    };
    retained.confirm(connection).await?;
    Ok(retained)
}
impl Retained {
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
            local_record: Some(self.local_record),
        }
    }
}

#[cfg(test)]
pub(in crate::workspace::stock) async fn verify_retained_wire(
    connection: &mut SqliteConnection,
    input: &AttachmentInput,
    crypto: &WorkspaceCrypto,
    entry: OperationId,
    expected: StockEvidenceReceipt,
    raw: &str,
) {
    use radroots_domain::{ActorRef, CheckpointDigest, OrderId};

    let retained = read_entry(connection, input, crypto, entry)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(retained.value.receipt(), expected);
    retained.value.with_json(|wire| assert_eq!(wire, raw));
    assert_eq!(retained.frame.body[104], 1);
    assert!(expected.observed_at_unix_ms().is_some());
    let missing = OperationId::from_bytes([201; 32]);
    assert_ne!(missing, entry);
    assert!(
        read_entry(connection, input, crypto, missing)
            .await
            .unwrap()
            .is_none()
    );
    let original = retained.frame;
    let header = serde_json::to_vec(&original.header).unwrap();
    let detached = || ledger::Retained {
        header: serde_json::from_slice(&header).unwrap(),
        body: original.body.clone(),
        protected: original.protected.clone(),
        parts_witness: original.parts_witness,
    };

    type Change = fn(&mut ledger::Retained);
    let cases: &[(&str, Change)] = &[
        ("wrong retained family", |frame| {
            frame.header.family = ledger::Family::SigningClaim;
        }),
        ("truncated prefix", |frame| frame.body.truncate(PREFIX - 1)),
        ("overlong record", |frame| {
            frame.body.resize(PREFIX + MAX_RAW + 1, 0);
        }),
        ("wrong prefix magic", |frame| frame.body[0] ^= 1),
        ("observation flag missing", |frame| frame.body[104] = 0),
        ("present observation is zero", |frame| {
            frame.body[105..113].fill(0);
        }),
        ("unknown observation flag", |frame| frame.body[104] = 2),
        ("inexact signed byte length", |frame| frame.body[116] ^= 1),
        ("invalid UTF-8 in signed bytes", |frame| {
            frame.body[PREFIX] = 0xff
        }),
        ("missing claim", |frame| frame.body[8..40].fill(201)),
        ("wrong claim transaction", |frame| frame.body[40] ^= 1),
        ("wrong claim head", |frame| frame.body[72] ^= 1),
        ("different retained actor grant", |frame| {
            let actor = frame.header.actor;
            frame.header.actor = ActorRef::new(
                actor.participant(),
                actor.role(),
                actor.organization(),
                Some(GrantId::from_bytes([202; 32])),
            );
        }),
        ("different order", |frame| {
            frame.header.order = Some(OrderId::from_bytes([203; 32]));
        }),
        ("different evidence head", |frame| {
            frame.header.head = CheckpointDigest::from_bytes([204; 32]);
        }),
        ("unrecognized signed record", |frame| {
            frame.body.truncate(PREFIX);
            frame.body.extend_from_slice(b"{}");
            frame.body[113..PREFIX].copy_from_slice(&2_u32.to_be_bytes());
            frame.header.head = head(&frame.header, &frame.body);
        }),
    ];
    for (case, change) in cases {
        let mut candidate = detached();
        change(&mut candidate);
        assert!(
            matches!(
                read_frame(connection, input, crypto, candidate).await,
                Err(OperationError::RecoveryRequired)
            ),
            "{case}"
        );
    }
    let after = read_entry(connection, input, crypto, entry)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(after.value.receipt(), expected);
    after.value.with_json(|wire| assert_eq!(wire, raw));
}
