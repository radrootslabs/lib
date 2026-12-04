//! Independently reconstruct every installed effect from original T0/T1/S.
use super::*;
#[derive(Serialize, Deserialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
pub(super) struct Movement {
    pub version: u8,
    pub operation: OperationId,
    pub digest: CommandDigest,
    pub record: RecordId,
    pub effect: Effect,
}
pub(in crate::workspace::stock) struct Retained {
    pub frame: ledger::Retained,
    pub receipt: StockInstallationReceipt,
    projection: Projection,
    movements: Vec<ledger::MovementWitness>,
}
pub(super) fn head(header: &ledger::Header, body: &[u8]) -> CheckpointDigest {
    let mut h = Sha256::new();
    h.update(b"radroots.seller_stock.installation_chain.v1\0");
    h.update(header.namespace.workspace_id().as_bytes());
    h.update(header.namespace.authority().executor_id().as_bytes());
    h.update(
        header
            .namespace
            .authority()
            .generation()
            .get()
            .to_be_bytes(),
    );
    h.update(header.namespace.route_digest().as_bytes());
    h.update(header.actor.participant().as_bytes());
    h.update(
        header
            .actor
            .grant_id()
            .map(|v| *v.as_bytes())
            .unwrap_or([0; 32]),
    );
    h.update(header.operation.as_bytes());
    h.update(header.digest.as_bytes());
    h.update(header.transaction.as_bytes());
    h.update(header.revision.get().to_be_bytes());
    h.update([u8::from(header.previous.is_some())]);
    h.update(header.previous.map(|v| *v.as_bytes()).unwrap_or([0; 32]));
    h.update(Sha256::digest(body));
    CheckpointDigest::from_bytes(h.finalize().into())
}
pub(super) fn receipt(
    input: &AttachmentInput,
    header: &ledger::Header,
    body: &Body,
    protected: &[u8],
) -> Result<StockInstallationReceipt, OperationError> {
    Ok(StockInstallationReceipt {
        attempt: CommitAttempt::new(
            input.workspace_id(),
            body.operation,
            header.digest,
            Some(header.transaction),
        ),
        entry: EntryIdentity {
            operation: header.operation,
            revision: header.revision,
            head: header.head,
            protected_digest: Sha256::digest(protected).into(),
        },
        order: header.order.ok_or(OperationError::RecoveryRequired)?,
        record: body.record,
        at: body.installed_at,
        checkpoint: radroots_storage::inventory::InventoryCheckpointRef::from_host_metadata(
            input.authority(),
            header.revision,
            Some(header.head),
        )?
        .with_authorization(body.authorization),
        pools: body.effects.iter().map(|value| value.after).collect(),
        work: body.work.map(|value| StockPublicationWork {
            recipient: value.recipient,
            seal: value.seal,
            evidence: value.evidence.map(|v| v.digest),
        }),
    })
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
    Ok(Some(
        Box::pin(read_frame(connection, input, crypto, frame)).await?,
    ))
}

fn require_original(
    header: &ledger::Header,
    body: &Body,
    plan: &signing_plan::codec::Retained,
    original: &super::super::acceptance::codec::Retained,
) -> Result<(), OperationError> {
    if header.related_operation != Some(body.operation)
        || header.order != Some(original.receipt.order_id())
        || header.actor.participant() != original.frame.header.actor.participant()
        || header.digest != original.frame.header.digest
        || header.revision <= plan.frame.header.revision
        || plan.frame.header.head != body.plan_head
        || plan.bound.plan().operation_id() != body.operation
        || plan.bound.plan().command_digest() != header.digest
        || plan.bound.preparation().rumor().record_id() != body.record
        || body.installed_at < plan.bound.bound_at()
    {
        return Err(OperationError::RecoveryRequired);
    }
    Ok(())
}

fn require_work(
    work: &Work,
    plan: &signing_plan::codec::Retained,
    index: usize,
) -> Result<(), OperationError> {
    let recipients = plan.bound.preparation().rumor().recipients();
    if work.recipient != recipients[index]
        || work.intent != plan.bound.intent_digests()[index]
        || work.seal != plan.bound.plan().seals()[index].event_id()
    {
        return Err(OperationError::RecoveryRequired);
    }
    Ok(())
}

async fn read_frame(
    connection: &mut SqliteConnection,
    input: &AttachmentInput,
    crypto: &WorkspaceCrypto,
    frame: ledger::Retained,
) -> Result<Retained, OperationError> {
    if frame.header.family != ledger::Family::Installation {
        return Err(OperationError::RecoveryRequired);
    }
    let body: Body = super::super::super::closed_record(&frame.body)
        .map_err(|_| OperationError::RecoveryRequired)?;
    body.validate_shape()?;
    if head(&frame.header, &frame.body) != frame.header.head {
        return Err(OperationError::RecoveryRequired);
    }
    let plan = Box::pin(signing_plan::read_entry(
        connection,
        input,
        crypto,
        body.plan_entry,
    ))
    .await?
    .ok_or(OperationError::RecoveryRequired)?;
    let original = Box::pin(super::super::acceptance::codec::read(
        connection,
        input,
        crypto,
        body.operation,
    ))
    .await?
    .ok_or(OperationError::RecoveryRequired)?;
    let header = &frame.header;
    require_original(header, &body, &plan, &original)?;
    let sequence = original.commitment_sequence()?;
    if body
        .commit_sequence
        .unwrap_or(Sequence::new(1).map_err(|_| OperationError::RecoveryRequired)?)
        != sequence
        || (body.version == 2 && sequence.get() < 2)
    {
        return Err(OperationError::RecoveryRequired);
    }
    let changes = original
        .plan_releases(connection, input, crypto, header.revision.get())
        .await?;
    if body.changes.as_deref().unwrap_or(&[]) != changes {
        return Err(OperationError::RecoveryRequired);
    }
    let mut allocations: std::collections::BTreeMap<_, _> = original
        .held_allocations()?
        .into_iter()
        .map(|(pool, quantity)| (pool, (quantity, StockTicks::ZERO)))
        .collect();
    for change in &changes {
        if change.backed != StockTicks::ZERO {
            let quantities = allocations
                .entry(change.pool)
                .or_insert((StockTicks::ZERO, StockTicks::ZERO));
            quantities.1 = quantities
                .1
                .checked_add(change.backed)
                .map_err(|_| OperationError::RecoveryRequired)?;
        }
    }
    if allocations.len() != body.effects.len() {
        return Err(OperationError::RecoveryRequired);
    }
    for ((pool, (quantity, released)), effect) in allocations.into_iter().zip(&body.effects) {
        if pool != effect.before.id()
            || quantity != effect.quantity
            || released != effect.released.unwrap_or(StockTicks::ZERO)
            || effect.before.version().get() == 0
            || after(effect.before, quantity, released)? != effect.after
        {
            return Err(OperationError::RecoveryRequired);
        }
    }
    let mut peer = false;
    for (index, work) in body.work.iter().enumerate() {
        require_work(work, &plan, index)?;
        if let Some(selected) = work.evidence {
            let obtained = Box::pin(selection::open(
                connection,
                input,
                crypto,
                body.operation,
                work.recipient,
                selection::Selected {
                    entry: selected.entry,
                    revision: selected.revision,
                    digest: selected.digest,
                },
            ))
            .await?;
            if obtained.frame.header.revision >= header.revision {
                return Err(OperationError::RecoveryRequired);
            }
            if work.recipient != input.participant() {
                peer = true;
            }
        }
    }
    if !peer {
        return Err(OperationError::RecoveryRequired);
    }
    let mut movements = Vec::with_capacity(body.effects.len());
    for effect in &body.effects {
        let witness =
            ledger::MovementWitness::read(connection, header, effect.movement, effect.before.id())
                .await?;
        let clear = crypto
            .open_stock_record(
                input,
                if body.version == 2 {
                    "replacement_movement"
                } else {
                    "installation_movement"
                },
                &effect.movement,
                &witness.protected,
            )
            .await?;
        let movement: Movement = clear
            .expose_secret(|bytes| super::super::super::closed_record(bytes))
            .map_err(|_| OperationError::RecoveryRequired)?;
        if movement
            != (Movement {
                version: body.version,
                operation: header.operation,
                digest: header.digest,
                record: body.record,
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
    let projection = Projection::new(header, &body)?;
    let receipt = receipt(input, header, &body, &frame.protected)?;
    let retained = Retained {
        frame,
        receipt,
        projection,
        movements,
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
        self.frame
            .confirm_movements(connection, &self.movements)
            .await?;
        Ok(())
    }
    pub(in crate::workspace::stock) fn into_history(self) -> ledger::HistoryEntry {
        ledger::HistoryEntry {
            deficit: None,
            delivery: None,
            envelope: None,
            aborted: None,
            preparation: None,
            local_record: None,
            header: self.frame.header,
            protected: self.frame.protected,
            parts_witness: self.frame.parts_witness,
            pools: self.receipt.pools,
            mapping: None,
            movements: self.movements,
            signing: None,
            installation: Some(self.projection),
        }
    }
}

#[cfg(test)]
pub(in crate::workspace::stock) async fn verify_original_and_work(
    connection: &mut SqliteConnection,
    input: &AttachmentInput,
    crypto: &WorkspaceCrypto,
    installed: &StockInstallationReceipt,
) {
    let operation = installed.entry.operation;
    let retained = read_entry(connection, input, crypto, operation)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(retained.receipt.attempt(), installed.attempt());
    assert_eq!(retained.receipt.checkpoint(), installed.checkpoint());
    let mut frame = retained.frame;
    let mut body: Body = super::super::super::closed_record(&frame.body).unwrap();
    let plan = signing_plan::read_entry(connection, input, crypto, body.plan_entry)
        .await
        .unwrap()
        .unwrap();
    let original = super::super::acceptance::codec::read(connection, input, crypto, body.operation)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        read_entry(connection, input, crypto, body.operation)
            .await
            .err(),
        Some(OperationError::RecoveryRequired),
        "a retained preparation has the wrong family for installation"
    );
    assert!(
        read_entry(
            connection,
            input,
            crypto,
            OperationId::from_bytes([0xaf; 32])
        )
        .await
        .unwrap()
        .is_none()
    );
    let header = &mut frame.header;
    let expected = Err(OperationError::RecoveryRequired);
    require_original(header, &body, &plan, &original).unwrap();

    let related = header
        .related_operation
        .replace(OperationId::from_bytes([0xa1; 32]));
    assert_eq!(require_original(header, &body, &plan, &original), expected);
    header.related_operation = related;
    let order = header.order.replace(OrderId::from_bytes([0xa2; 32]));
    assert_eq!(require_original(header, &body, &plan, &original), expected);
    header.order = order;
    let digest = header.digest;
    header.digest = CommandDigest::from_bytes([0xa3; 32]);
    assert_eq!(require_original(header, &body, &plan, &original), expected);
    header.digest = digest;
    let revision = header.revision;
    header.revision = plan.frame.header.revision;
    assert_eq!(require_original(header, &body, &plan, &original), expected);
    header.revision = revision;
    let head = body.plan_head;
    body.plan_head = CheckpointDigest::from_bytes([0xa4; 32]);
    assert_eq!(require_original(header, &body, &plan, &original), expected);
    body.plan_head = head;
    let record = body.record;
    body.record = RecordId::from_bytes([0xa5; 32]);
    assert_eq!(require_original(header, &body, &plan, &original), expected);
    body.record = record;
    let installed_at = body.installed_at;
    body.installed_at = UnixSeconds::new(plan.bound.bound_at().get() - 1).unwrap();
    assert_eq!(require_original(header, &body, &plan, &original), expected);
    body.installed_at = installed_at;

    let actor = header.actor;
    let peer = body
        .work
        .iter()
        .find(|work| work.recipient != actor.participant())
        .unwrap()
        .recipient;
    header.actor =
        radroots_domain::ActorRef::new(peer, actor.role(), actor.organization(), actor.grant_id());
    assert_eq!(require_original(header, &body, &plan, &original), expected);
    header.actor = actor;
    let operation = body.operation;
    let related = header.related_operation;
    body.operation = OperationId::from_bytes([0xa6; 32]);
    assert_ne!(body.operation, operation);
    header.related_operation = Some(body.operation);
    assert_eq!(require_original(header, &body, &plan, &original), expected);
    header.related_operation = related;
    body.operation = operation;
    require_original(header, &body, &plan, &original).unwrap();

    for (index, work) in body.work.iter().enumerate() {
        require_work(work, &plan, index).unwrap();
        for changed in [
            Work {
                recipient: body.work[1 - index].recipient,
                ..*work
            },
            Work {
                intent: body.work[1 - index].intent,
                ..*work
            },
            Work {
                seal: body.work[1 - index].seal,
                ..*work
            },
        ] {
            assert_eq!(require_work(&changed, &plan, index), expected);
        }
    }
    verify_detached_installation(connection, input, crypto, &frame, &plan).await;
}

#[cfg(test)]
async fn verify_detached_installation(
    connection: &mut SqliteConnection,
    input: &AttachmentInput,
    crypto: &WorkspaceCrypto,
    original: &ledger::Retained,
    plan: &signing_plan::codec::Retained,
) {
    let header = serde_json::to_vec(&original.header).unwrap();
    let decode = || super::super::super::closed_record::<Body>(&original.body).unwrap();
    let body = decode();
    assert_eq!(body.version, 1);
    assert!(!body.effects.is_empty());
    assert_ne!(body.effects[0].quantity, StockTicks::ZERO);
    let peer_revision = body
        .work
        .iter()
        .find(|work| work.recipient != input.participant())
        .and_then(|work| work.evidence)
        .unwrap()
        .revision;
    assert!(peer_revision > plan.frame.header.revision);
    assert!(peer_revision < original.header.revision);

    let detached = |body: &Body| {
        let bytes = zeroize::Zeroizing::new(serde_json::to_vec(body).unwrap());
        let mut header = serde_json::from_slice::<ledger::Header>(&header).unwrap();
        header.head = head(&header, &bytes);
        ledger::Retained {
            header,
            body: bytes,
            protected: original.protected.clone(),
            parts_witness: original.parts_witness,
        }
    };
    type Change = fn(&mut Body);
    let cases: &[(&str, Change)] = &[
        ("replacement claims the wrong sequence", |body| {
            body.version = 2;
            body.commit_sequence = Some(Sequence::new(2).unwrap());
            body.changes = Some(Vec::new());
        }),
        ("replacement claims the initial sequence", |body| {
            body.version = 2;
            body.commit_sequence = Some(Sequence::new(1).unwrap());
            body.changes = Some(Vec::new());
        }),
        ("missing held-pool effect", |body| {
            body.effects.pop();
        }),
        ("different held pool", |body| {
            let before = &mut body.effects[0].before;
            let id = radroots_domain::PoolId::from_bytes([0; 32]);
            assert_ne!(id, before.id());
            *before = PoolSnapshot::new(id, before.unit(), before.balances(), before.version());
        }),
        ("different held quantity", |body| {
            let quantity = &mut body.effects[0].quantity;
            *quantity = StockTicks::new(quantity.get() + 1).unwrap();
        }),
        ("unversioned prior pool", |body| {
            let before = &mut body.effects[0].before;
            *before = PoolSnapshot::new(
                before.id(),
                before.unit(),
                before.balances(),
                Sequence::new(0).unwrap(),
            );
        }),
        ("unchanged balances after installation", |body| {
            body.effects[0].after = body.effects[0].before;
        }),
        ("no evidence for the peer", |body| {
            for work in &mut body.work {
                work.evidence = None;
            }
        }),
    ];
    for (case, change) in cases {
        let mut changed = decode();
        change(&mut changed);
        changed.validate_shape().unwrap();
        assert!(
            matches!(
                read_frame(connection, input, crypto, detached(&changed)).await,
                Err(OperationError::RecoveryRequired)
            ),
            "{case}"
        );
    }
    let mut crossed_head = detached(&body);
    crossed_head.header.head = CheckpointDigest::from_bytes([0xa7; 32]);
    assert!(matches!(
        read_frame(connection, input, crypto, crossed_head).await,
        Err(OperationError::RecoveryRequired)
    ));
    let mut concurrent_evidence = detached(&body);
    concurrent_evidence.header.revision = peer_revision;
    concurrent_evidence.header.head = head(&concurrent_evidence.header, &concurrent_evidence.body);
    assert!(matches!(
        read_frame(connection, input, crypto, concurrent_evidence).await,
        Err(OperationError::RecoveryRequired)
    ));
    let retained = read_entry(connection, input, crypto, original.header.operation)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(retained.frame.header.head, original.header.head);
    assert_eq!(retained.frame.body.as_slice(), original.body.as_slice());
}
