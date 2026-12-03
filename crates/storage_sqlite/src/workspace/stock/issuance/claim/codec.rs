use super::*;
pub(in crate::workspace::stock) struct Retained {
    pub frame: ledger::Retained,
    pub report: StockSigningAttempt,
    projection: Projection,
}
pub(super) fn head(header: &ledger::Header, body: &[u8]) -> radroots_domain::CheckpointDigest {
    let mut hash = Sha256::new();
    hash.update(b"radroots.seller_stock.signing_claim_chain.v1\0");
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
pub(in crate::workspace::stock) async fn read_entry(
    connection: &mut SqliteConnection,
    input: &AttachmentInput,
    crypto: &WorkspaceCrypto,
    entry: OperationId,
) -> Result<Option<Retained>, OperationError> {
    let Some(frame) = ledger::read(connection, input, crypto, entry).await? else {
        return Ok(None);
    };
    if frame.header.family != ledger::Family::SigningClaim || frame.body.len() > 16 * 1024 {
        return Err(OperationError::RecoveryRequired);
    }
    let body: Body = super::super::super::closed_record(&frame.body)
        .map_err(|_| OperationError::RecoveryRequired)?;
    let plan = Box::pin(signing_plan::read_entry(
        connection,
        input,
        crypto,
        body.plan_entry,
    ))
    .await?
    .ok_or(OperationError::RecoveryRequired)?;
    let selected = intent(&plan.bound, body.recipient, CancellationSignal::new())?;
    let header = &frame.header;
    validate_metadata(header, &body, &frame.body, &plan, &selected)?;
    let projection = Projection {
        operation: body.operation,
        recipient: body.recipient,
        kind: ProjectionKind::Claim,
    };
    let report = StockSigningAttempt {
        bound: Arc::new(plan.bound),
        recipient: body.recipient,
        entry: EntryIdentity {
            operation: header.operation,
            revision: header.revision,
            head: header.head,
            protected_digest: Sha256::digest(&frame.protected).into(),
        },
        transaction: header.transaction,
        claimed_at: body.claimed_at,
        binding: selected.binding(),
    };
    let retained = Retained {
        frame,
        report,
        projection,
    };
    retained.confirm(connection).await?;
    Ok(Some(retained))
}

fn validate_metadata(
    header: &ledger::Header,
    body: &Body,
    raw: &[u8],
    plan: &signing_plan::codec::Retained,
    selected: &SigningIntent,
) -> Result<(), OperationError> {
    if body.version != 1
        || header.related_operation != Some(body.operation)
        || header.digest != plan.bound.plan().command_digest()
        || body.operation != plan.bound.plan().operation_id()
        || header.actor != plan.frame.header.actor
        || header.order != plan.frame.header.order
        || header.revision <= plan.frame.header.revision
        || body.plan_transaction != plan.frame.header.transaction
        || body.plan_head != plan.frame.header.head
        || body.plan_digest != *plan.bound.plan().digest()
        || body.intent != *selected.binding().digest()
        || body.deadline != plan.bound.preparation().first_issue_deadline()
        || body.claimed_at < plan.bound.bound_at()
        || body.claimed_at >= body.deadline
        || head(header, raw) != header.head
    {
        return Err(OperationError::RecoveryRequired);
    }
    Ok(())
}

impl Retained {
    pub(in crate::workspace::stock) fn identity(&self) -> EntryIdentity {
        self.report.entry
    }
    pub(in crate::workspace::stock) async fn confirm(
        &self,
        connection: &mut SqliteConnection,
    ) -> Result<(), OperationError> {
        ledger::confirm_header(connection, &self.frame.header, &self.frame.protected).await?;
        ledger::confirm_parts(
            connection,
            self.frame.header.actor,
            self.frame.header.operation,
            self.frame.parts_witness,
            self.frame.header.parts,
        )
        .await?;
        self.projection
            .confirm(
                connection,
                self.frame.header.actor.participant(),
                self.frame.header.operation,
            )
            .await?;
        let count: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM stock_movements WHERE actor=? AND operation_id=?",
        )
        .bind(self.frame.header.actor.participant().as_bytes().as_slice())
        .bind(self.frame.header.operation.as_bytes().as_slice())
        .fetch_one(connection)
        .await
        .map_err(|_| OperationError::RecoveryRequired)?;
        if count != 0 {
            return Err(OperationError::RecoveryRequired);
        }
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

#[cfg(test)]
pub(in crate::workspace::stock) async fn verify_metadata_regressions(
    connection: &mut SqliteConnection,
    input: &AttachmentInput,
    crypto: &WorkspaceCrypto,
    frame: &ledger::Retained,
) {
    use radroots_domain::CheckpointDigest;

    let decode_body = || super::super::super::closed_record::<Body>(&frame.body).unwrap();
    let encoded_header = serde_json::to_vec(&frame.header).unwrap();
    let decode_header = || serde_json::from_slice::<ledger::Header>(&encoded_header).unwrap();
    let body = decode_body();
    let plan = signing_plan::read_entry(connection, input, crypto, body.plan_entry)
        .await
        .unwrap()
        .unwrap();
    let selected = intent(&plan.bound, body.recipient, CancellationSignal::new()).unwrap();
    let validate = |header: &ledger::Header, body: &Body| {
        validate_metadata(header, body, &frame.body, &plan, &selected)
    };
    validate(&frame.header, &body).unwrap();

    type Change = fn(&mut ledger::Header, &mut Body);
    let changes: &[(&str, Change)] = &[
        ("version", |_, body| body.version = 2),
        ("related operation", |header, _| {
            header.related_operation = None
        }),
        ("command digest", |header, _| {
            header.digest = CommandDigest::from_bytes([73; 32])
        }),
        ("plan operation", |header, body| {
            body.operation = OperationId::from_bytes([74; 32]);
            header.related_operation = Some(body.operation);
        }),
        ("actor", |header, _| {
            header.actor = radroots_domain::ActorRef::new(
                header.actor.participant(),
                header.actor.role(),
                None,
                Some(radroots_domain::GrantId::from_bytes([75; 32])),
            );
        }),
        ("order", |header, _| header.order = None),
        ("revision", |header, _| {
            header.revision = Sequence::new(1).unwrap()
        }),
        ("plan transaction", |_, body| {
            body.plan_transaction = TransactionId::from_bytes([76; 32])
        }),
        ("plan head", |_, body| {
            body.plan_head = CheckpointDigest::from_bytes([77; 32])
        }),
        ("plan digest", |_, body| body.plan_digest = [78; 32]),
        ("intent", |_, body| body.intent = [79; 32]),
        ("issuance deadline", |_, body| {
            body.deadline = UnixSeconds::new(0).unwrap()
        }),
        ("claimed before plan", |_, body| {
            body.claimed_at = UnixSeconds::new(0).unwrap()
        }),
        ("claimed at deadline", |_, body| {
            body.claimed_at = body.deadline
        }),
        ("claim head", |header, _| {
            header.head = CheckpointDigest::from_bytes([80; 32])
        }),
    ];
    for (field, change) in changes {
        let mut header = decode_header();
        let mut body = decode_body();
        change(&mut header, &mut body);
        assert_eq!(
            validate(&header, &body),
            Err(OperationError::RecoveryRequired),
            "{field}"
        );
    }
    validate(&frame.header, &body).unwrap();
}
