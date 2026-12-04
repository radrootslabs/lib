//! Constant-memory reduction of bounded original per-recipient transport history.
use super::*;

struct Endpoint {
    fingerprint: TargetFingerprint,
    attempts: u8,
    accepted: bool,
    last: Option<DeliveryObservationKind>,
    observed: Option<NonZeroU64>,
}
struct Recipient {
    participant: PublicKey,
    source: Option<envelope::Retained>,
    original: Option<radroots_storage::inventory::StockEnvelopeReceipt>,
    first: Option<DeliveryIntent>,
    first_source: Option<radroots_storage::inventory::StockEnvelopeReceipt>,
    attempts: u16,
    selected_attempts: u16,
    endpoints: Vec<Endpoint>,
}
impl Recipient {
    fn observe_attempt(&mut self, value: &StockDeliveryAttempt) -> Result<(), OperationError> {
        if self.original.as_ref().is_none_or(|source| {
            source.evidence() != value.source().receipt().evidence()
                || source.installation_transaction_id()
                    != value.source().receipt().installation_transaction_id()
        }) {
            return Err(OperationError::RecoveryRequired);
        }
        if let Some(original) = &self.first {
            if original.publication_policy_digest() != value.intent().publication_policy_digest() {
                return Err(OperationError::RecoveryRequired);
            }
        } else {
            self.first = Some(value.intent().clone());
            self.first_source = Some(value.source().receipt());
            self.endpoints = value
                .intent()
                .targets()
                .targets()
                .iter()
                .map(|target| Endpoint {
                    fingerprint: target.fingerprint().clone(),
                    attempts: 0,
                    accepted: false,
                    last: None,
                    observed: None,
                })
                .collect();
        }
        for (fingerprint, ordinal) in value
            .intent()
            .selection()
            .iter()
            .zip(value.target_ordinals())
        {
            let endpoint = self
                .endpoints
                .iter_mut()
                .find(|endpoint| &endpoint.fingerprint == fingerprint)
                .ok_or(OperationError::RecoveryRequired)?;
            if endpoint.attempts >= 12 || *ordinal != endpoint.attempts + 1 {
                return Err(OperationError::RecoveryRequired);
            }
            endpoint.attempts = *ordinal;
        }
        self.attempts = self
            .attempts
            .checked_add(1)
            .ok_or(OperationError::RecoveryRequired)?;
        if self.source.as_ref().is_some_and(|source| {
            source.source.receipt().event_id() == value.source().receipt().event_id()
        }) {
            self.selected_attempts = self
                .selected_attempts
                .checked_add(1)
                .ok_or(OperationError::RecoveryRequired)?;
        }
        if self.attempts > 16 * 12 {
            return Err(OperationError::RecoveryRequired);
        }
        Ok(())
    }
    fn observe(&mut self, value: &StockDeliveryObservation) -> Result<(), OperationError> {
        let endpoint = self
            .endpoints
            .iter_mut()
            .find(|endpoint| endpoint.fingerprint == *value.target_receipt().target().fingerprint())
            .ok_or(OperationError::RecoveryRequired)?;
        if value.target_ordinal() == 0 || value.target_ordinal() > endpoint.attempts {
            return Err(OperationError::RecoveryRequired);
        }
        if self
            .source
            .as_ref()
            .is_none_or(|source| source.source.receipt().event_id() != value.source().event_id())
        {
            return Ok(());
        }
        endpoint.accepted |= value.kind() == DeliveryObservationKind::Accepted;
        endpoint.last = Some(value.kind());
        endpoint.observed = value.observed_at_unix_ms();
        Ok(())
    }
}
pub(super) struct SelectObservation<'a> {
    pub request: &'a DeliveryRequestId,
    pub target: &'a TargetFingerprint,
    pub kind: DeliveryObservationKind,
}
pub(super) struct Graph {
    recipients: [Recipient; 2],
    pub found_attempt: Option<attempt::Retained>,
    pub found_observation: Option<observation::Retained>,
    pub last_at: Option<UnixSeconds>,
}
impl Graph {
    pub(super) async fn read(
        turn: &mut Turn<'_>,
        request: &StockEnvelopeRequest,
        authority: &Authority,
        wanted: Option<&DeliveryRequestId>,
        observed: Option<SelectObservation<'_>>,
    ) -> Result<Self, OperationError> {
        let original = Box::pin(inventory::acceptance::codec::read(
            turn.connection,
            turn.selected,
            turn.crypto,
            request.operation_id(),
        ))
        .await?
        .ok_or(OperationError::MissingHistory)?;
        if original.receipt.attempt().command_digest() != request.command_digest()
            || !original
                .receipt
                .rumor()
                .recipients()
                .contains(&request.recipient())
        {
            return Err(OperationError::InvalidEvidence);
        }
        let mut recipients = Vec::with_capacity(2);
        for participant in original.receipt.rumor().recipients() {
            let selector = StockEnvelopeRequest::new(
                request.binding().clone(),
                request.minimum_checkpoint(),
                request.operation_id(),
                request.command_digest(),
                *participant,
                None,
            )?;
            let original_source = Box::pin(envelope::lookup(turn, &selector)).await?;
            let original = original_source.as_ref().map(|value| value.source.receipt());
            let source = if *participant == request.recipient() {
                if let Some(event) = request.envelope_event_id() {
                    Some(
                        Box::pin(envelope::lookup(turn, &selector.with_envelope(event)))
                            .await?
                            .ok_or(OperationError::MissingHistory)?,
                    )
                } else {
                    original_source
                }
            } else {
                original_source
            };
            recipients.push(Recipient {
                participant: *participant,
                source,
                original,
                first: None,
                first_source: None,
                attempts: 0,
                selected_attempts: 0,
                endpoints: vec![],
            });
        }
        let mut result = Self {
            recipients: recipients
                .try_into()
                .map_err(|_| OperationError::RecoveryRequired)?,
            found_attempt: None,
            found_observation: None,
            last_at: None,
        };
        // Exact natural-key constraints and each body-derived projection prove
        // uniqueness; retaining another history-sized identity set is unnecessary.
        let actor = turn.selected.participant();
        let operation = request.operation_id();
        for descriptor in projection_entries(
            turn.connection,
            actor,
            operation,
            DeliveryProjection::Attempts,
        )
        .await?
        {
            let entry = entry(descriptor)?;
            let value = Box::pin(attempt::read_entry(
                turn.connection,
                turn.selected,
                turn.crypto,
                request.binding(),
                authority.input.grant_id(),
                entry,
            ))
            .await?
            .ok_or(OperationError::RecoveryRequired)?;
            let source = value.report.source().receipt();
            if source.attempt().operation_id() != request.operation_id()
                || source.attempt().command_digest() != request.command_digest()
                || result
                    .last_at
                    .is_some_and(|at| value.report.retained_at() < at)
            {
                return Err(OperationError::RecoveryRequired);
            }
            result.last_at = Some(value.report.retained_at());
            result
                .recipient_mut(source.recipient())?
                .observe_attempt(&value.report)?;
            if source.recipient() == request.recipient()
                && wanted.is_some_and(|wanted| wanted == value.report.intent().request_id())
            {
                result.found_attempt = Some(value);
            }
        }
        for descriptor in projection_entries(
            turn.connection,
            actor,
            operation,
            DeliveryProjection::Observations,
        )
        .await?
        {
            let value = Box::pin(observation::read_entry(
                turn.connection,
                turn.selected,
                turn.crypto,
                request.binding(),
                authority.input.grant_id(),
                entry(descriptor)?,
            ))
            .await?
            .ok_or(OperationError::RecoveryRequired)?;
            let report = value.receipt.observation();
            let source = report.source();
            let target = report.target_receipt().target().fingerprint();
            if source.attempt().operation_id() != request.operation_id()
                || source.attempt().command_digest() != request.command_digest()
            {
                return Err(OperationError::RecoveryRequired);
            }
            result.recipient_mut(source.recipient())?.observe(report)?;
            if source.recipient() == request.recipient()
                && observed.as_ref().is_some_and(|selected| {
                    selected.request == report.request_id()
                        && selected.target == target
                        && selected.kind == report.kind()
                })
            {
                result.found_observation = Some(value);
            }
        }
        Ok(result)
    }
    fn recipient(&self, participant: PublicKey) -> Result<&Recipient, OperationError> {
        self.recipients
            .iter()
            .find(|value| value.participant == participant)
            .ok_or(OperationError::InvalidEvidence)
    }
    fn recipient_mut(&mut self, participant: PublicKey) -> Result<&mut Recipient, OperationError> {
        self.recipients
            .iter_mut()
            .find(|value| value.participant == participant)
            .ok_or(OperationError::RecoveryRequired)
    }
    pub(super) fn source(
        &self,
        recipient: PublicKey,
    ) -> Result<&envelope::Retained, OperationError> {
        self.recipient(recipient)?
            .source
            .as_ref()
            .ok_or(OperationError::MissingHistory)
    }
    pub(super) fn ordinals(
        &self,
        recipient: PublicKey,
        intent: &DeliveryIntent,
    ) -> Result<Vec<u8>, OperationError> {
        let original = self.recipient(recipient)?;
        if original.first.as_ref().is_some_and(|first| {
            first.publication_policy_digest() != intent.publication_policy_digest()
        }) {
            return Err(OperationError::IdempotencyConflict);
        }
        intent
            .selection()
            .iter()
            .map(|fingerprint| {
                let count = original
                    .endpoints
                    .iter()
                    .find(|value| &value.fingerprint == fingerprint)
                    .map_or(0, |value| value.attempts);
                if count >= 12 {
                    Err(OperationError::DeliveryAttemptLimit)
                } else {
                    Ok(count + 1)
                }
            })
            .collect()
    }
    pub(super) fn attempt_count(&self, recipient: PublicKey) -> Result<u16, OperationError> {
        Ok(self.recipient(recipient)?.attempts)
    }
    pub(super) fn summary(
        &self,
        request: &StockEnvelopeRequest,
        checkpoint: InventoryCheckpointRef,
    ) -> Result<StockDeliverySummary, OperationError> {
        let value = self.recipient(request.recipient())?;
        let targets = value
            .endpoints
            .iter()
            .map(|target| {
                StockDeliveryTargetProgress::from_store_report(
                    target.fingerprint.clone(),
                    target.attempts,
                    target.accepted,
                    target.last,
                    target.observed,
                )
            })
            .collect::<Result<Vec<_>, _>>()?;
        StockDeliverySummary::from_store_report_with_policy_source(
            request,
            value.source.as_ref().map(|source| source.source.receipt()),
            value.first_source,
            value.first.clone(),
            value.attempts,
            value.selected_attempts,
            targets,
            checkpoint,
        )
    }
}
#[derive(Clone, Copy)]
enum DeliveryProjection {
    Attempts,
    Observations,
}

async fn projection_entries(
    connection: &mut SqliteConnection,
    actor: PublicKey,
    operation: OperationId,
    projection: DeliveryProjection,
) -> Result<Vec<Option<Vec<u8>>>, OperationError> {
    // Keep projections with no journal entry so the caller refuses the incomplete history.
    let (limit, query) = match projection {
        DeliveryProjection::Attempts => (
            ATTEMPT_COUNT_MAX,
            "SELECT CASE WHEN length(o.operation_id)=32 THEN o.operation_id END
             FROM stock_delivery_attempts d LEFT JOIN stock_operations o
               ON o.actor=d.actor AND o.operation_id=d.entry_id
             WHERE d.actor=? AND d.operation_id=? ORDER BY o.revision LIMIT ?",
        ),
        DeliveryProjection::Observations => (
            OBSERVATION_COUNT_MAX,
            "SELECT CASE WHEN length(o.operation_id)=32 THEN o.operation_id END
             FROM stock_delivery_observations d LEFT JOIN stock_operations o
               ON o.actor=d.actor AND o.operation_id=d.entry_id
             WHERE d.actor=? AND d.operation_id=? ORDER BY o.revision LIMIT ?",
        ),
    };
    let entries = sqlx::query_scalar(query)
        .bind(actor.as_bytes().as_slice())
        .bind(operation.as_bytes().as_slice())
        .bind(limit as i64 + 1)
        .fetch_all(connection)
        .await
        .map_err(|_| OperationError::RecoveryRequired)?;
    if entries.len() > limit {
        return Err(OperationError::RecoveryRequired);
    }
    Ok(entries)
}

fn entry(descriptor: Option<Vec<u8>>) -> Result<OperationId, OperationError> {
    Ok(OperationId::from_bytes(
        descriptor
            .ok_or(OperationError::RecoveryRequired)?
            .try_into()
            .map_err(|_| OperationError::RecoveryRequired)?,
    ))
}

#[cfg(test)]
pub(in crate::workspace::stock) fn verify_retained_reduction(
    first: &StockDeliveryAttempt,
    later: &StockDeliveryAttempt,
    outcome: &StockDeliveryObservation,
    other_recipient: PublicKey,
    different_policy: &DeliveryIntent,
) {
    let original = first.source().receipt();
    let participant = original.recipient();
    assert_ne!(participant, other_recipient);
    assert_eq!(first.target_ordinals(), &[1]);
    assert_eq!(later.target_ordinals(), &[2]);
    assert_ne!(
        first.intent().publication_policy_digest(),
        different_policy.publication_policy_digest()
    );
    let empty = || Recipient {
        participant,
        source: None,
        original: Some(original),
        first: None,
        first_source: None,
        attempts: 0,
        selected_attempts: 0,
        endpoints: vec![],
    };
    let after_first = || {
        let mut recipient = empty();
        recipient.observe_attempt(first).unwrap();
        recipient
    };

    let mut missing_original = empty();
    missing_original.original = None;
    assert_eq!(
        missing_original.observe_attempt(first),
        Err(OperationError::RecoveryRequired)
    );
    assert_eq!(
        empty().observe_attempt(later),
        Err(OperationError::RecoveryRequired)
    );
    assert_eq!(
        after_first().observe(outcome),
        Err(OperationError::RecoveryRequired)
    );

    let mut changed_policy = after_first();
    changed_policy.first = Some(different_policy.clone());
    assert_eq!(
        changed_policy.observe_attempt(later),
        Err(OperationError::RecoveryRequired)
    );
    let mut missing_endpoint = after_first();
    missing_endpoint.endpoints.clear();
    assert_eq!(
        missing_endpoint.observe_attempt(later),
        Err(OperationError::RecoveryRequired)
    );
    assert_eq!(
        missing_endpoint.observe(outcome),
        Err(OperationError::RecoveryRequired)
    );

    let mut exhausted_total = after_first();
    exhausted_total.attempts = 16 * 12;
    assert_eq!(
        exhausted_total.observe_attempt(later),
        Err(OperationError::RecoveryRequired)
    );
    let mut exhausted_endpoint = after_first();
    exhausted_endpoint.endpoints[0].attempts = 12;
    assert_eq!(
        exhausted_endpoint.observe_attempt(later),
        Err(OperationError::RecoveryRequired)
    );
    let exhausted = Graph {
        recipients: [
            exhausted_endpoint,
            Recipient {
                participant: other_recipient,
                original: None,
                ..empty()
            },
        ],
        found_attempt: None,
        found_observation: None,
        last_at: None,
    };
    assert_eq!(
        exhausted.ordinals(participant, different_policy),
        Err(OperationError::IdempotencyConflict)
    );
    assert_eq!(
        exhausted.ordinals(participant, later.intent()),
        Err(OperationError::DeliveryAttemptLimit)
    );

    let mut complete = after_first();
    complete.observe_attempt(later).unwrap();
    complete.observe(outcome).unwrap();
    assert_eq!(complete.attempts, 2);
    assert_eq!(complete.endpoints[0].attempts, 2);
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlx::Connection;

    #[tokio::test]
    async fn delivery_projections_enforce_exact_materialization_bounds_and_revision_order() {
        let actor =
            PublicKey::from_hex("79be667ef9dcbbac55a06295ce870b07029bfcdb2dce28d959f2815b16f81798")
                .unwrap();
        let operation = OperationId::from_bytes([0x41; 32]);
        let other = OperationId::from_bytes([0x42; 32]);
        let unlinked = OperationId::from_bytes([0x43; 32]);
        let mut db = SqliteConnection::connect("sqlite::memory:").await.unwrap();
        sqlx::raw_sql(
            "CREATE TABLE stock_operations(actor BLOB, operation_id BLOB, revision INTEGER);
             CREATE TABLE stock_delivery_attempts(actor BLOB, operation_id BLOB, entry_id BLOB);
             CREATE TABLE stock_delivery_observations(actor BLOB, operation_id BLOB, entry_id BLOB);",
        )
        .execute(&mut db)
        .await
        .unwrap();
        sqlx::query(
            "WITH RECURSIVE revisions(value) AS (
                 SELECT 1 UNION ALL SELECT value+1 FROM revisions WHERE value<?
             )
             INSERT INTO stock_operations
             SELECT ?, CAST(printf('%032d', value) AS BLOB), value FROM revisions
             UNION ALL SELECT ?, X'01', 0",
        )
        .bind(OBSERVATION_COUNT_MAX as i64 + 1)
        .bind(actor.as_bytes().as_slice())
        .bind(actor.as_bytes().as_slice())
        .execute(&mut db)
        .await
        .unwrap();

        for (projection, limit, project, insert_unlinked) in [
            (
                DeliveryProjection::Attempts,
                ATTEMPT_COUNT_MAX,
                "INSERT INTO stock_delivery_attempts
                 SELECT actor, ?, operation_id FROM stock_operations WHERE revision BETWEEN ? AND ?",
                "INSERT INTO stock_delivery_attempts VALUES (?, ?, zeroblob(32))",
            ),
            (
                DeliveryProjection::Observations,
                OBSERVATION_COUNT_MAX,
                "INSERT INTO stock_delivery_observations
                 SELECT actor, ?, operation_id FROM stock_operations WHERE revision BETWEEN ? AND ?",
                "INSERT INTO stock_delivery_observations VALUES (?, ?, zeroblob(32))",
            ),
        ] {
            sqlx::query(project)
                .bind(operation.as_bytes().as_slice())
                .bind(1_i64)
                .bind(limit as i64)
                .execute(&mut db)
                .await
                .unwrap();
            let entries = projection_entries(&mut db, actor, operation, projection)
                .await
                .unwrap();
            assert_eq!(entries.len(), limit);
            for (position, descriptor) in entries.into_iter().enumerate() {
                let expected = format!("{:032}", position + 1);
                assert_eq!(entry(descriptor).unwrap().as_bytes().as_slice(), expected.as_bytes());
            }
            assert!(
                projection_entries(&mut db, actor, other, projection)
                    .await
                    .unwrap()
                    .is_empty()
            );
            sqlx::query(project)
                .bind(other.as_bytes().as_slice())
                .bind(0_i64)
                .bind(0_i64)
                .execute(&mut db)
                .await
                .unwrap();
            let mut malformed = projection_entries(&mut db, actor, other, projection)
                .await
                .unwrap();
            assert_eq!(malformed.len(), 1);
            assert_eq!(entry(malformed.pop().unwrap()), Err(OperationError::RecoveryRequired));
            sqlx::query(insert_unlinked)
                .bind(actor.as_bytes().as_slice())
                .bind(unlinked.as_bytes().as_slice())
                .execute(&mut db)
                .await
                .unwrap();
            let mut entries = projection_entries(&mut db, actor, unlinked, projection)
                .await
                .unwrap();
            assert_eq!(entries.len(), 1);
            assert_eq!(entry(entries.pop().unwrap()), Err(OperationError::RecoveryRequired));
            sqlx::query(project)
                .bind(operation.as_bytes().as_slice())
                .bind(limit as i64 + 1)
                .bind(limit as i64 + 1)
                .execute(&mut db)
                .await
                .unwrap();
            assert_eq!(
                projection_entries(&mut db, actor, operation, projection).await,
                Err(OperationError::RecoveryRequired)
            );
        }
        db.close().await.unwrap();
    }
}
