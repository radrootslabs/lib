//! Exact original preparation validation, independent of fresh source readiness.
use super::*;

#[derive(Serialize, Deserialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
pub(super) struct Hold {
    pub version: u8,
    pub operation: OperationId,
    pub digest: CommandDigest,
    pub order: OrderId,
    pub effect: plan::Effect,
}
pub(in crate::workspace::stock) struct Retained {
    pub frame: ledger::Retained,
    pub receipt: StockAcceptanceReceipt,
    pub movements: Vec<ledger::MovementWitness>,
    order_cipher: Vec<u8>,
    operation_keyed: bool,
}
impl Retained {
    pub(in crate::workspace::stock) async fn plan_releases(
        &self,
        connection: &mut SqliteConnection,
        input: &AttachmentInput,
        crypto: &WorkspaceCrypto,
        before_revision: u64,
    ) -> Result<Vec<super::super::changes::Release>, OperationError> {
        let body: Body = super::super::super::closed_record(&self.frame.body)
            .map_err(|_| OperationError::RecoveryRequired)?;
        replacement::releases(&body, connection, input, crypto, before_revision).await
    }
    pub(in crate::workspace::stock) async fn confirm_replacement_residual(
        &self,
        connection: &mut SqliteConnection,
        input: &AttachmentInput,
        crypto: &WorkspaceCrypto,
        before_revision: u64,
    ) -> Result<(), OperationError> {
        let body: Body = super::super::super::closed_record(&self.frame.body)
            .map_err(|_| OperationError::RecoveryRequired)?;
        replacement::confirm_residual(&body, connection, input, crypto, before_revision).await
    }
    pub(in crate::workspace::stock) fn terms(
        &self,
    ) -> Result<radroots_domain::Terms, OperationError> {
        let body: Body = super::super::super::closed_record(&self.frame.body)
            .map_err(|_| OperationError::RecoveryRequired)?;
        radroots_protocol::terms::decode(body.terms.get().as_bytes())
            .map_err(|_| OperationError::RecoveryRequired)
    }
    pub(in crate::workspace::stock) fn mappings(
        &self,
    ) -> Result<Vec<radroots_domain::stock::OptionPoolMapping>, OperationError> {
        let body: Body = super::super::super::closed_record(&self.frame.body)
            .map_err(|_| OperationError::RecoveryRequired)?;
        Ok(body.mappings)
    }
    pub(in crate::workspace::stock) fn affected_pools(
        &self,
    ) -> Result<Vec<PoolId>, OperationError> {
        let body: Body = super::super::super::closed_record(&self.frame.body)
            .map_err(|_| OperationError::RecoveryRequired)?;
        Ok(if body.replacement.is_some() {
            body.pools.into_iter().map(|pool| pool.id()).collect()
        } else {
            self.receipt
                .held_pools()
                .iter()
                .map(|pool| pool.id())
                .collect()
        })
    }
    pub(in crate::workspace::stock) fn affected_pool_snapshots(
        &self,
    ) -> Result<Vec<PoolSnapshot>, OperationError> {
        let body: Body = super::super::super::closed_record(&self.frame.body)
            .map_err(|_| OperationError::RecoveryRequired)?;
        Ok(if body.replacement.is_some() {
            body.pools
        } else {
            self.receipt.held_pools().to_vec()
        })
    }
    pub(in crate::workspace::stock) fn commitment_sequence(
        &self,
    ) -> Result<Sequence, OperationError> {
        let record = replacement::record(&self.receipt)?;
        let radroots_domain::CommercePayload::AgreementCommitted(commitment) =
            record.content().payload()
        else {
            return Err(OperationError::RecoveryRequired);
        };
        Ok(commitment.seller_sequence())
    }
    pub(in crate::workspace::stock) fn held_allocations(
        &self,
    ) -> Result<Vec<(PoolId, radroots_domain::stock::StockTicks)>, OperationError> {
        let body: Body = super::super::super::closed_record(&self.frame.body)
            .map_err(|_| OperationError::RecoveryRequired)?;
        Ok(body
            .effects
            .iter()
            .map(|effect| (effect.before().id(), effect.quantity()))
            .collect())
    }
    pub(in crate::workspace::stock) fn original_allocations(
        &self,
    ) -> Result<Vec<radroots_domain::stock::StockAllocation>, OperationError> {
        let body: Body = super::super::super::closed_record(&self.frame.body)
            .map_err(|_| OperationError::RecoveryRequired)?;
        Ok(body.allocations)
    }
    pub fn command(&self) -> Result<CapturedStockCommitment, OperationError> {
        let body: Body = super::super::super::closed_record(&self.frame.body)
            .map_err(|_| OperationError::RecoveryRequired)?;
        CapturedStockCommitment::parse(body.command.get().as_bytes())
            .map_err(|_| OperationError::RecoveryRequired)
    }
    pub fn identity(&self) -> checkpoint::EntryIdentity {
        checkpoint::EntryIdentity {
            operation: self.frame.header.operation,
            revision: self.frame.header.revision,
            head: self.frame.header.head,
            protected_digest: Sha256::digest(&self.frame.protected).into(),
        }
    }
    pub async fn confirm(&self, connection: &mut SqliteConnection) -> Result<(), OperationError> {
        self.frame.confirm_frame(connection).await?;
        self.frame
            .confirm_movements(connection, &self.movements)
            .await?;
        let actor = self.frame.header.actor.participant();
        let order = self.receipt.order_id();
        let query = if self.operation_keyed {
            sqlx::query_scalar("SELECT count(*) FROM stock_orders WHERE actor=? AND operation_id=? AND order_id=? AND revision=1 AND protected=?")
                .bind(actor.as_bytes().as_slice())
                .bind(self.frame.header.operation.as_bytes().as_slice())
                .bind(order.as_bytes().as_slice())
                .bind(&self.order_cipher)
        } else {
            sqlx::query_scalar(
                "SELECT count(*) FROM stock_orders WHERE order_id=? AND revision=1 AND protected=?",
            )
            .bind(order.as_bytes().as_slice())
            .bind(&self.order_cipher)
        };
        let count: i64 = query
            .fetch_one(connection)
            .await
            .map_err(|_| OperationError::RecoveryRequired)?;
        if count != 1 {
            return Err(OperationError::RecoveryRequired);
        }
        Ok(())
    }
    pub fn into_history(self) -> ledger::HistoryEntry {
        let preparation = self.operation_keyed.then(|| {
            preparation_digest(
                self.frame.header.actor.participant().as_bytes(),
                self.frame.header.operation.as_bytes(),
                self.receipt.order_id().as_bytes(),
                &self.order_cipher,
            )
        });
        ledger::HistoryEntry {
            deficit: None,
            delivery: None,
            envelope: None,
            aborted: None,
            preparation,
            local_record: None,
            installation: None,
            signing: None,
            header: self.frame.header,
            protected: self.frame.protected,
            parts_witness: self.frame.parts_witness,
            pools: self.receipt.into_held_pools(),
            mapping: None,
            movements: self.movements,
        }
    }
}
fn preparation_digest(
    actor: &[u8; 32],
    operation: &[u8; 32],
    order: &[u8; 32],
    protected: &[u8],
) -> [u8; 32] {
    let mut hash = Sha256::new();
    hash.update(b"radroots.seller_stock.preparation_projection.v1\0");
    hash.update(actor);
    hash.update(operation);
    hash.update(order);
    hash.update(1_u64.to_be_bytes());
    hash.update((protected.len() as u64).to_be_bytes());
    hash.update(protected);
    hash.finalize().into()
}
pub(in crate::workspace::stock) async fn raw_preparation(
    connection: &mut SqliteConnection,
    actor: &[u8; 32],
    operation: &[u8; 32],
) -> Result<[u8; 32], OperationError> {
    let (order, protected) =
        read_preparation_projection(connection, PreparationKey::Operation { actor, operation })
            .await?;
    Ok(preparation_digest(actor, operation, &order, &protected))
}

enum PreparationKey<'a> {
    Operation {
        actor: &'a [u8; 32],
        operation: &'a [u8; 32],
    },
    Order(&'a OrderId),
}

async fn read_preparation_projection(
    connection: &mut SqliteConnection,
    key: PreparationKey<'_>,
) -> Result<([u8; 32], Vec<u8>), OperationError> {
    let query = match key {
        PreparationKey::Operation { actor, operation } => sqlx::query_as(
            "SELECT order_id, protected FROM stock_orders
             WHERE actor=? AND operation_id=? AND revision=1
               AND length(protected) BETWEEN 1 AND 262144",
        )
        .bind(actor.as_slice())
        .bind(operation.as_slice()),
        PreparationKey::Order(order) => sqlx::query_as(
            "SELECT order_id, protected FROM stock_orders
             WHERE order_id=? AND revision=1 AND length(protected) BETWEEN 1 AND 262144",
        )
        .bind(order.as_bytes().as_slice()),
    };
    let (order, protected): (Vec<u8>, Vec<u8>) = query
        .fetch_optional(connection)
        .await
        .map_err(|_| OperationError::RecoveryRequired)?
        .ok_or(OperationError::RecoveryRequired)?;
    let order = order
        .try_into()
        .map_err(|_| OperationError::RecoveryRequired)?;
    Ok((order, protected))
}
pub(super) fn receipt(
    input: &AttachmentInput,
    header: &ledger::Header,
    body: &Body,
    command: &CapturedStockCommitment,
) -> Result<StockAcceptanceReceipt, OperationError> {
    if body.seller_author_head.is_none() != (body.seller_author_sequence.get() == 0) {
        return Err(OperationError::RecoveryRequired);
    }
    let rumor = match command {
        CapturedStockCommitment::Acceptance(initial) => {
            let request = radroots_protocol::commerce::decode(
                body.original_request
                    .ok_or(OperationError::RecoveryRequired)?
                    .get()
                    .as_bytes(),
            )
            .map_err(|_| OperationError::RecoveryRequired)?;
            radroots_protocol::commerce::initial_commitment_rumor(
                initial,
                &request,
                body.seller_author_head
                    .map(|head| (head, body.seller_author_sequence)),
                body.observed_at,
            )
        }
        CapturedStockCommitment::TermsInstallation(command) => {
            let basis = body
                .replacement
                .as_ref()
                .ok_or(OperationError::RecoveryRequired)?;
            let decode = |raw: &RawValue| {
                radroots_protocol::commerce::decode(raw.get().as_bytes())
                    .map_err(|_| OperationError::RecoveryRequired)
            };
            radroots_protocol::commerce::replacement_commitment_rumor(
                command,
                &decode(basis.base)?,
                &decode(basis.proposal)?,
                &decode(basis.authorization)?,
                (
                    body.seller_author_head
                        .ok_or(OperationError::RecoveryRequired)?,
                    body.seller_author_sequence,
                ),
                body.observed_at,
            )
        }
    };
    let rumor = rumor.map_err(|_| OperationError::RecoveryRequired)?;
    StockAcceptanceReceipt::from_committed_store(
        input,
        CommitAttempt::new(
            input.workspace_id(),
            header.operation,
            header.digest,
            Some(header.transaction),
        ),
        header.order.ok_or(OperationError::RecoveryRequired)?,
        command.authorization(),
        command.terms_digest(),
        InventoryCheckpointRef::from_host_metadata(
            input.authority(),
            header.revision,
            Some(header.head),
        )?
        .with_authorization(body.authorization),
        body.effects.iter().map(|value| value.after()).collect(),
        body.allocations.len(),
        radroots_domain::IssuanceWindow::new(body.observed_at, body.issue_before)
            .map_err(|_| OperationError::RecoveryRequired)?,
        rumor,
    )
}
fn validate_retained_metadata(
    body: &Body<'_>,
    command: &CapturedStockCommitment,
    terms: &radroots_domain::Terms,
    terms_digest: TermsDigest,
    header: &ledger::Header,
    input: &AttachmentInput,
) -> Result<(), OperationError> {
    let expected = command
        .context()
        .expected()
        .ok_or(OperationError::RecoveryRequired)?;
    if !matches!(body.version, 1 | 2)
        || (body.seller_author_sequence.get() == 0) != body.seller_author_head.is_none()
        || body.minimum_revision >= header.revision
        || (body.minimum_revision.get() == 0) != body.minimum_head.is_none()
        || header.operation != command.context().operation_id()
        || header.actor != command.context().actor()
        || header.digest != command.digest()
        || command.context().workspace_id() != input.workspace_id()
        || command.context().authority() != input.authority()
        || command.context().route_digest() != input.route_digest()
        || header.order != Some(expected.order_id())
        || (body.version == 1
            && (expected.agreement().is_some() || expected.seller_sequence().get() != 0))
        || expected.checkpoint() != &body.coverage
        || expected.buyer_head() != body.buyer_head
        || terms_digest != command.terms_digest()
        || terms.seller() != header.actor.participant()
        || body.observed_at.get() == 0
        || body.expires <= body.observed_at
        || body.issue_before <= body.observed_at
        || body.issue_before > body.expires
        || body.issue_before.get() - body.observed_at.get() > 120
        || body.expires > command.context().not_after()
        || command.context().approval().is_none_or(|approval| {
            approval.scope() != command.command_name()
                || approval.intent_digest() != command.approval_intent_digest()
                || body.expires > approval.expires_at()
        })
        || body.source_minimum.authorization != body.authorization
        || body.listing_minimum.authorization != body.authorization
        || body.source_minimum.authority != input.authority()
        || body.listing_minimum.authority != input.authority()
        || (body.source_minimum.revision.get() == 0) != body.source_minimum.head.is_none()
        || (body.listing_minimum.revision.get() == 0) != body.listing_minimum.head.is_none()
        || body.movements.len() != body.effects.len()
        || body
            .movements
            .iter()
            .copied()
            .collect::<BTreeSet<_>>()
            .len()
            != body.movements.len()
        || body.effects.len() > 64
        || body.allocations.len() > 64
        || body.mappings.len() > 32
        || body.pools.len() > 96
    {
        return Err(OperationError::RecoveryRequired);
    }
    Ok(())
}

fn validate_initial_history(
    body: &Body<'_>,
    command: &CapturedStockCommitment,
    terms: &radroots_domain::Terms,
) -> Result<(), OperationError> {
    if body.replacement.is_some() || command.proposal().is_some() {
        return Err(OperationError::RecoveryRequired);
    }
    let original = radroots_protocol::commerce::decode(
        body.original_request
            .ok_or(OperationError::RecoveryRequired)?
            .get()
            .as_bytes(),
    )
    .map_err(|_| OperationError::RecoveryRequired)?;
    let radroots_domain::CommercePayload::Request(original_request) = original.content().payload()
    else {
        return Err(OperationError::RecoveryRequired);
    };
    if original.record_id() != command.authorization()
        || original_request.terms() != terms
        || original.content().header().order_id()
            != command.context().expected().map(|value| value.order_id())
        || original.content().header().author() != terms.buyer()
        || original.content().header().created_at() > body.observed_at
        || body.expires > original_request.expires_at()
        || original_request.quote().is_some() != body.original_quote.is_some()
    {
        return Err(OperationError::RecoveryRequired);
    }
    if let Some(raw) = body.original_quote {
        let quoted = radroots_protocol::commerce::decode(raw.get().as_bytes())
            .map_err(|_| OperationError::RecoveryRequired)?;
        let radroots_domain::CommercePayload::Quote(quote) = quoted.content().payload() else {
            return Err(OperationError::RecoveryRequired);
        };
        if Some(quoted.record_id()) != original_request.quote()
            || quote.terms() != terms
            || body.expires > quote.expires_at()
            || quoted.content().header().thread_id() != original.content().header().thread_id()
            || quoted.content().header().buyer() != terms.buyer()
            || quoted.content().header().seller() != terms.seller()
            || quoted.content().header().created_at() > body.observed_at
        {
            return Err(OperationError::RecoveryRequired);
        }
    }
    Ok(())
}

pub(in crate::workspace::stock) async fn read(
    connection: &mut SqliteConnection,
    input: &AttachmentInput,
    crypto: &WorkspaceCrypto,
    operation: OperationId,
) -> Result<Option<Retained>, OperationError> {
    let Some(frame) = ledger::read(connection, input, crypto, operation).await? else {
        return Ok(None);
    };
    if frame.header.family != ledger::Family::Acceptance {
        return Err(OperationError::IdempotencyConflict);
    }
    let body: Body = super::super::super::closed_record(&frame.body)
        .map_err(|_| OperationError::RecoveryRequired)?;
    let command = CapturedStockCommitment::parse(body.command.get().as_bytes())
        .map_err(|_| OperationError::RecoveryRequired)?;
    let terms = radroots_protocol::terms::decode(body.terms.get().as_bytes())
        .map_err(|_| OperationError::RecoveryRequired)?;
    let encoded = radroots_protocol::terms::EncodedTerms::capture(&terms)
        .map_err(|_| OperationError::RecoveryRequired)?;
    if body.version == 1 {
        validate_initial_history(&body, &command, &terms)?;
    } else {
        replacement::validate(&body, &command)?;
    }
    let header = &frame.header;
    validate_retained_metadata(&body, &command, &terms, encoded.digest(), header, input)?;
    if head(header, &frame.body) != header.head {
        return Err(OperationError::RecoveryRequired);
    }
    if body.version == 1 {
        let (allocations, effects) = plan::resolve(&terms, &command, &body.mappings, &body.pools)
            .map_err(|_| OperationError::RecoveryRequired)?;
        if allocations != body.allocations || effects != body.effects {
            return Err(OperationError::RecoveryRequired);
        }
    }
    let expected_fence = fence(header, &command)?;
    let catalog: i64 = sqlx::query_scalar("PRAGMA user_version")
        .fetch_one(&mut *connection)
        .await
        .map_err(|_| OperationError::RecoveryRequired)?;
    let operation_keyed = match catalog {
        1..=12 => false,
        13..=20 => true,
        _ => return Err(OperationError::RecoveryRequired),
    };
    if body.version == 2 && catalog < 20 {
        return Err(OperationError::RecoveryRequired);
    }
    let actor = header.actor.participant();
    let key = if operation_keyed {
        PreparationKey::Operation {
            actor: actor.as_bytes(),
            operation: header.operation.as_bytes(),
        }
    } else {
        PreparationKey::Order(&expected_fence.order)
    };
    let (order_id, order_cipher) = read_preparation_projection(connection, key).await?;
    if &order_id != expected_fence.order.as_bytes() {
        return Err(OperationError::RecoveryRequired);
    }
    let clear = crypto
        .open_stock_record(
            input,
            "order",
            expected_fence.order.as_bytes(),
            &order_cipher,
        )
        .await?;
    let order: Fence = clear
        .expose_secret(|bytes| super::super::super::closed_record(bytes))
        .map_err(|_| OperationError::RecoveryRequired)?;
    if order != expected_fence {
        return Err(OperationError::RecoveryRequired);
    }
    let mut movements = Vec::new();
    for (id, effect) in body.movements.iter().zip(&body.effects) {
        let movement =
            ledger::MovementWitness::read(connection, header, *id, effect.before().id()).await?;
        let clear = crypto
            .open_stock_record(input, "acceptance_movement", id, &movement.protected)
            .await?;
        let hold: Hold = clear
            .expose_secret(|bytes| super::super::super::closed_record(bytes))
            .map_err(|_| OperationError::RecoveryRequired)?;
        if hold
            != (Hold {
                version: 1,
                operation,
                digest: header.digest,
                order: expected_fence.order,
                effect: *effect,
            })
        {
            return Err(OperationError::RecoveryRequired);
        }
        movements.push(movement);
    }
    movements.sort_by_key(|value| value.id);
    let retained = Retained {
        receipt: receipt(input, header, &body, &command)?,
        frame,
        movements,
        order_cipher,
        operation_keyed,
    };
    retained.confirm(connection).await?;
    Ok(Some(retained))
}

#[cfg(test)]
pub(in crate::workspace::stock) fn verify_retained_metadata_regressions(
    frame: &ledger::Retained,
    input: &AttachmentInput,
) {
    use radroots_domain::{ActorRef, RouteDigest, WorkspaceId};
    use serde_json::{Value, json};

    let decode = || super::super::super::closed_record::<Body<'_>>(&frame.body).unwrap();
    let original = decode();
    let command = CapturedStockCommitment::parse(original.command.get().as_bytes()).unwrap();
    let terms = radroots_protocol::terms::decode(original.terms.get().as_bytes()).unwrap();
    let terms_digest = radroots_protocol::terms::EncodedTerms::capture(&terms)
        .unwrap()
        .digest();
    let validate = |body: &Body<'_>| {
        validate_retained_metadata(body, &command, &terms, terms_digest, &frame.header, input)
    };
    validate(&original).unwrap();
    validate_initial_history(&original, &command, &terms).unwrap();
    let original_request = original.original_request.unwrap();
    let original_quote = original.original_quote.unwrap();
    let decoded_request =
        radroots_protocol::commerce::decode(original_request.get().as_bytes()).unwrap();
    let radroots_domain::CommercePayload::Request(request) = decoded_request.content().payload()
    else {
        panic!("the retained fixture must include its original request");
    };
    assert!(decoded_request.content().header().created_at().get() > 0);
    let invalid = |body: &Body<'_>| {
        assert_eq!(
            validate_initial_history(body, &command, &terms),
            Err(OperationError::RecoveryRequired)
        );
    };
    let mut without_request = decode();
    without_request.original_request = None;
    invalid(&without_request);
    let mut quoted_request = decode();
    quoted_request.original_request = Some(original_quote);
    invalid(&quoted_request);
    let mut without_quote = decode();
    without_quote.original_quote = None;
    invalid(&without_quote);
    let mut requested_quote = decode();
    requested_quote.original_quote = Some(original_request);
    invalid(&requested_quote);
    let mut early = decode();
    early.observed_at = UnixSeconds::new(0).unwrap();
    invalid(&early);
    let mut excessive_expiry = decode();
    excessive_expiry.expires = UnixSeconds::new(request.expires_at().get() + 1).unwrap();
    invalid(&excessive_expiry);
    verify_retained_initial_quote_bindings(frame, &command, &terms);
    assert!(!original.movements.is_empty());
    assert!(!original.allocations.is_empty());
    assert!(!original.mappings.is_empty());
    assert!(!original.pools.is_empty());

    type MetadataChange = fn(&mut Body<'_>);
    let changes: &[(&str, MetadataChange)] = &[
        ("wire version", |body| body.version = 3),
        ("causal checkpoint", |body| {
            let previous = &body.coverage;
            body.coverage = CheckpointRef::new(
                CheckpointDigest::from_bytes([121; 32]),
                previous.sequence(),
                previous.coverage(),
                previous.missing().to_vec(),
            )
            .unwrap();
        }),
        ("seller history", |body| {
            body.seller_author_head = if body.seller_author_head.is_some() {
                None
            } else {
                Some(RecordId::from_bytes([122; 32]))
            };
        }),
        ("minimum revision", |body| {
            body.minimum_revision = Sequence::new(999).unwrap();
        }),
        ("minimum head", |body| {
            body.minimum_head = if body.minimum_head.is_some() {
                None
            } else {
                Some(CheckpointDigest::from_bytes([123; 32]))
            };
        }),
        ("buyer history", |body| {
            body.buyer_head = if body.buyer_head.is_some() {
                None
            } else {
                Some(RecordId::from_bytes([124; 32]))
            };
        }),
        ("observation time", |body| {
            body.observed_at = UnixSeconds::new(0).unwrap();
        }),
        ("expiry at observation", |body| {
            body.expires = body.observed_at;
        }),
        ("issuance limit at observation", |body| {
            body.issue_before = body.observed_at;
        }),
        ("issuance limit after expiry", |body| {
            body.issue_before = UnixSeconds::new(body.expires.get() + 1).unwrap();
        }),
        ("issuance window beyond the maximum", |body| {
            body.observed_at = UnixSeconds::new(1).unwrap();
            body.issue_before = UnixSeconds::new(122).unwrap();
        }),
        ("source authorization", |body| {
            body.source_minimum.authorization = StockAuthorizationRef::from_host_metadata(
                Sequence::new(63).unwrap(),
                CheckpointDigest::from_bytes([127; 32]),
            )
            .unwrap();
        }),
        ("listing authorization", |body| {
            body.listing_minimum.authorization = StockAuthorizationRef::from_host_metadata(
                Sequence::new(63).unwrap(),
                CheckpointDigest::from_bytes([128; 32]),
            )
            .unwrap();
        }),
        ("source authority", |body| {
            body.source_minimum.authority = radroots_domain::AuthorityRef::new(
                ExecutorId::from_bytes([129; 32]),
                body.source_minimum.authority.generation(),
            );
        }),
        ("listing authority", |body| {
            body.listing_minimum.authority = radroots_domain::AuthorityRef::new(
                ExecutorId::from_bytes([130; 32]),
                body.listing_minimum.authority.generation(),
            );
        }),
        ("source checkpoint shape", |body| {
            body.source_minimum.head = if body.source_minimum.head.is_some() {
                None
            } else {
                Some(CheckpointDigest::from_bytes([125; 32]))
            };
        }),
        ("listing checkpoint shape", |body| {
            body.listing_minimum.head = if body.listing_minimum.head.is_some() {
                None
            } else {
                Some(CheckpointDigest::from_bytes([126; 32]))
            };
        }),
        ("missing movement", |body| body.movements.clear()),
        ("duplicate movement", |body| {
            body.movements.push(body.movements[0]);
            body.effects.push(body.effects[0]);
        }),
        ("too many movements", |body| {
            body.effects.resize(65, body.effects[0]);
            body.movements = (0..65).map(|index| [index; 32]).collect();
        }),
        ("too many allocations", |body| {
            body.allocations.resize(65, body.allocations[0])
        }),
        ("too many mappings", |body| {
            body.mappings.resize(33, body.mappings[0])
        }),
        ("too many pools", |body| {
            body.pools.resize(97, body.pools[0])
        }),
    ];
    for (field, change) in changes {
        let mut body = decode();
        change(&mut body);
        assert!(
            matches!(validate(&body), Err(OperationError::RecoveryRequired)),
            "{field}"
        );
    }
    let mut late = decode();
    late.expires = UnixSeconds::new(command.context().not_after().get() + 1).unwrap();
    assert_eq!(validate(&late), Err(OperationError::RecoveryRequired));

    let retained_header = serde_json::to_vec(&frame.header).unwrap();
    type HeaderChange = fn(&mut ledger::Header);
    let changes: &[(&str, HeaderChange)] = &[
        ("different operation", |header| {
            header.operation = OperationId::from_bytes([131; 32])
        }),
        ("different actor grant", |header| {
            header.actor = ActorRef::new(
                header.actor.participant(),
                header.actor.role(),
                header.actor.organization(),
                Some(GrantId::from_bytes([134; 32])),
            );
        }),
        ("different digest", |header| {
            header.digest = CommandDigest::from_bytes([132; 32])
        }),
        ("missing order", |header| header.order = None),
    ];
    for (field, change) in changes {
        let mut header: ledger::Header = serde_json::from_slice(&retained_header).unwrap();
        change(&mut header);
        assert!(
            matches!(
                validate_retained_metadata(
                    &original,
                    &command,
                    &terms,
                    terms_digest,
                    &header,
                    input
                ),
                Err(OperationError::RecoveryRequired)
            ),
            "{field}"
        );
    }
    assert!(matches!(
        validate_retained_metadata(
            &original,
            &command,
            &terms,
            TermsDigest::from_bytes([133; 32]),
            &frame.header,
            input,
        ),
        Err(OperationError::RecoveryRequired)
    ));

    for (workspace, authority, route) in [
        (
            WorkspaceId::from_bytes([135; 32]),
            input.authority(),
            input.route_digest(),
        ),
        (
            input.workspace_id(),
            radroots_domain::AuthorityRef::new(
                ExecutorId::from_bytes([136; 32]),
                input.authority().generation(),
            ),
            input.route_digest(),
        ),
        (
            input.workspace_id(),
            input.authority(),
            RouteDigest::from_bytes([137; 32]),
        ),
    ] {
        let crossed = AttachmentInput::new(
            workspace,
            authority,
            input.participant(),
            input.endpoint(),
            input.endpoint_identity(),
            input.grant_id(),
            input.checkpoint().clone(),
            route,
        )
        .unwrap();
        assert_eq!(
            validate_retained_metadata(
                &original,
                &command,
                &terms,
                terms_digest,
                &frame.header,
                &crossed,
            ),
            Err(OperationError::RecoveryRequired)
        );
    }

    let wire: Value = serde_json::from_str(original.command.get()).unwrap();
    for (field, value) in [
        (
            "/context/expected/agreement",
            json!(RecordId::from_bytes([138; 32])),
        ),
        ("/context/expected/seller_sequence", json!("1")),
        ("/context/approval", Value::Null),
        ("/context/approval/scope", json!("orders.install_terms")),
        (
            "/context/approval/intent_digest",
            json!(radroots_domain::ApprovalIntentDigest::from_bytes([139; 32])),
        ),
        (
            "/context/approval/expires_at",
            json!((original.expires.get() - 1).to_string()),
        ),
    ] {
        let mut wire = wire.clone();
        *wire.pointer_mut(field).unwrap() = value;
        if field.starts_with("/context/expected/") {
            let edited =
                CapturedStockCommitment::parse(&serde_json::to_vec(&wire).unwrap()).unwrap();
            wire["context"]["approval"]["intent_digest"] = json!(edited.approval_intent_digest());
        }
        let crossed = CapturedStockCommitment::parse(&serde_json::to_vec(&wire).unwrap()).unwrap();
        let mut header: ledger::Header = serde_json::from_slice(&retained_header).unwrap();
        header.digest = crossed.digest();
        assert_eq!(
            validate_retained_metadata(&original, &crossed, &terms, terms_digest, &header, input),
            Err(OperationError::RecoveryRequired),
            "{field}"
        );
    }
}

#[cfg(test)]
fn verify_retained_initial_quote_bindings(
    frame: &ledger::Retained,
    command: &CapturedStockCommitment,
    terms: &radroots_domain::Terms,
) {
    use radroots_domain::{
        CommerceContent, CommerceHeader, CommercePayload, SourceId, TermsQuote, TermsRequest,
        ThreadId,
    };
    use radroots_protocol::commerce::{EncodedRecord, decode as decode_commerce};
    use serde_json::{Value, json};

    let decode = || super::super::super::closed_record::<Body<'_>>(&frame.body).unwrap();
    let original = decode();
    let original_request =
        decode_commerce(original.original_request.unwrap().get().as_bytes()).unwrap();
    let original_quote =
        decode_commerce(original.original_quote.unwrap().get().as_bytes()).unwrap();
    let CommercePayload::Request(request) = original_request.content().payload() else {
        panic!("fixture requires a typed request");
    };
    let CommercePayload::Quote(quote) = original_quote.content().payload() else {
        panic!("fixture requires a typed quote");
    };
    let request_header = original_request.content().header();
    let quote_header = original_quote.content().header();
    let order = request_header.order_id().unwrap();
    let original_quote_id = original_quote.record_id();
    let original_quote_source = SourceId::from_bytes(*original_quote_id.as_bytes());
    assert_eq!(request.quote(), Some(original_quote_id));

    let capture_quote = |thread, created_at, expires_at| {
        let header = CommerceHeader::new(
            thread,
            quote_header.order_id(),
            quote_header.author(),
            quote_header.buyer(),
            quote_header.seller(),
            created_at,
            quote_header.author_sequence(),
            quote_header.author_previous(),
            quote_header.parents().to_vec(),
        )
        .unwrap();
        let payload = TermsQuote::new(quote.terms().clone(), expires_at, quote.in_reply_to());
        let content = CommerceContent::new(header, CommercePayload::Quote(payload)).unwrap();
        EncodedRecord::capture(&content).unwrap()
    };
    let validate = |quote: Option<&EncodedRecord>, request_order| {
        let quote_id = quote.map(EncodedRecord::record_id);
        let mut parents = request_header.parents().to_vec();
        parents.retain(|source| *source != original_quote_source);
        if let Some(id) = quote_id {
            parents.push(SourceId::from_bytes(*id.as_bytes()));
        }
        parents.sort_unstable();
        let header = CommerceHeader::new(
            request_header.thread_id(),
            Some(request_order),
            request_header.author(),
            request_header.buyer(),
            request_header.seller(),
            request_header.created_at(),
            request_header.author_sequence(),
            request_header.author_previous(),
            parents,
        )
        .unwrap();
        let payload = TermsRequest::new(request.terms().clone(), request.expires_at(), quote_id);
        let content = CommerceContent::new(header, CommercePayload::Request(payload)).unwrap();
        let captured = EncodedRecord::capture(&content).unwrap();
        let mut wire: Value = serde_json::from_slice(command.protected_wire()).unwrap();
        wire["input"]["request"] = json!(captured.record_id());
        wire["context"]["expected"]["buyer_head"] = json!(captured.record_id());
        let linked = CapturedStockCommitment::parse(&serde_json::to_vec(&wire).unwrap()).unwrap();
        assert_eq!(linked.authorization(), captured.record_id());
        let mut body = decode();
        body.original_request = Some(serde_json::from_slice(captured.protected_wire()).unwrap());
        body.original_quote =
            quote.map(|quote| serde_json::from_slice(quote.protected_wire()).unwrap());
        validate_initial_history(&body, &linked, terms)
    };
    let unchanged = capture_quote(
        quote_header.thread_id(),
        quote_header.created_at(),
        quote.expires_at(),
    );
    assert_eq!(
        unchanged.protected_wire(),
        original.original_quote.unwrap().get().as_bytes()
    );
    assert_eq!(validate(Some(&unchanged), order), Ok(()));
    assert_eq!(validate(None, order), Ok(()));
    let crossed_order = OrderId::from_bytes([140; 32]);
    assert_ne!(crossed_order, order);
    assert_eq!(
        validate(Some(&unchanged), crossed_order),
        Err(OperationError::RecoveryRequired)
    );

    let expired = capture_quote(
        quote_header.thread_id(),
        quote_header.created_at(),
        UnixSeconds::new(original.expires.get() - 1).unwrap(),
    );
    assert_ne!(expired.record_id(), original_quote_id);
    let mut mislinked = decode();
    mislinked.original_quote = Some(serde_json::from_slice(expired.protected_wire()).unwrap());
    assert_eq!(
        validate_initial_history(&mislinked, command, terms),
        Err(OperationError::RecoveryRequired)
    );
    let crossed_thread = ThreadId::from_bytes([141; 32]);
    assert_ne!(crossed_thread, request_header.thread_id());
    for (name, candidate) in [
        ("quote expired before the retained preparation", expired),
        (
            "quote belongs to another thread",
            capture_quote(
                crossed_thread,
                quote_header.created_at(),
                quote.expires_at(),
            ),
        ),
        (
            "quote appeared after the retained observation",
            capture_quote(
                quote_header.thread_id(),
                UnixSeconds::new(original.observed_at.get() + 1).unwrap(),
                quote.expires_at(),
            ),
        ),
    ] {
        assert_eq!(
            validate(Some(&candidate), order),
            Err(OperationError::RecoveryRequired),
            "{name}"
        );
    }
    let malformed = serde_json::from_str::<&RawValue>("{}").unwrap();
    let mut invalid_request = decode();
    invalid_request.original_request = Some(malformed);
    let mut invalid_quote = decode();
    invalid_quote.original_quote = Some(malformed);
    for body in [invalid_request, invalid_quote] {
        assert_eq!(
            validate_initial_history(&body, command, terms),
            Err(OperationError::RecoveryRequired)
        );
    }
}

#[cfg(test)]
pub(in crate::workspace::stock) fn verify_retained_replacement_basis(
    initial_frame: &ledger::Retained,
    replacement_frame: &ledger::Retained,
) {
    use radroots_domain::{CommerceContent, CommercePayload, TermsAuthorization};
    use radroots_protocol::commerce::{EncodedRecord, decode as decode_commerce};

    let initial: Body<'_> = super::super::super::closed_record(&initial_frame.body).unwrap();
    let decode =
        || super::super::super::closed_record::<Body<'_>>(&replacement_frame.body).unwrap();
    let original = decode();
    let command = CapturedStockCommitment::parse(original.command.get().as_bytes()).unwrap();
    let operation = command.context().operation_id();
    let basis = original.replacement.as_ref().unwrap();
    let initial_command = CapturedStockCommitment::parse(initial.command.get().as_bytes()).unwrap();
    let initial_terms = radroots_protocol::terms::decode(initial.terms.get().as_bytes()).unwrap();
    assert_eq!(
        validate_initial_history(&initial, &command, &initial_terms),
        Err(OperationError::RecoveryRequired)
    );
    let mut initial_with_replacement =
        super::super::super::closed_record::<Body<'_>>(&initial_frame.body).unwrap();
    initial_with_replacement.replacement = decode().replacement;
    assert_eq!(
        validate_initial_history(&initial_with_replacement, &initial_command, &initial_terms),
        Err(OperationError::RecoveryRequired)
    );
    assert!(initial.original_request.is_some());
    assert!(!initial.allocations.is_empty());
    assert!(!initial.effects.is_empty());
    assert!(original.allocations.is_empty());
    assert!(original.effects.is_empty());
    assert!(initial.terms.get() != original.terms.get());
    assert!(!basis.desired.is_empty());
    assert!(!basis.releases.is_empty());
    replacement::validate(&original, &command).unwrap();

    type Alteration = for<'a> fn(&mut Body<'a>, &Body<'a>, OperationId);
    let cases: &[(&str, Alteration)] = &[
        ("missing replacement basis", |body, _, _| {
            body.replacement = None
        }),
        ("initial version", |body, _, _| body.version = 1),
        ("initial request", |body, prior, _| {
            body.original_request = prior.original_request
        }),
        ("initial quote field", |body, prior, _| {
            body.original_quote = prior.original_request
        }),
        (
            "self-referencing original operation",
            |body, _, operation| {
                body.replacement.as_mut().unwrap().base_operation = operation;
            },
        ),
        ("self-referencing installation", |body, _, operation| {
            body.replacement.as_mut().unwrap().base_installation = operation;
        }),
        ("proposal record of the wrong kind", |body, _, _| {
            let basis = body.replacement.as_mut().unwrap();
            basis.proposal = basis.authorization;
        }),
        ("authorization record of the wrong kind", |body, _, _| {
            let basis = body.replacement.as_mut().unwrap();
            basis.authorization = basis.proposal;
        }),
        ("retired terms", |body, prior, _| body.terms = prior.terms),
        (
            "allocations from the original commitment",
            |body, prior, _| {
                body.allocations.clone_from(&prior.allocations);
            },
        ),
        ("holds from the original commitment", |body, prior, _| {
            body.effects.clone_from(&prior.effects);
        }),
        ("missing planned allocations", |body, _, _| {
            body.replacement.as_mut().unwrap().desired.clear();
        }),
        ("missing planned releases", |body, _, _| {
            body.replacement.as_mut().unwrap().releases.clear();
        }),
    ];
    for (name, alter) in cases {
        let mut crossed = decode();
        alter(&mut crossed, &initial, operation);
        assert_eq!(
            replacement::validate(&crossed, &command),
            Err(OperationError::RecoveryRequired),
            "{name}"
        );
    }

    let proposed = decode_commerce(basis.proposal.get().as_bytes()).unwrap();
    let CommercePayload::TermsProposed(proposed) = proposed.content().payload() else {
        panic!("fixture requires the original typed proposal");
    };
    let mut expired = decode();
    expired.expires = UnixSeconds::new(proposed.expires_at().get() + 1).unwrap();
    assert_eq!(
        replacement::validate(&expired, &command),
        Err(OperationError::RecoveryRequired)
    );

    let record = decode_commerce(basis.authorization.get().as_bytes()).unwrap();
    let CommercePayload::TermsAuthorized(authorized) = record.content().payload() else {
        panic!("fixture requires the original typed authorization");
    };
    let earlier = UnixSeconds::new(original.expires.get() - 1).unwrap();
    let earlier_content = CommerceContent::new(
        record.content().header().clone(),
        CommercePayload::TermsAuthorized(TermsAuthorization::new(
            authorized.proposal(),
            authorized.terms_digest(),
            earlier,
        )),
    )
    .unwrap();
    let earlier_wire = EncodedRecord::capture(&earlier_content).unwrap();
    let earlier_authorization: &RawValue =
        serde_json::from_slice(earlier_wire.protected_wire()).unwrap();
    let mut expired = decode();
    expired.replacement.as_mut().unwrap().authorization = earlier_authorization;
    assert_eq!(
        replacement::validate(&expired, &command),
        Err(OperationError::RecoveryRequired)
    );
}

#[cfg(test)]
pub(in crate::workspace::stock) async fn verify_retained_projections(
    connection: &mut SqliteConnection,
    input: &AttachmentInput,
    crypto: &WorkspaceCrypto,
    original: &Retained,
) {
    use sqlx::Connection;

    let decode = || super::super::super::closed_record::<Body<'_>>(&original.frame.body).unwrap();
    let original_header = &original.frame.header;
    let operation = original_header.operation;
    let actor = input.participant();
    let accepted = decode();
    assert_eq!(accepted.allocations.len(), 2);
    assert_eq!(accepted.effects.len(), 2);
    assert_ne!(
        accepted.effects[0].before().id(),
        accepted.effects[1].before().id()
    );
    assert_eq!(
        head(original_header, &original.frame.body),
        original_header.head
    );

    type ChangeBody = fn(&mut Body<'_>);
    let cases: [(&str, Option<ChangeBody>); 3] = [
        ("inconsistent acceptance head", None),
        (
            "different allocation plan",
            Some(|body| body.allocations.clear()),
        ),
        (
            "different pool effects",
            Some(|body| body.effects.swap(0, 1)),
        ),
    ];
    let original_header_wire = serde_json::to_vec(original_header).unwrap();
    for (name, change) in cases {
        let mut body = decode();
        let mut header: ledger::Header = serde_json::from_slice(&original_header_wire).unwrap();
        if let Some(change) = change {
            change(&mut body);
        }
        let body = bytes(&body).unwrap();
        header.head = if change.is_some() {
            head(&header, &body)
        } else {
            CheckpointDigest::from_bytes([0x9a; 32])
        };
        assert_ne!(header.head, original_header.head, "{name}");
        let changed = ledger::prepare(crypto, input, header, &body).await.unwrap();
        let mut tx = connection.begin().await.unwrap();
        sqlx::query("PRAGMA defer_foreign_keys=ON")
            .execute(&mut *tx)
            .await
            .unwrap();
        for (statement, expected) in [
            (
                "DELETE FROM stock_operation_parts WHERE actor=? AND operation_id=?",
                u64::from(original_header.parts),
            ),
            (
                "DELETE FROM stock_operations WHERE actor=? AND operation_id=?",
                1,
            ),
        ] {
            assert_eq!(
                sqlx::query(statement)
                    .bind(actor.as_bytes().as_slice())
                    .bind(operation.as_bytes().as_slice())
                    .execute(&mut *tx)
                    .await
                    .unwrap()
                    .rows_affected(),
                expected,
                "{name}"
            );
        }
        changed.insert_record(&mut tx).await.unwrap();
        let frame = ledger::read(&mut tx, input, crypto, operation)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(frame.header.head, changed.header.head, "{name}");
        assert_eq!(&*frame.body, &*body, "{name}");
        assert!(
            matches!(
                read(&mut tx, input, crypto, operation).await,
                Err(OperationError::RecoveryRequired)
            ),
            "{name}"
        );
        tx.rollback().await.unwrap();
    }

    let command = CapturedStockCommitment::parse(accepted.command.get().as_bytes()).unwrap();
    let mut wrong_fence = fence(original_header, &command).unwrap();
    let order = wrong_fence.order;
    wrong_fence.operation = OperationId::from_bytes([0x9b; 32]);
    assert_ne!(wrong_fence.operation, operation);
    let fence_cipher = crypto
        .seal_stock_record(
            input,
            "order",
            order.as_bytes(),
            &bytes(&wrong_fence).unwrap(),
        )
        .await
        .unwrap();
    let movement = accepted.movements[0];
    let wrong_hold = Hold {
        version: 1,
        operation,
        digest: original_header.digest,
        order,
        effect: accepted.effects[1],
    };
    let movement_cipher = crypto
        .seal_stock_record(
            input,
            "acceptance_movement",
            &movement,
            &bytes(&wrong_hold).unwrap(),
        )
        .await
        .unwrap();
    for (statement, id, protected) in [
        (
            "UPDATE stock_orders SET protected=? WHERE actor=? AND operation_id=?",
            operation.as_bytes(),
            fence_cipher,
        ),
        (
            "UPDATE stock_movements SET protected=? WHERE actor=? AND movement_id=?",
            &movement,
            movement_cipher,
        ),
    ] {
        let mut tx = connection.begin().await.unwrap();
        assert_eq!(
            sqlx::query(statement)
                .bind(protected)
                .bind(actor.as_bytes().as_slice())
                .bind(id.as_slice())
                .execute(&mut *tx)
                .await
                .unwrap()
                .rows_affected(),
            1
        );
        original.frame.confirm_frame(&mut tx).await.unwrap();
        assert!(
            matches!(
                read(&mut tx, input, crypto, operation).await,
                Err(OperationError::RecoveryRequired)
            ),
            "{statement}"
        );
        tx.rollback().await.unwrap();
    }
}

#[cfg(test)]
pub(in crate::workspace::stock) async fn verify_retained_replacement_releases(
    connection: &mut SqliteConnection,
    input: &AttachmentInput,
    crypto: &WorkspaceCrypto,
    retained: &Retained,
) {
    use radroots_domain::stock::StockTicks;

    let decode = || super::super::super::closed_record::<Body<'_>>(&retained.frame.body).unwrap();
    let body = decode();
    let basis = body.replacement.as_ref().unwrap();
    assert_eq!(basis.originals.len(), 1);
    assert_eq!(basis.releases.len(), 1);
    let draw = &basis.originals[0];
    let scheduled = basis.releases[0];
    assert_eq!(scheduled.pool_id(), draw.allocation.pool_id());
    assert_eq!(scheduled.line_id(), draw.allocation.line_id());
    assert_eq!(scheduled.ticks().get(), 2);
    let revision = retained.frame.header.revision.get().checked_add(1).unwrap();
    let release = replacement::releases(&body, connection, input, crypto, revision)
        .await
        .unwrap();
    assert_eq!(release.len(), 1);
    let planned = &release[0];
    assert_eq!(planned.acceptance, draw.acceptance);
    assert_eq!(planned.installation, draw.installation);
    assert_eq!(planned.pool, scheduled.pool_id());
    assert_eq!(planned.line, scheduled.line_id());
    assert_eq!(planned.backed, scheduled.ticks());
    assert_eq!(planned.deficit, StockTicks::ZERO);
    assert_eq!(planned.before.remaining().get(), 3);
    assert_eq!(planned.after.remaining().get(), 1);

    type ChangeBasis = fn(&mut replacement::Basis<'_>);
    let cases: [(&str, ChangeBasis, OperationError); 3] = [
        (
            "duplicate release for the same pool and line",
            |basis| basis.releases.push(basis.releases[0]),
            OperationError::RecoveryRequired,
        ),
        (
            "remaining release with no original backing",
            |basis| basis.originals.clear(),
            OperationError::RecoveryRequired,
        ),
        (
            "stale frozen quantity on the original draw",
            |basis| {
                let draw = &mut basis.originals[0];
                draw.current = draw
                    .current
                    .release_residual(StockTicks::new(1).unwrap(), StockTicks::ZERO)
                    .unwrap();
            },
            OperationError::StaleState,
        ),
    ];
    for (name, change, expected) in cases {
        let mut invalid = decode();
        change(invalid.replacement.as_mut().unwrap());
        let observed = replacement::releases(&invalid, connection, input, crypto, revision).await;
        assert_eq!(observed.err(), Some(expected), "{name}");
    }

    let repeat = replacement::releases(&body, connection, input, crypto, revision)
        .await
        .unwrap();
    assert_eq!(repeat.len(), release.len());
    assert!(repeat[0].before == planned.before);
    assert!(repeat[0].after == planned.after);
    retained.confirm(connection).await.unwrap();
}
