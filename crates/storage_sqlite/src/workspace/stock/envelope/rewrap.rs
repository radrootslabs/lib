//! Additional obtained outers reference immutable original F10/S/T2.
use super::*;
use nostr::JsonUtil;
use radroots_storage::inventory::{StockRewrapPage, StockRewrapRequest, StockRewrapState};
#[path = "rewrap_capture.rs"]
mod capture;
#[path = "rewrap_selection.rs"]
pub(super) mod selection;
pub(super) use capture::capture;
use selection::SelectionWitness;
const MAGIC: &[u8; 8] = b"RDSTRW1\0";
const REFERENCES_END: usize = 104;
const PREFIX: usize = REFERENCES_END + codec::WIRE_PREFIX;
const COUNT_MAX: i64 = 192;

fn head(header: &ledger::Header, body: &[u8]) -> CheckpointDigest {
    let mut hash = Sha256::new();
    hash.update(b"radroots.seller_stock.rewrap_chain.v1\0");
    hash.update([14]);
    hash.update(codec::head(header, body).as_bytes());
    CheckpointDigest::from_bytes(hash.finalize().into())
}
fn encode(
    original: &rewrap_admission::Admitted,
    request: &StockEnvelopeRequest,
    raw: &str,
) -> Zeroizing<Vec<u8>> {
    let mut body = Zeroizing::new(Vec::with_capacity(PREFIX + raw.len()));
    body.extend_from_slice(MAGIC);
    codec::reference(&mut body, &original.frame.header);
    codec::append_wire(&mut body, request.observed_at_unix_ms(), raw);
    body
}
pub(super) async fn lookup(
    turn: &mut Turn<'_>,
    request: &StockEnvelopeRequest,
    event: EnvelopeEventId,
) -> Result<Option<Retained>, OperationError> {
    let catalog: i64 = sqlx::query_scalar("PRAGMA user_version")
        .fetch_one(&mut *turn.connection)
        .await
        .map_err(|_| OperationError::RecoveryRequired)?;
    if !schema::has_rewrap_tables(catalog) {
        return Err(OperationError::UnsupportedOperation);
    }
    let entry: Option<Vec<u8>> = sqlx::query_scalar("SELECT CASE WHEN length(entry_id)=32 THEN entry_id END FROM stock_rewraps WHERE actor=? AND operation_id=? AND recipient=? AND event_id=?")
        .bind(turn.selected.participant().as_bytes().as_slice())
        .bind(request.operation_id().as_bytes().as_slice()).bind(request.recipient().as_bytes().as_slice())
        .bind(event.as_bytes().as_slice()).fetch_optional(&mut *turn.connection).await.map_err(|_| OperationError::RecoveryRequired)?;
    let Some(entry) = entry else { return Ok(None) };
    let entry = OperationId::from_bytes(
        entry
            .try_into()
            .map_err(|_| OperationError::RecoveryRequired)?,
    );
    let retained = Box::pin(read_entry(
        turn.connection,
        turn.selected,
        turn.crypto,
        request.binding(),
        entry,
    ))
    .await?
    .ok_or(OperationError::RecoveryRequired)?;
    let receipt = retained.source.receipt();
    if retained.frame.header.family != ledger::Family::RewrappedEnvelope
        || receipt.attempt().operation_id() != request.operation_id()
        || receipt.attempt().command_digest() != request.command_digest()
        || receipt.recipient() != request.recipient()
        || receipt.event_id() != event
    {
        return Err(OperationError::RecoveryRequired);
    }
    Ok(Some(retained))
}
pub(super) async fn decode_entry(
    connection: &mut SqliteConnection,
    input: &AttachmentInput,
    crypto: &WorkspaceCrypto,
    binding: &WorkspaceBinding,
    frame: ledger::Retained,
) -> Result<Retained, OperationError> {
    let catalog: i64 = sqlx::query_scalar("PRAGMA user_version")
        .fetch_one(&mut *connection)
        .await
        .map_err(|_| OperationError::RecoveryRequired)?;
    let body = frame.body.as_slice();
    if !schema::has_rewrap_tables(catalog)
        || frame.header.family != ledger::Family::RewrappedEnvelope
        || !(PREFIX..=PREFIX + codec::MAX_RAW).contains(&body.len())
        || &body[..8] != MAGIC
    {
        return Err(OperationError::RecoveryRequired);
    }
    // F14 references a strict F13, whose strict F10 link cannot recurse.
    let admission = Box::pin(rewrap_admission::read_entry(
        connection,
        input,
        crypto,
        binding,
        OperationId::from_bytes(reference_word(body, 8)?),
    ))
    .await?;
    let h = &frame.header;
    let original_header = &admission.frame.header;
    if original_header.transaction != TransactionId::from_bytes(reference_word(body, 40)?)
        || original_header.head != CheckpointDigest::from_bytes(reference_word(body, 72)?)
        || h.actor != original_header.actor
        || !h.continues_order(original_header)
        || head(h, body) != h.head
    {
        return Err(OperationError::RecoveryRequired);
    }
    let (observed, raw) = codec::retained_wire(&body[REFERENCES_END..])?;
    let event = nostr::Event::from_json(raw).map_err(|_| OperationError::RecoveryRequired)?;
    let event = EnvelopeEventId::from_bytes(event.id.to_bytes());
    let first = admission.report.original();
    if first.event_id() == event {
        return Err(OperationError::RecoveryRequired);
    }
    let operation = h
        .related_operation
        .ok_or(OperationError::RecoveryRequired)?;
    let request = StockEnvelopeRequest::new(
        binding.clone(),
        first.checkpoint(),
        operation,
        h.digest,
        first.recipient(),
        observed,
    )?
    .with_envelope(event);
    let receipt = StockEnvelopeReceipt::from_committed_store(
        &request,
        CommitAttempt::new(
            input.workspace_id(),
            operation,
            h.digest,
            Some(h.transaction),
        ),
        first.evidence(),
        first.installation_transaction_id(),
        event,
        Sha256::digest(raw.as_bytes()).into(),
        InventoryCheckpointRef::from_host_metadata(input.authority(), h.revision, Some(h.head))?,
    )?
    .with_rewrap_admission(&admission.report)?;
    let source = StockEnvelopeSource::from_retained_wire(receipt, raw)
        .map_err(|_| OperationError::RecoveryRequired)?;
    let retained = Retained {
        installation: codec::read_original_entry(
            connection,
            input,
            crypto,
            binding,
            admission.original_entry,
        )
        .await?
        .installation_entry(),
        projection: Projection::Rewrap {
            operation,
            recipient: receipt.recipient(),
            admission: admission.frame.header.operation,
            event,
        },
        frame,
        source,
    };
    retained.confirm(connection).await?;
    Ok(retained)
}

#[cfg(test)]
pub(in crate::workspace::stock) async fn verify_retained_rewrap_frame(
    connection: &mut SqliteConnection,
    input: &AttachmentInput,
    crypto: &WorkspaceCrypto,
    binding: &WorkspaceBinding,
    event: EnvelopeEventId,
) {
    let entry: Vec<u8> =
        sqlx::query_scalar("SELECT entry_id FROM stock_rewraps WHERE actor=? AND event_id=?")
            .bind(input.participant().as_bytes().as_slice())
            .bind(event.as_bytes().as_slice())
            .fetch_one(&mut *connection)
            .await
            .unwrap();
    let entry = OperationId::from_bytes(entry.try_into().unwrap());
    let frame = ledger::read(connection, input, crypto, entry)
        .await
        .unwrap()
        .unwrap();
    let header = serde_json::to_vec(&frame.header).unwrap();
    let original_frame = || ledger::Retained {
        header: serde_json::from_slice(&header).unwrap(),
        body: frame.body.clone(),
        protected: frame.protected.clone(),
        parts_witness: frame.parts_witness,
    };
    let exact = decode_entry(connection, input, crypto, binding, original_frame())
        .await
        .unwrap();
    assert_eq!(exact.source.receipt().event_id(), event);

    let mut unsupported = connection.begin().await.unwrap();
    sqlx::raw_sql("PRAGMA user_version=17")
        .execute(&mut *unsupported)
        .await
        .unwrap();
    assert_eq!(
        decode_entry(&mut unsupported, input, crypto, binding, original_frame())
            .await
            .err(),
        Some(OperationError::RecoveryRequired)
    );
    unsupported.rollback().await.unwrap();

    type FrameChange = fn(&mut ledger::Retained);
    let changes: &[(&str, FrameChange)] = &[
        ("envelope family", |frame| {
            frame.header.family = ledger::Family::Envelope
        }),
        ("truncated prefix", |frame| frame.body.truncate(PREFIX - 1)),
        ("excess body", |frame| {
            frame.body.resize(PREFIX + codec::MAX_RAW + 1, 0)
        }),
        ("magic", |frame| frame.body[0] = 0),
        ("original transaction", |frame| frame.body[40] ^= 1),
        ("original head", |frame| frame.body[72] ^= 1),
        ("actor grant", |frame| {
            let actor = frame.header.actor;
            frame.header.actor = radroots_domain::ActorRef::new(
                actor.participant(),
                actor.role(),
                actor.organization(),
                Some(GrantId::from_bytes([248; 32])),
            );
        }),
        ("order history", |frame| {
            frame.header.related_operation = Some(OperationId::from_bytes([249; 32]));
        }),
        ("chain head", |frame| {
            frame.header.head = CheckpointDigest::from_bytes([250; 32]);
        }),
    ];
    for (field, change) in changes {
        let mut crossed = original_frame();
        change(&mut crossed);
        assert_eq!(
            decode_entry(connection, input, crypto, binding, crossed)
                .await
                .err(),
            Some(OperationError::RecoveryRequired),
            "{field}"
        );
    }

    let approval = rewrap_admission::read_entry(
        connection,
        input,
        crypto,
        binding,
        OperationId::from_bytes(reference_word(&frame.body, 8).unwrap()),
    )
    .await
    .unwrap();
    let first =
        codec::read_original_entry(connection, input, crypto, binding, approval.original_entry)
            .await
            .unwrap();
    let (observed, _) = codec::retained_wire(&frame.body[REFERENCES_END..]).unwrap();
    let mut duplicate = original_frame();
    duplicate.body.truncate(REFERENCES_END);
    first
        .source
        .with_json(|raw| codec::append_wire(&mut duplicate.body, observed, raw));
    duplicate.header.head = head(&duplicate.header, &duplicate.body);
    assert_eq!(
        decode_entry(connection, input, crypto, binding, duplicate)
            .await
            .err(),
        Some(OperationError::RecoveryRequired)
    );

    let confirmed = decode_entry(connection, input, crypto, binding, original_frame())
        .await
        .unwrap();
    assert_eq!(confirmed.source.receipt(), exact.source.receipt());
    exact.source.with_json(|expected| {
        confirmed
            .source
            .with_json(|actual| assert_eq!(actual, expected))
    });
}

pub(in crate::workspace) async fn page(
    turn: &mut Turn<'_>,
    request: StockEnvelopeRequest,
    after: Option<Sequence>,
    proof: AttachmentProof,
) -> Result<StockRewrapPage, OperationError> {
    let (entries, more, checkpoint) = query(turn, &request, after, None, &proof).await?;
    StockRewrapPage::from_store_report(&request, entries, more, checkpoint)
}
pub(in crate::workspace) async fn attempt(
    turn: &mut Turn<'_>,
    request: StockRewrapRequest,
    proof: AttachmentProof,
) -> Result<Option<StockRewrapState>, OperationError> {
    let (mut entries, _, _) = query(
        turn,
        request.source(),
        None,
        Some(request.rewrap_id()),
        &proof,
    )
    .await?;
    Ok(entries.pop())
}
async fn state(
    turn: &mut Turn<'_>,
    binding: &WorkspaceBinding,
    admission: rewrap_admission::Admitted,
) -> Result<StockRewrapState, OperationError> {
    let entry: Option<Vec<u8>> = sqlx::query_scalar(
        "SELECT CASE WHEN length(entry_id)=32 THEN entry_id END FROM stock_rewraps WHERE actor=? AND admission_entry=?",
    )
    .bind(turn.selected.participant().as_bytes().as_slice())
    .bind(admission.frame.header.operation.as_bytes().as_slice())
    .fetch_optional(&mut *turn.connection)
    .await
    .map_err(|_| OperationError::RecoveryRequired)?;
    let captured = if let Some(entry) = entry {
        let retained = Box::pin(read_entry(
            turn.connection,
            turn.selected,
            turn.crypto,
            binding,
            OperationId::from_bytes(
                entry
                    .try_into()
                    .map_err(|_| OperationError::RecoveryRequired)?,
            ),
        ))
        .await?
        .ok_or(OperationError::RecoveryRequired)?;
        if retained.frame.header.family != ledger::Family::RewrappedEnvelope {
            return Err(OperationError::RecoveryRequired);
        }
        Some(retained.source.receipt())
    } else {
        None
    };
    StockRewrapState::from_store_report(admission.report, captured)
}
async fn query(
    turn: &mut Turn<'_>,
    request: &StockEnvelopeRequest,
    after: Option<Sequence>,
    id: Option<OperationId>,
    proof: &AttachmentProof,
) -> Result<(Vec<StockRewrapState>, bool, InventoryCheckpointRef), OperationError> {
    if *turn.uncertain {
        return Err(OperationError::RecoveryRequired);
    }
    if request.envelope_event_id().is_some() {
        return Err(OperationError::InvalidCommand);
    }
    let catalog: i64 = sqlx::query_scalar("PRAGMA user_version")
        .fetch_one(&mut *turn.connection)
        .await
        .map_err(|_| OperationError::RecoveryRequired)?;
    if !schema::has_rewrap_tables(catalog) {
        return Err(OperationError::UnsupportedOperation);
    }
    let auth = Box::pin(super::super::signing_plan::load(
        turn,
        request.binding(),
        request.minimum_checkpoint(),
        request.operation_id(),
        request.command_digest(),
        proof,
    ))
    .await?;
    if !schema::has_rewrap_tables(auth.access.authority.catalog)
        || !auth
            .original
            .receipt
            .rumor()
            .recipients()
            .contains(&request.recipient())
    {
        return Err(OperationError::InvalidEvidence);
    }
    let current = auth
        .access
        .authority
        .inventory
        .ok_or(OperationError::RecoveryRequired)?;
    if after.is_some_and(|cursor| cursor > current.revision) {
        return Err(OperationError::StaleState);
    }
    let witness = Box::pin(full_proof(turn, request, &auth.access.authority)).await?;
    let selection = SelectionWitness::read(turn.connection, request).await?;
    let rows = if let Some(id) = id {
        sqlx::query("SELECT CASE WHEN length(entry_id)=32 THEN entry_id END FROM stock_rewrap_admissions WHERE actor=? AND operation_id=? AND recipient=? AND request_id=?")
            .bind(turn.selected.participant().as_bytes().as_slice()).bind(request.operation_id().as_bytes().as_slice()).bind(request.recipient().as_bytes().as_slice())
            .bind(id.as_bytes().as_slice()).fetch_all(&mut *turn.connection).await
    } else {
        sqlx::query("SELECT CASE WHEN length(r.entry_id)=32 THEN r.entry_id END FROM stock_rewrap_admissions r JOIN stock_operations o ON o.actor=r.actor AND o.operation_id=r.entry_id WHERE r.actor=? AND r.operation_id=? AND r.recipient=? AND o.revision>? ORDER BY o.revision LIMIT 17")
            .bind(turn.selected.participant().as_bytes().as_slice()).bind(request.operation_id().as_bytes().as_slice()).bind(request.recipient().as_bytes().as_slice())
            .bind(after.map(|value| value.get() as i64).unwrap_or(0)).fetch_all(&mut *turn.connection).await
    }.map_err(|_| OperationError::RecoveryRequired)?;
    let more = rows.len() > 16;
    let mut entries = Vec::with_capacity(rows.len().min(16));
    for row in rows.into_iter().take(16) {
        let entry: Vec<u8> = row
            .try_get(0)
            .map_err(|_| OperationError::RecoveryRequired)?;
        let admission = Box::pin(rewrap_admission::read_entry(
            turn.connection,
            turn.selected,
            turn.crypto,
            request.binding(),
            OperationId::from_bytes(
                entry
                    .try_into()
                    .map_err(|_| OperationError::RecoveryRequired)?,
            ),
        ))
        .await?;
        let first = admission.report.original();
        if first.recipient() != request.recipient()
            || first.attempt().operation_id() != request.operation_id()
            || first.attempt().command_digest() != request.command_digest()
        {
            return Err(OperationError::RecoveryRequired);
        }
        entries.push(Box::pin(state(turn, request.binding(), admission)).await?);
    }
    let mut tx = turn
        .connection
        .begin_with("BEGIN IMMEDIATE")
        .await
        .map_err(|_| OperationError::StorageFailure)?;
    let checked: Result<(), OperationError> = async {
        auth.confirm(&mut tx, turn.namespace, turn.clock, proof, false)
            .await?;
        inventory::check_head(&mut tx, current).await?;
        witness.confirm(&mut tx).await?;
        selection.confirm(&mut tx, request).await?;
        turn.namespace.validate()?;
        Ok(())
    }
    .await;
    if let Err(error) = checked {
        if tx.rollback().await.is_err() {
            *turn.uncertain = true;
        }
        return Err(error);
    }
    if tx.rollback().await.is_err() {
        *turn.uncertain = true;
        return Err(OperationError::RecoveryRequired);
    }
    Ok((
        entries,
        more,
        InventoryCheckpointRef::from_host_metadata(
            turn.selected.authority(),
            current.revision,
            current.head,
        )?
        .with_optional_authorization(auth.access.authority.authorization),
    ))
}
