//! Decode original cleanup without recursively entering an authority/history read.
use super::*;
#[derive(Serialize, Deserialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
pub(super) struct Movement {
    pub version: u8,
    pub operation: OperationId,
    pub digest: CommandDigest,
    pub original: OperationId,
    pub effect: Effect,
}
pub(in crate::workspace::stock) struct Retained {
    pub frame: ledger::Retained,
    pub receipt: StockAbortReceipt,
    projection: Projection,
    plan: Option<Plan>,
    movements: Vec<ledger::MovementWitness>,
    nonissuance: proof::Witness,
}
pub(super) fn head(
    header: &ledger::Header,
    body: &[u8],
    version: u8,
) -> Result<CheckpointDigest, OperationError> {
    let mut hash = Sha256::new();
    hash.update(match version {
        1 => b"radroots.seller_stock.abort_chain.v1\0".as_slice(),
        2 => b"radroots.seller_stock.abort_chain.v2\0".as_slice(),
        _ => return Err(OperationError::RecoveryRequired),
    });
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
            .map(|id| *id.as_bytes())
            .unwrap_or([0; 32]),
    );
    hash.update(header.operation.as_bytes());
    hash.update(header.digest.as_bytes());
    hash.update(header.transaction.as_bytes());
    hash.update(header.revision.get().to_be_bytes());
    hash.update([u8::from(header.previous.is_some())]);
    hash.update(header.previous.map(|id| *id.as_bytes()).unwrap_or([0; 32]));
    hash.update(Sha256::digest(body));
    Ok(CheckpointDigest::from_bytes(hash.finalize().into()))
}
pub(super) fn receipt(
    input: &AttachmentInput,
    header: &ledger::Header,
    body: &Body,
) -> Result<StockAbortReceipt, OperationError> {
    StockAbortReceipt::from_committed_store(
        input,
        CommitAttempt::new(
            input.workspace_id(),
            body.operation,
            header.digest,
            Some(header.transaction),
        ),
        header.order.ok_or(OperationError::RecoveryRequired)?,
        body.aborted_at,
        radroots_storage::inventory::InventoryCheckpointRef::from_host_metadata(
            input.authority(),
            header.revision,
            Some(header.head),
        )?
        .with_authorization(body.authorization),
        body.effects.iter().map(|effect| effect.after).collect(),
    )
}
async fn plan_selector(
    connection: &mut SqliteConnection,
    actor: radroots_domain::PublicKey,
    operation: OperationId,
    plan: Option<&Plan>,
) -> Result<(), OperationError> {
    let ids:Vec<(Vec<u8>,Vec<u8>)>=sqlx::query_as("SELECT operation_id,chain_head FROM stock_operations WHERE actor=? AND related_operation=? AND family=3 ORDER BY revision LIMIT 2")
        .bind(actor.as_bytes().as_slice()).bind(operation.as_bytes().as_slice()).fetch_all(connection).await.map_err(|_|OperationError::RecoveryRequired)?;
    let matches = match (plan, ids.as_slice()) {
        (None, []) => true,
        (Some(plan), [(entry, head)]) => {
            entry.as_slice() == plan.entry.as_bytes() && head.as_slice() == plan.head.as_bytes()
        }
        _ => false,
    };
    if !matches {
        return Err(OperationError::RecoveryRequired);
    }
    Ok(())
}

fn require_frame(
    header: &ledger::Header,
    body: &Body,
    body_bytes: &[u8],
) -> Result<(), OperationError> {
    if !matches!((body.version, body.proofs.legacy()), (1, true) | (2, false))
        || header.related_operation != Some(body.operation)
        || head(header, body_bytes, body.version)? != header.head
        || body.effects.len() > 64
    {
        return Err(OperationError::RecoveryRequired);
    }
    Ok(())
}

fn require_original(
    header: &ledger::Header,
    body: &Body,
    original: &acceptance::codec::Retained,
) -> Result<(), OperationError> {
    if original.frame.header.head != body.original_head
        || original.frame.header.digest != header.digest
        || original.frame.header.order != header.order
        || original.frame.header.revision >= header.revision
        || body.aborted_at < original.receipt.prepared_at()
    {
        return Err(OperationError::RecoveryRequired);
    }
    Ok(())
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
    if header.family != ledger::Family::AbortedPreparation {
        return Err(OperationError::RecoveryRequired);
    }
    let body: Body = super::super::super::closed_record(&frame.body)
        .map_err(|_| OperationError::RecoveryRequired)?;
    require_frame(header, &body, &frame.body)?;
    let original = Box::pin(acceptance::codec::read(
        connection,
        input,
        crypto,
        body.operation,
    ))
    .await?
    .ok_or(OperationError::RecoveryRequired)?;
    require_original(header, &body, &original)?;
    plan_selector(
        connection,
        input.participant(),
        body.operation,
        body.plan.as_ref(),
    )
    .await?;
    if let Some(plan) = &body.plan {
        let retained = Box::pin(signing_plan::read_entry(
            connection, input, crypto, plan.entry,
        ))
        .await?
        .ok_or(OperationError::RecoveryRequired)?;
        if retained.frame.header.head != plan.head
            || retained.frame.header.related_operation != Some(body.operation)
            || retained.frame.header.revision >= header.revision
            || body.aborted_at < retained.bound.bound_at()
        {
            return Err(OperationError::RecoveryRequired);
        }
    }
    let nonissuance = Box::pin(proof::read(
        connection,
        input,
        crypto,
        &body,
        header,
        original.receipt.rumor().recipients(),
    ))
    .await?;
    let quantities = original.held_allocations()?;
    if quantities.len() != body.effects.len() {
        return Err(OperationError::RecoveryRequired);
    }
    let mut movements = Vec::with_capacity(body.effects.len());
    for ((pool, quantity), effect) in quantities.into_iter().zip(&body.effects) {
        if pool != effect.before.id()
            || quantity != effect.quantity
            || effect.before.version().get() == 0
            || after(effect.before, quantity)? != effect.after
        {
            return Err(OperationError::RecoveryRequired);
        }
        let witness =
            ledger::MovementWitness::read(connection, header, effect.movement, pool).await?;
        let clear = crypto
            .open_stock_record(
                input,
                "abort_movement",
                &effect.movement,
                &witness.protected,
            )
            .await?;
        let movement: Movement = clear
            .expose_secret(|bytes| super::super::super::closed_record(bytes))
            .map_err(|_| OperationError::RecoveryRequired)?;
        if movement
            != (Movement {
                version: 1,
                operation: header.operation,
                digest: header.digest,
                original: body.operation,
                effect: *effect,
            })
        {
            return Err(OperationError::RecoveryRequired);
        }
        movements.push(witness);
    }
    movements.sort_by_key(|value| value.id);
    if movements.windows(2).any(|pair| pair[0].id >= pair[1].id) {
        return Err(OperationError::RecoveryRequired);
    }
    let value = Retained {
        receipt: receipt(input, header, &body)?,
        projection: Projection::new(header, &body)?,
        frame,
        plan: body.plan,
        movements,
        nonissuance,
    };
    value.confirm(connection).await?;
    Ok(Some(value))
}
impl Retained {
    pub fn identity(&self) -> EntryIdentity {
        EntryIdentity {
            operation: self.frame.header.operation,
            revision: self.frame.header.revision,
            head: self.frame.header.head,
            protected_digest: Sha256::digest(&self.frame.protected).into(),
        }
    }
    pub async fn confirm(&self, connection: &mut SqliteConnection) -> Result<(), OperationError> {
        self.frame.confirm_frame(connection).await?;
        self.projection
            .confirm(
                connection,
                self.frame.header.actor.participant(),
                self.frame.header.operation,
            )
            .await?;
        Box::pin(self.nonissuance.confirm(connection)).await?;
        plan_selector(
            connection,
            self.frame.header.actor.participant(),
            self.projection.operation,
            self.plan.as_ref(),
        )
        .await?;
        self.frame
            .confirm_movements(connection, &self.movements)
            .await?;
        Ok(())
    }
    pub fn into_history(self) -> ledger::HistoryEntry {
        ledger::HistoryEntry {
            deficit: None,
            delivery: None,
            envelope: None,
            preparation: None,
            local_record: None,
            installation: None,
            signing: None,
            aborted: Some(self.projection),
            header: self.frame.header,
            protected: self.frame.protected,
            parts_witness: self.frame.parts_witness,
            pools: self.receipt.into_released_pools(),
            mapping: None,
            movements: self.movements,
        }
    }
}

#[cfg(test)]
pub(in crate::workspace::stock) async fn verify_retained_abort(
    connection: &mut SqliteConnection,
    input: &AttachmentInput,
    crypto: &WorkspaceCrypto,
    expected: &StockAbortReceipt,
) {
    let transaction = expected.attempt().transaction_id().unwrap();
    let entry: Vec<u8> = sqlx::query_scalar(
        "SELECT operation_id FROM stock_operations WHERE actor=? AND transaction_id=? AND family=?",
    )
    .bind(input.participant().as_bytes().as_slice())
    .bind(transaction.as_bytes().as_slice())
    .bind(ledger::Family::AbortedPreparation.code())
    .fetch_one(&mut *connection)
    .await
    .unwrap();
    let retained = Box::pin(read_entry(
        connection,
        input,
        crypto,
        OperationId::from_bytes(entry.try_into().unwrap()),
    ))
    .await
    .unwrap()
    .unwrap();
    assert_eq!(retained.receipt.attempt(), expected.attempt());
    assert_eq!(retained.receipt.released_pools(), expected.released_pools());

    let body_bytes = retained.frame.body.as_slice();
    let header = &retained.frame.header;
    let encoded_header = serde_json::to_vec(header).unwrap();
    let decode_header = || serde_json::from_slice::<ledger::Header>(&encoded_header).unwrap();
    let decode_body = || super::super::super::closed_record::<Body>(body_bytes).unwrap();
    let body = decode_body();
    let original = Box::pin(acceptance::codec::read(
        connection,
        input,
        crypto,
        body.operation,
    ))
    .await
    .unwrap()
    .unwrap();
    let invalid = Err(OperationError::RecoveryRequired);
    require_frame(header, &body, body_bytes).unwrap();
    require_original(header, &body, &original).unwrap();
    let actor = input.participant();
    plan_selector(connection, actor, body.operation, body.plan.as_ref())
        .await
        .unwrap();
    let unused = OperationId::from_bytes([0x8c; 32]);
    assert!(matches!(
        Box::pin(read_entry(connection, input, crypto, body.operation)).await,
        Err(OperationError::RecoveryRequired)
    ));
    assert!(
        Box::pin(read_entry(connection, input, crypto, unused))
            .await
            .unwrap()
            .is_none()
    );
    if let Some(plan) = &body.plan {
        assert_eq!(
            plan_selector(connection, actor, body.operation, None).await,
            invalid
        );
        assert_eq!(
            plan_selector(connection, actor, unused, Some(plan)).await,
            invalid
        );
        for crossed in [
            Plan {
                entry: unused,
                head: plan.head,
            },
            Plan {
                entry: plan.entry,
                head: CheckpointDigest::from_bytes([0x8d; 32]),
            },
        ] {
            assert_eq!(
                plan_selector(connection, actor, body.operation, Some(&crossed)).await,
                invalid
            );
        }
    } else {
        let absent_plan = Plan {
            entry: unused,
            head: CheckpointDigest::from_bytes([0x8d; 32]),
        };
        assert_eq!(
            plan_selector(connection, actor, body.operation, Some(&absent_plan)).await,
            invalid
        );
    }
    let restored = Box::pin(read_entry(connection, input, crypto, header.operation))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(restored.receipt.attempt(), expected.attempt());
    assert_eq!(restored.receipt.released_pools(), expected.released_pools());

    let mut wrong_version = decode_body();
    wrong_version.version = 0;
    assert_eq!(require_frame(header, &wrong_version, body_bytes), invalid);
    assert_eq!(
        head(header, body_bytes, wrong_version.version),
        Err(OperationError::RecoveryRequired)
    );

    for changed in [
        ledger::Header {
            related_operation: None,
            ..decode_header()
        },
        ledger::Header {
            head: CheckpointDigest::from_bytes([0x81; 32]),
            ..decode_header()
        },
    ] {
        assert_eq!(require_frame(&changed, &body, body_bytes), invalid);
    }
    let mut oversized = decode_body();
    oversized.effects = vec![oversized.effects[0]; 65];
    let bytes = serde_json::to_vec(&oversized).unwrap();
    let mut oversized_header = decode_header();
    oversized_header.head = head(&oversized_header, &bytes, oversized.version).unwrap();
    assert_eq!(
        require_frame(&oversized_header, &oversized, &bytes),
        invalid
    );

    let mut different_origin = decode_body();
    different_origin.original_head = CheckpointDigest::from_bytes([0x82; 32]);
    assert_eq!(
        require_original(header, &different_origin, &original),
        invalid
    );
    let mut early = decode_body();
    early.aborted_at = UnixSeconds::new(0).unwrap();
    assert_eq!(require_original(header, &early, &original), invalid);
    for changed in [
        ledger::Header {
            digest: CommandDigest::from_bytes([0x83; 32]),
            ..decode_header()
        },
        ledger::Header {
            order: None,
            ..decode_header()
        },
        ledger::Header {
            revision: original.frame.header.revision,
            ..decode_header()
        },
    ] {
        assert_eq!(require_original(&changed, &body, &original), invalid);
    }
    Box::pin(proof::verify_retained_proofs(
        connection,
        input,
        crypto,
        body,
        header,
        original.receipt.rumor().recipients(),
    ))
    .await;
}
