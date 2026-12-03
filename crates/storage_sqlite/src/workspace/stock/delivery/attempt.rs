//! Original potential transport invocation, independently bound to stock sources.
use super::*;
use serde::{Deserialize, Serialize};
use wire::Reference;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Wire {
    version: u8,
    envelope: Reference,
    plan: Reference,
    consent: Reference,
    request: String,
    event: EnvelopeEventId,
    intent: [u8; 32],
    #[serde(deserialize_with = "wire::targets")]
    targets: TargetSet,
    #[serde(deserialize_with = "wire::small_vec")]
    selection: Vec<TargetFingerprint>,
    #[serde(deserialize_with = "wire::policy")]
    policy: SatisfactionPolicy,
    deadline: u64,
    at: UnixSeconds,
    #[serde(deserialize_with = "wire::small_vec")]
    ordinals: Vec<u8>,
}
impl Wire {
    pub(super) fn new(
        envelope: &envelope::Retained,
        auth: &signing_plan::Authorized,
        intent: &DeliveryIntent,
        at: UnixSeconds,
        ordinals: Vec<u8>,
    ) -> Result<Self, OperationError> {
        let plan = auth.plan.as_ref().ok_or(OperationError::MissingHistory)?;
        validate_route(
            plan.bound.plan(),
            envelope.source.receipt().recipient(),
            intent,
        )?;
        Ok(Self {
            version: 1,
            envelope: Reference::new(&envelope.frame.header),
            plan: Reference::new(&plan.frame.header),
            consent: Reference::new(&auth.consent.frame.header),
            request: intent.request_id().as_str().into(),
            event: intent.event_id(),
            intent: *intent.digest(),
            targets: intent.targets().clone(),
            selection: intent.selection().to_vec(),
            policy: intent.policy().clone(),
            deadline: intent.deadline_unix_ms().get(),
            at,
            ordinals,
        })
    }
    fn intent(&self) -> Result<DeliveryIntent, OperationError> {
        let selected = TargetSet::new(
            self.targets
                .targets()
                .iter()
                .filter(|target| self.selection.contains(target.fingerprint()))
                .cloned()
                .collect(),
        )
        .map_err(|_| OperationError::RecoveryRequired)?;
        let value = DeliveryIntent::new(
            &self.request,
            self.event,
            &self.targets,
            &self.policy,
            NonZeroU64::new(self.deadline).ok_or(OperationError::RecoveryRequired)?,
        )
        .and_then(|intent| intent.with_selection(&selected))
        .map_err(|_| OperationError::RecoveryRequired)?;
        if value.selection() != self.selection || value.digest() != &self.intent {
            return Err(OperationError::RecoveryRequired);
        }
        Ok(value)
    }
}
pub(super) fn validate_route(
    plan: &radroots_protocol::commerce::CommerceSigningPlan,
    recipient: PublicKey,
    intent: &DeliveryIntent,
) -> Result<(), OperationError> {
    let route = plan
        .routes()
        .iter()
        .find(|route| route.participant() == recipient)
        .ok_or(OperationError::RecoveryRequired)?;
    SignedDmRelaySource::verify(route.raw_json())?.validate_capture(route)?;
    if intent.targets().targets().iter().any(|target| {
        !route
            .selected_relays()
            .iter()
            .any(|uri| target.matches_nostr_relay(uri).is_ok_and(|same| same))
    }) {
        return Err(OperationError::UnverifiedApproval);
    }
    Ok(())
}
pub(in crate::workspace::stock) struct Retained {
    pub frame: ledger::Retained,
    pub report: StockDeliveryAttempt,
    pub projection: Projection,
}
impl Retained {
    pub(super) async fn confirm(
        &self,
        connection: &mut SqliteConnection,
    ) -> Result<(), OperationError> {
        confirm_record(connection, &self.frame, self.projection).await
    }
    pub(in crate::workspace::stock) fn into_history(self) -> ledger::HistoryEntry {
        history(self.frame, self.projection)
    }
}
pub(in crate::workspace::stock) async fn read_entry(
    connection: &mut SqliteConnection,
    input: &AttachmentInput,
    crypto: &WorkspaceCrypto,
    binding: &WorkspaceBinding,
    administrator: GrantId,
    entry: OperationId,
) -> Result<Option<Retained>, OperationError> {
    let Some(frame) = Box::pin(ledger::read(connection, input, crypto, entry)).await? else {
        return Ok(None);
    };
    if frame.header.family != ledger::Family::DeliveryAttempt {
        return Err(OperationError::RecoveryRequired);
    }
    Ok(Some(
        Box::pin(decode_entry(
            connection,
            input,
            crypto,
            binding,
            administrator,
            frame,
        ))
        .await?,
    ))
}
async fn decode_entry(
    connection: &mut SqliteConnection,
    input: &AttachmentInput,
    crypto: &WorkspaceCrypto,
    binding: &WorkspaceBinding,
    administrator: GrantId,
    frame: ledger::Retained,
) -> Result<Retained, OperationError> {
    let value: Wire = wire::decode(&frame.body, ATTEMPT_MAX)?;
    if value.version != 1 || wire::head(&frame.header, &frame.body) != frame.header.head {
        return Err(OperationError::RecoveryRequired);
    }
    let sources = Box::pin(Sources::read(
        connection,
        input,
        crypto,
        binding,
        administrator,
        &value,
    ))
    .await?;
    let h = &frame.header;
    sources.validate(h, value.at)?;
    let intent = value.intent()?;
    let source = sources.outer.source.receipt();
    validate_route(sources.plan.bound.plan(), source.recipient(), &intent)
        .map_err(|_| OperationError::RecoveryRequired)?;
    let projection = Projection::Attempt {
        operation: source.attempt().operation_id(),
        recipient: source.recipient(),
        request: request_key(intent.request_id()),
    };
    let report = StockDeliveryAttempt::from_store_report(
        Arc::new(sources.outer.source),
        intent,
        h.transaction,
        value.at,
        InventoryCheckpointRef::from_host_metadata(input.authority(), h.revision, Some(h.head))?,
        value.ordinals,
    )?;
    let retained = Retained {
        frame,
        report,
        projection,
    };
    retained.confirm(connection).await?;
    Ok(retained)
}

struct Sources {
    outer: envelope::Retained,
    plan: signing_plan::codec::Retained,
    consent: super::super::consent::Retained,
    installed: inventory::installation::Retained,
}

impl Sources {
    async fn read(
        connection: &mut SqliteConnection,
        input: &AttachmentInput,
        crypto: &WorkspaceCrypto,
        binding: &WorkspaceBinding,
        administrator: GrantId,
        value: &Wire,
    ) -> Result<Self, OperationError> {
        let outer = Box::pin(envelope::read_entry(
            connection,
            input,
            crypto,
            binding,
            value.envelope.entry,
        ))
        .await?
        .ok_or(OperationError::RecoveryRequired)?;
        value.envelope.confirm(&outer.frame.header)?;
        let plan = Box::pin(signing_plan::read_entry(
            connection,
            input,
            crypto,
            value.plan.entry,
        ))
        .await?
        .ok_or(OperationError::RecoveryRequired)?;
        value.plan.confirm(&plan.frame.header)?;
        let consent = Box::pin(super::super::consent::read(
            connection,
            input,
            crypto,
            administrator,
            value.consent.entry,
        ))
        .await?
        .ok_or(OperationError::RecoveryRequired)?;
        value.consent.confirm(&consent.frame.header)?;
        let installed = Box::pin(inventory::installation::read_entry(
            connection,
            input,
            crypto,
            outer.installation_entry(),
        ))
        .await?
        .ok_or(OperationError::RecoveryRequired)?;
        Ok(Self {
            outer,
            plan,
            consent,
            installed,
        })
    }

    fn validate(&self, header: &ledger::Header, at: UnixSeconds) -> Result<(), OperationError> {
        let Self {
            outer,
            plan,
            consent,
            installed,
        } = self;
        let original = outer.source.receipt().attempt();
        let command = consent.command.context();
        if header.related_operation != Some(original.operation_id())
            || header.digest != original.command_digest()
            || header.actor.participant() != outer.frame.header.actor.participant()
            || header.actor.grant_id() != Some(consent.subject)
            || header.order != outer.frame.header.order
            || header.order != Some(installed.receipt.order_id())
            || header.revision <= outer.frame.header.revision
            || header.revision <= plan.frame.header.revision
            || header.revision <= consent.frame.header.revision
            || plan.bound.attempt().operation_id() != original.operation_id()
            || plan.bound.attempt().command_digest() != header.digest
            || (outer.frame.header.family == ledger::Family::Envelope
                && plan.frame.header.actor != outer.frame.header.actor)
            || plan.frame.header.actor.participant() != outer.frame.header.actor.participant()
            || command.operation_id() != original.operation_id()
            || consent.command.digest() != header.digest
            || at >= consent.expires
            || at < consent.observed_at
            || at < installed.receipt.installed_at()
        {
            return Err(OperationError::RecoveryRequired);
        }
        Ok(())
    }
}

#[cfg(test)]
pub(in crate::workspace::stock) async fn verify_retained_attempt_bindings(
    connection: &mut SqliteConnection,
    input: &AttachmentInput,
    crypto: &WorkspaceCrypto,
    binding: &WorkspaceBinding,
    transaction: TransactionId,
) {
    use serde_json::{Value, json};

    let entry: Vec<u8> = sqlx::query_scalar(
        "SELECT operation_id FROM stock_operations WHERE transaction_id=? AND family=11",
    )
    .bind(transaction.as_bytes().as_slice())
    .fetch_one(&mut *connection)
    .await
    .unwrap();
    let entry = OperationId::from_bytes(entry.try_into().unwrap());
    let frame = ledger::read(connection, input, crypto, entry)
        .await
        .unwrap()
        .unwrap();
    let administrator = input.grant_id();
    let read_wire = || wire::decode::<Wire>(&frame.body, ATTEMPT_MAX).unwrap();
    let value = read_wire();
    let mut sources = Sources::read(connection, input, crypto, binding, administrator, &value)
        .await
        .unwrap();
    sources.validate(&frame.header, value.at).unwrap();
    value.intent().unwrap();

    assert!(
        read_entry(
            connection,
            input,
            crypto,
            binding,
            administrator,
            OperationId::from_bytes([241; 32]),
        )
        .await
        .unwrap()
        .is_none()
    );
    assert_eq!(
        read_entry(
            connection,
            input,
            crypto,
            binding,
            administrator,
            value.envelope.entry
        )
        .await
        .err(),
        Some(OperationError::RecoveryRequired)
    );

    let header = serde_json::to_value(&frame.header).unwrap();
    let peer = sources.outer.source.receipt().recipient();
    assert_ne!(peer, frame.header.actor.participant());
    for (path, changed) in [
        ("/related_operation", Value::Null),
        ("/digest", json!(CommandDigest::from_bytes([242; 32]))),
        ("/actor/participant", json!(peer)),
        ("/actor/grant_id", json!(GrantId::from_bytes([243; 32]))),
        ("/order", json!(OrderId::from_bytes([244; 32]))),
        ("/revision", json!(sources.outer.frame.header.revision)),
    ] {
        let mut crossed = header.clone();
        *crossed.pointer_mut(path).unwrap() = changed;
        let crossed: ledger::Header = serde_json::from_value(crossed).unwrap();
        assert_eq!(
            sources.validate(&crossed, value.at),
            Err(OperationError::RecoveryRequired),
            "{path}"
        );
    }
    let original_plan_revision = sources.plan.frame.header.revision;
    sources.plan.frame.header.revision = frame.header.revision;
    assert_eq!(
        sources.validate(&frame.header, value.at),
        Err(OperationError::RecoveryRequired)
    );
    sources.plan.frame.header.revision = original_plan_revision;

    let original_consent_revision = sources.consent.frame.header.revision;
    sources.consent.frame.header.revision = frame.header.revision;
    assert_eq!(
        sources.validate(&frame.header, value.at),
        Err(OperationError::RecoveryRequired)
    );
    sources.consent.frame.header.revision = original_consent_revision;

    let original_order = sources.outer.frame.header.order;
    let mut crossed: ledger::Header = serde_json::from_value(header).unwrap();
    crossed.order = Some(OrderId::from_bytes([245; 32]));
    sources.outer.frame.header.order = crossed.order;
    assert_eq!(
        sources.validate(&crossed, value.at),
        Err(OperationError::RecoveryRequired)
    );
    sources.outer.frame.header.order = original_order;

    let original_actor = sources.plan.frame.header.actor;
    sources.plan.frame.header.actor = ActorRef::new(
        original_actor.participant(),
        original_actor.role(),
        original_actor.organization(),
        Some(GrantId::from_bytes([246; 32])),
    );
    assert_eq!(
        sources.validate(&frame.header, value.at),
        Err(OperationError::RecoveryRequired)
    );
    sources.plan.frame.header.actor = original_actor;

    for at in [
        sources.consent.expires,
        UnixSeconds::new(sources.consent.observed_at.get() - 1).unwrap(),
    ] {
        assert_eq!(
            sources.validate(&frame.header, at),
            Err(OperationError::RecoveryRequired)
        );
    }
    let original_seen = sources.consent.observed_at;
    let before_installation =
        UnixSeconds::new(sources.installed.receipt.installed_at().get() - 1).unwrap();
    sources.consent.observed_at = before_installation;
    assert_eq!(
        sources.validate(&frame.header, before_installation),
        Err(OperationError::RecoveryRequired)
    );
    sources.consent.observed_at = original_seen;
    sources.validate(&frame.header, value.at).unwrap();

    let mut extra_target = read_wire();
    extra_target
        .selection
        .push(TargetFingerprint::parse("fe".repeat(32)).unwrap());
    assert_eq!(
        extra_target.intent().err(),
        Some(OperationError::RecoveryRequired)
    );
    let mut crossed_intent = read_wire();
    crossed_intent.intent = [247; 32];
    assert_eq!(
        crossed_intent.intent().err(),
        Some(OperationError::RecoveryRequired)
    );
}
